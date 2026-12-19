use std::sync::Arc;

use gpui_kit::*;
use workbench_core::rules::{Rule, RuleOperation, RulePart, RuleSet, RuleSetHook};
use workbench_core::{EngineHandle, HookId};

use super::AppState;

#[derive(Default)]
pub(crate) struct MatchReplaceState {
    pub set: RuleSet,
    pub hook: Option<Arc<RuleSetHook>>,
    pub hook_id: Option<HookId>,
    pub error: Option<String>,
    #[allow(dead_code)]
    pub selected: Option<usize>,
}

impl AppState {
    pub(crate) fn ensure_match_replace(&mut self) -> Option<Arc<RuleSetHook>> {
        if self.match_replace.hook.is_none() {
            let engine: EngineHandle = self.engine()?;
            let set = engine
                .tool_store()
                .get::<RuleSet>(
                    workbench_core::rules::RULES_COLLECTION,
                    workbench_core::rules::RULES_DOCUMENT,
                )
                .ok()
                .flatten()
                .unwrap_or_default();
            let (id, hook) = engine.register_match_replace(set.clone()).ok()?;
            self.match_replace.set = set;
            self.match_replace.hook_id = Some(id);
            self.match_replace.hook = Some(hook.clone());
        }
        self.match_replace.hook.clone()
    }

    pub(crate) fn add_match_rule(&mut self, cx: &mut Context<Self>) {
        let rule = Rule {
            id: format!("rule-{}", self.match_replace.set.rules.len() + 1),
            name: "New rule".into(),
            enabled: true,
            part: RulePart::RequestHeader,
            matcher: workbench_core::rules::Matcher::Literal("".into()),
            operation: RuleOperation::Replace("".into()),
            case_insensitive: false,
            condition: None,
        };
        self.match_replace.set.rules.push(rule);
        self.persist_match_rules(cx);
    }

    pub(crate) fn toggle_match_rule(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(rule) = self.match_replace.set.rules.get_mut(index) {
            rule.enabled = !rule.enabled;
        }
        self.persist_match_rules(cx);
    }

    pub(crate) fn delete_match_rule(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.match_replace.set.rules.len() {
            self.match_replace.set.rules.remove(index);
        }
        self.persist_match_rules(cx);
    }

    pub(crate) fn load_match_presets(&mut self, cx: &mut Context<Self>) {
        for preset in workbench_core::rules::RuleSet::presets() {
            if !self
                .match_replace
                .set
                .rules
                .iter()
                .any(|rule| rule.id == preset.id)
            {
                self.match_replace.set.rules.push(preset);
            }
        }
        self.persist_match_rules(cx);
    }

    fn persist_match_rules(&mut self, cx: &mut Context<Self>) {
        if let Some(hook) = self.ensure_match_replace() {
            match hook.replace(self.match_replace.set.clone()) {
                Ok(()) => {
                    if let Some(engine) = self.engine()
                        && let Err(error) = hook.save(&engine.tool_store())
                    {
                        self.match_replace.error = Some(error.to_string());
                    }
                }
                Err(error) => self.match_replace.error = Some(error.to_string()),
            }
        }
        cx.notify();
    }
}
