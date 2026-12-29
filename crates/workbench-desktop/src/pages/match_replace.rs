//! Match & Replace: ordered rules that rewrite proxied messages, an editor
//! for the selected rule and a preview of all enabled rules on a sample.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, IndexPath, Sizable, StyledExt, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::ScopeRules;
use workbench_core::rules::{Matcher, Rule, RuleOperation, RulePart, RuleSet};

use super::PageId;
use crate::state::AppState;
use crate::widgets::{MessageKind, empty_state, field_label, inline_message, page_header};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| MatchReplacePage::new(window, cx)).into()
}

const PARTS: [(RulePart, &str); 8] = [
    (RulePart::RequestFirstLine, "Request line"),
    (RulePart::RequestHeader, "Request headers"),
    (RulePart::RequestBody, "Request body"),
    (RulePart::AnyRequest, "Whole request"),
    (RulePart::ResponseFirstLine, "Status line"),
    (RulePart::ResponseHeader, "Response headers"),
    (RulePart::ResponseBody, "Response body"),
    (RulePart::AnyResponse, "Whole response"),
];

const ACTIONS: [&str; 5] = [
    "Replace text",
    "Set header",
    "Add header",
    "Remove headers",
    "Run script",
];

const SAMPLE_REQUEST: &str = "POST /api/items?page=1 HTTP/1.1\nHost: shop.example.test\nUser-Agent: Mozilla/5.0\nAccept-Encoding: gzip, deflate\nContent-Type: application/json\n\n{\"name\":\"old value\"}";
const SAMPLE_RESPONSE: &str = "HTTP/1.1 200 OK\nContent-Type: text/html\nContent-Security-Policy: default-src 'self'\n\n<form><input type=\"hidden\" name=\"role\" value=\"user\"></form>";

fn part_label(part: RulePart) -> &'static str {
    PARTS
        .iter()
        .find(|(p, _)| *p == part)
        .map_or("", |(_, label)| label)
}

fn action_index(operation: &RuleOperation) -> usize {
    match operation {
        RuleOperation::Replace(_) => 0,
        RuleOperation::SetHeader { .. } => 1,
        RuleOperation::AddHeader { .. } => 2,
        RuleOperation::RemoveHeader { .. } => 3,
        RuleOperation::Script(_) => 4,
    }
}

fn header_operation(operation: &RuleOperation) -> bool {
    matches!(action_index(operation), 1..=3)
}

fn summary(rule: &Rule) -> String {
    match &rule.operation {
        RuleOperation::Replace(to) => {
            let (Matcher::Literal(from) | Matcher::Regex(from)) = &rule.matcher;
            if from.is_empty() {
                "Matches nothing yet".into()
            } else {
                format!("{from} → {to}")
            }
        }
        RuleOperation::SetHeader { name, value } => format!("Set {name}: {value}"),
        RuleOperation::AddHeader { name, value } => format!("Add {name}: {value}"),
        RuleOperation::RemoveHeader { name } => format!("Remove {name}"),
        RuleOperation::Script(_) => "Script".into(),
    }
}

type Choice = Entity<SelectState<Vec<&'static str>>>;

pub struct MatchReplacePage {
    state: Entity<AppState>,
    pub(crate) name: Entity<InputState>,
    pub(crate) find: Entity<InputState>,
    pub(crate) replace: Entity<InputState>,
    pub(crate) header_name: Entity<InputState>,
    pub(crate) header_value: Entity<InputState>,
    pub(crate) condition: Entity<InputState>,
    script: Entity<EditorState>,
    part: Choice,
    action: Choice,
    pub(crate) sample: Entity<EditorState>,
    pub(crate) result: Entity<EditorState>,
    sample_response: bool,
    /// Rules, scope and sample the preview shows, and its outcome.
    previewed: Option<(RuleSet, ScopeRules, String)>,
    preview: Result<usize, String>,
    seen_revision: Option<u64>,
    _subscriptions: Vec<Subscription>,
}

impl MatchReplacePage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let input = |placeholder: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let name = input("Rule name", window, cx);
        let find = input("Text or pattern to find", window, cx);
        let replace = input("Replacement, empty to remove", window, cx);
        let header_name = input("X-Header", window, cx);
        let header_value = input("Value", window, cx);
        let condition = input(
            "Every message, or a filter such as req.host eq api.example.test",
            window,
            cx,
        );
        let code = |language: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                EditorState::new(window, cx)
                    .language(language)
                    .line_number(false)
                    .soft_wrap(true)
            })
        };
        let script = code("javascript", window, cx);
        let sample = code("text", window, cx);
        let result = code("text", window, cx);
        sample.update(cx, |e, cx| e.set_value(SAMPLE_REQUEST, window, cx));
        let select = |items: Vec<&'static str>, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| SelectState::new(items, None, window, cx))
        };
        let part = select(PARTS.iter().map(|(_, label)| *label).collect(), window, cx);
        let action = select(ACTIONS.to_vec(), window, cx);
        let mut subscriptions = vec![
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.subscribe(&sample, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe(&script, |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = input.read(cx).value().to_string();
                    this.edit(cx, |rule| {
                        if let RuleOperation::Script(source) = &mut rule.operation {
                            *source = text;
                        }
                    });
                }
            }),
            cx.subscribe(&part, |this, _, event, cx| {
                let SelectEvent::Confirm(Some(label)) = event else {
                    return;
                };
                if let Some((part, _)) = PARTS.iter().find(|(_, l)| l == label) {
                    this.set_part(*part, cx);
                }
            }),
            cx.subscribe(&action, |this, _, event, cx| {
                let SelectEvent::Confirm(Some(label)) = event else {
                    return;
                };
                if let Some(index) = ACTIONS.iter().position(|l| l == label) {
                    this.set_action(index, cx);
                }
            }),
        ];
        type Apply = fn(&mut Rule, String);
        let fields: [(&Entity<InputState>, Apply); 6] = [
            (&name, |rule, text| rule.name = text),
            (&find, |rule, text| {
                let (Matcher::Literal(from) | Matcher::Regex(from)) = &mut rule.matcher;
                *from = text;
            }),
            (&replace, |rule, text| {
                if let RuleOperation::Replace(to) = &mut rule.operation {
                    *to = text;
                }
            }),
            (&header_name, |rule, text| match &mut rule.operation {
                RuleOperation::SetHeader { name, .. }
                | RuleOperation::AddHeader { name, .. }
                | RuleOperation::RemoveHeader { name } => *name = text,
                _ => {}
            }),
            (&header_value, |rule, text| match &mut rule.operation {
                RuleOperation::SetHeader { value, .. } | RuleOperation::AddHeader { value, .. } => {
                    *value = text
                }
                _ => {}
            }),
            (&condition, |rule, text| {
                rule.condition = (!text.trim().is_empty()).then_some(text);
            }),
        ];
        for (input, apply) in fields {
            subscriptions.push(
                cx.subscribe(input, move |this, input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let text = input.read(cx).value().to_string();
                        this.edit(cx, |rule| apply(rule, text));
                    }
                }),
            );
        }
        state.update(cx, |s, _| {
            s.ensure_match_replace();
        });
        Self {
            state,
            name,
            find,
            replace,
            header_name,
            header_value,
            condition,
            script,
            part,
            action,
            sample,
            result,
            sample_response: false,
            previewed: None,
            preview: Ok(0),
            seen_revision: None,
            _subscriptions: subscriptions,
        }
    }

    fn edit(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut Rule)) {
        self.state.update(cx, |s, cx| {
            s.edit_match_rule(s.match_replace.selected, cx, edit)
        });
    }

    /// Header actions only work on header parts, so the two stay consistent.
    fn set_part(&mut self, part: RulePart, cx: &mut Context<Self>) {
        self.edit(cx, |rule| {
            rule.part = part;
            let headers = matches!(
                part,
                RulePart::RequestHeader
                    | RulePart::ResponseHeader
                    | RulePart::AnyRequest
                    | RulePart::AnyResponse
            );
            if !headers && header_operation(&rule.operation) {
                rule.operation = RuleOperation::Replace(String::new());
            }
        });
        self.seen_revision = None;
    }

    pub(crate) fn set_action(&mut self, index: usize, cx: &mut Context<Self>) {
        self.edit(cx, |rule| {
            if index == action_index(&rule.operation) {
                return;
            }
            let (name, value) = match &rule.operation {
                RuleOperation::SetHeader { name, value }
                | RuleOperation::AddHeader { name, value } => (name.clone(), value.clone()),
                RuleOperation::RemoveHeader { name } => (name.clone(), String::new()),
                _ => ("X-Header".to_string(), String::new()),
            };
            rule.operation = match index {
                0 => RuleOperation::Replace(String::new()),
                1 => RuleOperation::SetHeader { name, value },
                2 => RuleOperation::AddHeader { name, value },
                3 => RuleOperation::RemoveHeader { name },
                _ => RuleOperation::Script(if rule.part.is_request() {
                    "request.set_header(\"X-Rule\", \"on\");\n".into()
                } else {
                    "response.set_header(\"X-Rule\", \"on\");\n".into()
                }),
            };
            if header_operation(&rule.operation) {
                rule.part = if rule.part.is_request() {
                    RulePart::RequestHeader
                } else {
                    RulePart::ResponseHeader
                };
            }
        });
        self.seen_revision = None;
    }

    fn set_regex(&mut self, regex: bool, cx: &mut Context<Self>) {
        self.edit(cx, |rule| {
            let (Matcher::Literal(from) | Matcher::Regex(from)) = &rule.matcher;
            rule.matcher = if regex {
                Matcher::Regex(from.clone())
            } else {
                Matcher::Literal(from.clone())
            };
        });
    }

    pub(crate) fn show_sample(
        &mut self,
        response: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sample_response = response;
        let text = if response {
            SAMPLE_RESPONSE
        } else {
            SAMPLE_REQUEST
        };
        self.sample
            .update(cx, |e, cx| e.set_value(text, window, cx));
        cx.notify();
    }

    fn selected<'a>(&self, cx: &'a App) -> Option<&'a Rule> {
        let state = &self.state.read(cx).match_replace;
        state.set.rules.get(state.selected)
    }

    /// Loads the selected rule into the inputs when the selection or shape of
    /// the rule changed, never while the user types.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let revision = self.state.read(cx).match_replace.revision;
        if self.seen_revision == Some(revision) {
            return;
        }
        self.seen_revision = Some(revision);
        let Some(rule) = self.selected(cx).cloned() else {
            return;
        };
        let (Matcher::Literal(find) | Matcher::Regex(find)) = &rule.matcher;
        let (mut replace, mut name, mut value, mut script) = Default::default();
        match &rule.operation {
            RuleOperation::Replace(to) => replace = to.clone(),
            RuleOperation::SetHeader { name: n, value: v }
            | RuleOperation::AddHeader { name: n, value: v } => {
                (name, value) = (n.clone(), v.clone())
            }
            RuleOperation::RemoveHeader { name: n } => name = n.clone(),
            RuleOperation::Script(source) => script = source.clone(),
        }
        for (input, text) in [
            (&self.name, rule.name.clone()),
            (&self.find, find.clone()),
            (&self.replace, replace),
            (&self.header_name, name),
            (&self.header_value, value),
            (&self.condition, rule.condition.clone().unwrap_or_default()),
        ] {
            input.update(cx, |input, cx| {
                if input.value() != text {
                    input.set_value(text, window, cx);
                }
            });
        }
        self.script
            .update(cx, |editor, cx| editor.set_value(script, window, cx));
        let part = PARTS.iter().position(|(p, _)| *p == rule.part);
        self.part.update(cx, |select, cx| {
            select.set_selected_index(part.map(IndexPath::new), window, cx)
        });
        let action = action_index(&rule.operation);
        self.action.update(cx, |select, cx| {
            select.set_selected_index(Some(IndexPath::new(action)), window, cx)
        });
        if rule.part.is_request() == self.sample_response {
            self.show_sample(!rule.part.is_request(), window, cx);
        }
    }

    fn sync_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let set = state.match_replace.set.clone();
        let scope = state.active_scope_rules().cloned().unwrap_or_default();
        let sample = self.sample.read(cx).value().to_string();
        let key = Some((set, scope, sample.clone()));
        if self.previewed == key {
            return;
        }
        self.previewed = key;
        let text = match self.state.read(cx).preview_match_rules(&sample) {
            Ok(out) => {
                self.preview = Ok(out.applied_rule_ids.len());
                String::from_utf8_lossy(&out.result).replace("\r\n", "\n")
            }
            Err(err) => {
                self.preview = Err(err.message);
                String::new()
            }
        };
        self.result
            .update(cx, |editor, cx| editor.set_value(text, window, cx));
    }

    fn render_list(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.state.read(cx).match_replace;
        let theme = cx.theme();
        let count = state.set.rules.len();
        let mut list = v_flex().gap_0p5();
        for (i, rule) in state.set.rules.iter().enumerate() {
            let activity = state.activity(rule);
            let failed = activity.error.is_some();
            list = list.child(
                ListItem::new(("rule", i))
                    .selected(state.selected == i)
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(
                                Switch::new(("rule-enabled", i))
                                    .small()
                                    .checked(rule.enabled)
                                    .on_click(cx.listener(move |this, _: &bool, _, cx| {
                                        cx.stop_propagation();
                                        this.state.update(cx, |s, cx| s.toggle_match_rule(i, cx));
                                    })),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(div().text_sm().truncate().child(rule.name.clone()))
                                    .child(
                                        div()
                                            .text_xs()
                                            .truncate()
                                            .text_color(theme.muted_foreground)
                                            .child(format!(
                                                "{} · {}",
                                                part_label(rule.part),
                                                summary(rule)
                                            )),
                                    ),
                            )
                            .when(failed, |row| {
                                row.child(
                                    Icon::new(IconName::TriangleAlert)
                                        .xsmall()
                                        .text_color(theme.danger),
                                )
                            })
                            .when(activity.hits > 0, |row| {
                                row.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(format!("{}×", activity.hits)),
                                )
                            }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.update(cx, |s, cx| {
                            s.match_replace.select(i);
                            cx.notify();
                        });
                    })),
            );
        }
        v_flex()
            .w(px(340.))
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                h_flex()
                    .gap_2()
                    .p_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(match count {
                                1 => "1 rule".to_string(),
                                n => format!("{n} rules"),
                            }),
                    )
                    .child(
                        Button::new("presets")
                            .small()
                            .outline()
                            .label("Load presets")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.load_match_presets(cx))
                            })),
                    )
                    .child(
                        Button::new("add-rule")
                            .small()
                            .primary()
                            .icon(Icon::new(IconName::Plus))
                            .label("Add rule")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.add_match_rule(cx))
                            })),
                    ),
            )
            .child(
                div()
                    .id("rules-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_2()
                    .child(list),
            )
    }

    fn render_form(&self, rule: &Rule, cx: &mut Context<Self>) -> Div {
        let state = &self.state.read(cx).match_replace;
        let index = state.selected;
        let count = state.set.rules.len();
        let error = state.error.clone();
        let activity = state.activity(rule);
        let theme = cx.theme();
        let field = |label: &'static str, input: AnyElement| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(field_label(label, cx))
                .child(input)
        };
        let text = |input: &Entity<InputState>| Input::new(input).small().into_any_element();
        let regex = matches!(rule.matcher, Matcher::Regex(_));
        let details = match &rule.operation {
            RuleOperation::Replace(_) => v_flex()
                .gap_3()
                .child(
                    h_flex()
                        .gap_3()
                        .child(
                            TabBar::new("rule-matcher")
                                .segmented()
                                .small()
                                .selected_index(usize::from(regex))
                                .children([Tab::new().label("Text"), Tab::new().label("Regex")])
                                .on_click(cx.listener(|this, ix: &usize, _, cx| {
                                    this.set_regex(*ix == 1, cx)
                                })),
                        )
                        .child(
                            Checkbox::new("rule-case")
                                .small()
                                .label("Ignore case")
                                .checked(rule.case_insensitive)
                                .on_click(cx.listener(|this, on: &bool, _, cx| {
                                    let on = *on;
                                    this.edit(cx, |rule| rule.case_insensitive = on);
                                })),
                        ),
                )
                .child(
                    h_flex()
                        .gap_3()
                        .items_start()
                        .child(field("Find", text(&self.find)))
                        .child(field(
                            if regex {
                                "Replace with ($1 inserts a group)"
                            } else {
                                "Replace with"
                            },
                            text(&self.replace),
                        )),
                ),
            RuleOperation::SetHeader { .. } | RuleOperation::AddHeader { .. } => v_flex().child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(field("Header", text(&self.header_name)))
                    .child(field("Value", text(&self.header_value))),
            ),
            RuleOperation::RemoveHeader { .. } => {
                v_flex().child(field("Headers, comma separated", text(&self.header_name)))
            }
            RuleOperation::Script(_) => v_flex().child(field(
                "Transform script (Rhai)",
                div()
                    .h(px(120.))
                    .child(Editor::new(&self.script).small().h_full())
                    .into_any_element(),
            )),
        };
        v_flex()
            .flex_shrink_0()
            .gap_3()
            .p_4()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.name).small()))
                    .child(
                        Button::new("rule-up")
                            .ghost()
                            .small()
                            .icon(Icon::new(IconName::ArrowUp))
                            .tooltip("Apply earlier")
                            .disabled(index == 0)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state
                                    .update(cx, |s, cx| s.move_match_rule(index, true, cx));
                            })),
                    )
                    .child(
                        Button::new("rule-down")
                            .ghost()
                            .small()
                            .icon(Icon::new(IconName::ArrowDown))
                            .tooltip("Apply later")
                            .disabled(index + 1 >= count)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state
                                    .update(cx, |s, cx| s.move_match_rule(index, false, cx));
                            })),
                    )
                    .child(
                        Button::new("rule-delete")
                            .ghost()
                            .small()
                            .icon(Icon::new(IconName::Trash))
                            .tooltip("Delete rule")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state
                                    .update(cx, |s, cx| s.delete_match_rule(index, cx));
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(field(
                        "Action",
                        Select::new(&self.action).small().into_any_element(),
                    ))
                    .child(field(
                        "Applies to",
                        Select::new(&self.part).small().into_any_element(),
                    )),
            )
            .child(details)
            .child(field("Only when", text(&self.condition)))
            .when_some(error, |form, error| {
                form.child(inline_message(MessageKind::Error, error.to_string(), cx))
            })
            .when_some(activity.error, |form, error| {
                form.child(inline_message(
                    MessageKind::Warning,
                    format!("The script failed on live traffic: {error}"),
                    cx,
                ))
            })
    }

    fn render_preview(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let (color, status) = match &self.preview {
            Ok(0) => (
                theme.muted_foreground,
                "No enabled rule changes this sample".to_string(),
            ),
            Ok(1) => (theme.success, "1 rule applied".to_string()),
            Ok(n) => (theme.success, format!("{n} rules applied")),
            Err(err) => (theme.danger, err.clone()),
        };
        let pane = |label: &'static str, editor: Editor| {
            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .gap_1()
                .child(field_label(label, cx))
                .child(div().flex_1().min_h_0().child(editor.small().h_full()))
        };
        v_flex()
            .flex_1()
            .min_h_0()
            .gap_3()
            .p_4()
            .child(
                h_flex()
                    .gap_3()
                    .child(div().text_sm().font_semibold().child("Preview"))
                    .child(
                        TabBar::new("rule-sample")
                            .segmented()
                            .small()
                            .selected_index(usize::from(self.sample_response))
                            .children([Tab::new().label("Request"), Tab::new().label("Response")])
                            .on_click(cx.listener(|this, ix: &usize, window, cx| {
                                this.show_sample(*ix == 1, window, cx)
                            })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_right()
                            .text_xs()
                            .text_color(color)
                            .child(status),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    .items_start()
                    .child(pane("Sample, editable", Editor::new(&self.sample)))
                    .child(pane("Result", Editor::new(&self.result).readonly(true))),
            )
    }
}

impl Render for MatchReplacePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.state.update(cx, |state, _| {
            state.ensure_match_replace();
        });
        self.sync(window, cx);
        self.sync_preview(window, cx);
        let meta = PageId::MatchReplace.meta();
        let open = self.state.read(cx).project_open();
        let rule = self.selected(cx).cloned();
        let body = if open {
            h_flex()
                .flex_1()
                .min_h_0()
                .items_start()
                .child(self.render_list(cx))
                .child(match rule {
                    Some(rule) => v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_form(&rule, cx))
                        .child(self.render_preview(cx)),
                    None => div().flex_1().h_full().child(empty_state(
                        meta.icon,
                        "No rules",
                        "Add a rule, or load the presets and turn on the ones you need.",
                        cx,
                    )),
                })
                .into_any_element()
        } else {
            empty_state(
                meta.icon,
                "No project open",
                "Rules are stored with the project. Open or create one to rewrite traffic.",
                cx,
            )
            .into_any_element()
        };
        v_flex()
            .size_full()
            .child(page_header(meta.icon, meta.title, meta.summary, cx))
            .child(body)
    }
}
