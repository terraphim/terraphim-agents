//! Polling helpers for ROC v1 Step F — turn open PRs + reviewer comments into
//! [`crate::dispatcher::DispatchTask::AutoMerge`] tasks.
//!
//! The orchestrator invokes [`crate::AgentOrchestrator::poll_pending_reviews`] once
//! per `reconcile_tick`. That method walks every project with a Gitea config,
//! lists open PRs, looks for the latest structural-pr-review comment, calls
//! [`crate::pr_review::parse_verdict`] + [`crate::pr_review::evaluate`], and
//! enqueues a [`crate::dispatcher::DispatchTask::AutoMerge`] when — and only when — every gate
//! in [`crate::pr_review::AutoMergeCriteria::default`] is satisfied.
//!
//! The module is split into:
//!
//! - [`PrSummary`] / [`PrComment`]: transport types decoupled from the Gitea
//!   client so integration tests can supply in-memory fixtures.
//! - [`PrTracker`]: async trait with one real implementation
//!   ([`GiteaPrTracker`]) wrapping [`terraphim_tracker::GiteaTracker`] and any
//!   number of in-memory test implementations.
//! - [`evaluate_pr_verdict`]: pure function that turns a [`PrSummary`] + the
//!   latest [`PrComment`] into an [`EvaluationOutcome`] (parse, evaluate,
//!   classify). Extracted so tests drive it without any dispatcher state.
//! - [`PrPollRateLimiter`] / [`AutoMergeDedupeSet`]: in-memory guards that
//!   keep the poller from hammering Gitea and from double-enqueuing the same
//!   (PR, head-SHA).
//!
//! See `cto-executive-system/plans/adf-rate-of-change-design.md` §Step F and
//! Gitea issue `terraphim/adf-fleet#34`.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::pr_review::{
    self, AutoMergeCriteria, AutoMergeDecision, PrMetadata, ReviewVerdict, VerdictParseError,
};

/// Login that identifies the structural-pr-review agent.
///
/// Reviewer comments not authored by this login are ignored even if they
/// contain a `Last reviewed commit:` footer, so a human comment with the
/// same shape cannot accidentally trigger auto-merge.
pub const PR_REVIEWER_LOGIN: &str = "pr-reviewer";

/// Minimum interval between polls of the same PR. Prevents the reconcile
/// loop from re-hitting Gitea for the same PR every tick when the tick
/// cadence is short (<60s).
pub const PR_POLL_MIN_INTERVAL: Duration = Duration::from_secs(60);
/// Native CI context emitted by `terraphim-gitea-runner`.
pub const NATIVE_CI_CONTEXT: &str = "native-ci / build (push)";

/// ADF PR gate commit-status contexts required before auto-merge.
pub const ADF_REVIEWER_CONTEXT: &str = "adf/pr-reviewer";
pub const ADF_VALIDATION_CONTEXT: &str = "adf/validation";
pub const ADF_VERIFICATION_CONTEXT: &str = "adf/verification";

/// All contexts that must be terminal `success` on the current head SHA.
pub const MERGE_REQUIRED_CONTEXTS: &[&str] = &[
    NATIVE_CI_CONTEXT,
    ADF_REVIEWER_CONTEXT,
    ADF_VALIDATION_CONTEXT,
    ADF_VERIFICATION_CONTEXT,
];

/// ADF contexts whose PR comments carry an `adf:gate-result` block.
pub const ADF_GATE_CONTEXTS: &[&str] = &[
    ADF_REVIEWER_CONTEXT,
    ADF_VALIDATION_CONTEXT,
    ADF_VERIFICATION_CONTEXT,
];

/// Summary of an open pull request, decoupled from [`terraphim_tracker`] so
/// that tests can construct it without a live Gitea server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSummary {
    pub number: u64,
    pub author_login: String,
    pub head_sha: String,
    pub base_ref: String,
    pub diff_loc: u32,
}

/// Single comment on a pull request. Only the fields needed for verdict
/// parsing are captured; the full Gitea payload is deliberately not mirrored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrComment {
    pub id: u64,
    pub user_login: String,
    pub body: String,
    /// RFC3339-ish `updated_at` string from the Gitea API. Used only for
    /// ordering; comments without a timestamp sort as the earliest.
    pub updated_at: String,
}

/// Read-side abstraction over an issue-tracker capable of answering the two
/// questions the poller asks: "what PRs are open?" and "what comments does
/// PR N carry?". Kept minimal so the test impl stays trivial.
#[async_trait]
pub trait PrTracker: Send + Sync {
    async fn list_open_prs(&self) -> Result<Vec<PrSummary>, String>;
    async fn fetch_pr_comments(&self, pr_number: u64) -> Result<Vec<PrComment>, String>;

    /// Commit statuses posted on `head_sha` for `pr_number`. The default impl
    /// returns an empty list (no statuses) so existing in-memory trackers keep
    /// working unchanged and the status layer is a no-op for them. `pr_number`
    /// is passed for trackers that key on the PR rather than the SHA; the Gitea
    /// implementation keys on `head_sha`.
    async fn list_head_commit_statuses(
        &self,
        _pr_number: u64,
        _head_sha: &str,
    ) -> Result<Vec<crate::pr_gate::CommitStatusSummary>, String> {
        Ok(Vec::new())
    }
}

/// Mergeability snapshot returned by [`AutoMergeExecutor::get_pr_merge_state`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrMergeState {
    pub mergeable: bool,
    pub mergeable_state: String,
}

/// Outcome of a successful merge call, decoupled from
/// [`terraphim_tracker::GiteaMergeResult`] so the orchestrator handler can
/// be driven by in-memory test implementations without pulling the tracker
/// concrete types into test code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    pub pr_number: u64,
    pub merge_commit_sha: String,
    pub title: String,
}

/// Write-side abstraction used by the AutoMerge handler (ROC v1 Step G).
///
/// Re-uses [`PrTracker::list_open_prs`] for the defensive head-SHA re-check
/// and adds two writer methods: `merge_pr` (actually merge the PR) and
/// `open_failure_issue` (record an `[ADF]` tracking issue when the merge
/// call fails). Test impls are plain structs that record calls — no mock
/// frameworks involved.
#[async_trait]
pub trait AutoMergeExecutor: PrTracker {
    /// Merge `pr_number` on the project this executor is scoped to.
    ///
    /// The real Gitea implementation does a standard merge with branch
    /// deletion; the style/flag choice is intentionally not parameterised
    /// here — it is a per-project policy baked into the impl.
    async fn merge_pr(&self, pr_number: u64) -> Result<MergeOutcome, String>;

    /// Fetch live mergeability for `pr_number` (used when Gitea returns a
    /// transient `405 Please try again later` during merge — terraphim-ai#2432).
    async fn get_pr_merge_state(&self, pr_number: u64) -> Result<PrMergeState, String>;

    /// Create an `[ADF]` tracking issue describing a merge failure so a
    /// human can follow up. Returns the newly created issue number.
    async fn open_failure_issue(
        &self,
        title: &str,
        body: &str,
        labels: &[&str],
    ) -> Result<u64, String>;
}

/// Real [`PrTracker`] backed by [`terraphim_tracker::GiteaTracker`].
pub struct GiteaPrTracker {
    inner: terraphim_tracker::GiteaTracker,
}

impl GiteaPrTracker {
    pub fn new(inner: terraphim_tracker::GiteaTracker) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl PrTracker for GiteaPrTracker {
    async fn list_open_prs(&self) -> Result<Vec<PrSummary>, String> {
        self.inner
            .list_open_prs()
            .await
            .map(|v| {
                v.into_iter()
                    .map(|p| PrSummary {
                        number: p.number,
                        author_login: p.author_login,
                        head_sha: p.head_sha,
                        base_ref: p.base_ref,
                        diff_loc: p.diff_loc,
                    })
                    .collect()
            })
            .map_err(|e| e.to_string())
    }

    async fn fetch_pr_comments(&self, pr_number: u64) -> Result<Vec<PrComment>, String> {
        self.inner
            .fetch_comments(pr_number, None)
            .await
            .map(|v| {
                v.into_iter()
                    .map(|c| PrComment {
                        id: c.id,
                        user_login: c.user.login,
                        body: c.body,
                        updated_at: c.updated_at,
                    })
                    .collect()
            })
            .map_err(|e| e.to_string())
    }

    async fn list_head_commit_statuses(
        &self,
        _pr_number: u64,
        head_sha: &str,
    ) -> Result<Vec<crate::pr_gate::CommitStatusSummary>, String> {
        let owner = self.inner.owner().to_string();
        let repo = self.inner.repo().to_string();
        self.inner
            .list_commit_statuses(&owner, &repo, head_sha)
            .await
            .map(|v| {
                v.into_iter()
                    .map(|s| crate::pr_gate::CommitStatusSummary {
                        context: s.context,
                        state: crate::pr_gate::CommitStatusState::from_api_str(&s.state),
                        created_at_unix: parse_rfc3339_to_unix(s.created_at.as_deref()),
                    })
                    .collect()
            })
            .map_err(|e| e.to_string())
    }
}

#[async_trait]
impl AutoMergeExecutor for GiteaPrTracker {
    async fn merge_pr(&self, pr_number: u64) -> Result<MergeOutcome, String> {
        self.inner
            .merge_pull(pr_number, terraphim_tracker::MergeStyle::Merge, true)
            .await
            .map(|r| MergeOutcome {
                pr_number: r.pr_number,
                merge_commit_sha: r.merge_commit_sha,
                title: r.title,
            })
            .map_err(|e| e.to_string())
    }

    async fn get_pr_merge_state(&self, pr_number: u64) -> Result<PrMergeState, String> {
        self.inner
            .get_pull_merge_state(pr_number)
            .await
            .map(|s| PrMergeState {
                mergeable: s.mergeable,
                mergeable_state: s.mergeable_state,
            })
            .map_err(|e| e.to_string())
    }

    async fn open_failure_issue(
        &self,
        title: &str,
        body: &str,
        labels: &[&str],
    ) -> Result<u64, String> {
        let dedup_key = crate::pr_gate::extract_adf_failure_key(body)
            .map(str::to_string)
            .or_else(|| {
                // Legacy bodies without an explicit marker: fall back to title search
                // for the PR number pattern `[ADF] Auto-merge failed for PR #N`.
                title
                    .split('#')
                    .nth(1)
                    .map(|n| format!("ADF-Failure-Key: auto-merge#{n}"))
            });

        match dedup_key {
            Some(key) => self
                .inner
                .create_issue_or_comment(title, body, labels, &key)
                .await
                .map(|action| match action {
                    terraphim_tracker::IssueDedupAction::Created(n)
                    | terraphim_tracker::IssueDedupAction::Commented(n) => n,
                })
                .map_err(|e| e.to_string()),
            None => self
                .inner
                .create_issue(title, body, labels)
                .await
                .map(|i| i.number)
                .map_err(|e| e.to_string()),
        }
    }
}

/// Primary blocker preventing auto-merge enqueue (Refs terraphim-ai#2465).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoMergeBlockerKind {
    StatusMissing,
    StatusPending,
    StatusFailed,
    StatusFault,
    ConfidenceLow,
    PolicyP0,
    PolicyP1,
    PolicyCriteria,
    PolicyDiffCap,
    PolicyAuthor,
    Other,
}

impl std::fmt::Display for AutoMergeBlockerKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StatusMissing => write!(f, "status_missing"),
            Self::StatusPending => write!(f, "status_pending"),
            Self::StatusFailed => write!(f, "status_failed"),
            Self::StatusFault => write!(f, "status_fault"),
            Self::ConfidenceLow => write!(f, "confidence_low"),
            Self::PolicyP0 => write!(f, "policy_p0"),
            Self::PolicyP1 => write!(f, "policy_p1"),
            Self::PolicyCriteria => write!(f, "policy_criteria"),
            Self::PolicyDiffCap => write!(f, "policy_diff_cap"),
            Self::PolicyAuthor => write!(f, "policy_author"),
            Self::Other => write!(f, "other"),
        }
    }
}

/// Classify a human-readable gate failure reason (Refs terraphim-ai#2465).
pub fn classify_blocker(reason: &str) -> AutoMergeBlockerKind {
    if reason.contains("required status(es) not posted") {
        AutoMergeBlockerKind::StatusMissing
    } else if reason.contains("still pending") {
        AutoMergeBlockerKind::StatusPending
    } else if reason.contains("failed on head") {
        AutoMergeBlockerKind::StatusFailed
    } else if reason.contains("status-gate fault") {
        AutoMergeBlockerKind::StatusFault
    } else if reason.starts_with("confidence ") {
        AutoMergeBlockerKind::ConfidenceLow
    } else if reason.contains("P0 finding") {
        AutoMergeBlockerKind::PolicyP0
    } else if reason.contains("P1 finding") {
        AutoMergeBlockerKind::PolicyP1
    } else if reason.contains("unchecked acceptance criteria") {
        AutoMergeBlockerKind::PolicyCriteria
    } else if reason.contains("diff size") {
        AutoMergeBlockerKind::PolicyDiffCap
    } else if reason.contains("not a recognised agent") {
        AutoMergeBlockerKind::PolicyAuthor
    } else {
        AutoMergeBlockerKind::Other
    }
}

/// Outcome of applying the auto-merge policy to a single PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvaluationOutcome {
    /// Every gate cleared; the caller should enqueue [`crate::dispatcher::DispatchTask::AutoMerge`].
    Merge { head_sha: String },
    /// At least one gate failed. The reason is a short human-readable string
    /// suitable for logging or posting back to the PR.
    HumanReviewNeeded {
        reason: String,
        blocker_kind: AutoMergeBlockerKind,
    },
    /// Below-threshold confidence with no P0 findings and an otherwise clean
    /// gate (CONDITIONAL). Eligible for a bounded autonomous remediation loop
    /// (Gitea terraphim-ai#2264). `verdict_excerpt` is the verbatim reviewer
    /// Findings section so the fix-agent reads it as a read-only input
    /// contract; `confidence` is the coordinator confidence that gated the PR.
    Remediate {
        head_sha: String,
        reason: String,
        verdict_excerpt: String,
        confidence: u8,
    },
    /// Required commit statuses or gate-result comments are not yet present.
    AwaitingGates { reason: String },
    /// Gate results exist but target an older head SHA — wait for re-review.
    StaleGates { reason: String },
    /// A gate-result comment exists but did not parse as canonical JSON.
    GateParseError { reason: String },
    /// No pr-reviewer comment found yet — nothing to evaluate this tick.
    NoReviewerComment,
    /// A reviewer comment exists but did not parse as a structural verdict.
    ParseError { reason: String },
    /// A reviewer verdict exists and parses, but its `Last reviewed commit:`
    /// footer does not match the PR head — the review is stale. The poller must
    /// NOT merge and must NOT remediate; it treats the head as un-reviewed
    /// (awaiting a fresh review). Distinct from [`Self::HumanReviewNeeded`] so
    /// the staleness reason is logged and gated separately (Gitea
    /// terraphim-ai#2275).
    StaleReview { reviewed: String, head: String },
}

/// Return `true` when `comment.user_login == PR_REVIEWER_LOGIN` **or** the
/// body carries the canonical `Last reviewed commit:` footer emitted by the
/// structural-pr-review skill. The footer fallback lets the poller pick up
/// comments posted by agents running under an alternative login during
/// migration.
///
/// Orchestrator-owned gate failure envelopes (even when posted under the
/// `pr-reviewer` login) are excluded — they carry an `adf:gate-result` block
/// but are not structural review verdicts.
pub fn is_pr_reviewer_comment(comment: &PrComment) -> bool {
    if crate::pr_gate_result::is_gate_failure_envelope(&comment.body) {
        return false;
    }
    if comment.user_login == PR_REVIEWER_LOGIN {
        return true;
    }
    if is_pr_reviewer_gate_result_comment(&comment.body) {
        return true;
    }
    comment.body.contains("Last reviewed commit:") && !is_non_reviewer_agent_comment(&comment.body)
}

/// Gate comments are posted under the orchestrator's `root` login when no
/// per-agent token is configured (`own_token=false`). Recognise them by the
/// canonical `adf:gate-result` block for `pr-reviewer`.
fn is_pr_reviewer_gate_result_comment(body: &str) -> bool {
    crate::pr_gate_result::extract_gate_result(body)
        .ok()
        .is_some_and(|gate| gate.agent == "pr-reviewer" || gate.context == "adf/pr-reviewer")
}

/// Known heading prefixes emitted by non-reviewer ADF agents (security,
/// audit, traceability). Used to exclude comments that contain the
/// `Last reviewed commit:` footer but are not structural-pr-review output.
const NON_REVIEWER_HEADING_PREFIXES: &[&str] = &[
    "security_checklist Summary",
    "Security Audit Summary",
    "Requirements Traceability Summary",
    "Quality Gate Report",
];

/// Return `true` when the comment body starts with a known non-reviewer
/// agent heading, indicating it was produced by a different ADF skill.
fn is_non_reviewer_agent_comment(body: &str) -> bool {
    let trimmed = body.trim();
    for prefix in NON_REVIEWER_HEADING_PREFIXES {
        if trimmed.starts_with(prefix) {
            return true;
        }
    }
    false
}

/// Return the latest [`PrComment`] authored by the pr-reviewer, or `None`
/// when there is no such comment. "Latest" is `updated_at` ordering with
/// comment id as a tie-break.
pub fn latest_reviewer_comment(comments: &[PrComment]) -> Option<&PrComment> {
    reviewer_comments_newest_first(comments).into_iter().next()
}

/// Reviewer comments sorted newest-first (`updated_at`, then id).
fn reviewer_comments_newest_first(comments: &[PrComment]) -> Vec<&PrComment> {
    let mut out: Vec<&PrComment> = comments
        .iter()
        .filter(|c| is_pr_reviewer_comment(c))
        .collect();
    out.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    out
}

/// Resolve a [`ReviewVerdict`] from the newest pr-reviewer comment that
/// parses as either a structural review or a canonical `adf:gate-result`
/// block for `adf/pr-reviewer`.
fn resolve_reviewer_verdict(
    comments: &[PrComment],
    pr_number: u64,
    head_sha: &str,
) -> Result<(ReviewVerdict, u64), VerdictResolveError> {
    let candidates = reviewer_comments_newest_first(comments);
    if candidates.is_empty() {
        return Err(VerdictResolveError::NoReviewerComment);
    }

    let mut last_parse_reason = "no parseable reviewer verdict".to_string();
    for comment in candidates {
        match pr_review::parse_verdict(&comment.body, comment.id) {
            Ok(verdict) => return Ok((verdict, comment.id)),
            Err(parse_err) => match crate::pr_gate_result::extract_gate_result(&comment.body) {
                Ok(gate) if gate.agent == "pr-reviewer" || gate.context == "adf/pr-reviewer" => {
                    if gate.pr_number != pr_number {
                        last_parse_reason = format!(
                            "gate result PR #{} does not match PR #{}",
                            gate.pr_number, pr_number
                        );
                        continue;
                    }
                    if !head_matches_footer(head_sha, &gate.head_sha) {
                        last_parse_reason = format!(
                            "gate result head {} does not match PR head {}",
                            gate.head_sha, head_sha
                        );
                        continue;
                    }
                    return Ok((verdict_from_gate_result(&gate, comment.id), comment.id));
                }
                Ok(_) => {
                    last_parse_reason = "gate result is not from pr-reviewer".to_string();
                }
                Err(gate_err) => {
                    last_parse_reason = format!("{gate_err}; {}", describe_parse_error(parse_err));
                }
            },
        }
    }
    Err(VerdictResolveError::ParseError {
        reason: last_parse_reason,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum VerdictResolveError {
    NoReviewerComment,
    ParseError { reason: String },
}

fn verdict_from_gate_result(
    gate: &crate::pr_gate_result::PrGateResult,
    comment_id: u64,
) -> ReviewVerdict {
    use crate::pr_gate_result::GateStatus;

    let p0_count = match gate.status {
        GateStatus::Fail => gate.blocking_findings.max(1),
        _ => gate.blocking_findings,
    };
    let all_criteria_met = matches!(gate.status, GateStatus::Pass | GateStatus::Concerns)
        && gate.blocking_findings == 0;
    let commit_short_hash = gate.head_sha.chars().take(7).collect::<String>();

    ReviewVerdict {
        confidence: gate.confidence,
        p0_count,
        p1_count: 0,
        p2_count: 0,
        all_criteria_met,
        comment_id,
        commit_short_hash,
    }
}

/// Return `true` when `concerns` gate results should block auto-merge for this
/// project. `terraphim-ai` holds for human review; sub-repos may merge.
pub fn hold_concerns_for_project(project_id: &str) -> bool {
    project_id == "terraphim-ai"
}

/// Pure evaluator: given a PR, its comments, head commit statuses, and merge
/// policy, decide whether to enqueue auto-merge using canonical gate results.
pub fn evaluate_pr_gates(
    pr: &PrSummary,
    comments: &[PrComment],
    head_statuses: &[crate::pr_gate::CommitStatusSummary],
    project_id: &str,
    criteria: &AutoMergeCriteria,
) -> EvaluationOutcome {
    use crate::pr_gate_result::GateStatus;

    if criteria.require_agent_author
        && !crate::pr_review::author_is_agent(&pr.author_login, criteria)
    {
        return EvaluationOutcome::HumanReviewNeeded {
            reason: format!(
                "author `{}` is not a recognised agent; human-authored PRs require manual merge",
                pr.author_login
            ),
            blocker_kind: classify_blocker("author"),
        };
    }
    if pr.diff_loc > criteria.max_diff_loc {
        return EvaluationOutcome::HumanReviewNeeded {
            reason: format!(
                "diff size {} LoC exceeds cap {} LoC",
                pr.diff_loc, criteria.max_diff_loc
            ),
            blocker_kind: AutoMergeBlockerKind::PolicyDiffCap,
        };
    }

    let status_map = status_by_context(head_statuses);
    for context in MERGE_REQUIRED_CONTEXTS {
        match status_map.get(*context) {
            None => {
                return EvaluationOutcome::AwaitingGates {
                    reason: format!("missing commit status for `{context}`"),
                };
            }
            Some(state) if !matches!(state, crate::pr_gate::CommitStatusState::Success) => {
                return EvaluationOutcome::AwaitingGates {
                    reason: format!("commit status `{context}` is not success"),
                };
            }
            Some(_) => {}
        }
    }

    let hold_concerns = hold_concerns_for_project(project_id);
    for context in ADF_GATE_CONTEXTS {
        let Some(comment) = latest_gate_result_comment(comments, context) else {
            return EvaluationOutcome::AwaitingGates {
                reason: format!("no `adf:gate-result` comment for `{context}` yet"),
            };
        };
        let result = match crate::pr_gate_result::extract_gate_result(&comment.body) {
            Ok(result) => result,
            Err(err) => {
                return EvaluationOutcome::GateParseError {
                    reason: describe_gate_parse_error(context, err),
                };
            }
        };
        if result.head_sha != pr.head_sha {
            return EvaluationOutcome::StaleGates {
                reason: format!(
                    "`{context}` gate result targets {} but PR head is {}",
                    result.head_sha, pr.head_sha
                ),
            };
        }
        if result.pr_number != pr.number {
            return EvaluationOutcome::StaleGates {
                reason: format!(
                    "`{context}` gate result targets PR #{} but evaluating #{}",
                    result.pr_number, pr.number
                ),
            };
        }
        if result.blocking_findings > 0 {
            return EvaluationOutcome::HumanReviewNeeded {
                reason: format!(
                    "`{context}` reported {} blocking finding(s)",
                    result.blocking_findings
                ),
                blocker_kind: AutoMergeBlockerKind::PolicyP0,
            };
        }
        match result.status {
            GateStatus::Fail => {
                return EvaluationOutcome::HumanReviewNeeded {
                    reason: format!("`{context}` gate status is fail"),
                    blocker_kind: AutoMergeBlockerKind::PolicyP0,
                };
            }
            GateStatus::Concerns if hold_concerns => {
                return EvaluationOutcome::HumanReviewNeeded {
                    reason: format!(
                        "`{context}` reported concerns; terraphim-ai requires human review"
                    ),
                    blocker_kind: AutoMergeBlockerKind::Other,
                };
            }
            GateStatus::Pass | GateStatus::Concerns => {}
        }
    }

    EvaluationOutcome::Merge {
        head_sha: pr.head_sha.clone(),
    }
}

fn status_by_context(
    statuses: &[crate::pr_gate::CommitStatusSummary],
) -> std::collections::HashMap<&str, crate::pr_gate::CommitStatusState> {
    let mut map = std::collections::HashMap::new();
    for status in statuses {
        map.insert(status.context.as_str(), status.state);
    }
    map
}

/// Return the latest PR comment whose body contains a parseable
/// `adf:gate-result` block for `context`.
pub fn latest_gate_result_comment<'a>(
    comments: &'a [PrComment],
    context: &str,
) -> Option<&'a PrComment> {
    comments
        .iter()
        .filter(|comment| comment.body.contains("adf:gate-result"))
        .filter(|comment| {
            crate::pr_gate_result::extract_gate_result(&comment.body)
                .map(|result| result.context == context)
                .unwrap_or(false)
        })
        .max_by(|a, b| {
            a.updated_at
                .cmp(&b.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        })
}

fn describe_gate_parse_error(
    context: &str,
    err: crate::pr_gate_result::PrGateResultError,
) -> String {
    format!("`{context}` gate-result parse error: {err}")
}

/// Pure evaluator: given a PR + its comments + the merge policy, decide
/// whether to enqueue an auto-merge, ask for human review, or report a
/// parsing issue.
pub fn evaluate_pr_verdict(
    pr: &PrSummary,
    comments: &[PrComment],
    head_statuses: &[crate::pr_gate::CommitStatusSummary],
    criteria: &AutoMergeCriteria,
    required_contexts: &[String],
) -> EvaluationOutcome {
    use crate::pr_gate::{self, PrGateDecision, PrGateSnapshot};

    // 1. Status layer (no-op when `required_contexts` is empty -- reconcile_pr_gate
    //    returns ReadyForPolicy for an empty required set). Checked FIRST so a
    //    missing required status blocks before any comment parsing.
    let snapshot = PrGateSnapshot {
        pr_number: pr.number,
        head_sha: pr.head_sha.clone(),
        base_branch: pr.base_ref.clone(),
        required_contexts: required_contexts.to_vec(),
        head_statuses: head_statuses.to_vec(),
        // Staleness in this path is handled by missing/pending -> not Ready, so
        // a `now_unix` of 0 deliberately never trips the stale-pending timeout.
        now_unix: 0,
    };
    match pr_gate::reconcile_pr_gate(&snapshot) {
        PrGateDecision::ReadyForPolicy => { /* fall through to the structural layer */ }
        PrGateDecision::EnqueueMissingChecks { missing } => {
            return EvaluationOutcome::HumanReviewNeeded {
                reason: format!(
                    "required status(es) not posted on head: {}",
                    missing.join(", ")
                ),
                blocker_kind: AutoMergeBlockerKind::StatusMissing,
            };
        }
        PrGateDecision::AwaitingChecks { pending } => {
            return EvaluationOutcome::HumanReviewNeeded {
                reason: format!(
                    "required status(es) still pending on head: {}",
                    pending.join(", ")
                ),
                blocker_kind: AutoMergeBlockerKind::StatusPending,
            };
        }
        PrGateDecision::BlockedByFailedChecks { failed } => {
            return EvaluationOutcome::HumanReviewNeeded {
                reason: format!(
                    "required status(es) failed on head: {}",
                    failed
                        .iter()
                        .map(|(c, s)| format!("{c}={s}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                blocker_kind: AutoMergeBlockerKind::StatusFailed,
            };
        }
        PrGateDecision::FactoryFault { error } => {
            return EvaluationOutcome::HumanReviewNeeded {
                reason: format!("status-gate fault: {error}"),
                blocker_kind: AutoMergeBlockerKind::StatusFault,
            };
        }
    }

    // 2. Structural layer: accept either a structural-pr-review comment or a
    //    canonical `adf:gate-result` block posted by the pr-reviewer gate.
    let (verdict, verdict_comment_id) =
        match resolve_reviewer_verdict(comments, pr.number, &pr.head_sha) {
            Ok(v) => v,
            Err(VerdictResolveError::NoReviewerComment) => {
                return EvaluationOutcome::NoReviewerComment;
            }
            Err(VerdictResolveError::ParseError { reason }) => {
                return EvaluationOutcome::ParseError { reason };
            }
        };
    let latest = comments
        .iter()
        .find(|c| c.id == verdict_comment_id)
        .expect("verdict comment id must exist in input slice");

    // 2b. Structural SHA-bind (Gitea terraphim-ai#2275): the verdict footer's
    //     `commit_short_hash` must be a prefix of the current head, else the
    //     review is stale. Returns the distinct `StaleReview` outcome so the
    //     caller logs it separately and it is gated out of BOTH the merge and
    //     remediation paths (a stale verdict must not falsely merge, and a
    //     stale below-threshold verdict must not be treated as remediable).
    if !head_matches_footer(&pr.head_sha, &verdict.commit_short_hash) {
        return EvaluationOutcome::StaleReview {
            reviewed: verdict.commit_short_hash.clone(),
            head: pr.head_sha.clone(),
        };
    }

    let metadata = PrMetadata {
        pr_number: pr.number,
        author_login: pr.author_login.clone(),
        diff_loc: pr.diff_loc,
        head_sha: pr.head_sha.clone(),
        base_branch: pr.base_ref.clone(),
    };

    match pr_review::evaluate(&verdict, &metadata, criteria) {
        AutoMergeDecision::Merge => EvaluationOutcome::Merge {
            head_sha: pr.head_sha.clone(),
        },
        AutoMergeDecision::HumanReviewNeeded(reason) => {
            // CONDITIONAL classification (Gitea terraphim-ai#2264): a
            // below-threshold confidence with NO P0 findings, where the
            // confidence gate was the failing one, is remediable. The
            // confidence check is FIRST in `pr_review::evaluate`, so when
            // `confidence < min_confidence` the returned reason is the
            // confidence reason and no earlier gate fired. We additionally
            // re-assert `p0_count == 0` defensively. Every other failure
            // (P0, P1-over-cap, unchecked criteria, diff-cap, non-agent
            // author, status failure, stale review) stays HumanReviewNeeded.
            let remediable = verdict.confidence < criteria.min_confidence && verdict.p0_count == 0;
            if remediable {
                EvaluationOutcome::Remediate {
                    head_sha: pr.head_sha.clone(),
                    reason,
                    verdict_excerpt: findings_excerpt(&latest.body),
                    confidence: verdict.confidence,
                }
            } else {
                EvaluationOutcome::HumanReviewNeeded {
                    reason: reason.clone(),
                    blocker_kind: classify_blocker(&reason),
                }
            }
        }
    }
}

/// Maximum size of a verdict excerpt carried on [`EvaluationOutcome::Remediate`]
/// so the remediation trigger comment stays bounded.
const VERDICT_EXCERPT_CAP: usize = 16 * 1024;

/// Slice the verbatim `Inline Findings` section out of a reviewer comment
/// body for delivery to the fix-agent (Gitea terraphim-ai#2264, research R4).
///
/// The P0/P1/P2 parser counts finding lines only and never extracts their
/// text, so the fix-agent must receive the raw reviewer body. This helper
/// returns everything from the `Inline Findings` (or `Findings`) heading to
/// the end of the body, tolerating HTML `<h3>` and markdown `###` headings.
/// When no heading is found it falls back to the whole body. The result is
/// capped at [`VERDICT_EXCERPT_CAP`] bytes (on a char boundary) to keep the
/// trigger comment bounded.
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
    // Stop the excerpt before the `Last reviewed commit:` footer. Carrying
    // that footer verbatim into the trigger comment would make
    // `is_pr_reviewer_comment` misclassify the orchestrator's trigger as a
    // structural verdict (research R2). The findings text precedes the footer,
    // so trimming it loses no finding content.
    let mut slice = &body[start..];
    if let Some(footer_at) = slice.find("Last reviewed commit:") {
        // Trim back to just before the enclosing `<sub>` tag when present so
        // no dangling markup is left.
        let cut = slice[..footer_at].rfind("<sub>").unwrap_or(footer_at);
        slice = slice[..cut].trim_end();
    }
    if slice.len() <= VERDICT_EXCERPT_CAP {
        return slice.to_string();
    }
    // Truncate on a char boundary at or below the cap.
    let mut end = VERDICT_EXCERPT_CAP;
    while end > 0 && !slice.is_char_boundary(end) {
        end -= 1;
    }
    slice[..end].to_string()
}

/// True when either SHA string is a case-insensitive prefix of the other and
/// the shorter is at least 7 chars (git short-SHA floor). Empty or too-short
/// inputs return `false`.
///
/// Used to bind the structural verdict's `Last reviewed commit:` footer
/// (`commit_short_hash`, typically 7-8 chars) to the PR's current `head_sha`
/// (which may be a full 40-char SHA), closing the latent stale-review gap
/// (research §2.2).
/// True when `footer` (a short or full git hash) is a case-insensitive prefix
/// of the full `head` SHA. An empty (or whitespace-only) footer never matches.
///
/// Unlike [`sha_prefix_matches`] (bidirectional, with a 7-char floor), this is
/// the direct head-binds-footer test the verdict gate uses: `PrSummary::head_sha`
/// is the full 40-char SHA and the verdict footer is its short prefix, so a
/// one-directional `head.starts_with(footer)` is the correct, intent-revealing
/// check for the staleness gate (Gitea terraphim-ai#2275).
pub fn head_matches_footer(head: &str, footer: &str) -> bool {
    let f = footer.trim();
    !f.is_empty()
        && head
            .to_ascii_lowercase()
            .starts_with(&f.to_ascii_lowercase())
}

pub fn sha_prefix_matches(footer_short: &str, head: &str) -> bool {
    let a = footer_short.trim().to_lowercase();
    let b = head.trim().to_lowercase();
    if a.len() < 7 || b.len() < 7 {
        return false;
    }
    let (short, long) = if a.len() <= b.len() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    long.starts_with(short.as_str())
}

/// Parse an RFC3339 timestamp string into a Unix timestamp (seconds), or
/// `None` when the input is absent or unparseable.
///
/// The decoupled `reconcile_pr_gates` path historically parsed the Gitea
/// `created_at` string as an i64 directly (always yielding `None`); this
/// helper parses it correctly so the new verdict-poll status layer carries a
/// real timestamp. The legacy reconcile line is left untouched (out of scope
/// for #2116).
pub fn parse_rfc3339_to_unix(created_at: Option<&str>) -> Option<i64> {
    let raw = created_at?;
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.timestamp())
}

fn describe_parse_error(err: VerdictParseError) -> String {
    match err {
        VerdictParseError::MissingConfidence => "missing confidence score header".to_string(),
        VerdictParseError::ConfidenceOutOfRange(n) => {
            format!("confidence {n}/5 out of range (expected 1..=5)")
        }
        VerdictParseError::MissingFindings => "missing Inline Findings section".to_string(),
        VerdictParseError::MalformedFooter => {
            "malformed `Last reviewed commit:` footer".to_string()
        }
    }
}

/// Per-(project, PR) rate limiter used to cap how often the poller hits
/// Gitea for the same pull request. In-memory only; restarts reset the
/// cadence, which is acceptable given the 60-second floor.
#[derive(Debug, Default)]
pub struct PrPollRateLimiter {
    last_poll: HashMap<(String, u64), Instant>,
    min_interval: Duration,
}

impl PrPollRateLimiter {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            last_poll: HashMap::new(),
            min_interval,
        }
    }

    /// Return `true` when enough time has elapsed since the last poll for
    /// `(project, pr_number)` — and mark the slot as just-polled. Concurrent
    /// callers are serialised by `&mut self`.
    pub fn allow(&mut self, project: &str, pr_number: u64, now: Instant) -> bool {
        let key = (project.to_string(), pr_number);
        if let Some(prev) = self.last_poll.get(&key)
            && now.duration_since(*prev) < self.min_interval
        {
            return false;
        }
        self.last_poll.insert(key, now);
        true
    }
}

/// Per-project dedupe set over `(pr_number, head_sha)` so the same revision
/// of a PR never yields two auto-merge tasks across ticks.
#[derive(Debug, Default)]
pub struct AutoMergeDedupeSet {
    by_project: HashMap<String, HashSet<(u64, String)>>,
}

impl AutoMergeDedupeSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record `(pr_number, head_sha)` for `project`. Returns `true` when
    /// this was a fresh entry (caller should enqueue), `false` when it had
    /// already been recorded (caller must skip).
    pub fn record_if_new(&mut self, project: &str, pr_number: u64, head_sha: &str) -> bool {
        self.by_project
            .entry(project.to_string())
            .or_default()
            .insert((pr_number, head_sha.to_string()))
    }

    /// Return `true` when `(project, pr_number, head_sha)` has already
    /// been recorded. Used for observability (integration tests) and for
    /// the AutoMerge handler's defensive dedupe write.
    pub fn contains(&self, project: &str, pr_number: u64, head_sha: &str) -> bool {
        self.by_project
            .get(project)
            .is_some_and(|s| s.contains(&(pr_number, head_sha.to_string())))
    }

    /// Snapshot the `(pr, head_sha)` set for ONE project (Gitea
    /// terraphim-ai#2285 persistence). Empty when the project is unknown.
    pub fn snapshot_for(&self, project: &str) -> HashSet<(u64, String)> {
        self.by_project.get(project).cloned().unwrap_or_default()
    }

    /// Merge a loaded `(pr, head_sha)` set into the in-memory state for ONE
    /// project (restore-on-startup). Existing entries are preserved.
    pub fn restore_for(&mut self, project: &str, set: HashSet<(u64, String)>) {
        if set.is_empty() {
            return;
        }
        self.by_project
            .entry(project.to_string())
            .or_default()
            .extend(set);
    }
}

/// Per-(project, PR) remediation accounting (Gitea terraphim-ai#2264).
///
/// Keyed WITHOUT the head SHA so attempts accumulate across fix revisions (a
/// successful fix changes the head SHA). In-memory; resets on restart, which
/// is acceptable because the confidence-not-improving guard is the primary
/// thrash defence and this counter is a coarse backstop. The recorded
/// `last_confidence` is the latest below-threshold coordinator confidence
/// captured at dispatch time.
#[derive(Debug, Default)]
pub struct RemediationAttempts {
    by_project: HashMap<String, HashMap<u64, AttemptState>>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct AttemptState {
    count: u32,
    last_confidence: u8,
}

/// Persisted per-PR remediation attempt state (Gitea terraphim-ai#2285).
/// Public mirror of the private [`AttemptState`] so it can be serialised in
/// [`RemediationState`] without exposing the internal field layout.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PersistedAttempt {
    pub count: u32,
    pub last_confidence: u8,
}

impl RemediationAttempts {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current attempt count for `(project, pr)`; 0 if never dispatched.
    pub fn count(&self, project: &str, pr: u64) -> u32 {
        self.by_project
            .get(project)
            .and_then(|m| m.get(&pr))
            .map_or(0, |s| s.count)
    }

    /// Last recorded below-threshold confidence for `(project, pr)`, if any.
    pub fn last_confidence(&self, project: &str, pr: u64) -> Option<u8> {
        self.by_project
            .get(project)
            .and_then(|m| m.get(&pr))
            .map(|s| s.last_confidence)
    }

    /// Bump the attempt count for `(project, pr)` and store the confidence
    /// recorded at this dispatch.
    pub fn record(&mut self, project: &str, pr: u64, confidence: u8) {
        let entry = self
            .by_project
            .entry(project.to_string())
            .or_default()
            .entry(pr)
            .or_insert(AttemptState {
                count: 0,
                last_confidence: confidence,
            });
        entry.count += 1;
        entry.last_confidence = confidence;
    }

    /// Snapshot the per-PR attempt map for ONE project (Gitea
    /// terraphim-ai#2285 persistence). Empty when the project is unknown.
    pub fn snapshot_for(&self, project: &str) -> HashMap<u64, PersistedAttempt> {
        self.by_project
            .get(project)
            .map(|m| {
                m.iter()
                    .map(|(pr, s)| {
                        (
                            *pr,
                            PersistedAttempt {
                                count: s.count,
                                last_confidence: s.last_confidence,
                            },
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Merge a loaded per-PR attempt map into the in-memory state for ONE
    /// project (restore-on-startup). Loaded entries overwrite any existing
    /// entry for the same PR so the attempt count is not reset to zero.
    pub fn restore_for(&mut self, project: &str, map: HashMap<u64, PersistedAttempt>) {
        if map.is_empty() {
            return;
        }
        let entry = self.by_project.entry(project.to_string()).or_default();
        for (pr, persisted) in map {
            entry.insert(
                pr,
                AttemptState {
                    count: persisted.count,
                    last_confidence: persisted.last_confidence,
                },
            );
        }
    }
}

/// Persisted remediation dispatch + attempt state for ONE project (Gitea
/// terraphim-ai#2285). Mirrors the [`crate::mention::MentionCursor`] SQLite
/// blueprint: one JSON blob per project under `adf/remediation_state/<id>`,
/// delete/start-fresh on deserialise failure, bounded set growth. Survives a
/// restart so already-attempted `(pr, head_sha)` revisions are NOT
/// re-dispatched (the cold-start replay hole).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemediationState {
    /// `(pr_number, head_sha)` pairs already dispatched (idempotency across
    /// restarts). Bounded; capped like `MentionCursor::processed_comment_ids`.
    #[serde(default)]
    pub dispatched: HashSet<(u64, String)>,
    /// Per-PR attempt count + last below-threshold confidence, keyed WITHOUT
    /// the SHA so attempts accumulate across fix revisions.
    #[serde(default)]
    pub attempts: HashMap<u64, PersistedAttempt>,
}

impl RemediationState {
    /// Maximum number of `(pr, head_sha)` entries retained in `dispatched`
    /// before the set is halved (mirror of the MentionCursor 10_000 cap).
    const DISPATCHED_CAP: usize = 10_000;

    /// Get the SQLite operator for persistent storage (None if unavailable).
    async fn sqlite_op() -> Option<opendal::Operator> {
        let storage = terraphim_persistence::DeviceStorage::instance()
            .await
            .ok()?;
        let (op, _) = storage.ops.get("sqlite")?;
        Some(op.clone())
    }

    /// Persistence key for a project's remediation state.
    fn state_key(project_id: &str) -> String {
        format!("adf/remediation_state/{project_id}")
    }

    /// Load the persisted state for `project_id`, or a default empty state.
    /// On deserialise failure the corrupt blob is deleted and an empty state
    /// returned (never panics; exact MentionCursor precedent).
    pub async fn load(project_id: &str) -> Self {
        let key = Self::state_key(project_id);
        if let Some(op) = Self::sqlite_op().await {
            match op.read(&key).await {
                Ok(bs) => match serde_json::from_slice::<Self>(&bs.to_vec()) {
                    Ok(state) => {
                        tracing::info!(
                            project = project_id,
                            dispatched = state.dispatched.len(),
                            attempts = state.attempts.len(),
                            "loaded RemediationState from persistence"
                        );
                        return state;
                    }
                    Err(e) => {
                        tracing::warn!(
                            project = project_id,
                            ?e,
                            "failed to deserialise RemediationState; deleting and starting fresh"
                        );
                        let _ = op.delete(&key).await;
                    }
                },
                Err(_) => {
                    tracing::info!(
                        project = project_id,
                        "no persisted RemediationState found, starting fresh"
                    );
                }
            }
        } else {
            tracing::warn!(
                project = project_id,
                "DeviceStorage sqlite not available; remediation state not persisted"
            );
        }
        Self::default()
    }

    /// Save the state under the project key. Logged-but-non-fatal on error.
    pub async fn save(&self, project_id: &str) {
        let key = Self::state_key(project_id);
        if let Some(op) = Self::sqlite_op().await {
            match serde_json::to_string(self) {
                Ok(json) => {
                    if let Err(e) = op.write(&key, json).await {
                        tracing::warn!(project = project_id, ?e, "failed to save RemediationState");
                    } else {
                        tracing::debug!(
                            project = project_id,
                            dispatched = self.dispatched.len(),
                            attempts = self.attempts.len(),
                            "saved RemediationState"
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        project = project_id,
                        ?e,
                        "failed to serialise RemediationState"
                    );
                }
            }
        } else {
            tracing::warn!(
                project = project_id,
                "DeviceStorage sqlite not available; remediation state not persisted"
            );
        }
    }

    /// Bound `dispatched` growth by dropping half the entries when it exceeds
    /// the cap (mirror of `MentionCursor::mark_processed`).
    pub fn cap(&mut self) {
        if self.dispatched.len() > Self::DISPATCHED_CAP {
            let to_remove: Vec<(u64, String)> = self
                .dispatched
                .iter()
                .take(Self::DISPATCHED_CAP / 2)
                .cloned()
                .collect();
            for k in to_remove {
                self.dispatched.remove(&k);
            }
        }
    }
}

/// TTL-based dedupe cache for auto-merge failure issues.
///
/// Prevents the creation of duplicate `[ADF] Auto-merge failed` issues when
/// the same PR fails multiple times within a short window (e.g. protected
/// branch blocking every tick). Each entry expires after `ttl` so that a
/// genuine new failure after a long gap can still be tracked.
#[derive(Debug)]
pub struct AutoMergeFailureDedupe {
    /// `(project, pr_number, head_sha)` -> `Instant` when the failure issue
    /// was created.
    entries: HashMap<(String, u64, String), Instant>,
    /// How long an entry stays valid.
    ttl: Duration,
}

impl AutoMergeFailureDedupe {
    /// Create a new cache with the given TTL.
    pub fn new(ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            ttl,
        }
    }

    /// Check whether a failure issue has already been created for this
    /// `(project, pr_number, head_sha)` within the TTL window.
    ///
    /// Also purges expired entries as a side effect.
    pub fn is_recent(&mut self, project: &str, pr_number: u64, head_sha: &str) -> bool {
        self.purge_expired();
        let key = (project.to_string(), pr_number, head_sha.to_string());
        self.entries.contains_key(&key)
    }

    /// Record that a failure issue was just created for this PR.
    pub fn record(&mut self, project: &str, pr_number: u64, head_sha: &str) {
        let key = (project.to_string(), pr_number, head_sha.to_string());
        self.entries.insert(key, Instant::now());
    }

    /// Remove entries older than `self.ttl`.
    fn purge_expired(&mut self) {
        let now = Instant::now();
        self.entries
            .retain(|_, created| now.duration_since(*created) < self.ttl);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comment(id: u64, user: &str, body: &str, updated_at: &str) -> PrComment {
        PrComment {
            id,
            user_login: user.to_string(),
            body: body.to_string(),
            updated_at: updated_at.to_string(),
        }
    }

    fn pr(number: u64, author: &str, head: &str, diff_loc: u32) -> PrSummary {
        PrSummary {
            number,
            author_login: author.to_string(),
            head_sha: head.to_string(),
            base_ref: "main".to_string(),
            diff_loc,
        }
    }

    #[test]
    fn is_pr_reviewer_comment_matches_login() {
        let c = comment(1, PR_REVIEWER_LOGIN, "hello", "2026-01-01T00:00:00Z");
        assert!(is_pr_reviewer_comment(&c));
    }

    #[test]
    fn is_pr_reviewer_comment_matches_footer_fallback() {
        let c = comment(
            1,
            "random-user",
            "body\n<sub>Last reviewed commit: abc123</sub>",
            "2026-01-01T00:00:00Z",
        );
        assert!(is_pr_reviewer_comment(&c));
    }

    #[test]
    fn is_pr_reviewer_comment_rejects_security_checklist() {
        let c = comment(
            1,
            "random-user",
            "security_checklist Summary\n<sub>Last reviewed commit: abc123</sub>",
            "2026-01-01T00:00:00Z",
        );
        assert!(!is_pr_reviewer_comment(&c));
    }

    #[test]
    fn is_pr_reviewer_comment_rejects_security_audit() {
        let c = comment(
            1,
            "random-user",
            "Security Audit Summary\n<sub>Last reviewed commit: abc123</sub>",
            "2026-01-01T00:00:00Z",
        );
        assert!(!is_pr_reviewer_comment(&c));
    }

    #[test]
    fn is_pr_reviewer_comment_rejects_requirements_traceability() {
        let c = comment(
            1,
            "random-user",
            "Requirements Traceability Summary\n<sub>Last reviewed commit: abc123</sub>",
            "2026-01-01T00:00:00Z",
        );
        assert!(!is_pr_reviewer_comment(&c));
    }

    #[test]
    fn is_pr_reviewer_comment_rejects_quality_gate_report() {
        let c = comment(
            1,
            "random-user",
            "Quality Gate Report\n<sub>Last reviewed commit: abc123</sub>",
            "2026-01-01T00:00:00Z",
        );
        assert!(!is_pr_reviewer_comment(&c));
    }

    #[test]
    fn pr_reviewer_login_overrides_non_reviewer_heading() {
        let c = comment(
            1,
            PR_REVIEWER_LOGIN,
            "security_checklist Summary\n<sub>Last reviewed commit: abc123</sub>",
            "2026-01-01T00:00:00Z",
        );
        assert!(is_pr_reviewer_comment(&c));
    }

    #[test]
    fn is_pr_reviewer_comment_rejects_gate_failure_envelope() {
        let c = comment(
            1,
            PR_REVIEWER_LOGIN,
            "ADF PR gate failed closed.\n\nReason: timeout\n\n<!-- adf:gate-result\n{}\n-->",
            "2026-01-01T00:00:00Z",
        );
        assert!(!is_pr_reviewer_comment(&c));
    }

    #[test]
    fn evaluate_verdict_accepts_canonical_gate_result_comment() {
        let head = "476188e8dcccc958176dfc31cbd6ad12d3cf07c5";
        let p = pr(2376, "root", head, 100);
        let body = "Structural review summary.\n\n<!-- adf:gate-result\n{\n  \"schema_version\": 1,\n  \"agent\": \"pr-reviewer\",\n  \"context\": \"adf/pr-reviewer\",\n  \"pr_number\": 2376,\n  \"head_sha\": \"476188e\",\n  \"status\": \"concerns\",\n  \"confidence\": 4,\n  \"blocking_findings\": 0,\n  \"summary\": \"pass with concerns\"\n}\n-->"
            .to_string();
        let c = comment(9, PR_REVIEWER_LOGIN, &body, "2026-01-02T00:00:00Z");
        let out = evaluate_pr_verdict(&p, &[c], &[], &AutoMergeCriteria::default(), &[]);
        assert!(
            matches!(out, EvaluationOutcome::Remediate { .. }),
            "confidence 4/5 below default threshold 5 should remediate, got {out:?}"
        );
    }

    #[test]
    fn latest_reviewer_comment_picks_max_updated_at() {
        let comments = vec![
            comment(1, PR_REVIEWER_LOGIN, "first", "2026-01-01T00:00:00Z"),
            comment(2, PR_REVIEWER_LOGIN, "second", "2026-01-02T00:00:00Z"),
            comment(3, "human", "noise", "2026-01-03T00:00:00Z"),
        ];
        let latest = latest_reviewer_comment(&comments).unwrap();
        assert_eq!(latest.id, 2);
    }

    #[test]
    fn evaluate_verdict_returns_no_reviewer_comment_when_empty() {
        let p = pr(1, "claude-code", "abc", 10);
        let out = evaluate_pr_verdict(&p, &[], &[], &AutoMergeCriteria::default(), &[]);
        assert_eq!(out, EvaluationOutcome::NoReviewerComment);
    }

    #[test]
    fn evaluate_verdict_returns_parse_error_on_malformed_body() {
        let p = pr(1, "claude-code", "abc", 10);
        let c = comment(7, PR_REVIEWER_LOGIN, "garbage", "2026-01-01T00:00:00Z");
        let out = evaluate_pr_verdict(&p, &[c], &[], &AutoMergeCriteria::default(), &[]);
        assert!(matches!(out, EvaluationOutcome::ParseError { .. }));
    }

    #[test]
    fn evaluate_pr_verdict_status_layer_blocks_before_parse() {
        // A required context with no posted status must block (HumanReviewNeeded)
        // even when there are NO comments at all -- the status layer is checked
        // before the structural layer, so it pre-empts NoReviewerComment.
        let p = pr(1, "claude-code", "2ef451d8aabbcc", 10);
        let required = vec!["adf/test".to_string()];
        let out = evaluate_pr_verdict(&p, &[], &[], &AutoMergeCriteria::default(), &required);
        match out {
            EvaluationOutcome::HumanReviewNeeded {
                reason,
                blocker_kind,
            } => {
                assert_eq!(blocker_kind, AutoMergeBlockerKind::StatusMissing);
                assert!(reason.contains("adf/test"), "reason was: {reason}");
                assert!(reason.contains("not posted"), "reason was: {reason}");
            }
            other => panic!("expected HumanReviewNeeded, got {other:?}"),
        }
    }

    #[test]
    fn sha_prefix_matches_short_is_prefix_of_long() {
        assert!(sha_prefix_matches(
            "2ef451d8",
            "2ef451d8aabbccddeeff00112233445566778899"
        ));
    }

    #[test]
    fn sha_prefix_matches_long_is_anchor_for_short() {
        // Either argument order works: the shorter is matched against the longer.
        assert!(sha_prefix_matches(
            "2ef451d8aabbccddeeff00112233445566778899",
            "2ef451d8"
        ));
    }

    #[test]
    fn sha_prefix_matches_equal_short_shas() {
        assert!(sha_prefix_matches("2ef451d8", "2ef451d8"));
    }

    #[test]
    fn sha_prefix_matches_case_insensitive() {
        assert!(sha_prefix_matches("2EF451D8", "2ef451d8aabbcc"));
    }

    #[test]
    fn sha_prefix_matches_rejects_mismatch() {
        assert!(!sha_prefix_matches("2ef451d8", "62672e38aabbcc"));
    }

    #[test]
    fn sha_prefix_matches_rejects_too_short() {
        assert!(!sha_prefix_matches("2ef451", "2ef451d8aabbcc"));
        assert!(!sha_prefix_matches("2ef451d8", "2ef451"));
    }

    #[test]
    fn sha_prefix_matches_rejects_empty() {
        assert!(!sha_prefix_matches("", "2ef451d8aabbcc"));
        assert!(!sha_prefix_matches("2ef451d8", ""));
    }

    #[test]
    fn head_matches_footer_prefix_match() {
        assert!(head_matches_footer(
            "abc123def4567890aabbccddeeff00112233445566",
            "abc123"
        ));
    }

    #[test]
    fn head_matches_footer_case_insensitive() {
        assert!(head_matches_footer(
            "ABC123def4567890aabbccddeeff00112233445566",
            "abc123"
        ));
    }

    #[test]
    fn head_matches_footer_empty_footer_never_matches() {
        assert!(!head_matches_footer("abc123def4567890", ""));
        // whitespace-only footer is also treated as empty.
        assert!(!head_matches_footer("abc123def4567890", "   "));
    }

    #[test]
    fn head_matches_footer_rejects_mismatch() {
        assert!(!head_matches_footer("abc123def4567890", "def999"));
    }

    #[test]
    fn parse_rfc3339_to_unix_parses_valid() {
        // 2026-03-31T12:00:00Z
        assert_eq!(
            parse_rfc3339_to_unix(Some("2026-03-31T12:00:00Z")),
            Some(1_774_958_400)
        );
    }

    #[test]
    fn parse_rfc3339_to_unix_handles_offset() {
        // Same instant expressed with a +02:00 offset must equal 14:00 +02:00.
        assert_eq!(
            parse_rfc3339_to_unix(Some("2026-03-31T14:00:00+02:00")),
            Some(1_774_958_400)
        );
    }

    #[test]
    fn parse_rfc3339_to_unix_none_and_garbage() {
        assert_eq!(parse_rfc3339_to_unix(None), None);
        assert_eq!(parse_rfc3339_to_unix(Some("not-a-timestamp")), None);
    }

    #[test]
    fn rate_limiter_blocks_inside_window() {
        let mut rl = PrPollRateLimiter::new(Duration::from_secs(60));
        let now = Instant::now();
        assert!(rl.allow("p", 1, now));
        assert!(!rl.allow("p", 1, now + Duration::from_secs(30)));
        assert!(rl.allow("p", 1, now + Duration::from_secs(61)));
    }

    #[test]
    fn rate_limiter_scopes_by_project_and_pr() {
        let mut rl = PrPollRateLimiter::new(Duration::from_secs(60));
        let now = Instant::now();
        assert!(rl.allow("a", 1, now));
        assert!(rl.allow("a", 2, now));
        assert!(rl.allow("b", 1, now));
    }

    #[test]
    fn dedupe_records_new_and_rejects_duplicates() {
        let mut set = AutoMergeDedupeSet::new();
        assert!(set.record_if_new("p", 1, "sha"));
        assert!(!set.record_if_new("p", 1, "sha"));
        assert!(set.record_if_new("p", 1, "sha2"));
        assert!(set.record_if_new("q", 1, "sha"));
    }

    #[test]
    fn failure_dedupe_blocks_duplicate_within_ttl() {
        let mut cache = AutoMergeFailureDedupe::new(Duration::from_secs(300));
        assert!(!cache.is_recent("p", 1, "sha"));
        cache.record("p", 1, "sha");
        assert!(cache.is_recent("p", 1, "sha"));
        // Different SHA or PR is allowed.
        assert!(!cache.is_recent("p", 1, "sha2"));
        assert!(!cache.is_recent("p", 2, "sha"));
        assert!(!cache.is_recent("q", 1, "sha"));
    }

    #[test]
    fn failure_dedupe_allows_recreate_after_ttl() {
        let mut cache = AutoMergeFailureDedupe::new(Duration::from_millis(50));
        cache.record("p", 1, "sha");
        assert!(cache.is_recent("p", 1, "sha"));
        std::thread::sleep(Duration::from_millis(60));
        assert!(!cache.is_recent("p", 1, "sha"));
    }

    // ===================================================================
    // #2264: CONDITIONAL classification + RemediationAttempts
    // ===================================================================

    /// A structural verdict body whose confidence is `conf`/5 with the given
    /// number of P0/P1 findings and a footer SHA that prefix-matches
    /// `2ef451d8...`. Acceptance criteria are all checked so only confidence
    /// gates the outcome.
    fn verdict_body(conf: u8, p0: usize, p1: usize) -> String {
        let mut s = format!("<h3>Confidence Score: {conf}/5</h3>\n<h3>Inline Findings</h3>\n");
        for i in 0..p0 {
            s.push_str(&format!("**P0 finding {i} in src/x.rs, line 1**: detail\n"));
        }
        for i in 0..p1 {
            s.push_str(&format!("**P1 finding {i} in src/x.rs, line 2**: detail\n"));
        }
        s.push_str("<sub>Last reviewed commit: 2ef451d8 | Reviews (1)</sub>");
        s
    }

    #[test]
    fn evaluate_verdict_conditional_below_threshold_no_p0_remediates() {
        let p = pr(1, "claude-code", "2ef451d8aabbcc", 42);
        let body = verdict_body(3, 0, 1);
        let c = comment(1, PR_REVIEWER_LOGIN, &body, "2026-01-02T00:00:00Z");
        let out = evaluate_pr_verdict(&p, &[c], &[], &AutoMergeCriteria::default(), &[]);
        match out {
            EvaluationOutcome::Remediate {
                head_sha,
                confidence,
                verdict_excerpt,
                ..
            } => {
                assert_eq!(head_sha, "2ef451d8aabbcc");
                assert_eq!(confidence, 3);
                assert!(
                    verdict_excerpt.contains("Inline Findings"),
                    "excerpt must carry the verbatim findings section: {verdict_excerpt}"
                );
                assert!(verdict_excerpt.contains("**P1 finding 0"));
            }
            other => panic!("expected Remediate, got {other:?}"),
        }
    }

    #[test]
    fn evaluate_verdict_p0_present_below_threshold_is_human_review() {
        // P0 present must NEVER remediate, even below threshold.
        let p = pr(2, "claude-code", "2ef451d8aabbcc", 42);
        let body = verdict_body(2, 1, 0);
        let c = comment(2, PR_REVIEWER_LOGIN, &body, "2026-01-02T00:00:00Z");
        let out = evaluate_pr_verdict(&p, &[c], &[], &AutoMergeCriteria::default(), &[]);
        assert!(
            matches!(out, EvaluationOutcome::HumanReviewNeeded { .. }),
            "P0-bearing verdict must escalate, not remediate: {out:?}"
        );
    }

    #[test]
    fn evaluate_verdict_at_threshold_still_merges_when_clean() {
        // A 5/5 clean verdict (no findings, criteria met) at the default
        // threshold still merges -- the CONDITIONAL branch never fires.
        let p = pr(3, "claude-code", "2ef451d8aabbcc", 42);
        let body = verdict_body(5, 0, 0);
        let c = comment(3, PR_REVIEWER_LOGIN, &body, "2026-01-02T00:00:00Z");
        let out = evaluate_pr_verdict(&p, &[c], &[], &AutoMergeCriteria::default(), &[]);
        assert!(
            matches!(out, EvaluationOutcome::Merge { .. }),
            "got {out:?}"
        );
    }

    #[test]
    fn evaluate_verdict_diff_over_cap_below_threshold_is_human_review() {
        // Diff over cap is a separate gate; but because confidence is checked
        // FIRST and is below threshold here, the reason is the confidence
        // reason and p0_count == 0, so this DOES remediate. To isolate the
        // diff-cap regression we use a 5/5 verdict with an over-cap diff: the
        // confidence gate passes, the diff gate fails -> HumanReviewNeeded
        // (never Remediate, because confidence is not below threshold).
        let p = pr(4, "claude-code", "2ef451d8aabbcc", 15_000);
        let body = verdict_body(5, 0, 0);
        let c = comment(4, PR_REVIEWER_LOGIN, &body, "2026-01-02T00:00:00Z");
        let criteria = AutoMergeCriteria {
            max_diff_loc: 10_000,
            ..AutoMergeCriteria::default()
        };
        let out = evaluate_pr_verdict(&p, &[c], &[], &criteria, &[]);
        match out {
            EvaluationOutcome::HumanReviewNeeded {
                reason,
                blocker_kind,
            } => {
                assert_eq!(blocker_kind, AutoMergeBlockerKind::PolicyDiffCap);
                assert!(reason.contains("diff size"), "got {reason}");
            }
            other => panic!("expected HumanReviewNeeded (diff cap), got {other:?}"),
        }
    }

    #[test]
    fn evaluate_verdict_non_agent_author_below_threshold_remediates_only_on_confidence() {
        // A human-authored PR with a below-threshold confidence: confidence is
        // checked FIRST, so the failing reason is confidence and p0 == 0 -->
        // this remediates (the author gate is downstream of confidence). This
        // pins that the CONDITIONAL rule keys on confidence + p0, matching the
        // evaluate() gate ordering. The author gate still blocks any eventual
        // merge after remediation because confidence must first clear.
        let p = pr(5, "alice-human", "2ef451d8aabbcc", 42);
        let body = verdict_body(3, 0, 1);
        let c = comment(5, PR_REVIEWER_LOGIN, &body, "2026-01-02T00:00:00Z");
        let out = evaluate_pr_verdict(&p, &[c], &[], &AutoMergeCriteria::default(), &[]);
        assert!(
            matches!(out, EvaluationOutcome::Remediate { .. }),
            "got {out:?}"
        );

        // Same human author but a 5/5 clean verdict: confidence passes, the
        // author gate fails -> HumanReviewNeeded (never Remediate).
        let body_clean = verdict_body(5, 0, 0);
        let c2 = comment(6, PR_REVIEWER_LOGIN, &body_clean, "2026-01-02T00:00:00Z");
        let out2 = evaluate_pr_verdict(&p, &[c2], &[], &AutoMergeCriteria::default(), &[]);
        match out2 {
            EvaluationOutcome::HumanReviewNeeded {
                reason,
                blocker_kind,
            } => {
                assert_eq!(blocker_kind, AutoMergeBlockerKind::PolicyAuthor);
                assert!(reason.contains("not a recognised agent"), "got {reason}");
            }
            other => panic!("expected HumanReviewNeeded (author), got {other:?}"),
        }
    }

    #[test]
    fn evaluate_verdict_failed_status_below_threshold_is_human_review() {
        use crate::pr_gate::{CommitStatusState, CommitStatusSummary};
        // Status gate is FIRST in evaluate_pr_verdict; a failed required
        // status blocks before any structural classification, so even a
        // would-be-CONDITIONAL verdict stays HumanReviewNeeded.
        let p = pr(7, "claude-code", "2ef451d8aabbcc", 42);
        let body = verdict_body(3, 0, 1);
        let c = comment(7, PR_REVIEWER_LOGIN, &body, "2026-01-02T00:00:00Z");
        let statuses = vec![CommitStatusSummary {
            context: "adf/test".to_string(),
            state: CommitStatusState::Failure,
            created_at_unix: None,
        }];
        let required = vec!["adf/test".to_string()];
        let out = evaluate_pr_verdict(
            &p,
            &[c],
            &statuses,
            &AutoMergeCriteria::default(),
            &required,
        );
        match out {
            EvaluationOutcome::HumanReviewNeeded {
                reason,
                blocker_kind,
            } => {
                assert_eq!(blocker_kind, AutoMergeBlockerKind::StatusFailed);
                assert!(reason.contains("failed"), "got {reason}");
            }
            other => panic!("expected HumanReviewNeeded (status), got {other:?}"),
        }
    }

    #[test]
    fn evaluate_verdict_stale_sha_below_threshold_is_stale_review() {
        // The structural SHA-bind fires before the CONDITIONAL classification:
        // a verdict reviewed against a different head is stale -> StaleReview
        // (Gitea terraphim-ai#2275). Must NOT fall through to Remediate even
        // though confidence is below threshold and there are no P0 findings.
        let p = pr(8, "claude-code", "deadbeef99aa11", 42);
        let body = verdict_body(3, 0, 1); // footer SHA is 2ef451d8, head is deadbeef...
        let c = comment(8, PR_REVIEWER_LOGIN, &body, "2026-01-02T00:00:00Z");
        let out = evaluate_pr_verdict(&p, &[c], &[], &AutoMergeCriteria::default(), &[]);
        match out {
            EvaluationOutcome::StaleReview { reviewed, head } => {
                assert_eq!(reviewed, "2ef451d8");
                assert_eq!(head, "deadbeef99aa11");
            }
            other => panic!("expected StaleReview, got {other:?}"),
        }
    }

    #[test]
    fn findings_excerpt_slices_inline_findings_section() {
        let body = "<h3>Summary</h3>\nblah\n<h3>Inline Findings</h3>\n**P1 thing**: detail\n<sub>Last reviewed commit: abc</sub>";
        let ex = findings_excerpt(body);
        assert!(ex.starts_with("<h3>Inline Findings</h3>"), "got: {ex}");
        assert!(ex.contains("**P1 thing**"));
        assert!(!ex.contains("<h3>Summary</h3>"));
    }

    #[test]
    fn findings_excerpt_falls_back_to_whole_body_without_heading() {
        let body = "no headings here, just text";
        assert_eq!(findings_excerpt(body), body);
    }

    #[test]
    fn findings_excerpt_caps_long_body_on_char_boundary() {
        let body = "x".repeat(VERDICT_EXCERPT_CAP + 100);
        let ex = findings_excerpt(&body);
        assert_eq!(ex.len(), VERDICT_EXCERPT_CAP);
    }

    #[test]
    fn remediation_attempts_count_starts_zero() {
        let a = RemediationAttempts::new();
        assert_eq!(a.count("p", 1), 0);
        assert_eq!(a.last_confidence("p", 1), None);
    }

    #[test]
    fn remediation_attempts_record_bumps_and_stores_confidence() {
        let mut a = RemediationAttempts::new();
        a.record("p", 1, 3);
        assert_eq!(a.count("p", 1), 1);
        assert_eq!(a.last_confidence("p", 1), Some(3));
        a.record("p", 1, 4);
        assert_eq!(a.count("p", 1), 2);
        assert_eq!(a.last_confidence("p", 1), Some(4));
        // Scoping by project and pr.
        assert_eq!(a.count("p", 2), 0);
        assert_eq!(a.count("q", 1), 0);
    }
}
