//! Async client for TAMS (Time-addressable Media Store) gateways, built for Open Playout.
//!
//! Main entry points:
//! - [`TamsClient::builder`] -> [`TamsClientBuilder`] (auth modes `static` / `osc`).
//! - [`TamsClient::resolve`]: `PlaylistItem` -> [`playout_core::ResolvedClip`].
//! - [`TamsClient::get_flow`], [`TamsClient::list_segments`] (paging, `get_urls`,
//!   `ts_offset`, `object_timerange`, long-poll), [`TamsClient::refresh_segment`]
//!   (renew expired presigned URLs), [`TamsClient::fetch_object`].
//! - [`TamsClient::fetch_ttml_segments`]: TTML subtitle data flow check, listing and
//!   object fetch for one `subtitle_flows` entry; [`TamsClient::fetch_segment_object`]
//!   (presigned fetch with URL renewal on expiry).
//! - [`timerange`]: exact integer-nanosecond TAI timestamp/timerange parsing and arithmetic.
//!
//! Security properties (ADR 0001 §14): credentials go only to the gateway origin
//! (cross-origin `Link` and redirects are refused); presigned object URLs are fetched
//! with a separate client that has no credentials; tokens are redacted from `Debug`
//! and never logged; presigned URLs are logged without their query string.
//!
//! No GStreamer code lives here.
//!
//! Reference implementations this crate ports/adapts patterns from (Apache-2.0):
//! Eyevinn/strom (`backend/src/tams/{client,auth}.rs`, `backend/src/client_auth.rs`,
//! `backend/src/osc/mod.rs`, `.../mediaplayer/replay/source/tams.rs`) and
//! Eyevinn/open-replay (`src/lib/{tams,osc-token,streams}.ts`).

pub mod auth;
pub mod client;
pub mod error;
pub mod model;
mod resolve;
pub mod secret;
mod subtitles;
pub mod timerange;
mod window;

pub use auth::{
    derive_service_id, AuthHeader, AuthMode, NoAuth, OscTokenConfig, OscTokenProvider,
    OscTokenService, StaticToken, TokenProvider, DEFAULT_OSC_TOKEN_URL,
};
pub use client::{ClientOptions, TamsClient, TamsClientBuilder, MAX_OBJECT_BYTES};
pub use error::{TamsError, UnavailableKind};
pub use model::{
    presigned_expiry, EssenceParameters, Flow, FlowKind, PageToken, SegmentPage, SegmentQuery,
};
pub use secret::{redact_url, Secret};
pub use subtitles::{check_ttml_flow, TtmlSegment, MAX_TTML_BYTES, TTML_MIME};
pub use timerange::{format_timestamp, parse_timestamp, TimeRange, TimeRangeError, NS_PER_SEC};

// Re-export the shared contract types for convenience.
pub use playout_core::{
    FlowFormat, MediaSegment, Preflight, ResolvedClip, ResolvedWindow, SubtitleFlow, WindowRequest,
};
