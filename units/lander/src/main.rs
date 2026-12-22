//! Read-only land pending. The service and override entry points remain closed.
use anyhow::{Result, bail, ensure};
use hgl_ai_kit::{UtcClock, command, hub, hub::nats::NatsHub, settings};
use hgl_ai_lander::queue::{PendingLandAsk, read_pending};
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
        ensure!(ctx.request.is_none(), "pending takes no request");
        let repo = match ctx.args.as_slice() {
            [cmd] if cmd == "pending" => None,
            [cmd, repo] if cmd == "pending" && !repo.starts_with('-') && hub::is_repo(repo) => {
                Some(repo.as_str())
            }
            _ => bail!("expected land pending [REPO]"),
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
