# Internal test packages (M4.3)

These packages exist to test installation and the packaged binary. They are
**not releases**:
- They are unsigned and not notarized.
- No open-source license has been selected, and dependency notices are not included.
- Nothing here is published, tagged or uploaded outside the 7-day CI artifacts.

Public distribution, signing and licensing remain maintainer decisions. See
the [implementation plan](../docs/implementation-plan.md) for M4.3.

Use the packages only with disposable projects. Do not point them at real
captures, live credentials or a personal browser profile.

## Formats

| Platform | Archive | Layout after unpacking |
| --- | --- | --- |
| Windows x86_64 (`x86_64-pc-windows-msvc`) | `.zip` | `workbench-desktop-<version>-<commit>-<target>/workbench-desktop.exe` |
| macOS (`aarch64-apple-darwin` on the hosted runner) | `.zip` with an app bundle | `…/Workbench Internal Test.app/Contents/{Info.plist,MacOS/workbench-desktop}` |
| Linux x86_64 (`x86_64-unknown-linux-gnu`) | `.tar.gz` | `…/bin/workbench-desktop` |

Every package also contains:
- `BUILD-INFO.txt`: the commit, target, toolchain, project data format version and binary size.
- `INTERNAL-TEST-PACKAGE.txt`: the notice above.

The archive is accompanied by a `.sha256` file.

## Build

The build runs on the platform it targets, from a checkout with the pinned toolchain. On Windows it runs under Git Bash; Python 3 is required.

```sh
bash packaging/build-package.sh <output-dir>
```

The script does the following:
1. Builds `workbench-desktop` in release mode with `--locked` and symbols stripped.
2. Remaps the checkout and Cargo home paths with `--remap-path-prefix`, then fails if either path still appears in the binary.
3. Stages the minimal layout above.
4. Writes the archive with `packaging/make_archive.py`, which uses the commit time for every entry, sorted entries, cleared owners and normalized modes. The same staged files archived by the same Python and zlib build give byte-identical archives. A different zlib, such as zlib-ng versus stock zlib, compresses differently. `BUILD-INFO.txt` records the archiver's Python and zlib versions.

Byte-for-byte reproducibility of the compiled binary itself has not been verified.

CI runs the same command in the `package` job for each OS and keeps the result as the `internal-test-package-<os>` artifact for 7 days.

## Install, verify and remove

```sh
bash packaging/verify-installed.sh <archive> <results-dir>
```

The script needs only the archive and the platform's own tools: PowerShell `Expand-Archive` on Windows, `ditto` on macOS, `tar` on Linux. It does not need a source checkout, Rust or a build directory. CI's `install` job runs it on a fresh runner that has checked out only `packaging/`.

1. It creates a disposable directory holding a fresh `HOME` (on Windows also `USERPROFILE`, `APPDATA` and `LOCALAPPDATA`), the XDG directories, an empty working directory and a projects directory.
2. It unpacks the archive there and refuses any binary path inside a build tree.
3. It records the package digest, the OS, the architecture, the package file list and the runtime dependencies:
   - Linux: `ldd`, which fails if any library is missing.
   - macOS: `otool -L` and the `codesign` status.
   - Windows: the imported DLLs, read by `packaging/pe_imports.py`, which uses only the standard library.
4. It runs the installed binary through its shipped entry points. Every launch passes `--smoke-trust-memory`, so no OS keychain or credential store entry is created:
   - `--help` and the first painted window (`--smoke-launch`).
   - **Create, reopen and refuse to create over an existing project:** the project ID and format version must match, and the refused project's bytes must be unchanged.
   - **Loopback HTTP/1.1 capture, then a reopen in a new process:** status, body length and paging that reads no body chunks.
   - **Stop during streaming, then a reopen:** the interrupted state, the 4096-byte committed prefix, and no crash recovery.
   - **Project CA:** create, export the public certificate, and regenerate. The certificate must be PEM and contain no private key.
   - **Selected-host HTTPS inspection against owned loopback origins:** project CA, upstream validation, an `unknown_issuer` refusal, and diagnostics free of payloads and keys.
5. It removes the install directory, reinstalls into a second fresh directory, and reopens the capture and interrupt projects. They show the same evidence, so a project does not depend on its install location.
6. It lists anything the runs left in the disposable profile, then deletes the second install.

Results land in `<results-dir>`: `summary.txt` with one line per check, every launch log under `logs/`, `BUILD-INFO.txt`, the package file list, the runtime dependencies and the profile listing.

To remove a manual install, delete the unpacked directory, or the `.app` on macOS. The app writes projects only where you choose. With `--smoke-trust-memory` nothing goes to the OS credential store. A normal launch stores a project CA's private key in the OS credential store under the `workbench.local-ca` namespace. Delete those entries with that platform's credential manager: Windows Credential Manager, macOS Keychain Access, or a Secret Service client on Linux. The stores are listed in [the trust guide](../docs/trust-setup.md#platform-credential-stores-and-failure-behavior), which also covers removing the CA from a browser.

### Linux runtime libraries

The install job adds only runtime packages to a stock Ubuntu 24.04 image: `libxkbcommon0 libxkbcommon-x11-0 libx11-xcb1 libxcb1 libfontconfig1 libfreetype6 libvulkan1 mesa-vulkan-drivers`, plus `xvfb xauth fonts-dejavu-core` for the headless display. X11 is the only enabled window system. Wayland is not built.

## Evidence categories

| Category | Covered here | Not covered here |
| --- | --- | --- |
| Build and launch | Stripped release build on each hosted OS, an archive with a digest, and first painted frame from the installed binary. | Signed or notarized builds, installers, CRT linkage choices. |
| Clean environment | A fresh runner VM, an empty install directory, a fresh `HOME`/XDG profile and working directory, no source tree or build output, Linux runtime packages only, uninstall and reinstall. | A separate new OS user account, Gatekeeper or SmartScreen on a downloaded archive, older or non-hosted OS versions, other architectures. |
| Core workflows | Create and reopen, capture, interruption, project CA, HTTPS selected-host inspection, all against the installed binary. | Backup, restore and export from the packaged window. These have no CLI smoke and are covered by the source test suite. A disposable browser with real trust import (release check 1). |
| Interactive | None. | Keyboard-only use, menus, dialogs and clipboard in the packaged app. |
| Performance | None. | The 100,000-row budgets of the desktop spec (release check 2) with the packaged release binary. |
| Accessibility | None. | Screen reader, HiDPI and keyboard focus checks on the packaged binary. |

These remain for release qualification by the maintainer on real machines, as described in release checks 1–5 of the implementation plan.

## Known limitations

- **Windows:** the executable imports `VCRUNTIME140.dll`. The hosted runner has the Visual C++ runtime, but a clean consumer machine may not. A static CRT or bundled redistributable is undecided. The app also needs Direct3D 11.
- **macOS:**
  - **Unsigned:** the bundle is not signed or notarized. An archive downloaded through a browser is quarantined, and Gatekeeper will block it. CI artifacts are not quarantined.
  - **Placeholder bundle:** the identifier `invalid.workbench.internal-test` and the display name are placeholders until the product is named (see [CONTEXT.md](../CONTEXT.md)).
  - **Architecture:** only the runner's architecture (Apple silicon) is built; there is no universal binary.
- **Linux:** a tarball only, for x86_64 with glibc, matching the build image. There is no distribution package, AppImage, desktop entry or icon, and X11 is required.
- **All platforms:**
  - The version is the workspace placeholder `0.0.0`. Each package is identified by its commit.
  - There is no auto-update. The project data format is recorded in `BUILD-INFO.txt`.
