//! Local JWT inspection, editing, signing (HS/RS/ES/PS and unsigned `none`),
//! and cancellable HS secret testing against a wordlist file.
//!
//! Decoding never selects a verification algorithm. Keys are kept in memory
//! only and are never written to disk.

#[path = "../state/jwt.rs"]
mod adapter;

use std::path::PathBuf;
use std::time::Duration;

use adapter::{Algorithm, Times, WordlistControl, WordlistStatus, is_symmetric};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme, ColorName, Disableable, Sizable, StyledExt, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::PageId;
use crate::state::{AppState, ToastLevel};
use crate::widgets::utility::{caption, editor, set_text, toolbar};
use crate::widgets::{MessageKind, field_label, inline_message, page_header};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| JwtPage::new(window, cx)).into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActionTab {
    Keys,
    Wordlist,
}

pub struct JwtPage {
    state: Entity<AppState>,
    pub(crate) source: Entity<EditorState>,
    pub(crate) header: Entity<EditorState>,
    pub(crate) payload: Entity<EditorState>,
    pub(crate) secret: Entity<InputState>,
    pub(crate) public_key: Entity<EditorState>,
    pub(crate) private_key: Entity<EditorState>,
    pub(crate) algorithm: Algorithm,
    pub(crate) wordlist_algorithm: Algorithm,
    pub(crate) action_tab: ActionTab,
    secret_visible: bool,
    pub(crate) edited: bool,
    syncing: bool,
    times: Option<Times>,
    unsigned: bool,
    pub(crate) status: Option<(MessageKind, String)>,
    pub(crate) wordlist_path: Option<PathBuf>,
    wordlist_picking: bool,
    wordlist_control: Option<WordlistControl>,
    pub(crate) wordlist_status: Option<WordlistStatus>,
    wordlist_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl JwtPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let source = editor("text", "Paste a compact JWT", window, cx);
        let header = editor("json", "Protected header JSON", window, cx);
        let payload = editor("json", "Claims JSON", window, cx);
        let secret = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Shared secret (in memory only)")
        });
        let public_key = editor(
            "text",
            "Paste a PEM public key (SPKI or RSA PKCS#1)",
            window,
            cx,
        );
        let private_key = editor(
            "text",
            "Paste a PEM private key (PKCS#8 or RSA PKCS#1)",
            window,
            cx,
        );

        let mut subscriptions = vec![cx.subscribe_in(
            &source,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) && !this.syncing {
                    this.inspect(window, cx);
                }
            },
        )];
        for field in [&header, &payload] {
            subscriptions.push(cx.subscribe(field, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) && !this.syncing {
                    this.edited = true;
                    cx.notify();
                }
            }));
        }
        subscriptions.push(cx.subscribe(&secret, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.reset_verification(cx);
            }
        }));
        subscriptions.push(
            cx.subscribe(&public_key, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.reset_verification(cx);
                }
            }),
        );

        Self {
            state: AppState::global(cx),
            source,
            header,
            payload,
            secret,
            public_key,
            private_key,
            algorithm: Algorithm::HS256,
            wordlist_algorithm: Algorithm::HS256,
            action_tab: ActionTab::Keys,
            secret_visible: false,
            edited: false,
            syncing: false,
            times: None,
            unsigned: false,
            status: None,
            wordlist_path: None,
            wordlist_picking: false,
            wordlist_control: None,
            wordlist_status: None,
            wordlist_task: None,
            _subscriptions: subscriptions,
        }
    }

    fn reset_verification(&mut self, cx: &mut Context<Self>) {
        if self.times.is_some() {
            self.status = Some(if self.unsigned {
                (
                    MessageKind::Warning,
                    "Unsigned token. The claims are untrusted.".into(),
                )
            } else {
                (
                    MessageKind::Info,
                    "Signature unchecked. Choose the algorithm you expect and supply its verification key.".into(),
                )
            });
        }
        cx.notify();
    }

    fn inspect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = self.source.read(cx).value();
        self.times = None;
        self.unsigned = false;
        self.edited = false;
        self.status = None;
        self.syncing = true;
        match self.state.read(cx).inspect_token(&source) {
            Ok(view) => {
                set_text(&self.header, view.header, window, cx);
                set_text(&self.payload, view.payload, window, cx);
                self.times = Some(view.times);
                self.unsigned = view.unsigned;
            }
            Err(err) => {
                set_text(&self.header, "", window, cx);
                set_text(&self.payload, "", window, cx);
                if !source.trim().is_empty() {
                    self.status = Some((MessageKind::Error, err.to_string()));
                }
            }
        }
        self.syncing = false;
        self.reset_verification(cx);
    }

    fn symmetric(&self) -> bool {
        is_symmetric(self.algorithm)
    }

    fn verify(&mut self, cx: &mut Context<Self>) {
        let key = if self.symmetric() {
            self.secret.read(cx).value()
        } else {
            self.public_key.read(cx).value()
        };
        let result = self.state.read(cx).verify_signature(
            &self.source.read(cx).value(),
            self.algorithm,
            &key,
        );
        self.status = Some(match result {
            Ok(()) => (
                MessageKind::Success,
                format!(
                    "{} signature verified. Issuer, audience and time constraints remain unchecked.",
                    self.algorithm.name()
                ),
            ),
            Err(err) => (MessageKind::Error, format!("Verification failed. {err}")),
        });
        cx.notify();
    }

    pub(crate) fn resign(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = self.source.read(cx).value().to_string();
        let header = self.header.read(cx).value().to_string();
        let payload = self.payload.read(cx).value().to_string();
        let key = if self.symmetric() {
            self.secret.read(cx).value().to_string()
        } else {
            self.private_key.read(cx).value().to_string()
        };
        let result =
            self.state
                .read(cx)
                .sign_token(&source, &header, &payload, self.algorithm, &key);
        match result {
            Ok(compact) => {
                self.syncing = true;
                set_text(&self.source, compact, window, cx);
                self.syncing = false;
                self.inspect(window, cx);
                self.status = Some((
                    MessageKind::Success,
                    format!(
                        "Signed token with {}. Key remains in memory only.",
                        self.algorithm.name()
                    ),
                ));
            }
            Err(err) => {
                self.status = Some((MessageKind::Error, format!("Signing failed. {err}")));
            }
        }
        cx.notify();
    }

    pub(crate) fn make_unsigned(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let header = self.header.read(cx).value().to_string();
        let payload = self.payload.read(cx).value().to_string();
        let result = self.state.read(cx).build_unsigned_token(&header, &payload);
        match result {
            Ok(compact) => {
                self.syncing = true;
                set_text(&self.source, compact, window, cx);
                self.syncing = false;
                self.inspect(window, cx);
                self.status = Some((
                    MessageKind::Warning,
                    "Created unsigned token (alg: none). No signature is attached.".into(),
                ));
            }
            Err(err) => {
                self.status = Some((
                    MessageKind::Error,
                    format!("Could not create unsigned token. {err}"),
                ));
            }
        }
        cx.notify();
    }

    pub(crate) fn copy_token(&mut self, cx: &mut Context<Self>) {
        let token = self.source.read(cx).value().trim().to_string();
        if token.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(token));
        self.state
            .update(cx, |s, cx| s.toast(ToastLevel::Success, "JWT copied.", cx));
    }

    fn toggle_secret_visibility(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.secret_visible = !self.secret_visible;
        let masked = !self.secret_visible;
        self.secret
            .update(cx, |input, cx| input.set_masked(masked, window, cx));
        cx.notify();
    }

    fn pick_wordlist(&mut self, cx: &mut Context<Self>) {
        if self.wordlist_picking {
            return;
        }
        self.wordlist_picking = true;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose wordlist file for HS secret test".into()),
        });
        cx.spawn(async move |this, cx| {
            let choice = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.wordlist_picking = false;
                if let Ok(Ok(Some(paths))) = choice
                    && let Some(path) = paths.into_iter().next()
                {
                    this.wordlist_path = Some(path);
                    this.wordlist_status = None;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn start_wordlist_test(&mut self, cx: &mut Context<Self>) {
        self.cancel_wordlist_test(cx);
        let Some(path) = self.wordlist_path.clone() else {
            self.wordlist_status = Some(WordlistStatus {
                error: Some("Choose a wordlist file first.".into()),
                ..Default::default()
            });
            cx.notify();
            return;
        };
        let source = self.source.read(cx).value().to_string();
        let alg = self.wordlist_algorithm;
        match self.state.read(cx).test_hs_wordlist(source, alg, path, cx) {
            Ok((control, bg_task)) => {
                self.wordlist_control = Some(control.clone());
                self.wordlist_status = Some(control.snapshot());
                self.wordlist_task = Some(cx.spawn(async move |this, cx| {
                    let poll = control.clone();
                    let this_poll = this.clone();
                    let poller = cx.spawn(async move |cx| {
                        loop {
                            cx.background_executor()
                                .timer(Duration::from_millis(80))
                                .await;
                            let snap = poll.snapshot();
                            let running = snap.running;
                            let ok = this_poll
                                .update(cx, |this, cx| {
                                    this.wordlist_status = Some(snap);
                                    cx.notify();
                                })
                                .is_ok();
                            if !running || !ok {
                                break;
                            }
                        }
                    });
                    let final_status = bg_task.await;
                    drop(poller);
                    let _ = this.update(cx, |this, cx| {
                        this.wordlist_status = Some(final_status);
                        this.wordlist_control = None;
                        cx.notify();
                    });
                }));
            }
            Err(err) => {
                self.wordlist_status = Some(WordlistStatus {
                    error: Some(err),
                    ..Default::default()
                });
            }
        }
        cx.notify();
    }

    pub(crate) fn cancel_wordlist_test(&mut self, cx: &mut Context<Self>) {
        if let Some(control) = self.wordlist_control.take() {
            control.cancel();
            let mut snap = control.snapshot();
            snap.cancelled = true;
            snap.running = false;
            self.wordlist_status = Some(snap);
        }
        self.wordlist_task = None;
        cx.notify();
    }

    fn clear_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_wordlist_test(cx);
        self.syncing = true;
        for field in [&self.source, &self.public_key, &self.private_key] {
            set_text(field, "", window, cx);
        }
        self.secret.update(cx, |s, cx| s.set_value("", window, cx));
        self.syncing = false;
        self.wordlist_status = None;
        self.inspect(window, cx);
    }

    fn render_keys_panel(&self, cx: &Context<Self>) -> Div {
        let weak = cx.weak_entity();
        let current = self.algorithm;
        let selector = Button::new("jwt-algorithm")
            .outline()
            .small()
            .label(current.name())
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, _| {
                use Algorithm::*;
                for alg in [
                    HS256, HS384, HS512, RS256, RS384, RS512, PS256, ES256, ES384,
                ] {
                    let weak = weak.clone();
                    menu = menu.item(
                        PopupMenuItem::new(alg.name())
                            .checked(alg == current)
                            .on_click(move |_, _, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.algorithm = alg;
                                    if is_symmetric(alg) {
                                        this.wordlist_algorithm = alg;
                                    }
                                    this.reset_verification(cx);
                                });
                            }),
                    );
                }
                menu
            });

        let can_sign = !self.header.read(cx).value().trim().is_empty()
            && !self.payload.read(cx).value().trim().is_empty();

        let key_inputs: AnyElement = if self.symmetric() {
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&self.secret).small()),
                )
                .child(
                    Button::new("jwt-toggle-secret")
                        .ghost()
                        .small()
                        .icon(if self.secret_visible {
                            IconName::LockOpen
                        } else {
                            IconName::Lock
                        })
                        .tooltip(if self.secret_visible {
                            "Hide secret"
                        } else {
                            "Reveal secret"
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_secret_visibility(window, cx);
                        })),
                )
                .into_any_element()
        } else {
            h_flex()
                .gap_3()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(field_label("Public key PEM (for verification)", cx))
                        .child(
                            Editor::new(&self.public_key)
                                .h(px(96.))
                                .aria_label("Public key PEM"),
                        ),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(field_label("Private key PEM (for re-signing)", cx))
                        .child(
                            Editor::new(&self.private_key)
                                .h(px(96.))
                                .aria_label("Private key PEM"),
                        ),
                )
                .into_any_element()
        };

        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(caption("Algorithm", cx))
                    .child(selector)
                    .child(div().flex_1())
                    .child(
                        Button::new("jwt-verify")
                            .small()
                            .outline()
                            .icon(IconName::ShieldCheck)
                            .label("Verify signature")
                            .disabled(self.times.is_none() || self.unsigned)
                            .on_click(cx.listener(|this, _, _, cx| this.verify(cx))),
                    )
                    .child(
                        Button::new("jwt-resign")
                            .small()
                            .primary()
                            .icon(IconName::KeyRound)
                            .label("Re-sign")
                            .disabled(!can_sign)
                            .on_click(cx.listener(|this, _, window, cx| this.resign(window, cx))),
                    )
                    .child(
                        Button::new("jwt-unsigned")
                            .small()
                            .outline()
                            .label("Unsigned (none)")
                            .disabled(!can_sign)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.make_unsigned(window, cx)),
                            ),
                    ),
            )
            .child(key_inputs)
            .child(caption(
                "Keys and secrets are held in memory only and are never written to disk.",
                cx,
            ))
    }

    fn render_wordlist_panel(&self, cx: &Context<Self>) -> Div {
        let weak = cx.weak_entity();
        let current = self.wordlist_algorithm;
        let running = self
            .wordlist_status
            .as_ref()
            .is_some_and(|status| status.running);
        let alg_selector = Button::new("jwt-wordlist-alg")
            .outline()
            .small()
            .label(current.name())
            .dropdown_caret(true)
            .disabled(running)
            .dropdown_menu(move |mut menu, _, _| {
                for alg in [Algorithm::HS256, Algorithm::HS384, Algorithm::HS512] {
                    let weak = weak.clone();
                    menu = menu.item(
                        PopupMenuItem::new(alg.name())
                            .checked(alg == current)
                            .on_click(move |_, _, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.wordlist_algorithm = alg;
                                    cx.notify();
                                });
                            }),
                    );
                }
                menu
            });

        let file_label = self
            .wordlist_path
            .as_ref()
            .map(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.display().to_string())
            })
            .unwrap_or_else(|| "No wordlist file selected".into());

        let mut panel = v_flex()
            .gap_3()
            .child(caption(
                "Test the compact token's HMAC signature against candidate secrets in a local wordlist file (one per line). Tested keys are never saved to disk.",
                cx,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(caption("HS algorithm", cx))
                    .child(alg_selector)
                    .child(
                        Button::new("jwt-pick-wordlist")
                            .outline()
                            .small()
                            .icon(IconName::FileUp)
                            .label("Choose wordlist…")
                            .disabled(running || self.wordlist_picking)
                            .on_click(cx.listener(|this, _, _, cx| this.pick_wordlist(cx))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(file_label),
                    )
                    .child(if running {
                        Button::new("jwt-wordlist-cancel")
                            .danger()
                            .small()
                            .icon(IconName::CircleStop)
                            .label("Cancel")
                            .on_click(
                                cx.listener(|this, _, _, cx| this.cancel_wordlist_test(cx)),
                            )
                    } else {
                        Button::new("jwt-wordlist-start")
                            .primary()
                            .small()
                            .icon(IconName::Play)
                            .label("Test wordlist")
                            .disabled(
                                self.times.is_none()
                                    || self.unsigned
                                    || self.wordlist_path.is_none(),
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.start_wordlist_test(cx)))
                    }),
            );

        if let Some(status) = &self.wordlist_status {
            if status.running {
                panel = panel.child(inline_message(
                    MessageKind::Info,
                    format!("Testing candidates… {} checked so far.", status.tested),
                    cx,
                ));
            } else if let Some(err) = &status.error {
                panel = panel.child(inline_message(MessageKind::Error, err.clone(), cx));
            } else if let Some(matched) = &status.matched {
                let matched_copy = matched.clone();
                let alg = self.wordlist_algorithm;
                panel = panel.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().flex_1().child(inline_message(
                            MessageKind::Success,
                            format!(
                                "Matched secret after {} candidates: \"{matched}\"",
                                status.tested
                            ),
                            cx,
                        )))
                        .child(
                            Button::new("jwt-use-matched")
                                .small()
                                .outline()
                                .label("Use secret")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.algorithm = alg;
                                    this.action_tab = ActionTab::Keys;
                                    let val = matched_copy.clone();
                                    this.secret.update(cx, |s, cx| s.set_value(val, window, cx));
                                    this.verify(cx);
                                })),
                        ),
                );
            } else if status.cancelled {
                panel = panel.child(inline_message(
                    MessageKind::Warning,
                    format!(
                        "Wordlist test cancelled after {} candidates.",
                        status.tested
                    ),
                    cx,
                ));
            } else {
                panel = panel.child(inline_message(
                    MessageKind::Info,
                    format!(
                        "No matching secret found across {} candidates.",
                        status.tested
                    ),
                    cx,
                ));
            }
        }
        panel
    }

    #[cfg(test)]
    pub(crate) fn example(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        set_text(
            &self.source,
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyfQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
            window,
            cx,
        );
        self.inspect(window, cx);
        self.secret
            .update(cx, |s, cx| s.set_value("your-256-bit-secret", window, cx));
        self.verify(cx);
    }
}

impl Render for JwtPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = PageId::Jwt.meta();
        let has_token = !self.source.read(cx).value().trim().is_empty();
        let panel = |title: &'static str, field: &Entity<EditorState>| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().text_sm().font_semibold().child(title))
                        .child(caption("Editable JSON", cx)),
                )
                .child(Editor::new(field).h(px(210.)).aria_label(title))
        };

        let action_tabs = TabBar::new("jwt-action-tabs")
            .underline()
            .small()
            .selected_index(usize::from(self.action_tab == ActionTab::Wordlist))
            .child(Tab::new().label("Verify & Sign"))
            .child(Tab::new().label("HS Secret Wordlist Test"))
            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                this.action_tab = if *ix == 1 {
                    ActionTab::Wordlist
                } else {
                    ActionTab::Keys
                };
                cx.notify();
            }));

        v_flex()
            .size_full()
            .child(
                page_header(meta.icon, meta.title, meta.summary, cx)
                    .child(
                        Button::new("jwt-copy")
                            .small()
                            .outline()
                            .icon(IconName::Copy)
                            .label("Copy token")
                            .disabled(!has_token)
                            .on_click(cx.listener(|this, _, _, cx| this.copy_token(cx))),
                    )
                    .child(
                        Button::new("jwt-clear")
                            .small()
                            .outline()
                            .label("Clear")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.clear_all(window, cx);
                            })),
                    ),
            )
            .child(
                v_flex()
                    .id("jwt-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        v_flex()
                            .flex_shrink_0()
                            .p_4()
                            .gap_3()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(div().text_sm().font_semibold().child("Compact token"))
                                    .when(self.unsigned && self.times.is_some(), |r| {
                                        r.child(
                                            Tag::color(ColorName::Amber)
                                                .xsmall()
                                                .child("Unsigned (none)"),
                                        )
                                    })
                                    .when(self.edited, |r| {
                                        r.child(
                                            Tag::color(ColorName::Sky)
                                                .xsmall()
                                                .child("Edited — re-sign to apply"),
                                        )
                                    }),
                            )
                            .child(
                                Editor::new(&self.source)
                                    .h(px(88.))
                                    .aria_label("Compact token"),
                            )
                            .child(
                                h_flex()
                                    .gap_4()
                                    .child(panel("Protected header", &self.header))
                                    .child(panel("Payload (claims)", &self.payload)),
                            )
                            .when_some(self.times.as_ref(), |this, t| {
                                this.child(
                                    h_flex().gap_4().flex_wrap().children(
                                        [
                                            ("Issued", &t.iat),
                                            ("Valid from", &t.nbf),
                                            ("Expires", &t.exp),
                                        ]
                                        .into_iter()
                                        .map(
                                            |(name, value)| {
                                                h_flex().gap_2().child(caption(name, cx)).child(
                                                    div()
                                                        .font_family(
                                                            cx.theme().mono_font_family.clone(),
                                                        )
                                                        .text_xs()
                                                        .child(
                                                            value
                                                                .as_deref()
                                                                .unwrap_or("—")
                                                                .to_owned(),
                                                        ),
                                                )
                                            },
                                        ),
                                    ),
                                )
                            })
                            .child(
                                v_flex()
                                    .gap_3()
                                    .p_4()
                                    .rounded_lg()
                                    .border_1()
                                    .border_color(cx.theme().border)
                                    .child(toolbar(cx).px_0().pt_0().pb_1().child(action_tabs))
                                    .child(match self.action_tab {
                                        ActionTab::Keys => self.render_keys_panel(cx),
                                        ActionTab::Wordlist => self.render_wordlist_panel(cx),
                                    }),
                            )
                            .when_some(self.status.clone(), |this, (kind, msg)| {
                                this.child(inline_message(kind, msg, cx))
                            }),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Algorithm, JwtPage, MessageKind, PageId, set_text};
    use gpui_kit::{AppContext, TestAppContext};

    #[gpui_kit::test]
    async fn signature_verification_pins_algorithm(cx: &mut TestAppContext) {
        let (win, page) = crate::widgets::utility::test_page::<JwtPage>(PageId::Jwt, cx);
        cx.update_window(win, |_, window, cx| {
            page.update(cx, |p, cx| {
                p.example(window, cx);
                assert_eq!(p.status.as_ref().unwrap().0, MessageKind::Success);
                assert_eq!(
                    p.times.as_ref().unwrap().iat.as_deref(),
                    Some("2018-01-18T01:30:22Z")
                );
                p.algorithm = Algorithm::HS512;
                p.reset_verification(cx);
                assert_eq!(p.status.as_ref().unwrap().0, MessageKind::Info);
                p.verify(cx);
                assert_eq!(p.status.as_ref().unwrap().0, MessageKind::Error);
                set_text(&p.source, "malformed", window, cx);
                p.inspect(window, cx);
                assert!(p.payload.read(cx).value().is_empty());
                assert!(p.times.is_none());
            })
        })
        .unwrap();
    }

    #[gpui_kit::test]
    async fn edit_resign_unsigned_and_wordlist_test(cx: &mut TestAppContext) {
        let (win, page) = crate::widgets::utility::test_page::<JwtPage>(PageId::Jwt, cx);
        let dir = std::env::temp_dir().join(format!("merryn-jwt-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wl = dir.join("secrets.txt");
        std::fs::write(&wl, "wrong1\nwrong2\nmy-local-secret\nwrong3\n").unwrap();

        cx.update_window(win, |_, window, cx| {
            page.update(cx, |p, cx| {
                p.example(window, cx);
                // Edit claim and re-sign with HS256 using a new secret.
                set_text(
                    &p.payload,
                    r#"{"sub":"42","role":"admin","iat":1700000000}"#,
                    window,
                    cx,
                );
                p.secret
                    .update(cx, |s, cx| s.set_value("my-local-secret", window, cx));
                p.algorithm = Algorithm::HS256;
                p.resign(window, cx);
                assert_eq!(p.status.as_ref().unwrap().0, MessageKind::Success);
                assert!(!p.unsigned);
                p.verify(cx);
                assert_eq!(p.status.as_ref().unwrap().0, MessageKind::Success);

                // Start wordlist test and find the secret.
                p.wordlist_path = Some(wl.clone());
                p.wordlist_algorithm = Algorithm::HS256;
                p.start_wordlist_test(cx);
            })
        })
        .unwrap();
        cx.run_until_parked();

        // Wait briefly for the background executor task.
        for _ in 0..50 {
            cx.run_until_parked();
            let done = page.read_with(cx, |p, _| {
                p.wordlist_status.as_ref().is_some_and(|s| !s.running)
            });
            if done {
                break;
            }
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(20));
        }

        cx.update_window(win, |_, window, cx| {
            page.update(cx, |p, cx| {
                let st = p.wordlist_status.as_ref().unwrap();
                assert_eq!(st.matched.as_deref(), Some("my-local-secret"));
                assert_eq!(st.tested, 3);

                // Create an unsigned `none` token.
                p.make_unsigned(window, cx);
                assert!(p.unsigned);
                assert!(p.source.read(cx).value().ends_with('.'));
                assert!(p.header.read(cx).value().contains("\"alg\": \"none\""));

                // Copy token works without panicking.
                p.copy_token(cx);
            })
        })
        .unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    async fn asymmetric_pem_resign_for_rs256_and_ps256(cx: &mut TestAppContext) {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD;
        let (win, page) = crate::widgets::utility::test_page::<JwtPage>(PageId::Jwt, cx);
        let der = include_bytes!("../../../workbench-core/src/tools/jwt/test-rsa.pk8");
        let b64 = STANDARD.encode(der);
        let mut pem = String::from("-----BEGIN PRIVATE KEY-----\n");
        for chunk in b64.as_bytes().chunks(64) {
            pem.push_str(std::str::from_utf8(chunk).unwrap());
            pem.push('\n');
        }
        pem.push_str("-----END PRIVATE KEY-----\n");

        cx.update_window(win, |_, window, cx| {
            page.update(cx, |p, cx| {
                p.example(window, cx);
                set_text(&p.private_key, pem, window, cx);
                for alg in [Algorithm::RS256, Algorithm::PS256] {
                    p.algorithm = alg;
                    p.resign(window, cx);
                    assert_eq!(p.status.as_ref().unwrap().0, MessageKind::Success);
                    assert!(
                        p.header
                            .read(cx)
                            .value()
                            .contains(&format!("\"alg\": \"{}\"", alg.name()))
                    );
                }
            })
        })
        .unwrap();
    }
}
