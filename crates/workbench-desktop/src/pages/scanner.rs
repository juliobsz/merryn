//! Passive HTTP policy checks, project rules and scan controls.

use super::{PageId, passive::BUILTIN_CHECKS, results::Results};
use crate::{
    state::AppState,
    widgets::{MessageKind, inline_message, page_header, results::shell},
};
use gpui_kit::base::TestSupportExt;
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Disableable, Icon, Sizable, StyledExt,
        button::{Button, ButtonVariants},
        h_flex,
        input::{Editor, EditorState, Input, InputEvent, InputState},
        progress::Progress,
        switch::Switch,
        tab::{Tab, TabBar},
        v_flex,
    },
    prelude::*,
    *,
};

const EXAMPLE: &str = r#"{
  "id": "project.cache",
  "version": "1",
  "severity": "info",
  "condition": {
    "op": "header-absent",
    "name": "Cache-Control"
  },
  "finding": {
    "title": "No cache policy",
    "description": "Cache-Control is absent.",
    "remediation": "Specify a caching policy."
  }
}"#;

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| ScannerPage::new(window, cx)).into()
}

fn parse_payloads(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

pub(crate) struct ScannerPage {
    state: Entity<AppState>,
    results: Entity<Results>,
    pub editor: Entity<EditorState>,
    pub active_request: Entity<EditorState>,
    pub active_payloads: Entity<EditorState>,
    pub active_url: Entity<InputState>,
    pub active_parameter: Entity<InputState>,
    pub(crate) active_tab: usize,
    active_point: usize,
    active_inbox_seen: usize,
    active_loaded_url: Option<String>,
    editing: Option<String>,
    epoch: u64,
    pub error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl ScannerPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let results = AppState::results(cx);
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("json")
                .line_number(true)
                .soft_wrap(true)
        });
        let active_request = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("http")
                .line_number(true)
                .soft_wrap(true)
        });
        let active_payloads = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("text")
                .line_number(true)
                .soft_wrap(true)
        });
        let active_url =
            cx.new(|cx| InputState::new(window, cx).placeholder("https://target.test/path"));
        let active_parameter = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("q")
                .default_value("q")
        });
        let subscriptions = vec![
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.observe(&results, |_, _, cx| cx.notify()),
            cx.subscribe(&editor, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) && this.error.take().is_some() {
                    cx.notify();
                }
            }),
            cx.subscribe(&active_request, |_, _, _: &InputEvent, cx| cx.notify()),
            cx.subscribe(&active_payloads, |_, _, _: &InputEvent, cx| cx.notify()),
            cx.subscribe(&active_url, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe(&active_parameter, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
        ];
        Self {
            state,
            results,
            editor,
            active_request,
            active_payloads,
            active_url,
            active_parameter,
            active_tab: 0,
            active_point: 0,
            active_inbox_seen: 0,
            active_loaded_url: None,
            epoch: u64::MAX,
            editing: None,
            error: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn edit(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let checks = &self.results.read(cx).data.scanner.checks;
        let text = id
            .as_ref()
            .and_then(|id| checks.rules.get(id))
            .cloned()
            .unwrap_or_else(|| EXAMPLE.into());
        self.editing = id;
        self.error = None;
        self.editor
            .update(cx, |editor, cx| editor.set_value(text, window, cx));
        cx.notify();
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value().to_string();
        let result = self.results.update(cx, |state, cx| {
            let id = state
                .data
                .scanner
                .checks
                .edit(self.editing.as_deref(), text)?;
            state.save(cx);
            Ok::<_, String>(id)
        });
        match result {
            Ok(id) => {
                self.editing = Some(id);
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
        cx.notify();
    }

    fn active_point(&self, cx: &App) -> workbench_core::tools::active::InsertionPoint {
        match self.active_point {
            0 => workbench_core::tools::active::InsertionPoint::QueryParameter(
                self.active_parameter.read(cx).value().to_string(),
            ),
            1 => workbench_core::tools::active::InsertionPoint::Header(
                self.active_parameter.read(cx).value().to_string(),
            ),
            _ => workbench_core::tools::active::InsertionPoint::Body,
        }
    }

    fn start_active(&mut self, cx: &mut Context<Self>) {
        let request = self.active_request.read(cx).value().to_string();
        let url = self.active_url.read(cx).value().to_string();
        let payloads = parse_payloads(&self.active_payloads.read(cx).value());
        let point = self.active_point(cx);
        let result = self.state.update(cx, |state, cx| {
            state.start_active_scan(request, url, point, payloads, cx)
        });
        if let Err(error) = result {
            self.state.update(cx, |state, cx| {
                state.toast(crate::state::ToastLevel::Error, error, cx)
            });
        }
        cx.notify();
    }

    fn load_pending_sent_item(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(item) = ({
            let state = self.state.read(cx);
            state
                .inbox
                .items(PageId::Scanner)
                .get(self.active_inbox_seen)
                .cloned()
        }) else {
            return false;
        };
        self.active_request.update(cx, |editor, cx| {
            editor.set_value(item.request.clone(), window, cx)
        });
        let current_url = self.active_url.read(cx).value().to_string();
        if current_url.is_empty() || self.active_loaded_url.as_deref() == Some(current_url.as_str())
        {
            self.active_url.update(cx, |input, cx| {
                input.set_value(item.url.clone(), window, cx)
            });
        }
        self.active_loaded_url = Some(item.url.clone());
        self.active_inbox_seen += 1;
        true
    }

    fn active_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let run = self
            .state
            .read(cx)
            .tools
            .active_scan
            .run
            .as_ref()
            .map(crate::state::active_scan::ActiveScanState::snapshot);
        let inbox_len = self.state.read(cx).inbox.items(PageId::Scanner).len();
        if inbox_len == 0 || self.active_inbox_seen > inbox_len {
            self.active_inbox_seen = 0;
        }
        if self.active_inbox_seen < inbox_len && self.active_request.read(cx).value().is_empty() {
            self.load_pending_sent_item(window, cx);
        }
        let pending_sent =
            self.active_inbox_seen < self.state.read(cx).inbox.items(PageId::Scanner).len();
        let theme = cx.theme();
        let running = run.as_ref().is_some_and(|run| {
            run.task_id.is_some()
                && run.completed < run.total
                && !run.cancelled
                && run.error.is_none()
        });
        let progress = run.as_ref().map_or(0., |run| {
            if run.total == 0 {
                0.
            } else {
                run.completed as f32 * 100. / run.total as f32
            }
        });
        let mut content = v_flex()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .gap_3()
            .p_5()
            .child(
                inline_message(
                    MessageKind::Warning,
                    "Active checks send each payload to the target. Run them only against systems you are authorized to test.",
                    cx,
                )
                .flex_shrink_0(),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_3()
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_1()
                            .child(div().text_xs().text_color(theme.muted_foreground).child("Target URL"))
                            .child(Input::new(&self.active_url).small()),
                    )
                    .child(
                        v_flex()
                            .w(px(180.))
                            .gap_1()
                            .child(div().text_xs().text_color(theme.muted_foreground).child("Parameter or header"))
                            .child(Input::new(&self.active_parameter).small()),
                    ),
            )
            .child(
                TabBar::new("active-insertion")
                    .segmented()
                    .small()
                    .selected_index(self.active_point)
                    .children([
                        Tab::new().label("Query parameter"),
                        Tab::new().label("Header"),
                        Tab::new().label("Body"),
                    ])
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        this.active_point = *ix;
                        cx.notify();
                    })),
            )
            .child(
                h_flex()
                    .id("active-editors")
                    .flex_1()
                    .min_h(px(140.))
                    .gap_3()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_h_0()
                            .gap_1()
                            .child(div().text_xs().text_color(theme.muted_foreground).child("Request"))
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_hidden()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme.border)
                                    .child(Editor::new(&self.active_request).appearance(false).small().h_full()),
                            ),
                    )
                    .child(
                        v_flex()
                            .w(px(300.))
                            .min_h_0()
                            .gap_1()
                            .child(div().text_xs().text_color(theme.muted_foreground).child("Payloads, one per line"))
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_hidden()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme.border)
                                    .child(Editor::new(&self.active_payloads).appearance(false).small().h_full()),
                            ),
                    )
                    .test_support(),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_2()
                    .child(
                        Button::new("start-active-scan")
                            .primary()
                            .icon(Icon::new(IconName::ScanSearch))
                            .label(if running { "Scanning…" } else { "Start active scan" })
                            .disabled(running)
                            .on_click(cx.listener(|this, _, _, cx| this.start_active(cx))),
                    )
                    .when(running, |row| {
                        row.child(
                            Button::new("cancel-active-scan")
                                .small()
                                .outline()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |state, cx| state.active_scan_cancel(cx))
                                })),
                        )
                    })
                    .when(pending_sent, |row| {
                        row.child(
                            Button::new("load-sent-request")
                                .small()
                                .outline()
                                .label("Load sent request")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if this.load_pending_sent_item(window, cx) {
                                        cx.notify();
                                    }
                                })),
                        )
                    })
                    .child(div().flex_1())
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        run.as_ref().map_or_else(|| "No scan run yet".into(), |run| {
                            format!("{} of {} payloads · {} finding(s)", run.completed, run.total, run.findings.len())
                        }),
                    )),
            )
            .child(Progress::new("active-progress").small().value(progress));
        if let Some(run) = run {
            if let Some(error) = run.error {
                content =
                    content.child(inline_message(MessageKind::Error, error, cx).flex_shrink_0());
            }
            if !run.findings.is_empty() {
                content = content.child(
                    v_flex()
                        .min_h_0()
                        .gap_1()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_sm()
                                .font_semibold()
                                .child("Active findings"),
                        )
                        .child(
                            v_flex()
                                .id("active-findings")
                                .min_h_0()
                                .max_h(px(220.))
                                .overflow_y_scroll()
                                .children(run.findings.iter().enumerate().map(|(i, finding)| {
                                    h_flex()
                                        .id(("active-finding", i))
                                        .flex_shrink_0()
                                        .gap_2()
                                        .py_1p5()
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .child(
                                            div()
                                                .w(px(150.))
                                                .text_sm()
                                                .font_medium()
                                                .child(finding.title.clone()),
                                        )
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(finding.description.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .id(("active-finding-payload", i))
                                                        .text_xs()
                                                        .child(format!(
                                                            "Payload: {}",
                                                            finding.payload
                                                        ))
                                                        .test_support(),
                                                ),
                                        )
                                        .child(div().text_xs().child(finding.severity))
                                        .test_support()
                                }))
                                .test_support(),
                        ),
                );
            }
        }
        content
    }

    fn custom(&self, cx: &Context<Self>) -> Div {
        let data = &self.results.read(cx).data;
        let checks = &data.scanner.checks;
        let theme = cx.theme();
        let editing = self.editing.clone();
        v_flex()
            .min_w_0()
            .flex_1()
            .gap_3()
            .p_4()
            .border_l_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(format!("Custom checks · {}", checks.rules.len())),
                    )
                    .child(
                        Button::new("new-rule")
                            .small()
                            .ghost()
                            .icon(Icon::new(IconName::Plus))
                            .label("New")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.edit(None, window, cx)),
                            ),
                    ),
            )
            .when(!checks.rules.is_empty(), |pane| {
                pane.child(
                    v_flex()
                        .id("custom-list")
                        .max_h(px(144.))
                        .overflow_y_scroll()
                        .children(checks.rules.keys().enumerate().map(|(i, id)| {
                            let rule = id.clone();
                            let key = id.clone();
                            h_flex()
                                .gap_2()
                                .py_1()
                                .child(
                                    Switch::new(("custom-enabled", i))
                                        .accessibility_label(id.clone())
                                        .small()
                                        .checked(!checks.settings.disabled.contains(id))
                                        .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                            this.results.update(cx, |s, cx| s.enable(&key, *on, cx))
                                        })),
                                )
                                .child(
                                    Button::new(("edit", i))
                                        .small()
                                        .ghost()
                                        .label(id.clone())
                                        .when(editing.as_ref() == Some(id), |b| b.outline())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.edit(Some(rule.clone()), window, cx)
                                        })),
                                )
                        })),
                )
            })
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(if editing.is_some() {
                        "Change the version to create separate findings for revised rules."
                    } else {
                        "Edit the JSON example, then save it with a unique ID."
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        Editor::new(&self.editor)
                            .aria_label("Custom check JSON")
                            .appearance(false)
                            .small()
                            .h_full(),
                    ),
            )
            .when_some(self.error.clone(), |pane, error| {
                pane.child(
                    div()
                        .id("rule-error")
                        .max_h(px(110.))
                        .overflow_y_scroll()
                        .child(inline_message(MessageKind::Error, error, cx))
                        .test_support(),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .when_some(editing, |row, id| {
                        row.child(
                            Button::new("delete")
                                .small()
                                .danger()
                                .label("Delete check")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.results.update(cx, |s, cx| {
                                        s.data.scanner.checks.rules.remove(&id);
                                        s.data.scanner.checks.settings.disabled.remove(&id);
                                        s.save(cx);
                                    });
                                    this.edit(None, window, cx);
                                })),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("save-check")
                            .small()
                            .primary()
                            .icon(Icon::new(IconName::Save))
                            .label(if self.editing.is_some() {
                                "Save changes"
                            } else {
                                "Add check"
                            })
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                    ),
            )
    }
}

impl Render for ScannerPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let epoch = self.results.read(cx).epoch;
        if self.epoch != epoch {
            // Replace the editors too, so Undo cannot recover another project's data.
            if self.epoch != u64::MAX {
                *self = Self::new(window, cx);
            }
            self.epoch = epoch;
            self.edit(None, window, cx);
        }
        let base = match shell(PageId::Scanner, &self.results, cx) {
            Ok(v) => v,
            Err(blank) => return blank,
        };
        let state = self.results.read(cx);
        let data = &state.data;
        let scanner = &data.scanner;
        let app = state.app.clone();
        let selection = state.selection(cx).len();
        let has_sent = !app.read(cx).inbox.items(PageId::Scanner).is_empty();
        let total = app.read(cx).snapshot().exchange_count;
        let disabled = &scanner.checks.settings.disabled;
        let enabled = BUILTIN_CHECKS
            .iter()
            .filter(|(id, _, _)| !disabled.contains(*id))
            .count();
        let meta = PageId::Scanner.meta();
        let theme = cx.theme();
        let header = page_header(
            meta.icon,
            meta.title,
            if self.active_tab == 1 {
                "Active checks send configured payloads and compare responses."
            } else {
                "Passive checks read captured messages without sending requests."
            },
            cx,
        )
        .child(
            TabBar::new("scanner-tabs")
                .segmented()
                .small()
                .selected_index(self.active_tab)
                .child(Tab::new().label("Passive"))
                .child(Tab::new().label("Active"))
                .on_click(cx.listener(|this, ix: &usize, _, cx| {
                    this.active_tab = *ix;
                    cx.notify();
                })),
        )
        .child(
            Switch::new("live")
                .small()
                .checked(scanner.live)
                .label("Scan live traffic")
                .on_click(cx.listener(|this, on: &bool, _, cx| {
                    this.results.update(cx, |s, cx| s.set_live(*on, cx))
                })),
        )
        .child(
            Button::new("findings")
                .small()
                .outline()
                .icon(Icon::new(IconName::Bug))
                .label(format!("Findings · {}", data.store.len()))
                .on_click(move |_, _, cx| app.update(cx, |s, cx| s.navigate(PageId::Findings, cx))),
        );
        if self.active_tab == 1 {
            return base
                .child(header)
                .child(self.active_panel(window, cx))
                .into_any_element();
        }
        let summary = scanner.progress.map_or_else(
            || format!("{total} exchanges in history"),
            |p| {
                let status = if scanner.control.is_some() {
                    "Scanning"
                } else if p.cancelled {
                    "Cancelled"
                } else {
                    "Complete"
                };
                format!(
                    "{status} · {} of {} exchanges · {} skipped · {} incomplete checks",
                    p.completed, p.total, p.skipped, p.incomplete
                )
            },
        );
        let controls = h_flex().gap_2().px_5().py_3().border_b_1().border_color(theme.border)
            .child(div().flex_1().text_xs().text_color(theme.muted_foreground).child(summary))
            .when_some(scanner.control.clone(), |row, control| {
                let fraction = scanner.progress.map_or(0.,|p|100.*p.completed as f32/p.total.max(1) as f32);
                row.child(div().w(px(150.)).child(Progress::new("scan-progress").small().value(fraction)))
                   .child(Button::new("cancel").small().outline().label("Cancel").on_click(move |_,_,_| control.cancel()))
            })
            .when(scanner.control.is_none(), |row| {
                row.when(has_sent, |row| row.child(
                    Button::new("clear-scanner-inbox")
                        .small()
                        .ghost()
                        .label("Clear sent items")
                        .tooltip("Return to marked exchanges or the selected History row")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |app, cx| {
                                app.inbox.take(PageId::Scanner);
                                cx.notify();
                            });
                        })),
                ))
                .child(Button::new("selection").small().outline().label(format!("Scan selection · {selection}")).disabled(selection==0)
                    .tooltip("Items sent here, otherwise marked exchanges or the selected History row")
                    .on_click(cx.listener(|this,_,_,cx| this.results.update(cx, |s,cx| s.scan(true,cx)))))
                .child(Button::new("scan-history").small().primary().icon(Icon::new(IconName::ScanSearch)).label("Scan all history").disabled(total==0)
                    .on_click(cx.listener(|this,_,_,cx| this.results.update(cx, |s,cx| s.scan(false,cx)))))
            });
        let builtins = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                h_flex()
                    .px_5()
                    .py_3()
                    .justify_between()
                    .child(div().font_semibold().text_sm().child("Built-in checks"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{enabled} of {} enabled", BUILTIN_CHECKS.len())),
                    ),
            )
            .child(
                v_flex()
                    .id("checks")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_5()
                    .children(BUILTIN_CHECKS.iter().copied().enumerate().map(
                        |(i, (id, title, description))| {
                            h_flex()
                                .py_2p5()
                                .gap_3()
                                .border_t_1()
                                .border_color(theme.border)
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .gap_0p5()
                                        .child(div().text_sm().font_medium().child(title))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(description),
                                        ),
                                )
                                .child(
                                    Switch::new(("check", i))
                                        .tooltip(id)
                                        .accessibility_label(title)
                                        .small()
                                        .checked(!disabled.contains(id))
                                        .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                            this.results.update(cx, |s, cx| s.enable(id, *on, cx))
                                        })),
                                )
                        },
                    )),
            );
        base.child(header)
            .child(controls)
            .when_some(scanner.error.clone(), |pane, e| {
                pane.child(inline_message(MessageKind::Warning, e, cx))
            })
            .child(
                h_flex()
                    .items_stretch()
                    .flex_1()
                    .min_h_0()
                    .child(builtins)
                    .child(self.custom(cx)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
#[path = "scanner_tests.rs"]
mod tests;
