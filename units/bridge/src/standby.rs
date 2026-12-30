//! A bridge that starts beside the one it replaces (hgl-ai#4952). The kit has it
//! up and healthy, and until it has `bridge.lock` it does nothing else.
use super::*;
use kit::{Check, Ctx, Deliveries, Unit};

const HEALTH: &str = "req.bridge.health";

struct Standby {
    shown: tuning::Shown,
    programs: program::Programs,
}

#[async_trait::async_trait]
impl Unit for Standby {
    async fn checks(&self, _: &Ctx) -> Vec<Check> {
        let mut checks = vec![
            Check::ok("standby", "no work until the other bridge ends"),
            self.shown.check(),
            self.programs.check(),
        ];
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
    if let Some(lock) = FileLock::try_exclusive(&path)? {
        return Ok(Some(lock));
    }
    tracing::info!("standby: another bridge has bridge.lock");
    service::check_identity(&**hub, &opts.host)?;
    let shown = tuning::Shown::default();
    shown.set(opts.tuning, None);
    let link = outage::Link::new(hub.clone(), shown.clone()).standby();
    let unit = Standby {
        shown,
        programs: program::Programs::of(opts),
    };
    let service = service::of_kit(Arc::new(link), boot, &opts.host);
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
        lock = FileLock::wait(path) => lock?,
        // The service's end closes its status channel, which ends this wait.
        _ = running.wait(|_| false) => {
            running.join().await.context("the standby stopped")?;
            anyhow::bail!("the standby stopped")
        }
    };
    // The next service of this process starts once this one is idle, or a stop ends both.
    match running.stop_unless(&mut stop).await {
        Some(ended) => ended?,
        None => return Ok(None),
    }
    tracing::info!("the other bridge has ended: starting");
    Ok(Some(lock))
}

/// Both bridges read one consumer, so either can be given a request. A standby
/// returns all but health, for the other or for itself later.
pub(super) fn health_alone(given: Deliveries, after: std::time::Duration) -> Deliveries {
    let mine = given.filter_map(move |d| async move {
        let d = match d {
            Ok(d) if !d.message.as_ref().is_ok_and(|m| m.env.kind == HEALTH) => d,
            d => return Some(d),
        };
        // One that is not returned comes again after the hub's own wait.
        if let Err(error) = d.nak(after).await {
            tracing::warn!("cannot return the request at {}: {error}", d.place());
        }
        None
    });
    mine.boxed()
}
