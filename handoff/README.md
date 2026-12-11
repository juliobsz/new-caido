# Resume the desktop inspection workbench

## Starting point

Julio will continue working with the next agent from a different PC. Use the new PC, GitHub and available runners for the remaining work. Julio can answer questions from the new PC when a maintainer decision is needed. The previous PC can stay offline.

On December 11, 2026 the delivery run stopped after the packaged Windows memory comparison. At checkpoint GitHub had no open PRs and product main was `417f5589e6b6aaa76b7d04f6fe53b62332a7bcce`. Start product work from the current origin/main. The separate branch `handoff/2026-12-11` preserves context and local work for recovery from another computer.

Read [AGENTS.md](../AGENTS.md), [CONTEXT.md](../CONTEXT.md), [the implementation plan](../docs/implementation-plan.md), [desktop budgets](../docs/specs/desktop.md), [internal packaging instructions](../packaging/README.md), [PR automation](../docs/pr-automation.md) and [the run ledger](https://github.com/juliobsz/new-caido/issues/1). Use the main orchestrator prompt for role and routing, resuming at M4.3. Reconcile live GitHub and host state before selecting work.

## Verified baseline

- M4.1 is merged. M4.2 backup/restore and redacted export are merged in [#14](https://github.com/juliobsz/new-caido/pull/14) and [#18](https://github.com/juliobsz/new-caido/pull/18). Project format is v4.
- [#25](https://github.com/juliobsz/new-caido/pull/25) added internal packages. Windows x64, macOS Apple silicon and Ubuntu x64 package/install verification passed. Build environment, architecture, unsigned status, runtime dependencies and what the smokes cover are documented in the packaging README.
- [#26](https://github.com/juliobsz/new-caido/pull/26) bounds live core history rows. All ten hosted checks passed. In the packaged Windows comparison both builds completed 36,000 synthetic loopback requests. Across three idle periods the previous build retained 56.1, 60.1 and 67.2 MB private. The fixed build retained 52.6, 52.7 and 52.6 MB. The run covered quiet capture on one machine with an isolated desktop. It did not qualify an interactive accessibility client or a prolonged soak. [Measurements and hashes](evidence/perf/pkg-mem/REPORT.md)
- Packaged Windows live backup/restore/reopen and default and opt-in JSON export passed. The reported byte counts and hashes agreed with the output files. Export only opened by keyboard shortcut and UI Automation could not read the preview summary or rows. [Window report](evidence/packaged-window/evidence/REPORT.md)
- The original Windows filter probe timed typing and debounce together with rendering. On the instrumented build, submission-to-render p95 was 143 ms under capture against the 250 ms budget. One load action timed out before its input was processed. The instrumented measurement supersedes the earlier interpretation of a filter-budget failure. [Filter diagnosis](evidence/perf/filter-diag/REPORT.md)
- The earlier 100k interactive run observed a possible selection mismatch during live prepends. Its scroll-step timings do not establish frame p95. See the [original measurements](evidence/perf/evidence/REPORT.md) and [core memory and queue diagnosis](evidence/perf/mem-diag/REPORT.md). The comparable fixed-core run is in [compare-browse.json](evidence/perf/mem-diag/evidence/compare-browse.json).

## Continue M4.3

1. Reconcile release checks 1–5 in the implementation plan against the linked evidence. A concrete next assignment is release check 1 on an available runner: install the current package in a fresh test profile, run a disposable browser against local HTTP/HTTPS fixtures, remove test CA trust, then reopen offline and compare the captured exchanges and notes. Record platform, artifact hash, cleanup and exactly which trust store and profile were exercised.
2. Use a disposable OS session or verified isolated desktop for window automation. The original off-screen UIA probe could take focus on the user's active desktop. On Windows the later isolated test kept the input desktop unchanged. Use headless or hosted work when no isolated interactive environment is available.
3. Remaining evidence includes scrolling frame p95, large-row/view switching under load and selection identity, a keyboard/screen-reader and high-DPI pass, the release-check matrix per advertised OS, format/recovery notes, and outstanding packaging limitations. CPU was around one core at 100 requests/s; longer soaks and active accessibility traffic remain unqualified. Re-run affected checks on the final candidate.
4. Julio's latest routing override selects Claude Opus for new builders, fixers and independent reviewers. Register the dispatch on the ledger, keep one writer per branch, and let the existing PR owner handle independent review, CI and merge. If the T3 router or model is unavailable on the new machine, preserve assignments and report the specific dependency. Never start a competing review or writer. Keep provider/account details private.
5. The public release decision, signing, permanent name, license and compatible notices still require the maintainer. The internal package is unsigned. M4.3 remains open. After baseline acceptance, continue only the increments and scope already authorized in the plan.

## Recover local work

Clone normally with all branches (avoid a shallow or single-branch clone). Fetch origin before using [git-checkpoint.json](git-checkpoint.json). It maps all original local branch names and detached worktree tips to full SHAs. The recorded local main was an older checkout. Use the manifest's baseline or the live origin/main for the integrated product. Local-only history and the three worktree snapshots are reachable through the listed archive refs. To inspect one, use `git show <sha>` or create a separate branch with `git switch -c recovered/<name> <sha>`. The prior uncommitted changes are the snapshot commit's diff against its listed base. The two workflow images are under assets/.

The evidence directory includes reports, measurement tables, workload sources and reproduction scripts. Large numeric request logs are gzip-compressed. Some reports and scripts refer to their original temporary directory layout. Substitute a disposable local workspace when replaying. The evidence copies omit private profiles, raw keyboard traces, captured project databases, build trees, executables and internal distribution archives. Reported fixture seeds, checksums, BUILD-INFO and the shipping sources support reconstruction. Use the fixture generator with 100,000 rows and large bodies. Treat historical probes and scripts as references and inspect paths and platform assumptions before running them.

## Suggested skills

Use diagnosing-bugs for a reproducible regression and babysit-pr when asked to monitor a PR. Apply the repository's owner and writer rules throughout.
