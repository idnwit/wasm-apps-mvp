//! `web-demo` binary: native room server + static wasm package host.
//!
//! ```text
//! web-demo --addr 127.0.0.1:8080 --packages-dir dist
//! web-demo --static-only --packages-dir dist --addr 127.0.0.1:8123
//! web-demo --registry-url https://idnwit.github.io/wasm-apps-mvp
//! ```

#![cfg(not(target_arch = "wasm32"))]

use clap::Parser;
use std::path::PathBuf;
use web_demo::WebDemoArgs;

#[derive(Parser)]
#[command(
    name = "web-demo",
    about = "Native room server and static wasm package host"
)]
struct Args {
    /// Address to bind.
    #[arg(long, env = "WEB_DEMO_ADDR", default_value = "127.0.0.1:8080")]
    addr: String,
    /// Package output directory served at `/`
    /// (`<dir>/<app>/manifest.json`, `server.wasm`, `ui/ui.wasm`).
    #[arg(long, env = "WEB_DEMO_PACKAGES", default_value = "dist")]
    packages_dir: PathBuf,
    /// Serve only the static package host; no `/rooms/...` room API.
    #[arg(long)]
    static_only: bool,
    /// Public base URL for WS `hello` package links
    /// (e.g. `http://localhost:8099`). Default: `http://` + request Host.
    #[arg(long, env = "WEB_DEMO_PUBLIC")]
    public_url: Option<String>,
    /// PT-0007 static registry base URL (e.g.
    /// `https://idnwit.github.io/wasm-apps-mvp`): catalog comes from
    /// `{url}/index.json` and guests load packages over HTTP instead of
    /// from `--packages-dir`.
    #[arg(long, env = "WEB_DEMO_REGISTRY_URL")]
    registry_url: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    web_demo::run(WebDemoArgs {
        addr: args.addr,
        packages_dir: args.packages_dir,
        static_only: args.static_only,
        public_url: args.public_url,
        registry_url: args.registry_url,
    })
    .await?;
    Ok(())
}
