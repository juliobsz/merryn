//! The application shell: sidebar navigation, top bar, the active page,
//! status bar, command palette and toasts.
//!
//! [`Shell`] is the window's root view. It owns no tool state; it shows the
//! page chosen in the sidebar or palette, building each page the first time
//! it is shown and keeping it afterwards.

pub mod keymap;
pub mod palette;
mod sidebar;
mod status_bar;
pub mod theme;
mod top_bar;

use std::collections::HashMap;

use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ActiveTheme, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::pages::{PageId, history};
use crate::state::{AppEvent, AppState, ToastLevel};

actions!(
    workbench,
    [
        OpenPalette,
        ToggleTheme,
        ToggleSidebar,
        NewProject,
        OpenProject,
        CloseProject,
        BackUpProject,
        RestoreBackup,
        ToggleCapture,
        GoToHistory,
        GoToProxy,
        GoToDashboard,
        Quit,
        Hide,
        HideOthers,
        ShowAll,
    ]
);

/// `secondary!("k")` is `cmd-k` on macOS and `ctrl-k` elsewhere.
#[macro_export]
macro_rules! secondary {
    ($key:literal) => {
        if cfg!(target_os = "macos") {
            concat!("cmd-", $key)
        } else {
            concat!("ctrl-", $key)
        }
    };
}

/// Window-wide shortcuts: the palette commands' defaults with the saved
/// overrides (see [`keymap`]). `secondary` is Cmd on macOS and Ctrl elsewhere.
pub fn bind_keys(overrides: &std::collections::BTreeMap<String, Vec<String>>, cx: &mut App) {
    crate::pages::history::bind_keys(cx);
    keymap::apply(overrides, cx);
}

/// The application menu and its standard shortcuts. On macOS this is the
/// bold "Merryn" menu next to the Apple menu. Quit goes through the same
/// path as closing the window, so the open project is closed cleanly first.
pub fn install_app_menu(cx: &mut App) {
    cx.on_action(|_: &Quit, cx: &mut App| {
        let state = AppState::global(cx);
        if state.update(cx, |state, cx| state.request_quit(cx)) {
            cx.quit();
        }
    });
    cx.on_action(|_: &Hide, cx: &mut App| cx.hide());
    cx.on_action(|_: &HideOthers, cx: &mut App| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx: &mut App| cx.unhide_other_apps());
    cx.bind_keys([
        KeyBinding::new(secondary!("q"), Quit, None),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-h", Hide, None),
        #[cfg(target_os = "macos")]
        KeyBinding::new("alt-cmd-h", HideOthers, None),
    ]);
    cx.set_menus([Menu::new(workbench_core::APP_TITLE).items([
        MenuItem::action(format!("Hide {}", workbench_core::APP_TITLE), Hide),
        MenuItem::action("Hide Others", HideOthers),
        MenuItem::action("Show All", ShowAll),
        MenuItem::separator(),
        MenuItem::action(format!("Quit {}", workbench_core::APP_TITLE), Quit),
    ])]);
}

/// The window's root view.
pub struct Shell {
    pub(crate) state: Entity<AppState>,
    pub(crate) active: PageId,
    pages: HashMap<PageId, AnyView>,
    focus: FocusHandle,
    /// Smoke run started after the first painted frame.
    smoke: Option<crate::smoke::SmokePlan>,
    _subscriptions: Vec<Subscription>,
}

impl Shell {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let subscriptions = vec![
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.subscribe_in(&state, window, |this, _, event, window, cx| match event {
                AppEvent::Toast(level, message) => {
                    let note = match level {
                        ToastLevel::Info => Notification::info(message.clone()),
                        ToastLevel::Success => Notification::success(message.clone()),
                        ToastLevel::Warning => Notification::warning(message.clone()),
                        ToastLevel::Error => Notification::error(message.clone()),
                    };
                    window.push_notification(note, cx);
                }
                AppEvent::Navigate(page) => this.show(*page, window, cx),
            }),
            cx.observe_window_appearance(window, |_, window, cx| {
                theme::appearance_changed(window, cx);
            }),
        ];
        let weak = state.downgrade();
        window.on_window_should_close(cx, move |_window, cx| {
            weak.update(cx, |state, cx| state.request_quit(cx))
                .unwrap_or(true)
        });
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut this = Self {
            state,
            active: PageId::Dashboard,
            pages: HashMap::new(),
            focus,
            smoke: None,
            _subscriptions: subscriptions,
        };
        this.show(PageId::Dashboard, window, cx);
        this
    }

    /// Runs a `--smoke-launch` plan once the first frame is painted.
    pub fn with_smoke(mut self, plan: Option<crate::smoke::SmokePlan>) -> Self {
        self.smoke = plan;
        self
    }

    /// Shows `page`, building it on first use.
    pub fn show(&mut self, page: PageId, window: &mut Window, cx: &mut Context<Self>) {
        if let std::collections::hash_map::Entry::Vacant(slot) = self.pages.entry(page) {
            slot.insert((page.meta().build)(page, window, cx));
        }
        self.active = page;
        cx.notify();
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn active(&self) -> PageId {
        self.active
    }

    /// Whether `page` has been built.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_built(&self, page: PageId) -> bool {
        self.pages.contains_key(&page)
    }

    /// The built view of `page`, if any.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn page_view(&self, page: PageId) -> Option<&AnyView> {
        self.pages.get(&page)
    }

    fn history_page(&self) -> Option<Entity<history::HistoryPage>> {
        self.pages
            .get(&PageId::History)?
            .clone()
            .downcast::<history::HistoryPage>()
            .ok()
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.settings.data.sidebar_collapsed = !state.settings.data.sidebar_collapsed;
            state.settings.save();
            cx.notify();
        });
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = self.pages.get(&self.active).cloned();
        let smoke = self.smoke.take().map(|plan| {
            let plan = std::cell::Cell::new(Some(plan));
            canvas(
                |_, _, _| (),
                move |_, _, window, cx| {
                    if let Some(plan) = plan.take() {
                        crate::smoke::start(plan, window, cx);
                    }
                },
            )
            .absolute()
            .size_0()
        });
        let theme = cx.theme();
        let (bg, fg) = (theme.background, theme.foreground);
        let font = theme.font_family.clone();
        h_flex()
            .id("shell")
            .key_context("Shell")
            .track_focus(&self.focus)
            .size_full()
            .bg(bg)
            .text_color(fg)
            .font_family(font)
            .on_action(cx.listener(|_, action: &keymap::RunCommand, window, cx| {
                keymap::run(&action.0, window, cx);
            }))
            .on_action(cx.listener(|_, _: &OpenPalette, window, cx| {
                palette::open(window, cx);
            }))
            .on_action(cx.listener(|_, _: &ToggleTheme, window, cx| {
                theme::toggle(Some(window), cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| this.toggle_sidebar(cx)))
            .on_action(cx.listener(|this, _: &NewProject, _, cx| {
                this.state.update(cx, |s, cx| s.prompt_new_project(cx));
            }))
            .on_action(cx.listener(|this, _: &OpenProject, _, cx| {
                this.state.update(cx, |s, cx| s.prompt_open_project(cx));
            }))
            .on_action(cx.listener(|this, _: &CloseProject, _, cx| {
                this.state.update(cx, |s, cx| s.close_project(cx));
            }))
            .on_action(cx.listener(|this, _: &BackUpProject, _, cx| {
                this.state.update(cx, |s, cx| s.prompt_backup(cx));
            }))
            .on_action(cx.listener(|this, _: &RestoreBackup, _, cx| {
                this.state.update(cx, |s, cx| s.prompt_restore(cx));
            }))
            .on_action(cx.listener(|this, _: &ToggleCapture, _, cx| {
                this.state.update(cx, |s, cx| s.toggle_capture(cx));
            }))
            .on_action(cx.listener(|this, _: &GoToDashboard, window, cx| {
                this.show(PageId::Dashboard, window, cx);
            }))
            .on_action(cx.listener(|this, _: &GoToHistory, window, cx| {
                this.show(PageId::History, window, cx);
            }))
            .on_action(cx.listener(|this, _: &GoToProxy, window, cx| {
                this.show(PageId::Proxy, window, cx);
            }))
            .on_action(cx.listener(|this, _: &history::FocusFilter, window, cx| {
                this.show(PageId::History, window, cx);
                if let Some(page) = this.history_page() {
                    page.update(cx, |page, cx| page.focus_filter(window, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &history::OpenExport, window, cx| {
                this.show(PageId::History, window, cx);
                history::export::open(window, cx);
            }))
            .child(sidebar::render(self, window, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(top_bar::render(self, window, cx))
                    .child(div().id("page").flex_1().min_h_0().w_full().children(page))
                    .child(status_bar::render(self, cx)),
            )
            .children(smoke)
    }
}
