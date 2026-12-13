use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use nsh_core::{
    Command, EventKind, EventPayload, PayloadValue, ROOT_ID,
    desktop::{DesktopCommand, MenuItem},
    element::Root,
    platform::Os,
};
use nsh_engine::EngineConfig;
use nsh_testing::{Headless, Screen, start};
use rusqlite::Connection;
use sync_core::MappingId;
use sync_manager::{
    AccountServiceConfig, AddMappingCommand, FakeBisyncLauncher, FakeLaunchScript, FixedClock,
    InMemorySecretStore, InitializeCommand, ManagerConfig, SyncManager,
};

use super::*;
use crate::system_actions::RecordingSystemActions;

const RESPONSE_LIMIT: Duration = Duration::from_secs(1);
const FIXTURE_TIMEOUT: Duration = Duration::from_secs(10);
const FIRST_MAPPING: &str = "first-mapping";
const NEXT_MAPPING: &str = "next-mapping";
const SAFETY_INTERVAL_MINUTES: u32 = 1;
const SNAPSHOT_NOTICE: &str = "Change notification permission in System Settings → Notifications.";
const SIDEBAR_PAUSE: &str = "id:toggle-scheduling >> text:Pause scheduling";
const SIDEBAR_RESUME: &str = "id:toggle-scheduling >> text:Resume scheduling";

thread_local! {
    static SOURCE: RefCell<Option<Arc<ManagerSource>>> = const { RefCell::new(None) };
}

#[component]
fn SchedulingFixture() -> impl IntoElement {
    let manager = SOURCE.take().unwrap();
    let ctrl = AppController::new_manager(manager.clone());
    let snapshot = ctrl.snapshot;
    view()
        .flex_col()
        .w_full()
        .h_full()
        .child(app_view(ctrl, Some(manager), true))
        .child(text(move || {
            snapshot.with(|snap| snap.status_notice.clone().unwrap_or_default())
        }))
}

fn config_for(manager: Arc<ManagerSource>) -> EngineConfig {
    let mut config = EngineConfig::new(Root::new::<SchedulingFixture>(move || {
        SOURCE.set(Some(manager.clone()));
    }));
    config.environment.os = Os::MacOs;
    config.viewport = size(px(1120.0), px(760.0));
    config
}

fn accounts(state: &Path) -> AccountServiceConfig {
    let mut accounts = AccountServiceConfig::with_state_dir(state);
    accounts.secret_store = Arc::new(InMemorySecretStore::new());
    accounts
}

fn open_source(state: PathBuf, launcher: Arc<FakeBisyncLauncher>) -> Arc<ManagerSource> {
    Arc::new(ManagerSource::spawn(
        ManagerSourceConfig {
            manager_accounts: Some(accounts(&state)),
            state_dir: Some(state),
            launcher: Some(launcher),
            finder_notifier: None,
            finder_heartbeat_interval: None,
            finder_poll_interval: None,
            ..Default::default()
        },
        Arc::new(RecordingSystemActions::new()),
    ))
}

fn seed_scheduled_mappings(root: &Path, launcher: &Arc<FakeBisyncLauncher>) -> PathBuf {
    let state = root.join("state");
    let mut config = ManagerConfig::with_state_dir(state.clone());
    config.launcher = launcher.clone();
    config.clock = Arc::new(FixedClock::new(
        chrono::Utc::now() - chrono::TimeDelta::hours(2),
    ));
    config.finder_heartbeat_interval = None;
    let manager = SyncManager::open_with_account_config(config, accounts(&state)).unwrap();
    manager
        .register_local_fixture_account("local", "Local fixture")
        .unwrap();
    for id in [FIRST_MAPPING, NEXT_MAPPING] {
        let base = root.join(id);
        for part in ["local", "remote", "recovery", "remote-recovery"] {
            fs::create_dir_all(base.join(part)).unwrap();
        }
        fs::write(base.join("local/note.txt"), b"fixture").unwrap();
        manager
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
        launcher.push_script(FakeLaunchScript {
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
        manager
            .initialize(InitializeCommand {
                mapping_id: MappingId::new(id),
                expected_direction: None,
            })
            .unwrap();
        manager.wait_until_idle(FIXTURE_TIMEOUT).unwrap();
    }
    // Only the first mapping is overdue when the UI manager opens the store.
    manager
        .set_schedule_interval(
            MappingId::new(FIRST_MAPPING),
            u64::from(SAFETY_INTERVAL_MINUTES) * 60,
        )
        .unwrap();
    manager.shutdown().unwrap();
    state
}

fn tray_scheduling_item(screen: &Screen) -> Option<(u32, String, bool)> {
    screen.commands().iter().rev().find_map(|(_, command)| {
        let Command::Desktop(command) = command else {
            return None;
        };
        let DesktopCommand::SetTray(Some(tray)) = command.as_ref() else {
            return None;
        };
        let mut item = None;
        MenuItem::each_action(&tray.menu, &mut |action| {
            if matches!(
                action.label.as_str(),
                "Pause scheduling" | "Resume scheduling"
            ) {
                item = Some((action.id, action.label.clone(), action.enabled));
            }
        });
        item
    })
}

fn stored_pause(db: &Connection) -> bool {
    db.query_row("SELECT scheduling_paused FROM devices", [], |row| {
        row.get(0)
    })
    .unwrap()
}

#[test]
fn scheduling_controls_restore_the_label_and_show_a_database_write_error() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let manager = open_source(state.clone(), Arc::new(FakeBisyncLauncher::new()));
    let mut app = Headless::start(config_for(manager.clone())).unwrap();
    manager.dispatch(UiCommand::SetNotifications(false));
    app.wait_for_within(SNAPSHOT_NOTICE, FIXTURE_TIMEOUT)
        .unwrap();
    let db = Connection::open(state.join("state.sqlite")).unwrap();
    assert!(!stored_pause(&db));
    // Hold the write so the label must render before SQLite acknowledges the command.
    db.execute_batch(
        "BEGIN IMMEDIATE;
        CREATE TRIGGER reject_pause BEFORE UPDATE OF scheduling_paused ON devices
        BEGIN SELECT RAISE(ABORT, 'injected scheduling write failure'); END;",
    )
    .unwrap();

    app.press("id:toggle-scheduling").unwrap();
    app.wait_for_within(SIDEBAR_RESUME, RESPONSE_LIMIT).unwrap();
    assert!(!manager.snapshot().scheduling_paused);
    db.execute_batch("COMMIT;").unwrap();
    app.wait_for_within("id:action-error-banner", RESPONSE_LIMIT)
        .unwrap();
    assert!(app.shows("Couldn't pause scheduling. Try again."));
    assert!(app.screen().matches(SIDEBAR_PAUSE).unwrap());
    assert!(!stored_pause(&db));

    db.execute_batch("DROP TRIGGER reject_pause;").unwrap();
    app.press("id:toggle-scheduling").unwrap();
    app.wait_for_within("Scheduling paused", RESPONSE_LIMIT)
        .unwrap();
    assert!(manager.snapshot().scheduling_paused);
    assert!(stored_pause(&db));
    assert!(app.screen().id("id:action-error-banner").is_err());
    manager.shutdown();
}

#[test]
fn scheduling_controls_pause_from_the_sidebar_during_automatic_runs() {
    assert_scheduling_pause_during_automatic_runs(false);
}

#[test]
fn scheduling_controls_pause_from_the_tray_during_automatic_runs() {
    assert_scheduling_pause_during_automatic_runs(true);
}

fn assert_scheduling_pause_during_automatic_runs(use_tray: bool) {
    let temp = tempfile::tempdir().unwrap();
    let launcher = Arc::new(FakeBisyncLauncher::new());
    let state = seed_scheduled_mappings(&temp.path().canonicalize().unwrap(), &launcher);
    let seed_launches = launcher.launched_plans().len();
    let (finish_run, finish_rx) = mpsc::channel();
    let finish_rx = Mutex::new(finish_rx);
    launcher.push_script(FakeLaunchScript {
        on_wait: Some(Arc::new(move || {
            // Bound the wait so a failed assertion can still shut down the manager.
            let _ = finish_rx.lock().unwrap().recv_timeout(3 * FIXTURE_TIMEOUT);
        })),
        ..Default::default()
    });
    launcher.push_script(FakeLaunchScript::default());
    let manager = open_source(state.clone(), launcher.clone());
    let (engine, batches) = start(config_for(manager.clone())).unwrap();
    let mut screen = Screen::default();
    let pump = |screen: &mut Screen,
                deadline: Instant,
                expected: &str,
                ready: &dyn Fn(&Screen) -> bool| {
        while !ready(screen) {
            let batch = batches.recv_deadline(deadline).unwrap_or_else(|_| {
                    let snapshot = manager.snapshot();
                    panic!(
                        "timed out waiting for {expected}; paused={}, active={:?}, queue={:?}, launches={}, tray={:?}",
                        snapshot.scheduling_paused, snapshot.active_run, snapshot.queue_order,
                        launcher.launched_plans().len(), tray_scheduling_item(screen),
                    );
                });
            screen.apply(&batch);
        }
    };
    pump(
        &mut screen,
        Instant::now() + FIXTURE_TIMEOUT,
        "the first automatic run",
        &|screen| {
            let launches = launcher.launched_plans();
            manager.snapshot().active_run.is_some_and(|active| {
                active.mapping_id.as_str() == FIRST_MAPPING
                    && launches
                        .get(seed_launches)
                        .is_some_and(|launch| active.run_id.as_str() == launch.run_id)
                    && screen.shows(&format!("Running: {}", active.mapping_name))
            }) && screen.matches(SIDEBAR_PAUSE).unwrap()
                && tray_scheduling_item(screen).is_some()
        },
    );
    let active = manager.snapshot().active_run.unwrap();
    let db = Connection::open(state.join("state.sqlite")).unwrap();
    assert!(!stored_pause(&db));

    // Make another safety check due while the first run is held active.
    let next_mapping = MappingId::new(NEXT_MAPPING);
    manager.dispatch(UiCommand::SetScheduleInterval {
        mapping_id: next_mapping.clone(),
        minutes: SAFETY_INTERVAL_MINUTES,
    });
    pump(
        &mut screen,
        Instant::now() + FIXTURE_TIMEOUT,
        "the next safety check to queue",
        &|_| manager.snapshot().queue_order.contains(&next_mapping),
    );

    let control = engine.control();
    let press_menu_item = |id| {
        control.dispatch_event(
            ROOT_ID,
            EventKind::Menu,
            EventPayload::Map(vec![("id", PayloadValue::Number(f64::from(id)))]),
        )
    };
    let button = screen
        .press_target("id:toggle-scheduling")
        .unwrap()
        .unwrap();
    let (menu_item, _, _) = tray_scheduling_item(&screen).unwrap();
    if !use_tray {
        control.dispatch_event(button, EventKind::PressDown, EventPayload::None);
    }

    // Render an unrelated manager snapshot while the button or menu item is in use.
    manager.dispatch(UiCommand::SetNotifications(false));
    pump(
        &mut screen,
        Instant::now() + FIXTURE_TIMEOUT,
        "the unrelated notice",
        &|screen| screen.shows(SNAPSHOT_NOTICE),
    );
    let click = Instant::now();
    if use_tray {
        press_menu_item(menu_item);
    } else {
        control.dispatch_event(button, EventKind::PressUp, EventPayload::None);
        control.dispatch_event(button, EventKind::Press, EventPayload::None);
    }
    pump(
        &mut screen,
        click + RESPONSE_LIMIT,
        "Pause to take effect",
        &|screen| {
            manager.snapshot().scheduling_paused
                && stored_pause(&db)
                && screen.matches(SIDEBAR_RESUME).unwrap()
                && tray_scheduling_item(screen)
                    .is_some_and(|(_, label, enabled)| label == "Resume scheduling" && enabled)
        },
    );
    assert!(click.elapsed() <= RESPONSE_LIMIT);
    let launch_count = seed_launches + 1;
    assert_eq!(launcher.launched_plans().len(), launch_count);
    assert_eq!(
        manager.snapshot().active_run.unwrap().run_id,
        active.run_id,
        "pause must leave the active run in place"
    );
    finish_run.send(()).unwrap();
    pump(
        &mut screen,
        Instant::now() + FIXTURE_TIMEOUT,
        "the active run to finish",
        &|_| manager.snapshot().active_run.is_none(),
    );
    // Give the scheduler time to tick with due work and no active run.
    thread::sleep(Duration::from_secs(2));
    assert_eq!(launcher.launched_plans().len(), launch_count);
    assert_eq!(launcher.stop_calls(), 0);
    assert_eq!(
        db.query_row(
            "SELECT outcome_kind, admission_cause FROM runs WHERE id = ?1",
            [active.run_id.as_str()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        )
        .unwrap(),
        ("success".to_owned(), "scheduled".to_owned()),
    );
    let click = Instant::now();
    if use_tray {
        press_menu_item(tray_scheduling_item(&screen).unwrap().0);
    } else {
        let button = screen
            .press_target("id:toggle-scheduling")
            .unwrap()
            .unwrap();
        control.dispatch_event(button, EventKind::Press, EventPayload::None);
    }
    pump(
        &mut screen,
        click + RESPONSE_LIMIT,
        "Resume to take effect",
        &|screen| {
            !manager.snapshot().scheduling_paused
                && !stored_pause(&db)
                && screen.matches(SIDEBAR_PAUSE).unwrap()
                && tray_scheduling_item(screen)
                    .is_some_and(|(_, label, enabled)| label == "Pause scheduling" && enabled)
        },
    );
    assert!(click.elapsed() <= RESPONSE_LIMIT);
    pump(
        &mut screen,
        Instant::now() + FIXTURE_TIMEOUT,
        "the next automatic launch",
        &|_| launcher.launched_plans().len() > launch_count,
    );
    assert_eq!(
        db.query_row(
            "SELECT mapping_id, admission_cause FROM runs WHERE id = ?1",
            [&launcher.launched_plans()[launch_count].run_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        )
        .unwrap(),
        (NEXT_MAPPING.to_owned(), "scheduled".to_owned()),
    );
    manager.shutdown();
}

#[test]
fn engine_update_stops_scheduled_work_and_offers_a_controlled_restart() {
    let temp = tempfile::tempdir().unwrap();
    let launcher = Arc::new(FakeBisyncLauncher::new());
    let state = seed_scheduled_mappings(&temp.path().canonicalize().unwrap(), &launcher);
    let helper = temp.path().join("helper");
    fs::write(&helper, b"original").unwrap();
    launcher.watch_engine(&helper);
    fs::write(&helper, b"new build").unwrap();
    let actions = Arc::new(RecordingSystemActions::new());
    let manager = Arc::new(ManagerSource::spawn(
        ManagerSourceConfig {
            manager_accounts: Some(accounts(&state)),
            state_dir: Some(state),
            launcher: Some(launcher.clone()),
            finder_notifier: None,
            finder_poll_interval: None,
            ..Default::default()
        },
        actions.clone(),
    ));
    let mut app = Headless::start(config_for(manager.clone())).unwrap();
    app.wait_for_within("id:restart-foldersync", FIXTURE_TIMEOUT)
        .unwrap();
    assert!(app.shows("FolderSync was updated. Restart FolderSync to finish the update."));
    assert!(app.shows("Restart FolderSync"));
    assert!(!app.shows("Recovery required"));
    assert_eq!(launcher.launched_plans().len(), 2);
    assert!(manager.snapshot().queue_order.is_empty());
    app.press("id:restart-foldersync").unwrap();
    manager.shutdown();
    assert!(
        actions
            .recorded()
            .contains(&crate::system_actions::RecordedSystemAction::Restart)
    );
}
