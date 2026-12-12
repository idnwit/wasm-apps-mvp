//! Counter app, UI half: a wasm guest speaking `wasm-app-ui/1`.
//!
//! Stateless: every `frame` call maps the committed tree map to a [`Scene`]
//! — a count readout, increment/decrement buttons and a label input. The
//! same module runs under wasmtime in the desktop shell, under a JS
//! `WebAssembly` bridge in the browser, and under wasmi in tests.

use app_abi::ui_exports;
use proto::{Describe, FrameRequest, Node, Scene, UI_ABI};
use serde_json::{Value, json};

fn handle_describe(_input: &[u8]) -> Vec<u8> {
    serde_json::to_vec(&Describe {
        id: "counter".into(),
        abi: UI_ABI.into(),
        actions: ["increment", "decrement", "label"]
            .map(String::from)
            .to_vec(),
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
    let count = req.trees.get("count").and_then(Value::as_i64).unwrap_or(0);
    let label = req
        .trees
        .get(&format!("labels/{}", req.user))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Scene {
        root: Node::Column {
            children: vec![
                Node::Text {
                    text: format!("Count: {count}"),
                },
                Node::Row {
                    children: vec![
                        Node::Button {
                            label: "-".into(),
                            action: json!({"op": "decrement"}),
                        },
                        Node::Button {
                            label: "+".into(),
                            action: json!({"op": "increment"}),
                        },
                    ],
                },
                Node::Input {
                    label: "Your label".into(),
                    value: label,
                    action: json!({"op": "label", "text": ""}),
                },
            ],
        },
    }
}

ui_exports!(handle_describe, handle_frame);

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn frame_shows_count_and_label() {
        let mut trees = BTreeMap::new();
        trees.insert("count".to_string(), json!(7));
        trees.insert("labels/ann".to_string(), json!("hey"));
        let out = handle_frame(
            &serde_json::to_vec(&FrameRequest {
                user: "ann".into(),
                now: 1,
                trees,
            })
            .unwrap(),
        );
        let scene: Scene = serde_json::from_slice(&out).unwrap();
        let Node::Column { children } = scene.root else {
            panic!("expected column");
        };
        assert!(matches!(&children[0], Node::Text { text } if text == "Count: 7"));
    }

    #[test]
    fn empty_state_renders_zero() {
        let out = handle_frame(
            &serde_json::to_vec(&FrameRequest {
                user: "ann".into(),
                now: 1,
                trees: BTreeMap::new(),
            })
            .unwrap(),
        );
        let scene: Scene = serde_json::from_slice(&out).unwrap();
        assert!(serde_json::to_string(&scene).unwrap().contains("Count: 0"));
    }
}
