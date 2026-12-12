//! Cloudflare Worker + Durable Object room runtime.
//!
//! One Durable Object per room name holds the [`Room`] committed state and
//! live guest instances. Guests are plain-MVP wasm loaded **by URL** from a
//! package base (`PACKAGE_BASE` var, e.g. an R2 bucket or static host):
//! `manifest.json` is fetched, every wasm file's sha256 is verified, then
//! the module runs on the [`host_wasmi`] interpreter — workerd forbids
//! runtime wasm compilation, and wasmi interprets the same binaries the
//! desktop shell runs on wasmtime.
//!
//! # HTTP API (forwarded through `/rooms/{room}/...` to the DO)
//!
//! - `GET  /health`
//! - `GET  /rooms/{room}/state`                    → managed room domain `{rev, trees}` (PT-0008)
//! - `POST /rooms/{room}/apps`   body `{"app","pkg"?}` → install into the
//!   managed domain; package fetched + sha256-verified eagerly, `{rev, changes}` back
//! - `DELETE /rooms/{room}/apps/{app}`             → uninstall: drops the
//!   registry record, guest instances and the app domain (state loss — PT-0008 MVP)
//! - `GET  /rooms/{room}/apps/{app}/state`  → `{rev, trees}`
//! - `POST /rooms/{room}/apps/{app}/action` body [`RunRequest`] → `RunOutput` + `rev`
//! - `GET  /rooms/{room}/apps/{app}/frame?user=&now=` → [`proto::Scene`] JSON
//!
//! Guests load lazily on first use and are cached for the DO's lifetime;
//! committed state persists in DO storage and is restored into fresh guest
//! instances after hibernation. There is no WebSocket channel — HTTP
//! commits have no fan-out here (PT-0008 deltas are web-demo only for now).

use app_host::{Limits, WasmInstance, WasmRuntime};
use proto::{Manifest, RunRequest};
use room_core::{ROOM_DOMAIN, Room, RoomError};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use worker::*;

const STATE_KEY: &str = "room";
/// Fallback package base when `PACKAGE_BASE` is unset: the PT-0007
/// static registry's `apps/` prefix on GitHub Pages, so
/// `{base}/{app}/manifest.json` resolves `apps/<id>/manifest.json` and
/// install's default `pkg` is the index entry's `pkg_base`. Local dev
/// still sets `PACKAGE_BASE` (wrangler.toml / `demo.sh`) to the
/// `web-demo --static-only` host.
const DEFAULT_PACKAGE_BASE: &str = "https://idnwit.github.io/wasm-apps-mvp/apps";

/// Landing page at `/`: worker status, room picker, registry catalog,
/// API cheat sheet. Served same-origin so relative links just work.
const LANDING_HTML: &str = include_str!("../assets/landing.html");
/// Interactive demo client at `/demo`: the same `web/ui-demo/index.html`
/// served by web-demo locally — single source, baked in at build time.
const DEMO_HTML: &str = include_str!("../../../../web/ui-demo/index.html");

/// Demo-permissive CORS for local development: the ui-demo page runs on a
/// different origin (e.g. a python http.server) and must reach the room
/// API. `*` origin, GET/POST/OPTIONS and `content-type` cover the whole
/// surface. Never ship this posture to production.
fn demo_cors() -> Cors {
    Cors::new()
        .with_origins(["*"])
        .with_methods([Method::Get, Method::Post, Method::Delete, Method::Options])
        .with_allowed_headers(["content-type"])
}

#[event(fetch)]
async fn main(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    let cors = demo_cors();
    // Browser preflight: answer before routing; the DO never sees OPTIONS.
    if req.method() == Method::Options {
        return Response::empty()?.with_status(204).with_cors(&cors);
    }
    // `with_cors` (not `headers_mut`) because DO-forwarded responses carry
    // immutable headers; it rebuilds them on a fresh mutable Headers.
    route(req, env).await?.with_cors(&cors)
}

async fn route(req: Request, env: Env) -> Result<Response> {
    let url = req.url()?;
    let segs: Vec<&str> = url.path().trim_start_matches('/').split('/').collect();
    if segs.first() == Some(&"health") {
        return Response::ok("ok");
    }
    // Static pages, no DO hop: `/` landing, `/demo` the ui-demo client.
    // Same-origin serving lets the demo default its api base to
    // location.origin and hit this worker's /rooms/{room}/... routes.
    if matches!(req.method(), Method::Get | Method::Head) {
        let html = match url.path() {
            "/" => Some(LANDING_HTML),
            "/demo" | "/demo/" => Some(DEMO_HTML),
            _ => None,
        };
        if let Some(html) = html {
            // HEAD gets the headers, not the body.
            let body = if req.method() == Method::Head { "" } else { html };
            return html_response(body);
        }
    }
    // /rooms/{room}/... → forward to the DO with the prefix stripped.
    // Covers /apps/{app}/..., /apps (install) and /state (managed room
    // domain, PT-0008); anything deeper under those prefixes 404s in the DO.
    if segs.len() >= 3 && segs[0] == "rooms" && (segs[2] == "apps" || segs[2] == "state") {
        let ns = env.durable_object("ROOM")?;
        let stub = ns.id_from_name(segs[1])?.get_stub()?;
        return forward(stub, req, segs[1]).await;
    }
    Response::error("not found", 404)
}

/// `text/html; charset=utf-8` response for the static pages above.
fn html_response(html: &str) -> Result<Response> {
    let headers = Headers::new();
    headers.set("content-type", "text/html; charset=utf-8")?;
    Ok(Response::from_bytes(html.as_bytes().to_vec())?.with_headers(headers))
}

/// Rebuilds `req` with the `/rooms/{room}` prefix stripped and posts it to
/// the room's Durable Object stub.
async fn forward(stub: Stub, mut req: Request, room: &str) -> Result<Response> {
    let mut url = req.url()?;
    let prefix = format!("/rooms/{room}");
    let stripped = url
        .path()
        .strip_prefix(&prefix)
        .unwrap_or_else(|| url.path())
        .to_string();
    url.set_path(&stripped);
    let method = req.method().clone();
    let headers = req.headers().clone();
    let body = match method {
        Method::Get | Method::Head | Method::Options => None,
        _ => Some(req.bytes().await?),
    };
    let mut init = RequestInit::new();
    init.with_method(method).with_headers(headers);
    if let Some(bytes) = body {
        init.body = Some(js_sys::Uint8Array::from(bytes.as_slice()).into());
    }
    stub.fetch_with_request(Request::new_with_init(url.as_str(), &init)?)
        .await
}

/// One room: committed [`Room`] state plus live server/UI guest instances.
///
/// All mutation is synchronous inside `fetch` (wasmi calls never await), so
/// the only interleaving point is `storage.put` — two concurrent actions
/// could theoretically persist out of order. The MVP accepts this; the
/// WebSocket single-channel phase removes it structurally.
#[durable_object]
struct RoomDO {
    room: Rc<RefCell<Room>>,
    guests: RefCell<BTreeMap<String, Box<dyn WasmInstance>>>,
    state: State,
    package_base: String,
}

impl DurableObject for RoomDO {
    fn new(state: State, env: Env) -> Self {
        let room = Rc::new(RefCell::new(Room::new()));
        let load = room.clone();
        let storage = state.storage();
        // Registers the init future without awaiting: the runtime blocks all
        // events until it completes, so `room` is populated before any fetch.
        let _init = state.block_concurrency_while(async move {
            // Stored as a JSON string: serde_wasm_bindgen does not round-trip
            // arbitrary serde_json::Value shapes into typed structs.
            if let Some(saved) = storage.get::<String>(STATE_KEY).await? {
                match serde_json::from_str::<Room>(&saved) {
                    Ok(room) => *load.borrow_mut() = room,
                    Err(e) => {
                        return Err(worker::Error::RustError(format!("corrupt room state: {e}")));
                    }
                }
            }
            Result::<(), Error>::Ok(())
        });
        let package_base = env
            .var("PACKAGE_BASE")
            .map(|v| v.to_string())
            .unwrap_or_else(|_| DEFAULT_PACKAGE_BASE.to_string());
        Self {
            room,
            guests: RefCell::new(BTreeMap::new()),
            state,
            package_base,
        }
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        let url = req.url()?;
        let segs: Vec<String> = url
            .path()
            .trim_start_matches('/')
            .split('/')
            .map(str::to_string)
            .collect();
        let method = req.method();
        // Managed-domain routes (PT-0008), stripped of `/rooms/{room}`:
        // `/state`, `/apps` (install) and `/apps/{app}` (uninstall).
        match (method.as_ref(), segs.first().map(String::as_str)) {
            ("GET", Some("state")) if segs.len() == 1 => return self.room_state(),
            ("POST", Some("apps")) if segs.len() == 1 => return self.install(&mut req).await,
            ("DELETE", Some("apps")) if segs.len() == 2 => {
                return self.uninstall(&segs[1]).await;
            }
            _ => {}
        }
        if segs.len() < 3 || segs[0] != "apps" {
            return Response::error("bad path", 404);
        }
        let app = segs[1].clone();
        // PT-0008: `room` is the managed domain's sync id — no guest
        // domain may claim it or its deltas would fold into the wrong
        // client mirror.
        if app == ROOM_DOMAIN {
            return Response::error("reserved app id", 400);
        }
        let op = segs[2..].join("/");
        match (method.as_ref(), op.as_str()) {
            ("GET", "state") => self.state_response(&app),
            ("POST", "action") => self.action(&mut req, &app).await,
            ("GET", "frame") => self.frame(&app, &url).await,
            _ => Response::error("not found", 404),
        }
    }
}

impl RoomDO {
    /// `GET /state` → the managed room domain's `{rev, trees}` (PT-0008):
    /// room metadata plus the installed-app registry at `apps/{app}`.
    fn room_state(&self) -> Result<Response> {
        let room = self.room.borrow();
        let domain = room.room_domain();
        Response::from_json(&json!({
            "rev": domain.rev,
            "trees": domain.trees,
        }))
    }

    /// `POST /apps` body `{"app","pkg"?}` → install into the managed
    /// domain (PT-0008). The package is fetched and sha256-verified
    /// eagerly so a bad package fails fast; the guest itself still loads
    /// lazily on first use. `pkg` defaults to `{PACKAGE_BASE}/{app}` and
    /// is the link recorded for clients — guest loading stays keyed by
    /// app id under `PACKAGE_BASE` (MVP: `pkg` is informational).
    async fn install(&self, req: &mut Request) -> Result<Response> {
        #[derive(serde::Deserialize)]
        struct InstallBody {
            app: String,
            pkg: Option<String>,
        }
        let body: InstallBody = match req.json().await {
            Ok(b) => b,
            Err(e) => return Response::error(format!("bad request: {e}"), 400),
        };
        let app = body.app;
        if !valid_app_id(&app) || app == ROOM_DOMAIN {
            return Response::error(format!("bad app id `{app}`"), 400);
        }
        let pkg = body
            .pkg
            .unwrap_or_else(|| format!("{}/{}", self.package_base.trim_end_matches('/'), app));
        if let Err(e) = self.verify_package(&app).await {
            return Response::error(format!("package: {e}"), 502);
        }
        let managed = {
            let mut room = self.room.borrow_mut();
            match room.install(&app, &pkg) {
                Ok(m) => m,
                Err(RoomError::ReservedApp(_)) => {
                    return Response::error("reserved app id", 400);
                }
                Err(e) => return Response::error(format!("install: {e}"), 500),
            }
        };
        if let Err(e) = self.persist().await {
            return Response::error(e, 500);
        }
        Response::from_json(&json!({
            "rev": managed.rev,
            "changes": managed.changes,
        }))
    }

    /// `DELETE /apps/{app}` → uninstall (PT-0008): removes the registry
    /// path, bumps the room rev and destroys the guest domain plus its
    /// live guest instances — state loss is the MVP decision.
    async fn uninstall(&self, app: &str) -> Result<Response> {
        if !valid_app_id(app) {
            return Response::error(format!("bad app id `{app}`"), 400);
        }
        let u = self.room.borrow_mut().uninstall(app);
        {
            let mut guests = self.guests.borrow_mut();
            guests.remove(app);
            guests.remove(&ui_key(app));
        }
        if let Err(e) = self.persist().await {
            return Response::error(e, 500);
        }
        Response::from_json(&json!({
            "rev": u.rev,
            "changes": u.changes,
        }))
    }

    /// Eager package check for install: fetch `manifest.json` + wasm
    /// files from the package base and verify sha256 — the same checks
    /// [`RoomDO::ensure_guest`] runs lazily.
    async fn verify_package(&self, app: &str) -> Result<(), String> {
        let (manifest, server_wasm, ui_wasm) = self.fetch_package(app).await?;
        verify_hash(&manifest, "server.wasm", &server_wasm)?;
        match &ui_wasm {
            Some(ui) => verify_hash(&manifest, "ui/ui.wasm", ui)?,
            // Declared but not served = broken package; neither
            // declared nor served = a server-only app.
            None if manifest.files.contains_key("ui/ui.wasm") => {
                return Err("package declares ui/ui.wasm but it was not served".to_string());
            }
            None => {}
        }
        Ok(())
    }

    /// Writes the committed [`Room`] to DO storage; failure is reported,
    /// not hidden.
    async fn persist(&self) -> Result<(), String> {
        let saved =
            serde_json::to_string(&*self.room.borrow()).map_err(|e| format!("encode room: {e}"))?;
        self.state
            .storage()
            .put(STATE_KEY, saved)
            .await
            .map_err(|e| format!("persist: {e}"))
    }

    fn state_response(&self, app: &str) -> Result<Response> {
        let room = self.room.borrow();
        let Some(state) = room.app(app) else {
            return Response::error("unknown app", 404);
        };
        Response::from_json(&json!({
            "rev": state.rev,
            "trees": state.trees,
        }))
    }

    async fn action(&self, req: &mut Request, app: &str) -> Result<Response> {
        let body: RunRequest = match req.json().await {
            Ok(b) => b,
            Err(e) => return Response::error(format!("bad request: {e}"), 400),
        };
        if let Err(e) = self.ensure_guest(app, false).await {
            return Response::error(format!("load guest: {e}"), 502);
        }
        let result = {
            let mut room = self.room.borrow_mut();
            let mut guests = self.guests.borrow_mut();
            let guest = guests.get_mut(app).expect("guest ensured");
            room.dispatch(app, guest.as_mut(), body)
        };
        let dispatch = match result {
            Ok(d) => d,
            Err(e) => return Response::error(format!("dispatch: {e}"), 500),
        };
        let mut value = match serde_json::to_value(&dispatch.output) {
            Ok(v) => v,
            Err(e) => return Response::error(format!("encode: {e}"), 500),
        };
        value["rev"] = json!(dispatch.rev);
        // Persist committed state; failure to persist is reported, not hidden.
        if let Err(e) = self.persist().await {
            return Response::error(e, 500);
        }
        Response::from_json(&value)
    }

    async fn frame(&self, app: &str, req_url: &url::Url) -> Result<Response> {
        if let Err(e) = self.ensure_guest(app, true).await {
            return Response::error(format!("load ui guest: {e}"), 502);
        }
        let user = req_url
            .query_pairs()
            .find(|(k, _)| k == "user")
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default();
        let now = req_url
            .query_pairs()
            .find(|(k, _)| k == "now")
            .and_then(|(_, v)| v.parse::<u64>().ok())
            .unwrap_or(0);
        let input = {
            let room = self.room.borrow();
            match room.frame_input(app, &user, now) {
                Some(i) => i,
                None => return Response::error("unknown app", 404),
            }
        };
        let input = match serde_json::to_vec(&input) {
            Ok(b) => b,
            Err(e) => return Response::error(format!("encode frame: {e}"), 500),
        };
        let mut guests = self.guests.borrow_mut();
        let key = ui_key(app);
        let guest = match guests.get_mut(&key) {
            Some(g) => g,
            None => return Response::error("ui guest missing", 500),
        };
        match guest.call("frame", &input) {
            Ok(scene) => Response::from_bytes(scene),
            Err(e) => Response::error(format!("frame: {e}"), 500),
        }
    }

    /// Loads `app`'s server (`ui == false`) or UI (`ui == true`) guest if
    /// not already cached: fetch package files by URL, verify sha256 against
    /// the manifest, instantiate on wasmi and restore committed state.
    async fn ensure_guest(&self, app: &str, ui: bool) -> Result<(), String> {
        let key = if ui { ui_key(app) } else { app.to_string() };
        if self.guests.borrow().contains_key(&key) {
            return Ok(());
        }
        let (manifest, server_wasm, ui_wasm) = self.fetch_package(app).await?;
        let wasm = if ui {
            ui_wasm.ok_or("package has no ui/ui.wasm")?
        } else {
            server_wasm
        };
        let rel = if ui { "ui/ui.wasm" } else { "server.wasm" };
        verify_hash(&manifest, rel, &wasm)?;
        let mut rt = host_wasmi::Wasmi::new().map_err(|e| e.to_string())?;
        let mut inst = rt
            .instantiate(&wasm, &Limits::default())
            .map_err(|e| e.to_string())?;
        if !ui {
            // Only server guests hold state: UI guests are pure frame
            // functions of their input and need no restore.
            let mut room = self.room.borrow_mut();
            room.register(app);
            room.restore(app, inst.as_mut())
                .map_err(|e| format!("restore: {e}"))?;
        }
        self.guests.borrow_mut().insert(key, inst);
        Ok(())
    }

    /// Fetches `manifest.json`, `server.wasm` and `ui/ui.wasm` for `app`
    /// from the package base URL.
    async fn fetch_package(
        &self,
        app: &str,
    ) -> Result<(Manifest, Vec<u8>, Option<Vec<u8>>), String> {
        let base = self.package_base.trim_end_matches('/');
        let manifest: Manifest = fetch_json(&format!("{base}/{app}/manifest.json")).await?;
        let server = fetch_bytes(&format!("{base}/{app}/server.wasm")).await?;
        let ui = match fetch_bytes_opt(&format!("{base}/{app}/ui/ui.wasm")).await {
            Ok(Some(b)) => Some(b),
            Ok(None) => None,
            Err(e) => return Err(format!("fetch ui.wasm: {e}")),
        };
        Ok((manifest, server, ui))
    }
}

fn ui_key(app: &str) -> String {
    format!("{app}#ui")
}

/// `app` must be a single safe path segment: it becomes a URL path
/// component under `/apps/` and a key in the managed domain's tree map.
fn valid_app_id(app: &str) -> bool {
    !app.is_empty() && app != "." && app != ".." && !app.contains('/') && !app.contains('\\')
}

fn verify_hash(manifest: &Manifest, rel: &str, bytes: &[u8]) -> Result<(), String> {
    let expected = manifest
        .files
        .get(rel)
        .ok_or_else(|| format!("manifest lacks `{rel}`"))?;
    let actual = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    if actual != *expected {
        return Err(format!("sha256 mismatch for `{rel}`"));
    }
    Ok(())
}

async fn fetch_json<T: serde::de::DeserializeOwned>(url: &str) -> Result<T, String> {
    let mut resp = Fetch::Url(parse_url(url)?).send().await.map_err(err)?;
    resp.json().await.map_err(err)
}

async fn fetch_bytes(url: &str) -> Result<Vec<u8>, String> {
    let mut resp = Fetch::Url(parse_url(url)?).send().await.map_err(err)?;
    resp.bytes().await.map_err(err)
}

async fn fetch_bytes_opt(url: &str) -> Result<Option<Vec<u8>>, String> {
    match Fetch::Url(parse_url(url)?).send().await {
        Ok(mut resp) if resp.status_code() == 200 => Ok(Some(resp.bytes().await.map_err(err)?)),
        Ok(_) => Ok(None),
        Err(e) => Err(err(e)),
    }
}

fn parse_url(s: &str) -> Result<url::Url, String> {
    url::Url::parse(s).map_err(|e| format!("bad url `{s}`: {e}"))
}

fn err(e: worker::Error) -> String {
    e.to_string()
}
