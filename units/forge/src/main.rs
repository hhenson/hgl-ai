use hgl_ai_forge::adaptor::{Receiver, Settings};
use hgl_ai_kit::{UtcClock, hub::nats::NatsHub, settings};
use std::sync::Arc;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    hgl_ai_kit::log::init("warn");
    let cfg: Settings = settings::load("forge")?;
    let hub = NatsHub::connect(
        &cfg.hub.url,
        &cfg.hub.credential_path()?,
        Arc::new(UtcClock),
    )
    .await?;
    let receiver = Receiver::bind(&cfg, Arc::new(hub)).await?;
    receiver.run().await
}
