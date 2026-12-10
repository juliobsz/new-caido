# Project format and core operations

A project is the unit of capture ownership, search, annotations, backup and restore. The desktop passes a project handle when it requests work. Switching projects cancels outstanding reads and invalidates their results. Core tests exercise the same operations without launching the UI.

## Logical records

| Record | Required information and invariant |
| --- | --- |
| Project | Stable ID, schema version, creation time, saved filters and settings. Credential settings hold references to OS-stored values. |
| Connection | Project-local ID, listener, peer, negotiated protocol and start/end times. A connection may own many exchanges. |
| Exchange | Stable ID and monotonic insertion sequence, connection and optional stream ID, method, authority, path, status, times and state. Arrival order survives clock changes. |
| Message revision | Exchange ID, request or response direction, source revision if derived, ordered header fields, fidelity label, body reference and terminal state. Missing responses are representable. |
| Body and chunks | Capture layer, committed length, optional expected length, completeness and terminal reason. Each chunk has an offset and immutable bytes. Published ranges are contiguous from offset zero. |
| Annotation | Exchange ID, optional revision, color and note. Editing a note leaves capture evidence untouched. |
| Scope rule | Stable ID that is never reissued after removal, in or out kind, and one canonical host or host-and-path-prefix pattern, unique per project. Rules label stored summaries for organization only. An out rule wins over an in rule, and an exchange no rule matches is unlabelled. Editing rules leaves capture evidence untouched and never controls capture. |

Index insertion sequence and the fields used by shipped filters. Measure query plans on the reference dataset before adding another index. Use bounded chunk sizes and batched commits. Append each chunk and advance the committed length in one transaction. Finalize completeness only after the last bytes commit. Mark orphaned active records interrupted when recovering exclusive writer ownership on startup.

## Core operations

| Operation | Behavior visible to callers |
| --- | --- |
| Open or create | Return an owned handle or a typed error for lock contention, unreadable files, unsupported version or migration failure. Opening an existing path must never silently replace it. |
| List history | Accept a filter, page size and cursor. Default order is descending insertion sequence. Anchor pagination to a high-water sequence so concurrent insertions do not duplicate or skip rows. A changed filter starts a fresh query. |
| Read detail or body range | Return metadata independently of content. Read requested bytes up to the committed length. A range beyond that point reports the available length and completeness. |
| Observe changes | Send small notifications containing project and record IDs after commit. Coalesce refreshes. A lagging consumer re-queries from its last sequence and refreshes visible mutable summaries. |
| Write annotation | Validate the project and evidence reference and acknowledge after commit. Report persistence errors without clearing the user's unsaved text. |
| Snapshot and restore | Back up with SQLite's snapshot facilities to a temporary destination, validate integrity and schema, then publish the completed backup. Restore into a fresh path, leaving the source and existing projects intact on failure. |

For v1, parse a small field-filter grammar supporting method, host and numeric status, equality and conjunction. Bind query values and allowlist fields and operators. Persist the original filter text and grammar version. Invalid input shows its location and keeps the last valid results visible. Selected-message search and whole-project body search are different operations. The latter adds cancellable, bounded scanning in D1.

## Failure and privacy contracts

- Use one writer per project. Take an OS-released exclusive application lock for its lifetime. A failed lock acquisition identifies the busy project. Keep SQLite transactions short, including during paged reads.
- Before a format upgrade, validate the source and create a recoverable snapshot. Apply migrations transactionally. A newer unsupported format is refused before write access. Each shipped predecessor needs an upgrade fixture.
- For snapshot comparison, consider only committed bytes at the snapshot boundary. A restored in-progress exchange retains its prefix and is marked interrupted on first open. A failed restore leaves no destination advertised as a valid project.
- Store the database and temporary files under user-private permissions. Document that the proposed project format is plaintext and captures can include secrets. Restrict reports and diagnostics to the chosen fields. Backups preserve capture contents. OS-held keys have a separate lifetime, and a restored project may require rebinding its CA or credentials.
- Export selected rows using versioned JSON with explicit binary encoding, or CSV metadata with spreadsheet-safe escaping. Show the exact selected fields, default to omitting bodies and sensitive headers, and require explicit inclusion for those fields. Test mixed-case header names, cookies, quoted CSV fields and binary bodies.
