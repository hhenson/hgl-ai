//! A role event and its ask are staged in one seat revision. Only the
//! serving bridge settles the journal, including after a change of host.
use super::*;
use requests::Unknown;

#[derive(serde::Serialize, Deserialize)]
pub(super) struct Event {
    pub id: String,
    pub kind: String,
    pub v: u32,
    pub turn: String,
    pub sender: String,
    pub role: String,
    pub about: kit::About,
    pub body: Value,
}

pub(super) fn pending(record: &Value) -> Result<Vec<Event>> {
    record["events"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|event| Ok(serde_json::from_value(event.clone())?))
        .collect()
}

impl Event {
    // For debug and tests the bridge supplies about.ask. Compare the
    // caller's other fields before assigning a second ID to a retry.
    fn same_send(&self, other: &Self) -> bool {
        let mut about = other.about.clone();
        if self.kind == "evt.roles.asked" {
            about.ask.clone_from(&self.about.ask);
        }
        self.kind == other.kind
            && self.v == other.v
            && self.about == about
            && self.body == other.body
    }

    fn draft(&self, seat: &str) -> Draft {
        Draft::new(&self.kind, self.body.clone())
            .id(&self.id)
            .v(self.v)
            .about(self.about.clone())
            .from_seat(seat, &self.role)
    }

    fn unknown(&self) -> Unknown {
        Unknown(self.id.clone())
    }

    pub async fn send(
        self,
        bus: &Bus,
        record: &Document,
        seat: &str,
        ask: Option<Value>,
    ) -> Result<Value> {
        let mut doc = record.lock().await;
        ensure!(doc.value["turn"]["id"] == self.turn, "turn ended");
        for old in pending(&doc.value)? {
            if old.same_send(&self) {
                drop(doc);
                old.replay(bus, record, seat)
                    .await
                    .map_err(|_| old.unknown())?;
                return Ok(json!({"id":old.id}));
            }
            // A withdrawal must not overtake its ask, nor may a new ask
            // reuse a thread while an earlier withdrawal is unsettled.
            ensure!(
                old.about.ask != self.about.ask,
                "thread has a pending event"
            );
        }
        let mut next = doc.value.clone();
        if let Some(row) = ask {
            note_send::Handler::insert_ask(&mut next, row)?;
        }
        next.as_object_mut()
            .unwrap()
            .entry("events")
            .or_insert(json!([]))
            .as_array_mut()
            .context("invalid pending events")?
            .push(json!(self));
        if let Err(e) = doc.save(bus, next).await {
            if matches!(
                e.downcast_ref::<kit::HubError>(),
                Some(kit::HubError::Unreachable { .. } | kit::HubError::Invalid(_))
            ) {
                return Err(self.unknown().into());
            }
            return Err(e);
        }

        // Serialize the first publication with relay retries. Only a
        // definite rejection of that first attempt permits rollback.
        let result = bus.hub.publish(self.draft(seat)).await;
        let refused = match &result {
            Ok(receipt) if !receipt.duplicate => false,
            Err(kit::HubError::Denied { .. }) => true,
            // Invalid can describe a malformed acknowledgement as well.
            _ => return Err(self.unknown().into()),
        };
        self.settle(bus, &mut doc, refused)
            .await
            .map_err(|_| self.unknown())?;
        result?;
        Ok(json!({"id":self.id}))
    }

    async fn settle(&self, bus: &Bus, doc: &mut Record, refused: bool) -> Result<()> {
        let mut next = doc.value.clone();
        let Some(events) = next.get_mut("events").and_then(Value::as_array_mut) else {
            return Ok(());
        };
        let Some(index) = events.iter().position(|e| e["id"] == self.id) else {
            // A concurrent replay already settled this exact event.
            return Ok(());
        };
        events.remove(index);
        if events.is_empty() {
            next.as_object_mut().unwrap().remove("events");
        }
        let remove = match (self.kind.as_str(), self.body["type"].as_str(), refused) {
            ("evt.roles.question", Some("withdraw"), false)
            | ("evt.roles.question", Some("ask"), true) => Some("question"),
            ("evt.roles.asked", _, true) => self.body["ask"].as_str(),
            _ => None,
        };
        if let Some(kind) = remove
            && let Some(asks) = next.get_mut("asks").and_then(Value::as_array_mut)
        {
            asks.retain(|a| a["kind"] != kind || a["id"].as_str() != self.about.ask.as_deref());
        }
        doc.save(bus, next).await
    }

    async fn visible(&self, bus: &Bus, seat: &str) -> Result<bool> {
        let Some(stored) = bus.hub.fetch(&self.id).await? else {
            return Ok(false);
        };
        let (env, body) = self
            .draft(seat)
            .stamp(&self.sender, bus.hub.clock().as_ref());
        ensure!(
            stored.env.fixed() == env.fixed() && stored.body == body,
            "event id already used"
        );
        Ok(true)
    }

    pub async fn publish_once(&self, bus: &Bus, seat: &str) -> Result<()> {
        ensure!(
            self.sender == bus.hub.identity()
                && matches!(self.kind.as_str(), "evt.roles.question" | "evt.roles.asked"),
            "foreign event"
        );
        bus.check(&format!("{}.v{}", self.kind, self.v), &self.body)?;
        if !self.visible(bus, seat).await? {
            let receipt = bus.hub.publish(self.draft(seat)).await?;
            if receipt.duplicate {
                ensure!(self.visible(bus, seat).await?, "unconfirmed duplicate");
            }
        }
        Ok(())
    }

    pub async fn replay(&self, bus: &Bus, record: &Document, seat: &str) -> Result<()> {
        // Admission can resolve the ask before the replay task starts.
        if !record.lock().await.value["events"]
            .as_array()
            .is_some_and(|events| events.iter().any(|event| event["id"] == self.id))
        {
            return Ok(());
        }
        if self.sender == bus.hub.identity() {
            self.publish_once(bus, seat).await?;
        } else if !self.visible(bus, seat).await? {
            requests::exchange(bus, &self.sender, seat, json!({"event":self.id})).await?;
            ensure!(
                self.visible(bus, seat).await?,
                "unconfirmed remote publication"
            );
        }
        let mut doc = record.lock().await;
        self.settle(bus, &mut doc, false).await
    }
}
