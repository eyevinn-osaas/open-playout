//! Binds the HTTP control surface to the pipeline's `PlayoutController` (contract C3).

use super::{LoudnessControl, PlayoutControl};
use playout_core::control::{ControlError, ControlView, EditApplied, StatusEvent};
use playout_core::edit::EditRequest;
use playout_core::Playlist;
use playout_pipeline::PlayoutController;
use std::sync::Arc;

/// Not wired yet: the defaults answer 501 `not_implemented` until the pipeline step (ADR 0002 §10).
impl LoudnessControl for PlayoutController {}

impl PlayoutControl for PlayoutController {
    async fn edit(&self, req: EditRequest) -> Result<EditApplied, ControlError> {
        PlayoutController::edit(self, req).await
    }
    async fn take(
        &self,
        item_id: &str,
        if_match: Option<u64>,
    ) -> Result<EditApplied, ControlError> {
        PlayoutController::take(self, item_id, if_match).await
    }
    async fn cut(&self, if_match: Option<u64>) -> Result<EditApplied, ControlError> {
        PlayoutController::cut(self, if_match).await
    }
    fn playlist(&self) -> Arc<Playlist> {
        PlayoutController::playlist(self)
    }
    fn view(&self) -> ControlView {
        PlayoutController::view(self)
    }
    fn events_since(&self, id: u64) -> Vec<StatusEvent> {
        PlayoutController::events_since(self, id)
    }
}
