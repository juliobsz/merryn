//! Proxy: the capture listener, selected-host HTTPS inspection and the
//! project's local CA certificate.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::description_list::DescriptionList;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, Sizable, StyledExt, WindowExt, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::{ListenerState, TrustStatus};

use super::PageId;
use crate::state::AppState;
use crate::state::inspect::indicator_text;
use crate::widgets::{
    MessageKind, field_label, format_datetime, inline_message, page_header, section,
};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| ProxyPage::new(window, cx)).into()
}

pub struct ProxyPage {
    state: Entity<AppState>,
    pub(crate) listen: Entity<InputState>,
    host: Entity<InputState>,
    upstream: Entity<InputState>,
    roots: Entity<InputState>,
    /// Listen address last pushed into or taken from the field.
    listen_seen: String,
    _subscriptions: Vec<Subscription>,
}

impl ProxyPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let initial = state.read(cx).listener_addr_input.clone();
        let initial_seen = initial.clone();
        let form = state.read(cx).inspect_form.clone();
        let listen = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("127.0.0.1:8080")
                .default_value(initial)
        });
        let host = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::state::inspect::HOST_PLACEHOLDER)
                .default_value(form.host)
        });
        let upstream = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::state::inspect::UPSTREAM_PLACEHOLDER)
                .default_value(form.upstream)
        });
        let roots = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::state::inspect::ROOTS_PLACEHOLDER)
                .default_value(form.roots)
        });
        let mut subscriptions = vec![cx.observe(&state, |_, _, cx| cx.notify())];
        subscriptions.push(cx.subscribe(
            &listen,
            |this, input, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    let value = input.read(cx).value().to_string();
                    this.listen_seen = value.clone();
                    this.state.update(cx, |s, cx| {
                        if s.inspect_editable() {
                            s.listener_addr_input = value;
                            cx.notify();
                        }
                    });
                }
                InputEvent::PressEnter { .. } => {
                    this.state.update(cx, |s, cx| s.toggle_capture(cx));
                }
                _ => {}
            },
        ));
        for (input, field) in [(&host, 0usize), (&upstream, 1), (&roots, 2)] {
            subscriptions.push(
                cx.subscribe(input, move |this, input, event: &InputEvent, cx| {
                    if let InputEvent::Change = event {
                        let value = input.read(cx).value().to_string();
                        this.state.update(cx, |s, cx| {
                            if s.inspect_editable() {
                                let form = &mut s.inspect_form;
                                match field {
                                    0 => form.host = value,
                                    1 => form.upstream = value,
                                    _ => form.roots = value,
                                }
                                s.inspect_error = None;
                                cx.notify();
                            }
                        });
                    }
                }),
            );
        }
        Self {
            state,
            listen,
            host,
            upstream,
            roots,
            listen_seen: initial_seen,
            _subscriptions: subscriptions,
        }
    }

    /// Shows the address the listener actually bound (e.g. after port 0).
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let addr = self.state.read(cx).listener_addr_input.clone();
        if addr != self.listen_seen {
            self.listen_seen = addr.clone();
            if self.listen.read(cx).value().as_ref() != addr {
                self.listen
                    .update(cx, |input, cx| input.set_value(addr, window, cx));
            }
        }
    }

    fn confirm_regenerate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, |s, cx| s.request_regenerate_ca(cx));
        if !self.state.read(cx).trust_confirm_regen {
            return;
        }
        let state = self.state.clone();
        let cancel_state = self.state.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let state = state.clone();
            let cancel_state = cancel_state.clone();
            alert
                .title("Regenerate the project CA?")
                .description(
                    "Browsers that trust the current certificate will reject inspected HTTPS until you install the new one. The previous key stays in the OS credential store.",
                )
                .show_cancel(true)
                .ok_text("Regenerate")
                .ok_variant(gpui_kit::component::button::ButtonVariant::Danger)
                .cancel_text("Cancel")
                .on_ok(move |_, _, cx| {
                    state.update(cx, |s, cx| s.confirm_regenerate_ca(cx));
                    true
                })
                .on_cancel(move |_, _, cx| {
                    cancel_state.update(cx, |s, cx| s.cancel_regenerate_ca(cx));
                    true
                })
        });
    }

    fn render_listener(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let snapshot = state.snapshot();
        let open = state.project_open();
        let listener = snapshot.listener.clone();
        let running = matches!(
            listener,
            ListenerState::Listening { .. } | ListenerState::Failed { .. }
        );
        let busy = listener.is_transitioning() || state.inspect_resolving;
        let editable = state.inspect_editable() && open;
        let error = snapshot.listener_error.clone();
        let theme = cx.theme();
        let dot = match listener {
            ListenerState::Listening { .. } => theme.success,
            ListenerState::Failed { .. } => theme.danger,
            ListenerState::Starting { .. } | ListenerState::Stopping { .. } => theme.warning,
            ListenerState::Stopped => theme.muted_foreground,
        };
        section(
            "Listener",
            Some("An explicit HTTP/1.1 proxy on a loopback address. Point a browser or client at it.".into()),
            cx,
        )
        .child(
            h_flex()
                .items_end()
                .gap_3()
                .child(
                    v_flex()
                        .gap_1()
                        .w(px(260.))
                        .child(field_label("Listen address", cx))
                        .child(Input::new(&self.listen).small().disabled(!editable)),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .flex_1()
                        .child(field_label("Status", cx))
                        .child(
                            h_flex()
                                .h_7()
                                .gap_2()
                                .text_sm()
                                .child(div().size(px(8.)).rounded_full().bg(dot))
                                .child(listener.label()),
                        ),
                )
                .child(
                    Button::new("listener-toggle")
                        .when(running, |b| b.danger())
                        .when(!running, |b| b.primary())
                        .icon(Icon::new(if running {
                            gpui_kit::assets::IconName::CircleStop
                        } else {
                            gpui_kit::assets::IconName::Play
                        }))
                        .label(if running { "Stop proxy" } else { "Start proxy" })
                        .loading(busy)
                        .disabled(!open || busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.toggle_capture(cx));
                        })),
                ),
        )
        .when(!open, |this| {
            this.child(inline_message(
                MessageKind::Info,
                "Open a project first: captured traffic is stored in the open project.",
                cx,
            ))
        })
        .when_some(error, |this, error| {
            this.child(inline_message(MessageKind::Error, error, cx))
        })
    }

    fn render_inspection(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let editable = state.inspect_editable() && state.project_open();
        let hosts = state.core.inspected_hosts();
        let listening = state.snapshot().listener.is_listening();
        let indicator = indicator_text(&hosts, state.inspect_selected.as_ref());
        let error = state.inspect_error.clone();
        let field = |label: &'static str, input: &Entity<InputState>, cx: &App| {
            v_flex()
                .gap_1()
                .flex_1()
                .min_w_0()
                .child(field_label(label, cx))
                .child(Input::new(input).small().disabled(!editable))
        };
        section(
            "HTTPS inspection",
            Some("HTTPS tunnels pass through opaquely unless you select one host here before starting. The proxy decrypts it with the project CA and verifies the origin against the root you give.".into()),
            cx,
        )
        .child(
            h_flex()
                .gap_3()
                .child(field("Inspect host", &self.host, cx))
                .child(field("Local origin", &self.upstream, cx))
                .child(field("Origin root CA (PEM path)", &self.roots, cx)),
        )
        .child(inline_message(
            if listening && !hosts.is_empty() {
                MessageKind::Success
            } else {
                MessageKind::Info
            },
            indicator,
            cx,
        ))
        .when_some(error, |this, error| {
            this.child(inline_message(MessageKind::Error, error, cx))
        })
    }

    fn render_ca(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let snapshot = state.snapshot();
        let trust = snapshot.trust.clone();
        let busy = snapshot.trust_busy;
        let error = snapshot.trust_error.clone();
        let open = state.project_open();
        let identity = trust.identity().cloned();
        let theme = cx.theme();
        let (badge_bg, badge_fg) = match &trust {
            TrustStatus::Ready { .. } => (theme.success.opacity(0.15), theme.success),
            t if t.needs_attention() => (theme.warning.opacity(0.15), theme.warning),
            _ => (theme.muted, theme.muted_foreground),
        };
        let mono = theme.mono_font_family.clone();
        let fg = theme.foreground;
        let mut card = section(
            "CA certificate",
            Some("The project's local certificate authority signs leaf certificates for inspected hosts. Its private key stays in the OS credential store.".into()),
            cx,
        )
        .child(
            h_flex()
                .gap_3()
                .child(
                    div()
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .text_xs()
                        .font_medium()
                        .bg(badge_bg)
                        .text_color(badge_fg)
                        .child(trust.badge_label()),
                )
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(trust.detail_message()),
                ),
        );
        if let Some(identity) = &identity {
            card = card.child(
                div().text_sm().child(
                    DescriptionList::new()
                        .columns(1)
                        .label_width(px(140.))
                        .item("Subject", identity.subject_cn.clone(), 1)
                        .item("Generation", format!("#{}", identity.generation), 1)
                        .item(
                            "SHA-256",
                            div()
                                .font_family(mono)
                                .text_xs()
                                .text_color(fg)
                                .child(identity.formatted_fingerprint.clone())
                                .into_any_element(),
                            1,
                        )
                        .item(
                            "Valid",
                            format!(
                                "{} → {}",
                                format_datetime(identity.not_before_ms),
                                format_datetime(identity.not_after_ms)
                            ),
                            1,
                        ),
                ),
            );
        }
        card.when_some(error, |this, error| {
            this.child(inline_message(MessageKind::Error, error, cx))
        })
        .child(
            h_flex()
                .gap_2()
                .when(identity.is_none(), |this| {
                    this.child(
                        Button::new("ca-create")
                            .primary()
                            .small()
                            .label("Create CA")
                            .loading(busy)
                            .disabled(!open || busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.create_project_ca(cx));
                            })),
                    )
                })
                .when(identity.is_some(), |this| {
                    this.child(
                        Button::new("ca-export")
                            .primary()
                            .small()
                            .icon(Icon::new(gpui_kit::assets::IconName::FileDown))
                            .label("Export certificate…")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.prompt_export_ca_cert(cx));
                            })),
                    )
                    .child(
                        Button::new("ca-copy")
                            .outline()
                            .small()
                            .icon(Icon::new(gpui_kit::assets::IconName::Copy))
                            .label("Copy fingerprint")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.copy_ca_fingerprint(cx));
                            })),
                    )
                    .child(
                        Button::new("ca-regenerate")
                            .outline()
                            .small()
                            .icon(Icon::new(gpui_kit::assets::IconName::RefreshCw))
                            .label("Regenerate…")
                            .loading(busy)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm_regenerate(window, cx)
                            })),
                    )
                })
                .child(
                    Button::new("ca-refresh")
                        .ghost()
                        .small()
                        .label("Check trust status")
                        .disabled(!open || busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.refresh_trust_status(cx));
                        })),
                ),
        )
    }
}

impl Render for ProxyPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        let meta = PageId::Proxy.meta();
        v_flex()
            .size_full()
            .child(page_header(meta.icon, meta.title, meta.summary, cx))
            .child(
                div().id("proxy-scroll").flex_1().overflow_y_scroll().child(
                    v_flex()
                        .max_w(px(980.))
                        .p_5()
                        .gap_4()
                        .child(self.render_listener(cx))
                        .child(self.render_inspection(cx))
                        .child(self.render_ca(cx)),
                ),
            )
    }
}
