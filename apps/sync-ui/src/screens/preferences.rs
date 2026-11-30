//! Preferences screen with General and Diagnostics tabs (`ui-spec.md` §5.8).
//!
//! Raw engine flags, fingerprints, and redacted options live ONLY in Diagnostics.

use nsh_base::{SelectItem, SelectValue, input, radio, radio_group, select, switch, tab, tabs};
use nsh_core::{
    LineHeight, SubmitBehavior,
    file_dialog::{OpenDialog, SaveDialog},
    prelude::*,
};
use rclone_adapter::request::MAX_BANDWIDTH_LIMIT_MIB_S;

use crate::contract::{FinderExtensionStatus, IconKind, Tone, UiCommand, UiSnapshot};
use crate::screens::AppController;
use crate::theme::{
    BLOCK_GAP, BtnKind, HEADER_BOTTOM_MARGIN, KV_ROW_GAP, Palette, S_CAPTION, S_COMPACT, S_SMALL,
    S_TINY, W_EMPH, W_TITLE, app_button, card, card_title, focus_ring, kv_row, mono_text,
    page_title, section_label, status_pill,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrefsTab {
    General,
    Diagnostics,
}

/// Renders Preferences (General & Diagnostics tabs).
pub fn preferences_view(ctrl: AppController) -> impl IntoElement {
    let active_tab = signal(PrefsTab::General);
    let bw_input = signal(None::<String>);
    let selected_diag_mapping = signal("research".to_owned());
    let copied_opts = signal(false);
    let export_notice = signal(Option::<String>::None);

    dynamic(move || {
        let snap = ctrl.snapshot.get();
        let p = Palette::current();
        let current_tab = active_tab.get();

        let tab_bar = tabs()
            .accessibility_label("Preferences")
            .flex_row()
            .gap(px(4.0))
            .border_b_1()
            .border_color(p.hair)
            .child(
                tab()
                    .test_id("prefs-tab-general")
                    .selected(current_tab == PrefsTab::General)
                    .px(px(12.0))
                    .py(px(7.0))
                    .border_b(px(2.0))
                    .border_b_color(if current_tab == PrefsTab::General {
                        p.primary
                    } else {
                        AdaptiveColor::TRANSPARENT
                    })
                    .cursor_pointer()
                    .focus_visible(focus_ring)
                    .on_press(move || {
                        active_tab.set(PrefsTab::General);
                    })
                    .child(
                        text("General")
                            .font_weight(if current_tab == PrefsTab::General {
                                W_TITLE
                            } else {
                                W_EMPH
                            })
                            .text_color(if current_tab == PrefsTab::General {
                                p.primary
                            } else {
                                p.muted
                            }),
                    ),
            )
            .child(
                tab()
                    .test_id("prefs-tab-diagnostics")
                    .selected(current_tab == PrefsTab::Diagnostics)
                    .px(px(12.0))
                    .py(px(7.0))
                    .border_b(px(2.0))
                    .border_b_color(if current_tab == PrefsTab::Diagnostics {
                        p.primary
                    } else {
                        AdaptiveColor::TRANSPARENT
                    })
                    .cursor_pointer()
                    .focus_visible(focus_ring)
                    .on_press(move || {
                        active_tab.set(PrefsTab::Diagnostics);
                    })
                    .child(
                        text("Diagnostics")
                            .font_weight(if current_tab == PrefsTab::Diagnostics {
                                W_TITLE
                            } else {
                                W_EMPH
                            })
                            .text_color(if current_tab == PrefsTab::Diagnostics {
                                p.primary
                            } else {
                                p.muted
                            }),
                    ),
            );

        let content = match current_tab {
            PrefsTab::General => render_general(ctrl.clone(), &snap, bw_input),
            PrefsTab::Diagnostics => render_diagnostics(
                ctrl.clone(),
                &snap,
                selected_diag_mapping,
                copied_opts,
                export_notice,
            ),
        };

        view()
            .flex_col()
            .w_full()
            .gap(px(BLOCK_GAP))
            .child(
                view()
                    .window_drag(true)
                    .mb(px(HEADER_BOTTOM_MARGIN))
                    .child(page_title("Preferences")),
            )
            .child(tab_bar)
            .child(content)
            .into_element()
    })
}

fn render_general(
    ctrl: AppController,
    snap: &UiSnapshot,
    bw_input: Signal<Option<String>>,
) -> View {
    let p = Palette::current();
    let prefs = &snap.preferences;
    let c_login = ctrl.clone();
    let c_notif = ctrl.clone();
    let c_ext = ctrl.clone();
    let (ext_pill_icon, ext_pill_label, ext_pill_tone) = match &prefs.finder_extension {
        FinderExtensionStatus::Enabled { .. } => (IconKind::Check, "Extension on", Tone::Ok),
        FinderExtensionStatus::Disabled => (IconKind::Dash, "Extension off", Tone::Neutral),
        FinderExtensionStatus::Unavailable => (IconKind::Dash, "Not installed", Tone::Neutral),
    };

    let open_at_login_subtitle = if snap.is_demo_mode {
        "FolderSync starts in the menu bar when you log in (demo toggle — does not change macOS Login Items)."
    } else {
        "FolderSync starts in the menu bar when you log in."
    };

    let general_card = card()
        .gap(px(14.0))
        .child(
            view()
                .flex_col()
                .gap(px(4.0))
                .child(app_switch(
                    prefs.open_at_login,
                    "Open at login",
                    open_at_login_subtitle,
                    move |next| {
                        c_login.send(UiCommand::SetOpenAtLogin(next));
                    },
                ))
                .child(if prefs.open_at_login_pending {
                    text("Waiting for approval in System Settings → Login Items.")
                        .pl(px(44.0))
                        .text_size(px(S_SMALL))
                        .text_color(p.attn)
                        .into_element()
                } else {
                    view().into_element()
                }),
        )
        .child(if snap.is_demo_mode {
            app_switch(
                prefs.notifications_enabled,
                "Notifications",
                "Notify when a mapping needs attention or completes with conflicts (works in a signed app bundle).",
                move |next| c_notif.send(UiCommand::SetNotifications(next)),
            )
            .into_element()
        } else {
            view()
                .flex_col()
                .items_start()
                .gap(px(2.0))
                .child(
                    text("Notifications").font_weight(W_TITLE).text_color(p.fg),
                )
                .child(text(if prefs.notifications_enabled {
                    "On. Open Run details from a sync notification. Change permissions in System Settings → Notifications."
                } else {
                    "Get notified when sync needs attention. Select the notification to open Run details."
                }).text_size(px(S_SMALL)).text_color(p.muted))
                .children((!prefs.notifications_enabled).then(|| app_button(
                    "Enable notifications", BtnKind::Default, true, false, None, None,
                    move || c_notif.send(UiCommand::SetNotifications(true)),
                )))
                .into_element()
        })
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .pt(px(4.0))
                .border_t_1()
                .border_color(p.hair)
                .child(
                    view()
                        .flex_col()
                        .gap(px(3.0))
                        .flex_1()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    text("Finder status")
                                        .font_weight(W_TITLE)
                                        .text_color(p.fg),
                                )
                                .child(status_pill(ext_pill_icon, ext_pill_label, ext_pill_tone)),
                        )
                        .child(
                            text("Badges and menu items on mapped folders. macOS controls whether the extension is on.")
                                .text_size(px(S_SMALL))
                                .text_color(p.muted),
                        ),
                )
                .child(app_button(
                    "Open Extension Settings…",
                    BtnKind::Default,
                    true,
                    false,
                    None,
                    None,
                    move || {
                        c_ext.send(UiCommand::OpenExtensionSettings);
                    },
                )),
        );

    view()
        .flex_col()
        .w_full()
        .gap(px(14.0))
        .child(general_card)
        .child(bandwidth_card(
            ctrl.clone(),
            prefs.bandwidth_limit_mib_s,
            bw_input,
        ))
        .child(recovery_folder_card(
            ctrl,
            prefs.default_recovery_folder.as_deref(),
        ))
}

fn parse_bandwidth_input(input: &str) -> Option<u32> {
    input
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|value| (1..=MAX_BANDWIDTH_LIMIT_MIB_S).contains(value))
}

fn bandwidth_card(
    ctrl: AppController,
    saved: Option<u32>,
    input_draft: Signal<Option<String>>,
) -> View {
    let p = Palette::current();
    let default_value = saved.unwrap_or(20);
    let current_input = move || {
        input_draft
            .get()
            .unwrap_or_else(|| default_value.to_string())
    };
    let current_limit = move || parse_bandwidth_input(&current_input());
    let limited = saved.is_some();
    let c_none = ctrl.clone();
    let apply = move || {
        let input = input_draft
            .get_untracked()
            .unwrap_or_else(|| default_value.to_string());
        if let Some(limit) = parse_bandwidth_input(&input)
            && Some(limit) != saved
        {
            ctrl.send(UiCommand::SetBandwidthLimit(Some(limit)));
        }
    };
    let apply_radio = apply.clone();
    let apply_submit = apply.clone();

    card()
        .child(card_title("Bandwidth"))
        .child(
            text("Caps how fast FolderSync uploads and downloads, so large syncs don't slow down the rest of your internet. Applies to syncs that start after you change it.")
                .text_size(px(S_SMALL))
                .text_color(p.muted),
        )
        .child(
            radio_group()
                .accessibility_label("Bandwidth")
                .flex_col()
                .gap(px(10.0))
                .child(
                    radio()
                        .test_id("prefs-bandwidth-none")
                        .checked(!limited)
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .cursor_pointer()
                        .focus_visible(focus_ring)
                        .on_change(move |checked: &bool| {
                            if *checked {
                                input_draft.set(None);
                                c_none.send(UiCommand::SetBandwidthLimit(None));
                            }
                        })
                        .child(radio_dot(!limited))
                        .child(text("No limit").text_color(p.fg)),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            radio()
                                .test_id("prefs-bandwidth-limited")
                                .checked(limited)
                                .flex_row()
                                .items_center()
                                .gap(px(10.0))
                                .cursor_pointer()
                                .focus_visible(focus_ring)
                                .on_change(move |checked: &bool| {
                                    if *checked {
                                        apply_radio();
                                    }
                                })
                                .child(radio_dot(limited))
                                .child(text("Limit to").text_color(p.fg)),
                        )
                        .child(
                            input()
                                .test_id("prefs-bandwidth-input")
                                .w(px(64.0))
                                .min_h(px(28.0))
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded(px(7.0))
                                .bg(p.bg)
                                .border_1()
                                .border_color(p.border)
                                .focus(focus_ring)
                                .focus_visible(focus_ring)
                                .text_size(px(S_COMPACT))
                                .text_color(p.fg)
                                .label("Mebibytes per second")
                                .submit_behavior(SubmitBehavior::Submit)
                                .value(current_input)
                                .on_change(move |s: &str| input_draft.set(Some(s.to_owned())))
                                .on_submit(move |_: &str| apply_submit()),
                        )
                        .child(text("MiB/s").text_color(p.fg))
                        .child(dynamic(move || {
                            let limit = current_limit();
                            app_button(
                                "Apply", BtnKind::Default, true,
                                limit.is_none() || limit == saved,
                                None, None, apply.clone(),
                            ).test_id("prefs-bandwidth-apply")
                        })),
                ),
        )
        .child(dynamic(move || {
            let message = current_limit().is_none().then(|| {
                text(format!("Enter a whole number from 1 to {MAX_BANDWIDTH_LIMIT_MIB_S} MiB/s."))
                    .text_size(px(S_SMALL))
                    .text_color(p.err)
            });
            view().when_some(message, |view, label| view.child(label))
        }))
}

fn recovery_folder_card(ctrl: AppController, folder: Option<&std::path::Path>) -> View {
    let p = Palette::current();
    let choose = ctrl.clone();
    let folder_label = folder
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "Beside each synced folder".to_owned());
    card()
        .child(card_title("Default recovery folder"))
        .child(
            text("New mappings keep recovery copies in a subfolder named after the mapping. You can still choose a different folder for each mapping.")
                .text_size(px(S_SMALL))
                .text_color(p.muted),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(mono_text(folder_label, S_SMALL, p.fg).flex_1().min_w(px(0.0)))
                .child(app_button(
                    "Choose…", BtnKind::Default, true, false, None, None,
                    move || {
                        let receiver = choose.clone();
                        choose.pick_path(
                            OpenDialog::folders()
                                .title("Choose default recovery folder")
                                .button_label("Choose"),
                            move |path| receiver.send(UiCommand::SetDefaultRecoveryFolder(Some(path))),
                        );
                    },
                ).test_id("prefs-recovery-choose"))
                .child(app_button(
                    "Clear", BtnKind::Default, true, folder.is_none(), None, None,
                    move || ctrl.send(UiCommand::SetDefaultRecoveryFolder(None)),
                ).test_id("prefs-recovery-clear")),
        )
}

fn render_diagnostics(
    ctrl: AppController,
    snap: &UiSnapshot,
    selected_diag_mapping: Signal<String>,
    copied_opts: Signal<bool>,
    export_notice: Signal<Option<String>>,
) -> View {
    let p = Palette::current();
    let prefs = &snap.preferences;

    let ext_version_line = match &prefs.finder_extension {
        FinderExtensionStatus::Enabled { last_status_label } => {
            format!("0.1.0 · enabled · last status {last_status_label}")
        }
        FinderExtensionStatus::Disabled => "0.1.0 · disabled".to_owned(),
        FinderExtensionStatus::Unavailable => "Not installed".to_owned(),
    };

    let versions_card = card().flex_1().child(card_title("Versions")).child(
        view()
            .flex_col()
            .gap(px(KV_ROW_GAP))
            .child(diag_kv("FolderSync", &prefs.app_version))
            .child(diag_kv(
                "Sync engine",
                &format!("{}\n{}", prefs.engine_version, prefs.engine_checksum),
            ))
            .child(diag_kv("Interface", &prefs.nsh_version))
            .child(diag_kv("Finder extension", &ext_version_line))
            .child(diag_kv("System", &prefs.system_summary)),
    );

    let c_exp = ctrl.clone();
    let is_demo = snap.is_demo_mode;
    let export_desc = if is_demo {
        "Prepares versions, configuration without secrets, selected run logs and error details with no file contents or sign-in data. Demo mode simulates export without writing a file."
    } else {
        "Writes versions, configuration without secrets, recent run summaries and error details with no file contents or sign-in data."
    };
    let mut export_card = card()
        .flex_1()
        .child(card_title("Export diagnostics"))
        .child(
            text(export_desc)
                .text_size(px(S_COMPACT))
                .text_color(p.fg),
        )
        .child(
            view().flex_row().pt(px(4.0)).child(app_button(
                "Export diagnostics…",
                BtnKind::Default,
                false,
                false,
                None,
                None,
                move || {
                    let c = c_exp.clone();
                    let answer = pick_save_path(
                        SaveDialog::new()
                            .title(if is_demo {
                                "Export FolderSync diagnostics (simulated)"
                            } else {
                                "Export FolderSync diagnostics"
                            })
                            .file_name("foldersync-diagnostics.txt"),
                    );
                    spawn(async move {
                        if let Ok(Some(path)) = answer.await {
                            let path_str = path.to_string_lossy().into_owned();
                            let msg = if is_demo {
                                format!(
                                    "Simulated diagnostics export to {path_str} (demo mode — no file written)."
                                )
                            } else {
                                format!("Exporting diagnostics to {path_str}…")
                            };
                            export_notice.set(Some(msg));
                            c.send(UiCommand::ExportDiagnostics(path_str));
                        }
                    });
                },
            )),
        );
    if let Some(notice) = export_notice.get() {
        export_card = export_card.child(text(notice).text_size(px(S_SMALL)).text_color(p.muted));
    }

    let real_mappings: Vec<_> = snap
        .mappings
        .iter()
        .filter(|m| !m.is_variant_showcase)
        .collect();
    let sel_id = selected_diag_mapping.get();
    let current_m = real_mappings
        .iter()
        .find(|m| m.id.as_str() == sel_id)
        .or_else(|| real_mappings.first())
        .copied();

    let mut mapping_card = card().child(card_title("Mapping configuration"));

    if let Some(m) = current_m {
        let items: Vec<SelectItem> = real_mappings
            .iter()
            .map(|item| SelectItem::new(item.id.as_str().to_owned(), item.display_name.clone()))
            .collect();
        let trigger_label = m.display_name.clone();
        let opts_text = m.engine_options.join("\n");
        let opts_copy = opts_text.clone();
        let is_copied = copied_opts.get();

        mapping_card = mapping_card
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(text("Mapping").text_size(px(S_COMPACT)).text_color(p.muted))
                    .child(
                        select()
                            .accessibility_label("Diagnostic mapping")
                            .items(items)
                            .value(SelectValue::from(m.id.as_str().to_owned()))
                            .trigger(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .min_w(px(160.0))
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
                                    .child(
                                        text(trigger_label)
                                            .text_size(px(S_COMPACT))
                                            .text_color(p.fg),
                                    )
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
                                if let Some(val) = val {
                                    selected_diag_mapping.set(val.to_string());
                                    copied_opts.set(false);
                                }
                            }),
                    ),
            )
            .child(
                view()
                    .flex_col()
                    .gap(px(KV_ROW_GAP))
                    .child(diag_kv("Generation", &m.generation.to_string()))
                    .child(diag_kv("Fingerprint", &m.fingerprint))
                    .child(diag_kv("Local volume ID", &m.volume_id.stable_id))
                    .child(diag_kv("Cloud folder ID", &m.cloud_folder_id)),
            )
            .child(
                view()
                    .pt(px(6.0))
                    .child(section_label("Engine options (this generation)")),
            )
            .child(
                view()
                    .test_id("diagnostics-engine-options")
                    .selectable(true)
                    .bg(p.sunk)
                    .border_1()
                    .border_color(p.hair)
                    .rounded(px(8.0))
                    .px(px(11.0))
                    .py(px(9.0))
                    .child(mono_text(opts_text, S_TINY, p.fg)),
            )
            .child(view().flex_row().pt(px(4.0)).child(app_button(
                if is_copied { "Copied" } else { "Copy" },
                BtnKind::Default,
                true,
                false,
                None,
                None,
                move || {
                    set_clipboard(opts_copy.clone());
                    copied_opts.set(true);
                },
            )));
    } else {
        mapping_card = mapping_card.child(
            text("No mappings configured yet.")
                .text_size(px(S_COMPACT))
                .text_color(p.muted),
        );
    }

    view()
        .flex_col()
        .w_full()
        .gap(px(14.0))
        .child(
            view()
                .flex_row()
                .items_stretch()
                .gap(px(14.0))
                .w_full()
                .child(versions_card)
                .child(export_card),
        )
        .child(mapping_card)
}

fn app_switch(
    checked: bool,
    title: &str,
    subtitle: &str,
    on_change: impl Fn(bool) + 'static,
) -> nsh_base::SwitchElement {
    let p = Palette::current();
    switch()
        .checked(checked)
        .flex_row()
        .items_start()
        .gap(px(12.0))
        .cursor_pointer()
        .focus_visible(focus_ring)
        .track_style(move |s| {
            s.w(px(34.0))
                .h(px(20.0))
                .rounded_full()
                .p(px(2.0))
                .flex_row()
                .items_center()
                .justify_start()
                .bg(if checked { p.primary } else { p.border })
        })
        .thumb_style(move |s| {
            s.w(px(16.0))
                .h(px(16.0))
                .rounded_full()
                .bg(AdaptiveColor::rgb(0xffffff, 0xffffff))
                .ml(px(if checked { 14.0 } else { 0.0 }))
        })
        .on_change(move |next: &bool| {
            on_change(*next);
        })
        .child(
            view()
                .flex_col()
                .gap(px(2.0))
                .flex_1()
                .child(text(title.to_owned()).font_weight(W_TITLE).text_color(p.fg))
                .child(
                    text(subtitle.to_owned())
                        .text_size(px(S_SMALL))
                        .text_color(p.muted),
                ),
        )
}

fn radio_dot(checked: bool) -> View {
    let p = Palette::current();
    view()
        .w(px(16.0))
        .h(px(16.0))
        .rounded_full()
        .border_1()
        .border_color(if checked { p.primary } else { p.border })
        .bg(p.bg)
        .items_center()
        .justify_center()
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

fn diag_kv(label: &str, value: &str) -> View {
    kv_row(
        label.to_owned(),
        mono_text(value.to_owned(), S_CAPTION, Palette::current().fg),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[component]
    fn RealPreferencesFixture() -> impl IntoElement {
        let ctrl = AppController::new_demo(Rc::new(crate::demo::DemoSource::default()));
        let mut snapshot = ctrl.snapshot.get_untracked();
        snapshot.is_demo_mode = false;
        snapshot.preferences.default_recovery_folder = Some("/Fixture/Backup".into());
        ctrl.snapshot.set(snapshot);
        preferences_view(ctrl)
    }

    #[test]
    fn device_preferences_render_for_real_mode() {
        use nsh_core::element::Root;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        let mut app =
            Headless::start(EngineConfig::new(Root::of::<RealPreferencesFixture>())).unwrap();
        app.first_render().unwrap();
        let screen = app.screen();
        let labels = screen.texts();
        assert!(labels.contains(&"Bandwidth"), "{labels:?}");
        assert!(labels.contains(&"No limit"), "{labels:?}");
        assert!(labels.contains(&"MiB/s"), "{labels:?}");
        assert!(labels.contains(&"Default recovery folder"), "{labels:?}");
        assert!(labels.contains(&"/Fixture/Backup"), "{labels:?}");
        assert!(labels.contains(&"Choose…"), "{labels:?}");
        assert!(labels.contains(&"Clear"), "{labels:?}");
    }
}
