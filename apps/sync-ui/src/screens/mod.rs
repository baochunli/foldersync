//! Screen views and shared UI controller bridging NSH signals to either the
//! real background-threaded [`ManagerSource`] (default) or the in-memory
//! [`DemoSource`] (`FOLDERSYNC_DEMO=1` / `--demo`).

pub mod accounts;
pub mod activity;
pub mod attention;
pub mod detail;
pub mod overview;
pub mod preferences;
pub mod sidebar;
pub mod welcome;
pub mod wizard;

use std::{path::PathBuf, rc::Rc, sync::Arc, time::Duration};

use nsh_base::alert_dialog;
use nsh_core::{element::Owner, file_dialog::OpenDialog, prelude::*};
use sync_core::{MappingId, RunId};

use crate::contract::{ScreenRoute, UiCommand, UiSnapshot, WizardCheck, WizardStep};
use crate::demo::DemoSource;
use crate::manager_source::ManagerSource;

pub(crate) fn sign_in_details(details: &str, expanded: Signal<bool>, test_id: &str) -> View {
    use crate::theme::{BtnKind, Palette, S_TINY, app_button, focus_ring, mono_text};

    let open = expanded.get();
    let mut content = view().w_full().flex_col().items_start().gap(px(6.0)).child(
        view()
            .test_id(test_id)
            .role(AccessibilityRole::Button)
            .accessibility_state(AccessibilityState {
                expanded: Some(open),
                ..AccessibilityState::default()
            })
            .cursor_pointer()
            .focus_visible(focus_ring)
            .on_press(move || expanded.set(!open))
            .child(text(if open { "Hide details" } else { "Show details" })),
    );
    if open {
        let details = details.to_owned();
        content = content
            .child(scroll().w_full().h(px(108.0)).child(
                view().w_full().selectable(true).child(mono_text(
                    details.clone(),
                    S_TINY,
                    Palette::current().fg,
                )),
            ))
            .child(app_button(
                "Copy details",
                BtnKind::Default,
                true,
                false,
                None,
                None,
                move || set_clipboard(details.clone()),
            ));
    }
    content
}

fn run_details_link(
    ctrl: &AppController,
    mapping_id: &MappingId,
    run_id: &RunId,
    size: f32,
) -> nsh_base::ButtonElement {
    let ctrl = ctrl.clone();
    let mapping_id = mapping_id.clone();
    let run_id = run_id.clone();
    crate::theme::link_button("Run details", size, move || {
        ctrl.open_run_inspection(mapping_id.clone(), run_id.clone());
    })
}

fn continue_first_sync_now(
    ctrl: &AppController,
    mapping_id: &MappingId,
) -> nsh_base::ButtonElement {
    let ctrl = ctrl.clone();
    let id = mapping_id.clone();
    let test_id = format!("continue-first-sync-now-{id}");
    crate::theme::app_button(
        "Continue now",
        crate::theme::BtnKind::Primary,
        true,
        false,
        None,
        None,
        move || ctrl.send(UiCommand::ResumeFirstSync(id.clone())),
    )
    .test_id(&test_id)
}

fn continue_folder_setup(ctrl: &AppController, id: &MappingId, test_id: &str) -> impl IntoElement {
    use crate::theme::{BtnKind, app_button};

    let ctrl = ctrl.clone();
    let id = id.clone();
    app_button(
        "Continue folder setup",
        BtnKind::Primary,
        true,
        false,
        None,
        None,
        move || {
            ctrl.send(UiCommand::ResumeFirstSync(id.clone()));
        },
    )
    .test_id(test_id)
}

fn stopped_first_sync_buttons(
    ctrl: &AppController,
    id: &MappingId,
    name: &str,
) -> [nsh_base::ButtonElement; 2] {
    use crate::theme::{BtnKind, app_button};

    let resume = ctrl.clone();
    let remove = ctrl.clone();
    let resume_id = id.clone();
    let remove_id = id.clone();
    let name = name.to_owned();
    [
        app_button(
            "Resume first sync",
            BtnKind::Primary,
            true,
            false,
            None,
            None,
            move || {
                resume.send(UiCommand::ResumeFirstSync(resume_id.clone()));
                if let AppDataSource::Demo(_) = &resume.source
                    && resume.snapshot.with_untracked(|snap| {
                        snap.wizard.first_sync_mapping_id.as_ref() == Some(&resume_id)
                            && snap.wizard.step == crate::contract::WizardStep::FirstSync
                            && snap.action_error.is_none()
                    })
                {
                    resume.navigate(ScreenRoute::AddMapping);
                }
            },
        )
        .test_id(&format!("resume-first-sync-{id}")),
        app_button(
            "Remove mapping…",
            BtnKind::Default,
            true,
            false,
            None,
            None,
            move || {
                remove.confirm_remove_mapping(remove_id.clone(), name.clone());
            },
        )
        .test_id(&format!("remove-stopped-first-sync-{id}")),
    ]
}

fn stopped_first_sync_actions(ctrl: &AppController, id: &MappingId, name: &str) -> View {
    let [resume_btn, remove_btn] = stopped_first_sync_buttons(ctrl, id, name);
    view()
        .flex_row()
        .flex_wrap()
        .max_w(relative(1.0))
        .gap(px(6.0))
        .child(resume_btn)
        .child(remove_btn)
}

/// Active backend backing the FolderSync desktop UI.
#[derive(Clone)]
pub enum AppDataSource {
    /// Real `sync-manager` running on a dedicated worker thread (default).
    Manager(Arc<ManagerSource>),
    /// Pure in-memory demo source (`FOLDERSYNC_DEMO=1` or `--demo`).
    Demo(Rc<DemoSource>),
}

/// Lightweight handle passed into every screen to read snapshots, dispatch
/// `UiCommand`s, and switch routes.
#[derive(Clone)]
pub struct AppController {
    pub snapshot: Signal<UiSnapshot>,
    pub route: Signal<ScreenRoute>,
    /// 1 Hz elapsed-second counter read only by active-run elapsed labels so
    /// unrelated views, inputs, and buttons never rebuild on timer ticks.
    pub elapsed_offset: Signal<u64>,
    pub schedule_clock: Signal<chrono::DateTime<chrono::Utc>>,
    /// True while controlled shutdown is waiting for an active run to finish stopping.
    pub quitting: Signal<bool>,
    pub(crate) scheduling_request: Signal<Option<bool>>,
    pub source: AppDataSource,
    owner: Owner,
    picker_open: Signal<bool>,
    // The platform can keep a sheet open after its originating route is gone.
    picker_answer_pending: Signal<bool>,
    navigation_revision: Signal<u64>,
}

impl AppController {
    /// Creates a controller backed by the real `ManagerSource`.
    pub fn new_manager(manager: Arc<ManagerSource>) -> Self {
        let initial = manager.snapshot();
        Self {
            snapshot: signal(initial),
            route: signal(ScreenRoute::Overview),
            elapsed_offset: signal(0),
            schedule_clock: signal(chrono::Utc::now()),
            quitting: signal(false),
            scheduling_request: signal(None),
            source: AppDataSource::Manager(manager),
            owner: Owner::current(),
            picker_open: signal(false),
            picker_answer_pending: signal(false),
            navigation_revision: signal(0),
        }
    }

    /// Creates a controller backed by the in-memory `DemoSource`.
    pub fn new_demo(demo: Rc<DemoSource>) -> Self {
        let initial = demo.snapshot();
        Self {
            snapshot: signal(initial),
            route: signal(ScreenRoute::Overview),
            elapsed_offset: signal(0),
            schedule_clock: signal(chrono::Utc::now()),
            quitting: signal(false),
            scheduling_request: signal(None),
            source: AppDataSource::Demo(demo),
            owner: Owner::current(),
            picker_open: signal(false),
            picker_answer_pending: signal(false),
            navigation_revision: signal(0),
        }
    }

    /// Backwards-compatible constructor for demo tests.
    pub fn new(demo: Rc<DemoSource>) -> Self {
        Self::new_demo(demo)
    }

    /// Applies an immutable snapshot on the main thread and announces attention changes.
    pub fn apply_snapshot(&self, next: UiSnapshot) {
        let prev_attn = self.snapshot.with_untracked(|s| s.attention_badge_count());
        let next_attn = next.attention_badge_count();
        self.snapshot.set(next);
        if next_attn > prev_attn {
            announce_for_accessibility(format!("{next_attn} items need attention."));
        }
    }

    pub(crate) fn toggle_scheduling(&self) {
        let paused = self.snapshot.with_untracked(|snap| snap.scheduling_paused);
        self.send(UiCommand::SetSchedulingPaused(!paused));
    }

    /// Dispatches a `UiCommand` without blocking the NSH thread.
    pub fn send(&self, cmd: UiCommand) {
        let reset_elapsed = matches!(
            cmd,
            UiCommand::DemoSetPreset(_)
                | UiCommand::DemoSetActivityPhase(_)
                | UiCommand::SyncNow(_)
                | UiCommand::StopRun(_)
                | UiCommand::ForceStopRun(_)
        );
        if reset_elapsed {
            self.elapsed_offset.set(0);
        }
        match &self.source {
            AppDataSource::Manager(mgr) => {
                if let UiCommand::SetSchedulingPaused(paused) = &cmd {
                    if self.quitting.get_untracked()
                        || self.scheduling_request.get_untracked().is_some()
                    {
                        return;
                    }
                    self.scheduling_request.set(Some(*paused));
                }
                if matches!(&cmd, UiCommand::WizardCreateNewFolder(_)) {
                    self.snapshot.update(|snap| {
                        if snap.wizard.step == WizardStep::Folder
                            && snap.wizard.transition_check.is_none()
                            && !snap.folder_size_pending
                        {
                            snap.wizard.transition_check = Some(WizardCheck::creating_folder());
                        }
                    });
                }
                if let UiCommand::WizardSetStep(step) = &cmd {
                    let allowed = self.snapshot.with_untracked(|snap| {
                        let wizard = &snap.wizard;
                        wizard
                            .transition_check
                            .as_ref()
                            .is_none_or(|check| check.waiting && *step < wizard.step)
                    });
                    if !allowed {
                        return;
                    }
                    self.snapshot.update(|snap| {
                        let wizard = &mut snap.wizard;
                        if wizard.transition_check.is_none()
                            && wizard.can_visit_step(*step)
                            && let Some(label) = wizard.transition_label(
                                *step,
                                snap.cloud_catalog.is_empty(),
                                snap.folder_size_pending,
                            )
                        {
                            wizard.step = *step;
                            wizard.transition_check = Some(WizardCheck::new(label));
                            wizard.location_check_pending = *step >= WizardStep::Location;
                            wizard.location_checks.clear();
                            wizard.recovery_checks.clear();
                        }
                    });
                }
                mgr.dispatch(cmd);
            }
            AppDataSource::Demo(demo) => {
                let previous = demo.pending_folder_creation();
                let next = demo.dispatch(cmd);
                self.apply_snapshot(next);
                if let Some(id) = demo
                    .pending_folder_creation()
                    .filter(|id| Some(*id) != previous)
                {
                    let ctrl = self.clone();
                    let demo = demo.clone();
                    self.owner.run(|| {
                        spawn(async move {
                            timer(Duration::from_millis(650)).await;
                            if let Some(snap) = demo.finish_folder_creation(id) {
                                ctrl.apply_snapshot(snap);
                            }
                        })
                    });
                }
            }
        }
    }

    pub(super) fn pick_path(&self, dialog: OpenDialog, picked: impl FnOnce(PathBuf) + 'static) {
        // NSH dispatches this request to AppKit on the main thread. A second
        // click can bring the window and its existing sheet forward.
        #[cfg(target_os = "macos")]
        nsh_core::element::desktop::main_window().focus();
        if self.picker_open.get_untracked() || self.picker_answer_pending.get_untracked() {
            return;
        }
        self.picker_open.set(true);
        let ctrl = self.clone();
        let revision = self.navigation_revision.get_untracked();
        let wizard_step = (self.route.get_untracked() == ScreenRoute::AddMapping)
            .then(|| self.snapshot.with_untracked(|snap| snap.wizard.step));
        self.owner.run(|| {
            spawn(async move {
                // AppKit attaches sheets to the visible window even when the app is inactive.
                // Process the focus request on the main thread before asking for the sheet.
                let focused = run_on_main_thread(|| ()).await.is_ok();
                let current = || {
                    ctrl.navigation_revision.get_untracked() == revision
                        && wizard_step.is_none_or(|step| {
                            ctrl.snapshot
                                .with_untracked(|snap| snap.wizard.step == step)
                        })
                };
                let result = if focused && current() {
                    ctrl.picker_answer_pending.set(true);
                    let result = pick_paths(dialog).await;
                    ctrl.picker_answer_pending.set(false);
                    Some(result)
                } else {
                    None
                };
                if ctrl.navigation_revision.get_untracked() == revision {
                    ctrl.picker_open.set(false);
                }
                if let Some(result) = result {
                    match result {
                        Ok(Some(paths)) if current() => {
                            if let Some(path) = paths.into_iter().next() {
                                picked(path);
                            }
                        }
                        Err(error) => {
                            eprintln!("Could not open the file or folder picker: {error}")
                        }
                        _ => {}
                    }
                }
            })
        });
    }

    /// Navigates to a route in the content area.
    pub fn navigate(&self, route: ScreenRoute) {
        let previous = self.route.get_untracked();
        let changed = route != previous;
        if changed {
            self.invalidate_picker_route();
            match previous {
                ScreenRoute::AddMapping => self.send(UiCommand::WizardLeave),
                ScreenRoute::MappingDetail(id) => {
                    self.send(UiCommand::DismissRecoveryChangeError(id.clone()));
                    self.send(UiCommand::CancelArchiveSuggestionCheck(id));
                }
                _ => {}
            }
        }
        if let ScreenRoute::MappingDetail(id) = &route {
            self.send(UiCommand::RefreshArchivedOriginals(id.clone()));
            if changed
                && self.snapshot.with_untracked(|snap| {
                    snap.mapping(id)
                        .is_some_and(|m| m.state.readiness() == sync_core::Readiness::Ready)
                })
            {
                self.send(UiCommand::CheckArchiveSuggestions {
                    mapping_id: id.clone(),
                    refresh: false,
                });
            }
        }
        self.route.set(route);
    }

    /// Opens the Add-mapping wizard (resets to a fresh draft).
    pub fn open_wizard(&self) {
        if self.route.get_untracked() == ScreenRoute::AddMapping {
            self.invalidate_picker_route();
        }
        self.send(UiCommand::WizardReset);
        self.navigate(ScreenRoute::AddMapping);
    }

    fn invalidate_picker_route(&self) {
        self.navigation_revision.update(|revision| *revision += 1);
        self.picker_open.set(false);
    }

    /// Loads run-specific log and recovery copies and opens the Run Inspection view (§12, #9).
    pub fn open_run_inspection(&self, mapping_id: MappingId, run_id: RunId) {
        self.send(UiCommand::InspectRun {
            mapping_id: mapping_id.clone(),
            run_id: run_id.clone(),
        });
        self.navigate(ScreenRoute::RunInspection { mapping_id, run_id });
    }

    /// Inspects recovery evidence and opens the guided Recovery checklist (§5.6, #9).
    pub fn open_recovery(&self, mapping_id: MappingId) {
        self.send(UiCommand::InspectRecovery(mapping_id.clone()));
        self.navigate(ScreenRoute::Recovery(mapping_id));
    }

    /// Shows the native `NSAlert` confirmation before removing a mapping (§5.3).
    pub fn confirm_remove_mapping(&self, id: MappingId, name: String) {
        let ctrl = self.clone();
        let answer = alert_dialog()
            .title(format!("Remove the mapping “{name}”?"))
            .description(
                "FolderSync stops syncing this folder. The local folder and the cloud folder both stay as they are, and recovery copies are kept.",
            )
            .cancel("cancel", "Cancel")
            .destructive("remove", "Remove mapping")
            .close_on_escape(true)
            .show();
        spawn(async move {
            if let Ok(res) = answer.await
                && res.action.as_deref() == Some("remove")
            {
                ctrl.send(UiCommand::RemoveMapping(id));
                ctrl.navigate(ScreenRoute::Overview);
            }
        });
    }

    /// Shows the native `NSAlert` confirmation before force-stopping a run (§5.5).
    pub fn confirm_force_stop(&self, id: MappingId, name: String) {
        let ctrl = self.clone();
        let answer = alert_dialog()
            .title(format!("Force stop the run for “{name}”?"))
            .description(
                "The run ends at once. FolderSync will check the saved sync state before continuing.",
            )
            .cancel("wait", "Keep waiting")
            .destructive("force", "Force stop")
            .close_on_escape(true)
            .show();
        spawn(async move {
            if let Ok(res) = answer.await
                && res.action.as_deref() == Some("force")
            {
                ctrl.send(UiCommand::ForceStopRun(id));
            }
        });
    }

    /// Single controlled-stop quit handler used by tray Quit, ⌘Q, and system quit (§5.9).
    pub fn request_controlled_quit(&self) {
        self.request_shutdown(false);
    }

    pub(crate) fn request_shutdown(&self, restart: bool) {
        if self.quitting.get_untracked() {
            return;
        }
        let snap = self.snapshot.get_untracked();
        if let Some(run) = snap.active_run {
            let ctrl = self.clone();
            let name = run.mapping_name;
            let answer = alert_dialog()
                .title(format!("Quit while “{name}” is syncing?"))
                .description(
                    "FolderSync asks the run to stop and waits for it. This can take about 90 seconds. Changes already made are not undone. Nothing syncs until you open FolderSync again.",
                )
                .cancel("cancel", "Cancel")
                .action("quit", "Stop and quit")
                .close_on_escape(true)
                .show();
            spawn(async move {
                match answer.await {
                    Ok(res) if res.action.as_deref() == Some("quit") => {
                        ctrl.begin_shutdown(restart);
                    }
                    _ => {
                        nsh_core::element::desktop::cancel_quit_request();
                    }
                }
            });
        } else {
            self.begin_shutdown(restart);
        }
    }

    fn begin_shutdown(&self, restart: bool) {
        self.quitting.set(true);
        match &self.source {
            AppDataSource::Manager(mgr) => {
                // Worker thread stops scheduling, gracefully stops any active run,
                // waits for a bounded time, then emits `UiUpdate::QuitReady`.
                // Startup checks any unfinished run.
                mgr.request_shutdown(restart);
            }
            AppDataSource::Demo(_) => {
                self.send(UiCommand::RequestControlledQuit);
                nsh_core::element::desktop::quit();
            }
        }
    }
}

pub(crate) fn scheduling_toggle_label(paused: bool) -> &'static str {
    if paused {
        "Resume scheduling"
    } else {
        "Pause scheduling"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    use nsh_core::desktop::{DesktopCommand, WindowRequest};
    use nsh_core::{Command, EventKind, EventPayload, ROOT_ID, element::Root};
    use nsh_engine::EngineConfig;
    use nsh_testing::{Screen, start};

    #[component]
    fn PickerFixture() -> impl IntoElement {
        let ctrl = AppController::new_demo(Rc::new(DemoSource::default()));
        let picker = ctrl.clone();
        let navigator = ctrl.clone();
        let picker_open = ctrl.picker_open;
        let answer_pending = ctrl.picker_answer_pending;
        let path = ctrl.snapshot;
        view()
            .child(dynamic(move || {
                let refreshed = picker.snapshot.get().status_notice.is_some();
                let picker = picker.clone();
                nsh_base::button()
                    .test_id("choose-folder")
                    .on_press(move || {
                        let ctrl = picker.clone();
                        picker.pick_path(OpenDialog::folders(), move |path| {
                            ctrl.send(UiCommand::WizardSetLocalPath(path.display().to_string()));
                        });
                    })
                    .child(text(if refreshed {
                        "Choose after refresh"
                    } else {
                        "Choose folder"
                    }))
                    .into_element()
            }))
            .child(
                nsh_base::button()
                    .test_id("refresh")
                    .on_press(move || {
                        let mut snap = ctrl.snapshot.get_untracked();
                        snap.status_notice = Some("Updated snapshot".into());
                        ctrl.apply_snapshot(snap);
                    })
                    .child(text("Refresh snapshot")),
            )
            .child(
                nsh_base::button()
                    .test_id("navigate")
                    .on_press(move || {
                        navigator.navigate(ScreenRoute::Accounts);
                    })
                    .child(text("Navigate away")),
            )
            .child(text(move || {
                if picker_open.get() {
                    "Route owns picker"
                } else if answer_pending.get() {
                    "Awaiting abandoned picker"
                } else {
                    "Picker available"
                }
            }))
            .child(text(move || path.get().wizard.local_path))
    }

    #[test]
    fn picker_second_click_refocuses_and_an_open_picker_survives_snapshot_rebuild() {
        let mut config = EngineConfig::new(Root::of::<PickerFixture>());
        config.environment.os = nsh_core::platform::Os::MacOs;
        config.environment.file_requests = true;
        // A raw headless host lets the test hold the actual FileRequest open.
        let (engine, batches) = start(config).unwrap();
        let mut screen = Screen::default();
        let pump = |screen: &mut Screen, ready: &dyn Fn(&Screen) -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while !ready(screen) {
                let batch = batches
                    .recv_deadline(deadline)
                    .expect("expected picker UI update");
                screen.apply(&batch);
            }
        };
        let press = |screen: &Screen, id: &str| {
            engine.control().dispatch_event(
                screen.id(id).unwrap(),
                EventKind::Press,
                EventPayload::None,
            );
        };
        pump(&mut screen, &|s| s.matches("id:choose-folder").unwrap());
        press(&screen, "id:choose-folder");
        pump(&mut screen, &|s| s.file_requests().len() == 1);
        let request_id = |screen: &Screen| {
            screen
                .commands()
                .iter()
                .rev()
                .find_map(|(_, command)| match command {
                    Command::FileRequest { id, .. } => Some(*id),
                    _ => None,
                })
                .unwrap()
        };
        let request = request_id(&screen);

        press(&screen, "id:refresh");
        pump(&mut screen, &|s| {
            s.texts().contains(&"Choose after refresh")
        });
        #[cfg(target_os = "macos")]
        {
            screen.clear_commands();
            press(&screen, "id:choose-folder");
            pump(&mut screen, &|s| {
                s.commands().iter().any(|(id, command)| {
                    *id == ROOT_ID
                        && matches!(command, Command::Desktop(cmd)
                    if matches!(cmd.as_ref(), DesktopCommand::Request(WindowRequest::Focus)))
                })
            });
        }

        let selected = "/Fixture/SelectedWhileOpen";
        engine.control().dispatch_event(
            ROOT_ID,
            EventKind::FileRequest,
            EventPayload::file_answer(request, vec![selected.into()]),
        );
        pump(&mut screen, &|s| s.texts().contains(&selected));
        assert_eq!(screen.file_requests().len(), 1);

        press(&screen, "id:choose-folder");
        pump(&mut screen, &|s| s.file_requests().len() == 2);
        let abandoned = request_id(&screen);
        press(&screen, "id:navigate");
        pump(&mut screen, &|s| {
            s.texts().contains(&"Awaiting abandoned picker")
        });
        engine.control().dispatch_event(
            ROOT_ID,
            EventKind::FileRequest,
            EventPayload::file_answer(abandoned, vec!["/Fixture/Stale".into()]),
        );
        pump(&mut screen, &|s| s.texts().contains(&"Picker available"));
        assert!(screen.texts().contains(&selected));

        press(&screen, "id:choose-folder");
        pump(&mut screen, &|s| s.file_requests().len() == 3);
        engine.control().dispatch_event(
            ROOT_ID,
            EventKind::FileRequest,
            EventPayload::file_answer(request_id(&screen), Vec::new()),
        );
        pump(&mut screen, &|s| s.texts().contains(&"Picker available"));

        press(&screen, "id:choose-folder");
        pump(&mut screen, &|s| s.file_requests().len() == 4);
        engine.control().dispatch_event(
            ROOT_ID,
            EventKind::FileRequest,
            EventPayload::file_failed(request_id(&screen), "Test panel unavailable"),
        );
        pump(&mut screen, &|s| s.texts().contains(&"Picker available"));
        assert!(screen.texts().contains(&selected));
    }
}
