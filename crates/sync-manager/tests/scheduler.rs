use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use chrono::{TimeDelta, Utc};
use rclone_adapter::{ExitStatusInfo, RunMode};
use sync_core::{Execution, MappingId, Readiness, RunOutcome};
use sync_manager::{
    AddMappingCommand, FakeBisyncLauncher, FakeLaunchScript, FixedClock, InitializeCommand,
    LocalChangeWatcher, ManagerConfig, OsVolumeProbe, StatusSnapshot, SyncManager,
};
use tempfile::TempDir;

const DEADLINE: Duration = Duration::from_secs(120);

struct FakeWatcher {
    changes: mpsc::Receiver<BTreeSet<PathBuf>>,
    roots: mpsc::Sender<BTreeSet<PathBuf>>,
}

impl LocalChangeWatcher for FakeWatcher {
    fn set_roots(&mut self, roots: &BTreeSet<PathBuf>) {
        let _ = self.roots.send(roots.clone());
    }

    fn take_changed_roots(&mut self) -> BTreeSet<PathBuf> {
        self.changes.recv_timeout(DEADLINE).unwrap_or_default()
    }
}

struct Fixture {
    // Disconnect the artificial watcher before dropping the manager that joins it.
    changes: mpsc::Sender<BTreeSet<PathBuf>>,
    manager: SyncManager,
    roots: mpsc::Receiver<BTreeSet<PathBuf>>,
    launcher: Arc<FakeBisyncLauncher>,
    clock: Arc<FixedClock>,
    epoch: chrono::DateTime<Utc>,
    temp: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let epoch = "2026-01-01T00:00:00Z".parse().unwrap();
        let clock = Arc::new(FixedClock::new(epoch));
        let launcher = Arc::new(FakeBisyncLauncher::new());
        let mut config = ManagerConfig::with_state_dir(temp.path().join("state"));
        config.clock = clock.clone();
        config.launcher = launcher.clone();
        config.finder_heartbeat_interval = None;
        let (changes, changed_rx) = mpsc::channel();
        let (roots_tx, roots) = mpsc::channel();
        let manager = SyncManager::open_with_watcher(
            config,
            Arc::new(OsVolumeProbe),
            Box::new(FakeWatcher {
                changes: changed_rx,
                roots: roots_tx,
            }),
        )
        .unwrap();
        manager
            .register_local_fixture_account("local", "Local fixture")
            .unwrap();
        Self {
            changes,
            manager,
            roots,
            launcher,
            clock,
            epoch,
            temp,
        }
    }

    fn root(&self, id: &str) -> PathBuf {
        fs::canonicalize(self.temp.path())
            .unwrap()
            .join(id)
            .join("local")
    }

    fn add(&self, id: &str) {
        let base = self.temp.path().join(id);
        for part in ["local", "remote", "recovery", "remote-recovery"] {
            fs::create_dir_all(base.join(part)).unwrap();
        }
        fs::write(base.join("local/note.txt"), b"fixture").unwrap();
        self.manager
            .add_mapping(
                AddMappingCommand::local_fixture(
                    id,
                    "local",
                    format!("Data/{id}"),
                    base.join("local"),
                    base.join("remote"),
                    base.join("recovery"),
                    base.join("remote-recovery"),
                )
                .unwrap(),
            )
            .unwrap();
    }

    fn initialize(&self, id: &str) {
        self.launcher.push_script(FakeLaunchScript::default());
        self.manager
            .initialize(InitializeCommand {
                mapping_id: MappingId::new(id),
                expected_direction: None,
            })
            .unwrap();
        self.idle();
    }

    fn tick(&self, seconds: i64, changed: &[&Path]) -> BTreeSet<PathBuf> {
        self.clock.set(self.epoch + TimeDelta::seconds(seconds));
        self.changes
            .send(changed.iter().map(|path| path.to_path_buf()).collect())
            .unwrap();
        self.roots
            .recv_timeout(DEADLINE)
            .expect("scheduler processed the fake watcher turn")
    }

    fn idle(&self) -> Arc<StatusSnapshot> {
        self.manager.wait_until_idle(DEADLINE).unwrap()
    }

    fn hold_next_run(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (running, running_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        self.launcher.push_script(FakeLaunchScript {
            on_wait: Some(Arc::new(move || {
                running.send(()).unwrap();
                let _ = release_rx.lock().unwrap().recv_timeout(DEADLINE);
            })),
            ..Default::default()
        });
        (running_rx, release)
    }
}

#[test]
fn first_sync_renames_unsupported_local_characters() {
    let fx = Fixture::new();
    fx.add("notes");
    let root = fx.root("notes");
    fs::write(root.join("Meeting 10:30.txt"), b"meeting").unwrap();
    fx.initialize("notes");

    assert!(!root.join("Meeting 10:30.txt").exists());
    assert_eq!(
        fs::read(root.join("Meeting 10-30.txt")).unwrap(),
        b"meeting"
    );
    let history = fx
        .manager
        .name_rename_history(&MappingId::new("notes"))
        .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(
        history[0].renamed[0].label(),
        "Meeting 10:30.txt → Meeting 10-30.txt"
    );
}

#[test]
fn scheduled_sync_renames_unsupported_local_characters_before_launch() {
    let fx = Fixture::new();
    fx.add("notes");
    let root = fx.root("notes");
    fx.tick(0, &[]);
    fx.initialize("notes");
    fx.tick(1, &[]);

    fs::write(root.join("Meeting 10:30.txt"), b"meeting").unwrap();
    let (running, release) = fx.hold_next_run();
    fx.tick(601, &[]);
    running.recv_timeout(DEADLINE).unwrap();
    let still_present = root.join("Meeting 10:30.txt").exists();
    let renamed = fs::read(root.join("Meeting 10-30.txt"));
    release.send(()).unwrap();
    fx.idle();

    assert!(!still_present);
    assert_eq!(renamed.unwrap(), b"meeting");
    let history = fx
        .manager
        .name_rename_history(&MappingId::new("notes"))
        .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(
        history[0].renamed[0].label(),
        "Meeting 10:30.txt → Meeting 10-30.txt"
    );
}

#[test]
fn failed_name_change_does_not_stop_a_scheduled_sync_and_can_be_retried() {
    let fx = Fixture::new();
    fx.add("notes");
    let root = fx.root("notes");
    fx.tick(0, &[]);
    fx.initialize("notes");
    fx.tick(1, &[]);
    let stem = "a".repeat(250);
    let original = root.join(format!("{stem}:.txt"));
    let target = root.join(format!("{stem}-.txt"));
    fs::write(&original, b"original").unwrap();
    fs::write(&target, b"existing").unwrap();

    fx.launcher.push_script(FakeLaunchScript::default());
    fx.tick(601, &[]);
    assert_eq!(
        fx.idle().mappings[0].last_run_outcome,
        Some(RunOutcome::Success)
    );
    assert_eq!(fx.launcher.launched_plans().len(), 2);
    assert_eq!(fs::read(&original).unwrap(), b"original");
    assert_eq!(fs::read(&target).unwrap(), b"existing");
    let id = MappingId::new("notes");
    let history = fx.manager.name_rename_history(&id).unwrap();
    assert_eq!(history[0].failures.len(), 1);
    assert!(history[0].failures[0].contains("too long"));

    fs::remove_file(&target).unwrap();
    fx.launcher.push_script(FakeLaunchScript::default());
    fx.manager.run_now(id).unwrap();
    fx.idle();
    assert!(!original.exists());
    assert_eq!(fs::read(target).unwrap(), b"original");
}

#[test]
fn hints_coalesce_and_one_dirty_follow_up_respects_cooldown() {
    let fx = Fixture::new();
    fx.add("notes");
    let root = fx.root("notes");
    assert!(!fx.tick(0, &[&root]).contains(&root));
    fx.initialize("notes");
    assert!(fx.tick(1, &[]).contains(&root));

    for (second, hints) in [
        (12, &[][..]),
        (24, &[][..]),
        (25, &[root.as_path()][..]),
        (29, &[root.as_path()][..]),
        (30, &[][..]),
    ] {
        fx.tick(second, hints);
        assert_eq!(fx.launcher.launched_plans().len(), 1);
    }
    let (running, release) = fx.hold_next_run();
    fx.tick(31, &[]);
    running.recv_timeout(DEADLINE).unwrap();
    fx.tick(32, &[&root]);
    fx.tick(33, &[&root]);
    assert!(fx.manager.snapshot().queue_order.is_empty());
    release.send(()).unwrap();
    fx.idle();

    for second in [45, 57, 62] {
        fx.tick(second, &[]);
        assert_eq!(fx.launcher.launched_plans().len(), 2);
    }
    fx.launcher.push_script(FakeLaunchScript::default());
    fx.tick(63, &[]);
    assert_eq!(
        fx.idle().mappings[0].last_run_outcome,
        Some(RunOutcome::Success)
    );
    fx.tick(64, &[]);
    assert_eq!(fx.launcher.launched_plans().len(), 3);
}

#[test]
fn stopping_a_claimed_poll_before_spawn_restarts_the_interval() {
    let fx = Fixture::new();
    interrupt_claimed_poll(&fx, false);
    let snapshot = fx.idle();
    assert_eq!(
        snapshot.mappings[0].next_poll_at,
        Some(fx.epoch + TimeDelta::seconds(601))
    );

    fx.launcher.push_script(FakeLaunchScript::default());
    fx.tick(600, &[]);
    assert_eq!(
        fx.idle().mappings[0].last_run_outcome,
        Some(RunOutcome::Interrupted)
    );
    assert_eq!(fx.launcher.launched_plans().len(), 1);
    fx.tick(601, &[]);
    assert_eq!(
        fx.idle().mappings[0].last_run_outcome,
        Some(RunOutcome::Success)
    );
    assert_eq!(fx.launcher.launched_plans().len(), 2);
}

#[test]
fn resuming_after_a_force_stopped_poll_respects_the_hint_cooldown() {
    let fx = Fixture::new();
    interrupt_claimed_poll(&fx, true);
    assert_eq!(fx.idle().mappings[0].readiness, Readiness::RecoveryRequired);
    fx.manager.complete_recovery("notes", false).unwrap();
    let resumed = fx.manager.resume("notes").unwrap();
    assert_eq!(
        resumed.snapshot.mappings[0].next_poll_at,
        Some(fx.epoch + TimeDelta::seconds(601))
    );

    // Keep ticks within the wake threshold so they cannot replace Resume's hint.
    for second in [302, 314, 326, 330] {
        fx.tick(second, &[]);
        assert_eq!(
            fx.idle().mappings[0].last_run_outcome,
            Some(RunOutcome::Interrupted)
        );
        assert_eq!(fx.launcher.launched_plans().len(), 1);
    }
    fx.launcher.push_script(FakeLaunchScript::default());
    fx.tick(331, &[]);
    assert_eq!(
        fx.idle().mappings[0].last_run_outcome,
        Some(RunOutcome::Success)
    );
    assert_eq!(fx.launcher.launched_plans().len(), 2);
}

fn interrupt_claimed_poll(fx: &Fixture, force_stop: bool) {
    fx.add("notes");
    fx.initialize("notes");

    let (claimed, claimed_rx) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    fx.launcher.push_script(FakeLaunchScript {
        on_prepare: Some(Arc::new(move |_| {
            claimed.send(()).unwrap();
            let _ = release_rx.lock().unwrap().recv_timeout(DEADLINE);
        })),
        ..Default::default()
    });
    fx.tick(300, &[]);
    claimed_rx.recv_timeout(DEADLINE).unwrap();
    fx.clock.set(fx.epoch + TimeDelta::seconds(301));
    let stopped = if force_stop {
        fx.manager.force_stop("notes")
    } else {
        fx.manager.stop_run("notes")
    };
    release.send(()).unwrap();
    stopped.unwrap();
    let snapshot = fx.idle();
    assert_eq!(
        snapshot.mappings[0].last_run_outcome,
        Some(RunOutcome::Interrupted)
    );
    assert_eq!(fx.launcher.launched_plans().len(), 1);
}

#[test]
fn sync_now_promotes_one_entry_and_global_pause_leaves_manual_jobs_alone() {
    let fx = Fixture::new();
    for id in ["alpha", "bravo", "charlie", "delta"] {
        fx.add(id);
        fx.initialize(id);
    }
    let (running, release) = fx.hold_next_run();
    fx.manager.run_now("alpha").unwrap();
    running.recv_timeout(DEADLINE).unwrap();
    fx.tick(300, &[]);
    fx.tick(301, &[]);
    let ids = |ids: &[&str]| ids.iter().map(|id| MappingId::new(*id)).collect::<Vec<_>>();
    assert_eq!(
        fx.manager.snapshot().queue_order,
        ids(&["bravo", "charlie", "delta"])
    );
    let promoted = fx.manager.run_now("delta").unwrap();
    assert_eq!(
        promoted.snapshot.queue_order,
        ids(&["delta", "bravo", "charlie"])
    );
    fx.manager.set_scheduling_paused(true).unwrap();
    fx.manager.pause("bravo").unwrap();
    fx.launcher.push_script(FakeLaunchScript::default());
    release.send(()).unwrap();
    fx.idle();
    assert_eq!(fx.launcher.launched_plans().len(), 6);
    assert_eq!(fx.launcher.launched_plans()[5].path1, fx.root("delta"));
    fx.tick(310, &[&fx.root("bravo"), &fx.root("charlie")]);
    fx.manager.set_scheduling_paused(false).unwrap();
    fx.launcher.push_script(FakeLaunchScript::default());
    fx.tick(311, &[]);
    let snapshot = fx.idle();
    assert_eq!(fx.launcher.launched_plans()[6].path1, fx.root("charlie"));
    assert_eq!(snapshot.mappings[1].intent, sync_core::Intent::Paused);
}

#[test]
fn retry_backoff_is_bounded_and_wake_revalidates_roots() {
    let fx = Fixture::new();
    fx.add("notes");
    fx.initialize("notes");
    let initial = fx.manager.snapshot();
    assert_eq!(
        initial.mappings[0].next_poll_at,
        Some(fx.epoch + TimeDelta::seconds(300))
    );
    assert_eq!(initial.mappings[0].retry_at, None);

    fx.launcher.push_script(FakeLaunchScript {
        exit_status: ExitStatusInfo {
            code: Some(5),
            signal: None,
        },
        ..Default::default()
    });
    fx.manager.run_now("notes").unwrap();
    assert_eq!(
        fx.idle().mappings[0].last_run_outcome,
        Some(RunOutcome::RetryableFailure)
    );
    let failed = fx.manager.snapshot();
    let retry_at = failed.mappings[0].retry_at.unwrap();
    assert!((30..=36).contains(&(retry_at - fx.epoch).num_seconds()));
    assert_eq!(failed.mappings[0].next_poll_at, None);
    fx.tick(1, &[&fx.root("notes")]);
    fx.manager.notify_environment_changed();
    fx.tick(29, &[]);
    assert_eq!(fx.launcher.launched_plans().len(), 2);
    fx.launcher.push_script(FakeLaunchScript::default());
    fx.tick(37, &[]);
    assert_eq!(
        fx.idle().mappings[0].last_run_outcome,
        Some(RunOutcome::Success)
    );

    // Establish the cooldown without reaching the normal remote polling deadline.
    fx.tick(50, &[]);
    fx.tick(63, &[]);
    fx.tick(67, &[]);
    fs::remove_file(fx.root("notes").join(sync_core::ACCESS_MARKER_FILENAME)).unwrap();
    fx.manager.notify_environment_changed();
    fx.tick(69, &[]);
    let snapshot = fx.idle();
    assert_eq!(snapshot.mappings[0].readiness, Readiness::EndpointChanged);
    assert_eq!(snapshot.mappings[0].execution, Execution::Idle);
    fx.tick(400, &[]);
    assert_eq!(fx.launcher.launched_plans().len(), 3);
    assert_eq!(fx.launcher.launched_plans()[2].mode, RunMode::Normal);
}

#[test]
fn bandwidth_preference_is_captured_when_a_queued_run_starts() {
    let fx = Fixture::new();
    fx.add("first");
    fx.initialize("first");
    fx.add("second");
    fx.initialize("second");

    let manager = &fx.manager;
    assert_eq!(manager.snapshot().bandwidth_limit_mib_s, None);
    manager.set_bandwidth_limit(Some(25)).unwrap();
    for invalid in [0, 1001, u32::MAX] {
        let error = manager.set_bandwidth_limit(Some(invalid)).unwrap_err();
        assert!(error.cause().contains("1 to 1000 MiB/s"));
        assert_eq!(manager.snapshot().bandwidth_limit_mib_s, Some(25));
    }
    let (running, release) = fx.hold_next_run();
    manager.run_now("first").unwrap();
    running.recv_timeout(DEADLINE).unwrap();
    fx.launcher.push_script(FakeLaunchScript::default());
    let queued = manager.run_now("second").unwrap().snapshot;
    assert_eq!(queued.queue_order, vec![MappingId::new("second")]);
    let updated = manager.set_bandwidth_limit(Some(80)).unwrap().snapshot;
    assert_eq!(updated.bandwidth_limit_mib_s, Some(80));
    assert_eq!(updated.active_bandwidth_limit_mib_s, Some(25));
    release.send(()).unwrap();
    fx.idle();
    let launched = fx.launcher.launched_plans();
    assert_eq!(launched[2].bandwidth_limit_mib_s, Some(25));
    assert_eq!(launched[3].bandwidth_limit_mib_s, Some(80));
    assert_eq!(
        manager
            .set_bandwidth_limit(None)
            .unwrap()
            .snapshot
            .bandwidth_limit_mib_s,
        None
    );
}
