//! Thin axum handlers for the control API (contract C4, `docs/ARCHITECTURE.md`).
//!
//! They only parse the HTTP shape (JSON body, `If-Match`), call [`PlayoutControl`] and map errors
//! with `ApiError::from`. Bodies are read as raw bytes so a malformed body is a 400
//! `invalid_json` problem rather than a framework error; the 1 MiB limit (413) is a layer.

use super::error::ApiError;
use super::state::AppState;
use super::PlayoutControl;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use playout_core::control::EditApplied;
use playout_core::edit::{EditOp, EditRequest};
use playout_core::loudness::LoudnessSettings;
use playout_core::Playlist;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

type St<C> = State<Arc<AppState<C>>>;

fn control<C: PlayoutControl>(st: &AppState<C>) -> Result<&Arc<C>, ApiError> {
    st.control
        .as_ref()
        .ok_or_else(|| ApiError::not_ready("playout pipeline is not running yet"))
}

/// Parse `If-Match`: strong ETag `"7"` or bare `7`. Absent = `None`. Weak (`W/`) or non-numeric = 400.
pub fn parse_if_match(h: &HeaderMap) -> Result<Option<u64>, ApiError> {
    let Some(v) = h.get(header::IF_MATCH) else {
        return Ok(None);
    };
    let s = v
        .to_str()
        .map_err(|_| ApiError::invalid_json("If-Match is not valid text"))?
        .trim();
    let bad = || ApiError::invalid_json("If-Match must be the playlist revision, e.g. \"7\"");
    let inner = match s.strip_prefix('"') {
        Some(rest) => rest.strip_suffix('"').ok_or_else(bad)?,
        None => s,
    };
    inner.parse::<u64>().map(Some).map_err(|_| bad())
}

fn require_if_match(h: &HeaderMap) -> Result<u64, ApiError> {
    parse_if_match(h)?.ok_or_else(ApiError::precondition_required)
}

fn json_error(e: serde_json::Error) -> ApiError {
    // serde messages describe shape problems only; they never echo secrets.
    ApiError::invalid_json(e.to_string())
}

fn with_etag(status: StatusCode, revision: u64, body: &impl Serialize) -> Response {
    let mut resp = (status, axum::Json(body)).into_response();
    if let Ok(v) = HeaderValue::from_str(&format!("\"{revision}\"")) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    resp
}

/// Success body of edit/take/cut: [`EditApplied`] as JSON.
fn applied(status: StatusCode, a: &EditApplied) -> Response {
    with_etag(status, a.revision, a)
}

pub async fn get_playlist<C: PlayoutControl>(State(st): St<C>) -> Result<Response, ApiError> {
    let pl = control(&st)?.playlist();
    Ok(with_etag(StatusCode::OK, pl.revision, &*pl))
}

pub async fn put_playlist<C: PlayoutControl>(
    State(st): St<C>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let ctl = control(&st)?;
    let if_match = require_if_match(&headers)?;
    let playlist: Playlist = serde_json::from_slice(&body).map_err(json_error)?;
    let take = q.get("take").is_some_and(|v| v == "true" || v == "1");
    let a = ctl
        .edit(EditRequest {
            if_match: Some(if_match),
            take,
            op: EditOp::Replace { playlist },
        })
        .await?;
    Ok(applied(StatusCode::OK, &a))
}

pub async fn patch_playlist<C: PlayoutControl>(
    State(st): St<C>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let ctl = control(&st)?;
    let if_match = require_if_match(&headers)?;
    let mut req: EditRequest = serde_json::from_slice(&body).map_err(json_error)?;
    req.if_match = Some(if_match); // the header is the only source of the revision
    let a = ctl.edit(req).await?;
    Ok(applied(StatusCode::OK, &a))
}

#[derive(Deserialize)]
struct TakeBody {
    item_id: String,
    #[serde(default)]
    if_match: Option<u64>,
}

pub async fn post_take<C: PlayoutControl>(
    State(st): St<C>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let ctl = control(&st)?;
    let b: TakeBody = serde_json::from_slice(&body).map_err(json_error)?;
    let if_match = parse_if_match(&headers)?
        .or(b.if_match)
        .ok_or_else(ApiError::precondition_required)?;
    let a = ctl.take(&b.item_id, Some(if_match)).await?;
    Ok(applied(StatusCode::ACCEPTED, &a))
}

pub async fn post_cut<C: PlayoutControl>(
    State(st): St<C>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let ctl = control(&st)?;
    let if_match = require_if_match(&headers)?;
    let a = ctl.cut(Some(if_match)).await?;
    Ok(applied(StatusCode::ACCEPTED, &a))
}

pub async fn get_status<C: PlayoutControl>(State(st): St<C>) -> Result<Response, ApiError> {
    let v = control(&st)?.view();
    let body = StatusBody {
        view: &v,
        playlist_source: st.playlist_source.as_str(),
    };
    Ok(with_etag(StatusCode::OK, v.revision, &body))
}

/// `GET /status` body: the core `ControlView` plus server-side fields, so `playout-core`
/// stays untouched.
#[derive(Serialize)]
struct StatusBody<'a> {
    #[serde(flatten)]
    view: &'a playout_core::control::ControlView,
    playlist_source: &'static str,
}

pub async fn get_events<C: PlayoutControl>(
    State(st): St<C>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let since = match q.get("since") {
        None => 0,
        Some(s) => s
            .parse::<u64>()
            .map_err(|_| ApiError::invalid_json("since must be a non-negative integer"))?,
    };
    Ok(axum::Json(control(&st)?.events_since(since)).into_response())
}

/// `GET /api/loudness` (ADR 0002 §9): effective settings plus the latest measurement.
pub async fn get_loudness<C: PlayoutControl>(State(st): St<C>) -> Result<Response, ApiError> {
    let state = control(&st)?.loudness()?;
    Ok(axum::Json(state).into_response())
}

/// `PUT /api/loudness` (ADR 0002 §9): parse and validate in `playout-core` (unknown fields and
/// bad JSON are 400 `invalid_json`, rule or range violations 422 `invalid_loudness`), then apply.
pub async fn put_loudness<C: PlayoutControl>(
    State(st): St<C>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let ctl = control(&st)?;
    let settings: LoudnessSettings = serde_json::from_slice(&body).map_err(json_error)?;
    settings.validate()?;
    let state = ctl.set_loudness(settings).await?;
    Ok(axum::Json(state).into_response())
}
