use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{Request, StatusCode};
use axum::routing::get;
use serde_json::{Value, json};
use tower::ServiceExt;

use statuspage::banner::{banner_is_visible, ct_eq, load_banner, save_banner};
use statuspage::cache::{TimelineCache, TimelineCacheLookup, TimelineKey, TimelineLoadGuard};
use statuspage::config::{BrandingAssets, Config, SignalMode, ZeroSeverity};
use statuspage::model::{
    BannerStatus, BannerUpdate, BarLevel, Health, IncidentBanner, Policy, TimelineLevel,
    TimelineSnapshot, bar_level, deployment_health, ordinal_health,
};
use statuspage::render::format_day;
use statuspage::routes::{AppState, router};
use statuspage::signals::{
    EvaluatedSignal, apply_signal, eval_boolean_down, eval_degrade_when_gt, eval_fresh_gauge,
    eval_ordinal, eval_probe,
};
use statuspage::snapshot::{
    DAY_SECS, assemble_rows, historical_fallback, now_unix, pair_deploys, parse_utc_day,
    timeline_deploys, timeline_segments, validate_timeline_day,
};
use statuspage::vm::{Fold, VmResult, fold_subject_health, vm_vector_map};

fn vec_sample(labels: &[(&str, &str)], value: &str) -> VmResult {
    VmResult {
        metric: labels
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
        value: Some(vec![json!(1_700_000_000.0), json!(value)]),
        values: None,
    }
}

fn mat_sample(labels: &[(&str, &str)], points: &[(u64, &str)]) -> VmResult {
    VmResult {
        metric: labels
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
        value: None,
        values: Some(
            points
                .iter()
                .map(|(ts, v)| vec![json!(*ts as f64), json!(v)])
                .collect(),
        ),
    }
}

#[test]
fn example_configs_parse_and_validate() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    for file in ["examples/spacetraders.toml", "examples/gothab.toml"] {
        let path = manifest_dir.join(file);
        let (cfg, assets) =
            Config::from_file(&path).unwrap_or_else(|e| panic!("failed to load {file}: {e:#}"));
        assert!(
            cfg.all_services().count() >= 5,
            "{file} should have services"
        );
        assert!(
            assets
                .logo_data_uri
                .starts_with("data:image/svg+xml;base64,")
        );
        assert!(
            assets
                .favicon_data_uri(true)
                .starts_with("data:image/svg+xml;base64,")
        );
        assert!(
            assets
                .favicon_data_uri(false)
                .starts_with("data:image/svg+xml;base64,")
        );
    }
}

#[test]
fn config_validation_rejects_invalid_inputs() {
    // Missing k8s_namespace when deployments are set
    let missing_ns = r#"
[[groups]]
name = "App"
  [[groups.services]]
  slug = "api"
  name = "API"
  jobs = ["api"]
  deployments = ["api-server"]
"#;
    assert!(Config::from_toml_str(missing_ns).is_err());

    // Duplicate slugs
    let dup_slug = r#"
[[groups]]
name = "App"
  [[groups.services]]
  slug = "api"
  name = "API 1"
  jobs = ["api-1"]
  [[groups.services]]
  slug = "api"
  name = "API 2"
  jobs = ["api-2"]
"#;
    assert!(Config::from_toml_str(dup_slug).is_err());

    // Invalid slug characters
    let bad_slug = r#"
[[groups]]
name = "App"
  [[groups.services]]
  slug = "API_Bad"
  name = "API"
  jobs = ["api"]
"#;
    assert!(Config::from_toml_str(bad_slug).is_err());

    // Unknown field rejected
    let unknown_field = r#"
[site]
title = "Test"
bogus_key = true
[[groups]]
name = "App"
  [[groups.services]]
  slug = "api"
  name = "API"
  jobs = ["api"]
"#;
    assert!(Config::from_toml_str(unknown_field).is_err());

    // FreshGauge missing both budget_expr and max_age_secs
    let missing_budget = r#"
[[groups]]
name = "App"
  [[groups.services]]
  slug = "api"
  name = "API"
  jobs = ["api"]
    [[groups.services.signals]]
    kind = "fresh_gauge"
    result_expr = "r"
    timestamp_expr = "t"
"#;
    assert!(Config::from_toml_str(missing_budget).is_err());
}

#[test]
fn custom_branding_assets_load_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let png_bytes = b"\x89PNG\r\n\x1a\nfake";
    std::fs::write(dir.path().join("logo.png"), png_bytes).unwrap();
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(
        &cfg_path,
        r#"
[site]
title = "Custom"
logo_path = "logo.png"

[[groups]]
name = "Core"
  [[groups.services]]
  slug = "api"
  name = "API"
  jobs = ["api"]
"#,
    )
    .unwrap();
    let (_cfg, assets) = Config::from_file(&cfg_path).unwrap();
    assert!(assets.logo_data_uri.starts_with("data:image/png;base64,"));
}

#[test]
fn policies_deployments_ordinal_and_bar_levels() {
    assert_eq!(Policy::Standard.health(0, 0), Health::Down);
    assert_eq!(Policy::Standard.health(2, 2), Health::Up);
    assert_eq!(Policy::Standard.health(1, 2), Health::Degraded);
    assert_eq!(Policy::Standard.health(0, 2), Health::Down);

    assert_eq!(Policy::Fleet.health(4, 4), Health::Up);
    assert_eq!(Policy::Fleet.health(3, 4), Health::Degraded);
    assert_eq!(Policy::Fleet.health(2, 4), Health::Down);

    assert_eq!(deployment_health(3.0, 3.0), Health::Up);
    assert_eq!(deployment_health(2.0, 3.0), Health::Degraded);
    assert_eq!(deployment_health(0.0, 3.0), Health::Down);
    assert_eq!(deployment_health(0.0, 0.0), Health::Down);

    assert_eq!(ordinal_health(f64::NAN), Health::Down);
    assert_eq!(ordinal_health(0.0), Health::Down);
    assert_eq!(ordinal_health(1.0), Health::Degraded);
    assert_eq!(ordinal_health(2.0), Health::MostlyUp);
    assert_eq!(ordinal_health(3.0), Health::Up);

    assert_eq!(bar_level(100.0), BarLevel::Perfect);
    assert_eq!(bar_level(99.99), BarLevel::Perfect);
    assert_eq!(bar_level(99.5), BarLevel::Partial);
    assert_eq!(bar_level(96.0), BarLevel::Degraded);
    assert_eq!(bar_level(94.9), BarLevel::Down);
}

#[test]
fn declarative_signals_and_subject_health_fold() {
    // Probe fail-closed vs optional
    assert_eq!(eval_probe(&[], true), Some(Health::Down));
    assert_eq!(eval_probe(&[], false), None);
    assert_eq!(eval_probe(&[vec_sample(&[], "1")], true), Some(Health::Up));
    assert_eq!(
        eval_probe(&[vec_sample(&[], "1"), vec_sample(&[], "0")], true),
        Some(Health::Down)
    );

    // BooleanDown
    assert_eq!(
        eval_boolean_down(&[vec_sample(&[], "0")], ZeroSeverity::Degraded, false),
        Some(Health::Degraded)
    );
    assert_eq!(
        eval_boolean_down(&[vec_sample(&[], "0")], ZeroSeverity::Down, false),
        Some(Health::Down)
    );
    assert_eq!(eval_boolean_down(&[], ZeroSeverity::Down, false), None);

    // DegradeWhenGt + CapDegraded never masks Down
    assert_eq!(eval_degrade_when_gt(&[vec_sample(&[], "0")], 0.0), None);
    assert_eq!(
        eval_degrade_when_gt(&[vec_sample(&[], "2")], 0.0),
        Some(Health::Degraded)
    );
    assert_eq!(
        apply_signal(
            Health::Down,
            EvaluatedSignal {
                mode: SignalMode::CapDegraded,
                verdict: Some(Health::Degraded)
            }
        ),
        Health::Down
    );
    assert_eq!(
        apply_signal(
            Health::Up,
            EvaluatedSignal {
                mode: SignalMode::CapDegraded,
                verdict: Some(Health::Degraded)
            }
        ),
        Health::Degraded
    );

    // Ordinal pessimistic fold
    assert_eq!(
        eval_ordinal(&[vec_sample(&[], "3"), vec_sample(&[], "1")], true),
        Some(Health::Degraded)
    );

    // FreshGauge: opt-in empty -> None; multi-check fresh vs stale vs missing
    let now = 1_700_000_000u64;
    let checks = vec!["shell".to_string(), "surfaces".to_string()];
    assert_eq!(
        eval_fresh_gauge(&[], &[], &[], Some(120), &checks, "check", false, now),
        None
    );
    assert_eq!(
        eval_fresh_gauge(&[], &[], &[], Some(120), &checks, "check", true, now),
        Some(Health::Down)
    );
    let ok_results = vec![
        vec_sample(&[("check", "shell")], "1"),
        vec_sample(&[("check", "surfaces")], "1"),
    ];
    let fresh_ts = vec![
        vec_sample(&[("check", "shell")], &(now - 30).to_string()),
        vec_sample(&[("check", "surfaces")], &(now - 45).to_string()),
    ];
    let budgets = vec![
        vec_sample(&[("check", "shell")], "120"),
        vec_sample(&[("check", "surfaces")], "120"),
    ];
    assert_eq!(
        eval_fresh_gauge(
            &ok_results,
            &fresh_ts,
            &budgets,
            None,
            &checks,
            "check",
            false,
            now
        ),
        Some(Health::Up)
    );
    // Stale surfaces check -> Down
    let stale_ts = vec![
        vec_sample(&[("check", "shell")], &(now - 30).to_string()),
        vec_sample(&[("check", "surfaces")], &(now - 200).to_string()),
    ];
    assert_eq!(
        eval_fresh_gauge(
            &ok_results,
            &stale_ts,
            &budgets,
            None,
            &checks,
            "check",
            false,
            now
        ),
        Some(Health::Down)
    );

    // Subject health fold: exporter up but pg_up=0 or missing fails closed
    let up = vec![
        vec_sample(&[("job", "postgres-exporter"), ("host", "db-1")], "1"),
        vec_sample(&[("job", "postgres-exporter"), ("host", "db-2")], "1"),
        vec_sample(&[("job", "node-exporter"), ("host", "app-1")], "1"),
    ];
    let subject = vec![vec_sample(
        &[("job", "postgres-exporter"), ("host", "db-1")],
        "0",
    )];
    let folded = fold_subject_health(up, subject, &["postgres-exporter".to_string()]);
    let map = vm_vector_map(folded, Fold::Max);
    assert_eq!(map[&("postgres-exporter".into(), "db-1".into())], 0.0);
    assert_eq!(map[&("postgres-exporter".into(), "db-2".into())], 0.0); // missing pg_up -> fail-closed
    assert_eq!(map[&("node-exporter".into(), "app-1".into())], 1.0); // non-exporter untouched
}

#[test]
fn assemble_rows_weights_by_sample_count_and_preserves_history_on_outage() {
    let cfg = Config::from_toml_str(
        r#"
[metrics]
k8s_namespace = "production"

[[groups]]
name = "Core"
  [[groups.services]]
  slug = "api"
  name = "API"
  jobs = ["api-old", "api-new"]
  deployments = ["api-server"]
"#,
    )
    .unwrap();

    let day1 = 1_700_000_000 / DAY_SECS * DAY_SECS;
    let day2 = day1 + DAY_SECS;

    let axis = vec![day1, day2];
    // Total outage right now: 0 ready out of 3 desired, empty `up`
    let rows = assemble_rows(
        &cfg,
        &axis,
        vec![],
        vec![
            vec_sample(&[("job", "api-old"), ("host", "prod")], "100"),
            vec_sample(&[("job", "api-new"), ("host", "prod")], "50"),
        ],
        vec![
            vec_sample(&[("job", "api-old"), ("host", "prod")], "900"),
            vec_sample(&[("job", "api-new"), ("host", "prod")], "100"),
        ],
        vec![
            mat_sample(
                &[("job", "api-old"), ("host", "prod")],
                &[(day1, "100"), (day2, "100")],
            ),
            mat_sample(&[("job", "api-new"), ("host", "prod")], &[(day2, "0")]),
        ],
        vec![
            mat_sample(
                &[("job", "api-old"), ("host", "prod")],
                &[(day1, "100"), (day2, "90")],
            ),
            mat_sample(&[("job", "api-new"), ("host", "prod")], &[(day2, "10")]),
        ],
        vec![vec_sample(&[("deployment", "api-server")], "3")],
        vec![vec_sample(&[("deployment", "api-server")], "0")],
        &HashMap::new(),
    );

    let svc = &rows[0].services[0];
    assert_eq!(svc.health, Health::Down);
    // Weighted 30d uptime: (100*900 + 50*100) / 1000 = 95.0
    assert!((svc.uptime_30d.unwrap() - 95.0).abs() < 1e-6);
    assert_eq!(svc.bars.len(), 2);
    assert!((svc.bars[0].1.unwrap() - 100.0).abs() < 1e-6);
    // Day 2: (100*90 + 0*10) / 100 = 90.0
    assert!((svc.bars[1].1.unwrap() - 90.0).abs() < 1e-6);
}

#[test]
fn utc_day_calendar_deploy_pairing_and_timeline_segments() {
    assert_eq!(parse_utc_day("1970-01-01"), Some(0));
    assert_eq!(parse_utc_day("2024-02-29"), Some(19_782 * DAY_SECS));
    assert_eq!(parse_utc_day("2023-02-29"), None);
    assert_eq!(parse_utc_day("2026-9-01"), None);

    let today = 1_000 * DAY_SECS;
    assert!(validate_timeline_day(today, today + 50, 366).is_ok());
    assert!(validate_timeline_day(today + DAY_SECS, today + 50, 366).is_err());
    assert!(validate_timeline_day(today - 365 * DAY_SECS, today + 50, 366).is_ok());
    assert!(validate_timeline_day(today - 366 * DAY_SECS, today + 50, 366).is_err());

    // Deploy pairing across midnight + SHA sanitization
    let day_start = 20_000 * DAY_SECS;
    let markers = vec![
        mat_sample(
            &[("event", "start"), ("sha", "abcdef1234567890")],
            &[(day_start - 120, "1")],
        ),
        mat_sample(
            &[
                ("event", "end"),
                ("sha", "abcdef1234567890"),
                ("result", "ok"),
            ],
            &[(day_start + 180, "1")],
        ),
        mat_sample(
            &[("event", "start"), ("sha", "not-valid-hex!")],
            &[(day_start + 3600, "1")],
        ),
    ];
    let paired = pair_deploys(&markers, 7200).unwrap();
    assert_eq!(paired.len(), 2);
    assert_eq!(paired[0].sha, "abcdef123456");
    assert_eq!(paired[0].finished_at, Some(day_start + 180));
    assert_eq!(paired[0].result.as_deref(), Some("ok"));
    assert_eq!(paired[1].sha, "");

    let day_deploys = timeline_deploys(markers, day_start, 7200).unwrap();
    assert_eq!(day_deploys.len(), 2);

    // Timeline segments with gap turning into Unknown
    let cfg = Config::from_toml_str(
        r#"
[[groups]]
name = "Core"
  [[groups.services]]
  slug = "api"
  name = "API"
  jobs = ["api"]
"#,
    )
    .unwrap();
    let svc = &cfg.groups[0].services[0];
    let (segs, last_obs) = timeline_segments(
        svc,
        vec![mat_sample(
            &[("job", "api"), ("host", "prod")],
            &[
                (day_start, "1"),
                (day_start + 15, "1"),
                (day_start + 30, "0"),
                (day_start + 200, "1"),
            ],
        )],
        day_start,
        day_start + 245,
        45,
    )
    .unwrap();
    assert_eq!(last_obs, Some(day_start + 200));
    assert_eq!(segs.len(), 4);
    assert_eq!(segs[0].level, TimelineLevel::Up);
    assert_eq!(segs[1].level, TimelineLevel::Down);
    assert_eq!(segs[2].level, TimelineLevel::Unknown);
    assert_eq!(segs[3].level, TimelineLevel::Up);
}

#[test]
fn banner_visibility_persistence_and_ct_eq() {
    assert!(ct_eq(b"secret-token", b"secret-token"));
    assert!(!ct_eq(b"secret-token", b"secret-tokeN"));
    assert!(!ct_eq(b"short", b"longer"));

    let active = IncidentBanner {
        id: "inc-1".into(),
        opened_at: 1000,
        updates: vec![BannerUpdate {
            status: BannerStatus::Investigating,
            note: Some("Checking".into()),
            at: 1000,
        }],
    };
    assert!(banner_is_visible(&active, 1500, 900, 3600));
    assert!(!banner_is_visible(&active, 5000, 900, 3600));

    let resolved = IncidentBanner {
        id: "inc-1".into(),
        opened_at: 1000,
        updates: vec![BannerUpdate {
            status: BannerStatus::Resolved,
            note: Some("Fixed".into()),
            at: 2000,
        }],
    };
    assert!(banner_is_visible(&resolved, 2500, 900, 3600));
    assert!(!banner_is_visible(&resolved, 3000, 900, 3600));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("incident.json");
    assert!(load_banner(&path).is_none());
    save_banner(&path, &Some(resolved.clone()));
    assert_eq!(load_banner(&path), Some(resolved));
    save_banner(&path, &None);
    assert!(load_banner(&path).is_none());
}

#[test]
fn timeline_cache_single_flight_and_drop_abandonment() {
    let cache = Mutex::new(TimelineCache::default());
    let key = TimelineKey {
        service_index: 0,
        day_start: 100 * DAY_SECS,
    };
    let today = 101 * DAY_SECS;
    let now = Instant::now();

    let owner = match cache
        .lock()
        .unwrap()
        .lookup_or_start(key, today, now, Duration::from_secs(5))
    {
        TimelineCacheLookup::Load(tx) => tx,
        _ => panic!("expected Load"),
    };

    // Second caller waits while first is loading
    assert!(matches!(
        cache
            .lock()
            .unwrap()
            .lookup_or_start(key, today, now, Duration::from_secs(5)),
        TimelineCacheLookup::Wait(_)
    ));

    // Dropping guard without finish abandons loading entry cleanly
    {
        let _guard = TimelineLoadGuard {
            cache: &cache,
            key,
            owner,
            finished: false,
        };
    }

    // Next caller gets Load again and finishes with a snapshot
    let owner2 =
        match cache
            .lock()
            .unwrap()
            .lookup_or_start(key, today, now, Duration::from_secs(5))
        {
            TimelineCacheLookup::Load(tx) => tx,
            _ => panic!("expected Load after abandonment"),
        };
    let guard2 = TimelineLoadGuard {
        cache: &cache,
        key,
        owner: owner2,
        finished: false,
    };
    guard2.finish(Some(TimelineSnapshot {
        service_name: "API".into(),
        day_start: key.day_start,
        generated_at: today + 10,
        last_observed_at: Some(today - 15),
        segments: vec![],
        deploys: vec![],
    }));

    assert!(matches!(
        cache
            .lock()
            .unwrap()
            .lookup_or_start(key, today, now, Duration::from_secs(5)),
        TimelineCacheLookup::Ready(_)
    ));
}

#[tokio::test]
async fn end_to_end_http_routes_incident_banner_and_vm_fallback() {
    let fail_vm = Arc::new(Mutex::new(false));
    let today_start = now_unix() / DAY_SECS * DAY_SECS;
    let yesterday_end = today_start;
    let two_days_ago_end = today_start - DAY_SECS;

    #[derive(serde::Deserialize)]
    struct PromQuery {
        query: String,
    }

    let mock_vm = Router::new()
        .route(
            "/api/v1/query",
            get(
                move |State(fail): State<Arc<Mutex<bool>>>, Query(q): Query<PromQuery>| async move {
                    if *fail.lock().unwrap() {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"status": "error", "error": "vm offline"})),
                        );
                    }
                    let qstr = q.query;
                    let result = if qstr.contains("probe_success") {
                        json!([{"metric": {}, "value": [today_start as f64, "1"]}])
                    } else if qstr.contains("kube_deployment_spec_replicas")
                        || qstr.contains("kube_deployment_status_replicas_available")
                    {
                        json!([{"metric": {"deployment": "api-server"}, "value": [today_start as f64, "3"]}])
                    } else if qstr.contains("spacetraders_deploy_info") {
                        json!([
                            {"metric": {"event": "start", "sha": "deadbeef123456"}, "values": [[(today_start - 3600) as f64, "1"]]},
                            {"metric": {"event": "end", "sha": "deadbeef123456", "result": "ok"}, "values": [[(today_start - 3500) as f64, "1"]]}
                        ])
                    } else if qstr.contains("[28d:1d]") || qstr.contains("[89d:1d]") || qstr.contains("[51w:1w]") {
                        let val = if qstr.contains("count_over_time") { "5760" } else { "100" };
                        json!([{"metric": {"job": "spacetraders-api", "host": "prod"}, "values": [[two_days_ago_end as f64, val], [yesterday_end as f64, val]]}])
                    } else if qstr.contains("avg_over_time") {
                        json!([{"metric": {"job": "spacetraders-api", "host": "prod"}, "value": [today_start as f64, "99.995"]}])
                    } else if qstr.contains("count_over_time") {
                        json!([{"metric": {"job": "spacetraders-api", "host": "prod"}, "value": [today_start as f64, "1000"]}])
                    } else if qstr.contains("spacetraders:service_up") && qstr.contains("s]") {
                        json!([{"metric": {"job": "spacetraders-api", "host": "prod"}, "values": [[today_start as f64, "1"], [(today_start + 15) as f64, "1"]]}])
                    } else {
                        json!([{"metric": {"job": "spacetraders-api", "host": "prod"}, "value": [today_start as f64, "1"]}])
                    };
                    (
                        StatusCode::OK,
                        Json(json!({"status": "success", "data": {"result": result}})),
                    )
                },
            ),
        )
        .with_state(fail_vm.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let vm_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, mock_vm).await.unwrap();
    });

    let cfg = Config::from_toml_str(&format!(
        r#"
[site]
title = "SpaceTraders Status"

[metrics]
url = "http://{vm_addr}"
recorded_up_series = "spacetraders:service_up"
k8s_namespace = "production"
page_cache_ttl_secs = 60

[deploys]
metric = "spacetraders_deploy_info"

[[groups]]
name = "Core"
icon = "🚀"
  [[groups.services]]
  slug = "api"
  name = "Game API"
  jobs = ["spacetraders-api"]
  deployments = ["api-server"]
    [[groups.services.signals]]
    kind = "probe"
    expr = 'min(probe_success{{job="blackbox"}})'
    mode = "worst"
    fail_closed = true
"#
    ))
    .unwrap();

    let tmp_dir = tempfile::tempdir().unwrap();
    let state_file = tmp_dir.path().join("incident.json");

    let state = Arc::new(AppState {
        config: cfg,
        assets: BrandingAssets::defaults(),
        client: reqwest::Client::new(),
        vm_url: format!("http://{vm_addr}"),
        banner: Mutex::new(None),
        admin_token: Some("super-secret-token".to_string()),
        state_file: Some(state_file.clone()),
        banner_max_stale_secs: 3600,
        page_cache: Mutex::new(None),
        last_vm_snapshot: Mutex::new(None),
        history_cache: Mutex::new(None),
        timeline_cache: Mutex::new(TimelineCache::default()),
    });

    let app = router(state.clone());

    // 1. /healthz
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 2. GET / renders branded HTML with service row and deploy row
    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("<title>SpaceTraders Status</title>"));
    assert!(html.contains("Game API"));
    assert!(html.contains("Deployments"));
    assert!(html.contains("Operational"));

    // 3. GET /api/status
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["schema_version"], 2);
    assert_eq!(body["status"], "up");
    assert_eq!(body["data_state"], "live");
    assert_eq!(body["services"][0]["slug"], "api");

    // 4. GET /api/deploys
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/deploys")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let deploys_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(deploys_body["schema_version"], 1);
    assert_eq!(deploys_body["deploys"][0]["sha"], "deadbeef1234");
    assert_eq!(deploys_body["deploys"][0]["result"], "ok");

    // 5. GET /history/90d & /history/1y
    for path in ["/history/90d", "/history/1y"] {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    // 6. GET /components/api/days/<today> and error cases
    let today_str = format_day(today_start);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/components/api/days/{today_str}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/components/nope/days/{today_str}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/components/api/days/not-a-date")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 7. POST /api/incidents auth + persistence + immediate cache invalidation
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/incidents")
                .header("authorization", "Bearer wrong")
                .body(Body::from(r#"{"id":"i1","status":"investigating"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/incidents")
                .header("authorization", "Bearer super-secret-token")
                .body(Body::from(
                    r#"{"id":"i1","status":"investigating","note":"Investigating latency"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(state_file.exists());

    // Banner is immediately visible on /api/status (page cache was invalidated)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status_with_banner: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(status_with_banner["incident"]["status"], "investigating");
    assert_eq!(
        status_with_banner["incident"]["note"],
        "Investigating latency"
    );

    // 8. When VM goes offline, serves historical_only fallback with Unknown status
    *fail_vm.lock().unwrap() = true;
    state.invalidate_page();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let fallback_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(fallback_body["data_state"], "historical_only");
    assert_eq!(fallback_body["status"], "unknown");
    assert_eq!(fallback_body["services"][0]["status"], "unknown");

    // Ensure historical_fallback drops today's partial bar directly
    let cached = state.last_vm_snapshot.lock().unwrap().clone().unwrap();
    let fb = historical_fallback(cached, now_unix(), None, "offline".into());
    for bar in &fb.rows[0].services[0].bars {
        assert!(bar.0 < today_start);
    }
}

#[tokio::test]
async fn live_up_series_allows_recorded_series_without_up_or_ksm() {
    let today_start = now_unix() / DAY_SECS * DAY_SECS;

    #[derive(serde::Deserialize)]
    struct PromQuery {
        query: String,
    }

    // Mock VM that ONLY serves `probe_success` and `spacetraders:service_up` —
    // neither `up` nor `kube_deployment_*` exists.
    let mock_vm = Router::new().route(
        "/api/v1/query",
        get(move |Query(q): Query<PromQuery>| async move {
            let qstr = q.query;
            let result = if qstr.contains("probe_success") {
                json!([{"metric": {}, "value": [today_start as f64, "1"]}])
            } else if qstr.contains("spacetraders:service_up")
                && !qstr.contains("over_time")
                && !qstr.contains("s]")
            {
                json!([{"metric": {"job": "spacetraders-api", "host": "production"}, "value": [today_start as f64, "1"]}])
            } else if qstr.contains("avg_over_time") {
                json!([{"metric": {"job": "spacetraders-api", "host": "production"}, "value": [today_start as f64, "100"]}])
            } else if qstr.contains("count_over_time") {
                json!([{"metric": {"job": "spacetraders-api", "host": "production"}, "value": [today_start as f64, "10"]}])
            } else {
                json!([])
            };
            (
                StatusCode::OK,
                Json(json!({"status": "success", "data": {"result": result}})),
            )
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let vm_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, mock_vm).await.unwrap();
    });

    let cfg = Config::from_toml_str(&format!(
        r#"
[site]
title = "SpaceTraders Status"

[metrics]
url = "http://{vm_addr}"
live_up_series = "spacetraders:service_up"
recorded_up_series = "spacetraders:service_up"
k8s_namespace = "production"

[[groups]]
name = "Core"
  [[groups.services]]
  slug = "api"
  name = "Game API"
  jobs = ["spacetraders-api"]
  deployments = ["api-server"]
    [[groups.services.signals]]
    kind = "probe"
    expr = 'min(probe_success{{app="api-server",check="up"}})'
    mode = "worst"
    fail_closed = true
"#
    ))
    .unwrap();

    let state = Arc::new(AppState {
        config: cfg,
        assets: BrandingAssets::defaults(),
        client: reqwest::Client::new(),
        vm_url: format!("http://{vm_addr}"),
        banner: Mutex::new(None),
        admin_token: None,
        state_file: None,
        banner_max_stale_secs: 21_600,
        page_cache: Mutex::new(None),
        last_vm_snapshot: Mutex::new(None),
        history_cache: Mutex::new(None),
        timeline_cache: Mutex::new(TimelineCache::default()),
    });

    let app = router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["status"], "up");
    assert_eq!(body["services"][0]["status"], "up");

    // On a fresh instance with only today's data, `/` must still render all 30 days
    // (29 grey "no data" bars + today's live green bar), not a single full-width bar.
    let html_resp = router(Arc::new(AppState {
        config: Config::from_toml_str(&format!(
            r#"
[site]
title = "SpaceTraders Status"

[metrics]
url = "http://{vm_addr}"
live_up_series = "spacetraders:service_up"
recorded_up_series = "spacetraders:service_up"
k8s_namespace = "production"

[[groups]]
name = "Core"
  [[groups.services]]
  slug = "api"
  name = "Game API"
  jobs = ["spacetraders-api"]
  deployments = ["api-server"]
    [[groups.services.signals]]
    kind = "probe"
    expr = 'min(probe_success{{app="api-server",check="up"}})'
    mode = "worst"
    fail_closed = true
"#
        ))
        .unwrap(),
        assets: BrandingAssets::defaults(),
        client: reqwest::Client::new(),
        vm_url: format!("http://{vm_addr}"),
        banner: Mutex::new(None),
        admin_token: None,
        state_file: None,
        banner_max_stale_secs: 21_600,
        page_cache: Mutex::new(None),
        last_vm_snapshot: Mutex::new(None),
        history_cache: Mutex::new(None),
        timeline_cache: Mutex::new(TimelineCache::default()),
    }))
    .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
    .await
    .unwrap();
    assert_eq!(html_resp.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(html_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let nodata_count = html.matches(r#"class="bar nodata""#).count();
    let perfect_count = html.matches(r#"class="bar perfect""#).count();
    assert_eq!(nodata_count, 29, "expected 29 no-data bars on day 1");
    assert_eq!(perfect_count, 1, "expected 1 green bar for today");
}
