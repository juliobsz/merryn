//! AI Assistant: chat about the project's traffic with the user's own model
//! API key.
//!
//! Left, the project's conversations; middle, the transcript and composer
//! with quick actions on exchanges sent here from history ("Explain",
//! "Summarize endpoint", "Rewrite body…"); right, the provider settings and
//! the tool permissions. Before the first send of a conversation (and on
//! demand with Preview) the exact outbound request is shown for review.
//! Tool calls the policy marks `ask` stop in an approval card.
//!
//! All state lives in [`crate::state::assistant`]; this page owns only its
//! inputs and pushes state into them when it changed on its own.

mod panel;
mod transcript;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, Selectable, Sizable, StyledExt, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::PageId;
use crate::state::AppState;
use crate::state::assistant::{Phase, Prompt, body_of, context_label, endpoint_of};
use crate::widgets::{MessageKind, empty_state, inline_message, method_tag, page_header};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| AssistantPage::new(window, cx)).into()
}

/// Which tab the side panel shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelTab {
    Provider,
    Permissions,
}

pub struct AssistantPage {
    state: Entity<AppState>,
    pub(crate) composer: Entity<TextareaState>,
    pub(crate) instruction: Entity<InputState>,
    pub(crate) base_url: Entity<InputState>,
    pub(crate) model: Entity<InputState>,
    pub(crate) key: Entity<InputState>,
    pub(crate) rewrite_open: bool,
    pub(crate) panel: PanelTab,
    scroll: ScrollHandle,
    /// Transcript revision last scrolled to.
    seen_revision: u64,
    project_epoch: u64,
    _subscriptions: Vec<Subscription>,
}

impl AssistantPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let project_epoch = state.read(cx).project_epoch;
        let settings = state.read(cx).settings.data.assistant.clone();
        let composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 8)
                .placeholder("Ask about this project's traffic…")
        });
        let instruction = cx
            .new(|cx| InputState::new(window, cx).placeholder("e.g. change the quantity to 1000"));
        let base_url = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(settings.provider.default_base_url())
                .default_value(settings.base_url.clone())
        });
        let model = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::settings::DEFAULT_MODEL)
                .default_value(settings.model.clone())
        });
        let key = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Paste an API key")
        });
        let subscriptions = vec![
            cx.observe_in(&state, window, |this: &mut Self, state, window, cx| {
                if !state.read(cx).inbox.items(PageId::Assistant).is_empty() {
                    state.update(cx, |s, cx| s.assistant_take_inbox(cx));
                }
                this.sync(window, cx);
                cx.notify();
            }),
            cx.subscribe_in(
                &composer,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter {
                        secondary: true, ..
                    } = event
                    {
                        this.send(false, window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &instruction,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.rewrite(window, cx);
                    }
                },
            ),
            cx.subscribe(&base_url, |_, _, _: &InputEvent, cx| cx.notify()),
            cx.subscribe(&model, |_, _, _: &InputEvent, cx| cx.notify()),
            cx.subscribe_in(&key, window, |this, _, event: &InputEvent, window, cx| {
                cx.notify();
                if let InputEvent::PressEnter { .. } = event {
                    this.save_key(window, cx);
                }
            }),
        ];
        state.update(cx, |s, cx| {
            s.refresh_key_presence();
            s.assistant_take_inbox(cx);
        });
        Self {
            state,
            composer,
            instruction,
            base_url,
            model,
            key,
            rewrite_open: false,
            panel: PanelTab::Provider,
            scroll: ScrollHandle::new(),
            seen_revision: u64::MAX,
            project_epoch,
            _subscriptions: subscriptions,
        }
    }

    /// Pushes state that changed on its own into the widgets.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let epoch = self.state.read(cx).project_epoch;
        if self.project_epoch != epoch {
            self.project_epoch = epoch;
            self.rewrite_open = false;
            self.composer
                .update(cx, |c, cx| c.set_value("", window, cx));
            self.instruction
                .update(cx, |c, cx| c.set_value("", window, cx));
            self.key.update(cx, |c, cx| c.set_value("", window, cx));
        }
        let restore = self
            .state
            .update(cx, |s, _| s.assistant.restore_draft.take());
        if let Some(text) = restore {
            self.composer
                .update(cx, |c, cx| c.set_value(text, window, cx));
        }
        let revision = self.state.read(cx).assistant.revision;
        if revision != self.seen_revision {
            self.seen_revision = revision;
            self.scroll.scroll_to_bottom();
        }
    }

    fn provider_dirty(&self, cx: &App) -> bool {
        let saved = &self.state.read(cx).settings.data.assistant;
        saved.base_url != self.base_url.read(cx).value().trim()
            || saved.model != self.model.read(cx).value().trim()
            || !self.key.read(cx).value().is_empty()
    }

    /// Sends the composer text; with `review`, shows the outbound request
    /// first.
    pub(crate) fn send(&mut self, review: bool, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).value().trim().to_string();
        if text.is_empty() || self.provider_dirty(cx) {
            return;
        }
        let state = self.state.read(cx);
        if state.assistant.busy() || state.assistant_blocker().is_some() {
            self.state.update(cx, |s, cx| {
                if let Some(reason) = s.assistant_blocker() {
                    s.toast(crate::state::ToastLevel::Warning, reason, cx);
                }
            });
            return;
        }
        self.composer
            .update(cx, |c, cx| c.set_value("", window, cx));
        self.state
            .update(cx, |s, cx| s.assistant_send(Prompt::Text(text), review, cx));
    }

    pub(crate) fn quick_action(&mut self, action: QuickAction, cx: &mut Context<Self>) {
        let Some(item) = self.state.read(cx).assistant.selected_item().cloned() else {
            return;
        };
        let label = context_label(&item);
        let prompt = match action {
            QuickAction::Explain => Prompt::Explain {
                exchange: item.exchange_id.as_i64(),
                label,
            },
            QuickAction::Summarize => {
                let Some((authority, path)) = endpoint_of(&item) else {
                    return;
                };
                Prompt::Summarize {
                    authority,
                    path,
                    label,
                }
            }
        };
        self.state
            .update(cx, |s, cx| s.assistant_send(prompt, true, cx));
    }

    pub(crate) fn rewrite(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let instruction = self.instruction.read(cx).value().trim().to_string();
        let Some(item) = self.state.read(cx).assistant.selected_item().cloned() else {
            return;
        };
        if instruction.is_empty() || self.provider_dirty(cx) || self.state.read(cx).assistant.busy()
        {
            return;
        }
        let prompt = Prompt::Rewrite {
            body: body_of(&item.request).to_string(),
            instruction,
            label: context_label(&item),
        };
        self.instruction
            .update(cx, |i, cx| i.set_value("", window, cx));
        self.rewrite_open = false;
        self.state
            .update(cx, |s, cx| s.assistant_send(prompt, true, cx));
    }

    pub(crate) fn save_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.key.read(cx).value().to_string();
        let mut settings = self.state.read(cx).settings.data.assistant.clone();
        settings.model = self.model.read(cx).value().trim().to_string();
        settings.base_url = self.base_url.read(cx).value().trim().to_string();
        if let Err(err) = crate::state::assistant::provider(&settings) {
            self.state.update(cx, |s, cx| {
                s.toast(crate::state::ToastLevel::Error, err, cx)
            });
            return;
        }
        self.state.update(cx, |s, cx| {
            if s.assistant.busy() {
                return;
            }
            s.edit_assistant_settings(cx, |a| *a = settings);
            if key.trim().is_empty() {
                s.toast(
                    crate::state::ToastLevel::Success,
                    "Provider settings saved.",
                    cx,
                );
            } else {
                s.save_assistant_key(&key, cx);
            }
        });
        self.key.update(cx, |k, cx| k.set_value("", window, cx));
    }

    fn conversations(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let state = self.state.read(cx);
        let a = &state.assistant;
        let busy = a.busy();
        let active = a.active.clone();
        let rows: Vec<_> = a
            .conversations
            .iter()
            .map(|c| {
                (
                    c.id.clone(),
                    c.title.clone(),
                    relative_time(c.updated_ms),
                    c.transcript
                        .iter()
                        .filter(|e| matches!(e, crate::state::assistant::Entry::User { .. }))
                        .count(),
                )
            })
            .collect();
        let project = state.project_open();
        let header = h_flex()
            .px_3()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .text_xs()
                    .font_semibold()
                    .text_color(theme.muted_foreground)
                    .child("CONVERSATIONS"),
            )
            .child(
                Button::new("assistant-new")
                    .xsmall()
                    .ghost()
                    .icon(Icon::new(gpui_kit::assets::IconName::MessageSquarePlus))
                    .tooltip("New conversation")
                    .disabled(busy || !project)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.state
                            .update(cx, |s, cx| s.assistant_new_conversation(cx));
                        this.composer.update(cx, |c, cx| c.focus(window, cx));
                    })),
            );
        let list = if rows.is_empty() {
            div()
                .p_4()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(if project {
                            "No conversations yet. Ask a question to start one."
                        } else {
                            "Conversations are saved with each project."
                        }),
                )
        } else {
            div().p_1().children(rows.into_iter().enumerate().map(
                |(ix, (id, title, when, prompts))| {
                    let selected = active.as_deref() == Some(id.as_str());
                    let open_id = id.clone();
                    let delete_id = id.clone();
                    h_flex()
                        .id(("conversation", ix))
                        .group("conversation")
                        .w_full()
                        .gap_2()
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .when(selected, |d| d.bg(theme.accent))
                        .when(!selected, |d| d.hover(|d| d.bg(theme.muted)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let id = open_id.clone();
                            this.state.update(cx, |s, cx| s.assistant_open(&id, cx));
                        }))
                        .child(
                            Icon::new(gpui_kit::assets::IconName::MessageSquare)
                                .small()
                                .text_color(theme.muted_foreground),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(theme.foreground)
                                        .truncate()
                                        .child(title),
                                )
                                .child(div().text_xs().text_color(theme.muted_foreground).child(
                                    format!(
                                        "{when} · {prompts} prompt{}",
                                        if prompts == 1 { "" } else { "s" }
                                    ),
                                )),
                        )
                        .child(
                            div()
                                .invisible()
                                .group_hover("conversation", |d| d.visible())
                                .child(
                                    Button::new(("delete-conversation", ix))
                                        .xsmall()
                                        .ghost()
                                        .icon(Icon::new(gpui_kit::assets::IconName::Trash))
                                        .tooltip("Delete conversation")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let id = delete_id.clone();
                                            cx.stop_propagation();
                                            this.state
                                                .update(cx, |s, cx| s.assistant_delete(&id, cx));
                                        })),
                                ),
                        )
                },
            ))
        };
        v_flex()
            .w(px(232.))
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(header)
            .child(
                div()
                    .id("conversation-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(list),
            )
    }

    fn context_bar(&self, cx: &Context<Self>) -> Option<Div> {
        let theme = cx.theme();
        let state = self.state.read(cx);
        let a = &state.assistant;
        if a.context.is_empty() {
            return None;
        }
        let selected = a.selected_context;
        let busy = a.busy() || self.provider_dirty(cx) || state.assistant_blocker().is_some();
        let has_body = a
            .selected_item()
            .is_some_and(|i| !body_of(&i.request).is_empty());
        let chips = a.context.iter().enumerate().rev().map(|(ix, item)| {
            let is_selected = selected == Some(ix);
            let url: String = item.url.chars().take(56).collect();
            h_flex()
                .id(("context", ix))
                .gap_1p5()
                .pl_1()
                .pr_0p5()
                .py_0p5()
                .rounded_md()
                .border_1()
                .max_w(px(420.))
                .cursor_pointer()
                .border_color(if is_selected {
                    theme.ring
                } else {
                    theme.border
                })
                .when(is_selected, |d| d.bg(theme.accent))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.state
                        .update(cx, |s, cx| s.assistant_select_context(Some(ix), cx));
                }))
                .child(method_tag(&item.method))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.foreground)
                        .child(url),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("#{}", item.exchange_id.as_i64())),
                )
                .child(
                    Button::new(("remove-context", ix))
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(gpui_kit::assets::IconName::X))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.state
                                .update(cx, |s, cx| s.assistant_remove_context(ix, cx));
                        })),
                )
        });
        let actions = h_flex()
            .gap_1()
            .flex_wrap()
            .child(
                Button::new("qa-explain")
                    .small()
                    .outline()
                    .icon(Icon::new(gpui_kit::assets::IconName::Sparkles))
                    .label("Explain exchange")
                    .disabled(busy || selected.is_none())
                    .on_click(
                        cx.listener(|this, _, _, cx| this.quick_action(QuickAction::Explain, cx)),
                    ),
            )
            .child(
                Button::new("qa-summarize")
                    .small()
                    .outline()
                    .icon(Icon::new(gpui_kit::assets::IconName::ScrollText))
                    .label("Summarize endpoint")
                    .disabled(busy || selected.is_none())
                    .on_click(
                        cx.listener(|this, _, _, cx| this.quick_action(QuickAction::Summarize, cx)),
                    ),
            )
            .child(
                Button::new("qa-rewrite")
                    .small()
                    .outline()
                    .icon(Icon::new(gpui_kit::assets::IconName::WandSparkles))
                    .label("Rewrite body…")
                    .selected(self.rewrite_open)
                    .disabled(busy || selected.is_none() || !has_body)
                    .tooltip(if has_body {
                        "Suggest a new request body; nothing is sent to the target"
                    } else {
                        "This request has no body"
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.rewrite_open = !this.rewrite_open;
                        if this.rewrite_open {
                            this.instruction.update(cx, |i, cx| i.focus(window, cx));
                        }
                        cx.notify();
                    })),
            );
        let rewrite = self.rewrite_open.then(|| {
            h_flex()
                .gap_2()
                .child(div().flex_1().child(Input::new(&self.instruction).small()))
                .child(
                    Button::new("qa-rewrite-go")
                        .small()
                        .primary()
                        .label("Rewrite")
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, window, cx| this.rewrite(window, cx))),
                )
        });
        Some(
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme.muted_foreground)
                                .child("FROM HISTORY"),
                        )
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .flex_wrap()
                                .children(chips),
                        ),
                )
                .child(actions)
                .children(rewrite),
        )
    }

    fn composer_area(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let state = self.state.read(cx);
        let blocker = if self.provider_dirty(cx) {
            Some("Save your provider changes before sending.".into())
        } else {
            state.assistant_blocker()
        };
        let disabled = blocker.is_some() || state.assistant.busy();
        let busy = state.assistant.busy();
        let context = self.context_bar(cx);
        let theme_border = theme.border;
        let muted = theme.muted_foreground;
        v_flex()
            .w_full()
            .max_w(px(860.))
            .mx_auto()
            .gap_2()
            .p_3()
            .children(blocker.map(|b| inline_message(MessageKind::Warning, b, cx)))
            .children(context)
            .child(
                v_flex()
                    .gap_2()
                    .p_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme_border)
                    .child(
                        Textarea::new(&self.composer)
                            .appearance(false)
                            .disabled(busy),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .gap_1()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(Kbd::label(if cfg!(target_os = "macos") {
                                        "⌘↵"
                                    } else {
                                        "Ctrl+Enter"
                                    }))
                                    .child("to send"),
                            )
                            .child(
                                Button::new("assistant-preview")
                                    .small()
                                    .ghost()
                                    .label("Preview")
                                    .tooltip("Show exactly what will be sent, then send")
                                    .disabled(disabled)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.send(true, window, cx)
                                    })),
                            )
                            .child(
                                Button::new("assistant-send")
                                    .small()
                                    .primary()
                                    .icon(Icon::new(gpui_kit::assets::IconName::Send))
                                    .label("Send")
                                    .disabled(disabled)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.send(false, window, cx)
                                    })),
                            ),
                    ),
            )
    }
}

/// Actions on the selected exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuickAction {
    Explain,
    Summarize,
}

fn relative_time(ms: i64) -> String {
    let now = jiff::Timestamp::now().as_millisecond();
    let minutes = now.saturating_sub(ms).max(0) / 60_000;
    match minutes {
        0 => "just now".into(),
        1..=59 => format!("{minutes} min ago"),
        60..=1439 => format!("{} h ago", minutes / 60),
        _ => crate::widgets::format_datetime(ms)
            .split(' ')
            .next()
            .unwrap_or_default()
            .to_string(),
    }
}

impl Render for AssistantPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = PageId::Assistant.meta();
        let state = self.state.read(cx);
        let project = state.project_open();
        let settings = state.settings.data.assistant.clone();
        let load_error = state.assistant.load_error.clone();
        let empty =
            state.assistant.transcript().is_empty() && matches!(state.assistant.phase, Phase::Idle);
        let theme = cx.theme();
        let border = theme.border;
        let header = page_header(meta.icon, meta.title, meta.summary, cx).child(
            h_flex().gap_2().child(
                div()
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .bg(theme.muted)
                    .max_w(px(360.))
                    .truncate()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .font_family(theme.mono_font_family.clone())
                    .child(format!(
                        "{} · {}",
                        settings.provider.label(),
                        settings.model
                    )),
            ),
        );
        let center: AnyElement = if !project {
            empty_state(
                gpui_kit::assets::IconName::Bot,
                "Open a project to chat about its traffic",
                "Conversations are saved with each project. Configure the provider and \
                 permissions on the right. Your API key stays in the OS \
                 credential store.",
                cx,
            )
            .into_any_element()
        } else {
            v_flex()
                .size_full()
                .child(
                    div()
                        .id("assistant-transcript")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll)
                        .child(
                            v_flex()
                                .w_full()
                                .max_w(px(860.))
                                .mx_auto()
                                .px_4()
                                .py_4()
                                .gap_3()
                                .children(
                                    load_error.map(|e| inline_message(MessageKind::Error, e, cx)),
                                )
                                .when(empty, |d| d.child(transcript::welcome(cx)))
                                .children(transcript::entries(self, window, cx))
                                .children(transcript::phase(self, window, cx)),
                        ),
                )
                .child(
                    div()
                        .border_t_1()
                        .border_color(border)
                        .child(self.composer_area(cx)),
                )
                .into_any_element()
        };
        v_flex().size_full().child(header).child(
            h_flex()
                .flex_1()
                .min_h_0()
                .items_start()
                .child(self.conversations(cx))
                .child(div().flex_1().min_w_0().h_full().child(center))
                .child(panel::render(self, window, cx)),
        )
    }
}
