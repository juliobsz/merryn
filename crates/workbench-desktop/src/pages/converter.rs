//! Content-Type Converter: convert pasted bodies or HTTP requests between
//! JSON, XML and application/x-www-form-urlencoded, updating Content-Type and
//! Content-Length, and open the converted request in Replay.

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState, InputEvent};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme, ColorName, Disableable, Icon, Sizable, StyledExt, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::PageId;
use crate::state::converter::{
    ConversionOutput, ConverterFormat, detect_body_format, detect_request_format,
};
use crate::state::replay::editor_text;
use crate::state::send_to::SentItem;
use crate::state::{AppState, ToastLevel};
use crate::widgets::target_bar::TargetSpec;
use crate::widgets::utility::{caption, editor, set_text, toolbar};
use crate::widgets::{MessageKind, empty_state, inline_message, page_header};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| ConverterPage::new(window, cx)).into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InputMode {
    Body,
    Request,
}

pub struct ConverterPage {
    state: Entity<AppState>,
    pub(crate) mode: InputMode,
    pub(crate) from: ConverterFormat,
    pub(crate) to: ConverterFormat,
    pub(crate) pretty: bool,
    pub(crate) source: Entity<EditorState>,
    pub(crate) result: Entity<EditorState>,
    pub(crate) output: Option<ConversionOutput>,
    pub(crate) error: Option<String>,
    pub(crate) loaded_target: Option<TargetSpec>,
    pub(crate) loaded_exchange_id: Option<i64>,
    seen_inbox_len: usize,
    _subscriptions: Vec<Subscription>,
}

impl ConverterPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let source = editor(
            "json",
            "Paste a JSON, XML or form-urlencoded body, or switch to HTTP Request mode",
            window,
            cx,
        );
        let result = editor("xml", "Converted output appears here", window, cx);
        let subscriptions = vec![
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.subscribe(&source, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.error = None;
                    cx.notify();
                }
            }),
        ];
        Self {
            state,
            mode: InputMode::Body,
            from: ConverterFormat::Json,
            to: ConverterFormat::Xml,
            pretty: true,
            source,
            result,
            output: None,
            error: None,
            loaded_target: None,
            loaded_exchange_id: None,
            seen_inbox_len: 0,
            _subscriptions: subscriptions,
        }
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (inbox_len, latest) = {
            let items = self.state.read(cx).inbox.items(PageId::Converter);
            (items.len(), items.last().cloned())
        };
        if inbox_len > self.seen_inbox_len {
            self.seen_inbox_len = inbox_len;
            if self.source.read(cx).value().trim().is_empty()
                && let Some(item) = latest
            {
                self.load_inbox_item(&item, window, cx);
            }
        } else if inbox_len < self.seen_inbox_len {
            self.seen_inbox_len = inbox_len;
        }
    }

    pub(crate) fn load_inbox_item(
        &mut self,
        item: &SentItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mode = InputMode::Request;
        self.loaded_target = TargetSpec::from_url(&item.url);
        self.loaded_exchange_id = Some(item.exchange_id.as_i64());
        let raw = editor_text(&item.request);
        if let Some(detected) = detect_request_format(&raw) {
            self.from = detected;
            self.to = detected.suggested_target();
        }
        set_text(&self.source, raw, window, cx);
        self.convert(window, cx);
    }

    pub(crate) fn convert(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.source.read(cx).value().to_string();
        let is_request = self.mode == InputMode::Request;
        let (from, to, pretty) = (self.from, self.to, self.pretty);
        let res = self.state.update(cx, |s, cx| {
            s.converter_run(&input, is_request, from, to, pretty, cx)
        });
        match res {
            Ok(out) => {
                set_text(&self.result, out.text.clone(), window, cx);
                self.output = Some(out);
                self.error = None;
            }
            Err(err) => {
                set_text(&self.result, "", window, cx);
                self.output = None;
                self.error = Some(err);
            }
        }
        cx.notify();
    }

    pub(crate) fn open_in_replay(&mut self, cx: &mut Context<Self>) {
        let Some(output) = self.output.clone() else {
            return;
        };
        let target = self.loaded_target.clone();
        let origin_id = self.loaded_exchange_id;
        let _ = self.state.update(cx, |s, cx| {
            s.converter_open_in_replay(&output, target, origin_id, cx)
        });
    }

    fn copy_output(&mut self, cx: &mut Context<Self>) {
        let Some(out) = &self.output else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(out.text.clone()));
        self.state.update(cx, |s, cx| {
            s.toast(ToastLevel::Success, "Converted result copied.", cx)
        });
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        set_text(&self.source, "", window, cx);
        set_text(&self.result, "", window, cx);
        self.output = None;
        self.error = None;
        self.loaded_target = None;
        self.loaded_exchange_id = None;
        cx.notify();
    }

    fn inbox_dropdown(
        &self,
        items: &[Arc<SentItem>],
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let weak = cx.weak_entity();
        let items = items.to_vec();
        Button::new("converter-inbox")
            .ghost()
            .small()
            .label(format!("From History ({})", items.len()))
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, _| {
                for (ix, item) in items.iter().enumerate().rev() {
                    let item = item.clone();
                    let weak = weak.clone();
                    let url: String = item.url.chars().take(52).collect();
                    menu = menu.item(
                        PopupMenuItem::new(format!("{}  {}  {url}", ix + 1, item.method)).on_click(
                            move |_, window, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.load_inbox_item(&item, window, cx);
                                });
                            },
                        ),
                    );
                }
                menu.scrollable(true)
            })
    }

    fn format_buttons(
        &self,
        prefix: &'static str,
        selected: ConverterFormat,
        is_target: bool,
        cx: &Context<Self>,
    ) -> Div {
        let mut row = h_flex().gap_1();
        for (ix, fmt) in ConverterFormat::ALL.into_iter().enumerate() {
            row = row.child(
                Button::new((prefix, ix))
                    .small()
                    .ghost()
                    .when(fmt == selected, |b| b.secondary())
                    .label(fmt.label())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if is_target {
                            this.to = fmt;
                        } else {
                            this.from = fmt;
                        }
                        if !this.source.read(cx).value().trim().is_empty() {
                            this.convert(window, cx);
                        } else {
                            cx.notify();
                        }
                    })),
            );
        }
        row
    }

    #[cfg(test)]
    pub(crate) fn example(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mode = InputMode::Request;
        self.loaded_target = Some(TargetSpec {
            tls: true,
            host: "shop.example.test".into(),
            port: "443".into(),
            sni: String::new(),
        });
        let raw = "POST /api/v2/orders HTTP/1.1\nHost: shop.example.test\nContent-Type: application/json\nContent-Length: 92\n\n{\"customer\":{\"id\":42,\"email\":\"ada@example.test\"},\"items\":[{\"sku\":\"A-100\",\"qty\":2}],\"rush\":true}";
        set_text(&self.source, raw, window, cx);
        self.from = ConverterFormat::Json;
        self.to = ConverterFormat::Form;
        self.pretty = true;
        self.convert(window, cx);
    }
}

impl Render for ConverterPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        let meta = PageId::Converter.meta();
        let items = self.state.read(cx).inbox.items(PageId::Converter).to_vec();
        let detected_req_fmt = if self.mode == InputMode::Request {
            detect_request_format(&self.source.read(cx).value())
        } else {
            None
        };

        let mode_tabs = TabBar::new("converter-mode")
            .segmented()
            .small()
            .selected_index(usize::from(self.mode == InputMode::Request))
            .child(Tab::new().label("Body text"))
            .child(Tab::new().label("HTTP Request"))
            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                this.mode = if *ix == 1 {
                    InputMode::Request
                } else {
                    InputMode::Body
                };
                this.output = None;
                this.error = None;
                cx.notify();
            }));

        let controls = toolbar(cx)
            .flex_wrap()
            .when(self.mode == InputMode::Body, |bar| {
                bar.child(caption("From", cx))
                    .child(self.format_buttons("conv-from", self.from, false, cx))
                    .child(
                        Button::new("converter-detect")
                            .ghost()
                            .xsmall()
                            .label("Detect")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let text = this.source.read(cx).value().to_string();
                                this.from = detect_body_format(&text);
                                if !text.trim().is_empty() {
                                    this.convert(window, cx);
                                } else {
                                    cx.notify();
                                }
                            })),
                    )
            })
            .when(self.mode == InputMode::Request, |bar| {
                bar.child(caption("Detected source", cx))
                    .child(match detected_req_fmt {
                        Some(fmt) => Tag::color(ColorName::Sky).xsmall().child(fmt.mime()),
                        None => Tag::color(ColorName::Gray)
                            .xsmall()
                            .child("From Content-Type header"),
                    })
            })
            .child(
                Icon::new(IconName::ArrowRightLeft)
                    .small()
                    .text_color(cx.theme().muted_foreground),
            )
            .child(caption("To", cx))
            .child(self.format_buttons("conv-to", self.to, true, cx))
            .child(div().flex_1())
            .when(!items.is_empty(), |bar| {
                bar.child(self.inbox_dropdown(&items, cx))
            })
            .child(
                Checkbox::new("converter-pretty")
                    .small()
                    .checked(self.pretty)
                    .label("Pretty print")
                    .on_click(cx.listener(|this, checked: &bool, window, cx| {
                        this.pretty = *checked;
                        if this.output.is_some() {
                            this.convert(window, cx);
                        } else {
                            cx.notify();
                        }
                    })),
            );

        let right_pane: AnyElement = if let Some(out) = &self.output {
            v_flex()
                .size_full()
                .min_h_0()
                .gap_2()
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(div().text_sm().font_semibold().child("Converted output"))
                        .child(
                            Tag::color(ColorName::Emerald)
                                .xsmall()
                                .child(out.content_type.clone()),
                        )
                        .child(
                            Tag::secondary()
                                .xsmall()
                                .child(format!("Content-Length: {}", out.content_length)),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("converter-copy")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Copy)
                                .label("Copy")
                                .on_click(cx.listener(|this, _, _, cx| this.copy_output(cx))),
                        ),
                )
                .child(
                    div().flex_1().min_h_0().child(
                        Editor::new(&self.result)
                            .readonly(true)
                            .h_full()
                            .aria_label("Converted output"),
                    ),
                )
                .into_any_element()
        } else {
            v_flex()
                .size_full()
                .min_h_0()
                .gap_2()
                .child(div().text_sm().font_semibold().child("Converted output"))
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .rounded_lg()
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(empty_state(
                            IconName::ArrowLeftRight,
                            "Ready to convert",
                            "Paste a JSON, XML or form-urlencoded body — or send a request from HTTP History — choose the target format and click Convert.",
                            cx,
                        )),
                )
                .into_any_element()
        };

        v_flex()
            .size_full()
            .child(
                page_header(meta.icon, meta.title, meta.summary, cx)
                    .child(mode_tabs)
                    .child(
                        Button::new("converter-clear")
                            .small()
                            .outline()
                            .label("Clear")
                            .on_click(cx.listener(|this, _, window, cx| this.clear(window, cx))),
                    )
                    .child(
                        Button::new("converter-open-replay")
                            .small()
                            .outline()
                            .icon(IconName::Repeat)
                            .label("Open in Replay")
                            .disabled(self.output.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.open_in_replay(cx))),
                    )
                    .child(
                        Button::new("converter-run")
                            .small()
                            .primary()
                            .icon(IconName::Play)
                            .label("Convert")
                            .on_click(cx.listener(|this, _, window, cx| this.convert(window, cx))),
                    ),
            )
            .child(controls)
            .when_some(self.error.clone(), |p, err| {
                p.child(
                    div()
                        .px_4()
                        .pt_3()
                        .child(inline_message(MessageKind::Error, err, cx)),
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_4()
                    .p_4()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(div().text_sm().font_semibold().child(
                                        if self.mode == InputMode::Request {
                                            "Source HTTP request"
                                        } else {
                                            "Source body"
                                        },
                                    ))
                                    .when(self.mode == InputMode::Request, |row| {
                                        row.child(caption(
                                            "Updates Content-Type and Content-Length headers",
                                            cx,
                                        ))
                                    }),
                            )
                            .child(
                                div().flex_1().min_h_0().child(
                                    Editor::new(&self.source)
                                        .h_full()
                                        .aria_label("Source input"),
                                ),
                            ),
                    )
                    .child(div().flex_1().min_w_0().h_full().child(right_pane)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{ConverterFormat, ConverterPage, InputMode, PageId, set_text};
    use gpui_kit::{AppContext, TestAppContext};

    #[gpui_kit::test]
    async fn body_and_request_conversion_and_error_handling(cx: &mut TestAppContext) {
        let (win, page) =
            crate::widgets::utility::test_page::<ConverterPage>(PageId::Converter, cx);
        cx.update_window(win, |_, window, cx| {
            page.update(cx, |p, cx| {
                // Body mode: JSON -> XML -> Form
                p.mode = InputMode::Body;
                p.from = ConverterFormat::Json;
                p.to = ConverterFormat::Xml;
                set_text(&p.source, r#"{"a":1,"b":"two"}"#, window, cx);
                p.convert(window, cx);
                assert!(p.error.is_none());
                let xml_out = p.output.as_ref().unwrap();
                assert_eq!(xml_out.content_type, "application/xml");
                assert!(xml_out.text.contains("<a"));

                // Request mode: JSON -> Form updates Content-Type and Content-Length
                p.example(window, cx);
                assert!(p.error.is_none());
                let req_out = p.output.as_ref().unwrap();
                assert!(req_out.is_request);
                assert_eq!(req_out.content_type, "application/x-www-form-urlencoded");
                assert!(
                    req_out
                        .text
                        .contains("Content-Type: application/x-www-form-urlencoded")
                );
                assert!(
                    req_out
                        .text
                        .contains(&format!("Content-Length: {}", req_out.content_length))
                );

                // Invalid JSON shows clear error and clears output
                p.mode = InputMode::Body;
                p.from = ConverterFormat::Json;
                p.to = ConverterFormat::Form;
                set_text(&p.source, "{bad", window, cx);
                p.convert(window, cx);
                assert!(p.output.is_none());
                assert!(
                    p.error
                        .as_deref()
                        .is_some_and(|e| e.contains("Invalid JSON"))
                );
            })
        })
        .unwrap();
    }
}
