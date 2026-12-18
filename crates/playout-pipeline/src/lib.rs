//! GStreamer pipelines: clip decode -> persistent program pipeline -> MPEG-TS over SRT.
//! See docs/ARCHITECTURE.md and ADR 0001 §2, §5, §11.
//!
//! * [`ProgramPipeline`]: appsrc -> x264 (CBR) + AAC -> mpegtsmux (CBR, PCR) -> srtsink.
//! * [`ClipDecoder`]: decodes one clip, validates it against the [`ProgramFormat`].
//! * [`Playout`]: the engine that re-stamps, fills and feeds the program; exposes status.
//! * [`SegmentClip`]: plays TAMS segments (HTTP, presigned URLs).
//! * [`SchedulerDriver`] / [`PlayoutController`]: run the `playout-core` scheduler against a
//!   commanded [`Playout`] and expose the control surface (M3).
// Newer clippy suggests `is_multiple_of` / `as_chunks`, which need a newer Rust than our MSRV (1.87).
#![allow(unknown_lints)]
#![allow(clippy::manual_is_multiple_of, clippy::chunks_exact_to_as_chunks)]

pub mod clip;
pub mod driver;
pub mod engine;
pub mod format;
pub mod http;
pub mod monitor;
pub mod playlist;
pub mod program;
mod queue;
pub mod segment;
pub mod srt;
pub mod status;

pub use clip::{
    probe, validate, validate_flow_format, ClipDecoder, ClipError, ClipSpec, MediaInfo, QueueSizes,
};
pub use driver::{DriverConfig, PlayoutController, SchedulerDriver};
pub use engine::{
    ClipOpen, ClipSource, EngineClock, EngineCmd, EngineEvent, EngineLink, NextClip, OpenCtx,
    OpenFn, Playout, PlayoutConfig, SingleFile,
};
pub use format::ProgramFormat;
pub use http::{redact_text, redact_url, HttpConfig, UrlRefresh};
pub use monitor::{MonitorConfig, MonitorHandle};
pub use playlist::{ClipResolver, ResolveError};
pub use program::{Output, ProgramConfig, ProgramPipeline, Scte35Out};
pub use segment::{
    open_clip, open_clip_with, open_live_clip, scan_ts_pts, LiveFeed, SegmentClip, SegmentConfig,
    TsPts,
};
pub use srt::{SrtConfig, SrtUriError};
pub use status::{
    CurrentItem, EventKind, OutputState, PlayState, PlayoutStatus, StatusEvent, StatusHandle,
};

pub fn init() -> anyhow::Result<()> {
    gstreamer::init()?;
    Ok(())
}
