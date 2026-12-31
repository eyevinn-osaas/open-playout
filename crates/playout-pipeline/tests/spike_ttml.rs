//! Issue #37 step 1 spike (see docs/SPIKE-TTML.md): can `mpegtsmux` carry our own DVB-TTML
//! (ETSI EN 303 560 V1.1.1) subtitle PES with the signalling and language the spec requires in
//! the PMT?
//!
//! EN 303 560 requirements checked here:
//! - §5.2.1.1: PMT stream_type 0x06 (PES private data) and a TTML_subtitling_descriptor
//!   (extension descriptor 0x7F, descriptor_tag_extension 0x20, table 1) with ISO_639 language.
//! - §5.2.2.1 table 15: stream_id 0xBD, data_alignment_indicator 1, PTS present.
//! - §5.2.2.2.1 table 16: PES_data_field = segment_mediatime(48) num_of_segments(8)
//!   {segment_type(8) segment_length(16) data} CRC_32. No data_identifier byte.
//!
//! Injection path proven: the TTML PES enters the muxer on a `subpicture/x-dvb` request pad named
//! `sink_<pid>` (stream_type 0x06, stream_id 0xBD, data alignment, payload passed through
//! untouched). The muxer then signals a DVB *bitmap* subtitling_descriptor (0x59), which is wrong
//! for TTML, so a buffer probe on the muxer src pad rewrites the PMT section: drop 0x59 on that
//! PID, append the TTML_subtitling_descriptor, recompute section_length and CRC_32.
//!
//! Both runs (`native` = muxer as is, `rewritten` = with the PMT probe) demux the TS bytes in the
//! test and assert the PES payload round-trips byte for byte.
// Newer clippy suggests std APIs newer than our MSRV (1.87).
#![allow(unknown_lints)]
#![allow(clippy::manual_is_multiple_of, clippy::chunks_exact_to_as_chunks)]

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::sync::{Arc, Mutex};

const TTML_PID: u16 = 0x50;
const LANG: &[u8; 3] = b"swe";
const DOCS: u64 = 6;
const SEC_NS: u64 = 1_000_000_000;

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

/// EN 303 560 §5.2.2.2.1 table 16 with one uncompressed TTML segment (segment_type 0x01, §5.2.2.2.3).
/// Stand-in for the playout-core packetiser of step 2.
fn pes_data_field(mediatime_100us: u64, doc: &[u8]) -> Vec<u8> {
    let mut f = mediatime_100us.to_be_bytes()[2..].to_vec(); // 48 bits
    f.push(1); // num_of_segments
    f.push(0x01); // segment_type: uncompressed TTML document
    f.extend((doc.len() as u16).to_be_bytes());
    f.extend(doc);
    let crc = crc32_mpeg(&f);
    f.extend(crc.to_be_bytes());
    f
}

/// EN 303 560 §5.2.1.1 table 1: language, subtitle_purpose 0x00 (same-lang-dialogue),
/// TTS_suitability 0x0 (unknown), no fonts, no qualifier, one profile 0x00 (default
/// conformance point, §5.2.1.2.1), empty text.
fn ttml_subtitling_descriptor(lang: &[u8; 3]) -> Vec<u8> {
    let mut body = vec![0x20]; // descriptor_tag_extension
    body.extend(lang);
    body.push(0x00 << 2); // subtitle_purpose(6) | TTS_suitability(2)
    body.push(0x01); // essential_font_usage 0, qualifier_present 0, reserved 00, profile_count 1
    body.push(0x00); // dvb_ttml_profile: default conformance point
    body.push(0); // text_length
    let mut d = vec![0x7F, body.len() as u8];
    d.extend(body);
    d
}

fn ttml_doc(i: u64) -> Vec<u8> {
    if i == 3 {
        // §5.2.3.5: the recommended empty document (fits a single TS packet).
        return br#"<tt xml:lang="" xmlns="http://www.w3.org/ns/ttml" />"#.to_vec();
    }
    // Large enough to span several TS packets.
    let mut s = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?><tt xmlns="http://www.w3.org/ns/ttml" xmlns:tts="http://www.w3.org/ns/ttml#styling" xml:lang="sv"><body><div>"#,
    );
    for k in 0..4 {
        s.push_str(&format!(
            r#"<p begin="{i}.{k}s" end="{i}.{}s">Undertext {i}/{k}: räksmörgås åäö</p>"#,
            k + 5
        ));
    }
    s.push_str("</div></body></tt>");
    s.into_bytes()
}

/// Rewrites every single-packet PMT in `pkt` so the ES entry for `pid` carries stream_type 0x06,
/// no 0x59 descriptor and `extra` appended. Returns false if a PMT could not be rewritten.
fn rewrite_pmt_packet(pkt: &mut [u8], pmt_pid: u16, pid: u16, extra: &[u8]) -> bool {
    let p = ((pkt[1] as u16 & 0x1F) << 8) | pkt[2] as u16;
    if p != pmt_pid || pkt[1] & 0x40 == 0 {
        return true;
    }
    let afc = (pkt[3] >> 4) & 3;
    let mut off = 4;
    if afc & 2 != 0 {
        off += 1 + pkt[4] as usize;
    }
    let start = off + 1 + pkt[off] as usize; // pointer_field
    let sec = &pkt[start..];
    if sec[0] != 0x02 {
        return true;
    }
    let slen = (((sec[1] as usize) & 0x0F) << 8) | sec[2] as usize;
    if 3 + slen > sec.len() {
        return false; // PMT spans packets: not handled by the spike
    }
    let pil = (((sec[10] as usize) & 0x0F) << 8) | sec[11] as usize;
    let mut out = sec[..12 + pil].to_vec();
    let mut i = 12 + pil;
    let end = 3 + slen - 4;
    while i + 5 <= end {
        let mut st = sec[i];
        let epid = ((sec[i + 1] as u16 & 0x1F) << 8) | sec[i + 2] as u16;
        let eil = (((sec[i + 3] as usize) & 0x0F) << 8) | sec[i + 4] as usize;
        let descs = &sec[i + 5..i + 5 + eil];
        let mut nd: Vec<u8> = Vec::new();
        if epid == pid {
            st = 0x06;
            let mut j = 0;
            while j + 2 <= descs.len() {
                let l = 2 + descs[j + 1] as usize;
                if descs[j] != 0x59 && descs[j] != 0x7F {
                    nd.extend(&descs[j..j + l]);
                }
                j += l;
            }
            nd.extend(extra);
        } else {
            nd.extend(descs);
        }
        out.push(st);
        out.extend(&sec[i + 1..i + 3]);
        out.push(0xF0 | ((nd.len() >> 8) as u8 & 0x0F));
        out.push(nd.len() as u8);
        out.extend(nd);
        i += 5 + eil;
    }
    let new_slen = out.len() - 3 + 4;
    out[1] = (out[1] & 0xF0) | ((new_slen >> 8) as u8 & 0x0F);
    out[2] = new_slen as u8;
    let crc = crc32_mpeg(&out);
    out.extend(crc.to_be_bytes());
    if start + out.len() > 188 {
        return false;
    }
    pkt[start..start + out.len()].copy_from_slice(&out);
    pkt[start + out.len()..].fill(0xFF);
    true
}

/// mpegtsmux sets data_alignment_indicator only on the first PES of a stream: the flag is set
/// once in `tsmux_stream_new` and cleared by the per-packet `pi.flags &= PES_FULL_HEADER` reset
/// in tsmux.c (1.22 through main). Every TTML PES starts a segment (one buffer = one PES), so set
/// it on every PES start on `pid`. Idempotent if the muxer is ever fixed.
fn set_pes_data_alignment(pkt: &mut [u8], pid: u16) {
    let p = ((pkt[1] as u16 & 0x1F) << 8) | pkt[2] as u16;
    if p != pid || pkt[1] & 0x40 == 0 {
        return;
    }
    let afc = (pkt[3] >> 4) & 3;
    let mut off = 4;
    if afc & 2 != 0 {
        off += 1 + pkt[4] as usize;
    }
    if afc & 1 != 0 && off + 9 <= 188 && pkt[off..off + 4] == [0, 0, 1, 0xBD] {
        pkt[off + 6] |= 0x04;
    }
}

#[derive(Debug, Default)]
struct Pmt {
    crc_ok: bool,
    /// (stream_type, descriptors) for TTML_PID, if listed.
    ttml: Option<(u8, Vec<u8>)>,
}

#[derive(Debug)]
struct Pes {
    /// Index of the TS packet with payload_unit_start_indicator.
    start_packet: usize,
    stream_id: u8,
    data_alignment: bool,
    pts: Option<u64>,
    payload: Vec<u8>,
}

#[derive(Debug, Default)]
struct Analysis {
    packets: usize,
    pmt_pid: Option<u16>,
    pmts: Vec<Pmt>,
    /// Every PES on TTML_PID.
    pes: Vec<Pes>,
    cc_errors: usize,
}

fn analyse(ts: &[u8]) -> Analysis {
    let mut a = Analysis::default();
    let mut pmt_pid = None;
    let mut cur: Option<(usize, Vec<u8>)> = None;
    let mut last_cc: Option<u8> = None;
    let finish = |cur: &mut Option<(usize, Vec<u8>)>, a: &mut Analysis| {
        if let Some((idx, p)) = cur.take() {
            assert_eq!(p[..3], [0, 0, 1], "PES start code");
            let len = u16::from_be_bytes([p[4], p[5]]) as usize;
            let hl = p[8] as usize;
            let pts = (p[7] & 0x80 != 0).then(|| {
                let q = &p[9..14];
                (((q[0] >> 1) & 7) as u64) << 30
                    | (q[1] as u64) << 22
                    | ((q[2] >> 1) as u64) << 15
                    | (q[3] as u64) << 7
                    | (q[4] >> 1) as u64
            });
            let end = if len == 0 { p.len() } else { 6 + len };
            assert!(end <= p.len(), "truncated PES");
            a.pes.push(Pes {
                start_packet: idx,
                stream_id: p[3],
                data_alignment: p[6] & 0x04 != 0,
                pts,
                payload: p[9 + hl..end].to_vec(),
            });
        }
    };
    for (n, pkt) in ts.chunks_exact(188).enumerate() {
        assert_eq!(pkt[0], 0x47);
        a.packets += 1;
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
        if pid == 0 && pusi {
            let s = &payload[1 + payload[0] as usize..];
            // first program entry after the 8-byte header
            pmt_pid = Some(((s[10] as u16 & 0x1F) << 8) | s[11] as u16);
        } else if Some(pid) == pmt_pid && pusi {
            let s = &payload[1 + payload[0] as usize..];
            let slen = (((s[1] as usize) & 0x0F) << 8) | s[2] as usize;
            let sec = &s[..3 + slen];
            let mut pmt = Pmt {
                crc_ok: crc32_mpeg(sec) == 0,
                ttml: None,
            };
            let pil = (((sec[10] as usize) & 0x0F) << 8) | sec[11] as usize;
            let mut i = 12 + pil;
            while i + 5 <= sec.len() - 4 {
                let epid = ((sec[i + 1] as u16 & 0x1F) << 8) | sec[i + 2] as u16;
                let eil = (((sec[i + 3] as usize) & 0x0F) << 8) | sec[i + 4] as usize;
                if epid == TTML_PID {
                    pmt.ttml = Some((sec[i], sec[i + 5..i + 5 + eil].to_vec()));
                }
                i += 5 + eil;
            }
            a.pmts.push(pmt);
        } else if pid == TTML_PID {
            let cc = pkt[3] & 0x0F;
            if let Some(l) = last_cc {
                if (l + 1) & 0x0F != cc {
                    a.cc_errors += 1;
                }
            }
            last_cc = Some(cc);
            if pusi {
                finish(&mut cur, &mut a);
                cur = Some((n, Vec::new()));
            }
            if let Some((_, p)) = cur.as_mut() {
                p.extend_from_slice(payload);
            }
        }
    }
    finish(&mut cur, &mut a);
    a.pmt_pid = pmt_pid;
    a
}

/// Muxes 6 s of H.264/AAC test signal plus one TTML PES per second on `TTML_PID`.
fn run(rewrite: bool) -> Option<(Analysis, Vec<Vec<u8>>)> {
    gst::init().unwrap();
    for f in ["x264enc", "mpegtsmux", "avenc_aac", "appsink"] {
        if gst::ElementFactory::find(f).is_none() {
            eprintln!("skipping: {f} not available");
            return None;
        }
    }
    let frames = DOCS * 25;
    let desc = format!(
        "videotestsrc num-buffers={frames} ! video/x-raw,format=I420,width=320,height=180,framerate=25/1 \
         ! x264enc bitrate=500 tune=zerolatency speed-preset=ultrafast key-int-max=25 bframes=0 \
         ! h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au ! mux. \
         audiotestsrc samplesperbuffer=1920 num-buffers={frames} ! audio/x-raw,format=F32LE,rate=48000,channels=2 \
         ! audioconvert ! avenc_aac ! aacparse ! mux. \
         appsrc name=subs format=time caps=subpicture/x-dvb ! mux.sink_{TTML_PID} \
         mpegtsmux name=mux alignment=7 ! appsink name=out sync=false"
    );
    let pipeline = gst::parse::launch(&desc)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let mux = pipeline.by_name("mux").unwrap();
    let subs = pipeline
        .by_name("subs")
        .unwrap()
        .downcast::<gst_app::AppSrc>()
        .unwrap();
    let out = pipeline
        .by_name("out")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();

    if rewrite {
        let extra = ttml_subtitling_descriptor(LANG);
        mux.static_pad("src").unwrap().add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |_, info| {
                let fix = |b: &mut gst::BufferRef| {
                    let mut map = b.map_writable().unwrap();
                    assert_eq!(map.len() % 188, 0, "whole TS packets per buffer");
                    for pkt in map.chunks_exact_mut(188) {
                        // mpegtsmux default PMT PID for program 1 is 0x20 (asserted via the PAT).
                        assert!(
                            rewrite_pmt_packet(pkt, 0x20, TTML_PID, &extra),
                            "PMT rewrite failed"
                        );
                        set_pes_data_alignment(pkt, TTML_PID);
                    }
                };
                match &mut info.data {
                    Some(gst::PadProbeData::Buffer(b)) => fix(b.make_mut()),
                    Some(gst::PadProbeData::BufferList(l)) => {
                        l.make_mut().foreach_mut(|mut b, _| {
                            fix(b.make_mut());
                            std::ops::ControlFlow::Continue(Some(b))
                        });
                    }
                    _ => {}
                }
                gst::PadProbeReturn::Ok
            },
        );
    }

    let ts = Arc::new(Mutex::new(Vec::<u8>::new()));
    let ts2 = ts.clone();
    out.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let s = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let b = s.buffer().unwrap().map_readable().unwrap();
                ts2.lock().unwrap().extend_from_slice(&b);
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );

    pipeline.set_state(gst::State::Playing).unwrap();
    // Language as a stream tag: the muxer puts it in its own (0x59) descriptor.
    let tags = {
        let mut t = gst::TagList::new();
        t.get_mut()
            .unwrap()
            .add::<gst::tags::LanguageCode>(&"swe", gst::TagMergeMode::Replace);
        t
    };
    subs.static_pad("src")
        .unwrap()
        .push_event(gst::event::Tag::new(tags));
    let mut sent = Vec::new();
    for i in 0..DOCS {
        let field = pes_data_field(i * 10_000, &ttml_doc(i));
        let mut buf = gst::Buffer::from_slice(field.clone());
        {
            let b = buf.get_mut().unwrap();
            b.set_pts(gst::ClockTime::from_nseconds(i * SEC_NS));
            b.set_duration(gst::ClockTime::from_nseconds(SEC_NS));
        }
        subs.push_buffer(buf).unwrap();
        sent.push(field);
    }
    subs.end_of_stream().unwrap();

    let bus = pipeline.bus().unwrap();
    let msg = bus.timed_pop_filtered(
        gst::ClockTime::from_seconds(30),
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
    let ts = ts.lock().unwrap().clone();
    if let Ok(p) = std::env::var("SPIKE_TTML_DUMP") {
        std::fs::write(
            format!("{p}-{}.ts", if rewrite { "rewritten" } else { "native" }),
            &ts,
        )
        .unwrap();
    }
    Some((analyse(&ts), sent))
}

/// `aligned_upto` = index of the first PES that must not carry data_alignment_indicator
/// (`None`: every PES must carry it).
fn assert_pes_round_trip(a: &Analysis, sent: &[Vec<u8>], aligned_upto: Option<usize>) {
    assert_eq!(a.cc_errors, 0, "continuity on the TTML PID");
    assert_eq!(a.pes.len(), sent.len(), "one PES per document");
    let mut prev_pts = None;
    for (n, (pes, want)) in a.pes.iter().zip(sent).enumerate() {
        assert_eq!(pes.stream_id, 0xBD, "stream_id private_stream_1 (table 15)");
        let want_aligned = aligned_upto.is_none_or(|k| n < k);
        assert_eq!(
            pes.data_alignment, want_aligned,
            "data_alignment_indicator on PES {n} (table 15)"
        );
        let pts = pes.pts.expect("PTS present (table 15)");
        if let Some(p) = prev_pts {
            assert_eq!(pts - p, 90_000, "PTS follows the buffer timestamps");
        }
        prev_pts = Some(pts);
        assert_eq!(
            &pes.payload, want,
            "PES_data_field round-trips byte for byte"
        );
        assert_eq!(crc32_mpeg(&pes.payload), 0, "CRC_32 over PES_data_field");
    }
    // Present for the whole stream: first PES early, last PES in the final second.
    let first = a.pes.first().unwrap().start_packet;
    let last = a.pes.last().unwrap().start_packet;
    assert!(
        first < a.packets / 10,
        "first TTML PES at packet {first} of {}",
        a.packets
    );
    assert!(
        last > a.packets * 7 / 10,
        "last TTML PES at packet {last} of {}",
        a.packets
    );
}

#[test]
fn native_dvb_sub_pad_carries_ttml_pes_but_signals_dvb_bitmap_subtitles() {
    let Some((a, sent)) = run(false) else { return };
    // Muxer limitation (see set_pes_data_alignment): only the first PES is marked aligned.
    assert_pes_round_trip(&a, &sent, Some(1));
    assert!(a.pmts.len() > 2, "{} PMTs", a.pmts.len());
    eprintln!(
        "native ES descriptors on PID {TTML_PID:#x}: {:02x?}",
        a.pmts[0].ttml.as_ref().map(|t| &t.1)
    );
    for pmt in &a.pmts {
        assert!(pmt.crc_ok);
        let (st, d) = pmt.ttml.as_ref().expect("TTML PID listed in every PMT");
        assert_eq!(*st, 0x06);
        // subtitling_descriptor (EN 300 468 §6.2.42): what the muxer writes on its own.
        assert_eq!(d[0], 0x59, "muxer signals DVB bitmap subtitles");
        assert_eq!(&d[2..5], LANG, "language from the stream tag");
        assert!(
            !d.windows(2).any(|w| w == [0x7F, 0x20]),
            "no TTML descriptor natively"
        );
    }
}

#[test]
fn pmt_rewrite_signals_ttml_subtitling_descriptor_with_language() {
    let Some((a, sent)) = run(true) else { return };
    assert_eq!(a.pmt_pid, Some(0x20), "PMT PID the probe rewrites");
    assert_pes_round_trip(&a, &sent, None);
    assert!(a.pmts.len() > 2, "{} PMTs", a.pmts.len());
    let want = ttml_subtitling_descriptor(LANG);
    assert_eq!(
        want,
        [0x7F, 0x08, 0x20, b's', b'w', b'e', 0x00, 0x01, 0x00, 0x00]
    );
    for pmt in &a.pmts {
        assert!(pmt.crc_ok, "rewritten PMT CRC_32");
        let (st, d) = pmt.ttml.as_ref().expect("TTML PID listed in every PMT");
        assert_eq!(*st, 0x06, "stream_type PES private data (§5.2.1)");
        assert_eq!(d, &want, "only the TTML_subtitling_descriptor (§5.2.1.1)");
    }
}
