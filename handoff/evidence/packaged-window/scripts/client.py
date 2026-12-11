import http.client, sys, json
proxy, origin = sys.argv[1], sys.argv[2]
reqs = [
  ("GET", "/alpha", {"Authorization": "Bearer synthetic-auth-SECRET-a1", "Cookie": "session=synthetic-cookie-SECRET-c1", "X-Trace": "ordinary-trace-1"}, None),
  ("POST", "/beta", {"X-API_KEY": "synthetic-apikey-SECRET-k1", "apikey": "synthetic-apikey-SECRET-k2", "Content-Type": "application/json", "X-Trace": "ordinary-trace-2"}, b'{"synthetic":"body-SECRET-b1"}'),
  ("GET", "/gamma", {"X-Trace": "ordinary-trace-3", "Accept": "text/plain"}, None),
  ("GET", "/delta", {"cOOKIE": "theme=synthetic-cookie-SECRET-c2", "X-Trace": "ordinary-trace-4"}, None),
]
out = []
for m, p, h, b in reqs:
    host, port = proxy.split(":")
    c = http.client.HTTPConnection(host, int(port), timeout=10)
    hdrs = dict(h); hdrs["Host"] = origin
    c.request(m, "http://" + origin + p, body=b, headers=hdrs)
    r = c.getresponse(); data = r.read(); c.close()
    out.append({"method": m, "path": p, "status": r.status, "body": data.decode()})
print(json.dumps(out))
