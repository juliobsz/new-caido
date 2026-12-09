# M3.2 trial: rustls explicit-root HTTPS validation evidence

Trial-only, local-only acceptance evidence for M3.2 ordinary HTTPS client-side certificate validation. It is a standalone Cargo package (own `[workspace]`), not a product workspace member. It makes no product code edits.

- **Origins:** the qualified loopback PKI/origin fixture in [`../m3-2-tls-validation`](../m3-2-tls-validation) (commit `7b9e2cc`), reused unchanged. [`serve_with_stats.py`](serve_with_stats.py) imports it and adds a stdin/stdout line protocol that exposes per-origin server counters: `handshakes_ok`, `handshakes_failed` and `requests_received`. The upstream `--serve-manifest` mode does not expose these counters.
- **Client:** [`src/lib.rs`](src/lib.rs) is a small reusable rustls HTTP/1.1 client. It uses the same rustls version and features as PR #13 (`=0.23.48`, `ring` + `std` + `tls12`). The lockfile pins `rustls-webpki 0.103.17`, `rustls-pki-types 1.16.0` and `ring 0.17.14`. The client trusts only a `RootCertStore` built from the fixture's `ca_trusted.pem` and asserts that the store contains exactly one certificate. It uses no native or web roots, no custom `ServerCertVerifier`, no `dangerous()` configuration and no interception. Validation runs entirely through rustls's default `WebPkiServerVerifier`.
- **Test:** [`tests/fixture_matrix.rs`](tests/fixture_matrix.rs).

## Run

```sh
# requires Python 3.10+ and the openssl CLI on PATH; Rust 1.100.1
cd trial/m3-2-rustls-validation
M32_PYTHON=python M32_EVIDENCE_DIR=evidence cargo test --locked -- --test-threads=1
```

## Matrix (each run for TLS 1.3 and TLS 1.2)

| Case | Origin | ServerName | Expected typed result | Category |
| --- | --- | --- | --- | --- |
| `correct_dns` | `valid` | `DnsName("localhost")` | `Ok`, HTTP 200, body and presented-leaf SHA-256 match, negotiated protocol matches | `trusted` |
| `correct_ip` | `valid` | `IpAddress(127.0.0.1)` | same as above | `trusted` |
| `wrong_dns` | `wrong_hostname` | `DnsName("localhost")` | `Error::InvalidCertificate(CertificateError::NotValidForNameContext{..})` | `wrong_name` |
| `wrong_ip` | `wrong_hostname` | `IpAddress(127.0.0.1)` | `Error::InvalidCertificate(CertificateError::NotValidForNameContext{..})` | `wrong_name` |
| `unknown_issuer` | `unknown_ca` | `DnsName("localhost")` | `Error::InvalidCertificate(CertificateError::UnknownIssuer)` | `unknown_issuer` |
| `expired` | `expired` | `DnsName("localhost")` | `Error::InvalidCertificate(CertificateError::ExpiredContext{..})` | `expired` |
| `control_empty_roots` | `valid` | `DnsName("localhost")` | `UnknownIssuer`, which shows that no implicit roots are present | `unknown_issuer` |

Every rejected case asserts all of the following:

- The client handed 0 HTTP bytes to TLS. The request is queued only after the handshake completes.
- The origin recorded `handshakes_ok == 0`, `handshakes_failed >= 1` and `requests_received == 0`, read from the fixture's own event log.
- `Display` and the category string contain none of these tokens: target names or IPs, `wrong-host`, ports, the run nonce, request paths, the CA file path or certificate fingerprints.

Every accepted case asserts exactly one origin handshake and exactly one HTTP request.

**Bounds:**

| What | Limit |
| --- | --- |
| Socket connect | 3 s |
| Socket read/write | 3 s each |
| Overall per probe | 8 s; each probe must finish in under 5 s |
| Wait for server counters to settle | 3 s |
| Fixture readiness | 90 s |
| Fixture shutdown (`quit`, then kill) | 10 s |

`silent_origin_times_out_within_bound` checks the timeout path against an owned TCP listener that accepts but never speaks TLS. It expects `Category::Timeout` in under 1.5 s with a 500 ms I/O bound.

## Evidence

The evidence was recorded on Windows 11 with Rust 1.100.1, Python 3.14 and the OpenSSL 3.5.6 CLI:

- [`evidence/windows-rustls-run.log`](evidence/windows-rustls-run.log): 3 of 3 tests passed. Three additional repeat runs also passed.
- [`evidence/rustls-run-tls13.json`](evidence/rustls-run-tls13.json) and [`evidence/rustls-run-tls12.json`](evidence/rustls-run-tls12.json): sanitized per-case records. They contain no nonce, CA path or key material.

## Findings for the M3.2 builder

1. With rustls 0.23.48 and webpki 0.103.17, the *context* variants are the ones observed: `NotValidForNameContext` and `ExpiredContext`, not `NotValidForName` and `Expired`. Match both forms when mapping errors into the product taxonomy.
2. **Do not log raw `rustls::Error`.** Its `Debug` output for `NotValidForNameContext` contains the expected name and the presented SANs (`raw_debug_contains_target_name: true`). Log only the fixed category.
3. Wrong-IP and wrong-DNS rejections produce the same typed variant. An IP `ServerName` is matched against IP SANs only.
4. `rustls::crypto::ring::default_provider` is deprecated in 0.23.48 because it lacks post-quantum key exchange. PR #13 and this trial both use `#[allow(deprecated)]`. The product should decide whether to keep `ring` or move to `aws-lc-rs` for the provider.

## Limits

- Evidence covers Windows only. Linux and macOS have not been run.
- This is a client-side validator trial. It does not cover the product's upstream connector, CONNECT handling, proxy relay or persistence.
- It does not cover not-yet-valid certificates, intermediate chains, revocation or ALPN/HTTP/2.
- The wrapper reads the fixture's private `_events` and `_lock` in read-only mode. If the fixture changes those internals, update the wrapper.
