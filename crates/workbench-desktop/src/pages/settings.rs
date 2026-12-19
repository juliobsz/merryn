//! Settings: appearance and about.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::description_list::DescriptionList;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::PageId;
use crate::settings::{Settings, ThemePreference};
use crate::shell::theme;
use crate::state::AppState;
use crate::widgets::{page_header, section};

pub fn build(_: PageId, _: &mut Window, cx: &mut App) -> AnyView {
    cx.new(SettingsPage::new).into()
}

pub struct SettingsPage {
    state: Entity<AppState>,
    _observe: Subscription,
}

impl SettingsPage {
    fn new(cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        Self {
            _observe: cx.observe(&state, |_, _, cx| cx.notify()),
            state,
        }
    }
}

impl Render for SettingsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = PageId::Settings.meta();
        let state = self.state.read(cx);
        let pref = state.settings.data.theme;
        let collapsed = state.settings.data.sidebar_collapsed;
        let settings_path = Settings::default_path()
            .map(|p| {
                match dirs::home_dir()
                    .and_then(|home| p.strip_prefix(home).ok().map(|r| r.to_path_buf()))
                {
                    Some(rel) => format!("~/{}", rel.display()),
                    None => p.display().to_string(),
                }
            })
            .unwrap_or_else(|| "unavailable".into());
        let muted_fg = cx.theme().muted_foreground;

        let theme_button = |id: &'static str, label: &'static str, value: ThemePreference| {
            Button::new(id)
                .small()
                .label(label)
                .when(pref == value, |b| b.primary())
                .when(pref != value, |b| b.outline())
                .on_click(move |_, window, cx| theme::set(value, Some(window), cx))
        };

        let appearance = section(
            "Appearance",
            Some("The theme applies to every page and is remembered between launches.".into()),
            cx,
        )
        .child(
            h_flex()
                .gap_2()
                .child(theme_button("theme-dark", "Dark", ThemePreference::Dark))
                .child(theme_button("theme-light", "Light", ThemePreference::Light)),
        )
        .child(
            Switch::new("sidebar-collapsed")
                .checked(collapsed)
                .label("Collapse the sidebar to icons")
                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                    let checked = *checked;
                    this.state.update(cx, |state, cx| {
                        state.settings.data.sidebar_collapsed = checked;
                        state.settings.save();
                        cx.notify();
                    });
                })),
        );

        let about = section("About", None, cx).child(
            div().text_sm().child(
                DescriptionList::new()
                    .columns(1)
                    .label_width(px(160.))
                    .item("Application", workbench_core::APP_TITLE, 1)
                    .item("Version", env!("CARGO_PKG_VERSION"), 1)
                    .item(
                        "Project format",
                        format!("v{}", workbench_core::PROJECT_FORMAT_VERSION),
                        1,
                    )
                    .item("Settings file", settings_path, 1),
            ),
        );

        let shortcuts = section("Keyboard shortcuts", None, cx).child(
            v_flex().gap_1().text_sm().children(
                [
                    ("Command palette", "⌘K / Ctrl+K"),
                    ("New project", "⌘N / Ctrl+N"),
                    ("Open project", "⌘O / Ctrl+O"),
                    ("Start or stop the proxy", "⌘⇧C / Ctrl+Shift+C"),
                    ("Toggle sidebar", "⌘B / Ctrl+B"),
                    ("Overview · History · Proxy", "⌘1 · ⌘2 · ⌘3"),
                    ("Mark selected exchange for export", "Space (in history)"),
                ]
                .into_iter()
                .map(|(what, keys)| {
                    h_flex()
                        .justify_between()
                        .child(what)
                        .child(div().text_color(muted_fg).text_xs().child(keys))
                }),
            ),
        );

        v_flex()
            .size_full()
            .child(page_header(meta.icon, meta.title, meta.summary, cx))
            .child(
                div()
                    .id("settings-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(
                        v_flex()
                            .max_w(px(760.))
                            .p_5()
                            .gap_4()
                            .child(appearance)
                            .child(shortcuts)
                            .child(about),
                    ),
            )
    }
}
