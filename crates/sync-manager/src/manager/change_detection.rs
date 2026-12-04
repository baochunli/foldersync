//! Evidence gathered before a full run or an automatic unchanged check.

use super::*;
use crate::drive_changes::{DirtyMappings, DriveFeed, FeedError, affected_mappings};
use rclone_adapter::DriveAccessToken;

type FolderOwners = BTreeMap<String, BTreeSet<MappingId>>;

const TOKEN_MARGIN: TimeDelta = TimeDelta::seconds(30);
// The pinned rclone OAuth client considers a token expired with less
// than ten seconds left. Earlier listings can return the same token.
const BEARER_RENEWAL_LEAD: TimeDelta = TimeDelta::seconds(5);
const DRIVE_POLL_BACKOFF: Duration = Duration::from_secs(60);
const WATCH_POLL_INTERVAL: TimeDelta = TimeDelta::seconds(90);
// Allow two bounded account polls (25 seconds each) and scheduler overhead.
const WATCH_RENEWAL_GRACE: TimeDelta = TimeDelta::seconds(60);
const ROOT_PROOF_INTERVAL: TimeDelta = TimeDelta::minutes(30);

/// An initial cursor has no history. A rejected cursor also carries its
/// HTTP status so the replacement can request one covering reconciliation.
type WatchObservation = Result<(String, Option<DirtyMappings>, Option<u16>), FeedError>;

fn record_feed_error(
    inner: &ManagerInner,
    guard: &mut SharedState,
    account: &AccountId,
    error: &FeedError,
) {
    if *error == FeedError::Cancelled {
        return;
    }
    let (kind, status, message) = error.diagnostic();
    let at = inner.clock.now_utc();
    let detail = status.map_or_else(
        || message.to_owned(),
        |code| format!("{message} (HTTP {code})"),
    );
    guard.drive_feed_errors.insert(
        account.clone(),
        DriveFeedErrorSnapshot {
            at,
            message: detail,
        },
    );
    let root = &inner.state_dir;
    let path = root.join("diagnostics/drive-feed.log");
    let result = (|| {
        let path = reject_symlinks_under_root("Drive feed diagnostics", root, &path)?;
        let mut contents = String::new();
        match open_work_file(&path) {
            Ok(file) => {
                file.take(32 * 1024)
                    .read_to_string(&mut contents)
                    .map_err(|err| ManagerError::Io {
                        cause: format!("Could not read the Drive feed diagnostics: {err}."),
                        next_step: "Check the state directory.".into(),
                    })?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => {
                return Err(ManagerError::Io {
                    cause: format!("Could not open the Drive feed diagnostics: {err}."),
                    next_step: "Check the state directory.".into(),
                });
            }
        }
        const RETAINED_ERRORS: usize = 64;
        let old_count = contents.lines().count();
        let mut lines: Vec<_> = contents
            .lines()
            .skip(old_count.saturating_sub(RETAINED_ERRORS - 1))
            .collect();
        let status = status.map_or_else(|| "-".to_owned(), |code| code.to_string());
        let timestamp = at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let line = format!("{timestamp}\t{kind}\t{status}\t{message}");
        lines.push(&line);
        let output = lines.join("\n") + "\n";
        write_private_file_atomic_under("Drive feed diagnostics", root, &path, output.as_bytes())
    })();
    if let Err(error) = result {
        eprintln!("Could not save Drive feed diagnostics: {error}");
    }
}

#[derive(Default)]
struct DriveFolders {
    known: FolderOwners,
    roots: FolderOwners,
}

#[derive(Default)]
struct DriveProof {
    token: Option<DriveAccessToken>,
    root_at: Option<DateTime<Utc>>,
}

pub(super) struct DriveWatch {
    account: AccountRecord,
    proof: DriveProof,
    cursor: Option<String>,
    next: Option<DateTime<Utc>>,
    resume_poll_until: Option<DateTime<Utc>>,
    sync_delayed_poll: bool,
    pub last_checked: Option<DateTime<Utc>>,
    bearer_expires_at: Option<DateTime<Utc>>,
    failures: u32,
    last_failure: Option<&'static str>,
    pub unsupported: bool,
}

impl DriveWatch {
    fn new(account: AccountRecord) -> Self {
        Self {
            account,
            proof: DriveProof::default(),
            cursor: None,
            next: None,
            resume_poll_until: None,
            sync_delayed_poll: false,
            last_checked: None,
            bearer_expires_at: None,
            failures: 0,
            last_failure: None,
            unsupported: false,
        }
    }

    pub fn recheck(&mut self, now: DateTime<Utc>) {
        self.proof.root_at = None;
        self.next = None;
        self.last_checked = None;
        self.sync_delayed_poll = false;
        self.resume_poll_until = Some(now + TimeDelta::seconds(25));
    }

    pub fn resume_poll_due(&self, now: DateTime<Utc>) -> bool {
        !self.unsupported && self.resume_poll_until.is_some_and(|until| now < until)
    }

    pub fn is_watching(&self, now: DateTime<Utc>) -> bool {
        !self.unsupported
            && self
                .proof
                .root_at
                .is_some_and(|at| now >= at && now - at < ROOT_PROOF_INTERVAL)
    }

    fn proof_matches(&self, store: &SqliteStateStore) -> Result<bool, ManagerError> {
        Ok(self.failures == 0
            && !self.unsupported
            && self.cursor.is_some()
            && self.proof.root_at.is_some()
            && self.cursor == store.drive_change_cursor(&self.account.id)?)
    }

    fn fresh_through(
        &self,
        store: &SqliteStateStore,
        now: DateTime<Utc>,
        grace: TimeDelta,
    ) -> Result<bool, ManagerError> {
        Ok(self
            .last_checked
            .is_some_and(|at| now >= at && now - at <= WATCH_POLL_INTERVAL + grace)
            && self.proof_matches(store)?)
    }

    fn fresh(&self, store: &SqliteStateStore, now: DateTime<Utc>) -> Result<bool, ManagerError> {
        Ok(self
            .bearer_expires_at
            .is_some_and(|at| now < at - TOKEN_MARGIN)
            && self.fresh_through(store, now, TimeDelta::zero())?)
    }

    pub fn renewal_pending(&self, now: DateTime<Utc>) -> bool {
        self.next.is_some_and(|next| now >= next)
            || self
                .bearer_expires_at
                .is_some_and(|at| now >= at - TOKEN_MARGIN)
    }

    fn healthy_for_cadence(
        &self,
        store: &SqliteStateStore,
        now: DateTime<Utc>,
    ) -> Result<bool, ManagerError> {
        if self.sync_delayed_poll && self.last_checked.is_some_and(|at| now >= at) {
            // This only preserves cadence. The strict expiry and freshness
            // checks still apply to evidence used to skip a full run.
            return self.proof_matches(store);
        }
        if self.renewal_pending(now)
            && self
                .bearer_expires_at
                .is_some_and(|at| now <= at + WATCH_RENEWAL_GRACE)
        {
            return self.fresh_through(store, now, WATCH_RENEWAL_GRACE);
        }
        self.fresh(store, now)
    }

    fn poll_due_at(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        if self.failures == 0
            && !self.unsupported
            && let Some(expiry) = self.bearer_expires_at
            && now.max(self.next.unwrap_or(now)) >= expiry - TOKEN_MARGIN
        {
            // Move a poll that would land in or after the request margin to
            // the point where rclone can renew the bearer.
            return Some(expiry - BEARER_RENEWAL_LEAD);
        }
        self.next
    }

    pub fn expire_bearer(&mut self, now: DateTime<Utc>) {
        if self
            .proof
            .token
            .as_ref()
            .is_some_and(|token| !usable(token.expiry(), now))
        {
            self.proof.token = None;
        }
    }

    fn finish(&mut self, now: DateTime<Utc>, result: &WatchObservation) {
        self.resume_poll_until = None;
        self.sync_delayed_poll = false;
        self.last_failure = result.as_ref().err().map(|error| error.diagnostic().2);
        match result {
            Ok((_, dirty, _)) => {
                self.failures = 0;
                self.last_checked = dirty.is_some().then_some(now);
                self.bearer_expires_at = self
                    .proof
                    .token
                    .as_ref()
                    .and_then(|token| bearer_expiry(token.expiry()));
                self.unsupported = false;
                self.next = Some(now + WATCH_POLL_INTERVAL);
            }
            Err(FeedError::Unsupported) => {
                self.last_checked = None;
                self.unsupported = true;
                self.next = Some(now + ROOT_PROOF_INTERVAL);
            }
            Err(_) => {
                self.failures = (self.failures + 1).min(4);
                self.next = Some(now + TimeDelta::seconds((90 << self.failures).min(900)));
            }
        }
    }
}

fn usable(expiry: &str, now: DateTime<Utc>) -> bool {
    bearer_expiry(expiry).is_some_and(|at| now < at - TOKEN_MARGIN)
}

fn bearer_expiry(expiry: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(expiry)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

fn poll(
    feed: &DriveFeed,
    token: &str,
    root_id: &str,
    previous: Option<&str>,
    folders: &FolderOwners,
    control: &ProcessControl,
) -> Result<(String, DirtyMappings, Option<u16>), FeedError> {
    feed.verify_user_root(token, root_id, control)?;
    let mut rejected = None;
    if let Some(previous) = previous {
        match feed.changes(token, previous, control) {
            Ok(batch) => {
                let dirty = affected_mappings(&batch.changes, folders, folders);
                // The feed reports current state. The folder index can
                // identify known affected mappings, but it cannot prove
                // that an intermediate move never reached another tree
                // while its full run was listing. Fan out uncertain batches.
                let dirty = match dirty {
                    DirtyMappings::Known(ids) if ids.is_empty() => DirtyMappings::Known(ids),
                    _ => DirtyMappings::All,
                };
                return Ok((batch.cursor, dirty, None));
            }
            Err(FeedError::InvalidCursor(status)) => rejected = Some(status),
            Err(error) => return Err(error),
        }
    }
    // A fresh cursor covers nothing before it. Persist dirty marks for all
    // mappings before any later full run can establish a baseline.
    let next = feed.start(token, control)?;
    if rejected.is_some() && previous == Some(next.as_str()) {
        return Err(FeedError::Response);
    }
    Ok((next, DirtyMappings::All, rejected))
}

fn observe(
    inner: &ManagerInner,
    drive: &LockedDrive<'_>,
    previous: Option<&str>,
    folders: &FolderOwners,
) -> Result<(String, DirtyMappings, Option<u16>), FeedError> {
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
        .map_err(|_| FeedError::TokenRead)?;
    if usable(prior.expiry(), inner.clock.now_utc()) {
        match attempt(&prior) {
            Err(FeedError::Unauthorized) => (),
            result => return result,
        }
    }
    let refreshed = drive
        .refresh_access_token()
        .map_err(|_| FeedError::TokenRefresh)?;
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
        if guard.shutdown
            || matches!(
                drive.runner.control.check(),
                Err(rclone_adapter::ProcessError::Canceled)
            )
        {
            return Ok(None);
        }
        let (next, dirty, rejected) = match observation {
            Ok(result) => result,
            Err(error) => {
                record_feed_error(inner, &mut guard, &drive.account.id, &error);
                if matches!(
                    error,
                    FeedError::RateLimited
                        | FeedError::Forbidden
                        | FeedError::Budget
                        | FeedError::Http(_)
                        | FeedError::Transport
                ) {
                    guard.drive_poll_backoff.insert(
                        drive.account.id.clone(),
                        Instant::now() + DRIVE_POLL_BACKOFF,
                    );
                }
                return Ok(None);
            }
        };
        if let Some(status) = rejected {
            record_feed_error(
                inner,
                &mut guard,
                &drive.account.id,
                &FeedError::InvalidCursor(status),
            );
        }
        let committed = guard.store.commit_drive_changes(
            &drive.account,
            previous.as_deref(),
            Some(&next),
            &dirty,
        )?;
        if committed {
            guard.drive_feed_errors.remove(&drive.account.id);
            if rejected.is_some() {
                notice_drive_changes(
                    &mut guard,
                    &drive.account.id,
                    &dirty,
                    Some(mapping_id),
                    inner.clock.now_utc(),
                )?;
            }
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

fn poll_with_proof(
    feed: &DriveFeed,
    proof: &mut DriveProof,
    drive: &LockedDrive<'_>,
    now: DateTime<Utc>,
    previous: Option<&str>,
    folders: &DriveFolders,
) -> WatchObservation {
    let control = drive.runner.control;
    if proof
        .token
        .as_ref()
        .is_none_or(|token| !usable(token.expiry(), now))
    {
        proof.token = Some(
            drive
                .refresh_access_token()
                .map_err(|_| FeedError::TokenRefresh)?,
        );
        if proof
            .token
            .as_ref()
            .is_none_or(|token| !usable(token.expiry(), now))
        {
            proof.token = None;
            return Err(FeedError::Unauthorized);
        }
    }
    let check_root =
        |token: &str| feed.verify_user_root(token, &drive.account.remote_root_folder_id, control);
    for attempt in 0..2 {
        let token = proof
            .token
            .as_ref()
            .ok_or(FeedError::Unauthorized)?
            .bearer();
        let mut checked_root = false;
        let result = (|| {
            if proof
                .root_at
                .is_none_or(|at| now < at || now - at >= ROOT_PROOF_INTERVAL)
            {
                proof.root_at = None;
                checked_root = true;
                check_root(token)?;
                proof.root_at = Some(now);
                checked_root = false;
            }
            let mut rejected = None;
            if let Some(cursor) = previous {
                match feed.changes(token, cursor, control) {
                    Ok(batch) => {
                        if batch
                            .changes
                            .iter()
                            .any(|change| change.touches_folder(&folders.known))
                        {
                            proof.root_at = None;
                            checked_root = true;
                            check_root(token)?;
                            proof.root_at = Some(now);
                        }
                        return Ok((
                            batch.cursor,
                            Some(affected_mappings(
                                &batch.changes,
                                &folders.known,
                                &folders.roots,
                            )),
                            None,
                        ));
                    }
                    Err(FeedError::InvalidCursor(status)) => rejected = Some(status),
                    Err(error) => return Err(error),
                }
            }
            let next = feed.start(token, control)?;
            if rejected.is_some() && previous == Some(next.as_str()) {
                return Err(FeedError::Response);
            }
            Ok((next, rejected.map(|_| DirtyMappings::All), rejected))
        })();
        match result {
            Err(FeedError::Unauthorized) => {
                proof.root_at = None;
                if attempt == 0 {
                    let old = proof.token.take().ok_or(FeedError::Unauthorized)?;
                    let refreshed = drive
                        .refresh_access_token()
                        .map_err(|_| FeedError::TokenRefresh)?;
                    if !usable(refreshed.expiry(), now) || old.bearer() == refreshed.bearer() {
                        if !checked_root {
                            let _ = check_root(refreshed.bearer());
                        }
                        return Err(FeedError::Unauthorized);
                    }
                    proof.token = Some(refreshed);
                    continue;
                }
                proof.token = None;
            }
            Err(FeedError::Forbidden | FeedError::NotFound) => {
                proof.root_at = None;
                if !checked_root {
                    check_root(token)?;
                    proof.root_at = Some(now);
                }
            }
            _ => (),
        }
        return result;
    }
    Err(FeedError::Unauthorized)
}

fn active_sync_mapping(guard: &SharedState) -> Option<&MappingId> {
    guard
        .active_run
        .as_ref()
        .map(|run| &run.mapping_id)
        .or_else(|| guard.active_unchanged_check.as_ref().map(|(id, _)| id))
        .or_else(|| {
            guard
                .active_filter_change
                .as_ref()
                .map(|job| &job.mapping_id)
        })
        .or_else(|| guard.active_init_attempt.as_ref().map(|(id, _)| id))
}

pub(super) fn note_sync_delayed_poll(
    guard: &mut SharedState,
    now: DateTime<Utc>,
) -> Result<(), ManagerError> {
    if guard.live_online
        && !guard.scheduling_paused
        && let Some(id) = active_sync_mapping(guard)
        && let Some(mapping) = guard.store.get_mapping(id)?
        && let Some(watch) = guard.drive_watches.get_mut(&mapping.account_id)
        && !watch.sync_delayed_poll
        && watch.renewal_pending(now)
        && watch.healthy_for_cadence(&guard.store, now)?
    {
        watch.sync_delayed_poll = true;
    }
    Ok(())
}

fn account_poll_deadline(
    guard: &SharedState,
    account: &AccountRecord,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, ManagerError> {
    if let Some(watch) = guard.drive_watches.get(&account.id)
        && watch.account == *account
        && (watch.failures != 0
            || watch.unsupported
            || watch.cursor == guard.store.drive_change_cursor(&account.id)?)
    {
        return Ok(watch.poll_due_at(now));
    }
    Ok(None)
}

pub(super) fn poll_before_fallback(
    guard: &SharedState,
    mapping: &MappingRecord,
    now: DateTime<Utc>,
) -> Result<bool, ManagerError> {
    if !guard.live_online || !watch_candidate(guard, mapping) {
        return Ok(false);
    }
    let Some(account) = guard.store.get_account(&mapping.account_id)? else {
        return Ok(false);
    };
    Ok(account.auth_status == "ready"
        && !guard
            .authorization
            .as_ref()
            .is_some_and(|(id, _)| id == &account.id)
        && !guard
            .drive_watches
            .get(&account.id)
            .is_some_and(|watch| watch.account == account && watch.unsupported)
        && account_poll_deadline(guard, &account, now)?.is_none_or(|at| now >= at))
}

pub(super) fn next_account_poll(
    inner: &ManagerInner,
    guard: &mut SharedState,
) -> Result<Option<AccountRecord>, ManagerError> {
    if !guard.live_online
        || guard.scheduling_paused
        || guard.shutdown
        || guard.job_queue.iter().any(|job| !job.automatic)
        || guard.manual_sync_preflights != 0
        || guard.preflight_mapping.is_some()
        || guard.active_live_poll.is_some()
    {
        return Ok(None);
    }
    let active = active_sync_mapping(guard);
    if active.is_none() && (guard.worker_busy || !guard.job_queue.is_empty()) {
        return Ok(None);
    }
    let active_account = match active {
        Some(id) => guard.store.get_mapping(id)?.map(|m| m.account_id),
        None => None,
    };
    let mut eligible = BTreeSet::new();
    for mapping in guard.store.list_mappings()? {
        if watch_candidate(guard, &mapping)
            && mapping.state.intent == Intent::Enabled
            && mapping.state.readiness() == Readiness::Ready
            && !guard.storage_blocked_mappings.contains(&mapping.id)
            && !guard.filter_change_running(&mapping.id)
            && guard
                .store
                .list_open_recovery_cases(&mapping.id)?
                .is_empty()
        {
            eligible.insert(mapping.account_id);
        }
    }
    let now = inner.clock.now_utc();
    let mut accounts = Vec::new();
    for account in guard.store.list_accounts()? {
        if !eligible.contains(&account.id)
            || account.auth_status != "ready"
            || active_account.as_ref() == Some(&account.id)
            || guard
                .authorization
                .as_ref()
                .is_some_and(|(id, _)| id == &account.id)
        {
            continue;
        }
        let due = account_poll_deadline(guard, &account, now)?;
        if due.is_none_or(|at| now >= at) {
            accounts.push((due, account));
        }
    }
    if !accounts.is_empty()
        && find_blocking_global_orphan(&guard.store, inner.process_inspector.as_ref())?.is_none()
    {
        return Ok(accounts
            .into_iter()
            .min_by_key(|(due, _)| *due)
            .map(|(_, account)| account));
    }
    Ok(None)
}

pub(super) fn watch_candidate(guard: &SharedState, mapping: &MappingRecord) -> bool {
    mapping.scheduling_enabled
        && mapping.active_generation_id.is_some()
        && mapping.remote_endpoint_kind == "drive_remote"
        && guard
            .volumes
            .get(&mapping.id)
            .and_then(BoundVolume::mounted)
            .is_some_and(|volume| volume.filesystem.eq_ignore_ascii_case("apfs"))
}

pub(super) fn fallback_reason(
    guard: &SharedState,
    mapping: &MappingRecord,
    now: DateTime<Utc>,
    has_recovery: bool,
) -> Result<Option<&'static str>, ManagerError> {
    if mapping.remote_endpoint_kind != "drive_remote" {
        return Ok(Some("Live watching is available for Google Drive folders."));
    }
    if !guard.live_online {
        return Ok(Some("This Mac is offline."));
    }
    if !watch_candidate(guard, mapping) {
        return Ok(Some("Changes on this disk can't be watched."));
    }
    if has_recovery {
        return Ok(Some("Review the sync recovery details to resume watching."));
    }
    let account = guard.store.get_account(&mapping.account_id)?;
    if account
        .as_ref()
        .is_none_or(|account| account.auth_status != "ready")
    {
        return Ok(Some("The Google Drive account needs to be reconnected."));
    }
    if let Some(watch) = guard.drive_watches.get(&mapping.account_id)
        && account.as_ref() == Some(&watch.account)
    {
        if watch.healthy_for_cadence(&guard.store, now)? {
            let schedule = guard.schedules.get(&mapping.id).filter(|s| {
                mapping.active_generation_id.as_ref() == Some(&s.generation)
                    && s.local_checked_at.is_some()
            });
            if let Some(schedule) = schedule
                && let Some(local) = &schedule.local
            {
                // A replaced stream is healthy for new events, but a sync
                // must cover the gap before we can extend the fallback.
                if schedule
                    .synced_local
                    .as_ref()
                    .is_some_and(|synced| synced.same_watch(local))
                {
                    return Ok(None);
                }
                return Ok(Some(
                    "The next sync will cover changes the local watch may have missed.",
                ));
            }
            return Ok(Some("Changes on this Mac can't be watched right now."));
        }
        if let Some(reason) = watch.last_failure {
            return Ok(Some(reason));
        }
        if watch.last_checked.is_some() {
            return Ok(Some("Waiting for the next Google Drive change check."));
        }
        if watch.cursor.is_some() {
            return Ok(Some(
                "Waiting for Google Drive to verify the change checkpoint.",
            ));
        }
    }
    Ok(Some("Waiting for the first Google Drive change check."))
}

pub(super) fn watch_account(
    inner: &ManagerInner,
    account: &AccountRecord,
    control: &ProcessControl,
) -> Result<bool, ManagerError> {
    let drive = match inner.accounts.locked_drive(&account.id, control) {
        Ok(drive) => drive,
        Err(AccountError::Manager(error)) if matches!(*error, ManagerError::AccountBusy { .. }) => {
            let mut guard = inner.state.lock().unwrap();
            // The poll got a turn but the lock is still owned elsewhere.
            // A previously observed sync delay no longer explains the wait.
            let watch = guard
                .drive_watches
                .entry(account.id.clone())
                .or_insert_with(|| DriveWatch::new(account.clone()));
            let was_delayed = std::mem::take(&mut watch.sync_delayed_poll);
            if watch.failures != 0 || watch.unsupported {
                return Ok(was_delayed);
            }
            let reason = "Another Google Drive operation is using the account.";
            let changed = watch.last_failure.replace(reason) != Some(reason);
            return Ok(was_delayed || changed);
        }
        Err(error) => {
            let mut guard = inner.state.lock().unwrap();
            let cursor = guard.store.drive_change_cursor(&account.id)?;
            let watch = guard
                .drive_watches
                .entry(account.id.clone())
                .or_insert_with(|| DriveWatch::new(account.clone()));
            if watch.account != *account || watch.cursor != cursor {
                *watch = DriveWatch::new(account.clone());
                watch.cursor = cursor;
            }
            watch.proof = DriveProof::default();
            let failure = match error {
                AccountError::AuthenticationRequired { .. } => FeedError::TokenRead,
                _ => FeedError::Unavailable,
            };
            watch.finish(inner.clock.now_utc(), &Err(failure));
            record_feed_error(inner, &mut guard, &account.id, &failure);
            return Ok(true);
        }
    };
    let (previous, mut proof, folders, epoch, started_at) = {
        let mut guard = inner.state.lock().unwrap();
        if guard.shutdown
            || guard.scheduling_paused
            || !guard.live_online
            || control.check().is_err()
        {
            return Ok(false);
        }
        let previous = guard.store.drive_change_cursor(&account.id)?;
        let mut folders = DriveFolders::default();
        folders
            .known
            .entry(drive.account.remote_root_folder_id.clone())
            .or_default();
        for mapping in guard.store.list_mappings()? {
            if mapping.account_id == account.id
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
                        .known
                        .entry(id.clone())
                        .or_default()
                        .insert(mapping.id.clone());
                }
                folders
                    .roots
                    .entry(mapping.collection.folder_id)
                    .or_default()
                    .insert(mapping.id);
            }
        }
        let watch = guard
            .drive_watches
            .entry(account.id.clone())
            .or_insert_with(|| DriveWatch::new(drive.account.clone()));
        if watch.account != drive.account || watch.cursor != previous {
            *watch = DriveWatch::new(drive.account.clone());
            watch.cursor = previous.clone();
        }
        let now = inner.clock.now_utc();
        if watch.poll_due_at(now).is_some_and(|due| now < due) {
            return Ok(false);
        }
        (
            previous,
            DriveProof {
                token: watch.proof.token.take(),
                root_at: watch.proof.root_at,
            },
            folders,
            guard.change_environment,
            now,
        )
    };
    let result = poll_with_proof(
        &inner.drive_feed,
        &mut proof,
        &drive,
        started_at,
        previous.as_deref(),
        &folders,
    );
    let mut guard = inner.state.lock().unwrap();
    if guard.shutdown
        || guard.scheduling_paused
        || !guard.live_online
        || guard.change_environment != epoch
        || matches!(control.check(), Err(rclone_adapter::ProcessError::Canceled))
    {
        if let Some(watch) = guard.drive_watches.get_mut(&account.id) {
            // A scheduling hold preserves the bearer, while a changed
            // environment still requires renewed root verification.
            watch.proof.token = proof.token;
        }
        return Ok(false);
    }
    let now = inner.clock.now_utc();
    let (next, dirty, rejected) = match &result {
        Ok((next, dirty, rejected)) => (next, dirty, rejected),
        Err(error) => {
            record_feed_error(inner, &mut guard, &account.id, error);
            if let Some(watch) = guard.drive_watches.get_mut(&account.id) {
                watch.proof = proof;
                watch.finish(now, &result);
            }
            return Ok(true);
        }
    };
    if let Some(status) = rejected {
        record_feed_error(
            inner,
            &mut guard,
            &account.id,
            &FeedError::InvalidCursor(*status),
        );
    }
    let committed = guard.store.commit_drive_changes(
        &drive.account,
        previous.as_deref(),
        Some(next),
        dirty.as_ref().unwrap_or(&DirtyMappings::All),
    );
    if let Some(watch) = guard.drive_watches.get_mut(&account.id) {
        watch.proof = proof;
        if matches!(committed, Ok(true)) {
            watch.cursor = Some(next.clone());
            watch.finish(now, &result);
        } else {
            watch.finish(now, &Err(FeedError::Unavailable));
        }
    }
    if !committed? {
        return Ok(true);
    }
    guard.drive_feed_errors.remove(&account.id);
    if let Some(dirty) = dirty {
        notice_drive_changes(&mut guard, &account.id, dirty, None, now)?;
    }
    Ok(true)
}

fn notice_drive_changes(
    guard: &mut SharedState,
    account: &AccountId,
    dirty: &DirtyMappings,
    covered: Option<&MappingId>,
    now: DateTime<Utc>,
) -> Result<(), ManagerError> {
    for mapping in guard.store.list_mappings()? {
        if &mapping.account_id == account
            && covered != Some(&mapping.id)
            && watch_candidate(guard, &mapping)
            && match dirty {
                DirtyMappings::All => true,
                DirtyMappings::Known(ids) => ids.contains(&mapping.id),
            }
            && let Some(generation) = mapping.active_generation_id
        {
            let schedule = guard
                .schedules
                .entry(mapping.id)
                .or_insert_with(|| Schedule::new(generation.clone(), now));
            if schedule.generation != generation {
                *schedule = Schedule::new(generation, now);
            }
            schedule.notice(now, ChangeCause::Drive);
        }
    }
    Ok(())
}

fn fresh_remote_version(
    inner: &ManagerInner,
    drive: &LockedDrive<'_>,
    mapping_id: &MappingId,
) -> Result<Option<i64>, ManagerError> {
    let guard = inner.state.lock().unwrap();
    if let Some(watch) = guard.drive_watches.get(&drive.account.id)
        && watch.account == drive.account
        && watch.fresh(&guard.store, inner.clock.now_utc())?
    {
        return guard.store.drive_change_version(mapping_id).map(Some);
    }
    Ok(None)
}

pub(super) fn full_run_remote_version(
    inner: &ManagerInner,
    drive: &LockedDrive<'_>,
    mapping_id: &MappingId,
) -> Option<i64> {
    match fresh_remote_version(inner, drive, mapping_id) {
        Ok(Some(version)) => Some(version),
        Ok(None) => observe_remote(inner, drive, mapping_id),
        Err(error) => {
            eprintln!("Could not read Drive change evidence: {error}");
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
        if job.change_cause.is_some()
            || guard
                .schedules
                .get(&mapping.id)
                .is_some_and(|schedule| schedule.pending.is_some())
            || !baseline.matches_mapping(&mapping)
            || baseline.full_due(inner.clock.now_utc())
        {
            return Ok(());
        }
        let Some(generation) = guard.store.get_generation(&baseline.generation_id)? else {
            return Ok(());
        };
        let prior_hint = guard
            .schedules
            .get(&mapping.id)
            .and_then(|schedule| schedule.hint);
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
        || verify_drive_generation_configuration(&drive, &mapping, &generation).is_err()
    {
        return Ok(());
    }
    let version = match fresh_remote_version(inner, &drive, &mapping.id)? {
        // The account poll already checked the root and committed every
        // mapping's change version. No remote preflight is needed to do no work.
        Some(version) => Some(version),
        None => {
            if verify_drive_generation(&drive, &mapping, &generation).is_err() {
                return Ok(());
            }
            observe_remote(inner, &drive, &mapping.id)
        }
    };
    if version != Some(baseline.remote_version) || !local_clean() {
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
        || guard.offline_since.is_some()
        || guard.preflight_mapping.is_some()
        || guard.change_environment != epoch
        || baseline.full_due(now)
        || !guard
            .job_queue
            .front()
            .is_some_and(|front| front.ticket == job.ticket && front.automatic)
        || !guard.skip_baselines.contains_key(&mapping.id)
        || guard
            .schedules
            .get(&mapping.id)
            .is_some_and(|schedule| schedule.pending.is_some())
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
    let cause = job.admission_cause(&guard);
    guard
        .store
        .commit_skipped_check(&current, &generation.id, &check, cause)?;
    guard.job_queue.pop_front();
    let schedule = guard
        .schedules
        .entry(mapping.id.clone())
        .or_insert_with(|| Schedule::new(generation.id, now));
    if schedule.hint == prior_hint {
        schedule.hint = None;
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
        let (cursor, dirty, _) = poll(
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
