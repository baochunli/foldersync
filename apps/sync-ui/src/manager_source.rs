//! Real `sync-manager` adapter for the NSH desktop UI (`ManagerSource`).
//!
//! `ManagerSource` owns a [`SyncManager`] strictly on a dedicated background
//! worker thread so the NSH UI thread never locks manager state or blocks on
//! filesystem/SQLite/process I/O.
//!
//! Snapshots flow through a coalescing latest-snapshot slot ([`UiBridgeSlot`])
//! so the UI always renders the newest state without replaying stale snapshots,
//! while UI commands ride on a dedicated command channel ahead of log output
//! (HIGH #14). Platform system actions in the real desktop app are dispatched
//! over [`UiControlEvent::SystemAction`] to the NSH main thread (HIGH #8).

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use chrono::{DateTime, NaiveDateTime};
use nsh_core::notifications::NotificationPermission;
use rclone_adapter::{
    BisyncMarker, DRIVE_UPLOAD_LIMIT_MESSAGE, InitPreference, LogEvent, LogLevel, OutputLimits,
    ProcessControl, ProcessError, ProcessRunner, ProcessSpec, RealProcessRunner, RunHandle,
    SignInFailure, SignInFailureKind, SpawnOptions, TransferStats, parse_log_line,
    sanitize_sign_in_details, strip_ansi_codes,
};
use sync_core::{
    ACCESS_MARKER_FILENAME, AccountId, CloudCollection, DEFAULT_EXCLUSIONS, Execution,
    GenerationId, Intent, LastRunSummary, MappingId, MappingState, Readiness, RunId, RunOutcome,
    SUGGESTED_EXCLUSIONS, VolumeIdentity, VolumeKind, WallTime, available_actions,
};
use sync_manager::{
    AccountError, AccountRecord, AccountService, AccountServiceConfig, AddDriveAccountRequest,
    AddMappingCommand, ArchiveChoice, ArchiveChoices, ArchiveFolderListing, ArchiveLaterReview,
    ArchiveState, BisyncLauncher, CollectionCandidate, CommandOutcome, ControlledShutdownOutcome,
    DarwinFinderNotifier, DriveAuthorization, FilterChangePreview, FilterMigrationPhase,
    FinderActionDispatch, FinderNotifier, FolderSizeSnapshot, FolderSizeStatus,
    ImportAccountRequest, InitializeCommand, ManagerConfig, ManagerError, ManagerEvent,
    MappingStatusSnapshot, NameRenameBatch, NoopFinderNotifier, OperationCanceller,
    OperationHandle, PreflightPhase, PreparedDraft, PreparedFirstSync, RecoveryCopySide, RunRecord,
    SecretString, SideClassification, SkippedCollection, StatusSnapshot, SyncManager,
    ValidatedFinderAction, WizardInventoryCache, detect_volume_identity,
    init::inspect_local_endpoint_with_progress, inspect_local_endpoint_detailed,
};

use crate::{
    contract::{
        AccountSnapshot, AccountStatus, ActiveRunSnapshot, ActivityEvent, ArchiveReviewDetails,
        ArchiveSuggestions, AttentionItem, AttentionKind, AttentionPriority, CloudFolderCandidate,
        DemoPreset, FilterMigrationProgress, FilterReview, FinderExtensionStatus, FolderSize,
        IconKind, InspectedRunSnapshot, LocationCheck, MappingSnapshot, PreferencesSnapshot,
        RecoveryCauseKind, RecoveryChecklistData, RecoveryCopyItem, RecoveryVolume, ReviewScenario,
        RunPhase, RunRecordSnapshot, STOPPED_RUN_MESSAGE, ScheduledCheck, ScreenRoute,
        StatusModifier, SubfolderNode, Tone, TransferProgress, UiCommand, UiSnapshot,
        UnreviewedConflicts, VolumeSnapshot, WizardCheck, WizardDraft, WizardStep,
        default_local_recovery_path, format_bytes, format_count, is_low_space,
    },
    system_actions::{
        LaunchAtLoginOutcome, SystemActionOutcome, SystemActionRequest, SystemActions,
        is_drive_authorization_url,
    },
};

const DEFAULT_RECENT_RUNS_FOR_UI: usize = 15;
const DEFAULT_RUN_LOG_MAX_LINES: usize = 500;
const RUN_NOTIFICATION_PREFIX: &str = "foldersync-run:";
const DEFAULT_QUIT_TIMEOUT: Duration = Duration::from_secs(85);
const MAX_PENDING_MANAGER_EVENTS: usize = 512;

/// Ordered control events sent from the manager worker to the NSH main thread.
#[derive(Debug, Clone)]
pub enum UiControlEvent {
    Navigate(ScreenRoute),
    ShowWindowAndNavigate(ScreenRoute),
    /// Real macOS desktop action to execute strictly on the NSH main thread (HIGH #8).
    SystemAction {
        request_id: u64,
        request: SystemActionRequest,
    },
    SchedulingPauseFinished {
        failed: bool,
    },
    QuitReady(ControlledShutdownOutcome),
    QuitDeferred,
}

struct UiBridgeInner {
    latest_snapshot: Option<Box<UiSnapshot>>,
    control_events: VecDeque<UiControlEvent>,
    closed: bool,
}

/// Coalescing UI bridge slot: stores ONLY the single latest [`UiSnapshot`]
/// alongside an ordered queue of [`UiControlEvent`]s so slow UI consumers never
/// replay older snapshots or stall behind log floods (HIGH #14).
pub struct UiBridgeSlot {
    inner: Mutex<UiBridgeInner>,
    cv: Condvar,
}

impl UiBridgeSlot {
    fn new() -> Self {
        Self {
            inner: Mutex::new(UiBridgeInner {
                latest_snapshot: None,
                control_events: VecDeque::new(),
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn publish_snapshot(&self, snap: UiSnapshot, control: Option<UiControlEvent>) {
        let mut g = self.inner.lock().unwrap();
        g.latest_snapshot = Some(Box::new(snap));
        g.control_events.extend(control);
        self.cv.notify_all();
    }

    fn push_control(&self, ev: UiControlEvent) {
        let mut g = self.inner.lock().unwrap();
        g.control_events.push_back(ev);
        self.cv.notify_all();
    }

    fn close(&self) {
        let mut g = self.inner.lock().unwrap();
        g.closed = true;
        self.cv.notify_all();
    }

    /// Blocks until either a newer snapshot or at least one control event is ready.
    /// Returns `None` once the worker has exited and no items remain.
    pub fn wait_for_batch(&self) -> Option<(Option<Box<UiSnapshot>>, Vec<UiControlEvent>)> {
        let mut g = self.inner.lock().unwrap();
        while g.latest_snapshot.is_none() && g.control_events.is_empty() && !g.closed {
            g = self.cv.wait(g).unwrap();
        }
        if g.latest_snapshot.is_none() && g.control_events.is_empty() && g.closed {
            return None;
        }
        let snap = g.latest_snapshot.take();
        let events: Vec<UiControlEvent> = g.control_events.drain(..).collect();
        Some((snap, events))
    }

    /// Waits up to `timeout` for the next control event matching `pred` (for tests).
    pub fn wait_for_control_timeout(
        &self,
        timeout: Duration,
        pred: impl Fn(&UiControlEvent) -> bool,
    ) -> Option<UiControlEvent> {
        let deadline = Instant::now() + timeout;
        let mut g = self.inner.lock().unwrap();
        loop {
            if let Some(pos) = g.control_events.iter().position(&pred) {
                return g.control_events.remove(pos);
            }
            if g.closed {
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (next_g, wait_res) = self.cv.wait_timeout(g, remaining).unwrap();
            g = next_g;
            if wait_res.timed_out() {
                return g
                    .control_events
                    .iter()
                    .position(&pred)
                    .and_then(|pos| g.control_events.remove(pos));
            }
        }
    }
}

/// Configuration for creating a [`ManagerSource`].
pub struct ManagerSourceConfig {
    pub state_dir: Option<PathBuf>,
    pub finder_status_dir: Option<PathBuf>,
    pub launcher: Option<Arc<dyn BisyncLauncher>>,
    /// Tests can supply the service with a fake credential store and process runner.
    pub account_service: Option<Arc<AccountService>>,
    /// Overrides the manager's account dependencies for tests.
    pub manager_accounts: Option<AccountServiceConfig>,
    pub finder_notifier: Option<Arc<dyn FinderNotifier>>,
    pub finder_heartbeat_interval: Option<Duration>,
    pub shutdown_timeout: Duration,
    /// Interval for draining `<finder_dir>/actions/*.json` (None disables background polling in unit tests).
    pub finder_poll_interval: Option<Duration>,
}

impl Default for ManagerSourceConfig {
    fn default() -> Self {
        Self {
            state_dir: None,
            finder_status_dir: None,
            launcher: None,
            account_service: None,
            manager_accounts: None,
            // Real interactive desktop app uses DarwinFinderNotifier; tests explicitly pass Noop/Recording (HIGH #15).
            finder_notifier: Some(Arc::new(DarwinFinderNotifier)),
            finder_heartbeat_interval: Some(Duration::from_secs(60)),
            shutdown_timeout: DEFAULT_QUIT_TIMEOUT,
            finder_poll_interval: Some(Duration::from_millis(500)),
        }
    }
}

enum WorkerCmd {
    Command(UiCommand),
    WizardProgress(u64, String, usize),
    WizardWaiting(u64, String, Option<MappingId>),
    WizardChecked(u64, Option<Box<WizardCheckResult>>),
    ArchiveDetailChecked(Result<ArchiveDetailResult, String>),
    AuthorizationReady(SecretString),
    AccountOperationFinished(Result<AccountRecord, ActionIssue>),
    SystemActionCompleted {
        _request_id: u64,
        outcome: SystemActionOutcome,
    },
    DrainFinderActions,
    CheckNotificationPermission,
    OpenRunNotification(RunId),
    ControlledShutdown {
        timeout: Duration,
        restart: bool,
    },
    ShutdownNow,
}

enum ArchiveDetailResult {
    List(ArchiveFolderListing),
    Review(Box<ArchiveLaterReview>),
}

enum ArchiveDetailRequest {
    List {
        mapping_id: MappingId,
        refresh: bool,
    },
    Review {
        mapping_id: MappingId,
        folder: String,
        originals: Option<PathBuf>,
    },
}

struct WorkerWakeState {
    commands: VecDeque<WorkerCmd>,
    latest_mgr_snap: Option<Arc<StatusSnapshot>>,
    events: VecDeque<ManagerEvent>,
    closed: bool,
}

/// Priority-ordered wakeup inbox for the manager worker thread:
/// commands are ALWAYS drained before manager snapshots and events, and manager
/// snapshots coalesce in a single slot so older snapshots are never replayed (HIGH #14).
struct WorkerInbox {
    state: Mutex<WorkerWakeState>,
    cv: Condvar,
}

type WorkerBatch = (
    Vec<WorkerCmd>,
    Option<Arc<StatusSnapshot>>,
    Vec<ManagerEvent>,
);

impl WorkerInbox {
    fn new() -> Self {
        Self {
            state: Mutex::new(WorkerWakeState {
                commands: VecDeque::new(),
                latest_mgr_snap: None,
                events: VecDeque::new(),
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn push_cmd(&self, cmd: WorkerCmd) {
        let mut g = self.state.lock().unwrap();
        if !g.closed {
            g.commands.push_back(cmd);
            self.cv.notify_one();
        }
    }

    fn set_latest_mgr_snap(&self, snap: Arc<StatusSnapshot>) {
        let mut g = self.state.lock().unwrap();
        if !g.closed {
            g.latest_mgr_snap = Some(snap);
            self.cv.notify_one();
        }
    }

    fn push_event(&self, ev: ManagerEvent) {
        let mut g = self.state.lock().unwrap();
        if !g.closed {
            if g.events.len() >= MAX_PENDING_MANAGER_EVENTS {
                // Drop oldest log line before dropping lifecycle events.
                if let Some(pos) = g
                    .events
                    .iter()
                    .position(|e| matches!(e, ManagerEvent::RunOutputLine { .. }))
                {
                    g.events.remove(pos);
                } else {
                    g.events.pop_front();
                }
            }
            g.events.push_back(ev);
            self.cv.notify_one();
        }
    }

    fn close(&self) {
        let mut g = self.state.lock().unwrap();
        g.closed = true;
        self.cv.notify_all();
    }

    fn take_batch(&self) -> Option<WorkerBatch> {
        let mut g = self.state.lock().unwrap();
        while g.commands.is_empty()
            && g.latest_mgr_snap.is_none()
            && g.events.is_empty()
            && !g.closed
        {
            g = self.cv.wait(g).unwrap();
        }
        if g.commands.is_empty() && g.latest_mgr_snap.is_none() && g.events.is_empty() && g.closed {
            return None;
        }
        let cmds: Vec<WorkerCmd> = g.commands.drain(..).collect();
        let snap = g.latest_mgr_snap.take();
        let events: Vec<ManagerEvent> = g.events.drain(..).collect();
        Some((cmds, snap, events))
    }
}

/// Real manager-backed data source owning `SyncManager` on a background worker thread.
pub struct ManagerSource {
    inbox: Arc<WorkerInbox>,
    ui_slot: Arc<UiBridgeSlot>,
    latest_cached: Arc<Mutex<UiSnapshot>>,
    shutdown_timeout: Duration,
    timed_out_shutdown: Arc<AtomicBool>,
    worker_handle: Mutex<Option<JoinHandle<()>>>,
}

impl ManagerSource {
    /// Spawns the background manager worker thread for the real desktop app,
    /// routing platform system actions over [`UiControlEvent::SystemAction`]
    /// to execute strictly on the NSH main thread (HIGH #8).
    pub fn spawn_for_app(config: ManagerSourceConfig) -> Self {
        Self::spawn_internal(config, None)
    }

    /// Spawns the background manager worker thread with an explicit injectable
    /// [`SystemActions`] implementation (used by tests with `RecordingSystemActions`).
    pub fn spawn(config: ManagerSourceConfig, system_actions: Arc<dyn SystemActions>) -> Self {
        Self::spawn_internal(config, Some(system_actions))
    }

    fn spawn_internal(
        config: ManagerSourceConfig,
        system_actions: Option<Arc<dyn SystemActions>>,
    ) -> Self {
        let inbox = Arc::new(WorkerInbox::new());
        let ui_slot = Arc::new(UiBridgeSlot::new());
        let initial_snapshot = empty_loading_snapshot();
        let latest_cached = Arc::new(Mutex::new(initial_snapshot));
        let timed_out_shutdown = Arc::new(AtomicBool::new(false));

        let inbox_for_worker = Arc::clone(&inbox);
        let ui_slot_for_worker = Arc::clone(&ui_slot);
        let cached_for_worker = Arc::clone(&latest_cached);
        let timed_out_for_worker = Arc::clone(&timed_out_shutdown);
        let shutdown_timeout = config.shutdown_timeout;

        let handle = thread::Builder::new()
            .name("foldersync-ui-manager".to_string())
            .spawn(move || {
                manager_worker_main(
                    config,
                    system_actions,
                    inbox_for_worker,
                    ui_slot_for_worker,
                    cached_for_worker,
                    timed_out_for_worker,
                );
            })
            .expect("failed to spawn foldersync-ui-manager worker thread");

        Self {
            inbox,
            ui_slot,
            latest_cached,
            shutdown_timeout,
            timed_out_shutdown,
            worker_handle: Mutex::new(Some(handle)),
        }
    }

    /// Returns a cloned snapshot immediately without touching manager locks.
    pub fn snapshot(&self) -> UiSnapshot {
        self.latest_cached.lock().unwrap().clone()
    }

    /// Returns the coalescing UI bridge slot (consumed off the NSH thread via `blocking`).
    pub fn ui_slot(&self) -> Arc<UiBridgeSlot> {
        Arc::clone(&self.ui_slot)
    }

    /// Non-blocking dispatch of a [`UiCommand`] to the manager worker thread.
    pub fn dispatch(&self, cmd: UiCommand) {
        self.inbox.push_cmd(WorkerCmd::Command(cmd));
    }

    pub fn check_notification_permission(&self) {
        self.inbox.push_cmd(WorkerCmd::CheckNotificationPermission);
    }

    pub fn open_run_notification(&self, notification_id: &str) {
        if let Some(id) = notification_id.strip_prefix(RUN_NOTIFICATION_PREFIX)
            && !id.is_empty()
        {
            self.inbox
                .push_cmd(WorkerCmd::OpenRunNotification(RunId::new(id)));
        }
    }

    /// Reports the actual outcome of a main-thread system action back to the worker (HIGH #8).
    pub fn complete_system_action(&self, request_id: u64, outcome: SystemActionOutcome) {
        self.inbox.push_cmd(WorkerCmd::SystemActionCompleted {
            _request_id: request_id,
            outcome,
        });
    }

    /// Triggers the single controlled-stop quit flow on the manager worker thread.
    pub fn request_controlled_shutdown(&self) {
        self.request_shutdown(false);
    }

    pub(crate) fn request_shutdown(&self, restart: bool) {
        self.inbox.push_cmd(WorkerCmd::ControlledShutdown {
            restart,
            timeout: self.shutdown_timeout,
        });
    }

    /// Triggers Finder action file drain immediately (useful in deterministic tests).
    pub fn poll_finder_actions(&self) {
        self.inbox.push_cmd(WorkerCmd::DrainFinderActions);
    }

    /// Gracefully stops the worker thread and closes `SyncManager`.
    pub fn shutdown(&self) {
        self.inbox.push_cmd(WorkerCmd::ShutdownNow);
        if !self.timed_out_shutdown.load(Ordering::SeqCst)
            && let Some(handle) = self.worker_handle.lock().unwrap().take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for ManagerSource {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct LiveRunProgress {
    mapping_id: MappingId,
    run_id: RunId,
    started_at: Instant,
    samples: VecDeque<(Instant, u64, u64)>,
    transfer: TransferProgress,
}

impl LiveRunProgress {
    fn new(mapping_id: MappingId, run_id: RunId, started_at: Instant) -> Self {
        Self {
            mapping_id,
            run_id,
            started_at,
            samples: VecDeque::from([(started_at, 0, 0)]),
            transfer: TransferProgress::default(),
        }
    }

    fn record(
        &mut self,
        now: Instant,
        bytes: u64,
        files: u64,
        expected_bytes: Option<u64>,
        expected_files: Option<u64>,
        (bytes_already_present, files_already_present): (u64, u64),
    ) {
        const RATE_WINDOW: Duration = Duration::from_secs(120);
        if self.samples.len() == 1 {
            // Start the rate at the verified offset so already-copied files
            // contribute to completion without inflating this attempt's rate.
            self.samples[0] = (
                self.started_at,
                bytes_already_present,
                files_already_present,
            );
        }
        let bytes = bytes
            .saturating_add(bytes_already_present)
            .min(expected_bytes.unwrap_or(u64::MAX));
        let files = files
            .saturating_add(files_already_present)
            .min(expected_files.unwrap_or(u64::MAX));
        let progress = &mut self.transfer;
        progress.bytes_transferred = progress.bytes_transferred.max(bytes);
        progress.files_transferred = progress.files_transferred.max(files);
        progress.expected_bytes = expected_bytes;
        progress.expected_files = expected_files;
        self.samples
            .push_back((now, progress.bytes_transferred, progress.files_transferred));
        while self
            .samples
            .get(1)
            .is_some_and(|(time, _, _)| now.duration_since(*time) >= RATE_WINDOW)
        {
            self.samples.pop_front();
        }
        let (baseline, previous_bytes, previous_files) = self.samples[0];
        let sample_secs = now.duration_since(baseline).as_secs_f64();
        if sample_secs == 0.0 {
            return;
        }
        let bytes_per_second =
            progress.bytes_transferred.saturating_sub(previous_bytes) as f64 / sample_secs;
        let files_per_second =
            progress.files_transferred.saturating_sub(previous_files) as f64 / sample_secs;
        progress.bytes_per_second = Some(bytes_per_second.round() as u64);
        progress.eta_seconds = None;
        if now.duration_since(self.started_at) >= RATE_WINDOW {
            let byte_eta = expected_bytes.and_then(|total| {
                remaining_seconds(
                    total.saturating_sub(progress.bytes_transferred),
                    bytes_per_second,
                )
            });
            let file_eta = expected_files.and_then(|total| {
                remaining_seconds(
                    total.saturating_sub(progress.files_transferred),
                    files_per_second,
                )
            });
            progress.eta_seconds = byte_eta
                .zip(file_eta)
                .map(|(bytes, files)| bytes.max(files));
        }
    }
}

fn remaining_seconds(remaining: u64, units_per_second: f64) -> Option<u64> {
    if remaining == 0 {
        Some(0)
    } else if units_per_second > 0.0 {
        Some((remaining as f64 / units_per_second).ceil() as u64)
    } else {
        None
    }
}

#[cfg(test)]
#[test]
fn live_transfer_waits_two_minutes_then_uses_the_slower_trailing_rate() {
    let start = Instant::now();
    let mut run = LiveRunProgress::new(MappingId::new("test"), RunId::new("test-run"), start);
    run.record(
        start + Duration::from_secs(60),
        600,
        30,
        Some(3_600),
        Some(600),
        (0, 0),
    );
    assert_eq!(run.transfer.eta_seconds, None);
    run.record(
        start + Duration::from_secs(120),
        1_200,
        60,
        Some(3_600),
        Some(600),
        (0, 0),
    );
    assert_eq!(run.transfer.eta_seconds, Some(1_080));
    run.record(
        start + Duration::from_secs(240),
        2_400,
        180,
        Some(3_600),
        Some(600),
        (0, 0),
    );
    assert_eq!(run.transfer.eta_seconds, Some(420));
    run.record(
        start + Duration::from_secs(360),
        1_800,
        100,
        Some(3_600),
        Some(600),
        (0, 0),
    );
    assert_eq!(run.transfer.bytes_transferred, 2_400);
    assert_eq!(run.transfer.files_transferred, 180);
    assert_eq!(run.transfer.eta_seconds, None);
}

#[cfg(test)]
#[test]
fn live_transfer_counts_already_present_files_without_boosting_the_rate() {
    let start = Instant::now();
    let mut run = LiveRunProgress::new(MappingId::new("test"), RunId::new("resume"), start);
    run.record(start, 0, 0, Some(800), Some(8), (300, 3));
    assert_eq!(run.transfer.line(), "300 B of 800 B · 3 of 8 files");
    run.record(
        start + Duration::from_secs(120),
        100,
        1,
        Some(800),
        Some(8),
        (300, 3),
    );
    assert_eq!(run.transfer.files_transferred, 4);
    assert_eq!(run.transfer.bytes_per_second, Some(1));
    assert_eq!(run.transfer.eta_seconds, Some(480));
}

enum AccountOperation {
    Authorize(DriveAuthorization),
    Import(ImportAccountRequest),
    Check(AccountId),
}

struct PendingFolderSize {
    account: AccountId,
    folder_id: String,
    handle: OperationHandle<FolderSizeSnapshot>,
    canceled: bool,
}

#[derive(Clone)]
enum WizardCheckKind {
    Catalog,
    CreateFolder(String),
    Inventory { save: bool, resume: bool },
    SaveDraft,
    FilterPreview,
    StartFirstSync,
}

struct RequestedWizardCheck {
    generation: u64,
    previous_step: WizardStep,
    kind: WizardCheckKind,
}

struct RunningWizardCheck {
    generation: u64,
    control: ProcessControl,
    worker: JoinHandle<()>,
}

type WizardCatalog = (Vec<CloudFolderCandidate>, Vec<SkippedCollection>);

enum ActionIssue {
    General(String),
    SignIn(SignInFailure),
}

impl From<ManagerError> for ActionIssue {
    fn from(error: ManagerError) -> Self {
        match error {
            ManagerError::GoogleSignIn(failure) => Self::SignIn(failure),
            other => Self::General(manager_error_text(other)),
        }
    }
}

enum WizardCheckResult {
    Catalog(Result<WizardCatalog, String>),
    CreateFolder(Result<CollectionCandidate, ManagerError>),
    Inventory(Box<WizardDraft>, Option<Result<PreparedDraft, String>>),
    SaveDraft(Result<PreparedDraft, String>),
    StartFirstSync {
        wizard: Box<WizardDraft>,
        mapping: Option<Result<(MappingId, PreparedFirstSync), String>>,
    },
    FilterPreview(Result<Box<FilterChangePreview>, String>),
    Error(ActionIssue),
}

struct WorkerState {
    mgr: Option<Arc<SyncManager>>,
    account_service: Option<Arc<AccountService>>,
    account_worker: Option<JoinHandle<()>>,
    account_operation_id: Option<AccountId>,
    reconnecting_account: Option<AccountId>,
    authorization_canceller: Option<OperationCanceller>,
    authorization_url: Option<SecretString>,
    unverified_accounts: BTreeSet<AccountId>,
    inbox: Arc<WorkerInbox>,
    system_actions: Option<Arc<dyn SystemActions>>,
    next_sys_action_id: u64,
    local_account_parents: BTreeMap<AccountId, PathBuf>,
    recent_runs_cache: BTreeMap<MappingId, Vec<RunRecordSnapshot>>,
    recent_runs_dirty: bool,
    name_rename_history: BTreeMap<MappingId, Result<Arc<[NameRenameBatch]>, String>>,
    live_progress: Option<LiveRunProgress>,
    first_sync_started_at: Option<Instant>,
    filter_preview: Option<FilterChangePreview>,
    filter_migration_watch: Option<FilterMigrationWatch>,
    wizard: WizardDraft,
    cloud_catalog: Vec<CloudFolderCandidate>,
    skipped_cloud_folders: Vec<SkippedCollection>,
    cloud_catalog_error: Option<String>,
    pending_folder_size: Option<PendingFolderSize>,
    next_wizard_check: u64,
    requested_wizard_check: Option<RequestedWizardCheck>,
    wizard_inventory: Arc<Mutex<WizardInventoryCache>>,
    running_wizard_check: Option<RunningWizardCheck>,
    archive_suggestions: Option<ArchiveSuggestions>,
    archive_suggestion_request: Option<ArchiveDetailRequest>,
    archive_suggestion_worker: Option<(ProcessControl, JoinHandle<()>)>,
    archive_review: Option<ArchiveLaterReview>,
    requested_folder_size: Option<String>,
    inspected_run: Option<InspectedRunSnapshot>,
    recovery_checklist: Option<RecoveryChecklistData>,
    preferences: PreferencesSnapshot,
    recent_events: Vec<ActivityEvent>,
    next_event_id: u64,
    raw_log: Vec<String>,
    status_notice: Option<String>,
    action_error: Option<String>,
    scheduling_error: Option<String>,
    sign_in_error: Option<SignInFailure>,
    recovery_change_error: Option<(MappingId, String)>,
    device_id: String,
}

struct FilterMigrationWatch {
    previous_generation: GenerationId,
    accepted_sequence: u64,
}

fn manager_worker_main(
    config: ManagerSourceConfig,
    system_actions: Option<Arc<dyn SystemActions>>,
    inbox: Arc<WorkerInbox>,
    ui_slot: Arc<UiBridgeSlot>,
    latest_cached: Arc<Mutex<UiSnapshot>>,
    timed_out_shutdown: Arc<AtomicBool>,
) {
    let mut mgr_cfg = match config.state_dir {
        Some(dir) => ManagerConfig::with_state_dir(dir),
        None => ManagerConfig {
            state_dir: None,
            finder_status_dir: None,
            finder_notifier: Arc::new(NoopFinderNotifier),
            finder_heartbeat_interval: Some(Duration::from_secs(60)),
            clock: Arc::new(sync_manager::SystemClock),
            process_inspector: Arc::new(sync_manager::OsProcessInspector),
            launcher: Arc::new(sync_manager::RealBisyncLauncher::new(None)),
            event_buffer_capacity: sync_manager::snapshot::DEFAULT_EVENT_BUFFER_CAPACITY,
        },
    };
    mgr_cfg.finder_status_dir = config.finder_status_dir;
    mgr_cfg.finder_heartbeat_interval = config.finder_heartbeat_interval;
    if let Some(launcher) = config.launcher {
        mgr_cfg.launcher = launcher;
    }
    if let Some(notifier) = config.finder_notifier {
        mgr_cfg.finder_notifier = notifier;
    }

    let mut state = WorkerState {
        mgr: None,
        account_service: config.account_service,
        account_worker: None,
        account_operation_id: None,
        reconnecting_account: None,
        authorization_canceller: None,
        authorization_url: None,
        unverified_accounts: BTreeSet::new(),
        inbox: inbox.clone(),
        system_actions,
        next_sys_action_id: 1,
        local_account_parents: BTreeMap::new(),
        recent_runs_cache: BTreeMap::new(),
        recent_runs_dirty: true,
        name_rename_history: BTreeMap::new(),
        live_progress: None,
        first_sync_started_at: None,
        filter_preview: None,
        filter_migration_watch: None,
        wizard: default_real_wizard(),
        cloud_catalog: Vec::new(),
        skipped_cloud_folders: Vec::new(),
        cloud_catalog_error: None,
        pending_folder_size: None,
        next_wizard_check: 0,
        requested_wizard_check: None,
        wizard_inventory: Arc::default(),
        running_wizard_check: None,
        archive_suggestions: None,
        archive_suggestion_request: None,
        archive_suggestion_worker: None,
        archive_review: None,
        requested_folder_size: None,
        inspected_run: None,
        recovery_checklist: None,
        preferences: default_real_preferences(),
        recent_events: Vec::new(),
        next_event_id: 1,
        raw_log: Vec::new(),
        status_notice: None,
        action_error: None,
        scheduling_error: None,
        sign_in_error: None,
        recovery_change_error: None,
        device_id: "this-mac".to_owned(),
    };

    let mut snap_fwd_handle = None;
    let mut ev_fwd_handle = None;
    let mut finder_poll_handle = None;
    let stop_flag = Arc::new(AtomicBool::new(false));

    let account_config = config.manager_accounts.unwrap_or_else(|| {
        let mut config = AccountServiceConfig::with_state_dir("");
        config.process_runner = Arc::new(DriveAccountProcessRunner);
        config
    });
    match SyncManager::open_with_account_config(mgr_cfg, account_config) {
        Ok(mgr) => {
            // Restore persisted local-fixture account parent paths across restarts (HIGH #3).
            if let Ok(accounts) = mgr.list_accounts() {
                for acct in &accounts {
                    let candidate = PathBuf::from(&acct.remote_root_folder_id);
                    if acct.kind == "local_fixture" && candidate.is_absolute() && candidate.is_dir()
                    {
                        state
                            .local_account_parents
                            .insert(acct.id.clone(), candidate);
                    }
                }
                if let Some(first) = accounts.first() {
                    state.wizard.selected_account = first.id.clone();
                    state.wizard.step = if accounts.len() > 1 {
                        WizardStep::Account
                    } else {
                        WizardStep::Folder
                    };
                }
            }

            let snap_rx = mgr.subscribe_snapshots(1);
            let ev_rx = mgr.subscribe_events(256);
            let inbox_snap = Arc::clone(&inbox);
            snap_fwd_handle = Some(thread::spawn(move || {
                while let Ok(snap) = snap_rx.recv() {
                    inbox_snap.set_latest_mgr_snap(snap);
                }
            }));
            let inbox_ev = Arc::clone(&inbox);
            ev_fwd_handle = Some(thread::spawn(move || {
                while let Ok(ev) = ev_rx.recv() {
                    inbox_ev.push_event(ev);
                }
            }));
            if let Some(interval) = config.finder_poll_interval {
                let inbox_poll = Arc::clone(&inbox);
                let flag = Arc::clone(&stop_flag);
                finder_poll_handle = Some(thread::spawn(move || {
                    while !flag.load(Ordering::Relaxed) {
                        thread::sleep(interval);
                        if flag.load(Ordering::Relaxed) {
                            break;
                        }
                        inbox_poll.push_cmd(WorkerCmd::DrainFinderActions);
                    }
                }));
            }
            let startup_events = mgr.recent_events();
            state.mgr = Some(Arc::new(mgr));
            for event in startup_events {
                if matches!(&event, ManagerEvent::RunFinished { outcome, .. } if outcome == "engine_check_failed")
                {
                    handle_manager_event(&mut state, event);
                }
            }
            if state
                .local_account_parents
                .contains_key(&state.wizard.selected_account)
            {
                refresh_real_catalog(&mut state);
            }
            emit_snapshot(&mut state, None, &ui_slot, &latest_cached, None);
            start_wizard_check(&mut state);
        }
        Err(err) => {
            state.action_error = Some(format!("{} {}", err.cause(), err.next_step()));
            emit_snapshot(&mut state, None, &ui_slot, &latest_cached, None);
        }
    }

    let mut skip_helper_joins = false;
    'worker: while let Some((cmds, latest_mgr_snap, events)) = inbox.take_batch() {
        let mut need_emit = false;
        let mut explicit_snap: Option<Arc<StatusSnapshot>> = None;

        // 1. ALWAYS process commands FIRST (Stop/Quit/UI actions never wait behind logs, HIGH #14).
        for cmd in cmds {
            match cmd {
                WorkerCmd::Command(ui_cmd) => {
                    let check_local_path = matches!(&ui_cmd, UiCommand::WizardSetLocalPath(_));
                    let changes_scheduling = matches!(&ui_cmd, UiCommand::SetSchedulingPaused(_));
                    let (nav, sys_req) = handle_ui_command(&mut state, ui_cmd);
                    if changes_scheduling {
                        let finished = UiControlEvent::SchedulingPauseFinished {
                            failed: state.scheduling_error.is_some(),
                        };
                        emit_snapshot(&mut state, None, &ui_slot, &latest_cached, Some(finished));
                        continue;
                    }
                    if check_local_path {
                        if !state.wizard.local_path.is_empty() {
                            // Publish the path without waiting on any of the inventory probes.
                            let pending = {
                                let mut cached = latest_cached.lock().unwrap();
                                cached.wizard = state.wizard.clone();
                                cached.clone()
                            };
                            ui_slot.publish_snapshot(pending, None);
                        }
                        refresh_wizard_inventory(&mut state);
                    }
                    need_emit = true;
                    if let Some(route) = nav {
                        ui_slot.push_control(UiControlEvent::Navigate(route));
                    }
                    if let Some((request_id, request)) = sys_req {
                        ui_slot.push_control(UiControlEvent::SystemAction {
                            request_id,
                            request,
                        });
                    }
                }
                WorkerCmd::WizardProgress(generation, label, files_counted) => {
                    if wizard_progress_matches(&state, generation)
                        && let Some(check) = &mut state.wizard.transition_check
                    {
                        check.label = label;
                        check.files_counted = files_counted;
                        check.waiting = false;
                        check.holder = None;
                        need_emit = true;
                    }
                }
                WorkerCmd::ArchiveDetailChecked(result) => {
                    if let Some((control, worker)) = state.archive_suggestion_worker.take() {
                        let _ = worker.join();
                        if control.check().is_ok()
                            && let Some(view) = &mut state.archive_suggestions
                        {
                            view.checking = false;
                            match result {
                                Ok(ArchiveDetailResult::List(listing)) => {
                                    view.suggestions = listing.suggestions;
                                    view.eligible = listing.eligible;
                                }
                                Ok(ArchiveDetailResult::Review(review)) => {
                                    view.review = Some(ArchiveReviewDetails {
                                        candidate: review.candidate.clone(),
                                        space: review.space.clone(),
                                        holding_path: review.holding_path.clone(),
                                        name_repair_count: review.name_repairs.len(),
                                    });
                                    state.archive_review = Some(*review);
                                }
                                Err(message) => view.message = Some(message),
                            }
                            need_emit = true;
                        }
                    }
                }
                WorkerCmd::WizardWaiting(generation, label, holder) => {
                    if wizard_progress_matches(&state, generation)
                        && let Some(check) = &mut state.wizard.transition_check
                    {
                        check.label = label;
                        check.files_counted = 0;
                        check.waiting = true;
                        check.holder = holder;
                        need_emit = true;
                    }
                }
                WorkerCmd::WizardChecked(generation, result) => {
                    if let Some(job) = state.running_wizard_check.take() {
                        let _ = job.worker.join();
                    }
                    if wizard_check_matches(&state, generation)
                        && let Some(result) = result
                    {
                        state.requested_wizard_check = None;
                        state.wizard.transition_check = None;
                        state.wizard.location_check_pending = false;
                        match *result {
                            WizardCheckResult::Catalog(result) => apply_catalog(&mut state, result),
                            WizardCheckResult::CreateFolder(result) => {
                                apply_created_folder(&mut state, result);
                            }
                            WizardCheckResult::Error(error) => {
                                record_action_issue(&mut state, error)
                            }
                            WizardCheckResult::Inventory(wizard, prepared) => {
                                apply_checked_wizard(&mut state, *wizard);
                                if let Some(prepared) = prepared {
                                    commit_checked_draft(&mut state, prepared);
                                }
                            }
                            WizardCheckResult::StartFirstSync { wizard, mapping } => {
                                apply_checked_wizard(&mut state, *wizard);
                                if let Some(error) = first_sync_check_error(&state.wizard) {
                                    invalidate_wizard_confirmation(&mut state.wizard);
                                    state.action_error = Some(error.to_owned());
                                } else if let Some(mapping) = mapping {
                                    start_checked_first_sync(&mut state, mapping);
                                }
                            }
                            WizardCheckResult::FilterPreview(Ok(preview)) => {
                                state.wizard.filter_review = Some(project_filter_review(
                                    &preview,
                                    state.wizard.volume_free_bytes,
                                ));
                                state.filter_preview = Some(*preview);
                            }
                            WizardCheckResult::FilterPreview(Err(error)) => {
                                state.wizard.step = WizardStep::Subfolders;
                                state.action_error = Some(error);
                            }
                            WizardCheckResult::SaveDraft(prepared) => {
                                if commit_checked_draft(&mut state, prepared) {
                                    ui_slot.push_control(UiControlEvent::Navigate(
                                        ScreenRoute::Overview,
                                    ));
                                }
                            }
                        }
                    }
                    need_emit = true;
                }
                WorkerCmd::AuthorizationReady(url) => {
                    if state.authorization_canceller.is_none() {
                        continue;
                    }
                    state.authorization_url = Some(url.clone());
                    if let Some((request_id, request)) = dispatch_system_action(
                        &mut state,
                        SystemActionRequest::OpenDriveAuthorization(url),
                    ) {
                        ui_slot.push_control(UiControlEvent::SystemAction {
                            request_id,
                            request,
                        });
                    }
                    need_emit = true;
                }
                WorkerCmd::AccountOperationFinished(result) => {
                    if let Some(worker) = state.account_worker.take() {
                        let _ = worker.join();
                    }
                    let operation_id = state.account_operation_id.take();
                    let was_authorizing = state.reconnecting_account.take().is_some();
                    state.authorization_canceller = None;
                    state.authorization_url = None;
                    match result {
                        Ok(account) => {
                            state.unverified_accounts.remove(&account.id);
                            if state.wizard.step == WizardStep::Account
                                && !state
                                    .mgr
                                    .as_ref()
                                    .and_then(|mgr| mgr.list_accounts().ok())
                                    .is_some_and(|accounts| {
                                        accounts.iter().any(|a| {
                                            a.id == state.wizard.selected_account
                                                && a.auth_status == "ready"
                                        })
                                    })
                            {
                                state.wizard.selected_account = account.id.clone();
                            }
                            state.status_notice = Some(if account.kind == "drive" {
                                format!("Access checked for {}.", account.id)
                            } else {
                                format!("Imported the configuration for {}.", account.id)
                            });
                            if !was_authorizing && let Some(mgr) = &state.mgr {
                                for mapping in &mgr.snapshot().mappings {
                                    if mapping.account_id == account.id
                                        && mapping.readiness == Readiness::AuthenticationRequired
                                        && let Err(err) = mgr.check_again(mapping.id.clone())
                                    {
                                        state.action_error =
                                            Some(format!("{} {}", err.cause(), err.next_step()));
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            if let Some(id) = operation_id {
                                state.unverified_accounts.insert(id);
                            }
                            record_action_issue(&mut state, err);
                        }
                    }
                    need_emit = true;
                }
                WorkerCmd::SystemActionCompleted {
                    _request_id: _,
                    outcome,
                } => {
                    apply_system_action_outcome(&mut state, outcome);
                    need_emit = true;
                }
                WorkerCmd::CheckNotificationPermission => {
                    if let Some((request_id, request)) = dispatch_system_action(
                        &mut state,
                        SystemActionRequest::NotificationPermission { request: false },
                    ) {
                        ui_slot.push_control(UiControlEvent::SystemAction {
                            request_id,
                            request,
                        });
                    }
                    need_emit = true;
                }
                WorkerCmd::OpenRunNotification(run_id) => {
                    let run = state.mgr.as_ref().map(|mgr| mgr.get_run(&run_id));
                    match run {
                        Some(Ok(Some(run))) => {
                            let mapping_id = run.mapping_id;
                            load_inspected_run(&mut state, &mapping_id, &run_id);
                            emit_snapshot(&mut state, None, &ui_slot, &latest_cached, None);
                            ui_slot.push_control(UiControlEvent::ShowWindowAndNavigate(
                                ScreenRoute::RunInspection { mapping_id, run_id },
                            ));
                        }
                        Some(Err(err)) => {
                            state.action_error = Some(manager_error_text(err));
                            need_emit = true;
                        }
                        _ => {}
                    }
                }
                WorkerCmd::DrainFinderActions => {
                    let mut ui_actions = Vec::new();
                    let mut had_finder_activity = false;
                    if let Some(mgr) = &state.mgr {
                        let dispatches = mgr.drain_finder_actions();
                        for d in dispatches {
                            had_finder_activity = true;
                            match d {
                                FinderActionDispatch::Executed { action, .. } => {
                                    let msg = match action {
                                        ValidatedFinderAction::SyncNow { mapping_id, .. } => {
                                            let name = activity_mapping_name(&state, &mapping_id);
                                            format!("Finder requested Sync now for {name}.")
                                        }
                                        ValidatedFinderAction::Pause { mapping_id, .. } => {
                                            let name = activity_mapping_name(&state, &mapping_id);
                                            format!("Finder requested Pause for {name}.")
                                        }
                                        _ => "FolderSync handled a Finder request.".to_owned(),
                                    };
                                    push_ui_event(&mut state, msg, None);
                                }
                                FinderActionDispatch::UiRequested { action, .. } => {
                                    ui_actions.push(action);
                                }
                                FinderActionDispatch::CommandFailed { action, cause, .. } => {
                                    let label = plain_finder_action_label(&action);
                                    state.action_error =
                                        Some(format!("{label} from Finder couldn't run: {cause}"));
                                    push_ui_event(
                                        &mut state,
                                        format!("{label} from Finder couldn't run."),
                                        None,
                                    );
                                }
                                FinderActionDispatch::Rejected { reason, .. } => {
                                    state.action_error = Some(format!(
                                        "FolderSync ignored an invalid Finder request: {reason}"
                                    ));
                                    push_ui_event(
                                        &mut state,
                                        "FolderSync ignored an invalid Finder request.".to_owned(),
                                        None,
                                    );
                                }
                            }
                        }
                    }
                    if had_finder_activity {
                        need_emit = true;
                    }
                    for act in ui_actions {
                        match act {
                            ValidatedFinderAction::OpenApp { mapping_id, .. } => {
                                let route = match mapping_id {
                                    Some(id) => ScreenRoute::MappingDetail(id),
                                    None => ScreenRoute::Overview,
                                };
                                ui_slot.push_control(UiControlEvent::ShowWindowAndNavigate(route));
                            }
                            ValidatedFinderAction::ShowLastRun { mapping_id, .. } => {
                                if let Some(mgr) = &state.mgr
                                    && let Some(run_id) = mgr.last_run_id(&mapping_id)
                                {
                                    load_inspected_run(&mut state, &mapping_id, &run_id);
                                    emit_snapshot(&mut state, None, &ui_slot, &latest_cached, None);
                                    ui_slot.push_control(UiControlEvent::ShowWindowAndNavigate(
                                        ScreenRoute::RunInspection { mapping_id, run_id },
                                    ));
                                } else {
                                    ui_slot.push_control(UiControlEvent::ShowWindowAndNavigate(
                                        ScreenRoute::MappingDetail(mapping_id),
                                    ));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                WorkerCmd::ControlledShutdown { timeout, restart } => {
                    if state.account_worker.is_some() && state.reconnecting_account.is_none() {
                        state.action_error = Some(
                            "Finish the account operation before quitting FolderSync.".to_owned(),
                        );
                        ui_slot.push_control(UiControlEvent::QuitDeferred);
                        need_emit = true;
                        continue;
                    }
                    finish_wizard_worker(&mut state);
                    finish_archive_suggestions(&mut state);
                    if let Some(mgr) = state.mgr.take() {
                        match mgr.controlled_shutdown(timeout) {
                            Ok(outcome) => {
                                if restart
                                    && let Err(err) = state.system_actions.as_ref().map_or_else(
                                        crate::system_actions::restart_after_exit,
                                        |actions| actions.restart_after_exit(),
                                    )
                                {
                                    state.mgr = Some(mgr);
                                    state.action_error = Some(err);
                                    ui_slot.push_control(UiControlEvent::QuitDeferred);
                                    need_emit = true;
                                    continue;
                                }
                                stop_flag.store(true, Ordering::Relaxed);
                                let timed_out = matches!(
                                    outcome,
                                    ControlledShutdownOutcome::TimedOutInterrupted { .. }
                                );
                                // The manager already requested cancellation and gave sign-in a
                                // bounded cleanup window. A slow credential backend must not hold Quit.
                                let authorization_still_finishing =
                                    state.reconnecting_account.is_some()
                                        && state
                                            .account_worker
                                            .as_ref()
                                            .is_some_and(|worker| !worker.is_finished());
                                if authorization_still_finishing {
                                    drop(state.account_worker.take());
                                }
                                if timed_out || authorization_still_finishing {
                                    timed_out_shutdown.store(true, Ordering::SeqCst);
                                    skip_helper_joins = true;
                                }
                                // Send QuitReady BEFORE dropping SyncManager / joining threads (HIGH #6).
                                ui_slot.push_control(UiControlEvent::QuitReady(outcome));
                                drop(mgr);
                                break 'worker;
                            }
                            Err(err) => {
                                // Surface timeout persistence error; do NOT send QuitReady (HIGH #6).
                                ui_slot.push_control(UiControlEvent::QuitDeferred);
                                state.mgr = Some(mgr);
                                state.action_error =
                                    Some(format!("{} {}", err.cause(), err.next_step()));
                                need_emit = true;
                            }
                        }
                    } else {
                        stop_flag.store(true, Ordering::Relaxed);
                        ui_slot.push_control(UiControlEvent::QuitReady(
                            ControlledShutdownOutcome::Clean,
                        ));
                        break 'worker;
                    }
                }
                WorkerCmd::ShutdownNow => {
                    finish_wizard_worker(&mut state);
                    finish_archive_suggestions(&mut state);
                    stop_flag.store(true, Ordering::Relaxed);
                    if state.reconnecting_account.is_some()
                        && let Some(mgr) = &state.mgr
                    {
                        let _ = mgr.controlled_shutdown(config.shutdown_timeout);
                    }
                    if let Some(worker) = state.account_worker.take() {
                        let _ = worker.join();
                    }
                    if let Some(mgr) = state.mgr.take().and_then(Arc::into_inner) {
                        let _ = mgr.shutdown();
                    }
                    break 'worker;
                }
            }
        }

        // 2. Process manager events (without rebuilding snapshot on every log line, HIGH #14).
        for ev in events {
            if let ManagerEvent::RunFinished {
                mapping_id,
                run_id,
                outcome,
                ..
            } = &ev
                && !matches!(
                    outcome.as_str(),
                    "success"
                        | "stopped"
                        | "first_sync_stopped"
                        | "canceled_before_spawn"
                        | "engine_check_failed"
                )
            {
                let name = activity_mapping_name(&state, mapping_id);
                let body = activity_run_finish_message(&name, outcome, None);
                if let Some((request_id, request)) = dispatch_system_action(
                    &mut state,
                    SystemActionRequest::Notify {
                        id: format!("{RUN_NOTIFICATION_PREFIX}{run_id}"),
                        title: "FolderSync · Run details".to_owned(),
                        body,
                    },
                ) {
                    ui_slot.push_control(UiControlEvent::SystemAction {
                        request_id,
                        request,
                    });
                }
            }
            if handle_manager_event(&mut state, ev) {
                need_emit = true;
            }
        }

        // 3. Apply the single newest manager snapshot (coalesced, never stale).
        if let Some(snap) = latest_mgr_snap {
            update_folder_size(&mut state);
            if let Some(ref mid) = state.wizard.first_sync_mapping_id
                && let Some(m) = snap.mappings.iter().find(|m| &m.id == mid)
            {
                if !state.wizard.first_sync_completed
                    && let Some(started) = state.first_sync_started_at
                {
                    state.wizard.first_sync_elapsed_secs = started.elapsed().as_secs();
                }
                let adopting = state.wizard.review_scenario == ReviewScenario::BothPopulated;
                if adopting {
                    state.wizard.adoption_pending = m.adoption_pending;
                }
                if state.wizard.filter_migration_progress.is_some() {
                    update_filter_migration(&mut state, m, snap.sequence);
                } else if m.readiness == Readiness::Ready && m.execution == Execution::Idle {
                    let verified = if adopting {
                        m.scheduling_enabled && m.active_generation_id.is_some()
                    } else {
                        state.wizard.first_sync_preflight_done
                    };
                    if verified {
                        state.wizard.first_sync_preflight_done = true;
                        state.wizard.first_sync_markers_ready = true;
                        state.wizard.first_sync_completed = true;
                        state.wizard.first_sync_stopping = false;
                    }
                } else if adopting
                    && state.wizard.first_sync_stopping
                    && matches!(m.execution, Execution::Idle | Execution::Interrupted)
                {
                    show_stopped_first_sync(&mut state);
                } else if m.stopped_first_sync.is_some() {
                    state.wizard.first_sync_stopping = false;
                } else if state.wizard.first_sync_stopping
                    && m.execution == Execution::Idle
                    && m.readiness == Readiness::NeedsInitialization
                {
                    show_stopped_first_sync(&mut state);
                } else if state.wizard.step == WizardStep::FirstSync
                    && m.execution == Execution::Idle
                    && let Some(cause) = snap.archives.iter().find_map(|archive| {
                        if &archive.mapping_id == mid
                            && let ArchiveState::Failed { cause } = &archive.state
                        {
                            Some(cause.clone())
                        } else {
                            None
                        }
                    })
                {
                    state.wizard.first_sync_stopping = false;
                    state.wizard.first_sync_error = Some(cause);
                }
            }
            explicit_snap = Some(snap);
            need_emit = true;
        }

        if need_emit {
            emit_snapshot(
                &mut state,
                explicit_snap.as_deref(),
                &ui_slot,
                &latest_cached,
                None,
            );
        }
        start_wizard_check(&mut state);
        start_archive_suggestions(&mut state);
    }

    finish_wizard_worker(&mut state);
    finish_archive_suggestions(&mut state);
    stop_flag.store(true, Ordering::Relaxed);
    inbox.close();
    ui_slot.close();
    drop(state.mgr.take());
    if let Some(worker) = state.account_worker.take() {
        let _ = worker.join();
    }
    if !skip_helper_joins {
        if let Some(h) = snap_fwd_handle {
            let _ = h.join();
        }
        if let Some(h) = ev_fwd_handle {
            let _ = h.join();
        }
        if let Some(h) = finder_poll_handle {
            let _ = h.join();
        }
    }
}

fn plain_finder_action_label(action: &ValidatedFinderAction) -> &'static str {
    match action {
        ValidatedFinderAction::SyncNow { .. } => "Sync now",
        ValidatedFinderAction::Pause { .. } => "Pause",
        ValidatedFinderAction::OpenApp { .. } => "Open FolderSync",
        ValidatedFinderAction::ShowLastRun { .. } => "Show last run",
    }
}

fn activity_change_start_message(name: &str, cause: sync_manager::snapshot::ChangeCause) -> String {
    use sync_manager::snapshot::ChangeCause;
    let reason = match cause {
        ChangeCause::Local => "changed on this Mac",
        ChangeCause::Drive => "changed in Google Drive",
    };
    format!("{name} {reason} — sync started")
}

fn activity_run_start_message(mode: &str, mapping_name: &str) -> String {
    match mode {
        "init_path1" => {
            format!("First sync started for {mapping_name}: copying from this Mac to Google Drive.")
        }
        "init_path2" => {
            format!("First sync started for {mapping_name}: copying from Google Drive to this Mac.")
        }
        "filter_move" => {
            format!("Moving newly excluded items out of Google Drive for {mapping_name}.")
        }
        "archive_rebaseline" => format!("Checking the synced archive for {mapping_name}."),
        _ => format!("Sync started for {mapping_name}."),
    }
}

fn activity_mapping_name(state: &WorkerState, id: &MappingId) -> String {
    state
        .mgr
        .as_ref()
        .and_then(|mgr| {
            mgr.snapshot()
                .mappings
                .iter()
                .find(|mapping| &mapping.id == id)
                .map(|mapping| mapping.display_name.clone())
        })
        .unwrap_or_else(|| "this mapping".to_owned())
}

fn activity_cause(cause: &str, mapping_id: &MappingId, name: &str) -> String {
    cause
        .replace(&format!("`{mapping_id}`"), name)
        .replace('`', "")
}

fn run_failure_reason(outcome: &str) -> &'static str {
    match outcome {
        "auth_failure" | "authentication_failure" => "sign-in is required",
        "volume_mismatch" => "the local drive is unavailable",
        "access_check_failed" | "endpoint_mismatch" => "the sync folders could not be verified",
        "preflight_failed" => "the folders did not pass the checks",
        "retryable" => "a temporary problem interrupted the sync",
        "network_lost" => "the network connection was lost",
        "invalid_config" => "the sync settings need review",
        "corrupt_state" => "the sync history needs review",
        "continuation_failed" => "FolderSync could not resume the stopped sync",
        "launch_error" => "FolderSync could not start the sync",
        "deletion_guard_aborted" => "the deletion limit was reached",
        "interrupted" | "force_stopped" => "the sync was interrupted",
        "incomplete_diagnosis" => "the available log did not establish a cause",
        "critical_error" => "a sync error prevented FolderSync from safely continuing",
        _ => "FolderSync could not determine the cause",
    }
}

fn activity_run_finish_message(
    mapping_name: &str,
    outcome: &str,
    files_transferred: Option<u64>,
) -> String {
    if outcome == "engine_check_failed" {
        return format!(
            "{mapping_name} · The sync engine changed. Sync did not start. No recovery is needed."
        );
    }
    if outcome == "stopped" {
        return format!("{mapping_name} · {STOPPED_RUN_MESSAGE}");
    }
    if outcome == "drive_upload_limit" {
        return format!("{mapping_name} · {DRIVE_UPLOAD_LIMIT_MESSAGE}");
    }
    let result = match outcome {
        "success" => match files_transferred {
            Some(0) => "no files transferred".to_owned(),
            Some(1) => "1 file transferred".to_owned(),
            Some(count) => format!("{count} files transferred"),
            None => "completed".to_owned(),
        },
        "success_with_conflicts" => "completed with conflicts".to_owned(),
        "first_sync_stopped" | "interrupted" | "force_stopped" | "canceled_before_spawn" => {
            "stopped".to_owned()
        }
        "deletion_guard_aborted" => "stopped by the deletion limit".to_owned(),
        _ => format!("failed: {}", run_failure_reason(outcome)),
    };
    format!("Sync finished for {mapping_name} · {result}.")
}

#[cfg(test)]
#[test]
fn activity_start_messages_use_plain_run_modes_and_mapping_names() {
    for (mode, expected) in [
        ("normal", "Sync started for Chairs."),
        (
            "init_path1",
            "First sync started for Chairs: copying from this Mac to Google Drive.",
        ),
        (
            "init_path2",
            "First sync started for Chairs: copying from Google Drive to this Mac.",
        ),
        (
            "filter_move",
            "Moving newly excluded items out of Google Drive for Chairs.",
        ),
    ] {
        assert_eq!(activity_run_start_message(mode, "Chairs"), expected);
    }
    use sync_manager::snapshot::ChangeCause;
    assert_eq!(
        activity_change_start_message("Chairs", ChangeCause::Local),
        "Chairs changed on this Mac — sync started"
    );
    assert_eq!(
        activity_change_start_message("Chairs", ChangeCause::Drive),
        "Chairs changed in Google Drive — sync started"
    );
}

#[cfg(test)]
#[test]
fn activity_finish_messages_show_transfer_counts_and_plain_outcomes() {
    for (outcome, transfers, expected) in [
        ("success", Some(0), "no files transferred"),
        ("success", Some(1), "1 file transferred"),
        ("success", Some(2), "2 files transferred"),
        (
            "success_with_conflicts",
            Some(2),
            "completed with conflicts",
        ),
        ("first_sync_stopped", None, "stopped"),
        (
            "deletion_guard_aborted",
            None,
            "stopped by the deletion limit",
        ),
        ("auth_failure", None, "failed: sign-in is required"),
        (
            "network_lost",
            None,
            "failed: the network connection was lost",
        ),
        (
            "continuation_failed",
            None,
            "failed: FolderSync could not resume the stopped sync",
        ),
        (
            "unexpected_code",
            None,
            "failed: FolderSync could not determine the cause",
        ),
    ] {
        assert_eq!(
            activity_run_finish_message("Chairs", outcome, transfers),
            format!("Sync finished for Chairs · {expected}.")
        );
    }
}

#[cfg(test)]
#[test]
fn stopped_runs_have_neutral_history_and_resumable_activity_copy() {
    assert_eq!(
        activity_run_finish_message("Research", "stopped", None),
        "Research · Stopped. Nothing was lost — the next sync picks up where this one stopped."
    );
    assert_eq!(
        run_result_display(Some("stopped"), "stopped"),
        ("Stopped", Tone::Neutral, IconKind::Stop)
    );
}

/// Handles one manager event and returns `true` iff a UI snapshot rebuild is needed.
/// `RunOutputLine` appends to `raw_log` WITHOUT triggering a full snapshot rebuild (HIGH #14).
fn handle_manager_event(state: &mut WorkerState, ev: ManagerEvent) -> bool {
    match ev {
        ManagerEvent::SnapshotUpdated { .. } => false,
        ManagerEvent::MappingAdded { mapping_id, .. } => {
            state.recent_runs_dirty = true;
            let name = activity_mapping_name(state, &mapping_id);
            push_ui_event(
                state,
                format!("Added mapping {name}."),
                Some(("Open".to_owned(), ScreenRoute::MappingDetail(mapping_id))),
            );
            true
        }
        ManagerEvent::RunStarted {
            mapping_id,
            run_id,
            mode,
            change_cause,
            ..
        } => {
            state.raw_log.clear();
            state.recent_runs_dirty = true;
            let now = Instant::now();
            if !state
                .live_progress
                .as_ref()
                .is_some_and(|p| p.run_id == run_id)
            {
                state.live_progress = Some(LiveRunProgress::new(
                    mapping_id.clone(),
                    run_id.clone(),
                    now,
                ));
            }
            if state.wizard.first_sync_mapping_id.as_ref() == Some(&mapping_id)
                && state.wizard.filter_migration_progress.is_none()
            {
                state.wizard.first_sync_preflight_done = true;
                state.wizard.first_sync_markers_ready = true;
                state.wizard.first_sync_error = None;
                state.wizard.first_sync_error_run_id = None;
            }
            let name = activity_mapping_name(state, &mapping_id);
            push_ui_event(
                state,
                change_cause.map_or_else(
                    || activity_run_start_message(&mode, &name),
                    |cause| activity_change_start_message(&name, cause),
                ),
                Some((
                    "Run details".to_owned(),
                    ScreenRoute::RunInspection { mapping_id, run_id },
                )),
            );
            true
        }
        ManagerEvent::RunProgress {
            mapping_id,
            run_id,
            bytes_transferred,
            files_transferred,
            expected_bytes,
            expected_files,
            bytes_already_present,
            files_already_present,
            first_sync_total_files,
            ..
        } => {
            let now = Instant::now();
            if !state
                .live_progress
                .as_ref()
                .is_some_and(|p| p.run_id == run_id)
            {
                state.live_progress = Some(LiveRunProgress::new(mapping_id.clone(), run_id, now));
            }
            if let Some(progress) = state.live_progress.as_mut() {
                progress.record(
                    now,
                    bytes_transferred,
                    files_transferred,
                    expected_bytes,
                    first_sync_total_files.or(expected_files),
                    (bytes_already_present, files_already_present),
                );
            }
            if state.wizard.first_sync_mapping_id.as_ref() == Some(&mapping_id)
                && let Some(started) = state.first_sync_started_at
            {
                state.wizard.first_sync_elapsed_secs = started.elapsed().as_secs();
            }
            true
        }
        ManagerEvent::RunOutputLine { line, .. } => {
            state.raw_log.push(line);
            if state.raw_log.len() > DEFAULT_RUN_LOG_MAX_LINES {
                let excess = state.raw_log.len() - DEFAULT_RUN_LOG_MAX_LINES;
                state.raw_log.drain(0..excess);
            }
            // Do NOT trigger a full snapshot rebuild or DB query on every log line (HIGH #14).
            false
        }
        ManagerEvent::RunFinished {
            mapping_id,
            run_id,
            outcome,
            ..
        } => {
            if is_sign_in_run(&outcome) {
                state.raw_log = sign_in_log_lines(None, state.raw_log.iter().map(String::as_str));
            }
            state.recent_runs_dirty = true;
            if state
                .live_progress
                .as_ref()
                .is_some_and(|p| p.run_id == run_id)
            {
                state.live_progress = None;
            }
            let sign_in_run = state
                .mgr
                .as_ref()
                .filter(|_| is_sign_in_run(&outcome))
                .and_then(|mgr| mgr.get_run(&run_id).ok().flatten());
            if state.wizard.first_sync_mapping_id.as_ref() == Some(&mapping_id) {
                if let Some(started) = state.first_sync_started_at {
                    state.wizard.first_sync_elapsed_secs = started.elapsed().as_secs();
                }
                if state.wizard.filter_migration_progress.is_some() {
                    if !matches!(outcome.as_str(), "success" | "success_with_conflicts") {
                        state.wizard.first_sync_error_run_id = Some(run_id.clone());
                    }
                } else if matches!(outcome.as_str(), "success" | "success_with_conflicts") {
                    // The adoption worker still has to verify the baseline and commit Ready.
                    if state.wizard.review_scenario != ReviewScenario::BothPopulated {
                        state.wizard.first_sync_completed = true;
                    }
                    state.wizard.first_sync_stopping = false;
                } else if matches!(
                    outcome.as_str(),
                    "stopped"
                        | "first_sync_stopped"
                        | "canceled_before_spawn"
                        | "engine_check_failed"
                        | "drive_upload_limit"
                        | "retryable"
                        | "network_lost"
                ) {
                    state.wizard.first_sync_stopping = false;
                } else if outcome != "preflight_failed" {
                    // Surface terminal engine failures in the wizard (HIGH #4).
                    state.wizard.first_sync_completed = false;
                    state.wizard.first_sync_stopping = false;
                    state.wizard.first_sync_error = sign_in_run
                        .as_ref()
                        .map(|run| format!("{}\n{}", run_outcome_sentence(run), run_next_step(run)))
                        .or_else(|| {
                            let reason = run_failure_reason(&outcome);
                            Some(format!("First sync stopped because {reason}."))
                        });
                    state.wizard.first_sync_error_run_id = Some(run_id.clone());
                }
            }
            if state
                .inspected_run
                .as_ref()
                .is_some_and(|run| run.run_id == run_id)
            {
                load_inspected_run(state, &mapping_id, &run_id);
            }
            let name = activity_mapping_name(state, &mapping_id);
            let files_transferred = if outcome == "success" {
                match state.mgr.as_ref().map(|mgr| mgr.get_run(&run_id)) {
                    Some(Ok(Some(run))) => Some(run.files_transferred),
                    Some(Err(error)) => {
                        state.action_error = Some(manager_error_text(error));
                        None
                    }
                    _ => None,
                }
            } else {
                None
            };
            push_ui_event(
                state,
                sign_in_run.as_ref().map_or_else(
                    || activity_run_finish_message(&name, &outcome, files_transferred),
                    |run| format!("{name} · {}", run_outcome_sentence(run)),
                ),
                Some((
                    "Run details".to_owned(),
                    ScreenRoute::RunInspection { mapping_id, run_id },
                )),
            );
            true
        }
        ManagerEvent::RunSkipped { .. } => false,
        ManagerEvent::NameRenamesRecorded { mapping_id, .. } => {
            state.name_rename_history.remove(&mapping_id);
            true
        }
        ManagerEvent::ArchiveStarted {
            mapping_id, folder, ..
        } => {
            let name = activity_mapping_name(state, &mapping_id);
            push_ui_event(
                state,
                format!("Preparing to archive {folder} in {name}."),
                Some(("Open".into(), ScreenRoute::MappingDetail(mapping_id))),
            );
            true
        }
        ManagerEvent::ArchiveStopped { mapping_id, .. } => {
            state.recent_runs_dirty = true;
            let name = activity_mapping_name(state, &mapping_id);
            push_ui_event(
                state,
                format!("Archive stopped for {name}. FolderSync will continue at the next sync."),
                Some(("Open".into(), ScreenRoute::MappingDetail(mapping_id))),
            );
            true
        }
        ManagerEvent::ArchiveCompleted {
            mapping_id,
            folder,
            files,
            ..
        } => {
            state.recent_runs_dirty = true;
            if let Some(view) = &mut state.archive_suggestions
                && view.mapping_id == mapping_id
            {
                view.eligible.retain(|item| item.name != folder);
                view.suggestions
                    .retain(|item| item.candidate.name != folder);
            }
            let count = crate::contract::format_count(files);
            let unit = if files == 1 { "file" } else { "files" };
            push_ui_event(
                state,
                format!(
                    "Archived {folder} as {folder}.zip — {count} {unit} moved to Archived Originals"
                ),
                Some(("Open".into(), ScreenRoute::MappingDetail(mapping_id))),
            );
            true
        }
        ManagerEvent::RecoveryOpened {
            mapping_id,
            cause,
            reason_kind,
            ..
        } => {
            state.recent_runs_dirty = true;
            if reason_kind == "archive_later" {
                let name = activity_mapping_name(state, &mapping_id);
                push_ui_event(
                    state,
                    format!("Archive needs review for {name}. {cause}"),
                    Some(("Open".into(), ScreenRoute::MappingDetail(mapping_id))),
                );
                return true;
            }
            if state.wizard.first_sync_mapping_id.as_ref() == Some(&mapping_id)
                && state.wizard.filter_migration_progress.is_none()
                && !state.wizard.first_sync_stopping
                && state.wizard.first_sync_error.is_none()
            {
                state.wizard.first_sync_error = Some(cause.clone());
            }
            let name = activity_mapping_name(state, &mapping_id);
            let cause = activity_cause(&cause, &mapping_id, &name);
            push_ui_event(
                state,
                format!("Recovery needed for {name}. {cause}"),
                Some((
                    "Start recovery…".to_owned(),
                    ScreenRoute::Recovery(mapping_id),
                )),
            );
            true
        }
        ManagerEvent::PreflightFailed {
            mapping_id,
            cause,
            next_step,
            ..
        } => {
            let full = format!("{cause} {next_step}");
            if state.wizard.first_sync_mapping_id.as_ref() == Some(&mapping_id) {
                state.wizard.first_sync_completed = false;
                state.wizard.first_sync_error = Some(full.clone());
                state.wizard.first_sync_stopping = false;
            }
            state.action_error = Some(full);
            let name = activity_mapping_name(state, &mapping_id);
            let cause = activity_cause(&cause, &mapping_id, &name);
            push_ui_event(
                state,
                format!("Sync could not continue for {name}. {cause}"),
                None,
            );
            true
        }
        ManagerEvent::ShutdownTimedOut { mapping_id, .. } => {
            state.recent_runs_dirty = true;
            let name = activity_mapping_name(state, &mapping_id);
            push_ui_event(
                state,
                format!("FolderSync will check whether {name} finished stopping when it reopens."),
                None,
            );
            true
        }
    }
}

fn dispatch_system_action(
    state: &mut WorkerState,
    request: SystemActionRequest,
) -> Option<(u64, SystemActionRequest)> {
    if let Some(sys) = state.system_actions.clone() {
        let outcome = match request {
            SystemActionRequest::RevealPath(ref path) => {
                SystemActionOutcome::RevealPath(sys.reveal_path(path))
            }
            SystemActionRequest::OpenDriveAuthorization(ref url) => {
                SystemActionOutcome::OpenUrl(if is_drive_authorization_url(url.expose()) {
                    sys.open_drive_authorization(url.expose())
                } else {
                    Err("Could not open the Google Drive sign-in page.".to_owned())
                })
            }
            SystemActionRequest::OpenUrl(ref url) => {
                SystemActionOutcome::OpenUrl(sys.open_url(url))
            }
            SystemActionRequest::SetLaunchAtLogin(enabled) => {
                SystemActionOutcome::SetLaunchAtLogin(sys.set_launch_at_login(enabled))
            }
            SystemActionRequest::NotificationPermission { request } => {
                SystemActionOutcome::NotificationPermission {
                    permission: sys.notification_permission(request),
                    requested: request,
                }
            }
            SystemActionRequest::Notify {
                ref id,
                ref title,
                ref body,
            } => SystemActionOutcome::Notify(sys.notify(id, title, body)),
        };
        apply_system_action_outcome(state, outcome);
        None
    } else {
        let req_id = state.next_sys_action_id;
        state.next_sys_action_id += 1;
        Some((req_id, request))
    }
}

fn apply_system_action_outcome(state: &mut WorkerState, outcome: SystemActionOutcome) {
    match outcome {
        SystemActionOutcome::RevealPath(Ok(())) | SystemActionOutcome::OpenUrl(Ok(())) => {}
        SystemActionOutcome::RevealPath(Err(err)) | SystemActionOutcome::OpenUrl(Err(err)) => {
            state.action_error = Some(err);
        }
        SystemActionOutcome::SetLaunchAtLogin(Ok(LaunchAtLoginOutcome::Enabled)) => {
            state.preferences.open_at_login = true;
            state.preferences.open_at_login_pending = false;
        }
        SystemActionOutcome::SetLaunchAtLogin(Ok(LaunchAtLoginOutcome::PendingApproval)) => {
            state.preferences.open_at_login = true;
            state.preferences.open_at_login_pending = true;
        }
        SystemActionOutcome::SetLaunchAtLogin(Ok(LaunchAtLoginOutcome::Disabled)) => {
            state.preferences.open_at_login = false;
            state.preferences.open_at_login_pending = false;
        }
        SystemActionOutcome::SetLaunchAtLogin(Ok(LaunchAtLoginOutcome::Unavailable)) => {
            state.preferences.open_at_login = false;
            state.preferences.open_at_login_pending = false;
            state.status_notice =
                Some("Open at login is available only in the packaged FolderSync app.".to_owned());
        }
        SystemActionOutcome::SetLaunchAtLogin(Err(err)) => {
            state.action_error = Some(err);
        }
        SystemActionOutcome::NotificationPermission {
            permission,
            requested,
        } => {
            state.preferences.notifications_enabled = permission == NotificationPermission::Granted;
            if requested {
                state.action_error = match permission {
                    NotificationPermission::Denied => Some(
                        "Enable FolderSync notifications in System Settings → Notifications."
                            .to_owned(),
                    ),
                    NotificationPermission::Unavailable => Some(
                        "Notifications are available in the packaged FolderSync app.".to_owned(),
                    ),
                    _ => None,
                };
            }
        }
        SystemActionOutcome::Notify(Ok(_)) => {}
        SystemActionOutcome::Notify(Err(err)) => {
            state.action_error = Some(err);
        }
    }
}

fn handle_ui_command(
    state: &mut WorkerState,
    cmd: UiCommand,
) -> (Option<ScreenRoute>, Option<(u64, SystemActionRequest)>) {
    if state
        .wizard
        .transition_check
        .as_ref()
        .is_some_and(|check| check.creating_folder)
        && cmd.conflicts_with_folder_creation()
    {
        return (None, None);
    }
    if !matches!(
        cmd,
        UiCommand::WizardLeave
            | UiCommand::DismissRecoveryChangeError(_)
            | UiCommand::RefreshArchivedOriginals(_)
            | UiCommand::CheckArchiveSuggestions { .. }
            | UiCommand::CancelArchiveSuggestionCheck(_)
            | UiCommand::DismissArchiveSuggestion { .. }
            | UiCommand::ReviewArchive { .. }
            | UiCommand::CancelArchiveReview(_)
    ) {
        state.status_notice = None;
        state.action_error = None;
        state.sign_in_error = None;
    }

    match cmd {
        UiCommand::DismissError => {
            state.action_error = None;
            state.scheduling_error = None;
            (None, None)
        }
        UiCommand::PollFinderActions => (None, None),
        UiCommand::SyncNow(id) => {
            if let Some(mgr) = &state.mgr {
                record_mgr_result(state, mgr.run_now(id));
            }
            (None, None)
        }
        UiCommand::SyncReadyMappings => {
            if let Some(mgr) = &state.mgr {
                record_mgr_result(state, mgr.sync_ready_mappings());
            }
            (None, None)
        }
        UiCommand::ChangeLocalRecoveryFolder { mapping_id, path } => {
            if let Some(mgr) = &state.mgr {
                state.recovery_change_error = mgr
                    .change_local_recovery_root(&mapping_id, Path::new(&path))
                    .err()
                    .map(|error| (mapping_id, manager_error_text(error)));
            }
            (None, None)
        }
        UiCommand::DismissRecoveryChangeError(id) => {
            state.recovery_change_error = state
                .recovery_change_error
                .take()
                .filter(|(mapping_id, _)| *mapping_id != id);
            (None, None)
        }
        UiCommand::RefreshArchivedOriginals(id) => {
            if let Some(mgr) = &state.mgr {
                record_mgr_result(state, mgr.refresh_archived_originals(&id));
            }
            (None, None)
        }
        UiCommand::CheckArchiveSuggestions {
            mapping_id,
            refresh,
        } => {
            if let Some((control, _)) = &state.archive_suggestion_worker {
                control.cancel();
            }
            state.archive_suggestion_request = Some(ArchiveDetailRequest::List {
                mapping_id: mapping_id.clone(),
                refresh,
            });
            state.archive_review = None;
            state.archive_suggestions = Some(ArchiveSuggestions {
                mapping_id,
                checking: true,
                suggestions: Vec::new(),
                message: None,
                eligible: Vec::new(),
                reviewing: None,
                review: None,
            });
            (None, None)
        }
        UiCommand::CancelArchiveSuggestionCheck(id) => {
            if state
                .archive_suggestions
                .as_ref()
                .is_some_and(|view| view.mapping_id == id)
            {
                if let Some((control, _)) = &state.archive_suggestion_worker {
                    control.cancel();
                }
                state.archive_suggestion_request = None;
                state.archive_suggestions = None;
                state.archive_review = None;
            }
            (None, None)
        }
        UiCommand::DismissArchiveSuggestion {
            mapping_id,
            folder,
            fingerprint,
        } => {
            if let (Some(mgr), Some(view)) = (&state.mgr, &mut state.archive_suggestions)
                && view.mapping_id == mapping_id
                && !view.checking
            {
                view.message = mgr
                    .dismiss_archive_suggestion(&mapping_id, &folder, &fingerprint)
                    .err()
                    .map(|error| error.cause());
                if view.message.is_none() {
                    view.suggestions
                        .retain(|item| item.candidate.name != folder);
                }
            }
            (None, None)
        }
        UiCommand::ReviewArchive {
            mapping_id,
            folder,
            originals,
        } => {
            if let Some(view) = state
                .archive_suggestions
                .as_mut()
                .filter(|view| view.mapping_id == mapping_id)
            {
                if let Some((control, _)) = &state.archive_suggestion_worker {
                    control.cancel();
                }
                view.checking = true;
                view.message = None;
                view.review = None;
                state.archive_review = None;
                view.reviewing = Some(folder.clone());
                state.archive_suggestion_request = Some(ArchiveDetailRequest::Review {
                    mapping_id,
                    folder,
                    originals: originals.map(PathBuf::from),
                });
            }
            (None, None)
        }
        UiCommand::CancelArchiveReview(id) => {
            if let Some(view) = state
                .archive_suggestions
                .as_mut()
                .filter(|view| view.mapping_id == id)
                && view.reviewing.is_some()
            {
                if let Some((control, _)) = &state.archive_suggestion_worker {
                    control.cancel();
                }
                state.archive_suggestion_request = None;
                view.checking = false;
                view.reviewing = None;
                view.review = None;
                state.archive_review = None;
                view.message = None;
            }
            (None, None)
        }
        UiCommand::StartArchive(id) => {
            if let (Some(mgr), Some(view)) = (&state.mgr, &mut state.archive_suggestions)
                && view.mapping_id == id
                && !view.checking
                && let Some(review) = state.archive_review.take()
            {
                if let Err(error) = mgr.archive_later(review.clone()) {
                    view.message = Some(error.cause());
                    state.archive_review = Some(review);
                } else {
                    view.reviewing = None;
                    view.review = None;
                }
            }
            (None, None)
        }
        UiCommand::ResolveArchive {
            mapping_id,
            restore,
        } => {
            if let Some(mgr) = &state.mgr {
                let result = if restore {
                    mgr.restore_archive_later(&mapping_id)
                } else {
                    mgr.finish_archive_later(&mapping_id)
                };
                record_mgr_result(state, result);
            }
            (None, None)
        }
        UiCommand::PauseMapping(id) => {
            if let Some(mgr) = &state.mgr {
                record_mgr_result(state, mgr.pause(id));
            }
            (None, None)
        }
        UiCommand::ResumeMapping(id) => {
            if let Some(mgr) = &state.mgr {
                record_mgr_result(state, mgr.resume(id));
            }
            (None, None)
        }
        UiCommand::ResumeFirstSync(id) => {
            let Some(mgr) = &state.mgr else {
                return (None, None);
            };
            let adoption = mgr.adoption_pending(&id).unwrap_or(false);
            let result = if adoption {
                mgr.resume_adoption(id.clone())
            } else {
                mgr.resume_first_sync(id.clone())
            };
            match result {
                Ok(acceptance) => {
                    if let Some(mapping) = acceptance.snapshot.mappings.iter().find(|m| m.id == id)
                    {
                        let direction = mapping
                            .last_run_id
                            .as_ref()
                            .and_then(|rid| mgr.get_run(rid).ok().flatten())
                            .map(|run| run.mode);
                        state.wizard = default_real_wizard();
                        state.wizard.editing_mapping_id = Some(id.clone());
                        state.wizard.selected_account = mapping.account_id.clone();
                        state.wizard.selected_folder = mapping.display_name.clone();
                        state.wizard.volume_name = mapping.volume_name.clone();
                        state.wizard.review_scenario = match direction.as_deref() {
                            _ if adoption => ReviewScenario::BothPopulated,
                            Some("init_path2") => ReviewScenario::CloudToLocal,
                            _ => ReviewScenario::LocalToCloud,
                        };
                        begin_first_sync(state, id);
                        state.wizard.adoption_pending = adoption;
                    }
                    return (Some(ScreenRoute::AddMapping), None);
                }
                Err(err) => {
                    state.action_error = Some(format!("{} {}", err.cause(), err.next_step()))
                }
            }
            (None, None)
        }
        UiCommand::StopRun(id) => {
            if state.wizard.step == WizardStep::FirstSync
                && state.wizard.first_sync_mapping_id.as_ref() == Some(&id)
                && !state.wizard.first_sync_completed
                && state.wizard.first_sync_error.is_none()
            {
                return handle_ui_command(state, UiCommand::WizardStopFirstSync);
            }
            if let Some(mgr) = &state.mgr {
                record_mgr_result(state, mgr.stop_run(id));
            }
            (None, None)
        }
        UiCommand::ForceStopRun(id) => {
            if let Some(mgr) = &state.mgr {
                record_mgr_result(state, mgr.force_stop(id));
            }
            (None, None)
        }
        UiCommand::SetSchedulingPaused(paused) => {
            let action = if paused { "pause" } else { "resume" };
            state.scheduling_error = match &state.mgr {
                Some(mgr) => mgr.set_scheduling_paused(paused).err().map(|err| {
                    eprintln!("Could not {action} scheduling: {err}");
                    format!("Couldn't {action} scheduling. Try again.")
                }),
                None => Some(format!(
                    "Couldn't {action} scheduling. Reopen FolderSync and try again."
                )),
            };
            (None, None)
        }
        UiCommand::MarkConflictsReviewed(id) => {
            if let Some(mgr) = &state.mgr {
                record_mgr_result(state, mgr.acknowledge_conflicts(id));
            }
            (None, None)
        }
        UiCommand::CheckAgain(id) => {
            if let Some(mgr) = &state.mgr {
                record_mgr_result(state, mgr.check_again(id));
            }
            (None, None)
        }
        UiCommand::InspectRecovery(id) => {
            load_recovery_checklist(state, &id);
            (None, None)
        }
        UiCommand::InspectRun { mapping_id, run_id } => {
            load_inspected_run(state, &mapping_id, &run_id);
            (None, None)
        }
        UiCommand::CopyRecoveryCopyToInspection {
            run_id,
            is_remote,
            relative_path,
            dest_dir,
        } => {
            let side = if is_remote {
                RecoveryCopySide::Remote
            } else {
                RecoveryCopySide::Local
            };
            if let Some(mgr) = &state.mgr {
                match mgr.copy_recovery_file_to_inspection(
                    &run_id,
                    side,
                    &relative_path,
                    Path::new(&dest_dir),
                ) {
                    Ok(copied_path) => {
                        let note = format!(
                            "Copied {relative_path} to {} for inspection. Review it there before moving it into a synced folder yourself.",
                            copied_path.display()
                        );
                        if let Some(insp) = &mut state.inspected_run
                            && insp.run_id == run_id
                        {
                            insp.copy_notice = Some(note.clone());
                        }
                        state.status_notice = Some(note.clone());
                        push_ui_event(state, note, None);
                    }
                    Err(err) => {
                        state.action_error = Some(format!("{} {}", err.cause(), err.next_step()));
                    }
                }
            }
            (None, None)
        }
        UiCommand::CompleteRecovery {
            mapping_id,
            resume_and_run,
        } => {
            if let Some(mgr) = &state.mgr {
                match mgr.complete_recovery(mapping_id.clone(), resume_and_run) {
                    Ok(_) => {
                        state.recovery_checklist = None;
                        state.recent_runs_dirty = true;
                        return (Some(ScreenRoute::Overview), None);
                    }
                    Err(err) => {
                        state.action_error = Some(format!("{} {}", err.cause(), err.next_step()));
                    }
                }
            }
            (None, None)
        }
        UiCommand::ResolveFilterMigration {
            mapping_id,
            restore,
        } => {
            if let Some(mgr) = &state.mgr {
                let snapshot = mgr.snapshot();
                let Some(mapping) = snapshot.mappings.iter().find(|m| m.id == mapping_id) else {
                    state.action_error = Some("The held mapping could not be found.".to_owned());
                    return (None, None);
                };
                let Some(previous_generation) = mapping.active_generation_id.clone() else {
                    state.action_error = Some("The previous sync setup is unavailable.".to_owned());
                    return (None, None);
                };
                let result = if restore {
                    mgr.restore_filter_change(mapping_id.clone())
                } else {
                    mgr.finish_filter_change(mapping_id.clone())
                };
                match result {
                    Ok(accepted) => {
                        state.recovery_checklist = None;
                        reset_wizard_inventory(state);
                        state.wizard = default_real_wizard();
                        state.wizard.changing_subfolders = true;
                        state.wizard.selected_folder = mapping.display_name.clone();
                        begin_filter_migration(
                            state,
                            mapping_id,
                            FilterMigrationWatch {
                                previous_generation,
                                accepted_sequence: accepted.snapshot.sequence,
                            },
                            FilterMigrationProgress {
                                phase: if restore {
                                    FilterMigrationPhase::Restoring
                                } else {
                                    FilterMigrationPhase::Checking
                                },
                                moves_drive_files: true,
                                restoring: restore,
                            },
                        );
                        return (Some(ScreenRoute::AddMapping), None);
                    }
                    Err(err) => {
                        state.action_error = Some(format!("{} {}", err.cause(), err.next_step()));
                    }
                }
            }
            (None, None)
        }
        UiCommand::RemoveMapping(id) | UiCommand::DiscardDraft(id) => {
            if let Some(mgr) = &state.mgr {
                match mgr.remove_mapping(id) {
                    Ok(_) => state.recent_runs_dirty = true,
                    Err(err) => {
                        state.action_error = Some(format!("{} {}", err.cause(), err.next_step()));
                    }
                }
            }
            (None, None)
        }
        UiCommand::ResumeDraft(id) => {
            if load_mapping_into_wizard(state, &id, WizardStep::Location) {
                return (Some(ScreenRoute::AddMapping), None);
            }
            (None, None)
        }
        UiCommand::FinishSetup(id) => {
            if state
                .mgr
                .as_ref()
                .is_some_and(|mgr| mgr.adoption_pending(&id).unwrap_or(false))
            {
                return handle_ui_command(state, UiCommand::ResumeFirstSync(id));
            }
            if load_mapping_into_wizard(state, &id, WizardStep::Review) {
                return (Some(ScreenRoute::AddMapping), None);
            }
            (None, None)
        }
        UiCommand::ChangeSubfolders(id) => {
            let ready = state.mgr.as_ref().is_some_and(|mgr| {
                mgr.snapshot().mappings.iter().any(|m| {
                    m.id == id
                        && m.active_generation_id.is_some()
                        && m.readiness == Readiness::Ready
                        && matches!(m.execution, Execution::Idle | Execution::Queued)
                })
            });
            if ready && load_mapping_into_wizard(state, &id, WizardStep::Subfolders) {
                (Some(ScreenRoute::AddMapping), None)
            } else {
                state.action_error = Some(
                    "Wait for this mapping to be ready before changing its subfolders.".to_owned(),
                );
                (None, None)
            }
        }
        UiCommand::PreviewFilterChange => {
            if state.wizard.changing_subfolders
                && state.wizard.step == WizardStep::Subfolders
                && state.wizard.editing_mapping_id.is_some()
                && state.mgr.is_some()
            {
                invalidate_wizard_confirmation(&mut state.wizard);
                state.wizard.step = WizardStep::Review;
                request_wizard_check(
                    state,
                    WizardCheckKind::FilterPreview,
                    WizardStep::Subfolders,
                    "Checking the new subfolder selection…",
                );
            }
            (None, None)
        }
        UiCommand::ApplyFilterChange => {
            if state.wizard.changing_subfolders
                && state.wizard.step == WizardStep::Review
                && state.wizard.no_other_sync_confirmed
                && state
                    .wizard
                    .filter_review
                    .as_ref()
                    .is_some_and(FilterReview::can_apply)
                && let Some(mgr) = &state.mgr
                && let Some(preview) = state.filter_preview.take()
            {
                let id = preview.mapping_id().clone();
                let previous_generation = preview.previous_generation_id().clone();
                let narrowing = preview.is_narrowing();
                let moves_drive_files = preview.cloud_move_counts().is_some();
                let preflight = preview.preflight();
                let local = preflight.local_inventory.as_ref().ok();
                let remote = preflight.remote_inventory.as_ref().ok();
                state.wizard.review_scenario = match (remote, local) {
                    (Some(r), _) if r.classification == SideClassification::HasData => {
                        ReviewScenario::CloudToLocal
                    }
                    (_, Some(l)) if l.classification == SideClassification::HasData => {
                        ReviewScenario::LocalToCloud
                    }
                    _ => ReviewScenario::BothEmpty,
                };
                match mgr.apply_filter_change(preview) {
                    Ok(accepted) if narrowing => begin_filter_migration(
                        state,
                        id,
                        FilterMigrationWatch {
                            previous_generation,
                            accepted_sequence: accepted.snapshot.sequence,
                        },
                        FilterMigrationProgress {
                            phase: FilterMigrationPhase::CatchUp,
                            moves_drive_files,
                            restoring: false,
                        },
                    ),
                    Ok(_) => begin_first_sync(state, id),
                    Err(err) => {
                        invalidate_wizard_confirmation(&mut state.wizard);
                        state.wizard.step = WizardStep::Subfolders;
                        state.action_error = Some(format!("{} {}", err.cause(), err.next_step()));
                    }
                }
            }
            (None, None)
        }
        UiCommand::AddSuggestedExclusions => {
            if state.wizard.changing_subfolders
                && state.wizard.step == WizardStep::Subfolders
                && state.wizard.add_suggested_exclusions()
            {
                wizard_exclusions_changed(state);
            }
            (None, None)
        }
        UiCommand::SetScheduleInterval {
            mapping_id,
            minutes,
        } => {
            if let Some(mgr) = &state.mgr {
                record_mgr_result(
                    state,
                    mgr.set_schedule_interval(mapping_id, u64::from(minutes) * 60),
                );
            }
            (None, None)
        }
        UiCommand::ConnectDemoAccount(_) => (None, None),
        UiCommand::CancelReconnect => {
            if let Some(canceller) = state.authorization_canceller.take() {
                state.authorization_url = None;
                canceller.cancel();
            }
            (None, None)
        }
        UiCommand::ConnectDrive {
            account_id,
            display_name,
            root_folder_id,
            client_id,
            client_secret,
        } => {
            start_account_operation(
                state,
                AccountOperation::Authorize(DriveAuthorization::Connect(AddDriveAccountRequest {
                    remote_name: account_id.to_string(),
                    id: account_id,
                    display_name,
                    root_folder_id,
                    client_id,
                    client_secret,
                    scope: "drive".to_owned(),
                    run_oauth_flow: true,
                })),
            );
            (None, None)
        }
        UiCommand::ImportDrive {
            account_id,
            display_name,
            source_config_path,
            source_remote_name,
            root_folder_id,
        } => {
            start_account_operation(
                state,
                AccountOperation::Import(ImportAccountRequest {
                    id: account_id,
                    display_name,
                    target_remote_name: source_remote_name.clone(),
                    source_remote_name,
                    source_config_path,
                    root_folder_id,
                    allow_global_default_source: false,
                }),
            );
            (None, None)
        }
        UiCommand::ReopenDriveAuthorization => {
            let req = state.authorization_url.clone().and_then(|url| {
                dispatch_system_action(state, SystemActionRequest::OpenDriveAuthorization(url))
            });
            (None, req)
        }
        UiCommand::AddLocalFixtureAccount {
            id,
            display_name,
            parent_dir,
        } => {
            if state.account_worker.is_some() {
                state.action_error = Some("Wait for the account operation to finish.".to_owned());
                return (None, None);
            }
            if let Some(mgr) = &state.mgr {
                let acct_id = AccountId::new(id.trim());
                let trimmed_parent = parent_dir.trim();
                let parent_opt = (!trimmed_parent.is_empty()).then(|| Path::new(trimmed_parent));
                match mgr.register_local_fixture_account_with_root(
                    acct_id.clone(),
                    display_name,
                    parent_opt,
                ) {
                    Ok(rec) => {
                        let stored_parent = PathBuf::from(&rec.remote_root_folder_id);
                        if stored_parent.is_absolute() && stored_parent.is_dir() {
                            state
                                .local_account_parents
                                .insert(acct_id.clone(), stored_parent);
                        }
                        if state.wizard.selected_account != acct_id {
                            reset_wizard_inventory(state);
                        }
                        state.wizard.selected_account = acct_id;
                        refresh_real_catalog(state);
                    }
                    Err(err) => {
                        state.action_error = Some(format!("{} {}", err.cause(), err.next_step()));
                    }
                }
            }
            (None, None)
        }
        UiCommand::ReconnectAccount(id) => {
            start_account_operation(
                state,
                AccountOperation::Authorize(DriveAuthorization::Reconnect(id)),
            );
            (None, None)
        }
        UiCommand::CheckAccountAccess(id) => {
            start_account_operation(state, AccountOperation::Check(id));
            (None, None)
        }
        UiCommand::RemoveAccount(account_id) => {
            if state.account_worker.is_some() {
                state.action_error = Some("Wait for the account operation to finish.".to_owned());
                return (None, None);
            }
            if let Some(mgr) = &state.mgr {
                match mgr.remove_account(account_id.clone()) {
                    Ok(_) => {
                        state.local_account_parents.remove(&account_id);
                    }
                    Err(err) => {
                        state.action_error = Some(format!("{} {}", err.cause(), err.next_step()));
                    }
                }
            }
            (None, None)
        }
        UiCommand::SetOpenAtLogin(enabled) => {
            let req = dispatch_system_action(state, SystemActionRequest::SetLaunchAtLogin(enabled));
            (None, req)
        }
        UiCommand::SetNotifications(true) => {
            let req = dispatch_system_action(
                state,
                SystemActionRequest::NotificationPermission { request: true },
            );
            (None, req)
        }
        UiCommand::SetNotifications(false) => {
            state.status_notice = Some(
                "Change notification permission in System Settings → Notifications.".to_owned(),
            );
            (None, None)
        }
        UiCommand::SetBandwidthLimit(limit) => {
            if let Some(mgr) = &state.mgr {
                record_mgr_result(state, mgr.set_bandwidth_limit(limit));
            }
            (None, None)
        }
        UiCommand::SetDefaultRecoveryFolder(path) => {
            if let Some(mgr) = &state.mgr {
                record_mgr_result(state, mgr.set_default_recovery_folder(path));
            }
            (None, None)
        }
        UiCommand::WizardReset => {
            reset_wizard_inventory(state);
            cancel_folder_size(state);
            state.filter_preview = None;
            state.wizard = default_real_wizard();
            state.first_sync_started_at = None;
            if let Some(mgr) = &state.mgr
                && let Ok(accounts) = mgr.list_accounts()
            {
                let mut usable = accounts.iter().filter(|a| {
                    a.auth_status == "ready"
                        && matches!(a.kind.as_str(), "drive" | "local_fixture")
                        && !state.unverified_accounts.contains(&a.id)
                });
                if let Some(first) = usable.next() {
                    state.wizard.selected_account = first.id.clone();
                    if usable.next().is_none() {
                        state.wizard.step = WizardStep::Folder;
                    }
                }
            }
            clear_cloud_catalog(state);
            if state.wizard.step == WizardStep::Folder
                || state
                    .local_account_parents
                    .contains_key(&state.wizard.selected_account)
            {
                refresh_real_catalog(state);
            }
            if state.requested_wizard_check.is_none() {
                recompute_real_wizard_inventory(state);
            }
            (None, None)
        }
        UiCommand::WizardSetStep(step) => {
            if state.wizard.changing_subfolders {
                if step == WizardStep::Subfolders && state.wizard.step == WizardStep::Review {
                    cancel_wizard_check(state);
                    state.filter_preview = None;
                    invalidate_wizard_confirmation(&mut state.wizard);
                    state.wizard.step = step;
                }
                return (None, None);
            }
            if step == state.wizard.step {
                return (None, None);
            }
            if let Some(request) = &state.requested_wizard_check {
                if step >= state.wizard.step {
                    return (None, None);
                }
                // Returning to the source step restores its previously published inventory.
                if step == request.previous_step {
                    cancel_wizard_check(state);
                    state.wizard.step = step;
                    return (None, None);
                }
                cancel_wizard_check(state);
            }
            if state.wizard.can_visit_step(step)
                && (step < WizardStep::Folder
                    || state
                        .mgr
                        .as_ref()
                        .and_then(|mgr| mgr.list_accounts().ok())
                        .is_some_and(|accounts| {
                            accounts.iter().any(|account| {
                                account.id == state.wizard.selected_account
                                    && account.auth_status == "ready"
                                    && !state.unverified_accounts.contains(&account.id)
                            })
                        }))
                && (step < WizardStep::Location || state.wizard.has_cloud_folder())
            {
                let previous = state.wizard.step;
                if previous == WizardStep::Location && step > previous {
                    update_wizard_recovery_default(state);
                }
                let label = state.wizard.transition_label(
                    step,
                    state.cloud_catalog.is_empty(),
                    drive_size_holds_wizard_account(state),
                );
                if step != WizardStep::Folder {
                    cancel_folder_size(state);
                }
                state.wizard.step = step;
                if let Some(label) = label {
                    let kind = if step == WizardStep::Folder {
                        WizardCheckKind::Catalog
                    } else {
                        WizardCheckKind::Inventory {
                            save: true,
                            resume: false,
                        }
                    };
                    request_wizard_check(state, kind, previous, label);
                } else if step >= WizardStep::Location {
                    recompute_real_wizard_inventory(state);
                }
            }
            (None, None)
        }
        UiCommand::WizardSelectAccount(acct) => {
            if state.wizard.selected_account != acct {
                reset_wizard_inventory(state);
                cancel_folder_size(state);
                clear_cloud_catalog(state);
                state.wizard.reset_suggestions();
                state.wizard.selected_folder.clear();
                state.wizard.remote_folder_path = None;
                state.wizard.drive_collection = None;
                state.wizard.subfolders.clear();
                state.wizard.reset_archive_choices();
            }
            state.wizard.selected_account = acct;
            if state
                .local_account_parents
                .contains_key(&state.wizard.selected_account)
            {
                refresh_real_catalog(state);
            }
            invalidate_wizard_confirmation(&mut state.wizard);
            (None, None)
        }
        UiCommand::WizardSelectFolder(folder) => {
            if let Some(candidate) = state
                .cloud_catalog
                .iter()
                .find(|item| item.name == folder)
                .cloned()
                && candidate.on_this_mac.is_none()
            {
                select_cloud_folder(state, candidate);
            }
            (None, None)
        }
        UiCommand::WizardCreateNewFolder(name) => {
            if state.wizard.step == WizardStep::Folder
                && state.pending_folder_size.is_none()
                && state.requested_wizard_check.is_none()
                && state.mgr.is_some()
            {
                request_wizard_check(
                    state,
                    WizardCheckKind::CreateFolder(name),
                    WizardStep::Folder,
                    "Creating…",
                );
            }
            (None, None)
        }
        UiCommand::WizardRefreshFolders => {
            refresh_real_catalog(state);
            (None, None)
        }
        UiCommand::WizardCancelFolderSize => {
            cancel_folder_size(state);
            (None, None)
        }
        UiCommand::WizardLeave => {
            reset_wizard_inventory(state);
            cancel_folder_size(state);
            (None, None)
        }
        UiCommand::WizardSetRemotePath(path) => {
            if state
                .mgr
                .as_ref()
                .and_then(|mgr| mgr.list_accounts().ok())
                .is_some_and(|accounts| {
                    accounts
                        .iter()
                        .any(|a| a.id == state.wizard.selected_account && a.kind != "local_fixture")
                })
            {
                state.action_error =
                    Some("Choose a local test folder account to use a test folder.".to_owned());
                return (None, None);
            }
            let trimmed = path.trim();
            let candidate = PathBuf::from(trimmed);
            if let Some(parent) = state
                .local_account_parents
                .get(&state.wizard.selected_account)
            {
                let valid_child = fs::canonicalize(&candidate)
                    .ok()
                    .and_then(|c| {
                        let cp = fs::canonicalize(parent).ok()?;
                        (c.parent() == Some(cp.as_path())).then_some(c)
                    })
                    .is_some();
                if !valid_child {
                    state.action_error = Some(format!(
                        "Choose a direct subfolder inside `{}` so collections never overlap.",
                        parent.display()
                    ));
                    return (None, None);
                }
            }
            if state.wizard.remote_folder_path.as_deref().map(Path::new)
                != Some(candidate.as_path())
            {
                state.wizard.reset_suggestions();
            }
            if let Some(name) = candidate.file_name().and_then(|n| n.to_str()) {
                state.wizard.selected_folder = name.to_owned();
            }
            if state.wizard.remote_folder_path.as_deref() != Some(trimmed) {
                state.wizard.reset_archive_choices();
            }
            state.wizard.remote_folder_path = Some(trimmed.to_owned());
            invalidate_wizard_confirmation(&mut state.wizard);
            refresh_wizard_inventory(state);
            (None, None)
        }
        UiCommand::WizardSetLocalPath(path) => {
            if state.wizard.local_path == path.trim() {
                return (None, None);
            }
            cancel_wizard_check(state);
            let p = PathBuf::from(path.trim());
            state.wizard.reset_archive_choices();
            state.wizard.local_path = path.trim().to_owned();
            state.wizard.location_check_pending = !state.wizard.local_path.is_empty();
            state.wizard.location_checks.clear();
            state.wizard.volume_free_bytes = None;
            update_wizard_recovery_default(state);
            if state.wizard.drive_collection.is_none()
                && state.wizard.cloud_recovery_path.is_empty()
                && let (Some(parent), Some(name)) = (p.parent(), p.file_name())
            {
                state.wizard.cloud_recovery_path = parent
                    .join("FolderSyncRecovery-Remote")
                    .join(name)
                    .to_string_lossy()
                    .into_owned();
            }
            invalidate_wizard_confirmation(&mut state.wizard);
            (None, None)
        }
        UiCommand::DemoPreviewLocationCheck(_)
        | UiCommand::DemoPreviewWizardCheck
        | UiCommand::DemoFinishWizardCheck => (None, None),
        UiCommand::WizardToggleSubfolder(sub_id) => {
            if sub_id == "root" {
                let next = !state
                    .wizard
                    .subfolders
                    .first()
                    .map(|n| n.included)
                    .unwrap_or(true);
                for node in &mut state.wizard.subfolders {
                    node.included = next;
                }
            } else if let Some(node) = state.wizard.subfolders.iter_mut().find(|n| n.id == sub_id) {
                node.included = !node.included;
            }
            wizard_exclusions_changed(state);
            (None, None)
        }
        UiCommand::WizardToggleArchive(folder) => {
            state.wizard.toggle_archive(folder);
            if state.wizard.step == WizardStep::Subfolders && state.requested_wizard_check.is_some()
            {
                wizard_exclusions_changed(state);
            }
            (None, None)
        }
        UiCommand::WizardSetAllArchives(selected) => {
            state.wizard.set_all_archives(selected);
            if state.requested_wizard_check.is_some() {
                wizard_exclusions_changed(state);
            }
            (None, None)
        }
        UiCommand::WizardToggleDefaultExclusions => {
            state.wizard.show_default_exclusions = !state.wizard.show_default_exclusions;
            (None, None)
        }
        UiCommand::WizardAddPattern(pattern) => {
            if state.wizard.add_pattern_list(&pattern) {
                wizard_exclusions_changed(state);
            }
            (None, None)
        }
        UiCommand::WizardRemovePattern(pattern) => {
            if state.wizard.remove_custom_pattern(&pattern) {
                wizard_exclusions_changed(state);
            }
            (None, None)
        }
        UiCommand::WizardSetSuggestion { pattern, excluded } => {
            if state.wizard.set_suggestion(&pattern, excluded) {
                wizard_exclusions_changed(state);
            }
            (None, None)
        }
        UiCommand::WizardSetAllSuggestions(excluded) => {
            if state.wizard.set_all_suggestions(excluded) {
                wizard_exclusions_changed(state);
            }
            (None, None)
        }
        UiCommand::WizardSetLocalRecoveryPath(path) => {
            state.wizard.local_recovery_path = path.trim().to_owned();
            state.wizard.local_recovery_volume = None;
            state.wizard.local_recovery_overridden = true;
            state.wizard.local_recovery_default_notice = None;
            invalidate_wizard_confirmation(&mut state.wizard);
            refresh_wizard_inventory(state);
            (None, None)
        }
        UiCommand::WizardSetArchivedOriginalsRoot(path) => {
            if !state.wizard.changing_subfolders
                && matches!(
                    state.wizard.step,
                    WizardStep::Subfolders | WizardStep::Review
                )
            {
                state.wizard.archived_originals_root = Some(PathBuf::from(path));
                state.wizard.archive_holding_folder = None;
                invalidate_wizard_confirmation(&mut state.wizard);
                refresh_wizard_inventory(state);
            }
            (None, None)
        }
        UiCommand::WizardSetReviewScenario(_)
        | UiCommand::DemoFailFolderSize
        | UiCommand::DemoShowIdenticalAdoption => (None, None),
        UiCommand::WizardSetNoOtherSyncConfirmed(confirmed) => {
            state.wizard.no_other_sync_confirmed = confirmed;
            state.wizard.reviewed_fingerprint = if confirmed {
                Some(wizard_review_fingerprint(&state.wizard))
            } else {
                None
            };
            (None, None)
        }
        UiCommand::WizardSetAdoptionChoice(path, choice) => {
            state.wizard.set_adoption_choice(path, choice);
            (None, None)
        }
        UiCommand::WizardSetAdoptionGroup(group, choice) => {
            state.wizard.set_adoption_group(group, choice);
            (None, None)
        }
        UiCommand::WizardSetAdoptionPage(page) => {
            state.wizard.adoption_page = page;
            (None, None)
        }
        UiCommand::WizardCancelComparison => {
            cancel_wizard_check(state);
            (None, None)
        }
        UiCommand::WizardSaveDraft => {
            if state.wizard.changing_subfolders
                || state
                    .requested_wizard_check
                    .as_ref()
                    .is_some_and(|request| matches!(request.kind, WizardCheckKind::SaveDraft))
            {
                return (None, None);
            }
            cancel_folder_size(state);
            request_wizard_check(
                state,
                WizardCheckKind::SaveDraft,
                state.wizard.step,
                "Saving the draft…",
            );
            (None, None)
        }
        UiCommand::WizardCheckAgain => {
            if !state.wizard.changing_subfolders && !state.wizard.local_path.is_empty() {
                reset_wizard_inventory(state);
                update_wizard_recovery_default(state);
                state.wizard.local_recovery_volume = None;
                invalidate_wizard_confirmation(&mut state.wizard);
                refresh_wizard_inventory(state);
            }
            (None, None)
        }
        UiCommand::WizardStartFirstSync => {
            if !state.wizard.changing_subfolders && state.requested_wizard_check.is_none() {
                reset_wizard_inventory(state);
                request_wizard_check(
                    state,
                    WizardCheckKind::StartFirstSync,
                    state.wizard.step,
                    "Checking both folders before first sync…",
                );
            }
            (None, None)
        }
        UiCommand::WizardStopFirstSync => {
            if let Some(mid) = state.wizard.first_sync_mapping_id.clone()
                && let Some(mgr) = &state.mgr
            {
                match mgr.stop_run(mid.clone()) {
                    Ok(acceptance) => {
                        let mapping = acceptance.snapshot.mappings.iter().find(|m| m.id == mid);
                        if let Some(mapping) = mapping.filter(|m| m.execution == Execution::Idle) {
                            if state.wizard.review_scenario == ReviewScenario::BothPopulated {
                                state.wizard.adoption_pending = mapping.adoption_pending;
                                show_stopped_first_sync(state);
                            } else if mapping.stopped_first_sync.is_some() {
                                state.wizard.first_sync_stopping = false;
                            } else {
                                show_stopped_first_sync(state);
                            }
                        } else {
                            // Wait for the stop result before jumping back to Review (HIGH #4).
                            state.wizard.first_sync_stopping = true;
                        }
                    }
                    Err(err) => {
                        state.action_error = Some(format!("{} {}", err.cause(), err.next_step()));
                    }
                }
            }
            (None, None)
        }
        UiCommand::WizardCompleteDemoFirstSync | UiCommand::WizardCompleteDemoArchive => {
            (None, None)
        }
        UiCommand::RevealPath(path) => {
            let req =
                dispatch_system_action(state, SystemActionRequest::RevealPath(PathBuf::from(path)));
            (None, req)
        }
        UiCommand::OpenCloudUrl(url) => {
            let req = dispatch_system_action(state, SystemActionRequest::OpenUrl(url));
            (None, req)
        }
        UiCommand::OpenExtensionSettings => {
            let req = dispatch_system_action(
                state,
                SystemActionRequest::OpenUrl(
                    "x-apple.systempreferences:com.apple.ExtensionsPreferences".to_owned(),
                ),
            );
            (None, req)
        }
        UiCommand::ExportDiagnostics(dest_path) => {
            let report = build_redacted_diagnostics_text(state);
            let target = PathBuf::from(dest_path.trim());
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
                .and_then(|mut f| {
                    use std::io::Write;
                    f.write_all(report.as_bytes())?;
                    f.sync_all()
                }) {
                Ok(()) => {
                    let msg = format!(
                        "Exported redacted diagnostics to {} (no file contents and no sign-in data).",
                        target.display()
                    );
                    state.status_notice = Some(msg.clone());
                    push_ui_event(state, msg, None);
                }
                Err(err) => {
                    state.action_error = Some(format!(
                        "Could not write diagnostics file `{}`: {err}. Choose a new filename in a writable folder.",
                        target.display()
                    ));
                }
            }
            (None, None)
        }
        UiCommand::DemoSetActivityPhase(_)
        | UiCommand::DemoSetPreset(_)
        | UiCommand::DemoStepMappingState(_)
        | UiCommand::DemoTickElapsed
        | UiCommand::DemoAction(_)
        | UiCommand::DemoDenySignIn
        | UiCommand::RequestControlledQuit => (None, None),
    }
}

fn start_account_operation(state: &mut WorkerState, operation: AccountOperation) {
    let Some(mgr) = state.mgr.clone() else { return };
    if state.account_worker.is_some() {
        state.action_error = Some("Wait for the current account operation to finish.".to_owned());
        return;
    }
    let id = match &operation {
        AccountOperation::Authorize(DriveAuthorization::Connect(request)) => request.id.clone(),
        AccountOperation::Authorize(DriveAuthorization::Reconnect(id))
        | AccountOperation::Check(id) => id.clone(),
        AccountOperation::Import(request) => request.id.clone(),
    };
    let inbox = state.inbox.clone();
    if let AccountOperation::Authorize(authorization) = operation {
        let callback_inbox = inbox.clone();
        let callback: rclone_adapter::AuthUrlCallback = Box::new(move |url| {
            if is_drive_authorization_url(url) {
                callback_inbox.push_cmd(WorkerCmd::AuthorizationReady(SecretString::new(url)));
            }
        });
        match mgr.start_drive_authorization(authorization, Some(callback)) {
            Ok(handle) => {
                state.account_operation_id = Some(id.clone());
                state.reconnecting_account = Some(id);
                state.authorization_canceller = Some(handle.canceller());
                state.account_worker = Some(thread::spawn(move || {
                    let result = handle
                        .wait()
                        .map(|outcome| outcome.account)
                        .map_err(ActionIssue::from);
                    inbox.push_cmd(WorkerCmd::AccountOperationFinished(result));
                }));
            }
            Err(err) => record_action_issue(state, err.into()),
        }
        return;
    }

    state.account_operation_id = Some(id);
    let injected_service = state.account_service.clone();
    state.account_worker = Some(thread::spawn(move || {
        // Hold the manager lock while AccountService uses the same database.
        let service = injected_service.map(Ok).unwrap_or_else(|| {
            AccountService::for_locked_manager(AccountServiceConfig::with_state_dir(
                mgr.state_dir(),
            ))
            .map(Arc::new)
        });
        let result = service
            .and_then(|service| match operation {
                AccountOperation::Import(request) => service.import_account(request),
                AccountOperation::Check(id) => service.check_account(&id).map(|r| r.account),
                AccountOperation::Authorize(_) => unreachable!(),
            })
            .map_err(|err| match err {
                AccountError::AuthenticationRequired {
                    sign_in: Some(failure),
                    ..
                } => ActionIssue::SignIn(failure),
                other => ActionIssue::General(account_error_text(&other).to_owned()),
            });
        inbox.push_cmd(WorkerCmd::AccountOperationFinished(result));
    }));
}

/// Match rclone's environment key convention for hyphenated remote names.
struct DriveAccountProcessRunner;

impl ProcessRunner for DriveAccountProcessRunner {
    fn spawn(&self, spec: &ProcessSpec, options: SpawnOptions) -> Result<RunHandle, ProcessError> {
        if let Some((key, _)) = spec.env.iter().find(|(key, _)| {
            key.to_str().is_some_and(|name| {
                name.starts_with("RCLONE_CONFIG_")
                    && name.ends_with("_CONFIG_AUTH_NO_BROWSER")
                    && name.contains('-')
            })
        }) {
            let mut spec = spec.clone();
            let value = spec.env.remove(key).expect("key came from the environment");
            spec.env
                .insert(key.to_string_lossy().replace('-', "_").into(), value);
            return RealProcessRunner.spawn(&spec, options);
        }
        RealProcessRunner.spawn(spec, options)
    }
}

fn account_error_text(err: &AccountError) -> &'static str {
    match err {
        AccountError::AuthenticationRequired { .. } => {
            "FolderSync couldn’t verify access. Choose Reconnect and sign in again."
        }
        AccountError::GlobalDefaultConfigRefused { .. } => {
            "Choose a separate exported configuration file."
        }
        AccountError::RemoteNotFound { .. } => {
            "The selected configuration doesn’t contain that remote. Check its name and try again."
        }
        AccountError::EncryptedSourceUnsupported { .. } => {
            "Choose an unencrypted export of the remote or connect Google Drive in your browser."
        }
        AccountError::AlreadyExists { .. } => {
            "That account ID is already in use. Choose a different ID or reconnect the account."
        }
        AccountError::InvalidInput { .. } => {
            "Check the account details, shared folder ID, and OAuth client settings, then try again."
        }
        AccountError::RecoveryNeeded { .. } => {
            "FolderSync found an earlier configuration backup. Review the account setup before trying again."
        }
        _ => {
            "FolderSync couldn’t verify access. Check the connection, account setup, and sync engine, then try again."
        }
    }
}

fn project_filter_review(preview: &FilterChangePreview, free_bytes: Option<u64>) -> FilterReview {
    let preflight = preview.preflight();
    let mut checks = vec![
        LocationCheck {
            ok: preflight.layout_error.is_none(),
            message: preflight
                .layout_error
                .clone()
                .unwrap_or_else(|| "Folder and recovery locations checked.".to_owned()),
        },
        LocationCheck {
            ok: preflight.detected_volume.is_ok(),
            message: match &preflight.detected_volume {
                Ok(volume) => format!("Volume checked · {}", volume.display_name),
                Err(reason) => reason.clone(),
            },
        },
    ];
    for (side, inventory) in [
        ("Local folder", &preflight.local_inventory),
        ("Cloud folder", &preflight.remote_inventory),
    ] {
        match inventory {
            Ok(items) => {
                checks.push(LocationCheck {
                    ok: true,
                    message: format!(
                        "{side} · {} included files · {}",
                        items.file_count,
                        format_bytes(items.total_bytes)
                    ),
                });
                for problem in items
                    .marker_conflict
                    .iter()
                    .chain(items.name_findings.iter())
                {
                    checks.push(LocationCheck {
                        ok: false,
                        message: problem.clone(),
                    });
                }
                if !items.symlinks.is_empty() || !items.special_files.is_empty() {
                    checks.push(LocationCheck {
                        ok: false,
                        message: format!("{side} contains unsupported files."),
                    });
                }
            }
            Err(reason) => checks.push(LocationCheck {
                ok: false,
                message: format!("{side} · {reason}"),
            }),
        }
    }
    if preview.is_narrowing() {
        checks.push(LocationCheck {
            ok: true,
            message:
                "FolderSync will catch up and check the new selection before moving any files."
                    .to_owned(),
        });
    } else {
        checks.push(LocationCheck {
            ok: preflight.direction.is_ok(),
            message: match &preflight.direction {
                Ok(InitPreference::Path2) => "First sync downloads from the cloud.".to_owned(),
                Ok(InitPreference::Path1)
                    if preflight
                        .local_inventory
                        .as_ref()
                        .is_ok_and(|i| i.file_count > 0) =>
                {
                    "First sync uploads to the cloud.".to_owned()
                }
                Ok(InitPreference::Path1) => "First sync sets up access markers.".to_owned(),
                Err(reason) => reason.clone(),
            },
        });
        if matches!(preflight.direction, Ok(InitPreference::Path2))
            && let (Some(free), Ok(cloud)) = (free_bytes, &preflight.remote_inventory)
        {
            checks.push(LocationCheck {
                ok: cloud.total_bytes <= free,
                message: format!(
                    "{} to download · {} free on the target volume.",
                    format_bytes(cloud.total_bytes),
                    format_bytes(free)
                ),
            });
        }
    }
    FilterReview {
        name_renames: preflight
            .local_inventory
            .as_ref()
            .map(|inventory| inventory.name_renames.clone())
            .unwrap_or_default(),
        added: preview.added_exclusions().to_vec(),
        removed: preview.removed_exclusions().to_vec(),
        checks,
        narrowing: preview.is_narrowing(),
        cloud_move_counts: preview.cloud_move_counts().map(<[_]>::to_vec),
    }
}

fn apply_checked_wizard(state: &mut WorkerState, mut checked: WizardDraft) {
    checked.show_default_exclusions = state.wizard.show_default_exclusions;
    checked.no_other_sync_confirmed = state.wizard.no_other_sync_confirmed;
    checked.reviewed_fingerprint = state.wizard.reviewed_fingerprint.take();
    state.wizard = checked;
}

fn first_sync_check_error(wizard: &WizardDraft) -> Option<&'static str> {
    if wizard.step != WizardStep::Review && wizard.selected_archives().next().is_some() {
        return Some("Confirm your archive choices on Review first.");
    }
    let current_fp = wizard_review_fingerprint(wizard);
    if wizard.reviewed_fingerprint.as_deref() != Some(current_fp.as_str()) {
        return Some(
            "Folder contents or settings changed since you confirmed. Review the updated plan and confirm again.",
        );
    }
    if wizard.first_sync_exceeds_free_space() {
        return Some(
            "This selection exceeds available space. Leave out more subfolders or choose a volume with more free space.",
        );
    }
    if !wizard.can_start_first_sync() {
        return Some("Finish the required checks and confirmation before starting the first sync.");
    }
    None
}

fn start_checked_first_sync(
    state: &mut WorkerState,
    result: Result<(MappingId, PreparedFirstSync), String>,
) {
    let (mapping_id, prepared) = match result {
        Ok(mapping) => mapping,
        Err(error) => {
            state.action_error = Some(error);
            return;
        }
    };
    let expected_direction = match state.wizard.review_scenario {
        ReviewScenario::CloudToLocal => Some(InitPreference::Path2),
        ReviewScenario::LocalToCloud | ReviewScenario::BothEmpty => Some(InitPreference::Path1),
        ReviewScenario::BothPopulated => None,
    };
    if let Some(mgr) = &state.mgr {
        if let Err(error) = mgr.commit_prepared_first_sync(prepared) {
            state.action_error = Some(manager_error_text(error));
            return;
        }
        let result = if let Some(review) = &state.wizard.adoption_review {
            mgr.start_adoption(
                mapping_id.clone(),
                review.fingerprint().into(),
                state.wizard.adoption_choices.clone(),
            )
        } else {
            mgr.start_initialize(InitializeCommand {
                mapping_id: mapping_id.clone(),
                expected_direction,
            })
        };
        match result {
            Ok(_) => begin_first_sync(state, mapping_id),
            Err(error) => state.action_error = Some(manager_error_text(error)),
        }
    }
}

fn begin_first_sync(state: &mut WorkerState, mapping_id: MappingId) {
    state.filter_migration_watch = None;
    state.wizard.filter_migration_progress = None;
    state.wizard.editing_mapping_id = Some(mapping_id.clone());
    state.wizard.first_sync_mapping_id = Some(mapping_id);
    state.wizard.first_sync_preflight_done = false;
    state.wizard.first_sync_markers_ready = false;
    state.wizard.first_sync_stopping = false;
    state.wizard.first_sync_completed = false;
    state.wizard.adoption_pending = false;
    state.wizard.first_sync_error = None;
    state.wizard.first_sync_error_run_id = None;
    state.wizard.first_sync_elapsed_secs = 0;
    state.first_sync_started_at = Some(Instant::now());
    state.wizard.step = WizardStep::FirstSync;
}

fn begin_filter_migration(
    state: &mut WorkerState,
    mapping_id: MappingId,
    watch: FilterMigrationWatch,
    progress: FilterMigrationProgress,
) {
    begin_first_sync(state, mapping_id);
    state.filter_migration_watch = Some(watch);
    state.wizard.filter_migration_progress = Some(progress);
}

fn update_filter_migration(
    state: &mut WorkerState,
    mapping: &MappingStatusSnapshot,
    sequence: u64,
) {
    let Some(watch) = &state.filter_migration_watch else {
        return;
    };
    if sequence < watch.accepted_sequence {
        return;
    }
    let wizard = &mut state.wizard;
    let Some(progress) = &mut wizard.filter_migration_progress else {
        return;
    };
    if let Some(phase) = mapping.filter_migration_phase {
        progress.phase = phase;
        return;
    }
    let completed = if progress.restoring {
        !mapping.filter_migration_held
    } else {
        mapping
            .active_generation_id
            .as_ref()
            .is_some_and(|generation| generation != &watch.previous_generation)
    };
    if completed && mapping.readiness == Readiness::Ready {
        wizard.first_sync_completed = true;
        wizard.first_sync_stopping = false;
        state.filter_migration_watch = None;
    } else if matches!(mapping.execution, Execution::Idle | Execution::Interrupted) {
        if wizard.first_sync_stopping {
            show_stopped_first_sync(state);
        } else if wizard.first_sync_error.is_none() {
            wizard.first_sync_error = Some(
                mapping
                    .last_run_summary
                    .clone()
                    .filter(|_| mapping.last_run_outcome != Some(RunOutcome::Success))
                    .unwrap_or_else(|| {
                        "FolderSync could not finish updating the selection. Open the mapping to review its setup.".to_owned()
                    }),
            );
            wizard.first_sync_error_run_id = mapping
                .recovery_run_id
                .clone()
                .or(wizard.first_sync_error_run_id.take());
        }
        state.filter_migration_watch = None;
    }
}

fn show_stopped_first_sync(state: &mut WorkerState) {
    let wizard = &mut state.wizard;
    wizard.first_sync_stopping = false;
    invalidate_wizard_confirmation(wizard);
    if wizard.filter_migration_progress.is_some() {
        wizard.first_sync_error =
            Some("Subfolder update stopped. Open the mapping to review its setup.".to_owned());
    } else if wizard.changing_subfolders {
        wizard.first_sync_error =
            Some("First sync stopped. Open the mapping to review its setup.".to_owned());
    } else if wizard.review_scenario == ReviewScenario::BothPopulated {
        wizard.first_sync_completed = false;
        wizard.first_sync_error = Some("Folder setup stopped.".into());
    } else {
        state.wizard.step = WizardStep::Review;
        if state.wizard.selected_archives().next().is_some() {
            refresh_wizard_inventory(state);
        }
    }
}

fn wizard_exclusions_changed(state: &mut WorkerState) {
    invalidate_wizard_confirmation(&mut state.wizard);
    if state.wizard.changing_subfolders {
        state.filter_preview = None;
        return;
    }
    refresh_wizard_inventory(state);
}

fn invalidate_wizard_confirmation(wizard: &mut WizardDraft) {
    wizard.filter_review = None;
    wizard.no_other_sync_confirmed = false;
    wizard.reviewed_fingerprint = None;
    wizard.adoption_review = None;
    wizard.adoption_choices.clear();
    wizard.adoption_page = 0;
}

fn wizard_review_fingerprint(wizard: &WizardDraft) -> String {
    let excluded_subs: Vec<&str> = wizard
        .subfolders
        .iter()
        .filter(|n| n.depth == 1 && !n.included)
        .map(|n| n.name.as_str())
        .collect();
    format!(
        "{}|{}|{}|{}|{}|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
        wizard.selected_account,
        wizard.selected_folder,
        wizard.remote_folder_path.as_deref().unwrap_or(""),
        wizard.local_path,
        wizard.local_recovery_path,
        wizard.cloud_recovery_path,
        wizard.drive_collection,
        excluded_subs,
        wizard.custom_patterns,
        wizard.review_scenario,
        wizard.local_file_count,
        wizard.cloud_file_count,
        wizard.local_total_bytes,
        wizard.cloud_total_bytes,
        (
            wizard.selected_archives().collect::<Vec<_>>(),
            &wizard.checked_archives
        ),
        (
            &wizard.archived_originals_root,
            &wizard.archive_holding_folder
        ),
        wizard.name_renames,
    )
}

#[cfg(test)]
#[test]
fn wizard_review_fingerprint_changes_with_drive_ancestry() {
    let mut wizard = default_real_wizard();
    wizard.drive_collection = Some(CloudCollection {
        folder_id: "research-id".to_owned(),
        display_path: "Data/Research".to_owned(),
        ancestor_ids: vec!["parent-id".to_owned(), "data-id".to_owned()],
    });
    let fingerprint = wizard_review_fingerprint(&wizard);
    wizard.drive_collection.as_mut().unwrap().ancestor_ids[1] = "replacement-data-id".to_owned();
    assert_ne!(wizard_review_fingerprint(&wizard), fingerprint);
}

#[cfg(test)]
#[test]
fn wizard_recovery_drive_requires_a_directory() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let local = root.join("synced");
    let recovery = root.join("recovery/planned");
    fs::create_dir(&local).unwrap();
    let mut wizard = default_real_wizard();
    wizard.local_path = local.to_string_lossy().into_owned();
    wizard.local_recovery_path = recovery.to_string_lossy().into_owned();
    let check = |wizard: &mut WizardDraft| {
        recompute_wizard_inventory(
            wizard,
            None,
            &MappingId::new("fixture"),
            &ProcessControl::default(),
            &mut |_| {},
            &mut WizardInventoryCache::default(),
        )
        .unwrap();
    };
    check(&mut wizard);
    assert!(wizard.recovery_valid());
    assert!(!recovery.exists());

    fs::write(root.join("recovery"), b"not a directory").unwrap();
    check(&mut wizard);
    assert!(!wizard.recovery_valid());
}

#[cfg(test)]
#[test]
fn wizard_recovery_drive_records_identity_and_clears_it_after_probe_failure() {
    use sync_core::LocalBinding;
    use sync_manager::{MountedVolume, VolumeProbe};

    struct RecoveryVolumes(MountedVolume);

    impl VolumeProbe for RecoveryVolumes {
        fn probe(&self, path: &Path) -> std::io::Result<MountedVolume> {
            let mut volume = self.0.clone();
            match path.file_name().and_then(|name| name.to_str()) {
                Some("same") => volume.display_name = "Another name for the same drive".into(),
                Some("different") => volume.identity.stable_id = "different-volume".into(),
                _ => return Err(std::io::Error::other("volume unavailable")),
            }
            Ok(volume)
        }

        fn find(&self, _: &LocalBinding) -> std::io::Result<Option<MountedVolume>> {
            Ok(None)
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let local = temp.path().join("synced");
    fs::create_dir(&local).unwrap();
    let det = detect_volume_identity(&local).unwrap();
    let synced_name = det.display_name.clone();
    let mut config = ManagerConfig::with_state_dir(temp.path().join("state"));
    config.finder_heartbeat_interval = None;
    let manager = SyncManager::open_with_volume_probe(
        config,
        Arc::new(RecoveryVolumes(MountedVolume {
            identity: det.identity,
            mount_path: det.mount_path,
            display_name: det.display_name,
            filesystem: det.filesystem,
            space: det.space,
        })),
    )
    .unwrap();
    let mut wizard = default_real_wizard();
    wizard.local_path = local.to_string_lossy().into_owned();
    let mut check = |folder: &str| {
        let path = temp.path().join(folder);
        fs::create_dir(&path).unwrap();
        wizard.local_recovery_path = path.to_string_lossy().into_owned();
        recompute_wizard_inventory(
            &mut wizard,
            Some(&manager),
            &MappingId::new("fixture"),
            &ProcessControl::default(),
            &mut |_| {},
            &mut WizardInventoryCache::default(),
        )
        .unwrap();
        wizard.clone()
    };
    let same = check("same");
    let recovery = same.local_recovery_volume.unwrap();
    assert_eq!(Some(recovery.identity), same.volume_identity);
    assert_ne!(recovery.display_name, synced_name);

    let different = check("different");
    let recovery = different.local_recovery_volume.unwrap();
    assert_ne!(Some(recovery.identity), different.volume_identity);
    assert_eq!(recovery.display_name, synced_name);

    let unavailable = check("unavailable");
    assert!(unavailable.local_recovery_volume.is_none());
    assert!(!unavailable.recovery_valid());
    manager.shutdown().unwrap();
}

#[cfg(test)]
#[test]
fn tick_suggested_rechecks_changed_folder_in_review() {
    use crate::contract::ArchiveBulkAction;
    use sync_core::LocalBinding;
    use sync_manager::{MountedVolume, OsVolumeProbe, VolumeProbe};

    struct ScratchVolume(PathBuf);

    impl VolumeProbe for ScratchVolume {
        fn probe(&self, path: &Path) -> std::io::Result<MountedVolume> {
            let mut volume = OsVolumeProbe.probe(path)?;
            volume.mount_path.clone_from(&self.0);
            Ok(volume)
        }

        fn find(&self, _: &LocalBinding) -> std::io::Result<Option<MountedVolume>> {
            Ok(None)
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let local = root.join("local");
    let remote = root.join("remote");
    let finished = local.join("Finished");
    fs::create_dir_all(&finished).unwrap();
    fs::create_dir(&remote).unwrap();
    let old = fs::FileTimes::new()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000));
    for index in 0..100 {
        let file = fs::File::create(finished.join(format!("{index}.txt"))).unwrap();
        file.set_times(old).unwrap();
    }

    let mut config = ManagerConfig::with_state_dir(root.join("state"));
    config.finder_heartbeat_interval = None;
    let manager =
        SyncManager::open_with_volume_probe(config, Arc::new(ScratchVolume(root.clone()))).unwrap();
    manager
        .register_local_fixture_account("fixture", "Local fixture")
        .unwrap();
    let mut command = AddMappingCommand::local_fixture(
        "fixture",
        "fixture",
        "Data/Projects",
        &local,
        &remote,
        root.join("local-recovery"),
        root.join("remote-recovery"),
    )
    .unwrap();
    command.local_binding.mount_path = root;
    command.local_binding.relative_dir = "local".into();
    let inventory = manager
        .preflight_mapping_preview(&command, None)
        .unwrap()
        .local_inventory
        .unwrap();

    let mut wizard = default_real_wizard();
    wizard.step = WizardStep::Subfolders;
    wizard.review_scenario = ReviewScenario::LocalToCloud;
    set_subfolder_inventory(&mut wizard, &inventory);
    wizard.archive_candidates = inventory.archive_candidates;
    wizard.set_all_archives(ArchiveBulkAction::UntickAll);
    assert!(wizard.selected_archive_choices().is_empty());
    wizard.set_all_archives(ArchiveBulkAction::TickSuggested);
    let choices = wizard.selected_archive_choices();
    let unchanged = manager
        .preflight_mapping_preview_with_archives(&command, None, &choices)
        .unwrap();
    assert!(
        unchanged.checked_archives.contains_key("Finished"),
        "{:?}",
        unchanged.archive_errors
    );

    fs::write(finished.join("0.txt"), b"recent edit").unwrap();
    let changed = manager
        .preflight_mapping_preview_with_archives(&command, None, &choices)
        .unwrap();
    assert!(
        changed
            .archive_errors
            .iter()
            .any(|error| error.contains("suggestion requirements")),
        "Review accepted a changed automatic suggestion: {:?}",
        changed.checked_archives
    );
    assert!(changed.checked_archives.is_empty());
    manager.shutdown().unwrap();
}

fn record_action_issue(state: &mut WorkerState, issue: ActionIssue) {
    match issue {
        ActionIssue::General(message) => state.action_error = Some(message),
        ActionIssue::SignIn(failure) => state.sign_in_error = Some(failure),
    }
}

fn record_mgr_result<T>(state: &mut WorkerState, res: Result<T, ManagerError>) {
    if let Err(err) = res {
        if matches!(err, ManagerError::Engine { .. })
            && state
                .mgr
                .as_ref()
                .is_some_and(|mgr| mgr.snapshot().restart_required)
        {
            return;
        }
        record_action_issue(state, err.into());
    }
}

const RETRY_NEXT_STEP: &str = "Leave FolderSync running to continue automatically.";

fn load_inspected_run(state: &mut WorkerState, mapping_id: &MappingId, run_id: &RunId) {
    state.inspected_run = None;
    let Some(mgr) = &state.mgr else {
        return;
    };
    let mapping_name = activity_mapping_name(state, mapping_id);
    let inspected_error = |cause: &str| {
        let cause = cause.replace(&format!("`{run_id}`"), "this run");
        activity_cause(&cause, mapping_id, &mapping_name)
    };

    let run = match mgr.get_run(run_id) {
        Ok(Some(r)) if &r.mapping_id == mapping_id => r,
        Ok(_) => {
            state.action_error = Some("This run could not be found.".to_owned());
            return;
        }
        Err(err) => {
            state.action_error = Some(format!(
                "{} {}",
                inspected_error(&err.cause()),
                err.next_step()
            ));
            return;
        }
    };

    // Surface log read & recovery-list failures as explicit errors rather than empty results (HIGH #9).
    let mut read_errors = Vec::new();
    let evidence_lines = OutputLimits::default().max_captured_lines() + 1;
    let mut log_is_readable = true;
    let mut log_lines = match mgr.read_run_log(run_id, evidence_lines) {
        Ok(lines) => lines,
        Err(err) => {
            log_is_readable = false;
            read_errors.push(format!(
                "Could not read run log: {}",
                inspected_error(&err.cause())
            ));
            Vec::new()
        }
    };
    let copies: Vec<RecoveryCopyItem> = match mgr.list_recovery_copies(run_id) {
        Ok(list) => list
            .into_iter()
            .map(|c| RecoveryCopyItem {
                side_label: match c.side {
                    RecoveryCopySide::Local => "On this Mac".to_owned(),
                    RecoveryCopySide::Remote => "Local destination recovery".to_owned(),
                },
                is_remote: c.side == RecoveryCopySide::Remote,
                relative_path: c.relative_path,
                size_label: format_bytes(c.size_bytes),
            })
            .collect(),
        Err(err) => {
            read_errors.push(format!(
                "Could not read recovery copies: {}",
                inspected_error(&err.cause())
            ));
            Vec::new()
        }
    };
    if !read_errors.is_empty() {
        state.action_error = Some(read_errors.join(" "));
    }

    let (mut key_errors, stats) = run_log_summary(&log_lines);
    if log_lines.len() > DEFAULT_RUN_LOG_MAX_LINES {
        log_lines.drain(..log_lines.len() - DEFAULT_RUN_LOG_MAX_LINES);
    }
    let sign_in_failure = run_sign_in_failure(&run);
    if let Some(failure) = &sign_in_failure {
        key_errors.clear();
        let stderr = log_lines
            .iter()
            .filter_map(|line| sync_manager::parse_run_log_line(line))
            .map(|line| line.text)
            .collect::<Vec<_>>();
        log_lines = sign_in_log_lines(failure.details(), stderr.iter().map(String::as_str));
    }
    let log_exists = log_is_readable
        && run
            .log_path
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_file());
    state.inspected_run = Some(InspectedRunSnapshot {
        run_id: run.id.clone(),
        mapping_id: mapping_id.clone(),
        mapping_name,
        started_label: format_short_timestamp(&run.started_at),
        finished_label: run
            .finished_at
            .as_deref()
            .map(format_short_timestamp)
            .unwrap_or_else(|| "In progress".to_owned()),
        duration_label: run
            .finished_at
            .as_deref()
            .map(|end| format_duration_between(&run.started_at, end))
            .unwrap_or_else(|| "In progress".to_owned()),
        outcome: run_outcome_sentence(&run),
        copied: format!(
            "{} {} copied · {} transferred",
            format_count(run.files_transferred),
            if run.files_transferred == 1 {
                "file"
            } else {
                "files"
            },
            format_bytes(run.bytes_transferred)
        ),
        totals: run_totals(&run, stats),
        key_errors,
        sign_in_failure,
        next_step: if mgr.retryable_listing_timeout(&run) {
            RETRY_NEXT_STEP.to_owned()
        } else {
            run_next_step(&run)
        },
        log_lines,
        log_path: Some(run.log_path.to_string_lossy().into_owned()),
        log_exists,
        recovery_copies: copies,
        copy_notice: None,
    });
}

fn sign_in_log_lines<'a>(
    diagnostic: Option<&'a str>,
    lines: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let text = diagnostic
        .into_iter()
        .map(str::to_owned)
        .chain(lines.into_iter().map(|line| match parse_log_line(line) {
            LogEvent::Structured(event) => event.plain_msg,
            LogEvent::Raw(raw) => raw,
        }))
        .collect::<Vec<_>>()
        .join("\n");
    sanitize_sign_in_details(&text)
        .lines()
        .map(str::to_owned)
        .collect()
}

fn is_sign_in_run(outcome: &str) -> bool {
    matches!(outcome, "auth_failure" | "authentication_failure")
}

fn run_sign_in_failure(run: &RunRecord) -> Option<SignInFailure> {
    run.outcome_kind
        .as_deref()
        .filter(|kind| is_sign_in_run(kind))
        .map(|_| SignInFailure::from_stderr(run.outcome_detail.as_deref().unwrap_or_default()))
}

fn run_outcome_sentence(run: &RunRecord) -> String {
    if run.status == "canceled" {
        return "Scheduling was paused before the sync started.".to_owned();
    }
    let outcome = run.outcome_kind.as_deref().unwrap_or_default();
    if let Some(failure) = run_sign_in_failure(run) {
        return failure.cause().to_owned();
    }
    match outcome {
        "engine_check_failed" => "The sync engine changed before sync could start.".to_owned(),
        "success" => "The sync completed.".to_owned(),
        "success_with_conflicts" => {
            "The sync completed. FolderSync kept both versions of files that changed on both sides."
                .to_owned()
        }
        "drive_upload_limit" => DRIVE_UPLOAD_LIMIT_MESSAGE.to_owned(),
        "stopped" | "first_sync_stopped" | "canceled_before_spawn" => {
            "The sync stopped as requested.".to_owned()
        }
        "interrupted" | "force_stopped" => {
            "The sync was interrupted before it could finish.".to_owned()
        }
        "" if run.finished_at.is_none() => "The sync is in progress.".to_owned(),
        "preflight_failed" | "continuation_failed" | "launch_error" | "network_lost" => {
            run.outcome_detail.clone().unwrap_or_else(|| {
                format!("The sync stopped because {}.", run_failure_reason(outcome))
            })
        }
        "incomplete_diagnosis" => {
            "The sync stopped. The available log did not establish a cause.".to_owned()
        }
        "unknown_failure" => {
            "The sync stopped. FolderSync could not determine the cause.".to_owned()
        }
        _ => format!("The sync stopped because {}.", run_failure_reason(outcome)),
    }
}

fn run_next_step(run: &RunRecord) -> String {
    if run.status == "canceled" {
        return "Resume scheduling when you're ready for automatic syncs to continue.".to_owned();
    }
    if let Some(failure) = run_sign_in_failure(run) {
        return if failure.kind() == SignInFailureKind::Unknown {
            "1. Choose Reconnect and sign in to Google Drive again.".to_owned()
        } else {
            failure.numbered_steps()
        };
    }
    match run.outcome_kind.as_deref() {
        Some("engine_check_failed") => "No recovery is needed. After restarting FolderSync, sync as usual.".into(),
        Some("success") => "No action is required.".to_owned(),
        Some("success_with_conflicts") => "Review the conflicting files in Attention.".to_owned(),
        Some("network_lost") => "Check your connection to Google Drive. Open the mapping for its current retry or recovery status.".to_owned(),
        Some("drive_upload_limit" | "retryable") => run
            .retry_not_before
            .map(|at| {
                format!(
                    "FolderSync can continue after {}.",
                    at.with_timezone(&chrono::Local).format("%b %-d, %-I:%M %p")
                )
            })
            .unwrap_or_else(|| RETRY_NEXT_STEP.to_owned()),
        Some("volume_mismatch") => "Reconnect the original local drive.".to_owned(),
        Some("access_check_failed" | "endpoint_mismatch") => {
            "Check the local and Google Drive folders, then choose Check again.".to_owned()
        }
        Some("stopped" | "first_sync_stopped" | "canceled_before_spawn") => {
            "Continue from the mapping when both folders are available.".to_owned()
        }
        None if run.finished_at.is_none() => "Wait for the sync to finish.".to_owned(),
        _ => "Open Recovery for this mapping to review the saved sync state.".to_owned(),
    }
}

fn run_totals(run: &RunRecord, stats: Option<TransferStats>) -> Option<String> {
    let files = run.first_sync_total_files.or_else(|| {
        stats
            .as_ref()
            .map(|stats| stats.total_transfers)
            .filter(|total| *total > 0)
    });
    let bytes = run.first_sync_total_bytes.or_else(|| {
        stats
            .map(|stats| stats.total_bytes)
            .filter(|total| *total > 0)
    });
    match (files, bytes) {
        (Some(files), Some(bytes)) => Some(format!(
            "{} files · {}",
            format_count(files),
            format_bytes(bytes)
        )),
        (Some(files), None) => Some(format!("{} files", format_count(files))),
        (None, Some(bytes)) => Some(format_bytes(bytes)),
        (None, None) => None,
    }
}

fn run_log_summary(lines: &[String]) -> (Vec<String>, Option<TransferStats>) {
    const MAX_ERROR_GROUPS: usize = 20;
    let mut groups = BTreeMap::new();
    let mut last_stats = None;
    for (index, line) in lines.iter().enumerate() {
        let Some(line) = sync_manager::parse_run_log_line(line) else {
            continue;
        };
        let (message, object, priority) = match parse_log_line(&line.text) {
            LogEvent::Structured(event) => {
                if let Some(stats) = event.stats {
                    last_stats = Some(stats);
                }
                let priority = match event.marker {
                    Some(
                        BisyncMarker::DriveUploadLimit
                        | BisyncMarker::MaxDeleteAborted { .. }
                        | BisyncMarker::AccessCheckFailed { .. }
                        | BisyncMarker::AuthFailure { .. }
                        | BisyncMarker::InvalidConfig { .. }
                        | BisyncMarker::EndpointMismatch { .. },
                    ) => 0,
                    _ => match event.level {
                        LogLevel::Critical => 1,
                        LogLevel::Error => 2,
                        _ => continue,
                    },
                };
                (event.plain_msg.trim().to_owned(), event.object, priority)
            }
            LogEvent::Raw(line) => {
                let Some((message, priority)) = plain_stderr_error(&line) else {
                    continue;
                };
                (message, None, priority)
            }
        };
        let entry = groups
            .entry((message, object))
            .or_insert((priority, index, 0_usize));
        entry.0 = entry.0.min(priority);
        entry.2 += 1;
    }
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_unstable_by_key(|(_, (priority, first_index, _))| (*priority, *first_index));
    let omitted = groups.len().saturating_sub(MAX_ERROR_GROUPS);
    let mut errors: Vec<_> = groups
        .into_iter()
        .take(MAX_ERROR_GROUPS)
        .map(|((message, object), (_, _, count))| {
            let line = match object.filter(|path| !path.is_empty()) {
                Some(path) => format!("{path} · {message}"),
                None => message,
            };
            if count > 1 {
                format!("{line} ({count} occurrences)")
            } else {
                line
            }
        })
        .collect();
    if omitted > 0 {
        errors.push(format!("{omitted} more distinct errors in the saved log."));
    }
    (errors, last_stats)
}

fn plain_stderr_error(line: &str) -> Option<(String, u8)> {
    const TIMESTAMP_LEN: usize = "2000/01/01 00:00:00".len();
    let line = strip_ansi_codes(line);
    let line = line.trim_start();
    // Rclone's plain logger prefixes dated lines with `YYYY/MM/DD HH:MM:SS `.
    let line = if line
        .get(..TIMESTAMP_LEN)
        .is_some_and(|prefix| NaiveDateTime::parse_from_str(prefix, "%Y/%m/%d %H:%M:%S").is_ok())
    {
        line[TIMESTAMP_LEN..].strip_prefix(' ')?
    } else {
        line
    };
    let (level, message) = line.split_once(':')?;
    let priority = match level.trim().to_ascii_uppercase().as_str() {
        "CRITICAL" | "FATAL" | "ALERT" | "EMERGENCY" => 1,
        "ERROR" => 2,
        _ => return None,
    };
    let message = message.trim();
    (!message.is_empty()).then(|| (message.to_owned(), priority))
}

#[cfg(test)]
#[test]
fn run_log_summary_prioritizes_decisive_errors_and_counts_repeated_paths() {
    let lines = [
        r#"{"level":"info","msg":"Starting transfer"}"#,
        r#"{"level":"error","msg":"temporary error","object":"draft.txt"}"#,
        r#"{"level":"error","msg":"Failed to copy: googleapi: Error 403: User rate limit exceeded., userRateLimitExceeded","object":"Projects/example.bin"}"#,
        r#"{"level":"error","msg":"Failed to copy: googleapi: Error 403: User rate limit exceeded., userRateLimitExceeded","object":"Projects/example.bin"}"#,
        r#"{"level":"info","msg":"Transfer stats","stats":{"totalBytes":12,"totalTransfers":3}}"#,
    ].map(str::to_owned);
    let (errors, stats) = run_log_summary(&lines);
    assert_eq!(errors.len(), 2);
    assert_eq!(
        errors[0],
        "Projects/example.bin · Failed to copy: googleapi: Error 403: User rate limit exceeded., userRateLimitExceeded (2 occurrences)"
    );
    assert_eq!(errors[1], "draft.txt · temporary error");
    let stats = stats.unwrap();
    assert_eq!((stats.total_transfers, stats.total_bytes), (3, 12));
}

#[cfg(test)]
#[test]
fn review_run_details_includes_wrapped_stderr_errors() {
    let lines = [
        r#"{"stream":"stderr","raw":"2026/06/30 12:34:56 ERROR : Projects/example.bin: Failed to copy"}"#,
        r#"{"stream":"stderr","raw":"2026/06/30 12:34:57 ERROR : Projects/example.bin: Failed to copy"}"#,
        r#"{"stream":"stderr","raw":"2026/06/30 12:34:58 CRITICAL: Failed to create file system"}"#,
        r#"{"stream":"stderr","raw":"Error: unknown flag: --example"}"#,
        r#"{"stream":"stderr","raw":"2026/06/30 12:34:56 INFO  : Working/error: notes.txt"}"#,
        r#"{"stream":"stdout","raw":"ERROR : ignored output"}"#,
        r#"{"stream":"manager","raw":"ERROR : ignored annotation"}"#,
    ].map(str::to_owned);
    assert_eq!(
        run_log_summary(&lines).0,
        [
            "Failed to create file system",
            "Projects/example.bin: Failed to copy (2 occurrences)",
            "unknown flag: --example",
        ]
    );
}

fn load_recovery_checklist(state: &mut WorkerState, mapping_id: &MappingId) {
    let Some(mgr) = &state.mgr else {
        return;
    };
    match mgr.inspect_recovery(mapping_id.clone()) {
        Ok(report) => {
            let has_ambiguous_case = report.open_cases.iter().any(|c| {
                c.case.reason_kind == "orphan_ambiguous"
                    || (matches!(
                        c.case.reason_kind.as_str(),
                        "orphan_running" | "shutdown_timeout"
                    ) && c.orphan_still_alive != Some(false))
            });
            let orphan_alive = if report.open_cases.is_empty() {
                Some(false)
            } else if report
                .open_cases
                .iter()
                .any(|c| c.orphan_still_alive == Some(true))
            {
                Some(true)
            } else if report.open_cases.iter().any(|c| {
                c.case.reason_kind == "orphan_ambiguous"
                    || (matches!(
                        c.case.reason_kind.as_str(),
                        "orphan_running" | "shutdown_timeout"
                    ) && c.orphan_still_alive.is_none())
                    || (c.case.orphan_pid.is_some() && c.orphan_still_alive.is_none())
            }) {
                None
            } else {
                Some(false)
            };
            let archive_case = report
                .open_cases
                .iter()
                .find(|view| view.case.reason_kind == "archive_later");
            let first_case = archive_case.or_else(|| report.open_cases.first());
            let cause = first_case
                .map(|c| c.case.cause.clone())
                .unwrap_or_else(|| "Recovery review requested.".to_owned());
            let next_step = first_case
                .map(|c| c.case.next_step.clone())
                .unwrap_or_else(|| "Check the saved sync state before continuing.".to_owned());
            let latest_run_id = first_case.and_then(|c| c.case.run_id.clone());

            let recovery_copies = match latest_run_id.as_ref().filter(|_| archive_case.is_none()) {
                Some(rid) => match mgr.list_recovery_copies(rid) {
                    Ok(list) => list
                        .into_iter()
                        .map(|c| RecoveryCopyItem {
                            side_label: match c.side {
                                RecoveryCopySide::Local => "On this Mac".to_owned(),
                                RecoveryCopySide::Remote => "Local destination recovery".to_owned(),
                            },
                            is_remote: c.side == RecoveryCopySide::Remote,
                            relative_path: c.relative_path,
                            size_label: format_bytes(c.size_bytes),
                        })
                        .collect(),
                    Err(err) => {
                        state.action_error =
                            Some(format!("Could not read recovery copies: {}", err.cause()));
                        Vec::new()
                    }
                },
                None => Vec::new(),
            };

            state.recovery_checklist = Some(RecoveryChecklistData {
                mapping_id: mapping_id.clone(),
                inspected: true,
                is_paused: report.state.intent == Intent::Paused,
                orphan_alive,
                has_ambiguous_case,
                has_lock_file: report.has_lock_file,
                workdir_files: report.workdir_files,
                cause,
                next_step,
                latest_run_id,
                recovery_copies,
                identities_verified: report.identities_verified,
                identity_check_detail: report.identity_check_detail,
            });
        }
        Err(err) => {
            state.action_error = Some(format!("{} {}", err.cause(), err.next_step()));
        }
    }
}

fn load_mapping_into_wizard(
    state: &mut WorkerState,
    mapping_id: &MappingId,
    requested_step: WizardStep,
) -> bool {
    let Some(mgr) = &state.mgr else {
        return false;
    };
    let Ok(records) = mgr.list_mappings_records() else {
        return false;
    };
    let Some(rec) = records.into_iter().find(|m| &m.id == mapping_id) else {
        return false;
    };

    // Reset wizard cleanly before populating from `rec` so prior draft exclusions
    // never leak into a resumed draft or Finish Setup session (HIGH #1).
    let mut wizard = default_real_wizard();
    wizard.suggest_exclusions = false;
    wizard.editing_mapping_id = Some(rec.id.clone());
    wizard.selected_account = rec.account_id.clone();
    wizard.selected_folder = rec.collection.display_name().to_owned();
    wizard.local_path = rec
        .local_binding
        .resolved_path()
        .to_string_lossy()
        .into_owned();
    wizard.remote_folder_path = if rec.remote_endpoint_kind == "local_dir" {
        Some(rec.remote_endpoint_value.clone())
    } else {
        None
    };
    wizard.local_recovery_path = rec.local_recovery_root.to_string_lossy().into_owned();
    wizard.cloud_recovery_path = rec.cloud_recovery_path.clone();
    wizard.archived_originals_root = rec.archived_originals_root;
    wizard.archive_choices = rec
        .archive_folders
        .into_iter()
        .map(|(name, choice)| (name, ArchiveChoice::new(choice.origin)))
        .collect();

    let default_pats: BTreeSet<&str> = DEFAULT_EXCLUSIONS.iter().map(|d| d.pattern).collect();
    let mut restored_excluded_subs = BTreeSet::new();
    for excl in &rec.exclusions {
        if default_pats.contains(excl.as_str()) {
            continue;
        }
        if excl.starts_with('/')
            && excl.ends_with("/**")
            && !excl
                .trim_end_matches("/**")
                .contains(['*', '?', '[', ']', '{', '}'])
        {
            let sub_name = excl
                .trim_start_matches('/')
                .trim_end_matches("/**")
                .to_owned();
            if !sub_name.is_empty() && !sub_name.contains('/') {
                restored_excluded_subs.insert(sub_name);
                continue;
            }
        }
        wizard.custom_patterns.push(excl.clone());
    }
    // Seed placeholder unchecked depth-1 nodes so `recompute_real_wizard_inventory` preserves them.
    for name in restored_excluded_subs {
        wizard.subfolders.push(SubfolderNode {
            id: name.clone(),
            name,
            depth: 1,
            has_children: false,
            size_gb: 0.0,
            size_label: "Unknown".to_owned(),
            included: false,
        });
    }

    if rec.remote_endpoint_kind == "drive_remote" {
        wizard.drive_collection = Some(rec.collection.clone());
    }
    let snapshot = mgr.snapshot();
    reset_wizard_inventory(state);
    cancel_folder_size(state);
    clear_cloud_catalog(state);
    state.wizard = wizard;
    state.filter_preview = None;
    state.first_sync_started_at = None;
    if requested_step == WizardStep::Subfolders {
        state.wizard.changing_subfolders = true;
        state.wizard.step = WizardStep::Subfolders;
        if let Some(mapping) = snapshot.mappings.iter().find(|m| &m.id == mapping_id) {
            state.wizard.volume_name.clone_from(&mapping.volume_name);
            state.wizard.volume_free_bytes = mapping.volume_space.map(|space| space.free_bytes);
        }
        if let Some(path) = state.wizard.remote_folder_path.as_deref()
            && let Ok(inventory) = inspect_local_endpoint_detailed(
                Path::new(path),
                &rec.collection,
                &sync_core::default_exclusion_patterns(),
            )
        {
            set_subfolder_inventory(&mut state.wizard, &inventory);
        }
    } else {
        state.wizard.step = requested_step;
        request_wizard_check(
            state,
            WizardCheckKind::Inventory {
                save: false,
                resume: true,
            },
            requested_step,
            "Checking disk and free space…",
        );
    }
    true
}

fn prepare_checked_draft(
    mgr: &SyncManager,
    wizard: &WizardDraft,
    id: &MappingId,
    control: &ProcessControl,
    explicit: bool,
) -> Option<Result<PreparedDraft, ManagerError>> {
    let cmd = match build_mapping_command(wizard, id.clone()) {
        Ok(cmd) => cmd,
        Err(err) => {
            return explicit.then_some(Err(ManagerError::PreflightRejected {
                cause: err,
                next_step: String::new(),
            }));
        }
    };
    if mgr
        .snapshot()
        .mappings
        .iter()
        .any(|mapping| mapping.id == cmd.id && mapping.readiness != Readiness::Unconfigured)
    {
        return explicit.then(|| {
            Err(ManagerError::PreflightRejected {
                cause: format!(
                    "Mapping `{}` is already configured and cannot be overwritten as a draft.",
                    cmd.id
                ),
                next_step: String::new(),
            })
        });
    }
    Some(mgr.prepare_draft_mapping(cmd, wizard.archive_choices.clone(), control))
}

fn commit_checked_draft(state: &mut WorkerState, prepared: Result<PreparedDraft, String>) -> bool {
    let Some(mgr) = &state.mgr else { return false };
    match prepared.and_then(|draft| mgr.commit_prepared_draft(draft).map_err(manager_error_text)) {
        Ok(accepted) => {
            if let CommandOutcome::DraftSaved { mapping_id } = accepted.outcome {
                state.wizard.editing_mapping_id = Some(mapping_id);
            }
            true
        }
        Err(error) => {
            state.action_error = Some(error);
            false
        }
    }
}

fn manager_error_text(error: ManagerError) -> String {
    format!("{} {}", error.cause(), error.next_step())
        .trim_end()
        .to_owned()
}

fn request_wizard_check(
    state: &mut WorkerState,
    mut kind: WizardCheckKind,
    mut previous_step: WizardStep,
    label: &str,
) {
    let coalesce = matches!(
        kind,
        WizardCheckKind::Inventory {
            save: false,
            resume: false
        }
    ) && state
        .requested_wizard_check
        .as_ref()
        .is_some_and(|request| matches!(request.kind, WizardCheckKind::Inventory { .. }));
    if coalesce {
        let request = state
            .requested_wizard_check
            .as_ref()
            .expect("inventory request exists");
        kind = request.kind.clone();
        previous_step = request.previous_step;
    } else {
        cancel_wizard_check(state);
    }
    state.next_wizard_check += 1;
    let creating_folder = matches!(kind, WizardCheckKind::CreateFolder(_));
    if !coalesce {
        state.wizard.transition_check = Some(if creating_folder {
            WizardCheck::creating_folder()
        } else {
            WizardCheck::new(label)
        });
    }
    state.wizard.location_check_pending = matches!(
        kind,
        WizardCheckKind::Inventory { .. } | WizardCheckKind::StartFirstSync
    );
    if let Some(check) = &mut state.wizard.transition_check {
        check.saving_draft = matches!(kind, WizardCheckKind::SaveDraft);
        let rechecking_recovery = state.wizard.step == WizardStep::Recovery
            && previous_step == WizardStep::Recovery
            && matches!(kind, WizardCheckKind::Inventory { .. });
        check.keep_content = creating_folder
            || rechecking_recovery
            || (!check.saving_draft
                && (coalesce
                    || previous_step == state.wizard.step
                    || state.wizard.step == WizardStep::Subfolders)
                && matches!(
                    state.wizard.step,
                    WizardStep::Location | WizardStep::Subfolders
                ));
    }
    if matches!(kind, WizardCheckKind::Catalog) {
        clear_cloud_catalog(state);
    }
    state.requested_wizard_check = Some(RequestedWizardCheck {
        generation: state.next_wizard_check,
        kind,
        previous_step,
    });
}

fn wizard_check_matches(state: &WorkerState, generation: u64) -> bool {
    state
        .requested_wizard_check
        .as_ref()
        .is_some_and(|request| request.generation == generation)
}

fn wizard_progress_matches(state: &WorkerState, generation: u64) -> bool {
    state.requested_wizard_check.is_some()
        && state
            .running_wizard_check
            .as_ref()
            .is_some_and(|job| job.generation == generation && job.control.check().is_ok())
}

fn reset_wizard_inventory(state: &mut WorkerState) {
    cancel_wizard_check(state);
    state.wizard_inventory = Arc::default();
}

fn cancel_wizard_check(state: &mut WorkerState) {
    if state.requested_wizard_check.take().is_some() {
        state.wizard.transition_check = None;
        state.wizard.location_check_pending = false;
        if let Some(job) = &state.running_wizard_check {
            job.control.cancel();
        }
    }
}

fn finish_wizard_worker(state: &mut WorkerState) {
    cancel_wizard_check(state);
    if let Some(job) = state.running_wizard_check.take() {
        let _ = job.worker.join();
    }
}

fn start_wizard_check(state: &mut WorkerState) {
    if state.running_wizard_check.is_some() || drive_size_holds_wizard_account(state) {
        return;
    }
    let (Some(request), Some(mgr)) = (&state.requested_wizard_check, state.mgr.clone()) else {
        return;
    };
    let generation = request.generation;
    let kind = request.kind.clone();
    let id = wizard_mapping_id(state);
    let mut wizard = state.wizard.clone();
    wizard.transition_check = None;
    wizard.location_check_pending = false;
    let parent = state
        .local_account_parents
        .get(&wizard.selected_account)
        .cloned();
    let control = ProcessControl::default();
    let worker_control = control.clone();
    let inbox = state.inbox.clone();
    let cache = Arc::clone(&state.wizard_inventory);
    let worker = thread::spawn(move || {
        let name = Path::new(&wizard.local_path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| wizard.selected_folder.clone());
        let counting_label = format!("Counting files in {name}…");
        let mut last_progress = None::<(&str, Instant)>;
        let mut progress = |phase| {
            let (label, count) = match phase {
                PreflightPhase::Drive => ("Checking the Google Drive folder…", 0),
                PreflightPhase::Local(count) => (counting_label.as_str(), count),
                PreflightPhase::LocalDestination => ("Checking the destination folder…", 0),
                PreflightPhase::Archives => ("Checking folders selected for archiving…", 0),
                PreflightPhase::MacChecksums(count) => {
                    ("Checking file contents on this Mac…", count)
                }
                PreflightPhase::DriveChecksums(count) => {
                    ("Checking Google Drive checksums…", count)
                }
            };
            if count > 0 && !count.is_multiple_of(256) {
                return;
            }
            let now = Instant::now();
            if last_progress.is_none_or(|(last, at)| {
                last != label || now.duration_since(at) >= Duration::from_millis(250)
            }) {
                last_progress = Some((label, now));
                inbox.push_cmd(WorkerCmd::WizardProgress(
                    generation,
                    label.to_owned(),
                    count,
                ));
            }
        };

        let mut check = || -> Result<WizardCheckResult, ManagerError> {
            match kind {
                WizardCheckKind::Catalog => {
                    let result = read_wizard_catalog(
                        Some(&mgr),
                        &wizard,
                        parent.as_deref(),
                        &worker_control,
                    );
                    Ok(WizardCheckResult::Catalog(wizard_check_result(result)?))
                }
                WizardCheckKind::CreateFolder(ref name) => Ok(WizardCheckResult::CreateFolder(
                    mgr.create_collection_folder(&wizard.selected_account, name.trim()),
                )),
                WizardCheckKind::Inventory { .. } | WizardCheckKind::StartFirstSync => {
                    let mut checked = wizard.clone();
                    recompute_wizard_inventory(
                        &mut checked,
                        Some(&mgr),
                        &id,
                        &worker_control,
                        &mut progress,
                        &mut cache.lock().unwrap(),
                    )?;
                    if checked.step == WizardStep::Review
                        && checked.review_scenario == ReviewScenario::BothPopulated
                        && checked.adoption_review.is_none()
                        && checked.location_valid()
                        && checked.recovery_valid()
                        && matches!(kind, WizardCheckKind::Inventory { .. })
                        && let Ok(command) = build_mapping_command(&checked, id.clone())
                    {
                        inbox.push_cmd(WorkerCmd::WizardProgress(
                            generation,
                            "Comparing file contents…".into(),
                            0,
                        ));
                        checked.adoption_review = Some(Arc::new(mgr.compare_for_adoption(
                            &command,
                            &worker_control,
                            &mut progress,
                        )?));
                    }
                    if matches!(kind, WizardCheckKind::StartFirstSync) {
                        let mapping = if first_sync_check_error(&checked).is_none() {
                            match build_mapping_command(&checked, id.clone()) {
                                Ok(cmd) => Some(wizard_check_result(
                                    mgr.prepare_first_sync_mapping(
                                        cmd,
                                        checked.checked_archives.clone(),
                                        &worker_control,
                                        &mut cache.lock().unwrap(),
                                    )
                                    .map(|mapping| (id.clone(), mapping)),
                                )?),
                                Err(error) => Some(Err(error)),
                            }
                        } else {
                            None
                        };
                        return Ok(WizardCheckResult::StartFirstSync {
                            wizard: Box::new(checked),
                            mapping,
                        });
                    }
                    let mut prepared = None;
                    if let WizardCheckKind::Inventory { save, resume } = kind {
                        if save && worker_control.check().is_ok() {
                            if checked.drive_collection.is_some() && !checked.local_path.is_empty()
                            {
                                inbox.push_cmd(WorkerCmd::WizardProgress(
                                    generation,
                                    "Saving the draft…".into(),
                                    0,
                                ));
                            }
                            prepared =
                                prepare_checked_draft(&mgr, &checked, &id, &worker_control, false)
                                    .map(wizard_check_result)
                                    .transpose()?;
                        }
                        if resume && !checked.can_visit_step(checked.step) {
                            checked.step = WizardStep::Location;
                        }
                    }
                    Ok(WizardCheckResult::Inventory(Box::new(checked), prepared))
                }
                WizardCheckKind::SaveDraft => {
                    let prepared = prepare_checked_draft(&mgr, &wizard, &id, &worker_control, true)
                        .expect("explicit draft preparation always returns a result");
                    Ok(WizardCheckResult::SaveDraft(wizard_check_result(prepared)?))
                }
                WizardCheckKind::FilterPreview => {
                    let result = mgr.propose_filter_change_controlled(
                        &id,
                        wizard.extra_exclusions(),
                        &worker_control,
                        &mut progress,
                    );
                    Ok(WizardCheckResult::FilterPreview(wizard_check_result(
                        result.map(Box::new),
                    )?))
                }
            }
        };
        let mut last_wait = None;
        let result = loop {
            if worker_control.check().is_err() {
                break None;
            }
            match check() {
                Ok(result) => break worker_control.check().is_ok().then_some(Box::new(result)),
                Err(ManagerError::AccountBusy { .. }) => {
                    wait_for_wizard_account(
                        &mgr,
                        &wizard.selected_account,
                        &inbox,
                        generation,
                        &mut last_wait,
                    );
                }
                Err(error) => {
                    // Inventory reports validation errors inline. Any remaining error belongs to the check itself.
                    break Some(Box::new(WizardCheckResult::Error(error.into())));
                }
            }
        };
        inbox.push_cmd(WorkerCmd::WizardChecked(generation, result));
    });
    state.running_wizard_check = Some(RunningWizardCheck {
        generation,
        control,
        worker,
    });
}

fn start_archive_suggestions(state: &mut WorkerState) {
    if state.archive_suggestion_worker.is_some() {
        return;
    }
    let (Some(mgr), Some(request)) = (state.mgr.clone(), state.archive_suggestion_request.take())
    else {
        return;
    };
    let control = ProcessControl::default();
    let scan_control = control.clone();
    let inbox = state.inbox.clone();
    let worker = thread::spawn(move || {
        let result = match request {
            ArchiveDetailRequest::List {
                mapping_id,
                refresh,
            } => mgr
                .archive_folder_listing(&mapping_id, refresh, &scan_control)
                .map(ArchiveDetailResult::List),
            ArchiveDetailRequest::Review {
                mapping_id,
                folder,
                originals,
            } => mgr
                .preview_archive_later_controlled(
                    &mapping_id,
                    &folder,
                    originals.as_deref(),
                    &scan_control,
                )
                .map(|review| ArchiveDetailResult::Review(Box::new(review))),
        };
        inbox.push_cmd(WorkerCmd::ArchiveDetailChecked(
            result.map_err(|error| error.cause()),
        ));
    });
    state.archive_suggestion_worker = Some((control, worker));
}

fn finish_archive_suggestions(state: &mut WorkerState) {
    state.archive_suggestion_request = None;
    state.archive_suggestions = None;
    state.archive_review = None;
    if let Some((control, worker)) = state.archive_suggestion_worker.take() {
        control.cancel();
        let _ = worker.join();
    }
}

fn wizard_check_result<T>(
    result: Result<T, ManagerError>,
) -> Result<Result<T, String>, ManagerError> {
    match result {
        Err(error @ (ManagerError::AccountBusy { .. } | ManagerError::GoogleSignIn(_))) => {
            Err(error)
        }
        result => Ok(result.map_err(manager_error_text)),
    }
}

fn waiting_for_account(mgr: &SyncManager, account: &AccountId) -> (String, Option<MappingId>) {
    if let Some(mapping) = mgr.snapshot().mappings.iter().find(|mapping| {
        &mapping.account_id == account
            && matches!(mapping.execution, Execution::Running | Execution::Stopping)
    }) {
        return (
            format!(
                "Waiting for “{}” to finish syncing (it uses the same Google Drive account)…",
                mapping.display_name
            ),
            Some(mapping.id.clone()),
        );
    }
    (
        "Waiting for the Google Drive account to become available…".to_owned(),
        None,
    )
}

fn wait_for_wizard_account(
    mgr: &SyncManager,
    account: &AccountId,
    inbox: &WorkerInbox,
    generation: u64,
    last_wait: &mut Option<(String, Option<MappingId>)>,
) {
    let waiting = waiting_for_account(mgr, account);
    if last_wait.as_ref() != Some(&waiting) {
        inbox.push_cmd(WorkerCmd::WizardWaiting(
            generation,
            waiting.0.clone(),
            waiting.1.clone(),
        ));
        *last_wait = Some(waiting);
    }
    // The terminal run snapshot can precede release of the account lock.
    thread::sleep(Duration::from_millis(500));
}

fn allocate_unique_mapping_id(state: &WorkerState, folder: &str) -> MappingId {
    let base = sanitize_id(folder);
    let existing: BTreeSet<String> = state
        .mgr
        .as_ref()
        .map(|m| {
            m.snapshot()
                .mappings
                .iter()
                .map(|x| x.id.as_str().to_owned())
                .collect()
        })
        .unwrap_or_default();
    if !existing.contains(&base) {
        return MappingId::new(base);
    }
    for suffix in 2u32..=9999 {
        let cand = format!("{base}-{suffix}");
        if !existing.contains(&cand) {
            return MappingId::new(cand);
        }
    }
    MappingId::new(format!("{base}-{}", chrono::Utc::now().timestamp_millis()))
}

fn wizard_mapping_id(state: &WorkerState) -> MappingId {
    state
        .wizard
        .editing_mapping_id
        .clone()
        .unwrap_or_else(|| allocate_unique_mapping_id(state, state.wizard.selected_folder.trim()))
}

fn update_wizard_recovery_default(state: &mut WorkerState) {
    let draft = &mut state.wizard;
    if draft.editing_mapping_id.is_some() || draft.local_recovery_overridden {
        return;
    }
    let local = Path::new(&draft.local_path);
    draft.local_recovery_default_notice = None;
    let preferred = state
        .mgr
        .as_ref()
        .map(|mgr| mgr.suggest_local_recovery_folder(local));
    let path = match preferred {
        Some(Ok(Some(path))) => Some(path),
        Some(Err(err)) => {
            draft.local_recovery_default_notice = Some(format!(
                "{} Using the usual recovery location beside the synced folder.",
                err.cause(),
            ));
            default_local_recovery_path(local)
        }
        _ => default_local_recovery_path(local),
    };
    let path = path
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    if draft.local_recovery_path != path {
        draft.local_recovery_path = path;
        draft.local_recovery_volume = None;
    }
}

fn build_mapping_command(
    wizard: &WizardDraft,
    mapping_id: MappingId,
) -> Result<AddMappingCommand, String> {
    let folder = wizard.selected_folder.trim();
    let local_str = wizard.local_path.trim();
    let remote_str = wizard
        .remote_folder_path
        .as_deref()
        .map(str::trim)
        .unwrap_or("");
    if folder.is_empty() || local_str.is_empty() || !wizard.has_cloud_folder() {
        return Err(
            "Choose a folder in Data, a local folder on this Mac, and a recovery folder first."
                .to_owned(),
        );
    }
    let local_rec = if wizard.local_recovery_path.trim().is_empty() {
        default_local_recovery_path(Path::new(local_str))
            .ok_or_else(|| "Choose a local folder inside a mounted volume.".to_owned())?
    } else {
        PathBuf::from(wizard.local_recovery_path.trim())
    };
    if let Some(collection) = &wizard.drive_collection {
        let mut cmd = AddMappingCommand::drive(
            mapping_id,
            wizard.selected_account.clone(),
            collection.clone(),
            PathBuf::from(local_str),
            local_rec,
        )
        .map_err(|err| format!("{} {}", err.cause(), err.next_step()))?;
        cmd.extra_exclusions = wizard.extra_exclusions();
        cmd.archived_originals_root = wizard.selected_archived_originals_root();
        return Ok(cmd);
    }
    let remote_rec = if wizard.cloud_recovery_path.trim().is_empty() {
        PathBuf::from(remote_str)
            .parent()
            .ok_or_else(|| "Choose a valid destination folder.".to_owned())?
            .join("FolderSyncRecovery-Remote")
            .join(mapping_id.as_str())
    } else {
        PathBuf::from(wizard.cloud_recovery_path.trim())
    };
    let mut cmd = AddMappingCommand::local_fixture(
        mapping_id,
        wizard.selected_account.clone(),
        format!("Data/{folder}"),
        PathBuf::from(local_str),
        PathBuf::from(remote_str),
        local_rec,
        remote_rec,
    )
    .map_err(|err| format!("{} {}", err.cause(), err.next_step()))?;

    cmd.extra_exclusions = wizard.extra_exclusions();
    cmd.archived_originals_root = wizard.selected_archived_originals_root();
    Ok(cmd)
}

fn clear_cloud_catalog(state: &mut WorkerState) {
    state.cloud_catalog.clear();
    state.skipped_cloud_folders.clear();
    state.cloud_catalog_error = None;
}

fn refresh_real_catalog(state: &mut WorkerState) {
    request_wizard_check(
        state,
        WizardCheckKind::Catalog,
        state.wizard.step,
        "Loading folders from the account…",
    );
}

fn apply_catalog(state: &mut WorkerState, result: Result<WizardCatalog, String>) {
    match result {
        Ok((items, skipped)) => {
            state.cloud_catalog = items;
            state.skipped_cloud_folders = skipped;
        }
        Err(error) => state.cloud_catalog_error = Some(error),
    }
}

fn read_wizard_catalog(
    mgr: Option<&SyncManager>,
    wizard: &WizardDraft,
    parent: Option<&Path>,
    control: &ProcessControl,
) -> Result<WizardCatalog, ManagerError> {
    let Some(parent) = parent else {
        let Some(mgr) = mgr else {
            return Ok((Vec::new(), Vec::new()));
        };
        let listing =
            mgr.list_collection_candidates_controlled(&wizard.selected_account, control)?;
        let items = listing
            .candidates
            .into_iter()
            .map(|candidate| drive_candidate(Some(mgr), wizard, candidate))
            .collect();
        return Ok((items, listing.skipped));
    };
    let existing_mappings = mgr
        .map(|m| m.snapshot().mappings.clone())
        .unwrap_or_default();

    let Ok(entries) = fs::read_dir(parent) else {
        return Err(ManagerError::Io {
            cause: "Can’t read the local test account folder.".to_owned(),
            next_step: "Check that the account folder is accessible.".to_owned(),
        });
    };
    let check_canceled = || {
        control.check().map_err(|error| ManagerError::Io {
            cause: error.to_string(),
            next_step: String::new(),
        })
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        check_canceled()?;
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let dummy_col = CloudCollection {
            display_path: format!("Data/{name}"),
            folder_id: format!("local-col-Data_{name}"),
            ancestor_ids: vec!["local-root".to_owned()],
        };
        let inv =
            inspect_local_endpoint_with_progress(&path, &dummy_col, &BTreeSet::new(), &mut |_| {
                check_canceled()
            })
            .ok();
        let used_by_other = path.join(ACCESS_MARKER_FILENAME).is_file();
        let on_this_mac = existing_mappings
            .iter()
            .find(|m| {
                m.account_id == wizard.selected_account
                    && Some(&m.id) != wizard.editing_mapping_id.as_ref()
                    && m.display_name.eq_ignore_ascii_case(&name)
            })
            .map(|m| m.volume_name.clone());
        items.push(CloudFolderCandidate {
            name,
            collection: None,
            size: inv.map_or_else(
                || FolderSize::Failed {
                    cause: "Can’t check this test folder.".to_owned(),
                },
                |inv| FolderSize::Known {
                    bytes: inv.total_bytes,
                    files: Some(inv.file_count as u64),
                    measured_at: None,
                },
            ),
            on_this_mac,
            used_by_other_computer: used_by_other,
        });
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((items, Vec::new()))
}

fn apply_created_folder(
    state: &mut WorkerState,
    result: Result<CollectionCandidate, ManagerError>,
) {
    match result {
        Ok(candidate) => {
            let item = drive_candidate(state.mgr.as_deref(), &state.wizard, candidate);
            state.cloud_catalog.push(item.clone());
            state.cloud_catalog.sort_by(|a, b| a.name.cmp(&b.name));
            select_cloud_folder(state, item);
        }
        Err(ManagerError::AccountBusy { .. }) => {
            if let Some(mgr) = &state.mgr {
                let (waiting, _) = waiting_for_account(mgr, &state.wizard.selected_account);
                state.status_notice = Some(format!(
                    "{waiting} Try again when the account is available."
                ));
            }
        }
        Err(err) => record_action_issue(state, err.into()),
    }
}

fn drive_candidate(
    mgr: Option<&SyncManager>,
    wizard: &WizardDraft,
    candidate: CollectionCandidate,
) -> CloudFolderCandidate {
    let on_this_mac = mgr.and_then(|mgr| {
        mgr.snapshot()
            .mappings
            .iter()
            .find(|mapping| {
                mapping.collection_folder_id == candidate.collection.folder_id
                    && Some(&mapping.id) != wizard.editing_mapping_id.as_ref()
            })
            .map(|mapping| format!("On {}", mapping.volume_name))
    });
    CloudFolderCandidate {
        name: candidate.name,
        collection: Some(candidate.collection),
        size: FolderSize::Unmeasured,
        on_this_mac,
        used_by_other_computer: false,
    }
}

fn select_cloud_folder(state: &mut WorkerState, candidate: CloudFolderCandidate) {
    let same_folder = state.wizard.selected_folder == candidate.name
        && state.wizard.drive_collection == candidate.collection;
    if same_folder && candidate.size == FolderSize::Calculating {
        return;
    }
    cancel_wizard_check(state);
    cancel_folder_size(state);
    if !same_folder {
        state.wizard.reset_suggestions();
        state.wizard.subfolders.clear();
        state.wizard.reset_archive_choices();
    }
    state.wizard.selected_folder = candidate.name;
    state.wizard.drive_collection = candidate.collection;
    state.wizard.remote_folder_path = state
        .local_account_parents
        .get(&state.wizard.selected_account)
        .map(|parent| {
            parent
                .join(&state.wizard.selected_folder)
                .to_string_lossy()
                .into_owned()
        });
    if let Some(collection) = &state.wizard.drive_collection {
        let remote = state
            .mgr
            .as_ref()
            .and_then(|mgr| mgr.list_accounts().ok())
            .and_then(|accounts| {
                accounts
                    .into_iter()
                    .find(|acct| acct.id == state.wizard.selected_account)
            })
            .map_or_else(
                || state.wizard.selected_account.to_string(),
                |acct| acct.remote_name,
            );
        state.wizard.cloud_recovery_path = format!("{remote}:Recovery/{}", collection.folder_id);
        state.requested_folder_size = Some(collection.folder_id.clone());
        if let Some(item) = state
            .cloud_catalog
            .iter_mut()
            .find(|item| item.name == state.wizard.selected_folder)
        {
            item.size = FolderSize::Calculating;
        }
        update_folder_size(state);
    }
    invalidate_wizard_confirmation(&mut state.wizard);
}

fn cancel_folder_size(state: &mut WorkerState) {
    state.requested_folder_size = None;
    if let Some(pending) = &mut state.pending_folder_size
        && !pending.canceled
    {
        pending.handle.cancel();
        pending.canceled = true;
    }
    for item in &mut state.cloud_catalog {
        if item.size == FolderSize::Calculating {
            item.size = FolderSize::Unmeasured;
        }
    }
}

fn drive_size_holds_wizard_account(state: &WorkerState) -> bool {
    state
        .pending_folder_size
        .as_ref()
        .is_some_and(|pending| pending.account == state.wizard.selected_account)
}

fn update_folder_size(state: &mut WorkerState) {
    let Some(mgr) = state.mgr.clone() else { return };
    if let Some(pending) = &state.pending_folder_size {
        let snapshot = mgr.snapshot();
        let Some(result) = snapshot.folder_sizes.iter().find(|size| {
            size.account_id == pending.account
                && size.folder_id == pending.folder_id
                && size.status != FolderSizeStatus::Calculating
        }) else {
            return;
        };
        let pending = state.pending_folder_size.take().expect("size was pending");
        if !pending.canceled && pending.account == state.wizard.selected_account {
            set_folder_size(state, &pending.folder_id, project_folder_size(&mgr, result));
        }
    }

    let Some(folder_id) = state.requested_folder_size.take() else {
        return;
    };
    let account = state.wizard.selected_account.clone();
    match mgr.request_folder_size(&account, &folder_id) {
        Ok(handle) => {
            let snapshot = mgr.snapshot();
            if let Some(result) = snapshot.folder_sizes.iter().find(|size| {
                size.account_id == account
                    && size.folder_id == folder_id
                    && size.status != FolderSizeStatus::Calculating
            }) {
                set_folder_size(state, &folder_id, project_folder_size(&mgr, result));
            } else {
                state.pending_folder_size = Some(PendingFolderSize {
                    account,
                    folder_id,
                    handle,
                    canceled: false,
                });
            }
        }
        Err(err) => set_folder_size(state, &folder_id, FolderSize::Failed { cause: err.cause() }),
    }
}

fn set_folder_size(state: &mut WorkerState, id: &str, size: FolderSize) {
    if let Some(item) = state.cloud_catalog.iter_mut().find(|item| {
        item.collection
            .as_ref()
            .is_some_and(|collection| collection.folder_id == id)
    }) {
        item.size = size;
    }
}

fn project_folder_size(mgr: &SyncManager, result: &FolderSizeSnapshot) -> FolderSize {
    match &result.status {
        FolderSizeStatus::Calculating => FolderSize::Calculating,
        FolderSizeStatus::AccountBusy => {
            FolderSize::WaitingForAccount(waiting_for_account(mgr, &result.account_id).0)
        }
        FolderSizeStatus::Known { bytes, files } => FolderSize::Known {
            bytes: *bytes,
            files: Some(*files),
            measured_at: Some(
                result
                    .updated_at
                    .with_timezone(&chrono::Local)
                    .format("%H:%M")
                    .to_string(),
            ),
        },
        FolderSizeStatus::Failed { cause } => FolderSize::Failed {
            cause: cause.clone(),
        },
    }
}

/// Runs the manager's single preflight preview function so wizard checks and
/// actual initialization preflight always agree (HIGH #2).
fn set_subfolder_inventory(
    wizard: &mut WizardDraft,
    source: &sync_manager::DetailedEndpointInventory,
) {
    let omitted = wizard.excluded_names();
    let rooted_total = source.total_bytes.saturating_add(
        source
            .subfolders
            .iter()
            .filter(|sub| omitted.contains(&sub.name) && !wizard.changing_subfolders)
            .map(|sub| sub.total_bytes)
            .fold(0, u64::saturating_add),
    );
    let mut nodes = vec![SubfolderNode {
        id: "root".to_owned(),
        name: wizard.selected_folder.clone(),
        depth: 0,
        has_children: !source.subfolders.is_empty(),
        included: true,
        size_gb: rooted_total as f64 / 1_000_000_000.0,
        size_label: format_bytes(rooted_total),
    }];
    nodes.extend(source.subfolders.iter().map(|sub| SubfolderNode {
        id: sub.relative_path.clone(),
        name: sub.name.clone(),
        depth: 1,
        has_children: sub.has_children,
        included: !omitted.contains(&sub.name),
        size_gb: sub.total_bytes as f64 / 1_000_000_000.0,
        size_label: format_bytes(sub.total_bytes),
    }));
    nodes.extend(
        wizard
            .subfolders
            .iter()
            .filter(|node| {
                node.depth == 1
                    && !node.included
                    && !source.subfolders.iter().any(|sub| sub.name == node.name)
            })
            .cloned(),
    );
    wizard.subfolders = nodes;
}

fn refresh_wizard_inventory(state: &mut WorkerState) {
    if !state.wizard.local_path.is_empty() {
        request_wizard_check(
            state,
            WizardCheckKind::Inventory {
                save: false,
                resume: false,
            },
            state.wizard.step,
            "Checking disk and free space…",
        );
    } else {
        cancel_wizard_check(state);
        recompute_real_wizard_inventory(state);
    }
}

fn recompute_real_wizard_inventory(state: &mut WorkerState) {
    if !state.wizard.local_path.is_empty()
        && state.wizard.drive_collection.is_some()
        && drive_size_holds_wizard_account(state)
    {
        state.wizard.location_check_pending = true;
        return;
    }
    let id = wizard_mapping_id(state);
    let result = recompute_wizard_inventory(
        &mut state.wizard,
        state.mgr.as_deref(),
        &id,
        &ProcessControl::default(),
        &mut |_| {},
        &mut WizardInventoryCache::default(),
    );
    if let Err(error) = result {
        state.status_notice = Some(manager_error_text(error));
        state.wizard.location_check_pending = true;
    }
}

fn recompute_wizard_inventory(
    wizard: &mut WizardDraft,
    mgr: Option<&SyncManager>,
    id: &MappingId,
    control: &ProcessControl,
    progress: &mut impl FnMut(PreflightPhase),
    cache: &mut WizardInventoryCache,
) -> Result<(), ManagerError> {
    let prior_archives = if wizard.step == WizardStep::Review {
        wizard.selected_archive_choices()
    } else {
        ArchiveChoices::new()
    };
    recompute_inventory_with_archives(wizard, mgr, id, control, progress, &prior_archives, cache)?;
    let selected = wizard.selected_archive_choices();
    if wizard.step == WizardStep::Review
        && !selected.is_empty()
        && selected != prior_archives
        && control.check().is_ok()
    {
        recompute_inventory_with_archives(wizard, mgr, id, control, progress, &selected, cache)?;
        if wizard.selected_archive_choices() != selected {
            wizard.archive_errors.push(
                "Folder contents changed during the archive check. Review the selection again."
                    .to_owned(),
            );
        }
    }
    Ok(())
}

fn recompute_inventory_with_archives(
    wizard: &mut WizardDraft,
    mgr: Option<&SyncManager>,
    id: &MappingId,
    control: &ProcessControl,
    progress: &mut impl FnMut(PreflightPhase),
    archive_choices: &ArchiveChoices,
    cache: &mut WizardInventoryCache,
) -> Result<(), ManagerError> {
    let mut loc_checks = Vec::new();
    let mut rec_checks = Vec::new();
    let trimmed_local = wizard.local_path.trim().to_owned();
    let local_path = PathBuf::from(&trimmed_local);

    wizard.location_check_pending = false;
    wizard.archive_errors.clear();
    wizard.checked_archives.clear();
    wizard.archive_required_bytes = 0;
    wizard.archive_holding_folder = None;
    wizard.volume_identity = None;
    wizard.local_recovery_volume = None;

    let volume_space = if trimmed_local.is_empty() {
        None
    } else {
        match detect_volume_identity(&local_path) {
            Ok(det) => {
                wizard.volume_name = det.display_name;
                wizard.volume_kind = det.identity.kind;
                wizard.volume_identity = Some(det.identity);
                wizard.volume_fs = det.filesystem;
                Some(det.space)
            }
            Err(err) => {
                wizard.volume_name = "unknown".to_owned();
                wizard.volume_fs = "unknown".to_owned();
                loc_checks.push(LocationCheck {
                    ok: false,
                    message: err.cause(),
                });
                None
            }
        }
    };
    wizard.volume_free_bytes = volume_space.map(|space| space.free_bytes);
    if let Some(space) = volume_space {
        wizard.volume_free_gb = space.free_bytes / 1_000_000_000;
        wizard.volume_total_gb = (space.total_bytes / 1_000_000_000).max(1);
    }

    let mut local_inv_res = None;
    let mut remote_inv_res = None;
    let mut layout_err = None;
    let mut preview_exclusions = wizard.extra_exclusions();
    if wizard.suggest_exclusions {
        // Apply candidates to the preview without saving absent patterns on the mapping.
        preview_exclusions.extend(
            SUGGESTED_EXCLUSIONS
                .iter()
                .filter(|entry| !wizard.dismissed_suggestions.contains(entry.pattern))
                .map(|entry| entry.pattern.to_owned()),
        );
    }

    if let Some(mgr) = mgr
        && let Ok(mut cmd) = build_mapping_command(wizard, id.clone())
    {
        cmd.extra_exclusions = preview_exclusions;
        let editing_id = wizard.editing_mapping_id.as_ref();
        match mgr.preflight_mapping_preview_cached(
            &cmd,
            editing_id,
            archive_choices,
            control,
            progress,
            cache,
        ) {
            Ok(preview) => {
                if let Ok(det) = preview.detected_volume {
                    wizard.volume_name = det.display_name;
                    wizard.volume_kind = det.identity.kind;
                    wizard.volume_identity = Some(det.identity);
                    wizard.volume_fs = det.filesystem;
                }
                layout_err = preview.layout_error;
                wizard.archive_errors = preview.archive_errors;
                wizard.checked_archives = preview.checked_archives;
                wizard.archive_required_bytes = preview.archive_required_bytes;
                wizard.archive_holding_folder = preview.archive_holding_folder;
                local_inv_res = Some(preview.local_inventory);
                remote_inv_res = Some(preview.remote_inventory);
            }
            Err(err @ ManagerError::AccountBusy { .. }) => return Err(err),
            Err(err) => {
                loc_checks.push(LocationCheck {
                    ok: false,
                    message: format!("Can't check setup: {}", err.cause()),
                });
            }
        }
    } else if !trimmed_local.is_empty() && loc_checks.is_empty() {
        // Destination not selected yet — still inspect local folder honestly (never swallow errors).
        let collection = CloudCollection {
            display_path: format!("Data/{}", wizard.selected_folder),
            folder_id: format!("local-col-Data_{}", wizard.selected_folder),
            ancestor_ids: vec!["local-root".to_owned()],
        };
        let mut exclusions = sync_core::default_exclusion_patterns();
        exclusions.extend(preview_exclusions);
        local_inv_res = Some(
            cache
                .inspect_local(&local_path, &collection, &exclusions, &mut |count| {
                    progress(PreflightPhase::Local(count));
                    control
                        .check()
                        .map_err(|err| ManagerError::PreflightRejected {
                            cause: err.to_string(),
                            next_step: "Check the folder again.".to_owned(),
                        })
                })
                .map_err(|e| e.cause()),
        );
    }

    // Never treat an unreadable folder as empty (HIGH #2).
    let local_ok = match &local_inv_res {
        Some(Ok(inv)) => {
            loc_checks.push(LocationCheck {
                ok: true,
                message: if inv.classification == SideClassification::HasData {
                    "Local folder exists and contains files.".to_owned()
                } else {
                    "Local folder exists and is empty.".to_owned()
                },
            });
            if let Some(mc) = &inv.marker_conflict {
                loc_checks.push(LocationCheck {
                    ok: false,
                    message: mc.clone(),
                });
            }
            if !inv.symlinks.is_empty() {
                loc_checks.push(LocationCheck {
                    ok: false,
                    message: format!(
                        "Local folder contains unsupported symbolic link(s): {}.",
                        inv.symlinks.join(", ")
                    ),
                });
            }
            if !inv.special_files.is_empty() {
                loc_checks.push(LocationCheck {
                    ok: false,
                    message: format!(
                        "Local folder contains unsupported special file(s): {}.",
                        inv.special_files.join(", ")
                    ),
                });
            }
            if let Some(first_name) = inv.name_findings.first() {
                loc_checks.push(LocationCheck {
                    ok: false,
                    message: first_name.clone(),
                });
            }
            Some(inv)
        }
        Some(Err(err)) => {
            loc_checks.push(LocationCheck {
                ok: false,
                message: format!("Can't check local folder: {err}"),
            });
            None
        }
        None => None,
    };

    let remote_ok = match &remote_inv_res {
        Some(Ok(inv)) => {
            if let Some(mc) = &inv.marker_conflict {
                loc_checks.push(LocationCheck {
                    ok: false,
                    message: mc.clone(),
                });
            }
            if !inv.symlinks.is_empty() {
                loc_checks.push(LocationCheck {
                    ok: false,
                    message: format!(
                        "Destination folder contains unsupported symbolic link(s): {}.",
                        inv.symlinks.join(", ")
                    ),
                });
            }
            if !inv.special_files.is_empty() {
                loc_checks.push(LocationCheck {
                    ok: false,
                    message: format!(
                        "Destination folder contains unsupported special file(s): {}.",
                        inv.special_files.join(", ")
                    ),
                });
            }
            if let Some(first_name) = inv.name_findings.first() {
                loc_checks.push(LocationCheck {
                    ok: false,
                    message: first_name.clone(),
                });
            }
            Some(inv)
        }
        Some(Err(err)) => {
            loc_checks.push(LocationCheck {
                ok: false,
                message: format!("Can't check destination folder: {err}"),
            });
            None
        }
        None => {
            if !trimmed_local.is_empty() && !wizard.has_cloud_folder() {
                loc_checks.push(LocationCheck {
                    ok: false,
                    message: "Choose a folder from the account before continuing.".to_owned(),
                });
            }
            None
        }
    };

    // Measure the available choices independently of the selection.
    if let Some(src_inv) = remote_ok
        .filter(|i| i.classification == SideClassification::HasData)
        .or(local_ok)
    {
        set_subfolder_inventory(wizard, src_inv);
    }
    wizard.archive_candidates = if wizard.changing_subfolders {
        Vec::new()
    } else {
        local_ok
            .map(|inventory| inventory.archive_candidates.clone())
            .unwrap_or_default()
    };

    if !wizard.changing_subfolders {
        let mut observed = BTreeMap::new();
        for inventory in [local_ok, remote_ok].into_iter().flatten() {
            for (&pattern, counts) in &inventory.suggested_folders {
                observed
                    .entry(pattern)
                    .and_modify(|total: &mut sync_manager::init::SuggestedFolderInventory| {
                        total.folder_count += counts.folder_count;
                        total.file_count += counts.file_count;
                        total.total_bytes = total
                            .total_bytes
                            .zip(counts.total_bytes)
                            .map(|(left, right)| left.saturating_add(right));
                    })
                    .or_insert_with(|| counts.clone());
            }
        }
        wizard.update_suggestions(observed);
    }

    wizard.cloud_file_count = remote_ok.map(|i| i.file_count);
    wizard.cloud_total_bytes = remote_ok.map(|i| i.total_bytes);
    wizard.local_file_count = local_ok.map(|i| i.file_count);
    wizard.local_total_bytes = local_ok.map(|i| i.total_bytes);
    wizard.marker_reused = remote_ok.is_some_and(|i| i.has_valid_marker);

    let mut symlinks = Vec::new();
    let mut name_issues = Vec::new();
    for inv in [remote_ok, local_ok].into_iter().flatten() {
        symlinks.extend(inv.symlinks.iter().cloned());
        name_issues.extend(inv.name_findings.iter().cloned());
    }
    wizard.found_symlinks = symlinks;
    wizard.found_name_issues = name_issues;
    wizard.name_renames = local_ok
        .map(|inventory| inventory.name_renames.clone())
        .unwrap_or_default();

    // Derive ReviewScenario strictly from verified inventories (never from unread sides).
    let local_has = local_ok.is_some_and(|i| i.classification == SideClassification::HasData);
    let remote_has = remote_ok.is_some_and(|i| i.classification == SideClassification::HasData);
    wizard.review_scenario = match (remote_has, local_has) {
        (true, true) => ReviewScenario::BothPopulated,
        (true, false) => ReviewScenario::CloudToLocal,
        (false, true) => ReviewScenario::LocalToCloud,
        (false, false) => ReviewScenario::BothEmpty,
    };

    // Layout & recovery disjointness from manager's single validate_complete_layout (HIGH #2).
    let rec_local = wizard.local_recovery_path.trim().to_owned();
    let layout_is_recovery = layout_err
        .as_deref()
        .is_some_and(|msg| msg.to_ascii_lowercase().contains("recovery"));

    if let Some(ref err) = layout_err {
        if layout_is_recovery {
            rec_checks.push(LocationCheck {
                ok: false,
                message: err.clone(),
            });
            loc_checks.push(LocationCheck {
                ok: true,
                message: "No overlap with other synced folders.".to_owned(),
            });
        } else {
            loc_checks.push(LocationCheck {
                ok: false,
                message: err.clone(),
            });
        }
    } else if local_ok.is_some() && remote_ok.is_some() {
        loc_checks.push(LocationCheck {
            ok: true,
            message: "No overlap with other mappings.".to_owned(),
        });
    }

    if let Some(space) = volume_space {
        loc_checks.push(LocationCheck {
            ok: true,
            message: format!(
                "{} free on the target volume.",
                format_bytes(space.free_bytes)
            ),
        });
    }

    if rec_local.is_empty() {
        rec_checks.push(LocationCheck {
            ok: false,
            message: "Choose a local recovery folder outside every synced folder.".to_owned(),
        });
    } else if rec_checks.is_empty() {
        if layout_err.is_none() && local_ok.is_some() && remote_ok.is_some() {
            rec_checks.push(LocationCheck {
                ok: true,
                message: "Recovery folder is outside every synced folder.".to_owned(),
            });
        } else if !trimmed_local.is_empty()
            && (Path::new(&rec_local).starts_with(&local_path)
                || local_path.starts_with(Path::new(&rec_local)))
        {
            rec_checks.push(LocationCheck {
                ok: false,
                message: "Local recovery folder cannot overlap the synced folder.".to_owned(),
            });
        } else if layout_err.is_some() {
            rec_checks.push(LocationCheck {
                ok: false,
                message: "Fix folder overlap issues before checking recovery location.".to_owned(),
            });
        } else {
            rec_checks.push(LocationCheck {
                ok: true,
                message: "Recovery folder path set (checked against all mappings once folders are chosen)."
                    .to_owned(),
            });
        }
    }

    if !rec_local.is_empty() {
        match checked_recovery_volume(mgr, Path::new(&rec_local)) {
            Ok(volume) => wizard.local_recovery_volume = Some(volume),
            Err(error) if rec_checks.iter().all(|check| check.ok) => {
                rec_checks.push(LocationCheck {
                    ok: false,
                    message: error.cause(),
                });
            }
            Err(_) => {}
        }
    }
    wizard.location_checks = loc_checks;
    wizard.recovery_checks = rec_checks;
    Ok(())
}

fn checked_recovery_volume(
    mgr: Option<&SyncManager>,
    path: &Path,
) -> Result<RecoveryVolume, ManagerError> {
    let volume = match mgr {
        Some(mgr) => mgr.detect_recovery_volume(path),
        None => sync_manager::init::detect_recovery_volume_identity(path),
    }?;
    Ok(RecoveryVolume {
        identity: volume.identity,
        display_name: volume.display_name,
    })
}

fn emit_snapshot(
    state: &mut WorkerState,
    explicit_snap: Option<&StatusSnapshot>,
    ui_slot: &Arc<UiBridgeSlot>,
    latest_cached: &Arc<Mutex<UiSnapshot>>,
    control: Option<UiControlEvent>,
) {
    let ui_snap = project_ui_snapshot(state, explicit_snap);
    *latest_cached.lock().unwrap() = ui_snap.clone();
    ui_slot.publish_snapshot(ui_snap, control);
}

fn project_ui_snapshot(
    state: &mut WorkerState,
    explicit_snap: Option<&StatusSnapshot>,
) -> UiSnapshot {
    let Some(mgr) = &state.mgr else {
        let mut s = empty_loading_snapshot();
        s.action_error = state
            .action_error
            .as_ref()
            .or(state.scheduling_error.as_ref())
            .cloned();
        s.sign_in_error = state.sign_in_error.clone();
        s.status_notice = state.status_notice.clone();
        return s;
    };

    let latest = mgr.snapshot();
    let mgr_snap = explicit_snap
        .filter(|s| s.sequence >= latest.sequence)
        .unwrap_or(&latest)
        .clone();
    let accounts_raw = mgr.list_accounts().unwrap_or_default();

    // Refresh cached recent runs ONLY when dirty (never on every log line, HIGH #14).
    if state.recent_runs_dirty {
        state.recent_runs_cache.clear();
        for m in &mgr_snap.mappings {
            let runs = mgr
                .list_recent_runs(&m.id, DEFAULT_RECENT_RUNS_FOR_UI)
                .unwrap_or_default()
                .into_iter()
                .map(project_run_record)
                .collect();
            state.recent_runs_cache.insert(m.id.clone(), runs);
        }
        state.recent_runs_dirty = false;
    }

    let mut accounts: Vec<AccountSnapshot> = accounts_raw
        .iter()
        .map(|a| project_account(a, &mgr_snap.mappings, state))
        .collect();
    accounts.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));

    let mut volumes_map: BTreeMap<VolumeIdentity, VolumeSnapshot> = BTreeMap::new();
    let mut mappings = Vec::with_capacity(mgr_snap.mappings.len());
    let mut active_run = None;

    for m in &mgr_snap.mappings {
        let vol_id = VolumeIdentity::new(m.volume_kind, m.volume_stable_id.clone());
        let candidate = build_volume_snapshot(&vol_id, m);
        volumes_map
            .entry(vol_id.clone())
            .and_modify(|volume| {
                if (!volume.connected && candidate.connected)
                    || (volume.total_gb == 0 && candidate.total_gb > 0)
                {
                    *volume = candidate.clone();
                }
            })
            .or_insert(candidate);

        let recent_runs = state
            .recent_runs_cache
            .get(&m.id)
            .cloned()
            .unwrap_or_default();
        let name_rename_history = state
            .name_rename_history
            .entry(m.id.clone())
            .or_insert_with(|| {
                mgr.name_rename_history(&m.id)
                    .map(Arc::from)
                    .map_err(manager_error_text)
            })
            .clone();

        let (gen_num, engine_opts) = m
            .active_generation_id
            .as_ref()
            .and_then(|gid| mgr.get_generation(gid).ok().flatten())
            .map(|g| {
                let opts = vec![
                    format!("--compare {:?}", g.config.compare_policy),
                    format!(
                        "--max-delete {}",
                        g.config.recovery_policy.max_delete_percent.value()
                    ),
                    "--conflict-resolve none".to_owned(),
                    "--conflict-loser num".to_owned(),
                    "--check-access".to_owned(),
                    format!("--check-filename {ACCESS_MARKER_FILENAME}"),
                    "--drive-skip-gdocs --drive-skip-shortcuts".to_owned(),
                ];
                (g.generation_number as u32, opts)
            })
            .unwrap_or_else(|| (0, vec!["Not initialized yet.".to_owned()]));

        let mut mapping_state = MappingState::new(m.readiness, m.execution, m.intent);
        mapping_state.execution = m.execution;
        mapping_state.intent = m.intent;

        let last_run = match (m.last_run_outcome, m.last_run_completed_at.as_deref()) {
            (Some(outcome), Some(ts)) => {
                let wall = DateTime::parse_from_rfc3339(ts)
                    .ok()
                    .and_then(|dt| {
                        let utc = dt.with_timezone(&chrono::Local);
                        WallTime::new(
                            chrono::Timelike::hour(&utc) as u8,
                            chrono::Timelike::minute(&utc) as u8,
                        )
                    })
                    .unwrap_or_else(|| WallTime::new(0, 0).expect("00:00 is valid"));
                Some(LastRunSummary {
                    outcome,
                    completed_at: wall,
                })
            }
            _ => None,
        };

        let unreviewed_conflicts =
            m.unreviewed_conflict_run_id
                .clone()
                .map(|rid| UnreviewedConflicts {
                    run_id: rid,
                    paths: m.unreviewed_conflict_paths.clone(),
                });

        let modifier = if m.execution == Execution::Queued {
            let ahead = mgr_snap
                .queue_order
                .iter()
                .position(|id| id == &m.id)
                .and_then(|index| index.checked_sub(1))
                .map(|index| &mgr_snap.queue_order[index])
                .or(mgr_snap.active_job_mapping_id.as_ref());
            ahead
                .and_then(|id| mgr_snap.mappings.iter().find(|entry| &entry.id == id))
                .map_or(StatusModifier::None, |entry| StatusModifier::QueuedBehind {
                    active_name: entry.display_name.clone(),
                })
        } else if let Some(stopped) = &m.stopped_first_sync {
            StatusModifier::StoppedFirstSync(stopped.clone())
        } else if m.readiness == Readiness::RecoveryRequired {
            StatusModifier::RecoveryCause {
                kind: RecoveryCauseKind::Interrupted,
                detail: m
                    .last_run_summary
                    .clone()
                    .unwrap_or_else(|| "Recovery required".to_owned()),
                recovery_copies_count: 0,
                ambiguous_ownership: false,
            }
        } else if m.readiness == Readiness::Ready
            && m.execution == Execution::Idle
            && m.last_run_id.is_none()
        {
            StatusModifier::NeverCompleted
        } else {
            StatusModifier::None
        };

        if mgr_snap.active_job_mapping_id.as_ref() == Some(&m.id)
            && matches!(m.execution, Execution::Running | Execution::Stopping)
        {
            // Activity shows Transferring from live stats when present, otherwise Scanning (HIGH #14).
            let live = state
                .live_progress
                .as_ref()
                .filter(|p| p.mapping_id == m.id);
            let elapsed_secs = live.map(|p| p.started_at.elapsed().as_secs()).unwrap_or(0);
            let phase = if let Some(phase) = mgr_snap.archives.iter().find_map(|archive| {
                if archive.mapping_id == m.id
                    && let ArchiveState::Creating { bytes, total } = archive.state
                {
                    Some(if m.execution == Execution::Stopping {
                        RunPhase::StoppingArchive
                    } else {
                        RunPhase::CreatingArchive {
                            folder: archive.folder.clone(),
                            bytes,
                            total,
                        }
                    })
                } else {
                    None
                }
            }) {
                phase
            } else if m.execution == Execution::Stopping {
                RunPhase::Stopping { elapsed_secs }
            } else if let Some(p) = live
                && (p.transfer.bytes_transferred > 0
                    || p.transfer.files_transferred > 0
                    || p.transfer.expected_files.is_some_and(|total| total > 0))
            {
                RunPhase::Transferring {
                    progress: p.transfer.clone(),
                    elapsed_secs,
                }
            } else {
                RunPhase::Scanning { elapsed_secs }
            };
            let run_id = live
                .map(|p| p.run_id.clone())
                .or_else(|| m.last_run_id.clone())
                .unwrap_or_else(|| RunId::new("run-active"));
            active_run = Some(ActiveRunSnapshot {
                run_id,
                mapping_id: m.id.clone(),
                mapping_name: m.display_name.clone(),
                volume_name: m.volume_name.clone(),
                started_label: "just now".to_owned(),
                trigger_label: String::new(),
                phase,
            });
        }

        let acct_email = accounts_raw
            .iter()
            .find(|a| a.id == m.account_id)
            .map(|a| a.display_name.clone())
            .unwrap_or_else(|| m.account_id.as_str().to_owned());

        let excluded_subfolders: Vec<(String, String)> = m
            .exclusions
            .iter()
            .filter(|e| e.starts_with('/') && e.ends_with("/**"))
            .map(|e| {
                let name = e.trim_start_matches('/').trim_end_matches("/**").to_owned();
                (name, "excluded".to_owned())
            })
            .collect();
        let default_pats: BTreeSet<&str> = DEFAULT_EXCLUSIONS.iter().map(|d| d.pattern).collect();
        let custom_exclusions: Vec<String> = m
            .exclusions
            .iter()
            .filter(|e| {
                !default_pats.contains(e.as_str()) && !(e.starts_with('/') && e.ends_with("/**"))
            })
            .cloned()
            .collect();

        mappings.push(MappingSnapshot {
            id: m.id.clone(),
            display_name: m.display_name.clone(),
            account_id: m.account_id.clone(),
            account_email: acct_email,
            cloud_path: format!("{}:{}", m.account_id, m.collection_display_path),
            cloud_folder_id: m.collection_folder_id.clone(),
            local_path: m.local_root.to_string_lossy().into_owned(),
            volume_id: vol_id,
            volume_name: m.volume_name.clone(),
            state: mapping_state,
            last_run,
            last_engine_run_id: m.last_run_id.clone(),
            recovery_run_id: m.recovery_run_id.clone(),
            upload_limit_resume_at: m.upload_limit_resume_at,
            first_sync_progress: m.first_sync_progress,
            last_completed_label: m
                .last_run_completed_at
                .as_deref()
                .map(format_short_timestamp)
                .unwrap_or_else(|| "Never".to_owned()),
            modifier,
            unreviewed_conflicts,
            available_actions: available_actions(&mapping_state),
            scheduling_enabled: m.scheduling_enabled,
            adoption_pending: m.adoption_pending,
            filter_migration_held: m.filter_migration_held,
            archive_move_held: m.archive_move_held,
            archive_move_cause: m.archive_move_cause.clone(),
            volume_issue: (m.readiness == Readiness::VolumeUnavailable)
                .then(|| m.status_text.trim_end_matches(" (paused)").to_owned()),
            schedule_minutes: (m.schedule_interval_secs / 60).max(1) as u32,
            next_check_label: match m.execution {
                Execution::Queued => "Queued",
                Execution::Running | Execution::Stopping => "Run in progress",
                _ => "Time not available",
            }
            .to_owned(),
            next_check: m.retry_at.or(m.next_poll_at).map(|at| ScheduledCheck {
                at,
                retry: m.retry_at.is_some(),
            }),
            change_watch: m.change_watch.clone(),
            change_watch_unavailable_reason: m.change_watch_unavailable_reason.clone(),
            drive_feed_error: m.drive_feed_error.clone(),
            included_subfolders: 0,
            total_subfolders: excluded_subfolders.len(),
            included_size_label: "measured on sync".to_owned(),
            total_size_label: "local".to_owned(),
            excluded_subfolders,
            custom_exclusions,
            archived_originals_root: m.archived_originals_root.clone(),
            local_recovery_path: m.local_recovery_root.to_string_lossy().into_owned(),
            local_recovery_volume: checked_recovery_volume(Some(mgr), &m.local_recovery_root).ok(),
            recovery_change_blocker: m.recovery_change_blocker.clone(),
            recovery_change_error: state
                .recovery_change_error
                .as_ref()
                .filter(|(id, _)| id == &m.id)
                .map(|(_, message)| message.clone()),
            previous_local_recovery_paths: m
                .previous_local_recovery_roots
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
            local_recovery_size_label: "Kept per run".to_owned(),
            cloud_recovery_path: m.cloud_recovery_path.clone(),
            found_symlinks: Vec::new(),
            recent_runs,
            name_rename_history,
            generation: gen_num,
            fingerprint: m
                .active_generation_fingerprint
                .clone()
                .unwrap_or_else(|| "Not initialized".to_owned()),
            engine_options: engine_opts,
            is_variant_showcase: false,
        });
    }

    let volumes: Vec<VolumeSnapshot> = volumes_map.into_values().collect();
    let attention_items = build_real_attention_items(&mappings, &volumes, &mgr_snap.mappings);

    UiSnapshot {
        is_demo_mode: false,
        device_id: state.device_id.clone(),
        scheduling_paused: mgr_snap.scheduling_paused,
        demo_preset: DemoPreset::HouseholdOnly,
        accounts,
        volumes,
        mappings,
        active_run,
        active_bandwidth_limit_mib_s: mgr_snap.active_bandwidth_limit_mib_s,
        archives: mgr_snap.archives,
        archive_suggestions: state.archive_suggestions.clone(),
        queue_order: mgr_snap.queue_order,
        active_job_mapping_id: mgr_snap.active_job_mapping_id,
        checking_folders: mgr_snap.checking_folders,
        restart_required: mgr_snap.restart_required,
        attention_items,
        recent_events: state.recent_events.clone(),
        raw_log: state.raw_log.clone(),
        inspected_run: state.inspected_run.clone(),
        recovery_checklist: state.recovery_checklist.clone(),
        cloud_catalog: state.cloud_catalog.clone(),
        skipped_cloud_folders: state.skipped_cloud_folders.clone(),
        cloud_catalog_error: state.cloud_catalog_error.clone(),
        folder_size_pending: state.pending_folder_size.is_some(),
        wizard: {
            let mut wizard = state.wizard.clone();
            if wizard.transition_check.is_some() {
                wizard.location_checks.clear();
                wizard.recovery_checks.clear();
            }
            wizard
        },
        preferences: PreferencesSnapshot {
            bandwidth_limit_mib_s: mgr_snap.bandwidth_limit_mib_s,
            default_recovery_folder: mgr_snap.default_recovery_folder,
            ..state.preferences.clone()
        },
        reconnecting_account: state.reconnecting_account.clone(),
        account_operation_pending: state.account_worker.is_some(),
        authorization_canceling: state.reconnecting_account.is_some()
            && state.authorization_canceller.is_none(),
        can_reopen_authorization: state.authorization_url.is_some(),
        status_notice: state.status_notice.clone(),
        action_error: state
            .action_error
            .as_ref()
            .or(state.scheduling_error.as_ref())
            .cloned(),
        sign_in_error: state.sign_in_error.clone(),
    }
}

fn project_account(
    acct: &AccountRecord,
    mappings: &[MappingStatusSnapshot],
    state: &WorkerState,
) -> AccountSnapshot {
    let mapping_count = mappings.iter().filter(|m| m.account_id == acct.id).count();
    let sign_in_held = mappings
        .iter()
        .any(|m| m.account_id == acct.id && m.readiness == Readiness::AuthenticationRequired);
    let is_drive = acct.kind == "drive";
    let status = if !is_drive && acct.kind != "local_fixture" {
        AccountStatus::Unverified
    } else if state.reconnecting_account.as_ref() == Some(&acct.id) {
        AccountStatus::Reconnecting
    } else {
        match acct.auth_status.as_str() {
            "keychain_locked" => AccountStatus::KeychainLocked,
            "authentication_required" => AccountStatus::SignInRequired,
            "ready" if state.unverified_accounts.contains(&acct.id) => AccountStatus::Unverified,
            "ready" if !sign_in_held => AccountStatus::Connected,
            "ready" => AccountStatus::SignInRequired,
            _ => AccountStatus::Unverified,
        }
    };
    let access_summary = if acct.kind == "local_fixture" {
        "Local test folder account.".to_owned()
    } else if !is_drive {
        "Configuration imported. Folder access is unavailable for this account type.".to_owned()
    } else {
        match status {
            AccountStatus::Connected if is_drive => format!(
                "Shared folder listing verified · {}",
                format_short_timestamp(&acct.updated_at)
            ),
            AccountStatus::Connected => "Account configuration is available.".to_owned(),
            AccountStatus::SignInRequired => "Reconnect to check access again.".to_owned(),
            AccountStatus::KeychainLocked => "Unlock Keychain, then check access again.".to_owned(),
            AccountStatus::Reconnecting => "Waiting for browser sign-in.".to_owned(),
            AccountStatus::Unverified => {
                "Folder access has not been verified. Check access or reconnect.".to_owned()
            }
        }
    };
    AccountSnapshot {
        id: acct.id.clone(),
        email: acct.display_name.clone(),
        shared_parent_label: acct.remote_root_folder_id.clone(),
        status,
        access_summary,
        mapping_count,
        is_drive,
    }
}

fn build_volume_snapshot(
    vol_id: &VolumeIdentity,
    mapping: &MappingStatusSnapshot,
) -> VolumeSnapshot {
    let connected =
        mapping.volume_space.is_some() || mapping.readiness != Readiness::VolumeUnavailable;
    let filesystem = mapping
        .volume_filesystem
        .clone()
        .unwrap_or_else(|| "Unknown".to_owned());
    let (total_gb, free_gb, free_label, total_label, used_percent, low_space) =
        if let Some(space) = mapping.volume_space {
            let t_gb = (space.total_bytes / 1_000_000_000).max(1);
            let f_gb = space.free_bytes / 1_000_000_000;
            let used = space.total_bytes.saturating_sub(space.free_bytes);
            let pct = (u128::from(used) * 100 / u128::from(space.total_bytes.max(1))) as u8;
            let low = is_low_space(space.free_bytes, pct);
            (
                t_gb,
                f_gb,
                format_bytes(space.free_bytes),
                format_bytes(space.total_bytes),
                pct,
                low,
            )
        } else {
            (0, 0, "Unknown".to_owned(), "Unknown".to_owned(), 0, false)
        };

    VolumeSnapshot {
        identity: vol_id.clone(),
        display_name: mapping.volume_name.clone(),
        filesystem,
        connected,
        total_gb,
        free_gb,
        free_bytes: mapping.volume_space.map(|space| space.free_bytes),
        free_label,
        total_label,
        used_percent,
        low_space,
        last_seen_label: None,
    }
}

fn run_result_display(outcome: Option<&str>, status: &str) -> (&'static str, Tone, IconKind) {
    match outcome {
        Some("engine_check_failed") => ("Sync did not start", Tone::Neutral, IconKind::Pause),
        Some("success") => ("Completed", Tone::Ok, IconKind::Check),
        Some("success_with_conflicts") => ("Completed with conflicts", Tone::Attn, IconKind::Bang),
        Some("drive_upload_limit") => ("Upload limit reached", Tone::Neutral, IconKind::Pause),
        Some("network_lost") => ("Network lost", Tone::Attn, IconKind::Alert),
        Some("auth_failure" | "authentication_failure") => {
            ("Sign-in failed", Tone::Err, IconKind::Alert)
        }
        Some("stopped") => ("Stopped", Tone::Neutral, IconKind::Stop),
        Some("first_sync_stopped") => ("First sync stopped", Tone::Neutral, IconKind::Stop),
        Some("canceled_before_spawn") if status == "canceled" => {
            ("Paused before starting", Tone::Neutral, IconKind::Pause)
        }
        Some("interrupted" | "force_stopped" | "canceled_before_spawn") => {
            ("Interrupted", Tone::Err, IconKind::Octagon)
        }
        Some("deletion_guard_aborted") => {
            ("Stopped by deletion limit", Tone::Err, IconKind::Octagon)
        }
        _ if status == "running" || status == "starting" => ("Running", Tone::Run, IconKind::Sync),
        _ => ("Needs review", Tone::Err, IconKind::Alert),
    }
}

#[cfg(test)]
#[test]
fn review_run_details_daily_upload_limit_is_a_neutral_pause() {
    assert_eq!(
        run_result_display(Some("drive_upload_limit"), "failed"),
        ("Upload limit reached", Tone::Neutral, IconKind::Pause),
    );
}

fn project_run_record(r: RunRecord) -> RunRecordSnapshot {
    let (result_label, result_tone, result_icon) =
        run_result_display(r.outcome_kind.as_deref(), &r.status);
    let changes_label = if r.conflict_count > 0 {
        format!(
            "{} conflicts · {} checked · {} transferred",
            r.conflict_count, r.files_checked, r.files_transferred
        )
    } else {
        format!(
            "{} checked · {} transferred",
            r.files_checked, r.files_transferred
        )
    };
    RunRecordSnapshot {
        run_id: r.id,
        can_inspect: true,
        started_label: format_short_timestamp(&r.started_at),
        duration_label: match r.finished_at.as_deref() {
            Some(fin) => format_duration_between(&r.started_at, fin),
            None => "in progress".to_owned(),
        },
        result_label: result_label.to_owned(),
        result_tone,
        result_icon,
        changes_label,
    }
}

fn build_real_attention_items(
    mappings: &[MappingSnapshot],
    volumes: &[VolumeSnapshot],
    manager_mappings: &[MappingStatusSnapshot],
) -> Vec<AttentionItem> {
    let mut items = Vec::new();
    for m in mappings {
        if matches!(&m.modifier, StatusModifier::StoppedFirstSync(stopped) if stopped.cause.is_none())
            && m.state.readiness() == Readiness::RecoveryRequired
        {
            continue;
        }
        match m.state.readiness() {
            Readiness::AuthenticationRequired => {
                let failure = manager_mappings
                    .iter()
                    .find(|mapping| mapping.id == m.id)
                    .and_then(|mapping| mapping.last_run_summary.as_deref())
                    .map(SignInFailure::from_stderr)
                    .filter(|failure| failure.kind() != SignInFailureKind::Unknown);
                items.push(AttentionItem {
                    id: format!("attn-auth-{}", m.id),
                    priority: AttentionPriority::SignIn,
                    mapping_id: Some(m.id.clone()),
                    mapping_name: Some(m.display_name.clone()),
                    pill_label: "Sign-in required".to_owned(),
                    pill_tone: Tone::Err,
                    icon: IconKind::Key,
                    is_error_accent: true,
                    title: format!("Sign-in required · {}", m.display_name),
                    cause: failure.as_ref().map_or_else(
                        || format!("Sign-in for {} is required.", m.account_id),
                        |failure| failure.cause().to_owned(),
                    ),
                    what_did: format!("Held {}. Nothing was changed or deleted.", m.display_name),
                    next_step: failure.as_ref().map_or_else(
                        || "1. Reconnect the account in Accounts.".to_owned(),
                        SignInFailure::numbered_steps,
                    ),
                    kind: AttentionKind::Authentication {
                        account_id: m.account_id.clone(),
                        keychain_locked: failure.is_some_and(|failure| {
                            failure.kind() == SignInFailureKind::CredentialHelper
                        }),
                    },
                });
            }
            Readiness::RecoveryRequired => {
                items.push(AttentionItem {
                    id: format!("attn-rec-{}", m.id),
                    priority: AttentionPriority::Recovery,
                    mapping_id: Some(m.id.clone()),
                    mapping_name: Some(m.display_name.clone()),
                    pill_label: if m.archive_move_held {
                        "Archive needs review"
                    } else {
                        "Recovery required"
                    }
                    .to_owned(),
                    pill_tone: Tone::Err,
                    icon: IconKind::Octagon,
                    is_error_accent: true,
                    title: if m.archive_move_held {
                        format!("{} · archive needs review", m.display_name)
                    } else {
                        format!("{} · recovery required", m.display_name)
                    },
                    cause: m
                        .archive_move_cause
                        .clone()
                        .or_else(|| match &m.modifier {
                            StatusModifier::StoppedFirstSync(stopped) => stopped.cause.clone(),
                            _ => None,
                        })
                        .unwrap_or_else(|| "The last sync could not safely continue.".to_owned()),
                    what_did:
                        "Kept the sync state and recovery copies intact and held this mapping."
                            .to_owned(),
                    next_step: if m.archive_move_held {
                        "Open recovery to finish the archive or put the moved files back."
                    } else {
                        "Choose Start recovery… to check the saved sync state."
                    }
                    .to_owned(),
                    kind: AttentionKind::RecoveryRequired {
                        cause_kind: RecoveryCauseKind::Interrupted,
                    },
                });
            }
            Readiness::EndpointChanged => {
                items.push(AttentionItem {
                    id: format!("attn-ep-{}", m.id),
                    priority: AttentionPriority::EndpointChanged,
                    mapping_id: Some(m.id.clone()),
                    mapping_name: Some(m.display_name.clone()),
                    pill_label: "Review needed".to_owned(),
                    pill_tone: Tone::Attn,
                    icon: IconKind::Bang,
                    is_error_accent: false,
                    title: format!("{} · folder changed", m.display_name),
                    cause: "The folder or its access marker no longer matches setup.".to_owned(),
                    what_did: "Stopped before syncing so nothing is overwritten.".to_owned(),
                    next_step: "Check the folder and choose Check again.".to_owned(),
                    kind: AttentionKind::EndpointChanged {
                        is_cloud: false,
                        expected_id: m.cloud_folder_id.clone(),
                        found_id: "Changed".to_owned(),
                    },
                });
            }
            Readiness::VolumeUnavailable => items.push(m.volume_attention()),
            Readiness::Ready => {
                if let Some(unrev) = &m.unreviewed_conflicts {
                    items.push(AttentionItem {
                        id: format!("attn-conf-{}", m.id),
                        priority: AttentionPriority::Conflicts,
                        mapping_id: Some(m.id.clone()),
                        mapping_name: Some(m.display_name.clone()),
                        pill_label: "Conflicts".to_owned(),
                        pill_tone: Tone::Attn,
                        icon: IconKind::Bang,
                        is_error_accent: false,
                        title: format!("{} · completed with conflicts", m.display_name),
                        cause: "The same file changed on both sides before syncing.".to_owned(),
                        what_did: "Kept both versions so nothing was lost.".to_owned(),
                        next_step: "Review the conflict copies, then choose Mark as reviewed."
                            .to_owned(),
                        kind: AttentionKind::Conflicts {
                            conflict_paths: unrev.paths.clone(),
                        },
                    });
                }
            }
            Readiness::Unconfigured | Readiness::NeedsInitialization => {}
        }
    }
    items.extend(volumes.iter().filter_map(|volume| {
        AttentionItem::low_space_advisory(volume, mappings, |path| {
            detect_volume_identity(Path::new(path))
                .is_ok_and(|recovery| recovery.identity == volume.identity)
        })
    }));
    items.sort_by_key(|i| i.priority);
    items
}

fn build_redacted_diagnostics_text(state: &WorkerState) -> String {
    let mut out = String::new();
    out.push_str("FolderSync Diagnostics (no file contents and no sign-in data)\n");
    out.push_str(&format!("App version: {}\n", state.preferences.app_version));
    out.push_str(&format!("Engine: {}\n", state.preferences.engine_version));
    out.push_str(&format!("NSH: {}\n\n", state.preferences.nsh_version));
    if let Some(err) = &state.action_error {
        out.push_str(&format!("Latest UI error: {err}\n\n"));
    }
    if let Some(mgr) = &state.mgr {
        let snap = mgr.snapshot();
        out.push_str(&format!("Snapshot sequence: {}\n", snap.sequence));
        out.push_str(&format!("Scheduling paused: {}\n", snap.scheduling_paused));
        out.push_str(&format!("Mappings: {}\n", snap.mappings.len()));
        for m in &snap.mappings {
            out.push_str(&format!(
                "- mapping={} readiness={:?} execution={:?} intent={:?} gen_fp={}\n",
                m.id,
                m.readiness,
                m.execution,
                m.intent,
                m.active_generation_fingerprint.as_deref().unwrap_or("none")
            ));
            if let Ok(runs) = mgr.list_recent_runs(&m.id, 5)
                && !runs.is_empty()
            {
                out.push_str("  Recent runs:\n");
                for r in runs {
                    out.push_str(&format!(
                        "    * run={} mode={} status={} outcome={} detail={}\n",
                        r.id,
                        r.mode,
                        r.status,
                        r.outcome_kind.as_deref().unwrap_or("none"),
                        if r.outcome_kind.as_deref().is_some_and(is_sign_in_run) {
                            sanitize_sign_in_details(r.outcome_detail.as_deref().unwrap_or("none"))
                        } else {
                            r.outcome_detail.clone().unwrap_or_else(|| "none".into())
                        }
                    ));
                }
            }
            match mgr.list_recent_run_history(&m.id, 5) {
                Ok(history) => {
                    let mut checks = history
                        .into_iter()
                        .filter_map(|entry| match entry {
                            sync_manager::RunHistoryEntry::Skipped(check) => Some(check),
                            sync_manager::RunHistoryEntry::Engine(_) => None,
                        })
                        .peekable();
                    if checks.peek().is_some() {
                        out.push_str("  Recent unchanged checks:\n");
                        for check in checks {
                            out.push_str(&format!(
                                "    * outcome=skipped_unchanged checked_at={} last_full_check_at={}\n",
                                check.checked_at, check.last_full_check_at
                            ));
                        }
                    }
                }
                Err(_) => out.push_str("  Recent unchanged checks unavailable.\n"),
            }
            if let Ok(report) = mgr.inspect_recovery(m.id.clone())
                && !report.open_cases.is_empty()
            {
                out.push_str("  Open recovery cases:\n");
                for c in report.open_cases {
                    out.push_str(&format!(
                        "    * case={} reason={} cause={} next_step={}\n",
                        c.case.id, c.case.reason_kind, c.case.cause, c.case.next_step
                    ));
                }
            }
        }
    }
    out
}

fn push_ui_event(state: &mut WorkerState, message: String, link: Option<(String, ScreenRoute)>) {
    let id = state.next_event_id;
    state.next_event_id += 1;
    let time_label = chrono::Utc::now().format("%H:%M").to_string();
    state.recent_events.insert(
        0,
        ActivityEvent {
            id,
            time_label,
            message,
            link,
        },
    );
    state.recent_events.truncate(200);
}

fn sanitize_id(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if (ch == '-' || ch == '_' || ch == ' ') && !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "mapping-1".to_owned()
    } else {
        trimmed
    }
}

fn format_short_timestamp(rfc3339: &str) -> String {
    DateTime::parse_from_rfc3339(rfc3339)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%d %b %H:%M")
                .to_string()
        })
        .unwrap_or_else(|_| rfc3339.to_owned())
}

fn format_duration_between(start: &str, end: &str) -> String {
    let Ok(s) = DateTime::parse_from_rfc3339(start) else {
        return "—".to_owned();
    };
    let Ok(e) = DateTime::parse_from_rfc3339(end) else {
        return "—".to_owned();
    };
    let secs = (e - s).num_seconds().max(0) as u64;
    crate::contract::format_duration(secs)
}

fn default_real_wizard() -> WizardDraft {
    WizardDraft {
        changing_subfolders: false,
        filter_review: None,
        filter_migration_progress: None,
        volume_free_bytes: None,
        step: WizardStep::Account,
        editing_mapping_id: None,
        selected_account: AccountId::new("local-1"),
        selected_folder: String::new(),
        remote_folder_path: None,
        drive_collection: None,
        local_path: String::new(),
        location_check_pending: false,
        transition_check: None,
        volume_name: "unknown".to_owned(),
        volume_identity: None,
        volume_kind: VolumeKind::Internal,
        volume_fs: "unknown".to_owned(),
        volume_free_gb: 0,
        volume_total_gb: 1,
        location_checks: Vec::new(),
        subfolders: Vec::new(),
        archive_candidates: Vec::new(),
        archive_choices: ArchiveChoices::new(),
        checked_archives: ArchiveChoices::new(),
        archive_required_bytes: 0,
        archive_holding_folder: None,
        archived_originals_root: None,
        archive_errors: Vec::new(),
        custom_patterns: Vec::new(),
        suggest_exclusions: true,
        dismissed_suggestions: BTreeSet::new(),
        suggested_folders: BTreeMap::new(),
        show_default_exclusions: false,
        local_recovery_path: String::new(),
        local_recovery_volume: None,
        local_recovery_overridden: false,
        local_recovery_default_notice: None,
        cloud_recovery_path: String::new(),
        recovery_checks: vec![LocationCheck {
            ok: false,
            message: "Choose a local recovery folder outside every synced folder.".to_owned(),
        }],
        review_scenario: ReviewScenario::BothEmpty,
        cloud_file_count: None,
        cloud_total_bytes: None,
        local_file_count: None,
        local_total_bytes: None,
        marker_reused: false,
        found_symlinks: Vec::new(),
        found_name_issues: Vec::new(),
        name_renames: Vec::new(),
        demo_populated_pair: None,
        no_other_sync_confirmed: false,
        adoption_review: None,
        adoption_choices: BTreeMap::new(),
        adoption_page: 0,
        adoption_pending: false,
        reviewed_fingerprint: None,
        first_sync_mapping_id: None,
        first_sync_preflight_done: false,
        first_sync_markers_ready: false,
        first_sync_stopping: false,
        first_sync_elapsed_secs: 0,
        first_sync_completed: false,
        first_sync_error: None,
        first_sync_error_run_id: None,
    }
}

fn default_real_preferences() -> PreferencesSnapshot {
    PreferencesSnapshot {
        open_at_login: false,
        open_at_login_pending: false,
        notifications_enabled: false,
        finder_extension: FinderExtensionStatus::Disabled,
        bandwidth_limit_mib_s: None,
        default_recovery_folder: None,
        app_version: format!("{} (dev)", env!("CARGO_PKG_VERSION")),
        engine_version: format!("rclone {} (pinned)", rclone_adapter::PINNED_RCLONE_VERSION),
        engine_checksum: "verified against packaging/qualification-manifest.toml".to_owned(),
        nsh_version: "NSH 0.6.1".to_owned(),
        system_summary: format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH),
    }
}

fn empty_loading_snapshot() -> UiSnapshot {
    UiSnapshot {
        is_demo_mode: false,
        device_id: "this-mac".to_owned(),
        scheduling_paused: false,
        demo_preset: DemoPreset::HouseholdOnly,
        accounts: Vec::new(),
        volumes: Vec::new(),
        mappings: Vec::new(),
        active_run: None,
        active_bandwidth_limit_mib_s: None,
        archives: Vec::new(),
        archive_suggestions: None,
        queue_order: Vec::new(),
        active_job_mapping_id: None,
        checking_folders: false,
        restart_required: false,
        attention_items: Vec::new(),
        recent_events: Vec::new(),
        raw_log: Vec::new(),
        inspected_run: None,
        recovery_checklist: None,
        cloud_catalog: Vec::new(),
        skipped_cloud_folders: Vec::new(),
        cloud_catalog_error: None,
        folder_size_pending: false,
        wizard: default_real_wizard(),
        preferences: default_real_preferences(),
        reconnecting_account: None,
        account_operation_pending: false,
        authorization_canceling: false,
        can_reopen_authorization: false,
        status_notice: None,
        action_error: None,
        sign_in_error: None,
    }
}

#[test]
fn skipped_checks_do_not_appear_in_activity() {
    let temp = tempfile::tempdir().unwrap();
    let source = ManagerSource::spawn(
        ManagerSourceConfig {
            state_dir: Some(temp.path().join("state")),
            finder_notifier: None,
            finder_heartbeat_interval: None,
            finder_poll_interval: None,
            ..ManagerSourceConfig::default()
        },
        Arc::new(crate::system_actions::RecordingSystemActions::new()),
    );
    let mapping_id = MappingId::new("fixture-mapping");
    let check = sync_manager::SkippedCheck {
        id: RunId::new("check-fixture"),
        mapping_id: mapping_id.clone(),
        checked_at: "2026-01-01T00:05:00Z".into(),
        last_full_check_at: "2026-01-01T00:00:00Z".into(),
    };
    source.inbox.push_event(ManagerEvent::RunSkipped {
        check,
        mapping_name: "Research".into(),
    });
    source.inbox.push_event(ManagerEvent::MappingAdded {
        mapping_id,
        timestamp: "2026-01-01T00:06:00Z".into(),
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    let recent_events = loop {
        let snapshot = source.snapshot();
        if snapshot
            .recent_events
            .iter()
            .any(|event| event.message == "Added mapping this mapping.")
        {
            break snapshot.recent_events;
        }
        assert!(
            Instant::now() < deadline,
            "mapping-added Activity event missing: {:?}",
            snapshot.recent_events
        );
        thread::sleep(Duration::from_millis(10));
    };
    source.shutdown();
    assert_eq!(
        recent_events.len(),
        1,
        "unexpected Activity: {recent_events:?}"
    );
}
