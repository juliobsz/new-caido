import sqlite3, sys, time, pathlib, json, statistics
HOST = """CASE
    WHEN substr(authority, 1, 1) = '[' AND instr(authority, ']') > 0
        THEN substr(authority, 1, instr(authority, ']'))
    WHEN instr(authority, ':') > 0 THEN substr(authority, 1, instr(authority, ':') - 1)
    ELSE authority END COLLATE NOCASE"""
COLS = """SELECT e.id, e.seq, e.connection_id, e.stream_id, e.method, e.authority, e.path,
 e.status_code, e.started_at_ms, e.ended_at_ms, e.duration_ms, e.state, e.error_category, e.terminal_reason,
 EXISTS (SELECT 1 FROM message_revisions r WHERE r.exchange_id = e.id AND r.direction = 'response' AND r.source_revision_id IS NULL) AS has_response
 FROM exchanges e"""
cases = {
 "none": ([], []),
 "status = 404": (["e.status_code = ?2"], [404]),
 "host = api.fixture.test": ([f"({HOST}) = ?2"], ["api.fixture.test"]),
 "host = cdn.fixture.test and status = 200": ([f"({HOST}) = ?2", "e.status_code = ?3"], ["cdn.fixture.test", 200]),
}
out = {}
for path in sys.argv[1:]:
    uri = pathlib.Path(path).resolve().as_uri() + "?mode=ro"
    c = sqlite3.connect(uri, uri=True)
    res = {"sqlite": sqlite3.sqlite_version, "indexes": [r[0] for r in c.execute("select name from sqlite_master where type='index' and tbl_name='exchanges'")], "rows": c.execute("select count(*) from exchanges").fetchone()[0]}
    for name, (preds, binds) in cases.items():
        where = (" WHERE " + " AND ".join(preds)) if preds else ""
        sql = f"{COLS}{where} ORDER BY e.seq DESC LIMIT ?1"
        params = [200] + binds
        plan = [r[3] for r in c.execute("EXPLAIN QUERY PLAN " + sql, params)]
        ts = []
        for _ in range(15):
            t = time.perf_counter(); n = len(c.execute(sql, params).fetchall()); ts.append((time.perf_counter() - t) * 1000)
        res[name] = {"plan": plan, "rows": n, "ms_median": round(statistics.median(ts), 3), "ms_max": round(max(ts), 3)}
    out[path] = res
print(json.dumps(out, indent=1))
