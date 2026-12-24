//! The program: the service with `serve`, else one command of `command.rs`.
use anyhow::Result;
use hgl_ai_kit::{
    UtcClock,
    command::{Command, Ctx, Done, hub},
    hub::nats::NatsHub,
    settings::{self, HubSettings},
};
use std::sync::Arc;

#[derive(serde::Deserialize)]
struct Settings {
    hub: HubSettings,
}

pub struct Program;

impl Command for Program {
    fn unit(&self) -> &str {
        "state"
    }
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }
    fn run(&self, ctx: &Ctx) -> Result<Done> {
        // The list of ways needs no hub.
        if let Some(done) = crate::command::ways(&ctx.args) {
            return Ok(done);
        }
        let settings = || -> Result<HubSettings> {
            Ok(settings::load_from::<Settings>(&ctx.host_file()?, "state")?.hub)
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                // The service connects as itself, never by a turn's relay.
                if ctx.args.is_empty() || ctx.args == ["serve"] {
                    let cfg = settings()?;
                    let clock = Arc::new(UtcClock);
                    let hub = NatsHub::connect(&cfg.url, &cfg.credential_path()?, clock).await?;
                    crate::start(Arc::new(hub)).await?.join().await?;
                    return Ok(Done::new(serde_json::Value::Null, ""));
                }
                // In a control seat's turn there may be no host file: it is read only
                // where there is no relay.
                let hub = hub(ctx, settings).await?;
                crate::command::run(hub.as_ref(), &ctx.args).await
            })
    }
}
