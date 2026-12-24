use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::bail;

use crate::config::{Config, DeploysConfig, HistorySource, ServiceConfig, escape_promql_regex};
use crate::model::{
    DayBar, GroupRows, Health, HistoryRow, HistorySnapshot, IncidentBanner, ServiceRow,
    SnapshotDataState, StatusSnapshot, TimelineDeploy, TimelineLevel, TimelineSegment,
    TimelineSnapshot, deployment_health, ordinal_health,
};
use crate::signals::{EvaluatedSignal, apply_signal, evaluate_service_signals};
use crate::vm::{
    Fold, SnapshotVmClient, VmResult, append_vector_as_matrix, fold_subject_health,
    shift_matrix_timestamps, vm_deployment_map, vm_matrix_map, vm_vector_map,
};

pub const DAY_SECS: u64 = 86_400;
pub const WEEK_SECS: u64 = 7 * DAY_SECS;
pub const TIMELINE_MAX_SERIES: usize = 256;
pub const TIMELINE_MAX_RAW_POINTS: usize = 100_000;
pub const TIMELINE_MAX_TIMESTAMPS: usize = 10_000;
pub const TIMELINE_VM_RESPONSE_MAX_BYTES: usize = 8 * 1024 * 1024;
pub const TIMELINE_MAX_DEPLOYS: usize = 1_000;
pub const DEPLOY_SHA_PREFIX_LEN: usize = 12;

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Build PromQL queries for 30-day and completed-day availability plus observation counts.
pub fn history_queries(
    recorded_up_series: &str,
    job_filter: &str,
) -> (String, String, String, String) {
    let recorded = format!(r#"{recorded_up_series}{{job=~"{job_filter}"}}"#);
    let uptime = format!("avg_over_time({recorded}[30d]) * 100");
    let uptime_count = format!("count_over_time({recorded}[30d])");
    let daily = format!("(avg_over_time({recorded}[1d]) * 100)[28d:1d]");
    let daily_count = format!("count_over_time({recorded}[1d])[28d:1d]");
    (uptime, uptime_count, daily, daily_count)
}

/// Build PromQL queries for 90-day daily and 52-week weekly history pages.
pub fn extended_history_queries(
    recorded_up_series: &str,
    job_filter: &str,
) -> (String, String, String, String) {
    let recorded = format!(r#"{recorded_up_series}{{job=~"{job_filter}"}}"#);
    let daily_90d = format!("(avg_over_time({recorded}[1d]) * 100)[89d:1d]");
    let daily_90d_count = format!("count_over_time({recorded}[1d])[89d:1d]");
    let weekly_1y = format!("(avg_over_time({recorded}[1w]) * 100)[51w:1w]");
    let weekly_1y_count = format!("count_over_time({recorded}[1w])[51w:1w]");
    (daily_90d, daily_90d_count, weekly_1y, weekly_1y_count)
}

pub fn deploy_timeline_query(deploys: &DeploysConfig, window_secs: u64) -> String {
    let selector = match deploys
        .selector
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(extra) => format!(r#"{extra},event=~"start|end""#),
        None => r#"event=~"start|end""#.to_string(),
    };
    format!("{}{{{selector}}}[{window_secs}s]", deploys.metric)
}

pub fn timeline_query(config: &Config, service: &ServiceConfig, window: &str) -> String {
    if let Some(expr) = &service.timeline_ordinal_expr {
        return format!("{expr}[{window}]");
    }
    let job_filter = service
        .effective_timeline_jobs()
        .iter()
        .map(|j| escape_promql_regex(j))
        .collect::<Vec<_>>()
        .join("|");
    format!(
        r#"{}{{job=~"{job_filter}"}}[{window}]"#,
        config.metrics.recorded_up_series
    )
}

pub fn deploy_query_range(day_start: u64, now: u64, max_duration_secs: u64) -> (u64, u64) {
    let until = (day_start + DAY_SECS).min(now);
    let from = day_start.saturating_sub(max_duration_secs);
    (from, until)
}

/// Build a fixed axis of `buckets` completed periods ending before the current
/// period (e.g. 90 completed UTC days ending yesterday, or 52 completed weeks).
pub fn fixed_history_axis(now: u64, buckets: usize, step: u64) -> Vec<u64> {
    let end_boundary = (now / step) * step;
    (0..buckets)
        .rev()
        .map(|idx| end_boundary.saturating_sub((idx as u64 + 1) * step))
        .collect()
}

/// Build a fixed axis of `days` UTC days ending on today's UTC day start
/// (inclusive): `[today_start - (days - 1) * DAY_SECS, ..., today_start]`.
/// Days without observations render as "no data" instead of collapsing the strip.
pub fn fixed_day_axis(evaluation_time: u64, days: usize) -> Vec<u64> {
    let today_start = evaluation_time / DAY_SECS * DAY_SECS;
    (0..days)
        .rev()
        .map(|offset| today_start.saturating_sub(offset as u64 * DAY_SECS))
        .collect()
}

pub async fn build_snapshot(
    config: &Config,
    client: &reqwest::Client,
    vm_url: &str,
    banner: Option<IncidentBanner>,
    evaluation_time: u64,
) -> anyhow::Result<StatusSnapshot> {
    let timeout = config.metrics.request_timeout();
    let vm = SnapshotVmClient::new(client, vm_url, evaluation_time, timeout);
    let today_start = evaluation_time / DAY_SECS * DAY_SECS;
    let history_vm = SnapshotVmClient::new(client, vm_url, today_start, timeout);

    let job_filter = config.all_jobs_regex();
    let up_query = format!(
        r#"max by (job, host) ({}{{job=~"{job_filter}"}})"#,
        config.metrics.live_up_series
    );
    let (uptime_query, uptime_count_query, daily_query, daily_count_query) =
        history_queries(&config.metrics.recorded_up_series, &job_filter);

    let today_elapsed = evaluation_time.saturating_sub(today_start).max(1);
    let recorded_series = format!(
        r#"{}{{job=~"{job_filter}"}}"#,
        config.metrics.recorded_up_series
    );
    let today_query = format!("avg_over_time({recorded_series}[{today_elapsed}s]) * 100");
    let today_count_query = format!("count_over_time({recorded_series}[{today_elapsed}s])");

    let current = vm.query(&up_query).await?;
    let current = if let Some(sh) = &config.metrics.subject_health {
        let mut subject_results = Vec::new();
        for metric in &sh.metrics {
            let q = format!("min by (job, host) ({metric})");
            subject_results.extend(vm.query(&q).await?);
        }
        fold_subject_health(current, subject_results, &sh.exporter_jobs)
    } else {
        current
    };

    let historical = vm.query(&uptime_query).await?;
    let historical_counts = vm.query(&uptime_count_query).await?;
    let mut daily = shift_matrix_timestamps(history_vm.query(&daily_query).await?, DAY_SECS);
    let mut daily_counts =
        shift_matrix_timestamps(history_vm.query(&daily_count_query).await?, DAY_SECS);
    append_vector_as_matrix(&mut daily, vm.query(&today_query).await?, today_start);
    append_vector_as_matrix(
        &mut daily_counts,
        vm.query(&today_count_query).await?,
        today_start,
    );

    let (desired, ready) = if config.has_deployments() {
        let ns = config.metrics.k8s_namespace.as_deref().unwrap_or("");
        let desired_q =
            format!(r#"max by (deployment) (kube_deployment_spec_replicas{{namespace="{ns}"}})"#);
        let ready_q = format!(
            r#"max by (deployment) (kube_deployment_status_replicas_available{{namespace="{ns}"}})"#
        );
        (vm.query(&desired_q).await?, vm.query(&ready_q).await?)
    } else {
        (Vec::new(), Vec::new())
    };

    let mut evaluated_signals: HashMap<String, Vec<EvaluatedSignal>> = HashMap::new();
    for (_, _, svc) in config.all_services() {
        if !svc.signals.is_empty() {
            let sigs = evaluate_service_signals(&vm, &svc.signals, evaluation_time).await?;
            evaluated_signals.insert(svc.slug.clone(), sigs);
        }
    }

    let axis = fixed_day_axis(evaluation_time, 30);
    let rows = assemble_rows(
        config,
        &axis,
        current,
        historical,
        historical_counts,
        daily,
        daily_counts,
        desired,
        ready,
        &evaluated_signals,
    );

    let (deploys_by_day, recent_deploys) = if let Some(deploys_cfg) = &config.deploys {
        let window_secs = deploys_cfg.recent_window_days.saturating_mul(DAY_SECS);
        let deploy_q = deploy_timeline_query(deploys_cfg, window_secs);
        let deploy_results = vm.query(&deploy_q).await?;
        let by_day = bucket_deploys_by_day(&axis, &vm_deploy_start_times(&deploy_results));
        let recent = pair_deploys(&deploy_results, deploys_cfg.max_duration_secs)
            .inspect_err(|err| tracing::warn!("recent deploys unavailable: {err:#}"))
            .ok();
        (by_day, recent)
    } else {
        (Vec::new(), Some(Vec::new()))
    };

    Ok(StatusSnapshot {
        rows,
        deploys_by_day,
        recent_deploys,
        banner,
        generated_at: evaluation_time,
        data_state: SnapshotDataState::Live,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn assemble_rows(
    config: &Config,
    axis: &[u64],
    current: Vec<VmResult>,
    historical: Vec<VmResult>,
    historical_counts: Vec<VmResult>,
    daily: Vec<VmResult>,
    daily_counts: Vec<VmResult>,
    desired: Vec<VmResult>,
    ready: Vec<VmResult>,
    evaluated_signals: &HashMap<String, Vec<EvaluatedSignal>>,
) -> Vec<GroupRows> {
    let cur_map = vm_vector_map(current, Fold::Max);
    let uptime_map = vm_vector_map(historical, Fold::Max);
    let uptime_count_map = vm_vector_map(historical_counts, Fold::Max);
    let matrix = vm_matrix_map(daily, Fold::Max);
    let daily_count_matrix = vm_matrix_map(daily_counts, Fold::Max);
    let desired_map = vm_deployment_map(desired);
    let ready_map = vm_deployment_map(ready);

    let mut groups_out = Vec::with_capacity(config.groups.len());

    for group in &config.groups {
        let mut service_rows = Vec::with_capacity(group.services.len());

        for svc in &group.services {
            let live: Vec<(&(String, String), f64)> = cur_map
                .iter()
                .filter(|((job, _), _)| svc.jobs.iter().any(|j| j == job))
                .map(|(k, &v)| (k, v))
                .collect();

            // Base live verdict: Kubernetes deployments if present in KSM, else `up` + Policy.
            let mut health = if !svc.deployments.is_empty() {
                let mut saw_ksm = false;
                let mut total_desired = 0.0;
                let mut total_ready = 0.0;
                for dep in &svc.deployments {
                    if let Some(&d) = desired_map.get(dep) {
                        saw_ksm = true;
                        total_desired += d;
                        total_ready += ready_map.get(dep).copied().unwrap_or(0.0);
                    }
                }
                if saw_ksm {
                    deployment_health(total_ready, total_desired)
                } else {
                    let up = live.iter().filter(|(_, v)| *v >= 0.5).count();
                    svc.policy.health(up, live.len())
                }
            } else {
                let up = live.iter().filter(|(_, v)| *v >= 0.5).count();
                svc.policy.health(up, live.len())
            };

            // Apply declarative live-health signals in config order.
            if let Some(sigs) = evaluated_signals.get(&svc.slug) {
                for &sig in sigs {
                    health = apply_signal(health, sig);
                }
            }

            // History key set: persistent keys survive a total outage; live_instances
            // drops decommissioned host exporters.
            let hist: Vec<(String, String)> = match svc.effective_history_source() {
                HistorySource::Persistent => uptime_map
                    .keys()
                    .chain(matrix.keys())
                    .filter(|(job, _)| svc.jobs.iter().any(|j| j == job))
                    .cloned()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
                HistorySource::LiveInstances => live.iter().map(|(k, _)| (*k).clone()).collect(),
            };

            let (weighted_uptime, uptime_observations) = hist
                .iter()
                .filter_map(|key| {
                    Some((
                        uptime_map.get(key).copied()?,
                        uptime_count_map.get(key).copied()?,
                    ))
                })
                .filter(|(val, cnt)| val.is_finite() && cnt.is_finite() && *cnt > 0.0)
                .fold((0.0, 0.0), |(sum, cnt_sum), (val, cnt)| {
                    (sum + val * cnt, cnt_sum + cnt)
                });
            let uptime_30d =
                (uptime_observations > 0.0).then_some(weighted_uptime / uptime_observations);

            let bars: Vec<DayBar> = axis
                .iter()
                .map(|&ts| {
                    let (weighted, obs) = hist
                        .iter()
                        .filter_map(|key| {
                            Some((
                                matrix.get(key)?.get(&ts).copied()?,
                                daily_count_matrix.get(key)?.get(&ts).copied()?,
                            ))
                        })
                        .filter(|(val, cnt)| val.is_finite() && cnt.is_finite() && *cnt > 0.0)
                        .fold((0.0, 0.0), |(sum, cnt_sum), (val, cnt)| {
                            (sum + val * cnt, cnt_sum + cnt)
                        });
                    let avail = (obs > 0.0).then_some(weighted / obs);
                    (ts, avail)
                })
                .collect();

            service_rows.push(ServiceRow {
                slug: svc.slug.clone(),
                name: svc.name.clone(),
                health,
                uptime_30d,
                bars,
            });
        }

        if !service_rows.is_empty() {
            groups_out.push(GroupRows {
                name: group.name.clone(),
                icon: group.icon.clone(),
                services: service_rows,
            });
        }
    }

    groups_out
}

pub async fn build_history_snapshot(
    config: &Config,
    client: &reqwest::Client,
    vm_url: &str,
    evaluation_time: u64,
) -> anyhow::Result<HistorySnapshot> {
    let timeout = config.metrics.request_timeout();
    let day_boundary = evaluation_time / DAY_SECS * DAY_SECS;
    let week_boundary = evaluation_time / WEEK_SECS * WEEK_SECS;
    let day_vm = SnapshotVmClient::new(client, vm_url, day_boundary, timeout);
    let week_vm = SnapshotVmClient::new(client, vm_url, week_boundary, timeout);

    let job_filter = config.all_jobs_regex();
    let (daily_90d_q, daily_90d_cnt_q, weekly_1y_q, weekly_1y_cnt_q) =
        extended_history_queries(&config.metrics.recorded_up_series, &job_filter);

    let daily_90d = shift_matrix_timestamps(day_vm.query(&daily_90d_q).await?, DAY_SECS);
    let daily_90d_cnt = shift_matrix_timestamps(day_vm.query(&daily_90d_cnt_q).await?, DAY_SECS);
    let weekly_1y = shift_matrix_timestamps(week_vm.query(&weekly_1y_q).await?, WEEK_SECS);
    let weekly_1y_cnt = shift_matrix_timestamps(week_vm.query(&weekly_1y_cnt_q).await?, WEEK_SECS);

    let axis_90d = fixed_history_axis(evaluation_time, 90, DAY_SECS);
    let axis_1y = fixed_history_axis(evaluation_time, 52, WEEK_SECS);
    let rows = weighted_history_rows(
        config,
        &axis_90d,
        daily_90d,
        daily_90d_cnt,
        &axis_1y,
        weekly_1y,
        weekly_1y_cnt,
    );

    Ok(HistorySnapshot {
        rows,
        generated_at: evaluation_time,
    })
}

pub fn weighted_history_rows(
    config: &Config,
    axis_90d: &[u64],
    daily_90d: Vec<VmResult>,
    daily_90d_cnt: Vec<VmResult>,
    axis_1y: &[u64],
    weekly_1y: Vec<VmResult>,
    weekly_1y_cnt: Vec<VmResult>,
) -> Vec<HistoryRow> {
    let m_90d = vm_matrix_map(daily_90d, Fold::Max);
    let c_90d = vm_matrix_map(daily_90d_cnt, Fold::Max);
    let m_1y = vm_matrix_map(weekly_1y, Fold::Max);
    let c_1y = vm_matrix_map(weekly_1y_cnt, Fold::Max);

    let mut rows = Vec::new();
    for (_, group, svc) in config.all_services() {
        let keys_90d: Vec<(String, String)> = m_90d
            .keys()
            .filter(|(job, _)| svc.jobs.iter().any(|j| j == job))
            .cloned()
            .collect();
        let (bars_90d, uptime_90d) = compute_period_bars(&keys_90d, axis_90d, &m_90d, &c_90d);

        let keys_1y: Vec<(String, String)> = m_1y
            .keys()
            .filter(|(job, _)| svc.jobs.iter().any(|j| j == job))
            .cloned()
            .collect();
        let (bars_1y, uptime_1y) = compute_period_bars(&keys_1y, axis_1y, &m_1y, &c_1y);

        rows.push(HistoryRow {
            group_name: group.name.clone(),
            group_icon: group.icon.clone(),
            service_slug: svc.slug.clone(),
            service_name: svc.name.clone(),
            uptime_90d,
            bars_90d,
            uptime_1y,
            bars_1y,
        });
    }
    rows
}

fn compute_period_bars(
    keys: &[(String, String)],
    axis: &[u64],
    values: &BTreeMap<(String, String), BTreeMap<u64, f64>>,
    counts: &BTreeMap<(String, String), BTreeMap<u64, f64>>,
) -> (Vec<DayBar>, Option<f64>) {
    let mut period_weighted = 0.0;
    let mut period_obs = 0.0;
    let mut bars = Vec::with_capacity(axis.len());

    for &ts in axis {
        let mut w = 0.0;
        let mut obs = 0.0;
        for key in keys {
            if let (Some(&val), Some(&cnt)) = (
                values.get(key).and_then(|s| s.get(&ts)),
                counts.get(key).and_then(|s| s.get(&ts)),
            ) && val.is_finite()
                && cnt.is_finite()
                && cnt > 0.0
            {
                w += val * cnt;
                obs += cnt;
            }
        }
        if obs > 0.0 {
            period_weighted += w;
            period_obs += obs;
            bars.push((ts, Some(w / obs)));
        } else {
            bars.push((ts, None));
        }
    }

    let overall = (period_obs > 0.0).then_some(period_weighted / period_obs);
    (bars, overall)
}

pub async fn build_timeline_snapshot(
    config: &Config,
    client: &reqwest::Client,
    vm_url: &str,
    service: &ServiceConfig,
    day_start: u64,
    now: u64,
) -> anyhow::Result<TimelineSnapshot> {
    let day_end = day_start + DAY_SECS;
    let range_end = day_end.min(now);
    let window_secs = range_end.saturating_sub(day_start).max(1);
    let window = format!("{window_secs}s");
    let timeout = config.metrics.request_timeout();
    let vm = SnapshotVmClient::new(client, vm_url, range_end, timeout);

    let query = timeline_query(config, service, &window);
    let results = vm
        .query_bounded(&query, TIMELINE_VM_RESPONSE_MAX_BYTES)
        .await?;
    let (segments, last_observed_at) = timeline_segments(
        service,
        results,
        day_start,
        range_end,
        config.metrics.effective_timeline_gap_secs(),
    )?;

    let deploys = if let Some(deploys_cfg) = &config.deploys {
        let (from, until) = deploy_query_range(day_start, now, deploys_cfg.max_duration_secs);
        let d_window = until.saturating_sub(from).max(1);
        let deploy_vm = SnapshotVmClient::new(client, vm_url, until, timeout);
        let dq = deploy_timeline_query(deploys_cfg, d_window);
        let d_results = deploy_vm
            .query_bounded(&dq, TIMELINE_VM_RESPONSE_MAX_BYTES)
            .await?;
        timeline_deploys(d_results, day_start, deploys_cfg.max_duration_secs)?
    } else {
        Vec::new()
    };

    Ok(TimelineSnapshot {
        service_name: service.name.clone(),
        day_start,
        generated_at: now,
        last_observed_at,
        segments,
        deploys,
    })
}

/// Convert cached live snapshot to a historical-only fallback when the metrics
/// backend is unreachable: every live status becomes `Unknown`, today's partial
/// bar is dropped, and only completed historical days remain visible.
pub fn historical_fallback(
    cached: StatusSnapshot,
    now: u64,
    banner: Option<IncidentBanner>,
    error: String,
) -> StatusSnapshot {
    let last_vm_success_at = match &cached.data_state {
        SnapshotDataState::Live => cached.generated_at,
        SnapshotDataState::HistoricalOnly {
            last_vm_success_at, ..
        } => *last_vm_success_at,
    };
    let today_start = now / DAY_SECS * DAY_SECS;
    let mut history_through = 0u64;

    let rows: Vec<GroupRows> = cached
        .rows
        .into_iter()
        .map(|group| GroupRows {
            name: group.name,
            icon: group.icon,
            services: group
                .services
                .into_iter()
                .map(|svc| {
                    let bars: Vec<DayBar> = svc
                        .bars
                        .into_iter()
                        .filter(|(ts, _)| *ts < today_start)
                        .collect();
                    if let Some((last_ts, _)) = bars.last() {
                        history_through = history_through.max(*last_ts);
                    }
                    ServiceRow {
                        slug: svc.slug,
                        name: svc.name,
                        health: Health::Unknown,
                        uptime_30d: svc.uptime_30d,
                        bars,
                    }
                })
                .collect(),
        })
        .collect();

    let bar_count = rows
        .first()
        .and_then(|g| g.services.first())
        .map(|s| s.bars.len())
        .unwrap_or(0);
    let deploys_by_day = cached.deploys_by_day.into_iter().take(bar_count).collect();

    StatusSnapshot {
        rows,
        deploys_by_day,
        recent_deploys: None,
        banner,
        generated_at: now,
        data_state: SnapshotDataState::HistoricalOnly {
            last_vm_success_at,
            history_through,
            error,
        },
    }
}

pub fn vm_deploy_start_times(results: &[VmResult]) -> Vec<u64> {
    let mut times = Vec::new();
    for result in results {
        if result.metric.get("event").map(String::as_str) != Some("start") {
            continue;
        }
        for point in result.values.iter().flatten() {
            if let Some(ts) = point.first().and_then(serde_json::Value::as_f64)
                && ts.is_finite()
                && ts >= 0.0
            {
                times.push(ts as u64);
            }
        }
    }
    times.sort_unstable();
    times
}

pub fn bucket_deploys_by_day(axis: &[u64], events: &[u64]) -> Vec<Vec<u64>> {
    axis.iter()
        .map(|&day_ts| {
            let day = day_ts / DAY_SECS;
            let mut times: Vec<u64> = events
                .iter()
                .copied()
                .filter(|&e| e / DAY_SECS == day)
                .collect();
            times.sort_unstable();
            times
        })
        .collect()
}

pub fn pair_deploys(
    results: &[VmResult],
    max_duration_secs: u64,
) -> anyhow::Result<Vec<TimelineDeploy>> {
    let mut markers = Vec::new();
    for result in results {
        let is_start = match result.metric.get("event").map(String::as_str) {
            Some("start") => true,
            Some("end") => false,
            _ => continue,
        };
        let sha = result.metric.get("sha").map_or("", String::as_str);
        let outcome = result.metric.get("result").map(String::as_str);
        for point in result.values.iter().flatten() {
            if let Some(at) = point.first().and_then(serde_json::Value::as_f64)
                && at.is_finite()
                && at >= 0.0
            {
                markers.push((at as u64, is_start, sha, outcome));
            }
        }
    }
    if markers.len() > 2 * TIMELINE_MAX_DEPLOYS {
        bail!(
            "timeline contains {} deploy markers, above the safety limit of {}",
            markers.len(),
            2 * TIMELINE_MAX_DEPLOYS
        );
    }
    markers.sort_unstable_by_key(|&(at, is_start, sha, _)| (at, !is_start, sha));

    let mut deploys = Vec::new();
    let mut open: HashMap<&str, usize> = HashMap::new();
    for (at, is_start, sha, outcome) in markers {
        if is_start {
            open.insert(sha, deploys.len());
            deploys.push(TimelineDeploy {
                started_at: at,
                finished_at: None,
                sha: public_sha_prefix(sha),
                result: None,
            });
        } else if let Some(index) = open.remove(sha) {
            let deploy = &mut deploys[index];
            if at - deploy.started_at <= max_duration_secs {
                deploy.finished_at = Some(at);
                deploy.result = outcome.and_then(public_deploy_result);
            }
        }
    }
    Ok(deploys)
}

pub fn public_sha_prefix(sha: &str) -> String {
    let prefix = &sha.as_bytes()[..sha.len().min(DEPLOY_SHA_PREFIX_LEN)];
    if prefix
        .iter()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
    {
        String::from_utf8_lossy(prefix).into_owned()
    } else {
        String::new()
    }
}

pub fn public_deploy_result(result: &str) -> Option<String> {
    matches!(result, "ok" | "error").then(|| result.to_owned())
}

pub fn timeline_deploys(
    results: Vec<VmResult>,
    day_start: u64,
    max_duration_secs: u64,
) -> anyhow::Result<Vec<TimelineDeploy>> {
    let day_end = day_start + DAY_SECS;
    let mut deploys = pair_deploys(&results, max_duration_secs)?;
    deploys.retain(|deploy| {
        deploy.started_at < day_end
            && (deploy.started_at >= day_start
                || deploy.finished_at.map_or(
                    deploy.started_at + max_duration_secs > day_start,
                    |finished_at| finished_at > day_start,
                ))
    });
    Ok(deploys)
}

pub fn timeline_segments(
    service: &ServiceConfig,
    results: Vec<VmResult>,
    day_start: u64,
    range_end: u64,
    timeline_gap_secs: u64,
) -> anyhow::Result<(Vec<TimelineSegment>, Option<u64>)> {
    if results.len() > TIMELINE_MAX_SERIES {
        bail!(
            "timeline returned {} series, above safety limit {}",
            results.len(),
            TIMELINE_MAX_SERIES
        );
    }

    let is_ordinal = service.timeline_ordinal_expr.is_some();
    let fold = if is_ordinal { Fold::Min } else { Fold::Max };
    let mut updates: BTreeMap<u64, BTreeMap<(String, String), f64>> = BTreeMap::new();
    let mut expected_keys: BTreeSet<(String, String)> = BTreeSet::new();
    let mut observed_jobs: BTreeSet<String> = BTreeSet::new();
    let mut raw_points = 0usize;
    let mut last_observed_at: Option<u64> = None;

    for result in results {
        let job = result
            .metric
            .get("job")
            .cloned()
            .unwrap_or_else(|| service.slug.clone());
        let host = result
            .metric
            .get("host")
            .or_else(|| result.metric.get("instance"))
            .cloned()
            .unwrap_or_else(|| "default".to_string());
        let key = (job.clone(), host);
        let Some(values) = result.values else {
            continue;
        };
        let mut saw_in_range = false;
        for point in values {
            raw_points += 1;
            if raw_points > TIMELINE_MAX_RAW_POINTS {
                bail!("timeline exceeded {TIMELINE_MAX_RAW_POINTS} raw samples safety limit");
            }
            let Some(ts) = point.first().and_then(|t| t.as_f64()) else {
                continue;
            };
            let Some(val) = point
                .get(1)
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<f64>().ok())
            else {
                continue;
            };
            if !ts.is_finite() || !val.is_finite() || ts < 0.0 {
                continue;
            }
            let ts = ts as u64;
            if ts < day_start || ts > range_end {
                continue;
            }
            saw_in_range = true;
            last_observed_at = Some(last_observed_at.map_or(ts, |prev| prev.max(ts)));
            let entry = updates.entry(ts).or_default();
            entry
                .entry(key.clone())
                .and_modify(|existing| *existing = fold.combine(*existing, val))
                .or_insert(val);
        }
        if saw_in_range {
            expected_keys.insert(key);
            observed_jobs.insert(job);
        }
    }

    if updates.len() > TIMELINE_MAX_TIMESTAMPS {
        bail!(
            "timeline contains {} distinct timestamps, above safety limit {}",
            updates.len(),
            TIMELINE_MAX_TIMESTAMPS
        );
    }

    let all_jobs_observed = if is_ordinal {
        !expected_keys.is_empty()
    } else {
        service
            .effective_timeline_jobs()
            .iter()
            .all(|j| observed_jobs.contains(j))
    };

    let mut events = BTreeSet::new();
    for &ts in updates.keys() {
        events.insert(ts);
        events.insert(ts.saturating_add(timeline_gap_secs).min(range_end));
    }
    events.insert(day_start);
    events.insert(range_end);
    let events: Vec<u64> = events.into_iter().collect();

    let mut active: BTreeMap<(String, String), (f64, u64)> = BTreeMap::new();
    let mut segments = Vec::new();
    for window in events.windows(2) {
        let timestamp = window[0];
        let next = window[1];
        active.retain(|_, (_, observed_at)| {
            observed_at.saturating_add(timeline_gap_secs) > timestamp
        });
        if let Some(at_ts) = updates.get(&timestamp) {
            for (key, value) in at_ts {
                active.insert(key.clone(), (*value, timestamp));
            }
        }

        let level = if !all_jobs_observed || active.is_empty() || active.len() < expected_keys.len()
        {
            TimelineLevel::Unknown
        } else if is_ordinal {
            active
                .values()
                .map(|(val, _)| ordinal_health(*val).timeline_level())
                .max_by_key(|lvl| lvl.severity())
                .unwrap_or(TimelineLevel::Unknown)
        } else {
            let up = active.values().filter(|(val, _)| *val >= 0.5).count();
            match service.policy.health(up, active.len()) {
                Health::Up | Health::MostlyUp => TimelineLevel::Up,
                Health::Degraded => TimelineLevel::Degraded,
                Health::Down => TimelineLevel::Down,
                Health::Unknown => TimelineLevel::Unknown,
            }
        };
        push_timeline_segment(&mut segments, timestamp, next, level);
    }

    Ok((segments, last_observed_at))
}

fn push_timeline_segment(
    segments: &mut Vec<TimelineSegment>,
    start: u64,
    end: u64,
    level: TimelineLevel,
) {
    if start >= end {
        return;
    }
    if let Some(previous) = segments.last_mut()
        && previous.end == start
        && previous.level == level
    {
        previous.end = end;
        return;
    }
    segments.push(TimelineSegment { start, end, level });
}

// ─── Civil UTC calendar math (Howard Hinnant's public-domain algorithm) ──

pub fn parse_utc_day(day: &str) -> Option<u64> {
    let bytes = day.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let mut parts = day.split('-');
    let year = parts.next()?.parse::<i64>().ok()?;
    let month = parts.next()?.parse::<u32>().ok()?;
    let dom = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() || !(1970..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let month_lengths = [
        31,
        28 + u32::from(is_leap_year(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if dom == 0 || dom > month_lengths[(month - 1) as usize] {
        return None;
    }
    let days = days_from_civil(year, month, dom)?;
    u64::try_from(days).ok()?.checked_mul(DAY_SECS)
}

pub fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

pub fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let month = i64::from(month);
    let day = i64::from(day);
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146_097 + doe).checked_sub(719_468)
}

pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}

pub fn validate_timeline_day(day_start: u64, now: u64, retention_days: u64) -> anyhow::Result<()> {
    let today = now / DAY_SECS * DAY_SECS;
    let oldest = today.saturating_sub(retention_days.saturating_sub(1) * DAY_SECS);
    if day_start > today {
        bail!("future UTC days are not available");
    }
    if day_start < oldest {
        bail!("daily timelines are retained for {retention_days} days");
    }
    Ok(())
}

pub fn timeline_snapshot_is_cacheable(
    snapshot: &TimelineSnapshot,
    current_today: u64,
    timeline_gap_secs: u64,
    deploy_max_duration_secs: u64,
) -> bool {
    if snapshot.day_start == current_today {
        return true;
    }
    let day_end = snapshot.day_start + DAY_SECS;
    snapshot.generated_at >= day_end
        && snapshot
            .last_observed_at
            .is_some_and(|at| at.saturating_add(timeline_gap_secs) >= day_end)
        && !snapshot
            .deploys
            .iter()
            .any(|deploy| deploy.is_pending_at(snapshot.generated_at, deploy_max_duration_secs))
}
