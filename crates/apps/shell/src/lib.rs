//! Desktop shell: a GPUI window that runs one wasm app package.
//!
//! The shell is a **client**: it fetches the package (`manifest.json` +
//! `ui/ui.wasm`) and the room's committed state over HTTP, instantiates the
//! UI guest on wasmtime, renders each `frame` scene through [`ui_gpui`],
//! and posts button actions back to the room worker. Committed trees are
//! mirrored locally from `state` + action responses.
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
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};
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
    args: ShellArgs,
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

/// Boots the GPUI app and blocks until the window closes.
pub fn run(args: ShellArgs) -> Result<()> {
    let mut session = load_session(&args)?;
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
    let trees = match http_get(&state_url) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v.get("trees").cloned())
            .and_then(|t| serde_json::from_value(t).ok())
            .unwrap_or_default(),
        Err(_) => BTreeMap::new(),
    };

    let mut rt = host_wasmtime::Wasmtime::new().context("wasmtime runtime")?;
    let ui = rt
        .instantiate(&ui_wasm, &Limits::default())
        .context("instantiate ui.wasm")?;
    Ok(Session {
        ui,
        trees,
        args: args.clone(),
    })
}

impl Session {
    /// Posts one action to the room, mirrors the returned changes into the
    /// local tree map and re-renders the scene.
    fn handle_action(&mut self, action: &Value) -> Result<Scene> {
        let url = format!(
            "{}/rooms/{}/apps/{}/action",
            self.args.room.trim_end_matches('/'),
            self.args.room_name,
            self.args.app
        );
        let req = RunRequest {
            ctx: Ctx {
                actor: "user".into(),
                id: self.args.user.clone(),
                role: Role::User,
                now: now_ms(),
            },
            action: action.clone(),
        };
        let mut resp = ureq::post(&url)
            .send_json(&req)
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
        if value.get("status").and_then(Value::as_str) == Some("err") {
            let error = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(anyhow!("room rejected action: {error}"));
        }
        self.frame_scene()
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
