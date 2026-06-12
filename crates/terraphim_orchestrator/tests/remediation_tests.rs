//! Integration tests for the bounded autonomous PR remediation loop
//! (Gitea terraphim-ai#2264).
//!
//! These tests drive [`AgentOrchestrator::poll_pending_reviews_for_project`]
//! through the REAL `GiteaPrTracker` + `OutputPoster` against an in-process
//! fake-Gitea axum server (the M1/#2185 pattern). There are NO mocks: the
//! orchestrator's concrete HTTP poster posts the `@adf:pr-remediation` trigger
//! comment to the fake server over real HTTP, and the test reads the server's
//! captured comment log to assert behaviour.
//!
//! The handler posts via the concrete [`terraphim_orchestrator::OutputPoster`],
//! which has no in-memory seam, so the design's "extend InMemoryPrTracker"
//! plan is realised here with a real fake-Gitea server instead -- a more
//! faithful, still mock-free, integration surface that also covers the
//! reviewer-misclassification regression (7.3) and the end-to-end cycle (7.4).
//!
//! Covered:
//! - One CONDITIONAL verdict -> exactly one `@adf:pr-remediation` comment with
//!   the verbatim Findings excerpt (7.2).
//! - Re-polling the same head SHA -> no second dispatch (per-SHA idempotency).
//! - A new SHA with improved (still < min) confidence -> one more dispatch.
//! - A new SHA with same/lower confidence -> early escalation, no dispatch.
//! - `max_remediation_attempts` exhausted across SHAs -> escalation.
//! - A later SHA with confidence >= min -> AutoMerge enqueued (loop exits up).
//! - Reviewer-misclassification regression: the trigger + escalation comments
//!   are NOT treated as pr-reviewer comments (7.3).
//! - End-to-end: below-threshold dispatches; improved verdict enqueues
//!   AutoMerge (7.4).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use terraphim_orchestrator::config::GiteaOutputConfig;
use terraphim_orchestrator::config::{AgentDefinition, AgentLayer, AutoMergeConfig};
use terraphim_orchestrator::pr_poller::{
    GiteaPrTracker, PrComment, is_pr_reviewer_comment, latest_reviewer_comment,
};
use terraphim_orchestrator::pr_review::AutoMergeCriteria;
use terraphim_orchestrator::{
    AgentOrchestrator, CompoundReviewConfig, NightwatchConfig, OrchestratorConfig,
};

const PROJECT: &str = "alpha";
const OWNER: &str = "terraphim";
const REPO: &str = "demo";
const PR_REVIEWER: &str = "pr-reviewer";
/// Login the fake server records for orchestrator-posted comments. Not the
/// pr-reviewer login, so trigger/escalation comments are excluded by
/// `is_pr_reviewer_comment`.
const ORCH_LOGIN: &str = "adf-orchestrator";

// -------------------------------------------------------------------------
// Fake Gitea server (no mocks; a real axum app over a real TCP socket).
// -------------------------------------------------------------------------

#[derive(Clone, Default)]
struct ServerState {
    inner: Arc<Mutex<ServerInner>>,
}

#[derive(Default)]
struct ServerInner {
    /// Open PRs keyed by number: (author, head_sha, base_ref, diff_loc).
    prs: HashMap<u64, PrRow>,
    /// Comments per issue/PR number, in insertion order.
    comments: HashMap<u64, Vec<CommentRow>>,
    /// Statuses keyed by head SHA: (context, state).
    statuses: HashMap<String, Vec<(String, String)>>,
    /// Monotonic comment id.
    next_comment_id: u64,
    /// Numbers that have been merged (for the e2e merge path).
    merged: Vec<u64>,
}

#[derive(Clone)]
struct PrRow {
    author: String,
    head_sha: String,
    base_ref: String,
    diff_loc: u32,
    title: String,
}

#[derive(Clone)]
struct CommentRow {
    id: u64,
    login: String,
    body: String,
    updated_at: String,
}

impl ServerState {
    fn add_pr(&self, number: u64, row: PrRow) {
        self.inner.lock().unwrap().prs.insert(number, row);
    }

    fn add_comment(&self, number: u64, login: &str, body: &str, updated_at: &str) {
        let mut g = self.inner.lock().unwrap();
        g.next_comment_id += 1;
        let id = g.next_comment_id;
        g.comments.entry(number).or_default().push(CommentRow {
            id,
            login: login.to_string(),
            body: body.to_string(),
            updated_at: updated_at.to_string(),
        });
    }

    fn set_pr_head(&self, number: u64, head_sha: &str) {
        if let Some(pr) = self.inner.lock().unwrap().prs.get_mut(&number) {
            pr.head_sha = head_sha.to_string();
        }
    }

    /// All comments posted to `number` whose body contains `needle`.
    fn comments_containing(&self, number: u64, needle: &str) -> Vec<String> {
        self.inner
            .lock()
            .unwrap()
            .comments
            .get(&number)
            .map(|v| {
                v.iter()
                    .filter(|c| c.body.contains(needle))
                    .map(|c| c.body.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Fleet-wide count of comments across ALL PRs whose body contains
    /// `needle` (used by the per-tick cap test, Gitea terraphim-ai#2285).
    fn total_comments_containing(&self, needle: &str) -> usize {
        self.inner
            .lock()
            .unwrap()
            .comments
            .values()
            .flat_map(|v| v.iter())
            .filter(|c| c.body.contains(needle))
            .count()
    }

    fn all_comments(&self, number: u64) -> Vec<PrComment> {
        self.inner
            .lock()
            .unwrap()
            .comments
            .get(&number)
            .map(|v| {
                v.iter()
                    .map(|c| PrComment {
                        id: c.id,
                        user_login: c.login.clone(),
                        body: c.body.clone(),
                        updated_at: c.updated_at.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

async fn list_pulls(State(st): State<ServerState>) -> Json<Value> {
    let g = st.inner.lock().unwrap();
    let arr: Vec<Value> = g
        .prs
        .iter()
        .filter(|(n, _)| !g.merged.contains(n))
        .map(|(n, pr)| {
            json!({
                "number": n,
                "user": { "login": pr.author },
                "head": { "sha": pr.head_sha, "ref": "feature" },
                "base": { "sha": "basesha", "ref": pr.base_ref },
                "additions": pr.diff_loc,
                "deletions": 0,
            })
        })
        .collect();
    Json(Value::Array(arr))
}

async fn get_pull(
    State(st): State<ServerState>,
    Path((_o, _r, n)): Path<(String, String, u64)>,
) -> Json<Value> {
    let g = st.inner.lock().unwrap();
    let pr = g.prs.get(&n).cloned();
    match pr {
        Some(pr) => Json(json!({
            "number": n,
            "title": pr.title,
            "merge_commit_sha": "mergedsha123456",
            "head": { "sha": pr.head_sha },
        })),
        None => Json(json!({ "number": n, "title": "", "merge_commit_sha": "" })),
    }
}

async fn list_comments(
    State(st): State<ServerState>,
    Path((_o, _r, n)): Path<(String, String, u64)>,
) -> Json<Value> {
    let g = st.inner.lock().unwrap();
    let arr: Vec<Value> = g
        .comments
        .get(&n)
        .map(|v| {
            v.iter()
                .map(|c| {
                    json!({
                        "id": c.id,
                        "body": c.body,
                        "user": { "login": c.login },
                        "created_at": c.updated_at,
                        "updated_at": c.updated_at,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Json(Value::Array(arr))
}

async fn post_comment(
    State(st): State<ServerState>,
    Path((_o, _r, n)): Path<(String, String, u64)>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let text = body
        .get("body")
        .and_then(|b| b.as_str())
        .unwrap_or("")
        .to_string();
    let id;
    {
        let mut g = st.inner.lock().unwrap();
        g.next_comment_id += 1;
        id = g.next_comment_id;
        g.comments.entry(n).or_default().push(CommentRow {
            id,
            login: ORCH_LOGIN.to_string(),
            body: text.clone(),
            updated_at: "2026-02-01T00:00:00Z".to_string(),
        });
    }
    Json(json!({
        "id": id,
        "body": text,
        "user": { "login": ORCH_LOGIN },
        "created_at": "2026-02-01T00:00:00Z",
        "updated_at": "2026-02-01T00:00:00Z",
    }))
}

async fn list_statuses(
    State(st): State<ServerState>,
    Path((_o, _r, sha)): Path<(String, String, String)>,
) -> Json<Value> {
    let g = st.inner.lock().unwrap();
    let arr: Vec<Value> = g
        .statuses
        .get(&sha)
        .map(|v| {
            v.iter()
                .map(|(ctx, state)| {
                    json!({
                        "context": ctx,
                        "status": state,
                        "created_at": "2026-02-01T00:00:00Z",
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Json(Value::Array(arr))
}

async fn merge_pull(
    State(st): State<ServerState>,
    Path((_o, _r, n)): Path<(String, String, u64)>,
) -> Json<Value> {
    st.inner.lock().unwrap().merged.push(n);
    Json(json!({}))
}

/// Start the fake server on an ephemeral port and return its base URL.
async fn start_server(st: ServerState) -> String {
    let app = Router::new()
        .route("/api/v1/repos/{owner}/{repo}/pulls", get(list_pulls))
        .route("/api/v1/repos/{owner}/{repo}/pulls/{n}", get(get_pull))
        .route(
            "/api/v1/repos/{owner}/{repo}/pulls/{n}/merge",
            post(merge_pull),
        )
        .route(
            "/api/v1/repos/{owner}/{repo}/issues/{n}/comments",
            get(list_comments).post(post_comment),
        )
        .route(
            "/api/v1/repos/{owner}/{repo}/commits/{sha}/statuses",
            get(list_statuses),
        )
        .with_state(st);

    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

// -------------------------------------------------------------------------
// Fixtures + orchestrator wiring
// -------------------------------------------------------------------------

/// Structural verdict body with confidence `conf`/5, `p1` P1 findings, and a
/// footer SHA equal to `head` (prefix-matched, so the SHA-bind passes).
fn verdict_body(conf: u8, p1: usize, head: &str) -> String {
    let mut s = format!("<h3>Confidence Score: {conf}/5</h3>\n<h3>Inline Findings</h3>\n");
    for i in 0..p1 {
        s.push_str(&format!(
            "**P1 finding {i} in src/handoff.rs, line {}**: needs a fix\n",
            100 + i
        ));
    }
    s.push_str(&format!(
        "<sub>Last reviewed commit: {head} | Reviews (1)</sub>"
    ));
    s
}

/// A minimal enabled `pr-remediation` AgentDefinition so the Gitea
/// terraphim-ai#2285 scoping gate (`resolve_mention`) resolves. In the
/// legacy-mode `config_for` the `project` field is ignored by the resolver
/// (it matches on name only); in multi-project tests it is set explicitly.
fn pr_remediation_agent() -> AgentDefinition {
    AgentDefinition {
        extra_projects: Vec::new(),
        name: "pr-remediation".to_string(),
        layer: AgentLayer::Core,
        cli_tool: "echo".to_string(),
        task: "fix the findings".to_string(),
        schedule: None,
        model: None,
        default_tier: None,
        capabilities: vec![],
        max_memory_bytes: None,
        budget_monthly_cents: None,
        provider: None,
        persona: None,
        terraphim_role: None,
        skill_chain: vec![],
        sfia_skills: vec![],
        fallback_provider: None,
        fallback_model: None,
        grace_period_secs: None,
        max_cpu_seconds: None,
        pre_check: None,
        gitea_issue: None,
        event_only: false,
        evolution_enabled: false,
        rlm_enabled: None,
        bypass_kg_routing: false,
        enabled: true,
        project: None,
    }
}

fn config_for(base_url: &str) -> OrchestratorConfig {
    // The default fixture ships an enabled pr-remediation agent so the #2285
    // scoping gate resolves and the existing single-PR behaviour is unchanged.
    config_for_with_agents(base_url, vec![pr_remediation_agent()])
}

/// `config_for` plus an explicit `[auto_merge]` block (Gitea
/// terraphim-ai#2285), carrying the per-tick cap, attempt budget and
/// min-confidence knobs.
fn config_for_with_auto_merge(base_url: &str, auto_merge: AutoMergeConfig) -> OrchestratorConfig {
    let mut cfg = config_for(base_url);
    cfg.auto_merge = Some(auto_merge);
    cfg
}

/// Point the process-wide `DeviceStorage` at an isolated, sqlite-backed
/// settings file in a per-run temp dir (Gitea terraphim-ai#2285). Run exactly
/// once for the whole test binary BEFORE any `DeviceStorage::instance()` call
/// (every remediation dispatch persists state, so all configs trigger this).
/// This gives the persistence helpers a real `sqlite` op (memory-only exposes
/// none) WITHOUT touching the developer's real `~/.terraphim` database. No
/// mocks: a real OpenDAL SQLite backend over a real temp file.
fn init_isolated_sqlite_storage() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = tempfile::Builder::new()
            .prefix("adf-remediation-test-")
            .tempdir()
            .unwrap()
            // Leak the temp dir for the lifetime of the process so the sqlite
            // file outlives every test (the binary cleans it up on exit).
            .keep();
        let sqlite_dir = dir.join("sqlite");
        std::fs::create_dir_all(&sqlite_dir).unwrap();
        let db = sqlite_dir.join("terraphim.db");
        let settings = format!(
            "server_hostname = \"127.0.0.1:8000\"\n\
             api_endpoint = \"http://localhost:8000/api\"\n\
             initialized = \"true\"\n\
             default_data_path = \"{data}\"\n\n\
             [profiles.sqlite]\n\
             type = \"sqlite\"\n\
             datadir = \"{sqlite}\"\n\
             connection_string = \"{db}\"\n\
             table = \"terraphim_kv\"\n",
            data = dir.display(),
            sqlite = sqlite_dir.display(),
            db = db.display(),
        );
        // TERRAPHIM_SETTINGS_PATH must point at the DIRECTORY that holds
        // settings.toml (the loader joins "settings.toml" itself).
        let settings_path = dir.join("settings.toml");
        std::fs::write(&settings_path, settings).unwrap();
        // SAFETY: set before any DeviceStorage::instance() in this binary; the
        // Once guarantees a single writer and no concurrent reader yet.
        unsafe {
            std::env::set_var("TERRAPHIM_SETTINGS_PATH", &dir);
        }
    });
}

fn config_for_with_agents(base_url: &str, agents: Vec<AgentDefinition>) -> OrchestratorConfig {
    init_isolated_sqlite_storage();
    let working_dir = tempfile::tempdir().unwrap().keep();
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
        agents,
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
        gitea: Some(GiteaOutputConfig {
            base_url: base_url.to_string(),
            token: "test-token".to_string(),
            owner: OWNER.to_string(),
            repo: REPO.to_string(),
            agent_tokens_path: None,
        }),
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

fn gitea_tracker(base_url: &str) -> GiteaPrTracker {
    let cfg = terraphim_tracker::GiteaConfig {
        base_url: base_url.to_string(),
        token: "test-token".to_string(),
        owner: OWNER.to_string(),
        repo: REPO.to_string(),
        active_states: vec!["open".to_string()],
        terminal_states: vec!["closed".to_string()],
        use_robot_api: false,
        robot_path: std::path::PathBuf::from("/nonexistent/gitea-robot"),
        claim_strategy: terraphim_tracker::gitea::ClaimStrategy::ApiOnly,
    };
    GiteaPrTracker::new(terraphim_tracker::GiteaTracker::new(cfg).unwrap())
}

const TRIGGER: &str = "@adf:pr-remediation";
const ESCALATION: &str = "Autonomous remediation stopped";

fn auto_merge_depth(orch: &AgentOrchestrator) -> u64 {
    orch.dispatcher()
        .stats()
        .by_source
        .get("auto_merge")
        .copied()
        .unwrap_or(0)
}

/// One poll tick against the fake server.
async fn poll(orch: &mut AgentOrchestrator, tracker: &GiteaPrTracker) {
    orch.poll_pending_reviews_for_project(PROJECT, tracker, &AutoMergeCriteria::default(), &[])
        .await;
}

/// One poll tick using a caller-supplied criteria (e.g. a config-driven one
/// with `max_remediation_attempts = 0`). Mirrors how production builds the
/// criteria from the `[auto_merge]` block (Gitea terraphim-ai#2285).
async fn poll_with_criteria(
    orch: &mut AgentOrchestrator,
    tracker: &GiteaPrTracker,
    criteria: &AutoMergeCriteria,
) {
    orch.poll_pending_reviews_for_project(PROJECT, tracker, criteria, &[])
        .await;
}

/// One poll tick against an explicit project id (Gitea terraphim-ai#2285
/// restart test, which uses a unique project key to isolate its persisted
/// state from other tests sharing the same sqlite backend).
async fn poll_project(orch: &mut AgentOrchestrator, project: &str, tracker: &GiteaPrTracker) {
    orch.poll_pending_reviews_for_project(project, tracker, &AutoMergeCriteria::default(), &[])
        .await;
}

/// One poll tick that first clears the 60s PR-poll rate-limiter so the SAME PR
/// can be re-polled within a test without sleeping. The dedupe set and attempt
/// counter (the units under test) persist across these ticks because the same
/// orchestrator instance is reused.
async fn next_tick(orch: &mut AgentOrchestrator, tracker: &GiteaPrTracker) {
    orch.reset_pr_poll_rate_limiter_for_test();
    // Mirror the production per-tick reset (Gitea terraphim-ai#2285): the
    // fleet-wide remediation cap counter is reset at the top of each
    // poll_pending_reviews; the direct-inner-call test path resets it here.
    orch.reset_remediation_tick_counter_for_test();
    poll(orch, tracker).await;
}

// -------------------------------------------------------------------------
// Tests
// -------------------------------------------------------------------------

#[tokio::test]
async fn conditional_verdict_posts_single_trigger_with_verbatim_findings() {
    let st = ServerState::default();
    let head = "2ef451d8aabbcc";
    st.add_pr(
        17,
        PrRow {
            author: "claude-code".into(),
            head_sha: head.into(),
            base_ref: "main".into(),
            diff_loc: 42,
            title: "Add handoff ledger".into(),
        },
    );
    st.add_comment(
        17,
        PR_REVIEWER,
        &verdict_body(3, 1, head),
        "2026-01-02T00:00:00Z",
    );
    let base = start_server(st.clone()).await;

    let mut orch = AgentOrchestrator::new(config_for(&base)).unwrap();
    let tracker = gitea_tracker(&base);
    poll(&mut orch, &tracker).await;

    let triggers = st.comments_containing(17, TRIGGER);
    assert_eq!(triggers.len(), 1, "exactly one trigger comment expected");
    assert!(
        triggers[0].contains("**P1 finding 0 in src/handoff.rs"),
        "trigger must carry the verbatim Inline Findings excerpt: {}",
        triggers[0]
    );
    assert!(triggers[0].contains("attempt 1/3"));
    assert_eq!(
        auto_merge_depth(&orch),
        0,
        "no merge for a below-threshold verdict"
    );
}

#[tokio::test]
async fn same_sha_repoll_does_not_redispatch() {
    let st = ServerState::default();
    let head = "62672e38aabbcc";
    st.add_pr(
        18,
        PrRow {
            author: "claude-code".into(),
            head_sha: head.into(),
            base_ref: "main".into(),
            diff_loc: 42,
            title: "x".into(),
        },
    );
    st.add_comment(
        18,
        PR_REVIEWER,
        &verdict_body(3, 1, head),
        "2026-01-02T00:00:00Z",
    );
    let base = start_server(st.clone()).await;
    let tracker = gitea_tracker(&base);

    // ONE orchestrator, three genuine ticks (rate-limiter cleared each time)
    // against the SAME unchanged head SHA. The per-SHA dedupe set must permit
    // exactly one dispatch for this revision.
    let mut orch = AgentOrchestrator::new(config_for(&base)).unwrap();
    poll(&mut orch, &tracker).await;
    next_tick(&mut orch, &tracker).await;
    next_tick(&mut orch, &tracker).await;
    let triggers = st.comments_containing(18, TRIGGER);
    assert_eq!(
        triggers.len(),
        1,
        "the same head SHA must dispatch remediation exactly once across ticks"
    );
}

#[tokio::test]
async fn improved_confidence_on_new_sha_dispatches_again() {
    let st = ServerState::default();
    let head1 = "aaaa1111bbbb22";
    st.add_pr(
        19,
        PrRow {
            author: "claude-code".into(),
            head_sha: head1.into(),
            base_ref: "main".into(),
            diff_loc: 42,
            title: "x".into(),
        },
    );
    st.add_comment(
        19,
        PR_REVIEWER,
        &verdict_body(3, 1, head1),
        "2026-01-02T00:00:00Z",
    );
    let base = start_server(st.clone()).await;
    let tracker = gitea_tracker(&base);
    let mut orch = AgentOrchestrator::new(config_for(&base)).unwrap();

    // Tick 1 on head1 (conf 3) -> dispatch (attempt 1, last_confidence=3).
    poll(&mut orch, &tracker).await;
    assert_eq!(st.comments_containing(19, TRIGGER).len(), 1);
    assert_eq!(orch.remediation_attempts().count(PROJECT, 19), 1);

    // The fix lands: new head SHA, improved-but-still-below confidence (4/5).
    let head2 = "cccc3333dddd44";
    st.set_pr_head(19, head2);
    st.add_comment(
        19,
        PR_REVIEWER,
        &verdict_body(4, 1, head2),
        "2026-03-02T00:00:00Z",
    );

    // Tick 2 on the SAME orchestrator (state preserved): new SHA + rising
    // confidence passes the not-improving guard and the budget -> one more
    // dispatch (attempt 2).
    next_tick(&mut orch, &tracker).await;
    assert_eq!(
        st.comments_containing(19, TRIGGER).len(),
        2,
        "a new head SHA with improved confidence dispatches one more remediation"
    );
    assert_eq!(orch.remediation_attempts().count(PROJECT, 19), 2);
    assert_eq!(
        orch.remediation_attempts().last_confidence(PROJECT, 19),
        Some(4)
    );
}

#[tokio::test]
async fn not_improving_confidence_escalates() {
    let st = ServerState::default();
    let head1 = "1111aaaa2222bb";
    st.add_pr(
        20,
        PrRow {
            author: "claude-code".into(),
            head_sha: head1.into(),
            base_ref: "main".into(),
            diff_loc: 42,
            title: "x".into(),
        },
    );
    st.add_comment(
        20,
        PR_REVIEWER,
        &verdict_body(3, 1, head1),
        "2026-01-02T00:00:00Z",
    );
    let base = start_server(st.clone()).await;
    let tracker = gitea_tracker(&base);

    // Tick 1: dispatch at conf 3 (records last_confidence=3).
    let mut orch = AgentOrchestrator::new(config_for(&base)).unwrap();
    poll(&mut orch, &tracker).await;
    assert_eq!(st.comments_containing(20, TRIGGER).len(), 1);
    assert_eq!(orch.remediation_attempts().count(PROJECT, 20), 1);

    // The fix lands on a NEW head SHA but confidence did NOT improve (still 3).
    // The confidence-not-improving guard fires BEFORE bumping the counter:
    // escalate (post a mention-free escalation comment), no new trigger.
    let head2 = "2222bbbb3333cc";
    st.set_pr_head(20, head2);
    st.add_comment(
        20,
        PR_REVIEWER,
        &verdict_body(3, 1, head2),
        "2026-03-02T00:00:00Z",
    );
    next_tick(&mut orch, &tracker).await;

    assert_eq!(
        st.comments_containing(20, TRIGGER).len(),
        1,
        "no extra remediation dispatch when confidence is not improving"
    );
    assert_eq!(
        st.comments_containing(20, ESCALATION).len(),
        1,
        "a mention-free escalation comment is posted when confidence stalls"
    );
    assert_eq!(
        orch.remediation_attempts().count(PROJECT, 20),
        1,
        "the not-improving guard must not spend another attempt"
    );
}

#[tokio::test]
async fn budget_exhaustion_escalates() {
    // max_remediation_attempts default is 3. Drive 3 dispatches across 3
    // distinct SHAs with strictly-rising confidence (so the not-improving guard
    // never fires) on a SINGLE orchestrator (attempt counter persists), then a
    // 4th SHA must escalate, not dispatch.
    let st = ServerState::default();
    let shas = [
        "aa1111aa2222",
        "bb3333bb4444",
        "cc5555cc6666",
        "dd7777dd8888",
    ];
    st.add_pr(
        21,
        PrRow {
            author: "claude-code".into(),
            head_sha: shas[0].into(),
            base_ref: "main".into(),
            diff_loc: 42,
            title: "x".into(),
        },
    );
    // Confidences 1,2,3,4 -- strictly rising, all below the default min of 5.
    st.add_comment(
        21,
        PR_REVIEWER,
        &verdict_body(1, 1, shas[0]),
        "2026-01-01T00:00:00Z",
    );
    let base = start_server(st.clone()).await;
    let tracker = gitea_tracker(&base);
    let mut orch = AgentOrchestrator::new(config_for(&base)).unwrap();

    // Tick 1 (attempt 1).
    poll(&mut orch, &tracker).await;
    // Ticks 2 and 3 (attempts 2 and 3) on new SHAs with rising confidence.
    for (i, conf) in [(1usize, 2u8), (2usize, 3u8)] {
        st.set_pr_head(21, shas[i]);
        st.add_comment(
            21,
            PR_REVIEWER,
            &verdict_body(conf, 1, shas[i]),
            &format!("2026-0{}-01T00:00:00Z", i + 2),
        );
        next_tick(&mut orch, &tracker).await;
    }
    assert_eq!(
        st.comments_containing(21, TRIGGER).len(),
        3,
        "three dispatches consume the default budget of 3"
    );
    assert_eq!(orch.remediation_attempts().count(PROJECT, 21), 3);

    // Tick 4: new SHA, rising confidence, but the budget is exhausted ->
    // escalation, no fourth trigger.
    st.set_pr_head(21, shas[3]);
    st.add_comment(
        21,
        PR_REVIEWER,
        &verdict_body(4, 1, shas[3]),
        "2026-05-01T00:00:00Z",
    );
    next_tick(&mut orch, &tracker).await;

    assert_eq!(
        st.comments_containing(21, TRIGGER).len(),
        3,
        "no fourth dispatch once the remediation budget is exhausted"
    );
    assert_eq!(
        st.comments_containing(21, ESCALATION).len(),
        1,
        "budget exhaustion posts a mention-free escalation comment"
    );
}

#[tokio::test]
async fn improved_to_threshold_enqueues_auto_merge() {
    // End-to-end (7.4): a below-threshold verdict dispatches remediation; then
    // a new head SHA with a clean >=min verdict + green statuses enqueues an
    // AutoMerge instead of remediating.
    let st = ServerState::default();
    let head1 = "abcabc123456ff";
    st.add_pr(
        22,
        PrRow {
            author: "claude-code".into(),
            head_sha: head1.into(),
            base_ref: "main".into(),
            diff_loc: 42,
            title: "x".into(),
        },
    );
    st.add_comment(
        22,
        PR_REVIEWER,
        &verdict_body(3, 1, head1),
        "2026-01-02T00:00:00Z",
    );
    let base = start_server(st.clone()).await;

    // Tick 1: below threshold -> remediation dispatched.
    let mut orch = AgentOrchestrator::new(config_for(&base)).unwrap();
    poll(&mut orch, &gitea_tracker(&base)).await;
    assert_eq!(st.comments_containing(22, TRIGGER).len(), 1);
    assert_eq!(auto_merge_depth(&orch), 0);

    // The fix lands: new head SHA, clean 5/5 verdict (no findings), criteria met.
    let head2 = "fedfed654321aa";
    st.set_pr_head(22, head2);
    let clean = format!(
        "<h3>Confidence Score: 5/5</h3>\n<h3>Inline Findings</h3>\n<sub>Last reviewed commit: {head2} | Reviews (2)</sub>"
    );
    st.add_comment(22, PR_REVIEWER, &clean, "2026-04-02T00:00:00Z");

    // Fresh orchestrator (new tick) -> AutoMerge enqueued, no new trigger.
    let mut orch2 = AgentOrchestrator::new(config_for(&base)).unwrap();
    poll(&mut orch2, &gitea_tracker(&base)).await;
    assert_eq!(
        auto_merge_depth(&orch2),
        1,
        "a >=min clean verdict on the new SHA enqueues AutoMerge"
    );
    assert_eq!(
        st.comments_containing(22, TRIGGER).len(),
        1,
        "no further remediation trigger once the verdict clears"
    );
}

#[tokio::test]
async fn trigger_and_escalation_comments_are_not_reviewer_comments() {
    // Reviewer-misclassification regression (7.3): after a dispatch, the
    // orchestrator-posted @adf:pr-remediation trigger comment must NOT be
    // classified as a pr-reviewer comment, and `latest_reviewer_comment` must
    // still return the genuine pr-reviewer verdict.
    let st = ServerState::default();
    let head = "deadbeef001122";
    st.add_pr(
        23,
        PrRow {
            author: "claude-code".into(),
            head_sha: head.into(),
            base_ref: "main".into(),
            diff_loc: 42,
            title: "x".into(),
        },
    );
    st.add_comment(
        23,
        PR_REVIEWER,
        &verdict_body(3, 1, head),
        "2026-01-02T00:00:00Z",
    );
    let base = start_server(st.clone()).await;
    let mut orch = AgentOrchestrator::new(config_for(&base)).unwrap();
    poll(&mut orch, &gitea_tracker(&base)).await;

    // Also inject an escalation-shaped comment to pin both shapes.
    st.add_comment(
        23,
        ORCH_LOGIN,
        &format!("{ESCALATION}: budget exhausted. A human needs to review this PR."),
        "2026-05-02T00:00:00Z",
    );

    let comments = st.all_comments(23);
    let trigger = comments
        .iter()
        .find(|c| c.body.contains(TRIGGER))
        .expect("trigger comment present");
    let escalation = comments
        .iter()
        .find(|c| c.body.contains(ESCALATION))
        .expect("escalation comment present");

    assert!(
        !is_pr_reviewer_comment(trigger),
        "the @adf:pr-remediation trigger must not be a reviewer comment"
    );
    assert!(
        !is_pr_reviewer_comment(escalation),
        "the escalation comment must not be a reviewer comment"
    );

    let latest = latest_reviewer_comment(&comments).expect("a reviewer comment exists");
    assert_eq!(
        latest.user_login, PR_REVIEWER,
        "latest_reviewer_comment must still return the genuine pr-reviewer verdict"
    );
    assert!(latest.body.contains("Confidence Score: 3/5"));
}

// -------------------------------------------------------------------------
// Gitea terraphim-ai#2285: cross-project scoping gate (Step 3).
// -------------------------------------------------------------------------

/// A CONDITIONAL verdict in a project with NO `pr-remediation` agent must
/// produce ZERO `@adf:pr-remediation` trigger comments. This is the scoping
/// gate that contained the #2264 blast radius -- no agent, no dispatch, no
/// noise.
#[tokio::test]
async fn no_agent_project_yields_zero_remediation() {
    let st = ServerState::default();
    let head = "5ca1ab1e000011";
    st.add_pr(
        21,
        PrRow {
            author: "claude-code".into(),
            head_sha: head.into(),
            base_ref: "main".into(),
            diff_loc: 42,
            title: "no-agent project".into(),
        },
    );
    st.add_comment(
        21,
        PR_REVIEWER,
        &verdict_body(3, 1, head),
        "2026-01-02T00:00:00Z",
    );
    let base = start_server(st.clone()).await;

    // Config with NO pr-remediation agent.
    let mut orch = AgentOrchestrator::new(config_for_with_agents(&base, vec![])).unwrap();
    let tracker = gitea_tracker(&base);
    poll(&mut orch, &tracker).await;

    let triggers = st.comments_containing(21, TRIGGER);
    assert!(
        triggers.is_empty(),
        "no pr-remediation agent must yield zero trigger comments, got {}",
        triggers.len()
    );
}

/// Inverse of the scoping test: the SAME CONDITIONAL verdict WITH a
/// `pr-remediation` agent present yields exactly ONE trigger comment (the
/// gate is not over-tight).
#[tokio::test]
async fn agent_present_yields_one_remediation() {
    let st = ServerState::default();
    let head = "5ca1ab1e000022";
    st.add_pr(
        22,
        PrRow {
            author: "claude-code".into(),
            head_sha: head.into(),
            base_ref: "main".into(),
            diff_loc: 42,
            title: "agent present".into(),
        },
    );
    st.add_comment(
        22,
        PR_REVIEWER,
        &verdict_body(3, 1, head),
        "2026-01-02T00:00:00Z",
    );
    let base = start_server(st.clone()).await;

    // config_for ships an enabled pr-remediation agent by default.
    let mut orch = AgentOrchestrator::new(config_for(&base)).unwrap();
    let tracker = gitea_tracker(&base);
    poll(&mut orch, &tracker).await;

    let triggers = st.comments_containing(22, TRIGGER);
    assert_eq!(
        triggers.len(),
        1,
        "agent present must yield exactly one trigger comment"
    );
}

// -------------------------------------------------------------------------
// Gitea terraphim-ai#2285: fleet-wide per-tick dispatch cap (Step 4).
// -------------------------------------------------------------------------

/// A backlog of K=6 below-threshold PRs must NOT all dispatch in a single
/// tick: at most `max_dispatches_per_tick` (here 2) trigger comments are
/// posted fleet-wide per tick, with the remainder draining over subsequent
/// ticks. This is the cold-start stampede guard.
#[tokio::test]
async fn backlog_is_capped_per_tick() {
    let st = ServerState::default();
    // Each PR has a distinct head SHA so per-SHA idempotency never blocks a
    // first dispatch; the only limiter under test is the per-tick cap.
    let prs: [(u64, &str); 6] = [
        (30, "aaa30000"),
        (31, "bbb31000"),
        (32, "ccc32000"),
        (33, "ddd33000"),
        (34, "eee34000"),
        (35, "fff35000"),
    ];
    for (n, sha) in prs {
        st.add_pr(
            n,
            PrRow {
                author: "claude-code".into(),
                head_sha: sha.into(),
                base_ref: "main".into(),
                diff_loc: 42,
                title: format!("pr {n}"),
            },
        );
        st.add_comment(
            n,
            PR_REVIEWER,
            &verdict_body(3, 1, sha),
            "2026-01-02T00:00:00Z",
        );
    }
    let base = start_server(st.clone()).await;
    let tracker = gitea_tracker(&base);

    let cfg = config_for_with_auto_merge(
        &base,
        AutoMergeConfig {
            max_remediation_attempts: 3,
            max_dispatches_per_tick: 2,
            min_confidence: 5,
            ..AutoMergeConfig::default()
        },
    );
    let mut orch = AgentOrchestrator::new(cfg).unwrap();

    // Tick 1: exactly 2 of the 6 dispatch.
    poll(&mut orch, &tracker).await;
    assert_eq!(
        st.total_comments_containing(TRIGGER),
        2,
        "tick 1 must dispatch exactly the per-tick cap (2), not the whole backlog"
    );

    // Tick 2: the next 2 drip through (4 total). The cap is per-tick, not a
    // global ceiling.
    next_tick(&mut orch, &tracker).await;
    assert_eq!(
        st.total_comments_containing(TRIGGER),
        4,
        "tick 2 must dispatch the next 2 (drip continues)"
    );

    // Tick 3: the last 2 drip through (6 total).
    next_tick(&mut orch, &tracker).await;
    assert_eq!(
        st.total_comments_containing(TRIGGER),
        6,
        "tick 3 drains the remaining backlog"
    );
}

/// The `max_remediation_attempts = 0` kill-switch disables the loop: a
/// CONDITIONAL PR yields ZERO trigger comments and exactly one escalation
/// comment, reproducing pre-#2264 escalate-only behaviour.
#[tokio::test]
async fn max_attempts_zero_disables_loop() {
    let st = ServerState::default();
    let head = "0d15ab1ed000";
    st.add_pr(
        36,
        PrRow {
            author: "claude-code".into(),
            head_sha: head.into(),
            base_ref: "main".into(),
            diff_loc: 42,
            title: "kill-switch".into(),
        },
    );
    st.add_comment(
        36,
        PR_REVIEWER,
        &verdict_body(3, 1, head),
        "2026-01-02T00:00:00Z",
    );
    let base = start_server(st.clone()).await;
    let tracker = gitea_tracker(&base);

    // Kill-switch via config; the criteria passed to the inner poll reflects it
    // (production builds the criteria from the same [auto_merge] block).
    let cfg = config_for_with_auto_merge(
        &base,
        AutoMergeConfig {
            max_remediation_attempts: 0,
            max_dispatches_per_tick: 2,
            min_confidence: 5,
            ..AutoMergeConfig::default()
        },
    );
    let criteria = AutoMergeCriteria::from(cfg.auto_merge.as_ref().unwrap());
    let mut orch = AgentOrchestrator::new(cfg).unwrap();

    poll_with_criteria(&mut orch, &tracker, &criteria).await;

    assert_eq!(
        st.comments_containing(36, TRIGGER).len(),
        0,
        "max_remediation_attempts = 0 must dispatch zero triggers"
    );
    assert_eq!(
        st.comments_containing(36, ESCALATION).len(),
        1,
        "the kill-switch escalates on the first tick (pre-#2264 behaviour)"
    );
}

// -------------------------------------------------------------------------
// Gitea terraphim-ai#2285: SQLite-persisted dispatch + attempt state (Step 5).
// -------------------------------------------------------------------------

/// Legacy project id used by the orchestrator in single-project mode
/// (`dispatcher::LEGACY_PROJECT_ID`). The restart test drives the poller with
/// this id so its persisted-state key (`adf/remediation_state/__global__`)
/// does NOT collide with the other tests that poll project "alpha".
const LEGACY_PROJECT: &str = "__global__";

/// A restart must NOT re-dispatch an already-attempted `(project, pr, sha)`.
/// Tick 1 on orchestrator A dispatches one trigger and persists the state to
/// SQLite. A fresh orchestrator B (same persistence) loads that state at
/// startup; re-polling the SAME head SHA dispatches NOTHING. Moving the head
/// SHA forward + raising confidence then dispatches exactly ONE new trigger,
/// proving the loaded attempt count was not reset to zero.
#[tokio::test]
async fn restart_does_not_redispatch_attempted_revision() {
    let st = ServerState::default();
    let head1 = "7e57a47000011a";
    st.add_pr(
        40,
        PrRow {
            author: "claude-code".into(),
            head_sha: head1.into(),
            base_ref: "main".into(),
            diff_loc: 42,
            title: "restart".into(),
        },
    );
    st.add_comment(
        40,
        PR_REVIEWER,
        &verdict_body(2, 1, head1),
        "2026-01-02T00:00:00Z",
    );
    let base = start_server(st.clone()).await;
    let tracker = gitea_tracker(&base);

    // Orchestrator A: tick 1 dispatches one trigger and persists state.
    let mut orch_a = AgentOrchestrator::new(config_for(&base)).unwrap();
    poll_project(&mut orch_a, LEGACY_PROJECT, &tracker).await;
    assert_eq!(
        st.comments_containing(40, TRIGGER).len(),
        1,
        "tick 1 must dispatch exactly one trigger"
    );
    drop(orch_a);

    // Orchestrator B: fresh process state, same persistence backend. Load the
    // persisted remediation state at startup, then re-poll the SAME head SHA.
    let mut orch_b = AgentOrchestrator::new(config_for(&base)).unwrap();
    orch_b.load_remediation_state_for_test().await;
    poll_project(&mut orch_b, LEGACY_PROJECT, &tracker).await;
    assert_eq!(
        st.comments_containing(40, TRIGGER).len(),
        1,
        "a restart must NOT re-dispatch the already-attempted (pr, sha) revision"
    );
    // The attempt count was loaded (1), not reset to 0.
    assert_eq!(
        orch_b.remediation_attempts().count(LEGACY_PROJECT, 40),
        1,
        "the loaded attempt count must survive the restart"
    );

    // Move the head SHA forward + raise confidence (still below min): exactly
    // one NEW trigger dispatches (attempt 2, not a reset to attempt 1).
    let head2 = "7e57a47000022b";
    st.set_pr_head(40, head2);
    st.add_comment(
        40,
        PR_REVIEWER,
        &verdict_body(3, 1, head2),
        "2026-02-02T00:00:00Z",
    );
    orch_b.reset_pr_poll_rate_limiter_for_test();
    orch_b.reset_remediation_tick_counter_for_test();
    poll_project(&mut orch_b, LEGACY_PROJECT, &tracker).await;
    assert_eq!(
        st.comments_containing(40, TRIGGER).len(),
        2,
        "a new head SHA with rising confidence dispatches exactly one new trigger"
    );
    assert_eq!(
        orch_b.remediation_attempts().count(LEGACY_PROJECT, 40),
        2,
        "the attempt count accumulated across the restart (1 -> 2)"
    );
}

// -------------------------------------------------------------------------
// Gitea terraphim-ai#2275: stale-verdict SHA-binding on the auto-merge path.
// -------------------------------------------------------------------------

/// The latest reviewer verdict's `Last reviewed commit:` footer is NOT a prefix
/// of the PR head SHA: the review is stale. The poller must neither enqueue an
/// AutoMerge nor dispatch a remediation trigger -- the head is treated as
/// un-reviewed (`EvaluationOutcome::StaleReview`). A below-threshold verdict is
/// used deliberately so that, were the staleness guard absent, the CONDITIONAL
/// classification would otherwise dispatch remediation; the guard must pre-empt
/// it. (Without the #2275 SHA-bind this would falsely merge/remediate.)
#[tokio::test]
async fn stale_verdict_does_not_auto_merge_or_remediate() {
    let st = ServerState::default();
    // Full 40-char head SHA `Y...`; the verdict footer below reviews a
    // different short SHA `2ef451d8` which is NOT a prefix of the head.
    let head = "abcd1234ef567890aabbccddeeff00112233445566";
    let stale_footer = "2ef451d8";
    assert!(
        !head.starts_with(stale_footer),
        "test precondition: footer must not prefix the head"
    );
    st.add_pr(
        77,
        PrRow {
            author: "claude-code".into(),
            head_sha: head.into(),
            base_ref: "main".into(),
            diff_loc: 42,
            title: "Stale-review guard".into(),
        },
    );
    // Below-threshold verdict (conf 3, one P1) whose footer reviews a stale SHA.
    st.add_comment(
        77,
        PR_REVIEWER,
        &verdict_body(3, 1, stale_footer),
        "2026-01-02T00:00:00Z",
    );
    let base = start_server(st.clone()).await;

    let mut orch = AgentOrchestrator::new(config_for(&base)).unwrap();
    let tracker = gitea_tracker(&base);
    poll(&mut orch, &tracker).await;

    assert_eq!(
        auto_merge_depth(&orch),
        0,
        "a stale verdict (footer SHA != head) must NOT enqueue AutoMerge"
    );
    assert!(
        st.comments_containing(77, TRIGGER).is_empty(),
        "a stale verdict must NOT dispatch a remediation trigger"
    );
    assert!(
        !st.inner.lock().unwrap().merged.contains(&77),
        "a stale verdict must NOT result in a merge"
    );
}

/// Regression: a FRESH verdict whose footer short-SHA is a prefix of the head
/// SHA passes the SHA-bind, so a clean GO verdict still enqueues AutoMerge. This
/// guards against the #2275 staleness gate over-blocking the happy path.
#[tokio::test]
async fn fresh_verdict_enqueues_auto_merge() {
    let st = ServerState::default();
    let head = "2ef451d8aabbccddeeff00112233445566778899";
    // Footer carries the short SHA prefix of the full head.
    let footer = "2ef451d8";
    assert!(head.starts_with(footer));
    st.add_pr(
        78,
        PrRow {
            author: "claude-code".into(),
            head_sha: head.into(),
            base_ref: "main".into(),
            diff_loc: 42,
            title: "Fresh-review happy path".into(),
        },
    );
    // GO verdict: confidence 5/5, no P1 findings -> Merge.
    st.add_comment(
        78,
        PR_REVIEWER,
        &verdict_body(5, 0, footer),
        "2026-01-02T00:00:00Z",
    );
    let base = start_server(st.clone()).await;

    let mut orch = AgentOrchestrator::new(config_for(&base)).unwrap();
    let tracker = gitea_tracker(&base);
    poll(&mut orch, &tracker).await;

    assert_eq!(
        auto_merge_depth(&orch),
        1,
        "a fresh GO verdict whose footer prefix-matches the head must enqueue AutoMerge"
    );
}
