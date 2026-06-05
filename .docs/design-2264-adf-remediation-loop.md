# Design: ADF Autonomous PR Remediation Loop (Gitea terraphim-ai#2264)

Phase 2 disciplined-design. No implementation here. Builds on the approved
Phase 1 research (`.docs/research-2264-adf-remediation-loop.md`). Code-grounded
against `/tmp/agents-fix`, crate `crates/terraphim_orchestrator`, Rust edition
2024. British English throughout.

## 1. Overview

When a PR clears every CI/gate check but the coordinator confidence verdict is
below `min_confidence`, the orchestrator today emits
`EvaluationOutcome::HumanReviewNeeded` and merely logs (`auto_merge_impl.rs:233`).
This design adds a purely ADDITIVE, bounded, autonomous remediation loop:

1. The pure evaluator (`evaluate_pr_verdict`) classifies the
   below-threshold-but-otherwise-clean case (CONDITIONAL: `confidence <
   min_confidence` AND `p0_count == 0`) as a NEW outcome
   `EvaluationOutcome::Remediate { head_sha, reason, verdict_excerpt }`.
   Every other failure (P0, NO-GO, diff-cap, non-agent-author, status-failure,
   stale-review) keeps mapping to `HumanReviewNeeded` exactly as today.
2. A new poll arm in `auto_merge_impl.rs` (beside `Merge` /
   `HumanReviewNeeded`) accounts for attempts per `(project, pr)`, dedupes per
   `(project, pr, head_sha)`, applies a confidence-not-improving guard, and on
   "go" posts an `@adf:pr-remediation` trigger comment carrying the verbatim
   reviewer findings via the EXISTING `output_poster.post_raw_for_project`.
3. The existing `mentions_impl::poll_mentions` resolves the repo-local
   `pr-remediation` agent (defined in the target repo `.terraphim/adf.toml`) and
   spawns it via the existing `spawn_agent` path. No new `DispatchTask` variant,
   no new drain arm, no new spawn wiring.
4. The fix-agent CONSUMES the structured pr-review verdict UNCHANGED (confidence
   header, Inline Findings list, P0/P1 counts) as its input contract, applies the
   disciplined skill chain (research -> design -> implementation -> verification),
   commits to the SAME PR branch, and pushes. The new SHA re-triggers the four
   verdict checks; the SAME structured reviewers re-run and re-score on the next
   tick.
5. The loop ends on merge (improved verdict), on `attempt_count >= max`, or on
   confidence-not-improving -- then it falls back to today's `HumanReviewNeeded`
   behaviour plus an escalation comment.

### CRITICAL constraint (CTO directive) -- reviewers unchanged

The pr-reviewer, validation, and verification agents and the structured-pr-review
skill are NOT touched by this design. Remediation is downstream of and additive
to their output. The fix-agent reads the structured verdict as a read-only INPUT
contract. No reviewer-agent or skill change is proposed.

## 2. Eliminate / 5-25 (vital few; simplicity check)

What we deliberately do NOT build (eliminated):
- No new `DispatchTask` variant and no `handle_remediate` (reuse mentions).
- No change to `pr_review::evaluate` or `AutoMergeDecision` (classification is
  done by inspecting the already-parsed `ReviewVerdict` inside
  `evaluate_pr_verdict`; `AutoMergeDecision` enum is NOT widened).
- No change to the structured-pr-review skill or any reviewer agent.
- No SQLite persistence in the first cut (in-memory, parity with
  `auto_merge_enqueued`); SQLite via the `MentionCursor` pattern is a documented
  fast-follow.
- No findings-text re-parser: the `verdict_excerpt` carries the raw reviewer
  comment Findings section verbatim (research R4 -- the P0/P1 parser counts
  lines only, it does not extract text).

The vital few changes (between 5 and 25 edits):
1. Add `EvaluationOutcome::Remediate { head_sha, reason, verdict_excerpt }`.
2. Branch in `evaluate_pr_verdict` for CONDITIONAL; add a `verdict_excerpt`
   slicer helper.
3. Three new in-memory state fields on `AgentOrchestrator` +
   their constructor init.
4. A `RemediationAttempts` struct (counter + last-confidence) and reuse of the
   `AutoMergeDedupeSet` shape for per-SHA idempotency.
5. The `Remediate` poll arm.
6. `max_remediation_attempts` config field on `AutoMergeCriteria` (default 3).
7. The repo-local `pr-remediation` AgentDefinition (config/doc artefact, not crate
   code).
8. Implement `run_synthetic` for the PR event (local-flow enabler).
9. Tests (pure, handler, regression, end-to-end).

Simplicity check: the change is confined to the verdict-poll subsystem; the
status-gate, `Merge`, `NoReviewerComment`, and `ParseError` paths are byte-for-byte
unchanged; the dispatch reuses a proven path. No new long-lived task, no new
network surface in the orchestrator.

## 3. Architecture

```
                         tick (>=60s/PR via pr_poll_rate_limiter)
                                   |
  tracker.list_open_prs / fetch_pr_comments / list_head_commit_statuses
                                   |
                evaluate_pr_verdict (PURE)  --- status gate first
                                   |
        +----------+---------------+----------------+-------------+
        |          |               |                |             |
      Merge   HumanReviewNeeded  Remediate*    NoReviewerComment  ParseError
        |          |               |
   (existing)  (existing log)   NEW ARM:
                                  - idempotency: per-SHA dedupe set
                                  - bound: attempts[(proj,pr)] >= max -> escalate
                                  - guard: confidence <= last -> escalate
                                  - else: record SHA, bump attempt, store conf,
                                          post @adf:pr-remediation comment
                                          (verdict reason + verbatim Findings)
                                   |
                output_poster.post_raw_for_project (EXISTING)
                                   |
              next tick: mentions_impl::poll_mentions resolves
              repo-local pr-remediation agent -> spawn_agent (EXISTING)
                                   |
   fix-agent: read structured verdict -> disciplined skills -> commit + push
              to SAME PR branch (never opens a new PR, never merges)
                                   |
   new head SHA re-triggers the 4 verdict checks; SAME reviewers re-run
                                   |
                back to evaluate_pr_verdict next tick
                                   |
        improved (>=min) -> Merge   |   same/worse or max -> HumanReviewNeeded + escalation
```

`*` Remediate is emitted ONLY for CONDITIONAL (confidence < min AND
`p0_count == 0`, no NO-GO marker, status-gate already ReadyForPolicy, verdict
SHA-bound to head). All other failure shapes remain `HumanReviewNeeded`.

### 3.1 Classification rule (pure layer)

Inside `evaluate_pr_verdict`, after the status gate passes, the reviewer comment
parses, and the verdict is SHA-bound (all unchanged), replace the single
`evaluate` mapping with:

- Run `pr_review::evaluate(&verdict, &metadata, criteria)`.
- If it returns `Merge` -> `EvaluationOutcome::Merge` (unchanged).
- If it returns `HumanReviewNeeded(reason)`:
  - REMEDIABLE iff `verdict.confidence < criteria.min_confidence`
    AND `verdict.p0_count == 0`
    AND the reason is the confidence-threshold reason (i.e. the FIRST gate in
    `pr_review::evaluate` fired; the function checks confidence first, so any
    other reason means a different, non-remediable gate failed: P0, P1-cap,
    unchecked-criteria, diff-cap, author).
  - If REMEDIABLE -> `EvaluationOutcome::Remediate { head_sha, reason,
    verdict_excerpt }` where `verdict_excerpt` is the verbatim Findings slice of
    `latest.body` (see 3.2).
  - Otherwise -> `EvaluationOutcome::HumanReviewNeeded { reason }` (unchanged).

This guarantees: P0 (`p0_count > 0`), P1-over-cap, unchecked criteria, diff-cap,
non-agent-author, and any status failure all stay `HumanReviewNeeded`. The
confidence check is FIRST in `evaluate`, so when confidence is the only failing
gate the reason string is the confidence reason and `p0_count == 0` holds. We
additionally re-assert `p0_count == 0` defensively rather than relying solely on
the reason string.

### 3.2 verdict_excerpt sourcing (research R4)

`verdict_excerpt` MUST be the raw reviewer body, not a reconstructed list, because
the P0/P1/P2 parser counts lines only. A helper slices the `Inline Findings`
section from the reviewer comment body by its markdown heading; if no heading is
found, the whole body is used (capped to a sane length, e.g. 16 KiB, to keep the
trigger comment bounded). The fields the fix-agent parses from this excerpt are
documented in 3.6.

### 3.3 State (in-memory, parity with `auto_merge_enqueued`)

Three new fields on `AgentOrchestrator` (`lib.rs`, beside
`auto_merge_enqueued: pr_poller::AutoMergeDedupeSet`):

- `remediation_dispatched: pr_poller::AutoMergeDedupeSet` -- per-`(project, pr,
  head_sha)` idempotency. One remediation dispatch per SHA. Reusing the existing
  type (no new type needed).
- `remediation_attempts: pr_poller::RemediationAttempts` (NEW type) --
  per-`(project, pr)` attempt count AND last-recorded below-threshold confidence.
  Keyed WITHOUT the SHA so attempts accumulate across fix revisions (research
  EQ2).

All three reset on restart (research R1). The confidence-not-improving guard is
the primary thrash defence; the counter is a coarse backstop. SQLite persistence
via the `MentionCursor` operator pattern (`mention.rs:148-222`) is a documented
fast-follow under key `adf/remediation/<project>/<pr>`.

### 3.4 Remediate poll arm (handler)

```text
EvaluationOutcome::Remediate { head_sha, reason, verdict_excerpt } => {
    // parse the confidence out of the verdict (already available from the
    // reviewer comment latest in this iteration -- pass it through or re-read).
    let conf = current_below_threshold_confidence;

    // 1. Idempotency: one dispatch per SHA.
    if self.remediation_dispatched.contains(project_id, pr.number, &head_sha) {
        trace!("remediation already dispatched for this revision"); continue;
    }

    // 2. Confidence-not-improving guard (research Q5) -- check BEFORE bumping.
    if let Some(prev) = self.remediation_attempts.last_confidence(project_id, pr.number) {
        if conf <= prev {
            escalate("confidence not improving ({conf} <= {prev}) after remediation");
            continue;
        }
    }

    // 3. Bound: attempts across SHAs.
    let attempt = self.remediation_attempts.count(project_id, pr.number);
    if attempt >= criteria.max_remediation_attempts {
        escalate("remediation budget exhausted ({attempt}/{max})");
        continue;
    }

    // 4. Commit to dispatching this SHA.
    self.remediation_dispatched.record_if_new(project_id, pr.number, &head_sha);
    self.remediation_attempts.record(project_id, pr.number, conf); // bump + store conf

    // 5. Post the @adf:pr-remediation trigger comment via OutputPoster.
    let body = format!(
        "Auto-merge blocked: {reason}.\n\n\
         ## Reviewer findings (verbatim)\n\n{verdict_excerpt}\n\n\
         @adf:pr-remediation address the findings above on this PR branch \
         (attempt {n}/{max}).",
        n = attempt + 1, max = criteria.max_remediation_attempts);
    if let Some(poster) = &self.output_poster {
        let _ = poster.post_raw_for_project(project_id, pr.number, &body).await;
    } else {
        warn!("no OutputPoster configured; cannot dispatch remediation");
    }
}
```

`escalate(msg)` reproduces today's `HumanReviewNeeded` log AND posts a short
escalation comment (one-shot, guarded by a TTL set like the existing failure-issue
dedupe, so repeated ticks do not spam). The escalation comment carries NO
`@adf:` mention so it never re-triggers the loop.

Note: the loop's natural arming property (research Q6): after the fix lands, the
head SHA changes, so `remediation_dispatched.contains(..,new_sha)` is false and
the next CONDITIONAL verdict on the new SHA arms exactly one more dispatch -- but
only if confidence improved (guard) and the budget is not exhausted (counter).
Until the fix lands, every tick sees the same SHA and skips (idempotency).

### 3.5 Reviewer-misclassification safety (research R2)

The `@adf:pr-remediation` trigger comment is authored by the orchestrator's
OutputPoster login (not `PR_REVIEWER_LOGIN`) and contains no `Last reviewed
commit:` footer, so `is_pr_reviewer_comment` (`pr_poller.rs:249-254`) already
excludes it from `latest_reviewer_comment`. We pin this with a regression test
(7.3). The escalation comment is likewise non-reviewer.

### 3.6 Fix-agent INPUT contract (structured-pr-review fields consumed)

The fix-agent parses the SAME structured-pr-review output the reviewers emit
(UNCHANGED). It treats these fields as read-only input:

- Confidence header: `confidence N/5` (the gating signal; the agent must raise it
  above `min_confidence`).
- `Inline Findings` section: the list of findings, each tagged P0/P1/P2. The
  agent addresses every P1 (and any P2 it can) so the re-review raises confidence.
  P0 never reaches the fix-agent (P0 escalates immediately).
- P0/P1/P2 counts (informational; the agent confirms `p0_count == 0` holds, since
  remediation is CONDITIONAL-only).

The fix-agent receives these as the trigger comment body (the verbatim Findings
excerpt) plus the PR context via `gitea_issue`. It does NOT call the reviewer
skill; it only reads the reviewer output.

## 4. File changes (exact)

All paths under `/tmp/agents-fix/`.

### 4.1 `crates/terraphim_orchestrator/src/pr_poller.rs`
- Add variant to `EvaluationOutcome` (after `HumanReviewNeeded`):
  `Remediate { head_sha: String, reason: String, verdict_excerpt: String }`.
- In `evaluate_pr_verdict`, replace the final `match pr_review::evaluate(...)`
  HumanReviewNeeded arm with the CONDITIONAL classification (3.1). Add a private
  helper `fn findings_excerpt(body: &str) -> String` (3.2).
- Add `pub struct RemediationAttempts` with the API in 5.2.

### 4.2 `crates/terraphim_orchestrator/src/pr_review.rs`
- Add `max_remediation_attempts: u32` (default 3) to `AutoMergeCriteria` and its
  `Default`. No change to `evaluate` logic. Serde default so existing TOML
  configs deserialize unchanged.

### 4.3 `crates/terraphim_orchestrator/src/lib.rs`
- Add fields to `AgentOrchestrator`:
  `remediation_dispatched: pr_poller::AutoMergeDedupeSet`,
  `remediation_attempts: pr_poller::RemediationAttempts`,
  and a `remediation_escalated: <TTL-dedupe like the failure-issue set>` to
  one-shot the escalation comment.
- Initialise the three fields in the constructor (beside `auto_merge_enqueued`).

### 4.4 `crates/terraphim_orchestrator/src/auto_merge_impl.rs`
- Add the `EvaluationOutcome::Remediate` arm (3.4) inside the `match outcome`
  block, between the `HumanReviewNeeded` and `NoReviewerComment` arms.
- Factor an `async fn escalate_review(&mut self, project, pr_number, reason)`
  helper used by the exhaustion/not-improving paths (logs like today + one-shot
  comment).
- The `#[cfg(feature = "quickwit")]` PrReviewed emission (`:178-205`): extend
  `has_verdict` to include `Remediate { .. }` so CONDITIONAL verdicts still emit a
  `CONDITIONAL` PrReviewed event.

### 4.5 `crates/terraphim_orchestrator/src/agent_run_command.rs`
- Implement `run_synthetic` (currently a stub returning exit 1, `:434-464`) for
  the `SyntheticEvent::PullRequest` arm: resolve the named agent (repo-local via
  config), build the synthetic env vars (`SyntheticEvent::env_vars`, already
  present `agent_runner.rs:94`), clone the `AgentDefinition`, inject the PR
  context into the task (and optional `--findings <path>` fixture body), and spawn
  it through the same local-spawn path `adf --local --agent` uses. Return exit 0
  on a clean spawn, non-zero on resolution/spawn failure. The Push arm may remain
  a clear "not supported for synthetic" error for this issue's scope.

### 4.6 `crates/terraphim_orchestrator/src/bin/adf.rs`
- No new flags required (`adf agent run NAME --synthetic-event pr --pr N
  [--project ID]` and `adf --local --agent NAME` already parse). Verify the
  `--pr`/`--project`/optional `--findings` wiring reaches `run_synthetic`; add
  `--findings <path>` if not already present.

### 4.7 Target repo `.terraphim/adf.toml` (config artefact, see 6)
- Add the `[[agents]]` `pr-remediation` block. This lives in the TARGET repo, not
  the orchestrator crate; the design ships it as a documented template.

### 4.8 Tests
- `crates/terraphim_orchestrator/src/pr_poller.rs` `mod tests` (pure).
- `crates/terraphim_orchestrator/tests/auto_merge_tests.rs` (handler +
  regression; extend `InMemoryPrTracker` to capture posted comments).
- End-to-end fake-Gitea axum test (M1/#2185 pattern).

## 5. API signatures (new / changed public surface)

### 5.1 `EvaluationOutcome` (pr_poller.rs)
```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvaluationOutcome {
    Merge { head_sha: String },
    HumanReviewNeeded { reason: String },
    /// NEW: below-threshold confidence, no P0, otherwise clean (CONDITIONAL).
    /// `verdict_excerpt` is the verbatim reviewer Findings section.
    Remediate {
        head_sha: String,
        reason: String,
        verdict_excerpt: String,
    },
    NoReviewerComment,
    ParseError { reason: String },
}
```

### 5.2 `RemediationAttempts` (pr_poller.rs)
```rust
/// Per-(project, pr) remediation accounting. Keyed WITHOUT the head SHA so
/// attempts accumulate across fix revisions (a fix changes the SHA).
/// In-memory; resets on restart. Confidence is the latest below-threshold
/// coordinator confidence recorded at dispatch time.
#[derive(Debug, Default)]
pub struct RemediationAttempts {
    by_project: HashMap<String, HashMap<u64, AttemptState>>,
}

#[derive(Debug, Clone, Copy)]
struct AttemptState { count: u32, last_confidence: u8 }

impl RemediationAttempts {
    pub fn new() -> Self;
    /// Current attempt count for (project, pr); 0 if never dispatched.
    pub fn count(&self, project: &str, pr: u64) -> u32;
    /// Last recorded below-threshold confidence, if any.
    pub fn last_confidence(&self, project: &str, pr: u64) -> Option<u8>;
    /// Bump the count and store the confidence recorded at this dispatch.
    pub fn record(&mut self, project: &str, pr: u64, confidence: u8);
}
```

### 5.3 `evaluate_pr_verdict` (signature unchanged)
Same signature; new return possibility `EvaluationOutcome::Remediate`. The
`findings_excerpt` helper is private:
```rust
fn findings_excerpt(body: &str) -> String; // slices the Inline Findings section
```

### 5.4 `AutoMergeCriteria` (pr_review.rs)
```rust
pub struct AutoMergeCriteria {
    // ... existing fields unchanged ...
    /// Max bounded autonomous remediation attempts per (project, pr) across
    /// fix revisions before escalating to human review. Default 3.
    #[serde(default = "default_max_remediation_attempts")]
    pub max_remediation_attempts: u32,
}
fn default_max_remediation_attempts() -> u32 { 3 }
```

### 5.5 `run_synthetic` (agent_run_command.rs, signature unchanged; body implemented)
```rust
pub fn run_synthetic(
    config: &OrchestratorConfig,
    agent_name: &str,
    project: Option<String>,
    event: SyntheticEvent,   // was `_event`
    format: OutputFormat,
) -> ExitCode;
```

## 6. The repo-local fix-agent (`.terraphim/adf.toml` template)

A DISTINCT repo-local `pr-remediation` agent (NOT a mode of
`implementation-swarm`, which opens NEW PRs). Subscription-only `cli_tool =
"claude"` (C1). `Skill,Task` must be in the CLI allowed-tools so the
`/disciplined-*` skills are invokable.

```toml
[[agents]]
name = "pr-remediation"
layer = "Core"
cli_tool = "claude"
# Subscription-only model (C1); leave to KG routing or set a subscription id.
# NEVER an `opencode/` or `github-copilot/` prefix.
persona = "ferrox"
terraphim_role = "Ferrox Rust"
skill_chain = ["disciplined-research", "disciplined-design", "disciplined-implementation", "disciplined-verification"]
# Skill,Task enable the /disciplined-* skills inside the agent CLI.
allowed_tools = "Skill,Task,Read,Edit,Write,Bash"
enabled = true
# `project` is set automatically when loaded via [[project_sources]] (#2203),
# so resolve_mention binds @adf:pr-remediation repo-locally.
task = """Remediate the structured pr-review findings on the CURRENT PR. Do NOT
open a new PR. Do NOT merge.

INPUT CONTRACT (read-only): the triggering comment body contains the verbatim
structured pr-review output -- the confidence header (confidence N/5), the
Inline Findings list (each tagged P0/P1/P2), and the P0/P1 counts. There are no
P0 findings (remediation is CONDITIONAL-only).

1. Read the PR ($ADF_EVENT_PR_NUMBER) and the latest pr-reviewer verdict comment
   on it. Identify the head ref (the PR source branch), NOT main.
2. git fetch && git checkout <pr-head-ref>   # the SAME branch the PR points at
3. Apply the disciplined skills to address EVERY Inline Finding that lowered
   confidence (all P1, and any P2 you can), raising confidence above the
   auto-merge threshold:
     /disciplined-research  -> understand each finding in context
     /disciplined-design    -> plan the minimal fix
     /disciplined-implementation -> apply the fix
     /disciplined-verification   -> prove it
4. Run: cargo check && cargo clippy -- -D warnings && cargo fmt --all -- --check
   and the affected `cargo test`.
5. Commit referencing the PR and push to the SAME branch (this re-triggers the
   four verdict checks; the SAME structured reviewers re-run on the new SHA):
     git add -A
     git commit -m "fix: address pr-review findings on PR #$ADF_EVENT_PR_NUMBER"
     git push origin HEAD
6. Post a short remediation note on the PR summarising what was fixed. Do NOT
   include an @adf: mention (it must not re-trigger the loop) and do NOT merge.

If you cannot raise confidence (a finding needs human judgement), post a note
saying so and stop -- the orchestrator's confidence-not-improving guard will then
escalate to a human on the next tick.
"""
schedule = ""   # event-only; dispatched by @adf:pr-remediation mention
capabilities = ["remediation", "rust-development"]
event_only = true
```

## 7. Test strategy (no mocks; edition 2024; British English; no `timeout`)

### 7.1 Pure-layer unit tests (`pr_poller.rs` `mod tests`)
- CONDITIONAL (`confidence < min`, `p0_count == 0`, status ReadyForPolicy,
  SHA-bound) -> `EvaluationOutcome::Remediate` with non-empty `verdict_excerpt`.
- P0 present (`p0_count > 0`, confidence < min) -> `HumanReviewNeeded`
  (immediate escalate; regression).
- `confidence >= min` -> `Merge` (unchanged).
- diff-over-cap -> `HumanReviewNeeded` (regression: existing test stays green).
- non-agent-author -> `HumanReviewNeeded` (regression).
- status-failure / status-pending -> `HumanReviewNeeded` (regression).
- stale-review (SHA mismatch) -> `HumanReviewNeeded` (regression).
- `findings_excerpt` slices the Inline Findings section; falls back to the whole
  (capped) body when no heading is present.
- `RemediationAttempts`: `count` starts 0; `record` bumps and stores confidence;
  `last_confidence` reflects the last `record`.

### 7.2 Handler-layer tests (`tests/auto_merge_tests.rs`, `InMemoryPrTracker`)
Extend `InMemoryPrTracker` with a posted-comment capture (e.g. an
`Arc<Mutex<Vec<(u64, String)>>>` populated by a `post_comment` method on the
in-memory poster) so assertions can read the trigger comment body. No mocking
framework -- real in-memory trait impls.
- One CONDITIONAL verdict -> exactly one `@adf:pr-remediation` comment posted;
  the body contains the verbatim Findings excerpt.
- Re-polling the SAME head SHA -> NO second dispatch (per-SHA idempotency).
- A NEW SHA with improved confidence (still < min) -> exactly one more dispatch
  (attempt 2), guard passes because confidence rose.
- A NEW SHA with same/lower confidence -> early escalation, no dispatch.
- `max_remediation_attempts` reached across distinct SHAs (all with rising
  confidence) -> escalation, no further dispatch.
- A later SHA with `confidence >= min` -> `Merge` enqueued (loop exits up); no
  remediation comment.

### 7.3 Reviewer-misclassification regression
- Post the `@adf:pr-remediation` trigger comment AND the escalation comment into
  `InMemoryPrTracker`; assert `latest_reviewer_comment` still returns the
  pr-reviewer comment and `is_pr_reviewer_comment` is false for both injected
  comments (pins research R2).

### 7.4 End-to-end (real fake-Gitea axum server, M1/#2185 pattern)
- Stand up the fake-Gitea axum server. Seed a PR with a CONDITIONAL reviewer
  comment + all required statuses green. Run one poll tick: assert the trigger
  comment lands via real HTTP. Then mutate the server state to a new head SHA
  with an improved (>=min) reviewer verdict and required statuses green; run a
  tick: assert an AutoMerge is enqueued. No mocks; real HTTP against the in-process
  server.

### 7.5 Local-flow smoke (`run_synthetic`)
- `adf agent run pr-remediation --synthetic-event pr --pr N --findings <fixture>`
  resolves the repo-local agent and reaches a clean spawn (exit 0) in a temp repo
  with a `.terraphim/adf.toml`; previously this returned exit 1 (stub).

## 8. Implementation step sequence (reviewable commits)

1. (pure) Add `EvaluationOutcome::Remediate` + `findings_excerpt` +
   CONDITIONAL branch in `evaluate_pr_verdict`. Add the pure-layer tests (7.1).
   All existing pr_poller tests stay green. -- self-contained commit.
2. (config) Add `max_remediation_attempts` to `AutoMergeCriteria` with a serde
   default. -- self-contained.
3. (state) Add `RemediationAttempts` + tests; add the three `AgentOrchestrator`
   fields and constructor init. -- self-contained.
4. (handler) Add the `Remediate` poll arm + `escalate_review` helper; extend the
   quickwit `has_verdict`. Add handler tests (7.2) and the reviewer-misclass
   regression (7.3). -- the behavioural commit.
5. (config artefact + doc) Add the `pr-remediation` `.terraphim/adf.toml` block
   template and the local-flow doc (`docs/adf/pr-remediation-loop.md`).
6. (local flow) Implement `run_synthetic` for the PR event; wire `--findings`;
   add the local-flow smoke test (7.5).
7. (e2e) Add the fake-Gitea end-to-end test (7.4).
8. Run `cargo check && cargo clippy -- -D warnings && cargo fmt --all -- --check
   && cargo test -p terraphim_orchestrator`. Update Gitea #2264.

Steps 1-4 are the orchestrator-core change and can land before 5-7; each is
independently testable and reviewable.

## 9. Rollback

- The change is gated behind `max_remediation_attempts`. Setting it to `0` makes
  the `Remediate` arm escalate immediately (attempt budget exhausted on the first
  tick), reproducing today's `HumanReviewNeeded`-only behaviour without a code
  revert -- an operational kill-switch.
- A code revert is clean: the `Remediate` variant, the arm, the three fields, and
  `RemediationAttempts` are additive; reverting them restores the prior
  `evaluate_pr_verdict` mapping. The `run_synthetic` implementation and config
  field are independent and can stay.
- No schema/persistence migration (in-memory state), so rollback carries no data
  cleanup.

## 10. Risks (carried from research, with design mitigations)

- R1 (medium) in-memory counter resets on restart -> total attempts can exceed
  the cap across restarts. Mitigation: the confidence-not-improving guard
  (checked BEFORE bumping) bounds thrash regardless of the counter. Fast-follow:
  persist `RemediationAttempts` via the `MentionCursor` SQLite operator.
- R2 (medium) trigger/escalation comment misclassified as a reviewer verdict.
  Mitigation: no `Last reviewed commit:` footer + non-reviewer login; pinned by
  test 7.3.
- R3 (low) fix-agent pushes to the wrong branch (main). Mitigation: the task
  prompt explicitly checks out the PR head ref and a verification step asserts
  the branch; the stale-SHA guard (`auto_merge_impl.rs:414-423`) limits blast
  radius.
- R4 (low) Findings text not extracted by the P0/P1 parser. Mitigation:
  `verdict_excerpt` carries the verbatim Findings slice, not a reconstruction.
- R5 (low) `run_synthetic` spawn path divergence from `--local`. Mitigation:
  reuse the exact local-spawn helper `adf --local --agent` uses; smoke test 7.5.

## 11. Open items resolved from research

- U1 NO-GO vs CONDITIONAL marker: confirmed the code derives it from `p0_count`
  (`auto_merge_impl.rs:188`); this design reuses that exact rule -- only
  `p0_count == 0` + below-threshold confidence is CONDITIONAL/remediable.
- U2 `run_synthetic`: implemented as part of #2264 (required for the local flow),
  step 6.
- U3 `max_remediation_attempts`: lives on `AutoMergeCriteria` (default 3), serde
  default so existing configs are unaffected.
