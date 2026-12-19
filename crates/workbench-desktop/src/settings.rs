//! Small persisted preferences: theme, recent projects and the sidebar.
//!
//! Stored as JSON in `<config dir>/workbench-desktop/settings.json`, where
//! the config dir is the OS one (`~/Library/Application Support` on macOS,
//! `$XDG_CONFIG_HOME` on Linux, `%APPDATA%` on Windows). Reads never fail:
//! a missing or unreadable file gives the defaults. Smoke launches and tests
//! use [`Settings::ephemeral`], which never touches the disk.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Most recent projects remembered.
const MAX_RECENT: usize = 10;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    #[default]
    Dark,
    Light,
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
        let Some(path) = &self.path else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_vec_pretty(&self.data) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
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
