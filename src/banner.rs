use std::path::Path;

use crate::model::{BannerStatus, IncidentBanner};

/// Whether a persisted banner should currently be displayed on the status page.
///
/// - Resolved banners linger for `linger_secs` after the resolve update so users
///   see the all-clear before the banner disappears.
/// - Active (unresolved) banners stay visible for up to `max_stale_secs` after
///   their latest update, preventing an abandoned incident from sticking forever.
pub fn banner_is_visible(
    banner: &IncidentBanner,
    now: u64,
    linger_secs: u64,
    max_stale_secs: u64,
) -> bool {
    let Some(current) = banner.current() else {
        return false;
    };
    let age = now.saturating_sub(current.at);
    match current.status {
        BannerStatus::Resolved => age < linger_secs,
        _ => age < max_stale_secs,
    }
}

pub fn load_banner(path: &Path) -> Option<IncidentBanner> {
    match std::fs::read_to_string(path) {
        Ok(raw) => match serde_json::from_str::<IncidentBanner>(&raw) {
            Ok(banner) => Some(banner),
            Err(err) => {
                tracing::warn!(
                    "failed to parse incident banner state {}: {err}",
                    path.display()
                );
                None
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            tracing::warn!(
                "failed to read incident banner state {}: {err}",
                path.display()
            );
            None
        }
    }
}

/// Atomically persist the banner state file (write sibling temp file + rename).
pub fn save_banner(path: &Path, banner: &Option<IncidentBanner>) {
    match banner {
        Some(b) => {
            let Ok(json) = serde_json::to_string_pretty(b) else {
                tracing::warn!("failed to serialize incident banner");
                return;
            };
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
                && let Err(err) = std::fs::create_dir_all(parent)
            {
                tracing::warn!(
                    "failed to create banner state dir {}: {err}",
                    parent.display()
                );
                return;
            }
            let tmp = path.with_extension("json.tmp");
            if let Err(err) = std::fs::write(&tmp, json) {
                tracing::warn!("failed to write temp banner state {}: {err}", tmp.display());
                return;
            }
            if let Err(err) = std::fs::rename(&tmp, path) {
                tracing::warn!(
                    "failed to atomically replace banner state {}: {err}",
                    path.display()
                );
            }
        }
        None => {
            if let Err(err) = std::fs::remove_file(path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!("failed to remove banner state {}: {err}", path.display());
            }
        }
    }
}

/// Constant-time byte slice equality for bearer token verification.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
