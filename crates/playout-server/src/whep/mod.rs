//! WHEP confidence monitor signalling (M4, `docs/ARCHITECTURE.md` C2/C3). **Phase 0 stub**: types,
//! routes and function signatures are frozen; handlers answer 501 `not_implemented` until the
//! whep-engineer fills them in. Only `MonitorHandle` (from `playout-pipeline`) is used: no
//! GStreamer types here.
//!
//! Files: `mod.rs` (config + router), `ice.rs` (pure ICE-server/credential logic),
//! `tls_shim.rs` (`turns:` through a loopback TLS shim, D6), `args.rs` (env/CLI flags),
//! `viewer.html` (served at `GET /monitor`).

mod args;
mod handlers;
mod ice;
mod sysmon;
mod tls_shim;

#[allow(unused_imports)]
pub use args::WhepArgs;
#[allow(unused_imports)]
pub use ice::{
    client_ice_servers, link_headers, parse_sdpfrag, rest_credentials, session_ice, Frag, FragError,
};
#[allow(unused_imports)]
pub use tls_shim::TlsShims;

use axum::Router;
use playout_pipeline::monitor::{
    CloseReason, IcePolicy, MonitorEvent, MonitorHandle, SecretString, SessionId,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Routes of the WHEP surface as `(method, path)`; a test asserts they are documented in
/// `control/openapi.json` (together with `control::ROUTES`). `OPTIONS /whep` is documented too.
#[allow(dead_code)] // asserted against openapi.json in tests
pub const WHEP_ROUTES: &[(&str, &str)] = &[
    ("GET", "/monitor"),
    ("GET", "/monitor/status"),
    ("GET", "/monitor/stats"),
    ("OPTIONS", "/whep"),
    ("GET", "/whep"),
    ("POST", "/whep"),
    ("PATCH", "/whep/{id}"),
    ("DELETE", "/whep/{id}"),
];

/// TURN REST API (HMAC-SHA1, coturn `use-auth-secret`) settings.
#[derive(Clone, Debug)]
pub struct RestCredConfig {
    pub secret: SecretString,
    /// Credential lifetime (`WHEP_TURN_CRED_TTL_S`, default 3600 s).
    pub ttl: Duration,
    /// The `<label>` part of `<unix_expiry>:<label>` (`WHEP_TURN_USER_LABEL`, default `playout`).
    pub label: String,
}

/// ICE-server configuration handed to clients (Link headers) and used by our own `webrtcbin`.
#[derive(Clone, Debug)]
pub struct IceSettings {
    pub policy: IcePolicy,
    /// `stun:host:port` URLs.
    pub stun_urls: Vec<String>,
    /// `turn:` / `turns:` URLs, optionally `?transport=udp|tcp`.
    pub turn_urls: Vec<String>,
    /// Static long-term credentials (`WHEP_TURN_USERNAME`, `WHEP_TURN_CREDENTIAL`).
    pub static_cred: Option<(String, SecretString)>,
    /// TURN REST credentials; win over `static_cred` when both are set.
    pub rest: Option<RestCredConfig>,
    /// Extra PEM CA for the `turns:` shim (`WHEP_TURN_CA_FILE`).
    #[allow(dead_code)] // read through WhepArgs (shim start), not via IceSettings
    pub tls_ca_file: Option<PathBuf>,
    /// `WHEP_TURN_ALLOW_UDP`: under relay policy keep `turn:` UDP URLs for the server's own
    /// webrtcbin (needs outbound UDP from the host; default false = UDP URLs dropped).
    pub allow_udp: bool,
}

/// WHEP surface configuration.
#[derive(Clone, Debug)]
pub struct WhepConfig {
    pub enabled: bool,
    /// `*` or an explicit origin list (`WHEP_CORS_ORIGINS`).
    pub cors_origins: Vec<String>,
    pub ice: IceSettings,
    /// Maximum SDP body (default 64 KiB; larger: 413).
    pub max_body_bytes: usize,
    /// Loopback TLS shims for `turns:` URLs (D6); [`TlsShims::none`] when there are none.
    pub shims: Arc<TlsShims>,
    /// SRT address a viewer can play the program from (`MONITOR_SRT_VIEW_URL`); shown on the
    /// monitor page to callers holding the bearer token only (it may carry a passphrase).
    pub srt_view_url: Option<SecretString>,
    /// `srt_view_url` was derived from the output address (`PlayoutSrtUri`), not set with
    /// `MONITOR_SRT_VIEW_URL`; the viewer marks it, since viewers may not reach that host.
    pub srt_view_url_derived: bool,
    /// `MONITOR_VIEW_TOKEN`: view-only bearer for the `view` scope (`/monitor/status`,
    /// `/monitor/stats`, `POST`/`PATCH`/`DELETE /whep`, TURN credentials on discovery). Accepted next
    /// to the control token, never on control routes. `None` = only the control token (as before).
    pub view_token: Option<SecretString>,
}

/// What `control::router` needs to mount the WHEP surface.
#[derive(Clone)]
pub struct WhepWiring {
    pub cfg: Arc<WhepConfig>,
    pub monitor: MonitorHandle,
}

/// Wall clock in unix seconds; injectable so tests are deterministic.
type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

#[derive(Clone)]
struct WhepState {
    cfg: Arc<WhepConfig>,
    monitor: MonitorHandle,
    token: Option<Arc<str>>,
    shims: Arc<TlsShims>,
    clock: Clock,
    /// Session id -> current remote ICE ufrag, to tell an ICE restart from plain trickle.
    ufrags: Arc<Mutex<HashMap<String, String>>>,
    /// Last session closes (id, reason, when), newest last; fed from `MonitorEvent::Closed`.
    closes: Arc<Mutex<VecDeque<(String, CloseReason, Instant)>>>,
    /// CPU / memory history for the monitor page.
    sampler: sysmon::Sampler,
}

/// How many recent closes `/monitor/status` reports.
const RECENT_CLOSES: usize = 16;

impl WhepState {
    fn remember_ufrag(&self, id: &SessionId, ufrag: Option<String>) {
        let live: HashSet<String> = self
            .monitor
            .stats()
            .sessions
            .into_iter()
            .map(|s| s.id.0)
            .collect();
        let mut m = self.ufrags.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|k, _| live.contains(k)); // sessions the monitor closed on its own
        if let Some(u) = ufrag {
            m.insert(id.0.clone(), u);
        }
    }
    fn known_ufrag(&self, id: &SessionId) -> Option<String> {
        let m = self.ufrags.lock().unwrap_or_else(|e| e.into_inner());
        m.get(&id.0).cloned()
    }
    fn recent_closes(&self) -> Vec<serde_json::Value> {
        let c = self.closes.lock().unwrap_or_else(|e| e.into_inner());
        c.iter()
            .rev()
            .map(|(id, r, t)| serde_json::json!({"id": id, "reason": r, "age_s": t.elapsed().as_secs()}))
            .collect()
    }
    /// Follows monitor events: logs closes (id and reason only) and keeps the recent ones.
    fn spawn_event_task(&self) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut rx = self.monitor.subscribe();
        let (closes, ufrags) = (self.closes.clone(), self.ufrags.clone());
        rt.spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(MonitorEvent::Closed { id, reason }) => {
                        tracing::info!(target: "whep", session = %id.0, ?reason, "viewer session closed");
                        ufrags.lock().unwrap_or_else(|e| e.into_inner()).remove(&id.0);
                        let mut c = closes.lock().unwrap_or_else(|e| e.into_inner());
                        c.push_back((id.0, reason, Instant::now()));
                        while c.len() > RECENT_CLOSES {
                            c.pop_front();
                        }
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        });
    }
    fn forget_ufrag(&self, id: &SessionId) {
        let mut m = self.ufrags.lock().unwrap_or_else(|e| e.into_inner());
        m.remove(&id.0);
    }
}

/// Builds the WHEP routes. State is applied inside, so this merges into any parent router.
/// `token` is the control API token (D7). The `view` scope (`/monitor/status`, `/monitor/stats`,
/// POST/PATCH/DELETE `/whep`, TURN credentials on discovery) accepts it or the view-only
/// `WhepConfig::view_token` (`MONITOR_VIEW_TOKEN`); the view token never authorises control routes.
/// When neither is set the view scope is open. On the Liivo block `/whep` and `/monitor*` are
/// public paths, so here the tokens are the only check (see README, "Who can reach what").
pub fn router<S: Clone + Send + Sync + 'static>(
    cfg: Arc<WhepConfig>,
    monitor: MonitorHandle,
    token: Option<Arc<str>>,
) -> Router<S> {
    let shims = cfg.shims.clone();
    router_with(cfg, monitor, token, shims, Arc::new(handlers::now_unix))
}

fn router_with<S: Clone + Send + Sync + 'static>(
    cfg: Arc<WhepConfig>,
    monitor: MonitorHandle,
    token: Option<Arc<str>>,
    shims: Arc<TlsShims>,
    clock: Clock,
) -> Router<S> {
    let state = WhepState {
        cfg,
        monitor,
        token,
        shims,
        clock,
        ufrags: Arc::default(),
        closes: Arc::default(),
        sampler: sysmon::Sampler::default(),
    };
    state.spawn_event_task();
    state.sampler.spawn();
    handlers::routes(state)
}

/// A mounted monitor on a fake `MonitorHandle` for router-level tests elsewhere in the crate.
#[cfg(test)]
pub(crate) fn test_wiring(view_token: Option<&str>) -> WhepWiring {
    use playout_pipeline::monitor::FakeBehavior;
    WhepWiring {
        cfg: Arc::new(WhepConfig {
            enabled: true,
            cors_origins: vec!["*".into()],
            ice: IceSettings {
                policy: IcePolicy::All,
                stun_urls: vec![],
                turn_urls: vec![],
                static_cred: None,
                rest: None,
                tls_ca_file: None,
                allow_udp: false,
            },
            max_body_bytes: 64 * 1024,
            shims: Arc::new(TlsShims::none()),
            srt_view_url: None,
            srt_view_url_derived: false,
            view_token: view_token.map(SecretString::new),
        }),
        monitor: MonitorHandle::fake(FakeBehavior::accept(4)),
    }
}

#[cfg(test)]
mod tests;
