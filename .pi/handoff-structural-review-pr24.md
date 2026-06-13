# Incomplete Handoff: Structural PR Review #24

## Status
Analysis ~70% complete. Key modules read and initial findings identified. Final synthesis into the structural-pr-review template NOT yet started.

## What's Done
- Read all core new modules in full:
  - `crates/terraphim_orchestrator/src/pr_review.rs` — verdict parser + evaluate + AutoMergeCriteria
  - `crates/terraphim_orchestrator/src/pr_review/extractor.rs` — per-CLI assistant-text extractor with real fixtures
  - `crates/terraphim_orchestrator/src/pr_review/poster.rs` — verdict comment poster with idempotency + render_verdict_body
- Read integration diffs for:
  - `reconcile_impl.rs` — lagged-tolerant broadcast drain, drain-file preference, verdict-derived status wiring
  - `pr_poller.rs` — Remediate / StaleReview outcomes, findings_excerpt, RemediationAttempts persistence
  - `auto_merge_impl.rs` — handle_remediation with fleet-wide cap, scoping, confidence-not-improving guard
  - `pr_handlers_impl.rs` — ManagedAgent.verdict_post construction (min_confidence hardcoded to 5)
  - `pr_dispatch.rs` — build_review_task carries template anchors
  - `config.rs` — AutoMergeConfig added
  - `agent_run_command.rs` — run_synthetic_with_findings
  - `tests/verdict_poster_tests.rs` — integration tests against fake-Gitea harness

## Preliminary Findings (to be classified and written up)
- **P1 (correctness)**: `extract_pass_through` in `extractor.rs` skips any line starting with `# `, which would strip legitimate markdown H1 headings if the model emits them. Prompt asks for `###`, but this is a latent correctness risk.
- **P1 (design)**: `render_verdict_body` in `poster.rs` only detects markdown `###`/`##` headings for the "already well-formed" fast-path. If the model ever emits HTML `<h3>` headings (the `structural-pr-review` skill spec says it should), the body gets double-wrapped with duplicated sections.
- **P2 (dead code)**: `PrVerdictMeta.min_confidence` is hardcoded to `5` in `pr_handlers_impl.rs` and is never read by `post_verdict_from_drain`.
- **P2 (blocking I/O in async)**: `post_verdict_from_drain` calls `std::fs::read_to_string` directly inside an async function.
- **P2 (redundant logic)**: In `post_verdict_from_drain`, the `reviews_n` calculation after the idempotency check is always `1` because the idempotency check already returns if any comment carries the footer marker.

## What Remains
1. Read the remaining changed files not yet examined in detail:
   - `tests/remediation_tests.rs` (very large, 1366 lines added — the main integration test)
   - `tests/synthetic_run_tests.rs` (204 lines)
   - `crates/terraphim_orchestrator/src/lib.rs` drain log writing path (around `start_output_log_drain`)
   - Any changes to `output_poster.rs` not yet verified
2. Cross-file consistency check:
   - Verify `AutoMergeCriteria::from(&AutoMergeConfig)` maps all fields correctly
   - Check that `pr_review::author_is_agent` matches the actual agent author list used elsewhere
   - Verify `post_raw_as_agent_for_project` token routing for `pr-reviewer` is correct
3. Verify PR claims against code:
   - "verdict-derived status" — confirm the reconcile arm maps all 4 VerdictPostOutcome variants correctly
   - "orchestrator-owned verdict comment posting" — confirm model is NOT asked to self-post
   - "idempotency" — confirm per-(project, pr, head_sha) dedupe works
4. Check unchanged context:
   - `OutputPoster::tracker_for` behaviour when `pr-reviewer` has no agent-specific token
   - `ManagedAgent` drop behaviour and `output_tmp_path` cleanup
5. Synthesize the full structural PR review following the exact template (Summary → Confidence Score → Important Files → Diagram → Inline Findings → Footer)
6. Select diagram type (sequenceDiagram recommended for the multi-component request/response flow: dispatcher → agent → drain → extractor → poster → Gitea → status)
7. Calibrate confidence score (likely 3/5 or 4/5 depending on P1 disposition)

## Next-Agent Starting Position
Start from the preliminary findings above. Open `crates/terraphim_orchestrator/tests/remediation_tests.rs` to understand the integration test coverage, then cross-reference the reconcile arm in `reconcile_impl.rs` around line 978-1100 where `VerdictPostOutcome` is matched. Produce the final review in GitHub/Gitea-ready HTML `<h3>` format and save it to `/data/projects/terraphim/terraphim-agents/.pi/review-pr24.md`.

## Commit
No code changes made (review-only task). Working tree unchanged except for this handoff file.
