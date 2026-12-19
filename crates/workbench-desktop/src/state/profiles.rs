//! Configuration profiles: export the current settings to a versioned JSON
//! file and import one with a preview of what changes.
//!
//! A profile holds the open project's proxy settings, scope rules, match &
//! replace rules, scripts and environments, plus the app's theme and
//! shortcuts. Secrets stay out: secret environment values are blanked,
//! upstream proxy passwords are dropped and client certificates (which
//! carry private keys) are not exported. On import, blank secrets and the
//! upstream password keep the current project's values where names match.
//!
//! Importing validates every section first, applies proxy settings (the
//! engine validates them again) before anything else, and restores the
//! sections already applied if a later one fails, so a failed import leaves
//! the current configuration as it was.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use gpui_kit::*;
use serde::{Deserialize, Serialize};
use workbench_core::automation::script::ScriptStore;
use workbench_core::rules::{RULES_COLLECTION, RULES_DOCUMENT, RuleSet};
use workbench_core::tools::env::Environments;
use workbench_core::{ProxySettings, ScopeKind, ScopePattern};

use super::{AppState, ToastLevel};
use crate::settings::ThemePreference;

pub const PROFILE_FORMAT: &str = "workbench-profile";
pub const PROFILE_VERSION: u32 = 1;

/// One scope rule as text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeEntry {
    /// `in` or `out`.
    pub kind: String,
    pub pattern: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Appearance {
    pub mode: ThemePreference,
    #[serde(default)]
    pub family: String,
    #[serde(default)]
    pub accent: Option<String>,
}

/// The file format. Absent sections are left alone on import.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub format: String,
    pub version: u32,
    #[serde(default)]
    pub app_version: String,
    #[serde(default)]
    pub exported_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxySettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Vec<ScopeEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_replace: Option<RuleSet>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scripts: Option<ScriptStore>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environments: Option<Environments>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appearance: Option<Appearance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcuts: Option<BTreeMap<String, Vec<String>>>,
}

/// Sections of a profile, in preview order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Section {
    Proxy,
    Scope,
    MatchReplace,
    Scripts,
    Environments,
    Appearance,
    Shortcuts,
}

impl Section {
    pub const ALL: [Section; 7] = [
        Section::Proxy,
        Section::Scope,
        Section::MatchReplace,
        Section::Scripts,
        Section::Environments,
        Section::Appearance,
        Section::Shortcuts,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Proxy => "Proxy settings",
            Self::Scope => "Scope rules",
            Self::MatchReplace => "Match & replace",
            Self::Scripts => "Scripts",
            Self::Environments => "Environments",
            Self::Appearance => "Theme",
            Self::Shortcuts => "Shortcuts",
        }
    }

    /// Whether the section belongs to the open project.
    pub const fn project(self) -> bool {
        !matches!(self, Self::Appearance | Self::Shortcuts)
    }
}

/// What importing one section changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionDiff {
    pub section: Section,
    /// One line, e.g. `3 rules: 2 added, 1 removed`.
    pub summary: String,
    /// `+ …`, `− …` and `~ …` lines.
    pub changes: Vec<String>,
    /// Why the section cannot be imported now (no project open).
    pub blocked: Option<String>,
}

impl SectionDiff {
    pub fn unchanged(&self) -> bool {
        self.changes.is_empty()
    }
}

/// A parsed profile with its preview, waiting to be applied.
pub(crate) struct ImportPlan {
    pub(crate) path: PathBuf,
    pub(crate) profile: Profile,
    pub(crate) diffs: Vec<SectionDiff>,
    pub(crate) include: BTreeSet<Section>,
}

#[derive(Default)]
pub(crate) struct ProfileState {
    pub(crate) plan: Option<ImportPlan>,
    pub(crate) error: Option<String>,
    pub(crate) picker_open: bool,
    /// The last file written by an export.
    pub(crate) last_export: Option<PathBuf>,
}

/// The current configuration, as a profile would hold it.
struct Current {
    proxy: Option<ProxySettings>,
    scope: Option<Vec<ScopeEntry>>,
    match_replace: Option<RuleSet>,
    scripts: Option<ScriptStore>,
    environments: Option<Environments>,
    appearance: Appearance,
    shortcuts: BTreeMap<String, Vec<String>>,
}

fn kind_text(kind: ScopeKind) -> &'static str {
    match kind {
        ScopeKind::In => "in",
        ScopeKind::Out => "out",
    }
}

fn parse_kind(text: &str) -> Option<ScopeKind> {
    match text {
        "in" => Some(ScopeKind::In),
        "out" => Some(ScopeKind::Out),
        _ => None,
    }
}

/// Secret values blanked, for export.
fn without_secrets(mut envs: Environments) -> Environments {
    for scope in std::iter::once(&mut envs.global).chain(envs.projects.values_mut()) {
        for env in scope.environments.values_mut() {
            for v in env.variables.iter_mut().filter(|v| v.secret) {
                v.value.clear();
            }
        }
    }
    envs
}

/// Blank imported secrets take the current value of the same variable.
fn keep_secrets(mut imported: Environments, current: Option<&Environments>) -> Environments {
    let Some(current) = current else {
        return imported;
    };
    for (name, env) in imported.global.environments.iter_mut() {
        let Some(old) = current.global.environments.get(name) else {
            continue;
        };
        for v in env.variables.iter_mut() {
            if v.secret
                && v.value.is_empty()
                && let Some(prev) = old.variables.iter().find(|p| p.name == v.name && p.secret)
            {
                v.value = prev.value.clone();
            }
        }
    }
    imported
}

fn proxy_for_export(mut settings: ProxySettings) -> ProxySettings {
    if let Some(p) = settings.upstream_proxy.as_mut() {
        p.password = None;
    }
    settings.client_certificates.clear();
    settings
}

/// Imported proxy settings keep the current client certificates and the
/// upstream password when the proxy and user are unchanged.
fn proxy_for_import(mut imported: ProxySettings, current: Option<&ProxySettings>) -> ProxySettings {
    let Some(current) = current else {
        return imported;
    };
    imported.client_certificates = current.client_certificates.clone();
    if let (Some(new), Some(old)) = (imported.upstream_proxy.as_mut(), &current.upstream_proxy)
        && new.password.is_none()
        && new.host == old.host
        && new.port == old.port
        && new.username == old.username
    {
        new.password = old.password.clone();
    }
    imported
}

fn list_diff(old: &[String], new: &[String], noun: &str) -> (String, Vec<String>) {
    let old_set: BTreeSet<&String> = old.iter().collect();
    let new_set: BTreeSet<&String> = new.iter().collect();
    let mut changes = Vec::new();
    for item in new.iter().filter(|i| !old_set.contains(i)) {
        changes.push(format!("+ {item}"));
    }
    for item in old.iter().filter(|i| !new_set.contains(i)) {
        changes.push(format!("− {item}"));
    }
    let added = new.iter().filter(|i| !old_set.contains(i)).count();
    let removed = old.len() - old.iter().filter(|i| new_set.contains(i)).count();
    let plural = if new.len() == 1 { "" } else { "s" };
    let summary = if changes.is_empty() {
        format!("{} {noun}{plural}, unchanged", new.len())
    } else {
        format!("{} {noun}{plural}: {added} added, {removed} removed", new.len())
    };
    (summary, changes)
}

/// Named items compared by name, then by content.
fn named_diff<T: PartialEq>(
    old: &[(String, T)],
    new: &[(String, T)],
    noun: &str,
) -> (String, Vec<String>) {
    let mut changes = Vec::new();
    let (mut added, mut changed, mut removed) = (0, 0, 0);
    for (name, item) in new {
        match old.iter().find(|(n, _)| n == name) {
            None => {
                added += 1;
                changes.push(format!("+ {name}"));
            }
            Some((_, prev)) if prev != item => {
                changed += 1;
                changes.push(format!("~ {name}"));
            }
            _ => {}
        }
    }
    for (name, _) in old {
        if !new.iter().any(|(n, _)| n == name) {
            removed += 1;
            changes.push(format!("− {name}"));
        }
    }
    let plural = if new.len() == 1 { "" } else { "s" };
    let summary = if changes.is_empty() {
        format!("{} {noun}{plural}, unchanged", new.len())
    } else {
        format!(
            "{} {noun}{plural}: {added} added, {changed} changed, {removed} removed",
            new.len()
        )
    };
    (summary, changes)
}

fn proxy_lines(s: &ProxySettings) -> Vec<String> {
    let mut lines: Vec<String> = s
        .listeners
        .iter()
        .map(|l| {
            format!(
                "listener {}{}{}",
                l.bind,
                if l.invisible { " (invisible)" } else { "" },
                if l.auto_start { " (auto-start)" } else { "" }
            )
        })
        .collect();
    lines.extend(s.pass_through.iter().map(|p| format!("pass-through {p}")));
    lines.extend(
        s.dns_overrides
            .iter()
            .map(|d| format!("DNS {} → {}", d.host, d.address)),
    );
    if let Some(p) = &s.upstream_proxy {
        lines.push(format!("upstream {:?} {}:{}", p.kind, p.host, p.port).to_lowercase());
    }
    lines.push(format!(
        "TLS interception {}",
        if s.tls.intercept { "on" } else { "off" }
    ));
    if s.tls.ignore_upstream_errors {
        lines.push("ignore upstream TLS errors".into());
    }
    lines
}

fn diff(section: Section, profile: &Profile, current: &Current) -> Option<SectionDiff> {
    let blocked = |present: bool| {
        (!present && section.project()).then(|| "Open a project to import this section.".into())
    };
    let (summary, changes, present) = match section {
        Section::Proxy => {
            let new = profile.proxy.as_ref()?;
            let old = current.proxy.as_ref();
            let (_, changes) = list_diff(
                &old.map(proxy_lines).unwrap_or_default(),
                &proxy_lines(new),
                "line",
            );
            let summary = format!(
                "{} listener{}, {} pass-through host{}, {} DNS override{}{}",
                new.listeners.len(),
                if new.listeners.len() == 1 { "" } else { "s" },
                new.pass_through.len(),
                if new.pass_through.len() == 1 { "" } else { "s" },
                new.dns_overrides.len(),
                if new.dns_overrides.len() == 1 { "" } else { "s" },
                if changes.is_empty() { ", unchanged" } else { "" }
            );
            (summary, changes, old.is_some())
        }
        Section::Scope => {
            let new = profile.scope.as_ref()?;
            let text = |list: &[ScopeEntry]| -> Vec<String> {
                list.iter()
                    .map(|e| format!("{:<3} {}", e.kind, e.pattern))
                    .collect()
            };
            let old = current.scope.as_deref().map(text).unwrap_or_default();
            let (summary, changes) = list_diff(&old, &text(new), "rule");
            (summary, changes, current.scope.is_some())
        }
        Section::MatchReplace => {
            let new = profile.match_replace.as_ref()?;
            let items = |set: &RuleSet| -> Vec<(String, String)> {
                set.rules
                    .iter()
                    .map(|r| {
                        (
                            r.name.clone(),
                            serde_json::to_string(r).unwrap_or_default(),
                        )
                    })
                    .collect()
            };
            let old = current.match_replace.as_ref().map(items).unwrap_or_default();
            let (summary, changes) = named_diff(&old, &items(new), "rule");
            (summary, changes, current.match_replace.is_some())
        }
        Section::Scripts => {
            let new = profile.scripts.as_ref()?;
            let items = |store: &ScriptStore| -> Vec<(String, String)> {
                store
                    .scripts
                    .iter()
                    .map(|s| (s.name.clone(), serde_json::to_string(s).unwrap_or_default()))
                    .collect()
            };
            let old = current.scripts.as_ref().map(items).unwrap_or_default();
            let (summary, changes) = named_diff(&old, &items(new), "script");
            (summary, changes, current.scripts.is_some())
        }
        Section::Environments => {
            let new = profile.environments.as_ref()?;
            let items = |envs: &Environments| -> Vec<(String, String)> {
                envs.global
                    .environments
                    .values()
                    .map(|e| {
                        (
                            e.name.clone(),
                            serde_json::to_string(&without_secrets_env(e)).unwrap_or_default(),
                        )
                    })
                    .collect()
            };
            let old = current.environments.as_ref().map(items).unwrap_or_default();
            let (mut summary, changes) = named_diff(&old, &items(new), "environment");
            let secrets = new
                .global
                .environments
                .values()
                .flat_map(|e| &e.variables)
                .filter(|v| v.secret)
                .count();
            if secrets > 0 {
                summary.push_str(&format!(
                    " · {secrets} secret value{} not included",
                    if secrets == 1 { "" } else { "s" }
                ));
            }
            (summary, changes, current.environments.is_some())
        }
        Section::Appearance => {
            let new = profile.appearance.as_ref()?;
            let old = &current.appearance;
            let mut changes = Vec::new();
            if new.mode != old.mode {
                changes.push(format!("~ mode {:?} → {:?}", old.mode, new.mode).to_lowercase());
            }
            let family = |f: &str| crate::shell::theme::family(f).label;
            if family(&new.family) != family(&old.family) {
                changes.push(format!(
                    "~ theme {} → {}",
                    family(&old.family),
                    family(&new.family)
                ));
            }
            if new.accent != old.accent {
                changes.push(format!(
                    "~ accent {} → {}",
                    old.accent.as_deref().unwrap_or("theme default"),
                    new.accent.as_deref().unwrap_or("theme default")
                ));
            }
            let summary = format!(
                "{} · {}{}",
                format!("{:?}", new.mode).to_lowercase(),
                family(&new.family),
                new.accent
                    .as_deref()
                    .map(|a| format!(" · accent {a}"))
                    .unwrap_or_default()
            );
            (summary, changes, true)
        }
        Section::Shortcuts => {
            let new = profile.shortcuts.as_ref()?;
            let old = &current.shortcuts;
            let labels: BTreeMap<String, String> = crate::shell::keymap::commands()
                .into_iter()
                .map(|c| (c.id.to_string(), c.label.to_string()))
                .collect();
            let label = |id: &String| labels.get(id).cloned().unwrap_or_else(|| id.clone());
            let mut changes = Vec::new();
            for (id, keys) in new {
                if old.get(id) != Some(keys) {
                    let keys = if keys.is_empty() {
                        "unbound".to_string()
                    } else {
                        keys.join(", ")
                    };
                    changes.push(format!("~ {} → {keys}", label(id)));
                }
            }
            for id in old.keys().filter(|id| !new.contains_key(*id)) {
                changes.push(format!("~ {} → default", label(id)));
            }
            let summary = format!(
                "{} custom shortcut{}{}",
                new.len(),
                if new.len() == 1 { "" } else { "s" },
                if changes.is_empty() { ", unchanged" } else { "" }
            );
            (summary, changes, true)
        }
    };
    Some(SectionDiff {
        section,
        summary,
        changes,
        blocked: blocked(present),
    })
}

fn without_secrets_env(
    env: &workbench_core::tools::env::Environment,
) -> workbench_core::tools::env::Environment {
    let mut env = env.clone();
    for v in env.variables.iter_mut().filter(|v| v.secret) {
        v.value.clear();
    }
    env
}

fn host_os() -> gpui_kit::OperatingSystem {
    if cfg!(target_os = "macos") {
        gpui_kit::OperatingSystem::Mac
    } else if cfg!(target_os = "windows") {
        gpui_kit::OperatingSystem::Windows
    } else {
        gpui_kit::OperatingSystem::Linux
    }
}

/// Parses and checks a profile file's text.
pub(crate) fn parse(text: &str) -> Result<Profile, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("Not a JSON file: {e}"))?;
    if value["format"] != PROFILE_FORMAT {
        return Err("This file is not a workbench configuration profile.".into());
    }
    let version = value["version"].as_u64().unwrap_or(0);
    if version == 0 || version > u64::from(PROFILE_VERSION) {
        return Err(format!(
            "Profile version {version} is not supported (this app reads version {PROFILE_VERSION})."
        ));
    }
    let profile: Profile =
        serde_json::from_value(value).map_err(|e| format!("Invalid profile: {e}"))?;
    validate(&profile)?;
    Ok(profile)
}

/// Everything that can be checked without applying.
fn validate(p: &Profile) -> Result<(), String> {
    if let Some(scope) = &p.scope {
        for e in scope {
            parse_kind(&e.kind).ok_or_else(|| format!("Scope rule kind {:?} is invalid.", e.kind))?;
            ScopePattern::parse(&e.pattern)
                .map_err(|err| format!("Scope pattern {:?}: {err}", e.pattern))?;
        }
    }
    if let Some(rules) = &p.match_replace {
        rules
            .validate()
            .map_err(|e| format!("Match & replace: {e}"))?;
    }
    if let Some(a) = &p.appearance
        && let Some(accent) = &a.accent
        && crate::shell::theme::parse_accent(accent).is_none()
    {
        return Err(format!("Accent color {accent:?} is invalid."));
    }
    if let Some(shortcuts) = &p.shortcuts {
        let known: BTreeSet<String> = crate::shell::keymap::commands()
            .into_iter()
            .map(|c| c.id.to_string())
            .collect();
        for (id, keys) in shortcuts {
            if !known.contains(id) && !id.starts_with("plugin.") {
                return Err(format!("Unknown shortcut command {id:?}."));
            }
            for k in keys {
                if k.split_whitespace().next().is_none()
                    || k.split_whitespace().any(|s| {
                        gpui_kit::Keystroke::parse_with_os(s, host_os())
                            .is_err()
                    })
                {
                    return Err(format!("Shortcut {k:?} for {id} is invalid."));
                }
            }
        }
    }
    Ok(())
}

impl AppState {
    fn current_config(&mut self) -> Current {
        self.flush_environments();
        let data = &self.settings.data;
        let appearance = Appearance {
            mode: data.theme,
            family: data.theme_family.clone(),
            accent: data.accent.clone(),
        };
        let shortcuts = data.shortcuts.clone();
        let store = self.core.tool_store().ok();
        let proxy = self.engine().map(|e| e.settings());
        let scope = self.active_scope_rules().map(|rules| {
            rules
                .rules()
                .iter()
                .map(|r| ScopeEntry {
                    kind: kind_text(r.kind).into(),
                    pattern: r.pattern.to_string(),
                })
                .collect()
        });
        let get = |collection: &str, id: &str| -> Option<Option<serde_json::Value>> {
            store.as_ref()?.get::<serde_json::Value>(collection, id).ok()
        };
        let match_replace = get(RULES_COLLECTION, RULES_DOCUMENT)
            .map(|v| v.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default());
        let scripts = get(
            super::automation::scripts::COLLECTION,
            super::automation::scripts::DOCUMENT,
        )
        .map(|v| v.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default());
        let environments = get(
            super::environment::COLLECTION,
            super::environment::DOCUMENT,
        )
        .map(|v| v.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default());
        Current {
            proxy,
            scope,
            match_replace,
            scripts,
            environments,
            appearance,
            shortcuts,
        }
    }

    /// The current configuration as a profile.
    pub(crate) fn export_profile(&mut self) -> Profile {
        let c = self.current_config();
        Profile {
            format: PROFILE_FORMAT.into(),
            version: PROFILE_VERSION,
            app_version: env!("CARGO_PKG_VERSION").into(),
            exported_at: jiff::Timestamp::now().to_string(),
            proxy: c.proxy.map(proxy_for_export),
            scope: c.scope,
            match_replace: c.match_replace,
            scripts: c.scripts,
            environments: c.environments.map(without_secrets),
            appearance: Some(c.appearance),
            shortcuts: Some(c.shortcuts),
        }
    }

    /// Writes the current configuration to `path`.
    pub fn export_profile_to(&mut self, path: &Path, cx: &mut Context<Self>) {
        let profile = self.export_profile();
        let result = serde_json::to_vec_pretty(&profile)
            .map_err(|e| e.to_string())
            .and_then(|json| std::fs::write(path, json).map_err(|e| e.to_string()));
        match result {
            Ok(()) => {
                self.profiles.last_export = Some(path.to_path_buf());
                self.toast(
                    ToastLevel::Success,
                    format!("Exported the configuration profile to {}.", path.display()),
                    cx,
                );
            }
            Err(err) => self.toast(
                ToastLevel::Error,
                format!("Could not export the profile: {err}"),
                cx,
            ),
        }
    }

    /// Reads `path` and prepares the import preview.
    pub fn preview_profile_import(&mut self, path: &Path, cx: &mut Context<Self>) {
        let result = std::fs::read_to_string(path)
            .map_err(|e| format!("Could not read {}: {e}", path.display()))
            .and_then(|text| parse(&text));
        match result {
            Ok(profile) => {
                let current = self.current_config();
                let diffs: Vec<SectionDiff> = Section::ALL
                    .iter()
                    .filter_map(|s| diff(*s, &profile, &current))
                    .collect();
                let include = diffs
                    .iter()
                    .filter(|d| d.blocked.is_none() && !d.unchanged())
                    .map(|d| d.section)
                    .collect();
                self.profiles.error = None;
                self.profiles.plan = Some(ImportPlan {
                    path: path.to_path_buf(),
                    profile,
                    diffs,
                    include,
                });
            }
            Err(err) => {
                self.profiles.plan = None;
                self.profiles.error = Some(err);
            }
        }
        cx.notify();
    }

    pub fn toggle_import_section(&mut self, section: Section, cx: &mut Context<Self>) {
        if let Some(plan) = self.profiles.plan.as_mut()
            && plan
                .diffs
                .iter()
                .any(|d| d.section == section && d.blocked.is_none())
            && !plan.include.remove(&section)
        {
            plan.include.insert(section);
        }
        cx.notify();
    }

    pub fn cancel_profile_import(&mut self, cx: &mut Context<Self>) {
        self.profiles.plan = None;
        self.profiles.error = None;
        cx.notify();
    }

    /// Applies the previewed sections; on failure the configuration is left
    /// as it was.
    pub fn apply_profile_import(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let Some(plan) = self.profiles.plan.take() else {
            return;
        };
        let before = self.current_config();
        match self.apply_sections(&plan, &before, cx) {
            Ok(applied) => {
                if plan.include.contains(&Section::Appearance)
                    || plan.include.contains(&Section::Shortcuts)
                {
                    self.settings.save();
                }
                let data = self.settings.data.clone();
                let _ = window;
                cx.defer(move |cx| {
                    crate::shell::theme::apply_settings(&data, None, cx);
                    crate::shell::keymap::apply(&data.shortcuts, cx);
                });
                self.profiles.error = None;
                self.toast(
                    ToastLevel::Success,
                    format!(
                        "Imported {} from {}.",
                        if applied.is_empty() {
                            "nothing".to_string()
                        } else {
                            applied.join(", ").to_lowercase()
                        },
                        plan.path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    ),
                    cx,
                );
            }
            Err(err) => {
                self.profiles.error = Some(format!(
                    "Import failed, nothing was changed: {err}"
                ));
                self.profiles.plan = Some(plan);
                self.toast(ToastLevel::Error, "The profile was not imported.", cx);
            }
        }
        cx.notify();
    }

    fn apply_sections(
        &mut self,
        plan: &ImportPlan,
        before: &Current,
        cx: &mut Context<Self>,
    ) -> Result<Vec<&'static str>, String> {
        let p = &plan.profile;
        let on = |s: Section| plan.include.contains(&s);
        let mut applied: Vec<Section> = Vec::new();
        let result = (|| -> Result<(), String> {
            if on(Section::Proxy)
                && let Some(proxy) = &p.proxy
            {
                let engine = self.engine().ok_or("Open a project first.")?;
                let settings = proxy_for_import(proxy.clone(), before.proxy.as_ref());
                engine
                    .set_settings(settings)
                    .map_err(|e| format!("Proxy settings: {e}"))?;
                applied.push(Section::Proxy);
            }
            if on(Section::Scope)
                && let Some(scope) = &p.scope
            {
                applied.push(Section::Scope);
                self.replace_scope(scope)?;
            }
            if on(Section::MatchReplace)
                && let Some(rules) = &p.match_replace
            {
                applied.push(Section::MatchReplace);
                self.replace_match_rules(rules.clone())?;
            }
            let store = self.core.tool_store().ok();
            if on(Section::Scripts)
                && let Some(scripts) = &p.scripts
            {
                applied.push(Section::Scripts);
                store
                    .as_ref()
                    .ok_or("Open a project first.")?
                    .put(
                        super::automation::scripts::COLLECTION,
                        super::automation::scripts::DOCUMENT,
                        scripts,
                    )
                    .map_err(|e| format!("Scripts: {e}"))?;
            }
            if on(Section::Environments)
                && let Some(envs) = &p.environments
            {
                applied.push(Section::Environments);
                let envs = keep_secrets(envs.clone(), before.environments.as_ref());
                store
                    .as_ref()
                    .ok_or("Open a project first.")?
                    .put(
                        super::environment::COLLECTION,
                        super::environment::DOCUMENT,
                        &envs,
                    )
                    .map_err(|e| format!("Environments: {e}"))?;
            }
            if on(Section::Appearance)
                && let Some(a) = &p.appearance
            {
                applied.push(Section::Appearance);
                let data = &mut self.settings.data;
                data.theme = a.mode;
                data.theme_family = a.family.clone();
                data.accent = a.accent.as_deref().and_then(crate::shell::theme::parse_accent);
            }
            if on(Section::Shortcuts)
                && let Some(shortcuts) = &p.shortcuts
            {
                applied.push(Section::Shortcuts);
                self.settings.data.shortcuts = shortcuts.clone();
            }
            Ok(())
        })();
        if let Err(err) = result {
            self.restore(&applied, before);
            self.reload_imported(&applied, cx);
            return Err(err);
        }
        self.reload_imported(&applied, cx);
        Ok(applied.iter().map(|s| s.label()).collect())
    }

    /// Puts `sections` back as they were in `before` (best effort).
    fn restore(&mut self, sections: &[Section], before: &Current) {
        let store = self.core.tool_store().ok();
        for section in sections {
            match section {
                Section::Proxy => {
                    if let (Some(engine), Some(proxy)) = (self.engine(), &before.proxy) {
                        let _ = engine.set_settings(proxy.clone());
                    }
                }
                Section::Scope => {
                    if let Some(scope) = &before.scope {
                        let _ = self.replace_scope(scope);
                    }
                }
                Section::MatchReplace => {
                    if let Some(rules) = &before.match_replace {
                        let _ = self.replace_match_rules(rules.clone());
                    }
                }
                Section::Scripts => {
                    if let (Some(store), Some(scripts)) = (&store, &before.scripts) {
                        let _ = store.put(
                            super::automation::scripts::COLLECTION,
                            super::automation::scripts::DOCUMENT,
                            scripts,
                        );
                    }
                }
                Section::Environments => {
                    if let (Some(store), Some(envs)) = (&store, &before.environments) {
                        let _ = store.put(
                            super::environment::COLLECTION,
                            super::environment::DOCUMENT,
                            envs,
                        );
                    }
                }
                Section::Appearance => {
                    let data = &mut self.settings.data;
                    data.theme = before.appearance.mode;
                    data.theme_family = before.appearance.family.clone();
                    data.accent = before.appearance.accent.clone();
                }
                Section::Shortcuts => self.settings.data.shortcuts = before.shortcuts.clone(),
            }
        }
    }

    /// Re-reads the pages' state for the imported sections.
    fn reload_imported(&mut self, sections: &[Section], cx: &mut Context<Self>) {
        for section in sections {
            match section {
                Section::Proxy => self.load_proxy_settings(),
                Section::Scope => self.load_scope_rules(),
                Section::MatchReplace => {}
                Section::Scripts => {
                    self.load_scripts();
                    self.sync_automation_hook();
                }
                Section::Environments => self.load_environments(),
                Section::Appearance | Section::Shortcuts => {}
            }
        }
        self.refresh(cx);
    }

    /// Replaces the project's scope rules with `entries`.
    fn replace_scope(&mut self, entries: &[ScopeEntry]) -> Result<(), String> {
        let project = self
            .core
            .project_info()
            .map(|i| i.id.clone())
            .ok_or("Open a project first.")?;
        let existing = self.core.scope_rules().map_err(|e| e.to_string())?;
        for rule in existing.rules() {
            self.core
                .remove_scope_rule(&project, rule.id)
                .map_err(|e| format!("Scope: {e}"))?;
        }
        for e in entries {
            let kind = parse_kind(&e.kind).ok_or("invalid scope kind")?;
            self.core
                .add_scope_rule(&project, kind, &e.pattern)
                .map_err(|err| format!("Scope rule {}: {err}", e.pattern))?;
        }
        Ok(())
    }

    fn replace_match_rules(&mut self, rules: RuleSet) -> Result<(), String> {
        let engine = self.engine().ok_or("Open a project first.")?;
        let hook = self
            .ensure_match_replace()
            .ok_or("Match & replace is not available.")?;
        hook.replace(rules.clone())
            .map_err(|e| format!("Match & replace: {e}"))?;
        hook.save(&engine.tool_store())
            .map_err(|e| format!("Match & replace: {e}"))?;
        self.match_replace.set = rules;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Environments, keep_secrets, list_diff, parse, without_secrets};
    use workbench_core::tools::env::{Environment, Variable};

    #[test]
    fn profiles_reject_other_files_and_newer_versions() {
        assert!(parse("[]").is_err());
        assert!(parse(r#"{"format":"other","version":1}"#).is_err());
        let err = parse(r#"{"format":"workbench-profile","version":99}"#).unwrap_err();
        assert!(err.contains("99"));
        let bad_scope = r#"{"format":"workbench-profile","version":1,"scope":[{"kind":"sideways","pattern":"a.test"}]}"#;
        assert!(parse(bad_scope).is_err());
        let ok = r#"{"format":"workbench-profile","version":1,"scope":[{"kind":"in","pattern":"*.a.test"}]}"#;
        assert_eq!(parse(ok).unwrap().scope.unwrap().len(), 1);
    }

    #[test]
    fn secrets_are_blanked_on_export_and_kept_on_import() {
        let mut envs = Environments::default();
        let mut env = Environment {
            name: "Staging".into(),
            variables: vec![],
        };
        env.set(Variable {
            name: "token".into(),
            value: "s3cr3t".into(),
            secret: true,
        });
        env.set(Variable {
            name: "user".into(),
            value: "42".into(),
            secret: false,
        });
        envs.global.select(env);
        let exported = without_secrets(envs.clone());
        let vars = &exported.global.environments["Staging"].variables;
        assert_eq!(vars[0].value, "");
        assert_eq!(vars[1].value, "42");
        let restored = keep_secrets(exported, Some(&envs));
        assert_eq!(restored, envs);
    }

    #[test]
    fn list_diffs_count_additions_and_removals() {
        let (summary, changes) = list_diff(
            &["in  a.test".to_string(), "out b.test".to_string()],
            &["in  a.test".to_string(), "in  c.test".to_string()],
            "rule",
        );
        assert_eq!(summary, "2 rules: 1 added, 1 removed");
        assert_eq!(changes, vec!["+ in  c.test", "− out b.test"]);
    }
}
