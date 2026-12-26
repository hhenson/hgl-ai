//! The scheduler service (`serve` / `run`) and the `hgl-ai schedule list|trigger` commands.

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use hgl_ai_kit::hub::nats::NatsHub;
use hgl_ai_kit::settings::{self, HubSettings};
use hgl_ai_kit::{UtcClock, command};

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
        let serve = hgl_ai_scheduler::command::serves(&ctx.args)?;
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
                let hub = command::hub(ctx, || command_hub_settings(&ctx.host_file()?)).await?;
                hgl_ai_scheduler::command::run(
                    hub.as_ref(),
                    &ctx.args,
                    ctx.request.as_ref(),
                    &ctx.env,
                )
                .await
            })
    }
}

fn main() -> std::process::ExitCode {
    command::main(&Scheduler)
}
