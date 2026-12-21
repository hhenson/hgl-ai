//! One turn of a worker or of a topic: its request, its guarded start, and the
//! single write that decides its end. A bind can move the seat between any two
//! writes, so each of them checks the turn or the binding it was made for.
use super::*;
use bindings::list;
use sha2::{Digest, Sha256};

fn digest(parts: &[&str]) -> String {
    hex::encode(Sha256::digest(parts.join("\0")))
}

/// The part of a turn id for the seat. The id has no room for a long key.
fn token(name: &str) -> String {
    let token = name.split_once('.').map_or(name, |(_, rest)| rest);
    if token.len() <= 64 {
        token.replace('.', "-")
    } else {
        digest(&[name])[..32].into()
    }
}

fn handoff_doc(name: &str) -> String {
    format!("doc.bridge.handoff.{name}")
}

pub(super) fn ends_task(msg: &Message) -> bool {
    matches!(msg.env.kind.as_str(), "note.landed" | "note.closed")
        && msg.env.sender == "coordinator"
}

/// The seat with the binding in force, as a turn's request and events name it.
/// `row` is the control seat of a topic.
pub(super) fn config(
    name: &str,
    value: &Value,
    rules: &Value,
    row: Option<&SeatConfig>,
) -> Result<SeatConfig> {
    let bound = bindings::in_force(value).context("no binding")?;
    let mut binding = json!({"number":bound["number"],"host":bound["host"]});
    for key in ["account", "model", "session", "level"] {
        if let Some(value) = bound.get(key) {
            binding[key] = value.clone();
        }
    }
    let role = if let Some(row) = row {
        for key in ["runtime", "family", "effort", "profile"] {
            if let Some(value) = row.binding.get(key) {
                binding[key] = value.clone();
            }
        }
        row.role.clone()
    } else {
        let seat = seat::parts(name)?;
        let kit::hub::Seat::Worker { role, .. } = &seat else {
            anyhow::bail!("not a worker");
        };
        if let (Some(account), Some(model)) =
            (binding["account"].as_str(), binding["model"].as_str())
        {
            let account = &rules["accounts"][account];
            let family = &rules["models"][model]["family"];
            ensure!(
                account["host"] == binding["host"] && account["runtime"].is_string(),
                "the binding's account is not on its host"
            );
            ensure!(family.is_string(), "the binding's model has no family");
            let runtime = account["runtime"].clone();
            binding["family"] = family.clone();
            binding["runtime"] = runtime;
        } else {
            ensure!(role == "pin", "the binding has no account or model");
        }
        seat::role(role).into()
    };
    if binding["model"].is_string() {
        binding["index"] = json!(0);
    }
    Ok(SeatConfig {
        name: name.into(),
        role,
        binding,
        text: row.map(|r| r.text.clone()).unwrap_or_default(),
    })
}

/// What a turn is started from: a note, or a round end that is owed.
pub(super) struct Order<'a> {
    pub cfg: &'a SeatConfig,
    pub value: &'a Value,
    /// The control seat of a topic, and its open topics.
    pub control: Option<(&'a SeatConfig, Value)>,
    pub note: Option<(&'a Message, u64)>,
    pub rules: u64,
}

/// The head that the last writer of this seat left, where it is known.
fn last_head(value: &Value) -> Option<Value> {
    for turn in list(value, "turns").iter().rev() {
        let owed = &turn["owed"];
        for head in [
            &owed["done"]["body"]["end_head"],
            &owed["committed"],
            &turn["body"]["end_head"],
        ] {
            if head.is_string() {
                return Some(head.clone());
            }
        }
        if owed.is_object() {
            return None;
        }
    }
    bindings::in_force(value)?.get("carried").cloned()
}

/// The task's text. A long thread is kept in parts. A session reads one text.
async fn thread(bus: &Bus, task: &Value) -> Result<Option<Value>> {
    let key = format!(
        "doc.state.thread.{}.{}",
        task["repo"].as_str().context("no repository")?,
        task["issue"]
    );
    let Some(first) = bus.hub.doc_get(&key).await? else {
        return Ok(None);
    };
    let mut text = first.value;
    let parts = text["parts"].as_u64().unwrap_or(1);
    for part in 2..=parts {
        let Some(more) = bus.hub.doc_get(&format!("{key}.{part}")).await? else {
            return Ok(None);
        };
        for field in ["comments", "reviews"] {
            if let Some(items) = more.value[field].as_array() {
                let fields = text.as_object_mut().context("invalid thread")?;
                fields
                    .entry(field)
                    .or_insert(json!([]))
                    .as_array_mut()
                    .context("invalid thread")?
                    .extend(items.iter().cloned());
            }
        }
    }
    if let Some(fields) = text.as_object_mut() {
        fields.remove("part");
        fields.remove("parts");
    }
    Ok(Some(json!({"revision":first.revision.0,"text":text})))
}

/// The notes of the seat's earlier turns that the hub still holds, each whole.
async fn history(bus: &Bus, value: &Value) -> Result<Vec<Value>> {
    let mut notes = Vec::new();
    for turn in list(value, "turns") {
        for id in list(&turn["body"], "notes")
            .iter()
            .filter_map(|n| n["id"].as_str())
        {
            if let Some(msg) = bus.hub.fetch(id).await? {
                notes.push(msg.to_json());
            }
        }
    }
    Ok(notes)
}

impl Order<'_> {
    /// None while a new session has no text of its task to start from.
    pub async fn job(&self, bus: &Bus) -> Result<Option<Job>> {
        let (cfg, value) = (self.cfg, self.value);
        let now = bus.hub.clock().now();
        let host = bus.host()?;
        let seat = seat::parts(&cfg.name)?;
        let task = seat::task(&seat);
        let worker = matches!(seat, kit::hub::Seat::Worker { .. });
        let last = self.note.is_some_and(|(msg, _)| ends_task(msg));
        let session = cfg.binding.get("session");
        // The clearing turn of a worker runs no model, and a topic's text
        // may not be folded yet for a task that is only being designed.
        let models = cfg.binding["model"].is_string() && self.note.is_some() && !(worker && last);
        let text = if models && session.is_none() {
            let text = thread(bus, &task).await?;
            if text.is_none() && worker {
                return Ok(None);
            }
            text
        } else {
            None
        };
        let owing = worker
            .then(|| bindings::owing(value, host).next())
            .flatten();
        ensure!(self.note.is_some() || owing.is_some(), "nothing to do");

        let at = utc_stamp(now);
        let id = format!("{at}-{host}-{}-{}", token(&cfg.name), new_id());
        let role = match &seat {
            kit::hub::Seat::Worker { role, .. } => role.as_str(),
            _ => "",
        };
        let own = self.note.is_some() && !last;
        let can_write = own && matches!(role, "impl" | "pin");
        let mut start = json!({"id":id,"phase":"started","started_at":at,"seat":seat,
            "role":cfg.role,"task":task,"binding":cfg.binding["number"],"host":host,
            "family":null,"can_write":can_write,"notes":[]});
        if models {
            cfg.stamp_binding(&mut start);
        }
        let mut target = json!({"kind":"inbox"});
        if worker {
            target = json!({"kind":"tree","repo":task["repo"],"issue":task["issue"]});
            start["target"] = target.clone();
            if matches!(role, "debug" | "test") {
                target["tree"] = json!(seat::tree(&seat, host));
            }
        }
        if (can_write || self.note.is_none())
            && let Some(head) = last_head(value)
        {
            start["start_head"] = head;
        }
        if list(value, "turns").is_empty() {
            let bound = bindings::in_force(value).context("no binding")?;
            for key in ["carried", "wrote"] {
                if let Some(value) = bound.get(key) {
                    start[key] = value.clone();
                }
            }
        }
        let mut request = json!({"turn_id":id,"seat":seat,"role":cfg.role,"binding":cfg.binding,
            "target":target});
        // `round`: a restart cannot tell what this turn left in its tree.
        let mut turn = json!({"id":id,"started_at":at,"notes":[],"end_id":new_id(),"task":task,
            "binding":cfg.binding["number"],
            "round":own && matches!(role, "impl" | "pin" | "debug" | "test")});
        if let Some((msg, delivered)) = self.note {
            let from = msg
                .env
                .from_seat()
                .map_or(json!(msg.env.sender), |seat| json!(seat));
            let kind = msg.env.kind.trim_start_matches("note.");
            start["notes"] = json!([{"id":msg.env.id,"seq":msg.place.seq,"kind":kind,"from":from}]);
            turn["notes"] = json!([msg.env.id]);
            let to = msg.env.recipient().context("no recipient")?;
            turn["notice"] = completion::notice(&json!(to), msg);
            request["notes"] =
                json!([{"seq":msg.place.seq,"delivery":delivered,"note":msg.to_json()}]);
            if last {
                turn["ends_task"] = json!(msg.place.seq);
            }
        }
        if let Some(owing) = owing {
            request["owed"] = json!({"turn":owing["id"]});
            if let Some(why) = owing["owed"].get("refusal") {
                request["owed"]["refusal"] = why.clone();
            }
            turn["owed"] = owing["id"].clone();
            start["from_turn"] = owing["id"].clone();
        }
        if let Some(revision) = value["handoff"]["revision"].as_u64() {
            // Only the record at the named revision is in force.
            match bus
                .hub
                .doc_get_at(&handoff_doc(&cfg.name), Revision(revision))
                .await?
            {
                Some(doc) => {
                    request["handoff"] = json!({"revision":revision,"record":doc.value});
                }
                None => tracing::warn!("the handoff record of {} is gone", cfg.name),
            }
        }
        if let Some(text) = text {
            request["thread"] = text;
        }
        if models && session.is_none() {
            let notes = history(bus, value).await?;
            if !notes.is_empty() {
                request["history"] = json!(notes);
            }
        }
        if let Some((control, topics)) = &self.control {
            request["seat"] = control.seat();
            request["topic"] = json!({"seat":seat});
            if let Some(session) = session {
                request["topic"]["session"] = session.clone();
            }
            request["topics"] = topics.clone();
            if control.role == "controller" {
                request["rules"] = json!({"revision":self.rules,"text":control.text});
            }
        }
        turn["start"] = start;
        Ok(Some(Job { id, turn, request }))
    }
}

pub(super) enum Begun {
    Started,
    /// Nothing is written. The note waits for another look at the document.
    Not,
    /// The note has its end already.
    Over,
}

async fn withdraw(bus: &Bus, doc: &mut Record, id: &str) -> Result<()> {
    doc.amend(bus, &|value: &Value| {
        if value["turn"]["id"] != id {
            return Ok(None);
        }
        let mut next = value.clone();
        next.as_object_mut().unwrap().remove("turn");
        Ok(Some(next))
    })
    .await?;
    Ok(())
}

/// The write that starts a turn shows the binding in force on this host, no
/// other turn and every end before it marked. The note's end is second.
pub(super) async fn begin(
    bus: &Bus,
    doc: &Document,
    job: &Job,
    msg: Option<&Message>,
    rules: u64,
) -> Result<Begun> {
    let mut doc = doc.lock().await;
    doc.reload(bus).await?;
    let host = bus.host()?;
    let ready = bindings::in_force(&doc.value)
        .is_some_and(|b| b["host"] == host && b["number"] == job.turn["binding"])
        && doc.value.get("turn").is_none()
        && doc.value.get("ended").is_none()
        && doc.value["cleared"] != true
        && bindings::published(&doc.value);
    if !ready {
        return Ok(Begun::Not);
    }
    let mut note = None;
    if let Some(msg) = msg {
        let key = dispatch::note_key(&msg.env.id);
        let to = json!(msg.env.recipient());
        let old = bus.hub.doc_get(&key).await?;
        let mut value = json!({"seat":to,"note":msg.env.id,"seq":msg.place.seq});
        if let Some(old) = &old {
            bus.check("doc.bridge.note.v1", &old.value)?;
            ensure!(old.value["note"] == msg.env.id, "wrong note");
            if old.value.get("end").is_some() {
                return Ok(Begun::Over);
            }
            if old.value["seat"] != to {
                return Ok(Begun::Not);
            }
            value = old.value.clone();
        }
        value["end"] = json!({"kind":"turn","turn":job.id,"at":job.turn["started_at"]});
        note = Some((key, value, old.map(|d| d.revision)));
    }
    let mut next = doc.value.clone();
    next["turn"] = job.turn.clone();
    if !doc.save_if_current(bus, next).await? {
        return Ok(Begun::Not);
    }
    // A rule changed during admission. Process it in watch order.
    if !dispatch::current(bus, rules).await? {
        withdraw(bus, &mut doc, &job.id).await?;
        return Ok(Begun::Not);
    }
    if let Some((key, value, old)) = note {
        match bus.put(&key, value, old).await {
            Err(kit::HubError::Conflict { .. }) => {
                withdraw(bus, &mut doc, &job.id).await?;
                return Ok(Begun::Not);
            }
            other => {
                other?;
            }
        }
    }
    if let Some(msg) = msg {
        settle_answers(bus, &mut doc, &job.id, msg).await?;
    }
    job.publish(bus).await?;
    Ok(Begun::Started)
}

async fn settle_answers(bus: &Bus, doc: &mut Record, id: &str, msg: &Message) -> Result<()> {
    doc.amend(bus, &|value: &Value| {
        if value["turn"]["id"] != id {
            return Ok(None);
        }
        let mut next = value.clone();
        dispatch::clear_answers(&mut next, msg);
        Ok((next != *value).then_some(next))
    })
    .await?;
    Ok(())
}

/// Run the command of a turn that has begun. `name` is whose loop gets its end.
pub(super) fn run(
    bus: &Bus,
    opts: &Options,
    cfg: SeatConfig,
    doc: Document,
    job: Job,
    name: String,
    turns: &mut Turns,
) -> RunningTurn {
    let (decision, rx) = mpsc::channel(4);
    let warning = Arc::new(Mutex::new(None));
    let handler = note_send::Handler::new(bus.clone(), cfg, doc, job.id.clone(), warning.clone());
    let running = RunningTurn {
        id: job.id.clone(),
        delivery: None,
        topic: None,
        decision,
        warning,
        ending: false,
    };
    let program = opts.roles.clone();
    turns.spawn(async move { (name, role_service::turn(program, job, handler, rx).await) });
    running
}

/// End turns that this process no longer runs, and state what is not stated.
pub(super) async fn recover(bus: &Bus, doc: &Document) -> Result<()> {
    let value = {
        let mut doc = doc.lock().await;
        doc.reload(bus).await?;
        publish_ends(bus, &mut doc).await?;
        doc.value.clone()
    };
    let Some(turn) = value.get("turn") else {
        return Ok(());
    };
    ensure!(bindings::host(&value) == Some(bus.host()?), "seat not held");
    let id = turn["id"].as_str().context("missing turn id")?;
    if let Some(note) = turn["notes"][0].as_str() {
        if completion::admission(bus, &value).await?.is_none() {
            return withdraw(bus, &mut *doc.lock().await, id).await;
        }
        if let Some(msg) = bus.hub.fetch(note).await? {
            settle_answers(bus, &mut *doc.lock().await, id, &msg).await?;
        }
    }
    completion::publish_start(bus, turn).await?;
    finish(bus, doc, id, TurnOut::failed("restart")).await?;
    Ok(())
}

/// Write the handoff record, decide the end that names it, publish and mark.
/// False: a bind decided this turn's end, so this bridge states nothing.
pub(super) async fn finish(bus: &Bus, doc: &Document, id: &str, out: TurnOut) -> Result<bool> {
    let mut doc = doc.lock().await;
    doc.reload(bus).await?;
    if doc.value["turn"]["id"] != id {
        return Ok(false);
    }
    let handoff = match out.result.get("handoff") {
        Some(record) => Some(write_handoff(bus, &doc, record).await?),
        None => None,
    };
    let now = bus.hub.clock().now();
    let decided = doc
        .amend(bus, &|value: &Value| {
            if value["turn"]["id"] != id {
                return Ok(None);
            }
            Ok(Some(ended(value, &out, handoff, now)?))
        })
        .await?;
    if decided {
        publish_ends(bus, &mut doc).await?;
    }
    Ok(decided)
}

/// A turn whose model gave no part leaves the model's part as it was.
async fn write_handoff(bus: &Bus, doc: &Record, record: &Value) -> Result<Revision> {
    let key = handoff_doc(seat::name_of(&doc.name));
    let mut record = record.clone();
    if record.get("model").is_none()
        && let Some(at) = doc.value["handoff"]["revision"].as_u64()
        && let Some(old) = bus.hub.doc_get_at(&key, Revision(at)).await?
        && let Some(model) = old.value.get("model")
    {
        record["model"] = model.clone();
    }
    bus.check("doc.bridge.handoff.v1", &record)?;
    loop {
        let live = bus.hub.doc_get(&key).await?;
        match bus
            .put(&key, record.clone(), live.map(|d| d.revision))
            .await
        {
            Err(kit::HubError::Conflict { .. }) => continue,
            other => return Ok(other?),
        }
    }
}

/// The end's body, with what the round end left.
fn end_body(turn: &Value, out: &TurnOut, now: Time) -> Result<Value> {
    let mut body = out.end_event(turn, now)?;
    let result = &out.result;
    if result.is_null() {
        // The command gave no result. Its tree is unknown.
        if turn["round"] == true {
            body["forge_has"] = json!(false);
            body["owed_host"] = body["host"].clone();
        }
        return Ok(body);
    }
    let (record, end) = (&result["record"], &result["round_end"]);
    let ran = result.get("run").is_some()
        || record["family"].is_string()
        || (!record.is_object() && result["outcome"] == "failed");
    if !ran {
        body["family"] = Value::Null;
        for key in ["runtime", "model", "account", "effort"] {
            body.as_object_mut().unwrap().remove(key);
        }
    }
    if body["can_write"] == true {
        body["can_write"] = json!(match record["can_write"].as_bool() {
            Some(wrote) => wrote,
            None => ran || end.is_object(),
        });
    }
    if let Some(head) = record.get("start_head") {
        body["start_head"] = head.clone();
    }
    if turn["round"] != true && !end.is_object() {
        return Ok(body);
    }
    // Roles names a committed head only in its record. The round end's own
    // head is the prior link where the commit itself was refused.
    let head = if record.is_object() {
        &record["end_head"]
    } else {
        &end["head"]
    };
    if head.is_string() {
        body["end_head"] = head.clone();
    }
    let pushed = end["pushed"].as_bool().or(record["forge_has"].as_bool());
    if pushed == Some(true) {
        body["forge_has"] = json!(true);
    } else if pushed == Some(false) || body["can_write"] == true {
        body["forge_has"] = json!(false);
        body["owed_host"] = body["host"].clone();
    }
    Ok(body)
}

/// The one write that ends a turn, as a function of the document.
pub(super) fn ended(
    value: &Value,
    out: &TurnOut,
    handoff: Option<Revision>,
    now: Time,
) -> Result<Value> {
    let mut next = value.clone();
    let fields = next.as_object_mut().context("invalid seat")?;
    let turn = fields.remove("turn").context("no turn")?;
    if !fields.contains_key("turns") {
        fields.insert("turns".into(), json!([]));
    }
    let end_id = &turn["end_id"];
    let result = &out.result;
    let body = end_body(&turn, out, now)?;
    let mut end = json!({"id":end_id,"body":body,"model_ran":out.model_ran,"published":false});
    if let Some(host) = body.get("owed_host") {
        end["owed"] = json!({"host":host});
        if let Some(why) = result["round_end"].get("refusal") {
            end["owed"]["refusal"] = why.clone();
        }
        if let Some(head) = body.get("end_head") {
            end["owed"]["committed"] = head.clone();
        }
    }
    let turns = next["turns"].as_array_mut().context("invalid turns")?;
    if let Some(paid) = result.get("owed_end").filter(|o| o["turn"] == turn["owed"])
        && let Some(owing) = turns.iter_mut().find(|t| t["id"] == paid["turn"])
        && owing["owed"].get("done").is_none()
    {
        if paid["pushed"] == true {
            let (from, was) = (owing["id"].clone(), &owing["body"]);
            let body = json!({"phase":"round-end-done","id":was["id"],"host":was["host"],
                "seat":was["seat"],"task":was["task"],"binding":was["binding"],
                "family":was["family"],"end_head":paid["head"],"forge_has":true,
                "from_turn":from});
            let id = format!("done-{}", digest(&[from.as_str().context("no end id")?]));
            owing["owed"]["done"] = json!({"id":id,"body":body,"published":false});
        } else {
            if !list(paid, "commits").is_empty() {
                owing["owed"]["committed"] = paid["head"].clone();
            }
            if let Some(why) = paid.get("refusal") {
                owing["owed"]["refusal"] = why.clone();
            }
        }
    }
    turns.push(end);
    if let Some(revision) = handoff {
        next["handoff"] = json!({"revision":revision.0,"turn":turn["id"]});
    }
    if let Some(bound) = next["bindings"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .find(|b| b["number"] == turn["binding"])
    {
        if let Some(session) = result["run"].get("session") {
            bound["session"] = session.clone();
        }
        if let Some(layers) = result.get("layers") {
            bound["layers"] = layers.clone();
        }
        if result["run"]["result_ok"] == true && bound["proven"] != true {
            bound["proven"] = json!(true);
            bound["proven_by"] = end_id.clone();
        }
    }
    if let Some(seq) = turn.get("ends_task") {
        next["ended"] = json!({"seq":seq,"ended_at":utc_stamp(now)});
    }
    Ok(next)
}

/// Publish each end and each round end done under its own id, then mark it.
/// Any bridge may do so: the id and the body are the document's.
pub(super) async fn publish_ends(bus: &Bus, doc: &mut Record) -> Result<()> {
    let mut stated = Vec::new();
    for turn in list(&doc.value, "turns") {
        for part in [Some(turn), turn["owed"].get("done")].into_iter().flatten() {
            if part["published"] == true {
                continue;
            }
            ensure!(
                part["body"]["seat"] == doc.value["seat"] && part["body"]["binding"].is_u64(),
                "foreign turn"
            );
            let id = part["id"].as_str().context("no end id")?;
            bus.publish_once("evt.bridge.turn", 2, id, &part["body"])
                .await?;
            stated.push(part["id"].clone());
        }
    }
    if stated.is_empty() {
        return Ok(());
    }
    doc.amend(bus, &|value: &Value| {
        let mut next = value.clone();
        for turn in next["turns"].as_array_mut().into_iter().flatten() {
            if stated.contains(&turn["id"]) {
                turn["published"] = json!(true);
            }
            if stated.contains(&turn["owed"]["done"]["id"]) {
                turn["owed"]["done"]["published"] = json!(true);
            }
        }
        Ok((next != *value).then_some(next))
    })
    .await?;
    Ok(())
}
