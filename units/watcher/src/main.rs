use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use hgl_ai_kit::hub::relay::RELAY_ENV;
use hgl_ai_kit::{Check, UtcClock, command, hub::nats::NatsHub, settings};
use hgl_ai_watcher::{Absent, Monitor, Placements, Port, command as cmd, service, way};

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
    #[serde(default)]
    placements: Placements,
}

#[derive(serde::Deserialize)]
struct Reader {
    hub: Option<settings::HubSettings>,
    #[serde(default)]
    placements: Placements,
}

/// `[hub_store]`, which install writes on the hub's host alone.
#[derive(serde::Deserialize)]
struct HubStore {
    /// setting: rights: trusted code or destination
    monitor: Option<SocketAddr>,
}

/// The monitor port of the hub, where the host of this file runs it.
fn monitor(path: &Path) -> Result<Option<Monitor>> {
    let own: HubStore = settings::load_from(path, "hub_store")?;
    Ok(own.monitor.map(Monitor))
}

/// The port for a command, which has no host file where it runs through a relay.
fn store(ctx: &command::Ctx) -> Result<Result<Monitor, Absent>> {
    if relayed(ctx) {
        return Ok(Err(Absent::Relayed));
    }
    Ok(monitor(&ctx.host_file()?)?.ok_or(Absent::Unnamed))
}

fn relayed(ctx: &command::Ctx) -> bool {
    ctx.host_file.is_none() && ctx.env.contains_key(std::ffi::OsStr::new(RELAY_ENV))
}

fn reader(ctx: &command::Ctx) -> Result<settings::HubSettings> {
    let path = ctx.host_file()?;
    let own: Reader = settings::load_from(&path, "watcher")?;
    Ok(match own.hub {
        Some(hub) => hub,
        None => settings::load_from(&path, "hub")?,
    })
}

fn placements(ctx: &command::Ctx) -> Result<Option<Placements>> {
    if relayed(ctx) {
        return Ok(None);
    }
    Ok(Some(
        settings::load_from::<Reader>(&ctx.host_file()?, "watcher")?.placements,
    ))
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
                let store = store(ctx)?;
                let store = store.as_ref().map(|port| port as &dyn Port).map_err(|e| *e);
                let placements = placements(ctx)?;
                Ok(service::health_checks_with(hub.as_ref(), placements.as_ref(), store).await)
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
            ["health"] => return cmd::grouped_health(self, ctx),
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
                    let store = store(ctx)?;
                    let store = store.as_ref().map(|port| port as &dyn Port).map_err(|e| *e);
                    let placements = placements(ctx)?.unwrap_or_default();
                    cmd::run_check_with(hub.as_ref(), &placements, store).await
                }
                cmd::Action::Serve => {
                    let path = ctx.host_file()?;
                    let cfg: Settings = settings::load_from(&path, "watcher")?;
                    let cred = cfg.hub.credential_path()?;
                    let hub = NatsHub::connect(&cfg.hub.url, &cred, Arc::new(UtcClock)).await?;
                    let store = monitor(&path)?.map(|port| Arc::new(port) as Arc<dyn Port>);
                    service::start_with(Arc::new(hub), cfg.placements, store)
                        .await?
                        .join()
                        .await?;
                    Ok(command::Done::new(serde_json::Value::Null, ""))
                }
            }
        })
    }
}

fn main() -> std::process::ExitCode {
    command::main(&WatcherCmd)
}
