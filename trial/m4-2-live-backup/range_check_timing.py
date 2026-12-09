"""Times draft #14 body-range validation on one file: 16f364c window SQL,
2011450 correlated SQL, and the 71b32e3 two ordered forward scans.

Usage: python -I range_check_timing.py BACKUP.wbproj
"""
import sqlite3, sys, time
from pathlib import Path

OLD = """SELECT EXISTS (SELECT 1 FROM (
  SELECT offset, lag(end_offset, 1, 0) OVER (PARTITION BY body_id ORDER BY offset) AS previous_end
  FROM body_chunks) WHERE offset != previous_end
) OR EXISTS (SELECT 1 FROM bodies b WHERE b.committed_len != COALESCE((
  SELECT c.end_offset FROM body_chunks c WHERE c.body_id = b.id ORDER BY c.offset DESC LIMIT 1), 0))"""
NEW = """SELECT EXISTS (SELECT 1 FROM body_chunks c
  WHERE c.offset != COALESCE((SELECT p.end_offset FROM body_chunks p
      WHERE p.body_id = c.body_id AND p.offset < c.offset ORDER BY p.offset DESC LIMIT 1), 0)
    OR c.end_offset <= c.offset OR length(c.data) != c.end_offset - c.offset
) OR EXISTS (SELECT 1 FROM bodies b WHERE b.committed_len != COALESCE((
  SELECT c.end_offset FROM body_chunks c WHERE c.body_id = b.id ORDER BY c.offset DESC LIMIT 1), 0))"""
NEW_NO_LENGTH = NEW.replace(" OR length(c.data) != c.end_offset - c.offset", "")

def two_scans(con):
    """Python port of 71b32e3 body_ranges_valid (two ordered cursors)."""
    bodies = con.execute("SELECT id, committed_len FROM bodies ORDER BY id")
    chunks = con.execute("SELECT body_id, offset, end_offset, length(data) FROM body_chunks ORDER BY body_id, offset")
    chunk = chunks.fetchone()
    for bid, committed in bodies:
        nxt = 0
        while chunk is not None and chunk[0] == bid:
            _, start, end, length = chunk
            if start != nxt or end <= start or end - start != length:
                return False
            nxt = end
            chunk = chunks.fetchone()
        if nxt != committed:
            return False
    return chunk is None


path = Path(sys.argv[1])
con = sqlite3.connect(path.resolve().as_uri() + "?immutable=1", uri=True)
chunks = con.execute("SELECT count(*) FROM body_chunks").fetchone()[0]
print(f"{path.name}: {path.stat().st_size} bytes, {chunks} chunks, sqlite {sqlite3.sqlite_version}")
for name, sql in [("16f364c window", OLD), ("2011450 correlated+length", NEW),
                  ("2011450 without length()", NEW_NO_LENGTH)]:
    best = min(_t for _t in (( lambda t0: (con.execute(sql).fetchone(), time.perf_counter() - t0)[1])(time.perf_counter()) for _ in range(3)))
    print(f"  {name:28s} {best*1000:8.1f} ms  result={con.execute(sql).fetchone()[0]}")
t_best = min((lambda t0: (two_scans(con), time.perf_counter() - t0)[1])(time.perf_counter()) for _ in range(3))
print(f"  {'71b32e3 two forward scans':28s} {t_best*1000:8.1f} ms  valid={two_scans(con)}")
