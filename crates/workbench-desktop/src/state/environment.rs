//! Environments and `{{variable}}` substitution for the open project.
//!
//! The project's environments are one [`Environments`] document in the tool
//! store (`environment.sets/current`). The desktop uses its `global` scope
//! as "this project's environments"; the core's per-project scopes are kept
//! untouched for later. Secret values are stored as written (the tool store
//! is the project file) and only masked in the UI.
//!
//! Edits apply to the state at once and are written after a short debounce;
//! [`AppState::flush_environments`] writes pending edits before a project
//! switch.

use std::time::Duration;

use gpui_kit::*;
use workbench_core::tools::env::{Environment, Environments, Substitution, Variable};

use super::{AppState, ToastLevel};

pub(crate) const COLLECTION: &str = "environment.sets";
pub(crate) const DOCUMENT: &str = "current";
const SAVE_DELAY: Duration = Duration::from_millis(400);

#[derive(Default)]
pub(crate) struct EnvironmentState {
    pub(crate) envs: Environments,
    pub(crate) error: Option<String>,
    dirty: bool,
    save_task: Option<Task<()>>,
    /// Environment the page shows (not necessarily the active one).
    pub(crate) selected: Option<String>,
    /// Bumped on every change, so pages know when to refresh their inputs.
    pub(crate) revision: u64,
}

impl EnvironmentState {
    pub(crate) fn names(&self) -> Vec<String> {
        self.envs.global.environments.keys().cloned().collect()
    }

    pub(crate) fn active_name(&self) -> Option<&str> {
        self.envs.global.active.as_deref()
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Environment> {
        self.envs.global.environments.get(name)
    }

    /// Substitutes `{{name}}` references (and the `$uuid`, `$timestamp`,
    /// `$randomInt` helpers) with the active environment's values.
    pub(crate) fn substitute(&self, input: &[u8]) -> Substitution {
        self.envs.substitute(None, input)
    }
}

/// A `{{name}}` reference in a text: byte range and trimmed name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VariableRef {
    pub range: std::ops::Range<usize>,
    pub name: String,
}

/// Every `{{name}}` reference of `text` (escaped `\{{` ones excluded).
pub fn variable_refs(text: &str) -> Vec<VariableRef> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'{' && bytes[i + 1] == b'{' {
            let escaped = i > 0 && bytes[i - 1] == b'\\';
            if let Some(len) = text[i + 2..].find("}}") {
                let end = i + 2 + len + 2;
                let name = text[i + 2..end - 2].trim();
                if !escaped && !name.is_empty() && !name.contains(['{', '\n']) {
                    out.push(VariableRef {
                        range: i..end,
                        name: name.to_string(),
                    });
                }
                i = end;
                continue;
            }
            break;
        }
        i += 1;
    }
    out
}

/// Whether `name` is one of the built-in dynamic helpers.
pub fn is_dynamic(name: &str) -> bool {
    matches!(name, "$uuid" | "$timestamp" | "$randomInt")
}

impl AppState {
    /// Reads the project's environments from the tool store.
    pub(crate) fn load_environments(&mut self) {
        self.environment = EnvironmentState::default();
        let Ok(store) = self.core.tool_store() else {
            return;
        };
        match store.get::<Environments>(COLLECTION, DOCUMENT) {
            Ok(Some(envs)) => {
                self.environment.selected = envs
                    .global
                    .active
                    .clone()
                    .or_else(|| envs.global.environments.keys().next().cloned());
                self.environment.envs = envs;
            }
            Ok(None) => {}
            Err(err) => {
                self.environment.error = Some(format!("Could not load environments: {err}"))
            }
        }
    }

    /// Writes pending environment edits now and forgets the project's
    /// environments.
    pub(crate) fn reset_environments(&mut self) {
        self.flush_environments();
        self.environment = EnvironmentState::default();
    }

    /// Writes pending environment edits now.
    pub(crate) fn flush_environments(&mut self) {
        self.environment.save_task = None;
        if !self.environment.dirty {
            return;
        }
        self.environment.dirty = false;
        let Ok(store) = self.core.tool_store() else {
            return;
        };
        if let Err(err) = store.put(COLLECTION, DOCUMENT, &self.environment.envs) {
            self.environment.error = Some(format!("Could not save environments: {err}"));
        }
    }

    fn environments_changed(&mut self, cx: &mut Context<Self>) {
        self.environment.dirty = true;
        self.environment.revision += 1;
        let timer = cx.background_executor().timer(SAVE_DELAY);
        self.environment.save_task = Some(cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| {
                this.flush_environments();
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Creates an environment with a unique name based on `name`, selects
    /// it and makes it active when none is. Returns its name.
    pub fn env_add(&mut self, name: &str, cx: &mut Context<Self>) -> String {
        let base = name.trim();
        let base = if base.is_empty() { "Environment" } else { base };
        let mut name = base.to_string();
        let mut n = 2;
        while self.environment.get(&name).is_some() {
            name = format!("{base} {n}");
            n += 1;
        }
        let scope = &mut self.environment.envs.global;
        scope.environments.insert(
            name.clone(),
            Environment {
                name: name.clone(),
                variables: Vec::new(),
            },
        );
        if scope.active.is_none() {
            scope.active = Some(name.clone());
        }
        self.environment.selected = Some(name.clone());
        self.environments_changed(cx);
        name
    }

    /// Renames an environment. Refuses empty or taken names.
    pub fn env_rename(&mut self, old: &str, new: &str, cx: &mut Context<Self>) -> bool {
        let new = new.trim();
        if new.is_empty() || (new != old && self.environment.get(new).is_some()) {
            self.toast(
                ToastLevel::Warning,
                format!("An environment named “{new}” already exists."),
                cx,
            );
            return false;
        }
        let scope = &mut self.environment.envs.global;
        let Some(mut env) = scope.environments.remove(old) else {
            return false;
        };
        env.name = new.to_string();
        scope.environments.insert(new.to_string(), env);
        if scope.active.as_deref() == Some(old) {
            scope.active = Some(new.to_string());
        }
        if self.environment.selected.as_deref() == Some(old) {
            self.environment.selected = Some(new.to_string());
        }
        self.environments_changed(cx);
        true
    }

    pub fn env_delete(&mut self, name: &str, cx: &mut Context<Self>) {
        let scope = &mut self.environment.envs.global;
        if scope.environments.remove(name).is_none() {
            return;
        }
        if scope.active.as_deref() == Some(name) {
            scope.active = None;
        }
        if self.environment.selected.as_deref() == Some(name) {
            self.environment.selected = scope.environments.keys().next().cloned();
        }
        self.environments_changed(cx);
    }

    /// Makes `name` the active environment (`None`: no environment).
    pub fn env_set_active(&mut self, name: Option<&str>, cx: &mut Context<Self>) {
        let scope = &mut self.environment.envs.global;
        let name = name.filter(|n| scope.environments.contains_key(*n));
        if scope.active.as_deref() == name {
            return;
        }
        scope.active = name.map(str::to_string);
        self.environments_changed(cx);
    }

    /// Shows `name` on the Environment page.
    pub fn env_select(&mut self, name: &str, cx: &mut Context<Self>) {
        if self.environment.get(name).is_some() {
            self.environment.selected = Some(name.to_string());
            self.environment.revision += 1;
            cx.notify();
        }
    }

    /// Appends an empty variable to `env`.
    pub fn env_add_variable(&mut self, env: &str, cx: &mut Context<Self>) {
        let Some(environment) = self.environment.envs.global.environments.get_mut(env) else {
            return;
        };
        let mut name = "variable".to_string();
        let mut n = 2;
        while environment.variables.iter().any(|v| v.name == name) {
            name = format!("variable{n}");
            n += 1;
        }
        environment.variables.push(Variable {
            name,
            value: String::new(),
            secret: false,
        });
        self.environments_changed(cx);
    }

    /// Replaces variable `index` of `env`.
    pub fn env_set_variable(
        &mut self,
        env: &str,
        index: usize,
        variable: Variable,
        cx: &mut Context<Self>,
    ) {
        let Some(slot) = self
            .environment
            .envs
            .global
            .environments
            .get_mut(env)
            .and_then(|e| e.variables.get_mut(index))
        else {
            return;
        };
        if *slot == variable {
            return;
        }
        *slot = variable;
        self.environments_changed(cx);
    }

    pub fn env_remove_variable(&mut self, env: &str, index: usize, cx: &mut Context<Self>) {
        let Some(environment) = self.environment.envs.global.environments.get_mut(env) else {
            return;
        };
        if index < environment.variables.len() {
            environment.variables.remove(index);
            self.environments_changed(cx);
        }
    }

    /// Sets (or adds) `name` = `value` in the active environment, creating a
    /// "Default" environment when there is none.
    #[allow(dead_code)]
    pub fn env_put(&mut self, name: &str, value: &str, secret: bool, cx: &mut Context<Self>) {
        let active = match self.environment.active_name() {
            Some(active) => active.to_string(),
            None => {
                let created = self.env_add("Default", cx);
                self.env_set_active(Some(&created), cx);
                created
            }
        };
        if let Some(env) = self.environment.envs.global.environments.get_mut(&active) {
            env.set(Variable {
                name: name.to_string(),
                value: value.to_string(),
                secret,
            });
        }
        self.environments_changed(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::{is_dynamic, variable_refs};

    #[test]
    fn references_skip_escapes_and_report_ranges() {
        let text = "GET /{{ path }}?a=\\{{no}}&b={{token}} {{";
        let refs = variable_refs(text);
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].name, "path");
        assert_eq!(&text[refs[0].range.clone()], "{{ path }}");
        assert_eq!(refs[1].name, "token");
        assert!(is_dynamic("$uuid"));
        assert!(!is_dynamic("uuid"));
    }
}
