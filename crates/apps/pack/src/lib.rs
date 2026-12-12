//! `pack` library: turns a guest app crate pair (`<app>-server`,
//! `<app>-ui`) into a verified package directory, and generates the
//! PT-0007 `index.json` catalog over a directory of packed apps.
//!
//! Pipeline: `cargo build --release --target wasm32-unknown-unknown` for
//! both crates → copy artifacts to `dist/<app>/{server.wasm,ui.wasm}` →
//! instantiate `server.wasm` through the wasmtime [`WasmRuntime`] and read
//! `describe` → write `manifest.json` with a sha256 per file.
//!
//! `write_index` is the catalog half: it scans `<packages-dir>/<pkg>/`
//! for `manifest.json`, reads `id`/`version` and emits
//! `{entries: [{id, version, pkg_base}]}` where `pkg_base` is
//! `<base-url>/<pkg dir>` (latest-only addressing, PT-0007).
//!
//! Builds run at the workspace root (found from this crate's manifest dir),
//! so `pack` works from any current directory.
//!
//! # Usage
//!
//! ```ignore
//! use pack::{IndexArgs, PackArgs};
//! pack::run(&PackArgs { app: "counter".into(), out: PathBuf::from("dist") })?;
//! pack::write_index(&IndexArgs {
//!     packages_dir: PathBuf::from("dist"),
//!     base_url: "https://example.test/apps".into(),
//!     out: PathBuf::from("index.json"),
//! })?;
//! ```

#![cfg(not(target_arch = "wasm32"))]

use app_host::{Limits, WasmRuntime};
use proto::{Describe, Manifest, SERVER_ABI};
use serde::{Deserialize, Serialize};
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
    /// A `manifest.json` found while scanning the packages dir failed to
    /// parse; carries the offending path.
    #[error("manifest {0}: {1}")]
    BadManifest(PathBuf, String),
    /// The index arguments are invalid.
    #[error("index: {0}")]
    Index(String),
}

/// Arguments for one index run (PT-0007 catalog generation).
#[derive(Debug)]
pub struct IndexArgs {
    /// Packages dir to scan: every `<dir>/<pkg>/manifest.json` becomes an
    /// entry; dirs without a manifest and non-dir files are skipped.
    pub packages_dir: PathBuf,
    /// Base URL the packages are served under; each entry's `pkg_base` is
    /// `<base_url>/<pkg dir>` (a trailing `/` on `base_url` is ignored).
    pub base_url: String,
    /// Where the catalog JSON is written.
    pub out: PathBuf,
}

/// One entry of the PT-0007 catalog: which package, which version, where.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexEntry {
    /// Package id from the manifest.
    pub id: String,
    /// Guest-reported app version from the manifest.
    pub version: u32,
    /// URL prefix; `{pkg_base}/manifest.json` must resolve.
    pub pkg_base: String,
}

/// The PT-0007 catalog document served as `index.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Index {
    /// Every package found under the packages dir, sorted by `id`.
    pub entries: Vec<IndexEntry>,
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

/// Scans `args.packages_dir` for package dirs and writes the PT-0007
/// catalog document to `args.out`, returning it.
///
/// `pkg_base` is `<base_url>/<pkg dir>`: the directory name is the path the
/// deploy copies verbatim, so it is used even if it ever diverges from
/// `manifest.id` (which stays the entry's `id`).
pub fn write_index(args: &IndexArgs) -> Result<Index, PackError> {
    let index = build_index(&args.packages_dir, &args.base_url)?;
    if let Some(parent) = args.out.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&args.out, serde_json::to_vec_pretty(&index)?)?;
    Ok(index)
}

/// Reads every `<packages_dir>/<pkg>/manifest.json` into catalog entries.
/// Entries are sorted by `id` (then `pkg_base`) so the output is
/// deterministic; a missing packages dir is an error, not an empty index.
fn build_index(packages_dir: &Path, base_url: &str) -> Result<Index, PackError> {
    let base = base_url.trim_end_matches('/');
    if base.is_empty() {
        return Err(PackError::Index("base_url is empty".into()));
    }
    let mut entries = Vec::new();
    for dir in std::fs::read_dir(packages_dir)? {
        let path = dir?.path();
        if !path.is_dir() {
            continue;
        }
        let manifest_path = path.join("manifest.json");
        if !manifest_path.exists() {
            continue;
        }
        let bytes = std::fs::read(&manifest_path)?;
        let manifest: Manifest = serde_json::from_slice(&bytes)
            .map_err(|e| PackError::BadManifest(manifest_path.clone(), e.to_string()))?;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        entries.push(IndexEntry {
            id: manifest.id,
            version: manifest.version,
            pkg_base: format!("{base}/{name}"),
        });
    }
    entries.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.pkg_base.cmp(&b.pkg_base)));
    Ok(Index { entries })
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    /// Unique temp dir removed on drop; the workspace has no `tempfile` dep.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "pack-index-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// Writes `<dir>/<name>/manifest.json` for `manifest`.
        fn write_pkg(&self, name: &str, manifest: &Manifest) {
            let dir = self.0.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("manifest.json"),
                serde_json::to_vec_pretty(manifest).unwrap(),
            )
            .unwrap();
        }

        fn index_args(&self, base_url: &str) -> IndexArgs {
            IndexArgs {
                packages_dir: self.0.clone(),
                base_url: base_url.into(),
                out: self.0.join("catalog").join("index.json"),
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn manifest(id: &str, version: u32) -> Manifest {
        Manifest {
            id: id.into(),
            abi: SERVER_ABI.into(),
            version,
            files: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn index_lists_every_package_sorted_by_id() {
        let tmp = TempDir::new();
        tmp.write_pkg("poll", &manifest("poll", 2));
        tmp.write_pkg("counter", &manifest("counter", 1));
        // Dirs without a manifest and stray files are not packages.
        std::fs::create_dir_all(tmp.0.join("not-a-package")).unwrap();
        std::fs::write(tmp.0.join("README.md"), b"hi").unwrap();

        let args = tmp.index_args("https://example.test/apps/");
        let out = args.out.clone();
        let index = write_index(&args).unwrap();

        assert_eq!(index.entries.len(), 2);
        assert_eq!(index.entries[0].id, "counter");
        assert_eq!(index.entries[0].version, 1);
        // The trailing `/` on base_url must not produce `//`.
        assert_eq!(
            index.entries[0].pkg_base,
            "https://example.test/apps/counter"
        );
        assert_eq!(index.entries[1].id, "poll");
        assert_eq!(index.entries[1].version, 2);

        // The written file is the same document, pretty-printed JSON.
        let written: Index = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
        assert_eq!(written, index);
    }

    #[test]
    fn index_pkg_base_uses_package_dir_name() {
        // `pkg_base` must resolve to the deployed bytes, which live under
        // the package dir; `id`/`version` still come from the manifest.
        let tmp = TempDir::new();
        tmp.write_pkg("legacy-dir", &manifest("new-id", 3));

        let index = write_index(&tmp.index_args("https://example.test/apps")).unwrap();

        assert_eq!(index.entries.len(), 1);
        assert_eq!(index.entries[0].id, "new-id");
        assert_eq!(index.entries[0].version, 3);
        assert_eq!(
            index.entries[0].pkg_base,
            "https://example.test/apps/legacy-dir"
        );
    }

    #[test]
    fn index_fails_on_unparseable_manifest() {
        let tmp = TempDir::new();
        let dir = tmp.0.join("broken");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("manifest.json"), b"{not json").unwrap();

        let err = write_index(&tmp.index_args("https://example.test/apps")).unwrap_err();
        assert!(matches!(err, PackError::BadManifest(_, _)));
    }

    #[test]
    fn index_rejects_empty_base_url() {
        let tmp = TempDir::new();
        tmp.write_pkg("counter", &manifest("counter", 1));

        let err = write_index(&tmp.index_args("///")).unwrap_err();
        assert!(matches!(err, PackError::Index(_)));
    }

    #[test]
    fn index_missing_packages_dir_is_an_error() {
        let tmp = TempDir::new();
        let args = IndexArgs {
            packages_dir: tmp.0.join("does-not-exist"),
            base_url: "https://example.test/apps".into(),
            out: tmp.0.join("index.json"),
        };
        assert!(matches!(write_index(&args), Err(PackError::Io(_))));
    }
}
