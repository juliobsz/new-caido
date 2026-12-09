#!/usr/bin/env python3
"""M3.1 preflight: profile-only CA trust in a disposable Firefox profile.

Stdlib-only. Needs the `openssl` CLI and a Firefox install. The script:

  1. generates a synthetic CA and a leaf for 127.0.0.1/localhost in a temp dir,
  2. serves a nonce-bearing page over HTTPS on loopback (TLS 1.3, no tickets,
     `Connection: close`, so every phase needs a fresh full handshake),
  3. launches Firefox with a brand-new temp profile (`-no-remote -marionette`),
  4. walks the phases below with ordinary certificate validation
     (`acceptInsecureCerts` is false, no exceptions, no overrides, no proxy):

     P1 untrusted            -> rejected (SEC_ERROR_UNKNOWN_ISSUER)
     trust CA in profile A   (nsIX509CertDB.addCertFromBase64, trust "C,,")
     P2 trusted              -> accepted, page nonce + server fingerprints match
     P3 control profile B    -> rejected (trust is not global)
     P4 restart profile A    -> accepted (trust persisted in the profile DB)
     remove CA from profile A (nsIX509CertDB.deleteCertificate)
     P5 removed              -> rejected
     P6 restart profile A    -> rejected (removal persisted)

It never touches the OS trust store or any existing browser profile; on Windows
and macOS it reads the OS stores before and after to show the CA never appears
there. Exit code 0 means every expectation held.
"""

from __future__ import annotations

import argparse
import base64
import datetime as dt
import hashlib
import http.server
import json
import os
import platform
import secrets
import shutil
import socket
import socketserver
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from pathlib import Path

# ---------------------------------------------------------------- utilities


def log(msg: str) -> None:
    print(f"[{dt.datetime.now().strftime('%H:%M:%S')}] {msg}", flush=True)


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def fp_colon(der: bytes) -> str:
    h = hashlib.sha256(der).hexdigest().upper()
    return ":".join(h[i : i + 2] for i in range(0, len(h), 2))


def pem_to_der(pem: str) -> bytes:
    return ssl.PEM_cert_to_DER_cert(pem)


def find_firefox(explicit: str | None) -> str:
    if explicit:
        return explicit
    cands = []
    system = platform.system()
    if system == "Windows":
        for env in ("ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"):
            base = os.environ.get(env)
            if base:
                cands.append(Path(base) / "Mozilla Firefox" / "firefox.exe")
    elif system == "Darwin":
        cands.append(Path("/Applications/Firefox.app/Contents/MacOS/firefox"))
    for name in ("firefox", "firefox-esr"):
        w = shutil.which(name)
        if w:
            cands.append(Path(w))
    for c in cands:
        if c.exists():
            return str(c)
    sys.exit("Firefox not found; pass --firefox PATH")


def find_openssl(explicit: str | None) -> str:
    if explicit:
        return explicit
    w = shutil.which("openssl")
    if w:
        return w
    if platform.system() == "Windows":
        for p in (r"C:\Program Files\Git\usr\bin\openssl.exe", r"C:\Program Files\Git\mingw64\bin\openssl.exe"):
            if Path(p).exists():
                return p
    sys.exit("openssl CLI not found; pass --openssl PATH")


# ---------------------------------------------------------------- certificates


def _sanitize_subprocess_error(text: str, limit: int = 600) -> str:
    """Return a single-line bounded diagnostic snippet with any PEM blocks stripped."""
    cleaned: list[str] = []
    in_pem = False
    for line in text.splitlines():
        s = line.strip()
        if s.startswith("-----BEGIN "):
            in_pem = True
            cleaned.append("[redacted PEM block]")
            continue
        if in_pem:
            if s.startswith("-----END "):
                in_pem = False
            continue
        if s:
            cleaned.append(s)
    msg = " | ".join(cleaned)
    if len(msg) > limit:
        msg = msg[: limit - 3] + "..."
    return msg


def openssl_version(openssl: str) -> str:
    try:
        r = subprocess.run([openssl, "version"], capture_output=True, text=True, errors="replace", timeout=10)
        if r.returncode == 0 and r.stdout.strip():
            return r.stdout.strip().splitlines()[0]
    except (OSError, subprocess.SubprocessError):
        pass
    return "unknown"


def make_pki(openssl: str, d: Path, nonce: str) -> dict:
    def run(*args: str) -> None:
        r = subprocess.run([openssl, *args], capture_output=True, text=True, errors="replace")
        if r.returncode != 0:
            detail = _sanitize_subprocess_error(r.stderr or r.stdout)
            subcmd = args[0] if args else ""
            raise RuntimeError(
                f"openssl {subcmd} failed with exit {r.returncode}"
                + (f": {detail}" if detail else "")
            )

    ca_cn = f"new-caido M3.1 synthetic test CA {nonce}"
    (d / "ca.ext").write_text(
        "basicConstraints=critical,CA:TRUE,pathlen:0\n"
        "keyUsage=critical,keyCertSign,cRLSign\n"
        "subjectKeyIdentifier=hash\n"
    )
    (d / "leaf.ext").write_text(
        "basicConstraints=critical,CA:FALSE\n"
        "keyUsage=critical,digitalSignature\n"
        "extendedKeyUsage=serverAuth\n"
        "subjectAltName=IP:127.0.0.1,DNS:localhost\n"
        "subjectKeyIdentifier=hash\n"
        "authorityKeyIdentifier=keyid\n"
    )
    common = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes"]
    run("req", "-new", *common, "-keyout", str(d / "ca.key"), "-out", str(d / "ca.csr"), "-subj", f"/CN={ca_cn}")
    # Use -signkey (not OpenSSL 3+-only -key) so OpenSSL 1.1.1 (macOS CI), 3.x, 4.x, and LibreSSL all work.
    run("x509", "-req", "-in", str(d / "ca.csr"), "-signkey", str(d / "ca.key"), "-sha256", "-days", "2",
        "-set_serial", "0x" + secrets.token_hex(12), "-extfile", str(d / "ca.ext"), "-out", str(d / "ca.pem"))
    run("req", "-new", *common, "-keyout", str(d / "leaf.key"), "-out", str(d / "leaf.csr"), "-subj", "/CN=127.0.0.1")
    run("x509", "-req", "-in", str(d / "leaf.csr"), "-CA", str(d / "ca.pem"), "-CAkey", str(d / "ca.key"),
        "-sha256", "-days", "2", "-set_serial", "0x" + secrets.token_hex(12), "-extfile", str(d / "leaf.ext"),
        "-out", str(d / "leaf.pem"))
    ca_der = pem_to_der((d / "ca.pem").read_text())
    leaf_der = pem_to_der((d / "leaf.pem").read_text())
    return {
        "ca_cn": ca_cn,
        "ca_b64": base64.b64encode(ca_der).decode(),
        "ca_fp": fp_colon(ca_der),
        "ca_sha1": hashlib.sha1(ca_der).hexdigest().upper(),
        "leaf_fp": fp_colon(leaf_der),
    }


# ---------------------------------------------------------------- HTTPS fixture


class Fixture:
    """Loopback HTTPS endpoint. Records every TLS handshake and every request."""

    def __init__(self, d: Path, nonce: str):
        self.nonce = nonce
        self.events: list[dict] = []
        self.lock = threading.Lock()
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.minimum_version = ssl.TLSVersion.TLSv1_3
        ctx.num_tickets = 0  # no resumption: every connection is a full handshake
        ctx.load_cert_chain(str(d / "leaf.pem"), str(d / "leaf.key"))
        fixture = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.0"

            def do_GET(self):  # noqa: N802
                tag = self.path.strip("/").split("/")[-1]
                fixture.record({"kind": "request", "path": self.path, "conn": id(self.connection)})
                body = (
                    f"<!doctype html><link rel=icon href='data:,'><title>M3.1 fixture {fixture.nonce}</title>"
                    f"<p id=token>{fixture.nonce}:{tag}</p>"
                ).encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Cache-Control", "no-store")
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *a):
                pass

        class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
            daemon_threads = True
            allow_reuse_address = False

            def finish_request(self, request, client_address):
                request.settimeout(10)
                try:
                    tls = ctx.wrap_socket(request, server_side=True)
                except (ssl.SSLError, OSError) as e:
                    fixture.record({"kind": "handshake_failed", "error": getattr(e, "reason", None) or str(e)})
                    request.close()
                    return
                fixture.record({"kind": "handshake_ok", "conn": id(tls), "version": tls.version()})
                try:
                    super().finish_request(tls, client_address)
                finally:
                    try:
                        tls.close()
                    except OSError:
                        pass

            def handle_error(self, request, client_address):
                pass  # handshake/read failures are recorded above

        self.port = free_port()
        self.server = Server(("127.0.0.1", self.port), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def record(self, ev: dict) -> None:
        with self.lock:
            ev["t"] = time.time()
            self.events.append(ev)

    def mark(self) -> int:
        with self.lock:
            return len(self.events)

    def since(self, i: int) -> list[dict]:
        time.sleep(0.5)  # let a trailing failed handshake land
        with self.lock:
            return [dict(e) for e in self.events[i:]]


# ---------------------------------------------------------------- Marionette


class Marionette:
    def __init__(self, port: int, timeout: float = 60, proc: subprocess.Popen | None = None):
        deadline = time.time() + timeout
        while True:
            if proc is not None and proc.poll() is not None:
                raise RuntimeError(f"Firefox exited early with code {proc.returncode} before Marionette opened")
            try:
                self.sock = socket.create_connection(("127.0.0.1", port), timeout=5)
                break
            except OSError:
                if time.time() > deadline:
                    raise
                time.sleep(0.3)
        try:
            self.sock.settimeout(60)
            self.buf = b""
            self.msg_id = 0
            self._read()  # server hello
            self.cmd("WebDriver:NewSession", {"capabilities": {"alwaysMatch": {"acceptInsecureCerts": False}}})
        except Exception:
            try:
                self.sock.close()
            except OSError:
                pass
            raise

    def _read(self):
        while b":" not in self.buf:
            self.buf += self._recv()
        n, rest = self.buf.split(b":", 1)
        n = int(n)
        while len(rest) < n:
            rest += self._recv()
        self.buf = rest[n:]
        return json.loads(rest[:n])

    def _recv(self) -> bytes:
        chunk = self.sock.recv(65536)
        if not chunk:
            raise ConnectionError("marionette closed")
        return chunk

    def cmd(self, name: str, params: dict | None = None):
        self.msg_id += 1
        data = json.dumps([0, self.msg_id, name, params or {}]).encode()
        self.sock.sendall(str(len(data)).encode() + b":" + data)
        while True:
            msg = self._read()
            if msg[0] == 1 and msg[1] == self.msg_id:
                _, _, err, res = msg
                if err:
                    raise MarionetteError(err)
                return res

    def chrome(self, script: str, args=None):
        self.cmd("Marionette:SetContext", {"value": "chrome"})
        try:
            return self.cmd("WebDriver:ExecuteScript", {"script": script, "args": args or []})["value"]
        finally:
            self.cmd("Marionette:SetContext", {"value": "content"})

    def content(self, script: str, args=None):
        return self.cmd("WebDriver:ExecuteScript", {"script": script, "args": args or []})["value"]

    def quit(self):
        try:
            self.sock.settimeout(5)
            self.cmd("Marionette:Quit", {"flags": ["eForceQuit"]})
        except Exception:
            pass
        try:
            self.sock.close()
        except OSError:
            pass


class MarionetteError(Exception):
    def __init__(self, err):
        super().__init__(f"{err.get('error')}: {err.get('message')}")
        self.error = err.get("error")


USER_JS = """\
user_pref("marionette.port", {port});
user_pref("network.proxy.type", 0);
user_pref("security.enterprise_roots.enabled", false);
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.shell.didSkipDefaultBrowserCheckOnFirstRun", true);
user_pref("browser.startup.page", 0);
user_pref("browser.startup.homepage", "about:blank");
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("browser.startup.firstrunSkipsHomepage", true);
user_pref("browser.newtabpage.enabled", false);
user_pref("browser.aboutwelcome.enabled", false);
user_pref("browser.laterrun.enabled", false);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("app.normandy.enabled", false);
user_pref("app.normandy.first_run", false);
user_pref("messaging-system.rsexperimentloader.enabled", false);
user_pref("network.captive-portal-service.enabled", false);
user_pref("network.connectivity-service.enabled", false);
user_pref("network.http.speculative-parallel-limit", 0);
user_pref("browser.region.network.url", "");
user_pref("app.update.auto", false);
user_pref("browser.safebrowsing.malware.enabled", false);
user_pref("browser.safebrowsing.phishing.enabled", false);
user_pref("browser.safebrowsing.downloads.enabled", false);
user_pref("security.OCSP.enabled", 0);
"""


class Firefox:
    def __init__(self, exe: str, profile: Path, headless: bool):
        self.exe, self.profile, self.headless = exe, profile, headless
        self.proc = None
        self.m: Marionette | None = None
        self.stderr_path = profile.parent / f"{profile.name}.stderr.log"
        self._stderr_file = None

    def start(self) -> Marionette:
        self.profile.mkdir(parents=True, exist_ok=True)
        port = free_port()
        (self.profile / "user.js").write_text(USER_JS.format(port=port))
        args = [self.exe, "-profile", str(self.profile), "-no-remote", "-new-instance", "-marionette"]
        if self.headless:
            args.append("-headless")
        # chrome-context scripts (cert DB import/delete) need system access in Firefox >= 138
        env = dict(os.environ, MOZ_CRASHREPORTER_DISABLE="1", MOZ_REMOTE_ALLOW_SYSTEM_ACCESS="1")
        self._stderr_file = open(self.stderr_path, "ab")
        self.proc = subprocess.Popen(
            args,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=self._stderr_file,
        )
        try:
            self.m = Marionette(port, proc=self.proc)
        except Exception:
            self.stop()
            raise
        return self.m

    def stderr_tail(self, limit: int = 1200) -> str:
        try:
            if self._stderr_file:
                self._stderr_file.flush()
            if self.stderr_path.exists():
                text = self.stderr_path.read_text(encoding="utf-8", errors="replace").strip()
                return text[-limit:]
        except OSError:
            pass
        return ""

    def stop(self):
        had_marionette = self.m is not None
        if self.m:
            self.m.quit()
            self.m = None
        if self.proc:
            if not had_marionette and self.proc.poll() is None:
                self.proc.terminate()
            wait_s = 30 if had_marionette else 5
            try:
                self.proc.wait(wait_s)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(10)
            self.proc = None
        if self._stderr_file:
            try:
                self._stderr_file.close()
            except OSError:
                pass
            self._stderr_file = None


# privileged helpers, run in Firefox's chrome context
JS_FRESH = """
// drop pooled connections and the TLS session cache so the next load is a fresh handshake
// (the fixture also disables TLS tickets and closes each connection, and counts handshakes)
const done = [];
Services.obs.notifyObservers(null, "net:prune-all-connections"); done.push("prune-all-connections");
const nss = Cc["@mozilla.org/psm;1"].getService(Ci.nsINSSComponent);
for (const fn of ["clearSSLExternalAndInternalSessionCache", "asyncClearSSLExternalAndInternalSessionCache"])
  if (typeof nss[fn] === "function") { try { nss[fn](); done.push(fn); } catch (e) {} }
return done;
"""
JS_ADD = """
const db = Cc["@mozilla.org/security/x509certdb;1"].getService(Ci.nsIX509CertDB);
const c = db.addCertFromBase64(arguments[0], "C,,");
return {fp: c.sha256Fingerprint, dbKey: c.dbKey, ssl_trusted: db.isCertTrusted(c, Ci.nsIX509Cert.CA_CERT, Ci.nsIX509CertDB.TRUSTED_SSL)};
"""
JS_FIND = """
// look the CA up in the profile cert DB by its DB key (issuer + serial)
const db = Cc["@mozilla.org/security/x509certdb;1"].getService(Ci.nsIX509CertDB);
const c = db.findCertByDBKey(db.constructX509FromBase64(arguments[0]).dbKey);
if (!c) return {present: false, ssl_trusted: false};
return {present: true, fp: c.sha256Fingerprint,
        ssl_trusted: db.isCertTrusted(c, Ci.nsIX509Cert.CA_CERT, Ci.nsIX509CertDB.TRUSTED_SSL)};
"""
JS_FIND_BY_DBKEY = """
// read-only lookup by dbKey without calling constructX509FromBase64 (which populates NSS temp cache)
const db = Cc["@mozilla.org/security/x509certdb;1"].getService(Ci.nsIX509CertDB);
const c = db.findCertByDBKey(arguments[0]);
if (!c) return {present: false, ssl_trusted: false};
return {present: true, fp: c.sha256Fingerprint,
        ssl_trusted: db.isCertTrusted(c, Ci.nsIX509Cert.CA_CERT, Ci.nsIX509CertDB.TRUSTED_SSL)};
"""
JS_DELETE = """
const db = Cc["@mozilla.org/security/x509certdb;1"].getService(Ci.nsIX509CertDB);
const c = db.findCertByDBKey(db.constructX509FromBase64(arguments[0]).dbKey);
if (c) db.deleteCertificate(c);
return !!c;
"""
JS_TAB = """
const b = gBrowser.selectedBrowser;
const out = {uri: b.currentURI.spec, documentURI: b.documentURI && b.documentURI.spec};
try {
  const si = b.securityUI.secInfo;
  if (si) {
    out.server_cert = si.serverCert && si.serverCert.sha256Fingerprint;
    out.chain = (si.succeededCertChain || []).map(c => c.sha256Fingerprint);
    out.error_code = si.errorCodeString || null;
    out.overridable_error_category = si.overridableErrorCategory;
  }
} catch (e) { out.secinfo_error = String(e); }
return out;
"""
JS_ERR = """
try { const i = document.getFailedCertSecurityInfo();
      return {error_code: i.errorCodeString, category: i.overridableErrorCategory}; }
catch (e) { return {error_code: null, detail: String(e)}; }
"""


# ---------------------------------------------------------------- OS store probes (read-only)


def os_store_probe(pki: dict) -> dict:
    system = platform.system()
    if system == "Windows":
        out = {}
        for label, extra in (("CurrentUser\\Root", ["-user"]), ("LocalMachine\\Root", [])):
            r = subprocess.run(["certutil", *extra, "-store", "Root", pki["ca_sha1"]], capture_output=True)
            out[label] = "present" if r.returncode == 0 else "absent"
        return out
    if system == "Darwin":
        r = subprocess.run(["security", "find-certificate", "-a", "-c", pki["ca_cn"]], capture_output=True)
        return {"keychains": "present" if r.returncode == 0 and r.stdout.strip() else "absent"}
    return {"note": "Linux: no single OS store to probe; fixture never writes one"}


# ---------------------------------------------------------------- phases


def load(ff: Firefox, fx: Fixture, phase: str) -> dict:
    m = ff.m
    m.chrome(JS_FRESH)
    mark = fx.mark()
    url = f"https://127.0.0.1:{fx.port}/m31/{phase}"
    res = {"phase": phase, "url": url}
    try:
        m.cmd("WebDriver:Navigate", {"url": url})
        res["navigate"] = "ok"
    except MarionetteError as e:
        res["navigate"] = e.error
    res["tab"] = m.chrome(JS_TAB)
    if res["navigate"] == "ok":
        res["title"] = m.cmd("WebDriver:GetTitle")["value"]
        res["token"] = m.content("const e=document.getElementById('token'); return e && e.textContent;")
    else:
        res["cert_error"] = m.content(JS_ERR)
    ev = fx.since(mark)
    res["server"] = {
        "handshakes_ok": sum(e["kind"] == "handshake_ok" for e in ev),
        "handshakes_failed": [e["error"] for e in ev if e["kind"] == "handshake_failed"],
        "requests": [e["path"] for e in ev if e["kind"] == "request"],
    }
    return res


def expect_reject(r: dict, phase: str) -> list[str]:
    errs = []
    if r["navigate"] != "insecure certificate":
        errs.append(f"{phase}: expected insecure certificate, got {r['navigate']}")
    code = (r.get("cert_error") or {}).get("error_code") or r["tab"].get("error_code")
    if code != "SEC_ERROR_UNKNOWN_ISSUER":
        errs.append(f"{phase}: expected SEC_ERROR_UNKNOWN_ISSUER, got {code}")
    if r["server"]["requests"]:
        errs.append(f"{phase}: server received HTTP requests despite rejection: {r['server']['requests']}")
    if not (r["server"]["handshakes_failed"] or r["server"]["handshakes_ok"]):
        errs.append(f"{phase}: no fresh TLS connection reached the fixture")
    return errs


def expect_accept(r: dict, phase: str, fx: Fixture, pki: dict) -> list[str]:
    errs = []
    if r["navigate"] != "ok":
        errs.append(f"{phase}: navigation failed: {r['navigate']}")
    if r.get("token") != f"{fx.nonce}:{phase}":
        errs.append(f"{phase}: page token {r.get('token')!r} != {fx.nonce}:{phase}")
    if r.get("title") != f"M3.1 fixture {fx.nonce}":
        errs.append(f"{phase}: unexpected title {r.get('title')!r}")
    if r["tab"].get("server_cert") != pki["leaf_fp"]:
        errs.append(f"{phase}: browser saw leaf {r['tab'].get('server_cert')} != {pki['leaf_fp']}")
    if r["tab"].get("chain") != [pki["leaf_fp"], pki["ca_fp"]]:
        errs.append(f"{phase}: verified chain {r['tab'].get('chain')} != [leaf, test CA]")
    if r["server"]["requests"] != [f"/m31/{phase}"]:
        errs.append(f"{phase}: server requests {r['server']['requests']}")
    if r["server"]["handshakes_ok"] < 1:
        errs.append(f"{phase}: no fresh handshake recorded")
    return errs


def validate_product_cert(
    firefox: str,
    work: Path,
    cert_path: Path,
    expected_fp: str | None,
    headless: bool,
) -> dict:
    """Validates an actual product-exported public CA PEM in disposable Firefox
    profiles without requiring any signing hook or private key export."""
    out: dict = {"cert_path": str(cert_path), "failures": []}
    pem_text = cert_path.read_text(encoding="utf-8")
    if "PRIVATE KEY" in pem_text:
        out["failures"].append("product cert export contains PRIVATE KEY marker")
        return out
    der = pem_to_der(pem_text)
    fp = fp_colon(der)
    sha1 = hashlib.sha1(der).hexdigest().upper()
    b64 = base64.b64encode(der).decode("ascii")
    out["sha256"] = fp
    out["sha1"] = sha1
    if expected_fp:
        norm_expected = expected_fp.replace(":", "").strip().upper()
        norm_actual = fp.replace(":", "").upper()
        if norm_expected != norm_actual:
            out["failures"].append(
                f"product cert SHA-256 mismatch: expected {norm_expected}, got {norm_actual}"
            )
            return out

    probe_pki = {"ca_sha1": sha1, "ca_cn": "HTTP Inspection Workbench Local CA"}
    out["os_store_before"] = os_store_probe(probe_pki)

    ff_a = Firefox(firefox, work / "product-profile-a", headless)
    ff_b = Firefox(firefox, work / "product-profile-b", headless)
    try:
        m = ff_a.start()
        added = m.chrome(JS_ADD, [b64])
        out["added"] = added
        db_key = added.get("dbKey")
        if added.get("fp") != fp:
            out["failures"].append(f"Firefox fingerprint mismatch: {added.get('fp')} != {fp}")
        if not added.get("ssl_trusted"):
            out["failures"].append("product CA was not SSL-trusted after addCertFromBase64")
        if not db_key:
            out["failures"].append("Firefox did not return a dbKey for the imported product CA")
            return out

        ff_a.stop()

        mb = ff_b.start()
        ctrl = mb.chrome(JS_FIND_BY_DBKEY, [db_key])
        out["control_profile_b"] = ctrl
        if ctrl.get("present") or ctrl.get("ssl_trusted"):
            out["failures"].append(f"product CA leaked into control profile B: {ctrl}")
        ff_b.stop()

        m = ff_a.start()
        persisted = m.chrome(JS_FIND_BY_DBKEY, [db_key])
        out["after_restart"] = persisted
        if not persisted.get("ssl_trusted") or persisted.get("fp") != fp:
            out["failures"].append(f"product CA trust did not persist across restart: {persisted}")

        m.chrome(JS_DELETE, [b64])
        after_del = m.chrome(JS_FIND_BY_DBKEY, [db_key])
        out["after_delete"] = after_del
        if after_del.get("ssl_trusted"):
            out["failures"].append(f"product CA remained SSL-trusted after delete: {after_del}")

        ff_a.stop()
        m = ff_a.start()
        after_del_restart = m.chrome(JS_FIND_BY_DBKEY, [db_key])
        out["after_delete_restart"] = after_del_restart
        if after_del_restart.get("ssl_trusted"):
            out["failures"].append(
                f"product CA regained SSL trust after restart: {after_del_restart}"
            )
        ff_a.stop()

        out["os_store_after"] = os_store_probe(probe_pki)
        for k, v in out["os_store_after"].items():
            if v == "present":
                out["failures"].append(f"product CA found in OS store {k}")
        log(
            f"product cert validation sha256={fp} -> "
            + ("PASS" if not out["failures"] else "FAIL " + "; ".join(out["failures"]))
        )
    except Exception:
        for label, inst in (("product_profile_a", ff_a), ("product_profile_b", ff_b)):
            tail = inst.stderr_tail()
            if tail:
                log(f"{label} stderr tail:\n{tail}")
        raise
    finally:
        ff_b.stop()
        ff_a.stop()
    return out


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--firefox")
    ap.add_argument("--openssl")
    ap.add_argument("--product-cert", help="optional exported product public CA PEM to validate in a disposable profile")
    ap.add_argument("--product-fingerprint", help="expected SHA-256 fingerprint (colon-separated or plain hex) for --product-cert")
    ap.add_argument("--headed", action="store_true", help="show the browser window")
    ap.add_argument("--keep", action="store_true", help="keep the temp dir (synthetic keys and profiles)")
    ap.add_argument("--json", help="write the full result record here")
    a = ap.parse_args()

    firefox, openssl = find_firefox(a.firefox), find_openssl(a.openssl)
    work = Path(tempfile.mkdtemp(prefix="m31-profile-trust-"))
    nonce = secrets.token_hex(8)
    record: dict = {"platform": platform.platform(), "python": sys.version.split()[0], "firefox_exe": firefox,
                    "work_dir": str(work), "nonce": nonce, "phases": [], "failures": []}
    log(f"work dir {work}")
    ff_a = ff_b = None
    stage = "init"
    try:
        stage = "pki-and-fixture"
        ossl_ver = openssl_version(openssl)
        record["openssl_version"] = ossl_ver
        log(f"openssl {ossl_ver}")
        (work / "pki").mkdir()
        pki = make_pki(openssl, work / "pki", nonce)
        record["pki"] = {k: pki[k] for k in ("ca_cn", "ca_fp", "leaf_fp")}
        log(f"test CA sha256 {pki['ca_fp']}")
        record["os_store_before"] = os_store_probe(pki)
        fx = Fixture(work / "pki", nonce)
        record["endpoint"] = f"https://127.0.0.1:{fx.port}/"
        log(f"fixture listening on {record['endpoint']}")

        stage = "start-profile-a"
        ff_a = Firefox(firefox, work / "profile-a", not a.headed)
        m = ff_a.start()
        record["firefox_version"] = m.chrome("return Services.appinfo.version;")
        record["profile_a"] = m.chrome("return Services.dirsvc.get('ProfD', Ci.nsIFile).path;")
        log(f"Firefox {record['firefox_version']} profile A {record['profile_a']}")
        if Path(record["profile_a"]).resolve() != (work / "profile-a").resolve():
            raise RuntimeError("Firefox is not using the disposable profile")
        record["enterprise_roots"] = m.chrome("return Services.prefs.getBoolPref('security.enterprise_roots.enabled');")

        def step(name, r, errs):
            record["phases"].append(r)
            record["failures"].extend(errs)
            log(f"{name}: navigate={r['navigate']} token={r.get('token')} "
                f"err={(r.get('cert_error') or {}).get('error_code')} server={r['server']} -> "
                f"{'PASS' if not errs else 'FAIL ' + '; '.join(errs)}")

        stage = "p1-untrusted"
        r = load(ff_a, fx, "p1-untrusted")
        step("P1 untrusted", r, expect_reject(r, "p1-untrusted"))

        stage = "trust-add-profile-a"
        added = m.chrome(JS_ADD, [pki["ca_b64"]])
        record["trust_added"] = added
        log(f"trusted CA in profile A: {added}")

        stage = "p2-trusted"
        r = load(ff_a, fx, "p2-trusted")
        step("P2 trusted", r, expect_accept(r, "p2-trusted", fx, pki))

        # Stop profile A before launching control profile B so only one
        # disposable Firefox instance runs at a time while profile A's cert9.db
        # remains persisted on disk for P4.
        stage = "stop-profile-a-before-p3"
        ff_a.stop()

        stage = "p3-control-profile-b"
        ff_b = Firefox(firefox, work / "profile-b", not a.headed)
        ff_b.start()
        r = load(ff_b, fx, "p3-control-profile")
        step("P3 control profile B", r, expect_reject(r, "p3-control-profile"))
        ff_b.stop()
        ff_b = None

        stage = "p4-restart-profile-a"
        m = ff_a.start()
        record["after_restart_find"] = m.chrome(JS_FIND, [pki["ca_b64"]])
        r = load(ff_a, fx, "p4-trusted-restart")
        step("P4 restart A (trust persisted)", r, expect_accept(r, "p4-trusted-restart", fx, pki))

        stage = "p5-remove-profile-a"
        m.chrome(JS_DELETE, [pki["ca_b64"]])
        record["after_delete_find"] = m.chrome(JS_FIND, [pki["ca_b64"]])
        log(f"removed CA from profile A: {record['after_delete_find']}")
        if record["after_delete_find"]["ssl_trusted"]:
            record["failures"].append("CA still SSL-trusted after deleteCertificate")

        r = load(ff_a, fx, "p5-removed")
        step("P5 removed", r, expect_reject(r, "p5-removed"))

        stage = "p6-restart-profile-a"
        ff_a.stop()
        m = ff_a.start()
        record["after_removed_restart_find"] = m.chrome(JS_FIND, [pki["ca_b64"]])
        r = load(ff_a, fx, "p6-removed-restart")
        step("P6 restart A (removal persisted)", r, expect_reject(r, "p6-removed-restart"))
        ff_a.stop()
        ff_a = None

        stage = "os-store-after"
        record["os_store_after"] = os_store_probe(pki)
        for k, v in record["os_store_after"].items():
            if v == "present":
                record["failures"].append(f"test CA found in OS store {k}")
        fx.server.shutdown()

        if a.product_cert:
            stage = "product-cert-validation"
            prod = validate_product_cert(firefox, work, Path(a.product_cert), a.product_fingerprint, not a.headed)
            record["product_cert_validation"] = prod
            record["failures"].extend(prod["failures"])
    except Exception as e:  # report, then clean up
        tb = traceback.format_exc()
        record["failed_stage"] = stage
        record["traceback"] = tb
        diag_stderr = {}
        for label, inst in (("profile_a", ff_a), ("profile_b", ff_b)):
            if inst is not None:
                tail = inst.stderr_tail()
                if tail:
                    diag_stderr[label] = tail
        if diag_stderr:
            record["firefox_stderr_tail"] = diag_stderr
        record["failures"].append(f"exception at stage {stage}: {type(e).__name__}: {e}")
        log(f"EXCEPTION at stage {stage}:\n{tb.rstrip()}")
        for label, tail in diag_stderr.items():
            log(f"{label} stderr tail:\n{tail}")
    finally:
        for f in (ff_b, ff_a):
            if f:
                f.stop()
        if a.json:
            Path(a.json).write_text(json.dumps(record, indent=2))
        if not a.keep:
            time.sleep(1)
            shutil.rmtree(work, ignore_errors=True)
            log("removed work dir (synthetic keys and both profiles)")

    ok = not record["failures"]
    log("RESULT: " + ("PASS" if ok else "FAIL\n  " + "\n  ".join(record["failures"])))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
