//! Match & Replace rules for proxied HTTP messages.

use std::sync::{Arc, RwLock};

use regex::bytes::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::automation::script::{Limits, Script, ScriptKind};
use crate::engine::{HookAction, HookContext, HookFuture, ProxyHooks};
use crate::net::{HeaderList, ParsedRequest, ParsedResponse};

pub const RULES_COLLECTION: &str = "rules.match_replace";
pub const RULES_DOCUMENT: &str = "rules";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RulePart {
    #[default]
    RequestFirstLine,
    RequestHeader,
    RequestBody,
    ResponseFirstLine,
    ResponseHeader,
    ResponseBody,
    AnyRequest,
    AnyResponse,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Matcher {
    Literal(String),
    Regex(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleOperation {
    Replace(String),
    AddHeader { name: String, value: String },
    RemoveHeader { name: String },
    Script(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub part: RulePart,
    pub matcher: Matcher,
    pub operation: RuleOperation,
    #[serde(default)]
    pub case_insensitive: bool,
    #[serde(default)]
    pub condition: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleSet {
    pub rules: Vec<Rule>,
}

impl RuleSet {
    pub fn new(rules: Vec<Rule>) -> Self {
        Self { rules }
    }
    pub fn hook(self) -> Result<RuleSetHook, ValidationError> {
        RuleSetHook::new(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationError {
    pub rule_id: Option<String>,
    pub field: String,
    pub message: String,
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(id) = &self.rule_id {
            write!(f, "rule {id}, {}: {}", self.field, self.message)
        } else {
            write!(f, "{}: {}", self.field, self.message)
        }
    }
}
impl std::error::Error for ValidationError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewResult {
    pub result: Vec<u8>,
    pub applied_rule_ids: Vec<String>,
    pub ranges: Vec<std::ops::Range<usize>>,
}

#[derive(Clone, Debug)]
struct CompiledRule {
    rule: Rule,
    regex: Option<Regex>,
}

impl CompiledRule {
    fn compile(rule: &Rule) -> Result<Self, ValidationError> {
        if rule.id.trim().is_empty() {
            return Err(err(rule, "id", "must not be empty"));
        }
        if rule.name.trim().is_empty() {
            return Err(err(rule, "name", "must not be empty"));
        }
        let regex = match &rule.matcher {
            Matcher::Literal(_) => None,
            Matcher::Regex(pattern) => Some(
                RegexBuilder::new(pattern)
                    .case_insensitive(rule.case_insensitive)
                    .build()
                    .map_err(|e| err(rule, "matcher", e.to_string()))?,
            ),
        };
        if let RuleOperation::Script(source) = &rule.operation {
            crate::automation::script::validate(source)
                .map_err(|e| err(rule, "operation", e.to_string()))?;
        }
        if let Some(condition) = &rule.condition {
            crate::tools::query::Query::compile(condition)
                .map_err(|e| err(rule, "condition", e.to_string()))?;
        }
        Ok(Self {
            rule: rule.clone(),
            regex,
        })
    }
}

fn err(rule: &Rule, field: &str, message: impl Into<String>) -> ValidationError {
    ValidationError {
        rule_id: Some(rule.id.clone()),
        field: field.into(),
        message: message.into(),
    }
}

fn replace_bytes(compiled: &CompiledRule, input: &[u8]) -> (Vec<u8>, Vec<std::ops::Range<usize>>) {
    match (&compiled.rule.matcher, &compiled.regex) {
        (Matcher::Literal(needle), None) => {
            let hay = if compiled.rule.case_insensitive {
                String::from_utf8_lossy(input)
                    .to_ascii_lowercase()
                    .into_bytes()
            } else {
                input.to_vec()
            };
            let needle_bytes = if compiled.rule.case_insensitive {
                needle.to_ascii_lowercase().into_bytes()
            } else {
                needle.as_bytes().to_vec()
            };
            if needle_bytes.is_empty() {
                return (input.to_vec(), Vec::new());
            }
            let mut out = Vec::with_capacity(input.len());
            let mut ranges = Vec::new();
            let mut cursor = 0;
            while let Some(found) = hay[cursor..]
                .windows(needle_bytes.len())
                .position(|w| w == needle_bytes)
            {
                let start = cursor + found;
                out.extend_from_slice(&input[cursor..start]);
                let replacement = match &compiled.rule.operation {
                    RuleOperation::Replace(v) => v.as_bytes(),
                    _ => &[],
                };
                out.extend_from_slice(replacement);
                ranges.push(start..start + needle_bytes.len());
                cursor = start + needle_bytes.len();
            }
            out.extend_from_slice(&input[cursor..]);
            (out, ranges)
        }
        (_, Some(regex)) => {
            let replacement = match &compiled.rule.operation {
                RuleOperation::Replace(v) => v.as_str(),
                _ => "",
            };
            let mut ranges = Vec::new();
            for m in regex.find_iter(input) {
                ranges.push(m.start()..m.end());
            }
            (
                regex
                    .replace_all(input, replacement.as_bytes())
                    .into_owned(),
                ranges,
            )
        }
        _ => (input.to_vec(), Vec::new()),
    }
}

fn rewrite_headers(
    headers: &mut HeaderList,
    compiled: &CompiledRule,
) -> Vec<std::ops::Range<usize>> {
    match &compiled.rule.operation {
        RuleOperation::AddHeader { name, value } => {
            headers.append(name.clone(), value.clone());
            Vec::new()
        }
        RuleOperation::RemoveHeader { name } => {
            for name in name
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                headers.remove(name);
            }
            Vec::new()
        }
        _ => {
            let mut ranges = Vec::new();
            for (_, value) in &mut headers.0 {
                let (next, mut found) = replace_bytes(compiled, value.as_bytes());
                if next != value.as_bytes() {
                    *value = String::from_utf8_lossy(&next).into_owned();
                    ranges.append(&mut found);
                }
            }
            ranges
        }
    }
}

fn apply_request(
    compiled: &CompiledRule,
    request: &mut ParsedRequest,
) -> (bool, Vec<std::ops::Range<usize>>) {
    let before = request.clone();
    let mut ranges = Vec::new();
    if let RuleOperation::Script(source) = &compiled.rule.operation {
        let script = Script {
            name: compiled.rule.name.clone(),
            kind: ScriptKind::Transform,
            source: source.clone(),
            enabled: true,
        };
        let _ = script.run(Some(request), None, Limits::default());
        return (*request != before, ranges);
    }
    match compiled.rule.part {
        RulePart::RequestFirstLine => {
            if let RuleOperation::Replace(_) = compiled.rule.operation {
                let (method, _) = replace_bytes(compiled, request.method.as_bytes());
                let (target, mut r) = replace_bytes(compiled, request.target.as_bytes());
                request.method = String::from_utf8_lossy(&method).into_owned();
                request.target = String::from_utf8_lossy(&target).into_owned();
                ranges.append(&mut r);
            }
        }
        RulePart::RequestHeader => ranges = rewrite_headers(&mut request.headers, compiled),
        RulePart::RequestBody => {
            let (body, r) = replace_bytes(compiled, &request.body);
            request.body = body;
            ranges = r;
        }
        RulePart::AnyRequest => {
            if let RuleOperation::Replace(_) = compiled.rule.operation {
                let (target, r) = replace_bytes(compiled, request.target.as_bytes());
                request.target = String::from_utf8_lossy(&target).into_owned();
                ranges = r;
            }
            let (body, mut r) = replace_bytes(compiled, &request.body);
            request.body = body;
            ranges.append(&mut r);
            ranges.extend(rewrite_headers(&mut request.headers, compiled));
        }
        _ => {}
    }
    request.fix_content_length();
    (*request != before, ranges)
}

fn apply_response(
    compiled: &CompiledRule,
    response: &mut ParsedResponse,
) -> (bool, Vec<std::ops::Range<usize>>) {
    let before = response.clone();
    let mut ranges = Vec::new();
    if let RuleOperation::Script(source) = &compiled.rule.operation {
        let script = Script {
            name: compiled.rule.name.clone(),
            kind: ScriptKind::Transform,
            source: source.clone(),
            enabled: true,
        };
        let _ = script.run(None, Some(response), Limits::default());
        return (*response != before, ranges);
    }
    match compiled.rule.part {
        RulePart::ResponseFirstLine => {
            if let RuleOperation::Replace(_) = compiled.rule.operation {
                let (reason, r) = replace_bytes(compiled, response.reason.as_bytes());
                response.reason = String::from_utf8_lossy(&reason).into_owned();
                ranges = r;
            }
        }
        RulePart::ResponseHeader => ranges = rewrite_headers(&mut response.headers, compiled),
        RulePart::ResponseBody => {
            let (body, r) = replace_bytes(compiled, &response.body);
            response.body = body;
            ranges = r;
        }
        RulePart::AnyResponse => {
            let (body, r) = replace_bytes(compiled, &response.body);
            response.body = body;
            ranges = r;
            ranges.extend(rewrite_headers(&mut response.headers, compiled));
        }
        _ => {}
    }
    if !response.body.is_empty() || response.headers.get("content-length").is_some() {
        response
            .headers
            .set("Content-Length", response.body.len().to_string());
    }
    (*response != before, ranges)
}

fn condition_matches(
    condition: &Option<String>,
    request: Option<&ParsedRequest>,
    response: Option<&ParsedResponse>,
) -> bool {
    let Some(condition) = condition.as_deref() else {
        return true;
    };
    condition.split(" and ").all(|term| {
        let parts: Vec<_> = term
            .trim()
            .trim_matches(['(', ')'])
            .splitn(3, char::is_whitespace)
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() < 3 {
            return true;
        }
        let actual = match (parts[0].to_ascii_lowercase().as_str(), request, response) {
            ("req.method", Some(req), _) => req.method.clone(),
            ("req.host", Some(req), _) => req.host().unwrap_or_default().to_string(),
            ("req.path", Some(req), _) => req.path().to_string(),
            ("resp.status", _, Some(resp)) => resp.status.to_string(),
            _ => String::new(),
        };
        let expected = parts[2].trim_matches(['\'', '"']);
        match parts[1].to_ascii_lowercase().as_str() {
            "=" | "eq" => actual.eq_ignore_ascii_case(expected),
            "!=" | "ne" => !actual.eq_ignore_ascii_case(expected),
            "contains" | "cont" => actual
                .to_ascii_lowercase()
                .contains(&expected.to_ascii_lowercase()),
            _ => false,
        }
    })
}

impl RuleSet {
    pub fn validate(&self) -> Result<(), ValidationError> {
        let mut ids = std::collections::HashSet::new();
        for rule in &self.rules {
            if !ids.insert(&rule.id) {
                return Err(err(rule, "id", "must be unique within the rule set"));
            }
            CompiledRule::compile(rule)?;
        }
        Ok(())
    }
    pub fn presets() -> Vec<Rule> {
        vec![
            Rule {
                id: "strip-cache-validators".into(),
                name: "Strip caching validators".into(),
                enabled: false,
                part: RulePart::RequestHeader,
                matcher: Matcher::Regex("^(if-none-match|if-modified-since)$".into()),
                operation: RuleOperation::RemoveHeader {
                    name: "If-None-Match".into(),
                },
                case_insensitive: true,
                condition: None,
            },
            Rule {
                id: "strip-accept-encoding".into(),
                name: "Strip Accept-Encoding".into(),
                enabled: false,
                part: RulePart::RequestHeader,
                matcher: Matcher::Literal("".into()),
                operation: RuleOperation::RemoveHeader {
                    name: "Accept-Encoding".into(),
                },
                case_insensitive: false,
                condition: None,
            },
            Rule {
                id: "custom-user-agent".into(),
                name: "Custom User-Agent".into(),
                enabled: false,
                part: RulePart::RequestHeader,
                matcher: Matcher::Literal("".into()),
                operation: RuleOperation::AddHeader {
                    name: "User-Agent".into(),
                    value: "workbench".into(),
                },
                case_insensitive: false,
                condition: None,
            },
            Rule {
                id: "remove-csp".into(),
                name: "Remove CSP response header".into(),
                enabled: false,
                part: RulePart::ResponseHeader,
                matcher: Matcher::Literal("".into()),
                operation: RuleOperation::RemoveHeader {
                    name: "Content-Security-Policy".into(),
                },
                case_insensitive: false,
                condition: None,
            },
            Rule {
                id: "reveal-hidden-fields".into(),
                name: "Reveal hidden form fields".into(),
                enabled: false,
                part: RulePart::ResponseBody,
                matcher: Matcher::Regex("type=[\\\"']hidden[\\\"']".into()),
                operation: RuleOperation::Replace("type=\"text\"".into()),
                case_insensitive: true,
                condition: None,
            },
        ]
    }
}

/// A live, persistable ordered rule hook.
pub struct RuleSetHook {
    set: Arc<RwLock<RuleSet>>,
    compiled: Arc<RwLock<Vec<CompiledRule>>>,
}

pub type MatchReplaceHook = RuleSetHook;

impl RuleSetHook {
    pub fn new(set: RuleSet) -> Result<Self, ValidationError> {
        set.validate()?;
        let compiled = set
            .rules
            .iter()
            .filter(|r| r.enabled)
            .map(CompiledRule::compile)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            set: Arc::new(RwLock::new(set)),
            compiled: Arc::new(RwLock::new(compiled)),
        })
    }
    pub fn rules(&self) -> RuleSet {
        self.set.read().unwrap_or_else(|p| p.into_inner()).clone()
    }
    pub fn replace(&self, set: RuleSet) -> Result<(), ValidationError> {
        set.validate()?;
        let compiled = set
            .rules
            .iter()
            .filter(|r| r.enabled)
            .map(CompiledRule::compile)
            .collect::<Result<Vec<_>, _>>()?;
        *self.set.write().unwrap_or_else(|p| p.into_inner()) = set;
        *self.compiled.write().unwrap_or_else(|p| p.into_inner()) = compiled;
        Ok(())
    }
    pub fn save(
        &self,
        store: &crate::project::ToolStore,
    ) -> Result<(), crate::project::ToolStoreError> {
        store.put(RULES_COLLECTION, RULES_DOCUMENT, &self.rules())
    }
    pub fn load(
        store: &crate::project::ToolStore,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Self::new(
            store
                .get(RULES_COLLECTION, RULES_DOCUMENT)?
                .unwrap_or_default(),
        )?)
    }
    fn transform_request(&self, request: &mut ParsedRequest) -> bool {
        let mut changed = false;
        for rule in self
            .compiled
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
        {
            if matches!(
                rule.rule.part,
                RulePart::ResponseFirstLine
                    | RulePart::ResponseHeader
                    | RulePart::ResponseBody
                    | RulePart::AnyResponse
            ) {
                continue;
            }
            if !condition_matches(&rule.rule.condition, Some(request), None) {
                continue;
            }
            let (did, _) = apply_request(rule, request);
            changed |= did;
        }
        changed
    }
    fn transform_response(&self, request: &ParsedRequest, response: &mut ParsedResponse) -> bool {
        let mut changed = false;
        for rule in self
            .compiled
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
        {
            if matches!(
                rule.rule.part,
                RulePart::RequestFirstLine
                    | RulePart::RequestHeader
                    | RulePart::RequestBody
                    | RulePart::AnyRequest
            ) {
                continue;
            }
            if !condition_matches(&rule.rule.condition, Some(request), Some(response)) {
                continue;
            }
            let (did, _) = apply_response(rule, response);
            changed |= did;
        }
        changed
    }
}

impl ProxyHooks for RuleSetHook {
    fn name(&self) -> &str {
        "match-replace"
    }
    fn wants_requests(&self) -> bool {
        self.compiled
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|r| {
                matches!(
                    r.rule.part,
                    RulePart::RequestFirstLine
                        | RulePart::RequestHeader
                        | RulePart::RequestBody
                        | RulePart::AnyRequest
                )
            })
    }
    fn wants_responses(&self) -> bool {
        self.compiled
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|r| {
                matches!(
                    r.rule.part,
                    RulePart::ResponseFirstLine
                        | RulePart::ResponseHeader
                        | RulePart::ResponseBody
                        | RulePart::AnyResponse
                )
            })
    }
    fn on_request<'a>(
        &'a self,
        _ctx: &'a HookContext,
        request: &'a mut ParsedRequest,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            self.transform_request(request);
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
            self.transform_response(request, response);
            HookAction::Continue
        })
    }
}

impl crate::engine::EngineHandle {
    pub fn register_match_replace(
        &self,
        rules: RuleSet,
    ) -> Result<(crate::engine::HookId, Arc<RuleSetHook>), ValidationError> {
        let hook = Arc::new(RuleSetHook::new(rules)?);
        let id = self.register_hook(hook.clone());
        Ok((id, hook))
    }
}

/// Applies a rule set to one raw message without registering a live hook.
pub fn preview(rules: &RuleSet, raw: &[u8]) -> Result<PreviewResult, ValidationError> {
    rules.validate()?;
    let is_response = raw.starts_with(b"HTTP/");
    let mut applied = Vec::new();
    let mut ranges = Vec::new();
    let result = if is_response {
        let mut message = ParsedResponse::parse(raw).map_err(|e| ValidationError {
            rule_id: None,
            field: "raw".into(),
            message: e.to_string(),
        })?;
        for rule in rules.rules.iter().filter(|r| r.enabled) {
            let compiled = CompiledRule::compile(rule)?;
            let (did, mut r) = apply_response(&compiled, &mut message);
            if did {
                applied.push(rule.id.clone());
                ranges.append(&mut r);
            }
        }
        message.to_bytes()
    } else {
        let mut message = ParsedRequest::parse(raw).map_err(|e| ValidationError {
            rule_id: None,
            field: "raw".into(),
            message: e.to_string(),
        })?;
        for rule in rules.rules.iter().filter(|r| r.enabled) {
            let compiled = CompiledRule::compile(rule)?;
            let (did, mut r) = apply_request(&compiled, &mut message);
            if did {
                applied.push(rule.id.clone());
                ranges.append(&mut r);
            }
        }
        message.to_bytes()
    };
    Ok(PreviewResult {
        result,
        applied_rule_ids: applied,
        ranges,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_literal_and_regex() {
        let rules = RuleSet {
            rules: vec![Rule {
                id: "a".into(),
                name: "add".into(),
                enabled: true,
                part: RulePart::RequestHeader,
                matcher: Matcher::Literal("old".into()),
                operation: RuleOperation::Replace("new".into()),
                case_insensitive: false,
                condition: None,
            }],
        };
        let out = preview(&rules, b"GET / HTTP/1.1\r\nX-Test: old\r\n\r\n").unwrap();
        assert_eq!(out.applied_rule_ids, ["a"]);
        assert!(out.result.windows(3).any(|w| w == b"new"));
    }
}
