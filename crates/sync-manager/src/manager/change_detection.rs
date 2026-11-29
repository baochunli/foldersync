//! Evidence gathered before a full run or an automatic unchanged check.

use super::*;
use crate::drive_changes::{DirtyMappings, DriveFeed, FeedError, affected_mappings};
use rclone_adapter::DriveAccessToken;

type FolderOwners = BTreeMap<String, BTreeSet<MappingId>>;

const TOKEN_MARGIN: TimeDelta = TimeDelta::seconds(30);
const DRIVE_POLL_BACKOFF: Duration = Duration::from_secs(60);

fn usable(token: &DriveAccessToken, now: DateTime<Utc>) -> bool {
    DateTime::parse_from_rfc3339(token.expiry())
        .is_ok_and(|expiry| expiry.with_timezone(&Utc) > now + TOKEN_MARGIN)
}

fn poll(
    feed: &DriveFeed,
    token: &DriveAccessToken,
    root_id: &str,
    previous: Option<&str>,
    folders: &FolderOwners,
) -> Result<(String, DirtyMappings), FeedError> {
    let token = token.bearer();
    feed.verify_user_root(token, root_id)?;
    if let Some(previous) = previous {
        match feed.changes(token, previous) {
            Ok(batch) => return Ok((batch.cursor, affected_mappings(&batch.changes, folders))),
            Err(FeedError::InvalidCursor) => (),
            Err(error) => return Err(error),
        }
    }
    // A fresh cursor covers nothing before it. Persist dirty marks for all
    // mappings before any later full run can establish a baseline.
    Ok((feed.start(token)?, DirtyMappings::All))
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
            token,
            &drive.account.remote_root_folder_id,
            previous,
            folders,
        )
    };
    let prior = drive
        .read_access_token_after_listing()
        .map_err(|_| FeedError::Unavailable)?;
    if usable(&prior, inner.clock.now_utc()) {
        match attempt(&prior) {
            Err(FeedError::Unauthorized) => (),
            result => return result,
        }
    }
    let refreshed = drive
        .refresh_access_token()
        .map_err(|_| FeedError::Unauthorized)?;
    if !usable(&refreshed, inner.clock.now_utc()) || refreshed.bearer() == prior.bearer() {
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
