import csv, sys, os, json
E = sys.argv[1]
out = {}
for mode in ("browse", "capture-only"):
    g = list(csv.DictReader(open(os.path.join(E, mode, "gauges.csv"))))
    p = list(csv.DictReader(open(os.path.join(E, mode, "process.csv"))))
    # align: process t starts ~ at harness start; harness t from its start. Use phase boundaries from gauges.
    phases = []
    for r in g:
        key = (r["phase"], r["cycle"])
        if not phases or phases[-1]["key"] != key:
            phases.append({"key": key, "t0": float(r["t_s"]), "t1": float(r["t_s"]), "rows": []})
        phases[-1]["t1"] = float(r["t_s"]); phases[-1]["rows"].append(r)
    res = []
    for ph in phases:
        ps = [x for x in p if ph["t0"] <= float(x["t_s"]) <= ph["t1"] + 0.5]
        last = ph["rows"][-1]
        qb = [int(r["queued_bytes"]) for r in ph["rows"]]; qm = [int(r["queued_msgs"]) for r in ph["rows"]]
        res.append({
            "phase": "%s#%s" % ph["key"], "span_s": round(ph["t1"] - ph["t0"], 1), "process_samples": len(ps),
            "ws_mb_first": float(ps[0]["working_set_mb"]) if ps else None, "ws_mb_last": float(ps[-1]["working_set_mb"]) if ps else None,
            "private_mb_first": float(ps[0]["private_mb"]) if ps else None, "private_mb_last": float(ps[-1]["private_mb"]) if ps else None,
            "private_mb_max": max(float(x["private_mb"]) for x in ps) if ps else None,
            "handles_last": int(ps[-1]["handles"]) if ps else None, "cpu_s_last": float(ps[-1]["cpu_s"]) if ps else None,
            "sent_ok": int(last["sent_ok"]), "sent_fail": int(last["sent_fail"]),
            "resident_rows": int(last["resident_rows"]), "resident_pages": int(last["resident_pages"]), "row_count": int(last["row_count"]),
            "refreshes": int(last["refreshes"]), "refresh_ms_total": float(last["refresh_ms_total"]),
            "queued_bytes_max": max(qb), "queued_bytes_last": qb[-1], "peak_bytes": int(last["peak_bytes"]),
            "queued_msgs_max": max(qm), "queued_msgs_last": qm[-1], "peak_msgs": int(last["peak_msgs"]),
            "notif_dropped": int(last["notif_dropped"]),
        })
    out[mode] = res
json.dump(out, open(os.path.join(E, "analysis.json"), "w"), indent=1)
for mode, res in out.items():
    print("==", mode)
    for r in res:
        print("{phase:24} span={span_s:6} priv {private_mb_first}->{private_mb_last} (max {private_mb_max}) ws_last={ws_mb_last} rows={resident_rows}/{row_count} pages={resident_pages} ok={sent_ok} fail={sent_fail} refr={refreshes} q_bytes max/last={queued_bytes_max}/{queued_bytes_last} peak={peak_bytes} q_msgs max/last={queued_msgs_max}/{queued_msgs_last} peak={peak_msgs} cpu={cpu_s_last} handles={handles_last} dropped={notif_dropped}".format(**r))
