//! An adaptor that starts while another one has the webhook address (hgl-ai#7291). It is up
//! and healthy, and until the address is free it takes no webhook, event or request but
//! health. What it can read beside the other one, it reads first.
use super::missed::Which;
use super::{Ingress, Settings, decisions, figures::Source, landings, receipts, tiers};
use futures::StreamExt;
use hgl_ai_kit::{Check, Ctx, Deliveries, Delivery, Service, Unit};
use serde::Deserialize;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const HEALTH: &str = "req.forge.health";

/// `[forge.standby]` of the host file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Figures {
    /// The address is tried again after this.
    pub look_again_ms: u32,
    /// A request that a standby was given comes again after this.
    pub return_after_s: u32,
    /// At a stop, the webhooks that are being answered have this long to end.
    pub drain_s: u32,
}

impl Default for Figures {
    fn default() -> Self {
        Self {
            look_again_ms: 200,
            return_after_s: 1,
            drain_s: 10,
        }
    }
}

impl Figures {
    pub(super) fn valid(self) -> crate::Result<Self> {
        let look = (1..=60_000).contains(&self.look_again_ms);
        let back = (1..=300).contains(&self.return_after_s);
        if look && back && (1..=60).contains(&self.drain_s) {
            return Ok(self);
        }
        Err(crate::invalid(
            "[forge.standby] takes look_again_ms from 1 to 60000, return_after_s from 1 to 300 \
             and drain_s from 1 to 60",
        ))
    }
}

pub(super) fn source(cfg: &Settings, file: Option<PathBuf>) -> crate::Result<Source<Figures>> {
    let first = cfg.standby.valid()?;
    Ok(Source::new(first, file, |cfg| cfg.standby.valid()))
}

struct Standby {
    ingress: Arc<Ingress>,
    /// All that it reads beside the other adaptor is read.
    read: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl Unit for Standby {
    async fn checks(&self, _: &Ctx) -> Vec<Check> {
        vec![
            self.state(),
            self.figures(),
            self.ingress.rules.check(&self.ingress.subscriptions),
        ]
    }
}

impl Standby {
    /// It fails until the other adaptor can be stopped without a long wait for this one.
    fn state(&self) -> Check {
        const NAME: &str = "standby";
        if self.read.load(Ordering::Relaxed) {
            return Check::ok(NAME, "no work until the webhook address is free");
        }
        let of = &self.ingress;
        let reading = (of.tiers.reading())
            .or_else(|| of.landings.reading())
            .or_else(|| of.decisions.reading())
            .or_else(|| of.receipts.reading());
        Check::fail(
            NAME,
            reading.unwrap_or_else(|| "looks for events that no start has read".into()),
            "wait: this is no fault, and the adaptor that has the address works on",
        )
    }

    fn figures(&self) -> Check {
        const NAME: &str = "standby-settings";
        let (figures, wrong) = self.ingress.standby.now();
        let Figures {
            look_again_ms,
            return_after_s,
            drain_s,
        } = figures;
        let shown = format!(
            "look_again_ms {look_again_ms}, return_after_s {return_after_s}, drain_s {drain_s}"
        );
        match wrong {
            None => Check::ok(NAME, shown),
            Some(why) => Check::warn(
                NAME,
                format!("{shown}, as last read: {why}"),
                "correct [forge.standby] in the host file",
            ),
        }
    }
}

/// What `bind` gives, as a standby while the address is in use. `service` is the standby's.
/// None: stopped first.
pub(super) async fn bound<L>(
    ingress: &Arc<Ingress>,
    service: Service,
    mut bind: impl AsyncFnMut() -> std::io::Result<L>,
    mut stop: Pin<&mut impl Future<Output = ()>>,
) -> anyhow::Result<Option<L>> {
    if let Some(listener) = free(bind().await)? {
        return Ok(Some(listener));
    }
    tracing::info!("standby: the webhook address is in use");
    let read = Arc::new(AtomicBool::new(false));
    let unit = Standby {
        ingress: ingress.clone(),
        read: read.clone(),
    };
    let mut running = tokio::select! {
        biased;
        () = &mut stop => return Ok(None),
        started = service.start(unit) => started?,
    };
    let taken = async {
        catch_up(ingress).await?;
        read.store(true, Ordering::Relaxed);
        let clock = ingress.hub.clock();
        loop {
            if let Some(listener) = free(bind().await)? {
                return anyhow::Ok(listener);
            }
            let again = Duration::from_millis(ingress.standby.now().0.look_again_ms.into());
            clock.until(clock.now() + again).await;
        }
    };
    let listener = tokio::select! {
        biased;
        () = &mut stop => {
            // Not once it is idle: that waits for a reply and for the hub's last pull.
            running.stop_unless(std::future::ready(())).await;
            return Ok(None);
        }
        taken = taken => taken?,
        // The service's end closes its status channel, which ends this wait.
        _ = running.wait(|_| false) => {
            running.join().await?;
            anyhow::bail!("the standby stopped")
        }
    };
    // The next service of this process starts once this one is idle, or a stop ends both.
    match running.stop_unless(stop).await {
        Some(ended) => ended?,
        None => return Ok(None),
    }
    tracing::info!("the webhook address is free: starting");
    Ok(Some(listener))
}

/// None: another one has the address.
fn free<L>(bound: std::io::Result<L>) -> std::io::Result<Option<L>> {
    match bound {
        Ok(listener) => Ok(Some(listener)),
        Err(error) if error.kind() == ErrorKind::AddrInUse => Ok(None),
        Err(error) => Err(error),
    }
}

/// The kinds of event that no start has read: all of EVT, which can take many minutes.
async fn catch_up(ingress: &Ingress) -> crate::Result<()> {
    tiers::catch_up(ingress, Which::New).await?;
    landings::catch_up(ingress, Which::New).await?;
    decisions::catch_up(ingress, Which::New).await?;
    receipts::catch_up(ingress, Which::New).await
}

/// Both adaptors read one consumer, so either can be given a request. A standby gives back
/// all but health, for the other one or for itself later.
pub(super) fn only_health(ingress: Arc<Ingress>, given: Deliveries) -> Deliveries {
    let mine = given.filter_map(move |given| {
        let ingress = ingress.clone();
        async move {
            let health = |d: &Delivery| matches!(&d.message, Ok(m) if m.env.kind == HEALTH);
            let d = match given {
                Ok(d) if !health(&d) => d,
                mine => return Some(mine),
            };
            let after = Duration::from_secs(ingress.standby.now().0.return_after_s.into());
            // One that is not returned comes again after the hub's own wait.
            if let Err(error) = d.nak(after).await {
                tracing::warn!(%error, subject = %d.subject, "cannot return a request");
            }
            None
        }
    });
    mine.boxed()
}
