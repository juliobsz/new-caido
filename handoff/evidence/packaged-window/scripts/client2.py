import http.client, sys, json
proxy = sys.argv[1]
reqs = [
  ("GET", "127.0.0.2:18766", "/epsilon", {"Proxy-Authorization": "Basic synthetic-proxyauth-SECRET-p1", "X-Trace": "ordinary-trace-5"}),
  ("GET", "127.0.0.3:18766", "/zeta", {"X-Session-Token": "synthetic-session-SECRET-s1", "X-Trace": "ordinary-trace-6"}),
]
out = []
host, port = proxy.split(":")
for m, origin, p, h in reqs:
    c = http.client.HTTPConnection(host, int(port), timeout=10)
    hdrs = dict(h); hdrs["Host"] = origin
    c.request(m, "http://" + origin + p, headers=hdrs)
    r = c.getresponse(); data = r.read(); c.close()
    out.append({"method": m, "origin": origin, "path": p, "status": r.status, "body": data.decode()})
print(json.dumps(out))
