//! Overview screen: mappings grouped by volume with free space, missing-drive
//! group styling, scheduling-paused banner, and live interactive actions (`ui-spec.md` §5.2).

use nsh_base::{table, table_body, table_cell, table_row};
use nsh_core::{EllipsizeMode, prelude::*};
use sync_core::{Execution, Intent, Readiness, VolumeKind};

use crate::contract::{
    CHANGE_NOTICED_LABEL, IconKind, MappingSnapshot, SYNC_ALL_NOW_LABEL, ScreenRoute, StatusLink,
    Tone, UiCommand, UiSnapshot, VolumeSnapshot,
};
use crate::screens::{AppController, welcome::welcome_view};
use crate::theme::{
    BLOCK_GAP, BtnKind, HEADER_BOTTOM_MARGIN, HEADER_GAP, NEUTRAL_HOVER, Palette, S_CAPTION,
    S_CARD_TITLE, S_COMPACT, S_LEAD, S_SMALL, W_EMPH, W_STRONG, W_TITLE, app_button,
    capacity_meter, focus_ring, icon, link_button, mono_path, name_link, page_title, progress_bar,
    status_dot, status_pill,
};

/// Renders Overview (or Welcome when no accounts or mappings exist).
pub fn overview_view(ctrl: AppController) -> impl IntoElement {
    dynamic(move || {
        let snap = ctrl.snapshot.get();
        if snap.accounts.is_empty() || snap.mappings.is_empty() {
            return welcome_view(ctrl.clone(), &snap).into_element();
        }
        render_overview(ctrl.clone(), &snap).into_element()
    })
}

fn render_overview(ctrl: AppController, snap: &UiSnapshot) -> View {
    let p = Palette::current();
    let real_mappings: Vec<&MappingSnapshot> = snap
        .mappings
        .iter()
        .filter(|m| !m.is_variant_showcase)
        .collect();
    let running_count = real_mappings
        .iter()
        .filter(|m| matches!(m.state.execution, Execution::Running | Execution::Stopping))
        .count();
    let attn_count = snap.attention_badge_count();
    let vol_count = snap
        .volumes
        .iter()
        .filter(|v| !snap.mappings_for_volume(&v.identity).is_empty())
        .count();

    let summary = format!(
        "{} mappings on {} volumes · {} running · {} need attention",
        real_mappings.len(),
        vol_count,
        running_count,
        attn_count
    );

    let ready_count = snap.ready_mapping_count();
    let ctrl_sync_ready = ctrl.clone();
    let ctrl_add = ctrl.clone();

    let mut root = view()
        .flex_col()
        .w_full()
        .gap(px(BLOCK_GAP))
        // Header row
        .child(
            view()
                .window_drag(true)
                .mb(px(HEADER_BOTTOM_MARGIN))
                .flex_row()
                .items_end()
                .justify_between()
                .gap(px(HEADER_GAP))
                .flex_wrap()
                .child(
                    view()
                        .flex_col()
                        .gap(px(3.0))
                        .flex_1()
                        .child(page_title("Overview"))
                        .child(
                            text(summary)
                                .test_id("overview-summary")
                                .text_color(p.muted)
                                .tabular_nums(),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            app_button(
                                SYNC_ALL_NOW_LABEL,
                                BtnKind::Default,
                                false,
                                ready_count == 0,
                                Some(IconKind::Play),
                                (ready_count == 0).then_some("No mappings are ready and idle"),
                                move || ctrl_sync_ready.send(UiCommand::SyncReadyMappings),
                            )
                            .test_id("sync-ready-btn"),
                        )
                        .child(
                            app_button(
                                "Add mapping…",
                                BtnKind::Primary,
                                false,
                                false,
                                Some(IconKind::Plus),
                                None,
                                move || ctrl_add.open_wizard(),
                            )
                            .test_id("add-mapping-btn"),
                        ),
                ),
        );

    if !snap.queue_order.is_empty() {
        root = root.child(
            text(format!("{} queued", snap.queue_order.len()))
                .test_id("overview-queued")
                .text_color(p.muted),
        );
    }
    if snap.checking_folders {
        root = root.child(text("Checking folders…").text_color(p.muted));
    }

    // Scheduling paused banner (§5.2 variant + D1)
    if snap.scheduling_paused && !snap.restart_required {
        let ctrl_resume_sched = ctrl.clone();
        let active_note = snap
            .active_run
            .as_ref()
            .map(|r| format!(" {} finishes its current run.", r.mapping_name))
            .unwrap_or_default();
        root = root.child(
            view()
                .test_id("scheduling-paused-banner")
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .bg(p.neu_bg)
                .border_1()
                .border_color(p.neu_bd)
                .rounded(px(10.0))
                .px(px(14.0))
                .py(px(10.0))
                .child(status_pill(IconKind::Pause, "Paused", Tone::Neutral))
                .child(
                    text(format!(
                        "Scheduling paused. No mapping starts on its own. Sync now still works.{active_note}"
                    ))
                    .flex_1()
                    .text_size(px(S_COMPACT))
                    .text_color(p.fg),
                )
                .child(app_button(
                    "Resume scheduling",
                    BtnKind::Default,
                    true,
                    ctrl.scheduling_request.get().is_some() || ctrl.quitting.get(),
                    None,
                    None,
                    move || ctrl_resume_sched.send(UiCommand::SetSchedulingPaused(false)),
                )),
        );
    }

    // Volume groups: Internal SSD first, then external drives in stable order (§5.2)
    let mut ordered_vols: Vec<&VolumeSnapshot> = snap.volumes.iter().collect();
    ordered_vols.sort_by_key(|v| match v.identity.kind {
        VolumeKind::Internal => 0u8,
        VolumeKind::External => 1u8,
    });

    for vol in ordered_vols {
        let rows = snap.mappings_for_volume(&vol.identity);
        if rows.is_empty() {
            continue;
        }
        root = root.child(volume_group_card(ctrl.clone(), snap, vol, &rows));
    }

    // Additional §6 Readiness × Execution × Intent states (shown in AllStates demo preset)
    let variants = snap.variant_showcase_mappings();
    if !variants.is_empty() {
        root = root.child(state_variants_card(ctrl.clone(), snap, &variants));
    }

    root
}

fn volume_group_card(
    ctrl: AppController,
    snap: &UiSnapshot,
    vol: &VolumeSnapshot,
    rows: &[&MappingSnapshot],
) -> View {
    let p = Palette::current();
    let missing = !vol.connected;
    let kind_label = match vol.identity.kind {
        VolumeKind::Internal => "Internal",
        VolumeKind::External => "External",
    };
    let drive_icon = if missing {
        IconKind::DriveMissing
    } else if vol.identity.kind == VolumeKind::Internal {
        IconKind::DriveInternal
    } else {
        IconKind::DriveExternal
    };
    let count_word = if rows.len() == 1 {
        "1 mapping".to_owned()
    } else {
        format!("{} mappings", rows.len())
    };

    let header_bg = if missing { p.attn_bg } else { p.sunk };
    let icon_border = if missing { p.attn_bd } else { p.hair };
    let icon_tint = if missing { p.attn } else { p.muted };

    let vol_a11y = if missing {
        format!("{}, not connected", vol.display_name)
    } else if vol.low_space {
        format!(
            "{}, connected, {} free, low",
            vol.display_name, vol.free_label
        )
    } else {
        format!("{}, connected, {} free", vol.display_name, vol.free_label)
    };

    let cap_block = if missing || vol.total_gb == 0 {
        view().w(px(180.0)).items_end().child(
            text("Free space unknown")
                .text_size(px(S_CAPTION))
                .text_color(p.muted),
        )
    } else {
        let cap_text = if vol.low_space {
            format!("Low space: {} free of {}", vol.free_label, vol.total_label)
        } else {
            format!("{} free of {}", vol.free_label, vol.total_label)
        };
        let cap_color = if vol.low_space { p.attn } else { p.muted };
        view()
            .w(px(195.0))
            .flex_col()
            .items_end()
            .gap(px(3.0))
            .child(capacity_meter(
                vol.used_percent,
                vol.low_space,
                cap_text.clone(),
                180.0,
            ))
            .child(
                text(cap_text)
                    .text_size(px(S_CAPTION))
                    .text_color(cap_color)
                    .tabular_nums(),
            )
    };

    let cap_block = cap_block.child(
        text(vol.filesystem.clone())
            .text_size(px(S_CAPTION))
            .text_color(p.muted),
    );
    let meta_block = if missing {
        let last_seen = vol.last_seen_label.as_deref().unwrap_or("earlier");
        let all_paused = !rows.is_empty()
            && rows
                .iter()
                .all(|m| m.state.intent == sync_core::Intent::Paused);
        let any_paused = rows
            .iter()
            .any(|m| m.state.intent == sync_core::Intent::Paused);
        let reconnect_note = if all_paused {
            format!("Last seen {last_seen} · paused mappings stay paused when it returns")
        } else if any_paused {
            format!("Last seen {last_seen} · connect it to continue unpaused mappings")
        } else {
            format!("Last seen {last_seen} · connect it and sync continues on its own")
        };
        view()
            .flex_1()
            .flex_col()
            .gap(px(2.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        text(vol.display_name.clone())
                            .text_size(px(S_CARD_TITLE))
                            .font_weight(W_TITLE)
                            .text_color(p.fg),
                    )
                    .child(status_pill(
                        IconKind::DriveMissing,
                        "Not connected",
                        Tone::Attn,
                    )),
            )
            .child(
                text(reconnect_note)
                    .text_size(px(S_SMALL))
                    .text_color(p.attn),
            )
    } else {
        view()
            .flex_1()
            .flex_col()
            .gap(px(1.0))
            .child(
                text(vol.display_name.clone())
                    .text_size(px(S_CARD_TITLE))
                    .font_weight(W_TITLE)
                    .text_color(p.fg),
            )
            .child(
                text(format!("{kind_label} · connected · {count_word}"))
                    .text_size(px(S_SMALL))
                    .text_color(p.muted),
            )
    };

    let mut body = table_body().flex_col().w_full();
    for (idx, mapping) in rows.iter().enumerate() {
        body = body.child(mapping_row(ctrl.clone(), snap, mapping, idx > 0));
    }

    view()
        .bg(p.card)
        .border_1()
        .border_color(p.hair)
        .rounded(px(12.0))
        .overflow_hidden()
        .flex_col()
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .px(px(16.0))
                .py(px(11.0))
                .bg(header_bg)
                .border_b_1()
                .border_color(p.hair)
                .child(
                    view()
                        .w(px(30.0))
                        .h(px(30.0))
                        .rounded(px(8.0))
                        .bg(p.bg)
                        .border_1()
                        .border_color(icon_border)
                        .items_center()
                        .justify_center()
                        .flex_none()
                        .child(icon(drive_icon, 17.0, icon_tint)),
                )
                .child(meta_block)
                .child(cap_block),
        )
        .child(table().accessibility_label(vol_a11y).w_full().child(body))
}

fn state_variants_card(ctrl: AppController, snap: &UiSnapshot, rows: &[&MappingSnapshot]) -> View {
    let p = Palette::current();
    let mut body = table_body().flex_col().w_full();
    for (idx, mapping) in rows.iter().enumerate() {
        body = body.child(mapping_row(ctrl.clone(), snap, mapping, idx > 0));
    }

    view()
        .bg(p.card)
        .border_1()
        .border_color(p.hair)
        .rounded(px(12.0))
        .overflow_hidden()
        .flex_col()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(16.0))
                .py(px(10.0))
                .bg(p.sunk)
                .border_b_1()
                .border_color(p.hair)
                .child(
                    view()
                        .flex_col()
                        .gap(px(1.0))
                        .child(
                            text("Additional mapping states (demo showcase)")
                                .font_weight(W_TITLE)
                                .text_color(p.fg),
                        )
                        .child(
                            text("Wrong disk, Draft, Needs initialization, Not run yet, Queued, Running + paused, Stopping, and Retry pending")
                                .text_size(px(S_CAPTION))
                                .text_color(p.muted),
                        ),
                ),
        )
        .child(
            table()
                .accessibility_label("Additional mapping states")
                .w_full()
                .child(body),
        )
}

fn mapping_row(
    ctrl: AppController,
    snap: &UiSnapshot,
    m: &MappingSnapshot,
    top_border: bool,
) -> nsh_base::TableRowElement {
    let p = Palette::current();
    let pres = m.presented_status(snap.active_run.as_ref(), snap.scheduling_paused);
    let id_detail = m.id.clone();
    let id_row = m.id.clone();
    let ctrl_row = ctrl.clone();
    let ctrl_name = ctrl.clone();
    let is_draft = pres.is_draft;

    const IDENTITY_WIDTH: f32 = 170.0;
    const STATUS_WIDTH: f32 = 220.0;
    const LAST_WIDTH: f32 = 128.0;
    const ACTION_WIDTH: f32 = 168.0;
    const ROW_GAP: f32 = 14.0;

    // Keep the mockup column proportions (1.3fr / 1.7fr / 128 / 168) at normal and wide
    // widths; at the minimum window width, shrink identity/status/last down to readable
    // minimums while keeping actions fixed at 168 pt so buttons wrap inside their cell
    // rather than spilling left over the timestamp column.
    // Column 1: status dot + name link + cloud path + local path (both in Paper Mono)
    let path_tid = format!("path-{}", m.id);
    let col_identity = table_cell()
        .test_id(&format!("overview-identity-{}", m.id))
        .flex_auto()
        .flex_grow(1.3)
        .w(px(IDENTITY_WIDTH))
        .min_w(px(108.0))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .child(status_dot(pres.icon, pres.pill_tone))
        .child(
            view()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .child(if is_draft {
                    text(m.display_name.clone())
                        .text_size(px(S_LEAD))
                        .font_weight(W_STRONG)
                        .text_color(p.fg)
                        .into_element()
                } else {
                    name_link(m.display_name.clone(), S_LEAD, move || {
                        ctrl_name.navigate(ScreenRoute::MappingDetail(id_detail.clone()));
                    })
                    .test_id(&format!("open-detail-{}", m.id))
                    .into_element()
                })
                .child(mono_path(m.cloud_path.clone()).test_id(&path_tid))
                .child(mono_path(format!("↳ {}", m.local_path))),
        );

    // Column 2: status pill + status line + why/next line + optional thin indeterminate bar
    let mut col_status = table_cell()
        .test_id(&format!("overview-status-{}", m.id))
        .flex_auto()
        .flex_grow(1.7)
        .w(px(STATUS_WIDTH))
        .min_w(px(130.0))
        .overflow_hidden()
        .flex_col()
        .gap(px(3.0));

    if let Some(pill_label) = &pres.pill_label {
        col_status = col_status.child(view().flex_row().child(status_pill(
            pres.icon,
            pill_label.clone(),
            pres.pill_tone,
        )));
    }
    col_status = col_status.child(
        text(pres.status_line.clone())
            .w_full()
            .font_weight(W_EMPH)
            .text_color(p.fg)
            .tabular_nums(),
    );

    match (&pres.why_line, pres.secondary_link) {
        (Some(why), None) => {
            col_status = col_status.child(
                text(why.clone())
                    .w_full()
                    .number_of_lines(3)
                    .text_overflow(EllipsizeMode::Tail)
                    .text_size(px(S_SMALL))
                    .text_color(p.muted),
            );
        }
        (why_opt, Some(link)) => {
            let ctrl_link = ctrl.clone();
            let id_rec = m.id.clone();
            let mut why_row = view()
                .w_full()
                .min_w(px(0.0))
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(4.0));
            if let Some(why) = why_opt {
                why_row = why_row.child(
                    text(format!("{why} ·"))
                        .max_w(relative(1.0))
                        .flex_shrink(1.0)
                        .number_of_lines(3)
                        .text_overflow(EllipsizeMode::Tail)
                        .text_size(px(S_SMALL))
                        .text_color(p.muted),
                );
            }
            why_row = why_row.child(link_button(link.label(), S_SMALL, move || match link {
                StatusLink::StartRecovery => ctrl_link.open_recovery(id_rec.clone()),
                StatusLink::ShowConflicts | StatusLink::Reconnect | StatusLink::ReviewEndpoint => {
                    ctrl_link.navigate(ScreenRoute::Attention)
                }
            }));
            col_status = col_status.child(why_row);
        }
        (None, None) => {
            if !snap.scheduling_paused
                && m.scheduling_enabled
                && m.state.readiness() == Readiness::Ready
                && m.state.execution == Execution::Idle
                && m.state.intent == Intent::Enabled
            {
                if m.change_watch
                    .as_ref()
                    .is_some_and(|watch| watch.pending_at.is_some())
                {
                    col_status = col_status.child(
                        text(CHANGE_NOTICED_LABEL)
                            .w_full()
                            .text_size(px(S_SMALL))
                            .text_color(p.muted),
                    );
                } else if let Some(check) = m.next_check {
                    let clock = ctrl.schedule_clock;
                    col_status = col_status.child(dynamic(move || {
                        text(check.label(clock.get(), true))
                            .w_full()
                            .text_size(px(S_SMALL))
                            .text_color(p.muted)
                            .into_element()
                    }));
                }
            }
        }
    }

    if m.state.execution == Execution::Running {
        let progress = snap
            .active_run
            .as_ref()
            .filter(|run| run.mapping_id == m.id)
            .and_then(|run| run.transfer_progress());
        col_status = col_status.child(
            view().max_w(px(220.0)).pt(px(2.0)).child(progress_bar(
                progress
                    .and_then(|progress| progress.percent())
                    .map(f32::from),
                4.0,
                if progress.is_some() {
                    format!("Transferring {}", m.display_name)
                } else {
                    format!("Scanning {}", m.display_name)
                },
            )),
        );
    }
    if m.awaiting_first_sync_retry()
        && let Some(label) = m.first_sync_progress_label()
    {
        col_status = col_status.child(
            text(label)
                .w_full()
                .text_size(px(S_SMALL))
                .text_color(p.muted),
        );
    }
    if let Some(run_id) = m
        .recovery_run_id
        .as_ref()
        .or_else(|| m.unreviewed_conflicts.as_ref().map(|run| &run.run_id))
        .or_else(|| m.latest_inspectable_run_id())
    {
        col_status = col_status.child(
            view().items_start().child(
                super::run_details_link(&ctrl, &m.id, run_id, S_SMALL)
                    .test_id(&format!("overview-run-details-{}", m.id)),
            ),
        );
    }

    // Column 3: last completed timestamp
    let col_last = table_cell()
        .test_id(&format!("overview-last-{}", m.id))
        .w(px(LAST_WIDTH))
        .min_w(px(108.0))
        .flex_shrink(1.0)
        .overflow_hidden()
        .flex_col()
        .gap(px(1.0))
        .child(
            text(m.last_completed_label.clone())
                .w_full()
                .number_of_lines(1)
                .text_overflow(EllipsizeMode::Tail)
                .text_size(px(S_COMPACT))
                .font_weight(W_EMPH)
                .text_color(p.fg)
                .tabular_nums(),
        )
        .child(if m.last_completed_label != "Never" {
            text(if m.was_stopped() {
                "last run"
            } else {
                "last completed"
            })
            .w_full()
            .number_of_lines(1)
            .text_overflow(EllipsizeMode::Tail)
            .text_size(px(S_SMALL))
            .text_color(p.muted)
            .into_element()
        } else {
            view().into_element()
        });

    // Column 4: action buttons (§6 table)
    let mut col_actions = table_cell()
        .test_id(&format!("overview-actions-{}", m.id))
        .w(px(ACTION_WIDTH))
        .flex_none()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(6.0));

    if m.awaiting_first_sync_retry() {
        col_actions = col_actions.child(super::continue_first_sync_now(&ctrl, &m.id));
    } else if m.can_continue_adoption() {
        col_actions = col_actions.child(super::continue_folder_setup(
            &ctrl,
            &m.id,
            &format!("continue-adoption-{}", m.id),
        ));
    } else if m.uses_manual_first_sync_resume() {
        for btn in super::stopped_first_sync_buttons(&ctrl, &m.id, &m.display_name) {
            col_actions = col_actions.child(btn);
        }
    } else if pres.is_draft {
        let ctrl_cont = ctrl.clone();
        let ctrl_disc = ctrl.clone();
        let id_cont = m.id.clone();
        let id_disc = m.id.clone();
        col_actions = col_actions
            .child(
                app_button(
                    "Continue setup…",
                    BtnKind::Default,
                    true,
                    false,
                    None,
                    None,
                    move || {
                        ctrl_cont.send(UiCommand::ResumeDraft(id_cont.clone()));
                        ctrl_cont.navigate(ScreenRoute::AddMapping);
                    },
                )
                .test_id(&format!("continue-setup-{}", m.id)),
            )
            .child(
                app_button(
                    "Discard draft",
                    BtnKind::Default,
                    true,
                    false,
                    None,
                    None,
                    move || ctrl_disc.send(UiCommand::DiscardDraft(id_disc.clone())),
                )
                .test_id(&format!("discard-draft-{}", m.id)),
            );
    } else if pres.needs_init && !m.adoption_pending {
        let ctrl_init = ctrl.clone();
        let id_init = m.id.clone();
        col_actions = col_actions.child(
            app_button(
                "Finish setup…",
                BtnKind::Default,
                true,
                false,
                None,
                None,
                move || {
                    ctrl_init.send(UiCommand::FinishSetup(id_init.clone()));
                    ctrl_init.navigate(ScreenRoute::AddMapping);
                },
            )
            .test_id(&format!("finish-setup-{}", m.id)),
        );
    } else if pres.show_stop {
        let ctrl_stop = ctrl.clone();
        let id_stop = m.id.clone();
        col_actions = col_actions.child(
            app_button(
                "Stop",
                BtnKind::Default,
                true,
                false,
                Some(IconKind::Stop),
                None,
                move || ctrl_stop.send(UiCommand::StopRun(id_stop.clone())),
            )
            .test_id(&format!("stop-{}", m.id)),
        );
    } else if pres.show_force_stop {
        let ctrl_fs = ctrl.clone();
        let id_fs = m.id.clone();
        let name_fs = m.display_name.clone();
        col_actions = col_actions.child(
            app_button(
                "Force stop…",
                BtnKind::Default,
                true,
                false,
                None,
                None,
                move || ctrl_fs.confirm_force_stop(id_fs.clone(), name_fs.clone()),
            )
            .test_id(&format!("force-stop-{}", m.id)),
        );
    } else if !m.was_stopped() || m.state.readiness() != Readiness::NeedsInitialization {
        let ctrl_sync = ctrl.clone();
        let id_sync = m.id.clone();
        col_actions = col_actions.child(
            app_button(
                "Sync now",
                BtnKind::Default,
                true,
                snap.restart_required || !pres.sync_now_enabled,
                None,
                pres.sync_now_tooltip,
                move || ctrl_sync.send(UiCommand::SyncNow(id_sync.clone())),
            )
            .test_id(&format!("sync-now-{}", m.id)),
        );
    }

    if pres.show_pause {
        let ctrl_pause = ctrl.clone();
        let id_pause = m.id.clone();
        col_actions = col_actions.child(
            app_button(
                "Pause",
                BtnKind::Default,
                true,
                false,
                None,
                None,
                move || ctrl_pause.send(UiCommand::PauseMapping(id_pause.clone())),
            )
            .test_id(&format!("pause-{}", m.id)),
        );
    } else if pres.show_resume {
        let ctrl_resume = ctrl.clone();
        let id_resume = m.id.clone();
        col_actions = col_actions.child(
            app_button(
                "Resume",
                BtnKind::Default,
                true,
                false,
                None,
                None,
                move || ctrl_resume.send(UiCommand::ResumeMapping(id_resume.clone())),
            )
            .test_id(&format!("resume-{}", m.id)),
        );
    }

    let mut inner = view()
        .w_full()
        .flex_row()
        .items_center()
        .gap(px(ROW_GAP))
        .px(px(16.0))
        .py(px(11.0))
        .min_h(px(52.0))
        .hover(|s| s.bg(NEUTRAL_HOVER.opacity(0.04)))
        .focus_visible(focus_ring)
        .child(col_identity)
        .child(col_status)
        .child(col_last)
        .child(col_actions);

    if !is_draft {
        inner = inner.on_press(move || {
            ctrl_row.navigate(ScreenRoute::MappingDetail(id_row.clone()));
        });
    }

    let mut row = table_row()
        .test_id(&format!("overview-row-{}", m.id))
        .w_full()
        .child(inner);
    if top_border {
        row = row.border_t_1().border_color(p.hair);
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contract::StatusModifier,
        demo::DemoSource,
        theme::{LH_BODY, PAGE_SIDE_PADDING, S_BODY, SIDEBAR_WIDTH, W_BODY},
    };
    use nsh_core::{Bounds, Points, element::Root};
    use nsh_engine::EngineConfig;
    use nsh_testing::{Headless, LayoutNode};
    use std::rc::Rc;
    use sync_core::{MappingId, RunId};

    const LONG_AUTH_ERROR: &str = "googleapi: Error 401: Request had invalid authentication credentials. Expected OAuth 2 access token, login cookie or other valid authentication credential. See https://developers.google.com/identity/sign-in/web/devconsole-project. More details: Reason: authError, Location: Authorization, LocationType: header, Message: Invalid Credentials";

    #[component]
    fn OverviewLayoutFixture() -> impl IntoElement {
        let demo = Rc::new(DemoSource::default());
        let ctrl = AppController::new_demo(demo);
        let mut snap = ctrl.snapshot.get_untracked();
        if let Some(stopped) = snap
            .mappings
            .iter_mut()
            .find(|m| m.id == MappingId::new("notes-stopped"))
        {
            stopped.last_completed_label = "06 Dec 22:07".to_owned();
            stopped.last_engine_run_id = Some(RunId::new("run-stopped-auth-401"));
            stopped.modifier = StatusModifier::StoppedFirstSync(sync_manager::StoppedFirstSync {
                files_copied: 165,
                total_files: Some(174),
                cause: Some(LONG_AUTH_ERROR.to_owned()),
            });
        }
        // Also exercise adoption-pending ("Continue folder setup") and first-sync-retry ("Continue now" + "Pause").
        if let Some(base) = snap
            .mappings
            .iter()
            .find(|m| m.id == MappingId::new("notes-init"))
            .cloned()
        {
            let mut adopt = base.clone();
            adopt.id = MappingId::new("adopt-pending");
            adopt.display_name = "Adopted".to_owned();
            adopt.adoption_pending = true;
            adopt.last_completed_label = "06 Dec 22:07".to_owned();
            snap.mappings.push(adopt);

            let mut retry = base;
            retry.id = MappingId::new("first-sync-retry");
            retry.display_name = "RetryInit".to_owned();
            retry.last_completed_label = "06 Dec 22:07".to_owned();
            retry.upload_limit_resume_at = Some(chrono::Utc::now() + chrono::Duration::hours(2));
            retry.first_sync_progress = Some(sync_manager::FirstSyncProgress {
                files_copied: 40,
                total_files: Some(100),
                bytes_copied: Some(1024),
                total_bytes: Some(4096),
            });
            snap.mappings.push(retry);
        }
        ctrl.apply_snapshot(snap);

        view()
            .w_full()
            .text_size(px(S_BODY))
            .line_height(LH_BODY)
            .font_weight(W_BODY)
            .tabular_nums()
            .pl(px(SIDEBAR_WIDTH + PAGE_SIDE_PADDING))
            .pr(px(PAGE_SIDE_PADDING))
            .child(overview_view(ctrl))
    }

    #[component]
    fn DetailStoppedLayoutFixture() -> impl IntoElement {
        let demo = Rc::new(DemoSource::default());
        let ctrl = AppController::new_demo(demo);
        let mut snap = ctrl.snapshot.get_untracked();
        if let Some(stopped) = snap
            .mappings
            .iter_mut()
            .find(|m| m.id == MappingId::new("notes-stopped"))
        {
            stopped.last_completed_label = "06 Dec 22:07".to_owned();
            stopped.last_engine_run_id = Some(RunId::new("run-stopped-auth-401"));
            stopped.modifier = StatusModifier::StoppedFirstSync(sync_manager::StoppedFirstSync {
                files_copied: 165,
                total_files: Some(174),
                cause: Some(LONG_AUTH_ERROR.to_owned()),
            });
        }
        ctrl.apply_snapshot(snap);

        view()
            .test_id("detail-fixture-root")
            .w_full()
            .text_size(px(S_BODY))
            .line_height(LH_BODY)
            .font_weight(W_BODY)
            .tabular_nums()
            .pl(px(SIDEBAR_WIDTH + PAGE_SIDE_PADDING))
            .pr(px(PAGE_SIDE_PADDING))
            .child(crate::screens::detail::detail_view(
                ctrl,
                MappingId::new("notes-stopped"),
            ))
    }

    #[component]
    fn AttentionLayoutFixture() -> impl IntoElement {
        let demo = Rc::new(DemoSource::default());
        let ctrl = AppController::new_demo(demo);

        view()
            .test_id("attention-fixture-root")
            .w_full()
            .text_size(px(S_BODY))
            .line_height(LH_BODY)
            .font_weight(W_BODY)
            .tabular_nums()
            .pl(px(SIDEBAR_WIDTH + PAGE_SIDE_PADDING))
            .pr(px(PAGE_SIDE_PADDING))
            .child(crate::screens::attention::attention_view(ctrl))
    }

    fn start_fixture<C: Component + 'static>(width: f32, height: f32) -> Headless
    where
        C::Props: Default,
    {
        let mut config = EngineConfig::new(Root::of::<C>());
        config.viewport = size(px(width), px(height));
        #[cfg(target_os = "macos")]
        let mut app =
            Headless::start_with_text_engine(config, nsh_platform_macos::CoreTextEngine::default)
                .unwrap();
        #[cfg(not(target_os = "macos"))]
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        app
    }

    fn start_fixture_approx<C: Component + 'static>(width: f32, height: f32) -> Headless
    where
        C::Props: Default,
    {
        let mut config = EngineConfig::new(Root::of::<C>());
        config.viewport = size(px(width), px(height));
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        app
    }

    fn measure_single_line_width(text: &nsh_core::AttributedText, approx: bool) -> f32 {
        use nsh_core::TextEngine;
        let mut unbounded = text.clone();
        unbounded.max_lines = 0;
        if approx {
            let engine = nsh_core::ApproxTextEngine;
            let prepared = engine.prepare(&unbounded);
            engine.measure(&prepared, None).width.0
        } else {
            #[cfg(target_os = "macos")]
            {
                let engine = nsh_platform_macos::CoreTextEngine::default();
                let prepared = engine.prepare(&unbounded);
                engine.measure(&prepared, None).width.0
            }
            #[cfg(not(target_os = "macos"))]
            {
                let engine = nsh_core::ApproxTextEngine;
                let prepared = engine.prepare(&unbounded);
                engine.measure(&prepared, None).width.0
            }
        }
    }

    fn find_node<'a>(nodes: &'a [LayoutNode], id: &str, ctx: &str) -> &'a LayoutNode {
        nodes
            .iter()
            .find(|n| n.test_id.as_deref() == Some(id))
            .unwrap_or_else(|| panic!("missing {id} ({ctx})"))
    }

    fn assert_disjoint_horizontal(left: &LayoutNode, right: &LayoutNode, label: &str, ctx: &str) {
        let l_right = left.bounds.origin.x.0 + left.bounds.size.width.0;
        let r_left = right.bounds.origin.x.0;
        assert!(
            l_right <= r_left + 0.5,
            "{ctx}: {label} overlap — left {:?} ({:?}) right edge {l_right:.2} > right {:?} ({:?}) left edge {r_left:.2}",
            left.test_id,
            left.bounds,
            right.test_id,
            right.bounds,
        );
    }

    fn assert_contained(parent: &LayoutNode, child: &LayoutNode, ctx: &str) {
        let margin = 0.5;
        let p: Bounds<Points> = parent.bounds;
        let c: Bounds<Points> = child.bounds;
        assert!(
            c.origin.x.0 >= p.origin.x.0 - margin
                && c.origin.x.0 + c.size.width.0 <= p.origin.x.0 + p.size.width.0 + margin
                && c.origin.y.0 >= p.origin.y.0 - margin
                && c.origin.y.0 + c.size.height.0 <= p.origin.y.0 + p.size.height.0 + margin,
            "{ctx}: {:?} {:?} spills outside {:?} {:?}",
            child.test_id,
            c,
            parent.test_id,
            p,
        );
    }

    fn assert_pair_disjoint_2d(a: &LayoutNode, b: &LayoutNode, ctx: &str) {
        let ab = a.bounds;
        let bb = b.bounds;
        let horiz_overlap = ab.origin.x.0 < bb.origin.x.0 + bb.size.width.0 - 0.5
            && bb.origin.x.0 < ab.origin.x.0 + ab.size.width.0 - 0.5;
        let vert_overlap = ab.origin.y.0 < bb.origin.y.0 + bb.size.height.0 - 0.5
            && bb.origin.y.0 < ab.origin.y.0 + ab.size.height.0 - 0.5;
        assert!(
            !(horiz_overlap && vert_overlap),
            "{ctx}: {:?} ({ab:?}) overlaps {:?} ({bb:?})",
            a.test_id,
            b.test_id
        );
    }

    fn descendants(nodes: &[LayoutNode], ancestor_id: nsh_core::NodeId) -> Vec<&LayoutNode> {
        let mut out = Vec::new();
        let mut stack = vec![ancestor_id];
        while let Some(cur) = stack.pop() {
            for n in nodes {
                if n.parent == cur {
                    out.push(n);
                    stack.push(n.id);
                }
            }
        }
        out
    }

    fn check_overview_layout(nodes: &[LayoutNode], width: f32, approx: bool, ctx: &str) {
        // Every Overview row on screen must have disjoint cells and contained action buttons.
        let row_ids: Vec<String> = nodes
            .iter()
            .filter_map(|n| n.test_id.as_deref())
            .filter_map(|id| id.strip_prefix("overview-row-"))
            .map(ToOwned::to_owned)
            .collect();
        assert!(
            row_ids.contains(&"notes-stopped".to_owned()),
            "{ctx}: missing notes-stopped row"
        );
        assert!(
            row_ids.contains(&"documents".to_owned()),
            "{ctx}: missing documents row"
        );

        let mut expected_last_x: Option<f32> = None;
        let mut expected_actions_x: Option<f32> = None;

        for id in &row_ids {
            let row_ctx = format!("{ctx} row={id}");
            let row = find_node(nodes, &format!("overview-row-{id}"), &row_ctx);
            let identity = find_node(nodes, &format!("overview-identity-{id}"), &row_ctx);
            let status = find_node(nodes, &format!("overview-status-{id}"), &row_ctx);
            let last = find_node(nodes, &format!("overview-last-{id}"), &row_ctx);
            let actions = find_node(nodes, &format!("overview-actions-{id}"), &row_ctx);

            assert_contained(row, identity, &row_ctx);
            assert_contained(row, status, &row_ctx);
            assert_contained(row, last, &row_ctx);
            assert_contained(row, actions, &row_ctx);
            assert_disjoint_horizontal(identity, status, "identity vs status", &row_ctx);
            assert_disjoint_horizontal(status, last, "status vs last", &row_ctx);
            assert_disjoint_horizontal(last, actions, "last vs actions", &row_ctx);

            // Columns align consistently across every row.
            match expected_last_x {
                None => expected_last_x = Some(last.bounds.origin.x.0),
                Some(x) => assert!(
                    (last.bounds.origin.x.0 - x).abs() <= 0.5,
                    "{row_ctx}: col_last x={} drifted from {x}",
                    last.bounds.origin.x.0
                ),
            }
            match expected_actions_x {
                None => expected_actions_x = Some(actions.bounds.origin.x.0),
                Some(x) => assert!(
                    (actions.bounds.origin.x.0 - x).abs() <= 0.5,
                    "{row_ctx}: col_actions x={} drifted from {x}",
                    actions.bounds.origin.x.0
                ),
            }

            // Every direct action child stays strictly inside col_actions and doesn't overlap siblings.
            let direct_actions: Vec<&LayoutNode> =
                nodes.iter().filter(|n| n.parent == actions.id).collect();
            for (i, btn) in direct_actions.iter().enumerate() {
                assert_contained(actions, btn, &row_ctx);
                assert_disjoint_horizontal(last, btn, "last vs action button", &row_ctx);
                for other in direct_actions.iter().skip(i + 1) {
                    assert_pair_disjoint_2d(btn, other, &row_ctx);
                }
            }
        }

        // Specific assertions for the stopped-first-sync row with long error.
        let status = find_node(nodes, "overview-status-notes-stopped", ctx);
        let last = find_node(nodes, "overview-last-notes-stopped", ctx);
        let actions = find_node(nodes, "overview-actions-notes-stopped", ctx);
        let resume_btn = find_node(nodes, "resume-first-sync-notes-stopped", ctx);
        let remove_btn = find_node(nodes, "remove-stopped-first-sync-notes-stopped", ctx);

        assert_contained(actions, resume_btn, ctx);
        assert_contained(actions, remove_btn, ctx);
        assert_disjoint_horizontal(last, resume_btn, "last vs resume button", ctx);
        assert_disjoint_horizontal(last, remove_btn, "last vs remove button", ctx);
        assert_pair_disjoint_2d(resume_btn, remove_btn, ctx);

        // Last-completed date ("06 Dec 22:07") and subtitle ("last completed") stay on two
        // unclipped single lines inside col_last.
        let last_texts: Vec<&LayoutNode> = descendants(nodes, last.id)
            .into_iter()
            .filter(|n| n.text.is_some())
            .collect();
        assert_eq!(
            last_texts.len(),
            2,
            "{ctx}: expected 2 text lines in col_last"
        );
        for child in last_texts {
            let t = child.text.as_ref().unwrap();
            assert_contained(last, child, ctx);
            assert!(
                child.bounds.size.height.0 <= 24.0,
                "{ctx}: col_last text {:?} wrapped: {:?}",
                t.text.text,
                child.bounds
            );
            let needed_w = measure_single_line_width(&t.text, approx);
            assert!(
                needed_w <= t.content.size.width.0 + 0.5,
                "{ctx}: col_last text {:?} clipped — needs {needed_w:.2}pt, box has {:.2}pt",
                t.text.text,
                t.content.size.width.0
            );
        }

        // Long error text is present and clamped to <= 3 lines so it does not dominate the row.
        let err_node = descendants(nodes, status.id)
            .into_iter()
            .find(|n| {
                n.text
                    .as_ref()
                    .is_some_and(|t| t.text.text.contains("googleapi: Error 401"))
            })
            .unwrap_or_else(|| panic!("{ctx}: missing long error text in col_status"));
        assert_contained(status, err_node, ctx);
        let err_text = err_node.text.as_ref().unwrap();
        assert!(
            err_text.text.max_lines > 0 && err_text.text.max_lines <= 3,
            "{ctx}: expected long error clamped to 2-3 lines, got max_lines={}",
            err_text.text.max_lines
        );
        assert!(
            err_node.bounds.size.height.0 <= 62.0,
            "{ctx}: long error height {} exceeds 3-line budget",
            err_node.bounds.size.height.0
        );

        // Normal row mockup proportions preserved at default & wide widths.
        if width >= 1080.0 {
            let doc_last = find_node(nodes, "overview-last-documents", ctx);
            let doc_actions = find_node(nodes, "overview-actions-documents", ctx);
            let doc_sync = find_node(nodes, "sync-now-documents", ctx);
            let doc_pause = find_node(nodes, "pause-documents", ctx);
            assert!(
                (doc_last.bounds.size.width.0 - 128.0).abs() <= 0.5,
                "{ctx}: normal row col_last width changed: {:?}",
                doc_last.bounds
            );
            assert!(
                (doc_actions.bounds.size.width.0 - 168.0).abs() <= 0.5,
                "{ctx}: normal row col_actions width changed: {:?}",
                doc_actions.bounds
            );
            assert!(
                (doc_sync.bounds.origin.y.0 - doc_pause.bounds.origin.y.0).abs() <= 0.5,
                "{ctx}: normal row buttons should stay side-by-side: sync={:?} pause={:?}",
                doc_sync.bounds,
                doc_pause.bounds
            );
        }
    }

    #[test]
    fn overview_stopped_first_sync_long_error_columns_do_not_overlap() {
        for (width, height) in [
            (860.0, 580.0),
            (1080.0, 740.0),
            (1280.0, 800.0),
            (1600.0, 900.0),
        ] {
            let ctx = format!("native {width}x{height}");
            let app = start_fixture::<OverviewLayoutFixture>(width, height);
            check_overview_layout(&app.screen().layout_nodes(), width, false, &ctx);

            let approx_ctx = format!("approx {width}x{height}");
            let approx_app = start_fixture_approx::<OverviewLayoutFixture>(width, height);
            check_overview_layout(
                &approx_app.screen().layout_nodes(),
                width,
                true,
                &approx_ctx,
            );
        }
    }

    #[test]
    fn detail_and_attention_stay_within_bounds_with_shared_actions() {
        for (width, height) in [(860.0, 580.0), (1080.0, 740.0), (1280.0, 800.0)] {
            let detail_ctx = format!("detail {width}x{height}");
            let detail_app = start_fixture::<DetailStoppedLayoutFixture>(width, height);
            let detail_nodes = detail_app.screen().layout_nodes();
            let detail_root = find_node(&detail_nodes, "detail-fixture-root", &detail_ctx);
            let resume_btn = find_node(
                &detail_nodes,
                "resume-first-sync-notes-stopped",
                &detail_ctx,
            );
            let remove_btn = find_node(
                &detail_nodes,
                "remove-stopped-first-sync-notes-stopped",
                &detail_ctx,
            );
            assert_contained(detail_root, resume_btn, &detail_ctx);
            assert_contained(detail_root, remove_btn, &detail_ctx);
            assert_pair_disjoint_2d(resume_btn, remove_btn, &detail_ctx);
            let err_node = detail_nodes
                .iter()
                .find(|n| {
                    n.text
                        .as_ref()
                        .is_some_and(|t| t.text.text.contains("googleapi: Error 401"))
                })
                .unwrap_or_else(|| panic!("{detail_ctx}: missing error text on Detail"));
            assert_contained(detail_root, err_node, &detail_ctx);
            assert_pair_disjoint_2d(err_node, resume_btn, &detail_ctx);
            assert_pair_disjoint_2d(err_node, remove_btn, &detail_ctx);
            assert_eq!(
                err_node.text.as_ref().unwrap().text.max_lines,
                0,
                "{detail_ctx}: Detail should show the full unclamped error"
            );

            let attn_ctx = format!("attention {width}x{height}");
            let attn_app = start_fixture::<AttentionLayoutFixture>(width, height);
            let attn_nodes = attn_app.screen().layout_nodes();
            let attn_root = find_node(&attn_nodes, "attention-fixture-root", &attn_ctx);
            // Every visible node on Attention (cards, text, and action buttons) stays within root.
            for node in &attn_nodes {
                if node.id != attn_root.id && !node.hidden {
                    assert_contained(attn_root, node, &attn_ctx);
                }
            }
            // Action buttons inside each Attention card's action bar stay pairwise disjoint.
            for action_bar in &attn_nodes {
                let buttons: Vec<&LayoutNode> = attn_nodes
                    .iter()
                    .filter(|n| n.parent == action_bar.id && n.bounds.size.height.0 >= 20.0)
                    .filter(|n| {
                        n.test_id.as_deref().is_some_and(|id| {
                            id.starts_with("start-recovery-")
                                || id.starts_with("attn-show-")
                                || id.starts_with("review-archive-")
                        })
                    })
                    .collect();
                for (i, a) in buttons.iter().enumerate() {
                    for b in buttons.iter().skip(i + 1) {
                        assert_pair_disjoint_2d(a, b, &attn_ctx);
                    }
                }
            }
        }
    }
}
