# M3.1 preflight: profile-only CA trust

`profile_trust_check.py` is a stdlib-only Python check. It proves that a synthetic local CA can be trusted in **one disposable Firefox profile only**, and that removing it restores rejection. It needs no product code, proxy, interception, OS trust store or personal profile, and it never bypasses certificate validation.

## Run

```sh
python -I trial/m3-1-profile-trust/profile_trust_check.py [--product-cert ca.crt] [--product-fingerprint AA:BB:...] [--json out.json] [--headed] [--keep] [--firefox PATH] [--openssl PATH]
```

When `--product-cert` is passed, the script runs a separate `product_cert_validation` phase after the fixture-generated CA handshake checks (P1–P6). It verifies that the actual product-exported public PEM contains no private key markers, matches `--product-fingerprint`, imports cleanly into a disposable Firefox profile with matching SHA-256 fingerprint, stays isolated from a second control profile and OS root stores, persists across restart, and clears SSL trust on deletion/distrust across restart — without requiring any product leaf-signing hook or private-key export.

The script exits with 0 only when every expectation below holds. It deletes its temporary directory (synthetic keys and both profiles) unless you pass `--keep`.

## What it does

1. Uses `openssl` to generate a P-256 test CA (`CN=new-caido M3.1 synthetic test CA <nonce>`, valid for 2 days) and a leaf certificate for `IP:127.0.0.1` and `DNS:localhost`.
2. Serves `https://127.0.0.1:<free port>/m31/<phase>` from Python `ssl` with these settings:
   - TLS 1.3 only, with `num_tickets=0` (no resumption)
   - `Connection: close` and `no-store`
   - a body that contains `<nonce>:<phase>`

   The fixture records every handshake and request, so each phase is shown to be a fresh full handshake.
3. Starts Firefox with a new temporary profile: `-profile <tmp> -no-remote -new-instance -marionette -headless`. Firefox runs with `acceptInsecureCerts=false` and adds no exceptions. `user.js` sets only these prefs:
   - Marionette port
   - `network.proxy.type=0`
   - `security.enterprise_roots.enabled=false`
   - first-run and telemetry noise suppression
4. Runs these phases:

| Phase | Action | Expected and observed |
| --- | --- | --- |
| P1 | Load the page with the profile untrusted | `insecure certificate`, `SEC_ERROR_UNKNOWN_ISSUER`. The server logs `TLSV1_ALERT_UNKNOWN_CA` and receives 0 HTTP requests. |
| trust | `nsIX509CertDB.addCertFromBase64(ca, "C,,")` in profile A. This is the same database action as Settings → Certificates → Authorities → Import → "Trust this CA to identify websites". | `isCertTrusted(SSL)=true` |
| P2 | Load the page in profile A | Navigation ok, with the page token `<nonce>:p2-trusted` and title `M3.1 fixture <nonce>`. The browser's `securityUI.secInfo` reports `serverCert` = leaf SHA-256 and `succeededCertChain` = [leaf, test CA]. The server logs 1 handshake and exactly `/m31/p2-trusted`. |
| P3 | Load the page in a second fresh profile B while A still trusts the CA | Rejected with `SEC_ERROR_UNKNOWN_ISSUER`, so the trust is not global. |
| P4 | Restart A and reload | Accepted with the same fingerprint checks, so the trust persisted in A's `cert9.db`. |
| remove | `nsIX509CertDB.deleteCertificate(ca)`. This is the same action as Authorities → "Delete or Distrust…". | `isCertTrusted(SSL)=false` |
| P5 | Reload in A | Rejected with `SEC_ERROR_UNKNOWN_ISSUER`, and the server receives 0 requests. |
| P6 | Restart A and reload | Rejected, so the removal persisted. |

On Windows, the script runs a read-only `certutil [-user] -store Root <sha1>` before and after the run. Both `CurrentUser\Root` and `LocalMachine\Root` report the CA as absent. On macOS it runs `security find-certificate -c <CN>` instead.

## Prerequisites and platform notes

- Python 3.10+ and the `openssl` CLI. On Windows, Git for Windows ships one.
- Firefox. Profile-only trust works because each Firefox profile has its own NSS `cert9.db` on Windows, macOS and Linux.
- **Firefox ≥ ~138:** chrome-context Marionette scripts need `MOZ_REMOTE_ALLOW_SYSTEM_ACCESS=1`. The script sets it only in the child's environment. This is an automation prerequisite. A human uses the Settings UI instead.
- `security.enterprise_roots.enabled=false` keeps OS-store roots out of the result. Firefox on Windows/macOS can import enterprise roots automatically.
- **Removal leaves an untrusted entry:** after "Delete or Distrust", the CA can still be listed in `cert9.db` with its trust cleared, even after a restart (observed in P5/P6). Removal docs should tell users to confirm the trust checkbox is gone, or that the entry is absent, and should not promise the entry disappears.
- **Chrome/Edge:** on Windows and macOS, Chrome uses the OS store for locally added roots. Chrome ≥ ~131 has its own certificate manager for custom roots, but it was not evaluated here (installed Chrome is 126). On Linux, Chrome uses the per-user `~/.pki/nssdb`, not a per-profile store. So the profile-only test browser is Firefox.
- Do not run `chrome --version` on Windows to read the version. It starts the browser with the default profile. Read the file version metadata instead.

## Manual equivalent (for the M3.1 user docs)

1. Run `firefox -profile <empty dir> -no-remote`.
2. Visit the endpoint. You should see "Warning: Potential Security Risk Ahead" with `SEC_ERROR_UNKNOWN_ISSUER`. Do not add an exception.
3. Go to Settings → Privacy & Security → Certificates → View Certificates → Authorities → Import. Choose the exported CA `.pem` or `.crt`, tick only "Trust this CA to identify websites", and confirm that the fingerprint matches the one the app shows.
4. Reload in a new tab. The page loads, and the padlock → Connection secure → More information shows the chain under the test CA.
5. To remove the CA, go to Authorities, select the CA, click "Delete or Distrust…", and reload. The `SEC_ERROR_UNKNOWN_ISSUER` error returns.
6. Delete the profile directory.
