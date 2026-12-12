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
//! - `GET  /apps`                                → `{"apps":[{id,pkg,source}]}` catalog
//! - `GET  /rooms/{room}/state`                  → room-domain `{rev, trees}` (PT-0008)
//! - `POST /rooms/{room}/apps`                   body `{"app","pkg"?}` → install into
//!   the managed room domain; `{rev, changes}` back, deltas broadcast as
//!   `changes{domain:"room"}`. `pkg` defaults to `{public-base}/{app}`
//!   locally or the registry entry's `pkg_base` with `--registry-url`;
//!   the package is verified (manifest + sha256) before commit — guest
//!   instantiation stays lazy.
//! - `DELETE /rooms/{room}/apps/{app}`           → uninstall: removes the
//!   registry path, bumps room rev, drops guest instances and the app
//!   domain (state loss — PT-0008 MVP); `{rev, changes}` back.
//! - `GET  /rooms/{room}/apps/{app}/state`       → `{rev, trees}`
//! - `POST /rooms/{room}/apps/{app}/action`      body [`RunRequest`] → output + `rev`
//!   (`ctx.now` is always server-stamped; `ctx.id`/`actor` pass through
//!   self-declared unless an `X-Client-Id` header or `client_id` body
//!   field is sent — HTTP has no session until the auth layer, PT-0009)
//! - `GET  /rooms/{room}/apps/{app}/frame?user=&now=` → [`Scene`] JSON bytes
//! - `GET  /rooms/{room}/ws`                     → WebSocket delta-sync + presence (below)
//!
//! # WebSocket delta-sync + presence (`/rooms/{room}/ws`)
//!
//! On connect the transport issues a session id and the server sends
//! `{"type":"hello","room":..,"client_id":"c1","room_rev":N,"apps":[{"id":..,"pkg":..,"source":..}]}`
//! where `apps` is the package catalog fetched fresh per connect — a
//! `--packages-dir` filesystem scan by default (every subdirectory with
//! a `manifest.json`, sorted by `id`; `pkg` is `{public-base}/{id}`,
//! `source:"local"`), or the PT-0007 registry's `index.json` when
//! `--registry-url` is set (`pkg` is the entry's `pkg_base`,
//! `source:"registry"`) — and `room_rev` is the managed
//! room domain's revision (PT-0008) so a reconnecting client can skip the
//! `GET /rooms/{room}/state` refetch when it already holds that rev.
//! `client_id` is `c{n}` per room, issued once per connection — the
//! client never picks it (PT-0009).
//!
//! Client text frames are `{"type":"action","app":..,"req":<RunRequest>}`
//! and `{"type":"identify","name":..}` (self-declared display name,
//! cosmetic). Before every dispatch the server re-stamps `req.ctx.id`
//! (the session `client_id`), `req.ctx.actor` (display name or
//! `client_id`) and `req.ctx.now` (server room time in ms, monotonic per
//! room) — client claims in those fields are discarded, not merged.
//! `ctx.role` still passes through: no auth layer assigns roles yet.
//!
//! A successful dispatch — over WS *or* HTTP `/action` — broadcasts
//! `{"type":"changes","domain":..,"app":..,"rev":..,"changes":[<Change>]}`
//! to every subscriber of the room and answers the sender
//! `{"type":"action_result","app":..,"ok":true,"rev":..,"output":..}` or
//! `{"type":"action_result","app":..,"ok":false,"error":..}`.
//! `domain` is the PT-0008 sync-domain tag: the app id for guest-domain
//! commits, `"room"` for managed-domain commits (install/uninstall).
//! `app` is the pre-PT-0008 field kept for wire compatibility — it
//! carries the same value as `domain` and is deprecated; new clients
//! must read `domain`. Non-action frames get `{"type":"error","error":..}`.
//!
//! Presence is ephemeral and travels on the same subscriber broadcast as
//! a distinct frame kind — it never enters room state, never bumps `rev`,
//! never replays. On connect the joiner gets a roster snapshot
//! `{"type":"presence_state","members":[{"client_id":..,"name"?}...]}`
//! (snapshot chosen over stream-derived so late joiners need no catch-up)
//! and every subscriber, joiner included, gets
//! `{"type":"presence","event":"join","client_id":..,"name"?}`;
//! disconnect broadcasts `{"type":"presence","event":"leave",
//! "client_id":..}`. `identify` re-broadcasts `join` with `name` — join
//! is an upsert keyed by `client_id`. Lagged `changes` subscribers
//! resync via `/state`.
//!
//! # Differences from the Durable Object (MVP)
//!
//! - Guests load from the **filesystem** (`--packages-dir`) by default,
//!   or over **HTTP** from a PT-0007 static registry (`--registry-url`:
//!   catalog = `{url}/index.json` fetched per call, guests fetch
//!   `{pkg_base}/manifest.json` + artifacts — the same fetch-by-URL path
//!   the room DO uses). Either way the manifest sha256 is verified.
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
    extract::{
        Path, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use proto::{Change, Manifest, RunOutput, RunRequest};
use room_core::{Managed, ROOM_DOMAIN, Room, RoomError, Uninstall};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::ops::{Deref, DerefMut};
use std::path::{Component, Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;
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
    /// Explicit public base URL for WS `hello` package links
    /// (e.g. `http://localhost:8099`). `None` derives `http://{Host}`
    /// from each upgrade request.
    pub public_url: Option<String>,
    /// PT-0007 static registry base URL (e.g.
    /// `https://idnwit.github.io/wasm-apps-mvp`): when set, the catalog
    /// comes from `{url}/index.json` and guests load packages over HTTP
    /// instead of from `packages_dir`.
    pub registry_url: Option<String>,
}

/// Where the package catalog and guest bytes come from. Local mode is
/// the default; registry mode is the PT-0007 consume path — both are
/// additive: `--packages-dir` still serves `dist/` statically either way.
#[derive(Clone)]
enum PackageSource {
    /// `--packages-dir`: `catalog` scans the directory per call and
    /// guests read `manifest.json`/wasm files off the filesystem.
    Local(PathBuf),
    /// `--registry-url`: `catalog` fetches `{url}/index.json` per call
    /// and guests fetch `{pkg_base}/manifest.json` + artifacts over
    /// HTTP — the same fetch-by-URL path the room DO uses.
    Registry(String),
}

/// Shared server state: lazily created per-room sessions, per-room
/// WebSocket broadcast senders and the package root. One
/// [`std::sync::Mutex`] serializes all guest calls, mirroring the DO's
/// single-threaded fetch handling.
#[derive(Clone)]
struct AppState {
    sessions: Arc<Mutex<HashMap<String, RoomSession>>>,
    /// Room name → `changes` fan-out. Senders live for the process so a
    /// room's channel survives between subscribers; messages sent with
    /// zero subscribers are dropped (late joiners resync via `/state`).
    broadcasters: Arc<Mutex<HashMap<String, broadcast::Sender<String>>>>,
    /// Room name → live WS presence roster and `c{n}` id allocator
    /// (PT-0009). Entries live for the process so ids never repeat, even
    /// after a room's roster empties.
    presence: Arc<Mutex<HashMap<String, RoomPresence>>>,
    source: PackageSource,
    public_url: Option<String>,
}

/// Per-room presence state (PT-0009): the session-id allocator plus the
/// live member set behind `presence`/`presence_state` frames.
#[derive(Default)]
struct RoomPresence {
    /// Next sequence number; the first id issued in a room is `c1`.
    next: u64,
    /// Live members: `client_id` → self-declared display name (`None`
    /// until `identify`). `BTreeMap` keeps roster order deterministic.
    members: BTreeMap<String, Option<String>>,
}

/// One roster entry in `presence_state` / `presence` frames. `name` is
/// omitted until the member sends `identify`.
#[derive(Debug, Serialize)]
struct PresenceMember {
    /// Transport-issued session id (`c{n}` per room).
    client_id: String,
    /// Self-declared display name — cosmetic, untrusted.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

/// One room: committed [`Room`] state plus live server/UI guest
/// instances, keyed like the DO's (`app` for the server guest,
/// `{app}#ui` for the UI guest).
struct RoomSession {
    room: Room,
    guests: HashMap<String, SendGuest>,
    source: PackageSource,
    /// Highest room time issued so far; [`RoomSession::next_now`] never
    /// returns less (PT-0009: `now` is monotonic within the scope).
    now: u64,
}

/// Runs the axum server until the process exits.
pub async fn run(args: WebDemoArgs) -> std::io::Result<()> {
    let state = AppState {
        sessions: Arc::new(Mutex::new(HashMap::new())),
        broadcasters: Arc::new(Mutex::new(HashMap::new())),
        presence: Arc::new(Mutex::new(HashMap::new())),
        source: match &args.registry_url {
            Some(url) => PackageSource::Registry(url.trim_end_matches('/').to_string()),
            None => PackageSource::Local(args.packages_dir.clone()),
        },
        public_url: args.public_url.clone(),
    };
    let mut app: Router<AppState> = Router::new()
        .route("/health", get(|| async { "ok" }))
        .fallback_service(ServeDir::new(args.packages_dir));
    if !args.static_only {
        app = app
            .route("/apps", get(apps_catalog))
            .route("/rooms/{room}/state", get(room_domain_state))
            .route("/rooms/{room}/apps", post(room_install))
            .route("/rooms/{room}/apps/{app}", delete(room_uninstall))
            .route("/rooms/{room}/apps/{app}/state", get(room_state))
            .route("/rooms/{room}/apps/{app}/action", post(room_action))
            .route("/rooms/{room}/apps/{app}/frame", get(room_frame))
            .route("/rooms/{room}/ws", get(room_ws));
    }
    // Demo-permissive CORS: the ui-demo page is served from a different
    // origin (e.g. a python http.server) and must reach the room API.
    // Local development only — never ship this posture to production.
    let app = app.layer(CorsLayer::permissive());
    let listener = tokio::net::TcpListener::bind(&args.addr).await?;
    println!("web-demo listening on http://{}", args.addr);
    axum::serve(listener, app.with_state(state)).await
}

/// `GET /apps` → `{"apps":[{id,pkg,source}]}`: the package catalog as
/// plain JSON — the HTTP-only counterpart of the WS `hello` apps array,
/// for clients that cannot (or choose not to) open a socket. `pkg`
/// links resolve like `hello`'s: the registry entry's `pkg_base` in
/// registry mode, else `--public-url` or the request's Host header.
async fn apps_catalog(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let base = state.package_base(&headers);
    let apps = catalog_apps(&state, &base).await;
    respond_json(Ok(json!({ "apps": apps })))
}

/// `GET /rooms/{room}/state` → the managed room domain's `{rev, trees}`
/// (PT-0008): room metadata plus the installed-app registry at
/// `apps/{app}` paths. Per-app state stays at
/// `/rooms/{room}/apps/{app}/state`.
async fn room_domain_state(State(state): State<AppState>, Path(room): Path<String>) -> Response {
    respond_json(on_session(state, room, |s| s.room_state()).await)
}

/// `POST /rooms/{room}/apps` body — install request (PT-0008). `pkg` is
/// the package base URL recorded in the managed domain; absent, it
/// defaults to `{public-base}/{app}` locally or the registry entry's
/// `pkg_base` with `--registry-url` (PT-0007). Either way it is the
/// link handed to clients — guests load keyed by app id (MVP).
#[derive(Debug, Deserialize)]
struct InstallBody {
    /// App id: a single path segment, not the reserved `"room"` domain.
    app: String,
    /// Package base URL override; informational for clients — guests
    /// still resolve the package by app id via the active
    /// [`PackageSource`] (MVP).
    pkg: Option<String>,
}

/// `POST /rooms/{room}/apps` → install `app` into the managed room
/// domain. Host operation, not a guest action: the package is verified
/// (manifest + sha256, same checks `ensure_guest` runs lazily) so a bad
/// package fails fast, then the commit broadcasts as
/// `changes{domain:"room"}` like any other domain delta.
async fn room_install(
    State(state): State<AppState>,
    Path(room): Path<String>,
    headers: HeaderMap,
    Json(body): Json<InstallBody>,
) -> Response {
    let InstallBody { app, pkg } = body;
    let pkg = match pkg {
        Some(pkg) => pkg,
        None => match state.default_pkg(&headers, &app).await {
            Ok(pkg) => pkg,
            Err(err) => return err.into_response(),
        },
    };
    let result = on_session(state.clone(), room.clone(), move |s| s.install(&app, &pkg)).await;
    match result {
        Ok(m) => {
            state.broadcast_domain(&room, ROOM_DOMAIN, m.rev, &m.changes);
            respond_json(Ok(json!({ "rev": m.rev, "changes": m.changes })))
        }
        Err(err) => err.into_response(),
    }
}

/// `DELETE /rooms/{room}/apps/{app}` → uninstall: removes the registry
/// path, drops the guest instances and the app domain (state loss —
/// PT-0008 MVP). Broadcasts the managed-domain delete like install.
async fn room_uninstall(
    State(state): State<AppState>,
    Path((room, app)): Path<(String, String)>,
) -> Response {
    let result = on_session(state.clone(), room.clone(), move |s| s.uninstall(&app)).await;
    match result {
        Ok(u) => {
            state.broadcast_domain(&room, ROOM_DOMAIN, u.rev, &u.changes);
            respond_json(Ok(json!({ "rev": u.rev, "changes": u.changes })))
        }
        Err(err) => err.into_response(),
    }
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
    headers: HeaderMap,
    Json(value): Json<Value>,
) -> Response {
    // Optional self-declared client id: HTTP has no session, so until the
    // auth layer issues tokens this only namespaces `ctx.id`/`ctx.actor`
    // when the caller volunteers it (PT-0009 "Identity is not
    // authentication"). `ctx.now` is always server-stamped below.
    let declared = headers
        .get("x-client-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .or_else(|| {
            value
                .get("client_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let mut req: RunRequest = match serde_json::from_value(value) {
        Ok(req) => req,
        Err(e) => {
            return (StatusCode::BAD_REQUEST, format!("bad RunRequest: {e}")).into_response();
        }
    };
    let session_app = app.clone();
    let result = on_session(state.clone(), room.clone(), move |s| {
        req.ctx.now = s.next_now();
        if let Some(id) = declared {
            req.ctx.id = id.clone();
            req.ctx.actor = id;
        }
        // Without a declared id, `ctx.id`/`actor` pass through
        // self-declared — the documented HTTP-identity gap (PT-0009).
        s.dispatch(&session_app, req)
    })
    .await;
    match result {
        Ok(d) => {
            // HTTP commits fan out to WS watchers exactly like WS ones.
            state.broadcast_changes(&room, &app, &d);
            respond_json(action_response(&d))
        }
        Err(err) => err.into_response(),
    }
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
            .or_insert_with(|| RoomSession::new(state.source.clone()));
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
    fn new(source: PackageSource) -> Self {
        Self {
            room: Room::new(),
            guests: HashMap::new(),
            source,
            now: 0,
        }
    }

    /// Issues the next room time for `ctx.now` stamping (PT-0009):
    /// server wall-clock milliseconds, clamped so it never goes back
    /// within the room even if the wall clock does.
    fn next_now(&mut self) -> u64 {
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.now = self.now.max(wall);
        self.now
    }

    /// `GET /rooms/{room}/state` → the managed room domain's `{rev, trees}`
    /// (PT-0008): room metadata plus the installed-app registry.
    fn room_state(&self) -> Result<Value, (StatusCode, String)> {
        let domain = self.room.room_domain();
        Ok(json!({
            "rev": domain.rev,
            "trees": domain.trees,
        }))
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

    /// `POST /rooms/{room}/apps` → verify the package eagerly (fail fast
    /// on a bad one), then commit the install into the managed domain
    /// (PT-0008). Returns the managed commit for the caller to broadcast.
    fn install(&mut self, app: &str, pkg: &str) -> Result<Managed, (StatusCode, String)> {
        // Reject bad and reserved ids before touching the filesystem;
        // `room_core` re-checks the reserved id as a backstop.
        if !valid_app_id(app) || app == ROOM_DOMAIN {
            return Err((StatusCode::BAD_REQUEST, format!("bad app id `{app}`")));
        }
        self.verify_package(app)?;
        self.room.install(app, pkg).map_err(|e| match e {
            RoomError::ReservedApp(_) => (StatusCode::BAD_REQUEST, e.to_string()),
            other => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("install: {other}"),
            ),
        })
    }

    /// `DELETE /rooms/{room}/apps/{app}` → remove the registry record and
    /// destroy the guest domain plus its live guest instances (PT-0008
    /// MVP: uninstall loses state). Returns the managed commit.
    fn uninstall(&mut self, app: &str) -> Result<Uninstall, (StatusCode, String)> {
        if !valid_app_id(app) {
            return Err((StatusCode::BAD_REQUEST, format!("bad app id `{app}`")));
        }
        let u = self.room.uninstall(app);
        // Drop both guest kinds unconditionally: `remove` on an absent
        // key is a no-op and this also clears guests orphaned by an
        // earlier inconsistent state.
        self.guests.remove(app);
        self.guests.remove(&ui_key(app));
        Ok(u)
    }

    /// Eager package check for install (PT-0008): loads the package
    /// through the active [`PackageSource`] and verifies the sha256 of
    /// every served wasm file — `server.wasm` always, `ui/ui.wasm` when
    /// present or declared — the same checks [`RoomSession::ensure_guest`]
    /// runs lazily, so a broken package fails before it reaches the
    /// managed domain.
    fn verify_package(&self, app: &str) -> Result<(), (StatusCode, String)> {
        let pkg = self.load_package(app)?;
        verify_loaded(&pkg).map_err(|m| (StatusCode::BAD_GATEWAY, format!("package: {m}")))
    }

    /// Runs `req` through `app`'s server guest: the single code path both
    /// `POST .../action` and the `/ws` action message share.
    fn dispatch(&mut self, app: &str, req: RunRequest) -> Result<Dispatched, (StatusCode, String)> {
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
        Ok(Dispatched {
            output: dispatch.output,
            rev: dispatch.rev,
        })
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
    /// not already cached: loads the package through the active
    /// [`PackageSource`], verifies sha256 against the manifest,
    /// instantiates on wasmtime and restores committed state. Mirrors
    /// the DO's `ensure_guest`.
    fn ensure_guest(&mut self, app: &str, ui: bool) -> Result<(), (StatusCode, String)> {
        // PT-0008: `room` is the managed domain's sync id — a guest domain
        // under it would fold into the wrong client mirror.
        if app == ROOM_DOMAIN {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("app id `{app}` is reserved for the room domain"),
            ));
        }
        let key = if ui { ui_key(app) } else { app.to_string() };
        if self.guests.contains_key(&key) {
            return Ok(());
        }
        let err = |m: String| (StatusCode::BAD_GATEWAY, format!("load guest: {m}"));
        let pkg = self.load_package(app)?;
        let (rel, wasm) = guest_wasm(&pkg, ui).map_err(err)?;
        verify_hash(&pkg.manifest, rel, wasm).map_err(err)?;
        let mut rt = host_wasmtime::Wasmtime::new().map_err(|e| err(e.to_string()))?;
        let mut inst = rt
            .instantiate(wasm, &Limits::default())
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

    /// Loads `app`'s manifest plus `server.wasm` (required) and
    /// `ui/ui.wasm` (optional — `None` when not served) through the
    /// active [`PackageSource`]. Hash verification is left to the
    /// callers so each checks exactly the files it needs.
    fn load_package(&self, app: &str) -> Result<LoadedPackage, (StatusCode, String)> {
        match self.package_location(app)? {
            PackageLocation::Dir(dir) => load_local_package(&dir),
            PackageLocation::Url(base) => load_remote_package(&base),
        }
    }

    /// Resolves where `app`'s package bytes come from. `app` must be a
    /// single normal path component either way — it becomes a directory
    /// name locally and an index lookup key (recorded at `apps/{app}`
    /// in the managed domain) in registry mode.
    fn package_location(&self, app: &str) -> Result<PackageLocation, (StatusCode, String)> {
        if !valid_app_id(app) {
            return Err((StatusCode::BAD_REQUEST, format!("bad app id `{app}`")));
        }
        match &self.source {
            PackageSource::Local(dir) => Ok(PackageLocation::Dir(dir.join(app))),
            PackageSource::Registry(url) => {
                // The index is a hint, not trust (PT-0007): a stale or
                // wrong entry only makes the fetch fail or point at
                // another package — sha256 verify still gates loading.
                // Guests are cached, so this runs once per app per room.
                let index = fetch_index(url)
                    .map_err(|e| (StatusCode::BAD_GATEWAY, format!("registry index: {e}")))?;
                index
                    .entries
                    .iter()
                    .find(|e| e.id == app)
                    .map(|e| PackageLocation::Url(e.pkg_base.trim_end_matches('/').to_string()))
                    .ok_or_else(|| {
                        (
                            StatusCode::NOT_FOUND,
                            format!("app `{app}` not in registry index"),
                        )
                    })
            }
        }
    }
}

/// One app's package bytes however [`PackageSource`] provides them.
struct LoadedPackage {
    /// Parsed `manifest.json`.
    manifest: Manifest,
    /// `server.wasm` — always required.
    server: Vec<u8>,
    /// `ui/ui.wasm` — `None` when the package does not serve one.
    ui: Option<Vec<u8>>,
}

/// Resolved package location for one app id.
enum PackageLocation {
    /// `<packages-dir>/<app>` — local mode.
    Dir(PathBuf),
    /// `pkg_base` URL from the registry index — registry mode; package
    /// files resolve at `{pkg_base}/manifest.json`, `{pkg_base}/server.wasm`
    /// and `{pkg_base}/ui/ui.wasm`.
    Url(String),
}

/// Reads `<dir>/{manifest.json,server.wasm,ui/ui.wasm}`. A missing
/// `ui/ui.wasm` is `None`, not an error — `verify_loaded` and
/// `ensure_guest` judge it against the manifest.
fn load_local_package(dir: &FsPath) -> Result<LoadedPackage, (StatusCode, String)> {
    let missing = |m: String| (StatusCode::NOT_FOUND, format!("package {m}"));
    let bad = |m: String| (StatusCode::BAD_GATEWAY, format!("package {m}"));
    let manifest: Manifest = serde_json::from_slice(
        &std::fs::read(dir.join("manifest.json")).map_err(|e| missing(format!("manifest: {e}")))?,
    )
    .map_err(|e| bad(format!("manifest: {e}")))?;
    let server =
        std::fs::read(dir.join("server.wasm")).map_err(|e| missing(format!("server.wasm: {e}")))?;
    let ui = std::fs::read(dir.join("ui").join("ui.wasm")).ok();
    Ok(LoadedPackage {
        manifest,
        server,
        ui,
    })
}

/// Fetches `{base}/manifest.json`, `{base}/server.wasm` and
/// `{base}/ui/ui.wasm` over HTTP — the room DO's `fetch_package` ported
/// to blocking ureq (this code already runs on the blocking pool).
fn load_remote_package(base: &str) -> Result<LoadedPackage, (StatusCode, String)> {
    let bad = |m: String| (StatusCode::BAD_GATEWAY, format!("package {m}"));
    let base = base.trim_end_matches('/');
    let manifest: Manifest = fetch_pkg_json(&format!("{base}/manifest.json"))
        .map_err(|e| bad(format!("manifest: {e}")))?;
    let server = fetch_pkg_bytes(&format!("{base}/server.wasm"))
        .map_err(|e| bad(format!("server.wasm: {e}")))?;
    let ui = fetch_pkg_bytes_opt(&format!("{base}/ui/ui.wasm"))
        .map_err(|e| bad(format!("ui/ui.wasm: {e}")))?;
    Ok(LoadedPackage {
        manifest,
        server,
        ui,
    })
}

/// The wasm file [`RoomSession::ensure_guest`] verifies and instantiates:
/// `server.wasm` for server guests, `ui/ui.wasm` for UI guests — `Err`
/// when a UI guest is requested of a package that serves none.
fn guest_wasm(pkg: &LoadedPackage, ui: bool) -> Result<(&'static str, &[u8]), String> {
    if ui {
        pkg.ui
            .as_deref()
            .map(|wasm| ("ui/ui.wasm", wasm))
            .ok_or_else(|| "package has no ui/ui.wasm".to_string())
    } else {
        Ok(("server.wasm", pkg.server.as_slice()))
    }
}

/// Install-time package check: every served wasm file must match its
/// manifest sha256, and a manifest-declared `ui/ui.wasm` must actually
/// be served — the same rules the room DO's `verify_package` applies.
fn verify_loaded(pkg: &LoadedPackage) -> Result<(), String> {
    verify_hash(&pkg.manifest, "server.wasm", &pkg.server)?;
    match &pkg.ui {
        Some(ui) => verify_hash(&pkg.manifest, "ui/ui.wasm", ui)?,
        // Declared but not served = broken package; neither declared
        // nor served = a server-only app.
        None if pkg.manifest.files.contains_key("ui/ui.wasm") => {
            return Err("package declares ui/ui.wasm but it was not served".to_string());
        }
        None => {}
    }
    Ok(())
}

/// `app` must be a single normal path component — one directory name
/// under the package root, so `..` and nested paths cannot escape it.
fn valid_app_id(app: &str) -> bool {
    let path = FsPath::new(app);
    path.components().count() == 1 && matches!(path.components().next(), Some(Component::Normal(_)))
}

/// A completed dispatch, shared by the HTTP and WebSocket callers so both
/// report identical outcomes.
struct Dispatched {
    /// What the guest answered ([`RunOutput`]: `ok` carries the committed
    /// changes, `err` the rejection reason).
    output: RunOutput,
    /// Committed revision after this dispatch (unchanged on rejection).
    rev: u64,
}

/// The `POST .../action` body: guest output plus the committed `rev` —
/// the same shape the room worker returns.
fn action_response(d: &Dispatched) -> Result<Value, (StatusCode, String)> {
    let mut value = serde_json::to_value(&d.output)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("encode: {e}")))?;
    value["rev"] = json!(d.rev);
    Ok(value)
}

impl AppState {
    /// Subscribes `room`'s `changes` channel, creating it on first use.
    /// A poisoned mutex still yields usable senders, so recover the guard.
    fn subscribe(&self, room: &str) -> broadcast::Receiver<String> {
        let mut map = self.broadcasters.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(room.to_string())
            .or_insert_with(|| broadcast::channel(BROADCAST_CAPACITY).0)
            .subscribe()
    }

    /// Queues one already-encoded frame for every `room` subscriber.
    /// Best-effort: no subscribers or a lagging queue just drops it —
    /// clients resync via `/state`.
    fn broadcast(&self, room: &str, frame: String) {
        let map = self.broadcasters.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = map.get(room) {
            let _ = tx.send(frame);
        }
    }

    /// Broadcasts the `changes` frame for a successful dispatch. Rejected
    /// actions (`RunOutput::Err`) committed nothing, so they fan out
    /// nothing — HTTP and WS dispatches are covered alike.
    fn broadcast_changes(&self, room: &str, app: &str, d: &Dispatched) {
        if let RunOutput::Ok { changes } = &d.output {
            self.broadcast_domain(room, app, d.rev, changes);
        }
    }

    /// Broadcasts one domain's commit as a `changes` frame (PT-0008):
    /// `domain` tags the sync domain the delta belongs to — the app id
    /// for guest domains, [`ROOM_DOMAIN`] for the managed domain.
    /// `app` repeats the same value for pre-PT-0008 clients and is
    /// deprecated; it is removed once clients read `domain`.
    fn broadcast_domain(&self, room: &str, domain: &str, rev: u64, changes: &[Change]) {
        self.broadcast(
            room,
            json!({
                "type": "changes",
                "domain": domain,
                // Deprecated pre-PT-0008 field: identical to `domain`,
                // kept so current clients keep working until they migrate.
                "app": domain,
                "rev": rev,
                "changes": changes,
            })
            .to_string(),
        );
    }

    /// Registers a new WS connection in `room`'s roster and returns its
    /// transport-issued `client_id` (`c{n}`) plus the roster snapshot for
    /// the joiner's `presence_state` frame (PT-0009).
    fn presence_join(&self, room: &str) -> (String, Vec<PresenceMember>) {
        let mut map = self.presence.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(room.to_string()).or_default();
        entry.next += 1;
        let client_id = format!("c{}", entry.next);
        entry.members.insert(client_id.clone(), None);
        let members = entry
            .members
            .iter()
            .map(|(id, name)| PresenceMember {
                client_id: id.clone(),
                name: name.clone(),
            })
            .collect();
        (client_id, members)
    }

    /// Removes `client_id` from `room`'s roster on disconnect. The room's
    /// `next` counter survives so ids are never reused (PT-0009).
    fn presence_leave(&self, room: &str, client_id: &str) {
        let mut map = self.presence.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(room) {
            entry.members.remove(client_id);
        }
    }

    /// Records the self-declared display name from `identify`. No-op when
    /// the member already left (its socket is closing anyway).
    fn presence_rename(&self, room: &str, client_id: &str, name: &str) {
        let mut map = self.presence.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = map
            .get_mut(room)
            .and_then(|entry| entry.members.get_mut(client_id))
        {
            *slot = Some(name.to_string());
        }
    }

    /// The package-host base for `hello` `pkg` links: `--public-url` when
    /// given, else `http://{Host}` of the upgrade request.
    fn package_base(&self, headers: &HeaderMap) -> String {
        if let Some(url) = &self.public_url {
            return url.trim_end_matches('/').to_string();
        }
        let host = headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("localhost");
        format!("http://{host}")
    }

    /// The `pkg` an install records when the body omits it: local mode
    /// links `{public-base}/{app}` like the catalog; registry mode links
    /// the index entry's `pkg_base` (PT-0007), resolved now so an app
    /// the registry does not list fails before the commit.
    async fn default_pkg(
        &self,
        headers: &HeaderMap,
        app: &str,
    ) -> Result<String, (StatusCode, String)> {
        match &self.source {
            PackageSource::Local(_) => Ok(format!("{}/{app}", self.package_base(headers))),
            PackageSource::Registry(url) => {
                let url = url.clone();
                let app = app.to_string();
                tokio::task::spawn_blocking(move || registry_pkg_base(&url, &app))
                    .await
                    .map_err(|e| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("blocking task: {e}"),
                        )
                    })?
            }
        }
    }
}

/// `GET /rooms/{room}/ws` → WebSocket upgrade. The room name comes from
/// the path; the session is created lazily on the first action exactly
/// like the HTTP routes.
async fn room_ws(
    State(state): State<AppState>,
    Path(room): Path<String>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let base = state.package_base(&headers);
    ws.on_upgrade(move |socket| ws_session(socket, state, room, base))
}

/// The `{"type":"action","app","req"}` client→server frame; serde
/// ignores the `type` tag checked by the caller. `{"type":"identify"}`
/// is handled separately before this decode.
#[derive(Debug, Deserialize)]
struct WsAction {
    /// App id the action targets.
    app: String,
    /// Exactly [`RunRequest`].
    req: RunRequest,
}

/// Per-connection session identity issued by the transport (PT-0009):
/// `client_id` is server-assigned (`c{n}` per room) and is the only id
/// stamped into `ctx.id`; `name` is the self-declared display name from
/// `identify` — cosmetic, used for presence and as `ctx.actor`, never
/// as `ctx.id`.
struct WsIdentity {
    /// Transport-issued session id for this connection in this room.
    client_id: String,
    /// Self-declared display name, `None` until `identify`.
    name: Option<String>,
}

/// Queued `changes` frames per room before a slow subscriber starts
/// missing them (it then resyncs via `/state`).
const BROADCAST_CAPACITY: usize = 256;

/// One `/rooms/{room}/ws` connection: issue the session id, send `hello`
/// and the `presence_state` roster snapshot, broadcast `presence` join,
/// then relay client messages and room broadcasts until the socket dies;
/// on every exit path the roster entry is removed and `leave` broadcast.
/// Client messages are handled one at a time — guest execution is
/// serialized by the session mutex anyway, and the socket is never sent
/// on while the session lock is held.
async fn ws_session(socket: WebSocket, state: AppState, room: String, base: String) {
    let mut rx = state.subscribe(&room);
    let (mut sink, mut stream) = socket.split();
    // PT-0009: the transport issues the session id at connect; the client
    // never picks or echoes it back — the socket→id mapping is this
    // function's `identity`.
    let (client_id, members) = state.presence_join(&room);
    let mut identity = WsIdentity {
        client_id,
        name: None,
    };
    // PT-0008: the managed room domain's rev at connect, so a client
    // holding that rev can skip the `GET /rooms/{room}/state` refetch.
    // A session failure degrades to 0 — the client fetches state anyway.
    let room_rev = on_session(state.clone(), room.clone(), |s| {
        Ok(s.room.room_domain().rev)
    })
    .await
    .unwrap_or(0);
    let apps = catalog_apps(&state, &base).await;
    let hello = json!({
        "type": "hello",
        "room": room,
        "client_id": identity.client_id,
        "room_rev": room_rev,
        "apps": apps,
    });
    // Roster snapshot for the joiner, then the `join` broadcast queued
    // for every subscriber (joiner included, per PT-0009).
    let roster = json!({ "type": "presence_state", "members": members });
    if !send_json(&mut sink, hello).await || !send_json(&mut sink, roster).await {
        state.presence_leave(&room, &identity.client_id);
        return;
    }
    state.broadcast(&room, presence_join_frame(&identity));
    ws_loop(
        &mut sink,
        &mut stream,
        &state,
        &room,
        &mut rx,
        &mut identity,
    )
    .await;
    state.presence_leave(&room, &identity.client_id);
    state.broadcast(
        &room,
        json!({
            "type": "presence",
            "event": "leave",
            "client_id": identity.client_id,
        })
        .to_string(),
    );
}

/// The relay loop of [`ws_session`]: forward room broadcasts and handle
/// inbound client messages until the socket closes.
async fn ws_loop(
    sink: &mut SplitSink<WebSocket, Message>,
    stream: &mut SplitStream<WebSocket>,
    state: &AppState,
    room: &str,
    rx: &mut broadcast::Receiver<String>,
    identity: &mut WsIdentity,
) {
    loop {
        // `biased` polls the broadcast queue first: a `changes` frame
        // queued by the previous action is flushed before the next
        // client message starts another dispatch.
        tokio::select! {
            biased;
            bcast = rx.recv() => {
                if !forward_broadcast(bcast, sink).await {
                    return;
                }
            }
            inbound = stream.next() => {
                if !handle_inbound(inbound, state, room, sink, identity).await {
                    return;
                }
            }
        }
    }
}

/// The `presence` join frame for `identity`. `name` is omitted until
/// `identify` sets it; join is an upsert keyed by `client_id`, so a later
/// join carrying `name` refines the roster entry (PT-0009).
fn presence_join_frame(identity: &WsIdentity) -> String {
    let mut frame = json!({
        "type": "presence",
        "event": "join",
        "client_id": identity.client_id,
    });
    if let Some(name) = &identity.name {
        frame["name"] = json!(name);
    }
    frame.to_string()
}

/// Forwards one room broadcast to the socket. `Lagged` receivers drop the
/// missed frames (the client resyncs via `/state`); `false` means the
/// socket is gone.
async fn forward_broadcast(
    bcast: Result<String, broadcast::error::RecvError>,
    sink: &mut SplitSink<WebSocket, Message>,
) -> bool {
    match bcast {
        Ok(frame) => sink.send(Message::Text(frame.into())).await.is_ok(),
        Err(broadcast::error::RecvError::Lagged(_)) => true,
        Err(broadcast::error::RecvError::Closed) => false,
    }
}

/// Handles one inbound WS event; `false` ends the session (close frame,
/// socket error or stream end). Ping/pong/binary frames carry nothing
/// for the MVP protocol — axum answers pings itself.
async fn handle_inbound(
    event: Option<Result<Message, axum::Error>>,
    state: &AppState,
    room: &str,
    sink: &mut SplitSink<WebSocket, Message>,
    identity: &mut WsIdentity,
) -> bool {
    match event {
        Some(Ok(Message::Text(text))) => {
            handle_client_msg(text.as_str(), state, room, sink, identity).await
        }
        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => false,
        Some(Ok(_)) => true,
    }
}

/// One client text frame. `{"type":"action","app","req"}` dispatches
/// through the shared path with `ctx` re-stamped from the session
/// (PT-0009); `{"type":"identify","name"}` sets the display name.
/// Other JSON gets an `error` frame; a malformed action gets
/// `action_result` `ok:false` when `app` is at least readable.
async fn handle_client_msg(
    text: &str,
    state: &AppState,
    room: &str,
    sink: &mut SplitSink<WebSocket, Message>,
    identity: &mut WsIdentity,
) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return send_json(sink, json!({ "type": "error", "error": "invalid json" })).await;
    };
    match value.get("type").and_then(Value::as_str) {
        Some("action") => {}
        Some("identify") => return handle_identify(&value, state, room, identity, sink).await,
        _ => {
            return send_json(
                sink,
                json!({ "type": "error", "error": "unknown message type" }),
            )
            .await;
        }
    }
    let action: WsAction = match serde_json::from_value(value.clone()) {
        Ok(a) => a,
        Err(e) => return bad_action(sink, &value, e).await,
    };
    let WsAction { app, mut req } = action;
    // PT-0009 context stamping at the transport edge, before dispatch:
    // `ctx.id`/`ctx.actor`/`ctx.now` are overwritten from the session and
    // server time — client claims are discarded. `ctx.role` still passes
    // through: no auth layer assigns roles yet.
    let client_id = identity.client_id.clone();
    let actor = identity
        .name
        .clone()
        .unwrap_or_else(|| identity.client_id.clone());
    // Clone for the 'static closure; `app` stays for the reply frames.
    let session_app = app.clone();
    let result = on_session(state.clone(), room.to_string(), move |s| {
        req.ctx.id = client_id;
        req.ctx.actor = actor;
        req.ctx.now = s.next_now();
        s.dispatch(&session_app, req)
    })
    .await;
    match result {
        Ok(d) => {
            state.broadcast_changes(room, &app, &d);
            action_result(sink, &app, &d).await
        }
        Err((_status, msg)) => {
            send_json(
                sink,
                json!({ "type": "action_result", "app": app, "ok": false, "error": msg }),
            )
            .await
        }
    }
}

/// `{"type":"identify","name":..}`: records the self-declared display
/// name on the session and roster, then re-broadcasts `presence` join
/// with `name` — join is an upsert keyed by `client_id`, so every
/// subscriber (sender included) refines the member entry (PT-0009). The
/// name is cosmetic and untrusted: it feeds presence and `ctx.actor`,
/// never `ctx.id`.
async fn handle_identify(
    value: &Value,
    state: &AppState,
    room: &str,
    identity: &mut WsIdentity,
    sink: &mut SplitSink<WebSocket, Message>,
) -> bool {
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(|n| n.chars().take(128).collect::<String>());
    let Some(name) = name else {
        return send_json(
            sink,
            json!({ "type": "error", "error": "identify needs a non-empty `name`" }),
        )
        .await;
    };
    identity.name = Some(name.clone());
    state.presence_rename(room, &identity.client_id, &name);
    state.broadcast(room, presence_join_frame(identity));
    true
}

/// A frame that claimed `type:"action"` but failed to decode: answer
/// `action_result` `ok:false` when `app` is readable, else `error`.
async fn bad_action(
    sink: &mut SplitSink<WebSocket, Message>,
    value: &Value,
    err: serde_json::Error,
) -> bool {
    let msg = format!("bad action: {err}");
    match value.get("app").and_then(Value::as_str) {
        Some(app) => {
            send_json(
                sink,
                json!({ "type": "action_result", "app": app, "ok": false, "error": msg }),
            )
            .await
        }
        None => send_json(sink, json!({ "type": "error", "error": msg })).await,
    }
}

/// Sends the sender-only `action_result` for a finished dispatch:
/// `ok:true` carries `rev` + the raw [`RunOutput`], `ok:false` the guest's
/// rejection reason.
async fn action_result(
    sink: &mut SplitSink<WebSocket, Message>,
    app: &str,
    d: &Dispatched,
) -> bool {
    let frame = match &d.output {
        RunOutput::Ok { .. } => json!({
            "type": "action_result",
            "app": app,
            "ok": true,
            "rev": d.rev,
            "output": &d.output,
        }),
        RunOutput::Err { error } => json!({
            "type": "action_result",
            "app": app,
            "ok": false,
            "error": error,
        }),
    };
    send_json(sink, frame).await
}

/// Sends one JSON text frame; `false` means the socket is gone.
async fn send_json(sink: &mut SplitSink<WebSocket, Message>, frame: Value) -> bool {
    sink.send(Message::Text(frame.to_string().into()))
        .await
        .is_ok()
}

/// One `hello`/`GET /apps` catalog entry: app id, its package base URL
/// and which source provided it.
#[derive(Debug, Serialize)]
struct CatalogApp {
    /// App id from the package manifest or registry index entry.
    id: String,
    /// Package base URL: `{public-base}/{id}` locally, the registry
    /// entry's `pkg_base` in registry mode.
    pkg: String,
    /// `"local"` (`--packages-dir` scan) or `"registry"` (`index.json`).
    source: &'static str,
}

/// `catalog` off the async path: registry mode does a blocking HTTP
/// fetch of `index.json`, local mode a quick fs scan — both are fine on
/// the blocking pool, and per-call freshness is the PT-0007 MVP policy.
async fn catalog_apps(state: &AppState, base: &str) -> Vec<CatalogApp> {
    let source = state.source.clone();
    let base = base.to_string();
    tokio::task::spawn_blocking(move || catalog(&source, &base))
        .await
        .unwrap_or_default()
}

/// The package catalog for `source`: local scans `<packages-dir>` per
/// call; registry fetches `{url}/index.json` per call (PT-0007). Never
/// fails — a missing dir or unreachable registry yields fewer/no apps;
/// the catalog must never break the upgrade or `/apps`.
fn catalog(source: &PackageSource, base: &str) -> Vec<CatalogApp> {
    match source {
        PackageSource::Local(dir) => catalog_local(dir, base),
        PackageSource::Registry(url) => catalog_registry(url),
    }
}

/// Scans `<packages_dir>/<dir>/manifest.json` for the catalog: every
/// subdirectory whose manifest parses and has an `id`, sorted by id.
/// A missing root or unreadable entries yield fewer/no apps.
fn catalog_local(packages_dir: &FsPath, base: &str) -> Vec<CatalogApp> {
    #[derive(Deserialize)]
    struct ManifestId {
        id: String,
    }
    let mut apps = Vec::new();
    let Ok(entries) = std::fs::read_dir(packages_dir) else {
        return apps;
    };
    for entry in entries.flatten() {
        let Ok(bytes) = std::fs::read(entry.path().join("manifest.json")) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<ManifestId>(&bytes) else {
            continue;
        };
        apps.push(CatalogApp {
            pkg: format!("{base}/{}", manifest.id),
            id: manifest.id,
            source: "local",
        });
    }
    apps.sort_by(|a, b| a.id.cmp(&b.id));
    apps
}

/// PT-0007 registry catalog: `{registry}/index.json` entries mapped to
/// `{id, pkg: pkg_base}` verbatim — `pkg_base` is already a full package
/// URL, so `base` does not apply. Sorted by id like the local scan.
fn catalog_registry(registry: &str) -> Vec<CatalogApp> {
    let Ok(index) = fetch_index(registry) else {
        return Vec::new();
    };
    let mut apps: Vec<CatalogApp> = index
        .entries
        .iter()
        .map(|e| CatalogApp {
            id: e.id.clone(),
            pkg: e.pkg_base.trim_end_matches('/').to_string(),
            source: "registry",
        })
        .collect();
    apps.sort_by(|a, b| a.id.cmp(&b.id));
    apps
}

/// The PT-0007 catalog document served as `{registry}/index.json`.
/// Only the fields consumers need are declared; unknown fields (e.g.
/// `version`) are skipped per the RFC.
#[derive(Debug, Deserialize)]
struct RegistryIndex {
    /// Every package the registry lists.
    entries: Vec<RegistryEntry>,
}

/// One `index.json` entry: package id plus its `pkg_base` URL prefix.
#[derive(Debug, Deserialize)]
struct RegistryEntry {
    /// Package id.
    id: String,
    /// URL prefix; `{pkg_base}/manifest.json` must resolve.
    pkg_base: String,
}

/// `{registry}/index.json` → the PT-0007 catalog document.
fn fetch_index(registry: &str) -> Result<RegistryIndex, String> {
    let url = format!("{}/index.json", registry.trim_end_matches('/'));
    fetch_pkg_json(&url)
}

/// `app`'s `pkg_base` from the registry index — install's default `pkg`
/// in registry mode (PT-0007). The first entry wins when an id repeats
/// (versioned addressing lists one entry per `(id, version)`).
fn registry_pkg_base(registry: &str, app: &str) -> Result<String, (StatusCode, String)> {
    if !valid_app_id(app) {
        return Err((StatusCode::BAD_REQUEST, format!("bad app id `{app}`")));
    }
    let index = fetch_index(registry)
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("registry index: {e}")))?;
    index
        .entries
        .iter()
        .find(|e| e.id == app)
        .map(|e| e.pkg_base.trim_end_matches('/').to_string())
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                format!("app `{app}` not in registry index"),
            )
        })
}

/// `GET {url}` → parsed JSON body. Blocking ureq — every caller runs on
/// the blocking pool (`spawn_blocking` or inside `on_session`).
fn fetch_pkg_json<T: serde::de::DeserializeOwned>(url: &str) -> Result<T, String> {
    let bytes = fetch_pkg_bytes(url)?;
    serde_json::from_slice(&bytes).map_err(|e| format!("parse {url}: {e}"))
}

/// `GET {url}` → raw body bytes; non-2xx is an error.
fn fetch_pkg_bytes(url: &str) -> Result<Vec<u8>, String> {
    let mut resp = ureq::get(url)
        .call()
        .map_err(|e| format!("GET {url}: {e}"))?;
    resp.body_mut()
        .read_to_vec()
        .map_err(|e| format!("GET {url}: {e}"))
}

/// `GET {url}` → `Some(bytes)` on 2xx, `None` on 404 — `ui/ui.wasm` is
/// optional, so a missing file is not an error.
fn fetch_pkg_bytes_opt(url: &str) -> Result<Option<Vec<u8>>, String> {
    match ureq::get(url).call() {
        Ok(mut resp) => resp
            .body_mut()
            .read_to_vec()
            .map(Some)
            .map_err(|e| format!("GET {url}: {e}")),
        Err(ureq::Error::StatusCode(404)) => Ok(None),
        Err(e) => Err(format!("GET {url}: {e}")),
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

#[cfg(test)]
mod tests {
    use super::*;
    use proto::ChangeOp;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// PT-0009: `ctx.now` is server room time in ms — wall-clock scale,
    /// never going back within the room.
    #[test]
    fn next_now_is_server_time_and_monotonic() {
        let mut session = RoomSession::new(PackageSource::Local(PathBuf::new()));
        let first = session.next_now();
        let second = session.next_now();
        // ~2001-09 in unix ms; anything near 0 or a small client value
        // (e.g. the `now: 1` fixtures guests see in tests) fails here.
        assert!(first > 1_000_000_000_000, "now={first}");
        assert!(second >= first, "{second} < {first}");
    }

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    /// A fresh temp dir standing in for `--packages-dir`; removed by the
    /// caller (no tempfile dep in this crate).
    fn temp_packages() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "web-demo-test-{}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Writes `<dir>/<app>/{manifest.json,server.wasm,ui/ui.wasm}` with
    /// real sha256 entries; `corrupt` declares a wrong server.wasm hash.
    fn write_package(dir: &FsPath, app: &str, corrupt: bool) {
        let pkg = dir.join(app);
        std::fs::create_dir_all(pkg.join("ui")).unwrap();
        let server = b"fake-server-wasm";
        let ui = b"fake-ui-wasm";
        std::fs::write(pkg.join("server.wasm"), server).unwrap();
        std::fs::write(pkg.join("ui").join("ui.wasm"), ui).unwrap();
        let manifest = json!({
            "id": app,
            "abi": "wasm-app-server/1",
            "version": 1,
            "files": {
                "server.wasm": sha256_hex(if corrupt { b"other" } else { server }),
                "ui/ui.wasm": sha256_hex(ui),
            },
        });
        std::fs::write(
            pkg.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }

    /// PT-0008: install verifies the package then commits `apps/{app}`
    /// into the managed domain; reinstalling the same pkg is a no-op.
    #[test]
    fn install_commits_to_room_domain() {
        let dir = temp_packages();
        write_package(&dir, "counter", false);
        let mut s = RoomSession::new(PackageSource::Local(dir.clone()));
        let m = s.install("counter", "http://x/counter").unwrap();
        assert_eq!(m.rev, 1);
        assert_eq!(m.changes.len(), 1);
        assert_eq!(m.changes[0].path, "apps/counter");
        let state = s.room_state().unwrap();
        assert_eq!(state["rev"], json!(1));
        assert_eq!(state["trees"]["apps/counter"], json!("http://x/counter"));
        // Guest domain created empty at install (PT-0008).
        assert_eq!(s.state("counter").unwrap()["rev"], json!(0));
        let again = s.install("counter", "http://x/counter").unwrap();
        assert!(again.changes.is_empty());
        assert_eq!(again.rev, 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// PT-0008: install fails fast on missing, corrupt or invalid
    /// packages and on the reserved domain id — nothing reaches the
    /// managed domain.
    #[test]
    fn install_rejects_bad_packages() {
        let dir = temp_packages();
        let mut s = RoomSession::new(PackageSource::Local(dir.clone()));
        for (app, want) in [
            ("ghost", StatusCode::NOT_FOUND),
            ("../escape", StatusCode::BAD_REQUEST),
            (ROOM_DOMAIN, StatusCode::BAD_REQUEST),
        ] {
            let err = s.install(app, "http://x/pkg").unwrap_err();
            assert_eq!(err.0, want, "app `{app}`");
        }
        write_package(&dir, "broken", true);
        let err = s.install("broken", "http://x/broken").unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_GATEWAY);
        assert_eq!(s.room_state().unwrap()["rev"], json!(0));
        assert!(s.room.app("broken").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// PT-0008: uninstall removes the registry path (one managed commit)
    /// and destroys the app domain; guests are dropped with it.
    #[test]
    fn uninstall_drops_record_and_domain() {
        let dir = temp_packages();
        write_package(&dir, "counter", false);
        let mut s = RoomSession::new(PackageSource::Local(dir.clone()));
        s.install("counter", "http://x/counter").unwrap();
        let u = s.uninstall("counter").unwrap();
        assert_eq!(u.rev, 2);
        assert_eq!(u.changes.len(), 1);
        assert_eq!(u.changes[0].op, ChangeOp::Delete);
        assert!(u.dropped_app);
        assert_eq!(s.room_state().unwrap()["rev"], json!(2));
        assert!(
            s.room_state().unwrap()["trees"]
                .get("apps/counter")
                .is_none()
        );
        assert!(s.room.app("counter").is_none());
        // Per-app state endpoint reports the domain as gone.
        assert_eq!(s.state("counter").unwrap_err().0, StatusCode::NOT_FOUND);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// PT-0008: the `changes` frame carries `domain` (the sync-domain
    /// tag) plus the deprecated `app` field with the same value, so
    /// pre-PT-0008 clients keep working.
    #[test]
    fn changes_frame_carries_domain_and_legacy_app() {
        let state = AppState {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            broadcasters: Arc::new(Mutex::new(HashMap::new())),
            presence: Arc::new(Mutex::new(HashMap::new())),
            source: PackageSource::Local(PathBuf::new()),
            public_url: None,
        };
        let mut rx = state.subscribe("r");
        state.broadcast_domain(
            "r",
            ROOM_DOMAIN,
            7,
            &[Change {
                path: "apps/counter".into(),
                op: ChangeOp::Delete,
            }],
        );
        let frame: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(frame["type"], json!("changes"));
        assert_eq!(frame["domain"], json!("room"));
        assert_eq!(frame["app"], json!("room"));
        assert_eq!(frame["rev"], json!(7));
        assert_eq!(frame["changes"][0]["path"], json!("apps/counter"));
    }

    /// A bound-but-not-yet-serving stub: returns the listener and its
    /// `http://addr` base so tests can build routes that reference it.
    fn stub_listener() -> (std::net::TcpListener, String) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        (listener, format!("http://{addr}"))
    }

    /// Minimal HTTP/1.1 server for registry-mode tests: answers each
    /// request with the route whose path matches (`404` otherwise),
    /// `connection: close`. Runs on its own thread; the listener is
    /// consumed so the thread lives until the test process exits.
    fn serve_routes(listener: std::net::TcpListener, routes: Vec<(String, u16, Vec<u8>)>) {
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                // Read through the header terminator; these GETs carry
                // no body, so the request line is already complete.
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                    if buf.len() > 64 * 1024 {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&buf);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                let (status, body) = routes
                    .iter()
                    .find(|(p, _, _)| *p == path)
                    .map(|(_, s, b)| (*s, b.clone()))
                    .unwrap_or((404, b"not found".to_vec()));
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
    }

    /// The package-file routes for one app under `{base}/apps/{app}`:
    /// `manifest.json` with real sha256 entries plus `server.wasm` and
    /// `ui/ui.wasm` (`corrupt` declares a wrong server.wasm hash).
    fn package_file_routes(app: &str, corrupt: bool) -> Vec<(String, u16, Vec<u8>)> {
        let server = b"fake-server-wasm".to_vec();
        let ui = b"fake-ui-wasm".to_vec();
        let manifest = json!({
            "id": app,
            "abi": "wasm-app-server/1",
            "version": 1,
            "files": {
                "server.wasm": sha256_hex(if corrupt { &b"other"[..] } else { &server[..] }),
                "ui/ui.wasm": sha256_hex(&ui),
            },
        });
        vec![
            (
                format!("/apps/{app}/manifest.json"),
                200,
                serde_json::to_vec(&manifest).unwrap(),
            ),
            (format!("/apps/{app}/server.wasm"), 200, server),
            (format!("/apps/{app}/ui/ui.wasm"), 200, ui),
        ]
    }

    /// The `index.json` route listing `entries` verbatim.
    fn index_route(entries: Value) -> (String, u16, Vec<u8>) {
        (
            "/index.json".to_string(),
            200,
            json!({ "entries": entries }).to_string().into_bytes(),
        )
    }

    /// PT-0007: registry mode maps `index.json` entries to catalog apps
    /// — `pkg` is the entry's `pkg_base` (trailing `/` trimmed), `base`
    /// does not apply.
    #[test]
    fn registry_catalog_maps_index_entries() {
        let (listener, base) = stub_listener();
        serve_routes(
            listener,
            vec![index_route(json!([
                { "id": "counter", "version": 1, "pkg_base": format!("{base}/apps/counter") },
                { "id": "poll", "version": 1, "pkg_base": format!("{base}/apps/poll/") },
            ]))],
        );
        let registry = base.clone();
        let apps = catalog(&PackageSource::Registry(registry), "http://ignored");
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].id, "counter");
        assert_eq!(apps[0].pkg, format!("{base}/apps/counter"));
        assert_eq!(apps[0].source, "registry");
        assert_eq!(apps[1].id, "poll");
        // Trailing `/` on pkg_base is trimmed.
        assert_eq!(apps[1].pkg, format!("{base}/apps/poll"));
    }

    /// PT-0007: install resolves the default `pkg` to the index entry's
    /// `pkg_base` and verifies the remote package's sha256 before
    /// commit; unknown or corrupt entries fail.
    #[test]
    fn registry_install_verifies_remote_package() {
        let (listener, base) = stub_listener();
        let mut routes = vec![index_route(json!([
            { "id": "counter", "version": 1, "pkg_base": format!("{base}/apps/counter") },
            { "id": "broken", "version": 1, "pkg_base": format!("{base}/apps/broken") },
        ]))];
        routes.extend(package_file_routes("counter", false));
        routes.extend(package_file_routes("broken", true));
        serve_routes(listener, routes);

        let mut s = RoomSession::new(PackageSource::Registry(base.clone()));
        // The install default resolves through the index like
        // `AppState::default_pkg` does.
        let pkg = registry_pkg_base(&base, "counter").unwrap();
        assert_eq!(pkg, format!("{base}/apps/counter"));
        let m = s.install("counter", &pkg).unwrap();
        assert_eq!(m.rev, 1);
        assert_eq!(s.room_state().unwrap()["trees"]["apps/counter"], json!(pkg));

        // Not in the index → NOT_FOUND before any fetch of package files.
        let err = s.install("ghost", "http://x/ghost").unwrap_err();
        assert_eq!(err.0, StatusCode::NOT_FOUND);
        // sha256 mismatch on a served file → BAD_GATEWAY.
        let err = s.install("broken", "http://x/broken").unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_GATEWAY);
        assert_eq!(s.room_state().unwrap()["rev"], json!(1));
    }
}
