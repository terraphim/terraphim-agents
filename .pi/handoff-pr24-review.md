# Handoff: Structural PR Review of #24 (terraphim-ai#2301)

**Status**: Analysis ~75% complete. Architecture mapped, core files read, one test failure identified, draft findings prepared. Final review comment not yet written.

**Branch**: `pr-24-fetch` (head `f50f525`) — currently checked out, working tree clean.

**What was done**
1. Read `structural-pr-review` SKILL.md and internalised the output template.
2. Fetched PR #24 and identified the unique commit range against `origin/main`:
   - #2301 features: verdict poster, per-CLI extractor, drain-log source capture, lag-tolerant broadcast drain, verdict-derived commit status, verdict-template anchors in prompt.
   - #2275 fixes bundled in same branch: StaleReview outcome, empty-non-zero-exit classification, provider-health neutrality for EmptySuccess.
3. Read all core changed files in full:
   - `crates/terraphim_orchestrator/src/pr_review/poster.rs` (384 LOC, new)
   - `crates/terraphim_orchestrator/src/pr_review/extractor.rs` (326 LOC, new)
   - `crates/terraphim_orchestrator/src/reconcile_impl.rs` (~474 insertions, major)
   - `crates/terraphim_orchestrator/src/pr_poller.rs` (StaleReview + `head_matches_footer`)
   - `crates/terraphim_orchestrator/src/pr_dispatch.rs` (template anchors in prompt)
   - `crates/terraphim_orchestrator/src/pr_handlers_impl.rs` (wires `verdict_post` into ManagedAgent)
   - `crates/terraphim_orchestrator/src/auto_merge_impl.rs` (StaleReview handler)
   - `crates/terraphim_orchestrator/src/agent_run_record.rs` (empty-non-zero ModelError)
   - `crates/terraphim_orchestrator/src/output_poster.rs` (returns `u64` comment id)
   - `crates/terraphim_orchestrator/src/lib.rs` and `spawn_impl.rs` (add `verdict_post` field)
4. Ran `cargo test -p terraphim_orchestrator --lib`:
   - **918 passed, 1 failed, 1 ignored**.
   - Failure: `lib_tests::handle_review_pr_injects_per_agent_env_correctly` — `push_dump` missing `ADF_PUSH_SHA=deadbeef1234`. Unknown yet whether this is caused by #24 or pre-existing.
5. Read test fixtures (`drain_pi_rust_glm_review.log`, etc.) from branch to understand extractor input formats.

**Known draft findings** (to be classified and refined)
- **F1**: The `reviews_n` computation in `poster.rs` step 4 is always `1` because step 3 already returns `AlreadyPresent` when any comment contains the footer marker. Dead code / misleading comment — at least P2.
- **F2**: `extract_pi_rust` includes `message_start` in the `last_full_text` arm. A `message_start` event does not carry the final accumulated text; if no `message_end`/`turn_end` follows, the extractor could return partial startup text rather than the best-available delta. P1/P2 depending on blast-radius assessment.
- **F3**: `ManagedAgent` gained `verdict_post: Option<PrVerdictMeta>` but the field is NOT included in any serialization/persistence path. On orchestrator restart, agents that were mid-review will lose their verdict metadata and revert to exit-code-derived status. P1 if mid-review restart is a supported scenario.
- **F4**: `read_drain_log` uses synchronous `std::fs::read_to_string` inside async `post_verdict_from_drain`. The file is local and small, but this is a blocking call in an async context — P2 (performance/hygiene).
- **F5**: `render_verdict_body` wraps free-form text with default confidence `3/5` when no score is found. If the model genuinely omitted a confidence score, silently defaulting to 3/5 masks a parser/formatter bug — P1 (correctness/silent failure).
- **F6**: Test failure `handle_review_pr_injects_per_agent_env_correctly` must be root-caused before merge recommendation.

**What remains**
1. Root-cause the `lib_tests` failure (check if pre-existing on `origin/main`).
2. Run integration tests: `cargo test -p terraphim_orchestrator --test verdict_poster_tests --test remediation_tests`.
3. Verify all `ManagedAgent` construction sites set `verdict_post` (grep for `ManagedAgent {`).
4. Cross-check `pr_review::parse_verdict` contract against the rendered body in `poster.rs` — `render_verdict_body` uses markdown `###` headings but `parse_verdict` expects HTML `<h3>` tags (though it has a markdown fallback). Confirm this is intentional.
5. Classify findings into P0/P1/P2, calibrate confidence score (likely 3/5 or 4/5 depending on test-failure root cause).
6. Produce the Mermaid sequence diagram (multi-component: orchestrator → drain → extractor → poster → Gitea → status).
7. Write the final structured review comment following the exact SKILL template.
8. Post review via `gtr` or save to file for human posting.

**Next-agent starting position**
```bash
cd /data/projects/terraphim/terraphim-agents
git branch  # currently on pr-24-fetch
cargo test -p terraphim_orchestrator --lib -- handle_review_pr_injects_per_agent_env_correctly
```

Key files to re-read if needed:
- `crates/terraphim_orchestrator/src/pr_review/poster.rs`
- `crates/terraphim_orchestrator/src/pr_review/extractor.rs`
- `crates/terraphim_orchestrator/src/reconcile_impl.rs`
- `crates/terraphim_orchestrator/src/pr_handlers_impl.rs`

**Co-Authored-By: Claude <noreply@anthropic.com>**
