//! Authorization state. Filled in by its workstream (`docs/roadmap.md`).

use gpui_kit::Context;

use super::AppState;

/// Per-project state, replaced by the default when the project changes.
#[derive(Default)]
pub(crate) struct AuthorizationState {}

impl AppState {
    /// Loads stored state after a project opens.
    pub(crate) fn load_authorization(&mut self, _cx: &mut Context<Self>) {}
}
