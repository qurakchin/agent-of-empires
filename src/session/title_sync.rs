//! Live title synchronization from sidecar `title` files and tmux `#{pane_title}`.
//!
//! Sessions still carrying an auto-overwritable title (a default civilization name
//! or a previously auto-synced title) automatically follow real conversation title
//! changes (e.g. `/rename`, auto-title, `/resume`), while stripping dynamic status
//! prefixes emitted by PTY wrappers such as `zagy`, `zcc`, and `zoc`. Once a user
//! manually renames a session in AoE, `smart_rename::title_is_auto_overwritable`
//! returns `false` and live sync freezes.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use crate::server::smart_rename::SmartRenameError;
use crate::server::AppState;
use crate::session::smart_rename;
use crate::session::{Instance, Status};
use crate::tmux::PaneMetadata;

/// Maximum character length of a synced live title.
const MAX_SYNC_TITLE_CHARS: usize = 80;

/// Generic program, shell, or placeholder titles that are not real conversation titles.
const PLACEHOLDER_TITLES: &[&str] = &[
    "claude",
    "claude code",
    "agy",
    "antigravity",
    "antigravity cli",
    "codex",
    "gemini",
    "opencode",
    "python",
    "python3",
    "node",
    "zsh",
    "bash",
    "sh",
    "fish",
    "tmux",
    "new session",
    "untitled",
];

fn is_braille(c: char) -> bool {
    ('\u{2800}'..='\u{28ff}').contains(&c)
}

fn is_leading_decorator(c: char) -> bool {
    is_braille(c)
        || matches!(
            c,
            '✳' | '✻'
                | '✦'
                | '◈'
                | '✶'
                | '✱'
                | '•'
                | '·'
                | '*'
                | '⚡'
                | '●'
                | '○'
                | '◌'
                | '◐'
                | '◑'
        )
}

/// Strip `zagy`/`zcc`/`zoc` dynamic prefixes of the form:
/// `<braille+><digits+><non-whitespace icon+><whitespace+><detail>`
/// as well as leading Braille/spinner/icon decorators from native CLIs.
fn strip_dynamic_prefix(raw: &str) -> &str {
    let mut s = raw.trim();

    // Check for `{braille+}{digits+}{icon+}{ws+}` wrapper prefix.
    let mut chars = s.char_indices().peekable();
    let mut saw_braille = false;
    while chars.peek().is_some_and(|&(_, c)| is_braille(c)) {
        saw_braille = true;
        chars.next();
    }
    if saw_braille {
        let mut saw_digit = false;
        while chars.peek().is_some_and(|&(_, c)| c.is_ascii_digit()) {
            saw_digit = true;
            chars.next();
        }
        if saw_digit {
            let mut saw_icon = false;
            while chars.peek().is_some_and(|&(_, c)| !c.is_whitespace()) {
                saw_icon = true;
                chars.next();
            }
            if saw_icon {
                let mut rest_start = None;
                while chars.peek().is_some_and(|&(_, c)| c.is_whitespace()) {
                    chars.next();
                    rest_start = chars.peek().map(|&(idx, _)| idx);
                }
                if let Some(idx) = rest_start {
                    s = &s[idx..];
                } else {
                    // Prefix with nothing after it.
                    return "";
                }
            }
        }
    }

    // Strip any remaining leading decorator symbols and whitespace (e.g. `✳ Title`, `⠋ Title`).
    loop {
        let trimmed = s.trim_start();
        let Some(first) = trimmed.chars().next() else {
            return "";
        };
        if is_leading_decorator(first) {
            s = &trimmed[first.len_utf8()..];
        } else {
            return trimmed;
        }
    }
}

/// Normalize a raw pane or sidecar title into a clean conversation title,
/// returning `None` for empty strings, generic placeholders, pure symbols,
/// or directory-name (`cwd.name`) fallbacks.
pub fn normalize_pane_title(raw: &str, project_path: &str) -> Option<String> {
    let sanitized: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let stripped = strip_dynamic_prefix(&sanitized);
    let collapsed = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }

    // Require at least one alphanumeric character (covers ASCII & CJK/Unicode letters/digits).
    if !collapsed.chars().any(char::is_alphanumeric) {
        return None;
    }

    let lower = collapsed.to_lowercase();
    if PLACEHOLDER_TITLES.contains(&lower.as_str()) {
        return None;
    }

    // Skip directory-name fallback (e.g. `zagy`/`zcc` falls back to `cwd.name` when no real title exists).
    if let Some(dir_name) = Path::new(project_path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
    {
        if lower == dir_name.to_lowercase() {
            return None;
        }
    }

    let truncated = if collapsed.chars().count() > MAX_SYNC_TITLE_CHARS {
        let mut out: String = collapsed.chars().take(MAX_SYNC_TITLE_CHARS - 1).collect();
        while out.ends_with(char::is_whitespace) {
            out.pop();
        }
        out.push('…');
        out
    } else {
        collapsed
    };

    (!truncated.is_empty()).then_some(truncated)
}

/// Resolve the live conversation title for an instance:
/// 1. Prefer the un-truncated sidecar `title` file if present and valid.
/// 2. Fall back to the prefix-stripped tmux `#{pane_title}`.
pub fn resolve_live_title(
    instance_id: &str,
    pane_title: Option<&str>,
    project_path: &str,
) -> Option<String> {
    if let Some(sidecar) = crate::hooks::read_hook_title(instance_id) {
        if let Some(clean) = normalize_pane_title(&sidecar, project_path) {
            return Some(clean);
        }
    }
    pane_title.and_then(|raw| normalize_pane_title(raw, project_path))
}

/// A pending live-title update `(source_profile, instance_id, new_title)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveTitleUpdate {
    pub profile: String,
    pub instance_id: String,
    pub title: String,
}

/// Collect live title updates for all eligible terminal instances in a poll tick.
///
/// Fast-path: returns no update (and performs zero locks/writes) for structured
/// sessions, non-running sessions, manually-renamed sessions, or sessions whose
/// resolved live title already matches `inst.title`.
pub(crate) fn collect_live_title_updates(
    instances: &[Instance],
    pane_metadata: Option<&HashMap<String, PaneMetadata>>,
) -> Vec<LiveTitleUpdate> {
    let mut profile_enabled: HashMap<String, bool> = HashMap::new();
    collect_live_title_updates_with(instances, pane_metadata, |profile| {
        if let Some(&enabled) = profile_enabled.get(profile) {
            return enabled;
        }
        let enabled = crate::session::config::profile_config::resolve_config_or_warn(profile)
            .session
            .sync_agent_title;
        profile_enabled.insert(profile.to_string(), enabled);
        enabled
    })
}

fn collect_live_title_updates_with(
    instances: &[Instance],
    pane_metadata: Option<&HashMap<String, PaneMetadata>>,
    mut is_enabled: impl FnMut(&str) -> bool,
) -> Vec<LiveTitleUpdate> {
    let mut updates = Vec::new();
    for inst in instances {
        if inst.is_structured()
            || matches!(
                inst.status,
                Status::Stopped | Status::Creating | Status::Deleting
            )
            || !smart_rename::title_is_auto_overwritable(inst, false)
            || !is_enabled(&inst.source_profile)
        {
            continue;
        }
        let pane_title = pane_metadata.and_then(|pm| {
            let session_name = crate::tmux::resolve_agent_session_name_in(
                pm,
                &inst.id,
                &crate::tmux::Session::generate_name(&inst.id, &inst.title),
            );
            pm.get(&session_name)
                .and_then(|meta| meta.pane_title.as_deref())
        });
        let Some(candidate) = resolve_live_title(&inst.id, pane_title, &inst.project_path) else {
            continue;
        };
        if candidate == inst.title {
            continue;
        }
        updates.push(LiveTitleUpdate {
            profile: inst.source_profile.clone(),
            instance_id: inst.id.clone(),
            title: candidate,
        });
    }
    updates
}

/// Apply a single live title update through AoE's canonical auto-title transaction
/// (acquires identity/title/lifecycle locks, checks uniqueness, commits to storage,
/// adopts into daemon state, and rekeys tmux).
pub(crate) async fn apply_live_title_update(state: Arc<AppState>, update: LiveTitleUpdate) {
    match crate::server::smart_rename::apply_live_title_sync(
        &state,
        &update.instance_id,
        &update.profile,
        update.title.clone(),
    )
    .await
    {
        Ok(()) => {
            tracing::debug!(
                target: "title_sync",
                session = %update.instance_id,
                title = %update.title,
                "synced live conversation title"
            );
        }
        Err(SmartRenameError::Skipped(reason)) => {
            tracing::debug!(
                target: "title_sync",
                session = %update.instance_id,
                title = %update.title,
                %reason,
                "skipped live title sync"
            );
        }
        Err(SmartRenameError::Failed(reason)) => {
            tracing::warn!(
                target: "title_sync",
                session = %update.instance_id,
                title = %update.title,
                %reason,
                "live title sync failed"
            );
        }
        Err(SmartRenameError::TimedOut) => {
            tracing::warn!(
                target: "title_sync",
                session = %update.instance_id,
                title = %update.title,
                "live title sync timed out"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::dir_guard;
    use crate::hooks::test_support::BaseGuard;
    use std::os::fd::AsFd;

    #[test]
    fn normalize_strips_wrapper_dynamic_prefixes_and_native_decorators() {
        let project = "/Users/me/Works/my-project";
        assert_eq!(
            normalize_pane_title("⡿⠋2✻ Fix login bug", project).as_deref(),
            Some("Fix login bug")
        );
        assert_eq!(
            normalize_pane_title("⠶⠶0✦ 实现动态标题同步", project).as_deref(),
            Some("实现动态标题同步")
        );
        assert_eq!(
            normalize_pane_title("⠀⠁12◈ Refactor auth flow", project).as_deref(),
            Some("Refactor auth flow")
        );
        assert_eq!(
            normalize_pane_title("✳ Claude Code Session", project).as_deref(),
            Some("Claude Code Session")
        );
        assert_eq!(
            normalize_pane_title("⠋ Working on PR #42", project).as_deref(),
            Some("Working on PR #42")
        );
        assert_eq!(
            normalize_pane_title("  Line 1\nLine 2\t ", project).as_deref(),
            Some("Line 1 Line 2")
        );
    }

    #[test]
    fn normalize_rejects_placeholders_symbols_and_cwd_fallback() {
        let project = "/Users/me/Works/my-project";
        for raw in [
            "",
            "   ",
            "⡿⠋0✻ ",
            "✳ ✦ ◈",
            "claude",
            "Claude Code",
            "agy",
            "Antigravity",
            "python3",
            "zsh",
            "my-project",
            "⡿⠋0✻ my-project",
            "⠶⠶3✦ MY-PROJECT",
        ] {
            assert_eq!(normalize_pane_title(raw, project), None, "raw={raw:?}");
        }
    }

    #[test]
    fn normalize_truncates_long_titles_cleanly() {
        let long = "a".repeat(MAX_SYNC_TITLE_CHARS + 20);
        let got = normalize_pane_title(&long, "/tmp/proj").unwrap();
        assert_eq!(got.chars().count(), MAX_SYNC_TITLE_CHARS);
        assert!(got.ends_with('…'));
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn resolve_live_title_prefers_untruncated_sidecar_over_pane_title() {
        let (_g, _, _tmp) = BaseGuard::ready();
        let dir = dir_guard::open_instance_dir("ts_pref").unwrap();
        dir_guard::write_atomic(dir.as_fd(), "title", "完整的会话标题不会被截断".as_bytes())
            .unwrap();

        let got = resolve_live_title(
            "ts_pref",
            Some("⡿⠋0✦ 完整的会话标题…"),
            "/Users/me/Works/demo",
        );
        assert_eq!(got.as_deref(), Some("完整的会话标题不会被截断"));

        // Without sidecar, falls back to prefix-stripped pane_title.
        let fallback = resolve_live_title(
            "ts_no_sidecar",
            Some("⡿⠋1✻ Fallback Title"),
            "/Users/me/Works/demo",
        );
        assert_eq!(fallback.as_deref(), Some("Fallback Title"));
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn collect_updates_respects_overwritability_and_noops_when_unchanged() {
        let (_g, _, _tmp) = BaseGuard::ready();
        let make_meta = |inst: &Instance, title: &str| {
            let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
            let meta = PaneMetadata {
                server: None,
                session_id: "$1".into(),
                pane_id: "%1".into(),
                session_kind: None,
                tool_owner: crate::tmux::ToolPaneOwner::Unmarked,
                pane_dead: false,
                pane_current_command: None,
                pane_start_command_is_protected: false,
                pane_pid: None,
                first_window: true,
                pane_title: Some(title.to_string()),
                window_activity: None,
                window_size: None,
            };
            (name, meta)
        };

        // 1. Default civilization name -> syncs
        let mut civ = Instance::new("Byzantines", "/Users/me/Works/demo");
        civ.source_profile = "default".into();
        civ.status = Status::Idle;
        civ.last_auto_title = None;

        // 2. Previously auto-synced title -> continues following title changes
        let mut auto = Instance::new("Old Auto Title", "/Users/me/Works/demo");
        auto.source_profile = "default".into();
        auto.status = Status::Running;
        auto.last_auto_title = Some("Old Auto Title".into());

        // 3. Manually renamed -> frozen
        let mut manual = Instance::new("My Custom Name", "/Users/me/Works/demo");
        manual.source_profile = "default".into();
        manual.status = Status::Idle;
        manual.last_auto_title = Some("Old Auto Title".into());

        // 4. Already matching live title -> no-op
        let mut same = Instance::new("Same Title", "/Users/me/Works/demo");
        same.source_profile = "default".into();
        same.status = Status::Idle;
        same.last_auto_title = Some("Same Title".into());

        let mut pm = HashMap::new();
        let (k1, v1) = make_meta(&civ, "⡿⠋0✦ First Real Title");
        let (k2, v2) = make_meta(&auto, "⠶⠶2✻ Renamed In Session");
        let (k3, v3) = make_meta(&manual, "⡿⠋0✻ Should Not Overwrite");
        let (k4, v4) = make_meta(&same, "⡿⠋1✻ Same Title");
        pm.insert(k1, v1);
        pm.insert(k2, v2);
        pm.insert(k3, v3);
        pm.insert(k4, v4);

        let updates = collect_live_title_updates_with(
            &[civ.clone(), auto.clone(), manual, same],
            Some(&pm),
            |_| true,
        );
        assert_eq!(
            updates,
            vec![
                LiveTitleUpdate {
                    profile: "default".into(),
                    instance_id: civ.id.clone(),
                    title: "First Real Title".into(),
                },
                LiveTitleUpdate {
                    profile: "default".into(),
                    instance_id: auto.id.clone(),
                    title: "Renamed In Session".into(),
                },
            ]
        );

        // Disabled via `session.sync_agent_title = false` -> no updates.
        let disabled = collect_live_title_updates_with(&[civ, auto], Some(&pm), |_| false);
        assert!(disabled.is_empty());
    }
}
