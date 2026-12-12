//! `pack` library: turns a guest app crate pair (`<app>-server`,
//! `<app>-ui`) into a verified package directory.
//!
//! Pipeline: `cargo build --release --target wasm32-unknown-unknown` for
//! both crates → copy artifacts to `dist/<app>/{server.wasm,ui.wasm}` →
//! instantiate `server.wasm` through the wasmtime [`WasmRuntime`] and read
//! `describe` → write `manifest.json` with a sha256 per file.
//!
//! Builds run at the workspace root (found from this crate's manifest dir),
//! so `pack` works from any current directory.
//!
//! # Usage
//!
//! ```ignore
//! use pack::PackArgs;
//! pack::run(&PackArgs { app: "counter".into(), out: PathBuf::from("dist") })?;
//! ```

#![cfg(not(target_arch = "wasm32"))]

use app_host::{Limits, WasmRuntime};
use proto::{Describe, Manifest, SERVER_ABI};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Arguments for one pack run.
#[derive(Debug)]
pub struct PackArgs {
    /// App id; resolves guest crates `<app>-server` and `<app>-ui`.
    pub app: String,
    /// Output root; the package lands in `<out>/<app>/`.
    pub out: PathBuf,
}

/// Everything `pack` can fail with.
#[derive(Debug, thiserror::Error)]
pub enum PackError {
    /// A cargo build failed.
    #[error("build `{0}` failed: {1}")]
    Build(String, String),
    /// A build artifact was missing after a successful build.
    #[error("missing artifact: {0}")]
    MissingArtifact(PathBuf),
    /// The guest could not be described through the wasm host.
    #[error("describe failed: {0}")]
    Describe(String),
    /// Filesystem error.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// JSON error.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

/// Packs `args.app` into `<args.out>/<app>/` and returns the manifest.
pub fn run(args: &PackArgs) -> Result<Manifest, PackError> {
    let root = workspace_root();
    let server_crate = format!("{}-server", args.app);
    let ui_crate = format!("{}-ui", args.app);
    build(&root, &server_crate)?;
    build(&root, &ui_crate)?;

    let pkg_dir = args.out.join(&args.app);
    let ui_dir = pkg_dir.join("ui");
    std::fs::create_dir_all(&ui_dir)?;

    let server_wasm = copy_artifact(&root, &server_crate, &pkg_dir.join("server.wasm"))?;
    let ui_wasm = copy_artifact(&root, &ui_crate, &ui_dir.join("ui.wasm"))?;

    let describe = describe_server(&server_wasm)?;
    if describe.abi != SERVER_ABI {
        return Err(PackError::Describe(format!(
            "abi `{}` is not `{SERVER_ABI}`",
            describe.abi
        )));
    }

    let mut files = std::collections::BTreeMap::new();
    files.insert("server.wasm".to_string(), sha256(&server_wasm));
    files.insert("ui/ui.wasm".to_string(), sha256(&ui_wasm));

    let manifest = Manifest {
        id: args.app.clone(),
        abi: SERVER_ABI.to_string(),
        version: describe.version,
        files,
    };
    std::fs::write(
        pkg_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    Ok(manifest)
}

/// `<root>` is three levels above this crate (`crates/apps/pack` -> workspace root).
fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn build(root: &Path, crate_name: &str) -> Result<(), PackError> {
    let status = Command::new("cargo")
        .args([
            "build",
            "--release",
            "--target",
            "wasm32-unknown-unknown",
            "-p",
            crate_name,
        ])
        .current_dir(root)
        .status()
        .map_err(|e| PackError::Build(crate_name.into(), e.to_string()))?;
    if !status.success() {
        return Err(PackError::Build(
            crate_name.into(),
            format!("exit {status}"),
        ));
    }
    Ok(())
}

fn copy_artifact(root: &Path, crate_name: &str, dest: &Path) -> Result<Vec<u8>, PackError> {
    let src = root
        .join("target/wasm32-unknown-unknown/release")
        .join(crate_name.replace('-', "_"))
        .with_extension("wasm");
    if !src.exists() {
        return Err(PackError::MissingArtifact(src));
    }
    let bytes = std::fs::read(&src)?;
    std::fs::write(dest, &bytes)?;
    Ok(bytes)
}

fn describe_server(wasm: &[u8]) -> Result<Describe, PackError> {
    let mut rt = host_wasmtime::Wasmtime::new().map_err(|e| PackError::Describe(e.to_string()))?;
    let mut guest = rt
        .instantiate(wasm, &Limits::default())
        .map_err(|e| PackError::Describe(e.to_string()))?;
    let out = guest
        .call("describe", &[])
        .map_err(|e| PackError::Describe(e.to_string()))?;
    serde_json::from_slice(&out).map_err(|e| PackError::Describe(e.to_string()))
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
