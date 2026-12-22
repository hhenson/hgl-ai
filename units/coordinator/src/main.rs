use anyhow::Result;
use hgl_ai_coordinator::{Dispatch, Notes, Settings, Worker};
use hgl_ai_kit::{Draft, Hub, Service, UtcClock, hub::nats::NatsHub, settings};
use std::sync::Arc;

struct WorkerNotes;

#[async_trait::async_trait]
impl Notes for WorkerNotes {
    fn addressed_to(&self, worker: &Worker, recipient: Option<&str>) -> bool {
        recipient == Some(worker.address().as_str())
    }

    async fn send(&self, hub: &dyn Hub, worker: &Worker, note: Draft) -> Result<()> {
        // seat-parts.v1, key-token.v1. No fallback to a legacy seat name.
        hub.send_note(&worker.address(), note).await?;
        Ok(())
    }
}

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
        landing: toml::from_str(&std::fs::read_to_string(config.landing)?)?,
        bind_seconds: config.bind_seconds,
        notes: Arc::new(WorkerNotes),
    };
    dispatch.start(service).await?.join().await?;
    Ok(())
}
