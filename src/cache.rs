use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::model::{HistorySnapshot, StatusSnapshot, TimelineSnapshot};

pub const TIMELINE_CACHE_MAX_ENTRIES: usize = 4_096;
pub const MAX_CACHED_SEGMENTS: usize = 100_000;

pub struct CachedPage {
    pub snapshot: StatusSnapshot,
    pub built_at: Instant,
}

impl CachedPage {
    pub fn is_fresh_at(&self, now: Instant, ttl: Duration) -> bool {
        now.duration_since(self.built_at) < ttl
    }
}

pub struct CachedHistory {
    pub snapshot: HistorySnapshot,
    pub built_at: Instant,
}

impl CachedHistory {
    pub fn is_fresh_at(&self, now: Instant, ttl: Duration) -> bool {
        now.duration_since(self.built_at) < ttl
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimelineKey {
    pub service_index: usize,
    pub day_start: u64,
}

enum TimelineCacheEntry {
    Ready {
        snapshot: TimelineSnapshot,
        built_at: Instant,
    },
    Loading(tokio::sync::watch::Sender<u64>),
}

#[derive(Default)]
pub struct TimelineCache {
    entries: HashMap<TimelineKey, TimelineCacheEntry>,
}

pub enum TimelineCacheLookup {
    Ready(TimelineSnapshot),
    Wait(tokio::sync::watch::Receiver<u64>),
    Load(tokio::sync::watch::Sender<u64>),
}

pub struct TimelineLoadGuard<'a> {
    pub cache: &'a Mutex<TimelineCache>,
    pub key: TimelineKey,
    pub owner: tokio::sync::watch::Sender<u64>,
    pub finished: bool,
}

impl TimelineLoadGuard<'_> {
    pub fn finish(mut self, snapshot: Option<TimelineSnapshot>) {
        self.cache
            .lock()
            .unwrap()
            .finish(self.key, &self.owner, snapshot);
        self.finished = true;
    }
}

impl Drop for TimelineLoadGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.cache
                .lock()
                .unwrap()
                .abandon_loading(self.key, &self.owner);
        }
    }
}

impl TimelineCache {
    pub fn lookup_or_start(
        &mut self,
        key: TimelineKey,
        today: u64,
        now: Instant,
        today_ttl: Duration,
    ) -> TimelineCacheLookup {
        let expired_today = matches!(
            self.entries.get(&key),
            Some(TimelineCacheEntry::Ready { built_at, .. })
                if key.day_start == today && now.duration_since(*built_at) >= today_ttl
        );
        if expired_today {
            self.entries.remove(&key);
        }

        match self.entries.get(&key) {
            Some(TimelineCacheEntry::Ready { snapshot, .. }) => {
                TimelineCacheLookup::Ready(snapshot.clone())
            }
            Some(TimelineCacheEntry::Loading(owner)) => {
                TimelineCacheLookup::Wait(owner.subscribe())
            }
            None => {
                let (owner, _rx) = tokio::sync::watch::channel(0);
                self.entries
                    .insert(key, TimelineCacheEntry::Loading(owner.clone()));
                TimelineCacheLookup::Load(owner)
            }
        }
    }

    pub fn abandon_loading(&mut self, key: TimelineKey, owner: &tokio::sync::watch::Sender<u64>) {
        let still_owner = matches!(
            self.entries.get(&key),
            Some(TimelineCacheEntry::Loading(current)) if current.same_channel(owner)
        );
        if still_owner {
            self.entries.remove(&key);
            let _ = owner.send(1);
        }
    }

    pub fn finish(
        &mut self,
        key: TimelineKey,
        owner: &tokio::sync::watch::Sender<u64>,
        snapshot: Option<TimelineSnapshot>,
    ) {
        let still_owner = matches!(
            self.entries.get(&key),
            Some(TimelineCacheEntry::Loading(current)) if current.same_channel(owner)
        );
        if !still_owner {
            return;
        }
        match snapshot {
            Some(snapshot) => {
                self.entries.insert(
                    key,
                    TimelineCacheEntry::Ready {
                        snapshot,
                        built_at: Instant::now(),
                    },
                );
                self.evict_ready_entries();
            }
            None => {
                self.entries.remove(&key);
            }
        }
        let _ = owner.send(1);
    }

    fn evict_ready_entries(&mut self) {
        let snapshot_items =
            |snapshot: &TimelineSnapshot| snapshot.segments.len() + snapshot.deploys.len();
        let mut total_segments: usize = self
            .entries
            .values()
            .map(|entry| match entry {
                TimelineCacheEntry::Ready { snapshot, .. } => snapshot_items(snapshot),
                TimelineCacheEntry::Loading(_) => 0,
            })
            .sum();

        if self.entries.len() <= TIMELINE_CACHE_MAX_ENTRIES && total_segments <= MAX_CACHED_SEGMENTS
        {
            return;
        }

        let mut victims: Vec<(TimelineKey, Instant, usize)> = self
            .entries
            .iter()
            .filter_map(|(&key, entry)| match entry {
                TimelineCacheEntry::Ready { snapshot, built_at } => {
                    Some((key, *built_at, snapshot_items(snapshot)))
                }
                TimelineCacheEntry::Loading(_) => None,
            })
            .collect();
        victims.sort_unstable_by_key(|&(_, built_at, _)| built_at);

        for (key, _, segments) in victims {
            if self.entries.len() <= TIMELINE_CACHE_MAX_ENTRIES
                && total_segments <= MAX_CACHED_SEGMENTS
            {
                break;
            }
            if self.entries.remove(&key).is_some() {
                total_segments = total_segments.saturating_sub(segments);
            }
        }
    }
}
