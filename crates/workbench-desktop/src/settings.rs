//! Small persisted preferences: theme, recent projects, the sidebar,
//! custom shortcuts, the assistant's provider and permissions, and the local
//! API bind address.
//!
//! Secrets never go here: the assistant's API key and the API bearer token
//! live in the OS credential store (see `state::assistant` and
//! `state::integrations`).
//!
//! Stored as JSON in `<config dir>/workbench-desktop/settings.json`, where
//! the config dir is the OS one (`~/Library/Application Support` on macOS,
//! `$XDG_CONFIG_HOME` on Linux, `%APPDATA%` on Windows). Reads never fail:
//! a missing or unreadable file gives the defaults. Smoke launches and tests
//! use [`Settings::ephemeral`], which never touches the disk.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use workbench_core::assistant::Permission;

/// Most recent projects remembered.
const MAX_RECENT: usize = 10;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    #[default]
    Dark,
    Light,
    /// Follow the OS appearance.
    System,
}

/// Wire format of an AI provider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    #[default]
    Anthropic,
    /// Any service speaking the OpenAI chat completions API.
    OpenAi,
}

impl ProviderKind {
    pub const ALL: [ProviderKind; 2] = [ProviderKind::Anthropic, ProviderKind::OpenAi];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic",
            Self::OpenAi => "OpenAI-compatible",
        }
    }

    pub const fn default_base_url(self) -> &'static str {
        match self {
            Self::Anthropic => "https://api.anthropic.com",
            Self::OpenAi => "https://api.openai.com/v1",
        }
    }

    /// Path appended to a base URL that does not already name the endpoint.
    pub const fn endpoint_path(self) -> &'static str {
        match self {
            Self::Anthropic => "/v1/messages",
            Self::OpenAi => "/chat/completions",
        }
    }
}

/// The assistant's provider and tool permissions. The API key is not here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssistantSettings {
    pub provider: ProviderKind,
    /// Base URL of the service; empty uses the provider's default.
    pub base_url: String,
    pub model: String,
    /// Per-tool overrides of the default policy.
    pub permissions: BTreeMap<String, Permission>,
}

impl Default for AssistantSettings {
    fn default() -> Self {
        Self {
            provider: ProviderKind::Anthropic,
            base_url: String::new(),
            model: DEFAULT_MODEL.into(),
            permissions: BTreeMap::new(),
        }
    }
}

/// Model used until the user picks another.
pub const DEFAULT_MODEL: &str = "claude-opus-5-5";

/// The local REST API and MCP server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApiSettings {
    /// Loopback address the API binds (`127.0.0.1:0` picks a free port).
    pub bind: String,
}

impl Default for ApiSettings {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8090".into(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingsData {
    pub theme: ThemePreference,
    pub recent_projects: Vec<PathBuf>,
    pub sidebar_collapsed: bool,
    /// Plugins neither register nor run (host switch, never per project).
    pub plugin_safe_mode: bool,
    /// Local plugin catalog file; `None` uses the bundled examples.
    pub plugin_catalog: Option<PathBuf>,
    /// Built-in theme family (`default`, `nord`, …); see `shell::theme`.
    pub theme_family: String,
    /// Custom accent color as `#rrggbb`; `None` keeps the theme's own.
    pub accent: Option<String>,
    /// Shortcut overrides by command id. An empty list unbinds the command.
    pub shortcuts: BTreeMap<String, Vec<String>>,
    pub assistant: AssistantSettings,
    pub api: ApiSettings,
}

/// Preferences and where they are saved.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    pub data: SettingsData,
    path: Option<PathBuf>,
}

impl Settings {
    /// Default location of the settings file, if the OS has a config dir.
    pub fn default_path() -> Option<PathBuf> {
        dirs::config_dir().map(|dir| dir.join("workbench-desktop").join("settings.json"))
    }

    /// Loads the settings file, falling back to defaults.
    pub fn load(path: Option<PathBuf>) -> Self {
        let data = path
            .as_deref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self { data, path }
    }

    /// Settings that are never written to disk.
    pub fn ephemeral() -> Self {
        Self::default()
    }

    /// Directory for app data next to the settings file (wordlists, the
    /// bundled plugin catalog); ephemeral settings use a per-process
    /// temporary directory.
    pub fn data_dir(&self) -> PathBuf {
        match self.path.as_deref().and_then(Path::parent) {
            Some(dir) => dir.to_path_buf(),
            None => std::env::temp_dir().join(format!(
                "workbench-desktop-ephemeral-{}",
                std::process::id()
            )),
        }
    }

    /// Writes the settings, ignoring failures (preferences are best effort).
    pub fn save(&self) {
        let _ = self.try_save();
    }

    /// Profile imports need to abort if preferences cannot be persisted.
    pub(crate) fn try_save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_vec_pretty(&self.data)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(tmp, path)
    }

    /// Moves `path` to the front of the recent projects.
    pub fn remember_project(&mut self, path: &Path) {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.data.recent_projects.retain(|p| p != &path);
        self.data.recent_projects.insert(0, path);
        self.data.recent_projects.truncate(MAX_RECENT);
    }

    pub fn forget_project(&mut self, path: &Path) {
        self.data.recent_projects.retain(|p| p != path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_tolerate_garbage() {
        let dir = std::env::temp_dir().join(format!("wb-settings-{}", std::process::id()));
        let path = dir.join("settings.json");
        let mut settings = Settings::load(Some(path.clone()));
        assert_eq!(settings.data, SettingsData::default());
        settings.data.theme = ThemePreference::Light;
        settings.remember_project(Path::new("/tmp/a.wbproj"));
        settings.remember_project(Path::new("/tmp/b.wbproj"));
        settings.remember_project(Path::new("/tmp/a.wbproj"));
        settings.save();
        let loaded = Settings::load(Some(path.clone()));
        assert_eq!(loaded.data.theme, ThemePreference::Light);
        assert_eq!(loaded.data.recent_projects.len(), 2);
        assert!(loaded.data.recent_projects[0].ends_with("a.wbproj"));
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(Settings::load(Some(path)).data, SettingsData::default());
        let _ = std::fs::remove_dir_all(dir);
    }
}
