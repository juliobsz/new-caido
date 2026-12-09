//! M4.1 field-filter qualification harness (early, not a release measurement).
//!
//! Builds the deterministic release history fixture (`workbench_core::fixture`)
//! through the core write path, then measures candidate SQL for the v1 field
//! filter grammar (`method`, `host`, numeric `status`; equality; conjunction)
//! against several index variants. Every result set is checked against two
//! oracles that never touch an index: the fixture's pure row function and a
//! Rust evaluation of a `NOT INDEXED` full scan. A SQLite authorizer proves
//! filter queries prepare no `body_chunks`/`bodies` read, with a positive
//! control. Cursor stability is checked by committing rows through the
//! product writer between pages.
//!
//! ```text
//! cargo run --release -- --work-dir <dir> [--rows 100000] [--seed 0x...]
//!     [--reps 31] [--insert-burst 5] [--max-disk-mib 2048] [--keep] [--generate-only]
//!     [--out results.json]
//! ```
//!
//! Product schema is never changed in the generated project's pristine file.
//! Index variants are applied to a byte copy (`timing.db`) only.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, OpenFlags, StatementStatus, params_from_iter, types::Value};
use workbench_core::fixture::{self, DEFAULT_SEED, FIXTURE_VERSION, StoreOptions};
use workbench_core::{
    FinishExchange, FinishMessage, HeaderFidelity, HeaderField, ListOrder, NewRequest, NewResponse,
    PROJECT_FORMAT_VERSION, Project,
};

/// Harness format version. Bump when filters, variants or method change.
const BENCH_VERSION: u32 = 1;
/// Matches `workbench_core::browse::DEFAULT_PAGE_SIZE`.
const PAGE_SIZE: i64 = 200;

// --- filter model -------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Method,
    Host,
    Status,
}

impl Field {
    /// Allowlisted column for a grammar field. Values are always bound.
    const fn column(self) -> &'static str {
        match self {
            Self::Method => "e.method",
            Self::Host => "e.authority",
            Self::Status => "e.status_code",
        }
    }
}

#[derive(Clone, Debug)]
enum Lit {
    Text(&'static str),
    Int(i64),
}

#[derive(Clone)]
struct Filter {
    name: &'static str,
    text: &'static str,
    preds: Vec<(Field, Lit)>,
}

fn filters() -> Vec<Filter> {
    use Field::*;
    use Lit::*;
    vec![
        Filter { name: "F0_unfiltered", text: "", preds: vec![] },
        Filter { name: "F1_method", text: "method = GET", preds: vec![(Method, Text("GET"))] },
        Filter {
            name: "F2_host",
            text: "host = api.fixture.test",
            preds: vec![(Host, Text("api.fixture.test"))],
        },
        Filter { name: "F3_status", text: "status = 404", preds: vec![(Status, Int(404))] },
        Filter {
            name: "F4_method_status",
            text: "method = POST and status = 500",
            preds: vec![(Method, Text("POST")), (Status, Int(500))],
        },
        Filter {
            name: "F5_method_host",
            text: "method = GET and host = cdn.fixture.test",
            preds: vec![(Method, Text("GET")), (Host, Text("cdn.fixture.test"))],
        },
        Filter {
            name: "F6_rare_triple",
            text: "method = DELETE and host = admin.fixture.test and status = 401",
            preds: vec![
                (Method, Text("DELETE")),
                (Host, Text("admin.fixture.test")),
                (Status, Int(401)),
            ],
        },
        Filter {
            name: "F7_common_triple",
            text: "method = GET and host = localhost:8080 and status = 200",
            preds: vec![
                (Method, Text("GET")),
                (Host, Text("localhost:8080")),
                (Status, Int(200)),
            ],
        },
        Filter { name: "F8_no_match", text: "method = TRACE", preds: vec![(Method, Text("TRACE"))] },
        Filter {
            name: "F9_no_match_conj",
            text: "host = absent.invalid and status = 200",
            preds: vec![(Host, Text("absent.invalid")), (Status, Int(200))],
        },
    ]
}

/// Key columns of one stored exchange; `status` is `None` for no response.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RowKey {
    seq: i64,
    id: i64,
    method: String,
    host: String,
    status: Option<i64>,
}

fn matches(f: &Filter, r: &RowKey) -> bool {
    f.preds.iter().all(|(field, lit)| match (field, lit) {
        (Field::Method, Lit::Text(v)) => r.method == *v,
        (Field::Host, Lit::Text(v)) => r.host == *v,
        (Field::Status, Lit::Int(v)) => r.status == Some(*v),
        _ => false,
    })
}

/// Summary columns identical to `list_exchanges_query` in
/// `crates/workbench-core/src/project/exchange.rs` at a8b67ed.
const COLUMNS: &str = "SELECT
     e.id, e.seq, e.connection_id, e.stream_id, e.method, e.authority, e.path,
     e.status_code, e.started_at_ms, e.ended_at_ms, e.duration_ms,
     e.state, e.error_category, e.terminal_reason,
     EXISTS (
         SELECT 1 FROM message_revisions r
         WHERE r.exchange_id = e.id AND r.direction = 'response' AND r.source_revision_id IS NULL
     ) AS has_response
 FROM exchanges e";

/// Descending page below cursor `?1`, limit `?2`, then one bound parameter per predicate.
fn page_sql(f: &Filter) -> String {
    let mut sql = format!("{COLUMNS} WHERE e.seq < ?1");
    for (i, (field, _)) in f.preds.iter().enumerate() {
        let _ = write!(sql, " AND {} = ?{}", field.column(), i + 3);
    }
    sql.push_str(" ORDER BY e.seq DESC LIMIT ?2");
    sql
}

/// Ascending live refresh above `?1`, limit `?2`.
fn live_sql(f: &Filter) -> String {
    let mut sql = format!("{COLUMNS} WHERE e.seq > ?1");
    for (i, (field, _)) in f.preds.iter().enumerate() {
        let _ = write!(sql, " AND {} = ?{}", field.column(), i + 3);
    }
    sql.push_str(" ORDER BY e.seq ASC LIMIT ?2");
    sql
}

fn bind(f: &Filter, cursor: i64, limit: i64) -> Vec<Value> {
    let mut v = vec![Value::Integer(cursor), Value::Integer(limit)];
    for (_, lit) in &f.preds {
        v.push(match lit {
            Lit::Text(s) => Value::Text((*s).to_string()),
            Lit::Int(i) => Value::Integer(*i),
        });
    }
    v
}

// --- probed read connection ---------------------------------------------------

#[derive(Default)]
struct Probe {
    body_chunks: AtomicU64,
    bodies: AtomicU64,
    headers: AtomicU64,
}

impl Probe {
    fn body(&self) -> u64 {
        self.body_chunks.load(Relaxed) + self.bodies.load(Relaxed)
    }
    fn body_or_headers(&self) -> u64 {
        self.body() + self.headers.load(Relaxed)
    }
}

/// Read-only connection configured like `Project::open_reader`, with an
/// authorizer counting prepared reads of body and header tables.
fn open_reader(path: &Path, probe: &Arc<Probe>) -> Connection {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_EXRESCODE;
    let mut conn = Connection::open_with_flags(path, flags).expect("open reader");
    conn.execute_batch(
        "PRAGMA query_only = ON; PRAGMA temp_store = MEMORY; PRAGMA busy_timeout = 5000;",
    )
    .expect("reader pragmas");
    let p = Arc::clone(probe);
    conn.authorizer(Some(move |ctx: AuthContext<'_>| {
        if let AuthAction::Read { table_name, .. } = ctx.action {
            let c = match table_name {
                "body_chunks" => Some(&p.body_chunks),
                "bodies" => Some(&p.bodies),
                "message_headers" => Some(&p.headers),
                _ => None,
            };
            if let Some(c) = c {
                c.fetch_add(1, Relaxed);
            }
        }
        Authorization::Allow
    }))
    .expect("authorizer");
    conn
}

struct PageOut {
    ids: Vec<(i64, i64)>,
    vm_steps: i32,
    fullscan_steps: i32,
}

/// One page inside a short read transaction, like `list_exchanges`.
fn read_page(conn: &Connection, sql: &str, args: Vec<Value>) -> PageOut {
    conn.execute_batch("SAVEPOINT wb_read;").unwrap();
    let mut stmt = conn.prepare(sql).expect("prepare page");
    let mut rows = stmt.query(params_from_iter(args)).expect("query page");
    let mut ids = Vec::new();
    while let Some(row) = rows.next().expect("step") {
        let id: i64 = row.get(0).unwrap();
        let seq: i64 = row.get(1).unwrap();
        // Touch every summary column so the cost includes full row decode.
        for c in 2..15 {
            let _: Value = row.get(c).unwrap();
        }
        ids.push((id, seq));
    }
    drop(rows);
    let vm_steps = stmt.get_status(StatementStatus::VmStep);
    let fullscan_steps = stmt.get_status(StatementStatus::FullscanStep);
    drop(stmt);
    conn.execute_batch("RELEASE SAVEPOINT wb_read;").unwrap();
    PageOut { ids, vm_steps, fullscan_steps }
}

fn high_water(conn: &Connection) -> i64 {
    conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM exchanges", [], |r| r.get(0)).unwrap()
}

/// Drains every page of `f` anchored at `hw`; returns `(id, seq)` newest first.
fn drain(conn: &Connection, f: &Filter, hw: i64) -> (Vec<(i64, i64)>, usize) {
    let sql = page_sql(f);
    let mut cursor = hw + 1;
    let mut out = Vec::new();
    let mut pages = 0;
    loop {
        let page = read_page(conn, &sql, bind(f, cursor, PAGE_SIZE));
        pages += 1;
        let n = page.ids.len();
        if let Some(&(_, seq)) = page.ids.last() {
            cursor = seq;
        }
        out.extend(page.ids);
        if (n as i64) < PAGE_SIZE {
            return (out, pages);
        }
    }
}

fn oracle(rows: &[RowKey], f: &Filter, hw: i64) -> Vec<(i64, i64)> {
    let mut v: Vec<(i64, i64)> =
        rows.iter().filter(|r| r.seq <= hw && matches(f, r)).map(|r| (r.id, r.seq)).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    v
}

// --- statistics ---------------------------------------------------------------

#[derive(Clone, Copy)]
struct Stats {
    n: usize,
    min: f64,
    median: f64,
    p95: f64,
    max: f64,
}

fn stats(mut xs: Vec<f64>) -> Stats {
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = xs.len();
    let pct = |p: f64| xs[(((n as f64) * p).ceil() as usize).saturating_sub(1).min(n - 1)];
    Stats { n, min: xs[0], median: pct(0.5), p95: pct(0.95), max: xs[n - 1] }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn stats_json(s: Stats) -> String {
    format!(
        "{{\"n\":{},\"min_ms\":{:.4},\"median_ms\":{:.4},\"p95_ms\":{:.4},\"max_ms\":{:.4}}}",
        s.n, s.min, s.median, s.p95, s.max
    )
}

fn jstr(s: &str) -> String {
    let mut o = String::from("\"");
    for ch in s.chars() {
        match ch {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            c if (c as u32) < 0x20 => {
                let _ = write!(o, "\\u{:04x}", c as u32);
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

// --- arguments ----------------------------------------------------------------

struct Args {
    work_dir: PathBuf,
    rows: u64,
    seed: u64,
    reps: usize,
    insert_burst: u64,
    max_disk_mib: u64,
    keep: bool,
    generate_only: bool,
    out: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        work_dir: std::env::temp_dir(),
        rows: fixture::INITIAL_ROWS,
        seed: DEFAULT_SEED,
        reps: 31,
        insert_burst: 5,
        max_disk_mib: 2048,
        keep: false,
        generate_only: false,
        out: None,
    };
    let mut it = std::env::args().skip(1);
    let num = |v: Option<String>, flag: &str| -> Result<u64, String> {
        let v = v.ok_or(format!("{flag} needs a value"))?;
        match v.strip_prefix("0x") {
            Some(h) => u64::from_str_radix(h, 16),
            None => v.parse(),
        }
        .map_err(|_| format!("{flag}: bad number {v}"))
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--work-dir" => a.work_dir = PathBuf::from(it.next().ok_or("--work-dir needs a path")?),
            "--rows" => a.rows = num(it.next(), "--rows")?,
            "--seed" => a.seed = num(it.next(), "--seed")?,
            "--reps" => a.reps = num(it.next(), "--reps")? as usize,
            "--insert-burst" => a.insert_burst = num(it.next(), "--insert-burst")?,
            "--max-disk-mib" => a.max_disk_mib = num(it.next(), "--max-disk-mib")?,
            "--keep" => a.keep = true,
            "--generate-only" => {
                a.generate_only = true;
                a.keep = true;
            }
            "--out" => a.out = Some(PathBuf::from(it.next().ok_or("--out needs a path")?)),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if a.reps < 3 {
        return Err("--reps must be at least 3".into());
    }
    Ok(a)
}

fn dir_bytes(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()?.metadata().ok()).map(|m| m.len()).sum())
        .unwrap_or(0)
}

/// Deletes the run directory on every exit path unless `--keep`.
struct RunDir {
    path: PathBuf,
    keep: bool,
    cap: u64,
}

impl RunDir {
    fn check_cap(&self, stage: &str) {
        let used = dir_bytes(&self.path);
        if used > self.cap {
            panic!("temp storage {used} bytes exceeds cap {} at {stage}", self.cap);
        }
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

// --- index variants -----------------------------------------------------------

/// Product filter indexes at a8b67ed (`SCHEMA_V2_EXTENSIONS`).
const SHIPPED_INDEXES: &str = "
CREATE INDEX idx_exchanges_method_seq ON exchanges (method, seq DESC);
CREATE INDEX idx_exchanges_authority_seq ON exchanges (authority, seq DESC);
CREATE INDEX idx_exchanges_status_seq ON exchanges (status_code, seq DESC);";

struct Variant {
    name: &'static str,
    note: &'static str,
    setup: &'static str,
}

fn variants() -> Vec<Variant> {
    vec![
        Variant {
            name: "seq_only",
            note: "Shipped filter indexes dropped; only the UNIQUE(seq) autoindex remains.",
            setup: "DROP INDEX idx_exchanges_method_seq;
                    DROP INDEX idx_exchanges_authority_seq;
                    DROP INDEX idx_exchanges_status_seq;",
        },
        Variant {
            name: "shipped",
            note: "Product indexes (field, seq DESC) for method, authority, status_code; no ANALYZE.",
            setup: SHIPPED_INDEXES,
        },
        Variant {
            name: "shipped_plus_pairs",
            note: "Shipped plus composite (method, authority, seq), (method, status_code, seq), (authority, status_code, seq) and (method, authority, status_code, seq); no ANALYZE.",
            setup: "CREATE INDEX bench_m_a_seq ON exchanges (method, authority, seq DESC);
                    CREATE INDEX bench_m_s_seq ON exchanges (method, status_code, seq DESC);
                    CREATE INDEX bench_a_s_seq ON exchanges (authority, status_code, seq DESC);
                    CREATE INDEX bench_m_a_s_seq ON exchanges (method, authority, status_code, seq DESC);",
        },
        Variant {
            name: "shipped_analyzed",
            note: "Composites dropped again; shipped indexes with ANALYZE statistics (sqlite_stat1).",
            setup: "DROP INDEX bench_m_a_seq; DROP INDEX bench_m_s_seq;
                    DROP INDEX bench_a_s_seq; DROP INDEX bench_m_a_s_seq;
                    ANALYZE;",
        },
    ]
}

fn plan(conn: &Connection, sql: &str, args: Vec<Value>) -> String {
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let rows = stmt
        .query_map(params_from_iter(args), |r| r.get::<_, String>(3))
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<_>>();
    rows.join(" | ")
}

fn page_count(conn: &Connection) -> i64 {
    conn.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap()
}

// --- main ---------------------------------------------------------------------

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    let run = RunDir {
        path: args.work_dir.join(format!("m41-filter-bench-{}", std::process::id())),
        keep: args.keep,
        cap: args.max_disk_mib * 1024 * 1024,
    };
    fs::create_dir(&run.path).expect("run dir must not already exist");
    let project_path = run.path.join("fixture.wbproj");
    let mut json = String::from("{");
    let _ = write!(
        json,
        "\"bench_version\":{BENCH_VERSION},\"fixture_version\":{FIXTURE_VERSION},\"project_format_version\":{PROJECT_FORMAT_VERSION},\"sqlite_version\":{},\"rows\":{},\"seed\":\"{:#x}\",\"page_size\":{PAGE_SIZE},\"reps\":{},\"insert_burst\":{},\"os\":{},\"arch\":{},\"logical_cpus\":{},\"debug_assertions\":{},",
        jstr(rusqlite::version()),
        args.rows,
        args.seed,
        args.reps,
        args.insert_burst,
        jstr(std::env::consts::OS),
        jstr(std::env::consts::ARCH),
        std::thread::available_parallelism().map_or(0, |n| n.get()),
        cfg!(debug_assertions),
    );

    // 1. Generate through the product write path.
    let t = Instant::now();
    let mut project = Project::create(&project_path).expect("create project");
    let report = fixture::store_history(
        &mut project,
        &StoreOptions { seed: args.seed, rows: args.rows, large_bodies: false, leave_last_active: false },
    )
    .expect("store history");
    project.close().expect("close project");
    let gen_ms = ms(t.elapsed());
    run.check_cap("generate");
    let project_bytes = dir_bytes(&run.path);
    println!(
        "generated rows={} body_bytes={} project_dir_bytes={project_bytes} elapsed_ms={gen_ms:.0}",
        report.exchanges, report.body_bytes
    );
    let _ = write!(
        json,
        "\"generate\":{{\"elapsed_ms\":{gen_ms:.1},\"exchanges\":{},\"body_bytes\":{},\"project_dir_bytes\":{project_bytes}}},",
        report.exchanges, report.body_bytes
    );

    if args.generate_only {
        println!("generate-only: kept pristine project {}", project_path.display());
        return;
    }

    // 2. Independent oracles: fixture row function vs NOT INDEXED scan.
    let probe = Arc::new(Probe::default());
    let mut model: Vec<RowKey> = (1..=args.rows)
        .map(|id| {
            let s = fixture::summary(args.seed, id);
            RowKey {
                seq: id as i64,
                id: id as i64,
                method: s.method.to_string(),
                host: s.host.to_string(),
                status: (s.status != 0).then_some(i64::from(s.status)),
            }
        })
        .collect();
    {
        let conn = open_reader(&project_path, &probe);
        let mut stmt = conn
            .prepare("SELECT seq, id, method, authority, status_code FROM exchanges NOT INDEXED ORDER BY id")
            .unwrap();
        let scanned: Vec<RowKey> = stmt
            .query_map([], |r| {
                Ok(RowKey {
                    seq: r.get(0)?,
                    id: r.get(1)?,
                    method: r.get(2)?,
                    host: r.get(3)?,
                    status: r.get(4)?,
                })
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(scanned, model, "stored rows differ from the fixture row function");
    }
    println!("oracle: stored key columns equal fixture::summary for all {} rows", args.rows);
    let filters = filters();
    json.push_str("\"filters\":[");
    for (i, f) in filters.iter().enumerate() {
        let n = oracle(&model, f, i64::MAX).len();
        let _ = write!(
            json,
            "{}{{\"name\":{},\"text\":{},\"expected_rows\":{n},\"selectivity\":{:.6}}}",
            if i > 0 { "," } else { "" },
            jstr(f.name),
            jstr(f.text),
            n as f64 / args.rows as f64
        );
        println!("filter {:<18} expected={n:>6}  {}", f.name, f.text);
    }
    json.push_str("],");

    // 3. Product-path body-read controls via ReadStats.
    {
        let project = Project::open(&project_path).expect("reopen");
        let reader = project.open_reader().expect("reader");
        let page = reader.list_exchanges(ListOrder::Descending, Some(PAGE_SIZE as usize), None).unwrap();
        let after_page = reader.read_stats();
        let with_body = page.iter().find(|s| s.has_response).expect("a page row with a response");
        let detail = reader.read_exchange(with_body.id).unwrap();
        let body = detail.response.and_then(|r| r.body).expect("response body");
        let range = reader.read_body_range(body.id, 0, 64).unwrap();
        let after_body = reader.read_stats();
        assert_eq!(after_page.body_chunk_rows, 0);
        assert!(after_body.body_chunk_rows > 0 && !range.bytes.is_empty(), "product positive control");
        let _ = write!(
            json,
            "\"product_read_stats\":{{\"page_body_chunk_rows\":{},\"control_body_chunk_rows\":{},\"control_bytes\":{}}},",
            after_page.body_chunk_rows,
            after_body.body_chunk_rows,
            range.bytes.len()
        );
        drop(reader);
        project.close().unwrap();
    }

    // 4. Index variants on a byte copy of the closed, checkpointed project.
    let timing_path = run.path.join("timing.db");
    fs::copy(&project_path, &timing_path).expect("copy timing db");
    run.check_cap("timing copy");
    let mut negative_oracle_checks = 0u32;
    json.push_str("\"variants\":[");
    for (vi, v) in variants().iter().enumerate() {
        let before_pages;
        {
            let w = Connection::open(&timing_path).unwrap();
            before_pages = page_count(&w);
            w.execute_batch(v.setup).expect("variant setup");
            w.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").ok();
        }
        run.check_cap(v.name);
        let conn = open_reader(&timing_path, &probe);
        let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap();
        let pages_now = page_count(&conn);
        let mut indexes: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_schema WHERE type='index' AND tbl_name='exchanges' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        indexes.sort();
        let _ = write!(
            json,
            "{}{{\"name\":{},\"note\":{},\"exchange_indexes\":[{}],\"db_bytes\":{},\"setup_delta_bytes\":{},\"results\":[",
            if vi > 0 { "," } else { "" },
            jstr(v.name),
            jstr(v.note),
            indexes.iter().map(|s| jstr(s)).collect::<Vec<_>>().join(","),
            pages_now * page_size,
            (pages_now - before_pages) * page_size
        );
        println!("\nvariant {} ({} exchange indexes, db {} MiB)", v.name, indexes.len(), pages_now * page_size >> 20);
        let hw = high_water(&conn);
        for (fi, f) in filters.iter().enumerate() {
            let sql = page_sql(f);
            let qp = plan(&conn, &sql, bind(f, hw + 1, PAGE_SIZE));
            let chunks_before = probe.body_or_headers();
            // Correctness under this variant.
            let (got, pages) = drain(&conn, f, hw);
            let expected = oracle(&model, f, hw);
            assert_eq!(got, expected, "{} under {} differs from oracle", f.name, v.name);
            if f.preds.len() > 1 && vi == 0 && !expected.is_empty() {
                // Negative control: dropping the last predicate must be caught.
                let weaker = Filter { name: f.name, text: f.text, preds: f.preds[..f.preds.len() - 1].to_vec() };
                let (wrong, _) = drain(&conn, &weaker, hw);
                assert_eq!(wrong, oracle(&model, &weaker, hw), "weaker filter differs from its own oracle");
                assert_ne!(wrong, expected, "negative control: oracle failed to catch a dropped predicate");
                negative_oracle_checks += 1;
            }
            // Work counters for the first page.
            let first = read_page(&conn, &sql, bind(f, hw + 1, PAGE_SIZE));
            // Warm first page: same connection, statement prepared per call like the product.
            for _ in 0..3 {
                read_page(&conn, &sql, bind(f, hw + 1, PAGE_SIZE));
            }
            let warm = stats(
                (0..args.reps)
                    .map(|_| {
                        let t = Instant::now();
                        read_page(&conn, &sql, bind(f, hw + 1, PAGE_SIZE));
                        ms(t.elapsed())
                    })
                    .collect(),
            );
            // Fresh connection each rep: empty SQLite page cache, OS cache warm.
            let fresh = stats(
                (0..args.reps)
                    .map(|_| {
                        let t = Instant::now();
                        let c = open_reader(&timing_path, &probe);
                        read_page(&c, &sql, bind(f, hw + 1, PAGE_SIZE));
                        let e = ms(t.elapsed());
                        drop(c);
                        e
                    })
                    .collect(),
            );
            // Full drain of every matching page, warm.
            let drain_s = stats(
                (0..args.reps.min(11))
                    .map(|_| {
                        let t = Instant::now();
                        drain(&conn, f, hw);
                        ms(t.elapsed())
                    })
                    .collect(),
            );
            let body_reads = probe.body_or_headers() - chunks_before;
            assert_eq!(body_reads, 0, "{} prepared a body/header read", f.name);
            println!(
                "  {:<18} rows={:>6} pages={:>3} vm_steps={:>9} fullscan={:>6} warm p50={:>8.3} p95={:>8.3} | fresh p50={:>8.3} p95={:>8.3} | drain p50={:>9.3} ms",
                f.name, got.len(), pages, first.vm_steps, first.fullscan_steps,
                warm.median, warm.p95, fresh.median, fresh.p95, drain_s.median
            );
            println!("      plan: {qp}");
            let _ = write!(
                json,
                "{}{{\"filter\":{},\"rows\":{},\"pages\":{pages},\"oracle_match\":true,\"plan\":{},\"first_page_vm_steps\":{},\"first_page_fullscan_steps\":{},\"first_page_rows\":{},\"warm_first_page\":{},\"fresh_conn_first_page\":{},\"warm_full_drain\":{},\"body_or_header_reads\":{body_reads}}}",
                if fi > 0 { "," } else { "" },
                jstr(f.name), got.len(), jstr(&qp), first.vm_steps, first.fullscan_steps, first.ids.len(),
                stats_json(warm), stats_json(fresh), stats_json(drain_s)
            );
        }
        json.push_str("]}");
    }
    let _ = write!(json, "],\"oracle_negative_controls_detected\":{negative_oracle_checks},");
    println!("\nnegative control: {negative_oracle_checks} dropped-predicate queries detected by the oracle");
    fs::remove_file(&timing_path).ok();

    // 5. Positive control for the authorizer probe.
    {
        let conn = open_reader(&project_path, &probe);
        let before = probe.body_chunks.load(Relaxed);
        let bytes: Vec<u8> = conn
            .query_row("SELECT data FROM body_chunks ORDER BY body_id LIMIT 1", [], |r| r.get(0))
            .unwrap();
        let delta = probe.body_chunks.load(Relaxed) - before;
        assert!(delta > 0 && !bytes.is_empty(), "authorizer positive control failed");
        let _ = write!(json, "\"probe_positive_control\":{{\"body_chunks_reads\":{delta},\"bytes\":{}}},", bytes.len());
        println!("\nprobe positive control: body_chunks reads={delta} bytes={}", bytes.len());
    }

    // 6. Cursor stability with commits between pages (product writer, shipped indexes).
    let mut project = Project::open(&project_path).expect("reopen for inserts");
    let conn = open_reader(&project_path, &probe);
    let probe_start = probe.body();
    let mut inserted = 0u64;
    json.push_str("\"cursor_stability\":[");
    for (fi, f) in filters.iter().enumerate() {
        let hw = high_water(&conn);
        let expected = oracle(&model, f, hw);
        let sql = page_sql(f);
        let mut cursor = hw + 1;
        let mut got = Vec::new();
        let mut new_matching = Vec::new();
        let mut burst_rows = 0;
        loop {
            let page = read_page(&conn, &sql, bind(f, cursor, PAGE_SIZE));
            let n = page.ids.len();
            if let Some(&(_, s)) = page.ids.last() {
                cursor = s;
            }
            got.extend(page.ids);
            // Commit a burst: even rows match the filter, odd rows do not.
            for k in 0..args.insert_burst {
                let want_match = k % 2 == 0;
                let key = insert_row(&mut project, f, want_match, inserted);
                inserted += 1;
                burst_rows += 1;
                if matches(f, &key) {
                    new_matching.push((key.id, key.seq));
                }
                model.push(key);
            }
            if (n as i64) < PAGE_SIZE {
                break;
            }
        }
        let unique: BTreeSet<i64> = got.iter().map(|x| x.1).collect();
        assert_eq!(unique.len(), got.len(), "{}: duplicate rows across pages", f.name);
        assert_eq!(got, expected, "{}: anchored pages differ from oracle at high water {hw}", f.name);
        // Live refresh above the anchor returns exactly the new matching rows.
        conn.execute_batch("SAVEPOINT wb_read;").unwrap();
        let live: Vec<(i64, i64)> = conn
            .prepare(&live_sql(f))
            .unwrap()
            .query_map(params_from_iter(bind(f, hw, i64::MAX)), |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        conn.execute_batch("RELEASE SAVEPOINT wb_read;").unwrap();
        let mut expected_live = oracle(&model, f, i64::MAX);
        expected_live.retain(|x| x.1 > hw);
        expected_live.reverse();
        assert_eq!(live, expected_live, "{}: live refresh differs", f.name);
        println!(
            "cursor {:<18} hw={hw} rows={} inserted_during={burst_rows} new_matching_since_hw={} live_ok",
            f.name, got.len(), expected_live.len()
        );
        let _ = write!(
            json,
            "{}{{\"filter\":{},\"high_water\":{hw},\"rows\":{},\"inserted_during_paging\":{burst_rows},\"live_rows_above_hw\":{},\"own_inserts_matching\":{},\"no_dup_no_skip\":true}}",
            if fi > 0 { "," } else { "" },
            jstr(f.name), got.len(), expected_live.len(), new_matching.len()
        );
    }
    // Negative control: unanchored OFFSET paging under the same insert bursts
    // must be caught (rows re-served across pages), proving the check is sensitive.
    let offset_dups = {
        let f = &filters[1];
        let mut sql = format!("{COLUMNS} WHERE 1");
        for (i, (field, _)) in f.preds.iter().enumerate() {
            let _ = write!(sql, " AND {} = ?{}", field.column(), i + 3);
        }
        sql.push_str(" ORDER BY e.seq DESC LIMIT ?2 OFFSET ?1");
        let mut seen = BTreeSet::new();
        let mut dups = 0u64;
        for page in 0..5i64 {
            let out = read_page(&conn, &sql, bind(f, page * PAGE_SIZE, PAGE_SIZE));
            for (_, seq) in out.ids {
                if !seen.insert(seq) {
                    dups += 1;
                }
            }
            for _ in 0..args.insert_burst {
                model.push(insert_row(&mut project, f, true, inserted));
                inserted += 1;
            }
        }
        dups
    };
    assert!(offset_dups > 0, "negative control: OFFSET paging under inserts showed no duplicates");
    println!("negative control: unanchored OFFSET paging re-served {offset_dups} rows under inserts (detected)");
    let probe_delta = probe.body() - probe_start;
    assert_eq!(probe_delta, 0, "cursor test prepared body reads");
    drop(conn);
    project.close().unwrap();
    run.check_cap("inserts");
    let _ = write!(
        json,
        "],\"offset_paging_negative_control_duplicates\":{offset_dups},\"cursor_inserted_total\":{inserted},\"cursor_body_reads\":{probe_delta},\"peak_run_dir_bytes_after\":{}}}",
        dir_bytes(&run.path)
    );
    println!("cursor stability: {inserted} rows committed between pages, body reads={probe_delta}");

    if let Some(out) = &args.out {
        fs::write(out, &json).expect("write results");
        println!("results written to {}", out.display());
    }
    if args.keep {
        println!("kept {}", run.path.display());
    }
}

/// Commits one complete exchange through the product writer. Matching rows
/// take every predicate value; non-matching rows break the first predicate
/// (or, for the unfiltered case, still match by definition).
fn insert_row(project: &mut Project, f: &Filter, want_match: bool, n: u64) -> RowKey {
    let mut method = ["GET", "POST", "PUT"][(n % 3) as usize].to_string();
    let mut host = format!("live{}.fixture.test", n % 4);
    let mut status: Option<i64> = Some([200, 404, 500][(n % 3) as usize]);
    for (i, (field, lit)) in f.preds.iter().enumerate() {
        let take = want_match || i > 0;
        match (field, lit) {
            (Field::Method, Lit::Text(v)) => method = if take { (*v).into() } else { "HEAD".into() },
            (Field::Host, Lit::Text(v)) => host = if take { (*v).into() } else { "other.invalid".into() },
            (Field::Status, Lit::Int(v)) => status = Some(if take { *v } else { 418 }),
            _ => unreachable!(),
        }
    }
    let started_at_ms = 1_800_000_000_000 + n as i64;
    let started = project
        .begin_exchange(&NewRequest {
            connection_id: None,
            stream_id: None,
            method: method.clone(),
            authority: host.clone(),
            path: format!("/live/{n}"),
            protocol_version: "HTTP/1.1".into(),
            headers: vec![HeaderField::text("Host", host.clone())],
            fidelity: HeaderFidelity::ParsedFields,
            started_at_ms,
            body: None,
        })
        .unwrap();
    project.finish_message(started.request_revision_id, &FinishMessage::complete()).unwrap();
    let resp = project
        .begin_response(
            started.exchange_id,
            &NewResponse {
                status_code: status.unwrap() as u16,
                reason_phrase: None,
                protocol_version: "HTTP/1.1".into(),
                headers: vec![],
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: started_at_ms + 1,
                body: None,
            },
        )
        .unwrap();
    project.finish_message(resp.revision_id, &FinishMessage::complete()).unwrap();
    project
        .finish_exchange(started.exchange_id, &FinishExchange::complete(Some(started_at_ms + 2), Some(2)))
        .unwrap();
    RowKey { seq: started.seq, id: started.exchange_id.as_i64(), method, host, status }
}
