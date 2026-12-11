# Paced appends through the workbench loopback proxy: target RATE exchanges/s for DURATION s.
import http.client, sys, time, threading, queue, json
proxy_host, proxy_port = sys.argv[1].split(":"); origin = sys.argv[2]
rate = float(sys.argv[3]); duration = float(sys.argv[4]); out = sys.argv[5]
total = int(rate * duration)
jobs = queue.Queue(); results = []; lock = threading.Lock()
t0 = time.perf_counter() + 1.0
def worker():
    while True:
        i = jobs.get()
        if i is None: return
        due = t0 + i / rate
        now = time.perf_counter()
        if due > now: time.sleep(due - now)
        sent = time.perf_counter()
        ok = False; status = None; err = None
        try:
            c = http.client.HTTPConnection(proxy_host, int(proxy_port), timeout=30)
            c.request("GET", f"http://{origin}/append/{i}", headers={"Host": origin, "X-Seq": str(i)})
            r = c.getresponse(); r.read(); status = r.status; ok = status == 200; c.close()
        except Exception as e:
            err = type(e).__name__
        done = time.perf_counter()
        with lock: results.append((i, due - t0, sent - t0, done - t0, status, err))
for i in range(total): jobs.put(i)
threads = [threading.Thread(target=worker, daemon=True) for _ in range(32)]
for t in threads: jobs.put(None)
for t in threads: t.start()
for t in threads: t.join()
results.sort()
ok = [r for r in results if r[4] == 200]
lat = sorted(r[3] - r[2] for r in ok)
lag = sorted(r[2] - r[1] for r in results)
span = (max(r[3] for r in results) - min(r[2] for r in results)) if results else 0
def p(v, q): return v[min(len(v)-1, int(q*len(v)))] if v else None
summary = {"target_rate": rate, "duration_s": duration, "requests": total, "ok": len(ok),
  "errors": total - len(ok), "first_send_s": results[0][2], "last_done_s": results[-1][3], "span_s": span,
  "achieved_rate_ok_per_s": len(ok) / span if span else None,
  "proxy_roundtrip_ms_p50": p(lat, .5) * 1000, "p95": p(lat, .95) * 1000, "max": lat[-1] * 1000,
  "schedule_lag_ms_p95": p(lag, .95) * 1000, "schedule_lag_ms_max": lag[-1] * 1000}
per_sec = {}
for r in ok: per_sec[int(r[3])] = per_sec.get(int(r[3]), 0) + 1
summary["per_second_min"] = min(per_sec.values()); summary["per_second_max"] = max(per_sec.values())
json.dump({"summary": summary, "per_second": per_sec, "raw": results}, open(out, "w"))
print(json.dumps(summary))
