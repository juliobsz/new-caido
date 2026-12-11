"""Joins probe.tsv (UIA side) with FT trace lines (app side) on unix microseconds.

For each probe action, app events are taken from the window
[keys_done - 0.2 s, next action's keys_done - 0.2 s). Segments (ms):
  input      keys posted (keys_done) -> last 'edit' processed by the app
  debounce   last 'edit' -> 'debounce_fired'
  reload     'debounce_fired' -> 'page_spawn' of page 0 for the new session
  queue      page-0 read queued -> started on a background thread
  lock_wait  waiting for the shared history reader mutex
  read       the SQL page read itself
  ui_hop     read finished -> result back on the UI thread
  apply      'page_result_on_ui' -> 'page_applied'
  render     'page_applied' -> first WorkbenchView render
  observe    render -> UIA probe observed the matching first row
"""
import sys, re, json, statistics, pathlib

ev = pathlib.Path(sys.argv[1])
probe = []
lines = (ev / "probe.tsv").read_text(encoding="utf-8").splitlines()[1:]
for l in lines:
    f = l.split("\t")
    probe.append({"seq": int(f[0]), "expr": f[2], "keys": int(f[3]), "obs": int(f[4]), "uia_ms": float(f[5]), "ok": f[6] == "True"})
ft = []
for l in (ev / "app-stderr.log").read_text(encoding="utf-8", errors="replace").splitlines():
    if not l.startswith("FT "): continue
    _, us, mono, event, *rest = l.split(" ", 4)
    ft.append({"us": int(us), "mono": float(mono), "event": event, "detail": rest[0] if rest else ""})

def kv(detail, key):
    m = re.search(key + r"=([0-9.]+)", detail); return float(m.group(1)) if m else None

rows = []
for i, a in enumerate(probe):
    lo = a["keys"] - 200_000
    hi = probe[i + 1]["keys"] - 200_000 if i + 1 < len(probe) else 1 << 62
    evs = [e for e in ft if lo <= e["us"] < hi]
    edits = [e for e in evs if e["event"] == "edit" and e["us"] <= (a["obs"] if a["obs"] > 0 else hi)]
    last_edit = edits[-1] if edits else None
    fired = next((e for e in evs if e["event"] == "debounce_fired" and last_edit and e["us"] >= last_edit["us"]), None)
    submit = next((e for e in evs if e["event"] in ("submit", "submit_unchanged") and fired and e["us"] >= fired["us"]), None)
    reload = next((e for e in evs if e["event"] == "reload" and submit and e["us"] >= submit["us"]), None)
    session = kv(reload["detail"], "session") if reload else None
    def first(ev_name, pred=lambda e: True, after=None):
        return next((e for e in evs if e["event"] == ev_name and (after is None or e["us"] >= after["us"]) and pred(e)), None)
    sess_pred = lambda e: session is not None and f"session={int(session)} page=0" in e["detail"]
    spawn = first("page_spawn", sess_pred, reload)
    read = first("read", sess_pred, spawn)
    onui = first("page_result_on_ui", sess_pred, spawn)
    applied = first("page_applied", sess_pred, spawn)
    render = first("render", lambda e: session is not None and f"session={int(session)}" in e["detail"], applied)
    live_reads = [e for e in evs if e["event"] == "read" and e["detail"].startswith("live")]
    live_during = [e for e in live_reads if spawn and read and spawn["us"] <= e["us"] <= read["us"]]
    requeries = [e for e in evs if e["event"] == "requery"]
    stale = [e for e in evs if e["event"] == "page_stale"]
    def d(a_, b_): return round((b_["us"] - a_["us"]) / 1000, 3) if a_ and b_ else None
    seg = {
        "seq": a["seq"], "expr": a["expr"], "ok": a["ok"], "uia_total": a["uia_ms"] if a["ok"] else None,
        "edits_seen": len(edits),
        "input": round((last_edit["us"] - a["keys"]) / 1000, 3) if last_edit else None,
        "debounce": d(last_edit, fired), "reload": d(fired, spawn),
        "queue": kv(read["detail"], "queue_ms") if read else None,
        "lock_wait": kv(read["detail"], "lock_wait_ms") if read else None,
        "read": kv(read["detail"], "read_ms") if read else None,
        "ui_hop": d(read, onui), "apply": d(onui, applied), "render": d(applied, render),
        "observe": round((a["obs"] - render["us"]) / 1000, 3) if render and a["obs"] > 0 else None,
        "app_submit_to_render": d(fired, render),
        "live_reads_in_window": len(live_reads), "live_reads_during_page_read": len(live_during),
        "requeries": len(requeries), "stale_pages": len(stale),
        "submit_kind": submit["event"] if submit else None,
    }
    rows.append(seg)

def pct(v, q):
    v = sorted(x for x in v if x is not None)
    return round(v[min(len(v) - 1, int(round(q * (len(v) - 1))))], 3) if v else None
summary = {"actions": len(rows), "ok": sum(r["ok"] for r in rows), "failed_or_timeout": sum(not r["ok"] for r in rows)}
for k in ("uia_total", "input", "debounce", "reload", "queue", "lock_wait", "read", "ui_hop", "apply", "render", "observe", "app_submit_to_render"):
    vals = [r[k] for r in rows if r["ok"]]
    summary[k] = {"n": sum(v is not None for v in vals), "p50": pct(vals, .5), "p95": pct(vals, .95), "max": pct(vals, 1.0)}
summary["live_reads_per_action_mean"] = round(statistics.mean(r["live_reads_in_window"] for r in rows), 2)
summary["requeries_total"] = sum(r["requeries"] for r in rows)
summary["stale_pages_total"] = sum(r["stale_pages"] for r in rows)
summary["missing_chain"] = sum(1 for r in rows if r["ok"] and r["render"] is None)
json.dump({"summary": summary, "rows": rows}, open(ev / "join.json", "w"), indent=1)
print(json.dumps(summary, indent=1))
