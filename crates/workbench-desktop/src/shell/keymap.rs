//! Window-wide shortcuts: every command of the palette can be bound.
//!
//! Each command has a stable id (`palette.open`, `page.http-history`, …),
//! default keystrokes, and an optional override persisted in the settings
//! (`SettingsData::shortcuts`). All window-wide bindings dispatch
//! [`RunCommand`] with that id; the shell runs the matching palette entry.
//! [`apply`] rewrites only these bindings in the app keymap, so page and
//! widget bindings (inputs, tables, Replay's own keys) are left alone and
//! changes take effect at once.

use std::collections::BTreeMap;

use gpui_kit::*;

use super::palette;
use crate::state::AppState;

/// Runs the palette command with this id.
#[derive(Clone, Debug, PartialEq, gpui_kit::Action)]
#[action(namespace = workbench, no_json)]
pub struct RunCommand(pub SharedString);

/// Command that opens the palette (it is not listed inside the palette).
pub const PALETTE: &str = "palette.open";

/// A bindable command.
#[derive(Clone, Debug)]
pub struct CommandInfo {
    pub id: SharedString,
    pub label: SharedString,
    pub group: &'static str,
    pub defaults: Vec<&'static str>,
}

/// Every bindable command in palette order, the palette itself first.
pub fn commands() -> Vec<CommandInfo> {
    let mut out = vec![CommandInfo {
        id: PALETTE.into(),
        label: "Open command palette".into(),
        group: "General",
        defaults: vec![crate::secondary!("k"), crate::secondary!("shift-p")],
    }];
    for group in palette::groups() {
        for entry in group.entries {
            out.push(CommandInfo {
                id: entry.id,
                label: entry.label,
                group: group.label,
                defaults: entry.default_keys,
            });
        }
    }
    out
}

/// Normalizes a keystroke string (`cmd-K` → `cmd-k`); `None` when invalid.
pub fn normalize(keys: &str, cx: &App) -> Option<String> {
    let parts: Vec<String> = keys
        .split_whitespace()
        .map(|k| {
            Keystroke::parse_with_os(k, cx.platform_info().os)
                .ok()
                .map(|k| k.unparse(cx.platform_info().os))
        })
        .collect::<Option<_>>()?;
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// The keystrokes of every command: defaults with the overrides applied.
pub fn effective(
    overrides: &BTreeMap<String, Vec<String>>,
) -> Vec<(CommandInfo, Vec<String>, bool)> {
    commands()
        .into_iter()
        .map(|info| match overrides.get(info.id.as_ref()) {
            Some(keys) => {
                let keys = keys.clone();
                (info, keys, true)
            }
            None => {
                let keys = info.defaults.iter().map(|k| k.to_string()).collect();
                (info, keys, false)
            }
        })
        .collect()
}

/// Commands other than `except` already bound to `keys`.
pub fn conflicts(
    overrides: &BTreeMap<String, Vec<String>>,
    keys: &str,
    except: &str,
) -> Vec<CommandInfo> {
    effective(overrides)
        .into_iter()
        .filter(|(info, bound, _)| info.id != except && bound.iter().any(|k| k == keys))
        .map(|(info, _, _)| info)
        .collect()
}

/// Binds `keys` to `id` (replacing its keystrokes) and removes them from
/// every other command. Bindings equal to the defaults drop the override.
pub fn rebind(overrides: &mut BTreeMap<String, Vec<String>>, id: &str, keys: &str) {
    for (info, bound, _) in effective(overrides) {
        if info.id != id && bound.iter().any(|k| k == keys) {
            let kept: Vec<String> = bound.into_iter().filter(|k| k != keys).collect();
            set(overrides, &info, kept);
        }
    }
    if let Some(info) = commands().into_iter().find(|c| c.id == id) {
        set(overrides, &info, vec![keys.to_string()]);
    }
}

/// Restores the default keystrokes of `id`.
pub fn reset(overrides: &mut BTreeMap<String, Vec<String>>, id: &str) {
    overrides.remove(id);
}

fn set(overrides: &mut BTreeMap<String, Vec<String>>, info: &CommandInfo, keys: Vec<String>) {
    if keys.iter().map(String::as_str).eq(info.defaults.iter().copied()) {
        overrides.remove(info.id.as_ref());
    } else {
        overrides.insert(info.id.to_string(), keys);
    }
}

/// Window-wide action names this module owns in the keymap. The legacy
/// unit actions are listed so their old static bindings are replaced too.
fn managed(name: &str) -> bool {
    name == "workbench::RunCommand"
        || matches!(
            name,
            "workbench::OpenPalette"
                | "workbench::ToggleSidebar"
                | "workbench::NewProject"
                | "workbench::OpenProject"
                | "workbench::CloseProject"
                | "workbench::BackUpProject"
                | "workbench::RestoreBackup"
                | "workbench::ToggleCapture"
                | "workbench::GoToHistory"
                | "workbench::GoToProxy"
                | "workbench::GoToDashboard"
                | "history::FocusFilter"
                | "history::OpenExport"
        )
}

/// Replaces the window-wide bindings with the effective shortcuts.
/// Invalid stored keystrokes are skipped.
pub fn apply(overrides: &BTreeMap<String, Vec<String>>, cx: &mut App) {
    let mut bindings = Vec::new();
    for (info, keys, _) in effective(overrides) {
        for keys in keys {
            if let Ok(binding) = KeyBinding::load(
                &keys,
                Box::new(RunCommand(info.id.clone())),
                None,
                false,
                None,
                cx,
            ) {
                bindings.push(binding);
            }
        }
    }
    let keymap = cx.key_bindings();
    {
        let mut keymap = keymap.borrow_mut();
        let kept: Vec<KeyBinding> = keymap
            .bindings()
            .filter(|b| !managed(b.action().name()))
            .cloned()
            .collect();
        keymap.clear();
        keymap.add_bindings(kept);
        keymap.add_bindings(bindings);
    }
    cx.refresh_windows();
}

/// Applies the shortcuts saved in the app state's settings.
pub fn apply_saved(cx: &mut App) {
    let overrides = AppState::global(cx).read(cx).settings.data.shortcuts.clone();
    apply(&overrides, cx);
}

/// Runs the command with `id`.
pub fn run(id: &str, window: &mut Window, cx: &mut App) {
    if id == PALETTE {
        palette::open(window, cx);
        return;
    }
    let groups = palette::groups();
    if let Some(entry) = groups
        .iter()
        .flat_map(|g| g.entries.iter())
        .find(|e| e.id == id)
    {
        (entry.run)(window, cx);
    }
}

/// Platform display of a keystroke string (`cmd-shift-k` → `⇧⌘K`).
pub fn display(keys: &str, cx: &App) -> String {
    keys.split_whitespace()
        .map(|k| {
            Keystroke::parse_with_os(k, cx.platform_info().os)
                .map(|k| gpui_kit::component::kbd::Kbd::format(&k))
                .unwrap_or_else(|_| k.to_string())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::{PALETTE, commands, conflicts, rebind, reset};
    use std::collections::BTreeMap;

    #[test]
    fn rebinding_moves_keys_and_defaults_drop_overrides() {
        let mut overrides = BTreeMap::new();
        let palette_key = crate::secondary!("k");
        assert_eq!(conflicts(&overrides, palette_key, "page.replay").len(), 1);
        rebind(&mut overrides, "page.replay", palette_key);
        assert_eq!(overrides["page.replay"], vec![palette_key.to_string()]);
        // The palette keeps its second default only.
        assert_eq!(
            overrides[PALETTE],
            vec![crate::secondary!("shift-p").to_string()]
        );
        reset(&mut overrides, "page.replay");
        rebind(
            &mut overrides,
            PALETTE,
            crate::secondary!("k"),
        );
        assert!(!overrides.contains_key("page.replay"));
        assert_eq!(overrides[PALETTE], vec![palette_key.to_string()]);
    }

    #[test]
    fn every_command_has_a_unique_id() {
        let mut ids: Vec<_> = commands().into_iter().map(|c| c.id).collect();
        let count = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), count);
    }
}
