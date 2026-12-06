//! `hgl-ai scheduler run`: the ticks-only scheduler service (design/components/scheduler.md,
//! hgl-ai#1018). Runs on the hub host under the `timer.generator` lease, reconciles
//! configured and dynamic schedules, and publishes `tick` events on `HGL_EVENTS`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use hgl_ai_bus::Bus;
use hgl_ai_bus::scheduler::run_service;

use super::{Ctx, EXIT_OK};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Run the scheduler service under the hub lease until stopped.
    Run,
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    match args.cmd {
        Cmd::Run => {
            let cfg = ctx.load_config()?;
            let config_schedules = cfg.scheduler.desired_schedules()?;
            let bus = Bus::connect(&cfg).await?;
            let instance = format!("{}:{}", cfg.host, std::process::id());
            let mut replaced = hgl_ai_bus::upgrade::watch_binary();
            let restarted = Arc::new(AtomicBool::new(false));
            let restarted_flag = Arc::clone(&restarted);
            let shutdown = async move {
                #[cfg(unix)]
                let mut sigterm =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
                let term = async {
                    #[cfg(unix)]
                    if let Some(s) = sigterm.as_mut() {
                        s.recv().await;
                        return;
                    }
                    std::future::pending::<()>().await;
                };
                tokio::select! {
                    _ = hgl_ai_bus::upgrade::fired(&mut replaced) => {
                        restarted_flag.store(true, Ordering::SeqCst);
                    }
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term => {}
                }
            };
            run_service(&bus, instance, config_schedules, shutdown).await?;
            if restarted.load(Ordering::SeqCst) {
                Ok(hgl_ai_bus::upgrade::EXIT_RESTART)
            } else {
                Ok(EXIT_OK)
            }
        }
    }
}
