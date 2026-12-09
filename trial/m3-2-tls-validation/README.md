# M3.2 companion fixture: explicit-root TLS validation

`tls_validation_fixture.py` is a stdlib-only Python 3.10+ fixture (plus the `openssl` CLI). It generates synthetic ephemeral ECDSA P-256 keys and deterministic certificates in a temporary directory, serves four owned loopback (`127.0.0.1`) HTTPS origins, and verifies that a standard TLS client (`ssl.SSLContext(PROTOCOL_TLS_CLIENT)` + `http.client.HTTPSConnection`) validates them against **only** the explicit synthetic test root CA — with no changes to personal browser profiles or OS trust stores.

This is a **fixture qualification harness** designed for reuse by the subsequent M3.2 product builder; it makes no product code edits.

## Run

```sh
# Direct qualification run (TLS 1.3 default; supports --tls-version 1.2|1.3|auto)
python -I trial/m3-2-tls-validation/tls_validation_fixture.py [--reference-date YYYY-MM-DD] [--tls-version 1.3] [--json out.json] [--openssl PATH] [--keep]

# Unit and end-to-end self-tests (TLS 1.3, TLS 1.2, classifier, leak audit, --serve-manifest reuse)
python -I -W error::ResourceWarning -m unittest discover -s trial/m3-2-tls-validation -v

# Reusable origin-matrix server mode for external/Rust product tests (publishes public-only JSON manifest; stops on stdin EOF or SIGINT)
python -I trial/m3-2-tls-validation/tls_validation_fixture.py --serve-manifest /tmp/m32-origins.json
```

All generated keys and temporary directories are deleted automatically on exit unless `--keep` is explicitly passed.

## Deterministic validity windows

All certificates use explicit UTC boundaries via portable `openssl ca -batch -startdate/-enddate` (running with `cwd=pki_dir` and `dir = .` so paths work across OpenSSL 1.1.1, 3.x, 4.x, LibreSSL, and Windows MSYS2/MinGW):

| Certificate | `notBefore` (UTC) | `notAfter` (UTC) | Purpose |
| --- | --- | --- | --- |
| `ca_trusted`, `ca_unknown` | `2020-01-01T00:00:00Z` | `<ref_date> + 365d 00:00:00Z` | Strictly encompasses both the 2020 expired leaf and current valid leaves so no verifier rejects on CA-vs-leaf window mismatch. |
| `valid`, `unknown_ca`, `wrong_hostname` leaves | `<ref_date> - 1d 00:00:00Z` | `<ref_date> + 7d 00:00:00Z` | Short 8-day validity compatible with strict client/browser leaf lifetime caps, anchored to UTC midnight for determinism. |
| `expired` leaf | `2020-01-01T00:00:00Z` | `2020-01-02T00:00:00Z` | Fixed historical window; always expired without sleeping or clock manipulation. |

## Scenarios and portable assertions

Each probe builds a fresh `ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)` without calling `load_default_certs()`, asserts `cert_store_stats() == {'x509': 0, 'crl': 0, 'x509_ca': 0}` before loading `ca_trusted.pem` and `{'x509': 1, 'crl': 0, 'x509_ca': 1}` after, sets `CERT_REQUIRED` + `check_hostname=True`, and connects TCP directly to `127.0.0.1:<port>` while sending explicit TLS SNI (`localhost` or `127.0.0.1`) so OS `/etc/hosts` or IPv6 `::1` DNS ordering cannot interfere.

| Category | Origin cert profile | Standard TLS client (`ssl` / OpenSSL) | Product equivalent (`rustls` / Firefox NSS) | Portable origin-server assertion |
| --- | --- | --- | --- | --- |
| `trusted` | `ca_trusted`, SAN `DNS:localhost,IP:127.0.0.1`, valid window | `accepted`, `HTTP 200`, `peer_cert_sha256_matches == true`, `response_body_matches == true` | `Ok` / `navigate == "ok"` | `handshakes_ok == 1`, `handshakes_failed == []`, `requests_received == 1`, in-memory request checks pass |
| `unknown_ca` | `ca_unknown`, SAN `DNS:localhost,IP:127.0.0.1`, valid window | `rejected`, `SSLCertVerificationError`, `verify_code in {18, 19, 20, 21, 27}` (observed `20`: `X509_V_ERR_UNABLE_TO_GET_ISSUER_CERT_LOCALLY`), `http_status == null` | `CertificateError::UnknownIssuer` / `SEC_ERROR_UNKNOWN_ISSUER` | `handshakes_ok == 0`, `len(handshakes_failed) >= 1`, `requests_received == 0` |
| `wrong_hostname` | `ca_trusted`, SAN `DNS:wrong-host.invalid`, valid window | `rejected`, `SSLCertVerificationError`, `verify_code in {62, 64}` (`62` for DNS `localhost`, `64` for IP `127.0.0.1`), `http_status == null` | `CertificateError::NotValidForName*` / `SSL_ERROR_BAD_CERT_DOMAIN` | `handshakes_ok == 0`, `len(handshakes_failed) >= 1`, `requests_received == 0` |
| `expired` | `ca_trusted`, SAN `DNS:localhost,IP:127.0.0.1`, `2020-01-01..02` | `rejected`, `SSLCertVerificationError`, `verify_code == 10` (`X509_V_ERR_CERT_HAS_EXPIRED`), `http_status == null` | `CertificateError::Expired*` / `SEC_ERROR_EXPIRED_CERTIFICATE` | `handshakes_ok == 0`, `len(handshakes_failed) >= 1`, `requests_received == 0` |

### Key portability findings

1. **Distinguish failure categories by stable numeric codes / typed errors, not localized text:** OpenSSL `X509_V_ERR_*` integer codes (`10`, `{18,19,20,21,27}`, `{62,64}`) cleanly separate `expired`, `unknown_ca`, and `wrong_hostname` (both DNS and IP literals) across OpenSSL 1.1.1 / 3.x / LibreSSL without matching English message prose. In `workbench-core`, map `rustls::CertificateError` variants to the same four-value taxonomy.
2. **Do not assert a single server-side TLS alert string on loopback:** On Windows loopback, a client closing its socket immediately after aborting the handshake can race a TCP `RST` (`ConnectionResetError`) ahead of the server's read of the TLS alert (observed on `wrong_hostname_ip` in `evidence/windows-python-openssl-run.json`). Assert `handshakes_ok == 0`, `len(handshakes_failed) >= 1`, and `requests_received == 0` as the portable server-side contract, and record any observed TLS alert (`TLSV1_ALERT_UNKNOWN_CA`, `SSLV3_ALERT_BAD_CERTIFICATE`, `SSLV3_ALERT_CERTIFICATE_EXPIRED`) as supporting diagnostic detail only.
3. **Capture TLS peer certificate metadata before reading an HTTP `Connection: close` body:** Python's `http.client.HTTPResponse.read()` closes and clears `conn.sock` upon reaching EOF on `Connection: close`. Capturing `tls_sock.version()` and `tls_sock.getpeercert(binary_form=True)` immediately inside `connect()` avoids losing peer cert inspection data.

## Privacy and key hygiene

- Generated private keys live only inside an ephemeral temp directory and are removed in `finally`. Neither `--json` evidence nor `--serve-manifest` includes private key bytes or `.key` paths.
- Probes send a per-run synthetic request sentinel in both the query string and `Authorization: Bearer ...` header and receive a synthetic response body; both are validated in memory as booleans (`path_ok`, `auth_header_ok`, `response_body_matches`) and **never** logged or written to JSON.
- `audit_no_leaks()` scans the serialized JSON record before exit and fails the run if any sentinel, body marker, request path, `Authorization` header, or `PRIVATE KEY` block appears.
- On Windows (`certutil [-user] -store Root`) and macOS (`security find-certificate`), read-only OS root store probes before and after confirm neither synthetic CA enters system trust.

## Verification gaps (fixture qualification scope)

- Qualified on Windows 11 (`Python 3.13.15` / `OpenSSL 3.5.7` client, `OpenSSL 3.5.6` CLI) only; Linux and macOS execution of this fixture is not yet run here.
- Qualifies the reusable origin/client fixture only — does **not** verify M3.2 product code (`workbench-core` `rustls` upstream validator, HTTP `CONNECT` inspection vs pass-through tunnel behavior, on-the-fly leaf issuance under the M3.1 project CA, SQLite exchange/tunnel metadata persistence, or browser-through-proxy end-to-end capture).
- Does not cover non-expired `not_yet_valid` certificates, intermediate CA chains, or certificate revocation (CRL/OCSP), which are outside the M3.2 four-case matrix.
