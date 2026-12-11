"""Per-phase summary of evidence/<tag>/process.csv for the packaged-memory runs."""
import csv, json, sys
from pathlib import Path

root = Path(sys.argv[1])
out = {}
for tag in ("old", "fixed"):
    rows = list(csv.DictReader(open(root / "evidence" / tag / "process.csv")))
    phases = []
    for r in rows:
        if not phases or phases[-1]["phase"] != r["phase"]:
            phases.append({"phase": r["phase"], "rows": []})
        phases[-1]["rows"].append(r)
    summary = []
    for p in phases:
        rs = p["rows"]
        f = lambda k: [float(x[k]) for x in rs]
        summary.append({
            "phase": p["phase"], "samples": len(rs),
            "t0": float(rs[0]["t_s"]), "t1": float(rs[-1]["t_s"]),
            "priv_start": f("private_mb")[0], "priv_end": f("private_mb")[-1], "priv_max": max(f("private_mb")),
            "ws_start": f("working_set_mb")[0], "ws_end": f("working_set_mb")[-1], "ws_max": max(f("working_set_mb")),
            "cpu_s": round(f("cpu_s")[-1] - f("cpu_s")[0], 2),
            "handles_end": int(f("handles")[-1]), "handles_max": int(max(f("handles"))),
            "threads_end": int(f("threads")[-1]), "threads_max": int(max(f("threads"))),
        })
    out[tag] = {"samples": len(rows), "phases": summary}
    print(f"== {tag} ({len(rows)} samples)")
    print("phase            n   priv start/end/max          ws start/end/max            cpu_s  hnd end/max thr end/max")
    for s in summary:
        print(f"{s['phase']:<15}{s['samples']:>4}  {s['priv_start']:7.1f}/{s['priv_end']:7.1f}/{s['priv_max']:7.1f}  "
              f"{s['ws_start']:7.1f}/{s['ws_end']:7.1f}/{s['ws_max']:7.1f}  {s['cpu_s']:7.2f}  "
              f"{s['handles_end']:5}/{s['handles_max']:<5} {s['threads_end']:3}/{s['threads_max']}")
json.dump(out, open(root / "evidence" / "phase-summary.json", "w"), indent=1)
