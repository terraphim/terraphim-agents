# Research: ADF Autonomous PR Remediation Loop (Gitea terraphim-ai#2264)

Phase 1 disciplined-research. No design or implementation here. Code grounded
against `/tmp/agents-fix` (terraphim-agents, HEAD `5a030cf`),
crate `crates/terraphim_orchestrator`, Rust edition 2024.

## 1. Problem statement and success criteria

When a PR clears every CI/gate check but the coordinator confidence verdict is
below the auto-merge threshold (default `min_confidence = 5`), the orchestrator
emits `EvaluationOutcome::HumanReviewNeeded` whose only effect is
`tracing::info!("PR requires human review")` and then stops
(`auto_merge_impl.rs:233-240`). No fix is attempted; the PR stalls until a human
intervenes. Motivating case: terraphim-agents#1 -> PR #17, all 4 checks green,
reviewers 4/5 + 3/5 + 3/5, coordinator 3/5 -> stalled with no remediation.

CTO directive: a below-threshold verdict must FIRST trigger a bounded autonomous
remediation loop. A repo-local fix-agent consumes the reviewer findings, applies
the disciplined engineering skills (research -> design -> implementation ->
verification), and commits to the SAME PR branch. The new commit changes the
head SHA, which re-triggers the four verdict checks
(`native-ci/build(push)`, `adf/pr-reviewer`, `adf/validation`,
`adf/verification`); the poller re-evaluates on the next tick. Escalate to a
human ONLY after the loop is exhausted or on unfixable conditions.

Success criteria:
- A below-threshold (CONDITIONAL) verdict dispatches exactly one remediation
  attempt per PR head SHA, never an unbounded stream.
- Attempts are bounded by a configurable maximum ACROSS head SHAs; once
  exhausted, behaviour falls back to today's `HumanReviewNeeded` log + an
  escalation issue/comment.
- An improved verdict (>= threshold) on a later SHA flows straight to `Merge` as
  it does today -- the remediation path is purely additive on the
  below-threshold branch.
- P0-bearing verdicts and reviewer NO-GO escalate immediately (no remediation).
- One in-flight remediation per PR; the per-tick poll never re-dispatches while
  a fix-agent is still working or before its commit lands.
- A documented LOCAL flow runs the fix-agent for one real PR offline.
- No mocks; tests drive the in-memory `PrTracker`/`AutoMergeExecutor` traits and,
  for end-to-end, a real fake-Gitea axum server.

## 2. Essential questions (the vital few)

EQ1. Where is the minimal, surgical hook so a below-threshold verdict branches
into remediation without disturbing the `Merge` / status-gate paths?

EQ2. How is the attempt count bounded ACROSS head SHAs (a fix changes the SHA,
so any SHA-keyed counter resets every attempt and never terminates)?

EQ3. How does the fix-agent get dispatched and receive the reviewer findings as
context, reusing existing dispatch machinery rather than inventing a parallel
one?

These three decide the architecture. Everything else (agent contract, local
flow, tests) follows once they are settled.

## 3. Existing system analysis (verified by reading the code)

### 3.1 Verdict evaluation -- the pure core
- `pr_review::evaluate(verdict, pr, criteria) -> AutoMergeDecision` returns
  `HumanReviewNeeded(reason)` when `verdict.confidence < criteria.min_confidence`
  (`pr_review.rs:167-171`). The reason string is human-readable and currently
  the only carried signal.
- `pr_review::ReviewVerdict` carries `confidence: u8`, `p0_count`, `p1_count`,
  `p2_count`, `all_criteria_met`, `comment_id`, `commit_short_hash`
  (`pr_review.rs:28-46`). It does NOT distinguish "confidence too low but
  otherwise clean" (CONDITIONAL) from "P0 present" (NO-GO) at the
  `AutoMergeDecision` level -- both collapse to `HumanReviewNeeded(reason)`.
- `pr_poller::evaluate_pr_verdict(pr, comments, head_statuses, criteria,
  required_contexts) -> EvaluationOutcome` (`pr_poller.rs:295-397`) is a PURE
  function. It runs the status gate first, then structural SHA-bind, then
  `pr_review::evaluate`. The four `EvaluationOutcome` variants today are
  `Merge`, `HumanReviewNeeded`, `NoReviewerComment`, `ParseError`
  (`pr_poller.rs:230-242`).

### 3.2 The poll loop and the gap
- `auto_merge_impl.rs::poll_pending_reviews_for_project` (`:103-258`) per tick:
  rate-limits, fetches comments + head statuses, calls `evaluate_pr_verdict`,
  then matches the outcome. The `Merge` arm guards with
  `self.auto_merge_enqueued.record_if_new(project, pr.number, &head_sha)` and
  enqueues `DispatchTask::AutoMerge`. The `HumanReviewNeeded` arm only logs
  (`:233-240`) -- this is the gap.
- `auto_merge_enqueued` is a `pr_poller::AutoMergeDedupeSet` (`lib.rs:344`):
  in-memory `HashMap<String, HashSet<(u64, String)>>` keyed by
  `(project, (pr_number, head_sha))` (`pr_poller.rs:483-511`). It does NOT
  survive an orchestrator restart.
- `pr_poll_rate_limiter` enforces a 60s floor per `(project, pr)`
  (`pr_poller.rs:449-479`) -- already throttles per-PR work to once per minute,
  not once per tick.

### 3.3 Stale-verdict guard (already prevents thrash with the gate)
- `handle_auto_merge_for_project` (`:368-468`) re-lists open PRs and aborts the
  merge if `live.head_sha != head_sha` (`:414-423`) and re-verifies required
  statuses against the live head (`:425-468`). So a fix-commit that moves the
  SHA cleanly invalidates any stale in-flight merge decision -- the same
  property protects remediation from racing the gate.

### 3.4 Dispatch machinery
- `dispatcher::DispatchTask` is the unified enum (`dispatcher.rs:13-109`) with
  `TimeDriven`, `IssueDriven`, `MentionDriven`, `ReviewPr`, `AutoMerge`,
  `PostMergeTestGate`, `Push`. Priority scores at `:274-298`
  (`MentionDriven`=200, `ReviewPr`=400, `AutoMerge`=500). Adding a variant
  requires touching `project()`, `compute_priority`, `task_source`, and the
  drain match in `reconcile_impl.rs:269-316`.
- The drain loop (`reconcile_impl.rs:269-316`) dispatches each task to a
  `handle_*` method. `MentionDriven` is currently only logged in the drain
  (`:285-295`) -- mention dispatch actually happens earlier in
  `mentions_impl.rs::poll_mentions` (NOT via the queue drain).

### 3.5 Mention-based dispatch (the proven repo-local spawn path)
- `mentions_impl.rs` polls PR/issue comments, resolves `@adf:[project/]name`
  via `mention.rs::resolve_mention` (`:439-497`), then builds the agent's prompt
  by cloning the `AgentDefinition` and overriding `task` with the chain context
  and setting `gitea_issue` (`mentions_impl.rs:310-312`), then calls
  `spawn_agent(&mention_def)`. This is exactly the "consume a comment, run a
  repo-local agent against the issue/PR" shape remediation needs.
- `mention.rs::resolve_mention` already enforces repo-local resolution: an
  unqualified `@adf:name` prefers an agent bound to the hinted project, falls
  back to a project-less agent, and rejects disabled agents (`:439-497`).
- Per-issue flood protection exists: `MentionTracker` caps
  `max_dispatches_per_issue` (`mention.rs:547-577`), and a per-tick
  `max_dispatches` plus `MentionCursor.processed_comment_ids` prevent replay.

### 3.6 spawn_agent / agent contract
- `spawn_impl.rs::spawn_agent` -> `spawn_agent_with_event` (`:29-40`) gates on
  project pause, disk, budget, pre-check; selects a model via KG routing or
  `def.model`; composes the persona metaprompt + `skill_chain` content into the
  prompt (`:308-348`).
- `AgentDefinition` fields (`config.rs:755-837`): `name`, `cli_tool`, `task`,
  `model: Option<String>`, `default_tier`, `provider`, `skill_chain: Vec<String>`,
  `gitea_issue: Option<u64>`, `event_only: bool`, `project: Option<String>`,
  `enabled`, plus pre_check, persona, terraphim_role.
- Repo-local agents load from `<root>/.terraphim/adf.toml` via
  `[[project_sources]]` -> `config::merge_project_sources` (`config.rs:1648-1699`,
  #2203). Agents get `project = Some(project_id)`; secrets stay central.
- The example `implementation-swarm` agent (`orchestrator.example.toml:145-177`)
  is the template: `cli_tool = "claude"`, persona `ferrox`,
  `skill_chain = ["disciplined-research", "disciplined-design",
  "disciplined-implementation", "disciplined-verification",
  "disciplined-validation"]`, a multi-step `task` that branches, implements,
  runs `cargo check/clippy/fmt/test`, commits and pushes.

### 3.7 Comment posting (for escalation and context delivery)
- `output_poster.rs::post_raw_for_project(project, issue_number, body)`
  (`:286-316`) posts a Gitea comment. The orchestrator holds an
  `Option<OutputPoster>`. This is how a remediation `@adf:` trigger comment or an
  escalation comment is written back.

### 3.8 Local flow surface (today)
- `adf --local --agent NAME` (`bin/adf.rs:586-789`) discovers
  `.terraphim/adf.toml`, validates, resolves the agent, and spawns it locally.
- `adf agent run NAME --synthetic-event <pr|push> [--pr N] [--project ID]`
  (`bin/adf.rs:204-216, 428`) -> `agent_run_command.rs::run_synthetic`.
  CRITICAL FINDING: `run_synthetic` is a STUB (`agent_run_command.rs:434-464`)
  that prints "synthetic run not yet implemented" and returns exit 1. The
  synthetic-event JSON builder for PR events exists in
  `bin/adf-ctl.rs::build_synthetic_event` (`:497-542`, the `PullRequest` arm),
  and `--direct --local` dispatch is wired, but the agent-run synthetic path is
  not. The local flow for remediation therefore needs real wiring, not just a
  new flag.

### 3.9 Test harness (no mocks)
- `tests/auto_merge_tests.rs` defines `InMemoryPrTracker` implementing
  `PrTracker` (`:100-155`) and drives `poll_pending_reviews_for_project`
  directly, asserting on `dispatcher().stats().by_source` counts (`:188-196`).
  `tests/auto_merge_execution_tests.rs` + `tests/auto_merge_tests.rs` (the
  M1/#2185 work) also stand up a real fake-Gitea axum server. Both patterns are
  available and mock-free.

## 4. Findings against each research question

### Q1 -- Hook point (EQ1)
Recommended: introduce a NEW `EvaluationOutcome` variant rather than overloading
the existing `HumanReviewNeeded` arm, AND surface the distinction at the
`AutoMergeDecision` / verdict level so the pure layer stays the single source of
classification truth.

Two-part minimal change:
1. In `pr_review.rs`, classify the below-threshold case. Today `evaluate`
   returns `HumanReviewNeeded(reason)` for both "low confidence, otherwise clean"
   and "P0 present". Remediation must distinguish them. Cheapest surgical option:
   keep `evaluate` as-is and let `evaluate_pr_verdict` inspect the parsed
   `ReviewVerdict` (it already has `verdict.p0_count`, `verdict.confidence`,
   `verdict.all_criteria_met`) to decide which outcome to emit. This avoids
   widening the `AutoMergeDecision` enum and keeps the change inside
   `evaluate_pr_verdict`.
2. In `pr_poller.rs`, add `EvaluationOutcome::Remediate { head_sha, reason,
   verdict_excerpt }` (carrying the reviewer comment body / Inline Findings for
   the fix-agent). `evaluate_pr_verdict` emits `Remediate` when the gate failure
   is solely a below-threshold confidence with `p0_count == 0` and no reviewer
   NO-GO marker; it keeps emitting `HumanReviewNeeded` for P0/NO-GO/diff-cap/
   non-agent-author/status failures.

Then `auto_merge_impl.rs` gains a `Remediate` arm next to the existing
`HumanReviewNeeded` arm (`:233`). This is additive: the status-gate and `Merge`
paths are untouched, and every existing test that asserts `HumanReviewNeeded`
for P0/diff/author cases stays green because those still map to
`HumanReviewNeeded`.

Rationale for a new variant over reusing the arm: the poll loop must take a
materially different action (dispatch + attempt accounting + idempotency) and
needs structured data (the findings excerpt). Stuffing that into the
free-text `reason` of `HumanReviewNeeded` would couple two behaviours and break
the "pure function classifies, handler acts" separation the module documents.

### Q2 -- Attempt accounting across head SHAs (EQ2)
The existing `AutoMergeDedupeSet` is keyed by `(project, pr_number, head_sha)`
(`pr_poller.rs:496`). A fix-commit changes `head_sha`, so a SHA-keyed counter
would reset to zero each attempt and never bound the loop. Remediation needs a
SEPARATE counter keyed by `(project, pr_number)` ONLY -- the SHA must be
excluded from the key so attempts accumulate across revisions.

Two state slots are needed (both new fields on `AgentOrchestrator`, mirroring
the in-memory style of `auto_merge_enqueued`):
- A `(project, pr_number) -> attempt_count` map to BOUND the loop
  (`max_remediation_attempts`, default proposed 3).
- A `(project, pr_number, head_sha) -> in-flight` marker (or reuse a dedicated
  dedupe set keyed by SHA) for IDEMPOTENCY -- ensures one dispatch per revision
  so the per-tick poll does not re-fire while the fix-agent works on the current
  SHA (see Q6).

Persistence: today `auto_merge_enqueued` is in-memory and resets on restart
(`pr_poller.rs:483`, `lib.rs:998`). For parity and simplicity, the attempt
counter MAY also start in-memory. RISK: an orchestrator restart resets the
counter, so a thrashing PR could exceed `max_remediation_attempts` in total
across restarts. Mitigation options, in order of effort:
(a) accept in-memory and rely on the per-SHA idempotency marker + the
    confidence-not-improving escalation (Q5) to bound thrash in practice;
(b) persist the counter via the same SQLite operator `MentionCursor` uses
    (`mention.rs:148-222`) under a key like
    `adf/remediation_attempts/<project>/<pr>`. Recommendation: ship (a) for the
    first cut to keep the change surgical, and note (b) as a fast-follow if
    restart-thrash is observed. The confidence-not-improving guard (Q5) is the
    real safety net; the counter is a coarse backstop.

### Q3 -- Dispatch mechanism (EQ3)
Recommended: REUSE the mention-based dispatch path by having the `Remediate`
arm post an `@adf:<fix-agent>` comment on the PR via
`output_poster.post_raw_for_project` (`output_poster.rs:286`), letting the
existing `mentions_impl.rs::poll_mentions` resolve and spawn the repo-local
agent. Tradeoffs:

Reuse-mention (recommended):
- Pros: no new `DispatchTask` variant, no new drain arm, no new spawn wiring;
  inherits `MentionCursor` replay protection, `MentionTracker` per-issue flood
  caps, repo-local `resolve_mention`, persona/skill_chain composition, and the
  pause/budget/disk gates in `spawn_agent`. The fix-agent receives the full
  reviewer findings naturally because the comment body it is mentioned in can
  embed the verdict excerpt + Inline Findings.
- Cons: indirection (verdict -> post comment -> next tick mention poll -> spawn);
  the remediation trigger comment is itself a comment the poller must not
  mistake for a reviewer verdict (it is not pr-reviewer-authored and carries no
  `Last reviewed commit:` footer, so `is_pr_reviewer_comment` already excludes
  it -- `pr_poller.rs:249-254`).

New `DispatchTask::Remediate` variant:
- Pros: direct, no comment round-trip, explicit in the queue/stats.
- Cons: must touch `DispatchTask` (4 sites), add a `handle_remediate` that
  re-implements context assembly + spawn, and re-implement flood/idempotency
  that mentions already provide. Larger surface, against the "surgical" constraint.

Decision lean: reuse-mention for the first cut. The fix-agent receives the
reviewer findings as the trigger comment body: the `Remediate` arm composes a
comment containing the verdict reason, the confidence, and the verbatim
`Inline Findings` section parsed from the reviewer comment, ending with
`@adf:<fix-agent> remediate this PR`. The `verdict_excerpt` carried on the
`Remediate` outcome (Q1) is exactly this payload.

### Q4 -- Fix-agent contract
A distinct repo-local agent (proposed name `pr-remediation`) defined in
`<repo>/.terraphim/adf.toml`, NOT a mode of `implementation-swarm` (the swarm
picks the highest-PageRank issue and opens a NEW PR/branch; remediation must
operate on an EXISTING PR branch). Contract:
- `cli_tool = "claude"` (subscription-only per C1; NEVER `opencode/` or
  `github-copilot/` prefixes). Model: a subscription model id or left to KG
  routing; `claude` accepts `--model` (`spawn_impl.rs:122-125`).
- `skill_chain = ["disciplined-research", "disciplined-design",
  "disciplined-implementation", "disciplined-verification"]` -- the four-phase
  V applied to the fix. `Skill,Task` must be in the agent CLI allowed-tools so
  the `/disciplined-*` skills are invokable (per the project's documented
  Symphony lesson on `--allowedTools Skill,Task`).
- `task` prompt skeleton: read the verdict + Inline Findings (delivered as the
  trigger comment body / via `gitea_issue` context); check out the PR branch
  (the head ref, not main); apply disciplined-research -> design ->
  implementation -> verification to address each finding; run
  `cargo check && cargo clippy -- -D warnings && cargo fmt --all -- --check`
  and the affected `cargo test`; commit with a message referencing the PR and
  push to the SAME PR branch (which re-triggers the gate). It must NOT open a
  new PR and must NOT merge.
- `project = Some(<project_id>)` so `resolve_mention` binds it repo-locally;
  `enabled = true`.

### Q5 -- Escalation / termination (no infinite loop, no thrash)
Immediate-escalate (skip remediation, go straight to today's
`HumanReviewNeeded` behaviour + an escalation comment/issue):
- `verdict.p0_count > 0` -- P0 needs human judgement.
- Reviewer NO-GO marker (vs CONDITIONAL). The reviewer comment encodes verdict
  class; today `auto_merge_impl.rs:186-190` derives "NO-GO" when `p0_count > 0`
  and "CONDITIONAL" otherwise for the quickwit event. Reuse the same rule: only
  CONDITIONAL (low confidence, no P0) is remediable.
- Non-agent author, diff over `max_diff_loc`, or any required-status failure --
  these already map to `HumanReviewNeeded` and stay there.

Loop termination:
- `attempt_count >= max_remediation_attempts` (default 3) for `(project, pr)`
  -> escalate.
- Confidence-not-improving guard: track the last remediated confidence per
  `(project, pr)`; if a fresh below-threshold verdict's confidence is `<=` the
  previously recorded one, escalate immediately rather than spending another
  attempt. This is the primary defence against thrash and against the
  in-memory-counter-reset risk (Q2).
- Parse errors and missing reviewer comments are NOT remediation triggers (they
  stay `ParseError` / `NoReviewerComment`).

No-infinite-loop argument: each successful remediation produces a NEW head SHA;
the per-SHA idempotency marker (Q6) guarantees at most one dispatch per SHA, the
`(project, pr)` counter caps total attempts, and the not-improving guard cuts
the loop short when the fix-agent is not making progress. A fix that yields a
>= threshold verdict exits via `Merge`. A fix that yields the same/worse
confidence escalates. A fix-agent that fails to push leaves the SHA unchanged,
so the idempotency marker for that SHA stays set and no re-dispatch occurs until
a new SHA appears.

### Q6 -- Concurrency / idempotency
The poll runs every tick (throttled to 60s per PR by `pr_poll_rate_limiter`).
To guarantee one in-flight remediation per PR:
- Before dispatching, `record_if_new(project, pr, head_sha)` against a
  remediation-specific SHA-keyed dedupe set (mirrors `auto_merge_enqueued`,
  `pr_poller.rs:496`). If the current head SHA is already recorded, skip --
  the fix-agent is either still working on this SHA or has not yet pushed.
- The `MentionCursor.processed_comment_ids` + per-tick `max_dispatches` in
  `mentions_impl.rs` provide a second layer: the trigger comment is processed
  once. Combined with `MentionTracker`'s per-issue cap, the same PR cannot spawn
  multiple fix-agents in a tick.
- Because remediation produces a new SHA, the SHA-keyed marker naturally "arms"
  the next attempt only after the fix lands; until then every tick sees the same
  SHA and skips. This is the same anti-thrash property the `Merge` path relies on.

### Q7 -- The LOCAL flow (runnable for one PR)
Target commands (already in the `--help`):
- `adf --local --agent pr-remediation` -- discover `.terraphim/adf.toml`,
  resolve and run the fix-agent locally (works today for spawn, but needs the PR
  context injected).
- `adf agent run pr-remediation --synthetic-event pr --pr N [--project ID]` --
  intended offline path; `run_synthetic` is currently a STUB
  (`agent_run_command.rs:434-464`) and MUST be implemented for the local flow to
  work. The synthetic PR event JSON shape already exists
  (`bin/adf-ctl.rs:524-538`: `{"PullRequest": {number, head_sha, author, title,
  diff_loc}}`).

Synthetic context the fix-agent needs offline: the PR number, the head ref/SHA
to check out, and the reviewer findings (verdict reason + Inline Findings). For
a true offline test the findings can be supplied via a fixture file or an extra
`--findings <path>` argument injected into the agent `task`; for a real PR the
local flow can fetch the latest pr-reviewer comment from Gitea (reusing
`GiteaPrTracker::fetch_pr_comments` + `latest_reviewer_comment` +
`parse_verdict`) and inject the parsed findings. The local flow documentation
must state: run against a PR whose reviewer verdict is CONDITIONAL (low
confidence, no P0), confirm the agent checks out the PR branch, applies the
disciplined skills, and pushes a commit to that branch.

### Q8 -- Test strategy (no mocks)
Pure-layer (fast, in `pr_poller.rs` / `pr_review.rs` unit tests):
- below-threshold + `p0_count == 0` -> `EvaluationOutcome::Remediate`.
- below-threshold + `p0_count > 0` -> `HumanReviewNeeded` (immediate escalate).
- `confidence >= min_confidence` -> `Merge` (unchanged).
- diff-cap / non-agent-author / status failures -> `HumanReviewNeeded`
  (regression guard: existing tests stay green).

Handler-layer (in-memory trait impls, `tests/auto_merge_tests.rs` style):
- A CONDITIONAL verdict dispatches exactly one remediation per head SHA;
  re-polling the same SHA does NOT re-dispatch (idempotency, Q6).
- `max_remediation_attempts` reached across distinct SHAs -> escalates to
  `HumanReviewNeeded`, no further dispatch.
- A later SHA with a >= threshold verdict -> `Merge` (loop exits up).
- Confidence-not-improving across two SHAs -> early escalate.
- Extend `InMemoryPrTracker` to record posted comments (add a
  `post_comment`-capturing method) so the test can assert the `@adf:` trigger
  comment was written and contains the Inline Findings excerpt.

End-to-end (real fake-Gitea axum server, the M1/#2185 pattern in
`tests/auto_merge_tests.rs`): assert the full poll -> post-trigger -> (simulated
new SHA + improved verdict) -> Merge cycle drives real HTTP against the fake
server with no mocking framework.

## 5. Constraints (vital few -- max 3 essential)
1. SURGICAL change to `terraphim_orchestrator`: additive `EvaluationOutcome`
   variant + one poll-loop arm + two in-memory state fields; do not perturb the
   `Merge` or status-gate paths or existing `HumanReviewNeeded` mappings.
2. Subscription-only agent models (C1): `cli_tool = "claude"` /
   subscription model ids; NEVER `opencode/` or `github-copilot/` prefixes.
3. No mocks; tests use the in-memory `PrTracker`/`AutoMergeExecutor` traits and
   a real fake-Gitea axum server. Rust edition 2024. British English, no emoji,
   never use `timeout` (macOS).

## 6. Risks and unknowns
- R1 (medium): in-memory attempt counter resets on orchestrator restart, so
  total attempts could exceed the cap across restarts. Mitigated by the
  confidence-not-improving guard; persist via SQLite as a fast-follow if needed.
- R2 (medium): the remediation trigger comment could be misclassified by some
  future reviewer-detection change. Today it is safe (`is_pr_reviewer_comment`
  requires pr-reviewer login or the `Last reviewed commit:` footer,
  `pr_poller.rs:249-254`); the trigger comment has neither. Add a regression
  test pinning this.
- R3 (low): the fix-agent could push to the wrong branch (main instead of the
  PR head ref). The `task` prompt must explicitly check out the PR head ref;
  validation can be a verification-phase assertion. The stale-SHA guard
  (`auto_merge_impl.rs:414-423`) limits blast radius but does not prevent a
  wrong-branch push.
- R4 (low): the `Inline Findings` parser only counts P0/P1/P2 lines
  (`pr_review.rs:296-311`); it does not extract finding TEXT. The `verdict_excerpt`
  must therefore carry the raw reviewer comment body (or its Findings section
  sliced by heading), not a reconstructed list.
- U1: exact NO-GO vs CONDITIONAL marker emitted by the coordinator/reviewer skill
  -- confirm whether the reviewer comment carries an explicit verdict token or
  whether `p0_count`/confidence are the only signals (today the code derives it
  from `p0_count`, `auto_merge_impl.rs:186-190`).
- U2: whether `run_synthetic` should be implemented as part of #2264 or tracked
  as a dependency -- the local-flow requirement depends on it.
- U3: default `max_remediation_attempts` value (proposed 3) and whether it lives
  in `AutoMergeCriteria` or a new `[remediation]` config block.

## 7. Assumptions
- A1: committing to the PR branch re-runs all four verdict checks and the poller
  re-evaluates (stated in the issue and consistent with the stale-SHA guard).
- A2: the coordinator confidence is the gating signal; reviewer sub-scores are
  informational. Remediation triggers on the coordinator verdict only.
- A3: the repo-local `pr-remediation` agent is added to the target repo's
  `.terraphim/adf.toml`; the orchestrator already loads it via #2203
  `project_sources`.
- A4: the OutputPoster is configured for the project (it is, wherever
  mention dispatch and `[ADF]` issue creation already work).

## 8. Recommended next steps (Phase 2 inputs)
1. Add `EvaluationOutcome::Remediate { head_sha, reason, verdict_excerpt }`;
   branch in `evaluate_pr_verdict` on CONDITIONAL (low confidence, `p0_count==0`,
   not NO-GO). Pure, unit-tested first.
2. Add two `AgentOrchestrator` fields: a `(project, pr) -> attempt_count` map and
   a per-SHA remediation dedupe set; plus last-confidence per `(project, pr)` for
   the not-improving guard.
3. Add the `Remediate` arm to `poll_pending_reviews_for_project`: enforce
   idempotency + counter + not-improving + escalate-on-exhaustion; on go,
   compose the findings comment and post `@adf:pr-remediation` via OutputPoster.
4. Author the repo-local `pr-remediation` AgentDefinition (claude, disciplined
   skill_chain, `Skill,Task` allowed, PR-branch task prompt).
5. Implement `run_synthetic` for the PR event so the local flow runs; document
   `adf agent run pr-remediation --synthetic-event pr --pr N` and
   `adf --local --agent pr-remediation`.
6. Tests: pure-layer classification, handler idempotency/bounding/escalation,
   reviewer-misclassification regression, and an end-to-end fake-Gitea run.

Get human approval on this research before any Phase 2 design.
