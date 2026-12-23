use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use anyhow::bail;
use reqwest::Client;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct VmResponse {
    pub status: String,
    pub data: Option<VmData>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct VmData {
    pub result: Vec<VmResult>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VmResult {
    pub metric: HashMap<String, String>,
    /// Instant vector: `[timestamp, "value"]`
    pub value: Option<Vec<serde_json::Value>>,
    /// Range vector / subquery matrix: `[[timestamp, "value"], ...]`
    pub values: Option<Vec<Vec<serde_json::Value>>>,
}

/// How to combine two samples that land on the same `(job, host)` key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fold {
    /// "At least one instance reported this." Mirrors `max by (job, host)` used
    /// by recording rules to collapse replica churn.
    Max,
    /// Fail closed — a single zero survives. Used for subject-health gauges
    /// where being masked by a healthy peer would hide a failure.
    Min,
}

impl Fold {
    pub fn combine(self, current: f64, incoming: f64) -> f64 {
        match self {
            Fold::Max => current.max(incoming),
            Fold::Min => current.min(incoming),
        }
    }
}

fn warn_duplicate_keys(kind: &str, duplicates: &BTreeSet<(String, String)>, fold: Fold) {
    if duplicates.is_empty() {
        return;
    }
    let keys = duplicates
        .iter()
        .map(|(job, host)| format!("{job}/{host}"))
        .collect::<Vec<_>>()
        .join(", ");
    tracing::warn!(
        "VM {kind} returned multiple series for the same (job, host); folded with {fold:?}: {keys}"
    );
}

pub fn vector_value(result: &VmResult) -> Option<f64> {
    result
        .value
        .as_ref()
        .and_then(|v| v.get(1))
        .and_then(|s| s.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

/// Extract `((job, host) -> f64)` from an instant vector query, folding duplicate
/// `(job, host)` entries deterministically instead of letting last-writer win.
pub fn vm_vector_map(results: Vec<VmResult>, fold: Fold) -> BTreeMap<(String, String), f64> {
    let mut map = BTreeMap::new();
    let mut duplicates = BTreeSet::new();
    for result in results {
        let Some(job) = result.metric.get("job").cloned() else {
            continue;
        };
        let host = result
            .metric
            .get("host")
            .or_else(|| result.metric.get("instance"))
            .cloned()
            .unwrap_or_else(|| "default".to_string());
        let Some(val) = vector_value(&result) else {
            continue;
        };
        let key = (job, host);
        match map.get_mut(&key) {
            Some(existing) => {
                duplicates.insert(key);
                *existing = fold.combine(*existing, val);
            }
            None => {
                map.insert(key, val);
            }
        }
    }
    warn_duplicate_keys("vector", &duplicates, fold);
    map
}

/// Extract `(deployment -> f64)` from a kube-state-metrics replica vector.
pub fn vm_deployment_map(results: Vec<VmResult>) -> BTreeMap<String, f64> {
    let mut map = BTreeMap::new();
    for result in results {
        let Some(deployment) = result.metric.get("deployment").cloned() else {
            continue;
        };
        let Some(val) = vector_value(&result) else {
            continue;
        };
        map.entry(deployment)
            .and_modify(|existing: &mut f64| *existing = existing.max(val))
            .or_insert(val);
    }
    map
}

/// Fold exporter subject-health gauges (e.g. `pg_up`, `redis_up`) into live `up`
/// results so an exporter that stays scrapeable while its subject is dead cannot
/// report healthy. For jobs listed in `exporter_jobs`, an absent subject gauge
/// fails closed to `0.0`.
pub fn fold_subject_health(
    up: Vec<VmResult>,
    subject_health: Vec<VmResult>,
    exporter_jobs: &[String],
) -> Vec<VmResult> {
    if subject_health.is_empty() && exporter_jobs.is_empty() {
        return up;
    }

    let health_map = vm_vector_map(subject_health, Fold::Min);
    up.into_iter()
        .map(|mut result| {
            let job = result.metric.get("job").cloned();
            let host = result
                .metric
                .get("host")
                .or_else(|| result.metric.get("instance"))
                .cloned()
                .unwrap_or_else(|| "default".to_string());

            if let Some(job) = job {
                let key = (job.clone(), host);
                let subject_val = health_map
                    .get(&key)
                    .copied()
                    .or_else(|| exporter_jobs.iter().any(|j| j == &job).then_some(0.0));
                if let (Some(subject_val), Some(up_val)) = (subject_val, vector_value(&result)) {
                    let combined = up_val.min(subject_val);
                    if let Some(sample) = result.value.as_mut()
                        && let Some(slot) = sample.get_mut(1)
                    {
                        *slot = serde_json::Value::String(combined.to_string());
                    }
                }
            }
            result
        })
        .collect()
}

/// Append instant-vector results as single-point matrix entries at `timestamp`.
pub fn append_vector_as_matrix(target: &mut Vec<VmResult>, results: Vec<VmResult>, timestamp: u64) {
    for result in results {
        let Some(sample) = result.value else {
            continue;
        };
        let Some(value) = sample.get(1).cloned() else {
            continue;
        };
        target.push(VmResult {
            metric: result.metric,
            value: None,
            values: Some(vec![vec![serde_json::json!(timestamp as f64), value]]),
        });
    }
}

/// Shift every sample timestamp in a subquery matrix backwards by `offset` seconds
/// so endpoint-stamped windows label the start of the civil period they describe.
pub fn shift_matrix_timestamps(mut results: Vec<VmResult>, offset: u64) -> Vec<VmResult> {
    for result in &mut results {
        if let Some(values) = result.values.as_mut() {
            for point in values {
                if let Some(ts) = point.first().and_then(|t| t.as_f64())
                    && ts.is_finite()
                {
                    let shifted = (ts as u64).saturating_sub(offset);
                    point[0] = serde_json::json!(shifted as f64);
                }
            }
        }
    }
    results
}

/// Extract `((job, host) -> (timestamp -> f64))` from a range-vector / subquery matrix.
pub fn vm_matrix_map(
    results: Vec<VmResult>,
    fold: Fold,
) -> BTreeMap<(String, String), BTreeMap<u64, f64>> {
    let mut map: BTreeMap<(String, String), BTreeMap<u64, f64>> = BTreeMap::new();
    let mut duplicates = BTreeSet::new();
    for result in results {
        let Some(job) = result.metric.get("job").cloned() else {
            continue;
        };
        let host = result
            .metric
            .get("host")
            .or_else(|| result.metric.get("instance"))
            .cloned()
            .unwrap_or_else(|| "default".to_string());
        let Some(values) = result.values else {
            continue;
        };
        let key = (job, host);
        let series = map.entry(key.clone()).or_default();
        let mut saw_dup = false;
        for point in values {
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
            match series.get_mut(&ts) {
                Some(existing) => {
                    saw_dup = true;
                    *existing = fold.combine(*existing, val);
                }
                None => {
                    series.insert(ts, val);
                }
            }
        }
        if saw_dup {
            duplicates.insert(key);
        }
    }
    warn_duplicate_keys("matrix", &duplicates, fold);
    map
}

/// Collect the sorted union of every day timestamp present in a daily matrix.
pub fn day_axis(matrix: &BTreeMap<(String, String), BTreeMap<u64, f64>>) -> Vec<u64> {
    let mut days = BTreeSet::new();
    for series in matrix.values() {
        for &ts in series.keys() {
            days.insert(ts);
        }
    }
    days.into_iter().collect()
}

/// Prometheus/VictoriaMetrics query client pinned to one snapshot evaluation timestamp.
pub struct SnapshotVmClient<'a> {
    client: &'a Client,
    vm_url: &'a str,
    evaluation_time: u64,
    timeout: Duration,
}

impl<'a> SnapshotVmClient<'a> {
    pub fn new(
        client: &'a Client,
        vm_url: &'a str,
        evaluation_time: u64,
        timeout: Duration,
    ) -> Self {
        Self {
            client,
            vm_url: vm_url.trim_end_matches('/'),
            evaluation_time,
            timeout,
        }
    }

    pub async fn query(&self, query: &str) -> anyhow::Result<Vec<VmResult>> {
        self.query_inner(query, None).await
    }

    pub async fn query_bounded(
        &self,
        query: &str,
        max_response_bytes: usize,
    ) -> anyhow::Result<Vec<VmResult>> {
        self.query_inner(query, Some(max_response_bytes)).await
    }

    async fn query_inner(
        &self,
        query: &str,
        max_response_bytes: Option<usize>,
    ) -> anyhow::Result<Vec<VmResult>> {
        let url = format!("{}/api/v1/query", self.vm_url);
        let evaluation_time = self.evaluation_time.to_string();
        let mut resp = self
            .client
            .get(&url)
            .query(&[("query", query), ("time", evaluation_time.as_str())])
            .timeout(self.timeout)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("metrics query failed: {e}"))?;

        if !resp.status().is_success() {
            bail!("metrics endpoint returned HTTP {}", resp.status());
        }

        let vm: VmResponse = if let Some(max_bytes) = max_response_bytes {
            let mut body = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| anyhow::anyhow!("metrics response read failed: {e}"))?
            {
                if body.len().saturating_add(chunk.len()) > max_bytes {
                    bail!("metrics response exceeds the {max_bytes}-byte safety limit");
                }
                body.extend_from_slice(&chunk);
            }
            serde_json::from_slice(&body)
                .map_err(|e| anyhow::anyhow!("metrics response parse failed: {e}"))?
        } else {
            resp.json()
                .await
                .map_err(|e| anyhow::anyhow!("metrics response parse failed: {e}"))?
        };

        if vm.status != "success" {
            bail!(
                "metrics query returned status={}: {}",
                vm.status,
                vm.error.unwrap_or_default()
            );
        }

        Ok(vm.data.map(|d| d.result).unwrap_or_default())
    }
}
