# ADF PR Remediation Loop

The ADF orchestrator can autonomously fix a pull request that passes all CI/gate
checks but receives a coordinator confidence verdict below the auto-merge
threshold. A bounded remediation loop dispatches a repo-local fix-agent that
addresses the reviewer findings on the SAME PR branch, after which the SAME
structured reviewers re-run and re-score. The loop ends in a merge, or escalates
to a human once it is exhausted or stops making progress.

The review agents (pr-reviewer, validation, verification) and the
structured-pr-review skill are UNCHANGED. Remediation is purely additive: the
fix-agent consumes the structured verdict as a read-only input and applies the
disciplined engineering skills to fix the findings.

## End-to-end loop

```
PR opened by an agent
   |
CI + the four verdict checks run:
   native-ci/build(push), adf/pr-reviewer, adf/validation, adf/verification
   |
all checks green, but coordinator confidence < min_confidence (no P0)
   |  (CONDITIONAL verdict)
orchestrator posts an @adf:pr-remediation comment on the PR carrying the
verbatim reviewer findings (confidence header + Inline Findings + P0/P1 counts)
   |
the next mention poll resolves the repo-local pr-remediation agent and spawns it
   |
fix-agent checks out the PR head branch, applies
   /disciplined-research -> /disciplined-design ->
   /disciplined-implementation -> /disciplined-verification
to address each finding, then commits + pushes to the SAME branch
(it never opens a new PR and never merges)
   |
the new head SHA re-triggers the four verdict checks; the SAME reviewers re-score
   |
   +-- confidence now >= min_confidence -> auto-merge (loop exits, PR merges)
   |
   +-- still below threshold:
         +-- confidence improved and attempts remain -> remediate again
         +-- confidence not improving (<= previous) -> escalate to a human
         +-- attempts exhausted (>= max_remediation_attempts) -> escalate to a human
```

### When remediation does NOT run (immediate human escalation)

The loop is only entered for a CONDITIONAL verdict: confidence below the
threshold AND no P0 findings, with all required statuses green and the verdict
bound to the current head SHA. Every other condition goes straight to human
review, exactly as before:

- any P0 finding present (`p0_count > 0`) / reviewer NO-GO;
- a non-agent author;
- diff size over `max_diff_loc`;
- any required status failed, pending, or missing;
- a stale review (the verdict footer SHA does not match the head);
- a parse error or no reviewer comment yet.

## Idempotency and termination guarantees

- One dispatch per head SHA: while the fix-agent is working (the SHA has not
  changed) every poll tick sees the same SHA and skips. A new dispatch is only
  armed after the fix lands and changes the SHA.
- Attempts are counted per `(project, pr)`, NOT per SHA, so they accumulate
  across fix revisions and the loop is genuinely bounded.
- A confidence-not-improving guard escalates immediately if a fresh
  below-threshold verdict is no better than the previous one -- this is the
  primary defence against thrash.
- There is no infinite loop and no gate thrash: a successful fix either merges
  or improves confidence; a non-improving or budget-exhausted PR escalates; a
  fix-agent that fails to push leaves the SHA unchanged, so no re-dispatch occurs.

> Note: attempt state is currently in-memory and resets if the orchestrator
> restarts. The confidence-not-improving guard still bounds thrash across
> restarts. SQLite persistence is a planned fast-follow.

## Configuration knobs

In the role / project auto-merge criteria:

| Key                       | Default | Meaning                                                                 |
| ------------------------- | ------- | ----------------------------------------------------------------------- |
| `min_confidence`          | 5       | Coordinator confidence (out of 5) required to auto-merge.               |
| `max_remediation_attempts`| 3       | Bounded remediation attempts per `(project, pr)` before escalating.     |

Set `max_remediation_attempts = 0` as an operational kill-switch: the
orchestrator then escalates a CONDITIONAL verdict to a human immediately, exactly
as it did before the loop existed.

## The repo-local fix-agent

The fix-agent is a distinct repo-local agent named `pr-remediation`, defined in
the target repository's `.terraphim/adf.toml` (loaded via `[[project_sources]]`).
It is NOT a mode of `implementation-swarm`, which opens new PRs. It uses
`cli_tool = "claude"` (subscription-only), the four-phase disciplined skill chain,
and `Skill,Task` in its allowed tools so the `/disciplined-*` skills are
invokable. See the design document for the full `[[agents]]` block.

## Running the loop locally

You can exercise the fix-agent offline against a single PR. Both commands
discover the repo-local `.terraphim/adf.toml`, resolve the `pr-remediation`
agent, and run it locally with the PR context injected.

### Run the agent directly against the local config

```bash
adf --local --agent pr-remediation
```

### Run with a synthetic PR event (recommended for one specific PR)

```bash
# Fix PR number N in the current repo.
adf agent run pr-remediation --synthetic-event pr --pr N

# Optionally pin the project id and supply the reviewer findings from a fixture
# file (useful for a fully offline run with no Gitea calls).
adf agent run pr-remediation --synthetic-event pr --pr N \
  --project my-repo --findings ./fixtures/pr-N-findings.md
```

The synthetic PR event carries the PR number, head SHA, author, title, and diff
size; the agent checks out the PR head branch and applies the disciplined skills
to the supplied findings. When `--findings` is omitted, the local flow fetches
the latest pr-reviewer verdict comment from Gitea and injects its Inline Findings.

> The synthetic-event runner (`adf agent run ... --synthetic-event pr`) is
> implemented as part of this feature; earlier builds returned a "not yet
> implemented" stub.

### What to expect

Run against a PR whose reviewer verdict is CONDITIONAL (confidence below the
threshold, no P0 findings). Confirm that the agent:

1. checks out the PR head branch (not `main`);
2. addresses each Inline Finding using the disciplined skills;
3. runs `cargo check`, `cargo clippy -- -D warnings`, `cargo fmt --all -- --check`,
   and the affected tests;
4. commits and pushes to the SAME branch (it must not open a new PR or merge);
5. posts a short remediation note (with no `@adf:` mention).

Pushing to the branch re-triggers the four verdict checks; on the next
orchestrator tick the SAME structured reviewers re-score the new commit.
