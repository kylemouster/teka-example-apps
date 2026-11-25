//! Headless display capture, browser streaming, and remote input.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Extension, State, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{broadcast, mpsc, watch};

use crate::access::Access;
use crate::display_config;
use crate::ui_state;
use crate::vpointer::{VPtrButton, VPtrCmd, VirtualPointer};
use crate::AppState;

/// JPEG frame fan-out + one control lease.
pub const MAX_DISPLAY_VIEWERS: usize = 8;
const RESERVED_EDITOR_VIEWERS: usize = 2;
const DEFAULT_FPS: u64 = 10;
const ALLOWED_FPS: &[u64] = &[2, 5, 10, 20];
const STREAM_TARGET_NAME: &str = "stream_target.json";
pub(crate) const RENDER_OUTPUT: &str = "HEADLESS-1";

#[derive(Debug)]
enum InjectCmd {
    Move {
        x: i32,
        y: i32,
    },
    Button {
        press: bool,
        button: VPtrButton,
        x: i32,
        y: i32,
    },
    Axis {
        delta_y: f64,
    },
    Key {
        code: String,
        key: String,
        down: bool,
        mods: u32,
    },
}

#[derive(Clone)]
pub struct DisplayState {
    pub(crate) inner: Arc<DisplayInner>,
}

pub(crate) struct DisplayInner {
    viewers: AtomicUsize,
    next_viewer: AtomicU64,
    pub(crate) max_framerate: AtomicU64,
    fps_watch: watch::Sender<u64>,
    stream_enabled: Mutex<bool>,
    hdmi_consumer: Mutex<bool>,
    stream_target_write: Mutex<()>,
    /// Physical HDMI/DP connector currently present (cable plugged).
    hdmi_present: Mutex<bool>,
    pub(crate) source_size: Mutex<(u32, u32)>,
    pub(crate) scaled_size: Mutex<(u32, u32)>,
    controlling: Mutex<Option<u64>>,
    pub(crate) frame_tx: broadcast::Sender<Bytes>,
    pub(crate) capture_gate: watch::Sender<bool>,
    inject_tx: mpsc::UnboundedSender<InjectCmd>,
    vpointer: Mutex<VirtualPointer>,
    pub(crate) last_error: Mutex<Option<String>>,
    pub(crate) last_capture_ms: AtomicU64,
    pub(crate) codec: Mutex<Option<String>>,
    pub(crate) codec_description: Mutex<Option<String>>,
    codec_watch: watch::Sender<()>,
}

impl DisplayState {
    pub fn new(stream: bool) -> Self {
        let (frame_tx, _) = broadcast::channel(2);
        let (capture_gate, _) = watch::channel(false);
        let (fps_watch, _) = watch::channel(DEFAULT_FPS);
        let (codec_watch, _) = watch::channel(());
        let (inject_tx, inject_rx) = mpsc::unbounded_channel();
        let vpointer = VirtualPointer::spawn();
        let state = Self {
            inner: Arc::new(DisplayInner {
                viewers: AtomicUsize::new(0),
                next_viewer: AtomicU64::new(1),
                max_framerate: AtomicU64::new(DEFAULT_FPS),
                fps_watch,
                stream_enabled: Mutex::new(stream),
                hdmi_consumer: Mutex::new(false),
                stream_target_write: Mutex::new(()),
                hdmi_present: Mutex::new(hdmi_connected()),
                source_size: Mutex::new((1920, 1080)),
                scaled_size: Mutex::new((1920, 1080)),
                controlling: Mutex::new(None),
                frame_tx,
                capture_gate,
                inject_tx,
                vpointer: Mutex::new(vpointer),
                last_error: Mutex::new(None),
                last_capture_ms: AtomicU64::new(0),
                codec: Mutex::new(None),
                codec_description: Mutex::new(None),
                codec_watch,
            }),
        };
        let _ = write_stream_target(&state);
        spawn_inject_loop(state.clone(), inject_rx);
        crate::screencopy::spawn_capture(state.clone());
        watch_hdmi_connector(state.clone());
        state
    }

    pub fn status_json(&self) -> serde_json::Value {
        let (sw, sh) = *self.inner.source_size.lock();
        let (dw, dh) = *self.inner.scaled_size.lock();
        let controlling = self.inner.controlling.lock().is_some();
        let fps = self.inner.max_framerate.load(Ordering::Relaxed);
        let viewers = self.inner.viewers.load(Ordering::Relaxed);
        let stream_enabled = *self.inner.stream_enabled.lock();
        let hdmi = *self.inner.hdmi_consumer.lock();
        let streaming = stream_enabled && viewers > 0;
        json!({
            "hdmi": hdmi,
            "hdmi_present": *self.inner.hdmi_present.lock(),
            "stream": stream_enabled,
            "streaming": streaming,
            "on_device": hdmi,
            "need_render": hdmi || streaming,
            "viz_output": RENDER_OUTPUT,
            "width": sw,
            "height": sh,
            "stream_width": dw,
            "stream_height": dh,
            "fps": fps,
            "max_framerate": fps,
            "viewers": viewers,
            "viewers_max": MAX_DISPLAY_VIEWERS,
            "controlling": controlling,
            "error": self.inner.last_error.lock().clone(),
            "last_capture_ms": self.inner.last_capture_ms.load(Ordering::Relaxed),
            "codec": self.inner.codec.lock().clone(),
            "codec_description": self.inner.codec_description.lock().clone(),
        })
    }

    pub(crate) fn set_hdmi_consumer(&self, connected: bool) {
        *self.inner.hdmi_consumer.lock() = connected;
        let _ = write_stream_target(self);
    }

    pub(crate) fn set_error(&self, msg: Option<String>) {
        *self.inner.last_error.lock() = msg;
    }

    pub(crate) fn set_codec_config(&self, codec: Option<String>, description: Option<String>) {
        let changed = {
            let mut c = self.inner.codec.lock();
            let mut d = self.inner.codec_description.lock();
            let changed = *c != codec || *d != description;
            *c = codec;
            *d = description;
            changed
        };
        if changed {
            let _ = self.inner.codec_watch.send(());
        }
    }

    pub(crate) fn max_framerate(&self) -> u64 {
        self.inner.max_framerate.load(Ordering::Relaxed)
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/display/status", get(display_status))
        .route("/display/stream", get(display_stream))
        .route("/display/stream-enabled", post(set_stream_enabled))
        .route("/display/fps", post(set_fps))
}

async fn display_status(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(state.display.status_json())
}

#[derive(Debug, Deserialize)]
struct StreamEnabledBody {
    enabled: bool,
}

async fn set_stream_enabled(
    State(state): State<AppState>,
    Json(body): Json<StreamEnabledBody>,
) -> Json<serde_json::Value> {
    *state.display.inner.stream_enabled.lock() = body.enabled;
    persist_stream_enabled(&state.display);
    let _ = write_stream_target(&state.display);
    state.display.set_error(None);
    ui_state::publish_ui(&state);
    Json(state.display.status_json())
}

#[derive(Debug, Deserialize)]
struct FpsBody {
    max_framerate: u64,
}

async fn set_fps(
    State(state): State<AppState>,
    Json(body): Json<FpsBody>,
) -> Json<serde_json::Value> {
    if !ALLOWED_FPS.contains(&body.max_framerate) {
        state.display.set_error(Some(format!(
            "max_framerate must be one of {ALLOWED_FPS:?}"
        )));
        ui_state::publish_ui(&state);
        return Json(state.display.status_json());
    }
    state
        .display
        .inner
        .max_framerate
        .store(body.max_framerate, Ordering::Relaxed);
    let _ = state.display.inner.fps_watch.send(body.max_framerate);
    let _ = write_stream_target(&state.display);
    state.display.set_error(None);
    ui_state::publish_ui(&state);
    Json(state.display.status_json())
}

async fn display_stream(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
) -> impl IntoResponse {
    let can_control = access == Access::Editor;
    ws.on_upgrade(move |socket| stream_session(socket, state, can_control))
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientEvent {
    Control {
        action: String,
    },
    PointerMove {
        x: f64,
        y: f64,
    },
    PointerButton {
        button: String,
        state: String,
        x: f64,
        y: f64,
    },
    PointerAxis {
        delta_x: f64,
        delta_y: f64,
    },
    Key {
        key: String,
        code: String,
        state: String,
        #[serde(default)]
        shift: bool,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        alt: bool,
        #[serde(default)]
        meta: bool,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerEvent {
    Meta {
        width: u32,
        height: u32,
        stream_width: u32,
        stream_height: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        codec: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        codec_description: Option<String>,
        hdmi: bool,
        hdmi_present: bool,
        stream: bool,
        streaming: bool,
        need_render: bool,
        controlling: bool,
        fps: u64,
        max_framerate: u64,
    },
    Control {
        ok: bool,
        message: String,
    },
    Error {
        message: String,
    },
}

async fn stream_session(mut socket: WebSocket, state: AppState, can_control: bool) {
    // Guests stop short of the cap so signed-in operators can always connect.
    let max = if can_control {
        MAX_DISPLAY_VIEWERS
    } else {
        MAX_DISPLAY_VIEWERS - RESERVED_EDITOR_VIEWERS
    };
    let viewers = state.display.inner.viewers.fetch_add(1, Ordering::SeqCst) + 1;
    if viewers > max {
        state.display.inner.viewers.fetch_sub(1, Ordering::SeqCst);
        tracing::warn!(viewers, max, "display viewer rejected");
        let _ = send_event(
            &mut socket,
            ServerEvent::Error {
                message: format!("too many display viewers (max {max})"),
            },
        )
        .await;
        let _ = socket.send(Message::Close(None)).await;
        return;
    }
    let viewer_id = state
        .display
        .inner
        .next_viewer
        .fetch_add(1, Ordering::SeqCst);
    // Subscribe before opening the capture gate so the first frame is not dropped.
    let mut frames = state.display.inner.frame_tx.subscribe();
    let mut codec_updates = state.display.inner.codec_watch.subscribe();
    let _ = write_stream_target(&state.display);

    struct ViewerGuard {
        state: AppState,
        viewer_id: u64,
    }
    impl Drop for ViewerGuard {
        fn drop(&mut self) {
            self.state.display.inner.viewers.fetch_sub(1, Ordering::SeqCst);
            let _ = write_stream_target(&self.state.display);
            let mut c = self.state.display.inner.controlling.lock();
            if *c == Some(self.viewer_id) {
                *c = None;
            }
        }
    }
    let _guard = ViewerGuard {
        state: state.clone(),
        viewer_id,
    };

    let _ = send_meta(&mut socket, &state.display).await;
    let mut guest_access_check = tokio::time::interval(Duration::from_millis(500));
    guest_access_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    guest_access_check.tick().await;

    loop {
        tokio::select! {
            _ = guest_access_check.tick(), if !can_control => {
                if !crate::access::guest_access_enabled() {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<ClientEvent>(&text) {
                            Ok(ev) => {
                                let is_control = matches!(ev, ClientEvent::Control { .. });
                                if !can_control {
                                    let msg = "view only".to_string();
                                    let _ = send_event(
                                        &mut socket,
                                        ServerEvent::Error {
                                            message: msg.clone(),
                                        },
                                    )
                                    .await;
                                    if is_control {
                                        let _ = send_event(
                                            &mut socket,
                                            ServerEvent::Control {
                                                ok: false,
                                                message: msg,
                                            },
                                        )
                                        .await;
                                    }
                                    continue;
                                }
                                match handle_client_event(&state, viewer_id, ev) {
                                    Ok(()) if is_control => {
                                        let controlling =
                                            *state.display.inner.controlling.lock() == Some(viewer_id);
                                        let _ = send_event(
                                            &mut socket,
                                            ServerEvent::Control {
                                                ok: true,
                                                message: if controlling {
                                                    "controlling".into()
                                                } else {
                                                    "released".into()
                                                },
                                            },
                                        )
                                        .await;
                                        let _ = send_meta(&mut socket, &state.display).await;
                                    }
                                    Ok(()) => {}
                                    Err(e) => {
                                        let msg = e.to_string();
                                        let _ = send_event(
                                            &mut socket,
                                            ServerEvent::Error {
                                                message: msg.clone(),
                                            },
                                        )
                                        .await;
                                        if is_control {
                                            let _ = send_event(
                                                &mut socket,
                                                ServerEvent::Control {
                                                    ok: false,
                                                    message: msg,
                                                },
                                            )
                                            .await;
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                let _ = send_event(
                                    &mut socket,
                                    ServerEvent::Error { message: format!("bad client message: {e}") },
                                ).await;
                            }
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        let _ = socket.send(Message::Pong(p)).await;
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
            frame = frames.recv() => {
                // Keep only the newest frame to cut glass-to-glass latency.
                let mut latest = match frame {
                    Ok(au) => au,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                while let Ok(au) = frames.try_recv() {
                    latest = au;
                }
                let stream_enabled = *state.display.inner.stream_enabled.lock();
                if stream_enabled && socket.send(Message::Binary(latest)).await.is_err() {
                    break;
                }
            }
            _ = codec_updates.changed() => {
                let _ = send_meta(&mut socket, &state.display).await;
            }
        }
    }
}

async fn send_meta(
    socket: &mut WebSocket,
    display: &DisplayState,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let meta = {
        let (sw, sh) = *display.inner.source_size.lock();
        let (dw, dh) = *display.inner.scaled_size.lock();
        let fps = display.max_framerate();
        let stream_enabled = *display.inner.stream_enabled.lock();
        let hdmi = *display.inner.hdmi_consumer.lock();
        let viewers = display.inner.viewers.load(Ordering::Relaxed);
        ServerEvent::Meta {
            width: sw,
            height: sh,
            stream_width: dw,
            stream_height: dh,
            codec: display.inner.codec.lock().clone(),
            codec_description: display.inner.codec_description.lock().clone(),
            hdmi,
            hdmi_present: *display.inner.hdmi_present.lock(),
            stream: stream_enabled,
            streaming: stream_enabled && viewers > 0,
            need_render: hdmi || (stream_enabled && viewers > 0),
            controlling: display.inner.controlling.lock().is_some(),
            fps,
            max_framerate: fps,
        }
    };
    send_event(socket, meta).await
}

async fn send_event(
    socket: &mut WebSocket,
    ev: ServerEvent,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let text = serde_json::to_string(&ev)?;
    socket.send(Message::Text(text.into())).await?;
    Ok(())
}

fn handle_client_event(state: &AppState, viewer_id: u64, ev: ClientEvent) -> anyhow::Result<()> {
    match ev {
        ClientEvent::Control { action } => {
            let mut c = state.display.inner.controlling.lock();
            match action.as_str() {
                "acquire" => {
                    if let Some(other) = *c {
                        if other != viewer_id {
                            anyhow::bail!("another session is controlling");
                        }
                    }
                    *c = Some(viewer_id);

                }
                "release" => {
                    if *c == Some(viewer_id) {
                        *c = None;
                    }
                }
                _ => anyhow::bail!("unknown control action"),
            }
            Ok(())
        }
        ClientEvent::PointerMove { x, y } => {
            ensure_controlling(state, viewer_id)?;
            enqueue_inject(
                state,
                InjectCmd::Move {
                    x: x.round() as i32,
                    y: y.round() as i32,
                },
            )
        }
        ClientEvent::PointerButton {
            button,
            state: st,
            x,
            y,
        } => {
            ensure_controlling(state, viewer_id)?;
            let btn = map_button(&button)?;
            let press = match st.as_str() {
                "down" => true,
                "up" => false,
                _ => return Ok(()),
            };
            enqueue_inject(
                state,
                InjectCmd::Button {
                    press,
                    button: btn,
                    x: x.round() as i32,
                    y: y.round() as i32,
                },
            )
        }
        ClientEvent::PointerAxis {
            delta_y,
            delta_x: _delta_x,
        } => {
            ensure_controlling(state, viewer_id)?;
            enqueue_inject(state, InjectCmd::Axis { delta_y })
        }
        ClientEvent::Key {
            key,
            code,
            state: st,
            shift,
            ctrl,
            alt,
            meta,
        } => {
            ensure_controlling(state, viewer_id)?;
            let mut mods = 0u32;
            if shift {
                mods |= 0x0001; // GLFW_MOD_SHIFT
            }
            if ctrl {
                mods |= 0x0002; // GLFW_MOD_CONTROL
            }
            if alt {
                mods |= 0x0004; // GLFW_MOD_ALT
            }
            if meta {
                mods |= 0x0008; // GLFW_MOD_SUPER
            }
            enqueue_inject(
                state,
                InjectCmd::Key {
                    code,
                    key,
                    down: st == "down",
                    mods,
                },
            )
        }
    }
}

fn enqueue_inject(state: &AppState, cmd: InjectCmd) -> anyhow::Result<()> {
    state
        .display
        .inner
        .inject_tx
        .send(cmd)
        .map_err(|_| anyhow::anyhow!("input injector stopped"))
}

fn ensure_controlling(state: &AppState, viewer_id: u64) -> anyhow::Result<()> {
    if *state.display.inner.controlling.lock() == Some(viewer_id) {
        Ok(())
    } else {
        anyhow::bail!("control toggle is off")
    }
}

fn map_button(button: &str) -> anyhow::Result<VPtrButton> {
    Ok(match button {
        "left" | "0" => VPtrButton::Left,
        "middle" | "1" => VPtrButton::Middle,
        "right" | "2" => VPtrButton::Right,
        other => anyhow::bail!("unknown button {other}"),
    })
}

fn spawn_inject_loop(display: DisplayState, mut rx: mpsc::UnboundedReceiver<InjectCmd>) {
    tokio::spawn(async move {
        while let Some(first) = rx.recv().await {
            // Coalesce queued moves so click-drag stays responsive.
            let mut cmd = first;
            if matches!(cmd, InjectCmd::Move { .. }) {
                while let Ok(next) = rx.try_recv() {
                    match next {
                        InjectCmd::Move { .. } => cmd = next,
                        other => {
                            apply_inject(&display, cmd);
                            cmd = other;
                            break;
                        }
                    }
                }
            }
            apply_inject(&display, cmd);
        }
    });
}

fn apply_inject(display: &DisplayState, cmd: InjectCmd) {
    let (ew, eh) = {
        let (w, h) = *display.inner.source_size.lock();
        (w.max(1), h.max(1))
    };
    match cmd {
        InjectCmd::Move { x, y } => {
            display.inner.vpointer.lock().send(VPtrCmd::Move {
                x,
                y,
                extent_w: ew,
                extent_h: eh,
            });
        }
        InjectCmd::Button {
            press,
            button,
            x,
            y,
        } => {
            display.inner.vpointer.lock().send(VPtrCmd::Button {
                pressed: press,
                button,
                x,
                y,
                extent_w: ew,
                extent_h: eh,
            });
        }
        InjectCmd::Axis { delta_y } => {
            display
                .inner
                .vpointer
                .lock()
                .send(VPtrCmd::Axis { delta_y });
        }
        InjectCmd::Key {
            code,
            key,
            down,
            mods,
        } => {
            // PointViz only handles PRESS/REPEAT; skip releases.
            if down {
                send_viz_key(&code, &key, mods);
            }
        }
    }
}

const VIZKEYS_SOCK_NAME: &str = "vizkeys.sock";

fn vizkeys_sock_path() -> PathBuf {
    runtime_dir().join(VIZKEYS_SOCK_NAME)
}

fn send_viz_key(code: &str, key: &str, mods: u32) {
    let path = vizkeys_sock_path();
    let payload = json!({
        "code": code,
        "key": key,
        "mods": mods,
    });
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&path) else {
        tracing::debug!(path = %path.display(), "vizkeys sock not ready");
        return;
    };
    use std::io::Write;
    let line = format!("{payload}\n");
    if let Err(e) = stream.write_all(line.as_bytes()) {
        tracing::debug!(?e, "vizkeys write failed");
    }
}

pub(crate) fn runtime_dir() -> PathBuf {
    PathBuf::from(
        std::env::var("HELLO_OUSTER_WORLD_XDG_RUNTIME_DIR")
            .unwrap_or_else(|_| "/run/hello-ouster-world".into()),
    )
}

fn persist_stream_enabled(display: &DisplayState) {
    let dir = display_config::state_dir();
    let mut cfg = display_config::load(&dir);
    cfg.stream = *display.inner.stream_enabled.lock();
    if let Err(e) = display_config::save(&dir, &cfg) {
        tracing::warn!(%e, "failed to persist display toggles");
    }
}

fn stream_target_path() -> PathBuf {
    runtime_dir().join(STREAM_TARGET_NAME)
}

pub(crate) fn native_stream_size(src_w: u32, src_h: u32) -> (u32, u32) {
    if src_w > 0 && src_h > 0 {
        (src_w, src_h)
    } else {
        (1920, 1080)
    }
}

pub(crate) fn write_stream_target(display: &DisplayState) -> std::io::Result<()> {
    let _write = display.inner.stream_target_write.lock();
    let dir = runtime_dir();
    let _ = std::fs::create_dir_all(&dir);
    let viewers = display.inner.viewers.load(Ordering::Relaxed);
    let stream_enabled = *display.inner.stream_enabled.lock();
    let hdmi = *display.inner.hdmi_consumer.lock();
    let active = stream_enabled && viewers > 0;
    let need_render = hdmi || active;
    display.inner.capture_gate.send_if_modified(|current| {
        if *current == active {
            return false;
        }
        *current = active;
        true
    });
    let (sw, sh) = *display.inner.source_size.lock();
    let (dw, dh) = native_stream_size(sw, sh);
    *display.inner.scaled_size.lock() = (dw, dh);
    let fps = display.max_framerate();
    let body = json!({
        "active": active,
        "need_render": need_render,
        "hdmi_enabled": hdmi,
        "stream_enabled": stream_enabled,
        "on_device": hdmi,
        "max_framerate": fps,
        "width": dw,
        "height": dh,
        "source_width": sw,
        "source_height": sh,
        "viz_output": RENDER_OUTPUT,
    });
    let path = stream_target_path();
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&body)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

fn hdmi_connected() -> bool {
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        (name.contains("-HDMI-") || name.contains("-DP-"))
            && std::fs::read_to_string(entry.path().join("status"))
                .is_ok_and(|status| status.trim() == "connected")
    })
}

fn watch_hdmi_connector(display: DisplayState) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            *display.inner.hdmi_present.lock() = hdmi_connected();
        }
    });
}
