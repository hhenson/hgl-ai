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
        // A named model is the rules' or takes no work; only a binding that
        // names no model takes the row's own family.
        binding["family"] = if binding["model"].is_null() {
            list(rules, "seat")
                .iter()
                .find(|r| r["name"] == row.name)
                .map(|r| r["family"].clone())
                .filter(Value::is_string)
                .with_context(|| format!("the rules give {name} no family"))?
        } else {
            family(rules, &binding["model"])
                .with_context(|| format!("the rules give the model of {name} no family"))?
        };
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
    /// The note is a closure that a turn took and could not finish: it runs
    /// again, with no admission of its own.
    pub again: bool,
    pub rules: u64,
}

/// One link of the task's branch: where it started, the head it left, and
/// what orders it where ancestry does not.
#[derive(Clone)]
struct Link {
    /// The statement that names its head, by which the hub orders it.
    id: Value,
    place: Option<u64>,
    at: String,
    start: Value,
    head: Value,
}

/// The links that a writer's document records. A debt's link is its own
/// committed head, or the head that paid it. Work owed on another host is
/// not in this host's tree: its link is not here.
fn links(value: &Value, host: &str) -> Vec<Link> {
    let mut links = Vec::new();
    for turn in list(value, "turns") {
        let (body, owed) = (&turn["body"], &turn["owed"]);
        if body["can_write"] != true && !owed.is_object() {
            continue;
        }
        let done = &owed["done"];
        if owed.is_object() && !done.is_object() && owed["host"] != host {
            continue;
        }
        let head = [
            &done["body"]["end_head"],
            &owed["committed"],
            &body["end_head"],
        ]
        .into_iter()
        .find(|h| h.is_string());
        if head.is_none() && !owed.is_object() {
            continue;
        }
        let id = if done.is_object() {
            &done["id"]
        } else {
            &turn["id"]
        };
        links.push(Link {
            id: id.clone(),
            place: None,
            at: body["ended_at"].as_str().unwrap_or_default().into(),
            start: body["start_head"].clone(),
            head: head.cloned().unwrap_or(Value::Null),
        });
    }
    links
}

/// The last link: the one that no other starts at. Where the branch forks,
/// or no turn moved it, the hub's order of their statements decides, and one
/// not yet stated is the newest. A sender's clock orders nothing.
fn last_link(links: &[Link]) -> Option<&Link> {
    let follows = |a: &Link, i: usize| {
        a.head.is_string()
            && links
                .iter()
                .enumerate()
                .any(|(j, b)| j != i && b.start == a.head && b.head != a.head)
    };
    let tips: Vec<_> = links
        .iter()
        .enumerate()
        .filter(|(i, l)| !follows(l, *i))
        .collect();
    let order = |(i, l): &(usize, &Link)| (l.place.unwrap_or(u64::MAX), l.at.clone(), *i);
    let pick = if tips.is_empty() {
        links.iter().enumerate().max_by_key(order)
    } else {
        tips.into_iter().max_by_key(order)
    };
    pick.map(|(_, l)| l)
}

/// The head that the task's branch stands at, where the writers' documents
/// know it: the last link of every worker that writes the task's tree. A
/// debt with no committed head leaves it unknown.
async fn tip(bus: &Bus, name: &str, value: &Value) -> Result<Option<Value>> {
    let seat = seat::parts(name)?;
    let kit::hub::Seat::Worker { repo, issue, .. } = &seat else {
        return Ok(None);
    };
    let host = bus.host()?;
    let mut all = links(value, host);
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
            all.extend(links(&doc.value, host));
        }
    }
    for link in &mut all {
        if let Some(id) = link.id.as_str()
            && let Some(stated) = bus.hub.fetch(id).await?
        {
            link.place = Some(stated.place.seq);
        }
    }
    if let Some(last) = last_link(&all) {
        return Ok(last.head.is_string().then(|| last.head.clone()));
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
    matches!(seat, kit::hub::Seat::Worker { role, .. } if seat::role(role) == "reviewer")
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
        // A passing release test of a writer is read-only: roles runs no
        // model and states Ready at the head it tested (roles, `Job::pass`).
        let passing = self.note.is_some_and(|(msg, _)| {
            let b = &msg.body;
            msg.env.kind == "note.test"
                && b["kind"] == "release"
                && b["purpose"] == "ready"
                && b["status"] == "pass"
        });
        let writes = own && !passing && matches!(role, "impl" | "pin");
        let can_write = writes;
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
            "round":writes || (own && matches!(role, "debug" | "test"))});
        if writes {
            turn["writes"] = json!(true);
        }
        if let Some((msg, delivered)) = self.note {
            let from = msg
                .env
                .from_seat()
                .map_or(json!(msg.env.sender), |seat| json!(seat));
            let kind = msg.env.kind.trim_start_matches("note.");
            if self.again {
                turn["again"] = json!(msg.env.id);
            } else {
                start["notes"] =
                    json!([{"id":msg.env.id,"seq":msg.place.seq,"kind":kind,"from":from}]);
                turn["notes"] = json!([msg.env.id]);
                let to = msg.env.recipient().context("no recipient")?;
                turn["notice"] = completion::notice(&json!(to), msg);
            }
            request["notes"] =
                json!([{"seq":msg.place.seq,"delivery":delivered,"note":msg.to_json()}]);
            if last {
                turn["ends_task"] = json!(msg.place.seq);
                // Kept until a close has run: the hub may let the note go.
                turn["closing_note"] = msg.to_json();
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
        // The coordinator pairs a writing start with its end by start head.
        // Where the bridge cannot know it, for the task's first writer or
        // after a debt that roles may commit again to pay, only the end
        // states the writing, at the head that roles names.
        if can_write && (!start["start_head"].is_string() || self.owing.is_some()) {
            start["can_write"] = json!(false);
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
        // What admission checked, checked again at the revision that the
        // start replaces: a replay can mark a send in between.
        let journal = dispatch::journal(bus, &doc.name, &doc.value).await?;
        if dispatch::waits(&doc.value, msg) || dispatch::publishing(&doc.value, &journal, msg) {
            return Ok(Begun::Not);
        }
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
        // A run alone states no start. Its end says all of it. A bind may
        // have taken the turn after its write: the command starts only for
        // the document's own turn.
        doc.reload(bus).await?;
        if doc.value["turn"]["id"] != job.id {
            return Ok(Begun::Over);
        }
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
    // A bind may decide the end of this turn at any write from here on. Its
    // write settles the note's answers then, and the command never starts.
    if !settle_answers(bus, &mut doc, &job.id, msg).await? {
        return Ok(Begun::Over);
    }
    job.publish(bus).await?;
    doc.reload(bus).await?;
    if doc.value["turn"]["id"] != job.id {
        return Ok(Begun::Over);
    }
    Ok(Begun::Started)
}

/// End the asks that the note answers. False: the turn is no longer the
/// document's.
async fn settle_answers(bus: &Bus, doc: &mut Record, id: &str, msg: &Message) -> Result<bool> {
    doc.amend(bus, &|value: &Value| {
        if value["turn"]["id"] != id {
            return Ok(None);
        }
        let mut next = value.clone();
        dispatch::clear_answers(&mut next, msg);
        Ok((next != *value).then_some(next))
    })
    .await?;
    Ok(doc.value["turn"]["id"] == id)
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
        let writes = !closing && matches!(role.as_str(), "impl" | "pin");
        start["writes"] = json!(writes);
        // It started where the branch stood before it. As for a turn's own
        // start, only a known head lets the start state the writing.
        if writes && let Some(head) = tip(bus, &seat::key(&seat)?, value).await? {
            start["start_head"] = head;
        }
        start["can_write"] = json!(writes && start["start_head"].is_string());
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
    let writes = start.as_object_mut().unwrap().remove("writes");
    bus.check("evt.bridge.turn.v2", &start)?;
    if writes == Some(json!(true)) {
        start["writes"] = json!(true);
    }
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
        let mut start = snapshot(bus, value, rules).await?;
        // A derived start may have written; a published one says so itself.
        let derived = start.as_object_mut().unwrap().remove("writes").is_some();
        if derived || start["can_write"] == true {
            turn["writes"] = json!(true);
        }
        turn["start"] = start;
        if turn.get("round").is_none()
            && let kit::hub::Seat::Worker { role, .. } =
                serde_json::from_value(value["seat"].clone())?
        {
            let wrote = turn["writes"] == true || matches!(role.as_str(), "debug" | "test");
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
        sweep_handoff(bus, &mut doc).await?;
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
        again: false,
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

/// A handoff record that no end names and no running turn wrote is one that
/// a writer left when it lost its turn and stopped before taking it back.
async fn sweep_handoff(bus: &Bus, doc: &mut Record) -> Result<()> {
    let key = handoff_doc(seat::name_of(&doc.name));
    let Some(live) = bus.hub.doc_get(&key).await? else {
        return Ok(());
    };
    // The seat is read after the record: a later write that names it, or a
    // turn that writes it, is seen.
    doc.reload(bus).await?;
    // A delete purges every revision, also a named one before the live one.
    // So only a record that the seat names nothing of goes.
    let named = doc.value.get("handoff").is_some();
    let by = [&live.value["role"]["turn"], &live.value["model"]["turn"]];
    let turn = &doc.value["turn"];
    let running = by
        .iter()
        .any(|t| t.is_string() && (**t == turn["id"] || **t == turn["first"]["id"]));
    if !named && !running {
        match bus.hub.doc_delete(&key, live.revision).await {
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
        // The record's revision is read first: a clearing that deletes it
        // after the turn is seen fails this write, where a later read would
        // find no record and create it again.
        let live = bus.hub.doc_get(&key).await?;
        doc.reload(bus).await?;
        if doc.value["turn"]["id"] != id {
            return Ok(None);
        }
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
    // A writing start is paired with a writing end (the coordinator's
    // writers). A writer whose start head was unknown states it at its end.
    let stated = body["can_write"] == true;
    let writer = stated || turn["writes"] == true;
    if result.is_null() {
        // The command gave no result. Its tree is unknown.
        if turn["round"] == true {
            body["forge_has"] = json!(false);
            body["owed_host"] = body["host"].clone();
        }
        if writer {
            body["can_write"] = json!(true);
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
    // Busy, or a failure before the run: a writing start whose turn wrote
    // nothing of its own.
    if stated && (!own || (!ran && !end.is_object())) {
        unmoved(&mut body);
        return Ok(body);
    }
    // A writing start's end keeps its binding's identity, as the pair needs.
    if !ran && !stated {
        body["family"] = Value::Null;
        for key in ["runtime", "model", "account", "effort"] {
            body.as_object_mut().unwrap().remove(key);
        }
    }
    if !own {
        body["can_write"] = json!(false);
        return Ok(body);
    }
    if writer {
        body["can_write"] = json!(
            stated
                || match record["can_write"].as_bool() {
                    Some(wrote) => wrote,
                    None => ran || end.is_object(),
                }
        );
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
    // head is the prior link where the commit itself was refused: that is
    // no head of this end, which then states none (review 12329 item 10).
    let committed = end["pushed"] == true || !list(end, "commits").is_empty();
    let head = if record.is_object() {
        &record["end_head"]
    } else if committed {
        &end["head"]
    } else {
        &Value::Null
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

/// A writing end that moved nothing: its link stays at its start head, the
/// last link, which the forge has. A start that took up a debt states no
/// writing, so it is never one of these.
pub(super) fn unmoved(body: &mut Value) {
    body["can_write"] = json!(true);
    body["end_head"] = body["start_head"].clone();
    body["forge_has"] = json!(true);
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
/// every debt there: each keeps its own committed head through done, and one
/// that committed nothing has the head pushed. The first committed head is
/// the debt's checkpoint: a later refusal never moves it, and work past it
/// is its successor's (review 12329 item 9). `record`: the run's record
/// where the run was the debt's alone. It names the head committed for it,
/// though the list of commits may be lost, and none where the refusal came
/// before the commit (roles, record).
fn pay(turns: &mut [Value], host: &Value, paid: &Value, record: Option<&Value>) -> Result<()> {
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
        let committed = record
            .map(|r| &r["end_head"])
            .filter(|h| h.is_string())
            .cloned()
            .or_else(|| (!list(paid, "commits").is_empty()).then(|| paid["head"].clone()));
        if let Some(head) = committed
            && !owed["committed"].is_string()
        {
            owed["committed"] = head;
        }
        if let Some(why) = paid.get("refusal") {
            owed["refusal"] = why.clone();
        }
        return Ok(());
    }
    for turn in turns.iter_mut() {
        if turn["owed"]["host"] != *host || turn["owed"].get("done").is_some() {
            continue;
        }
        // A debt that was not stated is not stated done.
        if turn["body"]["can_write"] != true {
            turn.as_object_mut().unwrap().remove("owed");
            continue;
        }
        let head = match &turn["owed"]["committed"] {
            own if own.is_string() => own.clone(),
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
        // An owing end states the head committed for it, where one was
        // (evt.bridge.turn.v2 `end_head`); the debt keeps it too.
        if let Some(head) = end["body"].get("end_head") {
            end["owed"]["committed"] = head.clone();
        }
        // The debt of a turn that states no writing is of its own probe
        // branch. It stays in this document: a stated one would have the
        // task wait for a push that no writer owes (review 12329 item 9).
        if body["can_write"] != true {
            let stated = end["body"].as_object_mut().unwrap();
            stated.remove("forge_has");
            stated.remove("owed_host");
        }
    }
    if let Some(paid) = out
        .result
        .get("owed_end")
        .filter(|o| o["turn"] == turn["owed"])
    {
        let result = &out.result;
        let alone = !result["round_end"].is_object() && result.get("run").is_none();
        let record = Some(&result["record"]).filter(|r| alone && r.is_object());
        pay(turns, &body["host"], paid, record)?;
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
        // A close that was busy, or cut short, comes again: the task is not
        // over until a close has run (roles, close).
        // A command that gave no result did not close either.
        let again = result["outcome"] == "busy"
            || result["unsent"] == true
            || result.is_null()
            || (first.is_none() && out.ending.as_ref().is_some_and(|e| e["kind"] == "restart"));
        let note = turn["notes"][0].as_str().or(turn["again"].as_str());
        if let (true, Some(note)) = (again, note) {
            next["closing"] = json!({"seq":seq,"note":note,"at":utc_stamp(now)});
            if let Some(message) = turn.get("closing_note") {
                next["closing"]["message"] = message.clone();
            }
        } else {
            next["ended"] = json!({"seq":seq,"ended_at":utc_stamp(now)});
            next.as_object_mut().unwrap().remove("closing");
        }
    }
    Ok(next)
}

/// A close that waits (`closing`) runs again once a while has passed.
pub(super) fn close_due(closing: &Value, now: Time) -> bool {
    kit::clock::parse_stamp(closing["at"].as_str().unwrap_or_default())
        .is_none_or(|at| now - at >= bound::CLOSE_AGAIN)
}

/// The note that a waiting close runs again with: as the close kept it,
/// though the hub let it go.
pub(super) async fn closing_note(
    bus: &Bus,
    name: &str,
    closing: &Value,
) -> Result<Option<Message>> {
    let id = closing["note"].as_str().context("no closing note")?;
    let kept = closing.get("message").and_then(|m| {
        let place = kit::Place::new("notes", closing["seq"].as_u64()?);
        Message::decode(&serde_json::to_vec(m).ok()?, place).ok()
    });
    if kept.is_some() {
        return Ok(kept);
    }
    let msg = bus.hub.fetch(id).await?;
    if msg.is_none() {
        tracing::warn!("{name}: the closing note {id} is gone");
    }
    Ok(msg)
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
    const H4: &str = "4444444444444444444444444444444444444444";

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
    fn a_topics_model_is_the_rules_or_takes_no_work() {
        let row = |name: &str| SeatConfig {
            name: name.into(),
            role: "designer".into(),
            binding: json!({"runtime":"claude","effort":"high"}),
            text: String::new(),
        };
        let value = bound(json!({"number":1,"host":"one","model":"model-a"}));
        let topic = config("topic", &value, &rules(), Some(&row("desk"))).unwrap();
        assert_eq!(topic.binding["family"], "gpt");
        // A model the rules do not map takes no work, whatever the row says.
        let other = bound(json!({"number":1,"host":"one","model":"model-b"}));
        assert!(config("topic", &other, &rules(), Some(&row("desk"))).is_err());
        assert!(config("topic", &other, &rules(), Some(&row("lab"))).is_err());
        let bare = bound(json!({"number":1,"host":"one"}));
        let topic = config("topic", &bare, &rules(), Some(&row("desk"))).unwrap();
        assert_eq!(topic.binding["family"], "claude");
        assert!(config("topic", &bare, &rules(), Some(&row("lab"))).is_err());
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
        // A start that took up a debt states no writing: only its end could.
        let mut turn = turn();
        turn["writes"] = json!(true);
        turn["start"]["can_write"] = json!(false);
        turn["start"]["from_turn"] = json!("t1-end");
        let body = end_body(&turn, &out(paid), now()).unwrap();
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
        json!({"id":id,"body":{"id":id,"host":"one","seat":{},"task":{},"binding":1,
                "can_write":true},
            "owed":owed,"published":true})
    }

    #[test]
    fn a_push_pays_every_debt_of_its_host_and_a_refusal_only_its_own() {
        let mut turns = vec![debt("a", Some(H1)), debt("b", None), debt("c", Some(H2))];
        let refused = json!({"turn":"b","pushed":false,"commits":["x"],"head":H3,
            "refusal":"protected"});
        pay(&mut turns, &json!("one"), &refused, None).unwrap();
        assert_eq!(turns[1]["owed"]["committed"], H3);
        assert_eq!(turns[1]["owed"]["refusal"], "protected");
        assert!(turns.iter().all(|t| t["owed"].get("done").is_none()));
        // A later refusal never moves the checkpoint.
        let again = json!({"turn":"b","pushed":false,"commits":["y"],"head":H1,
            "refusal":"again"});
        pay(
            &mut turns,
            &json!("one"),
            &again,
            Some(&json!({"end_head":H1})),
        )
        .unwrap();
        assert_eq!(turns[1]["owed"]["committed"], H3);
        assert_eq!(turns[1]["owed"]["refusal"], "again");

        let pushed = json!({"turn":"b","pushed":true,"head":H4});
        pay(&mut turns, &json!("one"), &pushed, None).unwrap();
        let heads: Vec<_> = turns
            .iter()
            .map(|t| t["owed"]["done"]["body"]["end_head"].clone())
            .collect();
        // Each keeps its own commit through done, the newest too: work past
        // it is its successor's.
        assert_eq!(heads, [json!(H1), json!(H3), json!(H2)]);
        // One that committed nothing has the head pushed.
        let mut turns = vec![debt("a", None)];
        let pushed = json!({"turn":"a","pushed":true,"head":H4});
        pay(&mut turns, &json!("one"), &pushed, None).unwrap();
        assert_eq!(turns[0]["owed"]["done"]["body"]["end_head"], H4);
        assert_eq!(turns[0]["owed"]["done"]["body"]["from_turn"], "a");
    }

    /// The end says nothing of a debt, and its payment leaves none to state
    /// (review 12329 item 9).
    #[test]
    fn a_probes_debt_is_private_from_its_end_to_its_payment() {
        let mut probe = turn();
        probe["start"]["can_write"] = json!(false);
        let mut turns = Vec::new();
        close(&mut turns, &probe, &TurnOut::failed("restart"), now()).unwrap();
        assert_eq!(turns[0]["owed"], json!({"host":"one"}));
        let body = &turns[0]["body"];
        assert!(body.get("forge_has").is_none() && body.get("owed_host").is_none());
        let refused = json!({"turn":"t2-end","pushed":false,"commits":[],"refusal":"hook"});
        pay(&mut turns, &json!("one"), &refused, None).unwrap();
        assert_eq!(turns[0]["owed"]["refusal"], "hook");
        let pushed = json!({"turn":"t2-end","pushed":true,"head":H4});
        pay(&mut turns, &json!("one"), &pushed, None).unwrap();
        assert!(turns[0].get("owed").is_none());
        // A writer's is stated, and stated done.
        let mut turns = Vec::new();
        close(&mut turns, &turn(), &TurnOut::failed("restart"), now()).unwrap();
        assert_eq!(turns[0]["body"]["forge_has"], false);
        assert_eq!(turns[0]["body"]["owed_host"], "one");
        pay(&mut turns, &json!("one"), &pushed, None).unwrap();
        assert_eq!(turns[0]["owed"]["done"]["published"], false);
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

    fn link(start: &str, head: &str, at: &str, place: Option<u64>) -> Link {
        Link {
            id: Value::Null,
            place,
            at: at.into(),
            start: json!(start),
            head: json!(head),
        }
    }

    #[test]
    fn the_last_link_is_the_one_no_other_starts_at_whatever_the_clocks_say() {
        // The later turn's clock stepped back.
        let links = [
            link("H0", H1, "20261218T120100Z", Some(2)),
            link(H1, H2, "20261218T120000Z", Some(3)),
        ];
        assert_eq!(last_link(&links).unwrap().head, H2);
        let reversed = [links[1].clone(), links[0].clone()];
        assert_eq!(last_link(&reversed).unwrap().head, H2);
        // A turn that committed nothing leaves the head where it was.
        let still = [link(H1, H2, "b", Some(3)), link(H2, H2, "a", Some(4))];
        assert_eq!(last_link(&still).unwrap().head, H2);
        // A fork is ordered by the hub, and a link not yet stated is newest.
        let fork = [link(H1, H2, "z", Some(5)), link(H1, H3, "a", Some(6))];
        assert_eq!(last_link(&fork).unwrap().head, H3);
        let unstated = [link(H1, H3, "z", None), link(H1, H2, "a", Some(9))];
        assert_eq!(last_link(&unstated).unwrap().head, H3);
    }

    #[test]
    fn work_owed_on_another_host_is_no_link_of_this_tree() {
        let value = json!({"turns":[
            {"id":"a","body":{"can_write":true,"start_head":H1,"end_head":H2,"ended_at":"a"}},
            {"id":"b","body":{"can_write":true,"start_head":H2,"end_head":H3,"ended_at":"b"},
                "owed":{"host":"two","committed":H3}}]});
        let here: Vec<_> = links(&value, "one").into_iter().map(|l| l.head).collect();
        assert_eq!(here, [json!(H2)]);
        let there: Vec<_> = links(&value, "two").into_iter().map(|l| l.head).collect();
        assert_eq!(there, [json!(H2), json!(H3)]);
    }

    #[test]
    fn a_refused_run_alone_keeps_the_head_its_record_committed() {
        // The commit was made, and the list of commits was lost after it.
        let mut turns = vec![debt("a", None)];
        let lost = json!({"turn":"a","pushed":false,"commits":[],"head":H2,"refusal":"rev-list"});
        pay(
            &mut turns,
            &json!("one"),
            &lost,
            Some(&json!({"end_head":H2})),
        )
        .unwrap();
        assert_eq!(turns[0]["owed"]["committed"], H2);
        // Refused before the commit: the record names no head, nothing is kept.
        let mut turns = vec![debt("a", None)];
        let before = json!({"turn":"a","pushed":false,"commits":[],"head":H1,"refusal":"hook"});
        pay(
            &mut turns,
            &json!("one"),
            &before,
            Some(&json!({"can_write":false})),
        )
        .unwrap();
        assert!(turns[0]["owed"].get("committed").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_seats_own_ask_is_not_retired_while_its_send_is_publishing() {
        let (bus, _) = bus();
        let name = seat::document("control.desk");
        let example: Value = serde_json::from_str(include_str!(
            "../../../contracts/roles/evt.roles.question.v1.examples/ok/ask.json"
        ))
        .unwrap();
        let turn = "20261218T000000Z-one-desk-staged";
        let staged = |publishing: bool| {
            let mut value = json!({"seat":{"kind":"control","name":"desk"},
                "asks":[{"id":"q-0123abcd","kind":"question","turn":turn,
                    "task":{"repo":"demo","issue":12},"event_id":"ev-0123abcd",
                    "operation":"send"}],
                "events":[{"id":"ev-0123abcd","kind":"evt.roles.question","v":1,"turn":turn,
                    "sender":"bridge.one","role":"designer","body":example["body"],
                    "about":{"ask":"q-0123abcd","repo":"demo","issue":12}}]});
            if publishing {
                value["events"][0]["publishing"] = json!(true);
            }
            value
        };
        let mut doc = Record {
            name: name.clone(),
            revision: None,
            writing: None,
            value: Value::Null,
        };
        doc.save(&bus, staged(true)).await.unwrap();
        let closed = note("note.closed", "coordinator", Some(12));
        // A replay marked the send: the closing note waits for it.
        assert!(
            !topics::settle_parent(&bus, &mut doc, &closed)
                .await
                .unwrap()
        );
        assert_eq!(list(&doc.value, "asks").len(), 1);
        // Not marked, the ask and its draft go together.
        doc.save(&bus, staged(false)).await.unwrap();
        assert!(
            topics::settle_parent(&bus, &mut doc, &closed)
                .await
                .unwrap()
        );
        assert!(list(&doc.value, "asks").is_empty() && doc.value.get("events").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_handoff_record_that_nothing_names_is_swept_on_take() {
        let (bus, _) = bus();
        let name = "worker.impl.demo.12";
        let handoff = handoff_doc(name);
        let record: Value = serde_json::from_str(include_str!(
            "../../../contracts/bridge/doc.bridge.handoff.v1.examples/ok/record.json"
        ))
        .unwrap();
        let writer = record["role"]["turn"].clone();
        let seat_doc = seat::document(name);
        let mut doc = Record {
            name: seat_doc.clone(),
            revision: None,
            writing: None,
            value: Value::Null,
        };
        let seat = |value: Value| {
            let bus = bus.clone();
            let name = seat_doc.clone();
            async move {
                let live = bus.hub.doc_get(&name).await.unwrap();
                bus.put(&name, value, live.map(|d| d.revision))
                    .await
                    .unwrap();
            }
        };
        let r1 = bus.hub.doc_create(&handoff, record.clone()).await.unwrap();
        // Its writer's turn runs: kept.
        seat(json!({"turn":{"id":writer}})).await;
        sweep_handoff(&bus, &mut doc).await.unwrap();
        assert!(bus.hub.doc_get(&handoff).await.unwrap().is_some());
        // The seat names R1; a displaced writer wrote R2 after it. Both stay:
        // a delete would take R1 with it.
        seat(json!({"handoff":{"revision":r1.0,"turn":writer}})).await;
        let mut later = record.clone();
        later["role"]["turn"] = json!("20261219T090000Z-host-a-impl-demo-12-1-9");
        bus.hub.doc_update(&handoff, later, r1).await.unwrap();
        sweep_handoff(&bus, &mut doc).await.unwrap();
        assert!(bus.hub.doc_get(&handoff).await.unwrap().is_some());
        assert!(bus.hub.doc_get_at(&handoff, r1).await.unwrap().is_some());
        // The seat was cleared: nothing names a record, so it goes.
        seat(json!({"cleared":true})).await;
        sweep_handoff(&bus, &mut doc).await.unwrap();
        assert!(bus.hub.doc_get(&handoff).await.unwrap().is_none());
    }

    #[test]
    fn every_reviewer_role_starts_its_first_round_fresh() {
        let review = |round: u64| {
            let (env, body) = Draft::new("note.review", json!({"review":{"round":round}}))
                .stamp("controller", &kit::ScriptedClock::at_epoch());
            Message {
                env,
                body,
                place: kit::Place::new("notes", 1),
            }
        };
        for role in ["review", "review-final"] {
            let seat = seat::parts(&format!("worker.{role}.demo.12")).unwrap();
            assert!(first_review(&seat, &review(1)), "{role}");
            assert!(!first_review(&seat, &review(2)), "{role}");
        }
        let writer = seat::parts("worker.impl.demo.12").unwrap();
        assert!(!first_review(&writer, &review(1)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_alone_that_a_bind_takes_after_its_write_does_not_start() {
        let contracts = std::path::PathBuf::from("../../contracts");
        let p = kit::testing::player::Player::new(std::slice::from_ref(&contracts)).unwrap();
        let (hub, rules_hub) = (p.connect("bridge.one"), p.connect("rules"));
        let gates = p.hub.clone();
        let bus = Bus {
            hub,
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
        };
        let rules = rules_hub.doc_create(RULES, json!({})).await.unwrap();
        let name = seat::document("worker.impl.demo.12");
        let mut value: Value = serde_json::from_str(include_str!(
            "../../../contracts/bridge/doc.bridge.seat.v2.examples/ok/round-end-owed.json"
        ))
        .unwrap();
        value["bindings"][0]["host"] = json!("one");
        for turn in value["turns"].as_array_mut().unwrap() {
            turn["published"] = json!(true);
            if turn["owed"].is_object() {
                turn["owed"]["host"] = json!("one");
            }
        }
        let owing = value["turns"][1]["id"].clone();
        bus.hub.doc_create(&name, value).await.unwrap();
        let doc: Document = Arc::new(tokio::sync::Mutex::new(Record {
            name: name.clone(),
            revision: None,
            writing: None,
            value: Value::Null,
        }));
        let job = Job {
            id: "20261218T000000Z-one-impl-1".into(),
            turn: json!({"id":"20261218T000000Z-one-impl-1","binding":1,"started_at":"20261218T000000Z",
                "notes":[],"end_id":"t1-end","task":{"repo":"demo","issue":12},
                "round":false,"owed":owing}),
            request: json!({}),
        };
        // The run alone's write is made; its read of the rules is held.
        let held = gates.gate(&format!("get:{RULES}"));
        let begun = tokio::spawn({
            let (bus, doc) = (bus.clone(), doc.clone());
            async move { begin(&bus, &doc, &job, None, rules.0).await }
        });
        let mut begun = begun;
        tokio::select! {
            () = held.reached() => {}
            out = &mut begun => panic!("begun before the rules: {:?}", out.unwrap().map(|b| matches!(b, Begun::Started))),
        }
        // A bind over it takes the turn; the rules are as they were.
        let live = bus.hub.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(live.value["turn"]["id"], "20261218T000000Z-one-impl-1");
        let mut taken = live.value.clone();
        taken.as_object_mut().unwrap().remove("turn");
        taken["bindings"]
            .as_array_mut()
            .unwrap()
            .push(json!({"number":2,"host":"two","step":"dec-2","request":"req-2"}));
        bus.hub
            .doc_update(&name, taken, live.revision)
            .await
            .unwrap();
        held.open();
        assert!(matches!(begun.await.unwrap().unwrap(), Begun::Over));
    }
}
