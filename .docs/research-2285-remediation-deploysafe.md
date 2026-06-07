# Research: ADF Remediation Loop Deploy-Safety (Gitea terraphim-ai#2285)

Phase 1 disciplined-research. No implementation, no design detail beyond what is
needed to choose an approach. Code-grounded against `/tmp/agents-fix`, crate
`crates/terraphim_orchestrator`, Rust edition 2024. British English throughout.

This is an INCIDENT follow-up, not a greenfield. The #2264 remediation loop was
merged (terraphim-agents PR #18, commit d0890ea, then f400be7 re-routed the
agent to a non-Claude model), DEPLOYED on 2026-06-07, caused a cold-start
stampede, and was ROLLED BACK to the pre-#2264 binary
(`/usr/local/bin/adf.bak-20260607-113301`). The #2264 design EXPLICITLY noted the
in-memory reset risk (design R1, §3.3, §10) and deliberately deferred
persistence -- but it never analysed behaviour at t=0 against the existing
backlog, which is the exact gap that detonated. This round must not repeat that
omission, so §"Behaviour at t=0" is a first-class section below.

## 1. Problem statement

On orchestrator startup, `poll_pending_reviews` builds
`criteria = pr_review::AutoMergeCriteria::default()` (auto_merge_impl.rs:61) and
calls `poll_pending_reviews_for_project` for every project with a Gitea config.
That inner loop iterates EVERY open PR (auto_merge_impl.rs:123), and for each
below-threshold-confidence-but-otherwise-clean PR emits
`EvaluationOutcome::Remediate` and calls `handle_remediation`
(auto_merge_impl.rs:241-257). `handle_remediation` posts an
`@adf:pr-remediation` trigger comment.

All three guard structures are IN-MEMORY fields on `AgentOrchestrator`
(lib.rs:344-361): `remediation_dispatched` (per-SHA `AutoMergeDedupeSet`),
`remediation_attempts` (per-`(project,pr)` `RemediationAttempts`), and
`remediation_escalated` (TTL `AutoMergeFailureDedupe`). All start EMPTY on every
process start (lib.rs:1009-1011 constructor). So on the first tick after a
restart, none of the guards fire and the WHOLE backlog of below-threshold PRs is
re-dispatched at once -- ~46 comments across all projects in the incident.

Blast radius was limited to noise ONLY because `pr-remediation` is repo-local to
terraphim-agents and `resolve_mention` returned `None` for every other project
(mention.rs:439-497) -- the spawns could not resolve, so no code was changed.
That containment was luck, not design.

### Success criteria (from #2285 acceptance)
- A restart with N backlog below-threshold PRs dispatches at most a small
  configured cap, NOT all N.
- `Remediate` is emitted only for `(project, pr)` where a `pr-remediation` agent
  actually resolves.
- `max_remediation_attempts` (incl. `0` = disabled) is honoured from config and
  shown by `adf --check`.
- Attempt/dispatch state survives a restart (no re-stampede of already-attempted
  `(project, pr, sha)`).
- Tests with no mocks (real fake-Gitea axum server, the existing
  `tests/remediation_tests.rs` pattern).

## 2. Essential questions

- EQ1 (cold start): What is the cheapest change that bounds dispatches per tick
  AND survives a restart, given the #2264 guards are all in-memory? Is the
  per-tick cap sufficient alone, or is persistence required to meet the
  "no re-stampede of already-attempted SHAs" criterion?
- EQ2 (over-reach): Where is the cheapest correct place to ask "does a
  `pr-remediation` agent resolve for THIS project?" -- and is the answer already
  computable from `self.config.agents` via the existing `resolve_mention`?
- EQ3 (kill-switch): `AutoMergeCriteria` has no `Deserialize` derive and is
  always built via `::default()`. Where should a config knob live so
  `max_remediation_attempts` (incl. 0) is read from `orchestrator.toml` and
  printed by `adf --check`, with the least struct-literal churn?
- EQ4 (t=0): What does each candidate fix actually do on the first tick against
  the existing 46-PR backlog? (The question #2264 never asked.)

## 3. Existing-system analysis (verified by reading the code)

### 3.1 The Remediate path (confirmed)
- `auto_merge_impl.rs:61` -- production criteria is `AutoMergeCriteria::default()`,
  NOT read from config. (Confirms gap 3: the kill-switch default of 3 is hard-wired.)
- `auto_merge_impl.rs:103-275` -- `poll_pending_reviews_for_project` loops ALL
  open PRs; the `Remediate` arm (241-257) calls `handle_remediation`.
- `auto_merge_impl.rs:299-410` -- `handle_remediation` guards in order:
  per-SHA `remediation_dispatched.contains` (311), confidence-not-improving
  (327), attempt budget `>= criteria.max_remediation_attempts` (347), then
  posts the trigger. Crucially there is NO per-tick cap and NO check that an
  agent exists for the project.
- `pr_poller.rs:306-426` -- `evaluate_pr_verdict` is PURE (no orchestrator state,
  no config.agents access). It emits `Remediate` purely from the verdict; it
  cannot know whether an agent resolves. So the scoping check CANNOT live in the
  pure layer -- it must live in the handler (`handle_remediation` /
  `poll_pending_reviews_for_project`), which has `&self.config`.

### 3.2 In-memory state (confirmed root cause)
- `lib.rs:344-361` field declarations; `lib.rs:1005-1011` constructor inits them
  empty. `RemediationAttempts` (pr_poller.rs:600-647) and `AutoMergeDedupeSet`
  (pr_poller.rs:562-590) are plain in-memory `HashMap`s with NO load/save.

### 3.3 Persistence precedent (the robust fix's blueprint)
- `MentionCursor` (mention.rs:99-249) is the canonical persisted-state pattern:
  `sqlite_op()` (mention.rs:148-155) gets
  `DeviceStorage::instance().ops.get("sqlite")`; `load_or_now` /`save`
  (165-222) read/write JSON under `adf/mention_cursor/<project_id>`; it persists
  `processed_comment_ids` (mention.rs:105-107) EXPLICITLY to "prevent re-dispatch
  on restart" -- the precise property #2285 needs for remediation dispatch state.
  `migrate_legacy_mention_cursor` is called once at startup (lib.rs:1291).
- Second precedent: `ProviderBudgetTracker::with_persistence` + restart-state
  JSON (lib.rs:556-572, 1033-1074) -- a flat JSON state-file pattern.
- The MentionCursor SQLite pattern is the better fit (already per-project, already
  keyed, already proven against the restart-replay class of bug).

### 3.4 Per-tick cap precedent (the cheapest stampede guard)
- `MentionConfig.max_dispatches_per_tick` (config.rs:588-589, default 3) is
  ENFORCED in `mentions_impl.rs:178,193-200,220-222` via
  `cursor.dispatches_this_tick`. This is an EXACT precedent for a per-tick
  remediation dispatch cap, and the mention poller already proves the pattern
  works fleet-wide. Note: that counter is per project-poll; the remediation loop
  needs the cap applied across the same poll iteration too.

### 3.5 Cross-project scoping (the cheapest correct check)
- `mention.rs:439-497` `resolve_mention(detected_project, hinted_project,
  agent_name, agents)` is EXACTLY the resolver that limited the blast radius:
  with `detected_project = None`, `hinted_project = project_id`,
  `agent_name = "pr-remediation"`, `agents = &self.config.agents`, it returns
  `Some` iff a `pr-remediation` agent is bound to that project (or is a
  project-less match in legacy mode). If it returns `None`, the mention is pure
  noise. This is a PURE function over already-loaded config -- no I/O, O(agents).
  Repo-local agents loaded via `project_sources` (#2203) populate
  `config.agents` with `project = Some(id)`, so the check is correct for
  repo-local agents too.

### 3.6 Config-wiring point for the kill-switch (confirmed surface)
- `AutoMergeCriteria` (pr_review.rs:52-89) derives only
  `Debug, Clone, PartialEq, Eq` -- NO `Deserialize`. The doc-comment on
  `default_max_remediation_attempts` (pr_review.rs:69-75) even anticipates "when
  it gains a `Deserialize` derive".
- `OrchestratorConfig` (config.rs:99-258) is `Serialize, Deserialize`; optional
  sub-configs use `Option<T>` + `#[serde(default)]` (e.g. `post_merge_gate`,
  `mentions`). `PostMergeGateConfig` (config.rs:473-489) is the precedent: an
  `Option<...>` config block whose values are read in
  `handle_post_merge_test_gate` (auto_merge_impl.rs:850-857) via
  `self.config.post_merge_gate.clone().unwrap_or_default()`.
- `adf --check` -> `run_check` -> `print_routing_table` (adf.rs:443-458, 842).
  The kill-switch must be surfaced there.
- WATCH-OUT: `run_local_check` (adf.rs:501-541) and the test `config_for`
  (remediation_tests.rs:333-391) BOTH construct `OrchestratorConfig` as a full
  struct literal. Any NEW non-`Option`/non-defaulted field forces edits there.
  Prefer `Option<T>` + `#[serde(default)]` to avoid that churn (parity with
  `post_merge_gate`).

## 4. Behaviour at t=0 against the existing backlog (the #2264 gap, made explicit)

Scenario: orchestrator restarts; the repo has B below-threshold-but-clean PRs
that have NEVER been remediated (the steady-state backlog). For each candidate:

- (a) "only remediate PRs whose head/updated_at is after process start":
  t=0 dispatches 0 (none are newer than start). Correct for the stampede, BUT
  `PrSummary` (pr_poller.rs:51-58) has NO timestamp field, and neither does the
  upstream tracker mapping (pr_poller.rs:150-156). The reviewer COMMENT has
  `updated_at` (pr_poller.rs:69), but a PR can be old while its latest review is
  recent -- which is precisely a PR we DO want to remediate. So a pure "after
  start" filter would SUPPRESS legitimate fresh reviews on old PRs (false
  negatives) and needs new plumbing (timestamp into PrSummary). Medium cost,
  imperfect semantics. NOT recommended as the primary guard.
- (b) per-tick dispatch cap (e.g. 1-2 fleet-wide or per-project):
  t=0 dispatches at most the cap (say 2), regardless of B. The remaining B-2 are
  picked up over subsequent ticks -- a controlled drip, not a herd. Cheapest
  possible guard (one counter + one comparison, exact precedent in
  mentions_impl). BUT alone it does NOT stop re-dispatching ALREADY-ATTEMPTED
  SHAs after a restart: it just slows the herd to a trickle. Over many ticks a
  restart still re-posts every backlog trigger, just spread out.
- (c) persist `(project, pr, sha)` dispatch state + attempt counter (SQLite,
  MentionCursor pattern):
  t=0 the loaded state already contains every previously-dispatched
  `(project, pr, sha)`, so `remediation_dispatched.contains` is TRUE for the
  backlog and dispatches 0 NEW triggers. This is the only option that fully
  satisfies the "no re-stampede of already-attempted SHAs" acceptance line. Higher
  cost (load/save wiring, schema-evolution handling like MentionCursor's
  "delete on deserialize failure").

Conclusion of the t=0 analysis: (b) and (c) are COMPLEMENTARY, not alternatives.
(b) bounds the WORST case on any tick (incl. the very first deploy when there is
no persisted state yet, and genuine bursts of new reviews). (c) makes a RESTART a
no-op for already-attempted revisions. (a) is a weaker, higher-friction variant
of the cold-start intent and is not recommended.

## 5. Vital few (<= 3 changes)

1. PER-TICK DISPATCH CAP (cheapest stampede guard) -- a fleet-wide (or
   per-project) counter, reset at the top of `poll_pending_reviews`, incremented
   only on an ACTUAL trigger dispatch in `handle_remediation`, checked before
   posting. Mirrors `MentionConfig.max_dispatches_per_tick`. Default small
   (recommend 1-2). This alone makes the worst tick survivable.
2. CROSS-PROJECT SCOPING -- before emitting/dispatching, call
   `resolve_mention(None, project_id, "pr-remediation", &self.config.agents)`;
   skip when `None`. Cheapest place: a guard at the TOP of `handle_remediation`
   (it already has `&self` and `project_id`), so the pure evaluator stays
   untouched. (Emitting `Remediate` is fine; not dispatching it is the gate.)
3. PERSISTED DISPATCH + ATTEMPT STATE (robust cold-start fix) -- persist
   `remediation_dispatched` and `remediation_attempts` via the MentionCursor
   SQLite pattern under `adf/remediation/<project>/<pr>` (or one blob per
   project), loaded at startup and saved after each dispatch/escalation. This
   closes the restart-replay hole.

Plus the kill-switch wiring (small, orthogonal): add an `Option<AutoMergeConfig>`
block to `OrchestratorConfig` (serde-default, parity with `post_merge_gate`)
carrying `max_remediation_attempts` and the per-tick cap; have
`poll_pending_reviews` build `AutoMergeCriteria` from it instead of
`::default()`; print it in `print_routing_table`. This deliberately does NOT add
`Deserialize` to `AutoMergeCriteria` itself (which is a pure-policy type in
`pr_review`); the config type lives in `config.rs` and maps into the criteria.

## 6. Recommendation per gap (cheapest-correct chosen)

### Gap 1 -- cold-start backlog flush: (b) per-tick cap NOW + (c) persistence.
- Ship BOTH. The per-tick cap (1) is the minimal, must-have stampede guard and
  also protects the very first deploy (when no persisted state exists) and
  genuine new-review bursts. Persistence (3) is required to satisfy the explicit
  "state persists across restart / no re-dispatch of already-attempted SHAs"
  acceptance line. Reject (a) -- no timestamp on `PrSummary`, wrong semantics for
  old-PR/fresh-review.
- If forced to stage: land the per-tick cap + scoping + kill-switch FIRST (these
  alone make redeploy safe -- a capped trickle that the scoping check turns into
  zero noise for non-agent projects), then land persistence as the immediate
  fast-follow that removes the residual restart drip.

### Gap 2 -- cross-project over-reach: gate in `handle_remediation` via `resolve_mention`.
- The cheapest correct check is `resolve_mention(None, project_id,
  "pr-remediation", &self.config.agents).is_some()`, evaluated once per
  `(project, pr)` at the top of `handle_remediation` (auto_merge_impl.rs:299).
  Pure, no I/O, reuses the EXACT resolver that contained the incident, and is
  correct for repo-local (`project_sources`/#2203) and legacy modes. Skip-with-
  trace when `None`. Keep the pure `evaluate_pr_verdict` unchanged.

### Gap 3 -- kill-switch: new `[auto_merge]` config block; criteria built from it.
- Add `Option<AutoMergeConfig>` to `OrchestratorConfig` (serde-default,
  `#[serde(default)]`, with a `Default`), exposing at least
  `max_remediation_attempts` (incl. 0 = disabled) and
  `max_remediation_dispatches_per_tick`. In `poll_pending_reviews`, build
  `AutoMergeCriteria { max_remediation_attempts: cfg..., ..default() }` from it
  instead of `::default()`. Surface both values in `print_routing_table` so
  `adf --check` shows them. Do NOT derive `Deserialize` on `AutoMergeCriteria`
  (keep `pr_review` a pure-policy module); map config -> criteria in the handler.
  `max_remediation_attempts = 0` already short-circuits `handle_remediation`
  (budget exhausted on the first tick, auto_merge_impl.rs:347) -- so honouring 0
  is purely a wiring change, no logic change.
- Other `AutoMergeCriteria` fields worth exposing while here (low marginal cost,
  optional): `min_confidence` and `max_diff_loc` are the two operators most
  likely to want to tune; they are currently hard-wired via `::default()` too.
  Recommend exposing `min_confidence` at minimum (it directly governs how many
  PRs become CONDITIONAL/remediable). Flag as a documented option, not mandatory
  for this issue.

### Persistence vs cap decision (explicit)
- Cap = mandatory minimum (cheap, stops the herd on ANY tick incl. first deploy).
- Persistence = mandatory for full acceptance (stops restart replay of attempted
  SHAs). Use the MentionCursor SQLite operator pattern, NOT a new bespoke store.
- They are layered, not either/or.

### Cross-project scoping check location (explicit)
- `handle_remediation` top guard, using `mention::resolve_mention(None,
  project_id, "pr-remediation", &self.config.agents)`. (NOT the pure
  `evaluate_pr_verdict`, which has no config access.)

### Config-wiring point for the kill-switch (explicit)
- New `OrchestratorConfig.auto_merge: Option<AutoMergeConfig>` (config.rs, serde
  default, parity with `post_merge_gate`); consumed in
  `poll_pending_reviews` (auto_merge_impl.rs:61) to build the criteria; printed
  in `print_routing_table` (adf.rs:842). Avoids touching the `run_local_check`
  and test `config_for` struct literals by using `Option` + `#[serde(default)]`.

## 7. Test plan (no mocks; real fake-Gitea axum server; edition 2024)

Reuse `tests/remediation_tests.rs` -- it already stands up an in-process axum
fake Gitea (ServerState, start_server, list_pulls/post_comment/merge_pull) and
drives `poll_pending_reviews_for_project` with a real `GiteaPrTracker`. New cases:

1. BACKLOG CAP: seed K (e.g. 6) PRs each with a CONDITIONAL verdict; run ONE
   tick with cap = 2; assert exactly 2 trigger comments posted fleet-wide, not K.
   Run a second tick; assert the next 2 (cap respected per tick, drip continues).
2. NO AGENT -> NO REMEDIATE: config with NO `pr-remediation` agent for the
   project; seed a CONDITIONAL PR; run a tick; assert ZERO `@adf:pr-remediation`
   comments (the resolve_mention gate). Add the inverse: a config WITH the agent
   -> exactly one trigger (proves the gate is not over-tight). Pure-layer unit on
   `resolve_mention` already exists in mention.rs tests; add the handler-level
   assertion here.
3. KILL-SWITCH max=0: config `max_remediation_attempts = 0`; seed a CONDITIONAL
   PR; run a tick; assert ZERO trigger comments and (optionally) one escalation
   comment, reproducing pre-#2264 behaviour. Add max=2 honoured-from-config: 3rd
   attempt across rising-confidence SHAs escalates (the existing
   `budget_exhaustion_escalates` test uses the default 3; add a config-driven
   variant).
4. RESTART NO RE-DISPATCH (persistence): with persistence enabled, seed a
   CONDITIONAL PR, run a tick (1 trigger posted, state saved). DROP the
   orchestrator and build a NEW one against the SAME persistence + same server
   state (same head SHA); run a tick; assert NO second trigger for that
   `(project, pr, sha)`. Then move the head SHA + raise confidence; assert
   exactly one new trigger (attempt count loaded, not reset). Use
   `DeviceStorage::init_memory_only()` or an isolated sqlite per test to avoid
   cross-test contamination (per CLAUDE.md persistence guidance).
5. CONFIG SURFACED BY --check: a config-load unit asserting the
   `[auto_merge]` block deserialises with defaults when omitted, and that
   `print_routing_table` includes `max_remediation_attempts` /
   per-tick cap (string-contains assertion on captured stdout, or a unit on a
   small formatting helper extracted from print_routing_table).
6. REGRESSIONS STAY GREEN: all existing `remediation_tests.rs` and
   `auto_merge_tests.rs` cases must pass unchanged (the default path with cap
   defaulting high enough not to alter single-PR tests, or tests updated to set
   the cap explicitly).

Run: `cargo test -p terraphim_orchestrator` and
`cargo test -p terraphim_orchestrator --features quickwit`. No `timeout`. British
English in comments/messages. Subscription-only models if any agent config is
exercised (C1).

## 8. Risks and assumptions

- A1: `self.config.agents` is fully populated (incl. repo-local via
  `project_sources`) by the time `poll_pending_reviews` runs. Verified: mentions
  poller reads `self.config.agents` the same way (mentions_impl.rs:176,227), so
  the assumption already holds for the existing dispatch path.
- A2: a per-tick cap counter scoped to a single `poll_pending_reviews` call is
  the right granularity. Mentions uses a per-project-poll counter
  (`dispatches_this_tick`); decide fleet-wide vs per-project in design. Fleet-
  wide is the stronger stampede guard (the incident was fleet-wide); per-project
  matches the existing mention precedent. RECOMMEND fleet-wide for remediation
  (reset once at the top of `poll_pending_reviews`, auto_merge_impl.rs:31).
- R1 (low): persistence schema evolution. Mitigate exactly as MentionCursor does
  -- on deserialise failure, log + start fresh (mention.rs:178-181), never panic.
- R2 (low): per-tick cap could starve a large backlog for a long time at cap=1.
  Mitigate by a sane default (2) and the persisted attempt counter ensuring each
  PR is eventually serviced and never re-serviced. Operator can raise the cap.
- R3 (low): scoping check false-negative if an operator forgets to define the
  agent -- but that is the CORRECT behaviour (no agent = no action = no noise);
  surface it via a one-time `trace!`/`debug!` so it is diagnosable.
- Assumption: not adding `Deserialize` to `AutoMergeCriteria` (keeping it a pure
  policy type) is acceptable; the config->criteria mapping lives in the handler.
  This matches the existing `post_merge_gate` (`PostMergeGateConfig` in config.rs
  maps into `post_merge_gate::GateConfig`).

## 9. Open questions for design phase

- OQ1: per-tick cap scope -- fleet-wide vs per-project? (Recommend fleet-wide;
  confirm with operator intent.)
- OQ2: persistence granularity -- one blob per `(project, pr)` (many small keys,
  matches `adf/remediation/<project>/<pr>`) vs one blob per project (fewer keys,
  larger). MentionCursor uses one per project; recommend one per project for the
  attempt map + a bounded dispatched-SHA set (mirror `processed_comment_ids`
  capping at mention.rs:128-141).
- OQ3: should the per-tick cap and `max_remediation_attempts` live in one new
  `[auto_merge]` block, or should the cap go under `[mentions]`-style? Recommend a
  dedicated `[auto_merge]` block (these govern the auto-merge/remediation
  subsystem specifically).
- OQ4: expose `min_confidence`/`max_diff_loc` now or defer? (Recommend exposing
  `min_confidence`; defer the rest unless the operator asks.)

## 10. Recommended next steps
1. Approve this research; proceed to Phase 2 disciplined-design.
2. Design the `[auto_merge]` config block, the fleet-wide per-tick cap, the
   `resolve_mention` scoping guard, and the SQLite-persisted remediation state
   (MentionCursor pattern), with the exact file/line edit list and the t=0
   behaviour re-checked against each.
3. Implement smallest-first: cap + scoping + kill-switch (redeploy-safe on their
   own), then persistence as the immediate fast-follow.
