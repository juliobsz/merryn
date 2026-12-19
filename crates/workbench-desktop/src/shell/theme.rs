//! Themes: dark, light or the OS appearance, a few built-in color families
//! and an optional custom accent.
//!
//! Every family is a pair of gpui-component theme configs (light and dark).
//! `Default` is gpui-component's own theme; the others are generated from a
//! small palette over it, so colors a family does not name keep sensible
//! defaults. A custom accent is folded into the config (primary buttons,
//! focus ring, active rows, the sidebar's selected item), which keeps
//! component tokens in step. The choice persists in the settings file.

use std::rc::Rc;

use gpui_kit::component::{Theme, ThemeConfig, ThemeMode, ThemeRegistry};
use gpui_kit::*;
use serde_json::{Map, Value, json};

use crate::settings::{SettingsData, ThemePreference};
use crate::state::AppState;

/// Monospace font for HTTP content and URLs.
#[cfg(target_os = "macos")]
const MONO: &str = "Menlo";
#[cfg(target_os = "windows")]
const MONO: &str = "Consolas";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const MONO: &str = "DejaVu Sans Mono";

/// Base colors a family is generated from.
struct Palette {
    background: &'static str,
    /// Sidebar, title bar, tab bar and table heads.
    surface: &'static str,
    /// Muted, secondary and accent fills.
    raised: &'static str,
    border: &'static str,
    foreground: &'static str,
    muted_foreground: &'static str,
    primary: &'static str,
}

/// A built-in theme family.
pub struct Family {
    pub id: &'static str,
    pub label: &'static str,
    light: Option<Palette>,
    dark: Option<Palette>,
}

/// Built-in families; the first is the default.
pub static FAMILIES: &[Family] = &[
    Family {
        id: "default",
        label: "Default",
        light: None,
        dark: None,
    },
    Family {
        id: "nord",
        label: "Nord",
        light: Some(Palette {
            background: "#eceff4",
            surface: "#e5e9f0",
            raised: "#dfe4ec",
            border: "#cdd4e0",
            foreground: "#2e3440",
            muted_foreground: "#5c6779",
            primary: "#5e81ac",
        }),
        dark: Some(Palette {
            background: "#2e3440",
            surface: "#292e39",
            raised: "#3b4252",
            border: "#434c5e",
            foreground: "#eceff4",
            muted_foreground: "#a3abbd",
            primary: "#88c0d0",
        }),
    },
    Family {
        id: "solarized",
        label: "Solarized",
        light: Some(Palette {
            background: "#fdf6e3",
            surface: "#f6efda",
            raised: "#eee8d5",
            border: "#e2dbc4",
            foreground: "#073642",
            muted_foreground: "#657b83",
            primary: "#268bd2",
        }),
        dark: Some(Palette {
            background: "#002b36",
            surface: "#00242e",
            raised: "#073642",
            border: "#0e4453",
            foreground: "#eee8d5",
            muted_foreground: "#93a1a1",
            primary: "#2aa198",
        }),
    },
    Family {
        id: "forest",
        label: "Forest",
        light: Some(Palette {
            background: "#f7faf7",
            surface: "#eef4ef",
            raised: "#e3ebe5",
            border: "#d3dfd6",
            foreground: "#17211a",
            muted_foreground: "#5b6b60",
            primary: "#15803d",
        }),
        dark: Some(Palette {
            background: "#141a16",
            surface: "#101411",
            raised: "#1f2822",
            border: "#2a352d",
            foreground: "#e8efe9",
            muted_foreground: "#9aa89e",
            primary: "#4ade80",
        }),
    },
];

/// Preset accents offered next to the custom color field.
pub const ACCENTS: &[(&str, &str)] = &[
    ("Blue", "#3b82f6"),
    ("Violet", "#8b5cf6"),
    ("Rose", "#f43f5e"),
    ("Amber", "#f59e0b"),
    ("Emerald", "#10b981"),
    ("Cyan", "#06b6d4"),
];

pub fn family(id: &str) -> &'static Family {
    FAMILIES.iter().find(|f| f.id == id).unwrap_or(&FAMILIES[0])
}

/// Parses `#rgb` or `#rrggbb` into a normalized `#rrggbb`.
pub fn parse_accent(input: &str) -> Option<String> {
    let raw = input.trim();
    let hex = raw.strip_prefix('#').unwrap_or(raw);
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let hex = match hex.len() {
        3 => hex.chars().flat_map(|c| [c, c]).collect(),
        6 => hex.to_string(),
        _ => return None,
    };
    u32::from_str_radix(&hex, 16).ok()?;
    Some(format!("#{}", hex.to_ascii_lowercase()))
}

fn rgb(hex: &str) -> (f32, f32, f32) {
    let v = u32::from_str_radix(hex.trim_start_matches('#'), 16).unwrap_or(0);
    (
        ((v >> 16) & 0xff) as f32 / 255.,
        ((v >> 8) & 0xff) as f32 / 255.,
        (v & 0xff) as f32 / 255.,
    )
}

fn hex((r, g, b): (f32, f32, f32)) -> String {
    let c = |v: f32| (v.clamp(0., 1.) * 255.).round() as u8;
    format!("#{:02x}{:02x}{:02x}", c(r), c(g), c(b))
}

/// `color` mixed with white (`amount > 0`) or black (`amount < 0`).
fn shade(color: &str, amount: f32) -> String {
    let (r, g, b) = rgb(color);
    let t = if amount > 0. { 1. } else { 0. };
    let a = amount.abs();
    hex((r + (t - r) * a, g + (t - g) * a, b + (t - b) * a))
}

fn readable_on(color: &str) -> &'static str {
    let (r, g, b) = rgb(color);
    let linear = |x: f32| {
        if x <= 0.04045 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    };
    let luminance = 0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b);
    if luminance > 0.18 {
        "#0a0a0a"
    } else {
        "#fafafa"
    }
}

fn palette_colors(p: &Palette, dark: bool) -> Vec<(&'static str, String)> {
    let s = |v: &str| v.to_string();
    let hover = |c: &str| shade(c, if dark { 0.08 } else { -0.04 });
    vec![
        ("background", s(p.background)),
        ("foreground", s(p.foreground)),
        ("border", s(p.border)),
        ("input.border", s(p.border)),
        ("muted.background", s(p.raised)),
        ("muted.foreground", s(p.muted_foreground)),
        ("accent.background", s(p.raised)),
        ("accent.foreground", s(p.foreground)),
        ("secondary.background", s(p.raised)),
        ("secondary.hover.background", hover(p.raised)),
        ("secondary.active.background", hover(&hover(p.raised))),
        ("secondary.foreground", s(p.foreground)),
        ("popover.background", s(p.background)),
        ("popover.foreground", s(p.foreground)),
        ("accordion.background", s(p.background)),
        ("group_box.background", s(p.surface)),
        ("group_box.foreground", s(p.foreground)),
        ("description_list_label.background", s(p.surface)),
        ("description_list_label.foreground", s(p.foreground)),
        ("list.background", s(p.background)),
        ("list.even.background", s(p.surface)),
        ("list.head.background", s(p.surface)),
        ("list.hover.background", s(p.raised)),
        ("table.background", s(p.background)),
        ("table.head.foreground", s(p.muted_foreground)),
        ("table.row.border", s(p.border)),
        ("sidebar.background", s(p.surface)),
        ("sidebar.foreground", s(p.foreground)),
        ("sidebar.border", s(p.border)),
        ("sidebar.accent.background", s(p.raised)),
        ("sidebar.accent.foreground", s(p.foreground)),
        ("title_bar.background", s(p.surface)),
        ("title_bar.border", s(p.border)),
        ("status_bar.background", s(p.surface)),
        ("status_bar.border", s(p.border)),
        ("tab_bar.background", s(p.surface)),
        ("tab_bar.segmented.background", s(p.surface)),
        ("tab.active.background", s(p.background)),
        ("tab.active.foreground", s(p.foreground)),
        ("tab.foreground", s(p.muted_foreground)),
        ("window.border", s(p.border)),
        ("skeleton.background", s(p.raised)),
        ("switch.background", hover(p.raised)),
        ("scrollbar.thumb.background", s(p.border)),
        ("scrollbar.thumb.hover.background", s(p.muted_foreground)),
        ("caret", s(p.foreground)),
        ("link", s(p.primary)),
        ("link.hover", hover(p.primary)),
        ("link.active", s(p.primary)),
        ("ring", s(p.primary)),
    ]
}

fn accent_colors(accent: &str, dark: bool) -> Vec<(&'static str, String)> {
    let fg = readable_on(accent).to_string();
    let (hover, active) = if dark {
        (shade(accent, 0.12), shade(accent, -0.1))
    } else {
        (shade(accent, -0.1), shade(accent, -0.2))
    };
    vec![
        ("primary.background", accent.into()),
        ("primary.hover.background", hover.clone()),
        ("primary.active.background", active.clone()),
        ("primary.foreground", fg.clone()),
        ("button.primary.background", accent.into()),
        ("button.primary.hover.background", hover),
        ("button.primary.active.background", active),
        ("button.primary.foreground", fg.clone()),
        ("ring", accent.into()),
        ("drag_border", accent.into()),
        ("list.active.border", accent.into()),
        ("list.active.background", format!("{accent}33")),
        ("table.active.border", accent.into()),
        ("table.active.background", format!("{accent}26")),
        ("sidebar.primary.background", accent.into()),
        ("sidebar.primary.foreground", fg),
        ("progress_bar.background", accent.into()),
        ("slider.bar.background", accent.into()),
    ]
}

/// The theme config of `family` in one mode, with the accent applied.
fn config(family: &Family, base: &Rc<ThemeConfig>, accent: Option<&str>) -> Rc<ThemeConfig> {
    let dark = base.mode.is_dark();
    let palette = if dark { &family.dark } else { &family.light };
    if palette.is_none() && accent.is_none() {
        return base.clone();
    }
    let mut value = serde_json::to_value(base.as_ref()).unwrap_or_else(|_| json!({}));
    let mut colors = value
        .get("colors")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(Map::new);
    let mut set = |pairs: Vec<(&'static str, String)>| {
        for (key, color) in pairs {
            colors.insert(key.into(), Value::String(color));
        }
    };
    if let Some(p) = palette {
        set(palette_colors(p, dark));
        if accent.is_none() {
            set(accent_colors(p.primary, dark));
        }
    }
    if let Some(accent) = accent {
        set(accent_colors(accent, dark));
    }
    value["colors"] = Value::Object(colors);
    value["name"] = json!(format!(
        "Workbench {} {}{}",
        family.label,
        if dark { "Dark" } else { "Light" },
        accent.map(|a| format!(" {a}")).unwrap_or_default()
    ));
    serde_json::from_value::<ThemeConfig>(value)
        .map(Rc::new)
        .unwrap_or_else(|_| base.clone())
}

/// Whether `preference` resolves to dark in `window` (or the app).
fn resolve_dark(preference: ThemePreference, window: Option<&Window>, cx: &App) -> bool {
    match preference {
        ThemePreference::Dark => true,
        ThemePreference::Light => false,
        ThemePreference::System => {
            let appearance = window
                .map(|w| w.appearance())
                .unwrap_or_else(|| cx.window_appearance());
            matches!(
                appearance,
                WindowAppearance::Dark | WindowAppearance::VibrantDark
            )
        }
    }
}

/// Applies the theme saved in `data` to the app.
pub fn apply_settings(data: &SettingsData, window: Option<&mut Window>, cx: &mut App) {
    apply_theme(
        data.theme,
        &data.theme_family,
        data.accent.as_deref(),
        window,
        cx,
    );
}

/// Applies a mode, family and accent.
pub fn apply_theme(
    preference: ThemePreference,
    family_id: &str,
    accent: Option<&str>,
    window: Option<&mut Window>,
    cx: &mut App,
) {
    let family = family(family_id);
    let (light, dark) = {
        let registry = ThemeRegistry::global(cx);
        (
            registry.default_light_theme().clone(),
            registry.default_dark_theme().clone(),
        )
    };
    let accent = accent.and_then(parse_accent);
    // Make sure the global theme exists before editing its configs.
    if !cx.has_global::<Theme>() {
        Theme::change(ThemeMode::Dark, None, cx);
    }
    {
        let theme = Theme::global_mut(cx);
        theme.light_theme = config(family, &light, accent.as_deref());
        theme.dark_theme = config(family, &dark, accent.as_deref());
    }
    let mode = if resolve_dark(preference, window.as_deref(), cx) {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };
    Theme::change(mode, window, cx);
    Theme::update(cx, |theme| {
        theme.mono_font_family = MONO.into();
        theme.font_size = px(14.);
        theme.mono_font_size = px(12.);
    });
}

/// Changes the theme settings through `f`, applies and remembers them, and
/// re-renders every window.
pub fn edit(window: Option<&mut Window>, cx: &mut App, f: impl FnOnce(&mut SettingsData)) {
    let state = AppState::global(cx);
    let data = state.update(cx, |state, cx| {
        f(&mut state.settings.data);
        state.settings.save();
        cx.notify();
        state.settings.data.clone()
    });
    apply_settings(&data, window, cx);
    cx.refresh_windows();
}

/// Sets the mode, remembers it and re-renders every window.
pub fn set(preference: ThemePreference, window: Option<&mut Window>, cx: &mut App) {
    edit(window, cx, |data| data.theme = preference);
}

/// Switches between dark and light (from System, to the opposite of what
/// is shown now).
pub fn toggle(window: Option<&mut Window>, cx: &mut App) {
    let next = if Theme::global(cx).mode.is_dark() {
        ThemePreference::Light
    } else {
        ThemePreference::Dark
    };
    set(next, window, cx);
}

/// Re-resolves a System preference after the OS appearance changed.
pub fn appearance_changed(window: &mut Window, cx: &mut App) {
    let data = AppState::global(cx).read(cx).settings.data.clone();
    if data.theme == ThemePreference::System {
        apply_settings(&data, Some(window), cx);
    }
}

#[cfg(test)]
mod tests {
    use super::{family, parse_accent, readable_on, shade};

    #[test]
    fn accents_parse_and_shade() {
        assert_eq!(parse_accent("#ABC").as_deref(), Some("#aabbcc"));
        assert_eq!(parse_accent("3b82f6").as_deref(), Some("#3b82f6"));
        assert_eq!(parse_accent("#12345"), None);
        assert_eq!(parse_accent("zzzzzz"), None);
        assert_eq!(shade("#000000", 0.5), "#808080");
        assert_eq!(readable_on("#ffffff"), "#0a0a0a");
        assert_eq!(readable_on("#1e3a8a"), "#fafafa");
        assert_eq!(family("missing").id, "default");
    }
}
