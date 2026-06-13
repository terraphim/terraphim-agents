//! Auto-merge and PR-gate reconciliation capability for `AgentOrchestrator`:
//! polling pending reviews, executing auto-merge, the post-merge test gate,
//! PR-gate reconciliation, and remediation-issue creation. Split from lib.rs
//! as part of the Gitea #1910 god-file decomposition; behaviour unchanged.
#![allow(clippy::too_many_lines)]

use tracing::{info, warn};

use crate::dispatcher::DispatchTask;
#[cfg(feature = "quickwit")]
use crate::quickwit;
use crate::{
    AgentOrchestrator, OrchestratorError, config, dispatcher, post_merge_gate, pr_gate, pr_poller,
    pr_review, truncate_for_issue,
};

impl AgentOrchestrator {
    /// Poll every project with a Gitea config for open PRs, parse the latest
    /// structural-pr-review comment, and enqueue [`dispatcher::DispatchTask::AutoMerge`]
    /// for any PR that clears every gate in
    /// [`pr_review::AutoMergeCriteria::default`].
    ///
    /// Called once per reconcile tick after the
    /// dispatcher has been drained so AutoMerge tasks enqueued here are
    /// serviced on the next tick (deterministic ordering). The method is a
    /// no-op when no project has a `gitea` config.
    ///
    /// This is ROC v1 Step F — it enqueues auto-merge but does **not**
    /// actually merge the PR; that lands in Step G. Dedupe is process-local
    /// via [`pr_poller::AutoMergeDedupeSet`]; durable tracking is Step I.
    pub async fn poll_pending_reviews(&mut self) -> Result<(), OrchestratorError> {
        // Build the list of (project_id, gitea_cfg) targets. Mirrors the
        // legacy/multi-project split used by [`Self::poll_mentions`] so the
        // two pollers stay aligned as the config surface evolves.
        let targets: Vec<(String, config::GiteaOutputConfig)> = if self.config.projects.is_empty() {
            match self.config.gitea.clone() {
                Some(g) => vec![(dispatcher::LEGACY_PROJECT_ID.to_string(), g)],
                None => {
                    tracing::debug!(
                        "verdict polling skipped: legacy mode with no top-level gitea config"
                    );
                    return Ok(());
                }
            }
        } else {
            self.config
                .projects
                .iter()
                .filter_map(|project| {
                    let gitea = project.gitea.clone()?;
                    Some((project.id.clone(), gitea))
                })
                .collect()
        };

        if targets.is_empty() {
            tracing::debug!("verdict polling skipped: no projects with Gitea config");
            return Ok(());
        }

        // Build the auto-merge criteria from the operator config block
        // (Gitea terraphim-ai#2285). When omitted, defaults apply (parity with
        // `post_merge_gate`); `max_remediation_attempts = 0` is the kill-switch.
        let auto_merge_cfg = self.config.auto_merge.clone().unwrap_or_default();
        let criteria = pr_review::AutoMergeCriteria::from(&auto_merge_cfg);

        // Reset the fleet-wide per-tick remediation dispatch counter ONCE per
        // poll, before the per-project loop, so the cap is fleet-wide (Gitea
        // terraphim-ai#2285, research §8 A2 / OQ1).
        self.remediation_dispatched_this_tick = 0;

        for (project_id, gitea_cfg) in targets {
            let tracker_cfg = terraphim_tracker::GiteaConfig {
                base_url: gitea_cfg.base_url.clone(),
                token: gitea_cfg.token.clone(),
                owner: gitea_cfg.owner.clone(),
                repo: gitea_cfg.repo.clone(),
                active_states: vec!["open".to_string()],
                terminal_states: vec!["closed".to_string()],
                use_robot_api: false,
                robot_path: std::path::PathBuf::from("/home/alex/go/bin/gitea-robot"),
                claim_strategy: terraphim_tracker::gitea::ClaimStrategy::PreferRobot,
            };
            let tracker = match terraphim_tracker::GiteaTracker::new(tracker_cfg) {
                Ok(t) => pr_poller::GiteaPrTracker::new(t),
                Err(e) => {
                    tracing::warn!(
                        project = %project_id,
                        error = %e,
                        "failed to create GiteaTracker for verdict polling"
                    );
                    continue;
                }
            };

            let required_contexts = self.config.required_merge_contexts_for_project(&project_id);

            self.poll_pending_reviews_for_project(
                &project_id,
                &tracker,
                &criteria,
                &required_contexts,
            )
            .await;
        }

        Ok(())
    }

    /// Inner per-project verdict poll. Accepts a generic [`pr_poller::PrTracker`]
    /// so integration tests can drive it with an in-memory tracker.
    pub async fn poll_pending_reviews_for_project<T: pr_poller::PrTracker + ?Sized>(
        &mut self,
        project_id: &str,
        tracker: &T,
        criteria: &pr_review::AutoMergeCriteria,
        _required_contexts: &[String],
    ) {
        let prs = match tracker.list_open_prs().await {
            Ok(prs) => prs,
            Err(e) => {
                tracing::warn!(
                    project = %project_id,
                    error = %e,
                    "failed to list open PRs"
                );
                return;
            }
        };

        let now = std::time::Instant::now();
        for pr in prs {
            if !self.pr_poll_rate_limiter.allow(project_id, pr.number, now) {
                tracing::trace!(
                    project = %project_id,
                    pr = pr.number,
                    "skipping PR: poll rate limited"
                );
                continue;
            }

            let comments = match tracker.fetch_pr_comments(pr.number).await {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(
                        project = %project_id,
                        pr = pr.number,
                        error = %e,
                        "failed to fetch PR comments"
                    );
                    continue;
                }
            };

            // Fetch the commit statuses posted on this PR's current head SHA.
            // On error, skip this PR this tick (retried next tick); never merge
            // on missing data. The default tracker impl returns an empty list,
            // which combined with an empty `required_contexts` is a no-op.
            let head_statuses = match tracker
                .list_head_commit_statuses(pr.number, &pr.head_sha)
                .await
            {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(
                        project = %project_id,
                        pr = pr.number,
                        sha = %pr.head_sha,
                        error = %e,
                        "failed to list head commit statuses; treating as not-ready (skipping this tick)"
                    );
                    continue;
                }
            };

            let outcome = pr_poller::evaluate_pr_gates(
                &pr,
                &comments,
                &head_statuses,
                project_id,
                criteria,
            );

            // Emit PrReviewed for any outcome that resolved a parsed verdict.
            #[cfg(feature = "quickwit")]
            if let Some(ref sink) = self.quickwit_sink {
                let has_verdict = matches!(
                    outcome,
                    pr_poller::EvaluationOutcome::Merge { .. }
                        | pr_poller::EvaluationOutcome::HumanReviewNeeded { .. }
                        | pr_poller::EvaluationOutcome::Remediate { .. }
                );
                if has_verdict
                    && let Some(rc) = pr_poller::latest_reviewer_comment(&comments)
                    && let Ok(v) = pr_review::parse_verdict(&rc.body, rc.id)
                {
                    let verdict_str = match &outcome {
                        pr_poller::EvaluationOutcome::Merge { .. } => "GO",
                        _ if v.p0_count > 0 => "NO-GO",
                        _ => "CONDITIONAL",
                    };
                    let event = quickwit::OrchestratorEvent::PrReviewed {
                        pr_number: pr.number,
                        project: project_id.to_string(),
                        head_sha: pr.head_sha.clone(),
                        reviewer_login: rc.user_login.clone(),
                        confidence: v.confidence,
                        p0_count: v.p0_count,
                        p1_count: v.p1_count,
                        verdict: verdict_str.to_string(),
                    };
                    let _ = sink.emit_event(project_id, event).await;
                }
            }

            match outcome {
                pr_poller::EvaluationOutcome::Merge { head_sha } => {
                    if !self
                        .auto_merge_enqueued
                        .record_if_new(project_id, pr.number, &head_sha)
                    {
                        tracing::debug!(
                            project = %project_id,
                            pr = pr.number,
                            head = %head_sha,
                            "auto-merge already enqueued for this revision"
                        );
                        continue;
                    }
                    tracing::info!(
                        project = %project_id,
                        pr = pr.number,
                        head = %head_sha,
                        "enqueuing AutoMerge for PR that cleared every gate"
                    );
                    self.dispatcher.enqueue(DispatchTask::AutoMerge {
                        pr_number: pr.number,
                        project: project_id.to_string(),
                        head_sha,
                    });
                }
                pr_poller::EvaluationOutcome::HumanReviewNeeded {
                    reason,
                    blocker_kind,
                } => {
                    tracing::info!(
                        project = %project_id,
                        pr = pr.number,
                        blocker_kind = %blocker_kind,
                        reason = %reason,
                        "PR blocked from auto-merge"
                    );
                }
                pr_poller::EvaluationOutcome::Remediate {
                    head_sha,
                    reason,
                    verdict_excerpt,
                    confidence,
                } => {
                    self.handle_remediation(
                        project_id,
                        pr.number,
                        &head_sha,
                        &reason,
                        &verdict_excerpt,
                        confidence,
                        criteria,
                    )
                    .await;
                }
                pr_poller::EvaluationOutcome::AwaitingGates { reason } => {
                    tracing::debug!(
                        project = %project_id,
                        pr = pr.number,
                        reason = %reason,
                        "PR gates not ready for auto-merge yet"
                    );
                }
                pr_poller::EvaluationOutcome::StaleGates { reason } => {
                    tracing::debug!(
                        project = %project_id,
                        pr = pr.number,
                        reason = %reason,
                        "stale gate results; waiting for re-review"
                    );
                }
                pr_poller::EvaluationOutcome::GateParseError { reason } => {
                    tracing::warn!(
                        project = %project_id,
                        pr = pr.number,
                        reason = %reason,
                        "gate-result comment failed to parse; skipping"
                    );
                }
                pr_poller::EvaluationOutcome::NoReviewerComment => {
                    tracing::debug!(
                        project = %project_id,
                        pr = pr.number,
                        "no pr-reviewer comment yet; skipping"
                    );
                }
                pr_poller::EvaluationOutcome::ParseError { reason } => {
                    tracing::warn!(
                        project = %project_id,
                        pr = pr.number,
                        reason = %reason,
                        "reviewer comment failed to parse; skipping"
                    );
                }
                pr_poller::EvaluationOutcome::StaleReview { reviewed, head } => {
                    // The latest verdict reviewed a prior SHA. Take no merge or
                    // remediation action: the head is effectively un-reviewed
                    // and awaits a fresh review (Gitea terraphim-ai#2275).
                    // Terminal for this tick, like HumanReviewNeeded, but with a
                    // distinct staleness reason carrying both SHAs for diagnosis.
                    tracing::info!(
                        project = %project_id,
                        pr = pr.number,
                        reviewed = %reviewed,
                        head = %head,
                        "PR verdict is stale (reviewed a prior SHA); awaiting fresh review"
                    );
                }
            }
        }
    }

    /// Handle a [`pr_poller::EvaluationOutcome::Remediate`] (Gitea
    /// terraphim-ai#2264): a below-threshold-confidence, no-P0, otherwise-clean
    /// CONDITIONAL verdict eligible for a bounded autonomous remediation loop.
    ///
    /// The loop is reused-mention based: on a "go" decision this posts an
    /// `@adf:pr-remediation` trigger comment carrying the verbatim reviewer
    /// findings via [`crate::OutputPoster::post_raw_for_project`]. The existing
    /// mention poller resolves the repo-local `pr-remediation` agent and spawns
    /// it; the fix-agent commits to the SAME PR branch, which moves the head
    /// SHA and re-triggers the verdict checks on the next tick.
    ///
    /// Guards (in order, all in-memory, reset on restart):
    /// 1. Per-`(project, pr, head_sha)` idempotency: one dispatch per revision.
    /// 2. Confidence-not-improving: if the fresh below-threshold confidence is
    ///    `<=` the last recorded one, escalate instead of spending an attempt.
    /// 3. Attempt budget: once `attempts >= max_remediation_attempts`,
    ///    escalate.
    ///
    /// On any escalation path the behaviour falls back to today's
    /// `HumanReviewNeeded` logging plus a one-shot, mention-free escalation
    /// comment (so it never re-triggers the loop).
    #[allow(clippy::too_many_arguments)]
    async fn handle_remediation(
        &mut self,
        project_id: &str,
        pr_number: u64,
        head_sha: &str,
        reason: &str,
        verdict_excerpt: &str,
        confidence: u8,
        criteria: &pr_review::AutoMergeCriteria,
    ) {
        // GATE 0 (Gitea terraphim-ai#2285): fleet-wide per-tick dispatch cap.
        // Checked FIRST (cheapest gate, bounds the worst tick). The counter is
        // reset once per `poll_pending_reviews` and bumped only on an ACTUAL
        // dispatch below, so capped/scoped/escalated PRs do NOT consume the
        // budget. The cap is read from the same `[auto_merge]` config block the
        // criteria are built from (default 2).
        let max_dispatches_per_tick = self
            .config
            .auto_merge
            .as_ref()
            .map(|c| c.max_dispatches_per_tick)
            .unwrap_or_else(|| config::AutoMergeConfig::default().max_dispatches_per_tick);
        if self.remediation_dispatched_this_tick >= max_dispatches_per_tick {
            tracing::trace!(
                project = %project_id,
                pr = pr_number,
                dispatched = self.remediation_dispatched_this_tick,
                max = max_dispatches_per_tick,
                "per-tick remediation dispatch cap reached; deferring to next tick"
            );
            return;
        }

        // GATE 1 (Gitea terraphim-ai#2285): cross-project scoping. Only
        // dispatch remediation for a `(project)` that actually has a
        // `pr-remediation` agent resolvable via the SAME resolver the mention
        // poller uses. This is the check that contained the #2264 blast radius
        // (non-agent projects produced no resolvable spawn). No I/O, O(agents).
        if crate::mention::resolve_mention(None, project_id, "pr-remediation", &self.config.agents)
            .is_none()
        {
            tracing::debug!(
                project = %project_id,
                pr = pr_number,
                "no pr-remediation agent resolves for this project; skipping remediation"
            );
            return;
        }

        // 1. Idempotency: one dispatch per head SHA. The fix-agent is either
        // still working on this SHA or has not pushed yet.
        if self
            .remediation_dispatched
            .contains(project_id, pr_number, head_sha)
        {
            tracing::trace!(
                project = %project_id,
                pr = pr_number,
                head = %head_sha,
                "remediation already dispatched for this revision; skipping"
            );
            return;
        }

        // 2. Confidence-not-improving guard (checked BEFORE bumping the
        // counter). This is the primary thrash defence and bounds the loop
        // even when the in-memory counter has been reset by a restart.
        if let Some(prev) = self
            .remediation_attempts
            .last_confidence(project_id, pr_number)
            && confidence <= prev
        {
            self.escalate_review(
                project_id,
                pr_number,
                head_sha,
                &format!(
                    "remediation confidence not improving ({confidence}/5 <= {prev}/5); \
                         escalating to human review"
                ),
            )
            .await;
            return;
        }

        // 3. Attempt budget across head SHAs.
        let attempt = self.remediation_attempts.count(project_id, pr_number);
        if attempt >= criteria.max_remediation_attempts {
            self.escalate_review(
                project_id,
                pr_number,
                head_sha,
                &format!(
                    "remediation budget exhausted ({attempt}/{}); escalating to human review",
                    criteria.max_remediation_attempts
                ),
            )
            .await;
            return;
        }

        // 4. Commit to dispatching this SHA: record idempotency + bump counter.
        self.remediation_dispatched
            .record_if_new(project_id, pr_number, head_sha);
        self.remediation_attempts
            .record(project_id, pr_number, confidence);
        // Bump the fleet-wide per-tick cap counter on COMMIT-to-dispatch
        // (Gitea terraphim-ai#2285), so only real dispatches consume the budget.
        self.remediation_dispatched_this_tick += 1;
        // Persist the updated dispatch + attempt state for this project so a
        // restart does NOT re-dispatch this `(pr, head_sha)` (Gitea
        // terraphim-ai#2285). Save-then-act matches the MentionCursor ordering.
        self.save_remediation_state(project_id).await;

        // 5. Post the @adf:pr-remediation trigger comment carrying the verbatim
        // reviewer findings. The mention poller picks it up on the next tick.
        let body = format!(
            "Auto-merge blocked: {reason}.\n\n\
             ## Reviewer findings (verbatim)\n\n{verdict_excerpt}\n\n\
             @adf:pr-remediation address the findings above on this PR branch \
             (attempt {n}/{max}). Do not open a new PR and do not merge.",
            n = attempt + 1,
            max = criteria.max_remediation_attempts,
        );
        match &self.output_poster {
            Some(poster) => {
                if let Err(e) = poster
                    .post_raw_for_project(project_id, pr_number, &body)
                    .await
                {
                    warn!(
                        project = %project_id,
                        pr = pr_number,
                        head = %head_sha,
                        error = %e,
                        "failed to post remediation trigger comment"
                    );
                } else {
                    info!(
                        project = %project_id,
                        pr = pr_number,
                        head = %head_sha,
                        attempt = attempt + 1,
                        max = criteria.max_remediation_attempts,
                        confidence,
                        "dispatched PR remediation via @adf:pr-remediation"
                    );
                }
            }
            None => {
                warn!(
                    project = %project_id,
                    pr = pr_number,
                    "no OutputPoster configured; cannot dispatch remediation"
                );
            }
        }
    }

    /// Escalate a PR to human review (Gitea terraphim-ai#2264): reproduce
    /// today's `HumanReviewNeeded` log and post a one-shot, mention-free
    /// escalation comment. The comment is TTL-deduped so repeated ticks on the
    /// same `(project, pr, head_sha)` do not spam the PR, and carries NO
    /// `@adf:` mention so it never re-triggers the remediation loop.
    async fn escalate_review(
        &mut self,
        project_id: &str,
        pr_number: u64,
        head_sha: &str,
        reason: &str,
    ) {
        tracing::info!(
            project = %project_id,
            pr = pr_number,
            head = %head_sha,
            reason = %reason,
            "PR requires human review (remediation escalation)"
        );

        if self
            .remediation_escalated
            .is_recent(project_id, pr_number, head_sha)
        {
            tracing::debug!(
                project = %project_id,
                pr = pr_number,
                head = %head_sha,
                "remediation escalation comment already posted for this revision; skipping"
            );
            return;
        }

        let body = format!(
            "Autonomous remediation stopped: {reason}.\n\n\
             A human needs to review this PR. (Posted by the ADF remediation loop; \
             no further automated fixes will be attempted on this revision.)"
        );
        if let Some(poster) = &self.output_poster {
            self.remediation_escalated
                .record(project_id, pr_number, head_sha);
            if let Err(e) = poster
                .post_raw_for_project(project_id, pr_number, &body)
                .await
            {
                warn!(
                    project = %project_id,
                    pr = pr_number,
                    error = %e,
                    "failed to post remediation escalation comment"
                );
            }
        }
    }

    /// Execute a [`DispatchTask::AutoMerge`] task — ROC v1 Step G.
    ///
    /// Builds the per-project [`pr_poller::GiteaPrTracker`] from config and
    /// delegates to [`AgentOrchestrator::handle_auto_merge_for_project`].
    /// The task's `project` field must match a configured project with a
    /// `gitea` block (or, for legacy configs, the top-level `gitea`);
    /// otherwise the call logs-and-skips so the dispatcher keeps draining.
    pub async fn handle_auto_merge(
        &mut self,
        task: dispatcher::DispatchTask,
    ) -> Result<(), OrchestratorError> {
        let (pr_number, project, head_sha) = match &task {
            dispatcher::DispatchTask::AutoMerge {
                pr_number,
                project,
                head_sha,
            } => (*pr_number, project.clone(), head_sha.clone()),
            other => {
                warn!(task = ?other, "handle_auto_merge invoked with non-AutoMerge task; ignoring");
                return Ok(());
            }
        };

        // Resolve the Gitea config for this project. Mirrors the legacy /
        // multi-project split used by `poll_pending_reviews`.
        let gitea_cfg: config::GiteaOutputConfig = if self.config.projects.is_empty() {
            match self.config.gitea.clone() {
                Some(g) if project == dispatcher::LEGACY_PROJECT_ID => g,
                Some(_) => {
                    warn!(
                        pr_number,
                        project = %project,
                        "AutoMerge skipped: legacy mode but task project id does not match LEGACY_PROJECT_ID"
                    );
                    return Ok(());
                }
                None => {
                    warn!(
                        pr_number,
                        project = %project,
                        "AutoMerge skipped: legacy mode with no top-level gitea config"
                    );
                    return Ok(());
                }
            }
        } else {
            match self
                .config
                .projects
                .iter()
                .find(|p| p.id == project)
                .and_then(|p| p.gitea.clone())
            {
                Some(g) => g,
                None => {
                    warn!(
                        pr_number,
                        project = %project,
                        "AutoMerge skipped: project has no gitea config"
                    );
                    return Ok(());
                }
            }
        };

        let tracker_cfg = terraphim_tracker::GiteaConfig {
            base_url: gitea_cfg.base_url.clone(),
            token: gitea_cfg.token.clone(),
            owner: gitea_cfg.owner.clone(),
            repo: gitea_cfg.repo.clone(),
            active_states: vec!["open".to_string()],
            terminal_states: vec!["closed".to_string()],
            use_robot_api: false,
            robot_path: std::path::PathBuf::from("/home/alex/go/bin/gitea-robot"),
            claim_strategy: terraphim_tracker::gitea::ClaimStrategy::PreferRobot,
        };
        let tracker = match terraphim_tracker::GiteaTracker::new(tracker_cfg) {
            Ok(t) => pr_poller::GiteaPrTracker::new(t),
            Err(e) => {
                warn!(
                    pr_number,
                    project = %project,
                    head = %head_sha,
                    error = %e,
                    "AutoMerge skipped: failed to create GiteaTracker"
                );
                return Ok(());
            }
        };

        self.handle_auto_merge_for_project(task, &tracker).await
    }

    /// Inner AutoMerge executor. Accepts any [`pr_poller::AutoMergeExecutor`]
    /// so integration tests can drive the full handler with an in-memory
    /// tracker. Real production code funnels through
    /// [`AgentOrchestrator::handle_auto_merge`].
    ///
    /// Steps:
    /// 1. Defensive re-check: list open PRs on the project. Skip when the
    ///    PR is absent (already closed/merged) or the HEAD SHA has moved.
    /// 2. Attempt the merge.
    /// 3. On success — enqueue [`DispatchTask::PostMergeTestGate`], record
    ///    the `(pr, head_sha)` in the dedupe set so late polls never
    ///    re-enqueue the same revision.
    /// 4. On failure — open an `[ADF]` tracking issue with the failure
    ///    reason via [`pr_poller::AutoMergeExecutor::open_failure_issue`];
    ///    do **not** enqueue a post-merge gate.
    pub async fn handle_auto_merge_for_project<T: pr_poller::AutoMergeExecutor + ?Sized>(
        &mut self,
        task: dispatcher::DispatchTask,
        tracker: &T,
    ) -> Result<(), OrchestratorError> {
        let (pr_number, project, head_sha) = match task {
            dispatcher::DispatchTask::AutoMerge {
                pr_number,
                project,
                head_sha,
            } => (pr_number, project, head_sha),
            other => {
                warn!(task = ?other, "handle_auto_merge_for_project invoked with non-AutoMerge task; ignoring");
                return Ok(());
            }
        };

        // 1. Defensive re-check: ensure the PR is still open and the HEAD
        // SHA matches what the verdict was computed against. If either has
        // moved, the merge decision is stale — skip silently.
        let open_prs = match tracker.list_open_prs().await {
            Ok(prs) => prs,
            Err(e) => {
                warn!(
                    pr_number,
                    project = %project,
                    head = %head_sha,
                    error = %e,
                    "AutoMerge skipped: failed to list open PRs for head_sha re-check"
                );
                return Ok(());
            }
        };

        let live = match open_prs.iter().find(|p| p.number == pr_number) {
            Some(p) => p,
            None => {
                info!(
                    pr_number,
                    project = %project,
                    head = %head_sha,
                    "AutoMerge skipped: PR no longer in open list (closed/merged already)"
                );
                return Ok(());
            }
        };
        if live.head_sha != head_sha {
            info!(
                pr_number,
                project = %project,
                expected_head = %head_sha,
                live_head = %live.head_sha,
                "AutoMerge skipped: PR HEAD SHA moved since verdict (stale auto-merge decision)"
            );
            return Ok(());
        }

        // 1b. Re-verify required status checks against the LIVE head right
        // before merging (#2174). The head-SHA re-check above catches a new
        // push, but a *same-SHA* status regression -- a required check flipping
        // away from success between the verdict poll and now -- must also block.
        // No-op when the project has no required contexts (empty -> ReadyForPolicy).
        let required_contexts = self.config.required_merge_contexts_for_project(&project);
        if !required_contexts.is_empty() {
            let head_statuses = match tracker
                .list_head_commit_statuses(pr_number, &live.head_sha)
                .await
            {
                Ok(s) => s,
                Err(e) => {
                    warn!(
                        pr_number,
                        project = %project,
                        head = %live.head_sha,
                        error = %e,
                        "AutoMerge skipped: failed to re-fetch head statuses before merge (fail-safe; not merging)"
                    );
                    return Ok(());
                }
            };
            let snapshot = crate::pr_gate::PrGateSnapshot {
                pr_number,
                head_sha: live.head_sha.clone(),
                base_branch: live.base_ref.clone(),
                required_contexts: required_contexts.clone(),
                head_statuses,
                now_unix: 0,
            };
            if !matches!(
                crate::pr_gate::reconcile_pr_gate(&snapshot),
                crate::pr_gate::PrGateDecision::ReadyForPolicy
            ) {
                info!(
                    pr_number,
                    project = %project,
                    head = %live.head_sha,
                    "AutoMerge aborted: required status check(s) no longer green at merge time (#2174)"
                );
                return Ok(());
            }
        }

        // 2. Merge (with transient busy retry — terraphim-ai#2432).
        match merge_pr_with_transient_retry(tracker, pr_number).await {
            Ok(outcome) => {
                info!(
                    pr_number,
                    project = %project,
                    merge_sha = %outcome.merge_commit_sha,
                    "pr_auto_merged"
                );

                #[cfg(feature = "quickwit")]
                if let Some(ref sink) = self.quickwit_sink {
                    let event = quickwit::OrchestratorEvent::PrAutoMerged {
                        pr_number,
                        project: project.clone(),
                        merge_sha: outcome.merge_commit_sha.clone(),
                        title: outcome.title.clone(),
                    };
                    let _ = sink.emit_event(&project, event).await;
                }

                // 3a. Defensive dedupe write — covers AutoMerge tasks that
                // reached the handler by a path other than the poller
                // (webhook, manual enqueue, etc.). `record_if_new` is a
                // no-op when the entry already exists.
                let _ = self
                    .auto_merge_enqueued
                    .record_if_new(&project, pr_number, &head_sha);

                // 3b. Enqueue the post-merge test gate (Step H stub).
                self.dispatcher
                    .enqueue(dispatcher::DispatchTask::PostMergeTestGate {
                        pr_number,
                        project: project.clone(),
                        merge_sha: outcome.merge_commit_sha,
                        title: outcome.title,
                    });

                Ok(())
            }
            Err(e) => {
                // A merge rejected solely because the branch's required status
                // checks are not yet all green is a transient, self-resolving
                // condition (CI still running or a check pending) -- not a fault
                // a human must investigate. Mirror the #2174 merge-time abort:
                // log at info, leave the PR open for a later tick to retry once
                // the checks pass, and do NOT open an [ADF] tracking issue
                // (Gitea terraphim-agents#31). Retry happens naturally because
                // the in-memory enqueue dedupe resets across ticks/restarts.
                if is_checks_pending_merge_error(&e) {
                    info!(
                        pr_number,
                        project = %project,
                        head = %head_sha,
                        "AutoMerge deferred: required status checks not yet successful; \
                         leaving PR open for retry (no [ADF] issue)"
                    );
                    return Ok(());
                }

                warn!(
                    pr_number,
                    project = %project,
                    head = %head_sha,
                    error = %e,
                    "pr_auto_merge_failed"
                );

                // 4. Open a deduplicated [ADF] tracking issue. Gitea search is
                //    the durable dedup source; the in-memory TTL cache is a
                //    fast-path to skip redundant API calls within a tick window.
                let scope = project.to_string();
                let failure_key =
                    pr_gate::adf_failure_key(&scope, pr_number, &head_sha, "auto-merge-failed");
                let title = format!("[ADF] Auto-merge failed for PR #{pr_number}");
                let body = format!(
                    "AutoMerge handler failed to merge PR #{pr_number} on project `{project}`.\n\n\
                     Head SHA: `{head_sha}`\n\n\
                     Error: {e}\n\n\
                     The PR was left open; a human needs to investigate (merge conflict, \
                     protected branch, permissions, transient API failure).\n\n\
                     {failure_key}\n\n\
                     Refs: ROC v1 Step G handler, adf-fleet#35."
                );
                let labels = ["adf", "auto-merge-failed", "status/needs-triage"];
                match tracker.open_failure_issue(&title, &body, &labels).await {
                    Ok(_issue_number) => {
                        self.auto_merge_failure_dedupe
                            .record(&project, pr_number, &head_sha);
                    }
                    Err(issue_err) => {
                        warn!(
                            pr_number,
                            project = %project,
                            error = %issue_err,
                            "AutoMerge failure issue creation also failed; nothing to retry automatically"
                        );
                    }
                }

                Ok(())
            }
        }
    }

    /// Execute a [`DispatchTask::PostMergeTestGate`] task — ROC v1 Step H.
    ///
    /// Defers the heavy lifting to [`post_merge_gate::run_workspace_tests`]
    /// and [`post_merge_gate::revert_merge`] so those helpers stay fully
    /// testable without orchestrator state. This method resolves the
    /// project's `working_dir` as `repo_root`, constructs the [`post_merge_gate::GateConfig`]
    /// (picking up any overrides from `[post_merge_gate]` in
    /// orchestrator.toml), and funnels the result through the inner
    /// `handle_post_merge_test_gate_for_project` helper which takes a
    /// [`post_merge_gate::CommandRunner`] so integration tests can drive the
    /// full handler with a scripted runner.
    pub async fn handle_post_merge_test_gate(
        &mut self,
        task: dispatcher::DispatchTask,
    ) -> Result<(), OrchestratorError> {
        let runner = post_merge_gate::TokioCommandRunner;
        self.handle_post_merge_test_gate_with_runner(task, &runner)
            .await
    }

    /// Inner handler that accepts any [`post_merge_gate::CommandRunner`].
    /// Integration tests use a [`post_merge_gate::ScriptedRunner`] here to
    /// assert on the exact `cargo test` / `git revert` / `git push` call
    /// sequence without spawning real processes.
    ///
    /// On green: logs `post_merge_gate_verified` at info.
    /// On red: classifies the failure, runs `git revert`, pushes to the
    /// configured remote, opens an `[ADF] post-merge test gate reverted`
    /// tracking issue on the project's Gitea repo, and logs
    /// `post_merge_gate_reverted` at warn. Returns `Ok(())` in every
    /// case the dispatcher should continue draining — only hard I/O
    /// errors that prevent even the attempt return `Err`.
    pub async fn handle_post_merge_test_gate_with_runner<R>(
        &mut self,
        task: dispatcher::DispatchTask,
        runner: &R,
    ) -> Result<(), OrchestratorError>
    where
        R: post_merge_gate::CommandRunner + ?Sized,
    {
        let (pr_number, project, merge_sha, title) = match task {
            dispatcher::DispatchTask::PostMergeTestGate {
                pr_number,
                project,
                merge_sha,
                title,
            } => (pr_number, project, merge_sha, title),
            other => {
                warn!(task = ?other, "handle_post_merge_test_gate invoked with non-PostMergeTestGate task; ignoring");
                return Ok(());
            }
        };

        // Resolve repo_root + gitea tracking target for this project.
        // Legacy mode uses the top-level `working_dir` and `gitea`.
        let (repo_root, gitea_cfg) = if self.config.projects.is_empty() {
            if project != dispatcher::LEGACY_PROJECT_ID {
                warn!(
                    pr_number,
                    project = %project,
                    "PostMergeTestGate skipped: legacy mode but task project id does not match LEGACY_PROJECT_ID"
                );
                return Ok(());
            }
            (self.config.working_dir.clone(), self.config.gitea.clone())
        } else {
            match self.config.projects.iter().find(|p| p.id == project) {
                Some(p) => (p.working_dir.clone(), p.gitea.clone()),
                None => {
                    warn!(
                        pr_number,
                        project = %project,
                        "PostMergeTestGate skipped: no project entry for id"
                    );
                    return Ok(());
                }
            }
        };

        // Build GateConfig from orchestrator overrides (if any).
        let gate_override = self.config.post_merge_gate.clone().unwrap_or_default();
        let cfg = post_merge_gate::GateConfig {
            repo_root,
            merge_sha: merge_sha.clone(),
            max_test_duration: std::time::Duration::from_secs(gate_override.max_test_duration_secs),
            revert_push_remote: gate_override.revert_push_remote,
            revert_push_branch: gate_override.revert_push_branch,
        };

        info!(
            pr_number,
            project = %project,
            merge_sha = %merge_sha,
            max_test_duration_secs = cfg.max_test_duration.as_secs(),
            title = %title,
            "post_merge_gate_start"
        );

        let outcome = match post_merge_gate::run_workspace_tests(runner, &cfg).await {
            Ok(o) => o,
            Err(e) => {
                warn!(
                    pr_number,
                    project = %project,
                    merge_sha = %merge_sha,
                    error = %e,
                    "post_merge_gate: run_workspace_tests failed before producing an outcome"
                );
                return Ok(());
            }
        };

        if outcome.passed {
            info!(
                pr_number,
                project = %project,
                merge_sha = %merge_sha,
                wall_time_secs = outcome.wall_time.as_secs_f64(),
                "post_merge_gate_verified"
            );
            #[cfg(feature = "quickwit")]
            if let Some(ref sink) = self.quickwit_sink {
                let event = quickwit::OrchestratorEvent::PrAutoMergedVerified {
                    pr_number,
                    project: project.clone(),
                    merge_sha: merge_sha.clone(),
                    wall_time_secs: outcome.wall_time.as_secs_f64(),
                };
                let _ = sink.emit_event(&project, event).await;
            }
            return Ok(());
        }

        let classification = post_merge_gate::classify_failure(&outcome);
        warn!(
            pr_number,
            project = %project,
            merge_sha = %merge_sha,
            kind = ?classification.kind,
            failing_tests = ?classification.failing_tests,
            wall_time_secs = outcome.wall_time.as_secs_f64(),
            "post_merge_gate_failed"
        );

        let revert = match post_merge_gate::revert_merge(runner, &cfg).await {
            Ok(r) => r,
            Err(e) => {
                warn!(
                    pr_number,
                    project = %project,
                    merge_sha = %merge_sha,
                    error = %e,
                    "post_merge_gate: revert_merge failed — manual intervention required"
                );
                // Still try to file the tracking issue below so a human notices.
                post_merge_gate::RevertOutcome {
                    revert_sha: String::new(),
                    pushed: false,
                }
            }
        };

        warn!(
            pr_number,
            project = %project,
            merge_sha = %merge_sha,
            revert_sha = %revert.revert_sha,
            pushed = revert.pushed,
            reason = ?classification.kind,
            "post_merge_gate_reverted"
        );
        #[cfg(feature = "quickwit")]
        if let Some(ref sink) = self.quickwit_sink {
            let event = quickwit::OrchestratorEvent::PrAutoReverted {
                pr_number,
                project: project.clone(),
                merge_sha: merge_sha.clone(),
                revert_sha: revert.revert_sha.clone(),
                reason: format!("{:?}", classification.kind),
                stderr_tail_bytes: outcome.stderr_tail.len() as u32,
            };
            let _ = sink.emit_event(&project, event).await;
        }

        // Open an [ADF] tracking issue. Best-effort — a failure here is
        // logged but does not propagate: the revert has already landed.
        if let Some(gitea) = gitea_cfg {
            let issue_title =
                format!("[ADF] post-merge test gate reverted PR #{pr_number}: {title}");
            let stderr_excerpt = truncate_for_issue(&outcome.stderr_tail, 4000);
            let failing_list = if classification.failing_tests.is_empty() {
                "(none parsed)".to_string()
            } else {
                classification
                    .failing_tests
                    .iter()
                    .map(|t| format!("- `{t}`"))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let scope = format!("{}/{}", gitea.owner, gitea.repo);
            let failure_key =
                pr_gate::adf_failure_key(&scope, pr_number, &merge_sha, "post-merge-gate-reverted");
            let body = format!(
                "Auto-merged PR #{pr_number} on project `{project}` failed the post-merge test gate.\n\n\
                 Merge SHA: `{merge_sha}`\n\
                 Revert SHA: `{}`\n\
                 Revert pushed: {}\n\
                 Failure kind: `{:?}`\n\
                 Wall time: {:.1}s\n\n\
                 Failing tests:\n\n{failing_list}\n\n\
                 stderr tail (truncated):\n\n```\n{stderr_excerpt}\n```\n\n\
                 {failure_key}\n\n\
                 Refs: ROC v1 Step H, adf-fleet#36.",
                revert.revert_sha,
                revert.pushed,
                classification.kind,
                outcome.wall_time.as_secs_f64(),
            );
            let labels = ["adf", "post-merge-gate", "status/needs-triage"];
            let tracker_cfg = terraphim_tracker::GiteaConfig {
                base_url: gitea.base_url.clone(),
                token: gitea.token.clone(),
                owner: gitea.owner.clone(),
                repo: gitea.repo.clone(),
                active_states: vec!["open".to_string()],
                terminal_states: vec!["closed".to_string()],
                use_robot_api: false,
                robot_path: std::path::PathBuf::from("/home/alex/go/bin/gitea-robot"),
                claim_strategy: terraphim_tracker::gitea::ClaimStrategy::PreferRobot,
            };
            match terraphim_tracker::GiteaTracker::new(tracker_cfg) {
                Ok(tracker) => {
                    if let Err(e) = tracker
                        .create_issue_or_comment(&issue_title, &body, &labels, &failure_key)
                        .await
                    {
                        warn!(
                            pr_number,
                            project = %project,
                            error = %e,
                            "post_merge_gate: failed to open [ADF] tracking issue"
                        );
                    }
                }
                Err(e) => {
                    warn!(
                        pr_number,
                        project = %project,
                        error = %e,
                        "post_merge_gate: failed to construct tracker for [ADF] issue"
                    );
                }
            }
        } else {
            warn!(
                pr_number,
                project = %project,
                "post_merge_gate: no gitea config for project; skipping [ADF] issue creation"
            );
        }

        Ok(())
    }

    /// PR gate reconciliation: for every project with Gitea config, read
    /// actual commit statuses and branch protection rules, classify each
    /// open PR head via [`pr_gate::reconcile_pr_gate`], and take action.
    ///
    /// Actions:
    /// - `ReadyForPolicy`: no action (Step 18 will handle it).
    /// - `EnqueueMissingChecks`: log which agents need dispatching.
    /// - `AwaitingChecks`: log and skip (rechecked next interval).
    /// - `BlockedByFailedChecks`: open deduplicated remediation issue.
    /// - `FactoryFault`: open deduplicated remediation issue with error.
    ///
    /// Remediation issues are deduplicated using [`pr_gate::remediation_key`]
    /// by searching for existing open issues containing the key.
    pub(crate) async fn reconcile_pr_gates(&mut self) -> Result<(), OrchestratorError> {
        let targets: Vec<(String, config::GiteaOutputConfig)> = if self.config.projects.is_empty() {
            match self.config.gitea.clone() {
                Some(g) => vec![(dispatcher::LEGACY_PROJECT_ID.to_string(), g)],
                None => return Ok(()),
            }
        } else {
            self.config
                .projects
                .iter()
                .filter_map(|p| p.gitea.clone().map(|g| (p.id.clone(), g)))
                .collect()
        };

        if targets.is_empty() {
            return Ok(());
        }

        for (project_id, gitea_cfg) in &targets {
            if let Err(e) = self
                .reconcile_pr_gates_for_project(project_id, gitea_cfg)
                .await
            {
                warn!(
                    project = %project_id,
                    error = %e,
                    "reconcile_pr_gates_for_project failed"
                );
            }
        }

        Ok(())
    }

    /// Inner per-project PR gate reconciliation.
    async fn reconcile_pr_gates_for_project(
        &mut self,
        project_id: &str,
        gitea_cfg: &config::GiteaOutputConfig,
    ) -> Result<(), OrchestratorError> {
        let tracker_cfg = terraphim_tracker::GiteaConfig {
            base_url: gitea_cfg.base_url.clone(),
            token: gitea_cfg.token.clone(),
            owner: gitea_cfg.owner.clone(),
            repo: gitea_cfg.repo.clone(),
            active_states: vec!["open".to_string()],
            terminal_states: vec!["closed".to_string()],
            use_robot_api: false,
            robot_path: std::path::PathBuf::from("/home/alex/go/bin/gitea-robot"),
            claim_strategy: terraphim_tracker::gitea::ClaimStrategy::PreferRobot,
        };
        let tracker = match terraphim_tracker::GiteaTracker::new(tracker_cfg) {
            Ok(t) => t,
            Err(e) => {
                warn!(project = %project_id, error = %e, "failed to create GiteaTracker for PR gate reconciliation");
                return Ok(());
            }
        };

        let protection = match tracker
            .get_branch_protection(&gitea_cfg.owner, &gitea_cfg.repo, "main")
            .await
        {
            Ok(p) => p,
            Err(e) => {
                warn!(
                    project = %project_id,
                    error = %e,
                    "failed to get branch protection; skipping PR gate reconciliation"
                );
                return Ok(());
            }
        };

        if !protection.enable_status_check || protection.status_check_contexts.is_empty() {
            tracing::debug!(
                project = %project_id,
                "branch protection has no required status checks; skipping"
            );
            return Ok(());
        }

        let required_contexts = protection.status_check_contexts.clone();

        let prs = match tracker.list_open_prs().await {
            Ok(prs) => prs,
            Err(e) => {
                warn!(project = %project_id, error = %e, "failed to list open PRs for gate reconciliation");
                return Ok(());
            }
        };

        for pr in prs {
            if pr.head_sha.is_empty() {
                continue;
            }

            let statuses = match tracker
                .list_commit_statuses(&gitea_cfg.owner, &gitea_cfg.repo, &pr.head_sha)
                .await
            {
                Ok(s) => s,
                Err(e) => {
                    warn!(
                        project = %project_id,
                        pr = pr.number,
                        sha = %pr.head_sha,
                        error = %e,
                        "failed to list commit statuses"
                    );
                    continue;
                }
            };

            let head_statuses: Vec<pr_gate::CommitStatusSummary> = statuses
                .into_iter()
                .map(|s| pr_gate::CommitStatusSummary {
                    context: s.context,
                    state: pr_gate::CommitStatusState::from_api_str(&s.state),
                    created_at_unix: s.created_at.and_then(|ts| ts.parse::<i64>().ok()),
                })
                .collect();

            let snapshot = pr_gate::PrGateSnapshot {
                pr_number: pr.number,
                head_sha: pr.head_sha.clone(),
                base_branch: pr.base_ref.clone(),
                required_contexts: required_contexts.clone(),
                head_statuses,
                now_unix: chrono::Utc::now().timestamp(),
            };

            let decision = pr_gate::reconcile_pr_gate(&snapshot);

            match &decision {
                pr_gate::PrGateDecision::ReadyForPolicy => {
                    tracing::debug!(
                        project = %project_id,
                        pr = pr.number,
                        "PR gate: all required contexts green"
                    );
                }
                pr_gate::PrGateDecision::EnqueueMissingChecks { missing } => {
                    tracing::info!(
                        project = %project_id,
                        pr = pr.number,
                        missing = ?missing,
                        "PR gate: missing required contexts"
                    );
                }
                pr_gate::PrGateDecision::AwaitingChecks { pending } => {
                    tracing::debug!(
                        project = %project_id,
                        pr = pr.number,
                        pending = ?pending,
                        "PR gate: awaiting pending checks"
                    );
                }
                pr_gate::PrGateDecision::BlockedByFailedChecks { failed } => {
                    let key =
                        pr_gate::remediation_key(project_id, pr.number, &pr.head_sha, &decision);
                    tracing::warn!(
                        project = %project_id,
                        pr = pr.number,
                        failed = ?failed,
                        key = %key,
                        "PR gate: blocked by failed checks"
                    );
                    if let Err(e) = self
                        .open_remediation_issue_if_needed(
                            &tracker,
                            project_id,
                            pr.number,
                            &pr.head_sha,
                            &key,
                            &format!(
                                "PR #{} blocked by failed required contexts: {}",
                                pr.number,
                                failed
                                    .iter()
                                    .map(|(ctx, state)| format!("{ctx}={state}"))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        )
                        .await
                    {
                        warn!(error = %e, "failed to open remediation issue");
                    }
                }
                pr_gate::PrGateDecision::FactoryFault { error } => {
                    let key =
                        pr_gate::remediation_key(project_id, pr.number, &pr.head_sha, &decision);
                    tracing::error!(
                        project = %project_id,
                        pr = pr.number,
                        error = %error,
                        key = %key,
                        "PR gate: factory fault"
                    );
                    if let Err(e) = self
                        .open_remediation_issue_if_needed(
                            &tracker,
                            project_id,
                            pr.number,
                            &pr.head_sha,
                            &key,
                            &format!("PR #{} factory fault: {error}", pr.number),
                        )
                        .await
                    {
                        warn!(error = %e, "failed to open remediation issue");
                    }
                }
            }
        }

        Ok(())
    }

    /// Open a deduplicated remediation issue. Searches for existing open issues
    /// containing the remediation key before creating a new one.
    async fn open_remediation_issue_if_needed(
        &self,
        tracker: &terraphim_tracker::GiteaTracker,
        project_id: &str,
        pr_number: u64,
        head_sha: &str,
        dedup_key: &str,
        body: &str,
    ) -> Result<(), OrchestratorError> {
        let title = format!("[ADF] PR gate remediation: {dedup_key}");
        let full_body = format!(
            "{body}\n\n\
             Project: `{project_id}`\n\
             PR: #{pr_number}\n\
             Head SHA: `{head_sha}`\n\
             Dedup key: `{dedup_key}`\n\n\
             This issue was auto-created by the PR gate reconciler.\
             It will be auto-closed when the gate clears."
        );
        let labels = ["adf", "pr-gate", "status/needs-triage"];

        match tracker
            .create_issue_or_comment(&title, &full_body, &labels, dedup_key)
            .await
        {
            Ok(terraphim_tracker::IssueDedupAction::Created(issue_number)) => {
                tracing::info!(
                    project = %project_id,
                    pr = pr_number,
                    key = %dedup_key,
                    issue = issue_number,
                    "opened PR gate remediation issue"
                );
            }
            Ok(terraphim_tracker::IssueDedupAction::Commented(issue_number)) => {
                tracing::debug!(
                    project = %project_id,
                    pr = pr_number,
                    key = %dedup_key,
                    issue = issue_number,
                    "updated existing PR gate remediation issue"
                );
            }
            Err(e) => {
                return Err(OrchestratorError::Config(format!(
                    "failed to create remediation issue: {e}"
                )));
            }
        }

        Ok(())
    }
}

/// Maximum merge attempts when Gitea returns `405 Please try again later`.
const MERGE_BUSY_MAX_ATTEMPTS: usize = 5;

/// Exponential backoff between transient merge-busy retries (seconds).
const MERGE_BUSY_BACKOFF_SECS: [u64; 5] = [2, 4, 8, 16, 32];

/// Poll rounds per retry attempt while waiting for mergeability to settle.
const MERGE_BUSY_POLLS_PER_ROUND: usize = 3;

/// Merge with bounded retry when Gitea reports mergeability is still computing.
async fn merge_pr_with_transient_retry<T: pr_poller::AutoMergeExecutor + ?Sized>(
    tracker: &T,
    pr_number: u64,
) -> Result<pr_poller::MergeOutcome, String> {
    let mut last_err = String::new();
    for (attempt, delay) in MERGE_BUSY_BACKOFF_SECS.iter().copied().enumerate() {
        match tracker.merge_pr(pr_number).await {
            Ok(outcome) => return Ok(outcome),
            Err(e) => {
                if is_checks_pending_merge_error(&e) {
                    return Err(e);
                }
                if is_merge_busy_error(&e) && attempt + 1 < MERGE_BUSY_MAX_ATTEMPTS {
                    info!(
                        pr_number,
                        attempt,
                        "AutoMerge: Gitea merge busy (Please try again later); polling mergeable state"
                    );
                    match poll_until_merge_ready(tracker, pr_number, attempt).await {
                        Ok(()) => {
                            tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                            last_err = e;
                            continue;
                        }
                        Err(poll_err) => return Err(poll_err),
                    }
                }
                return Err(e);
            }
        }
    }
    Err(if last_err.is_empty() {
        format!("Gitea merge_pull on PR {pr_number}: exhausted transient retry window")
    } else {
        last_err
    })
}

/// Poll `GET /pulls/{n}` until `mergeable == true` and `mergeable_state` is settled.
async fn poll_until_merge_ready<T: pr_poller::AutoMergeExecutor + ?Sized>(
    tracker: &T,
    pr_number: u64,
    attempt: usize,
) -> Result<(), String> {
    let delay = MERGE_BUSY_BACKOFF_SECS.get(attempt).copied().unwrap_or(32);
    let mut last_state = String::from("unknown");
    for _ in 0..MERGE_BUSY_POLLS_PER_ROUND {
        let state = tracker.get_pr_merge_state(pr_number).await?;
        last_state = state.mergeable_state.clone();
        if !state.mergeable && mergeable_state_is_conflicting(&state.mergeable_state) {
            return Err(format!(
                "PR {pr_number} has merge conflict (mergeable_state={})",
                state.mergeable_state
            ));
        }
        if state.mergeable && mergeable_state_is_settled(&state.mergeable_state) {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
    }
    Err(format!(
        "PR {pr_number} mergeable state not settled after polling (last state={last_state})"
    ))
}

/// `true` when Gitea is still computing mergeability (`checking` / `unknown`).
fn mergeable_state_is_settled(state: &str) -> bool {
    !matches!(
        state.trim().to_ascii_lowercase().as_str(),
        "" | "checking" | "unknown"
    )
}

fn mergeable_state_is_conflicting(state: &str) -> bool {
    state.trim().eq_ignore_ascii_case("conflicting")
}

/// Classify a [`pr_poller::AutoMergeExecutor::merge_pr`] error as Gitea's
/// merge-lock-busy transient (`405` + `Please try again later`).
fn is_merge_busy_error(error: &str) -> bool {
    error
        .to_ascii_lowercase()
        .contains("please try again later")
}

/// Classify a [`pr_poller::AutoMergeExecutor::merge_pr`] error as the transient
/// "required status checks not yet successful" condition.
///
/// Gitea rejects a merge against a protected branch whose required status
/// checks are not all green with `405 Method Not Allowed` and the body
/// `{"message":"Not all required status checks successful", ...}`. This is an
/// expected, self-resolving state, NOT a fault a human must investigate, so the
/// AutoMerge handler defers instead of opening an `[ADF]` issue (Gitea
/// terraphim-agents#31).
///
/// Matching is on the specific Gitea message substring (case-insensitive) so a
/// genuine `405` for any other reason (merge style disallowed, branch
/// otherwise protected) still escalates to a human.
fn is_checks_pending_merge_error(error: &str) -> bool {
    error
        .to_ascii_lowercase()
        .contains("not all required status checks successful")
}

#[cfg(test)]
mod tests {
    use super::{
        is_checks_pending_merge_error, is_merge_busy_error, mergeable_state_is_conflicting,
        mergeable_state_is_settled,
    };

    #[test]
    fn classifies_verbatim_gitea_checks_not_green_405() {
        // Exact shape produced by terraphim_tracker::GiteaTracker::merge_pull
        // and seen in issues #28/#30/#31.
        let err = "Gitea merge_pull error 405 Method Not Allowed on PR 27: \
                   {\"message\":\"Not all required status checks successful\",\
                   \"url\":\"https://git.terraphim.cloud/api/swagger\"}";
        assert!(is_checks_pending_merge_error(err));
    }

    #[test]
    fn classification_is_case_insensitive() {
        let err = "NOT ALL REQUIRED STATUS CHECKS SUCCESSFUL";
        assert!(is_checks_pending_merge_error(err));
    }

    #[test]
    fn does_not_classify_merge_conflict_409() {
        let err = "Gitea merge_pull error 409 on PR 303: Please resolve merge conflicts";
        assert!(!is_checks_pending_merge_error(err));
    }

    #[test]
    fn does_not_classify_other_405_reasons() {
        // A 405 for a different protected-branch reason must still escalate.
        let err = "Gitea merge_pull error 405 Method Not Allowed on PR 9: \
                   {\"message\":\"This merge style is not allowed for this repository\"}";
        assert!(!is_checks_pending_merge_error(err));
    }

    #[test]
    fn does_not_classify_empty_error() {
        assert!(!is_checks_pending_merge_error(""));
    }

    #[test]
    fn classifies_verbatim_gitea_please_try_again_later_405() {
        let err = "Gitea merge_pull error 405 Method Not Allowed on PR 2056: \
                   {\"message\":\"Please try again later\",\
                   \"url\":\"https://git.terraphim.cloud/api/swagger\"}";
        assert!(is_merge_busy_error(err));
    }

    #[test]
    fn merge_busy_classification_is_case_insensitive() {
        assert!(is_merge_busy_error("PLEASE TRY AGAIN LATER"));
    }

    #[test]
    fn mergeable_state_settled_excludes_checking_and_unknown() {
        assert!(!mergeable_state_is_settled("checking"));
        assert!(!mergeable_state_is_settled("unknown"));
        assert!(mergeable_state_is_settled("mergeable"));
        assert!(mergeable_state_is_settled("unstable"));
    }

    #[test]
    fn mergeable_state_conflicting_detected() {
        assert!(mergeable_state_is_conflicting("conflicting"));
        assert!(!mergeable_state_is_conflicting("mergeable"));
    }
}
