//! M3 spike regression (see SPIKE-M3.md): a hand-built splice_insert injected into `mpegtsmux`
//! lands on the SCTE-35 PID (stream_type 0x86, CUEI registration) with `pts_time + pts_adjustment`
//! equal to the PTS of an IDR that was forced on exactly that frame by an upstream force-key-unit.
//!
//! The graph mirrors `program.rs` encoder/muxer settings but runs from videotestsrc/audiotestsrc.
// Newer clippy suggests std APIs newer than our MSRV (1.87).
#![allow(unknown_lints)]
#![allow(clippy::manual_is_multiple_of, clippy::chunks_exact_to_as_chunks)]

use gstreamer as gst;
use gstreamer::glib::translate::from_glib_full;
use gstreamer::prelude::*;
use gstreamer_mpegts_sys as mpegts;
use gstreamer_video as gst_video;
use std::time::Duration;

const SCTE_PID: u16 = 500;
const FRAME_NS: u64 = 40_000_000;

fn crc32_mpeg(d: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in d {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// splice_insert (out_of_network, program splice, splice_time specified), pts_adjustment 0.
fn splice_insert(event_id: u32, pts_time_90k: u64) -> Vec<u8> {
    let mut cmd = event_id.to_be_bytes().to_vec();
    cmd.push(0x7F); // not cancelled
    cmd.push(0x80 | 0x40 | 0x0F); // out_of_network, program_splice_flag, no duration, not immediate
    cmd.push(0xFE | ((pts_time_90k >> 32) as u8 & 1)); // time_specified + reserved + pts[32]
    cmd.extend(((pts_time_90k & 0xFFFF_FFFF) as u32).to_be_bytes());
    cmd.extend([0, 1, 0, 0]); // unique_program_id, avail_num, avails_expected
    let mut s = vec![0xFC];
    let section_length = 11 + cmd.len() + 2 + 4;
    s.push(0x30 | ((section_length >> 8) as u8 & 0x0F));
    s.push(section_length as u8);
    s.push(0); // protocol_version
    s.extend([0, 0, 0, 0, 0]); // encrypted_packet/algo + pts_adjustment = 0
    s.push(0); // cw_index
    let cl = cmd.len() as u16;
    s.extend([0xFF, 0xF0 | ((cl >> 8) as u8 & 0x0F), cl as u8, 0x05]); // tier 0xFFF, cmd length, cmd type
    s.extend(&cmd);
    s.extend(0u16.to_be_bytes()); // descriptor_loop_length
    let crc = crc32_mpeg(&s);
    s.extend(crc.to_be_bytes());
    s
}

#[derive(Debug)]
struct Analysis {
    has_0x86_cuei: bool,
    /// (event_id, pts_time, pts_adjustment) of every splice_insert seen on the SCTE PID.
    cues: Vec<(u32, u64, u64)>,
    /// (pts, is_idr) per video access unit.
    video: Vec<(u64, bool)>,
}

fn analyse(ts: &[u8]) -> Analysis {
    let mut a = Analysis {
        has_0x86_cuei: false,
        cues: vec![],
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
                // PMT: stream_type 0x86 on the SCTE PID and a CUEI registration descriptor
                let sec = &payload[1 + payload[0] as usize..];
                let has_cuei = sec
                    .windows(6)
                    .any(|w| w == [0x05, 0x04, b'C', b'U', b'E', b'I']);
                let pid_hit = sec.windows(3).any(|w| {
                    w[0] == 0x86 && (((w[1] as u16 & 0x1F) << 8) | w[2] as u16) == SCTE_PID
                });
                a.has_0x86_cuei |= has_cuei && pid_hit;
            }
            p if p == SCTE_PID && pusi => {
                let s = &payload[1 + payload[0] as usize..];
                if s[0] == 0xFC && s[13] == 0x05 {
                    let adj = ((s[4] as u64 & 1) << 32)
                        | u32::from_be_bytes([s[5], s[6], s[7], s[8]]) as u64;
                    let id = u32::from_be_bytes([s[14], s[15], s[16], s[17]]);
                    let t = ((s[20] as u64 & 1) << 32)
                        | u32::from_be_bytes([s[21], s[22], s[23], s[24]]) as u64;
                    a.cues.push((id, t, adj));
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

#[test]
fn raw_splice_insert_with_forced_idr_lands_on_the_splice_frame() {
    gst::init().unwrap();
    for f in ["x264enc", "mpegtsmux", "avenc_aac", "filesink"] {
        if gst::ElementFactory::find(f).is_none() {
            eprintln!("skipping: {f} not available");
            return;
        }
    }
    unsafe { mpegts::gst_mpegts_initialize() };
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("spike.ts");
    let desc = format!(
        "videotestsrc is-live=true num-buffers=150 ! video/x-raw,format=I420,width=320,height=180,framerate=25/1 \
         ! x264enc name=venc bitrate=500 pass=cbr tune=zerolatency speed-preset=veryfast key-int-max=50 bframes=0 byte-stream=true aud=true option-string=scenecut=0 \
         ! h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au ! mux. \
         audiotestsrc is-live=true samplesperbuffer=1920 num-buffers=150 ! audio/x-raw,format=F32LE,rate=48000,channels=2 \
         ! audioconvert ! avenc_aac ! aacparse ! mux. \
         mpegtsmux name=mux bitrate=700000 alignment=7 scte-35-pid={SCTE_PID} scte-35-null-interval=0 ! filesink location={}",
        out.display()
    );
    let pipeline = gst::parse::launch(&desc)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let mux = pipeline.by_name("mux").unwrap();
    let venc = pipeline.by_name("venc").unwrap();
    // Re-stamp onto the frame grid, as the engine does (n * 40 ms).
    for src in ["videotestsrc0", "audiotestsrc0"] {
        let n = std::sync::atomic::AtomicU64::new(0);
        pipeline
            .by_name(src)
            .unwrap()
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(gst::PadProbeData::Buffer(b)) = &mut info.data {
                    let i = n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    b.make_mut()
                        .set_pts(gst::ClockTime::from_nseconds(i * FRAME_NS));
                }
                gst::PadProbeReturn::Ok
            });
    }
    // The muxer's video request pad is the one fed by h264parse.
    let vpad = mux
        .sink_pads()
        .into_iter()
        .find(|p| {
            p.name() != "src"
                && p.peer()
                    .and_then(|q| q.parent())
                    .map(|e| e.name().starts_with("capsfilter"))
                    .unwrap_or(false)
        })
        .or_else(|| mux.sink_pads().into_iter().next())
        .unwrap();

    pipeline.set_state(gst::State::Playing).unwrap();
    std::thread::sleep(Duration::from_millis(1000));

    // Splice at frame 78 (3.12 s): not on the natural 50-frame GOP grid (0, 50, 100).
    let splice_ns = 78 * FRAME_NS;
    let rt = gst::ClockTime::from_nseconds(splice_ns);
    // 1. IDR: upstream force-key-unit into the encoder src pad, running time = splice frame PTS.
    let fku = gst_video::UpstreamForceKeyUnitEvent::builder()
        .running_time(rt)
        .all_headers(true)
        .build();
    assert!(venc.static_pad("src").unwrap().send_event(fku));
    // 2. Cue: raw section as an mpegts-section ("scte-sit") event on the muxer's video sink pad.
    // pts_adjustment stays 0 here: the muxer adds its own PTS offset to pts_adjustment.
    let bytes = splice_insert(7001, splice_ns * 90_000 / 1_000_000_000);
    unsafe {
        // gst_mpegts_section_new takes ownership of a g_malloc'ed buffer.
        let p = gst::glib::ffi::g_malloc(bytes.len()) as *mut u8;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let section = mpegts::gst_mpegts_section_new(SCTE_PID, p, bytes.len());
        assert!(!section.is_null());
        let ev: gst::Event = from_glib_full(mpegts::gst_event_new_mpegts_section(section));
        assert!(vpad.send_event(ev));
    }

    let bus = pipeline.bus().unwrap();
    let msg = bus.timed_pop_filtered(
        gst::ClockTime::from_seconds(15),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    pipeline.set_state(gst::State::Null).unwrap();
    assert!(
        matches!(
            msg.as_ref().map(|m| m.view()),
            Some(gst::MessageView::Eos(_))
        ),
        "{msg:?}"
    );

    let a = analyse(&std::fs::read(&out).unwrap());
    assert!(
        a.has_0x86_cuei,
        "PMT must carry stream_type 0x86 on the SCTE PID and a CUEI registration descriptor"
    );
    assert_eq!(a.cues.len(), 1, "{:?}", a.cues);
    let (id, t, adj) = a.cues[0];
    assert_eq!(id, 7001);
    let splice_pts = (t + adj) % (1 << 33);
    let first = a.video.iter().map(|v| v.0).min().unwrap();
    let idx = a
        .video
        .iter()
        .position(|v| v.0 == splice_pts)
        .unwrap_or_else(|| panic!("no access unit at splice pts {splice_pts} (first {first})"));
    assert!(
        a.video[idx].1,
        "access unit at the splice point must be an IDR"
    );
    assert_eq!(
        a.video[idx].0 - first,
        78 * 3600,
        "splice lands on frame 78"
    );
}
