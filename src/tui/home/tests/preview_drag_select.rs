//! Click-and-drag on the preview starts an in-app text selection whenever the pane is on
//! screen, in or out of live mode. The selection is anchored to a distance from the newest
//! line, so it survives a scroll even as the captured window grows and can span more than
//! one page; the renderer re-derives the highlight each frame and release copies the full
//! range through OSC 52. The TUI captures mouse events for wheel scroll, which keeps
//! terminal-native drag-select from reaching the preview.

use super::*;
use crate::session::config::SidebarPosition;
use crate::tui::components::preview::{agent_info_height, terminal_info_height};
use crate::tui::components::text::line_columns;
use crate::tui::home::{
    live_send::LiveSendState, InfoSelection, PreviewInfoText, PreviewSelection, PreviewTextView,
};
use ratatui::layout::Rect;
use ratatui::text::{Line, Text};

/// Absolute parsed-line index to the `from_bottom` distance the selection stores, for a
/// pane of `total` lines. Tests express positions in absolute lines and convert here.
fn fb(total: usize, abs: usize) -> usize {
    total - 1 - abs
}

/// Stage the output-pane text-view snapshot the render path would set, plus the backing
/// parsed cache, so the drag handlers can map screen cells to content lines. The scroll
/// offset is derived so it agrees with `first_line`, which the auto-scroll path projects
/// from the live offset.
fn stage_text(env: &mut TestEnv, pane: Rect, first_line: usize, lines: &[&str]) {
    let text: Text<'static> = lines.iter().map(|l| Line::from(l.to_string())).collect();
    let total_lines = text.lines.len();
    env.view.preview_cache.parsed_text = Some(text);
    env.view.preview_cache.captured_lines = total_lines;
    // `scroll_preview_offset` clamps the auto-scroll max against `preview_visible_rows`,
    // the rendered output-body height, so pin it to the pane height and the max offset
    // matches what `first_line` implies.
    env.view.preview_visible_rows = pane.height as usize;
    env.view.preview_cache.dimensions = (pane.width, pane.height + 1);
    env.view.preview_area = pane;
    env.view.preview_scroll_offset = total_lines
        .saturating_sub(pane.height as usize)
        .saturating_sub(first_line) as u16;
    env.view.preview_text_view = PreviewTextView {
        pane,
        first_line,
        total_lines,
    };
}

/// Stage a pane with `total_lines` of filler so coord-only tests don't
/// have to spell out line contents.
fn stage_pane(env: &mut TestEnv, pane: Rect, first_line: usize, total_lines: usize) {
    let filler: Vec<String> = (0..total_lines).map(|i| format!("line{i:04}")).collect();
    let refs: Vec<&str> = filler.iter().map(|s| s.as_str()).collect();
    stage_text(env, pane, first_line, &refs);
}

fn stage_live_send(env: &mut TestEnv) {
    // Live-send state matters here only for session_id and tmux_name (the drag-start gate
    // and key dismissal); the exit-chord list is unused.
    env.view.live_send = Some(LiveSendState {
        session_id: Some("test-session".to_string()),
        title: "test".to_string(),
        tmux_name: "aoe_test_drag_select".to_string(),
        target: crate::tui::home::live_send::LiveSendTarget::Agent,
        exit_chords: Vec::new(),
        leader: None,
    });
}

#[test]
#[serial]
fn drag_end_finalizes_multi_cell_selection_and_arms_copy() {
    let mut env = create_test_env_empty();
    stage_pane(&mut env, Rect::new(40, 0, 60, 20), 0, 100);
    stage_live_send(&mut env);
    // Down + Up with no movement must not paint a 1x1 highlight or copy one character.
    env.view.handle_drag_start(50, 10);
    assert!(env.view.handle_drag_end());
    assert!(env.view.preview_selection.is_none());
    assert!(!env.view.preview_copy_pending);

    env.view.handle_drag_start(50, 10);
    env.view.handle_drag_move(55, 10);
    assert!(env.view.handle_drag_end());
    let sel = env.view.preview_selection.expect("finalized stays");
    assert!(sel.finalized);
    // The render that paints the finalized highlight is what
    // captures the text; handle_drag_end just arms the pending flag.
    assert!(env.view.preview_copy_pending);
    assert!(env.view.preview_copy_text.is_none());

    // Dismissing the highlight before the render fires drops the pending capture so it
    // doesn't leak into the next drag.
    env.view.clear_preview_selection();
    assert!(!env.view.preview_copy_pending);
    assert!(env.view.preview_copy_text.is_none());
}

#[test]
#[serial]
fn extract_stays_locked_to_lines_when_capture_window_grows() {
    // Regression for the scroll-up-copies-wrong bug: live mode re-captures a larger window
    // as the user scrolls back, shifting every absolute index, but the selection is anchored
    // to the newest line, so growing the window must not change which lines the copy
    // resolves to.
    let mut env = create_test_env_empty();
    // Small window: 6 lines, bottom two are E and F.
    stage_text(
        &mut env,
        Rect::new(0, 0, 5, 3),
        3,
        &["AAAAA", "BBBBB", "CCCCC", "DDDDD", "EEEEE", "FFFFF"],
    );
    // Select the bottom two lines (abs 4 and 5 in the small window).
    env.view.preview_selection = Some(PreviewSelection {
        anchor: (0, fb(6, 4)),
        extent: (4, fb(6, 5)),
        finalized: true,
    });
    assert_eq!(
        env.view.extract_preview_selection_text().as_deref(),
        Some("EEEEE\nFFFFF")
    );

    // The window grows by four older lines prepended at the top, so the same physical
    // bottom lines are now at abs 8 and 9 while the stored distances are untouched.
    stage_text(
        &mut env,
        Rect::new(0, 0, 5, 3),
        7,
        &[
            "qqqqq", "rrrrr", "sssss", "ttttt", "AAAAA", "BBBBB", "CCCCC", "DDDDD", "EEEEE",
            "FFFFF",
        ],
    );
    // Same physical lines, even though their absolute indices moved.
    assert_eq!(
        env.view.extract_preview_selection_text().as_deref(),
        Some("EEEEE\nFFFFF")
    );
}

/// Finalizing a rendered selection copies the chosen text with the sidebar on either side.
#[test]
#[serial]
fn full_render_pipeline_captures_copy_text_after_finalize() {
    use crate::tui::styles::load_theme;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut env = create_test_env_with_sessions(1);
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    let theme = load_theme("empire");
    let session_id = env
        .view
        .selected_session
        .clone()
        .expect("fixture must select its session");
    let title = env
        .view
        .get_instance(&session_id)
        .expect("selected instance")
        .title
        .clone();
    let tmux_name = env
        .view
        .displayed_pane_tmux_name()
        .expect("selected pane target");
    env.view.live_send = Some(LiveSendState {
        session_id: Some(session_id.clone()),
        title,
        tmux_name: tmux_name.clone(),
        target: crate::tui::home::live_send::LiveSendTarget::Agent,
        exit_chords: Vec::new(),
        leader: None,
    });

    env.view.preview_cache.content = "alpha beta gamma\nsecond line\nthird line\n".to_string();
    env.view.preview_cache.dimensions = (80, 24);
    env.view.preview_cache.captured_lines = 3;
    env.view.preview_cache.session_id = Some(session_id);
    env.view.preview_cache.capture_target = Some(tmux_name);

    for position in [SidebarPosition::Left, SidebarPosition::Right] {
        env.view.sidebar_position = position;
        env.view.clear_preview_selection();
        terminal
            .draw(|f| {
                let area = f.area();
                env.view.render(f, area, &theme, None);
            })
            .unwrap();

        let pane = env.view.preview_text_view.pane;
        assert!(pane.width > 4, "preview pane was not set by render");
        assert!(
            env.view.preview_text_view.total_lines > 0,
            "render should have parsed scrollback into the text view"
        );

        let initial_buf = terminal.backend().buffer().clone();
        let mut content_cell = None;
        for r in pane.y..pane.bottom() {
            let mut row_text = String::new();
            for c in pane.x..pane.right() {
                row_text.push_str(initial_buf[(c, r)].symbol());
            }
            if let Some(offset) = row_text.find("alpha") {
                content_cell = Some((pane.x + offset as u16, r));
                break;
            }
        }
        let (start_col, row) = content_cell.expect("preview must paint seeded cache text");
        let end_col = start_col + "alpha".len() as u16 - 1;
        assert!(env.view.handle_drag_start(start_col, row));
        assert!(env.view.handle_drag_move(end_col, row));
        assert!(env.view.handle_drag_end());
        assert!(
            env.view.preview_copy_pending,
            "drag_end should arm a pending capture"
        );

        terminal
            .draw(|f| {
                let area = f.area();
                env.view.render(f, area, &theme, None);
            })
            .unwrap();

        assert!(
            !env.view.preview_copy_pending,
            "render should consume the pending flag"
        );
        let copied = env
            .view
            .take_preview_copy_text()
            .expect("render should have captured selection text");
        assert_eq!(copied, "alpha");
    }
}

#[test]
#[serial]
fn info_header_shows_native_session_id_without_changing_height() {
    use crate::session::PanePresence;
    use crate::tui::components::preview::{agent_info_lines, terminal_info_lines};
    use crate::tui::styles::load_theme;
    use std::time::Duration;

    let theme = load_theme("empire");
    let mut inst = crate::session::Instance::new("demo", "/tmp/demo");
    inst.agent_session_id = Some("native-session-40".to_string());
    let lines = agent_info_lines(&inst, &theme, Duration::from_secs(60));
    assert_eq!(lines.len(), agent_info_height(&inst) as usize);
    let id_row = line_columns(&lines[3], 80).text;
    assert!(id_row.contains("ID:"), "{id_row:?}");
    assert!(id_row.contains("native-session-40"), "{id_row:?}");

    // A missing id keeps the row with a placeholder so height never jumps.
    inst.agent_session_id = None;
    let empty = agent_info_lines(&inst, &theme, Duration::from_secs(60));
    assert_eq!(empty.len(), agent_info_height(&inst) as usize);
    assert!(line_columns(&empty[3], 80).text.contains('—'));

    // The terminal view uses the same row and height contract.
    let term = terminal_info_lines(&inst, PanePresence::Alive, &theme);
    assert_eq!(term.len(), terminal_info_height(&inst) as usize);
    assert!(line_columns(&term[3], 80).text.contains("ID:"));
}

#[test]
#[serial]
fn dragging_info_rows_copies_text_without_starting_an_output_selection() {
    use crate::tui::styles::load_theme;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut env = create_test_env_with_sessions(1);
    let session_id = env.view.selected_session.clone().unwrap();
    env.view.mutate_instance(&session_id, |inst| {
        inst.agent_session_id = Some("native-session-40".to_string());
    });
    let theme = load_theme("empire");
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let render = |term: &mut Terminal<TestBackend>, view: &mut crate::tui::home::HomeView| {
        term.draw(|f| {
            let area = f.area();
            view.render(f, area, &theme, None);
        })
        .unwrap();
    };

    render(&mut terminal, &mut env.view);
    assert!(
        env.view.preview_info.is_some(),
        "the info header is painted with the preview"
    );
    let pane = env.view.preview_info.as_ref().unwrap().pane;
    assert!(pane.height >= 4);
    let row_text: Vec<String> = env
        .view
        .preview_info
        .as_ref()
        .unwrap()
        .lines
        .iter()
        .map(|line| line.text.clone())
        .collect();
    let id_row = row_text
        .iter()
        .position(|text| text.contains("native-session-40"))
        .expect("id row painted");
    let id_col_off = row_text[id_row]
        .find("native-session-40")
        .expect("id starts on the row") as u16;
    let start_col = pane.x + id_col_off;
    let end_col = start_col + "native-session-40".len() as u16 - 1;
    let row_y = pane.y + id_row as u16;

    assert!(env.view.handle_drag_start(start_col, row_y));
    assert!(env.view.handle_drag_move(end_col, row_y));
    assert!(env.view.handle_drag_end());
    assert!(env.view.info_selection.is_some());
    assert!(
        env.view.preview_selection.is_none(),
        "info drag must not arm the output selection (which would freeze live output)"
    );
    assert!(env.view.preview_copy_pending);

    render(&mut terminal, &mut env.view);
    assert_eq!(
        env.view.take_preview_copy_text().as_deref(),
        Some("native-session-40")
    );
    assert_eq!(env.view.preview_scroll_offset, 0);
    assert!(env.view.drag_state.is_none());
}

#[test]
#[serial]
fn info_selection_slices_wide_characters_by_display_column() {
    let pane = Rect::new(10, 2, 20, 3);
    let lines = vec![
        Line::from("ID:  会话abc"),
        Line::from("Path: 中文路径"),
        Line::from("blank"),
    ];
    let info = PreviewInfoText::from_lines(pane, &lines);
    let mut env = create_test_env_empty();
    env.view.preview_info = Some(info);
    // Select "会话abc" on the first row: "ID:  " takes columns 0..5, the two wide
    // characters 5..9, then "abc" 9..12.
    env.view.info_selection = Some(InfoSelection {
        anchor: (5, 0),
        extent: (11, 0),
        finalized: true,
    });
    assert_eq!(
        env.view.extract_info_selection_text().as_deref(),
        Some("会话abc")
    );
}
