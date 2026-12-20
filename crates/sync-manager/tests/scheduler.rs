use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use chrono::{TimeDelta, Utc};
use rclone_adapter::{ExitStatusInfo, InitPreference, OutputLine, RunMode, StreamKind};
use sync_core::{Execution, MappingId, ObservedEvent, Readiness, RunOutcome, apply_event};
use sync_manager::{
    AddMappingCommand, FakeBisyncLauncher, FakeLaunchScript, FixedClock, InitializeCommand,
    LocalChangeWatcher, ManagerConfig, OsVolumeProbe, RecoveryCaseRecord, SqliteStateStore,
    StatusSnapshot, SyncManager,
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
        let fixture = Self::open(temp, epoch, clock, launcher);
        fixture
            .manager
            .register_local_fixture_account("local", "Local fixture")
            .unwrap();
        fixture
    }

    fn open(
        temp: TempDir,
        epoch: chrono::DateTime<Utc>,
        clock: Arc<FixedClock>,
        launcher: Arc<FakeBisyncLauncher>,
    ) -> Self {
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
        let mut mapping = AddMappingCommand::local_fixture(
            id,
            "local",
            format!("Data/{id}"),
            base.join("local"),
            base.join("remote"),
            base.join("recovery"),
            base.join("remote-recovery"),
        )
        .unwrap();
        mapping.schedule_interval = Duration::from_secs(300);
        self.manager.add_mapping(mapping).unwrap();
    }

    fn initialize(&self, id: &str) {
        self.launcher.push_script(FakeLaunchScript {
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
fn stopped_normal_run_continues_on_schedule_unless_paused() {
    for paused in [false, true] {
        let fx = Fixture::new();
        fx.add("notes");
        fx.initialize("notes");
        let (running, running_rx) = mpsc::channel();
        fx.launcher.push_script(FakeLaunchScript {
            wait_for_stop: true,
            lines: [
                "Signal received: interrupt",
                "Graceful shutdown completed successfully.",
            ]
            .map(|msg| rclone_adapter::OutputLine {
                stream: rclone_adapter::StreamKind::Stderr,
                truncated: false,
                text: serde_json::json!({"level":"notice", "msg":msg}).to_string(),
            })
            .to_vec(),
            on_wait: Some(Arc::new(move || running.send(()).unwrap())),
            ..Default::default()
        });
        fx.manager.run_now("notes").unwrap();
        running_rx.recv_timeout(DEADLINE).unwrap();
        if paused {
            fx.manager.pause("notes").unwrap();
        } else {
            fx.manager.stop_run("notes").unwrap();
        }
        let mapping = &fx.idle().mappings[0];
        assert_eq!(mapping.readiness, Readiness::Ready);
        assert_eq!(mapping.counters.open_recovery_cases, 0);
        assert_eq!(
            fx.manager.list_runs(&MappingId::new("notes")).unwrap()[0]
                .outcome_kind
                .as_deref(),
            Some("stopped")
        );
        fx.launcher.push_script(FakeLaunchScript::default());
        fx.tick(300, &[]);
        fx.idle();
        assert_eq!(
            fx.launcher.launched_plans().len(),
            if paused { 2 } else { 3 }
        );
        if !paused {
            assert_eq!(fx.launcher.launched_plans()[2].mode, RunMode::Normal);
        }
    }
}

#[test]
fn stopped_first_sync_continues_at_the_next_poll() {
    let fx = Fixture::new();
    fx.add("notes");
    let (running, running_rx) = mpsc::channel();
    fx.launcher.push_script(FakeLaunchScript {
        wait_for_stop: true,
        on_wait: Some(Arc::new(move || running.send(()).unwrap())),
        ..Default::default()
    });
    fx.manager
        .initialize(InitializeCommand {
            mapping_id: MappingId::new("notes"),
            expected_direction: None,
        })
        .unwrap();
    running_rx.recv_timeout(DEADLINE).unwrap();
    fx.manager.force_stop("notes").unwrap();
    let mapping = &fx.idle().mappings[0];
    assert_eq!(mapping.readiness, Readiness::NeedsInitialization);
    assert_eq!(mapping.counters.open_recovery_cases, 0);
    assert_eq!(
        mapping.next_poll_at,
        Some(fx.epoch + TimeDelta::seconds(300))
    );
    fx.launcher.push_script(FakeLaunchScript::default());
    fx.tick(299, &[]);
    assert_eq!(fx.launcher.launched_plans().len(), 1);
    fx.tick(300, &[]);
    assert_eq!(fx.idle().mappings[0].readiness, Readiness::Ready);
    let plans = fx.launcher.launched_plans();
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[0].mode, plans[1].mode);
    assert_eq!(plans[0].workdir, plans[1].workdir);
}

fn upload_limit_script(
    on_spawn: Option<sync_manager::launcher::SpawnCallback>,
) -> FakeLaunchScript {
    FakeLaunchScript {
        on_spawn,
        exit_status: ExitStatusInfo {
            code: Some(7),
            signal: None,
        },
        lines: vec![OutputLine {
            stream: StreamKind::Stderr,
            truncated: false,
            text: serde_json::json!({
                "level": "error",
                "time": "2026-01-01T00:00:00Z",
                "object": "note.txt",
                "msg": "Failed to copy: googleapi: Error 403: User rate limit exceeded., userRateLimitExceeded"
            })
            .to_string(),
        }],
        ..Default::default()
    }
}

#[test]
fn first_sync_upload_limit_resumes_only_after_the_deadline_or_continue_now() {
    for continue_now in [false, true] {
        let fx = Fixture::new();
        fx.add("notes");
        let root = fx.root("notes");
        let copied = root.parent().unwrap().join("remote/first.txt");
        fs::write(root.join("first.txt"), b"already copied").unwrap();
        let copied_on_first_attempt = copied.clone();
        fx.launcher
            .push_script(upload_limit_script(Some(Arc::new(move |plan| {
                let source = plan.path1.join("first.txt");
                fs::copy(&source, &copied_on_first_attempt).unwrap();
                fs::File::options()
                    .write(true)
                    .open(&copied_on_first_attempt)
                    .unwrap()
                    .set_modified(fs::metadata(source).unwrap().modified().unwrap())
                    .unwrap();
            }))));
        fx.manager
            .initialize(InitializeCommand {
                mapping_id: MappingId::new("notes"),
                expected_direction: Some(InitPreference::Path1),
            })
            .unwrap();

        let paused = fx.idle();
        let run = fx
            .manager
            .list_runs(&MappingId::new("notes"))
            .unwrap()
            .remove(0);
        assert_eq!(run.outcome_kind.as_deref(), Some("drive_upload_limit"));
        assert_eq!(paused.mappings[0].readiness, Readiness::NeedsInitialization);
        assert_eq!(paused.mappings[0].counters.open_recovery_cases, 0);
        assert_eq!(
            paused.mappings[0].retry_at,
            Some(fx.epoch + TimeDelta::days(1))
        );
        assert_eq!(
            paused.mappings[0].upload_limit_resume_at,
            Some(fx.epoch + TimeDelta::days(1))
        );
        assert_eq!(
            paused.mappings[0].first_sync_progress,
            Some(sync_manager::FirstSyncProgress {
                files_copied: 1,
                total_files: Some(2),
                bytes_copied: Some(14),
                total_bytes: Some(21),
            })
        );
        assert_eq!(
            paused.mappings[0].status_text,
            "Paused — Google Drive daily upload limit"
        );
        let file_before = fs::metadata(&copied).unwrap().modified().unwrap();

        fx.tick(86_399, &[]);
        assert_eq!(fx.launcher.launched_plans().len(), 1);
        fx.launcher.push_script(FakeLaunchScript::default());
        if continue_now {
            fx.manager.set_scheduling_paused(true).unwrap();
            fx.tick(86_400, &[]);
            assert_eq!(fx.launcher.launched_plans().len(), 1);
            assert_eq!(fx.manager.snapshot().mappings[0].retry_at, None);
            fx.manager.resume_first_sync("notes").unwrap();
        } else {
            fx.tick(86_400, &[]);
        }
        assert_eq!(fx.idle().mappings[0].readiness, Readiness::Ready);
        let plans = fx.launcher.launched_plans();
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].mode, RunMode::Initialize(InitPreference::Path1));
        assert_eq!(plans[0].mode, plans[1].mode);
        assert_eq!(plans[0].workdir, plans[1].workdir);
        assert_eq!(fs::read(&copied).unwrap(), b"already copied");
        assert_eq!(
            fs::metadata(copied).unwrap().modified().unwrap(),
            file_before
        );
    }
}

#[test]
fn retryable_first_sync_resumes_with_backoff_in_the_original_direction() {
    let fx = Fixture::new();
    fx.add("notes");
    let root = fx.root("notes");
    fs::rename(
        root.join("note.txt"),
        root.parent().unwrap().join("remote/note.txt"),
    )
    .unwrap();
    fx.launcher.push_script(FakeLaunchScript {
        wait_for_stop: true,
        lines: vec![OutputLine {
            stream: StreamKind::Stderr,
            text: serde_json::json!({
                "level": "error",
                "msg": "Failed to copy: dial tcp: lookup www.googleapis.com: no such host"
            })
            .to_string(),
            truncated: false,
        }],
        ..Default::default()
    });
    fx.manager
        .initialize(InitializeCommand {
            mapping_id: MappingId::new("notes"),
            expected_direction: Some(InitPreference::Path2),
        })
        .unwrap();
    let paused = fx.manager.wait_until_idle(Duration::from_secs(5)).unwrap();
    assert_eq!(fx.launcher.stop_calls(), 1);
    let run_id = paused.mappings[0].last_run_id.as_ref().unwrap();
    let run = fx.manager.get_run(run_id).unwrap().unwrap();
    assert_eq!(run.outcome_kind.as_deref(), Some("network_lost"));
    assert_eq!(
        paused.mappings[0]
            .stopped_first_sync
            .as_ref()
            .unwrap()
            .cause
            .as_deref(),
        Some("Network lost. Check your connection to Google Drive.")
    );
    let retry_at = paused.mappings[0]
        .retry_at
        .expect("first sync retry deadline");
    assert!((30..=36).contains(&(retry_at - fx.epoch).num_seconds()));
    assert_eq!(paused.mappings[0].readiness, Readiness::NeedsInitialization);
    fx.tick(29, &[]);
    assert_eq!(fx.launcher.launched_plans().len(), 1);
    fx.launcher.push_script(FakeLaunchScript::default());
    fx.tick(36, &[]);
    assert_eq!(fx.idle().mappings[0].readiness, Readiness::Ready);
    let plans = fx.launcher.launched_plans();
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[0].mode, RunMode::Initialize(InitPreference::Path2));
    assert_eq!(plans[0].mode, plans[1].mode);
    assert_eq!(plans[0].workdir, plans[1].workdir);
}

#[test]
fn regular_bisync_retries_after_network_loss_with_intact_workdir() {
    let fx = Fixture::new();
    fx.add("notes");
    fx.initialize("notes");
    fx.launcher.push_script(FakeLaunchScript {
        wait_for_stop: true,
        lines: vec![OutputLine {
            stream: StreamKind::Stderr,
            text: serde_json::json!({
                "level": "error",
                "msg": "Failed to copy: dial tcp: lookup www.googleapis.com: no such host"
            })
            .to_string(),
            truncated: false,
        }],
        ..Default::default()
    });
    fx.manager.run_now("notes").unwrap();

    let stopped = fx.manager.wait_until_idle(Duration::from_secs(5)).unwrap();
    let mapping = &stopped.mappings[0];
    assert_eq!(fx.launcher.stop_calls(), 1);
    assert_eq!(mapping.readiness, Readiness::Ready);
    assert_eq!(mapping.last_run_outcome, Some(RunOutcome::RetryableFailure));
    let run = fx
        .manager
        .get_run(mapping.last_run_id.as_ref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(run.outcome_kind.as_deref(), Some("network_lost"));
    let retry_at = mapping.retry_at.expect("regular bisync retry deadline");
    assert!((30..=36).contains(&(retry_at - fx.epoch).num_seconds()));

    fx.tick(29, &[]);
    assert_eq!(fx.launcher.launched_plans().len(), 2);
    fx.launcher.push_script(FakeLaunchScript::default());
    fx.tick(37, &[]);
    let retried = fx.idle();
    assert_eq!(
        retried.mappings[0].last_run_outcome,
        Some(RunOutcome::Success)
    );
    assert_eq!(retried.mappings[0].retry_at, None);
    let plans = fx.launcher.launched_plans();
    assert_eq!(plans.len(), 3);
    assert_eq!(plans[1].mode, RunMode::Normal);
    assert_eq!(plans[2].mode, RunMode::Normal);
    assert_eq!(plans[0].workdir, plans[1].workdir);
    assert_eq!(plans[1].workdir, plans[2].workdir);
}

#[test]
fn drive_401_stops_bisync_and_requires_sign_in() {
    for first_sync in [true, false] {
        let fx = Fixture::new();
        fx.add("notes");
        if !first_sync {
            fx.initialize("notes");
        }
        fx.launcher.push_script(FakeLaunchScript {
            wait_for_stop: true,
            lines: vec![OutputLine {
                stream: StreamKind::Stderr,
                text: serde_json::json!({
                    "level": "error",
                    "msg": "Failed to copy: googleapi: Error 401: Invalid Credentials"
                })
                .to_string(),
                truncated: false,
            }],
            ..Default::default()
        });
        if first_sync {
            fx.manager
                .initialize(InitializeCommand {
                    mapping_id: MappingId::new("notes"),
                    expected_direction: None,
                })
                .unwrap();
        } else {
            fx.manager.run_now("notes").unwrap();
        }
        let held = fx.manager.wait_until_idle(Duration::from_secs(5)).unwrap();
        assert_eq!(fx.launcher.stop_calls(), 1);
        assert_eq!(
            held.mappings[0].readiness,
            Readiness::AuthenticationRequired
        );
        assert!(held.mappings[0].retry_at.is_none());
        let run_id = held.mappings[0].last_run_id.as_ref().unwrap();
        let run = fx.manager.get_run(run_id).unwrap().unwrap();
        assert_eq!(run.outcome_kind.as_deref(), Some("auth_failure"));
    }
}

#[test]
fn manual_first_sync_retries_keep_the_active_quota_window_after_restart() {
    let fx = Fixture::new();
    fx.add("notes");
    let id = MappingId::new("notes");
    fx.launcher.push_script(upload_limit_script(None));
    fx.manager
        .initialize(InitializeCommand {
            mapping_id: id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
    let due = Some(fx.epoch + TimeDelta::days(1));
    assert_eq!(fx.idle().mappings[0].retry_at, due);

    fx.tick(300, &[]);
    fx.launcher.push_script(upload_limit_script(None));
    fx.manager.resume_first_sync(id.clone()).unwrap();
    assert_eq!(fx.idle().mappings[0].retry_at, due);
    fx.tick(600, &[]);
    fx.launcher.push_script(FakeLaunchScript {
        exit_status: ExitStatusInfo {
            code: Some(5),
            signal: None,
        },
        ..Default::default()
    });
    fx.manager.resume_first_sync(id.clone()).unwrap();
    assert_eq!(fx.idle().mappings[0].retry_at, due);

    let Fixture {
        changes,
        manager,
        clock,
        epoch,
        temp,
        launcher,
        ..
    } = fx;
    drop(changes);
    manager.shutdown().unwrap();
    let fx = Fixture::open(temp, epoch, clock, launcher);
    assert_eq!(fx.manager.snapshot().mappings[0].retry_at, due);
    assert_eq!(
        fx.manager.snapshot().mappings[0].upload_limit_resume_at,
        due
    );
    fx.tick(86_399, &[]);
    assert_eq!(fx.launcher.launched_plans().len(), 3);

    // A later, unsuccessful attempt begins a distinct daily quota window.
    fx.launcher.push_script(upload_limit_script(None));
    fx.tick(86_400, &[]);
    let later_due = Some(fx.epoch + TimeDelta::days(2));
    assert_eq!(fx.idle().mappings[0].retry_at, later_due);
    assert_eq!(fx.launcher.launched_plans().len(), 4);
}

#[test]
fn upgrade_reclassifies_only_the_first_sync_hold_with_upload_limit_evidence() {
    for (has_evidence, other_hold) in [(true, false), (false, false), (true, true)] {
        let fx = Fixture::new();
        fx.add("notes");
        let mut script = upload_limit_script(None);
        let mut quota: serde_json::Value = serde_json::from_str(&script.lines[0].text).unwrap();
        quota["time"] = "2025-12-31T19:00:05-05:00".into();
        quota["source"] = "operations/copy.go:354".into();
        let stderr = |text: String| OutputLine {
            stream: StreamKind::Stderr,
            text,
            truncated: false,
        };
        let noise = serde_json::json!({"level": "info", "msg": "x".repeat(2100)}).to_string();
        script.lines = vec![stderr(noise); 2200];
        script.lines.push(stderr(
            "2025/12/31 19:00:01 ERROR : Earlier copy attempt failed".into(),
        ));
        script.lines.push(OutputLine {
            stream: StreamKind::Stdout,
            text: if has_evidence {
                "worker output".into()
            } else {
                serde_json::json!({"stream": "stdout", "raw": quota.to_string(), "truncated": true})
                    .to_string()
            },
            truncated: false,
        });
        if has_evidence {
            script.lines.push(stderr(quota.to_string()));
            script.lines.push(stderr(serde_json::json!({
                "level": "error",
                "msg": "\u{1b}[31mBisync critical error: googleapi: Error 403: User rate limit exceeded.\u{1b}[0m",
            }).to_string()));
            script.lines.push(stderr(
                serde_json::json!({
                    "level": "error",
                    "msg": "Bisync aborted. Must run --resync to recover.",
                })
                .to_string(),
            ));
        } else {
            quota["stream"] = "stdout".into();
            script.lines.push(OutputLine {
                stream: StreamKind::Stdout,
                text: quota.to_string(),
                truncated: false,
            });
            script.exit_status.code = Some(5);
        }
        script.lines.push(stderr(
            serde_json::json!({"level": "notice", "msg": "Done"}).to_string(),
        ));
        let finish = fx.epoch + TimeDelta::minutes(1);
        let clock = fx.clock.clone();
        script.on_wait = Some(Arc::new(move || clock.set(finish)));
        fx.launcher.push_script(script);
        let id = MappingId::new("notes");
        fx.manager
            .initialize(InitializeCommand {
                mapping_id: id.clone(),
                expected_direction: Some(InitPreference::Path1),
            })
            .unwrap();
        assert_eq!(
            fx.idle().mappings[0].readiness,
            Readiness::NeedsInitialization
        );
        let mut run = fx.manager.list_runs(&id).unwrap().remove(0);
        let Fixture {
            changes,
            manager,
            clock,
            epoch,
            temp,
            launcher,
            ..
        } = fx;
        drop(changes);
        manager.shutdown().unwrap();

        // The production finalizer wrote this log through format_ndjson_line.
        let saved = fs::read_to_string(&run.log_path).unwrap();
        assert!(saved.lines().count() > 1800);
        assert!(saved.contains("\"raw\":\"2025/12/31 19:00:01 ERROR"));
        assert!(saved.contains("\"stream\":\"stdout\""));
        if has_evidence {
            assert!(saved.lines().any(
                |line| line.contains("\"source\":\"operations/copy.go:354\"")
                    && !line.contains("\"raw\"")
            ));
            assert!(saved.contains("\\u001b[31mBisync critical error"));
        }
        let marker: serde_json::Value =
            serde_json::from_str(saved.lines().last().unwrap()).unwrap();
        assert_eq!(marker["stream"], "manager");
        assert_eq!(marker["warning"], "output_buffer_truncated");

        let db_path = temp.path().join("state/state.sqlite");
        {
            let mut store = SqliteStateStore::open(&db_path).unwrap();
            let mut mapping = store.get_mapping(&id).unwrap().unwrap();
            mapping.state = apply_event(
                mapping.state,
                ObservedEvent::RunFinished(RunOutcome::UnknownFailure),
            )
            .state;
            mapping.last_run_outcome = Some(RunOutcome::UnknownFailure);
            mapping.last_run_summary_text = Some("Diagnostic capture incomplete".into());
            run.outcome_kind = Some("incomplete_diagnosis".into());
            run.outcome_detail = mapping.last_run_summary_text.clone();
            store
                .commit_run_terminal(
                    &run,
                    Some(&mapping),
                    Some(&RecoveryCaseRecord {
                        id: "incomplete-case".into(),
                        mapping_id: id.clone(),
                        run_id: Some(run.id.clone()),
                        status: "open".into(),
                        reason_kind: "incomplete_diagnosis".into(),
                        cause: "Diagnostic capture incomplete".into(),
                        next_step: "Review the saved output".into(),
                        workdir_path: Some(run.workdir_path.clone()),
                        backup_dir1: Some(run.backup_dir1.clone()),
                        backup_dir2: Some(run.backup_dir2.clone()),
                        log_path: Some(run.log_path.clone()),
                        orphan_pid: None,
                        created_at: finish.to_rfc3339(),
                        resolved_at: None,
                        resolution_note: None,
                    }),
                )
                .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "ALTER TABLE runs DROP COLUMN first_sync_total_bytes;
                 ALTER TABLE runs DROP COLUMN first_sync_bytes_copied;
                 ALTER TABLE runs DROP COLUMN retry_not_before;
                 ALTER TABLE runs DROP COLUMN admission_cause;
                 DELETE FROM schema_migrations WHERE version >= 12;",
            )
            .unwrap();
            if other_hold {
                conn.execute(
                    "INSERT INTO recovery_cases (id, mapping_id, status, reason_kind, cause, next_step, created_at)
                     VALUES ('other-hold', ?1, 'open', 'critical_error', 'Other hold', 'Review hold', '2026-01-01T00:00:00Z')",
                    [id.as_str()],
                )
                .unwrap();
            }
        }
        let fx = Fixture::open(temp, epoch, clock, launcher);
        let snapshot = fx.manager.snapshot();
        let mapping = &snapshot.mappings[0];
        let reopened = fx.manager.get_run(&run.id).unwrap().unwrap();
        let reclassified = has_evidence && !other_hold;
        assert_eq!(
            reopened.outcome_kind.as_deref(),
            Some(if reclassified {
                "drive_upload_limit"
            } else {
                "incomplete_diagnosis"
            })
        );
        assert_eq!(mapping.last_run_id.as_ref(), Some(&run.id));
        assert_eq!(
            mapping.counters.open_recovery_cases,
            u64::from(!reclassified) + u64::from(other_hold)
        );
        assert_eq!(
            mapping.retry_at,
            reclassified.then(|| epoch + TimeDelta::days(1) + TimeDelta::seconds(5))
        );
        if reclassified {
            assert_eq!(mapping.readiness, Readiness::NeedsInitialization);
            fx.launcher.push_script(FakeLaunchScript::default());
            fx.manager.resume_first_sync("notes").unwrap();
            assert_eq!(fx.idle().mappings[0].readiness, Readiness::Ready);
        } else {
            assert_eq!(mapping.readiness, Readiness::RecoveryRequired);
        }
    }
}

#[test]
fn normal_continuation_accepts_old_listings_and_preserves_an_unowned_lock() {
    for unowned_lock in [false, true] {
        let fx = Fixture::new();
        fx.add("notes");
        fx.initialize("notes");
        let dir = &fx.launcher.launched_plans()[0].workdir;
        let listing = |side: &str, suffix: &str| dir.join(format!("fixture.{side}.lst{suffix}"));
        for side in ["path1", "path2"] {
            assert!(!listing(side, "-old").exists());
        }
        let (running, running_rx) = mpsc::channel();
        fx.launcher.push_script(FakeLaunchScript {
            wait_for_stop: true,
            on_wait: Some(Arc::new(move || running.send(()).unwrap())),
            ..Default::default()
        });
        fx.manager.run_now("notes").unwrap();
        running_rx.recv_timeout(DEADLINE).unwrap();
        let session = dir.join("fixture");
        let lock = session.with_extension("lck");
        for side in ["path1", "path2"] {
            // rclone can retire both listings before writing its first backup.
            fs::rename(listing(side, ""), listing(side, "-err")).unwrap();
        }
        if unowned_lock {
            fs::write(
                &lock,
                serde_json::json!({ "PID": "1", "Session": session }).to_string(),
            )
            .unwrap();
        }

        fx.manager.force_stop("notes").unwrap();
        let stopped = fx.idle();
        for side in ["path1", "path2"] {
            assert_eq!(
                fs::read(listing(side, "-old")).expect("baseline was backed up before launch"),
                fs::read(listing(side, "-err")).unwrap(),
            );
        }
        assert_eq!(
            stopped.mappings[0].last_run_outcome,
            Some(RunOutcome::Stopped)
        );
        assert_eq!(stopped.mappings[0].counters.open_recovery_cases, 0);
        fx.launcher.push_script(FakeLaunchScript::default());
        fx.tick(300, &[]);
        let outcome = fx.idle();
        if unowned_lock {
            assert!(lock.is_file());
            assert_eq!(fx.launcher.launched_plans().len(), 2);
            assert_eq!(outcome.mappings[0].readiness, Readiness::RecoveryRequired);
            assert_eq!(
                fx.manager.inspect_recovery("notes").unwrap().open_cases[0]
                    .case
                    .reason_kind,
                "continuation_failed"
            );
        } else {
            assert_eq!(fx.launcher.launched_plans().len(), 3);
            assert_eq!(
                outcome.mappings[0].last_run_outcome,
                Some(RunOutcome::Success)
            );
        }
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
        (48, &[][..]),
    ] {
        fx.tick(second, hints);
        assert_eq!(fx.launcher.launched_plans().len(), 1);
    }
    let (running, release) = fx.hold_next_run();
    fx.tick(49, &[]);
    running.recv_timeout(DEADLINE).unwrap();
    fx.tick(50, &[&root]);
    fx.tick(51, &[&root]);
    assert!(fx.manager.snapshot().queue_order.is_empty());
    release.send(()).unwrap();
    fx.idle();

    for second in [63, 71, 80] {
        fx.tick(second, &[]);
        assert_eq!(fx.launcher.launched_plans().len(), 2);
    }
    fx.launcher.push_script(FakeLaunchScript::default());
    fx.tick(81, &[]);
    assert_eq!(
        fx.idle().mappings[0].last_run_outcome,
        Some(RunOutcome::Success)
    );
    fx.tick(82, &[]);
    assert_eq!(fx.launcher.launched_plans().len(), 3);
}

#[test]
fn continuous_local_hints_are_capped_and_manual_sync_bypasses_the_wait() {
    let fx = Fixture::new();
    fx.add("notes");
    fx.initialize("notes");
    let root = fx.root("notes");
    fx.tick(1, &[]);
    fx.tick(10, &[&root]);
    fx.launcher.push_script(FakeLaunchScript::default());
    fx.manager.run_now("notes").unwrap();
    fx.idle();
    assert_eq!(fx.launcher.launched_plans().len(), 2);

    for second in (20..320).step_by(15).chain([319]) {
        fx.tick(second, &[&root]);
        assert_eq!(fx.launcher.launched_plans().len(), 2);
    }
    fx.launcher.push_script(FakeLaunchScript::default());
    fx.tick(320, &[&root]);
    fx.idle();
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
        Some(RunOutcome::Stopped)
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
fn force_stopping_a_claimed_poll_restarts_the_interval() {
    let fx = Fixture::new();
    interrupt_claimed_poll(&fx, true);
    let stopped = fx.idle();
    assert_eq!(stopped.mappings[0].readiness, Readiness::Ready);
    assert_eq!(
        stopped.mappings[0].next_poll_at,
        Some(fx.epoch + TimeDelta::seconds(601))
    );

    fx.launcher.push_script(FakeLaunchScript::default());
    for second in [302, 330, 331, 600] {
        fx.tick(second, &[&fx.root("notes")]);
        assert_eq!(
            fx.idle().mappings[0].last_run_outcome,
            Some(RunOutcome::Stopped)
        );
        assert_eq!(fx.launcher.launched_plans().len(), 1);
    }
    fx.tick(601, &[]);
    assert_eq!(
        fx.idle().mappings[0].last_run_outcome,
        Some(RunOutcome::Success)
    );
    assert_eq!(fx.launcher.launched_plans().len(), 2);
}

#[test]
fn resume_hint_restarts_a_stopped_mapping_after_the_cooldown() {
    let fx = Fixture::new();
    interrupt_claimed_poll(&fx, false);
    fx.manager.pause("notes").unwrap();
    fx.tick(302, &[]);
    let resume = fx.manager.resume("notes").unwrap();
    assert_eq!(
        resume.snapshot.mappings[0].next_poll_at,
        Some(fx.epoch + TimeDelta::seconds(331))
    );
    fx.launcher.push_script(FakeLaunchScript::default());

    for second in [314, 326, 330] {
        fx.tick(second, &[&fx.root("notes")]);
        assert_eq!(fx.launcher.launched_plans().len(), 1);
    }
    // A filesystem event on this tick must not replace the explicit hint.
    fx.tick(331, &[&fx.root("notes")]);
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
        Some(RunOutcome::Stopped)
    );
    assert_eq!(fx.launcher.launched_plans().len(), 1);
}

#[test]
fn global_pause_holds_an_automatic_run_that_has_not_started() {
    let fx = Fixture::new();
    fx.add("notes");
    fx.initialize("notes");
    let original = fx.manager.snapshot().mappings[0].last_run_id.clone();
    let (preparing, preparing_rx) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    fx.launcher.push_script(FakeLaunchScript {
        on_prepare: Some(Arc::new(move |_| {
            preparing.send(()).unwrap();
            let _ = release_rx.lock().unwrap().recv_timeout(DEADLINE);
        })),
        ..Default::default()
    });
    fx.tick(300, &[]);
    preparing_rx.recv_timeout(DEADLINE).unwrap();

    let started = std::time::Instant::now();
    let paused = fx.manager.set_scheduling_paused(true).unwrap();
    let pause_elapsed = started.elapsed();
    release.send(()).unwrap();
    assert!(paused.snapshot.scheduling_paused);
    assert!(pause_elapsed < Duration::from_secs(1), "{pause_elapsed:?}");
    let snapshot = fx.idle();
    assert_eq!(fx.launcher.launched_plans().len(), 1);
    assert_eq!(snapshot.mappings[0].execution, Execution::Idle);
    assert_eq!(snapshot.mappings[0].last_run_id, original);
    assert_eq!(
        snapshot.mappings[0].last_run_outcome,
        Some(RunOutcome::Success)
    );
    assert_eq!(snapshot.mappings[0].counters.open_recovery_cases, 0);
    let runs = fx.manager.list_runs(&MappingId::new("notes")).unwrap();
    assert_eq!(
        runs[0].outcome_kind.as_deref(),
        Some("canceled_before_spawn")
    );
    assert!(runs[0].child_pid.is_none());

    fx.manager.set_scheduling_paused(false).unwrap();
    fx.launcher.push_script(FakeLaunchScript::default());
    fx.tick(301, &[]);
    fx.idle();
    assert_eq!(fx.launcher.launched_plans().len(), 2);
}

#[test]
fn global_pause_keeps_previous_setting_when_snapshot_cannot_be_built() {
    let fx = Fixture::new();
    fx.add("notes");
    fx.initialize("notes");
    let db = rusqlite::Connection::open(fx.temp.path().join("state/state.sqlite")).unwrap();
    let state_json: String = db
        .query_row(
            "SELECT state_json FROM mappings WHERE id = 'notes'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    db.execute(
        "UPDATE mappings SET state_json = 'invalid' WHERE id = 'notes'",
        [],
    )
    .unwrap();
    let result = fx.manager.set_scheduling_paused(true);
    let paused: bool = db
        .query_row("SELECT scheduling_paused FROM devices", [], |row| {
            row.get(0)
        })
        .unwrap();
    db.execute(
        "UPDATE mappings SET state_json = ?1 WHERE id = 'notes'",
        [state_json],
    )
    .unwrap();

    assert!(result.is_err());
    assert!(!paused);
    assert!(!fx.manager.snapshot().scheduling_paused);
    assert!(
        fx.manager
            .set_scheduling_paused(true)
            .unwrap()
            .snapshot
            .scheduling_paused
    );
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
    fx.tick(329, &[]);
    assert_eq!(fx.launcher.launched_plans().len(), 6);
    fx.launcher.push_script(FakeLaunchScript::default());
    fx.tick(330, &[]);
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

#[test]
fn engine_update_blocks_admission_and_handles_a_last_moment_swap() {
    for late in [false, true] {
        let fx = Fixture::new();
        for id in ["first", "second"] {
            fx.add(id);
            fx.initialize(id);
        }
        let helper = fx.temp.path().join("rclone");
        fs::write(&helper, b"original").unwrap();
        fx.launcher.watch_engine(&helper);
        if late {
            let path = helper.clone();
            fx.launcher.push_script(FakeLaunchScript {
                on_spawn: Some(Arc::new(move |_| fs::write(&path, b"updated").unwrap())),
                ..Default::default()
            });
            fx.manager.sync_ready_mappings().unwrap();
        } else {
            fs::write(&helper, b"updated").unwrap();
            assert!(fx.manager.run_now("first").is_err());
        }
        let snapshot = fx.idle();
        assert!(snapshot.restart_required);
        assert!(snapshot.queue_order.is_empty());
        for mapping in &snapshot.mappings {
            assert_eq!(mapping.readiness, Readiness::Ready);
            assert_eq!(mapping.execution, Execution::Idle);
            assert_eq!(mapping.counters.open_recovery_cases, 0);
        }
        let runs = fx.manager.list_runs(&MappingId::new("first")).unwrap();
        assert_eq!(runs.len(), 1 + usize::from(late));
        if late {
            assert_eq!(
                snapshot.mappings[0].last_run_outcome,
                Some(RunOutcome::EngineCheckFailed)
            );
            assert_eq!(runs[0].outcome_kind.as_deref(), Some("engine_check_failed"));
            assert!(runs[0].child_pid.is_none());
        }
        fs::write(&helper, b"original").unwrap();
        assert!(fx.manager.run_now("second").is_err());
        assert!(fx.manager.sync_ready_mappings().is_err());
        assert_eq!(fx.launcher.launched_plans().len(), 2);
    }
}

#[test]
fn engine_update_repairs_only_a_proven_prelaunch_refusal() {
    let fx = Fixture::new();
    let scenarios = ["other", "child", "checked", "workdir", "refused", "initial"];
    // Missing fake script produces the previous build's launch-error transaction.
    for id in scenarios {
        fx.add(id);
        if id == "initial" {
            fx.manager
                .initialize(InitializeCommand {
                    mapping_id: MappingId::new(id),
                    expected_direction: None,
                })
                .unwrap();
        } else {
            fx.initialize(id);
            fx.manager.run_now(id).unwrap();
        }
        fx.idle();
    }
    let touched = fx
        .manager
        .list_runs(&MappingId::new("workdir"))
        .unwrap()
        .remove(0);
    drop(fx.changes);
    fx.manager.shutdown().unwrap();
    let cause = rclone_adapter::LaunchError::Process(
        rclone_adapter::ProcessError::BinaryIntegrityMismatch {
            program: "/Applications/FolderSync.app/Contents/Helpers/rclone".into(),
            expected: "a".repeat(64),
            actual: "b".repeat(64),
        },
    )
    .to_string();
    let db = rusqlite::Connection::open(fx.temp.path().join("state/state.sqlite")).unwrap();
    db.execute("UPDATE runs SET outcome_detail=?1 WHERE outcome_kind='launch_error' AND mapping_id!='other'", [&cause]).unwrap();
    db.execute(
        "UPDATE mappings SET last_run_summary_text=?1 WHERE id!='other'",
        [&cause],
    )
    .unwrap();
    db.execute(
        "UPDATE recovery_cases SET cause=?1 WHERE mapping_id!='other'",
        [&cause],
    )
    .unwrap();
    db.execute_batch("UPDATE runs SET child_pid=42 WHERE mapping_id='child' AND outcome_kind='launch_error';
        UPDATE runs SET files_checked=1 WHERE mapping_id='checked' AND outcome_kind='launch_error';").unwrap();
    drop(db);
    fs::write(touched.workdir_path.join("new.lst"), "touched").unwrap();

    let fx = Fixture::open(fx.temp, fx.epoch, fx.clock, fx.launcher);
    let snapshot = fx.manager.snapshot();
    assert!(!snapshot.restart_required);
    assert_eq!(snapshot.mappings.len(), scenarios.len());
    for mapping in &snapshot.mappings {
        let expected = match mapping.id.as_str() {
            "refused" => Readiness::Ready,
            "initial" => Readiness::NeedsInitialization,
            _ => Readiness::RecoveryRequired,
        };
        assert_eq!(mapping.readiness, expected, "{}", mapping.id);
        let repaired = expected != Readiness::RecoveryRequired;
        assert_eq!(mapping.counters.open_recovery_cases, u64::from(!repaired));
        let run = fx.manager.list_runs(&mapping.id).unwrap().remove(0);
        let kind = if repaired {
            "engine_check_failed"
        } else {
            "launch_error"
        };
        assert_eq!(run.outcome_kind.as_deref(), Some(kind));
        let noted = fx.manager.recent_events().iter().any(|event| {
            matches!(event, sync_manager::ManagerEvent::RunFinished { outcome, run_id, .. }
                if outcome == "engine_check_failed" && run_id == &run.id)
        });
        assert_eq!(noted, repaired);
    }
}

#[test]
fn large_resume_upgrade_repairs_only_a_timeout_even_after_manual_retries() {
    let fx = Fixture::new();
    for id in ["single", "retried", "different", "spawned", "second-hold"] {
        fx.add(id);
        // An unscripted launch creates a real pre-spawn failure and case.
        fx.manager
            .initialize(InitializeCommand {
                mapping_id: id.into(),
                expected_direction: None,
            })
            .unwrap();
        fx.idle();
    }
    drop(fx.changes);
    fx.manager.shutdown().unwrap();
    let path = fx.temp.path().join("state/state.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    let timeout = "process error during the remote command: operation timed out";
    db.execute(
        "UPDATE runs SET outcome_kind='continuation_failed',
            last_verified_phase='continuation_check_failed', outcome_detail=?1",
        [timeout],
    )
    .unwrap();
    db.execute(
        "UPDATE recovery_cases SET reason_kind='continuation_failed', cause=?1",
        [timeout],
    )
    .unwrap();
    db.execute("UPDATE mappings SET last_run_summary_text=?1", [timeout])
        .unwrap();
    db.execute_batch(
        "UPDATE runs SET child_pid=123 WHERE mapping_id='spawned';
        UPDATE recovery_cases SET cause='The saved filters changed.' WHERE mapping_id='different';",
    )
    .unwrap();
    let store = SqliteStateStore::open(&path).unwrap();
    let mut extra = store
        .list_open_recovery_cases(&"second-hold".into())
        .unwrap()
        .remove(0);
    extra.id = "another-hold".into();
    extra.reason_kind = "critical_error".into();
    store.insert_recovery_case(&extra).unwrap();
    let mut manual = store
        .list_runs_for_mapping(&"retried".into())
        .unwrap()
        .remove(0);
    manual.outcome_kind = Some("preflight_failed".into());
    manual.last_verified_phase = "pre_spawn_endpoint_check_failed".into();
    for attempt in ["retry1", "retry2"] {
        manual.id = attempt.into();
        store.insert_run_start(&manual).unwrap();
    }
    let mut mapping = store.get_mapping(&manual.mapping_id).unwrap().unwrap();
    mapping.last_run_id = Some(manual.id);
    mapping.last_run_outcome = Some(RunOutcome::RetryableFailure);
    store.update_mapping_runtime(&mapping).unwrap();
    let history = store.list_terminal_runs().unwrap();
    drop(store);
    let fx = Fixture::open(fx.temp, fx.epoch, fx.clock, fx.launcher);
    for run in history {
        assert_eq!(fx.manager.get_run(&run.id).unwrap().unwrap(), run);
        assert_eq!(
            fx.manager.retryable_listing_timeout(&run),
            matches!(run.mapping_id.as_str(), "single" | "retried")
        );
    }
    for mapping in &fx.manager.snapshot().mappings {
        if matches!(mapping.id.as_str(), "single" | "retried") {
            assert_eq!(
                mapping.readiness,
                Readiness::NeedsInitialization,
                "{}",
                mapping.id
            );
            assert_eq!(mapping.counters.open_recovery_cases, 0);
            assert!(mapping.stopped_first_sync.is_some());
            assert!(mapping.retry_at.is_some());
            let note: String = db.query_row(
                "SELECT resolution_note FROM recovery_cases WHERE mapping_id=?1 AND status='resolved'",
                [mapping.id.as_str()], |row| row.get(0),
            ).unwrap();
            assert!(note.contains("timed out"));
        } else {
            assert_eq!(
                mapping.readiness,
                Readiness::RecoveryRequired,
                "{}",
                mapping.id
            );
        }
    }
}
