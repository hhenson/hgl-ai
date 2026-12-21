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

/// A coordinator's note that the task is over.
pub(super) fn closes(msg: &Message) -> bool {
    matches!(msg.env.kind.as_str(), "note.landed" | "note.closed")
        && msg.env.sender == "coordinator"
}

/// The note that ends this seat's task. A closure of another task ends nothing.
pub(super) fn ends_task(msg: &Message, seat: &kit::hub::Seat) -> bool {
    closes(msg) && dispatch::task(msg) == seat::task(seat)
}

/// A note for a worker or a topic that names another task, or a closure that
/// names none. Its turn would run in the wrong task.
pub(super) fn foreign(msg: &Message, seat: &kit::hub::Seat) -> bool {
    let task = dispatch::task(msg);
    (closes(msg) || !task.is_null()) && task != seat::task(seat)
}

/// The family that the rules give a model. A runtime never names it.
fn family(rules: &Value, model: &Value) -> Option<Value> {
    let family = &rules["models"][model.as_str()?]["family"];
    family.is_string().then(|| family.clone())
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
        for key in ["runtime", "effort", "profile"] {
            if let Some(value) = row.binding.get(key) {
                binding[key] = value.clone();
            }
        }
        // Only the rules' models, or the row's own family, say whose model it is.
        let explicit = list(rules, "seat")
            .iter()
            .find(|r| r["name"] == row.name)
            .map(|r| r["family"].clone())
            .filter(Value::is_string);
        binding["family"] = family(rules, &binding["model"])
            .or(explicit)
            .with_context(|| format!("the rules give the model of {name} no family"))?;
        row.role.clone()
    } else {
        let seat = seat::parts(name)?;
        let kit::hub::Seat::Worker { role, .. } = &seat else {
            anyhow::bail!("not a worker");
        };
        if role == "pin" {
            ensure!(
                ["account", "model", "session"]
                    .iter()
                    .all(|key| bound.get(*key).is_none()),
                "a pin worker's binding is of its host alone"
            );
        } else {
            let (Some(account), Some(_)) = (binding["account"].as_str(), binding["model"].as_str())
            else {
                anyhow::bail!("the binding has no account or model");
            };
            let account = &rules["accounts"][account];
            ensure!(
                account["host"] == binding["host"] && account["runtime"].is_string(),
                "the binding's account is not on its host"
            );
            binding["family"] =
                family(rules, &binding["model"]).context("the binding's model has no family")?;
            binding["runtime"] = account["runtime"].clone();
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
    /// The end whose round end this turn takes up first.
    pub owing: Option<&'a Value>,
    pub rules: u64,
}

/// One link of the task's branch: when it was left, where it started, its head.
struct Link {
    at: String,
    start: Value,
    head: Value,
}

/// The links that a writer's document records. A debt's link is its own
/// committed head, or the head that paid it.
fn links(value: &Value) -> Vec<Link> {
    let mut links = Vec::new();
    for turn in list(value, "turns") {
        let (body, owed) = (&turn["body"], &turn["owed"]);
        if body["can_write"] != true && !owed.is_object() {
            continue;
        }
        let head = [
            &owed["done"]["body"]["end_head"],
            &owed["committed"],
            &body["end_head"],
        ]
        .into_iter()
        .find(|h| h.is_string());
        if head.is_none() && !owed.is_object() {
            continue;
        }
        links.push(Link {
            at: body["ended_at"].as_str().unwrap_or_default().into(),
            start: body["start_head"].clone(),
            head: head.cloned().unwrap_or(Value::Null),
        });
    }
    links
}

/// The head that the task's branch stands at, where the writers' documents
/// know it: the newest link of every worker that writes the task's tree. A
/// debt with no committed head leaves it unknown.
async fn tip(bus: &Bus, name: &str, value: &Value) -> Result<Option<Value>> {
    let seat = seat::parts(name)?;
    let kit::hub::Seat::Worker { repo, issue, .. } = &seat else {
        return Ok(None);
    };
    let mut all = links(value);
    for role in ["impl", "pin"] {
        let other = kit::hub::Seat::Worker {
            role: role.into(),
            repo: repo.clone(),
            issue: *issue,
        };
        let key = seat::key(&other)?;
        if key != name
            && let Some(doc) = bus.hub.doc_get(&seat::document(&key)).await?
        {
            all.extend(links(&doc.value));
        }
    }
    // Stamps of one second can tie. A link that starts at another's head is later.
    all.sort_by(|a, b| {
        a.at.cmp(&b.at).then_with(|| {
            if b.start == a.head && b.head.is_string() {
                std::cmp::Ordering::Less
            } else if a.start == b.head && a.head.is_string() {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
    });
    if let Some(last) = all.pop() {
        return Ok(last.head.is_string().then_some(last.head));
    }
    Ok(bindings::in_force(value).and_then(|b| b.get("carried").cloned()))
}

/// The task's text. A long thread is kept in parts, all of one fold. A session
/// reads one text. None while the parts do not agree yet.
async fn thread(bus: &Bus, task: &Value) -> Result<Option<Value>> {
    let repo = task["repo"].as_str().context("no repository")?;
    let issue = task["issue"].as_u64().context("no issue")?;
    let token = kit::hub::key_token(repo).map_err(anyhow::Error::msg)?;
    let key = format!("doc.state.thread.{token}.{issue}");
    let ours = |v: &Value| v["repo"] == repo && v["issue"] == issue;
    // A fold that is being written moves the first part. Read it again then.
    for _ in 0..3 {
        let Some(first) = bus.hub.doc_get(&key).await? else {
            return Ok(None);
        };
        ensure!(
            ours(&first.value) && first.value.get("part").is_none(),
            "{key} is another task's thread"
        );
        let folded = &first.value["folded"];
        let parts = first.value["parts"].as_u64().unwrap_or(1);
        let mut text = first.value.clone();
        let mut whole = true;
        for part in 2..=parts {
            let more = bus.hub.doc_get(&format!("{key}.{part}")).await?;
            match more {
                Some(more)
                    if ours(&more.value)
                        && more.value["part"] == part
                        && more.value["folded"] == *folded =>
                {
                    join(&mut text, &more.value)?;
                }
                _ => {
                    whole = false;
                    break;
                }
            }
        }
        let again = bus.hub.doc_get(&key).await?;
        if again.is_some_and(|d| d.revision == first.revision) {
            if !whole {
                return Ok(None);
            }
            let fields = text.as_object_mut().context("invalid thread")?;
            fields.remove("part");
            fields.remove("parts");
            return Ok(Some(json!({"revision":first.revision.0,"text":text})));
        }
    }
    Ok(None)
}

/// Add a later part. A review that spans parts repeats its identity there,
/// with more of its findings.
fn join(text: &mut Value, more: &Value) -> Result<()> {
    let fields = text.as_object_mut().context("invalid thread")?;
    for comment in list(more, "comments") {
        fields
            .entry("comments")
            .or_insert(json!([]))
            .as_array_mut()
            .context("invalid thread")?
            .push(comment.clone());
    }
    let reviews = fields
        .entry("reviews")
        .or_insert(json!([]))
        .as_array_mut()
        .context("invalid thread")?;
    for review in list(more, "reviews") {
        let same = |r: &&mut Value| {
            ["id", "pr", "head", "author", "verdict"]
                .iter()
                .all(|k| r[*k] == review[*k])
        };
        match reviews.iter_mut().rev().find(same) {
            Some(earlier) => {
                let findings = earlier
                    .as_object_mut()
                    .context("invalid review")?
                    .entry("findings")
                    .or_insert(json!([]))
                    .as_array_mut()
                    .context("invalid findings")?;
                findings.extend(list(review, "findings").iter().cloned());
            }
            None => reviews.push(review.clone()),
        }
    }
    Ok(())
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

/// A reviewer's first round starts a session of its own, though a retry
/// finds one (roles `Job::resume`).
fn first_review(seat: &kit::hub::Seat, msg: &Message) -> bool {
    matches!(seat, kit::hub::Seat::Worker { role, .. } if role == "review")
        && msg.body["review"]["round"].as_u64().is_none_or(|r| r == 1)
}

impl Order<'_> {
    /// None while a required input is not there yet: the task's text for a
    /// new session, or the handoff record that the document names.
    pub async fn job(&self, bus: &Bus) -> Result<Option<Job>> {
        let (cfg, value) = (self.cfg, self.value);
        let now = bus.hub.clock().now();
        let host = bus.host()?;
        let seat = seat::parts(&cfg.name)?;
        let task = seat::task(&seat);
        let worker = matches!(seat, kit::hub::Seat::Worker { .. });
        let last = self.note.is_some_and(|(msg, _)| ends_task(msg, &seat));
        let session = cfg.binding.get("session");
        // The clearing turn of a worker runs no model.
        let models = cfg.binding["model"].is_string() && self.note.is_some() && !(worker && last);
        let fresh = session.is_none() || self.note.is_some_and(|(m, _)| first_review(&seat, m));
        let text = if models && fresh {
            let Some(text) = thread(bus, &task).await? else {
                return Ok(None);
            };
            Some(text)
        } else {
            None
        };
        ensure!(self.note.is_some() || self.owing.is_some(), "nothing to do");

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
            && let Some(head) = tip(bus, &cfg.name, value).await?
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
        if let Some(owing) = self.owing {
            request["owed"] = json!({"turn":owing["id"]});
            if let Some(why) = owing["owed"].get("refusal") {
                request["owed"]["refusal"] = why.clone();
            }
            turn["owed"] = owing["id"].clone();
            start["from_turn"] = owing["id"].clone();
        }
        if let Some(revision) = value["handoff"]["revision"].as_u64() {
            // Only the record at the named revision is in force.
            let Some(doc) = bus
                .hub
                .doc_get_at(&handoff_doc(&cfg.name), Revision(revision))
                .await?
            else {
                return Ok(None);
            };
            request["handoff"] = json!({"revision":revision,"record":doc.value});
        }
        if let Some(text) = text {
            request["thread"] = text;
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
/// other turn and every end before it marked. The note's end is second. A run
/// alone may still pay a debt of a task that is over.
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
        && (msg.is_none() || doc.value.get("ended").is_none())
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
    let Some(msg) = msg else {
        // A run alone states no start. Its end says all of it.
        return Ok(Begun::Started);
    };
    if let Some((key, value, old)) = note {
        match bus.put(&key, value, old).await {
            Err(kit::HubError::Conflict { .. }) => {
                // A taker wrote the note first: the turn never ran.
                withdraw(bus, &mut doc, &job.id).await?;
                return Ok(Begun::Not);
            }
            other => {
                other?;
            }
        }
    }
    // A bind may have decided the end of this turn between the two writes.
    doc.reload(bus).await?;
    if doc.value["turn"]["id"] != job.id {
        return Ok(Begun::Over);
    }
    settle_answers(bus, &mut doc, &job.id, msg).await?;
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
/// `turn` is the document's turn, which a run alone after a restart is not.
pub(super) fn run(
    bus: &Bus,
    opts: &Options,
    cfg: SeatConfig,
    doc: Document,
    (turn, job): (String, Job),
    name: String,
    turns: &mut Turns,
) -> RunningTurn {
    let (decision, rx) = mpsc::channel(4);
    let warning = Arc::new(Mutex::new(None));
    let handler = note_send::Handler::new(
        bus.clone(),
        cfg,
        doc,
        (turn.clone(), job.id.clone()),
        warning.clone(),
    );
    let running = RunningTurn {
        id: turn,
        job: job.id.clone(),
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

/// Fence the note of the document's turn, where its end is not written yet:
/// a write without one moves its revision, so the bridge that started the
/// turn cannot write that end after. True: the turn ran.
async fn admitted(bus: &Bus, value: &Value) -> Result<bool> {
    let turn = &value["turn"];
    let Some(note) = turn["notes"][0].as_str() else {
        return Ok(true);
    };
    let key = dispatch::note_key(note);
    loop {
        let old = bus.hub.doc_get(&key).await?;
        if let Some(old) = &old {
            bus.check("doc.bridge.note.v1", &old.value)?;
            ensure!(old.value["note"] == note, "wrong note");
            if let Some(end) = old.value.get("end") {
                return Ok(end["kind"] == "turn" && end["turn"] == turn["id"]);
            }
        }
        let value = match &old {
            Some(old) => old.value.clone(),
            None => {
                let to = match turn["notice"].get("seat") {
                    Some(seat) => seat.clone(),
                    None => match bus.hub.fetch(note).await? {
                        Some(msg) => json!(msg.env.recipient()),
                        None => value["seat"].clone(),
                    },
                };
                let mut fresh = json!({"seat":to,"note":note});
                if let Some(seq) = turn["start"]["notes"][0].get("seq") {
                    fresh["seq"] = seq.clone();
                }
                fresh
            }
        };
        bus.check("doc.bridge.note.v1", &value)?;
        match bus.put(&key, value, old.map(|d| d.revision)).await {
            Ok(_) => return Ok(false),
            Err(kit::HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// The start of a turn whose document has none: as it was published, or as
/// its binding, its note and the rules give it.
async fn snapshot(bus: &Bus, value: &Value, rules: &Value) -> Result<Value> {
    let turn = &value["turn"];
    let id = turn["id"].as_str().context("missing turn id")?;
    if let Some(event) = bus.hub.fetch(id).await?
        && event.env.kind == "evt.bridge.turn"
        && event.env.v == 2
        && event.body["phase"] == "started"
        && event.body["id"] == id
        && event.body["seat"] == value["seat"]
        && event.body["binding"] == turn["binding"]
        && bus.check("evt.bridge.turn.v2", &event.body).is_ok()
    {
        return Ok(event.body);
    }
    let seat: kit::hub::Seat = serde_json::from_value(value["seat"].clone())?;
    let binding = list(value, "bindings")
        .iter()
        .find(|b| b["number"] == turn["binding"])
        .context("the turn's binding is not there")?;
    let role = match &seat {
        kit::hub::Seat::Worker { role, .. } => json!(seat::role(role)),
        kit::hub::Seat::Topic { name, .. } | kit::hub::Seat::Control { name } => {
            bound::control_role(rules, name)
        }
    };
    let mut start = json!({"id":id,"phase":"started","started_at":turn["started_at"],
        "seat":seat,"role":role,"task":seat::task(&seat),"binding":turn["binding"],
        "host":binding["host"],"family":null,"can_write":false,"notes":[]});
    let mut closing = false;
    for note in list(turn, "notes") {
        let mut row = json!({"id":note});
        if let Some(msg) = bus.hub.fetch(note.as_str().context("bad note")?).await? {
            row["seq"] = json!(msg.place.seq);
            row["kind"] = json!(msg.env.kind.trim_start_matches("note."));
            row["from"] = msg
                .env
                .from_seat()
                .map_or(json!(msg.env.sender), |s| json!(s));
            closing |= ends_task(&msg, &seat);
        }
        start["notes"].as_array_mut().unwrap().push(row);
    }
    if let kit::hub::Seat::Worker { role, .. } = &seat {
        start["target"] = json!({"kind":"tree","repo":start["task"]["repo"],
            "issue":start["task"]["issue"]});
        // What a turn of a writer did is not known, so it may have written.
        start["can_write"] = json!(!closing && matches!(role.as_str(), "impl" | "pin"));
    }
    if let (Some(account), Some(model)) = (binding["account"].as_str(), binding["model"].as_str())
        && !closing
        && let Some(family) = family(rules, &binding["model"])
    {
        start["family"] = family;
        start["model"] = json!(model);
        start["account"] = json!(account);
        if let Some(runtime) = rules["accounts"][account]["runtime"].as_str() {
            start["runtime"] = json!(runtime);
        }
    }
    bus.check("evt.bridge.turn.v2", &start)?;
    Ok(start)
}

/// What a bridge that is not the turn's own finds of the document's turn.
pub(super) enum Cut {
    /// Its note's end names it. The turn has its start, which is published.
    Admitted(Value),
    /// Its note is fenced and has no end of it: no turn ran.
    Not,
}

/// Settle the document's turn for a bridge that takes it over: the turn's
/// own after a restart, or another host's.
pub(super) async fn cut(bus: &Bus, value: &Value, rules: &Value) -> Result<Option<Cut>> {
    let Some(turn) = value.get("turn") else {
        return Ok(None);
    };
    if !admitted(bus, value).await? {
        return Ok(Some(Cut::Not));
    }
    let mut turn = turn.clone();
    if turn.get("start").is_none() {
        turn["start"] = snapshot(bus, value, rules).await?;
        if turn.get("round").is_none()
            && let kit::hub::Seat::Worker { role, .. } =
                serde_json::from_value(value["seat"].clone())?
        {
            let wrote =
                turn["start"]["can_write"] == true || matches!(role.as_str(), "debug" | "test");
            turn["round"] = json!(wrote);
        }
        if turn.get("notice").is_none()
            && let Some(note) = turn["notes"][0].as_str()
            && let Some(msg) = bus.hub.fetch(note).await?
        {
            turn["notice"] = completion::notice(&json!(msg.env.recipient()), &msg);
        }
    }
    if !list(&turn, "notes").is_empty() {
        completion::publish_start(bus, &turn).await?;
    }
    Ok(Some(Cut::Admitted(turn)))
}

/// End the turn that a restart of this host's bridge cut short, and state
/// what is not stated. A turn that owes its round end stays, with its start,
/// until its run alone ends it ([`first`]).
pub(super) async fn recover(bus: &Bus, doc: &Document, rules: &Value) -> Result<()> {
    let value = {
        let mut doc = doc.lock().await;
        doc.reload(bus).await?;
        publish_ends(bus, &mut doc).await?;
        doc.value.clone()
    };
    let Some(cut) = cut(bus, &value, rules).await? else {
        return Ok(());
    };
    ensure!(bindings::host(&value) == Some(bus.host()?), "seat not held");
    let id = value["turn"]["id"].as_str().context("missing turn id")?;
    let mut record = doc.lock().await;
    let Cut::Admitted(turn) = cut else {
        return withdraw(bus, &mut record, id).await;
    };
    // Nothing was stated of a run alone. The next run takes its debt up.
    if list(&turn, "notes").is_empty() {
        return withdraw(bus, &mut record, id).await;
    }
    record
        .amend(bus, &|value: &Value| {
            if value["turn"]["id"] != id || value["turn"] == turn {
                return Ok(None);
            }
            let mut next = value.clone();
            next["turn"] = turn.clone();
            Ok(Some(next))
        })
        .await?;
    if let Some(msg) = bus.hub.fetch(turn["notes"][0].as_str().unwrap()).await? {
        settle_answers(bus, &mut record, id, &msg).await?;
    }
    drop(record);
    if turn["round"] != true {
        finish(bus, doc, id, &TurnOut::failed("restart")).await?;
    }
    Ok(())
}

/// The run alone of the round end that the document's turn owes, which a
/// restart cut short. The turn's failure is stated after it.
pub(super) async fn first(
    bus: &Bus,
    doc: &Document,
    cfg: &SeatConfig,
    rules: u64,
) -> Result<Option<(String, Job)>> {
    let value = {
        let mut doc = doc.lock().await;
        doc.reload(bus).await?;
        doc.value.clone()
    };
    let turn = &value["turn"];
    if turn["round"] != true || turn.get("start").is_none() {
        return Ok(None);
    }
    let owing = json!({"id":turn["end_id"]});
    let order = Order {
        cfg,
        value: &value,
        control: None,
        note: None,
        owing: Some(&owing),
        rules,
    };
    let Some(job) = order.job(bus).await? else {
        tracing::warn!("the run alone of {} waits for its inputs", cfg.name);
        return Ok(None);
    };
    let id = turn["id"].as_str().context("missing turn id")?.to_owned();
    let mut record = doc.lock().await;
    let host = bus.host()?;
    let written = record
        .amend(bus, &|value: &Value| {
            let here = bindings::in_force(value)
                .is_some_and(|b| b["host"] == host && b["number"] == job.turn["binding"]);
            if value["turn"]["id"] != id || !here {
                return Ok(None);
            }
            let mut next = value.clone();
            next["turn"]["first"] = job.turn.clone();
            Ok(Some(next))
        })
        .await?;
    Ok(written.then_some((id, job)))
}

/// Write the handoff record, decide the end that names it, publish and mark.
/// False: a bind decided this turn's end, so this bridge states nothing.
pub(super) async fn finish(bus: &Bus, doc: &Document, id: &str, out: &TurnOut) -> Result<bool> {
    let mut doc = doc.lock().await;
    doc.reload(bus).await?;
    if doc.value["turn"]["id"] != id {
        return Ok(false);
    }
    let key = handoff_doc(seat::name_of(&doc.name));
    let handoff = match out.result.get("handoff") {
        Some(record) => match write_handoff(bus, &mut doc, id, record).await? {
            Some(revision) => Some(revision),
            None => return Ok(false),
        },
        None => None,
    };
    let now = bus.hub.clock().now();
    let decided = doc
        .amend(bus, &|value: &Value| {
            if value["turn"]["id"] != id {
                return Ok(None);
            }
            Ok(Some(ended(value, out, handoff, now)?))
        })
        .await?;
    if !decided {
        if let Some(ours) = handoff {
            forget_handoff(bus, &doc, &key, ours).await?;
        }
        return Ok(false);
    }
    publish_ends(bus, &mut doc).await?;
    Ok(true)
}

/// A record that no end names. Deleting purges the record's history, so only
/// where ours is the live one and the document names none.
async fn forget_handoff(bus: &Bus, doc: &Record, key: &str, ours: Revision) -> Result<()> {
    let live = bus.hub.doc_get(key).await?;
    if live.is_some_and(|d| d.revision == ours) && doc.value.get("handoff").is_none() {
        match bus.hub.doc_delete(key, ours).await {
            Ok(()) | Err(kit::HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// A turn whose model gave no part leaves the model's part as it was. Each
/// attempt is made only while the document still shows the turn. None: it
/// does not.
async fn write_handoff(
    bus: &Bus,
    doc: &mut Record,
    id: &str,
    record: &Value,
) -> Result<Option<Revision>> {
    let key = handoff_doc(seat::name_of(&doc.name));
    let mut record = record.clone();
    if record.get("model").is_none()
        && let Some(at) = doc.value["handoff"]["revision"].as_u64()
    {
        let old = bus
            .hub
            .doc_get_at(&key, Revision(at))
            .await?
            .with_context(|| format!("the handoff record at revision {at} is not readable"))?;
        if let Some(model) = old.value.get("model") {
            record["model"] = model.clone();
        }
    }
    bus.check("doc.bridge.handoff.v1", &record)?;
    loop {
        doc.reload(bus).await?;
        if doc.value["turn"]["id"] != id {
            return Ok(None);
        }
        let live = bus.hub.doc_get(&key).await?;
        match bus
            .put(&key, record.clone(), live.map(|d| d.revision))
            .await
        {
            Err(kit::HubError::Conflict { .. }) => continue,
            other => return Ok(Some(other?)),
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
    let (record, end, paid) = (&result["record"], &result["round_end"], &result["owed_end"]);
    // Roles stops after an owed round end that it ran alone, or that the
    // forge refused before the turn's own work: that result is the debt's.
    let own = !(paid.is_object() && !end.is_object() && result.get("run").is_none());
    let ran = result.get("run").is_some()
        || record["family"].is_string()
        || (!record.is_object() && result["outcome"] == "failed");
    if !ran {
        body["family"] = Value::Null;
        for key in ["runtime", "model", "account", "effort"] {
            body.as_object_mut().unwrap().remove(key);
        }
    }
    if !own {
        body["can_write"] = json!(false);
        return Ok(body);
    }
    if body["can_write"] == true {
        body["can_write"] = json!(match record["can_write"].as_bool() {
            Some(wrote) => wrote,
            None => ran || end.is_object(),
        });
    }
    // Where the turn's own work began: as roles says, after the debt it paid
    // first, or at its own head where it committed nothing.
    if let Some(head) = record.get("start_head") {
        body["start_head"] = head.clone();
    } else if paid["head"].is_string() && end.is_object() {
        body["start_head"] = paid["head"].clone();
    } else if body.get("start_head").is_none()
        && end["head"].is_string()
        && end["commits"].as_array().is_some_and(Vec::is_empty)
    {
        body["start_head"] = end["head"].clone();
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

/// The done statement of a debt, with the head that was committed for it.
fn done(owing: &Value, head: &Value) -> Result<Value> {
    let (from, was) = (owing["id"].clone(), &owing["body"]);
    let body = json!({"phase":"round-end-done","id":was["id"],"host":was["host"],
        "seat":was["seat"],"task":was["task"],"binding":was["binding"],
        "family":was["family"],"end_head":head,"forge_has":true,"from_turn":from});
    let id = format!("done-{}", digest(&[from.as_str().context("no end id")?]));
    Ok(json!({"id":id,"body":body,"published":false}))
}

/// What the owed round end of `paid` did to the debts of `host`. A push pays
/// every debt there: each keeps its own committed head, and the one taken up
/// has the head pushed.
fn pay(turns: &mut [Value], host: &Value, paid: &Value) -> Result<()> {
    let Some(named) = turns
        .iter()
        .position(|t| t["id"] == paid["turn"] && t["owed"].is_object())
    else {
        return Ok(());
    };
    if turns[named]["owed"].get("done").is_some() {
        return Ok(());
    }
    if paid["pushed"] != true {
        let owed = &mut turns[named]["owed"];
        if !list(paid, "commits").is_empty() {
            owed["committed"] = paid["head"].clone();
        }
        if let Some(why) = paid.get("refusal") {
            owed["refusal"] = why.clone();
        }
        return Ok(());
    }
    let newest = turns
        .iter()
        .rposition(|t| t["owed"]["host"] == *host && t["owed"].get("done").is_none());
    for (i, turn) in turns.iter_mut().enumerate() {
        if turn["owed"]["host"] != *host || turn["owed"].get("done").is_some() {
            continue;
        }
        let head = match &turn["owed"]["committed"] {
            own if own.is_string() && Some(i) != newest => own.clone(),
            _ => paid["head"].clone(),
        };
        turn["owed"]["done"] = done(turn, &head)?;
    }
    Ok(())
}

/// Decide one turn's end into `turns`.
fn close(turns: &mut Vec<Value>, turn: &Value, out: &TurnOut, now: Time) -> Result<()> {
    let body = end_body(turn, out, now)?;
    let mut end = json!({"id":turn["end_id"],"body":body,"model_ran":out.model_ran,
        "published":false});
    if let Some(host) = body.get("owed_host") {
        end["owed"] = json!({"host":host});
        if let Some(why) = out.result["round_end"].get("refusal") {
            end["owed"]["refusal"] = why.clone();
        }
        if let Some(head) = body.get("end_head") {
            end["owed"]["committed"] = head.clone();
        }
    }
    if let Some(paid) = out
        .result
        .get("owed_end")
        .filter(|o| o["turn"] == turn["owed"])
    {
        pay(turns, &body["host"], paid)?;
    }
    turns.push(end);
    Ok(())
}

/// The one write that ends a turn, as a function of the document. A turn
/// that a restart cut short fails after its run alone: `out` is that run's.
pub(super) fn ended(
    value: &Value,
    out: &TurnOut,
    handoff: Option<Revision>,
    now: Time,
) -> Result<Value> {
    let mut next = value.clone();
    let fields = next.as_object_mut().context("invalid seat")?;
    let mut turn = fields.remove("turn").context("no turn")?;
    if !fields.contains_key("turns") {
        fields.insert("turns".into(), json!([]));
    }
    let first = turn.as_object_mut().unwrap().remove("first");
    let turns = next["turns"].as_array_mut().context("invalid turns")?;
    let ran = match &first {
        Some(alone) => {
            close(turns, &turn, &TurnOut::failed("restart"), now)?;
            alone
        }
        None => &turn,
    };
    close(turns, ran, out, now)?;
    let end_id = &ran["end_id"];
    let result = &out.result;
    if let Some(revision) = handoff {
        next["handoff"] = json!({"revision":revision.0,"turn":ran["id"]});
    }
    // A binding of a host alone keeps no session.
    if let Some(bound) = next["bindings"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .find(|b| b["number"] == turn["binding"] && b["account"].is_string())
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

#[cfg(test)]
mod tests {
    use super::*;

    const H1: &str = "1111111111111111111111111111111111111111";
    const H2: &str = "2222222222222222222222222222222222222222";
    const H3: &str = "3333333333333333333333333333333333333333";

    fn now() -> Time {
        kit::clock::parse_stamp("20261218T000000Z").unwrap()
    }

    fn note(kind: &str, sender: &str, issue: Option<u64>) -> Message {
        let about = kit::About {
            repo: issue.map(|_| "demo".into()),
            issue,
            ..Default::default()
        };
        let (env, body) = Draft::new(kind, json!({}))
            .about(about)
            .stamp(sender, &kit::ScriptedClock::at_epoch());
        Message {
            env,
            body,
            place: kit::Place::new("notes", 1),
        }
    }

    #[test]
    fn only_the_seats_own_closure_ends_its_task() {
        let seat = seat::parts("worker.impl.demo.12").unwrap();
        let ours = note("note.landed", "coordinator", Some(12));
        assert!(ends_task(&ours, &seat) && !foreign(&ours, &seat));
        let other = note("note.closed", "coordinator", Some(13));
        assert!(!ends_task(&other, &seat) && foreign(&other, &seat));
        let bare = note("note.landed", "coordinator", None);
        assert!(!ends_task(&bare, &seat) && foreign(&bare, &seat));
        // Only the coordinator closes a task.
        let forged = note("note.landed", "bridge.one", Some(12));
        assert!(!ends_task(&forged, &seat) && !foreign(&forged, &seat));
        assert!(foreign(&note("note.review", "controller", Some(13)), &seat));
        assert!(!foreign(&note("note.review", "controller", None), &seat));
    }

    fn rules() -> Value {
        json!({"accounts":{"login":{"host":"one","runtime":"codex"}},
            "models":{"model-a":{"family":"gpt"}},
            "seat":[{"name":"desk","family":"claude"}]})
    }

    fn bound(binding: Value) -> Value {
        json!({"bindings":[binding]})
    }

    #[test]
    fn a_workers_family_is_its_models_in_the_rules() {
        let value = bound(json!({"number":1,"host":"one","account":"login","model":"model-a"}));
        let cfg = config("worker.impl.demo.12", &value, &rules(), None).unwrap();
        assert_eq!(cfg.binding["family"], "gpt");
        assert_eq!(cfg.binding["runtime"], "codex");
        let mut unknown = rules();
        unknown["models"] = json!({});
        assert!(config("worker.impl.demo.12", &value, &unknown, None).is_err());
        // A pin worker's binding is of its host alone.
        assert!(config("worker.pin.demo.12", &value, &rules(), None).is_err());
        let host = bound(json!({"number":1,"host":"one"}));
        let pin = config("worker.pin.demo.12", &host, &rules(), None).unwrap();
        assert!(pin.binding.get("family").is_none());
    }

    #[test]
    fn a_topics_family_is_its_models_or_its_rows_never_a_guess() {
        let row = |name: &str| SeatConfig {
            name: name.into(),
            role: "designer".into(),
            binding: json!({"runtime":"claude","effort":"high"}),
            text: String::new(),
        };
        let value = bound(json!({"number":1,"host":"one","model":"model-a"}));
        let topic = config("topic", &value, &rules(), Some(&row("desk"))).unwrap();
        assert_eq!(topic.binding["family"], "gpt");
        let other = bound(json!({"number":1,"host":"one","model":"model-b"}));
        let topic = config("topic", &other, &rules(), Some(&row("desk"))).unwrap();
        assert_eq!(topic.binding["family"], "claude");
        assert!(config("topic", &other, &rules(), Some(&row("lab"))).is_err());
    }

    #[test]
    fn a_review_that_spans_parts_is_one_review() {
        let review = |id: u64, findings: Value| {
            json!({"id":id,"pr":5,"head":H1,"author":"r1","verdict":"findings",
                "findings":findings})
        };
        let mut text = json!({"comments":["c1"],"reviews":[review(1, json!([1]))]});
        let more = json!({"part":2,"comments":["c2"],
            "reviews":[review(1, json!([2])), review(2, json!([3]))]});
        join(&mut text, &more).unwrap();
        assert_eq!(text["comments"], json!(["c1", "c2"]));
        assert_eq!(
            text["reviews"],
            json!([review(1, json!([1, 2])), review(2, json!([3]))])
        );
    }

    fn turn() -> Value {
        json!({"id":"t2","end_id":"t2-end","binding":1,"round":true,
            "started_at":"20261217T230000Z",
            "start":{"phase":"started","id":"t2","host":"one","binding":1,
                "can_write":true,"start_head":H1}})
    }

    fn out(result: Value) -> TurnOut {
        TurnOut {
            outcome: "ok".into(),
            ending: None,
            model_ran: true,
            diagnostics: Default::default(),
            result,
        }
    }

    #[test]
    fn a_debt_paid_alone_is_no_work_of_the_turn() {
        let paid = json!({"owed_end":{"turn":"t1","head":H2,"pushed":true}});
        let body = end_body(&turn(), &out(paid), now()).unwrap();
        assert_eq!(body["can_write"], false);
        assert!(body.get("end_head").is_none());
        assert!(body.get("owed_host").is_none());
        assert!(body["family"].is_null());
    }

    #[test]
    fn a_turns_own_work_starts_after_the_debt_it_paid() {
        let result = json!({"owed_end":{"turn":"t1","head":H2,"pushed":true},
            "round_end":{"head":H3,"commits":["c"],"pushed":true},"run":{}});
        let body = end_body(&turn(), &out(result), now()).unwrap();
        assert_eq!(body["start_head"], H2);
        assert_eq!(body["end_head"], H3);
        assert_eq!(body["forge_has"], true);
        // Without a debt it starts where the start said.
        let result = json!({"round_end":{"head":H3,"commits":["c"],"pushed":false},"run":{}});
        let body = end_body(&turn(), &out(result), now()).unwrap();
        assert_eq!(body["start_head"], H1);
        assert_eq!(body["owed_host"], "one");
    }

    fn debt(id: &str, committed: Option<&str>) -> Value {
        let mut owed = json!({"host":"one"});
        if let Some(head) = committed {
            owed["committed"] = json!(head);
        }
        json!({"id":id,"body":{"id":id,"host":"one","seat":{},"task":{},"binding":1},
            "owed":owed,"published":true})
    }

    #[test]
    fn a_push_pays_every_debt_of_its_host_and_a_refusal_only_its_own() {
        let mut turns = vec![debt("a", Some(H1)), debt("b", None), debt("c", Some(H2))];
        let refused = json!({"turn":"b","pushed":false,"commits":["x"],"head":H3,
            "refusal":"protected"});
        pay(&mut turns, &json!("one"), &refused).unwrap();
        assert_eq!(turns[1]["owed"]["committed"], H3);
        assert_eq!(turns[1]["owed"]["refusal"], "protected");
        assert!(turns.iter().all(|t| t["owed"].get("done").is_none()));

        let pushed = json!({"turn":"b","pushed":true,"head":H3});
        pay(&mut turns, &json!("one"), &pushed).unwrap();
        let heads: Vec<_> = turns
            .iter()
            .map(|t| t["owed"]["done"]["body"]["end_head"].clone())
            .collect();
        // Each keeps its own commit; the newest has the head pushed.
        assert_eq!(heads, [json!(H1), json!(H3), json!(H3)]);
        assert_eq!(turns[0]["owed"]["done"]["body"]["from_turn"], "a");
    }

    /// The bridge's bus, and the state unit that writes threads.
    fn bus() -> (Bus, Arc<dyn Hub>) {
        let contracts = std::path::PathBuf::from("../../contracts");
        let p = kit::testing::player::Player::new(std::slice::from_ref(&contracts)).unwrap();
        let state = p.connect(&p.identity("state"));
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
        };
        (bus, state)
    }

    #[tokio::test(start_paused = true)]
    async fn a_thread_is_read_under_its_key_token_and_whole_or_not_at_all() {
        let (bus, state) = bus();
        let task = json!({"repo":"hgl.ai","issue":7});
        let key = "doc.state.thread.hgl_2eai.7";
        let folded = json!({"place":1,"id":"issue-7"});
        let first = json!({"repo":"hgl.ai","issue":7,"parts":2,"folded":folded,
            "comments":["c1"]});
        state.doc_create(key, first.clone()).await.unwrap();
        // The second part is of another fold: the text is not whole yet.
        let stale = json!({"repo":"hgl.ai","issue":7,"part":2,"folded":{"place":0},
            "comments":["old"]});
        state.doc_create(&format!("{key}.2"), stale).await.unwrap();
        assert!(thread(&bus, &task).await.unwrap().is_none());
        let part = json!({"repo":"hgl.ai","issue":7,"part":2,"folded":folded,
            "comments":["c2"]});
        let live = bus.hub.doc_get(&format!("{key}.2")).await.unwrap().unwrap();
        state
            .doc_update(&format!("{key}.2"), part, live.revision)
            .await
            .unwrap();
        let text = thread(&bus, &task).await.unwrap().unwrap();
        assert_eq!(text["text"]["comments"], json!(["c1", "c2"]));
        assert!(text["text"].get("parts").is_none());
        // A fold down to one part reads the first alone.
        let mut one = first;
        one["parts"] = json!(1);
        one["folded"] = json!({"place":2,"id":"issue-7"});
        let live = bus.hub.doc_get(key).await.unwrap().unwrap();
        state.doc_update(key, one, live.revision).await.unwrap();
        let text = thread(&bus, &task).await.unwrap().unwrap();
        assert_eq!(text["text"]["comments"], json!(["c1"]));
        // Another task's text under the key is refused.
        let wrong = json!({"repo":"other","issue":7,"parts":1});
        let live = bus.hub.doc_get(key).await.unwrap().unwrap();
        state.doc_update(key, wrong, live.revision).await.unwrap();
        assert!(thread(&bus, &task).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_handoff_writer_neither_writes_nor_deletes_a_newer_record() {
        let (bus, _) = bus();
        let name = "worker.impl.demo.12";
        let key = seat::document(name);
        let host = kit::testing::player::PLAYED_HOST;
        let value = json!({"seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},
            "bindings":[{"number":1,"host":host}],"turn":{"id":"t1"}});
        let made = bus.hub.doc_create(&key, value.clone()).await.unwrap();
        let mut doc = Record {
            name: key.clone(),
            revision: Some(made),
            writing: None,
            value: value.clone(),
        };
        let record: Value = serde_json::from_str(include_str!(
            "../../../contracts/bridge/doc.bridge.handoff.v1.examples/ok/record.json"
        ))
        .unwrap();
        // A replacement's turn is in force by the time this writer retries.
        let mut moved = value;
        moved["turn"]["id"] = json!("t2");
        bus.hub.doc_update(&key, moved, made).await.unwrap();
        assert!(
            write_handoff(&bus, &mut doc, "t1", &record)
                .await
                .unwrap()
                .is_none()
        );
        let handoff = handoff_doc(name);
        assert!(bus.hub.doc_get(&handoff).await.unwrap().is_none());
        // Ours, then the replacement's: only ours may go.
        let ours = bus.hub.doc_create(&handoff, record.clone()).await.unwrap();
        let mut newer = record;
        newer["model"]["next"] = json!("Land.");
        let theirs = bus.hub.doc_update(&handoff, newer, ours).await.unwrap();
        forget_handoff(&bus, &doc, &handoff, ours).await.unwrap();
        let live = bus.hub.doc_get(&handoff).await.unwrap().unwrap();
        assert_eq!(live.revision, theirs);
        forget_handoff(&bus, &doc, &handoff, theirs).await.unwrap();
        assert!(bus.hub.doc_get(&handoff).await.unwrap().is_none());
    }
}
