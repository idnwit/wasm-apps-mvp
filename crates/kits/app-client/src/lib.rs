//! `app-client`: the sans-I/O half of every wasm app client.
//!
//! Owns one app's mirrored committed state — the flat `path -> value` tree
//! map plus the room `rev` — and the UI guest instance that turns that
//! state into [`Scene`]s. It speaks the `wasm-app-ui/1` ABI through the
//! [`WasmRuntime`]/[`WasmInstance`] ports and decodes the room's HTTP
//! response shapes (`/state`, `/action`), but performs no I/O itself:
//! sockets, clocks and the concrete wasm engine are the caller's job.
//! That split is what lets the Android and iOS demos, the desktop shell
//! and headless tests share one session core — the same division
//! `web/ui-demo` makes between its fetch layer and its `trees` mirror.
//!
//! # Flow
//!
//! 1. [`AppClient::load_ui`] instantiates `ui/ui.wasm` on a
//!    [`WasmRuntime`] the caller owns (wasmi on mobile, wasmtime on
//!    desktop).
//! 2. [`AppClient::apply_state_response`] folds a `GET .../state` body
//!    (`{rev, trees}`) into the mirror; a 404 means "app not registered
//!    yet" and the caller skips this step, leaving empty state.
//! 3. [`AppClient::frame`] builds the [`FrameRequest`] and returns the
//!    guest's [`Scene`].
//! 4. After `POST .../action`, [`AppClient::apply_action_response`] folds
//!    the `{status, changes?, rev?}` body back into the mirror; the next
//!    `frame` shows the committed result.
//!
//! # Usage
//!
//! ```ignore
//! use app_client::AppClient;
//! use app_host::WasmRuntime;
//!
//! let mut client = AppClient::new("ann");
//! client.load_ui(&mut rt, &ui_wasm)?;
//! client.apply_state_response(&state_body)?;
//! let scene = client.frame(now_ms())?;
//! let outcome = client.apply_action_response(&action_body)?;
//! ```

use app_host::{HostError, Limits, WasmInstance, WasmRuntime};
use proto::{Change, ChangeOp, FrameRequest, Scene};
use serde_json::Value;
use std::collections::BTreeMap;
use thiserror::Error;

/// Everything [`AppClient`] can fail with.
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

/// One app's client-side session: mirrored committed state plus the UI
/// guest. Single-threaded by design — mobile shells drive it from the UI
/// thread exactly like `web/ui-demo` drives its `trees` map.
pub struct AppClient {
    /// Viewer identity sent as `frame.user` (per-user trees such as
    /// `labels/<id>`).
    user: String,
    /// Committed tree map mirror: app-relative path -> JSON value.
    trees: BTreeMap<String, Value>,
    /// Last committed revision seen (`/state` or action response).
    rev: u64,
    /// The UI guest; `None` until [`AppClient::load_ui`] succeeds.
    ui: Option<Box<dyn WasmInstance>>,
}

impl AppClient {
    /// An empty session for viewer `user`.
    pub fn new(user: impl Into<String>) -> Self {
        Self {
            user: user.into(),
            trees: BTreeMap::new(),
            rev: 0,
            ui: None,
        }
    }

    /// Viewer identity.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// The mirrored committed tree map.
    pub fn trees(&self) -> &BTreeMap<String, Value> {
        &self.trees
    }

    /// Last committed revision.
    pub fn rev(&self) -> u64 {
        self.rev
    }

    /// Replaces the mirror with a `/state` snapshot (`{rev, trees}`). Used
    /// on app (re)selection; pass empty state for a 404.
    pub fn set_state(&mut self, trees: BTreeMap<String, Value>, rev: u64) {
        self.trees = trees;
        self.rev = rev;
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
        let v: Value =
            serde_json::from_slice(body).map_err(|e| ClientError::Codec(format!("state: {e}")))?;
        let rev = v.get("rev").and_then(Value::as_u64).unwrap_or(0);
        let trees = match v.get("trees") {
            Some(t) => serde_json::from_value(t.clone())
                .map_err(|e| ClientError::Codec(format!("state trees: {e}")))?,
            None => BTreeMap::new(),
        };
        self.set_state(trees, rev);
        Ok(())
    }

    /// Folds a `POST .../action` response body (`{"status":..,"changes"?,
    /// "rev"?,"error"?}`) into the mirror. `status:"ok"` applies the
    /// absolute set/delete [`Change`]s — re-applying a committed change is
    /// a no-op, same rule as `web/ui-demo`'s `applyChange`.
    pub fn apply_action_response(&mut self, body: &[u8]) -> Result<ActionOutcome, ClientError> {
        let v: Value = serde_json::from_slice(body)
            .map_err(|e| ClientError::Codec(format!("action response: {e}")))?;
        match v.get("status").and_then(Value::as_str) {
            Some("ok") => {
                let changes = match v.get("changes") {
                    Some(c) => serde_json::from_value(c.clone())
                        .map_err(|e| ClientError::Codec(format!("action changes: {e}")))?,
                    None => Vec::new(),
                };
                let rev = v.get("rev").and_then(Value::as_u64).unwrap_or(self.rev + 1);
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
            _ => Err(ClientError::Codec(format!(
                "bad action status: {}",
                v.get("status").map_or("missing".into(), |s| s.to_string())
            ))),
        }
    }

    /// Applies committed `changes` and records `rev`. Ops are absolute
    /// set/delete at app-relative paths (`"count"`, `"labels/ann"`), the
    /// same semantics `room_core::apply_change` and the web client's
    /// `applyChange` implement.
    pub fn apply_changes(&mut self, changes: &[Change], rev: u64) {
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
        self.rev = rev;
    }

    /// Calls the UI guest's `frame` export with the current mirror and
    /// returns the [`Scene`]. `now` is server-assigned room time in ms —
    /// the caller owns the clock.
    pub fn frame(&mut self, now: u64) -> Result<Scene, ClientError> {
        let ui = self.ui.as_mut().ok_or(ClientError::NoUi)?;
        let req = FrameRequest {
            user: self.user.clone(),
            now,
            trees: self.trees.clone(),
        };
        let input = serde_json::to_vec(&req)
            .map_err(|e| ClientError::Codec(format!("encode frame: {e}")))?;
        let out = ui.call("frame", &input)?;
        serde_json::from_slice(&out).map_err(|e| ClientError::Codec(format!("decode scene: {e}")))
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

    #[test]
    fn frame_sends_user_now_and_trees() {
        let (mut client, last) = client_with_fake_ui();
        client.apply_changes(
            &[Change {
                path: "count".into(),
                op: ChangeOp::Set(serde_json::json!(3)),
            }],
            1,
        );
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
                Change {
                    path: "a".into(),
                    op: ChangeOp::Set(serde_json::json!(1)),
                },
                Change {
                    path: "b".into(),
                    op: ChangeOp::Set(serde_json::json!(2)),
                },
            ],
            1,
        );
        client.apply_changes(
            &[Change {
                path: "a".into(),
                op: ChangeOp::Delete,
            }],
            2,
        );
        assert_eq!(client.trees().len(), 1);
        assert_eq!(client.trees().get("b"), Some(&serde_json::json!(2)));
        assert_eq!(client.rev(), 2);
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
        client.apply_changes(
            &[Change {
                path: "count".into(),
                op: ChangeOp::Set(serde_json::json!(1)),
            }],
            1,
        );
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
}
