# Local CA trust setup and removal (M3.1)

The HTTP inspection workbench creates one **per-project** local Certificate Authority (CA) identity. Its private key material is stored only in your operating system's credential facility, while the project database keeps only the public certificate, SHA-256 fingerprint, and an opaque credential reference.

> [!NOTE]
> **M3.1 scope:** This slice manages the local project CA identity, protected private material, public certificate export, fingerprint display, and explicit regeneration. HTTPS interception and on-the-fly leaf certificate issuance are not active yet (scheduled for M3.2).

## Why a disposable Firefox profile

Use **Mozilla Firefox** with a dedicated **disposable profile** on Windows, macOS, and Linux:

- Each Firefox profile maintains its own isolated NSS certificate database (`cert9.db`).
- Importing the exported public CA certificate into a disposable profile keeps your **OS root trust store** and your **personal browser profiles** untouched.
- Deleting the disposable profile directory removes all test browser state completely.
- By contrast, Chrome and Edge on Windows/macOS use the OS root store for locally added roots (and on Linux share `~/.pki/nssdb` across profiles).
- **Windows warning:** Do **not** run `chrome.exe --version` on Windows to check Chrome's version — Chrome launches the personal browser profile instead of printing a version string. Read file version metadata instead.

---

## Step 1: Create and export the project's public CA certificate

1. Open or create a project in `workbench-desktop`.
2. Open the **Local project CA trust** panel using the toolbar `CA: ...` button or **`Ctrl+Shift+T`**.
3. Click **Create local CA**. The panel displays:
   - Status (`Local CA generation #1 is ready. Private key is protected by ...`)
   - Full **SHA-256** fingerprint (`AA:BB:CC:...`)
   - Subject Common Name (`HTTP Inspection Workbench Local CA (<project-prefix> #1)`) and OS key reference
4. Click **Export public cert…** to save the public certificate as a `.crt` (PEM) file.
   - Only the public certificate (`-----BEGIN CERTIFICATE-----`) is exported. Private key material is never exported and never written to the project file, WAL/SHM sidecars, backups, or diagnostic logs.
5. Click **Copy fingerprint** (or keep the Trust panel visible) so you can compare the SHA-256 fingerprint during browser import.

---

## Step 2: Launch a disposable Firefox profile

Create an empty temporary directory and launch Firefox bound strictly to that profile (`-no-remote` prevents attaching to an already running personal Firefox window):

### Windows (PowerShell)

```powershell
$profileDir = Join-Path $env:TEMP "wb-disposable-firefox"
New-Item -ItemType Directory -Force -Path $profileDir | Out-Null
& "C:\Program Files\Mozilla Firefox\firefox.exe" -profile $profileDir -no-remote
```

### macOS (Terminal)

```bash
PROFILE_DIR="$(mktemp -d /tmp/wb-disposable-firefox.XXXXXX)"
/Applications/Firefox.app/Contents/MacOS/firefox -profile "$PROFILE_DIR" -no-remote
```

### Linux (Terminal)

```bash
PROFILE_DIR="$(mktemp -d /tmp/wb-disposable-firefox.XXXXXX)"
firefox -profile "$PROFILE_DIR" -no-remote
```

*(Optional isolation hardening)* To guarantee the disposable profile ignores enterprise/OS root certificates during testing, open `about:config` inside the disposable profile and set `security.enterprise_roots.enabled` to `false`.

---

## Step 3: Import and verify the public CA certificate (all OSes)

In the disposable Firefox window:

1. Open **Settings → Privacy & Security → Certificates → View Certificates…**.
2. Select the **Authorities** tab and click **Import…**.
3. Choose the exported public `.crt` (or `.pem`) file from Step 1.
4. In the trust dialog:
   - Tick **only** **"Trust this CA to identify websites"**. Leave email/other checkboxes unticked.
   - Click **View…** and compare the **SHA-256 Fingerprint** shown by Firefox against the **SHA-256** fingerprint shown in the workbench's Trust panel. They must match byte-for-byte.
5. Click **OK** to save trust into the disposable profile's `cert9.db`.

---

## Step 3b: Inspect one selected local HTTPS host (M3.2)

HTTPS passes through opaquely by default. Only metadata is stored: the authority, timings and byte counts. To inspect your own local development origin:

1. In the toolbar, fill the inspection form while capture is stopped:
   - **Inspect HTTPS host:** the `host:port` the test browser opens, for example `app.example.test:8443`. Only `localhost`, `*.localhost`, `*.test` and loopback IPs are accepted, and the port is required.
   - **Local origin:** the loopback `ip:port` your origin listens on, for example `127.0.0.1:8443`.
   - **Upstream root CA (PEM path):** the public root certificate your origin's certificate chains to. The workbench validates the origin against this file and the host name only. It never uses the OS trust store and never skips validation.
2. Start capture. The indicator reads `Inspecting HTTPS: <host> → <origin> · all other HTTPS passes through`. Every other host still passes through opaquely.
3. In the disposable Firefox profile, set the manual HTTP proxy to the listener address and tick **Also use this proxy for HTTPS**, then open `https://<host>:<port>/`. Firefox must trust the project CA from Step 3. If it does not, it rejects the session, and the `CONNECT` row records `client trust: rejected`.
4. If the origin fails validation against the configured root and host name, the browser receives a `502` that names the category: `unknown_issuer`, `hostname_mismatch`, `expired`, `not_yet_valid`, `invalid_certificate` or `handshake_failed`. The inspected connection is then closed, and no request reaches the origin.

The project CA private key is read from the OS credential store only when capture starts with a selection. It is never written to the project or to diagnostics. Clear the host field to return to pass-through only.

---

## Step 4: Remove / distrust the CA and verify removal (all OSes)

When finished testing, or after regenerating the project CA:

1. In the disposable Firefox window, open **Settings → Privacy & Security → Certificates → View Certificates… → Authorities**.
2. Select your `HTTP Inspection Workbench Local CA (...)` entry.
3. Click **Delete or Distrust…** and confirm.
4. **Verify removal via distrust and rejection (important Firefox behavior):**
   - On current Firefox builds (observed on Firefox 160.0.1), clicking **Delete or Distrust…** may **retain the certificate row in `cert9.db` with website trust cleared**, even across restarts. Do not rely solely on the row disappearing from the list.
   - Confirm removal by clicking **Edit Trust…** (if the row still appears) and verifying **"Trust this CA to identify websites"** is **unchecked**, **and** by reloading a test HTTPS page signed by that CA in a new tab to confirm Firefox returns `SEC_ERROR_UNKNOWN_ISSUER` ("Warning: Potential Security Risk Ahead").
5. Close the disposable Firefox window and delete the temporary profile directory:
   - **Windows:** `Remove-Item -Recurse -Force $profileDir`
   - **macOS / Linux:** `rm -rf "$PROFILE_DIR"`

---

## Regenerating or rebinding a project CA

- **Explicit regeneration:** Click **Regenerate CA…** → **Confirm regenerate (changes fingerprint)** in the Trust panel.
  - Regeneration creates a brand-new keypair and CA certificate, increments the generation number, and changes the SHA-256 fingerprint.
  - Export the new public `.crt`, import it into your disposable Firefox profile, and distrust/remove the previous generation.
  - Regeneration allocates a fresh random OS credential reference and preserves earlier credential references, so copies or snapshots of the project file that still reference the earlier CA remain usable.
- **Copied or restored projects (missing OS private key):**
  - Because OS-protected private keys live outside the project file, opening a copied or restored project on another machine (or after clearing OS credentials) preserves the recorded SHA-256 fingerprint and public certificate while displaying an actionable **rebind needed** alert.
  - Click **Manage trust → Rebind / regenerate CA** to generate a new local CA keypair in the current machine's OS credential store and update your disposable browser profile.

---

## Platform credential stores and failure behavior

| Platform | Credential facility | If unavailable or locked |
| --- | --- | --- |
| **Windows** | Windows Credential Manager (`CRED_TYPE_GENERIC`, `CRED_PERSIST_LOCAL_MACHINE`, DPAPI-protected) | Reports an actionable error; never writes plaintext key material to disk. |
| **macOS** | macOS Keychain Services (generic password under service `workbench.local-ca`) | Unlock the login Keychain and click **Re-check store**; never falls back to plaintext disk storage. |
| **Linux** | Secret Service API over D-Bus (`org.freedesktop.secrets`, e.g., GNOME Keyring or KWallet, DH-encrypted transport) | Start/unlock a Secret Service daemon and click **Re-check store**; never falls back to plaintext disk storage. |

---

## Automated profile-only verification fixture

See [`trial/m3-1-profile-trust/README.md`](../trial/m3-1-profile-trust/README.md) for the disposable Firefox verification harness (`profile_trust_check.py`), which verifies:

1. **Fixture-generated CA end-to-end handshake lifecycle:** untrusted rejection (`SEC_ERROR_UNKNOWN_ISSUER`) → profile-only import → TLS 1.3 acceptance → isolation from a second control profile → persistence across restart → removal/distrust → rejection restored across restart → OS root store untouched.
2. **Product-exported public certificate validation (`--product-cert` / `--product-fingerprint`):** verifies an actual public `.crt` exported by `workbench-desktop` / `workbench-core` contains no private key material, imports cleanly into a disposable Firefox profile, displays the exact matching SHA-256 fingerprint in Firefox, is absent from a second profile and OS root stores, and clears SSL trust on deletion/distrust across restarts.
