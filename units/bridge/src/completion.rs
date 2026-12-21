//! The seat document is the outbox. The end id is fixed before admission,
//! including for a crash and for a lost acknowledgement of publication.
use super::*;
use sha2::{Digest, Sha256};

impl Job {
    pub fn new(cfg: &SeatConfig, revision: u64, msg: &Message, delivered: u64, now: Time) -> Self {
        let at = utc_stamp(now);
        let id = format!(
            "{at}-{}-{}-{}",
            cfg.binding["host"].as_str().unwrap(),
            cfg.name,
            new_id()
        );
        let mut turn = json!({"id":id,"started_at":at,"notes":[msg.env.id],"end_id":new_id()});
        let task = dispatch::task(msg);
        if !task.is_null() {
            turn["task"] = task;
        }
        turn["start"] = start_event(cfg, &turn, Some(msg));
        turn["notice"] = notice(&cfg.seat(), msg);
        let mut request = json!({"turn_id":id,"seat":cfg.seat(),"role":cfg.role,"binding":cfg.binding,
            "target":{"kind":"inbox"},"notes":[{"seq":msg.place.seq,"delivery":delivered,"note":msg.to_json()}]});
        if cfg.role == "controller" {
            request["rules"] = json!({"revision":revision,"text":cfg.text});
        }
        Self { id, turn, request }
    }

    pub async fn publish(&self, bus: &Bus) -> Result<()> {
        publish_start(bus, &self.turn).await
    }
}

fn notice(seat: &Value, msg: &Message) -> Value {
    let mut body = json!({"note":msg.env.id,"seat":seat,"kind":msg.env.kind,"sender":msg.env.sender,"state":"taken"});
    let task = dispatch::task(msg);
    if !task.is_null() {
        body["task"] = task;
    }
    body
}

pub(super) async fn taken(bus: &Bus, cfg: &SeatConfig, msg: &Message) -> Result<()> {
    // A note id alone can fill the envelope id limit. Scope the event
    // to the seat across redelivery, takeover and rolled-back admissions.
    let digest = Sha256::digest(format!("{}\0{}", cfg.name, msg.env.id));
    let id = format!("take-{digest:x}");
    bus.publish_once("evt.bridge.note", 1, &id, &notice(&cfg.seat(), msg))
        .await
}

fn start_event(cfg: &SeatConfig, turn: &Value, msg: Option<&Message>) -> Value {
    let mut event = start_body(&cfg.seat(), turn, msg);
    event["role"] = json!(cfg.role);
    cfg.stamp_binding(&mut event);
    event
}

fn start_body(seat: &Value, turn: &Value, msg: Option<&Message>) -> Value {
    let mut note = json!({"id":turn["notes"][0]});
    if let Some(m) = msg {
        note["kind"] = json!(m.env.kind.trim_start_matches("note."));
        note["seq"] = json!(m.place.seq);
    }
    let mut event = json!({"id":turn["id"],"seat":seat,"started_at":turn["started_at"],
        "phase":"started","can_write":false,"notes":[note]});
    if let Some(task) = turn.get("task") {
        event["task"] = task.clone();
    }
    event
}

async fn recover_start(
    bus: &Bus,
    value: &Value,
    cfg: Option<&SeatConfig>,
    msg: Option<&Message>,
) -> Result<Value> {
    let turn = &value["turn"];
    let id = turn["id"].as_str().context("missing turn id")?;
    // A different holder may already have published under this id. Keep
    // its binding even if the seat has since moved or lost its assignment.
    if let Some(start) = bus.hub.fetch(id).await? {
        ensure!(
            start.env.kind == "evt.bridge.turn"
                && start.env.v == 2
                && start
                    .env
                    .sender
                    .strip_prefix("bridge.")
                    .is_some_and(kit::hub::is_host)
                && start.body["seat"] == value["seat"]
                && start.body["started_at"] == turn["started_at"]
                && start.body["task"] == turn["task"]
                && start.body["notes"].as_array().is_some_and(|a| a.len() == 1),
            "foreign turn start"
        );
        return Ok(start.body);
    }
    if let Some(cfg) = cfg {
        return Ok(start_event(cfg, turn, msg));
    }
    // Retirement runs no model and has no binding to stamp.
    let mut event = start_body(&value["seat"], turn, msg);
    let host = bus
        .hub
        .identity()
        .strip_prefix("bridge.")
        .context("wrong bridge")?;
    event["host"] = json!(host);
    event["family"] = Value::Null;
    Ok(event)
}

async fn publish_start(bus: &Bus, turn: &Value) -> Result<()> {
    let id = turn["id"].as_str().context("missing turn id")?;
    ensure!(
        turn["start"]["id"] == id
            && turn["start"]["notes"][0]["id"] == turn["notes"][0]
            && turn["start"]["phase"] == "started"
            && turn["start"]["can_write"] == false
            && turn["start"].get("binding").is_none(),
        "invalid control turn"
    );
    if let Some(body) = turn.get("notice") {
        ensure!(
            body["note"] == turn["notes"][0]
                && body["seat"] == turn["start"]["seat"]
                && body["state"] == "taken",
            "wrong notice"
        );
        let mut end = body.clone();
        end["state"] = json!("ended");
        end["end"] = json!("turn");
        end["turn"] = json!(id);
        bus.publish_once("evt.bridge.note", 1, &format!("note-{id}"), &end)
            .await?;
    }
    bus.publish_once("evt.bridge.turn", 2, id, &turn["start"])
        .await
}

pub(super) async fn recover(
    bus: &Bus,
    doc: &mut Record,
    cfg: Option<&SeatConfig>,
    activity: &mut Activity,
) -> Result<()> {
    publish_owed(bus, doc).await?;
    let Some(mut turn) = doc.value.get("turn").cloned() else {
        return Ok(());
    };
    ensure!(
        turn["notes"].as_array().is_some_and(|a| a.len() == 1) && turn.get("binding").is_none(),
        "not a control turn"
    );
    let id = turn["notes"][0]
        .as_str()
        .context("missing note")?
        .to_owned();
    let note = bus.hub.doc_get(&dispatch::note_key(&id)).await?;
    if let Some(n) = &note {
        bus.check("doc.bridge.note.v1", &n.value)?;
        ensure!(n.value["note"] == id, "wrong note");
    }
    let admitted = note.is_some_and(|n| {
        n.value["end"]["kind"] == "turn"
            && n.value["end"]["turn"] == turn["id"]
            && n.value["seat"] == doc.value["seat"]
    });
    if !admitted {
        // Interrupted between the seat write and the note write.
        let mut next = doc.value.clone();
        next.as_object_mut().unwrap().remove("turn");
        return doc.save(bus, next).await;
    }
    let msg = bus.hub.fetch(&id).await?;
    if turn.get("start").is_none() {
        turn["start"] = recover_start(bus, &doc.value, cfg, msg.as_ref()).await?;
        if let Some(msg) = &msg {
            turn["notice"] = notice(&doc.value["seat"], msg);
        }
    }
    publish_start(bus, &turn).await?;
    let mut next = doc.value.clone();
    if let Some(msg) = msg {
        dispatch::clear_answers(&mut next, &msg);
    }
    next["turn"] = turn;
    decide(bus, doc, next, TurnOut::failed("restart")).await?;
    activity.turn_ended(bus.hub.clock().now());
    Ok(())
}

impl SeatRt {
    pub async fn finish(&mut self, bus: &Bus, out: Result<TurnOut>) -> Result<()> {
        let run = self.running.take().context("no running turn")?;
        let mut doc = bus.record(&self.doc).await?;
        ensure!(doc.value["turn"]["id"] == run.id, "lost turn");
        let next = doc.value.clone();
        decide(
            bus,
            &mut doc,
            next,
            out.unwrap_or_else(|_| TurnOut::failed("crashed")),
        )
        .await?;
        self.activity.turn_ended(bus.hub.clock().now());
        run.delivery.ack().await?;
        if doc.value.get("events").is_none() {
            return Ok(());
        }
        drop(doc);
        self.resume_sends(bus).await
    }
}

impl TurnOut {
    pub(super) fn end_event(&self, turn: &Value, now: Time) -> Result<Value> {
        let mut event = turn["start"].clone();
        event
            .as_object_mut()
            .context("missing start event")?
            .extend(self.diagnostics.clone());
        let start = kit::clock::parse_stamp(turn["started_at"].as_str().unwrap())
            .context("invalid start")?;
        event["ended_at"] = json!(utc_stamp(now));
        event["duration_ms"] = json!((now - start).num_milliseconds().max(0));
        event["outcome"] = json!(self.outcome);
        if let Some(ending) = &self.ending {
            event["phase"] = json!("failed");
            event["ending"] = ending.clone();
        } else {
            event["phase"] = json!("ended");
        }
        Ok(event)
    }
}

async fn decide(bus: &Bus, doc: &mut Record, mut next: Value, out: TurnOut) -> Result<()> {
    let turn = next
        .as_object_mut()
        .unwrap()
        .remove("turn")
        .context("no turn")?;
    let event = out.end_event(&turn, bus.hub.clock().now())?;
    bus.check("evt.bridge.turn.v2", &event)?;
    let end = json!({"id":turn["end_id"],"body":event,"model_ran":out.model_ran,"published":false});
    next.as_object_mut()
        .unwrap()
        .entry("turns")
        .or_insert(json!([]))
        .as_array_mut()
        .unwrap()
        .push(end);
    doc.save(bus, next).await?;
    publish_owed(bus, doc).await
}

async fn publish_owed(bus: &Bus, doc: &mut Record) -> Result<()> {
    let Some(ends) = doc.value["turns"].as_array() else {
        return Ok(());
    };
    let mut next = doc.value.clone();
    for (i, end) in ends
        .iter()
        .enumerate()
        .filter(|(_, e)| e["published"] == false)
    {
        let id = end["id"].as_str().context("no end id")?;
        ensure!(
            end["body"]["seat"] == doc.value["seat"]
                && end["body"]["can_write"] == false
                && end["body"].get("binding").is_none(),
            "foreign turn"
        );
        bus.publish_once("evt.bridge.turn", 2, id, &end["body"])
            .await?;
        next["turns"][i]["published"] = json!(true);
    }
    if next != doc.value {
        doc.save(bus, next).await?;
    }
    Ok(())
}
