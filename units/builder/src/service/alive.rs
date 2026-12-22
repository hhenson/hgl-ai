//! Each builder's sign of life. Placement gives no work to a builder without one.
//! Its age is by the hub's own time of the write, so the clock of a peer does not count.
use super::*;
use crate::placement::BuilderRecord;
use hgl_ai_kit::clock::Time;

pub(super) const BEAT: chrono::Duration = chrono::Duration::seconds(30);
/// Four beats: a slow hub or a short restart does not move work.
pub(super) const EXPIRES: chrono::Duration = chrono::Duration::seconds(120);

fn name(host: &str) -> String {
    format!("doc.builder.alive.{host}")
}

pub(super) async fn beat(h: &dyn Hub, host: &str) -> Result<()> {
    owner::replace(h, &name(host), json!({"host":host})).await?;
    Ok(())
}

/// When `host` was last seen, and whether that still holds.
pub(super) async fn seen(h: &dyn Hub, host: &str) -> Result<(Option<Time>, bool)> {
    let last = h.doc_get(&name(host)).await?.map(|d| d.created);
    let now = h.clock().now();
    Ok((last, last.is_some_and(|t| now - t < EXPIRES)))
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
            beat(h, &self.lane.cfg.host).await?;
        }
        Ok(())
    }

    pub(super) async fn beats(&self, h: &dyn Hub) {
        let clock = h.clock();
        loop {
            clock.until(clock.now() + BEAT).await;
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
