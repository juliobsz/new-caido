//! Installed plugins (`workbench_core::automation::plugin`), the local
//! catalog, plugin commands and safe mode.
//!
//! The project's `PluginState` snapshot persists in the tool store. Safe
//! mode is a host preference in the app settings and is never read from a
//! project. Without a catalog file configured, the bundled example plugins
//! are written to the app data directory as a checksummed local catalog.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gpui_kit::*;
use workbench_core::automation::plugin::{
    ActionKind, Capability, Catalog, Grants, Manifest, Package, PluginManager, PluginState,
};
use workbench_core::automation::script::{ScriptKind, ScriptOutput};

use super::Target;
use crate::pages::PageId;
use crate::state::{AppState, ToastLevel};

pub(crate) const COLLECTION: &str = "plugins.state";
pub(crate) const DOCUMENT: &str = "current";

/// The bundled example packages: (id, manifest, entry).
const EXAMPLES: [(&str, &str, &str); 2] = [
    (
        "add-request-id-header",
        include_str!(
            "../../../../workbench-core/src/automation/plugin/examples/add-request-id-header/manifest.json"
        ),
        include_str!(
            "../../../../workbench-core/src/automation/plugin/examples/add-request-id-header/main.rhai"
        ),
    ),
    (
        "highlight-api-keys",
        include_str!(
            "../../../../workbench-core/src/automation/plugin/examples/highlight-api-keys/manifest.json"
        ),
        include_str!(
            "../../../../workbench-core/src/automation/plugin/examples/highlight-api-keys/main.rhai"
        ),
    ),
];

pub(crate) fn app_version() -> semver::Version {
    semver::Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(semver::Version::new(0, 0, 0))
}

pub(crate) fn capability_label(c: Capability) -> &'static str {
    match c {
        Capability::ReadTraffic => "Read traffic",
        Capability::ModifyTraffic => "Modify traffic",
        Capability::SendRequests => "Send requests",
        Capability::UiCommands => "Commands",
        Capability::Storage => "Storage",
    }
}

/// One installed plugin as listed.
#[derive(Clone, Debug)]
pub(crate) struct InstalledPlugin {
    pub manifest: Manifest,
    pub enabled: bool,
    pub can_roll_back: bool,
    /// Registered actions (only while enabled and not in safe mode).
    pub actions: Vec<(String, ActionKind, ScriptKind)>,
}

/// One catalog entry with its install status.
#[derive(Clone, Debug)]
pub(crate) struct CatalogItem {
    pub id: String,
    pub version: semver::Version,
    pub installed: Option<semver::Version>,
    pub remote: bool,
    pub index: usize,
}

/// Output of the last plugin command.
#[derive(Clone, Debug)]
pub(crate) struct CommandOutput {
    pub title: String,
    pub target: String,
    pub lines: Vec<String>,
    pub failed: bool,
}

#[derive(Default)]
pub(crate) struct PluginsState {
    pub(crate) manager: Option<Arc<Mutex<PluginManager>>>,
    pub(crate) installed: Vec<InstalledPlugin>,
    pub(crate) error: Option<String>,
    pub(crate) catalog: Option<(PathBuf, Catalog)>,
    pub(crate) catalog_error: Option<String>,
    pub(crate) output: Option<CommandOutput>,
    pub(crate) picking: bool,
    writer: super::LatestWriter,
}

impl AppState {
    fn plugin_manager(&self) -> Option<Arc<Mutex<PluginManager>>> {
        self.automation.plugins.manager.clone()
    }

    pub fn plugin_safe_mode(&self) -> bool {
        self.settings.data.plugin_safe_mode
    }

    pub(crate) fn load_plugins(&mut self, cx: &mut Context<Self>) {
        let safe = self.plugin_safe_mode();
        let stored = self
            .core
            .tool_store()
            .map_err(|e| e.to_string())
            .and_then(|s| {
                s.get::<PluginState>(COLLECTION, DOCUMENT)
                    .map_err(|e| e.to_string())
            });
        let plugins = &mut self.automation.plugins;
        let manager = match stored {
            Ok(Some(state)) => match PluginManager::restore(app_version(), safe, state.clone()) {
                Ok(manager) => manager,
                Err(err) => {
                    plugins.error = Some(format!(
                        "Installed plugins could not be activated: {err}. Turn on safe mode to manage them."
                    ));
                    PluginManager::restore(app_version(), true, state)
                        .unwrap_or_else(|_| PluginManager::new(app_version(), true))
                }
            },
            Ok(None) => PluginManager::new(app_version(), safe),
            Err(err) => {
                plugins.error = Some(format!("Could not read plugins: {err}"));
                PluginManager::new(app_version(), safe)
            }
        };
        plugins.manager = Some(Arc::new(Mutex::new(manager)));
        self.refresh_plugin_list();
        self.load_catalog(cx);
    }

    fn refresh_plugin_list(&mut self) {
        let Some(manager) = self.plugin_manager() else {
            self.automation.plugins.installed.clear();
            return;
        };
        let manager = manager.lock().unwrap_or_else(|p| p.into_inner());
        let snapshot = serde_json::to_value(manager.snapshot()).unwrap_or_default();
        self.automation.plugins.installed = manager
            .installed()
            .map(|(manifest, enabled, _)| InstalledPlugin {
                manifest: manifest.clone(),
                enabled,
                can_roll_back: snapshot
                    .get(&manifest.id)
                    .and_then(|slot| slot.get("previous"))
                    .is_some_and(|p| !p.is_null()),
                actions: manager
                    .actions(&manifest.id)
                    .map(|a| (a.name.clone(), a.kind, a.script_kind))
                    .collect(),
            })
            .collect();
    }

    /// Persists the manager snapshot and refreshes the list.
    fn plugins_changed(&mut self, cx: &mut Context<Self>) {
        self.refresh_plugin_list();
        if let (Some(manager), Ok(store)) = (self.plugin_manager(), self.core.tool_store()) {
            let snapshot = manager.lock().unwrap_or_else(|p| p.into_inner()).snapshot();
            self.automation
                .plugins
                .writer
                .write(store, COLLECTION, DOCUMENT, &snapshot, cx);
        }
        self.sync_automation_hook();
        cx.notify();
    }

    fn with_manager(
        &mut self,
        cx: &mut Context<Self>,
        success: impl Into<SharedString>,
        f: impl FnOnce(&mut PluginManager) -> Result<(), String>,
    ) -> bool {
        let Some(manager) = self.plugin_manager() else {
            return false;
        };
        let result = f(&mut manager.lock().unwrap_or_else(|p| p.into_inner()));
        match result {
            Ok(()) => {
                self.automation.plugins.error = None;
                self.plugins_changed(cx);
                self.toast(ToastLevel::Success, success, cx);
                true
            }
            Err(err) => {
                self.toast(
                    ToastLevel::Error,
                    format!("Plugin action failed: {err}"),
                    cx,
                );
                cx.notify();
                false
            }
        }
    }

    /// Installs a package directory or zip (disabled until enabled).
    pub fn install_plugin_from(&mut self, path: &Path, cx: &mut Context<Self>) -> bool {
        let package = match Package::from_path(path) {
            Ok(p) => p,
            Err(err) => {
                self.toast(
                    ToastLevel::Error,
                    format!("Not a plugin package: {err}"),
                    cx,
                );
                return false;
            }
        };
        let name = package.manifest().name.clone();
        self.with_manager(
            cx,
            format!("Installed {name}. Enable it to grant its capabilities."),
            |m| m.install(package),
        )
    }

    /// Updates an installed plugin from a newer package, granting the
    /// capabilities the new version requests.
    pub fn update_plugin_from(&mut self, id: &str, path: &Path, cx: &mut Context<Self>) -> bool {
        let package = match Package::from_path(path) {
            Ok(p) => p,
            Err(err) => {
                self.toast(
                    ToastLevel::Error,
                    format!("Not a plugin package: {err}"),
                    cx,
                );
                return false;
            }
        };
        let approval = package.manifest().capabilities.clone();
        let version = package.manifest().version.clone();
        let id = id.to_string();
        self.with_manager(cx, format!("Updated to {version}."), move |m| {
            m.update(&id, package, Some(approval))
        })
    }

    pub fn prompt_install_plugin(&mut self, update: Option<String>, cx: &mut Context<Self>) {
        if self.automation.plugins.picking {
            return;
        }
        self.automation.plugins.picking = true;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: true,
            multiple: false,
            prompt: Some("Choose a plugin folder or .zip".into()),
        });
        cx.spawn(async move |this, cx| {
            let choice = rx.await;
            this.update(cx, |this, cx| {
                this.automation.plugins.picking = false;
                if let Ok(Ok(Some(paths))) = choice
                    && let Some(path) = paths.first()
                {
                    match &update {
                        Some(id) => {
                            this.update_plugin_from(id, path, cx);
                        }
                        None => {
                            this.install_plugin_from(path, cx);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Enables a plugin, granting exactly the capabilities it requests.
    pub fn enable_plugin(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let grants: Grants = self
            .automation
            .plugins
            .installed
            .iter()
            .find(|p| p.manifest.id == id)
            .map(|p| p.manifest.capabilities.clone())
            .unwrap_or_default();
        let id = id.to_string();
        self.with_manager(cx, "Plugin enabled.", move |m| m.enable(&id, grants))
    }

    pub fn disable_plugin(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let id = id.to_string();
        self.with_manager(cx, "Plugin disabled.", move |m| m.disable(&id))
    }

    pub fn uninstall_plugin(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let id = id.to_string();
        self.with_manager(cx, "Plugin uninstalled.", move |m| m.uninstall(&id))
    }

    pub fn rollback_plugin(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let id = id.to_string();
        self.with_manager(cx, "Rolled back to the previous version.", move |m| {
            m.rollback(&id)
        })
    }

    /// Turns safe mode on or off (a host preference).
    pub fn set_plugin_safe_mode(&mut self, safe: bool, cx: &mut Context<Self>) {
        self.settings.data.plugin_safe_mode = safe;
        self.settings.save();
        if let Some(manager) = self.plugin_manager() {
            let result = manager
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .set_safe_mode(safe);
            if let Err(err) = result {
                self.automation.plugins.error = Some(err);
            }
        }
        self.refresh_plugin_list();
        self.sync_automation_hook();
        self.toast(
            ToastLevel::Info,
            if safe {
                "Safe mode on: plugins don't register or run."
            } else {
                "Safe mode off: enabled plugins run again."
            },
            cx,
        );
    }

    // --- catalog -------------------------------------------------------------

    /// Path of the catalog file in use.
    pub(crate) fn catalog_path(&self) -> PathBuf {
        self.settings
            .data
            .plugin_catalog
            .clone()
            .unwrap_or_else(|| {
                self.settings
                    .data_dir()
                    .join("plugin-catalog")
                    .join("catalog.json")
            })
    }

    /// Reads the catalog file (writing the bundled one first if it is the
    /// default and missing) off the UI thread.
    pub fn load_catalog(&mut self, cx: &mut Context<Self>) {
        let path = self.catalog_path();
        let bundled = self.settings.data.plugin_catalog.is_none();
        let work = cx.background_executor().spawn(async move {
            if bundled {
                write_bundled_catalog(&path)?;
            }
            let json = std::fs::read_to_string(&path)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            Catalog::from_json(&json).map(|c| (path, c))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(catalog) => {
                        this.automation.plugins.catalog = Some(catalog);
                        this.automation.plugins.catalog_error = None;
                    }
                    Err(err) => {
                        this.automation.plugins.catalog = None;
                        this.automation.plugins.catalog_error = Some(err);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn prompt_catalog_path(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose a catalog.json".into()),
        });
        cx.spawn(async move |this, cx| {
            let choice = rx.await;
            this.update(cx, |this, cx| {
                if let Ok(Ok(Some(paths))) = choice
                    && let Some(path) = paths.first()
                {
                    this.set_catalog_path(Some(path.clone()), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Uses `path` as the catalog (`None`: the bundled examples).
    pub fn set_catalog_path(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
        self.settings.data.plugin_catalog = path;
        self.settings.save();
        self.load_catalog(cx);
    }

    pub(crate) fn catalog_items(&self) -> Vec<CatalogItem> {
        let Some((_, catalog)) = &self.automation.plugins.catalog else {
            return Vec::new();
        };
        catalog
            .packages
            .iter()
            .enumerate()
            .map(|(index, entry)| CatalogItem {
                id: entry.id.clone(),
                version: entry.version.clone(),
                installed: self
                    .automation
                    .plugins
                    .installed
                    .iter()
                    .find(|p| p.manifest.id == entry.id)
                    .map(|p| p.manifest.version.clone()),
                remote: entry.path.is_none(),
                index,
            })
            .collect()
    }

    /// Installs (or updates to) a catalog entry after verifying its
    /// checksum.
    pub fn install_catalog_entry(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        let Some((path, catalog)) = self.automation.plugins.catalog.clone() else {
            return false;
        };
        let Some(entry) = catalog.packages.get(index).cloned() else {
            return false;
        };
        let root = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let package = match entry.verified_path(&root) {
            Ok(p) => p,
            Err(err) => {
                self.toast(
                    ToastLevel::Error,
                    format!("Catalog package refused: {err}"),
                    cx,
                );
                return false;
            }
        };
        let installed = self
            .automation
            .plugins
            .installed
            .iter()
            .any(|p| p.manifest.id == entry.id);
        let version = entry.version.clone();
        if installed {
            let approval = package.manifest().capabilities.clone();
            let id = entry.id.clone();
            self.with_manager(
                cx,
                format!("Updated {id} to {version} (checksum verified)."),
                move |m| m.update(&id, package, Some(approval)),
            )
        } else {
            self.with_manager(
                cx,
                format!("Installed {} {version} (checksum verified).", entry.id),
                move |m| m.install(package),
            )
        }
    }

    // --- commands --------------------------------------------------------------

    /// Commands of enabled plugins: (plugin id, plugin name, action name).
    pub fn plugin_commands(&self) -> Vec<(String, String, String)> {
        self.automation
            .plugins
            .installed
            .iter()
            .flat_map(|p| {
                p.actions
                    .iter()
                    .filter(|(_, kind, _)| *kind == ActionKind::Command)
                    .map(|(name, _, _)| {
                        (p.manifest.id.clone(), p.manifest.name.clone(), name.clone())
                    })
            })
            .collect()
    }

    /// Runs a plugin command on the selected exchange (or the newest one
    /// sent to the plugins page, or the sample request).
    pub fn run_plugin_command(&mut self, id: &str, action: &str, cx: &mut Context<Self>) {
        let target = self.run_target(PageId::Plugins, None);
        self.run_plugin_command_on(id, action, target, cx);
    }

    pub(crate) fn run_plugin_command_on(
        &mut self,
        id: &str,
        action: &str,
        target: Target,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.plugin_manager() else {
            return;
        };
        let (mut request, mut response) = match target.parsed() {
            Ok(parsed) => parsed,
            Err(err) => {
                self.toast(ToastLevel::Error, err, cx);
                return;
            }
        };
        let result = manager.lock().unwrap_or_else(|p| p.into_inner()).invoke(
            id,
            action,
            Some(&mut request),
            response.as_mut(),
        );
        let name = self
            .automation
            .plugins
            .installed
            .iter()
            .find(|p| p.manifest.id == id)
            .map(|p| p.manifest.name.clone())
            .unwrap_or_else(|| id.to_string());
        let (lines, failed) = match result {
            Ok(invocation) => {
                let mut lines: Vec<String> = match invocation.result.output {
                    ScriptOutput::Notes(notes) if notes.is_empty() => vec!["No findings.".into()],
                    ScriptOutput::Notes(notes) => notes
                        .into_iter()
                        .map(|n| match n.color {
                            Some(c) => format!("[{c}] {}", n.text),
                            None => n.text,
                        })
                        .collect(),
                    ScriptOutput::Filter(m) => vec![format!("Filter matched: {m}")],
                    ScriptOutput::Transformed => vec!["The command edited the message.".into()],
                };
                lines.extend(
                    invocation
                        .result
                        .log
                        .into_iter()
                        .map(|l| format!("log: {l}")),
                );
                if invocation.send_requested {
                    lines.push("The plugin asked to send the request (not sent from here).".into());
                }
                (lines, false)
            }
            Err(err) => (vec![err.to_string()], true),
        };
        let summary = lines.first().cloned().unwrap_or_default();
        self.automation.plugins.output = Some(CommandOutput {
            title: format!("{name} — {action}"),
            target: target.label,
            lines,
            failed,
        });
        self.plugins_changed(cx);
        self.toast(
            if failed {
                ToastLevel::Error
            } else {
                ToastLevel::Info
            },
            format!("{action}: {summary}"),
            cx,
        );
    }
}

/// Writes the bundled example plugins and a checksummed `catalog.json`
/// listing them next to `catalog`.
pub(crate) fn write_bundled_catalog(catalog: &Path) -> Result<(), String> {
    let root = catalog
        .parent()
        .ok_or_else(|| "the catalog path has no directory".to_string())?;
    let mut entries = Vec::new();
    for (id, manifest, entry) in EXAMPLES {
        let dir = root.join(id);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        std::fs::write(dir.join("manifest.json"), manifest).map_err(|e| e.to_string())?;
        std::fs::write(dir.join("main.rhai"), entry).map_err(|e| e.to_string())?;
        let package = Package::from_path(&dir)?;
        entries.push(serde_json::json!({
            "id": id,
            "version": package.manifest().version.to_string(),
            "sha256": package.directory_sha256()?,
            "path": id,
            "url": null,
        }));
    }
    let json = serde_json::to_string_pretty(&serde_json::json!({ "packages": entries }))
        .map_err(|e| e.to_string())?;
    std::fs::write(catalog, json).map_err(|e| e.to_string())
}

/// Capabilities in display order.
pub(crate) fn capability_list(grants: &BTreeSet<Capability>) -> Vec<&'static str> {
    grants.iter().map(|c| capability_label(*c)).collect()
}
