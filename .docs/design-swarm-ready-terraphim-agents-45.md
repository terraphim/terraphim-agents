# Implementation Plan: Swarm-Ready terraphim-agents (#45)

**Status**: Draft — awaiting human approval  
**Research Doc**: `.docs/research-swarm-ready-terraphim-agents-45.md`  
**Author**: Terraphim AI  
**Date**: 2026-06-13  
**Estimated Effort**: 4–6 hours (Phase A ~2h, Phase B ~2–4h)

## Overview

### Summary

Land vendored `terraphim_agent` on `main`, restore workspace quality gates, then implement `learn shared sync` for terraphim-agents#45 so `implementation-swarm` can complete an end-to-end run.

### Approach

**Two-phase PR stack** (merge in order):

1. **PR-1 — Infrastructure** (`task/2596-vendor-terraphim-agent`): vendoring already committed; add clippy fixes + test corrections.
2. **PR-2 — Feature** (`task/45-learn-shared-sync`): wire `learn shared sync`; swarm can own this if PR-1 is merged first.

### Scope

**In Scope:**
- Merge `crates/terraphim_agent/` to `main`
- Fix `terraphim_orchestrator` clippy blockers
- Fix `shared_learning_cli_tests.rs` trust-ladder drift
- Minimal promote-path fix (verify trust changed; auto L0→L1 before L2)
- `learn shared sync` CLI + tests
- Open PR-1 via gtr; comment on #45 with dependency note

**Out of Scope:**
- Full terraphim-ai#2048 cross-repo backport
- `Inject` subcommand work
- Bigbox orchestrator restart automation
- Changing `GiteaWikiConfig` default repo globally

**Avoid At All Cost:**
- Monorepo re-merge of terraphim-ai
- Rewriting `SharedLearningStore` / BM25 dedup
- Mock-based wiki sync tests (project rule: no mocks)
- Bundling unrelated orchestrator features into PR-1

## Architecture

### PR dependency graph

```
main
 └── PR-1: vendor + clippy + test fixes  (merge first)
      └── PR-2: learn shared sync (#45)   (swarm or manual)
           └── verdict gate → merge-coordinator closes #45
```

### `learn shared sync` data flow

```
CLI: terraphim-agent learn shared sync
  → run_shared_learning_command(Sync)
    → SharedLearningStore::open + list_all()
    → GiteaWikiConfig::from_env() [+ optional repo override]
    → GiteaWikiClient::new(config)
    → client.sync_all_learnings(&learnings)
    → print WikiSyncReport (created/updated/skipped counts)
```

### Key Design Decisions

| Decision | Rationale | Alternatives Rejected |
|----------|-----------|----------------------|
| Two PRs not one | Unblocks main before feature; smaller review surface | Single mega-PR |
| Auto L0→L1 in `promote_to_l2` store method when at L0 | Fixes silent no-op (#2048 class); matches CLI UX | Tests-only fix |
| Verify trust after promote in CLI; error if unchanged | Fail-loud for edge cases auto-chain misses | Keep silent success |
| `import` calls `promote_to_l1` on each inserted learning | Matches #45/#2366 AC ("L1 entries") | Leave at L0 |
| Sync uses existing `GiteaWikiClient` | No new HTTP layer | Direct curl |
| Wiki repo from env, default `terraphim/terraphim-ai` | Matches existing `GiteaWikiConfig::default` | Hardcode agents repo |
| `Sync` subcommand: no args | Simplest; report lists outcomes | `--dry-run` (defer) |

### Simplicity Check

Minimum path: add one enum variant, ~40 lines in handler reusing `sync_all_learnings`, fix 2 clippy lines, adjust 5 test assertions. No new crates or traits.

## File Changes

### PR-1: Infrastructure

| File | Changes |
|------|---------|
| `Cargo.toml` | Already adds workspace member (committed) |
| `BUILD.md` | Already has shared-learning test line |
| `crates/terraphim_agent/**` | Vendored tree (committed) |
| `crates/terraphim_orchestrator/src/pr_poller.rs` | Remove dead `describe_parse_error` OR wire it in parse error path; fix test `format!` → `.to_string()` |
| `crates/terraphim_orchestrator/src/auto_merge_impl.rs` | Only if clippy still fails after pr_poller fix |
| `crates/terraphim_agent/src/shared_learning/store.rs` | `promote_to_l2`: if L0, call `promote_to_l1` first |
| `crates/terraphim_agent/src/main.rs` | Promote handler: verify `get()` trust matches target; else `bail!` |
| `crates/terraphim_agent/src/main.rs` | Import handler: after insert, `promote_to_l1(&id)` |
| `crates/terraphim_agent/tests/shared_learning_cli_tests.rs` | Align with L0 default + auto-chain behaviour |

### PR-2: Feature (#45)

| File | Changes |
|------|---------|
| `crates/terraphim_agent/src/main.rs` | Add `SharedLearningSub::Sync`; handler branch |
| `crates/terraphim_agent/tests/shared_learning_cli_tests.rs` | Add `shared_sync_skips_l1_syncs_l2` test (uses `/bin/false` robot) |
| `crates/terraphim_agent/tests/shared_learning_sync_tests.rs` | (optional) dedicated sync test file if main.rs tests grow |

## API Design

### New CLI variant

```rust
#[derive(Subcommand, Debug)]
enum SharedLearningSub {
    // ... existing ...
    /// Sync L2/L3 learnings to Gitea wiki
    Sync,
}
```

### Handler signature (inline in `run_shared_learning_command`)

```rust
SharedLearningSub::Sync => {
    let config = GiteaWikiConfig::from_env()
        .map_err(|e| anyhow::anyhow!("{}", e))?;
    let client = GiteaWikiClient::new(config);
    let learnings = store.list_all().await?;
    let report = WikiSyncService::new(client).sync_batch(&learnings).await;
    // print report summary
    Ok(())
}
```

Uses existing `WikiSyncService::sync_batch` from `wiki_sync.rs` (already returns `WikiSyncReport`).

### Store promote fix

```rust
pub async fn promote_to_l2(&self, id: &str) -> Result<(), StoreError> {
    let mut index = self.index.write().await;
    let learning = index.get_mut(id).ok_or_else(|| StoreError::NotFound(id.to_string()))?;
    if learning.trust_level == TrustLevel::L0 {
        learning.promote_to_l1();
    }
    learning.promote_to_l2();
    // ... persist as today
}
```

## Test Strategy

### PR-1 verification

| Command | Expected |
|---------|----------|
| `cargo fmt --all -- --check` | exit 0 |
| `cargo clippy --workspace --all-targets -- -D warnings` | exit 0 |
| `cargo test -p terraphim_agent --features shared-learning --test shared_learning_cli_tests` | 9/9 pass |
| `cargo test -p terraphim_agent --features shared-learning --lib` | all pass |

### PR-2 verification

| Test | Location | Purpose |
|------|----------|---------|
| `shared_sync_skips_l1` | `shared_learning_cli_tests.rs` | L1 learning → Skipped in report |
| `shared_sync_attempts_l2` | same | L2 learning → sync called (fails gracefully with fake robot) |
| `shared_promote_l1_to_l2` | same (updated) | L0 insert → promote_to_l2 → L2 |
| Manual | bigbox | `terraphim-agent learn shared sync` with real token (optional UAT) |

### Regression guards

- Existing `wiki_sync.rs` unit tests remain unchanged
- `store.rs` `test_promote_to_l2` still passes (already uses L1 step explicitly)

## Implementation Steps

### Step 1: Rebase & open PR-1 (30 min)

```bash
cd terraphim-agents
git fetch origin
git checkout task/2596-adf-issue-dedup
git rebase origin/main
# after Step 2–4 commits:
git push origin task/2596-adf-issue-dedup
gtr create-pull --owner terraphim --repo terraphim-agents \
  --title "feat(terraphim_agent): vendor crate + restore workspace gates Refs #45" \
  --base main --head task/2596-adf-issue-dedup
gtr comment --owner terraphim --repo terraphim-agents --index 45 \
  --body "Blocked on vendoring PR merge to main. After merge, implementation-swarm can implement sync."
```

**Gate**: PR-1 passes `adf/build` on Gitea.

### Step 2: Fix orchestrator clippy (30 min)

**Files:** `pr_poller.rs`

1. Delete `describe_parse_error` if unused, OR use it in verdict parse error logging.
2. Test `evaluate_verdict_accepts_canonical_gate_result_comment`: replace `format!("...")` with string literal `.to_string()`.

**Tests:** `cargo clippy -p terraphim_orchestrator --all-targets -- -D warnings`

### Step 3: Fix trust ladder — store + CLI + import (45 min)

**Files:** `store.rs`, `main.rs`, `shared_learning_cli_tests.rs`

1. Auto-chain L0→L1 in `promote_to_l2`.
2. Promote CLI: after promote, `get()` and `bail!` if trust ≠ target.
3. Import: `promote_to_l1` per inserted id.
4. Update integration tests for L0 semantics.

**Tests:** `cargo test -p terraphim_agent --features shared-learning --test shared_learning_cli_tests`

### Step 4: Workspace gate run (15 min)

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace
cargo test --workspace --lib --no-fail-fast
```

Commit: `fix: restore workspace quality gates for ADF swarm Refs #45`

### Step 5: Merge PR-1 to main (human)

Follow dual-remote protocol if mirrored to GitHub.

### Step 6: PR-2 — `learn shared sync` (swarm or manual, 2h)

**Files:** `main.rs`, tests

1. Add `Sync` variant to `SharedLearningSub`.
2. Implement handler using `GiteaWikiConfig::from_env()` + `WikiSyncService::sync_batch`.
3. Print human-readable summary from `WikiSyncReport`.
4. Add integration tests (fake robot path).

Commit: `feat(terraphim_agent): wire learn shared sync CLI Refs #45`

### Step 7: Swarm validation (observe)

After PR-1 merge + main pull on bigbox:

1. `gtr ready --repo terraphim-agents` → #45
2. Wait for `:10/:30/:50` cron OR manual `@adf:implementation-swarm` mention
3. Confirm `task/45-impl` branch + PR opened
4. Verdict gate reviews PR-2

## Rollback Plan

| Phase | Rollback |
|-------|----------|
| PR-1 | Revert merge commit on `main`; #45 remains open |
| PR-2 | Close PR; revert branch; no store schema changes |
| Bad sync | `learn shared sync` is manual-invoked; no background daemon |

## Migration

No database migration. Markdown files in `.terraphim/learnings/` unchanged.

## Dependencies

No new crates. Uses existing `GiteaWikiClient`, `WikiSyncService`, `gitea-robot` subprocess.

## Performance Considerations

Sync is O(n) over learnings; typical n < 100. Subprocess per L2/L3 page — acceptable for CLI (not hot path).

## Open Items

| Item | Status | Owner |
|------|--------|-------|
| Human approval of research + design | Pending | Alex |
| PR-1 merge | Pending | Human / merge-coordinator |
| Wiki target repo confirmation | Default `terraphim-ai` | Alex (optional override) |

## Approval Checklist

- [ ] Research doc approved
- [ ] Design doc approved
- [ ] PR sequencing agreed (PR-1 before swarm #45)
- [ ] Promote auto-chain L0→L1→L2 agreed
- [ ] Ready for Phase 3 (`disciplined-implementation`)

## Traceability

| Requirement | Design Step | Test |
|-------------|-------------|------|
| Vendoring on main | Step 1, 5 | `test -d crates/terraphim_agent` on main |
| Workspace gates | Step 4 | BUILD.md commands |
| `learn shared sync` | Step 6 | `shared_sync_*` tests |
| Swarm pickup | Step 7 | `gtr ready` + pre_check |
| #45 AC: list/promote/import | Already done | `shared_learning_cli_tests` |
| #45 AC: sync | Step 6 | sync tests + manual UAT |