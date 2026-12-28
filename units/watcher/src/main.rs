use std::sync::Arc;

use anyhow::Result;
use hgl_ai_kit::{Check, UtcClock, command, hub::nats::NatsHub, settings};
use hgl_ai_watcher::{command as cmd, service, way};

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
}

#[derive(serde::Deserialize)]
struct Reader {
    hub: Option<settings::HubSettings>,
}

fn reader(ctx: &command::Ctx) -> Result<settings::HubSettings> {
    let path = ctx.host_file()?;
    let own: Reader = settings::load_from(&path, "watcher")?;
    Ok(match own.hub {
        Some(hub) => hub,
        None => settings::load_from(&path, "hub")?,
    })
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

struct WatcherCmd;

impl command::Command for WatcherCmd {
    fn unit(&self) -> &str {
        "watcher"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn checks(&self, ctx: &command::Ctx) -> Vec<Check> {
        let checks = runtime().and_then(|rt| {
            rt.block_on(async {
                let hub = command::hub(ctx, || reader(ctx)).await?;
                Ok(service::health_checks(hub.as_ref()).await)
            })
        });
        checks.unwrap_or_else(|e| {
            let fix = "check [watcher.hub] or [hub] in the host file, and that the hub runs";
            vec![Check::fail("hub", format!("{e:#}"), fix)]
        })
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        let raw: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        if raw.as_slice() == ["watcher"] {
            return Err(command::Usage(cmd::USAGE.into()).into());
        }
        let args = raw.strip_prefix(&["watcher"]).unwrap_or(&raw);
        let order = match args {
            ["override", ..] if ctx.request.is_some() => {
                return Err(command::Usage("override takes no --request".into()).into());
            }
            ["override"] => return Ok(way::list()),
            ["override", rest @ ..] => Some(way::parse(rest)?),
            _ => None,
        };
        let action = match order {
            Some(_) => None,
            None => {
                if ctx.request.is_some() {
                    return Err(command::Usage("watcher takes no --request".into()).into());
                }
                Some(cmd::parse(args)?)
            }
        };
        runtime()?.block_on(async {
            if let Some(order) = order {
                let path = ctx.host_file()?;
                let cfg: settings::HubSettings = settings::load_from(&path, "hub")?;
                let cred = cfg.credential_path()?;
                let hub = NatsHub::connect(&cfg.url, &cred, Arc::new(UtcClock)).await?;
                return order.send(&hub).await;
            }
            match action.expect("action parsed") {
                cmd::Action::Check => {
                    let hub = command::hub(ctx, || reader(ctx)).await?;
                    cmd::run_check(hub.as_ref()).await
                }
                cmd::Action::Serve => {
                    let path = ctx.host_file()?;
                    let cfg = settings::load_from::<Settings>(&path, "watcher")?.hub;
                    let cred = cfg.credential_path()?;
                    let hub = NatsHub::connect(&cfg.url, &cred, Arc::new(UtcClock)).await?;
                    service::start(Arc::new(hub)).await?.join().await?;
                    Ok(command::Done::new(serde_json::Value::Null, ""))
                }
            }
        })
    }
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(health) = cmd::grouped_health(&args) else {
        return command::main(&WatcherCmd);
    };
    hgl_ai_kit::log::init("warn");
    let code = command::run_parsed(
        &WatcherCmd,
        &args,
        Ok(health),
        &mut std::io::empty(),
        &mut command::stdout(),
        &mut std::io::stderr(),
    );
    std::process::ExitCode::from(u8::try_from(code).unwrap_or(1))
}
