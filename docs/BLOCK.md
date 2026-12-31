# Open Playout as a Liivo/OSC block

Image: built from the root `Dockerfile` (a prebuilt `ghcr.io/eyevinn/open-playout` image is planned for version tags, not published yet).
Catalog metadata: `catalog/service.json`. Design rules: ADR 0001 section 10.

- Non-root (uid 10001), stateless (nothing persisted; `/tmp` only holds the fetched playlist and the GStreamer registry). A restarted
  instance comes back with its initial playlist (`playlist_source` in `/status`), and `timeline_origin_unix_ns`
  in `/status` changes on every new process.
- One HTTP port (`HTTP_PORT`, default 8080): control API, WHEP (`/whep`), viewer (`/monitor`), `GET /health`
  (liveness), `GET /ready` (503 until the pipeline runs), `GET /version`, `GET /openapi.json`.
- **No UDP is published.** SRT is caller mode (outbound, towards `eyevinn-srt-splice`); the WebRTC monitor is
  relay-only over TCP/TLS TURN.
- Docker `HEALTHCHECK` = `GET /ready` on `$HTTP_PORT`.
- Secrets: pass sensitive options as `{{secrets.NAME}}` references; the platform resolves them before start.
  The entrypoint refuses to start if a literal `{{secrets.` is still present (reports the variable name only).
  The server never logs secret values (`hide_env_values`, redacted `Debug`); the smoke test greps the logs for sentinels.
- Resources: `memory-mib` `2048` in `catalog/service.json`; CPU needs depend on `PLAYOUT_FORMAT`, see [Resources per format](#resources-per-format).

## Environment variables

Sensitive = pass as `{{secrets.NAME}}`. All variables are read by the server itself (clap `env`); the entrypoint
only validates, sets block defaults for the two `PLAYOUT_ALLOW_EMPTY`/`PLAYOUT_IDLE_AFTER_END` rows and `WHEP_ICE_TRANSPORT_POLICY`.

### Output and playlist

| Variable | Default | Sensitive | Meaning |
|---|---|---|---|
| `PLAYOUT_SRT_URI` | none, **required** | **yes** (may carry `passphrase=`) | `srt://HOST:PORT?streamid=ID[&passphrase=..&latency=..]`, caller mode only |
| `PLAYOUT_PLAYLIST_URL` | none | no (value never logged) | Initial playlist JSON fetched at start (20 s timeout, 3 tries) |
| `PLAYOUT_PLAYLIST_JSON` | none | no (value never logged) | Inline initial playlist JSON. Precedence: `--playlist` file > JSON > URL. Optional in the block: none = empty start |
| `PLAYOUT_ALLOW_EMPTY` | `true` (entrypoint; server default off) | no | Start without a playlist: black/silence until `PUT /playlist` |
| `PLAYOUT_IDLE_AFTER_END` | `true` (entrypoint; server default off) | no | With `loop:false`, idle in black after the last item instead of exiting |
| `PLAYOUT_FORMAT` | `1280x720@25` | no | program format `WxH@FPS` (audio 48 kHz stereo) |
| `PLAYOUT_VIDEO_BITRATE_KBPS` | `4000` | no | program video CBR kbit/s |
| `PLAYOUT_AUDIO_BITRATE_KBPS` | `128` | no | program audio kbit/s |
| `PLAYOUT_RESOLVE_AHEAD_S` | `10` | no | pre-roll the next item this many seconds ahead |
| `PLAYOUT_SKIP_FALLBACK` | `2` | no | Seconds of black/silence for an item that cannot be resolved (0 = none) |

### HTTP, control API, scheduler

| Variable | Default | Sensitive | Meaning |
|---|---|---|---|
| `HTTP_PORT` | `8080` | no | HTTP port |
| `CONTROL_ADDR` | `0.0.0.0` | no | Bind address (0.0.0.0 by default; protect with `CONTROL_API_TOKEN` or the platform gate) |
| `CONTROL_API_TOKEN` | unset (no auth, startup warning) | **yes** | Bearer token for control routes and `/whep` |
| `MONITOR_VIEW_TOKEN` | unset (monitor uses `CONTROL_API_TOKEN`) | no | View-only bearer for `/monitor/status`, `/monitor/stats` and `/whep` (TURN credentials on discovery); never accepted on `/playlist`, `/take`, `/cut`, `/status`, `/events`. Put it in monitor links (`/monitor#token=...`) instead of the control token. A holder sees the SRT view address and any passphrase in it: store it as a secret (block option `MonitorViewToken`). Set without `CONTROL_API_TOKEN`, the monitor is protected but the control API is open (startup warning) |
| `PLAYOUT_FROZEN_HORIZON_MS` | `10000` | no | Items inside this horizon cannot be edited without a take |
| `PLAYOUT_WINDOW_AHEAD_MS` | `20000` | no | Live-item resolve window |
| `PLAYOUT_LIVE_DELAY_MS` | `6000` | no | Live start position is head minus this |
| `PLAYOUT_TAKE_TIMEOUT_MS` | `3000` | no | Take waits this long for first frame, then black |
| `PLAYOUT_HARD_TIME_OVERRUN` | `cut` | no | `cut`, `extend` or `skip_next` |
| `PLAYOUT_EVENT_LOG` | unset | no | Write final playlist and events to this file at exit (QA; needs a writable path) |
| `SCTE35_ENABLED` | `true` | no | Inject SCTE-35 from the playlist |
| `SCTE35_PID` | `500` | no | SCTE-35 PID |
| `SCTE35_PREROLL_MS` | `6000` | no | 5000..=8000 and below the frozen horizon |
| `SCTE35_NULL_INTERVAL_MS` | `2000` | no | `splice_null` heartbeat (0 = none) |

### TAMS access

| Variable | Default | Sensitive | Meaning |
|---|---|---|---|
| `TAMS_AUTH_MODE` | unset (none) | no | `static`, `osc` or `none` |
| `TAMS_API_TOKEN` | unset | **yes** | Static bearer token |
| `OSC_ACCESS_TOKEN` | unset | **yes** | OSC personal access token, exchanged for a short-lived SAT |
| `TAMS_URL` | unset | no | Comma list of gateway origins the static token may be sent to (token is refused for other origins) |
| `TAMS_AUTH_HEADER` | unset | no | `authorization`, `xjwt` or `both` |
| `TAMS_OSC_SERVICE_ID` | derived from gateway host | no | OSC service id the SAT is scoped to |
| `TAMS_OSC_TOKEN_URL` | unset | no | Override token service URL (tests) |
| `TAMS_ALLOW_GATEWAYS` | unset | no | Extra origins a SAT may go to (private gateways/tests) |
| `PLAYOUT_LIVE_POLL_MS` | `500` | no | Live flow poll interval, 10..=60000 |

### WebRTC confidence monitor (WHEP)

| Variable | Default | Sensitive | Meaning |
|---|---|---|---|
| `WHEP_ENABLED` | `true` | no | Enable the monitor |
| `WHEP_ICE_TRANSPORT_POLICY` | `relay` if `WHEP_TURN_URLS` is set (entrypoint), else `all` | no | `relay` requires TURN URLs (startup error otherwise) |
| `WHEP_TURN_URLS` | unset | no | `turn:h:3478?transport=tcp`, `turns:h:5349?transport=tcp` (comma list) |
| `WHEP_TURN_USERNAME` | unset | no | Static TURN user |
| `WHEP_TURN_CREDENTIAL` | unset | **yes** | Static TURN password |
| `WHEP_TURN_SECRET` | unset | **yes** | TURN REST shared secret (wins over static creds) |
| `WHEP_TURN_CRED_TTL_S` | `3600` | no | REST credential lifetime |
| `WHEP_TURN_USER_LABEL` | `playout` | no | REST username label |
| `WHEP_TURN_ALLOW_UDP` | `true` | no | Relay-only: also use `turn:h:port?transport=udp` (or no `transport`) URLs for the server's own webrtcbin, for UDP-only TURN servers (e.g. OSC uTURN). Needs **outbound UDP** from the container; startup fails when relay policy is set with only UDP URLs and this is set to `false` |
| `WHEP_TURN_CA_FILE` | unset | no | Extra PEM CA for `turns:` (needs a mounted file) |
| `WHEP_STUN_URLS` | unset | no | `stun:` URLs (UDP; useless in relay-only) |
| `WHEP_MAX_VIEWERS` | `4` | no | 1..=50 |
| `MONITOR_SRT_VIEW_URL` | unset | no | SRT address viewers can play the program from; the supported way to publish a viewer address. Shown on `/monitor` (with CPU and memory graphs from `GET /monitor/stats`) only to callers with a bearer token (control or `MONITOR_VIEW_TOKEN`). May hold a passphrase: use a secret. If unset and `PLAYOUT_SRT_URI` is an SRT Splice style address (`streamid=#!::...,m=publish`), the `m=request` counterpart is shown and marked as derived (`srt_view_url_derived: true`), since viewers may not reach that host |
| `WHEP_VIDEO_SIZE` / `WHEP_VIDEO_FPS` / `WHEP_VIDEO_KBPS` / `WHEP_AUDIO_KBPS` / `WHEP_KEYINT_S` | `640x360` / `15` / `800` / `64` / `2` | no | Monitor encode settings |
| `WHEP_CORS_ORIGINS` | `*` | no | Comma list |
| `WHEP_CONNECT_TIMEOUT_MS` / `WHEP_GATHER_TIMEOUT_MS` / `WHEP_IDLE_TIMEOUT_MS` | `20000` / `4000` / `10000` | no | Session timeouts |

### Tuning and diagnostics

| Variable | Default | Meaning |
|---|---|---|
| `PLAYOUT_QP_MIN` | `20` | x264 minimum QP |
| `PLAYOUT_X264_PRESET` | by format: `veryfast` up to the 1920x1080@30 pixel rate (inclusive), `superfast` above (1080p50/60) | x264 `speed-preset` of the program encode. Accepted: `ultrafast`, `superfast`, `veryfast`, `faster`, `fast`, `medium`; any other value (or empty) silently falls back to the format default. Slower presets need more CPU than measured below. Env-only, not a catalog option (an advanced knob like `PLAYOUT_QP_MIN`) |
| `PLAYOUT_VBV_BUF_MS` | `140` | x264 VBV buffer |
| `RUST_LOG` | `info` | Log filter (stderr) |
| `GST_DEBUG` | unset | GStreamer debug (may be verbose, no secrets expected) |

Test-only, not for blocks: `WHEP_ICE_LOOPBACK`, `PLAYOUT_MONITOR_FAULT`.

## Importing as a block

Shape taken from existing catalog entries (`eyevinn-srt-splice`, `eyevinn-srt-whep`, `eyevinn-tams-gateway`, read-only):
an instance block has a mandatory `name` option plus its own options (PascalCase name, `label`, `type`, `description`,
`mandatory`, `sensitive`, optional `enums`/`regexValidator`), and a `deployConfig` map (`public-paths`, `memory-mib`,
`api-docs-path`, `use-stable-image`). `catalog/service.json` lists all of this for Open Playout.

What an admin sets when importing the block (the OSC builder takes a public GitHub repository with a root `Dockerfile`):

| Setting | Value |
|---|---|
| Repository | `https://github.com/Eyevinn/open-playout`, branch `main` (or a `v*` tag) |
| Dockerfile | root `Dockerfile` (no build args) |
| Service kind / category / license | instance / media / Apache-2.0 |
| Container port | `8080` (also the default of `HTTP_PORT`; the platform may override it by setting `HTTP_PORT`) |
| Health / readiness | `GET /health` (liveness), `GET /ready`; the image has a `HEALTHCHECK` on `/ready` |
| Memory | `memory-mib` `2048` (owner decision on #10; 1080p50 peaked at about 970 MiB RSS in 40 s, see below) |
| CPU | 1 vCPU for 720p25, **2 vCPU for 1080p50** (see [Resources per format](#resources-per-format)); the catalog entry carries no CPU setting, so the instance tier must give this |
| Public paths (`public-paths`) | `^/monitor,^/whep,^/health,^/ready,^/version` (viewer page, WHEP signalling and probes). `/whep` must be public because the viewer page calls it with `fetch()`, which cannot follow the OSC auth-gate redirect; it is protected by the bearer token (`CONTROL_API_TOKEN`, or the view-only `MONITOR_VIEW_TOKEN` for monitor links), so **always set `ControlApiToken`**. The rest of the control API stays behind the gate |
| API docs path | `/openapi.json` (JSON, not an HTML UI) |
| UDP / node ports | none |
| Mandatory options | `name`, `PlayoutSrtUri` |
| Sensitive options (as `{{secrets.NAME}}`) | `PlayoutSrtUri` (may carry the passphrase), `ControlApiToken`, `MonitorViewToken`, `TamsApiToken`, `OscAccessToken`, `WhepTurnCredential`, `WhepTurnSecret` |
| Recommended for WebRTC | `WhepTurnUrls` (relay-only is then selected automatically) with credentials or a TURN secret |

Option names map to environment variables by converting PascalCase to UPPER_SNAKE_CASE (`PlayoutSrtUri` is
`PLAYOUT_SRT_URI`, `WhepTurnUrls` is `WHEP_TURN_URLS`, `Scte35Enabled` is `SCTE35_ENABLED`). This follows the existing
entries (`DbUrl`, `AwsAccessKeyId`); confirm it on the first import. `catalog/service.json` also carries the explicit
`env` for each option.

## Resources per format

Measured for issue #10 by running the real server binary over SRT into a local listener (`scripts/bench-format.sh`),
8-core runner with the CPU capped by `taskset`, GStreamer 1.22, a looping testsrc2+noise clip, runs of 30 to 40 s.
"Min vCPU" is the smallest core count that held real time (no "behind real time" warnings, no dropped program frames).

| `PLAYOUT_FORMAT`, video bitrate | Min vCPU | Memory to allocate | Status |
|---|---|---|---|
| `1280x720@25`, 4000 kbit/s (default) | 1 | 1 GiB (RSS about 220 MiB) | measured |
| `1920x1080@50`, 8000 kbit/s | 2 | 2 GiB (RSS max about 970 MiB over 40 s) | measured; **1 vCPU does not hold real time** (behind-real-time warnings and dropped frames, also with `superfast`) |
| `1920x1080@25`, `1920x1080@30`, `1280x720@50` | not measured | not measured | run `scripts/bench-format.sh SERVER_BIN CPUS FORMAT KBPS SECS` |

`memory-mib` is `2048` so that one catalog entry covers 1080p50. 1080p50 needs 2 vCPU: if the OSC instance tier gives
less than 2 vCPU, a 1080p50 playout falls behind real time (frames are dropped at the program input, the SRT output keeps
running). Stay on 720p25 on a 1 vCPU tier.

Caveats:
- `taskset` pins the process to cores; it is not a cgroup CPU quota, so a container CPU limit may behave differently
  (throttling in bursts).
- Runs were 30 to 40 s, not 10 minutes; memory growth over longer runs is not covered. The 10-minute run on Liivo is pending.
- The bench opens no WHEP viewer. The monitor encoders start with the first viewer and add CPU and memory that is not in these figures.
- Synthetic test media; real content can encode at a different cost.

**Changing `catalog/service.json` does not change the deployed catalog entry.** A person must import or update the
`eyevinn-open-playout` entry in the OSC catalog with `memory-mib` `2048` and check the instance tier's vCPU; until then the
deployed block keeps its old settings. This has not been done.

## Build and smoke

```sh
docker build -t open-playout:dev .
docker run --rm open-playout:dev --version
docker run -d -p 8080:8080 -e PLAYOUT_SRT_URI='srt://HOST:PORT?streamid=x' \
  -e PLAYOUT_PLAYLIST_JSON="$(cat examples/playlist.json)" open-playout:dev
curl -i localhost:8080/ready
```
