use std::sync::Arc;

use anyhow::Result;
use hgl_ai_kit::{
    UtcClock, command,
    hub::nats::NatsHub,
    settings::{self, HubSettings},
    way::Check,
};
use hgl_ai_release::{
    List,
    command::{Cmd, parse, plan, status},
    service,
};

#[derive(serde::Deserialize)]
struct Settings {
    hub: HubSettings,
}

struct Release;

impl command::Command for Release {
    fn unit(&self) -> &str {
        "release"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn checks(&self, _ctx: &command::Ctx) -> Vec<Check> {
        vec![service::check()]
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        let cmd = parse(ctx)?;
        if let Cmd::Plan(repo) = &cmd {
            return plan(&List::own()?, repo);
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                if cmd == Cmd::Serve {
                    let cfg = settings::load_from::<Settings>(&ctx.host_file()?, "release")?.hub;
                    let clock = Arc::new(UtcClock);
                    let hub = NatsHub::connect(&cfg.url, &cfg.credential_path()?, clock).await?;
                    service::start(Arc::new(hub)).await?.join().await?;
                    return Ok(command::Done::new(serde_json::Value::Null, ""));
                }
                // The unit's own credential is in a login that nobody else reads: a reader
                // goes with the caller's `[hub]`, or with the relay of its turn.
                let caller = || Ok(settings::load_from(&ctx.host_file()?, "hub")?);
                let hub = command::hub(ctx, caller).await?;
                status(hub.as_ref(), &List::own()?).await
            })
    }
}

fn main() -> std::process::ExitCode {
    command::main(&Release)
}
