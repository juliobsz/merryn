use super::*;
use crate::state::integrations::{ApiCopy, MASKED_TOKEN, mcp_config};
use gpui_kit::component::checkbox::Checkbox;

const API_DESC: &str =
    "Serve the open project over HTTP on loopback. Use port 0 to choose a free port.";

const TOKEN_DESC: &str = "Anyone with the token has full REST access, including original traffic and proxy credentials. Keep it private.";

const MCP_DESC: &str = "Copy the configuration or a REST example while the server is running. Both copies contain the real token.";

const PROFILE_DESC: &str = "Move settings between projects with a versioned JSON file. Review changes before applying them.";

const CLOSED_NOTE: &str = "Only the theme and shortcuts are available without an open project.";

const CONTENTS: &str = "Proxy settings, scope rules, match and replace rules, scripts and environments come from the open project. Theme and shortcut changes apply across projects.";

const SECRETS: &str = "Exports omit secret variable values, upstream passwords, client certificates and API keys. Review scripts, rules and ordinary variables before sharing a file.";

impl SettingsPage {
    pub(super) fn integrations(&self, cx: &Context<Self>) -> Div {
        let state = self.state.read(cx);
        let api = &state.integrations;
        let addr = api.addr();
        let running = addr.is_some();
        let busy = api.starting;
        let revealed = api.revealed_token.is_some();
        let copy = |what: ApiCopy, label: &'static str| {
            Button::new(label)
                .small()
                .outline()
                .label(label)
                .disabled(busy || (!running && what != ApiCopy::Token))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.state.update(cx, |s, cx| s.copy_api_text(what, cx))
                }))
        };
        let t = cx.theme();
        let code = |text: String| {
            div()
                .p_3()
                .rounded_md()
                .bg(t.muted)
                .font_family(t.mono_font_family.clone())
                .text_xs()
                .child(text)
        };
        let address = addr
            .or_else(|| {
                self.bind
                    .read(cx)
                    .value()
                    .trim()
                    .parse()
                    .ok()
                    .filter(|a: &std::net::SocketAddr| a.ip().is_loopback())
            })
            .unwrap_or_else(|| ([127, 0, 0, 1], 8090).into());
        v_flex()
            .gap_4()
            .text_sm()
            .child(
                section("Local REST API and MCP", Some(API_DESC.into()), cx)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div().w(px(208.)).child(
                                    Input::new(&self.bind).small().disabled(busy || running),
                                ),
                            )
                            .child(
                                Button::new("api-toggle")
                                    .small()
                                    .when(!running, |b| b.primary())
                                    .when(running, |b| b.danger())
                                    .label(if running {
                                        "Stop server"
                                    } else if busy {
                                        "Starting…"
                                    } else {
                                        "Start server"
                                    })
                                    .disabled(busy || !state.project_open())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let bind = this.bind.read(cx).value();
                                        this.state.update(cx, |s, cx| {
                                            if s.integrations.running.is_some() {
                                                s.stop_api(cx);
                                            } else {
                                                s.set_api_bind(&bind, cx);
                                                s.start_api(cx);
                                            }
                                        });
                                    })),
                            )
                            .child(div().flex_1())
                            .child(div().size(px(7.)).rounded_full().bg(if running {
                                t.success
                            } else {
                                t.muted_foreground
                            }))
                            .child(
                                div()
                                    .font_family(t.mono_font_family.clone())
                                    .text_xs()
                                    .child(addr.map_or_else(
                                        || "Stopped".into(),
                                        |a| format!("http://{a}"),
                                    )),
                            ),
                    )
                    .when(!state.project_open(), |d| {
                        d.child(inline_message(
                            MessageKind::Info,
                            "Open a project to start the server.",
                            cx,
                        ))
                    })
                    .children(
                        api.error
                            .clone()
                            .map(|err| inline_message(MessageKind::Error, err, cx)),
                    ),
            )
            .child(
                section("Bearer token", Some(TOKEN_DESC.into()), cx)
                    .child(code(
                        api.revealed_token
                            .clone()
                            .unwrap_or_else(|| MASKED_TOKEN.into()),
                    ))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("reveal-token")
                                    .small()
                                    .outline()
                                    .label(if revealed { "Hide" } else { "Reveal" })
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.update(cx, |s, cx| s.toggle_api_token(cx))
                                    })),
                            )
                            .child(copy(ApiCopy::Token, "Copy token"))
                            .child(
                                Button::new("rotate-token")
                                    .small()
                                    .ghost()
                                    .label("Regenerate")
                                    .disabled(busy)
                                    .tooltip("Invalidate the old token immediately")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.update(cx, |s, cx| s.regenerate_api_token(cx))
                                    })),
                            ),
                    ),
            )
            .child(
                section("MCP client configuration", Some(MCP_DESC.into()), cx)
                    .child(code(mcp_config(address, "<token>")))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(copy(ApiCopy::McpConfig, "Copy configuration"))
                            .child(copy(ApiCopy::Curl, "Copy curl example")),
                    ),
            )
    }

    pub(super) fn profiles(&self, cx: &Context<Self>) -> Div {
        let s = self.state.read(cx);
        let p = &s.profiles;
        let t = cx.theme();
        let mut content = v_flex()
            .gap_4()
            .text_sm()
            .child(
                section("Configuration profiles", Some(PROFILE_DESC.into()), cx)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("export-profile")
                                    .small()
                                    .outline()
                                    .label("Export JSON…")
                                    .disabled(p.picker_open || s.project_busy())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.update(cx, |s, cx| s.pick_profile(false, cx))
                                    })),
                            )
                            .child(
                                Button::new("import-profile")
                                    .small()
                                    .primary()
                                    .label("Import JSON…")
                                    .disabled(p.picker_open || s.project_busy())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.update(cx, |s, cx| s.pick_profile(true, cx))
                                    })),
                            ),
                    )
                    .when(!s.project_open(), |d| {
                        d.child(inline_message(MessageKind::Info, CLOSED_NOTE, cx))
                    })
                    .children(p.last_export.as_ref().map(|path| {
                        div()
                            .text_xs()
                            .text_color(t.muted_foreground)
                            .child(format!("Last export · {}", path.display()))
                    })),
            )
            .children(
                p.error
                    .clone()
                    .map(|err| inline_message(MessageKind::Error, err, cx)),
            );
        if let Some(plan) = &p.plan {
            let mut preview = section(
                "Review changes",
                Some(
                    format!(
                        "{} · Selected sections replace the current settings.",
                        plan.path.file_name().unwrap_or_default().to_string_lossy()
                    )
                    .into(),
                ),
                cx,
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("apply-import")
                            .small()
                            .primary()
                            .label(format!("Apply selected ({})", plan.include.len()))
                            .disabled(plan.include.is_empty())
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.state
                                    .update(cx, |s, cx| s.apply_profile_import(Some(w), cx))
                            })),
                    )
                    .child(
                        Button::new("cancel-import")
                            .small()
                            .outline()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.cancel_profile_import(cx))
                            })),
                    ),
            );
            for (ix, diff) in plan.diffs.iter().enumerate() {
                let part = diff.section;
                preview = preview.child(
                    v_flex()
                        .gap_1()
                        .border_t_1()
                        .border_color(t.border)
                        .pt_2()
                        .child(
                            h_flex()
                                .gap_3()
                                .child(
                                    Checkbox::new(("import-section", ix))
                                        .checked(plan.include.contains(&part))
                                        .label(part.label())
                                        .disabled(diff.blocked.is_some() || diff.unchanged())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.update(cx, |s, cx| {
                                                s.toggle_import_section(part, cx)
                                            })
                                        })),
                                )
                                .child(div().text_xs().text_color(t.muted_foreground).child(
                                    diff.blocked.clone().unwrap_or_else(|| diff.summary.clone()),
                                )),
                        )
                        .when(!diff.changes.is_empty(), |d| {
                            d.child(
                                div()
                                    .id(("changes", ix))
                                    .max_h(px(124.))
                                    .overflow_y_scroll()
                                    .pl_6()
                                    .text_xs()
                                    .font_family(t.mono_font_family.clone())
                                    .child(diff.changes.join("\n")),
                            )
                        }),
                );
            }
            content = content.child(preview);
        } else {
            content = content.child(
                section("What’s included", None, cx)
                    .child(CONTENTS)
                    .child(inline_message(MessageKind::Info, SECRETS, cx)),
            );
        }
        content
    }
}
