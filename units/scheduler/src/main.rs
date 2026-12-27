//! The scheduler service (`serve` / `run`) and the `hgl-ai schedule` commands.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, ensure};
use hgl_ai_kit::hub::nats::NatsHub;
use hgl_ai_kit::settings::{self, HubSettings};
use hgl_ai_kit::{UtcClock, command};
use hgl_ai_scheduler::command::{Cmd, parse, serves};

#[derive(serde::Deserialize)]
struct Settings {
    hub: HubSettings,
}

#[derive(serde::Deserialize)]
struct OptionalHub {
    url: Option<String>,
    credential: Option<String>,
}

/// Command connections prefer the operator's `[hub]` table (which may send
/// `req.scheduler.trigger` and read all documents), falling back to `[scheduler.hub]`
/// if `[hub]` is absent.
fn command_hub_settings(path: &Path) -> Result<HubSettings> {
    let common: OptionalHub = settings::load_from(path, "hub")?;
    if common.url.is_some() || common.credential.is_some() {
        return Ok(settings::load_from(path, "hub")?);
    }
    Ok(settings::load_from::<Settings>(path, "scheduler")?.hub)
}

struct Scheduler;

impl command::Command for Scheduler {
    fn unit(&self) -> &str {
        "scheduler"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        let serve = serves(&ctx.args)?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                if serve {
                    let cfg = settings::load_from::<Settings>(&ctx.host_file()?, "scheduler")?.hub;
                    let clock = Arc::new(UtcClock);
                    let hub = NatsHub::connect(&cfg.url, &cfg.credential_path()?, clock).await?;
                    let instance = hgl_ai_scheduler::default_instance();
                    let (running, driver) =
                        hgl_ai_scheduler::start_with(Arc::new(hub), instance).await?;
                    let result = running.join().await;
                    let _ = driver.stop().await;
                    result?;
                    return Ok(command::Done::new(serde_json::Value::Null, ""));
                }
                let cmd = parse(&ctx.args, ctx.request.as_ref())?;
                let mut operator_url = None;
                let hub = command::hub(ctx, || {
                    let path = ctx.host_file()?;
                    if matches!(cmd, Cmd::Tick { .. }) {
                        let cfg: HubSettings = settings::load_from(&path, "hub")?;
                        operator_url = Some(cfg.url.clone());
                        Ok(cfg)
                    } else {
                        command_hub_settings(&path)
                    }
                })
                .await?;
                cmd.run(hub.as_ref(), &ctx.env, async {
                    let cfg = settings::load_from::<Settings>(&ctx.host_file()?, "scheduler")?.hub;
                    ensure!(
                        operator_url.as_ref() == Some(&cfg.url),
                        "operator and scheduler must use the same hub"
                    );
                    let scheduler =
                        NatsHub::connect(&cfg.url, &cfg.credential_path()?, hub.clock()).await?;
                    Ok(Arc::new(scheduler) as Arc<dyn hgl_ai_kit::Hub>)
                })
                .await
            })
    }
}

fn main() -> std::process::ExitCode {
    command::main(&Scheduler)
}
