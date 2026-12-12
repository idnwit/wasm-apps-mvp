//! `ios-demo`: dynamic-load client proof on iOS.
//!
//! On open the app fetches the room's app catalog (`GET /apps`), downloads
//! the selected app's package (`manifest.json` + `ui/ui.wasm`, sha256
//! verified against the manifest), instantiates the UI guest on wasmi and
//! renders each `frame` scene through [`ui_gpui::SceneView`]. Button taps
//! send actions over the room WebSocket (HTTP POST when disconnected).
//! Incoming PT-0008 changes update the scope mirror on the GPUI thread;
//! revision gaps refetch HTTP state before reframing. PT-0009 presence
//! and action results appear in the request log. Local ws:// only.
//!
//! Config comes from env vars (unset on device → defaults): `APP_API`
//! room+package base (default `http://localhost:8099` — the iOS
//! simulator shares the host network, so the host's loopback works
//! directly), `APP_ROOM` (default `main`), `APP_USER` (default `ann`),
//! `APP_APP` (default `counter`).
//!
//! Unlike android-demo, the iOS backend ships in crates.io `gpui`, so no
//! `[patch]` section is needed — `gpui_platform::application()` dispatches
//! to the Apple backend on its own.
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

/// iOS-only implementation; everything below compiles only for
/// `target_os = "ios"`. The stub `main` at the bottom keeps host-target
/// `cargo check`/`fmt` meaningful without pulling in GPUI's platform
/// crates (whose build scripts need Xcode).
#[cfg(any(target_os = "ios", test))]
#[path = "../../realtime.rs"]
mod realtime;

#[cfg(target_os = "ios")]
mod imp {
    use super::realtime::Realtime;
    use app_client::{ActionOutcome, ScopeClient};
    use gpui::{
        Context, ElementId, Entity, Render, SharedString, Window, WindowOptions, div, prelude::*,
        rgb,
    };
    use host_wasmi::Wasmi;
    use proto::{Ctx, Manifest, Node, Role, RunRequest, Scene};
    use serde_json::Value;
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use ui_gpui::{ActionHandler, SceneView};

    /// Startup configuration from env vars with simulator-sane defaults.
    struct Config {
        /// Room + package base URL, e.g. `http://localhost:8099`.
        api: String,
        /// Room name.
        room: String,
        /// Viewer identity (`frame.user`, `ctx.id`).
        user: String,
        /// Initially selected app id.
        app: String,
    }

    fn config_from_env() -> Config {
        let get = |key: &str, default: &str| {
            std::env::var(key)
                .unwrap_or_else(|_| default.to_string())
                .trim_end_matches('/')
                .to_string()
        };
        Config {
            api: get("APP_API", "http://localhost:8099"),
            room: get("APP_ROOM", "main"),
            user: get("APP_USER", "ann"),
            app: get("APP_APP", "counter"),
        }
    }

    /// One `GET /apps` entry: app id plus its package base URL.
    #[derive(Debug, Clone)]
    struct CatalogApp {
        id: String,
        pkg: String,
    }

    /// The whole demo window: catalog chips + status on top, the wasm-driven
    /// scene in the middle, the request log at the bottom.
    struct DemoView {
        cfg: Config,
        /// Currently selected app id (starts as `cfg.app`, chips switch it).
        app: String,
        agent: ureq::Agent,
        /// Shared wasmi engine; each app gets a fresh guest instance.
        rt: Option<Wasmi>,
        /// Per-domain committed mirrors and UI guests ([`ScopeClient`]).
        scope: ScopeClient,
        realtime: Realtime,
        scene: Entity<SceneView>,
        apps: Vec<CatalogApp>,
        /// Request log lines, oldest first (render shows the tail).
        log: Vec<String>,
    }

    impl DemoView {
        fn new(cfg: Config, cx: &mut Context<Self>) -> Self {
            let scope = ScopeClient::new(cfg.room.clone(), cfg.user.clone());
            let realtime = Realtime::connect(&cfg.api, &cfg.room, "ios");
            let weak = cx.entity().downgrade();
            let handler: ActionHandler = Rc::new(move |action, app| {
                let _ = weak.update(app, |view, cx| view.on_scene_action(action, cx));
            });
            let scene = cx.new(|_| SceneView::new(text_scene("loading..."), handler));
            let mut view = Self {
                app: cfg.app.clone(),
                cfg,
                agent: ureq::Agent::new_with_config(
                    ureq::Agent::config_builder()
                        .timeout_global(Some(Duration::from_secs(15)))
                        .build(),
                ),
                rt: Wasmi::new().ok(),
                scope,
                realtime,
                scene,
                apps: Vec::new(),
                log: Vec::new(),
            };
            view.boot(cx);
            cx.spawn(async |weak, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(30))
                        .await;
                    if weak
                        .update(cx, |view, cx| {
                            let logs = view.realtime.drain(
                                &mut view.scope,
                                &view.agent,
                                &view.cfg.api,
                                &view.app,
                            );
                            if !logs.is_empty() {
                                for log in logs {
                                    view.push_log(log);
                                }
                                view.refresh_scene(cx);
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();
            view
        }

        /// Startup flow: catalog → select app → package → state → first
        /// frame. Every step lands in the request log; failures degrade to
        /// the fallback `{api}/{app}` package.
        fn boot(&mut self, cx: &mut Context<Self>) {
            self.push_log(format!(
                "boot api={} room={} user={}",
                self.cfg.api, self.cfg.room, self.cfg.user
            ));
            match self.fetch_catalog() {
                Ok(apps) => {
                    self.push_log(format!(
                        "GET /apps -> [{}]",
                        apps.iter()
                            .map(|a| a.id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                    self.apps = apps;
                }
                Err(e) => {
                    self.push_log(format!("GET /apps failed: {e} - fallback {}", self.cfg.app));
                    let pkg = self.pkg_for(&self.cfg.app);
                    self.apps = vec![CatalogApp {
                        id: self.cfg.app.clone(),
                        pkg,
                    }];
                }
            }
            let want = if self.apps.iter().any(|a| a.id == self.cfg.app) {
                self.cfg.app.clone()
            } else {
                self.apps
                    .first()
                    .map(|a| a.id.clone())
                    .unwrap_or_else(|| self.cfg.app.clone())
            };
            self.select_app(&want, cx);
        }

        /// `GET {api}/apps` → catalog; same `{apps:[{id,pkg}]}` shape the WS
        /// `hello` message carries.
        fn fetch_catalog(&self) -> Result<Vec<CatalogApp>, String> {
            let body = self
                .http_get(&format!("{}/apps", self.cfg.api))
                .map_err(|e| e.to_string())?;
            let v: Value = serde_json::from_slice(&body).map_err(|e| format!("json: {e}"))?;
            let apps = v
                .get("apps")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|a| {
                            Some(CatalogApp {
                                id: a.get("id")?.as_str()?.to_string(),
                                pkg: a
                                    .get("pkg")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(apps)
        }

        /// Package base URL for `id`: the catalog's `pkg` link when present,
        /// else `{api}/{id}` — same fallback as `web/ui-demo`'s `pkgFor`.
        fn pkg_for(&self, id: &str) -> String {
            if let Some(app) = self.apps.iter().find(|a| a.id == id) {
                let pkg = app.pkg.trim_end_matches('/');
                if !pkg.is_empty() {
                    return pkg.to_string();
                }
            }
            format!("{}/{}", self.cfg.api, id)
        }

        /// Switches the session to app `id`: per-domain mirror, package
        /// load (manifest → ui.wasm → sha256 → wasmi), room state, first
        /// frame.
        fn select_app(&mut self, id: &str, cx: &mut Context<Self>) {
            self.app = id.to_string();
            self.scope.ensure_app(id);
            let pkg = self.pkg_for(id);
            if let Err(e) = self.load_pkg(&pkg) {
                self.push_log(format!("load {id} failed: {e}"));
                self.set_scene(text_scene(&format!("load failed: {e}")), cx);
                cx.notify();
                return;
            }
            self.push_log(format!("pkg {id} ready"));
            let state_url = format!("{}/rooms/{}/apps/{}/state", self.cfg.api, self.cfg.room, id);
            match self.http_get(&state_url) {
                Ok(body) => match self.scope.ensure_app(&self.app).apply_state_response(&body) {
                    Ok(()) => self.push_log(format!(
                        "GET state -> rev={}",
                        self.scope.app(&self.app).map_or(0, |app| app.rev())
                    )),
                    Err(e) => self.push_log(format!("state decode: {e}")),
                },
                // 404 = app never dispatched: same empty-trees fallback the
                // shell and ui-demo use.
                Err(ureq::Error::StatusCode(404)) => {
                    self.scope
                        .ensure_app(&self.app)
                        .set_state(BTreeMap::new(), 0);
                    self.push_log("GET state -> 404, empty trees".to_string());
                }
                Err(e) => self.push_log(format!("GET state failed: {e}")),
            }
            self.refresh_scene(cx);
            cx.notify();
        }

        /// Fetches `pkg`'s manifest + `ui/ui.wasm`, verifies the sha256 the
        /// manifest declares and instantiates the guest on wasmi.
        fn load_pkg(&mut self, pkg: &str) -> Result<(), String> {
            let pkg = pkg.trim_end_matches('/');
            self.push_log(format!("GET {pkg}/manifest.json"));
            let manifest_bytes = self
                .http_get(&format!("{pkg}/manifest.json"))
                .map_err(|e| e.to_string())?;
            let manifest: Manifest =
                serde_json::from_slice(&manifest_bytes).map_err(|e| format!("manifest: {e}"))?;
            self.push_log(format!("GET {pkg}/ui/ui.wasm"));
            let wasm = self
                .http_get(&format!("{pkg}/ui/ui.wasm"))
                .map_err(|e| e.to_string())?;
            let expected = manifest
                .files
                .get("ui/ui.wasm")
                .ok_or_else(|| "manifest lacks ui/ui.wasm".to_string())?;
            let actual = sha256_hex(&wasm);
            let ok = actual == *expected;
            self.push_log(format!(
                "ui.wasm {} KiB sha256 {}{}",
                wasm.len() / 1024,
                if ok { "ok " } else { "MISMATCH " },
                actual
            ));
            if !ok {
                return Err(format!("sha256 mismatch: want {expected} got {actual}"));
            }
            self.push_log(format!("wasmi instantiate {} bytes", wasm.len()));
            let rt = self
                .rt
                .as_mut()
                .ok_or_else(|| "wasm runtime unavailable".to_string())?;
            self.scope
                .ensure_app(&self.app)
                .load_ui(rt, &wasm)
                .map_err(|e| e.to_string())?;
            Ok(())
        }

        /// Scene button tap: prefer WS; otherwise POST, fold and re-frame.
        fn on_scene_action(&mut self, action: &Value, cx: &mut Context<Self>) {
            self.push_log(format!(
                "action {}",
                serde_json::to_string(action).unwrap_or_default()
            ));
            match self.post_action(action) {
                Ok(Some(ActionOutcome::Applied { rev })) => {
                    self.push_log(format!("POST action -> rev={rev}"));
                }
                Ok(Some(ActionOutcome::Rejected { error })) => {
                    self.push_log(format!("POST action rejected: {error}"));
                }
                Ok(None) => self.push_log("WS action sent"),
                Err(e) => self.push_log(format!("POST action failed: {e}")),
            }
            self.refresh_scene(cx);
            cx.notify();
        }

        /// Sends a [`RunRequest`] via WS, or HTTP when the socket is down.
        /// `None` means queued over WS; HTTP responses fold into the mirror.
        fn post_action(&mut self, action: &Value) -> Result<Option<ActionOutcome>, String> {
            let url = format!(
                "{}/rooms/{}/apps/{}/action",
                self.cfg.api, self.cfg.room, self.app
            );
            let req = RunRequest {
                ctx: Ctx {
                    actor: "user".into(),
                    id: self.cfg.user.clone(),
                    role: Role::User,
                    now: now_ms(),
                },
                action: action.clone(),
            };
            if self
                .realtime
                .send(serde_json::json!({"type":"action", "app":self.app, "req":req}).to_string())
            {
                return Ok(None);
            }
            let mut resp = self
                .agent
                .post(&url)
                .send_json(&req)
                .map_err(|e| format!("POST {url}: {e}"))?;
            let body = resp
                .body_mut()
                .read_to_vec()
                .map_err(|e| format!("read body: {e}"))?;
            self.scope
                .ensure_app(&self.app)
                .apply_action_response(&body)
                .map(Some)
                .map_err(|e| e.to_string())
        }

        /// Re-frames the current app and swaps the scene in.
        fn refresh_scene(&mut self, cx: &mut Context<Self>) {
            match self.scope.ensure_app(&self.app).frame(now_ms()) {
                Ok(scene) => self.set_scene(scene, cx),
                Err(e) => self.push_log(format!("frame: {e}")),
            }
        }

        fn set_scene(&mut self, scene: Scene, cx: &mut Context<Self>) {
            self.scene.update(cx, |view, cx| {
                view.set_scene(scene);
                cx.notify();
            });
        }

        fn http_get(&self, url: &str) -> Result<Vec<u8>, ureq::Error> {
            let mut resp = self.agent.get(url).call()?;
            resp.body_mut().read_to_vec()
        }

        /// Appends a request-log line, capped so memory stays bounded.
        fn push_log(&mut self, line: impl Into<String>) {
            self.log.push(line.into());
            const MAX: usize = 200;
            if self.log.len() > MAX {
                let excess = self.log.len() - MAX;
                self.log.drain(..excess);
            }
        }
    }

    impl Render for DemoView {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let weak = cx.entity().downgrade();

            // App selector chips; the active one is highlighted.
            let mut chips = div().flex().flex_row().gap_2().items_center().flex_wrap();
            for app in &self.apps {
                let id = app.id.clone();
                let select_id = id.clone();
                let active = id == self.app;
                let chip_weak = weak.clone();
                chips = chips.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!("app-{id}"))))
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if active { rgb(0x1f6f43) } else { rgb(0x21262d) })
                        .text_color(if active { rgb(0x7ee787) } else { rgb(0xe6edf3) })
                        .hover(|s| s.opacity(0.85))
                        .on_click(move |_, _, cx| {
                            let _ =
                                chip_weak.update(cx, |view, cx| view.select_app(&select_id, cx));
                        })
                        .child(id),
                );
            }
            let header = div()
                .flex()
                .flex_col()
                .gap_1()
                .px_3()
                .py_2()
                .bg(rgb(0x161b22))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .items_center()
                        .flex_wrap()
                        .child(chips)
                        .child(div().text_xs().text_color(rgb(0x8b949e)).child(format!(
                            "{} · rev {} · room {} · {}",
                            self.app,
                            self.scope.app(&self.app).map_or(0, |app| app.rev()),
                            self.cfg.room,
                            self.cfg.api
                        ))),
                );

            // Request log: the tail of the history, small and dim.
            let log_start = self.log.len().saturating_sub(10);
            let log_lines = self.log[log_start..]
                .iter()
                .map(|line| {
                    div()
                        .text_xs()
                        .text_color(rgb(0x8b949e))
                        .child(line.clone())
                })
                .collect::<Vec<_>>();

            div()
                .flex()
                .flex_col()
                .size_full()
                .bg(rgb(0x0d1117))
                .text_color(rgb(0xe6edf3))
                .child(header)
                .child(div().flex_1().min_h_0().p_3().child(self.scene.clone()))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .px_3()
                        .py_2()
                        .bg(rgb(0x161b22))
                        .border_t_1()
                        .border_color(rgb(0x30363d))
                        .children(log_lines),
                )
        }
    }

    /// A one-line text scene for boot/error states.
    fn text_scene(text: &str) -> Scene {
        Scene {
            root: Node::Text {
                text: text.to_string(),
            },
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::Digest;
        sha2::Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// Application entry: open the demo window on the iOS platform.
    /// `gpui_platform::application()` already dispatches to the Apple/iOS
    /// backend on crates.io gpui — no platform plumbing needed here.
    pub fn run() {
        gpui_platform::application().run(|cx| {
            cx.open_window(WindowOptions::default(), |_window, cx| {
                cx.new(|cx| DemoView::new(config_from_env(), cx))
            })
            .detach_and_log_err(cx);
            cx.activate(true);
        });
    }
}

#[cfg(target_os = "ios")]
fn main() {
    imp::run();
}

#[cfg(not(target_os = "ios"))]
fn main() {
    eprintln!("ios-demo only runs on iOS targets; build with --target aarch64-apple-ios-sim");
}
