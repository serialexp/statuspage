use std::collections::HashMap;

use crate::config::{SignalConfig, SignalMode, ZeroSeverity};
use crate::model::{Health, ordinal_health, worst_health};
use crate::vm::{SnapshotVmClient, VmResult, vector_value};

/// Evaluated verdict from one declarative signal, paired with its combination mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvaluatedSignal {
    pub mode: SignalMode,
    pub verdict: Option<Health>,
}

/// Apply an evaluated signal onto a service's base health verdict.
pub fn apply_signal(current: Health, signal: EvaluatedSignal) -> Health {
    let Some(verdict) = signal.verdict else {
        return current;
    };
    match signal.mode {
        SignalMode::Worst => worst_health(current, verdict),
        SignalMode::Override => verdict,
        SignalMode::CapDegraded => {
            if matches!(verdict, Health::Degraded | Health::Down)
                && matches!(current, Health::Up | Health::MostlyUp)
            {
                Health::Degraded
            } else {
                current
            }
        }
    }
}

/// Evaluate all declarative signals configured for one service via standard PromQL.
pub async fn evaluate_service_signals(
    vm: &SnapshotVmClient<'_>,
    signals: &[SignalConfig],
    evaluation_time: u64,
) -> anyhow::Result<Vec<EvaluatedSignal>> {
    let mut out = Vec::with_capacity(signals.len());
    for signal in signals {
        let evaluated = match signal {
            SignalConfig::Probe {
                expr,
                mode,
                fail_closed,
            } => {
                let results = vm.query(expr).await?;
                EvaluatedSignal {
                    mode: *mode,
                    verdict: eval_probe(&results, *fail_closed),
                }
            }
            SignalConfig::BooleanDown {
                expr,
                mode,
                on_zero,
                fail_closed,
            } => {
                let results = vm.query(expr).await?;
                EvaluatedSignal {
                    mode: *mode,
                    verdict: eval_boolean_down(&results, *on_zero, *fail_closed),
                }
            }
            SignalConfig::DegradeWhenGt { expr, threshold } => {
                let results = vm.query(expr).await?;
                EvaluatedSignal {
                    mode: SignalMode::CapDegraded,
                    verdict: eval_degrade_when_gt(&results, *threshold),
                }
            }
            SignalConfig::Ordinal {
                expr,
                mode,
                fail_closed,
            } => {
                let results = vm.query(expr).await?;
                EvaluatedSignal {
                    mode: *mode,
                    verdict: eval_ordinal(&results, *fail_closed),
                }
            }
            SignalConfig::FreshGauge {
                result_expr,
                timestamp_expr,
                budget_expr,
                max_age_secs,
                required_checks,
                check_label,
                mode,
                fail_closed,
            } => {
                let results = vm.query(result_expr).await?;
                let timestamps = vm.query(timestamp_expr).await?;
                let budgets = match budget_expr {
                    Some(expr) => vm.query(expr).await?,
                    None => Vec::new(),
                };
                EvaluatedSignal {
                    mode: *mode,
                    verdict: eval_fresh_gauge(
                        &results,
                        &timestamps,
                        &budgets,
                        *max_age_secs,
                        required_checks,
                        check_label,
                        *fail_closed,
                        evaluation_time,
                    ),
                }
            }
        };
        out.push(evaluated);
    }
    Ok(out)
}

/// Evaluate a probe query (`> 0` healthy, `<= 0` or invalid -> Down).
pub fn eval_probe(results: &[VmResult], fail_closed: bool) -> Option<Health> {
    if results.is_empty() {
        return fail_closed.then_some(Health::Down);
    }
    let all_up = results
        .iter()
        .all(|r| vector_value(r).is_some_and(|v| v > 0.0));
    Some(if all_up { Health::Up } else { Health::Down })
}

/// Evaluate a boolean gauge (`0` -> `on_zero`, `> 0` -> `Up`).
pub fn eval_boolean_down(
    results: &[VmResult],
    on_zero: ZeroSeverity,
    fail_closed: bool,
) -> Option<Health> {
    if results.is_empty() {
        return fail_closed.then_some(Health::Down);
    }
    let min_val = results
        .iter()
        .filter_map(vector_value)
        .fold(f64::INFINITY, f64::min);
    if !min_val.is_finite() {
        return Some(Health::Down);
    }
    if min_val <= 0.0 {
        Some(match on_zero {
            ZeroSeverity::Down => Health::Down,
            ZeroSeverity::Degraded => Health::Degraded,
        })
    } else {
        Some(Health::Up)
    }
}

/// Degrade when any returned finite value strictly exceeds `threshold`.
pub fn eval_degrade_when_gt(results: &[VmResult], threshold: f64) -> Option<Health> {
    let triggered = results
        .iter()
        .filter_map(vector_value)
        .any(|v| v > threshold);
    triggered.then_some(Health::Degraded)
}

/// Evaluate a 4-level ordinal gauge, failing pessimistically across multiple series.
pub fn eval_ordinal(results: &[VmResult], fail_closed: bool) -> Option<Health> {
    if results.is_empty() {
        return fail_closed.then_some(Health::Down);
    }
    let mut worst: Option<Health> = None;
    for r in results {
        let health = match vector_value(r) {
            Some(v) => ordinal_health(v),
            None => Health::Down,
        };
        worst = Some(match worst {
            Some(existing) => worst_health(existing, health),
            None => health,
        });
    }
    worst
}

/// Evaluate a freshness-gated single or multi-check synthetic gauge.
///
/// - When `fail_closed == false` and all three queries are empty, returns `None`
///   (opt-in canary before first rollout).
/// - Once any series appears (or when `fail_closed == true`), every required check
///   must have a finite result `>= 1.0`, a valid timestamp, and age `<= budget`.
#[allow(clippy::too_many_arguments)]
pub fn eval_fresh_gauge(
    results: &[VmResult],
    timestamps: &[VmResult],
    budgets: &[VmResult],
    static_max_age_secs: Option<u64>,
    required_checks: &[String],
    check_label: &str,
    fail_closed: bool,
    evaluation_time: u64,
) -> Option<Health> {
    if results.is_empty() && timestamps.is_empty() && budgets.is_empty() {
        return fail_closed.then_some(Health::Down);
    }

    if required_checks.is_empty() {
        // Single-check gauge (e.g. scheduler health).
        let result = results
            .iter()
            .filter_map(vector_value)
            .fold(f64::INFINITY, f64::min);
        let ts = timestamps
            .iter()
            .filter_map(vector_value)
            .fold(f64::NEG_INFINITY, f64::max);
        let budget = if !budgets.is_empty() {
            budgets
                .iter()
                .filter_map(vector_value)
                .fold(f64::INFINITY, f64::min)
        } else {
            static_max_age_secs.map(|s| s as f64).unwrap_or(f64::NAN)
        };
        return Some(check_fresh_tuple(result, ts, budget, evaluation_time));
    }

    let result_map = label_min_map(results, check_label);
    let ts_map = label_max_map(timestamps, check_label);
    let budget_map = label_min_map(budgets, check_label);

    for check in required_checks {
        let Some(&result) = result_map.get(check.as_str()) else {
            return Some(Health::Down);
        };
        let Some(&ts) = ts_map.get(check.as_str()) else {
            return Some(Health::Down);
        };
        let budget = budget_map
            .get(check.as_str())
            .copied()
            .or_else(|| static_max_age_secs.map(|s| s as f64))
            .unwrap_or(f64::NAN);
        if check_fresh_tuple(result, ts, budget, evaluation_time) != Health::Up {
            return Some(Health::Down);
        }
    }
    Some(Health::Up)
}

fn check_fresh_tuple(result: f64, timestamp: f64, budget: f64, evaluation_time: u64) -> Health {
    if !result.is_finite()
        || !timestamp.is_finite()
        || !budget.is_finite()
        || result < 1.0
        || timestamp <= 0.0
        || budget <= 0.0
    {
        return Health::Down;
    }
    let age = (evaluation_time as f64) - timestamp;
    if age <= budget {
        Health::Up
    } else {
        Health::Down
    }
}

fn label_min_map<'a>(results: &'a [VmResult], label: &str) -> HashMap<&'a str, f64> {
    let mut map = HashMap::new();
    for r in results {
        let Some(key) = r.metric.get(label).map(String::as_str) else {
            continue;
        };
        let Some(val) = vector_value(r) else {
            continue;
        };
        map.entry(key)
            .and_modify(|e: &mut f64| *e = e.min(val))
            .or_insert(val);
    }
    map
}

fn label_max_map<'a>(results: &'a [VmResult], label: &str) -> HashMap<&'a str, f64> {
    let mut map = HashMap::new();
    for r in results {
        let Some(key) = r.metric.get(label).map(String::as_str) else {
            continue;
        };
        let Some(val) = vector_value(r) else {
            continue;
        };
        map.entry(key)
            .and_modify(|e: &mut f64| *e = e.max(val))
            .or_insert(val);
    }
    map
}
