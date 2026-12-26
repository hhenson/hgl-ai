//! An inherited turn can lack its start snapshot. Check the available
//! evidence before renewing a lease. Publish only after winning the seat CAS.
use super::*;

pub(crate) struct MissingStart {
    pub msg: Option<Message>,
    start: Option<Message>,
    ended: Value,
    notice_published: bool,
    seq: Option<u64>,
}

async fn retained(bus: &Bus, kind: &str, versions: &[u32], id: &str) -> Result<Option<Message>> {
    let Some(event) = bus.hub.fetch(id).await? else {
        return Ok(None);
    };
    let sender = event.env.sender.strip_prefix("bridge.");
    ensure!(
        event.env.kind == kind
            && versions.contains(&event.env.v)
            && sender.is_some_and(kit::hub::is_host),
        "foreign recovery event"
    );
    bus.check(&format!("{kind}.v{}", event.env.v), &event.body)?;
    Ok(Some(event))
}

// Do not guess between conflicting facts. An omitted optional field can
// be filled from a different record of this admission.
fn merge(target: &mut Value, source: &Value, field: &str) -> Result<()> {
    if let Some(fact) = source.get(field) {
        ensure!(
            target.get(field).is_none_or(|old| old == fact),
            "conflicting {field}"
        );
        target[field] = fact.clone();
    }
    Ok(())
}

/// Check the notice that a turn without a start keeps, before anything is written:
/// [`MissingStart::read`] would refuse a wrong one at each try.
pub(super) fn noticed(bus: &Bus, value: &Value) -> Result<()> {
    let turn = &value["turn"];
    let Some(body) = turn.get("notice") else {
        return Ok(());
    };
    let (seat, note) = (&value["seat"], &turn["notes"][0]);
    ensure!(
        body["state"] == "taken" && body["note"] == *note && body["seat"] == *seat,
        "foreign notice"
    );
    let mut ended = json!({"seat":seat,"note":note,"state":"ended","end":"turn","turn":turn["id"]});
    merge(&mut ended, turn, "task")?;
    for field in ["kind", "sender", "task"] {
        merge(&mut ended, body, field)?;
    }
    bus.check("evt.bridge.note.v1", &ended)
}

impl MissingStart {
    pub async fn read(bus: &Bus, value: &Value, admission: &Value) -> Result<Self> {
        let turn = &value["turn"];
        let seat = &value["seat"];
        let id = turn["id"].as_str().context("missing turn id")?;
        let note = turn["notes"][0].as_str().context("missing note")?;
        let msg = bus.hub.fetch(note).await?;
        let start = retained(bus, "evt.bridge.turn", &[2, 3], id).await?;
        let admitted = admission["end"]["turn"].as_str().context("no admission")?;
        let published = retained(bus, "evt.bridge.note", &[1], &notice_id(admitted)).await?;
        let mut ended =
            json!({"seat":seat,"note":note,"state":"ended","end":"turn","turn":admitted});
        merge(&mut ended, turn, "task")?;
        if let Some(start) = &start {
            merge(&mut ended, &start.body, "task")?;
        }
        let mut seq = admission["seq"].as_u64().filter(|s| *s > 0);
        if let Some(msg) = &msg {
            ensure!(
                msg.env.kind.starts_with("note.") && seq.is_none_or(|s| s == msg.place.seq),
                "wrong admitted note"
            );
            if let Some(expected) = notice_about(turn) {
                ensure!(
                    msg.env.about.as_ref().and_then(|a| a.ask.as_ref()) == expected.ask.as_ref(),
                    "wrong admitted ask"
                );
            }
            seq = Some(msg.place.seq);
            merge(&mut ended, &notice(seat, msg), "task")?;
            ended["kind"] = json!(msg.env.kind);
            ended["sender"] = json!(msg.env.sender);
        }
        let taken = {
            let name = seat["name"].as_str().context("missing control seat")?;
            retained(bus, "evt.bridge.note", &[1], &taken_id(name, note))
                .await?
                .map(|e| e.body)
        };
        for body in [turn.get("notice"), taken.as_ref()].into_iter().flatten() {
            ensure!(
                body["state"] == "taken" && body["note"] == note && body["seat"] == *seat,
                "foreign notice"
            );
            for field in ["kind", "sender", "task"] {
                merge(&mut ended, body, field)?;
            }
        }
        let mut plan = Self {
            msg,
            start,
            ended,
            notice_published: published.is_some() || gather::ended_before(turn),
            seq,
        };
        plan.check_note_task()?;
        if let Some(event) = published {
            plan.accept_notice(turn, &event)?;
        }
        bus.check("evt.bridge.note.v1", &plan.ended)?;
        plan.about(turn, plan.start.as_ref())?;
        if let Some(event) = &plan.start {
            plan.check_start(turn, &event.body)?;
        }
        Ok(plan)
    }

    // A retained note establishes even the absence of a task. A minimal
    // notice after note expiry cannot establish that absence.
    fn check_note_task(&self) -> Result<()> {
        if let Some(msg) = &self.msg {
            ensure!(self.ended["task"] == dispatch::task(msg), "wrong note task");
        }
        Ok(())
    }

    fn accept_notice(&mut self, turn: &Value, event: &Message) -> Result<()> {
        if let Some(expected) = notice_about(turn) {
            ensure!(
                event.env.about.as_ref() == Some(&expected),
                "wrong ended ask"
            );
        }
        let body = &event.body;
        ensure!(
            body["state"] == "ended"
                && body["end"] == "turn"
                && body["turn"] == self.ended["turn"]
                && body["seat"] == self.ended["seat"]
                && body["note"] == self.ended["note"],
            "foreign ended notice"
        );
        for key in ["kind", "sender", "task"] {
            merge(&mut self.ended, body, key)?;
        }
        self.check_note_task()
    }

    // Older starts may omit attribution. Where two sources state a
    // field they must agree, including a start that wins during takeover.
    fn about(&self, turn: &Value, start: Option<&Message>) -> Result<Option<kit::About>> {
        let mut facts = json!({});
        if let Some(saved) = stored_about(turn)? {
            facts = json!(saved);
        }
        for msg in [self.msg.as_ref(), start].into_iter().flatten() {
            // Check stated facts before any attribution filter can discard them.
            if let Some(about) = &msg.env.about {
                let source = json!(about);
                for field in ["repo", "issue", "pr"] {
                    merge(&mut facts, &source, field)?;
                }
            }
        }
        let task = &self.ended["task"];
        if task.is_object() {
            for field in ["repo", "issue"] {
                ensure!(
                    facts.get(field).is_none_or(|v| *v == task[field]),
                    "wrong turn {field}"
                );
            }
        }
        stored_about(&json!({"about":facts}))
    }

    fn check_start(&self, turn: &Value, start: &Value) -> Result<()> {
        let note = &start["notes"][0];
        ensure!(
            start["phase"] == "started"
                && start["id"] == turn["id"]
                && start["can_write"] == false
                && start.get("binding").is_none()
                && start["host"].as_str().is_some_and(kit::hub::is_host)
                && start["seat"] == self.ended["seat"]
                && start["started_at"] == turn["started_at"]
                && start["task"] == self.ended["task"]
                && start["notes"].as_array().is_some_and(|a| a.len() == 1)
                && note["id"] == turn["notes"][0],
            "foreign turn start"
        );
        if let (Some(seq), Some(actual)) = (self.seq, note.get("seq")) {
            ensure!(*actual == seq, "wrong note sequence");
        }
        if let (Some(kind), Some(actual)) = (self.ended["kind"].as_str(), note.get("kind")) {
            ensure!(
                *actual == kind.trim_start_matches("note."),
                "wrong note kind"
            );
        }
        if let (Some(msg), Some(from)) = (&self.msg, note.get("from")) {
            let matches = match msg.env.from_seat() {
                Some(seat) => *from == json!(seat) || *from == seat.written(),
                None => *from == msg.env.sender,
            };
            ensure!(matches, "wrong note sender");
        }
        Ok(())
    }

    pub fn notice(&self) -> Value {
        let mut taken = self.ended.clone();
        let fields = taken.as_object_mut().unwrap();
        fields.remove("turn");
        fields.remove("end");
        taken["state"] = json!("taken");
        taken
    }

    pub async fn publish(
        &mut self,
        bus: &Bus,
        turn: &mut Value,
        cfg: Option<&SeatConfig>,
    ) -> Result<Value> {
        let id = turn["id"].as_str().context("missing turn id")?;
        if !self.notice_published {
            let key = notice_id(id);
            let mut draft = Draft::new("evt.bridge.note", self.ended.clone()).id(&key);
            if let Some(about) = notice_about(turn) {
                draft = draft.about(about);
            }
            let receipt = bus.hub.publish(draft).await?;
            if receipt.duplicate {
                let winner = retained(bus, "evt.bridge.note", &[1], &key)
                    .await?
                    .context("missing duplicate notice")?;
                self.accept_notice(turn, &winner)?;
                if let Some(start) = &self.start {
                    self.check_start(turn, &start.body)?;
                }
            }
        }
        if let Some(start) = &self.start {
            if let Some(about) = self.about(turn, Some(start))? {
                turn["about"] = json!(about);
            }
            return Ok(start.body.clone());
        }
        merge(turn, &self.ended, "task")?;
        let id = turn["id"].as_str().context("missing turn id")?;
        let start = if let Some(cfg) = cfg {
            start_event(cfg, turn, self.msg.as_ref())
        } else {
            // Retirement runs no model and has no binding to stamp.
            let mut body = start_body(&self.ended["seat"], turn, self.msg.as_ref());
            let host = bus
                .hub
                .identity()
                .strip_prefix("bridge.")
                .context("wrong bridge")?;
            body["host"] = json!(host);
            body["family"] = Value::Null;
            body
        };
        bus.check("evt.bridge.turn.v3", &start)?;
        let about = self.about(turn, None)?;
        let mut draft = Draft::new("evt.bridge.turn", start.clone()).v(3).id(id);
        if let Some(about) = &about {
            draft = draft.about(about.clone());
        }
        let receipt = bus.hub.publish(draft).await?;
        if !receipt.duplicate {
            if let Some(about) = about {
                turn["about"] = json!(about);
            }
            return Ok(start);
        }
        // A delayed publish from the old holder won. Use its binding for the end.
        let winner = retained(bus, "evt.bridge.turn", &[2, 3], id)
            .await?
            .context("missing duplicate start")?;
        if self.msg.is_none() {
            merge(&mut self.ended, &winner.body, "task")?;
        }
        self.check_start(turn, &winner.body)?;
        if let Some(about) = self.about(turn, Some(&winner))? {
            turn["about"] = json!(about);
        }
        Ok(winner.body)
    }
}
