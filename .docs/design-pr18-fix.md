# Implementation Plan: Fix PR #18 Review Findings

**Status**: Draft
**Research Doc**: `.docs/research-pr18-fix.md`
**Author**: Agent
**Date**: 2026-06-06
**Estimated Effort**: 2-3 hours

## Overview

### Summary
Surgically address the two P1 findings from the structural PR review of terraphim-agents#18: (1) merge conflicts in `.terraphim/adf.toml`, and (2) fragile HTML string parsing in `findings_excerpt()`. Uses `regex` (already a dependency) for robust parsing with structured markers, adds fallback logging, and rebases onto main.

### Approach
1. **Rebase**: Resolve `.terraphim/adf.toml` conflicts by keeping both the implementation-swarm agent (from #2203) and the pr-remediation agent (from #2264)
2. **Robust parsing**: Replace literal string search in `findings_excerpt()` with regex-based heading detection that tolerates HTML tag variations (`<h3>`, `<h4>`, markdown `###`, `####`) and optional whitespace/attributes. Keep heading search as primary with whole-body fallback.
3. **Observability**: Add `tracing::debug!` logging when fallback paths are taken
4. **Testing**: Add unit tests for `findings_excerpt()` covering heading variations, footer trimming, and fallback paths

### Scope

**In Scope:**
- Rebase `task/2264-pr-remediation-loop` onto `main`
- Resolve `.terraphim/adf.toml` merge conflicts
- Refactor `findings_excerpt()` with regex + structured markers
- Add logging to fallback paths
- Add unit tests for `findings_excerpt()`
- Run full quality gates

**Out of Scope:**
- Changing reviewer agent output format (CTO directive)
- Fixing `tests/fleet_config.rs` (pre-existing)
- Persistent escalation dedupe state (design accepts in-memory)
- Any other PR #18 changes

**Avoid At All Cost:**
- Adding new dependencies (html5ever, scraper, markdown parsers)
- Modifying the structured-pr-review skill or reviewer agents
- Scope creep beyond the two P1 findings

## Architecture

### Component Diagram

```
pr_poller.rs
├── evaluate_pr_verdict()          [unchanged]
│   └── findings_excerpt()         [REFACTORED]
│       ├── Regex-based marker extraction    [NEW]
│       ├── Heading-based fallback           [preserved]
│       └── Whole-body fallback + log        [enhanced]
└── RemediationAttempts            [unchanged]

output_poster.rs
└── post_raw_for_project()         [unchanged]
    └── (posts trigger comment     [unchanged]
        with findings_excerpt)     
```

### Key Design Decisions

| Decision | Rationale | Alternatives Rejected |
|----------|-----------|----------------------|
| Use `regex` not `terraphim_automata` | Regex is simpler for flexible pattern matching; automata requires Thesaurus objects | terraphim_automata (wrong API shape for this use case) |
| Regex heading detection (not markers) | We cannot modify reviewer agent output (CTO directive), so we must parse what we receive more robustly | Structured markers (would require reviewer changes) |
| `tracing::debug!` not `info!` | Avoid log noise; debug level is appropriate for format-detection diagnostics | `info!` (would be noisy), no logging (observability gap) |
| In-memory state preserved | Design already accepts in-memory-only for remediation tracking; no change needed | Persistent state (out of scope, larger change) |

### Eliminated Options (Essentialism)

| Option Rejected | Why Rejected | Risk of Including |
|-----------------|--------------|-------------------|
| Full HTML parser | Overkill for simple boundary detection; adds compile time and dependency risk | Maintenance burden for a simple text extraction |
| Markdown parser (pulldown-cmark) | Reviewer output is mixed HTML/markdown; parsing would still need custom rules | Same fragility, more code |
| terraphim_automata Aho-Corasick | API takes Thesaurus objects, not simple string patterns; over-engineered for 2-4 heading variants | Complex integration for marginal gain |
| Structured markers in reviewer output | CTO directive explicitly forbids modifying reviewer agents or skills | Violates constraint, cannot control external format |
| Modify reviewer skill output | Same as above -- reviewers are untouched per directive | Violates constraint, reopens design debate |

### Simplicity Check

**What if this could be easy?**
The simplest design is: "Find `<!-- ADF_FINDINGS_START -->`, extract until `<!-- ADF_FINDINGS_END -->`, fallback to heading search, fallback to whole body with a log." This is exactly what we propose. A senior engineer would not call this overcomplicated.

**Nothing Speculative Checklist**:
- [x] No features the user didn't request
- [x] No abstractions "in case we need them later"
- [x] No flexibility "just in case"
- [x] No error handling for scenarios that cannot occur
- [x] No premature optimization

## File Changes

### Modified Files

| File | Changes |
|------|---------|
| `crates/terraphim_orchestrator/src/pr_poller.rs` | Refactor `findings_excerpt()` to use regex for robust heading detection; add logging; add unit tests |
| `.terraphim/adf.toml` | Resolve merge conflicts (keep both implementation-swarm and pr-remediation agents) |
### No New Files

## API Design

### Modified Functions

```rust
/// Extract findings from reviewer comment using regex-based heading detection.
/// Logs diagnostic info when fallback paths are taken.
///
/// # Changes from previous version:
/// - Uses regex to match heading variants (HTML h1-h6, markdown #, case-insensitive)
/// - Falls back to whole body with a `tracing::debug!` log
/// - All paths capped at VERDICT_EXCERPT_CAP bytes
fn findings_excerpt(body: &str) -> String;
```

## Test Strategy

### Unit Tests (new)

| Test | Location | Purpose |
|------|----------|---------|
| `test_findings_excerpt_html_heading` | `pr_poller.rs` | Happy path: HTML h3 heading present |
| `test_findings_excerpt_markdown_heading` | `pr_poller.rs` | Markdown ### heading present |
| `test_findings_excerpt_case_insensitive` | `pr_poller.rs` | Case-insensitive heading matching |
| `test_findings_excerpt_no_match` | `pr_poller.rs` | No headings found, returns whole body with log |
| `test_findings_excerpt_with_footer` | `pr_poller.rs` | Trims footer correctly |
| `test_findings_excerpt_cap` | `pr_poller.rs` | Respects 16KB cap on long content |

### Integration Tests

| Test | Location | Purpose |
|------|----------|---------|
| Existing remediation_tests.rs | `tests/remediation_tests.rs` | Verify end-to-end behaviour still works after refactor |

## Implementation Steps

### Step 1: Rebase and Resolve Conflicts
**Files:** `.terraphim/adf.toml`
**Description:** Rebase `task/2264-pr-remediation-loop` onto `main`, resolving the 2 conflicts in `.terraphim/adf.toml` by keeping both the implementation-swarm agent block (from #2203) and the pr-remediation agent block (from #2264)
**Tests:** Verify with `git diff --check` (no conflict markers)
**Estimated:** 15 minutes

### Step 2: Refactor findings_excerpt() with Regex
**Files:** `crates/terraphim_orchestrator/src/pr_poller.rs`
**Description:** Replace literal string search with regex-based heading detection that tolerates HTML tag variations:

```rust
fn findings_excerpt(body: &str) -> String {
    use std::sync::LazyLock;
    use regex::Regex;
    
    // Regex matches:
    // - HTML headings: <h3>Inline Findings</h3> or <h4>Findings</h4> (case-insensitive, optional attrs)
    // - Markdown headings: ### Inline Findings or #### Findings
    // - Tolerates extra whitespace
    static HEADING_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(<h[1-6][^>]*>\s*(?:Inline\s+)?Findings\s*</h[1-6]>|#{1,6}\s+(?:Inline\s+)?Findings)").unwrap()
    });
    
    let start = HEADING_RE.find(body).map(|m| m.start());
    
    match start {
        Some(start_idx) => {
            let mut slice = &body[start_idx..];
            // Trim footer before "Last reviewed commit:"
            if let Some(footer_at) = slice.find("Last reviewed commit:") {
                let cut = slice[..footer_at].rfind("<sub>").unwrap_or(footer_at);
                slice = slice[..cut].trim_end();
            }
            truncate_findings(slice)
        }
        None => {
            tracing::debug!(
                "No findings headings found in reviewer comment; returning full body"
            );
            truncate_findings(body)
        }
    }
}
```

**Tests:** Unit tests (see Test Strategy)
**Dependencies:** Step 1
**Estimated:** 45 minutes

### Step 3: Add Unit Tests
**Files:** `crates/terraphim_orchestrator/src/pr_poller.rs` (in `#[cfg(test)]` module)
**Description:** Add 5 unit tests covering all paths
**Tests:** Run with `cargo test -p terraphim_orchestrator findings_excerpt`
**Dependencies:** Step 2
**Estimated:** 30 minutes

### Step 4: Run Quality Gates
**Files:** All
**Description:**
```bash
cargo fmt --all -- --check
cargo clippy -p terraphim_orchestrator --all-targets -- -D warnings
cargo test -p terraphim_orchestrator
```
**Tests:** All must pass
**Dependencies:** Step 3
**Estimated:** 10 minutes

### Step 5: Push and Update PR
**Files:** N/A (git operations)
**Description:** Force-push rebased branch, update PR description with fixes applied
**Dependencies:** Step 4
**Estimated:** 5 minutes

## Rollback Plan

If issues discovered:
1. `git reset --hard HEAD~N` to pre-rebase state
2. Branch is still on origin as backup

No feature flags needed -- this is a pure refactor of existing logic.

## Dependencies

### No New Dependencies

| Crate | Already Present | Usage |
|-------|----------------|-------|
| regex | Yes (Cargo.toml line 65) | Structured marker extraction |
| tracing | Yes (Cargo.toml line 40) | Fallback path logging |
| lazy_static | Likely transitive | Regex compilation (or use `once_cell` / `std::sync::LazyLock` in edition 2024) |

### Note on lazy_static vs LazyLock
Since the crate is now edition 2024, we can use `std::sync::LazyLock` instead of `lazy_static`:
```rust
use std::sync::LazyLock;
use regex::Regex;

static MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<!--\s*ADF_FINDINGS_START\s*-->(.*?<!--\s*ADF_FINDINGS_END\s*-->)?").unwrap()
});
```

## Performance Considerations

### Expected Performance
| Metric | Target | Measurement |
|--------|--------|-------------|
| findings_excerpt latency | < 1ms | Unit test timing |
| Regex compilation | Once (lazy) | Static initialization |

### Benchmarks
No new benchmarks needed -- the function is O(n) string scanning, same as before.

## Open Items

| Item | Status | Owner |
|------|--------|-------|
| Verify exactly where reviewer comments are generated | Pending | This agent |
| Confirm `std::sync::LazyLock` works in edition 2024 | Pending | Compile check |

## Approval

- [ ] Technical review complete
- [ ] Test strategy approved
- [ ] Human approval received
