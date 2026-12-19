//! Saved history filters of the open project.

use gpui_kit::*;
use workbench_core::browse::HISTORY_FILTER_GRAMMAR_VERSION;
use workbench_core::project::{SavedFilterError, SavedHistoryFilter};

use super::{AppState, ToastLevel};

#[derive(Default)]
pub(crate) struct SavedFilters {
    pub(crate) entries: Vec<SavedHistoryFilter>,
    pub(crate) error: Option<String>,
}

impl SavedFilters {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

impl AppState {
    pub(crate) fn load_saved_filters(&mut self) {
        match self.core.saved_history_filters() {
            Ok(entries) => {
                self.saved_filters.entries = entries;
                self.saved_filters.error = None;
            }
            Err(err) => {
                self.saved_filters.error = Some(format!("Could not load saved filters. {err}"))
            }
        }
    }

    /// Saves the current filter text under `name`.
    pub fn save_named_filter(&mut self, name: &str, cx: &mut Context<Self>) -> bool {
        self.saved_filters.error = None;
        let saved = match self.core.save_history_filter(name, &self.filter_query) {
            Ok(entry) => {
                self.saved_filters.entries.retain(|e| e.name != entry.name);
                self.saved_filters.entries.push(entry);
                self.saved_filters
                    .entries
                    .sort_by(|a, b| a.name.cmp(&b.name));
                true
            }
            Err(SavedFilterError::InvalidQuery(error)) => {
                self.show_filter_error(&error);
                false
            }
            Err(error) => {
                self.saved_filters.error = Some(error.to_string());
                false
            }
        };
        if saved {
            self.toast(ToastLevel::Success, format!("Saved filter “{name}”."), cx);
        }
        cx.notify();
        saved
    }

    /// Applies a saved filter's text. Returns the text applied.
    pub fn apply_saved_filter(&mut self, index: usize, cx: &mut Context<Self>) -> Option<String> {
        let entry = self.saved_filters.entries.get(index)?.clone();
        if entry.grammar_version != HISTORY_FILTER_GRAMMAR_VERSION {
            self.saved_filters.error = Some(format!(
                "This saved filter uses grammar version {}. Open it with a compatible version of the workbench.",
                entry.grammar_version,
            ));
            cx.notify();
            return None;
        }
        self.saved_filters.error = None;
        self.filter_query = entry.query.clone();
        self.apply_filter_text(cx);
        Some(entry.query)
    }

    pub fn remove_saved_filter(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(entry) = self.saved_filters.entries.get(index) else {
            return;
        };
        self.saved_filters.error = None;
        match self.core.remove_history_filter(&entry.name) {
            Ok(()) => {
                self.saved_filters.entries.remove(index);
            }
            Err(error) => self.saved_filters.error = Some(error.to_string()),
        }
        cx.notify();
    }
}
