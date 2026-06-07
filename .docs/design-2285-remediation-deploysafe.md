# Implementation Plan: ADF Remediation Loop Deploy-Safety (Gitea terraphim-ai#2285)

Phase 2 disciplined-design. Builds on the approved Phase 1 research at
`.docs/research-2285-remediation-deploysafe.md`. Code-grounded against
`/tmp/agents-fix`, crate `crates/terraphim_orchestrator`, Rust edition 2024.
British English throughout. Design only -- no implementation.

This is a HARDENING change to an INCIDENT (the #2264 loop stampeded on cold
start and was rolled back to `adf.bak-20260607-113301`). The redeploy is gated
on this work plus a safe-by-default config. The three accepted fixes are
layered, not alternatives:

1. Fleet-wide per-tick remediation dispatch cap (the cheapest stampede guard).
2. Cross-project scoping gate via `resolve_mention` (turns non-agent projects
   into zero noise).
3. SQLite-persisted dispatch + attempt state (MentionCursor pattern) so a
   restart is a no-op for already-attempted `(project, pr, sha)`.

Plus the kill-switch wiring: a new `Option<AutoMergeConfig>` block on
`OrchestratorConfig` mapped into `AutoMergeCriteria` and the per-tick cap, with
both surfaced by `adf --check`.

---

## 1. Solution architecture

```
OrchestratorConfig.auto_merge: Option<AutoMergeConfig>   (config.rs, serde-default)
        |  poll_pending_reviews (auto_merge_impl.rs:31)
        |    - cfg = self.config.auto_merge.clone().unwrap_or_default()
        |    - criteria = AutoMergeCriteria::from(&cfg)        [map, not Deserialize]
        |    - reset fleet-wide tick counter: self.remediation_dispatched_this_tick = 0
        |    - cap = cfg.max_dispatches_per_tick
        |    - load persisted state once per (project) before the per-project loop
        v
poll_pending_reviews_for_project  (loops every open PR)
        |  Remediate arm (auto_merge_impl.rs:241) -> handle_remediation(...)
        v
handle_remediation (auto_merge_impl.rs:299)
   GATE 0 (NEW, top): per-tick cap reached?              -> trace + return
   GATE 1 (NEW, top): resolve_mention(None, project_id,
                      "pr-remediation", &self.config.agents).is_none()
                                                          -> debug + return (scoping)
   GATE 2 (existing): remediation_dispatched.contains     -> trace + return
                      (now loaded from SQLite at startup -> no restart replay)
   GATE 3 (existing): confidence-not-improving            -> escalate + return
   GATE 4 (existing): attempt >= criteria.max_remediation_attempts
                      (0 = disabled, from config)         -> escalate + return
   DISPATCH:
     - record_if_new + attempts.record (existing, in-memory)
     - self.remediation_dispatched_this_tick += 1         (NEW counter bump)
     - persist state for (project)                        (NEW save-on-dispatch)
     - post @adf:pr-remediation comment (existing)
```

Persistence reuses the proven `MentionCursor` SQLite blueprint
(mention.rs:99-249): `DeviceStorage::instance().ops.get("sqlite")`, one JSON
blob per project key, delete/start-fresh on deserialise failure, capped set to
bound growth.

---

## 2. Exact file-change table

| File | Kind | What changes |
|------|------|--------------|
| `crates/terraphim_orchestrator/src/config.rs` | MODIFY | Add `AutoMergeConfig` struct (serde) + its `Default` + default-helper fns; add field `pub auto_merge: Option<AutoMergeConfig>` to `OrchestratorConfig` with `#[serde(default)]`. |
| `crates/terraphim_orchestrator/src/pr_review.rs` | MODIFY | Add `impl From<&crate::config::AutoMergeConfig> for AutoMergeCriteria` (config->criteria mapping; NO `Deserialize` on `AutoMergeCriteria`). |
| `crates/terraphim_orchestrator/src/pr_poller.rs` | MODIFY | Make `AttemptState` serialisable; add a persisted-state type `RemediationState` (or extend `RemediationAttempts`/`AutoMergeDedupeSet` with snapshot/restore) + SQLite load/save helpers + key scheme. |
| `crates/terraphim_orchestrator/src/lib.rs` | MODIFY | Add field `remediation_dispatched_this_tick: u32`; init `0` in constructor (line ~1009 block); call remediation-state load at startup (next to `migrate_legacy_mention_cursor`, lib.rs:1291). |
| `crates/terraphim_orchestrator/src/auto_merge_impl.rs` | MODIFY | `poll_pending_reviews`: build criteria + cap from config, reset tick counter (line 31/61); `handle_remediation`: add GATE 0 (cap) + GATE 1 (scoping) at top, bump counter + persist on dispatch (lines 299, 361-365). |
| `crates/terraphim_orchestrator/src/bin/adf.rs` | MODIFY | `print_routing_table` (842): print `max_remediation_attempts`, `max_dispatches_per_tick`, `min_confidence`. Add `auto_merge: None` to the four full struct literals (307, 413, 534/run_local_check, 651). |
| `crates/terraphim_orchestrator/tests/remediation_tests.rs` | MODIFY | Add `auto_merge: None` to `config_for` literal (333); add the new test cases (see Section 7); add a `config_for_with_auto_merge(...)` helper and an isolated-persistence helper. |

No new files. No new dependencies. `pr_review` stays a pure-policy module.

---

## 3. The `AutoMergeConfig` struct + config->criteria mapping

### 3.1 New struct in `config.rs` (parity with `PostMergeGateConfig`)

```rust
/// Auto-merge / remediation subsystem configuration (Gitea terraphim-ai#2285).
///
/// Maps into [`crate::pr_review::AutoMergeCriteria`] in `poll_pending_reviews`
/// and supplies the fleet-wide per-tick remediation dispatch cap. When the
/// whole block is omitted, all defaults apply (parity with `post_merge_gate`).
///
/// Operational kill-switch: set `max_remediation_attempts = 0` to disable the
/// autonomous remediation loop entirely (escalate-only, pre-#2264 behaviour).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoMergeConfig {
    /// Bounded remediation attempts per `(project, pr)` before escalating.
    /// `0` disables the loop (kill-switch). Default 3.
    #[serde(default = "default_auto_merge_max_attempts")]
    pub max_remediation_attempts: u32,
    /// Fleet-wide cap on `@adf:pr-remediation` trigger comments dispatched in a
    /// single `poll_pending_reviews` tick. Bounds the cold-start stampede even
    /// before persisted state exists. Default 2 (safe-by-default; small drip).
    #[serde(default = "default_auto_merge_max_dispatches_per_tick")]
    pub max_dispatches_per_tick: u32,
    /// Minimum coordinator confidence (1-5) for a clean auto-merge. Maps to
    /// `AutoMergeCriteria::min_confidence`. Default 5.
    #[serde(default = "default_auto_merge_min_confidence")]
    pub min_confidence: u8,
}

fn default_auto_merge_max_attempts() -> u32 {
    crate::pr_review::default_max_remediation_attempts() // 3
}
fn default_auto_merge_max_dispatches_per_tick() -> u32 {
    2
}
fn default_auto_merge_min_confidence() -> u8 {
    5
}

impl Default for AutoMergeConfig {
    fn default() -> Self {
        Self {
            max_remediation_attempts: default_auto_merge_max_attempts(),
            max_dispatches_per_tick: default_auto_merge_max_dispatches_per_tick(),
            min_confidence: default_auto_merge_min_confidence(),
        }
    }
}
```

New field on `OrchestratorConfig` (config.rs, alongside `post_merge_gate` at 224):

```rust
    /// Auto-merge / remediation subsystem configuration (Gitea
    /// terraphim-ai#2285). Omit for safe defaults; set
    /// `max_remediation_attempts = 0` as the kill-switch.
    #[serde(default)]
    pub auto_merge: Option<AutoMergeConfig>,
```

### 3.2 Mapping (in `pr_review.rs`, NOT a `Deserialize` derive)

```rust
impl From<&crate::config::AutoMergeConfig> for AutoMergeCriteria {
    fn from(cfg: &crate::config::AutoMergeConfig) -> Self {
        Self {
            min_confidence: cfg.min_confidence,
            max_remediation_attempts: cfg.max_remediation_attempts,
            ..Self::default()   // max_p0/max_p1/max_diff_loc/require_* unchanged
        }
    }
}
```

`max_dispatches_per_tick` is NOT a criteria field (criteria is per-PR policy);
it is read directly off the config in `poll_pending_reviews`.

### 3.3 Consumption in `poll_pending_reviews` (auto_merge_impl.rs:61)

Replace `let criteria = pr_review::AutoMergeCriteria::default();` with:

```rust
    let auto_merge_cfg = self.config.auto_merge.clone().unwrap_or_default();
    let criteria = pr_review::AutoMergeCriteria::from(&auto_merge_cfg);
    let max_dispatches_per_tick = auto_merge_cfg.max_dispatches_per_tick;
    self.remediation_dispatched_this_tick = 0; // reset fleet-wide cap counter
```

The cap is threaded into `handle_remediation` (add a `max_dispatches_per_tick:
u32` parameter, mirroring how `criteria` is already passed).

**Safe-by-default decision**: default `max_dispatches_per_tick = 2`, default
`max_remediation_attempts = 3` (the historic value). For the FIRST redeploy the
operator config should ship `max_remediation_attempts = 0` (disabled) and then
enable per project once persistence is verified -- documented in Section 9.

---

## 4. Persisted-state struct + SQLite key scheme + load/save points

### 4.1 Key scheme (one blob per project, MentionCursor parity, OQ2 = per-project)

```
adf/remediation_state/<project_id>
```

`<project_id>` is the same id used by `MentionCursor::cursor_key` (multi-project
ids, or `LEGACY_PROJECT_ID` for legacy mode).

### 4.2 Persisted struct (in `pr_poller.rs`)

```rust
/// Persisted remediation dispatch + attempt state for ONE project
/// (Gitea terraphim-ai#2285). Mirrors the MentionCursor SQLite blueprint:
/// one JSON blob per project, delete/start-fresh on deserialise failure,
/// bounded set growth. Survives a restart so already-attempted
/// `(pr, sha)` revisions are NOT re-dispatched (the cold-start replay hole).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemediationState {
    /// `(pr_number, head_sha)` pairs already dispatched (idempotency across
    /// restarts). Bounded; capped like `MentionCursor::processed_comment_ids`.
    #[serde(default)]
    pub dispatched: std::collections::HashSet<(u64, String)>,
    /// Per-PR attempt count + last below-threshold confidence, keyed WITHOUT
    /// the SHA so attempts accumulate across fix revisions.
    #[serde(default)]
    pub attempts: std::collections::HashMap<u64, PersistedAttempt>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PersistedAttempt {
    pub count: u32,
    pub last_confidence: u8,
}
```

`AttemptState` (pr_poller.rs:605) gains `Serialize, Deserialize` (or is replaced
by `PersistedAttempt`). The in-memory `AutoMergeDedupeSet` and
`RemediationAttempts` gain snapshot/restore helpers so the orchestrator can hold
the live in-memory structures (unchanged hot path) and serialise them per
project:

```rust
impl AutoMergeDedupeSet {
    /// Snapshot the `(pr, sha)` set for one project (for persistence).
    pub fn snapshot_for(&self, project: &str) -> HashSet<(u64, String)> { ... }
    /// Merge a loaded set into the in-memory state for one project.
    pub fn restore_for(&mut self, project: &str, set: HashSet<(u64, String)>) { ... }
}

impl RemediationAttempts {
    pub fn snapshot_for(&self, project: &str) -> HashMap<u64, PersistedAttempt> { ... }
    pub fn restore_for(&mut self, project: &str, map: HashMap<u64, PersistedAttempt>) { ... }
}
```

### 4.3 SQLite helpers (in `pr_poller.rs`, copied shape from mention.rs:148-222)

```rust
impl RemediationState {
    async fn sqlite_op() -> Option<opendal::Operator> {
        let storage = terraphim_persistence::DeviceStorage::instance().await.ok()?;
        let (op, _) = storage.ops.get("sqlite")?;
        Some(op.clone())
    }
    fn state_key(project_id: &str) -> String {
        format!("adf/remediation_state/{project_id}")
    }
    /// Load or default. On deserialise failure: warn + start fresh (never panic).
    pub async fn load(project_id: &str) -> Self { /* read/from_slice; delete-or-default */ }
    /// Save under the project key. Logged-but-non-fatal on storage error.
    pub async fn save(&self, project_id: &str) { /* to_string + write */ }
    /// Cap `dispatched` growth (mirror MentionCursor::mark_processed cap=10_000).
    fn cap(&mut self) { ... }
}
```

### 4.4 Load point (STARTUP, lib.rs ~1291)

Next to `migrate_legacy_mention_cursor(&config.projects).await;`, iterate the
same project-id list (projects + `LEGACY_PROJECT_ID`), `RemediationState::load`
each, and `restore_for` into `self.remediation_dispatched` and
`self.remediation_attempts`. New private helper:

```rust
async fn load_remediation_state(&mut self) {
    let mut ids: Vec<String> = self.config.projects.iter().map(|p| p.id.clone()).collect();
    if ids.is_empty() { ids.push(dispatcher::LEGACY_PROJECT_ID.to_string()); }
    for pid in ids {
        let st = pr_poller::RemediationState::load(&pid).await;
        self.remediation_dispatched.restore_for(&pid, st.dispatched);
        self.remediation_attempts.restore_for(&pid, st.attempts);
    }
}
```

### 4.5 Save point (ON DISPATCH, auto_merge_impl.rs ~365)

Immediately after `record_if_new` + `attempts.record` and BEFORE/AFTER posting
the comment (after the in-memory mutation, before the network post is fine and
matches MentionCursor's save-then-act ordering), snapshot the two structures for
`project_id` into a `RemediationState` and `save`:

```rust
    let state = pr_poller::RemediationState {
        dispatched: self.remediation_dispatched.snapshot_for(project_id),
        attempts: self.remediation_attempts.snapshot_for(project_id),
    };
    state.save(project_id).await;
```

Idempotent and cheap (one small blob per project per dispatch). No save needed
on the no-dispatch (skip/escalate) paths -- they do not change `dispatched`;
escalation does not bump `attempts`.

---

## 5. The per-tick cap field (reset / increment / check)

- **Field** (lib.rs:344 block, near `remediation_dispatched`):
  ```rust
  /// Fleet-wide count of @adf:pr-remediation dispatches in the CURRENT
  /// poll_pending_reviews tick (Gitea terraphim-ai#2285). Reset to 0 at the
  /// top of each poll; bounds the cold-start stampede. NOT persisted (#[serde
  /// not applicable -- plain field). Mirrors MentionCursor.dispatches_this_tick.
  remediation_dispatched_this_tick: u32,
  ```
- **Init** (lib.rs constructor ~1009): `remediation_dispatched_this_tick: 0,`.
- **Reset** (auto_merge_impl.rs:31/61, top of `poll_pending_reviews`, BEFORE the
  per-project loop so it is fleet-wide per OQ1 recommendation):
  `self.remediation_dispatched_this_tick = 0;`.
- **Check** (auto_merge_impl.rs:299, GATE 0 at the TOP of `handle_remediation`,
  before the existing idempotency gate):
  ```rust
  if self.remediation_dispatched_this_tick >= max_dispatches_per_tick {
      tracing::trace!(project = %project_id, pr = pr_number,
          dispatched = self.remediation_dispatched_this_tick,
          max = max_dispatches_per_tick,
          "per-tick remediation dispatch cap reached; deferring to next tick");
      return;
  }
  ```
- **Increment** (auto_merge_impl.rs ~365, only on an ACTUAL dispatch, in step 4
  alongside `record_if_new`): `self.remediation_dispatched_this_tick += 1;`.
  The counter is bumped on COMMIT-to-dispatch (matching mentions, which counts
  at dispatch), so capped/scoped/escalated PRs do NOT consume the budget.

Scope = fleet-wide (reset once per `poll_pending_reviews`, shared across all
projects in the loop), per research §8 A2 / OQ1.

---

## 6. The scoping check call-site (Gap 2)

GATE 1, at the TOP of `handle_remediation` (auto_merge_impl.rs:299), AFTER the
cap gate (cheap counter first) and BEFORE the idempotency gate:

```rust
    if crate::mention::resolve_mention(
        None,                 // detected_project: unqualified
        project_id,           // hinted_project
        "pr-remediation",
        &self.config.agents,
    ).is_none() {
        tracing::debug!(project = %project_id, pr = pr_number,
            "no pr-remediation agent resolves for this project; skipping remediation");
        return;
    }
```

Pure, no I/O, O(agents). Reuses the EXACT resolver that contained the incident
blast radius. Correct for repo-local (`project_sources`/#2203, `project =
Some(id)`) and legacy (`hinted == LEGACY_PROJECT_ID`) modes. The pure
`evaluate_pr_verdict` (pr_poller.rs) is left UNTOUCHED -- it still emits
`Remediate`; the gate is on dispatch, not on emission.

Ordering rationale: cap gate first (it is the cheapest and bounds the worst
tick); scoping second (skips non-agent projects to zero noise); then the
existing idempotency/confidence/budget gates.

---

## 7. Test strategy (no mocks; real fake-Gitea axum server; isolated persistence)

Extend `tests/remediation_tests.rs` (existing in-process axum `ServerState`,
`start_server`, `list_pulls`/`post_comment`/`merge_pull`, real `GiteaPrTracker`,
real `AgentOrchestrator`). Persistence isolation per CLAUDE.md:
`terraphim_persistence::DeviceStorage::init_memory_only()` at the top of each
persistence test (single in-memory backend; note: the production code reads the
`"sqlite"` op -- tests that exercise persistence must ensure the test
DeviceStorage exposes a `sqlite` op, OR the load/save helpers must fall back
gracefully; if memory-only has no `sqlite` op, add an isolated temp sqlite per
test instead and assert via that. Decide in step 4 implementation; both are
no-mock.).

New helper: `config_for_with_auto_merge(base_url, auto_merge: AutoMergeConfig)`
and a `config_with_remediation_agent(base_url)` (adds an enabled
`pr-remediation` `AgentDefinition` with `project = Some(<project>)`).

| # | Test | Setup | Assertion |
|---|------|-------|-----------|
| i | `backlog_capped_per_tick` | Seed K=6 PRs, each a below-threshold CONDITIONAL verdict; agent present; `max_dispatches_per_tick = 2`. | After ONE `poll_pending_reviews`, exactly 2 `@adf:pr-remediation` comments posted (count via fake server). Second tick (move nothing) -> the next 2; drip continues, never 6 at once. |
| ii | `no_agent_project_zero_remediation` | CONDITIONAL PR; config with NO `pr-remediation` agent. | ZERO `@adf:pr-remediation` comments. Inverse `with_agent_one_remediation`: same PR + agent present -> exactly ONE comment (gate not over-tight). |
| iii | `max_attempts_zero_disables` | CONDITIONAL PR; `max_remediation_attempts = 0`; agent present. | ZERO trigger comments; one escalation comment (mention-free), reproducing pre-#2264. Plus `max_attempts_two_from_config`: rising-confidence SHAs over 3 ticks -> 2 triggers then escalation (config-driven variant of `budget_exhaustion_escalates`). |
| iv | `restart_no_redispatch` | Persistence enabled; CONDITIONAL PR; agent. Tick 1 -> 1 trigger, state saved. DROP orchestrator, build a NEW one against the SAME persistence + SAME head SHA. Tick again. | NO second trigger for that `(project, pr, sha)`. Then move head SHA + raise confidence -> exactly one NEW trigger (attempt count loaded, not reset to 0). |
| v | `adf_check_surfaces_knobs` | Config-load unit: `[auto_merge]` omitted deserialises to defaults; present overrides. Capture `print_routing_table` stdout (or unit on an extracted formatting helper). | Output string-contains `max_remediation_attempts`, `max_dispatches_per_tick`, `min_confidence` with the configured values. |
| vi | regressions | Run all existing `remediation_tests.rs` + `auto_merge_tests.rs`. | All green. Single-PR existing tests stay green because default cap (2) >= 1; the `config_for` literal gains `auto_merge: None` (defaults), so behaviour is `max_attempts=3, cap=2` -- unchanged for single-PR cases. |

Run: `cargo test -p terraphim_orchestrator` and
`cargo test -p terraphim_orchestrator --features quickwit`. No `timeout`. No
mocks. British English in comments/messages. Subscription-only models (C1) if
any agent config is exercised.

---

## 8. Implementation step sequence (reviewable chunks)

Smallest-first; each chunk compiles, is independently reviewable, and ships
redeploy-safe value. Order matches research §6 staging: cap + scoping +
kill-switch FIRST (redeploy-safe alone), persistence as the immediate
fast-follow.

**Step 1 -- Kill-switch config wiring (no behaviour change yet).**
- Add `AutoMergeConfig` + defaults + `Default` (config.rs).
- Add `OrchestratorConfig.auto_merge: Option<AutoMergeConfig>` (`#[serde(default)]`).
- Add `From<&AutoMergeConfig> for AutoMergeCriteria` (pr_review.rs).
- `poll_pending_reviews`: build criteria from config instead of `::default()`.
- Add `auto_merge: None` to the 4 struct literals (adf.rs 307/413/534, test 333).
- Tests: test (v) config-load (defaults + override); regressions (vi).

**Step 2 -- `adf --check` surfacing.**
- `print_routing_table`: print the three knobs.
- Tests: test (v) stdout/helper assertion.

**Step 3 -- Cross-project scoping gate (Gap 2).**
- Add GATE 1 `resolve_mention` check at top of `handle_remediation`.
- Tests: test (ii) no-agent zero + with-agent one.

**Step 4 -- Fleet-wide per-tick cap (Gap 1a).**
- Add `remediation_dispatched_this_tick` field + init.
- Reset in `poll_pending_reviews`; thread `max_dispatches_per_tick` into
  `handle_remediation`; add GATE 0; increment on dispatch.
- Tests: test (i) backlog cap; test (iii) `max_attempts` 0 and config-driven 2.
- AT THIS POINT the loop is redeploy-safe (capped trickle + zero noise for
  non-agent projects + kill-switch).

**Step 5 -- SQLite-persisted dispatch + attempt state (Gap 1c).**
- Make `AttemptState`/`PersistedAttempt` serialisable; add `RemediationState` +
  SQLite helpers (pr_poller.rs); add snapshot/restore on the two in-memory
  structs.
- Add `load_remediation_state` startup call (lib.rs ~1291); save-on-dispatch
  (auto_merge_impl.rs ~365).
- Tests: test (iv) restart no-redispatch; full regression sweep (vi).

Commit each step with `Refs #2285`; British English; conventional-commit
prefix (`feat(orchestrator):` / `fix(orchestrator):`).

---

## 9. Rollback

- **Primary rollback is now the config kill-switch**: set
  `[auto_merge] max_remediation_attempts = 0` in `orchestrator.toml`. This
  short-circuits `handle_remediation` at GATE 4 on the first tick (attempt budget
  exhausted), reproducing pre-#2264 escalate-only behaviour, WITHOUT a binary
  swap or restart-induced state loss. `adf --check` confirms the value is read.
- **Secondary (binary) rollback** remains available: the pre-#2264 binary
  `/usr/local/bin/adf.bak-20260607-113301` (atomic-rename swap per the
  `adf rebuild/deploy procedure`). Use only if the kill-switch path itself is
  suspected broken.
- **Safe-by-default redeploy recommendation**: ship the FIRST redeploy with
  `max_remediation_attempts = 0` (loop DISABLED) so it proves the cap + scoping +
  persistence wiring under production load with zero dispatches, then raise
  `max_remediation_attempts` to a low value (e.g. 1) per project once the
  persisted-state restart test (iv) is confirmed green against the live backlog.
  Keep `max_dispatches_per_tick` small (2).

---

## 10. Eliminate / Simplicity check (5-25) and OUT-OF-SCOPE

This is surgical hardening; keep it minimal.

- Reuse the MentionCursor SQLite pattern verbatim; do NOT build a new store
  abstraction.
- Reuse `resolve_mention`; do NOT add a new resolver.
- Do NOT add `Deserialize` to `AutoMergeCriteria` (keep `pr_review` pure-policy);
  the config->criteria map lives in the handler/config layer.
- Cap is fleet-wide via a single plain `u32` field (no new type), reset once per
  poll -- mirrors `MentionCursor.dispatches_this_tick`.
- Persist only the two structures that gate dispatch (`dispatched`, `attempts`);
  do NOT persist `remediation_escalated` (TTL dedupe -- a fresh empty cache after
  restart re-emits at most ONE escalation comment, harmless and self-limiting).

EXPLICITLY OUT OF SCOPE (do NOT touch here -- separate issues):
- The #2275 failover / verdict-comment bugs.
- Exposing `max_diff_loc` / `max_p0` / `max_p1` as config (research OQ4 defers;
  only `min_confidence` is added because it directly governs how many PRs become
  remediable).
- Adding a timestamp field to `PrSummary` for an "after start" filter (research
  rejected option (a): wrong semantics + new plumbing).
- Any change to the pure `evaluate_pr_verdict` emission logic.
- Changing the escalation comment / TTL behaviour.

---

## 11. Risk mitigation

- **Schema evolution** (R1): `RemediationState::load` deletes-or-defaults on
  deserialise failure and logs a warning; never panics. Exact MentionCursor
  precedent (mention.rs:178-181).
- **Set growth** (R2): `RemediationState::cap` bounds `dispatched` (mirror the
  10_000-entry cap at mention.rs:128-141). `attempts` is keyed per open PR, so
  it shrinks naturally as PRs close (load only re-seeds open-PR keys on next
  dispatch; stale keys are harmless and bounded by repo PR count).
- **Cap starvation** (research R2): default cap 2 + the persisted attempt
  counter ensures each PR is eventually serviced over successive ticks and never
  re-serviced; operator can raise the cap.
- **Scoping false-negative** (research R3): no agent = no action = no noise is
  the CORRECT behaviour; surfaced via a one-time `debug!` so it is diagnosable.
- **DeviceStorage `sqlite` op availability in tests**: production reads the
  `"sqlite"` op (graceful warn + in-memory fallback if absent, matching
  MentionCursor). The persistence test (iv) must use a backend that DOES expose
  a `sqlite` op (isolated temp sqlite) rather than memory-only if memory-only
  lacks one -- resolve in step 5 implementation; either path is no-mock.

---

## 12. Acceptance mapping (research §1 -> this design)

| Acceptance criterion | Satisfied by |
|----------------------|--------------|
| Restart with N backlog PRs dispatches <= small cap, not all N | Step 4 cap (worst tick) + Step 5 persistence (zero re-dispatch of attempted). |
| `Remediate` only where a `pr-remediation` agent resolves | Step 3 scoping gate. |
| `max_remediation_attempts` (incl. 0) honoured + shown by `adf --check` | Step 1 mapping + Step 2 surfacing. |
| Attempt/dispatch state survives restart | Step 5 SQLite `RemediationState`. |
| No mocks, real fake-Gitea axum server | Section 7 test strategy. |
