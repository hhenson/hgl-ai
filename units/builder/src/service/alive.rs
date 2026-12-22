//! Each builder's sign of life. Placement gives no work to a builder without one.
//! Its age is by the hub's own times alone, that of its write and that of the reader's
//! own mark, so no clock of a builder counts.
use super::*;
use hgl_ai_kit::clock::Time;
use std::time::Duration;

fn name(host: &str) -> String {
    format!("doc.builder.alive.{host}")
}

/// `runs`: whether it can run a build now. One that cannot still answers for its own.
pub(super) async fn beat(h: &dyn Hub, host: &str, holds: Duration, runs: bool) -> Result<()> {
    let sign = json!({"host":host,"holds_secs":holds.as_secs(),"runs":runs});
    owner::replace(h, &name(host), sign).await?;
    Ok(())
}

/// The hub's time now, from a write by the builder of `here`.
pub(super) async fn hub_now(h: &dyn Hub, here: &str) -> Result<Time> {
    let mark = format!("doc.builder.mark.{here}");
    owner::replace(h, &mark, json!({"host":here})).await?;
    Ok(h.doc_get(&mark).await?.context("lost own mark")?.created)
}

/// What a builder's last sign of life says.
#[derive(Debug)]
pub(super) struct Seen {
    last: Option<Time>,
    /// Its sign still holds, so it takes requests for what it has.
    pub answers: bool,
    /// It can run a build too.
    pub runs: bool,
}

impl Seen {
    /// Why the builder of `host` takes no work.
    pub(super) fn reason(&self, host: &str) -> String {
        match self.last {
            None => format!("builder {host} is away: it never started"),
            Some(_) if self.answers => {
                format!("builder {host} is away: its executor is not connected")
            }
            Some(last) => format!("builder {host} is away: last seen {}", utc_stamp(last)),
        }
    }
}

/// The builder of `host` at `now`, a time of the hub. Its sign holds for as long as it
/// says.
pub(super) async fn seen(h: &dyn Hub, host: &str, now: Time) -> Result<Seen> {
    let Some(sign) = h.doc_get(&name(host)).await? else {
        return Ok(Seen {
            last: None,
            answers: false,
            runs: false,
        });
    };
    let holds = Duration::from_secs(sign.value["holds_secs"].as_u64().unwrap_or(0));
    let answers = now < sign.created + holds.min(crate::waits::MOST_ALIVE_FOR);
    Ok(Seen {
        last: Some(sign.created),
        answers,
        runs: answers && sign.value["runs"] == true,
    })
}

impl Worker {
    /// Whether this builder's requests are taken: from the start of their consumer until
    /// just before its stop. Only then does it give signs of life.
    pub fn admit(&self, open: bool) {
        self.admits.send_replace(open);
    }

    async fn beat(&self, h: &dyn Hub) -> Result<()> {
        let cfg = &self.lane.cfg;
        if h.host().is_some() {
            let holds = cfg.waits.get().alive_for;
            beat(h, &cfg.host, holds, self.lane.available()).await?;
        }
        Ok(())
    }

    pub(super) async fn beats(&self, h: &dyn Hub) {
        let clock = h.clock();
        let waits = &self.lane.cfg.waits;
        let mut changes = waits.changes();
        let mut open = self.admits.subscribe();
        let mut executor = self.lane.connection_changes();
        loop {
            let _ = open.wait_for(|open| *open).await;
            if let Err(error) = self.beat(h).await {
                tracing::warn!(%error, "cannot give a sign of life");
            }
            let due = clock.now() + waits.get().alive_every;
            let connection = async {
                let changed = match &mut executor {
                    Some(up) => up.changed().await.is_ok(),
                    None => false,
                };
                if !changed {
                    std::future::pending::<()>().await;
                }
            };
            // A change gives a sign at once: the last one may not hold until a later beat,
            // or says what is no longer so.
            tokio::select! {
                () = clock.until(due) => {}
                _ = changes.changed() => {}
                _ = open.changed() => {}
                () = connection => {}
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
        let seen = seen(h, &host, hub_now(h, &self.lane.cfg.host).await?).await?;
        Ok((!seen.answers).then(|| seen.reason(&host)))
    }
}
