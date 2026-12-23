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
        // A person's command and the service go with `[rules.hub]`. A command in a control
        // seat's turn goes by the turn's relay, where there may be no host file.
        let settings = || -> Result<settings::HubSettings> {
            Ok(settings::load_from::<Settings>(&ctx.host_file()?, "rules")?.hub)
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                if ctx.args.is_empty() || ctx.args == ["serve"] {
                    let cfg = settings()?;
                    let clock = Arc::new(UtcClock);
                    let hub = NatsHub::connect(&cfg.url, &cfg.credential_path()?, clock).await?;
                    hgl_ai_rules::start(Arc::new(hub)).await?.join().await?;
                    return Ok(command::Done::new(serde_json::Value::Null, ""));
                }
                let hub = command::hub(ctx, settings).await?;
                hgl_ai_rules::command::run(hub.as_ref(), &ctx.args, ctx.request.as_ref()).await
            })
    }
}
fn main() -> std::process::ExitCode {
    command::main(&Rules)
}
