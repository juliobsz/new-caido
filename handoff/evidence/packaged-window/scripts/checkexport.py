import json, sys, re
raw = open(sys.argv[1], "rb").read()
doc = json.loads(raw)
print("format", doc["format"], doc["format_version"], "count", doc["exchange_count"], "opts", doc["options"])
print("ids", [e["id"] for e in doc["exchanges"]], "paths", [e["path"] for e in doc["exchanges"]])
secrets = re.findall(rb"SECRET", raw)
print("SECRET occurrences in file:", len(secrets))
for word in (b"qa note 42", b"orange", b"scope", b"127.0.0.2\"", b"Out of scope", b"qa host two"):
    print("contains", word, word in raw)
for e in doc["exchanges"]:
    for side in ("request", "response"):
        m = e[side]
        if not m: continue
        hs = [(h["name"], h["sensitive"], "OMITTED" if h["value"] is None else (h["value"].get("text") or h["value"].get("data"))) for h in m["headers"] if h["name"] not in ("date","server","accept-encoding","host","content-length")]
        body = m["body"]
        print(f"#{e['id']} {side}: {hs} body={None if body is None else (body['committed_range'], body['completeness'], list(body['content'].keys()))}")
