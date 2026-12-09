"""Scaling of the 2011450 verify_body_ranges chunk subquery on one large body.

Builds the shipped body_chunks DDL (STRICT, WITHOUT ROWID, PK body_id,offset)
in memory with N contiguous 1-byte chunks in a single body, prints the query
plan and times the 16f364c window query vs the 2011450 correlated query.
Usage: python -I range_check_scaling.py [N ...]
"""
import sqlite3, sys, time
DDL = """CREATE TABLE body_chunks (body_id INTEGER NOT NULL, offset INTEGER NOT NULL CHECK (offset >= 0),
 end_offset INTEGER NOT NULL CHECK (end_offset > offset), data BLOB NOT NULL CHECK (length(data) = end_offset - offset),
 PRIMARY KEY (body_id, offset)) STRICT, WITHOUT ROWID;"""
OLD = """SELECT EXISTS (SELECT 1 FROM (SELECT offset, lag(end_offset,1,0) OVER (PARTITION BY body_id ORDER BY offset) AS pe
 FROM body_chunks) WHERE offset != pe)"""
NEW = """SELECT EXISTS (SELECT 1 FROM body_chunks c WHERE c.offset != COALESCE((SELECT p.end_offset FROM body_chunks p
 WHERE p.body_id = c.body_id AND p.offset < c.offset ORDER BY p.offset DESC LIMIT 1), 0)
 OR c.end_offset <= c.offset OR length(c.data) != c.end_offset - c.offset)"""
print("sqlite", sqlite3.sqlite_version)
for n in [int(a) for a in sys.argv[1:]] or [1000, 2000, 4000, 8000, 16000]:
    con = sqlite3.connect(":memory:")
    con.execute(DDL)
    con.executemany("INSERT INTO body_chunks VALUES (1, ?, ?, x'00')", ((i, i + 1) for i in range(n)))
    if n == 1000:
        for row in con.execute("EXPLAIN QUERY PLAN " + NEW):
            print("  plan:", row[-1])
    out = []
    for sql in (OLD, NEW):
        t = time.perf_counter(); con.execute(sql).fetchone(); out.append((time.perf_counter() - t) * 1000)
    print(f"N={n:6d} chunks: 16f364c {out[0]:8.1f} ms   2011450 {out[1]:9.1f} ms")
