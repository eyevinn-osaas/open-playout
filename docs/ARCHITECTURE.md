# Open Playout architecture

A playout server in Rust and GStreamer. It reads a playlist of TAMS references, plays it out continuously as
**MPEG-TS over SRT** (caller mode), and exposes a **WHEP** endpoint as a confidence monitor that shows what is on air.
The decisions behind this are recorded in [ADR 0001](adr/0001-playout-architecture.md); this page is the map.

```
 playlist (file / JSON / URL / PUT)         HTTP control API (axum, one port)
            |                                 /playlist /take /cut /status /events
            v                                 /whep /monitor /health /ready /version /openapi.json
   +--------------------+  decisions                |
   | Scheduler          |<--- edits, take, cut -----+
   | (playout-core,     |
   |  pure state machine|--> resolve windows --> TAMS client --> segment URLs (presigned)
   +---------+----------+
             | start / cut / fill / cues
             v
   +--------------------------------------+
   | Clip pipelines (per item, preloaded) |
   | souphttpsrc ► decodebin ► appsink    |
   +------------------+-------------------+
                      | raw A/V, re-stamped (running offset)
   +------------------v-------------------+      +----------------------------+
   | Program pipeline (always running)    |      | Monitor pipeline (separate) |
   | appsrc ► [black/silence on gaps]     | tap  | shared H.264 + Opus encoders|
   |  ► x264enc / avenc_aac ► mpegtsmux   |=====>| ► one webrtcbin per viewer  |
   |  (+ SCTE-35 PID) ► srtsink (caller)  |      +--------------+--------------+
   +------------------+-------------------+                     | WebRTC media via TURN
                      | MPEG-TS over SRT                        v (TCP/TLS, relay-only)
                      v                                       viewers
        srt-splice / any SRT listener
```

## Principles
- **The output never stops.** One persistent program pipeline owns the SRT output. Clips are decoded in separate,
  preloaded pipelines and pushed in with monotonic re-stamped PTS. A failed or late clip is replaced by black and
  silence; errors are logged and reported as events, never panics.
- **The monitor can not disturb the program.** It is a separate pipeline fed by a non-blocking tap on raw program
  frames. Viewer load, faults and restarts of the monitor have no path into the program threads.
- **Fixed program format, no conversion.** All clips must match the program format (default 1280x720@25, 48 kHz
  stereo); mismatches are rejected or filled, not scaled or rate-converted.
- **Deterministic scheduling.** `playout-core::Scheduler` takes events and a clock value and returns decisions. It has
  no GStreamer or network dependency, so every live edit, take, cut and hard-timed overrun is unit-testable and replayable.
- **Stateless.** Nothing is persisted. The playlist arrives from a file, an environment variable, a URL or the control API.
- **12-factor configuration.** Every setting is an environment variable with a safe default
  ([BLOCK.md](BLOCK.md)); secrets are never logged.

## Crates
| Crate | Responsibility |
|---|---|
| `playout-core` | Playlist model, validation, edit rules, scheduler state machine, SCTE-35 section encoding. No GStreamer, no network. |
| `tams-client` | TAMS HTTP client, timerange arithmetic (exact integer ns), segment resolution, auth modes (static, OSC SAT), credential hygiene. |
| `playout-pipeline` | GStreamer: clip, program, SRT and monitor pipelines; scheduler driver; WHEP monitor actor. |
| `playout-server` | Binary: CLI and environment, axum control API, WHEP signalling and viewer page, TLS shim for `turns:`, exit handling. |

## Playlist and scheduling
- The playlist is a versioned object (`revision`). `PUT`/`PATCH /playlist` change it with mandatory `If-Match: <revision>`
  (missing is 428, stale is 409); the response carries the new revision and the effects of the edit.
- A **frozen horizon** (default 10 s) protects the on-air item, the pre-rolled item and everything starting within the
  horizon. An edit that touches the frozen prefix is rejected with 422 unless it asks for an immediate `take`.
- **Take** puts an item on air at the earliest frame at which its first frame is ready (bounded by a timeout, then
  black); **cut** ends the on-air item now. Both enter the scheduler as events.
- Items are floating (follow the previous end) or **hard-timed** (`start_time`). On overrun the previous item is cut
  (default; per item `on_overrun`: `cut`, `extend`, `skip_next`); on underrun the gap is filled with black. Each decision
  is logged and appears in `GET /events`.
- **Live items** reference open-ended TAMS timeranges or the live edge, with a `duration_ms` budget. One live anchor
  per item; starvation is filled and reported; a long starvation re-anchors at `head - live delay`.
- Segments are resolved lazily in a sliding window (default 20 s ahead), so edits are cheap.

## TAMS access
Playlist items name a store, flow id and timerange; credentials never appear in the playlist.
`TAMS_AUTH_MODE=static` sends `Authorization: Bearer <token>` (or nothing); `osc` exchanges an OSC personal access
token for a short-lived service access token (cached, refreshed before expiry, retried, dropped and re-minted once on 401).
Tokens go only to the gateway origin (allow-list `TAMS_URL`, `TAMS_ALLOW_GATEWAYS`); presigned object URLs are fetched
with a credential-free client. A missing flow or segment (404/empty) is "gone"; other failures are "unknown" and are
retried or skipped in pre-flight, never treated as permanent. Initial scope is MPEG-TS (H.264/AAC) flows and the
gateway's muxed multi flows.

## SCTE-35
Cues are defined on playlist items (`splice_insert` out/in with duration and auto-return, or `time_signal` with
segmentation descriptors), relative to item start or end. `playout-core` turns them into absolute events and encodes
the sections (CRC, golden-vector tested). The pipeline maps timeline time to output PTS and injects them through
`mpegtsmux` on a dedicated PID, sent 5-8 s ahead, with a forced IDR at each splice point and a `splice_null` heartbeat.
Cues are re-derived when an edit changes the frozen window.

## WHEP confidence monitor
- Signalling is in-process (axum): `POST /whep` (SDP offer, 201 with answer and `Location`), `PATCH` (trickle ICE),
  `DELETE`, `OPTIONS`; a minimal viewer page at `/monitor`; status at `GET /monitor/status`.
- One shared low-bitrate encoder pair (default 640x360@15, 800 kbit/s H.264 constrained baseline + Opus), one `webrtcbin`
  per viewer, viewer cap (default 4). Encoders idle when nobody watches.
- **No UDP exposure needed.** With `WHEP_ICE_TRANSPORT_POLICY=relay` the server only gathers relay candidates, over
  TCP or TLS to a TURN server (`turn:host:3478?transport=tcp`, `turns:host:5349?transport=tcp`). TURN REST
  credentials are minted per session. Because libnice cannot do real TLS to a TURN server, `turns:` goes through an
  in-process loopback TLS shim that verifies the server certificate.
- `WHEP_TURN_ALLOW_UDP` (default `true`; relay policy): `turn:` UDP URLs are kept and handed to the server's webrtcbin, so
  libnice allocates over UDP from a host-interface socket (needs outbound UDP, no inbound; the loopback-only local
  address is then not forced). With `false`, UDP URLs are dropped server side. Not verified in a browser via OSC.
- Known gap: ICE restart is not supported (501).

## Process lifecycle
`playout-server run` reads its settings from the environment, starts the program pipeline, the scheduler driver and the
HTTP server. SIGTERM or Ctrl-C drains the output (EOS), then the process exits through `_exit` with a meaningful code
(0 clean stop or end of playlist, 1 failed clips, 2 startup or run error); GLib teardown is deliberately skipped
because of a resolver assertion in some GLib versions. `/ready` answers 503 until the pipeline runs; a failed HTTP
bind never stops the output.

## Testing
Unit and integration tests run with `cargo test --workspace`. End-to-end scenarios live in `scripts/e2e-*.sh` and
`tests/` (mock TAMS gateway, TS analysis, a broadcast quality gate for TR 101 290, H.264, EBU R128 and SCTE-35, a WHEP
test client, a coturn harness). See [e2e-m2.md](e2e-m2.md), [e2e-m3.md](e2e-m3.md) and [quality-gate.md](quality-gate.md).
