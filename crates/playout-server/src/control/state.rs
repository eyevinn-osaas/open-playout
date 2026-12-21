//! Shared handler state.

use super::{PlaylistSource, PlayoutControl};
use std::sync::Arc;

/// State shared by all control handlers.
pub struct AppState<C: PlayoutControl> {
    /// The control surface. `None` until the pipeline is up (routes then answer 503 `not_ready`).
    pub control: Option<Arc<C>>,
    /// Initial playlist source, added to `GET /status` as `playlist_source`.
    pub playlist_source: PlaylistSource,
}
