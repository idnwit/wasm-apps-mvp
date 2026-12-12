//! Scene → GPUI renderer.
//!
//! [`SceneView`] is a GPUI `Render` view that walks a [`proto::Scene`] node
//! tree and produces native elements: columns/rows become flex `div`s, text
//! becomes labels, buttons become clickable `div`s that report their
//! `action` payload through the [`ActionHandler`] callback, and inputs
//! render read-only (text entry is not implemented yet — tracked as MVP
//! gap; the scene contract already carries everything a real input needs).
//!
//! The view is deliberately dumb: it holds the latest scene and forwards
//! actions; the shell owns the wasm UI guest, the room connection and all
//! state.
//!
//! # Usage
//!
//! ```ignore
//! use ui_gpui::SceneView;
//! use std::rc::Rc;
//!
//! let view = cx.new(|_| SceneView::new(scene, Rc::new(|action, cx| {
//!     // post `action` to the room, then refresh the scene
//! })));
//! ```

use gpui::{
    AnyElement, App, Context, ElementId, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Window, div, rgb,
};
use proto::{Node, Scene};
use serde_json::Value;
use std::rc::Rc;

/// Called when the user activates a scene node (button click today; input
/// submit once text entry lands). Receives the node's `action` payload and
/// the GPUI app context for follow-up updates.
pub type ActionHandler = Rc<dyn Fn(&Value, &mut App)>;

/// A GPUI view rendering one [`Scene`].
pub struct SceneView {
    scene: Scene,
    on_action: ActionHandler,
}

impl SceneView {
    /// A view showing `scene`; `on_action` fires on user activation.
    pub fn new(scene: Scene, on_action: ActionHandler) -> Self {
        Self { scene, on_action }
    }

    /// Replaces the displayed scene; the caller triggers `cx.notify()`.
    pub fn set_scene(&mut self, scene: Scene) {
        self.scene = scene;
    }
}

impl Render for SceneView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let mut next_id = 0usize;
        node_element(&self.scene.root, &self.on_action, &mut next_id)
    }
}

fn node_element(node: &Node, handler: &ActionHandler, next_id: &mut usize) -> AnyElement {
    *next_id += 1;
    let id = ElementId::Name(SharedString::from(format!("n{}", *next_id)));
    match node {
        Node::Column { children } => div()
            .id(id)
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .children(children.iter().map(|c| node_element(c, handler, next_id)))
            .into_any_element(),
        Node::Row { children } => div()
            .id(id)
            .flex()
            .flex_row()
            .gap_2()
            .items_center()
            .children(children.iter().map(|c| node_element(c, handler, next_id)))
            .into_any_element(),
        Node::Text { text } => div()
            .id(id)
            .text_sm()
            .text_color(rgb(0xf0f0f0))
            .child(text.clone())
            .into_any_element(),
        Node::Button { label, action } => {
            let handler = handler.clone();
            let action = action.clone();
            div()
                .id(id)
                .px_3()
                .py_1()
                .rounded_md()
                .bg(rgb(0x3b82f6))
                .text_color(rgb(0xffffff))
                .cursor_pointer()
                .hover(|s| s.opacity(0.85))
                .on_click(move |_, _, cx| handler(&action, cx))
                .child(label.clone())
                .into_any_element()
        }
        Node::Input { label, value, .. } => div()
            .id(id)
            .text_sm()
            .text_color(rgb(0xf0f0f0))
            .child(format!("{label}: {value}"))
            .into_any_element(),
    }
}
