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
//! - `GET  /rooms/{room}/apps/{app}/state`  → `{rev, trees}`
//! - `POST /rooms/{room}/apps/{app}/action` body [`RunRequest`] → `RunOutput` + `rev`
//! - `GET  /rooms/{room}/apps/{app}/frame?user=&now=` → [`Scene`] JSON
//!
//! Guests load lazily on first use and are cached for the DO's lifetime;
//! committed state persists in DO storage and is restored into fresh guest
//! instances after hibernation.

use app_host::{Limits, WasmInstance, WasmRuntime};
use proto::{Manifest, RunRequest};
use room_core::Room;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use worker::*;

const STATE_KEY: &str = "room";
const DEFAULT_PACKAGE_BASE: &str = "http://localhost:8123";

/// Demo-permissive CORS for local development: the ui-demo page runs on a
/// different origin (e.g. a python http.server) and must reach the room
/// API. `*` origin, GET/POST/OPTIONS and `content-type` cover the whole
/// surface. Never ship this posture to production.
fn demo_cors() -> Cors {
    Cors::new()
        .with_origins(["*"])
        .with_methods([Method::Get, Method::Post, Method::Options])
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
    // /rooms/{room}/apps/{app}/... → forward to the DO as /apps/{app}/...
    if segs.len() >= 4 && segs[0] == "rooms" && segs[2] == "apps" {
        let ns = env.durable_object("ROOM")?;
        let stub = ns.id_from_name(segs[1])?.get_stub()?;
        return forward(stub, req, segs[1]).await;
    }
    Response::error("not found", 404)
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
        if segs.len() < 3 || segs[0] != "apps" {
            return Response::error("bad path", 404);
        }
        let app = segs[1].clone();
        let op = segs[2..].join("/");
        match (req.method().as_ref(), op.as_str()) {
            ("GET", "state") => self.state_response(&app),
            ("POST", "action") => self.action(&mut req, &app).await,
            ("GET", "frame") => self.frame(&app, &url).await,
            _ => Response::error("not found", 404),
        }
    }
}

impl RoomDO {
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
        let saved = serde_json::to_string(&*self.room.borrow());
        match saved {
            Ok(s) => {
                if let Err(e) = self.state.storage().put(STATE_KEY, s).await {
                    return Response::error(format!("persist: {e}"), 500);
                }
            }
            Err(e) => return Response::error(format!("encode room: {e}"), 500),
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
