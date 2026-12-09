//! Automated qualification driver.
//!
//! Runs inside the normal window: it scrolls, selects, filters and switches
//! views through the same code paths as user input while synthetic appends
//! continue at 100 summaries per second. It writes a JSON report and quits.

use crate::app::{BodyView, DetailState, Workbench};
use crate::bytes;
use crate::fixture::{self, BINARY_ID, TEXT_ID, splitmix64};
use gpui_kit::{prelude::*, *};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(50);
const CYCLE: Duration = Duration::from_secs(12);
const RESOURCE_EVERY: Duration = Duration::from_secs(5);
const IDLE_AFTER: Duration = Duration::from_secs(15);
const FILTERS: [&str; 6] = [
    "status:404",
    "method:POST host:api",
    "status:5xx",
    "",
    "host:invalid method:GET",
    "",
];

pub struct Qualifier {
    pub duration: Duration,
    pub out: PathBuf,
    pub notes: Vec<(String, String)>,
    started: Option<Instant>,
    rng: u64,
    scroll_until: Option<Instant>,
    scroll_velocity: f32,
    last_resource: Option<Instant>,
    selections: u64,
    filters_applied: usize,
    last_step: u64,
    one_time_done: bool,
    idle_since: Option<Instant>,
}

impl Qualifier {
    pub fn new(duration: Duration, out: PathBuf, notes: Vec<(String, String)>) -> Self {
        Self {
            duration,
            out,
            notes,
            started: None,
            rng: 0x5EED,
            scroll_until: None,
            scroll_velocity: 0.0,
            last_resource: None,
            selections: 0,
            filters_applied: 0,
            last_step: u64::MAX,
            one_time_done: false,
            idle_since: None,
        }
    }

    fn rand(&mut self) -> u64 {
        self.rng = splitmix64(self.rng);
        self.rng
    }

    pub fn start(window: &mut Window, cx: &mut Context<Workbench>) {
        cx.spawn_in(window, async move |this, cx| {
            // Let the first frame and layout settle before measuring.
            cx.background_executor()
                .timer(Duration::from_millis(1500))
                .await;
            loop {
                cx.background_executor().timer(TICK).await;
                let done = this.update_in(cx, Self::tick).unwrap_or(true);
                if done {
                    break;
                }
            }
        })
        .detach();
    }

    /// Called from render: drives continuous scrolling one frame at a time.
    pub fn on_frame(wb: &mut Workbench, window: &mut Window, _cx: &mut Context<Workbench>) {
        let Some(q) = wb.qualifier.as_mut() else {
            return;
        };
        match q.scroll_until {
            Some(until) if Instant::now() < until => {
                let handle = wb.list_scroll.0.borrow().base_handle.clone();
                let max = handle.max_offset().y.as_f32().abs();
                let mut y = -handle.offset().y.as_f32() + q.scroll_velocity;
                if y <= 0.0 || y >= max {
                    q.scroll_velocity = -q.scroll_velocity;
                    y = y.clamp(0.0, max);
                }
                handle.set_offset(point(px(0.), px(-y)));
                wb.frame_probe = Some("scroll_frame_interval");
                window.request_animation_frame();
            }
            Some(_) => {
                q.scroll_until = None;
                wb.frame_probe = None;
            }
            None => {}
        }
    }

    fn tick(wb: &mut Workbench, window: &mut Window, cx: &mut Context<Workbench>) -> bool {
        let Some(mut q) = wb.qualifier.take() else {
            return true;
        };
        let done = Self::step(&mut q, wb, window, cx);
        if done {
            Self::finish(q, wb, cx);
        } else {
            wb.qualifier = Some(q);
        }
        done
    }

    fn step(
        q: &mut Qualifier,
        wb: &mut Workbench,
        window: &mut Window,
        cx: &mut Context<Workbench>,
    ) -> bool {
        let now = Instant::now();
        let started = *q.started.get_or_insert(now);
        let elapsed = now - started;

        if let Some(idle) = q.idle_since {
            if now - idle >= IDLE_AFTER {
                let s = wb.resource_sample(elapsed.as_secs_f64(), "idle_after_run");
                wb.metrics.resources.push(s);
                return true;
            }
            return false;
        }
        if q.last_resource.is_none_or(|t| now - t >= RESOURCE_EVERY) {
            q.last_resource = Some(now);
            let s = wb.resource_sample(elapsed.as_secs_f64(), "active");
            wb.metrics.resources.push(s);
        }
        if elapsed >= q.duration {
            // Return to idle: stop interactions and appends, drop the selection.
            q.idle_since = Some(now);
            q.scroll_until = None;
            wb.frame_probe = None;
            wb.appending = false;
            wb.select_id(None, cx);
            wb.set_filter_text("", cx);
            return false;
        }
        if !q.one_time_done && elapsed >= Duration::from_secs(1) {
            q.one_time_done = true;
            Self::one_time_checks(wb, window, cx);
            return false;
        }

        let in_cycle = Duration::from_nanos((elapsed.as_nanos() % CYCLE.as_nanos()) as u64);
        let step = (elapsed.as_millis() / 400) as u64;
        let ms = in_cycle.as_millis();
        if ms < 3_000 {
            if q.scroll_until.is_none() && ms < 200 {
                q.scroll_velocity = 20.0 + (q.rand() % 80) as f32;
                q.scroll_until = Some(now + Duration::from_millis(2_800));
            }
        } else if ms < 7_000 {
            if step != q.last_step {
                q.last_step = step;
                q.selections += 1;
                let n = q.selections;
                let r = q.rand();
                let count = wb.history.row_count();
                if count > 0 {
                    // Every fifth selection opens a large body, even when the
                    // filter hides it, exercising the hidden-selection state.
                    let id = if n.is_multiple_of(5) {
                        if n.is_multiple_of(10) {
                            BINARY_ID
                        } else {
                            TEXT_ID
                        }
                    } else {
                        let top = crate::app::top_row(&wb.list_scroll);
                        wb.history
                            .id_at((top + (r % 20) as usize).min(count - 1))
                            .unwrap()
                    };
                    if let Some(row) = wb.history.row_of(id) {
                        wb.list_scroll.scroll_to_item(row, ScrollStrategy::Nearest);
                    }
                    wb.select_id(Some(id), cx);
                }
            }
        } else if ms < 7_400 {
            if step != q.last_step {
                q.last_step = step;
                let f = FILTERS[q.filters_applied % FILTERS.len()];
                q.filters_applied += 1;
                wb.set_filter_text(f, cx);
            }
        } else if ms < 9_000 {
            if step != q.last_step {
                q.last_step = step;
                wb.toggle_view(cx);
                // Jump the body view somewhere inside a large body to force windowed reads.
                if let DetailState::Loaded(d) = &wb.detail
                    && wb.view == BodyView::Hex
                    && d.summary.response_len > 1 << 20
                {
                    let rows = d.summary.response_len / 16;
                    let target = (q.rand() % rows) as usize;
                    wb.body_scroll.scroll_to_item(target, ScrollStrategy::Top);
                }
            }
        } else if q.scroll_until.is_none() && ms < 9_200 {
            q.scroll_velocity = -(20.0 + (q.rand() % 80) as f32);
            q.scroll_until = Some(now + Duration::from_millis(2_700));
        }
        cx.notify();
        false
    }

    fn one_time_checks(wb: &mut Workbench, window: &mut Window, cx: &mut Context<Workbench>) {
        let scale = window.scale_factor();
        let bounds = window.bounds();
        wb.metrics.note("display_scale_factor", format!("{scale}"));
        wb.metrics.note(
            "window_size_logical",
            format!(
                "{}x{}",
                bounds.size.width.as_f32(),
                bounds.size.height.as_f32()
            ),
        );
        match window.gpu_specs() {
            Some(g) => wb.metrics.note(
                "gpu",
                format!(
                    "{} | driver {} {} | software_emulated={}",
                    g.device_name, g.driver_name, g.driver_info, g.is_software_emulated
                ),
            ),
            None => wb
                .metrics
                .note("gpu", "not reported by this GPUI platform backend"),
        }

        // Clipboard fidelity: copy the first 32 bytes of the binary body
        // (16 NUL, 8 0xFF, 8 pseudo-random) and read them back.
        let mut expected = vec![0u8; 32];
        fixture::binary_bytes(wb.history.seed(), 0, &mut expected);
        wb.select_id(Some(BINARY_ID), cx);
        let store_check = wb.read_body_prefix(BINARY_ID, 32);
        wb.metrics.check(
            "body_store_prefix_matches_generator",
            store_check.as_deref() == Some(&expected[..]),
            "first 32 bytes of the 16 MiB body read from disk",
        );
        // Copy through the same selection path as Shift+Down then Ctrl+C,
        // once the body window has loaded.
        let check = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(300)).await;
            let _ = this.update_in(cx, |wb, _window, cx| {
                wb.set_hex_selection(0, 1);
                let copied = wb.copy_selected_bytes(cx);
                let back = cx.read_from_clipboard().and_then(|c| c.text());
                let parsed = back.as_deref().and_then(bytes::parse_hex_copy);
                wb.metrics.check(
                    "clipboard_hex_round_trip",
                    copied.as_deref() == Some(&expected[..]) && parsed.as_deref() == Some(&expected[..]),
                    format!(
                        "copied rows 0-1 of the 16 MiB body (16 NUL, 8 0xFF, 8 random bytes); clipboard text {:?}",
                        back
                    ),
                );
            });
        });
        check.detach();

        // Resize: shrink, verify, restore, verify. Platform resizes apply
        // asynchronously, so each check waits for later frames.
        // `resize` sets the content size; outer bounds include a title bar on macOS.
        let original = window.viewport_size();
        let shrunk = size(px(900.), px(600.));
        window.resize(shrunk);
        let resize = cx.spawn_in(window, async move |this, cx| {
            let close = |a: Size<Pixels>, b: Size<Pixels>| {
                (a.width - b.width).as_f32().abs() < 2.0
                    && (a.height - b.height).as_f32().abs() < 2.0
            };
            cx.background_executor()
                .timer(Duration::from_millis(700))
                .await;
            let _ = this.update_in(cx, |wb, window, cx| {
                let now = window.viewport_size();
                wb.metrics.check(
                    "resize_shrink_applied",
                    close(now, shrunk),
                    format!(
                        "requested 900x600, window reports {}x{}",
                        now.width.as_f32(),
                        now.height.as_f32()
                    ),
                );
                window.resize(original);
                cx.notify();
            });
            cx.background_executor()
                .timer(Duration::from_millis(700))
                .await;
            let _ = this.update_in(cx, |wb, window, cx| {
                let now = window.viewport_size();
                wb.metrics.check(
                    "resize_restore_applied",
                    close(now, original),
                    format!(
                        "requested {}x{}, window reports {}x{}",
                        original.width.as_f32(),
                        original.height.as_f32(),
                        now.width.as_f32(),
                        now.height.as_f32()
                    ),
                );
                cx.notify();
            });
        });
        resize.detach();
        cx.notify();
    }

    fn finish(q: Qualifier, wb: &mut Workbench, cx: &mut Context<Workbench>) {
        for (k, v) in &q.notes {
            wb.metrics.note(k.clone(), v.clone());
        }
        let max_resident = wb.history.max_resident;
        wb.metrics.check(
            "history_never_loads_all_rows",
            max_resident < 100_000,
            format!(
                "max resident summaries {max_resident}; {} summaries materialized in total over the run",
                wb.history.materialized_total
            ),
        );
        let max_detail = wb.max_detail_bytes;
        wb.metrics.check(
            "selection_does_not_retain_bodies",
            max_detail as u64 <= crate::app::BODY_WINDOW,
            format!(
                "max body bytes held by the detail view at any time {max_detail} (window cap {}); {} large-body selections",
                crate::app::BODY_WINDOW,
                wb.metrics.series.get("select_to_body_window_render_large").map_or(0, |s| s.len())
            ),
        );
        wb.metrics.note("selections", q.selections.to_string());
        wb.metrics
            .note("filters_applied", q.filters_applied.to_string());
        wb.metrics.note("appended_rows", wb.appended.to_string());
        wb.metrics
            .note("final_total_rows", wb.history.total().to_string());
        wb.metrics
            .note("stale_results_discarded", wb.stale_discarded.to_string());
        wb.metrics
            .note("reads_skipped_after_cancel", wb.reads_skipped.to_string());
        wb.metrics.note(
            "reads_cancelled_by_newer_selection",
            wb.cancelled_reads
                .load(std::sync::atomic::Ordering::Relaxed)
                .to_string(),
        );
        let idle_queued = wb.queued_bytes.load(std::sync::atomic::Ordering::Relaxed);
        wb.metrics.check(
            "queued_bytes_drain_at_idle",
            idle_queued == 0,
            format!("{idle_queued} queued read bytes after the idle period"),
        );
        wb.metrics
            .note("run_duration_s", q.duration.as_secs().to_string());
        let _ = std::fs::create_dir_all(&q.out);
        let path = q.out.join("qualification.json");
        match std::fs::write(&path, wb.metrics.to_json()) {
            Ok(()) => eprintln!("qualification report written to {}", path.display()),
            Err(e) => eprintln!("failed to write {}: {e}", path.display()),
        }
        cx.quit();
    }
}
