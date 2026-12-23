use std::{
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Context, Result};
use hgl_ai_console::{service, settings::Live, signin, way};
use hgl_ai_kit::{UtcClock, command, hub::nats::NatsHub, settings};

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
}

struct Console;

/// `passkeys` lists the devices that can sign in, `passkeys remove ID` takes one off. It
/// needs no hub, and the service that runs no restart. It runs as the service's login, or
/// as root, with the service's host file.
fn passkeys(path: PathBuf, args: &[&str]) -> Result<command::Done> {
    let dir = (Live::at(path).now().sign_in.dir)
        .context("set dir in [console.sign_in] of the host file")?;
    let (value, rows) = match args {
        [] => {
            let all = signin::passkeys(&dir)?;
            (serde_json::to_value(&all)?, all)
        }
        ["remove", id] => {
            let gone = signin::remove_passkey(&dir, id)?;
            (serde_json::to_value(&gone)?, vec![gone])
        }
        _ => {
            return Err(command::Usage("usage: hgl-ai console passkeys [remove ID]".into()).into());
        }
    };
    let text = rows.iter().map(|p| {
        let used = p.last_used.as_deref().unwrap_or("never");
        let gone = if args.is_empty() { "" } else { "removed " };
        format!(
            "{gone}{}  {}  added {}  last used {used}\n",
            p.id, p.user, p.added_at
        )
    });
    Ok(command::Done::new(value, text.collect::<String>()))
}

impl command::Command for Console {
    fn unit(&self) -> &str {
        "console"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        let args = args.strip_prefix(&["console"]).unwrap_or(&args);
        // A way out is read whole before the hub is reached, and its list needs no hub.
        let order = match args {
            [word @ ("override" | "passkeys"), ..] if ctx.request.is_some() => {
                return Err(command::Usage(format!("{word} takes no --request")).into());
            }
            ["passkeys", rest @ ..] => return passkeys(ctx.host_file()?, rest),
            ["override"] => return Ok(way::list()),
            ["override", rest @ ..] => Some(way::parse(rest)?),
            [] | ["serve"] => None,
            _ => {
                let text = "usage: hgl-ai console serve | health | passkeys | override";
                return Err(command::Usage(text.into()).into());
            }
        };
        let path = ctx.host_file()?;
        // The hub takes an override from the operator alone, so it goes with the caller's
        // own `[hub]`; the service has `[console.hub]`.
        let cfg: settings::HubSettings = match order {
            Some(_) => settings::load_from(&path, "hub")?,
            None => settings::load_from::<Settings>(&path, "console")?.hub,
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
                let port = (live.now().port).context("set port in [console] of the host file")?;
                let listen = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
                let listener = tokio::net::TcpListener::bind(listen)
                    .await
                    .with_context(|| format!("listening on {listen}"))?;
                let address = listener.local_addr()?;
                println!("the page is at http://{address}/");
                let (running, page) = service::start(Arc::new(hub), live, address).await?;
                tokio::select! {
                    done = running.join() => done?,
                    done = page.run(listener) => {
                        done?;
                        anyhow::bail!("the page ended");
                    }
                }
                Ok(command::Done::new(serde_json::Value::Null, ""))
            })
    }
}

fn main() -> std::process::ExitCode {
    command::main(&Console)
}
