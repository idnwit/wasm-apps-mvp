//! Poll app, server half: a wasm guest speaking `wasm-app-server/1`.
//!
//! Draft state is `{votes}` — one counter per fixed option. `run` validates
//! the action against the caller's role, mutates the draft and emits
//! absolute [`Change`]s for the host's committed tree map.
//! `snapshot`/`restore` let a host survive guest restarts (e.g. Durable
//! Object hibernation) without replaying actions.
//!
//! Fixed options: [`OPTIONS`]. `Describe` has no options field, so the UI
//! guest declares the same constant itself — the pair stays in sync by
//! convention, like the action names.
//!
//! Actions (`{"op": ...}`):
//! - `{"op":"vote","option":N}` — add one vote to option `N`.
//! - `{"op":"reset"}` — clear every option's count.
//!
//! Viewers are read-only: every action is a mutation, so all are denied.

use app_abi::server_exports;
use proto::{Change, ChangeOp, Describe, Role, RunOutput, RunRequest, SERVER_ABI};
use serde::Deserialize;
use serde_json::Value;
use std::cell::RefCell;

/// Fixed poll options, in display order. Committed tree paths are
/// `votes/<index>`; `poll-ui` renders one row per entry.
pub const OPTIONS: [&str; 3] = ["yes", "no", "maybe"];

/// Draft state owned by this guest instance.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct State {
    votes: Vec<i64>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            votes: vec![0; OPTIONS.len()],
        }
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Action {
    Vote { option: usize },
    Reset,
}

fn handle_describe(_input: &[u8]) -> Vec<u8> {
    serde_json::to_vec(&Describe {
        id: "poll".into(),
        abi: SERVER_ABI.into(),
        actions: ["vote", "reset"].map(String::from).to_vec(),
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
        match action {
            Action::Vote { option } if option < OPTIONS.len() => {
                st.votes[option] += 1;
                RunOutput::Ok {
                    changes: vec![set(&format!("votes/{option}"), st.votes[option])],
                }
            }
            Action::Vote { .. } => RunOutput::Err {
                error: "bad_option".into(),
            },
            Action::Reset => {
                let mut changes = Vec::with_capacity(OPTIONS.len());
                for (i, votes) in st.votes.iter_mut().enumerate() {
                    *votes = 0;
                    changes.push(Change {
                        path: format!("votes/{i}"),
                        op: ChangeOp::Delete,
                    });
                }
                RunOutput::Ok { changes }
            }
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
    if let Ok(mut st) = serde_json::from_slice::<State>(input) {
        // Snapshots come from this guest only, but keep the draft sized to
        // OPTIONS so a hand-edited blob cannot panic on the next vote.
        st.votes.resize(OPTIONS.len(), 0);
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

    fn ok_changes(out: &[u8]) -> Vec<Change> {
        let RunOutput::Ok { changes } = serde_json::from_slice(out).unwrap() else {
            panic!("expected ok");
        };
        changes
    }

    #[test]
    fn describe_reports_poll() {
        let desc: Describe = serde_json::from_slice(&handle_describe(&[])).expect("describe json");
        assert_eq!(desc.id, "poll");
        assert_eq!(desc.abi, SERVER_ABI);
        assert_eq!(desc.actions, vec!["vote".to_string(), "reset".to_string()]);
    }

    #[test]
    fn vote_increments_option_count() {
        let out = handle_run(&req(Role::User, json!({"op": "vote", "option": 1})));
        let changes = ok_changes(&out);
        assert_eq!(changes[0].path, "votes/1");
        assert_eq!(changes[0].op, ChangeOp::Set(json!(1)));
    }

    #[test]
    fn vote_out_of_range_is_rejected() {
        let out = handle_run(&req(Role::User, json!({"op": "vote", "option": 99})));
        let RunOutput::Err { error } = serde_json::from_slice(&out).unwrap() else {
            panic!("expected err");
        };
        assert_eq!(error, "bad_option");
    }

    #[test]
    fn viewer_is_denied() {
        let out = handle_run(&req(Role::Viewer, json!({"op": "vote", "option": 0})));
        assert!(matches!(
            serde_json::from_slice::<RunOutput>(&out).unwrap(),
            RunOutput::Err { .. }
        ));
        let out = handle_run(&req(Role::Viewer, json!({"op": "reset"})));
        assert!(matches!(
            serde_json::from_slice::<RunOutput>(&out).unwrap(),
            RunOutput::Err { .. }
        ));
    }

    #[test]
    fn reset_deletes_every_vote_path() {
        handle_run(&req(Role::User, json!({"op": "vote", "option": 0})));
        handle_run(&req(Role::User, json!({"op": "vote", "option": 2})));
        let out = handle_run(&req(Role::User, json!({"op": "reset"})));
        let changes = ok_changes(&out);
        assert_eq!(changes.len(), OPTIONS.len());
        for (i, change) in changes.iter().enumerate() {
            assert_eq!(change.path, format!("votes/{i}"));
            assert_eq!(change.op, ChangeOp::Delete);
        }
        // After reset the next vote starts from zero again.
        let out = handle_run(&req(Role::User, json!({"op": "vote", "option": 0})));
        assert_eq!(ok_changes(&out)[0].op, ChangeOp::Set(json!(1)));
    }

    #[test]
    fn snapshot_restore_roundtrip() {
        handle_run(&req(Role::User, json!({"op": "vote", "option": 0})));
        handle_run(&req(Role::User, json!({"op": "vote", "option": 0})));
        handle_run(&req(Role::User, json!({"op": "vote", "option": 2})));
        let snap = handle_snapshot(&[]);
        STATE.with(|s| *s.borrow_mut() = State::default());
        handle_restore(&snap);
        let out = handle_run(&req(Role::User, json!({"op": "vote", "option": 0})));
        assert_eq!(ok_changes(&out)[0].op, ChangeOp::Set(json!(3)));
    }
}
