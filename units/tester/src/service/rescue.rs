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
        pending(row) && row["night_pending"].is_null()
    }
}

/// Builder's first_start requires every earlier attempt to have ended
/// without a result. Retrying a withdrawn verdict leaves no `replaces`
/// on the retry itself, so follow the chain back to the first attempt.
async fn rebuildable_history(h: &dyn Hub, r: &Value) -> Result<bool> {
    let independent = |run: &Value| {
        run["replaced"].is_null() && run["replaces"].is_null() && run["reused"].is_null()
    };
    if !independent(r) {
        return Ok(false);
    }
    let mut seen = BTreeSet::new();
    let mut parent = r["retry_of"].clone();
    while !parent.is_null() {
        let Some(id) = parent.as_str() else {
            return Ok(false);
        };
        if crate::build::check_build_id(id).is_err() || !seen.insert(id.to_owned()) {
            return Ok(false);
        }
        let Some(doc) = h.doc_get(&key(id)).await? else {
            return Ok(false);
        };
        let old = doc.value;
        let same = ["asked", "build", "builder", "host", "kind"]
            .iter()
            .all(|k| old[k] == r[k]);
        if old["id"] != parent
            || !same
            || !independent(&old)
            || !matches!(old["status"].as_str(), Some("not-run" | "stopped"))
        {
            return Ok(false);
        }
        parent = old["retry_of"].clone();
    }
    Ok(true)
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

    pub(super) async fn watch_claims(&self, h: &Bus) {
        self.watch_until_quiet(h, "tester claims", || self.follow_once(h))
            .await;
    }

    pub(super) async fn watch_until_quiet<F: Future<Output = Result<()>>>(
        &self,
        h: &Bus,
        watch: &'static str,
        open: impl Fn() -> F,
    ) {
        let follow = async {
            let clock = h.clock();
            loop {
                if let Err(e) = open().await {
                    tracing::warn!(%e,watch,"reopening watch");
                }
                clock.until(clock.now() + Duration::seconds(1)).await;
            }
        };
        tokio::select! {
            biased;
            _ = self.quieted() => {}
            _ = follow => {}
        }
    }

    async fn follow_once(&self, bus: &Bus) -> Result<()> {
        let h = bus.as_ref();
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
            // A watch reopening after takeover may see only the final row.
            // Confirm ownership against a fresh read before stopping local work.
            if d.name.starts_with(PREFIX)
                && self.former(&d.value)
                && (d.value["closed"] == true
                    || d.value["gone"] == true
                    || self.left_behind(&d.value))
                && let Some(id) = d.value["id"].as_str()
                && d.name == key(id)
            {
                self.schedule_cleanup(bus, id);
            } else if !own {
                self.stop_displaced(h, &d.name).await?;
            }
            // A peer can create the first queued claim on the builder's
            // host. Its owner need not have received the built event yet.
            let resumed = Self::resumable(&d.value) || Self::first_ready(&d.value);
            if !open(&d.name, &d.value) || (own && !resumed) {
                waiting.remove(&d.name);
            } else if (waiting.insert(d.name.clone()) || own)
                && let Err(e) = self.rescue_one(h, &d.name).await
            {
                tracing::warn!(name = %d.name, %e, "claim needs another look");
            }
        }
    }

    fn resumable(r: &Value) -> bool {
        r["status"] != "running" && (r["claims"].is_array() || r["purpose"] == "nightly")
    }

    fn first_ready(r: &Value) -> bool {
        r["status"] == "queued" && r["host"] == r["builder"] && plan::ready_release(r)
    }

    fn local_job(&self, name: &str) -> Option<Cancel> {
        let id = name.strip_prefix(PREFIX).unwrap_or(name);
        self.active.lock().unwrap().get(id).map(|v| v.0.clone())
    }

    async fn stop_displaced(&self, h: &dyn Hub, name: &str) -> Result<()> {
        if let Some(cancel) = self.local_job(name)
            && let Some(row) = h.doc_get(name).await?
            && !self.owns(&row.value)
        {
            cancel.cancel();
        }
        Ok(())
    }

    /// Keep the clock read before the sign read. A beat that arrives during
    /// the clock round trip extends the deadline. A missing sign never makes
    /// a newly written claim immediately eligible.
    async fn expired(&self, h: &dyn Hub, d: &Doc, host: &str) -> Result<Option<Time>> {
        let name = Alive::name("tester", host).map_err(anyhow::Error::msg)?;
        let now = self.hub_now(h).await?;
        let mut since = d.created;
        if let Some(sign) = h.doc_get(&name).await? {
            if sign.value["every_s"].as_u64().is_none_or(|n| n == 0) {
                return Ok(None);
            }
            let Some(end) = gone::holds_until(sign.created, &sign.value) else {
                return Ok(None);
            };
            since = since.max(end);
        }
        let grace = Duration::seconds(self.lane.figures().peer_grace_seconds.into());
        Ok((now.signed_duration_since(since) >= grace).then_some(now))
    }

    /// A placed pack stays on its builder. The terminal run revision is
    /// Builder's durable instruction to replace that build, even if the
    /// notification is lost. A heartbeat or a newer run revision wins.
    async fn fence_ready(&self, h: &dyn Hub, d: &Doc, host: &str) -> Result<bool> {
        let r = &d.value;
        let Some(build) = self.placed_build(h, r).await? else {
            return Ok(false);
        };
        lane::check_ready_build(r, &build)?;
        crate::asker::check_build(r, &build)?;
        ensure!(host == r["builder"], "different placed Ready tester");
        let Some(now) = self.expired(h, d, host).await? else {
            return Ok(true);
        };
        let rebuildable = rebuildable_history(h, r).await?;
        let intake = self.intake.lock().await;
        let ended = r["closed"] == true
            // One that is asked for from here on changes the revision of the write below.
            || ends::asked(r)
            || r["replaced"].is_object()
            || cancel::reason(h, r).await?.is_some()
            || in_force::why(h, r, &Value::Null).await?.is_some()
            // First, so that a claim that is over does not take the place of a later one.
            || !closing::stays_open(h, r).await?
            || self.claim_ready(h, r).await?.is_some();
        let mut next = r.clone();
        line::clear_finished(&mut next);
        next.as_object_mut().unwrap().remove("fetching");
        if ended {
            not_run(&mut next, "Ready ended or replaced", Some("ended"));
        } else {
            not_run(&mut next, "Ready tester absent after grace", None);
            if rebuildable {
                next["ready_rebuild"] = true.into();
            }
        }
        next["ended_at"] = utc_stamp(now).into();
        let written = h.doc_update(&d.name, next.clone(), d.revision).await;
        drop(intake);
        match written {
            Ok(_) => announce(self, h, next).await?,
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
        Ok(true)
    }

    pub(super) async fn rescue_one(&self, h: &dyn Hub, name: &str) -> Result<()> {
        // Serialize the read, possible transfer and registration with other
        // writers of this run. A busy ID stays on the watch for another pass.
        let _permit = if let Some(id) = name.strip_prefix(PREFIX) {
            let Ok(permit) = self.queues.get(id.into()).try_acquire_owned() else {
                return Ok(());
            };
            Some(permit)
        } else {
            None
        };
        let Some(d) = h.doc_get(name).await? else {
            return Ok(());
        };
        if !self.owns(&d.value) && self.local_job(name).is_some() {
            self.stop_displaced(h, name).await?;
            return Ok(());
        }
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
            if d.value["kind"] == "rehearsal" {
                return Ok(());
            }
            let id = field(&d.value, "id")?;
            ensure!(name == key(id), "run key mismatch");
            id
        };
        let id = id.to_owned();
        let host = field(&d.value, "host")?;
        if !self.owns(&d.value) {
            let can_take =
                self.peers(h).contains_key(host) && (night || self.lane.here.runs(&d.value));
            let ready = !night && plan::ready_release(&d.value) && h.host().is_some();
            if !can_take && !ready {
                return Ok(());
            }
            let Some(now) = self.expired(h, &d, host).await? else {
                return Ok(());
            };
            if (ready && self.fence_ready(h, &d, host).await?) || !can_take {
                return Ok(());
            }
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
            if night {
                nightly::compact(h, &mut next).await?;
            } else {
                line::clear_for_requeue(&mut next);
                next["status"] = "queued".into();
                // A fixed main is not run again, so its end tells how far it came.
                if !plan::fixed::is(&next) {
                    next["steps"] = json!([]);
                }
                next["started_at"] = utc_stamp(now).into();
                let fields = ["taking", "recipe_rev", "flakes", "total_steps", "usual_ms"];
                for k in fields {
                    next.as_object_mut().unwrap().remove(k);
                }
            }
            let writing = if night {
                None
            } else {
                let mut intake = self.intake.lock().await;
                self.begin_write(&mut intake, &id, &next, Some(d.revision))
            };
            match h.doc_update(name, next.clone(), d.revision).await {
                Ok(_) => self.resume_claim(&id, &next, night, writing).await,
                Err(HubError::Conflict { .. }) => {
                    if let Some(task) = writing {
                        self.intake.lock().await.finish_create(&task, &id);
                    }
                }
                // An uncertain write stays indexed until closure or readback.
                Err(e) => return Err(e.into()),
            }
        } else if (night || self.lane.here.runs(&d.value))
            && (Self::resumable(&d.value)
                || (Self::first_ready(&d.value) && self.placed_build(h, &d.value).await?.is_some()))
        {
            // Also covers a successful update whose reply was lost.
            self.resume_claim(&id, &d.value, night, None).await;
        }
        Ok(())
    }

    async fn resume_claim(&self, id: &str, row: &Value, night: bool, writing: Option<String>) {
        if night {
            self.queue_night(id.into());
        } else if row["status"] == "queued" {
            let mut intake = self.intake.lock().await;
            if writing.is_none()
                && let Some(t) = task(row)
            {
                intake.finish_create(&t.to_string(), id);
            }
            self.register_create(&mut intake, writing, id, row);
        }
    }
}
