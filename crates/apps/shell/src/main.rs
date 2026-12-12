//! `shell` binary: run a wasm app package in a GPUI window.
//!
//! ```text
//! shell --room http://localhost:8787 --room-name main \
//!       --app counter --pkg http://localhost:8123/counter --user ann
//! ```

#![cfg(not(target_arch = "wasm32"))]

use clap::Parser;
use shell::ShellArgs;

#[derive(Parser)]
#[command(name = "shell", about = "Run a wasm app package in a GPUI window")]
struct Args {
    /// Room worker base URL.
    #[arg(long, env = "SHELL_ROOM", default_value = "http://localhost:8787")]
    room: String,
    /// Durable Object room name.
    #[arg(long, env = "SHELL_ROOM_NAME", default_value = "main")]
    room_name: String,
    /// App id used in room URLs.
    #[arg(long, env = "SHELL_APP", default_value = "counter")]
    app: String,
    /// Package directory URL (manifest.json + ui/ui.wasm).
    #[arg(
        long,
        env = "SHELL_PKG",
        default_value = "http://localhost:8123/counter"
    )]
    pkg: String,
    /// Viewer identity.
    #[arg(long, env = "SHELL_USER", default_value = "ann")]
    user: String,
    /// Run one load/frame/action cycle without opening a window.
    #[arg(long)]
    headless: bool,
    /// Exercise the room WebSocket once without a window: connect, send
    /// one action, print frames until its `action_result`.
    #[arg(long)]
    headless_ws: bool,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let shell_args = ShellArgs {
        room: args.room,
        room_name: args.room_name,
        app: args.app,
        pkg: args.pkg,
        user: args.user,
    };
    if args.headless {
        return shell::headless(&shell_args);
    }
    if args.headless_ws {
        return shell::headless_ws(&shell_args);
    }
    shell::run(shell_args)
}
