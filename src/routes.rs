use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::banner::{banner_is_visible, ct_eq, save_banner};
use crate::cache::{
    CachedHistory, CachedPage, TimelineCache, TimelineCacheLookup, TimelineKey, TimelineLoadGuard,
};
use crate::config::{
    BrandingAssets, Config, DEFAULT_DEPLOY_MAX_DURATION_SECS, DEFAULT_RECENT_DEPLOYS_DEFAULT_DAYS,
    DEFAULT_RECENT_DEPLOYS_WINDOW_DAYS, ServiceConfig,
};
use crate::model::{
    BannerStatus, BannerUpdate, Health, HistorySnapshot, IncidentBanner, SnapshotDataState,
    StatusSnapshot, TimelineSnapshot,
};
use crate::render::{
    HistoryHorizon, render_history_html, render_html, render_timeline_error_html,
    render_timeline_html, render_unavailable_html,
};
use crate::snapshot::{
    DAY_SECS, build_history_snapshot, build_snapshot, build_timeline_snapshot, historical_fallback,
    now_unix, parse_utc_day, timeline_snapshot_is_cacheable, validate_timeline_day,
};

pub struct AppState {
    pub config: Config,
    pub assets: BrandingAssets,
    pub client: Client,
    pub vm_url: String,
    pub banner: Mutex<Option<IncidentBanner>>,
    pub admin_token: Option<String>,
    pub state_file: Option<PathBuf>,
    pub banner_max_stale_secs: u64,
    pub page_cache: Mutex<Option<CachedPage>>,
    pub last_vm_snapshot: Mutex<Option<StatusSnapshot>>,
    pub history_cache: Mutex<Option<CachedHistory>>,
    pub timeline_cache: Mutex<TimelineCache>,
}

impl AppState {
    pub fn invalidate_page(&self) {
        *self.page_cache.lock().unwrap() = None;
    }

    pub fn current_banner(&self, now: u64) -> Option<IncidentBanner> {
        let guard = self.banner.lock().unwrap();
        guard
            .as_ref()
            .filter(|b| {
                banner_is_visible(
                    b,
                    now,
                    self.config.banner.linger_secs,
                    self.banner_max_stale_secs,
                )
            })
            .cloned()
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(status_page))
        .route("/healthz", get(healthz))
        .route("/history", get(history_90d_page))
        .route("/history/90d", get(history_90d_page))
        .route("/history/1y", get(history_1y_page))
        .route("/components/{service}/days/{day}", get(timeline_page))
        .route("/api/status", get(status_json))
        .route("/api/deploys", get(deploys_json))
        .route("/api/incidents", post(post_incident))
        .with_state(state)
}

async fn healthz() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "ok": true }))
}

async fn status_snapshot(state: &AppState) -> anyhow::Result<StatusSnapshot> {
    let ttl = state.config.metrics.page_cache_ttl();
    {
        let guard = state.page_cache.lock().unwrap();
        if let Some(cached) = guard.as_ref()
            && cached.is_fresh_at(Instant::now(), ttl)
        {
            return Ok(cached.snapshot.clone());
        }
    }

    let now = now_unix();
    let banner = state.current_banner(now);
    match build_snapshot(
        &state.config,
        &state.client,
        &state.vm_url,
        banner.clone(),
        now,
    )
    .await
    {
        Ok(snapshot) => {
            *state.last_vm_snapshot.lock().unwrap() = Some(snapshot.clone());
            *state.page_cache.lock().unwrap() = Some(CachedPage {
                snapshot: snapshot.clone(),
                built_at: Instant::now(),
            });
            Ok(snapshot)
        }
        Err(err) => {
            let last = state.last_vm_snapshot.lock().unwrap().clone();
            if let Some(cached) = last {
                let fallback = historical_fallback(cached, now, banner, err.to_string());
                *state.page_cache.lock().unwrap() = Some(CachedPage {
                    snapshot: fallback.clone(),
                    built_at: Instant::now(),
                });
                Ok(fallback)
            } else {
                Err(err)
            }
        }
    }
}

async fn history_snapshot(state: &AppState) -> anyhow::Result<HistorySnapshot> {
    let ttl = state.config.metrics.page_cache_ttl();
    {
        let guard = state.history_cache.lock().unwrap();
        if let Some(cached) = guard.as_ref()
            && cached.is_fresh_at(Instant::now(), ttl)
        {
            return Ok(cached.snapshot.clone());
        }
    }
    let snapshot =
        build_history_snapshot(&state.config, &state.client, &state.vm_url, now_unix()).await?;
    *state.history_cache.lock().unwrap() = Some(CachedHistory {
        snapshot: snapshot.clone(),
        built_at: Instant::now(),
    });
    Ok(snapshot)
}

async fn timeline_snapshot(
    state: &AppState,
    service_index: usize,
    service: &ServiceConfig,
    day_start: u64,
) -> anyhow::Result<TimelineSnapshot> {
    let retention_days = state.config.metrics.timeline_retention_days;
    let today_ttl = state.config.metrics.page_cache_ttl();
    let gap_secs = state.config.metrics.effective_timeline_gap_secs();
    let deploy_max = state
        .config
        .deploys
        .as_ref()
        .map(|d| d.max_duration_secs)
        .unwrap_or(DEFAULT_DEPLOY_MAX_DURATION_SECS);

    loop {
        let now = now_unix();
        validate_timeline_day(day_start, now, retention_days)?;
        let key = TimelineKey {
            service_index,
            day_start,
        };
        let lookup = state.timeline_cache.lock().unwrap().lookup_or_start(
            key,
            now / DAY_SECS * DAY_SECS,
            Instant::now(),
            today_ttl,
        );
        match lookup {
            TimelineCacheLookup::Ready(snapshot) => return Ok(snapshot),
            TimelineCacheLookup::Wait(mut rx) => {
                let _ = rx.changed().await;
            }
            TimelineCacheLookup::Load(owner) => {
                let guard = TimelineLoadGuard {
                    cache: &state.timeline_cache,
                    key,
                    owner,
                    finished: false,
                };
                let result = build_timeline_snapshot(
                    &state.config,
                    &state.client,
                    &state.vm_url,
                    service,
                    day_start,
                    now,
                )
                .await;
                let cacheable = result.as_ref().ok().and_then(|snapshot| {
                    let current_today = now_unix() / DAY_SECS * DAY_SECS;
                    timeline_snapshot_is_cacheable(snapshot, current_today, gap_secs, deploy_max)
                        .then(|| snapshot.clone())
                });
                guard.finish(cacheable);
                return result;
            }
        }
    }
}

async fn status_page(State(state): State<Arc<AppState>>) -> Response {
    match status_snapshot(&state).await {
        Ok(snapshot) => Html(render_html(&state.config, &state.assets, &snapshot)).into_response(),
        Err(err) => {
            let banner = state.current_banner(now_unix());
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Html(render_unavailable_html(
                    &state.config,
                    &state.assets,
                    &err.to_string(),
                    banner.as_ref(),
                )),
            )
                .into_response()
        }
    }
}

async fn history_90d_page(State(state): State<Arc<AppState>>) -> Response {
    history_page(state, HistoryHorizon::Days90).await
}

async fn history_1y_page(State(state): State<Arc<AppState>>) -> Response {
    history_page(state, HistoryHorizon::Year1).await
}

async fn history_page(state: Arc<AppState>, horizon: HistoryHorizon) -> Response {
    match history_snapshot(&state).await {
        Ok(snapshot) => Html(render_history_html(
            &state.config,
            &state.assets,
            &snapshot,
            horizon,
        ))
        .into_response(),
        Err(err) => {
            let banner = state.current_banner(now_unix());
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Html(render_unavailable_html(
                    &state.config,
                    &state.assets,
                    &err.to_string(),
                    banner.as_ref(),
                )),
            )
                .into_response()
        }
    }
}

async fn timeline_page(
    State(state): State<Arc<AppState>>,
    AxumPath((service_slug, day)): AxumPath<(String, String)>,
) -> Response {
    let Some((service_index, service)) = state.config.service_by_slug(&service_slug) else {
        return (
            StatusCode::NOT_FOUND,
            Html(render_timeline_error_html(
                &state.config,
                "Unknown service component.",
            )),
        )
            .into_response();
    };
    let Some(day_start) = parse_utc_day(&day) else {
        return (
            StatusCode::BAD_REQUEST,
            Html(render_timeline_error_html(
                &state.config,
                "Invalid UTC day format; expected YYYY-MM-DD.",
            )),
        )
            .into_response();
    };
    if let Err(err) = validate_timeline_day(
        day_start,
        now_unix(),
        state.config.metrics.timeline_retention_days,
    ) {
        return (
            StatusCode::BAD_REQUEST,
            Html(render_timeline_error_html(&state.config, &err.to_string())),
        )
            .into_response();
    }

    match timeline_snapshot(&state, service_index, service, day_start).await {
        Ok(snapshot) => Html(render_timeline_html(
            &state.config,
            &state.assets,
            &snapshot,
        ))
        .into_response(),
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Html(render_timeline_error_html(&state.config, &err.to_string())),
        )
            .into_response(),
    }
}

#[derive(Serialize)]
pub struct ApiStatus {
    pub schema_version: u8,
    pub status: Health,
    pub data_state: &'static str,
    pub generated_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_vm_success_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_through: Option<u64>,
    pub services: Vec<ApiService>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incident: Option<ApiIncident>,
}

#[derive(Serialize)]
pub struct ApiService {
    pub group: String,
    pub slug: String,
    pub name: String,
    pub status: Health,
    pub uptime_30d: Option<f64>,
}

#[derive(Serialize)]
pub struct ApiIncident {
    pub status: BannerStatus,
    pub opened_at: u64,
    pub updated_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Serialize)]
struct ApiUnavailable {
    status: &'static str,
    error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    incident: Option<ApiIncident>,
}

pub fn api_status(snapshot: StatusSnapshot) -> ApiStatus {
    let (data_state, last_vm_success_at, history_through) = match &snapshot.data_state {
        SnapshotDataState::Live => ("live", None, None),
        SnapshotDataState::HistoricalOnly {
            last_vm_success_at,
            history_through,
            ..
        } => (
            "historical_only",
            Some(*last_vm_success_at),
            Some(*history_through),
        ),
    };
    let services: Vec<ApiService> = snapshot
        .rows
        .iter()
        .flat_map(|group| {
            group.services.iter().map(move |svc| ApiService {
                group: group.name.clone(),
                slug: svc.slug.clone(),
                name: svc.name.clone(),
                status: svc.health,
                uptime_30d: svc.uptime_30d,
            })
        })
        .collect();
    let status = services
        .iter()
        .map(|s| s.status)
        .max_by_key(|s| s.severity())
        .unwrap_or(Health::Down);
    let incident = snapshot.banner.as_ref().and_then(api_incident);

    ApiStatus {
        schema_version: 2,
        status,
        data_state,
        generated_at: snapshot.generated_at,
        last_vm_success_at,
        history_through,
        services,
        incident,
    }
}

fn api_incident(banner: &IncidentBanner) -> Option<ApiIncident> {
    banner.current().map(|cur| ApiIncident {
        status: cur.status,
        opened_at: banner.opened_at,
        updated_at: cur.at,
        note: cur.note.clone(),
    })
}

async fn status_json(State(state): State<Arc<AppState>>) -> Response {
    match status_snapshot(&state).await {
        Ok(snapshot) => Json(api_status(snapshot)).into_response(),
        Err(err) => {
            let incident = state
                .current_banner(now_unix())
                .as_ref()
                .and_then(api_incident);
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ApiUnavailable {
                    status: "down",
                    error: err.to_string(),
                    incident,
                }),
            )
                .into_response()
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeploysQuery {
    since: Option<u64>,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct ApiDeploys {
    pub schema_version: u8,
    pub generated_at: u64,
    pub since: u64,
    pub deploys: Vec<ApiDeploy>,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct ApiDeploy {
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub sha: String,
    pub result: Option<String>,
}

async fn deploys_json(
    State(state): State<Arc<AppState>>,
    query: Result<Query<DeploysQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(q) => q,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("invalid query: {err}") })),
            )
                .into_response();
        }
    };
    let snapshot = match status_snapshot(&state).await {
        Ok(s) => s,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }
    };
    let Some(deploys) = snapshot.recent_deploys.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "deploy history unavailable" })),
        )
            .into_response();
    };
    let window_secs = state
        .config
        .deploys
        .as_ref()
        .map(|d| d.recent_window_days)
        .unwrap_or(DEFAULT_RECENT_DEPLOYS_WINDOW_DAYS)
        .saturating_mul(DAY_SECS);
    let default_secs = state
        .config
        .deploys
        .as_ref()
        .map(|d| d.recent_default_days)
        .unwrap_or(DEFAULT_RECENT_DEPLOYS_DEFAULT_DAYS)
        .saturating_mul(DAY_SECS);

    let oldest = snapshot.generated_at.saturating_sub(window_secs);
    let since = query
        .since
        .unwrap_or_else(|| snapshot.generated_at.saturating_sub(default_secs))
        .max(oldest);

    Json(ApiDeploys {
        schema_version: 1,
        generated_at: snapshot.generated_at,
        since,
        deploys: deploys
            .iter()
            .filter(|d| d.started_at >= since)
            .map(|d| ApiDeploy {
                started_at: d.started_at,
                finished_at: d.finished_at,
                sha: d.sha.clone(),
                result: d.result.clone(),
            })
            .collect(),
    })
    .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PostIncident {
    id: String,
    status: BannerStatus,
    #[serde(default)]
    note: Option<String>,
}

async fn post_incident(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(expected) = state.admin_token.as_deref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "status posting is not configured" })),
        );
    };

    let presented = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));
    let authorized = presented
        .map(|p| ct_eq(p.as_bytes(), expected.as_bytes()))
        .unwrap_or(false);
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "unauthorized" })),
        );
    }

    let req: PostIncident = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("invalid body: {err}") })),
            );
        }
    };
    if req.id.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "id must be non-empty" })),
        );
    }

    let max_chars = state.config.banner.note_max_chars;
    let note = req.note.and_then(|n| {
        let trimmed = n.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.chars().take(max_chars).collect::<String>())
        }
    });
    let update = BannerUpdate {
        status: req.status,
        note,
        at: now_unix(),
    };

    let snapshot = {
        let mut guard = state.banner.lock().unwrap();
        match guard.as_mut() {
            Some(b) if b.id == req.id => b.updates.push(update),
            _ => {
                *guard = Some(IncidentBanner {
                    id: req.id.clone(),
                    opened_at: update.at,
                    updates: vec![update],
                });
            }
        }
        guard.clone()
    };
    if let Some(path) = &state.state_file {
        save_banner(path, &snapshot);
    }
    state.invalidate_page();

    (StatusCode::OK, Json(serde_json::json!({ "ok": true })))
}
