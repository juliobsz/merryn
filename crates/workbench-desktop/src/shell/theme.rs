//! Dark and light themes.
//!
//! Both use gpui-component's built-in themes; the shell only picks the mode
//! and the monospace font. The preference persists in the settings file.

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;

use crate::settings::ThemePreference;
use crate::state::AppState;

/// Monospace font for HTTP content and URLs.
#[cfg(target_os = "macos")]
const MONO: &str = "Menlo";
#[cfg(target_os = "windows")]
const MONO: &str = "Consolas";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const MONO: &str = "DejaVu Sans Mono";

/// Applies `preference` to the app's theme.
pub fn apply(preference: ThemePreference, window: Option<&mut Window>, cx: &mut App) {
    let mode = match preference {
        ThemePreference::Dark => ThemeMode::Dark,
        ThemePreference::Light => ThemeMode::Light,
    };
    Theme::change(mode, window, cx);
    Theme::update(cx, |theme| {
        theme.mono_font_family = MONO.into();
        theme.font_size = px(14.);
        theme.mono_font_size = px(12.);
    });
}

/// Sets the theme, remembers it and re-renders every window.
pub fn set(preference: ThemePreference, window: Option<&mut Window>, cx: &mut App) {
    apply(preference, window, cx);
    let state = AppState::global(cx);
    state.update(cx, |state, cx| {
        state.settings.data.theme = preference;
        state.settings.save();
        cx.notify();
    });
    cx.refresh_windows();
}

/// Switches between dark and light.
pub fn toggle(window: Option<&mut Window>, cx: &mut App) {
    let next = match AppState::global(cx).read(cx).settings.data.theme {
        ThemePreference::Dark => ThemePreference::Light,
        ThemePreference::Light => ThemePreference::Dark,
    };
    set(next, window, cx);
}
