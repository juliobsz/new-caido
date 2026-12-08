# Orchestration Drill Fixture

Disposable integration fixture for exercising the PR automation acceptance cases in `docs/pr-automation.md`.

- **Isolation:** Completely independent of product slices (M0.1+), `main`, and PR #2 (`orchestration-drill/base`). Do not merge this branch or its child PRs into `main`.
- **Root fixture commit:** `d89bbcbe33828b54fe942b392a02034505f24ada` (rooted from `main@36f63963ff6d9eedddba029dd28ff97bc109585b`)
- **Disposable base:** `orchestration-drill/manual-base`
- **CI scope:** `.github/workflows/orchestration-drill.yml` triggers only on `pull_request` events (`opened`, `synchronize`, `reopened`, `ready_for_review`) targeting `orchestration-drill/manual-base`, with read-only permissions (`contents: read`) and a bounded 240-second pending-CI window on `ready_for_review` (strictly capped by `timeout-minutes: 6`).
- **Reproducing pending CI:** Transitioning the PR from draft to ready fires `ready_for_review` and keeps `Drill fixture tests (manual)` pending for 240 seconds before running the deterministic suite. Rerunning that `ready_for_review` workflow run (`gh run rerun <run-id>`) reproduces the same bounded pending window on demand without changing the PR head; `opened` and `synchronize` skip the wait to minimize runner minutes.

## Local verification

Run the deterministic standard-library test suite from the repository root:

```sh
python -m unittest discover -s orchestration-drill -p "test_*.py" -v
```

On systems where Python 3 is invoked as `python3` (including GitHub Actions `ubuntu-latest`):

```sh
python3 -m unittest discover -s orchestration-drill -p "test_*.py" -v
```
