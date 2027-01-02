//! The seat document is the outbox. The end id is fixed before admission,
//! including for a crash and for a lost acknowledgement of publication.
use super::*;
use bindings::list;
use sha2::{Digest, Sha256};
mod missing;
use missing::MissingStart;

impl Job {
    /// A control seat's turn on a note that names no task.
    pub fn new(
        cfg: &SeatConfig,
        topics: &Value,
        revision: u64,
        msg: &Message,
        delivered: u64,
        now: Time,
    ) -> Self {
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
        if let Some(about) = turn_about(msg, &turn["task"]) {
            turn["about"] = json!(about);
        }
        turn["start"] = start_event(cfg, &turn, Some(msg));
        turn["notice"] = notice(&cfg.seat(), msg);
        let mut request = json!({"turn_id":id,"seat":cfg.seat(),"role":cfg.role,"binding":cfg.binding,
            "target":{"kind":"inbox"},"notes":[note_row(msg, delivered)]});
        if !topics.is_null() {
            request["topics"] = topics.clone();
        }
        if cfg.role == "controller" {
            request["rules"] = json!({"revision":revision,"text":cfg.text});
        }
        Self {
            id,
            turn,
            request,
            delivered: false,
            ready: false,
            read: None,
            tree: None,
            undo: Default::default(),
        }
    }

    /// The same with the owner's ways of working, as the rules have them now.
    pub fn by_rules(
        cfg: &SeatConfig,
        topics: &Value,
        state: &RunState,
        msg: &Message,
        delivered: u64,
        now: Time,
    ) -> Self {
        let mut job = Self::new(cfg, topics, state.revision, msg, delivered, now);
        // No session goes on here: roles starts one for each turn with no topic.
        let ways = &state.rules["ways"];
        if let Some(ways) = owner_ways::given(ways, state.revision, &cfg.role, None) {
            job.request["ways"] = ways;
        }
        job
    }

    /// Add a note to the turn, after those that it has. `row`: as the request has it.
    pub fn add(&mut self, cfg: &SeatConfig, msg: &Message, row: Value) {
        let id = json!(msg.env.id);
        push(&mut self.request, "notes", row);
        let start = start_note(&id, Some(msg));
        push(&mut self.turn["start"], "notes", start);
        push(&mut self.turn, "notes", id);
        push(&mut self.turn, "more", notice(&cfg.seat(), msg));
        let about = json!(turn_about(msg, &self.turn["task"]));
        gather::add_about(&mut self.turn, &msg.env.id, about);
    }

    /// Take the notes `gone` out of the turn, which has others.
    pub fn trim(&mut self, gone: &[String]) {
        gather::trim(&mut self.turn, gone);
        if let Some(notes) = self.request["notes"].as_array_mut() {
            notes.retain(|row| {
                let id = &row["note"]["env"]["id"];
                !gone.iter().any(|gone| id == gone.as_str())
            });
        }
    }

    pub async fn publish(&self, bus: &Bus) -> Result<()> {
        publish_start(bus, &self.turn).await
    }
}

pub(super) fn notice(seat: &Value, msg: &Message) -> Value {
    let mut body = json!({"note":msg.env.id,"seat":seat,"kind":msg.env.kind,"sender":msg.env.sender,"state":"taken"});
    let task = dispatch::task(msg);
    if !task.is_null() {
        body["task"] = task;
    }
    body
}

fn taken_id(seat: &str, note: &str) -> String {
    // A note id alone can fill the envelope id limit. Scope the event
    // to the seat across redelivery, takeover and rolled-back admissions.
    let digest = Sha256::digest(format!("{seat}\0{note}"));
    format!("take-{digest:x}")
}

pub(super) fn notice_id(turn: &str) -> String {
    let id = format!("note-{turn}");
    if kit::hub::is_id(&id) {
        id
    } else {
        format!("note-{:x}", Sha256::digest(turn))
    }
}

pub(super) async fn taken(bus: &Bus, name: &str, msg: &Message) -> Result<()> {
    let id = taken_id(name, &msg.env.id);
    let body = notice(&json!(seat::parts(name)?), msg);
    bus.publish_once("evt.bridge.note", 1, &id, &body).await
}

fn cleared_id(name: &str, note: &str) -> String {
    format!("drop-{:x}", Sha256::digest(format!("{name}\0{note}")))
}

fn cleared(mut body: Value) -> Value {
    body["state"] = json!("ended");
    body["end"] = json!("drop");
    body["reason"] = json!("cleared");
    body
}

/// State the drop of a note whose seat is cleared.
pub(super) async fn dropped(bus: &Bus, name: &str, msg: &Message) -> Result<()> {
    let body = cleared(notice(&json!(seat::parts(name)?), msg));
    let id = cleared_id(name, &msg.env.id);
    bus.publish_once("evt.bridge.note", 1, &id, &body).await
}

/// The same for the note `id`, which the hub holds no longer, so its kind and its
/// sender are not known. Its task is that of `word`, which says that it was moved.
pub(super) async fn dropped_gone(bus: &Bus, name: &str, id: &str, word: &Message) -> Result<()> {
    let event = cleared_id(name, id);
    // One that was stated while the hub had the note says more, and stands.
    if let Some(stated) = bus.hub.fetch(&event).await? {
        ensure!(
            stated.env.kind == "evt.bridge.note" && stated.body["note"] == id,
            "event id already used"
        );
        return Ok(());
    }
    let mut body = json!({"note":id,"seat":seat::parts(name)?});
    let task = dispatch::task(word);
    if !task.is_null() {
        body["task"] = task;
    }
    bus.publish_once("evt.bridge.note", 1, &event, &cleared(body))
        .await
}

/// State the drop of the note `id` by the override `request`. `msg` is the note
/// where the hub still holds it.
pub(super) async fn given_up(
    bus: &Bus,
    (id, msg): (&str, Option<&Message>),
    seat: &Value,
    request: &str,
    reason: &str,
) -> Result<()> {
    let mut body = match msg {
        Some(msg) => notice(seat, msg),
        None => {
            let mut body = json!({"note":id,"seat":seat});
            let task = seat::task(&serde_json::from_value(seat.clone())?);
            if !task.is_null() {
                body["task"] = task;
            }
            body
        }
    };
    body["state"] = json!("ended");
    body["end"] = json!("drop");
    body["reason"] = json!(reason);
    let event = format!("drop-{:x}", Sha256::digest(request));
    bus.publish_once("evt.bridge.note", 1, &event, &body).await
}

pub(super) fn move_id(request: &str) -> String {
    format!("move-{:x}", Sha256::digest(request))
}

/// State that the override `request` moved a note: its wait at the seat `from`
/// is over.
pub(super) async fn moved(
    bus: &Bus,
    request: &str,
    msg: &Message,
    from: &Value,
    to: &Value,
) -> Result<()> {
    let mut body = notice(from, msg);
    body["state"] = json!("ended");
    body["end"] = json!("move");
    body["moved_to"] = to.clone();
    let event = move_id(request);
    bus.publish_once("evt.bridge.note", 1, &event, &body).await
}

fn start_event(cfg: &SeatConfig, turn: &Value, msg: Option<&Message>) -> Value {
    let mut event = start_body(&cfg.seat(), turn, msg);
    event["role"] = json!(cfg.role);
    cfg.stamp_binding(&mut event);
    event
}

/// A note as a turn's request has it.
pub(super) fn note_row(msg: &Message, delivered: u64) -> Value {
    json!({"seq":msg.place.seq,"delivery":delivered,"note":msg.to_json()})
}

fn push(of: &mut Value, key: &str, row: Value) {
    match of.get_mut(key).and_then(Value::as_array_mut) {
        Some(rows) => rows.push(row),
        None => of[key] = json!([row]),
    }
}

fn start_note(id: &Value, msg: Option<&Message>) -> Value {
    let mut note = json!({ "id": id });
    if let Some(m) = msg {
        note["kind"] = json!(m.env.kind.trim_start_matches("note."));
        note["seq"] = json!(m.place.seq);
    }
    note
}

fn start_body(seat: &Value, turn: &Value, msg: Option<&Message>) -> Value {
    let note = start_note(&turn["notes"][0], msg);
    let mut event = json!({"id":turn["id"],"seat":seat,"started_at":turn["started_at"],
        "phase":"started","can_write":false,"notes":[note]});
    if let Some(task) = turn.get("task") {
        event["task"] = task.clone();
    }
    event
}

/// Whether `start` names the notes of `turn`: all of them, in their order.
pub(super) fn same_notes(turn: &Value, start: &Value) -> bool {
    let notes = list(turn, "notes").iter();
    notes.eq(list(start, "notes").iter().map(|note| &note["id"]))
}

/// The id of a turn that keeps its own start.
fn own_start(turn: &Value) -> Result<&str> {
    let id = turn["id"].as_str().context("missing turn id")?;
    let start = &turn["start"];
    ensure!(
        start["id"] == id
            && same_notes(turn, start)
            && start["phase"] == "started"
            && start.get("binding") == turn.get("binding")
            && (turn["binding"].is_u64() || start["can_write"] == false),
        "invalid turn start"
    );
    Ok(id)
}

/// Whether [`publish_notice`] would take the turn, before anything is written.
pub(super) fn noticed(bus: &Bus, turn: &Value) -> bool {
    let notice = ended_notice(turn).and_then(|end| match end {
        Some(end) => bus.check("evt.bridge.note.v1", &end),
        None => Ok(()),
    });
    let more = other_notices(turn).and_then(|ends| {
        let mut ends = ends.iter();
        ends.try_for_each(|(_, end)| bus.check("evt.bridge.note.v1", end))
    });
    notice.is_ok() && more.is_ok()
}

/// Whether the turn began at a time that there is: its end counts from it, and the
/// contract's pattern takes a 30 February.
pub(super) fn dated(turn: &Value) -> bool {
    let at = turn["started_at"].as_str();
    at.and_then(kit::clock::parse_stamp).is_some()
}

/// What a turn's `evt.bridge.turn` envelope is about, taken from its admitted
/// note (`repo`, `issue`, and `pr` when present and consistent with `task`).
pub(super) fn turn_about(msg: &Message, task: &Value) -> Option<kit::About> {
    let about = msg.env.about.as_ref()?;
    let repo = about.repo.as_deref().filter(|r| kit::hub::is_repo(r));
    let repo = repo.map(str::to_owned);
    let issue = about.issue.filter(|&n| n > 0);
    let pr = about.pr.filter(|&n| n > 0);
    if repo.is_none() && issue.is_none() && pr.is_none() {
        return None;
    }
    if let (Some(tr), Some(ti)) = (task["repo"].as_str(), task["issue"].as_u64())
        && (repo.as_deref().is_some_and(|r| r != tr) || issue.is_some_and(|i| i != ti))
    {
        return None;
    }
    Some(kit::About {
        repo,
        issue,
        pr,
        ..Default::default()
    })
}

/// The envelope `about` stored on a turn or turn-end row in `doc.bridge.seat`.
pub(super) fn stored_about(row: &Value) -> Result<Option<kit::About>> {
    let Some(value) = row.get("about") else {
        return Ok(None);
    };
    ensure!(value.is_object(), "invalid turn about");
    let about: kit::About = serde_json::from_value(value.clone())?;
    ensure!(about.extra.is_empty(), "unexpected field in turn about");
    about.check().map_err(anyhow::Error::msg)?;
    Ok((about != kit::About::default()).then_some(about))
}

/// Whether [`publish_start`] would take the turn, before anything is written.
pub(super) fn startable(bus: &Bus, turn: &Value) -> bool {
    noticed(bus, turn)
        && own_start(turn).is_ok()
        && stored_about(turn).is_ok()
        && bus.check("evt.bridge.turn.v3", &turn["start"]).is_ok()
}

pub(super) async fn publish_start(bus: &Bus, turn: &Value) -> Result<()> {
    let id = own_start(turn)?;
    let about = stored_about(turn)?;
    publish_notice(bus, turn).await?;
    bus.publish_about("evt.bridge.turn", 3, id, &turn["start"], about.as_ref())
        .await
}

/// The statement that the turn's note is over, where the turn keeps a notice.
pub(super) fn ended_notice(turn: &Value) -> Result<Option<Value>> {
    let id = turn["id"].as_str().context("missing turn id")?;
    let Some(body) = turn.get("notice") else {
        return Ok(None);
    };
    ensure!(
        body["note"] == turn["notes"][0]
            && (turn["binding"].is_u64() || body["seat"] == turn["start"]["seat"])
            && body["state"] == "taken",
        "wrong notice"
    );
    Ok(Some(by_turn(body, id)))
}

fn by_turn(notice: &Value, turn: &str) -> Value {
    let mut end = notice.clone();
    end["state"] = json!("ended");
    end["end"] = json!("turn");
    end["turn"] = json!(turn);
    end
}

/// The same for each other note of a turn on workers' lines, with the id of its event.
fn other_notices(turn: &Value) -> Result<Vec<(String, Value)>> {
    let id = turn["id"].as_str().context("missing turn id")?;
    let (notes, more) = (list(turn, "notes"), list(turn, "more"));
    ensure!(
        more.len() == notes.len().saturating_sub(1),
        "a note has no notice"
    );
    let ends = more.iter().zip(notes.iter().skip(1)).map(|(body, note)| {
        ensure!(
            body["note"] == *note
                && body["seat"] == turn["start"]["seat"]
                && body["state"] == "taken",
            "wrong notice"
        );
        let note = note.as_str().context("missing note")?;
        let digest = Sha256::digest(format!("{id}\0{note}"));
        Ok((format!("note-{digest:x}"), by_turn(body, id)))
    });
    ends.collect()
}

fn notice_about(turn: &Value) -> Option<kit::About> {
    // The reply's ask stays on its note's admission, from the claim on.
    let note = turn["notes"][0].as_str()?;
    let found = turn["matched"].get(note).or_else(|| {
        let claim = &turn["claim"];
        (claim["note"] == note && claim["match"]["kind"] != "question").then(|| &claim["match"])
    });
    let ask = found.and_then(|ask| ask["id"].as_str());
    ask.map(|ask| kit::About {
        ask: Some(ask.into()),
        ..Default::default()
    })
}

/// State that each note of the turn is over: this turn has it.
pub(super) async fn publish_notice(bus: &Bus, turn: &Value) -> Result<()> {
    let Some(end) = ended_notice(turn)? else {
        return Ok(());
    };
    if gather::ended_before(turn) {
        return Ok(());
    }
    let id = turn["id"].as_str().context("missing turn id")?;
    let about = notice_about(turn);
    bus.publish_about("evt.bridge.note", 1, &notice_id(id), &end, about.as_ref())
        .await?;
    for (id, end) in other_notices(turn)? {
        bus.publish_once("evt.bridge.note", 1, &id, &end).await?;
    }
    Ok(())
}

pub(super) async fn admission(bus: &Bus, value: &Value) -> Result<Option<Doc>> {
    let turn = &value["turn"];
    ensure!(list(turn, "notes").len() == 1, "not a note's turn");
    let id = turn["notes"][0].as_str().context("missing note")?;
    let note = bus.hub.doc_get(&dispatch::note_key(id)).await?;
    if let Some(n) = &note {
        bus.check("doc.bridge.note.v1", &n.value)?;
        ensure!(n.value["note"] == id, "wrong note");
    }
    Ok(note.filter(|n| {
        // A topic's note is for its control seat. The turn id is enough there.
        n.value["end"]["kind"] == "turn"
            && (n.value["end"]["turn"] == turn["id"]
                // The note's end stays the turn that died, and this one runs it again.
                || (turn["again"].is_object() && n.value["end"]["turn"] == turn["again"]["turn"]))
            && (turn["binding"].is_u64() || n.value["seat"] == value["seat"])
    }))
}

// The note end is immutable. Only a positive admission can be carried
// across the seat CAS. A missing one must be checked again after fencing.
pub(super) async fn prepare(bus: &Bus, value: &Value) -> Result<Option<MissingStart>> {
    if value.get("turn").is_none() || value["turn"].get("start").is_some() {
        return Ok(None);
    }
    let Some(note) = admission(bus, value).await? else {
        return Ok(None);
    };
    Ok(Some(MissingStart::read(bus, value, &note.value).await?))
}

async fn restore_start(
    bus: &Bus,
    value: &Value,
    turn: &mut Value,
    cfg: Option<&SeatConfig>,
    prepared: Option<MissingStart>,
) -> Result<Option<MissingStart>> {
    let plan = match prepared {
        Some(plan) => Some(plan),
        None => prepare(bus, value).await?,
    };
    let Some(mut plan) = plan else {
        return Ok(None);
    };
    turn["start"] = plan.publish(bus, turn, cfg).await?;
    turn["notice"] = plan.notice();
    Ok(Some(plan))
}

// False leaves a conflicting admission pending for the next claim check.
pub(super) async fn recover(
    bus: &Bus,
    doc: &mut Record,
    cfg: Option<&SeatConfig>,
    activity: &mut Activity,
    prepared: Option<MissingStart>,
) -> Result<bool> {
    publish_owed(bus, doc).await?;
    if give_back::marked(&doc.value)?.is_some() {
        carry_back(bus, doc).await?;
        return Ok(true);
    }
    let Some(mut turn) = doc.value.get("turn").cloned() else {
        return Ok(true);
    };
    let msg = if turn.get("start").is_none() {
        match restore_start(bus, &doc.value, &mut turn, cfg, prepared).await {
            Ok(Some(plan)) => plan.msg,
            Ok(None) => return undo(bus, doc).await,
            Err(error) => {
                tracing::warn!("recovery of {} still pending: {error}", doc.name);
                return Ok(false);
            }
        }
    } else {
        let Some(own) = gather::claimed(bus, &doc.value).await? else {
            return undo(bus, doc).await;
        };
        if own != turn {
            // Before anything is stated of it: the next look finds the same notes.
            let mut next = doc.value.clone();
            next["turn"] = own.clone();
            doc.save(bus, next).await?;
            turn = own;
        }
        let msg = bus.hub.fetch(turn["notes"][0].as_str().unwrap()).await?;
        publish_start(bus, &turn).await?;
        msg
    };
    let mut next = doc.value.clone();
    next["turn"] = turn;
    // The note may be gone. A turn from before `answers` has only its note.
    if next["turn"]["answers"].is_array() {
        replies::commit(&doc.name, &mut next);
    } else if let Some(msg) = msg {
        let ids = dispatch::admitted_before(&next, &msg);
        dispatch::clear(&mut next, &ids);
    }
    decide(bus, doc, next, &TurnOut::failed("restart")).await?;
    activity.turn_ended(bus.hub.clock().now());
    Ok(true)
}

/// Carry through that the turn of a control seat is given back, once its document says so.
async fn carry_back(bus: &Bus, doc: &mut Record) -> Result<()> {
    give_back::reopen(bus, &doc.value).await?;
    let mut next = doc.value.clone();
    give_back::take(&mut next)?;
    doc.save(bus, next).await
}

async fn undo(bus: &Bus, doc: &mut Record) -> Result<bool> {
    // Interrupted between the seat write and the note write. That claim may
    // still land: fence it before the reservation goes, and look again where
    // it has.
    let landed = if list(&doc.value["turn"], "notes").len() == 1 {
        work::admitted(bus, &doc.value).await?;
        admission(bus, &doc.value).await?.is_some()
    } else {
        gather::fence(bus, &doc.value).await?
    };
    if landed {
        return Ok(false);
    }
    let mut next = doc.value.clone();
    next.as_object_mut().unwrap().remove("turn");
    doc.save(bus, next).await?;
    Ok(true)
}

impl SeatRt {
    pub async fn finish(&mut self, bus: &Bus, out: Result<TurnOut>) -> Result<()> {
        self.done = Some(out.unwrap_or_else(|error| {
            tracing::warn!("a turn of {} gave no result: {error}", self.cfg.name);
            TurnOut::crashed(&error)
        }));
        self.end(bus).await
    }

    /// Write the end of the turn that finished. Its result is kept until that is
    /// written, and while the seat's document cannot be read nothing is.
    pub(super) async fn end(&mut self, bus: &Bus) -> Result<()> {
        if self.held.is_some() || self.done.is_none() {
            return Ok(());
        }
        if self.running.as_ref().is_some_and(|r| r.topic.is_some()) {
            let (Some(run), Some(out)) = (self.running.take(), self.done.take()) else {
                return Ok(());
            };
            return self.finish_topic(bus, run, out).await;
        }
        let mut doc = bus.record(&self.doc).await?;
        let (Some(run), Some(out)) = (&self.running, &self.done) else {
            anyhow::bail!("no running turn")
        };
        // Without the turn, what became of its notes says whether it was given back: the
        // answer to that write can have been lost.
        let id = json!(run.id);
        let back = match &out.unstarted {
            Some(undo) if doc.value["turn"]["id"] == id => {
                let mut next = doc.value.clone();
                give_back::mark(&mut next, undo);
                if next != doc.value {
                    doc.save(bus, next).await?;
                }
                carry_back(bus, &mut doc).await?;
                true
            }
            Some(undo) => give_back::over(bus, &id, undo).await?,
            None => false,
        };
        if back {
            tracing::info!("the turn {} never ran, and is given back", run.id);
        } else if doc.value["turn"]["id"] == id {
            let next = doc.value.clone();
            decide(bus, &mut doc, next, out).await?;
        } else {
            // Whoever made the document readable again took the turn out of it.
            ensure!(self.renewed, "lost turn");
            tracing::warn!("the end of {} was decided for it", run.id);
            publish_owed(bus, &mut doc).await?;
        }
        let sends = doc.value.get("events").is_some();
        let keeps = |d: &Delivery| {
            let msg = d.message.as_ref();
            back || msg.is_ok_and(|msg| deputy::keeps(&doc.value, &msg.env.id))
        };
        let kept: Vec<bool> = run.deliveries().map(keeps).collect();
        drop(doc);
        self.done = None;
        self.renewed = false;
        let run = self.running.take().context("no running turn")?;
        self.activity.turn_ended(bus.hub.clock().now());
        self.desk.running = None;
        let first = run.delivery.context("no note")?;
        for (delivery, kept) in std::iter::once(first).chain(run.more).zip(kept) {
            if kept {
                held::queue(&mut self.pending, delivery);
            } else {
                delivery.ack().await?;
            }
        }
        if !sends {
            return Ok(());
        }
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

/// The end that a bind over a running turn decides. Its bridge does not
/// answer, so nothing is known of its round end.
pub(super) fn displaced(turn: &Value, now: Time) -> Result<Value> {
    let out = TurnOut {
        outcome: "displaced".into(),
        ending: None,
        model_ran: false,
        diagnostics: Default::default(),
        last_message: None,
        result: Value::Null,
        said: Default::default(),
        unstarted: None,
    };
    let mut body = out.end_event(turn, now)?;
    // A writing start ends writing, at the same head and binding. What the
    // displaced turn did is not known: as far as the task's branch shows,
    // its link moved nothing.
    if body["can_write"] == true {
        work::unmoved(turn, &mut body);
    }
    Ok(work::row(turn, body, false))
}

async fn decide(bus: &Bus, doc: &mut Record, next: Value, out: &TurnOut) -> Result<()> {
    let next = decided(bus, next, out)?;
    doc.save(bus, next).await?;
    publish_owed(bus, doc).await
}

/// A control seat's document with the end of its turn, and with what follows where a turn
/// of the deputy died.
pub(super) fn decided(bus: &Bus, mut next: Value, out: &TurnOut) -> Result<Value> {
    let turn = next
        .as_object_mut()
        .unwrap()
        .remove("turn")
        .context("no turn")?;
    let event = out.end_event(&turn, bus.hub.clock().now())?;
    bus.check("evt.bridge.turn.v3", &event)?;
    let mut end =
        json!({"id":turn["end_id"],"body":event,"model_ran":out.model_ran,"published":false});
    if let Some(about) = turn.get("about") {
        end["about"] = about.clone();
    }
    if let Some(row) = gather::died(&turn, out) {
        deputy::owe(&mut next, row);
    }
    match deputy::died(&next, &turn, out)? {
        Some(deputy::Died::Again(row)) => deputy::owe(&mut next, row),
        Some(deputy::Died::Unsure(row)) => {
            bus.check("evt.bridge.note.v1", &row["notice"])?;
            deputy::doubt(&mut next, row);
        }
        Some(deputy::Died::Over(notice)) => {
            bus.check("evt.bridge.note.v1", &notice)?;
            end["died"] = notice;
        }
        None => {}
    }
    // The end of a turn of the deputy that died in doubt stays until that is decided.
    let open: Vec<_> = list(&next, "undecided")
        .iter()
        .map(|row| row["turn"].clone())
        .collect();
    let turns = next.as_object_mut().unwrap().entry("turns");
    let turns = turns.or_insert(json!([])).as_array_mut().unwrap();
    // A marked end is on the hub, and a control seat needs it no more. In this
    // write, so that the document never holds it beside the new one.
    turns.retain(|t| {
        t["published"] != true || t["untold"] == true || open.contains(&t["body"]["id"])
    });
    turns.push(end);
    Ok(next)
}

/// Whether `body`, a start or an end, is of a control seat's own turn.
fn own(value: &Value, body: &Value) -> bool {
    body["seat"] == value["seat"] && body["can_write"] == false && body.get("binding").is_none()
}

/// Whether a decided end, or what became of its note since, is still to be published.
pub(super) fn unstated(end: &Value) -> bool {
    end["published"] == false || end["untold"] == true
}

/// Whether the turns in a control seat's document can be recovered from it: what
/// [`recover`] would refuse is found before the claim is written.
pub(super) fn readable(bus: &Bus, value: &Value) -> bool {
    let turns = list(value, "turns").iter();
    let mut owed = turns.filter(|end| unstated(end));
    let stated = |end: &Value| {
        own(value, &end["body"])
            && stored_about(end).is_ok()
            && bus.check("evt.bridge.turn.v3", &end["body"]).is_ok()
    };
    let told = |end: &Value| {
        let notice = end.get("died");
        notice.is_none_or(|notice| bus.check("evt.bridge.note.v1", notice).is_ok())
    };
    owed.all(|end| stated(end) && told(end))
        && value.get("turn").is_none_or(|turn| {
            let notes = list(turn, "notes").len();
            notes > 0
                && dated(turn)
                && stored_about(turn).is_ok()
                && match turn.get("start") {
                    Some(start) => own(value, start) && startable(bus, turn),
                    None => notes == 1 && missing::noticed(bus, value).is_ok(),
                }
        })
}

pub(super) async fn publish_owed(bus: &Bus, doc: &mut Record) -> Result<()> {
    let Some(ends) = doc.value["turns"].as_array() else {
        return Ok(());
    };
    let mut next = doc.value.clone();
    for (i, end) in ends.iter().enumerate().filter(|(_, e)| unstated(e)) {
        let id = end["id"].as_str().context("no end id")?;
        ensure!(own(&doc.value, &end["body"]), "foreign turn");
        // One that the hub confirmed can have left it since, and is not stated twice.
        if end["published"] == false {
            let about = stored_about(end)?;
            bus.publish_checked(
                "evt.bridge.turn",
                3,
                id,
                &end["body"],
                about.as_ref(),
                Some(doc),
            )
            .await?;
        }
        if let Some(notice) = end.get("died") {
            let id = format!("died-{:x}", Sha256::digest(id));
            bus.publish_checked("evt.bridge.note", 1, &id, notice, None, Some(doc))
                .await?;
        }
        next["turns"][i]["published"] = json!(true);
        if let Some(end) = next["turns"][i].as_object_mut() {
            end.remove("untold");
        }
    }
    if next != doc.value {
        doc.save(bus, next).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A control seat keeps its newest end, and beside it only the ends that something is
    /// still open of: a deputy's death in doubt, or one that is not told yet.
    #[tokio::test(start_paused = true)]
    async fn an_end_stays_while_what_follows_it_is_open() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let bus = Bus {
            hub: p.connect("bridge.first"),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let seat = json!({"kind":"control","name":"deputy"});
        let id = |n: usize| format!("20261219T120000Z-first-deputy-{n}");
        let start = |n: usize| {
            json!({"phase":"started","id":id(n),"host":"first","seat":seat,
                "role":deputy::ROLE,"family":"gpt","can_write":false,"notes":[{"id":"one"}],
                "started_at":"20261219T120000Z"})
        };
        let now = bus.hub.clock().now();
        let end = |n: usize| {
            let turn = json!({"start":start(n),"started_at":"20261219T120000Z"});
            let body = TurnOut::failed("restart").end_event(&turn, now).unwrap();
            json!({"id":format!("end-{n}"),"body":body,"model_ran":false,"published":true})
        };
        let turn = json!({"id":id(3),"started_at":"20261219T120000Z","notes":["one"],
            "end_id":"end-3","start":start(3)});
        let doubt = json!({"note":"two","turn":id(2),"events":["draft"]});
        let value = json!({"seat":seat,"serving":"first","turns":[end(1), end(2)],
            "undecided":[doubt],"turn":turn});
        let name = seat::document("deputy");
        let revision = bus.hub.doc_create(&name, value.clone()).await.unwrap();
        let mut doc = Record {
            name,
            revision: Some(revision),
            value: value.clone(),
            lease: None,
            writing: None,
        };
        let mut out = TurnOut::failed("restart");
        (out.outcome, out.ending) = ("clean".into(), None);
        decide(&bus, &mut doc, value, &out).await.unwrap();
        let kept: Vec<_> = list(&doc.value, "turns").iter().map(|t| &t["id"]).collect();
        assert_eq!(kept, ["end-2", "end-3"]);
    }

    #[test]
    fn turn_about_keeps_only_matching_repo_issue_and_pr() {
        let head = "1111111111111111111111111111111111111111";
        let note = |about: Option<kit::About>| {
            let mut draft = Draft::new("note.review", json!({}));
            if let Some(about) = about {
                draft = draft.about(about);
            }
            let (env, body) = draft.stamp("coordinator", &kit::ScriptedClock::at_epoch());
            Message {
                env,
                body,
                place: kit::Place::new("notes", 1),
            }
        };
        let task = json!({"repo":"demo","issue":12});
        let full = note(Some(kit::About {
            repo: Some("demo".into()),
            issue: Some(12),
            pr: Some(40),
            head: Some(head.into()),
            ask: Some("ask-1".into()),
            step: Some("step-1".into()),
            ..Default::default()
        }));
        assert_eq!(
            turn_about(&full, &task),
            Some(kit::About {
                repo: Some("demo".into()),
                issue: Some(12),
                pr: Some(40),
                ..Default::default()
            })
        );
        let direct = note(Some(kit::About {
            repo: Some("demo".into()),
            pr: Some(40),
            ..Default::default()
        }));
        assert_eq!(
            turn_about(&direct, &Value::Null),
            Some(kit::About {
                repo: Some("demo".into()),
                pr: Some(40),
                ..Default::default()
            })
        );
        // Foreign repo or issue relative to the turn's task is dropped.
        let other_repo = note(Some(kit::About {
            repo: Some("other".into()),
            pr: Some(40),
            ..Default::default()
        }));
        assert_eq!(turn_about(&other_repo, &task), None);
        let other_issue = note(Some(kit::About {
            repo: Some("demo".into()),
            issue: Some(99),
            pr: Some(40),
            ..Default::default()
        }));
        assert_eq!(turn_about(&other_issue, &task), None);
        let ask_only = note(Some(kit::About {
            ask: Some("ask-1".into()),
            ..Default::default()
        }));
        assert_eq!(turn_about(&ask_only, &task), None);
        assert_eq!(turn_about(&note(None), &task), None);

        // stored_about accepts absent, empty, and valid objects, and rejects malformed ones.
        assert_eq!(stored_about(&json!({})).unwrap(), None);
        assert_eq!(stored_about(&json!({"about":{}})).unwrap(), None);
        let row = json!({"about":{"repo":"demo","issue":12,"pr":40}});
        assert_eq!(
            stored_about(&row).unwrap(),
            Some(kit::About {
                repo: Some("demo".into()),
                issue: Some(12),
                pr: Some(40),
                ..Default::default()
            })
        );
        for bad in [
            json!({"about":"bad"}),
            json!({"about":null}),
            json!({"about":{"pr":0}}),
            json!({"about":{"repo":"bad repo"}}),
            json!({"about":{"repo":"demo","extra_field":1}}),
        ] {
            assert!(stored_about(&bad).is_err(), "{bad}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn inherited_turns_keep_the_original_admission_and_reply() {
        for (role, conflict) in [
            ("architect", ""),
            ("designer", ""),
            ("deputy", ""),
            ("designer", "start"),
            ("designer", "ended"),
            ("designer", "note"),
        ] {
            let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
            let tester = p.connect(&p.identity("tester"));
            let bus = Bus {
                hub: p.connect("bridge.first"),
                contracts: Arc::new(Mutex::new(p.contracts)),
                publications: Default::default(),
                bound: Default::default(),
                senders: Default::default(),
                link: None,
            };
            let seat = json!({"kind":"control","name":"desk"});
            let id = "20261219T120000Z-first-desk-2";
            let earlier = "20261219T120000Z-first-desk-1";
            let mut turn =
                json!({"id":id,"started_at":"20261219T120000Z","notes":["one"],"end_id":"end"});
            let mut taken = json!({"note":"one","seat":seat,"state":"taken","kind":"note.distil","sender":"coordinator"});
            let mut start = json!({"phase":"started","id":id,"host":"first","seat":seat,
                "role":role,"family":"gpt","can_write":false,"notes":[{"id":"one"}],
                "started_at":"20261219T120000Z"});
            let admitted = if role == "architect" {
                turn["again"] = json!({"turn":earlier,"note":"one"});
                earlier
            } else {
                id
            };
            if role == "designer" {
                taken["kind"] = json!("note.test");
                taken["sender"] = json!(tester.identity());
                taken["task"] = json!({"repo":"demo","issue":12});
                start["task"] = taken["task"].clone();
                turn["matched"] = json!({"one":{"id":"ask-a","kind":"test"}});
            } else {
                if role == "deputy" {
                    turn["spoke"] = json!(["said"]);
                }
                bus.hub
                    .publish(
                        Draft::new("evt.bridge.note", by_turn(&taken, admitted))
                            .id(notice_id(admitted)),
                    )
                    .await
                    .unwrap();
            }
            bus.hub
                .publish(Draft::new("evt.bridge.note", taken.clone()).id(taken_id("desk", "one")))
                .await
                .unwrap();
            let admission = json!({"end":{"turn":admitted}});
            if role == "designer" {
                let mut conflict = json!({"seat":seat,"turn":turn});
                conflict["turn"]["notice"] = taken.clone();
                conflict["turn"]["notice"]["task"]["issue"] = json!(13);
                assert!(
                    MissingStart::read(&bus, &conflict, &admission)
                        .await
                        .is_err()
                );
            }
            if !conflict.is_empty() {
                turn["task"] = taken["task"].clone();
                turn["about"] = json!({"repo":"demo","issue":12,"pr":41});
                let value = json!({"seat":seat,"turn":turn});
                let mut plan = MissingStart::read(&bus, &value, &admission).await.unwrap();
                let wrong = kit::About {
                    ask: Some("ask-b".into()),
                    ..Default::default()
                };
                match conflict {
                    "start" => {
                        let about = kit::About {
                            repo: Some("demo".into()),
                            issue: Some(13),
                            pr: Some(40),
                            ..Default::default()
                        };
                        bus.hub
                            .publish(
                                Draft::new("evt.bridge.turn", start)
                                    .v(3)
                                    .id(id)
                                    .about(about),
                            )
                            .await
                            .unwrap();
                    }
                    "ended" => {
                        let draft = Draft::new("evt.bridge.note", by_turn(&taken, id))
                            .id(notice_id(id))
                            .about(wrong);
                        bus.hub.publish(draft).await.unwrap();
                    }
                    _ => {
                        let draft =
                            Draft::new("note.test", json!({}))
                                .id("one")
                                .about(kit::About {
                                    repo: Some("demo".into()),
                                    issue: Some(12),
                                    ..wrong
                                });
                        tester.send_note("desk", draft).await.unwrap();
                    }
                }
                if conflict != "note" {
                    // The competing event appeared after the first read.
                    assert!(plan.publish(&bus, &mut turn, None).await.is_err());
                }
                // The same evidence is retained on the next takeover.
                let error = MissingStart::read(&bus, &value, &admission)
                    .await
                    .err()
                    .expect("conflicting evidence was accepted");
                if conflict == "note" {
                    assert_eq!(error.to_string(), "wrong admitted ask");
                }
                continue;
            }
            bus.hub
                .publish(Draft::new("evt.bridge.turn", start).v(3).id(id))
                .await
                .unwrap();
            for _ in 0..2 {
                let mut value = json!({"seat":seat,"turn":turn});
                let mut plan = MissingStart::read(&bus, &value, &admission).await.unwrap();
                let restored = plan.publish(&bus, &mut value["turn"], None).await.unwrap();
                value["turn"]["start"] = restored;
                value["turn"]["notice"] = plan.notice();
                let next = decided(&bus, value, &TurnOut::failed("restart")).unwrap();
                assert_eq!(next["turns"][0]["body"]["ending"]["kind"], "restart");
                assert_eq!(next["turns"][0]["id"], "end");
            }
            if role == "architect" {
                assert!(bus.hub.fetch(&notice_id(id)).await.unwrap().is_none());
            } else if role == "designer" {
                let event = bus.hub.fetch(&notice_id(id)).await.unwrap().unwrap();
                assert_eq!(event.env.about.unwrap().ask.as_deref(), Some("ask-a"));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_suspended_publisher_cannot_repeat_an_end_after_takeover() {
        for at_send in [false, true] {
            suspended_publisher(at_send).await;
        }
    }

    async fn suspended_publisher(at_send: bool) {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let first = Bus {
            hub: p.connect("bridge.first"),
            contracts: Arc::new(Mutex::new(
                Contracts::open(&["../../contracts".into()]).unwrap(),
            )),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let second = Bus {
            hub: p.connect("bridge.second"),
            ..first.clone()
        };
        let name = seat::document("desk");
        let seat = json!({"kind":"control","name":"desk"});
        let turn = json!({"id":"20261219T120000Z-first-desk-1","end_id":"end",
            "started_at":"20261219T120000Z","notes":["one"],
            "start":{"phase":"started","id":"20261219T120000Z-first-desk-1",
            "host":"first","seat":seat,"role":"designer","family":"gpt",
            "can_write":false,"notes":[{"id":"one"}],"started_at":"20261219T120000Z"}});
        let value = decided(
            &first,
            json!({"seat":seat,"serving":"first","turn":turn}),
            &TurnOut::failed("restart"),
        )
        .unwrap();
        let revision = first.hub.doc_create(&name, value.clone()).await.unwrap();
        let mut old = Record {
            name: name.clone(),
            revision: Some(revision),
            value: value.clone(),
            lease: None,
            writing: None,
        };
        let gate = if at_send {
            // Both checks have passed. Only the storage condition remains.
            p.hub.gate("publish:evt.bridge.turn")
        } else {
            p.hub.gate(&format!("get:{name}"))
        };
        let pending = tokio::spawn(async move { publish_owed(&first, &mut old).await });
        gate.reached().await;
        p.clock.advance(chrono::Duration::minutes(2));
        let mut value = value;
        value["serving"] = json!("second");
        let revision = second
            .hub
            .doc_update(&name, value.clone(), revision)
            .await
            .unwrap();
        let mut live = Record {
            name: name.clone(),
            revision: Some(revision),
            value,
            lease: None,
            writing: None,
        };
        // A different event can also advance the tail. The current
        // holder must retry that conflict and finish marking its end.
        let sending = p.hub.gate("publish:evt.bridge.turn");
        let advance_tail = async {
            sending.reached().await;
            let body = json!({"seat":seat,"note":"other","state":"taken",
                "kind":"note.distil","sender":"coordinator"});
            second
                .hub
                .publish(Draft::new("evt.bridge.note", body).id("other-taken"))
                .await
                .unwrap();
            sending.open();
        };
        let (published, ()) = tokio::join!(publish_owed(&second, &mut live), advance_tail);
        published.unwrap();
        p.clock.advance(chrono::Duration::hours(25));
        gate.open();
        assert!(pending.await.unwrap().is_err());
        assert_eq!(
            p.hub
                .stored()
                .iter()
                .filter(|e| e.subject == "evt.bridge.turn")
                .count(),
            1
        );
        let saved = second.hub.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(Some(saved.revision), live.revision);
        assert_eq!(saved.value["turns"][0]["published"], true);
    }

    #[tokio::test(start_paused = true)]
    async fn control_turn_publishes_and_replays_admitted_note_about() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let bus = Bus {
            hub: p.connect("bridge.first"),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let cfg = SeatConfig {
            name: "desk".into(),
            role: "architect".into(),
            binding: json!({"host":"first","family":"claude"}),
            text: String::new(),
        };
        let (env, body) = Draft::new("note.signoff", json!({"text":"Sign off"}))
            .id("sign-1")
            .about(kit::About {
                repo: Some("demo".into()),
                issue: Some(12),
                pr: Some(40),
                head: Some("1111111111111111111111111111111111111111".into()),
                ..Default::default()
            })
            .stamp("coordinator", bus.hub.clock().as_ref());
        let msg = Message {
            env,
            body,
            place: kit::Place::new("notes", 1),
        };
        let job = Job::new(&cfg, &Value::Null, 1, &msg, 1, bus.hub.clock().now());
        let expected = kit::About {
            repo: Some("demo".into()),
            issue: Some(12),
            pr: Some(40),
            ..Default::default()
        };
        assert_eq!(job.turn["about"], json!(expected));

        // Publish start and verify idempotent replay checks envelope about.
        job.publish(&bus).await.unwrap();
        let started = bus.hub.fetch(&job.id).await.unwrap().unwrap();
        assert_eq!(started.env.about.as_ref(), Some(&expected));
        job.publish(&bus).await.unwrap();
        let mut wrong = job.turn.clone();
        wrong["about"]["pr"] = json!(41);
        assert!(publish_start(&bus, &wrong).await.is_err());
        wrong.as_object_mut().unwrap().remove("start");
        let admission = json!({"end":{"turn":job.id}});
        let inherited = json!({"seat":cfg.seat(),"turn":wrong});
        assert!(
            MissingStart::read(&bus, &inherited, &admission)
                .await
                .is_err()
        );
        let mut matching = inherited;
        matching["turn"]["about"]["pr"] = json!(40);
        assert!(
            MissingStart::read(&bus, &matching, &admission)
                .await
                .is_ok()
        );

        // Decide and publish end: carries the same envelope about.
        let name = seat::document("desk");
        let value = json!({"seat":cfg.seat(),"serving":"first","turn":job.turn});
        let revision = bus.hub.doc_create(&name, value.clone()).await.unwrap();
        let mut doc = Record {
            name,
            revision: Some(revision),
            value: value.clone(),
            lease: None,
            writing: None,
        };
        let mut out = TurnOut::failed("restart");
        (out.outcome, out.ending) = ("clean".into(), None);
        decide(&bus, &mut doc, value, &out).await.unwrap();
        let end_id = job.turn["end_id"].as_str().unwrap();
        let ended = bus.hub.fetch(end_id).await.unwrap().unwrap();
        assert_eq!(ended.env.about.as_ref(), Some(&expected));

        // Malformed stored about fails readable() before claim/publication.
        let mut bad = doc.value.clone();
        bad["turns"][0]["published"] = json!(false);
        bad["turns"][0]["about"] = json!({"pr":0});
        assert!(!readable(&bus, &bad));
    }

    /// The controller's note of a failure of main names a repository and a head, and no task
    /// (contracts/README.md, "The controller's note of a failure"): it opens no topic, and
    /// roles gets it whole, in a turn of the seat's own.
    #[tokio::test(start_paused = true)]
    async fn a_failure_of_main_is_a_turn_of_the_controllers_own() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let (examples, _) = p.contracts.examples("note.main-failure.v1").unwrap();
        assert!(!examples.is_empty());
        let bus = Bus {
            hub: p.connect("bridge.first"),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let cfg = SeatConfig {
            name: "controller".into(),
            role: "controller".into(),
            binding: json!({"host":"first","runtime":"claude","family":"claude",
                "account":"login","model":"model-a"}),
            text: "Read main's failures.".into(),
        };
        for example in examples {
            let note = example.value;
            let bytes = serde_json::to_vec(&note).unwrap();
            let msg = Message::decode(&bytes, kit::Place::new("notes", 7)).unwrap();
            assert_eq!(topics::name("controller", &msg).unwrap(), None);
            let now = bus.hub.clock().now();
            let job = Job::new(&cfg, &json!([]), 3, &msg, 1, now);
            let request = json!({"turn_id":job.id,"seat":{"kind":"control","name":"controller"},
                "role":"controller","binding":cfg.binding,"target":{"kind":"inbox"},"topics":[],
                "notes":[{"seq":7,"delivery":1,"note":note}],
                "rules":{"revision":3,"text":cfg.text}});
            assert_eq!(job.request, request);
            let ending = json!({"kind":"refused","why":"played"});
            let record = json!({"phase":"failed","id":job.id,"host":"first","seat":cfg.seat(),
                "started_at":job.turn["started_at"],"ended_at":utc_stamp(now),"notes":[],
                "family":"claude","can_write":false,"outcome":"failed","ending":ending});
            let result = json!({"outcome":"failed","messages":[],"record":record,
                "failure":{"turn_id":job.id,"why":"played","ending":ending}});
            let turn = json!({"args":["--request","turn.json","--json"],"request":job.request,
                "exit":0,"result":result});
            bus.check("cmd.roles.turn.v3", &turn).unwrap();

            assert!(startable(&bus, &job.turn));
            assert!(job.turn.get("task").is_none());
            job.publish(&bus).await.unwrap();
            let started = bus.hub.fetch(&job.id).await.unwrap().unwrap();
            assert_eq!(started.body["notes"][0]["kind"], "main-failure");
            assert!(started.body.get("task").is_none());
            let about = json!(started.env.about.unwrap());
            assert_eq!(about, json!({"repo":note["env"]["about"]["repo"]}));
        }
    }
}
