//! Evidence gathered before a full run or an automatic unchanged check.

use super::*;
use crate::drive_changes::{DirtyMappings, DriveFeed, FeedError, affected_mappings};
use rclone_adapter::DriveAccessToken;

type FolderOwners = BTreeMap<String, BTreeSet<MappingId>>;

const TOKEN_MARGIN: TimeDelta = TimeDelta::seconds(30);
const DRIVE_POLL_BACKOFF: Duration = Duration::from_secs(60);

fn usable(expiry: &str, now: DateTime<Utc>) -> bool {
    DateTime::parse_from_rfc3339(expiry)
        .is_ok_and(|expiry| expiry.with_timezone(&Utc) > now + TOKEN_MARGIN)
}

fn poll(
    feed: &DriveFeed,
    token: &str,
    root_id: &str,
    previous: Option<&str>,
    folders: &FolderOwners,
    control: &ProcessControl,
) -> Result<(String, DirtyMappings), FeedError> {
    feed.verify_user_root(token, root_id, control)?;
    if let Some(previous) = previous {
        match feed.changes(token, previous, control) {
            Ok(batch) => {
                let dirty = affected_mappings(&batch.changes, folders);
                // The feed reports current state. The folder index can
                // identify known affected mappings, but it cannot prove
                // that an intermediate move never reached another tree
                // while its full run was listing. Fan out uncertain batches.
                let dirty = match dirty {
                    DirtyMappings::Known(ids) if ids.is_empty() => DirtyMappings::Known(ids),
                    _ => DirtyMappings::All,
                };
                return Ok((batch.cursor, dirty));
            }
            Err(FeedError::InvalidCursor) => (),
            Err(error) => return Err(error),
        }
    }
    // A fresh cursor covers nothing before it. Persist dirty marks for all
    // mappings before any later full run can establish a baseline.
    Ok((feed.start(token, control)?, DirtyMappings::All))
}

fn observe(
    inner: &ManagerInner,
    drive: &LockedDrive<'_>,
    previous: Option<&str>,
    folders: &FolderOwners,
) -> Result<(String, DirtyMappings), FeedError> {
    let attempt = |token: &DriveAccessToken| {
        poll(
            &inner.drive_feed,
            token.bearer(),
            &drive.account.remote_root_folder_id,
            previous,
            folders,
            drive.runner.control,
        )
    };
    let prior = drive
        .read_access_token_after_listing()
        .map_err(|_| FeedError::Unavailable)?;
    if usable(prior.expiry(), inner.clock.now_utc()) {
        match attempt(&prior) {
            Err(FeedError::Unauthorized) => (),
            result => return result,
        }
    }
    let refreshed = drive
        .refresh_access_token()
        .map_err(|_| FeedError::Unauthorized)?;
    if !usable(refreshed.expiry(), inner.clock.now_utc()) || refreshed.bearer() == prior.bearer() {
        return Err(FeedError::Unauthorized);
    }
    attempt(&refreshed)
}

/// Call only after the guard's pinned, refresh-capable endpoint preflight.
/// Keep the guard alive through the secret read, poll and cursor commit.
pub(super) fn observe_remote(
    inner: &ManagerInner,
    drive: &LockedDrive<'_>,
    mapping_id: &MappingId,
) -> Option<i64> {
    let result = (|| {
        let (previous, folders) = {
            let mut guard = inner.state.lock().unwrap();
            if guard.shutdown
                || guard
                    .drive_poll_backoff
                    .get(&drive.account.id)
                    .is_some_and(|until| *until > Instant::now())
            {
                return Ok(None);
            }
            guard
                .drive_poll_backoff
                .retain(|_, until| *until > Instant::now());
            let mut folders = FolderOwners::new();
            for mapping in guard.store.list_mappings()? {
                if mapping.account_id == drive.account.id
                    && mapping.active_generation_id.is_some()
                    && mapping.remote_endpoint_kind == "drive_remote"
                {
                    for id in mapping
                        .collection
                        .ancestor_ids
                        .iter()
                        .chain([&mapping.collection.folder_id])
                    {
                        folders
                            .entry(id.clone())
                            .or_default()
                            .insert(mapping.id.clone());
                    }
                }
            }
            (guard.store.drive_change_cursor(&drive.account.id)?, folders)
        };
        let observation = observe(inner, drive, previous.as_deref(), &folders);
        let mut guard = inner.state.lock().unwrap();
        if guard.shutdown || drive.runner.control.check().is_err() {
            return Ok(None);
        }
        let (next, dirty) = match &observation {
            Ok((next, dirty)) => (Some(next.as_str()), dirty),
            Err(error) => {
                if matches!(error, FeedError::RateLimited | FeedError::Budget) {
                    guard.drive_poll_backoff.insert(
                        drive.account.id.clone(),
                        Instant::now() + DRIVE_POLL_BACKOFF,
                    );
                }
                (previous.as_deref(), &DirtyMappings::All)
            }
        };
        let committed =
            guard
                .store
                .commit_drive_changes(&drive.account, previous.as_deref(), next, dirty)?;
        if committed && observation.is_ok() {
            return guard.store.drive_change_version(mapping_id).map(Some);
        }
        Ok(None)
    })();
    match result {
        Ok(version) => version,
        Err(error) => {
            eprintln!("Could not record Drive change evidence: {error}");
            None
        }
    }
}

pub(super) const UNCHANGED_CHECK_TIMEOUT: Duration = Duration::from_secs(25);
pub(super) const FULL_CHECK_INTERVAL: TimeDelta = TimeDelta::hours(24);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WorkdirProof(BTreeMap<PathBuf, FileStamp>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

fn stamp(path: &Path, dir: bool) -> Option<FileStamp> {
    use std::os::unix::fs::MetadataExt;

    let data = fs::symlink_metadata(path).ok()?;
    if if dir { !data.is_dir() } else { !data.is_file() } {
        return None;
    }
    Some(FileStamp {
        device: data.dev(),
        inode: data.ino(),
        size: data.len(),
        modified: (data.mtime(), data.mtime_nsec()),
        changed: (data.ctime(), data.ctime_nsec()),
    })
}

pub(super) fn workdir_proof(state: &Path, generation: &GenerationRecord) -> Option<WorkdirProof> {
    let dir = &generation.workdir_path;
    let filters = &generation.filters_file_path;
    let checksum = filters.with_extension("txt.md5");
    let mut files = BTreeMap::new();
    for (path, is_dir) in [(dir, true), (filters, false), (&checksum, false)] {
        reject_symlinks_under_root("unchanged check", state, path).ok()?;
        files.insert(path.clone(), stamp(path, is_dir)?);
    }
    let mut path1 = 0;
    let mut path2 = 0;
    for (n, entry) in fs::read_dir(dir).ok()?.enumerate() {
        if n >= 64 {
            return None;
        }
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = name.to_str()?;
        if name.ends_with(".lck") || name.ends_with(".lst-new") || name.ends_with(".lst-err") {
            return None;
        }
        path1 += usize::from(name.ends_with(".path1.lst"));
        path2 += usize::from(name.ends_with(".path2.lst"));
        let path = entry.path();
        files.insert(path.clone(), stamp(&path, false)?);
    }
    (path1 == 1 && path2 == 1).then_some(WorkdirProof(files))
}

fn full_check_due(finished_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now < finished_at || now - finished_at >= FULL_CHECK_INTERVAL
}

#[derive(Clone)]
pub(super) struct SkipBaseline {
    pub generation_id: GenerationId,
    pub full_run: RunId,
    pub finished_at: DateTime<Utc>,
    pub engine_sha256: String,
    pub remote_version: i64,
    pub local: LocalCheckpoint,
    pub workdir: WorkdirProof,
}

impl SkipBaseline {
    pub fn full_due(&self, now: DateTime<Utc>) -> bool {
        full_check_due(self.finished_at, now)
    }

    fn matches_mapping(&self, mapping: &MappingRecord) -> bool {
        mapping.state.execution == Execution::Queued
            && mapping.state.intent == Intent::Enabled
            && mapping.state.readiness() == Readiness::Ready
            && mapping.scheduling_enabled
            && mapping.active_generation_id.as_ref() == Some(&self.generation_id)
            && mapping.last_run_id.as_ref() == Some(&self.full_run)
            && mapping.last_run_outcome == Some(RunOutcome::Success)
    }
}

/// A check leaves the job queued until both sources are verified. Run Now,
/// pause, removal, changed queue priority and shutdown can still supersede it.
pub(super) fn try_skip(
    inner: &ManagerInner,
    job: &QueuedJob,
    control: &ProcessControl,
) -> Result<(), ManagerError> {
    let (baseline, mapping, generation, epoch, prior_hint) = {
        let guard = inner.state.lock().unwrap();
        let Some(baseline) = guard.skip_baselines.get(&job.mapping_id) else {
            return Ok(());
        };
        let Some(mapping) = guard.store.get_mapping(&job.mapping_id)? else {
            return Ok(());
        };
        if !baseline.matches_mapping(&mapping) || baseline.full_due(inner.clock.now_utc()) {
            return Ok(());
        }
        let Some(generation) = guard.store.get_generation(&baseline.generation_id)? else {
            return Ok(());
        };
        let prior_hint = guard
            .schedules
            .get(&mapping.id)
            .and_then(|schedule| schedule.hint_at);
        (
            baseline.clone(),
            mapping,
            generation,
            guard.change_environment,
            prior_hint,
        )
    };
    if control.check().is_err() || mapping.remote_endpoint_kind != "drive_remote" {
        return Ok(());
    }

    let volume = observe_binding(inner.volume_probe.as_ref(), &mapping.local_binding);
    if verify_endpoints_for_generation(inner, &mapping, &generation, &volume).is_err()
        || workdir_proof(&inner.state_dir, &generation).as_ref() != Some(&baseline.workdir)
    {
        return Ok(());
    }
    let Some(mounted) = volume.mounted() else {
        return Ok(());
    };
    let local_clean = || {
        control.check().is_ok()
            && inner
                .local_journal
                .checkpoint(&generation.config.path1, mounted)
                .is_some_and(|point| baseline.local.same_tree(&point))
    };
    if !local_clean() {
        return Ok(());
    }

    let Ok(drive) = inner.accounts.locked_drive(&mapping.account_id, control) else {
        return Ok(());
    };
    if drive.request.engine().sha256() != baseline.engine_sha256
        || rclone_adapter::verify_binary_integrity(drive.request.engine()).is_err()
        || verify_drive_generation(&drive, &mapping, &generation).is_err()
    {
        return Ok(());
    }
    if observe_remote(inner, &drive, &mapping.id) != Some(baseline.remote_version) || !local_clean()
    {
        return Ok(());
    }
    let current_volume = observe_binding(inner.volume_probe.as_ref(), &mapping.local_binding);
    if !same_volume_status(&volume, &current_volume) {
        return Ok(());
    }

    let mut guard = inner.state.lock().unwrap();
    let now = inner.clock.now_utc();
    if control.check().is_err()
        || guard.shutdown
        || guard.scheduling_paused
        || guard.preflight_mapping.is_some()
        || guard.change_environment != epoch
        || baseline.full_due(now)
        || !guard
            .job_queue
            .front()
            .is_some_and(|front| front.ticket == job.ticket && front.automatic)
        || !guard.skip_baselines.contains_key(&mapping.id)
        || guard.storage_blocked_mappings.contains(&mapping.id)
        || guard.filter_change_running(&mapping.id)
        || filter_change::hold(&guard.store, &mapping.id)?.is_some()
        || !guard
            .store
            .list_open_recovery_cases(&mapping.id)?
            .is_empty()
        || find_blocking_global_orphan(&guard.store, inner.process_inspector.as_ref())?.is_some()
        || guard.store.drive_change_version(&mapping.id)? != baseline.remote_version
    {
        return Ok(());
    }
    let Some(current) = guard.store.get_mapping(&mapping.id)? else {
        return Ok(());
    };
    if !baseline.matches_mapping(&current)
        || current.local_binding != mapping.local_binding
        || current.collection != mapping.collection
        || current.account_id != mapping.account_id
        || workdir_proof(&inner.state_dir, &generation).as_ref() != Some(&baseline.workdir)
        || control.check().is_err()
    {
        return Ok(());
    }
    let check = crate::store::SkippedCheck {
        id: RunId::new(format!("check-{}", Uuid::new_v4())),
        mapping_id: mapping.id.clone(),
        checked_at: inner.clock.now_rfc3339(),
        last_full_check_at: baseline
            .finished_at
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    };
    guard
        .store
        .commit_skipped_check(&current, &generation.id, &check)?;
    guard.job_queue.pop_front();
    let schedule = guard
        .schedules
        .entry(mapping.id.clone())
        .or_insert_with(|| Schedule::new(generation.id, now));
    if schedule.hint_at == prior_hint {
        schedule.hint_at = None;
    }
    schedule.finish(now, false, check.id.as_str());
    if let Err(error) = publish_updated_snapshot(inner, &mut guard) {
        eprintln!("Could not publish the completed unchanged check: {error}");
    }
    inner.event_bus.publish_event(ManagerEvent::RunSkipped {
        mapping_name: mapping.collection.display_name().to_owned(),
        check,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive_changes::tests::server;

    const ROOT: &str =
        r#"{"id":"root","mimeType":"application/vnd.google-apps.folder","trashed":false}"#;

    #[test]
    fn invalid_cursor_seeds_before_full_and_marks_every_mapping() {
        let (feed, recorded) = server(&[
            (200, ROOT),
            (410, "sanitized failure"),
            (200, r#"{"startPageToken":"new"}"#),
        ]);
        let (cursor, dirty) = poll(
            &feed,
            "fake",
            "root",
            Some("invalid"),
            &FolderOwners::new(),
            &ProcessControl::default(),
        )
        .unwrap();
        assert_eq!(cursor, "new");
        assert!(matches!(dirty, DirtyMappings::All));
        let requests = recorded.join().unwrap();
        assert!(requests[1].contains("pageToken=invalid"));
        assert!(requests[2].contains("/changes/startPageToken"));
    }

    #[test]
    fn unauthorized_poll_cannot_supply_clean_evidence() {
        let (feed, recorded) = server(&[(200, ROOT), (401, "secret-canary")]);
        assert!(matches!(
            poll(
                &feed,
                "fake",
                "root",
                Some("old"),
                &FolderOwners::new(),
                &ProcessControl::default()
            ),
            Err(FeedError::Unauthorized)
        ));
        recorded.join().unwrap();
    }

    #[test]
    fn expiry_margin_and_the_full_deadline_are_independent_of_check_time() {
        let now: DateTime<Utc> = "2026-11-20T00:00:00Z".parse().unwrap();
        assert!(!usable("2026-11-20T00:00:00Z", now));
        assert!(!usable("2026-11-20T00:00:30Z", now));
        assert!(!usable("invalid", now));
        assert!(usable("2026-11-20T00:00:31Z", now));

        assert!(!full_check_due(
            now,
            now + FULL_CHECK_INTERVAL - TimeDelta::seconds(1)
        ));
        assert!(full_check_due(now, now + FULL_CHECK_INTERVAL));
        assert!(full_check_due(now, now - TimeDelta::seconds(1)));
    }
}

#[cfg(test)]
mod worker_tests;
