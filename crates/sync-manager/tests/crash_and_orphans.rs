use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use rclone_adapter::{ChildIdentity, ExitStatusInfo, ProcessStartTime};
use sync_core::{Execution, MappingId, Readiness, RunId};
use sync_manager::{
    AddMappingCommand, FakeBisyncLauncher, FakeLaunchScript, FakeProcessInspector,
    InitializeCommand, LiveProcessInfo, ManagerConfig, ManagerError, ProcessProbeResult,
    SqliteStateStore, SyncManager,
};
use tempfile::TempDir;

struct TestEnv {
    _tmp: TempDir,
    state_dir: PathBuf,
    local_dir: PathBuf,
    remote_dir: PathBuf,
    local_recovery: PathBuf,
    remote_recovery: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let local_dir = tmp.path().join("local");
        let remote_dir = tmp.path().join("remote");
        let local_recovery = tmp.path().join("local_recovery");
        let remote_recovery = tmp.path().join("remote_recovery");
        fs::create_dir_all(&local_dir).unwrap();
        fs::create_dir_all(&remote_dir).unwrap();
        fs::create_dir_all(&local_recovery).unwrap();
        fs::create_dir_all(&remote_recovery).unwrap();
        Self {
            _tmp: tmp,
            state_dir,
            local_dir,
            remote_dir,
            local_recovery,
            remote_recovery,
        }
    }

    fn add_cmd(&self) -> AddMappingCommand {
        AddMappingCommand::local_fixture(
            "research",
            "local-1",
            "Data/Research",
            &self.local_dir,
            &self.remote_dir,
            &self.local_recovery,
            &self.remote_recovery,
        )
        .unwrap()
    }
}

#[test]
fn run_start_row_is_persisted_before_spawn_with_recovery_paths() {
    let env = TestEnv::new();
    let db_path = env.state_dir.join("state.sqlite");
    let saw_pre_spawn_row = Arc::new(AtomicBool::new(false));
    let saw_flag = Arc::clone(&saw_pre_spawn_row);
    let db_path_for_hook = db_path.clone();

    let launcher = Arc::new(FakeBisyncLauncher::new());
    launcher.push_script(FakeLaunchScript {
        on_spawn: Some(Arc::new(move |plan| {
            // Query SQLite directly inside launch() BEFORE the child process exists.
            let store = SqliteStateStore::open(&db_path_for_hook).unwrap();
            let runs = store
                .list_runs_for_mapping(&MappingId::new("research"))
                .unwrap();
            let row = runs
                .iter()
                .find(|r| r.id.as_str() == plan.run_id)
                .expect("run-start row must exist in SQLite before spawn");
            assert_eq!(row.status, "starting");
            assert_eq!(row.last_verified_phase, "pre_spawn");
            assert!(row.child_pid.is_none());
            assert_eq!(row.workdir_path, plan.workdir);
            assert_eq!(row.backup_dir1, plan.backup_dir1);
            assert!(!row.backup_dir2.is_empty());
            saw_flag.store(true, Ordering::SeqCst);
        })),
        ..Default::default()
    });

    let mut cfg = ManagerConfig::with_state_dir(&env.state_dir);
    cfg.launcher = launcher;
    let mgr = SyncManager::open(cfg).unwrap();
    mgr.register_local_fixture_account("local-1", "Local Fixture")
        .unwrap();
    mgr.add_mapping(env.add_cmd()).unwrap();
    mgr.initialize(InitializeCommand {
        mapping_id: MappingId::new("research"),
        expected_direction: None,
    })
    .unwrap();
    mgr.wait_until_idle(Duration::from_secs(5)).unwrap();

    assert!(
        saw_pre_spawn_row.load(Ordering::SeqCst),
        "on_spawn hook must have verified pre-spawn row"
    );

    // After completion, child identity and completed status are recorded.
    let runs = mgr.list_runs(&MappingId::new("research")).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "completed");
    assert_eq!(runs[0].child_pid, Some(4242));
    assert!(runs[0].run_dir.join("argv.json").is_file());
    assert!(runs[0].run_dir.join("output.ndjson").is_file());
    assert!(runs[0].run_dir.join("outcome.json").is_file());

    mgr.shutdown().unwrap();
}

#[test]
fn crash_between_spawn_and_pid_record_leaves_mapping_blocked_on_restart() {
    let env = TestEnv::new();
    let launcher = Arc::new(FakeBisyncLauncher::new());
    // Init succeeds.
    launcher.push_script(FakeLaunchScript::default());
    // Normal run simulates crash immediately after spawn BEFORE PID is written to SQLite.
    launcher.push_script(FakeLaunchScript {
        simulate_crash_before_pid_record: true,
        ..Default::default()
    });

    {
        let mut cfg = ManagerConfig::with_state_dir(&env.state_dir);
        cfg.launcher = launcher.clone();
        let mgr = SyncManager::open(cfg).unwrap();
        mgr.register_local_fixture_account("local-1", "Local Fixture")
            .unwrap();
        mgr.add_mapping(env.add_cmd()).unwrap();
        mgr.initialize(InitializeCommand {
            mapping_id: MappingId::new("research"),
            expected_direction: None,
        })
        .unwrap();
        mgr.wait_until_idle(Duration::from_secs(5)).unwrap();

        mgr.run_now("research").unwrap();
        mgr.wait_until_idle(Duration::from_secs(5)).unwrap();
        // Drop manager without cleaning up the simulated crashed run row.
        mgr.shutdown().unwrap();
    }

    // Reopen fresh manager: must detect unfinished row with missing PID and block mapping.
    {
        let mut cfg = ManagerConfig::with_state_dir(&env.state_dir);
        cfg.launcher = launcher.clone();
        let mgr = SyncManager::open(cfg).unwrap();
        let snap = mgr.snapshot();
        assert_eq!(snap.mappings[0].readiness, Readiness::RecoveryRequired);
        assert_eq!(snap.mappings[0].execution, Execution::Interrupted);
        assert!(mgr.run_now("research").is_err());

        let report = mgr.inspect_recovery("research").unwrap();
        assert_eq!(report.open_cases.len(), 1);
        assert_eq!(report.open_cases[0].case.reason_kind, "orphan_ambiguous");
        assert!(report.open_cases[0].case.orphan_pid.is_none());
        mgr.shutdown().unwrap();
    }
}

#[test]
fn crash_during_local_name_pass_does_not_leave_an_orphan_hold() {
    let env = TestEnv::new();
    let launcher = Arc::new(FakeBisyncLauncher::new());
    let id = MappingId::new("research");
    let mut config = ManagerConfig::with_state_dir(&env.state_dir);
    config.launcher = launcher.clone();
    let mgr = SyncManager::open(config).unwrap();
    mgr.register_local_fixture_account("local-1", "Local Fixture")
        .unwrap();
    mgr.add_mapping(env.add_cmd()).unwrap();
    launcher.push_script(FakeLaunchScript::default());
    mgr.initialize(InitializeCommand {
        mapping_id: id.clone(),
        expected_direction: None,
    })
    .unwrap();
    mgr.wait_until_idle(Duration::from_secs(5)).unwrap();
    let mut run = mgr.list_runs(&id).unwrap().remove(0);
    mgr.shutdown().unwrap();

    let db = SqliteStateStore::open(&env.state_dir.join("state.sqlite")).unwrap();
    run.id = RunId::new("during-name-check");
    run.mode = "normal".into();
    run.status = "starting".into();
    run.finished_at = None;
    run.child_pid = None;
    run.child_start_time = None;
    run.child_executable = None;
    run.outcome_kind = None;
    run.last_verified_phase = "checking_local_names".into();
    run.run_dir = run.run_dir.with_file_name(run.id.as_str());
    fs::create_dir(&run.run_dir).unwrap();
    run.log_path = run.run_dir.join("output.ndjson");
    db.insert_run_start(&run).unwrap();
    let mut mapping = db.get_mapping(&id).unwrap().unwrap();
    mapping.state.execution = Execution::Running;
    db.update_mapping_runtime(&mapping).unwrap();
    drop(db);

    let mut config = ManagerConfig::with_state_dir(&env.state_dir);
    config.launcher = launcher.clone();
    let mgr = SyncManager::open(config).unwrap();
    assert_eq!(mgr.snapshot().mappings[0].readiness, Readiness::Ready);
    assert_eq!(
        mgr.get_run(&run.id)
            .unwrap()
            .unwrap()
            .outcome_kind
            .as_deref(),
        Some("canceled_before_spawn")
    );
    assert!(
        mgr.inspect_recovery(id.clone())
            .unwrap()
            .open_cases
            .is_empty()
    );
    fs::write(env.local_dir.join("Notes:today.txt"), b"fixture").unwrap();
    launcher.push_script(FakeLaunchScript::default());
    mgr.run_now(id).unwrap();
    mgr.wait_until_idle(Duration::from_secs(5)).unwrap();
    assert_eq!(
        fs::read(env.local_dir.join("Notes-today.txt")).unwrap(),
        b"fixture"
    );
    mgr.shutdown().unwrap();
}

#[test]
fn startup_closes_a_legacy_graceful_stop_only_with_healthy_listings() {
    for healthy in [true, false] {
        let env = TestEnv::new();
        let launcher = Arc::new(FakeBisyncLauncher::new());
        let id = MappingId::new("research");
        let config = || {
            let mut cfg = ManagerConfig::with_state_dir(&env.state_dir);
            cfg.launcher = launcher.clone();
            cfg
        };
        let mgr = SyncManager::open(config()).unwrap();
        mgr.register_local_fixture_account("local-1", "Local Fixture")
            .unwrap();
        mgr.add_mapping(env.add_cmd()).unwrap();
        launcher.push_script(FakeLaunchScript::default());
        mgr.initialize(InitializeCommand {
            mapping_id: id.clone(),
            expected_direction: None,
        })
        .unwrap();
        mgr.wait_until_idle(Duration::from_secs(5)).unwrap();
        launcher.push_script(FakeLaunchScript::default());
        mgr.run_now("research").unwrap();
        mgr.wait_until_idle(Duration::from_secs(5)).unwrap();
        let run = mgr.list_runs(&id).unwrap().remove(0);
        mgr.shutdown().unwrap();

        let header = "# bisync listing v1 from 2026-01-01T00:00:00.000000000+0000\n";
        let row = "-        4 - - 2026-01-01T00:00:00.000000000+0000 \"note.txt\"\n";
        fs::write(
            run.workdir_path.join("fixture.path1.lst"),
            format!("{header}{row}"),
        )
        .unwrap();
        fs::write(
            run.workdir_path.join("fixture.path2.lst"),
            if healthy {
                format!("{header}{row}")
            } else {
                format!("{header}damaged row\n")
            },
        )
        .unwrap();
        let mut db = SqliteStateStore::open(&env.state_dir.join("state.sqlite")).unwrap();
        let mut mapping = db.get_mapping(&id).unwrap().unwrap();
        mapping.state = sync_core::apply_event(
            mapping.state,
            sync_core::ObservedEvent::RunFinished(sync_core::RunOutcome::Interrupted),
        )
        .state;
        mapping.last_run_outcome = Some(sync_core::RunOutcome::Interrupted);
        db.commit_mapping_and_recovery(
            &mapping,
            Some(&sync_manager::RecoveryCaseRecord {
                id: "legacy-stop".into(),
                mapping_id: id.clone(),
                run_id: Some(run.id.clone()),
                status: "open".into(),
                reason_kind: "interrupted".into(),
                cause: "Sync was gracefully interrupted: Signal received: interrupt".into(),
                next_step: "Inspect the work directory.".into(),
                workdir_path: Some(run.workdir_path),
                backup_dir1: None,
                backup_dir2: None,
                log_path: None,
                orphan_pid: None,
                created_at: run.started_at,
                resolved_at: None,
                resolution_note: None,
            }),
        )
        .unwrap();
        drop(db);

        let mgr = SyncManager::open(config()).unwrap();
        let expected = if healthy {
            Readiness::Ready
        } else {
            Readiness::RecoveryRequired
        };
        assert_eq!(mgr.snapshot().mappings[0].readiness, expected);
        assert_eq!(
            mgr.inspect_recovery(id).unwrap().open_cases.len(),
            usize::from(!healthy)
        );
        mgr.shutdown().unwrap();
        let conn = rusqlite::Connection::open(env.state_dir.join("state.sqlite")).unwrap();
        let note: Option<String> = conn
            .query_row(
                "SELECT resolution_note FROM recovery_cases WHERE id = 'legacy-stop'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            note.as_deref(),
            healthy.then_some("Closed automatically: graceful stop, work folder healthy")
        );
    }
}

#[test]
fn reused_pid_with_different_start_time_is_not_trusted_on_restart() {
    let env = TestEnv::new();
    let launcher = Arc::new(FakeBisyncLauncher::new());
    launcher.push_script(FakeLaunchScript::default());

    let run_id_to_corrupt;
    let recorded_pid = 9999u32;
    let recorded_start = ProcessStartTime::UnixMicros(1_700_000_000_000_000);
    let reused_start = ProcessStartTime::UnixMicros(1_799_999_999_000_000);

    {
        let mut cfg = ManagerConfig::with_state_dir(&env.state_dir);
        cfg.launcher = launcher.clone();
        let mgr = SyncManager::open(cfg).unwrap();
        mgr.register_local_fixture_account("local-1", "Local Fixture")
            .unwrap();
        mgr.add_mapping(env.add_cmd()).unwrap();
        mgr.initialize(InitializeCommand {
            mapping_id: MappingId::new("research"),
            expected_direction: None,
        })
        .unwrap();
        mgr.wait_until_idle(Duration::from_secs(5)).unwrap();
        let runs = mgr.list_runs(&MappingId::new("research")).unwrap();
        run_id_to_corrupt = runs[0].id.clone();
        mgr.shutdown().unwrap();
    }

    // Insert an unfinished 'running' row with a recorded PID and start time, simulating an abrupt crash.
    {
        let store = SqliteStateStore::open(&env.state_dir.join("state.sqlite")).unwrap();
        let mapping = store
            .get_mapping(&MappingId::new("research"))
            .unwrap()
            .unwrap();
        let gen_id = mapping.active_generation_id.clone().unwrap();
        let generation = store.get_generation(&gen_id).unwrap().unwrap();
        let crashed_run = sync_manager::RunRecord {
            id: sync_core::RunId::new("crashed-run-reused-pid"),
            mapping_id: MappingId::new("research"),
            generation_id: gen_id,
            mode: "normal".to_string(),
            status: "running".to_string(),
            started_at: "2026-11-20T18:00:00Z".to_string(),
            finished_at: None,
            workdir_path: generation.workdir_path,
            backup_dir1: env.local_recovery.join("research/crashed-run-reused-pid"),
            backup_dir2: env
                .remote_recovery
                .join("crashed-run-reused-pid")
                .to_string_lossy()
                .into_owned(),
            run_dir: env.state_dir.join("runs/crashed-run-reused-pid"),
            log_path: env
                .state_dir
                .join("runs/crashed-run-reused-pid/output.ndjson"),
            child_pid: Some(recorded_pid),
            child_start_time: Some(recorded_start),
            child_executable: Some(PathBuf::from("/fake/rclone")),
            engine_version: Some("1.76.0".to_string()),
            engine_sha256: Some("0".repeat(64)),
            engine_platform: Some("osx-arm64".to_string()),
            exit_code: None,
            exit_signal: None,
            outcome_kind: None,
            outcome_detail: None,
            conflict_paths: Vec::new(),
            last_verified_phase: "spawned".to_string(),
            files_checked: 0,
            files_transferred: 0,
            first_sync_total_files: None,
            files_already_present: 0,
            first_sync_total_bytes: None,
            first_sync_bytes_copied: None,
            retry_not_before: None,
            bytes_transferred: 0,
            conflict_count: 0,
        };
        store.insert_run_start(&crashed_run).unwrap();
        let _ = run_id_to_corrupt;
    }

    // FakeProcessInspector reports the SAME PID AND SAME executable, changing ONLY start_time
    // so this test isolates the start-time check (managert3-review1 Medium follow-up).
    let inspector = Arc::new(FakeProcessInspector::new());
    inspector.set_process(
        recorded_pid,
        ProcessProbeResult::Live(LiveProcessInfo {
            pid: recorded_pid,
            start_time: Some(reused_start),
            executable: Some(PathBuf::from("/fake/rclone")),
        }),
    );

    let mut cfg = ManagerConfig::with_state_dir(&env.state_dir);
    cfg.launcher = launcher.clone();
    cfg.process_inspector = inspector;
    let mgr = SyncManager::open(cfg).unwrap();

    let snap = mgr.snapshot();
    assert_eq!(snap.mappings[0].readiness, Readiness::RecoveryRequired);
    assert_eq!(snap.mappings[0].execution, Execution::Interrupted);

    let report = mgr.inspect_recovery("research").unwrap();
    assert_eq!(report.open_cases.len(), 1);
    assert_eq!(report.open_cases[0].case.reason_kind, "interrupted");
    // Reused PID must NEVER be recorded as an active orphan PID!
    assert_eq!(report.open_cases[0].case.orphan_pid, None);

    let runs = mgr.list_runs(&MappingId::new("research")).unwrap();
    let reconciled = runs
        .iter()
        .find(|r| r.id.as_str() == "crashed-run-reused-pid")
        .unwrap();
    assert_eq!(reconciled.last_verified_phase, "reconciled_pid_reused");
    mgr.shutdown().unwrap();
}

#[test]
fn live_matching_orphan_is_detected_and_blocks_second_job() {
    let env = TestEnv::new();
    let selection = TestEnv::new();
    fs::write(selection.local_dir.join("note.txt"), "fixture").unwrap();
    let selection_id = MappingId::new("selection");
    let launcher = Arc::new(FakeBisyncLauncher::new());
    launcher.push_script(FakeLaunchScript::default());
    launcher.push_script(FakeLaunchScript::default());

    let orphan_pid = 7777u32;
    let orphan_start = ProcessStartTime::UnixMicros(1_700_000_123_456_789);
    let orphan_exe = PathBuf::from("/fake/rclone");

    {
        let mut cfg = ManagerConfig::with_state_dir(&env.state_dir);
        cfg.launcher = launcher.clone();
        let mgr = SyncManager::open(cfg).unwrap();
        mgr.register_local_fixture_account("local-1", "Local Fixture")
            .unwrap();
        mgr.add_mapping(env.add_cmd()).unwrap();
        mgr.initialize(InitializeCommand {
            mapping_id: MappingId::new("research"),
            expected_direction: None,
        })
        .unwrap();
        mgr.wait_until_idle(Duration::from_secs(5)).unwrap();
        mgr.add_mapping(
            AddMappingCommand::local_fixture(
                selection_id.as_str(),
                "local-1",
                "Data/Selection",
                &selection.local_dir,
                &selection.remote_dir,
                &selection.local_recovery,
                &selection.remote_recovery,
            )
            .unwrap(),
        )
        .unwrap();
        mgr.initialize(InitializeCommand {
            mapping_id: selection_id.clone(),
            expected_direction: None,
        })
        .unwrap();
        mgr.wait_until_idle(Duration::from_secs(15)).unwrap();
        mgr.shutdown().unwrap();
    }

    {
        let store = SqliteStateStore::open(&env.state_dir.join("state.sqlite")).unwrap();
        let mapping = store
            .get_mapping(&MappingId::new("research"))
            .unwrap()
            .unwrap();
        let gen_id = mapping.active_generation_id.clone().unwrap();
        let generation = store.get_generation(&gen_id).unwrap().unwrap();
        let orphan_run = sync_manager::RunRecord {
            id: sync_core::RunId::new("orphan-live-run"),
            mapping_id: MappingId::new("research"),
            generation_id: gen_id,
            mode: "normal".to_string(),
            status: "running".to_string(),
            started_at: "2026-11-20T18:05:00Z".to_string(),
            finished_at: None,
            workdir_path: generation.workdir_path,
            backup_dir1: env.local_recovery.join("research/orphan-live-run"),
            backup_dir2: env
                .remote_recovery
                .join("orphan-live-run")
                .to_string_lossy()
                .into_owned(),
            run_dir: env.state_dir.join("runs/orphan-live-run"),
            log_path: env.state_dir.join("runs/orphan-live-run/output.ndjson"),
            child_pid: Some(orphan_pid),
            child_start_time: Some(orphan_start),
            child_executable: Some(orphan_exe.clone()),
            engine_version: Some("1.76.0".to_string()),
            engine_sha256: Some("0".repeat(64)),
            engine_platform: Some("osx-arm64".to_string()),
            exit_code: None,
            exit_signal: None,
            outcome_kind: None,
            outcome_detail: None,
            conflict_paths: Vec::new(),
            last_verified_phase: "spawned".to_string(),
            files_checked: 0,
            files_transferred: 0,
            first_sync_total_files: None,
            files_already_present: 0,
            first_sync_total_bytes: None,
            first_sync_bytes_copied: None,
            retry_not_before: None,
            bytes_transferred: 0,
            conflict_count: 0,
        };
        store.insert_run_start(&orphan_run).unwrap();
    }

    let inspector = Arc::new(FakeProcessInspector::new());
    inspector.set_process(
        orphan_pid,
        ProcessProbeResult::Live(LiveProcessInfo {
            pid: orphan_pid,
            start_time: Some(orphan_start),
            executable: Some(orphan_exe),
        }),
    );

    let mut cfg = ManagerConfig::with_state_dir(&env.state_dir);
    cfg.launcher = launcher.clone();
    cfg.process_inspector = inspector;
    let mgr = SyncManager::open(cfg).unwrap();

    assert_eq!(
        mgr.snapshot().mappings[0].readiness,
        Readiness::RecoveryRequired
    );
    assert!(mgr.run_now("research").is_err());

    let report = mgr.inspect_recovery("research").unwrap();
    assert_eq!(report.open_cases.len(), 1);
    assert_eq!(report.open_cases[0].case.reason_kind, "orphan_running");
    assert_eq!(report.open_cases[0].case.orphan_pid, Some(orphan_pid));
    assert_eq!(report.open_cases[0].orphan_still_alive, Some(true));

    let preview = mgr
        .propose_filter_change(&selection_id, ["/archive.tmp".to_owned()].into())
        .unwrap();
    assert!(preview.preflight().direction.is_ok());
    let store = SqliteStateStore::open(&env.state_dir.join("state.sqlite")).unwrap();
    let before = store.get_mapping(&selection_id).unwrap().unwrap();
    let result = mgr.apply_filter_change(preview);
    assert!(
        matches!(&result, Err(ManagerError::ActiveJobConflict { active_mapping_id, .. })
            if active_mapping_id.as_str() == "research"),
        "expected a conflict with the live orphan, got {:?}",
        result.as_ref().map(|acceptance| &acceptance.outcome)
    );
    let after = store.get_mapping(&selection_id).unwrap().unwrap();
    assert_eq!(after.active_generation_id, before.active_generation_id);
    assert_eq!(after.exclusions, before.exclusions);
    assert_eq!(after.state, before.state);
    assert!(after.scheduling_enabled);
    assert_eq!(launcher.launched_plans().len(), 2);
    mgr.shutdown().unwrap();
}

#[test]
fn force_stop_terminates_active_child_and_leaves_mapping_ready() {
    let env = TestEnv::new();
    let launcher = Arc::new(FakeBisyncLauncher::new());
    launcher.push_script(FakeLaunchScript::default());
    launcher.push_script(FakeLaunchScript {
        identity: ChildIdentity {
            pid: 5555,
            start_time: Some(ProcessStartTime::UnixMicros(1_700_000_555_000_000)),
            executable: PathBuf::from("/fake/rclone"),
        },
        wait_for_stop: true,
        exit_status_on_force_stop: Some(ExitStatusInfo {
            code: None,
            signal: Some(9),
        }),
        ..Default::default()
    });

    let mut cfg = ManagerConfig::with_state_dir(&env.state_dir);
    cfg.launcher = launcher.clone();
    let mgr = SyncManager::open(cfg).unwrap();
    mgr.register_local_fixture_account("local-1", "Local Fixture")
        .unwrap();
    mgr.add_mapping(env.add_cmd()).unwrap();
    mgr.initialize(InitializeCommand {
        mapping_id: MappingId::new("research"),
        expected_direction: None,
    })
    .unwrap();
    mgr.wait_until_idle(Duration::from_secs(5)).unwrap();

    let snap_rx = mgr.subscribe_snapshots(16);
    mgr.run_now("research").unwrap();
    // Wait until snapshot reports Running.
    loop {
        let s = snap_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        if s.mappings[0].execution == Execution::Running {
            break;
        }
    }

    let ack = mgr.force_stop("research").unwrap();
    assert_eq!(ack.snapshot.mappings[0].readiness, Readiness::Ready);

    let finished = mgr.wait_until_idle(Duration::from_secs(5)).unwrap();
    assert_eq!(finished.mappings[0].execution, Execution::Idle);
    assert_eq!(
        finished.mappings[0].last_run_outcome,
        Some(sync_core::RunOutcome::Stopped)
    );
    assert!(
        mgr.inspect_recovery("research")
            .unwrap()
            .open_cases
            .is_empty()
    );
    assert_eq!(launcher.force_stop_calls(), 1);
    mgr.shutdown().unwrap();
}

#[test]
fn global_single_mutating_job_blocks_concurrent_init_and_serializes_runs() {
    let env = TestEnv::new();
    let local2 = env._tmp.path().join("local2");
    let remote2 = env._tmp.path().join("remote2");
    let local_rec2 = env._tmp.path().join("local_rec2");
    let remote_rec2 = env._tmp.path().join("remote_rec2");
    fs::create_dir_all(&local2).unwrap();
    fs::create_dir_all(&remote2).unwrap();
    fs::create_dir_all(&local_rec2).unwrap();
    fs::create_dir_all(&remote_rec2).unwrap();

    let launcher = Arc::new(FakeBisyncLauncher::new());
    // 1. Init mapping 1 succeeds.
    launcher.push_script(FakeLaunchScript::default());
    // 2. RunNow on mapping 1 stays running until stopped.
    launcher.push_script(FakeLaunchScript {
        wait_for_stop: true,
        exit_status_on_stop: Some(ExitStatusInfo {
            code: Some(0),
            signal: None,
        }),
        ..Default::default()
    });

    let mut cfg = ManagerConfig::with_state_dir(&env.state_dir);
    cfg.launcher = launcher.clone();
    let mgr = SyncManager::open(cfg).unwrap();
    mgr.register_local_fixture_account("local-1", "Local Fixture")
        .unwrap();
    mgr.add_mapping(env.add_cmd()).unwrap();
    mgr.add_mapping(
        AddMappingCommand::local_fixture(
            "family",
            "local-1",
            "Data/Family",
            &local2,
            &remote2,
            &local_rec2,
            &remote_rec2,
        )
        .unwrap(),
    )
    .unwrap();

    mgr.initialize(InitializeCommand {
        mapping_id: MappingId::new("research"),
        expected_direction: None,
    })
    .unwrap();
    mgr.wait_until_idle(Duration::from_secs(5)).unwrap();

    let snap_rx = mgr.subscribe_snapshots(16);
    mgr.run_now("research").unwrap();
    loop {
        let s = snap_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        if s.active_job_mapping_id.as_ref().map(|id| id.as_str()) == Some("research") {
            break;
        }
    }

    // Initializing a second mapping while the first is running must be rejected (§3).
    let err = mgr
        .initialize(InitializeCommand {
            mapping_id: MappingId::new("family"),
            expected_direction: None,
        })
        .unwrap_err();
    assert!(
        matches!(err, sync_manager::ManagerError::ActiveJobConflict { .. }),
        "expected ActiveJobConflict while another job is active, got {err:?}"
    );

    mgr.stop_run("research").unwrap();
    mgr.wait_until_idle(Duration::from_secs(5)).unwrap();
    assert_eq!(launcher.launched_plans().len(), 2);
    mgr.shutdown().unwrap();
}
