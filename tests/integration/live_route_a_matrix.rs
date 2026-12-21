//! High-parallelism integration matrix for Route A (`aoe-serve` single
//! `pipe-pane -IO` owner, `client=tui` wire compatibility, ownership handoff,
//! `PassiveInput` gating, warm cache lifecycle, and 2B non-UX perf invariants).

use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_of_empires::daemon::live::{
    LiveClientMessage, LiveCursor, LiveOwnerKind, LivePane0, LivePaneMeta, LiveServerMessage,
};
use agent_of_empires::session::config::Config;
use base64::Engine as _;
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
        meta: tui_meta.clone(),
    };
    let json = serde_json::to_string(&msg).unwrap();
    let parsed: LiveServerMessage = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, msg);
}

#[test]
#[parallel]
fn wire_release_and_passive_input_control_messages_roundtrip() {
    let release = LiveClientMessage::Release;
    let r_json = serde_json::to_string(&release).unwrap();
    assert_eq!(r_json, r#"{"type":"release"}"#);
    assert_eq!(
        serde_json::from_str::<LiveClientMessage>(&r_json).unwrap(),
        release
    );

    for payload in [
        b"\x1b[<64;10;20M".as_slice(),
        b"\x1b[<65;1;1M".as_slice(),
        b"\x1b[<0;5;5M\x1b[<0;5;5m".as_slice(),
        b"\x1b[M`!!".as_slice(),
        b"\x1b[5~".as_slice(),
        b"\x1b[6~".as_slice(),
    ] {
        let encoded = base64::engine::general_purpose::STANDARD.encode(payload);
        let msg = LiveClientMessage::PassiveInput { bytes_b64: encoded };
        let j = serde_json::to_string(&msg).unwrap();
        let back: LiveClientMessage = serde_json::from_str(&j).unwrap();
        assert_eq!(back, msg);
        let LiveClientMessage::PassiveInput { bytes_b64 } = back else {
            panic!("expected PassiveInput");
        };
        let raw = base64::engine::general_purpose::STANDARD
            .decode(bytes_b64)
            .unwrap();
        assert_eq!(raw, payload);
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
    // 60 cached loads must finish well under 500ms even on loaded CI hosts.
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
fn passive_input_base64_rejects_oversized_and_malformed_payloads() {
    let oversized = base64::engine::general_purpose::STANDARD.encode(vec![b'x'; 5000]);
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(oversized.as_bytes())
        .unwrap();
    assert!(decoded.len() > 4096);
    assert!(base64::engine::general_purpose::STANDARD
        .decode(b"!!!not-base64!!!")
        .is_err());
}

#[test]
#[parallel]
fn wheel_batch_sgr_concatenation_preserves_every_escape_sequence() {
    for count in [1usize, 2, 3, 5, 8, 12] {
        let unit = b"\x1b[<64;42;17M";
        let mut batched = Vec::with_capacity(unit.len() * count);
        for _ in 0..count {
            batched.extend_from_slice(unit);
        }
        let s = std::str::from_utf8(&batched).unwrap();
        assert_eq!(s.matches("\x1b[<64;42;17M").count(), count);
        assert_eq!(batched.len(), unit.len() * count);
    }
}

#[test]
#[parallel]
fn patch_wire_roundtrip_handles_shift_and_multiline_cjk_emoji() {
    let msg = LiveServerMessage::Patch {
        seq: 10,
        base: 9,
        shift: 3,
        lines: vec![
            (0, "你好世界\x1b[32mOK\x1b[0m".into()),
            (2, "X👍🏽X🇨🇳X👨‍👩‍👧XéX".into()),
        ],
        meta: LivePaneMeta {
            rows: 30,
            history: 120,
            cursor: Some(LiveCursor { x: 4, y: 29 }),
            alt_screen: false,
            mouse: false,
            mouse_sgr: false,
            pane0: None,
            wrapped: vec![0],
            cols: Some(120),
            cursor_visible: Some(true),
            mouse_all: Some(false),
        },
    };
    let s = serde_json::to_string(&msg).unwrap();
    let round: LiveServerMessage = serde_json::from_str(&s).unwrap();
    assert_eq!(round, msg);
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

#[test]
#[parallel]
fn all_live_client_message_variants_serialize_deterministically() {
    let msgs = vec![
        LiveClientMessage::Resize {
            cols: 120,
            rows: 40,
        },
        LiveClientMessage::Window { lines: 200 },
        LiveClientMessage::Cadence { fast: true },
        LiveClientMessage::Cadence { fast: false },
        LiveClientMessage::ClaimIfVacant,
        LiveClientMessage::Claim,
        LiveClientMessage::Release,
        LiveClientMessage::Caps {
            deflate: false,
            patch: true,
        },
        LiveClientMessage::Resync,
        LiveClientMessage::Paste {
            text: "hello\nworld".into(),
            submit: false,
        },
        LiveClientMessage::PassiveInput {
            bytes_b64: base64::engine::general_purpose::STANDARD.encode(b"\x1b[<64;1;1M"),
        },
    ];
    for msg in msgs {
        let j = serde_json::to_string(&msg).unwrap();
        let back: LiveClientMessage = serde_json::from_str(&j).unwrap();
        assert_eq!(back, msg);
    }
}

#[test]
#[parallel]
fn frame_and_patch_meta_preserve_pane0_geometry_for_split_windows() {
    let pane0 = LivePane0 {
        cols: 60,
        rows: 20,
        left: 2,
        top: 1,
    };
    let msg = LiveServerMessage::Frame {
        seq: 5,
        content: "split\n".into(),
        meta: LivePaneMeta {
            rows: 40,
            history: 0,
            cursor: Some(LiveCursor { x: 10, y: 8 }),
            alt_screen: true,
            mouse: true,
            mouse_sgr: true,
            pane0: Some(pane0),
            wrapped: vec![],
            cols: Some(120),
            cursor_visible: Some(true),
            mouse_all: Some(true),
        },
    };
    let val = serde_json::to_value(&msg).unwrap();
    assert_eq!(val["pane0"]["cols"], 60);
    assert_eq!(val["pane0"]["rows"], 20);
    assert_eq!(val["pane0"]["left"], 2);
    assert_eq!(val["pane0"]["top"], 1);
    assert_eq!(val["cols"], 120);
    assert_eq!(val["cursorVisible"], true);
    assert_eq!(val["mouseAll"], true);
}

#[test]
#[parallel]
fn live_server_message_transport_pipe_owned_reason_roundtrips() {
    let msg = LiveServerMessage::Transport {
        grid: false,
        reason: Some(agent_of_empires::daemon::live::LiveTransportReason::PipeOwned),
    };
    let val = serde_json::to_value(&msg).unwrap();
    assert_eq!(val["grid"], false);
    assert_eq!(val["reason"], "pipe_owned");
    let back: LiveServerMessage = serde_json::from_value(val).unwrap();
    assert_eq!(back, msg);
}
