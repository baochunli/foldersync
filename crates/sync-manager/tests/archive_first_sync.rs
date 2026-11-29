use std::{
    collections::BTreeSet,
    fs::{self, FileTimes},
    io::{Cursor, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};

use rclone_adapter::{
    InitPreference, ProcessControl, ProcessError, ProcessRunner, ProcessSpec, RealProcessRunner,
    RunHandle, SpawnOptions, pinned_binary_path,
};
use sync_core::{LocalBinding, MappingId, Readiness};
use sync_manager::{
    AccountServiceConfig, AddMappingCommand, ArchiveChoice, ArchiveChoiceOrigin, ArchiveChoices,
    ArchiveState, FakeBisyncLauncher, FakeLaunchScript, InitializeCommand, ManagerConfig,
    ManagerEvent, MountedVolume, OsVolumeProbe, RealBisyncLauncher, SyncManager, VolumeProbe,
    WizardInventoryCache,
};
use tempfile::TempDir;

struct ScratchVolume {
    root: PathBuf,
    free_override: Arc<AtomicU64>,
}

struct SlowUpload;

struct SeedArchivedLegacyName {
    root: PathBuf,
    seeded: AtomicBool,
}

#[derive(Default)]
struct FailArchiveRebaseline(AtomicUsize);

struct FailArchiveRecoveryMkdir;

impl ProcessRunner for FailArchiveRecoveryMkdir {
    fn spawn(&self, spec: &ProcessSpec, options: SpawnOptions) -> Result<RunHandle, ProcessError> {
        if spec.args.first().is_some_and(|arg| arg == "mkdir") {
            return Err(ProcessError::Spawn {
                program: spec.program.clone(),
                source: std::io::Error::other("fixture archive Recovery mkdir failure"),
            });
        }
        RealProcessRunner.spawn(spec, options)
    }
}

impl ProcessRunner for FailArchiveRebaseline {
    fn spawn(&self, spec: &ProcessSpec, options: SpawnOptions) -> Result<RunHandle, ProcessError> {
        if spec.args.iter().any(|arg| arg == "--resync-mode")
            && self.0.fetch_add(1, Ordering::SeqCst) == 1
        {
            return Err(ProcessError::Spawn {
                program: spec.program.clone(),
                source: std::io::Error::other("fixture re-baseline failure"),
            });
        }
        RealProcessRunner.spawn(spec, options)
    }
}

impl ProcessRunner for SeedArchivedLegacyName {
    fn spawn(&self, spec: &ProcessSpec, options: SpawnOptions) -> Result<RunHandle, ProcessError> {
        if spec.args.iter().any(|arg| arg == "--resync-mode")
            && !self.seeded.swap(true, Ordering::SeqCst)
        {
            write_old(&self.root.join("Finished/Notes:2025.txt"), b"legacy notes");
        }
        RealProcessRunner.spawn(spec, options)
    }
}

impl ProcessRunner for SlowUpload {
    fn spawn(&self, spec: &ProcessSpec, options: SpawnOptions) -> Result<RunHandle, ProcessError> {
        let mut spec = spec.clone();
        if spec.args.first().is_some_and(|arg| arg == "bisync") {
            spec.args.extend([
                "--disable=Copy".into(),
                "--transfers=1".into(),
                "--order-by=size,ascending".into(),
                "--bwlimit=512Ki".into(),
            ]);
        }
        RealProcessRunner.spawn(&spec, options)
    }
}

impl VolumeProbe for ScratchVolume {
    fn probe(&self, path: &Path) -> std::io::Result<MountedVolume> {
        let mut volume = OsVolumeProbe.probe(path)?;
        volume.mount_path = self.root.clone();
        volume.space.free_bytes = volume
            .space
            .free_bytes
            .min(self.free_override.load(Ordering::SeqCst));
        if path.starts_with(self.root.join("other-volume")) {
            volume.identity.stable_id = "different-test-volume".to_owned();
        }
        Ok(volume)
    }

    fn find(&self, _: &LocalBinding) -> std::io::Result<Option<MountedVolume>> {
        Ok(None)
    }
}

struct Fixture {
    scratch: TempDir,
    local: PathBuf,
    cloud: PathBuf,
    id: MappingId,
    free_override: Arc<AtomicU64>,
}

impl Fixture {
    fn new() -> Self {
        let scratch = TempDir::new().unwrap();
        let local = fs::canonicalize(scratch.path()).unwrap().join("mac-one");
        let cloud = local.with_file_name("cloud");
        fs::create_dir(&local).unwrap();
        fs::create_dir(&cloud).unwrap();
        Self {
            scratch,
            local,
            cloud,
            id: MappingId::new("research"),
            free_override: Arc::new(AtomicU64::new(u64::MAX)),
        }
    }

    fn manager(&self, state: &str) -> SyncManager {
        self.open(self.config(state))
    }

    fn config(&self, state: &str) -> ManagerConfig {
        let mut config = ManagerConfig::with_state_dir(self.scratch.path().join(state));
        config.finder_heartbeat_interval = None;
        config
    }

    fn open(&self, config: ManagerConfig) -> SyncManager {
        let volume = Arc::new(ScratchVolume {
            root: fs::canonicalize(self.scratch.path()).unwrap(),
            free_override: self.free_override.clone(),
        });
        let manager = SyncManager::open_with_volume_probe(config, volume).unwrap();
        manager
            .register_local_fixture_account("fixture", "Local fixture")
            .unwrap();
        manager
    }

    fn command(&self, local: &Path, label: &str) -> AddMappingCommand {
        let mut command = AddMappingCommand::local_fixture(
            "research",
            "fixture",
            "Data/Research",
            local,
            &self.cloud,
            self.scratch.path().join(format!("{label}-recovery")),
            self.scratch.path().join(format!("{label}-cloud-recovery")),
        )
        .unwrap();
        command.local_binding.mount_path = fs::canonicalize(self.scratch.path()).unwrap();
        command.local_binding.relative_dir = local.file_name().unwrap().into();
        command
    }

    fn populate(&self) {
        let folder = self.local.join("Finished");
        fs::create_dir_all(folder.join("proj/.git/objects")).unwrap();
        fs::create_dir(folder.join("node_modules")).unwrap();
        for i in 0..99 {
            write_old(&folder.join(format!("{i}.txt")), b"finished");
        }
        write_old(&folder.join("proj/.git/objects/fixture"), b"git object");
        fs::write(folder.join("node_modules/recent"), b"excluded").unwrap();
    }
}

#[test]
fn preview_and_first_sync_archive_nested_name_repairs_and_repair_unselected_folders() {
    for (folder, selected) in [
        ("Finished:2025", false),
        ("Finished", true),
        ("Finished", false),
    ] {
        let fixture = Fixture::new();
        let manager = fixture.manager("state");
        let root = fixture.local.join(folder);
        fs::create_dir(&root).unwrap();
        let mut command = fixture.command(&fixture.local, "one");
        let originals = fixture.local.with_file_name("Custom Originals");
        command.archived_originals_root = Some(originals.clone());
        let valid_name = folder == "Finished";
        let origin = if valid_name && !selected {
            ArchiveChoiceOrigin::Declined
        } else {
            ArchiveChoiceOrigin::Suggested
        };
        let selection = archive_choices(folder, origin);
        fs::create_dir(root.join("Reports:2025")).unwrap();
        write_old(&root.join("Reports:2025/Note:2025.txt"), b"note");
        for i in 0..99 {
            write_old(&root.join(format!("{i}.txt")), b"old");
        }

        let preview = manager
            .preflight_mapping_preview_with_archives(&command, Some(&fixture.id), &selection)
            .unwrap();
        let local = preview.local_inventory.unwrap();
        assert!(local.name_findings.is_empty());
        assert!(preview.archive_errors.is_empty());
        assert!(root.join("Reports:2025/Note:2025.txt").exists());
        assert_eq!(local.name_renames.len(), if valid_name { 2 } else { 3 });
        assert_eq!(local.archive_candidates.len(), usize::from(valid_name));
        assert_eq!(preview.checked_archives.len(), usize::from(selected));
        if valid_name {
            assert!(local.archive_candidates[0].suggested);
        }
        manager
            .add_mapping_with_archives(command, selection)
            .unwrap();
        if selected {
            // Reopen a draft whose repairs were interrupted after the parent rename.
            fs::rename(root.join("Reports:2025"), root.join("Reports-2025")).unwrap();
        } else {
            assert!(
                manager.snapshot().mappings[0]
                    .archived_originals_root
                    .is_none()
            );
        }
        manager.shutdown().unwrap();
        let mut config = fixture.config("state");
        let launcher = Arc::new(FakeBisyncLauncher::new());
        launcher.push_script(Default::default());
        config.launcher = launcher;
        let manager = fixture.open(config);
        manager
            .start_initialize(InitializeCommand {
                mapping_id: fixture.id.clone(),
                expected_direction: Some(InitPreference::Path1),
            })
            .unwrap();
        let status = manager.wait_until_idle(Duration::from_secs(10)).unwrap();
        assert_eq!(status.mappings[0].readiness, Readiness::Ready, "{status:?}");
        if selected {
            assert_eq!(status.archives[0].state, ArchiveState::Complete);
            assert_eq!(
                fs::read(originals.join("Research/Finished/Reports-2025/Note-2025.txt")).unwrap(),
                b"note"
            );
            let mut zip =
                zip::ZipArchive::new(fs::File::open(fixture.local.join("Finished.zip")).unwrap())
                    .unwrap();
            assert!(zip.by_name("Finished/Reports-2025/Note-2025.txt").is_ok());
            assert!(zip.by_name("Finished/Reports:2025/Note:2025.txt").is_err());
        } else {
            assert!(status.archives.is_empty());
            assert!(!originals.exists());
            let repaired = if valid_name { folder } else { "Finished-2025" };
            assert_eq!(
                fs::read(
                    fixture
                        .local
                        .join(repaired)
                        .join("Reports-2025/Note-2025.txt")
                )
                .unwrap(),
                b"note"
            );
        }
    }
}

#[test]
fn resume_reuses_the_finished_zip_and_counts_it_as_already_present() {
    if pinned_binary_path().is_none() {
        eprintln!("Skipping archive resume: pinned rclone is absent");
        return;
    }
    let fixture = Fixture::new();
    fixture.populate();
    let ordinary = vec![42; 4 * 1024 * 1024];
    fs::write(fixture.local.join("ordinary.bin"), &ordinary).unwrap();
    let partial = "leftover.zip.foldersync-partial";
    fs::write(fixture.local.join(partial), b"local staging").unwrap();

    let mut config = fixture.config("state");
    config.launcher = Arc::new(RealBisyncLauncher::with_process_runner(
        None,
        Arc::new(SlowUpload),
    ));
    let manager = fixture.open(config);
    let mut command = fixture.command(&fixture.local, "one");
    command.extra_exclusions.insert("node_modules/**".into());
    manager
        .add_mapping_with_archives(command, selected())
        .unwrap();
    manager
        .start_initialize(InitializeCommand {
            mapping_id: fixture.id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(15);
    while !fixture.cloud.join("Finished.zip").exists() {
        assert!(Instant::now() < deadline, "{:?}", manager.snapshot());
        thread::sleep(Duration::from_millis(10));
    }
    manager.stop_run(fixture.id.clone()).unwrap();
    let snapshot = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    let stopped = snapshot.mappings[0]
        .stopped_first_sync
        .as_ref()
        .expect("first sync can resume");
    assert_eq!(stopped.total_files, Some(2));
    assert_eq!(stopped.files_copied, 1);
    assert!(!fixture.cloud.join("ordinary.bin").exists());
    let interrupted = manager
        .get_run(snapshot.mappings[0].last_run_id.as_ref().unwrap())
        .unwrap()
        .unwrap();
    let archive = &snapshot.archives[0];
    assert_eq!(archive.state, ArchiveState::Complete);
    let holding = archive.holding_path.clone().unwrap();
    let zip_path = fixture.local.join("Finished.zip");
    let zip_metadata = fs::metadata(&zip_path).unwrap();
    manager.shutdown().unwrap();

    fs::write(fixture.cloud.join(partial), b"destination staging").unwrap();
    let manager = fixture.manager("state");
    let events = manager.subscribe_events(256);
    manager.resume_first_sync(fixture.id.clone()).unwrap();
    let snapshot = manager.wait_until_idle(Duration::from_secs(60)).unwrap();
    assert_eq!(
        snapshot.mappings[0].readiness,
        Readiness::Ready,
        "{snapshot:?}"
    );
    assert_eq!(
        snapshot.mappings[0].active_generation_id.as_ref(),
        Some(&interrupted.generation_id)
    );
    assert_eq!(snapshot.archives[0].holding_path.as_ref(), Some(&holding));
    let zip_after = fs::metadata(&zip_path).unwrap();
    assert_eq!(zip_metadata.ino(), zip_after.ino());
    assert_eq!(
        zip_metadata.modified().unwrap(),
        zip_after.modified().unwrap()
    );
    assert_eq!(
        fs::read(&zip_path).unwrap(),
        fs::read(fixture.cloud.join("Finished.zip")).unwrap()
    );
    assert_eq!(
        fs::read(fixture.cloud.join("ordinary.bin")).unwrap(),
        ordinary
    );
    assert_eq!(
        fs::read(fixture.local.join(partial)).unwrap(),
        b"local staging"
    );
    assert_eq!(
        fs::read(fixture.cloud.join(partial)).unwrap(),
        b"destination staging"
    );
    assert!(events.try_iter().any(|event| matches!(event, ManagerEvent::RunProgress {
        bytes_already_present,
        expected_bytes: Some(expected_bytes),
        files_already_present: 1,
        first_sync_total_files: Some(2),
        ..
    } if bytes_already_present == zip_metadata.len() && expected_bytes == zip_metadata.len() + ordinary.len() as u64)));
    manager.shutdown().unwrap();
}

fn write_old(path: &Path, contents: &[u8]) {
    fs::write(path, contents).unwrap();
    fs::File::open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000)))
        .unwrap();
}

#[test]
fn archive_suggestions_use_frozen_exclusions_and_persist_the_dismissed_fingerprint() {
    let fixture = Fixture::new();
    fixture.populate();
    let finished = fixture.local.join("Finished");
    write_old(&finished.join("pending.zip.foldersync-partial"), b"private");
    let mut config = fixture.config("state");
    let launcher = Arc::new(FakeBisyncLauncher::new());
    launcher.push_script(FakeLaunchScript::default());
    config.launcher = launcher;
    let manager = fixture.open(config);
    let mut command = fixture.command(&fixture.local, "one");
    command.extra_exclusions = BTreeSet::from([".git/**".into(), "node_modules/**".into()]);
    manager.add_mapping(command).unwrap();
    manager
        .initialize(InitializeCommand {
            mapping_id: fixture.id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
    assert_eq!(
        manager
            .wait_until_idle(Duration::from_secs(15))
            .unwrap()
            .mappings[0]
            .readiness,
        Readiness::Ready
    );
    let control = ProcessControl::default();
    assert!(
        manager
            .archive_suggestions(&fixture.id, false, &control)
            .unwrap()
            .is_empty()
    );

    let ordinary = finished.join("100.txt");
    write_old(&ordinary, b"finished");
    let found = manager
        .archive_suggestions(&fixture.id, true, &control)
        .unwrap();
    assert_eq!(found.len(), 1);
    let suggestion = &found[0];
    assert_eq!(suggestion.candidate.name, "Finished");
    assert_eq!(suggestion.candidate.file_count, 100);
    assert_eq!(suggestion.candidate.bytes, 800);
    assert_eq!(suggestion.candidate.estimated_seconds_saved, 40);
    assert_eq!(
        manager
            .archive_suggestions(&fixture.id, false, &control)
            .unwrap(),
        found
    );
    manager
        .dismiss_archive_suggestion(&fixture.id, "Finished", &suggestion.fingerprint)
        .unwrap();
    assert!(
        manager
            .archive_suggestions(&fixture.id, false, &control)
            .unwrap()
            .is_empty()
    );
    assert!(manager.snapshot().archives.is_empty());
    manager.shutdown().unwrap();

    let manager = fixture.manager("state");
    let records = manager.list_mappings_records().unwrap();
    assert_eq!(
        records[0].archive_folders.get("Finished"),
        Some(&ArchiveChoice {
            origin: ArchiveChoiceOrigin::Declined,
            fingerprint: Some(suggestion.fingerprint.clone()),
        })
    );
    fs::write(finished.join("node_modules/recent"), b"new excluded bytes").unwrap();
    assert!(
        manager
            .archive_suggestions(&fixture.id, true, &control)
            .unwrap()
            .is_empty()
    );
    fs::File::open(&ordinary)
        .unwrap()
        .set_times(
            FileTimes::new().set_modified(UNIX_EPOCH + Duration::new(1_600_000_000, 1_000_000)),
        )
        .unwrap();
    let changed = manager
        .archive_suggestions(&fixture.id, true, &control)
        .unwrap();
    assert_eq!(changed[0].candidate, suggestion.candidate);
    assert_ne!(changed[0].fingerprint, suggestion.fingerprint);
    assert!(
        manager
            .dismiss_archive_suggestion(&fixture.id, "Finished", &suggestion.fingerprint)
            .is_err()
    );

    let cancelled = ProcessControl::default();
    cancelled.cancel();
    assert!(
        manager
            .archive_suggestions(&fixture.id, true, &cancelled)
            .is_err()
    );
    fs::write(fixture.local.join("Finished.zip"), b"existing archive").unwrap();
    assert!(
        manager
            .archive_suggestions(&fixture.id, true, &control)
            .unwrap()
            .is_empty()
    );
    manager.shutdown().unwrap();
}

fn selected() -> ArchiveChoices {
    archive_choices("Finished", ArchiveChoiceOrigin::Suggested)
}

#[test]
fn archive_later_preserves_exact_originals_and_rebaselines_before_normal_sync() {
    if pinned_binary_path().is_none() {
        return;
    }
    let fixture = Fixture::new();
    let source = fixture.local.join("Finished");
    fs::create_dir(&source).unwrap();
    for i in 0..20 {
        write_old(
            &source.join(format!("{i}.txt")),
            format!("archive-{i}").as_bytes(),
        );
    }
    fs::create_dir(source.join("node_modules")).unwrap();
    write_old(&source.join("node_modules/cache"), b"excluded bytes");
    write_old(&fixture.local.join("Keep.txt"), b"unrelated");
    let manager = fixture.manager("state");
    let mut command = fixture.command(&fixture.local, "one");
    command.extra_exclusions.insert("node_modules/**".into());
    manager.add_mapping(command).unwrap();
    manager
        .initialize(InitializeCommand {
            mapping_id: fixture.id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
    let before = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    let original_generation = before.mappings[0].active_generation_id.clone().unwrap();
    let custom = fixture.local.with_file_name("Custom Originals");
    let review = manager
        .preview_archive_later(&fixture.id, "Finished", Some(&custom))
        .unwrap();
    assert_eq!(review.candidate.file_count, 20);
    assert!(review.space.required_bytes > review.candidate.bytes);
    assert_eq!(review.space.volume_name, before.mappings[0].volume_name);
    assert!(review.space.shortage().is_none());
    let included_bytes = review.candidate.bytes;

    // The disk lost free space since Review, before any ZIP or catch-up run.
    let before_runs = manager.list_runs(&fixture.id).unwrap().len();
    fixture.free_override.store(12_000, Ordering::SeqCst);
    let low_space = manager
        .preview_archive_later(&fixture.id, "Finished", Some(&custom))
        .unwrap();
    assert_eq!(low_space.space.free_bytes, 12_000);
    assert_eq!(low_space.space.required_bytes, review.space.required_bytes);
    assert!(low_space.space.shortage().is_some());
    manager.archive_later(review).unwrap();
    let failed_preflight = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(failed_preflight.mappings[0].readiness, Readiness::Ready);
    assert_eq!(failed_preflight.mappings[0].counters.open_recovery_cases, 0);
    assert_eq!(manager.list_runs(&fixture.id).unwrap().len(), before_runs);
    assert!(source.is_dir());
    assert!(!custom.exists());
    assert!(manager.recent_events().iter().any(|event| matches!(
        event, ManagerEvent::PreflightFailed { cause, .. }
            if cause.starts_with("Not enough space") && cause.ends_with("12 KB free.")
    )));

    fixture.free_override.store(u64::MAX, Ordering::SeqCst);
    let review = manager
        .preview_archive_later(&fixture.id, "Finished", Some(&custom))
        .unwrap();
    manager.archive_later(review).unwrap();
    let after = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(after.mappings[0].readiness, Readiness::Ready);
    assert_eq!(
        after.mappings[0].archived_originals_root.as_ref(),
        Some(&custom)
    );
    assert_ne!(
        after.mappings[0].active_generation_id.as_ref(),
        Some(&original_generation),
        "{:?}",
        manager
            .recent_events()
            .into_iter()
            .filter(|event| matches!(event, ManagerEvent::PreflightFailed { .. }))
            .collect::<Vec<_>>()
    );
    let holding = custom.join("Research/Finished");
    let run = manager
        .list_runs(&fixture.id)
        .unwrap()
        .into_iter()
        .find(|run| run.mode == "archive_move")
        .unwrap();
    for i in 0..20 {
        let name = format!("{i}.txt");
        let expected = format!("archive-{i}");
        assert_eq!(fs::read(holding.join(&name)).unwrap(), expected.as_bytes());
        assert_eq!(
            fs::read(Path::new(&run.backup_dir2).join("Finished").join(&name)).unwrap(),
            expected.as_bytes()
        );
        assert!(!fixture.cloud.join("Finished").join(&name).exists());
    }
    let zip = fs::read(fixture.local.join("Finished.zip")).unwrap();
    assert_eq!(fs::read(fixture.cloud.join("Finished.zip")).unwrap(), zip);
    assert_eq!(
        fs::read(fixture.cloud.join("Keep.txt")).unwrap(),
        b"unrelated"
    );
    assert!(!source.exists());
    let archive = after
        .archives
        .iter()
        .find(|a| a.folder == "Finished")
        .unwrap();
    assert_eq!(archive.state, ArchiveState::Complete);
    assert_eq!(
        archive.original_bytes,
        Some(included_bytes + b"excluded bytes".len() as u64)
    );
    assert_eq!(
        fs::read(holding.join("node_modules/cache")).unwrap(),
        b"excluded bytes"
    );
    manager.shutdown().unwrap();
    let manager = fixture.manager("state");
    assert_eq!(
        manager.snapshot().mappings[0]
            .archived_originals_root
            .as_ref(),
        Some(&custom)
    );
    manager.run_now(fixture.id.clone()).unwrap();
    let after_sync = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(after_sync.mappings[0].readiness, Readiness::Ready);
    let normal = manager.list_runs(&fixture.id).unwrap().remove(0);
    assert_eq!(normal.mode, "normal");
    assert_eq!(normal.outcome_kind.as_deref(), Some("success"));
    fs::remove_file(fixture.local.join("Keep.txt")).unwrap();
    manager.run_now(fixture.id.clone()).unwrap();
    let guarded = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(guarded.mappings[0].readiness, Readiness::RecoveryRequired);
    assert_eq!(
        fs::read(fixture.cloud.join("Keep.txt")).unwrap(),
        b"unrelated"
    );
    assert_eq!(
        manager
            .inspect_recovery(fixture.id.clone())
            .unwrap()
            .open_cases[0]
            .case
            .reason_kind,
        "deletion_guard_aborted"
    );
    manager.shutdown().unwrap();
}

#[test]
fn archive_later_finish_releases_hold_after_a_failed_restore() {
    archive_later_resolves_postmove_hold(true);
}

#[test]
fn archive_later_restore_returns_moved_files_and_releases_hold() {
    archive_later_resolves_postmove_hold(false);
}

fn archive_later_resolves_postmove_hold(finish: bool) {
    if pinned_binary_path().is_none() {
        return;
    }
    let fixture = Fixture::new();
    fs::create_dir(fixture.local.join("Finished")).unwrap();
    write_old(&fixture.local.join("Finished/original.txt"), b"archive");
    let mut config = fixture.config("state");
    config.launcher = Arc::new(RealBisyncLauncher::with_process_runner(
        None,
        Arc::new(FailArchiveRebaseline::default()),
    ));
    let manager = fixture.open(config);
    manager
        .add_mapping(fixture.command(&fixture.local, "one"))
        .unwrap();
    manager
        .initialize(InitializeCommand {
            mapping_id: fixture.id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
    manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    let holding = fixture.local.with_file_name("Custom Originals");
    manager
        .archive_later(
            manager
                .preview_archive_later(&fixture.id, "Finished", Some(&holding))
                .unwrap(),
        )
        .unwrap();
    let held = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(held.mappings[0].readiness, Readiness::RecoveryRequired);
    assert!(held.mappings[0].archive_move_held);
    let live = fixture.cloud.join("Finished/original.txt");
    if finish {
        fs::create_dir_all(live.parent().unwrap()).unwrap();
        fs::write(&live, b"unrelated").unwrap();
    }
    manager.restore_archive_later(&fixture.id).unwrap();
    let held = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    if finish {
        assert!(held.mappings[0].archive_move_held);
        assert_eq!(fs::read(&live).unwrap(), b"unrelated");
        fs::remove_file(&live).unwrap();
        manager.finish_archive_later(&fixture.id).unwrap();
    }
    let finished = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(finished.mappings[0].readiness, Readiness::Ready);
    assert!(
        manager
            .inspect_recovery(fixture.id.clone())
            .unwrap()
            .open_cases
            .is_empty()
    );
    if finish {
        assert_eq!(
            finished.mappings[0].archived_originals_root.as_ref(),
            Some(&holding)
        );
        assert!(fixture.cloud.join("Finished.zip").is_file());
        assert!(
            finished
                .archives
                .iter()
                .any(|item| item.state == ArchiveState::Complete)
        );
    } else {
        assert_eq!(fs::read(&live).unwrap(), b"archive");
        assert_eq!(
            fs::read(fixture.local.join("Finished/original.txt")).unwrap(),
            b"archive"
        );
        assert!(!fixture.local.join("Finished.zip").exists());
        assert!(!fixture.cloud.join("Finished.zip").exists());
        assert_no_archive_journal(&fixture);
    }
    manager.run_now(fixture.id.clone()).unwrap();
    assert_eq!(
        manager
            .wait_until_idle(Duration::from_secs(30))
            .unwrap()
            .mappings[0]
            .readiness,
        Readiness::Ready
    );
    manager.shutdown().unwrap();
}

#[test]
fn archive_later_restore_clears_hold_when_recovery_mkdir_failed() {
    if pinned_binary_path().is_none() {
        return;
    }
    let fixture = Fixture::new();
    fs::create_dir(fixture.local.join("Finished")).unwrap();
    write_old(&fixture.local.join("Finished/original.txt"), b"archive");
    let config = fixture.config("state");
    let mut accounts = AccountServiceConfig::with_state_dir(fixture.scratch.path().join("state"));
    accounts.process_runner = Arc::new(FailArchiveRecoveryMkdir);
    let manager = SyncManager::open_with_account_config(config, accounts).unwrap();
    manager
        .register_local_fixture_account("fixture", "Local fixture")
        .unwrap();
    manager
        .add_mapping(
            AddMappingCommand::local_fixture(
                "research",
                "fixture",
                "Data/Research",
                &fixture.local,
                &fixture.cloud,
                fixture.scratch.path().join("local-recovery"),
                fixture.scratch.path().join("cloud-recovery"),
            )
            .unwrap(),
        )
        .unwrap();
    manager
        .initialize(InitializeCommand {
            mapping_id: fixture.id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
    manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    let holding = fixture.local.with_file_name("Custom Originals");
    manager
        .archive_later(
            manager
                .preview_archive_later(&fixture.id, "Finished", Some(&holding))
                .unwrap(),
        )
        .unwrap();
    let held = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert!(
        held.mappings[0].archive_move_held,
        "{:?}",
        manager.recent_events()
    );
    let cases = manager
        .inspect_recovery(fixture.id.clone())
        .unwrap()
        .open_cases;
    assert!(
        cases[0]
            .case
            .cause
            .contains("fixture archive Recovery mkdir failure")
    );
    manager.restore_archive_later(&fixture.id).unwrap();
    let restored = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(restored.mappings[0].readiness, Readiness::Ready);
    assert!(
        manager
            .inspect_recovery(fixture.id.clone())
            .unwrap()
            .open_cases
            .is_empty()
    );
    for root in [&fixture.local, &fixture.cloud] {
        assert_eq!(
            fs::read(root.join("Finished/original.txt")).unwrap(),
            b"archive"
        );
        assert!(!root.join("Finished.zip").exists());
    }
    assert_no_archive_journal(&fixture);
    manager.run_now(fixture.id.clone()).unwrap();
    manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    manager.shutdown().unwrap();
}

#[test]
fn archive_later_repairs_legacy_synced_names_before_creating_the_zip() {
    if pinned_binary_path().is_none() {
        return;
    }
    let fixture = Fixture::new();
    fs::create_dir(fixture.local.join("Finished")).unwrap();
    for i in 0..15 {
        write_old(&fixture.local.join(format!("keep-{i}.txt")), b"keep");
    }
    write_old(&fixture.local.join("Finished/Report.txt"), b"archive");
    let mut config = fixture.config("state");
    config.launcher = Arc::new(RealBisyncLauncher::with_process_runner(
        None,
        Arc::new(SeedArchivedLegacyName {
            root: fixture.local.clone(),
            seeded: AtomicBool::new(false),
        }),
    ));
    let manager = fixture.open(config);
    manager
        .add_mapping(fixture.command(&fixture.local, "one"))
        .unwrap();
    manager
        .initialize(InitializeCommand {
            mapping_id: fixture.id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
    manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert!(fixture.cloud.join("Finished/Notes:2025.txt").exists());
    let holding = fixture.local.with_file_name("Custom Originals");
    let review = manager
        .preview_archive_later(&fixture.id, "Finished", Some(&holding))
        .unwrap();
    manager.archive_later(review).unwrap();
    let snapshot = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert!(
        snapshot
            .archives
            .iter()
            .any(|item| item.state == ArchiveState::Complete),
        "{:?}",
        manager
            .recent_events()
            .into_iter()
            .filter(|e| matches!(e, ManagerEvent::PreflightFailed { .. }))
            .collect::<Vec<_>>()
    );
    let mut zip =
        zip::ZipArchive::new(fs::File::open(fixture.local.join("Finished.zip")).unwrap()).unwrap();
    assert!(zip.by_name("Finished/Notes-2025.txt").is_ok());
    assert_eq!(
        fs::read(holding.join("Research/Finished/Notes-2025.txt")).unwrap(),
        b"legacy notes"
    );
    assert!(!fixture.cloud.join("Finished/Notes:2025.txt").exists());
    manager.shutdown().unwrap();
}

#[test]
fn archive_later_refuses_a_newer_cloud_edit_before_moving_any_files() {
    if pinned_binary_path().is_none() {
        return;
    }
    let fixture = Fixture::new();
    fs::create_dir(fixture.local.join("Finished")).unwrap();
    let name = "Finished/old.txt";
    write_old(&fixture.local.join(name), b"original");
    let manager = fixture.manager("state");
    manager
        .add_mapping(fixture.command(&fixture.local, "one"))
        .unwrap();
    manager
        .initialize(InitializeCommand {
            mapping_id: fixture.id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
    let before = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    let custom = fixture.local.with_file_name("Custom Originals");
    let review = manager
        .preview_archive_later(&fixture.id, "Finished", Some(&custom))
        .unwrap();
    write_old(&fixture.cloud.join(name), b"modified");
    manager.archive_later(review).unwrap();
    let after = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(
        before.mappings[0].active_generation_id,
        after.mappings[0].active_generation_id
    );
    assert_eq!(fs::read(fixture.local.join(name)).unwrap(), b"original");
    assert_eq!(fs::read(fixture.cloud.join(name)).unwrap(), b"modified");
    assert!(!fixture.cloud.join("Finished.zip").exists());
    assert!(!custom.exists());
    assert!(
        !manager
            .list_runs(&fixture.id)
            .unwrap()
            .iter()
            .any(|run| run.mode == "archive_move")
    );
    manager.shutdown().unwrap();
}

#[test]
fn archive_later_leaves_unlisted_cloud_files_in_place() {
    if pinned_binary_path().is_none() {
        return;
    }
    let fixture = Fixture::new();
    fs::create_dir(fixture.local.join("Finished")).unwrap();
    write_old(&fixture.local.join("Finished/old.txt"), b"original");
    let manager = fixture.manager("state");
    let mut command = fixture.command(&fixture.local, "one");
    command.extra_exclusions.insert(".git/**".into());
    manager.add_mapping(command).unwrap();
    manager
        .initialize(InitializeCommand {
            mapping_id: fixture.id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
    manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    fs::create_dir(fixture.cloud.join("Finished/.git")).unwrap();
    let ignored = fixture.cloud.join("Finished/.git/history");
    fs::write(&ignored, b"cloud-only").unwrap();
    let custom = fixture.local.with_file_name("Custom Originals");
    manager
        .archive_later(
            manager
                .preview_archive_later(&fixture.id, "Finished", Some(&custom))
                .unwrap(),
        )
        .unwrap();
    manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(fs::read(ignored).unwrap(), b"cloud-only");
    assert!(fixture.local.join("Finished/old.txt").exists());
    assert!(!custom.exists());
    assert!(!fixture.cloud.join("Finished.zip").exists());
    assert!(manager.recent_events().iter().any(|event| matches!(event,
        ManagerEvent::PreflightFailed { cause, .. } if cause.contains("Finished/.git/history"))));
    manager.shutdown().unwrap();
}

#[test]
fn archive_later_stop_during_zip_keeps_originals_and_resumes_before_sync() {
    if pinned_binary_path().is_none() {
        return;
    }
    let fixture = Fixture::new();
    fs::create_dir(fixture.local.join("Finished")).unwrap();
    let source = fixture.local.join("Finished/large.txt");
    fs::File::create(&source)
        .unwrap()
        .set_len(32 * 1024 * 1024)
        .unwrap();
    let manager = fixture.manager("state");
    manager
        .add_mapping(fixture.command(&fixture.local, "one"))
        .unwrap();
    manager
        .initialize(InitializeCommand {
            mapping_id: fixture.id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
    manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    let custom = fixture.local.with_file_name("Custom Originals");
    let review = manager
        .preview_archive_later(&fixture.id, "Finished", Some(&custom))
        .unwrap();
    manager.archive_later(review).unwrap();
    let deadline = Instant::now() + Duration::from_secs(25);
    while !manager
        .snapshot()
        .archives
        .iter()
        .any(|archive| matches!(archive.state, ArchiveState::Creating { .. }))
    {
        assert!(Instant::now() < deadline, "archive creation did not start");
        thread::sleep(Duration::from_millis(1));
    }
    assert!(manager.run_now(fixture.id.clone()).is_err());
    manager.stop_run(fixture.id.clone()).unwrap();
    let stopped = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(stopped.mappings[0].readiness, Readiness::Ready);
    assert!(
        manager
            .inspect_recovery(fixture.id.clone())
            .unwrap()
            .open_cases
            .is_empty()
    );
    assert_eq!(
        manager.list_mappings_records().unwrap()[0].last_run_outcome,
        Some(sync_core::RunOutcome::Stopped)
    );
    assert!(source.exists());
    assert!(!fixture.cloud.join("Finished.zip").exists());
    manager.shutdown().unwrap();
    let manager = fixture.manager("state");
    manager.run_now(fixture.id.clone()).unwrap();
    let finished = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert!(
        finished
            .archives
            .iter()
            .any(|archive| archive.folder == "Finished" && archive.state == ArchiveState::Complete)
    );
    assert!(fixture.cloud.join("Finished.zip").is_file());
    manager.shutdown().unwrap();
}

#[test]
fn archive_later_aborts_when_a_file_changes_during_zip_creation() {
    archive_later_aborts_during_zip_creation(false);
}

#[test]
fn archive_later_clears_pending_record_when_source_vanishes_before_move() {
    archive_later_aborts_during_zip_creation(true);
}

fn assert_no_archive_journal(fixture: &Fixture) {
    let journal = fixture
        .scratch
        .path()
        .join("state/mappings/research/archive-journal.json");
    let data: serde_json::Value = serde_json::from_slice(&fs::read(journal).unwrap()).unwrap();
    assert_eq!(data, serde_json::json!({}));
}

fn archive_later_aborts_during_zip_creation(vanish: bool) {
    use std::io::Write;
    if pinned_binary_path().is_none() {
        return;
    }
    let fixture = Fixture::new();
    fs::create_dir(fixture.local.join("Finished")).unwrap();
    let source = fixture.local.join("Finished/large.txt");
    let original_size = 32 * 1024 * 1024;
    fs::File::create(&source)
        .unwrap()
        .set_len(original_size)
        .unwrap();
    let manager = fixture.manager("state");
    manager
        .add_mapping(fixture.command(&fixture.local, "one"))
        .unwrap();
    manager
        .initialize(InitializeCommand {
            mapping_id: fixture.id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
    manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    let custom = fixture.local.with_file_name("Custom Originals");
    manager
        .archive_later(
            manager
                .preview_archive_later(&fixture.id, "Finished", Some(&custom))
                .unwrap(),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(25);
    while !manager
        .snapshot()
        .archives
        .iter()
        .any(|archive| matches!(archive.state, ArchiveState::Creating { .. }))
    {
        assert!(Instant::now() < deadline, "archive creation did not start");
        thread::sleep(Duration::from_millis(1));
    }
    let moved_aside = fixture.local.with_file_name("moved-aside");
    let folder = source.parent().unwrap();
    if vanish {
        fs::rename(folder, &moved_aside).unwrap();
    } else {
        fs::OpenOptions::new()
            .append(true)
            .open(&source)
            .unwrap()
            .write_all(b"!")
            .unwrap();
    }
    let snapshot = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(snapshot.mappings[0].readiness, Readiness::Ready);
    assert_no_archive_journal(&fixture);
    assert_eq!(
        fs::metadata(fixture.cloud.join("Finished/large.txt"))
            .unwrap()
            .len(),
        original_size
    );
    assert!(!custom.join("Research/Finished").exists());
    assert!(!fixture.local.join("Finished.zip").exists());
    assert!(!fixture.cloud.join("Finished.zip").exists());
    if vanish {
        fs::rename(moved_aside, folder).unwrap();
        manager.run_now(fixture.id.clone()).unwrap();
        manager.wait_until_idle(Duration::from_secs(30)).unwrap();
        let run = manager.list_runs(&fixture.id).unwrap().remove(0);
        assert_eq!(run.mode, "normal");
        assert_eq!(run.outcome_kind.as_deref(), Some("success"));
    } else {
        assert_eq!(fs::metadata(&source).unwrap().len(), original_size + 1);
        assert!(manager.recent_events().iter().any(|event| matches!(event,
            ManagerEvent::PreflightFailed { cause, .. } if cause.contains("changed while it was being archived"))));
    }
    manager.shutdown().unwrap();
}

fn archive_choices(folder: &str, origin: ArchiveChoiceOrigin) -> ArchiveChoices {
    ArchiveChoices::from([(folder.to_owned(), ArchiveChoice::new(origin))])
}

#[test]
fn declined_archives_allow_download_first_sync_setup() {
    let fixture = Fixture::new();
    fs::write(fixture.cloud.join("remote.txt"), b"download me").unwrap();
    let manager = fixture.manager("state");
    let command = fixture.command(&fixture.local, "one");
    let declined = archive_choices("Finished", ArchiveChoiceOrigin::Declined);

    let added = manager
        .add_mapping_with_archives(command.clone(), declined.clone())
        .unwrap();
    assert!(added.snapshot.archives.is_empty());

    let prepared = manager
        .prepare_first_sync_mapping(
            command,
            declined,
            &ProcessControl::default(),
            &mut WizardInventoryCache::default(),
        )
        .unwrap();
    let committed = manager.commit_prepared_first_sync(prepared).unwrap();
    assert!(committed.snapshot.archives.is_empty());
    manager.shutdown().unwrap();
}

#[test]
fn nested_git_is_suggested_without_rewriting_a_saved_mapping() {
    let fixture = Fixture::new();
    let repo = fixture.local.join("a/b/repo");
    fs::create_dir_all(repo.join(".git/objects")).unwrap();
    fs::write(repo.join(".git/objects/fixture"), b"pack").unwrap();
    fs::write(repo.join(".git/index"), b"index").unwrap();
    fs::write(repo.join(".gitignore"), b"scratch").unwrap();
    let mut command = fixture.command(&fixture.local, "one");
    command.extra_exclusions.insert("*.bak".into());

    let manager = fixture.manager("state");
    manager.add_mapping(command.clone()).unwrap();
    let saved = manager
        .list_mappings_records()
        .unwrap()
        .remove(0)
        .exclusions;
    assert!(saved.iter().any(|pattern| pattern == "*.bak"));
    assert!(!saved.iter().any(|pattern| pattern == ".git/**"));
    manager.shutdown().unwrap();

    let reopened = fixture.manager("state");
    let preview = reopened
        .preflight_mapping_preview(&command, Some(&fixture.id))
        .unwrap();
    let inventory = preview.local_inventory.unwrap();
    let git = &inventory.suggested_folders[".git/**"];
    assert_eq!(
        (git.folder_count, git.file_count, git.total_bytes),
        (1, 2, Some(9))
    );
    assert_eq!(inventory.file_count, 3);
    assert_eq!(
        reopened.list_mappings_records().unwrap()[0].exclusions,
        saved
    );
    reopened.shutdown().unwrap();
}

#[test]
fn explicitly_chosen_recent_folder_passes_review_and_is_archived_on_start() {
    let fixture = Fixture::new();
    let folder = fixture.local.join("Active");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("draft.txt"), b"scratch draft").unwrap();
    fs::create_dir_all(folder.join("repo/.git/objects")).unwrap();
    fs::create_dir(folder.join("repo/.github")).unwrap();
    fs::create_dir(folder.join("worktree")).unwrap();
    fs::write(folder.join("repo/.git/objects/fixture"), b"git object").unwrap();
    fs::write(folder.join("repo/.gitignore"), b"ignore rules").unwrap();
    fs::write(folder.join("repo/.github/workflow.yml"), b"workflow").unwrap();
    fs::write(folder.join("worktree/.git"), b"gitdir: ../repo/.git").unwrap();
    let mut config = fixture.config("state");
    config.launcher = Arc::new(FakeBisyncLauncher::new());
    let manager = fixture.open(config);
    let mut command = fixture.command(&fixture.local, "one");
    command.extra_exclusions.insert(".git/**".into());

    let automatic = archive_choices("Active", ArchiveChoiceOrigin::Suggested);
    let preview = manager
        .preflight_mapping_preview_with_archives(&command, None, &automatic)
        .unwrap();
    assert!(
        preview
            .archive_errors
            .iter()
            .any(|error| error.contains("suggestion requirements"))
    );

    let explicit = archive_choices("Active", ArchiveChoiceOrigin::UserChosen);
    let preview = manager
        .preflight_mapping_preview_with_archives(&command, None, &explicit)
        .unwrap();
    assert!(
        preview.archive_errors.is_empty(),
        "{:?}",
        preview.archive_errors
    );
    manager
        .add_mapping_with_archives(command, explicit)
        .unwrap();
    manager
        .start_initialize(InitializeCommand {
            mapping_id: fixture.id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
    let done = manager.wait_until_idle(Duration::from_secs(15)).unwrap();
    assert_eq!(done.archives[0].state, ArchiveState::Complete, "{done:?}");
    assert_eq!(
        done.archives[0].holding_path.as_deref(),
        Some(
            fixture
                .local
                .with_file_name("FolderSync Archived Originals")
                .join("Research/Active")
                .as_path()
        )
    );
    let mut zip =
        zip::ZipArchive::new(fs::File::open(fixture.local.join("Active.zip")).unwrap()).unwrap();
    assert!(zip.by_name("Active/repo/.git/objects/fixture").is_err());
    for name in [
        "draft.txt",
        "repo/.gitignore",
        "repo/.github/workflow.yml",
        "worktree/.git",
    ] {
        assert!(zip.by_name(&format!("Active/{name}")).is_ok(), "{name}");
    }
    assert!(!folder.exists());
    assert_eq!(
        fs::read(
            done.archives[0]
                .holding_path
                .as_ref()
                .unwrap()
                .join("draft.txt")
        )
        .unwrap(),
        b"scratch draft",
    );
    manager.shutdown().unwrap();
}

#[test]
fn custom_archived_originals_folder_round_trips_and_remains_user_managed() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    fixture.populate();
    let chosen = fixture.local.with_file_name("custom").join("originals");
    let mut config = fixture.config("state");
    config.launcher = Arc::new(FakeBisyncLauncher::new());
    let manager = fixture.open(config);
    let mut command = fixture.command(&fixture.local, "one");
    command.archived_originals_root = Some(chosen.clone());
    command.extra_exclusions.insert("node_modules/**".into());
    let draft = manager
        .prepare_draft_mapping(command.clone(), selected(), &ProcessControl::default())
        .unwrap();
    manager.commit_prepared_draft(draft).unwrap();
    assert!(!chosen.exists());
    manager.shutdown().unwrap();

    let mut config = fixture.config("state");
    let launcher = Arc::new(FakeBisyncLauncher::new());
    launcher.push_script(FakeLaunchScript::default());
    launcher.push_script(FakeLaunchScript::default());
    config.launcher = launcher;
    let manager = fixture.open(config);
    let persisted = manager.snapshot();
    assert_eq!(
        persisted.mappings[0].archived_originals_root.as_ref(),
        Some(&chosen)
    );
    let listing = manager.list_mappings_records().unwrap();
    assert_eq!(listing[0].archive_folders, selected());
    command
        .archived_originals_root
        .clone_from(&listing[0].archived_originals_root);
    let preview = manager
        .preflight_mapping_preview_with_archives(&command, Some(&fixture.id), &selected())
        .unwrap();
    assert!(
        preview.archive_errors.is_empty(),
        "{:?}",
        preview.archive_errors
    );
    assert_eq!(
        preview.archive_holding_folder,
        Some(chosen.join("Research"))
    );
    manager
        .add_mapping_with_archives(command, selected())
        .unwrap();
    manager
        .start_initialize(InitializeCommand {
            mapping_id: fixture.id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
    let done = manager.wait_until_idle(Duration::from_secs(15)).unwrap();
    assert_eq!(done.mappings[0].readiness, Readiness::Ready, "{done:?}");
    let original = chosen.join("Research/Finished");
    assert_eq!(done.archives[0].holding_path.as_ref(), Some(&original));
    assert_eq!(fs::read(original.join("0.txt")).unwrap(), b"finished");
    assert_eq!(
        fs::metadata(&chosen).unwrap().permissions().mode() & 0o777,
        0o700
    );

    fs::remove_dir_all(&chosen).unwrap();
    manager.refresh_archived_originals(&fixture.id).unwrap();
    let refreshed = manager.snapshot();
    assert!(refreshed.sequence > done.sequence);
    assert_eq!(refreshed.archives[0].state, ArchiveState::Complete);
    assert_eq!(refreshed.archives[0].holding_path, None);
    manager.run_now(fixture.id.clone()).unwrap();
    let after_sync = manager.wait_until_idle(Duration::from_secs(15)).unwrap();
    assert_ne!(
        after_sync.mappings[0].last_run_id,
        done.mappings[0].last_run_id
    );
    assert_eq!(after_sync.mappings[0].readiness, Readiness::Ready);
    manager
        .set_schedule_interval(fixture.id.clone(), 600)
        .unwrap();
    assert_eq!(manager.snapshot().mappings[0].schedule_interval_secs, 600);
    let new_recovery = fixture.local.with_file_name("new-recovery");
    manager
        .change_local_recovery_root(&fixture.id, &new_recovery)
        .unwrap();
    assert_eq!(
        manager.snapshot().mappings[0].local_recovery_root,
        new_recovery
    );
    manager.remove_mapping(fixture.id.clone()).unwrap();
    assert!(manager.snapshot().mappings.is_empty());
    assert!(fixture.local.join("Finished.zip").is_file());
    assert!(!chosen.exists());
    manager.shutdown().unwrap();
}

#[test]
fn archived_originals_folder_rejects_other_volumes_overlap_and_symlinks() {
    let fixture = Fixture::new();
    fixture.populate();
    let manager = fixture.manager("state");
    let mut command = fixture.command(&fixture.local, "one");
    command.extra_exclusions.insert("node_modules/**".into());
    let other = fixture.local.with_file_name("other-volume");
    fs::create_dir(&other).unwrap();
    let alias = fixture.local.with_file_name("alias");
    std::os::unix::fs::symlink(fixture.local.with_file_name("real-folder"), &alias).unwrap();
    let neighbor = fixture.local.with_file_name("neighbor");
    let neighbor_remote = fixture.local.with_file_name("neighbor-remote");
    fs::create_dir(&neighbor).unwrap();
    fs::create_dir(&neighbor_remote).unwrap();
    let mut neighbor_command = fixture.command(&neighbor, "neighbor");
    neighbor_command.id = MappingId::new("neighbor");
    neighbor_command.collection.display_path = "Data/Neighbor".into();
    neighbor_command.collection.folder_id = "neighbor-folder-id".into();
    neighbor_command.remote_endpoint = sync_manager::RemoteEndpoint::LocalDir(neighbor_remote);
    manager.save_draft_mapping(neighbor_command).unwrap();
    for (candidate, error) in [
        (
            other.join("originals"),
            "originals are moved there instantly, without copying",
        ),
        (fixture.local.join("originals"), "overlaps"),
        #[cfg(target_os = "macos")]
        (
            Path::new("/System/Volumes/Data")
                .join(fixture.local.strip_prefix("/").unwrap())
                .join("originals"),
            "overlaps",
        ),
        (fixture.local.parent().unwrap().to_owned(), "overlaps"),
        (neighbor.join("originals"), "overlaps"),
        (command.local_recovery_root.join("originals"), "overlaps"),
        (
            alias,
            "Choose an accessible folder for archived originals with no symbolic links in its path.",
        ),
    ] {
        command.archived_originals_root = Some(candidate.clone());
        let preview = manager
            .preflight_mapping_preview_with_archives(&command, None, &selected())
            .unwrap();
        assert!(
            preview
                .archive_errors
                .iter()
                .any(|cause| cause.contains(error)),
            "{candidate:?}: {:?}",
            preview.archive_errors
        );
        assert!(manager.save_draft_mapping(command.clone()).is_err());
    }
    assert_eq!(manager.snapshot().mappings.len(), 1);
    assert!(!other.join("originals").exists());

    let chosen = fixture.local.with_file_name("originals");
    fs::create_dir(&chosen).unwrap();
    command.archived_originals_root = Some(chosen.clone());
    let reviewed = manager
        .preflight_mapping_preview_with_archives(&command, None, &selected())
        .unwrap();
    assert!(
        reviewed.archive_errors.is_empty(),
        "{:?}",
        reviewed.archive_errors
    );
    fs::remove_dir(&chosen).unwrap();
    std::os::unix::fs::symlink(&neighbor, &chosen).unwrap();
    let actual = manager.prepare_first_sync_mapping(
        command,
        reviewed.checked_archives,
        &ProcessControl::default(),
        &mut sync_manager::WizardInventoryCache::default(),
    );
    assert!(actual.err().unwrap().cause().contains(
        "Choose an accessible folder for archived originals with no symbolic links in its path."
    ));
    assert!(fixture.local.join("Finished").is_dir());
    assert!(!fixture.local.join("Finished.zip").exists());
    manager.shutdown().unwrap();
}

#[test]
fn manual_archive_checks_exclusions_and_refuses_changes_after_review() {
    let fixture = Fixture::new();
    let folder = fixture.local.join("Active");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("notes.txt"), b"scratch draft").unwrap();
    let mut config = fixture.config("state");
    config.launcher = Arc::new(FakeBisyncLauncher::new());
    let manager = fixture.open(config);
    let mut command = fixture.command(&fixture.local, "one");
    let explicit = archive_choices("Active", ArchiveChoiceOrigin::UserChosen);

    command.extra_exclusions.insert("*.txt".into());
    let excluded = manager
        .preflight_mapping_preview_with_archives(&command, None, &explicit)
        .unwrap();
    assert!(
        excluded
            .archive_errors
            .iter()
            .any(|error| error.contains("no files to archive"))
    );
    command.extra_exclusions.clear();

    fs::write(fixture.local.join("Active.zip"), b"existing").unwrap();
    let collision = manager
        .preflight_mapping_preview_with_archives(&command, None, &explicit)
        .unwrap();
    assert!(!collision.archive_errors.is_empty());
    assert_eq!(
        fs::read(fixture.local.join("Active.zip")).unwrap(),
        b"existing"
    );
    fs::remove_file(fixture.local.join("Active.zip")).unwrap();

    manager
        .add_mapping_with_archives(command, explicit)
        .unwrap();
    // A rename changes the archive input even when file count, total size,
    // and latest modification time are identical.
    fs::rename(folder.join("notes.txt"), folder.join("draft.txt")).unwrap();
    let events = manager.subscribe_events(32);
    manager
        .start_initialize(InitializeCommand {
            mapping_id: fixture.id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
    manager.wait_until_idle(Duration::from_secs(15)).unwrap();
    assert!(events.try_iter().any(|event| matches!(
        event,
        ManagerEvent::PreflightFailed { cause, .. } if cause.contains("changed since it was reviewed")
    )));
    assert!(!fixture.local.join("Active.zip").exists());
    assert_eq!(
        fs::read(folder.join("draft.txt")).unwrap(),
        b"scratch draft"
    );
    manager.shutdown().unwrap();
}

#[test]
fn review_uses_included_inventory_and_refuses_an_existing_zip() {
    let fixture = Fixture::new();
    fixture.populate();
    let manager = fixture.manager("state");
    let mut command = fixture.command(&fixture.local, "one");
    command.extra_exclusions.insert("node_modules/**".into());
    let preview = manager
        .preflight_mapping_preview_with_archives(&command, None, &selected())
        .unwrap();
    let inventory = preview.local_inventory.unwrap();
    assert_eq!(inventory.archive_candidates[0].file_count, 100);
    assert!(
        preview.archive_errors.is_empty(),
        "{:?}",
        preview.archive_errors
    );
    let holding = preview.archive_holding_folder.unwrap();
    assert!(!holding.exists());

    fs::write(fixture.cloud.join("Finished.zip"), b"existing").unwrap();
    let preview = manager
        .preflight_mapping_preview_with_archives(&command, None, &selected())
        .unwrap();
    assert!(
        preview
            .archive_errors
            .iter()
            .any(|error| error.contains("Finished.zip"))
    );
    assert!(
        manager
            .add_mapping_with_archives(command, selected())
            .is_err()
    );
    assert_eq!(
        fs::read(fixture.cloud.join("Finished.zip")).unwrap(),
        b"existing"
    );
    assert!(fixture.local.join("Finished").is_dir());
    assert!(
        !fixture
            .local
            .join("Finished.zip.foldersync-partial")
            .exists()
    );
    assert!(!holding.exists());
}

#[test]
fn verified_zip_and_retained_originals_integrate_with_regular_two_way_sync() {
    if pinned_binary_path().is_none() {
        eprintln!("Skipping archive first sync: pinned rclone is absent");
        return;
    }
    let fixture = Fixture::new();
    fixture.populate();
    let mut command = fixture.command(&fixture.local, "one");
    command.extra_exclusions.insert("node_modules/**".into());
    let original = fixture.local.join("Finished/proj/.git/objects/fixture");
    let original_mtime = fs::metadata(&original).unwrap().modified().unwrap();
    let folder_date = UNIX_EPOCH + Duration::from_secs(1_605_000_000);
    fs::File::open(fixture.local.join("Finished"))
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(folder_date))
        .unwrap();

    // The reserved name remains outside both sync directions even when a
    // leftover partial is present alongside the successfully prepared ZIP.
    let stale_partial = fixture.local.join("abandoned.zip.foldersync-partial");
    fs::write(&stale_partial, b"local-only partial").unwrap();
    let ordinary = b"ordinary file";
    fs::write(fixture.local.join("ordinary.txt"), ordinary).unwrap();
    let first = fixture.manager("state-one");
    first
        .add_mapping_with_archives(command, selected())
        .unwrap();
    assert!(!fixture.local.join("Finished.zip").exists());
    let events = first.subscribe_events(256);
    first
        .start_initialize(InitializeCommand {
            mapping_id: fixture.id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
    let initialized = first.wait_until_idle(Duration::from_secs(60)).unwrap();
    assert_eq!(
        initialized.mappings[0].readiness,
        Readiness::Ready,
        "{initialized:?}"
    );
    let archive = &initialized.archives[0];
    assert_eq!(archive.state, ArchiveState::Complete);
    let holding = archive.holding_path.as_ref().unwrap();
    assert!(!holding.starts_with(&fixture.local));
    assert!(!fixture.local.join("Finished").exists());
    assert!(!fixture.cloud.join("Finished").exists());
    assert!(
        !fixture
            .cloud
            .join("Finished.zip.foldersync-partial")
            .exists()
    );
    let held_git = holding.join("proj/.git/objects/fixture");
    assert_eq!(fs::read(&held_git).unwrap(), b"git object");
    assert_eq!(
        fs::metadata(held_git).unwrap().modified().unwrap(),
        original_mtime
    );
    assert_eq!(
        fs::read(holding.join("node_modules/recent")).unwrap(),
        b"excluded"
    );
    for root in [&fixture.local, &fixture.cloud] {
        assert_eq!(
            fs::metadata(root.join("Finished.zip"))
                .unwrap()
                .modified()
                .unwrap(),
            folder_date
        );
    }
    let zip = fs::read(fixture.local.join("Finished.zip")).unwrap();
    assert_eq!(fs::read(fixture.cloud.join("Finished.zip")).unwrap(), zip);
    let expected = events.try_iter().find_map(|event| match event {
        ManagerEvent::RunProgress {
            expected_files,
            expected_bytes,
            ..
        } => expected_files.zip(expected_bytes),
        _ => None,
    });
    assert_eq!(expected, Some((2, (zip.len() + ordinary.len()) as u64)));
    assert!(
        !fixture
            .cloud
            .join("abandoned.zip.foldersync-partial")
            .exists()
    );
    assert_eq!(fs::read(&stale_partial).unwrap(), b"local-only partial");
    let mut entries = zip::ZipArchive::new(Cursor::new(&zip)).unwrap();
    assert_eq!(entries.len(), 100);
    assert!(entries.by_name("Finished/node_modules/recent").is_err());
    let mut git_bytes = Vec::new();
    entries
        .by_name("Finished/proj/.git/objects/fixture")
        .unwrap()
        .read_to_end(&mut git_bytes)
        .unwrap();
    assert_eq!(git_bytes, b"git object");

    let staging_rule = "*.zip.foldersync-partial";
    let reviewed = first
        .propose_filter_change(
            &fixture.id,
            BTreeSet::from(["node_modules/**".into(), staging_rule.into()]),
        )
        .unwrap();
    assert!(reviewed.added_exclusions().is_empty());
    assert!(reviewed.removed_exclusions().is_empty());

    let reviewed = first
        .propose_filter_change(
            &fixture.id,
            BTreeSet::from(["node_modules/**".into(), "build/**".into()]),
        )
        .unwrap();
    assert_eq!(reviewed.added_exclusions(), ["build/**"]);
    assert!(reviewed.removed_exclusions().is_empty());
    first.apply_filter_change(reviewed).unwrap();
    let narrowed = first.wait_until_idle(Duration::from_secs(60)).unwrap();
    let mapping = &narrowed.mappings[0];
    assert_eq!(mapping.readiness, Readiness::Ready, "{narrowed:?}");
    assert_ne!(
        mapping.active_generation_id, initialized.mappings[0].active_generation_id,
        "{narrowed:?}"
    );
    assert!(
        !mapping
            .exclusions
            .iter()
            .any(|pattern| pattern == staging_rule)
    );
    let generation = first
        .get_generation(mapping.active_generation_id.as_ref().unwrap())
        .unwrap()
        .unwrap();
    assert!(generation.config.effective_filters.contains(staging_rule));
    assert!(
        generation
            .config
            .effective_filters
            .contains("node_modules/**")
    );
    assert!(generation.config.effective_filters.contains("build/**"));
    assert_eq!(fs::read(stale_partial).unwrap(), b"local-only partial");
    assert!(
        !fixture
            .cloud
            .join("abandoned.zip.foldersync-partial")
            .exists()
    );
    assert_eq!(fs::read(fixture.cloud.join("Finished.zip")).unwrap(), zip);
    first.shutdown().unwrap();

    let mac_two = fixture.local.with_file_name("mac-two");
    fs::create_dir(&mac_two).unwrap();
    let second = fixture.manager("state-two");
    second
        .add_mapping(fixture.command(&mac_two, "two"))
        .unwrap();
    second
        .initialize(InitializeCommand {
            mapping_id: fixture.id.clone(),
            expected_direction: Some(InitPreference::Path2),
        })
        .unwrap();
    let initialized = second.wait_until_idle(Duration::from_secs(60)).unwrap();
    assert_eq!(initialized.mappings[0].readiness, Readiness::Ready);
    assert_eq!(fs::read(mac_two.join("Finished.zip")).unwrap(), zip);
    second.shutdown().unwrap();
}
