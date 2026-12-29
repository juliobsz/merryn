//! Request Minimizer dialog, opened from Replay via a single button.
//!
//! Runs `workbench_core::tools::minimizer` against the active Replay session,
//! shows progress, removed fields and the reduced request, and applies the
//! minimized request back to Replay on confirmation.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState, Input, InputState};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme, ColorName, Disableable, Sizable, StyledExt, WindowExt, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::tasks::TaskState;
use workbench_core::tools::inspector::FieldKind;
use workbench_core::tools::minimizer::{Attempt, Config, Outcome, SameResponse, Stop};

use crate::state::AppState;
use crate::state::minimizer::MAX_BUDGET;
use crate::state::replay::editor_text;
use crate::widgets::utility::{caption, editor, set_text};
use crate::widgets::{MessageKind, field_label, format_bytes, inline_message};

const REPEAT_WARNING: &str = "Warning: Request minimization sends this request many times (up to the configured budget) with different headers, cookies, query, and body fields removed. Only use on safe, idempotent requests or authorized test targets.";

/// Opens the Request Minimizer dialog for the active Replay session.
pub fn open(window: &mut Window, cx: &mut App) {
    let _ = open_dialog_entity(window, cx);
}

/// Opens the dialog and returns its view entity (used by tests and screenshots).
pub(crate) fn open_dialog_entity(window: &mut Window, cx: &mut App) -> Entity<MinimizerDialog> {
    let state = AppState::global(cx);
    let view = cx.new(|cx| MinimizerDialog::new(window, cx));
    let view_for_dialog = view.clone();
    window.open_dialog(cx, move |dialog, _, cx| {
        let view = view_for_dialog.clone();
        let (running, paused, can_apply, has_session) = {
            let s = state.read(cx);
            let task_state = s.minimizer_task_state();
            let running = matches!(task_state, Some(TaskState::Running | TaskState::Paused));
            let paused = task_state == Some(TaskState::Paused);
            let run = s.tools.minimizer.snapshot();
            let can_apply = !running
                && run
                    .as_ref()
                    .is_some_and(|r| r.finished && !r.reduced_raw.is_empty() && r.error.is_none());
            let has_session = s.replay.active().is_some();
            (running, paused, can_apply, has_session)
        };
        let state_start = state.clone();
        let state_pause = state.clone();
        let state_cancel = state.clone();
        let state_apply = state.clone();
        let view_start = view.clone();
        dialog
            .title("Request Minimizer")
            .w(px(900.))
            .child(view)
            .footer(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(if running {
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("minimizer-pause")
                                    .outline()
                                    .small()
                                    .icon(if paused {
                                        IconName::Play
                                    } else {
                                        IconName::Pause
                                    })
                                    .label(if paused { "Resume" } else { "Pause" })
                                    .on_click(move |_, _, cx| {
                                        state_pause.update(cx, |s, cx| {
                                            if paused {
                                                s.minimizer_resume(cx);
                                            } else {
                                                s.minimizer_pause(cx);
                                            }
                                        });
                                    }),
                            )
                            .child(
                                Button::new("minimizer-cancel")
                                    .danger()
                                    .small()
                                    .icon(IconName::CircleStop)
                                    .label("Cancel")
                                    .on_click(move |_, _, cx| {
                                        state_cancel.update(cx, |s, cx| s.minimizer_cancel(cx));
                                    }),
                            )
                            .into_any_element()
                    } else {
                        let btn = Button::new("minimizer-start")
                            .small()
                            .icon(IconName::Play)
                            .label(if can_apply {
                                "Run again"
                            } else {
                                "Start minimizing"
                            })
                            .disabled(!has_session)
                            .on_click(move |_, _, cx| {
                                let _ = &state_start;
                                view_start.update(cx, |v, cx| v.start(cx));
                            });
                        if can_apply {
                            btn.outline().into_any_element()
                        } else {
                            btn.primary().into_any_element()
                        }
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("minimizer-close")
                            .ghost()
                            .small()
                            .label("Close")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("minimizer-apply")
                            .primary()
                            .small()
                            .icon(IconName::CircleCheck)
                            .label("Apply to Replay")
                            .disabled(!can_apply)
                            .on_click(move |_, window, cx| {
                                let ok = state_apply
                                    .update(cx, |s, cx| s.minimizer_apply(cx))
                                    .is_ok();
                                if ok {
                                    window.close_dialog(cx);
                                }
                            }),
                    ),
            )
    });
    view
}

fn kind_label(kind: FieldKind) -> &'static str {
    match kind {
        FieldKind::Path => "Path",
        FieldKind::Query => "Query",
        FieldKind::Header => "Header",
        FieldKind::Cookie => "Cookie",
        FieldKind::Form => "Form",
        FieldKind::Json => "JSON",
        FieldKind::Multipart => "Multipart",
        FieldKind::SetCookie => "Set-Cookie",
    }
}

fn outcome_badge(outcome: &Outcome) -> (String, ColorName) {
    match outcome {
        Outcome::Removed => ("Removed".into(), ColorName::Emerald),
        Outcome::Different => ("Required".into(), ColorName::Gray),
        Outcome::InvalidResponse => ("Bad response".into(), ColorName::Amber),
        Outcome::SendFailed(_) => ("Send failed".into(), ColorName::Rose),
        Outcome::Cancelled => ("Cancelled".into(), ColorName::Gray),
    }
}

fn stop_badge(stop: Stop) -> (&'static str, ColorName) {
    match stop {
        Stop::Complete => ("Complete", ColorName::Emerald),
        Stop::Budget => ("Budget reached", ColorName::Amber),
        Stop::Cancelled => ("Cancelled", ColorName::Gray),
        Stop::InvalidRequest => ("Invalid request", ColorName::Rose),
    }
}

#[derive(Clone, PartialEq)]
struct AttemptRow {
    kind: &'static str,
    name: String,
    outcome_label: String,
    outcome_color: ColorName,
}

struct AttemptTableDelegate {
    rows: Vec<AttemptRow>,
}

impl TableDelegate for AttemptTableDelegate {
    fn columns_count(&self, _: &App) -> usize {
        3
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix {
            0 => Column::new("kind", "Kind").width(px(86.)),
            1 => Column::new("field", "Field").width(px(210.)),
            _ => Column::new("outcome", "Outcome").width(px(108.)),
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let row = &self.rows[row_ix];
        if col_ix == 2 {
            return h_flex()
                .child(
                    Tag::color(row.outcome_color)
                        .xsmall()
                        .child(row.outcome_label.clone()),
                )
                .into_any_element();
        }
        let text = if col_ix == 0 {
            row.kind.to_string()
        } else {
            row.name.clone()
        };
        div()
            .w_full()
            .min_w_0()
            .truncate()
            .text_xs()
            .font_family(if col_ix == 1 {
                cx.theme().mono_font_family.clone()
            } else {
                cx.theme().font_family.clone()
            })
            .text_color(if col_ix == 0 {
                cx.theme().muted_foreground
            } else {
                cx.theme().foreground
            })
            .child(text)
            .into_any_element()
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        let Some(row) = self.rows.get(row_ix) else {
            return String::new();
        };
        match col_ix {
            0 => row.kind.to_string(),
            1 => row.name.clone(),
            _ => row.outcome_label.clone(),
        }
    }
}

pub(crate) struct MinimizerDialog {
    state: Entity<AppState>,
    pub(crate) status_equal: bool,
    pub(crate) length_tolerance: Entity<InputState>,
    pub(crate) must_contain: Entity<InputState>,
    pub(crate) budget: Entity<InputState>,
    pub(crate) removed_only: bool,
    pub(crate) preview: Entity<EditorState>,
    attempts_table: Entity<TableState<AttemptTableDelegate>>,
    pub(crate) local_error: Option<String>,
    seen_log_key: Option<(usize, bool, usize)>,
    seen_preview_len: Option<(usize, usize)>,
    _observe: Subscription,
}

impl MinimizerDialog {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let length_tolerance = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value("0")
                .placeholder("Blank = ignore")
        });
        let must_contain =
            cx.new(|cx| InputState::new(window, cx).placeholder("Optional body substring"));
        let budget = cx.new(|cx| InputState::new(window, cx).default_value("100"));
        let preview = editor(
            "text",
            "Start minimizing to see the reduced request",
            window,
            cx,
        );
        let attempts_table = cx.new(|cx| {
            TableState::new(AttemptTableDelegate { rows: Vec::new() }, window, cx)
                .sortable(false)
                .col_movable(false)
                .row_selectable(true)
        });
        let observe = cx.observe(&state, |_, _, cx| cx.notify());

        // Pre-populate preview with the active session's current request if idle.
        let initial_req = state
            .read(cx)
            .replay
            .active()
            .map(|s| s.request.clone())
            .unwrap_or_default();
        if !initial_req.is_empty() {
            set_text(&preview, initial_req, window, cx);
        }

        Self {
            state,
            status_equal: true,
            length_tolerance,
            must_contain,
            budget,
            removed_only: true,
            preview,
            attempts_table,
            local_error: None,
            seen_log_key: None,
            seen_preview_len: None,
            _observe: observe,
        }
    }

    pub(crate) fn start(&mut self, cx: &mut Context<Self>) {
        self.local_error = None;
        let Some(session_id) = self.state.read(cx).replay.active().map(|s| s.id.clone()) else {
            self.local_error = Some("No active Replay session.".into());
            cx.notify();
            return;
        };
        let tol_text = self.length_tolerance.read(cx).value().trim().to_string();
        let length_tolerance = if tol_text.is_empty() {
            None
        } else {
            match tol_text.parse::<usize>() {
                Ok(n) => Some(n),
                Err(_) => {
                    self.local_error =
                        Some("Length tolerance must be a non-negative integer or blank.".into());
                    cx.notify();
                    return;
                }
            }
        };
        let budget = match self.budget.read(cx).value().trim().parse::<usize>() {
            Ok(n) if (1..=MAX_BUDGET).contains(&n) => n,
            _ => {
                self.local_error = Some(format!(
                    "Request budget must be between 1 and {MAX_BUDGET}."
                ));
                cx.notify();
                return;
            }
        };
        let must = self.must_contain.read(cx).value().to_string();
        let config = Config {
            predicate: SameResponse {
                status_equal: self.status_equal,
                length_tolerance,
                must_contain: (!must.is_empty()).then_some(must),
            },
            budget,
        };
        let res = self
            .state
            .update(cx, |s, cx| s.minimizer_start(&session_id, config, cx));
        if let Err(err) = res {
            self.local_error = Some(err);
        }
        cx.notify();
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let run = self.state.read(cx).tools.minimizer.snapshot();
        let Some(run) = run else {
            return;
        };
        let log_key = (run.log.len(), self.removed_only, run.removed);
        if self.seen_log_key != Some(log_key) {
            self.seen_log_key = Some(log_key);
            let rows: Vec<AttemptRow> = run
                .log
                .iter()
                .filter(|a| !self.removed_only || a.outcome == Outcome::Removed)
                .map(|a: &Attempt| {
                    let (outcome_label, outcome_color) = outcome_badge(&a.outcome);
                    AttemptRow {
                        kind: kind_label(a.kind),
                        name: a.name.clone(),
                        outcome_label,
                        outcome_color,
                    }
                })
                .collect();
            self.attempts_table.update(cx, |t, cx| {
                t.delegate_mut().rows = rows;
                t.refresh(cx);
            });
        }
        let preview_key = (run.reduced_raw.len(), run.removed);
        if self.seen_preview_len != Some(preview_key) {
            self.seen_preview_len = Some(preview_key);
            let text = editor_text(&String::from_utf8_lossy(&run.reduced_raw));
            set_text(&self.preview, text, window, cx);
        }
    }
}

impl Render for MinimizerDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        let (session_name, baseline_info, task_state, run) = {
            let s = self.state.read(cx);
            let active = s.replay.active();
            let session_name = active
                .map(|a| a.name.clone())
                .unwrap_or_else(|| "No active session".into());
            let baseline_info = active.and_then(|a| s.minimizer_baseline_info(&a.id));
            (
                session_name,
                baseline_info,
                s.minimizer_task_state(),
                s.tools.minimizer.snapshot(),
            )
        };
        let running = matches!(task_state, Some(TaskState::Running | TaskState::Paused));
        let error = self
            .local_error
            .clone()
            .or_else(|| run.as_ref().and_then(|r| r.error.clone()));
        let baseline_text = match (
            run.as_ref()
                .and_then(|r| Some((r.baseline_status?, r.baseline_body_len?))),
            baseline_info,
        ) {
            (Some((status, len)), _) => {
                format!(
                    "Baseline: HTTP {status} · {} body",
                    format_bytes(len as u64)
                )
            }
            (None, Some((status, len))) => {
                format!(
                    "Baseline: HTTP {status} · {} body (from last send)",
                    format_bytes(len as u64)
                )
            }
            (None, None) => {
                "Baseline: will send 1 request first to capture the baseline response".into()
            }
        };

        let removed_count = run.as_ref().map_or(0, |r| r.removed);
        let total_attempts = run.as_ref().map_or(0, |r| r.log.len());

        v_flex()
            .w_full()
            .gap_3()
            .child(inline_message(MessageKind::Warning, REPEAT_WARNING, cx))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(div().text_sm().font_semibold().child(session_name))
                    .child(Tag::secondary().xsmall().child(baseline_text)),
            )
            .child(
                h_flex()
                    .gap_3()
                    .flex_wrap()
                    .items_end()
                    .child(
                        v_flex().gap_1().child(field_label("Status", cx)).child(
                            h_flex().h(px(28.)).items_center().child(
                                Checkbox::new("minimizer-status-equal")
                                    .small()
                                    .checked(self.status_equal)
                                    .disabled(running)
                                    .label("Same status code")
                                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                        this.status_equal = *checked;
                                        cx.notify();
                                    })),
                            ),
                        ),
                    )
                    .child(
                        v_flex()
                            .w(px(140.))
                            .gap_1()
                            .child(field_label("Length tolerance (B)", cx))
                            .child(Input::new(&self.length_tolerance).small().disabled(running)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(180.))
                            .gap_1()
                            .child(field_label("Body must contain", cx))
                            .child(Input::new(&self.must_contain).small().disabled(running)),
                    )
                    .child(
                        v_flex()
                            .w(px(110.))
                            .gap_1()
                            .child(field_label("Request budget", cx))
                            .child(Input::new(&self.budget).small().disabled(running)),
                    ),
            )
            .when_some(run.as_ref(), |this, run| {
                let pct = if run.stopped == Some(Stop::Complete) {
                    100.0
                } else if run.budget > 0 {
                    (run.sent as f32 / run.budget as f32 * 100.0).min(100.0)
                } else {
                    0.0
                };
                let (badge_label, badge_color) = if run.capturing_baseline {
                    ("Capturing baseline", ColorName::Sky)
                } else if running {
                    if task_state == Some(TaskState::Paused) {
                        ("Paused", ColorName::Amber)
                    } else {
                        ("Minimizing", ColorName::Sky)
                    }
                } else if let Some(stop) = run.stopped {
                    stop_badge(stop)
                } else {
                    ("Idle", ColorName::Gray)
                };
                let saved = run.original_len.saturating_sub(run.reduced_raw.len());
                let saved_pct = if run.original_len > 0 {
                    saved as f64 / run.original_len as f64 * 100.0
                } else {
                    0.0
                };
                this.child(
                    v_flex()
                        .gap_1p5()
                        .p_3()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(
                            h_flex()
                                .gap_2()
                                .flex_wrap()
                                .child(Tag::color(badge_color).xsmall().child(badge_label))
                                .child(div().text_xs().font_medium().child(format!(
                                    "{} / {} requests · {} fields removed",
                                    run.sent, run.budget, run.removed
                                )))
                                .child(div().flex_1())
                                .child(caption(
                                    format!(
                                        "{} → {} (−{saved_pct:.0}%)",
                                        format_bytes(run.original_len as u64),
                                        format_bytes(run.reduced_raw.len() as u64),
                                    ),
                                    cx,
                                )),
                        )
                        .child(Progress::new("minimizer-progress").small().value(pct)),
                )
            })
            .when_some(error, |this, err| {
                this.child(inline_message(MessageKind::Error, err, cx))
            })
            .child(
                h_flex()
                    .gap_3()
                    .h(px(270.))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(div().text_xs().font_semibold().child("Fields tested"))
                                    .child(div().flex_1())
                                    .child(
                                        TabBar::new("minimizer-log-filter")
                                            .segmented()
                                            .xsmall()
                                            .selected_index(usize::from(!self.removed_only))
                                            .child(
                                                Tab::new()
                                                    .label(format!("Removed ({removed_count})")),
                                            )
                                            .child(
                                                Tab::new().label(format!("All ({total_attempts})")),
                                            )
                                            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                                                this.removed_only = *ix == 0;
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(cx.theme().border)
                                    .overflow_hidden()
                                    .child(
                                        DataTable::new(&self.attempts_table)
                                            .small()
                                            .stripe(true)
                                            .bordered(false),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(div().text_xs().font_semibold().child("Reduced request"))
                                    .child(caption("Read-only preview", cx)),
                            )
                            .child(
                                div().flex_1().min_h_0().child(
                                    Editor::new(&self.preview)
                                        .readonly(true)
                                        .h_full()
                                        .aria_label("Reduced request"),
                                ),
                            ),
                    ),
            )
    }
}
