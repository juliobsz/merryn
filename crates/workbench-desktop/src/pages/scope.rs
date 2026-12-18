//! Scope: in/out rules that label history rows.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableEvent, TableState};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme, ColorName, Disableable, Icon, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::{ScopeKind, ScopeRule, ScopeRuleId};

use super::PageId;
use crate::state::AppState;
use crate::widgets::{MessageKind, empty_state, field_label, inline_message, page_header, section};

/// How patterns are written.
pub const GRAMMAR_HINT: &str = "example.com (any port) · example.com:8443 · *.example.com (subdomains only) · [::1]:8080 · example.com/api/ (path prefix). No scheme. Out rules win over in rules. Labels organize stored history; capture is unchanged.";

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| ScopePage::new(window, cx)).into()
}

struct RulesTable {
    state: Entity<AppState>,
    rules: Vec<ScopeRule>,
}

impl TableDelegate for RulesTable {
    fn columns_count(&self, _: &App) -> usize {
        3
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rules.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix {
            0 => Column::new("kind", "Kind").width(px(110.)),
            1 => Column::new("pattern", "Pattern").width(px(700.)),
            _ => Column::new("actions", "").width(px(100.)).text_right(),
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let rule = self.rules[row_ix].clone();
        let theme = cx.theme();
        match col_ix {
            0 => h_flex()
                .child(match rule.kind {
                    ScopeKind::In => Tag::color(ColorName::Emerald).small().child("In scope"),
                    ScopeKind::Out => Tag::color(ColorName::Rose).small().child("Out of scope"),
                })
                .into_any_element(),
            1 => div()
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .text_color(theme.foreground)
                .truncate()
                .child(rule.pattern.to_string())
                .into_any_element(),
            _ => {
                let state = self.state.clone();
                let id = rule.id;
                h_flex()
                    .w_full()
                    .justify_end()
                    .child(
                        Button::new(("remove-rule", row_ix))
                            .xsmall()
                            .ghost()
                            .icon(Icon::new(gpui_kit::assets::IconName::Trash))
                            .tooltip("Remove rule")
                            .on_click(move |_, _, cx| {
                                state.update(cx, |s, cx| {
                                    s.remove_scope_rule(id, cx);
                                });
                            }),
                    )
                    .into_any_element()
            }
        }
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        let rule = &self.rules[row_ix];
        match col_ix {
            0 => rule.kind.label().to_string(),
            1 => rule.pattern.to_string(),
            _ => String::new(),
        }
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        empty_state(
            gpui_kit::assets::IconName::Crosshair,
            "No scope rules",
            "Add an in-scope host above. Rules only label history rows; capture is unchanged.",
            cx,
        )
    }
}

pub struct ScopePage {
    state: Entity<AppState>,
    table: Entity<TableState<RulesTable>>,
    pub(crate) pattern: Entity<InputState>,
    kind: ScopeKind,
    /// Rule loaded into the form by selecting it.
    editing: Option<ScopeRuleId>,
    /// Clear the form on the next render (needs a window).
    clear_pending: bool,
    _subscriptions: Vec<Subscription>,
}

impl ScopePage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let table = cx.new(|cx| {
            TableState::new(
                RulesTable {
                    state: state.clone(),
                    rules: Vec::new(),
                },
                window,
                cx,
            )
            .sortable(false)
            .col_movable(false)
        });
        let pattern = cx.new(|cx| {
            InputState::new(window, cx).placeholder("shop.example.test or *.example.test")
        });
        let subscriptions = vec![
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.subscribe(&pattern, |this, _, event: &InputEvent, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.submit(cx);
                }
            }),
            cx.subscribe_in(
                &table,
                window,
                |this, table, event: &TableEvent, window, cx| {
                    if let TableEvent::SelectRow(row) = event
                        && let Some(rule) = table.read(cx).delegate().rules.get(*row).cloned()
                    {
                        this.editing = Some(rule.id);
                        this.kind = rule.kind;
                        this.pattern.update(cx, |input, cx| {
                            input.set_value(rule.pattern.to_string(), window, cx)
                        });
                        cx.notify();
                    }
                },
            ),
        ];
        Self {
            state,
            table,
            pattern,
            kind: ScopeKind::In,
            editing: None,
            clear_pending: false,
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn submit(&mut self, cx: &mut Context<Self>) {
        let text = self.pattern.read(cx).value().to_string();
        let kind = self.kind;
        let saved = match self.editing {
            Some(id) => self
                .state
                .update(cx, |s, cx| s.update_scope_rule(id, kind, &text, cx)),
            None => self
                .state
                .update(cx, |s, cx| s.add_scope_rule(kind, &text, cx)),
        };
        if saved {
            self.editing = None;
            self.clear_pending = true;
        }
        cx.notify();
    }
}

impl Render for ScopePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.clear_pending) {
            self.pattern
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.table.update(cx, |t, cx| t.clear_selection(cx));
        }
        let meta = PageId::Scope.meta();
        let rules = self.state.read(cx).scope_rule_list();
        self.table.update(cx, |table, cx| {
            if table.delegate().rules != rules {
                table.delegate_mut().rules = rules.clone();
                table.refresh(cx);
            }
        });
        let state = self.state.read(cx);
        let open = state.project_open();
        let error = state
            .scope
            .error
            .clone()
            .or_else(|| state.scope.load_error.clone());
        let kind = self.kind;
        let editing = self.editing.is_some();
        let kind_button = |id: &'static str, label: &'static str, value: ScopeKind| {
            Button::new(id)
                .small()
                .label(label)
                .when(kind == value, |b| b.primary())
                .when(kind != value, |b| b.outline())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.kind = value;
                    cx.notify();
                }))
        };

        let form = section(
            if editing { "Change rule" } else { "Add rule" },
            Some(GRAMMAR_HINT.into()),
            cx,
        )
        .child(
            h_flex()
                .gap_2()
                .items_end()
                .child(
                    v_flex().gap_1().child(field_label("Kind", cx)).child(
                        h_flex()
                            .gap_1()
                            .child(kind_button("kind-in", "In scope", ScopeKind::In))
                            .child(kind_button("kind-out", "Out of scope", ScopeKind::Out)),
                    ),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .gap_1()
                        .child(field_label("Pattern", cx))
                        .child(Input::new(&self.pattern).small().disabled(!open)),
                )
                .child(
                    Button::new("scope-submit")
                        .primary()
                        .small()
                        .icon(Icon::new(if editing {
                            gpui_kit::assets::IconName::Save
                        } else {
                            gpui_kit::assets::IconName::Plus
                        }))
                        .label(if editing { "Save" } else { "Add" })
                        .disabled(!open)
                        .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                )
                .when(editing, |this| {
                    this.child(
                        Button::new("scope-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.editing = None;
                                this.clear_pending = true;
                                cx.notify();
                            })),
                    )
                }),
        )
        .when_some(error, |this, error| {
            this.child(inline_message(MessageKind::Error, error, cx))
        })
        .when(!open, |this| {
            this.child(inline_message(
                MessageKind::Info,
                "Open a project to edit its scope.",
                cx,
            ))
        });

        v_flex()
            .size_full()
            .child(page_header(meta.icon, meta.title, meta.summary, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .p_5()
                    .gap_4()
                    .max_w(px(980.))
                    .child(form)
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(200.))
                            .rounded_lg()
                            .border_1()
                            .border_color(cx.theme().border)
                            .overflow_hidden()
                            .child(DataTable::new(&self.table).bordered(false)),
                    ),
            )
    }
}
