//! The unit's program: `src/main.rs` runs it as it is here.

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result};
use hgl_ai_kit::{UtcClock, command, hub::nats::NatsHub, settings};

use crate::{service, settings::Live, signin, way};

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
}

/// The unit's commands.
pub struct Console {
    /// Where the look at who can change the host file begins ([`Live::below`]).
    top: PathBuf,
}

impl Console {
    /// The program: each directory on the way to the host file counts, from the root on.
    pub fn from_root() -> Self {
        Self::below(Path::new("/"))
    }

    /// For a test alone, as [`Live::below`]. No argument, setting or variable of the
    /// program leads here.
    #[doc(hidden)]
    pub fn below(top: &Path) -> Self {
        let top = top.to_owned();
        Self { top }
    }
}

/// What the program does with the hub.
enum Task {
    Serve,
    Override(way::Order),
    Sessions(signin::sessions::Ask),
}

/// `passkeys` lists the devices that can sign in, `passkeys remove ID` takes one off. It
/// needs no hub, and the service that runs no restart. It runs as the service's login, or
/// as root, with the service's host file.
fn passkeys(live: &Live, args: &[&str]) -> Result<command::Done> {
    let Some(dir) = live.now().sign_in.dir else {
        // Where others can change the file nothing of it was taken: name that directory.
        live.guarded()?;
        anyhow::bail!("set dir in [console.sign_in] of the host file");
    };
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
        let task = match args {
            [word @ ("override" | "passkeys" | "sessions"), ..] if ctx.request.is_some() => {
                return Err(command::Usage(format!("{word} takes no --request")).into());
            }
            ["passkeys", rest @ ..] => {
                return passkeys(&Live::below(&self.top, ctx.host_file()?), rest);
            }
            ["override"] => return Ok(way::list()),
            ["override", rest @ ..] => Task::Override(way::parse(rest)?),
            ["sessions", rest @ ..] => Task::Sessions(signin::sessions::parse(rest)?),
            [] | ["serve"] => Task::Serve,
            _ => {
                let text = "usage: hgl-ai console serve | health | passkeys [remove ID] \
                    | sessions [--all] | sessions revoke ID | override";
                return Err(command::Usage(text.into()).into());
            }
        };
        let path = ctx.host_file()?;
        // The hub takes an override from the operator alone, so it goes with the caller's
        // own `[hub]`. The service has `[console.hub]`, and the sessions are its documents.
        let cfg: settings::HubSettings = match task {
            Task::Override(_) => settings::load_from(&path, "hub")?,
            Task::Serve | Task::Sessions(_) => {
                settings::load_from::<Settings>(&path, "console")?.hub
            }
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let hub =
                    NatsHub::connect(&cfg.url, &cfg.credential_path()?, Arc::new(UtcClock)).await?;
                let live = Arc::new(Live::below(&self.top, path));
                match task {
                    Task::Override(order) => return order.send(&hub).await,
                    Task::Sessions(ask) => return ask.run(&hub, &live).await,
                    Task::Serve => {}
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::command::{Command as _, Ctx, Usage};

    #[test]
    fn sessions_are_refused_before_the_host_file_is_read() {
        let refused = |args: &[&str], request| {
            let ctx = Ctx {
                args: args.iter().map(|a| (*a).to_owned()).collect(),
                request,
                ..Ctx::default()
            };
            let e = Console::from_root().run(&ctx).unwrap_err();
            assert!(e.is::<Usage>(), "{args:?}: {e}");
            e.to_string()
        };
        let id = "a".repeat(64);
        let request = Some(serde_json::json!({}));
        let said = refused(&["sessions", "revoke", &id], request);
        assert_eq!(said, "sessions takes no --request");
        refused(&["console", "sessions", "revoke", ""], None);
        assert!(refused(&["unknown"], None).contains("sessions revoke ID"));
    }
}
