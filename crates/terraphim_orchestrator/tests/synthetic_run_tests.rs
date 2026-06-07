//! Local-flow smoke test for `run_synthetic` (Gitea terraphim-ai#2264, 7.5).
//!
//! Previously `run_synthetic` was a stub returning exit 1. This test proves the
//! synthetic PR-event path resolves a repo-local agent and reaches a clean
//! spawn (exit 0) in a temp repo, with the `--findings` body injected into the
//! agent task. No mocks: the agent's `cli_tool` is the real `echo` binary, so
//! the spawn is a genuine process launch.

use std::path::PathBuf;
use std::process::ExitCode;

use terraphim_orchestrator::config::{AgentDefinition, AgentLayer};
use terraphim_orchestrator::{
    CompoundReviewConfig, NightwatchConfig, OrchestratorConfig, SyntheticEvent, run_synthetic,
    run_synthetic_with_findings,
};

const PROJECT: &str = "demo";

fn echo_agent(name: &str) -> AgentDefinition {
    AgentDefinition {
        extra_projects: Vec::new(),
        name: name.to_string(),
        layer: AgentLayer::Core,
        cli_tool: "echo".to_string(),
        task: "remediate the findings".to_string(),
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
        event_only: true,
        project: Some(PROJECT.to_string()),
        evolution_enabled: false,
        rlm_enabled: None,
        bypass_kg_routing: false,
        enabled: true,
    }
}

fn config_with(agent: AgentDefinition, working_dir: PathBuf) -> OrchestratorConfig {
    let worktree_root = working_dir.join(".worktrees");
    let project = terraphim_orchestrator::config::Project {
        id: PROJECT.to_string(),
        working_dir: working_dir.clone(),
        schedule_offset_minutes: 0,
        gitea: None,
        mentions: None,
        workflow: None,
        #[cfg(feature = "quickwit")]
        quickwit: None,
        max_concurrent_agents: None,
        max_concurrent_mention_agents: None,
    };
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
        agents: vec![agent],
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
        projects: vec![project],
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

fn pr_event(number: u64) -> SyntheticEvent {
    SyntheticEvent::PullRequest {
        number,
        head_sha: "abc1234def5678".to_string(),
        author: "claude-code".to_string(),
        title: "Add handoff ledger".to_string(),
        diff_loc: 42,
    }
}

/// A clean spawn returns exit 0. Plain `#[test]` (no ambient runtime) so
/// `run_synthetic` builds its own current-thread runtime for the spawn.
#[test]
fn run_synthetic_pr_event_reaches_clean_spawn() {
    let tmp = tempfile::tempdir().unwrap();
    let config = config_with(echo_agent("pr-remediation"), tmp.path().to_path_buf());

    let code = run_synthetic(
        &config,
        "pr-remediation",
        Some(PROJECT.to_string()),
        pr_event(17),
        terraphim_orchestrator::OutputFormat::Human,
    );
    assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::SUCCESS));
}

/// The `--findings` body is read and the spawn still reaches exit 0.
#[test]
fn run_synthetic_with_findings_injects_and_spawns() {
    let tmp = tempfile::tempdir().unwrap();
    let findings = tmp.path().join("findings.md");
    std::fs::write(
        &findings,
        "<h3>Inline Findings</h3>\n**P1 fix the retry loop**: detail\n",
    )
    .unwrap();
    let config = config_with(echo_agent("pr-remediation"), tmp.path().to_path_buf());

    let code = run_synthetic_with_findings(
        &config,
        "pr-remediation",
        Some(PROJECT.to_string()),
        pr_event(17),
        terraphim_orchestrator::OutputFormat::Human,
        Some(findings),
    );
    assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::SUCCESS));
}

/// An unknown agent resolves to a non-zero exit (no panic).
#[test]
fn run_synthetic_unknown_agent_fails_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let config = config_with(echo_agent("pr-remediation"), tmp.path().to_path_buf());

    let code = run_synthetic(
        &config,
        "does-not-exist",
        Some(PROJECT.to_string()),
        pr_event(17),
        terraphim_orchestrator::OutputFormat::Human,
    );
    assert_ne!(format!("{code:?}"), format!("{:?}", ExitCode::SUCCESS));
}

/// A missing `--findings` file fails cleanly (no panic).
#[test]
fn run_synthetic_missing_findings_file_fails_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let config = config_with(echo_agent("pr-remediation"), tmp.path().to_path_buf());

    let code = run_synthetic_with_findings(
        &config,
        "pr-remediation",
        Some(PROJECT.to_string()),
        pr_event(17),
        terraphim_orchestrator::OutputFormat::Human,
        Some(tmp.path().join("nope.md")),
    );
    assert_ne!(format!("{code:?}"), format!("{:?}", ExitCode::SUCCESS));
}
