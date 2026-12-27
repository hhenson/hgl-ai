//! A watch finds unfinished claims, including those written before startup.
//! Only a fresh row, a hub timestamp and a conditional write can transfer one.
use super::*;
use chrono::Duration;
use hgl_ai_kit::{Alive, Time};

pub(super) fn claim(r: &Value) -> (&str, usize) {
    (
        r["host"].as_str().unwrap_or_default(),
        r["claims"].as_array().map_or(0, Vec::len),
    )
}

fn open(name: &str, row: &Value) -> bool {
    if name.starts_with(nightly::PLANS) {
        nightly::open(row)
    } else {
        pending(row)
    }
}

impl Worker {
    pub(super) fn for_run(&self, r: &Value) -> Self {
        Self {
            generation: claim(r).1,
            ..self.clone()
        }
    }

    pub(super) fn claim(&self) -> (&str, usize) {
        (&self.lane.cfg.host, self.generation)
    }

    pub(super) fn current(&self, r: &Value) -> bool {
        self.claim() == claim(r)
    }

    pub(super) async fn watch_claims(&self, h: &dyn Hub) {
        tokio::select! {
            biased;
            _ = self.quieted() => {}
            _ = self.follow_claims(h) => {}
        }
    }

    async fn follow_claims(&self, h: &dyn Hub) {
        let clock = h.clock();
        loop {
            if let Err(e) = self.follow_once(h).await {
                tracing::warn!(%e, "reopening tester claim watches");
            }
            clock.until(clock.now() + Duration::seconds(1)).await;
        }
    }

    async fn follow_once(&self, h: &dyn Hub) -> Result<()> {
        let mut runs = h.doc_watch_all(PREFIX).await?;
        let mut nights = h.doc_watch_all(nightly::PLANS).await?;
        let clock = h.clock();
        let mut waiting = BTreeSet::<String>::new();
        let interval = || {
            let grace = self.lane.figures().peer_grace_seconds;
            Duration::seconds(grace.min(30).into())
        };
        let mut wake = clock.now() + interval();
        loop {
            // Local deadlines only prompt another check. A fast local clock
            // cannot make a claim expire.
            let next = tokio::select! {
                _ = clock.until(wake), if !waiting.is_empty() => {
                    for name in &waiting {
                        if let Err(e) = self.rescue_one(h, name).await {
                            tracing::warn!(%name, %e, "claim needs another look");
                        }
                    }
                    wake = clock.now() + interval();
                    continue;
                }
                next = runs.next() => next,
                next = nights.next() => next,
            };
            let d = next.context("claim watch ended")??;
            let own = self.owns(&d.value);
            let resumed = d.value["claims"].is_array() && d.value["status"] != "running";
            if !open(&d.name, &d.value) || (own && !resumed) {
                waiting.remove(&d.name);
            } else if (waiting.insert(d.name.clone()) || own)
                && let Err(e) = self.rescue_one(h, &d.name).await
            {
                tracing::warn!(name = %d.name, %e, "claim needs another look");
            }
        }
    }

    /// Keep the clock read before the sign read. A beat that arrives during
    /// the clock round trip extends the deadline. A missing sign never makes
    /// a newly written claim immediately eligible.
    async fn expired(&self, h: &dyn Hub, d: &Doc, host: &str) -> Result<Option<Time>> {
        let name = Alive::name("tester", host).map_err(anyhow::Error::msg)?;
        let now = self.hub_now(h).await?;
        let mut since = d.created;
        if let Some(sign) = h.doc_get(&name).await? {
            let Some(every) = sign.value["every_s"].as_u64().filter(|n| *n > 0) else {
                return Ok(None);
            };
            let Some(end) = gone::holds_until(sign.created, every) else {
                return Ok(None);
            };
            since = since.max(end);
        }
        let grace = Duration::seconds(self.lane.figures().peer_grace_seconds.into());
        Ok((now.signed_duration_since(since) >= grace).then_some(now))
    }

    pub(super) async fn rescue_one(&self, h: &dyn Hub, name: &str) -> Result<()> {
        let Some(d) = h.doc_get(name).await? else {
            return Ok(());
        };
        if !open(name, &d.value) {
            return Ok(());
        }
        let night = name.starts_with(nightly::PLANS);
        let id = if night {
            if !name.ends_with(&format!(".{}", self.lane.here)) {
                return Ok(());
            }
            name
        } else {
            if !self.lane.here.runs(&d.value) || d.value["kind"] == "rehearsal" {
                return Ok(());
            }
            let id = field(&d.value, "id")?;
            ensure!(name == key(id), "run key mismatch");
            id
        };
        let id = id.to_owned();
        let host = field(&d.value, "host")?;
        if !self.owns(&d.value) {
            // A returning host may still have the old job in memory. Stop it
            // before reusing its local scratch or queue entry.
            let active = self.active.lock().unwrap().get(&id).cloned();
            if let Some((cancel, _)) = active {
                cancel.cancel();
                return Ok(());
            }
            if !self.peers(h).contains_key(host) {
                return Ok(());
            }
            let Some(now) = self.expired(h, &d, host).await? else {
                return Ok(());
            };
            let state = if night { "state" } else { "status" };
            let previous = json!({
                "host":host, "revision":d.revision, "until":utc_stamp(now),
                "state":d.value[state]
            });
            let mut next = d.value;
            let history = next
                .as_object_mut()
                .context("invalid claim")?
                .entry("claims")
                .or_insert_with(|| json!([]));
            let claims = history.as_array_mut().context("invalid claim history")?;
            claims.push(previous);
            next["host"] = self.lane.cfg.host.clone().into();
            if !night {
                line::clear(&mut next);
                next["status"] = "queued".into();
                next["steps"] = json!([]);
                next["started_at"] = utc_stamp(now).into();
                let fields = ["taking", "recipe_rev", "flakes", "total_steps", "usual_ms"];
                for k in fields {
                    next.as_object_mut().unwrap().remove(k);
                }
            }
            match h.doc_update(name, next.clone(), d.revision).await {
                Ok(_) => self.resume_claim(&id, &next, night),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        } else if d.value["claims"].is_array() {
            // Also covers a successful update whose reply was lost.
            self.resume_claim(&id, &d.value, night);
        }
        Ok(())
    }

    fn resume_claim(&self, id: &str, row: &Value, night: bool) {
        if night {
            self.queue_night(id.into());
        } else if row["status"] == "queued" {
            self.for_run(row).dispatch(id.into());
        }
    }
}
