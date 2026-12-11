# Analyzes the window run: probe.jsonl (UIA-observed latencies), resources.csv, load.json.
# The probe ran under a pt-BR culture, so decimals use a comma; they are normalised here.
import json, re, sys, statistics, pathlib
ev = pathlib.Path(sys.argv[1])
recs = []
for line in open(ev / "probe.jsonl", encoding="utf-8"):
    line = re.sub(r'"t_ms":(-?\d+),(\d+)', r'"t_ms":\1.\2', line)
    line = re.sub(r'"ms":(-?\d+),(\d+)', r'"ms":\1.\2', line)
    recs.append(json.loads(line))
phases = {r["detail"]: r["t_ms"] for r in recs if r["kind"] == "phase"}
def pct(v, q):
    v = sorted(v); return v[min(len(v) - 1, max(0, int(round(q * (len(v) - 1)))))] if v else None
def stats(sel):
    ok = [r["ms"] for r in sel if r["ok"] and r["ms"] >= 0]
    return {"n": len(sel), "ok": len(ok), "failed": len(sel) - len(ok),
            "p50": pct(ok, .5), "p95": pct(ok, .95), "max": max(ok) if ok else None}
def window(name, lo, hi):
    return [r for r in recs if r["kind"] == name and lo <= r["t_ms"] < hi]
ls, le = phases.get("load-start", 0), phases.get("load-end", 1e12)
out = {"phases_ms": phases}
for kind in ("filter", "select", "scroll", "view", "seek"):
    out[kind + "_under_load"] = stats(window(kind, ls, le))
    out[kind + "_idle_after"] = stats(window(kind, le, 1e12))
# per-filter-expression and per-large-body breakdowns under load
by = {}
for r in window("filter", ls, le): by.setdefault(r["detail"], []).append(r)
out["filter_by_expr"] = {k: stats(v) for k, v in by.items()}
large = {"binary-16MiB": [], "text-4MiB": []}
cur = None
for r in recs:
    if r["kind"] == "seek": cur = ("binary-16MiB" if "firmware" in r["detail"] else "text-4MiB") if r["ok"] else None
    elif r["kind"] == "filter": cur = None
    elif r["kind"] == "view" and cur: large[cur].append(r)
out["large_body_view_switch"] = {k: stats(v) for k, v in large.items()}
out["large_body_status_samples"] = {k: sorted({r["extra"][:120] for r in v})[:4] for k, v in large.items()}
out["errors"] = [r for r in recs if r["kind"] == "error"][:10]
# resources: t_ms, ws(2), private(2), paged(2), handles, threads, cpu(2)
res = []
for line in open(ev / "resources.csv", encoding="utf-8").read().splitlines()[1:]:
    if line.startswith("#"): continue
    f = line.split(",")
    if len(f) != 11: continue
    res.append({"t": float(f[0]), "ws": float(f[1] + "." + f[2]), "priv": float(f[3] + "." + f[4]),
                "handles": int(f[7]), "threads": int(f[8]), "cpu": float(f[9] + "." + f[10])})
def seg(lo, hi):
    s = [x for x in res if lo <= x["t"] < hi]
    if not s: return None
    return {"samples": len(s), "ws_mb_min": min(x["ws"] for x in s), "ws_mb_max": max(x["ws"] for x in s),
            "ws_mb_last": s[-1]["ws"], "private_mb_max": max(x["priv"] for x in s), "private_mb_last": s[-1]["priv"],
            "handles_max": max(x["handles"] for x in s), "threads_max": max(x["threads"] for x in s),
            "cpu_s_used": s[-1]["cpu"] - s[0]["cpu"], "span_s": (s[-1]["t"] - s[0]["t"]) / 1000}
out["resources"] = {"idle_baseline": seg(phases.get("idle-baseline-start", 0), ls), "under_load": seg(ls, le),
                    "idle_after": seg(phases.get("idle-after-start", le), 1e12)}
try:
    load = json.load(open(ev / "load.json"))
    out["load"] = load["summary"]
except Exception as e:
    out["load"] = repr(e)
json.dump(out, open(ev / "analysis.json", "w"), indent=1)
print(json.dumps(out, indent=1))
