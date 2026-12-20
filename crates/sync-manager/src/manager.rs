//! Core `SyncManager` orchestrator: durable commands, single global mutating
//! job execution, crash/orphan reconciliation, snapshots, and Finder output.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    io::{self, BufRead, BufReader, Read, Seek, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use chrono::{DateTime, TimeDelta, Utc};
use rclone_adapter::{
    AccountConfigLock, AuthUrlCallback, BackupDir2, BoundedLineBuffer, ConnectivityFailure,
    DRIVE_UPLOAD_LIMIT_MESSAGE, ExitStatusInfo, InitPreference, LogEvent, LsJsonRequest, Outcome,
    OutputLimits, OutputLine, Path2, ProcessControl, RealProcessRunner, RunMode, SignInFailure,
    SpawnOptions, StreamKind, classify_initialization_outcome, classify_outcome,
    classify_run_outcome, parse_log_line, redact_sign_in_values,
    request::MAX_BANDWIDTH_LIMIT_MIB_S, sanitize_sign_in_details,
};
use serde::{Deserialize, Serialize};
use sync_core::{
    ACCESS_MARKER_FILENAME, AccountId, CloudCollection, ComparePolicy, ConfigGeneration,
    ConflictPolicy, DEFAULT_ACTIVE_SCHEDULE_INTERVAL, DEFAULT_MAX_DELETE_PERCENT,
    DeviceCloudCollection, DeviceId, EngineCompatibility, Execution, GenerationId, Intent,
    LastRunSummary, LocalBinding, LocalLayoutEntry, MappingId, MappingState, MaxDeletePercent,
    ObservedEvent, PathResolutionError, PathResolver, Readiness, RecoveryPolicy, RunId, RunOutcome,
    StdPathResolver, SupportedTypesPolicy, TransitionEffect, UserAction, apply_event,
    apply_user_action, available_actions, default_exclusion_patterns, status_text,
    validate_cloud_collection_identity_pair, validate_cloud_collections, validate_local_binding,
    validate_local_layout, validate_local_roots_disjoint,
};
use uuid::Uuid;

use crate::{
    accounts::{
        AccountError, AccountService, AccountServiceConfig, CollectionCandidate, CollectionListing,
        DRIVE_COMMAND_TIMEOUT, DriveAccountResult, DriveAuthorization, LockedDrive,
        validate_drive_folder_id,
    },
    archive_setup::{
        ArchiveChoice, ArchiveChoiceOrigin, ArchiveChoices, ArchiveFolderListing,
        ArchiveNameRepairs, ArchiveSuggestion, archive_inputs, archive_inputs_with_repairs,
        archive_rejected, check_archive_inputs, check_archive_selection, collection_name,
        list_archive_suggestions, remote_names,
    },
    archive_transaction::{
        ARCHIVE_PARTIAL_SUFFIX, ArchiveJournal, ArchiveTimestamp, ArchivedOriginal, holding_folder,
    },
    archive_writer::{estimated_zip_size, verify_zip, write_zip},
    clock::{Clock, SystemClock},
    error::{ManagerError, NETWORK_LOST_CAUSE},
    finder::{
        FinderActionFileOutcome, FinderNotifier, FinderStatusWriter, NoopFinderNotifier,
        ValidatedFinderAction, claim_finder_action_files,
    },
    init::{
        DRIVE_RENAME_NEXT_STEP, DetailedEndpointInventory, DetectedVolume, EndpointInventory,
        EndpointListing, ResumeInventory, checked_local_inventory, decide_init_direction,
        detect_directory_volume_with, detect_recovery_volume_with, detect_volume_identity,
        detect_volume_with, establish_drive_marker, establish_local_pair_markers,
        inspect_drive_endpoint, inspect_local_endpoint, inspect_mapping_local_inventory,
        list_drive_endpoint, list_local_endpoint, read_marker_bytes, render_filters_file,
        verify_drive_marker_with_runner, verify_endpoint_access_marker, verify_first_sync_subset,
    },
    launcher::{BisyncLauncher, LaunchPlan, LaunchStopper, RealBisyncLauncher},
    name_transaction::{self, NameRename, NameRenameBatch},
    platform::{
        DiskSpaceInfo, LocalCheckpoint, LocalJournal, MountedVolume, NativeLocalJournal,
        OsProcessInspector, OsVolumeProbe, ProcessInspector, ProcessProbeResult, StateLock,
        VolumeProbe, ensure_private_dir_under, open_private_write_file_under,
        reject_symlinks_under_root, resolve_absolute_path, resolve_state_dir,
        space_and_writability, validate_safe_path_id, write_private_file_atomic_under,
        write_private_file_under,
    },
    scheduler::{
        CHECK_STAGGER_SECONDS, LocalChangeWatcher, MAX_RETRY_COUNT, NativeWatcher, Schedule,
        Schedules, backoff, network_addresses, suspended_time,
    },
    snapshot::{
        ArchiveState, ArchiveStatus, ChangeCause, ChangeWatchSnapshot,
        DEFAULT_EVENT_BUFFER_CAPACITY, DriveFeedErrorSnapshot, EventBus, FirstSyncProgress,
        FolderSizeSnapshot, FolderSizeStatus, ManagerEvent, MappingCounters, MappingStatusSnapshot,
        SnapshotReceiver, StatusSnapshot, StoppedFirstSync,
    },
    store::{
        AccountRecord, AdmissionCause, DeviceRecord, GenerationRecord, LEGACY_LISTING_TIMEOUT,
        MappingRecord, RecoveryCaseRecord, RunRecord, SqliteStateStore,
    },
};

mod adoption;
mod change_detection;
mod filter_change;

pub use filter_change::ArchiveLaterReview;
use filter_change::{ActiveFilterChange, FILTER_MIGRATION_HOLD, FilterJob};
pub use filter_change::{ExclusionMatch, FilterMigrationPhase};

const ENGINE_PROFILE_VERSION: &str = "v1";
const SCHEDULE_TICK: Duration = Duration::from_secs(1);
const VOLUME_POLL_INTERVAL: Duration = Duration::from_secs(3);
const MIN_FREE_BYTES: u64 = 100 * 1024 * 1024;
const NAME_CHECK_PHASE: &str = "checking_local_names";
const ENGINE_CHECK_DETAIL: &str = "The sync engine changed. The sync did not start.";
const STOPPED_DETAIL: &str =
    "Stopped. Nothing was lost — the next sync picks up where this one stopped.";
const UPLOAD_LIMIT_STATUS: &str = "Paused — Google Drive daily upload limit";

fn plain_readiness_label(readiness: Readiness) -> &'static str {
    match readiness {
        Readiness::Unconfigured => "not set up",
        Readiness::NeedsInitialization => "waiting for first sync",
        Readiness::Ready => "ready",
        Readiness::VolumeUnavailable => "waiting for drive",
        Readiness::AuthenticationRequired => "sign-in required",
        Readiness::EndpointChanged => "folder changed",
        Readiness::RecoveryRequired => "recovery required",
    }
}

fn plain_execution_label(execution: Execution) -> &'static str {
    match execution {
        Execution::Idle => "idle",
        Execution::Queued => "queued",
        Execution::Running => "running",
        Execution::Stopping => "stopping",
        Execution::Interrupted => "interrupted",
    }
}

fn plain_recovery_reason_label(reason_kind: &str) -> &'static str {
    match reason_kind {
        "orphan_running" => "earlier sync still running",
        "orphan_ambiguous" => "unresolved earlier sync process",
        "deletion_guard_aborted" => "stopped by the deletion limit",
        FILTER_MIGRATION_HOLD => "exclusion change incomplete",
        filter_change::ARCHIVE_HOLD => "archive needs review",
        "interrupted" | "force_stopped" | "shutdown_timeout" | "volume_disconnected" => {
            "interrupted sync"
        }
        _ => "recovery required",
    }
}

/// Remote endpoint paired with a mapping's local root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteEndpoint {
    /// Local directory fixture used in local-to-local tests and early CLI fixtures.
    LocalDir(PathBuf),
    /// Google Drive remote collection (e.g. `household`, `Data/Research`).
    DriveRemote { remote: String, path: String },
    /// Other rclone remote.
    OtherRemote { remote: String, path: String },
}

impl RemoteEndpoint {
    fn to_db_cols(&self) -> (String, String) {
        match self {
            Self::LocalDir(p) => ("local_dir".to_string(), p.to_string_lossy().into_owned()),
            Self::DriveRemote { remote, path } => {
                ("drive_remote".to_string(), format!("{remote}:{path}"))
            }
            Self::OtherRemote { remote, path } => {
                ("other_remote".to_string(), format!("{remote}:{path}"))
            }
        }
    }

    fn from_db_cols(kind: &str, value: &str) -> Result<Self, ManagerError> {
        match kind {
            "local_dir" => Ok(Self::LocalDir(PathBuf::from(value))),
            "drive_remote" => {
                let (remote, path) =
                    value.split_once(':').ok_or_else(|| ManagerError::Storage {
                        cause: format!("Malformed drive remote endpoint `{value}` in database."),
                        next_step: "Inspect mapping configuration in state.sqlite.".to_string(),
                    })?;
                Ok(Self::DriveRemote {
                    remote: remote.to_string(),
                    path: path.to_string(),
                })
            }
            "other_remote" => {
                let (remote, path) =
                    value.split_once(':').ok_or_else(|| ManagerError::Storage {
                        cause: format!("Malformed remote endpoint `{value}` in database."),
                        next_step: "Inspect mapping configuration in state.sqlite.".to_string(),
                    })?;
                Ok(Self::OtherRemote {
                    remote: remote.to_string(),
                    path: path.to_string(),
                })
            }
            other => Err(ManagerError::Storage {
                cause: format!("Unknown remote_endpoint_kind `{other}` in database."),
                next_step: "Inspect mapping configuration in state.sqlite.".to_string(),
            }),
        }
    }

    fn to_path2(&self) -> Path2 {
        match self {
            Self::LocalDir(p) => Path2::LocalDir(p.clone()),
            Self::DriveRemote { remote, path } => Path2::DriveRemote {
                remote: remote.clone(),
                path: path.clone(),
            },
            Self::OtherRemote { remote, path } => Path2::OtherRemote {
                remote: remote.clone(),
                path: path.clone(),
            },
        }
    }

    fn path2_string(&self) -> String {
        match self {
            Self::LocalDir(p) => p.to_string_lossy().into_owned(),
            Self::DriveRemote { remote, path } | Self::OtherRemote { remote, path } => {
                format!("{remote}:{path}")
            }
        }
    }
}

/// Configuration for opening a [`SyncManager`].
pub struct ManagerConfig {
    /// Explicit state directory override (takes precedence over `FOLDERSYNC_STATE_DIR`).
    pub state_dir: Option<PathBuf>,
    /// Optional Finder `status.json` directory override (defaults to `<state_dir>/finder`).
    pub finder_status_dir: Option<PathBuf>,
    /// Darwin notification sink invoked after every Finder `status.json` write.
    pub finder_notifier: Arc<dyn FinderNotifier>,
    /// Periodic Finder `status.json` heartbeat refresh interval (well under the 300s TTL).
    pub finder_heartbeat_interval: Option<Duration>,
    /// Clock implementation (defaults to [`SystemClock`]).
    pub clock: Arc<dyn Clock>,
    /// Live process inspector (defaults to [`OsProcessInspector`]).
    pub process_inspector: Arc<dyn ProcessInspector>,
    /// Sync launcher (defaults to [`RealBisyncLauncher`]).
    pub launcher: Arc<dyn BisyncLauncher>,
    /// Bounded event ring buffer capacity.
    pub event_buffer_capacity: usize,
}

impl ManagerConfig {
    /// Creates a config rooted at an explicit state directory with safe defaults
    /// (uses [`NoopFinderNotifier`] by default so tests never post live Darwin notifications).
    pub fn with_state_dir(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: Some(state_dir.into()),
            finder_status_dir: None,
            finder_notifier: Arc::new(NoopFinderNotifier),
            finder_heartbeat_interval: Some(Duration::from_secs(60)),
            clock: Arc::new(SystemClock),
            process_inspector: Arc::new(OsProcessInspector),
            launcher: Arc::new(RealBisyncLauncher::new(None)),
            event_buffer_capacity: DEFAULT_EVENT_BUFFER_CAPACITY,
        }
    }
}

/// Non-mutating preflight preview returned by [`SyncManager::preflight_mapping_preview`],
/// sharing the exact same layout validation, volume detection, and endpoint inspection
/// logic that initialization runs (§9, HIGH #2).
#[derive(Debug, Clone)]
pub struct PreflightPreview {
    pub detected_volume: Result<DetectedVolume, String>,
    pub layout_error: Option<String>,
    pub local_inventory: Result<DetailedEndpointInventory, String>,
    pub remote_inventory: Result<DetailedEndpointInventory, String>,
    pub direction: Result<InitPreference, String>,
    pub archive_errors: Vec<String>,
    pub checked_archives: ArchiveChoices,
    pub archive_holding_folder: Option<PathBuf>,
    pub archive_required_bytes: u64,
}

#[derive(Clone, Copy)]
pub enum PreflightPhase {
    Drive,
    Local(usize),
    LocalDestination,
    Archives,
    MacChecksums(usize),
    DriveChecksums(usize),
}

/// In-memory endpoint listings for one wizard session.
#[derive(Default)]
pub struct WizardInventoryCache {
    local: Option<(PathBuf, EndpointListing)>,
    fixture: Option<(PathBuf, EndpointListing)>,
    drive: Option<CachedDriveListing>,
    previous_filters: Option<BTreeSet<String>>,
}

struct CachedDriveListing {
    account: AccountId,
    requested: CloudCollection,
    collection: CloudCollection,
    remote: RemoteEndpoint,
    recovery: String,
    listing: Result<EndpointListing, String>,
}

impl WizardInventoryCache {
    pub fn inspect_local(
        &mut self,
        root: &Path,
        collection: &CloudCollection,
        exclusions: &BTreeSet<String>,
        progress: &mut impl FnMut(usize) -> Result<(), ManagerError>,
    ) -> Result<DetailedEndpointInventory, ManagerError> {
        cached_local_listing(&mut self.local, root, || {
            list_local_endpoint(root, progress)
        })?
        .local_rename_inventory(collection, exclusions, true, None)
    }
}

fn cached_local_listing<'a>(
    cache: &'a mut Option<(PathBuf, EndpointListing)>,
    root: &Path,
    list: impl FnOnce() -> Result<EndpointListing, ManagerError>,
) -> Result<&'a mut EndpointListing, ManagerError> {
    // Preserve symlink rejection while treating two spellings of the same
    // directory (for example a parent symlink) as the same wizard path.
    let real_root = fs::symlink_metadata(root)
        .ok()
        .filter(|meta| meta.is_dir())
        .and_then(|_| fs::canonicalize(root).ok());
    if real_root.is_none()
        || cache
            .as_ref()
            .is_none_or(|(cached, _)| Some(cached) != real_root.as_ref())
    {
        let listing = list()?;
        *cache = Some((real_root.unwrap_or_else(|| root.to_path_buf()), listing));
    }
    Ok(&mut cache.as_mut().expect("listing is cached").1)
}

/// A validated draft awaiting a commit against the current account and mappings.
pub struct PreparedDraft(PreparedMapping, ArchiveChoices);

/// Mapping prepared from the fresh wizard inventory and ready for durable setup.
pub struct PreparedFirstSync(PreparedMapping, ArchiveChoices);

struct PreparedMapping {
    command: AddMappingCommand,
    volume: BoundVolume,
    max_delete_percent: MaxDeletePercent,
    verified_account: Option<AccountRecord>,
}

/// Proposed exclusion changes and an advisory first-sync preview.
#[derive(Debug, Clone)]
pub struct FilterChangePreview {
    mapping_id: MappingId,
    previous_generation_id: GenerationId,
    effective_exclusions: Vec<String>,
    added_exclusions: Vec<String>,
    removed_exclusions: Vec<String>,
    preflight: PreflightPreview,
    cloud_move_counts: Option<Vec<ExclusionMatch>>,
}

impl FilterChangePreview {
    pub fn mapping_id(&self) -> &MappingId {
        &self.mapping_id
    }

    pub fn previous_generation_id(&self) -> &GenerationId {
        &self.previous_generation_id
    }

    pub fn effective_exclusions(&self) -> &[String] {
        &self.effective_exclusions
    }

    pub fn added_exclusions(&self) -> &[String] {
        &self.added_exclusions
    }

    pub fn removed_exclusions(&self) -> &[String] {
        &self.removed_exclusions
    }

    pub fn is_narrowing(&self) -> bool {
        !self.added_exclusions.is_empty()
            && self.removed_exclusions.is_empty()
            && [
                &self.preflight.local_inventory,
                &self.preflight.remote_inventory,
            ]
            .into_iter()
            .all(|inventory| inventory.as_ref().is_ok_and(|inv| inv.all_items_count > 0))
    }

    pub fn cloud_move_counts(&self) -> Option<&[ExclusionMatch]> {
        self.cloud_move_counts.as_deref()
    }

    pub fn preflight(&self) -> &PreflightPreview {
        &self.preflight
    }
}

fn validate_archive_preview(preview: PreflightPreview) -> Result<ArchiveChoices, ManagerError> {
    if let Some(cause) = preview
        .archive_errors
        .into_iter()
        .next()
        .or(preview.layout_error)
    {
        return Err(archive_rejected(cause));
    }
    if preview.direction.map_err(archive_rejected)? != InitPreference::Path1 {
        return Err(archive_rejected(
            "Archives require an empty first-sync destination.",
        ));
    }
    Ok(preview.checked_archives)
}

fn archive_root_will_be_renamed(folder: &str, renames: &[NameRename]) -> bool {
    renames.iter().any(|rename| rename.from == folder)
}

fn effective_exclusions(extra: &BTreeSet<String>) -> Result<BTreeSet<String>, ManagerError> {
    let mut patterns = default_exclusion_patterns();
    for pattern in extra
        .iter()
        .map(|pattern| pattern.trim())
        .filter(|pattern| !pattern.is_empty())
    {
        if pattern.chars().any(char::is_control) {
            return Err(ManagerError::PreflightRejected {
                cause: "Exclusion patterns must be single lines without control characters."
                    .to_owned(),
                next_step: "Enter each exclusion separately.".to_owned(),
            });
        }
        patterns.insert(pattern.to_owned());
    }
    Ok(patterns)
}

fn has_selected_archives(archive_folders: &ArchiveChoices) -> bool {
    archive_folders.values().any(|choice| {
        matches!(
            choice.origin,
            ArchiveChoiceOrigin::Suggested | ArchiveChoiceOrigin::UserChosen
        )
    })
}

fn archive_staging_filter(archive_folders: &ArchiveChoices) -> Option<String> {
    has_selected_archives(archive_folders).then(|| format!("*{ARCHIVE_PARTIAL_SUFFIX}"))
}

fn configured_exclusions(
    filters: impl IntoIterator<Item = String>,
    archive_folders: &ArchiveChoices,
) -> Vec<String> {
    let staging_filter = archive_staging_filter(archive_folders);
    filters
        .into_iter()
        .filter(|pattern| staging_filter.as_ref() != Some(pattern))
        .collect()
}

/// Input for [`ManagerCommand::AddMapping`].
#[derive(Debug, Clone)]
pub struct AddMappingCommand {
    pub id: MappingId,
    pub account_id: AccountId,
    pub collection: CloudCollection,
    pub local_binding: LocalBinding,
    pub remote_endpoint: RemoteEndpoint,
    pub local_recovery_root: PathBuf,
    pub cloud_recovery_path: String,
    /// Parent of the collection's holding folder. None selects the volume default.
    pub archived_originals_root: Option<PathBuf>,
    pub extra_exclusions: BTreeSet<String>,
    pub max_delete_percent: u8,
    pub schedule_interval: Duration,
}

impl AddMappingCommand {
    /// Builds a Drive mapping request. The manager resolves the remote name, recovery
    /// path and ancestry using the selected account before saving the mapping.
    pub fn drive(
        id: impl Into<MappingId>,
        account_id: impl Into<AccountId>,
        collection: CloudCollection,
        local_dir: impl AsRef<Path>,
        local_recovery_root: impl AsRef<Path>,
    ) -> Result<Self, ManagerError> {
        let id = id.into();
        let account_id = account_id.into();
        validate_safe_path_id("mapping_id", id.as_str())?;
        validate_safe_path_id("account_id", account_id.as_str())?;
        let detected = detect_volume_identity(local_dir.as_ref())?;
        let remote_endpoint = RemoteEndpoint::DriveRemote {
            remote: String::new(),
            path: collection.display_path.clone(),
        };
        Ok(Self {
            id,
            account_id,
            collection,
            local_binding: LocalBinding {
                volume: detected.identity,
                mount_path: detected.mount_path,
                relative_dir: detected.relative_dir,
            },
            remote_endpoint,
            local_recovery_root: resolve_absolute_path(
                "local_recovery_root",
                local_recovery_root.as_ref(),
            )?,
            cloud_recovery_path: String::new(),
            archived_originals_root: None,
            extra_exclusions: BTreeSet::new(),
            max_delete_percent: DEFAULT_MAX_DELETE_PERCENT,
            schedule_interval: DEFAULT_ACTIVE_SCHEDULE_INTERVAL,
        })
    }

    /// Builds a validated local-to-local fixture mapping command.
    pub fn local_fixture(
        id: impl Into<MappingId>,
        account_id: impl Into<AccountId>,
        collection_path: impl Into<String>,
        local_dir: impl Into<PathBuf>,
        remote_dir: impl Into<PathBuf>,
        local_recovery_root: impl Into<PathBuf>,
        remote_recovery_root: impl Into<PathBuf>,
    ) -> Result<Self, ManagerError> {
        let id = id.into();
        let account_id = account_id.into();
        validate_safe_path_id("mapping_id", id.as_str())?;
        validate_safe_path_id("account_id", account_id.as_str())?;

        let local_dir = local_dir.into();
        let remote_dir = remote_dir.into();
        let detected = detect_volume_identity(&local_dir)?;
        let remote_meta = fs::symlink_metadata(&remote_dir).map_err(|err| ManagerError::Io {
            cause: format!(
                "Remote fixture folder `{}` does not exist or cannot be accessed: {err}.",
                remote_dir.display()
            ),
            next_step:
                "Select an existing remote destination folder (FolderSync never auto-creates missing roots)."
                    .to_string(),
        })?;
        if remote_meta.file_type().is_symlink() || !remote_meta.is_dir() {
            return Err(ManagerError::PreflightRejected {
                cause: format!(
                    "Remote fixture folder `{}` must be an ordinary directory, not a file or symbolic link.",
                    remote_dir.display()
                ),
                next_step: "Choose an ordinary directory for this mapping.".to_string(),
            });
        }
        let canonical_remote = fs::canonicalize(&remote_dir).map_err(|err| ManagerError::Io {
            cause: format!(
                "Remote fixture folder `{}` does not exist or cannot be accessed: {err}.",
                remote_dir.display()
            ),
            next_step:
                "Select an existing remote destination folder (FolderSync never auto-creates missing roots)."
                    .to_string(),
        })?;

        let local_recovery_root =
            resolve_absolute_path("local_recovery_root", &local_recovery_root.into())?;
        let remote_recovery_root =
            resolve_absolute_path("remote_recovery_root", &remote_recovery_root.into())?;

        let collection_path = collection_path.into();
        let folder_id = format!(
            "local-col-{}-{}",
            account_id.as_str(),
            collection_path.replace('/', "_")
        );
        Ok(Self {
            id,
            account_id,
            collection: CloudCollection {
                display_path: collection_path,
                folder_id,
                ancestor_ids: vec!["local-root".to_string()],
            },
            local_binding: LocalBinding {
                volume: detected.identity,
                mount_path: detected.mount_path,
                relative_dir: detected.relative_dir,
            },
            remote_endpoint: RemoteEndpoint::LocalDir(canonical_remote),
            local_recovery_root,
            cloud_recovery_path: remote_recovery_root.to_string_lossy().into_owned(),
            archived_originals_root: None,
            extra_exclusions: BTreeSet::new(),
            max_delete_percent: DEFAULT_MAX_DELETE_PERCENT,
            schedule_interval: DEFAULT_ACTIVE_SCHEDULE_INTERVAL,
        })
    }
}

/// Input for [`ManagerCommand::Initialize`].
#[derive(Debug, Clone)]
pub struct InitializeCommand {
    pub mapping_id: MappingId,
    pub expected_direction: Option<InitPreference>,
}

/// Explicit manager commands (§3, §16).
#[derive(Debug, Clone)]
pub enum ManagerCommand {
    AddMapping(Box<AddMappingCommand>),
    /// Persists or updates a resumable draft mapping in `Readiness::Unconfigured`.
    SaveDraftMapping(Box<AddMappingCommand>),
    /// Synchronous preflight (off-mutex) + queue initialization (used by CLI & existing tests).
    Initialize(InitializeCommand),
    /// Asynchronous initialization: returns immediately and runs inventory/engine
    /// preflight on the background worker thread.
    StartInitialize(InitializeCommand),
    ResumeFirstSync {
        mapping_id: MappingId,
    },
    RunNow {
        mapping_id: MappingId,
    },
    SyncReadyMappings,
    Pause {
        mapping_id: MappingId,
    },
    Resume {
        mapping_id: MappingId,
    },
    SetBandwidthLimit(Option<u32>),
    SetDefaultRecoveryFolder(Option<PathBuf>),
    SetSchedulingPaused {
        paused: bool,
    },
    StopRun {
        mapping_id: MappingId,
    },
    ForceStop {
        mapping_id: MappingId,
    },
    InspectRecovery {
        mapping_id: MappingId,
    },
    AcknowledgeConflicts {
        mapping_id: MappingId,
    },
    CheckAgain {
        mapping_id: MappingId,
    },
    CompleteRecovery {
        mapping_id: MappingId,
        resume_and_run: bool,
    },
    RemoveMapping {
        mapping_id: MappingId,
    },
    DiscardDraft {
        mapping_id: MappingId,
    },
    SetScheduleInterval {
        mapping_id: MappingId,
        interval_secs: u64,
    },
    ChangeLocalRecoveryRoot {
        mapping_id: MappingId,
        path: PathBuf,
    },
    RemoveAccount {
        account_id: AccountId,
    },
}

/// Which side a recovery copy was preserved on (local backup_dir1 vs remote backup_dir2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecoveryCopySide {
    Local,
    Remote,
}

/// One preserved recovery copy discovered under a run's backup directories (§12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryCopyEntry {
    pub side: RecoveryCopySide,
    pub relative_path: String,
    pub full_path: PathBuf,
    pub size_bytes: u64,
}

/// Outcome of a bounded controlled shutdown (§14, spec §5.9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlledShutdownOutcome {
    /// No active run was in flight, or the active run finished cleanly within the timeout.
    Clean,
    /// The bounded wait expired. The unfinished run is checked on next startup.
    TimedOutInterrupted {
        mapping_id: MappingId,
        run_id: RunId,
    },
}

/// Result of consuming one Finder action file from `<finder_dir>/actions/*.json` (ADR 0002).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinderActionDispatch {
    Executed {
        file_name: String,
        action: ValidatedFinderAction,
    },
    UiRequested {
        file_name: String,
        action: ValidatedFinderAction,
    },
    Rejected {
        file_name: String,
        reason: String,
    },
    CommandFailed {
        file_name: String,
        action: ValidatedFinderAction,
        cause: String,
    },
}

/// Enriched view of a single recovery case returned by `InspectRecovery`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryCaseView {
    pub case: RecoveryCaseRecord,
    pub orphan_still_alive: Option<bool>,
}

/// Diagnostic inspection report returned by [`ManagerCommand::InspectRecovery`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub mapping_id: MappingId,
    pub state: MappingState,
    pub open_cases: Vec<RecoveryCaseView>,
    pub filter_migration_held: bool,
    pub workdir_files: Vec<String>,
    pub has_lock_file: bool,
    pub recent_runs: Vec<RunRecord>,
    /// True only when endpoint root & access-marker verification passed during inspection.
    pub identities_verified: bool,
    /// Human-readable result of endpoint identity verification.
    pub identity_check_detail: String,
}

/// Structured detail accompanying a durable command acceptance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOutcome {
    MappingAdded {
        mapping_id: MappingId,
    },
    DraftSaved {
        mapping_id: MappingId,
    },
    InitializationQueued {
        mapping_id: MappingId,
        direction: InitPreference,
    },
    InitializationPreflightQueued {
        mapping_id: MappingId,
    },
    RunQueued {
        mapping_id: MappingId,
    },
    RunPrioritized {
        mapping_id: MappingId,
    },
    ReadyMappingsQueued {
        mapping_ids: Vec<MappingId>,
    },
    Paused {
        mapping_id: MappingId,
    },
    Resumed {
        mapping_id: MappingId,
    },
    BandwidthLimitUpdated,
    DefaultRecoveryFolderUpdated,
    SchedulingPauseUpdated {
        paused: bool,
    },
    StopRequested {
        mapping_id: MappingId,
    },
    ForceStopped {
        mapping_id: MappingId,
    },
    RecoveryInspected(Box<RecoveryReport>),
    ConflictsAcknowledged {
        mapping_id: MappingId,
    },
    CheckAgainVerified {
        mapping_id: MappingId,
    },
    RecoveryCompleted {
        mapping_id: MappingId,
        resumed: bool,
    },
    RecoveryLocationChanged {
        mapping_id: MappingId,
    },
    MappingRemoved {
        mapping_id: MappingId,
    },
    ScheduleIntervalUpdated {
        mapping_id: MappingId,
        interval_secs: u64,
    },
    AccountRemoved {
        account_id: AccountId,
    },
}

/// Durable acknowledgment returned by [`SyncManager::execute`].
#[derive(Debug, Clone)]
pub struct CommandAcceptance {
    pub outcome: CommandOutcome,
    pub snapshot: Arc<StatusSnapshot>,
}

/// Resolves existing paths directly and non-existing recovery tails via their
/// longest existing ancestor so overlap checks work before recovery dirs are created.
struct AncestorAwarePathResolver;

impl PathResolver for AncestorAwarePathResolver {
    fn canonicalize(&self, path: &Path) -> Result<PathBuf, PathResolutionError> {
        resolve_absolute_path("path", path).map_err(|err| PathResolutionError {
            path: path.to_path_buf(),
            message: err.cause(),
        })
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

/// Validates that a recovery root candidate is not an existing non-directory
/// (regular file, symlink, etc.) and that its longest existing ancestor is a
/// directory so `create_dir_all` can safely create it later.
fn validate_recovery_root_dir_candidate<'a>(
    field: &str,
    path: &'a Path,
) -> Result<&'a Path, ManagerError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(ManagerError::PreflightRejected {
                    cause: format!(
                        "{field} `{}` exists and is not an ordinary directory.",
                        path.display()
                    ),
                    next_step:
                        "Choose a directory path for recovery copies (not an existing file or symbolic link)."
                            .to_string(),
                });
            }
            return Ok(path);
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(ManagerError::Io {
                cause: format!("Could not inspect {field} `{}`: {err}.", path.display()),
                next_step: "Verify permissions on the recovery directory path.".to_string(),
            });
        }
    }

    let mut cur = path.parent();
    while let Some(anc) = cur {
        match fs::symlink_metadata(anc) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(ManagerError::PreflightRejected {
                        cause: format!(
                            "Parent `{}` of {field} `{}` is not a directory.",
                            anc.display(),
                            path.display()
                        ),
                        next_step: "Choose a recovery directory under an existing directory."
                            .to_string(),
                    });
                }
                return Ok(anc);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                cur = anc.parent();
            }
            Err(err) => {
                return Err(ManagerError::Io {
                    cause: format!(
                        "Could not inspect ancestor `{}` of {field}: {err}.",
                        anc.display()
                    ),
                    next_step: "Verify permissions on the recovery directory path.".to_string(),
                });
            }
        }
    }
    Err(ManagerError::PreflightRejected {
        cause: format!(
            "No accessible directory contains {field} `{}`.",
            path.display()
        ),
        next_step: "Choose a folder on a connected drive.".to_owned(),
    })
}

fn unavailable_default_recovery_folder(path: &Path) -> ManagerError {
    ManagerError::PreflightRejected {
        cause: format!(
            "The default recovery folder `{}` is unavailable.",
            path.display()
        ),
        next_step: "Reconnect its drive or choose an existing folder in Preferences.".into(),
    }
}

fn recovery_preference_volume(
    probe: &dyn VolumeProbe,
    path: &Path,
) -> Result<MountedVolume, ManagerError> {
    if !fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
        || !fs::canonicalize(path).is_ok_and(|actual| actual == path)
    {
        return Err(unavailable_default_recovery_folder(path));
    }
    probe
        .probe(path)
        .map_err(|_| unavailable_default_recovery_folder(path))
}

fn validate_recovery_preference_disjoint(base: &Path, synced: &Path) -> Result<(), ManagerError> {
    validate_local_roots_disjoint(base, synced, &AncestorAwarePathResolver).map_err(|error| {
        ManagerError::PreflightRejected {
            cause: error.cause,
            next_step: "Choose a default recovery folder outside all synced folders.".into(),
        }
    })
}

fn validate_recovery_preference_layout(
    base: &Path,
    mappings: &[MappingRecord],
) -> Result<(), ManagerError> {
    for mapping in mappings {
        validate_recovery_preference_disjoint(base, &mapping.local_binding.resolved_path())?;
        if let RemoteEndpoint::LocalDir(path) = RemoteEndpoint::from_db_cols(
            &mapping.remote_endpoint_kind,
            &mapping.remote_endpoint_value,
        )? {
            validate_recovery_preference_disjoint(base, &path)?;
        }
    }
    Ok(())
}

struct LayoutCandidate<'a> {
    mapping_id: &'a MappingId,
    local_binding: &'a LocalBinding,
    remote_endpoint: RemoteEndpoint,
    local_recovery_root: PathBuf,
    cloud_recovery_path: &'a str,
}

/// Validates the COMPLETE layout across all mappings: Path1, local-fixture
/// Path2, local recovery roots, local remote-recovery roots, `state_dir`, and
/// `finder_dir`, BEFORE creating any recovery directory or writing any marker.
fn validate_complete_layout(
    existing: &[MappingRecord],
    extra: Option<&LayoutCandidate<'_>>,
    state_dir: &Path,
    finder_dir: &Path,
) -> Result<(), ManagerError> {
    let mut all_candidates: Vec<LayoutCandidate<'_>> = Vec::with_capacity(existing.len() + 1);
    for m in existing {
        let ep = RemoteEndpoint::from_db_cols(&m.remote_endpoint_kind, &m.remote_endpoint_value)?;
        all_candidates.push(LayoutCandidate {
            mapping_id: &m.id,
            local_binding: &m.local_binding,
            remote_endpoint: ep,
            local_recovery_root: m.local_recovery_root.clone(),
            cloud_recovery_path: m.cloud_recovery_path.as_str(),
        });
    }
    if let Some(cand) = extra {
        all_candidates.push(LayoutCandidate {
            mapping_id: cand.mapping_id,
            local_binding: cand.local_binding,
            remote_endpoint: cand.remote_endpoint.clone(),
            local_recovery_root: cand.local_recovery_root.clone(),
            cloud_recovery_path: cand.cloud_recovery_path,
        });
    }

    // 1. Run sync-core's local layout validation for all Path1 + local_recovery_root + state_dir.
    let layout_entries: Vec<LocalLayoutEntry> = all_candidates
        .iter()
        .map(|c| LocalLayoutEntry {
            mapping_id: c.mapping_id.clone(),
            local_binding: c.local_binding.clone(),
            local_recovery_root: c.local_recovery_root.clone(),
        })
        .collect();
    validate_local_layout(&layout_entries, state_dir, &AncestorAwarePathResolver)
        .map_err(ManagerError::ValidationList)?;

    // 2. Resolve every sync tree (Path1 + LocalDir Path2), every recovery root, state_dir, and finder_dir.
    let resolved_state = resolve_absolute_path("state_dir", state_dir)?;
    let resolved_finder = resolve_absolute_path("finder_status_dir", finder_dir)?;

    struct ResolvedEntry {
        id: String,
        path1: PathBuf,
        path2: Option<PathBuf>,
        local_rec: PathBuf,
        remote_rec: Option<PathBuf>,
    }

    let mut resolved = Vec::with_capacity(all_candidates.len());
    for c in &all_candidates {
        let path1 = resolve_absolute_path("path1", &c.local_binding.resolved_path())?;
        validate_recovery_root_dir_candidate("local_recovery_root", &c.local_recovery_root)?;
        let local_rec = resolve_absolute_path("local_recovery_root", &c.local_recovery_root)?;
        let (path2, remote_rec) = match &c.remote_endpoint {
            RemoteEndpoint::LocalDir(p2) => {
                let r_p2 = resolve_absolute_path("path2", p2)?;
                let raw_rec2 = Path::new(c.cloud_recovery_path);
                validate_recovery_root_dir_candidate("remote_recovery_root", raw_rec2)?;
                let r_rec2 = resolve_absolute_path("remote_recovery_root", raw_rec2)?;
                (Some(r_p2), Some(r_rec2))
            }
            RemoteEndpoint::DriveRemote { .. } | RemoteEndpoint::OtherRemote { .. } => (None, None),
        };
        resolved.push(ResolvedEntry {
            id: c.mapping_id.as_str().to_string(),
            path1,
            path2,
            local_rec,
            remote_rec,
        });
    }

    let reject = |cause: String, next_step: &str| {
        Err(ManagerError::PreflightRejected {
            cause,
            next_step: next_step.to_string(),
        })
    };

    // Check every mapping's sync roots & recovery roots against state_dir, finder_dir, and each other.
    for entry in &resolved {
        // Local recovery vs state_dir / finder_dir
        if paths_overlap(&entry.local_rec, &resolved_state) {
            return reject(
                format!(
                    "Local recovery directory `{}` for mapping `{}` overlaps FolderSync state directory `{}`.",
                    entry.local_rec.display(),
                    entry.id,
                    resolved_state.display()
                ),
                "Choose a local recovery directory outside FolderSync's state directory.",
            );
        }
        if paths_overlap(&entry.path1, &resolved_finder) {
            return reject(
                format!(
                    "Local folder `{}` for mapping `{}` overlaps Finder status directory `{}`.",
                    entry.path1.display(),
                    entry.id,
                    resolved_finder.display()
                ),
                "Keep synchronized folders separate from FolderSync's Finder handoff directory.",
            );
        }

        if let Some(p2) = &entry.path2 {
            if paths_overlap(&entry.path1, p2) {
                return reject(
                    format!(
                        "Local folder `{}` and remote destination `{}` overlap for mapping `{}`.",
                        entry.path1.display(),
                        p2.display(),
                        entry.id
                    ),
                    "Choose separate, non-nested directories for local and remote endpoints.",
                );
            }
            if paths_overlap(p2, &resolved_state) {
                return reject(
                    format!(
                        "Remote destination `{}` for mapping `{}` overlaps FolderSync state directory `{}`.",
                        p2.display(),
                        entry.id,
                        resolved_state.display()
                    ),
                    "Choose a remote destination outside FolderSync's private state directory.",
                );
            }
            if paths_overlap(p2, &resolved_finder) {
                return reject(
                    format!(
                        "Remote destination `{}` for mapping `{}` overlaps Finder status directory `{}`.",
                        p2.display(),
                        entry.id,
                        resolved_finder.display()
                    ),
                    "Choose a remote destination outside the Finder handoff directory.",
                );
            }
        }

        if let Some(rec2) = &entry.remote_rec {
            if paths_overlap(rec2, &resolved_state) {
                return reject(
                    format!(
                        "Remote recovery directory `{}` for mapping `{}` overlaps FolderSync state directory `{}`.",
                        rec2.display(),
                        entry.id,
                        resolved_state.display()
                    ),
                    "Choose a remote recovery directory outside FolderSync's state directory.",
                );
            }
            // Prevent backup_dir1 and backup_dir2 overlapping within the same mapping.
            if paths_overlap(&entry.local_rec, rec2) {
                return reject(
                    format!(
                        "Local recovery directory `{}` and remote recovery directory `{}` overlap for mapping `{}`.",
                        entry.local_rec.display(),
                        rec2.display(),
                        entry.id
                    ),
                    "Choose disjoint local and remote recovery directories.",
                );
            }
        }
    }

    // Cross-mapping checks: every sync root (Path1 or Path2) must be disjoint from
    // every other sync root (Path1 or Path2) and from every recovery root (local or remote).
    for (i, a) in resolved.iter().enumerate() {
        for (j, b) in resolved.iter().enumerate() {
            if i != j {
                if let (Some(p2a), Some(p2b)) = (&a.path2, &b.path2)
                    && paths_overlap(p2a, p2b)
                {
                    return reject(
                        format!(
                            "Remote destinations `{}` (`{}`) and `{}` (`{}`) overlap.",
                            p2a.display(),
                            a.id,
                            p2b.display(),
                            b.id
                        ),
                        "Choose disjoint remote directories for each mapping.",
                    );
                }
                if let Some(p2b) = &b.path2
                    && paths_overlap(&a.path1, p2b)
                {
                    return reject(
                        format!(
                            "Local folder `{}` (`{}`) overlaps remote destination `{}` (`{}`).",
                            a.path1.display(),
                            a.id,
                            p2b.display(),
                            b.id
                        ),
                        "Choose disjoint local and remote directories across all mappings.",
                    );
                }
            }
            // Recovery directories vs ALL sync roots (including same mapping).
            if let Some(p2a) = &a.path2
                && paths_overlap(p2a, &b.local_rec)
            {
                return reject(
                    format!(
                        "Local recovery directory `{}` (`{}`) overlaps remote destination `{}` (`{}`).",
                        b.local_rec.display(),
                        b.id,
                        p2a.display(),
                        a.id
                    ),
                    "Place recovery directories outside every synchronized tree.",
                );
            }
            if let Some(rec2b) = &b.remote_rec {
                if paths_overlap(&a.path1, rec2b) {
                    return reject(
                        format!(
                            "Remote recovery directory `{}` (`{}`) overlaps local folder `{}` (`{}`).",
                            rec2b.display(),
                            b.id,
                            a.path1.display(),
                            a.id
                        ),
                        "Place remote recovery directories outside every synchronized tree.",
                    );
                }
                if let Some(p2a) = &a.path2
                    && paths_overlap(p2a, rec2b)
                {
                    return reject(
                        format!(
                            "Remote recovery directory `{}` (`{}`) overlaps remote destination `{}` (`{}`).",
                            rec2b.display(),
                            b.id,
                            p2a.display(),
                            a.id
                        ),
                        "Place remote recovery directories outside every synchronized tree.",
                    );
                }
            }
        }
    }

    Ok(())
}

#[derive(Debug, Clone)]
enum QueuedJobKind {
    FilterChange(FilterJob),
    Prepared {
        generation_id: GenerationId,
        mode: RunMode,
        first_sync: Option<FirstSyncRequest>,
    },
    InitializePreflight {
        expected_direction: Option<InitPreference>,
        attempt_id: u64,
    },
}

#[derive(Debug, Clone)]
enum FirstSyncRequest {
    Fresh { inventory: RunInventory },
    Resume(Box<RunRecord>),
}

#[derive(Debug, Clone)]
struct QueuedJob {
    ticket: Uuid,
    automatic: bool,
    is_follow_up: bool,
    change_cause: Option<ChangeCause>,
    mapping_id: MappingId,
    kind: QueuedJobKind,
}

impl QueuedJob {
    fn admission_cause(&self, guard: &SharedState) -> AdmissionCause {
        if !self.automatic {
            return AdmissionCause::Manual;
        }
        match self.change_cause {
            Some(ChangeCause::Local) => return AdmissionCause::ChangeLocal,
            Some(ChangeCause::Drive) => return AdmissionCause::ChangeDrive,
            None => (),
        }
        let first_sync_retry = matches!(&self.kind,
            QueuedJobKind::Prepared { first_sync: Some(FirstSyncRequest::Resume(run)), .. }
                if run.is_backoff_failure() || run.retry_not_before.is_some());
        if first_sync_retry
            || guard
                .schedules
                .get(&self.mapping_id)
                .is_some_and(|schedule| schedule.retry_deadline().is_some())
        {
            AdmissionCause::Retry
        } else {
            AdmissionCause::Scheduled
        }
    }
}

struct ActiveRunControl {
    mapping_id: MappingId,
    run_id: RunId,
    bandwidth_limit_mib_s: Option<u32>,
    stopper: Option<Arc<dyn LaunchStopper>>,
    stop_requested: bool,
    volume_lost: bool,
    timed_out_during_shutdown: bool,
}

const FOLDER_SIZE_CACHE_TTL: TimeDelta = TimeDelta::minutes(5);
const FOLDER_SIZE_CACHE_CAPACITY: usize = 128;
const MAX_PREVIOUS_RECOVERY_ROOTS: usize = 5;
const AUXILIARY_STOP_TIMEOUT: Duration = Duration::from_secs(1);

/// Handle for an asynchronous account or sizing operation. Dropping the
/// handle leaves the operation running. Call `cancel` to request a stop.
#[derive(Debug)]
pub struct OperationHandle<T> {
    control: ProcessControl,
    result: mpsc::Receiver<Result<T, ManagerError>>,
}

/// Requests cancellation even while another thread owns the operation handle.
#[derive(Debug, Clone)]
pub struct OperationCanceller(ProcessControl);

impl OperationCanceller {
    pub fn cancel(&self) {
        self.0.cancel();
    }
}

impl<T> OperationHandle<T> {
    pub fn cancel(&self) {
        self.control.cancel();
    }

    pub fn canceller(&self) -> OperationCanceller {
        OperationCanceller(self.control.clone())
    }

    pub fn wait(self) -> Result<T, ManagerError> {
        self.result.recv().map_err(|_| ManagerError::Io {
            cause: "The account operation ended before reporting its result.".into(),
            next_step: "Check the current status and try again.".into(),
        })?
    }
}

fn restore_size_status(
    guard: &mut SharedState,
    key: &(AccountId, String),
    previous: Option<FolderSizeSnapshot>,
) {
    if let Some(previous) = previous {
        guard.folder_sizes.insert(key.clone(), previous);
    } else {
        guard.folder_sizes.remove(key);
    }
}

fn cancel_live_poll(guard: &SharedState) {
    if let Some(control) = &guard.active_live_poll {
        control.cancel();
    }
}

struct ManualSyncPriority<'a>(&'a ManagerInner);

impl<'a> ManualSyncPriority<'a> {
    fn acquire(inner: &'a ManagerInner) -> Self {
        let mut guard = inner.state.lock().unwrap();
        guard.manual_sync_preflights += 1;
        cancel_live_poll(&guard);
        // The scheduler clears this reservation only after releasing the
        // account lock. Manual endpoint checks acquire that same lock.
        drop(
            inner
                .worker_cv
                .wait_while(guard, |state| state.active_live_poll.is_some())
                .unwrap(),
        );
        Self(inner)
    }
}

impl Drop for ManualSyncPriority<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().manual_sync_preflights -= 1;
    }
}

fn cancel_auxiliary_operations(guard: &SharedState) {
    guard.preflight_control.cancel();
    cancel_live_poll(guard);
    if let Some((_, control)) = &guard.active_unchanged_check {
        control.cancel();
    }
    if let Some(active) = &guard.active_filter_change {
        active.control.cancel();
    }
    if let Some(control) = &guard.sizing {
        control.cancel();
    }
    if let Some((_, control)) = &guard.authorization {
        control.cancel();
    }
}

fn cancel_unchanged_check(guard: &SharedState, mapping: &MappingId) {
    if let Some((checked, control)) = &guard.active_unchanged_check
        && checked == mapping
    {
        control.cancel();
    }
}

fn cancel_mapping_jobs(guard: &mut SharedState, mapping_id: &MappingId) {
    cancel_unchanged_check(guard, mapping_id);
    if guard
        .active_run
        .as_ref()
        .is_some_and(|run| &run.mapping_id == mapping_id)
        || guard.preflight_mapping.as_ref() == Some(mapping_id)
    {
        guard.preflight_control.cancel();
    }
    if let Some((id, attempt)) = &guard.active_init_attempt
        && id == mapping_id
    {
        guard.preflight_control.cancel();
        guard.cancelled_init_attempts.insert(*attempt);
        guard.active_init_attempt = None;
    }
    guard.job_queue.retain(|job| {
        if &job.mapping_id != mapping_id {
            return true;
        }
        if let QueuedJobKind::InitializePreflight { attempt_id, .. } = job.kind {
            guard.cancelled_init_attempts.insert(attempt_id);
        }
        false
    });
    guard.cancel_filter_change(mapping_id);
}

pub(crate) fn drive_error(error: AccountError) -> ManagerError {
    match error {
        AccountError::Manager(error) => *error,
        AccountError::AuthenticationRequired {
            sign_in: Some(failure),
            ..
        } => ManagerError::GoogleSignIn(failure),
        error => ManagerError::PreflightRejected {
            cause: error.cause(),
            next_step: error.next_step(),
        },
    }
}

fn check_preview_cancellation(control: &ProcessControl) -> Result<(), ManagerError> {
    control
        .check()
        .map_err(|error| drive_error(rclone_adapter::LsJsonError::Process(error).into()))
}

fn account_worker_error(error: io::Error) -> ManagerError {
    ManagerError::Io {
        cause: format!("Could not start the account worker: {error}"),
        next_step: "Check system resources and try again.".into(),
    }
}

struct SharedState {
    store: SqliteStateStore,
    volumes: BTreeMap<MappingId, BoundVolume>,
    last_space_snapshot: DateTime<Utc>,
    device: DeviceRecord,
    snapshot_seq: u64,
    latest_snapshot: Arc<StatusSnapshot>,
    restart_required: bool,
    job_queue: VecDeque<QueuedJob>,
    active_run: Option<ActiveRunControl>,
    /// Cancellation for the worker's current initialization or pre-spawn checks.
    preflight_control: ProcessControl,
    active_filter_change: Option<ActiveFilterChange>,
    preflight_mapping: Option<MappingId>,
    next_init_attempt_id: u64,
    active_init_attempt: Option<(MappingId, u64)>,
    archive_originals: ArchivedOriginals,
    archive_problems: ArchiveProblems,
    archive_progress: Option<ArchiveStatus>,
    archive_suggestions: Option<CachedArchiveSuggestions>,
    cancelled_init_attempts: BTreeSet<u64>,
    scheduling_paused: bool,
    bandwidth_limit_mib_s: Option<u32>,
    default_recovery_folder: Option<(PathBuf, String)>,
    schedules: Schedules,
    folder_sizes: BTreeMap<(AccountId, String), FolderSizeSnapshot>,
    drive_poll_backoff: BTreeMap<AccountId, Instant>,
    drive_watches: BTreeMap<AccountId, change_detection::DriveWatch>,
    drive_feed_errors: BTreeMap<AccountId, DriveFeedErrorSnapshot>,
    active_live_poll: Option<ProcessControl>,
    manual_sync_preflights: usize,
    live_online: bool,
    offline_since: Option<DateTime<Utc>>,
    active_unchanged_check: Option<(MappingId, ProcessControl)>,
    skip_baselines: BTreeMap<MappingId, change_detection::SkipBaseline>,
    change_environment: u64,
    sizing: Option<ProcessControl>,
    authorization: Option<(AccountId, ProcessControl)>,
    worker_busy: bool,
    shutdown: bool,
    last_terminal_error: Option<(String, String)>,
    storage_blocked_mappings: BTreeSet<MappingId>,
}

#[derive(PartialEq, Eq)]
struct ArchiveSuggestionScope {
    mapping: MappingId,
    generation: GenerationId,
    binding: LocalBinding,
    last_run: Option<RunId>,
}

struct CachedArchiveSuggestions {
    scope: ArchiveSuggestionScope,
    checked_at: Instant,
    local: Option<LocalCheckpoint>,
    suggestions: Vec<ArchiveSuggestion>,
}

fn archive_suggestion_scope(
    mapping: &MappingRecord,
) -> Result<ArchiveSuggestionScope, ManagerError> {
    let available =
        mapping.state.readiness() == Readiness::Ready && mapping.state.execution == Execution::Idle;
    let generation = mapping
        .active_generation_id
        .clone()
        .filter(|_| available)
        .ok_or_else(|| ManagerError::InvalidState {
            mapping_id: mapping.id.clone(),
            cause: "Archive suggestions are available after the folder finishes syncing.".into(),
            next_step: "Check for suggestions when the folder is ready.".into(),
        })?;
    Ok(ArchiveSuggestionScope {
        mapping: mapping.id.clone(),
        generation,
        binding: mapping.local_binding.clone(),
        last_run: mapping.last_run_id.clone(),
    })
}

fn archive_suggestions_changed() -> ManagerError {
    ManagerError::PreflightRejected {
        cause: "The folder changed while checking archive suggestions.".into(),
        next_step: "Check for suggestions again.".into(),
    }
}

fn archive_folder_listing(
    choices: &ArchiveChoices,
    candidates: &[ArchiveSuggestion],
) -> ArchiveFolderListing {
    let suggestions = candidates
        .iter()
        .filter(|item| item.candidate.suggested)
        .filter(|suggestion| {
            !choices
                .get(&suggestion.candidate.name)
                .is_some_and(|choice| {
                    choice.origin == ArchiveChoiceOrigin::Declined
                        && choice.fingerprint.as_ref() == Some(&suggestion.fingerprint)
                })
        })
        .cloned()
        .collect();
    ArchiveFolderListing {
        eligible: candidates
            .iter()
            .map(|item| item.candidate.clone())
            .collect(),
        suggestions,
    }
}

struct ChangeCheckSources {
    drive_feed: crate::drive_changes::DriveFeed,
    local_journal: Box<dyn LocalJournal>,
}

impl Default for ChangeCheckSources {
    fn default() -> Self {
        Self {
            drive_feed: crate::drive_changes::DriveFeed::new(),
            local_journal: Box::new(NativeLocalJournal::default()),
        }
    }
}

struct ManagerInner {
    state_dir: PathBuf,
    accounts: AccountService,
    drive_feed: crate::drive_changes::DriveFeed,
    finder_writer: FinderStatusWriter,
    finder_heartbeat_interval: Option<Duration>,
    timed_out_shutdown: AtomicBool,
    clock: Arc<dyn Clock>,
    process_inspector: Arc<dyn ProcessInspector>,
    volume_probe: Arc<dyn VolumeProbe>,
    local_journal: Box<dyn LocalJournal>,
    launcher: Arc<dyn BisyncLauncher>,
    event_bus: EventBus,
    state: Mutex<SharedState>,
    worker_cv: Condvar,
    idle_cv: Condvar,
}

/// Single-process FolderSync manager owning the state lock, SQLite store,
/// single global sync worker, snapshot stream, and Finder status writer.
///
/// Shutdown joins the volume watcher and worker before `inner`
/// closes the SQLite connection. `_lock` releases the OS
/// `flock` LAST so no second instance can open SQLite during teardown.
pub struct SyncManager {
    worker_thread: Mutex<Option<JoinHandle<()>>>,
    volume_thread: Mutex<Option<JoinHandle<()>>>,
    scheduler_thread: Mutex<Option<JoinHandle<()>>>,
    inner: Arc<ManagerInner>,
    _lock: Arc<StateLock>,
}

impl SyncManager {
    /// Acquires the exclusive OS lock, opens/migrates SQLite, reconciles any
    /// unfinished runs from a previous crash, publishes the initial snapshot
    /// (including Finder `status.json`), and starts the background worker.
    pub fn open(config: ManagerConfig) -> Result<Self, ManagerError> {
        Self::open_with_volume_probe(config, Arc::new(OsVolumeProbe))
    }

    /// Opens a manager with an injectable mounted-volume probe.
    pub fn open_with_volume_probe(
        config: ManagerConfig,
        volume_probe: Arc<dyn VolumeProbe>,
    ) -> Result<Self, ManagerError> {
        Self::open_with_watcher(config, volume_probe, Box::new(NativeWatcher::new()))
    }

    /// Opens with injected volume and local-change sources.
    pub fn open_with_watcher(
        config: ManagerConfig,
        volume_probe: Arc<dyn VolumeProbe>,
        watcher: Box<dyn LocalChangeWatcher>,
    ) -> Result<Self, ManagerError> {
        Self::open_inner(
            config,
            volume_probe,
            watcher,
            None,
            ChangeCheckSources::default(),
        )
    }

    /// Opens with injected account dependencies, including the process runner
    /// and credential store. The account service uses the manager's state directory.
    pub fn open_with_account_config(
        config: ManagerConfig,
        accounts: AccountServiceConfig,
    ) -> Result<Self, ManagerError> {
        Self::open_inner(
            config,
            Arc::new(OsVolumeProbe),
            Box::new(NativeWatcher::new()),
            Some(accounts),
            ChangeCheckSources::default(),
        )
    }

    fn open_inner(
        config: ManagerConfig,
        volume_probe: Arc<dyn VolumeProbe>,
        watcher: Box<dyn LocalChangeWatcher>,
        accounts: Option<AccountServiceConfig>,
        change_sources: ChangeCheckSources,
    ) -> Result<Self, ManagerError> {
        let state_dir = resolve_state_dir(config.state_dir.as_deref())?;
        change_sources.local_journal.set_state_dir(&state_dir);

        let lock = Arc::new(StateLock::acquire(&state_dir)?);

        ensure_private_dir_under("accounts", &state_dir, &state_dir.join("accounts"))?;
        ensure_private_dir_under("mappings", &state_dir, &state_dir.join("mappings"))?;
        ensure_private_dir_under("runs", &state_dir, &state_dir.join("runs"))?;
        ensure_private_dir_under(
            "recovery-records",
            &state_dir,
            &state_dir.join("recovery-records"),
        )?;

        let finder_dir = match config.finder_status_dir {
            Some(dir) => {
                // Refuse symlinked handoff root or symlinked immediate parent BEFORE canonicalizing (HIGH #10).
                if let Some(parent) = dir.parent()
                    && let Ok(meta) = fs::symlink_metadata(parent)
                    && (meta.file_type().is_symlink() || !meta.is_dir())
                {
                    return Err(ManagerError::PreflightRejected {
                        cause: format!(
                            "Refused symbolic link or non-directory Finder handoff parent `{}`.",
                            parent.display()
                        ),
                        next_step: "Use an ordinary private directory for Finder status handoff."
                            .to_string(),
                    });
                }
                if let Ok(meta) = fs::symlink_metadata(&dir)
                    && (meta.file_type().is_symlink() || !meta.is_dir())
                {
                    return Err(ManagerError::PreflightRejected {
                        cause: format!(
                            "Refused symbolic link or non-directory Finder handoff directory `{}`.",
                            dir.display()
                        ),
                        next_step: "Use an ordinary private directory for Finder status handoff."
                            .to_string(),
                    });
                }
                resolve_absolute_path("finder_status_dir", &dir)?
            }
            None => ensure_private_dir_under("finder", &state_dir, &state_dir.join("finder"))?,
        };

        let finder_writer = FinderStatusWriter::with_notifier(finder_dir, config.finder_notifier);

        let mut store = SqliteStateStore::open(&state_dir.join("state.sqlite"))?;
        let now = config.clock.now_rfc3339();
        let default_device = DeviceRecord {
            id: DeviceId::new(format!("device-{}", Uuid::new_v4())),
            name: default_device_name(),
            created_at: now,
        };
        let device = store.ensure_device(&default_device)?;

        let event_bus = EventBus::new(config.event_buffer_capacity);
        reconcile_startup_state(
            &state_dir,
            &mut store,
            config.process_inspector.as_ref(),
            config.clock.as_ref(),
            &event_bus,
        )?;
        reclassify_first_sync_upload_limits(&state_dir, &mut store, config.clock.as_ref())?;

        let (archive_originals, archive_problems) =
            recover_setup_archives(&state_dir, &store, volume_probe.as_ref())?;
        let scheduling_paused = store.scheduling_paused(&device.id)?;
        let bandwidth_limit_mib_s = store.bandwidth_limit_mib_s(&device.id)?;
        let default_recovery_folder = store.default_recovery_folder(&device.id)?;
        let opened_at = config.clock.now_utc();
        let schedules = restore_schedules(&store, opened_at)?;

        let initial_snapshot = Arc::new(StatusSnapshot {
            sequence: 0,
            generated_at: config.clock.now_rfc3339(),
            active_job_mapping_id: None,
            checking_folders: false,
            restart_required: false,
            queue_order: Vec::new(),
            scheduling_paused,
            bandwidth_limit_mib_s,
            active_bandwidth_limit_mib_s: None,
            default_recovery_folder: default_recovery_folder
                .as_ref()
                .map(|(path, _)| path.clone()),
            mappings: Vec::new(),
            folder_sizes: Vec::new(),
            archives: Vec::new(),
        });

        let mut account_config =
            accounts.unwrap_or_else(|| AccountServiceConfig::with_state_dir(&state_dir));
        account_config.state_dir = state_dir.clone();
        account_config.acquire_state_lock = false;
        account_config.clock = Arc::clone(&config.clock);
        let accounts = AccountService::from_config(account_config).map_err(drive_error)?;
        let inner = Arc::new(ManagerInner {
            state_dir,
            accounts,
            finder_writer,
            finder_heartbeat_interval: config.finder_heartbeat_interval,
            timed_out_shutdown: AtomicBool::new(false),
            clock: config.clock,
            process_inspector: config.process_inspector,
            volume_probe,
            local_journal: change_sources.local_journal,
            launcher: config.launcher,
            event_bus,
            drive_feed: change_sources.drive_feed,
            state: Mutex::new(SharedState {
                store,
                volumes: BTreeMap::new(),
                last_space_snapshot: opened_at,
                device,
                snapshot_seq: 0,
                latest_snapshot: initial_snapshot,
                restart_required: false,
                job_queue: VecDeque::new(),
                active_run: None,
                preflight_control: ProcessControl::default(),
                active_filter_change: None,
                preflight_mapping: None,
                next_init_attempt_id: 0,
                active_init_attempt: None,
                archive_originals,
                archive_problems,
                archive_progress: None,
                archive_suggestions: None,
                cancelled_init_attempts: BTreeSet::new(),
                scheduling_paused,
                bandwidth_limit_mib_s,
                default_recovery_folder,
                schedules,
                folder_sizes: BTreeMap::new(),
                drive_poll_backoff: BTreeMap::new(),
                drive_watches: BTreeMap::new(),
                drive_feed_errors: BTreeMap::new(),
                active_live_poll: None,
                manual_sync_preflights: 0,
                live_online: false,
                offline_since: None,
                active_unchanged_check: None,
                skip_baselines: BTreeMap::new(),
                change_environment: 0,
                sizing: None,
                authorization: None,
                worker_busy: false,
                shutdown: false,
                last_terminal_error: None,
                storage_blocked_mappings: BTreeSet::new(),
            }),
            worker_cv: Condvar::new(),
            idle_cv: Condvar::new(),
        });

        refresh_volumes(&inner)?;
        {
            let mut guard = inner.state.lock().unwrap();
            if guard.snapshot_seq == 0 {
                publish_updated_snapshot(&inner, &mut guard)?;
            }
        }
        let worker_inner = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("foldersync-worker".to_string())
            .spawn(move || worker_loop(worker_inner))
            .map_err(|err| ManagerError::Io {
                cause: format!("Failed to spawn FolderSync worker thread: {err}."),
                next_step: "Check system thread limits and retry.".to_string(),
            })?;

        let manager = Self {
            worker_thread: Mutex::new(Some(handle)),
            volume_thread: Mutex::new(None),
            scheduler_thread: Mutex::new(None),
            inner,
            _lock: lock,
        };
        let volume_inner = Arc::clone(&manager.inner);
        let volume_watcher = thread::Builder::new()
            .name("foldersync-volumes".to_owned())
            .spawn(move || volume_watch_loop(&volume_inner))
            .map_err(|err| ManagerError::Io {
                cause: format!("Failed to start the disk watcher: {err}."),
                next_step: "Check system thread limits and retry.".to_owned(),
            })?;
        *manager.volume_thread.lock().unwrap() = Some(volume_watcher);
        let scheduling_inner = Arc::clone(&manager.inner);
        let scheduler = thread::Builder::new()
            .name("foldersync-scheduler".to_owned())
            .spawn(move || scheduling_loop(&scheduling_inner, watcher))
            .map_err(|err| ManagerError::Io {
                cause: format!("Failed to start automatic scheduling: {err}."),
                next_step: "Check system thread limits and retry.".to_owned(),
            })?;
        *manager.scheduler_thread.lock().unwrap() = Some(scheduler);
        Ok(manager)
    }

    pub fn state_dir(&self) -> &Path {
        &self.inner.state_dir
    }

    pub fn finder_status_dir(&self) -> &Path {
        self.inner.finder_writer.dir()
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn notify_worker_for_test(&self) {
        let _guard = self.inner.state.lock().unwrap();
        self.inner.worker_cv.notify_all();
    }

    /// Registers a local-fixture account backed by an isolated throwaway empty
    /// `rclone.conf` inside `<state_dir>/accounts/<id>/rclone.conf` (`0600`).
    pub fn register_local_fixture_account(
        &self,
        account_id: impl Into<AccountId>,
        display_name: impl Into<String>,
    ) -> Result<AccountRecord, ManagerError> {
        self.register_local_fixture_account_with_root(account_id, display_name, None)
    }

    /// Registers a local-fixture account and persists an optional parent directory
    /// path in `remote_root_folder_id` so the folder catalog survives restarts (HIGH #3).
    pub fn register_local_fixture_account_with_root(
        &self,
        account_id: impl Into<AccountId>,
        display_name: impl Into<String>,
        parent_dir: Option<&Path>,
    ) -> Result<AccountRecord, ManagerError> {
        let account_id = account_id.into();
        validate_safe_path_id("account_id", account_id.as_str())?;

        let remote_root_folder_id = match parent_dir {
            Some(dir) => {
                let meta = fs::symlink_metadata(dir).map_err(|err| ManagerError::Io {
                    cause: format!(
                        "Account parent folder `{}` does not exist or cannot be accessed: {err}.",
                        dir.display()
                    ),
                    next_step: "Choose an existing folder containing the collections to sync."
                        .to_string(),
                })?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(ManagerError::PreflightRejected {
                        cause: format!(
                            "Account parent folder `{}` must be an ordinary directory.",
                            dir.display()
                        ),
                        next_step: "Choose an ordinary directory for this account.".to_string(),
                    });
                }
                fs::canonicalize(dir)
                    .map_err(|err| ManagerError::Io {
                        cause: format!(
                            "Could not resolve account parent folder `{}`: {err}.",
                            dir.display()
                        ),
                        next_step: "Confirm the folder exists and is readable.".to_string(),
                    })?
                    .to_string_lossy()
                    .into_owned()
            }
            None => "local-root".to_string(),
        };

        let raw_account_dir = self
            .inner
            .state_dir
            .join("accounts")
            .join(account_id.as_str());
        let account_dir =
            ensure_private_dir_under("account_dir", &self.inner.state_dir, &raw_account_dir)?;
        let config_path = account_dir.join("rclone.conf");
        reject_symlinks_under_root("account_config", &self.inner.state_dir, &config_path)?;
        if !config_path.exists() {
            write_private_file_under("account_config", &self.inner.state_dir, &config_path, b"")?;
        }
        let now = self.inner.clock.now_rfc3339();
        let record = AccountRecord {
            id: account_id,
            display_name: display_name.into(),
            kind: "local_fixture".to_string(),
            remote_name: "local".to_string(),
            remote_root_folder_id,
            config_path,
            auth_status: "ready".to_string(),
            created_at: now.clone(),
            updated_at: now,
        };
        let guard = self.inner.state.lock().unwrap();
        guard.store.upsert_account(&record)?;
        Ok(record)
    }

    /// Runs the exact same non-mutating preflight checks as initialization
    /// (volume detection, cross-mapping layout/recovery disjointness, cloud
    /// collection disjointness, endpoint inventory, and direction decision)
    /// so the setup wizard and actual preflight always agree (HIGH #2).
    pub fn preflight_mapping_preview(
        &self,
        cmd: &AddMappingCommand,
        editing_id: Option<&MappingId>,
    ) -> Result<PreflightPreview, ManagerError> {
        self.preflight_mapping_preview_with_archives(cmd, editing_id, &ArchiveChoices::new())
    }

    /// Previews explicitly selected archives without writing to either endpoint.
    pub fn preflight_mapping_preview_with_archives(
        &self,
        cmd: &AddMappingCommand,
        editing_id: Option<&MappingId>,
        archive_folders: &ArchiveChoices,
    ) -> Result<PreflightPreview, ManagerError> {
        self.preflight_mapping_preview_controlled(
            cmd,
            editing_id,
            archive_folders,
            &ProcessControl::default(),
            &mut |_| {},
        )
    }

    pub fn preflight_mapping_preview_controlled(
        &self,
        cmd: &AddMappingCommand,
        editing_id: Option<&MappingId>,
        archive_folders: &ArchiveChoices,
        cancellation: &ProcessControl,
        progress: &mut impl FnMut(PreflightPhase),
    ) -> Result<PreflightPreview, ManagerError> {
        self.preflight_mapping_preview_cached(
            cmd,
            editing_id,
            archive_folders,
            cancellation,
            progress,
            &mut WizardInventoryCache::default(),
        )
    }

    pub fn preflight_mapping_preview_cached(
        &self,
        cmd: &AddMappingCommand,
        editing_id: Option<&MappingId>,
        archive_folders: &ArchiveChoices,
        cancellation: &ProcessControl,
        progress: &mut impl FnMut(PreflightPhase),
        cache: &mut WizardInventoryCache,
    ) -> Result<PreflightPreview, ManagerError> {
        check_preview_cancellation(cancellation)?;
        let local_path = cmd.local_binding.resolved_path();
        let detected_volume = detect_volume_with(self.inner.volume_probe.as_ref(), &local_path)
            .map_err(|e| e.cause());

        let (existing, device_id, previous_archives) = {
            let guard = self.inner.state.lock().unwrap();
            let list: Vec<MappingRecord> = guard
                .store
                .list_mappings()?
                .into_iter()
                .filter(|m| editing_id != Some(&m.id))
                .collect();
            (
                list,
                guard.device.id.clone(),
                editing_id
                    .and_then(|id| guard.archive_originals.get(id))
                    .cloned()
                    .unwrap_or_default(),
            )
        };

        let is_drive = matches!(cmd.remote_endpoint, RemoteEndpoint::DriveRemote { .. });
        let mut exclusions = effective_exclusions(&cmd.extra_exclusions)?;
        exclusions.extend(archive_staging_filter(archive_folders));
        let local = cached_local_listing(&mut cache.local, &local_path, || {
            list_local_endpoint(&local_path, &mut |count| {
                progress(PreflightPhase::Local(count));
                check_preview_cancellation(cancellation)
            })
        });
        check_preview_cancellation(cancellation)?;

        if is_drive
            && cache.drive.as_ref().is_none_or(|cached| {
                cached.account != cmd.account_id || cached.requested != cmd.collection
            })
        {
            let drive = self
                .mapping_drive(cmd, cancellation)?
                .expect("Drive account resolved")
                .with_command_timeouts(cancellation, DRIVE_COMMAND_TIMEOUT);
            progress(PreflightPhase::Drive);
            let collection = drive
                .verify_collection(&cmd.collection)
                .map_err(drive_error)?;
            let (remote, recovery) = drive_mapping_paths(&drive, &collection);
            let listing = list_drive_endpoint(&drive, &collection).map_err(|error| error.cause());
            check_preview_cancellation(cancellation)?;
            cache.drive = Some(CachedDriveListing {
                account: cmd.account_id.clone(),
                requested: cmd.collection.clone(),
                collection,
                remote,
                recovery,
                listing,
            });
        }
        let drive = cache.drive.as_mut().filter(|_| is_drive);
        let (collection, remote_endpoint, cloud_recovery_path) = drive.as_ref().map_or_else(
            || {
                (
                    cmd.collection.clone(),
                    cmd.remote_endpoint.clone(),
                    cmd.cloud_recovery_path.clone(),
                )
            },
            |cached| {
                (
                    cached.collection.clone(),
                    cached.remote.clone(),
                    cached.recovery.clone(),
                )
            },
        );
        let candidate = LayoutCandidate {
            mapping_id: &cmd.id,
            local_binding: &cmd.local_binding,
            remote_endpoint: remote_endpoint.clone(),
            local_recovery_root: cmd.local_recovery_root.clone(),
            cloud_recovery_path: &cloud_recovery_path,
        };
        let mut layout_error = validate_complete_layout(
            &existing,
            Some(&candidate),
            &self.inner.state_dir,
            self.inner.finder_writer.dir(),
        )
        .err()
        .map(|e| e.cause());

        if layout_error.is_none() {
            layout_error = validate_mapping_collections(
                &existing,
                &cmd.account_id,
                &collection,
                &device_id,
                is_drive,
            )
            .err()
            .map(|err| err.cause());
        }

        let (local_inventory, local_names) = match local {
            Ok(listing) => (
                listing
                    .local_rename_inventory(
                        &collection,
                        &exclusions,
                        true,
                        cache.previous_filters.as_ref(),
                    )
                    .map_err(|error| error.cause()),
                listing.root_names.as_slice(),
            ),
            Err(error) => (Err(error.cause()), &[][..]),
        };
        let remote = match &remote_endpoint {
            RemoteEndpoint::LocalDir(root) => {
                cached_local_listing(&mut cache.fixture, root, || {
                    progress(PreflightPhase::LocalDestination);
                    list_local_endpoint(root, &mut |_| check_preview_cancellation(cancellation))
                })
                .map_err(|error| error.cause())
            }
            RemoteEndpoint::DriveRemote { .. } => drive
                .expect("Drive listing is cached")
                .listing
                .as_mut()
                .map_err(|error| error.clone()),
            RemoteEndpoint::OtherRemote { .. } => {
                Err("This remote does not support first sync.".into())
            }
        };
        let (remote_inventory, remote_names) = match remote {
            Ok(listing) => (
                listing
                    .inventory(&collection, &exclusions)
                    .map_err(|error| error.cause()),
                listing.root_names.as_slice(),
            ),
            Err(error) => (Err(error), &[][..]),
        };
        check_preview_cancellation(cancellation)?;

        let direction = match (&local_inventory, &remote_inventory) {
            (Ok(l), Ok(r)) => {
                let l_inv = crate::init::EndpointInventory {
                    root: l.root.clone(),
                    classification: l.classification,
                    item_count: l.all_items_count,
                    has_valid_marker: l.has_valid_marker,
                    file_count: l.file_count,
                    total_bytes: l.total_bytes,
                };
                let r_inv = crate::init::EndpointInventory {
                    root: r.root.clone(),
                    classification: r.classification,
                    item_count: r.all_items_count,
                    has_valid_marker: r.has_valid_marker,
                    file_count: r.file_count,
                    total_bytes: r.total_bytes,
                };
                decide_init_direction(&cmd.id, &l_inv, &r_inv, None).map_err(|e| e.cause())
            }
            (Err(e), _) => Err(format!("Can't check local folder: {e}")),
            (_, Err(e)) => Err(format!("Can't check destination folder: {e}")),
        };

        let mut archive_errors = Vec::new();
        let mut checked_archives = ArchiveChoices::new();
        let archive_volume = if cmd.archived_originals_root.is_none()
            && !has_selected_archives(archive_folders)
            && local_inventory
                .as_ref()
                .is_ok_and(|inventory| inventory.archive_candidates.is_empty())
        {
            None
        } else {
            self.inner.volume_probe.probe(&local_path).ok()
        };
        let archive_holding_folder = match archive_volume
            .as_ref()
            .map(|volume| {
                holding_folder(
                    &volume.mount_path,
                    cmd.archived_originals_root.as_deref(),
                    collection_name(&collection),
                )
            })
            .transpose()
        {
            Ok(path) => path,
            Err(error) => {
                archive_errors.push(error.cause());
                None
            }
        };
        let mut archive_zip_bytes = 0_u64;
        let pending: Vec<_> = archive_folders
            .iter()
            .filter(|(folder, choice)| {
                choice.origin != ArchiveChoiceOrigin::Declined
                    && !local_inventory.as_ref().is_ok_and(|inventory| {
                        archive_root_will_be_renamed(folder, &inventory.name_renames)
                    })
                    && !previous_archives
                        .iter()
                        .any(|record| &record.subfolder == *folder)
            })
            .collect();
        if !pending.is_empty() || cmd.archived_originals_root.is_some() {
            progress(PreflightPhase::Archives);
            if let Some((volume, holding)) =
                archive_volume.as_ref().zip(archive_holding_folder.as_ref())
            {
                let check = || -> Result<(), ManagerError> {
                    validate_archive_layout(
                        &self.inner,
                        holding,
                        cmd.archived_originals_root.as_deref(),
                        volume,
                        &candidate,
                        &existing,
                    )?;
                    if pending.is_empty() {
                        return Ok(());
                    }
                    let root = fs::canonicalize(&local_path).map_err(|err| {
                        archive_rejected(format!("Could not inspect the archive source: {err}."))
                    })?;
                    for (folder, choice) in pending {
                        check_preview_cancellation(cancellation)?;
                        let checked = check_archive_selection(
                            &root,
                            holding,
                            folder,
                            &exclusions,
                            remote_names,
                            Some(local_names),
                        )
                        .and_then(|_| {
                            let repairs = ArchiveNameRepairs::for_folder(
                                folder,
                                local_inventory
                                    .as_ref()
                                    .map_or(&[], |inv| inv.name_renames.as_slice()),
                            );
                            let inputs = archive_inputs_with_repairs(
                                &root,
                                folder,
                                &exclusions,
                                &repairs,
                                &|| cancellation.check().is_err(),
                            )?;
                            check_archive_inputs(
                                folder,
                                &inputs,
                                choice,
                                self.inner.clock.now_utc().timestamp(),
                            )
                            .map(|fingerprint| (fingerprint, estimated_zip_size(&inputs.files)))
                        });
                        match checked {
                            Ok((fingerprint, estimate)) => {
                                archive_zip_bytes = archive_zip_bytes.saturating_add(estimate);
                                checked_archives.insert(
                                    folder.clone(),
                                    ArchiveChoice {
                                        origin: choice.origin,
                                        fingerprint: Some(fingerprint),
                                    },
                                );
                            }
                            Err(err) => archive_errors.push(err.cause()),
                        }
                    }
                    Ok(())
                };
                if let Err(err) = check() {
                    archive_errors.push(err.cause());
                }
            } else if archive_errors.is_empty() {
                archive_errors
                    .push("Could not verify the volume for the archived originals.".into());
            }
        }

        Ok(PreflightPreview {
            detected_volume,
            layout_error,
            local_inventory,
            remote_inventory,
            direction,
            archive_errors,
            checked_archives,
            archive_holding_folder,
            archive_required_bytes: if archive_zip_bytes == 0 {
                0
            } else {
                crate::archive_space_required(archive_zip_bytes)
            },
        })
    }

    /// Previews a replacement filter set without mutating the mapping or its baseline.
    /// Supply all user exclusions; FolderSync always includes its built-in exclusions.
    pub fn propose_filter_change(
        &self,
        mapping_id: &MappingId,
        extra_exclusions: BTreeSet<String>,
    ) -> Result<FilterChangePreview, ManagerError> {
        self.propose_filter_change_controlled(
            mapping_id,
            extra_exclusions,
            &ProcessControl::default(),
            &mut |_| {},
        )
    }

    pub fn propose_filter_change_controlled(
        &self,
        mapping_id: &MappingId,
        mut extra_exclusions: BTreeSet<String>,
        cancellation: &ProcessControl,
        progress: &mut impl FnMut(PreflightPhase),
    ) -> Result<FilterChangePreview, ManagerError> {
        let mapping = lookup_mapping(&self.inner.state.lock().unwrap().store, mapping_id)?;
        let previous_generation_id =
            mapping
                .active_generation_id
                .clone()
                .ok_or_else(|| ManagerError::InvalidState {
                    mapping_id: mapping_id.clone(),
                    cause: "Changes to an established baseline require verified first sync."
                        .to_owned(),
                    next_step: "Review first-sync setup before saving exclusions.".to_owned(),
                })?;
        let mut old: BTreeSet<_> = mapping.exclusions.iter().cloned().collect();
        // The staging rule is part of both generations even though it isn't a
        // user choice and is absent from the stored selection.
        let staging_filter = archive_staging_filter(&mapping.archive_folders);
        old.extend(staging_filter.clone());
        extra_exclusions.extend(staging_filter);
        let new = effective_exclusions(&extra_exclusions)?;
        let cmd = AddMappingCommand {
            id: mapping.id,
            account_id: mapping.account_id,
            collection: mapping.collection,
            local_binding: mapping.local_binding,
            remote_endpoint: RemoteEndpoint::from_db_cols(
                &mapping.remote_endpoint_kind,
                &mapping.remote_endpoint_value,
            )?,
            local_recovery_root: mapping.local_recovery_root,
            cloud_recovery_path: mapping.cloud_recovery_path,
            archived_originals_root: None,
            extra_exclusions,
            max_delete_percent: mapping.max_delete_percent,
            schedule_interval: Duration::from_secs(mapping.schedule_interval_secs),
        };
        let mut cache = WizardInventoryCache {
            previous_filters: old.is_subset(&new).then(|| old.clone()),
            ..WizardInventoryCache::default()
        };
        check_preview_cancellation(cancellation)?;
        let _priority = matches!(cmd.remote_endpoint, RemoteEndpoint::DriveRemote { .. })
            .then(|| ManualSyncPriority::acquire(&self.inner));
        let preflight = self.preflight_mapping_preview_cached(
            &cmd,
            Some(mapping_id),
            &ArchiveChoices::new(),
            cancellation,
            progress,
            &mut cache,
        )?;
        let mut preview = FilterChangePreview {
            mapping_id: mapping_id.clone(),
            previous_generation_id,
            effective_exclusions: new.iter().cloned().collect(),
            added_exclusions: new.difference(&old).cloned().collect(),
            removed_exclusions: old.difference(&new).cloned().collect(),
            preflight,
            cloud_move_counts: None,
        };
        if preview.is_narrowing()
            && preview.preflight.layout_error.is_none()
            && matches!(cmd.remote_endpoint, RemoteEndpoint::DriveRemote { .. })
        {
            preview.cloud_move_counts = Some(filter_change::preview_move_counts(
                &self.inner,
                &cmd,
                &old,
                &preview.added_exclusions,
                cancellation,
            )?);
        }
        Ok(preview)
    }

    /// Queues a narrowing migration or the existing first-sync preflight.
    pub fn apply_filter_change(
        &self,
        preview: FilterChangePreview,
    ) -> Result<CommandAcceptance, ManagerError> {
        let mut guard = self.inner.state.lock().unwrap();
        require_current_engine(&self.inner, &mut guard)?;
        let mut mapping = lookup_mapping(&guard.store, &preview.mapping_id)?;
        let narrowing = preview.is_narrowing();
        if guard.shutdown
            || guard.filter_change_running(&mapping.id)
            || filter_change::pending_archive(&self.inner.state_dir, &mapping.id)?
            || guard.storage_blocked_mappings.contains(&mapping.id)
            || mapping.active_generation_id.as_ref() != Some(&preview.previous_generation_id)
            || mapping.state.readiness() != Readiness::Ready
            || !matches!(mapping.state.execution, Execution::Idle | Execution::Queued)
        {
            return Err(ManagerError::InvalidState {
                mapping_id: mapping.id,
                cause: "Folder selection changed or the mapping is busy or held.".to_owned(),
                next_step: "Wait for the active run to finish or resolve the hold, then review the selection again.".to_owned(),
            });
        }
        if let Some(blocking) =
            find_blocking_global_orphan(&guard.store, self.inner.process_inspector.as_ref())?
        {
            return Err(ManagerError::ActiveJobConflict {
                active_mapping_id: blocking.mapping_id.clone(),
                cause: format!(
                    "Cannot start first sync while `{}` has an unresolved hold ({}).",
                    blocking.mapping_id,
                    plain_recovery_reason_label(&blocking.reason_kind)
                ),
                next_step:
                    "Open recovery details to resolve the earlier sync process before starting another sync."
                        .to_string(),
            });
        }
        if preview.added_exclusions.is_empty() && preview.removed_exclusions.is_empty() {
            return Err(ManagerError::PreflightRejected {
                cause: "The exclusion set has not changed.".to_owned(),
                next_step: "Change the selection before starting a new setup.".to_owned(),
            });
        }
        if let Some(cause) = preview
            .preflight
            .layout_error
            .clone()
            .or_else(|| preview.preflight.detected_volume.as_ref().err().cloned())
        {
            return Err(ManagerError::PreflightRejected {
                cause,
                next_step: "Correct the folder setup and review the new selection again."
                    .to_owned(),
            });
        }
        if narrowing {
            for inventory in [
                &preview.preflight.local_inventory,
                &preview.preflight.remote_inventory,
            ] {
                let inventory = inventory
                    .as_ref()
                    .map_err(|cause| filter_change::rejected(cause.clone()))?;
                if let Some(cause) = inventory
                    .marker_conflict
                    .as_ref()
                    .or(inventory.name_findings.first())
                {
                    return Err(filter_change::rejected(cause.clone()));
                }
                if !inventory.symlinks.is_empty() || !inventory.special_files.is_empty() {
                    return Err(filter_change::rejected(
                        "Remove unsupported items from the sync scope before changing exclusions.",
                    ));
                }
            }
            let generation = active_generation(&guard.store, &mapping)?
                .ok_or_else(|| filter_change::rejected("The verified generation is missing."))?;
            if !guard
                .store
                .list_open_recovery_cases(&mapping.id)?
                .is_empty()
                || mapping.unreviewed_conflict_run_id.is_some()
            {
                return Err(filter_change::rejected(
                    "Resolve the mapping's recovery or conflicts before changing exclusions.",
                ));
            }
            return filter_change::queue(
                &self.inner,
                &mut guard,
                mapping,
                FilterJob::Apply {
                    generation_id: generation.id,
                    exclusions: preview.effective_exclusions,
                },
            );
        }
        let direction = preview.preflight.direction.map_err(|cause| ManagerError::PreflightRejected {
            cause,
            next_step: "Review both folders and preserve the existing copies before initializing again.".to_owned(),
        })?;

        mapping.state = MappingState::new(
            Readiness::NeedsInitialization,
            Execution::Queued,
            mapping.state.intent,
        );
        mapping.scheduling_enabled = false;
        mapping.active_generation_id = None;
        mapping.exclusions =
            configured_exclusions(preview.effective_exclusions, &mapping.archive_folders);
        mapping.updated_at = self.inner.clock.now_rfc3339();
        guard.store.update_mapping_runtime(&mapping)?;
        guard.schedules.remove(&mapping.id);
        guard.job_queue.retain(|job| job.mapping_id != mapping.id);
        guard.next_init_attempt_id += 1;
        let attempt_id = guard.next_init_attempt_id;
        guard.job_queue.push_front(QueuedJob {
            ticket: Uuid::new_v4(),
            automatic: false,
            is_follow_up: false,
            change_cause: None,
            mapping_id: mapping.id.clone(),
            kind: QueuedJobKind::InitializePreflight {
                expected_direction: Some(direction),
                attempt_id,
            },
        });
        self.inner.worker_cv.notify_all();
        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;
        Ok(CommandAcceptance {
            outcome: CommandOutcome::InitializationPreflightQueued {
                mapping_id: mapping.id,
            },
            snapshot,
        })
    }

    pub fn execute(&self, cmd: ManagerCommand) -> Result<CommandAcceptance, ManagerError> {
        match cmd {
            ManagerCommand::AddMapping(add) => {
                self.handle_add_mapping(*add, false, ArchiveChoices::new())
            }
            ManagerCommand::SaveDraftMapping(add) => {
                self.handle_add_mapping(*add, true, ArchiveChoices::new())
            }
            ManagerCommand::Initialize(init) => self.handle_initialize(init),
            ManagerCommand::StartInitialize(init) => self.handle_start_initialize(init, false),
            ManagerCommand::ResumeFirstSync { mapping_id } => self.handle_start_initialize(
                InitializeCommand {
                    mapping_id,
                    expected_direction: None,
                },
                true,
            ),
            ManagerCommand::RunNow { mapping_id } => self.handle_run_now(mapping_id),
            ManagerCommand::SyncReadyMappings => self.handle_sync_ready_mappings(),
            ManagerCommand::Pause { mapping_id } => self.handle_pause(mapping_id),
            ManagerCommand::Resume { mapping_id } => self.handle_resume(mapping_id),
            ManagerCommand::SetBandwidthLimit(limit) => self.handle_set_bandwidth_limit(limit),
            ManagerCommand::SetDefaultRecoveryFolder(path) => {
                self.handle_set_default_recovery_folder(path)
            }
            ManagerCommand::SetSchedulingPaused { paused } => {
                self.handle_set_scheduling_paused(paused)
            }
            ManagerCommand::StopRun { mapping_id } => self.handle_stop_run(mapping_id, false),
            ManagerCommand::ForceStop { mapping_id } => self.handle_stop_run(mapping_id, true),
            ManagerCommand::InspectRecovery { mapping_id } => {
                self.handle_inspect_recovery(mapping_id)
            }
            ManagerCommand::AcknowledgeConflicts { mapping_id } => {
                self.handle_acknowledge_conflicts(mapping_id)
            }
            ManagerCommand::CheckAgain { mapping_id } => self.handle_check_again(mapping_id),
            ManagerCommand::CompleteRecovery {
                mapping_id,
                resume_and_run,
            } => self.handle_complete_recovery(mapping_id, resume_and_run),
            ManagerCommand::RemoveMapping { mapping_id } => self.handle_remove_mapping(mapping_id),
            ManagerCommand::DiscardDraft { mapping_id } => self.handle_remove_mapping(mapping_id),
            ManagerCommand::SetScheduleInterval {
                mapping_id,
                interval_secs,
            } => self.handle_set_schedule_interval(mapping_id, interval_secs),
            ManagerCommand::ChangeLocalRecoveryRoot { mapping_id, path } => {
                self.handle_change_local_recovery_root(mapping_id, &path)
            }
            ManagerCommand::RemoveAccount { account_id } => self.handle_remove_account(account_id),
        }
    }

    pub fn add_mapping(&self, cmd: AddMappingCommand) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::AddMapping(Box::new(cmd)))
    }

    /// Chooses where the next run will store local recovery copies. Earlier runs keep their paths.
    pub fn change_local_recovery_root(
        &self,
        mapping_id: &MappingId,
        path: &Path,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::ChangeLocalRecoveryRoot {
            mapping_id: mapping_id.clone(),
            path: path.to_path_buf(),
        })
    }

    pub fn detect_recovery_volume(&self, path: &Path) -> Result<MountedVolume, ManagerError> {
        detect_recovery_volume_with(self.inner.volume_probe.as_ref(), path)
    }

    /// Persists archive selections made on the wizard's Review step. Archive
    /// preparation starts only when the mapping's first sync is started.
    pub fn add_mapping_with_archives(
        &self,
        mut cmd: AddMappingCommand,
        archive_folders: ArchiveChoices,
    ) -> Result<CommandAcceptance, ManagerError> {
        let archive_folders = if has_selected_archives(&archive_folders) {
            let preview = self.preflight_mapping_preview_with_archives(
                &cmd,
                Some(&cmd.id),
                &archive_folders,
            )?;
            validate_archive_preview(preview)?
        } else {
            ArchiveChoices::new()
        };
        if archive_folders.is_empty() {
            cmd.archived_originals_root = None;
        }
        self.handle_add_mapping(cmd, false, archive_folders)
    }

    /// Reuse the wizard's fresh Start inventory when checking the exact archive selection.
    pub fn prepare_first_sync_mapping(
        &self,
        mut cmd: AddMappingCommand,
        archives: ArchiveChoices,
        cancellation: &ProcessControl,
        cache: &mut WizardInventoryCache,
    ) -> Result<PreparedFirstSync, ManagerError> {
        let archives = if has_selected_archives(&archives) {
            let preview = self.preflight_mapping_preview_cached(
                &cmd,
                Some(&cmd.id),
                &archives,
                cancellation,
                &mut |_| {},
                cache,
            )?;
            validate_archive_preview(preview)?
        } else {
            ArchiveChoices::new()
        };
        if archives.is_empty() {
            cmd.archived_originals_root = None;
        }
        let control = cancellation.with_fresh_timeout(DRIVE_COMMAND_TIMEOUT);
        let drive = self.mapping_drive(&cmd, &control)?;
        self.prepare_mapping(cmd, drive.as_ref())
            .map(|prepared| PreparedFirstSync(prepared, archives))
    }

    pub fn commit_prepared_first_sync(
        &self,
        prepared: PreparedFirstSync,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.commit_mapping(prepared.0, false, prepared.1)
    }

    pub fn save_draft_mapping(
        &self,
        cmd: AddMappingCommand,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::SaveDraftMapping(Box::new(cmd)))
    }

    pub fn prepare_draft_mapping(
        &self,
        cmd: AddMappingCommand,
        archive_choices: ArchiveChoices,
        cancellation: &ProcessControl,
    ) -> Result<PreparedDraft, ManagerError> {
        let control = cancellation.with_fresh_timeout(DRIVE_COMMAND_TIMEOUT);
        let drive = self.mapping_drive(&cmd, &control)?;
        self.prepare_mapping(cmd, drive.as_ref())
            .map(|prepared| PreparedDraft(prepared, archive_choices))
    }

    pub fn commit_prepared_draft(
        &self,
        draft: PreparedDraft,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.commit_mapping(draft.0, true, draft.1)
    }

    pub fn initialize(&self, cmd: InitializeCommand) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::Initialize(cmd))
    }

    pub fn start_initialize(
        &self,
        cmd: InitializeCommand,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::StartInitialize(cmd))
    }

    /// Queue a subset check and a second check at the existing initialization launch boundary.
    pub fn resume_first_sync(
        &self,
        mapping_id: impl Into<MappingId>,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::ResumeFirstSync {
            mapping_id: mapping_id.into(),
        })
    }

    pub fn run_now(
        &self,
        mapping_id: impl Into<MappingId>,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::RunNow {
            mapping_id: mapping_id.into(),
        })
    }

    pub fn sync_ready_mappings(&self) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::SyncReadyMappings)
    }

    pub fn pause(
        &self,
        mapping_id: impl Into<MappingId>,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::Pause {
            mapping_id: mapping_id.into(),
        })
    }

    pub fn resume(
        &self,
        mapping_id: impl Into<MappingId>,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::Resume {
            mapping_id: mapping_id.into(),
        })
    }

    /// Saves the device-wide cap for transfers that have yet to start.
    pub fn set_bandwidth_limit(
        &self,
        limit: Option<u32>,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::SetBandwidthLimit(limit))
    }

    pub fn set_default_recovery_folder(
        &self,
        path: Option<PathBuf>,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::SetDefaultRecoveryFolder(path))
    }

    /// Returns a unique child of the saved recovery folder for a new mapping.
    /// If there is no preference, the caller uses the regular wizard default.
    pub fn suggest_local_recovery_folder(
        &self,
        local: &Path,
    ) -> Result<Option<PathBuf>, ManagerError> {
        let guard = self.inner.state.lock().unwrap();
        let Some((base, volume_id)) = &guard.default_recovery_folder else {
            return Ok(None);
        };
        let volume = recovery_preference_volume(self.inner.volume_probe.as_ref(), base)?;
        if &volume.identity.stable_id != volume_id {
            return Err(unavailable_default_recovery_folder(base));
        }
        let mappings = guard.store.list_mappings()?;
        validate_recovery_preference_layout(base, &mappings)?;
        validate_recovery_preference_disjoint(base, local)?;
        let name = local
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| ManagerError::PreflightRejected {
                cause: "The local folder needs a name for its recovery folder.".into(),
                next_step: "Choose a local folder inside a mounted drive.".into(),
            })?;
        let used = mappings
            .iter()
            .map(|mapping| {
                resolve_absolute_path("local recovery folder", &mapping.local_recovery_root)
            })
            .collect::<Result<BTreeSet<_>, _>>()?;
        let mut candidate = base.join(name);
        let mut suffix = 2;
        loop {
            validate_recovery_root_dir_candidate("Suggested recovery folder", &candidate)?;
            let resolved =
                reject_symlinks_under_root("suggested recovery folder", base, &candidate)?;
            if !used.contains(&resolve_absolute_path(
                "suggested recovery folder",
                &resolved,
            )?) {
                return Ok(Some(resolved));
            }
            candidate = base.join(format!("{name} ({suffix})"));
            suffix += 1;
        }
    }

    pub fn set_scheduling_paused(&self, paused: bool) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::SetSchedulingPaused { paused })
    }

    /// Marks eligible mappings for a fresh check after wake or network return.
    pub fn notify_environment_changed(&self) {
        let mut guard = self.inner.state.lock().unwrap();
        mark_environment_changed(&self.inner, &mut guard);
    }

    pub fn stop_run(
        &self,
        mapping_id: impl Into<MappingId>,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::StopRun {
            mapping_id: mapping_id.into(),
        })
    }

    pub fn force_stop(
        &self,
        mapping_id: impl Into<MappingId>,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::ForceStop {
            mapping_id: mapping_id.into(),
        })
    }

    pub fn acknowledge_conflicts(
        &self,
        mapping_id: impl Into<MappingId>,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::AcknowledgeConflicts {
            mapping_id: mapping_id.into(),
        })
    }

    pub fn check_again(
        &self,
        mapping_id: impl Into<MappingId>,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::CheckAgain {
            mapping_id: mapping_id.into(),
        })
    }

    pub fn complete_recovery(
        &self,
        mapping_id: impl Into<MappingId>,
        resume_and_run: bool,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::CompleteRecovery {
            mapping_id: mapping_id.into(),
            resume_and_run,
        })
    }

    pub fn remove_mapping(
        &self,
        mapping_id: impl Into<MappingId>,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::RemoveMapping {
            mapping_id: mapping_id.into(),
        })
    }

    pub fn set_schedule_interval(
        &self,
        mapping_id: impl Into<MappingId>,
        interval_secs: u64,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::SetScheduleInterval {
            mapping_id: mapping_id.into(),
            interval_secs,
        })
    }

    pub fn remove_account(
        &self,
        account_id: impl Into<AccountId>,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.execute(ManagerCommand::RemoveAccount {
            account_id: account_id.into(),
        })
    }

    pub fn inspect_recovery(
        &self,
        mapping_id: impl Into<MappingId>,
    ) -> Result<RecoveryReport, ManagerError> {
        match self
            .execute(ManagerCommand::InspectRecovery {
                mapping_id: mapping_id.into(),
            })?
            .outcome
        {
            CommandOutcome::RecoveryInspected(report) => Ok(*report),
            _ => unreachable!(),
        }
    }

    pub fn snapshot(&self) -> Arc<StatusSnapshot> {
        Arc::clone(&self.inner.state.lock().unwrap().latest_snapshot)
    }

    /// Refreshes Finder availability for completed originals without replaying the journal.
    pub fn refresh_archived_originals(&self, mapping_id: &MappingId) -> Result<(), ManagerError> {
        let mut guard = self.inner.state.lock().unwrap();
        let Some(previous) = guard.archive_originals.get(mapping_id) else {
            return Ok(());
        };
        let journal = ArchiveJournal::new(&self.inner.state_dir, mapping_id);
        let originals = journal.originals()?;
        if originals != *previous {
            guard
                .archive_originals
                .insert(mapping_id.clone(), originals);
            publish_snapshot(&self.inner, &mut guard, false)?;
        }
        Ok(())
    }

    /// Returns passive archive suggestions from a bounded local scan or a fresh cached result.
    pub fn archive_suggestions(
        &self,
        mapping_id: &MappingId,
        refresh: bool,
        control: &ProcessControl,
    ) -> Result<Vec<ArchiveSuggestion>, ManagerError> {
        self.archive_folder_listing(mapping_id, refresh, control)
            .map(|listing| listing.suggestions)
    }

    pub fn archive_folder_listing(
        &self,
        mapping_id: &MappingId,
        refresh: bool,
        control: &ProcessControl,
    ) -> Result<ArchiveFolderListing, ManagerError> {
        check_preview_cancellation(control)?;
        let (scope, filters, archived) = {
            let guard = self.inner.state.lock().unwrap();
            let mapping = guard
                .store
                .get_mapping(mapping_id)?
                .ok_or_else(archive_suggestions_changed)?;
            let scope = archive_suggestion_scope(&mapping)?;
            let generation = guard
                .store
                .get_generation(&scope.generation)?
                .ok_or_else(archive_suggestions_changed)?;
            let archived = guard
                .archive_originals
                .get(mapping_id)
                .into_iter()
                .flatten()
                .map(|original| original.subfolder.clone())
                .collect();
            (scope, generation.config.effective_filters, archived)
        };
        let root = validate_local_binding(&scope.binding, &StdPathResolver)?;
        let observed = observe_binding(self.inner.volume_probe.as_ref(), &scope.binding);
        let volume = observed.check(mapping_id, &scope.binding)?;
        let local = self.inner.local_journal.checkpoint(&root, volume);
        check_preview_cancellation(control)?;
        {
            let guard = self.inner.state.lock().unwrap();
            let mapping = guard
                .store
                .get_mapping(mapping_id)?
                .ok_or_else(archive_suggestions_changed)?;
            if archive_suggestion_scope(&mapping)? != scope {
                return Err(archive_suggestions_changed());
            }
            if !refresh
                && let Some(cache) = &guard.archive_suggestions
                && cache.scope == scope
                && cache.checked_at.elapsed() < Duration::from_secs(30)
                && match (&cache.local, &local) {
                    (Some(previous), Some(current)) => previous.same_tree(current),
                    (None, None) => true,
                    _ => false,
                }
            {
                return Ok(archive_folder_listing(
                    &mapping.archive_folders,
                    &cache.suggestions,
                ));
            }
        }

        let suggestions = list_archive_suggestions(
            &root,
            &filters,
            &archived,
            self.inner.clock.now_utc().timestamp(),
            || control.check().is_err(),
        )?;
        check_preview_cancellation(control)?;
        let mut guard = self.inner.state.lock().unwrap();
        let mapping = guard
            .store
            .get_mapping(mapping_id)?
            .ok_or_else(archive_suggestions_changed)?;
        if archive_suggestion_scope(&mapping)? != scope {
            return Err(archive_suggestions_changed());
        }
        let shown = archive_folder_listing(&mapping.archive_folders, &suggestions);
        guard.archive_suggestions = Some(CachedArchiveSuggestions {
            scope,
            checked_at: Instant::now(),
            // Any edits observed after the scan started invalidate this cache on
            // the next visit. Dismissal still refers to the exact shown inventory.
            local,
            suggestions,
        });
        Ok(shown)
    }

    /// Dismisses only the reviewed fingerprint without changing the active generation.
    pub fn dismiss_archive_suggestion(
        &self,
        mapping_id: &MappingId,
        folder: &str,
        fingerprint: &str,
    ) -> Result<(), ManagerError> {
        let guard = self.inner.state.lock().unwrap();
        let mut mapping = guard
            .store
            .get_mapping(mapping_id)?
            .ok_or_else(archive_suggestions_changed)?;
        let scope = archive_suggestion_scope(&mapping)?;
        if !guard.archive_suggestions.as_ref().is_some_and(|cache| {
            cache.scope == scope
                && cache.suggestions.iter().any(|suggestion| {
                    suggestion.candidate.suggested
                        && suggestion.candidate.name == folder
                        && suggestion.fingerprint == fingerprint
                })
        }) {
            return Err(archive_suggestions_changed());
        }
        mapping.archive_folders.insert(
            folder.to_owned(),
            ArchiveChoice {
                origin: ArchiveChoiceOrigin::Declined,
                fingerprint: Some(fingerprint.to_owned()),
            },
        );
        guard
            .store
            .update_archive_choices(mapping_id, &mapping.archive_folders)
    }

    pub fn recent_events(&self) -> Vec<ManagerEvent> {
        self.inner.event_bus.recent_events()
    }

    pub fn subscribe_events(&self, bound: usize) -> mpsc::Receiver<ManagerEvent> {
        self.inner.event_bus.subscribe_events(bound)
    }

    /// Subscribes to status snapshots with coalescing latest-value delivery
    /// (the newest snapshot is never dropped when a consumer falls behind).
    pub fn subscribe_snapshots(&self, bound: usize) -> SnapshotReceiver {
        self.inner.event_bus.subscribe_snapshots(bound)
    }

    /// Lists immediate children of this ready account's shared Data folder.
    pub fn list_collection_candidates(
        &self,
        account: &AccountId,
    ) -> Result<CollectionListing, ManagerError> {
        self.inner
            .accounts
            .list_collection_candidates(account)
            .map_err(drive_error)
    }

    pub fn list_collection_candidates_controlled(
        &self,
        account: &AccountId,
        cancellation: &ProcessControl,
    ) -> Result<CollectionListing, ManagerError> {
        self.inner
            .accounts
            .list_collection_candidates_controlled(account, cancellation)
            .map_err(drive_error)
    }

    /// Creates and resolves one immediate child of Data on this account.
    pub fn create_collection_folder(
        &self,
        account: &AccountId,
        name: &str,
    ) -> Result<CollectionCandidate, ManagerError> {
        self.inner
            .accounts
            .create_collection_folder(account, name)
            .map_err(drive_error)
    }

    /// Returns a recent cached result or starts the only active size calculation.
    pub fn request_folder_size(
        &self,
        account: &AccountId,
        folder_id: &str,
    ) -> Result<OperationHandle<FolderSizeSnapshot>, ManagerError> {
        validate_safe_path_id("account_id", account.as_str())?;
        validate_drive_folder_id(folder_id).map_err(drive_error)?;
        let control = ProcessControl::with_timeout(DRIVE_COMMAND_TIMEOUT);
        let (sender, result) = mpsc::channel();
        let mut guard = self.inner.state.lock().unwrap();
        let key = (account.clone(), folder_id.to_owned());
        let now = self.inner.clock.now_utc();
        if !guard.shutdown
            && guard
                .store
                .get_account(account)?
                .is_some_and(|account| account.auth_status == "ready")
            && let Some(cached) = guard.folder_sizes.get(&key)
            && matches!(cached.status, FolderSizeStatus::Known { .. })
            && now >= cached.updated_at
            && now - cached.updated_at < FOLDER_SIZE_CACHE_TTL
        {
            let _ = sender.send(Ok(cached.clone()));
            return Ok(OperationHandle { control, result });
        }
        if guard.shutdown || guard.sizing.is_some() {
            return Err(ManagerError::PreflightRejected {
                cause: "A folder size calculation is unavailable while another one is active or FolderSync is quitting.".into(),
                next_step: "Wait for the current operation to finish and try again.".into(),
            });
        }
        let mut status = FolderSizeSnapshot {
            account_id: account.clone(),
            folder_id: folder_id.to_owned(),
            updated_at: now,
            status: FolderSizeStatus::Calculating,
        };
        let old = guard.folder_sizes.insert(key.clone(), status.clone());
        if let Err(error) = publish_snapshot(&self.inner, &mut guard, false) {
            restore_size_status(&mut guard, &key, old);
            return Err(error);
        }
        guard.sizing = Some(control.clone());
        let worker_key = key.clone();
        let worker_control = control.clone();
        let inner = Arc::clone(&self.inner);
        let lock = Arc::clone(&self._lock);
        let spawned = thread::Builder::new()
            .name("foldersync-size".into())
            .spawn(move || {
                let _lock = lock;
                let measured = inner
                    .accounts
                    .measure_collection(&status.account_id, &status.folder_id, &worker_control)
                    .map_err(drive_error)
                    .and_then(|size| {
                        if size.sizeless != 0 {
                            return Err(ManagerError::PreflightRejected {
                                cause: "Some files did not report a size.".into(),
                                next_step: "Review the folder's contents and try again.".into(),
                            });
                        }
                        Ok(FolderSizeStatus::Known {
                            bytes: size.bytes,
                            files: size.count,
                        })
                    });
                let mut guard = inner.state.lock().unwrap();
                status.updated_at = inner.clock.now_utc();
                status.status = match &measured {
                    Ok(status) => status.clone(),
                    Err(ManagerError::AccountBusy { .. }) => FolderSizeStatus::AccountBusy,
                    Err(error) => FolderSizeStatus::Failed {
                        cause: error.cause(),
                    },
                };
                guard
                    .folder_sizes
                    .insert(worker_key.clone(), status.clone());
                if guard.folder_sizes.len() > FOLDER_SIZE_CACHE_CAPACITY
                    && let Some(oldest) = guard
                        .folder_sizes
                        .iter()
                        .filter(|(key, _)| *key != &worker_key)
                        .min_by_key(|(_, entry)| entry.updated_at)
                        .map(|(key, _)| key.clone())
                {
                    guard.folder_sizes.remove(&oldest);
                }
                guard.sizing = None;
                let published = publish_snapshot(&inner, &mut guard, false);
                inner.idle_cv.notify_all();
                let _ = sender.send(published.and(measured).map(|_| status));
            });
        if let Err(error) = spawned {
            guard.sizing = None;
            restore_size_status(&mut guard, &key, old);
            publish_snapshot(&self.inner, &mut guard, false)?;
            return Err(account_worker_error(error));
        }
        Ok(OperationHandle { control, result })
    }

    /// Starts connecting or reconnecting a Drive account. The returned handle
    /// can cancel the process independently of any browser window.
    pub fn start_drive_authorization(
        &self,
        operation: DriveAuthorization,
        on_auth_url: Option<AuthUrlCallback>,
    ) -> Result<OperationHandle<DriveAccountResult>, ManagerError> {
        let id = match &operation {
            DriveAuthorization::Connect(request) => request.id.clone(),
            DriveAuthorization::Reconnect(id) => id.clone(),
        };
        validate_safe_path_id("account_id", id.as_str())?;
        // The browser does not report a closed tab to the loopback server.
        let control = ProcessControl::with_timeout(Duration::from_secs(5 * 60));
        let worker_control = control.clone();
        let (sender, result) = mpsc::channel();
        let mut guard = self.inner.state.lock().unwrap();
        if guard.shutdown || guard.authorization.is_some() {
            return Err(ManagerError::PreflightRejected {
                cause: "Drive authorization is unavailable while another sign-in is active or FolderSync is quitting.".into(),
                next_step: "Wait for the current operation or cancel sign-in before trying again.".into(),
            });
        }
        guard.authorization = Some((id, control.clone()));
        let inner = Arc::clone(&self.inner);
        let lock = Arc::clone(&self._lock);
        let spawned = thread::Builder::new()
            .name("foldersync-authorization".into())
            .spawn(move || {
                let _lock = lock;
                let outcome = match operation {
                    DriveAuthorization::Connect(mut request) => {
                        request.run_oauth_flow = true;
                        inner.accounts.add_drive_account_using(
                            request,
                            on_auth_url,
                            Some(&worker_control),
                        )
                    }
                    DriveAuthorization::Reconnect(id) => inner
                        .accounts
                        .reconnect_drive_account_using(&id, on_auth_url, Some(&worker_control)),
                };
                let mut guard = inner.state.lock().unwrap();
                let result = outcome.map_err(drive_error).and_then(|outcome| {
                    if outcome.account.auth_status == "ready" {
                        let now = inner.clock.now_rfc3339();
                        let mut updates = guard.store.list_mappings()?;
                        updates.retain_mut(|mapping| {
                            if mapping.account_id != outcome.account.id {
                                return false;
                            }
                            let restored =
                                apply_event(mapping.state, ObservedEvent::AuthenticationRestored)
                                    .state;
                            if restored == mapping.state {
                                return false;
                            }
                            mapping.state = restored;
                            mapping.updated_at.clone_from(&now);
                            true
                        });
                        if !updates.is_empty() {
                            guard.store.update_mapping_runtimes(&updates)?;
                        }
                        publish_updated_snapshot(&inner, &mut guard)?;
                    }
                    Ok(outcome)
                });
                guard.authorization = None;
                inner.idle_cv.notify_all();
                let _ = sender.send(result);
            });
        if let Err(error) = spawned {
            guard.authorization = None;
            return Err(account_worker_error(error));
        }
        Ok(OperationHandle { control, result })
    }

    pub fn list_accounts(&self) -> Result<Vec<AccountRecord>, ManagerError> {
        self.inner.state.lock().unwrap().store.list_accounts()
    }

    pub fn list_mappings_records(&self) -> Result<Vec<MappingRecord>, ManagerError> {
        self.inner.state.lock().unwrap().store.list_mappings()
    }

    pub fn get_generation(
        &self,
        generation_id: &GenerationId,
    ) -> Result<Option<GenerationRecord>, ManagerError> {
        self.inner
            .state
            .lock()
            .unwrap()
            .store
            .get_generation(generation_id)
    }

    pub fn list_runs(&self, mapping_id: &MappingId) -> Result<Vec<RunRecord>, ManagerError> {
        self.inner
            .state
            .lock()
            .unwrap()
            .store
            .list_runs_for_mapping(mapping_id)
    }

    /// Local name changes and per-item failures recorded for this mapping, newest first.
    pub fn name_rename_history(
        &self,
        mapping_id: &MappingId,
    ) -> Result<Vec<NameRenameBatch>, ManagerError> {
        name_transaction::history(&self.inner.state_dir, mapping_id)
    }

    pub fn list_recent_runs(
        &self,
        mapping_id: &MappingId,
        limit: usize,
    ) -> Result<Vec<RunRecord>, ManagerError> {
        self.inner
            .state
            .lock()
            .unwrap()
            .store
            .list_recent_runs_for_mapping(mapping_id, limit)
    }

    pub fn list_recent_run_history(
        &self,
        mapping_id: &MappingId,
        limit: usize,
    ) -> Result<Vec<crate::store::RunHistoryEntry>, ManagerError> {
        self.inner
            .state
            .lock()
            .unwrap()
            .store
            .list_recent_history(mapping_id, limit)
    }

    pub fn get_run(&self, run_id: &RunId) -> Result<Option<RunRecord>, ManagerError> {
        self.inner.state.lock().unwrap().store.get_run(run_id)
    }

    /// Reads up to `max_lines` lines from a specific run's `output.ndjson` file
    /// strictly inside the state directory, newest portion first when reading
    /// an oversized live or interrupted log. Returned lines are chronological.
    pub fn read_run_log(
        &self,
        run_id: &RunId,
        max_lines: usize,
    ) -> Result<Vec<String>, ManagerError> {
        let run = self
            .get_run(run_id)?
            .ok_or_else(|| ManagerError::NotFound {
                cause: format!("Run `{run_id}` was not found."),
                next_step: "Select a run from recent history.".to_string(),
            })?;
        let checked = reject_symlinks_under_root("log_path", &self.inner.state_dir, &run.log_path)?;
        let read_error = |err| ManagerError::Io {
            cause: format!("Could not read run log `{}`: {err}.", checked.display()),
            next_step: "Check permissions inside FolderSync's state directory.".to_string(),
        };
        let mut file = match open_work_file(&checked) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(read_error(err)),
        };
        // Allow for the separate error reserve and JSON escaping in finalized
        // capture. Live and unfinalized logs can grow beyond that budget.
        let budget = 8 * OutputLimits::default().max_captured_bytes() as u64;
        let len = file.metadata().map_err(read_error)?.len();
        let start = len.saturating_sub(budget);
        file.seek(io::SeekFrom::Start(start.saturating_sub(1)))
            .map_err(read_error)?;
        let mut reader = BufReader::new(file.take(len.min(budget + 1)));
        if start > 0 {
            reader.skip_until(b'\n').map_err(read_error)?;
        }
        let cap = max_lines.max(1);
        let mut lines = VecDeque::new();
        for line in reader.lines() {
            if lines.len() == cap {
                lines.pop_front();
            }
            lines.push_back(line.map_err(read_error)?);
        }
        Ok(lines.into())
    }

    /// Lists preserved recovery copies for a specific run (local `backup_dir1`
    /// and local-fixture `backup_dir2`) without mutating anything (§12).
    /// Surfaces directory read / symlink errors rather than returning an empty list (HIGH #9).
    pub fn list_recovery_copies(
        &self,
        run_id: &RunId,
    ) -> Result<Vec<RecoveryCopyEntry>, ManagerError> {
        let run = self
            .get_run(run_id)?
            .ok_or_else(|| ManagerError::NotFound {
                cause: format!("Run `{run_id}` was not found."),
                next_step: "Select a run from recent history.".to_string(),
            })?;

        let mut entries = Vec::new();
        collect_recovery_files_readonly(&run.backup_dir1, RecoveryCopySide::Local, &mut entries)?;
        let remote_path = PathBuf::from(&run.backup_dir2);
        if remote_path.is_absolute() {
            collect_recovery_files_readonly(&remote_path, RecoveryCopySide::Remote, &mut entries)?;
        }
        entries.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        Ok(entries)
    }

    /// Copies one preserved recovery copy into a separate user-chosen inspection
    /// directory (plan §12 steps 1–4). Refuses symlinks BEFORE canonicalizing,
    /// refuses any destination overlapping a synced mapping root (never restores
    /// over live data), and creates the output file exclusively (`create_new`).
    pub fn copy_recovery_file_to_inspection(
        &self,
        run_id: &RunId,
        side: RecoveryCopySide,
        relative_path: &str,
        inspection_dir: &Path,
    ) -> Result<PathBuf, ManagerError> {
        let rel = Path::new(relative_path);
        if relative_path.is_empty()
            || rel.is_absolute()
            || rel.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            return Err(ManagerError::PreflightRejected {
                cause: format!("Invalid recovery file path `{relative_path}`."),
                next_step: "Select a recovery copy listed for this run.".to_string(),
            });
        }

        // Check inspection_dir type via lstat BEFORE canonicalizing (HIGH #10).
        let raw_dest_meta =
            fs::symlink_metadata(inspection_dir).map_err(|err| ManagerError::Io {
                cause: format!(
                    "Inspection folder `{}` does not exist or cannot be accessed: {err}.",
                    inspection_dir.display()
                ),
                next_step: "Choose an existing folder outside every synced folder.".to_string(),
            })?;
        if raw_dest_meta.file_type().is_symlink() || !raw_dest_meta.is_dir() {
            return Err(ManagerError::PreflightRejected {
                cause: format!(
                    "Inspection path `{}` is a symbolic link or not an ordinary folder.",
                    inspection_dir.display()
                ),
                next_step: "Choose an ordinary folder outside every synced folder.".to_string(),
            });
        }
        let dest_dir = resolve_absolute_path("inspection_dir", inspection_dir)?;

        let (run, mappings) = {
            let guard = self.inner.state.lock().unwrap();
            let run = guard
                .store
                .get_run(run_id)?
                .ok_or_else(|| ManagerError::NotFound {
                    cause: format!("Run `{run_id}` was not found."),
                    next_step: "Select a run from recent history.".to_string(),
                })?;
            let mappings = guard.store.list_mappings()?;
            (run, mappings)
        };

        // Never restore directly over live synced data (§12)!
        for m in &mappings {
            if let Ok(local_root) =
                resolve_absolute_path("local_root", &m.local_binding.resolved_path())
                && paths_overlap(&dest_dir, &local_root)
            {
                return Err(ManagerError::PreflightRejected {
                    cause: format!(
                        "Inspection folder `{}` overlaps synced folder `{}` (`{}`). FolderSync never restores directly over live data.",
                        dest_dir.display(),
                        m.collection.display_name(),
                        local_root.display()
                    ),
                    next_step: "Choose a separate inspection folder outside all synced folders, verify the file, then copy it yourself."
                        .to_string(),
                });
            }
            if let Ok(RemoteEndpoint::LocalDir(remote_root)) =
                RemoteEndpoint::from_db_cols(&m.remote_endpoint_kind, &m.remote_endpoint_value)
                && let Ok(res_remote) = resolve_absolute_path("remote_root", &remote_root)
                && paths_overlap(&dest_dir, &res_remote)
            {
                return Err(ManagerError::PreflightRejected {
                    cause: format!(
                        "Inspection folder `{}` overlaps destination folder `{}`.",
                        dest_dir.display(),
                        res_remote.display()
                    ),
                    next_step: "Choose a separate inspection folder outside all synced folders."
                        .to_string(),
                });
            }
        }

        let owning_mapping = mappings.iter().find(|m| m.id == run.mapping_id);
        let backup_root = match side {
            RecoveryCopySide::Local => run.backup_dir1.clone(),
            RecoveryCopySide::Remote => PathBuf::from(&run.backup_dir2),
        };
        // Check the root recorded in this run's local path, even after a location change.
        if let Some(m) = owning_mapping {
            let rec_root = match side {
                RecoveryCopySide::Local => {
                    let mapping_dir = run.backup_dir1.parent().filter(|path| {
                        path.file_name().and_then(|name| name.to_str())
                            == Some(run.mapping_id.as_str())
                    });
                    Some(
                        mapping_dir
                            .and_then(Path::parent)
                            .unwrap_or(&m.local_recovery_root),
                    )
                }
                RecoveryCopySide::Remote => {
                    let p = Path::new(&m.cloud_recovery_path);
                    p.is_absolute().then_some(p)
                }
            };
            if let Some(root) = rec_root {
                reject_symlinks_under_root("recovery_root", root, &backup_root)?;
            }
        }
        let backup_meta = fs::symlink_metadata(&backup_root).map_err(|err| ManagerError::Io {
            cause: format!(
                "Run recovery folder `{}` cannot be inspected: {err}.",
                backup_root.display()
            ),
            next_step: "Refresh the recovery list and check that the recovery drive is connected."
                .to_string(),
        })?;
        if backup_meta.file_type().is_symlink() || !backup_meta.is_dir() {
            return Err(ManagerError::PreflightRejected {
                cause: format!(
                    "Run recovery folder `{}` is a symbolic link or not an ordinary directory.",
                    backup_root.display()
                ),
                next_step: "Inspect the recovery directory before copying files.".to_string(),
            });
        }
        let source_path =
            reject_symlinks_under_root("recovery_copy", &backup_root, &backup_root.join(rel))?;
        let src_meta = fs::symlink_metadata(&source_path).map_err(|err| ManagerError::Io {
            cause: format!("Recovery copy `{relative_path}` could not be inspected: {err}."),
            next_step: "Refresh the recovery list and check that the recovery drive is connected."
                .to_string(),
        })?;
        if src_meta.file_type().is_symlink() || !src_meta.is_file() {
            return Err(ManagerError::PreflightRejected {
                cause: format!("Recovery copy `{relative_path}` is not an ordinary file."),
                next_step: "Choose an ordinary file from the recovery list.".to_string(),
            });
        }

        let base_name = source_path
            .file_name()
            .ok_or_else(|| ManagerError::PreflightRejected {
                cause: format!("Recovery copy `{relative_path}` has no filename."),
                next_step: "Choose another recovery copy.".to_string(),
            })?;
        let dest_path = dest_dir.join(base_name);
        let bytes = fs::read(&source_path).map_err(|err| ManagerError::Io {
            cause: format!("Failed to read recovery copy `{relative_path}`: {err}."),
            next_step: "Check permissions on the recovery folder.".to_string(),
        })?;
        let mut out_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest_path)
            .map_err(|err| {
                if err.kind() == std::io::ErrorKind::AlreadyExists {
                    ManagerError::PreflightRejected {
                        cause: format!(
                            "A file named `{}` already exists in `{}`.",
                            base_name.to_string_lossy(),
                            dest_dir.display()
                        ),
                        next_step: "Choose an empty inspection folder so nothing is overwritten."
                            .to_string(),
                    }
                } else {
                    ManagerError::Io {
                        cause: format!(
                            "Failed to create inspection copy `{}`: {err}.",
                            dest_path.display()
                        ),
                        next_step:
                            "Check write permissions and free space in the inspection folder."
                                .to_string(),
                    }
                }
            })?;
        out_file.write_all(&bytes).map_err(|err| ManagerError::Io {
            cause: format!(
                "Failed writing inspection copy `{}`: {err}.",
                dest_path.display()
            ),
            next_step: "Check free space in the inspection folder.".to_string(),
        })?;
        out_file.sync_all().map_err(|err| ManagerError::Io {
            cause: format!(
                "Failed flushing inspection copy `{}`: {err}.",
                dest_path.display()
            ),
            next_step: "Check free space and drive health in the inspection folder.".to_string(),
        })?;
        Ok(dest_path)
    }

    /// Atomically claims pending ADR 0002 v1 Finder action files by renaming each
    /// to a hidden `.processing-*` name, dispatches manager/UI commands, and deletes
    /// each claimed file AFTER dispatch (HIGH #11).
    pub fn drain_finder_actions(&self) -> Vec<FinderActionDispatch> {
        let actions_dir = self.inner.finder_writer.actions_dir_path();
        let claimed = claim_finder_action_files(&actions_dir);
        let mut results = Vec::with_capacity(claimed.len());

        for item in claimed {
            let dispatch = match item.outcome {
                FinderActionFileOutcome::Rejected { file_name, reason } => {
                    FinderActionDispatch::Rejected { file_name, reason }
                }
                FinderActionFileOutcome::Accepted { file_name, action } => match &action {
                    ValidatedFinderAction::SyncNow { mapping_id, .. } => {
                        match self.run_now(mapping_id.clone()) {
                            Ok(_) => FinderActionDispatch::Executed { file_name, action },
                            Err(err) => FinderActionDispatch::CommandFailed {
                                file_name,
                                action,
                                cause: err.cause(),
                            },
                        }
                    }
                    ValidatedFinderAction::Pause { mapping_id, .. } => {
                        match self.pause(mapping_id.clone()) {
                            Ok(_) => FinderActionDispatch::Executed { file_name, action },
                            Err(err) => FinderActionDispatch::CommandFailed {
                                file_name,
                                action,
                                cause: err.cause(),
                            },
                        }
                    }
                    ValidatedFinderAction::OpenApp { .. }
                    | ValidatedFinderAction::ShowLastRun { .. } => {
                        FinderActionDispatch::UiRequested { file_name, action }
                    }
                },
            };
            if let Some(claimed_path) = item.claimed_path {
                let _ = fs::remove_file(claimed_path);
            }
            results.push(dispatch);
        }
        results
    }

    pub fn last_run_id(&self, mapping_id: &MappingId) -> Option<RunId> {
        self.snapshot()
            .mappings
            .iter()
            .find(|m| &m.id == mapping_id)
            .and_then(|m| m.last_run_id.clone())
    }

    /// Waits until no mutating job is queued or running, or until `timeout` elapses.
    pub fn wait_until_idle(&self, timeout: Duration) -> Result<Arc<StatusSnapshot>, ManagerError> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.inner.state.lock().unwrap();
        while guard.worker_busy || guard.active_run.is_some() || !guard.job_queue.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ManagerError::Io {
                    cause: "Timed out waiting for the active synchronization job to finish."
                        .to_string(),
                    next_step: "Check Activity or stop the active run.".to_string(),
                });
            }
            let (next_guard, wait_res) = self.inner.idle_cv.wait_timeout(guard, remaining).unwrap();
            guard = next_guard;
            if wait_res.timed_out()
                && (guard.worker_busy || guard.active_run.is_some() || !guard.job_queue.is_empty())
            {
                return Err(ManagerError::Io {
                    cause: "Timed out waiting for the active synchronization job to finish."
                        .to_string(),
                    next_step: "Check Activity or stop the active run.".to_string(),
                });
            }
        }
        if let Some((cause, next_step)) = guard.last_terminal_error.take() {
            return Err(ManagerError::Storage { cause, next_step });
        }
        Ok(Arc::clone(&guard.latest_snapshot))
    }

    /// Controlled-stop shutdown handler shared by Quit, ⌘Q, and tray Quit (§14, spec §5.9):
    /// stops scheduling, clears queued jobs, requests graceful stop on any active child
    /// (updating snapshot to honest "Stopping…"), waits up to `timeout`, and on timeout
    /// leaves the run and child identity open for startup reconciliation.
    pub fn controlled_shutdown(
        &self,
        timeout: Duration,
    ) -> Result<ControlledShutdownOutcome, ManagerError> {
        let stopper = {
            let mut guard = self.inner.state.lock().unwrap();
            guard.shutdown = true;
            cancel_auxiliary_operations(&guard);
            guard.scheduling_paused = true;

            // Cancel queued mappings back to Idle in SQLite without altering user intent.
            let queued_ids: Vec<MappingId> =
                guard.job_queue.drain(..).map(|j| j.mapping_id).collect();
            let now = self.inner.clock.now_rfc3339();
            for mid in queued_ids {
                if let Some(mut m) = guard.store.get_mapping(&mid)?
                    && m.state.execution == Execution::Queued
                {
                    m.state.execution = Execution::Idle;
                    m.updated_at = now.clone();
                    guard.store.update_mapping_runtime(&m)?;
                }
            }

            let stopper = if let Some(active) = guard.active_run.as_ref()
                && !active.stop_requested
            {
                let active_mid = active.mapping_id.clone();
                let st = active.stopper.as_ref().map(Arc::clone);
                if let Some(mut m) = guard.store.get_mapping(&active_mid)?
                    && m.state.execution == Execution::Running
                {
                    m.state.execution = Execution::Stopping;
                    m.updated_at = now;
                    guard.store.update_mapping_runtime(&m)?;
                }
                guard.active_run.as_mut().unwrap().stop_requested = true;
                st
            } else {
                None
            };

            let _ = publish_updated_snapshot(&self.inner, &mut guard);
            self.inner.worker_cv.notify_all();
            stopper
        };

        if let Some(stopper) = stopper {
            let _ = stopper.request_stop();
        }

        // Bounded wait for the active run and worker to finish cleanly.
        let deadline = Instant::now() + timeout;
        let timed_out_info = {
            let mut guard = self.inner.state.lock().unwrap();
            while guard.worker_busy || guard.active_run.is_some() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (next_guard, wait_res) =
                    self.inner.idle_cv.wait_timeout(guard, remaining).unwrap();
                guard = next_guard;
                if wait_res.timed_out() {
                    break;
                }
            }

            if let Some(active) = guard.active_run.as_mut() {
                let mid = active.mapping_id.clone();
                let rid = active.run_id.clone();
                active.timed_out_during_shutdown = true;
                self.inner.timed_out_shutdown.store(true, Ordering::SeqCst);

                // Keep the durable run and child identity open for startup reconciliation.
                // A timeout has not proved that rclone exited.
                let now = self.inner.clock.now_rfc3339();
                let _ = publish_updated_snapshot(&self.inner, &mut guard);
                self.inner
                    .event_bus
                    .publish_event(ManagerEvent::ShutdownTimedOut {
                        mapping_id: mid.clone(),
                        run_id: rid.clone(),
                        timestamp: now,
                    });
                Some((mid, rid))
            } else {
                None
            }
        };

        self.wait_for_canceled_operations(timeout.min(AUXILIARY_STOP_TIMEOUT));
        self.join_watchers();
        if let Some((mapping_id, run_id)) = timed_out_info {
            return Ok(ControlledShutdownOutcome::TimedOutInterrupted { mapping_id, run_id });
        }

        if let Some(handle) = self.worker_thread.lock().unwrap().take() {
            let _ = handle.join();
        }
        Ok(ControlledShutdownOutcome::Clean)
    }

    /// Cleanly stops scheduling, requests graceful stop on any active child,
    /// joins the worker thread, and releases the exclusive state lock.
    pub fn shutdown(self) -> Result<(), ManagerError> {
        self.shutdown_internal();
        Ok(())
    }

    fn wait_for_canceled_operations(&self, timeout: Duration) {
        let guard = self.inner.state.lock().unwrap();
        drop(
            self.inner
                .idle_cv
                .wait_timeout_while(guard, timeout, |state| {
                    state.sizing.is_some() || state.authorization.is_some()
                })
                .unwrap(),
        );
    }

    fn join_watchers(&self) {
        if let Some(handle) = self.scheduler_thread.lock().unwrap().take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.volume_thread.lock().unwrap().take() {
            let _ = handle.join();
        }
    }

    fn shutdown_internal(&self) {
        let stopper = {
            let mut guard = self.inner.state.lock().unwrap();
            guard.shutdown = true;
            cancel_auxiliary_operations(&guard);
            guard.job_queue.clear();
            let stopper = if let Some(active) = guard.active_run.as_mut()
                && !active.stop_requested
            {
                active.stop_requested = true;
                active.stopper.as_ref().map(Arc::clone)
            } else {
                None
            };
            self.inner.worker_cv.notify_all();
            stopper
        };
        if let Some(stopper) = stopper {
            let _ = stopper.request_stop();
        }
        if !self.inner.timed_out_shutdown.load(Ordering::SeqCst) {
            self.wait_for_canceled_operations(AUXILIARY_STOP_TIMEOUT);
        }
        self.join_watchers();
        // If controlled_shutdown already timed out on a hung child, do NOT block indefinitely on join (HIGH #6).
        if !self.inner.timed_out_shutdown.load(Ordering::SeqCst)
            && let Some(handle) = self.worker_thread.lock().unwrap().take()
        {
            let _ = handle.join();
        }
    }

    fn mapping_drive<'a>(
        &'a self,
        command: &AddMappingCommand,
        control: &'a ProcessControl,
    ) -> Result<Option<LockedDrive<'a>>, ManagerError> {
        if matches!(command.remote_endpoint, RemoteEndpoint::DriveRemote { .. }) {
            return self
                .inner
                .accounts
                .locked_drive(&command.account_id, control)
                .map(Some)
                .map_err(drive_error);
        }
        Ok(None)
    }

    fn handle_add_mapping(
        &self,
        cmd: AddMappingCommand,
        is_draft: bool,
        archive_folders: ArchiveChoices,
    ) -> Result<CommandAcceptance, ManagerError> {
        let control = ProcessControl::with_timeout(DRIVE_COMMAND_TIMEOUT);
        let drive = self.mapping_drive(&cmd, &control)?;
        self.commit_mapping(
            self.prepare_mapping(cmd, drive.as_ref())?,
            is_draft,
            archive_folders,
        )
    }

    fn prepare_mapping(
        &self,
        mut cmd: AddMappingCommand,
        drive: Option<&LockedDrive<'_>>,
    ) -> Result<PreparedMapping, ManagerError> {
        validate_safe_path_id("mapping_id", cmd.id.as_str())?;
        validate_safe_path_id("account_id", cmd.account_id.as_str())?;

        // Validate max_delete_percent via sync-core (0..=100) and rclone-adapter (1..=100).
        let max_del = MaxDeletePercent::new(cmd.max_delete_percent)?;
        if max_del.value() == 0 {
            return Err(ManagerError::PreflightRejected {
                cause: "Deletion limit must be at least 1% of tracked files.".to_string(),
                next_step: "Choose a deletion limit between 1% and 100% (default: 10%)."
                    .to_string(),
            });
        }

        // Local root must already exist (never auto-create missing roots).
        validate_local_binding(&cmd.local_binding, &StdPathResolver)?;
        cmd.local_recovery_root =
            resolve_absolute_path("local_recovery_root", &cmd.local_recovery_root)?;
        if let Some(drive) = drive {
            cmd.collection = drive
                .verify_collection(&cmd.collection)
                .map_err(drive_error)?;
            (cmd.remote_endpoint, cmd.cloud_recovery_path) =
                drive_mapping_paths(drive, &cmd.collection);
        }
        (cmd.remote_endpoint, cmd.cloud_recovery_path) = match cmd.remote_endpoint {
            RemoteEndpoint::LocalDir(remote_dir) => {
                if !remote_dir.is_dir() {
                    return Err(ManagerError::Io {
                        cause: format!(
                            "Remote fixture directory `{}` does not exist.",
                            remote_dir.display()
                        ),
                        next_step:
                            "Create or choose an existing destination directory before adding the mapping."
                                .to_string(),
                    });
                }
                let canonical_remote =
                    fs::canonicalize(&remote_dir).map_err(|err| ManagerError::Io {
                        cause: format!(
                            "Failed to canonicalize remote fixture directory `{}`: {err}.",
                            remote_dir.display()
                        ),
                        next_step: "Verify the destination folder exists and is accessible."
                            .to_string(),
                    })?;
                let resolved_remote_rec = resolve_absolute_path(
                    "remote_recovery_root",
                    Path::new(&cmd.cloud_recovery_path),
                )?;
                (
                    RemoteEndpoint::LocalDir(canonical_remote),
                    resolved_remote_rec.to_string_lossy().into_owned(),
                )
            }
            other => (other, cmd.cloud_recovery_path),
        };

        let volume = observe_binding(self.inner.volume_probe.as_ref(), &cmd.local_binding);
        volume.check(&cmd.id, &cmd.local_binding)?;
        Ok(PreparedMapping {
            command: cmd,
            volume,
            max_delete_percent: max_del,
            verified_account: drive.map(|drive| drive.account.clone()),
        })
    }

    fn commit_mapping(
        &self,
        prepared: PreparedMapping,
        is_draft: bool,
        mut archive_folders: ArchiveChoices,
    ) -> Result<CommandAcceptance, ManagerError> {
        let PreparedMapping {
            command: cmd,
            volume,
            max_delete_percent,
            verified_account,
        } = prepared;
        let mut guard = self.inner.state.lock().unwrap();
        let existing_same = guard.store.get_mapping(&cmd.id)?;
        if let Some(existing) = &existing_same {
            adoption::require_unclaimed(&self.inner.state_dir, &guard, existing)?;
        }
        if guard.preflight_mapping.as_ref() == Some(&cmd.id)
            || guard
                .active_init_attempt
                .as_ref()
                .is_some_and(|(id, _)| id == &cmd.id)
        {
            return Err(ManagerError::InvalidState {
                mapping_id: cmd.id,
                cause: "First sync setup is already running.".to_owned(),
                next_step: "Wait for setup to finish before editing the mapping.".to_owned(),
            });
        }
        if guard
            .archive_progress
            .as_ref()
            .is_some_and(|archive| archive.mapping_id == cmd.id)
        {
            return Err(archive_rejected(
                "Wait for the archive job to finish before editing setup.",
            ));
        }
        if let Some(existing) = &existing_same
            && existing.local_binding != cmd.local_binding
            && name_transaction::has_pending(&self.inner.state_dir, &cmd.id)?
        {
            return Err(ManagerError::PreflightRejected {
                cause: "A name change is still being recovered for this mapping.".to_owned(),
                next_step: "Finish a sync with the current Mac folder before changing it."
                    .to_owned(),
            });
        }
        if let Some(existing) = &existing_same
            && (has_selected_archives(&existing.archive_folders)
                || guard.archive_originals.contains_key(&cmd.id))
        {
            let journal = setup_archive_journal(&self.inner.state_dir, existing);
            let completed = guard.archive_originals.get(&cmd.id);
            if journal.has_pending()? {
                return Err(archive_rejected(
                    "An unfinished archive needs recovery. Restart FolderSync before editing this setup.",
                ));
            }
            if let Some(completed) = completed
                && !completed.is_empty()
            {
                if existing.local_binding != cmd.local_binding
                    || existing.collection != cmd.collection
                    || existing.account_id != cmd.account_id
                {
                    return Err(archive_rejected(
                        "An archive has already been prepared for this folder and destination.",
                    ));
                }
                for item in completed {
                    let choice = existing
                        .archive_folders
                        .get(&item.subfolder)
                        .cloned()
                        .unwrap_or_else(|| ArchiveChoice::new(ArchiveChoiceOrigin::Suggested));
                    archive_folders.insert(item.subfolder.clone(), choice);
                }
            }
        }

        let updating_draft = match &existing_same {
            Some(m) if m.state.readiness() == Readiness::Unconfigured => true,
            Some(m)
                if !is_draft
                    && m.state.readiness() == Readiness::NeedsInitialization
                    && m.active_generation_id.is_none()
                    && m.state.execution == Execution::Idle =>
            {
                // Allow Finish Setup to save reviewed edits & exclusions before starting first sync (HIGH #1).
                true
            }
            Some(_) => {
                return Err(ManagerError::PreflightRejected {
                    cause: format!("A mapping with ID `{}` already exists.", cmd.id),
                    next_step: "Choose a different mapping ID or inspect the existing mapping."
                        .to_string(),
                });
            }
            None => false,
        };
        let Some(account) = guard.store.get_account(&cmd.account_id)? else {
            return Err(ManagerError::NotFound {
                cause: format!("Account `{}` is not configured.", cmd.account_id),
                next_step: "Connect or register the account before adding mappings for it."
                    .to_string(),
            });
        };
        if verified_account
            .as_ref()
            .is_some_and(|verified| verified != &account)
        {
            return Err(ManagerError::PreflightRejected {
                cause: "The Drive account changed while FolderSync was checking the draft.".into(),
                next_step: "Check the account and try saving again.".into(),
            });
        }

        let existing: Vec<MappingRecord> = guard
            .store
            .list_mappings()?
            .into_iter()
            .filter(|m| !updating_draft || m.id != cmd.id)
            .collect();
        let candidate = LayoutCandidate {
            mapping_id: &cmd.id,
            local_binding: &cmd.local_binding,
            remote_endpoint: cmd.remote_endpoint.clone(),
            local_recovery_root: cmd.local_recovery_root.clone(),
            cloud_recovery_path: &cmd.cloud_recovery_path,
        };
        validate_complete_layout(
            &existing,
            Some(&candidate),
            &self.inner.state_dir,
            self.inner.finder_writer.dir(),
        )?;
        if let Some(chosen) = cmd.archived_originals_root.as_deref() {
            let volume = volume.check(&cmd.id, &cmd.local_binding)?;
            let holding = holding_folder(
                &volume.mount_path,
                Some(chosen),
                collection_name(&cmd.collection),
            )?;
            validate_archive_layout(
                &self.inner,
                &holding,
                Some(chosen),
                volume,
                &candidate,
                &existing,
            )?;
        }

        validate_mapping_collections(
            &existing,
            &cmd.account_id,
            &cmd.collection,
            &guard.device.id,
            verified_account.is_some(),
        )?;

        let effective_exclusions = effective_exclusions(&cmd.extra_exclusions)?;

        let (remote_kind, remote_value) = cmd.remote_endpoint.to_db_cols();
        let now = self.inner.clock.now_rfc3339();
        let initial_readiness = if is_draft {
            Readiness::Unconfigured
        } else {
            Readiness::NeedsInitialization
        };
        let initial_state = MappingState::new(initial_readiness, Execution::Idle, Intent::Enabled);

        let record = MappingRecord {
            id: cmd.id.clone(),
            device_id: guard.device.id.clone(),
            account_id: cmd.account_id,
            collection: cmd.collection,
            local_binding: cmd.local_binding,
            remote_endpoint_kind: remote_kind,
            remote_endpoint_value: remote_value,
            local_recovery_root: cmd.local_recovery_root,
            previous_local_recovery_roots: Vec::new(),
            cloud_recovery_path: cmd.cloud_recovery_path,
            schedule_interval_secs: cmd.schedule_interval.as_secs(),
            scheduling_enabled: false,
            state: initial_state,
            active_generation_id: None,
            exclusions: configured_exclusions(effective_exclusions, &archive_folders),
            archive_folders,
            archived_originals_root: cmd.archived_originals_root,
            max_delete_percent: max_delete_percent.value(),
            last_run_id: None,
            last_run_outcome: None,
            last_run_completed_at: None,
            last_run_summary_text: None,
            unreviewed_conflict_run_id: None,
            created_at: existing_same
                .as_ref()
                .map(|m| m.created_at.clone())
                .unwrap_or_else(|| now.clone()),
            updated_at: now.clone(),
        };

        if updating_draft {
            guard.store.update_mapping_draft(&record)?;
        } else {
            guard.store.insert_mapping(&record)?;
        }
        guard.volumes.insert(record.id.clone(), volume);
        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;
        self.inner
            .event_bus
            .publish_event(ManagerEvent::MappingAdded {
                mapping_id: cmd.id.clone(),
                timestamp: now,
            });

        Ok(CommandAcceptance {
            outcome: if is_draft {
                CommandOutcome::DraftSaved { mapping_id: cmd.id }
            } else {
                CommandOutcome::MappingAdded { mapping_id: cmd.id }
            },
            snapshot,
        })
    }

    fn handle_start_initialize(
        &self,
        cmd: InitializeCommand,
        resume: bool,
    ) -> Result<CommandAcceptance, ManagerError> {
        let mut guard = self.inner.state.lock().unwrap();
        require_current_engine(&self.inner, &mut guard)?;
        if guard.shutdown {
            return Err(ManagerError::InvalidState {
                mapping_id: cmd.mapping_id,
                cause: "FolderSync is shutting down.".into(),
                next_step: "Reopen FolderSync to continue.".into(),
            });
        }
        if guard.storage_blocked_mappings.contains(&cmd.mapping_id) {
            return Err(ManagerError::Storage {
                cause: format!(
                    "Mapping `{}` is held because a previous database save failed.",
                    cmd.mapping_id
                ),
                next_step:
                    "Check free disk space and restart FolderSync to reconcile unfinished runs."
                        .to_string(),
            });
        }
        if let Some(blocking) =
            find_blocking_global_orphan(&guard.store, self.inner.process_inspector.as_ref())?
        {
            return Err(ManagerError::ActiveJobConflict {
                active_mapping_id: blocking.mapping_id.clone(),
                cause: format!(
                    "Cannot start first sync while `{}` has an unresolved hold ({}).",
                    blocking.mapping_id,
                    plain_recovery_reason_label(&blocking.reason_kind)
                ),
                next_step:
                    "Open recovery details to resolve the earlier sync process before starting another sync."
                        .to_string(),
            });
        }
        if let Some(active) = &guard.active_run {
            return Err(ManagerError::ActiveJobConflict {
                active_mapping_id: active.mapping_id.clone(),
                cause: format!(
                    "Another sync (`{}`) is currently running.",
                    active.mapping_id
                ),
                next_step:
                    "Wait for the active sync to finish or stop it before starting a first sync."
                        .to_string(),
            });
        }
        if let Some((in_preflight, attempt_id)) = &guard.active_init_attempt
            && !guard.cancelled_init_attempts.contains(attempt_id)
        {
            return Err(ManagerError::ActiveJobConflict {
                active_mapping_id: in_preflight.clone(),
                cause: format!("First sync setup is already checking `{in_preflight}`."),
                next_step: "Wait for that check to finish before starting another first sync."
                    .to_string(),
            });
        }
        if let Some(in_preflight) = &guard.preflight_mapping {
            return Err(ManagerError::ActiveJobConflict {
                active_mapping_id: in_preflight.clone(),
                cause: format!("First sync setup is already checking `{in_preflight}`."),
                next_step: "Wait for that check to finish before starting another first sync."
                    .to_string(),
            });
        }
        if let Some(queued) = guard.job_queue.front() {
            return Err(ManagerError::ActiveJobConflict {
                active_mapping_id: queued.mapping_id.clone(),
                cause: format!(
                    "Another sync (`{}`) is already waiting in the queue.",
                    queued.mapping_id
                ),
                next_step: "Wait for queued syncs to finish before starting a first sync."
                    .to_string(),
            });
        }

        let mut mapping =
            guard
                .store
                .get_mapping(&cmd.mapping_id)?
                .ok_or_else(|| ManagerError::NotFound {
                    cause: format!("Mapping `{}` does not exist.", cmd.mapping_id),
                    next_step: "Add the mapping before starting its first sync.".to_string(),
                })?;
        validate_safe_path_id("mapping_id", mapping.id.as_str())?;

        adoption::require_unclaimed(&self.inner.state_dir, &guard, &mapping)?;
        if guard.filter_change_running(&mapping.id)
            || filter_change::hold(&guard.store, &mapping.id)?.is_some()
        {
            return Err(filter_change::rejected(
                "Finish or restore the subfolder update before starting first sync.",
            ));
        }

        let resume_attempt = if resume {
            let open_cases = guard.store.list_open_recovery_cases(&mapping.id)?;
            let attempt = guard.store.get_latest_run_for_mapping(&mapping.id)?;
            let attempt =
                stopped_first_sync(&mapping, attempt.as_ref(), &open_cases).ok_or_else(|| {
                    resume_state_error(
                        &mapping,
                        "This mapping has no first sync that can be resumed.",
                    )
                })?;
            let direction =
                first_sync_direction(attempt).expect("stopped first sync has a direction");
            resume_generation(&guard.store, &mapping, attempt, direction)?;
            Some((attempt.clone(), direction))
        } else {
            None
        };

        if !resume
            && (mapping.state.readiness() != Readiness::NeedsInitialization
                || mapping.state.execution != Execution::Idle)
        {
            return Err(ManagerError::InvalidState {
                mapping_id: mapping.id.clone(),
                cause: format!(
                    "Mapping `{}` cannot start first sync while {} ({}).",
                    mapping.id,
                    plain_readiness_label(mapping.state.readiness()),
                    plain_execution_label(mapping.state.execution)
                ),
                next_step:
                    "Only idle mappings waiting for first sync can be initialized; use Sync now or recovery for already set up mappings."
                        .to_string(),
            });
        }

        if guard.store.get_account(&mapping.account_id)?.is_none() {
            return Err(ManagerError::NotFound {
                cause: format!("Account `{}` is missing.", mapping.account_id),
                next_step: "Reconnect the account before starting first sync.".to_string(),
            });
        }

        guard.next_init_attempt_id += 1;
        let attempt_id = guard.next_init_attempt_id;
        mapping.state.execution = Execution::Queued;
        mapping.updated_at = self.inner.clock.now_rfc3339();
        guard.store.update_mapping_runtime(&mapping)?;
        guard.job_queue.push_back(QueuedJob {
            ticket: Uuid::new_v4(),
            automatic: false,
            is_follow_up: false,
            change_cause: None,
            mapping_id: mapping.id.clone(),
            kind: match resume_attempt {
                Some((run, direction)) => QueuedJobKind::Prepared {
                    generation_id: run.generation_id.clone(),
                    mode: RunMode::Initialize(direction),
                    first_sync: Some(FirstSyncRequest::Resume(Box::new(run))),
                },
                None => QueuedJobKind::InitializePreflight {
                    expected_direction: cmd.expected_direction,
                    attempt_id,
                },
            },
        });
        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;
        self.inner.worker_cv.notify_all();

        Ok(CommandAcceptance {
            outcome: CommandOutcome::InitializationPreflightQueued {
                mapping_id: mapping.id,
            },
            snapshot,
        })
    }

    fn handle_initialize(&self, cmd: InitializeCommand) -> Result<CommandAcceptance, ManagerError> {
        if self
            .inner
            .state
            .lock()
            .unwrap()
            .store
            .get_mapping(&cmd.mapping_id)?
            .is_some_and(|mapping| {
                has_selected_archives(&mapping.archive_folders) && !mapping.scheduling_enabled
            })
        {
            return self.handle_start_initialize(cmd, false);
        }
        // Phase 1 (short lock): validate state, claim preflight reservation, capture inputs, then DROP mutex!
        let snapshot_inputs = {
            let mut guard = self.inner.state.lock().unwrap();
            require_current_engine(&self.inner, &mut guard)?;
            if let Some(mapping) = guard.store.get_mapping(&cmd.mapping_id)? {
                adoption::require_unclaimed(&self.inner.state_dir, &guard, &mapping)?;
            }
            if guard.storage_blocked_mappings.contains(&cmd.mapping_id) {
                return Err(ManagerError::Storage {
                    cause: format!(
                        "Mapping `{}` is held because a previous database save failed.",
                        cmd.mapping_id
                    ),
                    next_step:
                        "Check free disk space and restart FolderSync to reconcile unfinished runs."
                            .to_string(),
                });
            }
            if let Some(blocking) =
                find_blocking_global_orphan(&guard.store, self.inner.process_inspector.as_ref())?
            {
                return Err(ManagerError::ActiveJobConflict {
                    active_mapping_id: blocking.mapping_id.clone(),
                    cause: format!(
                        "Cannot start first sync while `{}` has an unresolved hold ({}).",
                        blocking.mapping_id,
                        plain_recovery_reason_label(&blocking.reason_kind)
                    ),
                    next_step:
                        "Open recovery details to resolve the earlier sync process before starting another sync."
                            .to_string(),
                });
            }
            if let Some(active) = &guard.active_run {
                return Err(ManagerError::ActiveJobConflict {
                    active_mapping_id: active.mapping_id.clone(),
                    cause: format!(
                        "Another sync (`{}`) is currently running.",
                        active.mapping_id
                    ),
                    next_step:
                        "Wait for the active sync to finish or stop it before starting a first sync."
                            .to_string(),
                });
            }
            if let Some(in_preflight) = guard
                .preflight_mapping
                .as_ref()
                .or_else(|| guard.active_init_attempt.as_ref().map(|(id, _)| id))
            {
                return Err(ManagerError::ActiveJobConflict {
                    active_mapping_id: in_preflight.clone(),
                    cause: format!("First sync setup is already checking `{in_preflight}`."),
                    next_step: "Wait for that check to finish before starting another first sync."
                        .to_string(),
                });
            }
            if let Some(queued) = guard.job_queue.front() {
                return Err(ManagerError::ActiveJobConflict {
                    active_mapping_id: queued.mapping_id.clone(),
                    cause: format!(
                        "Another sync (`{}`) is already waiting in the queue.",
                        queued.mapping_id
                    ),
                    next_step: "Wait for queued syncs to finish before starting a first sync."
                        .to_string(),
                });
            }

            let mapping = guard.store.get_mapping(&cmd.mapping_id)?.ok_or_else(|| {
                ManagerError::NotFound {
                    cause: format!("Mapping `{}` does not exist.", cmd.mapping_id),
                    next_step: "Add the mapping before starting its first sync.".to_string(),
                }
            })?;
            validate_safe_path_id("mapping_id", mapping.id.as_str())?;

            if mapping.state.readiness() != Readiness::NeedsInitialization
                || mapping.state.execution != Execution::Idle
            {
                return Err(ManagerError::InvalidState {
                    mapping_id: mapping.id.clone(),
                    cause: format!(
                        "Mapping `{}` cannot start first sync while {} ({}).",
                        mapping.id,
                        plain_readiness_label(mapping.state.readiness()),
                        plain_execution_label(mapping.state.execution)
                    ),
                    next_step:
                        "Only idle mappings waiting for first sync can be initialized; use Sync now or recovery for already set up mappings."
                            .to_string(),
                });
            }

            let account = guard
                .store
                .get_account(&mapping.account_id)?
                .ok_or_else(|| ManagerError::NotFound {
                    cause: format!("Account `{}` is missing.", mapping.account_id),
                    next_step: "Reconnect the account before starting first sync.".to_string(),
                })?;
            let all_mappings = guard.store.list_mappings()?;
            let gen_num = guard.store.next_generation_number(&mapping.id)?;
            guard.preflight_mapping = Some(mapping.id.clone());
            guard.preflight_control = ProcessControl::default();
            (
                mapping,
                account,
                all_mappings,
                gen_num,
                guard.preflight_control.clone(),
            )
        };

        struct PreflightResetGuard<'a>(&'a ManagerInner);
        impl Drop for PreflightResetGuard<'_> {
            fn drop(&mut self) {
                if let Ok(mut g) = self.0.state.lock() {
                    g.preflight_mapping = None;
                    self.0.worker_cv.notify_all();
                }
            }
        }
        let _preflight_guard = PreflightResetGuard(&self.inner);

        // Phase 2 (NO state mutex held!): run layout checks, recursive directory inventory,
        // engine probe, recovery directory creation, and marker setup.
        let (mapping_snap, account, all_mappings, gen_num, control) = snapshot_inputs;
        let preflight = run_init_preflight_unlocked(
            &self.inner,
            &mapping_snap,
            (&account, None),
            &all_mappings,
            gen_num,
            InitialSetup::Directional(cmd.expected_direction, &control),
            &|| control.check().is_err(),
        )?
        .ok_or_else(|| ManagerError::InvalidState {
            mapping_id: cmd.mapping_id.clone(),
            cause: "First sync setup was cancelled.".to_string(),
            next_step: "Start first sync again when ready.".to_string(),
        })?;

        // Phase 3 (re-acquire mutex): recheck state, persist generation, queue job, publish snapshot.
        let mut guard = self.inner.state.lock().unwrap();
        require_current_engine(&self.inner, &mut guard)?;
        if guard.shutdown {
            return Err(ManagerError::InvalidState {
                mapping_id: cmd.mapping_id,
                cause: "FolderSync is shutting down.".to_string(),
                next_step: "Reopen FolderSync to finish setup.".to_string(),
            });
        }
        let mut mapping =
            guard
                .store
                .get_mapping(&cmd.mapping_id)?
                .ok_or_else(|| ManagerError::NotFound {
                    cause: format!("Mapping `{}` no longer exists.", cmd.mapping_id),
                    next_step: "Add the mapping again to set it up.".to_string(),
                })?;
        if control.check().is_err()
            || !same_volume_inputs(&mapping_snap, &mapping)
            || mapping_snap.exclusions != mapping.exclusions
            || mapping.state.readiness() != Readiness::NeedsInitialization
            || mapping.state.execution != Execution::Idle
        {
            return Err(ManagerError::InvalidState {
                mapping_id: mapping.id.clone(),
                cause: format!(
                    "Mapping `{}` changed state during preflight ({} / {}).",
                    mapping.id,
                    plain_readiness_label(mapping.state.readiness()),
                    plain_execution_label(mapping.state.execution)
                ),
                next_step: "Review the mapping status and retry first sync.".to_string(),
            });
        }

        let gen_id = preflight.gen_record.id.clone();
        let direction = preflight.direction;
        write_binding_marker(&self.inner.state_dir, &preflight.gen_record)?;
        guard.store.insert_generation(&preflight.gen_record)?;

        mapping.state.execution = Execution::Queued;
        mapping.updated_at = self.inner.clock.now_rfc3339();
        guard.store.update_mapping_runtime(&mapping)?;

        guard.job_queue.push_front(QueuedJob {
            ticket: Uuid::new_v4(),
            automatic: false,
            is_follow_up: false,
            change_cause: None,
            mapping_id: mapping.id.clone(),
            kind: QueuedJobKind::Prepared {
                generation_id: gen_id,
                mode: RunMode::Initialize(direction),
                first_sync: Some(FirstSyncRequest::Fresh {
                    inventory: preflight.expected,
                }),
            },
        });
        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;
        self.inner.worker_cv.notify_all();

        Ok(CommandAcceptance {
            outcome: CommandOutcome::InitializationQueued {
                mapping_id: mapping.id,
                direction,
            },
            snapshot,
        })
    }

    fn handle_run_now(&self, mapping_id: MappingId) -> Result<CommandAcceptance, ManagerError> {
        {
            let mut guard = self.inner.state.lock().unwrap();
            require_current_engine(&self.inner, &mut guard)?;
            if guard.filter_change_running(&mapping_id) {
                return Err(filter_change::rejected(
                    "Wait for the current folder change to finish.",
                ));
            }
        }
        let _priority = ManualSyncPriority::acquire(&self.inner);
        let mut checked = read_mapping_check(&self.inner, &mapping_id, true)?;
        let mut guard = self.inner.state.lock().unwrap();
        require_current_engine(&self.inner, &mut guard)?;
        if guard.storage_blocked_mappings.contains(&mapping_id) {
            return Err(ManagerError::Storage {
                cause: format!(
                    "Mapping `{mapping_id}` is held because a previous database save failed."
                ),
                next_step:
                    "Check free disk space and restart FolderSync to reconcile unfinished runs."
                        .to_string(),
            });
        }
        if let Some(blocking) =
            find_blocking_global_orphan(&guard.store, self.inner.process_inspector.as_ref())?
        {
            return Err(ManagerError::ActiveJobConflict {
                active_mapping_id: blocking.mapping_id.clone(),
                cause: format!(
                    "Cannot start a sync while `{}` has an unresolved hold ({}).",
                    blocking.mapping_id,
                    plain_recovery_reason_label(&blocking.reason_kind)
                ),
                next_step:
                    "Open recovery details to resolve the earlier sync process before starting another sync."
                        .to_string(),
            });
        }

        let mut mapping = reload_checked_mapping(&guard, &checked.mapping)?;
        if guard.filter_change_running(&mapping.id)
            || filter_change::hold(&guard.store, &mapping.id)?.is_some()
        {
            return Err(filter_change::rejected(
                "A change to exclusions is already running.",
            ));
        }
        if apply_checked_volume(&self.inner, &mut guard, &mut mapping, &checked)? {
            publish_updated_snapshot(&self.inner, &mut guard)?;
        }
        if let Some(volume) = guard.volumes.get(&mapping.id) {
            volume.check(&mapping.id, &mapping.local_binding)?;
        }
        if mapping.state.intent == Intent::Paused {
            return Err(ManagerError::InvalidState {
                mapping_id,
                cause: format!("Mapping `{}` is paused.", mapping.id),
                next_step: "Resume the mapping before running a sync.".to_string(),
            });
        }
        if mapping.state.readiness() != Readiness::Ready {
            return Err(ManagerError::InvalidState {
                mapping_id,
                cause: format!(
                    "Mapping `{}` is not ready to sync ({}).",
                    mapping.id,
                    plain_readiness_label(mapping.state.readiness())
                ),
                next_step: match mapping.state.readiness() {
                    Readiness::NeedsInitialization => {
                        "Finish first sync setup before syncing this folder.".to_string()
                    }
                    Readiness::RecoveryRequired => {
                        "Open recovery details before resuming sync.".to_string()
                    }
                    Readiness::VolumeUnavailable => {
                        "Reconnect the drive and try again.".to_string()
                    }
                    Readiness::AuthenticationRequired => {
                        "Reconnect the account and try again.".to_string()
                    }
                    Readiness::EndpointChanged => {
                        "Review the changed folder before syncing.".to_string()
                    }
                    Readiness::Unconfigured => "Finish setting up the mapping first.".to_string(),
                    Readiness::Ready => unreachable!(),
                },
            });
        }

        // Spec §6 / §13: Sync now on an already-queued mapping moves it to the FRONT of the queue!
        if mapping.state.execution == Execution::Queued {
            if let Some(pos) = guard
                .job_queue
                .iter()
                .position(|j| j.mapping_id == mapping.id)
                && let Some(mut job) = guard.job_queue.remove(pos)
            {
                job.automatic = false;
                job.change_cause = None;
                cancel_unchanged_check(&guard, &mapping.id);
                guard.job_queue.push_front(job);
            }
            let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;
            return Ok(CommandAcceptance {
                outcome: CommandOutcome::RunPrioritized {
                    mapping_id: mapping.id,
                },
                snapshot,
            });
        }

        if mapping.state.execution != Execution::Idle {
            return Err(ManagerError::InvalidState {
                mapping_id,
                cause: format!(
                    "Mapping `{}` is already {}.",
                    mapping.id,
                    plain_execution_label(mapping.state.execution)
                ),
                next_step: "Wait for the current run to finish or stop it.".to_string(),
            });
        }

        let Some(gen_id) = mapping.active_generation_id.clone() else {
            return Err(ManagerError::InvalidState {
                mapping_id,
                cause: format!("Mapping `{}` has no active setup generation.", mapping.id),
                next_step: "Finish first sync setup to establish a baseline.".to_string(),
            });
        };

        if let Some(QueuedJobKind::FilterChange(job)) =
            filter_change::resume_archive_kind(&self.inner.state_dir, &mapping.id)?
        {
            return filter_change::queue(&self.inner, &mut guard, mapping, job);
        }

        if let Some(Err((event, err))) = checked.endpoints.take() {
            record_preflight_check_failure(&self.inner, &mut guard, &mut mapping, event, &err)?;
            publish_updated_snapshot(&self.inner, &mut guard)?;
            return Err(*err);
        }

        let transition = apply_user_action(mapping.state, UserAction::RunNow);
        if transition.effect != TransitionEffect::ScheduleRun {
            return Err(ManagerError::InvalidState {
                mapping_id: mapping.id.clone(),
                cause: format!("Mapping `{}` cannot start a run right now.", mapping.id),
                next_step: "Inspect mapping status and readiness before retrying.".to_string(),
            });
        }

        mapping.state = transition.state;
        mapping.updated_at = self.inner.clock.now_rfc3339();
        guard.store.update_mapping_runtime(&mapping)?;

        guard.job_queue.push_front(QueuedJob {
            ticket: Uuid::new_v4(),
            automatic: false,
            is_follow_up: false,
            change_cause: None,
            mapping_id: mapping.id.clone(),
            kind: QueuedJobKind::Prepared {
                generation_id: gen_id,
                mode: RunMode::Normal,
                first_sync: None,
            },
        });
        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;
        self.inner.worker_cv.notify_all();

        Ok(CommandAcceptance {
            outcome: CommandOutcome::RunQueued {
                mapping_id: mapping.id,
            },
            snapshot,
        })
    }

    fn handle_sync_ready_mappings(&self) -> Result<CommandAcceptance, ManagerError> {
        let mut guard = self.inner.state.lock().unwrap();
        require_current_engine(&self.inner, &mut guard)?;
        if let Some(blocking) =
            find_blocking_global_orphan(&guard.store, self.inner.process_inspector.as_ref())?
        {
            return Err(ManagerError::ActiveJobConflict {
                active_mapping_id: blocking.mapping_id.clone(),
                cause: format!(
                    "Cannot start syncing while `{}` has an unresolved hold ({}).",
                    blocking.mapping_id,
                    plain_recovery_reason_label(&blocking.reason_kind)
                ),
                next_step:
                    "Open recovery details to resolve the earlier sync process before starting another sync."
                        .to_string(),
            });
        }

        let mut queued_ids = Vec::new();
        let now = self.inner.clock.now_rfc3339();

        for mut mapping in guard.store.list_mappings()? {
            if guard.storage_blocked_mappings.contains(&mapping.id)
                || guard.filter_change_running(&mapping.id)
                || filter_change::hold(&guard.store, &mapping.id)?.is_some()
                || mapping.state.readiness() != Readiness::Ready
                || mapping.state.execution != Execution::Idle
                || mapping.state.intent != Intent::Enabled
            {
                continue;
            }
            let Some(gen_id) = mapping.active_generation_id.clone() else {
                continue;
            };
            let kind = filter_change::resume_archive_kind(&self.inner.state_dir, &mapping.id)?
                .unwrap_or(QueuedJobKind::Prepared {
                    generation_id: gen_id,
                    mode: RunMode::Normal,
                    first_sync: None,
                });
            let transition = apply_user_action(mapping.state, UserAction::RunNow);
            if transition.effect != TransitionEffect::ScheduleRun {
                continue;
            }
            mapping.state = transition.state;
            mapping.updated_at = now.clone();
            guard.store.update_mapping_runtime(&mapping)?;
            guard.job_queue.push_back(QueuedJob {
                ticket: Uuid::new_v4(),
                automatic: false,
                is_follow_up: false,
                change_cause: None,
                mapping_id: mapping.id.clone(),
                kind,
            });
            queued_ids.push(mapping.id);
            self.inner.worker_cv.notify_all();
        }

        if !queued_ids.is_empty() {
            cancel_live_poll(&guard);
        }
        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;
        Ok(CommandAcceptance {
            outcome: CommandOutcome::ReadyMappingsQueued {
                mapping_ids: queued_ids,
            },
            snapshot,
        })
    }

    fn handle_set_bandwidth_limit(
        &self,
        limit: Option<u32>,
    ) -> Result<CommandAcceptance, ManagerError> {
        if let Some(value) = limit
            && !(1..=MAX_BANDWIDTH_LIMIT_MIB_S).contains(&value)
        {
            return Err(ManagerError::PreflightRejected {
                cause: format!("Enter a whole number from 1 to {MAX_BANDWIDTH_LIMIT_MIB_S} MiB/s."),
                next_step: "Choose No limit to remove the cap.".into(),
            });
        }
        let mut guard = self.inner.state.lock().unwrap();
        guard.store.set_bandwidth_limit(&guard.device.id, limit)?;
        guard.bandwidth_limit_mib_s = limit;
        Ok(CommandAcceptance {
            outcome: CommandOutcome::BandwidthLimitUpdated,
            snapshot: publish_updated_snapshot(&self.inner, &mut guard)?,
        })
    }

    fn handle_set_default_recovery_folder(
        &self,
        path: Option<PathBuf>,
    ) -> Result<CommandAcceptance, ManagerError> {
        let mut guard = self.inner.state.lock().unwrap();
        let folder = path
            .map(|path| {
                if !path.is_absolute() {
                    return Err(ManagerError::PreflightRejected {
                        cause: "The default recovery folder must be an absolute path.".into(),
                        next_step: "Choose an existing folder in Preferences.".into(),
                    });
                }
                validate_recovery_root_dir_candidate("Default recovery folder", &path)?;
                let canonical = fs::canonicalize(&path)
                    .map_err(|_| unavailable_default_recovery_folder(&path))?;
                let volume =
                    recovery_preference_volume(self.inner.volume_probe.as_ref(), &canonical)?;
                validate_recovery_preference_layout(&canonical, &guard.store.list_mappings()?)?;
                Ok((canonical, volume.identity.stable_id))
            })
            .transpose()?;
        let stored = folder
            .as_ref()
            .map(|(path, volume_id)| {
                path.to_str()
                    .map(|path| (path, volume_id.as_str()))
                    .ok_or_else(|| ManagerError::PreflightRejected {
                        cause: "The default recovery folder has an unsupported folder name.".into(),
                        next_step: "Choose a different folder in Preferences.".into(),
                    })
            })
            .transpose()?;
        guard
            .store
            .set_default_recovery_folder(&guard.device.id, stored)?;
        guard.default_recovery_folder = folder;
        Ok(CommandAcceptance {
            outcome: CommandOutcome::DefaultRecoveryFolderUpdated,
            snapshot: publish_updated_snapshot(&self.inner, &mut guard)?,
        })
    }

    fn handle_set_scheduling_paused(
        &self,
        paused: bool,
    ) -> Result<CommandAcceptance, ManagerError> {
        let mut guard = self.inner.state.lock().unwrap();
        // Prepare the fallible view before writing the setting, then publish only
        // after the new intent is durable.
        let snapshot = build_snapshot_with_scheduling(&guard, self.inner.clock.as_ref(), paused)?;
        guard
            .store
            .set_scheduling_paused(&guard.device.id, paused)?;
        guard.scheduling_paused = paused;
        if paused {
            cancel_live_poll(&guard);
        }
        if paused && let Some((_, control)) = &guard.active_unchanged_check {
            control.cancel();
        }
        self.inner.worker_cv.notify_all();
        let snapshot = publish_built_snapshot(&self.inner, &mut guard, snapshot, true);
        Ok(CommandAcceptance {
            outcome: CommandOutcome::SchedulingPauseUpdated { paused },
            snapshot,
        })
    }

    fn handle_acknowledge_conflicts(
        &self,
        mapping_id: MappingId,
    ) -> Result<CommandAcceptance, ManagerError> {
        let mut guard = self.inner.state.lock().unwrap();
        let mut mapping =
            guard
                .store
                .get_mapping(&mapping_id)?
                .ok_or_else(|| ManagerError::NotFound {
                    cause: format!("Mapping `{mapping_id}` does not exist."),
                    next_step: "Check the mapping list and try again.".to_string(),
                })?;

        // Preserve `last_run_outcome == SuccessWithConflicts` and run history; clear ONLY the unreviewed notice (Q5).
        mapping.unreviewed_conflict_run_id = None;
        mapping.updated_at = self.inner.clock.now_rfc3339();
        guard.store.update_mapping_runtime(&mapping)?;
        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;

        Ok(CommandAcceptance {
            outcome: CommandOutcome::ConflictsAcknowledged { mapping_id },
            snapshot,
        })
    }

    fn handle_check_again(&self, mapping_id: MappingId) -> Result<CommandAcceptance, ManagerError> {
        let mut checked = read_mapping_check(&self.inner, &mapping_id, false)?;
        let mut guard = self.inner.state.lock().unwrap();
        let mut mapping = reload_checked_mapping(&guard, &checked.mapping)?;
        adoption::require_finished(&self.inner.state_dir, &mapping)?;
        if apply_checked_volume(&self.inner, &mut guard, &mut mapping, &checked)? {
            publish_updated_snapshot(&self.inner, &mut guard)?;
        }
        let Some(result) = checked.endpoints.take() else {
            return Err(ManagerError::InvalidState {
                mapping_id,
                cause: format!("Mapping `{}` has not completed first sync yet.", mapping.id),
                next_step: "Finish first sync setup before checking folder identity.".to_string(),
            });
        };
        result.map_err(|(_, err)| *err)?;

        // A successful Drive endpoint check includes a ready account and a
        // verified generation. Recheck readiness before clearing the hold.
        if mapping.state.readiness() == Readiness::AuthenticationRequired
            && mapping.remote_endpoint_kind == "drive_remote"
            && guard
                .store
                .get_account(&mapping.account_id)?
                .is_some_and(|account| account.auth_status == "ready")
        {
            mapping.state = apply_event(mapping.state, ObservedEvent::AuthenticationRestored).state;
        }

        match mapping.state.readiness() {
            Readiness::EndpointChanged => {
                mapping.state = apply_event(mapping.state, ObservedEvent::EndpointValidated).state;
            }
            Readiness::VolumeUnavailable => {
                mapping.state = apply_event(mapping.state, ObservedEvent::VolumeAvailable).state;
            }
            Readiness::AuthenticationRequired => {
                return Err(ManagerError::InvalidState {
                    mapping_id,
                    cause: format!(
                        "Account `{}` still requires sign-in before syncing.",
                        mapping.account_id
                    ),
                    next_step: "Reconnect the account in Accounts first.".to_string(),
                });
            }
            Readiness::RecoveryRequired => {
                return Err(ManagerError::InvalidState {
                    mapping_id,
                    cause: format!("Mapping `{}` still requires recovery review.", mapping.id),
                    next_step: "Open Start recovery… to review the run log and recovery copies."
                        .to_string(),
                });
            }
            _ => {}
        }

        mapping.updated_at = self.inner.clock.now_rfc3339();
        guard.store.update_mapping_runtime(&mapping)?;
        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;

        Ok(CommandAcceptance {
            outcome: CommandOutcome::CheckAgainVerified { mapping_id },
            snapshot,
        })
    }

    fn handle_complete_recovery(
        &self,
        mapping_id: MappingId,
        resume_and_run: bool,
    ) -> Result<CommandAcceptance, ManagerError> {
        let mut checked = read_mapping_check(&self.inner, &mapping_id, false)?;
        let mut guard = self.inner.state.lock().unwrap();
        if resume_and_run {
            require_current_engine(&self.inner, &mut guard)?;
        }
        if guard
            .store
            .list_open_recovery_cases(&mapping_id)?
            .iter()
            .any(|case| case.reason_kind == filter_change::ARCHIVE_HOLD)
        {
            return Err(filter_change::rejected(
                "Open the folder's page to finish the archive or put the moved files back.",
            ));
        }
        if let Some(blocking) =
            find_blocking_global_orphan(&guard.store, self.inner.process_inspector.as_ref())?
        {
            return Err(ManagerError::ActiveJobConflict {
                active_mapping_id: blocking.mapping_id.clone(),
                cause: format!(
                    "Cannot clear recovery while `{}` has an unresolved hold ({}).",
                    blocking.mapping_id,
                    plain_recovery_reason_label(&blocking.reason_kind)
                ),
                next_step:
                    "Confirm the earlier sync process has stopped or export diagnostics before resuming."
                        .to_string(),
            });
        }

        let mut mapping = reload_checked_mapping(&guard, &checked.mapping)?;
        if apply_checked_volume(&self.inner, &mut guard, &mut mapping, &checked)? {
            publish_updated_snapshot(&self.inner, &mut guard)?;
        }
        if filter_change::hold(&guard.store, &mapping.id)?.is_some()
            || guard.filter_change_running(&mapping.id)
        {
            return Err(filter_change::rejected(
                "Choose Finish excluding or Put the moved files back in Recovery.",
            ));
        }
        if mapping.state.readiness() != Readiness::RecoveryRequired {
            return Err(ManagerError::InvalidState {
                mapping_id,
                cause: format!(
                    "Mapping `{}` is not waiting for recovery ({}).",
                    mapping.id,
                    plain_readiness_label(mapping.state.readiness())
                ),
                next_step: "No recovery action is needed for this mapping.".to_string(),
            });
        }

        let next_readiness = if let Some(result) = checked.endpoints.take() {
            result.map_err(|(_, err)| *err)?;
            sync_core::PostRecoveryReadiness::Ready
        } else {
            sync_core::PostRecoveryReadiness::NeedsInitialization
        };

        let now = self.inner.clock.now_rfc3339();
        mapping.state = apply_event(
            mapping.state,
            ObservedEvent::RecoveryCompleted { next_readiness },
        )
        .state;

        let mut queue_gen_id = None;
        if resume_and_run && next_readiness == sync_core::PostRecoveryReadiness::Ready {
            mapping.state = apply_user_action(mapping.state, UserAction::Resume).state;
            mapping.state.execution = Execution::Idle;
            let run_t = apply_user_action(mapping.state, UserAction::RunNow);
            if run_t.effect == TransitionEffect::ScheduleRun {
                mapping.state = run_t.state;
                queue_gen_id = mapping.active_generation_id.clone();
            }
        } else {
            mapping.state = apply_user_action(mapping.state, UserAction::Pause).state;
        }
        mapping.updated_at = now.clone();

        let note = if resume_and_run {
            "User completed recovery checklist and resumed normal sync."
        } else {
            "User completed recovery checklist and kept mapping paused."
        };
        guard
            .store
            .resolve_recovery_and_update_mapping(&mapping, &now, note)?;

        if let Some(gen_id) = queue_gen_id {
            guard.job_queue.push_back(QueuedJob {
                ticket: Uuid::new_v4(),
                automatic: false,
                is_follow_up: false,
                change_cause: None,
                mapping_id: mapping.id.clone(),
                kind: QueuedJobKind::Prepared {
                    generation_id: gen_id,
                    mode: RunMode::Normal,
                    first_sync: None,
                },
            });
            self.inner.worker_cv.notify_all();
        }

        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;
        Ok(CommandAcceptance {
            outcome: CommandOutcome::RecoveryCompleted {
                mapping_id: mapping.id,
                resumed: resume_and_run,
            },
            snapshot,
        })
    }

    fn handle_remove_mapping(
        &self,
        mapping_id: MappingId,
    ) -> Result<CommandAcceptance, ManagerError> {
        let mut guard = self.inner.state.lock().unwrap();
        let mapping =
            guard
                .store
                .get_mapping(&mapping_id)?
                .ok_or_else(|| ManagerError::NotFound {
                    cause: format!("Mapping `{mapping_id}` does not exist."),
                    next_step: "Check the mapping list and try again.".to_string(),
                })?;

        adoption::require_unclaimed(&self.inner.state_dir, &guard, &mapping)?;
        if filter_change::hold(&guard.store, &mapping.id)?.is_some()
            || guard.filter_change_running(&mapping.id)
        {
            return Err(filter_change::rejected(
                "Finish excluding or put the moved files back before removing this mapping.",
            ));
        }

        if matches!(
            mapping.state.execution,
            Execution::Running | Execution::Stopping
        ) || guard.preflight_mapping.as_ref() == Some(&mapping.id)
            || guard
                .active_init_attempt
                .as_ref()
                .is_some_and(|(id, _)| id == &mapping.id)
            || guard
                .active_run
                .as_ref()
                .is_some_and(|a| a.mapping_id == mapping.id)
            || guard
                .archive_progress
                .as_ref()
                .is_some_and(|a| a.mapping_id == mapping.id)
        {
            return Err(ManagerError::InvalidState {
                mapping_id,
                cause: format!(
                    "Mapping `{}` is currently {}.",
                    mapping.id,
                    plain_execution_label(mapping.state.execution)
                ),
                next_step:
                    "Stop the running sync and wait for it to finish before removing this mapping."
                        .to_string(),
            });
        }

        // Refuse removal while any live or ambiguous orphan evidence exists for this mapping (HIGH #7).
        for case in guard.store.list_open_recovery_cases(&mapping.id)? {
            let blocks_removal = match case.reason_kind.as_str() {
                "orphan_ambiguous" => true,
                "orphan_running" | "shutdown_timeout" => {
                    let run = case
                        .run_id
                        .as_ref()
                        .map(|rid| guard.store.get_run(rid))
                        .transpose()?
                        .flatten();
                    let alive = case.orphan_pid.and_then(|pid| {
                        probe_orphan_liveness(
                            self.inner.process_inspector.as_ref(),
                            pid,
                            run.as_ref(),
                        )
                    });
                    alive != Some(false)
                }
                _ => false,
            };
            if blocks_removal {
                return Err(ManagerError::ActiveJobConflict {
                    active_mapping_id: mapping.id.clone(),
                    cause: format!(
                        "Cannot remove mapping `{}` while an earlier sync process may still be running ({}).",
                        mapping.id,
                        plain_recovery_reason_label(&case.reason_kind)
                    ),
                    next_step:
                        "Open recovery details to confirm the earlier sync process has stopped before removing this mapping."
                            .to_string(),
                });
            }
        }

        let journal = setup_archive_journal(&self.inner.state_dir, &mapping);
        if journal.has_pending()? {
            return Err(archive_rejected(
                "An unfinished archive needs recovery. Restart FolderSync before removing this mapping.",
            ));
        }
        if name_transaction::has_pending(&self.inner.state_dir, &mapping.id)? {
            return Err(ManagerError::PreflightRejected {
                cause: "A name change is still being recovered for this mapping.".to_owned(),
                next_step: "Finish a sync with this mapping before removing it.".to_owned(),
            });
        }
        adoption::forget_completed(&self.inner.state_dir, &mapping)?;
        cancel_unchanged_check(&guard, &mapping.id);
        guard.job_queue.retain(|j| j.mapping_id != mapping.id);
        guard.storage_blocked_mappings.remove(&mapping.id);
        // Deletes only DB records; local folder, cloud folder, and recovery copies stay untouched (§7).
        guard.store.delete_mapping_cascade(&mapping.id)?;
        cancel_live_poll(&guard);
        guard.skip_baselines.remove(&mapping.id);
        journal.forget_completed()?;
        guard.volumes.remove(&mapping.id);
        guard.schedules.remove(&mapping.id);
        guard.archive_originals.remove(&mapping.id);
        guard.archive_problems.remove(&mapping.id);
        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;
        self.inner.idle_cv.notify_all();

        Ok(CommandAcceptance {
            outcome: CommandOutcome::MappingRemoved { mapping_id },
            snapshot,
        })
    }

    fn handle_set_schedule_interval(
        &self,
        mapping_id: MappingId,
        interval_secs: u64,
    ) -> Result<CommandAcceptance, ManagerError> {
        if !(60..=86_400).contains(&interval_secs) {
            return Err(ManagerError::PreflightRejected {
                cause: "Schedule interval must be between 1 minute and 24 hours.".to_string(),
                next_step: "Choose a safety check interval from 1 minute to 24 hours.".to_string(),
            });
        }
        let mut guard = self.inner.state.lock().unwrap();
        let Some(mapping) = guard.store.get_mapping(&mapping_id)? else {
            return Err(ManagerError::NotFound {
                cause: format!("Mapping `{mapping_id}` does not exist."),
                next_step: "Check the mapping list and try again.".to_string(),
            });
        };
        let now = self.inner.clock.now_rfc3339();
        guard
            .store
            .update_mapping_schedule_interval(&mapping_id, interval_secs, &now)?;
        if mapping.schedule_interval_secs != interval_secs
            && let Some(schedule) = guard.schedules.get_mut(&mapping_id)
        {
            schedule.overdue_at_open = None;
        }
        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;
        Ok(CommandAcceptance {
            outcome: CommandOutcome::ScheduleIntervalUpdated {
                mapping_id,
                interval_secs,
            },
            snapshot,
        })
    }

    fn handle_change_local_recovery_root(
        &self,
        mapping_id: MappingId,
        path: &Path,
    ) -> Result<CommandAcceptance, ManagerError> {
        let mut guard = self.inner.state.lock().unwrap();
        let mut mapping = lookup_mapping(&guard.store, &mapping_id)?;
        adoption::require_unclaimed(&self.inner.state_dir, &guard, &mapping)?;
        if filter_change::pending_archive(&self.inner.state_dir, &mapping_id)? {
            return Err(filter_change::rejected(
                "Finish the pending archive before changing the Recovery folder.",
            ));
        }
        let open_cases = guard.store.list_open_recovery_cases(&mapping_id)?;
        if let Some(cause) = recovery_change_blocker(&guard, &mapping, !open_cases.is_empty()) {
            return Err(ManagerError::InvalidState {
                mapping_id,
                cause: cause.to_owned(),
                next_step:
                    "Try changing the recovery folder again when the mapping is ready for changes."
                        .to_owned(),
            });
        }

        if path.as_os_str().is_empty() {
            return Err(ManagerError::PreflightRejected {
                cause: "The local recovery folder path is empty.".to_owned(),
                next_step: "Choose a folder on a connected drive.".to_owned(),
            });
        }
        let path = std::path::absolute(path).map_err(|err| ManagerError::PreflightRejected {
            cause: format!("Could not resolve the selected recovery folder. {err}"),
            next_step: "Choose a folder on a connected drive.".to_owned(),
        })?;
        validate_recovery_root_dir_candidate("local recovery folder", &path)?;
        let selected_volume = self.detect_recovery_volume(&path)?;
        let recovery_root = resolve_absolute_path("local recovery folder", &path)?;
        if recovery_root.to_str().is_none() {
            return Err(ManagerError::PreflightRejected {
                cause: "The recovery folder path must be valid UTF-8.".to_owned(),
                next_step: "Choose a recovery folder with a different path.".to_owned(),
            });
        }
        let outcome = CommandOutcome::RecoveryLocationChanged { mapping_id };
        let mut mappings = guard.store.list_mappings()?;
        for other in &mappings {
            let remote_recovery = Path::new(&other.cloud_recovery_path);
            let own_mapping = other.id == mapping.id;
            let all_roots = std::iter::once(&other.local_recovery_root)
                .chain(&other.previous_local_recovery_roots)
                .map(|path| (path.as_path(), own_mapping))
                .chain(
                    remote_recovery
                        .is_absolute()
                        .then_some((remote_recovery, false)),
                )
                .chain(
                    other
                        .archived_originals_root
                        .as_deref()
                        .map(|path| (path, false)),
                )
                .chain(
                    guard
                        .archive_originals
                        .get(&other.id)
                        .into_iter()
                        .flatten()
                        .filter(|original| {
                            fs::symlink_metadata(&original.path).is_ok_and(|meta| meta.is_dir())
                        })
                        .filter_map(|original| original.path.parent())
                        .map(|path| (path, false)),
                );
            for (existing, can_reselect) in all_roots {
                if paths_overlap(&recovery_root, existing)
                    && !(can_reselect && recovery_root == existing)
                {
                    return Err(ManagerError::PreflightRejected {
                        cause: format!(
                            "Local recovery folder `{}` overlaps recovery folder `{}`.",
                            recovery_root.display(),
                            existing.display()
                        ),
                        next_step: "Choose a separate recovery folder.".to_owned(),
                    });
                }
            }
        }
        mappings.retain(|other| other.id != mapping.id);
        let candidate = LayoutCandidate {
            mapping_id: &mapping.id,
            local_binding: &mapping.local_binding,
            remote_endpoint: RemoteEndpoint::from_db_cols(
                &mapping.remote_endpoint_kind,
                &mapping.remote_endpoint_value,
            )?,
            local_recovery_root: recovery_root.clone(),
            cloud_recovery_path: &mapping.cloud_recovery_path,
        };
        validate_complete_layout(
            &mappings,
            Some(&candidate),
            &self.inner.state_dir,
            self.inner.finder_writer.dir(),
        )?;
        let finder_dir =
            resolve_absolute_path("Finder status directory", self.inner.finder_writer.dir())?;
        if paths_overlap(&recovery_root, &finder_dir) {
            return Err(ManagerError::PreflightRejected {
                cause: "The recovery folder overlaps FolderSync's Finder status directory."
                    .to_owned(),
                next_step: "Choose a separate recovery folder.".to_owned(),
            });
        }

        ensure_local_recovery_root(
            self.inner.volume_probe.as_ref(),
            &recovery_root,
            Some(&selected_volume),
        )?;
        if recovery_root == mapping.local_recovery_root {
            let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;
            return Ok(CommandAcceptance { outcome, snapshot });
        }

        let old_root = std::mem::replace(&mut mapping.local_recovery_root, recovery_root);
        mapping.previous_local_recovery_roots.insert(0, old_root);
        mapping.previous_local_recovery_roots.retain(|path| {
            // An unavailable drive may still contain earlier recovery copies.
            let known_empty = fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
                && fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
                && self.detect_recovery_volume(path).is_ok();
            path != &mapping.local_recovery_root && !known_empty
        });
        mapping
            .previous_local_recovery_roots
            .truncate(MAX_PREVIOUS_RECOVERY_ROOTS);
        mapping.updated_at = self.inner.clock.now_rfc3339();
        // The existing generation describes the bisync baseline (endpoints and filters).
        // Each new run reads the updated setting and freezes its own backup paths.
        guard.store.update_local_recovery_root(&mapping)?;
        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;
        Ok(CommandAcceptance { outcome, snapshot })
    }

    fn handle_remove_account(
        &self,
        account_id: AccountId,
    ) -> Result<CommandAcceptance, ManagerError> {
        let account = self
            .inner
            .accounts
            .get_account(&account_id)
            .map_err(drive_error)?;
        let _account_lock = if account.is_some_and(|account| account.kind == "drive") {
            Some(
                self.inner
                    .accounts
                    .try_account_lock(&account_id)
                    .map_err(drive_error)?,
            )
        } else {
            None
        };
        let mut guard = self.inner.state.lock().unwrap();
        if guard.folder_sizes.values().any(|size| {
            size.account_id == account_id && size.status == FolderSizeStatus::Calculating
        }) {
            return Err(ManagerError::PreflightRejected {
                cause: "A folder size is being calculated for this account.".into(),
                next_step:
                    "Cancel the calculation or wait for it to finish before removing the account."
                        .into(),
            });
        }
        if guard
            .authorization
            .as_ref()
            .is_some_and(|(id, _)| id == &account_id)
        {
            return Err(ManagerError::PreflightRejected {
                cause: "This account is signing in.".into(),
                next_step: "Cancel sign-in or wait for it to finish before removing the account."
                    .into(),
            });
        }
        if guard.store.get_account(&account_id)?.is_none() {
            return Err(ManagerError::NotFound {
                cause: format!("Account `{account_id}` does not exist."),
                next_step: "Check the Accounts list and try again.".to_string(),
            });
        }
        let mappings = guard.store.list_mappings()?;
        let bound_count = mappings
            .iter()
            .filter(|m| m.account_id == account_id)
            .count();
        if bound_count > 0 {
            let word = if bound_count == 1 {
                "1 mapping".to_string()
            } else {
                format!("{bound_count} mappings")
            };
            return Err(ManagerError::InvalidState {
                mapping_id: MappingId::new(account_id.as_str()),
                cause: format!("Account `{account_id}` still has {word} on this Mac."),
                next_step: format!("Remove its {word} first before removing the account."),
            });
        }
        guard.store.delete_account(&account_id)?;
        guard.drive_watches.remove(&account_id);
        guard.drive_feed_errors.remove(&account_id);
        guard.drive_poll_backoff.remove(&account_id);
        guard.folder_sizes.retain(|(id, _), _| id != &account_id);
        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;
        Ok(CommandAcceptance {
            outcome: CommandOutcome::AccountRemoved { account_id },
            snapshot,
        })
    }

    fn handle_pause(&self, mapping_id: MappingId) -> Result<CommandAcceptance, ManagerError> {
        let stopper =
            {
                let mut guard = self.inner.state.lock().unwrap();
                let mut mapping = guard.store.get_mapping(&mapping_id)?.ok_or_else(|| {
                    ManagerError::NotFound {
                        cause: format!("Mapping `{mapping_id}` does not exist."),
                        next_step: "Check the mapping ID with `status`.".to_string(),
                    }
                })?;

                let transition = apply_user_action(mapping.state, UserAction::Pause);
                mapping.state = transition.state;
                mapping.updated_at = self.inner.clock.now_rfc3339();

                guard.store.update_mapping_runtime(&mapping)?;
                cancel_mapping_jobs(&mut guard, &mapping_id);
                if let Some(schedule) = guard.schedules.get_mut(&mapping_id) {
                    schedule.hint = None;
                }
                if transition.effect == TransitionEffect::RequestGracefulStop
                    && let Some(active) = guard
                        .active_run
                        .as_mut()
                        .filter(|run| run.mapping_id == mapping_id)
                {
                    active.stop_requested = true;
                    active.stopper.as_ref().map(Arc::clone)
                } else {
                    None
                }
            };

        if let Some(stopper) = stopper
            && let Err(err) = stopper.request_stop()
        {
            eprintln!("Could not signal the active sync while pausing `{mapping_id}`: {err}");
        }
        let mut guard = self.inner.state.lock().unwrap();
        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;
        self.inner.idle_cv.notify_all();

        Ok(CommandAcceptance {
            outcome: CommandOutcome::Paused { mapping_id },
            snapshot,
        })
    }

    fn handle_resume(&self, mapping_id: MappingId) -> Result<CommandAcceptance, ManagerError> {
        let mut guard = self.inner.state.lock().unwrap();
        let mut mapping =
            guard
                .store
                .get_mapping(&mapping_id)?
                .ok_or_else(|| ManagerError::NotFound {
                    cause: format!("Mapping `{mapping_id}` does not exist."),
                    next_step: "Check the mapping ID with `status`.".to_string(),
                })?;

        let transition = apply_user_action(mapping.state, UserAction::Resume);
        mapping.state = transition.state;
        if transition.effect == TransitionEffect::ScheduleRun {
            mapping.state.execution = Execution::Idle;
        }
        mapping.updated_at = self.inner.clock.now_rfc3339();

        // Persist BEFORE acknowledging!
        guard.store.update_mapping_runtime(&mapping)?;
        if let Some(schedule) = guard.schedules.get_mut(&mapping.id) {
            schedule.hint = Some(self.inner.clock.now_utc());
        }
        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;

        Ok(CommandAcceptance {
            outcome: CommandOutcome::Resumed {
                mapping_id: mapping.id,
            },
            snapshot,
        })
    }

    fn handle_stop_run(
        &self,
        mapping_id: MappingId,
        force: bool,
    ) -> Result<CommandAcceptance, ManagerError> {
        // 1. Commit stopping state & mark stop_requested BEFORE publishing Finder status.
        let stopper =
            {
                let mut guard = self.inner.state.lock().unwrap();
                let mut mapping = guard.store.get_mapping(&mapping_id)?.ok_or_else(|| {
                    ManagerError::NotFound {
                        cause: format!("Mapping `{mapping_id}` does not exist."),
                        next_step: "Check the mapping ID with `status`.".to_string(),
                    }
                })?;

                let can_stop = match mapping.state.execution {
                    Execution::Running | Execution::Queued => true,
                    Execution::Stopping => force,
                    Execution::Idle | Execution::Interrupted => {
                        guard.preflight_mapping.as_ref() == Some(&mapping_id)
                    }
                };
                if !can_stop {
                    return Err(ManagerError::InvalidState {
                        mapping_id: mapping.id.clone(),
                        cause: format!(
                            "Mapping `{}` has no active or queued run to stop ({}).",
                            mapping.id,
                            plain_execution_label(mapping.state.execution)
                        ),
                        next_step: "Only queued or running sync jobs can be stopped.".to_string(),
                    });
                }

                let action = if force {
                    UserAction::ForceStop
                } else {
                    UserAction::StopRun
                };
                let transition = apply_user_action(mapping.state, action);
                mapping.state = transition.state;
                mapping.updated_at = self.inner.clock.now_rfc3339();
                guard.store.update_mapping_runtime(&mapping)?;
                cancel_mapping_jobs(&mut guard, &mapping.id);
                if mapping.state.execution == Execution::Idle
                    && let Some(schedule) = guard.schedules.get_mut(&mapping.id)
                {
                    schedule.finish(self.inner.clock.now_utc(), false, "");
                    schedule.hint = None;
                }

                if matches!(
                    transition.effect,
                    TransitionEffect::RequestGracefulStop | TransitionEffect::ForceTerminateChild
                ) && let Some(active) = guard
                    .active_run
                    .as_mut()
                    .filter(|run| run.mapping_id == mapping.id)
                {
                    active.stop_requested = true;
                    active.stopper.as_ref().map(Arc::clone)
                } else {
                    None
                }
            };

        // 2. Deliver stop signal BEFORE Finder publication (HIGH #9).
        if let Some(stopper) = stopper {
            if force {
                stopper.force_stop()?;
            } else {
                stopper.request_stop()?;
            }
        }

        // 3. Publish snapshot + non-fatal Finder write.
        let snapshot = {
            let mut guard = self.inner.state.lock().unwrap();
            let snap = publish_updated_snapshot(&self.inner, &mut guard)?;
            self.inner.idle_cv.notify_all();
            snap
        };

        Ok(CommandAcceptance {
            outcome: if force {
                CommandOutcome::ForceStopped { mapping_id }
            } else {
                CommandOutcome::StopRequested { mapping_id }
            },
            snapshot,
        })
    }

    fn handle_inspect_recovery(
        &self,
        mapping_id: MappingId,
    ) -> Result<CommandAcceptance, ManagerError> {
        let checked = read_mapping_check(&self.inner, &mapping_id, false)?;
        let guard = self.inner.state.lock().unwrap();
        let mapping = reload_checked_mapping(&guard, &checked.mapping)?;
        let raw_cases = guard.store.list_open_recovery_cases(&mapping.id)?;
        let recent_runs = guard.store.list_runs_for_mapping(&mapping.id)?;

        let mut open_cases = Vec::with_capacity(raw_cases.len());
        for case in raw_cases {
            let orphan_still_alive = case.orphan_pid.and_then(|pid| {
                let run_match = case
                    .run_id
                    .as_ref()
                    .and_then(|rid| recent_runs.iter().find(|r| &r.id == rid));
                probe_orphan_liveness(self.inner.process_inspector.as_ref(), pid, run_match)
            });
            open_cases.push(RecoveryCaseView {
                case,
                orphan_still_alive,
            });
        }

        let workdir_path = mapping
            .active_generation_id
            .as_ref()
            .and_then(|gid| guard.store.get_generation(gid).ok().flatten())
            .map(|g| g.workdir_path)
            .or_else(|| recent_runs.first().map(|r| r.workdir_path.clone()));

        let (workdir_files, has_lock_file) = workdir_path
            .as_deref()
            .map(inspect_workdir_readonly)
            .unwrap_or_default();

        let (identities_verified, identity_check_detail) = match checked.endpoints {
            Some(Ok(())) => (
                true,
                "Local and destination folders match setup.".to_owned(),
            ),
            Some(Err((_, err))) => (false, err.cause()),
            None => (
                false,
                "First sync has not established folder identities yet.".to_owned(),
            ),
        };

        let report = RecoveryReport {
            filter_migration_held: open_cases
                .iter()
                .any(|view| view.case.reason_kind == FILTER_MIGRATION_HOLD),
            mapping_id: mapping.id,
            state: mapping.state,
            open_cases,
            workdir_files,
            has_lock_file,
            recent_runs,
            identities_verified,
            identity_check_detail,
        };
        let snapshot = Arc::clone(&guard.latest_snapshot);

        Ok(CommandAcceptance {
            outcome: CommandOutcome::RecoveryInspected(Box::new(report)),
            snapshot,
        })
    }
}

impl Drop for SyncManager {
    fn drop(&mut self) {
        self.shutdown_internal();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BoundVolume {
    Present(MountedVolume),
    Missing,
    WrongDisk(String),
    Inaccessible(String),
    Moved(MountedVolume),
    Legacy,
}

impl BoundVolume {
    fn mounted(&self) -> Option<&MountedVolume> {
        match self {
            Self::Present(volume) | Self::Moved(volume) => Some(volume),
            Self::Missing | Self::WrongDisk(_) | Self::Inaccessible(_) | Self::Legacy => None,
        }
    }

    fn message(&self, binding: &LocalBinding) -> String {
        match self {
            Self::Present(volume) => volume.display_name.clone(),
            Self::Missing => format!("Waiting for {}", binding.volume_display_name()),
            Self::WrongDisk(name) => format!("A different disk named {name} is connected"),
            Self::Inaccessible(reason) => {
                format!("Can’t access {}: {reason}", binding.volume_display_name())
            }
            Self::Moved(volume) => format!(
                "{} is mounted at a new location. Review the local folder before syncing.",
                volume.display_name
            ),
            Self::Legacy => "Review the local folder to verify its disk identity.".to_owned(),
        }
    }

    fn check(
        &self,
        id: &MappingId,
        binding: &LocalBinding,
    ) -> Result<&MountedVolume, ManagerError> {
        match self {
            Self::Present(volume) => Ok(volume),
            _ => Err(ManagerError::InvalidState {
                mapping_id: id.clone(),
                cause: self.message(binding),
                next_step: match self {
                    Self::Moved(_) => "Reconnect the disk at its original mount or review setup.",
                    Self::Legacy => "Verify the drive and set up the mapping again.",
                    Self::Inaccessible(_) => "Check disk permissions and try again.",
                    _ => "Connect the disk selected during setup.",
                }
                .to_owned(),
            }),
        }
    }
}

fn observe_binding(probe: &dyn VolumeProbe, binding: &LocalBinding) -> BoundVolume {
    let expected = binding.volume.stable_id.as_str();
    // OS-assigned device numbers recorded by earlier versions cannot identify a disk.
    if expected == "unknown"
        || expected.starts_with("vol-")
        || expected.starts_with("dev-")
        || !binding.mount_path.is_absolute()
        || binding.relative_dir.as_os_str().is_empty()
        || binding
            .relative_dir
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return BoundVolume::Legacy;
    }
    let root = binding.resolved_path();
    // A deleted folder can have a still-mounted volume. Stop at the recorded mount
    // so a parent filesystem cannot masquerade as the missing disk.
    for path in root
        .ancestors()
        .take_while(|path| path.starts_with(&binding.mount_path))
    {
        match probe.probe(path) {
            Ok(volume) if volume.identity.stable_id == expected => {
                return if volume.binding_mount(&root) == binding.mount_path {
                    BoundVolume::Present(volume)
                } else {
                    BoundVolume::Moved(volume)
                };
            }
            Ok(volume) if volume.binding_mount(&root).starts_with(&binding.mount_path) => {
                return BoundVolume::WrongDisk(volume.display_name);
            }
            Ok(_) => break,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return BoundVolume::Inaccessible(err.to_string()),
        }
    }
    match probe.find(binding) {
        Ok(Some(volume)) if volume.binding_mount(&root) != binding.mount_path => {
            BoundVolume::Moved(volume)
        }
        Err(err) if err.kind() != io::ErrorKind::NotFound => {
            BoundVolume::Inaccessible(err.to_string())
        }
        _ => BoundVolume::Missing,
    }
}

struct MappingVolumeCheck {
    mapping: MappingRecord,
    observation: BoundVolume,
    paths_valid: Option<bool>,
    endpoints: Option<Result<(), EndpointCheckError>>,
}

fn active_generation(
    store: &SqliteStateStore,
    mapping: &MappingRecord,
) -> Result<Option<GenerationRecord>, ManagerError> {
    mapping
        .active_generation_id
        .as_ref()
        .map(|id| {
            store
                .get_generation(id)?
                .ok_or_else(|| ManagerError::Storage {
                    cause: format!("Active setup generation `{id}` is missing."),
                    next_step: "Open recovery details before syncing.".to_owned(),
                })
        })
        .transpose()
}

fn mapping_check_inputs(
    inner: &ManagerInner,
    verify_all: bool,
) -> Result<Vec<(MappingRecord, Option<GenerationRecord>)>, ManagerError> {
    let guard = inner.state.lock().unwrap();
    guard
        .store
        .list_mappings()?
        .into_iter()
        .map(|mapping| {
            let generation = if verify_all || mapping.state.readiness() != Readiness::Ready {
                active_generation(&guard.store, &mapping)?
            } else {
                None
            };
            Ok((mapping, generation))
        })
        .collect()
}

fn read_mapping_check(
    inner: &ManagerInner,
    id: &MappingId,
    defer_busy_drive: bool,
) -> Result<MappingVolumeCheck, ManagerError> {
    let (mapping, generation) = {
        let guard = inner.state.lock().unwrap();
        let mapping = lookup_mapping(&guard.store, id)?;
        let generation = active_generation(&guard.store, &mapping)?;
        (mapping, generation)
    };
    Ok(check_mapping_volume(
        inner,
        mapping,
        generation,
        true,
        defer_busy_drive,
    ))
}

fn lookup_mapping(store: &SqliteStateStore, id: &MappingId) -> Result<MappingRecord, ManagerError> {
    store
        .get_mapping(id)?
        .ok_or_else(|| ManagerError::NotFound {
            cause: format!("Mapping `{id}` does not exist."),
            next_step: "Check the mapping list and try again.".to_owned(),
        })
}

fn same_volume_inputs(previous: &MappingRecord, current: &MappingRecord) -> bool {
    previous.local_binding == current.local_binding
        && previous.account_id == current.account_id
        && previous.active_generation_id == current.active_generation_id
        && previous.remote_endpoint_kind == current.remote_endpoint_kind
        && previous.remote_endpoint_value == current.remote_endpoint_value
        && previous.local_recovery_root == current.local_recovery_root
        && previous.cloud_recovery_path == current.cloud_recovery_path
        && previous.collection == current.collection
}

fn reload_checked_mapping(
    guard: &SharedState,
    previous: &MappingRecord,
) -> Result<MappingRecord, ManagerError> {
    let mapping = lookup_mapping(&guard.store, &previous.id)?;
    if !same_volume_inputs(previous, &mapping) {
        return Err(ManagerError::InvalidState {
            mapping_id: previous.id.clone(),
            cause: "The mapping changed while checking its folders.".to_owned(),
            next_step: "Review the current mapping and try again.".to_owned(),
        });
    }
    Ok(mapping)
}

fn check_mapping_volume(
    inner: &ManagerInner,
    mapping: MappingRecord,
    generation: Option<GenerationRecord>,
    verify_all: bool,
    defer_busy_drive: bool,
) -> MappingVolumeCheck {
    let observation = observe_binding(inner.volume_probe.as_ref(), &mapping.local_binding);
    let endpoints = generation
        .as_ref()
        .filter(|_| verify_all)
        .map(|generation| {
            verify_endpoints_for_generation(inner, &mapping, generation, &observation)?;
            if mapping.remote_endpoint_kind == "drive_remote" {
                let control = ProcessControl::default();
                let drive = if defer_busy_drive {
                    let Some(lock) = inner
                        .accounts
                        .try_queued_account_lock(&mapping.account_id)
                        .map_err(drive_endpoint_error)?
                    else {
                        return Ok(());
                    };
                    inner
                        .accounts
                        .locked_drive_with_lock(&mapping.account_id, &control, lock)
                } else {
                    inner.accounts.locked_drive(&mapping.account_id, &control)
                }
                .map_err(drive_endpoint_error)?
                .with_command_timeouts(&control, DRIVE_COMMAND_TIMEOUT);
                verify_drive_generation(&drive, &mapping, generation)?;
            }
            Ok(())
        });
    let paths_valid = match &endpoints {
        Some(Err((Some(ObservedEvent::EndpointChanged), _))) => Some(false),
        Some(_) => Some(true),
        None => match generation.as_ref() {
            Some(generation) if matches!(observation, BoundVolume::Present(_)) => {
                Some(verify_generation_paths(&inner.state_dir, &mapping, generation).is_ok())
            }
            _ if mapping.active_generation_id.is_none() => Some(true),
            _ => None,
        },
    };
    MappingVolumeCheck {
        mapping,
        observation,
        paths_valid,
        endpoints,
    }
}

/// Applies a completed observation to the current durable state with the lock held.
fn apply_checked_volume(
    inner: &ManagerInner,
    guard: &mut SharedState,
    mapping: &mut MappingRecord,
    checked: &MappingVolumeCheck,
) -> Result<bool, ManagerError> {
    let observation = &checked.observation;
    let old_state = mapping.state;
    let mut stop = false;
    let next = match observation {
        BoundVolume::Present(_) => {
            let available = apply_event(old_state, ObservedEvent::VolumeAvailable).state;
            match checked.paths_valid {
                Some(false) if available != old_state => {
                    apply_event(available, ObservedEvent::EndpointChanged).state
                }
                Some(_) => available,
                None => old_state,
            }
        }
        BoundVolume::Legacy => apply_event(old_state, ObservedEvent::EndpointChanged).state,
        unavailable => {
            let lost = apply_event(old_state, ObservedEvent::VolumeLost);
            stop = lost.effect == TransitionEffect::RequestGracefulStop;
            if matches!(unavailable, BoundVolume::Moved(_)) {
                apply_event(lost.state, ObservedEvent::EndpointChanged).state
            } else {
                lost.state
            }
        }
    };
    let previous = guard.volumes.get(&mapping.id);
    let changed = previous.is_none_or(|previous| !same_volume_status(previous, observation));
    let is_present = matches!(observation, BoundVolume::Present(_));

    if next != old_state {
        mapping.state = next;
        mapping.updated_at = inner.clock.now_rfc3339();
        guard.store.update_mapping_runtime(mapping)?;
        if old_state.execution == Execution::Queued && next.execution == Execution::Idle {
            guard.job_queue.retain(|job| job.mapping_id != mapping.id);
            if let Some((id, attempt)) = &guard.active_init_attempt
                && id == &mapping.id
            {
                guard.preflight_control.cancel();
                guard.cancelled_init_attempts.insert(*attempt);
                guard.active_init_attempt = None;
            }
            inner.idle_cv.notify_all();
        }
    }

    if !is_present {
        cancel_unchanged_check(guard, &mapping.id);
        guard.skip_baselines.remove(&mapping.id);
        if let Some(schedule) = guard.schedules.get_mut(&mapping.id) {
            schedule.synced_local = None;
        }
        guard.cancel_filter_change(&mapping.id);
    }
    if !is_present
        && let Some(active) = guard.active_run.as_mut()
        && active.mapping_id == mapping.id
    {
        guard.preflight_control.cancel();
        active.volume_lost = true;
        if stop && !active.stop_requested {
            active.stop_requested = true;
            if let Some(stopper) = &active.stopper
                && let Err(err) = stopper.request_stop()
            {
                eprintln!("Failed to stop the sync for a disconnected disk: {err}");
            }
        }
    }

    if previous != Some(observation) {
        guard
            .volumes
            .insert(mapping.id.clone(), observation.clone());
    }
    if old_state.readiness() == Readiness::VolumeUnavailable
        && next.readiness() == Readiness::Ready
        && (mapping.last_run_outcome == Some(RunOutcome::Stopped)
            || mapping.schedule_interval_secs < DEFAULT_ACTIVE_SCHEDULE_INTERVAL.as_secs())
        && let Some(schedule) = guard.schedules.get_mut(&mapping.id)
    {
        schedule.hint = Some(inner.clock.now_utc());
    }
    Ok(changed || next != old_state)
}

fn restore_schedules(
    store: &SqliteStateStore,
    now: DateTime<Utc>,
) -> Result<Schedules, ManagerError> {
    let mut schedules = Schedules::new();
    let mut overdue = Vec::new();
    for mapping in store.list_mappings()? {
        let Some(generation) = mapping.active_generation_id else {
            continue;
        };
        if !mapping.scheduling_enabled {
            continue;
        }
        let recent = store.retry_runs(&generation)?;
        let engine_finished = mapping
            .last_run_completed_at
            .as_deref()
            .and_then(|time| time.parse::<DateTime<Utc>>().ok());
        let skipped = store
            .last_skipped_check_at(&mapping.id, &generation)?
            .and_then(|time| time.parse::<DateTime<Utc>>().ok());
        let recent_finished = recent
            .first()
            .and_then(|run| run.finished_at.as_deref())
            .and_then(|time| time.parse::<DateTime<Utc>>().ok());
        let finished = engine_finished
            .or(recent_finished)
            .max(skipped)
            .unwrap_or(now);
        let mut schedule = Schedule::new(generation, finished);
        schedule.quota_retry_at = recent.first().and_then(|run| run.retry_not_before);
        let streak = recent
            .iter()
            .take_while(|run| run.is_backoff_failure())
            .count();
        if let Some(run) = recent.first().filter(|_| streak > 0) {
            schedule.retry_count = (streak as u32).min(MAX_RETRY_COUNT);
            schedule.retry_at = Some(
                recent_finished.unwrap_or(finished)
                    + backoff(schedule.retry_count, run.id.as_str()),
            );
        }
        let due = schedule.next_check(mapping.schedule_interval_secs, 0);
        if due <= now
            && schedule.retry_deadline().is_none()
            && mapping.state.intent == Intent::Enabled
            && mapping.state.readiness() == Readiness::Ready
            && mapping.last_run_outcome != Some(RunOutcome::Stopped)
        {
            overdue.push((due, mapping.id.clone()));
        }
        schedules.insert(mapping.id, schedule);
    }
    overdue.sort_unstable();
    let spacing = (CHECK_STAGGER_SECONDS / (overdue.len() as i64).max(1)).min(120);
    for (rank, (_, id)) in overdue.into_iter().enumerate() {
        schedules.get_mut(&id).unwrap().overdue_at_open =
            Some(now + TimeDelta::seconds(rank as i64 * spacing));
    }
    Ok(schedules)
}

fn mark_environment_changed(inner: &ManagerInner, guard: &mut SharedState) {
    guard.skip_baselines.clear();
    for schedule in guard.schedules.values_mut() {
        schedule.synced_local = None;
    }
    guard.change_environment = guard.change_environment.wrapping_add(1);
    let now = inner.clock.now_utc();
    for watch in guard.drive_watches.values_mut() {
        watch.recheck(now);
    }
    cancel_live_poll(guard);
    match guard.store.list_mappings() {
        Ok(mappings) => {
            for mapping in mappings {
                if mapping.last_run_outcome != Some(RunOutcome::Stopped)
                    && mapping.schedule_interval_secs < DEFAULT_ACTIVE_SCHEDULE_INTERVAL.as_secs()
                    && let Some(schedule) = guard.schedules.get_mut(&mapping.id)
                {
                    schedule.hint = Some(now);
                }
            }
        }
        Err(error) => eprintln!("Could not schedule checks after an environment change: {error}"),
    }
}

fn require_current_engine(
    inner: &ManagerInner,
    guard: &mut SharedState,
) -> Result<(), ManagerError> {
    if !guard.restart_required && inner.launcher.engine_changed() {
        guard.restart_required = true;
        publish_updated_snapshot(inner, guard)?;
    }
    if guard.restart_required {
        return Err(ManagerError::Engine {
            cause: ENGINE_CHECK_DETAIL.into(),
            next_step: "Restart FolderSync to finish the update.".into(),
        });
    }
    Ok(())
}

fn cancel_queued_job(
    inner: &ManagerInner,
    guard: &mut SharedState,
    mapping_id: &MappingId,
) -> Result<(), ManagerError> {
    if let Some(mut mapping) = guard.store.get_mapping(mapping_id)?
        && mapping.state.execution == Execution::Queued
    {
        mapping.state.execution = Execution::Idle;
        mapping.updated_at = inner.clock.now_rfc3339();
        guard.store.update_mapping_runtime(&mapping)?;
    }
    publish_updated_snapshot(inner, guard)?;
    Ok(())
}

fn update_live_environment(
    guard: &mut SharedState,
    now: DateTime<Utc>,
    online: bool,
    network_changed: bool,
    slept: TimeDelta,
) -> bool {
    let was_online = guard.live_online;
    guard.live_online = online;
    for watch in guard.drive_watches.values_mut() {
        watch.expire_bearer(now);
    }
    if !online {
        guard.offline_since.get_or_insert(now);
        if was_online {
            cancel_live_poll(guard);
            if let Some((_, control)) = &guard.active_unchanged_check {
                control.cancel();
            }
        }
        return was_online;
    }
    let paused_for = guard
        .offline_since
        .take()
        .map_or(slept, |at| (now - at).max(slept));
    if paused_for > TimeDelta::zero() {
        for schedule in guard.schedules.values_mut() {
            if let Some(pending) = schedule.pending.as_mut() {
                pending.suspend_for(paused_for);
            }
        }
    }
    if !was_online || network_changed || slept > TimeDelta::zero() {
        guard.change_environment = guard.change_environment.wrapping_add(1);
        for watch in guard.drive_watches.values_mut() {
            watch.recheck(now);
        }
        return true;
    }
    false
}

fn scheduling_loop(inner: &ManagerInner, mut watcher: Box<dyn LocalChangeWatcher>) {
    let mut last_tick = inner.clock.now_utc();
    let mut previous_addresses = None;
    let mut previous_sleep = suspended_time();
    loop {
        let changed = watcher.take_changed_roots();
        let now = inner.clock.now_utc();
        let addresses = network_addresses().ok();
        let online = addresses
            .as_ref()
            .or(previous_addresses.as_ref())
            .is_some_and(|addresses| !addresses.is_empty());
        let network_changed = match (&previous_addresses, &addresses) {
            (Some(old), Some(current)) => old != current,
            _ => false,
        };
        if addresses.is_some() {
            previous_addresses = addresses;
        }
        let suspended = suspended_time();
        let sleep_delta = suspended.saturating_sub(previous_sleep);
        previous_sleep = suspended;
        let slept = if sleep_delta >= Duration::from_millis(500) {
            TimeDelta::from_std(sleep_delta).unwrap_or_default()
        } else {
            TimeDelta::zero()
        };
        let (candidates, environment_changed) = {
            let mut guard = inner.state.lock().unwrap();
            if guard.shutdown || guard.restart_required {
                break;
            }
            if now < last_tick {
                let shift = now - last_tick;
                mark_environment_changed(inner, &mut guard);
                for schedule in guard.schedules.values_mut() {
                    schedule.last_finished += shift;
                    schedule.overdue_at_open = schedule.overdue_at_open.map(|at| at + shift);
                    schedule.retry_at = schedule.retry_at.map(|at| at + shift);
                    schedule.hint = schedule.hint.map(|at| at + shift);
                    if let Some(pending) = schedule.pending.as_mut() {
                        pending.suspend_for(shift);
                    }
                }
            }
            let changed = update_live_environment(&mut guard, now, online, network_changed, slept);
            let candidates = local_watch_candidates(&guard).unwrap_or_else(|error| {
                eprintln!("Could not read local watch mappings: {error}");
                Vec::new()
            });
            (candidates, changed)
        };
        last_tick = now;
        let samples = candidates
            .into_iter()
            .map(|(mapping, volume)| {
                let point = inner
                    .local_journal
                    .live_checkpoint(&mapping.local_binding.resolved_path(), &volume);
                (mapping, point)
            })
            .collect::<Vec<_>>();
        let (roots, poll) = {
            let mut guard = inner.state.lock().unwrap();
            if guard.shutdown || guard.restart_required {
                break;
            }
            let result = (|| {
                let mut publish = environment_changed;
                for (mapping, point) in samples {
                    publish |= record_local_watch(&mut guard, mapping, point, now)?;
                }
                let roots = schedule_tick(inner, &mut guard, &changed)?;
                if publish {
                    publish_updated_snapshot(inner, &mut guard)?;
                }
                let poll = change_detection::next_account_poll(inner, &mut guard)?;
                Ok::<_, ManagerError>((roots, poll))
            })();
            match result {
                Ok((roots, poll)) => {
                    let poll = poll.map(|account| {
                        let control =
                            ProcessControl::with_timeout(change_detection::UNCHANGED_CHECK_TIMEOUT);
                        guard.active_live_poll = Some(control.clone());
                        (account, control)
                    });
                    (roots, poll)
                }
                Err(error) => {
                    eprintln!("Automatic scheduling failed: {error}");
                    (BTreeSet::new(), None)
                }
            }
        };
        watcher.set_roots(&roots);
        if let Some((account, control)) = poll {
            let result = change_detection::watch_account(inner, &account, &control);
            let mut guard = inner.state.lock().unwrap();
            guard.active_live_poll = None;
            inner.worker_cv.notify_all();
            match result {
                Ok(true) => {
                    if let Err(error) = publish_updated_snapshot(inner, &mut guard) {
                        eprintln!("Could not publish Drive check: {error}");
                    }
                }
                Ok(false) => (),
                Err(error) => eprintln!("Could not record Drive check: {error}"),
            }
        }
        let guard = inner.state.lock().unwrap();
        if guard.shutdown || guard.restart_required {
            break;
        }
        drop(
            inner
                .worker_cv
                .wait_timeout_while(guard, SCHEDULE_TICK, |state| !state.shutdown)
                .unwrap(),
        );
    }
}

fn local_watch_candidates(
    guard: &SharedState,
) -> Result<Vec<(MappingRecord, MountedVolume)>, ManagerError> {
    if !guard.live_online || guard.scheduling_paused {
        return Ok(Vec::new());
    }
    Ok(guard
        .store
        .list_mappings()?
        .into_iter()
        .filter_map(|mapping| {
            if !change_detection::watch_candidate(guard, &mapping)
                || mapping.state.execution != Execution::Idle
                || mapping.state.intent != Intent::Enabled
                || mapping.state.readiness() != Readiness::Ready
                || guard
                    .drive_watches
                    .get(&mapping.account_id)
                    .is_some_and(|watch| watch.unsupported)
            {
                return None;
            }
            let volume = guard.volumes.get(&mapping.id)?.mounted()?.clone();
            Some((mapping, volume))
        })
        .collect())
}

fn record_local_watch(
    guard: &mut SharedState,
    observed: MappingRecord,
    point: Option<LocalCheckpoint>,
    now: DateTime<Utc>,
) -> Result<bool, ManagerError> {
    let Some(mapping) = guard.store.get_mapping(&observed.id)? else {
        return Ok(false);
    };
    if guard.scheduling_paused
        || !change_detection::watch_candidate(guard, &mapping)
        || mapping.local_binding != observed.local_binding
        || mapping.active_generation_id != observed.active_generation_id
        || mapping.last_run_id != observed.last_run_id
        || mapping.state.execution != Execution::Idle
        || mapping.state.intent != Intent::Enabled
        || mapping.state.readiness() != Readiness::Ready
    {
        return Ok(false);
    }
    let Some(generation) = mapping.active_generation_id else {
        return Ok(false);
    };
    let schedule = guard
        .schedules
        .entry(mapping.id)
        .or_insert_with(|| Schedule::new(generation.clone(), now));
    if schedule.generation != generation {
        *schedule = Schedule::new(generation, now);
    }
    let changed = schedule.local.as_ref().is_some_and(|prior| {
        point
            .as_ref()
            .map_or(schedule.local_checked_at.is_some(), |point| {
                !prior.same_tree(point)
            })
    });
    if changed {
        schedule.notice(now, ChangeCause::Local);
    }
    let sampled = if point.is_none() {
        schedule.local_checked_at.take().is_some()
    } else if changed
        || schedule
            .local_checked_at
            .is_none_or(|at| now < at || now - at >= TimeDelta::seconds(30))
    {
        schedule.local_checked_at = Some(now);
        true
    } else {
        false
    };
    if point.is_some() {
        schedule.local = point;
    }
    Ok(changed || sampled)
}

fn prioritize_overdue_checks(
    queue: &mut VecDeque<QueuedJob>,
    baselines: &BTreeMap<MappingId, change_detection::SkipBaseline>,
    now: DateTime<Utc>,
) -> bool {
    let overdue = |job: &QueuedJob| {
        if job.is_follow_up {
            return true;
        }
        if let QueuedJobKind::Prepared {
            generation_id,
            mode: RunMode::Normal,
            first_sync: None,
        } = &job.kind
        {
            baselines.get(&job.mapping_id).is_some_and(|baseline| {
                &baseline.generation_id == generation_id && baseline.full_due(now)
            })
        } else {
            false
        }
    };
    let mut seen_regular = false;
    let needs_reorder = queue.iter().filter(|job| job.automatic).any(|job| {
        if overdue(job) {
            seen_regular
        } else {
            seen_regular = true;
            false
        }
    });
    if needs_reorder {
        let mut ranked = queue
            .iter()
            .filter(|job| job.automatic)
            .cloned()
            .collect::<Vec<_>>();
        ranked.sort_by_key(|job| !overdue(job));
        for (slot, job) in queue.iter_mut().filter(|job| job.automatic).zip(ranked) {
            *slot = job;
        }
    }
    needs_reorder
}

fn check_offsets(mappings: &[MappingRecord]) -> BTreeMap<MappingId, i64> {
    // list_mappings orders by creation time and ID, including after restart.
    let enabled: Vec<_> = mappings
        .iter()
        .filter(|mapping| {
            mapping.scheduling_enabled
                && mapping.state.intent == Intent::Enabled
                && mapping.active_generation_id.is_some()
                && mapping.schedule_interval_secs == DEFAULT_ACTIVE_SCHEDULE_INTERVAL.as_secs()
        })
        .collect();
    let count = enabled.len() as i64;
    enabled
        .into_iter()
        .enumerate()
        .map(|(rank, mapping)| {
            (
                mapping.id.clone(),
                rank as i64 * CHECK_STAGGER_SECONDS / count,
            )
        })
        .collect()
}

fn next_scheduled_check(
    guard: &SharedState,
    mapping: &MappingRecord,
    schedule: &Schedule,
    now: DateTime<Utc>,
    has_recovery: bool,
    offset_secs: i64,
) -> Result<(DateTime<Utc>, Option<&'static str>), ManagerError> {
    let stopped = mapping.last_run_outcome == Some(RunOutcome::Stopped);
    let reason = if stopped {
        None
    } else {
        change_detection::fallback_reason(guard, mapping, now, has_recovery)?
    };
    let offset = if stopped { 0 } else { offset_secs };
    let next = schedule.next_check(mapping.schedule_interval_secs, offset);
    let next = if mapping.remote_endpoint_kind != "drive_remote"
        && !stopped
        && !has_recovery
        && schedule.retry_deadline().is_none()
        && let Some(pending) = &schedule.pending
    {
        schedule
            .hint_deadline()
            .map_or(schedule.local_hint_deadline(pending), |hint| {
                hint.min(schedule.local_hint_deadline(pending))
            })
    } else {
        next
    };
    let due = if !stopped
        && schedule.retry_deadline().is_none()
        && mapping.schedule_interval_secs < DEFAULT_ACTIVE_SCHEDULE_INTERVAL.as_secs()
        && let Some(baseline) = guard.skip_baselines.get(&mapping.id)
    {
        next.min(baseline.finished_at + change_detection::FULL_CHECK_INTERVAL)
    } else {
        next
    };
    Ok((due, reason))
}

fn schedule_tick(
    inner: &ManagerInner,
    guard: &mut SharedState,
    changed: &BTreeSet<PathBuf>,
) -> Result<BTreeSet<PathBuf>, ManagerError> {
    let now = inner.clock.now_utc();
    change_detection::note_sync_delayed_poll(guard, now)?;
    let mut roots = BTreeSet::new();
    let mut queued = false;
    let mut watch_changed = false;
    let mappings = guard.store.list_mappings()?;
    let slots = check_offsets(&mappings);
    let mut orphan = None;
    for mut mapping in mappings {
        let drive_mapping = mapping.remote_endpoint_kind == "drive_remote";
        if mapping.state.intent != Intent::Enabled
            || guard.filter_change_running(&mapping.id)
            || filter_change::hold(&guard.store, &mapping.id)?.is_some()
            || guard.storage_blocked_mappings.contains(&mapping.id)
        {
            continue;
        }
        let stopped = mapping.last_run_outcome == Some(RunOutcome::Stopped);
        let (kind, cause) = if mapping.state.readiness() == Readiness::Ready
            && mapping.scheduling_enabled
            && let Some(generation) = mapping.active_generation_id.clone()
        {
            let root = mapping.local_binding.resolved_path();
            let watch = guard
                .drive_watches
                .get(&mapping.account_id)
                // Keep recording changes, but admit a stopped mapping only on
                // its schedule or an explicit Resume or disk reconnect hint.
                .filter(|_| !stopped && change_detection::watch_candidate(guard, &mapping));
            let has_recovery = !guard
                .store
                .list_open_recovery_cases(&mapping.id)?
                .is_empty();
            let live_supported = watch.is_some_and(|watch| watch.is_watching(now)) && !has_recovery;
            let hint = !drive_mapping && changed.contains(&root);
            if !drive_mapping {
                roots.insert(root);
            }
            let schedule = guard
                .schedules
                .entry(mapping.id.clone())
                .or_insert_with(|| Schedule::new(generation.clone(), now));
            if schedule.generation != generation {
                *schedule = Schedule::new(generation.clone(), now);
            }
            if hint && !stopped {
                schedule.notice(now, ChangeCause::Local);
            }
            let schedule = &guard.schedules[&mapping.id];
            let (check_at, fallback_reason) = next_scheduled_check(
                guard,
                &mapping,
                schedule,
                now,
                has_recovery,
                slots.get(&mapping.id).copied().unwrap_or_default(),
            )?;
            watch_changed |= guard.latest_snapshot.mappings.iter().any(|view| {
                view.id == mapping.id
                    && view.execution == Execution::Idle
                    && mapping.state.execution == Execution::Idle
                    && !guard.scheduling_paused
                    && view.change_watch_unavailable_reason.as_deref() != fallback_reason
            });
            let account_poll_first = watch.is_some_and(|watch| {
                watch.resume_poll_due(now)
                    || (fallback_reason.is_none() && watch.renewal_pending(now))
            });
            let debounce = schedule.pending.as_ref().filter(|pending| {
                !stopped
                    && !has_recovery
                    && schedule.retry_deadline().is_none()
                    && (pending.cause == ChangeCause::Local || live_supported)
            });
            let explicit_hint_due = schedule.retry_deadline().is_none()
                && schedule.hint_deadline().is_some_and(|due| now >= due);
            let interval_due =
                (debounce.is_none() || (!drive_mapping && explicit_hint_due)) && now >= check_at;
            // Stop refilling the queue while an account check is due so the
            // poll can run as soon as the current work drains. A folder can
            // still run a due safety check while local watch coverage is missing.
            let fallback_waits_for_poll = interval_due
                && !stopped
                && !has_recovery
                && fallback_reason.is_some()
                && schedule.synced_local.is_some()
                && schedule.retry_deadline().is_none()
                && change_detection::poll_before_fallback(guard, &mapping, now)?;
            let full_check_due = !stopped
                && now >= check_at
                && schedule.retry_deadline().is_none()
                && mapping.schedule_interval_secs < DEFAULT_ACTIVE_SCHEDULE_INTERVAL.as_secs()
                && guard
                    .skip_baselines
                    .get(&mapping.id)
                    .is_some_and(|baseline| baseline.full_due(now));
            let fallback_due = interval_due && !account_poll_first && !fallback_waits_for_poll;
            let cause = debounce
                .filter(|pending| {
                    let due = if drive_mapping {
                        pending.due_at()
                    } else {
                        schedule.local_hint_deadline(pending)
                    };
                    now >= due
                })
                .map(|pending| pending.cause);
            if !(full_check_due || cause.is_some() || fallback_due) {
                continue;
            }
            (
                filter_change::resume_archive_kind(&inner.state_dir, &mapping.id)?.unwrap_or(
                    QueuedJobKind::Prepared {
                        generation_id: generation,
                        mode: RunMode::Normal,
                        first_sync: None,
                    },
                ),
                cause,
            )
        } else if mapping.state.readiness() == Readiness::NeedsInitialization
            && !guard.scheduling_paused
            && mapping.state.execution == Execution::Idle
            && matches!(
                mapping.last_run_outcome,
                Some(RunOutcome::Stopped | RunOutcome::RetryableFailure)
            )
        {
            let latest = guard.store.get_latest_run_for_mapping(&mapping.id)?;
            let cases = guard.store.list_open_recovery_cases(&mapping.id)?;
            let Some(run) = stopped_first_sync(&mapping, latest.as_ref(), &cases) else {
                continue;
            };
            if !cases.is_empty()
                || first_sync_retry_at(&guard.store, run)?
                    .or_else(|| {
                        stopped
                            .then(|| first_sync_next_poll(&mapping, run))
                            .flatten()
                    })
                    .is_none_or(|due| due > now)
            {
                continue;
            }
            let direction = first_sync_direction(run).expect("stopped first sync has a direction");
            match resume_generation(&guard.store, &mapping, run, direction) {
                Ok(_) => {}
                Err(ManagerError::InvalidState { .. }) => continue,
                Err(err) => return Err(err),
            }
            (
                QueuedJobKind::Prepared {
                    generation_id: run.generation_id.clone(),
                    mode: RunMode::Initialize(direction),
                    first_sync: Some(FirstSyncRequest::Resume(Box::new(run.clone()))),
                },
                None,
            )
        } else {
            continue;
        };
        if guard.scheduling_paused
            || (drive_mapping && !guard.live_online)
            || mapping.state.execution != Execution::Idle
        {
            continue;
        }
        if orphan.is_none() {
            orphan = Some(
                find_blocking_global_orphan(&guard.store, inner.process_inspector.as_ref())?
                    .is_some(),
            );
        }
        if orphan == Some(true) {
            continue;
        }
        require_current_engine(inner, guard)?;
        mapping.state.execution = Execution::Queued;
        mapping.updated_at = inner.clock.now_rfc3339();
        guard.store.update_mapping_runtime(&mapping)?;
        guard.job_queue.push_back(QueuedJob {
            ticket: Uuid::new_v4(),
            automatic: true,
            is_follow_up: false,
            change_cause: cause,
            mapping_id: mapping.id,
            kind,
        });
        queued = true;
        // Wake the worker even if persisting a later mapping in this tick fails.
        inner.worker_cv.notify_all();
    }
    let reprioritized = prioritize_overdue_checks(&mut guard.job_queue, &guard.skip_baselines, now);
    if queued || reprioritized || watch_changed {
        publish_updated_snapshot(inner, guard)?;
    }
    Ok(roots)
}

fn same_volume_status(a: &BoundVolume, b: &BoundVolume) -> bool {
    match (a, b) {
        (BoundVolume::Present(a), BoundVolume::Present(b))
        | (BoundVolume::Moved(a), BoundVolume::Moved(b)) => {
            a.identity == b.identity
                && a.mount_path == b.mount_path
                && a.display_name == b.display_name
                && a.filesystem == b.filesystem
        }
        _ => a == b,
    }
}

fn refresh_volumes(inner: &ManagerInner) -> Result<(), ManagerError> {
    let mut changed = false;
    for (mapping, generation) in mapping_check_inputs(inner, false)? {
        let checked = check_mapping_volume(inner, mapping, generation, false, false);
        let mut guard = inner.state.lock().unwrap();
        if guard.shutdown {
            return Ok(());
        }
        let Some(mut mapping) = guard.store.get_mapping(&checked.mapping.id)? else {
            continue;
        };
        if same_volume_inputs(&checked.mapping, &mapping) {
            changed |= apply_checked_volume(inner, &mut guard, &mut mapping, &checked)?;
        }
    }
    let mut guard = inner.state.lock().unwrap();
    let now = inner.clock.now_utc();
    if changed {
        publish_updated_snapshot(inner, &mut guard)?;
    } else if now - guard.last_space_snapshot >= TimeDelta::seconds(30)
        && guard.latest_snapshot.mappings.iter().any(|mapping| {
            mapping.volume_space
                != guard
                    .volumes
                    .get(&mapping.id)
                    .and_then(BoundVolume::mounted)
                    .map(|volume| volume.space)
        })
    {
        publish_snapshot(inner, &mut guard, false)?;
    }
    Ok(())
}

fn volume_watch_loop(inner: &ManagerInner) {
    loop {
        let guard = inner.state.lock().unwrap();
        let guard = inner
            .worker_cv
            .wait_timeout_while(guard, VOLUME_POLL_INTERVAL, |state| !state.shutdown)
            .unwrap()
            .0;
        if guard.shutdown {
            break;
        }
        drop(guard);
        if let Err(err) = refresh_volumes(inner) {
            eprintln!("Failed to refresh disk status: {err}");
        }
    }
}

fn record_preflight_check_failure(
    inner: &ManagerInner,
    guard: &mut SharedState,
    mapping: &mut MappingRecord,
    event: Option<ObservedEvent>,
    err: &ManagerError,
) -> Result<(), ManagerError> {
    if let Some(event) = event {
        mapping.state = apply_event(mapping.state, event).state;
    }
    let now = inner.clock.now_rfc3339();
    mapping.updated_at = now.clone();
    mapping.last_run_summary_text = Some(err.cause());
    guard.store.update_mapping_runtime(mapping)?;
    inner
        .event_bus
        .publish_event(ManagerEvent::PreflightFailed {
            mapping_id: mapping.id.clone(),
            cause: err.cause(),
            next_step: err.next_step(),
            timestamp: now,
        });
    Ok(())
}

type EndpointCheckError = (Option<ObservedEvent>, Box<ManagerError>);

fn drive_endpoint_error(error: AccountError) -> EndpointCheckError {
    let event = match &error {
        AccountError::AuthenticationRequired { .. } => Some(ObservedEvent::AuthenticationFailed),
        AccountError::FolderNotFound { .. }
        | AccountError::FolderIdMismatch { .. }
        | AccountError::AmbiguousDuplicate { .. } => Some(ObservedEvent::EndpointChanged),
        AccountError::Manager(error)
            if matches!(error.as_ref(), ManagerError::AccessMarkerConflict { .. }) =>
        {
            Some(ObservedEvent::EndpointChanged)
        }
        _ => None,
    };
    let error = match error {
        AccountError::Engine { cause, next_step } => ManagerError::Engine { cause, next_step },
        other => drive_error(other),
    };
    (event, Box::new(error))
}

fn verify_drive_generation_configuration(
    drive: &LockedDrive<'_>,
    mapping: &MappingRecord,
    generation: &GenerationRecord,
) -> Result<(), EndpointCheckError> {
    let endpoint_changed = |error| (Some(ObservedEvent::EndpointChanged), Box::new(error));
    drive_mapping_configuration_matches(drive, mapping, &generation.config.remote_root_folder_id)
        .map_err(endpoint_changed)?;
    if generation.config.path2 != mapping.remote_endpoint_value
        || generation.config.selected_folder_id != mapping.collection.folder_id
    {
        return Err(endpoint_changed(ManagerError::PreflightRejected {
            cause: "The cloud folder does not match the saved sync generation.".into(),
            next_step: "Review the Drive collection selected for this mapping.".into(),
        }));
    }
    Ok(())
}

fn verify_drive_generation(
    drive: &LockedDrive<'_>,
    mapping: &MappingRecord,
    generation: &GenerationRecord,
) -> Result<(), EndpointCheckError> {
    verify_drive_generation_configuration(drive, mapping, generation)?;
    drive_recovery_directory(drive, mapping, false, &|| false).map_err(drive_endpoint_error)?;
    drive
        .verify_collection(&mapping.collection)
        .map_err(drive_endpoint_error)?;
    verify_drive_marker_with_runner(drive, &mapping.collection, &drive.runner)
        .map_err(drive_endpoint_error)?;
    Ok(())
}

fn verify_endpoints_for_generation(
    inner: &ManagerInner,
    mapping: &MappingRecord,
    generation: &GenerationRecord,
    observation: &BoundVolume,
) -> Result<(), EndpointCheckError> {
    let volume = observation
        .check(&mapping.id, &mapping.local_binding)
        .map_err(|err| {
            let event = match observation {
                BoundVolume::Moved(_) | BoundVolume::Legacy => ObservedEvent::EndpointChanged,
                _ => ObservedEvent::VolumeLost,
            };
            (Some(event), Box::new(err))
        })?;
    verify_generation_paths(&inner.state_dir, mapping, generation)
        .map_err(|err| (Some(ObservedEvent::EndpointChanged), Box::new(err)))?;
    require_free_space(&volume.display_name, volume.space.free_bytes)
        .and_then(|()| writable_directory_space(&generation.config.path1))
        .and_then(|_| {
            verify_recovery_root(inner.volume_probe.as_ref(), &mapping.local_recovery_root)
        })
        .and_then(|()| {
            if mapping.remote_endpoint_kind == "local_dir" {
                writable_directory_space(Path::new(&generation.config.path2))?;
                verify_recovery_root(
                    inner.volume_probe.as_ref(),
                    Path::new(&mapping.cloud_recovery_path),
                )?;
            }
            Ok(())
        })
        .map_err(|err| (None, Box::new(err)))
}

fn verify_generation_paths(
    state_dir: &Path,
    mapping: &MappingRecord,
    generation: &GenerationRecord,
) -> Result<(), ManagerError> {
    if mapping.local_binding != generation.config.local_binding {
        return Err(ManagerError::PreflightRejected {
            cause: "The disk binding does not match the saved sync setup.".to_owned(),
            next_step: "Review the local folder selected for this mapping.".to_owned(),
        });
    }
    let local_root = mapping.local_binding.resolved_path();
    verify_marked_root(&local_root, &generation.config.path1, &mapping.collection)?;
    verify_binding_marker(state_dir, generation)?;
    let remote = RemoteEndpoint::from_db_cols(
        &mapping.remote_endpoint_kind,
        &mapping.remote_endpoint_value,
    )?;
    if let RemoteEndpoint::LocalDir(remote_root) = remote {
        verify_marked_root(
            &remote_root,
            Path::new(&generation.config.path2),
            &mapping.collection,
        )?;
    }
    Ok(())
}

fn verify_marked_root(
    root: &Path,
    expected: &Path,
    collection: &CloudCollection,
) -> Result<(), ManagerError> {
    let valid = fs::symlink_metadata(root).is_ok_and(|meta| meta.is_dir())
        && fs::canonicalize(root).is_ok_and(|path| path == expected);
    if !valid {
        return Err(ManagerError::PreflightRejected {
            cause: format!(
                "Folder `{}` is missing or has changed since setup.",
                root.display()
            ),
            next_step: "Review the folder selected for this mapping.".to_owned(),
        });
    }
    verify_endpoint_access_marker(expected, collection)
}

fn writable_directory_space(path: &Path) -> Result<DiskSpaceInfo, ManagerError> {
    let is_directory = fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
        && fs::canonicalize(path).is_ok_and(|canonical| canonical == path);
    if is_directory && let Ok((space, true)) = space_and_writability(path) {
        return Ok(space);
    }
    Err(ManagerError::PreflightRejected {
        cause: format!(
            "Folder `{}` is unavailable or cannot be written to.",
            path.display()
        ),
        next_step: "Confirm the folder is mounted, accessible, and writable.".to_owned(),
    })
}

fn verify_recovery_root(probe: &dyn VolumeProbe, path: &Path) -> Result<(), ManagerError> {
    writable_directory_space(path).map_err(|err| ManagerError::PreflightRejected {
        cause: format!("Recovery destination is unavailable. {}", err.cause()),
        next_step: err.next_step(),
    })?;
    let space = detect_directory_volume_with(probe, path, "recovery destination")?.space;
    require_free_space(
        &format!("the recovery destination at `{}`", path.display()),
        space.free_bytes,
    )
}

fn ensure_local_recovery_root(
    probe: &dyn VolumeProbe,
    path: &Path,
    selected_volume: Option<&MountedVolume>,
) -> Result<(), ManagerError> {
    let changed_volume = || ManagerError::PreflightRejected {
        cause: "The recovery drive changed while FolderSync checked it.".to_owned(),
        next_step: "Reconnect the recovery drive and try again.".to_owned(),
    };
    let existing = validate_recovery_root_dir_candidate("local recovery folder", path)?;
    writable_directory_space(existing)?;
    let volume = detect_recovery_volume_with(probe, path)?;
    if selected_volume.is_some_and(|selected| selected.identity != volume.identity) {
        return Err(changed_volume());
    }
    require_free_space(&volume.display_name, volume.space.free_bytes)?;
    if existing == path {
        return Ok(());
    }

    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|err| ManagerError::Io {
            cause: format!(
                "Could not create local recovery folder `{}`: {err}.",
                path.display()
            ),
            next_step: "Choose a folder under a writable directory on a connected drive."
                .to_owned(),
        })?;
    writable_directory_space(path)?;
    let confirmed = detect_recovery_volume_with(probe, path)?;
    if confirmed.identity != volume.identity {
        return Err(changed_volume());
    }
    require_free_space(&confirmed.display_name, confirmed.space.free_bytes)
}

fn require_free_space(label: &str, free_bytes: u64) -> Result<(), ManagerError> {
    if free_bytes >= MIN_FREE_BYTES {
        return Ok(());
    }
    Err(ManagerError::PreflightRejected {
        cause: format!("FolderSync requires at least 100 MiB free on {label}."),
        next_step: "Free up disk space and try again.".to_owned(),
    })
}

fn binding_marker_path(state_dir: &Path, generation: &GenerationRecord) -> PathBuf {
    state_dir
        .join("mappings")
        .join(generation.mapping_id.as_str())
        .join(format!("generation-{}", generation.generation_number))
        .join("volume-binding")
}

fn binding_marker_contents(generation: &GenerationRecord) -> String {
    format!(
        "{}\n{}\n",
        generation.id,
        generation.config.fingerprint().to_hex()
    )
}

fn write_binding_marker(
    state_dir: &Path,
    generation: &GenerationRecord,
) -> Result<(), ManagerError> {
    let path = binding_marker_path(state_dir, generation);
    let path = reject_symlinks_under_root("volume binding marker", state_dir, &path)?;
    let write = || -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        file.write_all(binding_marker_contents(generation).as_bytes())?;
        file.sync_all()
    };
    match write() {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            verify_binding_marker(state_dir, generation)
        }
        Err(err) => Err(ManagerError::Io {
            cause: format!("Could not create the disk binding marker: {err}."),
            next_step: "Check FolderSync's local state directory before retrying setup.".to_owned(),
        }),
    }
}

fn verify_binding_marker(
    state_dir: &Path,
    generation: &GenerationRecord,
) -> Result<(), ManagerError> {
    let path = binding_marker_path(state_dir, generation);
    let path = reject_symlinks_under_root("volume binding marker", state_dir, &path)?;
    let expected = binding_marker_contents(generation);
    if fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file())
        && let Ok(file) = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
    {
        let mut contents = Vec::new();
        if file
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut contents)
            .is_ok()
            && contents == expected.as_bytes()
        {
            return Ok(());
        }
    }
    Err(ManagerError::PreflightRejected {
        cause: "The saved disk binding marker is missing or has changed.".to_owned(),
        next_step: "Review the mapping's saved disk and setup before syncing.".to_owned(),
    })
}

/// Probes whether a recorded orphan PID is still the exact same process:
/// - `Some(true)`: positively matches PID + start time + executable
/// - `Some(false)`: positively exited (`NotFound`) or PID reused (start time or conclusively different exe)
/// - `None`: inconclusive (permission denied, missing metadata, `(deleted)` exe, or canonicalization failure)
fn probe_orphan_liveness(
    inspector: &dyn ProcessInspector,
    pid: u32,
    run: Option<&RunRecord>,
) -> Option<bool> {
    match inspector.inspect(pid) {
        ProcessProbeResult::NotFound => Some(false),
        ProcessProbeResult::Unavailable(_) => None,
        ProcessProbeResult::Live(live) => {
            let run = run?;
            let start_matches =
                run.child_start_time.is_some() && live.start_time == run.child_start_time;
            let start_differs = run.child_start_time.is_some()
                && live.start_time.is_some()
                && live.start_time != run.child_start_time;
            let exe_cmp = compare_executables(&run.child_executable, &live.executable);

            if start_matches && exe_cmp == ExeComparison::Match {
                Some(true)
            } else if start_differs || exe_cmp == ExeComparison::ClearlyDifferent {
                Some(false)
            } else {
                None
            }
        }
    }
}

/// Returns any open `orphan_ambiguous` or live/inconclusive `orphan_running` /
/// `shutdown_timeout` case across ALL mappings that must block the global worker (§3, §14, HIGH #6).
fn find_blocking_global_orphan(
    store: &SqliteStateStore,
    inspector: &dyn ProcessInspector,
) -> Result<Option<RecoveryCaseRecord>, ManagerError> {
    for case in store.list_all_open_recovery_cases()? {
        match case.reason_kind.as_str() {
            "orphan_ambiguous" => return Ok(Some(case)),
            "orphan_running" | "shutdown_timeout" => {
                let run = case
                    .run_id
                    .as_ref()
                    .map(|rid| store.get_run(rid))
                    .transpose()?
                    .flatten();
                let alive = case
                    .orphan_pid
                    .and_then(|pid| probe_orphan_liveness(inspector, pid, run.as_ref()));
                // Block when positively alive (`Some(true)`), missing PID, or inconclusive (`None`).
                if alive != Some(false) {
                    return Ok(Some(case));
                }
            }
            _ => {}
        }
    }
    Ok(None)
}

fn default_device_name() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "foldersync-device".to_string())
}

fn inspect_workdir_readonly(workdir: &Path) -> (Vec<String>, bool) {
    let mut files = Vec::new();
    let mut has_lock = false;
    if let Ok(entries) = fs::read_dir(workdir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".lck") {
                has_lock = true;
            }
            files.push(name);
        }
    }
    files.sort();
    (files, has_lock)
}

fn open_work_file(path: &Path) -> io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

fn flush_directory(path: &Path) -> io::Result<()> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?
        .sync_all()
}

fn valid_bisync_listing(path: &Path) -> bool {
    let Ok(file) = open_work_file(path) else {
        return false;
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let date =
        |value: &str| chrono::DateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.9f%z").is_ok();
    if reader.read_line(&mut line).is_err()
        || !line
            .strip_prefix("# bisync listing v1 from ")
            .and_then(|header| header.strip_suffix('\n'))
            .is_some_and(date)
    {
        return false;
    }
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return true,
            Err(_) => return false,
            Ok(_) => {}
        }
        let Some(row) = line.strip_suffix('\n') else {
            return false;
        };
        if row.is_empty() || row.starts_with('#') {
            continue;
        }
        let Some((fields, name)) = row.split_once(" \"") else {
            return false;
        };
        let mut fields = fields.split_ascii_whitespace();
        if !matches!(fields.next(), Some("-" | "d"))
            || !fields
                .next()
                .is_some_and(|size| size.parse::<i64>().is_ok())
            || !fields.next().is_some_and(|hash| {
                hash == "-"
                    || hash
                        .split_once(':')
                        .is_some_and(|(kind, value)| !kind.is_empty() && !value.is_empty())
            })
            || fields.next() != Some("-")
            || !fields.next().is_some_and(date)
            || fields.next().is_some()
            || !name.strip_suffix('"').is_some_and(valid_bisync_name)
        {
            return false;
        }
    }
}

// rclone writes Go-quoted filenames, including Go-specific octal and hex escapes.
fn valid_bisync_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut bytes = name.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'"' | 0..=31 | 127 => return false,
            b'\\' => match bytes.next() {
                Some(b'a' | b'b' | b'f' | b'n' | b'r' | b't' | b'v' | b'\\' | b'"') => {}
                Some(b'0'..=b'3') if (0..2).all(|_| matches!(bytes.next(), Some(b'0'..=b'7'))) => {}
                Some(escape @ (b'x' | b'u' | b'U')) => {
                    let count = match escape {
                        b'x' => 2,
                        b'u' => 4,
                        _ => 8,
                    };
                    let Some(value) = (0..count).try_fold(0, |value, _| {
                        Some((value << 4) | char::from(bytes.next()?).to_digit(16)?)
                    }) else {
                        return false;
                    };
                    if escape != b'x' && char::from_u32(value).is_none() {
                        return false;
                    }
                }
                _ => return false,
            },
            _ => {}
        }
    }
    true
}

fn bisync_listing_paths(state_dir: &Path, workdir: &Path) -> Option<[PathBuf; 2]> {
    reject_symlinks_under_root("bisync workdir", state_dir, workdir).ok()?;
    let (files, has_lock) = inspect_workdir_readonly(workdir);
    if has_lock {
        return None;
    }
    let bases: BTreeSet<_> = files
        .iter()
        .filter_map(|name| {
            ["path1.lst", "path2.lst", "path1.lst-old", "path2.lst-old"]
                .into_iter()
                .find_map(|suffix| name.strip_suffix(suffix))
                .filter(|base| base.is_empty() || base.ends_with('.'))
        })
        .collect();
    let base = bases.first().filter(|_| bases.len() == 1)?;
    Some(["path1.lst", "path2.lst"].map(|name| workdir.join(format!("{base}{name}"))))
}

fn usable_bisync_workdir(state_dir: &Path, workdir: &Path, allow_old: bool) -> bool {
    let Some(listings) = bisync_listing_paths(state_dir, workdir) else {
        return false;
    };
    let missing = listings.iter().any(|path| {
        fs::symlink_metadata(path).is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
    });
    if missing && allow_old {
        // v1.76.0 restores BOTH .lst-old files if either current listing is absent.
        // Reject nonregular current entries before rclone tries to replace them.
        listings.iter().all(|path| {
            (match fs::symlink_metadata(path) {
                Ok(meta) => meta.is_file(),
                Err(err) => err.kind() == io::ErrorKind::NotFound,
            }) && valid_bisync_listing(&path.with_extension("lst-old"))
        })
    } else {
        listings.iter().all(|path| valid_bisync_listing(path))
    }
}

/// rclone 1.76.0 saves its first .lst-old pair after transfers. A Stop can
/// retire the current pair earlier. Seed the missing backup from the same
/// generation before spawning, so --recover can validate an intact pair.
fn seed_bisync_listing_backup(state_dir: &Path, workdir: &Path) -> io::Result<()> {
    let Some(listings) = bisync_listing_paths(state_dir, workdir) else {
        return Ok(());
    };
    let backups = listings
        .each_ref()
        .map(|path| path.with_extension("lst-old"));
    if !backups.iter().all(|path| {
        fs::symlink_metadata(path).is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
    }) || !listings.iter().all(|path| valid_bisync_listing(path))
    {
        return Ok(());
    }
    let stage = |path: &Path| -> io::Result<tempfile::NamedTempFile> {
        let mut source = open_work_file(path)?;
        let mut copy = tempfile::NamedTempFile::new_in(workdir)?;
        io::copy(&mut source, &mut copy)?;
        copy.as_file().sync_all()?;
        Ok(copy)
    };
    let [path1, path2] = &listings;
    let [backup1, backup2] = &backups;
    let copy1 = stage(path1)?;
    let copy2 = stage(path2)?;
    copy1.persist_noclobber(backup1).map_err(|err| err.error)?;
    if let Err(err) = copy2.persist_noclobber(backup2) {
        fs::remove_file(backup1)?;
        return Err(err.error);
    }
    flush_directory(workdir)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExeComparison {
    Match,
    ClearlyDifferent,
    Inconclusive,
}

/// Compares recorded and live executable paths without ever treating
/// uncanonicalizable paths or Linux ` (deleted)` suffixes as proof of PID reuse (HIGH #6).
fn compare_executables(recorded: &Option<PathBuf>, live: &Option<PathBuf>) -> ExeComparison {
    let (Some(rec), Some(act)) = (recorded, live) else {
        return ExeComparison::Inconclusive;
    };
    if act.to_string_lossy().ends_with(" (deleted)")
        || rec.to_string_lossy().ends_with(" (deleted)")
    {
        return ExeComparison::Inconclusive;
    }
    if rec == act {
        return ExeComparison::Match;
    }
    match (fs::canonicalize(rec), fs::canonicalize(act)) {
        (Ok(a), Ok(b)) if a == b => ExeComparison::Match,
        (Ok(_), Ok(_)) => ExeComparison::ClearlyDifferent,
        _ => ExeComparison::Inconclusive,
    }
}

fn write_run_outcome_json(state_dir: &Path, run: &RunRecord) {
    let outcome_doc = serde_json::json!({
        "run_id": run.id.as_str(),
        "status": run.status,
        "outcome_kind": run.outcome_kind,
        "outcome_detail": run.outcome_detail,
        "last_verified_phase": run.last_verified_phase,
        "exit_code": run.exit_code,
        "exit_signal": run.exit_signal,
        "conflict_paths": run.conflict_paths,
        "files_checked": run.files_checked,
        "files_transferred": run.files_transferred,
        "bytes_transferred": run.bytes_transferred,
        "first_sync_total_files": run.first_sync_total_files,
        "first_sync_total_bytes": run.first_sync_total_bytes,
        "first_sync_bytes_copied": run.first_sync_bytes_copied,
        "retry_not_before": run.retry_not_before,
        "finished_at": run.finished_at,
    });
    if let Ok(bytes) = serde_json::to_vec_pretty(&outcome_doc)
        && let Err(err) = write_private_file_atomic_under(
            "outcome_json",
            state_dir,
            &run.run_dir.join("outcome.json"),
            &bytes,
        )
    {
        eprintln!(
            "Warning: failed to write outcome.json for run `{}`: {err}",
            run.id
        );
    }
}

/// Redacts and formats one captured line for live activity and output.ndjson.
fn format_ndjson_line(line: &mut OutputLine, timestamp: &str) -> String {
    let trimmed = line.text.trim();
    if !line.truncated
        && trimmed.starts_with('{')
        && let Ok(serde_json::Value::Object(mut record)) = serde_json::from_str(trimmed)
    {
        if let Some(serde_json::Value::String(message)) = record.get_mut("msg") {
            *message = redact_sign_in_values(message);
        }
        if let Some(serde_json::Value::String(error)) = record
            .get_mut("stats")
            .and_then(|stats| stats.get_mut("lastError"))
        {
            *error = redact_sign_in_values(error);
        }
        line.text = serde_json::Value::Object(record).to_string();
        return line.text.clone();
    }

    line.text = redact_sign_in_values(&line.text);
    let stream = match line.stream {
        StreamKind::Stdout => "stdout",
        StreamKind::Stderr => "stderr",
    };
    serde_json::to_string(&serde_json::json!({
        "stream": stream,
        "raw": line.text,
        "truncated": line.truncated,
        "timestamp": timestamp,
    }))
    .unwrap_or_else(|_| r#"{"raw":"<serialization-error>"}"#.to_string())
}

/// Decodes engine stderr from `output.ndjson`. Rclone's JSON events are saved
/// directly. Plain text and truncated lines carry a stream and raw payload.
pub fn parse_run_log_line(line: &str) -> Option<OutputLine> {
    let record: serde_json::Value = serde_json::from_str(line).ok()?;
    let record = record.as_object()?;
    if let Some(stream) = record.get("stream") {
        if stream.as_str() != Some("stderr") {
            return None;
        }
        if let Some(raw) = record.get("raw") {
            return Some(OutputLine {
                stream: StreamKind::Stderr,
                text: raw.as_str()?.to_owned(),
                truncated: record
                    .get("truncated")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            });
        }
    }

    record.get("level")?.as_str()?;
    record.get("msg")?.as_str()?;
    Some(OutputLine {
        stream: StreamKind::Stderr,
        text: line.to_owned(),
        truncated: false,
    })
}

// Only the old adapter's explicit pre-spawn refusal proves that no child
// started. A missing PID, launch_error or empty log alone cannot establish it.
fn legacy_engine_refusal(cause: &str) -> bool {
    let digest = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    cause
        .strip_prefix("failed to spawn bisync process: refused to spawn `")
        .and_then(|s| s.split_once("`: SHA-256 mismatch immediately before launch (expected "))
        .filter(|(path, _)| Path::new(path).ends_with("Contents/Helpers/rclone"))
        .and_then(|(_, s)| s.strip_suffix(')')?.split_once(", got "))
        .is_some_and(|(expected, actual)| expected != actual && digest(expected) && digest(actual))
}

fn confirmed_engine_refusal(
    state_dir: &Path,
    mapping: &MappingRecord,
    run: &RunRecord,
    case: &RecoveryCaseRecord,
) -> bool {
    if mapping.state.readiness() != Readiness::RecoveryRequired
        || mapping.state.execution != Execution::Idle
        || mapping.last_run_outcome != Some(RunOutcome::CriticalFailure)
        || mapping.last_run_summary_text.as_ref() != Some(&case.cause)
        || case.orphan_pid.is_some()
        || run.last_verified_phase != "launch_failed"
        || run.outcome_kind.as_deref() != Some("launch_error")
        || run.outcome_detail.as_ref() != Some(&case.cause)
        || !run.failed_before_spawn()
    {
        return false;
    }

    // The empty log was created before listing backup seeding. Its timestamp
    // retains subsecond precision, unlike the run's recorded start time.
    if reject_symlinks_under_root("log", state_dir, &run.log_path).is_err()
        || reject_symlinks_under_root("workdir", state_dir, &run.workdir_path).is_err()
        || run.log_path != run.run_dir.join("output.ndjson")
        || !fs::symlink_metadata(run.run_dir.join("argv.json"))
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        return false;
    }
    let Ok(log) = fs::symlink_metadata(&run.log_path) else {
        return false;
    };
    let Ok(start) = log.modified() else {
        return false;
    };
    let workdir = &run.workdir_path;
    log.is_file()
        && log.len() == 0
        && fs::symlink_metadata(workdir)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t < start)
        && fs::read_dir(workdir).is_ok_and(|mut entries| {
            if first_sync_direction(run).is_some() {
                return entries.next().is_none();
            }
            entries.all(|entry| {
                entry
                    .and_then(|e| e.metadata())
                    .is_ok_and(|m| m.is_file() && m.modified().is_ok_and(|t| t < start))
            })
        })
}

fn reconcile_startup_state(
    state_dir: &Path,
    store: &mut SqliteStateStore,
    inspector: &dyn ProcessInspector,
    clock: &dyn Clock,
    event_bus: &EventBus,
) -> Result<(), ManagerError> {
    let now = clock.now_rfc3339();
    let unfinished = store.list_unfinished_runs()?;
    let mut reconciled_mappings = BTreeSet::new();

    for mut run in unfinished {
        if run.child_pid.is_none() && run.last_verified_phase == NAME_CHECK_PHASE {
            // This phase is durable and must be left before attempting a spawn.
            // The next eligible sync can safely reconcile the local name journal.
            let detail = "FolderSync stopped while checking Mac filenames, before starting sync.";
            run.status = "interrupted".to_owned();
            run.finished_at = Some(now.clone());
            run.outcome_kind = Some("canceled_before_spawn".to_owned());
            run.outcome_detail = Some(detail.to_owned());
            run.last_verified_phase = "aborted_pre_spawn".to_owned();
            let mut mapping = store.get_mapping(&run.mapping_id)?;
            if let Some(mapping) = &mut mapping {
                mapping.state.execution = Execution::Idle;
                mapping.last_run_id = Some(run.id.clone());
                mapping.last_run_outcome = Some(RunOutcome::Interrupted);
                mapping.last_run_completed_at = Some(now.clone());
                mapping.last_run_summary_text = Some(detail.to_owned());
                mapping.updated_at = now.clone();
                reconciled_mappings.insert(mapping.id.clone());
            }
            write_run_outcome_json(state_dir, &run);
            store.commit_run_terminal(&run, mapping.as_ref(), None)?;
            continue;
        }
        let (_, has_lock) = inspect_workdir_readonly(&run.workdir_path);
        let lock_note = if has_lock {
            " A bisync lock file (.lck) is present in the work directory."
        } else {
            ""
        };

        let (phase, reason_kind, cause, next_step, orphan_pid) = match run.child_pid {
            None => {
                // Investigate surviving processes referencing this exact workdir (§14).
                let proc_note = match inspector.find_processes_referencing_workdir(&run.workdir_path)
                {
                    Some(pids) if !pids.is_empty() => format!(
                        " Surviving process(es) referencing this work directory were observed: PID(s) {:?}.",
                        pids
                    ),
                    Some(_) => {
                        " No surviving process referencing this work directory was observed, but missing PID prevents proof of ownership."
                            .to_string()
                    }
                    None => " Process-table workdir scan was unavailable.".to_string(),
                };
                (
                    "reconciled_ambiguous".to_string(),
                    "orphan_ambiguous".to_string(),
                    format!(
                        "FolderSync exited after recording run `{}` and before recording the child process PID; process ownership is ambiguous.{lock_note}{proc_note}",
                        run.id
                    ),
                    "Inspect active processes and the preserved bisync work directory before clearing recovery."
                        .to_string(),
                    None,
                )
            }
            Some(pid) => match inspector.inspect(pid) {
                ProcessProbeResult::NotFound => (
                    "reconciled_exited".to_string(),
                    "interrupted".to_string(),
                    format!(
                        "Run `{}` (PID {pid}) was interrupted by an unexpected manager exit and the child process is no longer running.{lock_note}",
                        run.id
                    ),
                    "Inspect the run log and work directory, then follow the recovery workflow."
                        .to_string(),
                    None,
                ),
                ProcessProbeResult::Live(live) => {
                    let start_matches =
                        run.child_start_time.is_some() && live.start_time == run.child_start_time;
                    let start_differs = run.child_start_time.is_some()
                        && live.start_time.is_some()
                        && live.start_time != run.child_start_time;
                    let exe_cmp = compare_executables(&run.child_executable, &live.executable);

                    if start_matches && exe_cmp == ExeComparison::Match {
                        (
                            "reconciled_orphan_running".to_string(),
                            "orphan_running".to_string(),
                            format!(
                                "Orphaned rclone process (PID {pid}) from run `{}` is still running.{lock_note}",
                                run.id
                            ),
                            "Wait for or stop the exact orphaned process before starting another sync job."
                                .to_string(),
                            Some(pid),
                        )
                    } else if start_differs || exe_cmp == ExeComparison::ClearlyDifferent {
                        (
                            "reconciled_pid_reused".to_string(),
                            "interrupted".to_string(),
                            format!(
                                "Run `{}` was interrupted; recorded PID {pid} is now held by a different process (start time or executable mismatch) and was not touched.{lock_note}",
                                run.id
                            ),
                            "Inspect the preserved work directory and run logs before clearing recovery."
                                .to_string(),
                            None,
                        )
                    } else {
                        (
                            "reconciled_ambiguous".to_string(),
                            "orphan_ambiguous".to_string(),
                            format!(
                                "Recorded PID {pid} for run `{}` is live, but process identity (start time/executable) could not be conclusively verified.{lock_note}",
                                run.id
                            ),
                            "Verify whether the process belongs to FolderSync and inspect the work directory before clearing recovery."
                                .to_string(),
                            None,
                        )
                    }
                }
                ProcessProbeResult::Unavailable(detail) => (
                    "reconciled_ambiguous".to_string(),
                    "orphan_ambiguous".to_string(),
                    format!(
                        "Could not verify ownership of recorded PID {pid} for run `{}` ({detail}).{lock_note}",
                        run.id
                    ),
                    "Inspect running processes and the preserved work directory before clearing recovery."
                        .to_string(),
                    None,
                ),
            },
        };

        let mut mapping = store.get_mapping(&run.mapping_id)?;
        let dead = matches!(
            phase.as_str(),
            "reconciled_exited" | "reconciled_pid_reused"
        );
        let requested = mapping
            .as_ref()
            .is_some_and(|m| m.state.execution == Execution::Stopping);
        if dead
            && requested
            && (run.mode == "normal" || first_sync_direction(&run).is_some())
            && let Err(err) = preserve_stopped_bisync_lock(state_dir, &run, inspector)
        {
            eprintln!(
                "Could not preserve the stopped sync lock for `{}`: {err}",
                run.id
            );
        }
        let archive_pending = filter_change::pending_archive(state_dir, &run.mapping_id)?;
        let adoption_pending = run.mode == "adopt_baseline"
            && mapping
                .as_ref()
                .map(|mapping| adoption::has_pending(state_dir, mapping))
                .transpose()?
                .unwrap_or(false);
        let stopped = (dead
            && (requested
                || archive_pending
                || adoption_pending
                || (run.mode == "normal"
                    && usable_bisync_workdir(state_dir, &run.workdir_path, false))
                || (first_sync_direction(&run).is_some()
                    && mapping
                        .as_ref()
                        .is_some_and(|m| m.active_generation_id.is_none())
                    && matches!(read_bisync_lock(state_dir, &run.workdir_path), Ok(None)))))
            || ((adoption_pending || archive_pending && run.mode == "archive_move")
                && run.child_pid.is_none()
                && inspector
                    .find_processes_referencing_workdir(&run.workdir_path)
                    .is_some_and(|pids| pids.is_empty()));
        let (outcome, kind, detail) = if stopped {
            (RunOutcome::Stopped, "stopped", STOPPED_DETAIL)
        } else {
            (RunOutcome::Interrupted, "interrupted", cause.as_str())
        };
        run.status = kind.to_string();
        run.finished_at = Some(now.clone());
        run.outcome_kind = Some(kind.to_string());
        run.outcome_detail = Some(detail.to_string());
        run.last_verified_phase = phase;
        read_interrupted_first_sync_progress(state_dir, &mut run);

        if let Some(mapping) = &mut mapping {
            let next = apply_event(mapping.state, ObservedEvent::RunFinished(outcome));
            mapping.state = next.state;
            mapping.last_run_id = Some(run.id.clone());
            mapping.last_run_outcome = Some(outcome);
            mapping.last_run_completed_at = Some(now.clone());
            mapping.last_run_summary_text = Some(detail.to_string());
            mapping.updated_at = now.clone();
            reconciled_mappings.insert(mapping.id.clone());
        }

        if stopped {
            write_run_outcome_json(state_dir, &run);
            store.commit_run_terminal(&run, mapping.as_ref(), None)?;
            continue;
        }

        let case = RecoveryCaseRecord {
            id: format!("rc-{}", Uuid::new_v4()),
            mapping_id: run.mapping_id.clone(),
            run_id: Some(run.id.clone()),
            status: "open".to_string(),
            reason_kind: reason_kind.clone(),
            cause: cause.clone(),
            next_step,
            workdir_path: Some(run.workdir_path.clone()),
            backup_dir1: Some(run.backup_dir1.clone()),
            backup_dir2: Some(run.backup_dir2.clone()),
            log_path: Some(run.log_path.clone()),
            orphan_pid,
            created_at: now.clone(),
            resolved_at: None,
            resolution_note: None,
        };

        // Write outcome.json BEFORE committing terminal DB state (HIGH #8), then commit atomically (HIGH #7).
        write_run_outcome_json(state_dir, &run);
        store.commit_run_terminal(&run, mapping.as_ref(), Some(&case))?;

        event_bus.publish_event(ManagerEvent::RecoveryOpened {
            mapping_id: run.mapping_id,
            case_id: case.id,
            reason_kind,
            cause,
            timestamp: now.clone(),
        });
    }

    // Repair any missing outcome.json on already-committed terminal run rows (HIGH #8).
    for run in store.list_terminal_runs()? {
        let outcome_path = run.run_dir.join("outcome.json");
        if matches!(
            fs::symlink_metadata(&outcome_path),
            Err(ref err) if err.kind() == std::io::ErrorKind::NotFound
        ) {
            write_run_outcome_json(state_dir, &run);
        }
    }

    // Defensive check for any mapping left in Queued/Running/Stopping without an unfinished run row.
    for mut mapping in store.list_mappings()? {
        if reconciled_mappings.contains(&mapping.id) {
            continue;
        }
        if filter_change::hold(store, &mapping.id)?.is_some()
            || filter_change::pending_archive(state_dir, &mapping.id)?
        {
            if matches!(
                mapping.state.execution,
                Execution::Running | Execution::Stopping
            ) {
                mapping.last_run_outcome = Some(RunOutcome::Stopped);
                mapping.last_run_completed_at = Some(now.clone());
                mapping.last_run_summary_text = Some(STOPPED_DETAIL.into());
            }
            mapping.state.execution = Execution::Idle;
            mapping.updated_at = now.clone();
            store.update_mapping_runtime(&mapping)?;
            continue;
        }
        match mapping.state.execution {
            Execution::Queued => {
                mapping.state.execution = Execution::Idle;
                mapping.updated_at = now.clone();
                store.update_mapping_runtime(&mapping)?;
            }
            Execution::Running | Execution::Stopping => {
                let next = apply_event(
                    mapping.state,
                    ObservedEvent::RunFinished(RunOutcome::Interrupted),
                );
                mapping.state = next.state;
                mapping.updated_at = now.clone();
                let case = RecoveryCaseRecord {
                    id: format!("rc-{}", Uuid::new_v4()),
                    mapping_id: mapping.id.clone(),
                    run_id: mapping.last_run_id.clone(),
                    status: "open".to_string(),
                    reason_kind: "orphan_ambiguous".to_string(),
                    cause: "Mapping was marked active at shutdown without an open run record."
                        .to_string(),
                    next_step: "Inspect the work directory and logs before clearing recovery."
                        .to_string(),
                    workdir_path: None,
                    backup_dir1: None,
                    backup_dir2: None,
                    log_path: None,
                    orphan_pid: None,
                    created_at: now.clone(),
                    resolved_at: None,
                    resolution_note: None,
                };
                store.commit_mapping_and_recovery(&mapping, Some(&case))?;
            }
            Execution::Idle | Execution::Interrupted => {}
        }
    }

    for case in store.list_all_open_recovery_cases()? {
        let legacy_graceful = case.reason_kind == "interrupted"
            && case.cause.starts_with("Sync was gracefully interrupted");
        let earlier_orphan = case.reason_kind == "orphan_running";
        let refusal = case.reason_kind == "critical_error" && legacy_engine_refusal(&case.cause);
        let timeout =
            case.reason_kind == "continuation_failed" && case.cause == LEGACY_LISTING_TIMEOUT;
        if (!legacy_graceful && !earlier_orphan && !refusal && !timeout)
            || store.list_open_recovery_cases(&case.mapping_id)?.len() != 1
        {
            continue;
        }
        let Some(run_id) = &case.run_id else { continue };
        let Some(mut run) = store.get_run(run_id)? else {
            continue;
        };
        let Some(mut mapping) = store.get_mapping(&case.mapping_id)? else {
            continue;
        };
        if timeout {
            let Some(direction) = first_sync_direction(&run) else {
                continue;
            };
            if mapping.state.readiness() != Readiness::RecoveryRequired
                || mapping.state.execution != Execution::Idle
                || mapping.last_run_summary_text.as_deref() != Some(LEGACY_LISTING_TIMEOUT)
                || case.orphan_pid.is_some()
                || case.workdir_path.as_ref() != Some(&run.workdir_path)
                || run.outcome_kind.as_deref() != Some("continuation_failed")
                || !run.legacy_listing_timeout()
            {
                continue;
            }
            // A manual Resume can record more preflight timeouts without
            // replacing the original case. Require an unbroken chain.
            let history = store.list_runs_for_mapping(&mapping.id)?;
            if history.first().map(|last| &last.id) != mapping.last_run_id.as_ref()
                || history.iter().take_while(|r| r.id != run.id).any(|r| {
                    r.generation_id != run.generation_id
                        || r.mode != run.mode
                        || r.outcome_kind.as_deref() != Some("preflight_failed")
                        || !r.legacy_listing_timeout()
                })
            {
                continue;
            }
            match resume_generation(store, &mapping, &run, direction) {
                Ok(_) => {}
                Err(ManagerError::InvalidState { .. }) => continue,
                Err(error) => return Err(error),
            }
            mapping.state = apply_event(
                mapping.state,
                ObservedEvent::RecoveryCompleted {
                    next_readiness: sync_core::PostRecoveryReadiness::NeedsInitialization,
                },
            )
            .state;
            mapping.last_run_outcome = Some(RunOutcome::RetryableFailure);
            mapping.last_run_summary_text = Some(ManagerError::DriveCommandTimedOut.cause());
            mapping.updated_at = now.clone();
            store.resolve_recovery_and_update_mapping(
                &mapping,
                &now,
                "The first-sync check timed out before transfer. FolderSync can retry safely.",
            )?;
            continue;
        }
        let first_sync = refusal
            && first_sync_direction(&run).is_some()
            && mapping.active_generation_id.is_none();
        if (!first_sync
            && (run.mode != "normal"
                || mapping.active_generation_id.as_ref() != Some(&run.generation_id)))
            || run.finished_at.is_none()
            || mapping.last_run_id.as_ref() != Some(run_id)
            || case.workdir_path.as_ref() != Some(&run.workdir_path)
            || store
                .get_generation(&run.generation_id)?
                .is_none_or(|generation| {
                    generation.mapping_id != mapping.id
                        || generation.workdir_path != run.workdir_path
                })
            || (earlier_orphan
                && case
                    .orphan_pid
                    .and_then(|pid| probe_orphan_liveness(inspector, pid, Some(&run)))
                    != Some(false))
            || (!first_sync && !usable_bisync_workdir(state_dir, &run.workdir_path, false))
        {
            continue;
        }
        if refusal {
            let latest = store.list_recent_runs_for_mapping(&mapping.id, 1)?.pop();
            if latest.is_none_or(|last| last.id != run.id)
                || !confirmed_engine_refusal(state_dir, &mapping, &run, &case)
            {
                continue;
            }
        }
        mapping.state = apply_event(
            mapping.state,
            ObservedEvent::RecoveryCompleted {
                next_readiness: sync_core::PostRecoveryReadiness::Ready,
            },
        )
        .state;
        mapping.updated_at = now.clone();
        if refusal {
            mapping.last_run_outcome = Some(RunOutcome::EngineCheckFailed);
            mapping.last_run_summary_text = Some(ENGINE_CHECK_DETAIL.into());
            run.status = "not_started".into();
            run.outcome_kind = Some("engine_check_failed".into());
            run.outcome_detail = Some(ENGINE_CHECK_DETAIL.into());
            write_run_outcome_json(state_dir, &run);
            store.reclassify_run(&run, &mapping, &case, "launch_error", ENGINE_CHECK_DETAIL)?;
            event_bus.publish_event(ManagerEvent::RunFinished {
                mapping_id: mapping.id,
                run_id: run.id,
                outcome: "engine_check_failed".into(),
                timestamp: now.clone(),
            });
            continue;
        }
        mapping.last_run_outcome = Some(RunOutcome::Stopped);
        mapping.last_run_summary_text = Some(STOPPED_DETAIL.to_owned());
        let note = if legacy_graceful {
            "Closed automatically: graceful stop, work folder healthy"
        } else {
            "Closed automatically: earlier sync exited, work folder healthy"
        };
        store.resolve_recovery_and_update_mapping(&mapping, &now, note)?;
    }

    Ok(())
}

fn setup_archive_journal(state_dir: &Path, mapping: &MappingRecord) -> ArchiveJournal {
    ArchiveJournal::new(state_dir, &mapping.id)
}

type ArchivedOriginals = BTreeMap<MappingId, Vec<ArchivedOriginal>>;
type ArchiveProblems = BTreeMap<MappingId, String>;

fn recover_setup_archives(
    state_dir: &Path,
    store: &SqliteStateStore,
    probe: &dyn VolumeProbe,
) -> Result<(ArchivedOriginals, ArchiveProblems), ManagerError> {
    let mut originals = BTreeMap::new();
    let mut problems = BTreeMap::new();
    for mapping in store.list_mappings()? {
        if mapping.state.readiness() == Readiness::Unconfigured {
            continue;
        }
        let journal = setup_archive_journal(state_dir, &mapping);
        let result = (|| {
            if journal.has_pending()? {
                let volume = observe_binding(probe, &mapping.local_binding);
                volume.check(&mapping.id, &mapping.local_binding)?;
                let root = validate_local_binding(&mapping.local_binding, &StdPathResolver)?;
                journal.recover(&root)?;
            }
            journal.originals()
        })();
        match result {
            Ok(records) if !records.is_empty() => {
                originals.insert(mapping.id, records);
            }
            Ok(_) => {}
            Err(err) => {
                problems.insert(mapping.id, err.cause());
            }
        }
    }
    Ok((originals, problems))
}

fn resolve_archive_layout_path(path: &Path) -> Result<PathBuf, ManagerError> {
    let resolved = resolve_absolute_path("archive layout", path)?;
    // realpath can preserve both spellings of a macOS Data-volume firmlink.
    // Fold the physical spelling only when its top-level directory is aliased.
    #[cfg(target_os = "macos")]
    if let Ok(relative) = resolved.strip_prefix("/System/Volumes/Data") {
        if let Some(first) = relative.components().next() {
            use std::os::unix::fs::MetadataExt;

            let logical = Path::new("/").join(first);
            let physical = Path::new("/System/Volumes/Data").join(first);
            if let (Ok(logical), Ok(physical)) = (fs::metadata(logical), fs::metadata(physical))
                && logical.dev() == physical.dev()
                && logical.ino() == physical.ino()
            {
                return Ok(Path::new("/").join(relative));
            }
        } else {
            return Ok(PathBuf::from("/"));
        }
    }
    Ok(resolved)
}

fn validate_archive_layout(
    inner: &ManagerInner,
    holding: &Path,
    chosen: Option<&Path>,
    volume: &MountedVolume,
    candidate: &LayoutCandidate<'_>,
    mappings: &[MappingRecord],
) -> Result<(), ManagerError> {
    if let Some(chosen) = chosen {
        if !chosen.is_absolute() || chosen.to_str().is_none() {
            return Err(archive_rejected(
                "Choose an ordinary archived-originals folder.",
            ));
        }
        let chosen = reject_symlinks_under_root("archived originals", Path::new("/"), chosen)
            .map_err(|_| {
                archive_rejected(
                    "Choose an accessible folder for archived originals with no symbolic links in its path.",
                )
            })?;
        let actual = detect_directory_volume_with(
            inner.volume_probe.as_ref(),
            &chosen,
            "archived originals folder",
        )?;
        if actual.identity != volume.identity {
            return Err(archive_rejected(format!(
                "Choose a folder on {} — originals are moved there instantly, without copying.",
                volume.display_name
            )));
        }
    }
    let holding = resolve_archive_layout_path(chosen.unwrap_or(holding))?;
    let check = |path: &Path| -> Result<(), ManagerError> {
        let path = resolve_archive_layout_path(path)?;
        if paths_overlap(&holding, &path) {
            return Err(archive_rejected(format!(
                "The archived-originals folder `{}` overlaps `{}`.",
                holding.display(),
                path.display()
            )));
        }
        Ok(())
    };
    check(&inner.state_dir)?;
    check(inner.finder_writer.dir())?;
    check(&candidate.local_binding.resolved_path())?;
    check(&candidate.local_recovery_root)?;
    if let RemoteEndpoint::LocalDir(path) = &candidate.remote_endpoint {
        check(path)?;
        check(Path::new(candidate.cloud_recovery_path))?;
    }
    for mapping in mappings {
        if &mapping.id == candidate.mapping_id {
            continue;
        }
        check(&mapping.local_binding.resolved_path())?;
        check(&mapping.local_recovery_root)?;
        for earlier_root in &mapping.previous_local_recovery_roots {
            check(earlier_root)?;
        }
        if mapping.remote_endpoint_kind == "local_dir" {
            check(Path::new(&mapping.remote_endpoint_value))?;
            check(Path::new(&mapping.cloud_recovery_path))?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn prepare_confirmed_archives(
    inner: &ManagerInner,
    mapping: &MappingRecord,
    (account, queued_lock): (&AccountRecord, Option<&AccountConfigLock>),
    all_mappings: &[MappingRecord],
    root: &Path,
    remote: &RemoteEndpoint,
    exclusions: &BTreeSet<String>,
    expected_direction: Option<InitPreference>,
    control: &ProcessControl,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), ManagerError> {
    let journal = setup_archive_journal(&inner.state_dir, mapping);
    let volume = observe_binding(inner.volume_probe.as_ref(), &mapping.local_binding);
    let volume = volume.check(&mapping.id, &mapping.local_binding)?;
    let originals = journal.originals()?;
    let pending: Vec<_> = mapping
        .archive_folders
        .iter()
        .filter(|(_, choice)| choice.origin != ArchiveChoiceOrigin::Declined)
        .map(|(folder, _)| folder)
        .filter(|folder| !originals.iter().any(|record| &record.subfolder == *folder))
        .collect();
    {
        let mut guard = inner.state.lock().unwrap();
        guard
            .archive_originals
            .insert(mapping.id.clone(), originals);
        guard.archive_problems.remove(&mapping.id);
    }
    if pending.is_empty() || cancelled() {
        return Ok(());
    }

    let chosen = mapping.archived_originals_root.as_deref();
    let holding_root = holding_folder(
        &volume.mount_path,
        chosen,
        collection_name(&mapping.collection),
    )?;
    let candidate = LayoutCandidate {
        mapping_id: &mapping.id,
        local_binding: &mapping.local_binding,
        remote_endpoint: remote.clone(),
        local_recovery_root: mapping.local_recovery_root.clone(),
        cloud_recovery_path: &mapping.cloud_recovery_path,
    };
    validate_archive_layout(
        inner,
        &holding_root,
        chosen,
        volume,
        &candidate,
        all_mappings,
    )?;
    let plans = {
        let drive = if matches!(remote, RemoteEndpoint::DriveRemote { .. }) {
            let drive = initialization_drive(inner, account, control, queued_lock)?;
            drive_mapping_configuration_matches(&drive, mapping, &account.remote_root_folder_id)?;
            drive
                .verify_collection(&mapping.collection)
                .map_err(drive_error)?;
            Some(drive)
        } else {
            None
        };
        let names = remote_names(remote, drive.as_ref(), &mapping.collection)?;
        let plans = pending
            .iter()
            .map(|folder| {
                check_archive_selection(root, &holding_root, folder, exclusions, &names, None)
                    .map(|holding| (*folder, holding))
            })
            .collect::<Result<Vec<_>, _>>()?;

        // Verify the same first-sync preconditions required by the ordinary
        // onboarding path before making any local archive changes.
        let local = checked_local_inventory(inspect_mapping_local_inventory(
            root,
            &mapping.collection,
            exclusions,
            false,
        )?)?;
        let destination = match remote {
            RemoteEndpoint::LocalDir(remote_root) => {
                inspect_local_endpoint(remote_root, &mapping.collection, exclusions)?
            }
            RemoteEndpoint::DriveRemote { .. } => {
                let (remote, _) = inspect_drive_endpoint(
                    drive.as_ref().expect("Drive account resolved"),
                    &mapping.collection,
                    exclusions,
                )?;
                if let Some(cause) = remote.name_findings.first() {
                    return Err(archive_rejected(cause.clone()));
                }
                EndpointInventory {
                    root: remote.root,
                    classification: remote.classification,
                    item_count: remote.all_items_count,
                    has_valid_marker: remote.has_valid_marker,
                    file_count: remote.file_count,
                    total_bytes: remote.total_bytes,
                }
            }
            RemoteEndpoint::OtherRemote { .. } => {
                return Err(archive_rejected(
                    "This destination does not support first sync.",
                ));
            }
        };
        if decide_init_direction(&mapping.id, &local, &destination, expected_direction)?
            != InitPreference::Path1
        {
            return Err(archive_rejected(
                "Archives require an empty first-sync destination.",
            ));
        }
        inner.launcher.engine_metadata()?;
        plans
    };

    let mut checked = Vec::with_capacity(plans.len());
    let mut remaining_zip_bytes = 0_u64;
    for (folder, holding) in plans {
        if cancelled() {
            return Ok(());
        }
        let inputs = archive_inputs(root, folder, exclusions, cancelled)?;
        check_archive_inputs(
            folder,
            &inputs,
            &mapping.archive_folders[folder],
            inner.clock.now_utc().timestamp(),
        )?;
        let estimate = estimated_zip_size(&inputs.files);
        remaining_zip_bytes = remaining_zip_bytes.saturating_add(estimate);
        checked.push((folder, holding, inputs, estimate));
    }
    for (folder, holding, inputs, estimate) in checked {
        if cancelled() {
            return Ok(());
        }
        observe_binding(inner.volume_probe.as_ref(), &mapping.local_binding)
            .check(&mapping.id, &mapping.local_binding)?;
        // Earlier archives remain on the volume. Require room for every
        // remaining ZIP, plus one shared margin, before starting this one.
        crate::archive_transaction::check_space(root, remaining_zip_bytes, &volume.display_name)?;
        remaining_zip_bytes = remaining_zip_bytes.saturating_sub(estimate);
        let total = inputs
            .files
            .iter()
            .fold(0u64, |sum, file| sum.saturating_add(file.size));
        let set_progress = |bytes| -> Result<(), ManagerError> {
            let mut guard = inner.state.lock().unwrap();
            guard.archive_progress = Some(ArchiveStatus {
                mapping_id: mapping.id.clone(),
                folder: folder.clone(),
                state: ArchiveState::Creating { bytes, total },
                holding_path: None,
                original_bytes: None,
            });
            publish_updated_snapshot(inner, &mut guard)?;
            Ok(())
        };
        set_progress(0)?;
        let result = journal.archive(root, &holding, folder, estimate, cancelled, |out| {
            let check_stop = |_: u64| {
                if cancelled() {
                    Err(io::ErrorKind::Interrupted.into())
                } else {
                    Ok(())
                }
            };
            let mut published = Instant::now();
            write_zip(root, &inputs.files, &mut *out, |bytes| {
                check_stop(bytes)?;
                if published.elapsed() >= Duration::from_millis(250) {
                    set_progress(bytes).map_err(io::Error::other)?;
                    published = Instant::now();
                }
                Ok(())
            })
            .map_err(|err| archive_rejected(format!("Could not write `{folder}.zip`: {err}.")))?;
            set_progress(total)?;
            verify_zip(&mut *out, &inputs.files, check_stop).map_err(|err| {
                archive_rejected(format!("Could not verify `{folder}.zip`: {err}."))
            })?;
            if archive_inputs(root, folder, exclusions, cancelled)? != inputs {
                return Err(archive_rejected(format!(
                    "`{folder}` changed while the ZIP was being prepared."
                )));
            }
            let newest_file = inputs
                .files
                .iter()
                .max_by_key(|file| (file.modified_secs, file.modified_nanos))
                .map(|file| ArchiveTimestamp {
                    seconds: file.modified_secs,
                    nanos: file.modified_nanos,
                });
            Ok((inputs.original_bytes, newest_file))
        });
        let was_cancelled = cancelled();
        let mut guard = inner.state.lock().unwrap();
        guard.archive_progress = None;
        match result {
            Ok(()) => {
                let originals = journal.originals()?;
                guard
                    .archive_originals
                    .insert(mapping.id.clone(), originals);
            }
            Err(err) => {
                if !was_cancelled {
                    guard
                        .archive_problems
                        .insert(mapping.id.clone(), err.cause());
                }
                publish_updated_snapshot(inner, &mut guard)?;
                return Err(err);
            }
        }
        publish_updated_snapshot(inner, &mut guard)?;
    }
    Ok(())
}

fn first_sync_direction(run: &RunRecord) -> Option<InitPreference> {
    match run.mode.as_str() {
        "init_path1" => Some(InitPreference::Path1),
        "init_path2" => Some(InitPreference::Path2),
        _ => None,
    }
}

fn set_upload_limit_deadline(
    run: &mut RunRecord,
    first_seen: Option<&str>,
    finished: DateTime<Utc>,
) {
    let started = run.started_at.parse::<DateTime<Utc>>().ok();
    let observed = first_seen
        .and_then(|time| time.parse::<DateTime<Utc>>().ok())
        .filter(|time| *time <= finished && started.is_none_or(|start| *time >= start))
        .unwrap_or(finished);
    run.retry_not_before = run
        .retry_not_before
        .filter(|deadline| *deadline > observed)
        .or_else(|| observed.checked_add_signed(TimeDelta::days(1)));
}

/// Upgrade only the latest first sync when its saved output positively identifies
/// the quota. Every unrelated or ambiguous recovery hold stays in place.
fn reclassify_first_sync_upload_limits(
    state_dir: &Path,
    store: &mut SqliteStateStore,
    clock: &dyn Clock,
) -> Result<(), ManagerError> {
    for mut mapping in store.list_mappings()? {
        if mapping.active_generation_id.is_some()
            || mapping.state.readiness() != Readiness::RecoveryRequired
            || mapping.state.execution != Execution::Idle
        {
            continue;
        }
        let cases = store.list_open_recovery_cases(&mapping.id)?;
        let [case] = cases.as_slice() else { continue };
        if case.reason_kind != "incomplete_diagnosis" {
            continue;
        }
        let Some(mut run) = store.get_latest_run_for_mapping(&mapping.id)? else {
            continue;
        };
        if mapping.last_run_id.as_ref() != Some(&run.id)
            || case.run_id.as_ref() != Some(&run.id)
            || run.status != "failed"
            || run.last_verified_phase != "completed"
            || run.outcome_kind.as_deref() != Some("incomplete_diagnosis")
        {
            continue;
        }
        let Some(direction) = first_sync_direction(&run) else {
            continue;
        };
        match resume_generation(store, &mapping, &run, direction) {
            Ok(_) => {}
            Err(ManagerError::InvalidState { .. }) => continue,
            Err(err) => return Err(err),
        }
        let Some(finished) = run
            .finished_at
            .as_deref()
            .and_then(|time| time.parse().ok())
        else {
            continue;
        };
        let Some(lines) = saved_run_output(state_dir, &run) else {
            continue;
        };
        let mut capture = BoundedLineBuffer::new(OutputLimits::default());
        for line in lines {
            capture.push(line);
        }
        let outcome = classify_outcome(
            ExitStatusInfo {
                code: run.exit_code,
                signal: run.exit_signal,
            },
            &capture.into_captured().diagnostic_events,
            false,
        );
        let Outcome::DriveUploadLimit { first_seen_at } = &outcome else {
            continue;
        };
        set_upload_limit_deadline(&mut run, first_seen_at.as_deref(), finished);
        let (core_outcome, kind, detail, _, _) = map_adapter_outcome(&outcome);
        run.outcome_kind = Some(kind.to_owned());
        run.outcome_detail = Some(detail.clone());
        mapping.state = apply_event(
            mapping.state,
            ObservedEvent::RecoveryCompleted {
                next_readiness: sync_core::PostRecoveryReadiness::NeedsInitialization,
            },
        )
        .state;
        mapping.last_run_outcome = Some(core_outcome);
        mapping.last_run_summary_text = Some(detail);
        mapping.updated_at = clock.now_rfc3339();

        write_run_outcome_json(state_dir, &run);
        store.reclassify_run(
            &run,
            &mapping,
            case,
            "incomplete_diagnosis",
            "Saved output identified the Google Drive daily upload limit.",
        )?;
    }
    Ok(())
}

fn first_sync_was_stopped(run: &RunRecord) -> bool {
    matches!(run.outcome_kind.as_deref(), Some("stopped" | "first_sync_stopped" | "canceled_before_spawn"))
        // Earlier versions persisted the signal and mode but no separate user
        // Stop outcome. Crash reconciliation persists a different phase and detail.
        || (run.last_verified_phase == "completed"
            && run.outcome_kind.as_deref() == Some("interrupted")
            && run.outcome_detail.as_deref() == Some("Signal received: interrupt"))
}

fn stopped_first_sync<'a>(
    mapping: &MappingRecord,
    run: Option<&'a RunRecord>,
    open_cases: &[RecoveryCaseRecord],
) -> Option<&'a RunRecord> {
    run.filter(|run| {
        mapping.active_generation_id.is_none()
            && mapping.state.readiness() != Readiness::Unconfigured
            && matches!(
                mapping.state.execution,
                Execution::Idle | Execution::Interrupted
            )
            && run.finished_at.is_some()
            && run.outcome_kind.as_deref() != Some("success")
            && first_sync_direction(run).is_some()
            && !open_cases.iter().any(|case| {
                matches!(
                    case.reason_kind.as_str(),
                    "orphan_ambiguous"
                        | "orphan_running"
                        | "shutdown_timeout"
                        | "child_identity_persist_failed"
                        | FILTER_MIGRATION_HOLD
                )
            })
    })
}

fn first_sync_next_poll(mapping: &MappingRecord, run: &RunRecord) -> Option<DateTime<Utc>> {
    let finished = run.finished_at.as_deref()?.parse().ok()?;
    Some(
        Schedule::new(run.generation_id.clone(), finished)
            .next_check(mapping.schedule_interval_secs, 0),
    )
}

fn first_sync_retry_at(
    store: &SqliteStateStore,
    run: &RunRecord,
) -> Result<Option<DateTime<Utc>>, ManagerError> {
    let mut due = run.retry_not_before;
    if run.is_backoff_failure()
        && let Some(finished) = run
            .finished_at
            .as_deref()
            .and_then(|time| time.parse::<DateTime<Utc>>().ok())
    {
        let streak = store
            .retry_runs(&run.generation_id)?
            .iter()
            .take_while(|attempt| attempt.is_backoff_failure())
            .count() as u32;
        due = due.max(Some(
            finished + backoff(streak.clamp(1, MAX_RETRY_COUNT), run.id.as_str()),
        ));
    }
    Ok(due)
}

fn resume_state_error(mapping: &MappingRecord, cause: &str) -> ManagerError {
    ManagerError::InvalidState {
        mapping_id: mapping.id.clone(),
        cause: cause.to_owned(),
        next_step: "Preserve both folders and review the first-sync setup.".into(),
    }
}

fn resume_generation(
    store: &SqliteStateStore,
    mapping: &MappingRecord,
    run: &RunRecord,
    direction: InitPreference,
) -> Result<GenerationRecord, ManagerError> {
    let changed = || {
        resume_state_error(
            mapping,
            "The mapping or its exclusions have changed since first sync stopped.",
        )
    };
    let generation = store
        .get_generation(&run.generation_id)?
        .ok_or_else(changed)?;
    let mut exclusions: BTreeSet<_> = mapping.exclusions.iter().cloned().collect();
    exclusions.extend(archive_staging_filter(&mapping.archive_folders));
    let expected_direction = match direction {
        InitPreference::Path1 => "path1",
        InitPreference::Path2 => "path2",
    };
    if mapping.active_generation_id.is_some()
        || run.mapping_id != mapping.id
        || generation.mapping_id != mapping.id
        || generation.generation_number + 1 != store.next_generation_number(&mapping.id)?
        || generation.initial_direction.as_deref() != Some(expected_direction)
        || generation.config.effective_filters != exclusions
        || generation.config.local_binding != mapping.local_binding
        || generation.config.recovery_policy.max_delete_percent.value()
            != mapping.max_delete_percent
        || generation.fingerprint != generation.config.fingerprint().to_hex()
        || generation.workdir_path != run.workdir_path
        || generation.config.path2 != mapping.remote_endpoint_value
        || generation.config.selected_folder_id != mapping.collection.folder_id
    {
        return Err(changed());
    }
    Ok(generation)
}

fn recovery_change_blocker(
    guard: &SharedState,
    mapping: &MappingRecord,
    has_open_recovery: bool,
) -> Option<&'static str> {
    if guard.shutdown {
        return Some("FolderSync is closing.");
    }
    if has_open_recovery || mapping.state.readiness() == Readiness::RecoveryRequired {
        return Some("Resolve the recovery hold before changing the recovery folder.");
    }
    if mapping.state.execution != Execution::Idle
        || guard.filter_change_running(&mapping.id)
        || guard.preflight_mapping.as_ref() == Some(&mapping.id)
        || guard
            .active_init_attempt
            .as_ref()
            .is_some_and(|(id, _)| *id == mapping.id)
        || guard
            .active_run
            .as_ref()
            .is_some_and(|run| run.mapping_id == mapping.id)
        || guard
            .job_queue
            .iter()
            .any(|job| job.mapping_id == mapping.id)
    {
        return Some("Wait for the current sync to finish.");
    }
    if mapping.active_generation_id.is_none() {
        return Some("Finish first sync before changing the recovery folder.");
    }
    if guard.storage_blocked_mappings.contains(&mapping.id) {
        return Some("Restart FolderSync after resolving the state storage problem.");
    }
    None
}

fn build_snapshot(guard: &SharedState, clock: &dyn Clock) -> Result<StatusSnapshot, ManagerError> {
    build_snapshot_with_scheduling(guard, clock, guard.scheduling_paused)
}

fn build_snapshot_with_scheduling(
    guard: &SharedState,
    clock: &dyn Clock,
    scheduling_paused: bool,
) -> Result<StatusSnapshot, ManagerError> {
    let store = &guard.store;
    let state_dir = store
        .path()
        .parent()
        .expect("database is inside the state directory");
    let mappings = store.list_mappings()?;
    let slots = check_offsets(&mappings);
    let now = clock.now_utc();
    let mut views = Vec::with_capacity(mappings.len());

    let mut archives = Vec::new();
    for mut m in mappings {
        let original_records = guard.archive_originals.get(&m.id);
        let underway = guard
            .archive_progress
            .as_ref()
            .filter(|job| job.mapping_id == m.id);
        let folders = m
            .archive_folders
            .iter()
            .filter(|(_, choice)| choice.origin != ArchiveChoiceOrigin::Declined)
            .map(|(folder, _)| folder)
            .chain(
                original_records
                    .into_iter()
                    .flatten()
                    .map(|item| &item.subfolder),
            )
            .chain(underway.into_iter().map(|item| &item.folder))
            .collect::<BTreeSet<_>>();
        for folder in folders
            .into_iter()
            .filter(|_| m.state.readiness() != Readiness::Unconfigured)
        {
            if let Some(active) = underway.filter(|job| &job.folder == folder) {
                archives.push(active.clone());
                continue;
            }
            let original = original_records
                .and_then(|records| records.iter().find(|record| &record.subfolder == folder));
            let state = if original.is_some() {
                ArchiveState::Complete
            } else if let Some(cause) = guard.archive_problems.get(&m.id) {
                ArchiveState::Failed {
                    cause: cause.clone(),
                }
            } else {
                ArchiveState::Pending
            };
            archives.push(ArchiveStatus {
                mapping_id: m.id.clone(),
                folder: folder.clone(),
                state,
                holding_path: original
                    .filter(|record| record.present)
                    .map(|record| record.path.clone()),
                original_bytes: original
                    .filter(|record| record.present)
                    .map(|record| record.bytes),
            });
        }
        if underway.is_some() && !guard.filter_change_running(&m.id) {
            m.state.execution = if guard.active_init_attempt.is_some() {
                Execution::Running
            } else {
                Execution::Stopping
            };
        }

        let fingerprint = m
            .active_generation_id
            .as_ref()
            .map(|gid| store.get_generation(gid))
            .transpose()?
            .flatten()
            .map(|generation| generation.fingerprint);
        let open_cases = store.list_open_recovery_cases(&m.id)?;
        // Bounded O(1) lookup (`LIMIT 1`) — never reloads all historical runs on snapshot rebuild.
        let latest_run = store.get_latest_run_for_mapping(&m.id)?;
        let unreviewed_conflict_paths = match &m.unreviewed_conflict_run_id {
            Some(rid) => {
                if latest_run.as_ref().is_some_and(|r| &r.id == rid) {
                    latest_run
                        .as_ref()
                        .map(|r| r.conflict_paths.clone())
                        .unwrap_or_default()
                } else {
                    store
                        .get_run(rid)?
                        .map(|r| r.conflict_paths)
                        .unwrap_or_default()
                }
            }
            None => Vec::new(),
        };

        let last_run_summary = match (m.last_run_outcome, m.last_run_completed_at.as_deref()) {
            (Some(outcome), Some(ts)) => {
                let wall = DateTime::parse_from_rfc3339(ts)
                    .ok()
                    .map(|dt| clock.wall_time(dt.with_timezone(&chrono::Utc)))
                    .unwrap_or_else(|| clock.wall_time(clock.now_utc()));
                Some(LastRunSummary {
                    outcome,
                    completed_at: wall,
                })
            }
            _ => None,
        };

        let display_name = m.collection.display_name().to_string();
        let observed_volume = guard.volumes.get(&m.id);
        let mounted = observed_volume.and_then(BoundVolume::mounted);
        let volume_name = mounted
            .map(|volume| volume.display_name.clone())
            .unwrap_or_else(|| m.local_binding.volume_display_name());
        let volume_space = mounted.map(|volume| volume.space);
        let volume_filesystem = mounted.map(|volume| volume.filesystem.clone());
        let volume_kind = m.local_binding.volume.kind;
        let volume_stable_id = m.local_binding.volume.stable_id.clone();
        let mut text = status_text(
            &m.state,
            &display_name,
            &volume_name,
            last_run_summary.as_ref(),
        );
        if !matches!(m.state.execution, Execution::Running | Execution::Stopping)
            && let Some(observed) = observed_volume
            && matches!(
                (m.state.readiness(), observed),
                (
                    Readiness::VolumeUnavailable,
                    BoundVolume::WrongDisk(_) | BoundVolume::Inaccessible(_)
                ) | (
                    Readiness::EndpointChanged,
                    BoundVolume::Moved(_) | BoundVolume::Legacy
                )
            )
        {
            text = observed.message(&m.local_binding);
            if m.state.intent == Intent::Paused {
                text.push_str(" (paused)");
            }
        }
        // Never promise automatic retry while scheduling is disabled (HIGH #11).
        if (!m.scheduling_enabled || scheduling_paused) && text == "Last run failed — will retry"
        {
            text = "Last run failed — retry manually".to_string();
        }
        let resume_run = stopped_first_sync(&m, latest_run.as_ref(), &open_cases);
        let resume_run = if let Some(run) = resume_run
            && let Some(direction) = first_sync_direction(run)
        {
            match resume_generation(store, &m, run, direction) {
                Ok(_) => Some(run),
                Err(ManagerError::InvalidState { .. }) => None,
                Err(err) => return Err(err),
            }
        } else {
            None
        };
        let stopped_first_sync = resume_run.map(|run| StoppedFirstSync {
            files_copied: run
                .files_transferred
                .saturating_add(run.files_already_present),
            total_files: run.first_sync_total_files,
            cause: match run.outcome_kind.as_deref() {
                Some("auth_failure" | "authentication_failure") => Some(
                    SignInFailure::from_stderr(run.outcome_detail.as_deref().unwrap_or_default())
                        .cause()
                        .into(),
                ),
                _ if first_sync_was_stopped(run) => None,
                _ if run.legacy_listing_timeout() => {
                    Some(ManagerError::DriveCommandTimedOut.cause())
                }
                _ => run.outcome_detail.clone(),
            },
        });
        let first_sync_progress = resume_run.map(|run| FirstSyncProgress {
            files_copied: run
                .files_already_present
                .saturating_add(run.files_transferred),
            total_files: run.first_sync_total_files,
            bytes_copied: run.first_sync_bytes_copied,
            total_bytes: run.first_sync_total_bytes,
        });
        let upload_limit_resume_at = latest_run
            .as_ref()
            .filter(|run| {
                run.finished_at.is_some()
                    && open_cases.is_empty()
                    && matches!(
                        m.state.readiness(),
                        Readiness::NeedsInitialization | Readiness::Ready
                    )
                    && m.state.execution == Execution::Idle
            })
            .and_then(|run| run.retry_not_before);
        if upload_limit_resume_at.is_some() {
            text = UPLOAD_LIMIT_STATUS.to_owned();
        } else if let Some(stopped) = &stopped_first_sync
            && m.last_run_outcome != Some(RunOutcome::Stopped)
        {
            text = stopped.status_text();
        }
        let mut actions = available_actions(&m.state);
        if underway.is_some() {
            actions.retain(|action| *action != sync_core::AvailableAction::ForceStop);
        }

        let counters = MappingCounters {
            files_checked: latest_run.as_ref().map(|r| r.files_checked).unwrap_or(0),
            files_transferred: latest_run
                .as_ref()
                .map(|r| r.files_transferred)
                .unwrap_or(0),
            bytes_transferred: latest_run
                .as_ref()
                .map(|r| r.bytes_transferred)
                .unwrap_or(0),
            conflict_count: latest_run.as_ref().map(|r| r.conflict_count).unwrap_or(0),
            open_recovery_cases: open_cases.len() as u64,
        };

        let schedule = guard.schedules.get(&m.id).filter(|schedule| {
            !guard.restart_required
                && !scheduling_paused
                && m.scheduling_enabled
                && m.state.readiness() == Readiness::Ready
                && m.state.intent == Intent::Enabled
                && m.state.execution == Execution::Idle
                && m.active_generation_id.as_ref() == Some(&schedule.generation)
                && !guard.storage_blocked_mappings.contains(&m.id)
        });
        let first_sync_automatic = !guard.restart_required
            && !scheduling_paused
            && m.state.intent == Intent::Enabled
            && m.state.readiness() == Readiness::NeedsInitialization
            && open_cases.is_empty()
            && !guard.storage_blocked_mappings.contains(&m.id);
        let retry_at = if first_sync_automatic && let Some(run) = resume_run {
            first_sync_retry_at(store, run)?
        } else {
            schedule.and_then(Schedule::retry_deadline)
        };
        let stopped = m.last_run_outcome == Some(RunOutcome::Stopped);
        let (next_scheduled_at, change_watch_unavailable_reason) = if let Some(schedule) = schedule
        {
            let (at, reason) = next_scheduled_check(
                guard,
                &m,
                schedule,
                now,
                !open_cases.is_empty(),
                slots.get(&m.id).copied().unwrap_or_default(),
            )?;
            (Some(at), reason)
        } else {
            (None, None)
        };
        let next_poll_at = next_scheduled_at
            .filter(|_| retry_at.is_none())
            .or_else(|| {
                if first_sync_automatic
                    && retry_at.is_none()
                    && m.last_run_outcome == Some(RunOutcome::Stopped)
                {
                    resume_run.and_then(|run| first_sync_next_poll(&m, run))
                } else {
                    None
                }
            });
        let recovery_change_blocker =
            recovery_change_blocker(guard, &m, !open_cases.is_empty()).map(str::to_owned);
        let change_watch = schedule
            .filter(|_| !stopped && guard.live_online && open_cases.is_empty())
            .and_then(|schedule| {
                let drive = guard.drive_watches.get(&m.account_id);
                let local_change = schedule
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.cause == ChangeCause::Local);
                if !change_detection::watch_candidate(guard, &m)
                    || (change_watch_unavailable_reason.is_some()
                        && !local_change
                        && !drive.is_some_and(|drive| drive.is_watching(now)))
                    || schedule.local_checked_at.is_none()
                {
                    return None;
                }
                Some(ChangeWatchSnapshot {
                    pending_at: schedule.pending.as_ref().map(|pending| {
                        schedule
                            .retry_deadline()
                            .unwrap_or_else(|| pending.due_at())
                    }),
                    local_checked_at: schedule.local_checked_at,
                    drive_checked_at: drive.and_then(|drive| drive.last_checked),
                })
            });

        let adoption_pending =
            !guard.filter_change_running(&m.id) && adoption::has_pending(state_dir, &m)?;
        let previous_local_recovery_roots = m
            .previous_local_recovery_roots
            .into_iter()
            .filter(|path| {
                fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
                    && fs::canonicalize(path).is_ok_and(|canonical| canonical == *path)
                    && fs::read_dir(path)
                        .is_ok_and(|mut entries| entries.any(|entry| entry.is_ok()))
            })
            .collect();

        let archive_case = open_cases
            .iter()
            .find(|case| case.reason_kind == filter_change::ARCHIVE_HOLD);
        let drive_feed_error = guard.drive_feed_errors.get(&m.account_id).cloned();
        views.push(MappingStatusSnapshot {
            adoption_pending,
            archive_move_held: archive_case.is_some(),
            archive_move_cause: archive_case.map(|case| case.cause.clone()),
            filter_migration_held: open_cases
                .iter()
                .any(|case| case.reason_kind == FILTER_MIGRATION_HOLD),
            filter_migration_phase: guard
                .active_filter_change
                .as_ref()
                .filter(|active| active.mapping_id == m.id && !active.archive)
                .map(|active| active.phase)
                .or_else(|| {
                    guard.job_queue.iter().find_map(|job| match &job.kind {
                        QueuedJobKind::FilterChange(change)
                            if job.mapping_id == m.id
                                && !matches!(change, FilterJob::Archive { .. }) =>
                        {
                            Some(change.phase())
                        }
                        _ => None,
                    })
                }),
            id: m.id,
            display_name,
            account_id: m.account_id,
            collection_display_path: m.collection.display_path,
            collection_folder_id: m.collection.folder_id,
            local_root: m.local_binding.resolved_path(),
            volume_name,
            volume_kind,
            volume_stable_id,
            volume_space,
            volume_filesystem,
            readiness: m.state.readiness(),
            execution: m.state.execution,
            intent: m.state.intent,
            scheduling_enabled: m.scheduling_enabled,
            schedule_interval_secs: m.schedule_interval_secs,
            next_poll_at,
            retry_at,
            upload_limit_resume_at,
            change_watch,
            change_watch_unavailable_reason: change_watch_unavailable_reason.map(str::to_owned),
            drive_feed_error,
            active_generation_id: m.active_generation_id,
            active_generation_fingerprint: fingerprint,
            last_run_id: m.last_run_id,
            last_run_outcome: m.last_run_outcome,
            last_run_completed_at: m.last_run_completed_at,
            last_run_summary: m.last_run_summary_text,
            stopped_first_sync,
            first_sync_progress,
            recovery_run_id: archive_case
                .or_else(|| open_cases.first())
                .and_then(|case| case.run_id.clone()),
            unreviewed_conflict_run_id: m.unreviewed_conflict_run_id,
            unreviewed_conflict_paths,
            exclusions: m.exclusions,
            counters,
            available_actions: actions,
            status_text: text,
            local_recovery_root: m.local_recovery_root,
            previous_local_recovery_roots,
            recovery_change_blocker,
            cloud_recovery_path: m.cloud_recovery_path,
            archived_originals_root: m.archived_originals_root,
        });
    }

    Ok(StatusSnapshot {
        sequence: guard.snapshot_seq,
        generated_at: clock.now_rfc3339(),
        active_job_mapping_id: guard
            .active_run
            .as_ref()
            .map(|run| run.mapping_id.clone())
            .or_else(|| {
                guard
                    .active_filter_change
                    .as_ref()
                    .map(|job| job.mapping_id.clone())
            })
            .or_else(|| {
                guard
                    .archive_progress
                    .as_ref()
                    .map(|archive| archive.mapping_id.clone())
            }),
        restart_required: guard.restart_required,
        checking_folders: (guard.active_live_poll.is_some() && !guard.job_queue.is_empty())
            || guard
                .active_run
                .as_ref()
                .is_some_and(|run| run.stopper.is_none() && !run.stop_requested),
        queue_order: guard
            .job_queue
            .iter()
            .map(|job| job.mapping_id.clone())
            .collect(),
        scheduling_paused,
        bandwidth_limit_mib_s: guard.bandwidth_limit_mib_s,
        active_bandwidth_limit_mib_s: guard
            .active_run
            .as_ref()
            .and_then(|run| run.bandwidth_limit_mib_s),
        default_recovery_folder: guard
            .default_recovery_folder
            .as_ref()
            .map(|(path, _)| path.clone()),
        mappings: views,
        folder_sizes: guard.folder_sizes.values().cloned().collect(),
        archives,
    })
}

/// Rebuilds and publishes the immutable `StatusSnapshot`, treating Finder
/// `status.json` write errors as non-fatal logged warnings (HIGH #9).
fn publish_updated_snapshot(
    inner: &ManagerInner,
    guard: &mut SharedState,
) -> Result<Arc<StatusSnapshot>, ManagerError> {
    publish_snapshot(inner, guard, true)
}

fn publish_snapshot(
    inner: &ManagerInner,
    guard: &mut SharedState,
    update_finder: bool,
) -> Result<Arc<StatusSnapshot>, ManagerError> {
    let snap = build_snapshot(guard, inner.clock.as_ref())?;
    Ok(publish_built_snapshot(inner, guard, snap, update_finder))
}

fn publish_built_snapshot(
    inner: &ManagerInner,
    guard: &mut SharedState,
    mut snap: StatusSnapshot,
    update_finder: bool,
) -> Arc<StatusSnapshot> {
    guard.snapshot_seq += 1;
    snap.sequence = guard.snapshot_seq;
    guard.last_space_snapshot = inner.clock.now_utc();
    let snap = Arc::new(snap);
    guard.latest_snapshot = Arc::clone(&snap);
    inner.event_bus.publish_snapshot(Arc::clone(&snap));
    inner
        .event_bus
        .publish_event(ManagerEvent::SnapshotUpdated {
            sequence: snap.sequence,
            timestamp: snap.generated_at.clone(),
        });
    if update_finder && let Err(err) = inner.finder_writer.write_snapshot(&snap) {
        eprintln!("Warning: failed to publish Finder status.json: {err}");
    }
    snap
}

fn drive_mapping_paths(
    drive: &LockedDrive<'_>,
    collection: &CloudCollection,
) -> (RemoteEndpoint, String) {
    let remote = drive.account.remote_name.clone();
    let recovery = format!("{remote}:Recovery/{}", collection.folder_id);
    (
        RemoteEndpoint::DriveRemote {
            remote,
            path: collection.display_path.clone(),
        },
        recovery,
    )
}

fn drive_mapping_configuration_matches(
    drive: &LockedDrive<'_>,
    mapping: &MappingRecord,
    frozen_root: &str,
) -> Result<(), ManagerError> {
    let (endpoint, recovery) = drive_mapping_paths(drive, &mapping.collection);
    let (kind, value) = endpoint.to_db_cols();
    if drive.account.remote_root_folder_id != frozen_root
        || mapping.remote_endpoint_kind != kind
        || mapping.remote_endpoint_value != value
        || mapping.cloud_recovery_path != recovery
        || mapping.collection.ancestor_ids.is_empty()
    {
        return Err(ManagerError::PreflightRejected {
            cause: "The saved Drive account, collection or recovery path has changed.".into(),
            next_step: "Review the account and collection selected for this mapping.".into(),
        });
    }
    Ok(())
}

fn drive_recovery_directory(
    drive: &LockedDrive<'_>,
    mapping: &MappingRecord,
    create: bool,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<String, AccountError> {
    validate_drive_folder_id(&mapping.collection.folder_id)?;
    validate_safe_path_id("device_id", mapping.device_id.as_str())?;
    let mut parent = String::new();
    for name in [
        "Recovery",
        mapping.collection.folder_id.as_str(),
        mapping.device_id.as_str(),
    ] {
        let path = if parent.is_empty() {
            name.to_owned()
        } else {
            format!("{parent}/{name}")
        };
        let inspect = || -> Result<bool, AccountError> {
            let entries = drive.request.list_entries(&parent, false, &drive.runner)?;
            let mut matches = entries
                .iter()
                .filter(|entry| entry.name.eq_ignore_ascii_case(name));
            match (matches.next(), matches.next()) {
                (None, _) => Ok(false),
                (Some(entry), None)
                    if entry.name == name
                        && entry.path == name
                        && entry.is_dir
                        && entry.id.as_ref().is_none_or(|id| {
                            id != &mapping.collection.folder_id
                                && !mapping.collection.ancestor_ids.contains(id)
                        }) =>
                {
                    Ok(true)
                }
                _ => Err(ManagerError::PreflightRejected {
                    cause: format!(
                        "The Drive recovery folder `{path}` is ambiguous or overlaps a synced folder."
                    ),
                    next_step: "Review the Recovery folder under the shared parent.".into(),
                }.into()),
            }
        };
        let mut present = inspect()?;
        if !present && create && !is_cancelled() {
            drive.request.mkdir(&path, &drive.runner)?;
            present = inspect()?;
        }
        if !present {
            return Err(ManagerError::PreflightRejected {
                cause: format!("The Drive recovery folder `{path}` is unavailable."),
                next_step: "Check access to the Recovery folder under the shared parent.".into(),
            }
            .into());
        }
        parent = path;
    }
    Ok(parent)
}

fn validate_mapping_collections(
    existing: &[MappingRecord],
    account_id: &AccountId,
    collection: &CloudCollection,
    device_id: &DeviceId,
    drive: bool,
) -> Result<(), ManagerError> {
    let candidate = DeviceCloudCollection {
        device_id: device_id.clone(),
        collection: collection.clone(),
    };
    let mut account_collections = vec![candidate.clone()];
    for mapping in existing {
        let assignment = DeviceCloudCollection {
            device_id: mapping.device_id.clone(),
            collection: mapping.collection.clone(),
        };
        if &mapping.account_id == account_id {
            account_collections.push(assignment);
        } else if drive && mapping.remote_endpoint_kind == "drive_remote" {
            validate_cloud_collection_identity_pair(&candidate, &assignment)?;
        }
    }
    validate_cloud_collections(&account_collections).map_err(ManagerError::ValidationList)
}

#[derive(Debug, Clone, Copy)]
struct RunInventory {
    files: u64,
    bytes: u64,
}

impl RunInventory {
    fn from_source(
        direction: InitPreference,
        local: &EndpointInventory,
        remote: &EndpointInventory,
    ) -> Self {
        let source = match direction {
            InitPreference::Path1 => local,
            InitPreference::Path2 => remote,
        };
        Self {
            files: source.file_count as u64,
            bytes: source.total_bytes,
        }
    }
}

struct InitPreflightOutput {
    direction: InitPreference,
    expected: RunInventory,
    gen_record: GenerationRecord,
}

#[derive(Clone, Copy)]
enum InitialSetup<'a> {
    Directional(Option<InitPreference>, &'a ProcessControl),
    Adoption(&'a ProcessControl),
}

impl<'a> InitialSetup<'a> {
    fn control(self) -> &'a ProcessControl {
        match self {
            Self::Directional(_, control) | Self::Adoption(control) => control,
        }
    }

    fn direction(
        self,
        mapping_id: &MappingId,
        local: &EndpointInventory,
        remote: &EndpointInventory,
    ) -> Result<InitPreference, ManagerError> {
        match self {
            Self::Directional(expected, _) => {
                decide_init_direction(mapping_id, local, remote, expected)
            }
            Self::Adoption(_) => Ok(InitPreference::Path1),
        }
    }
}

fn record_local_name_renames(
    inner: &ManagerInner,
    mapping_id: &MappingId,
    root: &Path,
    exclusions: &BTreeSet<String>,
    proposed: Option<&BTreeSet<String>>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<NameRenameBatch>, ManagerError> {
    let batch = name_transaction::apply_with_filters(
        root,
        &inner.state_dir,
        mapping_id,
        exclusions,
        proposed,
        cancelled,
    )?;
    if batch.is_some() {
        inner
            .event_bus
            .publish_event(ManagerEvent::NameRenamesRecorded {
                mapping_id: mapping_id.clone(),
            });
    }
    Ok(batch)
}

fn check_name_rename_failures(batch: Option<NameRenameBatch>) -> Result<(), ManagerError> {
    if let Some(failure) = batch.as_ref().and_then(|batch| batch.failures.first()) {
        return Err(ManagerError::PreflightRejected {
            cause: failure.clone(),
            next_step: "Review the name changes in mapping details and try again.".to_owned(),
        });
    }
    Ok(())
}

fn skip_renamed_archive_roots(
    inner: &ManagerInner,
    mapping: &mut MappingRecord,
    renames: &[NameRename],
) -> Result<(), ManagerError> {
    if !mapping
        .archive_folders
        .keys()
        .any(|folder| archive_root_will_be_renamed(folder, renames))
    {
        return Ok(());
    }
    let guard = inner.state.lock().unwrap();
    let mut current = lookup_mapping(&guard.store, &mapping.id)?;
    let originals = guard.archive_originals.get(&mapping.id);
    current.archive_folders.retain(|folder, _| {
        !archive_root_will_be_renamed(folder, renames)
            || originals
                .is_some_and(|originals| originals.iter().any(|item| &item.subfolder == folder))
    });
    if !has_selected_archives(&current.archive_folders) {
        current.archived_originals_root = None;
    }
    guard.store.update_mapping_draft(&current)?;
    mapping.archive_folders = current.archive_folders;
    mapping.archived_originals_root = current.archived_originals_root;
    Ok(())
}

fn preflight_drive_inventory(
    drive: &LockedDrive<'_>,
    collection: &CloudCollection,
    exclusions: &BTreeSet<String>,
) -> Result<(EndpointInventory, Option<Vec<u8>>), ManagerError> {
    let (remote, marker) = inspect_drive_endpoint(drive, collection, exclusions)?;
    if let Some(cause) = remote.name_findings.first() {
        return Err(ManagerError::PreflightRejected {
            cause: cause.clone(),
            next_step: remote
                .first_name_finding_next_step
                .filter(|step| step != DRIVE_RENAME_NEXT_STEP)
                .unwrap_or_default(),
        });
    }
    Ok((
        EndpointInventory {
            root: remote.root,
            classification: remote.classification,
            item_count: remote.all_items_count,
            has_valid_marker: remote.has_valid_marker,
            file_count: remote.file_count,
            total_bytes: remote.total_bytes,
        },
        marker,
    ))
}

fn initialization_drive<'a>(
    inner: &'a ManagerInner,
    account: &AccountRecord,
    control: &'a ProcessControl,
    queued_lock: Option<&'a AccountConfigLock>,
) -> Result<LockedDrive<'a>, ManagerError> {
    match queued_lock {
        Some(lock) => inner
            .accounts
            .locked_drive_while_held(&account.id, control, lock),
        None => inner.accounts.locked_drive(&account.id, control),
    }
    .map(|drive| drive.with_command_timeouts(control, DRIVE_COMMAND_TIMEOUT))
    .map_err(drive_error)
}

/// Runs initialization preflight (layout validation, recursive endpoint inventory,
/// engine metadata qualification, recovery dir creation, marker setup, and frozen
/// generation artifacts) strictly WITHOUT holding `inner.state` mutex.
///
/// Checks `is_cancelled()` before every mutating side effect (recovery dirs,
/// markers, workdir, `filters.txt`) so a cancelled attempt never writes after Stop (HIGH #5).
fn run_init_preflight_unlocked(
    inner: &ManagerInner,
    mapping: &MappingRecord,
    (account, queued_lock): (&AccountRecord, Option<&AccountConfigLock>),
    all_mappings: &[MappingRecord],
    gen_num: i64,
    setup: InitialSetup<'_>,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Option<InitPreflightOutput>, ManagerError> {
    if is_cancelled() {
        return Ok(None);
    }
    let verify_local_disk = || -> Result<(), ManagerError> {
        let observed = observe_binding(inner.volume_probe.as_ref(), &mapping.local_binding);
        let volume = observed.check(&mapping.id, &mapping.local_binding)?;
        require_free_space(&volume.display_name, volume.space.free_bytes)
    };
    verify_local_disk()?;
    let canonical_local = validate_local_binding(&mapping.local_binding, &StdPathResolver)?;
    validate_complete_layout(
        all_mappings,
        None,
        &inner.state_dir,
        inner.finder_writer.dir(),
    )?;

    let other_mappings: Vec<_> = all_mappings
        .iter()
        .filter(|other| other.id != mapping.id)
        .cloned()
        .collect();
    validate_mapping_collections(
        &other_mappings,
        &mapping.account_id,
        &mapping.collection,
        &mapping.device_id,
        mapping.remote_endpoint_kind == "drive_remote",
    )?;

    let mut effective_filters: BTreeSet<String> = mapping.exclusions.iter().cloned().collect();
    effective_filters.extend(archive_staging_filter(&mapping.archive_folders));

    let mut gen_num = gen_num;
    let mapping_dir = inner.state_dir.join("mappings").join(mapping.id.as_str());
    let raw_gen_dir = loop {
        let candidate = mapping_dir.join(format!("generation-{gen_num}"));
        reject_symlinks_under_root("generation", &inner.state_dir, &candidate)?;
        match fs::symlink_metadata(&candidate) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => break candidate,
            Ok(meta) if meta.is_dir() => {
                for leaf in ["bisync", "filters.txt", "volume-binding"] {
                    reject_symlinks_under_root(leaf, &inner.state_dir, &candidate.join(leaf))?;
                }
                gen_num += 1;
            }
            other => {
                return Err(ManagerError::Io {
                    cause: format!(
                        "Unable to use setup generation path `{}`: {other:?}",
                        candidate.display()
                    ),
                    next_step: "Inspect the private state directory before trying again."
                        .to_owned(),
                });
            }
        }
    };
    let gen_id = GenerationId::new(format!("{}-gen-{gen_num}", mapping.id));
    let raw_workdir_path = raw_gen_dir.join("bisync");
    let raw_filters_file_path = raw_gen_dir.join("filters.txt");
    reject_symlinks_under_root("workdir_path", &inner.state_dir, &raw_workdir_path)?;
    reject_symlinks_under_root("filters_file", &inner.state_dir, &raw_filters_file_path)?;

    let remote_ep = RemoteEndpoint::from_db_cols(
        &mapping.remote_endpoint_kind,
        &mapping.remote_endpoint_value,
    )?;
    if is_cancelled() {
        return Ok(None);
    }
    if has_selected_archives(&mapping.archive_folders) {
        setup_archive_journal(&inner.state_dir, mapping).recover(&canonical_local)?;
    }
    let mut mapping = mapping.clone();
    let preview = inspect_mapping_local_inventory(
        &canonical_local,
        &mapping.collection,
        &effective_filters,
        true,
    )?;
    if !preview.name_renames.is_empty() {
        let renames = preview.name_renames.clone();
        let local = checked_local_inventory(preview)?;
        let remote = match &remote_ep {
            RemoteEndpoint::LocalDir(root) => {
                inspect_local_endpoint(root, &mapping.collection, &effective_filters)?
            }
            RemoteEndpoint::DriveRemote { .. } => {
                let drive = initialization_drive(inner, account, setup.control(), queued_lock)?;
                drive_mapping_configuration_matches(
                    &drive,
                    &mapping,
                    &account.remote_root_folder_id,
                )?;
                drive
                    .verify_collection(&mapping.collection)
                    .map_err(drive_error)?;
                preflight_drive_inventory(&drive, &mapping.collection, &effective_filters)?.0
            }
            RemoteEndpoint::OtherRemote { .. } => {
                return Err(ManagerError::PreflightRejected {
                    cause: "This remote does not support first sync.".into(),
                    next_step: "Choose a supported Drive account.".into(),
                });
            }
        };
        setup.direction(&mapping.id, &local, &remote)?;
        inner.launcher.engine_metadata()?;
        verify_local_disk()?;
        if is_cancelled() {
            return Ok(None);
        }
        if has_selected_archives(&mapping.archive_folders) {
            let originals = setup_archive_journal(&inner.state_dir, &mapping).originals()?;
            let mut estimate = 0_u64;
            for (folder, choice) in &mapping.archive_folders {
                if choice.origin == ArchiveChoiceOrigin::Declined
                    || archive_root_will_be_renamed(folder, &renames)
                    || originals.iter().any(|item| item.subfolder == *folder)
                {
                    continue;
                }
                let repairs = ArchiveNameRepairs::for_folder(folder, &renames);
                let inputs = archive_inputs_with_repairs(
                    &canonical_local,
                    folder,
                    &effective_filters,
                    &repairs,
                    is_cancelled,
                )?;
                estimate = estimate.saturating_add(estimated_zip_size(&inputs.files));
            }
            if estimate > 0 {
                let observed = observe_binding(inner.volume_probe.as_ref(), &mapping.local_binding);
                let volume = observed.check(&mapping.id, &mapping.local_binding)?;
                crate::archive_transaction::check_space(
                    &canonical_local,
                    estimate,
                    &volume.display_name,
                )?;
            }
        }
        // Nested repairs were projected into the reviewed archive fingerprint.
        // A renamed top-level source still needs a fresh selection.
        skip_renamed_archive_roots(inner, &mut mapping, &renames)?;
    }
    check_name_rename_failures(record_local_name_renames(
        inner,
        &mapping.id,
        &canonical_local,
        &effective_filters,
        None,
        is_cancelled,
    )?)?;
    if is_cancelled() {
        return Ok(None);
    }
    effective_filters = mapping.exclusions.iter().cloned().collect();
    effective_filters.extend(archive_staging_filter(&mapping.archive_folders));
    let mapping = &mapping;
    if has_selected_archives(&mapping.archive_folders) {
        let InitialSetup::Directional(expected_direction, control) = setup else {
            return Err(adoption::invalid_archives());
        };
        prepare_confirmed_archives(
            inner,
            mapping,
            (account, queued_lock),
            all_mappings,
            &canonical_local,
            &remote_ep,
            &effective_filters,
            expected_direction,
            control,
            is_cancelled,
        )?;
        if is_cancelled() {
            return Ok(None);
        }
    }
    // Inventory the final tree after the ZIPs have replaced the original folders.
    let (direction, engine_meta, expected) = match &remote_ep {
        RemoteEndpoint::LocalDir(remote_root) => {
            let local_inv = checked_local_inventory(inspect_mapping_local_inventory(
                &canonical_local,
                &mapping.collection,
                &effective_filters,
                false,
            )?)?;
            if is_cancelled() {
                return Ok(None);
            }
            let remote_inv =
                inspect_local_endpoint(remote_root, &mapping.collection, &effective_filters)?;
            let dir = setup.direction(&mapping.id, &local_inv, &remote_inv)?;

            // Qualify engine metadata BEFORE mutating endpoints (creating recovery dirs/markers).
            let engine_meta = inner.launcher.engine_metadata()?;
            if is_cancelled() {
                return Ok(None);
            }

            verify_local_disk()?;
            writable_directory_space(&canonical_local)?;
            writable_directory_space(remote_root)?;
            ensure_local_recovery_root(
                inner.volume_probe.as_ref(),
                &mapping.local_recovery_root,
                None,
            )?;
            let remote_recovery_dir = PathBuf::from(&mapping.cloud_recovery_path);
            fs::create_dir_all(&remote_recovery_dir).map_err(|err| ManagerError::Io {
                cause: format!(
                    "Failed to create remote recovery directory `{}`: {err}.",
                    remote_recovery_dir.display()
                ),
                next_step: "Verify permissions on the remote recovery path and retry.".to_string(),
            })?;
            if is_cancelled() {
                return Ok(None);
            }
            verify_local_disk()?;
            verify_recovery_root(inner.volume_probe.as_ref(), &mapping.local_recovery_root)?;
            verify_recovery_root(inner.volume_probe.as_ref(), &remote_recovery_dir)?;
            establish_local_pair_markers(
                &canonical_local,
                remote_root,
                &local_inv,
                &remote_inv,
                &mapping.collection,
            )?;
            (
                dir,
                engine_meta,
                RunInventory::from_source(dir, &local_inv, &remote_inv),
            )
        }
        RemoteEndpoint::DriveRemote { .. } => {
            let drive = initialization_drive(inner, account, setup.control(), queued_lock)?;
            drive_mapping_configuration_matches(&drive, mapping, &account.remote_root_folder_id)?;
            drive
                .verify_collection(&mapping.collection)
                .map_err(drive_error)?;
            let local_inv = checked_local_inventory(inspect_mapping_local_inventory(
                &canonical_local,
                &mapping.collection,
                &effective_filters,
                false,
            )?)?;
            let (remote_inv, marker) =
                preflight_drive_inventory(&drive, &mapping.collection, &effective_filters)?;
            let direction = setup.direction(&mapping.id, &local_inv, &remote_inv)?;
            let engine_meta = inner.launcher.engine_metadata()?;
            if is_cancelled() {
                return Ok(None);
            }

            verify_local_disk()?;
            writable_directory_space(&canonical_local)?;
            ensure_local_recovery_root(
                inner.volume_probe.as_ref(),
                &mapping.local_recovery_root,
                None,
            )?;
            let recovery = drive_recovery_directory(&drive, mapping, true, is_cancelled)
                .map_err(drive_error)?;
            if is_cancelled() {
                return Ok(None);
            }
            // Check path-addressed identity again before touching the endpoints.
            drive
                .verify_collection(&mapping.collection)
                .map_err(drive_error)?;
            establish_drive_marker(
                &drive,
                &mapping.collection,
                &local_inv,
                marker,
                &recovery,
                is_cancelled,
            )?;
            (
                direction,
                engine_meta,
                RunInventory::from_source(direction, &local_inv, &remote_inv),
            )
        }
        RemoteEndpoint::OtherRemote { .. } => {
            return Err(ManagerError::PreflightRejected {
                cause: "This remote does not support first sync.".into(),
                next_step: "Choose a supported Drive account.".into(),
            });
        }
    };

    if is_cancelled() {
        return Ok(None);
    }

    ensure_private_dir_under("mapping", &inner.state_dir, &mapping_dir)?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&raw_gen_dir)
        .map_err(|err| ManagerError::Io {
            cause: format!(
                "Failed to reserve setup generation `{}`: {err}",
                raw_gen_dir.display()
            ),
            next_step: "Check the FolderSync state directory and try again.".to_owned(),
        })?;
    let workdir_path =
        ensure_private_dir_under("workdir_path", &inner.state_dir, &raw_workdir_path)?;
    let filters_file_path =
        reject_symlinks_under_root("filters_file", &inner.state_dir, &raw_filters_file_path)?;
    let write_filters = || -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&filters_file_path)?;
        file.write_all(render_filters_file(&effective_filters).as_bytes())?;
        file.sync_all()
    };
    write_filters().map_err(|err| ManagerError::Io {
        cause: format!("Failed to freeze setup filters: {err}"),
        next_step: "Check the FolderSync state directory and try again.".to_owned(),
    })?;

    let config_gen = ConfigGeneration {
        path1: canonical_local,
        path2: remote_ep.path2_string(),
        remote_root_folder_id: account.remote_root_folder_id.clone(),
        selected_folder_id: mapping.collection.folder_id.clone(),
        local_binding: mapping.local_binding.clone(),
        effective_filters,
        compare_policy: ComparePolicy::SizeModtime,
        supported_types: SupportedTypesPolicy::default(),
        conflict_policy: ConflictPolicy::default(),
        recovery_policy: RecoveryPolicy {
            keep_recovery_copies: true,
            max_delete_percent: MaxDeletePercent::new(mapping.max_delete_percent)?,
        },
        engine_compatibility: EngineCompatibility {
            engine_name: "rclone".to_string(),
            engine_version: engine_meta.version,
            profile_version: ENGINE_PROFILE_VERSION.to_string(),
        },
    };
    let fingerprint = config_gen.fingerprint().to_hex();
    let initial_direction = match direction {
        InitPreference::Path1 => "path1".to_string(),
        InitPreference::Path2 => "path2".to_string(),
    };
    let now = inner.clock.now_rfc3339();
    let gen_record = GenerationRecord {
        id: gen_id,
        mapping_id: mapping.id.clone(),
        generation_number: gen_num,
        fingerprint,
        config: config_gen,
        initial_direction: Some(initial_direction),
        workdir_path,
        filters_file_path,
        created_at: now,
    };

    Ok(Some(InitPreflightOutput {
        direction,
        expected,
        gen_record,
    }))
}

fn collect_recovery_files_readonly(
    root: &Path,
    side: RecoveryCopySide,
    out: &mut Vec<RecoveryCopyEntry>,
) -> Result<(), ManagerError> {
    fn walk(
        base: &Path,
        dir: &Path,
        side: RecoveryCopySide,
        out: &mut Vec<RecoveryCopyEntry>,
    ) -> Result<(), ManagerError> {
        let entries = fs::read_dir(dir).map_err(|err| ManagerError::Io {
            cause: format!("Could not read recovery folder `{}`: {err}.", dir.display()),
            next_step: "Check permissions on the recovery folder and try again.".to_string(),
        })?;
        for entry in entries {
            let entry = entry.map_err(|err| ManagerError::Io {
                cause: format!(
                    "Could not read recovery folder entry in `{}`: {err}.",
                    dir.display()
                ),
                next_step: "Check permissions on the recovery folder and try again.".to_string(),
            })?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|err| ManagerError::Io {
                cause: format!(
                    "Could not inspect recovery copy `{}`: {err}.",
                    path.display()
                ),
                next_step: "Check permissions on the recovery folder and try again.".to_string(),
            })?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                walk(base, &path, side, out)?;
            } else if meta.is_file()
                && let Ok(rel) = path.strip_prefix(base)
            {
                out.push(RecoveryCopyEntry {
                    side,
                    relative_path: rel.to_string_lossy().replace('\\', "/"),
                    full_path: path,
                    size_bytes: meta.len(),
                });
            }
        }
        Ok(())
    }

    match fs::symlink_metadata(root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(ManagerError::PreflightRejected {
                    cause: format!(
                        "Recovery folder `{}` is a symbolic link or not an ordinary directory.",
                        root.display()
                    ),
                    next_step: "Check the recovery folder on disk before copying files."
                        .to_string(),
                });
            }
            walk(root, root, side, out)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ManagerError::Io {
            cause: format!(
                "Could not inspect recovery folder `{}`: {err}.",
                root.display()
            ),
            next_step: "Check permissions on the recovery folder and try again.".to_string(),
        }),
    }
}

struct InitPreflightClaim {
    attempt_id: u64,
    mapping: MappingRecord,
    account: AccountRecord,
    all_mappings: Vec<MappingRecord>,
    gen_num: i64,
    expected_direction: Option<InitPreference>,
}

type QueuedAccountLock = Result<Option<AccountConfigLock>, AccountError>;

fn open_queued_drive<'a>(
    inner: &'a ManagerInner,
    id: &AccountId,
    control: &'a ProcessControl,
    lock: QueuedAccountLock,
) -> Result<LockedDrive<'a>, AccountError> {
    match lock? {
        Some(lock) => inner.accounts.locked_drive_with_lock(id, control, lock),
        None => inner.accounts.locked_drive(id, control),
    }
}

enum DequeueOutcome {
    Shutdown,
    Skip,
    Prepared(Box<PreparedRun>, bool, QueuedAccountLock),
    CheckUnchanged(QueuedJob, ProcessControl),
    InitPreflight(Box<InitPreflightClaim>, QueuedAccountLock),
    FilterChange(MappingId, FilterJob, ProcessControl, QueuedAccountLock),
}

fn worker_loop(inner: Arc<ManagerInner>) {
    let mut last_heartbeat = Instant::now();
    let mut last_check_ticket = None;
    loop {
        // Atomic dequeue -> eligibility recheck -> pre-spawn DB row -> active_run claim
        // all under ONE mutex acquisition (HIGH #5).
        let outcome = {
            let mut guard = inner.state.lock().unwrap();
            while !guard.shutdown
                && (guard.job_queue.is_empty()
                    || guard.preflight_mapping.is_some()
                    || guard.active_live_poll.is_some())
            {
                if let Some(heartbeat) = inner.finder_heartbeat_interval {
                    let remaining = heartbeat.saturating_sub(last_heartbeat.elapsed());
                    guard = inner.worker_cv.wait_timeout(guard, remaining).unwrap().0;
                    if !guard.shutdown
                        && (guard.job_queue.is_empty()
                            || guard.preflight_mapping.is_some()
                            || guard.active_live_poll.is_some())
                        && last_heartbeat.elapsed() >= heartbeat
                    {
                        // Refresh Finder status.json generated_at periodically so idle running
                        // apps never trip the 5-minute TTL (HIGH #12).
                        let mut refreshed = (*guard.latest_snapshot).clone();
                        refreshed.generated_at = inner.clock.now_rfc3339();
                        let refreshed = Arc::new(refreshed);
                        guard.latest_snapshot = Arc::clone(&refreshed);
                        if let Err(err) = inner.finder_writer.write_snapshot(&refreshed) {
                            eprintln!("Warning: failed Finder heartbeat status.json write: {err}");
                        }
                        last_heartbeat = Instant::now();
                    }
                } else {
                    guard = inner.worker_cv.wait(guard).unwrap();
                }
            }
            if guard.shutdown {
                DequeueOutcome::Shutdown
            } else if let Err(error) = require_current_engine(&inner, &mut guard) {
                // Includes already queued manual and scheduled work. Return it to
                // Idle before any engine probe, run row or workdir mutation.
                if !matches!(error, ManagerError::Engine { .. }) {
                    eprintln!("Could not publish the restart request: {error}");
                }
                while let Some(job) = guard.job_queue.pop_front() {
                    if let Err(err) = cancel_queued_job(&inner, &mut guard, &job.mapping_id) {
                        record_terminal_db_error_locked(&mut guard, &job.mapping_id, err);
                    }
                }
                inner.idle_cv.notify_all();
                DequeueOutcome::Skip
            } else if let Some(job) = guard.job_queue.front()
                && job.automatic
                && !job.is_follow_up
                && !guard.scheduling_paused
                && guard.offline_since.is_none()
                && last_check_ticket != Some(job.ticket)
                && matches!(
                    &job.kind,
                    QueuedJobKind::Prepared {
                        mode: RunMode::Normal,
                        first_sync: None,
                        ..
                    }
                )
                && guard
                    .skip_baselines
                    .get(&job.mapping_id)
                    .is_some_and(|baseline| !baseline.full_due(inner.clock.now_utc()))
            {
                let job = job.clone();
                let control =
                    ProcessControl::with_timeout(change_detection::UNCHANGED_CHECK_TIMEOUT);
                guard.active_unchanged_check = Some((job.mapping_id.clone(), control.clone()));
                guard.worker_busy = true;
                DequeueOutcome::CheckUnchanged(job, control)
            } else if let Some(job) = guard.job_queue.front() {
                let account = guard.store.get_mapping(&job.mapping_id).map(|mapping| {
                    mapping
                        .filter(|m| m.remote_endpoint_kind == "drive_remote")
                        .map(|m| m.account_id)
                });
                let offline_drive = !guard.live_online
                    && guard.offline_since.is_some()
                    && account.as_ref().is_ok_and(Option::is_some);
                if job.automatic && (guard.scheduling_paused || offline_drive) {
                    let job = guard.job_queue.pop_front().unwrap();
                    if let Err(err) = cancel_queued_job(&inner, &mut guard, &job.mapping_id) {
                        record_terminal_db_error_locked(&mut guard, &job.mapping_id, err);
                    }
                    inner.idle_cv.notify_all();
                    continue;
                }
                let lock = match account {
                    Ok(Some(id)) => {
                        let lock = inner.accounts.try_queued_account_lock(&id);
                        if matches!(lock, Ok(None)) {
                            // An in-process operation owns the account. Keep the ticket at
                            // the front, without creating a run or holding the state mutex.
                            // Recheck the queue after waking so Stop and priority still work.
                            drop(
                                inner
                                    .worker_cv
                                    .wait_timeout(guard, Duration::from_millis(100))
                                    .unwrap(),
                            );
                            continue;
                        }
                        lock
                    }
                    Ok(None) => Ok(None),
                    Err(error) => Err(error.into()),
                };
                let job = guard.job_queue.pop_front().unwrap();
                let admission_cause = job.admission_cause(&guard);
                match &job.kind {
                    QueuedJobKind::FilterChange(change) => {
                        let control = ProcessControl::default();
                        guard.active_filter_change = Some(ActiveFilterChange {
                            mapping_id: job.mapping_id.clone(),
                            control: control.clone(),
                            phase: change.phase(),
                            archive: matches!(change, FilterJob::Archive { .. }),
                            adoption: matches!(change, FilterJob::Adopt { .. }),
                            admission_cause,
                        });
                        guard.worker_busy = true;
                        DequeueOutcome::FilterChange(job.mapping_id, change.clone(), control, lock)
                    }
                    QueuedJobKind::Prepared {
                        generation_id,
                        mode,
                        first_sync,
                    } => {
                        match claim_and_prepare_locked(
                            &inner,
                            &mut guard,
                            &job.mapping_id,
                            generation_id,
                            *mode,
                            first_sync.as_ref(),
                            admission_cause,
                        ) {
                            Ok(Some(mut prepared)) => {
                                prepared.change_cause = job.change_cause;
                                prepared.is_follow_up = job.is_follow_up;
                                guard.worker_busy = true;
                                if prepared.mapping.remote_endpoint_kind == "drive_remote"
                                    && let Err(err) = publish_updated_snapshot(&inner, &mut guard)
                                {
                                    eprintln!("Could not publish folder checks: {err}");
                                }
                                DequeueOutcome::Prepared(Box::new(prepared), job.automatic, lock)
                            }
                            Ok(None) => {
                                if guard.active_run.is_none() && guard.job_queue.is_empty() {
                                    inner.idle_cv.notify_all();
                                }
                                DequeueOutcome::Skip
                            }
                            Err(err) => {
                                record_prepare_failure_locked(
                                    &inner,
                                    &mut guard,
                                    &job.mapping_id,
                                    err,
                                );
                                if guard.active_run.is_none() && guard.job_queue.is_empty() {
                                    inner.idle_cv.notify_all();
                                }
                                DequeueOutcome::Skip
                            }
                        }
                    }
                    QueuedJobKind::InitializePreflight {
                        expected_direction,
                        attempt_id,
                    } => {
                        match claim_init_preflight_locked(
                            &inner,
                            &mut guard,
                            &job.mapping_id,
                            *expected_direction,
                            *attempt_id,
                        ) {
                            Ok(Some(claim)) => {
                                guard.worker_busy = true;
                                DequeueOutcome::InitPreflight(Box::new(claim), lock)
                            }
                            Ok(None) => {
                                if guard.active_run.is_none() && guard.job_queue.is_empty() {
                                    inner.idle_cv.notify_all();
                                }
                                DequeueOutcome::Skip
                            }
                            Err(err) => {
                                record_init_preflight_failure_locked(
                                    &inner,
                                    &mut guard,
                                    &job.mapping_id,
                                    err,
                                );
                                if guard.active_run.is_none() && guard.job_queue.is_empty() {
                                    inner.idle_cv.notify_all();
                                }
                                DequeueOutcome::Skip
                            }
                        }
                    }
                }
            } else {
                DequeueOutcome::Skip
            }
        };

        match outcome {
            DequeueOutcome::Shutdown => break,
            DequeueOutcome::Skip => continue,
            DequeueOutcome::FilterChange(mapping_id, job, control, lock) => {
                filter_change::run_job(&inner, mapping_id, job, control, lock);
            }
            DequeueOutcome::CheckUnchanged(job, control) => {
                last_check_ticket = Some(job.ticket);
                let result = change_detection::try_skip(&inner, &job, &control);
                let mut guard = inner.state.lock().unwrap();
                guard.active_unchanged_check = None;
                guard.worker_busy = false;
                if let Err(err) = result {
                    if let Some(index) = guard
                        .job_queue
                        .iter()
                        .position(|queued| queued.ticket == job.ticket && queued.automatic)
                    {
                        guard.job_queue.remove(index);
                        guard.skip_baselines.remove(&job.mapping_id);
                        record_prepare_failure_locked(&inner, &mut guard, &job.mapping_id, err);
                    } else {
                        eprintln!("Cancelled unchanged check encountered an error: {err}");
                    }
                }
                inner.idle_cv.notify_all();
            }
            DequeueOutcome::Prepared(prepared, automatic, lock) => {
                execute_prepared_job(&inner, *prepared, None, automatic, lock);
                let mut guard = inner.state.lock().unwrap();
                guard.worker_busy = false;
                if guard.active_run.is_none() && guard.job_queue.is_empty() {
                    inner.idle_cv.notify_all();
                }
            }
            DequeueOutcome::InitPreflight(claim, lock) => {
                let InitPreflightClaim {
                    attempt_id,
                    mapping,
                    account,
                    all_mappings,
                    gen_num,
                    expected_direction,
                } = *claim;
                let mapping_id = mapping.id.clone();
                let control = inner.state.lock().unwrap().preflight_control.clone();
                let is_cancelled = || {
                    let g = inner.state.lock().unwrap();
                    g.shutdown
                        || g.cancelled_init_attempts.contains(&attempt_id)
                        || g.active_init_attempt.as_ref() != Some(&(mapping_id.clone(), attempt_id))
                };
                // Run inventory + engine probe completely OUTSIDE the state mutex!
                let (lock, preflight_res) = match lock {
                    Ok(lock) => {
                        let result = run_init_preflight_unlocked(
                            &inner,
                            &mapping,
                            (&account, lock.as_ref()),
                            &all_mappings,
                            gen_num,
                            InitialSetup::Directional(expected_direction, &control),
                            &is_cancelled,
                        );
                        (lock, result)
                    }
                    Err(error) => (None, Err(drive_error(error))),
                };
                let maybe_prepared = {
                    let mut guard = inner.state.lock().unwrap();
                    let still_active_attempt = !guard.shutdown
                        && !guard.cancelled_init_attempts.remove(&attempt_id)
                        && guard.active_init_attempt.as_ref()
                            == Some(&(mapping_id.clone(), attempt_id));
                    if guard.active_init_attempt.as_ref() == Some(&(mapping_id.clone(), attempt_id))
                    {
                        guard.active_init_attempt = None;
                    }
                    if !still_active_attempt {
                        // Cancelled attempt MUST NOT write generation or hijack a newer attempt (HIGH #5).
                        None
                    } else {
                        match preflight_res {
                            Ok(Some(out)) => {
                                let gen_id = out.gen_record.id.clone();
                                let mode = RunMode::Initialize(out.direction);
                                let save_generation =
                                    write_binding_marker(&inner.state_dir, &out.gen_record)
                                        .and_then(|()| {
                                            guard.store.insert_generation(&out.gen_record)
                                        });
                                if let Err(err) = save_generation {
                                    record_init_preflight_failure_locked(
                                        &inner,
                                        &mut guard,
                                        &mapping_id,
                                        err,
                                    );
                                    None
                                } else {
                                    match claim_and_prepare_locked(
                                        &inner,
                                        &mut guard,
                                        &mapping_id,
                                        &gen_id,
                                        mode,
                                        Some(&FirstSyncRequest::Fresh {
                                            inventory: out.expected,
                                        }),
                                        AdmissionCause::Manual,
                                    ) {
                                        Ok(opt) => opt,
                                        Err(err) => {
                                            record_prepare_failure_locked(
                                                &inner,
                                                &mut guard,
                                                &mapping_id,
                                                err,
                                            );
                                            None
                                        }
                                    }
                                }
                            }
                            Ok(None) => None,
                            Err(err) => {
                                record_init_preflight_failure_locked(
                                    &inner,
                                    &mut guard,
                                    &mapping_id,
                                    err,
                                );
                                None
                            }
                        }
                    }
                };
                if let Some(prepared) = maybe_prepared {
                    execute_prepared_job(&inner, prepared, None, false, Ok(lock));
                }
                let mut guard = inner.state.lock().unwrap();
                guard.worker_busy = false;
                if guard.active_run.is_none() && guard.job_queue.is_empty() {
                    inner.idle_cv.notify_all();
                }
            }
        }
    }
}

fn claim_init_preflight_locked(
    inner: &ManagerInner,
    guard: &mut SharedState,
    mapping_id: &MappingId,
    expected_direction: Option<InitPreference>,
    attempt_id: u64,
) -> Result<Option<InitPreflightClaim>, ManagerError> {
    if guard.shutdown
        || guard.storage_blocked_mappings.contains(mapping_id)
        || guard.cancelled_init_attempts.remove(&attempt_id)
    {
        return Ok(None);
    }
    let Some(mut mapping) = guard.store.get_mapping(mapping_id)? else {
        return Ok(None);
    };
    if mapping.state.execution != Execution::Queued
        || mapping.state.readiness() != Readiness::NeedsInitialization
    {
        return Ok(None);
    }
    if find_blocking_global_orphan(&guard.store, inner.process_inspector.as_ref())?.is_some() {
        mapping.state.execution = Execution::Idle;
        mapping.updated_at = inner.clock.now_rfc3339();
        guard.store.update_mapping_runtime(&mapping)?;
        let _ = publish_updated_snapshot(inner, guard);
        return Ok(None);
    }
    let account = guard
        .store
        .get_account(&mapping.account_id)?
        .ok_or_else(|| ManagerError::NotFound {
            cause: format!("Account `{}` is missing.", mapping.account_id),
            next_step: "Reconnect the account before starting first sync.".to_string(),
        })?;
    let all_mappings = guard.store.list_mappings()?;
    let gen_num = guard.store.next_generation_number(&mapping.id)?;
    guard.preflight_control = ProcessControl::default();
    guard.active_init_attempt = Some((mapping.id.clone(), attempt_id));
    Ok(Some(InitPreflightClaim {
        attempt_id,
        mapping,
        account,
        all_mappings,
        gen_num,
        expected_direction,
    }))
}

fn record_init_preflight_failure_locked(
    inner: &ManagerInner,
    guard: &mut SharedState,
    mapping_id: &MappingId,
    err: ManagerError,
) {
    let now = inner.clock.now_rfc3339();
    if let Ok(Some(mut m)) = guard.store.get_mapping(mapping_id) {
        m.state.execution = Execution::Idle;
        m.last_run_summary_text = Some(err.cause());
        m.updated_at = now.clone();
        if let Err(db_err) = guard.store.update_mapping_runtime(&m) {
            record_terminal_db_error_locked(guard, mapping_id, db_err);
            return;
        }
        let _ = publish_updated_snapshot(inner, guard);
    }
    inner
        .event_bus
        .publish_event(ManagerEvent::PreflightFailed {
            mapping_id: mapping_id.clone(),
            cause: err.cause(),
            next_step: err.next_step(),
            timestamp: now,
        });
}

struct PreparedRun {
    change_cause: Option<ChangeCause>,
    is_follow_up: bool,
    run: RunRecord,
    mapping: MappingRecord,
    generation: GenerationRecord,
    plan: LaunchPlan,
    mode_label: String,
    is_init: bool,
    expected: Option<RunInventory>,
    is_resume: bool,
    rename_proposed_filters: Option<BTreeSet<String>>,
    log_file: fs::File,
}

/// Rechecks durable eligibility and claims the active run under the state
/// mutex. The worker checks folders and volume identity outside the mutex.
fn claim_and_prepare_locked(
    inner: &ManagerInner,
    guard: &mut SharedState,
    mapping_id: &MappingId,
    generation_id: &GenerationId,
    mode: RunMode,
    first_sync: Option<&FirstSyncRequest>,
    admission_cause: AdmissionCause,
) -> Result<Option<PreparedRun>, ManagerError> {
    if guard.shutdown || guard.storage_blocked_mappings.contains(mapping_id) {
        return Ok(None);
    }

    let Some(mut mapping) = guard.store.get_mapping(mapping_id)? else {
        return Ok(None);
    };

    // Recheck eligibility right before claiming active slot (HIGH #5).
    if mapping.state.execution != Execution::Queued
        || filter_change::hold(&guard.store, mapping_id)?.is_some()
    {
        return Ok(None);
    }
    let is_init = matches!(mode, RunMode::Initialize(_));
    let resume_from = match first_sync {
        Some(FirstSyncRequest::Resume(run)) => Some(run.as_ref()),
        _ => None,
    };
    if !is_init
        && (mapping.state.intent == Intent::Paused
            || mapping.state.readiness() != Readiness::Ready
            || mapping.active_generation_id.as_ref() != Some(generation_id))
    {
        mapping.state.execution = Execution::Idle;
        mapping.updated_at = inner.clock.now_rfc3339();
        guard.store.update_mapping_runtime(&mapping)?;
        let _ = publish_updated_snapshot(inner, guard);
        return Ok(None);
    }
    if is_init
        && resume_from.is_none()
        && mapping.state.readiness() != Readiness::NeedsInitialization
    {
        mapping.state.execution = Execution::Idle;
        mapping.updated_at = inner.clock.now_rfc3339();
        guard.store.update_mapping_runtime(&mapping)?;
        let _ = publish_updated_snapshot(inner, guard);
        return Ok(None);
    }

    // Re-check global orphan block right before launch (HIGH #6).
    if find_blocking_global_orphan(&guard.store, inner.process_inspector.as_ref())?.is_some() {
        mapping.state.execution = Execution::Idle;
        mapping.updated_at = inner.clock.now_rfc3339();
        guard.store.update_mapping_runtime(&mapping)?;
        let _ = publish_updated_snapshot(inner, guard);
        return Ok(None);
    }

    prepare_run_locked(
        inner,
        guard,
        mapping,
        generation_id,
        RunPurpose::Bisync(mode),
        first_sync,
        admission_cause,
    )
    .map(Some)
}

#[derive(Clone, Copy)]
enum RunPurpose {
    Bisync(RunMode),
    MoveExcluded,
    MoveArchive,
    ArchiveRebaseline,
}

fn prepare_run_locked(
    inner: &ManagerInner,
    guard: &mut SharedState,
    mut mapping: MappingRecord,
    generation_id: &GenerationId,
    purpose: RunPurpose,
    first_sync: Option<&FirstSyncRequest>,
    admission_cause: AdmissionCause,
) -> Result<PreparedRun, ManagerError> {
    if !matches!(purpose, RunPurpose::Bisync(RunMode::Adopt)) {
        adoption::require_finished(&inner.state_dir, &mapping)?;
    }
    if filter_change::pending_archive(&inner.state_dir, &mapping.id)?
        && !guard
            .active_filter_change
            .as_ref()
            .is_some_and(|active| active.archive && active.mapping_id == mapping.id)
    {
        return Err(filter_change::rejected(
            "Finish the pending archive before syncing or changing this folder.",
        ));
    }
    guard.skip_baselines.remove(&mapping.id);
    if let Some(schedule) = guard.schedules.get_mut(&mapping.id) {
        schedule.synced_local = None;
    }
    let mode = match purpose {
        RunPurpose::Bisync(mode) => mode,
        RunPurpose::MoveExcluded | RunPurpose::MoveArchive => RunMode::Normal,
        RunPurpose::ArchiveRebaseline => RunMode::Initialize(InitPreference::Path1),
    };
    let is_init =
        matches!(mode, RunMode::Initialize(_)) && !guard.filter_change_running(&mapping.id);
    let resume_from = match first_sync {
        Some(FirstSyncRequest::Resume(run)) => Some(run.as_ref()),
        _ => None,
    };
    let generation = if let (Some(run), RunMode::Initialize(direction)) = (resume_from, mode) {
        resume_generation(&guard.store, &mapping, run, direction)?
    } else {
        guard
            .store
            .get_generation(generation_id)?
            .ok_or_else(|| ManagerError::NotFound {
                cause: format!("Generation `{generation_id}` is missing."),
                next_step: "Inspect mapping configuration.".to_string(),
            })?
    };
    let account = guard
        .store
        .get_account(&mapping.account_id)?
        .ok_or_else(|| ManagerError::NotFound {
            cause: format!("Account `{}` is missing.", mapping.account_id),
            next_step: "Reconnect account.".to_string(),
        })?;

    let run_id = RunId::new(format!("run-{}", Uuid::new_v4()));
    validate_safe_path_id("run_id", run_id.as_str())?;
    validate_safe_path_id("mapping_id", mapping.id.as_str())?;
    validate_safe_path_id("device_id", mapping.device_id.as_str())?;

    let raw_run_dir = inner.state_dir.join("runs").join(run_id.as_str());
    let run_dir = ensure_private_dir_under("run_dir", &inner.state_dir, &raw_run_dir)?;
    let log_path = run_dir.join("output.ndjson");
    let log_file = open_private_write_file_under("log_path", &inner.state_dir, &log_path)?;

    let remote_ep = RemoteEndpoint::from_db_cols(
        &mapping.remote_endpoint_kind,
        &mapping.remote_endpoint_value,
    )?;
    let backup_run = resume_from.map_or(&run_id, |run| &run.id);
    // A resume row retains the same backup arguments across subsequent retries.
    let backup_id = resume_from
        .and_then(|run| run.backup_dir1.file_name().and_then(|part| part.to_str()))
        .unwrap_or(backup_run.as_str());
    validate_safe_path_id("backup_run_id", backup_id)?;
    let backup_dir1 = mapping
        .local_recovery_root
        .join(mapping.id.as_str())
        .join(backup_id);
    let (backup_dir2, backup_dir2_str) = match &remote_ep {
        RemoteEndpoint::LocalDir(_) => {
            let p = Path::new(&mapping.cloud_recovery_path)
                .join(mapping.device_id.as_str())
                .join(backup_id);
            let s = p.to_string_lossy().into_owned();
            (BackupDir2::LocalDir(p), s)
        }
        RemoteEndpoint::DriveRemote { remote, .. } | RemoteEndpoint::OtherRemote { remote, .. } => {
            let prefix = mapping
                .cloud_recovery_path
                .split_once(':')
                .map(|(_, rest)| rest)
                .unwrap_or(mapping.cloud_recovery_path.as_str());
            let path = format!("{prefix}/{}/{backup_id}", mapping.device_id);
            let s = format!("{remote}:{path}");
            (
                BackupDir2::Remote {
                    remote: remote.clone(),
                    path,
                },
                s,
            )
        }
    };

    if let Some(prior) = resume_from
        && (prior.backup_dir1 != backup_dir1 || prior.backup_dir2 != backup_dir2_str)
    {
        return Err(resume_state_error(
            &mapping,
            "The first-sync recovery folders have changed.",
        ));
    }

    let mode_label = match purpose {
        RunPurpose::MoveExcluded => "filter_move",
        RunPurpose::MoveArchive => "archive_move",
        RunPurpose::ArchiveRebaseline => "archive_rebaseline",
        RunPurpose::Bisync(RunMode::Normal) => "normal",
        RunPurpose::Bisync(RunMode::Initialize(InitPreference::Path1)) => "init_path1",
        RunPurpose::Bisync(RunMode::Initialize(InitPreference::Path2)) => "init_path2",
        RunPurpose::Bisync(RunMode::Adopt) => "adopt_baseline",
    }
    .to_owned();

    let started_at = inner.clock.now_rfc3339();
    let run = RunRecord {
        id: run_id.clone(),
        mapping_id: mapping.id.clone(),
        generation_id: generation.id.clone(),
        mode: mode_label.clone(),
        status: "starting".to_string(),
        started_at: started_at.clone(),
        finished_at: None,
        workdir_path: match purpose {
            RunPurpose::MoveExcluded | RunPurpose::MoveArchive => run_dir.clone(),
            RunPurpose::Bisync(_) | RunPurpose::ArchiveRebaseline => {
                generation.workdir_path.clone()
            }
        },
        backup_dir1: backup_dir1.clone(),
        backup_dir2: backup_dir2_str,
        run_dir,
        log_path,
        child_pid: None,
        child_start_time: None,
        child_executable: None,
        engine_version: None,
        engine_sha256: None,
        engine_platform: None,
        exit_code: None,
        exit_signal: None,
        outcome_kind: None,
        outcome_detail: None,
        conflict_paths: Vec::new(),
        last_verified_phase: if matches!(purpose, RunPurpose::Bisync(RunMode::Normal)) {
            NAME_CHECK_PHASE
        } else {
            "pre_spawn"
        }
        .to_owned(),
        files_checked: 0,
        files_transferred: 0,
        first_sync_total_files: match first_sync {
            Some(FirstSyncRequest::Fresh { inventory }) => Some(inventory.files),
            Some(FirstSyncRequest::Resume(run)) => run.first_sync_total_files,
            None => None,
        },
        files_already_present: resume_from.map_or(0, |run| {
            run.files_already_present
                .saturating_add(run.files_transferred)
        }),
        first_sync_total_bytes: match first_sync {
            Some(FirstSyncRequest::Fresh { inventory }) => Some(inventory.bytes),
            Some(FirstSyncRequest::Resume(run)) => run.first_sync_total_bytes,
            None => None,
        },
        first_sync_bytes_copied: resume_from.and_then(|run| run.first_sync_bytes_copied),
        // A manual attempt can start during the wait. It does not reset an
        // outstanding Drive quota window if it hits the same failure again.
        retry_not_before: resume_from
            .and_then(|run| run.retry_not_before)
            .or_else(|| {
                if matches!(purpose, RunPurpose::Bisync(RunMode::Normal)) {
                    guard
                        .schedules
                        .get(&mapping.id)
                        .and_then(|schedule| schedule.quota_retry_at)
                } else {
                    None
                }
            })
            .filter(|deadline| *deadline > inner.clock.now_utc()),
        bytes_transferred: 0,
        conflict_count: 0,
    };

    // Persist run-start row (run id, generation, workdir, recovery paths) BEFORE spawn (§12, §14).
    guard
        .store
        .insert_run_start_with_cause(&run, Some(admission_cause))?;

    if is_init || guard.filter_change_running(&mapping.id) {
        mapping.state.execution = Execution::Running;
    } else {
        mapping.state = apply_event(mapping.state, ObservedEvent::RunStarted).state;
    }
    mapping.updated_at = started_at.clone();
    guard.store.update_mapping_runtime(&mapping)?;

    if let Some(schedule) = guard.schedules.get_mut(&mapping.id) {
        schedule.hint = None;
        if mapping.remote_endpoint_kind != "drive_remote" {
            schedule.pending = None;
        }
    }
    guard.preflight_control = ProcessControl::default();
    guard.active_run = Some(ActiveRunControl {
        mapping_id: mapping.id.clone(),
        run_id: run_id.clone(),
        bandwidth_limit_mib_s: guard.bandwidth_limit_mib_s,
        stopper: None,
        stop_requested: false,
        volume_lost: false,
        timed_out_during_shutdown: false,
    });

    let plan = LaunchPlan {
        run_id: run_id.as_str().to_string(),
        mode,
        path1: generation.config.path1.clone(),
        path2: remote_ep.to_path2(),
        config_path: account.config_path,
        password_command: None,
        workdir: generation.workdir_path.clone(),
        filters_file: generation.filters_file_path.clone(),
        check_filename: ACCESS_MARKER_FILENAME.to_string(),
        max_delete_percent: mapping.max_delete_percent,
        bandwidth_limit_mib_s: guard.bandwidth_limit_mib_s,
        backup_dir1,
        backup_dir2,
    };

    Ok(PreparedRun {
        change_cause: None,
        is_follow_up: false,
        run,
        mapping,
        generation,
        plan,
        mode_label,
        is_init,
        expected: match first_sync {
            Some(FirstSyncRequest::Fresh { inventory }) => Some(*inventory),
            _ => None,
        },
        is_resume: resume_from.is_some(),
        rename_proposed_filters: None,
        log_file,
    })
}

fn record_prepare_failure_locked(
    inner: &ManagerInner,
    guard: &mut SharedState,
    mapping_id: &MappingId,
    err: ManagerError,
) {
    if let Ok(Some(mut m)) = guard.store.get_mapping(mapping_id) {
        let next = apply_event(
            m.state,
            ObservedEvent::RunFinished(RunOutcome::InvalidConfiguration),
        );
        m.state = next.state;
        let now = inner.clock.now_rfc3339();
        m.updated_at = now.clone();
        let case = RecoveryCaseRecord {
            id: format!("rc-{}", Uuid::new_v4()),
            mapping_id: m.id.clone(),
            run_id: None,
            status: "open".to_string(),
            reason_kind: "invalid_config".to_string(),
            cause: err.cause(),
            next_step: err.next_step(),
            workdir_path: None,
            backup_dir1: None,
            backup_dir2: None,
            log_path: None,
            orphan_pid: None,
            created_at: now,
            resolved_at: None,
            resolution_note: None,
        };
        if let Err(db_err) = guard.store.commit_mapping_and_recovery(&m, Some(&case)) {
            eprintln!("Error committing prepare failure recovery hold: {db_err}");
            record_terminal_db_error_locked(guard, mapping_id, db_err);
            return;
        }
        let _ = publish_updated_snapshot(inner, guard);
    }
}

fn record_terminal_db_error_locked(
    guard: &mut SharedState,
    mapping_id: &MappingId,
    db_err: ManagerError,
) {
    guard.storage_blocked_mappings.insert(mapping_id.clone());
    guard.last_terminal_error = Some((db_err.cause(), db_err.next_step()));
}

#[derive(Clone, Copy)]
enum PreSpawnAbort {
    EngineChanged,
    Stop,
    SchedulingPaused,
}

fn abort_before_spawn_locked(
    inner: &ManagerInner,
    guard: &mut SharedState,
    mut run: RunRecord,
    abort: PreSpawnAbort,
) {
    let now = inner.clock.now_rfc3339();
    let (status, outcome, detail) = match abort {
        PreSpawnAbort::EngineChanged => ("not_started", "engine_check_failed", ENGINE_CHECK_DETAIL),
        PreSpawnAbort::Stop => ("stopped", "stopped", STOPPED_DETAIL),
        PreSpawnAbort::SchedulingPaused => (
            "canceled",
            "canceled_before_spawn",
            "Scheduling was paused before sync started.",
        ),
    };
    run.status = status.into();
    run.finished_at = Some(now.clone());
    run.outcome_kind = Some(outcome.into());
    run.outcome_detail = Some(detail.into());
    run.last_verified_phase = "aborted_pre_spawn".to_string();

    let updated_mapping = match guard.store.get_mapping(&run.mapping_id) {
        Ok(Some(mut mapping)) => {
            match abort {
                PreSpawnAbort::Stop | PreSpawnAbort::EngineChanged => {
                    let result = if matches!(abort, PreSpawnAbort::Stop) {
                        RunOutcome::Stopped
                    } else {
                        RunOutcome::EngineCheckFailed
                    };
                    mapping.state =
                        apply_event(mapping.state, ObservedEvent::RunFinished(result)).state;
                    mapping.last_run_id = Some(run.id.clone());
                    mapping.last_run_outcome = Some(result);
                    mapping.last_run_completed_at = Some(now.clone());
                    mapping.last_run_summary_text = Some(detail.into());
                }
                PreSpawnAbort::SchedulingPaused => mapping.state.execution = Execution::Idle,
            }
            mapping.updated_at = now.clone();
            Some(mapping)
        }
        Ok(None) => None,
        Err(db_err) => {
            guard.active_run = None;
            eprintln!("Error loading mapping for pre-spawn abort commit: {db_err}");
            record_terminal_db_error_locked(guard, &run.mapping_id, db_err);
            inner.idle_cv.notify_all();
            return;
        }
    };

    write_run_outcome_json(&inner.state_dir, &run);
    if let Err(db_err) = guard
        .store
        .commit_run_terminal(&run, updated_mapping.as_ref(), None)
    {
        guard.active_run = None;
        eprintln!(
            "Error committing pre-spawn abort for `{}`: {db_err}",
            run.id
        );
        record_terminal_db_error_locked(guard, &run.mapping_id, db_err);
        inner.idle_cv.notify_all();
        return;
    }

    guard.active_run = None;
    if matches!(abort, PreSpawnAbort::EngineChanged) {
        guard.restart_required = true;
    }
    if matches!(abort, PreSpawnAbort::Stop)
        && let Some(schedule) = guard.schedules.get_mut(&run.mapping_id)
    {
        schedule.finish(inner.clock.now_utc(), false, run.id.as_str());
        schedule.quota_retry_at = run.retry_not_before;
        schedule.hint = None;
    }
    if let Err(error) = publish_updated_snapshot(inner, guard) {
        record_terminal_db_error_locked(guard, &run.mapping_id, error);
    }
    inner.event_bus.publish_event(ManagerEvent::RunFinished {
        mapping_id: run.mapping_id,
        run_id: run.id,
        outcome: outcome.into(),
        timestamp: now,
    });
    inner.idle_cv.notify_all();
}

fn abort_endpoint_check_failed_locked(
    inner: &ManagerInner,
    guard: &mut SharedState,
    mut run: RunRecord,
    event: Option<ObservedEvent>,
    err: ManagerError,
    volume: BoundVolume,
) {
    let now = inner.clock.now_rfc3339();
    let (outcome_kind, run_outcome) = match event {
        Some(ObservedEvent::VolumeLost) => ("volume_mismatch", RunOutcome::VolumeMismatch),
        Some(ObservedEvent::AuthenticationFailed) => {
            ("authentication_failure", RunOutcome::AuthenticationFailure)
        }
        Some(_) => ("endpoint_mismatch", RunOutcome::EndpointMismatch),
        None if matches!(err, ManagerError::NetworkLost) => {
            ("network_lost", RunOutcome::RetryableFailure)
        }
        None if matches!(
            err,
            ManagerError::AccountBusy { .. }
                | ManagerError::DriveCommandTimedOut
                | ManagerError::DriveUnavailable
        ) =>
        {
            ("retryable", RunOutcome::RetryableFailure)
        }
        None => ("preflight_failed", RunOutcome::RetryableFailure),
    };
    run.status = "failed".to_string();
    run.finished_at = Some(now.clone());
    run.outcome_kind = Some(outcome_kind.to_string());
    run.outcome_detail = Some(match &err {
        ManagerError::GoogleSignIn(failure) => failure
            .details()
            .map(str::to_owned)
            .unwrap_or_else(|| err.cause()),
        _ => err.cause(),
    });
    run.last_verified_phase = "pre_spawn_endpoint_check_failed".to_string();
    if !run.is_backoff_failure() {
        run.retry_not_before = None;
    }

    let updated_mapping = match guard.store.get_mapping(&run.mapping_id) {
        Ok(Some(mut mapping)) => {
            if let Some(event) = event {
                mapping.state = apply_event(mapping.state, event).state;
            }
            mapping.state.execution = Execution::Idle;
            mapping.last_run_id = Some(run.id.clone());
            mapping.last_run_outcome = Some(run_outcome);
            mapping.last_run_completed_at = Some(now.clone());
            mapping.last_run_summary_text = Some(err.cause());
            mapping.updated_at = now.clone();
            Some(mapping)
        }
        Ok(None) => None,
        Err(db_err) => {
            eprintln!("Error loading mapping for pre-spawn endpoint check failure: {db_err}");
            record_terminal_db_error_locked(guard, &run.mapping_id, db_err);
            guard.active_run = None;
            inner.idle_cv.notify_all();
            return;
        }
    };

    write_run_outcome_json(&inner.state_dir, &run);
    if let Err(db_err) = guard
        .store
        .commit_run_terminal(&run, updated_mapping.as_ref(), None)
    {
        eprintln!(
            "Error committing pre-spawn endpoint check failure for `{}`: {db_err}",
            run.id
        );
        record_terminal_db_error_locked(guard, &run.mapping_id, db_err);
        guard.active_run = None;
        inner.idle_cv.notify_all();
        return;
    }

    guard.active_run = None;
    guard.volumes.insert(run.mapping_id.clone(), volume);
    if let Some(schedule) = guard.schedules.get_mut(&run.mapping_id) {
        schedule.finish(
            inner.clock.now_utc(),
            run.is_backoff_failure(),
            run.id.as_str(),
        );
        schedule.quota_retry_at = run.retry_not_before;
    }
    let _ = publish_updated_snapshot(inner, guard);
    if outcome_kind == "preflight_failed" {
        inner
            .event_bus
            .publish_event(ManagerEvent::PreflightFailed {
                mapping_id: run.mapping_id.clone(),
                cause: err.cause(),
                next_step: err.next_step(),
                timestamp: now.clone(),
            });
    }
    inner.event_bus.publish_event(ManagerEvent::RunFinished {
        mapping_id: run.mapping_id,
        run_id: run.id,
        outcome: outcome_kind.to_string(),
        timestamp: now,
    });
    inner.idle_cv.notify_all();
}

fn finish_with_child_identity_error(
    inner: &ManagerInner,
    mut run: RunRecord,
    db_err: ManagerError,
) {
    let now = inner.clock.now_rfc3339();
    let cause = format!(
        "Failed to persist child process identity ({}); child was force-stopped immediately.",
        db_err.cause()
    );
    run.status = "interrupted".to_string();
    run.finished_at = Some(now.clone());
    run.outcome_kind = Some("interrupted".to_string());
    run.outcome_detail = Some(cause.clone());
    run.last_verified_phase = "child_identity_persist_failed".to_string();

    let mut guard = inner.state.lock().unwrap();
    guard.active_run = None;

    let updated_mapping = match guard.store.get_mapping(&run.mapping_id) {
        Ok(Some(mut mapping)) => {
            let next = apply_event(
                mapping.state,
                ObservedEvent::RunFinished(RunOutcome::Interrupted),
            );
            mapping.state = next.state;
            mapping.last_run_id = Some(run.id.clone());
            mapping.last_run_outcome = Some(RunOutcome::Interrupted);
            mapping.last_run_completed_at = Some(now.clone());
            mapping.last_run_summary_text =
                Some("Interrupted — failed to persist child identity".to_string());
            mapping.updated_at = now.clone();
            Some(mapping)
        }
        Ok(None) => None,
        Err(load_err) => {
            eprintln!("Error loading mapping after child identity failure: {load_err}");
            record_terminal_db_error_locked(&mut guard, &run.mapping_id, load_err);
            inner.idle_cv.notify_all();
            return;
        }
    };

    let case = RecoveryCaseRecord {
        id: format!("rc-{}", Uuid::new_v4()),
        mapping_id: run.mapping_id.clone(),
        run_id: Some(run.id.clone()),
        status: "open".to_string(),
        reason_kind: "child_identity_persist_failed".to_string(),
        cause: cause.clone(),
        next_step:
            "Inspect SQLite storage, active processes, and the preserved work directory before clearing recovery."
                .to_string(),
        workdir_path: Some(run.workdir_path.clone()),
        backup_dir1: Some(run.backup_dir1.clone()),
        backup_dir2: Some(run.backup_dir2.clone()),
        log_path: Some(run.log_path.clone()),
        orphan_pid: None,
        created_at: now.clone(),
        resolved_at: None,
        resolution_note: None,
    };

    write_run_outcome_json(&inner.state_dir, &run);
    if let Err(commit_err) =
        guard
            .store
            .commit_run_terminal(&run, updated_mapping.as_ref(), Some(&case))
    {
        eprintln!(
            "Error committing child identity failure for `{}`: {commit_err}",
            run.id
        );
        record_terminal_db_error_locked(&mut guard, &run.mapping_id, commit_err);
        inner.idle_cv.notify_all();
        return;
    }

    let _ = publish_updated_snapshot(inner, &mut guard);
    inner.event_bus.publish_event(ManagerEvent::RecoveryOpened {
        mapping_id: run.mapping_id.clone(),
        case_id: case.id,
        reason_kind: case.reason_kind,
        cause,
        timestamp: now.clone(),
    });
    inner.event_bus.publish_event(ManagerEvent::RunFinished {
        mapping_id: run.mapping_id,
        run_id: run.id,
        outcome: "interrupted".to_string(),
        timestamp: now,
    });
    inner.idle_cv.notify_all();
}

fn launch_cancelled(guard: &SharedState, run_id: &RunId) -> bool {
    guard.shutdown
        || guard
            .active_run
            .as_ref()
            .is_none_or(|active| &active.run_id != run_id || active.stop_requested)
}

fn pre_spawn_abort(
    inner: &ManagerInner,
    guard: &SharedState,
    run_id: &RunId,
    automatic: bool,
) -> Option<PreSpawnAbort> {
    if guard.restart_required || inner.launcher.engine_changed() {
        Some(PreSpawnAbort::EngineChanged)
    } else if launch_cancelled(guard, run_id) {
        Some(PreSpawnAbort::Stop)
    } else {
        (automatic && guard.scheduling_paused).then_some(PreSpawnAbort::SchedulingPaused)
    }
}

fn inspect_resume_subset(
    inner: &ManagerInner,
    mapping: &MappingRecord,
    generation: &GenerationRecord,
    plan: &LaunchPlan,
    drive: Option<&LockedDrive<'_>>,
    control: &ProcessControl,
) -> Result<ResumeInventory, AccountError> {
    let local = &generation.config.path1;
    let remote = Path::new(&generation.config.path2);
    let filters = &generation.filters_file_path;
    reject_symlinks_under_root("filters", &inner.state_dir, filters)?;
    reject_symlinks_under_root(
        "filter checksum",
        &inner.state_dir,
        &filters.with_extension("txt.md5"),
    )?;
    let expected = render_filters_file(&generation.config.effective_filters);
    let mut actual = Vec::new();
    let read_result = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(filters)
        .and_then(|file| {
            if !file.metadata()?.is_file() {
                return Err(io::Error::other("filters are not an ordinary file"));
            }
            file.take(expected.len() as u64 + 1)
                .read_to_end(&mut actual)
        });
    if read_result.is_err() || actual != expected.as_bytes() {
        return Err(resume_state_error(
            mapping,
            "The saved first-sync filters have changed or cannot be read.",
        )
        .into());
    }

    let marker_error =
        || resume_state_error(mapping, "The first-sync access markers no longer match.");
    let local_marker =
        read_marker_bytes(&local.join(ACCESS_MARKER_FILENAME)).map_err(|_| marker_error())?;
    let (local_entries, remote_entries) = if let Some(drive) = drive {
        let collection = &mapping.collection;
        let runner = &drive.runner;
        if verify_drive_marker_with_runner(drive, collection, runner)? != local_marker {
            return Err(marker_error().into());
        }
        (
            drive.request.list_filtered_local(local, filters, runner)?,
            drive
                .request
                .list_filtered_remote(&collection.display_path, filters, runner)?,
        )
    } else {
        if read_marker_bytes(&remote.join(ACCESS_MARKER_FILENAME)).map_err(|_| marker_error())?
            != local_marker
        {
            return Err(marker_error().into());
        }
        let engine = inner.accounts.qualify_engine()?;
        let request = LsJsonRequest::new(engine, plan.config_path.clone(), "fixture", false, None)?;
        let runner = rclone_adapter::ControlledProcessRunner {
            runner: &RealProcessRunner,
            control,
        };
        (
            request.list_filtered_local(local, filters, &runner)?,
            request.list_filtered_local(remote, filters, &runner)?,
        )
    };
    match plan.mode {
        RunMode::Initialize(InitPreference::Path1) => verify_first_sync_subset(
            &local_entries,
            &remote_entries,
            local,
            remote,
            drive.is_none(),
            drive.is_some(),
        ),
        RunMode::Initialize(InitPreference::Path2) => verify_first_sync_subset(
            &remote_entries,
            &local_entries,
            remote,
            local,
            true,
            drive.is_some(),
        ),
        RunMode::Normal | RunMode::Adopt => {
            unreachable!("only directional initialization is resumable here")
        }
    }
    .map_err(Into::into)
}

fn archive_owned_resume_partials(
    prepared: &PreparedRun,
    inventory: ResumeInventory,
) -> Result<(), ManagerError> {
    if inventory.partials.is_empty() {
        return Ok(());
    }
    let (destination, recovery_root, backup) = match prepared.plan.mode {
        RunMode::Initialize(InitPreference::Path1) => (
            Path::new(&prepared.generation.config.path2),
            Path::new(&prepared.mapping.cloud_recovery_path),
            Path::new(&prepared.run.backup_dir2),
        ),
        RunMode::Initialize(InitPreference::Path2) => (
            prepared.generation.config.path1.as_path(),
            prepared.mapping.local_recovery_root.as_path(),
            prepared.run.backup_dir1.as_path(),
        ),
        RunMode::Normal | RunMode::Adopt => {
            unreachable!("only directional initialization is resumable here")
        }
    };
    let io_error = |err: io::Error| ManagerError::Io {
        cause: format!("Could not preserve an interrupted rclone staging file: {err}."),
        next_step: "Check that the recovery disk is connected, writable, and has space.".into(),
    };
    let backup = reject_symlinks_under_root("resume recovery", recovery_root, backup)?;
    let recovery_root = recovery_root.canonicalize().map_err(io_error)?;
    let paths = inventory
        .partials
        .into_iter()
        .map(|(relative, size)| {
            let source = reject_symlinks_under_root(
                "interrupted transfer",
                destination,
                &destination.join(&relative),
            )?;
            let meta = fs::symlink_metadata(&source).map_err(io_error)?;
            if !meta.is_file() || meta.len() != size {
                return Err(resume_state_error(
                    &prepared.mapping,
                    "An interrupted transfer changed during verification.",
                ));
            }
            Ok((source, relative, meta))
        })
        .collect::<Result<Vec<_>, ManagerError>>()?;
    let mut directories = fs::DirBuilder::new();
    directories.mode(0o700).recursive(true);
    directories.create(&backup).map_err(io_error)?;
    let archive = backup.join(format!("partials-{}", prepared.run.id));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&archive)
        .map_err(io_error)?;
    for (source, relative, metadata) in paths {
        let target =
            reject_symlinks_under_root("resume recovery", &archive, &archive.join(relative))?;
        let parent = target.parent().expect("partial archive file has a parent");
        directories.create(parent).map_err(io_error)?;
        preserve_resume_partial(&source, &target, &recovery_root, &metadata).map_err(io_error)?;
    }
    Ok(())
}

fn preserve_resume_partial(
    source: &Path,
    target: &Path,
    recovery_root: &Path,
    expected: &fs::Metadata,
) -> io::Result<()> {
    let mut input = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(source)?;
    let changed = || io::Error::new(io::ErrorKind::InvalidData, "staging file changed");
    let still_matches = |actual: &fs::Metadata| {
        actual.is_file()
            && actual.dev() == expected.dev()
            && actual.ino() == expected.ino()
            && actual.len() == expected.len()
            && actual.mtime() == expected.mtime()
            && actual.mtime_nsec() == expected.mtime_nsec()
    };
    if !still_matches(&input.metadata()?) {
        return Err(changed());
    }

    let parent = target.parent().expect("partial archive file has a parent");
    match fs::hard_link(source, target) {
        Ok(()) => {
            if !still_matches(&target.symlink_metadata()?) {
                return Err(changed());
            }
            input.sync_all()?;
        }
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::CrossesDevices
                    | io::ErrorKind::Unsupported
                    | io::ErrorKind::PermissionDenied
            ) =>
        {
            let mut temp = tempfile::Builder::new()
                .prefix(".foldersync-partial-")
                .tempfile_in(parent)?;
            if io::copy(&mut (&mut input).take(expected.len()), temp.as_file_mut())?
                != expected.len()
            {
                return Err(changed());
            }
            temp.as_file().sync_all()?;
            input.rewind()?;
            temp.as_file_mut().rewind()?;
            let mut src = [0; 16 * 1024];
            let mut copy = [0; 16 * 1024];
            let mut remaining = expected.len();
            while remaining > 0 {
                let length = remaining.min(src.len() as u64) as usize;
                input.read_exact(&mut src[..length])?;
                temp.as_file_mut().read_exact(&mut copy[..length])?;
                if src[..length] != copy[..length] {
                    return Err(changed());
                }
                remaining -= length as u64;
            }
            if !still_matches(&input.metadata()?) {
                return Err(changed());
            }
            temp.persist_noclobber(target).map_err(|err| err.error)?;
        }
        Err(err) => return Err(err),
    }

    // Publish and durably link the recovery name before removing the source.
    // An interruption before unlink can leave two copies, both safe to inspect.
    let recovery_parent = recovery_root.parent().unwrap_or(recovery_root);
    for directory in parent
        .ancestors()
        .take_while(|directory| directory.starts_with(recovery_parent))
    {
        flush_directory(directory)?;
    }
    if !still_matches(&source.symlink_metadata()?) {
        return Err(changed());
    }
    fs::remove_file(source)?;
    flush_directory(source.parent().expect("staging file has a parent"))
}

fn read_bisync_lock(
    state_dir: &Path,
    workdir: &Path,
) -> Result<Option<(PathBuf, u32)>, ManagerError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct LockEvidence {
        #[serde(rename = "PID")]
        pid: String,
        session: String,
    }

    reject_symlinks_under_root("bisync workdir", state_dir, workdir)?;
    let invalid = || ManagerError::PreflightRejected {
        cause: "FolderSync could not verify who owns the sync work folder lock.".into(),
        next_step: "Open recovery details to check the earlier sync.".into(),
    };
    let mut lock = None;
    for entry in fs::read_dir(workdir).map_err(|_| invalid())? {
        let entry = entry.map_err(|_| invalid())?;
        let kind = entry.file_type().map_err(|_| invalid())?;
        if !kind.is_file() && !kind.is_dir() {
            return Err(invalid());
        }
        if entry.path().extension().is_some_and(|ext| ext == "lck") {
            if lock.is_some() || !kind.is_file() {
                return Err(invalid());
            }
            lock = Some(entry.path());
        }
    }
    let Some(lock) = lock else {
        return Ok(None);
    };
    let file = open_work_file(&lock).map_err(|_| invalid())?;
    let evidence: LockEvidence = serde_json::from_reader(file.take(4096)).map_err(|_| invalid())?;
    if Path::new(&evidence.session) != lock.with_extension("") {
        return Err(invalid());
    }
    let pid = evidence.pid.parse().map_err(|_| invalid())?;
    Ok(Some((lock, pid)))
}

fn preserve_prior_first_sync_lock(
    inner: &ManagerInner,
    prepared: &PreparedRun,
) -> Result<(), ManagerError> {
    let workdir = &prepared.plan.workdir;
    let Some((lock, pid)) = read_bisync_lock(&inner.state_dir, workdir)? else {
        return Ok(());
    };
    let invalid = || {
        resume_state_error(
            &prepared.mapping,
            "FolderSync could not prove that the first-sync work directory lock is stale.",
        )
    };
    let runs = inner
        .state
        .lock()
        .unwrap()
        .store
        .list_runs_for_mapping(&prepared.mapping.id)?;
    if !runs.iter().any(|run| {
        run.finished_at.is_some()
            && run.child_pid == Some(pid)
            && run.generation_id == prepared.generation.id
            && &run.workdir_path == workdir
            && probe_orphan_liveness(inner.process_inspector.as_ref(), pid, Some(run))
                == Some(false)
    }) || inner
        .process_inspector
        .find_processes_referencing_workdir(workdir)
        .is_some_and(|pids| !pids.is_empty())
    {
        return Err(invalid());
    }
    fs::rename(&lock, prepared.run.run_dir.join("interrupted-bisync.lck")).map_err(|_| invalid())
}

/// Only call after the owned child is reaped, or startup proves the recorded
/// child exited. Preserve a lock for that child as evidence in its run folder.
fn preserve_stopped_bisync_lock(
    state_dir: &Path,
    run: &RunRecord,
    inspector: &dyn ProcessInspector,
) -> Result<(), ManagerError> {
    let Some((lock, pid)) = read_bisync_lock(state_dir, &run.workdir_path)? else {
        return Ok(());
    };
    let target = run.run_dir.join("interrupted-bisync.lck");
    reject_symlinks_under_root("stopped sync lock evidence", state_dir, &target)?;
    if run.child_pid != Some(pid)
        || run.child_start_time.is_none()
        || probe_orphan_liveness(inspector, pid, Some(run)) != Some(false)
        || inspector
            .find_processes_referencing_workdir(&run.workdir_path)
            .is_some_and(|pids| !pids.is_empty())
    {
        return Err(ManagerError::PreflightRejected {
            cause: "The sync work folder lock could belong to another process.".into(),
            next_step: "Open recovery details to check the earlier sync.".into(),
        });
    }
    // Create the evidence name exclusively before removing the stale lock.
    fs::hard_link(&lock, &target)
        .and_then(|()| fs::remove_file(&lock))
        .map_err(|err| ManagerError::Io {
            cause: format!("Could not preserve the stopped sync's work folder lock: {err}"),
            next_step: "Open recovery details to check the earlier sync.".into(),
        })
}

fn engine_refused(error: &ManagerError) -> bool {
    use rclone_adapter::{LaunchError, ProcessError, QualificationError};
    matches!(
        error,
        ManagerError::Launch(
            LaunchError::Qualification(_)
                | LaunchError::Process(
                    ProcessError::BinaryIntegrityMismatch { .. }
                        | ProcessError::IntegrityCheck { .. }
                )
        ) | ManagerError::Qualification(
            QualificationError::SpawnVersion {
                source: ProcessError::BinaryIntegrityMismatch { .. }
                    | ProcessError::IntegrityCheck { .. },
                ..
            } | QualificationError::Sha256Mismatch { .. }
                | QualificationError::HashIo { .. }
                | QualificationError::InvalidBundlePath(_)
                | QualificationError::InvalidBundleManifest { .. }
                | QualificationError::ReadManifest { .. }
                | QualificationError::BinaryNotFound(_)
                | QualificationError::NotExecutable(_)
        )
    )
}

fn execute_prepared_job(
    inner: &Arc<ManagerInner>,
    mut prepared: PreparedRun,
    verified_drive: Option<&LockedDrive<'_>>,
    automatic: bool,
    lock: QueuedAccountLock,
) {
    let fail_before_spawn = |run: RunRecord, err| {
        let mut guard = inner.state.lock().unwrap();
        if engine_refused(&err) {
            abort_before_spawn_locked(inner, &mut guard, run, PreSpawnAbort::EngineChanged);
        } else if let Some(abort) = pre_spawn_abort(inner, &guard, &run.id, automatic) {
            abort_before_spawn_locked(inner, &mut guard, run, abort);
        } else {
            finish_with_run_failure_locked(inner, &mut guard, run, err, "launch_error");
        }
    };
    let volume = observe_binding(inner.volume_probe.as_ref(), &prepared.mapping.local_binding);
    let control = inner.state.lock().unwrap().preflight_control.clone();
    let open_drive = || -> Result<Option<LockedDrive<'_>>, EndpointCheckError> {
        verify_endpoints_for_generation(inner, &prepared.mapping, &prepared.generation, &volume)?;
        if verified_drive.is_some() || prepared.mapping.remote_endpoint_kind != "drive_remote" {
            return Ok(None);
        }
        open_queued_drive(inner, &prepared.mapping.account_id, &control, lock)
            .map(|drive| Some(drive.with_command_timeouts(&control, DRIVE_COMMAND_TIMEOUT)))
            .map_err(drive_endpoint_error)
    };
    // Drive may refresh its token during bisync, so keep the account lock
    // through the child exit and terminal bookkeeping.
    let drive = match open_drive() {
        Ok(drive) => drive,
        Err((event, err)) => {
            let mut guard = inner.state.lock().unwrap();
            if let Some(abort) = pre_spawn_abort(inner, &guard, &prepared.run.id, automatic) {
                abort_before_spawn_locked(inner, &mut guard, prepared.run, abort);
            } else {
                abort_endpoint_check_failed_locked(
                    inner,
                    &mut guard,
                    prepared.run,
                    event,
                    *err,
                    volume,
                );
            }
            return;
        }
    };
    let drive = verified_drive.or(drive.as_ref());
    if let Some(drive) = drive {
        prepared.plan.config_path = drive.account.config_path.clone();
        prepared.plan.password_command = drive.request.password_command().cloned();
    }

    if prepared.run.mode == "normal"
        && prepared.mapping.last_run_outcome == Some(RunOutcome::Stopped)
        && !usable_bisync_workdir(&inner.state_dir, &prepared.run.workdir_path, true)
    {
        let mut guard = inner.state.lock().unwrap();
        if let Some(abort) = pre_spawn_abort(inner, &guard, &prepared.run.id, automatic) {
            abort_before_spawn_locked(inner, &mut guard, prepared.run, abort);
        } else {
            finish_with_run_failure_locked(
                inner,
                &mut guard,
                prepared.run,
                ManagerError::PreflightRejected {
                    cause: "FolderSync could not continue from the saved sync state.".into(),
                    next_step: "Open recovery details to review the saved sync state.".into(),
                },
                "continuation_failed",
            );
        }
        return;
    }

    let resume = prepared.is_resume;
    // Only a failed invariant (filters, markers, lock or destination subset)
    // justifies a recovery hold. An unavailable inventory proves none of these.
    let check_failed = |run: RunRecord, (event, err): EndpointCheckError, volume| {
        let mut guard = inner.state.lock().unwrap();
        if let Some(abort) = pre_spawn_abort(inner, &guard, &run.id, automatic) {
            abort_before_spawn_locked(inner, &mut guard, run, abort);
        } else if automatic
            && resume
            && event.is_none()
            && matches!(
                *err,
                ManagerError::InvalidState { .. }
                    | ManagerError::PreflightRejected { .. }
                    | ManagerError::DuplicateDrivePaths { .. }
            )
        {
            finish_with_run_failure_locked(inner, &mut guard, run, *err, "continuation_failed");
        } else {
            abort_endpoint_check_failed_locked(inner, &mut guard, run, event, *err, volume);
        }
    };
    if resume {
        let identity = drive.map_or(Ok(()), |drive| {
            verify_drive_generation(drive, &prepared.mapping, &prepared.generation)
        });
        let first_check = identity
            .and_then(|()| {
                inspect_resume_subset(
                    inner,
                    &prepared.mapping,
                    &prepared.generation,
                    &prepared.plan,
                    drive,
                    &control,
                )
                .map_err(drive_endpoint_error)
            })
            .and_then(|inventory| {
                // Check Stop/shutdown before preserving any scratch evidence.
                let guard = inner.state.lock().unwrap();
                if launch_cancelled(&guard, &prepared.run.id) {
                    return Ok(());
                }
                drop(guard);
                preserve_prior_first_sync_lock(inner, &prepared)
                    .and_then(|()| archive_owned_resume_partials(&prepared, inventory))
                    .map_err(|err| (None, Box::new(err)))
            });
        if let Err(error) = first_check {
            check_failed(prepared.run, error, volume);
            return;
        }
    }

    // Qualify engine and construct the request outside the state mutex.
    let prepared_launch = match inner.launcher.prepare(&prepared.plan) {
        Ok(p) => p,
        Err(err) => {
            fail_before_spawn(prepared.run, err);
            return;
        }
    };
    if prepared.plan.mode == RunMode::Normal
        && let Err(err) = seed_bisync_listing_backup(&inner.state_dir, &prepared.run.workdir_path)
    {
        fail_before_spawn(
            prepared.run,
            ManagerError::Io {
                cause: format!("Could not save the sync listings before starting rclone: {err}"),
                next_step: "Check available storage and permissions in the state directory."
                    .to_string(),
            },
        );
        return;
    }

    // Validate filesystem inputs outside the mutex. Recheck the active run
    // and cancellation under the lock immediately before spawn and PID commit.
    let volume = observe_binding(inner.volume_probe.as_ref(), &prepared.mapping.local_binding);
    let verify_backups = || {
        reject_symlinks_under_root(
            "backup_dir1",
            &prepared.mapping.local_recovery_root,
            &prepared.run.backup_dir1,
        )?;
        if prepared.mapping.remote_endpoint_kind == "local_dir" {
            reject_symlinks_under_root(
                "backup_dir2",
                Path::new(&prepared.mapping.cloud_recovery_path),
                Path::new(&prepared.run.backup_dir2),
            )?;
        }
        Ok(())
    };
    let verification =
        verify_endpoints_for_generation(inner, &prepared.mapping, &prepared.generation, &volume)
            .and_then(|()| verify_backups().map_err(|err| (None, Box::new(err))))
            .and_then(|()| {
                if verified_drive.is_none()
                    && let Some(drive) = drive
                {
                    verify_drive_generation(drive, &prepared.mapping, &prepared.generation)?;
                }
                Ok(())
            });
    let verification = verification.and_then(|()| {
        let proposed = prepared.rename_proposed_filters.as_ref();
        if prepared.plan.mode != RunMode::Normal
            || (prepared.mapping.state.intent != Intent::Enabled && proposed.is_none())
        {
            return Ok(());
        }
        let cancelled = || {
            let guard = inner.state.lock().unwrap();
            launch_cancelled(&guard, &prepared.run.id)
        };
        let batch = record_local_name_renames(
            inner,
            &prepared.mapping.id,
            &prepared.generation.config.path1,
            &prepared.generation.config.effective_filters,
            proposed,
            &cancelled,
        )
        .map_err(|error| (None, Box::new(error)))?;
        if proposed.is_some() {
            check_name_rename_failures(batch).map_err(|error| (None, Box::new(error)))?;
        }
        Ok(())
    });
    let verification = verification.and_then(|()| {
        if !resume {
            return Ok(None);
        }
        let inventory = inspect_resume_subset(
            inner,
            &prepared.mapping,
            &prepared.generation,
            &prepared.plan,
            drive,
            &control,
        )
        .map_err(drive_endpoint_error)?;
        if !inventory.partials.is_empty() {
            return Err((
                None,
                Box::new(resume_state_error(
                    &prepared.mapping,
                    "A new interrupted transfer appeared while checking the destination.",
                )),
            ));
        }
        Ok(Some(inventory))
    });
    let change_environment = inner.state.lock().unwrap().change_environment;
    let (remote_version, local_checkpoint) = if verification.is_ok()
        && !prepared.is_init
        && let Some(drive) = drive
    {
        let remote = (automatic && !prepared.is_follow_up)
            .then(|| change_detection::full_run_remote_version(inner, drive, &prepared.mapping.id))
            .flatten();
        let local = volume.mounted().and_then(|mounted| {
            inner
                .local_journal
                .checkpoint(&prepared.generation.config.path1, mounted)
        });
        (remote, local)
    } else {
        (None, None)
    };
    let mut run = prepared.run;
    let mut expected = prepared.expected;
    let mut bytes_already_present = 0;
    match verification {
        Ok(Some(inventory)) => {
            run.first_sync_total_files = Some(inventory.total_files);
            run.files_already_present = inventory.files_already_present;
            run.first_sync_total_bytes = inventory.total_bytes;
            run.first_sync_bytes_copied = Some(inventory.bytes_already_present);
            bytes_already_present = inventory.bytes_already_present;
            expected = inventory.total_bytes.map(|bytes| RunInventory {
                files: inventory.total_files,
                bytes,
            });
        }
        Ok(None) => {}
        Err(error) => {
            check_failed(run, error, volume);
            return;
        }
    }
    let files_already_present = run.files_already_present;
    let first_sync_total_files = run.first_sync_total_files;
    let (line_tx, line_rx) = mpsc::sync_channel::<OutputLine>(1024);
    let (connectivity_tx, connectivity_rx) = mpsc::sync_channel(1);
    let forwarder_inner = Arc::clone(inner);
    let fwd_mapping = run.mapping_id.clone();
    let fwd_run = run.id.clone();
    let mut log_file = prepared.log_file;
    // Stream valid NDJSON lines to disk live during the run (HIGH #8) and emit
    // live transfer progress events from parsed rclone JSON stats (HIGH #14).
    let forwarder = thread::spawn(move || {
        let mut last_progress_emit = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        let mut last_heartbeat = Instant::now();
        let mut max_bytes = 0u64;
        let mut max_transfers = 0u64;
        let mut max_checks = 0u64;
        while let Ok(mut line) = line_rx.recv() {
            let ts = forwarder_inner.clock.now_rfc3339();
            let ndjson_line = format_ndjson_line(&mut line, &ts);
            let _ = writeln!(log_file, "{ndjson_line}");
            let _ = log_file.flush();
            if let LogEvent::Structured(ev) = parse_log_line(&line.text)
                && let Some(stats) = ev.stats
            {
                let first_transfer = (max_bytes == 0 && stats.bytes > 0)
                    || (max_transfers == 0 && stats.transfers > 0);
                max_bytes = max_bytes.max(stats.bytes);
                max_transfers = max_transfers.max(stats.transfers);
                max_checks = max_checks.max(stats.checks);
                if first_transfer || last_progress_emit.elapsed() >= Duration::from_millis(250) {
                    last_progress_emit = Instant::now();
                    forwarder_inner
                        .event_bus
                        .publish_event(ManagerEvent::RunProgress {
                            mapping_id: fwd_mapping.clone(),
                            run_id: fwd_run.clone(),
                            bytes_transferred: max_bytes,
                            bytes_already_present,
                            expected_bytes: expected.map(|total| total.bytes),
                            expected_files: first_sync_total_files,
                            files_transferred: max_transfers,
                            files_already_present,
                            first_sync_total_files,
                            files_checked: max_checks,
                            timestamp: ts.clone(),
                        });
                }
            }
            if let Some(hb) = forwarder_inner.finder_heartbeat_interval
                && last_heartbeat.elapsed() >= hb
            {
                last_heartbeat = Instant::now();
                let mut refreshed =
                    (*forwarder_inner.state.lock().unwrap().latest_snapshot).clone();
                refreshed.generated_at = ts.clone();
                let _ = forwarder_inner.finder_writer.write_snapshot(&refreshed);
            }
            forwarder_inner
                .event_bus
                .publish_event(ManagerEvent::RunOutputLine {
                    mapping_id: fwd_mapping.clone(),
                    run_id: fwd_run.clone(),
                    line: line.text,
                    timestamp: ts,
                });
        }
        let _ = log_file.sync_all();
    });

    let launched = {
        let mut guard = inner.state.lock().unwrap();
        if let Some(abort) = pre_spawn_abort(inner, &guard, &run.id, automatic) {
            drop(prepared_launch);
            drop(line_tx);
            abort_before_spawn_locked(inner, &mut guard, run, abort);
            drop(guard);
            let _ = forwarder.join();
            return;
        }
        let persist_before_spawn = if run.last_verified_phase == NAME_CHECK_PHASE {
            guard.store.mark_run_spawn_attempt(&run.id)
        } else if resume {
            guard.store.update_first_sync_progress(&run)
        } else {
            Ok(())
        };
        if let Err(err) = persist_before_spawn {
            drop(prepared_launch);
            drop(line_tx);
            abort_endpoint_check_failed_locked(inner, &mut guard, run, None, err, volume);
            drop(guard);
            let _ = forwarder.join();
            return;
        }

        let launched = match prepared_launch.spawn(SpawnOptions {
            limits: OutputLimits::default(),
            line_observer: Some(line_tx),
            connectivity_observer: (prepared.plan.mode != RunMode::Adopt)
                .then_some(connectivity_tx),
            ..Default::default()
        }) {
            Ok(l) => l,
            Err(err) => {
                if engine_refused(&err) {
                    abort_before_spawn_locked(inner, &mut guard, run, PreSpawnAbort::EngineChanged);
                } else {
                    finish_with_run_failure_locked(inner, &mut guard, run, err, "launch_error");
                }
                drop(guard);
                let _ = forwarder.join();
                return;
            }
        };

        // Test fault-injection hook simulating an abrupt manager crash right after
        // spawn BEFORE updating child_pid / start_time in SQLite (§14).
        if launched.simulate_crash_before_pid_record {
            guard.active_run = None;
            inner.idle_cv.notify_all();
            drop(guard);
            drop(launched);
            let _ = forwarder.join();
            return;
        }

        let stopper = launched.stop_handle();
        // Commit child identity to SQLite FIRST before any post-spawn file work (HIGH #8).
        if let Err(db_err) =
            guard
                .store
                .update_run_child_identity(&run.id, &launched.identity, &launched.engine)
        {
            guard.active_run = None;
            drop(guard);
            let _ = stopper.force_stop();
            let _ = launched.wait();
            let _ = forwarder.join();
            finish_with_child_identity_error(inner, run, db_err);
            return;
        }

        run.child_pid = Some(launched.identity.pid);
        run.child_start_time = launched.identity.start_time;
        run.child_executable = Some(launched.identity.executable.clone());
        run.engine_version = Some(launched.engine.version.clone());
        run.engine_sha256 = Some(launched.engine.sha256.clone());
        run.engine_platform = Some(launched.engine.platform.clone());
        run.status = "running".to_string();
        run.last_verified_phase = "spawned".to_string();

        if let Some(active) = guard.active_run.as_mut() {
            active.stopper = Some(Arc::clone(&stopper));
        }
        let _ = publish_updated_snapshot(inner, &mut guard);
        inner.event_bus.publish_event(ManagerEvent::RunStarted {
            mapping_id: run.mapping_id.clone(),
            run_id: run.id.clone(),
            mode: prepared.mode_label.clone(),
            timestamp: run.started_at.clone(),
            change_cause: prepared.change_cause,
        });
        launched
    };

    // 3. Only AFTER child identity is committed, write runs/<run-id>/argv.json (HIGH #2, #8).
    let argv_doc = serde_json::json!({
        "run_id": run.id.as_str(),
        "mode": prepared.mode_label,
        "argv": launched.sanitized_argv,
        "engine": {
            "version": launched.engine.version,
            "sha256": launched.engine.sha256,
            "platform": launched.engine.platform,
            "executable": launched.engine.executable,
        }
    });
    if let Ok(bytes) = serde_json::to_vec_pretty(&argv_doc)
        && let Err(err) = write_private_file_under(
            "argv_json",
            &inner.state_dir,
            &run.run_dir.join("argv.json"),
            &bytes,
        )
    {
        eprintln!(
            "Warning: failed to write argv.json for run `{}`: {err}",
            run.id
        );
    }

    if resume {
        inner.event_bus.publish_event(ManagerEvent::RunProgress {
            mapping_id: run.mapping_id.clone(),
            run_id: run.id.clone(),
            bytes_transferred: 0,
            bytes_already_present,
            expected_bytes: expected.map(|total| total.bytes),
            expected_files: first_sync_total_files,
            files_transferred: 0,
            files_already_present,
            first_sync_total_files,
            files_checked: 0,
            timestamp: inner.clock.now_rfc3339(),
        });
    }

    // 4. Wait for child completion without holding the manager state lock.
    let stopper = launched.stop_handle();
    let (wait_res, connectivity_failure) = thread::scope(|scope| {
        let (reaped_tx, reaped_rx) = mpsc::channel();
        let run_id = &run.id;
        let monitor = scope.spawn(move || {
            let failure = connectivity_rx.recv().ok()?;
            {
                let guard = inner.state.lock().unwrap();
                if guard.shutdown
                    || guard.active_run.as_ref().is_none_or(|active| {
                        active.stop_requested || active.volume_lost || &active.run_id != run_id
                    })
                {
                    return None;
                }
            }
            stop_after_connectivity_failure(stopper.as_ref(), &reaped_rx, Duration::from_secs(45));
            Some(failure)
        });
        let waited = launched.wait();
        let _ = reaped_tx.send(());
        (waited, monitor.join().unwrap())
    });
    let _ = forwarder.join();

    match wait_res {
        Ok(run_out) => {
            let classified = if prepared.is_init {
                classify_initialization_outcome(&run_out)
            } else {
                classify_run_outcome(&run_out)
            };
            let classified = match classified {
                Outcome::AuthFailure { reason }
                    if prepared.plan.mode == RunMode::Adopt
                        && adoption::config_decryption_failed(&reason) =>
                {
                    Outcome::InvalidConfig { reason }
                }
                other => other,
            };
            // Recount after a Drive limit, or for a stopped local fixture
            // that may have exited before its final stats interval.
            let observe_partial = prepared.is_init && {
                let guard = inner.state.lock().unwrap();
                !guard.shutdown
                    && guard.active_run.as_ref().is_some_and(|active| {
                        !active.volume_lost
                            && ((active.stop_requested && drive.is_none())
                                || (!active.stop_requested
                                    && matches!(&classified, Outcome::DriveUploadLimit { .. })))
                    })
            };
            let partial_inventory = if observe_partial {
                inspect_resume_subset(
                    inner,
                    &prepared.mapping,
                    &prepared.generation,
                    &prepared.plan,
                    drive,
                    &ProcessControl::default(),
                )
                .ok()
            } else {
                None
            };
            let workdir = if local_checkpoint.is_some() && remote_version.is_some() {
                change_detection::workdir_proof(&inner.state_dir, &prepared.generation)
            } else {
                None
            };
            // Use the same flushed APFS watch on either side of the child.
            // The checkpoint covers edits from before listings are built, and
            // may also include the engine's own writes to the local tree.
            let local_changed_during_run = if !prepared.is_follow_up
                && prepared.plan.mode == RunMode::Normal
                && matches!(classified, Outcome::Success)
                && prepared.mapping.scheduling_enabled
                && let Some(before) = &local_checkpoint
                && let Some(mounted) = volume.mounted()
            {
                inner
                    .local_journal
                    .checkpoint(&prepared.generation.config.path1, mounted)
                    .is_some_and(|after| before.same_watch(&after) && !before.same_tree(&after))
            } else {
                false
            };
            finalize_completed_run(
                inner,
                run,
                &prepared.mapping,
                prepared.is_init,
                resume,
                run_out,
                RunCompletionEvidence {
                    classified,
                    connectivity_failure,
                    partial_inventory,
                    local_checkpoint,
                    local_changed_during_run,
                    remote_version,
                    change_environment,
                    workdir,
                },
            );
        }
        Err(err) => {
            finish_with_launch_error(inner, run, err);
        }
    }
}

fn stop_after_connectivity_failure(
    stopper: &dyn LaunchStopper,
    reaped: &mpsc::Receiver<()>,
    grace: Duration,
) {
    if let Err(err) = stopper.request_stop() {
        eprintln!("Could not stop rclone after connectivity failure: {err}");
    }
    if reaped.recv_timeout(grace) == Err(mpsc::RecvTimeoutError::Timeout)
        && let Err(err) = stopper.force_stop()
    {
        eprintln!("Could not force-stop rclone after connectivity failure: {err}");
    }
}

fn finish_with_launch_error(inner: &ManagerInner, run: RunRecord, err: ManagerError) {
    let mut guard = inner.state.lock().unwrap();
    finish_with_run_failure_locked(inner, &mut guard, run, err, "launch_error");
}

fn finish_with_run_failure_locked(
    inner: &ManagerInner,
    guard: &mut SharedState,
    mut run: RunRecord,
    err: ManagerError,
    kind: &str,
) {
    let now = inner.clock.now_rfc3339();
    run.status = "failed".to_string();
    run.finished_at = Some(now.clone());
    run.outcome_kind = Some(kind.to_string());
    run.outcome_detail = Some(err.cause());
    run.last_verified_phase = if kind == "launch_error" {
        "launch_failed"
    } else {
        "continuation_check_failed"
    }
    .to_string();

    let already_timed_out = guard
        .active_run
        .as_ref()
        .is_some_and(|a| a.timed_out_during_shutdown);
    guard.active_run = None;
    if already_timed_out {
        // Leave the unfinished run for startup reconciliation.
        inner.idle_cv.notify_all();
        return;
    }

    let updated_mapping = match guard.store.get_mapping(&run.mapping_id) {
        Ok(Some(mut mapping)) => {
            let next = apply_event(
                mapping.state,
                ObservedEvent::RunFinished(RunOutcome::CriticalFailure),
            );
            mapping.state = next.state;
            mapping.last_run_id = Some(run.id.clone());
            mapping.last_run_outcome = Some(RunOutcome::CriticalFailure);
            mapping.last_run_completed_at = Some(now.clone());
            mapping.last_run_summary_text = Some(err.cause());
            mapping.updated_at = now.clone();
            Some(mapping)
        }
        Ok(None) => None,
        Err(db_err) => {
            eprintln!("Error loading mapping for launch failure commit: {db_err}");
            record_terminal_db_error_locked(guard, &run.mapping_id, db_err);
            inner.idle_cv.notify_all();
            return;
        }
    };

    let case = RecoveryCaseRecord {
        id: format!("rc-{}", Uuid::new_v4()),
        mapping_id: run.mapping_id.clone(),
        run_id: Some(run.id.clone()),
        status: "open".to_string(),
        reason_kind: if kind == "launch_error" {
            "critical_error"
        } else {
            kind
        }
        .to_string(),
        cause: err.cause(),
        next_step: err.next_step(),
        workdir_path: Some(run.workdir_path.clone()),
        backup_dir1: Some(run.backup_dir1.clone()),
        backup_dir2: Some(run.backup_dir2.clone()),
        log_path: Some(run.log_path.clone()),
        orphan_pid: None,
        created_at: now.clone(),
        resolved_at: None,
        resolution_note: None,
    };

    // Write outcome.json BEFORE terminal commit (HIGH #8), then commit atomically (HIGH #7).
    write_run_outcome_json(&inner.state_dir, &run);
    if let Err(db_err) =
        guard
            .store
            .commit_run_terminal(&run, updated_mapping.as_ref(), Some(&case))
    {
        eprintln!("Error committing launch failure atomically: {db_err}");
        record_terminal_db_error_locked(guard, &run.mapping_id, db_err);
        inner.idle_cv.notify_all();
        return;
    }

    let _ = publish_updated_snapshot(inner, guard);
    inner.event_bus.publish_event(ManagerEvent::RecoveryOpened {
        mapping_id: run.mapping_id.clone(),
        case_id: case.id,
        reason_kind: case.reason_kind,
        cause: case.cause,
        timestamp: now.clone(),
    });
    inner.event_bus.publish_event(ManagerEvent::RunFinished {
        mapping_id: run.mapping_id,
        run_id: run.id,
        outcome: kind.to_string(),
        timestamp: now,
    });
    inner.idle_cv.notify_all();
}

struct RecoverySeed {
    reason_kind: &'static str,
    cause: String,
    next_step: String,
}

fn map_adapter_outcome(
    outcome: &Outcome,
) -> (
    RunOutcome,
    &'static str,
    String,
    Vec<String>,
    Option<RecoverySeed>,
) {
    match outcome {
        Outcome::Success => (
            RunOutcome::Success,
            "success",
            "Synchronization completed cleanly.".to_string(),
            Vec::new(),
            None,
        ),
        Outcome::SuccessWithConflicts { paths } => (
            RunOutcome::SuccessWithConflicts,
            "success_with_conflicts",
            format!("Completed with {} conflict copy/copies.", paths.len()),
            paths.clone(),
            None,
        ),
        Outcome::Retryable { reason } => (
            RunOutcome::RetryableFailure,
            "retryable",
            reason.clone(),
            Vec::new(),
            None,
        ),
        Outcome::DriveUploadLimit { .. } => (
            RunOutcome::RetryableFailure,
            "drive_upload_limit",
            DRIVE_UPLOAD_LIMIT_MESSAGE.to_owned(),
            Vec::new(),
            None,
        ),
        Outcome::AuthFailure { reason } => (
            RunOutcome::AuthenticationFailure,
            "auth_failure",
            sanitize_sign_in_details(reason),
            Vec::new(),
            None,
        ),
        Outcome::AccessCheckFailed { reason } => (
            RunOutcome::EndpointMismatch,
            "access_check_failed",
            reason.clone(),
            Vec::new(),
            None,
        ),
        Outcome::EndpointMismatch { reason } => (
            RunOutcome::EndpointMismatch,
            "endpoint_mismatch",
            reason.clone(),
            Vec::new(),
            None,
        ),
        Outcome::DeletionGuardAborted { reason } => (
            RunOutcome::CriticalFailure,
            "deletion_guard_aborted",
            reason.clone(),
            Vec::new(),
            Some(RecoverySeed {
                reason_kind: "deletion_guard_aborted",
                cause: format!("Deletion guard aborted sync: {reason}"),
                next_step:
                    "Review the deleted files and recovery copies; FolderSync will not override the deletion limit automatically."
                        .to_string(),
            }),
        ),
        Outcome::InvalidConfig { reason } => (
            RunOutcome::InvalidConfiguration,
            "invalid_config",
            reason.clone(),
            Vec::new(),
            Some(RecoverySeed {
                reason_kind: "invalid_config",
                cause: format!("Invalid rclone configuration or arguments: {reason}"),
                next_step: "Inspect the run log and mapping configuration before retrying."
                    .to_string(),
            }),
        ),
        Outcome::Critical {
            requires_resync,
            reason,
        } => (
            if *requires_resync {
                RunOutcome::CorruptState
            } else {
                RunOutcome::CriticalFailure
            },
            if *requires_resync {
                "corrupt_state"
            } else {
                "critical_error"
            },
            reason.clone(),
            Vec::new(),
            Some(RecoverySeed {
                reason_kind: if *requires_resync {
                    "corrupt_state"
                } else {
                    "critical_error"
                },
                cause: reason.clone(),
                next_step:
                    "Inspect the preserved work directory and run log; do not delete listings or resync blindly."
                        .to_string(),
            }),
        ),
        Outcome::Interrupted { reason, .. } => (
            RunOutcome::Interrupted,
            "interrupted",
            reason.clone(),
            Vec::new(),
            Some(RecoverySeed {
                reason_kind: "interrupted",
                cause: "The sync ended before FolderSync could verify the saved state.".to_owned(),
                next_step: "Open recovery details to check the saved sync state.".to_owned(),
            }),
        ),
        Outcome::IncompleteDiagnosis { reason, .. } => (
            RunOutcome::UnknownFailure,
            "incomplete_diagnosis",
            reason.clone(),
            Vec::new(),
            Some(RecoverySeed {
                reason_kind: "incomplete_diagnosis",
                cause: reason.clone(),
                next_step:
                    "Inspect the full run output because diagnostic capture was truncated or dropped events."
                        .to_string(),
            }),
        ),
        Outcome::Unknown { reason, .. } => (
            RunOutcome::UnknownFailure,
            "unknown_failure",
            reason.clone(),
            Vec::new(),
            Some(RecoverySeed {
                reason_kind: "unknown_failure",
                cause: reason.clone(),
                next_step: "Inspect the run log and preserved work directory before retrying."
                    .to_string(),
            }),
        ),
    }
}

fn first_sync_transfer_counts(
    lines: impl IntoIterator<Item = impl AsRef<str>>,
    is_init: bool,
) -> (u64, u64, u64) {
    let mut checked = 0;
    let mut transferred = 0;
    let mut bytes = 0;
    let mut copied = BTreeSet::new();
    for line in lines {
        if let LogEvent::Structured(ev) = parse_log_line(line.as_ref()) {
            if is_init
                && ev.plain_msg.starts_with("Copied")
                && let Some(path) = ev.object.filter(|path| path != ACCESS_MARKER_FILENAME)
            {
                copied.insert(path);
            }
            if let Some(stats) = ev.stats {
                checked = checked.max(stats.checks);
                transferred = transferred.max(stats.transfers);
                bytes = bytes.max(stats.bytes);
            }
        }
    }
    (checked, transferred.max(copied.len() as u64), bytes)
}

fn saved_run_output(state_dir: &Path, run: &RunRecord) -> Option<impl Iterator<Item = OutputLine>> {
    validate_safe_path_id("run ID", run.id.as_str()).ok()?;
    let expected = state_dir
        .join("runs")
        .join(run.id.as_str())
        .join("output.ndjson");
    let expected = reject_symlinks_under_root("saved run log", state_dir, &expected).ok()?;
    if run.log_path != expected {
        return None;
    }
    let file = open_work_file(&expected).ok()?;
    Some(
        BufReader::new(file.take(128 * 1024 * 1024))
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| parse_run_log_line(&line)),
    )
}

fn read_interrupted_first_sync_progress(state_dir: &Path, run: &mut RunRecord) {
    if first_sync_direction(run).is_none() {
        return;
    }
    let Some(lines) = saved_run_output(state_dir, run) else {
        return;
    };
    // Startup can recover an observed count even if rclone died between
    // statistics intervals. A verified inventory supersedes it on Resume.
    let (checked, transferred, bytes) =
        first_sync_transfer_counts(lines.map(|line| line.text), true);
    run.files_checked = run.files_checked.max(checked);
    run.files_transferred = run.files_transferred.max(transferred);
    run.bytes_transferred = run.bytes_transferred.max(bytes);
}

struct RunCompletionEvidence {
    classified: Outcome,
    connectivity_failure: Option<ConnectivityFailure>,
    partial_inventory: Option<ResumeInventory>,
    local_checkpoint: Option<LocalCheckpoint>,
    local_changed_during_run: bool,
    remote_version: Option<i64>,
    change_environment: u64,
    workdir: Option<change_detection::WorkdirProof>,
}

fn finalize_completed_run(
    inner: &ManagerInner,
    mut run: RunRecord,
    mapping: &MappingRecord,
    is_init: bool,
    is_resume: bool,
    mut run_out: rclone_adapter::RunOutput,
    evidence: RunCompletionEvidence,
) {
    let RunCompletionEvidence {
        classified,
        connectivity_failure,
        partial_inventory,
        local_checkpoint,
        local_changed_during_run,
        remote_version,
        change_environment,
        workdir,
    } = evidence;
    let (files_checked, mut files_transferred, bytes_transferred) = first_sync_transfer_counts(
        run_out.output.lines.iter().map(|line| line.text.as_str()),
        is_init,
    );

    // Rewrite disk output.ndjson atomically from the adapter's lossless retained
    // output buffer (up to its bounds), refusing any symlinks under state_dir (HIGH #2, #8).
    let log_ts = inner.clock.now_rfc3339();
    let mut final_log = String::new();
    for line in &mut run_out.output.lines {
        final_log.push_str(&format_ndjson_line(line, &log_ts));
        final_log.push('\n');
    }
    if run_out.output.dropped_lines > 0 || run_out.output.dropped_diagnostic_events > 0 {
        let notice = serde_json::json!({
            "stream": "manager",
            "warning": "output_buffer_truncated",
            "dropped_lines": run_out.output.dropped_lines,
            "dropped_diagnostic_events": run_out.output.dropped_diagnostic_events,
            "timestamp": log_ts,
        });
        final_log.push_str(&notice.to_string());
        final_log.push('\n');
    }
    if let Err(err) = write_private_file_atomic_under(
        "log_path",
        &inner.state_dir,
        &run.log_path,
        final_log.as_bytes(),
    ) {
        eprintln!(
            "Warning: failed to finalize output.ndjson for run `{}`: {err}",
            run.id
        );
    }

    let volume = observe_binding(inner.volume_probe.as_ref(), &mapping.local_binding);
    let mut guard = inner.state.lock().unwrap();
    let already_timed_out = guard
        .active_run
        .as_ref()
        .is_some_and(|a| a.timed_out_during_shutdown);
    let stop_requested = guard.active_run.as_ref().is_some_and(|a| a.stop_requested);
    let observed_loss = guard
        .active_run
        .as_ref()
        .is_some_and(|active| active.volume_lost);
    guard.active_run = None;
    if already_timed_out {
        // Leave the unfinished run for startup reconciliation.
        inner.idle_cv.notify_all();
        return;
    }

    let volume_lost = observed_loss || !matches!(volume, BoundVolume::Present(_));
    let interrupted = matches!(classified, Outcome::Interrupted { .. });
    let owned_stop = stop_requested && (interrupted || (volume_lost && run_out.stop_requested));
    let exact_exit = run.child_pid == Some(run_out.identity.pid)
        && run.child_start_time == run_out.identity.start_time
        && run.child_executable.as_ref() == Some(&run_out.identity.executable);
    if (owned_stop || connectivity_failure.is_some())
        && exact_exit
        && (is_init || run.mode == "normal")
        && let Err(err) =
            preserve_stopped_bisync_lock(&inner.state_dir, &run, inner.process_inspector.as_ref())
    {
        eprintln!(
            "Could not preserve the stopped sync lock for `{}`: {err}",
            run.id
        );
    }
    let safe_unrequested_stop = !owned_stop
        && connectivity_failure.is_none()
        && (interrupted || volume_lost)
        && run.mode == "normal"
        && usable_bisync_workdir(&inner.state_dir, &run.workdir_path, false);
    let (core_outcome, outcome_kind, outcome_detail, conflict_paths, recovery_seed) = if owned_stop
        || safe_unrequested_stop
    {
        (
            RunOutcome::Stopped,
            "stopped",
            STOPPED_DETAIL.to_owned(),
            Vec::new(),
            None,
        )
    } else if volume_lost {
        let cause = "The local disk disconnected while synchronization was active.".to_owned();
        (
            RunOutcome::Interrupted,
            "interrupted",
            cause.clone(),
            Vec::new(),
            Some(RecoverySeed {
                reason_kind: "volume_disconnected",
                cause,
                next_step: "Reconnect the disk, then open recovery details.".to_owned(),
            }),
        )
    } else if matches!(
        classified,
        Outcome::AccessCheckFailed { .. }
            | Outcome::EndpointMismatch { .. }
            | Outcome::DeletionGuardAborted { .. }
            | Outcome::InvalidConfig { .. }
            | Outcome::DriveUploadLimit { .. }
    ) {
        map_adapter_outcome(&classified)
    } else {
        match connectivity_failure {
            Some(ConnectivityFailure::NetworkLost) => {
                let recovery_seed = (run.mode == "normal"
                        && !usable_bisync_workdir(&inner.state_dir, &run.workdir_path, true))
                    .then(|| RecoverySeed {
                        reason_kind: "corrupt_state",
                        cause: "FolderSync could not verify the saved sync listings after the network was lost.".into(),
                        next_step: "Open recovery details to check the saved sync state.".into(),
                    });
                let outcome = if recovery_seed.is_some() {
                    RunOutcome::CorruptState
                } else {
                    RunOutcome::RetryableFailure
                };
                (
                    outcome,
                    "network_lost",
                    NETWORK_LOST_CAUSE.into(),
                    Vec::new(),
                    recovery_seed,
                )
            }
            Some(ConnectivityFailure::SignInFailed(reason)) => {
                map_adapter_outcome(&Outcome::AuthFailure { reason })
            }
            None => map_adapter_outcome(&classified),
        }
    };

    if is_init
        && (core_outcome == RunOutcome::Stopped || outcome_kind == "drive_upload_limit")
        && let Some(inventory) = partial_inventory
    {
        run.first_sync_total_files = Some(inventory.total_files);
        run.first_sync_total_bytes = inventory.total_bytes;
        run.first_sync_bytes_copied = Some(inventory.bytes_already_present);
        // The verified destination count supersedes transfer counters, which
        // may count marker work or lag behind the last completed copy.
        files_transferred = inventory
            .files_already_present
            .saturating_sub(run.files_already_present);
        run.files_already_present = run
            .files_already_present
            .min(inventory.files_already_present);
    }
    if is_init && core_outcome == RunOutcome::Success {
        run.first_sync_bytes_copied = run.first_sync_total_bytes;
    }
    let finished = inner.clock.now_utc();
    if outcome_kind == "drive_upload_limit"
        && let Outcome::DriveUploadLimit { first_seen_at } = &classified
    {
        set_upload_limit_deadline(&mut run, first_seen_at.as_deref(), finished);
    } else if core_outcome == RunOutcome::RetryableFailure || core_outcome == RunOutcome::Stopped {
        run.retry_not_before = run.retry_not_before.filter(|deadline| *deadline > finished);
    } else {
        run.retry_not_before = None;
    }
    let now = inner.clock.now_rfc3339();
    run.status = match core_outcome {
        RunOutcome::Success | RunOutcome::SuccessWithConflicts => "completed".to_string(),
        RunOutcome::Stopped => "stopped".to_string(),
        RunOutcome::Interrupted => "interrupted".to_string(),
        _ => "failed".to_string(),
    };
    run.finished_at = Some(now.clone());
    run.exit_code = run_out.exit_status.code;
    run.exit_signal = run_out.exit_status.signal;
    run.outcome_kind = Some(outcome_kind.to_string());
    run.outcome_detail = Some(outcome_detail.clone());
    run.conflict_count = conflict_paths.len() as u64;
    run.conflict_paths = conflict_paths;
    run.last_verified_phase = "completed".to_string();
    run.files_checked = files_checked;
    run.files_transferred = files_transferred;
    run.bytes_transferred = bytes_transferred;

    let summary_text = match core_outcome {
        RunOutcome::Success => format!(
            "0 conflicts · {} files checked · {} transferred",
            run.files_checked, run.files_transferred
        ),
        RunOutcome::SuccessWithConflicts => format!(
            "{} conflicts · {} files checked",
            run.conflict_count, run.files_checked
        ),
        RunOutcome::AuthenticationFailure => {
            SignInFailure::from_stderr(&outcome_detail).cause().into()
        }
        _ => outcome_detail.clone(),
    };

    let verified_fence = matches!(outcome_kind, "success" | "success_with_conflicts")
        && !is_init
        && !stop_requested
        && !volume_lost
        && change_environment == guard.change_environment;
    let mut follow_up = None;
    let updated_mapping = match guard.store.get_mapping(&run.mapping_id) {
        Ok(Some(mut mapping)) => {
            if !matches!(volume, BoundVolume::Present(_)) {
                mapping.state = apply_event(mapping.state, ObservedEvent::VolumeLost).state;
                if matches!(volume, BoundVolume::Moved(_) | BoundVolume::Legacy) {
                    mapping.state =
                        apply_event(mapping.state, ObservedEvent::EndpointChanged).state;
                }
            }
            if is_init && matches!(core_outcome, RunOutcome::Success) {
                mapping.active_generation_id = Some(run.generation_id.clone());
                mapping.state.execution = Execution::Idle;
                if is_resume {
                    if matches!(volume, BoundVolume::Present(_)) {
                        mapping.state =
                            apply_event(mapping.state, ObservedEvent::VolumeAvailable).state;
                    }
                    mapping.state = apply_event(
                        mapping.state,
                        ObservedEvent::RecoveryCompleted {
                            next_readiness: sync_core::PostRecoveryReadiness::NeedsInitialization,
                        },
                    )
                    .state;
                    mapping.state =
                        apply_event(mapping.state, ObservedEvent::EndpointValidated).state;
                    mapping.state =
                        apply_event(mapping.state, ObservedEvent::AuthenticationRestored).state;
                }
                mapping.state =
                    apply_event(mapping.state, ObservedEvent::InitializationCompleted).state;
                mapping.scheduling_enabled = true;
            } else {
                mapping.state =
                    apply_event(mapping.state, ObservedEvent::RunFinished(core_outcome)).state;
            }

            if guard.filter_change_running(&mapping.id)
                && matches!(core_outcome, RunOutcome::Success)
            {
                mapping.state.execution = Execution::Running;
            }
            if verified_fence
                && local_changed_during_run
                && outcome_kind == "success"
                && !guard.restart_required
                && !guard.shutdown
                && !guard.scheduling_paused
                && guard.live_online
                && !guard.storage_blocked_mappings.contains(&mapping.id)
                && mapping.scheduling_enabled
                && mapping.active_generation_id.as_ref() == Some(&run.generation_id)
                && mapping.state.intent == Intent::Enabled
                && mapping.state.readiness() == Readiness::Ready
                && mapping.state.execution == Execution::Idle
            {
                mapping.state.execution = Execution::Queued;
                follow_up = Some(QueuedJob {
                    ticket: Uuid::new_v4(),
                    automatic: true,
                    is_follow_up: true,
                    change_cause: Some(ChangeCause::Local),
                    mapping_id: mapping.id.clone(),
                    kind: QueuedJobKind::Prepared {
                        generation_id: run.generation_id.clone(),
                        mode: RunMode::Normal,
                        first_sync: None,
                    },
                });
            }
            mapping.last_run_id = Some(run.id.clone());
            mapping.last_run_outcome = Some(core_outcome);
            mapping.last_run_completed_at = Some(now.clone());
            mapping.last_run_summary_text = Some(summary_text);
            if core_outcome == RunOutcome::SuccessWithConflicts {
                mapping.unreviewed_conflict_run_id = Some(run.id.clone());
            }
            mapping.updated_at = now.clone();
            Some(mapping)
        }
        Ok(None) => None,
        Err(db_err) => {
            eprintln!("Error loading mapping during run finalization: {db_err}");
            record_terminal_db_error_locked(&mut guard, &run.mapping_id, db_err);
            inner.idle_cv.notify_all();
            return;
        }
    };

    let case = recovery_seed.map(|seed| RecoveryCaseRecord {
        id: format!("rc-{}", Uuid::new_v4()),
        mapping_id: run.mapping_id.clone(),
        run_id: Some(run.id.clone()),
        status: "open".to_string(),
        reason_kind: seed.reason_kind.to_string(),
        cause: seed.cause,
        next_step: seed.next_step,
        workdir_path: Some(run.workdir_path.clone()),
        backup_dir1: Some(run.backup_dir1.clone()),
        backup_dir2: Some(run.backup_dir2.clone()),
        log_path: Some(run.log_path.clone()),
        orphan_pid: None,
        created_at: now.clone(),
        resolved_at: None,
        resolution_note: None,
    });

    // Write outcome.json BEFORE terminal commit (HIGH #8), then commit run +
    // mapping state + recovery case atomically in ONE SQLite transaction (HIGH #7).
    write_run_outcome_json(&inner.state_dir, &run);
    if let Err(db_err) = guard.store.commit_run_terminal_with_checkpoint(
        &run,
        updated_mapping.as_ref(),
        case.as_ref(),
        local_checkpoint
            .as_ref()
            .filter(|_| !stop_requested && !volume_lost),
    ) {
        eprintln!("Error committing completed run `{}`: {db_err}", run.id);
        record_terminal_db_error_locked(&mut guard, &run.mapping_id, db_err);
        inner.idle_cv.notify_all();
        return;
    }

    if let Some(job) = follow_up {
        let index = guard
            .job_queue
            .iter()
            .position(|queued| queued.automatic)
            .unwrap_or(guard.job_queue.len());
        guard.job_queue.insert(index, job);
    }
    if outcome_kind == "success"
        && !is_init
        && !stop_requested
        && !volume_lost
        && change_environment == guard.change_environment
        && let (Some(local), Some(remote_version), Some(sha256), Some(workdir)) = (
            local_checkpoint.clone(),
            remote_version,
            run.engine_sha256.as_ref(),
            workdir,
        )
    {
        guard.skip_baselines.insert(
            run.mapping_id.clone(),
            change_detection::SkipBaseline {
                generation_id: run.generation_id.clone(),
                full_run: run.id.clone(),
                finished_at: inner.clock.now_utc(),
                engine_sha256: sha256.clone(),
                remote_version,
                local,
                workdir,
            },
        );
    }

    if let Some(mapping) = &updated_mapping
        && mapping.scheduling_enabled
        && let Some(generation) = &mapping.active_generation_id
    {
        let now = inner.clock.now_utc();
        let schedule = guard
            .schedules
            .entry(mapping.id.clone())
            .or_insert_with(|| Schedule::new(generation.clone(), now));
        if schedule.generation != *generation {
            *schedule = Schedule::new(generation.clone(), now);
        }
        if verified_fence && &run.generation_id == generation {
            if outcome_kind == "success" && run.mode == "normal" {
                schedule.synced_local.clone_from(&local_checkpoint);
            }
            if local_checkpoint.is_some() {
                schedule.local = local_checkpoint;
                schedule.local_checked_at = Some(now);
            }
            if mapping.remote_endpoint_kind == "drive_remote" {
                schedule.pending = None;
            }
        }
        schedule.finish(
            now,
            core_outcome == RunOutcome::RetryableFailure && run.is_backoff_failure(),
            run.id.as_str(),
        );
        schedule.quota_retry_at = run.retry_not_before;
        if core_outcome == RunOutcome::Stopped {
            schedule.hint = None;
            if mapping.remote_endpoint_kind != "drive_remote" {
                schedule.pending = None;
            }
        }
    }
    guard.volumes.insert(run.mapping_id.clone(), volume);
    let _ = publish_updated_snapshot(inner, &mut guard);
    if let Some(c) = case {
        inner.event_bus.publish_event(ManagerEvent::RecoveryOpened {
            mapping_id: run.mapping_id.clone(),
            case_id: c.id,
            reason_kind: c.reason_kind,
            cause: c.cause,
            timestamp: now.clone(),
        });
    }
    inner.event_bus.publish_event(ManagerEvent::RunFinished {
        mapping_id: run.mapping_id,
        run_id: run.id,
        outcome: outcome_kind.to_string(),
        timestamp: now,
    });
    inner.idle_cv.notify_all();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connectivity_stop_escalates_only_when_the_child_is_still_running() {
        #[derive(Default)]
        struct StopSignals(Mutex<Vec<&'static str>>);

        impl LaunchStopper for StopSignals {
            fn request_stop(&self) -> Result<(), ManagerError> {
                self.0.lock().unwrap().push("graceful");
                Ok(())
            }

            fn force_stop(&self) -> Result<(), ManagerError> {
                self.0.lock().unwrap().push("force");
                Ok(())
            }
        }

        let (reaped, receipt) = mpsc::channel();
        let hung = StopSignals::default();
        stop_after_connectivity_failure(&hung, &receipt, Duration::ZERO);
        assert_eq!(*hung.0.lock().unwrap(), ["graceful", "force"]);

        reaped.send(()).unwrap();
        let finished = StopSignals::default();
        stop_after_connectivity_failure(&finished, &receipt, Duration::ZERO);
        assert_eq!(*finished.0.lock().unwrap(), ["graceful"]);
    }

    fn pause_fixture() -> (tempfile::TempDir, SyncManager, MappingId) {
        let scratch = tempfile::tempdir().unwrap();
        let manager =
            SyncManager::open(ManagerConfig::with_state_dir(scratch.path().join("state"))).unwrap();
        manager
            .register_local_fixture_account("local", "Local fixture")
            .unwrap();
        let id = MappingId::new("notes");
        let [local, remote, recovery, remote_recovery] =
            ["local", "remote", "recovery", "remote-recovery"].map(|name| {
                let path = scratch.path().join(name);
                fs::create_dir(&path).unwrap();
                path
            });
        manager
            .add_mapping(
                AddMappingCommand::local_fixture(
                    id.clone(),
                    "local",
                    "Data/Notes",
                    local,
                    remote,
                    recovery,
                    remote_recovery,
                )
                .unwrap(),
            )
            .unwrap();
        (scratch, manager, id)
    }

    #[test]
    fn pause_records_cancelled_queued_initialization() {
        let (_scratch, manager, id) = pause_fixture();
        let attempt_id = 4;
        {
            let mut guard = manager.inner.state.lock().unwrap();
            let mut mapping = lookup_mapping(&guard.store, &id).unwrap();
            mapping.state.execution = Execution::Queued;
            guard.store.update_mapping_runtime(&mapping).unwrap();
            // A preflight reservation keeps the worker from claiming this queued attempt.
            guard.preflight_mapping = Some(MappingId::new("other"));
            guard.job_queue.push_back(QueuedJob {
                ticket: Uuid::new_v4(),
                automatic: false,
                is_follow_up: false,
                change_cause: None,
                mapping_id: id.clone(),
                kind: QueuedJobKind::InitializePreflight {
                    expected_direction: None,
                    attempt_id,
                },
            });
        }
        manager.pause(id).unwrap();
        let (queue_empty, cancelled) = {
            let guard = manager.inner.state.lock().unwrap();
            (
                guard.job_queue.is_empty(),
                guard.cancelled_init_attempts.contains(&attempt_id),
            )
        };
        assert!(queue_empty);
        assert!(cancelled);
    }

    #[test]
    fn pause_publishes_after_a_stop_signal_error_and_cancels_filter_work() {
        struct FailedStop {
            inner: std::sync::Weak<ManagerInner>,
            saw_unlocked_state: Arc<AtomicBool>,
        }
        impl LaunchStopper for FailedStop {
            fn request_stop(&self) -> Result<(), ManagerError> {
                let inner = self.inner.upgrade().unwrap();
                let deadline = Instant::now() + Duration::from_millis(100);
                while Instant::now() < deadline {
                    if inner.state.try_lock().is_ok() {
                        self.saw_unlocked_state.store(true, Ordering::Relaxed);
                        break;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                Err(ManagerError::Io {
                    cause: "Fixture could not signal the child.".into(),
                    next_step: "Check the child.".into(),
                })
            }

            fn force_stop(&self) -> Result<(), ManagerError> {
                unreachable!("Pause should request a graceful stop")
            }
        }

        let (_scratch, manager, id) = pause_fixture();
        let control = ProcessControl::default();
        let saw_unlocked_state = Arc::new(AtomicBool::new(false));
        {
            let mut guard = manager.inner.state.lock().unwrap();
            let mut mapping = lookup_mapping(&guard.store, &id).unwrap();
            mapping.state =
                MappingState::new(Readiness::Ready, Execution::Running, Intent::Enabled);
            guard.store.update_mapping_runtime(&mapping).unwrap();
            guard.active_run = Some(ActiveRunControl {
                mapping_id: id.clone(),
                run_id: RunId::new("running"),
                bandwidth_limit_mib_s: None,
                stopper: Some(Arc::new(FailedStop {
                    inner: Arc::downgrade(&manager.inner),
                    saw_unlocked_state: saw_unlocked_state.clone(),
                })),
                stop_requested: false,
                volume_lost: false,
                timed_out_during_shutdown: false,
            });
            guard.active_filter_change = Some(ActiveFilterChange {
                mapping_id: id.clone(),
                control: control.clone(),
                phase: FilterMigrationPhase::CatchUp,
                archive: false,
                adoption: false,
                admission_cause: AdmissionCause::Manual,
            });
        }

        let accepted = manager.pause(id);
        let active = manager
            .inner
            .state
            .lock()
            .unwrap()
            .active_run
            .take()
            .unwrap();
        assert!(
            saw_unlocked_state.load(Ordering::Relaxed),
            "Pause signaled with the state lock held"
        );
        let accepted = accepted.unwrap();
        assert_eq!(accepted.snapshot.mappings[0].intent, Intent::Paused);
        assert_eq!(accepted.snapshot.mappings[0].execution, Execution::Stopping);
        assert!(control.check().is_err());
        assert!(active.stop_requested);
    }

    #[test]
    fn bisync_listing_accepts_non_hex_hash_values() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("fixture.path1.lst");
        let header = "# bisync listing v1 from 2026-01-01T00:00:00.000000000+0000";
        for (hash, valid) in [
            ("quickxor:Ab+/xyz=", true),
            ("-", true),
            ("quickxor:", false),
            (":abc", false),
        ] {
            fs::write(
                &path,
                format!("{header}\n- 4 {hash} - 2026-01-01T00:00:00.000000000+0000 \"note.txt\"\n"),
            )
            .unwrap();
            assert_eq!(valid_bisync_listing(&path), valid, "hash {hash:?}");
        }
    }

    #[test]
    fn archive_staging_filter_requires_a_selected_archive() {
        let mut choices = ArchiveChoices::from([(
            "Finished".to_owned(),
            ArchiveChoice::new(ArchiveChoiceOrigin::Declined),
        )]);
        assert_eq!(archive_staging_filter(&choices), None);
        assert_eq!(archive_staging_filter(&ArchiveChoices::new()), None);

        for origin in [
            ArchiveChoiceOrigin::Suggested,
            ArchiveChoiceOrigin::UserChosen,
        ] {
            choices.insert("Selected".to_owned(), ArchiveChoice::new(origin));
            assert_eq!(
                archive_staging_filter(&choices),
                Some(format!("*{ARCHIVE_PARTIAL_SUFFIX}"))
            );
        }
    }

    #[test]
    fn preserve_resume_partial_does_not_replace_recovery_evidence() {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("source.partial");
        let target = scratch.path().join("archived.partial");
        fs::write(&source, b"interrupted staging bytes").unwrap();
        fs::write(&target, b"previous evidence").unwrap();

        let metadata = source.symlink_metadata().unwrap();
        assert_eq!(
            preserve_resume_partial(&source, &target, scratch.path(), &metadata)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&source).unwrap(), b"interrupted staging bytes");
        assert_eq!(fs::read(&target).unwrap(), b"previous evidence");
    }

    #[test]
    fn remote_endpoint_db_roundtrip() {
        let ep = RemoteEndpoint::LocalDir(PathBuf::from("/tmp/remote"));
        let (k, v) = ep.to_db_cols();
        assert_eq!(RemoteEndpoint::from_db_cols(&k, &v).unwrap(), ep);
    }

    #[test]
    fn wizard_listing_walks_only_on_path_change_or_explicit_refresh() {
        let scratch = tempfile::tempdir().unwrap();
        let left = scratch.path().join("left");
        let right = scratch.path().join("right");
        for path in [&left, &right] {
            fs::create_dir(path).unwrap();
            fs::write(path.join("note.txt"), b"fixture").unwrap();
        }
        let mut reads = 0;
        let mut cache = None;
        let collection = CloudCollection {
            display_path: "Data/Notes".into(),
            folder_id: "notes-id".into(),
            ancestor_ids: vec!["parent-id".into()],
        };
        let start = Instant::now();
        for indexes in [0, 1, 0, 1, 0] {
            let result = cached_local_listing(&mut cache, &left, || {
                reads += 1;
                list_local_endpoint(&left, &mut |_| Ok(()))
            })
            .unwrap()
            .inventory(
                &collection,
                &if indexes == 0 {
                    BTreeSet::new()
                } else {
                    BTreeSet::from(["*.txt".into()])
                },
            )
            .unwrap();
            assert_eq!(result.file_count, 1 - indexes);
        }
        assert_eq!(reads, 1);
        eprintln!(
            "One fixture walk plus five projections took {:?}",
            start.elapsed()
        );
        cached_local_listing(&mut cache, &right, || {
            reads += 1;
            list_local_endpoint(&right, &mut |_| Ok(()))
        })
        .unwrap();
        assert_eq!(reads, 2);
        let mut fresh = None;
        cached_local_listing(&mut fresh, &right, || {
            reads += 1;
            list_local_endpoint(&right, &mut |_| Ok(()))
        })
        .unwrap();
        assert_eq!(reads, 3);
    }
}
