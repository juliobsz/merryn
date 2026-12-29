//! WebSocket History with live connection and message inspection.
use super::PageId;
use crate::state::AppState;
use crate::widgets::{
    MessageKind, empty_state, format_bytes, format_time, inline_message, page_header,
};
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::{ActiveTheme, Disableable, Sizable, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::websocket::{Direction, Opcode, StoredMessage, WsConnection};
use workbench_core::{
    EngineEvent, EngineEventRecv, EngineEvents, EngineHandle, ExchangeId, ProjectId,
};

/// Newest messages listed per connection.
const MESSAGES_SHOWN: usize = 500;

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| WebSocketsPage::new(window, cx)).into()
}

/// Bytes of a binary payload shown as hex.
const HEX_SHOWN: usize = 64 * 1024;

fn hex(payload: &[u8]) -> String {
    let bytes: Vec<_> = payload.iter().map(|b| format!("{b:02x}")).collect();
    bytes.join(" ")
}

/// UTF-8 text as is, other payloads as spaced hex.
fn payload_text(payload: &[u8]) -> String {
    match std::str::from_utf8(payload) {
        Ok(text) => text.to_string(),
        Err(_) => {
            let shown = payload.len().min(HEX_SHOWN);
            let mut text = hex(&payload[..shown]);
            if shown < payload.len() {
                text.push_str(&format!(
                    "\n\n--- {} of {} bytes shown ---",
                    shown,
                    payload.len()
                ));
            }
            text
        }
    }
}

fn one_line(payload: &[u8]) -> String {
    let start = &payload[..payload.len().min(400)];
    let text = match std::str::from_utf8(start) {
        Ok(text) => text.to_string(),
        // The cut may fall inside a character.
        Err(e) if e.error_len().is_none() && start.len() < payload.len() => {
            String::from_utf8_lossy(&start[..e.valid_up_to()]).into_owned()
        }
        Err(_) => hex(start),
    };
    text.replace(['\n', '\r'], " ")
}

#[cfg(not(test))]
async fn next_event(events: &mut EngineEvents, _: &AsyncApp) -> EngineEventRecv {
    events.recv().await
}

/// Under the single-threaded test scheduler, engine threads may not wake a
/// scheduler task, so test builds poll on GPUI timers.
#[cfg(test)]
async fn next_event(events: &mut EngineEvents, cx: &AsyncApp) -> EngineEventRecv {
    loop {
        if let Some(event) = events.try_recv() {
            return event;
        }
        cx.background_executor()
            .timer(std::time::Duration::from_millis(10))
            .await;
    }
}

#[derive(Default)]
struct WsData {
    connections: Vec<WsConnection>,
    messages: Vec<StoredMessage>,
    selected: Option<ExchangeId>,
    /// Message shown in full below the list.
    message: Option<i64>,
    filter: String,
    error: Option<String>,
}

pub struct WebSocketsPage {
    state: Entity<AppState>,
    data: WsData,
    filter: Entity<InputState>,
    payload: Entity<EditorState>,
    engine: Option<EngineHandle>,
    project: Option<ProjectId>,
    _task: Option<Task<()>>,
    /// Whether `_task` is still reading, and whether traffic arrived since it
    /// started.
    loading: bool,
    stale: bool,
    _event_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}
impl WebSocketsPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter by host, path or source"));
        let payload = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("text")
                .line_number(true)
                .soft_wrap(true)
        });
        let mut page = Self {
            state: state.clone(),
            data: Default::default(),
            payload,
            engine: None,
            project: None,
            filter: filter.clone(),
            _task: None,
            loading: false,
            stale: false,
            _event_task: None,
            _subscriptions: vec![
                cx.observe(&state, |_, _, cx| cx.notify()),
                cx.subscribe(&filter, |this, input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.data.filter = input.read(cx).value().to_string();
                        this.reload(cx);
                    }
                }),
            ],
        };
        page.follow_engine(cx);
        page
    }

    /// Subscribes to the current engine. Switching projects or creating a CA
    /// retires it, so every render checks for a new one.
    fn follow_engine(&mut self, cx: &mut Context<Self>) {
        if self.engine.as_ref().is_some_and(|e| !e.is_stopped()) {
            return;
        }
        let project = self
            .state
            .read(cx)
            .core
            .project_info()
            .map(|info| info.id.clone());
        if project != self.project {
            self.project = project;
            self.data.selected = None;
            self.data.message = None;
            self.data.connections.clear();
            self.data.messages.clear();
        }
        self.engine = self.state.update(cx, |s, _| s.engine());
        let Some(engine) = &self.engine else {
            self._event_task = None;
            return;
        };
        let mut events = engine.subscribe();
        self._event_task = Some(cx.spawn(async move |this, cx| {
            loop {
                match next_event(&mut events, cx).await {
                    EngineEventRecv::Event(
                        EngineEvent::WebSocketConnected { .. }
                        | EngineEvent::WebSocketMessage { .. }
                        | EngineEvent::WebSocketClosed { .. },
                    )
                    | EngineEventRecv::Lagged(_) => {
                        if this.update(cx, |p, cx| p.reload_for_traffic(cx)).is_err() {
                            break;
                        }
                    }
                    EngineEventRecv::Closed => {
                        let _ = this.update(cx, |_, cx| cx.notify());
                        break;
                    }
                    _ => {}
                }
            }
        }));
        self.reload(cx);
    }

    /// Reloads after the running read instead of restarting it, which a busy
    /// connection would do faster than a read can finish.
    fn reload_for_traffic(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            self.stale = true;
        } else {
            self.reload(cx);
        }
    }

    /// Reads now, replacing a running read whose filter or selection is old.
    fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.update(cx, |s, _| s.engine()) else {
            return;
        };
        self.loading = true;
        self.stale = false;
        let filter = self.data.filter.clone();
        let selected = self.data.selected;
        let exec = cx.background_executor().clone();
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = exec
                .spawn(async move {
                    let reader = engine.open_reader().map_err(|e| e.to_string())?;
                    let mut connections = reader
                        .websocket_connections(None, 200)
                        .map_err(|e| e.to_string())?;
                    connections.retain(|c| {
                        filter.is_empty()
                            || format!("{} {} {}", c.context.authority, c.context.path, c.source)
                                .to_lowercase()
                                .contains(&filter.to_lowercase())
                    });
                    // Keep the selection while it is listed.
                    let selected = selected
                        .filter(|id| connections.iter().any(|c| c.context.exchange_id == *id))
                        .or_else(|| connections.first().map(|c| c.context.exchange_id));
                    let messages = if let Some(id) = selected {
                        reader
                            .latest_websocket_messages(id, MESSAGES_SHOWN)
                            .map_err(|e| e.to_string())?
                    } else {
                        vec![]
                    };
                    Ok::<_, String>((connections, messages, selected))
                })
                .await;
            let _ = this.update(cx, |p, cx| {
                match result {
                    Ok((c, m, s)) => {
                        p.data.connections = c;
                        p.data.messages = m;
                        p.data.selected = s;
                        p.data.error = None;
                    }
                    Err(e) => p.data.error = Some(e),
                }
                p.loading = false;
                if p.stale {
                    p.reload(cx);
                }
                cx.notify();
            });
        }));
    }

    #[cfg(test)]
    pub(crate) fn connection_count(&self) -> usize {
        self.data.connections.len()
    }

    #[cfg(test)]
    pub(crate) fn message_texts(&self) -> Vec<String> {
        self.data
            .messages
            .iter()
            .map(|m| String::from_utf8_lossy(&m.message.payload).into_owned())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn connection_authority(&self, index: usize) -> Option<String> {
        self.data
            .connections
            .get(index)
            .map(|c| c.context.authority.clone())
    }
    fn show_message(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(m) = self.data.messages.iter().find(|m| m.id == id) else {
            return;
        };
        let mut text = payload_text(&m.message.payload);
        if let Some(original) = &m.original {
            text.push_str("\n\n--- original ---\n");
            text.push_str(&payload_text(&original.payload));
        }
        self.data.message = Some(id);
        self.payload
            .update(cx, |editor, cx| editor.set_value(text, window, cx));
        cx.notify();
    }

    fn row(&self, c: &WsConnection, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.data.selected == Some(c.context.exchange_id);
        let theme = cx.theme();
        let id = c.context.exchange_id;
        h_flex()
            .id(("ws-connection", id.as_i64() as u64))
            .gap_3()
            .px_3()
            .py_2()
            .cursor_pointer()
            .border_b_1()
            .border_color(theme.border)
            .when(selected, |x| x.bg(theme.accent.opacity(0.12)))
            .child(
                div()
                    .w(px(180.))
                    .truncate()
                    .text_xs()
                    .font_family(theme.mono_font_family.clone())
                    .child(c.context.authority.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .truncate()
                    .text_xs()
                    .child(c.context.path.clone()),
            )
            .child(
                div()
                    .w(px(54.))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(c.status.to_string()),
            )
            .child(
                div()
                    .w(px(62.))
                    .text_right()
                    .text_xs()
                    .child(c.message_count.to_string()),
            )
            .child(
                div()
                    .w(px(74.))
                    .text_right()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format_time(c.opened_ms)),
            )
            .child(
                div()
                    .w(px(62.))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(c.source.clone()),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.data.selected = Some(id);
                this.data.message = None;
                this.reload(cx);
            }))
    }
}
impl Render for WebSocketsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.follow_engine(cx);
        let open = self.state.read(cx).project_open();
        let intercepting = self.state.read(cx).intercept.websocket.enabled();
        let rows: Vec<_> = {
            let connections = self.data.connections.clone();
            connections
                .iter()
                .map(|c| self.row(c, cx).into_any_element())
                .collect()
        };
        let theme = cx.theme();
        let meta = PageId::WebSockets.meta();
        let header = page_header(
            meta.icon,
            meta.title,
            "Captured upgrade connections with ordered messages",
            cx,
        )
        .child(
            Button::new("ws-reload")
                .small()
                .outline()
                .label("Refresh")
                .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
        );
        let search = h_flex()
            .gap_2()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(Input::new(&self.filter).small().flex_1());
        let connections = v_flex()
            .w(px(650.))
            .min_w_0()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .text_xs()
                    .font_semibold()
                    .text_color(theme.muted_foreground)
                    .child(div().w(px(180.)).child("HOST"))
                    .child(div().flex_1().child("PATH"))
                    .child(div().w(px(54.)).child("STATUS"))
                    .child(div().w(px(62.)).text_right().child("MESSAGES"))
                    .child(div().w(px(74.)).text_right().child("TIME"))
                    .child(div().w(px(62.)).child("SOURCE")),
            )
            .child(if self.data.connections.is_empty() {
                let (title, text) = if !open {
                    ("No project open", "Open a project to see its WebSockets.")
                } else if self.data.filter.is_empty() {
                    (
                        "No WebSocket connections",
                        "Connections opened through the proxy appear here. Clients tunnel them, so the project needs a CA (Proxy page) to read them.",
                    )
                } else {
                    ("No matches", "No connection matches the filter.")
                };
                empty_state(meta.icon, title, text, cx).into_any_element()
            } else {
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .children(rows)
                    .into_any_element()
            });
        let selected = self
            .data
            .connections
            .iter()
            .find(|c| Some(c.context.exchange_id) == self.data.selected);
        let detail =
            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(
                    h_flex()
                        .px_4()
                        .py_2()
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            div().flex_1().font_semibold().text_sm().child(
                                selected
                                    .map(|c| format!("{}{}", c.context.authority, c.context.path))
                                    .unwrap_or_else(|| "Select a WebSocket connection".into()),
                            ),
                        )
                        .child(
                            Button::new("ws-intercept")
                                .small()
                                .outline()
                                .label(if intercepting {
                                    "Show held messages"
                                } else {
                                    "Intercept messages"
                                })
                                .disabled(!open)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |s, cx| {
                                        s.set_intercept_websockets(true, cx);
                                        s.navigate(PageId::Intercept, cx);
                                    })
                                })),
                        ),
                )
                .when(
                    selected.is_some_and(|c| c.message_count > self.data.messages.len()),
                    |detail| {
                        detail.child(
                            div()
                                .px_4()
                                .py_1()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("Showing the newest {MESSAGES_SHOWN} messages")),
                        )
                    },
                )
                .child(v_flex().flex_1().min_h_0().overflow_y_scrollbar().children(
                    self.data.messages.iter().map(|m| {
                        let arrow = if m.direction == Direction::ToServer {
                            "↑"
                        } else {
                            "↓"
                        };
                        let op = match m.message.opcode {
                            Opcode::Text => "TEXT",
                            Opcode::Binary => "BINARY",
                            Opcode::Close => "CLOSE",
                            Opcode::Ping => "PING",
                            Opcode::Pong => "PONG",
                        };
                        let id = m.id;
                        let shown = self.data.message == Some(id);
                        h_flex()
                            .id(("ws-message", id as u64))
                            .cursor_pointer()
                            .when(shown, |x| x.bg(theme.accent.opacity(0.12)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.show_message(id, window, cx)
                            }))
                            .gap_3()
                            .px_4()
                            .py_2()
                            .border_b_1()
                            .border_color(theme.border)
                            .child(
                                div()
                                    .w(px(18.))
                                    .text_color(if m.direction == Direction::ToServer {
                                        theme.info
                                    } else {
                                        theme.success
                                    })
                                    .child(arrow),
                            )
                            .child(div().w(px(54.)).text_xs().font_semibold().child(op))
                            .child(
                                div()
                                    .w(px(60.))
                                    .text_right()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format_bytes(m.message.payload.len() as u64)),
                            )
                            .child(
                                div()
                                    .w(px(72.))
                                    .text_right()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format_time(m.at_ms)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .truncate()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_xs()
                                    .child(one_line(&m.message.payload)),
                            )
                            .when(m.dropped, |x| {
                                x.child(div().text_xs().text_color(theme.danger).child("dropped"))
                            })
                            .when(m.edited(), |x| {
                                x.child(div().text_xs().text_color(theme.warning).child("edited"))
                            })
                    }),
                ))
                .when_some(
                    self.data
                        .messages
                        .iter()
                        .find(|m| Some(m.id) == self.data.message),
                    |detail, m| {
                        detail.child(
                            v_flex()
                                .h(px(260.))
                                .flex_shrink_0()
                                .border_t_1()
                                .border_color(theme.border)
                                .child(
                                    div()
                                        .px_4()
                                        .py_2()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(if m.edited() {
                                            "Modified message, then the original"
                                        } else {
                                            "Message"
                                        }),
                                )
                                .child(
                                    div().flex_1().min_h_0().child(
                                        Editor::new(&self.payload)
                                            .appearance(false)
                                            .readonly(true)
                                            .small()
                                            .h_full(),
                                    ),
                                ),
                        )
                    },
                );
        let error = self
            .data
            .error
            .clone()
            .map(|e| div().p_2().child(inline_message(MessageKind::Error, e, cx)));
        v_flex()
            .size_full()
            .child(header)
            .child(search)
            .children(error)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .children([connections.into_any_element(), detail.into_any_element()]),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{HEX_SHOWN, one_line, payload_text};

    #[test]
    fn previews_cut_text_between_characters_and_say_what_hex_omits() {
        let text = format!("{}é tail", "a".repeat(399));
        assert_eq!(one_line(text.as_bytes()), "a".repeat(399));
        assert_eq!(one_line(b"\x68\xc3"), "68 c3");
        assert_eq!(payload_text(b"\xff\x00"), "ff 00");
        let long = payload_text(&vec![0xff; HEX_SHOWN + 1]);
        assert!(long.ends_with("--- 65536 of 65537 bytes shown ---"));
    }
}
