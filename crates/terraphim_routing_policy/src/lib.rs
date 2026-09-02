//! Telemetry-aware model routing policy: the shared scoring formula and the
//! data model it consumes.
//!
//! Extracted from `terraphim_orchestrator::control_plane` (v1.20.2) so that the
//! orchestrator and `terraphim-llm-proxy` rank models by the same rule instead
//! of each carrying its own. Two implementations of "which model is fastest"
//! that disagree are worse than one that is merely imperfect.
//!
//! # The formula
//!
//! ```text
//! score = 0.35·task_fit + 0.25·throughput + 0.20·latency + 0.20·consumption
//! ```
//!
//! with each term normalised to `0.0..=1.0`:
//!
//! - **throughput** — successful completions per second. Note that this is a
//!   *request* rate, not a token rate. That distinction is load-bearing: tokens
//!   per second is a function of the caller's `max_tokens` as much as of the
//!   model, so ranking on it makes a model look slow purely because callers
//!   asked it for short answers.
//! - **latency** — linear over `0..=5000ms`, inverted. A saturating curve (say
//!   `min(1000/ms, 1)`) cannot separate any two models under a second and
//!   crushes everything above one, which is precisely the range that matters.
//! - **consumption** — prefers models that have used less of the session
//!   budget, so load spreads instead of piling onto the current favourite.
//! - **task_fit** — the caller's own confidence that this candidate suits the
//!   task, from knowledge-graph or keyword matching.
//!
//! # Hard filters run before scoring
//!
//! A candidate is rejected outright, never merely down-weighted, when its
//! subscription limit is live, or when its telemetry is stale — except for
//! static and CLI-default candidates, which are the fallback and must remain
//! selectable when nothing has been measured yet.
//!
//! # Deliberately not included
//!
//! The orchestrator's richer `RouteCandidate` carries a provider enum and a CLI
//! tool name. The formula touches neither, so [`PolicyCandidate`] omits both
//! and this crate depends on no Terraphim type crate. Consumers convert their
//! own candidate type in.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[cfg(feature = "persistence")]
mod persist;

/// Maximum staleness in seconds before performance data is considered stale.
pub const DEFAULT_MAX_STALENESS_SECS: u64 = 600;

/// Where a routing candidate came from.
///
/// Load-bearing for policy, not just provenance: [`RouteSource::StaticConfig`]
/// and [`RouteSource::CliDefault`] are exempt from the staleness filter and
/// score a neutral 0.5 when unmeasured, because they are what the system falls
/// back to when there is nothing to measure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouteSource {
    KnowledgeGraph,
    KeywordRouting,
    StaticConfig,
    CombinedKgKeyword,
    CliDefault,
}

impl RouteSource {
    /// Whether this source is a fallback, and therefore exempt from staleness
    /// rejection.
    pub fn is_fallback(self) -> bool {
        matches!(self, RouteSource::StaticConfig | RouteSource::CliDefault)
    }
}

impl std::fmt::Display for RouteSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RouteSource::KnowledgeGraph => write!(f, "KG"),
            RouteSource::KeywordRouting => write!(f, "keyword"),
            RouteSource::StaticConfig => write!(f, "static"),
            RouteSource::CombinedKgKeyword => write!(f, "KG+keyword"),
            RouteSource::CliDefault => write!(f, "CLI default"),
        }
    }
}

/// The minimum a candidate must supply for the formula to rank it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PolicyCandidate {
    /// Model identifier, matched against telemetry by exact string.
    pub model: String,
    /// Where this candidate came from.
    pub source: RouteSource,
    /// Caller's confidence that this candidate fits the task, `0.0..=1.0`.
    pub confidence: f64,
}

impl PolicyCandidate {
    pub fn new(model: impl Into<String>, source: RouteSource, confidence: f64) -> Self {
        Self {
            model: model.into(),
            source,
            confidence,
        }
    }
}

/// Per-model performance over a rolling window.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelPerformanceSnapshot {
    /// Model identifier.
    pub model: String,
    /// Successful completions in the rolling window.
    pub successful_completions: u64,
    /// Failed completions in the rolling window.
    pub failed_completions: u64,
    /// Window duration in seconds.
    pub window_secs: u64,
    /// Throughput: successful completions / window_secs.
    pub throughput: f64,
    /// Average latency in ms over successful completions.
    pub avg_latency_ms: f64,
    /// Success rate (0.0-1.0).
    pub success_rate: f64,
    /// Timestamp of the most recent event.
    pub last_event_at: Option<DateTime<Utc>>,
    /// Whether a subscription limit error was detected for this model.
    pub subscription_limit_reached: bool,
    /// Time when the subscription limit flag should expire.
    pub subscription_limit_expires_at: Option<DateTime<Utc>>,
    /// Average cost per 1K output tokens in USD.
    pub avg_cost_per_1k_tokens: f64,
    /// Whether this model is free (zero cost).
    pub is_free: bool,
}

impl ModelPerformanceSnapshot {
    pub fn empty(model: &str, window_secs: u64) -> Self {
        Self {
            model: model.to_string(),
            successful_completions: 0,
            failed_completions: 0,
            window_secs,
            throughput: 0.0,
            avg_latency_ms: 0.0,
            success_rate: 0.0,
            last_event_at: None,
            subscription_limit_reached: false,
            subscription_limit_expires_at: None,
            avg_cost_per_1k_tokens: 0.0,
            is_free: false,
        }
    }

    /// Whether the newest event is older than `max_staleness_secs`.
    ///
    /// Never observed counts as stale.
    pub fn is_stale(&self, max_staleness_secs: u64) -> bool {
        match self.last_event_at {
            None => true,
            Some(ts) => {
                let now = Utc::now();
                (now - ts).num_seconds().unsigned_abs() > max_staleness_secs
            }
        }
    }

    /// Whether a subscription limit is currently in force.
    pub fn is_subscription_limited(&self) -> bool {
        if !self.subscription_limit_reached {
            return false;
        }
        if let Some(expires) = self.subscription_limit_expires_at {
            Utc::now() < expires
        } else {
            true
        }
    }
}

/// Token usage for one model, or an aggregate.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub completions: u64,
}

/// Token usage across a session or window.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageSnapshot {
    /// Session or window identifier.
    pub id: String,
    /// Start of the window.
    pub window_start: DateTime<Utc>,
    /// End of the window.
    pub window_end: DateTime<Utc>,
    /// Per-model token usage.
    pub by_model: HashMap<String, ModelUsage>,
    /// Aggregate totals.
    pub totals: ModelUsage,
}

/// An exportable set of model performances — the unit that is persisted so
/// routing survives a restart.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySummary {
    /// Unique identifier for this summary.
    pub id: String,
    /// Aggregated model performances at time of export.
    pub model_performances: Vec<ModelPerformanceSnapshot>,
    /// Rolling window duration in seconds.
    pub window_secs: u64,
    /// Timestamp when this summary was exported.
    pub exported_at: DateTime<Utc>,
}

/// Weights and thresholds for the policy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyConfig {
    /// Weight for task fit (KG/keyword match).
    pub task_fit_weight: f64,
    /// Weight for throughput (successful completions / time window).
    pub throughput_weight: f64,
    /// Weight for latency (lower is better).
    pub latency_weight: f64,
    /// Weight for consumption preference (lower recent usage preferred).
    pub consumption_weight: f64,
    /// Maximum staleness in seconds before performance data is stale.
    pub max_staleness_secs: u64,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            task_fit_weight: 0.35,
            throughput_weight: 0.25,
            latency_weight: 0.20,
            consumption_weight: 0.20,
            max_staleness_secs: DEFAULT_MAX_STALENESS_SECS,
        }
    }
}

impl PolicyConfig {
    pub fn new() -> Self {
        Self::default()
    }

    /// Rank purely on measured speed, ignoring task fit and consumption.
    ///
    /// For a caller resolving an alias that *means* "fastest" — there is no
    /// per-task confidence to weigh, and spreading load is not the goal.
    /// Staleness rejection is disabled, because such a caller may probe on a
    /// cadence far longer than the default ten-minute window and would
    /// otherwise reject every reading it owns.
    pub fn speed_only() -> Self {
        Self {
            task_fit_weight: 0.0,
            throughput_weight: 0.5,
            latency_weight: 0.5,
            consumption_weight: 0.0,
            max_staleness_secs: u64::MAX,
        }
    }
}

/// A candidate with its policy score.
#[derive(Debug, Clone)]
pub struct ScoredCandidate {
    pub candidate: PolicyCandidate,
    pub score: f64,
    pub rationale_breakdown: Vec<(String, f64)>,
}

/// Result of applying routing policy to a set of candidates.
#[derive(Debug, Clone)]
pub struct PolicyResult {
    /// Eligible candidates after hard filters, ranked best first.
    pub eligible: Vec<ScoredCandidate>,
    /// Candidates rejected by hard filters, with reasons.
    pub rejected: Vec<(PolicyCandidate, String)>,
}

/// Apply hard filters then soft ranking, returning candidates best first.
///
/// `performance` is looked up by exact model string; `session_usage` and
/// `session_max_tokens` drive the consumption term and may be omitted (pass
/// `None` and `0`) by a caller with no session budget.
pub fn apply(
    candidates: Vec<PolicyCandidate>,
    performance: &HashMap<String, ModelPerformanceSnapshot>,
    session_usage: Option<&UsageSnapshot>,
    session_max_tokens: u64,
    config: &PolicyConfig,
) -> PolicyResult {
    let mut eligible = Vec::new();
    let mut rejected = Vec::new();

    for candidate in candidates {
        let perf = performance.get(&candidate.model);

        if let Some(perf) = perf {
            if perf.is_subscription_limited() {
                let model = candidate.model.clone();
                rejected.push((candidate, format!("subscription limit reached for {model}")));
                continue;
            }

            if !candidate.source.is_fallback() && perf.is_stale(config.max_staleness_secs) {
                let model = candidate.model.clone();
                rejected.push((
                    candidate,
                    format!(
                        "stale performance data for {model} (last event: {:?})",
                        perf.last_event_at
                    ),
                ));
                continue;
            }
        }

        let model_tokens = session_usage
            .and_then(|u| u.by_model.get(&candidate.model))
            .map(|mu| mu.total_tokens)
            .unwrap_or(0);

        let (score, breakdown) =
            score_candidate(&candidate, perf, model_tokens, session_max_tokens, config);

        eligible.push(ScoredCandidate {
            candidate,
            score,
            rationale_breakdown: breakdown,
        });
    }

    eligible.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    PolicyResult { eligible, rejected }
}

/// Score one candidate, returning the total and its per-term breakdown.
pub fn score_candidate(
    candidate: &PolicyCandidate,
    perf: Option<&ModelPerformanceSnapshot>,
    model_tokens: u64,
    session_max_tokens: u64,
    config: &PolicyConfig,
) -> (f64, Vec<(String, f64)>) {
    let task_fit = candidate.confidence;

    let (throughput, latency, consumption) = match perf {
        Some(p) => (
            normalize_throughput(p.throughput),
            normalize_latency(p.avg_latency_ms),
            normalize_consumption(model_tokens, session_max_tokens),
        ),
        None => {
            // Unmeasured. A fallback scores neutral so it remains selectable;
            // anything else scores zero on the measured terms, because an
            // unmeasured non-fallback has not earned a place ahead of one that
            // has been measured.
            if candidate.source.is_fallback() {
                (0.5, 0.5, 0.5)
            } else {
                (0.0, 0.0, 0.5)
            }
        }
    };

    let breakdown = vec![
        ("task_fit".to_string(), config.task_fit_weight * task_fit),
        (
            "throughput".to_string(),
            config.throughput_weight * throughput,
        ),
        ("latency".to_string(), config.latency_weight * latency),
        (
            "consumption".to_string(),
            config.consumption_weight * consumption,
        ),
    ];
    let score = breakdown.iter().map(|(_, v)| v).sum();
    (score, breakdown)
}

/// Normalize throughput to 0.0-1.0.
///
/// Completions per second, capped at 1.0. A *request* rate, not a token rate.
pub fn normalize_throughput(throughput: f64) -> f64 {
    (throughput / 1.0).min(1.0)
}

/// Normalize latency to 0.0-1.0, inverted: 0ms -> 1.0, 5000ms+ -> 0.0.
pub fn normalize_latency(latency_ms: f64) -> f64 {
    if latency_ms <= 0.0 {
        return 1.0;
    }
    (1.0 - latency_ms / 5000.0).max(0.0)
}

/// Normalize consumption preference: lower usage -> higher score.
pub fn normalize_consumption(total_tokens: u64, max_tokens: u64) -> f64 {
    if max_tokens == 0 {
        return 0.5;
    }
    1.0 - (total_tokens as f64 / max_tokens as f64).min(1.0)
}

/// A human-readable rationale for the winner of a policy result.
pub fn generate_rationale(result: &PolicyResult) -> String {
    match result.eligible.first() {
        Some(scored) => format!(
            "{} selected (source: {}, score: {:.3}) from {} eligible, {} rejected",
            scored.candidate.model,
            scored.candidate.source,
            scored.score,
            result.eligible.len(),
            result.rejected.len()
        ),
        None => format!(
            "no eligible candidate; {} rejected by hard filters",
            result.rejected.len()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn perf(model: &str, throughput: f64, latency_ms: f64) -> ModelPerformanceSnapshot {
        ModelPerformanceSnapshot {
            throughput,
            avg_latency_ms: latency_ms,
            success_rate: 1.0,
            successful_completions: 10,
            last_event_at: Some(Utc::now()),
            ..ModelPerformanceSnapshot::empty(model, 3600)
        }
    }

    fn measured(model: &str) -> PolicyCandidate {
        PolicyCandidate::new(model, RouteSource::KnowledgeGraph, 1.0)
    }

    /// The latency curve is linear over 0..5s. A saturating curve cannot
    /// separate two sub-second models, which is the range that matters most.
    #[test]
    fn latency_normalisation_is_linear_and_clamped() {
        assert_eq!(normalize_latency(0.0), 1.0);
        assert!((normalize_latency(2500.0) - 0.5).abs() < 1e-9);
        assert_eq!(normalize_latency(5000.0), 0.0);
        assert_eq!(normalize_latency(19_000.0), 0.0, "clamped, never negative");
        assert!(
            normalize_latency(500.0) > normalize_latency(900.0),
            "must still discriminate below one second"
        );
    }

    /// Throughput is a request rate. Ranking on tokens per second would make a
    /// model look slow purely because callers asked it for short answers.
    #[test]
    fn throughput_is_completions_per_second_and_capped() {
        assert_eq!(normalize_throughput(0.0), 0.0);
        assert!((normalize_throughput(0.25) - 0.25).abs() < 1e-9);
        assert_eq!(normalize_throughput(4.0), 1.0, "capped at one");
    }

    #[test]
    fn the_quicker_model_ranks_first() {
        let mut performance = HashMap::new();
        performance.insert("quick".to_string(), perf("quick", 0.5, 800.0));
        performance.insert("slow".to_string(), perf("slow", 0.5, 4500.0));

        let result = apply(
            vec![measured("slow"), measured("quick")],
            &performance,
            None,
            0,
            &PolicyConfig::speed_only(),
        );
        assert_eq!(result.eligible[0].candidate.model, "quick");
        assert_eq!(result.eligible[1].candidate.model, "slow");
    }

    /// The whole point of returning a list: the caller gets a hierarchy to
    /// fall down, not a single winner to fail on.
    #[test]
    fn the_result_is_an_ordered_hierarchy() {
        let mut performance = HashMap::new();
        for (name, latency) in [("a", 500.0), ("b", 1500.0), ("c", 3000.0)] {
            performance.insert(name.to_string(), perf(name, 0.4, latency));
        }
        let result = apply(
            vec![measured("c"), measured("a"), measured("b")],
            &performance,
            None,
            0,
            &PolicyConfig::speed_only(),
        );
        let order: Vec<_> = result
            .eligible
            .iter()
            .map(|s| s.candidate.model.as_str())
            .collect();
        assert_eq!(order, vec!["a", "b", "c"]);
    }

    /// Hard filters reject; they do not merely down-weight.
    #[test]
    fn a_subscription_limited_model_is_rejected_outright() {
        let mut limited = perf("limited", 1.0, 100.0);
        limited.subscription_limit_reached = true;
        limited.subscription_limit_expires_at = Some(Utc::now() + chrono::Duration::hours(1));

        let mut performance = HashMap::new();
        performance.insert("limited".to_string(), limited);

        let result = apply(
            vec![measured("limited")],
            &performance,
            None,
            0,
            &PolicyConfig::default(),
        );
        assert!(result.eligible.is_empty());
        assert_eq!(result.rejected.len(), 1);
        assert!(result.rejected[0].1.contains("subscription limit"));
    }

    /// A fallback stays selectable when nothing has been measured, which is
    /// what makes it a fallback.
    #[test]
    fn a_stale_fallback_survives_but_a_stale_measured_candidate_does_not() {
        let mut stale = perf("m", 1.0, 100.0);
        stale.last_event_at = Some(Utc::now() - chrono::Duration::hours(5));
        let mut performance = HashMap::new();
        performance.insert("m".to_string(), stale);

        let config = PolicyConfig::default();

        let measured_result = apply(vec![measured("m")], &performance, None, 0, &config);
        assert!(measured_result.eligible.is_empty(), "stale KG candidate out");

        let fallback = PolicyCandidate::new("m", RouteSource::StaticConfig, 1.0);
        let fallback_result = apply(vec![fallback], &performance, None, 0, &config);
        assert_eq!(fallback_result.eligible.len(), 1, "static fallback stays");
    }

    /// `speed_only` exists for a caller that probes on a long cadence; it must
    /// not reject its own readings for age.
    #[test]
    fn speed_only_does_not_reject_on_staleness() {
        let mut old = perf("m", 0.5, 900.0);
        old.last_event_at = Some(Utc::now() - chrono::Duration::hours(6));
        let mut performance = HashMap::new();
        performance.insert("m".to_string(), old);

        let result = apply(
            vec![measured("m")],
            &performance,
            None,
            0,
            &PolicyConfig::speed_only(),
        );
        assert_eq!(result.eligible.len(), 1);
    }

    /// An unmeasured non-fallback must not outrank a measured candidate.
    #[test]
    fn unmeasured_candidates_do_not_outrank_measured_ones() {
        let mut performance = HashMap::new();
        performance.insert("known".to_string(), perf("known", 0.5, 1000.0));

        let result = apply(
            vec![measured("unknown"), measured("known")],
            &performance,
            None,
            0,
            &PolicyConfig::speed_only(),
        );
        assert_eq!(result.eligible[0].candidate.model, "known");
    }

    #[test]
    fn the_breakdown_sums_to_the_score() {
        let p = perf("m", 0.5, 1000.0);
        let (score, breakdown) = score_candidate(
            &measured("m"),
            Some(&p),
            0,
            0,
            &PolicyConfig::default(),
        );
        let summed: f64 = breakdown.iter().map(|(_, v)| v).sum();
        assert!((score - summed).abs() < 1e-9);
    }
}
