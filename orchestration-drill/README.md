# Orchestration Drill Fixture

Disposable integration fixture for exercising the PR automation acceptance cases in `docs/pr-automation.md`.

- **Isolation:** Completely independent of product slices (M0.1+) and `main`. Do not merge this branch or its child PRs into `main`.
- **Root commit:** `36f63963ff6d9eedddba029dd28ff97bc109585b`
- **Disposable base:** `orchestration-drill/base`
- **CI scope:** `.github/workflows/orchestration-drill.yml` triggers only on `pull_request` events targeting `orchestration-drill/base`.

## Local verification

Run the deterministic standard-library test suite from the repository root:

```sh
python -m unittest discover -s orchestration-drill -p "test_*.py" -v
```

On systems where Python 3 is invoked as `python3` (including GitHub Actions `ubuntu-latest`):

```sh
python3 -m unittest discover -s orchestration-drill -p "test_*.py" -v
```
