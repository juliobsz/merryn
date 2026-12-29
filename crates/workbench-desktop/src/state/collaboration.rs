//! Collaboration state. Filled in by its workstream (`docs/roadmap.md`).

use gpui_kit::Context;

use super::AppState;

/// Per-project state, replaced by the default when the project changes.
#[derive(Default)]
pub(crate) struct CollaborationState {}

impl AppState {
    /// Loads stored state after a project opens.
    pub(crate) fn load_collaboration(&mut self, _cx: &mut Context<Self>) {}
}
