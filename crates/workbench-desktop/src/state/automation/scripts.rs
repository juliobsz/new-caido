//! The project's script library: filter, transform and analyze scripts
//! (Rhai, `workbench_core::automation::script`), compile checks and manual
//! runs on an exchange. Persisted as one `ScriptStore` document.

use std::time::Duration;

use gpui_kit::*;
use workbench_core::automation::script::{
    self, Limits, Script, ScriptError, ScriptKind, ScriptOutput, ScriptStore,
};

use super::Target;
use crate::state::{AppState, ToastLevel};

pub(crate) const COLLECTION: &str = "scripts.library";
pub(crate) const DOCUMENT: &str = "current";
/// Typing pause after which an edited script is saved.
const SAVE_DELAY: Duration = Duration::from_millis(400);

pub(crate) fn kind_label(kind: ScriptKind) -> &'static str {
    match kind {
        ScriptKind::Filter => "Filter",
        ScriptKind::Transform => "Transform",
        ScriptKind::Analyze => "Analyze",
    }
}

pub(crate) const KINDS: [ScriptKind; 3] = [
    ScriptKind::Filter,
    ScriptKind::Transform,
    ScriptKind::Analyze,
];

/// Starting source of a new script.
pub(crate) fn template(kind: ScriptKind) -> &'static str {
    match kind {
        ScriptKind::Filter => {
            "// Return true for exchanges that match.\nrequest.method == \"POST\" && request.path.contains(\"/api/\")\n"
        }
        ScriptKind::Transform => {
            "// Edit the request (or response) in place.\nif request.header(\"X-Debug\") == \"\" {\n    request.set_header(\"X-Debug\", \"1\");\n}\n"
        }
        ScriptKind::Analyze => {
            "// Return notes about the exchange.\nlet notes = [];\nif request.header(\"Authorization\") == \"\" {\n    notes.push(#{text: \"No Authorization header\"});\n}\nnotes\n"
        }
    }
}

/// Result of a manual run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScriptRun {
    pub script: String,
    pub target: String,
    pub result: Result<RunOutput, ScriptError>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunOutput {
    pub summary: String,
    /// Notes of an analyze script.
    pub notes: Vec<String>,
    /// The edited request (and response) of a transform script.
    pub edited: Option<String>,
    pub log: Vec<String>,
}

#[derive(Default)]
pub(crate) struct ScriptsState {
    pub(crate) store: ScriptStore,
    pub(crate) selected: Option<usize>,
    /// Compile result of the selected script's current source.
    pub(crate) compile: Option<Result<(), ScriptError>>,
    pub(crate) run: Option<ScriptRun>,
    pub(crate) running: bool,
    pub(crate) error: Option<String>,
    /// Bumped when the selection or the stored source changes on its own.
    pub(crate) revision: u64,
    save_task: Option<Task<()>>,
    writer: super::LatestWriter,
}

impl ScriptsState {
    pub(crate) fn selected_script(&self) -> Option<&Script> {
        self.selected.and_then(|i| self.store.scripts.get(i))
    }
}

impl AppState {
    pub(crate) fn load_scripts(&mut self) {
        let result = self
            .core
            .tool_store()
            .map_err(|e| e.to_string())
            .and_then(|s| {
                s.get::<ScriptStore>(COLLECTION, DOCUMENT)
                    .map_err(|e| e.to_string())
            });
        let scripts = &mut self.automation.scripts;
        match result {
            Ok(store) => {
                scripts.store = store.unwrap_or_default();
                scripts.error = None;
            }
            Err(err) => scripts.error = Some(format!("Could not read scripts: {err}")),
        }
        scripts.selected = (!scripts.store.scripts.is_empty()).then_some(0);
        scripts.revision += 1;
        self.check_selected_script();
    }

    fn check_selected_script(&mut self) {
        let scripts = &mut self.automation.scripts;
        scripts.compile = scripts
            .selected_script()
            .map(|s| script::validate(&s.source));
    }

    /// Saves the library, after a short pause when `delay` (coalescing
    /// keystrokes). The newest library always lands last.
    fn persist_scripts(&mut self, delay: bool, cx: &mut Context<Self>) {
        self.sync_automation_hook();
        let executor = cx.background_executor().clone();
        self.automation.scripts.save_task = Some(cx.spawn(async move |this, cx| {
            if delay {
                executor.timer(SAVE_DELAY).await;
            }
            this.update(cx, |this, cx| {
                let Ok(store) = this.core.tool_store() else {
                    return;
                };
                let doc = this.automation.scripts.store.clone();
                let writer = this.automation.scripts.writer.clone();
                writer.write(store, COLLECTION, DOCUMENT, &doc, cx);
            })
            .ok();
        }));
    }

    pub fn add_script(&mut self, kind: ScriptKind, cx: &mut Context<Self>) {
        let scripts = &mut self.automation.scripts;
        let n = scripts.store.scripts.len() + 1;
        scripts.store.scripts.push(Script {
            name: format!("{} script {n}", kind_label(kind)),
            kind,
            source: template(kind).to_string(),
            enabled: true,
        });
        scripts.selected = Some(scripts.store.scripts.len() - 1);
        scripts.run = None;
        scripts.revision += 1;
        self.check_selected_script();
        self.persist_scripts(false, cx);
        cx.notify();
    }

    pub fn select_script(&mut self, index: usize, cx: &mut Context<Self>) {
        let scripts = &mut self.automation.scripts;
        if index < scripts.store.scripts.len() && scripts.selected != Some(index) {
            scripts.selected = Some(index);
            scripts.run = None;
            scripts.revision += 1;
            self.check_selected_script();
            cx.notify();
        }
    }

    /// Changes the selected script through `f` and saves it.
    pub(crate) fn edit_script(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Script)) {
        let scripts = &mut self.automation.scripts;
        let Some(script) = scripts
            .selected
            .and_then(|i| scripts.store.scripts.get_mut(i))
        else {
            return;
        };
        let before = script.clone();
        f(script);
        if *script == before {
            return;
        }
        let source_changed = script.source != before.source;
        if source_changed {
            self.check_selected_script();
        }
        self.persist_scripts(source_changed, cx);
        cx.notify();
    }

    pub fn delete_script(&mut self, index: usize, cx: &mut Context<Self>) {
        let scripts = &mut self.automation.scripts;
        if index >= scripts.store.scripts.len() {
            return;
        }
        scripts.store.scripts.remove(index);
        let len = scripts.store.scripts.len();
        scripts.selected = (len > 0).then(|| index.min(len - 1));
        scripts.run = None;
        scripts.revision += 1;
        self.check_selected_script();
        self.persist_scripts(false, cx);
        cx.notify();
    }

    /// Runs the selected script on `target` off the UI thread.
    pub fn run_selected_script(&mut self, target: Target, cx: &mut Context<Self>) {
        let Some(script) = self.automation.scripts.selected_script().cloned() else {
            return;
        };
        if self.automation.scripts.running {
            return;
        }
        self.automation.scripts.running = true;
        cx.notify();
        let label = target.label.clone();
        let work = cx
            .background_executor()
            .spawn(async move { run_script(&script, &target) });
        cx.spawn(async move |this, cx| {
            let (name, result) = work.await;
            this.update(cx, |this, cx| {
                let scripts = &mut this.automation.scripts;
                scripts.running = false;
                if let Err(err) = &result
                    && err.line > 0
                {
                    scripts.compile = Some(Err(err.clone()));
                }
                let ok = result.is_ok();
                scripts.run = Some(ScriptRun {
                    script: name,
                    target: label,
                    result,
                });
                if !ok {
                    this.toast(
                        ToastLevel::Warning,
                        "The script failed; see the output.",
                        cx,
                    );
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

/// Runs `script` on a copy of the target.
pub(crate) fn run_script(
    script: &Script,
    target: &Target,
) -> (String, Result<RunOutput, ScriptError>) {
    let name = script.name.clone();
    let (mut request, mut response) = match target.parsed() {
        Ok(parsed) => parsed,
        Err(e) => {
            return (
                name,
                Err(ScriptError {
                    message: e,
                    line: 0,
                    column: 0,
                }),
            );
        }
    };
    // Manual runs ignore the enabled switch: it only gates automatic use.
    let mut runnable = script.clone();
    runnable.enabled = true;
    let result = runnable
        .run(Some(&mut request), response.as_mut(), Limits::default())
        .map(|result| {
            let mut out = RunOutput {
                summary: String::new(),
                notes: Vec::new(),
                edited: None,
                log: result.log,
            };
            match result.output {
                ScriptOutput::Filter(true) => out.summary = "Filter matched: true".into(),
                ScriptOutput::Filter(false) => out.summary = "Filter matched: false".into(),
                ScriptOutput::Notes(notes) => {
                    out.summary = format!(
                        "{} note{}",
                        notes.len(),
                        if notes.len() == 1 { "" } else { "s" }
                    );
                    out.notes = notes
                        .into_iter()
                        .map(|n| match n.color {
                            Some(c) => format!("[{c}] {}", n.text),
                            None => n.text,
                        })
                        .collect();
                }
                ScriptOutput::Transformed => {
                    let mut text = String::from_utf8_lossy(&request.to_bytes()).into_owned();
                    if let Some(resp) = &response {
                        text.push_str("\n\n");
                        text.push_str(&String::from_utf8_lossy(&resp.to_bytes()));
                    }
                    let changed =
                        target.request.replace("\r\n", "\n") != text.replace("\r\n", "\n");
                    out.summary = if changed {
                        "Transformed: the edited message is below".into()
                    } else {
                        "Transformed: no changes".into()
                    };
                    out.edited = Some(text);
                }
            }
            out
        });
    (name, result)
}
