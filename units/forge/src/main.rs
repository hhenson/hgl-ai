use hgl_ai_forge::adaptor::{Receiver, Settings};
use hgl_ai_kit::{UtcClock, hub::nats::NatsHub, settings};
use std::sync::Arc;

fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // Git runs this program as a hook of the forge's repositories. It has a
    // hub identity of its own and no API token there.
    if let Some((first, rest)) = args.split_first()
        && first == "receive"
    {
        return hgl_ai_forge::receiver::run(rest);
    }
    adaptor()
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
