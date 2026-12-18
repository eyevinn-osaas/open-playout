//! M3c: SCTE-35 injection through the commanded engine. A cue and a forced IDR are sent by command;
//! the section must land on the SCTE PID (stream_type 0x86 + CUEI) with `pts_time + pts_adjustment`
//! equal to the PTS of an IDR access unit on exactly the splice frame, even though that frame is off
//! the encoder's natural GOP grid and comes after a fill.
// Newer clippy suggests std APIs newer than our MSRV (1.87).
#![allow(unknown_lints)]
#![allow(clippy::manual_is_multiple_of, clippy::chunks_exact_to_as_chunks)]

use playout_core::scte35::{CueDecision, SpliceKind};
use playout_pipeline::format::ProgramFormat;
use playout_pipeline::program::{Output, ProgramConfig, Scte35Out};
use playout_pipeline::{EngineCmd, EngineEvent, Playout, PlayoutConfig};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PID: u16 = 500;
const FRAME_NS: i64 = 40_000_000;

struct Analysis {
    cuei: bool,
    /// (event_id, pts_time, pts_adjustment, is_cancel)
    cues: Vec<(u32, u64, u64)>,
    cancels: usize,
    video: Vec<(u64, bool)>,
}

fn analyse(ts: &[u8]) -> Analysis {
    let mut a = Analysis {
        cuei: false,
        cues: vec![],
        cancels: 0,
        video: vec![],
    };
    let mut pes: Vec<u8> = vec![];
    let flush = |pes: &mut Vec<u8>, video: &mut Vec<(u64, bool)>| {
        if pes.len() > 14 && pes[..3] == [0, 0, 1] && pes[7] & 0x80 != 0 {
            let p = &pes[9..14];
            let pts = (((p[0] >> 1) & 7) as u64) << 30
                | (p[1] as u64) << 22
                | ((p[2] >> 1) as u64) << 15
                | (p[3] as u64) << 7
                | (p[4] >> 1) as u64;
            let hdr = 9 + pes[8] as usize;
            let es = &pes[hdr.min(pes.len())..];
            let idr = es
                .windows(4)
                .any(|w| w[..3] == [0, 0, 1] && w[3] & 0x1F == 5);
            video.push((pts, idr));
        }
        pes.clear();
    };
    for pkt in ts.chunks_exact(188) {
        assert_eq!(pkt[0], 0x47);
        let pid = ((pkt[1] as u16 & 0x1F) << 8) | pkt[2] as u16;
        let pusi = pkt[1] & 0x40 != 0;
        let afc = (pkt[3] >> 4) & 3;
        let mut off = 4;
        if afc & 2 != 0 {
            off += 1 + pkt[4] as usize;
        }
        if afc & 1 == 0 || off >= 188 {
            continue;
        }
        let payload = &pkt[off..];
        match pid {
            0x20 if pusi => {
                let sec = &payload[1 + payload[0] as usize..];
                a.cuei |= sec
                    .windows(6)
                    .any(|w| w == [0x05, 0x04, b'C', b'U', b'E', b'I']);
            }
            p if p == PID && pusi => {
                let s = &payload[1 + payload[0] as usize..];
                if s[0] == 0xFC && s[13] == 0x05 {
                    let adj = ((s[4] as u64 & 1) << 32)
                        | u32::from_be_bytes([s[5], s[6], s[7], s[8]]) as u64;
                    let id = u32::from_be_bytes([s[14], s[15], s[16], s[17]]);
                    if s[18] & 0x80 != 0 {
                        a.cancels += 1; // splice_event_cancel_indicator
                    } else {
                        let t = ((s[20] as u64 & 1) << 32)
                            | u32::from_be_bytes([s[21], s[22], s[23], s[24]]) as u64;
                        a.cues.push((id, t, adj));
                    }
                }
            }
            0x41 => {
                if pusi {
                    flush(&mut pes, &mut a.video);
                }
                pes.extend_from_slice(payload);
            }
            _ => {}
        }
    }
    flush(&mut pes, &mut a.video);
    a
}

fn cue(event_id: u32, at_ns: i64, send_by_ns: i64) -> CueDecision {
    CueDecision {
        event_id,
        item_id: "x".into(),
        cue_index: 0,
        kind: SpliceKind::Out,
        at_ns,
        send_by_ns,
        duration_ns: Some(15_000_000_000),
        auto_return: true,
        segmentation_type_id: None,
        upid: None,
        late: false,
    }
}

#[test]
fn cue_and_forced_idr_land_on_the_splice_frame_after_fill() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("o.ts");
    let mut p = ProgramConfig::new(ProgramFormat::default(), Output::File(out.clone()));
    p.video_bitrate_kbps = 3000;
    p.scte35 = Some(Scte35Out {
        pid: PID,
        null_interval_ms: 0,
    });
    let playout = Playout::start_commanded(PlayoutConfig::new(p)).unwrap();
    let link = playout.link().unwrap();
    let events: Arc<Mutex<Vec<EngineEvent>>> = Default::default();
    {
        let e = events.clone();
        link.set_sink(Arc::new(move |ev| e.lock().unwrap().push(ev)));
    }
    while link.clock().now_ns().is_none() {
        std::thread::sleep(Duration::from_millis(20));
    }
    link.send(EngineCmd::Fill { at_ns: 0 });
    // Splice at frame 138 (5.52 s): off the 50-frame GOP grid (0, 50, 100, 150). Two cues for the same
    // frame must both go out (queued, spaced), a cancel follows, and a cue for a passed point drops.
    let splice = 138 * FRAME_NS;
    link.send(EngineCmd::ForceIdr { at_ns: splice });
    link.send(EngineCmd::Cue {
        cue: cue(7001, splice, 500_000_000),
    });
    link.send(EngineCmd::Cue {
        cue: cue(7002, splice, 500_000_000),
    });
    link.send(EngineCmd::CueCancel {
        event_id: 7002,
        kind: SpliceKind::Out,
        send_by_ns: 2_000_000_000,
    });
    link.send(EngineCmd::Cue {
        cue: cue(7003, 100_000_000, 100_000_000),
    });
    // Wait until the engine has reached ~7.5 s of program, then finish.
    std::thread::sleep(Duration::from_millis(8500));
    link.send(EngineCmd::Finish);
    let st = playout.wait();
    assert_eq!(st.output_restarts, 0);

    let a = analyse(&std::fs::read(&out).unwrap());
    assert!(a.cuei, "PMT needs a CUEI registration descriptor");
    let ids: Vec<u32> = a.cues.iter().map(|c| c.0).collect();
    assert!(
        ids.contains(&7001) && ids.contains(&7002),
        "both cues for one frame are sent: {ids:?}"
    );
    assert!(!ids.contains(&7003), "a cue for a passed splice is dropped");
    assert_eq!(a.cancels, 1, "cancel section");
    let (_, t, adj) = a.cues[0];
    let splice_pts = (t + adj) % (1 << 33);
    let first = a.video.iter().map(|v| v.0).min().unwrap();
    let idx = a
        .video
        .iter()
        .position(|v| v.0 == splice_pts)
        .expect("an access unit at the splice pts");
    assert!(a.video[idx].1, "splice access unit must be an IDR");
    assert_eq!(
        t,
        138 * 3600,
        "pts_time is the timeline time of the splice frame"
    );
    let _ = first;
    let evs = events.lock().unwrap();
    assert!(evs
        .iter()
        .any(|e| matches!(e, EngineEvent::CueDropped { event_id: 7003, .. })));
    assert_eq!(
        evs.iter()
            .filter(|e| matches!(e, EngineEvent::CueSent { .. }))
            .count(),
        3
    );
}
