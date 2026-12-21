use anyhow::Result;
use hgl_ai_kit::{UtcClock, command, hub::nats::NatsHub, settings};
use std::sync::Arc;

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
}
struct Rules;
impl command::Command for Rules {
    fn unit(&self) -> &str {
        "rules"
    }
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }
    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        let cfg: Settings = settings::load_from(&ctx.host_file()?, "rules")?;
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
                if ctx.args.is_empty() || ctx.args == ["serve"] {
                    hgl_ai_rules::start(Arc::new(hub)).await?.join().await?;
                    return Ok(command::Done::new(serde_json::Value::Null, ""));
                }
                hgl_ai_rules::command::run(&hub, &ctx.args, ctx.request.as_ref()).await
            })
    }
}
fn main() -> std::process::ExitCode {
    command::main(&Rules)
}
