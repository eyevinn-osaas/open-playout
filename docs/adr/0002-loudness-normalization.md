# ADR 0002: Loudness normalization

- Status: Accepted (2026-12-19)
- Date: 2026-12-19
- Deciders: Eyevinn Technology
- Issue: Eyevinn/open-playout#2

## Context
Playlists mix clips from different sources and levels. Without normalization the level jumps at every item boundary and a
channel can fail a broadcaster's loudness check. Some channels already deliver correctly mastered audio and must pass it
through untouched, so normalization has to be optional and switchable on a running channel. The web app must be able to
control it, so the control surface is the API, not deployment configuration.

Constraints from ADR 0001: the SRT output never stops or glitches; the program format is fixed (48 kHz stereo F32 before the
AAC encoder) and nothing is converted; the instance is stateless (M3: no persistence); `playout-core` has no GStreamer or
network dependency; config is env-only for deployment (block packaging).

## Decision
1. **Standards and presets.** EBU R128 (-23 LUFS integrated, true peak at most -1 dBTP), ATSC A/85 (-24 LKFS, at most
   -2 dBTP) and `custom` (target -40..-10 LUFS, true-peak ceiling -9..0 dBTP).
2. **Measure always, apply on request.** An `ebur128level` element in the program audio path measures momentary (400 ms),
   short-term (3 s), integrated, loudness range and true peak, whether or not normalization is on. The operator sees what
   the channel delivers before turning it on.
3. **Gain control (proposed).** After the measurement tap, a `volume` element carries the gain and a limiter protects the
   true-peak ceiling. A controller in the pipeline crate sets the gain from the short-term loudness:
   - gain = target - measured, clamped to a configurable range (default -12..+12 dB);
   - slew-rate limited (default 0.5 dB/s up, 2 dB/s down) so there are no clicks or pumping;
   - held (not raised) while the signal is gated as silence (below -50 LUFS), so black and silence fill is never boosted;
   - reset to a start gain at item boundaries only through the same slew limit, never as a step.

   **Why not `audioloudnorm` (gst-plugins-rs):** its parameters are only changeable in NULL or READY, which rules out
   live switching and retargeting, and its look-ahead adds latency on a live path. It stays an option for a later offline or
   prepare-time use.

   **Limiter:** `rglimiter` is available in-tree but is a sample-peak limiter. The spike must show whether it holds the
   true-peak ceiling in practice (oversampled check with `ebur128level`), otherwise the ceiling gets a safety margin or a
   small look-ahead true-peak limiter is written in the pipeline crate.
4. **Off means off.** With normalization off, `volume` is at 1.0 (GStreamer passes buffers through unchanged) and the
   limiter has `enabled=false`. Switching changes element properties only; no pad is relinked, so the output never stalls
   and timestamps, sample rate and channel layout are untouched.
5. **Failure is not fatal.** If the controller or limiter faults, the channel falls back to pass-through, logs it and a
   `loudness_fault` event is emitted. The program pipeline is never restarted for this.
6. **The monitor hears what is on air.** The monitor's audio tap sits after the normalizer (consistent with ADR 0001 M4 D1).
7. **No new environment variables.** The feature is configured only through the control API, live, without a restart.
   The default is off, so existing channels behave as before. The server stays stateless (ADR 0001 M3), so it does not keep
   the setting across a restart. The setting is stored by the controlling client: the web app keeps it per channel in the
   same database that holds the playlist library (a settings document per channel next to the saved playlists) and
   re-applies it with `PUT /api/loudness` when the channel starts or restarts. The server itself has no database
   dependency and stays standalone.
8. **Route convention.** The resource is `/api/loudness`. The `/api/` namespace is for new features that are expected to
   grow (for example more audio processing later); the existing unprefixed routes (`/status`, `/take`, `/cut`, `/events`,
   `/monitor/*`) are unchanged and keep working. New control routes use `/api/`. The routes are added to `openapi.json`.
9. **API shape.** Additive-only evolution: new fields may appear in responses, unknown fields are rejected on write.
   - `GET /api/loudness` returns `{ enabled, preset, targetLufs, truePeakDbtp, measured }`, where `measured` is
     `{ momentaryLufs, shortTermLufs, integratedLufs, loudnessRangeLu, truePeakDbtp }`. `measured` is present also when
     normalization is off.
   - `PUT /api/loudness` takes `{ enabled, preset, targetLufs?, truePeakDbtp? }` (`targetLufs` and `truePeakDbtp` only with
     `custom`), validated in `playout-core`, applied live, and returns the new state. Same bearer protection as the rest;
     errors are `application/problem+json` with stable codes.
10. **Where code lives.** Settings types and validation (presets, ranges, the gain controller as a pure function of
    measured loudness and time) in `playout-core`, so it is unit-testable without GStreamer. Element wiring and the
    measurement bus handling in `playout-pipeline`. Routes in `playout-server`.

## Consequences
- A web app can switch, retarget and read the channel live; no restarts, no new deployment options.
- Normalization is a slow leveller, not a hard peak-normalizing offline pass: very short loud events can pass above the
  target until the controller reacts, but never above the true-peak ceiling if the limiter holds. A channel that needs
  tight programme loudness should still use prepared media.
- Measurement costs a little CPU on every channel, also with normalization off.
- Between a server restart and the app re-applying the setting, the channel runs with normalization off. The window is
  short but real; the app should re-apply as soon as it sees the channel come back.
- The `/api/` prefix introduces two naming styles in one API. Accepted so new, growing features have a clear home;
  existing clients are not broken.

## Open questions
- Does `rglimiter` hold the true-peak ceiling, or is a dedicated limiter needed? (spike)
- Controller defaults (range, slew rates, silence gate) to be tuned on real playlists, and whether short-term (3 s) or
  momentary (400 ms) is the right input.
- Where `ebur128level` messages are consumed (a bus watch on the program pipeline) and the update interval (default 1 s).
