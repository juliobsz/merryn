use super::*;
use crate::state::assistant::{Entry, ToolOutcome};
use gpui_kit::assets::IconName;
use gpui_kit::component::text::TextView;

pub(super) fn welcome(cx: &App) -> Div {
    v_flex().items_center().p_6().gap_3().text_center()
        .child(Icon::new(IconName::Bot).size(px(32.)).text_color(cx.theme().muted_foreground))
        .child(div().text_lg().font_semibold().child("Ask about your traffic"))
        .child(div().max_w(px(360.)).text_sm().text_color(cx.theme().muted_foreground)
            .child("Start a conversation here or choose Send to Assistant on a history row to explain an exchange, summarize an endpoint or rewrite a request body."))
}

pub(super) fn entries(
    page: &AssistantPage,
    _: &Window,
    cx: &Context<AssistantPage>,
) -> Vec<AnyElement> {
    let a = &page.state.read(cx).assistant;
    let t = cx.theme();
    let muted = t.muted_foreground;
    a.transcript()
        .iter()
        .enumerate()
        .map(|(ix, e)| {
            let last = ix + 1 == a.transcript().len();
            let card = v_flex().gap_1p5().text_sm().min_w_0();
            match e {
                Entry::User { text, context } => card
                    .rounded_lg()
                    .bg(t.muted)
                    .p_3()
                    .child(div().font_semibold().child("You"))
                    .children(
                        context
                            .clone()
                            .map(|c| div().text_xs().truncate().text_color(muted).child(c)),
                    )
                    .child(text.clone()),
                Entry::Assistant { text } => {
                    let copy = text.clone();
                    card.child(
                        h_flex()
                            .gap_2()
                            .child(Icon::new(IconName::Bot).small())
                            .child(div().font_semibold().child("Assistant"))
                            .child(div().flex_1())
                            .when(last && a.reveal.is_some(), |d| {
                                d.child(
                                    Button::new("show-reply")
                                        .xsmall()
                                        .ghost()
                                        .label("Show full reply")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state
                                                .update(cx, |s, cx| s.assistant_finish_reveal(cx))
                                        })),
                                )
                            })
                            .child(
                                Button::new(("copy-reply", ix))
                                    .xsmall()
                                    .ghost()
                                    .icon(Icon::new(IconName::Copy))
                                    .tooltip("Copy reply")
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy.clone(),
                                        ))
                                    }),
                            ),
                    )
                    // Generated Markdown is untrusted. Never fetch images or launch URLs.
                    .child(
                        TextView::markdown(("reply", ix), a.visible_text(ix, text).to_string())
                            .selectable(true)
                            .image_source(|_| "icons/bot.svg".into())
                            .link(|_, _| None),
                    )
                }
                Entry::Tool { name, outcome, .. } => card.child(
                    h_flex()
                        .text_xs()
                        .gap_2()
                        .text_color(muted)
                        .child(Icon::new(IconName::SquareTerminal).small())
                        .child(
                            div()
                                .font_family(t.mono_font_family.clone())
                                .child(name.clone()),
                        )
                        .child(match outcome {
                            ToolOutcome::Pending => "Awaiting approval",
                            ToolOutcome::Ran => "Allowed",
                            ToolOutcome::Approved => "Approved once",
                            ToolOutcome::Denied => "Denied",
                            ToolOutcome::Failed => "Failed",
                        }),
                ),
                Entry::Error { text } => card
                    .child(inline_message(MessageKind::Error, text.clone(), cx))
                    .when(last && a.last_prompt.is_some(), |d| {
                        d.child(
                            Button::new("retry-assistant")
                                .small()
                                .outline()
                                .label("Retry")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |s, cx| s.assistant_retry(cx))
                                })),
                        )
                    }),
            }
            .into_any_element()
        })
        .collect()
}

pub(super) fn phase(page: &AssistantPage, _: &Window, cx: &Context<AssistantPage>) -> Option<Div> {
    let state = page.state.read(cx);
    let t = cx.theme();
    let card = v_flex()
        .gap_2()
        .rounded_lg()
        .border_1()
        .border_color(t.border)
        .p_3()
        .text_sm();
    let code = |id: &'static str, text: String| {
        div()
            .id(id)
            .max_h(px(240.))
            .overflow_y_scroll()
            .bg(t.muted)
            .p_2()
            .rounded_md()
            .font_family(t.mono_font_family.clone())
            .text_xs()
            .child(text)
    };
    let warning = "Sensitive traffic headers are redacted. Check URLs, bodies and the conversation for secrets. Approved tools can share more traffic.";
    let approval_note = "Review these arguments. Approval runs this call once and shares the result with your provider.";
    Some(match &state.assistant.phase {
        Phase::Idle => return None,
        Phase::Waiting(_) | Phase::Preparing => div()
            .text_sm()
            .text_color(t.muted_foreground)
            .child(match &state.assistant.phase {
                Phase::Waiting(msg) => msg.clone(),
                _ => "Preparing request…".into(),
            }),
        Phase::Review(p) => {
            let headers = p
                .headers
                .iter()
                .map(|(n, v)| format!("{n}: {v}"))
                .collect::<Vec<_>>()
                .join("\n");
            let body = p.body.clone();
            card.child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(IconName::ShieldCheck).small())
                    .child(div().font_semibold().child("Review outbound request")),
            )
            .child(
                div()
                    .font_family(t.mono_font_family.clone())
                    .text_xs()
                    .child(format!("{} {}", p.method, p.endpoint)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(t.muted_foreground)
                    .child(warning),
            )
            .child(code(
                "outbound-json",
                format!("{headers}\n\n{}", p.pretty_body()),
            ))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("copy-payload")
                            .small()
                            .ghost()
                            .label("Copy JSON")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(body.clone()))
                            }),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("cancel-review")
                            .small()
                            .outline()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.assistant_cancel_review(cx))
                            })),
                    )
                    .child(
                        Button::new("confirm-review")
                            .small()
                            .primary()
                            .label("Send to provider")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.assistant_confirm(cx))
                            })),
                    ),
            )
        }
        Phase::Approval(call) => card
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(IconName::ShieldAlert).small())
                    .child(div().font_semibold().child(format!("Allow {}?", call.name))),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(t.muted_foreground)
                    .child(approval_note),
            )
            .child(code(
                "approval-args",
                serde_json::to_string_pretty(&call.arguments).unwrap_or_default(),
            ))
            .child(
                h_flex().justify_end().gap_2().children(
                    [(false, "Deny"), (true, "Approve once")]
                        .into_iter()
                        .map(|(allow, label)| {
                            Button::new(label)
                                .small()
                                .label(label)
                                .when(allow, |b| b.primary())
                                .when(!allow, |b| b.outline())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.state
                                        .update(cx, |s, cx| s.assistant_resolve(allow, cx))
                                }))
                        }),
                ),
            ),
    })
}
