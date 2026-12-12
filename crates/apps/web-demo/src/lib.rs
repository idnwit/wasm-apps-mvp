//! `web-demo`: the native (non-Cloudflare) counterpart of the `room`
//! worker — one axum server that gives local dev and demos the full flow
//! without wrangler/workerd.
//!
//! It mirrors the `room` crate's HTTP API exactly and serves the pack output
//! directory (`dist/` by default) statically at `/`, so
//! `{base}/{app}/manifest.json`, `{app}/server.wasm` and
//! `{app}/ui/ui.wasm` resolve to the same URL shape the worker's
//! `PACKAGE_BASE` uses. Guests run on [`host_wasmtime`] (native speed);
//! the worker uses wasmi because workerd forbids runtime wasm
//! compilation.
//!
//! # HTTP API (same as the room worker)
//!
//! - `GET  /health`                              → `ok`
//! - `GET  /rooms/{room}/apps/{app}/state`       → `{rev, trees}`
//! - `POST /rooms/{room}/apps/{app}/action`      body [`RunRequest`] → output + `rev`
//! - `GET  /rooms/{room}/apps/{app}/frame?user=&now=` → [`Scene`] JSON bytes
//!
//! # Differences from the Durable Object (MVP)
//!
//! - Guests load from the **filesystem** (`--packages-dir`), not over
//!   HTTP — same trust boundary (manifest sha256 is still verified),
//!   simpler for a local demo.
//! - Committed state is **in-memory only**: no persistence across
//!   restarts (the DO writes to storage).
//! - `--static-only` serves just the package host, for pairing with the
//!   real worker where room traffic must reach workerd.
//!
//! Guest calls are synchronous wasm execution, so each request runs on
//! the blocking pool behind a single session mutex — the same
//! serialization the single-threaded DO gets for free.
//!
//! [`Scene`]: proto::Scene

#![cfg(not(target_arch = "wasm32"))]

use app_host::{Limits, WasmInstance, WasmRuntime};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use proto::{Manifest, RunRequest};
use room_core::Room;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::path::{Component, Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex};
use tower_http::cors::CorsLayer;
use tower_http::services::ServeDir;

/// Arguments for [`run`].
#[derive(Debug)]
pub struct WebDemoArgs {
    /// Address to bind, e.g. `127.0.0.1:8080`.
    pub addr: String,
    /// Package output directory served at `/` (`<dir>/<app>/manifest.json`,
    /// `<dir>/<app>/server.wasm`, `<dir>/<app>/ui/ui.wasm`).
    pub packages_dir: PathBuf,
    /// Serve only the static package host; no `/rooms/...` API.
    pub static_only: bool,
}

/// Shared server state: lazily created per-room sessions plus the package
/// root. One [`std::sync::Mutex`] serializes all guest calls, mirroring
/// the DO's single-threaded fetch handling.
#[derive(Clone)]
struct AppState {
    sessions: Arc<Mutex<HashMap<String, RoomSession>>>,
    packages_dir: PathBuf,
}

/// One room: committed [`Room`] state plus live server/UI guest
/// instances, keyed like the DO's (`app` for the server guest,
/// `{app}#ui` for the UI guest).
struct RoomSession {
    room: Room,
    guests: HashMap<String, SendGuest>,
    packages_dir: PathBuf,
}

/// Runs the axum server until the process exits.
pub async fn run(args: WebDemoArgs) -> std::io::Result<()> {
    let state = AppState {
        sessions: Arc::new(Mutex::new(HashMap::new())),
        packages_dir: args.packages_dir.clone(),
    };
    let mut app: Router<AppState> = Router::new()
        .route("/health", get(|| async { "ok" }))
        .fallback_service(ServeDir::new(args.packages_dir));
    if !args.static_only {
        app = app
            .route("/rooms/{room}/apps/{app}/state", get(room_state))
            .route("/rooms/{room}/apps/{app}/action", post(room_action))
            .route("/rooms/{room}/apps/{app}/frame", get(room_frame));
    }
    // Demo-permissive CORS: the ui-demo page is served from a different
    // origin (e.g. a python http.server) and must reach the room API.
    // Local development only — never ship this posture to production.
    let app = app.layer(CorsLayer::permissive());
    let listener = tokio::net::TcpListener::bind(&args.addr).await?;
    println!("web-demo listening on http://{}", args.addr);
    axum::serve(listener, app.with_state(state)).await
}

async fn room_state(
    State(state): State<AppState>,
    Path((room, app)): Path<(String, String)>,
) -> Response {
    respond_json(on_session(state, room, move |s| s.state(&app)).await)
}

async fn room_action(
    State(state): State<AppState>,
    Path((room, app)): Path<(String, String)>,
    Json(req): Json<RunRequest>,
) -> Response {
    respond_json(on_session(state, room, move |s| s.action(&app, req)).await)
}

/// `frame` query: `user` (viewer identity) and `now` (room time, ms).
#[derive(Debug, Deserialize)]
struct FrameQuery {
    user: Option<String>,
    now: Option<u64>,
}

async fn room_frame(
    State(state): State<AppState>,
    Path((room, app)): Path<(String, String)>,
    Query(q): Query<FrameQuery>,
) -> Response {
    let user = q.user.unwrap_or_default();
    let now = q.now.unwrap_or(0);
    match on_session(state, room, move |s| s.frame(&app, &user, now)).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
        Err(err) => err.into_response(),
    }
}

fn respond_json(result: Result<Value, (StatusCode, String)>) -> Response {
    match result {
        Ok(v) => Json(v).into_response(),
        Err(err) => err.into_response(),
    }
}

/// Runs `f` against `room`'s session on the blocking pool: guest calls are
/// synchronous wasm execution and must not stall the async runtime. The
/// session mutex serializes rooms the way the DO's single thread does.
async fn on_session<R, F>(state: AppState, room: String, f: F) -> Result<R, (StatusCode, String)>
where
    R: Send + 'static,
    F: FnOnce(&mut RoomSession) -> Result<R, (StatusCode, String)> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let mut sessions = state.sessions.lock().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "session lock poisoned".to_string(),
            )
        })?;
        let session = sessions
            .entry(room)
            .or_insert_with(|| RoomSession::new(state.packages_dir.clone()));
        f(session)
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("blocking task: {e}"),
        )
    })?
}

impl RoomSession {
    fn new(packages_dir: PathBuf) -> Self {
        Self {
            room: Room::new(),
            guests: HashMap::new(),
            packages_dir,
        }
    }

    /// `GET .../state` → `{rev, trees}`.
    fn state(&self, app: &str) -> Result<Value, (StatusCode, String)> {
        let Some(state) = self.room.app(app) else {
            return Err((StatusCode::NOT_FOUND, "unknown app".to_string()));
        };
        Ok(json!({
            "rev": state.rev,
            "trees": state.trees,
        }))
    }

    /// `POST .../action` → guest output plus the committed `rev`.
    fn action(&mut self, app: &str, req: RunRequest) -> Result<Value, (StatusCode, String)> {
        self.ensure_guest(app, false)?;
        let guest = self.guests.get_mut(app).ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "guest missing".to_string(),
            )
        })?;
        let dispatch = self
            .room
            .dispatch(app, &mut **guest, req)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("dispatch: {e}")))?;
        let mut value = serde_json::to_value(&dispatch.output)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("encode: {e}")))?;
        value["rev"] = json!(dispatch.rev);
        Ok(value)
    }

    /// `GET .../frame?user=&now=` → the UI guest's scene bytes.
    fn frame(&mut self, app: &str, user: &str, now: u64) -> Result<Vec<u8>, (StatusCode, String)> {
        self.ensure_guest(app, true)?;
        let input = self
            .room
            .frame_input(app, user, now)
            .ok_or_else(|| (StatusCode::NOT_FOUND, "unknown app".to_string()))?;
        let input = serde_json::to_vec(&input).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("encode frame: {e}"),
            )
        })?;
        let guest = self.guests.get_mut(&ui_key(app)).ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "ui guest missing".to_string(),
            )
        })?;
        guest
            .call("frame", &input)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("frame: {e}")))
    }

    /// Loads `app`'s server (`ui == false`) or UI (`ui == true`) guest if
    /// not already cached: reads the package from the filesystem, verifies
    /// sha256 against the manifest, instantiates on wasmtime and restores
    /// committed state. Mirrors the DO's `ensure_guest`.
    fn ensure_guest(&mut self, app: &str, ui: bool) -> Result<(), (StatusCode, String)> {
        let key = if ui { ui_key(app) } else { app.to_string() };
        if self.guests.contains_key(&key) {
            return Ok(());
        }
        let err = |m: String| (StatusCode::BAD_GATEWAY, format!("load guest: {m}"));
        let dir = self.app_dir(app)?;
        let manifest: Manifest = serde_json::from_slice(
            &std::fs::read(dir.join("manifest.json"))
                .map_err(|e| err(format!("read manifest: {e}")))?,
        )
        .map_err(|e| err(format!("parse manifest: {e}")))?;
        let (rel, wasm_path) = if ui {
            ("ui/ui.wasm", dir.join("ui").join("ui.wasm"))
        } else {
            ("server.wasm", dir.join("server.wasm"))
        };
        let wasm = std::fs::read(&wasm_path).map_err(|e| err(format!("read {rel}: {e}")))?;
        verify_hash(&manifest, rel, &wasm).map_err(err)?;
        let mut rt = host_wasmtime::Wasmtime::new().map_err(|e| err(e.to_string()))?;
        let mut inst = rt
            .instantiate(&wasm, &Limits::default())
            .map_err(|e| err(e.to_string()))?;
        if !ui {
            // Only server guests hold state: UI guests are pure frame
            // functions of their input and need no restore.
            self.room.register(app);
            self.room
                .restore(app, inst.as_mut())
                .map_err(|e| err(format!("restore: {e}")))?;
        }
        self.guests.insert(key, SendGuest(inst));
        Ok(())
    }

    /// `<packages_dir>/<app>`; accepts only a single normal path component
    /// so `..` cannot escape the package root.
    fn app_dir(&self, app: &str) -> Result<PathBuf, (StatusCode, String)> {
        let path = FsPath::new(app);
        let single = path.components().count() == 1
            && matches!(path.components().next(), Some(Component::Normal(_)));
        if single {
            Ok(self.packages_dir.join(app))
        } else {
            Err((StatusCode::BAD_REQUEST, format!("bad app id `{app}`")))
        }
    }
}

fn ui_key(app: &str) -> String {
    format!("{app}#ui")
}

/// A guest instance safe to move between threads.
///
/// `Box<dyn WasmInstance>` is `!Send` only because the port carries no
/// `Send` bound (workerd hosts are single-threaded); the wasmtime
/// adapter's instances own a `Store` and are `Send` in practice —
/// wasmtime itself asserts `Store<()>: Send + Sync`. All access is
/// serialized by the session mutex, one `spawn_blocking` call at a time.
struct SendGuest(Box<dyn WasmInstance>);

// SAFETY: see `SendGuest` docs — wasmtime instances are `Send` and guest
// calls never run concurrently (session mutex + blocking pool).
unsafe impl Send for SendGuest {}

impl Deref for SendGuest {
    type Target = dyn WasmInstance;

    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

impl DerefMut for SendGuest {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut *self.0
    }
}

/// sha256 check ported from the room worker (private there): every wasm
/// file must match the hash its manifest entry declares.
fn verify_hash(manifest: &Manifest, rel: &str, bytes: &[u8]) -> Result<(), String> {
    let expected = manifest
        .files
        .get(rel)
        .ok_or_else(|| format!("manifest lacks `{rel}`"))?;
    let actual = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    if actual != *expected {
        return Err(format!("sha256 mismatch for `{rel}`"));
    }
    Ok(())
}
