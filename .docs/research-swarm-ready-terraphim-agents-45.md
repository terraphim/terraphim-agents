# Research Document: Swarm-Ready terraphim-agents (#45)

**Status**: Draft — awaiting human approval  
**Author**: Terraphim AI  
**Date**: 2026-06-13  
**Issue**: terraphim/terraphim-agents#45 (migrated from terraphim-ai#2366)

## Executive Summary

Migration of `terraphim_agent` into terraphim-agents and gtr pickup for #45 are **validated**. Two blockers prevent a successful `implementation-swarm` run: (1) vendoring is not on `main`, and (2) workspace quality gates fail (orchestrator clippy + integration test drift). The remaining feature work (`learn shared sync`) is well-scoped; most CLI subcommands already exist.

## Essential Questions Check

| Question | Answer | Evidence |
|----------|--------|----------|
| Energizing? | Yes | Unblocks ADF autonomous implementer for terraphim-agents |
| Leverages strengths? | Yes | Existing `GiteaWikiClient`, `SharedLearningStore`, ADF polyrepo config |
| Meets real need? | Yes | #45 in `gtr ready`; swarm pre_check surfaces it; vendoring on branch only |

**Proceed**: Yes (3/3)

## Problem Statement

### Description

Enable `implementation-swarm` on terraphim-agents to pick issue **#45**, branch from `origin/main`, pass all quality gates, and implement `learn shared sync` in `crates/terraphim_agent/`.

### Impact

- **Without merge**: swarm branches from `main` without `crates/terraphim_agent/` → wrong tree, wasted run.
- **Without gate fixes**: Step 5 (`cargo clippy --workspace -D warnings`) fails → swarm aborts before PR.
- **Without sync**: #45 acceptance criteria unmet.

### Success Criteria

1. `gtr ready --repo terraphim-agents` returns #45 (already true).
2. `origin/main` contains `crates/terraphim_agent/`.
3. `cargo fmt`, `cargo clippy --workspace`, `cargo test --workspace` pass (BUILD.md gates).
4. `terraphim-agent learn shared sync` syncs L2/L3 learnings via `GiteaWikiClient`.
5. Swarm opens PR on `task/45-impl` without manual intervention.

## Current State Analysis

### Issue & pickup (validated 2026-06-13)

| Check | Status |
|-------|--------|
| terraphim-agents #45 open | ✅ |
| terraphim-ai #2366 closed | ✅ |
| `gtr ready` → #45 unblocked | ✅ |
| ADF `pre_check` surfaces #45 | ✅ |
| No `task/45-*` remote branch | ✅ |
| Vendoring on `main` | ❌ (`fbceb74` on `task/2596-adf-issue-dedup` only) |

### Vendored crate

| Component | Location | Purpose |
|-----------|----------|---------|
| Workspace member | `Cargo.toml` | `crates/terraphim_agent` |
| CLI entry | `crates/terraphim_agent/src/main.rs` | `SharedLearningSub`, `run_shared_learning_command` |
| Store | `crates/terraphim_agent/src/shared_learning/store.rs` | Trust promotion, persistence |
| Wiki sync | `crates/terraphim_agent/src/shared_learning/wiki_sync.rs` | `GiteaWikiClient`, `sync_all_learnings` |
| Integration tests | `crates/terraphim_agent/tests/shared_learning_cli_tests.rs` | Store-backed CLI behaviour |
| BUILD.md | root | Feature-gated test line present |

### Already wired CLI (`--features shared-learning`)

- `learn shared list [--trust-level]`
- `learn shared promote <id> --to l2|l3`
- `learn shared import`
- `learn shared stats`

### Missing CLI

- `learn shared sync` — no `SharedLearningSub::Sync` variant

### Trust-level model (terraphim_types 1.20.3)

```
L0 (Extracted) → L1 (Unverified) → L2 (Peer-Validated) → L3 (Human-Approved)
```

- `SharedLearning::new()` defaults to **L0** (not L1).
- `promote_to_l2()` only transitions **L1 → L2** (no-op from L0).
- `promote_to_l3()` sets L3 unconditionally.

### Test failure root cause

`shared_learning_cli_tests.rs` assumes L1-default semantics:

- `shared_promote_l1_to_l2`: insert L0 → `promote_to_l2` → expects L2 → **gets L0** (no-op).
- `shared_list_with_trust_level_filter`: pre-promotes struct to L2 before insert — works on struct but filter tests count wrong tiers when imports are L0.
- Lib tests in `store.rs` **correctly** call `promote_to_l1` before `promote_to_l2` (line 864–865).

**Conclusion**: integration tests are **stale**, not store regression.

### CLI promote silent no-op (related: terraphim-ai#2048)

`run_shared_learning_command` Promote handler calls `store.promote_to_l2` from L0 and prints success without verifying trust level changed. Same class of bug as #2048.

### Clippy failures (workspace gate)

| Location | Error | Kind |
|----------|-------|------|
| `terraphim_orchestrator/src/pr_poller.rs:746` | `describe_parse_error` never used | dead_code |
| `terraphim_orchestrator/src/pr_poller.rs:1234` | useless `format!` on string literal | clippy |
| `terraphim_orchestrator/src/auto_merge_impl.rs:802` | (secondary, may pass after above) | — |

### Open PRs on terraphim-agents

- **PR #44**: remediation loop (#2285) — open, not blocking #45 pickup (`ready` excludes PRs).

## Constraints

### Technical

- Swarm branches from **`origin/main`** only (`.terraphim/adf.toml` Step 3).
- Quality gates are **workspace-wide** (`cargo clippy --workspace`, `cargo test --workspace`).
- `learn shared` requires **`shared-learning`** feature at build time.
- Wiki sync uses **`gitea-robot` subprocess** + `GITEA_TOKEN` (not HTTP client directly).
- `GiteaWikiConfig::default()` targets **`terraphim/terraphim-ai`** wiki repo.

### ADF / subscription

- implementation-swarm uses pi-rust / subscription models only.
- One PR per swarm run; do not close issue until merge-coordinator merges.

### Non-functional

| Requirement | Target | Current |
|-------------|--------|---------|
| `gtr ready` pickup | #45 visible | ✅ |
| BUILD.md gates | all pass | ❌ clippy + 5 integration tests |
| Lib tests shared-learning | pass | ✅ 285 passed |

## Vital Few (Essential Constraints)

| Constraint | Why Vital |
|------------|-----------|
| Vendoring on `main` before swarm #45 | Swarm checkout lacks crate otherwise |
| Workspace clippy clean | Swarm Step 5 hard-fails |
| Trust ladder correctness for promote/import | Tests + #2048 class bug; sync only applies to L2/L3 |

## Eliminated from Scope

| Item | Why |
|------|-----|
| Re-import 475k-line terraphim-ai monorepo | Explicitly rejected; polyrepo model |
| Implement full terraphim-ai#2048 in this pass | Fix promote path minimally for #45; full #2048 can follow |
| `cross-agent-injection` / `Inject` subcommand | Already feature-gated; not in #45 AC |
| Bigbox orchestrator restart | Operational; document only |
| terraphim-ai swarm changes | #45 owned by terraphim-agents |

## Dependencies

| Dependency | Impact | Risk |
|------------|--------|------|
| terraphim_types (registry 1.20.x) | Trust ladder semantics | Low — documented |
| gitea-robot binary | Wiki sync | Med — path differs macOS vs bigbox |
| GITEA_TOKEN | sync + swarm gtr | Med — must be in `~/.profile` on bigbox |
| PR #44 merge | None on #45 pickup | Low |

## Risks and Unknowns

| Risk | Likelihood | Impact | Mitigation |
|------|------------|--------|------------|
| Vendoring PR conflicts with #44 | Med | Med | Rebase `task/2596-adf-issue-dedup` on main before merge |
| Swarm implements sync before vendoring merges | Med | High | Merge vendoring PR first (human gate) |
| Wiki sync live test needs network/token | High | Low | Unit test with `/bin/false` robot (existing pattern) |
| Default wiki repo `terraphim-ai` wrong for agents learnings | Med | Med | Env override `GITEA_OWNER`/`GITEA_REPO` or config flag |

### Assumptions

| Assumption | Basis | Risk if Wrong |
|------------|-------|---------------|
| Swarm runs on bigbox with `gtr` at `$HOME/go/bin` | adf.toml pre_check | Sync/wiki path wrong |
| #45 implementation is swarm's next pick | gtr ready sole item | Human may prioritize #44 PR |
| Integration test fixes ≠ changing store semantics | Lib tests pass | Over-fixing promote ladder |

### Open Questions (deferred to design)

1. Should `promote --to l2` auto-chain L0→L1→L2 (fix #2048) or only fix tests?
2. Should `import` call `promote_to_l1` so entries are L1 per original AC?
3. Wiki target repo: `terraphim-ai` default or `terraphim-agents`?

## Research Findings

### Key Insights

1. **Pickup path works** — migration succeeded; blocker is merge + gates, not gtr.
2. **Test failures are spec drift** — L0 default in types 1.20.3 vs tests written for L1 default.
3. **Sync is thin wiring** — `GiteaWikiClient::sync_all_learnings` exists; need CLI variant + handler + report printing.
4. **Two PRs minimum** — (A) vendoring + gate fixes, (B) #45 feature or let swarm do (B) after (A).

### Relevant Prior Art

- terraphim-ai#2366 — original scope (closed, migrated)
- terraphim-ai#2048 — promote silent no-op from L0
- terraphim-ai#1910 — crate lives in registry / agents polyrepo

## Recommendations

### Proceed

Yes — merge vendoring, fix gates, then swarm (or manual) implements sync.

### Scope

**Phase A (human/agent, before swarm #45):**
- Open + merge vendoring PR (`task/2596-adf-issue-dedup` → `main`)
- Fix orchestrator clippy (2 errors)
- Fix `shared_learning_cli_tests.rs` + promote/import trust semantics

**Phase B (swarm #45 or follow-up PR):**
- Add `learn shared sync` subcommand
- Tests for sync handler (mock robot path pattern from `wiki_sync.rs` tests)

## Next Steps

1. Human approval of this research doc
2. Phase 2 implementation plan (design doc)
3. Execute Phase A PR
4. Swarm picks #45 on next cron tick after main updated