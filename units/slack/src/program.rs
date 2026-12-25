//! The unit's CLI program (`hgl-ai slack serve | run | health | override`).
//! Moved from v2's `crates/hgl-ai/src/cmd/slack.rs` and adapted to v3's kit.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use hgl_ai_kit::{UtcClock, command, hub::nats::NatsHub, settings};

use crate::settings::{APP_TOKEN_FILE, BOT_TOKEN_FILE, load_host};
use crate::web::Web;
use crate::{secret, service, way};

/// The `hgl-ai slack` command.
pub struct SlackCmd;

impl command::Command for SlackCmd {
    fn unit(&self) -> &str {
        "slack"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        let args = args.strip_prefix(&["slack"]).unwrap_or(&args);
        let order = match args {
            ["override", ..] if ctx.request.is_some() => {
                return Err(command::Usage("override takes no --request".into()).into());
            }
            ["override"] => return Ok(way::list()),
            ["override", rest @ ..] => Some(way::parse(rest)?),
            [] | ["serve"] | ["run"] => None,
            _ => {
                let text = "usage: hgl-ai slack serve | health | override";
                return Err(command::Usage(text.into()).into());
            }
        };
        let path = ctx.host_file()?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                if let Some(order) = order {
                    let hub_cfg: settings::HubSettings = settings::load_from(&path, "hub")?;
                    let hub = NatsHub::connect(
                        &hub_cfg.url,
                        &hub_cfg.credential_path()?,
                        Arc::new(UtcClock),
                    )
                    .await?;
                    return order.send(&hub).await;
                }
                let (hub_cfg, cfg) = load_host(&path)?;
                let api_base = cfg.api_base.clone().context(
                    "missing [slack] api_base: a deployment value the adapter needs; \
                     add it to [slack] in the host file",
                )?;
                let secret_dir = match &cfg.secret_dir {
                    Some(dir) => settings::expand(dir)?,
                    None => path
                        .parent()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from(".")),
                };
                let app = secret(&secret_dir, APP_TOKEN_FILE, "xapp-")?;
                let bot = secret(&secret_dir, BOT_TOKEN_FILE, "xoxb-")?;
                let web = Web::new(
                    api_base.trim_end_matches('/').into(),
                    cfg.permalink_origins.clone(),
                    app,
                    bot,
                )?;
                let hub = NatsHub::connect(
                    &hub_cfg.url,
                    &hub_cfg.credential_path()?,
                    Arc::new(UtcClock),
                )
                .await?;
                let (running, runner) = service::start(Arc::new(hub), cfg, Some(web)).await?;
                tokio::select! {
                    done = running.join() => done?,
                    () = runner.run() => anyhow::bail!("the Slack adapter ended"),
                }
                Ok(command::Done::new(serde_json::Value::Null, ""))
            })
    }
}
