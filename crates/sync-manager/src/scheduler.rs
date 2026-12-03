//! Automatic scheduling and platform filesystem hints.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use sync_core::{GenerationId, policy::WATCHED_SAFETY_CHECK_INTERVAL};

use crate::{platform::LocalCheckpoint, snapshot::ChangeCause};

pub(crate) const QUIET: TimeDelta = TimeDelta::seconds(2);
pub(crate) const COOLDOWN: TimeDelta = TimeDelta::seconds(30);
pub(crate) const MAX_RETRY_COUNT: u32 = 7;

#[derive(Debug)]
pub(crate) struct PendingChange {
    first: DateTime<Utc>,
    last: DateTime<Utc>,
    pub cause: ChangeCause,
}

impl PendingChange {
    fn new(now: DateTime<Utc>, cause: ChangeCause) -> Self {
        Self {
            first: now,
            last: now,
            cause,
        }
    }

    fn notice(&mut self, now: DateTime<Utc>, cause: ChangeCause) {
        self.last = now;
        self.cause = cause;
    }

    pub fn due_at(&self) -> DateTime<Utc> {
        (self.last + TimeDelta::seconds(45)).min(self.first + TimeDelta::minutes(5))
    }

    pub fn suspend_for(&mut self, duration: TimeDelta) {
        self.first += duration;
        self.last += duration;
    }
}

#[derive(Debug)]
pub(crate) struct Schedule {
    pub generation: GenerationId,
    pub last_finished: DateTime<Utc>,
    pub retry_at: Option<DateTime<Utc>>,
    pub quota_retry_at: Option<DateTime<Utc>>,
    pub retry_count: u32,
    pub hint_at: Option<DateTime<Utc>>,
    pub pending: Option<PendingChange>,
    pub local: Option<LocalCheckpoint>,
    pub local_checked_at: Option<DateTime<Utc>>,
    /// Local watch sampled before the last successful full sync.
    pub synced_local: Option<LocalCheckpoint>,
}

impl Schedule {
    pub fn new(generation: GenerationId, last_finished: DateTime<Utc>) -> Self {
        Self {
            generation,
            last_finished,
            retry_at: None,
            quota_retry_at: None,
            retry_count: 0,
            hint_at: None,
            pending: None,
            local: None,
            local_checked_at: None,
            synced_local: None,
        }
    }

    pub fn notice(&mut self, now: DateTime<Utc>, cause: ChangeCause) {
        match self.pending.as_mut() {
            Some(pending) => pending.notice(now, cause),
            None => self.pending = Some(PendingChange::new(now, cause)),
        }
    }

    fn next_poll(&self, interval_secs: u64, hourly_slot: Option<i64>) -> DateTime<Utc> {
        let Some(offset_secs) = hourly_slot else {
            return self.last_finished + TimeDelta::seconds(interval_secs.clamp(60, 86_400) as i64);
        };
        let hour = WATCHED_SAFETY_CHECK_INTERVAL.as_secs() as i64;
        let earliest = self.last_finished + TimeDelta::seconds(hour / 2);
        let hour_start = earliest.timestamp().div_euclid(hour) * hour;
        let slot = DateTime::from_timestamp(hour_start + offset_secs, 0)
            .expect("hourly slot is within the scheduler's timestamp range");
        if slot < earliest {
            slot + TimeDelta::seconds(hour)
        } else {
            slot
        }
    }

    pub fn next_check(&self, interval_secs: u64, hourly_slot: Option<i64>) -> DateTime<Utc> {
        // A network hint cannot distinguish a resolved outage from throttling,
        // which also uses retryable backoff.
        if let Some(retry_at) = self.retry_deadline() {
            return retry_at;
        }
        let poll = self.next_poll(interval_secs, hourly_slot);
        self.hint_at.map_or(poll, |hint| {
            poll.min((self.last_finished + COOLDOWN).max(hint + QUIET))
        })
    }

    pub fn retry_deadline(&self) -> Option<DateTime<Utc>> {
        self.retry_at.max(self.quota_retry_at)
    }

    pub fn finish(&mut self, now: DateTime<Utc>, retryable: bool, run_id: &str) {
        self.last_finished = now;
        self.retry_count = if retryable {
            (self.retry_count + 1).min(MAX_RETRY_COUNT)
        } else {
            0
        };
        self.retry_at = retryable.then(|| now + backoff(self.retry_count, run_id));
    }
}

/// Jitter is stable across restarts and spread by each run's random UUID.
pub(crate) fn backoff(attempt: u32, run_id: &str) -> TimeDelta {
    let base = (30 * (1 << attempt.saturating_sub(1).min(MAX_RETRY_COUNT - 1))).min(1500);
    let hash = run_id.bytes().fold(0_u64, |hash, byte| {
        hash.wrapping_mul(31).wrapping_add(u64::from(byte))
    });
    TimeDelta::seconds(base + (hash % (base as u64 / 5 + 1)) as i64)
}

/// A root watcher provides disposable hints. Interval runs remain the source of
/// reconciliation even when registration fails or the platform drops events.
pub trait LocalChangeWatcher: Send {
    fn set_roots(&mut self, roots: &BTreeSet<PathBuf>);
    fn take_changed_roots(&mut self) -> BTreeSet<PathBuf>;
}

#[derive(Default)]
struct PendingHints {
    roots: BTreeSet<PathBuf>,
    changed: BTreeSet<PathBuf>,
}

pub(crate) struct NativeWatcher {
    watcher: Option<RecommendedWatcher>,
    pending: Arc<Mutex<PendingHints>>,
    watched: BTreeSet<PathBuf>,
}

impl NativeWatcher {
    pub fn new() -> Self {
        let pending = Arc::new(Mutex::new(PendingHints::default()));
        let callback_state = Arc::clone(&pending);
        let watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            let mut pending = callback_state.lock().unwrap();
            let affected: Vec<_> = match result {
                Ok(event) if event.need_rescan() => pending.roots.iter().cloned().collect(),
                Ok(event) if !matches!(event.kind, EventKind::Access(_)) => pending
                    .roots
                    .iter()
                    .filter(|root| event.paths.iter().any(|path| path.starts_with(root)))
                    .cloned()
                    .collect(),
                Err(_) => pending.roots.iter().cloned().collect(),
                _ => Vec::new(),
            };
            pending.changed.extend(affected);
        });
        Self {
            watcher: watcher
                .map_err(|err| eprintln!("File notifications unavailable: {err}"))
                .ok(),
            pending,
            watched: BTreeSet::new(),
        }
    }
}

impl LocalChangeWatcher for NativeWatcher {
    fn set_roots(&mut self, roots: &BTreeSet<PathBuf>) {
        let Some(watcher) = self.watcher.as_mut() else {
            return;
        };
        self.pending.lock().unwrap().roots.clone_from(roots);
        for root in self.watched.difference(roots) {
            let _ = watcher.unwatch(root);
        }
        self.watched.retain(|root| roots.contains(root));
        for root in roots.difference(&self.watched).cloned().collect::<Vec<_>>() {
            if watcher.watch(&root, RecursiveMode::Recursive).is_ok() {
                self.watched.insert(root);
            }
        }
    }

    fn take_changed_roots(&mut self) -> BTreeSet<PathBuf> {
        std::mem::take(&mut self.pending.lock().unwrap().changed)
    }
}

pub(crate) type NetworkAddresses = BTreeSet<(String, Vec<u8>)>;

/// Detect interface availability changes without contacting a remote service.
pub(crate) fn network_addresses() -> std::io::Result<NetworkAddresses> {
    let mut interfaces = std::ptr::null_mut();
    // SAFETY: getifaddrs initializes the head pointer on success and the list
    // remains valid until the matching freeifaddrs call.
    if unsafe { libc::getifaddrs(&mut interfaces) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut addresses = BTreeSet::new();
    let mut entry = interfaces;
    while !entry.is_null() {
        // SAFETY: each entry and its non-null fields belong to the live list.
        let interface = unsafe { &*entry };
        entry = interface.ifa_next;
        let flags = interface.ifa_flags as libc::c_int;
        if flags & (libc::IFF_UP | libc::IFF_RUNNING) != (libc::IFF_UP | libc::IFF_RUNNING)
            || flags & libc::IFF_LOOPBACK != 0
            || interface.ifa_addr.is_null()
        {
            continue;
        }
        let bytes = unsafe {
            match i32::from((*interface.ifa_addr).sa_family) {
                libc::AF_INET => {
                    let address = (*interface.ifa_addr.cast::<libc::sockaddr_in>()).sin_addr;
                    address.s_addr.to_ne_bytes().to_vec()
                }
                libc::AF_INET6 => {
                    let address = (*interface.ifa_addr.cast::<libc::sockaddr_in6>()).sin6_addr;
                    if address.s6_addr[0] == 0xfe && address.s6_addr[1] & 0xc0 == 0x80 {
                        continue;
                    }
                    address.s6_addr.to_vec()
                }
                _ => continue,
            }
        };
        let name = unsafe { std::ffi::CStr::from_ptr(interface.ifa_name) };
        addresses.insert((name.to_string_lossy().into_owned(), bytes));
    }
    // SAFETY: the successful getifaddrs result is freed exactly once.
    unsafe { libc::freeifaddrs(interfaces) };
    Ok(addresses)
}

pub(crate) type Schedules = BTreeMap<sync_core::MappingId, Schedule>;

/// The difference between the two Darwin monotonic clocks grows only in sleep.
#[cfg(target_os = "macos")]
pub(crate) fn suspended_time() -> Duration {
    let read = |clock| {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: time points to writable storage for the clock result.
        if unsafe { libc::clock_gettime(clock, &mut time) } == 0 {
            Some(Duration::new(
                time.tv_sec.try_into().ok()?,
                time.tv_nsec.try_into().ok()?,
            ))
        } else {
            None
        }
    };
    read(libc::CLOCK_MONOTONIC_RAW)
        .zip(read(libc::CLOCK_UPTIME_RAW))
        .map_or(Duration::ZERO, |(continuous, awake)| {
            continuous.saturating_sub(awake)
        })
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn suspended_time() -> Duration {
    Duration::ZERO
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hourly_slot_includes_the_exact_half_hour_boundary() {
        let finished = "2026-01-01T00:30:00Z".parse::<DateTime<Utc>>().unwrap();
        let mut schedule = Schedule::new(GenerationId::new("test-generation"), finished);
        let first = "2026-01-01T01:00:00Z".parse::<DateTime<Utc>>().unwrap();
        assert_eq!(schedule.next_check(300, Some(0)), first);

        schedule.last_finished += TimeDelta::nanoseconds(1);
        let next = schedule.next_check(300, Some(0));
        assert_eq!(next, first + TimeDelta::hours(1));
        assert!(next - schedule.last_finished < TimeDelta::minutes(90));
    }

    #[test]
    fn live_changes_wait_for_quiet_and_cap_continuous_churn() {
        let now = "2026-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let mut pending = PendingChange::new(now, ChangeCause::Local);
        assert_eq!(pending.due_at(), now + TimeDelta::seconds(45));
        pending.notice(now + TimeDelta::seconds(40), ChangeCause::Drive);
        assert_eq!(pending.due_at(), now + TimeDelta::seconds(85));
        for seconds in (60..300).step_by(20) {
            pending.notice(now + TimeDelta::seconds(seconds), ChangeCause::Local);
        }
        assert_eq!(pending.due_at(), now + TimeDelta::minutes(5));
        assert_eq!(pending.cause, ChangeCause::Local);
    }

    #[test]
    fn retry_jitter_stays_within_twenty_percent_and_caps_at_thirty_minutes() {
        let mut initial = BTreeSet::new();
        for attempt in 1..=10 {
            let base = (30 * (1_i64 << (attempt - 1))).min(1500);
            for id in 0..50 {
                let delay = backoff(attempt, &format!("run-{id}")).num_seconds();
                assert!((base..=base + base / 5).contains(&delay));
                if attempt == 1 {
                    initial.insert(delay);
                }
            }
        }
        assert!(initial.len() > 1);
    }
}
