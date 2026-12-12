//! `app-client`: the sans-I/O half of every wasm app client.
//!
//! PT-0008 scoped sync domains: a scope — the room every client joins —
//! holds a set of named sync domains, each `{rev, trees}` with its own
//! revision counter and its own writer authority. [`ScopeClient`] mirrors
//! all of them: the managed [`ROOM_DOMAIN`] (room metadata plus the
//! installed-app registry at `apps/{id}` paths) and one guest domain per
//! app id. Deltas of every domain arrive on one channel tagged by
//! `domain`; the core folds each into the right mirror and reports the
//! lifecycle events ([`DomainEvent`]) the caller must act on — fetch a
//! new domain's `/state`, load or unload a package — while performing no
//! I/O itself: sockets, clocks, the concrete wasm engine and HTTP are
//! the caller's job.
//!
//! [`AppClient`] stays the per-domain session for consumers that drive
//! one app at a time (the mobile demos): mirrored committed state plus
//! the UI guest instance that turns that state into [`Scene`]s. A
//! [`ScopeClient`] owns one [`AppClient`] per guest domain, so
//! `scope.app_mut(id)` hands the same API to multi-domain consumers.
//!
//! # Flow
//!
//! 1. [`ScopeClient::new`] takes the room id (the `{room}` segment of
//!    `/rooms/{room}/...` paths) and the viewer identity. On connect,
//!    seed mirrors with [`ScopeClient::state_request`] +
//!    [`ScopeClient::apply_state_response`]: `GET /rooms/{room}/state`
//!    for [`ROOM_DOMAIN`], `GET /rooms/{room}/apps/{app}/state` per app.
//!    `hello.room_rev` lets a client skip the room refetch when its
//!    mirror already holds that rev (PT-0008).
//! 2. Every WS `changes` frame goes through
//!    [`ScopeClient::apply_changes_frame`]: it folds by the `domain` tag
//!    (`app` is the deprecated pre-PT-0008 fallback) and returns
//!    [`DomainEvent`]s — [`DomainEvent::Installed`] when the registry
//!    gains `apps/{id}`, [`DomainEvent::Uninstalled`] when it loses one
//!    (the mirror is dropped with it), [`DomainEvent::NeedsState`] when
//!    a delta arrives for a domain whose mirror is missing or gapped.
//! 3. [`ScopeClient::install_request`] / [`ScopeClient::uninstall_request`]
//!    build the `POST`/`DELETE /rooms/{room}/apps[/{app}]` calls; their
//!    commits come back as ordinary `changes{domain:"room"}` frames.
//! 4. Per app, `scope.app_mut(id)` gives the [`AppClient`]: `load_ui`,
//!    `frame`, `apply_action_response` — the unchanged single-app API.
//!
//! # Usage
//!
//! ```ignore
//! use app_client::ScopeClient;
//!
//! let mut scope = ScopeClient::new("room-1", "ann");
//! let req = scope.state_request(app_client::ROOM_DOMAIN);
//! // ... transport sends req, feeds the body back:
//! let events = scope.apply_state_response(app_client::ROOM_DOMAIN, &body)?;
//! // ... per WS text frame:
//! let events = scope.apply_changes_frame(&text)?;
//! // ... per app:
//! let scene = scope.app_mut("counter").unwrap().frame(now_ms())?;
//! ```

use app_host::{HostError, Limits, WasmInstance, WasmRuntime};
use proto::{Change, ChangeOp, FrameRequest, Scene};
use serde_json::Value;
use std::collections::BTreeMap;
use thiserror::Error;

/// Sync-domain id of the managed room domain (PT-0008). Domain ids are
/// unique within a scope and the server reserves this id — a guest app
/// may not claim it (`room_core::install` rejects it). On the client it
/// selects which mirror `apps/{id}` registry paths belong to.
pub const ROOM_DOMAIN: &str = "room";

/// Everything [`AppClient`]/[`ScopeClient`] can fail with.
#[derive(Debug, Error)]
pub enum ClientError {
    /// The wasm host failed (instantiate, call, memory, trap).
    #[error("wasm host: {0}")]
    Host(#[from] HostError),
    /// A protocol payload could not be encoded or decoded.
    #[error("codec: {0}")]
    Codec(String),
    /// `frame` was called before `load_ui`.
    #[error("ui guest not loaded")]
    NoUi,
}

/// What the room answered to one `POST .../action` body.
#[derive(Debug, Clone, PartialEq)]
pub enum ActionOutcome {
    /// `status:"ok"` — `changes` were applied to the mirror and `rev` is
    /// the committed revision.
    Applied {
        /// Committed revision after the action.
        rev: u64,
    },
    /// `status:"err"` — the guest rejected the action; the mirror is
    /// untouched.
    Rejected {
        /// Machine-readable reason from the guest.
        error: String,
    },
}

/// One sync domain's mirrored committed state (PT-0008): the flat
/// `path -> value` tree map plus the domain's own `rev`. Mirrors fold
/// absolute set/delete [`Change`]s — re-applying a committed change is a
/// no-op — and are replaced wholesale by `/state` snapshots.
#[derive(Debug, Default, Clone)]
pub struct DomainMirror {
    /// Last committed revision seen (`/state`, delta or action response).
    rev: u64,
    /// Committed tree map: domain-relative path -> JSON value.
    trees: BTreeMap<String, Value>,
}

impl DomainMirror {
    /// Last committed revision.
    pub fn rev(&self) -> u64 {
        self.rev
    }

    /// The mirrored committed tree map.
    pub fn trees(&self) -> &BTreeMap<String, Value> {
        &self.trees
    }

    /// Replaces the mirror with a `/state` snapshot (`{rev, trees}`).
    pub fn set_state(&mut self, trees: BTreeMap<String, Value>, rev: u64) {
        self.trees = trees;
        self.rev = rev;
    }

    /// Folds absolute set/delete `changes` into the mirror. `rev` never
    /// goes backwards: a stale frame or an HTTP action response racing a
    /// WS broadcast of the same commit must not regress the mirror.
    fn apply(&mut self, changes: &[Change], rev: u64) {
        for change in changes {
            match &change.op {
                ChangeOp::Set(value) => {
                    self.trees.insert(change.path.clone(), value.clone());
                }
                ChangeOp::Delete => {
                    self.trees.remove(&change.path);
                }
            }
        }
        self.rev = self.rev.max(rev);
    }

    /// Folds a `GET .../state` response body (`{"rev":N,"trees":{...}}`)
    /// into the mirror.
    fn apply_state_response(&mut self, body: &[u8]) -> Result<(), ClientError> {
        let v: Value =
            serde_json::from_slice(body).map_err(|e| codec_error("state", &e.to_string()))?;
        let rev = v.get("rev").and_then(Value::as_u64).unwrap_or(0);
        let trees = match v.get("trees") {
            Some(t) => serde_json::from_value(t.clone())
                .map_err(|e| codec_error("state trees", &e.to_string()))?,
            None => BTreeMap::new(),
        };
        self.set_state(trees, rev);
        Ok(())
    }
}

/// What [`ScopeClient`] needs the caller to do after folding data —
/// the sans-I/O outputs of PT-0008's "derive a domain, then fetch its
/// state" rule. The core never performs the fetch or the package load
/// itself.
#[derive(Debug, Clone, PartialEq)]
pub enum DomainEvent {
    /// The managed domain's registry now maps `app` to package base `pkg`
    /// — an install or a pkg change (PT-0008 "install/uninstall as
    /// data"). When `scope.app(app)` is `None` the guest domain has no
    /// mirror yet: send [`ScopeClient::state_request`] for it and load
    /// the package from `pkg`; when a mirror exists only the package may
    /// need reloading.
    Installed {
        /// App id whose registry record was set.
        app: String,
        /// Package base URL recorded at `apps/{app}`.
        pkg: String,
    },
    /// `apps/{app}` was deleted from the managed domain — the guest
    /// domain is destroyed server-side and its mirror (state and UI
    /// guest) was dropped. Unload the view artifact.
    Uninstalled {
        /// App id whose registry record was deleted.
        app: String,
    },
    /// A delta arrived for a domain whose mirror is missing commits —
    /// either first sight of a guest domain at `rev > 1`, or a `rev`
    /// gap on a known domain (reconnect without resync). The delta was
    /// still folded, but the mirror may be incomplete: send
    /// [`ScopeClient::state_request`] for `domain` and re-apply the
    /// snapshot (PT-0006 resync, per domain).
    NeedsState {
        /// Domain id to resync (`ROOM_DOMAIN` or an app id).
        domain: String,
    },
}

/// HTTP method of an [`OutboundRequest`]. Only the verbs the room host
/// API uses are modeled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    /// `GET` — state snapshots.
    Get,
    /// `POST` — install and action calls.
    Post,
    /// `DELETE` — uninstall.
    Delete,
}

/// An HTTP request the transport should send (PT-0008 sans-I/O output).
/// `path` is relative to the room host root — the caller prepends its
/// base URL. `body` is the JSON payload to encode; `None` for
/// GET/DELETE.
#[derive(Debug, Clone, PartialEq)]
pub struct OutboundRequest {
    /// HTTP method.
    pub method: HttpMethod,
    /// Request path, e.g. `/rooms/{room}/apps/{app}/state`.
    pub path: String,
    /// JSON body (`None` for GET/DELETE).
    pub body: Option<Value>,
}

/// A room's client-side session: every sync domain's mirror plus the
/// per-app [`AppClient`]s (PT-0008). Single-threaded by design — shells
/// drive it from the UI thread exactly like `web/ui-demo` drives its
/// `trees` maps.
pub struct ScopeClient {
    /// Room id — the `{room}` segment of `/rooms/{room}/...` paths.
    scope: String,
    /// Viewer identity propagated to each app domain's `frame.user`
    /// (per-user trees such as `labels/<id>`).
    user: String,
    /// The managed room domain mirror: room metadata + app registry.
    room: DomainMirror,
    /// Guest-domain sessions keyed by app/domain id.
    apps: BTreeMap<String, AppClient>,
}

impl ScopeClient {
    /// An empty session for room `scope` and viewer `user`.
    pub fn new(scope: impl Into<String>, user: impl Into<String>) -> Self {
        Self {
            scope: scope.into(),
            user: user.into(),
            room: DomainMirror::default(),
            apps: BTreeMap::new(),
        }
    }

    /// Room id used in request paths.
    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// Viewer identity.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// The managed room domain's mirror ([`ROOM_DOMAIN`]).
    pub fn room(&self) -> &DomainMirror {
        &self.room
    }

    /// Every guest-domain session, keyed by app/domain id.
    pub fn apps(&self) -> &BTreeMap<String, AppClient> {
        &self.apps
    }

    /// The managed domain's app registry: `apps/{id}` -> package base,
    /// read from the room mirror's trees.
    pub fn installed_apps(&self) -> impl Iterator<Item = (&str, &str)> {
        self.room.trees().iter().filter_map(|(path, value)| {
            let app = registry_app(path)?;
            value.as_str().map(|pkg| (app, pkg))
        })
    }

    /// The guest domain's session for `app`, if a mirror exists.
    pub fn app(&self, app: &str) -> Option<&AppClient> {
        self.apps.get(app)
    }

    /// The guest domain's session for `app`, if a mirror exists.
    pub fn app_mut(&mut self, app: &str) -> Option<&mut AppClient> {
        self.apps.get_mut(app)
    }

    /// The guest domain's session for `app`, creating an empty unseeded
    /// mirror when absent — e.g. to `load_ui` before its `/state`
    /// snapshot lands. An unseeded mirror may be missing earlier
    /// commits: fetch [`Self::state_request`] for it unless a
    /// [`DomainEvent::NeedsState`] already covers the gap.
    pub fn ensure_app(&mut self, app: &str) -> &mut AppClient {
        let user = self.user.clone();
        self.apps
            .entry(app.to_owned())
            .or_insert_with(|| AppClient::new(user))
    }

    /// Folds one domain's committed `changes` at `rev` — the typed half
    /// of [`Self::apply_changes_frame`]. `domain` is the PT-0008 tag:
    /// [`ROOM_DOMAIN`] for the managed domain, an app id for a guest
    /// domain. Returns the [`DomainEvent`]s the caller must act on.
    ///
    /// Deltas for [`ROOM_DOMAIN`] are scanned for `apps/{id}` registry
    /// paths: a `set` emits [`DomainEvent::Installed`], a `delete` drops
    /// that app's mirror and emits [`DomainEvent::Uninstalled`]. A delta
    /// whose `rev` skips ahead of the mirror's (`rev > mirror.rev + 1`)
    /// — or the first sight of a guest domain at `rev > 1` — means
    /// earlier commits were missed: the delta is still folded and
    /// [`DomainEvent::NeedsState`] asks for a `/state` resync.
    pub fn apply_domain_changes(
        &mut self,
        domain: &str,
        changes: &[Change],
        rev: u64,
    ) -> Vec<DomainEvent> {
        let mut events = Vec::new();
        let seen_rev = if domain == ROOM_DOMAIN {
            Some(self.room.rev())
        } else {
            self.apps.get(domain).map(AppClient::rev)
        };
        let gapped = match seen_rev {
            // First sight of a guest domain: `rev == 1` is its first
            // commit, so the delta alone is the complete state; higher
            // revs mean commits were missed.
            None => rev > 1,
            Some(r) => rev > r.saturating_add(1),
        };
        if gapped {
            events.push(DomainEvent::NeedsState {
                domain: domain.to_owned(),
            });
        }

        if domain == ROOM_DOMAIN {
            events.extend(self.apply_room_changes(changes, rev));
        } else {
            self.ensure_app(domain).apply_changes(changes, rev);
        }
        events
    }

    /// The [`ROOM_DOMAIN`] half of [`Self::apply_domain_changes`]: scans
    /// `changes` for `apps/{id}` registry paths — a `set` emits
    /// [`DomainEvent::Installed`] (plus [`DomainEvent::NeedsState`] when
    /// the app has no mirror yet), a `delete` drops that app's mirror
    /// and emits [`DomainEvent::Uninstalled`] — then folds the delta
    /// into the room mirror.
    fn apply_room_changes(&mut self, changes: &[Change], rev: u64) -> Vec<DomainEvent> {
        let mut events = Vec::new();
        for change in changes {
            let Some(app) = registry_app(&change.path) else {
                continue;
            };
            match &change.op {
                ChangeOp::Set(value) => {
                    events.push(DomainEvent::Installed {
                        app: app.to_owned(),
                        pkg: pkg_string(value),
                    });
                    if !self.apps.contains_key(app) {
                        events.push(DomainEvent::NeedsState {
                            domain: app.to_owned(),
                        });
                    }
                }
                ChangeOp::Delete => {
                    self.apps.remove(app);
                    events.push(DomainEvent::Uninstalled {
                        app: app.to_owned(),
                    });
                }
            }
        }
        self.room.apply(changes, rev);
        events
    }

    /// Folds a `changes` WS frame body
    /// (`{"type":"changes","domain":..,"app":..,"rev":N,"changes":[..]}`).
    /// `domain` is the PT-0008 tag; `app` — identical on current servers —
    /// is the deprecated fallback for pre-PT-0008 hosts. Non-`changes`
    /// frames (`hello`, `presence`, `action_result`, `error`, ...) are
    /// ignored so consumers can pipe every server text frame through this
    /// one entry point.
    pub fn apply_changes_frame(&mut self, body: &[u8]) -> Result<Vec<DomainEvent>, ClientError> {
        let v: Value = serde_json::from_slice(body)
            .map_err(|e| codec_error("changes frame", &e.to_string()))?;
        if let Some(kind) = v.get("type").and_then(Value::as_str)
            && kind != "changes"
        {
            return Ok(Vec::new());
        }
        let domain = v
            .get("domain")
            .and_then(Value::as_str)
            .or_else(|| v.get("app").and_then(Value::as_str))
            .ok_or_else(|| codec_error("changes frame", "missing `domain`/`app`"))?;
        let rev = v.get("rev").and_then(Value::as_u64).unwrap_or(0);
        let changes = match v.get("changes") {
            Some(c) => serde_json::from_value(c.clone())
                .map_err(|e| codec_error("frame changes", &e.to_string()))?,
            None => Vec::new(),
        };
        Ok(self.apply_domain_changes(domain, &changes, rev))
    }

    /// Folds a `GET .../state` response body (`{"rev":N,"trees":{...}}`)
    /// for `domain` — [`ROOM_DOMAIN`] or an app id — into that domain's
    /// mirror, creating the app mirror when absent.
    ///
    /// For [`ROOM_DOMAIN`] the managed registry is diffed around the
    /// snapshot: `apps/{id}` records that appeared or changed emit
    /// [`DomainEvent::Installed`] (plus [`DomainEvent::NeedsState`] when
    /// the app has no mirror), and records that disappeared emit
    /// [`DomainEvent::Uninstalled`] and drop the mirror — uninstall
    /// destroys the guest domain server-side. Mirrors of domains that
    /// were never in the registry (legacy lazily-registered apps) are
    /// untouched.
    pub fn apply_state_response(
        &mut self,
        domain: &str,
        body: &[u8],
    ) -> Result<Vec<DomainEvent>, ClientError> {
        if domain != ROOM_DOMAIN {
            self.ensure_app(domain).apply_state_response(body)?;
            return Ok(Vec::new());
        }
        let before = app_registry(self.room.trees());
        self.room.apply_state_response(body)?;
        let after = app_registry(self.room.trees());
        let mut events = Vec::new();
        for (app, pkg) in &after {
            if before.get(app) != Some(pkg) {
                events.push(DomainEvent::Installed {
                    app: app.clone(),
                    pkg: pkg_string(pkg),
                });
                if !self.apps.contains_key(app) {
                    events.push(DomainEvent::NeedsState {
                        domain: app.clone(),
                    });
                }
            }
        }
        for app in before.keys() {
            if !after.contains_key(app) {
                self.apps.remove(app);
                events.push(DomainEvent::Uninstalled { app: app.clone() });
            }
        }
        Ok(events)
    }

    /// The `GET` request fetching `domain`'s committed snapshot —
    /// `/rooms/{room}/state` for [`ROOM_DOMAIN`],
    /// `/rooms/{room}/apps/{app}/state` for a guest domain.
    pub fn state_request(&self, domain: &str) -> OutboundRequest {
        let path = if domain == ROOM_DOMAIN {
            format!("/rooms/{}/state", self.scope)
        } else {
            format!("/rooms/{}/apps/{}/state", self.scope, domain)
        };
        OutboundRequest {
            method: HttpMethod::Get,
            path,
            body: None,
        }
    }

    /// The `POST /rooms/{room}/apps` request installing `app` (PT-0008).
    /// `pkg` is the package base URL recorded at `apps/{app}`; `None`
    /// lets the server default it. The commit returns as a
    /// `changes{domain:"room"}` frame — feed it to
    /// [`Self::apply_changes_frame`].
    pub fn install_request(&self, app: &str, pkg: Option<&str>) -> OutboundRequest {
        let mut body = serde_json::json!({ "app": app });
        if let Some(pkg) = pkg {
            body["pkg"] = Value::String(pkg.to_owned());
        }
        OutboundRequest {
            method: HttpMethod::Post,
            path: format!("/rooms/{}/apps", self.scope),
            body: Some(body),
        }
    }

    /// The `DELETE /rooms/{room}/apps/{app}` request uninstalling `app`
    /// (PT-0008): removes the registry record and destroys the guest
    /// domain server-side. The commit returns as a
    /// `changes{domain:"room"}` frame — feed it to
    /// [`Self::apply_changes_frame`], which drops the mirror.
    pub fn uninstall_request(&self, app: &str) -> OutboundRequest {
        OutboundRequest {
            method: HttpMethod::Delete,
            path: format!("/rooms/{}/apps/{}", self.scope, app),
            body: None,
        }
    }
}

/// `app` when `path` is an `apps/{id}` registry record of the managed
/// room domain — a single non-empty segment, so `apps/a/b` stays ordinary
/// room-domain data.
fn registry_app(path: &str) -> Option<&str> {
    let app = path.strip_prefix("apps/")?;
    (!app.is_empty() && !app.contains('/')).then_some(app)
}

/// The `apps/{id}` registry of a room-domain tree map: app id -> pkg
/// value (PT-0008).
fn app_registry(trees: &BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    trees
        .iter()
        .filter_map(|(path, value)| registry_app(path).map(|app| (app.to_owned(), value.clone())))
        .collect()
}

/// The pkg base of a registry value: strings pass through, anything else
/// is rendered as JSON (the server always stores a string).
fn pkg_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn codec_error(what: &str, e: &str) -> ClientError {
    ClientError::Codec(format!("{what}: {e}"))
}

/// One app's client-side session: mirrored committed state plus the UI
/// guest — one guest sync domain of a [`ScopeClient`] (PT-0008), or a
/// standalone single-app session. Single-threaded by design — mobile
/// shells drive it from the UI thread exactly like `web/ui-demo` drives
/// its `trees` map.
pub struct AppClient {
    /// Viewer identity sent as `frame.user` (per-user trees such as
    /// `labels/<id>`).
    user: String,
    /// This domain's mirrored committed state.
    mirror: DomainMirror,
    /// The UI guest; `None` until [`AppClient::load_ui`] succeeds.
    ui: Option<Box<dyn WasmInstance>>,
}

impl AppClient {
    /// An empty session for viewer `user`.
    pub fn new(user: impl Into<String>) -> Self {
        Self {
            user: user.into(),
            mirror: DomainMirror::default(),
            ui: None,
        }
    }

    /// Viewer identity.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// The mirrored committed tree map.
    pub fn trees(&self) -> &BTreeMap<String, Value> {
        self.mirror.trees()
    }

    /// Last committed revision.
    pub fn rev(&self) -> u64 {
        self.mirror.rev()
    }

    /// Replaces the mirror with a `/state` snapshot (`{rev, trees}`). Used
    /// on app (re)selection; pass empty state for a 404.
    pub fn set_state(&mut self, trees: BTreeMap<String, Value>, rev: u64) {
        self.mirror.set_state(trees, rev);
    }

    /// Instantiates `ui/ui.wasm` bytes on `rt`, replacing any previous UI
    /// guest. The runtime is caller-owned so engines can be shared or
    /// rebuilt independently of the session.
    pub fn load_ui(&mut self, rt: &mut dyn WasmRuntime, wasm: &[u8]) -> Result<(), ClientError> {
        self.ui = Some(rt.instantiate(wasm, &Limits::default())?);
        Ok(())
    }

    /// Folds a `GET .../state` response body (`{"rev":N,"trees":{...}}`)
    /// into the mirror.
    pub fn apply_state_response(&mut self, body: &[u8]) -> Result<(), ClientError> {
        self.mirror.apply_state_response(body)
    }

    /// Folds a `POST .../action` response body (`{"status":..,"changes"?,
    /// "rev"?,"error"?}`) into the mirror. `status:"ok"` applies the
    /// absolute set/delete [`Change`]s — re-applying a committed change is
    /// a no-op, same rule as `web/ui-demo`'s `applyChange`.
    pub fn apply_action_response(&mut self, body: &[u8]) -> Result<ActionOutcome, ClientError> {
        let v: Value = serde_json::from_slice(body)
            .map_err(|e| codec_error("action response", &e.to_string()))?;
        match v.get("status").and_then(Value::as_str) {
            Some("ok") => {
                let changes = match v.get("changes") {
                    Some(c) => serde_json::from_value(c.clone())
                        .map_err(|e| codec_error("action changes", &e.to_string()))?,
                    None => Vec::new(),
                };
                let rev = v
                    .get("rev")
                    .and_then(Value::as_u64)
                    .unwrap_or(self.rev() + 1);
                self.apply_changes(&changes, rev);
                Ok(ActionOutcome::Applied { rev })
            }
            Some("err") => Ok(ActionOutcome::Rejected {
                error: v
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string(),
            }),
            _ => Err(codec_error(
                "action response",
                &format!(
                    "bad action status: {}",
                    v.get("status").map_or("missing".into(), |s| s.to_string())
                ),
            )),
        }
    }

    /// Applies committed `changes` and records `rev`. Ops are absolute
    /// set/delete at app-relative paths (`"count"`, `"labels/ann"`), the
    /// same semantics `room_core::apply_change` and the web client's
    /// `applyChange` implement. `rev` never goes backwards: a stale frame
    /// or an HTTP action response racing a WS broadcast of the same
    /// commit must not regress the mirror.
    pub fn apply_changes(&mut self, changes: &[Change], rev: u64) {
        self.mirror.apply(changes, rev);
    }

    /// Calls the UI guest's `frame` export with the current mirror and
    /// returns the [`Scene`]. `now` is server-assigned room time in ms —
    /// the caller owns the clock.
    pub fn frame(&mut self, now: u64) -> Result<Scene, ClientError> {
        let ui = self.ui.as_mut().ok_or(ClientError::NoUi)?;
        let req = FrameRequest {
            user: self.user.clone(),
            now,
            trees: self.mirror.trees().clone(),
        };
        let input =
            serde_json::to_vec(&req).map_err(|e| codec_error("encode frame", &e.to_string()))?;
        let out = ui.call("frame", &input)?;
        serde_json::from_slice(&out).map_err(|e| codec_error("decode scene", &e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::Node;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A UI guest that records the last `frame` request and answers a
    /// fixed scene.
    struct FakeUi {
        last: Rc<RefCell<Option<FrameRequest>>>,
    }

    impl WasmInstance for FakeUi {
        fn call(&mut self, export: &'static str, input: &[u8]) -> Result<Vec<u8>, HostError> {
            match export {
                "frame" => {
                    let req: FrameRequest = serde_json::from_slice(input)
                        .map_err(|e| HostError::Memory(e.to_string()))?;
                    *self.last.borrow_mut() = Some(req);
                    serde_json::to_vec(&Scene {
                        root: Node::Text {
                            text: "fake".into(),
                        },
                    })
                    .map_err(|e| HostError::Memory(e.to_string()))
                }
                _ => Err(HostError::MissingExport(export)),
            }
        }
    }

    struct FakeRt {
        last: Rc<RefCell<Option<FrameRequest>>>,
    }

    impl WasmRuntime for FakeRt {
        fn instantiate(
            &mut self,
            _wasm: &[u8],
            _limits: &Limits,
        ) -> Result<Box<dyn WasmInstance>, HostError> {
            Ok(Box::new(FakeUi {
                last: self.last.clone(),
            }))
        }
    }

    fn client_with_fake_ui() -> (AppClient, Rc<RefCell<Option<FrameRequest>>>) {
        let last = Rc::new(RefCell::new(None));
        let mut client = AppClient::new("ann");
        let mut rt = FakeRt { last: last.clone() };
        client.load_ui(&mut rt, b"wasm").unwrap();
        (client, last)
    }

    fn set(path: &str, value: Value) -> Change {
        Change {
            path: path.into(),
            op: ChangeOp::Set(value),
        }
    }

    fn del(path: &str) -> Change {
        Change {
            path: path.into(),
            op: ChangeOp::Delete,
        }
    }

    #[test]
    fn frame_sends_user_now_and_trees() {
        let (mut client, last) = client_with_fake_ui();
        client.apply_changes(&[set("count", serde_json::json!(3))], 1);
        let scene = client.frame(42).unwrap();
        assert!(matches!(scene.root, Node::Text { .. }));
        let req = last.borrow().clone().unwrap();
        assert_eq!(req.user, "ann");
        assert_eq!(req.now, 42);
        assert_eq!(req.trees.get("count"), Some(&serde_json::json!(3)));
    }

    #[test]
    fn frame_before_load_ui_is_no_ui() {
        let mut client = AppClient::new("ann");
        assert!(matches!(client.frame(0), Err(ClientError::NoUi)));
    }

    #[test]
    fn apply_changes_sets_and_deletes() {
        let mut client = AppClient::new("ann");
        client.apply_changes(
            &[
                set("a", serde_json::json!(1)),
                set("b", serde_json::json!(2)),
            ],
            1,
        );
        client.apply_changes(&[del("a")], 2);
        assert_eq!(client.trees().len(), 1);
        assert_eq!(client.trees().get("b"), Some(&serde_json::json!(2)));
        assert_eq!(client.rev(), 2);
    }

    #[test]
    fn apply_changes_never_moves_rev_backwards() {
        let mut client = AppClient::new("ann");
        client.apply_changes(&[set("a", serde_json::json!(1))], 5);
        // A stale frame or a racing HTTP action response must not regress.
        client.apply_changes(&[set("b", serde_json::json!(2))], 3);
        assert_eq!(client.rev(), 5);
        assert_eq!(client.trees().get("b"), Some(&serde_json::json!(2)));
    }

    #[test]
    fn set_state_and_user_accessors() {
        let mut client = AppClient::new("ann");
        assert_eq!(client.user(), "ann");
        let mut trees = BTreeMap::new();
        trees.insert("count".to_string(), serde_json::json!(5));
        client.set_state(trees, 9);
        assert_eq!(client.rev(), 9);
        assert_eq!(client.trees().get("count"), Some(&serde_json::json!(5)));
    }

    #[test]
    fn state_response_replaces_mirror() {
        let mut client = AppClient::new("ann");
        client
            .apply_state_response(br#"{"rev":7,"trees":{"count":4}}"#)
            .unwrap();
        assert_eq!(client.rev(), 7);
        assert_eq!(client.trees().get("count"), Some(&serde_json::json!(4)));
    }

    #[test]
    fn domain_mirror_set_state_replaces_trees_and_rev() {
        let mut mirror = DomainMirror::default();
        let mut trees = BTreeMap::new();
        trees.insert("count".to_string(), serde_json::json!(4));
        mirror.set_state(trees, 7);
        assert_eq!(mirror.rev(), 7);
        assert_eq!(mirror.trees().get("count"), Some(&serde_json::json!(4)));
        assert_eq!(mirror.trees().len(), 1);
    }

    #[test]
    fn action_response_ok_applies_changes() {
        let mut client = AppClient::new("ann");
        let outcome = client
            .apply_action_response(
                br#"{"status":"ok","changes":[{"path":"count","op":{"set":9}}],"rev":3}"#,
            )
            .unwrap();
        assert_eq!(outcome, ActionOutcome::Applied { rev: 3 });
        assert_eq!(client.trees().get("count"), Some(&serde_json::json!(9)));
        assert_eq!(client.rev(), 3);
    }

    #[test]
    fn action_response_err_touches_nothing() {
        let mut client = AppClient::new("ann");
        client.apply_changes(&[set("count", serde_json::json!(1))], 1);
        let outcome = client
            .apply_action_response(br#"{"status":"err","error":"role_not_allowed","rev":1}"#)
            .unwrap();
        assert_eq!(
            outcome,
            ActionOutcome::Rejected {
                error: "role_not_allowed".into()
            }
        );
        assert_eq!(client.trees().get("count"), Some(&serde_json::json!(1)));
        assert_eq!(client.rev(), 1);
    }

    #[test]
    fn action_response_malformed_is_codec_error() {
        let mut client = AppClient::new("ann");
        assert!(client.apply_action_response(b"not json").is_err());
        assert!(
            client
                .apply_action_response(br#"{"status":"bogus"}"#)
                .is_err()
        );
    }

    // ---- ScopeClient: PT-0008 multi-domain ----

    #[test]
    fn scope_accessors_return_room_id_and_user() {
        let scope = ScopeClient::new("r1", "ann");
        assert_eq!(scope.scope(), "r1");
        assert_eq!(scope.user(), "ann");
    }

    #[test]
    fn scope_folds_deltas_into_their_own_domain() {
        let mut scope = ScopeClient::new("r1", "ann");
        scope.apply_domain_changes(ROOM_DOMAIN, &[set("title", serde_json::json!("hi"))], 1);
        scope.apply_domain_changes("counter", &[set("count", serde_json::json!(1))], 5);
        scope.apply_domain_changes("poll", &[set("open", serde_json::json!(true))], 2);
        // Each domain keeps its own rev and trees.
        assert_eq!(scope.room().rev(), 1);
        assert_eq!(
            scope.room().trees().get("title"),
            Some(&serde_json::json!("hi"))
        );
        let counter = scope.app("counter").unwrap();
        assert_eq!(counter.rev(), 5);
        assert_eq!(counter.trees().get("count"), Some(&serde_json::json!(1)));
        assert!(!counter.trees().contains_key("title"));
        assert_eq!(scope.app("poll").unwrap().rev(), 2);
        // App deltas never bump the room rev and vice versa.
        scope.apply_domain_changes(ROOM_DOMAIN, &[set("meta", serde_json::json!(1))], 2);
        assert_eq!(scope.room().rev(), 2);
        assert_eq!(scope.app("counter").unwrap().rev(), 5);
    }

    #[test]
    fn install_delta_emits_installed_and_needs_state() {
        let mut scope = ScopeClient::new("r1", "ann");
        let events = scope.apply_domain_changes(
            ROOM_DOMAIN,
            &[set("apps/counter", serde_json::json!("http://x/counter"))],
            1,
        );
        assert_eq!(
            events,
            vec![
                DomainEvent::Installed {
                    app: "counter".into(),
                    pkg: "http://x/counter".into(),
                },
                DomainEvent::NeedsState {
                    domain: "counter".into(),
                },
            ]
        );
        // The registry folded into the room mirror; no app mirror yet.
        assert_eq!(scope.room().rev(), 1);
        assert_eq!(
            scope.room().trees()["apps/counter"],
            serde_json::json!("http://x/counter")
        );
        assert!(scope.app("counter").is_none());
        assert_eq!(
            scope.installed_apps().collect::<Vec<_>>(),
            vec![("counter", "http://x/counter")]
        );
    }

    #[test]
    fn first_app_delta_at_rev_one_needs_no_state() {
        let mut scope = ScopeClient::new("r1", "ann");
        // Guest domains start at rev 0; the first commit's delta is the
        // complete state, so no resync is needed.
        let events =
            scope.apply_domain_changes("counter", &[set("count", serde_json::json!(1))], 1);
        assert!(events.is_empty());
        assert_eq!(scope.app("counter").unwrap().rev(), 1);
        assert_eq!(
            scope.app("counter").unwrap().trees()["count"],
            serde_json::json!(1)
        );
    }

    #[test]
    fn late_first_delta_and_gaps_emit_needs_state() {
        let mut scope = ScopeClient::new("r1", "ann");
        // First sight of a domain already at rev 4: commits 1-3 missed.
        let events = scope.apply_domain_changes("late", &[set("x", serde_json::json!(1))], 4);
        assert_eq!(
            events,
            vec![DomainEvent::NeedsState {
                domain: "late".into()
            }]
        );
        // The delta is still folded; the snapshot will repair it.
        assert_eq!(scope.app("late").unwrap().rev(), 4);
        // A contiguous delta needs nothing.
        let events = scope.apply_domain_changes("late", &[set("y", serde_json::json!(2))], 5);
        assert!(events.is_empty());
        // A gap on a seeded domain resyncs too.
        scope
            .apply_state_response("late", br#"{"rev":9,"trees":{"x":1}}"#)
            .unwrap();
        let events = scope.apply_domain_changes("late", &[set("z", serde_json::json!(3))], 11);
        assert_eq!(
            events,
            vec![DomainEvent::NeedsState {
                domain: "late".into()
            }]
        );
    }

    #[test]
    fn room_domain_gap_emits_needs_state() {
        let mut scope = ScopeClient::new("r1", "ann");
        // Fresh mirror at rev 0; first frame at rev 3 missed commits 1-2.
        let events = scope.apply_domain_changes(ROOM_DOMAIN, &[set("a", serde_json::json!(1))], 3);
        assert_eq!(
            events,
            vec![DomainEvent::NeedsState {
                domain: ROOM_DOMAIN.into()
            }]
        );
        assert_eq!(scope.room().rev(), 3);
    }

    #[test]
    fn uninstall_delta_drops_the_app_mirror() {
        let mut scope = ScopeClient::new("r1", "ann");
        scope.apply_domain_changes(
            ROOM_DOMAIN,
            &[set("apps/counter", serde_json::json!("http://x/counter"))],
            1,
        );
        scope
            .apply_state_response("counter", br#"{"rev":2,"trees":{"count":7}}"#)
            .unwrap();
        let events = scope.apply_domain_changes(ROOM_DOMAIN, &[del("apps/counter")], 2);
        assert_eq!(
            events,
            vec![DomainEvent::Uninstalled {
                app: "counter".into()
            }]
        );
        assert!(scope.app("counter").is_none());
        assert!(scope.apps().is_empty());
        assert!(scope.installed_apps().next().is_none());
    }

    #[test]
    fn room_state_response_seeds_registry_and_diffs_it() {
        let mut scope = ScopeClient::new("r1", "ann");
        let events = scope
            .apply_state_response(
                ROOM_DOMAIN,
                br#"{"rev":1,"trees":{"apps/a":"http://x/a","apps/b":"http://x/b","title":"t"}}"#,
            )
            .unwrap();
        assert_eq!(
            events,
            vec![
                DomainEvent::Installed {
                    app: "a".into(),
                    pkg: "http://x/a".into(),
                },
                DomainEvent::NeedsState { domain: "a".into() },
                DomainEvent::Installed {
                    app: "b".into(),
                    pkg: "http://x/b".into(),
                },
                DomainEvent::NeedsState { domain: "b".into() },
            ]
        );
        assert_eq!(scope.room().rev(), 1);
        // Seed `a`; `b` stays unmirrored.
        scope
            .apply_state_response("a", br#"{"rev":0,"trees":{}}"#)
            .unwrap();
        // Snapshot 2: `b` uninstalled, `a` pkg changed -> reinstall event.
        let events = scope
            .apply_state_response(ROOM_DOMAIN, br#"{"rev":2,"trees":{"apps/a":"http://y/a"}}"#)
            .unwrap();
        assert_eq!(
            events,
            vec![
                DomainEvent::Installed {
                    app: "a".into(),
                    pkg: "http://y/a".into(),
                },
                DomainEvent::Uninstalled { app: "b".into() },
            ]
        );
        // `a`'s mirror survives (it was never uninstalled); `b` never had one.
        assert!(scope.app("a").is_some());
        assert!(scope.app("b").is_none());
    }

    #[test]
    fn room_state_snapshot_drops_mirror_of_removed_registry_entry() {
        let mut scope = ScopeClient::new("r1", "ann");
        scope.apply_domain_changes(
            ROOM_DOMAIN,
            &[set("apps/x", serde_json::json!("http://x/x"))],
            1,
        );
        scope
            .apply_state_response("x", br#"{"rev":3,"trees":{"v":1}}"#)
            .unwrap();
        assert!(scope.app("x").is_some());
        // Registry loses `apps/x` between snapshots -> uninstall -> drop.
        let events = scope
            .apply_state_response(ROOM_DOMAIN, br#"{"rev":2,"trees":{}}"#)
            .unwrap();
        assert_eq!(events, vec![DomainEvent::Uninstalled { app: "x".into() }]);
        assert!(scope.app("x").is_none());
    }

    #[test]
    fn legacy_app_field_still_routes_the_domain() {
        let mut scope = ScopeClient::new("r1", "ann");
        // Pre-PT-0008 server: only `app`, no `domain`.
        let events = scope
            .apply_changes_frame(
                br#"{"type":"changes","app":"counter","rev":1,"changes":[{"path":"n","op":{"set":1}}]}"#,
            )
            .unwrap();
        assert!(events.is_empty());
        assert_eq!(scope.app("counter").unwrap().rev(), 1);
        assert_eq!(
            scope.app("counter").unwrap().trees()["n"],
            serde_json::json!(1)
        );
        // `domain` wins when both are present.
        scope
            .apply_changes_frame(
                br#"{"type":"changes","domain":"room","app":"counter","rev":2,"changes":[{"path":"m","op":{"set":2}}]}"#,
            )
            .unwrap();
        assert_eq!(scope.room().rev(), 2);
        assert_eq!(scope.room().trees()["m"], serde_json::json!(2));
        assert_eq!(scope.app("counter").unwrap().rev(), 1);
    }

    #[test]
    fn changes_frame_folds_room_registry_from_json() {
        let mut scope = ScopeClient::new("r1", "ann");
        let events = scope
            .apply_changes_frame(
                br#"{"type":"changes","domain":"room","app":"room","rev":1,"changes":[{"path":"apps/counter","op":{"set":"http://x/c"}}]}"#,
            )
            .unwrap();
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], DomainEvent::Installed { .. }));
        assert!(matches!(events[1], DomainEvent::NeedsState { .. }));
    }

    #[test]
    fn non_changes_frames_are_ignored() {
        let mut scope = ScopeClient::new("r1", "ann");
        for frame in [
            br#"{"type":"hello","room":"r1","client_id":"c1","room_rev":0,"apps":[]}"#.as_slice(),
            br#"{"type":"presence","event":"join","client_id":"c2"}"#.as_slice(),
            br#"{"type":"presence_state","members":[]}"#.as_slice(),
            br#"{"type":"action_result","app":"counter","ok":true,"rev":1,"output":null}"#
                .as_slice(),
            br#"{"type":"error","error":"bad"}"#.as_slice(),
        ] {
            assert_eq!(scope.apply_changes_frame(frame).unwrap(), Vec::new());
        }
        assert_eq!(scope.room().rev(), 0);
        assert!(scope.apps().is_empty());
    }

    #[test]
    fn changes_frame_without_domain_or_app_is_codec_error() {
        let mut scope = ScopeClient::new("r1", "ann");
        assert!(scope.apply_changes_frame(b"not json").is_err());
        assert!(
            scope
                .apply_changes_frame(br#"{"type":"changes","rev":1,"changes":[]}"#)
                .is_err()
        );
    }

    #[test]
    fn request_builders_emit_room_host_paths() {
        let scope = ScopeClient::new("r1", "ann");
        assert_eq!(
            scope.state_request(ROOM_DOMAIN),
            OutboundRequest {
                method: HttpMethod::Get,
                path: "/rooms/r1/state".into(),
                body: None,
            }
        );
        assert_eq!(
            scope.state_request("counter"),
            OutboundRequest {
                method: HttpMethod::Get,
                path: "/rooms/r1/apps/counter/state".into(),
                body: None,
            }
        );
        assert_eq!(
            scope.install_request("counter", Some("http://x/counter")),
            OutboundRequest {
                method: HttpMethod::Post,
                path: "/rooms/r1/apps".into(),
                body: Some(serde_json::json!({
                    "app": "counter",
                    "pkg": "http://x/counter",
                })),
            }
        );
        // `pkg` omitted lets the server pick its default.
        assert_eq!(
            scope.install_request("counter", None).body,
            Some(serde_json::json!({ "app": "counter" }))
        );
        assert_eq!(
            scope.uninstall_request("counter"),
            OutboundRequest {
                method: HttpMethod::Delete,
                path: "/rooms/r1/apps/counter".into(),
                body: None,
            }
        );
    }

    #[test]
    fn scope_app_keeps_the_single_app_api() {
        let mut scope = ScopeClient::new("r1", "ann");
        scope
            .apply_state_response("counter", br#"{"rev":1,"trees":{"count":4}}"#)
            .unwrap();
        let last = Rc::new(RefCell::new(None));
        let mut rt = FakeRt { last: last.clone() };
        scope
            .ensure_app("counter")
            .load_ui(&mut rt, b"wasm")
            .unwrap();
        let scene = scope.app_mut("counter").unwrap().frame(7).unwrap();
        assert!(matches!(scene.root, Node::Text { .. }));
        let req = last.borrow().clone().unwrap();
        assert_eq!(req.user, "ann");
        assert_eq!(req.now, 7);
        assert_eq!(req.trees["count"], serde_json::json!(4));
        // Action responses still fold through the per-app session.
        let outcome = scope
            .app_mut("counter")
            .unwrap()
            .apply_action_response(
                br#"{"status":"ok","changes":[{"path":"count","op":{"set":9}}],"rev":2}"#,
            )
            .unwrap();
        assert_eq!(outcome, ActionOutcome::Applied { rev: 2 });
        assert_eq!(scope.app("counter").unwrap().rev(), 2);
    }

    #[test]
    fn non_registry_room_paths_emit_no_events() {
        let mut scope = ScopeClient::new("r1", "ann");
        // `apps/a/b` is ordinary room-domain data, not a registry record.
        let events = scope.apply_domain_changes(
            ROOM_DOMAIN,
            &[
                set("apps/a/b", serde_json::json!(1)),
                set("title", serde_json::json!("t")),
            ],
            1,
        );
        assert!(events.is_empty());
        assert_eq!(scope.room().trees()["apps/a/b"], serde_json::json!(1));
        assert!(scope.installed_apps().next().is_none());
    }
}
