//! Integration tests for ROC v1 Step G — AutoMerge handler execution.
//!
//! Drives [`AgentOrchestrator::handle_auto_merge_for_project`] against an
//! in-memory [`AutoMergeExecutor`] that records every call. No mocks, no
//! network, no Gitea — the test impl is a plain struct backed by `Mutex`
//! so the handler can observe state mutations across async calls.
//!
//! Asserts four behaviours:
//!
//! 1. Merge success enqueues a [`DispatchTask::PostMergeTestGate`] carrying
//!    the merge commit SHA + PR title, and records the revision in the
//!    dedupe set so late polls never re-enqueue.
//! 2. A HEAD SHA mismatch between the dispatch payload and the live PR
//!    causes the handler to skip the merge entirely (stale decision).
//! 3. A merge failure (conflict, API error) opens an `[ADF]` tracking
//!    issue on the project repo and does **not** enqueue a post-merge gate.
//! 4. A successful merge leaves the dedupe set marked — documented via
//!    [`AgentOrchestrator::auto_merge_enqueued`].
//!
//! See `cto-executive-system/plans/adf-rate-of-change-design.md` §Step G
//! and Gitea issue `terraphim/adf-fleet#35`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use terraphim_orchestrator::config::PrDispatchConfig;
use terraphim_orchestrator::pr_gate::{CommitStatusState, CommitStatusSummary};
use terraphim_orchestrator::pr_poller::{
    AutoMergeExecutor, MergeOutcome, PrComment, PrMergeState, PrSummary, PrTracker,
};
use terraphim_orchestrator::{
    AgentOrchestrator, CompoundReviewConfig, DispatchTask, NightwatchConfig, OrchestratorConfig,
};

const PROJECT: &str = "alpha";

fn minimal_config(working_dir: PathBuf) -> OrchestratorConfig {
    let worktree_root = working_dir.join(".worktrees");
    OrchestratorConfig {
        project_sources: Vec::new(),
        working_dir,
        nightwatch: NightwatchConfig::default(),
        compound_review: CompoundReviewConfig {
            cli_tool: None,
            provider: None,
            model: None,
            schedule: "0 2 * * *".to_string(),
            max_duration_secs: 60,
            repo_path: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."),
            create_prs: false,
            worktree_root,
            base_branch: "main".to_string(),
            max_concurrent_agents: 1,
            ..Default::default()
        },
        workflow: None,
        agents: vec![],
        restart_cooldown_secs: 60,
        max_restart_count: 10,
        restart_budget_window_secs: 43_200,
        disk_usage_threshold: 100,
        tick_interval_secs: 30,
        handoff_buffer_ttl_secs: None,
        persona_data_dir: None,
        skill_data_dir: None,
        flows: vec![],
        flow_state_dir: None,
        gitea: None,
        mentions: None,
        webhook: None,
        role_config_path: None,
        routing: None,
        #[cfg(feature = "quickwit")]
        quickwit: None,
        projects: vec![],
        include: vec![],
        providers: vec![],
        provider_budget_state_file: None,
        pause_dir: None,
        project_circuit_breaker_threshold: 3,
        fleet_escalation_owner: None,
        fleet_escalation_repo: None,
        post_merge_gate: None,
        auto_merge: None,
        learning: terraphim_orchestrator::LearningConfig::default(),
        evolution: terraphim_orchestrator::EvolutionConfig::default(),
        pr_dispatch: None,
        pr_dispatch_per_project: Default::default(),
        gitea_skill_repo: None,
        direct_dispatch: None,
        gate_reconcile_interval_ticks: 20,
    }
}

/// Recorded `merge_pr` call.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MergeCall {
    pr_number: u64,
}

/// Recorded `open_failure_issue` call.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FailureIssueCall {
    title: String,
    body: String,
    labels: Vec<String>,
}

/// Configurable `merge_pr` outcome: either succeed with a specific merge
/// commit sha/title, or fail with an error message.
#[derive(Debug, Clone)]
enum MergeReply {
    Ok {
        merge_commit_sha: String,
        title: String,
    },
    Err(String),
}

/// In-memory [`AutoMergeExecutor`] that records every call and replays
/// programmable outcomes. No mock framework involved — just a struct with
/// mutex-guarded state.
struct RecordingExecutor {
    open_prs: Vec<PrSummary>,
    merge_replies: Mutex<Vec<MergeReply>>,
    merge_state_replies: Mutex<Vec<PrMergeState>>,
    merge_calls: Mutex<Vec<MergeCall>>,
    merge_state_calls: Mutex<Vec<u64>>,
    failure_issue_calls: Mutex<Vec<FailureIssueCall>>,
    next_issue_number: Mutex<u64>,
    /// Statuses returned by `list_head_commit_statuses` for any head SHA
    /// (the #2174 merge-time re-check reads these).
    head_statuses: Vec<CommitStatusSummary>,
}

impl RecordingExecutor {
    fn new(open_prs: Vec<PrSummary>, merge_reply: MergeReply) -> Self {
        Self::with_merge_replies(open_prs, vec![merge_reply])
    }

    fn with_merge_replies(open_prs: Vec<PrSummary>, merge_replies: Vec<MergeReply>) -> Self {
        Self {
            open_prs,
            merge_replies: Mutex::new(merge_replies),
            merge_state_replies: Mutex::new(vec![PrMergeState {
                mergeable: true,
                mergeable_state: "mergeable".to_string(),
            }]),
            merge_calls: Mutex::new(Vec::new()),
            merge_state_calls: Mutex::new(Vec::new()),
            failure_issue_calls: Mutex::new(Vec::new()),
            next_issue_number: Mutex::new(1001),
            head_statuses: Vec::new(),
        }
    }

    fn with_merge_state_sequence(mut self, states: Vec<PrMergeState>) -> Self {
        self.merge_state_replies = Mutex::new(states);
        self
    }

    /// Attach the commit statuses the #2174 merge-time re-check will see.
    fn with_head_statuses(mut self, statuses: &[(&str, CommitStatusState)]) -> Self {
        self.head_statuses = statuses
            .iter()
            .map(|(c, s)| CommitStatusSummary {
                context: c.to_string(),
                state: *s,
                created_at_unix: None,
            })
            .collect();
        self
    }

    fn merge_calls(&self) -> Vec<MergeCall> {
        self.merge_calls.lock().unwrap().clone()
    }

    fn failure_issues(&self) -> Vec<FailureIssueCall> {
        self.failure_issue_calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl PrTracker for RecordingExecutor {
    async fn list_open_prs(&self) -> Result<Vec<PrSummary>, String> {
        Ok(self.open_prs.clone())
    }

    async fn fetch_pr_comments(&self, _pr_number: u64) -> Result<Vec<PrComment>, String> {
        Ok(vec![])
    }

    async fn list_head_commit_statuses(
        &self,
        _pr_number: u64,
        _head_sha: &str,
    ) -> Result<Vec<CommitStatusSummary>, String> {
        Ok(self.head_statuses.clone())
    }
}

#[async_trait]
impl AutoMergeExecutor for RecordingExecutor {
    async fn merge_pr(&self, pr_number: u64) -> Result<MergeOutcome, String> {
        self.merge_calls
            .lock()
            .unwrap()
            .push(MergeCall { pr_number });
        let mut replies = self.merge_replies.lock().unwrap();
        let reply = if replies.len() > 1 {
            replies.remove(0)
        } else {
            replies
                .first()
                .cloned()
                .expect("merge_replies must not be empty")
        };
        match reply {
            MergeReply::Ok {
                merge_commit_sha,
                title,
            } => Ok(MergeOutcome {
                pr_number,
                merge_commit_sha,
                title,
            }),
            MergeReply::Err(msg) => Err(msg),
        }
    }

    async fn get_pr_merge_state(&self, pr_number: u64) -> Result<PrMergeState, String> {
        self.merge_state_calls.lock().unwrap().push(pr_number);
        let mut states = self.merge_state_replies.lock().unwrap();
        if states.len() > 1 {
            Ok(states.remove(0))
        } else {
            Ok(states
                .first()
                .cloned()
                .expect("merge_state_replies must not be empty"))
        }
    }

    async fn open_failure_issue(
        &self,
        title: &str,
        body: &str,
        labels: &[&str],
    ) -> Result<u64, String> {
        self.failure_issue_calls
            .lock()
            .unwrap()
            .push(FailureIssueCall {
                title: title.to_string(),
                body: body.to_string(),
                labels: labels.iter().map(|l| l.to_string()).collect(),
            });
        let mut n = self.next_issue_number.lock().unwrap();
        let issued = *n;
        *n += 1;
        Ok(issued)
    }
}

fn pr(number: u64, head: &str, diff_loc: u32) -> PrSummary {
    PrSummary {
        number,
        author_login: "claude-code".to_string(),
        head_sha: head.to_string(),
        base_ref: "main".to_string(),
        diff_loc,
    }
}

fn auto_merge_task(pr_number: u64, project: &str, head: &str) -> DispatchTask {
    DispatchTask::AutoMerge {
        pr_number,
        project: project.to_string(),
        head_sha: head.to_string(),
    }
}

fn post_merge_depth(orch: &AgentOrchestrator) -> u64 {
    orch.dispatcher()
        .stats()
        .by_source
        .get("post_merge_gate")
        .copied()
        .unwrap_or(0)
}

fn auto_merge_depth(orch: &AgentOrchestrator) -> u64 {
    orch.dispatcher()
        .stats()
        .by_source
        .get("auto_merge")
        .copied()
        .unwrap_or(0)
}

// -------- Test 1: merge success enqueues PostMergeTestGate --------

#[tokio::test]
async fn auto_merge_success_enqueues_post_merge_gate() {
    let mut orch =
        AgentOrchestrator::new(minimal_config(tempfile::tempdir().unwrap().keep())).unwrap();

    let executor = RecordingExecutor::new(
        vec![pr(101, "2ef451d8", 42)],
        MergeReply::Ok {
            merge_commit_sha: "merge-sha-abc".to_string(),
            title: "feat(foo): green change".to_string(),
        },
    );

    orch.handle_auto_merge_for_project(auto_merge_task(101, PROJECT, "2ef451d8"), &executor)
        .await
        .expect("handler succeeded");

    // Merge actually happened.
    assert_eq!(
        executor.merge_calls(),
        vec![MergeCall { pr_number: 101 }],
        "handler must have invoked merge_pr exactly once on success"
    );

    // No [ADF] issues opened on success.
    assert!(
        executor.failure_issues().is_empty(),
        "no failure issue must be opened on merge success"
    );

    // Exactly one PostMergeTestGate enqueued, carrying the merge sha + title.
    assert_eq!(
        post_merge_depth(&orch),
        1,
        "successful merge must enqueue one PostMergeTestGate"
    );
    match orch.dispatcher().peek().cloned() {
        Some(DispatchTask::PostMergeTestGate {
            pr_number,
            project,
            merge_sha,
            title,
        }) => {
            assert_eq!(pr_number, 101);
            assert_eq!(project, PROJECT);
            assert_eq!(merge_sha, "merge-sha-abc");
            assert_eq!(title, "feat(foo): green change");
        }
        other => panic!("expected DispatchTask::PostMergeTestGate, got {:?}", other),
    }
}

// -------- Test 2: HEAD SHA changed -> skip merge (stale decision) --------

#[tokio::test]
async fn auto_merge_skipped_when_head_sha_changed() {
    let mut orch =
        AgentOrchestrator::new(minimal_config(tempfile::tempdir().unwrap().keep())).unwrap();

    // Live PR has a DIFFERENT head sha from the dispatch payload.
    let executor = RecordingExecutor::new(
        vec![pr(202, "live-sha-xyz", 42)],
        MergeReply::Ok {
            merge_commit_sha: "should-not-happen".to_string(),
            title: "n/a".to_string(),
        },
    );

    orch.handle_auto_merge_for_project(auto_merge_task(202, PROJECT, "stale-sha-abc"), &executor)
        .await
        .expect("handler returns Ok(()) on skip");

    // The merge API must NEVER be called when the head sha has moved.
    assert!(
        executor.merge_calls().is_empty(),
        "stale head sha must prevent the merge call from ever being issued"
    );

    // And nothing must be enqueued downstream.
    assert_eq!(
        post_merge_depth(&orch),
        0,
        "skipped stale merge must not enqueue PostMergeTestGate"
    );
    assert_eq!(
        auto_merge_depth(&orch),
        0,
        "skipped stale merge must not re-enqueue AutoMerge"
    );
    assert!(
        executor.failure_issues().is_empty(),
        "a stale decision is not a failure; no [ADF] issue must be opened"
    );
}

// -------- Test 3: merge failure opens [ADF] tracking issue --------

#[tokio::test]
async fn auto_merge_failure_opens_adf_issue() {
    let mut orch =
        AgentOrchestrator::new(minimal_config(tempfile::tempdir().unwrap().keep())).unwrap();

    let executor = RecordingExecutor::new(
        vec![pr(303, "2ef451d8", 42)],
        MergeReply::Err(
            "Gitea merge_pull error 409 on PR 303: Please resolve merge conflicts".to_string(),
        ),
    );

    orch.handle_auto_merge_for_project(auto_merge_task(303, PROJECT, "2ef451d8"), &executor)
        .await
        .expect("handler returns Ok(()) even on merge failure");

    // Merge was attempted exactly once.
    assert_eq!(
        executor.merge_calls(),
        vec![MergeCall { pr_number: 303 }],
        "handler must have invoked merge_pr once before giving up"
    );

    // A single [ADF] failure issue was opened with the failure reason
    // and the PR number in the title, and the adf + auto-merge-failed
    // labels were attached.
    let failures = executor.failure_issues();
    assert_eq!(
        failures.len(),
        1,
        "merge failure must open exactly one [ADF] tracking issue"
    );
    let issue = &failures[0];
    assert!(
        issue.title.starts_with("[ADF]") && issue.title.contains("303"),
        "failure issue title must start with [ADF] and reference PR 303; got `{}`",
        issue.title
    );
    assert!(
        issue.body.contains("409") && issue.body.contains("2ef451d8"),
        "failure issue body must record the error + head sha for forensics; got `{}`",
        issue.body
    );
    assert!(
        issue.labels.iter().any(|l| l == "adf"),
        "failure issue must carry the `adf` label"
    );
    assert!(
        issue.labels.iter().any(|l| l == "auto-merge-failed"),
        "failure issue must carry the `auto-merge-failed` label"
    );

    // No PostMergeTestGate must be enqueued when the merge failed.
    assert_eq!(
        post_merge_depth(&orch),
        0,
        "merge failure must NOT enqueue PostMergeTestGate"
    );
}

// -------- Test 3b: transient "checks not green" merge error files NO issue --------

/// terraphim-agents#31: Gitea rejects a merge against a protected branch whose
/// required status checks are not yet all green with `405 Method Not Allowed`
/// and the body `{"message":"Not all required status checks successful"}`. That
/// is a transient, self-resolving condition (CI still running), NOT a fault a
/// human must investigate. The handler must leave the PR open WITHOUT opening
/// an `[ADF] Auto-merge failed` tracking issue, and must not enqueue a
/// post-merge gate. A later tick retries once the checks pass.
#[tokio::test]
async fn auto_merge_checks_not_green_does_not_open_adf_issue() {
    let mut orch =
        AgentOrchestrator::new(minimal_config(tempfile::tempdir().unwrap().keep())).unwrap();

    // Verbatim shape of the production error from issues #28/#30/#31.
    let executor = RecordingExecutor::new(
        vec![pr(311, "291a34e3", 42)],
        MergeReply::Err(
            "Gitea merge_pull error 405 Method Not Allowed on PR 311: \
             {\"message\":\"Not all required status checks successful\",\
             \"url\":\"https://git.terraphim.cloud/api/swagger\"}"
                .to_string(),
        ),
    );

    orch.handle_auto_merge_for_project(auto_merge_task(311, PROJECT, "291a34e3"), &executor)
        .await
        .expect("handler returns Ok(()) on a transient checks-not-green merge error");

    // The merge was attempted exactly once.
    assert_eq!(
        executor.merge_calls(),
        vec![MergeCall { pr_number: 311 }],
        "handler must attempt the merge once before deferring"
    );

    // No [ADF] issue: this condition resolves itself; escalating to a human is noise.
    assert!(
        executor.failure_issues().is_empty(),
        "a not-yet-green required-checks merge rejection must NOT open an [ADF] issue"
    );

    // No post-merge gate: nothing was merged.
    assert_eq!(
        post_merge_depth(&orch),
        0,
        "a deferred merge must not enqueue PostMergeTestGate"
    );
}

// -------- Test 4: success marks dedupe set so subsequent polls skip --------

#[tokio::test]
async fn auto_merge_marks_dedupe_set_on_success() {
    let mut orch =
        AgentOrchestrator::new(minimal_config(tempfile::tempdir().unwrap().keep())).unwrap();

    let executor = RecordingExecutor::new(
        vec![pr(404, "2ef451d8", 42)],
        MergeReply::Ok {
            merge_commit_sha: "merge-sha-dedupe".to_string(),
            title: "feat: dedupe test".to_string(),
        },
    );

    orch.handle_auto_merge_for_project(auto_merge_task(404, PROJECT, "2ef451d8"), &executor)
        .await
        .expect("handler succeeded");

    // Dedupe set must contain the (project, pr_number, head_sha) triple
    // so a subsequent poll for the same revision skips re-enqueuing.
    assert!(
        orch.auto_merge_enqueued()
            .contains(PROJECT, 404, "2ef451d8"),
        "successful AutoMerge must record (project, pr, head_sha) in the dedupe set"
    );

    // PostMergeTestGate was enqueued; no AutoMerge is left in the queue.
    assert_eq!(post_merge_depth(&orch), 1);
    assert_eq!(
        auto_merge_depth(&orch),
        0,
        "handler never re-enqueues AutoMerge for itself"
    );
}

// -------- Test 5: PR no longer open -> skip merge silently --------

#[tokio::test]
async fn auto_merge_skipped_when_pr_already_closed() {
    let mut orch =
        AgentOrchestrator::new(minimal_config(tempfile::tempdir().unwrap().keep())).unwrap();

    // The open-PR list does NOT contain PR 505 — someone already merged or
    // closed it between the verdict and this tick.
    let executor = RecordingExecutor::new(
        vec![pr(999, "other-sha", 10)],
        MergeReply::Ok {
            merge_commit_sha: "should-not-happen".to_string(),
            title: "n/a".to_string(),
        },
    );

    orch.handle_auto_merge_for_project(auto_merge_task(505, PROJECT, "any-sha"), &executor)
        .await
        .expect("handler returns Ok(()) on skip");

    assert!(
        executor.merge_calls().is_empty(),
        "handler must not merge a PR that is no longer open"
    );
    assert_eq!(
        post_merge_depth(&orch),
        0,
        "no PostMergeTestGate when PR was already closed"
    );
    assert!(
        executor.failure_issues().is_empty(),
        "an already-closed PR is not a failure; no [ADF] issue"
    );
}

// -------- #2174: re-verify required statuses at merge-execution time --------

/// minimal_config + a per-project required-merge-contexts set for `alpha`.
fn config_with_required(working_dir: PathBuf, contexts: &[&str]) -> OrchestratorConfig {
    let mut cfg = minimal_config(working_dir);
    cfg.pr_dispatch_per_project.insert(
        PROJECT.to_string(),
        PrDispatchConfig {
            required_merge_contexts: contexts.iter().map(|c| c.to_string()).collect(),
            ..Default::default()
        },
    );
    cfg
}

/// #2174: the head SHA is unchanged (so the existing stale-SHA guard passes),
/// but a required commit status is NOT success on that head at merge time.
/// The handler must abort the merge -- closing the poll->merge race window.
#[tokio::test]
async fn auto_merge_aborts_when_required_status_not_green_at_merge_time() {
    let mut orch = AgentOrchestrator::new(config_with_required(
        tempfile::tempdir().unwrap().keep(),
        &["adf/test"],
    ))
    .unwrap();

    // Live head matches the dispatch payload, but adf/test is FAILURE on it.
    let executor = RecordingExecutor::new(
        vec![pr(606, "2ef451d8", 42)],
        MergeReply::Ok {
            merge_commit_sha: "should-not-happen".to_string(),
            title: "n/a".to_string(),
        },
    )
    .with_head_statuses(&[("adf/test", CommitStatusState::Failure)]);

    orch.handle_auto_merge_for_project(auto_merge_task(606, PROJECT, "2ef451d8"), &executor)
        .await
        .expect("handler returns Ok(()) on abort");

    assert!(
        executor.merge_calls().is_empty(),
        "a required status not green at merge time must abort the merge (#2174)"
    );
    assert_eq!(
        post_merge_depth(&orch),
        0,
        "aborted merge must not enqueue PostMergeTestGate"
    );
    assert!(
        executor.failure_issues().is_empty(),
        "a withheld merge is not a failure; no [ADF] issue"
    );
}

/// #2174 companion: when every required context IS success on the live head,
/// the merge proceeds as before (no false negatives).
#[tokio::test]
async fn auto_merge_proceeds_when_required_status_green_at_merge_time() {
    let mut orch = AgentOrchestrator::new(config_with_required(
        tempfile::tempdir().unwrap().keep(),
        &["adf/test"],
    ))
    .unwrap();

    let executor = RecordingExecutor::new(
        vec![pr(707, "2ef451d8", 42)],
        MergeReply::Ok {
            merge_commit_sha: "merge-sha-green".to_string(),
            title: "feat: gated change".to_string(),
        },
    )
    .with_head_statuses(&[("adf/test", CommitStatusState::Success)]);

    orch.handle_auto_merge_for_project(auto_merge_task(707, PROJECT, "2ef451d8"), &executor)
        .await
        .expect("handler succeeded");

    assert_eq!(
        executor.merge_calls(),
        vec![MergeCall { pr_number: 707 }],
        "all required statuses green at merge time must allow the merge (#2174)"
    );
    assert_eq!(
        post_merge_depth(&orch),
        1,
        "successful gated merge must enqueue one PostMergeTestGate"
    );
}

// -------- terraphim-ai#2432: transient "Please try again later" merge retry --------

fn gitea_busy_merge_error(pr: u64) -> String {
    format!(
        "Gitea merge_pull error 405 Method Not Allowed on PR {pr}: \
         {{\"message\":\"Please try again later\",\
         \"url\":\"https://git.terraphim.cloud/api/swagger\"}}"
    )
}

/// Gitea `405 Please try again later` is a merge-lock-busy transient. The handler
/// polls mergeable state, backs off, retries, and succeeds without opening an
/// `[ADF]` issue (terraphim-ai#2432).
#[tokio::test]
async fn auto_merge_retries_after_please_try_again_later() {
    tokio::time::pause();
    let mut orch =
        AgentOrchestrator::new(minimal_config(tempfile::tempdir().unwrap().keep())).unwrap();

    let executor = Arc::new(
        RecordingExecutor::with_merge_replies(
            vec![pr(808, "deadbeef", 42)],
            vec![
                MergeReply::Err(gitea_busy_merge_error(808)),
                MergeReply::Ok {
                    merge_commit_sha: "merge-sha-retry".to_string(),
                    title: "feat: after busy".to_string(),
                },
            ],
        )
        .with_merge_state_sequence(vec![
            PrMergeState {
                mergeable: false,
                mergeable_state: "checking".to_string(),
            },
            PrMergeState {
                mergeable: true,
                mergeable_state: "mergeable".to_string(),
            },
        ]),
    );

    let exec = Arc::clone(&executor);
    let handle = tokio::spawn(async move {
        orch.handle_auto_merge_for_project(auto_merge_task(808, PROJECT, "deadbeef"), exec.as_ref())
            .await
            .expect("handler succeeded after transient busy retry")
    });
    tokio::time::advance(std::time::Duration::from_secs(30)).await;
    handle.await.unwrap();

    assert_eq!(
        executor.merge_calls(),
        vec![MergeCall { pr_number: 808 }, MergeCall { pr_number: 808 }],
        "handler must retry merge after transient busy error"
    );
    assert!(
        executor.failure_issues().is_empty(),
        "a recovered transient busy error must NOT open an [ADF] issue"
    );
}

/// When the retry window is exhausted the handler still opens exactly one failure
/// tracker (dedupe unchanged).
#[tokio::test]
async fn auto_merge_busy_exhausted_opens_single_failure_issue() {
    tokio::time::pause();
    let mut orch =
        AgentOrchestrator::new(minimal_config(tempfile::tempdir().unwrap().keep())).unwrap();

    let busy = gitea_busy_merge_error(809);
    let executor = Arc::new(
        RecordingExecutor::with_merge_replies(
            vec![pr(809, "cafebabe", 42)],
            vec![
                MergeReply::Err(busy.clone()),
                MergeReply::Err(busy.clone()),
                MergeReply::Err(busy.clone()),
                MergeReply::Err(busy.clone()),
                MergeReply::Err(busy),
            ],
        )
        .with_merge_state_sequence(vec![PrMergeState {
            mergeable: false,
            mergeable_state: "checking".to_string(),
        }]),
    );

    let exec = Arc::clone(&executor);
    let handle = tokio::spawn(async move {
        orch.handle_auto_merge_for_project(
            auto_merge_task(809, PROJECT, "cafebabe"),
            exec.as_ref(),
        )
        .await
        .expect("handler returns Ok(()) after exhausting retries");
        orch
    });
    tokio::time::advance(std::time::Duration::from_secs(120)).await;
    let orch = handle.await.unwrap();

    assert_eq!(
        executor.failure_issues().len(),
        1,
        "exhausted transient retry window must open exactly one [ADF] issue"
    );
    assert_eq!(
        post_merge_depth(&orch),
        0,
        "exhausted retry must not enqueue PostMergeTestGate"
    );
}
