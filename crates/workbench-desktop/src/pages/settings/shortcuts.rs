use super::*;
use gpui_kit::component::kbd::Kbd;

impl SettingsPage {
    pub(crate) fn stop_recording(&mut self, cx: &mut Context<Self>) {
        self.recorder = None;
        self.candidate = None;
        self.recording = None;
        cx.notify();
    }

    pub(crate) fn record(&mut self, id: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_recording(cx);
        self.recording = Some(id);
        window.focus(&self.focus, cx);
        let weak = cx.weak_entity();
        self.recorder = Some(cx.intercept_keystrokes(move |ev, w, cx| {
            let _ = weak.update(cx, |this, cx| {
                if !this.focus.is_focused(w)
                    || !ev
                        .context_stack
                        .iter()
                        .any(|k| k.contains("SettingsRecorder"))
                {
                    this.stop_recording(cx);
                    return;
                }
                cx.stop_propagation();
                let key = &ev.keystroke;
                if key.key == "escape" {
                    this.stop_recording(cx);
                    return;
                }
                let m = key.modifiers;
                if !(m.platform
                    || m.control
                    || m.alt
                    || key
                        .key
                        .strip_prefix('f')
                        .is_some_and(|n| n.parse::<u8>().is_ok()))
                {
                    this.state.update(cx, |s, cx| {
                        s.toast(
                            ToastLevel::Warning,
                            "Include Command, Control or Alt, or use a function key.",
                            cx,
                        )
                    });
                    return;
                }
                this.candidate = Some(key.unparse(cx.platform_info().os));
                cx.notify();
            });
        }));
    }

    fn update_keys(
        &mut self,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut std::collections::BTreeMap<String, Vec<String>>),
    ) {
        self.state.update(cx, |s, cx| {
            edit(&mut s.settings.data.shortcuts);
            s.settings.save();
            cx.notify();
        });
        self.stop_recording(cx);
        keymap::apply_saved(cx);
    }

    pub(crate) fn confirm_key(&mut self, cx: &mut Context<Self>) {
        if let (Some(id), Some(key)) = (self.recording.clone(), self.candidate.clone()) {
            self.update_keys(cx, |keys| keymap::rebind(keys, &id, &key));
        }
    }

    pub(super) fn shortcuts(&self, cx: &Context<Self>) -> Div {
        let overrides = &self.state.read(cx).settings.data.shortcuts;
        let commands = keymap::editor_commands(cx);
        let query = self.search.read(cx).value().trim().to_lowercase();
        let muted = cx.theme().muted_foreground;
        let mut list = v_flex()
            .gap_3()
            .text_sm()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.search).small().cleanable(true)),
                    )
                    .child(
                        Button::new("reset-shortcuts")
                            .small()
                            .outline()
                            .label("Reset all")
                            .disabled(overrides.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_keys(cx, |keys| keys.clear())
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("Select a binding to record a shortcut. Press Escape to cancel."),
            );
        let mut group = "";
        for (ix, c) in commands.iter().enumerate() {
            let id = c.id.clone();
            let custom = overrides.get(id.as_ref());
            let keys = custom
                .cloned()
                .unwrap_or_else(|| c.defaults.iter().map(|k| k.to_string()).collect());
            if !format!("{} {} {}", c.label, c.group, keys.join(" "))
                .to_lowercase()
                .contains(&query)
            {
                continue;
            }
            if group != c.group {
                group = c.group;
                list = list.child(div().pt_2().font_semibold().child(group));
            }
            let active = self.recording.as_ref() == Some(&id);
            let reset = id.clone();
            let mut row = h_flex()
                .gap_2()
                .child(div().flex_1().child(c.label.clone()));
            if active {
                if let Some(key) = &self.candidate {
                    row = row.child(Kbd::label(keymap::display(key, cx))).child(
                        Button::new("save-binding")
                            .small()
                            .primary()
                            .label(
                                if keymap::conflicts(overrides, key, id.as_ref()).is_empty() {
                                    "Save"
                                } else {
                                    "Reassign"
                                },
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.confirm_key(cx))),
                    );
                } else {
                    row = row.child(div().text_color(muted).child("Press a shortcut…"));
                }
                row = row.child(
                    Button::new("cancel-binding")
                        .small()
                        .outline()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| this.stop_recording(cx))),
                );
            } else {
                row = row
                    .child(
                        Button::new(("record", ix))
                            .small()
                            .ghost()
                            .when(keys.is_empty(), |b| b.label("Record"))
                            .children(keys.iter().map(|k| Kbd::label(keymap::display(k, cx))))
                            .on_click(
                                cx.listener(move |this, _, w, cx| this.record(id.clone(), w, cx)),
                            ),
                    )
                    .child(
                        Button::new(("reset", ix))
                            .small()
                            .ghost()
                            .label("Reset")
                            .disabled(custom.is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.update_keys(cx, |keys| keymap::reset(keys, &reset))
                            })),
                    );
            }
            let mut item = v_flex()
                .pb_2()
                .gap_2()
                .border_b_1()
                .border_color(cx.theme().border)
                .child(row);
            if active && let Some(key) = &self.candidate {
                for conflict in keymap::conflicts(overrides, key, c.id.as_ref()) {
                    item = item.child(inline_message(
                        MessageKind::Warning,
                        format!(
                            "Reassigning this shortcut will remove it from “{}”.",
                            conflict.label
                        ),
                        cx,
                    ));
                }
            }
            list = list.child(item);
        }
        list.when(group.is_empty(), |d| d.child("No matching commands."))
    }
}
