//! A bridge that starts beside the one it replaces (hgl-ai#4952). The kit has it
//! up and healthy, and until it has `bridge.lock` it does nothing else.
use super::*;
use kit::{Check, Ctx, Unit, standby::FileLock};

struct Standby {
    shown: tuning::Shown,
    programs: program::Programs,
}

#[async_trait::async_trait]
impl Unit for Standby {
    async fn checks(&self, _: &Ctx) -> Vec<Check> {
        let mut checks = vec![self.shown.check(), self.programs.check()];
        checks.extend(self.programs.formatter().await);
        checks
    }
}

/// Take `bridge.lock`, as a standby while another bridge has it. `None`: stopped first.
pub(super) async fn lock(
    hub: &Arc<dyn Hub>,
    opts: &Options,
    boot: &service::Boot,
    mut stop: impl Future<Output = ()> + Unpin,
) -> Result<Option<FileLock>> {
    let path = opts.data_dir.join("bridge.lock");
    let waiting = match kit::standby::post(&opts.data_dir, "bridge")? {
        kit::standby::Post::Serving(lock) => return Ok(Some(mark_taken(lock, &path)?)),
        kit::standby::Post::Standby(waiting) => waiting,
    };
    tracing::info!("standby: another bridge has bridge.lock");
    service::check_identity(&**hub, &opts.host)?;
    let shown = tuning::Shown::default();
    shown.set(opts.tuning, None);
    let link = outage::Link::new(hub.clone(), shown.clone()).standby();
    let unit = Standby {
        shown,
        programs: program::Programs::of(opts),
    };
    let (_open, ready) = tokio::sync::watch::channel(false);
    let service = service::of_kit(Arc::new(link), boot, &opts.host).standby(ready);
    let mut running = tokio::select! {
        biased;
        () = &mut stop => return Ok(None),
        started = service.start(unit) => started?,
    };
    let lock = tokio::select! {
        biased;
        () = &mut stop => {
            // Not once it is idle: that waits for a reply and for the hub's last pull.
            running.stop_unless(std::future::ready(())).await;
            return Ok(None);
        }
        lock = waiting.taken() => mark_taken(lock?, &path)?,
        // The service's end closes its status channel, which ends this wait.
        _ = running.wait(|_| false) => {
            running.join().await.context("the standby stopped")?;
            anyhow::bail!("the standby stopped")
        }
    };
    // A stop that came with the takeover must not wait for a change in the service's status.
    if futures::FutureExt::now_or_never(&mut stop).is_some() {
        running.stop_unless(std::future::ready(())).await;
        return Ok(None);
    }
    // The next service of this process starts once this one is idle, or a stop ends both.
    match running.stop_unless(&mut stop).await {
        Some(ended) => ended?,
        None => return Ok(None),
    }
    tracing::info!("the other bridge has ended: starting");
    Ok(Some(lock))
}

/// Keep the bridge's diagnostic file content while the kit holds its lock.
fn mark_taken(lock: FileLock, path: &std::path::Path) -> std::io::Result<FileLock> {
    std::fs::write(path, format!("{}\n", std::process::id()))?;
    Ok(lock)
}
