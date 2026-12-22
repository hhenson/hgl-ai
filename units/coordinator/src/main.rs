use anyhow::Result;
use hgl_ai_coordinator::{Dispatch, Live, Settings};
use hgl_ai_kit::{Service, UtcClock, hub::nats::NatsHub, settings};
use std::sync::Arc;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let path = settings::default_path()?;
    let config: Settings = settings::load_from(&path, "coordinator")?;
    anyhow::ensure!(config.bind_seconds > 0, "invalid bind_seconds");
    let hub = NatsHub::connect(
        &config.hub.url,
        &config.hub.credential_path()?,
        Arc::new(UtcClock),
    )
    .await?;
    let hub: Arc<dyn hgl_ai_kit::Hub> = Arc::new(hub);
    let service = Service::new("coordinator", env!("CARGO_PKG_VERSION"), hub.clone());
    let dispatch = Dispatch {
        notes: Arc::new(hgl_ai_coordinator::Inbox),
        landing: toml::from_str(&std::fs::read_to_string(config.landing)?)?,
        bind_seconds: config.bind_seconds,
        tuning: Live::at(path),
    };
    let running = dispatch.start(service).await?;
    // Parked rows wake when their task timeline catches up (wake.rs).
    tokio::select! {
        done = running.join() => done?,
        watched = hgl_ai_coordinator::watch(hub) => {
            watched?;
            anyhow::bail!("the wait watch ended");
        }
    }
    Ok(())
}
