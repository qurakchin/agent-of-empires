//! E2E for Route A TUI live behavior over a real `aoe serve` + `aoe` TUI + `tmux`:
//! 1. Passive preview holds a daemon-owned VT pipe (`@aoe_vt_owner`) with no size lock.
//! 2. Forwarding SGR mouse wheel events over the preview drives the alt-screen app
//!    via `passive_input` without claiming `@aoe_size_owner`.
//! 3. Entering live-send claims `tui-*`, forwards typing, and exiting releases the
//!    size lock while keeping the daemon VT pipe intact.
//! 4. Switching `SessionA -> SessionB -> SessionA` within the warm TTL reuses the
//!    exact same `@aoe_vt_owner` pipe with zero cold re-arm.

use serial_test::parallel;
use std::process::Command;
use std::time::Duration;

use crate::harness::{app_dir_in, require_tmux, TuiTestHarness};

fn write_live_send_config(h: &TuiTestHarness) {
    let config_dir = app_dir_in(h.home_path());
    let config_content = format!(
        r#"[updates]
update_check_mode = "off"

[app_state]
has_seen_welcome = true
has_responded_to_telemetry = true
last_seen_version = "{version}"
has_acknowledged_agent_hooks = true

[session]
default_attach_mode = "live_send"
default_tool = "fake-agent"

{systemd_off}"#,
        version = env!("CARGO_PKG_VERSION"),
        systemd_off = crate::harness::SYSTEMD_OFF,
    );
    std::fs::write(config_dir.join("config.toml"), config_content).expect("write live-send config");
}

fn tmux_supports_vt_pipe() -> bool {
    let output = Command::new("tmux").arg("-V").output().expect("tmux -V");
    output.status.success()
        && agent_of_empires::tmux::tmux_pipe_version_supported(&String::from_utf8_lossy(
            &output.stdout,
        ))
}

fn list_sessions_on(socket: &std::path::Path) -> Vec<String> {
    let output = Command::new("tmux")
        .arg("-S")
        .arg(socket)
        .args(["list-sessions", "-F", "#{session_name}"])
        .output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(String::from)
            .collect(),
        _ => Vec::new(),
    }
}

fn show_option(socket: &std::path::Path, session: &str, opt: &str) -> String {
    let out = Command::new("tmux")
        .arg("-S")
        .arg(socket)
        .args(["show-options", "-qv", "-t", session, opt])
        .output()
        .expect("tmux show-options");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn send_raw_hex(socket: &std::path::Path, target: &str, bytes: &[u8]) {
    let hex_args: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let status = Command::new("tmux")
        .arg("-S")
        .arg(socket)
        .args(["send-keys", "-t", target, "-H"])
        .args(&hex_args)
        .status()
        .expect("tmux send-keys -H");
    assert!(status.success(), "tmux send-keys -H failed");
}

const FAKE_SGR_AGENT: &str = r#"#!/usr/bin/env python3
import os, re, select, sys, termios, tty

fd = sys.stdin.fileno()
old = termios.tcgetattr(fd)
wheel_up = 0
wheel_dn = 0
typed = ""

def render():
    sys.stdout.write(f"\x1b[2J\x1b[HREADY\r\nWHEEL_UP={wheel_up}\r\nWHEEL_DN={wheel_dn}\r\nTYPED={typed}\r\n")
    sys.stdout.flush()

try:
    tty.setraw(fd)
    sys.stdout.write("\x1b[?1049h\x1b[?1000h\x1b[?1006h")
    sys.stdout.flush()
    render()
    buf = ""
    while True:
        r, _, _ = select.select([fd], [], [], 0.2)
        if not r:
            continue
        chunk = os.read(fd, 4096)
        if not chunk:
            break
        buf += chunk.decode("utf-8", errors="ignore")
        changed = False
        while True:
            m = re.search(r"\x1b\[<(\d+);(\d+);(\d+)([Mm])", buf)
            if not m:
                break
            code = int(m.group(1))
            if code == 64:
                wheel_up += 1
                changed = True
            elif code == 65:
                wheel_dn += 1
                changed = True
            buf = buf[:m.start()] + buf[m.end():]
        # Strip any leftover incomplete escape sequence prefix while keeping plain text
        esc_idx = buf.find("\x1b")
        plain = buf if esc_idx == -1 else buf[:esc_idx]
        if plain:
            for ch in plain:
                if ch.isprintable():
                    typed += ch
                    changed = True
            buf = "" if esc_idx == -1 else buf[esc_idx:]
        if changed:
            render()
finally:
    sys.stdout.write("\x1b[?1006l\x1b[?1000l\x1b[?1049l")
    sys.stdout.flush()
    termios.tcsetattr(fd, termios.TCSADRAIN, old)
"#;

#[test]
#[parallel]
fn test_route_a_tui_passive_wheel_live_typing_and_warm_switch() {
    require_tmux!();
    if !tmux_supports_vt_pipe() {
        eprintln!("Skipping test: tmux 3.4+ required for a VT pipe");
        return;
    }

    let mut h = TuiTestHarness::new("route_a_tui");
    write_live_send_config(&h);
    let bin = h.install_path_command("fake-agent");
    let script_path = bin.join("fake-agent");
    std::fs::write(&script_path, FAKE_SGR_AGENT).expect("write fake-sgr-agent");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake-sgr-agent");
    }

    let project = h.project_path();
    for title in ["SessionA", "SessionB"] {
        let add = h.run_cli(&["add", project.to_str().unwrap(), "-t", title]);
        assert!(
            add.status.success(),
            "aoe add {title} failed: {}",
            String::from_utf8_lossy(&add.stderr)
        );
    }

    const STARTUP: Duration = Duration::from_secs(30);
    h.spawn_tui();
    let runtime_state = h.home_path().join("runtime-state");
    crate::harness::wait_until(
        STARTUP,
        Duration::from_millis(100),
        || match std::fs::read_to_string(&runtime_state) {
            Ok(state) if state == "ready" => Ok(()),
            last => Err(format!("runtime-state is {last:?}")),
        },
    );
    h.wait_for_timeout("SessionA", STARTUP);
    // Start both sessions cleanly (aoe add creates sessions Stopped by default).
    let socket = h.home_path().join("tmux.sock");
    let tui_session = list_sessions_on(&socket)
        .into_iter()
        .find(|n| n.starts_with("aoe_e2e_"))
        .expect("tui tmux session exists");
    // SessionB is sorted first in custom order; start it, exit live-send, then start SessionA.
    h.send_keys("Enter");
    h.wait_for_timeout("LIVE", STARTUP);
    h.wait_for_timeout("READY", STARTUP);
    send_raw_hex(&socket, &tui_session, b"\x11");
    crate::harness::wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
        if !h.capture_screen().contains("LIVE") {
            Ok(())
        } else {
            Err("still in LIVE mode after Ctrl+Q".to_string())
        }
    });
    h.send_keys("Down");
    h.wait_for_timeout("Stopped", STARTUP);
    h.send_keys("Enter");
    h.wait_for_timeout("LIVE", STARTUP);
    h.wait_for_timeout("READY", STARTUP);
    send_raw_hex(&socket, &tui_session, b"\x11");
    crate::harness::wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
        if !h.capture_screen().contains("LIVE") {
            Ok(())
        } else {
            Err("still in LIVE mode after exiting SessionA".to_string())
        }
    });

    let rows: Vec<serde_json::Value> =
        serde_json::from_str(&h.run_cli_ok(&["list", "--json"])).expect("list json");
    let id_a = rows
        .iter()
        .find(|r| r["title"] == "SessionA")
        .and_then(|r| r["id"].as_str())
        .expect("SessionA id");
    let id_b = rows
        .iter()
        .find(|r| r["title"] == "SessionB")
        .and_then(|r| r["id"].as_str())
        .expect("SessionB id");
    let agent_a = agent_of_empires::tmux::Session::resolve_name(id_a, "SessionA");
    let agent_b = agent_of_empires::tmux::Session::resolve_name(id_b, "SessionB");
    let all_sessions = list_sessions_on(&socket);
    assert!(
        all_sessions.contains(&agent_a),
        "expected {agent_a} in {all_sessions:?}"
    );
    assert!(
        all_sessions.contains(&agent_b),
        "expected {agent_b} in {all_sessions:?}"
    );
    assert_ne!(
        agent_a, agent_b,
        "SessionA and SessionB must map to distinct tmux sessions"
    );

    // 1. Wait for passive preview on SessionA to settle with a daemon VT pipe and no size lock.
    let initial_pipe = crate::harness::wait_until(STARTUP, Duration::from_millis(50), || {
        let owner = show_option(&socket, &agent_a, "@aoe_vt_owner");
        if owner.is_empty() {
            Err("SessionA never got a daemon VT pipe".to_string())
        } else {
            Ok(owner)
        }
    });
    crate::harness::wait_until(Duration::from_secs(5), Duration::from_millis(50), || {
        let owner = show_option(&socket, &agent_a, "@aoe_size_owner");
        if owner.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "passive preview must release @aoe_size_owner, got {owner:?}"
            ))
        }
    });

    // 2. Passive SGR wheel over the right-hand preview pane (x=90, y=12 in 100x30 harness).
    // Retry until the passive daemon live stream has published its first frame with
    // mouse_tracking=true (checking @aoe_vt_owner alone can race ahead of the first frame).
    crate::harness::wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
        send_raw_hex(&socket, &tui_session, b"\x1b[<64;90;12M");
        std::thread::sleep(Duration::from_millis(100));
        let s = h.capture_screen();
        let n = s
            .lines()
            .find_map(|l| l.split_once("WHEEL_UP=").map(|(_, rest)| rest))
            .and_then(|v| {
                let digits: String = v.chars().take_while(|c| c.is_ascii_digit()).collect();
                digits.parse::<u32>().ok()
            });
        match n {
            Some(n) if n > 0 => Ok(()),
            other => Err(format!("WHEEL_UP={other:?}\n{s}")),
        }
    });
    assert!(
        show_option(&socket, &agent_a, "@aoe_size_owner").is_empty(),
        "passive wheel must not steal @aoe_size_owner"
    );

    // 3. Enter live-send, type text, exit live-send.
    h.send_keys("Enter");
    h.wait_for_timeout("LIVE", STARTUP);
    crate::harness::wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
        let owner = show_option(&socket, &agent_a, "@aoe_size_owner");
        if owner.starts_with("tui-") {
            Ok(())
        } else {
            Err(format!("expected tui-* size owner, got {owner:?}"))
        }
    });
    h.send_keys("hello_route_a");
    h.wait_for_timeout("TYPED=hello_route_a", Duration::from_secs(10));
    // Default live-send exit chord is Ctrl+Q (0x11).
    send_raw_hex(&socket, &tui_session, b"\x11");
    crate::harness::wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
        let owner = show_option(&socket, &agent_a, "@aoe_size_owner");
        if owner.is_empty() {
            Ok(())
        } else {
            Err(format!("expected @aoe_size_owner released, got {owner:?}"))
        }
    });
    assert_eq!(
        show_option(&socket, &agent_a, "@aoe_vt_owner"),
        initial_pipe,
        "daemon VT pipe must stay intact after exiting live-send"
    );

    // 4. Switch A -> B -> A within the 12s warm TTL: pipe must stay identical.
    // SessionB is row 0 (above SessionA at row 1).
    h.send_keys("Up");
    crate::harness::wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
        if h.capture_screen().contains("WHEEL_UP=0") {
            Ok(())
        } else {
            Err("expected preview to switch to SessionB (WHEEL_UP=0)".to_string())
        }
    });
    std::thread::sleep(Duration::from_millis(500));
    h.send_keys("Down");
    h.wait_for_timeout("TYPED=hello_route_a", Duration::from_secs(10));
    assert_eq!(
        show_option(&socket, &agent_a, "@aoe_vt_owner"),
        initial_pipe,
        "A -> B -> A within warm TTL must reuse the same daemon VT pipe"
    );
}
