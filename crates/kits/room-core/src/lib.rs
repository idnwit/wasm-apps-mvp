//! Sans-I/O room state for wasm app instances.
//!
//! [`Room`] owns the committed state of a room as a set of sync domains
//! (PT-0008): one managed [`Domain`] — room metadata plus the
//! installed-app registry — and one guest [`App`] domain per app id, each
//! a flat tree map (`path -> JSON value`) with its own revision counter.
//! Guest domains additionally keep the last guest snapshot blob. The
//! room contains no sockets, no storage and no runtime — wasm calls go
//! through the [`WasmInstance`] port, so the whole state machine is
//! testable with a fake instance and reusable by the Cloudflare Durable
//! Object, a native dev server or tests.
//!
//! # Model
//!
//! - The **guest owns draft state**; the **host owns committed state**. A
//!   `run` call returns absolute [`Change`]s which [`Room::dispatch`]
//!   applies to one app's tree map, bumps that app's `rev`, then asks the
//!   guest for a `snapshot` it stores for the next wake. A commit bumps
//!   exactly one domain's `rev`.
//! - The managed domain mutates only through host operations
//!   ([`Room::install`], [`Room::uninstall`]); no guest writes into it.
//!   Install records `apps/{app}` = package base URL; uninstall deletes
//!   the path *and* destroys the guest domain (PT-0008 MVP: no
//!   retention).
//! - On wake (fresh instance, e.g. after DO hibernation) the host calls
//!   [`Room::restore`], which feeds the stored snapshot back through the
//!   guest's `restore` export so draft and committed state agree again.
//!
//! # Usage
//!
//! ```ignore
//! use room_core::Room;
//! use proto::{RunRequest, Ctx, Role};
//!
//! let mut room = Room::new();
//! room.register("counter");
//! let out = room.dispatch("counter", &mut *guest, req)?;
//! ```

use app_host::{HostError, WasmInstance};
use proto::{Change, ChangeOp, FrameRequest, RunOutput, RunRequest};
use serde_json::Value;
use std::collections::BTreeMap;
use thiserror::Error;

/// Sync-domain id of the managed room domain (PT-0008). Domain ids are
/// unique within a scope, so an app may not use this id: [`Room::install`]
/// rejects it and hosts must not `register` it for guest use.
pub const ROOM_DOMAIN: &str = "room";

/// Committed state of one app instance — a guest sync domain (PT-0008).
/// Serde shape is the persistence format hosts store between activations.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct App {
    /// Revision counter, bumped on every applied change set.
    pub rev: u64,
    /// Committed tree map: app-relative path -> JSON value.
    pub trees: BTreeMap<String, Value>,
    /// Last snapshot reported by the guest's `snapshot` export, kept as the
    /// JSON value it encodes.
    pub snapshot: Option<Value>,
}

/// The managed room domain (PT-0008): `{rev, trees}` of scope metadata
/// and the installed-app registry, mutated only by host operations. The
/// guest-domain counterpart of [`App`] without a snapshot blob.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Domain {
    /// Revision counter, bumped on every applied change set.
    pub rev: u64,
    /// Committed tree map: domain-relative path -> JSON value. Installed
    /// apps live at `apps/{app_id}` = package base URL.
    pub trees: BTreeMap<String, Value>,
}

/// A room's committed state: the managed [`Domain`] plus every guest
/// [`App`] domain. Serde shape is the persistence format; the `room`
/// field defaults so pre-PT-0008 stored rooms still load.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Room {
    apps: BTreeMap<String, App>,
    /// The managed sync domain ([`ROOM_DOMAIN`]): room metadata and the
    /// installed-app registry. A commit bumps exactly one domain's `rev`.
    #[serde(default)]
    room: Domain,
}

/// Result of one dispatched action: the guest's verdict plus the revision
/// the host assigned (0 when the action was rejected).
#[derive(Debug)]
pub struct Dispatch {
    /// What the guest answered.
    pub output: RunOutput,
    /// Committed revision after this dispatch.
    pub rev: u64,
}

/// Result of a managed-domain host operation ([`Room::install`]): the
/// changes committed to the room domain and its revision afterwards.
/// `changes` is empty and `rev` unchanged on an idempotent no-op.
#[derive(Debug)]
pub struct Managed {
    /// Absolute [`Change`]s applied to the room domain's tree map.
    pub changes: Vec<Change>,
    /// Room-domain revision after the commit.
    pub rev: u64,
}

/// Result of [`Room::uninstall`]: the managed-domain commit plus whether a
/// guest domain was destroyed alongside.
#[derive(Debug)]
pub struct Uninstall {
    /// Changes applied to the room domain (the `apps/{app}` delete; empty
    /// when the app was not installed).
    pub changes: Vec<Change>,
    /// Room-domain revision after the commit (unchanged on no-op).
    pub rev: u64,
    /// `true` when a guest domain `app` existed and was destroyed — the
    /// host must then drop its live guest instances for `app`.
    pub dropped_app: bool,
}

/// Everything [`Room`] can fail with.
#[derive(Debug, Error)]
pub enum RoomError {
    /// No app is registered under that id.
    #[error("unknown app `{0}`")]
    UnknownApp(String),
    /// The app id is reserved for the managed room domain (PT-0008).
    #[error("app id `{0}` is reserved for the managed room domain")]
    ReservedApp(String),
    /// The guest call failed.
    #[error("guest call failed: {0}")]
    Host(#[from] HostError),
    /// Guest output was not valid protocol JSON.
    #[error("guest output decode failed: {0}")]
    Codec(String),
}

impl Room {
    /// An empty room.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an app id with empty committed state. Re-registering resets
    /// the app — callers must not do that for a live app.
    pub fn register(&mut self, app: &str) {
        self.apps.entry(app.to_string()).or_default();
    }

    /// Committed state of `app`, if registered.
    pub fn app(&self, app: &str) -> Option<&App> {
        self.apps.get(app)
    }

    /// The managed sync domain (PT-0008, [`ROOM_DOMAIN`]): `{rev, trees}`
    /// of room metadata and the installed-app registry.
    pub fn room_domain(&self) -> &Domain {
        &self.room
    }

    /// Installs `app` into the managed domain (PT-0008): sets the
    /// `apps/{app}` path to `pkg` (the package base URL clients fetch
    /// artifacts from), bumps the room-domain `rev` and creates the empty
    /// guest domain. Reinstalling with the same `pkg` is an idempotent
    /// no-op — no changes, `rev` unchanged; a different `pkg` updates the
    /// record and keeps the guest domain's committed state.
    ///
    /// `app` must be a single path segment and must not be
    /// [`ROOM_DOMAIN`]; hosts validate the segment shape, this method
    /// rejects the reserved id.
    pub fn install(&mut self, app: &str, pkg: &str) -> Result<Managed, RoomError> {
        if app == ROOM_DOMAIN {
            return Err(RoomError::ReservedApp(app.to_string()));
        }
        // The guest domain is created at install (PT-0008); it survives
        // reinstalls and is only destroyed by `uninstall`.
        self.apps.entry(app.to_string()).or_default();
        let path = format!("apps/{app}");
        let value = Value::String(pkg.to_string());
        if self.room.trees.get(&path) == Some(&value) {
            return Ok(Managed {
                changes: Vec::new(),
                rev: self.room.rev,
            });
        }
        self.room.trees.insert(path.clone(), value.clone());
        self.room.rev += 1;
        Ok(Managed {
            changes: vec![Change {
                path,
                op: ChangeOp::Set(value),
            }],
            rev: self.room.rev,
        })
    }

    /// Uninstalls `app` (PT-0008): deletes the `apps/{app}` path from the
    /// managed domain — bumping its `rev` only when the path existed —
    /// and destroys the guest domain `app`, dropping its committed state
    /// (the MVP retention decision). Never fails: uninstalling an absent
    /// app is a no-op for the managed domain, though a stray guest domain
    /// is still dropped. The host must drop live guest instances when
    /// [`Uninstall::dropped_app`] is set.
    pub fn uninstall(&mut self, app: &str) -> Uninstall {
        let path = format!("apps/{app}");
        let installed = self.room.trees.remove(&path).is_some();
        let dropped_app = self.apps.remove(app).is_some();
        let (changes, rev) = if installed {
            self.room.rev += 1;
            (
                vec![Change {
                    path,
                    op: ChangeOp::Delete,
                }],
                self.room.rev,
            )
        } else {
            (Vec::new(), self.room.rev)
        };
        Uninstall {
            changes,
            rev,
            dropped_app,
        }
    }

    /// Runs one action through `inst` and commits its changes.
    ///
    /// Serializes `req`, calls the guest's `run` export, applies `changes`
    /// on success (bumping `rev`), then refreshes the stored snapshot. On
    /// `RunOutput::Err` nothing is committed and no snapshot is taken.
    pub fn dispatch(
        &mut self,
        app: &str,
        inst: &mut dyn WasmInstance,
        req: RunRequest,
    ) -> Result<Dispatch, RoomError> {
        let state = self
            .apps
            .get_mut(app)
            .ok_or_else(|| RoomError::UnknownApp(app.to_string()))?;
        let input = serde_json::to_vec(&req)
            .map_err(|e| RoomError::Codec(format!("encode request: {e}")))?;
        let out = inst.call("run", &input)?;
        let output: RunOutput = serde_json::from_slice(&out)
            .map_err(|e| RoomError::Codec(format!("decode run output: {e}")))?;
        let RunOutput::Ok { changes } = &output else {
            return Ok(Dispatch {
                output,
                rev: state.rev,
            });
        };
        for change in changes {
            apply_change(&mut state.trees, change);
        }
        state.rev += 1;
        let snap = inst.call("snapshot", &[])?;
        state.snapshot = Some(
            serde_json::from_slice(&snap)
                .map_err(|e| RoomError::Codec(format!("decode snapshot: {e}")))?,
        );
        Ok(Dispatch {
            output,
            rev: state.rev,
        })
    }

    /// Feeds the stored snapshot back into a fresh `inst` so its draft state
    /// matches the committed trees. No-op when no snapshot was ever stored.
    pub fn restore(&self, app: &str, inst: &mut dyn WasmInstance) -> Result<(), RoomError> {
        let Some(state) = self.apps.get(app) else {
            return Err(RoomError::UnknownApp(app.to_string()));
        };
        let Some(snapshot) = &state.snapshot else {
            return Ok(());
        };
        let bytes = serde_json::to_vec(snapshot)
            .map_err(|e| RoomError::Codec(format!("encode snapshot: {e}")))?;
        inst.call("restore", &bytes)?;
        Ok(())
    }

    /// Builds the [`FrameRequest`] a UI guest needs to draw `app` for `user`.
    pub fn frame_input(&self, app: &str, user: &str, now: u64) -> Option<FrameRequest> {
        let state = self.apps.get(app)?;
        Some(FrameRequest {
            user: user.to_string(),
            now,
            trees: state.trees.clone(),
        })
    }
}

/// Applies one [`Change`] to a committed tree map. Public so client shells
/// can mirror action responses without duplicating the rule.
pub fn apply_change(trees: &mut BTreeMap<String, Value>, change: &Change) {
    match &change.op {
        ChangeOp::Set(value) => {
            trees.insert(change.path.clone(), value.clone());
        }
        ChangeOp::Delete => {
            trees.remove(&change.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{Ctx, Role};
    use serde_json::json;

    /// Fake guest: `run` answers `Ok` with a fixed change set, `snapshot`
    /// a fixed blob, `restore` succeeds. Enough to exercise dispatch.
    struct FakeGuest {
        changes: Vec<Change>,
    }

    impl WasmInstance for FakeGuest {
        fn call(&mut self, export: &'static str, _input: &[u8]) -> Result<Vec<u8>, HostError> {
            match export {
                "run" => {
                    let out = RunOutput::Ok {
                        changes: self.changes.clone(),
                    };
                    Ok(serde_json::to_vec(&out).unwrap())
                }
                "snapshot" => Ok(serde_json::to_vec(&json!({"snap": true})).unwrap()),
                "restore" => Ok(Vec::new()),
                _ => Err(HostError::MissingExport(export)),
            }
        }
    }

    fn request() -> RunRequest {
        RunRequest {
            ctx: Ctx {
                actor: "user".into(),
                id: "u1".into(),
                role: Role::User,
                now: 1,
            },
            action: json!({"op": "inc"}),
        }
    }

    /// PT-0008: install records `apps/{app}` = pkg in the managed domain,
    /// bumps its rev and creates the empty guest domain.
    #[test]
    fn install_records_app_and_creates_guest_domain() {
        let mut room = Room::new();
        let m = room.install("counter", "http://x/counter").unwrap();
        assert_eq!(m.rev, 1);
        assert_eq!(m.changes.len(), 1);
        assert_eq!(m.changes[0].path, "apps/counter");
        assert_eq!(m.changes[0].op, ChangeOp::Set(json!("http://x/counter")));
        let domain = room.room_domain();
        assert_eq!(domain.rev, 1);
        assert_eq!(domain.trees["apps/counter"], json!("http://x/counter"));
        let app = room.app("counter").unwrap();
        assert_eq!(app.rev, 0);
        assert!(app.trees.is_empty());
    }

    /// PT-0008: reinstalling the same pkg is a no-op — no changes, rev
    /// unchanged (idempotent for client retries).
    #[test]
    fn install_same_pkg_is_noop() {
        let mut room = Room::new();
        room.install("counter", "http://x/counter").unwrap();
        let again = room.install("counter", "http://x/counter").unwrap();
        assert!(again.changes.is_empty());
        assert_eq!(again.rev, 1);
        assert_eq!(room.room_domain().rev, 1);
    }

    /// PT-0008: reinstalling with a different pkg updates the record —
    /// one more commit — and keeps the guest domain's state.
    #[test]
    fn install_new_pkg_updates_record() {
        let mut room = Room::new();
        room.install("counter", "http://x/counter").unwrap();
        let mut guest = FakeGuest {
            changes: vec![Change {
                path: "count".into(),
                op: ChangeOp::Set(json!(1)),
            }],
        };
        room.dispatch("counter", &mut guest, request()).unwrap();
        let m = room.install("counter", "http://y/counter").unwrap();
        assert_eq!(m.rev, 2);
        assert_eq!(m.changes.len(), 1);
        assert_eq!(
            room.room_domain().trees["apps/counter"],
            json!("http://y/counter")
        );
        // Guest domain untouched: rev and trees survive the reinstall.
        let app = room.app("counter").unwrap();
        assert_eq!(app.rev, 1);
        assert_eq!(app.trees["count"], json!(1));
    }

    /// PT-0008: the managed domain id is reserved — an app may not claim
    /// it or its deltas would fold into the wrong mirror.
    #[test]
    fn install_rejects_reserved_domain_id() {
        let mut room = Room::new();
        let err = room.install(ROOM_DOMAIN, "http://x/room").unwrap_err();
        assert!(matches!(err, RoomError::ReservedApp(_)));
    }

    /// PT-0008: uninstall deletes the registry path (one managed commit)
    /// and destroys the guest domain — state loss is the MVP decision.
    #[test]
    fn uninstall_removes_record_and_guest_domain() {
        let mut room = Room::new();
        room.install("counter", "http://x/counter").unwrap();
        let mut guest = FakeGuest {
            changes: vec![Change {
                path: "count".into(),
                op: ChangeOp::Set(json!(1)),
            }],
        };
        room.dispatch("counter", &mut guest, request()).unwrap();
        let u = room.uninstall("counter");
        assert_eq!(u.rev, 2);
        assert_eq!(u.changes.len(), 1);
        assert_eq!(u.changes[0].path, "apps/counter");
        assert_eq!(u.changes[0].op, ChangeOp::Delete);
        assert!(u.dropped_app);
        assert!(!room.room_domain().trees.contains_key("apps/counter"));
        assert!(room.app("counter").is_none());
    }

    /// PT-0008: uninstalling an absent app commits nothing to the managed
    /// domain, but still drops a stray guest domain.
    #[test]
    fn uninstall_absent_app_still_drops_guest_domain() {
        let mut room = Room::new();
        room.register("ghost");
        let u = room.uninstall("ghost");
        assert!(u.changes.is_empty());
        assert_eq!(u.rev, 0);
        assert!(u.dropped_app);
        assert!(room.app("ghost").is_none());
        let u = room.uninstall("never");
        assert!(u.changes.is_empty());
        assert!(!u.dropped_app);
    }

    /// PT-0008: a commit bumps exactly one domain's rev — an app dispatch
    /// leaves the managed rev alone and vice versa.
    #[test]
    fn domains_have_independent_revs() {
        let mut room = Room::new();
        room.install("counter", "http://x/counter").unwrap();
        assert_eq!(room.room_domain().rev, 1);
        let mut guest = FakeGuest {
            changes: vec![Change {
                path: "count".into(),
                op: ChangeOp::Set(json!(1)),
            }],
        };
        room.dispatch("counter", &mut guest, request()).unwrap();
        assert_eq!(room.app("counter").unwrap().rev, 1);
        assert_eq!(room.room_domain().rev, 1);
        room.install("poll", "http://x/poll").unwrap();
        assert_eq!(room.room_domain().rev, 2);
        assert_eq!(room.app("counter").unwrap().rev, 1);
        assert_eq!(room.app("poll").unwrap().rev, 0);
    }

    /// PT-0008: pre-domain Room JSON (`{"apps": {...}}` only) still loads
    /// with an empty managed domain; new writes carry the `room` field.
    #[test]
    fn serde_loads_pre_domain_room() {
        let saved = r#"{"apps":{"counter":{"rev":3,"trees":{"count":1},"snapshot":null}}}"#;
        let room: Room = serde_json::from_str(saved).unwrap();
        assert_eq!(room.app("counter").unwrap().rev, 3);
        assert_eq!(room.room_domain().rev, 0);
        assert!(room.room_domain().trees.is_empty());
        let out = serde_json::to_value(&room).unwrap();
        assert_eq!(out["room"]["rev"], json!(0));
        assert!(out["room"]["trees"].is_object());
    }
}
