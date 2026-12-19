//! Project-local Rhai extensions. A flat package contains `manifest.json`
//! and one or more UTF-8 entry files. Entries call
//! `register_hook(name, kind, source)` or `register_command(name, kind, source)`
//! where kind is `filter`, `transform` or `analyze` and source is a Rhai string.
//! See the packages in `plugin/examples`. Registration gets no traffic or I/O.
//!
//! Install copies the validated sources into [PluginState], initially disabled.
//! Persist that snapshot in trusted project storage, never accept it from a
//! package. Restore rechecks compatibility and permissions. Safe mode suppresses
//! registration and dispatch while still allowing disable and uninstall.
//! Active actions are host-rendered descriptors, invoked by name via
//! [PluginManager::invoke]. Only grants explicitly accepted by the host apply.
//! With storage permission, actions can call `storage_get(key)` (empty if
//! absent) and `storage_set(key,value)` in a bounded, per-plugin namespace.
//! With read and send permission, `queue_request()` asks the host to send
//! the selected request. The host chooses the target, scope and sender.
//! Storage, send intent and message edits commit together on success.
//!
//! Updates stage all checks before swapping versions. New privileges require
//! a fresh grant. Rollback restores the previous package without reviving any
//! revoked permissions. Neither archives nor scripts are extracted to disk.

mod package;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use rhai::Scope;
use semver::Version;
use serde::{Deserialize, Serialize};

use super::script::{self, Limits, Native, Sandbox, Script, ScriptKind, ScriptResult};
use crate::net::{ParsedRequest, ParsedResponse};
pub use package::{Catalog, CatalogEntry, Package};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    ReadTraffic,
    ModifyTraffic,
    SendRequests,
    UiCommands,
    Storage,
}
pub type Grants = BTreeSet<Capability>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: Version,
    pub author: String,
    pub description: String,
    pub min_app_version: Version,
    pub capabilities: Grants,
    pub entries: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionKind {
    Command,
    Hook,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    pub name: String,
    pub kind: ActionKind,
    pub script_kind: ScriptKind,
}

#[derive(Debug, Clone)]
struct Registration {
    action: Action,
    script: Script,
}
type Registrations = BTreeMap<String, Registration>;

fn register(package: &Package) -> Result<Registrations, String> {
    use Capability::*;
    let registrations = Arc::new(Mutex::new(Registrations::new()));
    for file in &package.manifest.entries {
        let mut sandbox = Sandbox::new(Limits::default());
        for (function, kind) in [
            ("register_hook", ActionKind::Hook),
            ("register_command", ActionKind::Command),
        ] {
            let shared = registrations.clone();
            let requested = package.manifest.capabilities.clone();
            sandbox.engine.register_fn(
                function,
                move |name: &str, mode: &str, source: &str| -> Native<()> {
                    if name.trim().is_empty()
                        || name.len() > 128
                        || name.chars().any(char::is_control)
                    {
                        return Err("invalid action name".into());
                    }
                    let script_kind = match mode {
                        "filter" => ScriptKind::Filter,
                        "transform" => ScriptKind::Transform,
                        "analyze" => ScriptKind::Analyze,
                        _ => return Err("unknown script kind".into()),
                    };
                    if kind == ActionKind::Command && !requested.contains(&UiCommands) {
                        return Err("command requires ui_commands".into());
                    }
                    if (kind == ActionKind::Hook || script_kind == ScriptKind::Transform)
                        && !requested.contains(&ReadTraffic)
                    {
                        return Err("traffic access requires read_traffic".into());
                    }
                    if script_kind == ScriptKind::Transform && !requested.contains(&ModifyTraffic) {
                        return Err("transform requires modify_traffic".into());
                    }
                    let mut actions = shared.lock().unwrap();
                    if actions.len() >= 32 || actions.contains_key(name) {
                        return Err("too many actions or duplicate name".into());
                    }
                    if source.len()
                        + actions
                            .values()
                            .map(|r| r.script.source.len())
                            .sum::<usize>()
                        > script::MAX_SOURCE
                    {
                        return Err("action source limit exceeded".into());
                    }
                    let action = Action {
                        name: name.into(),
                        kind,
                        script_kind,
                    };
                    let script = Script {
                        name: name.into(),
                        kind: script_kind,
                        source: source.into(),
                        enabled: true,
                    };
                    actions.insert(name.into(), Registration { action, script });
                    Ok(())
                },
            );
        }
        let _ = sandbox
            .eval(&package.sources[file], &mut Scope::new())
            .map_err(|e| format!("{file}: {e}"))?;
    }
    let actions = std::mem::take(&mut *registrations.lock().unwrap());
    if actions.is_empty() {
        return Err("plugin registers no actions".into());
    }
    for reg in actions.values() {
        script::validate(&reg.script.source).map_err(|e| format!("{}: {e}", reg.action.name))?;
    }
    Ok(actions)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Installed {
    current: Package,
    previous: Option<Package>,
    enabled: bool,
    grants: Grants,
    #[serde(default)]
    storage: BTreeMap<String, String>,
}

/// Serializable per-project installation records. The safe-mode switch belongs
/// to the host and is deliberately never read from a project.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginState(BTreeMap<String, Installed>);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invocation {
    pub result: ScriptResult,
    /// Host must use the selected request after applying any successful edits.
    pub send_requested: bool,
}

pub struct PluginManager {
    app_version: Version,
    safe_mode: bool,
    state: PluginState,
    active: BTreeMap<String, Registrations>,
}

impl PluginManager {
    pub fn new(app_version: Version, safe_mode: bool) -> Self {
        Self {
            app_version,
            safe_mode,
            state: PluginState::default(),
            active: BTreeMap::new(),
        }
    }
    pub fn snapshot(&self) -> PluginState {
        self.state.clone()
    }

    pub fn restore(
        app_version: Version,
        safe_mode: bool,
        state: PluginState,
    ) -> Result<Self, String> {
        let mut manager = Self::new(app_version, safe_mode);
        for (id, slot) in &state.0 {
            if id != &slot.current.manifest.id {
                return Err("plugin identity mismatch".into());
            }
            if !safe_mode && slot.enabled {
                manager.check_grants(&slot.current, &slot.grants)?;
                manager
                    .active
                    .insert(id.clone(), manager.stage(&slot.current)?);
            }
        }
        manager.state = state;
        Ok(manager)
    }

    pub fn safe_mode(&self) -> bool {
        self.safe_mode
    }
    pub fn set_safe_mode(&mut self, safe: bool) -> Result<(), String> {
        if safe {
            self.active.clear();
            self.safe_mode = true;
        } else if self.safe_mode {
            *self = Self::restore(self.app_version.clone(), false, self.snapshot())?;
        }
        Ok(())
    }
    pub fn installed(&self) -> impl Iterator<Item = (&Manifest, bool, &Grants)> {
        self.state
            .0
            .values()
            .map(|slot| (&slot.current.manifest, slot.enabled, &slot.grants))
    }
    pub fn actions(&self, id: &str) -> impl Iterator<Item = &Action> {
        self.active
            .get(id)
            .into_iter()
            .flat_map(|actions| actions.values().map(|r| &r.action))
    }

    fn stage(&self, package: &Package) -> Result<Registrations, String> {
        if self.safe_mode {
            return Err("plugins are in safe mode".into());
        }
        package.validate()?;
        if package
            .manifest
            .min_app_version
            .cmp_precedence(&self.app_version)
            .is_gt()
        {
            return Err("requires a newer app version".into());
        }
        register(package)
    }

    pub fn install_path(&mut self, path: impl AsRef<Path>) -> Result<(), String> {
        self.install(Package::from_path(path)?)
    }
    pub fn install(&mut self, package: Package) -> Result<(), String> {
        let id = package.manifest.id.clone();
        if self.state.0.contains_key(&id) {
            return Err("plugin already installed".into());
        }
        self.stage(&package)?;
        self.state.0.insert(
            id,
            Installed {
                current: package,
                previous: None,
                grants: Grants::new(),
                storage: BTreeMap::new(),
                enabled: false,
            },
        );
        Ok(())
    }
    pub fn uninstall(&mut self, id: &str) -> Result<(), String> {
        self.state.0.remove(id).ok_or("plugin not installed")?;
        self.active.remove(id);
        Ok(())
    }
    fn check_grants(&self, package: &Package, grants: &Grants) -> Result<(), String> {
        if &package.manifest.capabilities != grants {
            return Err("explicit grants must match requested capabilities".into());
        }
        Ok(())
    }
    pub fn enable(&mut self, id: &str, grants: Grants) -> Result<(), String> {
        let slot = self.state.0.get(id).ok_or("plugin not installed")?;
        self.check_grants(&slot.current, &grants)?;
        let actions = self.stage(&slot.current)?;
        let slot = self.state.0.get_mut(id).unwrap();
        slot.grants = grants;
        slot.enabled = true;
        self.active.insert(id.into(), actions);
        Ok(())
    }
    pub fn disable(&mut self, id: &str) -> Result<(), String> {
        let slot = self.state.0.get_mut(id).ok_or("plugin not installed")?;
        slot.enabled = false;
        slot.grants.clear();
        self.active.remove(id);
        Ok(())
    }

    /// Retain only existing permissions. Pass explicit approval if a new
    /// version of an enabled package adds capabilities.
    pub fn update(
        &mut self,
        id: &str,
        next: Package,
        approval: Option<Grants>,
    ) -> Result<(), String> {
        let slot = self.state.0.get(id).ok_or("plugin not installed")?;
        if !next
            .manifest
            .version
            .cmp_precedence(&slot.current.manifest.version)
            .is_gt()
        {
            return Err("expected a newer version".into());
        }
        self.replace(id, next, approval, false)
    }

    pub fn rollback(&mut self, id: &str) -> Result<(), String> {
        let slot = self.state.0.get(id).ok_or("plugin not installed")?;
        let previous = slot.previous.clone().ok_or("no previous version")?;
        self.replace(id, previous, None, true)
    }

    fn replace(
        &mut self,
        id: &str,
        next: Package,
        approval: Option<Grants>,
        rollback: bool,
    ) -> Result<(), String> {
        let slot = &self.state.0[id];
        if next.manifest.id != id || next.manifest.author != slot.current.manifest.author {
            return Err("publisher or id changed".into());
        }
        let mut grants = slot
            .grants
            .intersection(&next.manifest.capabilities)
            .copied()
            .collect();
        let mut enabled = slot.enabled;
        if enabled {
            if let Some(approved) = approval {
                grants = approved;
            }
            if rollback && grants != next.manifest.capabilities {
                enabled = false;
                grants.clear();
            } else {
                self.check_grants(&next, &grants)?;
            }
        }
        let actions = self.stage(&next)?;
        let slot = self.state.0.get_mut(id).unwrap();
        let old = std::mem::replace(&mut slot.current, next);
        slot.previous = (!rollback).then_some(old);
        slot.grants = grants;
        slot.enabled = enabled;
        if enabled {
            self.active.insert(id.into(), actions);
        } else {
            self.active.remove(id);
        }
        Ok(())
    }

    pub fn invoke(
        &mut self,
        id: &str,
        name: &str,
        request: Option<&mut ParsedRequest>,
        response: Option<&mut ParsedResponse>,
    ) -> Result<Invocation, script::ScriptError> {
        let reg = self
            .active
            .get(id)
            .and_then(|actions| actions.get(name))
            .ok_or_else(|| script::ScriptError::host("plugin action unavailable"))?;
        let slot = self.state.0.get_mut(id).unwrap();
        let read = slot.grants.contains(&Capability::ReadTraffic);
        let mut sandbox = Sandbox::new(Limits::default());
        let storage = Arc::new(Mutex::new(slot.storage.clone()));
        if slot.grants.contains(&Capability::Storage) {
            let shared = storage.clone();
            sandbox.engine.register_fn("storage_get", move |key: &str| {
                shared.lock().unwrap().get(key).cloned().unwrap_or_default()
            });
            let shared = storage.clone();
            sandbox.engine.register_fn(
                "storage_set",
                move |key: &str, value: &str| -> Native<()> {
                    let mut data = shared.lock().unwrap();
                    if key.is_empty()
                        || key.len() > 128
                        || (data.len() >= 128 && !data.contains_key(key))
                    {
                        return Err("invalid or excessive storage keys".into());
                    }
                    let used: usize = data
                        .iter()
                        .filter(|(k, _)| k.as_str() != key)
                        .map(|(_, v)| v.len())
                        .sum();
                    if used + value.len() > 64 * 1024 {
                        return Err("plugin storage quota exceeded".into());
                    }
                    data.insert(key.into(), value.into());
                    Ok(())
                },
            );
        }
        let queued = Arc::new(std::sync::atomic::AtomicBool::new(false));
        if read && request.is_some() && slot.grants.contains(&Capability::SendRequests) {
            let flag = queued.clone();
            sandbox.engine.register_fn("queue_request", move || {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
            });
        }
        let result =
            reg.script
                .run_in(request.filter(|_| read), response.filter(|_| read), sandbox)?;
        slot.storage = std::mem::take(&mut *storage.lock().unwrap());
        Ok(Invocation {
            result,
            send_requested: queued.load(std::sync::atomic::Ordering::Relaxed),
        })
    }
}
