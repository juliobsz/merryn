//! Intercept: held requests, responses and WebSocket messages, with an editor
//! for the selected one.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme, Disableable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::intercept::{Decision, InterceptMessage, PendingItem};
use workbench_core::websocket::{Direction, Opcode, PendingMessage};

use super::PageId;
use crate::state::AppState;
use crate::state::intercept::HeldId;
use crate::widgets::message_editor::{HttpMessage, MessageEditor};
use crate::widgets::{MessageKind, empty_state, inline_message, page_header};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| InterceptPage::new(window, cx)).into()
}

pub struct InterceptPage {
    state: Entity<AppState>,
    pub(crate) filter: Entity<InputState>,
    editor: Entity<MessageEditor>,
    /// Text of a held WebSocket message.
    pub(crate) payload: Entity<EditorState>,
    /// Message the editors were loaded with.
    shown: Option<HeldId>,
    _subscriptions: Vec<Subscription>,
}

/// Text WebSocket messages can be edited; binary ones only forwarded.
fn editable_payload(message: &PendingMessage) -> bool {
    message.message.opcode == Opcode::Text && std::str::from_utf8(&message.message.payload).is_ok()
}

fn host(message: &PendingItem) -> String {
    let context = &message.context;
    match (context.scheme, context.port) {
        ("http", 80) | ("https", 443) => context.host.clone(),
        (_, port) => format!("{}:{port}", context.host),
    }
}

impl InterceptPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let value = state.read(cx).intercept.filter.clone();
        let filter = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Hold every message, or only matches such as req.method eq POST")
                .default_value(value)
        });
        let editor = cx.new(|cx| {
            MessageEditor::new("intercept-editor", "Held message", true, window, cx).empty_text(
                "Nothing held",
                "A held message opens here to read and edit.",
            )
        });
        let payload = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("text")
                .line_number(true)
                .soft_wrap(true)
        });
        let observe = cx.observe(&state, |_, _, cx| cx.notify());
        let subscription = cx.subscribe(&filter, |this, input, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                let value = input.read(cx).value().to_string();
                this.state.update(cx, |s, cx| {
                    if s.intercept.filter != value {
                        s.set_intercept_filter(value, cx)
                    }
                });
            }
        });
        Self {
            state,
            filter,
            editor,
            payload,
            shown: None,
            _subscriptions: vec![observe, subscription],
        }
    }

    #[cfg(test)]
    pub(crate) fn raw_editor_state(&self, cx: &App) -> Entity<EditorState> {
        self.editor.read(cx).raw_state().clone()
    }

    /// Loads the selected message once, so edits survive re-renders.
    fn sync(
        &mut self,
        selected: Option<HeldId>,
        http: &[PendingItem],
        websocket: &[PendingMessage],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A project switch resets the filter behind the input.
        let filter = self.state.read(cx).intercept.filter.clone();
        self.filter.update(cx, |input, cx| {
            if input.value() != filter {
                input.set_value(filter, window, cx);
            }
        });
        if self.shown == selected {
            return;
        }
        self.shown = selected;
        let message = http
            .iter()
            .find(|item| Some(HeldId::Http(item.id)) == selected)
            .map(|item| {
                let raw = match &item.message {
                    InterceptMessage::Request(request) => request.to_bytes(),
                    InterceptMessage::Response(response) => response.to_bytes(),
                };
                HttpMessage::from_raw(&String::from_utf8_lossy(&raw))
            });
        self.editor.update(cx, |editor, cx| {
            editor.forget();
            editor.set_message(message, window, cx)
        });
        if let Some(message) = websocket
            .iter()
            .find(|m| Some(HeldId::WebSocket(m.id)) == selected)
        {
            let text = String::from_utf8_lossy(&message.message.payload).into_owned();
            self.payload
                .update(cx, |editor, cx| editor.set_value(text, window, cx));
        }
    }

    fn forward_edited(&mut self, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        match state.selected_held() {
            Some(HeldId::Http(id)) => {
                let Some(item) = state.held_http().into_iter().find(|item| item.id == id) else {
                    return;
                };
                let raw = self.editor.read(cx).raw_text(cx);
                self.state
                    .update(cx, |s, cx| match AppState::edited_decision(&raw, &item) {
                        Ok(decision) => s.decide_intercept(id, decision, cx),
                        Err(error) => {
                            s.intercept.error = Some(error);
                            cx.notify();
                        }
                    });
            }
            Some(HeldId::WebSocket(id)) => {
                let text = self.payload.read(cx).value().to_string();
                self.state
                    .update(cx, |s, cx| s.decide_websocket(id, Some(Some(text)), cx));
            }
            None => {}
        }
    }

    fn decide(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.state.update(cx, |s, cx| match s.selected_held() {
            Some(HeldId::Http(id)) => {
                let decision = if forward {
                    Decision::Forward
                } else {
                    Decision::Drop
                };
                s.decide_intercept(id, decision, cx)
            }
            Some(HeldId::WebSocket(id)) => {
                s.decide_websocket(id, forward.then_some(None), cx);
            }
            None => {}
        });
    }

    fn row(
        &self,
        id: HeldId,
        selected: bool,
        kind: &'static str,
        title: String,
        detail: String,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let key = match id {
            HeldId::Http(id) => ("pending", id),
            HeldId::WebSocket(id) => ("pending-ws", id),
        };
        ListItem::new(key)
            .selected(selected)
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .text_xs()
                    .child(
                        h_flex()
                            .gap_2()
                            .text_color(theme.muted_foreground)
                            .child(kind)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_right()
                                    .child(detail),
                            ),
                    )
                    .child(
                        div()
                            .truncate()
                            .font_family(theme.mono_font_family.clone())
                            .child(title),
                    ),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.state.update(cx, |s, cx| {
                    s.intercept.selected = Some(id);
                    s.intercept.error = None;
                    cx.notify();
                })
            }))
    }

    fn render_list(
        &self,
        selected: Option<HeldId>,
        http: &[PendingItem],
        websocket: &[PendingMessage],
        cx: &mut Context<Self>,
    ) -> Div {
        let mut rows: Vec<AnyElement> = Vec::new();
        for item in http {
            let (kind, title) = match &item.message {
                InterceptMessage::Request(r) => ("REQUEST", format!("{} {}", r.method, r.target)),
                InterceptMessage::Response(r) => ("RESPONSE", format!("{} {}", r.status, r.reason)),
            };
            let id = HeldId::Http(item.id);
            rows.push(
                self.row(id, selected == Some(id), kind, title, host(item), cx)
                    .into_any_element(),
            );
        }
        for item in websocket {
            let kind = match item.direction {
                Direction::ToServer => "WEBSOCKET ↑",
                Direction::ToClient => "WEBSOCKET ↓",
            };
            let text = String::from_utf8_lossy(&item.message.payload);
            let title = text
                .chars()
                .take(200)
                .collect::<String>()
                .replace('\n', " ");
            let id = HeldId::WebSocket(item.id);
            let detail = item.context.authority.clone();
            rows.push(
                self.row(id, selected == Some(id), kind, title, detail, cx)
                    .into_any_element(),
            );
        }
        let count = rows.len();
        let theme = cx.theme();
        v_flex()
            .w(px(320.))
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .child(h_flex().px_4().py_3().child(format!("Pending ({count})")))
            .child(if count == 0 {
                empty_state(
                    IconName::Inbox,
                    "No pending messages",
                    "Turn on requests, responses or WebSockets to pause traffic here.",
                    cx,
                )
                .into_any_element()
            } else {
                div()
                    .id("pending-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .children(rows)
                    .into_any_element()
            })
    }

    fn render_actions(
        &self,
        selected: Option<HeldId>,
        http: &[PendingItem],
        websocket: &[PendingMessage],
        cx: &mut Context<Self>,
    ) -> Div {
        let state = self.state.read(cx);
        let queue = state.intercept.queue.as_ref();
        let requests = queue.is_some_and(|q| q.requests_enabled());
        let responses = queue.is_some_and(|q| q.responses_enabled());
        let sockets = state.intercept.websocket.enabled();
        let none_held = http.is_empty() && websocket.is_empty();
        let held_request = http
            .iter()
            .find(|item| Some(HeldId::Http(item.id)) == selected)
            .filter(|item| matches!(item.message, InterceptMessage::Request(_)))
            .map(|item| (item.id, item.intercept_response));
        let editable = match selected {
            Some(HeldId::WebSocket(id)) => {
                websocket.iter().any(|m| m.id == id && editable_payload(m))
            }
            other => other.is_some(),
        };
        h_flex()
            .flex_shrink_0()
            .flex_wrap()
            .gap_2()
            .px_4()
            .py_3()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                Button::new("forward")
                    .small()
                    .primary()
                    .label("Forward")
                    .tooltip("Send the message as received")
                    .disabled(selected.is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.decide(true, cx))),
            )
            .child(
                Button::new("forward-edited")
                    .small()
                    .primary()
                    .label("Forward edited")
                    .tooltip("Send the text in the editor")
                    .disabled(!editable)
                    .on_click(cx.listener(|this, _, _, cx| this.forward_edited(cx))),
            )
            .child(
                Button::new("drop")
                    .small()
                    .danger()
                    .label("Drop")
                    .disabled(selected.is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.decide(false, cx))),
            )
            .child(
                Button::new("forward-all")
                    .small()
                    .outline()
                    .label("Forward all")
                    .disabled(none_held)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |s, cx| s.forward_all_intercepts(cx))
                    })),
            )
            .child(
                Button::new("drop-all")
                    .small()
                    .outline()
                    .label("Drop all")
                    .disabled(none_held)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |s, cx| s.drop_all_intercepts(cx))
                    })),
            )
            .child(
                Button::new("intercept-response")
                    .small()
                    .outline()
                    .label(if held_request.is_some_and(|(_, on)| on) {
                        "Response will be held"
                    } else {
                        "Also hold its response"
                    })
                    .disabled(held_request.is_none())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some((id, on)) = held_request {
                            this.state
                                .update(cx, |s, cx| s.set_intercept_response(id, !on, cx));
                        }
                    })),
            )
            .child(div().flex_1())
            .child(
                Switch::new("requests")
                    .small()
                    .checked(requests)
                    .label("Requests")
                    .on_click(cx.listener(|this, _: &bool, _, cx| {
                        this.state
                            .update(cx, |s, cx| s.toggle_intercept_requests(cx))
                    })),
            )
            .child(
                Switch::new("responses")
                    .small()
                    .checked(responses)
                    .label("Responses")
                    .on_click(cx.listener(|this, _: &bool, _, cx| {
                        this.state
                            .update(cx, |s, cx| s.toggle_intercept_responses(cx))
                    })),
            )
            .child(
                Switch::new("websockets")
                    .small()
                    .checked(sockets)
                    .label("WebSockets")
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        let on = *on;
                        this.state
                            .update(cx, |s, cx| s.set_intercept_websockets(on, cx))
                    })),
            )
    }
}

impl Render for InterceptPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.state.update(cx, |state, cx| {
            state.ensure_intercept(cx);
        });
        let state = self.state.read(cx);
        let open = state.project_open();
        let http = state.held_http();
        let websocket = state.held_websocket();
        let selected = state.selected_held();
        let filter_error = state.intercept.filter_error.clone();
        let error = state.intercept.error.clone();
        self.sync(selected, &http, &websocket, window, cx);
        let meta = PageId::Intercept.meta();
        let header = page_header(meta.icon, meta.title, meta.summary, cx);
        if !open {
            return v_flex().size_full().child(header).child(empty_state(
                meta.icon,
                "No project open",
                "Open or create a project to pause its traffic.",
                cx,
            ));
        }
        let editor = match selected {
            Some(HeldId::WebSocket(id)) => {
                let editable = websocket.iter().any(|m| m.id == id && editable_payload(m));
                Editor::new(&self.payload)
                    .appearance(false)
                    .readonly(!editable)
                    .small()
                    .h_full()
                    .into_any_element()
            }
            _ => self.editor.clone().into_any_element(),
        };
        let message = |kind, text: String, cx: &App| {
            div().px_4().pb_2().child(inline_message(kind, text, cx))
        };
        v_flex().size_full().child(header).child(
            h_flex()
                .flex_1()
                .min_h_0()
                .items_start()
                .child(self.render_list(selected, &http, &websocket, cx))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_actions(selected, &http, &websocket, cx))
                        .child(div().px_4().py_2().child(Input::new(&self.filter).small()))
                        .when_some(filter_error, |this, e| {
                            this.child(message(
                                MessageKind::Error,
                                format!("The filter is not applied: {e}"),
                                cx,
                            ))
                        })
                        .when_some(error, |this, e| {
                            this.child(message(MessageKind::Error, e, cx))
                        })
                        .child(div().flex_1().min_h_0().child(editor)),
                ),
        )
    }
}
