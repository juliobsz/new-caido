#!/usr/bin/env python3
"""M3.2 companion fixture: explicit-root TLS validation against owned loopback HTTPS origins.

Stdlib-only Python 3.10+ plus the `openssl` CLI. Generates synthetic ephemeral
ECDSA P-256 keys and certificates in a temporary directory (deleted on exit
unless `--keep` is passed), serves four owned loopback (`127.0.0.1`) HTTPS
origins, and verifies that a standard TLS client (`ssl.SSLContext` +
`http.client.HTTPSConnection`) validates them against ONLY the explicit test
root CA (never consulting the OS trust store or personal browser profiles):

  1. valid          -> accepted (`trusted`), HTTP 200, 1 request arrived
  2. unknown_ca     -> rejected (`unknown_ca`), 0 requests arrived
  3. wrong_hostname -> rejected (`wrong_hostname`), 0 requests arrived
  4. expired        -> rejected (`expired`), 0 requests arrived

The module is designed to be imported or invoked via CLI (`--serve-manifest`)
by the subsequent M3.2 product builder. Generated private keys and captured
request/response payloads are never written into diagnostic logs or artifacts.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import datetime as dt
import hashlib
import http.client
import http.server
import json
import os
from pathlib import Path
import platform
import secrets
import shutil
import signal
import socket
import socketserver
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from typing import Any

# ---------------------------------------------------------------- constants

# OpenSSL X509_V_ERR_* integer codes are ABI-stable across OpenSSL 1.1.1, 3.x,
# 4.x, LibreSSL, and BoringSSL. Mapping by numeric code avoids brittle parsing
# of localized or version-dependent OpenSSL error strings.
VERIFY_CODE_NAMES: dict[int, str] = {
    10: "X509_V_ERR_CERT_HAS_EXPIRED",
    18: "X509_V_ERR_DEPTH_ZERO_SELF_SIGNED_CERT",
    19: "X509_V_ERR_SELF_SIGNED_CERT_IN_CHAIN",
    20: "X509_V_ERR_UNABLE_TO_GET_ISSUER_CERT_LOCALLY",
    21: "X509_V_ERR_UNABLE_TO_VERIFY_LEAF_SIGNATURE",
    27: "X509_V_ERR_CERT_UNTRUSTED",
    62: "X509_V_ERR_HOSTNAME_MISMATCH",
    64: "X509_V_ERR_IP_ADDRESS_MISMATCH",
}

UNKNOWN_CA_CODES = frozenset({18, 19, 20, 21, 27})
WRONG_HOSTNAME_CODES = frozenset({62, 64})
EXPIRED_CODES = frozenset({10})

SCENARIO_NAMES = ("valid", "unknown_ca", "wrong_hostname", "expired")
WRONG_HOST_SAN = "wrong-host.invalid"
EXPIRED_NOT_BEFORE = dt.datetime(2020, 1, 1, 0, 0, 0, tzinfo=dt.timezone.utc)
EXPIRED_NOT_AFTER = dt.datetime(2020, 1, 2, 0, 0, 0, tzinfo=dt.timezone.utc)
CA_NOT_BEFORE = dt.datetime(2020, 1, 1, 0, 0, 0, tzinfo=dt.timezone.utc)


def classify_verify_code(verify_code: int | None) -> str:
    """Map an OpenSSL X509_V_ERR_* integer into the portable M3.2 failure taxonomy."""
    if verify_code in UNKNOWN_CA_CODES:
        return "unknown_ca"
    if verify_code in WRONG_HOSTNAME_CODES:
        return "wrong_hostname"
    if verify_code in EXPIRED_CODES:
        return "expired"
    return "other_tls_error"


# ---------------------------------------------------------------- utilities


def log(msg: str) -> None:
    print(f"[{dt.datetime.now(dt.timezone.utc).strftime('%H:%M:%SZ')}] {msg}", flush=True)


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def fp_colon(der: bytes) -> str:
    h = hashlib.sha256(der).hexdigest().upper()
    return ":".join(h[i : i + 2] for i in range(0, len(h), 2))


def pem_to_der(pem: str) -> bytes:
    return ssl.PEM_cert_to_DER_cert(pem)


def format_openssl_ca_time(ts: dt.datetime) -> str:
    """Format a UTC datetime for `openssl ca -startdate/-enddate` per RFC 5280."""
    utc = ts.astimezone(dt.timezone.utc)
    if 1950 <= utc.year <= 2049:
        return utc.strftime("%y%m%d%H%M%SZ")
    return utc.strftime("%Y%m%d%H%M%SZ")


def iso_utc(ts: dt.datetime) -> str:
    return ts.astimezone(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def sanitize_subprocess_error(text: str, limit: int = 600) -> str:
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


def find_openssl(explicit: str | None = None) -> str:
    if explicit:
        return explicit
    found = shutil.which("openssl")
    if found:
        return found
    if platform.system() == "Windows":
        for candidate in (
            r"C:\Program Files\Git\usr\bin\openssl.exe",
            r"C:\Program Files\Git\mingw64\bin\openssl.exe",
        ):
            if Path(candidate).exists():
                return candidate
    raise SystemExit("openssl CLI not found; pass --openssl PATH")


def openssl_version(openssl: str) -> str:
    try:
        r = subprocess.run(
            [openssl, "version"],
            capture_output=True,
            text=True,
            errors="replace",
            timeout=10,
        )
        if r.returncode == 0 and r.stdout.strip():
            return r.stdout.strip().splitlines()[0]
    except (OSError, subprocess.SubprocessError):
        pass
    return "unknown"


def resolve_tls_version(name: str) -> tuple[ssl.TLSVersion, ssl.TLSVersion | None]:
    if name == "1.3":
        return ssl.TLSVersion.TLSv1_3, ssl.TLSVersion.TLSv1_3
    if name == "1.2":
        return ssl.TLSVersion.TLSv1_2, ssl.TLSVersion.TLSv1_2
    if name == "auto":
        return ssl.TLSVersion.TLSv1_2, None
    raise ValueError(f"unsupported tls version selector: {name!r}")


# ---------------------------------------------------------------- validity windows


@dataclass(frozen=True)
class ValidityWindows:
    """Deterministic UTC validity boundaries for test CAs and leaf certificates."""

    reference_date: str
    ca_not_before: dt.datetime
    ca_not_after: dt.datetime
    valid_not_before: dt.datetime
    valid_not_after: dt.datetime
    expired_not_before: dt.datetime = EXPIRED_NOT_BEFORE
    expired_not_after: dt.datetime = EXPIRED_NOT_AFTER

    @classmethod
    def for_reference_date(cls, date_str: str | None = None) -> "ValidityWindows":
        if date_str is None:
            ref_day = dt.datetime.now(dt.timezone.utc).date()
        else:
            ref_day = dt.date.fromisoformat(date_str)
        midnight = dt.datetime(ref_day.year, ref_day.month, ref_day.day, 0, 0, 0, tzinfo=dt.timezone.utc)
        ca_not_after = midnight + dt.timedelta(days=365)
        if ca_not_after <= CA_NOT_BEFORE:
            raise ValueError(f"reference date {ref_day.isoformat()} must be after 2020-01-02")
        return cls(
            reference_date=ref_day.isoformat(),
            ca_not_before=CA_NOT_BEFORE,
            ca_not_after=ca_not_after,
            valid_not_before=midnight - dt.timedelta(days=1),
            valid_not_after=midnight + dt.timedelta(days=7),
        )

    def to_public_dict(self) -> dict[str, Any]:
        return {
            "reference_date": self.reference_date,
            "ca": {
                "not_before": iso_utc(self.ca_not_before),
                "not_after": iso_utc(self.ca_not_after),
            },
            "valid_leaf": {
                "not_before": iso_utc(self.valid_not_before),
                "not_after": iso_utc(self.valid_not_after),
            },
            "expired_leaf": {
                "not_before": iso_utc(self.expired_not_before),
                "not_after": iso_utc(self.expired_not_after),
            },
        }


# ---------------------------------------------------------------- synthetic PKI


@dataclass(frozen=True)
class CertMaterial:
    """Paths and public metadata for a generated synthetic certificate.

    `key_path` is strictly ephemeral and never included in `to_public_dict()`.
    """

    name: str
    subject_cn: str
    issuer_role: str
    san: str
    not_before: str
    not_after: str
    cert_path: Path
    key_path: Path
    sha256: str
    sha1: str

    def to_public_dict(self) -> dict[str, Any]:
        return {
            "subject_cn": self.subject_cn,
            "issuer_role": self.issuer_role,
            "san": self.san,
            "not_before": self.not_before,
            "not_after": self.not_after,
            "sha256": self.sha256,
        }


@dataclass(frozen=True)
class FixturePki:
    """Ephemeral PKI bundle (two roots + four leaf certificates)."""

    pki_dir: Path
    windows: ValidityWindows
    trusted_ca: CertMaterial
    unknown_ca: CertMaterial
    leaves: dict[str, CertMaterial]

    def to_public_dict(self) -> dict[str, Any]:
        return {
            "validity_windows": self.windows.to_public_dict(),
            "trusted_ca": self.trusted_ca.to_public_dict(),
            "unknown_ca": self.unknown_ca.to_public_dict(),
            "leaves": {k: v.to_public_dict() for k, v in self.leaves.items()},
        }


def generate_pki(openssl: str, pki_dir: Path, nonce: str, windows: ValidityWindows) -> FixturePki:
    """Generate two synthetic P-256 roots and four deterministic leaf certificates."""
    pki_dir.mkdir(parents=True, exist_ok=True)

    def run(*args: str) -> None:
        r = subprocess.run(
            [openssl, *args],
            cwd=pki_dir,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=30,
        )
        if r.returncode != 0:
            detail = sanitize_subprocess_error(r.stderr or r.stdout)
            subcmd = args[0] if args else ""
            raise RuntimeError(
                f"openssl {subcmd} failed with exit {r.returncode}"
                + (f": {detail}" if detail else "")
            )

    def random_serial_hex() -> str:
        raw = bytearray(secrets.token_bytes(12))
        raw[0] = (raw[0] & 0x7F) | 0x01
        return raw.hex().upper()

    key_args = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes"]

    def make_ca(role: str, cn: str) -> CertMaterial:
        ext_name = f"{role}.ext"
        cnf_name = f"{role}.cnf"
        index_name = f"{role}.index"
        serial_name = f"{role}.serial"
        certs_dir = f"{role}_certs"
        key_name = f"{role}.key"
        csr_name = f"{role}.csr"
        pem_name = f"{role}.pem"

        (pki_dir / certs_dir).mkdir(exist_ok=True)
        (pki_dir / index_name).write_text("", encoding="ascii")
        (pki_dir / serial_name).write_text(random_serial_hex() + "\n", encoding="ascii")
        (pki_dir / ext_name).write_text(
            "basicConstraints=critical,CA:TRUE,pathlen:0\n"
            "keyUsage=critical,keyCertSign,cRLSign\n"
            "subjectKeyIdentifier=hash\n",
            encoding="ascii",
        )
        (pki_dir / cnf_name).write_text(
            "[ca]\n"
            "default_ca = ca_def\n"
            "[ca_def]\n"
            "dir = .\n"
            f"database = ./{index_name}\n"
            f"new_certs_dir = ./{certs_dir}\n"
            f"serial = ./{serial_name}\n"
            f"private_key = ./{key_name}\n"
            f"certificate = ./{pem_name}\n"
            "default_md = sha256\n"
            "policy = policy_any\n"
            "unique_subject = no\n"
            "copy_extensions = none\n"
            "[policy_any]\n"
            "commonName = supplied\n",
            encoding="ascii",
        )
        run("req", "-new", *key_args, "-keyout", key_name, "-out", csr_name, "-subj", f"/CN={cn}")
        run(
            "ca",
            "-batch",
            "-selfsign",
            "-config",
            cnf_name,
            "-in",
            csr_name,
            "-out",
            pem_name,
            "-keyfile",
            key_name,
            "-startdate",
            format_openssl_ca_time(windows.ca_not_before),
            "-enddate",
            format_openssl_ca_time(windows.ca_not_after),
            "-extfile",
            ext_name,
            "-notext",
        )
        pem_path = pki_dir / pem_name
        der = pem_to_der(pem_path.read_text(encoding="ascii"))
        return CertMaterial(
            name=role,
            subject_cn=cn,
            issuer_role=role,
            san="",
            not_before=iso_utc(windows.ca_not_before),
            not_after=iso_utc(windows.ca_not_after),
            cert_path=pem_path,
            key_path=pki_dir / key_name,
            sha256=fp_colon(der),
            sha1=hashlib.sha1(der).hexdigest().upper(),
        )

    def make_leaf(
        name: str,
        issuer_role: str,
        san: str,
        not_before: dt.datetime,
        not_after: dt.datetime,
        subject_cn: str,
    ) -> CertMaterial:
        ext_name = f"leaf_{name}.ext"
        key_name = f"leaf_{name}.key"
        csr_name = f"leaf_{name}.csr"
        pem_name = f"leaf_{name}.pem"
        (pki_dir / ext_name).write_text(
            "basicConstraints=critical,CA:FALSE\n"
            "keyUsage=critical,digitalSignature\n"
            "extendedKeyUsage=serverAuth\n"
            f"subjectAltName={san}\n"
            "subjectKeyIdentifier=hash\n"
            "authorityKeyIdentifier=keyid\n",
            encoding="ascii",
        )
        run("req", "-new", *key_args, "-keyout", key_name, "-out", csr_name, "-subj", f"/CN={subject_cn}")
        run(
            "ca",
            "-batch",
            "-config",
            f"{issuer_role}.cnf",
            "-in",
            csr_name,
            "-out",
            pem_name,
            "-startdate",
            format_openssl_ca_time(not_before),
            "-enddate",
            format_openssl_ca_time(not_after),
            "-extfile",
            ext_name,
            "-notext",
        )
        pem_path = pki_dir / pem_name
        der = pem_to_der(pem_path.read_text(encoding="ascii"))
        return CertMaterial(
            name=name,
            subject_cn=subject_cn,
            issuer_role=issuer_role,
            san=san,
            not_before=iso_utc(not_before),
            not_after=iso_utc(not_after),
            cert_path=pem_path,
            key_path=pki_dir / key_name,
            sha256=fp_colon(der),
            sha1=hashlib.sha1(der).hexdigest().upper(),
        )

    trusted_ca = make_ca("ca_trusted", f"new-caido M3.2 synthetic trusted CA {nonce}")
    unknown_ca = make_ca("ca_unknown", f"new-caido M3.2 synthetic unknown CA {nonce}")

    leaves = {
        "valid": make_leaf(
            "valid",
            "ca_trusted",
            "DNS:localhost,IP:127.0.0.1",
            windows.valid_not_before,
            windows.valid_not_after,
            "localhost",
        ),
        "unknown_ca": make_leaf(
            "unknown_ca",
            "ca_unknown",
            "DNS:localhost,IP:127.0.0.1",
            windows.valid_not_before,
            windows.valid_not_after,
            "localhost",
        ),
        "wrong_hostname": make_leaf(
            "wrong_hostname",
            "ca_trusted",
            f"DNS:{WRONG_HOST_SAN}",
            windows.valid_not_before,
            windows.valid_not_after,
            WRONG_HOST_SAN,
        ),
        "expired": make_leaf(
            "expired",
            "ca_trusted",
            "DNS:localhost,IP:127.0.0.1",
            windows.expired_not_before,
            windows.expired_not_after,
            "localhost",
        ),
    }

    return FixturePki(
        pki_dir=pki_dir,
        windows=windows,
        trusted_ca=trusted_ca,
        unknown_ca=unknown_ca,
        leaves=leaves,
    )


# ---------------------------------------------------------------- owned loopback origins


class LoopbackHttpsOrigin:
    """Single owned loopback (`127.0.0.1`) HTTPS origin recording handshakes and request counts.

    Request paths, headers, and response payloads are validated in memory only
    and never stored in diagnostic events.
    """

    def __init__(
        self,
        scenario: str,
        cert: CertMaterial,
        response_body: bytes,
        expected_path: str | None = None,
        expected_auth_header: str | None = None,
        tls_version: str = "1.3",
    ) -> None:
        self.scenario = scenario
        self.cert = cert
        self.response_body = response_body
        self.expected_path = expected_path
        self.expected_auth_header = expected_auth_header
        self._lock = threading.Lock()
        self._events: list[dict[str, Any]] = []

        min_ver, max_ver = resolve_tls_version(tls_version)
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.minimum_version = min_ver
        if max_ver is not None:
            ctx.maximum_version = max_ver
        if max_ver is None or max_ver == ssl.TLSVersion.TLSv1_3:
            ctx.num_tickets = 0  # prevent resumption; every probe is a full handshake
        ctx.load_cert_chain(str(cert.cert_path), str(cert.key_path))

        origin = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_GET(self) -> None:  # noqa: N802
                ev: dict[str, Any] = {
                    "kind": "request",
                    "method_ok": self.command == "GET",
                }
                if origin.expected_path is not None:
                    ev["path_ok"] = self.path == origin.expected_path
                if origin.expected_auth_header is not None:
                    ev["auth_header_ok"] = self.headers.get("Authorization") == origin.expected_auth_header
                origin._record(ev)

                body = origin.response_body
                self.send_response(200)
                self.send_header("Content-Type", "text/plain; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Cache-Control", "no-store")
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args: Any) -> None:
                pass

        class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
            daemon_threads = True
            allow_reuse_address = False

            def finish_request(self, request: socket.socket, client_address: tuple[str, int]) -> None:
                request.settimeout(10)
                try:
                    tls_sock = ctx.wrap_socket(request, server_side=True)
                except ssl.SSLError as exc:
                    reason = getattr(exc, "reason", None) or type(exc).__name__
                    origin._record({"kind": "handshake_failed", "error": f"SSLError:{reason}"})
                    request.close()
                    return
                except OSError as exc:
                    origin._record({"kind": "handshake_failed", "error": type(exc).__name__})
                    request.close()
                    return

                origin._record({"kind": "handshake_ok", "tls_version": tls_sock.version()})
                try:
                    super().finish_request(tls_sock, client_address)
                finally:
                    try:
                        tls_sock.close()
                    except OSError:
                        pass

            def handle_error(self, request: Any, client_address: Any) -> None:
                pass

        self.port = free_port()
        self._server = Server(("127.0.0.1", self.port), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def _record(self, event: dict[str, Any]) -> None:
        with self._lock:
            self._events.append(event)

    def mark(self) -> int:
        with self._lock:
            return len(self._events)

    def events_since(self, index: int, settle_s: float = 0.05) -> list[dict[str, Any]]:
        deadline = time.monotonic() + max(settle_s, 0.5)
        while True:
            with self._lock:
                snap = [dict(e) for e in self._events[index:]]
            if any(e["kind"] in ("handshake_failed", "request") for e in snap):
                break
            if time.monotonic() >= deadline:
                break
            time.sleep(0.01)
        # Brief settle window so any immediate post-handshake event lands.
        time.sleep(settle_s)
        with self._lock:
            return [dict(e) for e in self._events[index:]]

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)


class OriginMatrix:
    """Context manager running all four owned loopback HTTPS origins."""

    def __init__(
        self,
        pki: FixturePki,
        nonce: str,
        sentinel: str | None = None,
        tls_version: str = "1.3",
    ) -> None:
        self.pki = pki
        self.nonce = nonce
        self.sentinel = sentinel
        self.tls_version = tls_version
        self.origins: dict[str, LoopbackHttpsOrigin] = {}

    def expected_body(self, scenario: str) -> bytes:
        return f"m32-ok:{scenario}:{self.nonce}".encode("ascii")

    def expected_path(self, scenario: str) -> str:
        if self.sentinel is None:
            return f"/m32/{scenario}"
        return f"/m32/probe?case={scenario}&secret={self.sentinel}"

    def expected_auth_header(self) -> str | None:
        if self.sentinel is None:
            return None
        return f"Bearer {self.sentinel}"

    def __enter__(self) -> "OriginMatrix":
        try:
            for name in SCENARIO_NAMES:
                self.origins[name] = LoopbackHttpsOrigin(
                    scenario=name,
                    cert=self.pki.leaves[name],
                    response_body=self.expected_body(name),
                    expected_path=self.expected_path(name) if self.sentinel is not None else None,
                    expected_auth_header=self.expected_auth_header(),
                    tls_version=self.tls_version,
                )
        except Exception:
            self.close()
            raise
        return self

    def close(self) -> None:
        for origin in self.origins.values():
            try:
                origin.close()
            except Exception:
                pass
        self.origins.clear()

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()


# ---------------------------------------------------------------- standard TLS client


class _ExplicitLoopbackHTTPSConnection(http.client.HTTPSConnection):
    """Standard `http.client.HTTPSConnection` pinned to `127.0.0.1:<port>` for TCP
    while preserving explicit `server_hostname` for TLS SNI and hostname validation.

    Avoids OS `/etc/hosts` and IPv6 `::1` DNS resolution ambiguity and never
    consults system or environment proxy variables.
    """

    def __init__(
        self,
        server_hostname: str,
        port: int,
        context: ssl.SSLContext,
        timeout: float = 10.0,
    ) -> None:
        super().__init__(host=server_hostname, port=port, timeout=timeout, context=context)
        self._connect_ip = "127.0.0.1"
        self._sni_host = server_hostname
        self.negotiated_tls_version: str | None = None
        self.peer_cert_der: bytes | None = None

    def connect(self) -> None:
        raw_sock = socket.create_connection((self._connect_ip, self.port), self.timeout)
        try:
            tls_sock = self._context.wrap_socket(raw_sock, server_hostname=self._sni_host)
            self.negotiated_tls_version = tls_sock.version()
            self.peer_cert_der = tls_sock.getpeercert(binary_form=True)
            self.sock = tls_sock
        except Exception:
            try:
                raw_sock.close()
            except OSError:
                pass
            raise


def build_explicit_root_client_context(trusted_ca_pem: Path, tls_version: str = "1.3") -> ssl.SSLContext:
    """Create a strict TLS client context trusting ONLY `trusted_ca_pem` (zero OS roots)."""
    min_ver, max_ver = resolve_tls_version(tls_version)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    ctx.minimum_version = min_ver
    if max_ver is not None:
        ctx.maximum_version = max_ver
    ctx.verify_mode = ssl.CERT_REQUIRED
    ctx.check_hostname = True
    empty_stats = ctx.cert_store_stats()
    if empty_stats != {"x509": 0, "crl": 0, "x509_ca": 0}:
        raise RuntimeError(f"expected empty initial TLS trust store, got {empty_stats}")
    ctx.load_verify_locations(cafile=str(trusted_ca_pem))
    loaded_stats = ctx.cert_store_stats()
    if loaded_stats != {"x509": 1, "crl": 0, "x509_ca": 1}:
        raise RuntimeError(f"expected exactly 1 explicit root CA in client context, got {loaded_stats}")
    return ctx


def probe_origin(
    probe_id: str,
    origin: LoopbackHttpsOrigin,
    server_hostname: str,
    trusted_ca_pem: Path,
    request_path: str,
    auth_header: str | None,
    expected_body: bytes,
    tls_version: str = "1.3",
) -> dict[str, Any]:
    """Execute one explicit-root HTTPS request and return sanitized client + origin evidence."""
    ctx = build_explicit_root_client_context(trusted_ca_pem, tls_version=tls_version)
    mark = origin.mark()
    conn = _ExplicitLoopbackHTTPSConnection(server_hostname, origin.port, context=ctx, timeout=10.0)
    client: dict[str, Any] = {
        "target_host": server_hostname,
        "explicit_root_count": ctx.cert_store_stats()["x509_ca"],
        "verify_mode": "CERT_REQUIRED",
        "check_hostname": True,
    }
    try:
        headers = {"Connection": "close"}
        if auth_header is not None:
            headers["Authorization"] = auth_header
        conn.request("GET", request_path, headers=headers)
        resp = conn.getresponse()
        body = resp.read()
        peer_der = conn.peer_cert_der
        peer_fp = fp_colon(peer_der) if peer_der else None
        client.update(
            {
                "outcome": "accepted",
                "category": "trusted",
                "tls_version": conn.negotiated_tls_version,
                "peer_cert_sha256_matches": peer_fp == origin.cert.sha256,
                "verify_code": None,
                "verify_code_name": None,
                "http_status": resp.status,
                "response_body_bytes": len(body),
                "response_body_matches": body == expected_body,
            }
        )
    except ssl.SSLCertVerificationError as exc:
        code = exc.verify_code
        client.update(
            {
                "outcome": "rejected",
                "category": classify_verify_code(code),
                "tls_version": None,
                "peer_cert_sha256_matches": None,
                "verify_code": code,
                "verify_code_name": VERIFY_CODE_NAMES.get(code, f"X509_V_ERR_{code}"),
                "http_status": None,
                "response_body_bytes": None,
                "response_body_matches": None,
            }
        )
    except (ssl.SSLError, OSError) as exc:
        client.update(
            {
                "outcome": "rejected",
                "category": "transport_error",
                "error_type": type(exc).__name__,
                "tls_version": None,
                "peer_cert_sha256_matches": None,
                "verify_code": None,
                "verify_code_name": None,
                "http_status": None,
                "response_body_bytes": None,
                "response_body_matches": None,
            }
        )
    finally:
        conn.close()

    events = origin.events_since(mark)
    req_events = [e for e in events if e["kind"] == "request"]
    server: dict[str, Any] = {
        "origin_scenario": origin.scenario,
        "handshakes_ok": sum(e["kind"] == "handshake_ok" for e in events),
        "handshakes_failed": [e["error"] for e in events if e["kind"] == "handshake_failed"],
        "requests_received": len(req_events),
    }
    if req_events:
        server["request_checks"] = [
            {k: v for k, v in e.items() if k != "kind"} for e in req_events
        ]

    return {
        "probe_id": probe_id,
        "client": client,
        "server": server,
    }


# ---------------------------------------------------------------- OS store probe & leak audit


def os_store_probe(certs: list[CertMaterial]) -> dict[str, Any]:
    """Read-only verification that synthetic test CAs never enter OS trust stores."""
    system = platform.system()
    if system == "Windows":
        result: dict[str, Any] = {}
        for cert in certs:
            entry: dict[str, str] = {}
            for label, extra in (("CurrentUser\\Root", ["-user"]), ("LocalMachine\\Root", [])):
                r = subprocess.run(
                    ["certutil", *extra, "-store", "Root", cert.sha1],
                    capture_output=True,
                    timeout=15,
                )
                entry[label] = "present" if r.returncode == 0 else "absent"
            result[cert.name] = entry
        return result
    if system == "Darwin":
        result = {}
        for cert in certs:
            r = subprocess.run(
                ["security", "find-certificate", "-a", "-c", cert.subject_cn],
                capture_output=True,
                timeout=15,
            )
            result[cert.name] = {
                "keychains": "present" if r.returncode == 0 and r.stdout.strip() else "absent"
            }
        return result
    return {"note": "Linux: no single OS store to probe; fixture never writes one"}


def audit_no_leaks(serialized_text: str, forbidden_tokens: list[str]) -> list[str]:
    """Verify serialized diagnostics contain no private keys or captured request/response data."""
    leaks: list[str] = []
    checks = [
        ("PRIVATE KEY", "private key PEM marker"),
        ("m32-ok:", "synthetic response body marker"),
        ("Authorization", "request Authorization header name"),
        ("Bearer ", "request Authorization scheme"),
        ("/m32/probe", "captured request path"),
        ("secret=", "captured query parameter"),
    ]
    for marker, desc in checks:
        if marker in serialized_text:
            leaks.append(f"artifact leaked {desc}")
    for idx, token in enumerate(forbidden_tokens):
        if token and token in serialized_text:
            leaks.append(f"artifact leaked ephemeral secret token #{idx}")
    return leaks


# ---------------------------------------------------------------- suite runner


@dataclass(frozen=True)
class ProbeSpec:
    probe_id: str
    origin_scenario: str
    server_hostname: str
    expected_outcome: str
    expected_category: str
    expected_verify_codes: frozenset[int] | None


DEFAULT_PROBE_SPECS: tuple[ProbeSpec, ...] = (
    ProbeSpec("valid_dns", "valid", "localhost", "accepted", "trusted", None),
    ProbeSpec("unknown_ca", "unknown_ca", "localhost", "rejected", "unknown_ca", UNKNOWN_CA_CODES),
    ProbeSpec("wrong_hostname_dns", "wrong_hostname", "localhost", "rejected", "wrong_hostname", frozenset({62})),
    ProbeSpec("expired", "expired", "localhost", "rejected", "expired", EXPIRED_CODES),
    ProbeSpec("valid_ip", "valid", "127.0.0.1", "accepted", "trusted", None),
    ProbeSpec("wrong_hostname_ip", "wrong_hostname", "127.0.0.1", "rejected", "wrong_hostname", frozenset({64})),
)


def evaluate_probe(spec: ProbeSpec, result: dict[str, Any]) -> list[str]:
    """Apply portable assertions distinguishing success and each TLS failure category."""
    errs: list[str] = []
    c = result["client"]
    s = result["server"]
    pid = spec.probe_id

    if c.get("explicit_root_count") != 1:
        errs.append(f"{pid}: expected explicit_root_count=1, got {c.get('explicit_root_count')}")
    if c.get("outcome") != spec.expected_outcome:
        errs.append(f"{pid}: expected outcome={spec.expected_outcome}, got {c.get('outcome')}")
    if c.get("category") != spec.expected_category:
        errs.append(f"{pid}: expected category={spec.expected_category}, got {c.get('category')}")

    if spec.expected_outcome == "accepted":
        if c.get("http_status") != 200:
            errs.append(f"{pid}: expected http_status=200, got {c.get('http_status')}")
        if c.get("peer_cert_sha256_matches") is not True:
            errs.append(f"{pid}: peer certificate SHA-256 did not match expected leaf")
        if c.get("response_body_matches") is not True:
            errs.append(f"{pid}: response body did not match expected synthetic payload")
        if s.get("handshakes_ok") != 1:
            errs.append(f"{pid}: expected server handshakes_ok=1, got {s.get('handshakes_ok')}")
        if s.get("handshakes_failed"):
            errs.append(f"{pid}: unexpected server handshake failures: {s.get('handshakes_failed')}")
        if s.get("requests_received") != 1:
            errs.append(f"{pid}: expected server requests_received=1, got {s.get('requests_received')}")
        checks = s.get("request_checks") or []
        if len(checks) != 1 or not all(checks[0].values()):
            errs.append(f"{pid}: server request_checks did not all pass: {checks}")
    else:
        if spec.expected_verify_codes is not None and c.get("verify_code") not in spec.expected_verify_codes:
            errs.append(
                f"{pid}: verify_code {c.get('verify_code')} not in {sorted(spec.expected_verify_codes)}"
            )
        if c.get("http_status") is not None:
            errs.append(f"{pid}: expected no HTTP status on rejection, got {c.get('http_status')}")
        if s.get("handshakes_ok") != 0:
            errs.append(f"{pid}: expected server handshakes_ok=0, got {s.get('handshakes_ok')}")
        if not s.get("handshakes_failed"):
            errs.append(f"{pid}: expected >=1 failed TLS handshake reaching origin")
        if s.get("requests_received") != 0:
            errs.append(f"{pid}: origin received {s.get('requests_received')} HTTP request(s) despite TLS failure")

    return errs


def run_validation_suite(
    openssl: str,
    reference_date: str | None = None,
    tls_version: str = "1.3",
    keep: bool = False,
    quiet: bool = False,
) -> dict[str, Any]:
    """Run the full 4-category (+ IP-literal) explicit-root TLS validation suite."""
    windows = ValidityWindows.for_reference_date(reference_date)
    work = Path(tempfile.mkdtemp(prefix="m32-tls-validation-"))
    nonce = secrets.token_hex(8)
    sentinel = secrets.token_hex(16)

    record: dict[str, Any] = {
        "fixture": "m3.2-tls-validation",
        "platform": platform.platform(),
        "python": sys.version.split()[0],
        "python_ssl_openssl": ssl.OPENSSL_VERSION,
        "openssl_cli": openssl_version(openssl),
        "tls_version_requested": tls_version,
        "nonce": nonce,
        "probes": [],
        "failures": [],
    }

    def emit(msg: str) -> None:
        if not quiet:
            log(msg)

    try:
        pki = generate_pki(openssl, work / "pki", nonce, windows)
        record["pki"] = pki.to_public_dict()
        record["os_store_before"] = os_store_probe([pki.trusted_ca, pki.unknown_ca])

        emit(
            f"generated ephemeral PKI (ref={windows.reference_date}, tls={tls_version}, "
            f"trusted_ca={pki.trusted_ca.sha256[:17]}...)"
        )

        with OriginMatrix(pki, nonce=nonce, sentinel=sentinel, tls_version=tls_version) as matrix:
            for spec in DEFAULT_PROBE_SPECS:
                origin = matrix.origins[spec.origin_scenario]
                result = probe_origin(
                    probe_id=spec.probe_id,
                    origin=origin,
                    server_hostname=spec.server_hostname,
                    trusted_ca_pem=pki.trusted_ca.cert_path,
                    request_path=matrix.expected_path(spec.origin_scenario),
                    auth_header=matrix.expected_auth_header(),
                    expected_body=matrix.expected_body(spec.origin_scenario),
                    tls_version=tls_version,
                )
                errs = evaluate_probe(spec, result)
                record["probes"].append(result)
                record["failures"].extend(errs)
                c = result["client"]
                s = result["server"]
                emit(
                    f"probe={spec.probe_id} host={spec.server_hostname} outcome={c['outcome']} "
                    f"category={c['category']} verify_code={c['verify_code']} "
                    f"http_status={c['http_status']} server_hs_ok={s['handshakes_ok']} "
                    f"server_hs_fail={len(s['handshakes_failed'])} server_reqs={s['requests_received']} "
                    f"-> {'PASS' if not errs else 'FAIL: ' + '; '.join(errs)}"
                )

        record["os_store_after"] = os_store_probe([pki.trusted_ca, pki.unknown_ca])
        for ca_name, stores in record["os_store_after"].items():
            if isinstance(stores, dict):
                for store_name, state in stores.items():
                    if state == "present":
                        record["failures"].append(f"synthetic CA {ca_name} appeared in OS store {store_name}")

        # Verify distinct failure categories were actually exercised and separated.
        observed_categories = {p["client"]["category"] for p in record["probes"]}
        expected_categories = {"trusted", "unknown_ca", "wrong_hostname", "expired"}
        missing_categories = sorted(expected_categories - observed_categories)
        if missing_categories:
            record["failures"].append(f"missing expected outcome categories: {missing_categories}")

        # Privacy & key-hygiene audit on the serialized JSON record.
        serialized = json.dumps(record, indent=2)
        leaks = audit_no_leaks(serialized, forbidden_tokens=[sentinel])
        record["leak_audit"] = {"passed": not leaks, "findings": leaks}
        record["failures"].extend(leaks)
    except Exception as exc:
        record["failures"].append(f"unhandled {type(exc).__name__}: {sanitize_subprocess_error(str(exc))}")
        if not quiet:
            log(f"ERROR: {sanitize_subprocess_error(traceback.format_exc(), limit=1200)}")
    finally:
        if keep:
            record["ephemeral_dir_retained"] = True
            emit(f"kept ephemeral temp dir (--keep): {work}")
        else:
            shutil.rmtree(work, ignore_errors=True)
            record["ephemeral_dir_retained"] = False

    return record


def serve_manifest_mode(
    openssl: str,
    manifest_path: Path,
    reference_date: str | None = None,
    tls_version: str = "1.3",
) -> int:
    """Serve the 4 owned loopback HTTPS origins and publish a public-only JSON manifest.

    Runs until EOF on stdin or SIGINT/SIGTERM, then removes all ephemeral keys.
    Intended for reuse by the M3.2 product builder when testing upstream TLS validation.
    """
    windows = ValidityWindows.for_reference_date(reference_date)
    work = Path(tempfile.mkdtemp(prefix="m32-tls-serve-"))
    nonce = secrets.token_hex(8)
    stop_event = threading.Event()

    def _handle_stop(signum: int, frame: Any) -> None:
        stop_event.set()

    signal.signal(signal.SIGINT, _handle_stop)
    if hasattr(signal, "SIGTERM"):
        signal.signal(signal.SIGTERM, _handle_stop)

    try:
        pki = generate_pki(openssl, work / "pki", nonce, windows)
        with OriginMatrix(pki, nonce=nonce, sentinel=None, tls_version=tls_version) as matrix:
            manifest = {
                "fixture": "m3.2-tls-validation-origins",
                "nonce": nonce,
                "tls_version": tls_version,
                "trusted_ca_pem_path": str(pki.trusted_ca.cert_path),
                "trusted_ca_sha256": pki.trusted_ca.sha256,
                "validity_windows": windows.to_public_dict(),
                "origins": {
                    name: {
                        "connect_ip": "127.0.0.1",
                        "port": origin.port,
                        "expected_sni": "localhost",
                        "cert_sha256": origin.cert.sha256,
                        "not_before": origin.cert.not_before,
                        "not_after": origin.cert.not_after,
                        "issuer_role": origin.cert.issuer_role,
                        "san": origin.cert.san,
                    }
                    for name, origin in matrix.origins.items()
                },
            }
            text = json.dumps(manifest, indent=2)
            if "PRIVATE KEY" in text or ".key" in text:
                raise RuntimeError("manifest hygiene check failed: key reference detected")
            manifest_path.parent.mkdir(parents=True, exist_ok=True)
            manifest_path.write_text(text + "\n", encoding="utf-8")
            log(f"serving 4 loopback origins; public manifest written to {manifest_path}")

            def _watch_stdin() -> None:
                try:
                    sys.stdin.read()
                except Exception:
                    pass
                stop_event.set()

            threading.Thread(target=_watch_stdin, daemon=True).start()
            while not stop_event.is_set():
                stop_event.wait(0.2)
    finally:
        shutil.rmtree(work, ignore_errors=True)
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--openssl", help="explicit path to openssl CLI")
    ap.add_argument(
        "--reference-date",
        help="deterministic UTC date anchor YYYY-MM-DD (defaults to current UTC date)",
    )
    ap.add_argument(
        "--tls-version",
        choices=("1.3", "1.2", "auto"),
        default="1.3",
        help="TLS protocol version for the fixture origins and client (default: 1.3)",
    )
    ap.add_argument("--json", help="write sanitized JSON evidence record to this path")
    ap.add_argument("--keep", action="store_true", help="keep the ephemeral temp dir for inspection")
    ap.add_argument(
        "--serve-manifest",
        help="serve the 4 owned loopback origins until stdin EOF/SIGINT and write public-only JSON manifest here",
    )
    args = ap.parse_args(argv)

    openssl = find_openssl(args.openssl)
    if args.serve_manifest:
        return serve_manifest_mode(
            openssl=openssl,
            manifest_path=Path(args.serve_manifest),
            reference_date=args.reference_date,
            tls_version=args.tls_version,
        )

    record = run_validation_suite(
        openssl=openssl,
        reference_date=args.reference_date,
        tls_version=args.tls_version,
        keep=args.keep,
    )
    if args.json:
        out_path = Path(args.json)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")

    ok = not record["failures"]
    log("OVERALL: " + ("PASS" if ok else "FAIL — " + "; ".join(record["failures"])))
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
