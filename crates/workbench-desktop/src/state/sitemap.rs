//! Unfiltered, newest-first metadata shared by the tree, Logger and collections.
//! Only summaries are retained. The History page can independently page and
//! evict rows or change its query without affecting this index.
use super::{
    AppState,
    history::{self, SharedReader},
};
use gpui_kit::*;
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};
use workbench_core::{ExchangeId, ExchangeSummary, ListOrder, browse::DEFAULT_PAGE_SIZE};

#[derive(Default)]
pub(crate) struct Traffic {
    pub rows: Vec<Arc<ExchangeSummary>>,
    pub revision: u64,
    pub loading: bool,
    pub error: Option<String>,
    pub reader: Option<SharedReader>,
    requested: bool,
    changed: HashSet<ExchangeId>,
    dirty: bool,
    reload: bool,
    watcher: Option<Task<()>>,
    task: Option<Task<()>>,
}

impl AppState {
    pub fn ensure_traffic(&mut self, cx: &mut Context<Self>) {
        if !self.project_open() || self.project_busy() {
            return;
        }
        if self.traffic.watcher.is_none()
            && let Some(engine) = self.engine()
        {
            let mut wake = engine.wake();
            self.traffic.watcher = Some(cx.spawn(async move |this, cx| {
                while wake.changed().await {
                    if this.update(cx, |s, cx| s.on_capture_wake(cx)).is_err() {
                        return;
                    }
                }
                this.update(cx, |s, cx| {
                    s.traffic.watcher = None;
                    cx.notify();
                })
                .ok();
            }));
        }
        if !self.traffic.requested {
            self.traffic.requested = true;
            self.refresh_traffic(true, cx);
        }
    }

    pub fn refresh_traffic(&mut self, full: bool, cx: &mut Context<Self>) {
        let t = &mut self.traffic;
        if !t.requested {
            return;
        }
        t.changed.extend(self.pending_updated_ids.iter().copied());
        t.reload |= full;
        if t.loading {
            t.dirty = true;
            return;
        }
        let reader = match history::tool_reader(&mut t.reader, &self.core) {
            Ok(r) => r,
            Err(e) => {
                t.error = Some(e.to_string());
                cx.notify();
                return;
            }
        };
        let full = std::mem::take(&mut t.reload);
        let updates: Vec<_> = t.changed.drain().collect();
        t.loading = true;
        t.error = None;
        t.dirty = false;
        let mut cursor = if full {
            None
        } else {
            t.rows.first().map(|r| r.seq)
        };
        let work = history::run_read(cx.background_executor().clone(), reader, move |reader| {
            let mut arrived = Vec::new();
            loop {
                let page =
                    reader.list_exchanges(ListOrder::Ascending, Some(DEFAULT_PAGE_SIZE), cursor)?;
                let len = page.len();
                cursor = page.last().map(|r| r.seq);
                arrived.extend(page.into_iter().map(Arc::new));
                if len < DEFAULT_PAGE_SIZE {
                    break;
                }
            }
            arrived.reverse();
            let mut updated = BTreeMap::new();
            for batch in updates.chunks(DEFAULT_PAGE_SIZE) {
                for row in reader.read_exchange_summaries(batch)? {
                    updated.insert(row.id, Arc::new(row));
                }
            }
            Ok::<_, workbench_core::ProjectError>((arrived, updated))
        });
        t.task = Some(cx.spawn(async move |this, cx| {
            let Some((result, _)) = work.await else {
                return;
            };
            this.update(cx, |s, cx| {
                let t = &mut s.traffic;
                t.loading = false;
                match result {
                    Ok((rows, mut updates)) => {
                        if full {
                            t.rows = rows;
                        } else if !rows.is_empty() {
                            t.rows.splice(..0, rows);
                        }
                        if !updates.is_empty() {
                            for row in &mut t.rows {
                                if let Some(updated) = updates.remove(&row.id) {
                                    *row = updated;
                                }
                                if updates.is_empty() {
                                    break;
                                }
                            }
                        }
                        t.revision += 1;
                    }
                    Err(e) => {
                        t.error = Some(e.to_string());
                        t.reload = true;
                    }
                }
                if t.dirty {
                    s.refresh_traffic(false, cx);
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }
}
