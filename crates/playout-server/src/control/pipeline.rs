//! Binds the HTTP control surface to the pipeline's `PlayoutController` (contract C3).

use super::{LoudnessControl, LoudnessControlError, PlayoutControl};
use playout_core::control::{ControlError, ControlView, EditApplied, StatusEvent};
use playout_core::edit::EditRequest;
use playout_core::loudness::{LoudnessSettings, LoudnessState};
use playout_core::Playlist;
use playout_pipeline::PlayoutController;
use std::sync::Arc;

/// Loudness normalization in the program pipeline (ADR 0002 §8-§10). Settings are applied live;
/// a rejection by the pipeline maps to 400/422 via [`LoudnessControlError::Invalid`].
impl LoudnessControl for PlayoutController {
    fn loudness(&self) -> Result<LoudnessState, LoudnessControlError> {
        Ok(PlayoutController::loudness(self))
    }

    async fn set_loudness(
        &self,
        settings: LoudnessSettings,
    ) -> Result<LoudnessState, LoudnessControlError> {
        PlayoutController::set_loudness(self, settings).map_err(LoudnessControlError::Invalid)
    }
}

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
