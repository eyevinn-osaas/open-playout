//! playout-server: CLI entry point. Milestone 1 provides the `play` subcommand.
// Newer clippy suggests std APIs newer than our MSRV (1.87).
#![allow(unknown_lints)]
#![allow(clippy::manual_is_multiple_of, clippy::chunks_exact_to_as_chunks)]

mod control;
mod resolver;
mod whep;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use control::PlaylistSource;
use playout_core::Playlist;
use playout_pipeline::SchedulerDriver;
use playout_pipeline::{
    ClipSpec, Output, Playout, PlayoutConfig, ProgramConfig, ProgramFormat, SingleFile, SrtConfig,
};
use resolver::{TamsAuthConfig, TamsResolver};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tams_client::{AuthHeader, AuthMode};

#[derive(Parser)]
#[command(name = "playout-server", version, about = "Open Playout server")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)] // parsed once at startup
enum Command {
    /// Play a local media file out as continuous MPEG-TS over SRT (caller mode).
    Play {
        /// Local media file. Must match the program format exactly (no scaling or rate conversion).
        #[arg(long)]
        file: PathBuf,
        /// SRT destination, caller mode only:
        /// srt://HOST:PORT?streamid=ID[&passphrase=..&latency=..]
        #[arg(long, env = "PLAYOUT_SRT_URI", hide_env_values = true)]
        srt_uri: String,
        /// Repeat the file forever.
        #[arg(long = "loop")]
        looping: bool,
        /// Program format WIDTHxHEIGHT@FPS (audio is 48 kHz stereo).
        #[arg(long, default_value = "1280x720@25")]
        format: ProgramFormat,
        /// Video bitrate in kbit/s (CBR).
        #[arg(long, default_value_t = 4000)]
        video_bitrate: u32,
        /// Audio bitrate in kbit/s.
        #[arg(long, default_value_t = 128)]
        audio_bitrate: u32,
    },
    /// Play a playlist of TAMS references in sequence as continuous MPEG-TS over SRT (caller mode).
    Run {
        /// Playlist JSON file (see examples/playlist.json). Alternatives: `--playlist-json`,
        /// `--playlist-url`. With none of them the playlist must be allowed to start empty
        /// (`PLAYOUT_ALLOW_EMPTY`).
        #[arg(long)]
        playlist: Option<PathBuf>,
        /// Initial playlist as inline JSON.
        #[arg(long, env = "PLAYOUT_PLAYLIST_JSON", hide_env_values = true)]
        playlist_json: Option<String>,
        /// Initial playlist fetched from this http(s) URL at startup.
        #[arg(long, env = "PLAYOUT_PLAYLIST_URL", hide_env_values = true)]
        playlist_url: Option<String>,
        /// SRT destination, caller mode only.
        #[arg(long, env = "PLAYOUT_SRT_URI", hide_env_values = true)]
        srt_uri: String,
        /// Program format WIDTHxHEIGHT@FPS (audio is 48 kHz stereo).
        #[arg(long, env = "PLAYOUT_FORMAT", default_value = "1280x720@25")]
        format: ProgramFormat,
        #[arg(long, env = "PLAYOUT_VIDEO_BITRATE_KBPS", default_value_t = 4000)]
        video_bitrate: u32,
        #[arg(long, env = "PLAYOUT_AUDIO_BITRATE_KBPS", default_value_t = 128)]
        audio_bitrate: u32,
        /// Resolve and pre-roll the next item this many seconds before the current ends.
        #[arg(long, env = "PLAYOUT_RESOLVE_AHEAD_S", default_value_t = 10)]
        resolve_ahead: u64,
        /// Seconds of black/silence for an item that cannot be resolved.
        #[arg(long, env = "PLAYOUT_SKIP_FALLBACK", default_value_t = 2)]
        skip_fallback: u64,
        /// TAMS auth mode: static, osc or none. Unset/none = no authentication.
        #[arg(long, env = "TAMS_AUTH_MODE")]
        tams_auth_mode: Option<String>,
        /// Static bearer token for the TAMS gateway.
        #[arg(long, env = "TAMS_API_TOKEN", hide_env_values = true)]
        tams_api_token: Option<String>,
        /// OSC personal access token (exchanged for a short-lived SAT).
        #[arg(long, env = "OSC_ACCESS_TOKEN", hide_env_values = true)]
        osc_access_token: Option<String>,
        /// Override the OSC token service URL (tests).
        #[arg(long, env = "TAMS_OSC_TOKEN_URL")]
        osc_token_url: Option<String>,
        /// OSC service id the SAT is scoped to (default: derived from the gateway host).
        #[arg(long, env = "TAMS_OSC_SERVICE_ID")]
        osc_service_id: Option<String>,
        /// Header carrying the token: authorization, xjwt or both.
        #[arg(long, env = "TAMS_AUTH_HEADER")]
        tams_auth_header: Option<String>,
        /// TAMS gateway origin(s) the static token may be sent to (comma separated). The playlist
        /// names the store, so the token is refused for any origin not listed here.
        #[arg(long, env = "TAMS_URL", value_delimiter = ',')]
        tams_url: Vec<String>,
        /// Extra TAMS origins a SAT may be sent to (comma separated; tests/private gateways).
        #[arg(long, env = "TAMS_ALLOW_GATEWAYS", value_delimiter = ',')]
        allow_gateway: Vec<String>,
        #[command(flatten)]
        control: control::ControlArgs,
        #[command(flatten)]
        whep: whep::WhepArgs,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    let code = match run(Cli::parse()).await {
        Ok(code) => code,
        Err(e) => {
            tracing::error!("{e:#}");
            2
        }
    };
    hard_exit(code)
}

/// Ends the process with `code` without running C/GLib teardown.
///
/// By now the graceful stop is complete (engine drained, logs written, exit code decided). On Debian
/// trixie, normal process teardown aborts with SIGTRAP (exit 133) in GLib's threaded resolver
/// (`gthreadedresolver.c: cancelled_cb` assertion, from the srtsink address lookup), which would turn
/// a clean `docker stop` into a failure. `_exit` skips atexit handlers and library destructors.
#[cfg(unix)]
fn hard_exit(code: i32) -> ! {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    // SAFETY: `_exit` has no preconditions; nothing runs after it.
    unsafe { libc::_exit(code) }
}

#[cfg(not(unix))]
fn hard_exit(code: i32) -> ! {
    std::process::exit(code)
}

async fn run(cli: Cli) -> Result<i32> {
    match cli.command {
        Command::Play {
            file,
            srt_uri,
            looping,
            format,
            video_bitrate,
            audio_bitrate,
        } => {
            playout_pipeline::init()?;
            let srt = SrtConfig::parse(&srt_uri)?;
            let spec = ClipSpec::from_path(&file)?;

            // Fail fast on a clip that cannot be played, before the output is touched.
            let info = playout_pipeline::probe(&spec.uri, Duration::from_secs(10))?;
            playout_pipeline::validate(&spec.uri, &info, &format)?;
            if let Some(d) = info.duration {
                tracing::info!(file = %file.display(), duration = %d, "clip validated against {format}");
            }

            let mut program = ProgramConfig::new(format, Output::Srt(srt.clone()));
            program.video_bitrate_kbps = video_bitrate;
            program.audio_bitrate_kbps = audio_bitrate;
            if video_bitrate == 0 || audio_bitrate == 0 {
                bail!("bitrates must be > 0");
            }
            tracing::info!(output = %srt, "starting playout{}", if looping { " (looping)" } else { "" });
            let mut pcfg = PlayoutConfig::new(program);
            pcfg.park_on_stop = true;
            let playout =
                Playout::start(pcfg, SingleFile::new(spec, looping)).context("starting playout")?;

            drive(playout).await
        }
        Command::Run {
            playlist,
            playlist_json,
            playlist_url,
            srt_uri,
            format,
            video_bitrate,
            audio_bitrate,
            resolve_ahead,
            skip_fallback,
            tams_auth_mode,
            tams_api_token,
            osc_access_token,
            osc_token_url,
            tams_auth_header,
            allow_gateway,
            tams_url,
            osc_service_id,
            control,
            mut whep,
        } => {
            if video_bitrate == 0 || audio_bitrate == 0 {
                bail!("bitrates must be > 0");
            }
            playout_pipeline::init()?;
            let srt = SrtConfig::parse(&srt_uri)?;
            let pl_source = playlist_source(
                playlist.as_deref(),
                playlist_json.as_deref(),
                playlist_url.as_deref(),
            );
            let pl = load_playlist(
                playlist.as_deref(),
                playlist_json.as_deref(),
                playlist_url.as_deref(),
                control.allow_empty,
            )
            .await?;
            let auth_header = match tams_auth_header.as_deref().map(str::to_ascii_lowercase) {
                None => None,
                Some(h) => Some(match h.as_str() {
                    "authorization" => AuthHeader::Authorization,
                    "xjwt" | "x-jwt" => AuthHeader::XJwt,
                    "both" => AuthHeader::Both,
                    other => bail!("unknown TAMS_AUTH_HEADER {other:?}"),
                }),
            };
            let tams_auth_mode = match tams_auth_mode.as_deref().map(str::trim) {
                None | Some("") => None,
                Some(m) if m.eq_ignore_ascii_case("none") => None,
                Some(m) => Some(m.parse::<AuthMode>().map_err(|e| anyhow::anyhow!("{e}"))?),
            };
            let resolver = Arc::new(TamsResolver::new(TamsAuthConfig {
                mode: tams_auth_mode,
                api_token: tams_api_token,
                osc_access_token,
                osc_token_url,
                osc_service_id,
                auth_header,
                allow_gateways: allow_gateway,
                static_token_origins: tams_url,
            }));
            // Validates the control/scheduler settings at startup (e.g. SCTE-35 pre-roll < horizon).
            // The driver overrides `timeline_origin_unix_ns` with the real program start.
            let mut sched_cfg = control.scheduler_config(
                (format.fps_num, format.fps_den),
                i64::try_from(resolve_ahead)
                    .unwrap_or(10)
                    .saturating_mul(1_000_000_000),
                unix_now_ns(),
            )?;
            // Black/silence for an item that cannot be resolved (0 = skip without fill).
            sched_cfg.fill = playout_core::scheduler::FillPolicy::Fixed(
                i64::try_from(skip_fallback)
                    .unwrap_or(2)
                    .saturating_mul(1_000_000_000),
            );
            let mut program = ProgramConfig::new(format, Output::Srt(srt.clone()));
            program.video_bitrate_kbps = video_bitrate;
            program.audio_bitrate_kbps = audio_bitrate;
            program.monitor = whep.monitor_config()?;
            // Fail fast on bad WHEP/TURN settings, before the output is touched.
            let whep_shims = whep.start_shims().await?;
            if control.scte35_enabled {
                program.scte35 = Some(playout_pipeline::Scte35Out {
                    pid: control.scte35_pid,
                    null_interval_ms: control.scte35_null_interval_ms,
                });
            }
            tracing::info!(
                output = %srt, playlist = %pl.id, revision = pl.revision, items = pl.items.len(),
                looping = pl.loop_playlist, "starting playlist playout"
            );
            let mut pcfg = PlayoutConfig::new(program);
            pcfg.park_on_stop = true;
            let playout = Playout::start_commanded(pcfg).context("starting playout")?;
            let (driver, controller) = SchedulerDriver::start(
                &playout,
                sched_cfg,
                pl,
                resolver,
                tokio::runtime::Handle::current(),
            )
            .context("starting scheduler driver")?;
            // HTTP control API. A bind failure must not stop the output.
            whep.default_srt_view_url(&srt_uri);
            let whep_wiring = whep.wiring(playout.monitor(), whep_shims)?;
            let http_args = control.clone();
            let ctl = Arc::new(controller);
            let ctl_http = ctl.clone();
            tokio::spawn(async move {
                if let Err(e) =
                    control::serve(&http_args, Some(ctl_http), whep_wiring, pl_source).await
                {
                    tracing::error!("{e:#}; continuing without the HTTP control API");
                }
            });
            let code = drive(playout).await;
            control::write_event_log(&control, &*ctl);
            driver.stop();
            code
        }
    }
}

fn unix_now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Resolves on Ctrl-C (SIGINT) or SIGTERM (container stop).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(e) => {
                tracing::warn!("cannot install the SIGTERM handler: {e}");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Initial playlist: file, inline JSON or URL (in that order). With none of them an empty playlist
/// is used if `allow_empty`, otherwise it is an error.
async fn load_playlist(
    path: Option<&std::path::Path>,
    json: Option<&str>,
    url: Option<&str>,
    allow_empty: bool,
) -> Result<Playlist> {
    let source = playlist_source(path, json, url);
    if source == PlaylistSource::Empty && allow_empty {
        tracing::info!(
            playlist_source = source.as_str(),
            "initial playlist source: empty (black/silence until PUT /playlist); the server keeps \
             no state, so a playlist from a previous process is not restored"
        );
    } else if source != PlaylistSource::Empty {
        // Only the kind of source: never the URL (may carry a token) or the JSON content.
        tracing::info!(
            playlist_source = source.as_str(),
            "initial playlist source: {}",
            source.as_str()
        );
    }
    let text = if let Some(p) = path {
        std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?
    } else if let Some(j) = json.filter(|j| !j.trim().is_empty()) {
        j.to_string()
    } else if let Some(u) = url.filter(|u| !u.trim().is_empty()) {
        fetch_playlist(u).await?
    } else if allow_empty {
        return Ok(empty_playlist());
    } else {
        bail!("no playlist: set --playlist, PLAYOUT_PLAYLIST_JSON or PLAYOUT_PLAYLIST_URL (or PLAYOUT_ALLOW_EMPTY=true)");
    };
    let pl = if allow_empty {
        Playlist::from_json_allow_empty(&text)
    } else {
        Playlist::from_json(&text)
    };
    pl.context("invalid playlist")
}

/// Which initial playlist source applies, in the precedence `load_playlist` uses.
fn playlist_source(
    path: Option<&std::path::Path>,
    json: Option<&str>,
    url: Option<&str>,
) -> PlaylistSource {
    if path.is_some() {
        PlaylistSource::File
    } else if json.is_some_and(|j| !j.trim().is_empty()) {
        PlaylistSource::Json
    } else if url.is_some_and(|u| !u.trim().is_empty()) {
        PlaylistSource::Url
    } else {
        PlaylistSource::Empty
    }
}

fn empty_playlist() -> Playlist {
    Playlist {
        id: "playlist".into(),
        revision: 1,
        name: None,
        loop_playlist: false,
        items: vec![],
    }
}

/// GET the playlist (20 s timeout, 3 attempts). The URL is never logged (it may carry a token).
async fn fetch_playlist(url: &str) -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;
    let mut last = String::new();
    for attempt in 1..=3u64 {
        match client
            .get(url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
        {
            Ok(r) => match r.text().await {
                Ok(t) => return Ok(t),
                Err(e) => last = e.without_url().to_string(),
            },
            Err(e) => last = e.without_url().to_string(),
        }
        tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
    }
    bail!("could not fetch PLAYOUT_PLAYLIST_URL: {last}")
}

/// Run until the output finishes or Ctrl-C/SIGTERM, logging status periodically.
async fn drive(playout: Playout) -> Result<i32> {
    let status = playout.status_handle();
    let ctrl_c = shutdown_signal();
    tokio::pin!(ctrl_c);
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    let mut last_log = std::time::Instant::now();
    let mut stopping: Option<std::time::Instant> = None;
    loop {
        tokio::select! {
            _ = &mut ctrl_c, if stopping.is_none() => {
                tracing::info!("shutdown signal: draining and shutting down");
                playout.stop();
                stopping = Some(std::time::Instant::now());
            }
            _ = tick.tick() => {
                // The engine thread is parked after it stops (`park_on_stop`), so the state, not the
                // thread, tells that it is done.
                if matches!(
                    status.snapshot().state,
                    playout_pipeline::PlayState::Stopped | playout_pipeline::PlayState::Finished
                ) {
                    break;
                }
                if stopping.is_some_and(|t| t.elapsed() > Duration::from_secs(20)) {
                    tracing::warn!("engine did not stop within 20 s; exiting anyway");
                    break;
                }
                if last_log.elapsed() >= Duration::from_secs(10) {
                    last_log = std::time::Instant::now();
                    let s = status.snapshot();
                    tracing::info!(
                        state = ?s.state, output = ?s.output,
                        item = s.current.as_ref().map(|c| c.uri.as_str()).unwrap_or("-"),
                        position = %s.current.as_ref().map(|c| c.position).unwrap_or_default(),
                        fill_frames = s.fill_video_frames, underflows = s.underflows,
                        "status"
                    );
                }
            }
        }
    }
    let final_status = status.snapshot();
    // Dropping `Playout` would join the parked engine thread; the process ends right after this
    // (`hard_exit`), without the pipeline teardown that can abort inside GLib.
    std::mem::forget(playout);
    tracing::info!(
        completed = final_status.clips_completed,
        failed = final_status.clips_failed,
        skipped = final_status.items_skipped,
        fill_frames = final_status.fill_video_frames,
        "playout finished"
    );
    Ok(if final_status.clips_failed > 0 { 1 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn empty_playlist_needs_the_flag() {
        assert!(load_playlist(None, None, None, false).await.is_err());
        let p = load_playlist(None, None, None, true).await.unwrap();
        assert!(p.items.is_empty());
        let p = load_playlist(None, Some(r#"{"id":"x","items":[]}"#), None, true)
            .await
            .unwrap();
        assert!(p.items.is_empty());
        assert!(
            load_playlist(None, Some(r#"{"id":"x","items":[]}"#), None, false)
                .await
                .is_err(),
            "default stays: playlist has no items"
        );
    }

    #[test]
    fn playlist_source_follows_load_precedence() {
        let f = Some(std::path::Path::new("/x.json"));
        assert_eq!(
            playlist_source(f, Some("{}"), Some("http://u")),
            PlaylistSource::File
        );
        assert_eq!(
            playlist_source(None, Some("{}"), Some("http://u")),
            PlaylistSource::Json
        );
        assert_eq!(
            playlist_source(None, Some(" "), Some("http://u")),
            PlaylistSource::Url
        );
        assert_eq!(playlist_source(None, None, Some("")), PlaylistSource::Empty);
    }

    #[tokio::test]
    async fn inline_json_playlist_is_loaded() {
        let j = r#"{"id":"x","items":[{"id":"a","tams":{"store":"http://localhost:1","flow_id":"00000000-0000-0000-0000-000000000001","timerange":"[0:0_5:0)"}}]}"#;
        let p = load_playlist(None, Some(j), None, false).await.unwrap();
        assert_eq!(p.items.len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sigterm_is_a_graceful_shutdown_signal() {
        let waiter = tokio::spawn(shutdown_signal());
        tokio::time::sleep(Duration::from_millis(300)).await;
        let pid = std::process::id().to_string();
        let st = std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap();
        assert!(st.success());
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("shutdown_signal resolves on SIGTERM")
            .unwrap();
    }
}
