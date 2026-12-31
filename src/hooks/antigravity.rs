//! Antigravity (`agy`) global hooks config: named-hook map in
//! `~/.gemini/config/hooks.json` where AoE owns only the top-level `"aoe"` key.
//!
//! Each event maps to a flat array of command handlers:
//! ```json
//! {
//!   "aoe": {
//!     "SessionStart": [
//!       { "type": "command", "command": "...", "timeout": 5 }
//!     ]
//!   }
//! }
//! ```
//! Antigravity expects hook commands to write a valid JSON object (`{}`) to stdout.

use std::path::Path;

use anyhow::Result;
use serde_json::{Map, Value};

use crate::agents::ResolvedHookEvent;

use super::command::{hook_command_session_id, json_command_is_aoe, status_command_for_event};
use super::config_io::{
    log_installed, log_removed, log_unchanged, with_config_lock, with_config_lock_policy,
    SymlinkPolicy,
};
use super::HookInstallTarget;

const AOE_NAMED_HOOK_KEY: &str = "aoe";
const HOOK_TIMEOUT_SECS: u64 = 5;

fn parse_hooks_config(path: &Path, raw: &str) -> Map<String, Value> {
    serde_json::from_str(raw).unwrap_or_else(|error| {
        tracing::warn!(
            target: "hooks.install",
            path = %path.display(),
            %error,
            "antigravity hooks.json is not valid JSON; rewriting"
        );
        Map::new()
    })
}

/// Ensures an AoE hook command always emits `{}` on stdout (Antigravity's hook
/// protocol requires a valid JSON object on stdout) while preserving the
/// trailing `# aoe-hooks` sentinel so [`super::command::is_aoe_hook_command`]
/// still recognizes it.
fn ensure_json_stdout(cmd: String) -> String {
    if let Some(rest) = cmd.strip_prefix("sh -c '") {
        format!("sh -c 'printf \"{{}}\"; {rest}")
    } else {
        format!("sh -c 'printf \"{{}}\"; ({cmd}); exit 0 # aoe-hooks'")
    }
}

/// Install AoE hooks under the top-level `"aoe"` named-hook key in
/// `~/.gemini/config/hooks.json`, preserving all other top-level keys (such as
/// user hooks or `"zagy"`).
pub fn install_antigravity_hooks_with_events(
    hooks_path: &Path,
    target: HookInstallTarget,
    events: &[ResolvedHookEvent],
) -> Result<()> {
    if events.is_empty() && !hooks_path.exists() {
        return Ok(());
    }
    let policy = SymlinkPolicy::for_target(target);
    with_config_lock_policy(hooks_path, "json.lock", policy, || {
        let mut root = match policy.read(hooks_path)? {
            Some(raw) => parse_hooks_config(hooks_path, &raw),
            None => Map::new(),
        };
        let before = root.clone();

        let mut aoe_map = Map::new();
        for event in events {
            let identity = event
                .identity_field
                .map(|field| hook_command_session_id(target, field, event.publisher.as_deref()))
                .map(ensure_json_stdout);
            let status = event
                .status
                .map(|status| {
                    status_command_for_event(
                        status,
                        &event.waiting_tools,
                        target,
                        event.publisher.as_deref(),
                    )
                })
                .map(ensure_json_stdout);
            let handlers: Vec<Value> = identity
                .into_iter()
                .chain(status)
                .map(|command| {
                    serde_json::json!({
                        "type": "command",
                        "command": command,
                        "timeout": HOOK_TIMEOUT_SECS,
                    })
                })
                .collect();
            if !handlers.is_empty() {
                aoe_map.insert(event.name.clone(), Value::Array(handlers));
            }
        }

        if aoe_map.is_empty() {
            root.remove(AOE_NAMED_HOOK_KEY);
        } else {
            root.insert(AOE_NAMED_HOOK_KEY.to_string(), Value::Object(aoe_map));
        }

        if root == before {
            log_unchanged(hooks_path);
            return Ok(());
        }
        policy.write(
            hooks_path,
            serde_json::to_string_pretty(&Value::Object(root))?.as_bytes(),
        )?;
        log_installed(hooks_path);
        Ok(())
    })
}

/// Remove AoE's `"aoe"` named-hook block from `~/.gemini/config/hooks.json`,
/// preserving all other named-hook blocks. Deletes the file if nothing remains.
pub fn uninstall_antigravity_hooks(hooks_path: &Path) -> Result<bool> {
    if !hooks_path.exists() {
        return Ok(false);
    }
    with_config_lock(hooks_path, "json.lock", || {
        let raw = std::fs::read_to_string(hooks_path)?;
        let mut root = parse_hooks_config(hooks_path, &raw);
        let Some(aoe_val) = root.get(AOE_NAMED_HOOK_KEY) else {
            return Ok(false);
        };
        if !named_block_has_aoe_command(aoe_val) {
            return Ok(false);
        }
        root.remove(AOE_NAMED_HOOK_KEY);

        if root.is_empty() {
            std::fs::remove_file(hooks_path)?;
        } else {
            crate::session::atomic_write(
                hooks_path,
                serde_json::to_string_pretty(&Value::Object(root))?.as_bytes(),
            )?;
        }
        log_removed(hooks_path);
        Ok(true)
    })
}

/// Whether an Antigravity `hooks.json` document contains an AoE-managed hook.
pub(super) fn antigravity_hooks_has_aoe_marker(content: &str) -> bool {
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(content) else {
        return false;
    };
    root.values().any(named_block_has_aoe_command)
}

fn named_block_has_aoe_command(block: &Value) -> bool {
    let Some(events) = block.as_object() else {
        return false;
    };
    events.values().any(|handlers| {
        handlers
            .as_array()
            .is_some_and(|arr| arr.iter().any(json_command_is_aoe))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::command::is_aoe_hook_command;
    use crate::hooks::test_support::{agent_events, read_json};
    use tempfile::TempDir;

    fn install(path: &Path) {
        install_antigravity_hooks_with_events(
            path,
            HookInstallTarget::Host,
            &agent_events("antigravity", &[]),
        )
        .unwrap();
    }

    #[test]
    fn antigravity_install_preserves_other_named_hooks_and_uninstalls_cleanly() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("hooks.json");
        std::fs::write(
            &path,
            r#"{"zagy":{"PreInvocation":[{"type":"command","command":"python3 zagy.py","timeout":5}]}}"#,
        )
        .unwrap();

        install(&path);
        let config = read_json(&path);
        assert_eq!(
            config["zagy"]["PreInvocation"][0]["command"],
            "python3 zagy.py"
        );
        for event in agent_events("antigravity", &[]) {
            let handlers = config["aoe"][event.name.as_str()].as_array().unwrap();
            assert_eq!(handlers.len(), 2, "{}", event.name);
            for handler in handlers {
                assert_eq!(handler["type"], "command");
                assert_eq!(handler["timeout"], HOOK_TIMEOUT_SECS);
                let cmd = handler["command"].as_str().unwrap();
                assert!(is_aoe_hook_command(cmd), "must carry aoe marker: {cmd}");
                assert!(
                    cmd.contains("printf \"{}\""),
                    "must emit JSON stdout: {cmd}"
                );
            }
        }
        assert!(antigravity_hooks_has_aoe_marker(
            &std::fs::read_to_string(&path).unwrap()
        ));

        assert!(uninstall_antigravity_hooks(&path).unwrap());
        let after = read_json(&path);
        assert!(after.get("aoe").is_none());
        assert_eq!(
            after["zagy"]["PreInvocation"][0]["command"],
            "python3 zagy.py"
        );
        assert!(!antigravity_hooks_has_aoe_marker(
            &std::fs::read_to_string(&path).unwrap()
        ));
    }

    #[test]
    fn antigravity_uninstall_deletes_file_when_only_aoe_existed() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("hooks.json");
        assert!(!uninstall_antigravity_hooks(&path).unwrap());

        install(&path);
        assert!(path.exists());
        assert!(uninstall_antigravity_hooks(&path).unwrap());
        assert!(!path.exists());
    }

    #[test]
    fn antigravity_hook_command_prints_valid_json_when_outside_aoe() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("hooks.json");
        install(&path);
        let config = read_json(&path);
        let cmd = config["aoe"]["SessionStart"][0]["command"]
            .as_str()
            .unwrap();
        let output = std::process::Command::new("sh")
            .args(["-c", cmd])
            .env_remove("AOE_INSTANCE_ID")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "{}");
    }

    #[test]
    fn antigravity_status_hooks_bind_publisher_and_conversation_id() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("hooks.json");
        install(&path);
        let config = read_json(&path);
        let status_cmd = config["aoe"]["Stop"][1]["command"].as_str().unwrap();
        assert!(
            status_cmd.contains("[ \"$AOE_AGENT_BIN\" = agy ]"),
            "status hook must guard AOE_AGENT_BIN: {status_cmd}"
        );
        assert!(
            status_cmd.contains("[ \"$AOE_AGENT_BIN\" = antigravity ]"),
            "status hook must accept antigravity binary name: {status_cmd}"
        );
        assert!(
            status_cmd.contains("conversationId"),
            "status hook must bind to coordinator conversationId: {status_cmd}"
        );
    }
}
