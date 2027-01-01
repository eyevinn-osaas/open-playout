# open-playout

[![License](https://img.shields.io/github/license/Eyevinn/open-playout)](LICENSE)
[![Release](https://img.shields.io/github/v/tag/Eyevinn/open-playout?label=release)](https://github.com/Eyevinn/open-playout/tags)

An open-source **playout video server** in Rust and GStreamer. It reads a playlist of
[TAMS](https://github.com/bbc/tams) references and plays it out as one continuous **MPEG-TS over SRT** stream, with a
**WHEP** (WebRTC) endpoint as a confidence monitor that shows what is on air.

```
playlist ► scheduler ► TAMS client ► clip pipelines ► program pipeline ► srtsink ► SRT listener / srt-splice
 ▲ edits (HTTP)                                              └─ tap ► monitor pipeline ► WHEP (WebRTC via TURN)
```

## Highlights

- **Never goes dark.** The SRT output is one persistent pipeline; a missing clip, a slow store or an underrun is
  filled with black and silence and logged, never a stop.
- **Playlists from TAMS.** Frame-accurate items from time ranges of [TAMS](https://github.com/bbc/tams) flows, including
  **live flows** and hard-timed items.
- **Edit while on air.** Insert, remove, replace, take and cut over an HTTP API with optimistic concurrency
  (`ETag` / `If-Match`) and a frozen horizon.
- **SCTE-35.** Splice cues defined on playlist items are generated and injected, with a forced IDR at every splice point.
- **WHEP confidence monitor.** A low-bitrate, fully isolated monitor pipeline with TURN support (relay-only over
  TCP/TLS), so the container needs no UDP port.
- **Simple to run.** CPU only (x264 + AAC), no state on disk, configured by environment variables, packaged for
  Eyevinn Open Source Cloud (Liivo).

**Status: v0.1.1, early release.** See [Limits and known limitations](#limits-and-known-limitations).

**Contents:** [Quick start](#quick-start) · [Playlist format](#playlist-format) · [Control API](#control-api) ·
[SCTE-35](#scte-35) · [WHEP monitor and TURN](#whep-confidence-monitor-and-turn) ·
[Configuration and deployment](#configuration-and-deployment) · [Limits](#limits-and-known-limitations) ·
[Testing](#testing) · [Contributing](#contributing)

Design: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and [ADR 0001](docs/adr/0001-playout-architecture.md).

## Quick start

Container (SRT caller towards a receiver or an [srt-splice](https://github.com/Eyevinn/srt-splice) endpoint):

```sh
docker build -t open-playout .
docker run --rm -p 8080:8080 \
  -e PLAYOUT_SRT_URI='srt://relay.example.com:9000?streamid=playout-1' \
  -e PLAYOUT_PLAYLIST_JSON="$(cat examples/playlist.json)" \
  open-playout
curl -i localhost:8080/ready      # 200 once the pipeline runs
```

A prebuilt image at `ghcr.io/eyevinn/open-playout` is planned for version tags and is not published yet.
Without a playlist the server starts empty (black and silence) and waits for `PUT /playlist`.

From source (Rust stable, GStreamer 1.20+ with the base, good, bad, ugly and libav plugin sets, libnice and libsrt):

```sh
cargo build --release
# receive the stream
gst-launch-1.0 srtsrc uri='srt://:9000?mode=listener' ! tsdemux ! fakesink   # or: ffplay "srt://:9000?mode=listener"
# play
PLAYOUT_SRT_URI='srt://127.0.0.1:9000?streamid=test' \
  cargo run --release -p playout-server -- run --playlist examples/playlist.json
```

`examples/playlist.json` points at a placeholder TAMS store; set the `store` and `flow_id` values to your own
[eyevinn-tams-gateway](https://github.com/Eyevinn/tams-gateway) or other TAMS store. A single local file can be played
with `playout-server play --file clip.ts --srt-uri ... [--loop]` (clip must match the program format).

## Playlist format

```json
{ "id": "evening", "revision": 1, "loop": false, "items": [
  { "id": "a", "title": "Opening",
    "tams": { "store": "https://tams.example.com", "flow_id": "<uuid>", "timerange": "[0:0_30:0)" },
    "scte35": [ { "type": "splice_out", "event_id": 1001, "anchor": "item_end", "offset_ms": -5000,
                  "duration_ms": 120000, "auto_return": true } ] },
  { "id": "b", "start_time": "2026-12-24T20:00:00Z", "on_overrun": "cut",
    "tams": { "store": "https://tams.example.com", "flow_id": "<uuid>", "timerange": "[0:0_60:0)" } },
  { "id": "live", "duration_ms": 600000,
    "tams": { "store": "https://tams.example.com", "flow_id": "<uuid>", "timerange": "[0:0_" } } ] }
```

- `timerange` is a TAMS timerange (`sec:nanosec`, exact integer arithmetic). An open end (`"[0:0_"`) or `live_edge`
  makes a **live item**, which needs a `duration_ms` budget.
- `tams.subtitle_flows` (optional): `[{"flow_id": "<uuid>", "lang": "swe"}]`, DVB-TTML subtitle flows with an ISO 639-2
  language code (3 lowercase letters, unique per item). Validated but not output yet (see Limits).
- Items without `start_time` follow the previous item; with `start_time` (RFC 3339) they are hard-timed. On overrun
  the previous item is cut by default (`PLAYOUT_HARD_TIME_OVERRUN`: `cut`, `extend`, `skip_next`, or per item
  `on_overrun`); an underrun is filled with black.
- Every clip must match the program format (default 1280x720@25, 48 kHz stereo, H.264/AAC in MPEG-TS flows); mismatches
  are rejected or replaced by black/silence, never converted.

### TAMS authentication
`TAMS_AUTH_MODE`: `none` (default), `static` (`TAMS_API_TOKEN` sent as bearer) or `osc` (`OSC_ACCESS_TOKEN` is exchanged
for a short-lived service token). `TAMS_URL` lists the gateway origins a token may be sent to; presigned object URLs
are fetched without credentials. Secrets never appear in playlists or logs.

## Control API

One HTTP port (`HTTP_PORT`, default 8080); the full contract is served at `GET /openapi.json`.

| Endpoint | Purpose |
|---|---|
| `GET /playlist` | Current playlist and `ETag` (its revision) |
| `PUT /playlist`, `PATCH /playlist` | Replace, insert, remove, replace-item, append. `If-Match: <revision>` is mandatory (428 if missing, 409 if stale). Edits touching the frozen horizon (default 10 s) are rejected with 422 unless `take` is requested |
| `POST /take`, `POST /cut` | Put an item on air now / end the on-air item now |
| `GET /status`, `GET /events` | On-air item, next items, fill counters; recent scheduler events |
| `GET /health`, `GET /ready`, `GET /version` | Liveness, readiness (503 until the pipeline runs), version |
| `POST /whep`, `GET /monitor`, `GET /monitor/status` | WHEP monitor, viewer page, monitor status |

`CONTROL_API_TOKEN` (optional) protects the control routes and `/whep` with a bearer token. `MONITOR_VIEW_TOKEN`
(optional) is a view-only token for the monitor (`/monitor/status`, `/monitor/stats`, `/whep`); it never authorises
the control routes. If `CONTROL_API_TOKEN` is unset the API is open and a warning is logged, and the server binds `0.0.0.0` by default (`CONTROL_ADDR`). Errors are
`application/problem+json` with stable codes.

### Who can reach what

The server knows two credentials, both optional static bearer tokens: `CONTROL_API_TOKEN` (everything) and
`MONITOR_VIEW_TOKEN` (view-only: watch the monitor, nothing else). Every route has one scope: `open`, `view` or
`control`. A `view` route accepts either token; a `control` route accepts only `CONTROL_API_TOKEN`.

| Route | Scope | Server: control token | Server: view token | Liivo block (OSC auth gate) |
|---|---|---|---|---|
| `/playlist`, `/take`, `/cut`, `/status`, `/events` | `control` | yes | **no** (401) | **behind the gate**: a browser without a Liivo session is redirected to sign-in before the request reaches the server |
| `/openapi.json` | `open` | open | open | behind the gate |
| `GET /monitor` (viewer page) | `open` | open | open | public |
| `/monitor/status`, `/monitor/stats` (includes the SRT view address) | `view` | yes | yes | public path, token still required |
| `GET`/`OPTIONS /whep` | `open`; TURN credentials `view` | credentials | credentials | public path |
| `POST`/`PATCH`/`DELETE /whep` | `view` | yes | yes | public path, token still required |
| `/health`, `/ready`, `/version` | `open` | open | open | public |

A `view` route is open only when neither token is set. With `MONITOR_VIEW_TOKEN` set and `CONTROL_API_TOKEN` unset,
the `view` routes require the view token while the `control` routes stay open; the server logs a startup warning
for that combination.

The public paths are set in the block's `public-paths` (see [docs/BLOCK.md](docs/BLOCK.md)); `/whep` has to be public
because the viewer page calls it with `fetch()`, which cannot follow the gate's sign-in redirect.

Consequences:
- Give monitor links the view token (`/monitor#token=<MONITOR_VIEW_TOKEN>`), not the control token. A view-token
  holder can watch and manage viewer sessions but gets 401 on playlist edits, `take` and `cut`, with or without the
  gate. Without a view token the monitor needs the control token, and then (without a gate) anyone with the monitor
  link controls the channel.
- A view-token holder sees the SRT view address from `GET /monitor/stats`, including any passphrase in it. Treat the
  view token as a viewer credential and store it as a secret.
- The token in `#token=` is not sent to the server, but it stays in browser history and in copied links, and it cannot
  be revoked for one person. Rotate `MONITOR_VIEW_TOKEN` (or `CONTROL_API_TOKEN`) if a link leaks. Without a token the
  monitor still loads but shows a TURN error, because no TURN credentials are issued.
- The monitor page shows an SRT address to token holders. `MONITOR_SRT_VIEW_URL` is the supported way to publish it.
  The address can carry a passphrase, so store it as a secret; it is only returned with a token (control or view). Unless it is set the
  address is derived from `PlayoutSrtUri`: same host, port and parameters, with `m=publish` turned into `m=request`.
  The page marks a derived address (`srt_view_url_derived` in `GET /monitor/stats`), since viewers can only use it if
  that host is reachable from where they are.

## SCTE-35

Cues are defined per playlist item (`splice_insert` out/in with duration and auto-return, or `time_signal` with
segmentation descriptors), relative to the item start or end. They are sent 5-8 s ahead on a dedicated PID
(`SCTE35_PID`, default 500) with a forced IDR at every splice point and a `splice_null` heartbeat
(`SCTE35_NULL_INTERVAL_MS`). `SCTE35_ENABLED=false` turns it off.

## WHEP confidence monitor and TURN

`/monitor` is a minimal browser viewer; `POST /whep` accepts a recvonly SDP offer (H.264 constrained baseline + Opus).
The monitor is a separate low-bitrate pipeline (default 640x360@15, 800 kbit/s, max 4 viewers) that can not affect
the SRT output.

The platform ingress is HTTP(S) only, so WebRTC media must be **relayed over TCP or TLS TURN**. Set
`WHEP_ICE_TRANSPORT_POLICY=relay` and `WHEP_TURN_URLS=turn:host:3478?transport=tcp` (or `turns:host:5349?transport=tcp`),
with static credentials or a TURN REST secret (`WHEP_TURN_SECRET`). In relay-only mode the server and the answer
contain only relay candidates and the server needs no UDP port at all. `turns:` is handled by an in-process TLS shim
because libnice does not speak real TLS to TURN servers (see the ADR).

If the only TURN server available is UDP-only (for example the OSC uTURN block), `WHEP_TURN_ALLOW_UDP`
(default `true`; set `false` to drop UDP URLs on the server side) works together with the relay policy and a `turn:host:port?transport=udp` URL. The server's own
webrtcbin then allocates over UDP from a normal host-interface socket (the loopback-only local address used for
TCP/TLS forwarding is not forced for UDP), still gathers and answers only relay candidates, and `turn_protocols` /
`selected_pair.relay_protocol` in `GET /monitor/status` report `udp`. Mixed udp/tcp/tls lists work. This needs
**outbound UDP from the container** (no inbound UDP). It is verified against a local coturn (UDP profile,
`scripts/e2e-m4.sh W17`), not in a real browser through OSC uTURN.

## Configuration and deployment

Every setting is an environment variable with a safe default; the full list, with sensitive variables marked, is in
**[docs/BLOCK.md](docs/BLOCK.md)**.

**As a Liivo/OSC block.** The root `Dockerfile` builds a single non-root image with GStreamer and all plugins. Import
the repository in the OSC builder and set the port, public paths, memory and options given in
[docs/BLOCK.md](docs/BLOCK.md#importing-as-a-block); `catalog/service.json` carries the proposed catalog metadata.
Pass sensitive options as `{{secrets.NAME}}` references. The image publishes no UDP port: SRT is outbound (use an
`eyevinn-srt-splice` block as rendezvous) and WebRTC goes through TURN.

## Limits and known limitations

- Early release (v0.1.1): the API and environment names may still change.
- Program format defaults to 1280x720@25, 48 kHz stereo; there is no scaling, frame-rate or audio conversion, so media
  must be prepared in that format. Other formats via `PLAYOUT_FORMAT` have had little testing.
- No separate audio flows (`audio_flows` is rejected); only MPEG-TS (H.264/AAC) and the gateway's muxed multi flows.
- `subtitle_flows` is accepted and validated, but no subtitle PID is output yet (issue #37).
- No persistence: edits are lost on restart, and the initial playlist must be supplied again. A restarted instance comes back with its initial playlist (it keeps no state; `/status` reports
  it as `playlist_source`), and `timeline_origin_unix_ns` in `/status` changes on every new process.
- WHEP: ICE restart is not supported (501); the first viewer starts the monitor encoders (resource growth while
  watched); `turns:` needs the built-in TLS shim; only one H.264/Opus offer shape is accepted.
- Without `CONTROL_API_TOKEN` the control API is unauthenticated.
- Tested with GStreamer 1.26 (the image) and 1.28, libnice 0.1.24 and coturn 4.18. **Not yet validated with a real
  browser on a real network, nor with a range of real SRT receivers or downstream SCTE-35 consumers.**
- Live flows: `head` lookup is verified against a mock gateway only. Thin read-gap margins in some SRT end-to-end scenarios.
- Block sizing: `memory-mib` 2048; 720p25 holds real time on 1 vCPU, 1080p50 needs 2 vCPU (40 s runs with synthetic media;
  other formats not measured, see [docs/BLOCK.md](docs/BLOCK.md#resources-per-format)).

## Testing

```sh
cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
scripts/e2e-m1.sh all quality    # local file to SRT, quality gate (needs ffmpeg, gst-launch; TSDuck optional)
scripts/e2e-m2.sh               # TAMS playlist against a mock gateway
scripts/e2e-m3.sh all           # live edits, live flows, SCTE-35
scripts/e2e-m4.sh               # WHEP monitor and TURN (needs coturn)
```

See [docs/e2e-m2.md](docs/e2e-m2.md), [docs/e2e-m3.md](docs/e2e-m3.md) and [docs/quality-gate.md](docs/quality-gate.md).

## Contributing

Issues and pull requests are welcome. Please keep `cargo fmt`, `cargo clippy -D warnings` and `cargo test --workspace`
green, keep `playout-core` free of GStreamer and network dependencies, and never let a failure stop the SRT output
(fall back to black/silence and log). Report security issues as described in [SECURITY.md](SECURITY.md).

## License

Apache-2.0, see [LICENSE](LICENSE). Parts of the TAMS/OSC client are adapted from
[Eyevinn/strom](https://github.com/Eyevinn/strom) (Apache-2.0).

## About Eyevinn Technology

Eyevinn Technology is an independent consultant firm specialized in video and streaming. Independent in a way that we
are not commercially tied to any platform or technology vendor. As our way to innovate and push the industry forward
we develop proof-of-concepts and tools. The things we learn and the code we write we share with the industry in
[blogs](https://eyevinntechnology.medium.com/) and by open sourcing the code we have written.

Want to know more about Eyevinn and how it is to work here? Contact us via https://www.eyevinn.se.
