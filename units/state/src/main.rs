use anyhow::Result;
use hgl_ai_kit::{UtcClock, command, hub::nats::NatsHub, settings};
use std::sync::Arc;

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
}
struct State;
impl command::Command for State {
    fn unit(&self) -> &str {
        "state"
    }
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }
    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        // The list of ways needs no hub.
        if let Some(done) = hgl_ai_state::command::ways(&ctx.args) {
            return Ok(done);
        }
        let cfg: Settings = settings::load_from(&ctx.host_file()?, "state")?;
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
                    hgl_ai_state::start(Arc::new(hub)).await?.join().await?;
                    return Ok(command::Done::new(serde_json::Value::Null, ""));
                }
                hgl_ai_state::command::run(&hub, &ctx.args).await
            })
    }
}
fn main() -> std::process::ExitCode {
    command::main(&State)
}
