use anyhow::Result;
use hgl_ai_coordinator::{Dispatch, Settings};
use hgl_ai_kit::{Service, UtcClock, hub::nats::NatsHub, settings};
use std::sync::Arc;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let config: Settings = settings::load("coordinator")?;
    anyhow::ensure!(config.bind_seconds > 0, "invalid bind_seconds");
    let hub = NatsHub::connect(
        &config.hub.url,
        &config.hub.credential_path()?,
        Arc::new(UtcClock),
    )
    .await?;
    let service = Service::new("coordinator", env!("CARGO_PKG_VERSION"), Arc::new(hub));
    let dispatch = Dispatch {
        notes: Arc::new(hgl_ai_coordinator::Inbox),
        landing: toml::from_str(&std::fs::read_to_string(config.landing)?)?,
        bind_seconds: config.bind_seconds,
    };
    dispatch.start(service).await?.join().await?;
    Ok(())
}
