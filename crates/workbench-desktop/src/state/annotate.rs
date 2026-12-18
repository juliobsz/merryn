//! Notes and colors of exchanges: stored values, drafts and saves.

use std::collections::HashMap;

use gpui_kit::*;
use workbench_core::browse::DetailPane;
use workbench_core::{Annotation, AnnotationColor, ExchangeId, ProjectError, ProjectId};

use super::history::run_read;
use super::{AppState, ToastLevel};

/// Annotation key: the project and the exchange in it.
pub(crate) type AnnotationKey = (ProjectId, ExchangeId);

/// Color choices in display order: no color, then every color.
pub(crate) const COLOR_CHOICES: [Option<AnnotationColor>; 7] = [
    None,
    Some(AnnotationColor::Red),
    Some(AnnotationColor::Orange),
    Some(AnnotationColor::Yellow),
    Some(AnnotationColor::Green),
    Some(AnnotationColor::Blue),
    Some(AnnotationColor::Purple),
];

struct Saving {
    key: AnnotationKey,
    removing: bool,
}

/// Annotation state: drafts, stored values, reads and saves.
#[derive(Default)]
pub(crate) struct Annotate {
    /// Unsaved edits. A draft equal to the stored annotation is dropped.
    drafts: HashMap<AnnotationKey, Annotation>,
    /// Committed annotations read or saved since the project opened; an
    /// empty annotation means none is stored.
    stored: HashMap<AnnotationKey, Annotation>,
    load_errors: HashMap<AnnotationKey, String>,
    save_errors: HashMap<AnnotationKey, String>,
    loading: Option<AnnotationKey>,
    load_task: Option<Task<()>>,
    /// Counts finished saves; a read that started before a save finished
    /// does not replace what that save stored.
    save_epoch: u64,
    saving: Option<Saving>,
}

impl Annotate {
    pub(crate) fn forget_stored(&mut self) {
        self.stored.clear();
        self.load_errors.clear();
        self.loading = None;
        self.load_task = None;
    }

    /// The draft if there is one, else the stored annotation, if known.
    pub(crate) fn shown(&self, key: &AnnotationKey) -> Option<&Annotation> {
        self.drafts.get(key).or_else(|| self.stored.get(key))
    }

    pub(crate) fn stored(&self, key: &AnnotationKey) -> Option<&Annotation> {
        self.stored.get(key)
    }

    /// Whether the draft of `key` differs from its stored annotation.
    pub(crate) fn unsaved(&self, key: &AnnotationKey) -> bool {
        self.drafts
            .get(key)
            .is_some_and(|draft| self.stored.get(key) != Some(draft))
    }

    pub(crate) fn is_loading(&self, key: &AnnotationKey) -> bool {
        self.loading.as_ref() == Some(key)
    }

    pub(crate) fn is_saving(&self) -> bool {
        self.saving.is_some()
    }

    pub(crate) fn error(&self, key: &AnnotationKey) -> Option<&str> {
        self.save_errors
            .get(key)
            .or_else(|| self.load_errors.get(key))
            .map(String::as_str)
    }
}

impl AppState {
    /// The exchange the detail pane shows, in the open browse session.
    pub(crate) fn annotation_key(&self) -> Option<AnnotationKey> {
        let session = &self.browse.as_ref()?.session;
        let DetailPane::Loaded(loaded) = session.detail() else {
            return None;
        };
        Some((session.project_id().clone(), loaded.detail.summary.id))
    }

    /// Reads the stored annotation of the selected exchange.
    pub(crate) fn load_annotation(&mut self, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_ref() else {
            return;
        };
        let Some(exchange_id) = browse.session.selected() else {
            return;
        };
        let key = (browse.session.project_id().clone(), exchange_id);
        let reader = browse.detail_reader.clone();
        let executor = cx.background_executor().clone();
        let epoch = self.annotate.save_epoch;
        self.annotate.loading = Some(key.clone());
        self.annotate.load_task = Some(cx.spawn(async move |this, cx| {
            let read = run_read(executor, reader, move |r| r.read_annotation(exchange_id));
            let Some((result, _stats)) = read.await else {
                return;
            };
            this.update(cx, |this, cx| {
                let state = &mut this.annotate;
                if state.loading.as_ref() != Some(&key) {
                    return;
                }
                state.loading = None;
                match result {
                    Ok(_) if state.save_epoch != epoch && state.stored.contains_key(&key) => {}
                    Ok(stored) => {
                        state.load_errors.remove(&key);
                        let stored = stored.map(|s| s.annotation).unwrap_or_default();
                        if state.drafts.get(&key) == Some(&stored) {
                            state.drafts.remove(&key);
                        }
                        state.stored.insert(key, stored);
                    }
                    Err(err) => {
                        state.load_errors.insert(key, err.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Replaces the draft of the shown exchange's note.
    pub fn set_annotation_note(&mut self, note: String, cx: &mut Context<Self>) {
        self.edit_annotation(cx, |annotation| annotation.note = note);
    }

    /// Replaces the draft of the shown exchange's color.
    pub fn set_annotation_color(&mut self, color: Option<AnnotationColor>, cx: &mut Context<Self>) {
        self.edit_annotation(cx, |annotation| annotation.color = color);
    }

    fn edit_annotation(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut Annotation)) {
        let Some(key) = self.annotation_key() else {
            return;
        };
        let mut draft = self.annotate.shown(&key).cloned().unwrap_or_default();
        edit(&mut draft);
        if self.annotate.stored.get(&key) == Some(&draft) {
            self.annotate.drafts.remove(&key);
        } else {
            self.annotate.drafts.insert(key, draft);
        }
        cx.notify();
    }

    /// Saves the draft of the shown exchange.
    pub fn save_annotation(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.annotation_key() else {
            return;
        };
        if !self.annotate.unsaved(&key) {
            self.report("The annotation has no unsaved changes.", cx);
            return;
        }
        let requested = self.annotate.drafts[&key].clone();
        self.start_annotation_save(key, requested, false, cx);
    }

    /// Discards the draft of the shown exchange.
    pub fn revert_annotation(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.annotation_key() else {
            return;
        };
        self.annotate.drafts.remove(&key);
        self.annotate.save_errors.remove(&key);
        cx.notify();
    }

    /// Saves `annotation` for `exchange_id` directly, e.g. from a context
    /// menu color choice.
    pub fn annotate_exchange(
        &mut self,
        exchange_id: ExchangeId,
        annotation: Annotation,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.core.project_info().map(|i| i.id.clone()) else {
            return;
        };
        let key = (project, exchange_id);
        self.annotate.drafts.insert(key.clone(), annotation.clone());
        self.start_annotation_save(key, annotation, false, cx);
    }

    fn start_annotation_save(
        &mut self,
        key: AnnotationKey,
        requested: Annotation,
        removing: bool,
        cx: &mut Context<Self>,
    ) {
        let job = match self.core.begin_save_annotation(&key.0, key.1, requested) {
            Ok(job) => job,
            Err(err) => {
                self.annotate
                    .save_errors
                    .insert(key, save_error_text(&err, removing));
                self.refresh(cx);
                return;
            }
        };
        self.annotate.save_errors.remove(&key);
        self.annotate.saving = Some(Saving { key, removing });
        let work = cx.background_executor().spawn(async move { job.run() });
        // Detached: the core must see every outcome, even after the
        // selection or the project changed.
        cx.spawn(async move |this, cx| {
            let outcome = work.await;
            this.update(cx, |this, cx| {
                let key = (outcome.project_id().clone(), outcome.exchange_id());
                let requested = outcome.requested().clone();
                let removing = this
                    .annotate
                    .saving
                    .take()
                    .is_some_and(|s| s.key == key && s.removing);
                let result = this.core.finish_save_annotation(outcome);
                let state = &mut this.annotate;
                state.save_epoch += 1;
                let mut failed = None;
                match result {
                    Ok(saved) => {
                        let key = (saved.project_id, saved.exchange_id);
                        let now = saved.stored.map(|s| s.annotation).unwrap_or_default();
                        if state
                            .drafts
                            .get(&key)
                            .is_some_and(|d| *d == requested || *d == now)
                        {
                            state.drafts.remove(&key);
                        }
                        state.save_errors.remove(&key);
                        state.load_errors.remove(&key);
                        this.extras.invalidate(key.1);
                        state.stored.insert(key, now);
                    }
                    Err(err) => {
                        let text = save_error_text(&err, removing);
                        failed = Some(text.clone());
                        state.save_errors.insert(key, text);
                    }
                }
                this.refresh(cx);
                if let Some(text) = failed {
                    this.toast(ToastLevel::Error, text, cx);
                }
            })
            .ok();
        })
        .detach();
        self.refresh(cx);
    }
}

fn save_error_text(err: &ProjectError, removing: bool) -> String {
    if removing {
        format!("Could not remove the annotation: {err}. The stored annotation is unchanged.")
    } else {
        format!("Could not save: {err}. Your note is kept; try Save again.")
    }
}
