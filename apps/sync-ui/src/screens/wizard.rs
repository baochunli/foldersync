//! 6-step Add-mapping flow (Account, Folder, Location, Subfolders, Recovery, Review)
//! plus the post-start First sync checklist (`ui-spec.md` §5.4).

use nsh_base::{
    button, checkbox, input, radio, radio_group, table, table_body, table_cell, table_head,
    table_header, table_row, tooltip,
};
use nsh_core::{KeyframeAnimation, Keyframes, SubmitBehavior, file_dialog::OpenDialog, prelude::*};
use sync_core::{
    DEFAULT_EXCLUSIONS, DEFAULT_MAX_DELETE_PERCENT, SUGGESTED_EXCLUSIONS, VolumeKind,
    archive::ArchiveCandidate, policy::ARCHIVE_MIN_FILES,
};
use sync_manager::{
    AdoptionChoice, AdoptionGroup, ArchiveChoiceOrigin, ArchiveState, FilterMigrationPhase,
    NameRename, init::SuggestedFolderInventory,
};

use crate::contract::{
    AccountStatus, ArchiveBulkAction, FilterMigrationProgress, FolderSize, IconKind,
    RecoveryVolume, ReviewScenario, ScreenRoute, UiCommand, UiSnapshot, WizardDraft, WizardStep,
    archive_percent, archive_progress_label, format_bytes, format_count, format_duration,
    parse_wizard_patterns,
};
use crate::screens::AppController;
use crate::theme::{
    BLOCK_GAP, BtnKind, KV_ROW_GAP, Palette, S_CAPTION, S_CARD_TITLE, S_COMPACT, S_QUESTION,
    S_SMALL, S_TINY, W_BODY, W_STRONG, W_TITLE, accented_card, app_button, capacity_meter, card,
    card_title, emphasized_line, focus_ring, icon, kv_row, link_button, mono_text, page_title,
    progress_bar, section_label,
};

/// Renders the Add-mapping wizard inside the main content area (sidebar stays visible).
pub fn wizard_view(ctrl: AppController) -> impl IntoElement {
    let pattern_input = signal(String::new());
    let pattern_error = signal(None::<&'static str>);
    let show_all_name_renames = signal(false);
    let show_all_filter_name_renames = signal(false);
    let new_folder_open = signal(false);
    let new_folder_name = signal(String::new());
    dynamic(move || {
        let snap = ctrl.snapshot.get();
        let draft = &snap.wizard;
        let skip_account = snap
            .accounts
            .iter()
            .filter(|a| a.status == AccountStatus::Connected)
            .count()
            <= 1;

        if draft.step == WizardStep::FirstSync {
            return render_first_sync(ctrl.clone(), &snap).into_element();
        }

        if draft.changing_subfolders {
            return render_filter_change(
                ctrl.clone(),
                &snap,
                pattern_input,
                pattern_error,
                show_all_filter_name_renames,
            )
            .into_element();
        }

        let (title, subtitle) = match draft.step {
            WizardStep::Account => ("Add mapping".to_owned(), None),
            WizardStep::Folder => (
                "Choose a folder".to_owned(),
                Some(if snap.is_demo_mode {
                    format!(
                        "Folders in {}:Data · about 10.4 TB in total. Pick one; add more afterwards.",
                        draft.selected_account
                    )
                } else if snap.accounts.iter().any(|a| a.id == draft.selected_account && a.is_drive) {
                    format!("Folders in {}:Data. Pick one; add more afterwards.", draft.selected_account)
                } else {
                    "Choose a folder from the local test account.".to_owned()
                }),
            ),
            WizardStep::Location => (format!("Where should {} live?", draft.selected_folder), None),
            WizardStep::Subfolders => (
                "Choose what to include".to_owned(),
                Some("Clear a subfolder to leave it in the cloud only.".to_owned()),
            ),
            WizardStep::Recovery => (
                "Recovery copies".to_owned(),
                Some(
                    "When a run overwrites or removes a file, FolderSync keeps the earlier version. Each run gets its own folder."
                        .to_owned(),
                ),
            ),
            WizardStep::Review => (format!("Review “{}”", draft.selected_folder), None),
            WizardStep::FirstSync => (format!("Setting up “{}”", draft.selected_folder), None),
        };

        let p = Palette::current();
        let mut header = view()
            .window_drag(true)
            .flex_col()
            .gap(px(3.0))
            .child(page_title(title));
        if let Some(sub) = subtitle {
            header = header.child(text(sub).text_color(p.muted));
        }

        let mut body = view().flex_col().gap(px(12.0));
        if draft
            .transition_check
            .as_ref()
            .is_some_and(|check| !check.creating_folder)
        {
            body = body.child(render_wizard_check(ctrl.clone(), &snap));
        }
        if draft
            .transition_check
            .as_ref()
            .is_none_or(|check| check.keep_content)
        {
            body = body.child(match draft.step {
                WizardStep::Account => render_step_account(ctrl.clone(), &snap),
                WizardStep::Folder => {
                    render_step_folder(ctrl.clone(), &snap, new_folder_open, new_folder_name)
                }
                WizardStep::Location => {
                    render_step_location(ctrl.clone(), draft, snap.is_demo_mode)
                }
                WizardStep::Subfolders => render_step_subfolders(
                    ctrl.clone(),
                    draft,
                    pattern_input,
                    pattern_error,
                    show_all_name_renames,
                ),
                WizardStep::Recovery => render_step_recovery(ctrl.clone(), draft),
                WizardStep::Review => render_step_review(
                    ctrl.clone(),
                    draft,
                    snap.is_demo_mode,
                    show_all_name_renames,
                ),
                WizardStep::FirstSync => render_first_sync(ctrl.clone(), &snap),
            });
        }

        let account_ready = snap
            .accounts
            .iter()
            .any(|a| a.id == draft.selected_account && a.status == AccountStatus::Connected);
        let folder_ready = snap.is_demo_mode || draft.has_cloud_folder();
        let footer = render_wizard_footer(
            ctrl.clone(),
            draft,
            skip_account,
            account_ready,
            folder_ready,
            snap.is_demo_mode,
        );

        view()
            .flex_col()
            .w_full()
            .child(
                view()
                    .flex_col()
                    .items_start()
                    .gap(px(8.0))
                    .child(link_button("‹ Overview", S_SMALL, {
                        let c = ctrl.clone();
                        move || c.navigate(ScreenRoute::Overview)
                    }))
                    .child(header.w_full())
                    .mb(px(16.0)),
            )
            .child(step_indicator(ctrl.clone(), draft))
            .child(body)
            .child(footer)
            .into_element()
    })
}

fn render_wizard_check(ctrl: AppController, snap: &UiSnapshot) -> View {
    let check = snap
        .wizard
        .transition_check
        .as_ref()
        .expect("wizard check is active");
    let p = Palette::current();
    let elapsed_offset = ctrl.elapsed_offset;
    let started = check.started;
    let label = check.label.clone();
    let files = check.files_counted;
    let mut body = card()
        .test_id("wizard-transition-check")
        .child(dynamic(move || {
            let _ = elapsed_offset.get();
            let elapsed = started.elapsed().as_secs();
            let mut line = label.clone();
            if files > 0 {
                line.push_str(&format!(" {} so far", format_count(files as u64)));
            }
            if elapsed >= 5 {
                line.push_str(&format!(" · {}:{:02}", elapsed / 60, elapsed % 60));
            }
            text(line).text_color(p.muted).into_element()
        }))
        .child(progress_bar(None, 4.0, check.label.clone()));
    if let Some(id) = &check.holder
        && snap.mapping(id).is_some_and(|mapping| {
            mapping
                .presented_status(snap.active_run.as_ref(), snap.scheduling_paused)
                .show_stop
        })
    {
        let id = id.clone();
        body = body.child(link_button("Stop that sync", S_SMALL, move || {
            ctrl.send(UiCommand::StopRun(id.clone()))
        }));
    }
    body
}

fn render_filter_change(
    ctrl: AppController,
    snap: &UiSnapshot,
    pattern_input: Signal<String>,
    pattern_error: Signal<Option<&'static str>>,
    show_all_name_renames: Signal<bool>,
) -> View {
    let draft = &snap.wizard;
    let Some(mapping_id) = draft.editing_mapping_id.clone() else {
        return view();
    };
    let p = Palette::current();
    let reviewing = draft.step == WizardStep::Review;
    let mut content = view()
        .w_full()
        .flex_col()
        .gap(px(BLOCK_GAP))
        .child(page_title(if reviewing {
            "Review subfolder changes"
        } else {
            "Change subfolders"
        }));
    let c_back = ctrl.clone();
    let c_submit = ctrl.clone();
    let mut footer = view()
        .flex_row()
        .gap(px(8.0))
        .pt(px(14.0))
        .border_t_1()
        .border_color(p.hair)
        .child(app_button(
            "Cancel",
            BtnKind::Default,
            false,
            false,
            None,
            None,
            move || c_back.navigate(ScreenRoute::MappingDetail(mapping_id.clone())),
        ))
        .child(view().flex_1());
    if let Some(check) = &draft.transition_check {
        if check.waiting {
            let c = ctrl.clone();
            footer = footer.child(app_button(
                "Back",
                BtnKind::Default,
                false,
                false,
                None,
                None,
                move || c.send(UiCommand::WizardSetStep(WizardStep::Subfolders)),
            ));
        }
        return content
            .child(render_wizard_check(ctrl, snap))
            .child(footer.child(app_button(
                "Checking…",
                BtnKind::Primary,
                false,
                true,
                None,
                None,
                || {},
            )));
    }
    if let Some(review) = draft.filter_review.as_ref().filter(|_| reviewing) {
        let narrowing = review.narrowing;
        let mut body = card().child(card_title("Changes for this mapping"));
        if let Some(estimates) = &review.cloud_move_counts {
            body = body.child(section_label("New exclusions"));
            for estimate in estimates {
                let count = estimate.file_count;
                let unit = if count == 1 { "file" } else { "files" };
                body = body.child(kv_row(
                    estimate.pattern.clone(),
                    text(format!(
                        "{count} {unit} · {}",
                        format_bytes(estimate.total_bytes)
                    ))
                    .text_color(p.fg)
                    .into_element(),
                ));
            }
        } else {
            for (label, patterns) in [
                ("New exclusions", &review.added),
                ("Removed exclusions", &review.removed),
            ] {
                body = body.child(kv_row(
                    label,
                    text(if patterns.is_empty() {
                        "None".to_owned()
                    } else {
                        patterns.join(", ")
                    })
                    .text_color(p.fg)
                    .into_element(),
                ));
            }
        }
        body = body
            .child(text("Previous sync setup is kept for recovery.").text_color(p.fg))
            .child(text(if review.cloud_move_counts.is_some() {
                "FolderSync stops syncing these folders. Their copies in Google Drive move to the Recovery folder. The copies on this Mac stay. When another Mac syncs these removals, its copies move to its own recovery folder."
            } else if narrowing {
                "FolderSync stops syncing the newly excluded files. Both copies stay in place."
            } else {
                "Applying these changes starts a new first sync."
            }).text_color(p.fg));
        let mut checks = card()
            .test_id("filter-change-checks")
            .child(card_title(if narrowing {
                "Before updating the selection"
            } else {
                "Before first sync"
            }));
        for check in &review.checks {
            checks = checks.child(check_row(
                if check.ok {
                    IconKind::Check
                } else {
                    IconKind::Octagon
                },
                if check.ok { p.ok } else { p.err },
                &check.message,
            ));
        }
        if !review.name_renames.is_empty() {
            checks = checks.child(render_name_rename_preview(
                review.name_renames.clone(),
                show_all_name_renames,
            ));
        }
        let can_apply = review.can_apply();
        let c_consent = ctrl.clone();
        if can_apply {
            checks = checks.child(
                wizard_checkbox(draft.no_other_sync_confirmed, false)
                    .test_id("filter-change-consent")
                    .items_center()
                    .on_change(move |checked: &bool| {
                        c_consent.send(UiCommand::WizardSetNoOtherSyncConfirmed(*checked))
                    })
                    .child(
                        text(if narrowing {
                            "I’ve reviewed the changes and want to update this selection."
                        } else {
                            "I’ve reviewed the changes and want to start a new first sync."
                        })
                        .text_color(p.fg)
                        .flex_1()
                        .min_w(px(0.0)),
                    ),
            );
        }
        footer = footer
            .child(app_button(
                "Back",
                BtnKind::Default,
                false,
                false,
                None,
                None,
                move || ctrl.send(UiCommand::WizardSetStep(WizardStep::Subfolders)),
            ))
            .child(
                app_button(
                    if narrowing {
                        "Apply changes"
                    } else {
                        "Apply and start first sync"
                    },
                    BtnKind::Primary,
                    false,
                    !can_apply || !draft.no_other_sync_confirmed,
                    None,
                    None,
                    move || c_submit.send(UiCommand::ApplyFilterChange),
                )
                .test_id("filter-change-confirm"),
            );
        content = content.child(body).child(checks);
    } else {
        let c_suggest = ctrl.clone();
        let suggestions_added = SUGGESTED_EXCLUSIONS.iter().all(|suggestion| {
            draft
                .custom_patterns
                .iter()
                .any(|added| added == suggestion.pattern)
        });
        content = content.child(
            view().items_start().child(
                app_button(
                    "Add suggested exclusions",
                    BtnKind::Default,
                    false,
                    suggestions_added,
                    None,
                    suggestions_added.then_some("All suggested exclusions are selected"),
                    move || c_suggest.send(UiCommand::AddSuggestedExclusions),
                )
                .test_id("add-suggested-exclusions"),
            ),
        );
        content = content.child(render_step_subfolders(
            ctrl,
            draft,
            pattern_input,
            pattern_error,
            show_all_name_renames,
        ));
        footer = footer.child(
            app_button(
                "Review changes",
                BtnKind::Primary,
                false,
                false,
                None,
                None,
                move || c_submit.send(UiCommand::PreviewFilterChange),
            )
            .test_id("filter-change-preview"),
        );
    }
    content.child(footer)
}

fn step_indicator(ctrl: AppController, draft: &WizardDraft) -> View {
    let p = Palette::current();
    let current = draft.step;
    let mut row = view()
        .flex_row()
        .flex_wrap()
        .gap(px(6.0))
        .mb(px(18.0))
        .accessibility_description("Add mapping steps");

    for (step, label) in WizardStep::SIX_STEPS {
        let is_current = step == current;
        let is_done = step < current;
        let can_visit = draft.transition_check.is_none() && draft.can_visit_step(step);
        let (pill_bg, pill_bd, pill_fg) = if is_current {
            (p.accent_soft, p.primary, p.primary)
        } else {
            (p.bg, p.hair, if is_done { p.fg } else { p.muted })
        };
        let (dot_bg, dot_fg, dot_text) = if is_current {
            (p.primary, p.primary_fg, step.number().to_string())
        } else if is_done {
            (p.ok_bg, p.ok, "✓".to_owned())
        } else {
            (p.sunk, p.muted, step.number().to_string())
        };
        let c = ctrl.clone();
        let tid = format!("wizard-step-{}", step.number());
        let a11y_label = if is_current {
            format!("Step {} of 6: {label}, current step", step.number())
        } else if is_done {
            format!("Step {} of 6: {label}, completed", step.number())
        } else if !can_visit {
            format!(
                "Step {} of 6: {label}, unavailable until earlier checks pass",
                step.number()
            )
        } else {
            format!("Step {} of 6: {label}", step.number())
        };

        let pill = button()
            .test_id(&tid)
            .disabled(!can_visit)
            .accessibility_label(a11y_label)
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .pl(px(4.0))
            .pr(px(11.0))
            .py(px(3.0))
            .rounded_full()
            .bg(pill_bg)
            .border_1()
            .border_color(pill_bd)
            .cursor_pointer()
            .disabled_style(|s| s.opacity(0.45))
            .focus_visible(focus_ring)
            .on_press(move || c.send(UiCommand::WizardSetStep(step)))
            .child(
                view()
                    .w(px(18.0))
                    .h(px(18.0))
                    .rounded_full()
                    .bg(dot_bg)
                    .items_center()
                    .justify_center()
                    .child(
                        text(dot_text)
                            .text_size(px(S_TINY))
                            .font_weight(W_TITLE)
                            .text_color(dot_fg),
                    ),
            )
            .child(
                text(label)
                    .text_size(px(S_SMALL))
                    .font_weight(if is_current { W_STRONG } else { W_BODY })
                    .text_color(pill_fg),
            );
        row = row.child(pill);
    }
    row
}

fn render_step_account(ctrl: AppController, snap: &UiSnapshot) -> View {
    let p = Palette::current();
    let mut group = radio_group()
        .accessibility_label("Which Google account holds the folder?")
        .flex_col()
        .gap(px(8.0));

    for acct in &snap.accounts {
        let is_disabled = acct.status != AccountStatus::Connected;
        let is_checked = !is_disabled && snap.wizard.selected_account == acct.id;
        let c = ctrl.clone();
        let id = acct.id.clone();
        let sub = if snap.is_demo_mode && !is_disabled {
            "Connected · access checked today at 14:30".to_owned()
        } else {
            acct.access_summary.clone()
        };

        group = group.child(
            radio()
                .checked(is_checked)
                .disabled(is_disabled)
                .flex_row()
                .items_start()
                .gap(px(10.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(if is_checked { p.primary } else { p.hair })
                .bg(if is_checked { p.accent_soft } else { p.card })
                .disabled_style(|s| s.opacity(0.55))
                .focus_visible(focus_ring)
                .on_change(move |checked: &bool| {
                    if *checked {
                        c.send(UiCommand::WizardSelectAccount(id.clone()));
                    }
                })
                .child(radio_circle(is_checked, is_disabled))
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            text(format!("{} · {}", acct.id, acct.email))
                                .font_weight(W_TITLE)
                                .text_color(p.fg),
                        )
                        .child(text(sub).text_size(px(S_SMALL)).text_color(p.muted)),
                ),
        );
    }

    let c_conn = ctrl.clone();
    card()
        .child(
            text("Which Google account holds the folder?")
                .text_size(px(S_QUESTION))
                .font_weight(W_STRONG)
                .text_color(p.fg),
        )
        .child(group)
        .child(if snap.is_demo_mode {
            view()
                .pt(px(4.0))
                .child(app_button(
                    "Connect account…",
                    BtnKind::Default,
                    false,
                    false,
                    None,
                    None,
                    move || c_conn.navigate(ScreenRoute::Accounts),
                ))
                .into_element()
        } else {
            super::accounts::wizard_account_controls(ctrl).into_element()
        })
}

fn render_step_folder(
    ctrl: AppController,
    snap: &UiSnapshot,
    new_folder_open: Signal<bool>,
    new_folder_name: Signal<String>,
) -> View {
    let p = Palette::current();
    let selected_folder = &snap.wizard.selected_folder;
    let creating = snap
        .wizard
        .transition_check
        .as_ref()
        .is_some_and(|check| check.creating_folder);
    let can_create = creating
        || snap.is_demo_mode
        || snap.accounts.iter().any(|a| {
            a.id == snap.wizard.selected_account
                && a.is_drive
                && a.status == AccountStatus::Connected
        });

    let mut body = table_body().flex_col().w_full();
    for item in &snap.cloud_catalog {
        let already_mapped = item.on_this_mac.is_some();
        let is_selected = item.name == *selected_folder;
        let c = ctrl.clone();
        let name = item.name.clone();

        let mut inner = view()
            .disabled(already_mapped || creating)
            .disabled_style(|s| s.opacity(0.65))
            .w_full()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .px(px(10.0))
            .py(px(8.0))
            .bg(if is_selected {
                p.accent_soft
            } else {
                AdaptiveColor::TRANSPARENT
            })
            .focus_visible(focus_ring)
            .child(
                table_cell()
                    .w(px(24.0))
                    .child(radio_circle(is_selected, already_mapped)),
            )
            .child(
                table_cell()
                    .flex_1()
                    .flex_col()
                    .child(
                        text(item.name.clone())
                            .font_weight(if is_selected { W_TITLE } else { W_BODY })
                            .text_color(if already_mapped { p.muted } else { p.fg }),
                    )
                    .child(if item.used_by_other_computer {
                        text("Used by another computer")
                            .text_size(px(S_CAPTION))
                            .text_color(p.muted)
                            .into_element()
                    } else {
                        view().into_element()
                    }),
            )
            .child(
                table_cell().w(px(86.0)).items_end().child(
                    text(match &item.size {
                        FolderSize::Unmeasured => "Not measured".to_owned(),
                        FolderSize::Calculating => "Calculating…".to_owned(),
                        FolderSize::WaitingForAccount(_) => "Waiting…".to_owned(),
                        FolderSize::Known { bytes, .. } => format_bytes(*bytes),
                        FolderSize::Failed { .. } => "Unavailable".to_owned(),
                    })
                    .text_size(px(S_COMPACT))
                    .font_weight(if is_selected { W_TITLE } else { W_BODY })
                    .text_color(if item.size.bytes().is_none() {
                        p.muted
                    } else {
                        p.fg
                    })
                    .tabular_nums(),
                ),
            )
            .child(
                table_cell().w(px(124.0)).child(
                    text(
                        item.on_this_mac
                            .clone()
                            .unwrap_or_else(|| "Not on this Mac".to_owned()),
                    )
                    .text_size(px(S_SMALL))
                    .text_color(if already_mapped { p.muted } else { p.fg }),
                ),
            );

        if !already_mapped {
            inner = inner
                .test_id(&format!("wizard-folder-{name}"))
                .cursor_pointer()
                .on_press(move || c.send(UiCommand::WizardSelectFolder(name.clone())));
        }
        let row = table_row()
            .w_full()
            .border_t_1()
            .border_color(p.hair)
            .child(inner);
        body = body.child(row);
    }

    for skipped in &snap.skipped_cloud_folders {
        let reason = match skipped.reason {
            sync_manager::CollectionSkipReason::Duplicate => "Duplicate name",
            sync_manager::CollectionSkipReason::UnsupportedName => "Unsupported name",
        };
        body = body.child(
            table_row()
                .w_full()
                .border_t_1()
                .border_color(p.hair)
                .child(
                    table_cell()
                        .px(px(10.0))
                        .py(px(8.0))
                        .child(text(format!("{} · {reason}", skipped.name)).text_color(p.muted)),
                ),
        );
    }

    let mut folder_footer = view().flex_col().gap(px(8.0)).px(px(8.0)).pt(px(6.0));
    if let Some(error) = &snap.cloud_catalog_error {
        let c = ctrl.clone();
        folder_footer = folder_footer
            .child(text(error.clone()).text_color(p.err))
            .child(view().flex_row().child(app_button(
                "Try again",
                BtnKind::Default,
                true,
                creating,
                None,
                None,
                move || c.send(UiCommand::WizardRefreshFolders),
            )));
    } else if snap.cloud_catalog.is_empty() && snap.skipped_cloud_folders.is_empty() {
        folder_footer = folder_footer.child(
            text(if snap.folder_size_pending {
                "Finishing the previous size check…"
            } else {
                "No folders found in Data."
            })
            .text_color(p.muted),
        );
    }

    if can_create {
        let c = ctrl.clone();
        let size_pending = snap.folder_size_pending;
        folder_footer = folder_footer.child(
            view()
                .flex_row()
                .items_center()
                .flex_wrap()
                .gap(px(8.0))
                .child(app_button(
                    "New folder in Data…",
                    BtnKind::Default,
                    true,
                    snap.folder_size_pending || creating,
                    Some(IconKind::Plus),
                    snap.folder_size_pending.then_some("Finish or cancel the size check first"),
                    move || {
                        if !new_folder_open.get_untracked() {
                            new_folder_name.set(String::new());
                            new_folder_open.set(true);
                        }
                    },
                ).test_id("wizard-new-folder-btn"))
                .child(
                    text("Only folders directly inside Data are offered, so collections never overlap.")
                        .text_size(px(S_CAPTION))
                        .text_color(p.muted),
                ),
        );
        if new_folder_open.get() || creating {
            folder_footer = folder_footer.child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        input()
                            .disabled(creating)
                            .test_id("wizard-new-folder-name")
                            .placeholder("Folder name")
                            .flex_1()
                            .min_w(px(0.0))
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(7.0))
                            .border_1()
                            .border_color(p.border)
                            .bg(p.bg)
                            .text_color(p.fg)
                            .focus(focus_ring)
                            .value(move || new_folder_name.get())
                            .on_change(move |value: &str| new_folder_name.set(value.to_owned())),
                    )
                    .child(
                        app_button(
                            "Cancel",
                            BtnKind::Default,
                            true,
                            creating,
                            None,
                            None,
                            move || {
                                new_folder_open.set(false);
                                new_folder_name.set(String::new());
                            },
                        )
                        .test_id("wizard-cancel-new-folder-btn"),
                    )
                    .child(dynamic(move || {
                        let c = c.clone();
                        let mut create = app_button(
                            if creating {
                                "Creating…"
                            } else {
                                "Create folder"
                            },
                            BtnKind::Primary,
                            true,
                            creating || new_folder_name.get().trim().is_empty() || size_pending,
                            None,
                            None,
                            move || {
                                c.send(UiCommand::WizardCreateNewFolder(
                                    new_folder_name.get_untracked(),
                                ));
                                new_folder_open.set(false);
                            },
                        )
                        .test_id("wizard-create-folder-btn");
                        if creating {
                            let mut spinner = view()
                                .test_id("wizard-create-folder-spinner")
                                .child(icon(IconKind::Sync, 13.0, p.primary_fg));
                            if !reduce_motion() {
                                spinner =
                                    spinner.animation(KeyframeAnimation::new(Keyframes::Spin));
                            }
                            create = create.child(spinner);
                        }
                        create.into_element()
                    })),
            );
        }
    }

    let folder_table_card = card()
        .flex_1()
        .p(px(8.0))
        .child(
            table()
                .accessibility_label("Cloud folders in Data")
                .w_full()
                .child(
                    table_header().child(
                        table_row()
                            .w_full()
                            .gap(px(10.0))
                            .px(px(10.0))
                            .py(px(6.0))
                            .child(table_head().w(px(24.0)))
                            .child(table_head().flex_1().child(section_label("Folder")))
                            .child(
                                table_head()
                                    .w(px(86.0))
                                    .items_end()
                                    .child(section_label("Size")),
                            )
                            .child(
                                table_head()
                                    .w(px(124.0))
                                    .child(section_label("On this Mac")),
                            ),
                    ),
                )
                .child(body),
        )
        .child(folder_footer)
        .child(if let Some(notice) = &snap.status_notice {
            text(notice.clone()).text_color(p.muted).into_element()
        } else {
            view().into_element()
        });

    let selected_size = snap
        .cloud_catalog
        .iter()
        .find(|item| item.name == *selected_folder)
        .map(|item| &item.size);
    let size_header = match selected_size {
        Some(FolderSize::Known { bytes, files, .. }) => {
            let size = format_bytes(*bytes);
            files.map_or(size.clone(), |count| {
                format!(
                    "{size} · {count} {}",
                    if count == 1 { "file" } else { "files" }
                )
            })
        }
        Some(FolderSize::Calculating) => "Calculating the selected folder’s size…".to_owned(),
        Some(FolderSize::Failed { cause }) => cause.clone(),
        Some(FolderSize::WaitingForAccount(label)) => label.clone(),
        Some(FolderSize::Unmeasured) => "Select the folder again to calculate its size.".to_owned(),
        None => "Choose a folder to compare its size with available space.".to_owned(),
    };

    let fit_title = if selected_folder.is_empty() {
        "Space on this Mac".to_owned()
    } else {
        format!("Where {selected_folder} fits")
    };
    let mut fit_card = card()
        .w(px(276.0))
        .flex_none()
        .child(card_title(fit_title))
        .child(text(size_header).text_size(px(S_SMALL)).text_color(p.muted));
    if let Some(FolderSize::Known {
        measured_at: Some(at),
        ..
    }) = selected_size
    {
        fit_card = fit_card.child(
            text(format!("Measured at {at}"))
                .text_size(px(S_CAPTION))
                .text_color(p.muted),
        );
    }
    if !creating && matches!(selected_size, Some(FolderSize::WaitingForAccount(_))) {
        let c = ctrl.clone();
        let folder = selected_folder.clone();
        fit_card = fit_card.child(link_button("Try again", S_SMALL, move || {
            c.send(UiCommand::WizardSelectFolder(folder.clone()))
        }));
    }
    if selected_size == Some(&FolderSize::Calculating) {
        let c = ctrl.clone();
        let mut actions = view().flex_row().flex_wrap().gap(px(8.0)).child(
            app_button(
                "Cancel calculation",
                BtnKind::Default,
                true,
                false,
                None,
                None,
                move || c.send(UiCommand::WizardCancelFolderSize),
            )
            .test_id("wizard-cancel-size-btn"),
        );
        if snap.is_demo_mode {
            let c = ctrl.clone();
            actions = actions.child(
                app_button(
                    "Show size failure (demo)",
                    BtnKind::Ghost,
                    true,
                    false,
                    None,
                    None,
                    move || c.send(UiCommand::DemoFailFolderSize),
                )
                .test_id("wizard-demo-fail-size-btn"),
            );
        }
        fit_card = fit_card.child(actions);
    }
    if snap.volumes.is_empty() {
        fit_card = fit_card
            .child(text("Choose a destination to check its free space.").text_color(p.muted));
    }

    for vol in &snap.volumes {
        let icon_kind = if !vol.connected {
            IconKind::DriveMissing
        } else if vol.identity.kind == VolumeKind::Internal {
            IconKind::DriveInternal
        } else {
            IconKind::DriveExternal
        };
        let (fit_text, fit_color) = if !vol.connected {
            ("Not connected".to_owned(), p.muted)
        } else if let Some((size, free)) = selected_size
            .and_then(FolderSize::bytes)
            .zip(vol.free_bytes)
        {
            if free < size {
                (format!("{} free · doesn't fit", vol.free_label), p.err)
            } else if vol.low_space {
                (format!("{} free · fits, low", vol.free_label), p.attn)
            } else {
                (format!("{} free · fits", vol.free_label), p.ok)
            }
        } else {
            (format!("{} free", vol.free_label), p.muted)
        };
        fit_card = fit_card.child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .py(px(6.0))
                .border_t_1()
                .border_color(p.hair)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(icon(icon_kind, 14.0, p.muted))
                        .child(
                            text(vol.display_name.clone())
                                .text_size(px(S_COMPACT))
                                .text_color(p.fg),
                        ),
                )
                .child(
                    text(fit_text)
                        .text_size(px(S_SMALL))
                        .text_color(fit_color)
                        .tabular_nums(),
                ),
        );
    }

    fit_card = fit_card.child(
        text("You can leave out large subfolders in step 4.")
            .text_size(px(S_CAPTION))
            .text_color(p.muted)
            .pt(px(4.0)),
    );

    view()
        .flex_row()
        .items_start()
        .gap(px(16.0))
        .w_full()
        .child(folder_table_card)
        .child(fit_card)
}

fn render_step_location(ctrl: AppController, draft: &WizardDraft, is_demo: bool) -> View {
    let p = Palette::current();
    let c_pick = ctrl.clone();
    let c_bad = ctrl.clone();
    let c_good = ctrl.clone();
    let mut checks_col = view()
        .flex_col()
        .gap(px(6.0))
        .pt(px(8.0))
        .test_id("wizard-location-checks");
    checks_col = checks_col.child(section_label("Checks"));
    for chk in &draft.location_checks {
        checks_col = checks_col.child(
            view()
                .flex_row()
                .items_start()
                .gap(px(8.0))
                .child(icon(
                    if chk.ok {
                        IconKind::Check
                    } else {
                        IconKind::Octagon
                    },
                    15.0,
                    if chk.ok { p.ok } else { p.err },
                ))
                .child(
                    text(chk.message.clone())
                        .flex_1()
                        .text_size(px(S_COMPACT))
                        .text_color(if chk.ok { p.fg } else { p.err }),
                ),
        );
    }

    let mut loc_card = card().child(
        view()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .child(
                text("Local folder")
                    .w(px(120.0))
                    .text_size(px(S_COMPACT))
                    .text_color(p.muted),
            )
            .child(mono_text(draft.local_path.clone(), S_SMALL, p.fg).test_id("wizard-local-path"))
            .child(
                app_button(
                    "Choose folder…",
                    BtnKind::Default,
                    true,
                    false,
                    None,
                    None,
                    move || {
                        choose_folder(
                            c_pick.clone(),
                            "Choose local folder",
                            UiCommand::WizardSetLocalPath,
                        );
                    },
                )
                .test_id("wizard-choose-folder-btn"),
            ),
    );

    if draft.local_path.is_empty() {
        loc_card = loc_card
            .child(text("Choose a folder to see its disk and free space.").text_color(p.muted));
    } else if draft.transition_check.is_some() {
        // The enclosing step already shows progress.
    } else if draft.location_check_pending {
        const CHECKING: &str = "Checking disk and free space…";
        loc_card = loc_card.child(
            view()
                .flex_col()
                .gap(px(6.0))
                .child(text(CHECKING).text_color(p.muted))
                .child(progress_bar(None, 4.0, CHECKING)),
        );
    } else {
        if let Some(free) = draft.volume_free_bytes {
            loc_card = loc_card.child(render_location_capacity(draft, free));
        }
        if !draft.location_checks.is_empty() {
            loc_card = loc_card.child(checks_col);
        }
    }

    if is_demo {
        let usual_path = format!("/Volumes/WorkSSD/{}", draft.selected_folder);
        let replacement = if draft.location_check_pending {
            draft.local_path.clone()
        } else if draft.review_scenario == ReviewScenario::BothPopulated
            && draft.local_path == usual_path
        {
            format!("{usual_path}-New")
        } else {
            usual_path
        };
        let pending_path = replacement.clone();
        loc_card = loc_card.child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .pt(px(8.0))
                .border_t_1()
                .border_color(p.hair)
                .child(
                    text("Demo check preview:")
                        .text_size(px(S_CAPTION))
                        .text_color(p.muted),
                )
                .child(
                    app_button(
                        "Checking disk",
                        BtnKind::Ghost,
                        true,
                        false,
                        None,
                        None,
                        move || {
                            ctrl.send(UiCommand::DemoPreviewLocationCheck(pending_path.clone()));
                        },
                    )
                    .test_id("wizard-demo-checking-folder"),
                )
                .child(
                    app_button(
                        "Valid folder",
                        BtnKind::Ghost,
                        true,
                        false,
                        None,
                        None,
                        move || {
                            c_good.send(UiCommand::WizardSetLocalPath(replacement.clone()));
                        },
                    )
                    .test_id("wizard-demo-valid-folder"),
                )
                .child(
                    app_button(
                        "Test volume root error",
                        BtnKind::Ghost,
                        true,
                        false,
                        None,
                        None,
                        move || {
                            c_bad
                                .send(UiCommand::WizardSetLocalPath("/Volumes/WorkSSD".to_owned()));
                        },
                    )
                    .test_id("wizard-demo-invalid-root"),
                ),
        );
    }

    loc_card
}

fn render_location_capacity(draft: &WizardDraft, free: u64) -> View {
    let p = Palette::current();
    let vol_kind_str = match draft.volume_kind {
        VolumeKind::Internal => "internal",
        VolumeKind::External => "external",
    };

    let free_now = format_bytes(free);
    let space_line = match (draft.review_scenario, draft.cloud_total_bytes) {
        (ReviewScenario::CloudToLocal, Some(bytes)) if bytes > free => {
            format!(
                "{free_now} free · download needs about {}",
                format_bytes(bytes)
            )
        }
        (ReviewScenario::CloudToLocal, Some(bytes)) => {
            format!(
                "{free_now} free now · about {} free after the first sync",
                format_bytes(free - bytes)
            )
        }
        _ => format!("{free_now} free"),
    };
    let used_pct = draft
        .volume_total_gb
        .saturating_sub(draft.volume_free_gb)
        .saturating_mul(100)
        .checked_div(draft.volume_total_gb)
        .map(|v| v as u8)
        .unwrap_or(31);

    view()
        .flex_col()
        .gap(px(8.0))
        .test_id("wizard-location-capacity")
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(
                    text("Volume")
                        .w(px(120.0))
                        .text_size(px(S_COMPACT))
                        .text_color(p.muted),
                )
                .child(
                    text(format!(
                        "{} · {} · {}",
                        draft.volume_name, vol_kind_str, draft.volume_fs
                    ))
                    .text_size(px(S_COMPACT))
                    .text_color(p.fg),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_start()
                .gap(px(12.0))
                .child(
                    text("Space")
                        .w(px(120.0))
                        .text_size(px(S_COMPACT))
                        .text_color(p.muted),
                )
                .child(
                    view()
                        .flex_col()
                        .gap(px(4.0))
                        .child(capacity_meter(used_pct, false, space_line.clone(), 280.0))
                        .child(
                            text(space_line)
                                .text_size(px(S_SMALL))
                                .text_color(p.muted)
                                .tabular_nums(),
                        ),
                ),
        )
}

fn suggestion_stats(counts: &SuggestedFolderInventory) -> String {
    let folders = format_count(counts.folder_count as u64);
    let folder_label = if counts.folder_count == 1 {
        "folder"
    } else {
        "folders"
    };
    let files = format_count(counts.file_count as u64);
    let file_label = if counts.file_count == 1 {
        "file"
    } else {
        "files"
    };
    let size = counts
        .total_bytes
        .map_or_else(|| "size unknown".to_owned(), format_bytes);
    format!("{folders} {folder_label}, {files} {file_label}, {size}")
}

fn render_suggestions(ctrl: AppController, draft: &WizardDraft) -> View {
    let p = Palette::current();
    let selected = draft
        .suggested_folders
        .keys()
        .filter(|pattern| draft.suggestion_excluded(pattern))
        .count();
    let all = selected == draft.suggested_folders.len();
    let c_all = ctrl.clone();
    let mut section = view().flex_col().gap(px(6.0))
        .child(wizard_checkbox(all, selected > 0 && !all)
            .test_id("wizard-suggestions-checkbox")
            .on_change(move |_: &bool| c_all.send(UiCommand::WizardSetAllSuggestions(!all)))
            .child(
                view().flex_1().min_w(px(0.0))
                    .child(section_label("Suggested exclusions")),
            ))
        .child(text("Leave out Git history, build outputs, and caches to speed up the first sync. Clear a checkbox to include that folder type.")
            .text_size(px(S_SMALL)).text_color(p.muted));
    for suggestion in SUGGESTED_EXCLUSIONS {
        let Some(counts) = draft.suggested_folders.get(suggestion.pattern) else {
            continue;
        };
        let pattern = suggestion.pattern;
        let excluded = draft.suggestion_excluded(pattern);
        let c = ctrl.clone();
        section = section.child(
            wizard_checkbox(excluded, false)
                .test_id(&format!("wizard-suggestion-{pattern}"))
                .on_change(move |value: &bool| {
                    c.send(UiCommand::WizardSetSuggestion {
                        pattern: pattern.to_owned(),
                        excluded: *value,
                    })
                })
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex_col()
                        .gap(px(2.0))
                        .child(mono_text(pattern.trim_end_matches("**"), S_SMALL, p.fg))
                        .child(
                            text(suggestion_stats(counts))
                                .text_size(px(S_SMALL))
                                .text_color(p.fg),
                        )
                        .child(
                            text(suggestion.reason)
                                .text_size(px(S_TINY))
                                .text_color(p.muted),
                        )
                        .child(
                            text(if excluded { "Left out" } else { "Will upload" })
                                .text_size(px(S_TINY))
                                .text_color(p.muted),
                        ),
                ),
        );
    }
    section
}

fn wizard_checkbox(checked: bool, mixed: bool) -> nsh_base::CheckboxElement {
    let p = Palette::current();
    checkbox()
        .checked(checked)
        .indeterminate(mixed)
        .w_full()
        .min_w(px(0.0))
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .cursor_pointer()
        .focus_visible(focus_ring)
        .indicator_style(move |s| {
            s.w(px(16.0))
                .h(px(16.0))
                .flex_none()
                .rounded(px(4.0))
                .border_1()
                .border_color(if checked || mixed {
                    p.primary
                } else {
                    p.border
                })
                .bg(if checked || mixed { p.primary } else { p.bg })
                .items_center()
                .justify_center()
        })
        .indicator(if checked {
            icon(IconKind::Check, 11.0, p.primary_fg).into_element()
        } else if mixed {
            view().w(px(8.0)).h(px(2.0)).bg(p.primary_fg).into_element()
        } else {
            view().into_element()
        })
}

fn render_step_subfolders(
    ctrl: AppController,
    draft: &WizardDraft,
    pattern_input: Signal<String>,
    pattern_error: Signal<Option<&'static str>>,
    show_all_name_renames: Signal<bool>,
) -> View {
    let p = Palette::current();
    // Fallback table of checkboxes with indentation per §5.4 (reliable keyboard focus & accessibility)
    let mut body = table_body().flex_col().w_full();
    let first_upload =
        draft.review_scenario == ReviewScenario::LocalToCloud && !draft.changing_subfolders;
    for node in &draft.subfolders {
        let c = ctrl.clone();
        let node_id = node.id.clone();
        let indent = 10.0 + (node.depth as f32) * 20.0;
        let chevron = if node.depth == 0 {
            "▾ "
        } else if node.has_children {
            "▸ "
        } else {
            ""
        };
        let label_text = format!("{chevron}{}", node.name);

        let show_archive = first_upload && node.depth == 1 && node.included;
        let item = if show_archive {
            draft
                .archive_candidates
                .iter()
                .find(|item| item.name == node.name)
        } else {
            None
        };
        let checked =
            item.is_some_and(|item| draft.archive_origin(item) != ArchiveChoiceOrigin::Declined);
        body = body.child(
            table_row()
                .w_full()
                .flex_col()
                .gap(px(6.0))
                .py(px(7.0))
                .pr(px(12.0))
                .pl(px(indent))
                .border_t_1()
                .border_color(p.hair)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .w_full()
                        .justify_between()
                        .child(
                            table_cell().flex_1().min_w(px(0.0)).child(
                                checkbox()
                                    .test_id(&format!("subfolder-{}", node.id))
                                    .disabled(node.depth == 0 && !node.has_children)
                                    .checked(if node.depth == 0 && node.has_children {
                                        draft
                                            .subfolders
                                            .iter()
                                            .filter(|n| n.depth == 1)
                                            .all(|n| n.included)
                                    } else {
                                        node.included
                                    })
                                    .w_full()
                                    .min_w(px(0.0))
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .cursor_pointer()
                                    .focus_visible(focus_ring)
                                    .indicator_style({
                                        let inc = node.included;
                                        move |s| {
                                            s.w(px(16.0))
                                                .h(px(16.0))
                                                .flex_none()
                                                .rounded(px(4.0))
                                                .border_1()
                                                .border_color(if inc {
                                                    p.primary
                                                } else {
                                                    p.border
                                                })
                                                .bg(if inc { p.primary } else { p.bg })
                                                .items_center()
                                                .justify_center()
                                        }
                                    })
                                    .indicator(if node.included {
                                        icon(IconKind::Check, 11.0, p.primary_fg).into_element()
                                    } else {
                                        view().into_element()
                                    })
                                    .on_change(move |_: &bool| {
                                        c.send(UiCommand::WizardToggleSubfolder(node_id.clone()));
                                    })
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .child(
                                                text(label_text)
                                                    .flex_1()
                                                    .min_w(px(0.0))
                                                    .truncate()
                                                    .text_color(p.fg),
                                            )
                                            .child(if checked {
                                                view()
                                                    .flex_none()
                                                    .child(icon(IconKind::Archive, 14.0, p.primary))
                                                    .into_element()
                                            } else {
                                                view().into_element()
                                            })
                                            .child(if !node.included {
                                                text(if draft.changing_subfolders {
                                                    "· excluded"
                                                } else {
                                                    "· cloud only"
                                                })
                                                .text_size(px(S_CAPTION))
                                                .text_color(p.muted)
                                                .flex_none()
                                                .into_element()
                                            } else {
                                                view().into_element()
                                            }),
                                    ),
                            ),
                        )
                        .child(
                            table_cell().w(px(80.0)).flex_none().items_end().child(
                                text(node.size_label.clone())
                                    .text_size(px(S_COMPACT))
                                    .text_color(p.fg)
                                    .tabular_nums(),
                            ),
                        ),
                )
                .when(show_archive, |row| {
                    row.child(archive_choice(ctrl.clone(), &node.name, item, checked))
                }),
        );
    }

    let mut tree_card = card()
        .test_id("wizard-subfolder-tree")
        .flex_1()
        .min_w(px(0.0))
        .p(px(6.0))
        .when(
            !draft.changing_subfolders
                && !draft.location_check_pending
                && draft.drive_collection.is_some()
                && matches!(
                    draft.review_scenario,
                    ReviewScenario::CloudToLocal | ReviewScenario::BothPopulated
                ),
            |card| {
                card.child(
                    text(concat!(
                        "Archive options appear only when the Google Drive folder is empty. ",
                        "After the first sync, you can archive folders from the folder's page."
                    ))
                    .text_size(px(S_SMALL))
                    .text_color(p.muted)
                    .px(px(10.0))
                    .test_id("wizard-archive-availability-note"),
                )
            },
        )
        .child(
            table()
                .accessibility_label(format!("Subfolders of {}", draft.selected_folder))
                .w_full()
                .child(
                    table_header().child(
                        table_row()
                            .w_full()
                            .justify_between()
                            .px(px(10.0))
                            .py(px(6.0))
                            .child(
                                table_head()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .child(section_label("Subfolder")),
                            )
                            .child(
                                table_head()
                                    .w(px(80.0))
                                    .flex_none()
                                    .items_end()
                                    .child(section_label("Size")),
                            ),
                    ),
                )
                .child(body),
        );

    let available = draft.available_archives().count();
    if available > 0 {
        let can_restore_suggestions = draft.available_archives().any(|item| {
            item.suggested && draft.archive_origin(item) != ArchiveChoiceOrigin::Suggested
        });
        let (count, saved) = draft
            .selected_archives()
            .fold((0, 0u64), |(count, seconds), item| {
                (
                    count + 1,
                    seconds.saturating_add(item.estimated_seconds_saved),
                )
            });
        let wording = if count == 1 {
            "folder will"
        } else {
            "folders will"
        };
        let summary = if count == 0 {
            "No folders selected for archiving".to_owned()
        } else {
            format!(
                "{count} {wording} be uploaded as archives · saves {}",
                archive_time_saved(saved)
            )
        };
        let mut controls = view().flex_row().flex_wrap().gap(px(8.0));
        for (label, id, action, enabled) in [
            (
                "Tick all",
                "wizard-archive-tick-all",
                ArchiveBulkAction::TickAll,
                count < available,
            ),
            (
                "Tick all suggested",
                "wizard-archive-tick-suggested",
                ArchiveBulkAction::TickSuggested,
                can_restore_suggestions,
            ),
            (
                "Untick all",
                "wizard-archive-untick-all",
                ArchiveBulkAction::UntickAll,
                count > 0,
            ),
        ] {
            let ctrl = ctrl.clone();
            controls = controls.child(
                link_button(label, S_SMALL, move || {
                    ctrl.send(UiCommand::WizardSetAllArchives(action))
                })
                .flex_none()
                .disabled(!enabled)
                .test_id(id),
            );
        }
        tree_card = tree_card.child(
            view()
                .flex_col()
                .gap(px(6.0))
                .p(px(6.0))
                .child(
                    text(summary)
                        .test_id("wizard-archive-summary")
                        .text_size(px(S_SMALL))
                        .text_color(p.muted),
                )
                .child(controls)
                .when(count > 0, |summary| {
                    summary.child(archive_destination_row(
                        ctrl.clone(),
                        draft,
                        "wizard-subfolders-change-archived-originals",
                    ))
                }),
        );
    }

    let included_gb = draft.included_gb();
    let total_opt = draft.total_gb_opt();
    let free_gb = draft
        .volume_free_bytes
        .map(|bytes| bytes as f64 / 1_000_000_000.0);
    let fit = match (free_gb, total_opt) {
        (Some(free), Some(_)) if included_gb > free => format!(
            "Free on {} · {free:.1} GB. The selection exceeds available space.",
            draft.volume_name
        ),
        (Some(free), Some(_)) => format!(
            "Free on {} · {free:.1} GB. The selection fits in the available space.",
            draft.volume_name
        ),
        (Some(free), None) => format!(
            "Free on {} · {free:.1} GB. Selection size unknown.",
            draft.volume_name
        ),
        (None, _) => format!("Free space on {} is unknown.", draft.volume_name),
    };

    let c_toggle_def = ctrl.clone();
    let c_add_pat = ctrl.clone();
    let size_headline = match total_opt {
        Some(total_gb) => view()
            .flex_row()
            .flex_wrap()
            .items_baseline()
            .gap(px(6.0))
            .child(
                text(format!("{included_gb:.1} GB"))
                    .flex_none()
                    .text_size(px(S_QUESTION))
                    .font_weight(W_STRONG)
                    .text_color(p.fg)
                    .tabular_nums(),
            )
            .child(
                text(format!("of {total_gb:.1} GB"))
                    .flex_none()
                    .text_size(px(S_COMPACT))
                    .text_color(p.muted)
                    .tabular_nums(),
            ),
        None => view().child(
            text("Size measuring…")
                .text_size(px(S_CARD_TITLE))
                .font_weight(W_TITLE)
                .text_color(p.muted),
        ),
    };
    let mut side_card = card()
        .test_id("wizard-subfolder-options")
        .w(px(276.0))
        .flex_none()
        .child(card_title(if draft.changing_subfolders {
            "Selected to sync"
        } else {
            "Will be on this Mac"
        }))
        .child(size_headline)
        .child(text(fit).text_size(px(S_SMALL)).text_color(p.muted))
        .child(view().pt(px(4.0)).child(section_label("Always excluded")))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    text("macOS metadata and temporary files")
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(S_SMALL))
                        .text_color(p.fg),
                )
                .child(
                    link_button(
                        if draft.show_default_exclusions {
                            "Hide list"
                        } else {
                            "Show list"
                        },
                        S_SMALL,
                        move || c_toggle_def.send(UiCommand::WizardToggleDefaultExclusions),
                    )
                    .flex_none()
                    .test_id("wizard-default-exclusions-toggle"),
                ),
        );

    if draft.show_default_exclusions {
        let mut list = view()
            .flex_col()
            .gap(px(3.0))
            .bg(p.sunk)
            .rounded(px(6.0))
            .p(px(8.0));
        for entry in DEFAULT_EXCLUSIONS {
            list = list.child(mono_text(entry.pattern, S_TINY, p.muted));
        }
        side_card = side_card.child(list);
    }

    let submit = move || {
        let input = pattern_input.get_untracked();
        match parse_wizard_patterns(&input) {
            Ok(patterns) if !patterns.is_empty() => {
                pattern_error.set(None);
                c_add_pat.send(UiCommand::WizardAddPattern(input));
                pattern_input.set(String::new());
            }
            Ok(_) => pattern_error.set(None),
            Err(error) => pattern_error.set(Some(error)),
        }
    };
    let submit_on_return = submit.clone();
    side_card = side_card
        .child(
            view()
                .pt(px(4.0))
                .child(section_label("Pattern (optional)")),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    input()
                        .test_id("wizard-pattern-input")
                        .multiline(true)
                        .submit_behavior(SubmitBehavior::Submit)
                        .auto_correct(false)
                        .max_h(px(78.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .min_h(px(28.0))
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(7.0))
                        .bg(p.bg)
                        .border_1()
                        .border_color(p.border)
                        .focus(focus_ring)
                        .focus_visible(focus_ring)
                        .text_size(px(S_SMALL))
                        .text_color(p.fg)
                        .placeholder("e.g. *.lrdata/")
                        .value(move || pattern_input.get())
                        .on_change(move |val: &str| {
                            pattern_error.set(None);
                            pattern_input.set(val.to_owned());
                        })
                        .on_submit(move |_: &str| submit_on_return()),
                )
                .child(
                    app_button("Add", BtnKind::Default, true, false, None, None, submit)
                        .flex_none()
                        .test_id("wizard-add-pattern-btn"),
                ),
        );

    if let Some(error) = pattern_error.get() {
        side_card = side_card.child(
            text(error)
                .text_color(p.err)
                .test_id("wizard-pattern-error"),
        );
    }

    let remove_pattern = |pattern: &str| {
        let c_remove = ctrl.clone();
        let removed = pattern.to_owned();
        app_button(
            "Remove",
            BtnKind::Ghost,
            true,
            false,
            None,
            None,
            move || c_remove.send(UiCommand::WizardRemovePattern(removed.clone())),
        )
        .flex_none()
        .accessibility_label(format!("Remove {pattern}"))
        .test_id(&format!("remove-pattern-{pattern}"))
    };

    for pattern in &draft.custom_patterns {
        if !draft.suggested_folders.contains_key(pattern.as_str()) {
            side_card = side_card.child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .test_id(&format!("pattern-row-{pattern}"))
                    .child(
                        mono_text(pattern.clone(), S_SMALL, p.fg)
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate(),
                    )
                    .child(remove_pattern(pattern)),
            );
        }
    }

    if !draft.suggested_folders.is_empty() {
        side_card = side_card.child(render_suggestions(ctrl.clone(), draft));
    }

    let symlink_check = if draft.found_symlinks.is_empty() {
        check_row(IconKind::Check, p.ok, "No symbolic links found.")
    } else {
        check_row(
            IconKind::Alert,
            p.attn,
            &format!(
                "{} symbolic link(s) found and will be skipped: {}",
                draft.found_symlinks.len(),
                draft.found_symlinks.join(", ")
            ),
        )
    };

    let found_card = if draft.transition_check.is_some() {
        view()
    } else if draft.changing_subfolders {
        card()
            .flex_1()
            .child(card_title("Before updating the selection"))
            .child(
                text("Review changes to check both folders and the recovery locations.")
                    .text_color(p.muted),
            )
    } else {
        card()
        .flex_1()
        .child(card_title("What was found"))
        .child(render_name_checks(draft, show_all_name_renames))
        .child(symlink_check)
        .child(check_row(
            IconKind::Alert,
            p.attn,
            "Google Docs, Sheets, Slides and Drive shortcuts are skipped. FolderSync can't list all of them, so it can't say how many there are.",
        ))
    };

    let supported_card = card()
        .flex_1()
        .child(card_title("Supported files"))
        .child(bullet(
            "Ordinary documents, source files, images, videos and archives are synced.",
        ))
        .child(bullet(
            "Symbolic links are not followed; hard-link relationships are not preserved.",
        ))
        .child(bullet(
            "Google Docs, Sheets, Slides and Drive shortcuts are skipped.",
        ))
        .child(bullet("Empty folders are not copied yet."))
        .child(bullet(
            "Finder tags, resource forks, ACLs, permissions and extended attributes are not preserved in v1.",
        ))
        .child(bullet(
            "Don't sync active databases, virtual machine images or application libraries, or folders managed by another sync provider.",
        ))
        .child(bullet(
            "Duplicate names or case/Unicode clashes stop the run for review.",
        ));

    let content = view().flex_col().w_full().gap(px(14.0)).child(
        view()
            .flex_row()
            .items_start()
            .gap(px(16.0))
            .w_full()
            .child(tree_card)
            .child(side_card),
    );
    content.child(
        view()
            .flex_row()
            .items_stretch()
            .gap(px(14.0))
            .w_full()
            .test_id("wizard-subfolder-checks")
            .child(found_card.min_w(px(0.0)).test_id("wizard-subfolder-found"))
            .child(
                supported_card
                    .min_w(px(0.0))
                    .test_id("wizard-subfolder-supported"),
            ),
    )
}

fn archive_choice(
    ctrl: AppController,
    name: &str,
    item: Option<&ArchiveCandidate>,
    checked: bool,
) -> View {
    let p = Palette::current();
    let folder = name.to_owned();
    let invalid_name = [name.to_owned(), format!("{name}.zip")]
        .into_iter()
        .any(|path| !sync_core::validate_names(&[path]).is_empty());
    let disabled_reason = if invalid_name {
        Some("Fix this folder’s name before archiving it.")
    } else {
        item.is_none()
            .then_some("This folder has no files to archive after exclusions.")
    };
    let mut label = view()
        .flex_1()
        .min_w(px(0.0))
        .flex_col()
        .gap(px(2.0))
        .child(
            text("Upload as one archive")
                .text_size(px(S_SMALL))
                .text_color(if disabled_reason.is_some() {
                    p.muted
                } else {
                    p.fg
                }),
        );
    if let Some(item) = item {
        let last_change = chrono::DateTime::from_timestamp(item.last_changed_unix_secs, 0)
            .map(|date| date.format("%b %-d, %Y").to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        let mut details = archive_file_summary(item.file_count, item.bytes);
        if item.suggested {
            details.push_str(&format!(
                " · Last change {last_change} · saves {}",
                archive_time_saved(item.estimated_seconds_saved)
            ));
        } else if checked {
            if item.file_count < ARCHIVE_MIN_FILES {
                details.push_str(" · little time saved");
            }
            if item.recently_changed {
                details.push_str(&format!(
                    " · Changed {last_change}. After archiving, edit its files inside the .zip."
                ));
            }
        }
        label = label.child(text(details).text_size(px(S_TINY)).text_color(p.muted));
    }
    view()
        .min_w(px(0.0))
        .child(
            wizard_checkbox(checked, false)
                .test_id(&format!("wizard-archive-{name}"))
                .accessibility_label(format!("Upload {name} as one archive"))
                .when_some(disabled_reason, |checkbox, reason| {
                    checkbox
                        .disabled(true)
                        .accessibility_label(format!("Upload {name} as one archive. {reason}"))
                })
                .on_change(move |_: &bool| {
                    ctrl.send(UiCommand::WizardToggleArchive(folder.clone()))
                })
                .child(label),
        )
        .when_some(disabled_reason, |view, reason| {
            view.tooltip(
                tooltip().child(
                    nsh_core::element::view()
                        .bg(p.card)
                        .border_1()
                        .border_color(p.border)
                        .rounded(px(6.0))
                        .p(px(6.0))
                        .max_w(px(240.0))
                        .child(text(reason).text_size(px(S_CAPTION)).text_color(p.fg)),
                ),
            )
        })
}

pub(super) fn archive_time_saved(seconds: u64) -> String {
    let minutes = seconds / 60;
    if minutes == 0 {
        "under 1 min".to_owned()
    } else if minutes < 60 {
        format!("about {minutes} min")
    } else if minutes.is_multiple_of(60) {
        format!("about {} hr", minutes / 60)
    } else {
        format!("about {} hr {} min", minutes / 60, minutes % 60)
    }
}

pub(super) fn archive_file_summary(files: u64, bytes: u64) -> String {
    let count = format_count(files);
    let unit = if files == 1 { "file" } else { "files" };
    format!("{count} {unit} · {}", format_bytes(bytes))
}

fn render_step_recovery(ctrl: AppController, draft: &WizardDraft) -> View {
    let p = Palette::current();
    let c_change = ctrl.clone();
    let mut rec_checks = view().pt(px(8.0)).flex_col().gap(px(6.0));
    if let Some(notice) = &draft.local_recovery_default_notice {
        rec_checks = rec_checks.child(
            text(notice.clone())
                .text_size(px(S_SMALL))
                .text_color(p.muted),
        );
    }
    for chk in &draft.recovery_checks {
        rec_checks = rec_checks.child(check_row(
            if chk.ok {
                IconKind::Check
            } else {
                IconKind::Octagon
            },
            if chk.ok { p.ok } else { p.err },
            &chk.message,
        ));
    }
    if let (Some(synced_volume), Some(recovery_volume)) =
        (&draft.volume_identity, &draft.local_recovery_volume)
    {
        rec_checks = rec_checks.child(recovery_drive_row(
            synced_volume,
            &draft.volume_name,
            recovery_volume,
        ));
    }

    card()
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(
                    text("On this Mac")
                        .w(px(120.0))
                        .text_size(px(S_COMPACT))
                        .text_color(p.muted),
                )
                .child(
                    mono_text(draft.local_recovery_path.clone(), S_SMALL, p.fg)
                        .flex_1()
                        .min_w(px(0.0)),
                )
                .child(
                    app_button(
                        "Change…",
                        BtnKind::Default,
                        true,
                        false,
                        None,
                        None,
                        move || {
                            choose_folder(
                                c_change.clone(),
                                "Choose local recovery folder",
                                UiCommand::WizardSetLocalRecoveryPath,
                            );
                        },
                    )
                    .test_id("wizard-change-local-recovery"),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(
                    text("In the cloud")
                        .w(px(120.0))
                        .text_size(px(S_COMPACT))
                        .text_color(p.muted),
                )
                .child(mono_text(draft.cloud_recovery_path.clone(), S_SMALL, p.fg)),
        )
        .child(rec_checks)
}

pub(super) fn choose_folder(
    ctrl: AppController,
    title: &'static str,
    command: impl FnOnce(String) -> UiCommand + 'static,
) {
    let receiver = ctrl.clone();
    ctrl.pick_path(
        OpenDialog::folders().title(title).button_label("Choose"),
        move |path| {
            receiver.send(command(path.to_string_lossy().into_owned()));
        },
    );
}

fn archive_destination_row(ctrl: AppController, draft: &WizardDraft, id: &'static str) -> View {
    let p = Palette::current();
    let mut row = view().flex_col().gap(px(4.0));
    if let Some(path) = &draft.archive_holding_folder {
        row = row.child(
            text(format!("Originals move to: {}", path.display()))
                .text_size(px(S_SMALL))
                .text_color(p.fg),
        );
    }
    for error in &draft.archive_errors {
        row = row.child(check_row(IconKind::Octagon, p.err, error));
    }
    if draft.archive_holding_folder.is_none()
        && draft.archive_errors.is_empty()
        && draft.transition_check.is_none()
    {
        row = row.child(check_row(
            IconKind::Octagon,
            p.err,
            "Could not check where the original folders will be kept.",
        ));
    }
    row.child(
        view().items_start().child(
            app_button(
                "Change…",
                BtnKind::Default,
                true,
                draft.transition_check.is_some(),
                None,
                None,
                move || {
                    choose_folder(
                        ctrl.clone(),
                        "Choose archived originals folder",
                        UiCommand::WizardSetArchivedOriginalsRoot,
                    )
                },
            )
            .test_id(id)
            .accessibility_label("Change archived originals folder"),
        ),
    )
}

pub(super) fn recovery_drive_row(
    synced_volume: &sync_core::VolumeIdentity,
    synced_name: &str,
    recovery: &RecoveryVolume,
) -> View {
    let p = Palette::current();
    let recovery_name = &recovery.display_name;
    if recovery.identity == *synced_volume {
        check_row(
            IconKind::Alert,
            p.attn,
            &format!(
                "The local recovery folder is on {recovery_name}. If that drive fails, its recovery copies are lost too. Keep a separate backup of files you can't replace."
            ),
        )
    } else {
        check_row(
            IconKind::Check,
            p.ok,
            &format!(
                "The local recovery folder is on {recovery_name}, a different drive from {synced_name}."
            ),
        )
    }
}

fn format_bytes_short(bytes: u64) -> String {
    const GB: f64 = 1_000_000_000.0;
    const MB: f64 = 1_000_000.0;
    const KB: f64 = 1_000.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn populated_side(file_count: Option<usize>, total_bytes: Option<u64>) -> Text {
    let details = match (file_count, total_bytes) {
        (Some(n), Some(b)) => format!("{n} files, {}", format_bytes_short(b)),
        (Some(n), None) => format!("{n} files"),
        (None, Some(b)) => format!("about {}", format_bytes_short(b)),
        (None, None) => "size measuring".to_owned(),
    };
    review_files_line("Yes", details)
}

fn review_files_line(contains: &'static str, details: impl Into<SharedString>) -> Text {
    text("Contains files: ")
        .child(text(contains).font_weight(W_TITLE))
        .child(text(" · "))
        .child(text(details.into()))
        .tabular_nums()
}

const ADOPTION_PAGE_SIZE: usize = 10;

fn render_adoption_review(ctrl: AppController, draft: &WizardDraft) -> View {
    use AdoptionChoice::*;
    use AdoptionGroup::*;
    let p = Palette::current();
    let Some(review) = &draft.adoption_review else {
        return card().child(card_title("Compare the two folders")).child(
            text("Choose Check again to compare the files in this Mac folder and Google Drive.")
                .text_color(p.muted),
        );
    };
    let rows = review.differences();
    if rows.is_empty() {
        let total = review.totals(Identical);
        let matched = if total.files == 1 {
            "file matches"
        } else {
            "files match"
        };
        return card()
            .test_id("adoption-identical")
            .child(card_title("These folders already match"))
            .child(text(format!(
                "{} {matched} ({}). FolderSync will start watching them without copying anything.",
                format_count(total.files as u64),
                format_bytes(total.mac_bytes)
            )))
            .child(
                text("FolderSync may update Mac file dates to match Google Drive.")
                    .text_color(p.muted),
            );
    }
    let mut content = card()
        .test_id("adoption-differences")
        .child(card_title("Choose which copies to keep"))
        .child(text("FolderSync saves replaced files in Recovery.").text_color(p.muted));
    for (group, label) in [
        (Identical, "Identical"),
        (Different, "Different"),
        (MacOnly, "Only on this Mac"),
        (DriveOnly, "Only in Google Drive"),
    ] {
        let totals = review.totals(group);
        let files = if totals.files == 1 { "file" } else { "files" };
        let sizes = match group {
            Identical | MacOnly => format_bytes(totals.mac_bytes),
            DriveOnly => format_bytes(totals.drive_bytes),
            Different => format!(
                "{} on this Mac, {} in Drive",
                format_bytes(totals.mac_bytes),
                format_bytes(totals.drive_bytes)
            ),
        };
        content = content.child(
            text(format!(
                "{label} · {} {files} · {sizes}",
                format_count(totals.files as u64)
            ))
            .text_color(p.muted),
        );
    }
    let mut bulk = view().flex_col().gap(px(6.0));
    for (group, actions) in [
        (
            Different,
            &[
                (KeepBoth, "Keep both for all"),
                (UseDrive, "Use Drive’s for all"),
                (UseMac, "Use this Mac’s for all"),
            ][..],
        ),
        (
            MacOnly,
            &[
                (Copy, "Copy all Mac-only files"),
                (Recovery, "Move all Mac-only files to Recovery"),
            ][..],
        ),
        (
            DriveOnly,
            &[
                (Copy, "Copy all Drive-only files"),
                (Recovery, "Move all Drive-only files to Recovery"),
            ][..],
        ),
    ] {
        if review.totals(group).files == 0 {
            continue;
        }
        let mut actions_row = view().flex_row().gap(px(6.0));
        for &(choice, label) in actions {
            let dispatch = ctrl.clone();
            actions_row = actions_row.child(app_button(
                label,
                BtnKind::Default,
                false,
                false,
                None,
                None,
                move || dispatch.send(UiCommand::WizardSetAdoptionGroup(group, choice)),
            ));
        }
        bulk = bulk.child(actions_row);
    }
    content = content.child(bulk);
    let pages = rows.len().div_ceil(ADOPTION_PAGE_SIZE);
    let page = draft.adoption_page.min(pages - 1);
    for row in rows
        .iter()
        .skip(page * ADOPTION_PAGE_SIZE)
        .take(ADOPTION_PAGE_SIZE)
    {
        let choices: &[(AdoptionChoice, &str)] = if row.group == Different {
            &[
                (KeepBoth, "Keep both"),
                (UseDrive, "Use Drive’s"),
                (UseMac, "Use this Mac’s"),
            ]
        } else {
            &[
                (Copy, "Copy to both folders"),
                (Recovery, "Move to Recovery"),
            ]
        };
        let selected = draft
            .adoption_choices
            .get(&row.path)
            .copied()
            .unwrap_or_else(|| row.default_choice());
        let mut buttons = view().flex_row().gap(px(6.0));
        for &(choice, label) in choices {
            let dispatch = ctrl.clone();
            let path = row.path.clone();
            buttons = buttons.child(app_button(
                label,
                if selected == choice {
                    BtnKind::Primary
                } else {
                    BtnKind::Default
                },
                false,
                false,
                None,
                None,
                move || dispatch.send(UiCommand::WizardSetAdoptionChoice(path.clone(), choice)),
            ));
        }
        let sizes = [
            row.mac_bytes
                .map(|bytes| format!("{} on this Mac", format_bytes(bytes))),
            row.drive_bytes
                .map(|bytes| format!("{} in Drive", format_bytes(bytes))),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        content = content.child(
            view()
                .flex_col()
                .gap(px(4.0))
                .border_t_1()
                .border_color(p.hair)
                .child(mono_text(row.path.clone(), S_CAPTION, p.fg))
                .child(text(sizes).text_size(px(S_SMALL)).text_color(p.muted))
                .child(buttons),
        );
    }
    if pages > 1 {
        let prev = ctrl.clone();
        content = content.child(
            view()
                .flex_row()
                .gap(px(8.0))
                .child(app_button(
                    "Previous files",
                    BtnKind::Default,
                    false,
                    page == 0,
                    None,
                    None,
                    move || prev.send(UiCommand::WizardSetAdoptionPage(page.saturating_sub(1))),
                ))
                .child(text(format!("Page {} of {pages}", page + 1)))
                .child(app_button(
                    "Next files",
                    BtnKind::Default,
                    false,
                    page + 1 == pages,
                    None,
                    None,
                    move || ctrl.send(UiCommand::WizardSetAdoptionPage(page + 1)),
                )),
        );
    }
    content.child(
        text(format!(
            "{} to download to this Mac",
            format_bytes(draft.first_sync_required_bytes())
        ))
        .test_id("adoption-download-size"),
    )
}

fn render_step_review(
    ctrl: AppController,
    draft: &WizardDraft,
    is_demo: bool,
    show_all_name_renames: Signal<bool>,
) -> View {
    let p = Palette::current();
    let cloud_path = draft
        .remote_folder_path
        .clone()
        .unwrap_or_else(|| format!("{}:Data/{}", draft.selected_account, draft.selected_folder));
    let cloud_files = || populated_side(draft.cloud_file_count, draft.cloud_total_bytes);
    let local_files = || populated_side(draft.local_file_count, draft.local_total_bytes);
    let empty = || review_files_line("No", "empty");
    let (cloud_files_line, local_files_line) = match draft.review_scenario {
        ReviewScenario::CloudToLocal => (cloud_files(), empty()),
        ReviewScenario::LocalToCloud => {
            (review_files_line("No", "empty (new folder)"), local_files())
        }
        ReviewScenario::BothPopulated => (cloud_files(), local_files()),
        ReviewScenario::BothEmpty => (empty(), empty()),
    };

    let sides = view()
        .flex_row()
        .gap(px(14.0))
        .w_full()
        .child(
            card()
                .flex_1()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(icon(IconKind::Cloud, 16.0, p.muted))
                        .child(card_title("Cloud")),
                )
                .child(mono_text(cloud_path.clone(), S_SMALL, p.fg))
                .child(cloud_files_line),
        )
        .child(
            card()
                .flex_1()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(icon(IconKind::DriveExternal, 16.0, p.muted))
                        .child(card_title("This Mac")),
                )
                .child(mono_text(draft.local_path.clone(), S_SMALL, p.fg))
                .child(local_files_line),
        );

    let excluded = draft.excluded_names();
    let left_out_note = if excluded.is_empty() {
        String::new()
    } else {
        format!(" ({} left out)", excluded.join(", "))
    };

    let direction_card = match draft.review_scenario {
        ReviewScenario::CloudToLocal => view()
            .bg(p.run_bg)
            .border_1()
            .border_color(p.run_bd)
            .rounded(px(12.0))
            .px(px(16.0))
            .py(px(14.0))
            .flex_col()
            .gap(px(6.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(icon(IconKind::Swap, 16.0, p.run))
                    .child(
                        text("First sync: download from the cloud")
                            .text_size(px(S_CARD_TITLE))
                            .font_weight(W_TITLE)
                            .text_color(p.run),
                    ),
            )
            .child(
                text("The local folder is filled from ")
                    .child(mono_text(format!("Data/{}", draft.selected_folder), S_CAPTION, p.fg))
                    .child(text(". Nothing in the cloud is changed by the first sync. After that, changes on either side sync both ways.")),
            )
            .child(
                text(match (draft.cloud_file_count, draft.total_gb_opt()) {
                    (Some(n), Some(_)) => format!(
                        "Preview: about {n} files, {:.1} GB{left_out_note}. This is an estimate; files can change before the sync starts.",
                        draft.included_gb()
                    ),
                    (Some(n), None) => format!(
                        "Preview: about {n} files{left_out_note}. This is an estimate; files can change before the sync starts."
                    ),
                    (None, Some(_)) => format!(
                        "Preview: about {:.1} GB{left_out_note}. This is an estimate; files can change before the sync starts.",
                        draft.included_gb()
                    ),
                    (None, None) => format!(
                        "Preview: size is still measuring{left_out_note}. Files can change before the sync starts."
                    ),
                })
                .text_size(px(S_SMALL))
                .text_color(p.muted),
            ),
        ReviewScenario::LocalToCloud => view()
            .bg(p.run_bg)
            .border_1()
            .border_color(p.run_bd)
            .rounded(px(12.0))
            .px(px(16.0))
            .py(px(14.0))
            .flex_col()
            .gap(px(6.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(icon(IconKind::Swap, 16.0, p.run))
                    .child(
                        text("First sync: upload to the cloud")
                            .text_size(px(S_CARD_TITLE))
                            .font_weight(W_TITLE)
                            .text_color(p.run),
                    ),
            )
            .child(
                text("")
                    .child(mono_text(format!("Data/{}", draft.selected_folder), S_CAPTION, p.fg))
                    .child(text(" is filled from the local folder.")),
            )
            .child(
                text("A marker file is added to both sides so other computers can join. This is an estimate; files can change before the sync starts.")
                    .text_size(px(S_SMALL))
                    .text_color(p.muted),
            ),
        ReviewScenario::BothPopulated => render_adoption_review(ctrl.clone(), draft),
        ReviewScenario::BothEmpty => card()
            .child(card_title("Both folders are empty"))
            .child(
                text("Nothing to copy. FolderSync adds the marker files and starts syncing.")
                    .text_color(p.fg),
            ),
    };

    let rec_local = draft.local_recovery_path.clone();
    let rec_cloud = draft.cloud_recovery_path.clone();
    let c_rec_rev = ctrl.clone();
    let c_rec_open = ctrl.clone();
    // #4: Include custom exclusion patterns in Review "Not synced" summary.
    let mut not_synced_parts: Vec<String> = Vec::new();
    if !excluded.is_empty() {
        not_synced_parts.push(
            excluded
                .iter()
                .map(|n| format!("{}/{n}", draft.selected_folder))
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    for pattern in &draft.custom_patterns {
        if let Some(counts) = draft.suggested_folders.get(pattern.as_str()) {
            not_synced_parts.push(format!(
                "{} · {}",
                pattern.trim_end_matches("**"),
                suggestion_stats(counts)
            ));
        } else {
            not_synced_parts.push(pattern.clone());
        }
    }
    not_synced_parts.push("macOS metadata and temporary files".to_owned());
    let not_synced_text = not_synced_parts.join(" · ");

    let marker_copy = if draft.marker_reused {
        "Another computer already uses this folder. FolderSync reuses its marker file and adds the same marker locally."
    } else {
        "FolderSync creates a new access marker file in both folders so future runs confirm both sides before syncing."
    };

    let details = view().test_id("wizard-review-details").flex_col().gap(px(KV_ROW_GAP))
        .child(kv_row(
            "Recovery locations",
            view()
                .flex_col()
                .gap(px(4.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(mono_text(draft.local_recovery_path.clone(), S_CAPTION, p.fg).flex_1().min_w(px(0.0)))
                        .child(text("·").flex_none().text_size(px(S_SMALL)).text_color(p.muted))
                        .child(link_button("Reveal", S_SMALL, move || {
                            c_rec_rev.send(UiCommand::RevealPath(rec_local.clone()));
                        }).flex_none().test_id("wizard-review-reveal-recovery")),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(mono_text(draft.cloud_recovery_path.clone(), S_CAPTION, p.fg).flex_1().min_w(px(0.0)))
                        .child(text("·").flex_none().text_size(px(S_SMALL)).text_color(p.muted))
                        .child(link_button("Open", S_SMALL, move || {
                            c_rec_open.send(UiCommand::OpenCloudUrl(rec_cloud.clone()));
                        }).flex_none().test_id("wizard-review-open-recovery")),
                )
                .into_element(),
        ))
        .child(kv_row(
            "Not synced",
            text(not_synced_text)
                .test_id("wizard-review-not-synced")
                .text_color(p.fg)
                .into_element(),
        ))
        .child(kv_row(
            "Access marker",
            text(marker_copy)
                .text_color(p.fg)
                .into_element(),
        ))
        .child(kv_row(
            "Protection",
            text(format!(
                "Deletion limit: {DEFAULT_MAX_DELETE_PERCENT}% of tracked files · Keep both versions on conflict · Keep recovery copies"
            ))
            .text_color(p.fg)
            .into_element(),
        ));

    // Demo scenario switcher for Review variants (download, upload, both-populated, both-empty)
    let scenario_bar = {
        let make_btn = |label: &'static str, sc: ReviewScenario, tid: &'static str| {
            let c = ctrl.clone();
            app_button(
                label,
                if draft.review_scenario == sc {
                    BtnKind::Primary
                } else {
                    BtnKind::Default
                },
                true,
                false,
                None,
                None,
                move || c.send(UiCommand::WizardSetReviewScenario(sc)),
            )
            .test_id(tid)
        };
        view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .child(
                text("Demo review variant:")
                    .text_size(px(S_CAPTION))
                    .text_color(p.muted),
            )
            .child(make_btn(
                "Download",
                ReviewScenario::CloudToLocal,
                "review-variant-download",
            ))
            .child(make_btn(
                "Upload",
                ReviewScenario::LocalToCloud,
                "review-variant-upload",
            ))
            .child(make_btn(
                "Both folders have files",
                ReviewScenario::BothPopulated,
                "review-variant-both-populated",
            ))
            .child(make_btn(
                "Both empty",
                ReviewScenario::BothEmpty,
                "review-variant-both-empty",
            ))
    };

    let mut root = view().flex_col().gap(px(14.0)).w_full();
    if is_demo {
        root = root.child(scenario_bar);
        if draft.review_scenario == ReviewScenario::BothPopulated {
            let preview = ctrl.clone();
            root = root.child(
                link_button("Show matching folders (demo)", S_SMALL, move || {
                    preview.send(UiCommand::DemoShowIdenticalAdoption)
                })
                .test_id("demo-adoption-identical"),
            );
        }
    }
    root = root.child(sides).child(direction_card);
    if !draft.name_renames.is_empty() || !draft.found_name_issues.is_empty() {
        root = root.child(card().child(render_name_checks(draft, show_all_name_renames)));
    }
    let archive_space = draft.archive_space();
    if draft.selected_archives().next().is_some() {
        let mut archives = card().child(card_title("Upload as archives"));
        let (files, bytes) = draft.selected_archives().fold((0_u64, 0_u64), |acc, item| {
            (
                acc.0.saturating_add(item.file_count),
                acc.1.saturating_add(item.bytes),
            )
        });
        for item in draft.selected_archives() {
            let choice = if item.suggested {
                ""
            } else {
                " · your choice"
            };
            archives = archives.child(text(format!("{}.zip{choice}", item.name)).text_color(p.fg));
        }
        archives = archives.child(text(archive_file_summary(files, bytes)).text_color(p.fg));
        if let Some(space) = &archive_space {
            archives = archives.child(text(format!(
                "Needs about {} free · {} free on {}",
                crate::contract::format_bytes(space.required_bytes),
                crate::contract::format_bytes(space.free_bytes),
                space.volume_name,
            )));
        }
        archives = archives.child(text(
            "Each folder is replaced by one .zip in this folder and in Google Drive, so every Mac gets the same .zip. After first sync, you can move or delete the originals in Finder."
        ).text_color(p.muted))
            .child(archive_destination_row(ctrl.clone(), draft, "wizard-review-change-archived-originals"));
        root = root.child(archives);
    }
    if draft.review_scenario == ReviewScenario::LocalToCloud
        && draft.remote_folder_path.is_none()
        && draft.included_gb() > 750.0
    {
        root = root.child(
            accented_card(p.attn_bd)
                .test_id("wizard-daily-upload-limit")
                .child(card_title("This first sync will take more than one day"))
                .child(text("Google Drive limits uploads to about 750 GB per day. FolderSync continues automatically after the limit resets.")),
        );
    }
    root = root.child(details);
    if draft.first_sync_exceeds_free_space() {
        root = root.child(
            accented_card(p.err_bd)
                .child(card_title(
                    archive_space
                        .and_then(|space| space.shortage())
                        .unwrap_or_else(|| "The selection exceeds available space".into()),
                ))
                .child(
                    text("Leave out more subfolders or choose a volume with more free space.")
                        .text_color(p.fg),
                ),
        );
    }

    {
        let c_chk = ctrl.clone();
        let checked = draft.no_other_sync_confirmed;
        root = root.child(
            card()
                .test_id("wizard-review-consent")
                .child(
                    wizard_checkbox(checked, false)
                        .test_id("wizard-no-other-sync-checkbox")
                        .gap(px(10.0))
                        .on_change(move |next: &bool| {
                            c_chk.send(UiCommand::WizardSetNoOtherSyncConfirmed(*next));
                        })
                        .child(
                            text(format!(
                                "No other sync app manages {}. If one does, stop it for this folder first.",
                                draft.local_path
                            ))
                            .flex_1()
                            .min_w(px(0.0))
                            .text_color(p.fg),
                        ),
                )
                .child(
                    text("Keep the destination folder unchanged until the first sync finishes. Ask others with access to wait before editing it.")
                    .pl(px(26.0))
                    .text_size(px(S_SMALL))
                    .text_color(p.muted),
                ),
        );
    }

    root
}

fn render_first_sync(ctrl: AppController, snap: &UiSnapshot) -> View {
    let draft = &snap.wizard;
    let migration = draft.filter_migration_progress.as_ref();
    let p = Palette::current();
    let c_stop = ctrl.clone();
    let c_done = ctrl.clone();
    let c_open_detail = ctrl.clone();
    let c_demo_finish = ctrl.clone();
    let first_sync_mapping = draft
        .first_sync_mapping_id
        .as_ref()
        .and_then(|id| snap.mapping(id));
    if let Some(mapping) = first_sync_mapping.filter(|mapping| mapping.awaiting_first_sync_retry())
    {
        let presented = mapping.presented_status(snap.active_run.as_ref(), snap.scheduling_paused);
        let mut status = card().child(card_title(presented.status_line));
        if let Some(cause) = presented.why_line {
            status = status.child(text(cause).text_color(p.muted));
        }
        if mapping.upload_limit_resume_at.is_some() {
            status = status.child(text(rclone_adapter::DRIVE_UPLOAD_LIMIT_MESSAGE));
        }
        if let Some(progress) = mapping.first_sync_progress_label() {
            status = status.child(text(progress));
        }
        status = status.child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(super::continue_first_sync_now(&ctrl, &mapping.id))
                .children(mapping.latest_inspectable_run_id().map(|run_id| {
                    super::run_details_link(&ctrl, &mapping.id, run_id, S_COMPACT)
                        .test_id("wizard-first-sync-run-details")
                })),
        );
        return view()
            .flex_col()
            .gap(px(14.0))
            .child(page_title(format!("First sync · {}", mapping.display_name)))
            .child(status)
            .child(link_button("Back to Overview", S_SMALL, move || {
                c_done.navigate(ScreenRoute::Overview)
            }));
    }
    if let Some(mapping) = first_sync_mapping
        && let crate::contract::StatusModifier::StoppedFirstSync(stopped) = &mapping.modifier
    {
        let presented = mapping.presented_status(snap.active_run.as_ref(), snap.scheduling_paused);
        let mut status = card().child(card_title(presented.status_line));
        if let Some(cause) = draft.first_sync_error.as_ref().or(stopped.cause.as_ref()) {
            status = status.child(text(cause.clone()).text_color(p.muted));
        }
        if let Some(run_id) = draft
            .first_sync_error_run_id
            .as_ref()
            .or_else(|| mapping.latest_inspectable_run_id())
        {
            status = status.child(
                super::run_details_link(&ctrl, &mapping.id, run_id, S_COMPACT)
                    .test_id("wizard-first-sync-run-details"),
            );
        }
        if mapping.uses_manual_first_sync_resume() {
            status = status.child(super::stopped_first_sync_actions(
                &ctrl,
                &mapping.id,
                &mapping.display_name,
            ));
        }
        return view()
            .flex_col()
            .gap(px(14.0))
            .child(page_title(format!("First sync · {}", mapping.display_name)))
            .child(status)
            .child(link_button("Back to Overview", S_SMALL, move || {
                c_done.navigate(ScreenRoute::Overview)
            }));
    }
    let elapsed = format_duration(draft.first_sync_elapsed_secs);
    let archives = || {
        snap.archives
            .iter()
            .filter(|entry| draft.first_sync_mapping_id.as_ref() == Some(&entry.mapping_id))
    };
    let archive_progress = archives()
        .find_map(|entry| match entry.state {
            ArchiveState::Creating { bytes, total } => Some((
                archive_progress_label(&entry.folder, bytes, total),
                archive_percent(bytes, total),
            )),
            _ => None,
        })
        .or_else(|| {
            archives()
                .find(|entry| entry.state == ArchiveState::Pending)
                .map(|entry| {
                    (
                        format!("Preparing to create archive {}", entry.folder),
                        None,
                    )
                })
        });

    // #4: Direction-accurate verb and progress text.
    let (verb, in_flight_line) = match draft.review_scenario {
        ReviewScenario::LocalToCloud => (
            "Uploading",
            format!("Uploading to the cloud · elapsed {elapsed}"),
        ),
        ReviewScenario::BothEmpty => (
            "Setting up",
            format!("Checking access markers · elapsed {elapsed}"),
        ),
        ReviewScenario::CloudToLocal => ("Downloading", format!("Downloading · elapsed {elapsed}")),
        ReviewScenario::BothPopulated => (
            "Setting up",
            format!("Applying your choices and checking both folders · elapsed {elapsed}"),
        ),
    };

    let progress = snap
        .active_run
        .as_ref()
        .filter(|run| draft.first_sync_mapping_id.as_ref() == Some(&run.mapping_id))
        .and_then(|run| run.transfer_progress());

    let preflight_done = snap.is_demo_mode || draft.first_sync_preflight_done;
    let markers_ready = snap.is_demo_mode || draft.first_sync_markers_ready;
    let preflight_row = if preflight_done {
        check_row(
            IconKind::Check,
            p.ok,
            "Checked account, folders and volume again",
        )
    } else if draft.first_sync_error.is_some() {
        check_row(
            IconKind::Octagon,
            p.err,
            "Account, folder, and volume check failed",
        )
    } else {
        check_row(
            IconKind::Sync,
            p.run,
            "Checking what’s already in Google Drive. Large folders can take several minutes.",
        )
    };
    let marker_row = if markers_ready {
        check_row(IconKind::Check, p.ok, "Marker files in place")
    } else if draft.first_sync_error.is_some() {
        check_row(IconKind::Dash, p.muted, "Marker files not verified")
    } else {
        check_row(IconKind::Dash, p.muted, "Verifying marker files")
    };

    let completed_mapping = draft
        .first_sync_mapping_id
        .as_ref()
        .and_then(|id| snap.mapping(id));
    let finish_mode_done = if completed_mapping.is_some_and(|m| !m.scheduling_enabled) {
        "Automatic sync stays off for this mapping"
    } else if completed_mapping.is_some_and(|m| m.state.intent == sync_core::Intent::Paused) {
        "Automatic sync stays paused for this mapping"
    } else if snap.scheduling_paused {
        "Automatic sync is ready when scheduling resumes"
    } else {
        "Automatic sync is now on"
    };
    let finish_mode_pending = "Enable automatic sync after verification";
    let mut progress_card = if let Some(migration) = migration {
        render_filter_migration_rows(migration, draft)
    } else {
        card().child(preflight_row).child(marker_row)
    };

    if let Some(err) = &draft.first_sync_error {
        progress_card = progress_card.child(check_row(IconKind::Octagon, p.err, err));
        if let (Some(mapping_id), Some(run_id)) =
            (&draft.first_sync_mapping_id, &draft.first_sync_error_run_id)
        {
            progress_card = progress_card.child(
                super::run_details_link(&ctrl, mapping_id, run_id, S_COMPACT)
                    .test_id("wizard-first-sync-run-details"),
            );
        }
    } else if draft.first_sync_completed {
        if migration.is_none() {
            progress_card = progress_card
                .child(check_row(
                    IconKind::Check,
                    p.ok,
                    &format!("{verb} finished"),
                ))
                .child(check_row(IconKind::Check, p.ok, "Checked the result"));
        }
        progress_card = progress_card.child(check_row(IconKind::Check, p.ok, finish_mode_done));
    } else if migration.is_none() {
        let active_line = if draft.first_sync_stopping && archive_progress.is_some() {
            text(format!("Stopping archive creation… · elapsed {elapsed}"))
        } else if draft.first_sync_stopping {
            emphasized_line("Stopping", format!(" first sync… · elapsed {elapsed}"))
        } else if let Some((label, _)) = &archive_progress {
            text(format!("{label} · elapsed {elapsed}"))
        } else if !preflight_done {
            text(format!(
                "Checking folders before syncing… · elapsed {elapsed}"
            ))
        } else if let Some(rest) = in_flight_line.strip_prefix(verb) {
            emphasized_line(verb, rest.to_owned())
        } else {
            text(in_flight_line)
        };
        let (percent, label) = if let Some((label, percent)) = archive_progress.as_ref() {
            (*percent, label.clone())
        } else {
            (
                progress
                    .and_then(|progress| progress.percent())
                    .map(f32::from),
                format!("{verb} {}", draft.selected_folder),
            )
        };
        let mut transfer = view()
            .flex_1()
            .max_w(px(460.0))
            .flex_col()
            .gap(px(6.0))
            .child(active_line.tabular_nums())
            .child(progress_bar(percent, 6.0, label));
        if archive_progress.is_none()
            && let Some(progress) = progress
        {
            transfer = transfer.child(text(progress.line()).text_color(p.fg).tabular_nums());
        }
        progress_card = progress_card
            .child(
                view()
                    .flex_row()
                    .items_start()
                    .gap(px(10.0))
                    .py(px(4.0))
                    .child(icon(IconKind::Sync, 16.0, p.run))
                    .child(transfer),
            )
            .child(check_row(IconKind::Dash, p.muted, "Check the result"))
            .child(check_row(IconKind::Dash, p.muted, finish_mode_pending));
    }

    let c_back_review = ctrl.clone();
    let mut footer_btns = view()
        .flex_row()
        .flex_wrap()
        .gap(px(8.0))
        .pt(px(8.0))
        .child(app_button(
            "Back to Overview",
            BtnKind::Default,
            true,
            false,
            None,
            None,
            move || c_done.navigate(ScreenRoute::Overview),
        ));

    if draft.first_sync_error.is_some() && draft.review_scenario != ReviewScenario::BothPopulated {
        let changed_mapping = draft
            .first_sync_mapping_id
            .clone()
            .filter(|_| draft.changing_subfolders);
        let held = changed_mapping
            .as_ref()
            .and_then(|id| snap.mapping(id))
            .is_some_and(|mapping| mapping.filter_migration_held);
        footer_btns = footer_btns.child(app_button(
            if held {
                "Review recovery"
            } else if changed_mapping.is_some() {
                "Open mapping"
            } else {
                "Back to Review"
            },
            BtnKind::Primary,
            true,
            false,
            None,
            None,
            move || {
                if let Some(id) = &changed_mapping {
                    if held {
                        c_back_review.open_recovery(id.clone());
                    } else {
                        c_back_review.navigate(ScreenRoute::MappingDetail(id.clone()));
                    }
                } else {
                    c_back_review.send(UiCommand::WizardSetStep(WizardStep::Review));
                }
            },
        ));
    }

    if draft.first_sync_completed
        && let Some(mid) = draft.first_sync_mapping_id.clone()
    {
        footer_btns = footer_btns.child(
            app_button(
                "Open mapping",
                BtnKind::Primary,
                true,
                false,
                None,
                None,
                move || c_open_detail.navigate(ScreenRoute::MappingDetail(mid.clone())),
            )
            .test_id("wizard-open-completed-mapping-btn"),
        );
    } else if draft.review_scenario == ReviewScenario::BothPopulated
        && draft.first_sync_error.is_some()
        && let Some(mid) = draft.first_sync_mapping_id.clone()
    {
        if draft.adoption_pending {
            footer_btns = footer_btns.child(super::continue_folder_setup(
                &ctrl,
                &mid,
                "wizard-continue-adoption",
            ));
        } else {
            let compare = ctrl.clone();
            footer_btns = footer_btns.child(app_button(
                "Compare again",
                BtnKind::Primary,
                false,
                false,
                None,
                None,
                move || compare.send(UiCommand::FinishSetup(mid.clone())),
            ));
        }
    } else if snap.is_demo_mode && archive_progress.is_some() {
        footer_btns = footer_btns.child(
            app_button(
                "Finish archive (demo)",
                BtnKind::Primary,
                true,
                false,
                None,
                None,
                move || c_demo_finish.send(UiCommand::WizardCompleteDemoArchive),
            )
            .test_id("wizard-demo-complete-archive-btn"),
        );
    } else if snap.is_demo_mode {
        footer_btns = footer_btns.child(
            app_button(
                if migration.is_some() {
                    "Finish update (demo)"
                } else {
                    "Finish first sync (demo)"
                },
                BtnKind::Primary,
                true,
                false,
                None,
                None,
                move || c_demo_finish.send(UiCommand::WizardCompleteDemoFirstSync),
            )
            .test_id("wizard-demo-complete-first-sync-btn"),
        );
    }

    progress_card = progress_card.child(footer_btns);

    let (title, close_line) = match migration {
        Some(progress) if progress.restoring => (
            "Put moved files back",
            "You can close this window. The restore continues while FolderSync runs.",
        ),
        Some(_) => (
            "Update subfolder selection",
            "You can close this window. The update continues while FolderSync runs.",
        ),
        None => (
            "First sync",
            "You can close this window. The first sync continues while FolderSync runs.",
        ),
    };
    let mut header_row = view().flex_row().items_end().justify_between().child(
        view()
            .flex_col()
            .gap(px(3.0))
            .child(page_title(format!("{title} · {}", draft.selected_folder)))
            .child(text(close_line).text_color(p.muted)),
    );

    if !draft.first_sync_completed && draft.first_sync_error.is_none() {
        let stopping = draft.first_sync_stopping;
        header_row = header_row.child(
            app_button(
                if stopping { "Stopping…" } else { "Stop" },
                BtnKind::Default,
                false,
                stopping,
                Some(IconKind::Stop),
                stopping.then_some(if migration.is_some() {
                    "Waiting for the subfolder update to stop"
                } else {
                    "Waiting for the active first sync to stop"
                }),
                move || c_stop.send(UiCommand::WizardStopFirstSync),
            )
            .test_id("wizard-stop-first-sync-btn"),
        );
    }

    view()
        .flex_col()
        .w_full()
        .gap(px(14.0))
        .child(header_row)
        .child(progress_card)
}

fn render_filter_migration_rows(progress: &FilterMigrationProgress, draft: &WizardDraft) -> View {
    use FilterMigrationPhase::*;

    let p = Palette::current();
    let mut steps = Vec::new();
    if progress.restoring {
        steps.push((Restoring, "Restore moved files to Google Drive"));
    } else {
        steps.push((CatchUp, "Catch up with the current selection"));
        steps.push((Checking, "Compare the folders with the new selection"));
        if progress.moves_drive_files {
            steps.push((MovingToRecovery, "Move excluded cloud files to Recovery"));
        }
        steps.push((Rebaseline, "Set up the new selection"));
    }
    steps.push((Verifying, "Check the result"));

    let active = steps.iter().position(|(phase, _)| *phase == progress.phase);
    let mut rows = card();
    for (index, (_, label)) in steps.into_iter().enumerate() {
        let row = if draft.first_sync_completed || active.is_some_and(|step| index < step) {
            check_row(IconKind::Check, p.ok, label)
        } else if active == Some(index) && draft.first_sync_error.is_none() {
            check_row(IconKind::Sync, p.run, label)
        } else {
            check_row(IconKind::Dash, p.muted, label)
        };
        rows = rows.child(row);
    }
    rows
}

fn render_wizard_footer(
    ctrl: AppController,
    draft: &WizardDraft,
    skip_account: bool,
    account_ready: bool,
    folder_ready: bool,
    demo: bool,
) -> View {
    let p = Palette::current();
    let c_cancel = ctrl.clone();
    let c_save = ctrl.clone();
    let check = draft.transition_check.as_ref();
    let creating = check.is_some_and(|check| check.creating_folder);
    let mut row = view()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .pt(px(14.0))
        .mt(px(18.0))
        .border_t_1()
        .border_color(p.hair)
        .child(app_button(
            "Cancel",
            BtnKind::Default,
            false,
            false,
            None,
            None,
            move || c_cancel.navigate(ScreenRoute::Overview),
        ))
        .child(
            app_button(
                if check.is_some_and(|check| check.saving_draft) {
                    "Saving draft…"
                } else {
                    "Save draft"
                },
                BtnKind::Default,
                false,
                creating || check.is_some_and(|check| check.saving_draft),
                None,
                None,
                move || {
                    c_save.send(UiCommand::WizardSaveDraft);
                    if demo {
                        c_save.navigate(ScreenRoute::Overview);
                    }
                },
            )
            .test_id("wizard-save-draft-btn"),
        )
        .child(view().flex_1());

    if draft.step >= WizardStep::Location && !draft.local_path.is_empty() && check.is_none() {
        let c = ctrl.clone();
        row = row.child(
            link_button("Check again", S_SMALL, move || {
                c.send(UiCommand::WizardCheckAgain)
            })
            .test_id("wizard-check-again"),
        );
    }

    if demo && !creating {
        let c = ctrl.clone();
        let (label, command, id) = if check.is_some() {
            (
                "Finish check",
                UiCommand::DemoFinishWizardCheck,
                "wizard-demo-finish-check",
            )
        } else {
            (
                "Preview checking",
                UiCommand::DemoPreviewWizardCheck,
                "wizard-demo-preview-check",
            )
        };
        row = row.child(
            app_button(label, BtnKind::Ghost, true, false, None, None, move || {
                c.send(command.clone())
            })
            .test_id(id),
        );
    }

    if let Some(prev) = draft.step.prev(skip_account) {
        let c_back = ctrl.clone();
        row = row.child(
            app_button(
                "Back",
                BtnKind::Default,
                false,
                false,
                None,
                None,
                move || c_back.send(UiCommand::WizardSetStep(prev)),
            )
            .disabled(check.is_some_and(|check| !check.waiting))
            .test_id("wizard-back-btn"),
        );
    }

    if check.is_some() && !creating {
        if draft.step == WizardStep::Review
            && draft.review_scenario == ReviewScenario::BothPopulated
        {
            let cancel = ctrl.clone();
            row = row.child(
                link_button("Cancel comparison", S_SMALL, move || {
                    cancel.send(UiCommand::WizardCancelComparison)
                })
                .test_id("wizard-cancel-comparison"),
            );
        }
        return row.child(
            app_button(
                "Checking…",
                BtnKind::Primary,
                false,
                true,
                None,
                None,
                || {},
            )
            .test_id("wizard-continue-btn"),
        );
    }

    if draft.step == WizardStep::Review {
        {
            let c_start = ctrl.clone();
            let can_start = draft.can_start_first_sync();
            let tip = if !draft.location_valid() {
                Some("Fix the failing location checks first")
            } else if !draft.recovery_valid() {
                Some("Fix the failing recovery location checks first")
            } else if draft.first_sync_exceeds_free_space() {
                Some("Leave out more subfolders or choose another volume")
            } else if !draft.archives_reviewed() {
                Some("Resolve the archive checks first")
            } else if !draft.no_other_sync_confirmed {
                Some("Confirm the checkbox first")
            } else {
                None
            };
            row = row.child(
                app_button(
                    if draft.selected_archives().next().is_some() {
                        "Create archives and start first sync"
                    } else {
                        "Start first sync"
                    },
                    BtnKind::Primary,
                    false,
                    !can_start,
                    None,
                    tip,
                    move || c_start.send(UiCommand::WizardStartFirstSync),
                )
                .test_id("wizard-start-first-sync-btn"),
            );
        }
    } else if let Some(next) = draft.step.next() {
        let c_next = ctrl.clone();
        let next_disabled = creating
            || !draft.can_visit_step(next)
            || (draft.step == WizardStep::Account && !account_ready)
            || (draft.step == WizardStep::Folder && !folder_ready);
        let tip = if draft.step == WizardStep::Location
            && !draft.local_path.is_empty()
            && !draft.location_check_pending
            && !draft.location_valid()
        {
            Some("Fix the location checks first")
        } else if draft.step == WizardStep::Recovery && !draft.recovery_valid() {
            Some("Fix the recovery folder checks first")
        } else {
            None
        };
        row = row.child(
            app_button(
                "Continue",
                BtnKind::Primary,
                false,
                next_disabled,
                None,
                tip,
                move || c_next.send(UiCommand::WizardSetStep(next)),
            )
            .test_id("wizard-continue-btn"),
        );
    }

    row
}

fn radio_circle(checked: bool, disabled: bool) -> View {
    let p = Palette::current();
    let border = if checked && !disabled {
        p.primary
    } else {
        p.border
    };
    view()
        .w(px(16.0))
        .h(px(16.0))
        .rounded_full()
        .border_1()
        .border_color(border)
        .bg(p.bg)
        .items_center()
        .justify_center()
        .flex_none()
        .child(if checked {
            view()
                .w(px(8.0))
                .h(px(8.0))
                .rounded_full()
                .bg(p.primary)
                .into_element()
        } else {
            view().into_element()
        })
}

fn check_row(icon_kind: IconKind, tint: AdaptiveColor, message: &str) -> View {
    let p = Palette::current();
    view()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .py(px(2.0))
        .child(icon(icon_kind, 15.0, tint))
        .child(
            text(message.to_owned())
                .flex_1()
                .min_w(px(0.0))
                .text_size(px(S_COMPACT))
                .text_color(p.fg),
        )
}

fn render_name_checks(draft: &WizardDraft, show_all_name_renames: Signal<bool>) -> View {
    let p = Palette::current();
    if draft.found_name_issues.is_empty() && draft.name_renames.is_empty() {
        return check_row(IconKind::Check, p.ok, "No duplicate or clashing names.");
    }

    let mut checks = view().flex_col().w_full().min_w(px(0.0)).gap(px(4.0));
    if !draft.name_renames.is_empty() {
        checks = checks.child(render_name_rename_preview(
            draft.name_renames.clone(),
            show_all_name_renames,
        ));
    }
    for problem in &draft.found_name_issues {
        checks = checks.child(check_row(IconKind::Octagon, p.err, problem));
    }
    checks
}

fn render_name_rename_preview(
    changes: Vec<NameRename>,
    show_all: Signal<bool>,
) -> impl IntoElement {
    const PREVIEW_COUNT: usize = 3;
    dynamic(move || {
        let p = Palette::current();
        let expanded = show_all.get();
        let count = changes.len();
        let subject = if count == 1 {
            "1 name contains".to_owned()
        } else {
            format!("{count} names contain")
        };
        let mut preview = view()
            .test_id("wizard-name-renames")
            .flex_col()
            .w_full()
            .min_w(px(0.0))
            .items_start()
            .gap(px(3.0))
            .child(check_row(
                IconKind::Swap,
                p.muted,
                &format!("{subject} characters Google Drive or other computers can't use. FolderSync will replace them with “-”."),
            ));
        for change in changes
            .iter()
            .take(if expanded { count } else { PREVIEW_COUNT })
        {
            preview = preview.child(
                mono_text(change.label(), S_SMALL, p.muted)
                    .w_full()
                    .min_w(px(0.0))
                    .pl(px(23.0)),
            );
        }
        if count > PREVIEW_COUNT {
            preview = preview.child(
                link_button(
                    if expanded {
                        "Show fewer names"
                    } else {
                        "Show all names"
                    },
                    S_SMALL,
                    move || {
                        show_all.set(!expanded);
                    },
                )
                .role(AccessibilityRole::Button)
                .test_id("wizard-name-renames-toggle"),
            );
        }
        preview
    })
}

fn bullet(line: &str) -> View {
    let p = Palette::current();
    view()
        .flex_row()
        .items_start()
        .gap(px(6.0))
        .child(text("•").text_size(px(S_SMALL)).text_color(p.muted))
        .child(
            text(line.to_owned())
                .flex_1()
                .min_w(px(0.0))
                .text_size(px(S_SMALL))
                .text_color(p.fg),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[component]
    fn CheckingFirstSyncFixture() -> impl IntoElement {
        let ctrl = AppController::new_demo(std::rc::Rc::new(crate::demo::DemoSource::default()));
        let mut snap = ctrl.snapshot.get_untracked();
        snap.wizard.step = WizardStep::FirstSync;
        snap.wizard.review_scenario = ReviewScenario::LocalToCloud;
        snap.wizard.first_sync_preflight_done = false;
        snap.wizard.first_sync_markers_ready = false;
        snap.is_demo_mode = false;
        render_first_sync(ctrl, &snap)
    }

    #[test]
    fn large_resume_explains_the_wait_before_transfers() {
        use nsh_core::element::Root;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        let mut app =
            Headless::start(EngineConfig::new(Root::of::<CheckingFirstSyncFixture>())).unwrap();
        app.first_render().unwrap();
        assert!(
            app.screen()
                .texts()
                .iter()
                .any(|line| line.contains("Large folders can take several minutes"))
        );
    }

    fn failed_adoption_view(pending: bool) -> View {
        let ctrl = AppController::new_demo(std::rc::Rc::new(crate::demo::DemoSource::default()));
        let mut snap = ctrl.snapshot.get_untracked();
        snap.wizard.step = WizardStep::FirstSync;
        snap.wizard.review_scenario = ReviewScenario::BothPopulated;
        snap.wizard.first_sync_mapping_id = Some("projects".into());
        snap.wizard.first_sync_error = Some("The folders changed after comparison.".into());
        snap.wizard.adoption_pending = pending;
        snap.is_demo_mode = false;
        render_first_sync(ctrl, &snap)
    }

    #[component]
    fn FailedAdoptionFixture() -> impl IntoElement {
        failed_adoption_view(false)
    }

    #[component]
    fn PendingAdoptionWizardFixture() -> impl IntoElement {
        failed_adoption_view(true)
    }

    #[test]
    fn failed_adoption_only_offers_a_fresh_comparison() {
        use nsh_core::element::Root;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        let mut app =
            Headless::start(EngineConfig::new(Root::of::<FailedAdoptionFixture>())).unwrap();
        app.first_render().unwrap();
        let screen = app.screen();
        let texts = screen.texts();
        assert!(texts.contains(&"Compare again"));
        assert!(!texts.contains(&"Back to Review"));
    }

    #[test]
    fn pending_adoption_can_continue_from_wizard() {
        use nsh_core::element::Root;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        let mut app =
            Headless::start(EngineConfig::new(Root::of::<PendingAdoptionWizardFixture>())).unwrap();
        app.first_render().unwrap();
        let screen = app.screen();
        assert!(screen.matches("id:wizard-continue-adoption").unwrap());
        assert!(!screen.texts().contains(&"Back to Review"));
        assert!(!screen.texts().contains(&"Compare again"));
    }

    fn pending_adoption_controller() -> (AppController, sync_core::MappingId) {
        let ctrl = AppController::new_demo(std::rc::Rc::new(crate::demo::DemoSource::default()));
        let id = sync_core::MappingId::new("research");
        ctrl.snapshot.update(|snapshot| {
            let mapping = snapshot
                .mappings
                .iter_mut()
                .find(|mapping| mapping.id == id)
                .unwrap();
            mapping.state = sync_core::MappingState::new(
                sync_core::Readiness::NeedsInitialization,
                sync_core::Execution::Idle,
                sync_core::Intent::Enabled,
            );
            mapping.modifier = crate::contract::StatusModifier::None;
            mapping.available_actions = sync_core::available_actions(&mapping.state);
            mapping.scheduling_enabled = false;
            mapping.adoption_pending = true;
            snapshot.active_run = None;
        });
        (ctrl, id)
    }

    #[component]
    fn PendingAdoptionOverviewFixture() -> impl IntoElement {
        super::super::overview::overview_view(pending_adoption_controller().0)
    }

    #[component]
    fn PendingAdoptionDetailFixture() -> impl IntoElement {
        let (ctrl, id) = pending_adoption_controller();
        super::super::detail::detail_view(ctrl, id)
    }

    #[test]
    fn pending_adoption_can_continue_from_overview() {
        use nsh_core::element::Root;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        let mut config = EngineConfig::new(Root::of::<PendingAdoptionOverviewFixture>());
        config.viewport = size(px(1120.0), px(1600.0));
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        assert!(
            app.screen()
                .matches("id:continue-adoption-research")
                .unwrap()
        );
    }

    #[test]
    fn pending_adoption_can_continue_from_mapping_detail() {
        use nsh_core::element::Root;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        let mut config = EngineConfig::new(Root::of::<PendingAdoptionDetailFixture>());
        config.viewport = size(px(1120.0), px(1600.0));
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        assert!(app.screen().matches("id:detail-continue-adoption").unwrap());
    }

    #[component]
    fn FolderActionsFixture() -> impl IntoElement {
        let demo = std::rc::Rc::new(crate::demo::DemoSource::default());
        let ctrl = AppController::new_demo(demo);
        wizard_view(ctrl)
    }

    #[test]
    fn wizard_folder_create_shows_progress_and_disables_conflicting_controls() {
        use nsh_core::element::Root;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        let mut app =
            Headless::start(EngineConfig::new(Root::of::<FolderActionsFixture>())).unwrap();
        app.first_render().unwrap();
        app.press("id:wizard-continue-btn").unwrap();
        app.press("id:wizard-new-folder-btn").unwrap();
        app.type_text("id:wizard-new-folder-name", "New-Folder")
            .unwrap();
        app.press("id:wizard-create-folder-btn").unwrap();

        assert!(app.screen().texts().contains(&"Creating…"));
        assert!(
            app.screen()
                .matches("id:wizard-create-folder-spinner")
                .unwrap()
        );
        for id in [
            "wizard-new-folder-name",
            "wizard-cancel-new-folder-btn",
            "wizard-create-folder-btn",
            "wizard-folder-Projects",
            "wizard-continue-btn",
            "wizard-step-3",
            "wizard-save-draft-btn",
        ] {
            assert!(!app.screen().enabled(&format!("id:{id}")).unwrap(), "{id}");
        }
        app.wait_for("Where New-Folder fits").unwrap();
        assert!(app.screen().enabled("id:wizard-continue-btn").unwrap());
    }

    #[component]
    fn RebuildingPickerFixture() -> impl IntoElement {
        let ctrl = AppController::new_demo(std::rc::Rc::new(crate::demo::DemoSource::default()));
        let revision = signal(0);
        let path = ctrl.snapshot;
        view()
            .child(dynamic(move || {
                let ctrl = ctrl.clone();
                app_button(
                    format!("Choose folder {}", revision.get()),
                    BtnKind::Default,
                    false,
                    false,
                    None,
                    None,
                    move || {
                        choose_folder(
                            ctrl.clone(),
                            "Choose local folder",
                            UiCommand::WizardSetLocalPath,
                        );
                        revision.update(|value| *value += 1);
                    },
                )
                .test_id("rebuilding-picker")
                .into_element()
            }))
            .child(text(move || path.get().wizard.local_path))
    }

    #[test]
    fn wizard_folder_picker_keeps_first_selection_across_view_rebuild() {
        use nsh_core::element::Root;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        let mut app =
            Headless::start(EngineConfig::new(Root::of::<RebuildingPickerFixture>())).unwrap();
        app.first_render().unwrap();
        let picked = "/Fixture/Projects";
        app.on_pick_paths(vec![picked.into()]).unwrap();
        app.press("id:rebuilding-picker").unwrap();
        assert_eq!(app.screen().file_requests().len(), 1);
        assert!(app.screen().texts().contains(&picked));
    }

    #[test]
    fn wizard_folder_picker_uses_first_click_from_location_step() {
        use nsh_core::element::Root;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        let mut config = EngineConfig::new(Root::of::<FolderActionsFixture>());
        config.viewport = size(px(1120.0), px(900.0));
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        app.press("id:wizard-continue-btn").unwrap();
        app.press("id:wizard-step-3").unwrap();
        let picked = "/Fixture/FirstChoice";
        app.on_pick_paths(vec![picked.into()]).unwrap();
        app.press("id:wizard-choose-folder-btn").unwrap();
        assert_eq!(app.screen().file_requests().len(), 1);
        assert!(app.screen().texts().contains(&picked));
    }

    #[component]
    fn RecoveryDriveFixture() -> impl IntoElement {
        let demo = std::rc::Rc::new(crate::demo::DemoSource::default());
        demo.dispatch(UiCommand::WizardSetLocalPath(
            "/Volumes/WorkSSD/Projects".to_owned(),
        ));
        demo.dispatch(UiCommand::WizardSetStep(WizardStep::Recovery));
        let ctrl = AppController::new_demo(demo);
        ctrl.navigate(ScreenRoute::AddMapping);
        wizard_view(ctrl)
    }

    #[test]
    fn wizard_recovery_drive_updates_after_change_and_recheck() {
        use nsh_core::element::Root;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        let mut config = EngineConfig::new(Root::of::<RecoveryDriveFixture>());
        config.viewport = size(px(1120.0), px(900.0));
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        let warning = "If that drive fails, its recovery copies are lost too.";
        let success =
            "The local recovery folder is on Internal SSD, a different drive from WorkSSD.";
        let content = |app: &Headless| app.screen().texts().join("\n");

        assert!(content(&app).contains(&format!(
            "The local recovery folder is on WorkSSD. {warning}"
        )));
        let override_path = "/Fixture/Recovery";
        app.on_pick_paths(vec![override_path.into()]).unwrap();
        app.press("id:wizard-change-local-recovery").unwrap();
        assert!(content(&app).contains(override_path));
        assert!(content(&app).contains(success));
        app.press("id:wizard-check-again").unwrap();
        assert!(content(&app).contains(override_path));
        assert!(content(&app).contains(success));
        assert!(!content(&app).contains(warning));

        app.on_pick_paths(vec!["/Volumes/PhotoSSD/Recovery".into()])
            .unwrap();
        app.press("id:wizard-change-local-recovery").unwrap();
        app.press("id:wizard-check-again").unwrap();
        assert!(content(&app).contains("Local recovery folder must be on a connected volume."));
        assert!(!content(&app).contains("The local recovery folder is on"));
    }

    #[component]
    fn SubfolderLayoutFixture() -> impl IntoElement {
        use crate::{
            demo::DemoSource,
            theme::{PAGE_SIDE_PADDING, SIDEBAR_WIDTH},
        };
        use std::rc::Rc;

        let demo = Rc::new(DemoSource::default());
        demo.dispatch(UiCommand::WizardSetLocalPath(
            "/Volumes/WorkSSD/Projects".to_owned(),
        ));
        let suggestions = demo.snapshot().wizard.suggested_folders;
        demo.dispatch(UiCommand::WizardSetReviewScenario(
            ReviewScenario::LocalToCloud,
        ));
        demo.dispatch(UiCommand::WizardSetStep(WizardStep::Subfolders));
        let ctrl = AppController::new_demo(demo);
        let mut filter_snapshot = ctrl.snapshot.get_untracked();
        let mut draft = filter_snapshot.wizard.clone();
        let long_path = format!("/Fixture/{}", "very-long-folder-name/".repeat(60));
        draft.local_path = format!("{long_path}Upload");
        draft.local_recovery_path = format!("{long_path}Recovery");
        draft.cloud_recovery_path = format!("fixture:{long_path}Recovery");
        draft.found_symlinks.push(format!("{long_path}link"));
        draft.suggested_folders.extend(suggestions);
        draft
            .archive_candidates
            .iter_mut()
            .find(|item| item.name == "Proposals")
            .unwrap()
            .file_count = 1;
        draft.toggle_archive("Proposals".into());
        draft
            .custom_patterns
            .push(format!("*{}.cache", "long-".repeat(60)));

        filter_snapshot.wizard.step = WizardStep::Review;
        filter_snapshot.wizard.changing_subfolders = true;
        filter_snapshot.wizard.editing_mapping_id = Some(sync_core::MappingId::new("fixture"));
        filter_snapshot.wizard.filter_review = Some(crate::contract::FilterReview {
            name_renames: Vec::new(),
            added: vec!["cache/**".into()],
            removed: Vec::new(),
            checks: Vec::new(),
            narrowing: true,
            cloud_move_counts: None,
        });

        view()
            .w_full()
            .pl(px(SIDEBAR_WIDTH + PAGE_SIDE_PADDING))
            .pr(px(PAGE_SIDE_PADDING))
            .child(render_step_subfolders(
                ctrl.clone(),
                &draft,
                signal(String::new()),
                signal(None),
                signal(false),
            ))
            .child(render_step_review(
                ctrl.clone(),
                &draft,
                false,
                signal(false),
            ))
            .child(render_filter_change(
                ctrl,
                &filter_snapshot,
                signal(String::new()),
                signal(None),
                signal(false),
            ))
    }

    #[test]
    fn subfolder_cards_keep_content_inside_at_supported_widths() {
        use nsh_core::element::Root;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        for (width, height) in [(860.0, 580.0), (1024.0, 700.0), (1280.0, 760.0)] {
            let mut config = EngineConfig::new(Root::of::<SubfolderLayoutFixture>());
            config.viewport = size(px(width), px(height));
            #[cfg(target_os = "macos")]
            let mut app = Headless::start_with_text_engine(
                config,
                nsh_platform_macos::CoreTextEngine::default,
            )
            .unwrap();
            #[cfg(not(target_os = "macos"))]
            let mut app = Headless::start(config).unwrap();
            app.first_render().unwrap();
            let nodes = app.screen().layout_nodes();
            let node = |id: &str| {
                nodes
                    .iter()
                    .find(|n| n.test_id.as_deref() == Some(id))
                    .unwrap_or_else(|| panic!("missing {id} at {width} × {height}"))
            };
            let side = node("wizard-subfolder-options");
            let tree = node("wizard-subfolder-tree");
            let fits = |card: &nsh_testing::LayoutNode, child: &nsh_testing::LayoutNode| {
                let margin = 0.5;
                let c = card.bounds;
                let b = child.bounds;
                assert!(
                    b.origin.x.0 >= c.origin.x.0 - margin
                        && b.origin.x.0 + b.size.width.0 <= c.origin.x.0 + c.size.width.0 + margin
                        && b.origin.y.0 >= c.origin.y.0 - margin
                        && b.origin.y.0 + b.size.height.0
                            <= c.origin.y.0 + c.size.height.0 + margin,
                    "{width} × {height}: {:?} {:?} spills outside {:?} {:?} ({:?})",
                    child.test_id,
                    b,
                    card.test_id,
                    c,
                    child.text,
                );
            };
            let text_node = |prefix: &str| {
                nodes
                    .iter()
                    .find(|n| {
                        n.text
                            .as_ref()
                            .is_some_and(|text| text.text.text.starts_with(prefix))
                    })
                    .unwrap_or_else(|| panic!("missing {prefix} at {width} × {height}"))
            };
            for prefix in [
                "Suggested exclusions",
                "Leave out Git history, build outputs, and caches",
            ] {
                fits(side, text_node(prefix));
            }
            fits(side, node("wizard-suggestions-checkbox"));
            for pattern in [".git/**", "build/**", "Pods/**", ".venv/**"] {
                fits(side, node(&format!("wizard-suggestion-{pattern}")));
            }
            fits(side, node("wizard-pattern-input"));
            fits(side, node("wizard-add-pattern-btn"));
            for child in &nodes {
                if let Some(id) = child.test_id.as_deref() {
                    if id.starts_with("wizard-suggestion-")
                        || id.starts_with("pattern-row-")
                        || id.starts_with("remove-pattern-")
                    {
                        fits(side, child);
                    }
                    if id.starts_with("wizard-archive-") {
                        fits(tree, child);
                    }
                }
            }
            fits(tree, node("wizard-archive-Field-Data"));
            fits(tree, node("wizard-archive-summary"));
            let details = node("wizard-review-details");
            fits(details, node("wizard-review-not-synced"));
            for id in [
                "wizard-review-reveal-recovery",
                "wizard-review-open-recovery",
            ] {
                let button = node(id);
                fits(details, button);
                let row = nodes.iter().find(|n| n.id == button.parent).unwrap();
                fits(row, button);
                assert!(
                    button.bounds.size.width.0 > 20.0,
                    "{width} × {height}: {id} collapsed"
                );
            }
            for id in ["wizard-subfolder-found", "wizard-subfolder-supported"] {
                fits(node("wizard-subfolder-checks"), node(id));
            }
            fits(
                node("wizard-subfolder-found"),
                text_node("1 symbolic link(s)"),
            );
            assert!(text_node("No other sync app manages ").bounds.size.height.0 > 29.0);
            for (card, checkbox, label) in [
                (
                    "wizard-review-consent",
                    "wizard-no-other-sync-checkbox",
                    "No other sync app manages ",
                ),
                (
                    "filter-change-checks",
                    "filter-change-consent",
                    "I’ve reviewed the changes",
                ),
            ] {
                let checkbox = node(checkbox);
                fits(node(card), checkbox);
                fits(checkbox, text_node(label));
                let indicator = nodes
                    .iter()
                    .find(|n| n.parent == checkbox.id && n.text.is_none())
                    .unwrap_or_else(|| panic!("missing indicator for {label}"));
                fits(checkbox, indicator);
                assert_eq!(indicator.bounds.size.width.0, 16.0);
            }
        }
    }

    #[component]
    fn ArchiveNoteFixture() -> impl IntoElement {
        let ctrl = AppController::new_demo(std::rc::Rc::new(crate::demo::DemoSource::default()));
        let scenario = signal(ReviewScenario::BothPopulated);
        let verified_drive = signal(true);
        let editing = signal(false);
        view()
            .child(
                nsh_base::button()
                    .on_press(move || scenario.set(ReviewScenario::LocalToCloud))
                    .child(text("Empty Drive")),
            )
            .child(
                nsh_base::button()
                    .on_press(move || verified_drive.set(false))
                    .child(text("Local fixture")),
            )
            .child(
                nsh_base::button()
                    .on_press(move || editing.set(true))
                    .child(text("Edit filters")),
            )
            .child(dynamic(move || {
                let mut draft = ctrl.snapshot.get().wizard;
                draft.review_scenario = scenario.get();
                draft.drive_collection = verified_drive.get().then(|| sync_core::CloudCollection {
                    display_path: "Data/Projects".into(),
                    folder_id: "projects".into(),
                    ancestor_ids: vec!["data".into()],
                });
                draft.changing_subfolders = editing.get();
                render_step_subfolders(
                    ctrl.clone(),
                    &draft,
                    signal(String::new()),
                    signal(None),
                    signal(false),
                )
            }))
    }

    #[test]
    fn subfolders_explain_archive_options_for_verified_nonempty_drive() {
        use nsh_core::element::Root;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        let start = || {
            let mut app =
                Headless::start(EngineConfig::new(Root::of::<ArchiveNoteFixture>())).unwrap();
            app.first_render().unwrap();
            app
        };
        let content = |app: &Headless| app.screen().texts().join("\n");
        let note = "Archive options appear only when the Google Drive folder is empty.";
        let app = start();
        assert!(content(&app).contains(note));
        assert!(
            content(&app)
                .contains("After the first sync, you can archive folders from the folder's page.")
        );
        for choice in ["Empty Drive", "Local fixture", "Edit filters"] {
            let mut app = start();
            app.press(&format!("text:{choice}")).unwrap();
            assert!(!content(&app).contains(note));
        }
    }

    #[test]
    fn archive_one_file_uses_singular() {
        assert_eq!(archive_file_summary(1, 25), "1 file · 25 B");
    }

    #[component]
    fn LargeUploadReviewFixture() -> impl IntoElement {
        let ctrl = AppController::new_demo(std::rc::Rc::new(crate::demo::DemoSource::default()));
        let upload = signal(true);
        view()
            .child(
                nsh_base::button()
                    .on_press(move || upload.set(false))
                    .child(text("Switch to download")),
            )
            .child(dynamic(move || {
                let mut draft = ctrl.snapshot.get().wizard;
                draft.review_scenario = if upload.get() {
                    ReviewScenario::LocalToCloud
                } else {
                    ReviewScenario::CloudToLocal
                };
                draft.subfolders.clear();
                draft.local_total_bytes = Some(751_000_000_000);
                draft.cloud_total_bytes = Some(0);
                draft.drive_collection = Some(sync_core::CloudCollection {
                    display_path: "Data/Projects".into(),
                    folder_id: "projects".into(),
                    ancestor_ids: vec!["data".into()],
                });
                render_step_review(ctrl.clone(), &draft, false, signal(false))
            }))
    }

    #[test]
    fn review_shows_daily_upload_limit_for_large_first_uploads_only() {
        use nsh_core::element::Root;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        let mut app =
            Headless::start(EngineConfig::new(Root::of::<LargeUploadReviewFixture>())).unwrap();
        app.first_render().unwrap();
        let warning = "Google Drive limits uploads to about 750 GB per day.";
        let joined = app.screen().texts().join("\n");
        assert!(joined.contains(warning));
        assert!(joined.contains("FolderSync continues automatically"));
        app.press("text:Switch to download").unwrap();
        assert!(!app.screen().texts().join("\n").contains(warning));
    }

    #[test]
    fn archive_small_recent_selection_shows_both_notes() {
        use nsh_core::element::Root;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        let mut app =
            Headless::start(EngineConfig::new(Root::of::<SubfolderLayoutFixture>())).unwrap();
        app.first_render().unwrap();
        let nodes = app.screen().layout_nodes();
        let note = nodes
            .iter()
            .filter_map(|node| node.text.as_ref())
            .find(|text| text.text.text.contains("little time saved"))
            .unwrap();
        assert!(note.text.text.contains("Changed "), "{}", note.text.text);
        assert!(
            note.text.text.contains("edit its files inside the .zip"),
            "{}",
            note.text.text
        );
    }

    #[test]
    fn archive_time_saved_omits_zero_minutes() {
        assert_eq!(archive_time_saved(59), "under 1 min");
        assert_eq!(archive_time_saved(3_600), "about 1 hr");
        assert_eq!(archive_time_saved(7_200), "about 2 hr");
        assert_eq!(archive_time_saved(3_660), "about 1 hr 1 min");
    }
}
