//! Streaming search over a dedicated reader, independent of History's filter.
use super::{
    AppState,
    history::{self, SharedReader},
};
use gpui_kit::*;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use workbench_core::{
    ExchangeSummary,
    tools::query::{GlobalSearch, Hit, Progress, ReadError, SearchEvent, SearchOptions},
};

pub(crate) struct Match {
    pub row: Arc<ExchangeSummary>,
    pub hit: Hit,
}

#[derive(Default)]
pub(crate) struct SearchState {
    pub hits: Vec<Match>,
    pub reader: Option<SharedReader>,
    pub progress: Progress,
    pub error: Option<String>,
    pub running: bool,
    pub cancelled: bool,
    pub started: bool,
    cancel: Arc<AtomicBool>,
    task: Option<Task<()>>,
}

impl Drop for SearchState {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct Batch {
    hits: Vec<Match>,
    progress: Progress,
    done: Option<Result<(), String>>,
}

impl AppState {
    pub fn cancel_search(&mut self, cx: &mut Context<Self>) {
        self.search.cancel.store(true, Ordering::Relaxed);
        self.search.cancelled = true;
        cx.notify();
    }

    pub fn start_global_search(
        &mut self,
        pattern: String,
        options: SearchOptions,
        cx: &mut Context<Self>,
    ) {
        let reader = self.search.reader.take();
        self.search = SearchState::default();
        self.search.reader = reader;
        cx.notify();
        if pattern.is_empty() {
            return;
        }
        let reader = match history::tool_reader(&mut self.search.reader, &self.core) {
            Ok(r) => r,
            Err(e) => {
                self.search.error = Some(e.to_string());
                return;
            }
        };
        self.search.running = true;
        self.search.started = true;
        let cancel = self.search.cancel.clone();
        let pending = Arc::new(Mutex::new(Batch::default()));
        let writer = pending.clone();
        let work = history::run_read(cx.background_executor().clone(), reader, move |reader| {
            let result = GlobalSearch::new(&pattern, options).and_then(|search| {
                let mut row: Option<Arc<ExchangeSummary>> = None;
                let mut error = None;
                let result = search.run(reader, &cancel, |event| match event {
                    SearchEvent::Progress(progress) => writer.lock().unwrap().progress = progress,
                    SearchEvent::Hit(hit) => {
                        if row.as_ref().is_none_or(|r| r.id != hit.exchange_id) {
                            match reader.read_exchange(hit.exchange_id) {
                                Ok(detail) => row = Some(Arc::new(detail.summary)),
                                Err(e) => {
                                    error = Some(e.to_string());
                                    cancel.store(true, Ordering::Relaxed);
                                    return;
                                }
                            }
                        }
                        writer.lock().unwrap().hits.push(Match {
                            row: row.clone().unwrap(),
                            hit,
                        });
                    }
                });
                if let Some(e) = error {
                    return Err(e);
                }
                match result {
                    Ok(p) => {
                        writer.lock().unwrap().progress = p;
                        Ok(())
                    }
                    Err(ReadError::Cancelled) => Ok(()),
                    Err(e) => Err(e.to_string()),
                }
            });
            writer.lock().unwrap().done = Some(result);
        });
        let worker = cx.background_executor().spawn(work);
        self.search.task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(40))
                    .await;
                let mut batch = std::mem::take(&mut *pending.lock().unwrap());
                let done = batch.done.is_some();
                if this
                    .update(cx, |s, cx| {
                        if batch.progress.total > 0 {
                            s.search.progress = batch.progress;
                        }
                        s.search.hits.append(&mut batch.hits);
                        if let Some(result) = batch.done {
                            s.search.running = false;
                            s.search.error = result.err();
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
                if done {
                    worker.await;
                    break;
                }
            }
        }));
    }
}
