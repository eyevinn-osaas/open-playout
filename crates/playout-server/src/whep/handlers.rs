//! WHEP HTTP handlers (M4.md C3, RFC 9725 where practical).
//!
//! Logging: only status/latency via the control request log (method + path); never SDP bodies,
//! `Authorization`, `Link` headers or TURN credentials. Errors are problem+json.

use super::ice::{client_ice_servers, link_headers, parse_sdpfrag, relay_protocols, session_ice};
use super::WhepState;
use crate::control::ApiError;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use playout_pipeline::monitor::{IcePolicy, MonitorError, SessionId};
use serde_json::{json, Map};
use std::time::{SystemTime, UNIX_EPOCH};

const VIEWER_HTML: &str = include_str!("viewer.html");
const SDP: &str = "application/sdp";
const SDPFRAG: &str = "application/trickle-ice-sdpfrag";
const RETRY_AFTER_S: &str = "5";

pub(super) fn routes<S: Clone + Send + Sync + 'static>(state: WhepState) -> Router<S> {
    let whep = Router::new()
        .route(
            "/whep",
            post(post_offer).options(options_whep).get(options_whep),
        )
        .route(
            "/whep/{id}",
            axum::routing::patch(patch_session)
                .delete(delete_session)
                .options(options_session),
        )
        .layer(axum::middleware::from_fn_with_state(state.clone(), cors));
    Router::new()
        .route("/monitor", get(viewer_page))
        .route("/monitor/status", get(status))
        .route("/monitor/stats", get(stats))
        .merge(whep)
        .with_state(state)
}

pub(super) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn err(status: StatusCode, code: &'static str, detail: impl Into<String>) -> ApiError {
    ApiError {
        status,
        code,
        detail: detail.into(),
        extra: Map::new(),
    }
}

/// Constant-time byte comparison (length leaks, content does not).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

/// `view` scope: open when neither the control token nor `MONITOR_VIEW_TOKEN` is set; otherwise
/// the bearer must match one of the configured tokens (both compared in constant time).
fn bearer_ok(state: &WhepState, headers: &HeaderMap) -> bool {
    let view = state.cfg.view_token.as_ref().map(|t| t.expose());
    if state.token.is_none() && view.is_none() {
        return true;
    }
    let Some(t) = bearer(headers) else {
        return false;
    };
    // evaluate both, so the timing does not tell which token matched
    let control = state
        .token
        .as_deref()
        .is_some_and(|e| ct_eq(t.as_bytes(), e.as_bytes()));
    let viewer = view.is_some_and(|e| ct_eq(t.as_bytes(), e.as_bytes()));
    control | viewer
}

fn require_auth(state: &WhepState, headers: &HeaderMap) -> Result<(), ApiError> {
    if bearer_ok(state, headers) {
        Ok(())
    } else {
        Err(ApiError::unauthorized())
    }
}

fn require_enabled(state: &WhepState) -> Result<(), ApiError> {
    if state.cfg.enabled {
        Ok(())
    } else {
        Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "monitor_disabled",
            "the monitor is disabled",
        ))
    }
}

fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(200).collect()
}

fn map_monitor_error(e: MonitorError) -> (ApiError, bool) {
    // The bool asks for `Retry-After`.
    match e {
        MonitorError::Disabled => (
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "monitor_disabled",
                "the monitor is disabled",
            ),
            false,
        ),
        MonitorError::NotReady => (
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "not_ready",
                "the monitor is not ready",
            ),
            true,
        ),
        MonitorError::Full { max } => (
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "monitor_full",
                format!("viewer limit reached ({max})"),
            ),
            true,
        ),
        MonitorError::InvalidOffer(m) => (
            err(StatusCode::BAD_REQUEST, "invalid_offer", clean(&m)),
            false,
        ),
        MonitorError::NoCommonCodec(m) => (
            err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "no_common_codec",
                clean(&m),
            ),
            false,
        ),
        MonitorError::GatherTimeout => (
            err(
                StatusCode::GATEWAY_TIMEOUT,
                "ice_gather_timeout",
                "no ICE candidates could be gathered (check TURN reachability and credentials)",
            ),
            false,
        ),
        MonitorError::UnknownSession => (
            err(
                StatusCode::NOT_FOUND,
                "unknown_session",
                "no such WHEP session",
            ),
            false,
        ),
        MonitorError::Internal(m) => {
            tracing::warn!(target: "whep", error = %clean(&m), "monitor internal error");
            (
                err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "not_ready",
                    "monitor error, try again",
                ),
                true,
            )
        }
    }
}

fn api_error(e: MonitorError) -> Response {
    let (e, retry) = map_monitor_error(e);
    let mut resp = e.into_response();
    if retry {
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static(RETRY_AFTER_S));
    }
    resp
}

fn media_type_is(headers: &HeaderMap, want: &str) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case(want)
        })
        .unwrap_or(false)
}

async fn read_body(state: &WhepState, headers: &HeaderMap, body: Body) -> Result<String, ApiError> {
    let limit = state.cfg.max_body_bytes;
    let too_large = || {
        err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            format!("body exceeds {limit} bytes"),
        )
    };
    if let Some(len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
    {
        if len > limit {
            return Err(too_large());
        }
    }
    let bytes = axum::body::to_bytes(body, limit)
        .await
        .map_err(|_| too_large())?;
    String::from_utf8(bytes.to_vec()).map_err(|_| {
        err(
            StatusCode::BAD_REQUEST,
            "invalid_offer",
            "body is not UTF-8",
        )
    })
}

fn unsupported_media(want: &str) -> ApiError {
    err(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "unsupported_media_type",
        format!("Content-Type must be {want}"),
    )
}

fn add_links(h: &mut HeaderMap, links: Vec<String>) {
    for l in links {
        if let Ok(v) = HeaderValue::from_str(&l) {
            h.append(header::LINK, v);
        }
    }
}

fn sdp_attr(sdp: &str, name: &str) -> Option<String> {
    let prefix = format!("a={name}:");
    sdp.lines()
        .map(|l| l.trim())
        .find_map(|l| l.strip_prefix(prefix.as_str()))
        .map(|v| v.to_string())
}

fn etag_for(ufrag: Option<&str>, fallback: &str) -> String {
    let v: String = ufrag
        .unwrap_or(fallback)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "+/=-_.".contains(*c))
        .collect();
    format!("\"{v}\"")
}

// ---- CORS -------------------------------------------------------------------------------------

async fn cors(State(state): State<WhepState>, req: Request, next: Next) -> Response {
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let mut resp = next.run(req).await;
    let list = &state.cfg.cors_origins;
    let allow = if list.iter().any(|o| o.trim() == "*") {
        Some(HeaderValue::from_static("*"))
    } else {
        origin
            .as_deref()
            .filter(|o| list.iter().any(|a| a.trim() == *o))
            .and_then(|o| HeaderValue::from_str(o).ok())
    };
    let h = resp.headers_mut();
    if let Some(v) = allow {
        let echoed = v != "*";
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, v);
        if echoed {
            h.append(header::VARY, HeaderValue::from_static("Origin"));
        }
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("POST, PATCH, DELETE, OPTIONS"),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("Content-Type, Authorization, If-Match"),
        );
        h.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static(
                "Location, Link, ETag, Accept-Patch, Retry-After, X-Ice-Transport-Policy",
            ),
        );
        h.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
    }
    resp
}

// ---- viewer page and status ---------------------------------------------------------------------

async fn viewer_page(State(state): State<WhepState>) -> Response {
    if !state.cfg.enabled {
        return err(
            StatusCode::NOT_FOUND,
            "monitor_disabled",
            "the monitor is disabled",
        )
        .into_response();
    }
    let mut resp = (StatusCode::OK, VIEWER_HTML).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; connect-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'",
        ),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

/// CPU / memory history and the SRT view address for the monitor page (bearer required).
async fn stats(State(state): State<WhepState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let (samples, limits) = state.sampler.snapshot();
    let body = json!({
        "interval_s": super::sysmon::INTERVAL.as_secs(),
        "samples": samples,
        "limits": limits,
        "srt_view_url": state.cfg.srt_view_url.as_ref().map(|u| u.expose()),
        // null together with `srt_view_url`
        "srt_view_url_derived": state.cfg.srt_view_url.as_ref().map(|_| state.cfg.srt_view_url_derived),
    });
    let mut resp = (StatusCode::OK, axum::Json(body)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn status(State(state): State<WhepState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let stats = state.monitor.stats();
    let closes = state.recent_closes();
    let mut v = serde_json::to_value(&stats).unwrap_or_else(|_| json!({}));
    if let Some(o) = v.as_object_mut() {
        o.insert(
            "policy".into(),
            json!(match state.cfg.ice.policy {
                IcePolicy::All => "all",
                IcePolicy::Relay => "relay",
            }),
        );
        o.insert("enabled".into(), json!(state.cfg.enabled && stats.enabled));
        // webrtcbin stats have no relay protocol: derive it from the configured TURN URLs. Exact
        // when one protocol is configured; with a mix the candidates cannot be told apart here.
        o.insert("recent_closes".into(), json!(closes));
        annotate_relay_protocol(o, &relay_protocols(&state.cfg.ice));
    }
    let mut resp = (StatusCode::OK, axum::Json(v)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

// ---- WHEP ---------------------------------------------------------------------------------------

async fn options_whep(State(state): State<WhepState>, headers: HeaderMap) -> Response {
    // Credentials only when no token is required, or when the caller proves it holds the control
    // or view token (the viewer page sends it on its same-origin discovery request; a CORS
    // preflight cannot).
    let with_creds = bearer_ok(&state, &headers);
    let servers = client_ice_servers(&state.cfg.ice, (state.clock)(), with_creds);
    let mut resp = StatusCode::NO_CONTENT.into_response();
    let h = resp.headers_mut();
    h.insert(
        HeaderName::from_static("accept-post"),
        HeaderValue::from_static(SDP),
    );
    h.insert(
        HeaderName::from_static("x-ice-transport-policy"),
        HeaderValue::from_static(match state.cfg.ice.policy {
            IcePolicy::All => "all",
            IcePolicy::Relay => "relay",
        }),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    add_links(h, link_headers(&servers));
    resp
}

async fn options_session() -> Response {
    let mut resp = StatusCode::NO_CONTENT.into_response();
    resp.headers_mut().insert(
        header::ALLOW,
        HeaderValue::from_static("PATCH, DELETE, OPTIONS"),
    );
    resp
}

async fn post_offer(State(state): State<WhepState>, headers: HeaderMap, body: Body) -> Response {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    if let Err(e) = require_enabled(&state) {
        return e.into_response();
    }
    if !media_type_is(&headers, SDP) {
        return unsupported_media(SDP).into_response();
    }
    let offer = match read_body(&state, &headers, body).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    if !offer.trim_start().starts_with("v=0") {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_offer",
            "body is not an SDP offer",
        )
        .into_response();
    }
    let now = (state.clock)();
    let ice = session_ice(&state.cfg.ice, &state.shims, now);
    let session = match state.monitor.create_session(&offer, ice).await {
        Ok(s) => s,
        Err(e) => return api_error(e),
    };
    // Remember the offer's ICE ufrag to tell a later restart from plain trickle.
    state.remember_ufrag(&session.id, sdp_attr(&offer, "ice-ufrag"));

    let client_servers = client_ice_servers(&state.cfg.ice, now, true);
    let etag = etag_for(
        sdp_attr(&session.answer_sdp, "ice-ufrag").as_deref(),
        &session.id.0,
    );
    let mut resp = (StatusCode::CREATED, session.answer_sdp).into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(SDP));
    if let Ok(v) = HeaderValue::from_str(&format!("/whep/{}", session.id.0)) {
        h.insert(header::LOCATION, v);
    }
    if let Ok(v) = HeaderValue::from_str(&etag) {
        h.insert(header::ETAG, v);
    }
    h.insert(
        HeaderName::from_static("accept-patch"),
        HeaderValue::from_static(SDPFRAG),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    add_links(h, link_headers(&client_servers));
    resp
}

async fn patch_session(
    State(state): State<WhepState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    if !media_type_is(&headers, SDPFRAG) {
        return unsupported_media(SDPFRAG).into_response();
    }
    let sid = SessionId(id);
    if !state.monitor.stats().sessions.iter().any(|s| s.id == sid) {
        return api_error(MonitorError::UnknownSession);
    }
    let text = match read_body(&state, &headers, body).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let frag = match parse_sdpfrag(&text) {
        Ok(f) => f,
        Err(e) => {
            return err(StatusCode::BAD_REQUEST, "invalid_offer", e.to_string()).into_response()
        }
    };
    let mline = frag
        .mline_index
        .or_else(|| frag.mid.as_deref().and_then(|m| m.parse().ok()))
        .unwrap_or(0);

    if let (Some(u), Some(_)) = (&frag.ufrag, &frag.pwd) {
        let changed = match state.known_ufrag(&sid) {
            Some(k) => &k != u,
            None => frag.candidates.is_empty() && !frag.end_of_candidates,
        };
        if changed {
            // webrtcbin (1.28) cannot restart ICE on a live session: the client opens a new one.
            return err(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "ICE restart is not supported; delete this session and open a new one with POST /whep",
            )
            .into_response();
        }
    }
    for c in &frag.candidates {
        if let Err(e) = state.monitor.add_remote_candidate(&sid, mline, c) {
            return api_error(e);
        }
    }
    if frag.end_of_candidates {
        if let Err(e) = state.monitor.add_remote_candidate(&sid, mline, "") {
            return api_error(e);
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn delete_session(
    State(state): State<WhepState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let sid = SessionId(id);
    state.forget_ufrag(&sid);
    if state.monitor.close_session(&sid) {
        StatusCode::OK.into_response()
    } else {
        api_error(MonitorError::UnknownSession)
    }
}

/// Adds `turn_protocols` and per-session `selected_pair.relay_protocol` (null unless relayed).
pub(super) fn annotate_relay_protocol(o: &mut Map<String, serde_json::Value>, protos: &[&str]) {
    o.insert("turn_protocols".into(), json!(protos));
    let single = (protos.len() == 1).then(|| protos[0]);
    if let Some(sessions) = o.get_mut("sessions").and_then(|s| s.as_array_mut()) {
        for s in sessions {
            if let Some(p) = s.get_mut("selected_pair").and_then(|p| p.as_object_mut()) {
                let relay = p.get("relay").and_then(|r| r.as_bool()).unwrap_or(false);
                p.insert(
                    "relay_protocol".into(),
                    if relay { json!(single) } else { json!(null) },
                );
            }
        }
    }
}
