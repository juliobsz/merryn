use super::*;
use crate::settings::ProviderKind;
use crate::state::assistant::tool_permissions;
use gpui_kit::component::tab::{Tab, TabBar};
use workbench_core::assistant::Permission;

pub(super) fn render(page: &AssistantPage, _: &mut Window, cx: &Context<AssistantPage>) -> Div {
    let state = page.state.read(cx);
    let settings = &state.settings.data.assistant;
    let busy = state.assistant.busy();
    let saved = state.assistant.key_present == Some(true)
        && settings.base_url == page.base_url.read(cx).value().trim();
    let muted = cx.theme().muted_foreground;
    let border = cx.theme().border;
    let key_note = "Stored in the OS credential store for this endpoint. Never included in project files or profiles.";
    let preview_note = "The first message in each chat opens a preview. Use Preview to check later messages before sending.";
    let permission_note = "Ask pauses the chat for approval each time. MCP rejects calls set to Ask. Stop the local server to edit permissions.";
    let content = match page.panel {
        PanelTab::Provider => v_flex()
            .gap_4()
            .child(
                v_flex()
                    .gap_2()
                    .child("Service")
                    .child(
                        h_flex()
                            .gap_1()
                            .children(ProviderKind::ALL.into_iter().map(|kind| {
                                let active = settings.provider == kind;
                                Button::new(kind.label())
                                    .small()
                                    .label(kind.label())
                                    .when(active, |b| b.primary())
                                    .when(!active, |b| b.outline())
                                    .disabled(busy)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if active {
                                            return;
                                        }
                                        this.key.update(cx, |i, cx| i.set_value("", window, cx));
                                        this.base_url.update(cx, |i, cx| {
                                            i.set_placeholder(kind.default_base_url(), window, cx);
                                            i.set_value("", window, cx);
                                        });
                                        this.state.update(cx, |s, cx| {
                                            s.edit_assistant_settings(cx, |a| {
                                                a.provider = kind;
                                                a.base_url.clear();
                                            })
                                        });
                                    }))
                            })),
                    ),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child("Base URL")
                    .child(Input::new(&page.base_url).small().disabled(busy))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("Use HTTPS or a local loopback address."),
                    ),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child("Model")
                    .child(Input::new(&page.model).small().disabled(busy)),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(h_flex().justify_between().child("API key").child(
                        div().text_xs().text_color(muted).child(if saved {
                            "Saved"
                        } else {
                            "No key saved"
                        }),
                    ))
                    .child(Input::new(&page.key).small().disabled(busy))
                    .child(div().text_xs().text_color(muted).child(key_note))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("save-key")
                                    .primary()
                                    .small()
                                    .disabled(busy)
                                    .label("Save provider")
                                    .on_click(cx.listener(|this, _, w, cx| this.save_key(w, cx))),
                            )
                            .when(saved, |d| {
                                d.child(
                                    Button::new("forget-key")
                                        .small()
                                        .ghost()
                                        .label("Remove")
                                        .disabled(busy)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state
                                                .update(cx, |s, cx| s.forget_assistant_key(cx))
                                        })),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .border_t_1()
                    .border_color(border)
                    .pt_3()
                    .text_xs()
                    .text_color(muted)
                    .child(preview_note),
            ),
        PanelTab::Permissions => v_flex()
            .gap_3()
            .child(div().text_xs().text_color(muted).child(permission_note))
            .children(tool_permissions(settings).into_iter().enumerate().map(
                |(i, (name, desc, permission))| {
                    v_flex()
                        .gap_1p5()
                        .border_t_1()
                        .border_color(border)
                        .pt_2()
                        .child(
                            div()
                                .font_family(cx.theme().mono_font_family.clone())
                                .child(name.clone()),
                        )
                        .child(div().text_xs().text_color(muted).child(desc))
                        .child(
                            h_flex().gap_1().children(
                                [
                                    ("Allow", Permission::Allow),
                                    ("Ask", Permission::Ask),
                                    ("Deny", Permission::Deny),
                                ]
                                .into_iter()
                                .map(|(label, p)| {
                                    let name = name.clone();
                                    Button::new((label, i))
                                        .xsmall()
                                        .label(label)
                                        .when(p == permission, |b| b.primary())
                                        .when(p != permission, |b| b.outline())
                                        .disabled(
                                            busy || state.integrations.starting
                                                || state.integrations.running.is_some(),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.update(cx, |s, cx| {
                                                s.set_tool_permission(&name, p, cx)
                                            })
                                        }))
                                }),
                            ),
                        )
                },
            )),
    };
    v_flex()
        .h_full()
        .w(px(296.))
        .flex_shrink_0()
        .border_l_1()
        .border_color(border)
        .child(
            div().px_3().py_2().child(
                TabBar::new("assistant-panel")
                    .segmented()
                    .small()
                    .selected_index(usize::from(page.panel == PanelTab::Permissions))
                    .child(Tab::new().label("Provider"))
                    .child(Tab::new().label("Permissions"))
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        this.panel = if *ix == 0 {
                            PanelTab::Provider
                        } else {
                            PanelTab::Permissions
                        };
                        cx.notify();
                    })),
            ),
        )
        .child(
            div()
                .id(("assistant-options", page.panel as usize))
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px_4()
                .py_2()
                .text_sm()
                .child(content),
        )
}
