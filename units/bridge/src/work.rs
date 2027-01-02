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

pub(super) fn handoff_doc(name: &str) -> String {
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

/// What the answer to the coordinator's request for a contract read is about, where
/// `msg` is one for the topic `seat` of the role `role` (hgl-ai#2691). The note has the
/// name of its step (`note_id` in the coordinator's routing), which its answer names as
/// its ask. None: it is another note, or one for another seat or task.
pub(super) fn contract_read(
    msg: &Message,
    role: &str,
    seat: &kit::hub::Seat,
) -> Option<kit::About> {
    let kit::hub::Seat::Topic { name, repo, issue } = seat else {
        return None;
    };
    let env = &msg.env;
    let about = env.about.as_ref()?;
    let addressed = match env.recipient()? {
        kit::hub::Seat::Control { name: to } => to == *name,
        to => to == *seat,
    };
    let asked = role == "designer"
        && env.kind == "note.assign"
        && env.v == 1
        && env.sender == "coordinator"
        && addressed
        && about.repo.as_ref() == Some(repo)
        && about.issue == Some(*issue)
        && about.pr.is_some_and(|pr| pr > 0)
        && about.head.is_some()
        && env.id == format!("note-{}", about.step.as_deref()?);
    asked.then(|| kit::About {
        repo: about.repo.clone(),
        issue: about.issue,
        pr: about.pr,
        head: about.head.clone(),
        step: about.step.clone(),
        ask: Some(env.id.clone()),
        ..Default::default()
    })
}

/// Whether the turn of the topic `seat` for this note claims the task's tree (roles,
/// turn and close): an architect's sign-off and a designer's contract read read it, and
/// a closure removes it. A second claim ends busy, with its note spent.
pub(super) fn claims(msg: &Message, role: &str, seat: &kit::hub::Seat) -> bool {
    msg.env.kind == "note.signoff" || contract_read(msg, role, seat).is_some() || closes(msg)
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
                ["account", "model", "effort", "session"]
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
            if let Some(effort) = bound.get("effort") {
                binding["effort"] = effort.clone();
            }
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

/// The versions of the context layers that the session of the binding in force has. None
/// where the turn starts a new session: roles then reads `main` (page 2, context in layers).
fn layers(value: &Value) -> Option<&Value> {
    let bound = bindings::in_force(value)?;
    bound.get("session")?;
    bound.get("layers")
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
    /// The row of the `ready` override that starts it, with no note and no debt.
    pub ready: Option<&'a Value>,
    /// The wrong-branch Ready refusal to mend without a model (`cmd.roles.turn.v5`).
    pub mend: Option<&'a mend::Order>,
    /// The note is a closure that a turn took and could not finish: it runs
    /// again, with no admission of its own.
    pub again: bool,
    pub rules: u64,
    /// The rules document at that revision.
    pub document: &'a Value,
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

/// The first artifacts of each step of a build's note, and of any failed first attempt.
/// A package can have thousands of files, and two such notes are more than a role reads
/// of one request. When the builder has already cut a list, `artifacts_total` gives the
/// full count.
fn few_artifacts(note: &mut Value) {
    fn shorten(entry: &mut Value) {
        const MOST: usize = 10;
        let total = entry.get("artifacts_total").and_then(Value::as_u64);
        let Some(files) = entry.get_mut("artifacts").and_then(Value::as_array_mut) else {
            return;
        };
        let total = total.unwrap_or(0).max(files.len() as u64);
        if files.len() > MOST {
            files.truncate(MOST);
        }
        let shown = files.len() as u64;
        if total > shown {
            files.push(json!(format!("and {} more", total - shown)));
        }
    }

    let steps = note
        .pointer_mut("/body/steps")
        .and_then(Value::as_array_mut);
    for step in steps.into_iter().flatten() {
        shorten(step);
        if let Some(first) = step.get_mut("first_attempt") {
            shorten(first);
        }
    }
}

/// The notes of the seat's earlier turns that the hub still holds, each whole but for a long
/// list of a build's artifacts. A task that was opened again starts from its own state: no turn of the life
/// before counts.
async fn history(bus: &Bus, value: &Value) -> Result<Vec<Value>> {
    let mut notes = Vec::new();
    let life = bindings::life(value);
    let turns = list(value, "turns").iter();
    for turn in turns.filter(|t| bindings::of_life(t, life)) {
        for id in list(&turn["body"], "notes")
            .iter()
            .filter_map(|n| n["id"].as_str())
        {
            if let Some(msg) = bus.hub.fetch(id).await? {
                let mut note = msg.to_json();
                few_artifacts(&mut note);
                notes.push(note);
            }
        }
    }
    Ok(notes)
}

/// A later reader or failed preparation on the new host did not transfer
/// the checkout. Look for the newest confirmed writer in this life.
fn resume_head<'a>(value: &'a Value, host: &str) -> Option<&'a str> {
    let life = bindings::life(value);
    let (writer, head) = list(value, "turns").iter().rev().find_map(|row| {
        let body = &row["body"];
        if !bindings::of_life(row, life) || body["can_write"] != true {
            return None;
        }
        let end = &row["owed"]["done"]["body"];
        [end, body].into_iter().find_map(|proof| {
            if proof["forge_has"] != true {
                return None;
            }
            Some((body["host"].as_str()?, proof["end_head"].as_str()?))
        })
    })?;
    (writer != host).then_some(head)
}

/// Use the same selection at request creation, admission and preparation.
/// An unpaid end must first recover its own checkout and checkpoint.
pub(super) fn required_head<'a>(value: &'a Value, turn: &Value) -> Option<&'a str> {
    let start = &turn["start"];
    if turn.get("ends_task").is_some()
        || turn.get("owed").is_some()
        || !matches!(start["role"].as_str(), Some("implementor" | "pin-updater"))
    {
        return None;
    }
    resume_head(value, start["host"].as_str()?)
}

impl Order<'_> {
    /// Whether it is a reviewer's first round, or that again: roles starts a new session for
    /// it beside a saved one (`Job::resume`). A note that names no round is of the first.
    fn first_review(&self) -> bool {
        let round = |msg: &Message| msg.body["review"]["round"].as_u64().unwrap_or(1);
        self.cfg.role == "reviewer" && self.note.is_some_and(|(msg, _)| round(msg) == 1)
    }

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
        // Roles decides whether a reviewer resumes: its first round starts
        // anew, a retry too, so the thread and the notes before go beside a
        // saved session. An author's saved session is given the thread too,
        // for the comments made since its last turn.
        let role = match &seat {
            kit::hub::Seat::Worker { role, .. } => seat::role(role),
            _ => "",
        };
        let fresh = session.is_none() || role == "reviewer";
        let text = if models && (fresh || role == "implementor") {
            let Some(text) = thread(bus, &task).await? else {
                return Ok(None);
            };
            Some(text)
        } else {
            None
        };
        ensure!(
            self.note.is_some()
                || self.owing.is_some()
                || self.ready.is_some()
                || self.mend.is_some(),
            "nothing to do"
        );

        let at = utc_stamp(now);
        let id = format!("{at}-{host}-{}-{}", token(&cfg.name), new_id());
        let role = match &seat {
            kit::hub::Seat::Worker { role, .. } => role.as_str(),
            _ => "",
        };
        // What the turn may do is roles' to say, once the tree is checked out
        // (cmd.bridge.prepared.v1). Until its preparation is saved, this start
        // writes nothing, runs no model and names no head.
        let mut start = json!({"id":id,"phase":"started","started_at":at,"seat":seat,
            "role":cfg.role,"task":task,"binding":cfg.binding["number"],"host":host,
            "family":null,"can_write":false,"notes":[]});
        let mut target = json!({"kind":"inbox"});
        if worker {
            target = json!({"kind":"tree","repo":task["repo"],"issue":task["issue"]});
            start["target"] = target.clone();
            if matches!(role, "debug" | "test") {
                target["tree"] = json!(seat::tree(&seat, host));
            }
        }
        let mut request = json!({"turn_id":id,"seat":seat,"role":cfg.role,"binding":cfg.binding,
            "target":target});
        // Without it tree refuses the place of a task that was opened again.
        if let Some(life) = bindings::task_life(value) {
            request["life"] = json!(life);
        }
        if self.mend.is_none()
            && let Some(layers) = layers(value).filter(|_| !self.first_review())
        {
            request["layers"] = layers.clone();
        }
        let mut turn = json!({"id":id,"started_at":at,"notes":[],"end_id":new_id(),"task":task,
            "binding":cfg.binding["number"]});
        if let Some(mend) = self.mend {
            if let Some(rule) = mend.ready.body.get("rule") {
                turn["flow"] = rule.clone();
            }
        } else if cfg.role == "implementor"
            && let Some(rule) = flow::for_task(bus, &self.document["flow"], &task).await?
        {
            request["flow"] = rule.clone();
            turn["flow"] = rule;
        }
        if let Some((msg, delivered)) = self.note {
            let from = msg.env.from_seat().map_or_else(
                || json!(bus.senders.written(&msg.env.sender)),
                |seat| json!(seat),
            );
            let kind = msg.env.kind.trim_start_matches("note.");
            if self.again {
                turn["again"] = json!(msg.env.id);
            } else {
                start["notes"] =
                    json!([{"id":msg.env.id,"seq":msg.place.seq,"kind":kind,"from":from}]);
                turn["notes"] = json!([msg.env.id]);
                let to = ways::addressee(&cfg.name, msg)?;
                turn["notice"] = completion::notice(&json!(to), msg);
            }
            if let Some(about) = completion::turn_about(msg, &task) {
                turn["about"] = json!(about);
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
            // The handoff is of the turn that wrote it, and never of its end.
            if owing["body"]["id"].is_string() {
                request["owed"]["writer"] = owing["body"]["id"].clone();
            }
            if let Some(why) = owing["owed"].get("refusal") {
                request["owed"]["refusal"] = why.clone();
            }
            if let Some(head) = pinned(owing) {
                request["owed"]["committed"] = head.clone();
            }
            turn["owed"] = owing["id"].clone();
            start["from_turn"] = owing["id"].clone();
        }
        if let Some(row) = self.ready {
            let by = &row["request"];
            start["override"] = by.clone();
            turn["override"] = by.clone();
            if row.get("waiver").is_some() {
                // Never queue this as a manual override. A withdrawn admission
                // must take a fresh look at the grant and the outstanding ask.
                turn["waived"] = row.clone();
            }
            request["override"] = json!({"request":by,"way":ways::READY,"repo":task["repo"],
                "issue":task["issue"],"head":row["head"]});
        }
        if let Some(mend) = self.mend {
            let refusal_id = &mend.refusal.env.id;
            start["mend"] = json!(refusal_id);
            turn["mend"] = json!(refusal_id);
            turn["mend_branch"] = mend.branch["branch"].clone();
            if let Some(head) = mend
                .ready
                .env
                .about
                .as_ref()
                .and_then(|about| about.head.as_deref())
            {
                turn["mend_head"] = json!(head);
            }
            if let Some(ov) = mend.ready.body.get("override") {
                turn["mend_override"] = ov.clone();
            }
            if let Some(about) = completion::turn_about(&mend.refusal, &task) {
                turn["about"] = json!(about);
            }
            request["mend"] = json!({
                "ready": mend.ready.to_json(),
                "refusal": mend.refusal.to_json(),
                "branch": mend.branch,
            });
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
            let notes = if fresh {
                history(bus, value).await?
            } else {
                Vec::new()
            };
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
        if models {
            let binding = bindings::in_force(value).filter(|_| !self.first_review());
            let given = owner_ways::given(&self.document["ways"], self.rules, &cfg.role, binding);
            if let Some(ways) = given {
                turn["ways"] = owner_ways::kept(&ways);
                request["ways"] = ways;
            }
        }
        turn["start"] = start;
        if let Some(head) = required_head(value, &turn) {
            request["target"]["resume_head"] = json!(head);
        }
        let mut job = Job {
            id,
            turn,
            request,
            delivered: false,
            ready: false,
            read: self
                .note
                .and_then(|(msg, _)| contract_read(msg, &cfg.role, &seat)),
            tree: None,
            undo: Default::default(),
        };
        let given_up = match self.note {
            Some((msg, _)) => replies::given_up(bus, value, msg).await,
            None => Vec::new(),
        };
        job.asks(value, &given_up, None);
        Ok(Some(job))
    }
}

impl Job {
    fn set_flow(&mut self, rule: Option<&Value>) {
        for value in [&mut self.request, &mut self.turn] {
            let fields = value.as_object_mut().unwrap();
            match rule {
                Some(rule) => fields.insert("flow".into(), rule.clone()),
                None => fields.remove("flow"),
            };
        }
    }

    /// Tell the turn which asks are outstanding as it starts, by the seat's document
    /// `value`: its asks, less those `given_up`, with the one that the note answers.
    /// The stored handoff can still list a wait that is over.
    fn asks(&mut self, value: &Value, given_up: &[Value], found: Option<&replies::Match>) {
        let mut asked = replies::outstanding(value);
        if let Some(ids) = asked.as_array_mut() {
            ids.retain(|id| !given_up.contains(id));
            if let Some(found) = found.filter(|f| !ids.contains(&f.ask["id"])) {
                ids.push(found.ask["id"].clone());
            }
        }
        if let Some(handoff) = self.request.get_mut("handoff") {
            list_asked(&mut handoff["record"], asked);
        }
    }
}

/// What a person can do where [`Order::job`] has no inputs.
pub(super) fn no_inputs(name: &str) -> Result<String> {
    let task = seat::task(&seat::parts(name)?);
    let (repo, issue) = (&task["repo"], &task["issue"]);
    let repo = repo.as_str().context("no task")?;
    Ok(format!(
        "{name} waits for the text of {repo}#{issue} or its handoff: \
         `hgl-ai state override rebuild` folds the task's thread again"
    ))
}

pub(super) enum Begun {
    Started,
    /// Nothing is written. The note waits for another look at the document.
    Not,
    /// As [`Begun::Not`]: a wait that the note would end is not known to be over. That
    /// can have changed since, so it is said here and not looked up after.
    Unproven,
    /// The note has its end already.
    Over,
}

async fn withdraw(bus: &Bus, doc: &mut Record, id: &str) -> Result<()> {
    doc.amend(bus, &|value: &Value| {
        if value["turn"]["id"] != id {
            return Ok(None);
        }
        let mut next = value.clone();
        give_back::take(&mut next)?;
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
    job: &mut Job,
    msg: Option<&Message>,
    basis: impl Into<place::Basis>,
    // The control seat of a topic, for a wait from before its topics.
    parent: Option<(&str, &Value)>,
    admission: &bound::Admission,
) -> Result<Begun> {
    let mut doc = doc.lock().await;
    seat::read(bus, &mut doc).await?;
    let host = bus.host()?;
    // The row of a `ready` waits still, at the revision that the start replaces.
    let by = &job.turn["override"];
    let mend = &job.turn["mend"];
    let asked = match job.turn.get("waived") {
        Some(row) => ways::still_waived(&doc.value, row, bus.hub.clock().now()),
        None => by.is_null() || ways::readies(&doc.value).is_some_and(|r| r["request"] == *by),
    };
    let unmended = mend.is_null()
        || (!mend::handled(&doc.value, mend)
            && doc.value.get("closing").is_none()
            && list(&doc.value, "asks")
                .iter()
                .all(|a| !dispatch::waiting(a))
            && bindings::owing(&doc.value, host).next().is_none());
    let ready = asked
        && unmended
        && required_head(&doc.value, &job.turn) == job.request["target"]["resume_head"].as_str()
        && bindings::in_force(&doc.value)
            .is_some_and(|b| b["host"] == host && b["number"] == job.turn["binding"])
        && doc.value.get("turn").is_none()
        && ((msg.is_none() && by.is_null() && mend.is_null()) || doc.value.get("ended").is_none())
        && doc.value["cleared"] != true
        && bindings::published(&doc.value);
    if !ready {
        return Ok(Begun::Not);
    }
    let mut note = None;
    let mut found = None;
    let mut given_up = Vec::new();
    if let Some(msg) = msg {
        // What admission checked, checked again at the revision that the
        // start replaces: a replay can mark a send in between.
        let journal = dispatch::journal(bus, &doc.name, &doc.value).await?;
        let older = parent.is_some_and(|(_, v)| dispatch::replies_to(&bus.senders, v, msg));
        given_up = replies::given_up(bus, &doc.value, msg).await;
        if dispatch::waits(&bus.senders, &doc.value, msg) && !older && given_up.is_empty() {
            return Ok(Begun::Unproven);
        }
        if dispatch::publishing(&bus.senders, &doc.value, &journal, msg) {
            return Ok(Begun::Not);
        }
        let key = dispatch::note_key(&msg.env.id);
        let name = seat::name_of(&doc.name);
        let to = json!(ways::addressee(name, msg)?);
        let old = bus.hub.doc_get(&key).await?;
        if job.delivered && !old.as_ref().is_some_and(|old| ways::delivers(&old.value)) {
            return Ok(Begun::Not);
        }
        let mut value = json!({"seat":to,"note":msg.env.id,"seq":msg.place.seq});
        if let Some(old) = &old {
            if !passed::readable(bus, &msg.env.id, &old.value) {
                return Ok(Begun::Not);
            }
            if old.value.get("end").is_some() {
                return Ok(Begun::Over);
            }
            if !ways::ours(name, &old.value["seat"]) {
                return Ok(Begun::Not);
            }
            value = old.value.clone();
        }
        job.undo.note(&msg.env.id, &value);
        value["end"] = json!({"kind":"turn","turn":job.id,"at":job.turn["started_at"]});
        ways::settle(&mut value, "done");
        note = Some((key, value, old.map(|d| d.revision)));
        let Some(reply) = replies::admit(bus, (&doc.name, &doc.value), parent, msg).await? else {
            return Ok(Begun::Not);
        };
        if replies::makes_ready(msg, reply.as_ref()) {
            // Older waits without a snapshot also complete without a flow row.
            let rule = reply
                .as_ref()
                .and_then(|found| found.ask.get("ready_flow"))
                .filter(|rule| !rule.is_null());
            job.set_flow(rule);
        } else if job.ready {
            return Ok(Begun::Not);
        }
        found = reply;
    }
    let mut next = doc.value.clone();
    next["turn"] = job.turn.clone();
    if let Some(msg) = msg {
        // Whoever finds the turn admitted ends these, though the hub no
        // longer has the note.
        next["turn"]["answers"] = replies::ends(&doc.name, &doc.value, msg, found.as_ref());
        if let Some(ids) = next["turn"]["answers"].as_array_mut() {
            ids.extend(given_up.iter().cloned());
        }
        if let Some(found) = &found {
            let at = note.as_ref().and_then(|(_, _, at)| *at);
            replies::claim(&doc.name, &mut next, &msg.env.id, at, found)?;
        }
    }
    if msg.is_some() {
        job.undo.asks = dispatch::taken_asks(&doc.value, &next["turn"]["answers"]);
    }
    // A wait can have ended since the job was made.
    job.asks(&doc.value, &given_up, found.as_ref());
    if bus.stopping() || !doc.save_if_current(bus, next).await? {
        return Ok(Begun::Not);
    }
    // The other bridge of this host can have written a wait since admission looked. From
    // here on it writes one after this turn. A rule, the place or the login's allowance changed
    // during admission is processed in watch order.
    if !admission.free_elsewhere(bus).await
        || !basis.into().stands(bus).await?
        || accounts::unheard(bus, &job.request["binding"]["account"]).await?
        || ways::expired(&job.turn, bus.hub.clock().now())
    {
        withdraw(bus, &mut doc, &job.id).await?;
        return Ok(Begun::Not);
    }
    if msg.is_none() {
        // A run alone states no start. Its end says all of it. A bind may
        // have taken the turn after its write: the command starts only for
        // the document's own turn.
        seat::read(bus, &mut doc).await?;
        if doc.value["turn"]["id"] != job.id {
            return Ok(Begun::Over);
        }
        return Ok(Begun::Started);
    }
    if let (Some(msg), Some(found)) = (msg, &found)
        && !replies::stands(bus, (&doc.name, &doc.value), parent, msg, found).await?
    {
        withdraw(bus, &mut doc, &job.id).await?;
        return Ok(Begun::Not);
    }
    // A new try can begin after the first look, as a `fresh` can for a reply.
    if let Some(msg) = msg
        && !given_up.is_empty()
        && !replies::still_given_up(bus, &doc.value, msg, &given_up).await
    {
        withdraw(bus, &mut doc, &job.id).await?;
        return Ok(Begun::Unproven);
    }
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
    if !settle_answers(bus, &mut doc, &job.id).await? {
        return Ok(Begun::Over);
    }
    replies::matched(job, &doc.value["turn"]);
    // Its start is stated once it is prepared, or with its end.
    completion::publish_notice(bus, &job.turn).await?;
    seat::read(bus, &mut doc).await?;
    if doc.value["turn"]["id"] != job.id {
        return Ok(Begun::Over);
    }
    Ok(Begun::Started)
}

/// Fill the list of a handoff `record` with the asks that are outstanding.
fn list_asked(record: &mut Value, asked: Value) {
    if let Some(role) = record.get_mut("role").and_then(Value::as_object_mut)
        && (role.contains_key("asked") || asked != json!([]))
    {
        role.insert("asked".into(), asked);
    }
}

/// Whether the stored record `live` says what `record` would: the same in all but the
/// list, which lacks none of the asks. The hub keeps few revisions, so one text is
/// written once.
fn says(live: &Value, record: &Value) -> bool {
    let text = |record: &Value| {
        let mut text = record.clone();
        if let Some(role) = text.get_mut("role").and_then(Value::as_object_mut) {
            role.remove("asked");
        }
        text
    };
    let listed = list(&live["role"], "asked");
    let mut asked = list(&record["role"], "asked").iter();
    asked.all(|id| listed.contains(id)) && text(live) == text(record)
}

/// End the asks that the admitted note answers, as the turn's reservation
/// saved them. False: the turn is no longer the document's.
async fn settle_answers(bus: &Bus, doc: &mut Record, id: &str) -> Result<bool> {
    let name = doc.name.clone();
    doc.amend(bus, &|value: &Value| {
        if value["turn"]["id"] != id {
            return Ok(None);
        }
        let mut next = value.clone();
        replies::commit(&name, &mut next);
        Ok((next != *value).then_some(next))
    })
    .await?;
    Ok(doc.value["turn"]["id"] == id)
}

/// Give back the turn `id`, whose command never ran ([`give_back`]). `job`: the command's turn.
/// False: a bind decided its end.
async fn put_back(
    bus: &Bus,
    doc: &mut Record,
    (id, job): (&str, &str),
    undo: &give_back::Undo,
) -> Result<bool> {
    // The run alone of a turn that a restart cut short: that turn owes it still.
    if job != id {
        doc.amend(bus, &|value: &Value| {
            if value["turn"]["id"] != id || value["turn"]["first"]["id"] != job {
                return Ok(None);
            }
            let mut next = value.clone();
            let turn = next["turn"].as_object_mut().context("no turn")?;
            Ok(turn.remove("first").map(|_| next))
        })
        .await?;
        return Ok(true);
    }
    if !give_back::decide(bus, doc, id, undo).await? {
        return give_back::over(bus, &json!(id), undo).await;
    }
    give_back::reopen(bus, &doc.value).await?;
    withdraw(bus, doc, id).await?;
    Ok(true)
}

/// Run the command of a turn that has begun. `name` is whose loop gets its end.
/// `turn` is the document's turn, which a run alone after a restart is not.
pub(super) fn run(
    bus: &Bus,
    opts: &Options,
    cfg: SeatConfig,
    doc: Document,
    (turn, mut job): (String, Job),
    name: String,
    turns: &mut Turns,
) -> RunningTurn {
    let (decision, rx) = mpsc::channel(4);
    let warning = Arc::new(Mutex::new(None));
    let login = cfg.binding["account"].clone();
    let mut handler = note_send::Handler::new(
        bus.direct(),
        cfg,
        doc,
        (turn.clone(), job.id.clone()),
        warning.clone(),
    );
    handler.read = job.read.clone();
    let running = RunningTurn {
        id: turn,
        job: job.id.clone(),
        delivery: None,
        mend: None,
        more: Vec::new(),
        topic: None,
        claims: None,
        login,
        moved: false,
        decision,
        warning,
        ending: false,
    };
    let program = accounts::Program::roles(opts);
    if let Some(link) = &bus.link {
        link.runs(true);
    }
    let tree = job.tree.take();
    if let Some(tree) = &tree
        && let Err(error) = tree.starts(&job.id)
    {
        tracing::warn!(
            "claims beside {} wait, as its lock does not name it: {error}",
            job.id
        );
    }
    turns.spawn(async move {
        let _tree = tree;
        (name, role_service::turn(program, job, handler, rx).await)
    });
    running
}

/// Fence the note of the document's turn, where its end is not written yet:
/// a write without one moves its revision, so the bridge that started the
/// turn cannot write that end after. True: the turn ran.
pub(super) async fn admitted(bus: &Bus, value: &Value) -> Result<bool> {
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

/// The start of this turn that is on the hub, stated by any bridge. Another message
/// under its id, or a start that is not the saved one, is an error: it decides nothing of
/// the turn, which stays (cmd.bridge.prepared.v1, check 9).
async fn retained(bus: &Bus, value: &Value) -> Result<Option<Message>> {
    let turn = &value["turn"];
    let id = turn["id"].as_str().context("missing turn id")?;
    let Some(event) = bus.hub.fetch(id).await? else {
        return Ok(None);
    };
    let from = event.env.sender.strip_prefix("bridge.");
    let schema = format!("evt.bridge.turn.v{}", event.env.v);
    let ours = from.is_some_and(kit::hub::is_host)
        && event.env.kind == "evt.bridge.turn"
        && matches!(event.env.v, 2 | 3)
        && event.body["phase"] == "started"
        && event.body["id"] == id
        && event.body["seat"] == value["seat"]
        && event.body["binding"] == turn["binding"]
        && completion::same_notes(turn, &event.body)
        && (!turn["prepared"].is_object() || event.body == turn["start"])
        && bus.check(&schema, &event.body).is_ok();
    if !ours {
        return Err(seat::Unread::conflict(&value["seat"], id)?);
    }
    Ok(Some(event))
}

/// The start of a turn that prepared nothing and whose document has none.
async fn snapshot(bus: &Bus, value: &Value, rules: &Value) -> Result<Value> {
    let turn = &value["turn"];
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
    let mut start = json!({"id":turn["id"],"phase":"started","started_at":turn["started_at"],
        "seat":seat,"role":role,"task":seat::task(&seat),"binding":turn["binding"],
        "host":binding["host"],"family":null,"can_write":false,"notes":[]});
    if let Some(effort) = binding.get("effort") {
        start["effort"] = effort.clone();
    }
    if let Some(mend) = turn.get("mend") {
        start["mend"] = mend.clone();
    }
    for note in list(turn, "notes") {
        let mut row = json!({"id":note});
        if let Some(msg) = bus.hub.fetch(note.as_str().context("bad note")?).await? {
            row["seq"] = json!(msg.place.seq);
            row["kind"] = json!(msg.env.kind.trim_start_matches("note."));
            row["from"] = msg
                .env
                .from_seat()
                .map_or_else(|| json!(bus.senders.written(&msg.env.sender)), |s| json!(s));
        }
        start["notes"].as_array_mut().unwrap().push(row);
    }
    if let kit::hub::Seat::Worker { .. } = &seat {
        start["target"] = json!({"kind":"tree","repo":start["task"]["repo"],
            "issue":start["task"]["issue"]});
    }
    bus.check("evt.bridge.turn.v3", &start)?;
    Ok(start)
}

/// Roles prepared the turn, and the bridge saved it, or a start of it is on
/// the hub that says as much. Any other turn ended before it did anything.
pub(super) fn accepted(turn: &Value) -> bool {
    turn["prepared"].is_object() || turn["retained"] == true
}

/// A restart cannot tell what this turn left in its tree: a writer's in the
/// task's, a debug or test worker's model in its own copy.
pub(super) fn round(start: &Value) -> bool {
    start["can_write"] == true
        || (start["family"].is_string()
            && matches!(start["role"].as_str(), Some("debugger" | "test-writer")))
}

/// What a bridge that is not the turn's own finds of the document's turn.
pub(super) enum Cut {
    /// Its note's end names it. The turn has its start, and in `answers` the
    /// asks that its note ended.
    Admitted(Value),
    /// Its note is fenced and has no end of it: no turn ran.
    Not,
}

/// Settle the document's turn for a bridge that takes it over: the turn's
/// own after a restart, or another host's. Without `state` its start is not published here:
/// the turn's end keeps it for the bridge that has the seat. Where the hub has another
/// message under the turn's id, the error is a [`seat::Unread`], and the turn stays.
pub(super) async fn cut(
    bus: &Bus,
    value: &Value,
    rules: &Value,
    state: bool,
) -> Result<Option<Cut>> {
    let Some(turn) = value.get("turn") else {
        return Ok(None);
    };
    // It never ran, whatever its note says yet.
    if give_back::marked(value)?.is_some() {
        give_back::reopen(bus, value).await?;
        return Ok(Some(Cut::Not));
    }
    if !admitted(bus, value).await? {
        return Ok(Some(Cut::Not));
    }
    let mut turn = turn.clone();
    let event = retained(bus, value).await?;
    if !turn["prepared"].is_object()
        && let Some(event) = event
    {
        turn["round"] = json!(round(&event.body));
        if turn.get("about").is_none()
            && let Some(about) = completion::turn_about(&event, &event.body["task"])
        {
            turn["about"] = json!(about);
        }
        turn["start"] = event.body;
        turn["retained"] = json!(true);
    } else if turn.get("start").is_none() {
        turn["start"] = snapshot(bus, value, rules).await?;
    }
    // A turn of a bridge from before these fields has only its note.
    if (turn.get("notice").is_none() || turn.get("answers").is_none())
        && let Some(note) = turn["notes"][0].as_str()
        && let Some(msg) = bus.hub.fetch(note).await?
    {
        if turn.get("notice").is_none() {
            turn["notice"] = completion::notice(&json!(msg.env.recipient()), &msg);
        }
        if turn.get("answers").is_none() {
            turn["answers"] = dispatch::admitted_before(value, &msg);
        }
    }
    // The start of a turn that prepared nothing goes out with its end: its
    // own bridge may still save a preparation, and one write decides.
    if state && accepted(&turn) {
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
        seat::read(bus, &mut doc).await?;
        if doc.value["seat"]["kind"] == "worker" {
            ensure!(
                bindings::host(&doc.value) == Some(bus.host()?),
                "seat not held"
            );
        }
        publish_ends(bus, &mut doc).await?;
        sweep_handoff(bus, &mut doc).await?;
        doc.value.clone()
    };
    // Read with the turn, before it leaves the document: nothing starts in its tree until
    // the claim is settled.
    if let Some(claim) = claims::left(&value, bus.host()?) {
        bus.bound.left.lock().unwrap().push(claim);
    }
    let Some(cut) = cut(bus, &value, rules, true).await? else {
        return Ok(());
    };
    ensure!(bindings::host(&value) == Some(bus.host()?), "seat not held");
    let id = value["turn"]["id"].as_str().context("missing turn id")?;
    let mut record = doc.lock().await;
    let Cut::Admitted(turn) = cut else {
        return withdraw(bus, &mut record, id).await;
    };
    // Nothing was stated of a run alone, nor of a close run again that had
    // not prepared. The next run takes its debt up, or the close.
    // A mend keeps its durable refusal id in the ended turn so restart never retries it.
    if list(&turn, "notes").is_empty() && turn.get("mend").is_none() && !accepted(&turn) {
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
    settle_answers(bus, &mut record, id).await?;
    drop(record);
    if turn["round"] != true {
        finish(bus, doc, (id, id), &TurnOut::failed("restart"), true).await?;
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
    admission: &bound::Admission,
) -> Result<Option<(String, Job)>> {
    let value = {
        let mut doc = doc.lock().await;
        seat::read(bus, &mut doc).await?;
        doc.value.clone()
    };
    let turn = &value["turn"];
    if turn["round"] != true || turn.get("start").is_none() {
        return Ok(None);
    }
    let owing = json!({"id":turn["end_id"],"body":{"id":turn["id"]}});
    let order = Order {
        cfg,
        value: &value,
        control: None,
        note: None,
        owing: Some(&owing),
        ready: None,
        mend: None,
        again: false,
        rules,
        // The interrupted turn already took its rules.
        document: &Value::Null,
    };
    let Some(mut job) = order.job(bus).await? else {
        tracing::warn!("the run alone of {} waits for its inputs", cfg.name);
        return Ok(None);
    };
    job.set_flow(turn.get("flow"));
    let id = turn["id"].as_str().context("missing turn id")?.to_owned();
    let mut record = doc.lock().await;
    let host = bus.host()?;
    let written = record
        .amend(bus, &|value: &Value| {
            let here = bindings::in_force(value)
                .is_some_and(|b| b["host"] == host && b["number"] == job.turn["binding"]);
            // Asked at each try: the stop can come between two.
            if value["turn"]["id"] != id || !here || bus.stopping() {
                return Ok(None);
            }
            let mut next = value.clone();
            next["turn"]["first"] = job.turn.clone();
            Ok(Some(next))
        })
        .await?;
    // As in `begin`: the run is taken back, and the turn owes it still.
    if written && !admission.free_elsewhere(bus).await {
        let before = turn.get("first");
        record
            .amend(bus, &|value: &Value| {
                if value["turn"]["id"] != id || value["turn"]["first"]["id"] != job.id {
                    return Ok(None);
                }
                let mut next = value.clone();
                let turn = next["turn"].as_object_mut().unwrap();
                match before {
                    Some(before) => turn.insert("first".into(), before.clone()),
                    None => turn.remove("first"),
                };
                Ok(Some(next))
            })
            .await?;
        return Ok(None);
    }
    // A wait can have ended since the job was made.
    job.asks(&record.value, &[], None);
    Ok(written.then_some((id, job)))
}

/// Write the handoff record, decide the end that names it, publish and mark.
/// False: a bind decided this turn's end, so this bridge states nothing.
/// `waits`: a note for the seat waits here, or may. A turn whose command never ran has no end:
/// it is given back ([`put_back`]).
pub(super) async fn finish(
    bus: &Bus,
    doc: &Document,
    // The document's turn, and the command's.
    (id, job): (&str, &str),
    out: &TurnOut,
    waits: bool,
) -> Result<bool> {
    let mut doc = doc.lock().await;
    // Only a document that can be read says whose the turn is. Nothing is written on
    // another, here or at a later try.
    seat::read(bus, &mut doc).await?;
    if let Some(undo) = &out.unstarted {
        return put_back(bus, &mut doc, (id, job), undo).await;
    }
    if doc.value["turn"]["id"] != id {
        return Ok(false);
    }
    let key = handoff_doc(seat::name_of(&doc.name));
    let now = bus.hub.clock().now();
    let turn = finishing_turn(&doc.value);
    let end_id = turn["end_id"].clone();
    let recovered = ways::recover_waiver(bus, &doc.value, out).await?;
    let parts = store_last_message(bus, &doc.value["seat"], turn, out).await;
    loop {
        let handoff = match out.result.get("handoff") {
            Some(record) => match write_handoff(bus, &mut doc, id, record).await? {
                Some(revision) => Some(revision),
                None => return Ok(false),
            },
            None => None,
        };
        // The record lists these asks. An end that names it is decided only
        // while the document has the same ones.
        let listed = replies::outstanding(&doc.value);
        let stale = std::sync::atomic::AtomicBool::new(false);
        let decided = doc
            .amend(bus, &|value: &Value| {
                if value["turn"]["id"] != id {
                    return Ok(None);
                }
                if handoff.is_some() && replies::outstanding(value) != listed {
                    stale.store(true, std::sync::atomic::Ordering::Relaxed);
                    return Ok(None);
                }
                let mut next = ended_with_ready(value, out, handoff, waits, now, recovered)?;
                if let Some(parts) = parts
                    && finishing_turn(value)["end_id"] == end_id
                {
                    let ends = next["turns"].as_array_mut().context("invalid turns")?;
                    let end = ends.last_mut().context("missing decided end")?;
                    ensure!(end["id"] == end_id, "wrong decided end");
                    end["body"]["last_message_parts"] = json!(parts);
                }
                Ok(Some(next))
            })
            .await?;
        if decided {
            break;
        }
        if stale.into_inner() {
            continue;
        }
        if let Some(ours) = handoff {
            forget_handoff(bus, &doc, &key, ours).await?;
        }
        return Ok(false);
    }
    publish_ends(bus, &mut doc).await?;
    Ok(true)
}

fn finishing_turn(value: &Value) -> &Value {
    let turn = &value["turn"];
    turn.get("first").unwrap_or(turn)
}

fn matching_worker_record(turn: &Value, out: &TurnOut) -> bool {
    let record = &out.result["record"];
    let seat = &turn["start"]["seat"];
    seat["kind"] == "worker" && record["seat"] == *seat && record["id"] == turn["id"]
}

/// Store the redacted text before the seat write that decides its end. A
/// partial write leaves unreferenced parts, which an identical retry can use.
async fn store_last_message(bus: &Bus, seat: &Value, turn: &Value, out: &TurnOut) -> Option<usize> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};

    if !out.model_ran || *seat != turn["start"]["seat"] || !matching_worker_record(turn, out) {
        return None;
    }
    let end = turn["end_id"].as_str().filter(|id| kit::hub::is_id(id))?;
    let mut source = out.last_message.as_ref()?.lock().await;
    source.seek(SeekFrom::Start(0)).await.ok()?;
    let mut bytes = Vec::with_capacity(65_536);
    let mut part = 0;
    loop {
        let available = 65_536 - bytes.len();
        let read = (&mut *source)
            .take(available as u64)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        if bytes.is_empty() {
            return (part > 0).then_some(part);
        }
        let chunk = match std::str::from_utf8(&bytes) {
            Ok(chunk) => chunk,
            Err(error) if read == available && error.error_len().is_none() => {
                std::str::from_utf8(&bytes[..error.valid_up_to()]).ok()?
            }
            Err(_) => return None,
        };
        let split = chunk.len();
        let key = format!("doc.bridge.turn-message.{end}.{part}");
        let value = json!({"end":end,"turn":turn["id"],"part":part,"text":chunk});
        if bus.check("doc.bridge.turn-message.v1", &value).is_err()
            || (bus.hub.doc_create(&key, value.clone()).await.is_err()
                && !matches!(bus.hub.doc_get(&key).await, Ok(Some(live)) if live.value == value))
        {
            tracing::warn!(end, part, "could not store worker closing message part");
            return None;
        }
        bytes.drain(..split);
        part += 1;
    }
}

/// A record that no end names. Deleting purges the record's history, so only
/// where ours is the live one and the document names none.
pub(super) async fn forget_handoff(
    bus: &Bus,
    doc: &Record,
    key: &str,
    ours: Revision,
) -> Result<()> {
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
pub(super) async fn write_handoff(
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
    loop {
        // The record's revision is read first: a clearing that deletes it
        // after the turn is seen fails this write, where a later read would
        // find no record and create it again.
        let live = bus.hub.doc_get(&key).await?;
        seat::read(bus, doc).await?;
        if doc.value["turn"]["id"] != id {
            return Ok(None);
        }
        // What the seat still waits for is the journal's to say, not roles'.
        list_asked(&mut record, replies::outstanding(&doc.value));
        bus.check("doc.bridge.handoff.v1", &record)?;
        if let Some(live) = &live
            && says(&live.value, &record)
        {
            return Ok(Some(live.revision));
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

/// The end's body, with what the round end left. Its half of the pair keeps
/// what the start says: the binding, the head and whether it may write.
fn end_body(turn: &Value, out: &TurnOut, now: Time) -> Result<Value> {
    let mut body = out.end_event(turn, now)?;
    if matching_worker_record(turn, out)
        && body["summary"].is_string()
        && let Some(truncated) = out.result["record"]["summary_truncated"].as_bool()
    {
        body["summary_truncated"] = json!(truncated);
    }
    // A turn that prepared nothing did nothing, and leaves no debt.
    if !accepted(turn) {
        return Ok(body);
    }
    // A wrong-branch Ready mend commits nothing, always states end_head, and keeps
    // any unproven push debt privately in doc.bridge.seat (`row` removes forge_has/owed_host).
    if turn.get("mend").is_some() {
        let result = &out.result;
        let (record, end) = (&result["record"], &result["round_end"]);
        let head = [
            &end["head"],
            &record["end_head"],
            &turn["start"]["start_head"],
        ]
        .into_iter()
        .find(|h| h.is_string());
        if let Some(head) = head {
            body["end_head"] = head.clone();
        }
        let pushed = end["pushed"].as_bool().or(record["forge_has"].as_bool());
        if pushed == Some(true) && body["end_head"].is_string() {
            body["forge_has"] = json!(true);
        } else {
            body["forge_has"] = json!(false);
            body["owed_host"] = body["host"].clone();
        }
        return Ok(body);
    }
    // Neither does a read-only turn: only a writer, and a model in its own
    // copy, leave a round end.
    if turn["round"] != true {
        return Ok(body);
    }
    let writer = body["can_write"] == true;
    let result = &out.result;
    let (record, end) = (&result["record"], &result["round_end"]);
    // Roles names a committed head only in its record. The round end's own
    // head is the prior link where the commit itself was refused: that is
    // no head of this end, which then states none (review 12329 item 10).
    let committed = end["pushed"] == true || !list(end, "commits").is_empty();
    let mut head = &record["end_head"];
    if !head.is_string() && committed {
        head = &end["head"];
    }
    let pushed = end["pushed"].as_bool().or(record["forge_has"].as_bool());
    if !head.is_string() && pushed == Some(true) {
        // The forge has the tree, and no head of its own is named.
        head = &turn["start"]["start_head"];
    }
    if head.is_string() {
        body["end_head"] = head.clone();
    }
    let still = !head.is_string() || *head == turn["start"]["start_head"];
    if pushed == Some(true) && head.is_string() {
        body["forge_has"] = json!(true);
    } else if pushed.is_none() && !result.is_null() && !writer {
        // A probe that left nothing.
    } else if pushed.is_none()
        && writer
        && !result.is_null()
        && still
        && (head.is_string() || result.get("run").is_none())
    {
        unmoved(turn, &mut body);
    } else {
        // Refused, or the command gave no result, or its model ran and
        // nothing says what it left: the tree is unknown.
        body["forge_has"] = json!(false);
        body["owed_host"] = body["host"].clone();
    }
    Ok(body)
}

/// A writing end that moved nothing: its link stays at its start head. That
/// the head did not change is no proof that the forge has it: without one
/// the end owes that head (cmd.bridge.prepared.v1).
pub(super) fn unmoved(turn: &Value, body: &mut Value) {
    if body["start_head"].is_string() {
        body["end_head"] = body["start_head"].clone();
    }
    body["forge_has"] = json!(turn["proved"] == true && body["end_head"].is_string());
    if body["forge_has"] == false {
        body["owed_host"] = body["host"].clone();
    }
}

/// The head committed for a debt, once it is fixed.
pub(super) fn pinned(owing: &Value) -> Option<&Value> {
    [&owing["owed"]["committed"], &owing["body"]["end_head"]]
        .into_iter()
        .find(|h| h.is_string())
}

/// Whether `paid`, a round end's own word, can be of this debt: a writer's
/// first fixed head is its only one, and a push proves that head alone, or,
/// where nothing was committed, the head that the debt started at.
pub(super) fn fits(owing: &Value, paid: &Value) -> bool {
    if owing["body"]["can_write"] != true {
        return true;
    }
    let pushed = paid["pushed"] == true;
    let (pin, committed) = (pinned(owing), &paid["committed"]);
    let other = |head: &Value| head.is_string() && pin.is_some_and(|pin| pin != head);
    if other(committed) || (pushed && other(&paid["head"])) {
        return false;
    }
    let named = pin.or(Some(committed).filter(|head| head.is_string()));
    let at = named.unwrap_or(&owing["body"]["start_head"]);
    !pushed || (at.is_string() && *at == paid["head"])
}

/// The done statement of a debt, with the head that was committed for it.
fn done(owing: &Value, head: &Value) -> Result<Value> {
    let (from, was) = (owing["id"].clone(), &owing["body"]);
    let body = json!({"phase":"round-end-done","id":was["id"],"host":was["host"],
        "seat":was["seat"],"task":was["task"],"binding":was["binding"],
        "family":was["family"],"end_head":head,"forge_has":true,"from_turn":from});
    let id = format!("done-{}", digest(&[from.as_str().context("no end id")?]));
    let mut done = json!({"id":id,"body":body,"published":false});
    if let Some(about) = owing.get("about") {
        done["about"] = about.clone();
    }
    Ok(done)
}

/// What the owed round end of `paid` did to the debts of `host`. The first
/// head that roles names committed for a debt is its checkpoint: a later
/// refusal never moves it, and work past it is its successor's (review 12329
/// item 9). A push of another head is no proof of it. Where nothing was
/// committed, the debt is of the head it started at. A result that names
/// another head than the fixed one is of other work, and changes nothing. A
/// debt decided after the named one is not paid, whatever its head: what its
/// turn left was not in the tree that this round end pushed.
pub(super) fn pay(turns: &mut [Value], life: u64, host: &Value, paid: &Value) -> Result<()> {
    let Some(last) = turns
        .iter()
        .position(|t| t["id"] == paid["turn"] && t["owed"].is_object())
    else {
        return Ok(());
    };
    // The ends stand in the order in which they were decided.
    let turns = &mut turns[..=last];
    let named = &mut turns[last];
    if named["owed"].get("done").is_some() {
        return Ok(());
    }
    let writer = named["body"]["can_write"] == true;
    let pin = pinned(named).cloned();
    let other = |head: &Value| head.is_string() && pin.as_ref().is_some_and(|pin| pin != head);
    if writer && (other(&paid["committed"]) || (paid["pushed"] == true && other(&paid["head"]))) {
        tracing::warn!(
            "a round end names another head than the debt of {}",
            named["id"]
        );
        return Ok(());
    }
    if !named["owed"]["committed"].is_string()
        && let Some(head) = pin.or_else(|| paid.get("committed").cloned())
        && head.is_string()
    {
        named["owed"]["committed"] = head;
    }
    if paid["pushed"] != true {
        if let Some(why) = paid.get("refusal") {
            named["owed"]["refusal"] = why.clone();
        }
        return Ok(());
    }
    if writer {
        if !fits(named, paid) {
            return Ok(());
        }
        named["owed"]["committed"] = paid["head"].clone();
    }
    // The push was of the host's tree, which stands on every debt before of
    // this life of the task.
    let mut held = Vec::new();
    for turn in turns.iter_mut() {
        if turn["owed"]["host"] != *host
            || turn["owed"].get("done").is_some()
            || !bindings::of_life(turn, life)
        {
            continue;
        }
        if turn["body"]["can_write"] != true {
            // A debt that was not stated is not stated done.
            turn.as_object_mut().unwrap().remove("owed");
        } else if let Some(head) = pinned(turn) {
            held.push(head.clone());
        }
    }
    cover(turns, held)
}

/// The forge has these heads, and so what they stand on: a debt at one of
/// them is done, whatever host owes it, and then the forge has its start.
fn cover(turns: &mut [Value], mut held: Vec<Value>) -> Result<()> {
    while let Some(head) = held.pop() {
        for turn in turns.iter_mut() {
            if head.is_string()
                && turn["body"]["can_write"] == true
                && turn["owed"].is_object()
                && pinned(turn) == Some(&head)
                && turn["owed"].get("done").is_none()
            {
                turn["owed"]["done"] = done(turn, &head)?;
                held.push(turn["body"]["start_head"].clone());
            }
        }
    }
    Ok(())
}

/// The row of a decided end. It holds what is not stated yet: the start of a
/// turn that prepared nothing, or whose publication was cut short.
pub(super) fn row(turn: &Value, body: Value, model_ran: bool) -> Value {
    let mut end = json!({"id":turn["end_id"],"body":body,"model_ran":model_ran,"published":false});
    if let Some(about) = turn.get("about") {
        end["about"] = about.clone();
    }
    if accepted(turn) {
        end["prepared"] = json!(true);
    }
    if accepted(turn) || !list(turn, "notes").is_empty() {
        end["began"] = json!({"id":turn["id"],"binding":turn["binding"],
            "notes":turn["notes"],"start":turn["start"]});
        // The notice states the ask of the reply: the same on every repeat.
        for key in ["notice", "matched", "claim", "about"] {
            if let Some(kept) = turn.get(key) {
                end["began"][key] = kept.clone();
            }
        }
    }
    if let Some(host) = end["body"].get("owed_host") {
        end["owed"] = json!({"host":host});
        // An owing end states the head committed for it, where one was
        // (evt.bridge.turn.v2 `end_head`); the debt keeps it too.
        if let Some(head) = end["body"].get("end_head") {
            end["owed"]["committed"] = head.clone();
        }
        // The debt of a turn that states no writing is of its own probe
        // branch. It stays in this document: a stated one would have the
        // task wait for a push that no writer owes (review 12329 item 9).
        if end["body"]["can_write"] != true {
            let stated = end["body"].as_object_mut().unwrap();
            stated.remove("forge_has");
            stated.remove("owed_host");
        }
    }
    end
}

/// Add a decided end. A writer's that the forge has covers the debts below.
pub(super) fn add(turns: &mut Vec<Value>, end: Value) -> Result<()> {
    let body = &end["body"];
    let held = if body["can_write"] == true && body["forge_has"] == true {
        vec![body["end_head"].clone(), body["start_head"].clone()]
    } else {
        Vec::new()
    };
    turns.push(end);
    cover(turns, held)
}

/// That a worker has nothing open after its turn, and what was refused
/// (evt.bridge.turn.v2 `idle`). `value` is the document that the end is
/// decided on. None: it has, or it is not known.
fn idle(value: &Value, turn: &Value, out: &TurnOut, waits: bool) -> Option<Value> {
    let open = waits
        || value["seat"]["kind"] != "worker"
        || out.outcome != "clean"
        || out.ending.is_some()
        || out.said.spoke
        // A turn that ran for no note: a round end alone, a probe of a
        // session, a close run again.
        || list(turn, "notes").is_empty()
        || turn.get("ends_task").is_some()
        || !list(value, "asks").is_empty();
    let refused = &out.said.refused;
    (!open).then(|| match refused.is_empty() {
        true => json!({}),
        false => json!({ "refused": refused }),
    })
}

/// Decide one turn's end into `turns`.
fn close(
    turns: &mut Vec<Value>,
    life: u64,
    turn: &Value,
    out: &TurnOut,
    idle: Option<Value>,
    now: Time,
) -> Result<()> {
    let mut body = end_body(turn, out, now)?;
    if let Some(idle) = idle {
        body["idle"] = idle;
    }
    let mut end = row(turn, body, out.model_ran);
    if end.get("owed").is_some()
        && let Some(why) = out.result["round_end"].get("refusal")
    {
        end["owed"]["refusal"] = why.clone();
    }
    if let Some(paid) = out
        .result
        .get("owed_end")
        .filter(|o| o["turn"] == turn["owed"])
    {
        pay(turns, life, &end["body"]["host"], paid)?;
    }
    add(turns, end)
}

/// The one write that ends a turn, as a function of the document. A turn
/// that a restart cut short fails after its run alone: `out` is that run's.
pub(super) fn ended(
    value: &Value,
    out: &TurnOut,
    handoff: Option<Revision>,
    waits: bool,
    now: Time,
) -> Result<Value> {
    ended_with_ready(value, out, handoff, waits, now, false)
}

fn ended_with_ready(
    value: &Value,
    out: &TurnOut,
    handoff: Option<Revision>,
    waits: bool,
    now: Time,
    recovered: bool,
) -> Result<Value> {
    let mut next = value.clone();
    let fields = next.as_object_mut().context("invalid seat")?;
    let mut turn = fields.remove("turn").context("no turn")?;
    if !fields.contains_key("turns") {
        fields.insert("turns".into(), json!([]));
    }
    let first = turn.as_object_mut().unwrap().remove("first");
    let life = bindings::life(value);
    let turns = next["turns"].as_array_mut().context("invalid turns")?;
    let ran = match &first {
        Some(alone) => {
            close(turns, life, &turn, &TurnOut::failed("restart"), None, now)?;
            alone
        }
        None => &turn,
    };
    close(turns, life, ran, out, idle(value, ran, out, waits), now)?;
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
            // A turn that ran no model gave its session nothing: the next one says it again.
            // A new session that was given none knows nothing of the one before.
            match (turn.get("ways"), bound.as_object_mut()) {
                (Some(ways), Some(bound)) => {
                    bound.insert("ways".into(), ways.clone());
                }
                (None, Some(bound)) => {
                    bound.remove("ways");
                }
                _ => {}
            }
        }
        if let Some(layers) = result.get("layers") {
            bound["layers"] = layers.clone();
        }
        if result["run"]["result_ok"] == true && bound["proven"] != true {
            bound["proven"] = json!(true);
            bound["proven_by"] = end_id.clone();
        }
    }
    ways::decide_ready(&mut next, &turn, out, recovered)?;
    if let Some(seq) = turn.get("ends_task") {
        // A close that was busy, or cut short, comes again: the task is not
        // over until a close has run (roles, close). One whose preparation was
        // never accepted, or whose result shows no action, failed on the way
        // to it. Roles gives `place_removed` for one that did not act too.
        let acted = result["outcome"] == "clean"
            || result.get("place_removed").is_some()
            || result.get("run").is_some();
        // The bridge's own word is not enough: its acceptance can be lost on
        // the way, and roles then stops as if it was denied. So does an end
        // by the controller that came meanwhile, with nothing to send.
        let ended = out.ending.as_ref().map(|e| &e["kind"]);
        let denied = result["outcome"] == "prep-failed"
            || (ended.is_some_and(|kind| kind == "controller-ended")
                && result["place_removed"] == false
                && list(result, "messages").is_empty());
        let again = result["outcome"] == "busy"
            || denied
            || result["unsent"] == true
            || result["unconfirmed"] == true
            || !accepted(&turn)
            || !acted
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
    if ways::over(&next) {
        ways::refuse_ready(&mut next, ways::OVER);
    }
    Ok(next)
}

/// A close that waits (`closing`) runs again once `after` has passed.
pub(super) fn close_due(closing: &Value, now: Time, after: chrono::Duration) -> bool {
    kit::clock::parse_stamp(closing["at"].as_str().unwrap_or_default())
        .is_none_or(|at| now - at >= after)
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

/// The parts of a decided end that are not stated yet: the end, and its round end done.
fn unstated(end: &Value) -> impl Iterator<Item = &Value> {
    let parts = [Some(end), end["owed"].get("done")].into_iter().flatten();
    parts.filter(|part| part["published"] != true)
}

/// Whether `body`, a start or an end, is of a turn of the seat of `value`.
fn own(value: &Value, body: &Value) -> bool {
    body["seat"] == value["seat"] && body["binding"].is_u64()
}

/// Whether the start that the row `end` still holds is of this seat and of that end's turn.
fn begun(value: &Value, end: &Value, began: &Value) -> bool {
    let (start, body) = (&began["start"], &end["body"]);
    own(value, start)
        && ["id", "binding", "started_at", "notes"]
            .iter()
            .all(|key| start[*key] == body[*key])
}

/// Whether what a worker's or a topic's document still has to state can be: what
/// [`publish_ends`] and [`recover`] would refuse. A turn that prepared nothing states
/// its start with its end, so its start is read too.
pub(super) fn readable(bus: &Bus, value: &Value) -> bool {
    let stated = |part: &Value| {
        own(value, &part["body"])
            && completion::stored_about(part).is_ok()
            && bus.check("evt.bridge.turn.v3", &part["body"]).is_ok()
    };
    let ends = |turn: &Value| {
        completion::dated(turn)
            && completion::stored_about(turn).is_ok()
            && match turn.get("start") {
                Some(start) => own(value, start) && completion::startable(bus, turn),
                None => {
                    let mut bindings = list(value, "bindings").iter();
                    completion::noticed(bus, turn)
                        && turn["binding"].is_u64()
                        && bindings.any(|b| b["number"] == turn["binding"])
                }
            }
    };
    // The run alone of a round end that the turn owes ([`first`]) has a turn of its own,
    // with its start. Its end is written after this one's.
    let turn = value.get("turn");
    let alone = turn.and_then(|turn| turn.get("first")).is_none_or(|first| {
        let turn = &value["turn"];
        turn["round"] == true
            && turn.get("start").is_some()
            && first.get("start").is_some()
            && first["end_id"].as_str().is_some_and(kit::hub::is_id)
            && first["end_id"] != turn["end_id"]
            && ends(first)
    });
    alone
        && turn.is_none_or(ends)
        && list(value, "turns").iter().all(|end| {
            let began = end.get("began").filter(|_| end["published"] != true);
            began.is_none_or(|began| begun(value, end, began) && completion::startable(bus, began))
                && unstated(end).all(stated)
        })
}

/// Publish each end and each round end done under its own id, then mark it.
/// The start that a row still holds goes before its end.
/// Any bridge may do so: the id and the body are the document's.
pub(super) async fn publish_ends(bus: &Bus, doc: &mut Record) -> Result<()> {
    let mut stated = Vec::new();
    for turn in list(&doc.value, "turns") {
        if turn["published"] != true
            && let Some(began) = turn.get("began")
        {
            ensure!(begun(&doc.value, turn, began), "foreign start");
            completion::publish_start(bus, began).await?;
        }
        for part in unstated(turn) {
            ensure!(own(&doc.value, &part["body"]), "foreign turn");
            let id = part["id"].as_str().context("no end id")?;
            let about = completion::stored_about(part)?;
            bus.publish_about("evt.bridge.turn", 3, id, &part["body"], about.as_ref())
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
                turn.as_object_mut().unwrap().remove("began");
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

    const T1: &str = "20261218T000000Z-one-impl-1";
    const H1: &str = "1111111111111111111111111111111111111111";
    const H2: &str = "2222222222222222222222222222222222222222";
    const H3: &str = "3333333333333333333333333333333333333333";
    const H4: &str = "4444444444444444444444444444444444444444";

    fn now() -> Time {
        kit::clock::parse_stamp("20261218T000000Z").unwrap()
    }

    #[test]
    fn a_build_of_many_files_is_short_in_the_history() {
        let files = |prefix: &str, n: usize| -> Vec<String> {
            (0..n).map(|i| format!("{prefix}/file-{i}")).collect()
        };
        let build_note = |steps: Value| -> Value {
            let env = json!({"id":"note-1","kind":"note.build","v":2,"time":"20261218T000000Z",
                "sender":"builder.one","to":"designer"});
            let bytes = serde_json::to_vec(&json!({"env":env,"body":{"steps":steps}})).unwrap();
            Message::decode(&bytes, kit::Place::new("notes", 1))
                .unwrap()
                .to_json()
        };

        // Uncut lists: > 10 truncated, <= 10 unchanged.
        let mut note = build_note(json!([
            {"name":"fmt"},
            {"name":"pack","artifacts":files("pack", 6746)},
            {"name":"ten","artifacts":files("ten", 10)},
            {"name":"two","artifacts":["a", "b"]}
        ]));
        few_artifacts(&mut note);
        let shown = list(&note["body"]["steps"][1], "artifacts");
        assert_eq!(shown.len(), 11);
        assert_eq!(shown[9], "pack/file-9");
        assert_eq!(shown[10], "and 6736 more");
        assert_eq!(
            list(&note["body"]["steps"][2], "artifacts"),
            files("ten", 10)
                .into_iter()
                .map(|s| json!(s))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            list(&note["body"]["steps"][3], "artifacts"),
            vec![json!("a"), json!("b")]
        );

        // Builder-cut lists: > 10 and <= 10 (including 0 and 10) with artifacts_total,
        // and defensive fallback to files.len() when artifacts_total <= files.len().
        let mut note = build_note(json!([
            {"name":"cut-many","artifacts":files("many", 25),"artifacts_total":6746},
            {"name":"cut-few","artifacts":files("few", 5),"artifacts_total":42},
            {"name":"cut-ten","artifacts":files("ten", 10),"artifacts_total":15},
            {"name":"cut-none","artifacts":[],"artifacts_total":3},
            {"name":"stale-many","artifacts":files("stale", 12),"artifacts_total":5},
            {"name":"stale-few","artifacts":["a", "b", "c"],"artifacts_total":2}
        ]));
        few_artifacts(&mut note);
        let steps = &note["body"]["steps"];
        let cut_many = list(&steps[0], "artifacts");
        assert_eq!(cut_many.len(), 11);
        assert_eq!(cut_many[9], "many/file-9");
        assert_eq!(cut_many[10], "and 6736 more");

        let cut_few = list(&steps[1], "artifacts");
        assert_eq!(cut_few.len(), 6);
        assert_eq!(cut_few[4], "few/file-4");
        assert_eq!(cut_few[5], "and 37 more");

        let cut_ten = list(&steps[2], "artifacts");
        assert_eq!(cut_ten.len(), 11);
        assert_eq!(cut_ten[9], "ten/file-9");
        assert_eq!(cut_ten[10], "and 5 more");

        assert_eq!(list(&steps[3], "artifacts"), vec![json!("and 3 more")]);

        let stale_many = list(&steps[4], "artifacts");
        assert_eq!(stale_many.len(), 11);
        assert_eq!(stale_many[9], "stale/file-9");
        assert_eq!(stale_many[10], "and 2 more");

        assert_eq!(
            list(&steps[5], "artifacts"),
            vec![json!("a"), json!("b"), json!("c")]
        );
    }

    #[test]
    fn first_attempt_artifacts_are_short_in_the_history() {
        let files = |prefix: &str, n: usize| -> Vec<String> {
            (0..n).map(|i| format!("{prefix}/file-{i}")).collect()
        };
        let env = json!({"id":"note-1","kind":"note.build","v":1,"time":"20261218T000000Z",
            "sender":"builder.one","to":"designer"});
        let steps = json!([
            {
                "name":"retry-both",
                "artifacts":files("pack", 2),
                "artifacts_total":3,
                "first_attempt":{
                    "artifacts":files("pack@first", 1),
                    "artifacts_total":2
                }
            },
            {
                "name":"retry-only-first-cut-many",
                "first_attempt":{
                    "artifacts":files("f1", 20),
                    "artifacts_total":100
                }
            },
            {
                "name":"retry-only-first-uncut",
                "first_attempt":{
                    "artifacts":files("f2", 14)
                }
            },
            {
                "name":"retry-short",
                "first_attempt":{
                    "artifacts":["f3/a", "f3/b"]
                }
            }
        ]);
        let bytes = serde_json::to_vec(&json!({"env":env,"body":{"steps":steps}})).unwrap();
        let mut note = Message::decode(&bytes, kit::Place::new("notes", 1))
            .unwrap()
            .to_json();
        few_artifacts(&mut note);
        let steps = &note["body"]["steps"];

        assert_eq!(
            list(&steps[0], "artifacts"),
            vec![
                json!("pack/file-0"),
                json!("pack/file-1"),
                json!("and 1 more")
            ]
        );
        assert_eq!(
            list(&steps[0]["first_attempt"], "artifacts"),
            vec![json!("pack@first/file-0"), json!("and 1 more")]
        );

        let f1 = list(&steps[1]["first_attempt"], "artifacts");
        assert_eq!(f1.len(), 11);
        assert_eq!(f1[9], "f1/file-9");
        assert_eq!(f1[10], "and 90 more");

        let f2 = list(&steps[2]["first_attempt"], "artifacts");
        assert_eq!(f2.len(), 11);
        assert_eq!(f2[9], "f2/file-9");
        assert_eq!(f2[10], "and 4 more");

        assert_eq!(
            list(&steps[3]["first_attempt"], "artifacts"),
            vec![json!("f3/a"), json!("f3/b")]
        );
    }

    /// The coordinator's request, to a topic by its parts or to its seat by name, is a
    /// contract read that claims the tree. Whatever else reaches a topic is none.
    #[test]
    fn only_the_coordinators_request_to_the_designers_topic_is_a_contract_read() {
        let step = "read-41-7-demo-12";
        let topic = seat::parts("topic.designer.demo.12").unwrap();
        let env = json!({"id":format!("note-{step}"),"kind":"note.assign","v":1,
            "time":"20261218T000000Z","sender":"coordinator","to_parts":topic,
            "about":{"repo":"demo","issue":12,"pr":40,"head":H1,"step":step}});
        let note = |env: &Value| {
            let bytes = serde_json::to_vec(&json!({"env":env,"body":{"text":"Read."}})).unwrap();
            Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap()
        };
        let mut about = env["about"].clone();
        about["ask"] = env["id"].clone();
        let mut named = env.clone();
        named.as_object_mut().unwrap().remove("to_parts");
        named["to"] = json!("designer");
        for env in [&env, &named] {
            let msg = note(env);
            assert_eq!(
                json!(contract_read(&msg, "designer", &topic).unwrap()),
                about
            );
            assert!(claims(&msg, "designer", &topic));
        }
        let msg = note(&env);
        let others = ["topic.other.demo.12", "topic.designer.demo.13", "designer"];
        for other in others.map(|name| seat::parts(name).unwrap()) {
            assert!(contract_read(&msg, "designer", &other).is_none());
        }
        assert!(!claims(&msg, "architect", &topic));
        let elsewhere = json!({"kind":"topic","name":"other","repo":"demo","issue":12});
        for (path, value) in [
            ("/id", json!("note-read-40-7-demo-12")),
            ("/kind", json!("note.said")),
            ("/v", json!(2)),
            ("/sender", json!("bridge.one")),
            ("/to_parts", elsewhere),
            ("/about/repo", json!("other")),
            ("/about/issue", json!(13)),
        ] {
            let mut other = env.clone();
            *other.pointer_mut(path).unwrap() = value;
            assert!(!claims(&note(&other), "designer", &topic), "{path}");
        }
        for key in ["step", "pr", "head"] {
            let mut other = env.clone();
            other["about"].as_object_mut().unwrap().remove(key);
            assert!(!claims(&note(&other), "designer", &topic), "{key}");
        }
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
        assert!(cfg.binding.get("effort").is_none());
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
    fn only_a_session_that_goes_on_has_the_versions_of_its_layers() {
        let versions = json!({"core":H1,"project":H2,"role":H3});
        let mut value = bound(json!({"number":1,"host":"one","account":"login",
            "model":"model-a","level":"task-only","proven":true}));
        assert_eq!(layers(&value), None);
        // Versions with no session are of no session that goes on.
        value["bindings"][0]["layers"] = versions.clone();
        assert_eq!(layers(&value), None);
        value["bindings"][0]["session"] = json!("model-a-[impl-demo#12]");
        assert_eq!(layers(&value), Some(&versions));

        let next = json!({"number":2,"host":"one","account":"other","model":"model-a"});
        // At `task-only` it has neither, whatever the binding before it had.
        let mut fresh = value.clone();
        bindings::append(&mut fresh, next).unwrap();
        assert_eq!(fresh["bindings"][1]["level"], "task-only");
        assert_eq!(layers(&fresh), None);

        // A session of a binding from before the versions were kept.
        value["bindings"][0]
            .as_object_mut()
            .unwrap()
            .remove("layers");
        assert_eq!(layers(&value), None);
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
        json!({"id":"t2","end_id":"t2-end","binding":1,"round":true,"prepared":{},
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
            last_message: None,
            result,
            said: Default::default(),
            unstarted: None,
        }
    }

    /// The conditions of evt.bridge.turn.v2 `idle`, one broken at a time.
    #[test]
    fn a_worker_is_idle_only_where_nothing_of_it_is_open() {
        let value = json!({"seat":{"kind":"worker"},"asks":[]});
        let mut turn = turn();
        turn["notes"] = json!(["n"]);
        let clean = || {
            let mut out = out(json!({}));
            out.outcome = "clean".into();
            out
        };
        assert_eq!(idle(&value, &turn, &clean(), false), Some(json!({})));
        let refusal = json!({"id":"r","kind":"req.builder.run","reason":"no"});
        let mut refused = clean();
        refused.said.refused = vec![refusal.clone()];
        let stated = Some(json!({ "refused": [refusal] }));
        assert_eq!(idle(&value, &turn, &refused, false), stated);

        assert_eq!(idle(&value, &turn, &refused, true), None);
        let mut spoke = clean();
        spoke.said.spoke = true;
        for out in [spoke, out(json!({})), TurnOut::failed("crashed")] {
            assert_eq!(idle(&value, &turn, &out, false), None);
        }
        let asks = json!({"seat":{"kind":"worker"},"asks":[{"id":"q","kind":"question"}]});
        for other in [asks, json!({"seat":{"kind":"topic"}})] {
            assert_eq!(idle(&other, &turn, &clean(), false), None);
        }
        // With no note its model ran all the same, as a probe's does.
        assert!(clean().model_ran);
        for (key, value_of) in [("notes", json!([])), ("ends_task", json!(7))] {
            let mut other = turn.clone();
            other[key] = value_of;
            assert_eq!(idle(&value, &other, &clean(), false), None, "{key}");
        }
    }

    #[test]
    fn a_turn_that_prepared_nothing_ends_without_work_or_debt() {
        let mut turn = turn();
        turn.as_object_mut().unwrap().remove("prepared");
        turn["start"]["can_write"] = json!(false);
        for result in [
            Value::Null,
            json!({"owed_end":{"turn":"t1","head":H2,"pushed":true}}),
            json!({"round_end":{"head":H2,"commits":["c"],"pushed":false},"run":{}}),
        ] {
            let body = end_body(&turn, &out(result), now()).unwrap();
            assert_eq!(body["can_write"], false);
            for key in ["end_head", "forge_has", "owed_host"] {
                assert!(body.get(key).is_none(), "{body}");
            }
        }
    }

    /// The writing end is at the start's head whatever the result says, and
    /// an unchanged head is no proof that the forge has it.
    #[test]
    fn a_writers_end_keeps_its_start_and_claims_only_what_is_shown() {
        let ends = |result: Value, proved: bool| {
            let mut turn = turn();
            turn["proved"] = json!(proved);
            let body = end_body(&turn, &out(result), now()).unwrap();
            assert_eq!(body["start_head"], H1);
            assert_eq!(body["can_write"], true);
            assert_eq!(body["forge_has"] == false, body["owed_host"] == "one");
            (body["end_head"].clone(), body["forge_has"].clone())
        };
        let end = |pushed: bool| {
            json!({"round_end":{"head":H3,"commits":["c"],"pushed":pushed},"run":{},
                "record":{"start_head":H2,"can_write":false}})
        };
        assert_eq!(ends(end(true), false), (json!(H3), json!(true)));
        assert_eq!(ends(end(false), true), (json!(H3), json!(false)));
        // No model ran after the preparation: a link of no length.
        assert_eq!(ends(json!({}), true), (json!(H1), json!(true)));
        assert_eq!(ends(json!({}), false), (json!(H1), json!(false)));
        // Its record names the head it left, or says that the forge has it.
        let still = json!({"record":{"end_head":H1},"run":{}});
        assert_eq!(ends(still.clone(), true), (json!(H1), json!(true)));
        assert_eq!(ends(still, false), (json!(H1), json!(false)));
        let held = json!({"record":{"forge_has":true},"run":{}});
        assert_eq!(ends(held, false), (json!(H1), json!(true)));
        // Nothing says what the model, or the command, left.
        assert_eq!(ends(json!({"run":{}}), true), (Value::Null, json!(false)));
        assert_eq!(ends(Value::Null, true), (Value::Null, json!(false)));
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
    fn a_push_pays_the_debts_of_its_host_at_their_own_heads() {
        let one = json!("one");
        let mut turns = vec![debt("a", Some(H1)), debt("b", None), debt("c", Some(H2))];
        // The first real commit is fixed, though its push is refused.
        let refused = json!({"turn":"b","pushed":false,"commits":["x"],"head":H3,
            "committed":H3,"refusal":"protected"});
        pay(&mut turns, 0, &one, &refused).unwrap();
        assert_eq!(turns[1]["owed"]["committed"], H3);
        assert_eq!(turns[1]["owed"]["refusal"], "protected");
        assert!(turns.iter().all(|t| t["owed"].get("done").is_none()));
        // A result that names another commit is not of this debt, and one
        // that names none is: its head is only where the tree stands.
        let fixed = turns.clone();
        for other in [
            json!({"turn":"b","pushed":false,"commits":["y"],"head":H1,
                "committed":H1,"refusal":"again"}),
            json!({"turn":"b","pushed":true,"head":H4,"committed":H4}),
            json!({"turn":"b","pushed":true,"head":H4}),
        ] {
            pay(&mut turns, 0, &one, &other).unwrap();
            assert_eq!(turns, fixed);
        }
        let again = json!({"turn":"b","pushed":false,"commits":[],"head":H1,"refusal":"again"});
        pay(&mut turns, 0, &one, &again).unwrap();
        assert_eq!(turns[1]["owed"]["committed"], H3);
        assert_eq!(turns[1]["owed"]["refusal"], "again");

        let pushed = json!({"turn":"b","pushed":true,"head":H3,"commits":[]});
        pay(&mut turns, 0, &one, &pushed).unwrap();
        let heads = |turns: &[Value]| -> Vec<Value> {
            let head = |t: &Value| t["owed"]["done"]["body"]["end_head"].clone();
            turns.iter().map(head).collect()
        };
        // The debt decided after the named one waits for its own push.
        assert_eq!(heads(&turns), [json!(H1), json!(H3), Value::Null]);
        let last = json!({"turn":"c","pushed":true,"head":H2,"commits":[]});
        pay(&mut turns, 0, &one, &last).unwrap();
        assert_eq!(heads(&turns), [json!(H1), json!(H3), json!(H2)]);
    }

    /// A later debt can be at the named head itself, with paths that the
    /// forge refused left in its tree, on this host or another.
    #[test]
    fn a_push_pays_no_later_debt_though_its_head_is_the_same() {
        let mut turns = vec![
            debt("a", Some(H1)),
            debt("b", Some(H1)),
            debt("other-host", Some(H1)),
            debt("probe", None),
        ];
        turns[2]["owed"]["host"] = json!("two");
        turns[3]["body"]["can_write"] = json!(false);
        let later = turns[1..].to_vec();
        let pushed = json!({"turn":"a","pushed":true,"head":H1,"committed":H1});
        pay(&mut turns, 0, &json!("one"), &pushed).unwrap();
        assert_eq!(turns[0]["owed"]["done"]["body"]["end_head"], H1);
        assert_eq!(turns[1..], later);
    }

    /// The stated end is immutable. Where only it names the committed head,
    /// a solo run at another head changes nothing (review 12494 item 11).
    #[test]
    fn a_debt_whose_end_states_its_head_is_paid_at_that_head_alone() {
        let one = json!("one");
        let mut turns = vec![debt("a", None), debt("b", None)];
        turns[0]["body"]["end_head"] = json!(H1);
        turns[1]["body"]["end_head"] = json!(H2);
        let before = turns.clone();
        for wrong in [
            json!({"turn":"a","pushed":true,"head":H2,"committed":H2}),
            json!({"turn":"a","pushed":true,"head":H2}),
            json!({"turn":"a","pushed":true,"head":H1,"committed":H2}),
            json!({"turn":"a","pushed":false,"head":H2,"committed":H2,"refusal":"no"}),
        ] {
            pay(&mut turns, 0, &one, &wrong).unwrap();
            assert_eq!(turns, before, "{wrong}");
        }
        // A push of the first leaves the second owed.
        let first = json!({"turn":"a","pushed":true,"head":H1,"committed":H1});
        pay(&mut turns, 0, &one, &first).unwrap();
        assert_eq!(turns[0]["owed"]["done"]["body"]["end_head"], H1);
        assert_eq!(turns[1], before[1]);
        // A push of the second pays the first too, each at its own head.
        let mut turns = before;
        let second = json!({"turn":"b","pushed":true,"head":H2,"committed":H2});
        pay(&mut turns, 0, &one, &second).unwrap();
        for (turn, head) in turns.iter().zip([H1, H2]) {
            assert_eq!(turn["owed"]["done"]["body"]["end_head"], head);
        }
    }

    #[test]
    fn a_head_without_a_commit_pays_only_a_turn_that_moved_nothing() {
        let one = json!("one");
        let mut turns = vec![debt("a", None)];
        turns[0]["body"]["start_head"] = json!(H1);
        let fallback = |head: &str| json!({"turn":"a","pushed":true,"head":head,"commits":[]});
        pay(&mut turns, 0, &one, &fallback(H2)).unwrap();
        assert_eq!(turns[0]["owed"], json!({"host":"one"}));
        pay(&mut turns, 0, &one, &fallback(H1)).unwrap();
        assert_eq!(turns[0]["owed"]["done"]["body"]["end_head"], H1);
        assert_eq!(turns[0]["owed"]["done"]["body"]["from_turn"], "a");
        // Named committed, it is a checkpoint though the list is empty.
        let mut turns = vec![debt("a", None)];
        let named = json!({"turn":"a","pushed":true,"head":H2,"commits":[],"committed":H2});
        pay(&mut turns, 0, &one, &named).unwrap();
        assert_eq!(turns[0]["owed"]["done"]["body"]["end_head"], H2);
    }

    /// One push covers each link below it, on whatever host it is owed.
    #[test]
    fn a_covered_debt_is_done_at_its_own_head() {
        let link = |id: &str, start: &str, head: &str| {
            let mut turn = debt(id, Some(head));
            turn["body"]["start_head"] = json!(start);
            turn
        };
        let mut turns = vec![link("a", H1, H2), link("b", H2, H3), link("x", H1, H4)];
        turns[0]["owed"]["host"] = json!("two");
        let mut end = json!({"id":"c","body":{"can_write":true,"start_head":H3,"end_head":H4,
            "forge_has":false}});
        add(&mut turns, end.clone()).unwrap();
        assert!(turns.iter().all(|t| t["owed"].get("done").is_none()));
        end["body"]["end_head"] = json!("5555555555555555555555555555555555555555");
        end["body"]["forge_has"] = json!(true);
        add(&mut turns, end).unwrap();
        assert_eq!(turns[1]["owed"]["done"]["body"]["end_head"], H3);
        assert_eq!(turns[0]["owed"]["done"]["body"]["end_head"], H2);
        // Not one that the push does not stand on.
        assert!(turns[2]["owed"].get("done").is_none());
    }

    /// The end says nothing of a debt, and its payment leaves none to state
    /// (review 12329 item 9).
    #[test]
    fn a_probes_debt_is_private_from_its_end_to_its_payment() {
        let mut probe = turn();
        probe["start"]["can_write"] = json!(false);
        let mut turns = Vec::new();
        close(
            &mut turns,
            0,
            &probe,
            &TurnOut::failed("restart"),
            None,
            now(),
        )
        .unwrap();
        assert_eq!(turns[0]["owed"], json!({"host":"one"}));
        let body = &turns[0]["body"];
        assert!(body.get("forge_has").is_none() && body.get("owed_host").is_none());
        let refused = json!({"turn":"t2-end","pushed":false,"commits":[],"refusal":"hook"});
        pay(&mut turns, 0, &json!("one"), &refused).unwrap();
        assert_eq!(turns[0]["owed"]["refusal"], "hook");
        let pushed = json!({"turn":"t2-end","pushed":true,"head":H4});
        pay(&mut turns, 0, &json!("one"), &pushed).unwrap();
        assert!(turns[0].get("owed").is_none());
        // A writer's is stated, and stated done.
        let mut turns = Vec::new();
        close(
            &mut turns,
            0,
            &turn(),
            &TurnOut::failed("restart"),
            None,
            now(),
        )
        .unwrap();
        assert_eq!(turns[0]["body"]["forge_has"], false);
        assert_eq!(turns[0]["body"]["owed_host"], "one");
        let pushed = json!({"turn":"t2-end","pushed":true,"head":H4,"committed":H4});
        pay(&mut turns, 0, &json!("one"), &pushed).unwrap();
        assert_eq!(turns[0]["owed"]["done"]["published"], false);
    }

    /// What `--over` left on this host in a life that is over was never on
    /// the tree that the next life pushes (hgl-ai#3785).
    #[test]
    fn a_push_pays_no_debt_of_the_life_before() {
        let owes = |id: &str, binding: u64, start: &str, head: &str| {
            json!({"id":id,"owed":{"host":"one","committed":head},
                "body":{"id":format!("{id}-turn"),"binding":binding,"host":"one",
                    "can_write":true,"start_head":start,"end_head":head,"forge_has":false,
                    "phase":"failed","started_at":"20261218T000000Z","notes":[]}})
        };
        let turns = || vec![owes("old", 1, H1, H2), owes("new", 3, H3, H4)];
        let pushed = json!({"turn":"new","pushed":true,"head":H4,"committed":H4});
        for (life, paid) in [(0, true), (3, false)] {
            let mut turns = turns();
            pay(&mut turns, life, &json!("one"), &pushed).unwrap();
            assert!(turns[1]["owed"]["done"].is_object());
            assert_eq!(turns[0]["owed"].get("done").is_some(), paid);
        }
    }

    /// The bridge's bus, and the state unit that writes threads.
    fn bus() -> (Bus, Arc<dyn Hub>) {
        Bus::test_with_state()
    }

    #[tokio::test(start_paused = true)]
    async fn a_reassignment_uses_the_last_confirmed_writer_of_this_life() {
        let (bus, state) = bus();
        let host = bus.host().unwrap();
        let name = "worker.impl.demo.12";
        let cfg = SeatConfig {
            name: name.into(),
            role: "implementor".into(),
            binding: json!({"number":2,"host":host,"model":"model-a"}),
            text: String::new(),
        };
        state
            .doc_create(
                "doc.state.thread.demo.12",
                json!({"repo":"demo","issue":12}),
            )
            .await
            .unwrap();
        let msg = note("note.assign", "coordinator", Some(12));
        let body = json!({"host":"previous","binding":1,"can_write":true,
            "forge_has":true,"end_head":H1});
        let mut value = json!({"bindings":[{"number":1,"host":"previous"},cfg.binding],
            "turns":[{"body":body},{"body":{"can_write":false,"host":host,"end_head":H3}}]});
        for expected in [None, Some(H1), Some(H2)] {
            value["turns"][0]["body"]["forge_has"] = json!(expected == Some(H1));
            if expected == Some(H2) {
                value["turns"][0]["owed"]["done"]["body"] = json!({"forge_has":true,"end_head":H2});
            }
            let order = Order {
                cfg: &cfg,
                value: &value,
                control: None,
                note: Some((&msg, 1)),
                owing: None,
                ready: None,
                mend: None,
                again: false,
                rules: 1,
                document: &Value::Null,
            };
            let job = order.job(&bus).await.unwrap().unwrap();
            assert_eq!(job.request["target"]["repo"], "demo");
            assert_eq!(job.request["target"]["resume_head"].as_str(), expected);
            assert!(job.request.get("create").is_none());
            let recovery = Order {
                owing: Some(&value["turns"][0]),
                ..order
            };
            let job = recovery.job(&bus).await.unwrap().unwrap();
            assert!(job.request["target"].get("resume_head").is_none());
        }
        assert_eq!(resume_head(&value, "previous"), None);
        value["bindings"][1]["again"] = json!(true);
        assert_eq!(resume_head(&value, host), None);
        value["bindings"][1]["again"] = json!(false);
        value["turns"][0]["owed"] = json!({"committed":H2});
        assert_eq!(resume_head(&value, host), None);
        assert_eq!(resume_head(&json!({"turns":[]}), host), None);
    }

    #[tokio::test(start_paused = true)]
    async fn worker_message_parts_resume_after_an_interrupted_write() {
        use tokio::io::AsyncWriteExt;

        for conflict in [false, true] {
            let (bus, _, hub) = Bus::test_hub();
            let name = "worker.impl.demo.12";
            let seat = json!(seat::parts(name).unwrap());
            let host = bus.host().unwrap();
            let at = "20261218T000000Z";
            let turn = json!({
                "id":T1,"end_id":"t1-end","binding":1,"started_at":at,"notes":[],
                "start":{"id":T1,"phase":"started","host":host,"seat":seat,
                    "binding":1,"started_at":at,"notes":[],"family":"gpt","can_write":false}
            });
            let value = json!({"seat":seat,"repo":"demo","issue":12,
                "bindings":[{"number":1,"host":host}],"turn":turn});
            bus.hub
                .doc_create(&seat::document(name), value)
                .await
                .unwrap();
            let doc = Arc::new(tokio::sync::Mutex::new(Record::unknown(name)));
            let prefix = "a".repeat(65_535);
            let text = format!("{prefix}é\nsecond line\n");
            let mut result = out(json!({
                "record":{"id":T1,"seat":seat,"summary_truncated":true}
            }));
            let mut spool = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
            spool.write_all(text.as_bytes()).await.unwrap();
            spool.flush().await.unwrap();
            result.last_message = Some(tokio::sync::Mutex::new(spool));
            result.outcome = "clean".into();
            result
                .diagnostics
                .insert("summary".into(), json!("preview"));

            let first = "doc.bridge.turn-message.t1-end.0";
            let second = "doc.bridge.turn-message.t1-end.1";
            let held = hub.gate(&format!("create:{second}"));
            // Drop the finish future after the first durable write.
            tokio::select! {
                () = held.reached() => {}
                done = finish(&bus, &doc, (T1, T1), &result, false) => {
                    panic!("finished before the second part: {done:?}");
                }
            }
            assert!(bus.hub.fetch("t1-end").await.unwrap().is_none());
            assert!(bus.hub.doc_get(second).await.unwrap().is_none());
            let before = bus.hub.doc_get(first).await.unwrap().unwrap();
            assert_eq!(
                before.value,
                json!({"end":"t1-end","turn":T1,"part":0,"text":prefix})
            );

            let tail = if conflict {
                "different"
            } else {
                "é\nsecond line\n"
            };
            let part = json!({"end":"t1-end","turn":T1,"part":1,"text":tail});
            if conflict {
                bus.hub.doc_create(second, part.clone()).await.unwrap();
            }
            assert!(finish(&bus, &doc, (T1, T1), &result, false).await.unwrap());
            let end = bus.hub.fetch("t1-end").await.unwrap().unwrap();
            assert_eq!(end.body["summary"], "preview");
            assert_eq!(end.body["summary_truncated"], true);
            if conflict {
                assert!(end.body.get("last_message_parts").is_none());
            } else {
                assert_eq!(end.body["last_message_parts"], 2);
            }
            let after = bus.hub.doc_get(first).await.unwrap().unwrap();
            assert_eq!(after.revision, before.revision);
            assert_eq!(after.value, before.value);
            assert_eq!(bus.hub.doc_get(second).await.unwrap().unwrap().value, part);
        }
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
            "repo":"demo","issue":12,"bindings":[{"number":1,"host":host}],
            "turn":{"id":T1,"started_at":"20261218T000000Z","notes":[],"end_id":"t1-end",
                "binding":1}});
        let made = bus.hub.doc_create(&key, value.clone()).await.unwrap();
        let mut doc = Record {
            name: key.clone(),
            revision: Some(made),
            lease: None,
            writing: None,
            value: value.clone(),
        };
        let record: Value = serde_json::from_str(include_str!(
            "../../../contracts/bridge/doc.bridge.handoff.v1.examples/ok/record.json"
        ))
        .unwrap();
        // A replacement's turn is in force by the time this writer retries.
        let mut moved = value;
        moved["turn"]["id"] = json!("20261218T000100Z-one-impl-2");
        bus.hub.doc_update(&key, moved, made).await.unwrap();
        assert!(
            write_handoff(&bus, &mut doc, T1, &record)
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
            lease: None,
            writing: None,
            value: Value::Null,
        };
        doc.save(&bus, staged(true)).await.unwrap();
        let closed = note("note.closed", "coordinator", Some(12));
        // A replay marked the send: the closing note waits for it.
        let settled = topics::settle_parent(&bus, &mut doc, &closed, false).await;
        assert_eq!(settled.unwrap(), topics::Settled::Later);
        assert_eq!(list(&doc.value, "asks").len(), 1);
        // Not marked, the ask and its draft go together.
        doc.save(&bus, staged(false)).await.unwrap();
        let settled = topics::settle_parent(&bus, &mut doc, &closed, false).await;
        assert_eq!(settled.unwrap(), topics::Settled::Done);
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
            lease: None,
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
            senders: Default::default(),
            link: None,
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
            lease: None,
            writing: None,
            value: Value::Null,
        }));
        let job = Job {
            delivered: false,
            ready: false,
            read: None,
            tree: None,
            undo: Default::default(),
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
            async move {
                let mut job = job;
                begin(
                    &bus,
                    &doc,
                    &mut job,
                    None,
                    rules.0,
                    None,
                    &Default::default(),
                )
                .await
            }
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

    #[tokio::test(start_paused = true)]
    async fn a_bound_turn_carries_admitted_note_about_across_start_end_and_replay() {
        let (bus, state) = bus();
        let host = bus.host().unwrap();
        let name = "worker.review.demo.12";
        let key = seat::document(name);
        let seat = seat::parts(name).unwrap();
        let thread_doc = json!({"repo":"demo","issue":12,"parts":1,
            "folded":{"place":1,"id":"issue-12"},"comments":[]});
        state
            .doc_create("doc.state.thread.demo.12", thread_doc)
            .await
            .unwrap();
        let binding = json!({"number":1,"host":host,"account":"login","model":"model-a",
            "family":"gpt","runtime":"codex","index":0});
        let value = json!({"seat":seat,"repo":"demo","issue":12,
            "bindings":[{"number":1,"host":host,"account":"login","model":"model-a",
                "level":"task-only","proven":true}]});
        let cfg = SeatConfig {
            name: name.into(),
            role: "reviewer".into(),
            binding,
            text: String::new(),
        };
        let (env, body) = Draft::new("note.review", json!({"text":"Review PR 40."}))
            .id("look-40")
            .about(kit::About {
                repo: Some("demo".into()),
                issue: Some(12),
                pr: Some(40),
                head: Some(H1.into()),
                ..Default::default()
            })
            .stamp("coordinator", bus.hub.clock().as_ref());
        let msg = Message {
            env,
            body,
            place: kit::Place::new("notes", 1),
        };
        let order = Order {
            cfg: &cfg,
            value: &value,
            control: None,
            note: Some((&msg, 1)),
            owing: None,
            ready: None,
            mend: None,
            again: false,
            rules: 1,
            document: &Value::Null,
        };
        let job = order.job(&bus).await.unwrap().unwrap();
        let expected = kit::About {
            repo: Some("demo".into()),
            issue: Some(12),
            pr: Some(40),
            ..Default::default()
        };
        assert_eq!(job.turn["about"], json!(expected));

        let mut clean = out(json!({"record":{"id":job.id,"seat":seat}}));
        clean.outcome = "clean".into();
        clean
            .diagnostics
            .insert("summary".into(), json!("Review complete."));
        let end_body = end_body(&job.turn, &clean, bus.hub.clock().now()).unwrap();
        let end = row(&job.turn, end_body, true);
        assert_eq!(end["about"], json!(expected));
        assert_eq!(end["began"]["about"], json!(expected));

        let mut stored = value.clone();
        stored["turn"] = job.turn.clone();
        let rev = bus.hub.doc_create(&key, stored.clone()).await.unwrap();
        let doc = Arc::new(tokio::sync::Mutex::new(Record {
            name: key,
            revision: Some(rev),
            value: stored,
            lease: None,
            writing: None,
        }));
        assert!(
            finish(&bus, &doc, (&job.id, &job.id), &clean, false)
                .await
                .unwrap()
        );
        let started = bus.hub.fetch(&job.id).await.unwrap().unwrap();
        assert_eq!(started.env.about.as_ref(), Some(&expected));
        let end_id = job.turn["end_id"].as_str().unwrap();
        let ended = bus.hub.fetch(end_id).await.unwrap().unwrap();
        assert_eq!(ended.env.about.as_ref(), Some(&expected));
        assert_eq!(ended.body["summary"], "Review complete.");
        assert!(ended.body.get("summary_truncated").is_none());
        assert!(ended.body.get("last_message_parts").is_none());

        // Idempotent replay accepts the same about and refuses a different PR.
        completion::publish_start(&bus, &job.turn).await.unwrap();
        let mut other = job.turn.clone();
        other["about"]["pr"] = json!(41);
        assert!(completion::publish_start(&bus, &other).await.is_err());

        // Malformed stored about fails readable() before publication.
        let mut bad = doc.lock().await.value.clone();
        bad["turns"][0]["published"] = json!(false);
        bad["turns"][0]["about"] = json!({"pr":0});
        assert!(!readable(&bus, &bad));
    }

    #[test]
    fn a_mend_turn_states_end_head_and_keeps_unproven_push_private() {
        let bus = Bus::test_bus();
        let seat = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        let at = "20261218T000000Z";
        let mend_turn = json!({
            "id":T1,"end_id":"mend-end","binding":1,"started_at":at,"notes":[],
            "mend":"refused-8865-7c1e","round":false,
            "prepared":{"turn_id":T1,"binding":1,"writes":false,"start_head":H1,"session":"none"},
            "start":{"id":T1,"phase":"started","host":"one","seat":seat,"role":"implementor",
                "task":{"repo":"demo","issue":12},"binding":1,"started_at":at,"notes":[],
                "family":null,"can_write":false,"start_head":H1,"mend":"refused-8865-7c1e",
                "target":{"kind":"tree","repo":"demo","issue":12}}
        });

        // Clean mend: end_head + forge_has: true, no private debt.
        let mut clean = TurnOut::failed("crashed");
        clean.outcome = "clean".into();
        clean.ending = None;
        clean.result = json!({
            "outcome":"clean","messages":[],
            "round_end":{"head":H1,"branch":"task","pushed":true,"commits":[]}
        });
        let mut turns = Vec::new();
        close(&mut turns, 0, &mend_turn, &clean, None, now()).unwrap();
        assert_eq!(turns[0]["body"]["phase"], "ended");
        assert_eq!(turns[0]["body"]["mend"], "refused-8865-7c1e");
        assert_eq!(turns[0]["body"]["end_head"], H1);
        assert_eq!(turns[0]["body"]["forge_has"], true);
        assert!(turns[0]["body"].get("owed_host").is_none());
        assert!(turns[0].get("owed").is_none());
        bus.check("evt.bridge.turn.v3", &turns[0]["body"]).unwrap();

        // Non-containing branch: failed + ready_refused + end_head + forge_has: true, no debt.
        let mut diverged = TurnOut::failed("crashed");
        diverged.ending = Some(json!({"kind":"crashed","why":"does not contain"}));
        diverged.diagnostics.insert(
            "ready_refused".into(),
            json!({"head":H1,"reason":"does not contain"}),
        );
        diverged.result = json!({
            "outcome":"failed","messages":[],
            "round_end":{"head":H1,"branch":"task","pushed":true,"commits":[]}
        });
        let mut turns = Vec::new();
        close(&mut turns, 0, &mend_turn, &diverged, None, now()).unwrap();
        assert_eq!(turns[0]["body"]["phase"], "failed");
        assert_eq!(turns[0]["body"]["mend"], "refused-8865-7c1e");
        assert_eq!(turns[0]["body"]["end_head"], H1);
        assert_eq!(turns[0]["body"]["forge_has"], true);
        assert_eq!(turns[0]["body"]["ready_refused"]["head"], H1);
        assert!(turns[0].get("owed").is_none());
        bus.check("evt.bridge.turn.v3", &turns[0]["body"]).unwrap();

        // Uncertain push / dirty checkout: end_head, NO forge_has / owed_host on event, private owed.
        let mut uncertain = diverged;
        uncertain.result["round_end"] = json!({
            "head":H1,"branch":"task","pushed":false,"commits":[],"refusal":"push timed out"
        });
        let mut turns = Vec::new();
        close(&mut turns, 0, &mend_turn, &uncertain, None, now()).unwrap();
        assert_eq!(turns[0]["body"]["phase"], "failed");
        assert_eq!(turns[0]["body"]["mend"], "refused-8865-7c1e");
        assert_eq!(turns[0]["body"]["end_head"], H1);
        assert!(turns[0]["body"].get("forge_has").is_none());
        assert!(turns[0]["body"].get("owed_host").is_none());
        assert_eq!(turns[0]["owed"]["host"], "one");
        assert_eq!(turns[0]["owed"]["committed"], H1);
        assert_eq!(turns[0]["owed"]["refusal"], "push timed out");
        bus.check("evt.bridge.turn.v3", &turns[0]["body"]).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_mend_turn_cut_short_by_restart_ends_as_restart_and_never_retries() {
        for prepared in [false, true] {
            let (bus, _, _) = Bus::test_hub();
            let name = "worker.impl.demo.12";
            let seat = json!(seat::parts(name).unwrap());
            let host = bus.host().unwrap();
            let at = "20261218T000000Z";
            let mut turn = json!({
                "id":T1,"end_id":"mend-end","binding":1,"started_at":at,"notes":[],
                "mend":"refused-8865-7c1e","round":false,
                "start":{"id":T1,"phase":"started","host":host,"seat":seat,"role":"implementor",
                    "task":{"repo":"demo","issue":12},"binding":1,"started_at":at,"notes":[],
                    "family":null,"can_write":false,"mend":"refused-8865-7c1e",
                    "target":{"kind":"tree","repo":"demo","issue":12}}
            });
            if prepared {
                turn["start"]["start_head"] = json!(H1);
                turn["prepared"] = json!({"turn_id":T1,"binding":1,"writes":false,
                    "start_head":H1,"session":"none"});
            }
            let value = json!({"seat":seat,"repo":"demo","issue":12,
                "bindings":[{"number":1,"host":host,"account":"login","model":"model-a"}],
                "turns":[],"turn":turn});
            let key = seat::document(name);
            bus.hub.doc_create(&key, value).await.unwrap();
            let doc = Arc::new(tokio::sync::Mutex::new(Record::unknown(name)));
            recover(&bus, &doc, &Value::Null).await.unwrap();

            let live = bus.hub.doc_get(&key).await.unwrap().unwrap().value;
            assert!(live.get("turn").is_none());
            assert!(mend::handled(&live, &json!("refused-8865-7c1e")));
            assert_eq!(live["turns"].as_array().unwrap().len(), 1);
            let end = &live["turns"][0];
            assert_eq!(end["published"], true);
            assert_eq!(end["body"]["phase"], "failed");
            assert_eq!(end["body"]["ending"]["kind"], "restart");
            assert_eq!(end["body"]["mend"], "refused-8865-7c1e");
            assert!(end["body"].get("forge_has").is_none());
            assert!(end["body"].get("owed_host").is_none());
            if prepared {
                assert_eq!(end["body"]["end_head"], H1);
                assert!(bus.hub.fetch(T1).await.unwrap().is_some());
            } else {
                assert!(bus.hub.fetch(T1).await.unwrap().is_none());
            }
            assert!(bus.hub.fetch("mend-end").await.unwrap().is_some());
        }
    }
}
