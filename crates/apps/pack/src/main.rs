//! `pack` binary: builds and packages a wasm app.
//!
//! ```text
//! pack --app counter --out dist
//! ```

#![cfg(not(target_arch = "wasm32"))]

use clap::Parser;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "pack", about = "Build and package a wasm app")]
struct Args {
    /// App id; resolves guest crates `<app>-server` and `<app>-ui`.
    #[arg(long, env = "PACK_APP")]
    app: String,
    /// Output root; the package lands in `<out>/<app>/`.
    #[arg(long, env = "PACK_OUT", default_value = "dist")]
    out: PathBuf,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let manifest = pack::run(&pack::PackArgs {
        app: args.app,
        out: args.out,
    })?;
    println!(
        "packed {} v{} -> {} files",
        manifest.id,
        manifest.version,
        manifest.files.len()
    );
    Ok(())
}
