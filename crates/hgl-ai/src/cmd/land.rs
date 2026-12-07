//! `hgl-ai land`: the operator's open landing requests.

use hgl_ai_bus::Bus;
use hgl_ai_gh::Settings;
use hgl_ai_gh::exec::GhLaunch;
use hgl_ai_gh::land::queue as land_queue;

use super::{Ctx, EXIT_OK};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// List open Land asks, oldest first, with their age at the current head.
    Pending,
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    match args.cmd {
        Cmd::Pending => {
            let cfg = ctx.load_config()?;
            let settings = Settings::from_config(&cfg)?;
            let bus = Bus::connect(&cfg).await?;
            let asks = land_queue::history(&bus, &settings)
                .await
                .map_err(super::gh::lift)?;
            let asks = if asks.is_empty() {
                Vec::new()
            } else {
                let gh = super::gh::configured_gh(&cfg, GhLaunch::Operator)?;
                land_queue::reconcile_pending(&bus, asks, chrono::Utc::now(), |repo| {
                    hgl_ai_gh::forge::for_repo(&gh, &settings, repo).map_err(Box::new)
                })
                .await
                .map_err(super::gh::lift)?
            };
            if ctx.json {
                println!("{}", serde_json::to_string(&asks)?);
            } else if asks.is_empty() {
                println!("No open Land asks.");
            } else {
                for ask in asks {
                    println!("{}", ask.line());
                }
            }
            Ok(EXIT_OK)
        }
    }
}
