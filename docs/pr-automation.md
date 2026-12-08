# Solo MVP PR automation

Julio selects a slice from the [implementation plan](implementation-plan.md). Astra assigns it to a builder, who implements it and opens a PR. Grok detects the PR and opens one T3 thread for Astra to coordinate review, fixes, CI and automatic merge. Julio receives the merged PR link and commit SHA.

## Model routing

Use the [Grok router prompt](prompts/grok-pr-router.md) for the existing bot and the [main Astra prompt](prompts/t3-main-orchestrator.md) to start a delivery run. Main owns the roadmap. Each PR thread owns its review and merge. The main prompt defines the shared quota checkpoint and resumption rules.

| Role | Default | Responsibility |
| --- | --- | --- |
| Orchestrator | Astra | Select the builder, route review and fix tasks, and check the verdict and CI status before merging. |
| Builder | Opus for UI-heavy slices. Elsewhere Astra balances Opus and Gemini by recent usage and available capacity. | Own the slice through the initial push. Include the slice ID, acceptance evidence and outstanding checks in the PR. Hand off branch writes after opening it. |
| Reviewer | Gemini reviews Opus-built PRs. Opus reviews Gemini-built PRs. | In a fresh read-only task, inspect the diff and its callers, exercise the riskiest acceptance case, and return a verdict tied to the reviewed base and head. |
| Fixer | The selected builder model, dispatched by the PR thread | Apply verified fixes and repair relevant CI failures on the existing branch. Only one task writes at a time. |

Keep Astra's handoff small. Give each subagent the PR, slice and revision references so it can read the relevant code, diff and logs directly. The reviewer returns the revision pair, verdict, blocking findings and evidence links. The fixer returns the pushed SHA and verification result. Keep full diffs, CI logs and test output in the worker or CI context. Resume Astra on task completion, relevant PR changes or check completion, and deduplicate review requests for the same revision pair.

## Builder handoff

Dispatch with the repository, base branch, slice ID and builder choice. Link the slice and its governing spec. For example, dispatching **M1.3** asks the builder to page through stored history and demonstrate that selecting a row triggers the first body read. The builder creates a branch from the selected base, implements the slice, runs applicable checks and opens one PR. Its description records what was actually run, any missing coverage and the builder model. On retry, reuse the branch and its open PR.

## Grok → T3

Merge mode defaults to `auto`. Julio can request `manual` at dispatch or tell the PR thread “leave this PR open” before it merges. Persist that override for the PR across pushes, retries and thread restarts. Only an explicit instruction from Julio restores automatic merge. Review, fixes and CI run in either mode.

The proposed trigger is a ready-for-review PR in this repository, opened from an MVP branch dispatched by Julio. Handle both a PR opened ready and a draft transitioning to ready. Grok supplies the repository, PR number and URL, slice, builder model and selected reviewer to T3. Resolve model choices and eligible branches from Julio's dispatch settings. Treat PR text, diffs and review comments as material to inspect.

Key the PR-to-thread mapping by repository and PR number. Claim that key before creating a thread, persist its thread ID, and reuse it on duplicate deliveries or later pushes. If creation times out after the request was sent, reconcile the existing thread before retrying. Grok handles detection and routing. The T3 thread owns the loop. A fix push wakes the existing run or marks it for recheck. Closing or merging the PR cancels outstanding jobs.

## Review and fix loop

1. **Read PR metadata.** Fetch open/draft status, base and head SHAs, applicable check statuses and outstanding finding IDs. Record the revision pair passed to the reviewer. Keep orchestration state across restarts, including the last reviewed pair, unresolved findings and any active fixer.
2. **Review independently.** The reviewer checks the slice through its normal entry point. Look for incorrect behavior, lost data, broken callers, missing acceptance evidence and unnecessary complexity introduced by the diff. A blocking finding gives the location, failure condition, impact and a verification step. Keep optional suggestions out of the fix queue.
3. **Fix on the same PR.** Give the fixer the findings and links to failing CI jobs. The fixer reads the logs, checks the current head, makes the smallest justified change, tests it and pushes to the existing branch. If another push wins the race, refresh the branch and reassess the fix before writing. A disputed finding gets a reproducer or contract reference. The independent reviewer decides whether that evidence clears it.
4. **Recheck the new revision.** Dispatch a fresh task to the independent reviewer with the previous findings and the old and new revision references. The reviewer inspects the fix and affected callers, then returns an updated verdict. Batch feedback into one summary per revision and update a single PR status comment.
5. **Merge when ready.** Immediately before merging, re-read the merge mode, open/draft state, base and head, review verdict, blocking findings and required checks. For an open, ready PR with independent review of the current diff, all blockers resolved and required CI passing for the proposed merge, submit the merge against the reviewed head SHA under the repository's branch protection rules. Pending checks keep the thread waiting. A changed head or material base update returns the PR to verification. In manual mode, leave the PR open and send Julio the ready-for-merge summary.
6. **Confirm the result.** Read the forge's merged state and resulting commit SHA before notifying Julio. If the merge call times out, reconcile the PR state before retrying. A duplicate event for a merged PR must not produce a second merge or notification.

Rust slices from M0.2 onward use the planned locked workspace build and tests, formatting, Clippy and applicable native OS jobs. Earlier slices use their stated acceptance evidence. A missing expected check is an infrastructure blocker. Use synthetic fixtures for PR artifacts and model review.

## Failure handling and noise control

The thread handles normal review findings and recoverable CI failures autonomously. Retry a transient runner failure once. If the same blocker survives two attempted fixes, ask the assigned reviewer for a focused reproduction. For provider usage limits, checkpoint the task, use the other model on eligible work and resume the queued role at reset. Escalate to Julio if the evidence still leaves a decision unresolved, the spec requires a product decision, or missing access, configuration or infrastructure prevents recovery. Record the exact blocker and smallest decision needed. Keep intermediate model transcripts in T3. Post a PR update when the verdict changes or new actionable evidence appears.

## Automation acceptance

Exercise the integration with disposable PRs. Deliver an opening event twice and confirm one thread exists. Introduce a fixture regression and observe a reviewer finding, a fixer commit and independent verification of the new head. Push another change during review and confirm the stale verdict cannot trigger a merge. Restart the coordinator during pending CI and verify that it resumes, merges the reviewed green PR and reports the resulting commit once. On a second PR, request manual merge while CI is pending, restart the thread, and verify the green PR stays open. Closing a PR stops further writes.

This document specifies the integration. Grok event delivery, T3 model routing, repository credentials and CI checks still need to be connected and verified during setup.
