# Handoff: Structural PR Review #23 (incomplete)

## Status
Analysis complete. Ready to synthesise the final structured review comment.

## What's Done
- Read structural-pr-review skill (`/home/alex/.pi/agent/skills/structural-pr-review/SKILL.md`)
- Fetched PR #23 head (`74994d2`) and merge-base (`6252ad6`)
- Reviewed full diff (5 files, ~415 insertions, ~25 deletions)
- Read full context of all changed files in both `main` and PR branch
- Ran `cargo check`, `cargo clippy --package terraphim_orchestrator --all-targets -- -D warnings` → clean
- Ran targeted tests for all new/changed test modules → all pass:
  - `provider_health_effect_tests` (4 tests)
  - `classify_*` regression tests (27 tests incl. new #2275 tests)
  - `head_matches_footer` tests (4 tests)
  - `remediation_tests` stale/fresh verdict tests (3 tests)

## Mental Model / Key Findings (for review synthesis)

### Architecture
This PR closes **terraphim-ai#2275** with three independent robustness fixes:

1. **StaleReview SHA-bind** (`pr_poller.rs`, `auto_merge_impl.rs`)
   - Adds `EvaluationOutcome::StaleReview { reviewed, head }` variant
   - Replaces bidirectional `sha_prefix_matches` with unidirectional `head_matches_footer(head, footer)`
   - Stale verdicts are now gated out of BOTH auto-merge AND remediation paths (previously stale below-threshold verdicts could incorrectly trigger remediation because they fell through to `HumanReviewNeeded` with a stale reason, but remediation logic didn't distinguish stale from other human-review cases)

2. **Empty/rate-limit failover** (`agent_run_record.rs`)
   - Adds pattern matches for "sonnet limit", "opus limit" (live Claude subscription quota messages)
   - Empty/whitespace-only captured output on non-zero exit now classifies as `ModelError` (confidence 0.5) instead of `Unknown`, enabling provider failover via the circuit breaker
   - Exit-0 empty output stays `EmptySuccess` (unchanged)

3. **Provider health neutrality for EmptySuccess** (`reconcile_impl.rs`)
   - Extracts `provider_health_effect(ExitClass, bool) -> ProviderHealthEffect` pure decision function
   - `EmptySuccess` is now **Neutral** (no `record_success`), preventing an empty exit-0 from masking an unhealthy provider
   - `ModelError` (now produced by empty non-zero exit) and `RateLimit` correctly record `Failure` unless already recorded by quota path

### Findings to Report
- **P1**: `sha_prefix_matches` is now dead code in production (only used in tests). It should be `#[cfg(test)]` or removed to avoid maintenance drift.
- **P2**: `head_matches_footer` is `pub` but only used within the crate. Could be `pub(crate)`.
- **P2**: `ProviderHealthEffect` and `provider_health_effect` are `pub(crate)` but live in `reconcile_impl.rs` (a large module). Consider extracting to a small decision module for discoverability.
- **No P0 findings.**

### Cross-file Consistency Verified
- `ExitClass::ModelError` classification in `agent_run_record.rs` correctly drives `ProviderHealthEffect::Failure` in `reconcile_impl.rs`
- `StaleReview` outcome in `pr_poller.rs` is handled in `auto_merge_impl.rs` match arm (no merge, no remediation)
- Integration tests in `remediation_tests.rs` cover both stale-verdict blocking and fresh-verdict happy path

## What Remains
Write the final structured review comment following the skill template:
1. Summary (2-4 paragraphs + bullets)
2. Confidence Score (1-5)
3. Important Files Changed table
4. Mermaid diagram (flowchart TD for the SHA-bind + failover decision logic)
5. Inline Findings (P1 for dead code, P2 for visibility)
6. Footer with commit hash

## Next-Agent Starting Position
- All analysis and test results are above.
- Use `git show pr-23-head` or diff `6252ad6..pr-23-head` if you need to re-verify any line numbers.
- The PR branch ref `pr-23-head` is already fetched locally.
- Current branch: `main` (diverged from origin, but that's pre-existing).
