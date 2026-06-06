# Research Document: Fix PR #18 Issues (terraphim-agents#2264)

**Status**: Draft
**Author**: Agent
**Date**: 2026-06-06
**Related**: terraphim-agents#18, terraphim-ai#2264

## Executive Summary

The structural PR review of terraphim-agents#18 identified two P1 issues blocking merge: (1) merge conflicts in `.terraphim/adf.toml`, and (2) fragile HTML string parsing in `findings_excerpt()`. This research explores robust parsing alternatives using existing workspace crates (`regex`, `terraphim_automata`) and designs a surgical fix plan that addresses all review findings while maintaining the additive, bounded remediation loop design.

## Essential Questions Check

| Question | Answer | Evidence |
|----------|--------|----------|
| Energizing? | Yes | Fixes blocking issues for a critical feature (#2264) that corrects the "escalate-first" anti-pattern |
| Leverages strengths? | Yes | Reuses existing `terraphim_automata` and `regex` crates already in the dependency tree |
| Meets real need? | Yes | PR #18 is blocked from merge; the remediation loop cannot deploy without these fixes |

**Proceed**: Yes -- 3/3 YES

## Problem Statement

### Description
The `findings_excerpt()` function in `pr_poller.rs` extracts the "Inline Findings" section from structured PR review comments using literal string searches for HTML headings (`<h3>Inline Findings</h3>`) and trims on `<sub>` tags. This is fragile because:
1. Reviewer output format changes (e.g., `<h4>`, markdown-only, HTML escaping differences) break extraction
2. Nested or inline `<sub>` tags in review body cause premature truncation
3. No validation that extracted text contains actual findings
4. Silent fallback to whole body (up to 16KB) when no heading found

Additionally, the branch has merge conflicts in `.terraphim/adf.toml` against `main`.

### Impact
- **Blocking**: PR #18 cannot merge with conflicts
- **Runtime risk**: Broken extraction means fix-agents receive incorrect/missing reviewer findings, reducing remediation quality
- **Observability gap**: Silent fallback means operators cannot detect reviewer format drift

### Success Criteria
1. Merge conflicts resolved via rebase
2. `findings_excerpt()` uses robust parsing with structured markers
3. Fallback paths are logged (not silent)
4. All quality gates pass (fmt, clippy, tests)

## Current State Analysis

### Existing Implementation

**`findings_excerpt()`** (`pr_poller.rs:443-476`):
- Searches for 4 literal heading strings (HTML h3 and markdown h3 variants)
- Falls back to index 0 (whole body) if no match
- Trims on "Last reviewed commit:" footer with `<sub>` tag backtrack
- Capped at 16KB on char boundaries

**Reviewer comment format** (from `structural-pr-review` skill output):
```markdown
<h3>Inline Findings</h3>

**P0 file.rs:42**: **Title**
Description...

**P1 file.rs:100**: **Title**
Description...

<h3>Footer</h3>
<sub>Last reviewed commit: abc123 | Reviews (1)</sub>
```

### Code Locations

| Component | Location | Purpose |
|-----------|----------|---------|
| findings_excerpt | `pr_poller.rs:443-476` | Extract findings from reviewer comment |
| is_pr_reviewer_comment | `pr_poller.rs:~330` | Detect structural reviewer comments |
| OutputPoster | `output_poster.rs` | Post trigger/escalation comments |
| RemediationAttempts | `pr_poller.rs:~590` | Track per-(project, PR) attempt counts |
| .terraphim/adf.toml | repo root | Repo-local agent definitions |

### Data Flow
```
Reviewer comment → evaluate_pr_verdict → findings_excerpt → EvaluationOutcome::Remediate
                                                    ↓
                                            handle_remediation
                                                    ↓
                                        OutputPoster::post_raw_for_project
                                                    ↓
                                        @adf:pr-remediation trigger comment
```

## Constraints

### Technical Constraints
- **Existing crates only**: Must use `regex` or `terraphim_automata` (already in Cargo.toml)
- **No new dependencies**: Avoid adding html5ever, scraper, or markdown parsers
- **Additive only**: Cannot modify reviewer agent output format (CTO directive)
- **Performance**: Parsing happens on every below-threshold PR poll; must be O(n) or better

### Business Constraints
- **Merge ASAP**: PR #18 blocks #2264 deployment
- **Minimal scope**: Fix review findings only, no feature creep

## Vital Few (Essentialism)

### Essential Constraints (Max 3)

| Constraint | Why It's Vital | Evidence |
|------------|----------------|----------|
| Use existing crates only (regex/automata) | Adding dependencies increases compile time, supply chain risk, and review surface | `regex` and `terraphim_automata` already in Cargo.toml |
| Structured marker approach | HTML string parsing is the root fragility; markers are robust against format changes | Reviewer skill outputs HTML headings today but could change |
| Add logging to fallback paths | Silent failures are unobservable in production | Current code has no tracing in the no-match path |

### Eliminated from Scope

| Eliminated Item | Why Eliminated |
|-----------------|----------------|
| Full HTML parser (html5ever) | Overkill for boundary detection; adds heavy dependency |
| Markdown parser (pulldown-cmark) | Same overkill; reviewer output is mixed HTML/markdown |
| Persistent escalation dedupe state | In-memory is acceptable per design; disk persistence is Milestone 2 |
| Changing reviewer agent output format | CTO directive: reviewers untouched |
| Fixing `tests/fleet_config.rs` | Pre-existing issue (commit 43f2948), not introduced by this PR |

## Dependencies

### Internal Dependencies

| Dependency | Impact | Risk |
|------------|--------|------|
| `terraphim_automata` | Provides `find_matches` for Aho-Corasick multi-pattern matching | Low -- already used in `kg_router.rs`, `agent_run_record.rs` |
| `regex` | Provides `Regex` for structured marker extraction | Low -- standard crate, already in Cargo.toml |

### External Dependencies

| Dependency | Version | Risk | Alternative |
|------------|---------|------|-------------|
| regex | 1.x | Low | None needed |

## Risks and Unknowns

### Known Risks

| Risk | Likelihood | Impact | Mitigation |
|------|------------|--------|------------|
| terraphim_automata API doesn't suit this use case | Low | Medium | Fallback to regex; both are already compiled in |
| Merge conflict resolution introduces errors | Low | High | Careful manual rebase; verify with adf --check |
| Added logging increases noise | Low | Low | Use `tracing::debug!` not `info!` |

### Open Questions

1. **Q**: Does `terraphim_automata::find_matches` return byte positions or string slices?
   **A**: Need to inspect the API (used in `kg_router.rs` and `agent_run_record.rs`)

2. **Q**: What is the exact current `.terraphim/adf.toml` on main?
   **A**: Need to read main branch version to resolve conflicts correctly

### Assumptions Explicitly Stated

| Assumption | Basis | Risk if Wrong | Verified? |
|------------|-------|---------------|-----------|
| Reviewer comments contain "Inline Findings" or "Findings" heading | Current structured-pr-review skill output | Low: fallback to whole body still works | Yes (from skill spec) |
| terraphim_automata supports multi-pattern string search | Used in kg_router.rs for Aho-Corasick | Low: regex is fallback | Partial (seen usage, not API docs) |
| Merge conflicts are only in `.terraphim/adf.toml` | Structural review found 2 conflicts there | Medium: could be more | No (need to verify) |

## Research Findings

### Key Insights

1. **`terraphim_automata::find_matches` is Aho-Corasick based**: From usage in `kg_router.rs` and `agent_run_record.rs`, it performs multi-pattern matching against text. This is ideal for finding multiple heading variants in a single pass.

2. **Regex is simpler for boundary extraction**: While Aho-Corasick finds headings efficiently, regex with capture groups is more ergonomic for extracting the text between a heading and a footer marker.

3. **Hybrid approach is optimal**: Use `regex` for the main parsing (find heading → extract until footer) because:
   - Single regex can match heading variants with alternation
   - Capture groups cleanly extract the findings body
   - No need for multi-pattern Aho-Corasick (only 2-4 heading variants)
   - Regex is already a dependency

4. **Structured markers are the right fix**: Instead of parsing HTML, add `<!-- ADF_FINDINGS_START -->` and `<!-- ADF_FINDINGS_END -->` markers to the reviewer output (via the `output_poster` or `pr_review` module). Since the reviewer output is generated by the orchestrator itself (via the `structured-pr-review` skill invocation), adding markers is within our control.

### Relevant Prior Art

- `terraphim_automata::find_matches` usage in `kg_router.rs` -- multi-pattern Aho-Corasick matching
- `pr_review::parse_verdict` -- existing structured verdict parser (the output we consume)
- `output_poster.rs` -- posts comments to Gitea (where markers would be injected)

### Technical Spikes Needed

| Spike | Purpose | Estimated Effort |
|-------|---------|------------------|
| Verify regex approach compiles and passes tests | Confirm regex extraction works on sample reviewer comments | 30 min |
| Test rebase conflict resolution | Ensure `.terraphim/adf.toml` merge is clean | 15 min |

## Recommendations

### Proceed/No-Proceed
**Proceed** -- The fix is surgical, uses existing crates, and unblocks a critical feature.

### Scope Recommendations
1. Fix `findings_excerpt()` to use regex-based parsing with structured markers
2. Add `tracing::debug!` fallback logging
3. Rebase and resolve `.terraphim/adf.toml` conflicts
4. Do NOT fix `tests/fleet_config.rs` (pre-existing)
5. Do NOT add persistent escalation dedupe (out of scope)

### Risk Mitigation Recommendations
- Use regex with fallback to current behaviour (preserve existing logic as backup)
- Add unit tests for `findings_excerpt()` with various comment formats
- Rebase carefully, preserving both #2203 and #2264 agent blocks

## Next Steps

If approved:
1. Read main branch `.terraphim/adf.toml` to understand conflict
2. Design the regex-based `findings_excerpt()` with markers
3. Implement and test
4. Rebase branch onto main
5. Run full quality gates
6. Update PR #18

## Appendix

### Reference Materials
- `crates/terraphim_orchestrator/src/pr_poller.rs` (current findings_excerpt)
- `crates/terraphim_orchestrator/src/pr_review.rs` (verdict parsing)
- `crates/terraphim_orchestrator/src/output_poster.rs` (comment posting)
- `.terraphim/adf.toml` (repo-local agents)

### Code Snippets

Current fragile implementation:
```rust
fn findings_excerpt(body: &str) -> String {
    const HEADINGS: &[&str] = &[
        "<h3>Inline Findings</h3>",
        "<h3>Findings</h3>",
        "### Inline Findings",
        "### Findings",
    ];
    let start = HEADINGS
        .iter()
        .filter_map(|h| body.find(h))
        .min()
        .unwrap_or(0);
    // ... trim on "Last reviewed commit:" and <sub>
}
```
