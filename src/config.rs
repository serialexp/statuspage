use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::Deserialize;

use crate::model::Policy;

pub const DEFAULT_LISTEN: &str = "127.0.0.1:8090";
pub const DEFAULT_VM_URL: &str = "http://127.0.0.1:8428";
pub const DEFAULT_RECORDED_UP_SERIES: &str = "status:service_up";
pub const DEFAULT_SCRAPE_STEP_SECS: u64 = 15;
pub const DEFAULT_TIMELINE_RETENTION_DAYS: u64 = 366;
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 10;
pub const DEFAULT_PAGE_CACHE_TTL_SECS: u64 = 5;
pub const DEFAULT_BANNER_LINGER_SECS: u64 = 900;
pub const DEFAULT_BANNER_MAX_STALE_SECS: u64 = 6 * 3600;
pub const DEFAULT_BANNER_NOTE_MAX_CHARS: usize = 140;
pub const DEFAULT_ADMIN_TOKEN_ENV: &str = "STATUSPAGE_ADMIN_TOKEN";
pub const DEFAULT_DEPLOY_MAX_DURATION_SECS: u64 = 2 * 3600;
pub const DEFAULT_RECENT_DEPLOYS_WINDOW_DAYS: u64 = 30;
pub const DEFAULT_RECENT_DEPLOYS_DEFAULT_DAYS: u64 = 7;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub site: SiteConfig,
    #[serde(default)]
    pub metrics: MetricsConfig,
    #[serde(default)]
    pub deploys: Option<DeploysConfig>,
    #[serde(default)]
    pub banner: BannerConfig,
    #[serde(default)]
    pub groups: Vec<ServiceGroupConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteConfig {
    #[serde(default = "default_site_title")]
    pub title: String,
    #[serde(default = "default_powered_by_name")]
    pub powered_by_name: String,
    #[serde(default = "default_powered_by_url")]
    pub powered_by_url: String,
    #[serde(default = "default_refresh_secs")]
    pub refresh_secs: u64,
    #[serde(default)]
    pub logo_path: Option<PathBuf>,
    #[serde(default)]
    pub favicon_ok_path: Option<PathBuf>,
    #[serde(default)]
    pub favicon_bad_path: Option<PathBuf>,
}

impl Default for SiteConfig {
    fn default() -> Self {
        Self {
            title: default_site_title(),
            powered_by_name: default_powered_by_name(),
            powered_by_url: default_powered_by_url(),
            refresh_secs: default_refresh_secs(),
            logo_path: None,
            favicon_ok_path: None,
            favicon_bad_path: None,
        }
    }
}

fn default_site_title() -> String {
    "Service Status".to_string()
}

fn default_powered_by_name() -> String {
    "VictoriaMetrics".to_string()
}

fn default_powered_by_url() -> String {
    "https://github.com/VictoriaMetrics/VictoriaMetrics".to_string()
}

fn default_refresh_secs() -> u64 {
    30
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsConfig {
    #[serde(default = "default_vm_url")]
    pub url: String,
    #[serde(default = "default_live_up_series")]
    pub live_up_series: String,
    #[serde(default = "default_recorded_up_series")]
    pub recorded_up_series: String,
    #[serde(default)]
    pub k8s_namespace: Option<String>,
    #[serde(default = "default_scrape_step_secs")]
    pub scrape_step_secs: u64,
    #[serde(default)]
    pub timeline_gap_secs: Option<u64>,
    #[serde(default = "default_timeline_retention_days")]
    pub timeline_retention_days: u64,
    #[serde(default = "default_request_timeout_secs")]
    pub request_timeout_secs: u64,
    #[serde(default = "default_page_cache_ttl_secs")]
    pub page_cache_ttl_secs: u64,
    #[serde(default)]
    pub subject_health: Option<SubjectHealthConfig>,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            url: default_vm_url(),
            live_up_series: default_live_up_series(),
            recorded_up_series: default_recorded_up_series(),
            k8s_namespace: None,
            scrape_step_secs: default_scrape_step_secs(),
            timeline_gap_secs: None,
            timeline_retention_days: default_timeline_retention_days(),
            request_timeout_secs: default_request_timeout_secs(),
            page_cache_ttl_secs: default_page_cache_ttl_secs(),
            subject_health: None,
        }
    }
}

impl MetricsConfig {
    pub fn effective_timeline_gap_secs(&self) -> u64 {
        self.timeline_gap_secs
            .unwrap_or_else(|| self.scrape_step_secs.saturating_mul(3))
    }

    pub fn request_timeout(&self) -> Duration {
        Duration::from_secs(self.request_timeout_secs)
    }

    pub fn page_cache_ttl(&self) -> Duration {
        Duration::from_secs(self.page_cache_ttl_secs)
    }
}

fn default_vm_url() -> String {
    DEFAULT_VM_URL.to_string()
}

fn default_live_up_series() -> String {
    "up".to_string()
}

fn default_recorded_up_series() -> String {
    DEFAULT_RECORDED_UP_SERIES.to_string()
}

fn default_scrape_step_secs() -> u64 {
    DEFAULT_SCRAPE_STEP_SECS
}

fn default_timeline_retention_days() -> u64 {
    DEFAULT_TIMELINE_RETENTION_DAYS
}

fn default_request_timeout_secs() -> u64 {
    DEFAULT_REQUEST_TIMEOUT_SECS
}

fn default_page_cache_ttl_secs() -> u64 {
    DEFAULT_PAGE_CACHE_TTL_SECS
}

/// Exporter subject-health folding configuration (e.g. `pg_up`, `redis_up`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubjectHealthConfig {
    /// Subject gauge metric names aggregated via `min by (job, host) (<metric>)`.
    pub metrics: Vec<String>,
    /// Scrape jobs that are expected to emit one of `metrics`. If an exporter in
    /// this list is scrapeable (`up == 1`) without emitting any subject gauge,
    /// its live health fails closed to `0`.
    #[serde(default)]
    pub exporter_jobs: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeploysConfig {
    /// Metric name carrying deploy start/end markers (e.g. `gothab_deploy_info`).
    pub metric: String,
    #[serde(default = "default_deploy_label")]
    pub label: String,
    /// Optional extra label selector inside `{...}` (e.g. `mode="up"`).
    #[serde(default)]
    pub selector: Option<String>,
    #[serde(default = "default_deploy_max_duration_secs")]
    pub max_duration_secs: u64,
    #[serde(default = "default_recent_deploys_window_days")]
    pub recent_window_days: u64,
    #[serde(default = "default_recent_deploys_default_days")]
    pub recent_default_days: u64,
}

fn default_deploy_label() -> String {
    "Deployments".to_string()
}

fn default_deploy_max_duration_secs() -> u64 {
    DEFAULT_DEPLOY_MAX_DURATION_SECS
}

fn default_recent_deploys_window_days() -> u64 {
    DEFAULT_RECENT_DEPLOYS_WINDOW_DAYS
}

fn default_recent_deploys_default_days() -> u64 {
    DEFAULT_RECENT_DEPLOYS_DEFAULT_DAYS
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BannerConfig {
    #[serde(default = "default_admin_token_env")]
    pub admin_token_env: String,
    #[serde(default = "default_banner_linger_secs")]
    pub linger_secs: u64,
    #[serde(default = "default_banner_max_stale_secs")]
    pub max_stale_secs: u64,
    #[serde(default = "default_banner_note_max_chars")]
    pub note_max_chars: usize,
}

impl Default for BannerConfig {
    fn default() -> Self {
        Self {
            admin_token_env: default_admin_token_env(),
            linger_secs: default_banner_linger_secs(),
            max_stale_secs: default_banner_max_stale_secs(),
            note_max_chars: default_banner_note_max_chars(),
        }
    }
}

fn default_admin_token_env() -> String {
    DEFAULT_ADMIN_TOKEN_ENV.to_string()
}

fn default_banner_linger_secs() -> u64 {
    DEFAULT_BANNER_LINGER_SECS
}

fn default_banner_max_stale_secs() -> u64 {
    DEFAULT_BANNER_MAX_STALE_SECS
}

fn default_banner_note_max_chars() -> usize {
    DEFAULT_BANNER_NOTE_MAX_CHARS
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceGroupConfig {
    pub name: String,
    #[serde(default)]
    pub icon: String,
    pub services: Vec<ServiceConfig>,
}

/// Which `(job, host)` instance set drives a service's historical bars and uptime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistorySource {
    /// Use every historical `(job, host)` key in the recorded series matching `jobs`.
    /// Preserves history bars across a total outage when live scrapes drop to zero.
    Persistent,
    /// Restrict history keys to currently scraped `(job, host)` instances so
    /// decommissioned host exporters drop out once retired.
    LiveInstances,
}

/// How a declarative live signal combines with the base service verdict.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalMode {
    /// Take the worse of the current verdict and this signal's verdict.
    #[default]
    Worst,
    /// Replace the base verdict when this signal produces a verdict (`Some`).
    Override,
    /// Only downgrade `Up`/`MostlyUp` to `Degraded` (never forces `Down`).
    CapDegraded,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZeroSeverity {
    #[default]
    Down,
    Degraded,
}

fn default_true() -> bool {
    true
}

/// Declarative live-health signal evaluated via standard PromQL.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SignalConfig {
    /// External or internal probe returning `> 0` when healthy (e.g. `probe_success`).
    Probe {
        expr: String,
        #[serde(default)]
        mode: SignalMode,
        /// When true, an empty result fails closed to `Down`. When false, empty is ignored.
        #[serde(default = "default_true")]
        fail_closed: bool,
    },
    /// Boolean gauge (`0` = unhealthy, `> 0` = healthy), e.g. `gothab_db_up` or
    /// `gothab_db_writable`. Absent series has no effect unless `fail_closed = true`.
    BooleanDown {
        expr: String,
        #[serde(default)]
        mode: SignalMode,
        #[serde(default)]
        on_zero: ZeroSeverity,
        #[serde(default)]
        fail_closed: bool,
    },
    /// Degrades the service when the scalar/max value is strictly greater than `threshold`
    /// (e.g. stranded blobs or stalled background queues).
    DegradeWhenGt {
        expr: String,
        #[serde(default)]
        threshold: f64,
    },
    /// 4-level ordinal health gauge (`0` = Down, `1` = Degraded, `2` = MostlyUp, `3` = Up).
    Ordinal {
        expr: String,
        #[serde(default = "default_override_mode")]
        mode: SignalMode,
        /// When true, an empty result fails closed to `Down`.
        #[serde(default)]
        fail_closed: bool,
    },
    /// Freshness-gated health check (covers both multi-check synthetic canaries and
    /// scheduler health gauges) using standard PromQL queries without `label_set`.
    FreshGauge {
        /// PromQL returning `0`/`1` check result(s). If `required_checks` is non-empty,
        /// series are matched by `check_label` (default `"check"`).
        result_expr: String,
        /// PromQL returning the Unix timestamp (seconds) of the last check evaluation
        /// or success.
        timestamp_expr: String,
        /// Optional PromQL returning per-check freshness budgets in seconds.
        #[serde(default)]
        budget_expr: Option<String>,
        /// Static freshness budget in seconds (used when `budget_expr` is omitted).
        #[serde(default)]
        max_age_secs: Option<u64>,
        /// Optional required values of `check_label` that must all be present, passing,
        /// and fresh.
        #[serde(default)]
        required_checks: Vec<String>,
        /// Label name identifying individual checks when `required_checks` is non-empty.
        #[serde(default = "default_check_label")]
        check_label: String,
        #[serde(default = "default_override_mode")]
        mode: SignalMode,
        /// When false (default), an empty response on all queries is treated as "not
        /// deployed yet" and returns `None`; once any series appears, all required
        /// checks fail closed. When true, even total absence fails closed to `Down`.
        #[serde(default)]
        fail_closed: bool,
    },
}

fn default_override_mode() -> SignalMode {
    SignalMode::Override
}

fn default_check_label() -> String {
    "check".to_string()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    pub slug: String,
    pub name: String,
    /// Recorded-series `job` labels used for 30d / 90d / 1y history & `up` fallback.
    pub jobs: Vec<String>,
    /// Optional narrower `job` labels used for the per-day 15s timeline. Defaults to `jobs`.
    #[serde(default)]
    pub timeline_jobs: Vec<String>,
    /// Optional custom PromQL range-vector expression base for an ordinal timeline
    /// (e.g. `gothab_agent_provider_health{provider="claude"}`). When set, the daily
    /// timeline reads this series directly and maps values with [`ordinal_health`].
    #[serde(default)]
    pub timeline_ordinal_expr: Option<String>,
    #[serde(default)]
    pub policy: Policy,
    #[serde(default)]
    pub history_source: Option<HistorySource>,
    /// Kubernetes Deployment names whose desired & available replicas are summed.
    #[serde(default)]
    pub deployments: Vec<String>,
    /// Optional declarative live-health signals applied on top of deployment/`up` health.
    #[serde(default)]
    pub signals: Vec<SignalConfig>,
}

impl ServiceConfig {
    pub fn effective_timeline_jobs(&self) -> &[String] {
        if self.timeline_jobs.is_empty() {
            &self.jobs
        } else {
            &self.timeline_jobs
        }
    }

    pub fn effective_history_source(&self) -> HistorySource {
        self.history_source.unwrap_or_else(|| {
            if !self.deployments.is_empty()
                || !self.signals.is_empty()
                || self.timeline_ordinal_expr.is_some()
            {
                HistorySource::Persistent
            } else {
                HistorySource::LiveInstances
            }
        })
    }
}

/// Resolved branding assets (base64 data URIs ready to embed in HTML).
#[derive(Debug, Clone)]
pub struct BrandingAssets {
    pub logo_data_uri: String,
    pub favicon_ok_data_uri: String,
    pub favicon_bad_data_uri: String,
    pub favicon_mime: String,
}

impl BrandingAssets {
    pub fn load(site: &SiteConfig, base_dir: &Path) -> anyhow::Result<Self> {
        let logo_data_uri = match &site.logo_path {
            Some(path) => file_to_data_uri(&resolve_path(base_dir, path))
                .with_context(|| format!("failed to load site.logo_path {:?}", path))?,
            None => svg_data_uri(DEFAULT_LOGO_SVG),
        };
        let (favicon_ok_data_uri, ok_mime) = match &site.favicon_ok_path {
            Some(path) => {
                let resolved = resolve_path(base_dir, path);
                let mime = mime_for_path(&resolved);
                let uri = file_to_data_uri(&resolved)
                    .with_context(|| format!("failed to load site.favicon_ok_path {:?}", path))?;
                (uri, mime.to_string())
            }
            None => (
                svg_data_uri(DEFAULT_FAVICON_OK_SVG),
                "image/svg+xml".to_string(),
            ),
        };
        let favicon_bad_data_uri = match &site.favicon_bad_path {
            Some(path) => file_to_data_uri(&resolve_path(base_dir, path))
                .with_context(|| format!("failed to load site.favicon_bad_path {:?}", path))?,
            None => svg_data_uri(DEFAULT_FAVICON_BAD_SVG),
        };
        Ok(Self {
            logo_data_uri,
            favicon_ok_data_uri,
            favicon_bad_data_uri,
            favicon_mime: ok_mime,
        })
    }

    pub fn defaults() -> Self {
        Self {
            logo_data_uri: svg_data_uri(DEFAULT_LOGO_SVG),
            favicon_ok_data_uri: svg_data_uri(DEFAULT_FAVICON_OK_SVG),
            favicon_bad_data_uri: svg_data_uri(DEFAULT_FAVICON_BAD_SVG),
            favicon_mime: "image/svg+xml".to_string(),
        }
    }

    pub fn favicon_data_uri(&self, all_ok: bool) -> &str {
        if all_ok {
            &self.favicon_ok_data_uri
        } else {
            &self.favicon_bad_data_uri
        }
    }
}

fn resolve_path(base_dir: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base_dir.join(path)
    }
}

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("webp") => "image/webp",
        Some("jpg" | "jpeg") => "image/jpeg",
        _ => "image/png",
    }
}

fn file_to_data_uri(path: &Path) -> anyhow::Result<String> {
    let bytes = std::fs::read(path)?;
    let mime = mime_for_path(path);
    Ok(format!("data:{mime};base64,{}", base64_encode(&bytes)))
}

fn svg_data_uri(svg: &str) -> String {
    format!(
        "data:image/svg+xml;base64,{}",
        base64_encode(svg.as_bytes())
    )
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

const DEFAULT_LOGO_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><rect width="32" height="32" rx="8" fill="#0f172a"/><path d="M7 17h4l3-7 4 12 3-5h4" fill="none" stroke="#38bdf8" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"/></svg>"##;
const DEFAULT_FAVICON_OK_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><circle cx="16" cy="16" r="15" fill="#16a34a"/><path d="M9.5 16.5l4.2 4.2 8.8-9.2" fill="none" stroke="#fff" stroke-width="3" stroke-linecap="round" stroke-linejoin="round"/></svg>"##;
const DEFAULT_FAVICON_BAD_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><circle cx="16" cy="16" r="15" fill="#ef4444"/><path d="M11 11l10 10M21 11L11 21" fill="none" stroke="#fff" stroke-width="3" stroke-linecap="round"/></svg>"##;

impl Config {
    pub fn from_file(path: &Path) -> anyhow::Result<(Self, BrandingAssets)> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        let config = Self::from_toml_str(&content)?;
        let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let assets = BrandingAssets::load(&config.site, base_dir)?;
        Ok((config, assets))
    }

    pub fn from_toml_str(content: &str) -> anyhow::Result<Self> {
        let config: Self = toml::from_str(content).context("failed to parse TOML configuration")?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.site.title.trim().is_empty() {
            bail!("site.title must not be empty");
        }
        if self.metrics.live_up_series.trim().is_empty() {
            bail!("metrics.live_up_series must not be empty");
        }
        if !is_valid_metric_name(&self.metrics.live_up_series) {
            bail!(
                "metrics.live_up_series {:?} is not a valid PromQL metric name",
                self.metrics.live_up_series
            );
        }
        if self.metrics.recorded_up_series.trim().is_empty() {
            bail!("metrics.recorded_up_series must not be empty");
        }
        if !is_valid_metric_name(&self.metrics.recorded_up_series) {
            bail!(
                "metrics.recorded_up_series {:?} is not a valid PromQL metric name",
                self.metrics.recorded_up_series
            );
        }
        if self.metrics.scrape_step_secs == 0 {
            bail!("metrics.scrape_step_secs must be > 0");
        }
        if self.metrics.effective_timeline_gap_secs() < self.metrics.scrape_step_secs {
            bail!("metrics.timeline_gap_secs must be >= metrics.scrape_step_secs");
        }
        if self.metrics.timeline_retention_days == 0 {
            bail!("metrics.timeline_retention_days must be > 0");
        }
        if self.metrics.request_timeout_secs == 0 {
            bail!("metrics.request_timeout_secs must be > 0");
        }
        if let Some(sh) = &self.metrics.subject_health {
            for metric in &sh.metrics {
                if !is_valid_metric_name(metric) {
                    bail!("metrics.subject_health metric {:?} is invalid", metric);
                }
            }
            for job in &sh.exporter_jobs {
                if job.trim().is_empty() || contains_promql_escape_hazard(job) {
                    bail!("metrics.subject_health exporter_job {:?} is invalid", job);
                }
            }
        }
        if let Some(deploys) = &self.deploys {
            if !is_valid_metric_name(&deploys.metric) {
                bail!(
                    "deploys.metric {:?} is not a valid PromQL metric name",
                    deploys.metric
                );
            }
            if deploys.max_duration_secs == 0 {
                bail!("deploys.max_duration_secs must be > 0");
            }
            if deploys.recent_window_days == 0 || deploys.recent_default_days == 0 {
                bail!("deploys recent_window_days and recent_default_days must be > 0");
            }
        }
        if self.groups.is_empty() {
            bail!("at least one [[groups]] entry is required");
        }

        let mut seen_slugs = HashSet::new();
        let mut seen_names = HashSet::new();
        let mut total_services = 0usize;
        let mut needs_k8s_namespace = false;

        for group in &self.groups {
            if group.name.trim().is_empty() {
                bail!("group.name must not be empty");
            }
            if group.services.is_empty() {
                bail!("group {:?} must define at least one service", group.name);
            }
            for svc in &group.services {
                total_services += 1;
                if !is_valid_slug(&svc.slug) {
                    bail!(
                        "service slug {:?} must be non-empty lowercase ASCII [a-z0-9-]",
                        svc.slug
                    );
                }
                if !seen_slugs.insert(svc.slug.as_str()) {
                    bail!("duplicate service slug {:?}", svc.slug);
                }
                if svc.name.trim().is_empty() {
                    bail!("service {:?} must have a non-empty name", svc.slug);
                }
                if !seen_names.insert(svc.name.as_str()) {
                    bail!("duplicate service name {:?}", svc.name);
                }
                if svc.jobs.is_empty() {
                    bail!("service {:?} must define at least one job", svc.slug);
                }
                for job in svc.jobs.iter().chain(svc.timeline_jobs.iter()) {
                    if job.trim().is_empty() || contains_promql_escape_hazard(job) {
                        bail!("service {:?} has invalid job label {:?}", svc.slug, job);
                    }
                }
                if !svc.deployments.is_empty() {
                    needs_k8s_namespace = true;
                }
                for signal in &svc.signals {
                    if let SignalConfig::FreshGauge {
                        budget_expr,
                        max_age_secs,
                        result_expr,
                        timestamp_expr,
                        ..
                    } = signal
                    {
                        if result_expr.trim().is_empty() || timestamp_expr.trim().is_empty() {
                            bail!(
                                "service {:?} fresh_gauge requires non-empty result_expr and timestamp_expr",
                                svc.slug
                            );
                        }
                        if budget_expr.is_none() && max_age_secs.is_none() {
                            bail!(
                                "service {:?} fresh_gauge requires either budget_expr or max_age_secs",
                                svc.slug
                            );
                        }
                    }
                }
            }
        }

        if total_services == 0 {
            bail!("at least one service is required");
        }
        if needs_k8s_namespace
            && self
                .metrics
                .k8s_namespace
                .as_deref()
                .is_none_or(|ns| ns.trim().is_empty())
        {
            bail!("metrics.k8s_namespace is required when any service specifies `deployments`");
        }

        Ok(())
    }

    pub fn all_services(
        &self,
    ) -> impl Iterator<Item = (usize, &ServiceGroupConfig, &ServiceConfig)> {
        let mut idx = 0usize;
        self.groups.iter().flat_map(move |group| {
            group.services.iter().map(move |svc| {
                let current = idx;
                idx += 1;
                (current, group, svc)
            })
        })
    }

    pub fn service_by_slug(&self, slug: &str) -> Option<(usize, &ServiceConfig)> {
        self.all_services()
            .find(|(_, _, svc)| svc.slug == slug)
            .map(|(idx, _, svc)| (idx, svc))
    }

    pub fn all_jobs_regex(&self) -> String {
        let mut jobs = Vec::new();
        let mut seen = HashSet::new();
        for (_, _, svc) in self.all_services() {
            for job in &svc.jobs {
                if seen.insert(job.as_str()) {
                    jobs.push(escape_promql_regex(job));
                }
            }
        }
        jobs.join("|")
    }

    pub fn has_deployments(&self) -> bool {
        self.all_services()
            .any(|(_, _, svc)| !svc.deployments.is_empty())
    }
}

fn is_valid_metric_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_' || first == ':')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
}

fn is_valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !slug.starts_with('-')
        && !slug.ends_with('-')
}

fn contains_promql_escape_hazard(s: &str) -> bool {
    s.contains('"') || s.contains('\\') || s.contains('\n') || s.contains('\r')
}

pub fn escape_promql_regex(literal: &str) -> String {
    let mut out = String::with_capacity(literal.len());
    for ch in literal.chars() {
        if matches!(
            ch,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}
