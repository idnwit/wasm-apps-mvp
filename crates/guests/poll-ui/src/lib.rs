//! Poll app, UI half: a wasm guest speaking `wasm-app-ui/1`.
//!
//! Stateless: every `frame` call maps the committed tree map to a [`Scene`]
//! — a title, one row per fixed option (label, count, vote button), then a
//! total and a reset button. Option order and labels mirror
//! `poll-server`'s `OPTIONS`; committed counts live at `votes/<index>`.
//! The same module runs under wasmtime in the desktop shell, under a JS
//! `WebAssembly` bridge in the browser, and under wasmi in tests.

use app_abi::ui_exports;
use proto::{Describe, FrameRequest, Node, Scene, UI_ABI};
use serde_json::{Value, json};

/// Fixed poll options, in display order — must match `poll-server`.
const OPTIONS: [&str; 3] = ["yes", "no", "maybe"];

fn handle_describe(_input: &[u8]) -> Vec<u8> {
    serde_json::to_vec(&Describe {
        id: "poll".into(),
        abi: UI_ABI.into(),
        actions: ["vote", "reset"].map(String::from).to_vec(),
        version: 1,
    })
    .unwrap_or_default()
}

fn handle_frame(input: &[u8]) -> Vec<u8> {
    let scene = match serde_json::from_slice::<FrameRequest>(input) {
        Ok(req) => build(&req),
        Err(_) => Scene {
            root: Node::Text {
                text: "bad frame request".into(),
            },
        },
    };
    serde_json::to_vec(&scene).unwrap_or_default()
}

fn build(req: &FrameRequest) -> Scene {
    let votes: Vec<i64> = OPTIONS
        .iter()
        .enumerate()
        .map(|(i, _)| {
            req.trees
                .get(&format!("votes/{i}"))
                .and_then(Value::as_i64)
                .unwrap_or(0)
        })
        .collect();
    let total: i64 = votes.iter().sum();

    let mut children = vec![Node::Text {
        text: "Poll".into(),
    }];
    for (i, label) in OPTIONS.iter().enumerate() {
        children.push(Node::Row {
            children: vec![
                Node::Text {
                    text: format!("{label}: {}", votes[i]),
                },
                Node::Button {
                    label: format!("vote {label}"),
                    action: json!({"op": "vote", "option": i}),
                },
            ],
        });
    }
    children.push(Node::Row {
        children: vec![
            Node::Text {
                text: format!("Total: {total}"),
            },
            Node::Button {
                label: "reset".into(),
                action: json!({"op": "reset"}),
            },
        ],
    });
    Scene {
        root: Node::Column { children },
    }
}

ui_exports!(handle_describe, handle_frame);

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn frame(trees: BTreeMap<String, Value>) -> Scene {
        let out = handle_frame(
            &serde_json::to_vec(&FrameRequest {
                user: "ann".into(),
                now: 1,
                trees,
            })
            .unwrap(),
        );
        serde_json::from_slice(&out).unwrap()
    }

    #[test]
    fn frame_shows_options_counts_and_total() {
        let mut trees = BTreeMap::new();
        trees.insert("votes/0".to_string(), json!(2));
        trees.insert("votes/2".to_string(), json!(1));
        let scene = frame(trees);
        let text = serde_json::to_string(&scene).unwrap();
        assert!(text.contains("yes: 2"), "{text}");
        assert!(text.contains("no: 0"), "{text}");
        assert!(text.contains("maybe: 1"), "{text}");
        assert!(text.contains("Total: 3"), "{text}");
        // Vote buttons carry the option index the server expects.
        assert!(text.contains("\"option\":0"), "{text}");
        assert!(text.contains("\"op\":\"reset\""), "{text}");
    }

    #[test]
    fn empty_state_renders_zeroes() {
        let scene = frame(BTreeMap::new());
        let text = serde_json::to_string(&scene).unwrap();
        assert!(text.contains("yes: 0"), "{text}");
        assert!(text.contains("Total: 0"), "{text}");
    }

    #[test]
    fn describe_reports_poll_ui() {
        let desc: Describe = serde_json::from_slice(&handle_describe(&[])).expect("describe json");
        assert_eq!(desc.id, "poll");
        assert_eq!(desc.abi, UI_ABI);
        assert_eq!(desc.actions, vec!["vote".to_string(), "reset".to_string()]);
    }
}
