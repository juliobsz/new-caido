//! Workflow graphs (`workbench_core::automation::workflow`): editing,
//! validation, manual runs with per-node results and passive runs on new
//! proxy exchanges. Each workflow is one tool-store document.

use std::collections::VecDeque;
use std::time::Duration;

use gpui_kit::*;
use serde::{Deserialize, Serialize};
use workbench_core::automation::workflow::{
    Cancellation, Codec, Edge, Executor, FORMAT_VERSION, Node, NodeId, NodeKind, PortType,
    Position, Run, ValidationError, Value, Workflow, WorkflowKind,
};
use workbench_core::net::{ParsedRequest, ParsedResponse};
use workbench_core::{EngineEvent, EngineEventRecv, EngineEvents, ExchangeId, ExchangeState};

use super::{Target, new_doc_id, runtime};
use crate::state::message::read_body;
use crate::state::send_to::raw_message;
use crate::state::{AppState, ToastLevel};

pub(crate) const COLLECTION: &str = "workflows.graphs";
const SAVE_DELAY: Duration = Duration::from_millis(400);
/// Passive runs remembered for the activity log.
const PASSIVE_LOG: usize = 50;
/// Proxy exchanges waiting to finish before passive workflows see them.
const PASSIVE_PENDING: usize = 256;

/// A workflow as stored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct StoredWorkflow {
    pub workflow: Workflow,
    /// Passive workflows run on new proxy exchanges while this is on.
    #[serde(default)]
    pub passive_enabled: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct WorkflowEntry {
    pub id: String,
    pub stored: StoredWorkflow,
    pub errors: Vec<ValidationError>,
}

impl WorkflowEntry {
    fn revalidate(&mut self) {
        self.errors = self.stored.workflow.validate().err().unwrap_or_default();
    }

    pub(crate) fn node_errors(&self, id: NodeId) -> Vec<&str> {
        self.errors
            .iter()
            .filter(|e| e.node == Some(id))
            .map(|e| e.message.as_str())
            .collect()
    }
}

/// A finished manual run.
#[derive(Clone, Debug)]
pub(crate) struct WorkflowRun {
    pub workflow_id: String,
    pub input: String,
    pub result: Result<Run, Vec<ValidationError>>,
}

#[derive(Default)]
pub(crate) struct WorkflowsState {
    pub(crate) entries: Vec<WorkflowEntry>,
    pub(crate) selected: Option<usize>,
    pub(crate) run: Option<WorkflowRun>,
    pub(crate) running: bool,
    pub(crate) error: Option<String>,
    /// Bumped when the selection changes on its own.
    pub(crate) revision: u64,
    /// Newest first.
    pub(crate) passive_log: VecDeque<String>,
    passive_events: Option<EngineEvents>,
    passive_pending: Vec<ExchangeId>,
    passive_busy: bool,
    save_tasks: Vec<(String, Task<()>)>,
}

impl WorkflowsState {
    pub(crate) fn selected_entry(&self) -> Option<&WorkflowEntry> {
        self.selected.and_then(|i| self.entries.get(i))
    }

    fn selected_entry_mut(&mut self) -> Option<&mut WorkflowEntry> {
        self.selected.and_then(|i| self.entries.get_mut(i))
    }

    fn passive_active(&self) -> bool {
        self.entries.iter().any(|e| {
            e.stored.passive_enabled
                && e.stored.workflow.kind == WorkflowKind::Passive
                && e.errors.is_empty()
        })
    }
}

/// Palette of node templates: (group, kind).
pub(crate) fn palette() -> Vec<(&'static str, NodeKind)> {
    use PortType::*;
    vec![
        ("Inputs", NodeKind::Input(Text)),
        ("Inputs", NodeKind::Input(Request)),
        ("Inputs", NodeKind::Input(Response)),
        ("Inputs", NodeKind::Input(Bytes)),
        ("Inputs", NodeKind::Input(Number)),
        ("Transform", NodeKind::Decode(Codec::Base64)),
        ("Transform", NodeKind::Encode(Codec::Base64)),
        ("Transform", NodeKind::Decode(Codec::Url)),
        ("Transform", NodeKind::Encode(Codec::Url)),
        ("Transform", NodeKind::Decode(Codec::Hex)),
        ("Transform", NodeKind::Encode(Codec::Hex)),
        ("Transform", NodeKind::Encode(Codec::Json)),
        ("Transform", NodeKind::Decode(Codec::Json)),
        (
            "Transform",
            NodeKind::RegexExtract {
                pattern: "token=([A-Za-z0-9]+)".into(),
                group: 1,
            },
        ),
        (
            "Transform",
            NodeKind::Script {
                source: "input.len() > 0".into(),
                input: Text,
                output: Bool,
            },
        ),
        ("Logic", NodeKind::Condition(Text)),
        (
            "Network",
            NodeKind::SendRequest {
                origin: "https://example.com".into(),
            },
        ),
        (
            "Outputs",
            NodeKind::SetVariable {
                name: "value".into(),
                ty: Text,
            },
        ),
        ("Outputs", NodeKind::Output(Text)),
        ("Outputs", NodeKind::Notify),
    ]
}

pub(crate) fn port_label(ty: PortType) -> &'static str {
    match ty {
        PortType::Bytes => "Bytes",
        PortType::Text => "Text",
        PortType::Request => "Request",
        PortType::Response => "Response",
        PortType::Bool => "Bool",
        PortType::Number => "Number",
        PortType::List => "List",
    }
}

pub(crate) const PORT_TYPES: [PortType; 7] = [
    PortType::Text,
    PortType::Bytes,
    PortType::Request,
    PortType::Response,
    PortType::Bool,
    PortType::Number,
    PortType::List,
];

pub(crate) fn codec_label(codec: Codec) -> &'static str {
    match codec {
        Codec::Base64 => "Base64",
        Codec::Url => "URL",
        Codec::Hex => "Hex",
        Codec::Json => "JSON",
    }
}

/// Short title of a node.
pub(crate) fn node_title(kind: &NodeKind) -> String {
    match kind {
        NodeKind::Input(ty) => format!("Input · {}", port_label(*ty)),
        NodeKind::Encode(c) => format!("{} encode", codec_label(*c)),
        NodeKind::Decode(c) => format!("{} decode", codec_label(*c)),
        NodeKind::RegexExtract { .. } => "Regex extract".into(),
        NodeKind::Condition(ty) => format!("Condition · {}", port_label(*ty)),
        NodeKind::Script { .. } => "Script".into(),
        NodeKind::SendRequest { .. } => "Send request".into(),
        NodeKind::SetVariable { .. } => "Set variable".into(),
        NodeKind::Output(ty) => format!("Output · {}", port_label(*ty)),
        NodeKind::Notify => "Notify".into(),
    }
}

/// One-line configuration summary under the title.
pub(crate) fn node_detail(kind: &NodeKind) -> Option<String> {
    match kind {
        NodeKind::RegexExtract { pattern, group } => Some(format!("/{pattern}/ #{group}")),
        NodeKind::Script { source, .. } => Some(source.lines().next().unwrap_or("").to_string()),
        NodeKind::SendRequest { origin } => Some(origin.clone()),
        NodeKind::SetVariable { name, .. } => Some(format!("${name}")),
        _ => None,
    }
}

/// Short text of a value for result badges and the run panel.
pub(crate) fn value_preview(value: &Value, max: usize) -> String {
    let text = match value {
        Value::Text(s) => s.clone(),
        Value::Bytes(b) => format!("{} bytes: {}", b.len(), String::from_utf8_lossy(b)),
        Value::Request(r) => String::from_utf8_lossy(&r.to_bytes()).into_owned(),
        Value::Response(r) => String::from_utf8_lossy(&r.to_bytes()).into_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::List(items) => format!(
            "[{}]",
            items
                .iter()
                .map(|v| value_preview(v, 40))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    let text = text.replace("\r\n", "↵ ").replace('\n', "↵ ");
    if text.chars().count() > max {
        format!("{}…", text.chars().take(max).collect::<String>())
    } else {
        text
    }
}

/// A new graph: one input wired to one output.
pub(crate) fn starter(name: String, kind: WorkflowKind) -> Workflow {
    let ty = match kind {
        WorkflowKind::Manual => PortType::Text,
        WorkflowKind::Passive => PortType::Request,
    };
    Workflow {
        version: FORMAT_VERSION,
        name,
        kind,
        nodes: vec![
            Node {
                id: 1,
                position: Position { x: 60.0, y: 120.0 },
                kind: NodeKind::Input(ty),
            },
            Node {
                id: 2,
                position: Position { x: 380.0, y: 120.0 },
                kind: NodeKind::Output(ty),
            },
        ],
        edges: vec![Edge {
            from: 1,
            output: "out".into(),
            to: 2,
            input: "in".into(),
        }],
    }
}

impl AppState {
    pub(crate) fn load_workflows(&mut self) {
        let state = &mut self.automation.workflows;
        let docs = self
            .core
            .tool_store()
            .map_err(|e| e.to_string())
            .and_then(|s| {
                s.list::<StoredWorkflow>(COLLECTION)
                    .map_err(|e| e.to_string())
            });
        match docs {
            Ok(docs) => {
                state.entries = docs
                    .into_iter()
                    .map(|(id, stored)| {
                        let mut entry = WorkflowEntry {
                            id,
                            stored,
                            errors: Vec::new(),
                        };
                        entry.revalidate();
                        entry
                    })
                    .collect();
                state.entries.sort_by(|a, b| a.id.cmp(&b.id));
                state.error = None;
            }
            Err(err) => state.error = Some(format!("Could not read workflows: {err}")),
        }
        state.selected = (!state.entries.is_empty()).then_some(0);
        state.revision += 1;
    }

    fn persist_workflow(&mut self, index: usize, delay: bool, cx: &mut Context<Self>) {
        let Ok(store) = self.core.tool_store() else {
            return;
        };
        let Some(entry) = self.automation.workflows.entries.get(index) else {
            return;
        };
        let id = entry.id.clone();
        let doc = entry.stored.clone();
        let executor = cx.background_executor().clone();
        let doc_id = id.clone();
        let task = cx.spawn(async move |this, cx| {
            if delay {
                executor.timer(SAVE_DELAY).await;
            }
            let result = executor
                .spawn(async move { store.put(COLLECTION, &doc_id, &doc) })
                .await;
            this.update(cx, |this, cx| {
                this.automation.workflows.error = result
                    .err()
                    .map(|e| format!("Could not save the workflow: {e}"));
                cx.notify();
            })
            .ok();
        });
        let tasks = &mut self.automation.workflows.save_tasks;
        tasks.retain(|(i, _)| *i != id);
        tasks.push((id, task));
    }

    pub fn add_workflow(&mut self, kind: WorkflowKind, cx: &mut Context<Self>) {
        let state = &mut self.automation.workflows;
        let name = format!(
            "{} workflow {}",
            match kind {
                WorkflowKind::Manual => "Manual",
                WorkflowKind::Passive => "Passive",
            },
            state.entries.len() + 1
        );
        let mut entry = WorkflowEntry {
            id: new_doc_id("wf"),
            stored: StoredWorkflow {
                workflow: starter(name, kind),
                passive_enabled: false,
            },
            errors: Vec::new(),
        };
        entry.revalidate();
        state.entries.push(entry);
        let index = state.entries.len() - 1;
        state.selected = Some(index);
        state.run = None;
        state.revision += 1;
        self.persist_workflow(index, false, cx);
        cx.notify();
    }

    pub fn select_workflow(&mut self, index: usize, cx: &mut Context<Self>) {
        let state = &mut self.automation.workflows;
        if index < state.entries.len() && state.selected != Some(index) {
            state.selected = Some(index);
            state.run = None;
            state.revision += 1;
            cx.notify();
        }
    }

    pub fn delete_workflow(&mut self, index: usize, cx: &mut Context<Self>) {
        let state = &mut self.automation.workflows;
        if index >= state.entries.len() {
            return;
        }
        let entry = state.entries.remove(index);
        let len = state.entries.len();
        state.selected = (len > 0).then(|| index.min(len - 1));
        state.run = None;
        state.revision += 1;
        state.save_tasks.retain(|(id, _)| *id != entry.id);
        if let Ok(store) = self.core.tool_store() {
            cx.background_executor()
                .spawn(async move {
                    let _ = store.delete(COLLECTION, &entry.id);
                })
                .detach();
        }
        cx.notify();
    }

    /// Edits the selected workflow, revalidates it and saves it. `delay`
    /// coalesces rapid edits such as drags and typing.
    pub(crate) fn edit_workflow(
        &mut self,
        delay: bool,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut StoredWorkflow),
    ) {
        let state = &mut self.automation.workflows;
        let Some(index) = state.selected else {
            return;
        };
        let Some(entry) = state.selected_entry_mut() else {
            return;
        };
        let before = entry.stored.clone();
        f(&mut entry.stored);
        if entry.stored == before {
            return;
        }
        entry.revalidate();
        self.persist_workflow(index, delay, cx);
        self.sync_passive_subscription();
        cx.notify();
    }

    /// Adds a node and returns its id.
    pub fn add_workflow_node(
        &mut self,
        kind: NodeKind,
        position: Position,
        cx: &mut Context<Self>,
    ) -> Option<NodeId> {
        let mut new_id = None;
        self.edit_workflow(false, cx, |s| {
            let id = s.workflow.nodes.iter().map(|n| n.id).max().unwrap_or(0) + 1;
            s.workflow.nodes.push(Node { id, position, kind });
            new_id = Some(id);
        });
        new_id
    }

    pub fn move_workflow_node(&mut self, id: NodeId, position: Position, cx: &mut Context<Self>) {
        self.edit_workflow(true, cx, |s| {
            if let Some(node) = s.workflow.nodes.iter_mut().find(|n| n.id == id) {
                node.position = position;
            }
        });
    }

    pub fn remove_workflow_node(&mut self, id: NodeId, cx: &mut Context<Self>) {
        self.edit_workflow(false, cx, |s| {
            s.workflow.nodes.retain(|n| n.id != id);
            s.workflow.edges.retain(|e| e.from != id && e.to != id);
        });
    }

    /// Connects `from.output` to `to.input`, replacing an edge into that
    /// input (an input takes one edge).
    pub fn connect_workflow_ports(
        &mut self,
        from: NodeId,
        output: &str,
        to: NodeId,
        input: &str,
        cx: &mut Context<Self>,
    ) {
        if from == to {
            return;
        }
        let (output, input) = (output.to_string(), input.to_string());
        self.edit_workflow(false, cx, |s| {
            s.workflow
                .edges
                .retain(|e| !(e.to == to && e.input == input));
            s.workflow.edges.push(Edge {
                from,
                output,
                to,
                input,
            });
        });
    }

    pub fn remove_workflow_edge(&mut self, index: usize, cx: &mut Context<Self>) {
        self.edit_workflow(false, cx, |s| {
            if index < s.workflow.edges.len() {
                s.workflow.edges.remove(index);
            }
        });
    }

    /// Replaces a node's configuration; edges whose ports disappeared go.
    pub fn set_workflow_node_kind(
        &mut self,
        id: NodeId,
        kind: NodeKind,
        delay: bool,
        cx: &mut Context<Self>,
    ) {
        self.edit_workflow(delay, cx, |s| {
            let Some(node) = s.workflow.nodes.iter_mut().find(|n| n.id == id) else {
                return;
            };
            let inputs = kind.inputs();
            let outputs = kind.outputs();
            node.kind = kind;
            s.workflow.edges.retain(|e| {
                !(e.to == id && !inputs.contains_key(e.input.as_str())
                    || e.from == id && !outputs.contains_key(e.output.as_str()))
            });
        });
    }

    /// Runs the selected manual workflow on a text input and the target
    /// exchange (each input node takes the value of its declared type).
    pub fn run_selected_workflow(&mut self, text: String, target: Target, cx: &mut Context<Self>) {
        let Some(entry) = self.automation.workflows.selected_entry().cloned() else {
            return;
        };
        if self.automation.workflows.running {
            return;
        }
        if entry.stored.workflow.kind != WorkflowKind::Manual {
            self.toast(
                ToastLevel::Info,
                "Passive workflows run on new proxy exchanges; switch it to manual to run it here.",
                cx,
            );
            return;
        }
        let mut selection = vec![
            Value::Text(text.clone()),
            Value::Bytes(text.clone().into_bytes()),
        ];
        if let Ok(n) = text.trim().parse::<i64>() {
            selection.push(Value::Number(n));
        }
        if let Ok((request, response)) = target.parsed() {
            selection.push(Value::Request(request));
            if let Some(response) = response {
                selection.push(Value::Response(response));
            }
        }
        let executor = Executor {
            sender: self.request_sender(),
        };
        self.automation.workflows.running = true;
        cx.notify();
        let graph = entry.stored.workflow.clone();
        let work = cx.background_executor().spawn(async move {
            runtime().block_on(async move {
                executor
                    .manual(&graph, &selection, &Cancellation::default())
                    .await
            })
        });
        let input = if text.is_empty() {
            target.label.clone()
        } else {
            format!(
                "\"{}\" · {}",
                value_preview(&Value::Text(text), 40),
                target.label
            )
        };
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                let state = &mut this.automation.workflows;
                state.running = false;
                let notifications = result
                    .as_ref()
                    .map(|r| r.notifications.clone())
                    .unwrap_or_default();
                state.run = Some(WorkflowRun {
                    workflow_id: entry.id.clone(),
                    input,
                    result,
                });
                for n in notifications.into_iter().take(3) {
                    this.toast(ToastLevel::Info, format!("Workflow: {n}"), cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // --- passive runs ----------------------------------------------------------

    /// Subscribes to engine events while a passive workflow is on.
    pub(crate) fn sync_passive_subscription(&mut self) {
        let active = self.automation.workflows.passive_active();
        let state = &mut self.automation.workflows;
        if !active {
            state.passive_events = None;
            state.passive_pending.clear();
            return;
        }
        if state.passive_events.is_none()
            && let Some(engine) = self.core.engine_handle()
        {
            self.automation.workflows.passive_events = Some(engine.subscribe());
        }
    }

    /// Collects new proxy exchanges and runs passive workflows on the ones
    /// that finished. Called on every engine wake.
    pub(crate) fn poll_passive_workflows(&mut self, cx: &mut Context<Self>) {
        self.sync_passive_subscription();
        let state = &mut self.automation.workflows;
        let Some(events) = state.passive_events.as_mut() else {
            return;
        };
        let mut closed = false;
        while let Some(event) = events.try_recv() {
            match event {
                EngineEventRecv::Event(EngineEvent::ExchangeRecorded {
                    exchange_id,
                    source,
                    ..
                }) if source == "proxy" => {
                    if state.passive_pending.len() < PASSIVE_PENDING {
                        state.passive_pending.push(exchange_id);
                    }
                }
                EngineEventRecv::Closed => {
                    closed = true;
                    break;
                }
                _ => {}
            }
        }
        if closed {
            state.passive_events = None;
        }
        if state.passive_busy || state.passive_pending.is_empty() {
            return;
        }
        let Ok(reader) = self.core.open_reader() else {
            return;
        };
        let pending = std::mem::take(&mut state.passive_pending);
        let graphs: Vec<(String, Workflow)> = state
            .entries
            .iter()
            .filter(|e| {
                e.stored.passive_enabled
                    && e.stored.workflow.kind == WorkflowKind::Passive
                    && e.errors.is_empty()
            })
            .map(|e| (e.stored.workflow.name.clone(), e.stored.workflow.clone()))
            .collect();
        state.passive_busy = true;
        let work = cx.background_executor().spawn(async move {
            let mut still_pending = Vec::new();
            let mut lines = Vec::new();
            for id in pending {
                let Ok(detail) = reader.read_exchange(id) else {
                    continue;
                };
                if detail.summary.state == ExchangeState::Active {
                    still_pending.push(id);
                    continue;
                }
                let Some(response_rev) = detail.response.as_ref() else {
                    continue;
                };
                let req_body = read_body(&reader, Some(&detail.request)).ok().flatten();
                let resp_body = read_body(&reader, Some(response_rev)).ok().flatten();
                let req = raw_message(&detail, &detail.request, req_body.as_ref());
                let resp = raw_message(&detail, response_rev, resp_body.as_ref());
                let (Ok(req), Ok(resp)) = (
                    ParsedRequest::parse(req.as_bytes()),
                    ParsedResponse::parse(resp.as_bytes()),
                ) else {
                    continue;
                };
                for (name, graph) in &graphs {
                    let result = runtime().block_on(Executor::default().on_exchange(
                        graph,
                        &req,
                        &resp,
                        &Cancellation::default(),
                    ));
                    let line = match result {
                        Ok(run) => {
                            let failed = run
                                .results
                                .values()
                                .filter(|r| {
                                    matches!(
                                        r,
                                        workbench_core::automation::workflow::NodeResult::Failed(_)
                                    )
                                })
                                .count();
                            let mut line = format!("#{} {name}: ", detail.summary.seq);
                            if run.notifications.is_empty() {
                                line.push_str("ran");
                            } else {
                                line.push_str(&run.notifications.join(" · "));
                            }
                            if failed > 0 {
                                line.push_str(&format!(" ({failed} node failed)"));
                            }
                            line
                        }
                        Err(errors) => format!(
                            "#{} {name}: {}",
                            detail.summary.seq,
                            errors
                                .first()
                                .map(|e| e.message.clone())
                                .unwrap_or_default()
                        ),
                    };
                    lines.push(line);
                }
            }
            (still_pending, lines)
        });
        cx.spawn(async move |this, cx| {
            let (still_pending, lines) = work.await;
            this.update(cx, |this, cx| {
                let state = &mut this.automation.workflows;
                state.passive_busy = false;
                state.passive_pending.extend(still_pending);
                for line in lines {
                    state.passive_log.push_front(line);
                }
                state.passive_log.truncate(PASSIVE_LOG);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}
