//! Land pending and operator requests. The landing service is separate.
use anyhow::{Result, bail, ensure};
use hgl_ai_kit::{UtcClock, command, hub, hub::nats::NatsHub, settings};
use hgl_ai_lander::{
    overrides,
    queue::{PendingLandAsk, read_pending},
};
use std::sync::Arc;

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
}

struct Land;

impl command::Command for Land {
    fn unit(&self) -> &str {
        "lander"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        let (repo, request) = match ctx.args.as_slice() {
            [cmd, args @ ..] if cmd == "override" => {
                if args.is_empty() && ctx.request.is_none() {
                    return Ok(command::Done::new(
                        serde_json::json!(overrides::WAYS),
                        overrides::WAYS.join("\n"),
                    ));
                }
                (None, Some(overrides::draft(args, ctx.request.as_ref())?))
            }
            [cmd, args @ ..] if cmd == "pending" => {
                ensure!(ctx.request.is_none(), "pending takes no request");
                let repo = match args {
                    [] => None,
                    [repo] if !repo.starts_with('-') && hub::is_repo(repo) => Some(repo.as_str()),
                    _ => bail!("expected land pending [REPO]"),
                };
                (repo, None)
            }
            _ => bail!("expected land pending or override"),
        };
        let cfg: Settings = settings::load_from(&ctx.host_file()?, self.unit())?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let hub = NatsHub::connect(
                    &cfg.hub.url,
                    &cfg.hub.credential_path()?,
                    Arc::new(UtcClock),
                )
                .await?;
                if let Some(draft) = request {
                    return overrides::send(&hub, draft).await;
                }
                let asks = read_pending(&hub, repo).await?;
                let text = if asks.is_empty() {
                    "No open Land asks.".into()
                } else {
                    asks.iter()
                        .map(PendingLandAsk::line)
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                Ok(command::Done::new(serde_json::to_value(asks)?, text))
            })
    }
}

fn main() -> std::process::ExitCode {
    command::main(&Land)
}
