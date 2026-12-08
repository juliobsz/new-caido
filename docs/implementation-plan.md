# Desktop implementation plan

The first release lets a developer record an HTTP or HTTPS session from their own configured browser, find an exchange while traffic continues arriving, inspect its contents, and reopen the project with the same evidence. The desktop application runs locally as one process. This is a proposed release boundary within the larger [feature inventory](features.md).

## Decisions and specifications

| Decision | Governing specification |
| --- | --- |
| [Desktop process and Rust workspace](adr/0001-desktop-first.md) | [Desktop behavior and performance](specs/desktop.md) |
| [Local project storage](adr/0002-local-projects.md) | [Project format, queries and recovery](specs/projects.md) |
| [Capture fidelity and revisions](adr/0003-message-representation.md) | [Capture lifecycle and network support](specs/capture.md) |
| [Extension boundary](adr/0004-extension-boundary.md) | [Later product increments](specs/expansion.md) |

The [scope map](scope.md) assigns every supplied feature to a release or a later product decision. The [MVP PR automation](pr-automation.md) defines builder dispatch, Grok's PR trigger, independent model review, automated fixes and automatic merge after required checks pass. Julio can request manual merge for an individual PR.

## First release, in merge order

Each row is a proposed PR with a user-observable or independently testable result. Split a row if its acceptance evidence can be reviewed independently. Milestones express dependency order, not calendar estimates.

| Slice | Depends on | Deliverable and evidence required for merge |
| --- | --- | --- |
| M0.1 Desktop trial | — | Open a GPUI window backed by a generated history fixture and binary viewer. Exercise the [desktop trial](specs/desktop.md) on Windows, macOS and Linux. Record hardware, timings, packaging blockers and the adopt/revisit decision. |
| M0.2 Build baseline | M0.1 decision | Establish the two-crate workspace, pinned toolchain, lockfile, formatting, lint and native build/test jobs. A clean checkout can launch a window and run a headless test. Keep only trial code used by the product. |
| M1.1 Open and reopen | M0.2 | Create, close and reopen a project with schema v1. A second writer gets an actionable error. A newer project survives an attempted open unchanged. |
| M1.2 Store an exchange | M1.1 | Append generated exchanges, including partial and binary bodies, through the core. Reopen and verify ordered byte ranges, completeness, stable IDs and crash recovery. |
| M1.3 Browse stored history | M1.2 | Page summaries into a virtualized table. Select an exchange to see headers, text and hex. Show that history pagination reads no body chunks. |
| M2.1 Capture HTTP | M1.3 | Start and stop one explicit loopback HTTP/1.1 listener from the app. A local origin and configured client produce a durable exchange with status and timings. Stop releases the port. |
| M2.2 Handle interruption | M2.1 | Exercise slow consumers, storage exhaustion, disconnect, restart and shutdown during streaming. A visible terminal state explains each unfinished exchange. |
| M3.1 Manage trust | M2.2 | Create a local project CA identity, keep its private material protected, export the public certificate, show its fingerprint, and document trust and removal for the chosen test browser on each OS. Test with a disposable browser profile. |
| M3.2 Capture HTTPS | M3.1 | Inspect an HTTPS session for an explicitly configured test host. Demonstrate upstream validation, tunnel pass-through, and clear trust failures using local endpoints. Confirm secrets stay out of diagnostics. |
| M4.1 Find and organize | M3.2 | Add indexed field filters, saved filters, scope labels and search within the selected message. Preserve selection during live updates. Notes and colors survive reopen. |
| M4.2 Back up and export | M4.1 | Back up a live project, restore it to a new destination, and export selected traffic with a redaction preview. Validate byte ranges and selection against the source. |
| M4.3 Release candidate | M4.2 | Package and install the desktop app. Run the release checks below against the packaged binaries. Publish the tested platform matrix, data format version, limitations and recovery instructions with the release. |

The first publicly distributable build also needs a maintainer-selected open-source license, compatible dependency notices and a distribution/signing decision for each platform. The plan targets Windows, macOS and Linux. Record supported OS versions, architectures and Linux packaging from actual clean-machine results at M0 and M4. An unavailable runner stays explicitly unverified.

## Release checks

1. On each advertised OS, install into a fresh user profile. Configure one disposable browser, record a local HTTP and HTTPS fixture, and remove the test CA trust after the run. Reopen the project offline and confirm the same exchanges and notes appear.
2. Stream capture while filtering a 100,000-row history. Measure the budgets in the desktop spec. Save fixture seed, dataset size, build mode, machine and results with the release candidate.
3. Interrupt the writer midway through a body. Reopen, verify the committed prefix and interrupted status, then record a fresh exchange. Restore a live backup and compare committed evidence. Exercise migration fixtures once a second format exists.
4. Check the exported selection, redaction preview, body completeness labels and diagnostics against fixtures with known secrets and binary content. Check keyboard navigation and the platform accessibility smoke test.
5. Resolve correctness, privacy, data-loss and packaging blockers on the release commit. Record reproducible defects with a disposition. The maintainer approves the release and publishes only verified platform claims.

## After the desktop baseline

| Increment | Dependency | Product outcome and exit |
| --- | --- | --- |
| D1. Desktop depth | M4 | Add HTTP/2 and WebSocket capture, richer editing, project search, organization and keyboard customization in individually reviewable slices. Ship features as their protocol and UI fixtures pass. |
| D2. Analysis and reporting | M4, plus D1 views where used | Offline transformations, comparisons, passive findings and reports operate on saved evidence. Verify output against known fixtures and reopen findings on the same source revision. |
| D3. Extensibility | Stable D1/D2 operations | Validate an offline extension end to end before designing distribution. Ship capability grants, revocation and crash isolation before a store. |
| D4. Additional clients | Demonstrated need | Ship an offline CLI for a named use case such as project export. Evaluate unattended service, browser access and collaboration as distinct investments. |

These increments are described in the [expansion spec](specs/expansion.md). Features marked **Inventory** in the [scope map](scope.md) have a recorded product intent only. They are outside the executable delivery sequence.
