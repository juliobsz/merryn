//! Export dialog: format and redaction options, a preview of the exact
//! output, and the write.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable, ActiveTheme, Sizable, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::TrafficExportFormat;

use crate::state::AppState;
use crate::state::export::receipt_text;
use crate::widgets::{MessageKind, format_bytes, inline_message};

/// Opens the export dialog over the current window.
pub fn open(window: &mut Window, cx: &mut App) {
    let panel = cx.new(|cx| ExportPanel::new(window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title("Export marked exchanges")
            .w(px(760.))
            .child(panel.clone())
    });
}

/// Live content of the export dialog.
pub struct ExportPanel {
    state: Entity<AppState>,
    output: Entity<EditorState>,
    /// Plan text the output editor shows.
    shown_plan: Option<usize>,
    _observe: Subscription,
}

impl ExportPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let output = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("json")
                .line_number(true)
                .soft_wrap(true)
        });
        Self {
            _observe: cx.observe(&state, |_, _, cx| cx.notify()),
            state,
            output,
            shown_plan: None,
        }
    }
}

impl Render for ExportPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Show the latest plan's output.
        let preview = self
            .state
            .read(cx)
            .export
            .preview_text()
            .map(|(text, more)| (text.to_string(), more));
        let plan_id = self
            .state
            .read(cx)
            .export
            .plan
            .as_ref()
            .map(|p| std::sync::Arc::as_ptr(p) as usize);
        if plan_id != self.shown_plan {
            self.shown_plan = plan_id;
            let language = match self.state.read(cx).export.options.format {
                TrafficExportFormat::Json => "json",
                _ => "text",
            };
            let text = preview.as_ref().map(|(t, _)| t.clone()).unwrap_or_default();
            self.output.update(cx, |editor, cx| {
                editor.set_highlighter(language, cx);
                editor.set_value(text, window, cx);
            });
        }

        let state = self.state.read(cx);
        let ui = &state.export;
        let marks = ui.marks.len();
        let options = ui.options;
        let carries = options.format.carries_messages();
        let blocked = state.export_blocked_reason();
        let plan = ui.plan.clone();
        let prepare_error = ui.prepare_error.clone();
        let write_error = ui.write_error.clone();
        let receipt = ui.receipt.as_ref().map(receipt_text);
        let preparing = ui.preparing;
        let writing = ui.writing;
        let current = state.export_plan_current();
        let theme = cx.theme();
        let muted_fg = theme.muted_foreground;
        let border = theme.border;

        let format_button = |id: &'static str, label: &'static str, format: TrafficExportFormat| {
            let selected = options.format == format;
            Button::new(id)
                .small()
                .label(label)
                .when(selected, |b| b.primary())
                .when(!selected, |b| b.outline())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.state.update(cx, |s, cx| s.set_export_format(format, cx));
                }))
        };

        let summary = plan.as_ref().map(|plan| {
            let preview = plan.preview();
            let count = preview.exchange_ids.len();
            let hidden = preview
                .headers
                .iter()
                .filter(|h| !h.value_emitted)
                .count();
            format!(
                "{count} exchange{} · {} · {} · {} field{} · {} sensitive header{} withheld",
                if count == 1 { "" } else { "s" },
                preview.effective.format.label(),
                format_bytes(plan.bytes().len() as u64),
                preview.fields.len(),
                if preview.fields.len() == 1 { "" } else { "s" },
                hidden,
                if hidden == 1 { "" } else { "s" },
            )
        });

        v_flex()
            .gap_4()
            .child(
                div().text_sm().text_color(muted_fg).child(if marks == 0 {
                    "No exchanges are marked. Right-click a history row and choose “Mark for export”, or select it and press Space.".to_string()
                } else {
                    format!(
                        "{marks} exchange{} marked. Bodies and sensitive headers are left out unless you include them.",
                        if marks == 1 { "" } else { "s" }
                    )
                }),
            )
            .child(
                h_flex()
                    .gap_4()
                    .child(
                        h_flex()
                            .gap_1()
                            .child(format_button("format-json", "JSON", TrafficExportFormat::Json))
                            .child(format_button(
                                "format-csv",
                                "CSV metadata",
                                TrafficExportFormat::MetadataCsv,
                            )),
                    )
                    .child(
                        Switch::new("include-bodies")
                            .checked(options.include_bodies)
                            .label("Include bodies")
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                let on = *on;
                                this.state.update(cx, |s, cx| s.set_export_bodies(on, cx));
                            }))
                            .when(!carries, |s| s.tooltip("CSV carries metadata only")),
                    )
                    .child(
                        Switch::new("include-sensitive")
                            .checked(options.include_sensitive_headers)
                            .label("Include sensitive headers")
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                let on = *on;
                                this.state.update(cx, |s, cx| s.set_export_sensitive(on, cx));
                            })),
                    ),
            )
            .when_some(prepare_error, |this, e| {
                this.child(inline_message(MessageKind::Error, e, cx))
            })
            .child(
                v_flex()
                    .h(px(320.))
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .overflow_hidden()
                    .child(if plan.is_some() {
                        Editor::new(&self.output)
                            .appearance(false)
                            .readonly(true)
                            .small()
                            .h_full()
                            .into_any_element()
                    } else {
                        crate::widgets::empty_state(
                            gpui_kit::assets::IconName::FileDown,
                            if preparing { "Preparing preview…" } else { "No preview yet" },
                            "Preview shows the exact bytes the export writes.",
                            cx,
                        )
                        .into_any_element()
                    }),
            )
            .when_some(summary, |this, s| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(muted_fg)
                        .child(s)
                        .when(preview.as_ref().is_some_and(|(_, more)| *more), |d| {
                            d.child(" · preview shows the first 64 KB")
                        }),
                )
            })
            .when(plan.is_some() && !current, |this| {
                this.child(inline_message(
                    MessageKind::Warning,
                    "The marks or options changed since the preview. Preview again before exporting.",
                    cx,
                ))
            })
            .when_some(write_error, |this, e| {
                this.child(inline_message(MessageKind::Error, e, cx))
            })
            .when_some(receipt, |this, r| {
                this.child(inline_message(MessageKind::Success, r, cx))
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("export-clear")
                            .ghost()
                            .label("Clear marks")
                            .disabled(marks == 0)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.clear_export_marks(cx));
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("export-close")
                            .ghost()
                            .label("Close")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("export-preview")
                            .outline()
                            .label("Preview")
                            .loading(preparing)
                            .disabled(marks == 0)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.preview_export(cx));
                            })),
                    )
                    .child(
                        Button::new("export-write")
                            .primary()
                            .label("Export…")
                            .loading(writing)
                            .disabled(blocked.is_some())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.prompt_export_traffic(cx));
                            })),
                    ),
            )
    }
}
