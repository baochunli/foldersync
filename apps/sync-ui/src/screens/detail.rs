//! Mapping detail screen (`ui-spec.md` §5.3).

use nsh_base::{
    SelectItem, SelectValue, select, table, table_body, table_cell, table_head, table_header,
    table_row,
};
use nsh_core::{
    LineHeight,
    element::desktop::{MenuItem, popup_menu},
    prelude::*,
};
use sync_core::{DEFAULT_MAX_DELETE_PERCENT, MappingId, Readiness};

use crate::contract::{
    CHANGE_NOTICED_LABEL, IconKind, MappingSnapshot, ScreenRoute, StatusLink, StatusModifier,
    UiCommand, UiSnapshot, format_bytes,
};
use crate::screens::AppController;
use crate::screens::wizard::{
    archive_file_summary, archive_time_saved, choose_folder, recovery_drive_row,
};
use crate::theme::{
    BtnKind, CARD_ACTION_MARGIN, HEADER_BOTTOM_MARGIN, HEADER_GAP, KV_ROW_GAP, Palette, S_CAPTION,
    S_COMPACT, S_SMALL, S_TINY, app_button, card, card_title, focus_ring, icon, kv_row,
    link_button, mono_text, page_title, section_label, status_pill,
};

/// Renders the Mapping detail view for `mapping_id`.
pub fn detail_view(ctrl: AppController, mapping_id: MappingId) -> impl IntoElement {
    let expanded_name_changes = signal(None::<String>);
    dynamic(move || {
        let snap = ctrl.snapshot.get();
        let Some(m) = snap.mapping(&mapping_id).cloned() else {
            return view()
                .flex_col()
                .gap(px(8.0))
                .child(link_button("‹ Overview", S_SMALL, {
                    let c = ctrl.clone();
                    move || c.navigate(ScreenRoute::Overview)
                }))
                .child(page_title("Mapping not found"))
                .into_element();
        };
        render_detail(ctrl.clone(), &snap, &m, expanded_name_changes).into_element()
    })
}

fn render_detail(
    ctrl: AppController,
    snap: &UiSnapshot,
    m: &MappingSnapshot,
    expanded_name_changes: Signal<Option<String>>,
) -> View {
    let p = Palette::current();
    let pres = m.presented_status(snap.active_run.as_ref(), snap.scheduling_paused);

    let ctrl_back = ctrl.clone();
    let ctrl_sync = ctrl.clone();
    let ctrl_pause = ctrl.clone();
    let ctrl_more = ctrl.clone();
    let ctrl_step = ctrl.clone();
    let id_sync = m.id.clone();
    let id_pause = m.id.clone();
    let id_more = m.id.clone();
    let id_step = m.id.clone();
    let name_more = m.display_name.clone();
    let local_more = m.local_path.clone();

    let mut status_row = view()
        .w_full()
        .min_w(px(0.0))
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .flex_wrap();
    if let Some(pill_label) = &pres.pill_label {
        status_row = status_row.child(status_pill(pres.icon, pill_label.clone(), pres.pill_tone));
    }
    status_row = status_row.child(
        text(pres.status_line.clone())
            .max_w(relative(1.0))
            .flex_shrink(1.0)
            .text_color(p.fg),
    );
    if let Some(link) = pres.secondary_link {
        let ctrl_l = ctrl.clone();
        let id_rec = m.id.clone();
        status_row = status_row.child(link_button(link.label(), S_COMPACT, move || match link {
            StatusLink::StartRecovery => ctrl_l.open_recovery(id_rec.clone()),
            StatusLink::ShowConflicts | StatusLink::Reconnect | StatusLink::ReviewEndpoint => {
                ctrl_l.navigate(ScreenRoute::Attention)
            }
        }));
    }

    let manual_first_sync_resume = m.uses_manual_first_sync_resume();
    if (manual_first_sync_resume || pres.icon == IconKind::Stop || m.pending_retry().is_some())
        && let Some(cause) = pres.why_line.as_ref()
    {
        status_row = status_row.child(
            text(cause.clone())
                .max_w(relative(1.0))
                .flex_shrink(1.0)
                .text_color(p.muted),
        );
    }
    if m.awaiting_first_sync_retry()
        && let Some(label) = m.first_sync_progress_label()
    {
        status_row = status_row.child(text(label).text_color(p.muted));
    }
    let name_force = m.display_name.clone();
    let primary_action = if pres.show_stop {
        Some(
            app_button(
                "Stop",
                BtnKind::Default,
                false,
                false,
                Some(IconKind::Stop),
                None,
                move || ctrl_sync.send(UiCommand::StopRun(id_sync.clone())),
            )
            .test_id("detail-stop-btn"),
        )
    } else if pres.show_force_stop {
        Some(
            app_button(
                "Force stop…",
                BtnKind::Default,
                false,
                false,
                Some(IconKind::Stop),
                None,
                move || ctrl_sync.confirm_force_stop(id_sync.clone(), name_force.clone()),
            )
            .test_id("detail-force-stop-btn"),
        )
    } else if m.was_stopped() && m.state.readiness() == Readiness::NeedsInitialization {
        None
    } else {
        Some(
            app_button(
                "Sync now",
                BtnKind::Default,
                false,
                snap.restart_required || !pres.sync_now_enabled,
                Some(IconKind::Play),
                pres.sync_now_tooltip,
                move || ctrl_sync.send(UiCommand::SyncNow(id_sync.clone())),
            )
            .test_id("detail-sync-now"),
        )
    };

    let pause_resume_action = if pres.show_resume {
        app_button(
            "Resume",
            BtnKind::Default,
            false,
            false,
            Some(IconKind::Play),
            None,
            move || ctrl_pause.send(UiCommand::ResumeMapping(id_pause.clone())),
        )
    } else {
        app_button(
            "Pause",
            BtnKind::Default,
            false,
            false,
            Some(IconKind::Pause),
            None,
            move || ctrl_pause.send(UiCommand::PauseMapping(id_pause.clone())),
        )
    };

    let folder_id = &m.cloud_folder_id;
    let cloud_url = if snap
        .accounts
        .iter()
        .any(|account| account.id == m.account_id && account.is_drive)
        && !folder_id.is_empty()
        && folder_id.len() <= 255
        && folder_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        Some(format!(
            "https://drive.google.com/drive/folders/{folder_id}"
        ))
    } else {
        m.cloud_path
            .starts_with("https://")
            .then(|| m.cloud_path.clone())
    };
    let cloud_more = cloud_url.clone();
    let has_cloud_url = cloud_url.is_some();
    let more_btn = app_button(
        "More ▾",
        BtnKind::Default,
        false,
        false,
        None,
        None,
        move || {
            let c_rev = ctrl_more.clone();
            let c_open = ctrl_more.clone();
            let c_rm = ctrl_more.clone();
            let id_rm = id_more.clone();
            let nm_rm = name_more.clone();
            let lp = local_more.clone();
            let cp = cloud_more.clone();
            drop(popup_menu(vec![
                MenuItem::new("Reveal in Finder").on_select(move || {
                    c_rev.send(UiCommand::RevealPath(lp.clone()));
                }),
                MenuItem::new("Open cloud folder")
                    .disabled(!has_cloud_url)
                    .on_select(move || {
                        if let Some(url) = &cp {
                            c_open.send(UiCommand::OpenCloudUrl(url.clone()));
                        }
                    }),
                MenuItem::separator(),
                MenuItem::new("Remove mapping…").on_select(move || {
                    c_rm.confirm_remove_mapping(id_rm.clone(), nm_rm.clone());
                }),
            ]));
        },
    )
    .test_id("detail-more-btn");

    // Locations card — derive cloud ID and volume identity status from snapshot (never hardcoded).
    let lp_reveal = m.local_path.clone();
    let c_loc_rev = ctrl.clone();
    let c_loc_open = ctrl.clone();

    let endpoint_change = if m.state.readiness() == Readiness::EndpointChanged {
        match &m.modifier {
            StatusModifier::EndpointChange {
                is_cloud,
                expected_id,
                found_id,
            } => Some((*is_cloud, expected_id.clone(), found_id.clone())),
            _ => Some((true, m.cloud_folder_id.clone(), "Unknown".to_owned())),
        }
    } else {
        None
    };

    let vol_snap = snap.volumes.iter().find(|v| v.identity == m.volume_id);
    let vol_fs = vol_snap.map(|v| v.filesystem.as_str()).unwrap_or("Unknown");
    let local_changed = matches!(endpoint_change, Some((false, _, _)));
    let vol_status_note = if let Some(issue) = &m.volume_issue {
        issue.as_str()
    } else if vol_snap.is_some_and(|v| !v.connected)
        || m.state.readiness() == Readiness::VolumeUnavailable
    {
        "not connected"
    } else if local_changed {
        "local folder changed since setup"
    } else {
        "identity matches setup"
    };

    let locations_card = card().flex_1().child(
        view()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(icon(IconKind::Swap, 16.0, p.muted))
            .child(card_title("Locations")),
    );
    let mut locations = view().flex_col().gap(px(KV_ROW_GAP)).child(kv_row(
        "Cloud folder",
        mono_text(m.cloud_path.clone(), S_CAPTION, p.fg).into_element(),
    ));

    if let Some((true, expected_id, found_id)) = &endpoint_change {
        locations = locations
            .child(kv_row(
                "At setup",
                mono_text(expected_id.clone(), S_CAPTION, p.fg).into_element(),
            ))
            .child(kv_row(
                "Found now",
                view()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap(px(6.0))
                    .child(mono_text(found_id.clone(), S_CAPTION, p.attn))
                    .child(
                        text("· changed since setup")
                            .text_size(px(S_SMALL))
                            .text_color(p.attn),
                    )
                    .into_element(),
            ));
    } else {
        locations = locations.child(kv_row(
            "Cloud folder ID",
            view()
                .flex_row()
                .items_center()
                .flex_wrap()
                .gap(px(6.0))
                .child(mono_text(m.cloud_folder_id.clone(), S_CAPTION, p.fg))
                .child(
                    text("· matches setup")
                        .text_size(px(S_SMALL))
                        .text_color(p.muted),
                )
                .into_element(),
        ));
    }

    locations = locations
        .child(kv_row(
            "Account",
            text(format!("{} · {}", m.account_id, m.account_email))
                .text_color(p.fg)
                .into_element(),
        ))
        .child(kv_row(
            "Local folder",
            mono_text(m.local_path.clone(), S_CAPTION, p.fg).into_element(),
        ));

    if let Some((false, expected_id, found_id)) = &endpoint_change {
        locations = locations
            .child(kv_row(
                "At setup",
                mono_text(expected_id.clone(), S_CAPTION, p.fg).into_element(),
            ))
            .child(kv_row(
                "Found now",
                view()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap(px(6.0))
                    .child(mono_text(found_id.clone(), S_CAPTION, p.attn))
                    .child(
                        text("· changed since setup")
                            .text_size(px(S_SMALL))
                            .text_color(p.attn),
                    )
                    .into_element(),
            ));
    }

    locations = locations.child(kv_row(
        "Volume",
        text(format!("{} · {vol_fs} · {vol_status_note}", m.volume_name))
            .text_color(p.fg)
            .into_element(),
    ));
    if let Some(vol) = vol_snap {
        let space = if vol.total_gb > 0 {
            format!("{} free of {}", vol.free_label, vol.total_label)
        } else {
            "Free space unknown".to_owned()
        };
        locations = locations.child(kv_row(
            "Capacity",
            text(space).text_color(p.fg).into_element(),
        ));
    }
    let locations_card = locations_card.child(locations).child(
        view()
            .flex_row()
            .flex_wrap()
            .gap(px(8.0))
            .mt(px(CARD_ACTION_MARGIN))
            .child(app_button(
                "Reveal in Finder",
                BtnKind::Default,
                true,
                false,
                None,
                None,
                move || {
                    c_loc_rev.send(UiCommand::RevealPath(lp_reveal.clone()));
                },
            ))
            .child(app_button(
                "Open cloud folder",
                BtnKind::Default,
                true,
                !has_cloud_url,
                None,
                (!has_cloud_url).then_some("Cloud web link is not available for this account"),
                move || {
                    if let Some(url) = &cloud_url {
                        c_loc_open.send(UiCommand::OpenCloudUrl(url.clone()));
                    }
                },
            )),
    );

    let mut subfolders_card = card()
        .flex_1()
        .min_w(px(0.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(icon(IconKind::Folder, 16.0, p.muted))
                .child(card_title("Included subfolders").flex_1().min_w(px(0.0))),
        )
        .child(
            text(if snap.is_demo_mode {
                format!(
                    "{} of {} subfolders · about {} of {}",
                    m.included_subfolders,
                    m.total_subfolders,
                    m.included_size_label,
                    m.total_size_label
                )
            } else {
                "Review the selection to check individual folder sizes.".to_owned()
            })
            .text_color(p.fg)
            .tabular_nums(),
        );
    if !m.excluded_subfolders.is_empty() {
        let excluded_list = m
            .excluded_subfolders
            .iter()
            .map(|(path, sz)| format!("{path} ({sz})"))
            .collect::<Vec<_>>()
            .join(", ");
        subfolders_card = subfolders_card.child(
            view()
                .flex_row()
                .gap(px(4.0))
                .child(
                    text("Not synced:")
                        .flex_none()
                        .text_size(px(S_SMALL))
                        .text_color(p.muted),
                )
                .child(
                    mono_text(excluded_list, S_CAPTION, p.muted)
                        .flex_1()
                        .min_w(px(0.0)),
                ),
        );
    } else {
        subfolders_card = subfolders_card.child(
            text("All subfolders in this folder are included.")
                .text_size(px(S_SMALL))
                .text_color(p.muted),
        );
    }

    let can_change = m.generation > 0
        && m.state.readiness() == Readiness::Ready
        && matches!(
            m.state.execution,
            sync_core::Execution::Idle | sync_core::Execution::Queued
        );
    let snap_is_demo = snap.is_demo_mode;
    let c_change = ctrl.clone();
    let change_id = m.id.clone();
    subfolders_card = subfolders_card.child(
        view().items_start().child(
            app_button(
                "Change subfolders…",
                BtnKind::Default,
                true,
                !can_change,
                None,
                (!can_change).then_some("Available after first sync when this mapping is ready"),
                move || {
                    c_change.send(UiCommand::ChangeSubfolders(change_id.clone()));
                    if snap_is_demo {
                        c_change.navigate(ScreenRoute::AddMapping);
                    }
                },
            )
            .test_id("change-subfolders-btn"),
        ),
    );

    // Recent runs table card
    let mut runs_body = table_body().flex_col().w_full();
    let mut runs = m.recent_runs.iter().peekable();
    while let Some(run) = runs.next() {
        let btn_tid = format!("show-run-{}", run.run_id);
        let mut row =
            table_row()
                .w_full()
                .items_center()
                .gap(px(0.0))
                .child(
                    table_cell().px(px(10.0)).py(px(8.0)).w(px(110.0)).child(
                        text(run.started_label.clone())
                            .text_color(p.fg)
                            .tabular_nums(),
                    ),
                )
                .child(
                    table_cell().px(px(10.0)).py(px(8.0)).w(px(72.0)).child(
                        text(run.duration_label.clone())
                            .text_color(p.fg)
                            .tabular_nums(),
                    ),
                )
                .child(table_cell().px(px(10.0)).py(px(8.0)).flex_1().child(
                    view().flex_row().child(status_pill(
                        run.result_icon,
                        run.result_label.clone(),
                        run.result_tone,
                    )),
                ))
                .child(
                    table_cell().px(px(10.0)).py(px(8.0)).flex_1().child(
                        text(run.changes_label.clone())
                            .text_color(p.muted)
                            .tabular_nums(),
                    ),
                );
        let mut action = table_cell()
            .px(px(10.0))
            .py(px(8.0))
            .w(px(90.0))
            .items_end();
        if run.can_inspect {
            action = action.child(
                super::run_details_link(&ctrl, &m.id, &run.run_id, S_SMALL).test_id(&btn_tid),
            );
        }
        row = row.child(action);
        if runs.peek().is_some() {
            row = row.border_b_1().border_color(p.hair);
        }
        runs_body = runs_body.child(row);
    }

    let recent_runs_card = card()
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(icon(IconKind::Pulse, 16.0, p.muted))
                .child(card_title("Recent runs")),
        )
        .child(
            table()
                .accessibility_label("Recent runs")
                .w_full()
                .child(
                    table_header().child(
                        table_row()
                            .w_full()
                            .border_b_1()
                            .border_color(p.hair)
                            .child(
                                table_head()
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .w(px(110.0))
                                    .child(section_label("Started")),
                            )
                            .child(
                                table_head()
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .w(px(72.0))
                                    .child(section_label("Duration")),
                            )
                            .child(
                                table_head()
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .flex_1()
                                    .child(section_label("Result")),
                            )
                            .child(
                                table_head()
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .flex_1()
                                    .child(section_label("Changes")),
                            )
                            .child(table_head().px(px(10.0)).py(px(6.0)).w(px(90.0))),
                    ),
                )
                .child(runs_body),
        );

    // Schedule & Protection card
    let ctrl_sched = ctrl.clone();
    let id_sched = m.id.clone();
    let current_sched_val = m.schedule_minutes.to_string();
    let sched_label = match m.schedule_minutes {
        60 => "Every hour".to_owned(),
        1440 => "Every 24 hours".to_owned(),
        minutes => format!("Every {minutes} minutes"),
    };
    let sched_select = select()
        .accessibility_label("Safety check")
        .items(vec![
            SelectItem::new("5", "Every 5 minutes"),
            SelectItem::new("15", "Every 15 minutes"),
            SelectItem::new("30", "Every 30 minutes"),
            SelectItem::new("60", "Every hour"),
            SelectItem::new("1440", "Every 24 hours"),
        ])
        .value(SelectValue::from(current_sched_val))
        .trigger(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .min_w(px(150.0))
                .min_h(px(28.0))
                .px(px(9.0))
                .py(px(3.0))
                .line_height(LineHeight::Normal)
                .rounded(px(7.0))
                .bg(p.bg)
                .border_1()
                .border_color(p.border)
                .cursor_pointer()
                .focus_visible(focus_ring)
                .child(text(sched_label).text_color(p.fg))
                .child(text("▾").text_size(px(S_TINY)).text_color(p.muted)),
        )
        .popup_style(move |s| {
            s.bg(p.card)
                .border_1()
                .border_color(p.border)
                .rounded(px(8.0))
                .p(px(4.0))
        })
        .on_change(move |val: &Option<SharedString>| {
            if let Some(val) = val
                && let Ok(mins) = val.parse::<u32>()
            {
                ctrl_sched.send(UiCommand::SetScheduleInterval {
                    mapping_id: id_sched.clone(),
                    minutes: mins,
                });
            }
        });

    let scheduling = if m.state.intent == sync_core::Intent::Paused {
        "Mapping paused"
    } else if snap.scheduling_paused {
        "Scheduling paused"
    } else if m.pending_retry().is_some() {
        "Waiting to continue"
    } else if m.generation == 0 && m.next_check.is_none() {
        "Starts after first sync"
    } else if m.next_check.is_some() {
        "Automatic sync on"
    } else if !m.scheduling_enabled || m.state.readiness() != Readiness::Ready {
        "Automatic sync on hold"
    } else {
        "Automatic sync on"
    };
    let next_check = if let Some(label) = m.retry_label(snap.scheduling_paused) {
        text(label).text_color(p.fg).into_element()
    } else if scheduling != "Automatic sync on" {
        text(scheduling).text_color(p.fg).into_element()
    } else if let Some(check) = m.next_check {
        let clock = ctrl.schedule_clock;
        dynamic(move || {
            text(check.label(clock.get(), false))
                .text_color(p.fg)
                .into_element()
        })
        .into_element()
    } else {
        text(m.next_check_label.clone())
            .text_color(p.fg)
            .into_element()
    };
    let latest = m.recent_runs.iter().find(|run| run.can_inspect);
    let mut last_run = view().flex_row().flex_wrap().gap(px(6.0)).child(
        text(latest.map_or_else(
            || m.last_completed_label.clone(),
            |run| format!("{} · {}", run.started_label, run.result_label),
        ))
        .text_color(p.fg),
    );
    if let Some(run_id) = m.latest_inspectable_run_id() {
        last_run = last_run.child(
            super::run_details_link(&ctrl, &m.id, run_id, S_SMALL)
                .test_id(&format!("detail-last-run-{}", m.id)),
        );
    }
    let watch = m.change_watch.as_ref();
    let fallback_reason = m.change_watch_unavailable_reason.as_ref();
    let watch_rows =
        if scheduling == "Automatic sync on" && (watch.is_some() || fallback_reason.is_some()) {
            let pending = watch
                .and_then(|watch| watch.pending_at)
                .map(|_| text(CHANGE_NOTICED_LABEL).text_color(p.fg).into_element());
            let cadence = match fallback_reason {
                Some(reason) => text(reason.clone()).text_color(p.muted).into_element(),
                None => text("Watching for changes").text_color(p.fg).into_element(),
            };
            let check_times = watch.map(|watch| {
                let check_label = |at: Option<chrono::DateTime<chrono::Utc>>| {
                    at.map(|at| {
                        at.with_timezone(&chrono::Local)
                            .format("%b %-d, %-I:%M:%S %p")
                            .to_string()
                    })
                    .unwrap_or_else(|| "Not yet checked".to_owned())
                };
                view()
                    .flex_col()
                    .gap(px(KV_ROW_GAP))
                    .child(kv_row(
                        "Last check on this Mac",
                        text(check_label(watch.local_checked_at))
                            .text_color(p.fg)
                            .into_element(),
                    ))
                    .child(kv_row(
                        "Last Google Drive check",
                        text(check_label(watch.drive_checked_at))
                            .text_color(p.fg)
                            .into_element(),
                    ))
                    .into_element()
            });
            Some(
                view()
                    .flex_col()
                    .gap(px(KV_ROW_GAP))
                    .child(kv_row(
                        "Changes",
                        view()
                            .flex_col()
                            .gap(px(4.0))
                            .children(pending)
                            .child(cadence),
                    ))
                    .children(check_times)
                    .into_element(),
            )
        } else {
            None
        };
    let schedule_card = card()
        .flex_1()
        .child(card_title("Schedule"))
        .child(view().flex_col().gap(px(KV_ROW_GAP))
        .child(kv_row(
            "Safety check",
            view()
                .flex_col()
                .items_start()
                .gap(px(4.0))
                .child(sched_select)
                .child(
                    text("Detected changes can sync sooner.")
                        .text_size(px(S_SMALL))
                        .text_color(p.muted),
                ),
        ))
        .child(kv_row(
            "Automatic sync",
            text(scheduling)
                .text_color(p.fg)
                .into_element(),
        ))
        .child(kv_row("Next check", next_check))
        .child(kv_row("Last run", last_run))
        )
        .children(m.drive_feed_error.as_ref().map(|error| {
            let time = error.at.with_timezone(&chrono::Local).format("%-I:%M %p");
            text(format!("Last Google Drive check failed at {time}. {}", error.message))
                .text_color(p.muted)
        }))
        .children(watch_rows)
        .child(view().pt(px(6.0)).child(section_label("Protection")))
        .child(view().flex_col().gap(px(KV_ROW_GAP))
        .child(kv_row(
            "Deletion limit",
            text(format!(
                "{DEFAULT_MAX_DELETE_PERCENT}% of tracked files. A run that would delete more stops for review."
            ))
            .text_color(p.fg)
            .into_element(),
        ))
        .child(kv_row(
            "Conflicts",
            text("Keep both versions")
                .text_color(p.fg)
                .into_element(),
        ))
        .child(kv_row(
            "Recovery copies",
            text("Keep recovery copies (never pruned automatically)")
                .text_color(p.fg)
                .into_element(),
        )));

    // Recovery locations & Supported files card (full plan §18 policy)
    let rec_local = m.local_recovery_path.clone();
    let rec_cloud = m.cloud_recovery_path.clone();
    let c_rec_rev = ctrl.clone();
    let c_rec_open = ctrl.clone();
    let c_rec_change = ctrl.clone();
    let rec_mapping_id = m.id.clone();
    let recovery_blocker = m.recovery_change_blocker().map(str::to_owned);
    let change_recovery = app_button(
        "Change…",
        BtnKind::Default,
        true,
        recovery_blocker.is_some(),
        None,
        None,
        move || {
            let mapping_id = rec_mapping_id.clone();
            choose_folder(
                c_rec_change.clone(),
                "Choose local recovery folder",
                move |path| UiCommand::ChangeLocalRecoveryFolder { mapping_id, path },
            );
        },
    )
    .test_id("detail-change-local-recovery")
    .accessibility_label("Change local recovery folder");
    let mut local_recovery_details = view().flex_col().gap(px(4.0));
    if let Some(reason) = recovery_blocker {
        local_recovery_details = local_recovery_details.child(
            text(reason)
                .test_id("detail-recovery-change-blocker")
                .text_size(px(S_SMALL))
                .text_color(p.muted),
        );
    }
    if let Some(recovery) = &m.local_recovery_volume {
        local_recovery_details = local_recovery_details.child(recovery_drive_row(
            &m.volume_id,
            &m.volume_name,
            recovery,
        ));
    }
    if let Some(error) = &m.recovery_change_error {
        local_recovery_details = local_recovery_details
            .child(text(error.clone()).text_size(px(S_SMALL)).text_color(p.err));
    }
    for path in &m.previous_local_recovery_paths {
        let reveal = ctrl.clone();
        let path_for_reveal = path.clone();
        local_recovery_details = local_recovery_details.child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(
                    text(format!("Earlier recovery copies stay in {path}"))
                        .text_size(px(S_SMALL))
                        .text_color(p.muted),
                )
                .child(link_button("Reveal", S_SMALL, move || {
                    reveal.send(UiCommand::RevealPath(path_for_reveal.clone()))
                })),
        );
    }
    let symlink_line = if let Some(sym) = m.found_symlinks.first() {
        format!(
            "Symbolic links are not followed. {} found and excluded: {sym}",
            m.found_symlinks.len()
        )
    } else {
        "Symbolic links are not followed.".to_owned()
    };
    let exclusions_summary = if m.custom_exclusions.is_empty() {
        "macOS metadata and temporary files".to_owned()
    } else {
        format!(
            "macOS metadata and temporary files, plus {}",
            m.custom_exclusions.join(", ")
        )
    };

    let recovery_card = card()
        .flex_1()
        .child(card_title("Recovery locations"))
        .child(view().flex_col().gap(px(KV_ROW_GAP))
        .child(kv_row(
            "On this Mac",
            view()
                .flex_col()
                .gap(px(2.0))
                .child(mono_text(m.local_recovery_path.clone(), S_CAPTION, p.fg))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            text(m.local_recovery_size_label.clone())
                                .text_size(px(S_SMALL))
                                .text_color(p.muted),
                        )
                        .child(text("·").text_size(px(S_SMALL)).text_color(p.muted))
                        .child(link_button("Reveal", S_SMALL, move || {
                            c_rec_rev.send(UiCommand::RevealPath(rec_local.clone()));
                        }))
                        .child(change_recovery),
                )
                .into_element(),
        ))
        .child(kv_row(
            "In the cloud",
            view()
                .flex_col()
                .gap(px(2.0))
                .child(mono_text(m.cloud_recovery_path.clone(), S_CAPTION, p.fg))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            text("Size not measured")
                                .text_size(px(S_SMALL))
                                .text_color(p.muted),
                        )
                        .child(text("·").text_size(px(S_SMALL)).text_color(p.muted))
                        .child(link_button("Open", S_SMALL, move || {
                            c_rec_open.send(UiCommand::OpenCloudUrl(rec_cloud.clone()));
                        })),
                )
                .into_element(),
        ))
        )
        .child(local_recovery_details)
        .child(
            text(
                "Earlier versions kept when a run overwrote or removed a file. Not a full backup.",
            )
            .text_size(px(S_SMALL))
            .text_color(p.muted),
        )
        .child(view().pt(px(6.0)).child(section_label("Supported files")))
        .child(policy_bullet(
            "Ordinary documents, source files, images, videos and archives are synced.",
        ))
        .child(policy_bullet(&symlink_line))
        .child(policy_bullet(
            "Hard-link relationships are not preserved across syncs.",
        ))
        .child(policy_bullet(
            "Google Drive shortcuts are skipped; their targets are not synced.",
        ))
        .child(policy_bullet(
            "Google Docs, Sheets and Slides stay outside the managed file scope.",
        ))
        .child(policy_bullet("Empty folders are not copied yet."))
        .child(policy_bullet(
            "Finder tags, resource forks, ACLs, permissions and extended attributes are not preserved in v1.",
        ))
        .child(policy_bullet(
            "Exclude active databases, virtual machine images and application libraries.",
        ))
        .child(policy_bullet(
            "Folders managed by another sync provider (such as iCloud, Dropbox or Drive for Desktop) are rejected as local roots.",
        ))
        .child(policy_bullet(
            "Duplicate names or case/Unicode clashes stop the run for review.",
        ))
        .child(
            text(format!("Exclusions: {exclusions_summary}"))
                .text_size(px(S_SMALL))
                .text_color(p.muted)
                .pt(px(4.0)),
        );

    let mut content = view()
        .flex_col()
        .w_full()
        .gap(px(14.0))
        .child(
            view()
                .flex_col()
                .items_start()
                .child(
                    link_button("‹ Overview", S_SMALL, move || {
                        ctrl_back.navigate(ScreenRoute::Overview)
                    })
                    .mb(px(8.0)),
                )
                .child(
                    view()
                        .w_full()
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
                                .gap(px(6.0))
                                .flex_1()
                                .min_w(px(0.0))
                                .child(page_title(m.display_name.clone()))
                                .child(status_row),
                        )
                        .child({
                            let mut bar = view()
                                .flex_row()
                                .flex_wrap()
                                .max_w(relative(1.0))
                                .items_center()
                                .gap(px(8.0))
                                .child(if m.awaiting_first_sync_retry() {
                                    super::continue_first_sync_now(&ctrl, &m.id).into_element()
                                } else if m.can_continue_adoption() {
                                    super::continue_folder_setup(
                                        &ctrl,
                                        &m.id,
                                        "detail-continue-adoption",
                                    )
                                    .into_element()
                                } else if manual_first_sync_resume {
                                    super::stopped_first_sync_actions(&ctrl, &m.id, &m.display_name)
                                        .into_element()
                                } else {
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .gap(px(6.0))
                                        .when_some(primary_action, |bar, action| bar.child(action))
                                        .child(pause_resume_action)
                                        .into_element()
                                })
                                .child(more_btn);
                            if snap.is_demo_mode {
                                bar = bar.child(
                                    app_button(
                                        "Step state (demo)",
                                        BtnKind::Ghost,
                                        true,
                                        false,
                                        None,
                                        Some("Cycle this mapping through demo states"),
                                        move || {
                                            ctrl_step.send(UiCommand::DemoStepMappingState(
                                                id_step.clone(),
                                            ))
                                        },
                                    )
                                    .test_id("detail-step-state-btn"),
                                );
                            }
                            bar
                        }),
                ),
        )
        .child(
            view()
                .flex_row()
                .gap(px(14.0))
                .w_full()
                .child(locations_card)
                .child(subfolders_card),
        );
    if m.state.readiness() == Readiness::Ready {
        content = content.child(render_archive_suggestions(&ctrl, snap, m));
    }
    if m.archive_move_held {
        let mut row = view().flex_row().gap(px(8.0)).flex_wrap();
        for (label, restore) in [
            ("Finish archive", false),
            ("Put the moved files back", true),
        ] {
            let sender = ctrl.clone();
            let mapping_id = m.id.clone();
            row = row.child(app_button(
                label,
                BtnKind::Default,
                false,
                m.state.execution != sync_core::Execution::Idle,
                None,
                None,
                move || {
                    sender.send(UiCommand::ResolveArchive {
                        mapping_id: mapping_id.clone(),
                        restore,
                    })
                },
            ));
        }
        content = content.child(
            card()
                .child(card_title("Archive needs review"))
                .when_some(m.archive_move_cause.as_ref(), |card, cause| {
                    card.child(text(cause.clone()).text_color(p.fg))
                })
                .child(row),
        );
    }
    let originals: Vec<_> = snap
        .archives
        .iter()
        .filter(|archive| {
            archive.mapping_id == m.id && archive.state == sync_manager::ArchiveState::Complete
        })
        .collect();
    if !originals.is_empty() {
        let mut original_card = card().child(card_title("Archived originals")).child(
            text("These folders are yours to move or delete in Finder.")
                .text_size(px(S_SMALL))
                .text_color(p.muted),
        );
        for archive in originals {
            let folder = &archive.folder;
            let label = archive
                .holding_path
                .as_ref()
                .and(archive.original_bytes)
                .map_or_else(
                    || folder.clone(),
                    |bytes| format!("{folder} · {}", format_bytes(bytes)),
                );
            let mut row = view().flex_col().gap(px(4.0)).child(text(label));
            if let Some(path) = &archive.holding_path {
                let reveal_path = path.to_string_lossy().into_owned();
                let sender = ctrl.clone();
                row = row
                    .child(mono_text(reveal_path.clone(), S_CAPTION, p.fg))
                    .child(
                        view().items_start().child(
                            link_button("Reveal in Finder", S_SMALL, move || {
                                sender.send(UiCommand::RevealPath(reveal_path.clone()))
                            })
                            .accessibility_label(format!("Reveal {folder} in Finder"))
                            .test_id(&format!("reveal-archive-original-{folder}")),
                        ),
                    );
            } else {
                row = row.child(
                    text("Original deleted")
                        .text_size(px(S_SMALL))
                        .text_color(p.muted),
                );
            }
            original_card = original_card.child(row);
        }
        content = content.child(original_card);
    }
    content = content.child(recent_runs_card);
    if let Some(changes) = render_name_rename_history(m, expanded_name_changes) {
        content = content.child(changes);
    }
    content.child(
        view()
            .flex_row()
            .gap(px(14.0))
            .w_full()
            .child(schedule_card)
            .child(recovery_card),
    )
}

fn render_archive_suggestions(
    ctrl: &AppController,
    snap: &UiSnapshot,
    mapping: &MappingSnapshot,
) -> View {
    let id = &mapping.id;
    let p = Palette::current();
    let latest = snap
        .archive_suggestions
        .as_ref()
        .filter(|view| &view.mapping_id == id);
    let checking = latest.is_some_and(|view| view.checking);
    let can_archive = mapping.state.execution == sync_core::Execution::Idle
        && mapping.state.intent == sync_core::Intent::Enabled
        && mapping
            .last_run
            .as_ref()
            .is_some_and(|run| run.outcome == sync_core::RunOutcome::Success)
        && !mapping.filter_migration_held
        && mapping.unreviewed_conflicts.is_none();
    let check = ctrl.clone();
    let mapping_id = id.clone();
    let mut section = card()
        .test_id("archive-suggestions")
        .child(card_title("Archive suggestions"))
        .child(
            view().items_start().child(
                app_button(
                    "Check for suggestions",
                    BtnKind::Default,
                    false,
                    checking,
                    None,
                    None,
                    move || {
                        check.send(UiCommand::CheckArchiveSuggestions {
                            mapping_id: mapping_id.clone(),
                            refresh: true,
                        });
                    },
                )
                .test_id("archive-suggestions-check"),
            ),
        );
    if let Some(latest) = latest {
        if latest.reviewing.is_some() {
            let cancel = ctrl.clone();
            let mapping_id = latest.mapping_id.clone();
            return section.child(
                nsh_base::dialog()
                    .label("Review archive")
                    .on_cancel(move || {
                        cancel.send(UiCommand::CancelArchiveReview(mapping_id.clone()));
                    })
                    .child(
                        view()
                            .flex_col()
                            .w_full()
                            .h_full()
                            .items_center()
                            .justify_center()
                            .p(px(12.0))
                            .child(
                                card()
                                    .w_full()
                                    .max_w(px(540.0))
                                    .child(render_archive_review(ctrl, latest, can_archive)),
                            ),
                    ),
            );
        }
        if can_archive && !checking && !latest.eligible.is_empty() {
            let sender = ctrl.clone();
            let mapping_id = id.clone();
            section = section.child(
                view().items_start().child(
                    select()
                        .accessibility_label("Archive this folder")
                        .items(
                            latest
                                .eligible
                                .iter()
                                .map(|item| SelectItem::new(item.name.clone(), item.name.clone()))
                                .collect::<Vec<_>>(),
                        )
                        .trigger(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .p(px(6.0))
                                .rounded(px(7.0))
                                .border_1()
                                .border_color(p.border)
                                .cursor_pointer()
                                .focus_visible(focus_ring)
                                .child(text("Archive this folder…").text_color(p.fg))
                                .child(text("▾").text_color(p.muted)),
                        )
                        .popup_style(move |style| {
                            style
                                .bg(p.card)
                                .border_1()
                                .border_color(p.border)
                                .rounded(px(8.0))
                                .p(px(4.0))
                        })
                        .on_change(move |value: &Option<SharedString>| {
                            if let Some(folder) = value {
                                sender.send(UiCommand::ReviewArchive {
                                    mapping_id: mapping_id.clone(),
                                    folder: folder.to_string(),
                                    originals: None,
                                });
                            }
                        }),
                ),
            );
        }
        if let Some(message) = &latest.message {
            section = section.child(
                text(message.clone())
                    .text_size(px(S_SMALL))
                    .text_color(p.muted),
            );
        } else if checking || latest.suggestions.is_empty() {
            section = section.child(
                text(if checking {
                    "Checking folders…"
                } else {
                    "No archive suggestions right now."
                })
                .text_size(px(S_SMALL))
                .text_color(p.muted),
            );
        }
        for suggestion in &latest.suggestions {
            let item = &suggestion.candidate;
            let sender = ctrl.clone();
            let folder = item.name.clone();
            let mapping_id = id.clone();
            let fingerprint = suggestion.fingerprint.clone();
            let details = format!(
                "{} · estimated savings {}",
                archive_file_summary(item.file_count, item.bytes),
                archive_time_saved(item.estimated_seconds_saved)
            );
            let out_of_space = snap
                .volumes
                .iter()
                .find(|volume| volume.identity == mapping.volume_id)
                .and_then(|volume| volume.free_bytes)
                .is_some_and(|free| suggestion.required_bytes > free);
            let archive = ctrl.clone();
            let archive_id = id.clone();
            let archive_folder = item.name.clone();
            section = section.child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .flex_wrap()
                    .child(
                        view()
                            .flex_col()
                            .min_w(px(0.0))
                            .child(text(item.name.clone()))
                            .child(text(details).text_size(px(S_SMALL)).text_color(p.muted))
                            .when(out_of_space, |row| {
                                row.child(text("Not enough space").text_color(p.err))
                            }),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .flex_wrap()
                            .when(can_archive, |row| {
                                row.child(
                                    link_button("Archive this folder…", S_SMALL, move || {
                                        archive.send(UiCommand::ReviewArchive {
                                            mapping_id: archive_id.clone(),
                                            folder: archive_folder.clone(),
                                            originals: None,
                                        });
                                    })
                                    .test_id(&format!("archive-review-{}", item.name)),
                                )
                            })
                            .child(
                                link_button("Not now", S_SMALL, move || {
                                    sender.send(UiCommand::DismissArchiveSuggestion {
                                        mapping_id: mapping_id.clone(),
                                        folder: folder.clone(),
                                        fingerprint: fingerprint.clone(),
                                    });
                                })
                                .accessibility_label(format!(
                                    "Dismiss archive suggestion for {}",
                                    item.name
                                ))
                                .test_id(&format!("archive-suggestion-dismiss-{}", item.name)),
                            ),
                    ),
            );
        }
    }
    section
}

fn render_archive_review(
    ctrl: &AppController,
    view_model: &crate::contract::ArchiveSuggestions,
    can_archive: bool,
) -> View {
    let p = Palette::current();
    let folder = view_model.reviewing.as_deref().unwrap_or("");
    let mut sheet = view()
        .flex_col()
        .gap(px(8.0))
        .test_id("archive-review-sheet")
        .child(card_title(format!("Archive {folder}?")));
    if view_model.checking {
        sheet = sheet.child(text("Checking the folder…").text_color(p.muted));
    }
    if let Some(message) = &view_model.message {
        sheet = sheet.child(text(message.clone()).text_color(p.muted));
    }
    let shortage = view_model
        .review
        .as_ref()
        .and_then(|review| review.space.shortage());
    if let Some(review) = &view_model.review {
        let item = &review.candidate;
        let last_change = chrono::DateTime::from_timestamp(item.last_changed_unix_secs, 0)
            .map_or_else(
                || "Unknown".to_owned(),
                |when| {
                    when.with_timezone(&chrono::Local)
                        .format("%b %-d, %Y")
                        .to_string()
                },
            );
        sheet = sheet
            .child(text(archive_file_summary(item.file_count, item.bytes)))
            .child(text(format!(
                "Needs about {} free · {} free on {}",
                crate::contract::format_bytes(review.space.required_bytes),
                crate::contract::format_bytes(review.space.free_bytes),
                review.space.volume_name,
            )))
            .when_some(shortage.clone(), |sheet, reason| sheet.child(text(reason).text_color(p.err)))
            .child(kv_row("Newest change", text(last_change).into_element()))
            .child(kv_row("Estimated time saved", text(archive_time_saved(item.estimated_seconds_saved)).into_element()))
            .child(text("Originals move to Archived Originals"))
            .child(mono_text(review.holding_path.to_string_lossy().into_owned(), S_CAPTION, p.fg))
            .when(review.name_repair_count > 0, |sheet| sheet.child(text(format!(
                "{} {} will be fixed before archiving.",
                review.name_repair_count, if review.name_repair_count == 1 { "name" } else { "names" }
            ))))
            .child(text("Google Drive copies move to this folder’s Recovery folder in Google Drive."))
            .child(text("Google Docs, shortcuts, and other files outside the archive stay where they are. If the folder contains any of them on Google Drive, FolderSync stops the archive."));
    }
    let change = ctrl.clone();
    let mapping_id = view_model.mapping_id.clone();
    let folder = folder.to_owned();
    if !view_model.checking {
        sheet = sheet.child(
            view().items_start().child(
                link_button("Change…", S_SMALL, move || {
                    let mapping_id = mapping_id.clone();
                    let folder = folder.clone();
                    choose_folder(
                        change.clone(),
                        "Choose Archived Originals folder",
                        move |path| UiCommand::ReviewArchive {
                            mapping_id,
                            folder,
                            originals: Some(path),
                        },
                    );
                })
                .test_id("archive-review-change-originals"),
            ),
        );
    }
    let start = ctrl.clone();
    let cancel = ctrl.clone();
    let id = view_model.mapping_id.clone();
    let cancel_id = id.clone();
    sheet.child(
        view()
            .flex_row()
            .gap(px(8.0))
            .flex_wrap()
            .child(
                app_button(
                    "Cancel",
                    BtnKind::Default,
                    false,
                    false,
                    None,
                    None,
                    move || {
                        cancel.send(UiCommand::CancelArchiveReview(cancel_id.clone()));
                    },
                )
                .test_id("archive-review-cancel"),
            )
            .child(
                app_button(
                    "Archive",
                    BtnKind::Primary,
                    false,
                    !can_archive
                        || view_model.checking
                        || view_model.review.is_none()
                        || shortage.is_some(),
                    None,
                    None,
                    move || start.send(UiCommand::StartArchive(id.clone())),
                )
                .test_id("archive-review-confirm"),
            ),
    )
}

fn render_name_rename_history(
    mapping: &MappingSnapshot,
    expanded_batch: Signal<Option<String>>,
) -> Option<View> {
    let p = Palette::current();
    let mut history = card()
        .test_id("detail-name-renames")
        .child(card_title("Name changes on this Mac"));
    let batches = match &mapping.name_rename_history {
        Ok(batches) if batches.is_empty() => return None,
        Ok(batches) => batches,
        Err(problem) => {
            return Some(history.child(
                text(format!("Could not load name changes. {problem}")).text_color(p.attn),
            ));
        }
    };
    let expanded_id = expanded_batch.get();
    for batch in batches.iter() {
        let expanded = expanded_id.as_ref() == Some(&batch.id);
        let id = batch.id.clone();
        let test_id = format!("detail-name-renames-toggle-{id}");
        let mut details = view()
            .flex_col()
            .w_full()
            .min_w(px(0.0))
            .items_start()
            .gap(px(5.0))
            .child(text(batch.summary()).w_full().text_color(p.fg))
            .child(
                link_button(
                    if expanded {
                        "Hide details"
                    } else {
                        "Show details"
                    },
                    S_SMALL,
                    move || {
                        expanded_batch.set((!expanded).then(|| id.clone()));
                    },
                )
                .role(AccessibilityRole::Button)
                .test_id(&test_id),
            );
        if expanded {
            let mut changes = view().w_full().min_w(px(0.0)).flex_col().selectable(true);
            for rename in &batch.renamed {
                changes = changes.child(mono_text(rename.label(), S_SMALL, p.fg).w_full());
            }
            for problem in &batch.failures {
                changes = changes.child(text(problem.clone()).w_full().text_color(p.attn));
            }
            details = details.child(changes);
        }
        history = history.child(details);
    }
    Some(history)
}

fn policy_bullet(line: &str) -> View {
    let p = Palette::current();
    view()
        .flex_row()
        .items_start()
        .gap(px(6.0))
        .child(text("•").text_color(p.muted))
        .child(text(line.to_owned()).flex_1().text_color(p.fg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_core::element::Root;
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;

    #[component]
    fn RetryPendingDriveFixture() -> impl IntoElement {
        let ctrl = AppController::new_demo(std::rc::Rc::new(crate::demo::DemoSource::default()));
        let id = MappingId::new("notes-stopped");
        ctrl.snapshot.update(|snap| {
            let mapping = snap.mappings.iter_mut().find(|m| m.id == id).unwrap();
            mapping.cloud_folder_id = "1Fixture_Drive-Folder".to_owned();
            let StatusModifier::StoppedFirstSync(stopped) = &mut mapping.modifier else {
                panic!("expected a stopped first sync");
            };
            stopped.cause = Some("Network lost. Check your connection to Google Drive.".to_owned());
            mapping.first_sync_progress = Some(sync_manager::snapshot::FirstSyncProgress {
                files_copied: 3,
                total_files: Some(8),
                bytes_copied: None,
                total_bytes: None,
            });
            mapping.next_check = Some(crate::contract::ScheduledCheck {
                at: "2026-01-01T14:15:00Z".parse().unwrap(),
                retry: true,
            });
        });
        let snapshot = ctrl.snapshot;
        view()
            .child(dynamic(move || {
                text(snapshot.get().status_notice.unwrap_or_default())
            }))
            .child(detail_view(ctrl, id))
    }

    #[test]
    fn detail_opens_drive_folder_id_for_account_path() {
        let mut config = EngineConfig::new(Root::of::<RetryPendingDriveFixture>());
        config.viewport = size(px(1120.0), px(1600.0));
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        assert!(app.screen().enabled("text:Open cloud folder").unwrap());
        assert!(app.screen().texts().contains(&"household:Data/Recipes"));
        app.press("text:Open cloud folder").unwrap();
        assert!(app.screen().texts().contains(
            &"Simulated Open cloud folder for https://drive.google.com/drive/folders/1Fixture_Drive-Folder (demo mode)"
        ));
    }

    #[test]
    fn detail_shows_network_loss_and_retry_time_for_first_sync() {
        let mut app =
            Headless::start(EngineConfig::new(Root::of::<RetryPendingDriveFixture>())).unwrap();
        app.first_render().unwrap();
        let texts = app.screen().texts();
        assert!(texts.contains(&"Network lost. Check your connection to Google Drive."));
        assert!(
            texts
                .iter()
                .any(|text| text.starts_with("Expected to continue after "))
        );
        assert!(texts.contains(&"3 of 8 files copied"));
    }

    #[component]
    fn BusyRecoveryFixture() -> impl IntoElement {
        let ctrl = AppController::new_demo(std::rc::Rc::new(crate::demo::DemoSource::default()));
        let id = MappingId::new("research");
        ctrl.navigate(ScreenRoute::MappingDetail(id.clone()));
        detail_view(ctrl, id)
    }

    #[test]
    fn detail_shows_recovery_change_blocker_inline() {
        let mut config = EngineConfig::new(Root::of::<BusyRecoveryFixture>());
        config.viewport = size(px(1120.0), px(1600.0));
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        assert!(
            !app.screen()
                .enabled("id:detail-change-local-recovery")
                .unwrap()
        );
        assert!(
            app.screen()
                .matches("id:detail-recovery-change-blocker")
                .unwrap()
        );
    }

    #[component]
    fn DetailFixture() -> impl IntoElement {
        let ctrl = AppController::new_demo(std::rc::Rc::new(crate::demo::DemoSource::default()));
        let mapping_id = MappingId::new("documents");
        ctrl.navigate(ScreenRoute::MappingDetail(mapping_id.clone()));
        ctrl.snapshot.update(|snap| {
            for (folder, path) in [
                ("Retained", Some("/Fixture/Originals/Documents/Retained")),
                ("Removed", None),
            ] {
                snap.archives.push(sync_manager::ArchiveStatus {
                    mapping_id: mapping_id.clone(),
                    folder: folder.to_owned(),
                    state: sync_manager::ArchiveState::Complete,
                    holding_path: path.map(std::path::PathBuf::from),
                    original_bytes: Some(10),
                });
            }
        });
        let reopen = ctrl.clone();
        let reopen_id = mapping_id.clone();
        view()
            .child(
                nsh_base::button()
                    .on_press(move || {
                        reopen.navigate(ScreenRoute::Overview);
                        reopen.navigate(ScreenRoute::MappingDetail(reopen_id.clone()));
                    })
                    .child(text("Reopen mapping")),
            )
            .child(detail_view(ctrl, mapping_id))
    }

    #[test]
    fn detail_shows_validation_and_preserves_previous_recovery_path() {
        let mut config = EngineConfig::new(Root::of::<DetailFixture>());
        config.viewport = size(px(1120.0), px(1600.0));
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        let content = |app: &Headless| app.screen().texts().join("\n");
        assert!(
            app.screen()
                .enabled("id:detail-change-local-recovery")
                .unwrap()
        );
        assert!(
            content(&app)
                .contains("The local recovery folder is on Internal SSD. If that drive fails")
        );

        app.on_pick_paths(vec!["/Volumes/WorkSSD/ChosenRecovery".into()])
            .unwrap();
        app.press("id:detail-change-local-recovery").unwrap();
        assert!(content(&app).contains("/Volumes/WorkSSD/ChosenRecovery"));
        assert!(content(&app).contains(
            "The local recovery folder is on WorkSSD, a different drive from Internal SSD."
        ));
        assert!(
            content(&app)
                .contains("Earlier recovery copies stay in ~/FolderSyncRecovery/Documents")
        );

        app.on_pick_paths(vec!["/Volumes/PhotoSSD/Recovery".into()])
            .unwrap();
        app.press("id:detail-change-local-recovery").unwrap();
        assert!(content(&app).contains("Local recovery folder must be on a connected volume."));
        assert!(content(&app).contains("/Volumes/WorkSSD/ChosenRecovery"));
        app.press("text:Reopen mapping").unwrap();
        assert!(!content(&app).contains("Local recovery folder must be on a connected volume."));
        assert!(content(&app).contains("/Volumes/WorkSSD/ChosenRecovery"));
    }

    #[test]
    fn detail_shows_deleted_archived_original_without_reveal() {
        let mut app = Headless::start(EngineConfig::new(Root::of::<DetailFixture>())).unwrap();
        app.first_render().unwrap();
        assert!(app.screen().texts().contains(&"Original deleted"));
        assert!(
            app.screen()
                .texts()
                .contains(&"/Fixture/Originals/Documents/Retained")
        );
        assert!(
            app.screen()
                .enabled("id:reveal-archive-original-Retained")
                .unwrap()
        );
        assert!(
            app.screen()
                .enabled("id:reveal-archive-original-Removed")
                .is_err()
        );
    }

    #[test]
    fn detail_shows_passive_archive_suggestions_and_can_dismiss_one() {
        let mut app = Headless::start(EngineConfig::new(Root::of::<DetailFixture>())).unwrap();
        app.first_render().unwrap();
        let content = |app: &Headless| app.screen().texts().join("\n");
        assert!(content(&app).contains("Archive suggestions"));
        assert!(content(&app).contains("Finished research"));
        assert!(content(&app).contains("120 files"));
        assert!(content(&app).contains("under 1 min"));
        assert!(
            app.screen()
                .enabled("id:archive-suggestions-check")
                .unwrap()
        );
        app.press("id:archive-suggestion-dismiss-Finished research")
            .unwrap();
        assert!(!content(&app).contains("Finished research"));
        app.press("id:archive-suggestions-check").unwrap();
        assert!(!content(&app).contains("Finished research"));
    }

    #[test]
    fn detail_reviews_archive_destinations_before_confirmation() {
        let mut app = Headless::start(EngineConfig::new(Root::of::<DetailFixture>())).unwrap();
        app.first_render().unwrap();
        app.press("id:archive-review-Finished research").unwrap();
        let content = app.screen().texts().join("\n");
        assert!(content.contains("Archive Finished research?"));
        assert!(content.contains("120 files"));
        assert!(content.contains("Newest change"));
        assert!(content.contains("Estimated time saved"));
        assert!(content.contains("FolderSync Archived Originals"));
        assert!(content.contains("Recovery folder in Google Drive"));
        assert!(content.contains("Google Docs, shortcuts"));
        assert!(
            app.screen()
                .enabled("id:archive-review-change-originals")
                .unwrap()
        );
        app.press("id:archive-review-cancel").unwrap();
        assert!(!app.screen().texts().contains(&"Archive Finished research?"));
        app.press("id:archive-review-Finished research").unwrap();
        app.press("id:archive-review-confirm").unwrap();
        assert!(
            app.screen()
                .enabled("id:reveal-archive-original-Finished research")
                .unwrap()
        );
        assert!(
            app.screen()
                .enabled("id:archive-review-Finished research")
                .is_err()
        );
    }

    #[component]
    fn LowArchiveSpaceFixture() -> impl IntoElement {
        let ctrl = AppController::new_demo(std::rc::Rc::new(crate::demo::DemoSource::default()));
        render_archive_review(
            &ctrl,
            &crate::contract::ArchiveSuggestions {
                mapping_id: MappingId::new("documents"),
                checking: false,
                suggestions: Vec::new(),
                message: None,
                eligible: Vec::new(),
                reviewing: Some("Finished".into()),
                review: Some(crate::contract::ArchiveReviewDetails {
                    candidate: sync_core::archive::archive_candidate(
                        "Finished".into(),
                        20,
                        40_000_000_000,
                        0,
                        0,
                    ),
                    holding_path: "/Fixture/Archived Originals/Finished".into(),
                    name_repair_count: 0,
                    space: sync_manager::ArchiveSpace {
                        required_bytes: 41_000_000_000,
                        free_bytes: 12_000_000_000,
                        volume_name: "Backup".into(),
                    },
                }),
            },
            true,
        )
    }

    #[test]
    fn archive_review_disables_confirmation_when_the_zip_will_not_fit() {
        let mut app =
            Headless::start(EngineConfig::new(Root::of::<LowArchiveSpaceFixture>())).unwrap();
        app.first_render().unwrap();
        assert!(
            app.screen()
                .texts()
                .contains(&"Needs about 41.0 GB free · 12.0 GB free on Backup")
        );
        assert!(
            app.screen()
                .texts()
                .contains(&"Not enough space on Backup: needs about 41.0 GB, 12.0 GB free.")
        );
        assert!(!app.screen().enabled("id:archive-review-confirm").unwrap());
    }

    #[component]
    fn InvalidArchiveLocationFixture() -> impl IntoElement {
        let ctrl = AppController::new_demo(std::rc::Rc::new(crate::demo::DemoSource::default()));
        render_archive_review(
            &ctrl,
            &crate::contract::ArchiveSuggestions {
                mapping_id: MappingId::new("documents"),
                checking: false,
                suggestions: Vec::new(),
                message: Some("The chosen folder must be on the same disk.".into()),
                eligible: Vec::new(),
                reviewing: Some("Finished".into()),
                review: None,
            },
            true,
        )
    }

    #[test]
    fn archive_review_keeps_change_available_after_invalid_location() {
        let mut app = Headless::start(EngineConfig::new(
            Root::of::<InvalidArchiveLocationFixture>(),
        ))
        .unwrap();
        app.first_render().unwrap();
        assert!(
            app.screen()
                .texts()
                .contains(&"The chosen folder must be on the same disk.")
        );
        assert!(
            app.screen()
                .enabled("id:archive-review-change-originals")
                .unwrap()
        );
        assert!(!app.screen().enabled("id:archive-review-confirm").unwrap());
    }

    #[component]
    fn ArchiveHoldDetailFixture() -> impl IntoElement {
        let ctrl = AppController::new_demo(std::rc::Rc::new(crate::demo::DemoSource::default()));
        let id = MappingId::new("documents");
        ctrl.snapshot.update(|snap| {
            let mapping = snap.mappings.iter_mut().find(|m| m.id == id).unwrap();
            mapping.archive_move_held = true;
            mapping.archive_move_cause =
                Some("Archive copies could not be verified for Finished/changed.txt.".into());
        });
        detail_view(ctrl, id)
    }

    #[test]
    fn detail_shows_archive_hold_cause_and_path() {
        let mut config = EngineConfig::new(Root::of::<ArchiveHoldDetailFixture>());
        config.viewport = size(px(1120.0), px(1600.0));
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        let content = app.screen().texts().join("\n");
        assert!(content.contains("Archive needs review"));
        assert!(content.contains("Archive copies could not be verified for Finished/changed.txt."));
        assert!(app.screen().enabled("text:Finish archive").unwrap());
        assert!(
            app.screen()
                .enabled("text:Put the moved files back")
                .unwrap()
        );
    }
}
