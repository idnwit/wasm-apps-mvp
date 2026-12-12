//! Counter app, server half: a wasm guest speaking `wasm-app-server/1`.
//!
//! Draft state is `{count, labels}`; `run` validates the action against the
//! caller's role, mutates the draft and emits absolute [`Change`]s for the
//! host's committed tree map. `snapshot`/`restore` let a host survive guest
//! restarts (e.g. Durable Object hibernation) without replaying actions.
//!
//! Actions (`{"op": ...}`):
//! - `{"op":"increment"}` / `{"op":"decrement"}` — mutate `count`.
//! - `{"op":"label","text":"..."}` — store the caller's label at
//!   `labels/<ctx.id>`.
//!
//! Viewers are read-only: every action is a mutation, so all are denied.

use app_abi::server_exports;
use proto::{Change, ChangeOp, Describe, Role, RunOutput, RunRequest, SERVER_ABI};
use serde::Deserialize;
use serde_json::Value;
use std::cell::RefCell;
use std::collections::BTreeMap;

/// Draft state owned by this guest instance.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct State {
    count: i64,
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Action {
    Increment,
    Decrement,
    Label { text: String },
}

fn handle_describe(_input: &[u8]) -> Vec<u8> {
    serde_json::to_vec(&Describe {
        id: "counter".into(),
        abi: SERVER_ABI.into(),
        actions: ["increment", "decrement", "label"]
            .map(String::from)
            .to_vec(),
        version: 1,
    })
    .unwrap_or_default()
}

fn handle_run(input: &[u8]) -> Vec<u8> {
    let output = match serde_json::from_slice::<RunRequest>(input) {
        Ok(req) => handle(&req),
        Err(e) => RunOutput::Err {
            error: format!("bad_request: {e}"),
        },
    };
    serde_json::to_vec(&output).unwrap_or_default()
}

fn handle(req: &RunRequest) -> RunOutput {
    if req.ctx.role == Role::Viewer {
        return RunOutput::Err {
            error: "role_not_allowed".into(),
        };
    }
    let action: Action = match serde_json::from_value(req.action.clone()) {
        Ok(a) => a,
        Err(_) => {
            return RunOutput::Err {
                error: "bad_action".into(),
            };
        }
    };
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let change = match action {
            Action::Increment => {
                st.count += 1;
                set("count", st.count)
            }
            Action::Decrement => {
                st.count -= 1;
                set("count", st.count)
            }
            Action::Label { text } => {
                st.labels.insert(req.ctx.id.clone(), text.clone());
                set(&format!("labels/{}", req.ctx.id), text)
            }
        };
        RunOutput::Ok {
            changes: vec![change],
        }
    })
}

fn set(path: &str, value: impl serde::Serialize) -> Change {
    Change {
        path: path.into(),
        op: ChangeOp::Set(serde_json::to_value(value).unwrap_or(Value::Null)),
    }
}

fn handle_snapshot(_input: &[u8]) -> Vec<u8> {
    STATE.with(|s| serde_json::to_vec(&*s.borrow()).unwrap_or_default())
}

fn handle_restore(input: &[u8]) -> Vec<u8> {
    if let Ok(st) = serde_json::from_slice::<State>(input) {
        STATE.with(|s| *s.borrow_mut() = st);
    }
    Vec::new()
}

server_exports!(handle_describe, handle_run, handle_snapshot, handle_restore);

#[cfg(test)]
mod tests {
    use super::*;
    use proto::Ctx;
    use serde_json::json;

    fn req(role: Role, action: Value) -> Vec<u8> {
        serde_json::to_vec(&RunRequest {
            ctx: Ctx {
                actor: "user".into(),
                id: "ann".into(),
                role,
                now: 1,
            },
            action,
        })
        .unwrap()
    }

    #[test]
    fn increment_sets_count() {
        let out = handle_run(&req(Role::User, json!({"op": "increment"})));
        let RunOutput::Ok { changes } = serde_json::from_slice(&out).unwrap() else {
            panic!("expected ok");
        };
        assert_eq!(changes[0].path, "count");
        assert_eq!(changes[0].op, ChangeOp::Set(json!(1)));
    }

    #[test]
    fn viewer_is_denied() {
        let out = handle_run(&req(Role::Viewer, json!({"op": "increment"})));
        assert!(matches!(
            serde_json::from_slice::<RunOutput>(&out).unwrap(),
            RunOutput::Err { .. }
        ));
    }

    #[test]
    fn label_uses_ctx_id() {
        let out = handle_run(&req(Role::User, json!({"op": "label", "text": "hi"})));
        let RunOutput::Ok { changes } = serde_json::from_slice(&out).unwrap() else {
            panic!("expected ok");
        };
        assert_eq!(changes[0].path, "labels/ann");
    }

    #[test]
    fn snapshot_restore_roundtrip() {
        handle_run(&req(Role::User, json!({"op": "increment"})));
        handle_run(&req(Role::User, json!({"op": "increment"})));
        let snap = handle_snapshot(&[]);
        STATE.with(|s| *s.borrow_mut() = State::default());
        handle_restore(&snap);
        let out = handle_run(&req(Role::User, json!({"op": "increment"})));
        let RunOutput::Ok { changes } = serde_json::from_slice(&out).unwrap() else {
            panic!("expected ok");
        };
        assert_eq!(changes[0].op, ChangeOp::Set(json!(3)));
    }
}
