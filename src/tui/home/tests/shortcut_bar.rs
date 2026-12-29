use super::*;
use crate::session::config::{update_app_state, update_config, AppStateConfig};
use crate::tips::SHORTCUT_BAR_TIP_ID;
use crate::tui::home::live_send::{parse_chord, parse_chord_list, LiveSendState, LiveSendTarget};

fn live_state() -> LiveSendState {
    LiveSendState {
        session_id: Some("unused".into()),
        title: "session".into(),
        tmux_name: "unused".into(),
        target: LiveSendTarget::Agent,
        exit_chords: parse_chord_list("C-q"),
        leader: parse_chord("C-Space"),
    }
}

#[test]
#[serial]
fn hidden_bar_preserves_temporary_feedback_and_keyboard_actions() {
    let mut env = create_test_env_with_sessions(2);
    env.view.show_shortcut_bar = false;
    env.view.flash_status("Copied selection");
    let screen = render_home_to_string(&mut env.view, 120, 24);
    assert!(screen.contains("Copied selection"));
    assert_eq!(env.view.preview_outer_area.bottom(), 23);
    env.view.status_flash.as_mut().unwrap().until = Some(std::time::Instant::now());
    assert!(env.view.expire_status_flash());
    render_home_to_string(&mut env.view, 120, 24);
    assert_eq!(env.view.preview_outer_area.bottom(), 24);

    env.view.handle_key(key(KeyCode::Char('?')), None);
    assert!(env.view.show_help);
    env.view.handle_key(key(KeyCode::Esc), None);
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    assert!(env.view.command_palette.is_some());
    env.view.handle_key(key(KeyCode::Esc), None);
    env.view.open_tips_dialog();
    assert!(env.view.tips_dialog.is_some());
    env.view.handle_key(key(KeyCode::Esc), None);

    env.view.live_send = Some(live_state());
    env.view.live_send_pending_leader = true;
    let screen = render_home_to_string(&mut env.view, 120, 24);
    assert!(screen.contains("k palette"));
    env.view.live_send_pending_leader = false;
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
        None,
    );
    assert!(env.view.live_send.is_none());
}

#[test]
#[serial]
fn shortcut_bar_setting_reloads_and_is_global_across_profiles() {
    let mut env = create_test_env_empty();
    assert!(env.view.show_shortcut_bar);
    let profile_dir = crate::session::get_app_dir().unwrap().join("profiles/test");
    std::fs::write(
        profile_dir.join("config.toml"),
        "[session]\nshow_shortcut_bar = true\n",
    )
    .unwrap();
    update_config(|config| config.session.show_shortcut_bar = false).unwrap();
    env.view.try_refresh_from_config_watcher().unwrap();
    assert!(!env.view.show_shortcut_bar);
    assert!(!test_view(Some("test")).show_shortcut_bar);
    seed_profile("other", &[]);
    assert!(!test_view(Some("other")).show_shortcut_bar);
    update_config(|config| config.session.show_shortcut_bar = true).unwrap();
    env.view.try_refresh_from_config_watcher().unwrap();
    assert!(env.view.show_shortcut_bar);
}

#[test]
#[serial]
fn shortcut_bar_tip_waits_for_idle_and_persists_seen_state() {
    let mut env = create_test_env_empty();
    update_app_state(|state| state.sessions_created = 30).unwrap();
    env.view.refresh_shortcut_bar_tip();
    assert!(!env.view.try_present_shortcut_bar_tip());
    crate::tips::record_session_creations(1);
    env.view.reload();
    assert_eq!(
        env.view.pending_tip_pop.map(|tip| tip.id),
        Some(SHORTCUT_BAR_TIP_ID)
    );
    for picker_key in ['g', 'o'] {
        env.view.handle_key(key(KeyCode::Char(picker_key)), None);
        assert!(env.view.group_picker_dialog.is_some() || env.view.sort_picker_dialog.is_some());
        assert!(!env.view.try_present_shortcut_bar_tip());
        env.view.handle_key(key(KeyCode::Esc), None);
        assert!(env.view.group_picker_dialog.is_none());
        assert!(env.view.sort_picker_dialog.is_none());
    }
    env.view.show_help = true;
    assert!(!env.view.try_present_shortcut_bar_tip());
    env.view.show_help = false;
    env.view.search_active = true;
    assert!(!env.view.try_present_shortcut_bar_tip());
    env.view.search_active = false;
    env.view.live_send = Some(live_state());
    assert!(!env.view.try_present_shortcut_bar_tip());
    env.view.live_send = None;
    let mut structured =
        crate::tui::structured_view::embedded::EmbeddedView::offline_for_test("test");
    structured.activate();
    env.view.structured_preview = Some(structured);
    assert!(!env.view.try_present_shortcut_bar_tip());
    env.view.structured_preview.as_mut().unwrap().deactivate();

    // A queued tip must not swallow the key that opens another action.
    env.view.handle_key(key(KeyCode::Char('?')), None);
    assert!(env.view.show_help);
    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(env.view.try_present_shortcut_bar_tip());
    let screen = render_home_to_string(&mut env.view, 120, 28);
    assert!(screen.contains("More room for your sessions"));
    assert!(env.view.show_shortcut_bar);
    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(AppStateConfig::load()
        .unwrap()
        .tips_seen
        .iter()
        .any(|id| id == SHORTCUT_BAR_TIP_ID));
    env.view.reload();
    assert!(!env.view.try_present_shortcut_bar_tip());
    let mut restarted = test_view(Some("test"));
    assert!(!restarted.try_present_shortcut_bar_tip());
}

#[test]
#[serial]
fn status_flash_level_durations_hot_refresh_and_arm_per_level() {
    use crate::tui::home::overlays::FlashLevel;
    use std::time::{Duration, Instant};

    let mut env = create_test_env_empty();
    assert_eq!(env.view.status_flash_durations.info, Duration::from_secs(5));
    assert_eq!(
        env.view.status_flash_durations.success,
        Duration::from_secs(5)
    );
    assert_eq!(
        env.view.status_flash_durations.warning,
        Duration::from_secs(8)
    );
    assert_eq!(
        env.view.status_flash_durations.error,
        Duration::from_secs(10)
    );

    update_config(|config| {
        config.session.status_flash_info_secs = 4;
        config.session.status_flash_success_secs = 6;
        config.session.status_flash_warning_secs = 12;
        config.session.status_flash_error_secs = 20;
    })
    .unwrap();
    env.view.try_refresh_from_config_watcher().unwrap();
    assert_eq!(env.view.status_flash_durations.info, Duration::from_secs(4));
    assert_eq!(
        env.view.status_flash_durations.success,
        Duration::from_secs(6)
    );
    assert_eq!(
        env.view.status_flash_durations.warning,
        Duration::from_secs(12)
    );
    assert_eq!(
        env.view.status_flash_durations.error,
        Duration::from_secs(20)
    );

    for (level, expected_secs) in [
        (FlashLevel::Info, 4u64),
        (FlashLevel::Success, 6),
        (FlashLevel::Warning, 12),
        (FlashLevel::Error, 20),
    ] {
        env.view.flash_status_with_level(level, "Notice");
        assert!(env.view.next_status_flash_deadline().is_none());
        let before = Instant::now();
        env.view.arm_status_flash();
        let deadline = env
            .view
            .next_status_flash_deadline()
            .expect("deadline armed after arm_status_flash");
        let remaining = deadline.saturating_duration_since(before);
        assert!(
            remaining >= Duration::from_secs(expected_secs - 1)
                && remaining <= Duration::from_secs(expected_secs + 1),
            "expected ~{expected_secs}s deadline for {level:?}, got {remaining:?}"
        );
        assert!(!env.view.expire_status_flash());
    }

    env.view.status_flash.as_mut().unwrap().until = Some(Instant::now() - Duration::from_millis(1));
    assert!(env.view.expire_status_flash());
    assert!(env.view.next_status_flash_deadline().is_none());
    assert!(env.view.status_flash_text().is_none());
}

#[test]
#[serial]
fn notify_graded_routes_short_to_flash_and_long_to_modal() {
    let mut env = create_test_env_empty();

    env.view.notify_graded(
        crate::tui::home::overlays::FlashLevel::Warning,
        "Short notice",
        "One short line\nSecond short line",
    );
    assert!(env.view.info_dialog.is_none());
    assert!(!env.view.has_non_live_send_overlay());
    assert!(!env.view.wants_text_selection());
    assert_eq!(
        env.view.status_flash_text(),
        Some("Short notice: One short line Second short line")
    );
    assert_eq!(
        env.view.status_flash.as_ref().map(|f| f.level),
        Some(crate::tui::home::overlays::FlashLevel::Warning)
    );

    env.view.notify_graded(
        crate::tui::home::overlays::FlashLevel::Error,
        "Three lines",
        "line 1\nline 2\nline 3",
    );
    assert_eq!(
        env.view.info_dialog.as_ref().map(|d| d.title()),
        Some("Three lines")
    );

    env.view.info_dialog = None;
    let long = "x".repeat(121);
    env.view
        .notify_graded(crate::tui::home::overlays::FlashLevel::Error, "Long", &long);
    assert_eq!(
        env.view.info_dialog.as_ref().map(|d| d.title()),
        Some("Long")
    );

    // Wide CJK characters whose char count is under 120 but display width exceeds 120 escalate.
    env.view.info_dialog = None;
    let cjk = "中".repeat(65); // 65 chars, 130 display cols
    env.view
        .notify_graded(crate::tui::home::overlays::FlashLevel::Warning, "CJK", &cjk);
    assert_eq!(
        env.view.info_dialog.as_ref().map(|d| d.title()),
        Some("CJK")
    );

    // Narrow rendered status bar escalates a 60-col notice instead of silently truncating it.
    env.view.info_dialog = None;
    env.view.status_flash = None;
    env.view.last_status_bar_width = 40;
    let medium = "m".repeat(55);
    env.view.notify_graded(
        crate::tui::home::overlays::FlashLevel::Info,
        "Narrow",
        &medium,
    );
    assert_eq!(
        env.view.info_dialog.as_ref().map(|d| d.title()),
        Some("Narrow")
    );
    assert!(env.view.status_flash_text().is_none());

    // Higher-severity active flash protection.
    use crate::tui::home::overlays::FlashLevel;
    env.view.info_dialog = None;
    env.view
        .flash_status_with_level(FlashLevel::Warning, "warn");
    assert!(env.view.has_active_flash_above(FlashLevel::Info));
    assert!(!env.view.has_active_flash_above(FlashLevel::Warning));
    env.view.flash_status_with_level(FlashLevel::Info, "info");
    assert!(!env.view.has_active_flash_above(FlashLevel::Info));
    env.view.flash_status_with_level(FlashLevel::Error, "err");
    env.view.status_flash.as_mut().unwrap().until =
        Some(std::time::Instant::now() - std::time::Duration::from_millis(1));
    assert!(!env.view.has_active_flash_above(FlashLevel::Info));
}

#[test]
#[serial]
fn session_changed_stays_modal_and_runtime_outcome_waits_for_overlay() {
    let mut env = create_test_env_with_sessions(1);
    let session_id = env.view.selected_session.clone().unwrap();
    env.view.unified_delete_dialog = Some(
        env.view
            .new_session_delete_dialog(
                env.view.get_instance(&session_id).unwrap(),
                crate::tui::dialogs::DeleteDialogConfig {
                    worktree_branch: None,
                    has_sandbox: false,
                    config_path: None,
                    is_scratch: false,
                },
            )
            .unwrap(),
    );
    env.view.selected_session = None;
    assert!(env.view.reconcile_delete_confirmation());
    assert_eq!(
        env.view.info_dialog.as_ref().map(|d| d.title()),
        Some("Session Changed")
    );
    assert!(env.view.status_flash_text().is_none());

    // While a non-live-send overlay is open, short runtime outcomes wait without stomping flash.
    env.view
        .runtime_outcome_messages
        .push("Renamed session warning".to_string());
    assert!(!env.view.apply_runtime_outcomes(true));
    assert_eq!(env.view.runtime_outcome_messages.len(), 1);
    assert!(env.view.status_flash_text().is_none());

    // Closing the dialog allows the short runtime outcome to route to status_flash.
    env.view.info_dialog = None;
    assert!(env.view.apply_runtime_outcomes(true));
    assert!(env.view.info_dialog.is_none());
    assert_eq!(
        env.view.status_flash_text(),
        Some("Runtime change: Renamed session warning")
    );
}
