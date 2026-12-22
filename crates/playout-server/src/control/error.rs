//! `application/problem+json` errors with stable codes (contract C4, `docs/ARCHITECTURE.md`).

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use playout_core::control::ControlError;
use playout_core::edit::EditRejection;
use playout_core::loudness::LoudnessError;
use serde_json::{json, Map, Value};

/// Every stable error `code` the control API can return. The OpenAPI document must list all of them
/// (checked by a test).
#[allow(dead_code)] // asserted against openapi.json in tests
pub const ERROR_CODES: &[&str] = &[
    "invalid_json",
    "unauthorized",
    "revision_conflict",
    "item_gone",
    "payload_too_large",
    "precondition_required",
    "frozen_horizon",
    "invalid_playlist",
    "format_mismatch",
    "unsupported",
    "unknown_item",
    "not_implemented",
    "not_ready",
    "invalid_offer",
    "no_common_codec",
    "monitor_full",
    "monitor_disabled",
    "ice_gather_timeout",
    "unknown_session",
    "unsupported_media_type",
    "invalid_loudness",
];

/// An API error. Renders as problem+json:
/// `{"type":"https://open-playout/errors/<code>","title":..,"status":..,"code":..,"detail":..,<extras>}`.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    /// HTTP status.
    pub status: StatusCode,
    /// Stable machine-readable code (one of [`ERROR_CODES`]).
    pub code: &'static str,
    /// Human-readable explanation. Must never contain secrets, tokens or presigned URLs.
    pub detail: String,
    /// Code-specific extra members (`current_revision`, `item_ids`, ...).
    pub extra: Map<String, Value>,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            status,
            code,
            detail: detail.into(),
            extra: Map::new(),
        }
    }

    fn with(mut self, key: &str, v: Value) -> Self {
        self.extra.insert(key.to_string(), v);
        self
    }

    /// 400 `invalid_json`.
    pub fn invalid_json(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_json", detail)
    }
    /// 401 `unauthorized`.
    pub fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or invalid bearer token",
        )
    }
    /// 413 `payload_too_large`.
    pub fn payload_too_large() -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "request body exceeds 1 MiB",
        )
    }
    /// 428 `precondition_required` (missing `If-Match`).
    pub fn precondition_required() -> Self {
        Self::new(
            StatusCode::PRECONDITION_REQUIRED,
            "precondition_required",
            "If-Match header with the current playlist revision is required",
        )
    }
    /// 501 `not_implemented`.
    pub fn not_implemented() -> Self {
        Self::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "this endpoint is not implemented yet",
        )
    }
    /// 503 `not_ready`.
    pub fn not_ready(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "not_ready", detail)
    }

    fn title(&self) -> &'static str {
        match self.code {
            "invalid_json" => "Invalid JSON",
            "unauthorized" => "Unauthorized",
            "revision_conflict" => "Revision conflict",
            "item_gone" => "Item media is gone",
            "payload_too_large" => "Payload too large",
            "precondition_required" => "Precondition required",
            "frozen_horizon" => "Item is inside the frozen horizon",
            "invalid_playlist" => "Invalid playlist",
            "format_mismatch" => "Format mismatch",
            "unsupported" => "Unsupported feature",
            "unknown_item" => "Unknown item",
            "not_implemented" => "Not implemented",
            "not_ready" => "Not ready",
            "invalid_loudness" => "Invalid loudness settings",
            _ => "Error",
        }
    }

    /// The problem+json body.
    pub fn body(&self) -> Value {
        let mut m = Map::new();
        m.insert(
            "type".into(),
            json!(format!("https://open-playout/errors/{}", self.code)),
        );
        m.insert("title".into(), json!(self.title()));
        m.insert("status".into(), json!(self.status.as_u16()));
        m.insert("code".into(), json!(self.code));
        m.insert("detail".into(), json!(self.detail));
        for (k, v) in &self.extra {
            m.insert(k.clone(), v.clone());
        }
        Value::Object(m)
    }
}

impl From<EditRejection> for ApiError {
    fn from(r: EditRejection) -> Self {
        match r {
            EditRejection::RevisionMismatch { current } => ApiError::new(
                StatusCode::CONFLICT,
                "revision_conflict",
                format!("playlist is at revision {current}"),
            )
            .with("current_revision", json!(current)),
            EditRejection::TouchesFrozenItems {
                item_ids,
                frozen_until_ns,
            } => ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "frozen_horizon",
                "edit touches items inside the frozen horizon; use take to cut to them",
            )
            .with("item_ids", json!(item_ids))
            .with("frozen_until_ns", json!(frozen_until_ns)),
            EditRejection::UnknownItem { item_id } => ApiError::new(
                StatusCode::NOT_FOUND,
                "unknown_item",
                format!("no item with id {item_id:?}"),
            )
            .with("item_id", json!(item_id)),
            EditRejection::Invalid { message } => ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_playlist",
                message.clone(),
            )
            .with("message", json!(message)),
            EditRejection::NotImplemented => ApiError::not_implemented(),
        }
    }
}

impl From<ControlError> for ApiError {
    fn from(e: ControlError) -> Self {
        match e {
            ControlError::Rejected(r) => r.into(),
            ControlError::ItemGone { item_id } => ApiError::new(
                StatusCode::CONFLICT,
                "item_gone",
                format!("media of item {item_id:?} no longer exists in the store"),
            )
            .with("item_id", json!(item_id)),
            ControlError::FormatMismatch { item_id, detail } => ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "format_mismatch",
                detail.clone(),
            )
            .with("item_id", json!(item_id))
            .with("detail", json!(detail)),
            ControlError::Unsupported { item_id, feature } => ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unsupported",
                format!("item {item_id:?} uses unsupported feature {feature}"),
            )
            .with("item_id", json!(item_id))
            .with("feature", json!(feature)),
            ControlError::Unavailable(msg) => ApiError::not_ready(msg),
        }
    }
}

impl From<LoudnessError> for ApiError {
    /// Bad JSON or unknown fields are 400 `invalid_json`; settings that parse but break the
    /// preset rules or ranges are 422 `invalid_loudness` with `reason` (the `playout-core` code)
    /// and `field`, plus `min`/`max` for `loudness_out_of_range`.
    fn from(e: LoudnessError) -> Self {
        let reason = e.code();
        let detail = e.to_string();
        match e {
            LoudnessError::Json(msg) => ApiError::invalid_json(msg),
            LoudnessError::FieldNotAllowed { field } | LoudnessError::FieldRequired { field } => {
                ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_loudness", detail)
                    .with("reason", json!(reason))
                    .with("field", json!(field))
            }
            LoudnessError::OutOfRange {
                field, min, max, ..
            } => ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_loudness", detail)
                .with("reason", json!(reason))
                .with("field", json!(field))
                .with("min", json!(min))
                .with("max", json!(max)),
        }
    }
}

impl From<crate::control::LoudnessControlError> for ApiError {
    fn from(e: crate::control::LoudnessControlError) -> Self {
        use crate::control::LoudnessControlError as E;
        match e {
            E::NotImplemented => ApiError::not_implemented(),
            E::Invalid(e) => e.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = serde_json::to_vec(&self.body()).unwrap_or_default();
        let mut resp = (self.status, body).into_response();
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        if self.status == StatusCode::UNAUTHORIZED {
            resp.headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        resp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejections_map_to_documented_status_and_fields() {
        let e: ApiError = EditRejection::RevisionMismatch { current: 7 }.into();
        assert_eq!(e.status, StatusCode::CONFLICT);
        assert_eq!(e.body()["code"], "revision_conflict");
        assert_eq!(e.body()["current_revision"], 7);
        assert_eq!(
            e.body()["type"],
            "https://open-playout/errors/revision_conflict"
        );

        let e: ApiError = EditRejection::TouchesFrozenItems {
            item_ids: vec!["B".into()],
            frozen_until_ns: 35_000_000_000,
        }
        .into();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(e.body()["item_ids"][0], "B");
        assert_eq!(e.body()["frozen_until_ns"], 35_000_000_000i64);

        let e: ApiError = EditRejection::UnknownItem {
            item_id: "x".into(),
        }
        .into();
        assert_eq!(e.status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn control_errors_map() {
        let e: ApiError = ControlError::ItemGone {
            item_id: "a".into(),
        }
        .into();
        assert_eq!((e.status, e.code), (StatusCode::CONFLICT, "item_gone"));
        let e: ApiError = ControlError::Unsupported {
            item_id: "a".into(),
            feature: "audio_flows".into(),
        }
        .into();
        assert_eq!(e.body()["feature"], "audio_flows");
        let e: ApiError = ControlError::Unavailable("stopping".into()).into();
        assert_eq!(e.status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn loudness_errors_map() {
        let e: ApiError = LoudnessError::Json("unknown field `gain`".into()).into();
        assert_eq!(
            (e.status, e.code),
            (StatusCode::BAD_REQUEST, "invalid_json")
        );
        let e: ApiError = LoudnessError::FieldNotAllowed {
            field: "targetLufs",
        }
        .into();
        assert_eq!(
            (e.status, e.code),
            (StatusCode::UNPROCESSABLE_ENTITY, "invalid_loudness")
        );
        assert_eq!(e.body()["reason"], "loudness_field_not_allowed");
        assert_eq!(e.body()["field"], "targetLufs");
        let e: ApiError = LoudnessError::OutOfRange {
            field: "truePeakDbtp",
            value: 1.0,
            min: -9.0,
            max: 0.0,
        }
        .into();
        assert_eq!(e.body()["reason"], "loudness_out_of_range");
        assert_eq!(
            (e.body()["min"].clone(), e.body()["max"].clone()),
            (json!(-9.0), json!(0.0))
        );
        assert!(ERROR_CODES.contains(&e.code));
    }

    #[test]
    fn all_codes_are_known() {
        for c in [
            ApiError::invalid_json("x"),
            ApiError::unauthorized(),
            ApiError::payload_too_large(),
            ApiError::precondition_required(),
            ApiError::not_implemented(),
            ApiError::not_ready("x"),
        ] {
            assert!(ERROR_CODES.contains(&c.code));
        }
    }
}
