//! Preview panel component

use std::time::Duration;

use ansi_to_tui::IntoText;
use ratatui::prelude::*;
use ratatui::widgets::*;

use crate::session::Instance;
use crate::tui::styles::Theme;

/// Light value type the renderers consume in place of a raw `&str`.
/// The caller is expected to hand over the cached parse from
/// `PreviewCache::ensure_parsed`; we then read it directly for the
/// actual render.
///
/// Passing a pre-parsed `Text` is the whole point of the
/// optimisation: it lets the cache update once per content change
/// rather than re-running the full `ansi-to-tui` pipeline on every
/// frame. See `PreviewCache::ensure_parsed` for the parse-and-cache
/// contract.
pub struct CachedPreview<'a> {
    /// `None` means the source `content` was empty.
    pub text: Option<&'a Text<'static>>,
    /// No frame has landed for the displayed session yet, so an empty
    /// `text` says nothing about its pane: paint nothing rather than the
    /// "No output available" hint, which would blink while a just-selected
    /// session fills.
    pub pending: bool,
}

impl<'a> CachedPreview<'a> {
    pub fn new(text: Option<&'a Text<'static>>, pending: bool) -> Self {
        Self { text, pending }
    }
}

/// Row count of the Agent-view info header (profile/tool, path, status,
/// optional sandbox line, optional worktree block) for `instance`.
///
/// Exposed at the module level so callers outside `Preview::render_with_cache`
/// can compute the same split. In particular, render queues the live-send
/// worker to size the tmux pane to the OUTPUT portion, not the full inner. The
/// output portion is
/// `inner.height - agent_info_height(inst) - 1`: subtract the info
/// header, then subtract one more row for the inner ` Output ` banner
/// that `render_output_cached` draws on top of the output sub-rect (a
/// `Borders::TOP` block consumes one row). If the agent renders into a
/// taller pane than the visible output area, the top of its output gets
/// clipped on every frame and the user sees content shifted up.
pub fn agent_info_height(instance: &Instance) -> u16 {
    let base: u16 = 4; // profile+tool / path / status / id
    let sandbox_lines: u16 = if instance.is_sandboxed() { 1 } else { 0 };
    let stop_lines: u16 = if agent_info_stop_cause(instance).is_some() {
        1
    } else {
        0
    };
    if let Some(wt) = instance.worktree_info.as_ref() {
        // blank + header + branch + main (+ optional base)
        let base_branch_line: u16 = if wt.base_branch.is_some() { 1 } else { 0 };
        base + sandbox_lines + stop_lines + 4 + base_branch_line
    } else {
        base + sandbox_lines + stop_lines
    }
}

/// The stop cause the Agent-view info header shows as `Last stop:` under
/// Status (plain Stopped rows and structured dormant rows); shared by the line
/// builder and height so layout never drifts.
fn agent_info_stop_cause(instance: &Instance) -> Option<crate::session::StopCause> {
    instance.stop_cause.filter(|_| {
        instance.is_shown_dormant() || instance.status == crate::session::Status::Stopped
    })
}

fn info_stop_cause_line(cause: crate::session::StopCause, theme: &Theme) -> Line<'static> {
    Line::from(vec![
        Span::styled("Last stop: ", Style::default().fg(theme.dimmed)),
        Span::styled(cause.label().to_string(), Style::default().fg(theme.dimmed)),
    ])
}

/// Row count of the Terminal-view (and Tool-view) info header
/// (title / path / status, plus one optional sandbox row) for
/// `instance`.
///
/// Symmetric with [`agent_info_height`]: the live-send sync resize
/// against a terminal target needs the OUTPUT portion of the preview
/// pane, which is `inner.height - terminal_info_height(inst) - 1`
/// (info header + one row for the inner ` Terminal Output ` banner).
pub fn terminal_info_height(instance: &Instance) -> u16 {
    let base: u16 = 4; // title / path / status / id
    let sandbox_lines: u16 = if instance.sandbox_info.as_ref().is_some_and(|s| s.enabled) {
        1
    } else {
        0
    };
    let stop_lines: u16 = if terminal_info_stop_cause(instance).is_some() {
        1
    } else {
        0
    };
    base + sandbox_lines + stop_lines
}

/// Terminal-view `Last stop:` cause: only a plain Stopped row with a recorded
/// cause.
fn terminal_info_stop_cause(instance: &Instance) -> Option<crate::session::StopCause> {
    instance
        .stop_cause
        .filter(|_| instance.status == crate::session::Status::Stopped)
}

/// The geometry of the preview body, computed once so every consumer agrees on
/// where the output goes and how many rows it spans.
///
/// Historically the info-header / banner / output split was re-derived
/// independently in the renderers (`Layout` + `Borders`), in `render_preview`
/// (for the tmux pane size and the scroll clamp), and in the live `[offset/max]`
/// footer. Each derivation drifted by a row at some point, which is the bug
/// #1521, #1570, and #1604 each chased in turn. `PreviewLayout::compute` is the
/// single definition; `output.height` is THE visible-row count. Anyone needing
/// preview geometry calls this rather than re-counting rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PreviewLayout {
    /// The info-header rect, present iff the header is shown (header toggle on
    /// and the viewport is not compact).
    pub info: Option<Rect>,
    /// The inner ` Output ` / ` Terminal Output ` banner row, present exactly
    /// when `info` is (it visually separates the header from the body).
    pub banner: Option<Rect>,
    /// Where captured agent/terminal output paints. `output.height` is the
    /// authoritative visible-row count for scrolling and pane sizing.
    pub output: Rect,
}

impl PreviewLayout {
    /// Split `area` (the preview block's inner rect) into header / banner /
    /// output. With the header hidden (toggle off) or the viewport compact, the
    /// output claims the whole `area` and there is no banner. Otherwise the
    /// header takes the top `info_height` rows, a one-row banner follows, and
    /// the output gets the rest, clamped so a pane shorter than that chrome
    /// yields a zero-height output instead of underflowing.
    pub(crate) fn compute(area: Rect, compact: bool, show_info: bool, info_height: u16) -> Self {
        if compact || !show_info {
            return Self {
                info: None,
                banner: None,
                output: area,
            };
        }
        let chrome = info_height.saturating_add(1).min(area.height);
        let info_h = info_height.min(area.height);
        let info = Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: info_h,
        };
        // The banner row only exists when the pane had room for it on top of
        // the header (i.e. `chrome` reached `info_height + 1`).
        let banner = if chrome > info_h {
            Some(Rect {
                x: area.x,
                y: area.y + info_h,
                width: area.width,
                height: 1,
            })
        } else {
            None
        };
        let output = Rect {
            x: area.x,
            y: area.y + chrome,
            width: area.width,
            height: area.height - chrome,
        };
        Self {
            info: Some(info),
            banner,
            output,
        }
    }
}

/// The native conversation id shown in the preview info header, if the agent has
/// reported one. Structured sessions carry it in `acp_session_id`, terminal ones in
/// `agent_session_id`; fall back to the other so an imported or handed-off session
/// still shows its identity.
fn native_session_id(instance: &Instance) -> Option<&str> {
    let acp = instance.acp_session_id.as_deref().filter(|s| !s.is_empty());
    let agent = instance
        .agent_session_id
        .as_deref()
        .filter(|s| !s.is_empty());
    if instance.is_structured() {
        acp.or(agent)
    } else {
        agent.or(acp)
    }
}

/// The header row for the session id. The row is always present so the info
/// height never changes when an agent reports its id; an absent id shows a
/// dimmed placeholder.
fn session_id_line(instance: &Instance, theme: &Theme) -> Line<'static> {
    let value = match native_session_id(instance) {
        Some(id) => Span::styled(id.to_string(), Style::default().fg(theme.text)),
        None => Span::styled("—".to_string(), Style::default().fg(theme.dimmed)),
    };
    Line::from(vec![
        Span::styled("ID:      ", Style::default().fg(theme.dimmed)),
        value,
    ])
}

/// Build the Agent-view info header lines. Shared by the renderer and the
/// info-selection extractor so both agree row for row.
pub(crate) fn agent_info_lines(
    instance: &Instance,
    theme: &Theme,
    idle_decay_window: Duration,
) -> Vec<Line<'static>> {
    let mut info_lines = Vec::new();

    // Profile and Tool on the same row to save vertical space
    let mut profile_tool_spans = Vec::new();
    if !instance.source_profile.is_empty() {
        profile_tool_spans.push(Span::styled("Profile: ", Style::default().fg(theme.dimmed)));
        profile_tool_spans.push(Span::styled(
            instance.source_profile.clone(),
            Style::default().fg(theme.accent),
        ));
        profile_tool_spans.push(Span::raw("  "));
    }
    profile_tool_spans.push(Span::styled("Tool: ", Style::default().fg(theme.dimmed)));
    profile_tool_spans.push(Span::styled(
        instance.tool.clone(),
        Style::default().fg(theme.accent),
    ));
    info_lines.push(Line::from(profile_tool_spans));

    info_lines.extend([
        Line::from(vec![
            Span::styled("Path:    ", Style::default().fg(theme.dimmed)),
            Span::styled(
                shorten_path(&instance.project_path),
                Style::default().fg(theme.text),
            ),
        ]),
        Line::from(vec![
            Span::styled("Status:  ", Style::default().fg(theme.dimmed)),
            {
                // A dormant (idle-reaped, resumable) structured worker
                // reads "Dormant" in dim amber, distinct from a deliberate
                // Stop or a live Idle. See #2250.
                let (label, color) = if instance.is_shown_dormant() {
                    ("Dormant".to_string(), theme.dormant())
                } else {
                    (
                        format!("{:?}", instance.status),
                        match instance.status {
                            crate::session::Status::Running => theme.running,
                            crate::session::Status::Waiting => theme.waiting,
                            crate::session::Status::Idle => {
                                theme.idle_color_at_age(instance.idle_age(), idle_decay_window)
                            }
                            crate::session::Status::Unknown => theme.waiting,
                            crate::session::Status::Stopped => theme.dimmed,
                            crate::session::Status::Error => theme.error,
                            crate::session::Status::Starting => theme.dimmed,
                            crate::session::Status::Deleting => theme.waiting,
                            crate::session::Status::Creating => theme.accent,
                        },
                    )
                };
                Span::styled(label, Style::default().fg(color))
            },
        ]),
    ]);
    if let Some(cause) = agent_info_stop_cause(instance) {
        info_lines.push(info_stop_cause_line(cause, theme));
    }
    info_lines.push(session_id_line(instance, theme));

    // Add sandbox information if present
    if let Some(sandbox) = &instance.sandbox_info {
        if sandbox.enabled {
            info_lines.push(Line::from(vec![
                Span::styled("Sandbox: ", Style::default().fg(theme.dimmed)),
                Span::styled(
                    sandbox.container_name.clone(),
                    Style::default().fg(theme.sandbox),
                ),
            ]));
        }
    }

    // Add worktree information if present
    if let Some(wt_info) = &instance.worktree_info {
        info_lines.push(Line::from(""));
        info_lines.push(Line::from(vec![
            Span::styled("─", Style::default().fg(theme.border)),
            Span::styled(" Worktree ", Style::default().fg(theme.dimmed)),
            Span::styled("─", Style::default().fg(theme.border)),
        ]));
        info_lines.push(Line::from(vec![
            Span::styled("Branch:  ", Style::default().fg(theme.dimmed)),
            Span::styled(wt_info.branch.clone(), Style::default().fg(theme.branch)),
        ]));
        info_lines.push(Line::from(vec![
            Span::styled("Main:    ", Style::default().fg(theme.dimmed)),
            Span::styled(
                shorten_path(&wt_info.main_repo_path),
                Style::default().fg(theme.text),
            ),
        ]));
        if let Some(base) = wt_info.base_branch.as_deref() {
            info_lines.push(Line::from(vec![
                Span::styled("Base:    ", Style::default().fg(theme.dimmed)),
                Span::styled(base.to_string(), Style::default().fg(theme.branch)),
            ]));
        }
    }
    info_lines
}

/// Build the Terminal-view (and Tool-view) info header lines.
pub(crate) fn terminal_info_lines(
    instance: &Instance,
    terminal_presence: crate::session::PanePresence,
    theme: &Theme,
) -> Vec<Line<'static>> {
    use crate::session::PanePresence;

    let mut info_lines = vec![
        Line::from(vec![
            Span::styled("Title:   ", Style::default().fg(theme.dimmed)),
            Span::styled(
                instance.title.clone(),
                Style::default().fg(theme.text).bold(),
            ),
        ]),
        Line::from(vec![
            Span::styled("Path:    ", Style::default().fg(theme.dimmed)),
            Span::styled(
                shorten_path(&instance.project_path),
                Style::default().fg(theme.text),
            ),
        ]),
        Line::from(vec![
            Span::styled("Status:  ", Style::default().fg(theme.dimmed)),
            Span::styled(
                match terminal_presence {
                    PanePresence::Alive => "Running",
                    PanePresence::Dead => "Exited",
                    PanePresence::Absent => "Not started",
                    PanePresence::Unknown => "Unknown",
                }
                .to_string(),
                Style::default().fg(if terminal_presence == PanePresence::Alive {
                    theme.terminal_active
                } else {
                    theme.dimmed
                }),
            ),
        ]),
        session_id_line(instance, theme),
    ];
    if let Some(cause) = terminal_info_stop_cause(instance) {
        info_lines.push(info_stop_cause_line(cause, theme));
    }
    if let Some(sandbox) = &instance.sandbox_info {
        if sandbox.enabled {
            info_lines.push(Line::from(vec![
                Span::styled("Sandbox: ", Style::default().fg(theme.dimmed)),
                Span::styled(
                    sandbox.container_name.clone(),
                    Style::default().fg(theme.sandbox),
                ),
            ]));
        }
    }
    info_lines
}

/// The info header drawn on a frame: its area and the lines painted there.
pub(crate) type PaintedInfo = (Rect, Vec<Line<'static>>);

pub struct Preview;

impl Preview {
    #[allow(clippy::too_many_arguments)]
    pub fn render_terminal_preview(
        frame: &mut Frame,
        area: Rect,
        instance: &Instance,
        terminal_presence: crate::session::PanePresence,
        cached_output: CachedPreview<'_>,
        scroll_offset: u16,
        theme: &Theme,
        compact: bool,
        show_info: bool,
        activate_key: &str,
    ) -> Option<PaintedInfo> {
        use crate::session::PanePresence;
        // One source of truth for the header / banner / output split. Compact
        // viewports and the hidden-header toggle both collapse to "output owns
        // the whole area" inside `PreviewLayout::compute`.
        let layout =
            PreviewLayout::compute(area, compact, show_info, terminal_info_height(instance));

        let painted_info = layout.info.map(|info_area| {
            let info_lines = terminal_info_lines(instance, terminal_presence, theme);
            frame.render_widget(Paragraph::new(info_lines.clone()), info_area);
            (info_area, info_lines)
        });

        // `output.height` is the authoritative visible-row count; no separate
        // banner subtraction (that lives entirely in `PreviewLayout::compute`).
        let visible_height = layout.output.height as usize;
        // Preserve captured output for exited or temporarily unobservable panes.
        let parsed_output = if terminal_presence != PanePresence::Absent {
            cached_output.text
        } else {
            None
        };
        let line_count = parsed_output.map_or(0, |t| t.lines.len());

        // The inner ` Terminal Output ` banner is present exactly when the info
        // section is: with it hidden the outer block title already names the
        // view, so the body claims the freed row.
        if let Some(banner) = layout.banner {
            let mut block = Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(theme.border))
                .title(" Terminal Output ")
                .title_style(Style::default().fg(theme.dimmed));
            if let Some(indicator) =
                format_scroll_indicator(line_count, visible_height, scroll_offset)
            {
                block = block.title_top(
                    Line::from(indicator)
                        .right_aligned()
                        .style(Style::default().fg(theme.dimmed)),
                );
            }
            frame.render_widget(block, banner_block_area(layout.output, banner));
        }

        let inner = layout.output;
        if terminal_presence == PanePresence::Absent {
            let hint = Paragraph::new(if activate_key.is_empty() {
                "Terminal not started".to_string()
            } else {
                format!("Press {activate_key} to start terminal")
            })
            .style(Style::default().fg(theme.dimmed))
            .alignment(Alignment::Center);
            frame.render_widget(hint, inner);
        } else if let Some(output_text) = parsed_output {
            render_scrolled_output(
                frame,
                inner,
                output_text,
                line_count,
                visible_height,
                scroll_offset,
                Style::default().fg(theme.text),
            );
        } else if !cached_output.pending {
            let hint = Paragraph::new(match terminal_presence {
                PanePresence::Unknown => "Terminal status unavailable".to_string(),
                PanePresence::Dead if activate_key.is_empty() => "Terminal exited".to_string(),
                PanePresence::Dead => format!("Terminal exited; press {activate_key} to restart"),
                _ => "No output available".to_string(),
            })
            .style(Style::default().fg(theme.dimmed))
            .alignment(Alignment::Center);
            frame.render_widget(hint, inner);
        }
        painted_info
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_with_cache(
        frame: &mut Frame,
        area: Rect,
        instance: &Instance,
        cached_output: CachedPreview<'_>,
        scroll_offset: u16,
        theme: &Theme,
        idle_decay_window: Duration,
        compact: bool,
        show_info: bool,
    ) -> Option<PaintedInfo> {
        // One source of truth for the split. With the header hidden or the
        // viewport compact the output claims the whole pane.
        let layout = PreviewLayout::compute(area, compact, show_info, agent_info_height(instance));
        let painted_info = layout.info.map(|info_area| {
            let lines = Self::render_info(frame, info_area, instance, theme, idle_decay_window);
            (info_area, lines)
        });
        Self::render_output_cached(
            frame,
            layout.output,
            layout.banner,
            instance,
            cached_output,
            scroll_offset,
            theme,
        );
        painted_info
    }

    pub(crate) fn render_info(
        frame: &mut Frame,
        area: Rect,
        instance: &Instance,
        theme: &Theme,
        idle_decay_window: Duration,
    ) -> Vec<Line<'static>> {
        let info_lines = agent_info_lines(instance, theme, idle_decay_window);
        frame.render_widget(Paragraph::new(info_lines.clone()), area);
        info_lines
    }

    fn render_output_cached(
        frame: &mut Frame,
        output: Rect,
        banner: Option<Rect>,
        instance: &Instance,
        cached_output: CachedPreview<'_>,
        scroll_offset: u16,
        theme: &Theme,
    ) {
        // `output.height` is the visible-row count straight from
        // `PreviewLayout`. The error path below returns early, so `parsed_output`
        // is the caller's cached parse by the time the Paragraph uses it.
        let visible_height = output.height as usize;
        // The error path below returns early, so by the time we use
        // `parsed_output` for the output Paragraph the error case has
        // been handled. Until then `parsed_output` is just the cached
        // parse passed in by the caller (renamed for readability).
        let parsed_output = cached_output.text;
        let line_count = parsed_output.map_or(0, |t| t.lines.len());

        // The inner ` Output ` banner is drawn only when `PreviewLayout` gave a
        // banner row; otherwise the body claims the freed row.
        if let Some(banner) = banner {
            let mut block = Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(theme.border))
                .title(" Output ")
                .title_style(Style::default().fg(theme.dimmed));
            if let Some(indicator) =
                format_scroll_indicator(line_count, visible_height, scroll_offset)
            {
                block = block.title_top(
                    Line::from(indicator)
                        .right_aligned()
                        .style(Style::default().fg(theme.dimmed)),
                );
            }
            frame.render_widget(block, banner_block_area(output, banner));
        }
        let inner = output;

        if let Some(error) = instance.last_error.as_deref() {
            let mut error_lines: Vec<Line> = vec![
                Line::from(Span::styled(
                    "Error:",
                    Style::default().fg(theme.error).bold(),
                )),
                Line::from(""),
            ];
            for line in error.split('\n') {
                error_lines.push(Line::from(Span::styled(
                    line.to_string(),
                    Style::default().fg(theme.error),
                )));
            }
            let paragraph = Paragraph::new(error_lines).wrap(Wrap { trim: false });
            frame.render_widget(paragraph, inner);
            return;
        }

        if let Some(output_text) = parsed_output {
            render_scrolled_output(
                frame,
                inner,
                output_text,
                line_count,
                visible_height,
                scroll_offset,
                Style::default().fg(theme.text),
            );
        } else if !cached_output.pending {
            let hint = Paragraph::new("No output available")
                .style(Style::default().fg(theme.dimmed))
                .alignment(Alignment::Center);
            frame.render_widget(hint, inner);
        }
    }
}

/// The `Borders::TOP` block that draws the ` Output ` / ` Terminal Output `
/// banner. It spans the banner row plus the whole output body so its single top
/// border lands on the banner row and `block.inner()` coincides exactly with
/// `output`. Built from `PreviewLayout`'s `output` + `banner` rects so the
/// banner can never be sized independently of the body it caps.
fn banner_block_area(output: Rect, banner: Rect) -> Rect {
    Rect {
        x: output.x,
        y: banner.y,
        width: output.width,
        height: output.height.saturating_add(1),
    }
}

/// Pick the row offset passed to `Paragraph::scroll`. Zero user offset shows
/// the bottom of the cached pane (live-follow). A positive offset scrolls the
/// same number of lines back, saturating at the top of the capture.
///
/// Exposed at crate visibility so the preview drag-select code can map a
/// screen row to the absolute content line under it: the value returned here
/// is the index of the parsed-text line painted on the output pane's top row,
/// so `first_line + (screen_row - pane.y)` is the line beneath any cell.
pub(crate) fn compute_scroll(line_count: usize, visible_height: usize, user_offset: u16) -> u16 {
    if line_count <= visible_height {
        return 0;
    }
    let bottom = (line_count - visible_height) as u16;
    bottom.saturating_sub(user_offset)
}

/// The half-open range of line indices `[top, end)` that a `visible_height`
/// viewport shows at `scroll_offset` into a `line_count`-line snapshot. Pure so
/// the slice math is unit-tested without a `Frame`.
pub(crate) fn visible_line_range(
    line_count: usize,
    visible_height: usize,
    scroll_offset: u16,
) -> (usize, usize) {
    let top = (compute_scroll(line_count, visible_height, scroll_offset) as usize).min(line_count);
    let end = top.saturating_add(visible_height).min(line_count);
    (top, end)
}

/// Render only the visible window of `text` into `area`.
///
/// `Paragraph::new(text).scroll((n, 0))` clones and lays out the WHOLE parsed
/// `Text` every frame, so a deep frozen snapshot (the reading capture can run to
/// thousands of lines) made a fast wheel flick stutter: each frame paid an
/// O(total-lines) clone plus layout, and at a high event rate the renders
/// couldn't keep up. Slicing to just the `visible_height` rows at the current
/// offset first keeps every frame O(visible), so scroll cost is flat no matter
/// how much scrollback is held. Rendered at scroll 0 because the slice already
/// starts at the top visible row.
pub(crate) fn render_scrolled_output(
    frame: &mut Frame,
    area: Rect,
    text: &Text<'static>,
    line_count: usize,
    visible_height: usize,
    scroll_offset: u16,
    style: Style,
) {
    let (top, end) = visible_line_range(line_count, visible_height, scroll_offset);
    let visible: Vec<Line<'static>> = text.lines[top..end].to_vec();
    frame.render_widget(Paragraph::new(Text::from(visible)).style(style), area);
}

/// Render a tmux-style ` [offset/max] ` indicator when the user has scrolled
/// back. Returns `None` while live-following or when the content fits in view.
pub fn format_scroll_indicator(
    line_count: usize,
    visible_height: usize,
    user_offset: u16,
) -> Option<String> {
    if user_offset == 0 || line_count <= visible_height {
        return None;
    }
    let max_offset = (line_count - visible_height) as u16;
    let clamped = user_offset.min(max_offset);
    Some(format!(" [{}/{}] ", clamped, max_offset))
}

/// Parse a captured ANSI string into a ratatui `Text`.
///
/// Visible at the module level so `PreviewCache::ensure_parsed` can
/// call it from `src/tui/home/preview.rs` to drive the cache.
///
/// OSC 8 is stripped rather than carried: `ansi-to-tui` drops the visible text
/// around an ST-terminated OSC (#1181), and a ratatui cell has no attribute to
/// hold a hyperlink target anyway. The targets are kept beside the text in
/// `PreviewCache::links` and re-anchored by `crate::tui::links`.
pub fn parse_output_text(content: &str) -> Text<'static> {
    let cleaned = crate::tmux::utils::strip_osc_st(content);
    cleaned.into_text().unwrap_or_else(|_| Text::from(cleaned))
}

fn shorten_path(path: &str) -> String {
    let path_buf = std::path::PathBuf::from(path);

    if let Some(home) = dirs::home_dir() {
        if let (Ok(canonical_path), Ok(canonical_home)) =
            (path_buf.canonicalize(), home.canonicalize())
        {
            return crate::util::collapse_home(
                &canonical_path.to_string_lossy(),
                &canonical_home.to_string_lossy(),
            );
        }
        return crate::util::collapse_home(path, &home.to_string_lossy());
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_line_range_slices_only_the_viewport() {
        // Content fits: the whole snapshot is the window.
        assert_eq!(visible_line_range(5, 10, 0), (0, 5));
        // Live edge (offset 0): the last `visible_height` lines.
        assert_eq!(visible_line_range(100, 20, 0), (80, 100));
        // Walked back 15: window slides up by 15, still 20 rows tall.
        assert_eq!(visible_line_range(100, 20, 15), (65, 85));
        // Saturated past the top: pinned to the first 20 rows, never negative.
        assert_eq!(visible_line_range(100, 20, 500), (0, 20));
    }
}
