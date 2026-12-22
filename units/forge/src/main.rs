use hgl_ai_forge::adaptor::{Receiver, Settings};
use hgl_ai_kit::{UtcClock, hub::nats::NatsHub, settings};
use std::sync::Arc;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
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
