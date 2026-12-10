#!/usr/bin/env python3
"""Self-tests for the M3.2 reusable TLS validation fixture."""

from __future__ import annotations

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import tls_validation_fixture as fx


class TestValidityWindowsAndClassifier(unittest.TestCase):
    def test_deterministic_validity_windows(self) -> None:
        w = fx.ValidityWindows.for_reference_date("2026-12-09")
        pub = w.to_public_dict()
        self.assertEqual(pub["reference_date"], "2026-12-09")
        self.assertEqual(pub["ca"]["not_before"], "2020-01-01T00:00:00Z")
        self.assertEqual(pub["ca"]["not_after"], "2027-12-09T00:00:00Z")
        self.assertEqual(pub["valid_leaf"]["not_before"], "2026-12-08T00:00:00Z")
        self.assertEqual(pub["valid_leaf"]["not_after"], "2026-12-16T00:00:00Z")
        self.assertEqual(pub["expired_leaf"]["not_before"], "2020-01-01T00:00:00Z")
        self.assertEqual(pub["expired_leaf"]["not_after"], "2020-01-02T00:00:00Z")
        self.assertEqual(fx.format_openssl_ca_time(w.expired_not_before), "200101000000Z")
        self.assertEqual(fx.format_openssl_ca_time(w.valid_not_before), "261208000000Z")

    def test_classify_verify_code_distinct_categories(self) -> None:
        for code in (18, 19, 20, 21, 27):
            self.assertEqual(fx.classify_verify_code(code), "unknown_ca")
        for code in (62, 64):
            self.assertEqual(fx.classify_verify_code(code), "wrong_hostname")
        self.assertEqual(fx.classify_verify_code(10), "expired")
        self.assertEqual(fx.classify_verify_code(999), "other_tls_error")
        self.assertEqual(fx.classify_verify_code(None), "other_tls_error")

    def test_audit_no_leaks_detects_secrets_and_keys(self) -> None:
        clean = json.dumps({"outcome": "accepted", "category": "trusted", "http_status": 200})
        self.assertEqual(fx.audit_no_leaks(clean, ["deadbeef1234"]), [])

        leaked_secret = json.dumps({"note": "seen deadbeef1234"})
        self.assertTrue(fx.audit_no_leaks(leaked_secret, ["deadbeef1234"]))

        leaked_key = "-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----"
        self.assertTrue(fx.audit_no_leaks(leaked_key, []))

        leaked_body = json.dumps({"body": "m32-ok:valid:abc"})
        self.assertTrue(fx.audit_no_leaks(leaked_body, []))

        leaked_path = json.dumps({"path": "/m32/probe?case=valid&secret=x"})
        self.assertTrue(fx.audit_no_leaks(leaked_path, []))


class TestEndToEndFixture(unittest.TestCase):
    def setUp(self) -> None:
        self.openssl = fx.find_openssl()

    def test_suite_passes_tls13(self) -> None:
        rec = fx.run_validation_suite(openssl=self.openssl, tls_version="1.3", quiet=True)
        self.assertEqual(rec["failures"], [], f"TLS 1.3 failures: {rec['failures']}")
        self.assertTrue(rec["leak_audit"]["passed"])
        self.assertFalse(rec["ephemeral_dir_retained"])
        by_id = {p["probe_id"]: p for p in rec["probes"]}
        self.assertEqual(by_id["valid_dns"]["client"]["category"], "trusted")
        self.assertEqual(by_id["valid_dns"]["server"]["requests_received"], 1)
        self.assertEqual(by_id["unknown_ca"]["client"]["category"], "unknown_ca")
        self.assertEqual(by_id["unknown_ca"]["server"]["requests_received"], 0)
        self.assertEqual(by_id["wrong_hostname_dns"]["client"]["category"], "wrong_hostname")
        self.assertEqual(by_id["wrong_hostname_dns"]["server"]["requests_received"], 0)
        self.assertEqual(by_id["expired"]["client"]["category"], "expired")
        self.assertEqual(by_id["expired"]["server"]["requests_received"], 0)
        self.assertEqual(by_id["valid_ip"]["client"]["category"], "trusted")
        self.assertEqual(by_id["valid_ip"]["server"]["requests_received"], 1)
        self.assertEqual(by_id["wrong_hostname_ip"]["client"]["category"], "wrong_hostname")
        self.assertEqual(by_id["wrong_hostname_ip"]["server"]["requests_received"], 0)

    def test_suite_passes_tls12(self) -> None:
        rec = fx.run_validation_suite(openssl=self.openssl, tls_version="1.2", quiet=True)
        self.assertEqual(rec["failures"], [], f"TLS 1.2 failures: {rec['failures']}")
        self.assertTrue(rec["leak_audit"]["passed"])

    def test_serve_manifest_reuse_and_cleanup(self) -> None:
        script = Path(__file__).resolve().parent / "tls_validation_fixture.py"
        python_exe = (
            sys.executable
            if Path(sys.executable).is_file()
            else (shutil.which("python") or shutil.which("python3") or sys.executable)
        )
        with tempfile.TemporaryDirectory(prefix="m32-manifest-test-") as td:
            manifest_path = Path(td) / "origins.json"
            proc = subprocess.Popen(
                [python_exe, "-I", str(script), "--serve-manifest", str(manifest_path)],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                deadline = time.monotonic() + 15.0
                while not manifest_path.exists():
                    if proc.poll() is not None:
                        _, err = proc.communicate(timeout=5)
                        self.fail(f"--serve-manifest exited early ({proc.returncode}): {err}")
                    if time.monotonic() > deadline:
                        self.fail("timed out waiting for --serve-manifest JSON")
                    time.sleep(0.05)

                raw = manifest_path.read_text(encoding="utf-8")
                self.assertNotIn("PRIVATE KEY", raw)
                self.assertNotIn(".key", raw)
                manifest = json.loads(raw)
                ca_pem = Path(manifest["trusted_ca_pem_path"])
                self.assertTrue(ca_pem.is_file())
                self.assertNotIn("PRIVATE KEY", ca_pem.read_text(encoding="ascii"))
                self.assertEqual(set(manifest["origins"].keys()), set(fx.SCENARIO_NAMES))

                # Connect a fresh explicit-root client to the served valid and expired origins.
                ctx = fx.build_explicit_root_client_context(ca_pem, tls_version="1.3")
                valid_port = manifest["origins"]["valid"]["port"]
                conn = fx._ExplicitLoopbackHTTPSConnection("localhost", valid_port, context=ctx, timeout=5.0)
                try:
                    conn.request("GET", "/m32/valid", headers={"Connection": "close"})
                    resp = conn.getresponse()
                    self.assertEqual(resp.status, 200)
                    _ = resp.read()
                finally:
                    conn.close()

                expired_port = manifest["origins"]["expired"]["port"]
                conn2 = fx._ExplicitLoopbackHTTPSConnection("localhost", expired_port, context=ctx, timeout=5.0)
                try:
                    with self.assertRaises(fx.ssl.SSLCertVerificationError) as cm:
                        conn2.request("GET", "/m32/expired", headers={"Connection": "close"})
                    self.assertEqual(fx.classify_verify_code(cm.exception.verify_code), "expired")
                finally:
                    conn2.close()
            finally:
                if proc.stdin:
                    proc.stdin.close()
                proc.wait(timeout=10)
                if proc.stdout:
                    proc.stdout.close()
                if proc.stderr:
                    proc.stderr.close()
            self.assertEqual(proc.returncode, 0)
            # Ephemeral PKI temp directory must be removed on exit.
            self.assertFalse(ca_pem.exists())


if __name__ == "__main__":
    unittest.main()
