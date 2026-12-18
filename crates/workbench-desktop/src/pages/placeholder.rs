//! Page for a tool that is not built yet: names the upcoming features and
//! shows exchanges other pages sent to it, so "Send to" works end to end.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{StyledExt, ActiveTheme, Icon, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::PageId;
use crate::state::AppState;
use crate::widgets::message_editor::{HttpMessage, MessageEditor};
use crate::widgets::{method_tag, page_header};

pub fn build(id: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| PlaceholderPage::new(id, window, cx)).into()
}

pub struct PlaceholderPage {
    id: PageId,
    state: Entity<AppState>,
    selected: usize,
    editor: Entity<MessageEditor>,
    _observe: Subscription,
}

impl PlaceholderPage {
    fn new(id: PageId, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let editable = matches!(id, PageId::Replay | PageId::Automate | PageId::Intercept);
        let editor = cx.new(|cx| MessageEditor::new(format!("{}-editor", id.slug()), "Request", editable, window, cx));
        Self {
            id,
            _observe: cx.observe(&state, |_, _, cx| cx.notify()),
            state,
            selected: 0,
            editor,
        }
    }

    /// Index of the received item shown in the editor.
    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn editor(&self) -> &Entity<MessageEditor> {
        &self.editor
    }
}

impl Render for PlaceholderPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = self.id.meta();
        let items: Vec<_> = self.state.read(cx).inbox.items(self.id).to_vec();
        if !items.is_empty() {
            self.selected = self.selected.min(items.len() - 1);
        }
        let shown = items
            .get(self.selected)
            .map(|item| HttpMessage::from_raw(&item.request));
        self.editor
            .update(cx, |editor, cx| editor.set_message(shown, window, cx));

        let theme = cx.theme();
        let (border, muted, muted_fg, fg, accent) = (
            theme.border,
            theme.muted,
            theme.muted_foreground,
            theme.foreground,
            theme.accent,
        );
        let mono = theme.mono_font_family.clone();

        let upcoming = v_flex()
            .gap_4()
            .items_center()
            .max_w(px(560.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(56.))
                    .rounded_2xl()
                    .bg(muted)
                    .text_color(muted_fg)
                    .child(Icon::new(meta.icon).size_7()),
            )
            .child(
                div()
                    .text_lg()
                    .font_semibold()
                    .text_color(fg)
                    .child(format!("{} is on its way", meta.title)),
            )
            .child(
                div()
                    .text_sm()
                    .text_center()
                    .text_color(muted_fg)
                    .child(meta.summary),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .justify_center()
                    .gap_2()
                    .children(meta.upcoming.iter().map(|feature| {
                        div()
                            .px_2p5()
                            .py_1()
                            .rounded_full()
                            .border_1()
                            .border_color(border)
                            .text_xs()
                            .text_color(muted_fg)
                            .child(*feature)
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(muted_fg)
                    .child("Right-click an exchange in HTTP History and choose “Send to …” to hand it to this tool."),
            );

        let body = if items.is_empty() {
            div()
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .p_8()
                .child(upcoming)
                .into_any_element()
        } else {
            let list = v_flex()
                .id("inbox")
                .w(px(320.))
                .flex_shrink_0()
                .h_full()
                .border_r_1()
                .border_color(border)
                .overflow_y_scroll()
                .child(
                    div()
                        .px_4()
                        .py_2()
                        .text_xs()
                        .font_semibold()
                        .text_color(muted_fg)
                        .child(format!("RECEIVED ({})", items.len())),
                )
                .children(items.iter().enumerate().map(|(ix, item)| {
                    let selected = ix == self.selected;
                    h_flex()
                        .id(("inbox-item", ix))
                        .gap_2()
                        .mx_2()
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .when(selected, |this| this.bg(accent))
                        .hover(|this| this.bg(accent))
                        .child(method_tag(&item.method))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(mono.clone())
                                .text_xs()
                                .text_color(fg)
                                .child(item.url.clone()),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected = ix;
                            cx.notify();
                        }))
                }));
            h_flex()
                .flex_1()
                .min_h_0()
                .child(list)
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(
                            h_flex()
                                .gap_2()
                                .px_4()
                                .py_2()
                                .border_b_1()
                                .border_color(border)
                                .bg(muted)
                                .text_xs()
                                .text_color(muted_fg)
                                .child(Icon::new(gpui_kit::assets::IconName::Sparkles).xsmall())
                                .child(format!(
                                    "{} is not built yet. Received exchanges are kept here until the tool lands.",
                                    meta.title
                                ))
                                .child(div().flex_1())
                                .child(
                                    Button::new("clear-inbox")
                                        .ghost()
                                        .xsmall()
                                        .label("Go to HTTP History")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state.update(cx, |s, cx| {
                                                s.navigate(PageId::History, cx)
                                            });
                                        })),
                                ),
                        )
                        .child(div().flex_1().min_h_0().child(self.editor.clone())),
                )
                .into_any_element()
        };

        v_flex()
            .size_full()
            .child(page_header(meta.icon, meta.title, meta.summary, cx))
            .child(body)
    }
}
