import sqlite3, sys, json, hashlib, pathlib
def dump(path):
    uri = pathlib.Path(path).resolve().as_uri() + "?mode=ro"
    c = sqlite3.connect(uri, uri=True)
    out = {}
    for (name,) in c.execute("select name from sqlite_master where type='table' and name not like 'sqlite_%' order by name"):
        cols = [r[1] for r in c.execute(f"pragma table_info('{name}')")]
        rows = []
        for r in c.execute(f"select * from '{name}' order by 1,2" if len(cols) > 1 else f"select * from '{name}' order by 1"):
            rows.append([ (hashlib.sha256(v).hexdigest()[:16] + f"/{len(v)}B") if isinstance(v, bytes) else v for v in r])
        out[name] = {"cols": cols, "rows": rows}
    c.close()
    return out
a = dump(sys.argv[1]); b = dump(sys.argv[2])
summary = {t: len(a[t]["rows"]) for t in a}
diff = {t: (a.get(t) != b.get(t)) for t in sorted(set(a) | set(b))}
print(json.dumps({"source_counts": summary, "tables_differ": {k: v for k, v in diff.items() if v}}, indent=1))
for t in ("scope_rules", "exchange_annotations", "annotations", "saved_history_filters"):
    if t in a: print(t, json.dumps(a[t]))
if len(sys.argv) > 3:
    json.dump({"a": a, "b": b}, open(sys.argv[3], "w"), indent=1)
