use std::sync::Arc;

use anyhow::Result;
use hgl_ai_kit::{Check, UtcClock, command, hub::nats::NatsHub, settings};
use hgl_ai_owner::{
    command::{Cmd, parse, read},
    service,
    settings::Live,
    way,
};

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
}

struct Owner;

impl command::Command for Owner {
    fn unit(&self) -> &str {
        "owner"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn checks(&self, ctx: &command::Ctx) -> Vec<Check> {
        match ctx.host_file() {
            Ok(path) => vec![Live::at(&path).check()],
            Err(e) => vec![Check::fail(
                "settings",
                format!("{e:#}"),
                "see the host file's path",
            )],
        }
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        if ctx.request.is_some() {
            return Err(command::Usage("hgl-ai thread takes no --request".into()).into());
        }
        // The arguments are read whole before the hub is reached.
        let cmd = parse(&args)?;
        if cmd == Cmd::Ways {
            return Ok(way::list());
        }
        // The front gives the kit `thread health`, which it does not know as `health`.
        if cmd == Cmd::Health {
            let checks = self.checks(ctx);
            let lines: String = checks.iter().map(|c| c.line() + "\n").collect();
            let value = hgl_ai_kit::way::health(self.unit(), self.version(), &checks);
            return Ok(command::Done::new(value, lines));
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                if cmd == Cmd::Serve {
                    let path = ctx.host_file()?;
                    let cfg = settings::load_from::<Settings>(&path, "owner")?.hub;
                    let clock = Arc::new(UtcClock);
                    let hub = NatsHub::connect(&cfg.url, &cfg.credential_path()?, clock).await?;
                    let live = Arc::new(Live::at(&path));
                    service::start(Arc::new(hub), live).await?.join().await?;
                    return Ok(command::Done::new(serde_json::Value::Null, ""));
                }
                // A person's command goes with the caller's own `[hub]`, and one in a control
                // seat's turn by the turn's relay, where there may be no host file.
                let hub = command::hub(ctx, || Ok(settings::load_from(&ctx.host_file()?, "hub")?))
                    .await?;
                let live = ctx
                    .host_file()
                    .map_or_else(|_| Live::default(), |p| Live::at(&p));
                match cmd {
                    Cmd::Order(order) => {
                        order.send(hub.as_ref(), live.refresh().answer_wait()).await
                    }
                    cmd => read(hub.as_ref(), &cmd).await,
                }
            })
    }
}

fn main() -> std::process::ExitCode {
    command::main(&Owner)
}
