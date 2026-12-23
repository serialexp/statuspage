use serde::{Deserialize, Serialize};

/// Live public health verdict for a service or overall status page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Up,
    MostlyUp,
    Degraded,
    Down,
    /// The monitoring backend could not provide a current verdict. Used only in
    /// historical fallback responses; health policies never produce it.
    Unknown,
}

impl Health {
    /// `(badge label, CSS class)` for HTML rendering.
    pub fn render(self) -> (&'static str, &'static str) {
        match self {
            Health::Up => ("Operational", "up"),
            Health::MostlyUp => ("Operational", "mostly-up"),
            Health::Degraded => ("Degraded", "degraded"),
            Health::Down => ("Down", "down"),
            Health::Unknown => ("Uncertain", "unknown"),
        }
    }

    pub fn severity(self) -> u8 {
        match self {
            Health::Up => 0,
            Health::MostlyUp => 1,
            Health::Degraded => 2,
            Health::Down => 3,
            Health::Unknown => 4,
        }
    }

    pub fn timeline_level(self) -> TimelineLevel {
        match self {
            Health::Up => TimelineLevel::Up,
            Health::MostlyUp => TimelineLevel::MostlyUp,
            Health::Degraded => TimelineLevel::Degraded,
            Health::Down => TimelineLevel::Down,
            Health::Unknown => TimelineLevel::Unknown,
        }
    }
}

/// Return the less healthy of two independent service verdicts.
pub fn worst_health(left: Health, right: Health) -> Health {
    if left.severity() >= right.severity() {
        left
    } else {
        right
    }
}

/// How a display service derives its [`Health`] from live instance counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Policy {
    /// Single service or small redundant set: green when every instance is up,
    /// red when all are down (or none are observable), amber when a subset is down.
    #[default]
    Standard,
    /// Large redundant fleet: tolerate one down instance as degraded, two or
    /// more down as red.
    Fleet,
}

impl Policy {
    pub fn health(self, up: usize, total: usize) -> Health {
        if total == 0 {
            return Health::Down;
        }
        let down = total - up;
        match self {
            Policy::Standard => {
                if down == 0 {
                    Health::Up
                } else if up == 0 {
                    Health::Down
                } else {
                    Health::Degraded
                }
            }
            Policy::Fleet => match down {
                0 => Health::Up,
                1 => Health::Degraded,
                _ => Health::Down,
            },
        }
    }
}

/// Verdict for a Kubernetes Deployment from kube-state-metrics' authoritative
/// ready-vs-desired replica counts.
pub fn deployment_health(ready: f64, desired: f64) -> Health {
    let ready = ready.round() as i64;
    let desired = desired.round() as i64;
    if desired <= 0 || ready <= 0 {
        Health::Down
    } else if ready >= desired {
        Health::Up
    } else {
        Health::Degraded
    }
}

/// Map a 4-level ordinal health gauge (`0` = Down, `1` = Degraded, `2` = MostlyUp,
/// `>= 2.5` = Up) onto [`Health`]. Non-finite values fail closed to [`Health::Down`].
pub fn ordinal_health(value: f64) -> Health {
    if !value.is_finite() || value < 0.5 {
        Health::Down
    } else if value < 1.5 {
        Health::Degraded
    } else if value < 2.5 {
        Health::MostlyUp
    } else {
        Health::Up
    }
}

/// Daily-bar colour thresholds (mean availability % for the day).
pub const DAILY_PERFECT_THRESHOLD: f64 = 99.99;
pub const DAILY_UP_THRESHOLD: f64 = 99.0;
pub const DAILY_DEGRADED_THRESHOLD: f64 = 95.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarLevel {
    Perfect,
    Partial,
    Degraded,
    Down,
}

impl BarLevel {
    pub fn css_class(self) -> &'static str {
        match self {
            BarLevel::Perfect => "perfect",
            BarLevel::Partial => "partial",
            BarLevel::Degraded => "degraded",
            BarLevel::Down => "down",
        }
    }
}

pub fn bar_level(avail: f64) -> BarLevel {
    if avail >= DAILY_PERFECT_THRESHOLD {
        BarLevel::Perfect
    } else if avail >= DAILY_UP_THRESHOLD {
        BarLevel::Partial
    } else if avail >= DAILY_DEGRADED_THRESHOLD {
        BarLevel::Degraded
    } else {
        BarLevel::Down
    }
}

/// One historical day's bar: `(day_start_unix_ts, mean_availability_percent)`.
pub type DayBar = (u64, Option<f64>);

/// One rendered service row on the main status page.
#[derive(Debug, Clone)]
pub struct ServiceRow {
    pub slug: String,
    pub name: String,
    pub health: Health,
    pub uptime_30d: Option<f64>,
    pub bars: Vec<DayBar>,
}

/// One rendered group of service rows on the main status page.
#[derive(Debug, Clone)]
pub struct GroupRows {
    pub name: String,
    pub icon: String,
    pub services: Vec<ServiceRow>,
}

#[derive(Debug, Clone)]
pub enum SnapshotDataState {
    Live,
    HistoricalOnly {
        last_vm_success_at: u64,
        history_through: u64,
        error: String,
    },
}

#[derive(Debug, Clone)]
pub struct StatusSnapshot {
    pub rows: Vec<GroupRows>,
    pub deploys_by_day: Vec<Vec<u64>>,
    pub recent_deploys: Option<Vec<TimelineDeploy>>,
    pub banner: Option<IncidentBanner>,
    pub generated_at: u64,
    pub data_state: SnapshotDataState,
}

#[derive(Debug, Clone)]
pub struct HistoryRow {
    pub group_name: String,
    pub group_icon: String,
    pub service_slug: String,
    pub service_name: String,
    pub uptime_90d: Option<f64>,
    pub bars_90d: Vec<DayBar>,
    pub uptime_1y: Option<f64>,
    pub bars_1y: Vec<DayBar>,
}

#[derive(Debug, Clone)]
pub struct HistorySnapshot {
    pub rows: Vec<HistoryRow>,
    pub generated_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineLevel {
    Up,
    MostlyUp,
    Degraded,
    Down,
    Unknown,
}

impl TimelineLevel {
    pub fn label(self) -> &'static str {
        match self {
            TimelineLevel::Up => "Operational",
            TimelineLevel::MostlyUp => "Mostly operational",
            TimelineLevel::Degraded => "Degraded",
            TimelineLevel::Down => "Down",
            TimelineLevel::Unknown => "No data",
        }
    }

    pub fn css_class(self) -> &'static str {
        match self {
            TimelineLevel::Up => "up",
            TimelineLevel::MostlyUp => "mostly-up",
            TimelineLevel::Degraded => "degraded",
            TimelineLevel::Down => "down",
            TimelineLevel::Unknown => "unknown",
        }
    }

    pub fn severity(self) -> u8 {
        match self {
            TimelineLevel::Up => 0,
            TimelineLevel::MostlyUp => 1,
            TimelineLevel::Degraded => 2,
            TimelineLevel::Down => 3,
            TimelineLevel::Unknown => 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineSegment {
    pub start: u64,
    pub end: u64,
    pub level: TimelineLevel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineDeploy {
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub sha: String,
    pub result: Option<String>,
}

impl TimelineDeploy {
    pub fn is_pending_at(&self, now: u64, max_duration_secs: u64) -> bool {
        self.finished_at.is_none()
            && now >= self.started_at
            && now.saturating_sub(self.started_at) < max_duration_secs
    }

    pub fn shaded_end_at(&self, now: u64, max_duration_secs: u64) -> Option<u64> {
        if let Some(finished_at) = self.finished_at {
            Some(finished_at)
        } else if self.is_pending_at(now, max_duration_secs) {
            Some(now)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct TimelineSnapshot {
    pub service_name: String,
    pub day_start: u64,
    pub generated_at: u64,
    pub last_observed_at: Option<u64>,
    pub segments: Vec<TimelineSegment>,
    pub deploys: Vec<TimelineDeploy>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BannerStatus {
    Investigating,
    Identified,
    Fixing,
    Resolved,
}

impl BannerStatus {
    pub fn label(self) -> &'static str {
        match self {
            BannerStatus::Investigating => "Investigating",
            BannerStatus::Identified => "Identified",
            BannerStatus::Fixing => "Fixing",
            BannerStatus::Resolved => "Resolved",
        }
    }

    pub fn css_class(self) -> &'static str {
        match self {
            BannerStatus::Resolved => "resolved",
            _ => "active",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BannerUpdate {
    pub status: BannerStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncidentBanner {
    pub id: String,
    pub opened_at: u64,
    pub updates: Vec<BannerUpdate>,
}

impl IncidentBanner {
    pub fn current(&self) -> Option<&BannerUpdate> {
        self.updates.last()
    }
}
