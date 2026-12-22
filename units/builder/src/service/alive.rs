//! Each builder's sign of life. Placement gives no work to a builder without one.
//! Its age is by the hub's own time of the write, so the clock of a peer does not count.
use super::*;
use crate::placement::BuilderRecord;
use hgl_ai_kit::clock::Time;
use std::time::Duration;

fn name(host: &str) -> String {
    format!("doc.builder.alive.{host}")
}

pub(super) async fn beat(h: &dyn Hub, host: &str, holds: Duration) -> Result<()> {
    let sign = json!({"host":host,"holds_secs":holds.as_secs()});
    owner::replace(h, &name(host), sign).await?;
    Ok(())
}

/// When `host` was last seen, and whether that still holds: for as long as its sign says.
pub(super) async fn seen(h: &dyn Hub, host: &str) -> Result<(Option<Time>, bool)> {
    let Some(sign) = h.doc_get(&name(host)).await? else {
        return Ok((None, false));
    };
    let holds = Duration::from_secs(sign.value["holds_secs"].as_u64().unwrap_or(0));
    let end = sign.created + holds.min(crate::waits::MOST_ALIVE_FOR);
    Ok((Some(sign.created), h.clock().now() < end))
}

fn away(host: &str, last: &str) -> String {
    match last {
        "" => format!("builder {host} is away: it never started"),
        last => format!("builder {host} is away: last seen {last}"),
    }
}

/// Why the builders of `rows`, all without a sign of life, take no work.
pub(super) fn reason(rows: &[BuilderRecord]) -> String {
    let all: Vec<_> = rows.iter().map(|r| away(&r.label, &r.updated_at)).collect();
    all.join("; ")
}

impl Worker {
    /// A builder whose executor is not available gives no sign of life: it can run nothing.
    pub(super) async fn beat(&self, h: &dyn Hub) -> Result<()> {
        if h.host().is_some() && self.lane.available() {
            let cfg = &self.lane.cfg;
            beat(h, &cfg.host, cfg.waits.get().alive_for).await?;
        }
        Ok(())
    }

    pub(super) async fn beats(&self, h: &dyn Hub) {
        let clock = h.clock();
        let waits = &self.lane.cfg.waits;
        let mut changes = waits.changes();
        loop {
            let due = clock.now() + waits.get().alive_every;
            // A change gives a sign at once: the last one may not hold until a later beat.
            tokio::select! {
                () = clock.until(due) => {}
                _ = changes.changed() => {}
            }
            if let Err(error) = self.beat(h).await {
                tracing::warn!(%error, "cannot give a sign of life");
            }
        }
    }

    pub(super) async fn owner_here(&self, h: &dyn Hub, m: &Message) -> Result<()> {
        match self.owner_away(h, field(&m.body, "id")?).await? {
            Some(reason) => bail!(reason),
            None => Ok(()),
        }
    }

    /// Why the builder that has the build `id` cannot answer for it, if it is away.
    pub(super) async fn owner_away(&self, h: &dyn Hub, id: &str) -> Result<Option<String>> {
        let host = saved_host(h, id, true).await?;
        if h.host().is_none() || host == self.lane.cfg.host {
            return Ok(None);
        }
        let (last, alive) = seen(h, &host).await?;
        Ok((!alive).then(|| away(&host, &last.map(utc_stamp).unwrap_or_default())))
    }
}
