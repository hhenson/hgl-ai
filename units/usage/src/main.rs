use anyhow::Result;
use hgl_ai_kit::{UtcClock, command, hub::nats::NatsHub, settings};
use hgl_ai_usage::{seat, way};
use std::{num::NonZeroUsize, sync::Arc};

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
    /// How many days `doc.usage.seat` shows.
    #[serde(default = "seat_days")]
    seat_days: NonZeroUsize,
}

fn seat_days() -> NonZeroUsize {
    seat::DAYS
}

struct Usage;

impl command::Command for Usage {
    fn unit(&self) -> &str {
        "usage"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        // Before the settings are read: the group word alone needs none.
        let serve = hgl_ai_usage::command::serves(&ctx.args)?;
        let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        let args = args.strip_prefix(&["usage"]).unwrap_or(&args);
        // A way out is read whole before the hub is reached, and its list needs no hub.
        let order = match args {
            ["override", ..] if ctx.request.is_some() => {
                return Err(command::Usage("override takes no --request".into()).into());
            }
            ["override"] => return Ok(way::list()),
            ["override", rest @ ..] => Some(way::parse(rest)?),
            _ => None,
        };
        let parsed = if serve || order.is_some() {
            None
        } else {
            Some(hgl_ai_usage::command::parse(&ctx.args)?)
        };
        let path = ctx.host_file()?;
        // The hub takes an override from the operator alone, so it goes with the caller's
        // own `[hub]`. All else is the unit's, with `[usage.hub]`.
        let Settings {
            hub: cfg,
            seat_days,
        } = if order.is_some() {
            Settings {
                hub: settings::load_from(&path, "hub")?,
                seat_days: seat_days(),
            }
        } else {
            settings::load_from(&path, "usage")?
        };
        // More could outgrow a document of the hub.
        anyhow::ensure!(seat_days.get() <= 366, "[usage] seat_days is over 366");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let hub =
                    NatsHub::connect(&cfg.url, &cfg.credential_path()?, Arc::new(UtcClock)).await?;
                if let Some(order) = order {
                    return order.send(&hub).await;
                }
                if serve {
                    hgl_ai_usage::start_with(Arc::new(hub), seat_days)
                        .await?
                        .join()
                        .await?;
                    return Ok(command::Done::new(serde_json::Value::Null, ""));
                }
                if let Some(parsed) = parsed {
                    return parsed.run(&hub).await;
                }
                hgl_ai_usage::command::run(&hub, &ctx.args).await
            })
    }
}

fn main() -> std::process::ExitCode {
    command::main(&Usage)
}
