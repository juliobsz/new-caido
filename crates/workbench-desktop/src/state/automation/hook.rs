//! The proxy hook that applies enabled transform scripts and plugin hooks
//! to proxied traffic.
//!
//! Requests pass through every enabled transform script (with only the
//! request bound) and every plugin hook whose name does not start with
//! `response`; responses pass through the scripts again (with a copy of the
//! request) and the plugin hooks named `response…`. A script that fails
//! leaves the message unchanged. Edits are stored by the engine as derived
//! revisions applied by `automation`.

use std::sync::{Arc, Mutex};

use workbench_core::EngineHandle;
use workbench_core::automation::plugin::{ActionKind, PluginManager};
use workbench_core::automation::script::{Limits, Script, ScriptKind};
use workbench_core::engine::{HookAction, HookContext, HookFuture, HookId, ProxyHooks};
use workbench_core::net::{ParsedRequest, ParsedResponse};

use crate::state::AppState;

/// What the hook runs; replaced whenever scripts or plugins change.
#[derive(Default)]
pub(crate) struct HookPlan {
    scripts: Vec<Script>,
    /// (plugin id, hook name).
    plugin_hooks: Vec<(String, String)>,
}

impl HookPlan {
    fn is_empty(&self) -> bool {
        self.scripts.is_empty() && self.plugin_hooks.is_empty()
    }
}

pub(crate) struct AutomationHook {
    plan: Mutex<Arc<HookPlan>>,
    plugins: Mutex<Option<Arc<Mutex<PluginManager>>>>,
}

impl AutomationHook {
    fn plan(&self) -> Arc<HookPlan> {
        self.plan.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn manager(&self) -> Option<Arc<Mutex<PluginManager>>> {
        self.plugins
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

/// Hook registration on the current engine.
#[derive(Default)]
pub(crate) struct HookSlot {
    hook: Option<Arc<AutomationHook>>,
    registered: Option<(EngineHandle, HookId)>,
}

impl HookSlot {
    /// `Some(engine stopped)` while registered.
    pub(crate) fn registration_stopped(&self) -> Option<bool> {
        self.registered.as_ref().map(|(e, _)| e.is_stopped())
    }
}

impl ProxyHooks for AutomationHook {
    fn name(&self) -> &str {
        "automation"
    }

    fn on_request<'a>(
        &'a self,
        _ctx: &'a HookContext,
        request: &'a mut ParsedRequest,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            let plan = self.plan();
            for script in &plan.scripts {
                let mut copy = request.clone();
                if script.run(Some(&mut copy), None, Limits::default()).is_ok() {
                    *request = copy;
                }
            }
            if let Some(manager) = self.manager() {
                let mut manager = manager.lock().unwrap_or_else(|p| p.into_inner());
                for (id, name) in plan
                    .plugin_hooks
                    .iter()
                    .filter(|(_, n)| !n.starts_with("response"))
                {
                    let _ = manager.invoke(id, name, Some(request), None);
                }
            }
            HookAction::Continue
        })
    }

    fn on_response<'a>(
        &'a self,
        _ctx: &'a HookContext,
        request: &'a ParsedRequest,
        response: &'a mut ParsedResponse,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            let plan = self.plan();
            for script in &plan.scripts {
                let mut req = request.clone();
                let mut copy = response.clone();
                if script
                    .run(Some(&mut req), Some(&mut copy), Limits::default())
                    .is_ok()
                {
                    *response = copy;
                }
            }
            if let Some(manager) = self.manager() {
                let mut manager = manager.lock().unwrap_or_else(|p| p.into_inner());
                for (id, name) in plan
                    .plugin_hooks
                    .iter()
                    .filter(|(_, n)| n.starts_with("response"))
                {
                    let mut req = request.clone();
                    let _ = manager.invoke(id, name, Some(&mut req), Some(response));
                }
            }
            HookAction::Continue
        })
    }
}

impl AppState {
    /// Registers the automation hook on the running engine while there is
    /// something to run, and keeps its plan current.
    pub(crate) fn sync_automation_hook(&mut self) {
        let scripts: Vec<Script> = self
            .automation
            .scripts
            .store
            .scripts
            .iter()
            .filter(|s| s.enabled && s.kind == ScriptKind::Transform)
            .cloned()
            .collect();
        let plugin_hooks: Vec<(String, String)> = self
            .automation
            .plugins
            .installed
            .iter()
            .filter(|p| p.enabled)
            .flat_map(|p| {
                p.actions
                    .iter()
                    .filter(|(_, kind, sk)| {
                        *kind == ActionKind::Hook && *sk == ScriptKind::Transform
                    })
                    .map(|(name, _, _)| (p.manifest.id.clone(), name.clone()))
            })
            .collect();
        let plan = Arc::new(HookPlan {
            scripts,
            plugin_hooks,
        });
        let manager = self.automation.plugins.manager.clone();
        let slot = &mut self.automation.hook;
        let hook = slot
            .hook
            .get_or_insert_with(|| {
                Arc::new(AutomationHook {
                    plan: Mutex::new(Arc::new(HookPlan::default())),
                    plugins: Mutex::new(None),
                })
            })
            .clone();
        let empty = plan.is_empty();
        *hook.plan.lock().unwrap_or_else(|p| p.into_inner()) = plan;
        *hook.plugins.lock().unwrap_or_else(|p| p.into_inner()) = manager;

        let engine = self.core.engine_handle().filter(|e| !e.is_stopped());
        let slot = &mut self.automation.hook;
        if let Some((old, id)) = &slot.registered
            && (old.is_stopped() || empty)
        {
            if !old.is_stopped() {
                old.unregister_hook(*id);
            }
            slot.registered = None;
        }
        if !empty
            && slot.registered.is_none()
            && let Some(engine) = engine
        {
            let id = engine.register_hook(hook);
            slot.registered = Some((engine, id));
        }
    }

    /// Whether proxied traffic currently runs through scripts or plugins.
    pub(crate) fn automation_hook_active(&self) -> bool {
        self.automation.hook.registered.is_some()
    }
}
