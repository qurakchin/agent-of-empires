//! TUI client for the daemon's `/sessions/{id}/live-ws?client=tui` stream.
//!
//! When the local daemon (`api.sock`) is connected, the TUI subscribes here
//! instead of arming its own `tmux pipe-pane`. Both the TUI and every browser
//! tab then read from `aoe-serve`'s single on-demand `VtChannel` with zero
//! cross-process `@aoe_vt_owner` contention, zero local `aoe __vt-pipe`
//! processes, and zero-fork passive mouse/wheel forwarding.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_util::sync::CancellationToken;

use crate::daemon::live::{LiveClientMessage, LiveOwnerKind, LivePaneMeta, LiveServerMessage};
use crate::daemon::websocket::{connect, NativeSocket};
use crate::daemon::DaemonEndpoint;
use crate::tmux::PaneCursor;

/// Timeout before retrying daemon WS after a transient disconnect or failure.
pub(super) const RECONNECT_BACKOFF: Duration = Duration::from_secs(3);
/// Bound for individual WebSocket frame writes so a stalled daemon cannot wedge the worker.
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(2);
/// Bound for graceful WebSocket close handshakes.
const WS_CLOSE_TIMEOUT: Duration = Duration::from_millis(500);
/// Bound for inactivity on the incoming WebSocket stream (2.5x server PING_INTERVAL of 30s).
const WS_READ_TIMEOUT: Duration = Duration::from_secs(75);

fn daemon_live_runtime() -> Option<&'static tokio::runtime::Runtime> {
    static RT: std::sync::OnceLock<Option<tokio::runtime::Runtime>> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("aoe-daemon-live")
            .enable_all()
            .build()
            .ok()
    })
    .as_ref()
}

/// Monotonic per-process counter giving every daemon live WS connection a distinct `tui-*` id.
static DAEMON_LIVE_OWNER_COUNTER: AtomicU64 = AtomicU64::new(1);

fn next_daemon_live_owner_id() -> String {
    format!(
        "tui-{}-ws-{}",
        std::process::id(),
        DAEMON_LIVE_OWNER_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Commands sent from TUI threads to the daemon live WebSocket task.
#[derive(Debug)]
enum DaemonLiveCmd {
    SetWindow(usize),
    SetCadence(bool),
    ClaimAndResize { cols: u16, rows: u16 },
    ClaimIfVacantAndResize { cols: u16, rows: u16 },
    Resize { cols: u16, rows: u16 },
    Release,
    InputBytes(Vec<u8>),
    Paste { text: String, submit: bool },
    PassiveInput(Vec<u8>),
    Stop,
}

/// Sink for frames, clipboard updates, and liveness checks published by the stream.
pub(super) struct StreamSink {
    pub(super) on_frame: Box<dyn FnMut(String, Option<PaneCursor>, usize) + Send + 'static>,
    pub(super) on_clipboard: Box<dyn FnMut(String) + Send + 'static>,
    pub(super) is_current: Box<dyn Fn() -> bool + Send + 'static>,
    /// Invoked once when the stream exits (after `failed` is set to `true`) so the
    /// capture worker wakes immediately instead of waiting out its idle sleep.
    pub(super) on_exit: Option<Box<dyn FnOnce() + Send + 'static>>,
}

/// Cloneable handle to an active or connecting daemon live stream.
#[derive(Clone)]
pub(super) struct DaemonLiveHandle {
    session_id: Arc<str>,
    owner_id: Arc<str>,
    cmd_tx: mpsc::UnboundedSender<DaemonLiveCmd>,
    connected: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    is_owner: Arc<AtomicBool>,
    pending_claim: Arc<AtomicBool>,
    #[allow(dead_code)]
    transport_grid: Arc<AtomicBool>,
    owner_lost: Arc<Mutex<Option<Option<LiveOwnerKind>>>>,
    #[allow(dead_code)]
    last_seq: Arc<AtomicU64>,
    #[allow(dead_code)]
    last_cursor: Arc<Mutex<Option<PaneCursor>>>,
    releasing: Arc<AtomicBool>,
    stop_token: CancellationToken,
    #[cfg(test)]
    fail_after_input_sends: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

impl DaemonLiveHandle {
    pub(super) fn session_id(&self) -> &str {
        &self.session_id
    }

    pub(super) fn owner_id(&self) -> &str {
        &self.owner_id
    }

    pub(super) fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed) && !self.failed.load(Ordering::Relaxed)
    }

    pub(super) fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    pub(super) fn same_stream(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.connected, &other.connected)
    }

    #[cfg(test)]
    pub(super) fn mock_connected_for_test() -> (Self, impl FnMut() -> Vec<String> + Send + 'static)
    {
        Self::mock_connected_for_session_for_test("mock-session")
    }

    #[cfg(test)]
    pub(super) fn mock_connected_for_session_for_test(
        session_id: &str,
    ) -> (Self, impl FnMut() -> Vec<String> + Send + 'static) {
        Self::mock_connected_with_owner_for_test(session_id, &next_daemon_live_owner_id())
    }

    #[cfg(test)]
    pub(super) fn mock_connected_with_owner_for_test(
        session_id: &str,
        owner_id: &str,
    ) -> (Self, impl FnMut() -> Vec<String> + Send + 'static) {
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let handle = Self {
            session_id: Arc::from(session_id),
            owner_id: Arc::from(owner_id),
            cmd_tx,
            connected: Arc::new(AtomicBool::new(true)),
            failed: Arc::new(AtomicBool::new(false)),
            is_owner: Arc::new(AtomicBool::new(false)),
            pending_claim: Arc::new(AtomicBool::new(false)),
            transport_grid: Arc::new(AtomicBool::new(false)),
            owner_lost: Arc::new(Mutex::new(None)),
            last_seq: Arc::new(AtomicU64::new(0)),
            last_cursor: Arc::new(Mutex::new(None)),
            releasing: Arc::new(AtomicBool::new(false)),
            stop_token: CancellationToken::new(),
            fail_after_input_sends: None,
        };
        let drain = move || {
            let mut out = Vec::new();
            while let Ok(cmd) = cmd_rx.try_recv() {
                out.push(format!("{cmd:?}"));
            }
            out
        };
        (handle, drain)
    }

    #[cfg(test)]
    pub(super) fn mock_connected_fail_after_input_sends_for_test(
        session_id: &str,
        succeed_count: usize,
    ) -> (Self, impl FnMut() -> Vec<String> + Send + 'static) {
        let (mut handle, drain) = Self::mock_connected_for_session_for_test(session_id);
        handle.fail_after_input_sends =
            Some(Arc::new(std::sync::atomic::AtomicUsize::new(succeed_count)));
        (handle, drain)
    }

    #[cfg(test)]
    pub(super) fn is_owner(&self) -> bool {
        self.is_owner.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn transport_grid(&self) -> bool {
        self.transport_grid.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn last_seq(&self) -> u64 {
        self.last_seq.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn last_cursor(&self) -> Option<PaneCursor> {
        *self
            .last_cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Returns `Some(kind_opt)` once when ownership was lost externally (not via `release()`).
    pub(super) fn take_owner_lost(&self) -> Option<Option<LiveOwnerKind>> {
        self.owner_lost
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    pub(super) fn set_window(&self, lines: usize) {
        if !self.is_failed() {
            let _ = self.cmd_tx.send(DaemonLiveCmd::SetWindow(lines));
        }
    }

    pub(super) fn set_cadence(&self, fast: bool) {
        if !self.is_failed() {
            let _ = self.cmd_tx.send(DaemonLiveCmd::SetCadence(fast));
        }
    }

    pub(super) fn claim_and_resize(&self, cols: u16, rows: u16) -> bool {
        if !self.is_connected() {
            return false;
        }
        // Clear any stale release marker so a subsequent external takeover
        // (`is_owner: false`) for this new claim is never swallowed.
        self.releasing.store(false, Ordering::Relaxed);
        self.pending_claim.store(false, Ordering::Relaxed);
        let _ = self
            .owner_lost
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        self.cmd_tx
            .send(DaemonLiveCmd::ClaimAndResize { cols, rows })
            .is_ok()
    }

    /// Non-stealing claim (optionally resizing when `cols`/`rows` are non-zero).
    /// Sends `ClaimIfVacant` or `Resize`, so an active third-party owner keeps the lock.
    pub(super) fn claim_if_vacant_and_resize(&self, cols: u16, rows: u16) -> bool {
        if !self.is_connected() {
            return false;
        }
        self.releasing.store(false, Ordering::Relaxed);
        let _ = self
            .owner_lost
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        self.cmd_tx
            .send(DaemonLiveCmd::ClaimIfVacantAndResize { cols, rows })
            .is_ok()
    }

    pub(super) fn resize(&self, cols: u16, rows: u16) -> bool {
        if !self.is_connected() {
            return false;
        }
        self.cmd_tx
            .send(DaemonLiveCmd::Resize { cols, rows })
            .is_ok()
    }

    pub(super) fn release(&self) -> bool {
        if self.is_failed() {
            return false;
        }
        self.releasing.store(true, Ordering::Relaxed);
        self.is_owner.store(false, Ordering::Relaxed);
        self.cmd_tx.send(DaemonLiveCmd::Release).is_ok()
    }

    pub(super) fn send_input(&self, bytes: Vec<u8>) -> bool {
        if !self.is_connected() || bytes.is_empty() {
            return false;
        }
        #[cfg(test)]
        if let Some(rem) = &self.fail_after_input_sends {
            // `try_update` needs Rust 1.99, newer than the MSRV (1.95) and the Nix toolchain.
            #[allow(deprecated)]
            let prev = rem.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n > 0).then(|| n - 1)
            });
            if prev.is_err() {
                self.stop();
                return false;
            }
        }
        self.cmd_tx.send(DaemonLiveCmd::InputBytes(bytes)).is_ok()
    }

    pub(super) fn send_paste(&self, text: String, submit: bool) -> bool {
        if !self.is_connected() || text.is_empty() {
            return false;
        }
        self.cmd_tx
            .send(DaemonLiveCmd::Paste { text, submit })
            .is_ok()
    }

    /// Forward passive wheel/hover/click/PageUp/PageDown bytes without stealing `size_owner`.
    pub(super) fn send_passive_input(&self, bytes: Vec<u8>) -> bool {
        if !self.is_connected() || bytes.is_empty() {
            return false;
        }
        self.cmd_tx.send(DaemonLiveCmd::PassiveInput(bytes)).is_ok()
    }

    pub(super) fn stop(&self) {
        self.failed.store(true, Ordering::Relaxed);
        self.connected.store(false, Ordering::Relaxed);
        self.is_owner.store(false, Ordering::Relaxed);
        self.pending_claim.store(false, Ordering::Relaxed);
        self.releasing.store(false, Ordering::Relaxed);
        self.stop_token.cancel();
        let _ = self.cmd_tx.send(DaemonLiveCmd::Stop);
    }
}

/// Spawn a daemon live WS client on the shared background Tokio runtime.
#[cfg(test)]
pub(super) fn spawn_daemon_live(
    endpoint: DaemonEndpoint,
    session_id: String,
    initial_lines: usize,
    initial_fast: bool,
    sink: StreamSink,
) -> DaemonLiveHandle {
    spawn_daemon_live_with_handoff(
        endpoint,
        session_id,
        initial_lines,
        initial_fast,
        None,
        sink,
    )
}

/// Spawn a daemon live WS client that optionally hands off ownership from a previous
/// local `tui-*` WS connection id via a one-shot server CAS.
pub(super) fn spawn_daemon_live_with_handoff(
    endpoint: DaemonEndpoint,
    session_id: String,
    initial_lines: usize,
    initial_fast: bool,
    handoff_from: Option<String>,
    sink: StreamSink,
) -> DaemonLiveHandle {
    spawn_daemon_live_with_read_timeout_and_handoff(
        endpoint,
        session_id,
        initial_lines,
        initial_fast,
        handoff_from,
        sink,
        WS_READ_TIMEOUT,
    )
}

#[cfg(test)]
fn spawn_daemon_live_with_read_timeout(
    endpoint: DaemonEndpoint,
    session_id: String,
    initial_lines: usize,
    initial_fast: bool,
    sink: StreamSink,
    read_timeout: Duration,
) -> DaemonLiveHandle {
    spawn_daemon_live_with_read_timeout_and_handoff(
        endpoint,
        session_id,
        initial_lines,
        initial_fast,
        None,
        sink,
        read_timeout,
    )
}

fn spawn_daemon_live_with_read_timeout_and_handoff(
    endpoint: DaemonEndpoint,
    session_id: String,
    initial_lines: usize,
    initial_fast: bool,
    handoff_from: Option<String>,
    sink: StreamSink,
    read_timeout: Duration,
) -> DaemonLiveHandle {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let owner_id = next_daemon_live_owner_id();
    let connected = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(AtomicBool::new(false));
    let is_owner = Arc::new(AtomicBool::new(false));
    let pending_claim = Arc::new(AtomicBool::new(false));
    let transport_grid = Arc::new(AtomicBool::new(false));
    let owner_lost = Arc::new(Mutex::new(None));
    let last_seq = Arc::new(AtomicU64::new(0));
    let last_cursor = Arc::new(Mutex::new(None));
    let releasing = Arc::new(AtomicBool::new(false));
    let stop_token = CancellationToken::new();

    let handle = DaemonLiveHandle {
        session_id: Arc::from(session_id.as_str()),
        owner_id: Arc::from(owner_id.as_str()),
        cmd_tx,
        connected: connected.clone(),
        failed: failed.clone(),
        is_owner: is_owner.clone(),
        pending_claim: pending_claim.clone(),
        transport_grid: transport_grid.clone(),
        owner_lost: owner_lost.clone(),
        last_seq: last_seq.clone(),
        last_cursor: last_cursor.clone(),
        releasing: releasing.clone(),
        stop_token: stop_token.clone(),
        #[cfg(test)]
        fail_after_input_sends: None,
    };

    let state = StreamShared {
        connected,
        failed,
        is_owner,
        pending_claim,
        transport_grid,
        owner_lost,
        last_seq,
        last_cursor,
        releasing,
        stop_token,
    };

    if let Some(rt) = daemon_live_runtime() {
        rt.spawn(run_stream(
            endpoint,
            session_id,
            owner_id,
            handoff_from,
            initial_lines,
            initial_fast,
            cmd_rx,
            sink,
            state,
            read_timeout,
        ));
    } else {
        state.failed.store(true, Ordering::Relaxed);
        state.is_owner.store(false, Ordering::Relaxed);
        state.pending_claim.store(false, Ordering::Relaxed);
        if let Some(cb) = sink.on_exit {
            cb();
        }
    }

    handle
}

struct StreamShared {
    connected: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    is_owner: Arc<AtomicBool>,
    pending_claim: Arc<AtomicBool>,
    #[allow(dead_code)]
    transport_grid: Arc<AtomicBool>,
    owner_lost: Arc<Mutex<Option<Option<LiveOwnerKind>>>>,
    #[allow(dead_code)]
    last_seq: Arc<AtomicU64>,
    #[allow(dead_code)]
    last_cursor: Arc<Mutex<Option<PaneCursor>>>,
    releasing: Arc<AtomicBool>,
    stop_token: CancellationToken,
}

/// Split frame content into rows; both transports terminate every row with `\n`.
pub(super) fn split_frame_lines(content: &str) -> Vec<String> {
    let mut lines: Vec<&str> = content.split('\n').collect();
    if lines.len() > 1 && lines.last() == Some(&"") {
        lines.pop();
    }
    lines.into_iter().map(str::to_owned).collect()
}

/// Apply a server row patch in place, returning `false` when continuity is lost.
pub(super) fn apply_patch_lines(
    prev: &mut Vec<String>,
    shift: usize,
    updates: &[(usize, String)],
) -> bool {
    if prev.is_empty() {
        return false;
    }
    let len = prev.len();
    let shift = shift.min(len);
    if shift > 0 {
        prev.drain(0..shift);
        prev.resize(len, String::new());
    }
    for (idx, line) in updates {
        if *idx < prev.len() {
            prev[*idx] = line.clone();
        }
    }
    true
}

/// Convert wire `LivePaneMeta` back into a lossless `PaneCursor` for the TUI.
pub(super) fn meta_to_cursor(meta: &LivePaneMeta) -> Option<PaneCursor> {
    if meta.rows == 0 && meta.cursor.is_none() && !meta.alt_screen && meta.history == 0 {
        return None;
    }
    let (origin_x, origin_y, composite_pane0) = match meta.pane0 {
        Some(p) => (
            p.left,
            p.top,
            Some(crate::tmux::composite::PaneGeom {
                width: p.cols,
                height: p.rows,
                left: p.left,
                top: p.top,
            }),
        ),
        None => (0, 0, None),
    };
    let (x, y) = meta.cursor.map_or((0, 0), |c| {
        (c.x.saturating_sub(origin_x), c.y.saturating_sub(origin_y))
    });
    Some(PaneCursor {
        x,
        y,
        visible: meta.cursor_visible.unwrap_or(meta.cursor.is_some()),
        pane_height: meta.rows,
        pane_width: meta.cols.unwrap_or(0),
        history_size: meta.history,
        alternate_on: meta.alt_screen,
        mouse_tracking: meta.mouse,
        mouse_sgr: meta.mouse_sgr,
        mouse_all: meta.mouse_all.unwrap_or(false),
        position_reliable: meta.cursor.is_some(),
        composite_pane0,
    })
}

pub(super) fn encode_passive_input(bytes: &[u8]) -> String {
    serde_json::to_string(&LiveClientMessage::PassiveInput {
        bytes_b64: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
    .expect("passive_input serializes")
}

fn encode_cmd(cmd: DaemonLiveCmd) -> Vec<WsMessage> {
    let json = |m: &LiveClientMessage| {
        WsMessage::Text(
            serde_json::to_string(m)
                .expect("live client message serializes")
                .into(),
        )
    };
    match cmd {
        DaemonLiveCmd::SetWindow(lines) => vec![json(&LiveClientMessage::Window { lines })],
        DaemonLiveCmd::SetCadence(fast) => vec![json(&LiveClientMessage::Cadence { fast })],
        DaemonLiveCmd::ClaimAndResize { cols, rows } => {
            if cols == 0 || rows == 0 {
                vec![json(&LiveClientMessage::Claim)]
            } else {
                vec![
                    json(&LiveClientMessage::Resize { cols, rows }),
                    json(&LiveClientMessage::Claim),
                ]
            }
        }
        DaemonLiveCmd::ClaimIfVacantAndResize { cols, rows } => {
            if cols == 0 || rows == 0 {
                vec![json(&LiveClientMessage::ClaimIfVacant)]
            } else {
                vec![json(&LiveClientMessage::Resize { cols, rows })]
            }
        }
        DaemonLiveCmd::Resize { cols, rows } => {
            vec![json(&LiveClientMessage::Resize { cols, rows })]
        }
        DaemonLiveCmd::Release => vec![json(&LiveClientMessage::Release)],
        DaemonLiveCmd::InputBytes(bytes) => vec![WsMessage::Binary(bytes.into())],
        DaemonLiveCmd::Paste { text, submit } => {
            vec![json(&LiveClientMessage::Paste { text, submit })]
        }
        DaemonLiveCmd::PassiveInput(bytes) => {
            vec![WsMessage::Text(encode_passive_input(&bytes).into())]
        }
        DaemonLiveCmd::Stop => Vec::new(),
    }
}

/// Helper: returns true when the E2E local-pipe revocation test harness gate exists.
pub(super) fn e2e_gate_active() -> bool {
    std::env::var_os("HOME")
        .map(|home| std::path::PathBuf::from(home).join("vt-arm-gate"))
        .is_some_and(|p| p.exists())
}

#[allow(clippy::too_many_arguments)]
async fn run_stream(
    endpoint: DaemonEndpoint,
    session_id: String,
    owner_id: String,
    handoff_from: Option<String>,
    initial_lines: usize,
    initial_fast: bool,
    mut cmd_rx: mpsc::UnboundedReceiver<DaemonLiveCmd>,
    mut sink: StreamSink,
    state: StreamShared,
    read_timeout: Duration,
) {
    let path = format!("/sessions/{session_id}/live-ws");
    let query = match handoff_from.as_deref() {
        Some(prev) if !prev.is_empty() && prev != owner_id => {
            format!("client=tui&owner_id={owner_id}&handoff_from={prev}")
        }
        _ => format!("client=tui&owner_id={owner_id}"),
    };
    let socket = tokio::select! {
        biased;
        _ = state.stop_token.cancelled() => {
            state.connected.store(false, Ordering::Relaxed);
            state.failed.store(true, Ordering::Relaxed);
            state.is_owner.store(false, Ordering::Relaxed);
            state.pending_claim.store(false, Ordering::Relaxed);
            if let Some(cb) = sink.on_exit.take() {
                cb();
            }
            return;
        }
        res = connect(&endpoint, &path, Some(&query)) => match res {
            Ok(socket) => socket,
            Err(err) => {
                tracing::debug!(target: "tui.daemon_live", session = %session_id, error = %err, "daemon live-ws connect failed; falling back");
                state.connected.store(false, Ordering::Relaxed);
                state.failed.store(true, Ordering::Relaxed);
                state.is_owner.store(false, Ordering::Relaxed);
                if let Some(cb) = sink.on_exit.take() {
                    cb();
                }
                return;
            }
        },
    };
    state.connected.store(true, Ordering::Relaxed);

    macro_rules! send_timed {
        ($tx:expr, $msg:expr) => {
            matches!(
                tokio::time::timeout(WS_SEND_TIMEOUT, $tx.send($msg)).await,
                Ok(Ok(()))
            )
        };
    }

    macro_rules! close_timed {
        ($tx:expr) => {
            let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, $tx.close()).await;
        };
    }

    macro_rules! drive_socket {
        ($ws:expr) => {{
            let (mut ws_tx, mut ws_rx) = $ws.split();
            let send_json = |msg: &LiveClientMessage| {
                WsMessage::Text(
                    serde_json::to_string(msg)
                        .expect("live client message serializes")
                        .into(),
                )
            };
            let mut window_lines = initial_lines.max(50);
            let init_ok = send_timed!(
                ws_tx,
                send_json(&LiveClientMessage::Caps {
                    deflate: false,
                    patch: true,
                })
            ) && send_timed!(
                ws_tx,
                send_json(&LiveClientMessage::Window {
                    lines: window_lines,
                })
            ) && send_timed!(
                ws_tx,
                send_json(&LiveClientMessage::Cadence { fast: initial_fast })
            );

            let mut prev_lines: Vec<String> = Vec::new();
            let mut last_seq: Option<u64> = None;
            let mut resync_pending = false;

            if init_ok {
                let read_deadline = tokio::time::sleep(read_timeout);
                tokio::pin!(read_deadline);
                loop {
                    if !(sink.is_current)() {
                        close_timed!(ws_tx);
                        break;
                    }
                    tokio::select! {
                        biased;
                        _ = state.stop_token.cancelled() => {
                            close_timed!(ws_tx);
                            break;
                        }
                        _ = &mut read_deadline => {
                            tracing::debug!(target: "tui.daemon_live", session = %session_id, "daemon live-ws read timeout; closing");
                            close_timed!(ws_tx);
                            break;
                        }
                        cmd = cmd_rx.recv() => {
                            let Some(cmd) = cmd else {
                                close_timed!(ws_tx);
                                break;
                            };
                            if matches!(cmd, DaemonLiveCmd::Stop) {
                                close_timed!(ws_tx);
                                break;
                            }
                            if let DaemonLiveCmd::SetWindow(lines) = cmd {
                                window_lines = lines.max(50);
                            }
                            if matches!(cmd, DaemonLiveCmd::ClaimIfVacantAndResize { .. }) {
                                state.pending_claim.store(true, Ordering::Relaxed);
                            }
                            let mut failed_send = false;
                            for msg in encode_cmd(cmd) {
                                if !send_timed!(ws_tx, msg) {
                                    failed_send = true;
                                    break;
                                }
                            }
                            if failed_send {
                                break;
                            }
                        }
                        incoming = ws_rx.next() => {
                            if matches!(incoming, Some(Ok(_))) {
                                read_deadline
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + read_timeout);
                            }
                            match incoming {
                                Some(Ok(WsMessage::Text(text))) => {
                                    let Ok(parsed) = serde_json::from_str::<LiveServerMessage>(&text) else {
                                        continue;
                                    };
                                    match parsed {
                                        LiveServerMessage::Frame { seq, content, meta } => {
                                            prev_lines = split_frame_lines(&content);
                                            last_seq = Some(seq);
                                            resync_pending = false;
                                            state.last_seq.store(seq, Ordering::Relaxed);
                                            let cursor = meta_to_cursor(&meta);
                                            *state.last_cursor.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = cursor.clone();
                                            (sink.on_frame)(content, cursor, window_lines);
                                        }
                                        LiveServerMessage::Patch { seq, base, shift, lines, meta } => {
                                            if prev_lines.is_empty() || last_seq != Some(base) {
                                                if !resync_pending {
                                                    resync_pending = true;
                                                    if !send_timed!(ws_tx, send_json(&LiveClientMessage::Resync)) {
                                                        break;
                                                    }
                                                }
                                                continue;
                                            }
                                            if !apply_patch_lines(&mut prev_lines, shift, &lines) {
                                                if !resync_pending {
                                                    resync_pending = true;
                                                    if !send_timed!(ws_tx, send_json(&LiveClientMessage::Resync)) {
                                                        break;
                                                    }
                                                }
                                                continue;
                                            }
                                            resync_pending = false;
                                            last_seq = Some(seq);
                                            state.last_seq.store(seq, Ordering::Relaxed);
                                            let mut content = prev_lines.join("\n");
                                            content.push('\n');
                                            let cursor = meta_to_cursor(&meta);
                                            *state.last_cursor.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = cursor.clone();
                                            (sink.on_frame)(content, cursor, window_lines);
                                        }
                                        LiveServerMessage::Clipboard { text, .. } => {
                                            if !text.is_empty() {
                                                (sink.on_clipboard)(text);
                                            }
                                        }
                                        LiveServerMessage::SizeOwner { is_owner, owner } => {
                                            let was_owner = state.is_owner.swap(is_owner, Ordering::Relaxed);
                                            let was_pending_claim = state.pending_claim.swap(false, Ordering::Relaxed);
                                            if !is_owner
                                                && (was_owner || was_pending_claim)
                                                && !state.releasing.swap(false, Ordering::Relaxed)
                                            {
                                                *state.owner_lost.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(owner);
                                            } else if is_owner {
                                                state.releasing.store(false, Ordering::Relaxed);
                                            }
                                        }
                                        LiveServerMessage::Transport { grid, .. } => {
                                            state.transport_grid.store(grid, Ordering::Relaxed);
                                        }
                                        LiveServerMessage::InputUnconfirmed => {}
                                    }
                                }
                                Some(Ok(WsMessage::Ping(payload))) => {
                                    if !send_timed!(ws_tx, WsMessage::Pong(payload)) {
                                        break;
                                    }
                                }
                                Some(Ok(WsMessage::Pong(_)))
                                | Some(Ok(WsMessage::Binary(_)))
                                | Some(Ok(WsMessage::Frame(_))) => {}
                                Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => break,
                            }
                        }
                    }
                }
            }
        }};
    }

    match socket {
        NativeSocket::Unix(ws) => drive_socket!(*ws),
        NativeSocket::Tcp(ws) => drive_socket!(*ws),
    }

    state.connected.store(false, Ordering::Relaxed);
    state.failed.store(true, Ordering::Relaxed);
    state.is_owner.store(false, Ordering::Relaxed);
    state.pending_claim.store(false, Ordering::Relaxed);
    if let Some(cb) = sink.on_exit.take() {
        cb();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_frame_lines_strips_single_trailing_newline() {
        assert_eq!(split_frame_lines("a\nb\nc\n"), vec!["a", "b", "c"]);
        assert_eq!(split_frame_lines("only\n"), vec!["only"]);
        assert_eq!(split_frame_lines("no-nl"), vec!["no-nl"]);
    }

    #[test]
    fn apply_patch_lines_handles_shift_and_row_updates() {
        let mut lines = vec!["r0".into(), "r1".into(), "r2".into(), "r3".into()];
        assert!(apply_patch_lines(
            &mut lines,
            1,
            &[(2, "R3".into()), (3, "R4".into())]
        ));
        assert_eq!(lines, vec!["r1", "r2", "R3", "R4"]);

        let mut empty = Vec::new();
        assert!(!apply_patch_lines(&mut empty, 0, &[(0, "x".into())]));
    }

    #[test]
    fn meta_to_cursor_preserves_tui_fields_and_composite_origin() {
        let meta = LivePaneMeta {
            rows: 40,
            history: 120,
            cursor: Some(crate::daemon::live::LiveCursor { x: 15, y: 12 }),
            alt_screen: true,
            mouse: true,
            mouse_sgr: true,
            pane0: Some(crate::daemon::live::LivePane0 {
                cols: 80,
                rows: 40,
                left: 5,
                top: 2,
            }),
            wrapped: vec![],
            cols: Some(120),
            cursor_visible: Some(false),
            mouse_all: Some(true),
        };
        let c = meta_to_cursor(&meta).expect("cursor");
        assert_eq!(c.x, 10);
        assert_eq!(c.y, 10);
        assert!(!c.visible);
        assert_eq!(c.pane_width, 120);
        assert_eq!(c.pane_height, 40);
        assert_eq!(c.history_size, 120);
        assert!(c.alternate_on && c.mouse_tracking && c.mouse_sgr && c.mouse_all);
        assert!(c.position_reliable);
    }

    #[test]
    fn encode_passive_input_roundtrips_raw_sgr_bytes() {
        let raw = b"\x1b[<64;10;20M";
        let json = encode_passive_input(raw);
        let decoded: LiveClientMessage = serde_json::from_str(&json).unwrap();
        let LiveClientMessage::PassiveInput { bytes_b64 } = decoded else {
            panic!("expected PassiveInput");
        };
        let got = base64::engine::general_purpose::STANDARD
            .decode(bytes_b64)
            .unwrap();
        assert_eq!(got, raw);
    }

    #[tokio::test]
    async fn daemon_live_client_applies_frame_patch_clipboard_and_owner_loss() {
        use axum::extract::ws::{Message, WebSocketUpgrade};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel::<String>();
        let router = axum::Router::new().route(
            "/sessions/s1/live-ws",
            axum::routing::get(move |ws: WebSocketUpgrade| {
                let seen_tx = seen_tx.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let _ = socket
                            .send(Message::Text(
                                serde_json::to_string(&LiveServerMessage::Transport {
                                    grid: true,
                                    reason: None,
                                    agent_launch_at: None,
                                })
                                .unwrap()
                                .into(),
                            ))
                            .await;
                        let _ = socket
                            .send(Message::Text(
                                serde_json::to_string(&LiveServerMessage::Frame {
                                    seq: 1,
                                    content: "l0\nl1\nl2\n".into(),
                                    meta: LivePaneMeta {
                                        rows: 3,
                                        alt_screen: true,
                                        mouse: true,
                                        mouse_sgr: true,
                                        cols: Some(80),
                                        cursor_visible: Some(true),
                                        mouse_all: Some(false),
                                        ..LivePaneMeta::default()
                                    },
                                })
                                .unwrap()
                                .into(),
                            ))
                            .await;
                        let _ = socket
                            .send(Message::Text(
                                serde_json::to_string(&LiveServerMessage::Patch {
                                    seq: 2,
                                    base: 1,
                                    shift: 0,
                                    lines: vec![(1, "UPDATED".into())],
                                    meta: LivePaneMeta {
                                        rows: 3,
                                        alt_screen: true,
                                        mouse: true,
                                        mouse_sgr: true,
                                        cols: Some(80),
                                        cursor_visible: Some(true),
                                        mouse_all: Some(false),
                                        ..LivePaneMeta::default()
                                    },
                                })
                                .unwrap()
                                .into(),
                            ))
                            .await;
                        let _ = socket
                            .send(Message::Text(
                                serde_json::to_string(&LiveServerMessage::Clipboard {
                                    text: "copied".into(),
                                    agent_launch_at: None,
                                })
                                .unwrap()
                                .into(),
                            ))
                            .await;
                        let _ = socket
                            .send(Message::Text(
                                serde_json::to_string(&LiveServerMessage::SizeOwner {
                                    is_owner: true,
                                    owner: None,
                                })
                                .unwrap()
                                .into(),
                            ))
                            .await;
                        let _ = socket
                            .send(Message::Text(
                                serde_json::to_string(&LiveServerMessage::SizeOwner {
                                    is_owner: false,
                                    owner: Some(LiveOwnerKind::Web),
                                })
                                .unwrap()
                                .into(),
                            ))
                            .await;
                        while let Some(Ok(msg)) = socket.recv().await {
                            if let Message::Text(t) = msg {
                                let _ = seen_tx.send(t.to_string());
                            }
                        }
                    })
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let frames = Arc::new(Mutex::new(Vec::<String>::new()));
        let clips = Arc::new(Mutex::new(Vec::<String>::new()));
        let f_tx = frames.clone();
        let c_tx = clips.clone();
        let endpoint =
            DaemonEndpoint::new(format!("http://{addr}"), None, crate::daemon::Source::Env);
        let handle = spawn_daemon_live(
            endpoint,
            "s1".into(),
            60,
            true,
            StreamSink {
                on_frame: Box::new(move |content, _cur, _budget| {
                    f_tx.lock().unwrap().push(content);
                }),
                on_clipboard: Box::new(move |text| {
                    c_tx.lock().unwrap().push(text);
                }),
                is_current: Box::new(|| true),
                on_exit: None,
            },
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut observed_owner_lost = None;
        while std::time::Instant::now() < deadline {
            if observed_owner_lost.is_none() {
                observed_owner_lost = handle.take_owner_lost();
            }
            if handle.last_seq() == 2
                && !clips.lock().unwrap().is_empty()
                && observed_owner_lost.is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(handle.transport_grid());
        assert!(!handle.is_owner(), "owner loss must clear is_owner");
        assert_eq!(
            handle
                .last_cursor()
                .map(|c| (c.pane_width, c.visible, c.mouse_all)),
            Some((80, true, false))
        );
        assert_eq!(
            *frames.lock().unwrap(),
            vec!["l0\nl1\nl2\n", "l0\nUPDATED\nl2\n"]
        );
        assert_eq!(*clips.lock().unwrap(), vec!["copied"]);
        assert_eq!(observed_owner_lost, Some(Some(LiveOwnerKind::Web)));
        assert!(handle.send_passive_input(b"\x1b[<64;1;1M".to_vec()));
        let mut saw_passive = false;
        while let Ok(Some(msg)) = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv()).await
        {
            if msg.contains("passive_input") {
                saw_passive = true;
                break;
            }
        }
        assert!(saw_passive, "expected passive_input sent over WS");
        handle.stop();
        server.abort();
    }

    #[tokio::test]
    async fn stop_aborts_pending_connect_without_hanging() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let _ = accepted_tx.send(());
            // Intentionally hold the TCP connection open without sending HTTP 101.
            let _keep = stream;
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let endpoint =
            DaemonEndpoint::new(format!("http://{addr}"), None, crate::daemon::Source::Env);
        let handle = spawn_daemon_live(
            endpoint,
            "s-hang".into(),
            60,
            true,
            StreamSink {
                on_frame: Box::new(|_, _, _| {}),
                on_clipboard: Box::new(|_| {}),
                is_current: Box::new(|| true),
                on_exit: None,
            },
        );
        tokio::time::timeout(Duration::from_secs(2), accepted_rx)
            .await
            .expect("client must connect to mock TCP listener")
            .expect("accepted_tx dropped");
        let t0 = std::time::Instant::now();
        handle.stop();
        while !handle.is_failed() && t0.elapsed() < Duration::from_secs(1) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            handle.is_failed(),
            "stop() must abort pending connect within 1s"
        );
        assert!(!handle.is_connected());
        server.abort();
    }

    #[tokio::test]
    async fn patch_seq_drift_sends_single_resync_and_recovers_on_next_frame() {
        use axum::extract::ws::{Message, WebSocketUpgrade};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (resync_tx, mut resync_rx) = mpsc::unbounded_channel::<String>();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let done_tx = Arc::new(Mutex::new(Some(done_tx)));
        let router = axum::Router::new().route(
            "/sessions/s-drift/live-ws",
            axum::routing::get(move |ws: WebSocketUpgrade| {
                let resync_tx = resync_tx.clone();
                let done_tx = done_tx.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let send_msg = |msg: LiveServerMessage| {
                            Message::Text(serde_json::to_string(&msg).unwrap().into())
                        };
                        let _ = socket
                            .send(send_msg(LiveServerMessage::Frame {
                                seq: 1,
                                content: "a0\na1\n".into(),
                                meta: LivePaneMeta {
                                    rows: 2,
                                    ..LivePaneMeta::default()
                                },
                            }))
                            .await;
                        // Gap: base=4 != last_seq=1
                        let _ = socket
                            .send(send_msg(LiveServerMessage::Patch {
                                seq: 5,
                                base: 4,
                                shift: 0,
                                lines: vec![(0, "drift1".into())],
                                meta: LivePaneMeta {
                                    rows: 2,
                                    ..LivePaneMeta::default()
                                },
                            }))
                            .await;
                        // Second gapped patch while resync_pending is true
                        let _ = socket
                            .send(send_msg(LiveServerMessage::Patch {
                                seq: 6,
                                base: 5,
                                shift: 0,
                                lines: vec![(0, "drift2".into())],
                                meta: LivePaneMeta {
                                    rows: 2,
                                    ..LivePaneMeta::default()
                                },
                            }))
                            .await;
                        let mut resync_count = 0usize;
                        while let Ok(Some(Ok(msg))) =
                            tokio::time::timeout(Duration::from_millis(500), socket.recv()).await
                        {
                            if let Message::Text(t) = msg {
                                let text = t.to_string();
                                if text.contains("\"resync\"") {
                                    resync_count += 1;
                                    let _ = resync_tx.send(text);
                                    if resync_count == 1 {
                                        // Recover with fresh full frame at seq=7.
                                        let _ = socket
                                            .send(send_msg(LiveServerMessage::Frame {
                                                seq: 7,
                                                content: "ok0\nok1\n".into(),
                                                meta: LivePaneMeta {
                                                    rows: 2,
                                                    ..LivePaneMeta::default()
                                                },
                                            }))
                                            .await;
                                    }
                                }
                            }
                        }
                        if let Some(tx) = done_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                    })
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let frames = Arc::new(Mutex::new(Vec::<String>::new()));
        let f_tx = frames.clone();
        let endpoint =
            DaemonEndpoint::new(format!("http://{addr}"), None, crate::daemon::Source::Env);
        let handle = spawn_daemon_live(
            endpoint,
            "s-drift".into(),
            60,
            true,
            StreamSink {
                on_frame: Box::new(move |content, _, _| {
                    f_tx.lock().unwrap().push(content);
                }),
                on_clipboard: Box::new(|_| {}),
                is_current: Box::new(|| true),
                on_exit: None,
            },
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline && handle.last_seq() != 7 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            handle.last_seq(),
            7,
            "client must recover on fresh Frame(7)"
        );
        assert_eq!(*frames.lock().unwrap(), vec!["a0\na1\n", "ok0\nok1\n"]);
        // Wait for server read loop to finish draining before asserting resync count.
        let _ = tokio::time::timeout(Duration::from_secs(2), done_rx).await;
        let mut seen = Vec::new();
        while let Ok(msg) = resync_rx.try_recv() {
            seen.push(msg);
        }
        assert_eq!(
            seen.len(),
            1,
            "expected exactly 1 deduplicated resync: {seen:?}"
        );
        handle.stop();
        server.abort();
    }

    #[tokio::test]
    async fn rapid_retarget_stop_loop_has_no_hang_or_panic() {
        use axum::extract::ws::{Message, WebSocketUpgrade};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicU64::new(0));
        let accepted_srv = accepted.clone();
        let router = axum::Router::new().route(
            "/sessions/{id}/live-ws",
            axum::routing::get(move |ws: WebSocketUpgrade| {
                let accepted_srv = accepted_srv.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        accepted_srv.fetch_add(1, Ordering::Relaxed);
                        let _ = socket
                            .send(Message::Text(
                                serde_json::to_string(&LiveServerMessage::Frame {
                                    seq: 1,
                                    content: "hi\n".into(),
                                    meta: LivePaneMeta {
                                        rows: 1,
                                        ..LivePaneMeta::default()
                                    },
                                })
                                .unwrap()
                                .into(),
                            ))
                            .await;
                        while let Some(Ok(_)) = socket.recv().await {}
                    })
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        for i in 0..10 {
            let endpoint =
                DaemonEndpoint::new(format!("http://{addr}"), None, crate::daemon::Source::Env);
            let h = spawn_daemon_live(
                endpoint,
                format!("s-{i}"),
                60,
                true,
                StreamSink {
                    on_frame: Box::new(|_, _, _| {}),
                    on_clipboard: Box::new(|_| {}),
                    is_current: Box::new(|| true),
                    on_exit: None,
                },
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
            h.stop();
            let stop_deadline = std::time::Instant::now() + Duration::from_secs(1);
            while !h.is_failed() && std::time::Instant::now() < stop_deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(h.is_failed(), "handle {i} must report failed after stop()");
        }
        assert!(
            accepted.load(Ordering::Relaxed) >= 1,
            "expected at least one WS connection established during rapid spawn/stop"
        );
        server.abort();
    }

    #[tokio::test]
    async fn commands_queued_during_connect_are_preserved_not_swallowed() {
        use axum::extract::ws::WebSocketUpgrade;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
        let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel::<String>();

        let router = axum::Router::new().route(
            "/sessions/s-queue/live-ws",
            axum::routing::get(move |ws: WebSocketUpgrade| {
                let entered_tx = entered_tx.clone();
                let release_rx = release_rx.clone();
                let seen_tx = seen_tx.clone();
                async move {
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release_rx.lock().await.take() {
                        let _ = rx.await;
                    }
                    ws.on_upgrade(move |mut socket| async move {
                        while let Some(Ok(axum::extract::ws::Message::Text(t))) =
                            socket.recv().await
                        {
                            let _ = seen_tx.send(t.to_string());
                        }
                    })
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let endpoint =
            DaemonEndpoint::new(format!("http://{addr}"), None, crate::daemon::Source::Env);
        let handle = spawn_daemon_live(
            endpoint,
            "s-queue".into(),
            60,
            true,
            StreamSink {
                on_frame: Box::new(|_, _, _| {}),
                on_clipboard: Box::new(|_| {}),
                is_current: Box::new(|| true),
                on_exit: None,
            },
        );
        tokio::time::timeout(Duration::from_secs(2), entered_rx)
            .await
            .expect("server must receive upgrade request")
            .expect("entered_tx dropped");

        // Queue commands before the HTTP 101 upgrade completes.
        assert!(!handle.is_connected());
        handle.set_window(120);
        handle.set_cadence(false);
        let _ = release_tx.send(());

        let mut saw_window_120 = false;
        let mut saw_cadence_false = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline && !(saw_window_120 && saw_cadence_false) {
            match tokio::time::timeout(Duration::from_millis(200), seen_rx.recv()).await {
                Ok(Some(msg)) => {
                    if msg.contains("\"window\"") && msg.contains("120") {
                        saw_window_120 = true;
                    }
                    if msg.contains("\"cadence\"") && msg.contains("false") {
                        saw_cadence_false = true;
                    }
                }
                _ => continue,
            }
        }
        assert!(
            saw_window_120,
            "window=120 queued during connect must not be swallowed"
        );
        assert!(
            saw_cadence_false,
            "cadence=false queued during connect must not be swallowed"
        );
        handle.stop();
        server.abort();
    }

    #[tokio::test]
    async fn stop_cancels_cleanly_even_when_peer_ignores_close() {
        use axum::extract::ws::WebSocketUpgrade;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (connected_tx, connected_rx) = tokio::sync::oneshot::channel::<()>();
        let connected_tx = Arc::new(Mutex::new(Some(connected_tx)));

        let router = axum::Router::new().route(
            "/sessions/s-close/live-ws",
            axum::routing::get(move |ws: WebSocketUpgrade| {
                let connected_tx = connected_tx.clone();
                async move {
                    ws.on_upgrade(move |socket| async move {
                        if let Some(tx) = connected_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        // Never read or reply to close frames.
                        let _keep = socket;
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    })
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let endpoint =
            DaemonEndpoint::new(format!("http://{addr}"), None, crate::daemon::Source::Env);
        let handle = spawn_daemon_live(
            endpoint,
            "s-close".into(),
            60,
            true,
            StreamSink {
                on_frame: Box::new(|_, _, _| {}),
                on_clipboard: Box::new(|_| {}),
                is_current: Box::new(|| true),
                on_exit: None,
            },
        );
        tokio::time::timeout(Duration::from_secs(2), connected_rx)
            .await
            .expect("client must complete WS upgrade")
            .expect("connected_tx dropped");

        let t0 = std::time::Instant::now();
        handle.stop();
        while !handle.is_failed() && t0.elapsed() < Duration::from_secs(2) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(handle.is_failed(), "stop() must finish promptly");
        assert!(t0.elapsed() < WS_CLOSE_TIMEOUT + Duration::from_secs(1));
        server.abort();
    }

    #[tokio::test]
    async fn stream_exit_invokes_on_exit_after_marking_failed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<()>();
        let endpoint =
            DaemonEndpoint::new(format!("http://{addr}"), None, crate::daemon::Source::Env);
        let handle = spawn_daemon_live(
            endpoint,
            "s-exit".into(),
            60,
            true,
            StreamSink {
                on_frame: Box::new(|_, _, _| {}),
                on_clipboard: Box::new(|_| {}),
                is_current: Box::new(|| true),
                on_exit: Some(Box::new(move || {
                    let _ = exit_tx.send(());
                })),
            },
        );
        tokio::time::timeout(Duration::from_secs(2), exit_rx)
            .await
            .expect("on_exit must fire promptly when connect fails")
            .expect("exit_tx dropped");
        assert!(
            handle.is_failed(),
            "handle must already be marked failed when on_exit fires"
        );
    }

    #[tokio::test]
    async fn idle_read_timeout_marks_failed_and_invokes_on_exit() {
        use axum::extract::ws::WebSocketUpgrade;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = axum::Router::new().route(
            "/sessions/s-silent/live-ws",
            axum::routing::get(move |ws: WebSocketUpgrade| async move {
                ws.on_upgrade(move |socket| async move {
                    // Stay silently connected without sending frames or pings.
                    let _keep = socket;
                    tokio::time::sleep(Duration::from_secs(10)).await;
                })
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<()>();
        let endpoint =
            DaemonEndpoint::new(format!("http://{addr}"), None, crate::daemon::Source::Env);
        let handle = spawn_daemon_live_with_read_timeout(
            endpoint,
            "s-silent".into(),
            60,
            true,
            StreamSink {
                on_frame: Box::new(|_, _, _| {}),
                on_clipboard: Box::new(|_| {}),
                is_current: Box::new(|| true),
                on_exit: Some(Box::new(move || {
                    let _ = exit_tx.send(());
                })),
            },
            Duration::from_millis(150),
        );
        tokio::time::timeout(Duration::from_secs(2), exit_rx)
            .await
            .expect("idle read timeout must fire on_exit")
            .expect("exit_tx dropped");
        assert!(
            handle.is_failed(),
            "handle must be marked failed after read timeout"
        );
        server.abort();
    }

    #[tokio::test]
    async fn ping_resets_read_timeout_and_keeps_stream_connected() {
        use axum::extract::ws::{Message, WebSocketUpgrade};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let done_tx = Arc::new(Mutex::new(Some(done_tx)));
        let router = axum::Router::new().route(
            "/sessions/s-ping/live-ws",
            axum::routing::get(move |ws: WebSocketUpgrade| {
                let done_tx = done_tx.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        // Send pings faster than the 150ms read timeout across 360ms (>2x timeout).
                        for i in 0..6u8 {
                            tokio::time::sleep(Duration::from_millis(60)).await;
                            if socket.send(Message::Ping(vec![i].into())).await.is_err() {
                                return;
                            }
                        }
                        if let Some(tx) = done_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        let _keep = socket;
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    })
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let endpoint =
            DaemonEndpoint::new(format!("http://{addr}"), None, crate::daemon::Source::Env);
        let handle = spawn_daemon_live_with_read_timeout(
            endpoint,
            "s-ping".into(),
            60,
            true,
            StreamSink {
                on_frame: Box::new(|_, _, _| {}),
                on_clipboard: Box::new(|_| {}),
                is_current: Box::new(|| true),
                on_exit: None,
            },
            Duration::from_millis(150),
        );

        tokio::time::timeout(Duration::from_secs(2), done_rx)
            .await
            .expect("server must finish sending pings across >2x read timeout")
            .expect("done_tx dropped");
        assert!(
            handle.is_connected(),
            "WsMessage::Ping must reset read timeout and keep stream connected"
        );
        assert!(!handle.is_failed());
        handle.stop();
        server.abort();
    }

    #[tokio::test]
    async fn claim_if_vacant_denied_records_owner_lost_kind() {
        use axum::extract::ws::{Message, WebSocketUpgrade};
        use axum::routing::get;
        use axum::Router;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = Router::new().route(
            "/sessions/{id}/live-ws",
            get(move |ws: WebSocketUpgrade| async move {
                ws.on_upgrade(move |mut socket| async move {
                    while let Some(Ok(msg)) = socket.recv().await {
                        if let Message::Text(text) = msg {
                            if text.contains("claim_if_vacant") {
                                let reply = serde_json::json!({
                                    "type": "size_owner",
                                    "is_owner": false,
                                    "owner": "web"
                                })
                                .to_string();
                                let _ = socket.send(Message::Text(reply.into())).await;
                                break;
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                })
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let endpoint =
            DaemonEndpoint::new(format!("http://{addr}"), None, crate::daemon::Source::Env);
        let handle = spawn_daemon_live(
            endpoint,
            "s-claim-denied".into(),
            60,
            true,
            StreamSink {
                on_frame: Box::new(|_, _, _| {}),
                on_clipboard: Box::new(|_| {}),
                is_current: Box::new(|| true),
                on_exit: None,
            },
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !handle.is_connected() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(handle.is_connected());
        assert!(handle.claim_if_vacant_and_resize(0, 0));

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut lost = None;
        while std::time::Instant::now() < deadline {
            if let Some(kind) = handle.take_owner_lost() {
                lost = Some(kind);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(lost, Some(Some(LiveOwnerKind::Web)));
        handle.stop();
        server.abort();
    }
}
