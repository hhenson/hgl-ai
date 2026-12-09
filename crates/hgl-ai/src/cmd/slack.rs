use anyhow::{Context as _, ensure};
use hgl_ai_bus::read_credential;
use hgl_ai_config::{HubAuth, Units};

use super::Ctx;

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Sub,
}

#[derive(clap::Subcommand)]
enum Sub {
    /// Run the Slack Q&A system service; when the binary is replaced, acknowledge the
    /// work in progress and exit 75 for a restart.
    Run,
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    match args.cmd {
        Sub::Run => {
            let cfg = ctx.load_config()?;
            let controller = cfg.controller()?;
            let path = cfg.token_file()?;
            let console = cfg
                .console
                .as_ref()
                .context("Slack needs the owner console")?;
            let slack = cfg
                .slack
                .context("missing [slack] in the server configuration")?;
            ensure!(
                cfg.server
                    .is_some_and(|s| s.auth == HubAuth::Users && s.units == Units::System),
                "Slack needs a system server install with hub users"
            );
            let credential = read_credential(&path)?.context("missing Slack hub credential")?;
            ensure!(
                credential.role() == Some("slack"),
                "Slack needs its own hub user"
            );
            // A replaced binary: acknowledge what is in progress, then restart (hgl-ai#1136).
            let mut replaced = hgl_ai_bus::upgrade::watch_binary();
            let stop = async move { hgl_ai_bus::upgrade::fired(&mut replaced).await };
            Box::pin(hgl_ai_slack::run(
                &cfg.hub.url,
                credential,
                slack,
                controller,
                console.origin(),
                cfg.owner.timezone,
                &ctx.config_path()?.with_file_name(""),
                stop,
            ))
            .await?;
            // `run` returns only once stopped.
            Ok(hgl_ai_bus::upgrade::EXIT_RESTART)
        }
    }
}
