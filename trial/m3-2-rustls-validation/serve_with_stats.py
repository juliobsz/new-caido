#!/usr/bin/env python3
"""Stats-exposing wrapper around the qualified M3.2 loopback origin fixture.

Reuses `../m3-2-tls-validation/tls_validation_fixture.py` (commit 7b9e2cc) unchanged:
same ephemeral PKI, same four owned `127.0.0.1` HTTPS origins, same validity windows.
The only addition is a line protocol on stdin/stdout so an external (Rust) client can
read per-origin server-side counters (handshakes ok/failed, HTTP requests received):

  stdout line 1: {"ready": true, "manifest": {...public-only...}}
  stdin  "stats" -> stdout {"stats": {origin: {"handshakes_ok", "handshakes_failed", "requests_received"}}}
  stdin  "quit" or EOF -> origins shut down, ephemeral keys removed, exit 0

Nothing secret is ever written: no private keys, key paths, request paths, headers or bodies.
"""

from __future__ import annotations

import json
from pathlib import Path
import secrets
import shutil
import sys
import tempfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "m3-2-tls-validation"))

import tls_validation_fixture as fx  # noqa: E402


def counters(matrix: "fx.OriginMatrix") -> dict[str, dict[str, int]]:
    out: dict[str, dict[str, int]] = {}
    for name, origin in matrix.origins.items():
        with origin._lock:  # fixture-internal event log; read-only access
            events = [e["kind"] for e in origin._events]
        out[name] = {
            "handshakes_ok": events.count("handshake_ok"),
            "handshakes_failed": events.count("handshake_failed"),
            "requests_received": events.count("request"),
        }
    return out


def emit(obj: dict) -> None:
    text = json.dumps(obj, separators=(",", ":"))
    if "PRIVATE KEY" in text or ".key" in text:
        raise RuntimeError("hygiene check failed: key material reference in output")
    sys.stdout.write(text + "\n")
    sys.stdout.flush()


def main() -> int:
    tls_version = sys.argv[1] if len(sys.argv) > 1 else "1.3"
    openssl = fx.find_openssl(None)
    windows = fx.ValidityWindows.for_reference_date(None)
    work = Path(tempfile.mkdtemp(prefix="m32-rustls-serve-"))
    nonce = secrets.token_hex(8)
    try:
        pki = fx.generate_pki(openssl, work / "pki", nonce, windows)
        with fx.OriginMatrix(pki, nonce=nonce, sentinel=None, tls_version=tls_version) as matrix:
            emit(
                {
                    "ready": True,
                    "manifest": {
                        "fixture": "m3.2-tls-validation-origins",
                        "fixture_wrapper": "m3.2-rustls-validation/serve_with_stats.py",
                        "tls_version": tls_version,
                        "nonce": nonce,
                        "trusted_ca_pem_path": str(pki.trusted_ca.cert_path),
                        "trusted_ca_sha256": pki.trusted_ca.sha256,
                        "validity_windows": windows.to_public_dict(),
                        "origins": {
                            name: {
                                "connect_ip": "127.0.0.1",
                                "port": origin.port,
                                "cert_sha256": origin.cert.sha256,
                                "issuer_role": origin.cert.issuer_role,
                                "san": origin.cert.san,
                                "expected_body": matrix.expected_body(name).decode("ascii"),
                                "expected_path": matrix.expected_path(name),
                            }
                            for name, origin in matrix.origins.items()
                        },
                    },
                }
            )
            for line in sys.stdin:
                cmd = line.strip()
                if cmd == "stats":
                    emit({"stats": counters(matrix)})
                elif cmd == "quit":
                    break
                else:
                    emit({"error": "unknown command"})
    finally:
        shutil.rmtree(work, ignore_errors=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
