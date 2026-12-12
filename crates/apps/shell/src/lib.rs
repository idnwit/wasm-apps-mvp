//! Desktop shell: a GPUI window that runs one wasm app package.
//!
//! The shell is a **client**: it fetches the package (`manifest.json` +
//! `ui/ui.wasm`) and the room's committed state over HTTP, instantiates the
//! UI guest on wasmtime, renders each `frame` scene through [`ui_gpui`],
//! and sends button actions back to the room. The preferred transport is
//! the room's WebSocket (`GET /rooms/{room}/ws`): actions go out as
//! `action` frames and every client's commits arrive as `changes` frames
//! folded into the local mirror, so peers converge live. When the socket
//! cannot be opened (worker without WS, or `wss` — `tungstenite` is built
//! without TLS) the shell falls back to the plain HTTP `POST .../action`
//! flow. Committed trees are mirrored locally from `state` + `changes`
//! frames / action responses.
//!
//! # Usage
//!
//! ```ignore
//! use shell::ShellArgs;
//! shell::run(ShellArgs {
//!     room: "http://localhost:8787".into(),
//!     room_name: "main".into(),
//!     app: "counter".into(),
//!     pkg: "http://localhost:8123/counter".into(),
//!     user: "ann".into(),
//! })?;
//! ```

#![cfg(not(target_arch = "wasm32"))]

use anyhow::{Context, Result, anyhow};
use app_host::{Limits, WasmInstance, WasmRuntime};
use gpui::{App, AppContext, WindowOptions};
use proto::{Ctx, FrameRequest, Manifest, Role, RunRequest, Scene};
use room_core::apply_change;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::net::TcpStream;
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::{Message, WebSocket, protocol::Role as WsRole, stream::MaybeTlsStream};
use ui_gpui::{ActionHandler, SceneView};

/// Everything needed to run one app session.
#[derive(Debug, Clone)]
pub struct ShellArgs {
    /// Room worker base URL (no trailing slash needed).
    pub room: String,
    /// Durable Object room name.
    pub room_name: String,
    /// App id, used in room URLs.
    pub app: String,
    /// Package directory URL containing `manifest.json` and `ui/ui.wasm`.
    pub pkg: String,
    /// Viewer identity sent as `ctx.id`/`frame.user`.
    pub user: String,
}

/// Live session state: the UI guest plus the mirrored committed trees.
struct Session {
    ui: Box<dyn WasmInstance>,
    trees: BTreeMap<String, Value>,
    /// Last committed revision mirrored; WS `changes` frames whose `rev`
    /// skips ahead trigger a `/state` resync.
    rev: u64,
    args: ShellArgs,
    /// The room socket's write half (a raw-socket WebSocket over a
    /// `TcpStream` clone, so the reader thread's blocking reads never
    /// starve writes). `None` on servers without WS or after a send
    /// failure — actions then take the plain HTTP path.
    ws_writer: Option<WebSocket<TcpStream>>,
    /// Inbound WS text frames from the reader thread; `run()` takes it.
    ws_rx: Option<mpsc::Receiver<String>>,
}

/// Runs one session without opening a window: loads the package and room
/// state, prints the first scene, posts one `increment` action and prints
/// the resulting scene. For headless e2e and CI.
pub fn headless(args: &ShellArgs) -> Result<()> {
    let mut session = load_session(args)?;
    let scene = session.frame_scene()?;
    println!("{}", serde_json::to_string_pretty(&scene)?);
    let scene = session.handle_action(&serde_json::json!({"op": "increment"}))?;
    println!("{}", serde_json::to_string_pretty(&scene)?);
    Ok(())
}

/// One-shot WS exercise for headless e2e: connects the room socket,
/// sends one `increment` action, prints every inbound frame until the
/// `action_result` arrives, then prints the scene rendered from the
/// folded `changes`. `--headless` stays HTTP-only; this flag exists so
/// CI can cover the socket path.
pub fn headless_ws(args: &ShellArgs) -> Result<()> {
    let mut session = load_session(args)?;
    let rx = session.try_connect_ws().context("ws connect")?;
    session
        .send_ws_action(&serde_json::json!({"op": "increment"}))
        .context("ws action")?;
    // The server sends `action_result` before the broadcast `changes`
    // frame (the broadcast flushes on its next loop iteration), so wait
    // for both — the `changes` fold is what proves the mirror updated.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got_result = false;
    let mut got_changes = false;
    while !(got_result && got_changes) && Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(text) => {
                println!("{text}");
                session.apply_ws_frame(&text);
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    match v.get("type").and_then(Value::as_str) {
                        Some("action_result") => got_result = true,
                        Some("changes") => {
                            let domain = v
                                .get("domain")
                                .and_then(Value::as_str)
                                .or_else(|| v.get("app").and_then(Value::as_str));
                            got_changes |= domain == Some(args.app.as_str());
                        }
                        _ => {}
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    println!("{}", serde_json::to_string_pretty(&session.frame_scene()?)?);
    Ok(())
}

/// Boots the GPUI app and blocks until the window closes.
pub fn run(args: ShellArgs) -> Result<()> {
    let mut session = load_session(&args)?;
    session.connect_ws();
    let scene = session.frame_scene()?;
    let session = Rc::new(RefCell::new(session));

    gpui_platform::application().run(move |cx: &mut App| {
        cx.open_window(WindowOptions::default(), scene_window(session, scene))
            .detach();
    });
    Ok(())
}

/// Builds the window content: a [`SceneView`] whose action handler posts to
/// the room through the shared session and swaps in the fresh scene.
fn scene_window(
    session: Rc<RefCell<Session>>,
    scene: Scene,
) -> impl FnOnce(&mut gpui::Window, &mut App) -> gpui::Entity<SceneView> {
    move |_window, cx| {
        let sess = session.clone();
        cx.new(move |cx| {
            // Poll the WS reader's channel: inbound `changes` frames for
            // this app are folded into the mirror and re-frame the scene,
            // so peers' commits reach the window live.
            if let Some(rx) = sess.borrow_mut().ws_rx.take() {
                let sess = sess.clone();
                cx.spawn(
                    move |view: gpui::WeakEntity<SceneView>, cx: &mut gpui::AsyncApp| {
                        let mut cx = cx.clone();
                        async move {
                            loop {
                                cx.background_executor().timer(WS_POLL).await;
                                let mut texts = Vec::new();
                                while let Ok(text) = rx.try_recv() {
                                    texts.push(text);
                                }
                                if texts.is_empty() {
                                    continue;
                                }
                                let done = view.update(&mut cx, |view: &mut SceneView, cx| {
                                    let mut sess = sess.borrow_mut();
                                    let mut dirty = false;
                                    for text in &texts {
                                        dirty |= sess.apply_ws_frame(text);
                                    }
                                    if dirty {
                                        let scene = sess
                                            .frame_scene()
                                            .unwrap_or_else(|e| error_scene(&e.to_string()));
                                        view.set_scene(scene);
                                        cx.notify();
                                    }
                                });
                                if done.is_err() {
                                    return;
                                }
                            }
                        }
                    },
                )
                .detach();
            }
            let me = cx.entity();
            let handler: ActionHandler = Rc::new(move |action, app| {
                let outcome = sess.borrow_mut().handle_action(action);
                let scene = match outcome {
                    Ok(s) => s,
                    Err(e) => error_scene(&e.to_string()),
                };
                me.update(app, |view: &mut SceneView, cx| {
                    view.set_scene(scene);
                    cx.notify();
                });
            });
            SceneView::new(scene, handler)
        })
    }
}

fn load_session(args: &ShellArgs) -> Result<Session> {
    let pkg = args.pkg.trim_end_matches('/');
    let manifest: Manifest = serde_json::from_slice(&http_get(&format!("{pkg}/manifest.json"))?)
        .context("parse manifest")?;
    let ui_wasm = http_get(&format!("{pkg}/ui/ui.wasm")).context("fetch ui.wasm")?;
    verify_hash(&manifest, "ui/ui.wasm", &ui_wasm)?;

    let state_url = format!(
        "{}/rooms/{}/apps/{}/state",
        args.room.trim_end_matches('/'),
        args.room_name,
        args.app
    );
    let (trees, rev) = match http_get(&state_url) {
        Ok(bytes) => {
            let v = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .unwrap_or_default();
            let trees = v
                .get("trees")
                .cloned()
                .and_then(|t| serde_json::from_value(t).ok())
                .unwrap_or_default();
            (trees, v.get("rev").and_then(Value::as_u64).unwrap_or(0))
        }
        Err(_) => (BTreeMap::new(), 0),
    };

    let mut rt = host_wasmtime::Wasmtime::new().context("wasmtime runtime")?;
    let ui = rt
        .instantiate(&ui_wasm, &Limits::default())
        .context("instantiate ui.wasm")?;
    Ok(Session {
        ui,
        trees,
        rev,
        args: args.clone(),
        ws_writer: None,
        ws_rx: None,
    })
}

/// How often the GPUI poll task drains the WS reader's channel.
const WS_POLL: Duration = Duration::from_millis(33);

impl Session {
    /// Sends one action to the room and re-renders the scene. With a live
    /// socket the action goes out as an `action` frame — the commit lands
    /// as a broadcast `changes` frame folded by the WS poll task — while
    /// a send failure drops the socket and retries over plain HTTP.
    fn handle_action(&mut self, action: &Value) -> Result<Scene> {
        if self.ws_writer.is_some() {
            match self.send_ws_action(action) {
                Ok(()) => return self.frame_scene(),
                Err(e) => {
                    eprintln!("shell: ws send failed ({e:#}); falling back to HTTP");
                    self.ws_writer = None;
                }
            }
        }
        let url = format!(
            "{}/rooms/{}/apps/{}/action",
            self.args.room.trim_end_matches('/'),
            self.args.room_name,
            self.args.app
        );
        let mut resp = ureq::post(&url)
            .send_json(self.action_request(action))
            .with_context(|| format!("POST {url}"))?;
        let body = resp.body_mut().read_to_vec()?;
        let value: Value = serde_json::from_slice(&body).context("parse action response")?;
        if let Some(changes) = value.get("changes").and_then(Value::as_array) {
            for change in changes {
                let change: proto::Change =
                    serde_json::from_value(change.clone()).context("parse change")?;
                apply_change(&mut self.trees, &change);
            }
        }
        if let Some(rev) = value.get("rev").and_then(Value::as_u64) {
            self.rev = self.rev.max(rev);
        }
        if value.get("status").and_then(Value::as_str) == Some("err") {
            let error = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(anyhow!("room rejected action: {error}"));
        }
        self.frame_scene()
    }

    /// The [`RunRequest`] for `action`; `ctx.id`/`ctx.actor`/`ctx.now`
    /// are re-stamped server-side on the WS path but kept populated for
    /// the HTTP one.
    fn action_request(&self, action: &Value) -> RunRequest {
        RunRequest {
            ctx: Ctx {
                actor: "user".into(),
                id: self.args.user.clone(),
                role: Role::User,
                now: now_ms(),
            },
            action: action.clone(),
        }
    }

    /// Sends one `{"type":"action","app","req"}` frame; errors when no
    /// socket is connected.
    fn send_ws_action(&mut self, action: &Value) -> Result<()> {
        let frame = serde_json::json!({
            "type": "action",
            "app": self.args.app,
            "req": self.action_request(action),
        });
        let writer = self
            .ws_writer
            .as_mut()
            .ok_or_else(|| anyhow!("ws not connected"))?;
        writer
            .send(Message::text(frame.to_string()))
            .context("ws send")
    }

    /// Opens the room's `/ws` channel for [`run`]: stores the inbound
    /// frame receiver in `self.ws_rx`. `None` — with a stderr warning —
    /// on connect failure, keeping the session on plain HTTP.
    fn connect_ws(&mut self) {
        match self.try_connect_ws() {
            Ok(rx) => self.ws_rx = Some(rx),
            Err(e) => eprintln!("shell: ws connect failed ({e:#}); staying on HTTP"),
        }
    }

    /// Connects `{ws_base}/rooms/{room}/ws` (`http`→`ws`, `https`→`wss`),
    /// sends `identify` with the viewer name and spawns a reader thread
    /// forwarding inbound text frames into the returned receiver.
    ///
    /// The write half is a second `WebSocket` over a `TcpStream` clone:
    /// the reader blocks on `read` while writes still reach the socket
    /// (full duplex needs no locking — the two halves share nothing but
    /// the fd). `wss` fails without TLS support; callers fall back.
    fn try_connect_ws(&mut self) -> Result<mpsc::Receiver<String>> {
        let url = ws_url(&self.args);
        let (mut reader, _resp) =
            tungstenite::connect(&url).with_context(|| format!("connect {url}"))?;
        let stream = match reader.get_mut() {
            MaybeTlsStream::Plain(stream) => stream.try_clone().context("clone socket")?,
            _ => return Err(anyhow!("unsupported TLS stream")),
        };
        let mut writer = WebSocket::from_raw_socket(stream, WsRole::Client, None);
        writer
            .send(Message::text(
                serde_json::json!({"type": "identify", "name": self.args.user}).to_string(),
            ))
            .context("send identify")?;
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("shell-ws".into())
            .spawn(move || {
                loop {
                    match reader.read() {
                        Ok(Message::Text(text)) => {
                            if tx.send(text.to_string()).is_err() {
                                return;
                            }
                        }
                        Ok(Message::Close(_)) | Err(_) => return,
                        Ok(_) => {}
                    }
                }
            })
            .context("spawn ws reader")?;
        self.ws_writer = Some(writer);
        Ok(rx)
    }

    /// Folds one inbound WS text frame into the session: a `changes`
    /// frame for this app is applied to the mirror and marks the scene
    /// dirty — frames for other domains are ignored; `action_result`
    /// confirms or reports the rejection of our own actions and is
    /// logged, with the `changes` fold staying the state source of
    /// truth; `hello`/`presence`/`error` frames are logged. Returns
    /// `true` when the mirror changed and the scene needs a re-frame.
    fn apply_ws_frame(&mut self, text: &str) -> bool {
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            eprintln!("shell: ws frame is not json: {text}");
            return false;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("changes") => {
                let domain = v
                    .get("domain")
                    .and_then(Value::as_str)
                    .or_else(|| v.get("app").and_then(Value::as_str))
                    .unwrap_or_default();
                if domain != self.args.app {
                    return false;
                }
                let rev = v.get("rev").and_then(Value::as_u64).unwrap_or(0);
                if rev > self.rev + 1 {
                    // Missed commits (lagged broadcast or reconnect):
                    // fold the delta anyway, then repair via /state.
                    self.fold_changes(&v);
                    self.rev = self.rev.max(rev);
                    if let Err(e) = self.resync_state() {
                        eprintln!("shell: state resync failed: {e:#}");
                    }
                    return true;
                }
                self.rev = self.rev.max(rev);
                self.fold_changes(&v)
            }
            Some("action_result") => {
                if v.get("ok").and_then(Value::as_bool) == Some(true) {
                    eprintln!(
                        "shell: action ok rev={}",
                        v.get("rev").map_or("?".into(), |r| r.to_string())
                    );
                } else {
                    eprintln!(
                        "shell: action rejected: {}",
                        v.get("error").and_then(Value::as_str).unwrap_or("unknown")
                    );
                }
                false
            }
            Some("hello") | Some("presence_state") | Some("presence") | Some("error") => {
                eprintln!("shell: ws {text}");
                false
            }
            _ => false,
        }
    }

    /// Applies the `changes` array of a decoded frame to the mirror.
    /// Committed changes are absolute set/delete — re-applying is a
    /// no-op. Returns whether anything was applied.
    fn fold_changes(&mut self, v: &Value) -> bool {
        let mut dirty = false;
        if let Some(changes) = v.get("changes").and_then(Value::as_array) {
            for change in changes {
                match serde_json::from_value::<proto::Change>(change.clone()) {
                    Ok(change) => {
                        apply_change(&mut self.trees, &change);
                        dirty = true;
                    }
                    Err(e) => eprintln!("shell: bad change in ws frame: {e}"),
                }
            }
        }
        dirty
    }

    /// Replaces the mirror with the room's `/state` snapshot — used when
    /// a `changes` frame's `rev` skips ahead of the mirror, the resync
    /// rule every client applies on missed commits.
    fn resync_state(&mut self) -> Result<()> {
        let url = format!(
            "{}/rooms/{}/apps/{}/state",
            self.args.room.trim_end_matches('/'),
            self.args.room_name,
            self.args.app
        );
        let body = http_get(&url)?;
        let v: Value = serde_json::from_slice(&body).context("parse state")?;
        self.trees = v
            .get("trees")
            .cloned()
            .and_then(|t| serde_json::from_value(t).ok())
            .unwrap_or_default();
        self.rev = v.get("rev").and_then(Value::as_u64).unwrap_or(0);
        Ok(())
    }

    /// Builds a [`FrameRequest`] from the mirrored trees and calls the UI
    /// guest's `frame` export.
    fn frame_scene(&mut self) -> Result<Scene> {
        let req = FrameRequest {
            user: self.args.user.clone(),
            now: now_ms(),
            trees: self.trees.clone(),
        };
        let input = serde_json::to_vec(&req)?;
        let out = self.ui.call("frame", &input).context("ui frame call")?;
        serde_json::from_slice(&out).context("parse scene")
    }
}

/// The room's WS endpoint derived from the HTTP base: `http`→`ws`,
/// `https`→`wss` (the connect fails without TLS support and callers
/// fall back to HTTP).
fn ws_url(args: &ShellArgs) -> String {
    let base = args.room.trim_end_matches('/');
    let base = if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else {
        base.to_string()
    };
    format!("{base}/rooms/{}/ws", args.room_name)
}

fn http_get(url: &str) -> Result<Vec<u8>> {
    let mut resp = ureq::get(url)
        .call()
        .with_context(|| format!("GET {url}"))?;
    Ok(resp.body_mut().read_to_vec()?)
}

fn verify_hash(manifest: &Manifest, rel: &str, bytes: &[u8]) -> Result<()> {
    let expected = manifest
        .files
        .get(rel)
        .ok_or_else(|| anyhow!("manifest lacks `{rel}`"))?;
    let actual = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    if actual != *expected {
        return Err(anyhow!("sha256 mismatch for `{rel}`"));
    }
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn error_scene(message: &str) -> Scene {
    Scene {
        root: proto::Node::Text {
            text: format!("error: {message}"),
        },
    }
}
