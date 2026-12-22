//! Control API and scheduler settings (CLI flags and environment, all with safe defaults; M3.md C4).

use super::{router, ControlConfig, PlayoutControl};
use anyhow::{bail, Context, Result};
use clap::Args;
use playout_core::edit::FrozenHorizon;
use playout_core::scheduler::{SchedulerConfig, Scte35Config};
use playout_core::OverrunPolicy;
use std::net::SocketAddr;
use std::sync::Arc;

/// Flattened into the `run` subcommand.
#[derive(Args, Debug, Clone)]
pub struct ControlArgs {
    /// Port of the HTTP control API and platform endpoints (`/health`, `/ready`, `/openapi.json`, ...).
    #[arg(long, env = "HTTP_PORT", default_value_t = 8080)]
    pub http_port: u16,
    /// Bind address of the HTTP server.
    #[arg(long, env = "CONTROL_ADDR", default_value = "0.0.0.0")]
    pub control_addr: String,
    /// Optional bearer token for the control routes. Unset = no API authentication (warned at startup).
    #[arg(long, env = "CONTROL_API_TOKEN", hide_env_values = true)]
    pub control_api_token: Option<String>,
    /// At exit, write `{"playlist": <final playlist incl. revision>, "events": [<GET /events entries>]}`
    /// to this file (soak/QA analysis). The event ring buffer keeps the last 1000 events.
    #[arg(long, env = "PLAYOUT_EVENT_LOG")]
    pub event_log: Option<std::path::PathBuf>,
    /// Items starting within this horizon of now (plus on-air and pre-rolled) cannot be edited without a take.
    #[arg(long, env = "PLAYOUT_FROZEN_HORIZON_MS", default_value_t = 10_000)]
    pub frozen_horizon_ms: u64,
    /// Resolve at most this far beyond the playhead for live items.
    #[arg(long, env = "PLAYOUT_WINDOW_AHEAD_MS", default_value_t = 20_000)]
    pub window_ahead_ms: u64,
    /// Live start/resync position is `head - live_delay`.
    #[arg(long, env = "PLAYOUT_LIVE_DELAY_MS", default_value_t = 6_000)]
    pub live_delay_ms: u64,
    /// A take waits at most this long for the first frame, then black fill.
    #[arg(long, env = "PLAYOUT_TAKE_TIMEOUT_MS", default_value_t = 3_000)]
    pub take_timeout_ms: u64,
    /// Global hard-time overrun policy: cut, extend or skip_next (per-item `on_overrun` overrides).
    #[arg(long, env = "PLAYOUT_HARD_TIME_OVERRUN", default_value = "cut")]
    pub hard_time_overrun: String,
    /// Inject SCTE-35 cues derived from the playlist.
    #[arg(long, env = "SCTE35_ENABLED", default_value_t = true, action = clap::ArgAction::Set)]
    pub scte35_enabled: bool,
    /// PID of the SCTE-35 stream.
    #[arg(long, env = "SCTE35_PID", default_value_t = 500)]
    pub scte35_pid: u16,
    /// Send each cue this long before its splice point (5000..=8000, below the frozen horizon).
    #[arg(long, env = "SCTE35_PREROLL_MS", default_value_t = 6_000)]
    pub scte35_preroll_ms: u64,
    /// SCTE-35 heartbeat (`splice_null`) interval in ms so the PID is never silent (0 = none).
    #[arg(long, env = "SCTE35_NULL_INTERVAL_MS", default_value_t = 2_000)]
    pub scte35_null_interval_ms: u64,
    /// Accept an empty (or absent) initial playlist: the output runs black/silence until
    /// `PUT /playlist` supplies items. Default off ("playlist has no items" is an error).
    #[arg(long, env = "PLAYOUT_ALLOW_EMPTY", default_value_t = false, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
    pub allow_empty: bool,
    /// With `loop: false`, keep the SRT output alive (black/silence) and the API up when the
    /// playlist ends instead of exiting 0. Default off.
    #[arg(long, env = "PLAYOUT_IDLE_AFTER_END", default_value_t = false, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
    pub idle_after_end: bool,
}

impl ControlArgs {
    /// Build the scheduler configuration, enforcing the startup invariants
    /// (`scte35 preroll < horizon`, 5..=8 s pre-roll).
    pub fn scheduler_config(
        &self,
        frame_rate: (u32, u32),
        resolve_ahead_ns: i64,
        timeline_origin_unix_ns: i64,
    ) -> Result<SchedulerConfig> {
        let ms = |v: u64| {
            i64::try_from(v)
                .unwrap_or(i64::MAX)
                .saturating_mul(1_000_000)
        };
        let hard_time = match self.hard_time_overrun.trim().to_ascii_lowercase().as_str() {
            "cut" => OverrunPolicy::Cut,
            "extend" => OverrunPolicy::Extend,
            "skip_next" | "skip-next" => OverrunPolicy::SkipNext,
            other => {
                bail!("PLAYOUT_HARD_TIME_OVERRUN must be cut, extend or skip_next, got {other:?}")
            }
        };
        let cfg = SchedulerConfig {
            preroll_lead_ns: resolve_ahead_ns,
            horizon: FrozenHorizon {
                duration_ns: ms(self.frozen_horizon_ms),
            },
            frame_rate,
            hard_time,
            window_ahead_ns: ms(self.window_ahead_ms),
            live_delay_ns: ms(self.live_delay_ms),
            take_timeout_ns: ms(self.take_timeout_ms),
            scte35: self.scte35_enabled.then_some(Scte35Config {
                preroll_ns: ms(self.scte35_preroll_ms),
            }),
            timeline_origin_unix_ns: Some(timeline_origin_unix_ns),
            allow_idle: self.allow_empty,
            idle_after_end: self.idle_after_end,
            ..SchedulerConfig::default()
        };
        cfg.validate().map_err(|e| anyhow::anyhow!(e))?;
        Ok(cfg)
    }

    /// Router configuration (token).
    pub fn control_config(&self) -> ControlConfig {
        ControlConfig {
            token: self
                .control_api_token
                .as_deref()
                .filter(|t| !t.is_empty())
                .map(Arc::from),
            whep: None,
            playlist_source: Default::default(),
        }
    }
}

/// Bind and serve the HTTP API until the task is dropped. Logs the "no token" warning at startup.
/// A bind failure is returned to the caller, which should log it and keep the playout running.
pub async fn serve<C: PlayoutControl>(
    args: &ControlArgs,
    control: Option<Arc<C>>,
    whep: Option<crate::whep::WhepWiring>,
    playlist_source: super::PlaylistSource,
) -> Result<()> {
    let mut cfg = args.control_config();
    cfg.whep = whep;
    cfg.playlist_source = playlist_source;
    cfg.warn_if_open();
    let addr: SocketAddr = format!("{}:{}", args.control_addr, args.http_port)
        .parse()
        .with_context(|| {
            format!(
                "invalid CONTROL_ADDR/HTTP_PORT {}:{}",
                args.control_addr, args.http_port
            )
        })?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding HTTP control server on {addr}"))?;
    tracing::info!(%addr, auth = cfg.token.is_some(), "HTTP control API listening");
    axum::serve(listener, router(&cfg, control))
        .await
        .context("HTTP control server")
}

/// Write the event log file requested with `--event-log` / `PLAYOUT_EVENT_LOG` (no-op if unset).
/// Contains no secrets: events carry item ids, times and counters only.
pub fn write_event_log<C: PlayoutControl>(args: &ControlArgs, control: &C) {
    let Some(path) = &args.event_log else { return };
    let doc = serde_json::json!({
        "playlist": &*control.playlist(),
        "events": control.events_since(0),
    });
    match serde_json::to_vec_pretty(&doc)
        .map_err(anyhow::Error::from)
        .and_then(|b| std::fs::write(path, b).map_err(anyhow::Error::from))
    {
        Ok(()) => tracing::info!(path = %path.display(), "event log written"),
        Err(e) => tracing::error!("writing event log {}: {e:#}", path.display()),
    }
}

/// Placeholder control surface used until the pipeline is up: every playout call answers
/// `Unavailable` (HTTP 503 `not_ready`).
#[allow(dead_code)] // documented placeholder surface; unused in the current binary
pub struct Detached;

/// Loudness keeps the trait defaults (501 `not_implemented`).
impl super::LoudnessControl for Detached {}

impl PlayoutControl for Detached {
    async fn edit(
        &self,
        _: playout_core::edit::EditRequest,
    ) -> Result<playout_core::control::EditApplied, playout_core::control::ControlError> {
        Err(playout_core::control::ControlError::Unavailable(
            "not wired".into(),
        ))
    }
    async fn take(
        &self,
        _: &str,
        _: Option<u64>,
    ) -> Result<playout_core::control::EditApplied, playout_core::control::ControlError> {
        Err(playout_core::control::ControlError::Unavailable(
            "not wired".into(),
        ))
    }
    async fn cut(
        &self,
        _: Option<u64>,
    ) -> Result<playout_core::control::EditApplied, playout_core::control::ControlError> {
        Err(playout_core::control::ControlError::Unavailable(
            "not wired".into(),
        ))
    }
    fn playlist(&self) -> Arc<playout_core::Playlist> {
        unreachable!("handlers never call a detached control surface (control = None)")
    }
    fn view(&self) -> playout_core::control::ControlView {
        unreachable!("handlers never call a detached control surface (control = None)")
    }
    fn events_since(&self, _: u64) -> Vec<playout_core::control::StatusEvent> {
        unreachable!("handlers never call a detached control surface (control = None)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct P {
        #[command(flatten)]
        c: ControlArgs,
    }

    fn args(extra: &[&str]) -> ControlArgs {
        let mut v = vec!["x"];
        v.extend_from_slice(extra);
        P::parse_from(v).c
    }

    #[test]
    fn defaults_match_the_spec_and_validate() {
        let a = args(&[]);
        assert_eq!(
            (
                a.http_port,
                a.frozen_horizon_ms,
                a.scte35_pid,
                a.scte35_preroll_ms
            ),
            (8080, 10_000, 500, 6_000)
        );
        let c = a.scheduler_config((25, 1), 10_000_000_000, 0).unwrap();
        assert_eq!(c.horizon.duration_ns, 10_000_000_000);
        assert_eq!(c.scte35.unwrap().preroll_ns, 6_000_000_000);
        assert!(a.control_config().token.is_none());
        assert!(a.event_log.is_none());
        assert_eq!(a.scte35_null_interval_ms, 2_000);
        assert!(!a.allow_empty && !a.idle_after_end);
        let c = a.scheduler_config((25, 1), 10_000_000_000, 0).unwrap();
        assert!(!c.allow_idle && !c.idle_after_end);
    }

    #[test]
    fn idle_flags_reach_the_scheduler_config() {
        let a = args(&["--allow-empty", "--idle-after-end", "false"]);
        assert!(a.allow_empty && !a.idle_after_end);
        let c = args(&["--allow-empty", "true", "--idle-after-end"])
            .scheduler_config((25, 1), 1, 0)
            .unwrap();
        assert!(c.allow_idle && c.idle_after_end);
    }

    #[test]
    fn invariants_are_enforced_at_startup() {
        assert!(args(&["--scte35-preroll-ms", "9000"])
            .scheduler_config((25, 1), 1, 0)
            .is_err());
        assert!(args(&["--frozen-horizon-ms", "6000"])
            .scheduler_config((25, 1), 1, 0)
            .is_err());
        assert!(
            args(&["--frozen-horizon-ms", "6000", "--scte35-enabled", "false"])
                .scheduler_config((25, 1), 1, 0)
                .is_ok()
        );
        assert!(args(&["--hard-time-overrun", "nope"])
            .scheduler_config((25, 1), 1, 0)
            .is_err());
    }
}
