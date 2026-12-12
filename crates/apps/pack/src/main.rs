//! `pack` binary: builds and packages a wasm app, or generates the
//! PT-0007 `index.json` catalog over a directory of packed apps.
//!
//! ```text
//! pack --app counter --out dist
//! pack --index --packages-dir dist --base-url https://example.test/apps --catalog-out index.json
//! ```

#![cfg(not(target_arch = "wasm32"))]

use anyhow::Context as _;
use clap::Parser;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "pack", about = "Build and package a wasm app")]
struct Args {
    /// App id; resolves guest crates `<app>-server` and `<app>-ui`.
    /// Required unless `--index` is given.
    #[arg(
        long,
        env = "PACK_APP",
        required_unless_present = "index",
        conflicts_with = "index"
    )]
    app: Option<String>,
    /// Output root; the package lands in `<out>/<app>/`. Also the default
    /// packages dir scanned by `--index`.
    #[arg(long, env = "PACK_OUT", default_value = "dist")]
    out: PathBuf,
    /// Scan the packages dir and write the PT-0007 `index.json` catalog
    /// instead of packing an app.
    #[arg(long, env = "PACK_INDEX")]
    index: bool,
    /// Packages dir to scan in `--index` mode (default: `--out`).
    #[arg(long, env = "PACK_PACKAGES_DIR")]
    packages_dir: Option<PathBuf>,
    /// Base URL the packages are served under; each entry's `pkg_base` is
    /// `<base-url>/<pkg>`. Required with `--index`.
    #[arg(long, env = "PACK_BASE_URL")]
    base_url: Option<String>,
    /// Catalog output path in `--index` mode.
    #[arg(long, env = "PACK_CATALOG_OUT", default_value = "index.json")]
    catalog_out: PathBuf,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    if args.index {
        index_mode(args)
    } else {
        pack_mode(args)
    }
}

/// `--index` mode: scan the packages dir and write the PT-0007
/// `index.json` catalog.
fn index_mode(args: Args) -> anyhow::Result<()> {
    let base_url = args
        .base_url
        .context("--base-url (or PACK_BASE_URL) is required with --index")?;
    let index = pack::write_index(&pack::IndexArgs {
        packages_dir: args.packages_dir.unwrap_or(args.out),
        base_url,
        out: args.catalog_out,
    })?;
    println!("wrote catalog: {} entries", index.entries.len());
    Ok(())
}

/// Default mode: build and package the app.
fn pack_mode(args: Args) -> anyhow::Result<()> {
    // clap enforces `--app` without `--index`; `context` keeps this panic-free.
    let app = args.app.context("--app (or PACK_APP) is required")?;
    let manifest = pack::run(&pack::PackArgs { app, out: args.out })?;
    println!(
        "packed {} v{} -> {} files",
        manifest.id,
        manifest.version,
        manifest.files.len()
    );
    Ok(())
}
