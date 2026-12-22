//! HTTP control API (contract C4, `docs/ARCHITECTURE.md`; hand-maintained [`openapi.json`](OPENAPI_JSON)).
//!
//! Router, optional bearer auth, request log, problem+json errors, error mapping, the OpenAPI
//! document and the handlers behind [`PlayoutControl`]. While the pipeline is not up
//! (`control = None`) control routes answer 503 `not_ready`.
//!
//! Handlers stay thin and only talk to [`PlayoutControl`]; `playout-pipeline`'s `PlayoutController`
//! (contract C3) implements it. Keeping a trait here lets the handlers be tested with a mock,
//! without GStreamer.

mod auth;
mod config;
mod error;
mod handlers;
mod pipeline;
mod state;

#[allow(unused_imports)]
pub use config::{serve, write_event_log, ControlArgs, Detached};
#[allow(unused_imports)]
pub use error::{ApiError, ERROR_CODES};
#[allow(unused_imports)]
pub use state::AppState;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{from_fn, from_fn_with_state};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use playout_core::control::{ControlError, ControlView, EditApplied, StatusEvent};
use playout_core::edit::EditRequest;
use playout_core::loudness::{LoudnessError, LoudnessSettings, LoudnessState};
use playout_core::Playlist;
use std::future::Future;
use std::sync::Arc;

/// The hand-maintained OpenAPI document served at `GET /openapi.json`.
pub const OPENAPI_JSON: &str = include_str!("openapi.json");

/// Maximum request body size (1 MiB); larger bodies get 413 `payload_too_large`.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Every route of the API as `(method, path)`. A test asserts that each one is documented in
/// [`OPENAPI_JSON`] and vice versa.
#[allow(dead_code)] // asserted against openapi.json in tests
pub const ROUTES: &[(&str, &str)] = &[
    ("GET", "/playlist"),
    ("PUT", "/playlist"),
    ("PATCH", "/playlist"),
    ("POST", "/take"),
    ("POST", "/cut"),
    ("GET", "/status"),
    ("GET", "/events"),
    ("GET", "/api/loudness"),
    ("PUT", "/api/loudness"),
    ("GET", "/openapi.json"),
    ("GET", "/health"),
    ("GET", "/ready"),
    ("GET", "/version"),
];

/// Why a [`LoudnessControl`] call failed. The handler validates settings in `playout-core`
/// before [`LoudnessControl::set_loudness`] is called; the pipeline validates again when it
/// applies them and reports a rejection as [`Invalid`](Self::Invalid).
#[derive(Debug, Clone, PartialEq)]
pub enum LoudnessControlError {
    /// The control surface has no loudness-capable pipeline (501 `not_implemented`).
    NotImplemented,
    /// The pipeline rejected the settings (400 `invalid_json` / 422 `invalid_loudness`).
    Invalid(LoudnessError),
}

/// Loudness surface behind `GET`/`PUT /api/loudness` (ADR 0002 §8, §9).
///
/// The defaults answer [`LoudnessControlError::NotImplemented`] (501), for control surfaces
/// without a loudness-capable pipeline. `PlayoutController` overrides both methods.
pub trait LoudnessControl: Send + Sync + 'static {
    /// Effective settings plus the latest measurement (`measured` is present also when off).
    fn loudness(&self) -> Result<LoudnessState, LoudnessControlError> {
        Err(LoudnessControlError::NotImplemented)
    }
    /// Apply already validated settings live and return the new state.
    fn set_loudness(
        &self,
        settings: LoudnessSettings,
    ) -> impl Future<Output = Result<LoudnessState, LoudnessControlError>> + Send {
        let _ = settings;
        std::future::ready(Err(LoudnessControlError::NotImplemented))
    }
}

/// Control surface the handlers call. Implemented by `playout-pipeline::PlayoutController` (contract C3).
///
/// Mutating calls return only after the scheduler has applied or rejected the request (single
/// scheduler thread, no shared mutable state); pre-flight (flow exists, covers range, format
/// matches; max 8 in parallel, 5 s each) happens inside `edit`.
pub trait PlayoutControl: LoudnessControl {
    /// Apply an edit (`PUT`/`PATCH`). `req.if_match` is filled from the `If-Match` header.
    fn edit(
        &self,
        req: EditRequest,
    ) -> impl Future<Output = Result<EditApplied, ControlError>> + Send;
    /// Put `item_id` on air now.
    fn take(
        &self,
        item_id: &str,
        if_match: Option<u64>,
    ) -> impl Future<Output = Result<EditApplied, ControlError>> + Send;
    /// End the on-air item now.
    fn cut(
        &self,
        if_match: Option<u64>,
    ) -> impl Future<Output = Result<EditApplied, ControlError>> + Send;
    /// Snapshot of the playlist including its revision.
    fn playlist(&self) -> Arc<Playlist>;
    /// Status snapshot.
    fn view(&self) -> ControlView;
    /// Events with id greater than `id` (ring buffer, 1000 entries).
    fn events_since(&self, id: u64) -> Vec<StatusEvent>;
}

/// Control API configuration.
#[derive(Clone, Default)]
pub struct ControlConfig {
    /// `CONTROL_API_TOKEN`: when set, control routes require `Authorization: Bearer <token>`.
    /// The WHEP monitor (`view` scope) accepts it too, next to `MONITOR_VIEW_TOKEN`; the view token
    /// is never accepted here. On Liivo the OSC auth gate additionally blocks the control
    /// routes for users without a session; the server itself cannot tell (README, "Who can reach what").
    /// Never logged (no `Debug` derive on purpose).
    pub token: Option<Arc<str>>,
    /// WHEP confidence monitor (M4); `None` = not mounted (monitor disabled or not wired).
    pub whep: Option<crate::whep::WhepWiring>,
    /// Where the initial playlist came from, reported as `playlist_source` in `GET /status`.
    pub playlist_source: PlaylistSource,
}

/// Source of the initial playlist at process start. The server keeps no state (ADR 0001 §12),
/// so a restarted instance always comes back with this playlist, not with later edits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlaylistSource {
    /// `--playlist` file.
    File,
    /// `PLAYOUT_PLAYLIST_JSON`.
    Json,
    /// `PLAYOUT_PLAYLIST_URL`.
    Url,
    /// None configured (`PLAYOUT_ALLOW_EMPTY`): black/silence until `PUT /playlist`.
    #[default]
    Empty,
}

impl PlaylistSource {
    pub fn as_str(self) -> &'static str {
        match self {
            PlaylistSource::File => "file",
            PlaylistSource::Json => "json",
            PlaylistSource::Url => "url",
            PlaylistSource::Empty => "empty",
        }
    }
}

impl ControlConfig {
    /// Log the startup warning required when no token is configured (never prints the token).
    pub fn warn_if_open(&self) {
        if self.token.is_none() {
            tracing::warn!(
                "CONTROL_API_TOKEN is not set: the control API has no authentication; \
                 rely on the network or the OSC gate"
            );
            if self.view_protected() {
                tracing::warn!(
                    "MONITOR_VIEW_TOKEN is set but CONTROL_API_TOKEN is not: the monitor is \
                     protected while the control API (/playlist, /take, /cut) is open"
                );
            }
        }
    }

    /// A view-only monitor token (`MONITOR_VIEW_TOKEN`) is configured on the mounted monitor.
    pub fn view_protected(&self) -> bool {
        self.whep
            .as_ref()
            .is_some_and(|w| w.cfg.view_token.is_some())
    }
}

/// Build the router. `control = None` means the pipeline is not up yet (`/ready` answers 503).
pub fn router<C: PlayoutControl>(cfg: &ControlConfig, control: Option<Arc<C>>) -> Router {
    use axum::routing::post;
    let state = Arc::new(AppState {
        control,
        playlist_source: cfg.playlist_source,
    });

    let protected = Router::new()
        .route(
            "/playlist",
            get(handlers::get_playlist::<C>)
                .put(handlers::put_playlist::<C>)
                .patch(handlers::patch_playlist::<C>),
        )
        .route("/take", post(handlers::post_take::<C>))
        .route("/cut", post(handlers::post_cut::<C>))
        .route("/status", get(handlers::get_status::<C>))
        .route("/events", get(handlers::get_events::<C>))
        .route(
            "/api/loudness",
            get(handlers::get_loudness::<C>).put(handlers::put_loudness::<C>),
        )
        .layer(from_fn_with_state(cfg.token.clone(), auth::require_token));

    let platform = Router::new()
        .route("/openapi.json", get(openapi))
        .route("/health", get(health))
        .route("/ready", get(ready::<C>))
        .route("/version", get(version));

    let mut app = protected.merge(platform);
    if let Some(w) = &cfg.whep {
        app = app.merge(crate::whep::router(
            w.cfg.clone(),
            w.monitor.clone(),
            cfg.token.clone(),
        ));
    }
    app.with_state(state)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(from_fn(auth::log_and_normalize))
}

async fn openapi() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        OPENAPI_JSON,
    )
}

async fn health() -> impl IntoResponse {
    StatusCode::OK
}

async fn ready<C: PlayoutControl>(State(st): State<Arc<AppState<C>>>) -> impl IntoResponse {
    if st.control.is_some() {
        StatusCode::OK.into_response()
    } else {
        ApiError::not_ready("playout pipeline is not running yet").into_response()
    }
}

async fn version() -> impl IntoResponse {
    axum::Json(serde_json::json!({
        "name": "open-playout",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

#[cfg(test)]
mod tests;
