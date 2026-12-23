use std::sync::Arc;

use anyhow::Result;
use hgl_ai_kit::{UtcClock, command, hub::nats::NatsHub, settings};
use hgl_ai_notifier::{sender, service, settings::Live, way};

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
}

struct Notifier;

impl command::Command for Notifier {
    fn unit(&self) -> &str {
        "notifier"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        let args = args.strip_prefix(&["notifier"]).unwrap_or(&args);
        // A way out is read whole before the hub is reached, and its list needs no hub.
        let order = match args {
            ["override", ..] if ctx.request.is_some() => {
                return Err(command::Usage("override takes no --request".into()).into());
            }
            ["override"] => return Ok(way::list()),
            ["override", rest @ ..] => Some(way::parse(rest)?),
            [] | ["serve"] => None,
            _ => {
                let text = "usage: hgl-ai notifier serve | health | override";
                return Err(command::Usage(text.into()).into());
            }
        };
        let path = ctx.host_file()?;
        // The hub takes an override from the operator alone, so it goes with the caller's
        // own `[hub]`; the service has `[notifier.hub]`.
        let cfg: settings::HubSettings = match order {
            Some(_) => settings::load_from(&path, "hub")?,
            None => settings::load_from::<Settings>(&path, "notifier")?.hub,
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let hub =
                    NatsHub::connect(&cfg.url, &cfg.credential_path()?, Arc::new(UtcClock)).await?;
                if let Some(order) = order {
                    return order.send(&hub).await;
                }
                let live = Arc::new(Live::at(path));
                let (running, sender) =
                    service::start(Arc::new(hub), live, sender::channels()).await?;
                tokio::select! {
                    done = running.join() => done?,
                    () = sender.run() => anyhow::bail!("the sender ended"),
                }
                Ok(command::Done::new(serde_json::Value::Null, ""))
            })
    }
}

fn main() -> std::process::ExitCode {
    command::main(&Notifier)
}
