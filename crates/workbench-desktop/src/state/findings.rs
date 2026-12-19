//! Shared, project-scoped state for passive review, triage and reporting.
//! The pages retain their own drafts. This entity follows AppState even when
//! the three views are hidden and serializes document writes across reopens.

use std::{cell::Cell, collections::BTreeSet, path::PathBuf, rc::Rc, sync::Arc};

use super::passive::{Checks, Scanner};
use crate::state::{
    AppState, ToastLevel, history::run_read, message::read_body, send_to::raw_message,
};
use gpui_kit::*;
use workbench_core::tools::findings::{
    Evidence, Finding, FindingSort, FindingStore, ReportFormat, ReportOptions, Severity, Status,
    render_report,
};
use workbench_core::{ExchangeId, ProjectId, ToolStore};

struct SharedResults(Entity<Results>);
impl Global for SharedResults {}

impl AppState {
    pub(crate) fn results(cx: &mut App) -> Entity<Results> {
        if let Some(shared) = cx.try_global::<SharedResults>() {
            return shared.0.clone();
        }
        let app = Self::global(cx);
        let results = cx.new(|cx| {
            cx.observe(&app, |this: &mut Results, _, cx| this.sync(cx))
                .detach();
            let mut this = Results {
                app,
                project: None,
                epoch: 0,
                pending: None,
                data: Default::default(),
            };
            this.sync(cx);
            this
        });
        cx.set_global(SharedResults(results.clone()));
        results
    }
}

pub(crate) struct Results {
    pub app: Entity<AppState>,
    project: Option<ProjectId>,
    pub epoch: u64,
    pending: Option<Task<()>>,
    pub data: ProjectResults,
}

struct Documents {
    checks: Checks,
    findings: Arc<FindingStore>,
}

#[derive(Default)]
pub(crate) struct ProjectResults {
    pub loading: bool,
    pub load_error: Option<String>,
    pub error: Option<String>,
    pub saving: bool,
    queued: Rc<Cell<Option<Documents>>>,
    pub scanner: Scanner,
    pub store: Arc<FindingStore>,
    pub filter: Filters,
    pub selected: Option<u64>,
    pub marked: BTreeSet<u64>,
    pub evidence: Option<Evidence>,
    pub messages: Option<Result<(String, String), String>>,
    pub writing: bool,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Filters {
    pub severity: Option<Severity>,
    pub status: Option<Status>,
    pub host: String,
}

impl Filters {
    pub fn matches(&self, f: &Finding) -> bool {
        self.severity.is_none_or(|s| f.severity == s)
            && self.status.is_none_or(|s| f.status == s)
            && f.host
                .to_ascii_lowercase()
                .contains(&self.host.trim().to_ascii_lowercase())
    }
}

impl ProjectResults {
    pub fn ready(&self) -> bool {
        !self.loading && self.load_error.is_none()
    }
    pub fn rows(&self) -> Vec<&Finding> {
        self.store
            .list(&Default::default(), FindingSort::SeverityDescending)
    }
    pub fn selection(&self) -> BTreeSet<u64> {
        if self.marked.is_empty() {
            self.selected.into_iter().collect()
        } else {
            self.marked.clone()
        }
    }
}

impl Results {
    fn sync(&mut self, cx: &mut Context<Self>) {
        let app = self.app.read(cx);
        let project = app
            .core
            .project_info()
            .filter(|_| !app.project_busy())
            .map(|p| p.id.clone());
        if self.project != project {
            self.project = project;
            self.epoch += 1;
            self.data = ProjectResults::default();
            if self.project.is_some() {
                self.load(cx);
            }
        } else if self.data.scanner.live && self.data.scanner.needs_subscription() {
            self.set_live(true, cx);
        }
        cx.notify();
    }

    pub fn load(&mut self, cx: &mut Context<Self>) {
        let epoch = self.epoch;
        let store = self.app.read(cx).core.tool_store();
        self.data.loading = true;
        self.data.load_error = None;
        let previous = self.pending.take();
        let executor = cx.background_executor().clone();
        self.pending = Some(cx.spawn(async move |this, cx| {
            if let Some(task) = previous {
                task.await;
            }
            let result = executor
                .spawn(async move {
                    let db = store.map_err(|e| e.to_string())?;
                    let findings = db
                        .get::<FindingStore>("findings", "store")
                        .map_err(|e| e.to_string())?
                        .unwrap_or_default();
                    let checks = db
                        .get::<Checks>("scanner.settings", "current")
                        .map_err(|e| e.to_string())?
                        .unwrap_or_default();
                    checks.compile()?;
                    Ok::<_, String>((findings, checks))
                })
                .await;
            this.update(cx, |this, cx| {
                if this.epoch != epoch {
                    return;
                }
                this.data.loading = false;
                match result {
                    Ok((findings, checks)) => {
                        this.data.store = Arc::new(findings);
                        this.data.scanner.checks = checks;
                    }
                    Err(e) => this.data.load_error = Some(e),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// One writer and one replaceable snapshot per project. A subsequent
    /// reopen awaits the writer, including the final coalesced snapshot.
    pub fn save(&mut self, cx: &mut Context<Self>) {
        let data = &mut self.data;
        data.error = None;
        data.queued.set(Some(Documents {
            checks: data.scanner.checks.clone(),
            findings: data.store.clone(),
        }));
        cx.notify();
        if data.saving {
            return;
        }
        let store = match self.app.read(cx).core.tool_store() {
            Ok(store) => store,
            Err(e) => {
                data.error = Some(e.to_string());
                return;
            }
        };
        data.saving = true;
        let queue = data.queued.clone();
        let epoch = self.epoch;
        let previous = self.pending.take();
        self.pending = Some(cx.spawn(async move |this, cx| {
            if let Some(task) = previous {
                task.await;
            }
            let mut result = Ok(());
            while let Some(docs) = queue.take() {
                let db: ToolStore = store.clone();
                result = cx
                    .background_spawn(async move {
                        db.put("scanner.settings", "current", &docs.checks)?;
                        db.put("findings", "store", &*docs.findings)
                    })
                    .await;
            }
            this.update(cx, |this, cx| {
                if this.epoch != epoch {
                    return;
                }
                this.data.saving = false;
                if let Err(e) = result {
                    this.data.error = Some(format!("Could not save changes. {e}"));
                }
                cx.notify();
            })
            .ok();
        }));
    }

    pub fn select(&mut self, id: Option<u64>, cx: &mut Context<Self>) {
        self.data.selected = id;
        self.data.evidence = None;
        self.data.messages = None;
        cx.notify();
    }

    pub fn triage(&mut self, id: u64, status: Status, notes: String, cx: &mut Context<Self>) {
        if Arc::make_mut(&mut self.data.store)
            .update(id, status, notes, jiff::Timestamp::now().as_millisecond())
            .is_some()
        {
            self.save(cx);
        }
    }

    pub fn open_evidence(&mut self, item: Evidence, cx: &mut Context<Self>) {
        let Some(reader) = self.app.read(cx).messages.reader() else {
            self.data.evidence = Some(item);
            self.data.messages = Some(Err("Exchange reader unavailable.".into()));
            cx.notify();
            return;
        };
        let epoch = self.epoch;
        let id = ExchangeId::from_i64(item.exchange_id);
        self.data.evidence = Some(item.clone());
        self.data.messages = None;
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let Some((result, _)) = run_read(executor, reader, move |r| {
                let detail = r.read_exchange(id)?;
                let request = read_body(r, Some(&detail.request))?;
                let response = read_body(r, detail.response.as_ref())?;
                Ok::<_, workbench_core::ProjectError>((
                    raw_message(&detail, &detail.request, request.as_ref()),
                    detail
                        .response
                        .as_ref()
                        .map(|m| raw_message(&detail, m, response.as_ref()))
                        .unwrap_or_default(),
                ))
            })
            .await
            else {
                return;
            };
            this.update(cx, |this, cx| {
                if this.epoch == epoch && this.data.evidence.as_ref() == Some(&item) {
                    this.data.messages = Some(result.map_err(|e| e.to_string()));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub fn prompt_report(&mut self, text: Arc<str>, ext: &str, cx: &mut Context<Self>) {
        let epoch = self.epoch;
        let dialog = cx.prompt_for_new_path(
            &self.app.read(cx).dialog_directory(),
            Some(&format!("findings.{ext}")),
        );
        cx.spawn(async move |this, cx| {
            let choice = dialog.await;
            this.update(cx, |this, cx| {
                if this.epoch != epoch {
                    return;
                }
                match choice {
                    Ok(Ok(Some(path))) => this.write_report(path, text, cx),
                    Ok(Err(e)) => {
                        this.app.update(cx, |s, cx| {
                            s.toast(
                                ToastLevel::Error,
                                format!("Could not open the save dialog. {e}"),
                                cx,
                            )
                        });
                    }
                    _ => {}
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn write_report(&mut self, path: PathBuf, text: Arc<str>, cx: &mut Context<Self>) {
        let epoch = self.epoch;
        let project = self
            .app
            .read(cx)
            .core
            .project_info()
            .map(|p| p.path.clone());
        self.data.writing = true;
        let work = cx.background_executor().spawn(async move {
            write_file(&path, project.as_deref(), &text)?;
            Ok::<_, std::io::Error>(path)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                if this.epoch != epoch {
                    return;
                }
                this.data.writing = false;
                let (level, message) = match result {
                    Ok(path) => (
                        ToastLevel::Success,
                        format!("Saved report to {}", path.display()),
                    ),
                    Err(e) => (ToastLevel::Error, format!("Could not write report. {e}")),
                };
                this.app.update(cx, |s, cx| s.toast(level, message, cx));
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Scope {
    All,
    Filtered(Filters),
    Selected(BTreeSet<u64>),
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Report {
    pub format: ReportFormat,
    pub scope: Scope,
    pub evidence: bool,
    pub redact: bool,
}

impl Report {
    pub fn render(&self, store: &FindingStore) -> Result<(usize, Arc<str>), String> {
        let mut rows = store.list(&Default::default(), FindingSort::SeverityDescending);
        rows.retain(|f| match &self.scope {
            Scope::All => true,
            Scope::Filtered(filter) => filter.matches(f),
            Scope::Selected(ids) => ids.contains(&f.id),
        });
        let without;
        if !self.evidence {
            without = rows
                .into_iter()
                .map(|row| Finding {
                    evidence: vec![],
                    ..row.clone()
                })
                .collect::<Vec<_>>();
            rows = without.iter().collect();
        }
        let count = rows.len();
        let text = render_report(
            rows,
            ReportOptions {
                format: self.format,
                redact_sensitive_headers: self.redact,
            },
        )
        .map_err(|e| e.to_string())?;
        Ok((count, text.into()))
    }
}

// Publish only a fully written report. Never truncate a project, its SQLite
// sidecars or an existing report if the write fails.
fn write_file(
    path: &std::path::Path,
    project: Option<&std::path::Path>,
    text: &str,
) -> std::io::Result<()> {
    use std::{
        fs,
        io::{Error, Write},
    };
    let name = path
        .file_name()
        .ok_or_else(|| Error::other("Choose a file name."))?
        .to_string_lossy()
        .to_ascii_lowercase();
    let reserved = ["-wal", "-shm", "-journal", ".lock", ".wbproj"];
    if reserved.iter().any(|suffix| name.ends_with(suffix))
        || project.is_some_and(|p| {
            p == path || (path.exists() && p.canonicalize().ok() == path.canonicalize().ok())
        })
    {
        return Err(Error::other(
            "Choose a file other than a project or a project companion.",
        ));
    }
    let tmp = path.with_file_name(format!(
        ".report-{}-{}.tmp",
        std::process::id(),
        jiff::Timestamp::now().as_nanosecond()
    ));
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let result = (|| {
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{Filters, Finding, FindingStore, Report, ReportFormat, Scope, Severity, Status};
    use workbench_core::tools::findings::{Evidence, Part};

    #[test]
    fn report_selection_filter_and_redaction_apply_in_every_format() {
        let mut store = FindingStore::default();
        let mut row = Finding::new(
            "test",
            "1",
            "first",
            Severity::Low,
            "shop.test",
            "https://shop.test/",
            1,
        );
        row.evidence.push(Evidence {
            exchange_id: 1,
            part: Part::RequestHeader {
                name: "Authorization".into(),
                index: 0,
            },
            range: None,
            snippet: "private-header".into(),
        });
        let id = store.add(row);
        store.add(Finding::new(
            "other",
            "1",
            "second",
            Severity::Info,
            "api.test",
            "https://api.test/",
            2,
        ));
        for format in [
            ReportFormat::Html,
            ReportFormat::Markdown,
            ReportFormat::Xml,
            ReportFormat::Json,
        ] {
            let mut options = Report {
                format,
                scope: Scope::Filtered(Filters {
                    severity: Some(Severity::Low),
                    status: Some(Status::New),
                    host: "SHOP".into(),
                }),
                evidence: true,
                redact: true,
            };
            let (n, text) = options.render(&store).unwrap();
            assert_eq!(n, 1);
            assert!(text.contains("first") && !text.contains("second"));
            assert!(text.contains("[redacted]") && !text.contains("private-header"));
            options.scope = Scope::Selected([id].into());
            options.redact = false;
            assert!(options.render(&store).unwrap().1.contains("private-header"));
            options.evidence = false;
            assert!(!options.render(&store).unwrap().1.contains("private-header"));
        }
    }
}
