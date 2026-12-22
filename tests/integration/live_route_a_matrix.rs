//! Integration matrix for Route A (`client=tui` wire compatibility,
//! `LiveOwnerKind` mapping, `PassiveInput` control-sequence whitelist, and
//! cached config load scaling).

use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_of_empires::daemon::live::{
    is_allowed_passive_input, LiveCursor, LiveOwnerKind, LivePane0, LivePaneMeta,
    LiveServerMessage, MAX_PASSIVE_INPUT_BYTES,
};
use agent_of_empires::session::config::Config;
use serial_test::parallel;

#[test]
#[parallel]
fn wire_tui_meta_fields_omit_by_default_and_roundtrip_when_set() {
    let default_meta = LivePaneMeta::default();
    let encoded = serde_json::to_value(&default_meta).unwrap();
    assert!(encoded.get("cols").is_none());
    assert!(encoded.get("cursor_visible").is_none());
    assert!(encoded.get("mouse_all").is_none());

    let tui_meta = LivePaneMeta {
        rows: 40,
        history: 200,
        cursor: Some(LiveCursor { x: 10, y: 12 }),
        alt_screen: true,
        mouse: true,
        mouse_sgr: true,
        pane0: Some(LivePane0 {
            cols: 80,
            rows: 40,
            left: 0,
            top: 0,
        }),
        wrapped: vec![1, 5],
        cols: Some(160),
        cursor_visible: Some(false),
        mouse_all: Some(true),
    };
    let msg = LiveServerMessage::Frame {
        seq: 42,
        content: "hello\n".into(),
        meta: tui_meta,
    };
    let json = serde_json::to_string(&msg).unwrap();
    let parsed: LiveServerMessage = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, msg);
}

#[test]
#[parallel]
fn passive_input_whitelist_allows_mouse_and_page_keys_only() {
    let allowed: &[&[u8]] = &[
        b"\x1b[<64;10;20M",
        b"\x1b[<65;1;1M",
        b"\x1b[<64;42;17M\x1b[<64;42;17M\x1b[<64;42;17M",
        b"\x1b[<0;5;5M\x1b[<0;5;5m",
        b"\x1b[<1;1;1M\x1b[<2;10;20m",
        b"\x1b[<32;12;34M",
        b"\x1b[<35;12;34M",
        b"\x1b[M`!!",
        b"\x1b[M\x20\x21\x22",
        b"\x1b[5~",
        b"\x1b[6~",
        b"\x1b[5~\x1b[5~\x1b[6~",
        b"\x1b[<64;1;1M\x1b[5~",
    ];
    for payload in allowed {
        assert!(
            is_allowed_passive_input(payload),
            "expected allowed payload: {payload:?}"
        );
    }

    let oversized = vec![b'a'; MAX_PASSIVE_INPUT_BYTES + 1];
    let oversized_sgr = b"\x1b[<64;1;1M".repeat(410);
    assert!(oversized_sgr.len() > MAX_PASSIVE_INPUT_BYTES);

    let rejected: &[&[u8]] = &[
        b"",
        b"rm -rf\r",
        b"ls\n",
        b"\x03",
        b"\x1b[A",
        b"\x1b[<64;1;1Mrm -rf\r",
        b"\x1b[5~!",
        b"\x1b[<64;1;1",
        b"\x1b[<;1;1M",
        b"\x1b[<123456;1;1M",
        b"\x1b[<64;1;1X",
        b"\x1b[M`!",
        b"\x1b[M\x1f!!",
        b"\x1b[M!\x0a!",
        b"\x1b[7~",
        oversized.as_slice(),
        oversized_sgr.as_slice(),
    ];
    for payload in rejected {
        assert!(
            !is_allowed_passive_input(payload),
            "expected rejected payload: {payload:?}"
        );
    }
}

#[test]
#[parallel]
fn live_owner_kind_distinguishes_tui_web_and_unknown_ids() {
    assert_eq!(
        LiveOwnerKind::from_owner_id("tui-1"),
        Some(LiveOwnerKind::Tui)
    );
    assert_eq!(
        LiveOwnerKind::from_owner_id("tui-999-42"),
        Some(LiveOwnerKind::Tui)
    );
    assert_eq!(
        LiveOwnerKind::from_owner_id("live-0"),
        Some(LiveOwnerKind::Web)
    );
    assert_eq!(
        LiveOwnerKind::from_owner_id("live-12345"),
        Some(LiveOwnerKind::Web)
    );
    assert_eq!(LiveOwnerKind::from_owner_id("other-1"), None);
    assert_eq!(LiveOwnerKind::from_owner_id(""), None);
}

#[test]
#[parallel]
fn config_load_cached_or_warn_is_fast_under_sixty_session_burst() {
    let start = Instant::now();
    for _ in 0..60 {
        let _cfg = Config::load_cached_or_warn();
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "60x load_cached_or_warn took {elapsed:?}"
    );
}

#[test]
#[parallel]
fn config_load_cached_or_warn_parallel_threads_do_not_deadlock() {
    let start = Instant::now();
    let handles: Vec<_> = (0..16)
        .map(|_| {
            std::thread::spawn(|| {
                for _ in 0..25 {
                    let _ = Config::load_cached_or_warn();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("thread panicked");
    }
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
#[parallel]
fn live_ws_query_and_owner_ids_scale_across_sixty_sessions() {
    let ids: Vec<String> = (0..60).map(|i| format!("tui-{i}")).collect();
    let web_ids: Vec<String> = (0..60).map(|i| format!("live-{i}")).collect();
    let shared = Arc::new((ids, web_ids));
    let handles: Vec<_> = (0..10)
        .map(|chunk| {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                for i in (chunk * 6)..((chunk + 1) * 6) {
                    assert_eq!(
                        LiveOwnerKind::from_owner_id(&shared.0[i]),
                        Some(LiveOwnerKind::Tui)
                    );
                    assert_eq!(
                        LiveOwnerKind::from_owner_id(&shared.1[i]),
                        Some(LiveOwnerKind::Web)
                    );
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
}
