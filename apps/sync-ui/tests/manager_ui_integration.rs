//! Integration tests for the real `ManagerSource` wiring in `nsh-app-sync-ui`.
//!
//! All tests use isolated temp directories, injectable `RecordingSystemActions`
//! (zero real macOS system calls), and `RecordingFinderNotifier`.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, UNIX_EPOCH},
};

use nsh_app_sync_ui::{
    contract::{ReviewScenario, ScreenRoute, UiCommand, UiSnapshot, WizardStep},
    manager_source::{ManagerSource, ManagerSourceConfig, UiControlEvent},
    system_actions::{
        LaunchAtLoginOutcome, RecordedSystemAction, RecordingSystemActions, SystemActionOutcome,
        SystemActionRequest,
    },
};
use rclone_adapter::{ExitStatusInfo, OutputLine, StreamKind};
use sync_core::{Execution, Intent, MappingId, Readiness, RunOutcome};
use sync_manager::{
    ArchiveChoiceOrigin, ControlledShutdownOutcome, FakeBisyncLauncher, FakeLaunchScript,
    RealBisyncLauncher, RecordingFinderNotifier,
};

fn pinned_rclone_path() -> Option<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir.parent()?.parent()?;
    let candidate = repo_root.join(".tools/rclone/1.76.0/rclone");
    candidate.is_file().then_some(candidate)
}

fn wait_for_snapshot(
    mgr: &ManagerSource,
    timeout: Duration,
    mut pred: impl FnMut(&UiSnapshot) -> bool,
) -> UiSnapshot {
    // Polling helper: hosted CI runners are 2–3× slower than a developer Mac (engine
    // verification alone can take tens of seconds), so never wait less than 120 s.
    // Passing predicates still return immediately.
    let deadline = Instant::now() + timeout.max(Duration::from_secs(120));
    loop {
        let current = mgr.snapshot();
        if pred(&current) {
            return current;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            panic!(
                "timed out waiting for expected UiSnapshot; last snapshot: mappings={:?}, action_error={:?}, active_run={:?}, account pending={:?}, accounts={:?}",
                current
                    .mappings
                    .iter()
                    .map(|m| (&m.id, m.state))
                    .collect::<Vec<_>>(),
                current.action_error,
                current.active_run,
                current.account_operation_pending,
                current
                    .accounts
                    .iter()
                    .map(|account| (&account.id, &account.status))
                    .collect::<Vec<_>>(),
            );
        }
        std::thread::sleep(rem.min(Duration::from_millis(15)));
    }
}

fn drain_control_until(
    mgr: &ManagerSource,
    timeout: Duration,
    pred: impl Fn(&UiControlEvent) -> bool,
) -> Option<UiControlEvent> {
    mgr.ui_slot().wait_for_control_timeout(timeout, pred)
}

fn test_mgr_config(
    state_dir: PathBuf,
    finder_dir: PathBuf,
    launcher: Arc<dyn sync_manager::BisyncLauncher>,
    notifier: Arc<dyn sync_manager::FinderNotifier>,
) -> ManagerSourceConfig {
    ManagerSourceConfig {
        state_dir: Some(state_dir),
        finder_status_dir: Some(finder_dir),
        launcher: Some(launcher),
        account_service: None,
        manager_accounts: None,
        finder_notifier: Some(notifier),
        finder_heartbeat_interval: None,
        shutdown_timeout: Duration::from_secs(5),
        finder_poll_interval: None,
    }
}

fn setup_dirs(root: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
    let state_dir = root.join("state");
    let finder_dir = root.join("finder");
    let remote_parent = root.join("remote-parent");
    let remote_folder = remote_parent.join("Projects");
    let local_folder = root.join("local/Projects");
    let local_recovery = root.join("recovery/Projects");
    fs::create_dir_all(&remote_folder).unwrap();
    fs::create_dir_all(&local_folder).unwrap();
    fs::create_dir_all(&local_recovery).unwrap();
    (
        state_dir,
        finder_dir,
        remote_parent,
        remote_folder,
        local_folder,
        local_recovery,
    )
}

fn configure_fixture_wizard(
    mgr: &ManagerSource,
    remote_parent: &Path,
    remote_folder: &Path,
    local_folder: &Path,
    local_recovery: &Path,
) {
    mgr.dispatch(UiCommand::AddLocalFixtureAccount {
        id: "fixture".to_owned(),
        display_name: "Local Fixture".to_owned(),
        parent_dir: remote_parent.to_string_lossy().into_owned(),
    });
    mgr.dispatch(UiCommand::WizardSelectAccount(sync_core::AccountId::new(
        "fixture",
    )));
    mgr.dispatch(UiCommand::WizardSetRemotePath(
        remote_folder.to_string_lossy().into_owned(),
    ));
    mgr.dispatch(UiCommand::WizardSetLocalPath(
        local_folder.to_string_lossy().into_owned(),
    ));
    mgr.dispatch(UiCommand::WizardSetLocalRecoveryPath(
        local_recovery.to_string_lossy().into_owned(),
    ));
    wait_for_snapshot(mgr, Duration::from_secs(5), |s| {
        s.wizard.local_path == local_folder.to_string_lossy()
            && s.wizard.local_recovery_path == local_recovery.to_string_lossy()
            && !s.wizard.location_check_pending
    });
}

fn drive_wizard_init(
    mgr: &ManagerSource,
    remote_parent: &Path,
    remote_folder: &Path,
    local_folder: &Path,
    local_recovery: &Path,
) {
    configure_fixture_wizard(
        mgr,
        remote_parent,
        remote_folder,
        local_folder,
        local_recovery,
    );
    mgr.dispatch(UiCommand::WizardSetNoOtherSyncConfirmed(true));
    mgr.dispatch(UiCommand::WizardStartFirstSync);
}

#[test]
fn manager_source_adopts_two_populated_folders_after_review() {
    let Some(rclone_bin) = pinned_rclone_path() else {
        eprintln!("skipping adoption UI integration: pinned rclone is unavailable");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let (state, finder, parent, drive, mac, recovery) = setup_dirs(root.path());
    fs::write(mac.join("notes.txt"), b"mac notes").unwrap();
    fs::write(drive.join("notes.txt"), b"drive notes").unwrap();
    let source = ManagerSource::spawn_for_app(test_mgr_config(
        state,
        finder,
        Arc::new(RealBisyncLauncher::new(Some(rclone_bin))),
        Arc::new(RecordingFinderNotifier::new()),
    ));
    configure_fixture_wizard(&source, &parent, &drive, &mac, &recovery);
    source.dispatch(UiCommand::WizardSetStep(WizardStep::Review));
    let reviewed = wait_for_snapshot(&source, Duration::from_secs(30), |snapshot| {
        snapshot.wizard.adoption_review.is_some() || snapshot.action_error.is_some()
    });
    let comparison = reviewed
        .wizard
        .adoption_review
        .expect("the real wizard compared the folders");
    assert_eq!(comparison.differences().len(), 1);
    assert_eq!(comparison.differences()[0].path, "notes.txt");
    source.dispatch(UiCommand::WizardSetAdoptionChoice(
        "notes.txt".into(),
        sync_manager::AdoptionChoice::UseMac,
    ));
    source.dispatch(UiCommand::WizardSetNoOtherSyncConfirmed(true));
    source.dispatch(UiCommand::WizardStartFirstSync);
    let ready = wait_for_snapshot(&source, Duration::from_secs(30), |snapshot| {
        snapshot.wizard.first_sync_completed || snapshot.action_error.is_some()
    });
    assert!(
        ready.wizard.first_sync_completed,
        "{:?}",
        ready.action_error
    );
    assert_eq!(fs::read(drive.join("notes.txt")).unwrap(), b"mac notes");
    source.shutdown();
}

#[test]
fn manager_source_requires_post_baseline_verification_to_complete_adoption() {
    let Some(rclone) = pinned_rclone_path() else {
        eprintln!("skipping adoption UI integration: pinned rclone is unavailable");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let (state, finder, parent, drive, mac, recovery) = setup_dirs(root.path());
    fs::write(mac.join("notes.txt"), b"original").unwrap();
    fs::write(drive.join("notes.txt"), b"original").unwrap();
    let launcher = Arc::new(FakeBisyncLauncher::new());
    let changed_file = drive.join("notes.txt");
    launcher.push_script(FakeLaunchScript {
        lines: vec![OutputLine {
            stream: StreamKind::Stderr,
            text: r#"{"level":"info","msg":"stats","stats":{"bytes":0,"transfers":0}}"#.into(),
            truncated: false,
        }],
        on_wait: Some(Arc::new(move || {
            let time = fs::metadata(&changed_file).unwrap().modified().unwrap();
            fs::write(&changed_file, b"modified").unwrap();
            fs::File::open(&changed_file)
                .unwrap()
                .set_modified(time)
                .unwrap();
        })),
        ..FakeLaunchScript::default()
    });
    let source = ManagerSource::spawn_for_app(test_mgr_config(
        state.clone(),
        finder.clone(),
        launcher.clone(),
        Arc::new(RecordingFinderNotifier::new()),
    ));
    configure_fixture_wizard(&source, &parent, &drive, &mac, &recovery);
    source.dispatch(UiCommand::WizardSetStep(WizardStep::Review));
    let review = wait_for_snapshot(&source, Duration::from_secs(30), |snapshot| {
        snapshot.wizard.adoption_review.is_some() || snapshot.action_error.is_some()
    });
    assert!(
        review.wizard.adoption_review.is_some(),
        "{:?}",
        review.action_error
    );
    source.dispatch(UiCommand::WizardSetNoOtherSyncConfirmed(true));
    source.dispatch(UiCommand::WizardStartFirstSync);
    let failed = wait_for_snapshot(&source, Duration::from_secs(30), |snapshot| {
        snapshot.wizard.first_sync_error.is_some() && snapshot.wizard.adoption_pending
    });
    assert!(
        failed
            .wizard
            .first_sync_error
            .as_deref()
            .unwrap()
            .contains("changed before they could be verified")
    );
    assert_eq!(launcher.launched_plans().len(), 1);
    assert!(!failed.mappings[0].scheduling_enabled);
    assert!(
        !failed.wizard.first_sync_completed,
        "An engine success must not finish a failed adoption"
    );
    assert!(failed.mappings[0].adoption_pending);
    let id = failed.mappings[0].id.clone();
    source.shutdown();
    drop(source);

    fs::write(drive.join("notes.txt"), b"original").unwrap();
    let source = ManagerSource::spawn_for_app(test_mgr_config(
        state,
        finder,
        Arc::new(RealBisyncLauncher::new(Some(rclone))),
        Arc::new(RecordingFinderNotifier::new()),
    ));
    let reopened = wait_for_snapshot(&source, Duration::from_secs(30), |snapshot| {
        snapshot.mapping(&id).is_some() || snapshot.action_error.is_some()
    });
    let mapping = reopened
        .mapping(&id)
        .expect("the saved mapping survived reopening");
    assert!(mapping.adoption_pending);
    assert!(!mapping.scheduling_enabled);
    source.dispatch(UiCommand::ResumeFirstSync(id.clone()));
    let resumed = wait_for_snapshot(&source, Duration::from_secs(30), |snapshot| {
        snapshot.wizard.first_sync_completed || snapshot.action_error.is_some()
    });
    assert!(
        resumed.wizard.first_sync_completed,
        "{:?}",
        resumed.action_error
    );
    assert!(resumed.mapping(&id).unwrap().scheduling_enabled);
    assert!(!resumed.mapping(&id).unwrap().adoption_pending);
    source.shutdown();
}

#[test]
fn suggested_exclusions_stay_removed_when_reopening_a_saved_mapping() {
    let tmp = tempfile::tempdir().unwrap();
    let (state_dir, finder_dir, remote_parent, remote_folder, local_folder, local_recovery) =
        setup_dirs(tmp.path());
    for (folder, payload) in [("build", b"output"), ("Pods", b"vendor")] {
        let dir = remote_folder.join("nested").join(folder);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("file"), payload).unwrap();
    }
    let launcher = Arc::new(FakeBisyncLauncher::new());
    launcher.push_script(FakeLaunchScript::default());
    let mgr = ManagerSource::spawn_for_app(test_mgr_config(
        state_dir,
        finder_dir,
        launcher,
        Arc::new(RecordingFinderNotifier::new()),
    ));
    configure_fixture_wizard(
        &mgr,
        &remote_parent,
        &remote_folder,
        &local_folder,
        &local_recovery,
    );
    let new = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| s.wizard.recovery_valid());
    assert_eq!(
        new.wizard.extra_exclusions(),
        ["Pods/**".to_owned(), "build/**".to_owned()].into()
    );

    mgr.dispatch(UiCommand::WizardRemovePattern("build/**".to_owned()));
    mgr.dispatch(UiCommand::WizardAddPattern("*.bak".to_owned()));
    mgr.dispatch(UiCommand::WizardSaveDraft);
    let saved = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| s.mappings.len() == 1);
    let saved_mapping = &saved.mappings[0];
    assert_eq!(saved_mapping.custom_exclusions, ["*.bak", "Pods/**"]);
    let id = saved_mapping.id.clone();

    for (command, step) in [
        (UiCommand::ResumeDraft(id.clone()), WizardStep::Location),
        (UiCommand::FinishSetup(id.clone()), WizardStep::Review),
    ] {
        mgr.dispatch(command);
        let reopened = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
            s.wizard.step == step && !s.wizard.location_check_pending
        });
        assert_eq!(
            reopened.wizard.custom_patterns, saved_mapping.custom_exclusions,
            "{step:?}"
        );
        assert_eq!(reopened.wizard.cloud_file_count, Some(1), "{step:?}");
        assert_eq!(reopened.wizard.cloud_total_bytes, Some(6), "{step:?}");
    }

    mgr.dispatch(UiCommand::WizardSetStep(WizardStep::Subfolders));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.step == WizardStep::Subfolders && !s.wizard.location_check_pending
    });
    for excluded in [true, false] {
        mgr.dispatch(UiCommand::WizardSetSuggestion {
            pattern: "build/**".into(),
            excluded,
        });
        let checked = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
            !s.wizard.location_check_pending
                && s.wizard.extra_exclusions().contains("build/**") == excluded
        });
        assert_eq!(
            checked.wizard.cloud_file_count,
            Some(usize::from(!excluded))
        );
    }

    mgr.dispatch(UiCommand::WizardSetNoOtherSyncConfirmed(true));
    mgr.dispatch(UiCommand::WizardStartFirstSync);
    let ready = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.mapping(&id)
            .is_some_and(|mapping| mapping.state.readiness() == Readiness::Ready)
    });
    assert_eq!(
        ready.mapping(&id).unwrap().custom_exclusions,
        saved_mapping.custom_exclusions
    );
    mgr.dispatch(UiCommand::ChangeSubfolders(id));
    let changing = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.changing_subfolders
    });
    assert_eq!(
        changing.wizard.custom_patterns,
        saved_mapping.custom_exclusions
    );
    mgr.shutdown();
}

#[test]
fn suggested_exclusions_reset_dismissals_when_choosing_another_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let (state_dir, finder_dir, remote_parent, remote_folder, local_folder, local_recovery) =
        setup_dirs(tmp.path());
    let other_folder = remote_parent.join("Other");
    for folder in [&remote_folder, &other_folder] {
        let build = folder.join("source/build");
        fs::create_dir_all(&build).unwrap();
        fs::write(build.join("cache"), b"generated").unwrap();
    }
    let mgr = ManagerSource::spawn_for_app(test_mgr_config(
        state_dir,
        finder_dir,
        Arc::new(FakeBisyncLauncher::new()),
        Arc::new(RecordingFinderNotifier::new()),
    ));
    configure_fixture_wizard(
        &mgr,
        &remote_parent,
        &remote_folder,
        &local_folder,
        &local_recovery,
    );
    let new = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| s.wizard.recovery_valid());
    assert_eq!(new.wizard.custom_patterns, ["build/**"]);
    mgr.dispatch(UiCommand::WizardRemovePattern("build/**".to_owned()));
    mgr.dispatch(UiCommand::WizardAddPattern("*.bak".to_owned()));
    mgr.dispatch(UiCommand::WizardSetRemotePath(
        remote_folder.to_string_lossy().into_owned(),
    ));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.custom_patterns == ["*.bak"] && !s.wizard.location_check_pending
    });
    mgr.dispatch(UiCommand::WizardSetStep(WizardStep::Folder));
    let same = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.step == WizardStep::Folder
            && s.cloud_catalog.iter().any(|folder| folder.name == "Other")
    });
    assert_eq!(same.wizard.custom_patterns, ["*.bak"]);
    assert_eq!(same.wizard.cloud_total_bytes, Some(9));

    mgr.dispatch(UiCommand::WizardSelectFolder("Other".to_owned()));
    mgr.dispatch(UiCommand::WizardSetStep(WizardStep::Location));
    let other = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.selected_folder == "Other"
            && s.wizard.step == WizardStep::Location
            && !s.wizard.location_check_pending
    });
    assert_eq!(other.wizard.custom_patterns, ["*.bak", "build/**"]);
    assert_eq!(other.wizard.cloud_total_bytes, Some(0));
    mgr.shutdown();
}

#[test]
fn new_mapping_applies_only_observed_suggestions_before_review_and_first_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let (state_dir, finder_dir, remote_parent, remote_folder, local_folder, local_recovery) =
        setup_dirs(tmp.path());
    for (relative, len) in [
        ("a/build/x.o", 100),
        ("a/build/nested/build/another.o", 25),
        ("b/Pods/dependency.a", 40),
        ("c/.venv/pyvenv.cfg", 20),
        ("notes/build", 3),
        ("keep.txt", 10),
    ] {
        let path = remote_folder.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![0; len]).unwrap();
    }
    let launcher = Arc::new(FakeBisyncLauncher::new());
    launcher.push_script(FakeLaunchScript {
        lines: vec![OutputLine {
            stream: StreamKind::Stderr,
            text: r#"{"level":"info","msg":"stats","stats":{"bytes":3,"totalBytes":4000,"transfers":1,"totalTransfers":600}}"#.to_owned(),
            truncated: false,
        }],
        wait_for_stop: true,
        exit_status_on_stop: Some(ExitStatusInfo { code: Some(130), signal: None }),
        ..Default::default()
    });
    let mgr = ManagerSource::spawn_for_app(test_mgr_config(
        state_dir,
        finder_dir,
        launcher,
        Arc::new(RecordingFinderNotifier::new()),
    ));
    drive_wizard_init(
        &mgr,
        &remote_parent,
        &remote_folder,
        &local_folder,
        &local_recovery,
    );
    let snap = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.active_run
            .as_ref()
            .and_then(|run| run.transfer_progress())
            .is_some()
    });
    let progress = snap
        .active_run
        .as_ref()
        .unwrap()
        .transfer_progress()
        .unwrap();
    assert_eq!(progress.percent(), Some(23));
    assert_eq!(progress.expected_files, Some(2));
    assert_eq!(progress.expected_bytes, Some(13));
    assert_eq!(snap.wizard.cloud_file_count, Some(2));
    assert_eq!(snap.wizard.cloud_total_bytes, Some(13));
    assert_eq!(
        snap.mappings[0].custom_exclusions,
        [".venv/**", "Pods/**", "build/**"]
    );
    mgr.dispatch(UiCommand::WizardStopFirstSync);
    let stopped = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.active_run.is_none() && s.mappings[0].last_run.is_some()
    });
    let mapping = &stopped.mappings[0];
    let status = mapping.presented_status(None, stopped.scheduling_paused);
    assert_eq!(status.pill_label.as_deref(), Some("Stopped"));
    assert!(
        status
            .status_line
            .starts_with("Stopped — will continue at ")
    );
    assert!(!status.sync_now_enabled);
    assert!(!mapping.needs_attention());
    assert_eq!(stopped.tray_status_line(), "Scheduling on");
    mgr.shutdown();
}

#[test]
fn automatic_build_exclusion_updates_archive_eligibility() {
    let tmp = tempfile::tempdir().unwrap();
    let (state_dir, finder_dir, remote_parent, remote_folder, local_folder, local_recovery) =
        setup_dirs(tmp.path());
    let finished = local_folder.join("Finished");
    fs::create_dir_all(finished.join("project/build")).unwrap();
    let old = fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000));
    for name in (0..99)
        .map(|i| format!("{i}.txt"))
        .chain(["project/build/old.o".to_owned()])
    {
        let path = finished.join(name);
        fs::write(&path, b"old").unwrap();
        fs::File::open(path).unwrap().set_times(old).unwrap();
    }
    let mgr = ManagerSource::spawn_for_app(test_mgr_config(
        state_dir,
        finder_dir,
        Arc::new(FakeBisyncLauncher::new()),
        Arc::new(RecordingFinderNotifier::new()),
    ));
    configure_fixture_wizard(
        &mgr,
        &remote_parent,
        &remote_folder,
        &local_folder,
        &local_recovery,
    );
    let snap = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.local_file_count.is_some()
    });
    assert_eq!(snap.wizard.custom_patterns, ["build/**"]);
    assert_eq!(snap.wizard.local_file_count, Some(99));
    let [candidate] = snap.wizard.archive_candidates.as_slice() else {
        panic!("expected one archive candidate");
    };
    assert_eq!(candidate.file_count, 99);
    assert!(!candidate.suggested);

    mgr.dispatch(UiCommand::WizardRemovePattern("build/**".to_owned()));
    let snap = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.custom_patterns.is_empty() && !s.wizard.location_check_pending
    });
    let [suggestion] = snap.wizard.archive_candidates.as_slice() else {
        panic!("expected one archive suggestion");
    };
    assert_eq!(suggestion.name, "Finished");
    assert_eq!(suggestion.file_count, 100);
    assert!(suggestion.suggested);
    mgr.shutdown();
}

#[test]
fn device_preferences_drive_new_recovery_suggestions_and_preserve_overrides() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let (state, finder, remote_parent, remote, local, recovery_override) = setup_dirs(&root);
    let mgr = ManagerSource::spawn_for_app(test_mgr_config(
        state,
        finder,
        Arc::new(FakeBisyncLauncher::new()),
        Arc::new(RecordingFinderNotifier::new()),
    ));
    let timeout = Duration::from_secs(5);
    configure_fixture_wizard(&mgr, &remote_parent, &remote, &local, &recovery_override);
    mgr.dispatch(UiCommand::WizardSaveDraft);
    let saved = wait_for_snapshot(&mgr, timeout, |s| s.mappings.len() == 1);
    let saved_id = saved.mappings[0].id.clone();
    mgr.dispatch(UiCommand::SetBandwidthLimit(Some(80)));
    wait_for_snapshot(&mgr, timeout, |s| {
        s.preferences.bandwidth_limit_mib_s == Some(80)
    });
    mgr.dispatch(UiCommand::SetBandwidthLimit(Some(0)));
    let rejected = wait_for_snapshot(&mgr, timeout, |s| s.action_error.is_some());
    assert_eq!(rejected.preferences.bandwidth_limit_mib_s, Some(80));
    assert!(rejected.action_error.unwrap().contains("1 to 1000 MiB/s"));
    mgr.dispatch(UiCommand::SetBandwidthLimit(None));
    wait_for_snapshot(&mgr, timeout, |s| {
        s.preferences.bandwidth_limit_mib_s.is_none()
    });

    let backup = root.join("Backup");
    fs::create_dir(&backup).unwrap();
    mgr.dispatch(UiCommand::SetDefaultRecoveryFolder(Some(backup.clone())));
    wait_for_snapshot(&mgr, timeout, |s| {
        s.preferences.default_recovery_folder.as_ref() == Some(&backup)
    });
    mgr.dispatch(UiCommand::ResumeDraft(saved_id));
    let resumed = wait_for_snapshot(&mgr, timeout, |s| {
        s.wizard.local_recovery_path == recovery_override.to_str().unwrap()
    });
    assert_eq!(
        resumed.mappings[0].local_recovery_path,
        resumed.wizard.local_recovery_path
    );

    let local = root.join("new-local/Chairs");
    fs::create_dir_all(&local).unwrap();
    let choose_local = || mgr.dispatch(UiCommand::WizardSetLocalPath(local.display().to_string()));
    mgr.dispatch(UiCommand::WizardReset);
    choose_local();
    let expected = backup.join("Chairs");
    wait_for_snapshot(&mgr, timeout, |s| {
        s.wizard.local_recovery_path == expected.to_str().unwrap()
    });
    mgr.dispatch(UiCommand::WizardCheckAgain);
    let checked = wait_for_snapshot(&mgr, timeout, |s| {
        !s.wizard.location_check_pending && s.wizard.local_recovery_volume.is_some()
    });
    assert_eq!(
        checked.wizard.volume_identity.as_ref(),
        checked
            .wizard
            .local_recovery_volume
            .as_ref()
            .map(|volume| &volume.identity)
    );
    assert!(checked.wizard.recovery_checks.iter().all(|check| check.ok));

    let override_path = root.join("Custom").display().to_string();
    mgr.dispatch(UiCommand::WizardSetLocalRecoveryPath(override_path.clone()));
    let other_local = root.join("new-local/Tables");
    fs::create_dir(&other_local).unwrap();
    mgr.dispatch(UiCommand::WizardSetLocalPath(
        other_local.display().to_string(),
    ));
    let edited = wait_for_snapshot(&mgr, timeout, |s| {
        s.wizard.local_path == other_local.to_str().unwrap()
    });
    assert_eq!(edited.wizard.local_recovery_path, override_path);

    mgr.dispatch(UiCommand::WizardReset);
    choose_local();
    wait_for_snapshot(&mgr, timeout, |s| {
        s.wizard.local_recovery_path == expected.to_str().unwrap()
            && !s.wizard.location_check_pending
            && s.wizard.local_recovery_volume.is_some()
    });
    mgr.dispatch(UiCommand::WizardSetNoOtherSyncConfirmed(true));
    wait_for_snapshot(&mgr, timeout, |s| s.wizard.no_other_sync_confirmed);
    fs::rename(&backup, root.join("Disconnected")).unwrap();
    mgr.dispatch(UiCommand::WizardCheckAgain);
    let fallback = local.parent().unwrap().join("FolderSyncRecovery/Chairs");
    let snap = wait_for_snapshot(&mgr, timeout, |s| {
        !s.wizard.no_other_sync_confirmed
            && !s.wizard.location_check_pending
            && s.wizard.local_recovery_volume.is_some()
    });
    assert_eq!(snap.wizard.local_recovery_path, fallback.to_str().unwrap());
    assert!(
        snap.wizard
            .local_recovery_default_notice
            .unwrap()
            .contains("is unavailable")
    );
    assert!(snap.wizard.recovery_checks.iter().all(|check| check.ok));

    mgr.dispatch(UiCommand::SetDefaultRecoveryFolder(None));
    mgr.dispatch(UiCommand::WizardReset);
    choose_local();
    let snap = wait_for_snapshot(&mgr, timeout, |s| {
        s.preferences.default_recovery_folder.is_none()
            && s.wizard.local_recovery_path == fallback.to_str().unwrap()
            && s.wizard.local_recovery_default_notice.is_none()
    });
    assert_eq!(
        snap.mappings[0].local_recovery_path,
        recovery_override.to_str().unwrap()
    );
    mgr.shutdown();
}

#[test]
fn archive_opt_in_and_decline_survive_back_and_reopening_a_saved_draft() {
    let tmp = tempfile::tempdir().unwrap();
    let original_root = fs::canonicalize(tmp.path()).unwrap().join("originals");
    let (state_dir, finder_dir, remote_parent, remote_folder, local_folder, local_recovery) =
        setup_dirs(tmp.path());
    let active = local_folder.join("Active");
    fs::create_dir(&active).unwrap();
    fs::write(active.join("notes.txt"), b"recent").unwrap();
    let finished = local_folder.join("Finished");
    fs::create_dir(&finished).unwrap();
    let old = fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000));
    for index in 0..100 {
        let file = fs::File::create(finished.join(format!("{index}.txt"))).unwrap();
        file.set_times(old).unwrap();
    }
    let open = || {
        ManagerSource::spawn_for_app(test_mgr_config(
            state_dir.clone(),
            finder_dir.clone(),
            Arc::new(FakeBisyncLauncher::new()),
            Arc::new(RecordingFinderNotifier::new()),
        ))
    };
    let mgr = open();
    configure_fixture_wizard(
        &mgr,
        &remote_parent,
        &remote_folder,
        &local_folder,
        &local_recovery,
    );
    let set_step = |mgr: &ManagerSource, step| {
        mgr.dispatch(UiCommand::WizardSetStep(step));
        wait_for_snapshot(mgr, Duration::from_secs(5), |s| {
            s.wizard.step == step && !s.wizard.location_check_pending
        })
    };
    set_step(&mgr, WizardStep::Subfolders);
    mgr.dispatch(UiCommand::WizardToggleArchive("Active".into()));
    mgr.dispatch(UiCommand::WizardToggleArchive("Finished".into()));
    mgr.dispatch(UiCommand::WizardSetArchivedOriginalsRoot(
        original_root.to_string_lossy().into_owned(),
    ));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        !s.wizard.location_check_pending
            && s.wizard.archive_holding_folder.as_deref() == Some(&original_root.join("Projects"))
    });
    set_step(&mgr, WizardStep::Location);
    let after_back = set_step(&mgr, WizardStep::Subfolders);
    let check_choices = |snapshot: &UiSnapshot| {
        assert_eq!(
            snapshot.wizard.archived_originals_root.as_ref(),
            Some(&original_root)
        );
        assert_eq!(
            snapshot.wizard.archive_choices["Active"].origin,
            ArchiveChoiceOrigin::UserChosen
        );
        assert_eq!(
            snapshot.wizard.archive_choices["Finished"].origin,
            ArchiveChoiceOrigin::Declined
        );
    };
    check_choices(&after_back);
    mgr.dispatch(UiCommand::WizardSaveDraft);
    assert!(
        drain_control_until(&mgr, Duration::from_secs(5), |event| {
            matches!(event, UiControlEvent::Navigate(ScreenRoute::Overview))
        })
        .is_some()
    );
    let saved = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| s.mappings.len() == 1);
    assert_eq!(
        saved.mappings[0].archived_originals_root.as_ref(),
        Some(&original_root)
    );
    let id = saved.mappings[0].id.clone();
    mgr.shutdown();

    let mgr = open();
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| s.mappings.len() == 1);
    mgr.dispatch(UiCommand::ResumeDraft(id));
    let resumed = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.step == WizardStep::Location && !s.wizard.location_check_pending
    });
    check_choices(&resumed);
    assert!(resumed.archives.is_empty());
    mgr.shutdown();
}

#[test]
fn unticking_all_archives_allows_saving_and_starting_after_an_invalid_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let (state_dir, finder_dir, remote_parent, remote_folder, local_folder, local_recovery) =
        setup_dirs(tmp.path());
    let active = local_folder.join("Active");
    fs::create_dir(&active).unwrap();
    fs::write(active.join("notes.txt"), b"recent").unwrap();
    let launcher = Arc::new(FakeBisyncLauncher::new());
    launcher.push_script(FakeLaunchScript::default());
    let mgr = ManagerSource::spawn_for_app(test_mgr_config(
        state_dir,
        finder_dir,
        launcher,
        Arc::new(RecordingFinderNotifier::new()),
    ));
    configure_fixture_wizard(
        &mgr,
        &remote_parent,
        &remote_folder,
        &local_folder,
        &local_recovery,
    );
    mgr.dispatch(UiCommand::WizardSetStep(WizardStep::Subfolders));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.step == WizardStep::Subfolders && !s.wizard.location_check_pending
    });
    mgr.dispatch(UiCommand::WizardToggleArchive("Active".into()));
    let invalid = fs::canonicalize(&local_folder).unwrap().join("originals");
    mgr.dispatch(UiCommand::WizardSetArchivedOriginalsRoot(
        invalid.to_string_lossy().into_owned(),
    ));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard
            .archive_errors
            .iter()
            .any(|error| error.contains("overlaps"))
    });
    mgr.dispatch(UiCommand::WizardSetAllArchives(
        nsh_app_sync_ui::contract::ArchiveBulkAction::UntickAll,
    ));
    mgr.dispatch(UiCommand::WizardSaveDraft);
    let save_completed = drain_control_until(&mgr, Duration::from_secs(5), |event| {
        matches!(event, UiControlEvent::Navigate(ScreenRoute::Overview))
    });
    let saved = mgr.snapshot();
    assert!(save_completed.is_some(), "{:?}", saved.action_error);
    let id = saved.mappings[0].id.clone();
    assert!(saved.mappings[0].archived_originals_root.is_none());
    mgr.dispatch(UiCommand::ResumeDraft(id.clone()));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.editing_mapping_id.as_ref() == Some(&id)
            && s.wizard.step == WizardStep::Location
            && !s.wizard.location_check_pending
    });
    mgr.dispatch(UiCommand::WizardSetStep(WizardStep::Review));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.step == WizardStep::Review && !s.wizard.location_check_pending
    });
    mgr.dispatch(UiCommand::WizardSetNoOtherSyncConfirmed(true));
    mgr.dispatch(UiCommand::WizardStartFirstSync);
    let ready = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.first_sync_error.is_some()
            || s.mapping(&id)
                .is_some_and(|m| m.state.readiness() == Readiness::Ready)
    });
    assert!(
        ready.wizard.first_sync_error.is_none(),
        "{:?}",
        ready.wizard.first_sync_error
    );
    assert!(
        ready
            .mapping(&id)
            .unwrap()
            .archived_originals_root
            .is_none()
    );
    assert!(active.join("notes.txt").is_file());
    assert!(!invalid.exists());
    mgr.shutdown();
}

#[test]
fn manager_source_add_init_sync_now_real_pinned_rclone() {
    let Some(rclone_bin) = pinned_rclone_path() else {
        eprintln!(
            "skipping real pinned rclone UI integration test: pinned rclone binary not found"
        );
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let (state_dir, finder_dir, remote_parent, remote_folder, local_folder, local_recovery) =
        setup_dirs(tmp.path());
    fs::write(remote_folder.join("hello.txt"), "from cloud fixture\n").unwrap();

    let sys = Arc::new(RecordingSystemActions::new());
    let notifier = Arc::new(RecordingFinderNotifier::new());
    let mgr = ManagerSource::spawn(
        test_mgr_config(
            state_dir,
            finder_dir.clone(),
            Arc::new(RealBisyncLauncher::new(Some(rclone_bin))),
            notifier.clone(),
        ),
        sys.clone(),
    );

    let init_snap = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| !s.is_demo_mode);
    assert!(init_snap.mappings.is_empty());

    drive_wizard_init(
        &mgr,
        &remote_parent,
        &remote_folder,
        &local_folder,
        &local_recovery,
    );

    // Wait for real rclone initialization to finish and mapping to become Ready + Idle.
    let ready_snap = wait_for_snapshot(&mgr, Duration::from_secs(30), |s| {
        s.mappings.iter().any(|m| {
            m.state.readiness() == Readiness::Ready && m.state.execution == Execution::Idle
        })
    });
    assert!(ready_snap.wizard.first_sync_completed);
    assert_eq!(
        fs::read_to_string(local_folder.join("hello.txt")).unwrap(),
        "from cloud fixture\n"
    );

    // Create a local file and run Sync now through the UI command.
    let mid = ready_snap.mappings[0].id.clone();
    fs::write(local_folder.join("added-locally.txt"), "local change\n").unwrap();
    let prev_runs = ready_snap.mappings[0].recent_runs.len();
    mgr.dispatch(UiCommand::SyncNow(mid.clone()));

    let synced_snap = wait_for_snapshot(&mgr, Duration::from_secs(30), |s| {
        s.mapping(&mid).is_some_and(|m| {
            m.state.execution == Execution::Idle && m.recent_runs.len() > prev_runs
        })
    });
    assert_eq!(
        fs::read_to_string(remote_folder.join("added-locally.txt")).unwrap(),
        "local change\n"
    );
    assert_eq!(
        synced_snap.mapping(&mid).unwrap().last_run.unwrap().outcome,
        RunOutcome::Success
    );
    let name = synced_snap.mapping(&mid).unwrap().display_name.clone();
    assert_ne!(name, mid.as_str());
    let finished = format!("Sync finished for {name} · 1 file transferred.");
    let activity = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.recent_events
            .iter()
            .any(|event| event.message == finished)
    });
    for expected in [
        format!("Added mapping {name}."),
        format!("First sync started for {name}: copying from Google Drive to this Mac."),
        format!("Sync started for {name}."),
    ] {
        assert!(
            activity
                .recent_events
                .iter()
                .any(|event| event.message == expected),
            "missing activity message {expected}"
        );
    }
    assert!(
        activity
            .recent_events
            .iter()
            .all(|event| !event.message.contains(mid.as_str()) && !event.message.contains('`'))
    );
    assert!(
        !notifier.posted_notifications().is_empty(),
        "Finder Darwin notifier must fire after status.json writes"
    );
    assert!(
        sys.recorded().is_empty(),
        "no real OS system actions should have been invoked"
    );
    mgr.shutdown();
}

#[test]
fn pause_survives_restart_and_conflict_ack_preserves_outcome() {
    let tmp = tempfile::tempdir().unwrap();
    let (state_dir, finder_dir, remote_parent, remote_folder, local_folder, local_recovery) =
        setup_dirs(tmp.path());
    fs::write(remote_folder.join("doc.txt"), "v1\n").unwrap();

    let launcher = Arc::new(FakeBisyncLauncher::new());
    launcher.push_script(FakeLaunchScript::default());
    launcher.push_script(FakeLaunchScript {
        lines: vec![OutputLine {
            stream: StreamKind::Stderr,
            text: r#"{"level":"notice","msg":"- Path1    Renaming Path1 copy - /tmp/p1/doc.txt.conflict1","source":"bisync/resolve.go:318"}"#.to_owned(),
            truncated: false,
        }],
        ..Default::default()
    });

    let sys = Arc::new(RecordingSystemActions::new());
    let mid: MappingId;
    {
        let mgr = ManagerSource::spawn(
            test_mgr_config(
                state_dir.clone(),
                finder_dir.clone(),
                launcher.clone(),
                Arc::new(RecordingFinderNotifier::new()),
            ),
            sys.clone(),
        );
        wait_for_snapshot(&mgr, Duration::from_secs(5), |s| !s.is_demo_mode);

        drive_wizard_init(
            &mgr,
            &remote_parent,
            &remote_folder,
            &local_folder,
            &local_recovery,
        );

        let ready = wait_for_snapshot(&mgr, Duration::from_secs(10), |s| {
            s.mappings.iter().any(|m| {
                m.state.readiness() == Readiness::Ready && m.state.execution == Execution::Idle
            })
        });
        mid = ready.mappings[0].id.clone();

        // Trigger a conflict run.
        mgr.dispatch(UiCommand::SyncNow(mid.clone()));
        let conflicted = wait_for_snapshot(&mgr, Duration::from_secs(10), |s| {
            s.mapping(&mid)
                .is_some_and(|m| m.unreviewed_conflicts.is_some())
        });
        assert_eq!(conflicted.attention_badge_count(), 1);

        // Pause must preserve unreviewed conflicts and survive restart.
        mgr.dispatch(UiCommand::PauseMapping(mid.clone()));
        let paused = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
            s.mapping(&mid)
                .is_some_and(|m| m.state.intent == Intent::Paused)
        });
        assert!(paused.mapping(&mid).unwrap().unreviewed_conflicts.is_some());
        mgr.shutdown();
    }

    // Reopen fresh ManagerSource on same state dir -> Pause & unreviewed conflicts survive restart.
    let mgr2 = ManagerSource::spawn(
        test_mgr_config(
            state_dir,
            finder_dir,
            launcher,
            Arc::new(RecordingFinderNotifier::new()),
        ),
        sys,
    );
    let reopened = wait_for_snapshot(&mgr2, Duration::from_secs(5), |s| s.mapping(&mid).is_some());
    let m = reopened.mapping(&mid).unwrap();
    assert_eq!(m.state.intent, Intent::Paused);
    assert!(m.unreviewed_conflicts.is_some());

    // Mark conflicts reviewed -> clears unreviewed notice while keeping SuccessWithConflicts outcome.
    mgr2.dispatch(UiCommand::MarkConflictsReviewed(mid.clone()));
    let reviewed = wait_for_snapshot(&mgr2, Duration::from_secs(5), |s| {
        s.mapping(&mid)
            .is_some_and(|m| m.unreviewed_conflicts.is_none())
    });
    assert_eq!(reviewed.attention_badge_count(), 0);
    assert_eq!(
        reviewed.mapping(&mid).unwrap().last_run.unwrap().outcome,
        RunOutcome::SuccessWithConflicts
    );
    mgr2.shutdown();
}

#[test]
fn recovery_inspection_lists_copies_and_refuses_live_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let (state_dir, finder_dir, remote_parent, remote_folder, local_folder, local_recovery) =
        setup_dirs(tmp.path());
    fs::write(remote_folder.join("notes.txt"), "v1\n").unwrap();
    let inspection_dest = tmp.path().join("inspection-out");
    fs::create_dir_all(&inspection_dest).unwrap();

    let launcher = Arc::new(FakeBisyncLauncher::new());
    launcher.push_script(FakeLaunchScript {
        lines: vec![OutputLine {
            stream: StreamKind::Stderr,
            text: r#"{"level":"info","msg":"init-specific-log-line"}"#.to_owned(),
            truncated: false,
        }],
        ..Default::default()
    });
    launcher.push_script(FakeLaunchScript {
        lines: vec![OutputLine {
            stream: StreamKind::Stderr,
            text: r#"{"level":"info","msg":"second-run-specific-log-line"}"#.to_owned(),
            truncated: false,
        }],
        ..Default::default()
    });

    let mgr = ManagerSource::spawn(
        test_mgr_config(
            state_dir,
            finder_dir,
            launcher,
            Arc::new(RecordingFinderNotifier::new()),
        ),
        Arc::new(RecordingSystemActions::new()),
    );
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| !s.is_demo_mode);

    drive_wizard_init(
        &mgr,
        &remote_parent,
        &remote_folder,
        &local_folder,
        &local_recovery,
    );

    let ready = wait_for_snapshot(&mgr, Duration::from_secs(10), |s| {
        s.mappings.iter().any(|m| {
            m.state.readiness() == Readiness::Ready && m.state.execution == Execution::Idle
        })
    });
    let mid = ready.mappings[0].id.clone();
    let prev_runs = ready.mappings[0].recent_runs.len();

    mgr.dispatch(UiCommand::SyncNow(mid.clone()));
    let after = wait_for_snapshot(&mgr, Duration::from_secs(10), |s| {
        s.mapping(&mid).is_some_and(|m| {
            m.state.execution == Execution::Idle && m.recent_runs.len() > prev_runs
        })
    });
    let run_id = after.mapping(&mid).unwrap().recent_runs[0].run_id.clone();

    // Seed a preserved recovery copy inside the per-run local recovery directory
    // (`<local_recovery_root>/<mapping_id>/<run_id>/`).
    let run_backup_dir = local_recovery.join(mid.as_str()).join(run_id.as_str());
    fs::create_dir_all(&run_backup_dir).unwrap();
    fs::write(
        run_backup_dir.join("notes.txt"),
        "preserved earlier version\n",
    )
    .unwrap();

    mgr.dispatch(UiCommand::InspectRun {
        mapping_id: mid.clone(),
        run_id: run_id.clone(),
    });
    let inspected = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.inspected_run.as_ref().is_some_and(|r| r.run_id == run_id)
    });
    let insp = inspected.inspected_run.as_ref().unwrap();
    assert_eq!(insp.outcome, "The sync completed.");
    assert!(
        insp.log_lines
            .iter()
            .any(|l| l.contains("second-run-specific-log-line")),
        "expected run-specific log line, got {:?}",
        insp.log_lines
    );
    assert_eq!(insp.recovery_copies.len(), 1);
    assert_eq!(insp.recovery_copies[0].relative_path, "notes.txt");

    // Refuses copying into live synced folder!
    mgr.dispatch(UiCommand::CopyRecoveryCopyToInspection {
        run_id: run_id.clone(),
        is_remote: false,
        relative_path: "notes.txt".to_owned(),
        dest_dir: local_folder.to_string_lossy().into_owned(),
    });
    let refused = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| s.action_error.is_some());
    assert!(refused.action_error.as_deref().unwrap().contains("synced"));
    assert!(!local_folder.join("notes.txt").exists());

    // Succeeds copying into separate inspection folder.
    mgr.dispatch(UiCommand::DismissError);
    mgr.dispatch(UiCommand::CopyRecoveryCopyToInspection {
        run_id,
        is_remote: false,
        relative_path: "notes.txt".to_owned(),
        dest_dir: inspection_dest.to_string_lossy().into_owned(),
    });
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.inspected_run
            .as_ref()
            .and_then(|r| r.copy_notice.as_ref())
            .is_some()
    });
    assert_eq!(
        fs::read_to_string(inspection_dest.join("notes.txt")).unwrap(),
        "preserved earlier version\n"
    );
    mgr.shutdown();
}

#[test]
fn finder_action_files_system_actions_recording_and_controlled_shutdown() {
    let tmp = tempfile::tempdir().unwrap();
    let (state_dir, finder_dir, remote_parent, remote_folder, local_folder, local_recovery) =
        setup_dirs(tmp.path());
    fs::write(remote_folder.join("a.txt"), "a\n").unwrap();

    let launcher = Arc::new(FakeBisyncLauncher::new());
    launcher.push_script(FakeLaunchScript::default());
    launcher.push_script(FakeLaunchScript {
        wait_for_stop: true,
        exit_status_on_stop: Some(ExitStatusInfo {
            code: Some(130),
            signal: None,
        }),
        ..Default::default()
    });

    let sys = Arc::new(RecordingSystemActions::new());
    let mgr = ManagerSource::spawn(
        test_mgr_config(
            state_dir,
            finder_dir.clone(),
            launcher,
            Arc::new(RecordingFinderNotifier::new()),
        ),
        sys.clone(),
    );
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| !s.is_demo_mode);

    // System actions go through the recording fake and never touch real macOS.
    mgr.dispatch(UiCommand::RevealPath(
        local_folder.to_string_lossy().into_owned(),
    ));
    mgr.dispatch(UiCommand::OpenCloudUrl(
        "https://drive.google.com".to_owned(),
    ));
    mgr.dispatch(UiCommand::SetOpenAtLogin(true));
    // Burst scheduling toggles -> latest snapshot state delivered without drops.
    for i in 0..21 {
        mgr.dispatch(UiCommand::SetSchedulingPaused(i % 2 == 0));
    }
    let burst_snap = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.preferences.open_at_login && s.scheduling_paused
    });
    assert!(burst_snap.scheduling_paused);
    mgr.dispatch(UiCommand::SetSchedulingPaused(false));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| !s.scheduling_paused);
    let recorded = sys.recorded();
    assert!(
        recorded
            .iter()
            .any(|a| matches!(a, RecordedSystemAction::RevealPath(_)))
    );
    assert!(
        recorded
            .iter()
            .any(|a| matches!(a, RecordedSystemAction::OpenUrl(_)))
    );
    assert!(
        recorded
            .iter()
            .any(|a| matches!(a, RecordedSystemAction::SetLaunchAtLogin(true)))
    );

    // Create & init mapping.
    drive_wizard_init(
        &mgr,
        &remote_parent,
        &remote_folder,
        &local_folder,
        &local_recovery,
    );

    let ready = wait_for_snapshot(&mgr, Duration::from_secs(10), |s| {
        s.mappings.iter().any(|m| {
            m.state.readiness() == Readiness::Ready && m.state.execution == Execution::Idle
        })
    });
    let mid = ready.mappings[0].id.clone();

    // Write valid ADR 0002 v1 Finder action files (`open_app` and `sync_now`).
    let actions_dir = finder_dir.join("actions");
    fs::create_dir_all(&actions_dir).unwrap();
    fs::write(
        actions_dir.join("01-open.json"),
        r#"{"version":1,"id":"act-1","requested_at":"2026-11-20T14:46:00Z","action":"open_app"}"#,
    )
    .unwrap();
    fs::write(
        actions_dir.join("02-sync.json"),
        format!(
            r#"{{"version":1,"id":"act-2","requested_at":"2026-11-20T14:46:01Z","action":"sync_now","mapping_id":"{}"}}"#,
            mid
        ),
    )
    .unwrap();
    mgr.poll_finder_actions();

    let nav = drain_control_until(&mgr, Duration::from_secs(5), |u| {
        matches!(
            u,
            UiControlEvent::ShowWindowAndNavigate(ScreenRoute::Overview)
        )
    });
    assert!(
        nav.is_some(),
        "open_app Finder action must navigate to Overview"
    );
    assert!(!actions_dir.join("01-open.json").exists());
    assert!(!actions_dir.join("02-sync.json").exists());

    // Wait for the Finder-triggered SyncNow run to start, then invoke controlled shutdown!
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.mapping(&mid)
            .is_some_and(|m| m.state.execution == Execution::Running)
    });
    mgr.request_controlled_shutdown();
    let quit_upd = drain_control_until(&mgr, Duration::from_secs(5), |u| {
        matches!(
            u,
            UiControlEvent::QuitReady(ControlledShutdownOutcome::Clean)
        )
    });
    assert!(
        quit_upd.is_some(),
        "controlled shutdown must stop active run cleanly and emit QuitReady"
    );
    mgr.shutdown();
}

#[test]
fn wizard_saves_edits_exclusions_persists_accounts_and_invalidates_confirmation() {
    let tmp = tempfile::tempdir().unwrap();
    let (state_dir, finder_dir, remote_parent, remote_folder, local_folder, local_recovery) =
        setup_dirs(tmp.path());
    let remote_parent_2 = tmp.path().join("remote-parent-2");
    let remote_folder_2 = remote_parent_2.join("Projects");
    let local_folder_2 = tmp.path().join("local/Projects2");
    let local_recovery_2 = tmp.path().join("recovery/Projects2");
    fs::create_dir_all(&remote_folder_2).unwrap();
    fs::create_dir_all(&local_folder_2).unwrap();
    fs::create_dir_all(&local_recovery_2).unwrap();
    fs::write(remote_folder.join("doc.txt"), "hello\n").unwrap();

    let launcher = Arc::new(FakeBisyncLauncher::new());
    launcher.push_script(FakeLaunchScript::default());

    // 1. Register TWO local fixture accounts -> restart -> parent paths persist and wizard opens on Account (HIGH #3).
    {
        let mgr = ManagerSource::spawn(
            test_mgr_config(
                state_dir.clone(),
                finder_dir.clone(),
                launcher.clone(),
                Arc::new(RecordingFinderNotifier::new()),
            ),
            Arc::new(RecordingSystemActions::new()),
        );
        wait_for_snapshot(&mgr, Duration::from_secs(5), |s| !s.is_demo_mode);
        mgr.dispatch(UiCommand::AddLocalFixtureAccount {
            id: "acct-1".to_owned(),
            display_name: "Account One".to_owned(),
            parent_dir: remote_parent.to_string_lossy().into_owned(),
        });
        mgr.dispatch(UiCommand::AddLocalFixtureAccount {
            id: "acct-2".to_owned(),
            display_name: "Account Two".to_owned(),
            parent_dir: remote_parent_2.to_string_lossy().into_owned(),
        });
        wait_for_snapshot(&mgr, Duration::from_secs(5), |s| s.accounts.len() == 2);
        mgr.shutdown();
    }

    let mgr = ManagerSource::spawn(
        test_mgr_config(
            state_dir,
            finder_dir,
            launcher.clone(),
            Arc::new(RecordingFinderNotifier::new()),
        ),
        Arc::new(RecordingSystemActions::new()),
    );
    let reopened = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.accounts.len() == 2 && !s.cloud_catalog.is_empty()
    });
    assert_eq!(reopened.wizard.step, WizardStep::Account);
    assert_eq!(reopened.wizard.selected_account.as_str(), "acct-1");

    // 2. Save draft 1 with custom pattern `*.bak`.
    mgr.dispatch(UiCommand::WizardSelectFolder("Projects".to_owned()));
    mgr.dispatch(UiCommand::WizardSetLocalPath(
        local_folder.to_string_lossy().into_owned(),
    ));
    mgr.dispatch(UiCommand::WizardAddPattern("*.bak".to_owned()));
    mgr.dispatch(UiCommand::WizardSetLocalRecoveryPath(
        local_recovery.to_string_lossy().into_owned(),
    ));
    mgr.dispatch(UiCommand::WizardSaveDraft);
    let after_draft1 = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.mappings.len() == 1 && s.mappings[0].state.readiness() == Readiness::Unconfigured
    });
    let draft1_id = after_draft1.mappings[0].id.clone();

    // 3. New draft for same folder name on acct-2 gets a UNIQUE ID (never overwrites draft 1) and clean exclusions (HIGH #1, #3).
    mgr.dispatch(UiCommand::WizardReset);
    mgr.dispatch(UiCommand::WizardSelectAccount(sync_core::AccountId::new(
        "acct-2",
    )));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.selected_account.as_str() == "acct-2" && !s.cloud_catalog.is_empty()
    });
    mgr.dispatch(UiCommand::WizardSelectFolder("Projects".to_owned()));
    mgr.dispatch(UiCommand::WizardSetLocalPath(
        local_folder_2.to_string_lossy().into_owned(),
    ));
    mgr.dispatch(UiCommand::WizardSetLocalRecoveryPath(
        local_recovery_2.to_string_lossy().into_owned(),
    ));
    mgr.dispatch(UiCommand::WizardSaveDraft);
    let after_draft2 = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| s.mappings.len() == 2);
    assert!(
        after_draft2.wizard.custom_patterns.is_empty(),
        "new draft must not inherit previous wizard exclusions (HIGH #1)"
    );
    let draft2_id = after_draft2
        .mappings
        .iter()
        .find(|m| m.id != draft1_id)
        .unwrap()
        .id
        .clone();
    assert_ne!(draft1_id, draft2_id);

    // 4. Resume draft 1 -> confirms `*.bak` restored -> add `*.log` -> confirm -> mutate disk -> Start invalidates confirmation (HIGH #1)!
    mgr.dispatch(UiCommand::ResumeDraft(draft1_id.clone()));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.editing_mapping_id.as_ref() == Some(&draft1_id)
            && !s.wizard.location_check_pending
            && s.wizard.custom_patterns.contains(&"*.bak".to_owned())
    });
    mgr.dispatch(UiCommand::WizardAddPattern("*.log".to_owned()));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard
            .custom_patterns
            .iter()
            .any(|pattern| pattern == "*.log")
            && !s.wizard.location_check_pending
    });
    mgr.dispatch(UiCommand::WizardSetNoOtherSyncConfirmed(true));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.no_other_sync_confirmed && !s.wizard.location_check_pending
    });

    // Mutate remote inventory AFTER user confirmed -> Start MUST invalidate confirmation!
    fs::write(remote_folder.join("extra.txt"), "new file after review\n").unwrap();
    mgr.dispatch(UiCommand::WizardStartFirstSync);
    let invalidated = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        !s.wizard.no_other_sync_confirmed && s.action_error.is_some()
    });
    assert_eq!(
        invalidated.wizard.review_scenario,
        ReviewScenario::CloudToLocal
    );

    // Re-confirm and start -> edited `*.log` exclusion MUST be persisted in the initialized mapping!
    mgr.dispatch(UiCommand::WizardSetNoOtherSyncConfirmed(true));
    mgr.dispatch(UiCommand::WizardStartFirstSync);
    let ready = wait_for_snapshot(&mgr, Duration::from_secs(10), |s| {
        s.mapping(&draft1_id)
            .is_some_and(|m| m.state.readiness() == Readiness::Ready)
    });
    let m1 = ready.mapping(&draft1_id).unwrap();
    assert!(
        m1.custom_exclusions.contains(&"*.bak".to_owned())
            && m1.custom_exclusions.contains(&"*.log".to_owned()),
        "Start must save reviewed exclusions before initialization, got {:?}",
        m1.custom_exclusions
    );
    mgr.shutdown();
}

#[test]
fn expired_drive_access_holds_the_sync_and_redacts_run_details() {
    let temp = tempfile::tempdir().unwrap();
    let (state, finder, parent, cloud, mac, recovery) = setup_dirs(temp.path());
    fs::write(cloud.join("sample.txt"), "fixture payload").unwrap();
    let launcher = Arc::new(FakeBisyncLauncher::new());
    launcher.push_script(FakeLaunchScript::default());
    launcher.push_script(FakeLaunchScript {
        lines: [
            r#"{"level":"error","msg":"error reading destination root directory: couldn't fetch token: invalid_grant: Token has been expired or revoked. https://example.invalid/callback?state=fake-state&code=fake-code"}"#,
            "NOTICE: Token: fake-token",
            "Usage:",
            "  rclone bisync source destination",
            "Flags:",
            "  -h, --help",
        ]
        .into_iter()
        .map(|text| OutputLine {
            stream: StreamKind::Stderr,
            text: text.to_owned(),
            truncated: false,
        })
        .collect(),
        exit_status: ExitStatusInfo { code: Some(1), signal: None },
        ..Default::default()
    });
    let source = ManagerSource::spawn_for_app(test_mgr_config(
        state,
        finder,
        launcher,
        Arc::new(RecordingFinderNotifier::new()),
    ));
    drive_wizard_init(&source, &parent, &cloud, &mac, &recovery);
    let ready = wait_for_snapshot(&source, Duration::from_secs(10), |snapshot| {
        snapshot.mappings.iter().any(|mapping| {
            mapping.state.readiness() == Readiness::Ready
                && mapping.state.execution == Execution::Idle
        })
    });
    let mapping_id = ready.mappings[0].id.clone();
    source.dispatch(UiCommand::SyncNow(mapping_id.clone()));

    let held = wait_for_snapshot(&source, Duration::from_secs(5), |snapshot| {
        snapshot
            .mapping(&mapping_id)
            .is_some_and(|mapping| mapping.state.readiness() == Readiness::AuthenticationRequired)
    });
    let attention = held
        .attention_items
        .iter()
        .find(|item| item.mapping_id.as_ref() == Some(&mapping_id))
        .unwrap();
    assert_eq!(
        attention.cause,
        "Your Google Drive access expired or was revoked."
    );
    assert!(attention.next_step.contains("1. Choose Reconnect"));
    assert!(attention.next_step.contains("7 days"));
    let run_id = held
        .mapping(&mapping_id)
        .unwrap()
        .last_engine_run_id
        .clone()
        .unwrap();
    source.dispatch(UiCommand::InspectRun {
        mapping_id,
        run_id: run_id.clone(),
    });
    let inspected = wait_for_snapshot(&source, Duration::from_secs(5), |snapshot| {
        snapshot
            .inspected_run
            .as_ref()
            .is_some_and(|run| run.run_id == run_id)
    })
    .inspected_run
    .unwrap();

    assert_eq!(inspected.outcome, attention.cause);
    assert_eq!(inspected.next_step, attention.next_step);
    assert!(inspected.key_errors.is_empty());
    let details = inspected.log_lines.join("\n");
    assert!(details.contains("invalid_grant"));
    assert!(details.contains("state=[REDACTED]&code=[REDACTED]"));
    for omitted in [
        "fake-state",
        "fake-code",
        "fake-token",
        "Usage:",
        "Flags:",
        "--help",
    ] {
        assert!(!details.contains(omitted), "{details}");
    }
    let stored_log = fs::read_to_string(inspected.log_path.unwrap()).unwrap();
    assert!(stored_log.contains("invalid_grant"));
    for secret in ["fake-state", "fake-code", "fake-token"] {
        assert!(!stored_log.contains(secret));
    }
    source.shutdown();
}

#[test]
fn channel_system_actions_live_transfer_progress_and_recovery_identity_checks() {
    let tmp = tempfile::tempdir().unwrap();
    let (state_dir, finder_dir, remote_parent, remote_folder, local_folder, local_recovery) =
        setup_dirs(tmp.path());
    fs::write(remote_folder.join("big.bin"), "payload\n").unwrap();

    let launcher = Arc::new(FakeBisyncLauncher::new());
    // Init succeeds
    launcher.push_script(FakeLaunchScript::default());
    // Run 2 emits live stats with misleading queue totals while waiting for stop.
    launcher.push_script(FakeLaunchScript {
        lines: vec![OutputLine {
            stream: StreamKind::Stderr,
            text: r#"{"level":"info","msg":"Transferred: 512 / 1024","stats":{"bytes":512,"totalBytes":1024,"transfers":1,"checks":2}}"#.to_owned(),
            truncated: false,
        }],
        wait_for_stop: true,
        exit_status_on_stop: Some(ExitStatusInfo {
            code: Some(130),
            signal: None,
        }),
        on_spawn: Some(Arc::new(|plan| {
            for side in ["path1", "path2"] {
                fs::write(
                    plan.workdir.join(format!("fixture.{side}.lst")),
                    "# bisync listing v1 from 2026-01-01T00:00:00.000000000+0000\n",
                )
                .unwrap();
            }
        })),
        ..Default::default()
    });
    // The continuation itself reports damaged sync state and has to be inspected.
    launcher.push_script(FakeLaunchScript {
        lines: vec![OutputLine {
            stream: StreamKind::Stderr,
            text: r#"{"level":"error","msg":"Bisync aborted. Must run --resync to recover."}"#
                .to_owned(),
            truncated: false,
        }],
        exit_status: ExitStatusInfo {
            code: Some(7),
            signal: None,
        },
        ..Default::default()
    });

    // Use `spawn_for_app` (channel-based main-thread system actions, NEVER panics off-thread, HIGH #8)!
    let mgr = ManagerSource::spawn_for_app(test_mgr_config(
        state_dir,
        finder_dir,
        launcher,
        Arc::new(RecordingFinderNotifier::new()),
    ));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| !s.is_demo_mode);

    // Dispatch SetOpenAtLogin -> verify SystemActionRequest arrives over channel and real outcome applies!
    mgr.dispatch(UiCommand::SetOpenAtLogin(true));
    let ev = drain_control_until(&mgr, Duration::from_secs(5), |u| {
        matches!(
            u,
            UiControlEvent::SystemAction {
                request: SystemActionRequest::SetLaunchAtLogin(true),
                ..
            }
        )
    })
    .expect("must dispatch SetLaunchAtLogin over channel to main thread");
    if let UiControlEvent::SystemAction { request_id, .. } = ev {
        mgr.complete_system_action(
            request_id,
            SystemActionOutcome::SetLaunchAtLogin(Ok(LaunchAtLoginOutcome::Unavailable)),
        );
    }
    let after_login = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.status_notice
            .as_deref()
            .is_some_and(|n| n.contains("packaged"))
    });
    assert!(!after_login.preferences.open_at_login);

    // Initialize mapping via wizard.
    drive_wizard_init(
        &mgr,
        &remote_parent,
        &remote_folder,
        &local_folder,
        &local_recovery,
    );
    let ready = wait_for_snapshot(&mgr, Duration::from_secs(10), |s| {
        s.mappings.iter().any(|m| {
            m.state.readiness() == Readiness::Ready && m.state.execution == Execution::Idle
        })
    });
    assert!(ready.wizard.first_sync_preflight_done);
    assert!(ready.wizard.first_sync_markers_ready);
    let mid = ready.mappings[0].id.clone();

    // Start Run 2 and observe transferred counts without a fabricated total.
    mgr.dispatch(UiCommand::SyncNow(mid.clone()));
    let transferring = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.active_run
            .as_ref()
            .and_then(|run| run.transfer_progress())
            .is_some()
    });
    let progress = transferring
        .active_run
        .as_ref()
        .unwrap()
        .transfer_progress()
        .unwrap();
    assert_eq!(progress.expected_files, None);
    assert_eq!(progress.percent(), None);
    assert_eq!(progress.bytes_transferred, 512);
    assert_eq!(progress.files_transferred, 1);
    assert!(progress.line().starts_with("512 B · 1 file so far"));

    mgr.dispatch(UiCommand::StopRun(mid.clone()));
    let stopped = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.active_run.is_none()
            && s.mapping(&mid)
                .is_some_and(|m| m.recent_runs.len() >= 2)
            && s.recent_events.iter().any(|event| {
                matches!(
                    event.link,
                    Some((_, ScreenRoute::RunInspection { .. }))
                ) && event.message == "Projects · Stopped. Nothing was lost — the next sync picks up where this one stopped."
            })
    });
    let mapping = stopped.mapping(&mid).unwrap();
    let status = mapping.presented_status(None, stopped.scheduling_paused);
    assert_eq!(status.pill_label.as_deref(), Some("Stopped"));
    assert!(
        status
            .status_line
            .starts_with("Stopped — will continue at ")
    );
    assert_eq!(
        status.why_line.as_deref(),
        Some("Stopped. Nothing was lost — the next sync picks up where this one stopped.")
    );
    assert!(status.sync_now_enabled);
    assert!(!mapping.needs_attention());
    assert_eq!(stopped.tray_status_line(), "Scheduling on");

    mgr.dispatch(UiCommand::SyncNow(mid.clone()));
    let held = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.mapping(&mid)
            .is_some_and(|m| m.state.readiness() == Readiness::RecoveryRequired)
    });
    let run_id = held
        .mapping(&mid)
        .unwrap()
        .last_engine_run_id
        .clone()
        .unwrap();
    let notification = drain_control_until(&mgr, Duration::from_secs(5), |event| {
        matches!(event, UiControlEvent::SystemAction {
            request: SystemActionRequest::Notify { id, title, .. }, ..
        } if id == &format!("foldersync-run:{run_id}") && title.contains("Run details"))
    })
    .expect("request a notification for the failed run");
    let UiControlEvent::SystemAction {
        request: SystemActionRequest::Notify { id, .. },
        ..
    } = notification
    else {
        unreachable!()
    };
    mgr.open_run_notification(&id);
    let destination = ScreenRoute::RunInspection {
        mapping_id: mid.clone(),
        run_id: run_id.clone(),
    };
    assert!(
        drain_control_until(&mgr, Duration::from_secs(5), |event| {
            matches!(event, UiControlEvent::ShowWindowAndNavigate(route) if route == &destination)
        })
        .is_some()
    );
    let details = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.inspected_run
            .as_ref()
            .is_some_and(|run| run.run_id == run_id)
    })
    .inspected_run
    .unwrap();
    assert!(details.outcome.contains("sync history needs review"));
    assert!(
        details
            .key_errors
            .iter()
            .any(|line| line.contains("Bisync aborted"))
    );
    assert!(details.log_exists);

    mgr.dispatch(UiCommand::InspectRecovery(mid.clone()));
    let rec_ok = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.recovery_checklist.as_ref().is_some_and(|rc| rc.inspected)
    });
    assert!(
        rec_ok
            .recovery_checklist
            .as_ref()
            .unwrap()
            .identities_verified,
        "InspectRecovery must report verified identities when markers match"
    );

    // Remove local RCLONE_TEST marker -> InspectRecovery MUST report identities_verified == false!
    fs::remove_file(local_folder.join("RCLONE_TEST")).unwrap();
    mgr.dispatch(UiCommand::InspectRecovery(mid.clone()));
    let rec_bad = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.recovery_checklist
            .as_ref()
            .is_some_and(|rc| rc.inspected && !rc.identities_verified)
    });
    assert!(
        !rec_bad
            .recovery_checklist
            .as_ref()
            .unwrap()
            .identities_verified
    );
    mgr.shutdown();
}

#[test]
fn manager_source_confirms_new_subfolders_before_reinitializing() {
    let tmp = tempfile::tempdir().unwrap();
    let (state_dir, finder_dir, remote_parent, remote_folder, local_folder, local_recovery) =
        setup_dirs(tmp.path());
    let omitted = remote_folder.join("Photos");
    fs::create_dir(&omitted).unwrap();
    fs::write(omitted.join("photo.jpg"), b"fixture").unwrap();

    let launcher = Arc::new(FakeBisyncLauncher::new());
    launcher.push_script(FakeLaunchScript::default());
    launcher.push_script(FakeLaunchScript::default());
    let mgr = ManagerSource::spawn(
        test_mgr_config(
            state_dir,
            finder_dir,
            launcher,
            Arc::new(RecordingFinderNotifier::new()),
        ),
        Arc::new(RecordingSystemActions::new()),
    );
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| !s.is_demo_mode);
    drive_wizard_init(
        &mgr,
        &remote_parent,
        &remote_folder,
        &local_folder,
        &local_recovery,
    );
    let ready = wait_for_snapshot(&mgr, Duration::from_secs(10), |s| {
        s.mappings
            .first()
            .is_some_and(|m| m.state.readiness() == Readiness::Ready)
    });
    let id = ready.mappings[0].id.clone();
    let generation = ready.mappings[0].generation;
    assert!(ready.mappings[0].scheduling_enabled);
    assert_eq!(ready.mappings[0].schedule_minutes, 24 * 60);
    assert!(ready.volumes[0].total_gb > 0);

    mgr.dispatch(UiCommand::SetSchedulingPaused(true));
    mgr.dispatch(UiCommand::SetScheduleInterval {
        mapping_id: id.clone(),
        minutes: 15,
    });
    mgr.dispatch(UiCommand::ChangeSubfolders(id.clone()));
    let select = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.changing_subfolders
    });
    assert!(select.scheduling_paused);
    assert_eq!(select.mappings[0].schedule_minutes, 15);
    let photos = select
        .wizard
        .subfolders
        .iter()
        .find(|n| n.name == "Photos")
        .unwrap();
    assert_eq!(photos.size_label, "7 B");

    mgr.dispatch(UiCommand::WizardToggleSubfolder(photos.id.clone()));
    mgr.dispatch(UiCommand::PreviewFilterChange);
    let review = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.filter_review.is_some()
    });
    let diff = review.wizard.filter_review.as_ref().unwrap();
    assert_eq!(diff.added, ["/Photos/**"]);
    assert!(diff.can_apply(), "{:?}", diff.checks);
    assert_eq!(review.mappings[0].generation, generation);
    mgr.dispatch(UiCommand::ApplyFilterChange);
    mgr.dispatch(UiCommand::SetScheduleInterval {
        mapping_id: id,
        minutes: 30,
    });
    let gated = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.mappings[0].schedule_minutes == 30
    });
    assert_eq!(gated.mappings[0].generation, generation);
    assert!(gated.mappings[0].excluded_subfolders.is_empty());

    mgr.dispatch(UiCommand::WizardSetNoOtherSyncConfirmed(true));
    mgr.dispatch(UiCommand::ApplyFilterChange);
    let applied = wait_for_snapshot(&mgr, Duration::from_secs(10), |s| {
        s.wizard.step == WizardStep::FirstSync
            && s.mappings[0].generation > generation
            && s.mappings[0].state.readiness() == Readiness::Ready
    });
    assert!(applied.scheduling_paused);
    assert!(applied.mappings[0].scheduling_enabled);
    assert_eq!(applied.mappings[0].excluded_subfolders[0].0, "Photos");
    assert_eq!(fs::read(omitted.join("photo.jpg")).unwrap(), b"fixture");
    mgr.shutdown();
}

#[test]
fn drive_wizard_saves_after_size_cancellation_and_initializes_collection() {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    use rclone_adapter::{
        AccountConfigLock, FakeProcessRunner, FakeRunScript, PasswordCommand, ProcessError,
        ProcessRunner, ProcessSpec, RealProcessRunner, RunHandle, SpawnOptions,
    };
    use sync_core::{AccessMarker, AccountId, DeviceId};
    use sync_manager::{
        AccountRecord, AccountServiceConfig, DeviceRecord, InMemorySecretStore, SecretStore,
        SecretString, SqliteStateStore, scoped_credential_key,
    };

    type InventoryGate = (mpsc::Sender<Instant>, mpsc::Receiver<()>);

    struct DriveFixtureRunner {
        remote_root: PathBuf,
        size: FakeProcessRunner,
        inventory_gate: Mutex<Option<InventoryGate>>,
        inventory_calls: AtomicUsize,
    }

    impl ProcessRunner for DriveFixtureRunner {
        fn spawn(
            &self,
            spec: &ProcessSpec,
            options: SpawnOptions,
        ) -> Result<RunHandle, ProcessError> {
            if spec.args[0] == "size" {
                return self.size.spawn(spec, options);
            }
            if spec.args.iter().any(|arg| arg == "--dirs-only") {
                // Real local listings have no Drive IDs. Fake only the identity lookups.
                let response = if spec.args.iter().any(|arg| arg == "household:") {
                    r#"[{"Name":"Data","Path":"Data","IsDir":true,"ID":"data-id"}]"#
                } else {
                    assert!(spec.args.iter().any(|arg| arg == "household:Data"));
                    r#"[{"Name":"Research","Path":"Research","IsDir":true,"ID":"research-id"}]"#
                };
                let listing = FakeProcessRunner::new();
                listing.push_run(FakeRunScript {
                    lines: vec![OutputLine {
                        stream: StreamKind::Stdout,
                        text: response.to_owned(),
                        truncated: false,
                    }],
                    ..Default::default()
                });
                return listing.spawn(spec, options);
            }
            if spec.args[0] == "lsjson" && spec.args.iter().any(|arg| arg == "--recursive") {
                self.inventory_calls.fetch_add(1, Ordering::Relaxed);
                if let Some((started, release)) = self.inventory_gate.lock().unwrap().take() {
                    started.send(Instant::now()).unwrap();
                    let _ = release.recv_timeout(Duration::from_secs(3));
                }
            }
            let mut spec = spec.clone();
            spec.current_dir = Some(self.remote_root.clone());
            RealProcessRunner.spawn(&spec, options)
        }
    }

    let Some(binary) = pinned_rclone_path() else {
        eprintln!("skipping Drive wizard test: pinned rclone binary not found");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let (state_dir, finder_dir, remote_root, _, local_folder, local_recovery) =
        setup_dirs(&temp.path().canonicalize().unwrap());
    let collection_folder = remote_root.join("Data/Research");
    fs::create_dir_all(&collection_folder).unwrap();
    fs::create_dir_all(remote_root.join("Recovery/research-id/fixture-device")).unwrap();
    let payload = "from the selected collection\n";
    fs::write(collection_folder.join("note.txt"), payload).unwrap();

    let account_id = AccountId::new("drive-fixture");
    let config_path = state_dir.join("accounts/drive-fixture/rclone.conf");
    fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    fs::write(&config_path, "[household]\ntype = local\n").unwrap();
    let store = SqliteStateStore::open(&state_dir.join("state.sqlite")).unwrap();
    let timestamp = "2026-01-01T00:00:00Z".to_owned();
    let device = store
        .ensure_device(&DeviceRecord {
            id: DeviceId::new("fixture-device"),
            name: "Fixture device".to_owned(),
            created_at: timestamp.clone(),
        })
        .unwrap();
    store
        .upsert_account(&AccountRecord {
            id: account_id.clone(),
            display_name: "Fixture Drive".to_owned(),
            kind: "drive".to_owned(),
            remote_name: "household".to_owned(),
            remote_root_folder_id: "parent-id".to_owned(),
            config_path: config_path.clone(),
            auth_status: "ready".to_owned(),
            created_at: timestamp.clone(),
            updated_at: timestamp,
        })
        .unwrap();
    let secrets = Arc::new(InMemorySecretStore::new());
    secrets
        .create_secret(
            &scoped_credential_key(device.id.as_str(), account_id.as_str()).unwrap(),
            &SecretString::new("fixture"),
        )
        .unwrap();

    let runner = Arc::new(DriveFixtureRunner {
        remote_root,
        size: FakeProcessRunner::new(),
        inventory_gate: Mutex::new(None),
        inventory_calls: AtomicUsize::new(0),
    });
    runner.size.push_run(FakeRunScript {
        wait_for_stop: true,
        ..Default::default()
    });
    let mut accounts = AccountServiceConfig::with_state_dir(&state_dir);
    accounts.rclone_binary_override = Some(binary.clone());
    accounts.secret_store = secrets;
    accounts.process_runner = runner.clone();
    accounts.password_command_factory = Some(Arc::new(|_| {
        Ok(PasswordCommand::new("/usr/bin/false", vec![]).unwrap())
    }));
    let mut config = test_mgr_config(
        state_dir,
        finder_dir,
        Arc::new(RealBisyncLauncher::with_process_runner(
            Some(binary),
            runner.clone(),
        )),
        Arc::new(RecordingFinderNotifier::new()),
    );
    config.manager_accounts = Some(accounts);
    let mgr = ManagerSource::spawn(config, Arc::new(RecordingSystemActions::new()));
    mgr.dispatch(UiCommand::WizardReset);
    let catalog = wait_for_snapshot(&mgr, Duration::from_secs(10), |s| {
        !s.cloud_catalog.is_empty() || s.cloud_catalog_error.is_some()
    });
    assert_eq!(catalog.cloud_catalog_error, None);
    assert!(catalog.wizard.local_path.is_empty());
    assert!(catalog.wizard.location_checks.is_empty());
    assert!(!catalog.wizard.location_valid());
    let collection = catalog.cloud_catalog[0].collection.clone().unwrap();
    assert_eq!(collection.folder_id, "research-id");
    assert_eq!(collection.ancestor_ids, ["parent-id", "data-id"]);

    // Keep an existing location while choosing a collection, as when returning to Folder.
    mgr.dispatch(UiCommand::WizardSetLocalPath(
        local_folder.to_string_lossy().into_owned(),
    ));
    mgr.dispatch(UiCommand::WizardSetLocalRecoveryPath(
        local_recovery.to_string_lossy().into_owned(),
    ));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.local_path == local_folder.to_string_lossy()
            && s.wizard.local_recovery_path == local_recovery.to_string_lossy()
            && !s.wizard.location_check_pending
    });
    mgr.dispatch(UiCommand::WizardSelectFolder("Research".to_owned()));
    wait_for_snapshot(&mgr, Duration::from_secs(10), |s| {
        s.folder_size_pending && !runner.size.spawned_specs().is_empty()
    });
    let (started, scanning) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    *runner.inventory_gate.lock().unwrap() = Some((started, blocked));
    let clicked = Instant::now();
    mgr.dispatch(UiCommand::WizardSetStep(WizardStep::Location));
    let entered = scanning.recv_timeout(Duration::from_secs(20)).unwrap();
    let pending = mgr.snapshot();
    mgr.dispatch(UiCommand::SetSchedulingPaused(true));
    let deadline = Instant::now() + Duration::from_secs(1);
    while !mgr.snapshot().scheduling_paused && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let responsive = mgr.snapshot().scheduling_paused;
    mgr.dispatch(UiCommand::WizardSetStep(WizardStep::Folder));
    while mgr.snapshot().wizard.step != WizardStep::Folder && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let went_back = mgr.snapshot().wizard.step == WizardStep::Folder;
    let _ = release.send(());
    eprintln!(
        "Folder → Location reached the fake recursive Drive listing after {:?}; Back processed in {:?}",
        entered.duration_since(clicked),
        entered.elapsed()
    );
    assert_eq!(pending.wizard.step, WizardStep::Location);
    assert!(pending.wizard.location_check_pending);
    assert!(pending.wizard.location_checks.is_empty());
    assert!(
        responsive,
        "scheduling must respond while inventory is held"
    );
    assert!(went_back, "Back must invalidate the job before it finishes");
    assert!(store.list_mappings().unwrap().is_empty());
    mgr.dispatch(UiCommand::WizardSetStep(WizardStep::Location));
    let location = wait_for_snapshot(&mgr, Duration::from_secs(10), |s| {
        s.wizard.step == WizardStep::Location
            && !s.folder_size_pending
            && !s.wizard.location_check_pending
    });
    assert_eq!(runner.size.stop_calls(), 1);
    assert_eq!(location.action_error, None);
    assert!(!location.wizard.location_check_pending);
    assert!(
        location.wizard.location_valid(),
        "{:?}",
        location.wizard.location_checks
    );
    assert_eq!(location.wizard.cloud_file_count, Some(1));
    assert_eq!(
        location.wizard.cloud_total_bytes,
        Some(payload.len() as u64)
    );
    assert_eq!(
        location.wizard.review_scenario,
        ReviewScenario::CloudToLocal
    );
    let drafts = store.list_mappings().unwrap();
    assert_eq!(
        drafts.len(),
        1,
        "Location must save the deferred draft once sizing stops"
    );
    let draft = &drafts[0];
    assert_eq!(draft.state.readiness(), Readiness::Unconfigured);
    assert_eq!(draft.collection, collection);
    assert_eq!(draft.cloud_recovery_path, "household:Recovery/research-id");

    fs::write(
        collection_folder.join("added-during-setup.txt"),
        "additional",
    )
    .unwrap();
    fs::write(
        local_folder.join("unseen.txt"),
        "added after the first listing",
    )
    .unwrap();
    let scans = runner.inventory_calls.load(Ordering::Relaxed);
    let next_started = Instant::now();
    mgr.dispatch(UiCommand::WizardSetStep(WizardStep::Subfolders));
    let subfolders = wait_for_snapshot(&mgr, Duration::from_secs(10), |s| {
        s.wizard.step == WizardStep::Subfolders && !s.wizard.location_check_pending
    });
    assert_eq!(subfolders.wizard.cloud_file_count, Some(1));
    assert_eq!(subfolders.wizard.local_file_count, Some(0));
    eprintln!(
        "Location → Subfolders reused its listings and saved after {:?}",
        next_started.elapsed()
    );
    for pattern in ["*.bak", "*.tmp", "*.log"] {
        mgr.dispatch(UiCommand::WizardAddPattern(pattern.into()));
    }
    let filtered = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.custom_patterns.len() == 3 && !s.wizard.location_check_pending
    });
    assert_eq!(filtered.wizard.cloud_file_count, Some(1));
    assert_eq!(filtered.wizard.local_file_count, Some(0));
    assert_eq!(runner.inventory_calls.load(Ordering::Relaxed), scans);
    fs::remove_file(local_folder.join("unseen.txt")).unwrap();

    let other_local = local_folder.parent().unwrap().join("alternate");
    fs::create_dir(&other_local).unwrap();
    fs::write(other_local.join("new.txt"), "second local folder").unwrap();
    mgr.dispatch(UiCommand::WizardSetLocalPath(
        other_local.to_string_lossy().into(),
    ));
    let alternate = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.local_path == other_local.to_string_lossy() && !s.wizard.location_check_pending
    });
    assert_eq!(alternate.wizard.local_file_count, Some(1));
    assert_eq!(runner.inventory_calls.load(Ordering::Relaxed), scans);
    mgr.dispatch(UiCommand::WizardSetLocalPath(
        local_folder.to_string_lossy().into(),
    ));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.local_path == local_folder.to_string_lossy() && !s.wizard.location_check_pending
    });

    let recovery_started = Instant::now();
    mgr.dispatch(UiCommand::WizardSetStep(WizardStep::Recovery));
    let recovery = wait_for_snapshot(&mgr, Duration::from_secs(10), |s| {
        s.wizard.step == WizardStep::Recovery && !s.wizard.location_check_pending
    });
    assert!(recovery.wizard.recovery_valid());
    assert_eq!(recovery.wizard.cloud_file_count, Some(1));
    eprintln!(
        "Subfolders → Recovery reused cached inventory in {:?}",
        recovery_started.elapsed()
    );

    let lock =
        AccountConfigLock::acquire(&config_path.parent().unwrap().join("config.lock")).unwrap();
    let waiting_since = Instant::now();
    let custom_recovery = local_recovery
        .with_file_name("custom-recovery")
        .display()
        .to_string();
    mgr.dispatch(UiCommand::WizardSetLocalRecoveryPath(
        custom_recovery.clone(),
    ));
    mgr.dispatch(UiCommand::WizardCheckAgain);
    let waiting = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.waiting_for_account()
    });
    assert!(waiting.wizard.location_checks.is_empty());
    assert!(waiting.wizard.recovery_checks.is_empty());
    assert_eq!(waiting.wizard.local_recovery_path, custom_recovery);
    assert_eq!(waiting.action_error, None);
    std::thread::sleep(Duration::from_millis(160));
    drop(lock);
    let released = Instant::now();
    let refreshed = wait_for_snapshot(&mgr, Duration::from_secs(10), |s| {
        s.wizard.step == WizardStep::Recovery && !s.wizard.location_check_pending
    });
    assert_eq!(refreshed.action_error, None);
    assert_eq!(refreshed.wizard.cloud_file_count, Some(2));
    assert_eq!(refreshed.wizard.local_recovery_path, custom_recovery);
    assert!(refreshed.wizard.recovery_valid());
    assert_eq!(runner.inventory_calls.load(Ordering::Relaxed), scans + 1);
    eprintln!(
        "Check again held the fake account lock for {:?}; completed in {:?} after release",
        released.duration_since(waiting_since),
        released.elapsed()
    );

    let review_started = Instant::now();
    mgr.dispatch(UiCommand::WizardSetStep(WizardStep::Review));
    let review = wait_for_snapshot(&mgr, Duration::from_secs(20), |s| {
        (s.wizard.step == WizardStep::Review && !s.wizard.location_check_pending)
            || s.action_error.is_some()
    });
    eprintln!(
        "Recovery → Review checks and draft ready after {:?}",
        review_started.elapsed()
    );
    assert_eq!(review.action_error, None);
    assert_eq!(review.wizard.drive_collection.as_ref(), Some(&collection));
    assert_eq!(runner.inventory_calls.load(Ordering::Relaxed), scans + 1);
    fs::write(collection_folder.join("late.txt"), "added before start").unwrap();
    mgr.dispatch(UiCommand::WizardSetNoOtherSyncConfirmed(true));
    mgr.dispatch(UiCommand::WizardStartFirstSync);
    let changed = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.action_error
            .as_deref()
            .is_some_and(|error| error.contains("changed since you confirmed"))
    });
    assert_eq!(changed.wizard.cloud_file_count, Some(3));
    assert_eq!(runner.inventory_calls.load(Ordering::Relaxed), scans + 2);

    mgr.dispatch(UiCommand::WizardSetNoOtherSyncConfirmed(true));
    wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.no_other_sync_confirmed && s.action_error.is_none()
    });
    mgr.dispatch(UiCommand::WizardStartFirstSync);
    let complete = wait_for_snapshot(&mgr, Duration::from_secs(240), |s| {
        (s.wizard.first_sync_completed
            && s.mapping(&draft.id).is_some_and(|mapping| {
                mapping.state.readiness() == Readiness::Ready
                    && mapping.state.execution == Execution::Idle
            }))
            || s.wizard.first_sync_error.is_some()
            || s.action_error.is_some()
    });
    assert_eq!(complete.action_error, None);
    assert_eq!(complete.wizard.first_sync_error, None);
    let mapping = complete.mapping(&draft.id).unwrap();
    assert_eq!(mapping.last_run.unwrap().outcome, RunOutcome::Success);
    let saved = store.get_mapping(&draft.id).unwrap().unwrap();
    assert_eq!(saved.collection, collection);
    assert_eq!(saved.remote_endpoint_kind, "drive_remote");
    assert_eq!(saved.remote_endpoint_value, "household:Data/Research");
    assert_eq!(
        fs::read_to_string(local_folder.join("note.txt")).unwrap(),
        payload
    );
    let marker = fs::read_to_string(local_folder.join("RCLONE_TEST")).unwrap();
    assert_eq!(
        AccessMarker::parse(&marker).unwrap().collection_folder_id,
        "research-id"
    );
    mgr.shutdown();
}

#[test]
fn manager_source_reports_pending_verified_and_held_drive_access() {
    use nsh_app_sync_ui::contract::{AccountStatus, FolderSize};
    use rclone_adapter::{
        AccountConfigLock, FakeProcessRunner, FakeRunScript, ProcessError, ProcessRunner,
        ProcessSpec, RunHandle, SpawnOptions,
    };
    use std::sync::{Mutex, mpsc};
    use sync_core::{AccountId, DeviceId};
    use sync_manager::{
        AccountRecord, AccountService, AccountServiceConfig, InMemorySecretStore, SecretStore,
        SecretString, scoped_credential_key,
        store::{DeviceRecord, SqliteStateStore},
    };

    let Some(binary) = pinned_rclone_path() else {
        eprintln!(
            "skipping fake account-operation integration test: pinned rclone binary not found"
        );
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let (state_dir, finder_dir, ..) = setup_dirs(&tmp.path().canonicalize().unwrap());
    let account_dir = state_dir.join("accounts/drive-test");
    fs::create_dir_all(&account_dir).unwrap();
    let config_path = account_dir.join("rclone.conf");
    fs::write(&config_path, "RCLONE_ENCRYPT_V0:\nFakeCiphertext==\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let store = SqliteStateStore::open(&state_dir.join("state.sqlite")).unwrap();
    let when = "2026-01-01T00:00:00Z".to_owned();
    let device = store
        .ensure_device(&DeviceRecord {
            id: DeviceId::new("test-device"),
            name: "Test device".to_owned(),
            created_at: when.clone(),
        })
        .unwrap();
    let id = AccountId::new("drive-test");
    store
        .upsert_account(&AccountRecord {
            id: id.clone(),
            display_name: "Test Drive".to_owned(),
            kind: "drive".to_owned(),
            remote_name: "test-drive".to_owned(),
            remote_root_folder_id: "test-parent".to_owned(),
            config_path,
            auth_status: "pending".to_owned(),
            created_at: when.clone(),
            updated_at: when,
        })
        .unwrap();
    drop(store);

    let secrets = Arc::new(InMemorySecretStore::new());
    let key = scoped_credential_key(device.id.as_str(), id.as_str()).unwrap();
    secrets
        .create_secret(&key, &SecretString::new("fixture"))
        .unwrap();
    struct CreateGate {
        started: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    #[derive(Default)]
    struct GatedRunner {
        fake: FakeProcessRunner,
        create_gate: Mutex<Option<CreateGate>>,
    }

    impl ProcessRunner for GatedRunner {
        fn spawn(
            &self,
            spec: &ProcessSpec,
            options: SpawnOptions,
        ) -> Result<RunHandle, ProcessError> {
            if spec.args.iter().any(|arg| arg == "mkdir")
                && let Some(gate) = self.create_gate.lock().unwrap().take()
            {
                let _ = gate.started.send(());
                let _ = gate.release.recv_timeout(Duration::from_secs(10));
            }
            self.fake.spawn(spec, options)
        }
    }

    let gated_runner = Arc::new(GatedRunner::default());
    let runner = &gated_runner.fake;
    let script = |stream, text: &str| FakeRunScript {
        lines: vec![OutputLine {
            stream,
            text: text.to_owned(),
            truncated: false,
        }],
        ..Default::default()
    };
    runner.push_run(script(
        StreamKind::Stderr,
        "NOTICE: Please go to the following link: http://127.0.0.1:53682/auth?state=fixture",
    ));
    runner.push_run(FakeRunScript::default());
    runner.push_run(script(
        StreamKind::Stdout,
        "[test-drive]\ntype = drive\ntoken = XXX",
    ));
    runner.push_run(script(StreamKind::Stdout, "[]"));
    let account_config = || {
        let mut config = AccountServiceConfig::with_state_dir(&state_dir);
        config.rclone_binary_override = Some(binary.clone());
        config.secret_store = secrets.clone();
        config.process_runner = gated_runner.clone();
        config
    };
    let manager_accounts = account_config();
    let service = AccountService::for_locked_manager(account_config()).unwrap();

    let mut config = test_mgr_config(
        state_dir,
        finder_dir,
        Arc::new(FakeBisyncLauncher::new()),
        Arc::new(RecordingFinderNotifier::new()),
    );
    config.account_service = Some(Arc::new(service));
    config.manager_accounts = Some(manager_accounts);
    let sys = Arc::new(RecordingSystemActions::new());
    let mgr = ManagerSource::spawn(config, sys.clone());
    let pending = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| !s.accounts.is_empty());
    assert_eq!(pending.accounts[0].status, AccountStatus::Unverified);
    mgr.dispatch(UiCommand::ReconnectAccount(id.clone()));
    let connected = wait_for_snapshot(&mgr, Duration::from_secs(40), |s| {
        s.accounts[0].status == AccountStatus::Connected || s.action_error.is_some()
    });
    assert_eq!(connected.action_error, None);
    assert!(
        connected.accounts[0]
            .access_summary
            .contains("Shared folder listing verified")
    );
    assert_eq!(
        sys.recorded(),
        vec![RecordedSystemAction::OpenDriveAuthorization]
    );

    let data = r#"[{"Name":"Data","Path":"Data","IsDir":true,"ID":"data-id"}]"#;
    let research = r#"[{"Name":"Research","Path":"Research","IsDir":true,"ID":"research-id"}]"#;
    let with_skipped = r#"[
        {"Name":"Research","Path":"Research","IsDir":true,"ID":"research-id"},
        {"Name":"Old","Path":"Old","IsDir":true,"ID":"old-one"},
        {"Name":"Old","Path":"Old","IsDir":true,"ID":"old-two"}
    ]"#;
    let listing = |children| {
        runner.push_run(script(StreamKind::Stdout, data));
        runner.push_run(script(StreamKind::Stdout, children));
    };
    listing(with_skipped);
    mgr.dispatch(UiCommand::WizardReset);
    let catalog = wait_for_snapshot(&mgr, Duration::from_secs(20), |s| {
        !s.cloud_catalog.is_empty() || s.cloud_catalog_error.is_some()
    });
    assert_eq!(catalog.cloud_catalog_error, None);
    assert_eq!(catalog.cloud_catalog.len(), 1);
    assert_eq!(catalog.cloud_catalog[0].size, FolderSize::Unmeasured);
    assert_eq!(catalog.skipped_cloud_folders[0].name, "Old");
    assert_eq!(
        catalog.skipped_cloud_folders[0].reason,
        sync_manager::CollectionSkipReason::Duplicate
    );

    listing(research);
    runner.push_run(FakeRunScript {
        wait_for_stop: true,
        ..Default::default()
    });
    let expected_spawn_count = runner.spawned_specs().len() + 3;
    mgr.dispatch(UiCommand::WizardSelectFolder("Research".to_owned()));
    let measuring = wait_for_snapshot(&mgr, Duration::from_secs(20), |s| s.folder_size_pending);
    assert_eq!(measuring.cloud_catalog[0].size, FolderSize::Calculating);
    assert_eq!(
        measuring
            .wizard
            .drive_collection
            .as_ref()
            .unwrap()
            .ancestor_ids,
        ["test-parent", "data-id"]
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while runner.spawned_specs().len() < expected_spawn_count {
        assert!(Instant::now() < deadline, "fake size process did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    mgr.dispatch(UiCommand::WizardCancelFolderSize);
    let canceled = wait_for_snapshot(&mgr, Duration::from_secs(10), |s| !s.folder_size_pending);
    assert_eq!(canceled.cloud_catalog[0].size, FolderSize::Unmeasured);

    listing(research);
    runner.push_run(script(
        StreamKind::Stdout,
        r#"{"count":2,"bytes":25,"sizeless":0}"#,
    ));
    listing(research);
    mgr.dispatch(UiCommand::WizardSelectFolder("Research".to_owned()));
    let measured = wait_for_snapshot(&mgr, Duration::from_secs(30), |s| {
        matches!(
            s.cloud_catalog[0].size,
            FolderSize::Known { .. } | FolderSize::Failed { .. }
        )
    });
    assert!(
        matches!(
            measured.cloud_catalog[0].size,
            FolderSize::Known {
                bytes: 25,
                files: Some(2),
                ..
            }
        ),
        "{:?}",
        measured.cloud_catalog[0].size
    );

    listing(research);
    mgr.dispatch(UiCommand::WizardCreateNewFolder("Research".to_owned()));
    let duplicate = wait_for_snapshot(&mgr, Duration::from_secs(20), |s| s.action_error.is_some());
    assert!(
        duplicate
            .action_error
            .unwrap()
            .contains("already used in Data")
    );

    let (started, creating) = mpsc::channel();
    let (release, wait_for_release) = mpsc::channel();
    *gated_runner.create_gate.lock().unwrap() = Some(CreateGate {
        started,
        release: wait_for_release,
    });
    listing(research);
    runner.push_run(FakeRunScript::default());
    let abandoned = r#"[{"Name":"Abandoned","Path":"Abandoned","IsDir":true,"ID":"abandoned-id"}]"#;
    listing(abandoned);
    listing(abandoned);
    mgr.dispatch(UiCommand::WizardCreateNewFolder("Abandoned".to_owned()));
    creating.recv_timeout(Duration::from_secs(5)).unwrap();
    mgr.dispatch(UiCommand::WizardLeave);
    mgr.dispatch(UiCommand::WizardReset);
    mgr.dispatch(UiCommand::SetNotifications(false));
    let deadline = Instant::now() + Duration::from_secs(2);
    let responsive = loop {
        if mgr.snapshot().status_notice.is_some() {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    release.send(()).unwrap();
    assert!(
        responsive,
        "wizard leave and reset must run while mkdir is blocked"
    );
    let reopened = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.cloud_catalog
            .iter()
            .any(|folder| folder.name == "Abandoned")
    });
    assert!(reopened.wizard.selected_folder.is_empty());
    assert!(!reopened.folder_size_pending);

    let lock = AccountConfigLock::acquire(&account_dir.join("config.lock")).unwrap();
    mgr.dispatch(UiCommand::WizardCreateNewFolder("Held".to_owned()));
    let busy = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.status_notice
            .as_deref()
            .is_some_and(|notice| notice.contains("Try again when the account is available."))
    });
    assert_eq!(busy.action_error, None);
    drop(lock);

    let fresh = r#"[{"Name":"Fresh","Path":"Fresh","IsDir":true,"ID":"fresh-id"}]"#;
    listing(abandoned);
    runner.push_run(FakeRunScript::default());
    listing(fresh);
    listing(fresh);
    runner.push_run(script(
        StreamKind::Stdout,
        r#"{"count":0,"bytes":0,"sizeless":0}"#,
    ));
    listing(fresh);
    mgr.dispatch(UiCommand::WizardCreateNewFolder("Fresh".to_owned()));
    let selected = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.wizard.selected_folder == "Fresh" && !s.folder_size_pending
    });
    assert_eq!(
        selected.wizard.drive_collection.unwrap().folder_id,
        "fresh-id"
    );

    secrets.set_locked(true);
    mgr.dispatch(UiCommand::CheckAccountAccess(id.clone()));
    let held = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.accounts[0].status == AccountStatus::SignInRequired && s.sign_in_error.is_some()
    });
    let failure = held.sign_in_error.unwrap();
    assert_eq!(
        failure.kind(),
        rclone_adapter::SignInFailureKind::CredentialHelper
    );
    assert!(
        failure
            .numbered_steps()
            .contains("Unlock your macOS login Keychain")
    );
    secrets.set_locked(false);

    runner.push_run(FakeRunScript {
        exit_status: ExitStatusInfo {
            code: Some(1),
            signal: None,
        },
        ..script(
            StreamKind::Stderr,
            "Description: No code returned by remote server: access_denied",
        )
    });
    mgr.dispatch(UiCommand::ReconnectAccount(id.clone()));
    let denied = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        s.sign_in_error.as_ref().is_some_and(|failure| {
            failure.kind() == rclone_adapter::SignInFailureKind::AccessDenied
        })
    });
    let failure = denied.sign_in_error.unwrap();
    assert_eq!(denied.accounts[0].status, AccountStatus::SignInRequired);
    assert_eq!(
        failure.cause(),
        "Google didn't allow FolderSync to access your Drive."
    );
    assert!(failure.numbered_steps().contains("Test users"));
    assert!(!failure.numbered_steps().contains("Keychain"));

    let mut browser_wait = script(
        StreamKind::Stderr,
        "NOTICE: Please go to the following link: http://127.0.0.1:53682/auth?state=fixture",
    );
    browser_wait.wait_for_stop = true;
    runner.push_run(browser_wait.clone());
    mgr.dispatch(UiCommand::ReconnectAccount(id.clone()));
    wait_for_snapshot(&mgr, Duration::from_secs(20), |s| {
        s.can_reopen_authorization
    });
    let stops_before_cancel = runner.stop_calls();
    mgr.dispatch(UiCommand::CancelReconnect);
    let canceled = wait_for_snapshot(&mgr, Duration::from_secs(5), |s| {
        !s.account_operation_pending
    });
    assert_eq!(runner.stop_calls(), stops_before_cancel + 1);
    assert_eq!(canceled.reconnecting_account, None);
    assert!(!canceled.can_reopen_authorization);
    assert_eq!(canceled.accounts[0].status, AccountStatus::SignInRequired);

    runner.push_run(browser_wait);
    mgr.dispatch(UiCommand::ReconnectAccount(id));
    wait_for_snapshot(&mgr, Duration::from_secs(20), |s| {
        s.can_reopen_authorization
    });
    mgr.request_controlled_shutdown();
    let quit = drain_control_until(&mgr, Duration::from_secs(4), |event| {
        matches!(event, UiControlEvent::QuitReady(_))
    });
    assert!(matches!(
        quit,
        Some(UiControlEvent::QuitReady(ControlledShutdownOutcome::Clean))
    ));
    mgr.shutdown();
}
