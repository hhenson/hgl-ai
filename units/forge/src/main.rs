use hgl_ai_forge::adaptor::{Receiver, Settings};
use hgl_ai_forge::command::Issues;
use hgl_ai_kit::{UtcClock, hub::nats::NatsHub, settings};
use std::process::{ExitCode, Termination as _};
use std::sync::Arc;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // Git runs this program as a hook of the forge's repositories. It has a
    // hub identity of its own and no API token there.
    if let Some((first, rest)) = args.split_first()
        && first == "receive"
    {
        return hgl_ai_forge::receiver::run(rest).report();
    }
    // The front passes its group word on, also after `help`.
    if args.iter().take(2).any(|arg| arg == "issues") {
        return hgl_ai_kit::command::main(&Issues);
    }
    if args.iter().take(2).any(|arg| arg == "forge") {
        return hgl_ai_forge::way::main();
    }
    adaptor().report()
}

#[tokio::main(flavor = "current_thread")]
async fn adaptor() -> anyhow::Result<()> {
    hgl_ai_kit::log::init("warn");
    let file = settings::default_path()?;
    let cfg: Settings = settings::load_from(&file, "forge")?;
    let hub = NatsHub::connect(
        &cfg.hub.url,
        &cfg.hub.credential_path()?,
        Arc::new(UtcClock),
    )
    .await?;
    let receiver = Receiver::bind(&cfg, Some(file), Arc::new(hub)).await?;
    receiver.run().await
}
