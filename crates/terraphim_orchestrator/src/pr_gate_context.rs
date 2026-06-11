//! Native PR gate evidence construction.
//!
//! This module prepares bounded, deterministic context for PR gate producers.
//! It deliberately does not post comments, statuses, or invoke shell scripts.

use std::path::Path;

use terraphim_automata::{compute_concepts_matched, thesaurus_from_terms};
use terraphim_types::RoleName;
use tokio::process::Command;

use crate::pr_dispatch::ReviewPrRequest;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrGateEvidenceLimits {
    pub max_diff_lines: usize,
    pub max_issue_chars: usize,
    pub max_context_chunks: usize,
    pub max_context_chars: usize,
}

impl Default for PrGateEvidenceLimits {
    fn default() -> Self {
        Self {
            max_diff_lines: 1_200,
            max_issue_chars: 6_000,
            max_context_chunks: 8,
            max_context_chars: 12_000,
        }
    }
}

/// Coarse PR change classification used to calibrate gate instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrChangeKind {
    /// No changed-file list available.
    Unknown,
    /// Only documentation or markdown artefacts.
    DocOnly,
    /// Only configuration/agent template files (TOML, JSON, ADF setup).
    ConfigOnly,
    /// Configuration and documentation only — no application source code.
    Infrastructure,
    /// Contains application or library source code.
    Code,
}

impl PrChangeKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::DocOnly => "doc_only",
            Self::ConfigOnly => "config_only",
            Self::Infrastructure => "infrastructure",
            Self::Code => "code",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrGateEvidencePack {
    pub pr_number: u64,
    pub project: String,
    pub title: String,
    pub author: String,
    pub head_sha: String,
    pub diff_loc: u32,
    pub changed_files: Vec<String>,
    pub diff_excerpt: String,
    pub linked_issue: Option<LinkedIssueEvidence>,
    pub matched_concepts: Vec<String>,
    pub relevant_context: Vec<RelevantContextChunk>,
    pub change_kind: PrChangeKind,
    /// True when diff evidence was bounded (line cap) for prompt size.
    pub evidence_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedIssueEvidence {
    pub number: u64,
    pub title: String,
    pub body_excerpt: String,
    pub acceptance_criteria: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelevantContextChunk {
    pub source: String,
    pub reason: String,
    pub text: String,
}

#[derive(Debug, thiserror::Error)]
pub enum PrGateContextError {
    #[error("git command failed: {0}")]
    Git(String),
}

pub async fn build_pr_gate_evidence_pack(
    req: &ReviewPrRequest,
    working_dir: Option<&Path>,
    limits: PrGateEvidenceLimits,
) -> Result<PrGateEvidencePack, PrGateContextError> {
    let git_evidence = match working_dir {
        Some(path) => collect_git_evidence(path, req, &limits).await?,
        None => GitEvidence::unavailable("no working directory provided"),
    };

    let linked_issue = extract_issue_number(&req.title).map(|number| LinkedIssueEvidence {
        number,
        title: format!("Issue #{number}"),
        body_excerpt: String::new(),
        acceptance_criteria: Vec::new(),
    });

    let text_for_matching = format!(
        "{}\n{}\n{}\n{}",
        req.project,
        req.title,
        git_evidence.changed_files.join("\n"),
        git_evidence.diff_excerpt
    );

    let change_kind = classify_pr_change(&git_evidence.changed_files);

    Ok(PrGateEvidencePack {
        pr_number: req.pr_number,
        project: req.project.clone(),
        title: req.title.clone(),
        author: req.author_login.clone(),
        head_sha: req.head_sha.clone(),
        diff_loc: req.diff_loc,
        changed_files: git_evidence.changed_files,
        diff_excerpt: git_evidence.diff_excerpt.clone(),
        linked_issue,
        matched_concepts: extract_builtin_concepts(&text_for_matching),
        relevant_context: Vec::new(),
        change_kind,
        evidence_truncated: git_evidence.evidence_truncated,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GitEvidence {
    changed_files: Vec<String>,
    diff_excerpt: String,
    evidence_truncated: bool,
}

impl GitEvidence {
    fn unavailable(reason: &str) -> Self {
        Self {
            changed_files: Vec::new(),
            diff_excerpt: format!("Diff unavailable: {reason}"),
            evidence_truncated: false,
        }
    }
}

async fn collect_git_evidence(
    working_dir: &Path,
    req: &ReviewPrRequest,
    limits: &PrGateEvidenceLimits,
) -> Result<GitEvidence, PrGateContextError> {
    let pr_ref = format!("pull/{}/head:refs/adf/pr-{}", req.pr_number, req.pr_number);
    fetch_first_available(working_dir, &["origin", "gitea"], &pr_ref, req.pr_number).await;
    if let Some(branch_ref) = build_head_branch_refspec(&req.head_ref, req.pr_number) {
        fetch_first_available(
            working_dir,
            &["origin", "gitea"],
            &branch_ref,
            req.pr_number,
        )
        .await;
    }
    fetch_first_available(
        working_dir,
        &["origin", "gitea"],
        "main:refs/adf/base-main",
        req.pr_number,
    )
    .await;

    let pr_branch = format!("refs/adf/pr-{}", req.pr_number);
    let ranges = build_diff_ranges(&pr_branch, &req.head_sha);
    let mut last_error = None;
    for range in ranges {
        match git_output(working_dir, &["diff", "--no-ext-diff", &range]).await {
            Ok(diff) if !diff.trim().is_empty() => {
                let (diff_excerpt, evidence_truncated) =
                    limit_lines_with_truncation_flag(&diff, limits.max_diff_lines);
                return Ok(GitEvidence {
                    changed_files: extract_changed_files(&diff),
                    diff_excerpt,
                    evidence_truncated,
                });
            }
            Ok(_) => {
                last_error = Some(format!("git diff {range} returned no changes"));
            }
            Err(e) => {
                last_error = Some(e.to_string());
            }
        }
    }

    Ok(GitEvidence {
        changed_files: Vec::new(),
        diff_excerpt: format!(
            "Diff unavailable: {}",
            last_error.unwrap_or_else(|| "no usable git diff range".to_string())
        ),
        evidence_truncated: false,
    })
}

fn is_safe_head_ref(head_ref: &str) -> bool {
    !head_ref.trim().is_empty() && !head_ref.contains(':') && !head_ref.starts_with('-')
}

fn build_head_branch_refspec(head_ref: &str, pr_number: u64) -> Option<String> {
    is_safe_head_ref(head_ref).then(|| format!("refs/heads/{head_ref}:refs/adf/pr-{pr_number}"))
}

async fn fetch_first_available(
    working_dir: &Path,
    remotes: &[&str],
    refspec: &str,
    pr_number: u64,
) {
    for remote in remotes {
        let output = Command::new("git")
            .current_dir(working_dir)
            .args(["fetch", remote, refspec])
            .output()
            .await;

        match output {
            Ok(output) if output.status.success() => return,
            Ok(output) => {
                tracing::debug!(
                    stderr = %String::from_utf8_lossy(&output.stderr),
                    remote,
                    refspec,
                    pr_number,
                    "native PR gate fetch failed; trying next remote"
                );
            }
            Err(e) => {
                tracing::debug!(
                    error = %e,
                    remote,
                    refspec,
                    pr_number,
                    "native PR gate fetch errored; trying next remote"
                );
            }
        }
    }
}

fn build_diff_ranges(pr_branch: &str, head_sha: &str) -> Vec<String> {
    [
        format!("refs/adf/base-main...{pr_branch}"),
        format!("origin/main...{pr_branch}"),
        format!("main...{pr_branch}"),
        format!("refs/adf/base-main...{head_sha}"),
        format!("origin/main...{head_sha}"),
        format!("main...{head_sha}"),
        format!("refs/adf/base-main..{pr_branch}"),
        format!("refs/adf/base-main..{head_sha}"),
        format!("origin/main..{pr_branch}"),
        format!("origin/main..{head_sha}"),
    ]
    .into_iter()
    .collect()
}

async fn git_output(working_dir: &Path, args: &[&str]) -> Result<String, PrGateContextError> {
    let output = Command::new("git")
        .current_dir(working_dir)
        .args(args)
        .output()
        .await
        .map_err(|e| PrGateContextError::Git(e.to_string()))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        Err(PrGateContextError::Git(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ))
    }
}

pub fn extract_changed_files(diff: &str) -> Vec<String> {
    let mut files = Vec::new();
    for line in diff.lines() {
        if let Some(path) = line.strip_prefix("diff --git a/")
            && let Some((_, right)) = path.split_once(" b/")
        {
            let candidate = right.trim().to_string();
            if !files.contains(&candidate) {
                files.push(candidate);
            }
        }
    }
    files
}

pub fn extract_issue_number(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    for index in 0..bytes.len() {
        if bytes[index] == b'#' {
            let digits: String = text[index + 1..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(number) = digits.parse::<u64>() {
                return Some(number);
            }
        }
    }
    None
}

pub fn limit_lines(text: &str, max_lines: usize) -> String {
    limit_lines_with_truncation_flag(text, max_lines).0
}

pub fn limit_lines_with_truncation_flag(text: &str, max_lines: usize) -> (String, bool) {
    let mut lines = text.lines();
    let mut out = lines
        .by_ref()
        .take(max_lines)
        .collect::<Vec<_>>()
        .join("\n");
    let truncated = lines.next().is_some();
    if truncated {
        out.push_str("\n[diff truncated]");
    }
    (out, truncated)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChangedFileCategory {
    Doc,
    Config,
    Code,
}

fn categorize_changed_file(path: &str) -> ChangedFileCategory {
    let lower = path.to_lowercase();
    if lower.ends_with(".md")
        || lower.ends_with(".txt")
        || lower.ends_with(".rst")
        || lower.starts_with("docs/")
        || lower.contains("/docs/")
    {
        return ChangedFileCategory::Doc;
    }
    if lower.ends_with(".toml")
        || lower.ends_with(".json")
        || lower.ends_with(".yaml")
        || lower.ends_with(".yml")
        || lower.starts_with("scripts/adf-setup/")
        || lower.contains("/adf-setup/")
    {
        return ChangedFileCategory::Config;
    }
    ChangedFileCategory::Code
}

pub fn classify_pr_change(changed_files: &[String]) -> PrChangeKind {
    if changed_files.is_empty() {
        return PrChangeKind::Unknown;
    }

    let mut has_code = false;
    let mut has_config = false;
    let mut has_doc = false;

    for file in changed_files {
        match categorize_changed_file(file) {
            ChangedFileCategory::Code => has_code = true,
            ChangedFileCategory::Config => has_config = true,
            ChangedFileCategory::Doc => has_doc = true,
        }
    }

    if has_code {
        PrChangeKind::Code
    } else if has_config && has_doc {
        PrChangeKind::Infrastructure
    } else if has_config {
        PrChangeKind::ConfigOnly
    } else if has_doc {
        PrChangeKind::DocOnly
    } else {
        PrChangeKind::Unknown
    }
}

fn extract_builtin_concepts(text: &str) -> Vec<String> {
    let terms = [
        "PrGateResult",
        "branch protection",
        "Gitea",
        "orchestrator",
        "validation",
        "verification",
        "review",
        "status",
        "timeout",
        "native runner",
        "knowledge graph",
    ];
    let role = RoleName::new("ADF PR Gate");
    let thesaurus = thesaurus_from_terms(&role, terms.iter().copied());
    let mut concepts = compute_concepts_matched(text, &thesaurus);
    concepts.sort();
    concepts.dedup();
    concepts
}

pub fn fallback_evidence_pack(req: &ReviewPrRequest, reason: &str) -> PrGateEvidencePack {
    PrGateEvidencePack {
        pr_number: req.pr_number,
        project: req.project.clone(),
        title: req.title.clone(),
        author: req.author_login.clone(),
        head_sha: req.head_sha.clone(),
        diff_loc: req.diff_loc,
        changed_files: Vec::new(),
        diff_excerpt: format!("Diff unavailable: {reason}"),
        linked_issue: extract_issue_number(&req.title).map(|number| LinkedIssueEvidence {
            number,
            title: format!("Issue #{number}"),
            body_excerpt: String::new(),
            acceptance_criteria: Vec::new(),
        }),
        matched_concepts: extract_builtin_concepts(&req.title),
        relevant_context: Vec::new(),
        change_kind: PrChangeKind::Unknown,
        evidence_truncated: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_changed_files_from_git_diff_headers() {
        let diff = "diff --git a/src/lib.rs b/src/lib.rs\nindex 1..2\ndiff --git a/README.md b/README.md\n";
        assert_eq!(
            extract_changed_files(diff),
            vec!["src/lib.rs".to_string(), "README.md".to_string()]
        );
    }

    #[test]
    fn extract_issue_number_from_title() {
        assert_eq!(extract_issue_number("Fix #2334: native gates"), Some(2334));
        assert_eq!(extract_issue_number("No issue here"), None);
    }

    #[test]
    fn limit_lines_marks_truncation() {
        let limited = limit_lines("a\nb\nc", 2);
        assert_eq!(limited, "a\nb\n[diff truncated]");
    }

    #[test]
    fn limit_lines_with_truncation_flag_reports_flag() {
        let (text, truncated) = limit_lines_with_truncation_flag("a\nb\nc", 2);
        assert!(truncated);
        assert!(text.contains("[diff truncated]"));
        let (_, not_truncated) = limit_lines_with_truncation_flag("a\nb", 3);
        assert!(!not_truncated);
    }

    #[test]
    fn classify_pr_change_detects_config_only_toml() {
        let files = vec![
            "scripts/adf-setup/agents/pr-reviewer.toml".to_string(),
            "scripts/adf-setup/agents/pr-validator.toml".to_string(),
        ];
        assert_eq!(classify_pr_change(&files), PrChangeKind::ConfigOnly);
    }

    #[test]
    fn classify_pr_change_detects_doc_only() {
        let files = vec!["docs/adf/operations.md".to_string()];
        assert_eq!(classify_pr_change(&files), PrChangeKind::DocOnly);
    }

    #[test]
    fn classify_pr_change_detects_code_changes() {
        let files = vec!["crates/terraphim_orchestrator/src/lib.rs".to_string()];
        assert_eq!(classify_pr_change(&files), PrChangeKind::Code);
    }

    #[test]
    fn classify_pr_change_detects_infrastructure_mix() {
        let files = vec![
            "scripts/adf-setup/agents/pr-reviewer.toml".to_string(),
            ".docs/adf/2334/validation-report.md".to_string(),
        ];
        assert_eq!(classify_pr_change(&files), PrChangeKind::Infrastructure);
    }

    #[test]
    fn build_diff_ranges_prefers_fetched_base_and_pr_refs() {
        let ranges = build_diff_ranges("refs/adf/pr-2318", "abc123");
        assert_eq!(ranges[0], "refs/adf/base-main...refs/adf/pr-2318");
        assert!(ranges.contains(&"origin/main...refs/adf/pr-2318".to_string()));
        assert!(ranges.contains(&"refs/adf/base-main..abc123".to_string()));
    }

    #[test]
    fn fallback_pack_uses_automata_concept_matching() {
        let req = ReviewPrRequest {
            pr_number: 1,
            project: "terraphim-ai".to_string(),
            head_sha: "abc".to_string(),
            head_ref: "task/2334-native-gates".to_string(),
            author_login: "alice".to_string(),
            title: "Fix #2334: PrGateResult validation timeout".to_string(),
            diff_loc: 10,
        };
        let pack = fallback_evidence_pack(&req, "test");
        assert!(pack.matched_concepts.contains(&"validation".to_string()));
        assert!(pack.matched_concepts.contains(&"timeout".to_string()));
        assert_eq!(pack.linked_issue.as_ref().map(|i| i.number), Some(2334));
    }

    #[test]
    fn build_head_branch_refspec_rejects_unsafe_refs() {
        assert_eq!(
            build_head_branch_refspec("task/2301-pr-gate-result-contract", 2318),
            Some("refs/heads/task/2301-pr-gate-result-contract:refs/adf/pr-2318".to_string())
        );
        assert_eq!(build_head_branch_refspec("", 2318), None);
        assert_eq!(
            build_head_branch_refspec("--upload-pack=/bin/sh", 2318),
            None
        );
        assert_eq!(build_head_branch_refspec("feature:x", 2318), None);
    }
}
