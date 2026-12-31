# Spike: DVB-TTML subtitle PES through mpegtsmux (issue #37, step 1)

**Verdict: GO**, with one small src-pad probe after `mpegtsmux` (PMT descriptor rewrite + PES
`data_alignment_indicator`). No upstream GStreamer change and no GStreamer newer than the runtime
image is needed.

Regression test: `crates/playout-pipeline/tests/spike_ttml.rs` (CI `ci.yml`, and on Debian trixie /
GStreamer 1.26 in `ci-heavy.yml` job `ttml-spike-trixie`, main/schedule only).

## Question

Can `mpegtsmux` on the runtime image's GStreamer (Debian trixie, 1.26) carry our own DVB-TTML
subtitle PES (ETSI EN 303 560 V1.1.1) on a fixed PID, with the signalling and language the spec
requires in the PMT?

## What EN 303 560 V1.1.1 requires (checked against the ETSI PDF)

| Item | Requirement | Clause |
|---|---|---|
| PMT stream_type | `0x06` (PES private data) | §5.2.1 |
| PMT ES descriptor | `TTML_subtitling_descriptor`: tag `0x7F` (extension), `descriptor_tag_extension` `0x20`, `ISO_639_language_code` (24), `subtitle_purpose` (6), `TTS_suitability` (2), `essential_font_usage_flag`, `qualifier_present_flag`, reserved (2), `dvb_ttml_profile_count` (4, must not be 0), profiles, optional qualifier (32), optional fonts, `text_length` + text | §5.2.1.1 table 1 |
| Profile | `0x00` = default conformance point (EBU-TT-D w/ constraints or IMSC1 Text) | §5.2.1.1 table 5, §5.2.1.2.1 |
| PES header | `stream_id` `0xBD`, `data_alignment_indicator` = 1, `PTS_DTS_flags` = `10` | §5.2.2.1 table 15 |
| PES payload | `PES_data_field`: `segment_mediatime` (48, 100 us units), `num_of_segments` (8, > 0), per segment `segment_type` (8) `segment_length` (16) data, then `CRC_32` | §5.2.2.2.1 table 16 |
| Segment types | `0x01` uncompressed TTML, `0x02` gzip TTML; at most one TTML segment per PES | §5.2.2.2.1 table 17, §5.2.2.2.2 |
| Sparse stream | a TTML segment is active at most 5 s (TMPA); send an empty document (`<tt xml:lang="" xmlns="http://www.w3.org/ns/ttml" />`) if no subtitles for > 5 s | §5.2.3.3, §5.2.3.5 |

Note: unlike EN 300 743 bitmap subtitles there is **no** `data_identifier`/`subtitle_stream_id`
prefix; the PES payload starts directly with `segment_mediatime`.

## What was tried

1. **Pad caps.** `mpegtsmux` has no generic "private PES" input. Candidates in the sink template:
   `meta/x-klv` (stream_type 0x15 + `KLVA` registration: wrong stream_type), `application/x-teletext`
   (0x06 + teletext descriptor 0x56), `subpicture/x-dvb` (0x06 + DVB subtitling descriptor 0x59).
   **`subpicture/x-dvb` on a request pad `sink_<pid>`** gives the right PID, stream_type 0x06,
   stream_id 0xBD, PTS, full PES header, and passes the buffer through untouched (one buffer = one PES).
2. **Native signalling.** The muxer always writes `subtitling_descriptor` 0x59 (type 0x10, pages
   1/0x152) with the language from a `GST_TAG_LANGUAGE_CODE` tag. That is *wrong* for TTML: ffprobe
   identifies the stream as `dvb_subtitle` (bitmap) and a receiver would try to decode it as such.
   There is no property, signal or pad property to add or replace ES descriptors (1.22 through 1.26:
   PMT built in `tsmux.c` from `tsmux_stream_get_es_descrs()` only).
3. **Custom PMT via `GstMpegtsSection` event** (the SCTE-35 path): rejected by reading the source,
   not run. Sections from events are queued as extra SI on their own PID; a PMT section on the PMT PID
   would interleave with the muxer's own PMT (two versions, broken continuity counters).
4. **PMT rewrite probe (works).** A buffer / buffer-list probe on `mpegtsmux` `src` parses each PMT
   TS packet, on the TTML PID removes 0x59, appends the `TTML_subtitling_descriptor`, forces
   stream_type 0x06, recomputes `section_length` and `CRC_32`, pads with 0xFF. Single-packet PMTs only
   (ours is 51 bytes with three streams; the probe refuses rather than corrupts a multi-packet PMT).
5. **Found a muxer bug:** `data_alignment_indicator` is set on the *first* PES of the stream only.
   `tsmux_stream_new()` sets `TSMUX_PACKET_FLAG_PES_DATA_ALIGNMENT` once, and the per-packet reset
   `stream->pi.flags &= TSMUX_PACKET_FLAG_PES_FULL_HEADER` in `tsmux.c` clears it. The same probe sets
   bit 0x04 in PES header byte 6 on every PES start on the TTML PID (no PES CRC to fix;
   idempotent if upstream fixes it).

## Results on GStreamer 1.22 (proven locally, `gst-inspect-1.0 1.22.0`)

`cargo test -p playout-pipeline --test spike_ttml` muxes 6 s of H.264 + AAC + 6 TTML PES (1 s apart,
five ~440-byte documents spanning 3 TS packets each plus the §5.2.3.5 empty document) and demuxes the TS bytes
in the test:

- `native_dvb_sub_pad_carries_ttml_pes_but_signals_dvb_bitmap_subtitles`: every PMT lists PID 0x50,
  stream_type 0x06, descriptor `59 08 73 77 65 10 00 01 01 52` (0x59, "swe"); no 0x7F/0x20. PES
  stream_id 0xBD, PTS on every PES (90000 ticks apart), continuity counters clean, `PES_data_field`
  byte-identical to what was pushed (and its `CRC_32` checks). `data_alignment_indicator` only on
  PES #0 (the bug above, asserted so a fix shows up).
- `pmt_rewrite_signals_ttml_subtitling_descriptor_with_language`: PAT points at PMT PID 0x20; every
  PMT has a valid CRC, PID 0x50 with stream_type 0x06 and exactly
  `7F 08 20 73 77 65 00 01 00 00` (TTML_subtitling_descriptor, "swe", same-lang-dialogue, TTS
  unknown, 1 profile = 0x00, no text); every PES has `data_alignment_indicator`; payload round-trips
  byte for byte; the PID is carried from the start to the last second of the stream.
- Cross-checks on the dumped files (`SPIKE_TTML_DUMP=/tmp/x cargo test ...`): ffprobe 5.1 accepts
  the rewritten PMT (stream 0x50 as `bin_data`, type 0x06; native file shows `dvb_subtitle`,
  language swe), `tsdemux ! fakesink` runs to EOS without errors.

## Expected on 1.24 / 1.26 (source reading, not run locally)

Read from the `1.24` and `1.26` branches of `subprojects/gst-plugins-bad/gst/mpegtsmux/`:

- `subpicture/x-dvb` still maps to `TSMUX_ST_PS_DVB_SUBPICTURE` (`gstbasetsmux.c` 1.24:577,
  1.26:743; sink template `gstmpegtsmux.c` 1.26:131) -> stream_id 0xBD, stream_type 0x06,
  full PES header (`tsmuxstream.c` 1.26:226-233).
- Descriptor still hard-coded 0x59 (`tsmuxstream.c` 1.26:1026-1040); PMT still built only from
  `tsmux_stream_get_es_descrs()` (`tsmux.c` 1.26:1888-1899). No new descriptor API; the 1.26
  `enable-custom-mappings` property only gates VP9/AV1. So the rewrite probe is still needed.
- `data_alignment_indicator`: 1.26 adds `&& stream->cur_buffer_consumed == 0`
  (`tsmuxstream.c` 1.26:751) but keeps the per-packet flag reset (`tsmux.c` 1.26:917/1567/1695,
  also on `main`), so the same first-PES-only behaviour is expected; the probe fix covers it either way.
- 1.26 language tags use ISO 639-2/T (`gst_tag_get_language_code_iso_639_2T`, 1.26:2432) vs /B
  on 1.22; irrelevant once the descriptor is ours (EN 303 560 allows both).
- 1.26 splits non-video PES > 65535 bytes (`tsmuxstream.c` 1.26:553, MR 9925). A TTML segment must
  fit in one PES (§5.2.2.2.2), so the packetiser must cap the PES size (use segment_type 0x02 gzip or
  shorter segments); normal ≤ 5 s documents are a few kB.
- PMT/TS packet format is unchanged, and the probe works on bytes, so it is version-independent.

**Not proven on 1.26:** nothing has executed on 1.26 here (no Docker). The `ci-heavy.yml` job
`ttml-spike-trixie` runs this test in `rust:1-trixie` with Debian's GStreamer 1.26 on main / nightly
(never as a PR check); its first green run is the 1.26 proof. CI `ci.yml` (ubuntu-latest, 1.24)
runs it on every PR.

## Recommendation for step 5 (injection path)

- playout-core (no GStreamer): own EN 303 560 packetiser producing the `PES_data_field` bytes
  (table 16, CRC_32) and the `TTML_subtitling_descriptor` bytes (table 1) from config (language,
  purpose, TTS suitability, profile), like the SCTE-35 encoder (ADR 0001 §13).
- playout-pipeline: one `appsrc` (`subpicture/x-dvb`, `format=time`) per subtitle track linked to
  `mpegtsmux` request pad `sink_<pid>`; one buffer per TTML segment with PTS on the program timeline.
  Since the program pipeline is live, the sparse subtitle pad needs either an empty TTML segment at
  least every 5 s (required anyway by §5.2.3.5) or GAP events so the aggregator never waits on it.
- A probe on `mpegtsmux` `src` (BUFFER and BUFFER_LIST, the muxer pushes lists) that rewrites the
  PMT for the subtitle PID(s) and sets `data_alignment_indicator`; same logic as
  `rewrite_pmt_packet` / `set_pes_data_alignment` in the spike, moved into the crate with unit tests.
  It only edits bytes inside existing packets (packet count and timing unchanged), so CBR padding
  and PCR are unaffected.
- Do not send the language as a tag (it only feeds the 0x59 descriptor we remove).
