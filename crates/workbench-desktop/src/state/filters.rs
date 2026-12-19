//! Project-local query presets, column layout and extraction cache.
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, atomic::AtomicBool};

use super::{AppState, ToastLevel, history::run_read};
use gpui_kit::*;
use serde::{Deserialize, Serialize};
use workbench_core::{
    ExchangeId, ScopeRules,
    browse::HISTORY_FILTER_GRAMMAR_VERSION,
    tools::query::{self, Column, Columns, DEFAULT_BODY_LIMIT, Query, QueryError, ReaderView},
};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Preset {
    pub name: String,
    pub query: String,
}

#[derive(Default)]
pub(crate) struct SavedFilters {
    pub entries: Vec<Preset>,
    pub error: Option<String>,
    pub span: Option<std::ops::Range<usize>>,
}

impl SavedFilters {
    pub fn compile(&self, input: &str) -> Result<Query, QueryError> {
        // Continue accepting pasted v1 expressions.
        let translated = query::translate_history(input).ok();
        Query::with_presets(translated.as_deref().unwrap_or(input), |name| {
            self.entries
                .iter()
                .find(|p| p.name == name)
                .map(|p| p.query.clone())
        })
    }
}

#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Layout {
    pub hidden: HashSet<String>,
    pub custom: Vec<Column>,
}

#[derive(Default)]
pub(crate) struct ColumnState {
    pub layout: Layout,
    compiled: Option<Arc<Columns>>,
    pub values: HashMap<ExchangeId, Vec<String>>,
    pending: HashMap<ExchangeId, u64>,
    batch: u64,
    pub visible: std::ops::Range<usize>,
    generation: u64,
}

impl ColumnState {
    pub fn invalidate(&mut self, id: ExchangeId) {
        self.values.remove(&id);
        self.pending.remove(&id);
    }
}

impl AppState {
    pub(crate) fn load_saved_filters(&mut self, cx: &mut Context<Self>) {
        let legacy = self.core.saved_history_filters();
        let store = self.core.tool_store();
        let epoch = self.project_epoch;
        self.target_loading = true;
        let work = cx.background_executor().spawn(async move {
            let store = store.map_err(|e| e.to_string())?;
            // A malformed document must not hide unrelated preferences.
            let load_queries = || -> Result<Vec<Preset>, String> {
                let presets = store
                    .get::<Vec<Preset>>("history", "queries-v2")
                    .map_err(|e| e.to_string())?;
                let entries = match presets {
                    Some(entries) => entries,
                    None => {
                        let mut entries = Vec::new();
                        for entry in legacy.map_err(|e| e.to_string())? {
                            if entry.grammar_version == HISTORY_FILTER_GRAMMAR_VERSION {
                                entries.push(Preset {
                                    name: entry.name,
                                    query: query::translate_history(&entry.query)
                                        .map_err(|e| e.to_string())?,
                                });
                            }
                        }
                        if !entries.is_empty() {
                            store
                                .put("history", "queries-v2", &entries)
                                .map_err(|e| e.to_string())?;
                        }
                        entries
                    }
                };
                Ok(entries)
            };
            let entries = load_queries();
            let layout = store
                .get::<Layout>("history", "columns")
                .map_err(|e| e.to_string());
            let collections = store
                .get("organizer", "collections")
                .map_err(|e| e.to_string());
            Ok::<_, String>((entries, layout, collections))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |s, cx| {
                if s.project_epoch != epoch {
                    return;
                }
                s.target_loading = false;
                match result {
                    Ok((entries, layout, collections)) => {
                        match entries {
                            Ok(entries) => s.saved_filters.entries = entries,
                            Err(e) => s.toast(
                                ToastLevel::Error,
                                format!("Could not load queries. {e}"),
                                cx,
                            ),
                        }
                        match collections {
                            Ok(Some(collections)) => {
                                s.organizer.collections = collections;
                                s.organizer.revision += 1;
                            }
                            Ok(None) => {}
                            Err(e) => s.toast(
                                ToastLevel::Error,
                                format!("Could not load collections. {e}"),
                                cx,
                            ),
                        }
                        if let Err(e) = layout
                            .and_then(|layout| s.install_columns(layout.unwrap_or_default(), cx))
                        {
                            s.toast(
                                ToastLevel::Error,
                                format!("Could not load columns. {e}"),
                                cx,
                            );
                        }
                    }
                    Err(e) => s.toast(
                        ToastLevel::Error,
                        format!("Could not load project preferences. {e}"),
                        cx,
                    ),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Serialize edits in submission order, including across a close / reopen.
    pub(crate) fn persist<T: Serialize + Send + 'static>(
        &mut self,
        tool: &'static str,
        key: &'static str,
        value: T,
        cx: &mut Context<Self>,
    ) {
        let store = self.core.tool_store();
        let previous = self.target_write.take();
        self.target_write = Some(cx.spawn(async move |this, cx| {
            if let Some(task) = previous {
                task.await;
            }
            let result = cx
                .background_executor()
                .spawn(async move {
                    store
                        .map_err(|e| e.to_string())?
                        .put(tool, key, &value)
                        .map_err(|e| e.to_string())
                })
                .await;
            if let Err(e) = result {
                this.update(cx, |s, cx| {
                    s.toast(ToastLevel::Error, format!("Could not save {key}. {e}"), cx)
                })
                .ok();
            }
        }));
        cx.notify();
    }

    pub fn save_named_filter(&mut self, name: &str, cx: &mut Context<Self>) -> bool {
        let name = name.trim();
        self.saved_filters.error = None;
        let query = query::translate_history(&self.filter_query)
            .or_else(|_| query::normalize(&self.filter_query));
        if name.is_empty() || self.filter_query.trim().is_empty() {
            self.saved_filters.error = Some("Enter a name and a query.".into());
        } else if self.saved_filters.entries.iter().any(|e| e.name == name) {
            self.saved_filters.error =
                Some("Choose a different name. This one is already saved.".into());
        } else {
            match query.and_then(|q| self.saved_filters.compile(&q).map(|_| q)) {
                Ok(query) => {
                    self.saved_filters.entries.push(Preset {
                        name: name.into(),
                        query,
                    });
                    self.saved_filters
                        .entries
                        .sort_by(|a, b| a.name.cmp(&b.name));
                    self.persist(
                        "history",
                        "queries-v2",
                        self.saved_filters.entries.clone(),
                        cx,
                    );
                    return true;
                }
                Err(e) => self.saved_filters.error = Some(e.message),
            }
        }
        cx.notify();
        false
    }

    pub fn apply_saved_filter(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(entry) = self.saved_filters.entries.get(index) {
            self.filter_query = entry.query.clone();
            self.apply_filter_text(cx);
        }
    }

    pub fn remove_saved_filter(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.saved_filters.entries.len() {
            self.saved_filters.entries.remove(index);
            self.persist(
                "history",
                "queries-v2",
                self.saved_filters.entries.clone(),
                cx,
            );
            self.apply_filter_text(cx);
        }
    }

    pub fn change_columns(&mut self, layout: Layout, cx: &mut Context<Self>) -> Result<(), String> {
        self.install_columns(layout.clone(), cx)?;
        self.persist("history", "columns", layout, cx);
        Ok(())
    }

    fn install_columns(&mut self, layout: Layout, cx: &mut Context<Self>) -> Result<(), String> {
        let compiled = (!layout.custom.is_empty())
            .then(|| Columns::compile(layout.custom.clone()).map(Arc::new))
            .transpose()?;
        self.columns = ColumnState {
            layout,
            compiled,
            visible: self.columns.visible.clone(),
            generation: self.columns.generation + 1,
            ..Default::default()
        };
        self.load_columns(cx);
        Ok(())
    }

    pub fn load_columns(&mut self, cx: &mut Context<Self>) {
        let Some(columns) = self.columns.compiled.clone() else {
            return;
        };
        let Some(reader) = self.messages.reader() else {
            return;
        };
        let count = self.columns.layout.custom.len();
        let visible = self.columns.visible.clone();
        let rows: Vec<_> = visible
            .filter_map(|ix| self.history_row(ix))
            .filter(|r| {
                !self.columns.values.contains_key(&r.id)
                    && !self.columns.pending.contains_key(&r.id)
            })
            .cloned()
            .collect();
        if rows.is_empty() {
            return;
        }
        if self.columns.values.len() > 2048 {
            let keep: HashSet<_> = self
                .columns
                .visible
                .clone()
                .filter_map(|ix| self.history_row(ix).map(|r| r.id))
                .collect();
            self.columns.values.retain(|id, _| keep.contains(id));
        }
        self.columns.batch += 1;
        let batch = self.columns.batch;
        self.columns
            .pending
            .extend(rows.iter().map(|r| (r.id, batch)));
        let generation = self.columns.generation;
        let epoch = self.project_epoch;
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let result = run_read(executor, reader, move |r| {
                let scopes = ScopeRules::new(vec![]);
                let cancel = AtomicBool::new(false);
                rows.iter()
                    .map(|s| {
                        let mut view = ReaderView::new(r, s, &scopes, Some(&s.source));
                        let mut row = columns.row(&mut view, DEFAULT_BODY_LIMIT, &cancel);
                        let values = (0..count)
                            .map(|i| match row.value(i) {
                                Ok(Some(v)) => v.chars().take(512).collect(),
                                Ok(None) => String::new(),
                                Err(e) => format!("Error · {e}"),
                            })
                            .collect();
                        (s.id, values)
                    })
                    .collect::<Vec<_>>()
            })
            .await;
            if let Some((rows, _)) = result {
                this.update(cx, |s, cx| {
                    if s.project_epoch != epoch || s.columns.generation != generation {
                        return;
                    }
                    for (id, values) in rows {
                        if s.columns.pending.get(&id) == Some(&batch) {
                            s.columns.pending.remove(&id);
                            s.columns.values.insert(id, values);
                        }
                    }
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }
}
