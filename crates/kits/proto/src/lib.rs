//! Wire vocabulary for wasm app packages: the manifest, the server `run`
//! protocol, the UI `frame` protocol and the scene node tree every renderer
//! understands.
//!
//! This crate is the innermost kit: plain serde types, no I/O, no runtime
//! types. Guests (wasm app crates), hosts (`app-host` adapters), the room
//! worker and every shell share these definitions so the package contract
//! stays identical on browser, native and Cloudflare.
//!
//! # ABI summary
//!
//! Every guest export has the signature `fn(u32) -> u32`: the argument is the
//! input length, the return is the output length; JSON bytes travel through
//! linear memory at the offsets `in_ptr()`/`out_ptr()` report. `describe`,
//! `snapshot` and `run`-less calls pass an empty input.
//!
//! # Usage
//!
//! ```
//! use proto::{RunRequest, Ctx, Role};
//! use serde_json::json;
//!
//! let req = RunRequest {
//!     ctx: Ctx { actor: "user".into(), id: "ann".into(), role: Role::User, now: 1 },
//!     action: json!({"op": "increment"}),
//! };
//! let bytes = serde_json::to_vec(&req).unwrap();
//! ```

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Server-side ABI identifier carried in manifests and `describe` output.
pub const SERVER_ABI: &str = "wasm-app-server/1";
/// UI-side ABI identifier carried in manifests and `describe` output.
pub const UI_ABI: &str = "wasm-app-ui/1";

/// Package manifest: identity plus the sha256 of every shipped file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// App identifier, also the directory name under the package base URL.
    pub id: String,
    /// ABI of `server.wasm` ([`SERVER_ABI`]).
    pub abi: String,
    /// App version reported by the guest's `describe` output.
    pub version: u32,
    /// `path -> sha256 hex` for every file in the package.
    pub files: BTreeMap<String, String>,
}

/// What a server guest reports about itself (`describe` export).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Describe {
    /// App identifier.
    pub id: String,
    /// ABI identifier ([`SERVER_ABI`]).
    pub abi: String,
    /// Action names the guest accepts (documentation/UX hint only).
    pub actions: Vec<String>,
    /// Semantic version reported by the guest.
    pub version: u32,
}

/// Caller role, used by guests for permission checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Full access.
    Admin,
    /// Standard participant; may mutate.
    User,
    /// Read-only.
    Viewer,
}

/// Trusted context the host injects into every `run` request. Guests must
/// treat it as authoritative and never trust actor claims inside `action`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ctx {
    /// Broad actor class (`"admin"`, `"user"`, ...).
    pub actor: String,
    /// Stable actor identity within the room.
    pub id: String,
    /// Permission role.
    pub role: Role,
    /// Server-assigned room time in milliseconds; never wall-clock inside
    /// the guest.
    pub now: u64,
}

/// One committed change emitted by a guest: set `value` at `path`, or remove
/// `path` when `op` is [`ChangeOp::Delete`]. Paths are app-relative
/// (`"count"`, `"labels/ann"`); the host namespaces them per app instance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Change {
    /// App-relative tree path.
    pub path: String,
    /// The mutation.
    pub op: ChangeOp,
}

/// Mutation applied by a [`Change`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeOp {
    /// Store `value` at the path.
    Set(Value),
    /// Remove the path.
    Delete,
}

/// Guest output of the `run` export: the result of one action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum RunOutput {
    /// Action accepted; `changes` mutate the committed tree map.
    Ok {
        /// Ordered changes to apply.
        changes: Vec<Change>,
    },
    /// Action rejected; nothing is applied.
    Err {
        /// Machine-readable reason (`"role_not_allowed"`, `"bad_action"`, ...).
        error: String,
    },
}

/// Host input to the `run` export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRequest {
    /// Trusted caller context.
    pub ctx: Ctx,
    /// Opaque action payload, shape defined by the app.
    pub action: Value,
}

/// Host input to the `frame` export of a UI guest: everything needed to draw
/// one scene — the committed trees of this app plus viewer identity and time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameRequest {
    /// Viewer identity (for per-user trees such as `labels/<id>`).
    pub user: String,
    /// Server-assigned room time in milliseconds.
    pub now: u64,
    /// Committed tree map of this app instance: path -> value.
    pub trees: BTreeMap<String, Value>,
}

/// One node of the scene tree a UI guest emits and every renderer draws.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Node {
    /// Vertically stacked children.
    Column {
        /// Child nodes.
        children: Vec<Node>,
    },
    /// Horizontally laid-out children.
    Row {
        /// Child nodes.
        children: Vec<Node>,
    },
    /// Static text.
    Text {
        /// Text content.
        text: String,
    },
    /// Clickable button; `action` is posted to the room on click.
    Button {
        /// Visible label.
        label: String,
        /// Action payload sent on click.
        action: Value,
    },
    /// Single-line text input; `action` is posted with the entered text on
    /// submit.
    Input {
        /// Field label.
        label: String,
        /// Current committed value.
        value: String,
        /// Action template; renderers merge `{ "text": <input> }` into it.
        action: Value,
    },
}

/// A complete frame: the root node of the scene tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    /// Root node.
    pub root: Node,
}
