//! Sans-I/O room state for wasm app instances.
//!
//! [`Room`] owns the committed state of every app in a room: the flat tree
//! map (`path -> JSON value`), the revision counter and the last guest
//! snapshot blob. It contains no sockets, no storage and no runtime — wasm
//! calls go through the [`WasmInstance`] port, so the whole state machine is
//! testable with a fake instance and reusable by the Cloudflare Durable
//! Object, a native dev server or tests.
//!
//! # Model
//!
//! - The **guest owns draft state**; the **host owns committed state**. A
//!   `run` call returns absolute [`Change`]s which [`Room::dispatch`]
//!   applies to the tree map, bumps `rev`, then asks the guest for a
//!   `snapshot` it stores for the next wake.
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

/// Committed state of one app instance. Serde shape is the persistence
/// format hosts store between activations.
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

/// A room's committed app states. Serde shape is the persistence format.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Room {
    apps: BTreeMap<String, App>,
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

/// Everything [`Room`] can fail with.
#[derive(Debug, Error)]
pub enum RoomError {
    /// No app is registered under that id.
    #[error("unknown app `{0}`")]
    UnknownApp(String),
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
