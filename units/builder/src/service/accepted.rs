//! A Ready that the coordinator places, or a retry of one. This service serves one request
//! at a time, and so does the coordinator, which may be waiting for an answer from here. So
//! the request is accepted first, as a document that holds its ID. The builders place it
//! outside of the requests, also after a restart.
use super::routing::ready::For;
use super::*;

pub(crate) const ASKS: &str = "doc.builder.ready-ask.";

/// What the document of an accepted request asks for.
struct Accepted {
    id: String,
    m: Message,
    /// The build to retry.
    old: Option<Value>,
    asked: Value,
}

impl Accepted {
    fn of(m: Message, old: Option<Value>) -> Result<Self> {
        Ok(Self {
            id: match old {
                Some(_) => next_id(&m, "again"),
                None => field(&m.body, "id")?.to_owned(),
            },
            asked: match &old {
                Some(old) => old["asked"].clone(),
                None => json!({"request":m.to_json()}),
            },
            m,
            old,
        })
    }

    async fn read(h: &dyn Hub, id: &str, place: &Value) -> Result<Self> {
        let request = serde_json::to_vec(&place["request"])?;
        let m = Message::decode(&request, hgl_ai_kit::Place::new("REQ", 1))
            .map_err(anyhow::Error::msg)?;
        let old = match place["build"].as_str() {
            Some(old) => Some(get(h, old).await?.value),
            None => None,
        };
        let accepted = Self::of(m, old)?;
        ensure!(accepted.id == id, "an accepted request of another ID");
        Ok(accepted)
    }

    /// The coordinator's own retry goes to active pairs only.
    fn wanted(&self) -> For {
        match self.m.env.sender == "coordinator" {
            true => For::Recovery,
            false => For::Ask,
        }
    }

    /// Its build, before a host is chosen.
    fn row(&self, worker: &Worker, h: &dyn Hub) -> Value {
        let mut r = worker.initial(h, &self.id, self.asked.clone());
        if let Some(old) = &self.old {
            repeats(&mut r, &self.m, old);
        }
        r
    }

    fn reply(&self, repeated: bool) -> Reply {
        Reply {
            value: Some(json!({"id":self.id})),
            repeated,
            ..Reply::accepted()
        }
    }
}

impl Worker {
    /// Accept the Ready `m`, or the retry `m` of the Ready `old`, and leave its placement to
    /// [`Self::place_accepted`]. `None`: the coordinator does not place it.
    pub(super) async fn accept_ready(
        &self,
        h: &dyn Hub,
        m: &Message,
        old: Option<&Value>,
    ) -> Result<Option<Reply>> {
        if h.host().is_none() || old.unwrap_or(&m.body)["purpose"] != "ready" {
            return Ok(None);
        }
        let ask = Accepted::of(m.clone(), old.cloned())?;
        let (name, row) = (format!("{ASKS}{}", ask.id), ask.row(self, h));
        loop {
            // Accepted by an earlier delivery, whatever the switch says by now.
            if let Some(d) = h.doc_get(&name).await? {
                let first = &d.value["request"];
                ensure!(
                    d.value["build"].as_str() == old.and_then(|old| old["id"].as_str())
                        && first["env"]["id"] == m.env.id
                        && first["body"] == m.body,
                    IdTaken
                );
                return Ok(Some(ask.reply(true)));
            }
            if let Some(d) = h.doc_get(&key(&ask.id)).await? {
                let own = ids::identity(&d.value) == ids::identity(&row)
                    && request::same_ask(&d.value["asked"], &ask.asked)
                    && (d.value["host"] != self.lane.cfg.host
                        || d.value["ready_placement"].is_string());
                return Ok(own.then(|| ask.reply(true)));
            }
            if !self.place_ready(h, m, &ask.asked["request"]).await? {
                return Ok(None);
            }
            if let Some(old) = old {
                if !self.placed_anew(h, old).await? {
                    return Ok(None);
                }
                if let Some((reason, _)) = self.over(h, old).await? {
                    bail!(reason);
                }
            }
            // Known at once, so that the asker can tell of it.
            ensure!(
                self.has_pair(h, asked_body(&ask.asked), ask.wanted())
                    .await?,
                routing::NO_PAIR
            );
            ensure!(
                ids::hold(h, &ask.id, &ids::identity(&row)).await?,
                IdTaken
            );
            let mut place = json!({"request":m.to_json(),"by":self.lane.cfg.host});
            if let Some(old) = old {
                place["build"] = old["id"].clone();
            }
            match h.doc_create(&name, place).await {
                Ok(_) => return Ok(Some(ask.reply(false))),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Why nobody waits for the build `r` any more, and the cause that its record gives.
    pub(super) async fn over(
        &self,
        h: &dyn Hub,
        r: &Value,
    ) -> Result<Option<(String, Option<&'static str>)>> {
        if let Some(reason) = cancel::reason(h, r).await? {
            return Ok(Some((reason, None)));
        }
        let over = self.task_over(h, r).await?;
        Ok(over.then(|| (absent::TASK_OVER.into(), Some("ended"))))
    }

    /// Place the accepted request of the document `name`. The builder that accepted it asks
    /// for a choice, or any other while that one is away. The chosen one makes the build.
    /// True once nothing is left to do.
    pub(super) async fn place_accepted(&self, h: &Bus, name: &str) -> Result<bool> {
        let (hub, here) = (h.as_ref(), self.lane.cfg.host.as_str());
        let Some(mut place) = hub.doc_get(name).await? else {
            return Ok(true);
        };
        let id = name.strip_prefix(ASKS).context("no accepted request")?;
        let ask = Accepted::read(hub, id, &place.value).await?;
        let mut row = ask.row(self, hub);
        if let Some(made) = ids::held_build(hub, id, &ids::identity(&row)).await? {
            // Only its own builder can start it. Until then this note stays for that.
            if made["status"] == "queued" {
                if made["host"] != here || !self.can_start(hub).await? {
                    return Ok(false);
                }
                self.start_queued(h.clone(), id).await?;
            }
            return self.settled(hub, name).await;
        }
        let of = ask.old.as_ref().unwrap_or(&row);
        if let Some((reason, cause)) = self.over(hub, of).await? {
            if !self.acts_for(hub, &place.value).await? {
                return Ok(false);
            }
            not_run(hub, &mut row, &reason, cause);
            self.submit(h.clone(), row).await?;
            return self.settled(hub, name).await;
        }
        match self.retried(hub, &ask).await? {
            Other::None => {}
            Other::Pending => return Ok(false),
            Other::Given => return self.settled(hub, name).await,
        }
        let request = &ask.asked["request"];
        let (body, wanted) = (&request["body"], ask.wanted());
        let pairs = self.candidates(hub, body, &Value::Null, wanted).await?;
        let mut choice = place.value["choice"].clone();
        // Everyone goes by the one saved choice, for as long as its host is eligible.
        if !pairs.iter().any(|pair| pair["host"] == choice["host"]) {
            if !self.acts_for(hub, &place.value).await? {
                return Ok(false);
            }
            choice = self
                .choose_ready(hub, request, &Value::Null, wanted)
                .await?;
            place.value["choice"] = choice.clone();
            match hub.doc_update(name, place.value, place.revision).await {
                Ok(_) => {}
                Err(HubError::Conflict { .. }) => return Ok(false),
                Err(e) => return Err(e.into()),
            }
        }
        if choice["host"] != here || !self.can_start(hub).await? {
            return Ok(false);
        }
        // The one record under the held ID decides, also if another choice came meanwhile.
        match &ask.old {
            Some(old) => {
                // The choice took its time.
                if self.retried(hub, &ask).await? != Other::None {
                    return Ok(false);
                }
                let id = id.to_owned();
                self.again_as(h.clone(), &ask.m, old, "again", id, Some(&choice))
                    .await?;
            }
            None => {
                self.verify_ready(hub, body, &Value::Null, wanted).await?;
                row["ready_placement"] = choice["reason"].clone();
                self.submit(h.clone(), row).await?;
            }
        }
        self.settled(hub, name).await
    }

    /// `end` of an accepted request that no builder has yet.
    pub(super) async fn end_accepted(&self, h: &Bus, id: &str) -> Result<Option<Doc>> {
        let (hub, name) = (h.as_ref(), format!("{ASKS}{id}"));
        let Some(place) = hub.doc_get(&name).await? else {
            return Ok(None);
        };
        let ask = Accepted::read(hub, id, &place.value).await?;
        let mut row = ask.row(self, hub);
        not_run(
            hub,
            &mut row,
            "ended before a builder took it",
            Some("ended"),
        );
        match self.submit(h.clone(), row).await {
            Ok(_) => _ = self.settled(hub, &name).await?,
            // A builder has just made it, and it ends as every build.
            Err(error) if error.is::<IdTaken>() => {}
            Err(error) => return Err(error),
        }
        get(hub, id).await.map(Some)
    }

    /// Whether this builder is the one to see to the accepted request `place`.
    async fn acts_for(&self, h: &dyn Hub, place: &Value) -> Result<bool> {
        let here = &self.lane.cfg.host;
        let by = field(place, "by")?;
        Ok(by == here
            || !alive::seen(h, by, alive::hub_now(h, here).await?)
                .await?
                .answers)
    }

    /// The record of the build says the rest.
    async fn settled(&self, h: &dyn Hub, name: &str) -> Result<bool> {
        while let Some(d) = h.doc_get(name).await? {
            match h.doc_delete(name, d.revision).await {
                Ok(()) => break,
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(true)
    }

    /// Whether another build has taken up the ask since, for which the coordinator wants a
    /// retry. A retry that a seat or an operator asks for is made all the same.
    async fn retried(&self, h: &dyn Hub, ask: &Accepted) -> Result<Other> {
        let Some(old) = ask.old.as_ref().filter(|_| ask.wanted() == For::Recovery) else {
            return Ok(Other::None);
        };
        let since = self.built_since(h, old).await?;
        let again = |d: &Arc<Doc>| d.value["again_of"] == old["id"];
        if since == Other::None && self.history(h).await?.values().any(again) {
            return Ok(Other::Given);
        }
        Ok(since)
    }
}

/// What else can answer an ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Other {
    None,
    /// It has no result yet, and may end without one.
    Pending,
    Given,
}
