//! `ios-demo`: prove the scene contract renders on iOS through GPUI.
//!
//! Renders the same `proto::Scene` shape `counter-ui` produces — a counter
//! with +/- buttons — through [`ui_gpui::SceneView`]. Tapping a button
//! mutates local state and re-renders, exercising the full scene → GPUI
//! element → touch → action → scene loop without any network or wasm host.
//!
//! Build for the simulator on macOS:
//!
//! ```sh
//! rustup target add aarch64-apple-ios-sim
//! cd mobile/ios-demo   # standalone workspace, like mobile/android-demo
//! cargo build --target aarch64-apple-ios-sim
//! ```
//!
//! then package the binary as `IOSDemo.app` with the `Info.plist` next to
//! `Cargo.toml` (see `scripts/package-ios-app.sh`).

#[cfg(target_os = "ios")]
use gpui::{WindowOptions, prelude::*};
#[cfg(target_os = "ios")]
use proto::Scene;
#[cfg(target_os = "ios")]
use serde_json::json;
#[cfg(target_os = "ios")]
use std::cell::RefCell;
#[cfg(target_os = "ios")]
use std::rc::Rc;
#[cfg(target_os = "ios")]
use ui_gpui::{ActionHandler, SceneView};

/// The counter scene, same shape `counter-ui` emits from `frame`.
#[cfg(target_os = "ios")]
fn counter_scene(count: u64) -> Scene {
    serde_json::from_value(json!({
        "root": {
            "kind": "column",
            "children": [
                { "kind": "text", "text": format!("Count: {count}") },
                {
                    "kind": "row",
                    "children": [
                        { "kind": "button", "label": "-", "action": { "op": "decrement" } },
                        { "kind": "button", "label": "+", "action": { "op": "increment" } }
                    ]
                },
                {
                    "kind": "input",
                    "label": "Your label",
                    "value": "",
                    "action": { "op": "label", "text": "" }
                }
            ]
        }
    }))
    .expect("counter scene is valid")
}

/// The scene action handler: `+`/`-` mutate `count`, then the view swaps
/// in the fresh scene.
#[cfg(target_os = "ios")]
fn counter_handler(me: gpui::Entity<SceneView>, count: Rc<RefCell<u64>>) -> ActionHandler {
    Rc::new(move |action, app| {
        let mut count = count.borrow_mut();
        match action.get("op").and_then(|op| op.as_str()) {
            Some("increment") => *count += 1,
            Some("decrement") => *count = count.saturating_sub(1),
            _ => {}
        }
        let scene = counter_scene(*count);
        me.update(app, |view: &mut SceneView, cx| {
            view.set_scene(scene);
            cx.notify();
        });
    })
}

#[cfg(target_os = "ios")]
fn main() {
    gpui_platform::application().run(|cx| {
        cx.open_window(WindowOptions::default(), |_window, cx| {
            let count = Rc::new(RefCell::new(0u64));
            cx.new(move |cx| {
                let me = cx.entity();
                SceneView::new(counter_scene(0), counter_handler(me, count))
            })
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}

#[cfg(not(target_os = "ios"))]
fn main() {
    eprintln!("ios-demo only runs on iOS targets; build with --target aarch64-apple-ios-sim");
}
