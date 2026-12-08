# 0002. Give each local project one SQLite database

**Status** — Proposed baseline for M1.

History lists need small indexed reads while bodies arrive incrementally. Projects also need consistent backups, interrupted-write recovery and a format users can carry between desktop releases.

Use SQLite through rusqlite on a dedicated blocking writer, with short transactions, bounded submission and separate read connections. Enable foreign keys and WAL on local disks. Store body bytes in ordered, bounded-size BLOB chunks in the same database. Index the history metadata separately. A body window reads overlapping chunks. This keeps byte ranges, completion state and backups under one transaction model. Use an application project ID and a schema version. Give each live project one writing application instance.

A blob directory would require reconciling files with committed metadata during crashes, deletion and backup. An external database would introduce provisioning for an individual desktop session. Reconsider file-backed bodies if measurements show WAL growth, recovery time or sustained writer throughput misses the release budgets after tuning.

Use the SQLite online backup API for snapshots. A normal project copy may depend on live WAL state. Refuse a project on an unsupported network filesystem where detectable and document the local-storage requirement. Keep credential references in project settings and secret values in the system credential store. Captures themselves may contain credentials and require separate export and retention controls. [SQLite WAL](https://www.sqlite.org/wal.html) · [SQLite online backup](https://www.sqlite.org/backup.html)
