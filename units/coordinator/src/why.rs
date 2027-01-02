//! `hgl-ai coordinator why TASK` (cmd.coordinator.why.v1), from v2's
//! `route list` and `route show`: a task's decisions as they were published.
//! It reads and never writes. Rules, tasks and seats are not read, so nothing
//! here can judge a decision again.
use crate::{
    Task, Tuning,
    evt::{step_at, steps_since},
    redact::line,
    timeline,
};
use anyhow::{Context, Result, bail, ensure};
use futures::StreamExt;
use hgl_ai_kit::{
    Doc, DocRow, EventStep, Hub, HubError, Message, Place, Seat, UnreadDoc,
    clock::utc_stamp,
    command::{self, Done},
    hub::{EVENTS, is_repo},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fmt::{Display, Write},
};

const USAGE: &str = "usage: hgl-ai coordinator why REPO#N";
const DECISION: &str = "evt.coordinator.decision";
const BUILDS: &str = "doc.builder.build.";

/// The task that the arguments ask about, or none where they start the
/// service. Any other invocation fails, before a file or the hub is read. The
/// front passes its group word on, and only a question may come that way: a
/// group with no verb must not start a second service.
pub fn asked(ctx: &command::Ctx) -> Result<Option<Task>> {
    ensure!(ctx.request.is_none(), "no request file is taken; {USAGE}");
    let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["why", task] | ["coordinator", "why", task] => Ok(Some(named(task)?)),
        [] | ["serve"] => Ok(None),
        _ => bail!(USAGE),
    }
}

const MESSAGE_USAGE: &str = "usage: hgl-ai coordinator turn-message EVT";

/// The EVT place is the trigger displayed by why for a stopped worker.
pub fn message_asked(ctx: &command::Ctx) -> Result<Option<u64>> {
    let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    let args = args.strip_prefix(&["coordinator"]).unwrap_or(&args);
    match args {
        ["turn-message", place] => {
            ensure!(ctx.request.is_none(), "{MESSAGE_USAGE}");
            Ok(Some(
                place
                    .parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .context(MESSAGE_USAGE)?,
            ))
        }
        ["turn-message", ..] => bail!(MESSAGE_USAGE),
        _ => Ok(None),
    }
}

const TURN_MESSAGE: &str = "doc.bridge.turn-message";
/// The contract's bound of a part. Its schema counts characters, not bytes.
const PART_BYTES: usize = 65_536;

/// What the hub has of the complete message that a worker's end names.
enum Shared {
    /// The end names none, as each older one.
    Unnamed,
    Whole(String),
    /// Why it cannot be shown.
    Broken(String),
}

/// Whether the hub gave the document and its value is no JSON. The kit has
/// [`HubError::Invalid`] for that and for a request that failed, and only its
/// text tells them apart. Any other text is a failed read.
fn not_json(error: &HubError, key: &str) -> bool {
    let HubError::Invalid(why) = error else {
        return false;
    };
    why.split_once(&format!("{key} at "))
        .and_then(|(_, rest)| rest.split_once(' '))
        .is_some_and(|(revision, rest)| {
            revision.parse::<u64>().is_ok() && rest.starts_with("is not JSON: ")
        })
}

/// Join the parts that the bridge stored before it published the end. One
/// that is absent or is not this end's gives up the whole. A read that fails
/// is an error, as it says nothing of the part.
async fn shared_message(hub: &dyn Hub, event: &Message) -> Result<Shared> {
    let count = match event.body.get("last_message_parts") {
        Some(count) if event.env.v == 3 => count,
        _ => return Ok(Shared::Unnamed),
    };
    let Some(count) = count.as_u64().filter(|n| *n > 0) else {
        return Ok(Shared::Broken(
            "the count of the complete message's parts is invalid".into(),
        ));
    };
    let mut whole = String::new();
    for part in 0..count {
        let broken = |what: &str| {
            Shared::Broken(format!(
                "part {} of {count} of the complete message {what}",
                part + 1
            ))
        };
        let key = format!("{TURN_MESSAGE}.{}.{part}", event.env.id);
        let value = match hub.doc_get(&key).await {
            Ok(Some(doc)) => doc.value,
            Ok(None) => return Ok(broken("is missing")),
            Err(error) if not_json(&error, &key) => return Ok(broken("is invalid")),
            Err(error) => return Err(error.into()),
        };
        let text = value["text"].as_str().unwrap_or_default();
        if !crate::schema::accepts("doc.bridge.turn-message.v1", &value)
            || value["end"] != event.env.id
            || value["turn"] != event.body["id"]
            || value["part"] != part
            || text.len() > PART_BYTES
        {
            return Ok(broken("is invalid"));
        }
        whole.push_str(text);
    }
    Ok(Shared::Whole(whole))
}

/// Read a worker's report, or the message that ended its turn, from the shared
/// hub: the complete one where the end names it, else the recorded summary.
pub async fn turn_message(hub: &dyn Hub, place: u64) -> Result<Done> {
    let event = hub
        .read_at(&Place::new(EVENTS, place))
        .await?
        .with_context(|| format!("EVT {place} is no longer available"))?;
    let message = match event.env.kind.as_str() {
        "evt.roles.blocked"
            if matches!(
                event.env.seat_parts.as_ref().map(|parts| &parts.seat),
                Some(Seat::Worker { .. })
            ) =>
        {
            event.body["text"].as_str().map(str::to_owned)
        }
        "evt.bridge.turn"
            if event.body["seat"]["kind"] == "worker"
                && matches!(event.body["phase"].as_str(), Some("ended" | "failed")) =>
        {
            let summary = crate::redact::turn_summary(&event.body);
            match shared_message(hub, &event).await? {
                Shared::Unnamed => summary,
                Shared::Whole(text) => Some(text),
                Shared::Broken(why) => {
                    let summary = summary.with_context(|| {
                        format!("EVT {place}: {why}, and the turn record has no summary")
                    })?;
                    Some(format!(
                        "{summary}\n… ({why}; this is the summary in the turn record)"
                    ))
                }
            }
        }
        _ => None,
    }
    .filter(|text| !text.trim().is_empty())
    .with_context(|| format!("EVT {place} has no worker message"))?;
    let message = crate::redact::multiline(&message);
    Ok(Done::new(json!({"place":place,"message":message}), message))
}

pub(crate) fn named(text: &str) -> Result<Task> {
    text.split_once('#')
        .filter(|(repo, n)| {
            is_repo(repo)
                && !repo.starts_with('-')
                && !n.starts_with('0')
                && n.bytes().all(|b| b.is_ascii_digit())
        })
        .and_then(|(repo, n)| {
            Some(Task {
                repo: repo.into(),
                issue: n.parse().ok()?,
            })
        })
        .with_context(|| format!("{text:?} is not a task; {USAGE}"))
}

/// The task's decisions by EVT place, and what could not be shown.
#[derive(Default)]
struct Record {
    decisions: BTreeMap<u64, Message>,
    /// For a person: the result has no field for these.
    beside: Vec<String>,
}

impl Record {
    fn add(&mut self, task: &Task, m: Message) {
        let about = m.env.about.as_ref();
        // The issue names the task. The PR has a number of its own.
        if !about
            .is_some_and(|a| a.repo.as_ref() == Some(&task.repo) && a.issue == Some(task.issue))
        {
            return;
        }
        if m.env.sender != "coordinator"
            || m.env.v != 2
            || !crate::schema::accepts("evt.coordinator.decision.v2", &m.body)
        {
            let what = format!("decision {} at {} breaks its contract", m.env.id, m.place);
            self.beside.push(what);
            return;
        }
        // A copy published again keeps the first one's place.
        if !self.decisions.values().any(|d| d.env.id == m.env.id) {
            self.decisions.insert(m.place.seq, m);
        }
    }
}

/// State's timeline says where the decisions of a task are. It can be behind,
/// and says only which event of the task came last, not how far state has read.
/// So read every EVT place after that one. A record that cannot be read hides
/// no other.
async fn record(hub: &dyn Hub, task: &Task, reads: usize) -> Result<Record> {
    let first = hub.doc_get(&timeline::key(task)).await?;
    ensure!(
        first.is_some_and(|d| d.value["withdrawn"] != true),
        "no record of task {}#{}",
        task.repo,
        task.issue
    );
    let (rows, folded) = timeline::events(hub, task, DECISION).await?;
    let folded = folded.context("the timeline moved while it was read; ask again")?;
    let mut record = Record::default();
    let mut known = futures::stream::iter(rows)
        .map(|(id, seq)| async move { (id, seq, step_at(hub, DECISION, seq).await) })
        .buffered(reads);
    while let Some((id, seq, step)) = known.next().await {
        let why = match step? {
            EventStep::Event(m) if m.env.id == id => {
                record.add(task, *m);
                continue;
            }
            EventStep::Unread(_) => "cannot be read",
            _ => "is no longer on the hub",
        };
        let what = format!("decision {id} at {} {why}", Place::new(EVENTS, seq));
        record.beside.push(what);
    }

    let after = timeline::suffix_start(hub, folded).await?;
    steps_since(hub, DECISION, after, reads, |step| match step {
        EventStep::Event(m) => record.add(task, *m),
        EventStep::Unread(m) => {
            let what = format!(
                "a decision at {} cannot be read, of this task or another",
                m.place
            );
            record.beside.push(what);
        }
        _ => {}
    })
    .await?;
    Ok(record)
}

/// v2's RoutingEvent: the body as recorded, with what the envelope holds.
fn shown(task: &Task, m: &Message) -> Value {
    let mut out = json!({"id":m.env.id,"at":utc_stamp(m.env.time),"task":task,"by":m.env.sender});
    for field in [
        "trigger",
        "rule",
        "action",
        "to",
        "reason",
        "candidates",
        "state",
        "supersedes",
        "override",
    ] {
        if let Some(value) = m.body.get(field) {
            out[field] = value.clone();
        }
    }
    // A v3 step's `--over` names no seat, and why.v1 has a seat's name alone.
    if out["override"]["over"].is_boolean() {
        out["override"].as_object_mut().unwrap().remove("over");
    }
    if let Some(head) = m.env.about.as_ref().and_then(|a| a.head.as_ref()) {
        out["head"] = json!(head);
    }
    out
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

/// One decision for a person, with the PR and the binding, for which why.v1
/// has no field.
fn describe(out: &mut String, m: &Message) -> std::fmt::Result {
    let b = &m.body;
    let field = |name: &str| line(text(&b[name]));
    write!(
        out,
        "{} {} {}",
        utc_stamp(m.env.time),
        field("action"),
        field("state")
    )?;
    if let Some(to) = b["to"].as_str() {
        write!(out, " to {to}")?;
    }
    writeln!(out, "\n  id: {}", m.env.id)?;
    writeln!(
        out,
        "  rule: {}, trigger EVT {}",
        field("rule"),
        b["trigger"]
    )?;
    let reason = text(&b["reason"]);
    let reason = if reason.contains('\n') {
        crate::redact::multiline(reason)
    } else {
        field("reason")
    };
    let mut lines = reason.lines();
    writeln!(out, "  reason: {}", lines.next().unwrap_or_default())?;
    for line in lines {
        writeln!(out, "    {line}")?;
    }
    let candidates: Vec<&str> = b["candidates"]
        .as_array()
        .into_iter()
        .flatten()
        .map(text)
        .collect();
    if !candidates.is_empty() {
        writeln!(out, "  candidates: {}", candidates.join(", "))?;
    }
    if let Some(about) = &m.env.about {
        if let Some(pr) = about.pr {
            writeln!(out, "  pr: #{pr}")?;
        }
        if let Some(head) = &about.head {
            writeln!(out, "  head: {head}")?;
        }
    }
    let worker = [&b["binding"]["worker"], &b["worker"]]
        .into_iter()
        .find_map(|v| serde_json::from_value::<Seat>(v.clone()).ok()?.key().ok());
    if let Some(worker) = worker {
        write!(out, "  worker: {worker}")?;
        for name in ["host", "account", "model"] {
            if let Some(value) = b["binding"][name].as_str() {
                write!(out, ", {name} {}", line(value))?;
            }
        }
        writeln!(out)?;
    }
    if let Some(old) = b["supersedes"].as_str() {
        writeln!(out, "  supersedes: {old}")?;
    }
    if let Some(request) = b["override"]["request"].as_str() {
        writeln!(out, "  override: {request}")?;
    }
    if let Some(request) = b["asked"]["request"].as_str() {
        writeln!(out, "  asked by the controller: {request}")?;
    }
    Ok(())
}

/// The task's document where it is blocked, with the revision that
/// `unblock --at` names.
async fn blocked(hub: &dyn Hub, task: &Task) -> Result<Value> {
    let key = format!("doc.coordinator.blocked.{}", task.key());
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok(Value::Null);
    };
    let mut value = doc.value;
    ensure!(
        value["state"] == "blocked"
            && value["reasons"].is_array()
            && value.get("task").is_none_or(|t| *t == json!(task)),
        "invalid document {key}"
    );
    value["revision"] = json!(doc.revision);
    Ok(value)
}

/// The row of a build record that is a Ready placement of this task.
fn placement(doc: &Doc, task: &Task) -> Option<Value> {
    let b = &doc.value;
    let about = &b["asked"]["request"]["env"]["about"];
    if b["purpose"] != "ready"
        || b["repo"] != task.repo
        || about["repo"] != task.repo
        || about["issue"] != task.issue
        || b.get("ready_placement").is_none()
        || !crate::schema::accepts_at("summary.v1", "#/properties/id", &b["id"])
        || doc.name.strip_prefix(BUILDS) != b["id"].as_str()
    {
        return None;
    }
    let row = json!({"build":b["id"], "host":b["host"], "reason":b["ready_placement"]});
    crate::schema::accepts("ready-placement-answer.v1", &row).then_some(row)
}

/// Read the builder's applied choices, including a later takeover. The host
/// and reason must come from one revision. A recommendation may never run.
async fn ready_placements(
    hub: &dyn Hub,
    task: &Task,
    reads: usize,
    beside: &mut Vec<String>,
) -> Vec<Value> {
    let unread =
        |name: &str, why: &dyn Display| line(&format!("cannot read Ready placement {name}: {why}"));
    // Not `doc_list`: it holds the body of every record at once, and nothing bounds how
    // many builds are kept. Here at most `reads` bodies are read ahead, in batches where
    // the hub has them. The names of all builds are held either way.
    let mut builds = match hub.doc_rows(BUILDS, reads).await {
        Ok(builds) => builds,
        Err(e) => {
            beside.push(line(&format!(
                "cannot list Ready placements under {BUILDS}: {e}"
            )));
            return Vec::new();
        }
    };
    let mut rows = Vec::new();
    let mut unreads = Vec::new();
    let ended = loop {
        match builds.next().await {
            None => {
                beside.append(&mut unreads);
                return rows;
            }
            Some(Ok(DocRow::Doc(doc))) => rows.extend(placement(&doc, task)),
            Some(Ok(DocRow::Unread(UnreadDoc { name, reason, .. }))) => {
                unreads.push(unread(&name, &reason));
            }
            // It ends the stream and does not say which build it is of.
            Some(Err(e)) => break e,
        }
    };
    drop(builds);

    // Each build by itself, so that an error of one is named and hides none of the
    // others. From the beginning, in place of what was read: the bucket can have been
    // made again, and what it held before says nothing of what it holds now.
    let keys = match hub.doc_keys(BUILDS).await {
        Ok(keys) => keys,
        Err(e) => {
            beside.append(&mut unreads);
            beside.push(line(&format!(
                "Ready placements under {BUILDS} are incomplete: {ended}; listing them again: {e}"
            )));
            return rows;
        }
    };
    rows.clear();
    let mut builds = futures::stream::iter(keys)
        .map(|key| async move { (hub.doc_get(&key).await, key) })
        .buffered(reads);
    while let Some((read, key)) = builds.next().await {
        match read {
            Ok(doc) => rows.extend(doc.and_then(|doc| placement(&doc, task))),
            Err(e) => beside.push(unread(&key, &e)),
        }
    }
    rows
}

/// The result, and a line for each decision that it could not show.
pub async fn why(hub: &dyn Hub, task: &Task, tuning: &Tuning) -> Result<(Done, Vec<String>)> {
    let Record {
        decisions,
        mut beside,
    } = record(hub, task, tuning.history_reads).await?;
    let blocked = blocked(hub, task).await?;
    let mut out = format!(
        "{}#{}: {} decision(s)\n",
        task.repo,
        task.issue,
        decisions.len()
    );
    for m in decisions.values() {
        describe(&mut out, m)?;
    }
    if !blocked.is_null() {
        writeln!(out, "blocked at revision {}", blocked["revision"])?;
        for r in blocked["reasons"].as_array().into_iter().flatten() {
            let field = |name: &str| line(text(&r[name]));
            writeln!(
                out,
                "  {} {} since {}: {}; clears when: {}",
                field("code"),
                field("reference"),
                field("since"),
                field("detail"),
                field("clears")
            )?;
        }
    }
    // For a person: the result has no field for it.
    match crate::waits_for::of(hub, task).await? {
        Some(Ok(waiting)) => writeln!(out, "{}", waiting.shown())?,
        Some(Err(why)) => beside.push(format!("what the task waits for cannot be read: {why}")),
        None => (),
    }
    let decisions: Vec<Value> = decisions.values().map(|m| shown(task, m)).collect();
    // No task is taken from a seat in v3: doc.bridge.seat.v2 replaced the
    // document that held a release, and has none.
    let mut value = json!({"task":task,"decisions":decisions,"taken":[],"blocked":blocked});
    let placements = ready_placements(hub, task, tuning.document_reads, &mut beside).await;
    if !placements.is_empty() {
        for row in &placements {
            writeln!(
                out,
                "Ready {} on {} ({})",
                text(&row["build"]),
                text(&row["host"]),
                line(text(&row["reason"]))
            )?;
        }
        value["ready_placements"] = Value::Array(placements);
    }
    Ok((Done::new(value, out), beside))
}
