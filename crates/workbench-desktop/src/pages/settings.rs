//! Preferences shared by all projects and controls for the open project's API.
mod shortcuts;
mod transfer;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::description_list::DescriptionList;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme, Disableable, Sizable, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::PageId;
use crate::settings::{Settings, ThemePreference};
use crate::shell::{keymap, theme};
use crate::state::{AppState, ToastLevel};
use crate::widgets::{MessageKind, inline_message, page_header, section};

pub fn build(_: PageId, w: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| SettingsPage::new(w, cx)).into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingsTab {
    Appearance,
    Shortcuts,
    Integrations,
    Profiles,
}
const TABS: [(SettingsTab, &str); 4] = [
    (SettingsTab::Appearance, "Appearance"),
    (SettingsTab::Shortcuts, "Shortcuts"),
    (SettingsTab::Integrations, "Integrations"),
    (SettingsTab::Profiles, "Profiles"),
];

pub struct SettingsPage {
    state: Entity<AppState>,
    pub(crate) tab: SettingsTab,
    accent: Entity<InputState>,
    saved_accent: Option<String>,
    pub(crate) bind: Entity<InputState>,
    search: Entity<InputState>,
    pub(crate) recording: Option<SharedString>,
    pub(crate) candidate: Option<String>,
    recorder: Option<Subscription>,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}
impl SettingsPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let saved_accent = state.read(cx).settings.data.accent.clone();
        let bind = state.read(cx).settings.data.api.bind.clone();
        let bind = cx.new(|cx| InputState::new(window, cx).default_value(bind));
        let accent = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(saved_accent.clone().unwrap_or_default())
                .placeholder("#RRGGBB")
        });
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Find a command…"));
        Self {
            _subscriptions: vec![
                cx.observe_in(&state, window, |this: &mut Self, s, w, cx| {
                    let color = s.read(cx).settings.data.accent.clone();
                    if color != this.saved_accent {
                        this.saved_accent = color.clone();
                        this.accent
                            .update(cx, |i, cx| i.set_value(color.unwrap_or_default(), w, cx));
                    }
                    cx.notify()
                }),
                cx.subscribe_in(&accent, window, |this, _, e: &InputEvent, w, cx| {
                    if matches!(e, InputEvent::PressEnter { .. }) {
                        this.apply_accent(w, cx)
                    }
                }),
                cx.subscribe(&bind, |_, _, _: &InputEvent, cx| cx.notify()),
                cx.subscribe(&search, |_, _, _: &InputEvent, cx| cx.notify()),
            ],
            state,
            tab: SettingsTab::Appearance,
            accent,
            saved_accent,
            bind,
            search,
            recording: None,
            candidate: None,
            recorder: None,
            focus: cx.focus_handle(),
        }
    }

    fn apply_accent(&self, w: &mut Window, cx: &mut Context<Self>) {
        let input = self.accent.read(cx).value();
        if let Some(color) = theme::parse_accent(&input) {
            theme::edit(Some(w), cx, |data| data.accent = Some(color));
        } else {
            self.state.update(cx, |s, cx| {
                s.toast(
                    ToastLevel::Warning,
                    "Enter a hex color such as #268bd2.",
                    cx,
                )
            });
        }
    }

    fn appearance(&self, cx: &Context<Self>) -> Div {
        let data = &self.state.read(cx).settings.data;
        let mode = data.theme;
        let family = theme::family(&data.theme_family).id;
        let settings_path = Settings::default_path()
            .map(|p| {
                dirs::home_dir()
                    .and_then(|home| {
                        p.strip_prefix(home)
                            .ok()
                            .map(|rel| format!("~/{}", rel.display()))
                    })
                    .unwrap_or_else(|| p.display().to_string())
            })
            .unwrap_or_else(|| "Unavailable".into());
        let row = |label: &'static str| h_flex().gap_2().child(div().w(px(118.)).child(label));
        let button = |label: &'static str, selected: bool| {
            Button::new(label)
                .small()
                .label(label)
                .when(selected, |b| b.primary())
                .when(!selected, |b| b.outline())
        };
        v_flex()
            .gap_4()
            .text_sm()
            .child(
                section(
                    "Theme",
                    Some(
                        "Changes apply to all projects and are remembered between launches.".into(),
                    ),
                    cx,
                )
                .child(
                    row("Appearance").children(
                        [
                            ("Light", ThemePreference::Light),
                            ("Dark", ThemePreference::Dark),
                            ("System", ThemePreference::System),
                        ]
                        .into_iter()
                        .map(|(label, p)| {
                            button(label, p == mode)
                                .on_click(move |_, w, cx| theme::set(p, Some(w), cx))
                        }),
                    ),
                )
                .child(row("Palette").children(theme::FAMILIES.iter().map(|f| {
                    button(f.label, f.id == family).on_click(move |_, w, cx| {
                        theme::edit(Some(w), cx, |d| d.theme_family = f.id.into())
                    })
                })))
                .child(
                    row("Accent color").children(theme::ACCENTS.iter().map(|&(name, color)| {
                        let selected = data.accent.as_deref() == Some(color);
                        Button::new(name)
                            .small()
                            .tooltip(name)
                            .when(selected, |b| b.outline())
                            .when(!selected, |b| b.ghost())
                            .child(
                                div()
                                    .size(px(17.))
                                    .rounded_full()
                                    .bg(rgb(u32::from_str_radix(&color[1..], 16).unwrap())),
                            )
                            .on_click(move |_, w, cx| {
                                theme::edit(Some(w), cx, |d| d.accent = Some(color.into()))
                            })
                    })),
                )
                .child(
                    row("Custom color")
                        .child(div().w(px(124.)).child(Input::new(&self.accent).small()))
                        .child(
                            Button::new("apply-accent")
                                .small()
                                .outline()
                                .label("Apply")
                                .on_click(cx.listener(|this, _, w, cx| this.apply_accent(w, cx))),
                        )
                        .child(
                            Button::new("reset-accent")
                                .small()
                                .ghost()
                                .label("Use palette color")
                                .on_click(cx.listener(|this, _, w, cx| {
                                    this.accent.update(cx, |i, cx| i.set_value("", w, cx));
                                    theme::edit(Some(w), cx, |d| d.accent = None);
                                })),
                        ),
                ),
            )
            .child(
                section("Navigation", None, cx).child(
                    Switch::new("sidebar-collapsed")
                        .checked(data.sidebar_collapsed)
                        .label("Collapse the sidebar to icons")
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.state.update(cx, |s, cx| {
                                s.settings.data.sidebar_collapsed = *checked;
                                s.settings.save();
                                cx.notify()
                            });
                        })),
                ),
            )
            .child(
                section("About", None, cx).child(
                    DescriptionList::new()
                        .columns(1)
                        .label_width(px(140.))
                        .item("Application", workbench_core::APP_TITLE, 1)
                        .item("Version", env!("CARGO_PKG_VERSION"), 1)
                        .item(
                            "Project format",
                            format!("v{}", workbench_core::PROJECT_FORMAT_VERSION),
                            1,
                        )
                        .item("Settings file", settings_path, 1),
                ),
            )
    }
}

impl Render for SettingsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = PageId::Settings.meta();
        let content = match self.tab {
            SettingsTab::Appearance => self.appearance(cx),
            SettingsTab::Shortcuts => self.shortcuts(cx),
            SettingsTab::Integrations => self.integrations(cx),
            SettingsTab::Profiles => self.profiles(cx),
        };
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .key_context("SettingsRecorder")
            .child(page_header(meta.icon, meta.title, meta.summary, cx))
            .child(
                div()
                    .px_5()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        TabBar::new("settings-tabs")
                            .underline()
                            .selected_index(self.tab as usize)
                            .children(TABS.map(|(_, label)| Tab::new().label(label)))
                            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                                this.tab = TABS[*ix].0;
                                this.stop_recording(cx);
                                this.state
                                    .update(cx, |s, _| s.integrations.revealed_token = None);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id(("settings-scroll", self.tab as usize))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(px(840.))
                            .p_5()
                            .gap_4()
                            .child(content),
                    ),
            )
    }
}
