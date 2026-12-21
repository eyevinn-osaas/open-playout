# ADR 0001: Playout server architecture

- Status: Accepted (2026-12-17)
- Date: 2026-12-17
- Deciders: Eyevinn Technology

## Context
We want an open source playout video server that reads a playlist whose items
reference media in a TAMS (Time-addressable Media Store), plays it out as a
continuous MPEG-TS stream over SRT, and offers a WHEP endpoint as a confidence
monitor. Output must never glitch between items; the monitor must show what is
actually on air without being able to disturb it.

Constraints: Rust (stable; 1.87 is the tested MSRV) and GStreamer (developed against 1.28,
the container image ships the distribution's 1.26; the code needs 1.20 or newer).
The `whepserversrc` element is not available in our GStreamer install; `srtsink`,
`mpegtsmux` and `webrtcbin` are.

## Decision
1. **Language/stack:** Rust with gstreamer-rs, tokio and axum.
2. **Persistent program pipeline.** One always-running pipeline
   (`appsrc` → encode → `mpegtsmux` → `srtsink`) owns the output. Clips are decoded
   in separate, preloaded clip pipelines and pushed into the program pipeline with
   re-stamped, monotonic PTS. On underflow or clip failure the program pipeline
   inserts black and silence; the TS stream never stops.
3. **Fixed program format** (e.g. 1080p25, 48 kHz stereo). All clips are normalised.
4. **TAMS as the media source.** Playlist items carry `store`, `flow_id`, optional
   audio flow ids and a TAMS `timerange`. A dedicated `tams-client` crate resolves
   them to ordered segments via presigned URLs, with trimming of first/last segment
   and URL refresh on expiry.
5. **Transport:** MPEG-TS over SRT, **caller mode only**. No UDP port is exposed on the
   block, so the output dials out to an `srt-splice` block (`eyevinn-srt-splice`) which
   pairs sender and receiver on one public UDP port by `streamid`. The relay forwards
   packets without terminating SRT, so latency negotiation and encryption stay end to
   end (the relay never sees the passphrase). Config: splice host/port, `streamid`,
   latency, optional passphrase. Listener/rendezvous modes are out of scope.
6. **Confidence monitor:** WHEP endpoint implemented in-process (axum signalling +
   `webrtcbin`). A separate low-bitrate H.264 + Opus branch tees off the program
   output after the program is formed, so the monitor sees the same content as the
   SRT output. Monitor failures or viewer load must not affect the program output
   (viewer cap, drop policy).
7. **Standalone, CPU-only.** No dependency on Strom or any GPU; encoding uses software codecs
   (x264/AAC) so the block runs on plain CPU tiers.
8. **Repository:** code, ADRs and architecture docs live in this repo (Apache-2.0).
9. **Crates:** `playout-core` (model, no GStreamer/network), `tams-client`,
   `playout-pipeline`, `playout-server`.

10. **Deployable as a Liivo block.** The server must be packageable as a service block in
   the Liivo/OSC catalog (kind `instance`, as e.g. `eyevinn-srt-whep`). Design rules:
   - Single OCI image (multi-stage build, GStreamer runtime + plugins), **non-root**,
     no sudo/Docker-in-Docker, small enough for the platform memory limits.
   - **12-factor configuration**: every setting is an environment variable
     (SRT mode/host/port/latency/passphrase, program format, TAMS store + credentials,
     STUN/TURN settings, playlist source, HTTP port). Each catalog option maps to one
     env var; sensitive ones (SRT passphrase, TAMS token, TURN secret) are passed as
     `{{secrets.NAME}}` references and never logged. Every option also needs a safe default.
   - **Stateless instance**: playlist comes from a URL/TAMS/API (no local disk state);
     playlist can be replaced at runtime via the control API.
   - **Platform-friendly HTTP surface** on one port: control API, WHEP endpoint,
     viewer, `/health` (liveness) and `/ready`, a version endpoint, OpenAPI spec,
     and a configurable public-path scheme (what is reachable without auth).
   - **Network reality:** the platform ingress is HTTP(S) only; **no UDP exposure**
     (confirmed). SRT output uses caller mode towards an `srt-splice` block (decision 5);
     WebRTC media goes via TURN (decision 6).
   - Composes with other blocks: playlist/media from `eyevinn-tams-gateway`, SRT output
     via `eyevinn-srt-splice`, observability via Grafana.
   - Catalog metadata ships in the code repo: description, license (Apache-2.0),
     repo URL, icon, option list, documentation.
   - Resource limits: srt-splice runs at 512 MiB; two encoders need more. The block proposes 1024 MiB
     (idle black fill measured at about 45 MiB; not yet measured with real media). See `docs/BLOCK.md`.

11. **No format or frame-rate conversion (initially).** All clips must already match the
    program format (resolution, frame rate, codec profile, audio rate/channels). The TAMS
    flow attributes (`frame_width`, `frame_height`, `frame_rate`, codec, sample rate) are
    checked when a playlist is loaded or edited; mismatching items are rejected
    (or marked failed and filled, per policy) rather than converted. We still decode and
    re-encode the program (needed for gapless joins, SCTE-35 splice points on IDR frames
    and the monitor branch) but never scale or rate-convert. A later ADR may add
    conversion or a passthrough/remux fast path.
12. **Live-edge and late playlist changes are first-class from the start.**
    - The playlist is a **versioned, mutable object** (`revision`). Changes arrive over the
      control API: replace, insert, remove, replace-item, append; optimistic concurrency
      (`If-Match: revision`, mandatory: missing = 428, stale = 409), atomic apply. The control API token
      is optional (`CONTROL_API_TOKEN`; unset = no API auth and a startup warning). No persistence: the
      instance is stateless, edits are lost on restart (M3 owner decisions).
    - A **frozen horizon** (default ≈ 10 s, configurable) around the on-air item and the
      pre-rolled next item: edits only affect items beyond it; an edit touching frozen
      items is rejected (422) unless an explicit immediate **take/cut** is requested.
    - Items may have a fixed `start_time` (hard-timed) or float (follow the previous end).
      If the previous item overruns/underruns a hard-timed item the policy is explicit
      (cut on overrun by default, fill with black/slate on underrun; global policy with per-item
      `on_overrun` override); every decision is logged and emitted as an event.
    - Scheduler resolves TAMS segments **lazily in a sliding window**, never the whole
      playlist upfront, so edits are cheap. Items may reference **live flows** (open
      ended timerange / live edge): segments are followed as they appear; late segments
      trigger fill and are reported.
    - Scheduling logic lives in `playout-core` as a pure state machine (revision +
      clock in, decisions out) so it can be tested deterministically.
13. **SCTE-35 created from the playlist and injected into the TS.** Playlist items carry
    cue definitions (offset from item start/end, `splice_insert` out/in with duration and
    auto-return, or `time_signal` with segmentation descriptors e.g. provider
    placement opportunity start/end, event id, UPID). `playout-core` turns them into
    absolute cue events **and encodes the SCTE-35 sections as pure bytes** (CRC, golden-vector tested,
    no GStreamer needed); `playout-pipeline` only maps timeline time to output PTS and injects them
    through `mpegtsmux` (verified locally: `scte-35-pid`, `scte-35-null-interval` exist).
    Rules: cues are sent a configurable pre-roll ahead (default ≈ 5–8 s) with correct
    `pts_adjustment`/splice_time against output PTS; the encoder is forced to an IDR at
    each splice point; cues are re-derived (and un-sent ones cancelled) when the playlist
    revision changes inside the horizon; a heartbeat (NULL) is optional. Passthrough of
    SCTE-35 from source media is out of scope.
14. **TAMS integration follows the Eyevinn precedent** (Open Replay and Strom, both
    consuming `eyevinn-tams-gateway`). Reference code to port/adapt (Apache-2.0, credit
    in headers): `Eyevinn/strom` → `backend/src/tams/{client,auth}.rs`,
    `backend/src/client_auth.rs`, `backend/src/osc/mod.rs`,
    `backend/src/blocks/builtin/mediaplayer/replay/source/tams.rs`; and
    `Eyevinn/open-replay` → `src/lib/{tams,osc-token,streams}.ts`.
    - **Two auth modes** (`TAMS_AUTH_MODE=osc|static`): `static` sends
      `Authorization: Bearer <API_TOKEN>` (or nothing for an open/gated local gateway);
      `osc` mints a short-lived **Service Access Token (SAT)** from the OSC Personal
      Access Token (`OSC_ACCESS_TOKEN`): `POST https://token.svc.prod.osaas.io/servicetoken`
      with header `x-pat-jwt: Bearer <PAT>` and body `{"serviceId": "..."}` → `{token, expiry}`.
      The SAT is cached per (PAT, serviceId) and refreshed well before expiry (Strom: ~50 min
      with a 5 min margin; Open Replay caps at 10 min); the token service is flaky, so
      retry (5 × 0.8 s); on 401 drop the cached SAT and retry once.
      `serviceId` is derived from the gateway host (`*.eyevinn-tams-gateway.*.osaas.io`) unless set.
    - **Header caveat:** Strom sends the SAT as `Authorization: Bearer`, Open Replay as
      `x-jwt: Bearer`; the gateway README says the ingress gate reads `Authorization`.
      QA must verify against a real gateway; implement `Authorization` first, `x-jwt` as fallback.
    - **Credential hygiene:** credentials go only to the gateway origin (refuse cross-origin
      `Link`/redirects; a SAT only to an HTTPS OSC host of that service or an explicit
      allow-list). Presigned object URLs are fetched with a separate client and **no**
      credentials. Secrets are never in the playlist or logs; the playlist only names the store.
    - **Reading flows/segments:** `GET /flows/{id}` for `essence_parameters.frame_rate`,
      codec, container, and multi flows (`format: urn:x-nmos:format:multi`, `flow_collection`
      members with `container_mapping.audio_track` give audio channels). `GET
      /flows/{id}/segments?timerange=[..)` (TAI `sec:nanosec`, exact integer ns arithmetic, no
      floats) with `get_urls`, `ts_offset`, `object_timerange` (ask with
      `include_object_timerange=true` for sub-object trimming), `limit`, `reverse_order`, and
      paging via `X-Paging-NextKey`/`Link rel=next`. A truncated listing is an error, never a
      partial result.
    - **Live edge:** gateway long-poll extension `newer_than=<ts_end>&wait_ms=<ms>` holds the
      first page until a newer segment exists (ignored by stores that don't know it, so
      fall back to polling). Used for live-flow items (§12).
    - **Error semantics:** 404/empty = *gone* (item invalid, 409 on playlist edit naming the
      item); any other failure (token, network, 5xx) = *unknown* (retry/skip the pre-check, don't
      reject). A presigned URL whose object is deleted means retention removed the segment.
    - **Pre-flight validation** on playlist PUT/PATCH: each item's flow exists, has segments, and
      covers the requested timerange; and its format matches the program format (§11).
    - Initial scope: MPEG-TS (H.264/AAC) flows and the gateway's muxed multi flows;
      other containers are out of scope for now.

## Alternatives considered
- **Build the playout as a control layer on Strom** (Eyevinn's GStreamer/Rust flow engine; Open
  Live and Open Replay are built on it). **Rejected (decided by the owner):** Open Playout is
  fully standalone. Strom targets GPU-backed workloads; playout needs no GPU (CPU encode, x264),
  so we avoid the dependency, its block model and its release cycle. We only *borrow patterns*
  from Strom/Open Replay for TAMS/OSC auth (Apache-2.0 code, credited) - no runtime or build
  dependency on Strom.
- **Pipeline per clip, switching with `input-selector`/`concat`:** simpler, but
  timestamp discontinuities and SRT/mux restarts risk visible glitches.
- **ffmpeg-based playout:** mature, but weaker programmatic control of gapless
  transitions and no native fit for the Rust/GStreamer ecosystem we want.
- **`whepserversrc` (gst-plugins-rs):** less code, but not installed here and
  couples the monitor to the program pipeline lifecycle. Revisit if it ships in our target distro.
- **Monitor from SRT output re-decoded:** exact but adds latency and CPU; rejected for now.

## Consequences
- Live edits and SCTE-35 both depend on a deterministic scheduler and frame-accurate splice points: more design up front, fewer surprises later.
- Re-stamping and A/V sync across clip boundaries is the main technical risk; it needs early prototyping (milestone 1–2).
- Encoding happens once for SRT and once (low bitrate) for the monitor, costing CPU.
- Owning WHEP signalling means we maintain it, but we control lifecycle and isolation.
- TURN adds an external dependency (e.g. coturn) and relay bandwidth cost per viewer; the viewer cap must account for relayed sessions. QA needs a TURN-forced test (relay-only ICE policy).
- Block packaging constrains the design (env-only config, non-root, stateless, HTTP-only ingress) from day one; CPU/memory sizing of two encoders must fit a block tier.
- Remaining open questions: block memory sizing under real media load; passthrough/remux fast path vs always re-encode; fallback policy when a hard-timed item collides with an overrun; SAT refresh mechanism on OSC; TAMS flows with non-TS containers; SCTE-35 ad-break confirmation/feedback loop.
- The no-conversion rule shifts format responsibility to media preparation (ingest into TAMS must produce the program format).

## Amendments

### M3 (live edits, live flows, SCTE-35)
- **One sequencer.** `playout-core::Scheduler` is a pure state machine: the caller owns the clock and feeds
  `handle(now_ns, event)`; decisions come out (`Start`, `CutTo`, `FillStarted`, `ResolveWindow`, `EditApplied`,
  cue events ...). The pipeline driver runs it on a single scheduler thread, so mutating HTTP calls return only after
  the scheduler applied or rejected them. Edits, take and cut are events, so an incident can be replayed from
  `(config, playlist, [(now_ns, event)])`. Timeline times are quantised to the program frame grid (exact rational
  frame rate, no drift). Wall time enters only through `timeline_origin_unix_ns` for hard-timed items.
- **Frozen horizon** = on-air item + pre-rolled item + every item starting within the horizon. Invariant checked at
  startup: SCTE-35 pre-roll (5000..=8000 ms) is shorter than the horizon, so cues are only sent for frozen items.
- **Take/cut:** `take(item)` truncates the on-air item and puts the target on air at the earliest frame at which its
  first frame is ready (bounded by `PLAYOUT_TAKE_TIMEOUT_MS`, then black until ready). Edits with `take: true` apply and
  then take the first changed frozen item.
- **Live items.** Open-ended timerange or `live_edge`, with a mandatory `duration_ms` time budget. One `LiveAnchor` per
  live item (single source of truth for the live position); only a genuine resync (starved longer than the resync
  threshold) re-anchors. Start position is `head - PLAYOUT_LIVE_DELAY_MS`. Starvation is filled with black/silence and
  reported as an event; the item stays clock-bounded.
- **Sliding window.** At most `PLAYOUT_WINDOW_AHEAD_MS` beyond the playhead is resolved; whole items are never resolved upfront.
- **No persistence.** The instance is stateless; edits are lost on restart. The initial playlist comes from a file,
  `PLAYOUT_PLAYLIST_JSON` or `PLAYOUT_PLAYLIST_URL`, or the server starts empty (`PLAYOUT_ALLOW_EMPTY`, black until
  `PUT /playlist`). With `PLAYOUT_IDLE_AFTER_END` a non-looping playlist idles in black instead of exiting.
- **SCTE-35 details.** Sections are encoded as pure bytes in `playout-core` (golden-vector tested) and injected via
  `mpegtsmux` on `SCTE35_PID` (default 500). A heartbeat (`splice_null`, default every 2 s) keeps the PID alive. The
  encoder is forced to an IDR at every splice point, which shortens the GOP there. A CBR filler probe on the encoder
  output keeps the stream at the declared rate.
- **Control API:** hand-maintained OpenAPI served at `/openapi.json`; errors are `application/problem+json` with
  stable codes; `ETag`/`If-Match` carry the playlist revision; bodies are capped at 1 MiB. The token
  (`CONTROL_API_TOKEN`) is an optional static bearer; without it the API is open and a warning is logged at start.
  `CONTROL_ADDR` defaults to `0.0.0.0` (deployments outside a gating platform must protect the port themselves).

### M4 (WHEP monitor and TURN)
- **D1 tap point:** the monitor taps raw program frames (before encoding) rather than re-decoding the TS, so it adds
  no latency and no decode cost; it sees exactly what the program encoder sees.
- **D2 isolation by construction:** the monitor is a separate `MonitorPipeline` (own `gst::Pipeline`, bus, threads and
  supervisor) fed through a non-blocking tap (one relaxed atomic load when no viewer is connected, a ref-counted push
  when enabled; it never blocks a program thread and drops under pressure). Faults restart the monitor, never the program.
- **D3/D4:** one shared monitor encoder pair (H.264 constrained baseline + Opus), one `webrtcbin` per viewer on
  request pads of two tees. Topology changes are serialised on one control thread; teardown sets `webrtcbin` to NULL first.
- **D5:** viewer cap `WHEP_MAX_VIEWERS` (default 4); over the cap the answer is 503 `monitor_full`.
- **D6 TURN transports and spike S0.** libnice's `turns:` support (0.1.24) sends plaintext STUN on a `turns:`
  connection (no TLS handshake at all). Passing `turns://` through would silently downgrade to cleartext and fails
  against TLS-only servers. So `turns:` is implemented by an in-process loopback TLS shim (`whep::tls_shim`, rustls with
  webpki roots plus optional `WHEP_TURN_CA_FILE`, SNI = host): webrtcbin is given `turn://...@127.0.0.1:<port>?transport=tcp`.
  Plain `turn:...?transport=tcp` works natively. Always pass `transport=` explicitly (without it gathering waits ~2 s for UDP).
  Credentials in the URL must be percent-encoded (`:` becomes `%3A`), otherwise gathering silently yields zero candidates.
  Browsers receive the configured URLs unchanged in `Link` headers and do their own TLS.
- **D7 auth:** `GET /monitor` (static viewer page, no secrets) is open. `/whep*` uses the same optional bearer as the
  control API; the viewer page takes the token from the URL fragment (`#token=`), which is never sent to the server.
  `OPTIONS /whep` is always open and, when a token is set, returns ICE server `Link` headers without credentials.
  *Amendment (issue #6, view-only token):* a second optional static bearer, `MONITOR_VIEW_TOKEN` (block option
  `MonitorViewToken`, a secret), separate from `CONTROL_API_TOKEN`. Every HTTP route has one scope:
  `open` = `GET /monitor`, `GET`/`OPTIONS /whep`, `OPTIONS /whep/{id}`, `/health`, `/ready`, `/version`,
  `/openapi.json` (behind the OSC gate on the block); `view` = `/monitor/status`, `/monitor/stats`,
  `POST /whep`, `PATCH`/`DELETE /whep/{id}`, and the TURN credentials in the discovery `Link` headers;
  `control` = `/playlist` (GET/PUT/PATCH), `POST /take`, `POST /cut`, `GET /status`, `GET /events`.
  `view` accepts either token, `control` only `CONTROL_API_TOKEN` (both compared in constant time, never logged).
  With no view token the behaviour is unchanged (view follows the control token; open when that is unset). With a
  view token and no control token, `view` requires the view token, `control` stays open and a startup warning says
  so. `/monitor/stats` is view-level by owner decision: a view-token holder sees the SRT view address and any
  passphrase in it, so the view token is a viewer credential and must be stored as a secret.
- **D8 TURN REST credentials:** `username = "<unix_expiry>:<label>"`, `credential = base64(HMAC-SHA1(secret, username))`,
  minted per session (`WHEP_TURN_SECRET`, TTL `WHEP_TURN_CRED_TTL_S`); static credentials are supported as well.
- **D9 relay-only is first class:** `WHEP_ICE_TRANSPORT_POLICY=relay` makes the answer contain only `typ relay`
  candidates (no host or reflexive address leaks). `relay` without TURN URLs is a startup error. A failed relay shows
  up as gathering completing with zero candidates; the server turns that into 504 `ice_gather_timeout` instead of waiting.
- **D10 codec scope:** the server answers a recvonly offer with one H.264 (packetization-mode 1, constrained baseline)
  and one Opus m-line; other offers get 422 `no_common_codec`. The payload type follows the viewer's offer because
  webrtcbin does not remap payload types.
- **D11 ICE restart is not supported yet:** webrtcbin 1.28.7 cannot rotate its local ICE credentials; the endpoint
  returns 501 (`ICE_RESTART_UNSUPPORTED`). Trickle candidates (`PATCH`, `application/trickle-ice-sdpfrag`) are supported.
- **Isolation and secrets are tested:** viewer churn, stalled clients and injected monitor crashes must leave the SRT
  output clean; sentinel scans check that no token or TURN secret reaches logs, HTML or error bodies.

### Packaging
Single OCI image from the root `Dockerfile`, non-root, one HTTP port, no UDP published. See `docs/BLOCK.md`.
