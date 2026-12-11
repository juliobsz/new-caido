//! Headless memory / queue diagnosis harness (local, not product code).
//!
//! usage: mem_harness <project.wbproj> <browse|capture-only> <cycles> <load_s> <idle_s> <rate> <gauges.csv>
//!
//! Opens the project through `WorkbenchCore`, starts the loopback capture
//! listener on an ephemeral port with an in-process origin, and drives `rate`
//! appends per second for `load_s`, then idles `idle_s`, for `cycles`. In
//! `browse` mode it also runs the desktop's live-refresh loop with the real
//! `BrowseSession` on one history reader, back to back as the desktop does.
//! After the cycles it replaces the BrowseSession (as a filter change does),
//! idles, then stops capture and idles again. Every 500 ms it writes core-side
//! gauges; process memory is sampled externally by pid.
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use workbench_core::browse::{BrowseSession, DEFAULT_PAGE_SIZE};
use workbench_core::{CaptureConfig, CoreNotification, WorkbenchCore};

fn origin() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let mut req = Vec::new();
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let body = b"synthetic-append-body-0123456789";
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(body);
            });
        }
    });
    addr
}

fn one_request(proxy: SocketAddr, origin: SocketAddr, i: u64) -> bool {
    let Ok(mut s) = TcpStream::connect(proxy) else { return false };
    let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
    let req = format!(
        "GET http://{origin}/append/{i} HTTP/1.1\r\nHost: {origin}\r\nX-Seq: {i}\r\nConnection: close\r\n\r\n"
    );
    if s.write_all(req.as_bytes()).is_err() { return false; }
    let mut out = Vec::new();
    s.read_to_end(&mut out).is_ok() && out.starts_with(b"HTTP/1.1 200")
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (path, mode) = (&a[1], a[2].as_str());
    let cycles: u32 = a[3].parse().unwrap();
    let load_s: u64 = a[4].parse().unwrap();
    let idle_s: u64 = a[5].parse().unwrap();
    let rate: u64 = a[6].parse().unwrap();
    let mut out = std::fs::File::create(&a[7]).unwrap();
    writeln!(out, "t_s,phase,cycle,sent_ok,sent_fail,resident_rows,resident_pages,row_count,refreshes,refresh_ms_total,queued_bytes,peak_bytes,queued_msgs,peak_msgs,notif_dropped").unwrap();

    let browse = mode == "browse";
    let mut core = WorkbenchCore::new();
    let info = core.open_project(path).expect("open");
    let reader = core.open_reader().expect("reader");
    let mut session_id = 1u64;
    let mut session = BrowseSession::new(session_id, info.id.clone(), DEFAULT_PAGE_SIZE);
    if browse {
        let req = session.next_page_request().expect("page 0");
        let res = req.run(&reader);
        session.accept_page(req, res);
    }
    let origin = origin();
    let cap = core.start_capture(CaptureConfig::loopback(0)).expect("capture");
    let proxy = cap.bind_addr;
    eprintln!("pid={} proxy={proxy} origin={origin} mode={mode}", std::process::id());

    let ok = Arc::new(AtomicU64::new(0));
    let fail = Arc::new(AtomicU64::new(0));
    let start = Instant::now();
    let mut refreshes = 0u64;
    let mut refresh_ms = 0f64;
    let mut dropped = 0usize;
    let mut live_needed = false;
    let mut updated = Vec::new();
    let mut next_log = Instant::now();
    let mut seq = 0u64;

    let mut run_phase = |core: &mut WorkbenchCore,
                         session: &mut BrowseSession,
                         phase: &str,
                         cycle: u32,
                         secs: u64,
                         load: bool,
                         browse: bool| {
        let stop = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::new();
        if load {
            let per = Duration::from_secs_f64(1.0 / rate as f64);
            let t0 = Instant::now();
            let total = rate * secs;
            let next = Arc::new(AtomicU64::new(0));
            let base = seq;
            seq += total;
            for _ in 0..16 {
                let (ok, fail, next, stop) = (ok.clone(), fail.clone(), next.clone(), stop.clone());
                workers.push(thread::spawn(move || loop {
                    let k = next.fetch_add(1, Ordering::AcqRel);
                    if k >= total || stop.load(Ordering::Acquire) { return; }
                    let due = t0 + per * k as u32;
                    let now = Instant::now();
                    if due > now { thread::sleep(due - now); }
                    if one_request(proxy, origin, base + k) { ok.fetch_add(1, Ordering::AcqRel); } else { fail.fetch_add(1, Ordering::AcqRel); }
                }));
            }
        }
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end || (load && workers.iter().any(|w| !w.is_finished())) {
            let _ = core.poll_capture_events();
            let batch = core.drain_notifications();
            dropped += batch.dropped;
            for n in batch.notifications {
                match n {
                    CoreNotification::ExchangeRecorded { .. } => live_needed = true,
                    CoreNotification::ExchangeUpdated { exchange_id, .. } => { live_needed = true; updated.push(exchange_id); }
                    _ => {}
                }
            }
            if batch.dropped > 0 { live_needed = true; }
            let mut did = false;
            if browse && live_needed {
                if let Some(req) = session.live_refresh_request(&updated) {
                    live_needed = false;
                    updated.clear();
                    let t = Instant::now();
                    let res = req.run(&reader);
                    session.accept_live_refresh(req, res);
                    refresh_ms += t.elapsed().as_secs_f64() * 1000.0;
                    refreshes += 1;
                    did = true;
                }
            } else if !browse {
                updated.clear();
                live_needed = false;
            }
            if !did { thread::sleep(Duration::from_millis(1)); }
            if Instant::now() >= next_log {
                next_log += Duration::from_millis(500);
                let g = core.capture_queue_gauges().unwrap_or((0, 0, 0, 0));
                writeln!(out, "{:.3},{phase},{cycle},{},{},{},{},{},{refreshes},{refresh_ms:.1},{},{},{},{},{dropped}",
                    start.elapsed().as_secs_f64(), ok.load(Ordering::Acquire), fail.load(Ordering::Acquire),
                    session.resident_rows(), session.resident_pages(), session.row_count(), g.0, g.1, g.2, g.3).unwrap();
            }
        }
        stop.store(true, Ordering::Release);
        for w in workers { let _ = w.join(); }
    };

    run_phase(&mut core, &mut session, "baseline", 0, idle_s, false, browse);
    for c in 1..=cycles {
        run_phase(&mut core, &mut session, "load", c, load_s, true, browse);
        run_phase(&mut core, &mut session, "idle", c, idle_s, false, browse);
    }
    // Replace the BrowseSession as a filter change does: live rows are dropped.
    session_id += 1;
    session = BrowseSession::new(session_id, info.id.clone(), DEFAULT_PAGE_SIZE);
    if browse {
        let req = session.next_page_request().expect("page 0");
        let res = req.run(&reader);
        session.accept_page(req, res);
    }
    run_phase(&mut core, &mut session, "after-session-reset", 0, idle_s, false, browse);
    let report = core.stop_capture().expect("stop").expect("report");
    eprintln!("stop report: peak_queued_bytes={} clean={}", report.peak_queued_bytes, report.is_clean());
    run_phase(&mut core, &mut session, "after-capture-stop", 0, idle_s, false, false);
    eprintln!("done ok={} fail={}", ok.load(Ordering::Acquire), fail.load(Ordering::Acquire));
}
