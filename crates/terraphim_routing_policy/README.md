# terraphim_routing_policy

The shared telemetry-aware model routing policy: one scoring formula, used by
every component that has to answer "which model should serve this?".

```text
score = 0.35·task_fit + 0.25·throughput + 0.20·latency + 0.20·consumption
```

Extracted from `terraphim_orchestrator::control_plane` so the orchestrator and
`terraphim-llm-proxy` rank models by the same rule. Two implementations of
"fastest" that disagree are worse than one that is merely imperfect.

## Two things worth knowing before you use it

**`throughput` is completions per second, not tokens per second.** A token rate
is a function of the caller's `max_tokens` as much as of the model, so ranking
on it marks a model slow purely because callers asked it for short answers.

**The latency curve is linear over 0–5000 ms.** A saturating curve such as
`min(1000/ms, 1)` cannot separate any two sub-second models and flattens
everything above a second — the opposite of what a routing decision needs.

## Ranking is a hierarchy, not a winner

`apply()` returns candidates ordered best-first. Callers are expected to use the
whole ordering as a fallback chain, so a failure moves to the next-best model
rather than to an unrelated static default.

## Features

- `persistence` — `Persistable` for `TelemetrySummary` via `terraphim_persistence`,
  so a ranking survives a restart. Off by default.
