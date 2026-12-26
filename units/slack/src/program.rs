//! The unit's CLI program (`hgl-ai slack serve | run | health | override`).
//! Moved from v2's `crates/hgl-ai/src/cmd/slack.rs` and adapted to v3's kit.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use hgl_ai_kit::{
    Answer, Check, Draft, Hub, Reply, UtcClock, command, hub::nats::NatsHub, settings,
};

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

    fn checks(&self, ctx: &command::Ctx) -> Vec<Check> {
        match live_checks(ctx) {
            Ok(checks) => checks,
            Err(error) => vec![Check::fail(
                "slack",
                error.to_string(),
                "check the Slack settings and the operator hub connection",
            )],
        }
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
                let gate = runner.quiesce.clone();
                let mut result = None;
                let stopped = async { result = Some(running.join().await) };
                if hgl_ai_kit::service::until_stopped(&gate, runner.run(), stopped)
                    .await
                    .is_some()
                {
                    anyhow::bail!("the Slack adapter ended");
                }
                result.expect("service ended before adapter shutdown")?;
                Ok(command::Done::new(serde_json::Value::Null, ""))
            })
    }
}

fn live_checks(ctx: &command::Ctx) -> Result<Vec<Check>> {
    let path = ctx.host_file()?;
    load_host(&path)?;
    let hub_cfg: settings::HubSettings = settings::load_from(&path, "hub")?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let hub = NatsHub::connect(
                &hub_cfg.url,
                &hub_cfg.credential_path()?,
                Arc::new(UtcClock),
            )
            .await?;
            let request = Draft::new("req.slack.health", serde_json::json!({}));
            let until = hub.clock().now() + chrono::Duration::seconds(10);
            let Answer::Reply(reply) = hub.request(request, until).await? else {
                anyhow::bail!("the Slack service did not answer");
            };
            let (_, reply) = Reply::of(&reply.body).context("invalid Slack health reply")?;
            let value = reply.value.context("Slack health reply has no checks")?;
            let mut checks: Vec<Check> = serde_json::from_value(value["checks"].clone())?;
            let connection = checks
                .iter_mut()
                .find(|check| check.name == "slack")
                .context("Slack health reply has no connection check")?;
            if connection.level != hgl_ai_kit::Level::Ok {
                connection.level = hgl_ai_kit::Level::Fail;
            }
            Ok(checks)
        })
}
