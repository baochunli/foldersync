//! View-model contract between the NSH interface and the synchronization manager (§16).
//!
//! Snapshots are immutable data projected for rendering; commands carry only
//! identifiers and user intent — never secrets, raw shell strings, or rclone
//! command lines.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rclone_adapter::SignInFailure;
use sync_core::archive::ArchiveCandidate;
use sync_core::{
    AccountId, AvailableAction, CloudCollection, DEFAULT_EXCLUSIONS, Execution, Intent,
    LastRunSummary, MappingId, MappingState, Readiness, RunId, RunOutcome, SUGGESTED_EXCLUSIONS,
    VolumeIdentity, VolumeKind, available_actions, status_text,
};
use sync_manager::{
    AdoptionChoice, AdoptionComparison, AdoptionGroup, ArchiveChoice, ArchiveChoiceOrigin,
    ArchiveChoices, ArchiveStatus, ArchiveSuggestion, ExclusionMatch, FilterMigrationPhase,
    NameRename, NameRenameBatch, init::SuggestedFolderInventory,
};

use sync_manager::StoppedFirstSync;

pub(crate) const STOPPED_RUN_MESSAGE: &str =
    "Stopped. Nothing was lost — the next sync picks up where this one stopped.";

pub(crate) const SYNC_ALL_NOW_LABEL: &str = "Sync all now";
pub(crate) const CHANGE_NOTICED_LABEL: &str = "Change noticed — waiting to sync";
pub(crate) const DRIVE_UPLOAD_LIMIT_PAUSE: &str = "Paused — Google Drive daily upload limit";

/// Top-level route shown in the main window content area.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenRoute {
    /// Overview grouped by volume (or Welcome when no account/mappings exist).
    Overview,
    /// Detail view for one mapping.
    MappingDetail(MappingId),
    /// 6-step Add-mapping flow (and First sync progress view).
    AddMapping,
    /// Live activity, queue, recent events, and expandable raw log.
    Activity,
    /// Run-specific log and recovery copies inspection (§12, uit3-review1 #9).
    RunInspection {
        mapping_id: MappingId,
        run_id: RunId,
    },
    /// Ordered attention cards for held mappings and unreviewed outcomes.
    Attention,
    /// Guided recovery checklist for one mapping in `RecoveryRequired`.
    Recovery(MappingId),
    /// Connected accounts, access status, reconnect, and remove.
    Accounts,
    /// General preferences and Diagnostics tab.
    Preferences,
}

impl ScreenRoute {
    /// Sidebar section identifier highlighted for this route.
    pub fn sidebar_id(&self) -> &'static str {
        match self {
            Self::Overview | Self::MappingDetail(_) | Self::AddMapping => "overview",
            Self::Activity | Self::RunInspection { .. } => "activity",
            Self::Attention | Self::Recovery(_) => "attention",
            Self::Accounts => "accounts",
            Self::Preferences => "preferences",
        }
    }
}

/// Visual tone for status pills, icons, and attention borders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Completed / healthy.
    Ok,
    /// Active run / primary accent.
    Run,
    /// Needs review, waiting for volume, conflicts, or low space.
    Attn,
    /// Blocking error: sign-in expired, recovery required, blocked wizard review.
    Err,
    /// Neutral: paused, queued, stopping, draft.
    Neutral,
}

/// Semantic icon shape paired with every state so color is never the only signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    Grid,
    Pulse,
    Alert,
    User,
    Gear,
    DriveExternal,
    DriveInternal,
    DriveMissing,
    Cloud,
    Check,
    Sync,
    Clock,
    Pause,
    Bang,
    Octagon,
    Key,
    Dash,
    Folder,
    Archive,
    Plus,
    Play,
    Stop,
    Swap,
}

/// Active transfer progress phase shown on Activity and Overview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunPhase {
    CreatingArchive {
        folder: String,
        bytes: u64,
        total: u64,
    },
    /// Listing and comparing both sides: indeterminate bar + elapsed time only.
    StoppingArchive,
    Scanning {
        /// Elapsed seconds since the run started.
        elapsed_secs: u64,
    },
    Transferring {
        progress: TransferProgress,
        elapsed_secs: u64,
    },
    /// Graceful stop in flight (~90 seconds).
    Stopping { elapsed_secs: u64 },
}

/// Snapshot of an actively running or stopping job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRunSnapshot {
    pub run_id: RunId,
    pub mapping_id: MappingId,
    pub mapping_name: String,
    pub volume_name: String,
    pub started_label: String,
    pub trigger_label: String,
    pub phase: RunPhase,
}

impl ActiveRunSnapshot {
    pub fn transfer_progress(&self) -> Option<&TransferProgress> {
        match &self.phase {
            RunPhase::Transferring { progress, .. } => Some(progress),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransferProgress {
    pub bytes_transferred: u64,
    pub files_transferred: u64,
    pub expected_bytes: Option<u64>,
    pub expected_files: Option<u64>,
    pub bytes_per_second: Option<u64>,
    pub eta_seconds: Option<u64>,
}

impl TransferProgress {
    pub fn percent(&self) -> Option<u8> {
        let (done, total) = self.expected_bytes.map_or(
            (self.files_transferred, self.expected_files.unwrap_or(0)),
            |total| (self.bytes_transferred, total),
        );
        (total > 0).then(|| (u128::from(done) * 100 / u128::from(total)).min(99) as u8)
    }

    pub fn line(&self) -> String {
        let bytes = format_bytes(self.bytes_transferred);
        let files = format_count(self.files_transferred);
        match (self.expected_bytes, self.expected_files) {
            (Some(total_bytes), Some(total_files)) if total_bytes > 0 || total_files > 0 => {
                let total_bytes = format_bytes(total_bytes).replace(".0 ", " ");
                let unit = if total_files == 1 { "file" } else { "files" };
                let total_files = format_count(total_files);
                let mut line =
                    format!("{bytes} of {total_bytes} · {files} of {total_files} {unit}");
                if let Some(eta) = self.eta_seconds.filter(|eta| *eta > 0) {
                    line.push_str(&format!(" · about {} left", format_eta(eta)));
                }
                line
            }
            (None, Some(total)) => {
                let unit = if total == 1 { "file" } else { "files" };
                format!("{files} of {} {unit} copied", format_count(total))
            }
            _ => {
                let unit = if self.files_transferred == 1 {
                    "file"
                } else {
                    "files"
                };
                let mut line = format!("{bytes} · {files} {unit} so far");
                if let Some(rate) = self.bytes_per_second {
                    line.push_str(&format!(" · {}/s", format_bytes(rate)));
                }
                line
            }
        }
    }
}

pub(crate) fn format_count(count: u64) -> String {
    let digits = count.to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.bytes().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(char::from(digit));
    }
    grouped
}

fn format_eta(seconds: u64) -> String {
    if seconds < 10 * 60 {
        let minutes = (seconds.saturating_add(30) / 60).max(1);
        return format!("{minutes} min");
    }
    let minutes = (seconds.saturating_add(150) / 300) * 5;
    if minutes < 60 {
        return format!("{minutes} min");
    }
    let hours = seconds.saturating_add(1_800) / 3_600;
    if hours < 24 {
        return format!("{hours} h");
    }
    let days = hours / 24;
    let day_unit = if days == 1 { "day" } else { "days" };
    let hours = hours % 24;
    if hours == 0 {
        format!("{days} {day_unit}")
    } else {
        format!("{days} {day_unit} {hours} h")
    }
}

#[cfg(test)]
#[test]
fn transfer_progress_formats_counts_rates_and_eta() {
    let mut progress = TransferProgress {
        bytes_transferred: 41_000_000_000,
        files_transferred: 31_121,
        bytes_per_second: Some(3_500_000),
        ..Default::default()
    };
    assert_eq!(progress.percent(), None);
    assert_eq!(progress.line(), "41.0 GB · 31,121 files so far · 3.5 MB/s");
    progress.expected_bytes = Some(230_000_000_000);
    progress.expected_files = Some(400_641);
    progress.eta_seconds = Some(38 * 3_600 + 311);
    assert_eq!(progress.percent(), Some(17));
    assert_eq!(
        progress.line(),
        "41.0 GB of 230 GB · 31,121 of 400,641 files · about 1 day 14 h left"
    );
    progress.bytes_transferred = u64::MAX;
    assert_eq!(progress.percent(), Some(99));
    progress.expected_bytes = Some(0);
    assert_eq!(progress.percent(), None);
    assert_eq!(format_eta(300), "5 min");
    assert_eq!(format_eta(3 * 3_600 + 381), "3 h");
    assert_eq!(format_eta(48 * 3_600), "2 days");
}

/// Reason a mapping is held or has a special modifier on top of its state machine state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusModifier {
    None,
    /// Last completed run produced conflict copies not yet marked reviewed.
    UnreviewedConflicts {
        count: usize,
        paths: Vec<String>,
    },
    /// Last run failed transiently; automatic retry is scheduled.
    RetryPending {
        retry_at: String,
    },
    /// Never completed a run yet while Ready / Idle / Enabled.
    NeverCompleted,
    /// Paused on a specific date.
    PausedOn {
        date_label: String,
    },
    /// Queued behind an active run.
    QueuedBehind {
        active_name: String,
    },
    /// Auth problem kind (expired vs locked keychain).
    AuthProblem {
        account_label: String,
        keychain_locked: bool,
    },
    /// Endpoint change detail.
    EndpointChange {
        is_cloud: bool,
        expected_id: String,
        found_id: String,
    },
    StoppedFirstSync(StoppedFirstSync),
    /// Recovery cause detail.
    RecoveryCause {
        kind: RecoveryCauseKind,
        detail: String,
        recovery_copies_count: usize,
        ambiguous_ownership: bool,
    },
}

/// Distinct recovery-required causes from the spec (§5.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryCauseKind {
    Interrupted,
    DeletionLimit,
    EarlierSyncRunning,
}

/// Immutable snapshot of one storage volume (Internal SSD, WorkSSD, PhotoSSD, ArchiveSSD).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeSnapshot {
    pub identity: VolumeIdentity,
    pub display_name: String,
    pub filesystem: String,
    pub connected: bool,
    pub total_gb: u64,
    pub free_gb: u64,
    pub free_bytes: Option<u64>,
    pub free_label: String,
    pub total_label: String,
    /// Used percentage (0..=100) for the capacity meter bar.
    pub used_percent: u8,
    pub low_space: bool,
    pub last_seen_label: Option<String>,
}

pub(crate) fn is_low_space(free_bytes: u64, used_percent: u8) -> bool {
    free_bytes < 10_000_000_000 || (used_percent >= 95 && free_bytes < 50_000_000_000)
}

#[cfg(test)]
#[test]
fn low_space_thresholds() {
    const GB: u64 = 1_000_000_000;
    // 3.6 TB with 178 GB free and 500 GB with 20 GB free.
    assert!(!is_low_space(178 * GB, 95));
    assert!(is_low_space(20 * GB, 96));
    assert!(is_low_space(5 * GB, 25));
    assert!(is_low_space(10 * GB - 1, 94));
    assert!(!is_low_space(10 * GB, 94));
    assert!(is_low_space(50 * GB - 1, 95));
    assert!(!is_low_space(50 * GB, 95));
}

/// Summary of one historical run shown in Mapping detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecordSnapshot {
    pub run_id: RunId,
    pub can_inspect: bool,
    pub started_label: String,
    pub duration_label: String,
    pub result_label: String,
    pub result_tone: Tone,
    pub result_icon: IconKind,
    pub changes_label: String,
}

/// Unreviewed conflict notice stored independently of transient status modifiers
/// so Pause/Resume/SyncReady never erase it, and Mark as reviewed clears ONLY
/// this notice while preserving `RunOutcome::SuccessWithConflicts` (Q5, #7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreviewedConflicts {
    pub run_id: RunId,
    pub paths: Vec<String>,
}

/// One recovery copy preserved by a run (§12).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryCopyItem {
    pub side_label: String,
    pub is_remote: bool,
    pub relative_path: String,
    pub size_label: String,
}

/// Run-specific log and recovery copies view (§12, uit3-review1 #9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectedRunSnapshot {
    pub run_id: RunId,
    pub mapping_id: MappingId,
    pub mapping_name: String,
    pub started_label: String,
    pub finished_label: String,
    pub duration_label: String,
    pub outcome: String,
    pub copied: String,
    pub totals: Option<String>,
    pub key_errors: Vec<String>,
    pub sign_in_failure: Option<SignInFailure>,
    pub next_step: String,
    pub log_lines: Vec<String>,
    pub log_path: Option<String>,
    /// True only when the run's `output.ndjson` actually exists on disk (HIGH #9).
    pub log_exists: bool,
    pub recovery_copies: Vec<RecoveryCopyItem>,
    pub copy_notice: Option<String>,
}

/// Live recovery checklist evidence loaded from `InspectRecovery` (§5.6, #9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryChecklistData {
    pub mapping_id: MappingId,
    pub inspected: bool,
    pub is_paused: bool,
    pub orphan_alive: Option<bool>,
    pub has_ambiguous_case: bool,
    pub has_lock_file: bool,
    pub workdir_files: Vec<String>,
    pub cause: String,
    pub next_step: String,
    pub latest_run_id: Option<RunId>,
    pub recovery_copies: Vec<RecoveryCopyItem>,
    /// True only after endpoint roots and access markers were verified during inspection (HIGH #9).
    pub identities_verified: bool,
    /// Human-readable result of the identity check.
    pub identity_check_detail: String,
}

/// An estimate published by the scheduler. Local changes may prompt an earlier check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledCheck {
    pub at: chrono::DateTime<chrono::Utc>,
    pub retry: bool,
}

#[test]
fn scheduled_check_formats_minutes_hours_and_days() {
    let now = "2026-01-01T00:00:00Z".parse().unwrap();
    for (seconds, expected) in [
        (0, "Next check due now"),
        (42, "Next check in under a minute"),
        (60, "Next check in about 1 minute"),
        (3600, "Next check in about 1 hour"),
        (19 * 3600, "Next check in about 19 hours"),
        (25 * 3600, "Next check in about 25 hours"),
        (2 * 86_400, "Next check in about 2 days"),
    ] {
        let check = ScheduledCheck {
            at: now + chrono::TimeDelta::seconds(seconds),
            retry: false,
        };
        assert_eq!(check.label(now, true), expected);
    }
}

impl ScheduledCheck {
    pub fn label(self, now: chrono::DateTime<chrono::Utc>, include_subject: bool) -> String {
        let seconds = (self.at - now).num_seconds();
        let when = if seconds <= 0 {
            "due now".to_owned()
        } else if seconds < 60 {
            "in under a minute".to_owned()
        } else {
            let (unit, span) = if seconds >= 2 * 86_400 {
                ("day", 86_400)
            } else if seconds >= 3600 {
                ("hour", 3600)
            } else {
                ("minute", 60)
            };
            let count = (seconds + span / 2) / span;
            format!(
                "in about {count} {unit}{}",
                if count == 1 { "" } else { "s" }
            )
        };
        if self.retry {
            format!("Retry {when}")
        } else if include_subject {
            format!("Next check {when}")
        } else {
            let mut label = when;
            label[..1].make_ascii_uppercase();
            label
        }
    }
}

/// Immutable snapshot of one mapping for UI rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappingSnapshot {
    pub id: MappingId,
    pub display_name: String,
    pub account_id: AccountId,
    pub account_email: String,
    pub cloud_path: String,
    pub cloud_folder_id: String,
    pub local_path: String,
    pub volume_id: VolumeIdentity,
    pub volume_name: String,
    pub state: MappingState,
    pub last_run: Option<LastRunSummary>,
    pub last_engine_run_id: Option<RunId>,
    pub recovery_run_id: Option<RunId>,
    pub upload_limit_resume_at: Option<chrono::DateTime<chrono::Utc>>,
    pub first_sync_progress: Option<sync_manager::snapshot::FirstSyncProgress>,
    pub last_completed_label: String,
    pub modifier: StatusModifier,
    /// Persistent unreviewed conflict notice (independent of Pause/Queued modifiers).
    pub unreviewed_conflicts: Option<UnreviewedConflicts>,
    pub available_actions: Vec<AvailableAction>,
    pub scheduling_enabled: bool,
    pub adoption_pending: bool,
    pub filter_migration_held: bool,
    pub archive_move_held: bool,
    pub archive_move_cause: Option<String>,
    pub volume_issue: Option<String>,
    pub schedule_minutes: u32,
    pub next_check_label: String,
    pub next_check: Option<ScheduledCheck>,
    pub change_watch: Option<sync_manager::snapshot::ChangeWatchSnapshot>,
    pub change_watch_unavailable_reason: Option<String>,
    pub drive_feed_error: Option<sync_manager::snapshot::DriveFeedErrorSnapshot>,
    pub included_subfolders: usize,
    pub total_subfolders: usize,
    pub included_size_label: String,
    pub total_size_label: String,
    pub excluded_subfolders: Vec<(String, String)>,
    pub custom_exclusions: Vec<String>,
    pub archived_originals_root: Option<PathBuf>,
    pub local_recovery_path: String,
    pub local_recovery_volume: Option<RecoveryVolume>,
    pub recovery_change_blocker: Option<String>,
    pub recovery_change_error: Option<String>,
    pub previous_local_recovery_paths: Vec<String>,
    pub local_recovery_size_label: String,
    pub cloud_recovery_path: String,
    pub found_symlinks: Vec<String>,
    pub recent_runs: Vec<RunRecordSnapshot>,
    pub name_rename_history: Result<Arc<[NameRenameBatch]>, String>,
    pub generation: u32,
    pub fingerprint: String,
    pub engine_options: Vec<String>,
    /// True for extra demo rows in the §6 state showcase section (keeps §2 volume counts intact).
    pub is_variant_showcase: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryVolume {
    pub identity: VolumeIdentity,
    pub display_name: String,
}

/// Presented status triad derived from `MappingSnapshot` per spec §6 precedence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentedStatus {
    pub pill_label: Option<String>,
    pub pill_tone: Tone,
    pub icon: IconKind,
    pub status_line: String,
    pub why_line: Option<String>,
    pub secondary_link: Option<StatusLink>,
    pub sync_now_enabled: bool,
    pub show_stop: bool,
    pub show_force_stop: bool,
    pub show_pause: bool,
    pub show_resume: bool,
    pub is_draft: bool,
    pub needs_init: bool,
    pub sync_now_tooltip: Option<&'static str>,
}

/// Inline action link shown on an Overview row's why/next line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusLink {
    ShowConflicts,
    StartRecovery,
    Reconnect,
    ReviewEndpoint,
}

impl StatusLink {
    pub fn label(self) -> &'static str {
        match self {
            Self::ShowConflicts => "Show conflicts",
            Self::StartRecovery => "Start recovery…",
            Self::Reconnect => "Reconnect…",
            Self::ReviewEndpoint => "Review…",
        }
    }
}

impl MappingSnapshot {
    pub(crate) fn latest_inspectable_run_id(&self) -> Option<&RunId> {
        self.recent_runs
            .iter()
            .find(|run| run.can_inspect)
            .map(|run| &run.run_id)
            .or(self.last_engine_run_id.as_ref())
    }

    pub(crate) fn pending_retry(&self) -> Option<(chrono::DateTime<chrono::Utc>, bool)> {
        if !matches!(
            self.state.execution,
            Execution::Idle | Execution::Interrupted
        ) {
            return None;
        }
        let readiness = self.state.readiness();
        if matches!(readiness, Readiness::Ready | Readiness::NeedsInitialization)
            && let Some(at) = self.upload_limit_resume_at
        {
            return Some((at, true));
        }
        if readiness == Readiness::NeedsInitialization {
            return self
                .next_check
                .filter(|check| check.retry)
                .map(|check| (check.at, false));
        }
        None
    }

    pub(crate) fn retry_label(&self, scheduling_paused: bool) -> Option<String> {
        let (at, _) = self.pending_retry()?;
        let time = at.with_timezone(&chrono::Local).format("%b %-d, %-I:%M %p");
        Some(
            if scheduling_paused || self.state.intent == Intent::Paused {
                format!("Can continue after {time} · scheduling is paused")
            } else {
                format!("Expected to continue after {time}")
            },
        )
    }

    pub(crate) fn awaiting_first_sync_retry(&self) -> bool {
        self.state.readiness() == Readiness::NeedsInitialization && self.pending_retry().is_some()
    }

    pub(crate) fn first_sync_progress_label(&self) -> Option<String> {
        let progress = self.first_sync_progress?;
        let mut label = match progress.total_files {
            Some(total) => format!(
                "{} of {} files copied",
                format_count(progress.files_copied),
                format_count(total)
            ),
            None => format!("{} files copied", format_count(progress.files_copied)),
        };
        if let Some(copied) = progress.bytes_copied {
            let verb = if self.upload_limit_resume_at.is_some() {
                "uploaded"
            } else {
                "copied"
            };
            label.push_str(&format!(" · {} {verb}", format_bytes(copied)));
            if let Some(total) = progress.total_bytes {
                label.push_str(&format!(
                    " · {} remaining",
                    format_bytes(total.saturating_sub(copied))
                ));
            }
        }
        Some(label)
    }

    pub(crate) fn can_continue_adoption(&self) -> bool {
        self.adoption_pending
            && matches!(
                self.state.execution,
                Execution::Idle | Execution::Interrupted
            )
    }

    pub(crate) fn was_stopped(&self) -> bool {
        self.last_run
            .is_some_and(|run| run.outcome == RunOutcome::Stopped)
    }

    pub(crate) fn uses_manual_first_sync_resume(&self) -> bool {
        self.pending_retry().is_none()
            && matches!(self.modifier, StatusModifier::StoppedFirstSync(_))
            && (!self.was_stopped()
                || (self.next_check.is_none() && self.state.intent == Intent::Enabled))
    }

    pub(crate) fn recovery_change_blocker(&self) -> Option<&str> {
        self.recovery_change_blocker.as_deref().or(
            match (self.state.execution, self.state.readiness()) {
                (Execution::Idle, Readiness::RecoveryRequired) => {
                    Some("Resolve the recovery hold before changing the recovery folder.")
                }
                (Execution::Idle, Readiness::Unconfigured | Readiness::NeedsInitialization) => {
                    Some("Finish first sync before changing the recovery folder.")
                }
                (Execution::Idle, _) => None,
                _ => Some("Wait for the current sync to finish."),
            },
        )
    }

    fn volume_hold(&self) -> (String, VolumeHold) {
        match self.volume_issue.as_deref() {
            Some(issue) if issue.starts_with("A different disk named ") => {
                (issue.to_owned(), VolumeHold::WrongDisk)
            }
            Some(issue) if issue.starts_with("Can’t access ") => (
                format!("Can’t access {}", self.volume_name),
                VolumeHold::Inaccessible,
            ),
            _ => (
                format!("Waiting for {}", self.volume_name),
                VolumeHold::Missing,
            ),
        }
    }

    pub fn volume_attention(&self) -> AttentionItem {
        let (title, hold) = self.volume_hold();
        let (cause, what_did, next_step) = match hold {
            VolumeHold::WrongDisk => (
                "The connected disk doesn’t match this mapping.".to_owned(),
                "Held the mapping to avoid syncing with a different disk.".to_owned(),
                "Connect the disk selected during setup.".to_owned(),
            ),
            VolumeHold::Inaccessible => (
                format!(
                    "{}.",
                    self.volume_issue
                        .as_deref()
                        .unwrap_or(&title)
                        .trim_end()
                        .trim_end_matches('.')
                ),
                "Held the mapping because the local folder couldn’t be checked.".to_owned(),
                "Check disk permissions, then choose Check again.".to_owned(),
            ),
            VolumeHold::Missing => (
                format!("{} isn’t connected right now.", self.volume_name),
                "Held the mapping while the disk is disconnected.".to_owned(),
                format!(
                    "Connect {}. FolderSync rechecks it automatically.",
                    self.volume_name
                ),
            ),
        };
        AttentionItem {
            id: format!("attn-vol-{}", self.id),
            priority: AttentionPriority::VolumeMissing,
            mapping_id: Some(self.id.clone()),
            mapping_name: Some(self.display_name.clone()),
            pill_label: "Waiting".to_owned(),
            pill_tone: Tone::Attn,
            icon: IconKind::DriveMissing,
            is_error_accent: false,
            title,
            cause,
            what_did,
            next_step,
            kind: AttentionKind::VolumeMissing {
                can_check_again: hold == VolumeHold::Inaccessible,
            },
        }
    }

    /// Computes the exact status wording, icon shape, pill, and button enablement
    /// per `ui-spec.md` §6 and `sync_core::status_text` / `available_actions`.
    pub fn presented_status(
        &self,
        active_run: Option<&ActiveRunSnapshot>,
        scheduling_paused: bool,
    ) -> PresentedStatus {
        let state = &self.state;
        let readiness = state.readiness();
        let execution = state.execution;
        let intent = state.intent;
        let mut core_text = status_text(
            state,
            &self.display_name,
            &self.volume_name,
            self.last_run.as_ref(),
        );
        let retry_held = scheduling_paused || !self.scheduling_enabled;
        if retry_held && core_text == "Last run failed — will retry" {
            core_text = "Last run failed".to_owned();
        }
        let actions = available_actions(state);

        let paused_suffix = if intent == Intent::Paused
            && !matches!(
                (readiness, execution),
                (Readiness::Ready, Execution::Idle) | (Readiness::Unconfigured, _)
            ) {
            Some("Paused by you")
        } else {
            None
        };

        // 1. Stopping
        if execution == Execution::Stopping {
            let stopping_archive = active_run.is_some_and(|run| {
                run.mapping_id == self.id && matches!(run.phase, RunPhase::StoppingArchive)
            });
            let elapsed = active_run
                .filter(|r| r.mapping_id == self.id)
                .and_then(|r| match r.phase {
                    RunPhase::Stopping { elapsed_secs } => Some(format_mm_ss(elapsed_secs)),
                    _ => None,
                })
                .unwrap_or_else(|| "0:24".to_owned());
            return PresentedStatus {
                pill_label: Some("Stopping".to_owned()),
                pill_tone: Tone::Neutral,
                icon: IconKind::Stop,
                status_line: if stopping_archive {
                    "Stopping archive".to_owned()
                } else {
                    format!("Stopping · {elapsed}")
                },
                why_line: Some(if stopping_archive {
                    "Finishing archive cleanup".to_owned()
                } else {
                    "Letting the current step finish (about 90 seconds)".to_owned()
                }),
                secondary_link: None,
                sync_now_enabled: false,
                show_stop: false,
                show_force_stop: !stopping_archive,
                show_pause: intent == Intent::Enabled,
                show_resume: intent == Intent::Paused,
                is_draft: false,
                needs_init: false,
                sync_now_tooltip: Some("Wait for the current run to stop"),
            };
        }

        // 2. Running
        if execution == Execution::Running {
            let run_line = active_run
                .filter(|r| r.mapping_id == self.id)
                .map(|r| match &r.phase {
                    RunPhase::CreatingArchive {
                        folder,
                        bytes,
                        total,
                    } => archive_progress_label(folder, *bytes, *total),
                    RunPhase::Scanning { elapsed_secs } => {
                        format!(
                            "Scanning {} · {}",
                            self.display_name,
                            format_duration(*elapsed_secs)
                        )
                    }
                    RunPhase::Transferring { progress, .. } => progress.line(),
                    RunPhase::StoppingArchive => "Stopping archive".to_owned(),
                    RunPhase::Stopping { elapsed_secs } => {
                        format!("Stopping · {}", format_mm_ss(*elapsed_secs))
                    }
                })
                .unwrap_or_else(|| format!("{core_text} · 1m 04s"));

            let status_line = if intent == Intent::Paused {
                format!("{run_line} · pause requested")
            } else {
                run_line
            };

            return PresentedStatus {
                pill_label: Some("Running".to_owned()),
                pill_tone: Tone::Run,
                icon: IconKind::Sync,
                status_line,
                why_line: None,
                secondary_link: None,
                sync_now_enabled: false,
                show_stop: true,
                show_force_stop: false,
                show_pause: intent == Intent::Enabled,
                show_resume: intent == Intent::Paused,
                is_draft: false,
                needs_init: false,
                sync_now_tooltip: None,
            };
        }

        if let Some((_, upload_limited)) = self.pending_retry() {
            return PresentedStatus {
                pill_label: None,
                pill_tone: Tone::Neutral,
                icon: IconKind::Pause,
                status_line: if upload_limited {
                    DRIVE_UPLOAD_LIMIT_PAUSE.to_owned()
                } else {
                    match &self.modifier {
                        StatusModifier::StoppedFirstSync(stopped) => stopped.cause.clone(),
                        _ => None,
                    }
                    .unwrap_or_else(|| "First sync paused by a temporary problem".to_owned())
                },
                why_line: self.retry_label(scheduling_paused),
                secondary_link: None,
                sync_now_enabled: false,
                show_stop: false,
                show_force_stop: false,
                show_pause: intent == Intent::Enabled,
                show_resume: intent == Intent::Paused,
                is_draft: false,
                needs_init: false,
                sync_now_tooltip: None,
            };
        }

        let first_sync = readiness == Readiness::NeedsInitialization
            && matches!(&self.modifier, StatusModifier::StoppedFirstSync(stopped) if stopped.cause.is_none());
        if self.was_stopped()
            && execution == Execution::Idle
            && (readiness == Readiness::Ready || first_sync)
        {
            let status_line = if intent == Intent::Paused {
                "Stopped · paused by you".to_owned()
            } else if let Some(check) = self.next_check.filter(|_| !scheduling_paused) {
                format!(
                    "Stopped — will continue at {}",
                    check.at.with_timezone(&chrono::Local).format("%H:%M")
                )
            } else {
                "Stopped".to_owned()
            };
            return PresentedStatus {
                pill_label: Some("Stopped".to_owned()),
                pill_tone: Tone::Neutral,
                icon: IconKind::Stop,
                status_line,
                why_line: Some(STOPPED_RUN_MESSAGE.to_owned()),
                secondary_link: self
                    .unreviewed_conflicts
                    .as_ref()
                    .map(|_| StatusLink::ShowConflicts),
                sync_now_enabled: actions.contains(&AvailableAction::RunNow),
                show_stop: false,
                show_force_stop: false,
                show_pause: intent == Intent::Enabled,
                show_resume: intent == Intent::Paused,
                is_draft: false,
                needs_init: false,
                sync_now_tooltip: None,
            };
        }

        if let StatusModifier::StoppedFirstSync(stopped) = &self.modifier {
            let needs_sign_in = readiness == Readiness::AuthenticationRequired;
            return PresentedStatus {
                pill_label: needs_sign_in.then(|| "Sign-in failed".to_owned()),
                pill_tone: if needs_sign_in {
                    Tone::Attn
                } else {
                    Tone::Neutral
                },
                icon: IconKind::Stop,
                status_line: stopped.status_text(),
                why_line: stopped.cause.clone(),
                secondary_link: needs_sign_in.then_some(StatusLink::Reconnect),
                sync_now_enabled: false,
                show_stop: false,
                show_force_stop: false,
                show_pause: false,
                show_resume: false,
                is_draft: false,
                needs_init: false,
                sync_now_tooltip: None,
            };
        }

        // 3. Readiness other than Ready
        match readiness {
            Readiness::Unconfigured => {
                return PresentedStatus {
                    pill_label: Some("Not set up".to_owned()),
                    pill_tone: Tone::Neutral,
                    icon: IconKind::Dash,
                    status_line: "Setup not finished".to_owned(),
                    why_line: Some("Nothing has been synced. Automatic sync is off.".to_owned()),
                    secondary_link: None,
                    sync_now_enabled: false,
                    show_stop: false,
                    show_force_stop: false,
                    show_pause: false,
                    show_resume: false,
                    is_draft: true,
                    needs_init: false,
                    sync_now_tooltip: None,
                };
            }
            Readiness::NeedsInitialization => {
                let why = match paused_suffix {
                    Some(p) => format!("{p} · automatic sync starts after the first sync."),
                    None => "Automatic sync starts after the first sync is checked.".to_owned(),
                };
                return PresentedStatus {
                    pill_label: Some("Not set up".to_owned()),
                    pill_tone: Tone::Attn,
                    icon: IconKind::Dash,
                    status_line: "First sync needed".to_owned(),
                    why_line: Some(why),
                    secondary_link: None,
                    sync_now_enabled: false,
                    show_stop: false,
                    show_force_stop: false,
                    show_pause: intent == Intent::Enabled,
                    show_resume: intent == Intent::Paused,
                    is_draft: false,
                    needs_init: true,
                    sync_now_tooltip: Some("Finish first sync setup first"),
                };
            }
            Readiness::VolumeUnavailable => {
                let (status_line, hold) = self.volume_hold();
                let why = if hold != VolumeHold::Missing {
                    let next = if hold == VolumeHold::WrongDisk {
                        "Connect the disk selected during setup."
                    } else {
                        "Check the disk’s permissions."
                    };
                    if intent == Intent::Paused {
                        format!("Paused by you · {next}")
                    } else {
                        next.to_owned()
                    }
                } else if intent == Intent::Paused {
                    format!(
                        "Paused by you · stays paused when {} returns.",
                        self.volume_name
                    )
                } else {
                    "Nothing is deleted in the cloud while the drive is away.".to_owned()
                };
                return PresentedStatus {
                    pill_label: Some("Waiting".to_owned()),
                    pill_tone: Tone::Attn,
                    icon: IconKind::DriveMissing,
                    status_line,
                    why_line: Some(why),
                    secondary_link: None,
                    sync_now_enabled: false,
                    show_stop: false,
                    show_force_stop: false,
                    show_pause: intent == Intent::Enabled,
                    show_resume: intent == Intent::Paused,
                    is_draft: false,
                    needs_init: false,
                    sync_now_tooltip: Some("Resolve the disk issue to sync"),
                };
            }
            Readiness::AuthenticationRequired => {
                let (status_line, why_line) = match &self.modifier {
                    StatusModifier::AuthProblem {
                        keychain_locked: true,
                        ..
                    } => (
                        "Keychain is locked".to_owned(),
                        Some("Unlock the login keychain, then choose Check again.".to_owned()),
                    ),
                    StatusModifier::AuthProblem { account_label, .. } => (
                        format!("Sign-in for {account_label} has expired"),
                        paused_suffix.map(|p| format!("{p}.")),
                    ),
                    _ => (
                        format!("Sign-in for {} has expired", self.account_id),
                        paused_suffix.map(|p| format!("{p}.")),
                    ),
                };
                return PresentedStatus {
                    pill_label: Some("Sign-in required".to_owned()),
                    pill_tone: Tone::Err,
                    icon: IconKind::Key,
                    status_line,
                    why_line,
                    secondary_link: Some(StatusLink::Reconnect),
                    sync_now_enabled: false,
                    show_stop: false,
                    show_force_stop: false,
                    show_pause: intent == Intent::Enabled,
                    show_resume: intent == Intent::Paused,
                    is_draft: false,
                    needs_init: false,
                    sync_now_tooltip: Some("Reconnect the account first"),
                };
            }
            Readiness::EndpointChanged => {
                let status_line = match &self.modifier {
                    StatusModifier::EndpointChange {
                        is_cloud: false, ..
                    } => "Local folder changed".to_owned(),
                    _ => "Cloud folder changed".to_owned(),
                };
                let why = match paused_suffix {
                    Some(p) => format!("{p} · held until you review it"),
                    None => "Held until you review it".to_owned(),
                };
                return PresentedStatus {
                    pill_label: Some("Review needed".to_owned()),
                    pill_tone: Tone::Attn,
                    icon: IconKind::Bang,
                    status_line,
                    why_line: Some(why),
                    secondary_link: Some(StatusLink::ReviewEndpoint),
                    sync_now_enabled: false,
                    show_stop: false,
                    show_force_stop: false,
                    show_pause: intent == Intent::Enabled,
                    show_resume: intent == Intent::Paused,
                    is_draft: false,
                    needs_init: false,
                    sync_now_tooltip: Some("Review the changed folder first"),
                };
            }
            Readiness::RecoveryRequired => {
                let status_line = match &self.modifier {
                    StatusModifier::RecoveryCause {
                        kind: RecoveryCauseKind::DeletionLimit,
                        ..
                    } => "Stopped by the deletion limit".to_owned(),
                    StatusModifier::RecoveryCause {
                        kind: RecoveryCauseKind::EarlierSyncRunning,
                        ..
                    } => "Earlier sync still running".to_owned(),
                    StatusModifier::RecoveryCause { detail, .. } if !detail.is_empty() => {
                        detail.clone()
                    }
                    _ => match self.last_run {
                        Some(r) => format!("Last run was interrupted at {}", r.completed_at),
                        None => core_text,
                    },
                };
                let why = match paused_suffix {
                    Some(p) => format!("{p} · held until recovery"),
                    None => "Held until recovery".to_owned(),
                };
                return PresentedStatus {
                    pill_label: Some("Recovery required".to_owned()),
                    pill_tone: Tone::Err,
                    icon: IconKind::Octagon,
                    status_line,
                    why_line: Some(why),
                    secondary_link: Some(StatusLink::StartRecovery),
                    sync_now_enabled: false,
                    show_stop: false,
                    show_force_stop: false,
                    show_pause: intent == Intent::Enabled,
                    show_resume: intent == Intent::Paused,
                    is_draft: false,
                    needs_init: false,
                    sync_now_tooltip: Some("Complete recovery first"),
                };
            }
            Readiness::Ready => {}
        }

        // 4. Queued
        if execution == Execution::Queued {
            let status_line = match &self.modifier {
                StatusModifier::QueuedBehind { active_name } => {
                    format!("Runs after {active_name}")
                }
                _ => match active_run {
                    Some(run) => format!("Runs after {}", run.mapping_name),
                    None => "Queued to sync".to_owned(),
                },
            };
            return PresentedStatus {
                pill_label: Some("Queued".to_owned()),
                pill_tone: Tone::Neutral,
                icon: IconKind::Clock,
                status_line,
                why_line: None,
                secondary_link: None,
                sync_now_enabled: true,
                show_stop: false,
                show_force_stop: false,
                show_pause: intent == Intent::Enabled,
                show_resume: intent == Intent::Paused,
                is_draft: false,
                needs_init: false,
                sync_now_tooltip: Some("Moves to the front of the queue"),
            };
        }

        // 5. Paused
        if intent == Intent::Paused {
            let status_line = match &self.modifier {
                StatusModifier::PausedOn { date_label } => format!("Paused by you on {date_label}"),
                _ => "Paused by you".to_owned(),
            };
            return PresentedStatus {
                pill_label: Some("Paused".to_owned()),
                pill_tone: Tone::Neutral,
                icon: IconKind::Pause,
                status_line,
                why_line: None,
                secondary_link: None,
                sync_now_enabled: false,
                show_stop: false,
                show_force_stop: false,
                show_pause: false,
                show_resume: true,
                is_draft: false,
                needs_init: false,
                sync_now_tooltip: Some("Resume to run"),
            };
        }

        // 6. Last outcome (Ready / Idle / Enabled)
        let sync_now_enabled = actions.contains(&AvailableAction::RunNow);
        if let Some(unrev) = &self.unreviewed_conflicts {
            let count = unrev.paths.len().max(1);
            let at = self
                .last_run
                .map(|r| format!(" at {}", r.completed_at))
                .unwrap_or_default();
            let copies = if count == 1 {
                "1 conflict copy kept".to_owned()
            } else {
                format!("{count} conflict copies kept")
            };
            return PresentedStatus {
                pill_label: Some("Conflicts".to_owned()),
                pill_tone: Tone::Attn,
                icon: IconKind::Bang,
                status_line: format!("Completed with conflicts{at}"),
                why_line: Some(copies),
                secondary_link: Some(StatusLink::ShowConflicts),
                sync_now_enabled,
                show_stop: false,
                show_force_stop: false,
                show_pause: true,
                show_resume: false,
                is_draft: false,
                needs_init: false,
                sync_now_tooltip: None,
            };
        }
        match &self.modifier {
            StatusModifier::UnreviewedConflicts { count, .. } => {
                let at = self
                    .last_run
                    .map(|r| format!(" at {}", r.completed_at))
                    .unwrap_or_default();
                let copies = if *count == 1 {
                    "1 conflict copy kept".to_owned()
                } else {
                    format!("{count} conflict copies kept")
                };
                PresentedStatus {
                    pill_label: Some("Conflicts".to_owned()),
                    pill_tone: Tone::Attn,
                    icon: IconKind::Bang,
                    status_line: format!("Completed with conflicts{at}"),
                    why_line: Some(copies),
                    secondary_link: Some(StatusLink::ShowConflicts),
                    sync_now_enabled,
                    show_stop: false,
                    show_force_stop: false,
                    show_pause: true,
                    show_resume: false,
                    is_draft: false,
                    needs_init: false,
                    sync_now_tooltip: None,
                }
            }
            StatusModifier::RetryPending { retry_at } => PresentedStatus {
                pill_label: None,
                pill_tone: Tone::Attn,
                icon: IconKind::Clock,
                status_line: if retry_held {
                    "Couldn't reach Google Drive".to_owned()
                } else {
                    format!("Couldn't reach Google Drive · retrying at {retry_at}")
                },
                why_line: Some("Check the network connection. Nothing was changed.".to_owned()),
                secondary_link: None,
                sync_now_enabled,
                show_stop: false,
                show_force_stop: false,
                show_pause: true,
                show_resume: false,
                is_draft: false,
                needs_init: false,
                sync_now_tooltip: None,
            },
            StatusModifier::NeverCompleted => PresentedStatus {
                pill_label: None,
                pill_tone: Tone::Neutral,
                icon: IconKind::Dash,
                status_line: "Not run yet".to_owned(),
                why_line: None,
                secondary_link: None,
                sync_now_enabled,
                show_stop: false,
                show_force_stop: false,
                show_pause: true,
                show_resume: false,
                is_draft: false,
                needs_init: false,
                sync_now_tooltip: None,
            },
            _ => PresentedStatus {
                pill_label: None,
                pill_tone: Tone::Ok,
                icon: IconKind::Check,
                status_line: core_text,
                why_line: None,
                secondary_link: None,
                sync_now_enabled,
                show_stop: false,
                show_force_stop: false,
                show_pause: true,
                show_resume: false,
                is_draft: false,
                needs_init: false,
                sync_now_tooltip: None,
            },
        }
    }

    /// True if this mapping requires attention (blocking readiness hold or unreviewed conflicts).
    pub fn needs_attention(&self) -> bool {
        if self.is_variant_showcase {
            return false;
        }
        matches!(
            self.state.readiness(),
            Readiness::AuthenticationRequired
                | Readiness::RecoveryRequired
                | Readiness::EndpointChanged
                | Readiness::VolumeUnavailable
        ) || self.unreviewed_conflicts.is_some()
            || matches!(self.modifier, StatusModifier::UnreviewedConflicts { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VolumeHold {
    Missing,
    WrongDisk,
    Inaccessible,
}

/// Ordered category for Attention cards (§5.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AttentionPriority {
    SignIn = 0,
    Recovery = 1,
    EndpointChanged = 2,
    VolumeMissing = 3,
    Conflicts = 4,
    LowSpaceAdvisory = 5,
}

/// Kind of Attention card with structured cause / what FolderSync did / next step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttentionKind {
    Authentication {
        account_id: AccountId,
        keychain_locked: bool,
    },
    VolumeMissing {
        can_check_again: bool,
    },
    EndpointChanged {
        is_cloud: bool,
        expected_id: String,
        found_id: String,
    },
    RecoveryRequired {
        cause_kind: RecoveryCauseKind,
    },
    Conflicts {
        conflict_paths: Vec<String>,
    },
    LowSpaceAdvisory {
        volume_name: String,
        recovery_path: Option<String>,
    },
}

/// One card on the Attention screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttentionItem {
    pub id: String,
    pub priority: AttentionPriority,
    pub mapping_id: Option<MappingId>,
    pub mapping_name: Option<String>,
    pub pill_label: String,
    pub pill_tone: Tone,
    pub icon: IconKind,
    pub is_error_accent: bool,
    pub title: String,
    pub cause: String,
    pub what_did: String,
    pub next_step: String,
    pub kind: AttentionKind,
}

impl AttentionItem {
    pub(crate) fn low_space_advisory(
        volume: &VolumeSnapshot,
        mappings: &[MappingSnapshot],
        mut recovery_on_volume: impl FnMut(&str) -> bool,
    ) -> Option<Self> {
        if !volume.connected || !volume.low_space {
            return None;
        }

        let mappings: Vec<_> = mappings
            .iter()
            .filter(|m| m.volume_id == volume.identity && !m.is_variant_showcase)
            .collect();
        let names: Vec<_> = mappings.iter().map(|m| m.display_name.as_str()).collect();
        let (last, others) = names.split_last()?;
        let volume_name = &volume.display_name;
        let cause = if others.is_empty() {
            format!("{last} syncs to {volume_name}.")
        } else {
            format!("{} and {last} sync to {volume_name}.", others.join(", "))
        };
        let recovery_path = mappings
            .iter()
            .map(|m| m.local_recovery_path.as_str())
            .find(|path| !path.is_empty() && recovery_on_volume(path))
            .map(str::to_owned);
        let next_step = if recovery_path.is_some() {
            "Free space on this volume, or move older recovery copies after checking them."
        } else {
            "Free space on this volume."
        };
        Some(Self {
            id: format!("attn-space-{}", volume.identity.stable_id),
            priority: AttentionPriority::LowSpaceAdvisory,
            mapping_id: None,
            mapping_name: None,
            pill_label: "Low space".to_owned(),
            pill_tone: Tone::Attn,
            icon: IconKind::Alert,
            is_error_accent: false,
            title: format!("{volume_name} · {} free", volume.free_label),
            cause,
            what_did: "FolderSync kept your files and recovery copies.".to_owned(),
            next_step: next_step.to_owned(),
            kind: AttentionKind::LowSpaceAdvisory {
                volume_name: volume_name.clone(),
                recovery_path,
            },
        })
    }
}

/// Connection state of a configured Google Drive account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountStatus {
    Connected,
    SignInRequired,
    Unverified,
    KeychainLocked,
    Reconnecting,
}

/// Snapshot of one configured Google account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSnapshot {
    pub id: AccountId,
    pub email: String,
    pub shared_parent_label: String,
    pub status: AccountStatus,
    pub access_summary: String,
    pub mapping_count: usize,
    pub is_drive: bool,
}

/// One bounded entry in the Activity recent-events list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityEvent {
    pub id: u64,
    pub time_label: String,
    pub message: String,
    pub link: Option<(String, ScreenRoute)>,
}

/// Steps in the 6-step Add-mapping flow (plus post-start First sync progress).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WizardStep {
    Account = 1,
    Folder = 2,
    Location = 3,
    Subfolders = 4,
    Recovery = 5,
    Review = 6,
    FirstSync = 7,
}

impl WizardStep {
    pub const SIX_STEPS: [(WizardStep, &'static str); 6] = [
        (WizardStep::Account, "Account"),
        (WizardStep::Folder, "Folder"),
        (WizardStep::Location, "Location"),
        (WizardStep::Subfolders, "Subfolders"),
        (WizardStep::Recovery, "Recovery"),
        (WizardStep::Review, "Review"),
    ];

    pub fn number(self) -> usize {
        self as usize
    }

    pub fn prev(self, skip_account: bool) -> Option<Self> {
        match self {
            Self::Account => None,
            Self::Folder => (!skip_account).then_some(Self::Account),
            Self::Location => Some(Self::Folder),
            Self::Subfolders => Some(Self::Location),
            Self::Recovery => Some(Self::Subfolders),
            Self::Review => Some(Self::Recovery),
            Self::FirstSync => None,
        }
    }

    pub fn next(self) -> Option<Self> {
        match self {
            Self::Account => Some(Self::Folder),
            Self::Folder => Some(Self::Location),
            Self::Location => Some(Self::Subfolders),
            Self::Subfolders => Some(Self::Recovery),
            Self::Recovery => Some(Self::Review),
            Self::Review => Some(Self::FirstSync),
            Self::FirstSync => None,
        }
    }
}

/// Immediate child folder under `household:Data` listed in Wizard Step 2.
#[derive(Debug, Clone, PartialEq)]
pub struct CloudFolderCandidate {
    pub name: String,
    pub collection: Option<CloudCollection>,
    pub size: FolderSize,
    pub on_this_mac: Option<String>,
    pub used_by_other_computer: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderSize {
    Unmeasured,
    Calculating,
    WaitingForAccount(String),
    Known {
        bytes: u64,
        files: Option<u64>,
        measured_at: Option<String>,
    },
    Failed {
        cause: String,
    },
}

impl FolderSize {
    pub fn bytes(&self) -> Option<u64> {
        match self {
            Self::Known { bytes, .. } => Some(*bytes),
            _ => None,
        }
    }
}

pub use sync_manager::format_bytes;

pub(crate) fn archive_progress_label(folder: &str, bytes: u64, total: u64) -> String {
    const GB: f64 = 1_000_000_000.0;
    format!(
        "Creating archive {folder} · {:.1} of {:.1} GB",
        bytes as f64 / GB,
        total as f64 / GB
    )
}

pub(crate) fn archive_percent(bytes: u64, total: u64) -> Option<f32> {
    (total > 0).then(|| (bytes.min(total) as f64 * 100.0 / total as f64) as f32)
}

/// One node in the Wizard Step 4 subfolder selection tree.
#[derive(Debug, Clone, PartialEq)]
pub struct SubfolderNode {
    pub id: String,
    pub name: String,
    pub depth: u32,
    pub has_children: bool,
    pub size_gb: f64,
    pub size_label: String,
    pub included: bool,
}

/// One validation check line in Wizard Step 3 (Location).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocationCheck {
    pub ok: bool,
    pub message: String,
}

/// Initial-sync condition shown on Wizard Step 6 (Review).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewScenario {
    /// Cloud has files, local folder is empty -> download first sync.
    CloudToLocal,
    /// Local has files, cloud folder is empty -> upload first sync.
    LocalToCloud,
    /// Both sides already contain files and require checksum review.
    BothPopulated,
    /// Both sides are empty -> marker setup, nothing to transfer.
    BothEmpty,
}

/// Advisory exclusion changes and the checks performed before initialization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterReview {
    pub name_renames: Vec<NameRename>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub checks: Vec<LocationCheck>,
    pub narrowing: bool,
    pub cloud_move_counts: Option<Vec<ExclusionMatch>>,
}

impl FilterReview {
    pub fn can_apply(&self) -> bool {
        (!self.added.is_empty() || !self.removed.is_empty())
            && self.checks.iter().all(|check| check.ok)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterMigrationProgress {
    pub phase: FilterMigrationPhase,
    pub moves_drive_files: bool,
    pub restoring: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WizardCheck {
    pub label: String,
    pub files_counted: usize,
    pub started: std::time::Instant,
    pub keep_content: bool,
    pub creating_folder: bool,
    pub saving_draft: bool,
    pub waiting: bool,
    pub holder: Option<MappingId>,
}

impl WizardCheck {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            files_counted: 0,
            started: std::time::Instant::now(),
            keep_content: false,
            creating_folder: false,
            saving_draft: false,
            waiting: false,
            holder: None,
        }
    }

    pub fn creating_folder() -> Self {
        Self {
            keep_content: true,
            creating_folder: true,
            ..Self::new("Creating…")
        }
    }
}

/// Draft state for the 6-step Add-mapping flow.
#[derive(Debug, Clone, PartialEq)]
pub struct WizardDraft {
    pub step: WizardStep,
    pub changing_subfolders: bool,
    pub filter_review: Option<FilterReview>,
    pub filter_migration_progress: Option<FilterMigrationProgress>,
    pub volume_free_bytes: Option<u64>,
    /// Mapping ID when resuming an existing draft or finishing first sync (#3).
    pub editing_mapping_id: Option<MappingId>,
    pub selected_account: AccountId,
    pub selected_folder: String,
    /// Local-to-local fixture remote folder path (used by real ManagerSource).
    pub remote_folder_path: Option<String>,
    pub drive_collection: Option<CloudCollection>,
    pub local_path: String,
    pub location_check_pending: bool,
    pub(crate) transition_check: Option<WizardCheck>,
    pub volume_name: String,
    pub volume_identity: Option<VolumeIdentity>,
    pub volume_kind: VolumeKind,
    pub volume_fs: String,
    pub volume_free_gb: u64,
    pub volume_total_gb: u64,
    pub location_checks: Vec<LocationCheck>,
    pub subfolders: Vec<SubfolderNode>,
    pub archive_candidates: Vec<ArchiveCandidate>,
    pub archive_choices: ArchiveChoices,
    pub checked_archives: ArchiveChoices,
    pub archive_required_bytes: u64,
    pub archive_holding_folder: Option<PathBuf>,
    pub archived_originals_root: Option<PathBuf>,
    pub archive_errors: Vec<String>,
    pub custom_patterns: Vec<String>,
    pub(crate) suggest_exclusions: bool,
    pub(crate) dismissed_suggestions: BTreeSet<&'static str>,
    pub(crate) suggested_folders: BTreeMap<&'static str, SuggestedFolderInventory>,
    pub show_default_exclusions: bool,
    pub local_recovery_path: String,
    pub local_recovery_volume: Option<RecoveryVolume>,
    pub(crate) local_recovery_overridden: bool,
    pub local_recovery_default_notice: Option<String>,
    pub cloud_recovery_path: String,
    pub recovery_checks: Vec<LocationCheck>,
    pub review_scenario: ReviewScenario,
    pub adoption_review: Option<Arc<AdoptionComparison>>,
    pub adoption_choices: BTreeMap<String, AdoptionChoice>,
    pub adoption_page: usize,
    pub adoption_pending: bool,
    /// Real inventory counts & byte totals for Review & FirstSync (#4).
    pub cloud_file_count: Option<usize>,
    pub cloud_total_bytes: Option<u64>,
    pub local_file_count: Option<usize>,
    pub local_total_bytes: Option<u64>,
    /// True only when a recognized collection marker already exists on the remote side (§9 step 5).
    pub marker_reused: bool,
    /// Unsupported items observed during inventory (§18).
    pub found_symlinks: Vec<String>,
    pub found_name_issues: Vec<String>,
    pub name_renames: Vec<NameRename>,
    /// Keeps the chosen demo scenario tied to this folder and local path.
    pub demo_populated_pair: Option<(String, String)>,
    pub no_other_sync_confirmed: bool,
    /// Fingerprint of the reviewed paths, exclusions, inventory, and direction when confirmed (HIGH #1).
    pub reviewed_fingerprint: Option<String>,
    pub first_sync_mapping_id: Option<MappingId>,
    /// True only after the manager actually reports preflight passed / run started (HIGH #4).
    pub first_sync_preflight_done: bool,
    /// True only after the manager actually reports markers in place / run started (HIGH #4).
    pub first_sync_markers_ready: bool,
    /// True while waiting for Stop on the active first sync run to finish (HIGH #4).
    pub first_sync_stopping: bool,
    pub first_sync_elapsed_secs: u64,
    pub first_sync_completed: bool,
    pub first_sync_error: Option<String>,
    pub first_sync_error_run_id: Option<RunId>,
}

pub(crate) fn default_local_recovery_path(local: &Path) -> Option<PathBuf> {
    Some(
        local
            .parent()?
            .join("FolderSyncRecovery")
            .join(local.file_name()?),
    )
}

impl WizardDraft {
    pub fn waiting_for_account(&self) -> bool {
        self.transition_check
            .as_ref()
            .is_some_and(|check| check.waiting)
    }

    pub fn has_cloud_folder(&self) -> bool {
        self.remote_folder_path.is_some() || self.drive_collection.is_some()
    }

    pub(crate) fn transition_label(
        &self,
        target: WizardStep,
        catalog_empty: bool,
        sizing: bool,
    ) -> Option<&'static str> {
        if target == self.step || self.changing_subfolders {
            return None;
        }
        if target == WizardStep::Folder && catalog_empty {
            Some("Loading folders from the account…")
        } else if target >= WizardStep::Location && (!self.local_path.is_empty() || sizing) {
            Some(
                if self.step == WizardStep::Folder && (self.drive_collection.is_some() || sizing) {
                    "Checking the Google Drive folder…"
                } else {
                    "Checking disk and free space…"
                },
            )
        } else {
            None
        }
    }

    pub(crate) fn available_archives(&self) -> impl Iterator<Item = &ArchiveCandidate> {
        self.archive_candidates.iter().filter(|item| {
            self.review_scenario == ReviewScenario::LocalToCloud
                && !self.changing_subfolders
                && self.archive_folder_included(&item.name)
        })
    }

    pub(crate) fn archive_origin(&self, item: &ArchiveCandidate) -> ArchiveChoiceOrigin {
        self.archive_choices
            .get(&item.name)
            .map(|choice| choice.origin)
            .unwrap_or(if item.suggested {
                ArchiveChoiceOrigin::Suggested
            } else {
                ArchiveChoiceOrigin::Declined
            })
    }

    pub(crate) fn selected_archives(&self) -> impl Iterator<Item = &ArchiveCandidate> {
        self.available_archives()
            .filter(|item| self.archive_origin(item) != ArchiveChoiceOrigin::Declined)
    }

    pub(crate) fn selected_archived_originals_root(&self) -> Option<PathBuf> {
        self.selected_archives().next()?;
        self.archived_originals_root.clone()
    }

    pub(crate) fn selected_archive_choices(&self) -> ArchiveChoices {
        self.selected_archives()
            .map(|item| {
                (
                    item.name.clone(),
                    ArchiveChoice::new(self.archive_origin(item)),
                )
            })
            .collect()
    }

    fn archive_folder_included(&self, name: &str) -> bool {
        self.subfolders
            .iter()
            .any(|node| node.depth == 1 && node.name == name && node.included)
    }

    pub(crate) fn set_all_archives(&mut self, action: ArchiveBulkAction) {
        if self.step != WizardStep::Subfolders {
            return;
        }
        let affected: Vec<_> = self
            .available_archives()
            .filter(|item| action != ArchiveBulkAction::TickSuggested || item.suggested)
            .map(|item| item.name.clone())
            .collect();
        for name in affected {
            match action {
                ArchiveBulkAction::TickSuggested => {
                    self.archive_choices.remove(&name);
                }
                ArchiveBulkAction::TickAll => {
                    self.archive_choices
                        .insert(name, ArchiveChoice::new(ArchiveChoiceOrigin::UserChosen));
                }
                ArchiveBulkAction::UntickAll => {
                    self.archive_choices
                        .insert(name, ArchiveChoice::new(ArchiveChoiceOrigin::Declined));
                }
            }
        }
        self.no_other_sync_confirmed = false;
        self.reviewed_fingerprint = None;
    }

    pub(crate) fn toggle_archive(&mut self, folder: String) {
        if self.step != WizardStep::Subfolders {
            return;
        }
        let Some(item) = self.available_archives().find(|item| item.name == folder) else {
            return;
        };
        let origin = if self.archive_origin(item) == ArchiveChoiceOrigin::Declined {
            ArchiveChoiceOrigin::UserChosen
        } else {
            ArchiveChoiceOrigin::Declined
        };
        self.archive_choices
            .insert(folder, ArchiveChoice::new(origin));
        self.no_other_sync_confirmed = false;
        self.reviewed_fingerprint = None;
    }

    pub(crate) fn reset_archive_choices(&mut self) {
        self.archive_candidates.clear();
        self.archive_choices.clear();
        self.checked_archives.clear();
        self.archive_required_bytes = 0;
        self.archive_holding_folder = None;
        self.archived_originals_root = None;
        self.archive_errors.clear();
    }

    pub(crate) fn archives_reviewed(&self) -> bool {
        self.selected_archives().next().is_none()
            || (self.archive_errors.is_empty() && self.archive_holding_folder.is_some())
    }

    /// Estimated selection size, including files directly inside the root folder.
    pub fn included_gb(&self) -> f64 {
        let omitted = self
            .subfolders
            .iter()
            .filter(|node| node.depth == 1 && !node.included)
            .map(|node| node.size_gb)
            .sum::<f64>();
        (self.total_gb_opt().unwrap_or_default() - omitted).max(0.0)
    }

    pub(crate) fn add_custom_pattern(&mut self, pattern: &str) -> bool {
        let pattern = pattern.trim();
        if pattern.is_empty()
            || DEFAULT_EXCLUSIONS
                .iter()
                .any(|entry| entry.pattern == pattern)
            || self
                .custom_patterns
                .iter()
                .any(|existing| existing == pattern)
        {
            return false;
        }
        self.custom_patterns.push(pattern.to_owned());
        true
    }

    pub(crate) fn remove_custom_pattern(&mut self, pattern: &str) -> bool {
        let count = self.custom_patterns.len();
        self.custom_patterns.retain(|existing| existing != pattern);
        if self.custom_patterns.len() != count
            && self.suggest_exclusions
            && let Some(entry) = SUGGESTED_EXCLUSIONS
                .iter()
                .find(|entry| entry.pattern == pattern)
        {
            self.dismissed_suggestions.insert(entry.pattern);
        }
        self.custom_patterns.len() != count
    }

    pub(crate) fn suggestion_excluded(&self, pattern: &str) -> bool {
        self.custom_patterns.iter().any(|added| added == pattern)
    }

    pub(crate) fn set_suggestion(&mut self, pattern: &str, excluded: bool) -> bool {
        let Some((&pattern, _)) = self.suggested_folders.get_key_value(pattern) else {
            return false;
        };
        if excluded {
            self.dismissed_suggestions.remove(pattern);
            self.add_custom_pattern(pattern)
        } else {
            self.remove_custom_pattern(pattern)
        }
    }

    pub(crate) fn set_all_suggestions(&mut self, excluded: bool) -> bool {
        let patterns: Vec<_> = self.suggested_folders.keys().copied().collect();
        let mut changed = false;
        for pattern in patterns {
            changed |= self.set_suggestion(pattern, excluded);
        }
        changed
    }

    pub(crate) fn add_pattern_list(&mut self, input: &str) -> bool {
        let Ok(patterns) = parse_wizard_patterns(input) else {
            return false;
        };
        let mut changed = false;
        for pattern in patterns {
            let folder = pattern.strip_suffix('/').unwrap_or(pattern);
            let suggestion = self.suggested_folders.keys().copied().find(|suggestion| {
                *suggestion == pattern || suggestion.strip_suffix("/**") == Some(folder)
            });
            changed |= if let Some(suggestion) = suggestion {
                self.set_suggestion(suggestion, true)
            } else {
                self.add_custom_pattern(pattern)
            };
        }
        changed
    }

    pub(crate) fn update_suggestions(
        &mut self,
        observed: BTreeMap<&'static str, SuggestedFolderInventory>,
    ) {
        if self.suggest_exclusions {
            self.custom_patterns.retain(|pattern| {
                !self.suggested_folders.contains_key(pattern.as_str())
                    || self.dismissed_suggestions.contains(pattern.as_str())
            });
        }
        self.suggested_folders = observed
            .into_iter()
            .filter(|(pattern, stats)| {
                stats.folder_count > 0
                    && (!self.suggest_exclusions
                        || self.dismissed_suggestions.contains(pattern)
                        || self.add_custom_pattern(pattern))
            })
            .collect();
    }

    pub(crate) fn reset_suggestions(&mut self) {
        self.update_suggestions(BTreeMap::new());
        self.dismissed_suggestions.clear();
    }

    pub(crate) fn add_suggested_exclusions(&mut self) -> bool {
        let mut changed = false;
        for suggestion in SUGGESTED_EXCLUSIONS {
            changed |= self.add_custom_pattern(suggestion.pattern);
        }
        changed
    }

    pub fn extra_exclusions(&self) -> BTreeSet<String> {
        self.subfolders
            .iter()
            .filter(|node| node.depth == 1 && !node.included)
            .map(|node| format!("/{}/**", node.name))
            .chain(
                self.custom_patterns
                    .iter()
                    .map(|pattern| pattern.trim().to_owned()),
            )
            .filter(|pattern| !pattern.is_empty())
            .collect()
    }

    /// Total size of the folder (GB), returning `None` when unknown ("Measuring…").
    pub fn total_gb_opt(&self) -> Option<f64> {
        if let Some(root) = self.subfolders.iter().find(|n| n.depth == 0) {
            return Some(root.size_gb);
        }
        let source_bytes = match self.review_scenario {
            ReviewScenario::LocalToCloud => self.local_total_bytes,
            ReviewScenario::CloudToLocal => self.cloud_total_bytes,
            _ => self.cloud_total_bytes.or(self.local_total_bytes),
        };
        source_bytes.map(|bytes| bytes as f64 / 1_000_000_000.0)
    }

    /// Total size of the folder (GB).
    pub fn total_gb(&self) -> f64 {
        self.total_gb_opt().unwrap_or(0.0)
    }

    /// Excluded subfolder names.
    pub fn excluded_names(&self) -> Vec<String> {
        self.subfolders
            .iter()
            .filter(|n| n.depth == 1 && !n.included)
            .map(|n| n.name.clone())
            .collect()
    }

    /// Whether Location step checks all pass.
    pub fn location_valid(&self) -> bool {
        !self.location_check_pending
            && !self.local_path.is_empty()
            && !self.location_checks.is_empty()
            && self.location_checks.iter().all(|c| c.ok)
    }

    /// Whether Recovery step checks all pass.
    pub fn recovery_valid(&self) -> bool {
        !self.recovery_checks.is_empty() && self.recovery_checks.iter().all(|c| c.ok)
    }

    /// Whether the user may jump to `target` without skipping past a failing step.
    pub fn can_visit_step(&self, target: WizardStep) -> bool {
        if target <= WizardStep::Location {
            return true;
        }
        if !self.location_valid() {
            return false;
        }
        if target > WizardStep::Recovery && !self.recovery_valid() {
            return false;
        }
        true
    }

    pub fn archive_space(&self) -> Option<sync_manager::ArchiveSpace> {
        if self.selected_archives().next().is_none() || self.archive_required_bytes == 0 {
            return None;
        }
        Some(sync_manager::ArchiveSpace {
            required_bytes: self.first_sync_required_bytes(),
            free_bytes: self.volume_free_bytes?,
            volume_name: self.volume_name.clone(),
        })
    }

    pub(crate) fn first_sync_required_bytes(&self) -> u64 {
        let download = match self.review_scenario {
            ReviewScenario::CloudToLocal => self.cloud_total_bytes.unwrap_or(0),
            ReviewScenario::BothPopulated => self
                .adoption_review
                .as_ref()
                .and_then(|review| review.mac_download_bytes(&self.adoption_choices).ok())
                .unwrap_or(0),
            _ => 0,
        };
        let archive = if self.selected_archives().next().is_some() {
            self.archive_required_bytes
        } else {
            0
        };
        download.saturating_add(archive)
    }

    pub fn first_sync_exceeds_free_space(&self) -> bool {
        self.volume_free_bytes
            .is_some_and(|free| self.first_sync_required_bytes() > free)
    }

    /// Whether the Start first sync button may be enabled.
    pub fn can_start_first_sync(&self) -> bool {
        self.location_valid()
            && self.recovery_valid()
            && (self.review_scenario != ReviewScenario::BothPopulated
                || self.adoption_review.is_some())
            && !self.first_sync_exceeds_free_space()
            && self.archives_reviewed()
            && self.no_other_sync_confirmed
    }

    pub(crate) fn set_adoption_choice(&mut self, path: String, choice: AdoptionChoice) {
        self.adoption_choices.insert(path, choice);
    }

    pub(crate) fn set_adoption_group(&mut self, group: AdoptionGroup, choice: AdoptionChoice) {
        if let Some(review) = &self.adoption_review {
            for row in review.differences().iter().filter(|row| row.group == group) {
                self.adoption_choices.insert(row.path.clone(), choice);
            }
        }
    }
}

pub(crate) fn parse_wizard_patterns(input: &str) -> Result<Vec<&str>, &'static str> {
    let mut patterns = Vec::new();
    for pattern in input
        .split(|ch: char| ch == ',' || ch.is_whitespace())
        .filter(|p| !p.is_empty())
    {
        if !valid_wizard_pattern(pattern) {
            return Err(
                "Check the pattern for unmatched brackets, braces, or an incomplete escape.",
            );
        }
        if !patterns.contains(&pattern) {
            patterns.push(pattern);
        }
    }
    Ok(patterns)
}

fn valid_wizard_pattern(pattern: &str) -> bool {
    let mut escaped = false;
    let mut in_class = false;
    let mut braces = 0usize;
    for ch in pattern.chars() {
        if ch.is_control() {
            return false;
        }
        if escaped {
            escaped = false;
        } else {
            match ch {
                '\\' => escaped = true,
                ']' if in_class => in_class = false,
                _ if in_class => {}
                '[' => in_class = true,
                '{' => braces += 1,
                '}' if braces > 0 => braces -= 1,
                '}' | ']' => return false,
                _ => {}
            }
        }
    }
    !escaped && !in_class && braces == 0
}

/// Finder Sync extension status shown in Preferences → General.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinderExtensionStatus {
    Enabled { last_status_label: String },
    Disabled,
    Unavailable,
}

/// Preferences snapshot (General + Diagnostics).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreferencesSnapshot {
    pub open_at_login: bool,
    pub open_at_login_pending: bool,
    pub notifications_enabled: bool,
    pub finder_extension: FinderExtensionStatus,
    pub bandwidth_limit_mib_s: Option<u32>,
    pub default_recovery_folder: Option<PathBuf>,
    pub app_version: String,
    pub engine_version: String,
    pub engine_checksum: String,
    pub nsh_version: String,
    pub system_summary: String,
}

/// Demo presets accessible from the in-memory demo switcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemoPreset {
    /// Full §2 household dataset + all remaining §6 state variants visible at once.
    AllStates,
    /// Exact §2 household dataset (8 mappings on 4 volumes).
    HouseholdOnly,
    /// First-run Welcome state with no account connected.
    WelcomeNoAccount,
    /// Welcome state with account connected, no mappings yet.
    WelcomeNoMappings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveSuggestions {
    pub mapping_id: MappingId,
    pub checking: bool,
    pub suggestions: Vec<ArchiveSuggestion>,
    pub message: Option<String>,
    pub eligible: Vec<ArchiveCandidate>,
    pub reviewing: Option<String>,
    pub review: Option<ArchiveReviewDetails>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveReviewDetails {
    pub space: sync_manager::ArchiveSpace,
    pub candidate: ArchiveCandidate,
    pub holding_path: PathBuf,
    pub name_repair_count: usize,
}

/// Immutable snapshot delivered from the manager (or demo source) to the UI.
#[derive(Debug, Clone, PartialEq)]
pub struct UiSnapshot {
    pub is_demo_mode: bool,
    pub device_id: String,
    pub scheduling_paused: bool,
    pub demo_preset: DemoPreset,
    pub accounts: Vec<AccountSnapshot>,
    pub volumes: Vec<VolumeSnapshot>,
    pub mappings: Vec<MappingSnapshot>,
    pub active_run: Option<ActiveRunSnapshot>,
    pub active_bandwidth_limit_mib_s: Option<u32>,
    pub archives: Vec<ArchiveStatus>,
    pub archive_suggestions: Option<ArchiveSuggestions>,
    /// Actual ordered queue of waiting mapping IDs (front first, #6).
    pub queue_order: Vec<MappingId>,
    pub active_job_mapping_id: Option<MappingId>,
    pub checking_folders: bool,
    pub restart_required: bool,
    pub attention_items: Vec<AttentionItem>,
    pub recent_events: Vec<ActivityEvent>,
    pub raw_log: Vec<String>,
    pub inspected_run: Option<InspectedRunSnapshot>,
    pub recovery_checklist: Option<RecoveryChecklistData>,
    pub cloud_catalog: Vec<CloudFolderCandidate>,
    pub skipped_cloud_folders: Vec<sync_manager::SkippedCollection>,
    pub cloud_catalog_error: Option<String>,
    pub folder_size_pending: bool,
    pub wizard: WizardDraft,
    pub preferences: PreferencesSnapshot,
    pub reconnecting_account: Option<AccountId>,
    pub account_operation_pending: bool,
    pub authorization_canceling: bool,
    pub can_reopen_authorization: bool,
    pub status_notice: Option<String>,
    /// Actionable manager error displayed prominently in the UI with a Dismiss control.
    pub action_error: Option<String>,
    pub sign_in_error: Option<SignInFailure>,
}

impl UiSnapshot {
    /// Number of primary attention items shown on the sidebar badge and Overview summary.
    /// Excludes low-space advisory so the household sample shows the spec's 5 blocking/review items.
    pub fn attention_badge_count(&self) -> usize {
        self.attention_items
            .iter()
            .filter(|item| item.priority != AttentionPriority::LowSpaceAdvisory)
            .count()
    }

    /// Number of real (non-variant-showcase) mappings currently ready, idle, and enabled.
    pub fn ready_mapping_count(&self) -> usize {
        if self.restart_required {
            return 0;
        }
        self.mappings
            .iter()
            .filter(|m| {
                m.state.readiness() == Readiness::Ready
                    && m.state.execution == Execution::Idle
                    && m.state.intent == Intent::Enabled
            })
            .count()
    }

    /// Primary mappings belonging to the given volume (non-variant rows).
    pub fn mappings_for_volume(&self, volume: &VolumeIdentity) -> Vec<&MappingSnapshot> {
        self.mappings
            .iter()
            .filter(|m| !m.is_variant_showcase && &m.volume_id == volume)
            .collect()
    }

    /// Additional §6 state showcase rows (shown under "All states" demo preset).
    pub fn variant_showcase_mappings(&self) -> Vec<&MappingSnapshot> {
        self.mappings
            .iter()
            .filter(|m| m.is_variant_showcase)
            .collect()
    }

    /// Finds a mapping snapshot by its identifier.
    pub fn mapping(&self, id: &MappingId) -> Option<&MappingSnapshot> {
        self.mappings.iter().find(|m| &m.id == id)
    }

    /// True if any mapping is currently running or stopping.
    pub fn has_active_run(&self) -> bool {
        self.active_run.is_some()
            || self.mappings.iter().any(|m| {
                !m.is_variant_showcase
                    && matches!(m.state.execution, Execution::Running | Execution::Stopping)
            })
    }

    /// One-line tray status summary matching spec §5.9.
    pub fn tray_status_line(&self) -> String {
        if self.scheduling_paused {
            return "Scheduling paused".to_owned();
        }
        let attn = self.attention_badge_count();
        match (&self.active_run, attn) {
            (Some(run), n) if n > 0 => {
                format!("Running: {} · {n} need attention", run.mapping_name)
            }
            (Some(run), _) => format!("Running: {}", run.mapping_name),
            (None, n) if n > 0 => format!("{n} need attention"),
            (None, _) => "Scheduling on".to_owned(),
        }
    }

    /// Tray tooltip matching spec §5.9.
    pub fn tray_tooltip(&self) -> String {
        let attn = self.attention_badge_count();
        if self.scheduling_paused {
            "FolderSync · scheduling paused".to_owned()
        } else if attn > 0 {
            format!("FolderSync · {attn} need attention")
        } else {
            "FolderSync".to_owned()
        }
    }
}

/// Archive selection actions for the included subfolders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveBulkAction {
    TickAll,
    TickSuggested,
    UntickAll,
}

/// Commands sent from the UI to the manager (or demo source).
/// Carry IDs and user intent only — never secrets or raw engine commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    SyncNow(MappingId),
    SyncReadyMappings,
    PauseMapping(MappingId),
    ResumeMapping(MappingId),
    ResumeFirstSync(MappingId),
    StopRun(MappingId),
    ForceStopRun(MappingId),
    SetSchedulingPaused(bool),
    MarkConflictsReviewed(MappingId),
    CheckAgain(MappingId),
    InspectRecovery(MappingId),
    InspectRun {
        mapping_id: MappingId,
        run_id: RunId,
    },
    CopyRecoveryCopyToInspection {
        run_id: RunId,
        is_remote: bool,
        relative_path: String,
        dest_dir: String,
    },
    CompleteRecovery {
        mapping_id: MappingId,
        resume_and_run: bool,
    },
    ResolveFilterMigration {
        mapping_id: MappingId,
        restore: bool,
    },
    RemoveMapping(MappingId),
    DiscardDraft(MappingId),
    ResumeDraft(MappingId),
    FinishSetup(MappingId),
    ChangeSubfolders(MappingId),
    ChangeLocalRecoveryFolder {
        mapping_id: MappingId,
        path: String,
    },
    DismissRecoveryChangeError(MappingId),
    RefreshArchivedOriginals(MappingId),
    CheckArchiveSuggestions {
        mapping_id: MappingId,
        refresh: bool,
    },
    CancelArchiveSuggestionCheck(MappingId),
    DismissArchiveSuggestion {
        mapping_id: MappingId,
        folder: String,
        fingerprint: String,
    },
    ReviewArchive {
        mapping_id: MappingId,
        folder: String,
        originals: Option<String>,
    },
    CancelArchiveReview(MappingId),
    StartArchive(MappingId),
    ResolveArchive {
        mapping_id: MappingId,
        restore: bool,
    },
    PreviewFilterChange,
    ApplyFilterChange,
    AddSuggestedExclusions,
    SetScheduleInterval {
        mapping_id: MappingId,
        minutes: u32,
    },
    ConnectDemoAccount(Option<AccountId>),
    ConnectDrive {
        account_id: AccountId,
        display_name: String,
        root_folder_id: String,
        client_id: String,
        client_secret: sync_manager::SecretString,
    },
    ImportDrive {
        account_id: AccountId,
        display_name: String,
        source_config_path: std::path::PathBuf,
        source_remote_name: String,
        root_folder_id: Option<String>,
    },
    ReopenDriveAuthorization,
    AddLocalFixtureAccount {
        id: String,
        display_name: String,
        parent_dir: String,
    },
    ReconnectAccount(AccountId),
    CancelReconnect,
    DemoDenySignIn,
    CheckAccountAccess(AccountId),
    RemoveAccount(AccountId),
    SetOpenAtLogin(bool),
    SetNotifications(bool),
    SetBandwidthLimit(Option<u32>),
    SetDefaultRecoveryFolder(Option<PathBuf>),
    WizardSetStep(WizardStep),
    WizardSelectAccount(AccountId),
    WizardSelectFolder(String),
    WizardCreateNewFolder(String),
    WizardRefreshFolders,
    WizardCancelFolderSize,
    WizardSetRemotePath(String),
    WizardSetLocalPath(String),
    DemoPreviewLocationCheck(String),
    DemoPreviewWizardCheck,
    DemoFinishWizardCheck,
    WizardToggleSubfolder(String),
    WizardToggleArchive(String),
    WizardSetAllArchives(ArchiveBulkAction),
    WizardToggleDefaultExclusions,
    WizardAddPattern(String),
    WizardRemovePattern(String),
    WizardSetSuggestion {
        pattern: String,
        excluded: bool,
    },
    WizardSetAllSuggestions(bool),
    WizardSetLocalRecoveryPath(String),
    WizardSetArchivedOriginalsRoot(String),
    WizardSetReviewScenario(ReviewScenario),
    WizardSetNoOtherSyncConfirmed(bool),
    WizardSetAdoptionChoice(String, AdoptionChoice),
    WizardSetAdoptionGroup(AdoptionGroup, AdoptionChoice),
    WizardSetAdoptionPage(usize),
    WizardCancelComparison,
    DemoShowIdenticalAdoption,
    WizardSaveDraft,
    WizardCheckAgain,
    WizardStartFirstSync,
    WizardStopFirstSync,
    WizardCompleteDemoFirstSync,
    WizardCompleteDemoArchive,
    WizardReset,
    WizardLeave,
    DemoFailFolderSize,
    /// Injectable system actions (routed to RealMacOsSystemActions or RecordingSystemActions).
    RevealPath(String),
    OpenCloudUrl(String),
    OpenExtensionSettings,
    ExportDiagnostics(String),
    DismissError,
    PollFinderActions,
    /// Switch active demo progress variant on the Activity screen.
    DemoSetActivityPhase(DemoActivityPhase),
    /// Switch entire demo preset (AllStates / HouseholdOnly / Welcome states).
    DemoSetPreset(DemoPreset),
    /// Step a mapping to the next Readiness × Execution × Intent state in the demo switcher.
    DemoStepMappingState(MappingId),
    /// Advance throttled demo elapsed timer by 1 second (no filesystem mutation).
    DemoTickElapsed,
    /// Record a simulated system action (Reveal, Open URL, Export) in Activity without touching the OS.
    DemoAction(String),
    /// Controlled quit handler (marks active run stopping and shuts down manager).
    RequestControlledQuit,
}

impl UiCommand {
    pub(crate) fn conflicts_with_folder_creation(&self) -> bool {
        matches!(
            self,
            Self::WizardSetStep(_)
                | Self::WizardSelectFolder(_)
                | Self::WizardCreateNewFolder(_)
                | Self::WizardRefreshFolders
                | Self::WizardSaveDraft
                | Self::WizardStartFirstSync
        )
    }
}

/// Determines whether the main window should be shown at launch when
/// `nsh.json` starts it hidden (`defaultVisible: false`, spec §3).
///
/// Always shows when no account or mapping exists yet (Welcome flow) or on a
/// manual launch; stays hidden in the menu bar on a login launch when mappings
/// are already configured.
pub fn should_show_window_at_launch(snap: &UiSnapshot, launched_at_login: bool) -> bool {
    snap.accounts.is_empty() || snap.mappings.is_empty() || !launched_at_login
}

/// Returns the mapping targeted by `⌘R` (Sync now): only the currently displayed
/// mapping in `MappingDetail` when its `Sync now` action is enabled; `None` otherwise (§8).
pub fn selected_sync_now_target(route: &ScreenRoute, snap: &UiSnapshot) -> Option<MappingId> {
    let ScreenRoute::MappingDetail(id) = route else {
        return None;
    };
    let m = snap.mapping(id)?;
    let pres = m.presented_status(snap.active_run.as_ref(), snap.scheduling_paused);
    (pres.sync_now_enabled && !snap.restart_required).then(|| id.clone())
}

/// Returns the mapping targeted by `⌘.` (Stop): only the displayed running mapping
/// in `MappingDetail` or the active running mapping displayed on `Activity`.
pub fn selected_stop_target(route: &ScreenRoute, snap: &UiSnapshot) -> Option<MappingId> {
    match route {
        ScreenRoute::MappingDetail(id) => {
            let m = snap.mapping(id)?;
            (m.state.execution == Execution::Running).then(|| id.clone())
        }
        ScreenRoute::Activity => snap
            .active_run
            .as_ref()
            .filter(|r| {
                !matches!(
                    r.phase,
                    RunPhase::Stopping { .. } | RunPhase::StoppingArchive
                )
            })
            .map(|r| r.mapping_id.clone()),
        _ => None,
    }
}

/// Progress display variants on the Activity screen (§5.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemoActivityPhase {
    Scanning,
    TransferringKnown,
    TransferringUnknown,
    Stopping,
}

/// Formats seconds as `Xm Ys` (or `Ys` when under a minute).
pub fn format_duration(secs: u64) -> String {
    let mins = secs / 60;
    let rem = secs % 60;
    if mins > 0 {
        format!("{mins}m {rem:02}s")
    } else {
        format!("{rem}s")
    }
}

/// Formats seconds as `m:ss` (used for Stopping · 0:24).
pub fn format_mm_ss(secs: u64) -> String {
    let mins = secs / 60;
    let rem = secs % 60;
    format!("{mins}:{rem:02}")
}
