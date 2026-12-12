//! `android-demo`: prove the scene contract renders on Android through GPUI.
//!
//! Built as a `cdylib` via `cargo ndk`: `NativeActivity` loads
//! `libandroid_demo.so` and calls `android_main` through `android-activity`'s
//! glue. Renders the same `proto::Scene` counter app as `ios-demo` through
//! [`ui_gpui::SceneView`]; taps mutate local state and re-render.
//!
//! Uses the Android platform backend vendored from upstream draft PR
//! zed-industries/gpui#330 (see Cargo.toml and vendor/gpui_platform_android);
//! stable GPUI comes from the idnwit/gpui `stable-renderer-ext` fork.

#![cfg(target_os = "android")]

use gpui::{WindowOptions, prelude::*};
use proto::Scene;
use serde_json::json;
use std::cell::RefCell;
use std::rc::Rc;
use ui_gpui::{ActionHandler, SceneView};

/// The counter scene, same shape `counter-ui` emits from `frame`.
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

#[unsafe(no_mangle)]
pub fn android_main(app: gpui_platform_android::AndroidApp) {
    gpui_platform_android::run_android_app(app, || {
        // Build the Application on the Android platform directly:
        // `gpui_platform::application()` has no Android dispatch arm on
        // upstream stable (that wiring lives in the PR, not the fork).
        let platform = gpui_platform_android::current_platform(false);
        gpui::Application::with_platform(platform).run(|cx| {
            cx.open_window(WindowOptions::default(), |_window, cx| {
                let count = Rc::new(RefCell::new(0u64));
                cx.new(move |cx| {
                    let me = cx.entity();
                    let count = count.clone();
                    let handler: ActionHandler = Rc::new(move |action, app| {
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
                    });
                    SceneView::new(counter_scene(0), handler)
                })
            })
            .detach_and_log_err(cx);
            cx.activate(true);
        });
    });
}
