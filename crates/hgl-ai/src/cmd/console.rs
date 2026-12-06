//! `hgl-ai console run`: the owner's web console (docs/owner.md); the hub host's user
//! service runs it with the console's own hub user.

use super::Ctx;

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Serve the console on `[console] listen` until stopped; when the binary is
    /// replaced, finish the requests in flight and exit 75 for a restart.
    Run,
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    match args.cmd {
        Cmd::Run => {
            let cfg = ctx.load_config()?;
            // A replaced binary: finish the requests in flight, then restart (hgl-ai#1136).
            let mut replaced = hgl_ai_bus::upgrade::watch_binary();
            let stop = async move { hgl_ai_bus::upgrade::fired(&mut replaced).await };
            hgl_ai_console::service::run(cfg, stop).await?;
            Ok(hgl_ai_bus::upgrade::EXIT_RESTART)
        }
    }
}
