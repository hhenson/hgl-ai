//! A Ready or an author's own build that the coordinator places, or a retry of one. This service serves one request
//! at a time, and so does the coordinator, which may be waiting for an answer from here. So
//! the request is accepted first: its build gets its record at once, queued at the builder
//! that accepted it and marked `placing`. That record is what a stop, a status or another
//! ask finds. No builder starts it. The chosen one writes the record of the start in its
//! place, outside of the requests and also after a restart.
use super::routing::ready::For;
use super::*;

/// Whether `r` is accepted and has no builder yet.
pub(crate) fn is_unplaced(r: &Value) -> bool {
    r["placing"].is_object() && pending(r)
}

/// Where the record of a placed build says why it is on its host. The contract has
/// `ready_placement` for a Ready alone, and its readers hold such a build to more.
pub(super) fn reason_key(r: &Value) -> &'static str {
    match r["purpose"] == "ready" {
        true => "ready_placement",
        false => "author_placement",
    }
}

/// Whether the build `r` was placed by room.
pub(super) fn is_placed(r: &Value) -> bool {
    r[reason_key(r)].is_string()
}

/// The coordinator's own retry goes to active pairs only.
fn wanted(r: &Value) -> For {
    match r["automatic_retry"] == true {
        true => For::Recovery,
        false => For::Ask,
    }
}

impl Worker {
    /// Accept the request `m`, or the retry `m` of the build `old`, and leave its placement to
    /// [`Self::place_accepted`]. `None`: the coordinator does not place it.
    pub(super) async fn accept_ready(
        &self,
        h: &dyn Hub,
        m: &Message,
        old: Option<&Value>,
    ) -> Result<Option<Reply>> {
        let by_room = match old {
            Some(old) => old["purpose"] == "ready" || superseded::by_author(old),
            None => m.body["purpose"] == "ready" || superseded::author_asks(&m.to_json()),
        };
        if h.host().is_none() || !by_room {
            return Ok(None);
        }
        let (id, asked) = match old {
            Some(old) => (next_id(m, "again"), old["asked"].clone()),
            None => (
                field(&m.body, "id")?.to_owned(),
                json!({"request":m.to_json()}),
            ),
        };
        crate::build::check_build_id(&id)?;
        let mut r = self.initial(h, &id, asked);
        date(h, m, &mut r);
        if let Some(old) = old {
            repeats(&mut r, m, old);
            if !old["asked_order"].is_null() {
                r["asked_order"] = old["asked_order"].clone();
            }
        }
        r["placing"] = json!({});
        // Those of this builder say nothing yet.
        for k in ["platform", "arch"] {
            if let Some(asked) = asked_body(&r["asked"]).get(k).cloned() {
                r[k] = asked;
            }
        }
        let own = ids::identity(&r);
        let accepted = |repeated| {
            Some(Reply {
                value: Some(json!({"id":id})),
                repeated,
                ..Reply::accepted()
            })
        };
        // Accepted by an earlier delivery, whatever the switch says by now.
        if let Some(d) = h.doc_get(&key(&id)).await? {
            if ids::identity(&d.value) == own {
                ensure!(request::same_ask(&d.value["asked"], &r["asked"]), IdTaken);
                let placed = d.value["placing"].is_object()
                    || is_placed(&d.value)
                    || d.value["host"] != self.lane.cfg.host;
                return Ok(accepted(true).filter(|_| placed));
            }
            if !ids::is_held_for(h, &id, &own).await? {
                return Ok(None);
            }
        }
        if !self.place_ready(h, m, &r["asked"]["request"]).await? {
            return Ok(None);
        }
        self.stamp_asked(h, m, &mut r).await?;
        if let Some(old) = old {
            if !self.placed_anew(h, old).await? {
                return Ok(None);
            }
            if let Some(by) = self.superseded(h, old).await? {
                bail!(superseded::reason(&by));
            }
            // A stop of the former build is none of a retry that somebody asks for.
            if let Some((reason, _)) = self.over(h, &r).await? {
                bail!(reason);
            }
        } else {
            self.note_order(h, m, &mut r).await?;
        }
        // Known at once, so that the asker can tell of it.
        let budget = self.budget_for(h, &r).await?;
        let request = &r["asked"]["request"];
        let (pairs, bar) = self
            .candidates_or_bar(h, request, &Value::Null, wanted(&r), budget.as_ref())
            .await?;
        ensure!(!pairs.is_empty(), routing::NO_PAIR);
        if let Some(why) = bar {
            bail!(why);
        }
        ensure!(ids::hold(h, &id, &own).await?, IdTaken);
        // Any builder can place the record as soon as it is there. So a write whose answer was
        // lost is never told as a refusal: this waits until the hub says what it has.
        let repeated = self.insist(h, &id, || async {
            loop {
                if let Some(saved) = ids::held_build(h, &id, &own).await? {
                    ensure!(request::same_ask(&saved["asked"], &r["asked"]), IdTaken);
                    return Ok(true);
                }
                match h.doc_create(&key(&id), r.clone()).await {
                    Ok(_) => return Ok(false),
                    Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        });
        let repeated = repeated.await?;
        self.end_older(h, &r).await;
        Ok(accepted(repeated))
    }

    /// Why nobody waits for the build `r` any more, and the cause that its record gives.
    pub(super) async fn over(
        &self,
        h: &dyn Hub,
        r: &Value,
    ) -> Result<Option<(String, Option<&'static str>)>> {
        if let Some(reason) = cancel::reason(h, r).await? {
            return Ok(Some((reason, Some("ended"))));
        }
        if let Some(by) = self.superseded(h, r).await? {
            return Ok(Some((superseded::reason(&by), Some("ended"))));
        }
        let over = self.task_over(h, r).await?;
        Ok(over.then(|| (absent::TASK_OVER.into(), Some("ended"))))
    }

    /// Name in `r`, which ends, the newer build of its author that takes its place.
    async fn note_newer(&self, h: &dyn Hub, r: &mut Value) -> Result<()> {
        if let Some(by) = self.superseded(h, r).await? {
            r["superseded_by"] = by.into();
        }
        Ok(())
    }

    /// Place the accepted build of the record `name`. The builder that accepted it asks for a
    /// choice, or any other while that one is away. The chosen one makes the build. True once
    /// nothing is left to do here.
    pub(super) async fn place_accepted(&self, h: &Bus, name: &str) -> Result<bool> {
        let (hub, here) = (h.as_ref(), self.lane.cfg.host.as_str());
        let Some(mut d) = hub.doc_get(name).await? else {
            return Ok(true);
        };
        let id = field(&d.value, "id")?.to_owned();
        if !d.value["placing"].is_object() {
            // Placed. This builder can have stopped or failed between the record and its start.
            if d.value["host"] != here || d.value["status"] != "queued" || !is_placed(&d.value) {
                return Ok(true);
            }
            if !self.can_start(hub).await? {
                return Ok(false);
            }
            self.start_queued(h.clone(), &id).await?;
            return Ok(true);
        }
        if !pending(&d.value) {
            // It ended before it was placed, and maybe nobody was told.
            if d.value["published"] == true {
                return Ok(true);
            }
            if !self.acts_for(hub, &d.value).await? {
                return Ok(false);
            }
            self.try_publish_ended(hub, &id).await?;
            return Ok(true);
        }
        if let Some((reason, cause)) = self.over(hub, &d.value).await? {
            if !self.acts_for(hub, &d.value).await? {
                return Ok(false);
            }
            self.note_newer(hub, &mut d.value).await?;
            not_run(hub, &mut d.value, &reason, cause);
            hub.doc_update(name, d.value, d.revision).await?;
            self.try_publish_ended(hub, &id).await?;
            return Ok(true);
        }
        match self.retried(hub, &d.value).await? {
            Other::None => {}
            Other::Pending => return Ok(false),
            Other::Given => {
                if !self.acts_for(hub, &d.value).await? {
                    return Ok(false);
                }
                // The asker has the other answer, so nobody is told of this end.
                not_run(
                    hub,
                    &mut d.value,
                    "ended: another build answers the ask",
                    Some("ended"),
                );
                d.value["published"] = true.into();
                hub.doc_update(name, d.value, d.revision).await?;
                return Ok(true);
            }
        }
        if let Some(waited) = self.waited_out(hub, &d.value) {
            // A newer ask can have come since. The next look ends this build for it.
            if !self.acts_for(hub, &d.value).await?
                || self.superseded(hub, &d.value).await?.is_some()
            {
                return Ok(false);
            }
            let reason = authors::no_place("any host", waited);
            authors::answer(hub, &mut d.value, &reason);
            authors::takes_note(hub, &mut d.value, &self.lane.cfg.host);
            hub.doc_update(name, d.value, d.revision).await?;
            self.try_publish_ended(hub, &id).await?;
            return Ok(true);
        }
        let asked = d.value["asked"].clone();
        let (request, wanted) = (&asked["request"], wanted(&d.value));
        let budget = self.budget_for(hub, &d.value).await?;
        let budget = budget.as_ref();
        let pairs = self
            .candidates(hub, request, &Value::Null, wanted, budget)
            .await?;
        if pairs.is_empty()
            && let Some(reason) = self.no_test_slot_anywhere(hub, &d.value).await?
        {
            if !self.acts_for(hub, &d.value).await?
                || self.superseded(hub, &d.value).await?.is_some()
            {
                return Ok(false);
            }
            not_run(hub, &mut d.value, &reason, None);
            if authors::answerable(&d.value) {
                d.value["note_owed"] = true.into();
                authors::takes_note(hub, &mut d.value, &self.lane.cfg.host);
            }
            hub.doc_update(name, d.value, d.revision).await?;
            self.try_publish_ended(hub, &id).await?;
            return Ok(true);
        }
        let mut choice = d.value["placing"]["choice"].clone();
        // Everyone goes by the one saved choice, for as long as its host is eligible.
        if !pairs.iter().any(|pair| pair["host"] == choice["host"]) {
            if !self.acts_for(hub, &d.value).await? {
                return Ok(false);
            }
            choice = self
                .choose_ready(hub, &d.value, &Value::Null, wanted, budget)
                .await?;
            d.value["placing"]["choice"] = choice.clone();
            match hub.doc_update(name, d.value.clone(), d.revision).await {
                Ok(revision) => d.revision = revision,
                Err(HubError::Conflict { .. }) => return Ok(false),
                Err(e) => return Err(e.into()),
            }
        }
        if choice["host"] != here || !self.can_start(hub).await? {
            return Ok(false);
        }
        self.verify_ready(hub, request, &Value::Null, wanted, budget)
            .await?;
        // The choice took its time.
        if self.retried(hub, &d.value).await? != Other::None {
            return Ok(false);
        }
        let mut next = self.initial(hub, &id, asked);
        absent::keep(&d.value, &mut next);
        let why = reason_key(&next);
        next[why] = choice["reason"].clone();
        // The revision decides, also against a stop or if another choice came meanwhile.
        match hub.doc_update(name, next, d.revision).await {
            Ok(_) => {}
            Err(HubError::Conflict { .. }) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        self.start_queued(h.clone(), &id).await?;
        Ok(true)
    }

    /// End the build `id` if it was accepted and has no builder. Any builder can. An end that
    /// is written is never answered as refused, so this waits for the hub. `None`: it is no
    /// such build, or not any more. `why`: the operator's reason.
    pub(super) async fn end_accepted(
        &self,
        h: &dyn Hub,
        id: &str,
        why: Option<&str>,
    ) -> Result<Option<Doc>> {
        self.insist(h, id, || Box::pin(self.try_end_accepted(h, id, why)))
            .await
    }

    async fn try_end_accepted(
        &self,
        h: &dyn Hub,
        id: &str,
        why: Option<&str>,
    ) -> Result<Option<Doc>> {
        loop {
            let Some(mut d) = h.doc_get(&key(id)).await? else {
                return Ok(None);
            };
            if !d.value["placing"].is_object() {
                return Ok(None);
            }
            if d.value["published"] == true {
                return Ok(Some(d));
            }
            if pending(&d.value) {
                let over = self.over(h, &d.value).await?;
                // Else nobody waits for the answer, or another build gives it.
                let answers = over.is_none() && self.retried(h, &d.value).await? == Other::None;
                self.note_newer(h, &mut d.value).await?;
                if over.is_none() && d.value["superseded_by"].is_string() {
                    // The newer ask came after the look for one, and is the reason.
                    continue;
                }
                let (reason, cause) = over
                    .unwrap_or_else(|| ("ended before a builder took it".into(), Some("ended")));
                not_run(h, &mut d.value, &reason, cause);
                if let Some(why) = why.filter(|_| answers) {
                    self.end_for(h, &mut d.value, why);
                }
                match h.doc_update(&d.name, d.value, d.revision).await {
                    Ok(_) => {}
                    Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            return self.try_publish_ended(h, id).await.map(Some);
        }
    }

    /// Whether this builder is the one to see to the build `r`, accepted or ended.
    pub(super) async fn acts_for(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        let here = &self.lane.cfg.host;
        let by = field(r, "host")?;
        Ok(by == here
            || !alive::seen(h, by, alive::hub_now(h, here).await?)
                .await?
                .answers)
    }

    /// Whether another build has taken up the ask since, for which the coordinator wants the
    /// retry `r`. One that ended without a result has not. A retry that a seat or an operator
    /// asks for is made all the same.
    async fn retried(&self, h: &dyn Hub, r: &Value) -> Result<Other> {
        if wanted(r) != For::Recovery {
            return Ok(Other::None);
        }
        let old = match r["again_of"].as_str() {
            Some(old) => get(h, old).await?.value,
            // Only a Ready's retry names what it repeats. That of an author's build has the
            // same ask, and what it repeats ended without a result and so counts for nothing.
            // Without `waits.author_wait` it is placed beside another build of the ask.
            None if self.answers(r) => r.clone(),
            None => return Ok(Other::None),
        };
        self.built_since(h, &old, Some(r)).await
    }
}

/// Whether the build `other` comes before the accepted retry `r`. Of two retries that wait for
/// a place the first one goes on, or each would wait for the other.
pub(super) fn is_other(other: &Value, r: &Value) -> bool {
    other["id"] != r["id"] && !(is_unplaced(other) && other["id"].as_str() > r["id"].as_str())
}

/// What else can answer an ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Other {
    None,
    /// It has no result yet, and may end without one.
    Pending,
    Given,
}
