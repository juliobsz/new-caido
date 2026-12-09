//! `--features product-api`: drives the product contract from draft #14,
//! `ProjectReader::backup_to(&Path)` and `workbench_core::restore_backup`,
//! with the same live writer, seed stream, collision set and Python oracle.
//!
//! Observation sources are kept apart in every check name:
//! - `[api]`   product behaviour through the public API only;
//! - `[fault]` fixture-only fault injection (process kill, racing creator).

use super::*;
use std::sync::mpsc;
use workbench_core::{ProjectReader, restore_backup};

fn kind(err: &ProjectError) -> String {
    let dbg = format!("{err:?}");
    dbg.split([' ', '{', '(']).next().unwrap_or("").to_string()
}

fn spawn_writer(
    mut project: Project,
    body: BodyId,
    w: Arc<WriterShared>,
) -> thread::JoinHandle<Result<(u64, Project), String>> {
    thread::spawn(move || {
        let mut offset = 0u64;
        let mut k = 0usize;
        while !w.stop.load(Ordering::Relaxed) {
            let size = COMMIT_SIZES[k % COMMIT_SIZES.len()];
            k += 1;
            let bytes = stream_bytes(TARGET_SEED, offset, size);
            match project.append_body_bytes(body, &bytes) {
                Ok(r) => {
                    offset = r.committed_len;
                    w.acks.lock().unwrap().push((offset, Instant::now()));
                }
                Err(err) => {
                    *w.error.lock().unwrap() = Some(err.to_string());
                    return Err(err.to_string());
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
        Ok((offset, project))
    })
}

fn max_ack_gap_ms(w: &WriterShared, from: Instant, to: Instant) -> f64 {
    let acks = w.acks.lock().unwrap();
    let mut times: Vec<Instant> = acks
        .iter()
        .map(|(_, t)| *t)
        .filter(|t| *t >= from && *t <= to)
        .collect();
    times.insert(0, from);
    times.push(to);
    times
        .windows(2)
        .map(|p| p[1].duration_since(p[0]).as_secs_f64() * 1000.0)
        .fold(0.0, f64::max)
}

fn stage_dirs(dir: &Path) -> Vec<String> {
    list_dir(dir)
        .into_iter()
        .filter(|n| n.starts_with(".wb-snapshot-"))
        .collect()
}

fn lines_from(child: &mut std::process::Child) -> mpsc::Receiver<String> {
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

fn wait_for(rx: &mpsc::Receiver<String>, prefix: &str, secs: u64) -> Option<String> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(line) if line.starts_with(prefix) => return Some(line),
            Ok(_) => {}
            Err(_) => return None,
        }
    }
    None
}

/// Child: owns the source and its writer, then backs up in a loop until killed.
pub(super) fn child_backup_loop(src: &Path, dest_dir: &Path) -> ! {
    let (project, ids, _secret, _conn) = build_source(src).expect("child source");
    let w = Arc::new(WriterShared::default());
    let reader = project.open_reader().expect("reader");
    let _writer = spawn_writer(project, ids.target_body, Arc::clone(&w));
    while w.ack_count() < 50 {
        thread::sleep(Duration::from_millis(5));
    }
    println!("READY {} {}", ids.project_id, ids.target_body.as_i64());
    let _ = io::stdout().flush();
    for i in 0.. {
        println!("BEGIN {i}");
        let _ = io::stdout().flush();
        let r = reader.backup_to(&dest_dir.join(format!("b{i}.wbproj")));
        println!("DONE {i} {}", r.is_ok());
        let _ = io::stdout().flush();
    }
    unreachable!()
}

/// Child: restores the same backup in a loop until killed.
pub(super) fn child_restore_loop(backup: &Path, dest_dir: &Path) -> ! {
    for i in 0.. {
        println!("BEGIN {i}");
        let _ = io::stdout().flush();
        let r = restore_backup(backup, &dest_dir.join(format!("r{i}.wbproj")));
        println!("DONE {i} {}", r.is_ok());
        let _ = io::stdout().flush();
    }
    unreachable!()
}

pub(super) fn run_product(args: &[String]) -> i32 {
    let mut evidence: Option<PathBuf> = None;
    let mut keep = false;
    let mut python = "python".to_string();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {
                evidence = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--keep" => keep = true,
            "--python" => {
                python = args[i + 1].clone();
                i += 1;
            }
            other => {
                eprintln!("unknown argument {other}");
                return 2;
            }
        }
        i += 1;
    }
    let work = std::env::temp_dir().join(format!("m42-product-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work);
    for d in ["src", "backups", "restored", "collide", "kill-b", "kill-r", "race"] {
        fs::create_dir_all(work.join(d)).unwrap();
    }
    let mut ctx = Ctx {
        work: work.clone(),
        checks: Checks::default(),
        results: Vec::new(),
        oracle_artifacts: Vec::new(),
    };
    println!("work dir: {}", work.display());

    let src = work.join("src").join("live.wbproj");
    let (project, ids, secret, live_conn) = match build_source(&src) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("source: {e}");
            return 1;
        }
    };
    let pid = ids.project_id.clone();
    let tb = Some(ids.target_body.as_i64());
    let reader: ProjectReader = project.open_reader().unwrap();
    let writer = Arc::new(WriterShared::default());
    let writer_thread = spawn_writer(project, ids.target_body, Arc::clone(&writer));
    while writer.ack_count() < 20 {
        thread::sleep(Duration::from_millis(5));
    }

    // ---------------- P1: backup_to during writer commits (repeated) ----------------
    let mut p1 = Vec::new();
    let mut first_backup: Option<(PathBuf, u64)> = None;
    let mut biggest: Option<PathBuf> = None;
    for round in 0..6 {
        let dest = work.join("backups").join(format!("p1-{round}.wbproj"));
        let acks_before = writer.ack_count();
        let t = Instant::now();
        let r = reader.backup_to(&dest);
        let t_end = Instant::now();
        let ms = t_end.duration_since(t).as_secs_f64() * 1000.0;
        let acks_during = writer.ack_count() - acks_before;
        let gap = max_ack_gap_ms(&writer, t, t_end);
        let v = r
            .as_ref()
            .map_err(|e| e.to_string())
            .and_then(|()| validate_file(&dest, tb));
        let ok = match &v {
            Ok(v) => {
                let len = v.target_committed_len.unwrap_or(-1) as u64;
                let floor = writer.last_ack_before(t);
                let good = v.integrity == "ok"
                    && v.foreign_keys_violations == 0
                    && v.tables_ok
                    && v.project_id == pid
                    && v.target_completeness.as_deref() == Some("in_progress")
                    && writer.acked(len)
                    && len >= floor;
                if good && first_backup.is_none() {
                    first_backup = Some((dest.clone(), len));
                }
                if good {
                    biggest = Some(dest.clone());
                    ctx.oracle_artifacts.push(o(vec![
                        ("label", s(format!("api-backup_to-round{round}"))),
                        ("path", p(&dest)),
                        ("target_body_id", n(ids.target_body.as_i64())),
                        ("target_len", n(len)),
                        ("target_completeness", s("in_progress")),
                        ("target_terminal_reason", J::Null),
                    ]));
                }
                good
            }
            Err(_) => false,
        };
        ctx.checks.check(
            &format!("[api] P1.{round} backup_to under live writer: valid snapshot at an acknowledged boundary"),
            ok,
            format!(
                "{ms:.0} ms, writer commits during={acks_during}, max writer gap={gap:.0} ms, {:?}",
                v.as_ref().map(|v| (v.target_committed_len, v.exchange_count)).map_err(Clone::clone)
            ),
        );
        p1.push(o(vec![
            ("round", n(round)),
            ("elapsed_ms", J::F(ms)),
            ("writer_commits_during", n(acks_during as u64)),
            ("max_writer_gap_ms", J::F(gap)),
            ("bytes", n(fs::metadata(&dest).map_or(0, |m| m.len()))),
            (
                "target_committed_len",
                v.as_ref().ok().and_then(|v| v.target_committed_len).map_or(J::Null, n),
            ),
            ("user_private", is_user_private(&dest).ok().map_or(J::Null, J::B)),
            ("result", r.as_ref().map_or_else(|e| s(e.to_string()), |()| s("ok"))),
        ]));
        thread::sleep(Duration::from_millis(300));
    }
    ctx.checks.check(
        "[api] P1 published backups are user-private",
        list_dir(&work.join("backups"))
            .iter()
            .all(|n| is_user_private(&work.join("backups").join(n)).unwrap_or(false)),
        format!("{:?}", list_dir(&work.join("backups"))),
    );
    ctx.checks.check(
        "[api] P1 leaves no stage directories behind",
        stage_dirs(&work.join("backups")).is_empty(),
        format!("{:?}", stage_dirs(&work.join("backups"))),
    );
    ctx.record("p1_backup_to_live", J::A(p1));

    // ---------------- P3: collisions for backup_to and restore_backup ----------------
    let collide = work.join("collide");
    let existing = collide.join("existing.wbproj");
    {
        let mut op = Project::create(&existing).unwrap();
        let ex = op.begin_exchange(&request("GET", "other.test", "/keep", 1)).unwrap();
        op.finish_message(ex.request_revision_id, &FinishMessage::complete()).unwrap();
        op.finish_exchange(ex.exchange_id, &FinishExchange::complete(Some(2), Some(1)))
            .unwrap();
        op.close().unwrap();
    }
    let foreign = collide.join("notes.txt");
    fs::write(&foreign, b"user file that must survive").unwrap();
    let stale_wal = collide.join("stale-wal.wbproj");
    let fw = make_foreign_wal(&collide);
    fs::copy(&fw, with_suffix(&stale_wal, "-wal")).unwrap();
    let stale_lock = collide.join("stale-lock.wbproj");
    fs::write(with_suffix(&stale_lock, ".lock"), b"").unwrap();
    let cases: Vec<(&str, PathBuf)> = vec![
        ("existing project", existing.clone()),
        ("foreign file", foreign.clone()),
        ("stale -wal only", stale_wal.clone()),
        ("stale .lock only", stale_lock.clone()),
        ("live source path", src.clone()),
        ("sidecar-like name", collide.join("x.wbproj-wal")),
        ("missing folder", collide.join("missing").join("x.wbproj")),
    ];
    let backup_src = first_backup.as_ref().map(|(p, _)| p.clone());
    let backup_src_hash = backup_src.as_ref().map(|p| file_set_hashes(p));
    let mut p3 = Vec::new();
    for (label, dest) in &cases {
        for op in ["backup_to", "restore_backup"] {
            let before = file_set_hashes(dest);
            let dir_before = list_dir(dest.parent().unwrap());
            let r = match op {
                "backup_to" => reader.backup_to(dest),
                _ => match &backup_src {
                    Some(b) => restore_backup(b, dest),
                    None => continue,
                },
            };
            let after = file_set_hashes(dest);
            let dir_after = list_dir(dest.parent().unwrap());
            let refused = r.is_err();
            let preserved = before == after && dir_before == dir_after;
            ctx.checks.check(
                &format!("[api] P3 {op} → {label}: refused, destination folder unchanged"),
                refused && (*label == "live source path" || preserved),
                format!(
                    "{}; preserved={preserved}",
                    r.as_ref().err().map_or("ACCEPTED".into(), |e| format!("{}: {e}", kind(e)))
                ),
            );
            p3.push(o(vec![
                ("case", s(*label)),
                ("op", s(op)),
                ("error_kind", r.as_ref().err().map_or(J::Null, |e| s(kind(e)))),
                ("preserved", J::B(preserved)),
            ]));
        }
    }
    let existing_ok = Project::open(&existing).map(|p| {
        let c = p.exchange_count().unwrap_or(0);
        let _ = p.close();
        c
    });
    ctx.checks.check(
        "[api] P3 existing project still opens with its exchange",
        matches!(existing_ok, Ok(1)),
        format!("{:?}", existing_ok.map_err(|e| e.to_string())),
    );
    ctx.record("p3_collisions", J::A(p3));

    // ---------------- P4: restore_backup refuses non-standalone sources ----------------
    {
        let r = restore_backup(&src, &work.join("restored").join("from-live.wbproj"));
        ctx.checks.check(
            "[api] P4 restore_backup from the live project path refused",
            r.is_err() && !work.join("restored").join("from-live.wbproj").exists(),
            r.as_ref().err().map_or("ACCEPTED".into(), |e| format!("{}: {e}", kind(e))),
        );
        if let Some(b) = &backup_src {
            let side = with_suffix(b, "-shm");
            fs::write(&side, b"").unwrap();
            let r = restore_backup(b, &work.join("restored").join("with-sidecar.wbproj"));
            fs::remove_file(&side).unwrap();
            ctx.checks.check(
                "[api] P4 restore_backup from a backup with a sidecar beside it refused",
                r.is_err(),
                r.as_ref().err().map_or("ACCEPTED".into(), |e| format!("{}: {e}", kind(e))),
            );
        }
    }

    // ---------------- P5: [fault] destination created during backup_to ----------------
    {
        let mut p5 = Vec::new();
        for (k, delay) in [5u64, 30, 80].into_iter().enumerate() {
            let dest = work.join("race").join(format!("race-{k}.wbproj"));
            let racer = dest.clone();
            let start = Instant::now();
            let h = thread::spawn(move || {
                thread::sleep(Duration::from_millis(delay));
                let created = File::options().write(true).create_new(true).open(&racer).map(|mut f| {
                    f.write_all(b"racing creator").unwrap();
                });
                (created.is_ok(), start.elapsed())
            });
            let r = reader.backup_to(&dest);
            let took = start.elapsed();
            let (racer_won, at) = h.join().unwrap();
            let bytes = fs::read(&dest).unwrap_or_default();
            let racer_landed_before_finish = at < took;
            let ok = if racer_won {
                // Racer created the file. Product must refuse and keep its bytes.
                r.is_err() && bytes == b"racing creator"
            } else {
                // Product published first; racer was refused by create_new.
                r.is_ok() && validate_file(&dest, tb).is_ok()
            };
            ctx.checks.check(
                &format!("[fault] P5.{k} racing creator at +{delay} ms during backup_to"),
                ok && stage_dirs(&work.join("race")).is_empty(),
                format!(
                    "racer_won={racer_won} at {:.0} ms, backup took {:.0} ms, result={}",
                    at.as_secs_f64() * 1000.0,
                    took.as_secs_f64() * 1000.0,
                    r.as_ref().map_or_else(|e| format!("{}: {e}", kind(e)), |()| "published".into())
                ),
            );
            p5.push(o(vec![
                ("delay_ms", n(delay)),
                ("racer_won", J::B(racer_won)),
                ("racer_landed_before_finish", J::B(racer_landed_before_finish)),
                ("backup_ms", J::F(took.as_secs_f64() * 1000.0)),
                ("result", r.as_ref().map_or_else(|e| s(kind(e)), |()| s("published"))),
            ]));
        }
        ctx.record("p5_publish_race", J::A(p5));
    }

    // ---------------- P2: restore_backup to fresh destination ----------------
    if let Some((b, len)) = &first_backup {
        let before = file_set_hashes(b);
        let restored = work.join("restored").join("restored.wbproj");
        let t = Instant::now();
        let r = restore_backup(b, &restored);
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        ctx.checks.check(
            "[api] P2 restore_backup to fresh destination",
            r.is_ok() && stage_dirs(&work.join("restored")).is_empty(),
            format!("{ms:.0} ms {:?}", r.as_ref().map_err(|e| e.to_string())),
        );
        ctx.checks.check(
            "[api] P2 backup file unchanged by restore (no sidecars, no lock created)",
            before == file_set_hashes(b),
            format!("{:?}", file_set_hashes(b).keys().collect::<Vec<_>>()),
        );
        ctx.checks.check(
            "[api] P2 restored file user-private",
            is_user_private(&restored).unwrap_or(false),
            String::new(),
        );
        match Project::open(&restored) {
            Ok(mut rp) => {
                let report = rp.recovery_report();
                let meta = rp.read_body_meta(ids.target_body).unwrap();
                let prefix = rp
                    .read_body_range(ids.target_body, 0, *len as usize + 4096)
                    .unwrap();
                let det = rp.read_exchange(ids.target_exchange).unwrap();
                let sib = rp.read_exchange(ids.sibling_exchange).unwrap();
                ctx.checks.check(
                    "[api] P2 first open of restored project: recovery marks 1/1/1/1 interrupted",
                    report
                        == RecoveryReport {
                            connections_interrupted: 1,
                            exchanges_interrupted: 1,
                            revisions_interrupted: 1,
                            bodies_interrupted: 1,
                        },
                    format!("{report:?}"),
                );
                ctx.checks.check(
                    "[api] P2 restored body keeps exact committed prefix, interrupted",
                    meta.committed_len == *len
                        && meta.completeness == BodyCompleteness::Interrupted
                        && prefix.bytes == stream_bytes(TARGET_SEED, 0, *len as usize),
                    format!("len={} sha256={}", meta.committed_len, sha256_hex(&prefix.bytes)),
                );
                ctx.checks.check(
                    "[api] P2 restored exchange states",
                    det.summary.state == ExchangeState::Interrupted
                        && det.request.state == MessageState::Complete
                        && sib.summary.state == ExchangeState::Complete,
                    format!("{:?}/{:?}/{:?}", det.summary.state, det.request.state, sib.summary.state),
                );
                let ca = rp.read_ca_identity().unwrap();
                let status = evaluate_trust_status(
                    ca.as_ref(),
                    &MemoryCredentialStore::with_backend_name("m42 empty restore-machine store"),
                );
                ctx.checks.check(
                    "[api] P2 restored project: same ID + credential_ref; MissingPrivateKey without key",
                    rp.info().id.as_str() == pid
                        && ca.as_ref().map(|c| c.credential_ref.as_str()) == Some(ids.credential_ref.as_str())
                        && matches!(status, TrustStatus::MissingPrivateKey { .. }),
                    format!("id={} {}", rp.info().id, status.badge_label()),
                );
                let before_count = rp.exchange_count().unwrap();
                let ex = rp
                    .begin_exchange(&request("GET", "after-restore.test", "/fresh", 10_000))
                    .unwrap();
                rp.finish_message(ex.request_revision_id, &FinishMessage::complete()).unwrap();
                rp.finish_exchange(ex.exchange_id, &FinishExchange::complete(Some(10_001), Some(1)))
                    .unwrap();
                ctx.checks.check(
                    "[api] P2 fresh exchange after restore takes next sequence",
                    ex.seq as usize == before_count + 1,
                    format!("seq={}", ex.seq),
                );
                rp.close().unwrap();
                ctx.oracle_artifacts.push(o(vec![
                    ("label", s("api-restore_backup-after-recovery")),
                    ("path", p(&restored)),
                    ("target_body_id", n(ids.target_body.as_i64())),
                    ("target_len", n(*len)),
                    ("target_completeness", s("interrupted")),
                    ("target_terminal_reason", s(RECOVERY_INTERRUPTED_REASON)),
                ]));
                let again = restore_backup(b, &restored);
                ctx.checks.check(
                    "[api] P2 restoring again onto the restored project refused",
                    again.is_err(),
                    again.as_ref().err().map_or("ACCEPTED".into(), |e| kind(e)),
                );
            }
            Err(e) => {
                ctx.checks.check("[api] P2 restored project opens", false, e.to_string());
            }
        }
    }
    let _ = backup_src_hash;

    // ---------------- stop writer, close, source preserved ----------------
    writer.stop.store(true, Ordering::Relaxed);
    drop(reader);
    let (final_len, mut project) = writer_thread.join().unwrap().expect("writer");
    project.finish_message(ids.target_rev, &FinishMessage::complete()).unwrap();
    project
        .finish_exchange(ids.target_exchange, &FinishExchange::complete(Some(9_000), Some(1)))
        .unwrap();
    project.finish_connection(live_conn, ConnectionState::Closed, Some(9_001)).unwrap();
    project.close().unwrap();
    {
        let p0 = Project::open(&src).unwrap();
        let meta = p0.read_body_meta(ids.target_body).unwrap();
        let bytes = p0.read_body_range(ids.target_body, 0, final_len as usize + 1).unwrap();
        ctx.checks.check(
            "[api] source preserved after all backups: clean reopen, full body",
            p0.recovery_report() == RecoveryReport::default()
                && meta.completeness == BodyCompleteness::Complete
                && bytes.bytes == stream_bytes(TARGET_SEED, 0, final_len as usize),
            format!("len={final_len} commits={}", writer.ack_count()),
        );
        p0.close().unwrap();
        ctx.oracle_artifacts.push(o(vec![
            ("label", s("source-final")),
            ("path", p(&src)),
            ("target_body_id", n(ids.target_body.as_i64())),
            ("target_len", n(final_len)),
            ("target_completeness", s("complete")),
            ("target_terminal_reason", J::Null),
        ]));
    }

    // ---------------- P6: [fault] app process killed during backup_to ----------------
    let exe = std::env::current_exe().unwrap();
    {
        let mut p6 = Vec::new();
        for (trial, delay_ms) in [0u64, 15, 40, 90, 160].into_iter().enumerate() {
            let tdir = work.join("kill-b").join(format!("t{trial}"));
            fs::create_dir_all(&tdir).unwrap();
            let csrc = tdir.join("app.wbproj");
            let out = tdir.join("out");
            fs::create_dir_all(&out).unwrap();
            let mut child = Command::new(&exe)
                .arg("product-child-backup")
                .arg(&csrc)
                .arg(&out)
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap();
            let rx = lines_from(&mut child);
            let ready = wait_for(&rx, "READY", 120);
            let mut parts = ready.as_deref().unwrap_or("").split_whitespace().skip(1);
            let cpid = parts.next().unwrap_or("").to_string();
            let cbody: i64 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(-1);
            // Let one backup complete, then kill during the next.
            let _ = wait_for(&rx, "DONE 0", 60);
            let _ = wait_for(&rx, "BEGIN 1", 60);
            thread::sleep(Duration::from_millis(delay_ms));
            child.kill().unwrap();
            let _ = child.wait();
            let mut seen = Vec::new();
            while let Ok(l) = rx.try_recv() {
                seen.push(l);
            }
            let finished_1 = seen.iter().any(|l| l.starts_with("DONE 1"));
            // Every published name must be a complete, valid backup.
            let mut published = Vec::new();
            let mut all_valid = true;
            for name in list_dir(&out).into_iter().filter(|n| n.ends_with(".wbproj")) {
                let v = validate_file(&out.join(&name), Some(cbody));
                let good = v.as_ref().is_ok_and(|v| {
                    v.integrity == "ok" && v.project_id == cpid && v.target_completeness.as_deref() == Some("in_progress")
                });
                all_valid &= good;
                published.push(format!("{name}:{}", if good { "valid" } else { "INVALID" }));
            }
            let stale = stage_dirs(&out);
            let stale_files: Vec<String> = stale
                .iter()
                .flat_map(|d| list_dir(&out.join(d)).into_iter().map(move |f| format!("{d}/{f}")))
                .collect();
            let b1_present = out.join("b1.wbproj").exists();
            // App restarts: source recovers, retry to the interrupted name.
            let retry = Project::open(&csrc).and_then(|p0| {
                let rep = p0.recovery_report();
                let r = p0.open_reader().and_then(|r| {
                    let x = r.backup_to(&out.join("b1.wbproj"));
                    drop(r);
                    x
                });
                let _ = p0.close();
                r.map(|()| rep)
            });
            // Disk state is authoritative: the kill can land after the
            // product's atomic publish but before the child prints DONE.
            let ok = all_valid
                && (!finished_1 || b1_present)
                && if b1_present {
                    matches!(retry, Err(ProjectError::AlreadyExists { .. }))
                } else {
                    retry.is_ok()
                };
            ctx.checks.check(
                &format!("[fault] P6.{trial} kill +{delay_ms} ms into backup_to #1: only complete backups published; retry ok"),
                ok,
                format!(
                    "backup#1 finished={finished_1}, published={published:?}, stale stage={stale_files:?}, retry={:?}",
                    retry.as_ref().map_err(|e| format!("{}: {e}", kind(e)))
                ),
            );
            p6.push(o(vec![
                ("delay_ms", n(delay_ms)),
                ("backup1_finished_before_kill", J::B(finished_1)),
                ("backup1_published", J::B(b1_present)),
                ("published", J::A(published.into_iter().map(s).collect())),
                ("stale_stage_entries", J::A(stale_files.iter().cloned().map(s).collect())),
                (
                    "retry",
                    retry.as_ref().map_or_else(|e| s(format!("{}: {e}", kind(e))), |rep| s(format!("ok; source recovery {rep:?}"))),
                ),
            ]));
        }
        ctx.record("p6_kill_during_backup_to", J::A(p6));
    }

    // ---------------- P7: [fault] process killed during restore_backup ----------------
    if let Some(big) = &biggest {
        let mut p7 = Vec::new();
        let big_hash = file_set_hashes(big);
        let big_len = fs::metadata(big).map_or(0, |m| m.len());
        for (trial, delay_ms) in [0u64, 2, 5, 10, 20].into_iter().enumerate() {
            let out = work.join("kill-r").join(format!("t{trial}"));
            fs::create_dir_all(&out).unwrap();
            let mut child = Command::new(&exe)
                .arg("product-child-restore")
                .arg(big)
                .arg(&out)
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap();
            let rx = lines_from(&mut child);
            let _ = wait_for(&rx, "DONE 0", 60);
            let _ = wait_for(&rx, "BEGIN 1", 60);
            thread::sleep(Duration::from_millis(delay_ms));
            child.kill().unwrap();
            let _ = child.wait();
            let mut published = Vec::new();
            let mut all_valid = true;
            for name in list_dir(&out).into_iter().filter(|n| n.ends_with(".wbproj")) {
                let good = validate_file(&out.join(&name), tb).is_ok_and(|v| v.integrity == "ok" && v.project_id == pid);
                all_valid &= good;
                published.push(format!("{name}:{}", if good { "valid" } else { "INVALID" }));
            }
            let stale = stage_dirs(&out);
            let stale_files: Vec<String> = stale
                .iter()
                .flat_map(|d| {
                    let dd = out.join(d);
                    list_dir(&dd).into_iter().map(move |f| {
                        let len = fs::metadata(dd.join(&f)).map_or(0, |m| m.len());
                        format!("{d}/{f} ({len} B)")
                    })
                })
                .collect();
            let retry_dest = out.join(format!("retry-{trial}.wbproj"));
            let retry = restore_backup(big, &retry_dest);
            let r1 = out.join("r1.wbproj");
            let retry_same = if r1.exists() { None } else { Some(restore_backup(big, &r1)) };
            let ok = all_valid
                && retry.is_ok()
                && retry_same.as_ref().is_none_or(|r| r.is_ok())
                && big_hash == file_set_hashes(big);
            ctx.checks.check(
                &format!("[fault] P7.{trial} kill +{delay_ms} ms into restore_backup #1: only complete restores published; source backup unchanged; retry ok"),
                ok,
                format!("published={published:?}, stale stage={stale_files:?}, retry_same_name={:?}",
                    retry_same.as_ref().map(|r| r.as_ref().map_err(|e| e.to_string()))),
            );
            p7.push(o(vec![
                ("delay_ms", n(delay_ms)),
                ("published", J::A(published.into_iter().map(s).collect())),
                ("stale_stage_entries", J::A(stale_files.into_iter().map(s).collect())),
                ("retry_fresh_ok", J::B(retry.is_ok())),
            ]));
        }
        ctx.record(
            "p7_kill_during_restore_backup",
            o(vec![("backup_bytes", n(big_len)), ("trials", J::A(p7))]),
        );
    }

    // ---------------- P8: credential boundary ----------------
    {
        let (scanned, hits) = scan_for_key(&work, &secret);
        ctx.checks.check(
            "[api] P8 no private-key material in source, backups, stages or restores",
            hits.is_empty() && secret.scalar.is_some(),
            format!("scanned {scanned} files (child projects have their own keys, not scanned for); hits={hits:?}"),
        );
    }
    drop(secret);

    // ---------------- oracle + report ----------------
    let manifest = o(vec![
        ("target_seed", n(TARGET_SEED)),
        ("project_id", s(pid.clone())),
        ("credential_ref", s(ids.credential_ref.clone())),
        ("ca_fingerprint_sha256", s(ids.ca_fingerprint.clone())),
        ("bodies", bodies_manifest(&ids)),
        ("artifacts", J::A(std::mem::take(&mut ctx.oracle_artifacts))),
    ]);
    let manifest_path = work.join("oracle-manifest.json");
    fs::write(&manifest_path, manifest.render()).unwrap();
    let oracle_out = work.join("oracle-result.json");
    let status = Command::new(&python)
        .arg("-I")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("oracle.py"))
        .arg(&manifest_path)
        .arg(&oracle_out)
        .status();
    ctx.checks.check(
        "[api] independent Python oracle accepts every product artifact",
        status.as_ref().is_ok_and(|s| s.success()),
        format!("{status:?}"),
    );
    let report = o(vec![
        ("fixture", s("m42-backup-a8b67ed-opus-01 product-api")),
        ("product", s("draft #14 @16f364c63ca369e1626eb6d3544d9297218847b1")),
        (
            "platform",
            o(vec![
                ("os", s(std::env::consts::OS)),
                ("arch", s(std::env::consts::ARCH)),
                ("sqlite_rust_bundled", s(rusqlite::version())),
            ]),
        ),
        ("results", J::O(std::mem::take(&mut ctx.results))),
        ("checks", ctx.checks.json()),
        ("failed", n(ctx.checks.failed() as u64)),
        ("oracle_raw", s(fs::read_to_string(&oracle_out).unwrap_or_default())),
    ]);
    if let Some(path) = &evidence {
        fs::write(path, report.render()).unwrap();
        println!("wrote {}", path.display());
    }
    println!("\n{} checks, {} failed", ctx.checks.items.len(), ctx.checks.failed());
    if keep {
        println!("kept {}", work.display());
    } else {
        let _ = fs::remove_dir_all(&work);
    }
    i32::from(ctx.checks.failed() != 0)
}
