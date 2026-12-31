//! Stop-cause marker and the implicit-start confirmation for plain Stopped rows.

use super::*;

fn stopped_session_env(
    cause: Option<crate::session::StopCause>,
    structured: bool,
) -> (TestEnv, String) {
    let mut env = create_test_env_empty();
    let mut inst = Instance::new("session-one", "/tmp/one");
    inst.source_profile = "test".to_string();
    inst.status = Status::Stopped;
    inst.stop_cause = cause;
    if structured {
        inst.view = crate::session::View::Structured;
    }
    let id = inst.id.clone();
    env.view.add_instance(inst);
    env.view.flat_items = env.view.build_flat_items();
    env.view.cursor = 0;
    env.view.update_selected();
    env.view.view_mode = ViewMode::Terminal;
    (env, id)
}

#[test]
#[serial]
fn stop_cause_marker_is_a_quiet_logo_distinct_from_snooze() {
    let (mut env, id) = stopped_session_env(Some(crate::session::StopCause::User), false);
    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(screen.contains("\u{25aa} session-one"), "{screen}");
    assert!(!screen.contains("\u{25d4} session-one"), "{screen}");

    // Snooze swaps to its own logo and suppresses the stop-cause marker.
    env.view.mutate_instance(&id, |inst| {
        inst.snoozed_until = Some(crate::time::Timestamp::now() + crate::time::Duration::hours(1));
    });
    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(!screen.contains("\u{25aa} session-one"), "{screen}");
    assert!(screen.contains("\u{25d4} session-one"), "{screen}");

    // Older rows without a cause and structured rows carry no marker.
    let (mut env, _id) = stopped_session_env(None, false);
    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(!screen.contains("\u{25aa} session-one"), "{screen}");
    assert!(screen.contains("\u{2812} session-one"), "{screen}");
    let (mut env, _id) = stopped_session_env(Some(crate::session::StopCause::User), true);
    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(!screen.contains("\u{25aa} session-one"), "{screen}");
}

#[test]
#[serial]
fn idle_timeout_stopped_row_keeps_activity_age_from_last_idle() {
    let (mut env, id) = stopped_session_env(Some(crate::session::StopCause::IdleTimeout), false);
    let anchor = crate::time::Timestamp::now()
        - crate::time::Duration::hours(2)
        - crate::time::Duration::seconds(5);
    env.view.mutate_instance(&id, |inst| {
        inst.last_idle_at = Some(anchor);
        inst.idle_entered_at = None;
    });
    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(screen.contains("2h"), "{screen}");

    // Manual stops and cause-less stops keep the activity column blank.
    for cause in [Some(crate::session::StopCause::User), None] {
        env.view
            .mutate_instance(&id, |inst| inst.stop_cause = cause);
        let screen = render_home_to_string(&mut env.view, 120, 40);
        assert!(!screen.contains("2h"), "{cause:?}: {screen}");
    }
}

#[test]
#[serial]
fn prefix_icons_stay_plain_on_dim_rows() {
    use crate::tui::styles::load_theme;
    use ratatui::style::{Modifier, Style};

    fn find_span<'a>(
        line: &'a ratatui::text::Line<'static>,
        text: &str,
    ) -> &'a ratatui::text::Span<'static> {
        line.spans
            .iter()
            .find(|s| s.content.as_ref() == text)
            .unwrap_or_else(|| panic!("missing {text:?} span in {line:?}"))
    }

    let theme = load_theme("empire");
    let quiet_icon = Style::default().fg(theme.dimmed);
    let dim_italic = quiet_icon
        .add_modifier(Modifier::ITALIC)
        .add_modifier(Modifier::DIM);

    let line_for = |view: &HomeView, id: &str| {
        let item = view
            .flat_items
            .iter()
            .find(|it| matches!(it, Item::Session { id: row, .. } if row.as_str() == id))
            .unwrap()
            .clone();
        view.render_item_line(&item, false, false, &theme, 200, view.pin_gutter())
    };

    // Stop-cause: the ▪ logo keeps the muted ⠒ color, the title stays dim italic.
    let (mut env, id) = stopped_session_env(Some(crate::session::StopCause::User), false);
    let line = line_for(&env.view, &id);
    assert_eq!(find_span(&line, "▪ ").style, quiet_icon);
    assert_eq!(find_span(&line, "session-one").style, dim_italic);

    // Snoozed uses the ◔ logo with the same split treatment.
    env.view.mutate_instance(&id, |inst| inst.snooze(30));
    let line = line_for(&env.view, &id);
    assert_eq!(find_span(&line, "◔ ").style, quiet_icon);
    assert_eq!(find_span(&line, "session-one").style, dim_italic);

    // Ignored: the status logo and `i ` prefix stay upright, the title dims.
    let (mut env, id) = stopped_session_env(None, false);
    env.view.mutate_instance(&id, |inst| inst.ignore());
    let line = line_for(&env.view, &id);
    assert_eq!(find_span(&line, "⠒ ").style, quiet_icon);
    assert_eq!(find_span(&line, "i ").style, quiet_icon);
    assert_eq!(find_span(&line, "session-one").style, dim_italic);

    // Archived: the glyph keeps the muted stop color while the title stays muted.
    let (mut env, id) = stopped_session_env(None, false);
    env.view.mutate_instance(&id, |inst| inst.archive());
    let line = line_for(&env.view, &id);
    assert_eq!(find_span(&line, "⠒ ").style, quiet_icon);
    assert_eq!(
        find_span(&line, "session-one").style,
        Style::default().fg(theme.dimmed)
    );
}

#[test]
#[serial]
fn implicit_start_of_stopped_session_confirms_before_reviving() {
    let (mut env, id) = stopped_session_env(Some(crate::session::StopCause::User), false);

    // Enter opens the neutral confirm and returns no action yet.
    assert_eq!(env.view.handle_key(key(KeyCode::Enter), None), None);
    assert_eq!(
        env.view.confirm_dialog.as_ref().map(|d| d.action()),
        Some("confirm_start_session")
    );
    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(screen.contains("Stopped manually"), "{screen}");
    assert!(screen.contains("Start Session"), "{screen}");

    // Enter on the default Cancel dismisses without starting.
    assert_eq!(env.view.handle_key(key(KeyCode::Enter), None), None);
    assert!(env.view.confirm_dialog.is_none());
    assert!(env.view.pending_start_session_confirm.is_none());

    // Tab goes through the same gate.
    assert_eq!(env.view.handle_key(key(KeyCode::Tab), None), None);
    assert_eq!(
        env.view.confirm_dialog.as_ref().map(|d| d.action()),
        Some("confirm_start_session")
    );
    let tab_action = env.view.handle_key(key(KeyCode::Char('y')), None);
    assert!(
        matches!(tab_action, Some(Action::AttachTerminal(ref sid, _)) if *sid == id),
        "{tab_action:?}"
    );
    assert!(env.view.confirm_dialog.is_none());

    // Confirming runs the original Enter live-send action.
    assert_eq!(env.view.handle_key(key(KeyCode::Enter), None), None);
    assert_eq!(
        env.view.handle_key(key(KeyCode::Char('y')), None),
        Some(Action::EnterLiveSend(id))
    );
    assert!(env.view.pending_start_session_confirm.is_none());
}

#[test]
#[serial]
fn implicit_start_gate_respects_cause_setting_and_row_kind() {
    // Idle timeout reads as such in the dialog.
    let (mut env, id) = stopped_session_env(Some(crate::session::StopCause::IdleTimeout), false);
    assert_eq!(env.view.handle_key(key(KeyCode::Enter), None), None);
    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(screen.contains("Stopped after idle timeout"), "{screen}");
    assert_eq!(
        env.view.dispatch_confirm_submit("confirm_start_session"),
        Some(Action::EnterLiveSend(id.clone()))
    );

    // Setting off passes straight through.
    let (mut env, id) = stopped_session_env(Some(crate::session::StopCause::User), false);
    env.view.confirm_start_stopped_sessions = false;
    assert_eq!(
        env.view.handle_key(key(KeyCode::Enter), None),
        Some(Action::EnterLiveSend(id))
    );
    assert!(env.view.confirm_dialog.is_none());

    // Old rows without a recorded cause are never gated.
    let (mut env, id) = stopped_session_env(None, false);
    assert_eq!(
        env.view.handle_key(key(KeyCode::Enter), None),
        Some(Action::EnterLiveSend(id))
    );
    assert!(env.view.confirm_dialog.is_none());

    // Structured rows keep their existing behavior and are never gated.
    let (mut env, id) = stopped_session_env(Some(crate::session::StopCause::User), true);
    assert_eq!(
        env.view.handle_key(key(KeyCode::Enter), None),
        Some(Action::EnterLiveSend(id))
    );
    assert!(env.view.confirm_dialog.is_none());
}

#[test]
#[serial]
fn preview_info_shows_last_stop_and_keeps_height_in_sync() {
    use crate::session::PanePresence;
    use crate::tui::components::preview::{
        agent_info_height, agent_info_lines, terminal_info_height, terminal_info_lines,
    };
    use crate::tui::styles::load_theme;
    use std::time::Duration;

    let theme = load_theme("empire");
    let mut inst = Instance::new("demo", "/tmp/demo");
    inst.status = Status::Stopped;
    inst.stop_cause = Some(crate::session::StopCause::IdleTimeout);
    let lines = agent_info_lines(&inst, &theme, Duration::from_secs(60));
    assert_eq!(lines.len(), agent_info_height(&inst) as usize);
    let text: Vec<String> = lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect();
    assert!(
        text.iter()
            .any(|line| line.contains("Last stop: Stopped after idle timeout")),
        "{text:?}"
    );
    let terminal = terminal_info_lines(&inst, PanePresence::Absent, &theme);
    assert_eq!(terminal.len(), terminal_info_height(&inst) as usize);
    let text: Vec<String> = terminal
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect();
    assert!(
        text.iter()
            .any(|line| line.contains("Last stop: Stopped after idle timeout")),
        "{text:?}"
    );

    // Structured dormant rows show the line too, and leaving Stopped without
    // dormant drops it.
    inst.view = crate::session::View::Structured;
    inst.status = Status::Idle;
    inst.mark_idle_dormant();
    let lines = agent_info_lines(&inst, &theme, Duration::from_secs(60));
    assert_eq!(lines.len(), agent_info_height(&inst) as usize);
    assert!(lines.len() > 4);
    inst.idle_dormant_since = None;
    let lines = agent_info_lines(&inst, &theme, Duration::from_secs(60));
    assert_eq!(lines.len(), agent_info_height(&inst) as usize);
    assert_eq!(lines.len(), 4);
}
