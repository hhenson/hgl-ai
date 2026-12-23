//! `hgl-ai coordinator why TASK` (cmd.coordinator.why.v1), from v2's
//! `route list` and `route show`: a task's decisions as they were published.
//! It reads and never writes. Rules, tasks and seats are not read, so nothing
//! here can judge a decision again.
use crate::{Task, redact::line, timeline};
use anyhow::{Context, Result, bail, ensure};
use futures::StreamExt;
use hgl_ai_kit::{
    EventStep, Hub, Message, Place, Seat,
    clock::utc_stamp,
    command::{self, Done},
    hub::{EVENTS, is_repo},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fmt::Write};

const USAGE: &str = "usage: hgl-ai coordinator why REPO#N";
const DECISION: &str = "evt.coordinator.decision";
/// EVT places asked for at once.
const AHEAD: usize = 64;

/// The task that the arguments ask about, or none where they start the
/// service. Any other invocation fails, before a file or the hub is read.
pub fn asked(ctx: &command::Ctx) -> Result<Option<Task>> {
    ensure!(ctx.request.is_none(), "no request file is taken; {USAGE}");
    let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    // The front passes its group on. The service is started with no words.
    match args.strip_prefix(&["coordinator"]).unwrap_or(&args) {
        ["why", task] => Ok(Some(named(task)?)),
        [] | ["serve"] => Ok(None),
        _ => bail!(USAGE),
    }
}

fn named(text: &str) -> Result<Task> {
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

/// The task's decisions by EVT place, and what is known of them but gone.
#[derive(Default)]
struct Record {
    decisions: BTreeMap<u64, Message>,
    gone: Vec<String>,
}

impl Record {
    fn add(&mut self, task: &Task, m: Message) -> Result<()> {
        let about = m.env.about.as_ref();
        // The issue names the task. The PR has a number of its own.
        if !about
            .is_some_and(|a| a.repo.as_ref() == Some(&task.repo) && a.issue == Some(task.issue))
        {
            return Ok(());
        }
        ensure!(
            m.env.sender == "coordinator"
                && m.env.v == 2
                && crate::schema::accepts("evt.coordinator.decision.v2", &m.body),
            "invalid decision at {}",
            m.place
        );
        // A copy published again keeps the first one's place.
        if !self.decisions.values().any(|d| d.env.id == m.env.id) {
            self.decisions.insert(m.place.seq, m);
        }
        Ok(())
    }
}

/// State's timeline says where the decisions of a task are. It can be behind,
/// so read EVT itself from the place that the timeline is folded through.
async fn record(hub: &dyn Hub, task: &Task) -> Result<Record> {
    let known = hub.doc_get(&timeline::key(task)).await?;
    ensure!(
        known.is_some_and(|d| d.value["withdrawn"] != true),
        "no record of task {}#{}",
        task.repo,
        task.issue
    );
    let (rows, folded) = timeline::events(hub, task, DECISION).await?;
    let folded = folded.context("the timeline moved while it was read; ask again")?;
    let mut record = Record::default();
    let mut read = futures::stream::iter(rows)
        .map(|(id, seq)| async move {
            let found = hub.read_at(&Place::new(EVENTS, seq)).await;
            (id, found)
        })
        .buffered(AHEAD);
    while let Some((id, found)) = read.next().await {
        match found?.filter(|m| m.env.id == id) {
            Some(m) => record.add(task, m)?,
            None => record.gone.push(id),
        }
    }

    let filters = &[DECISION.to_owned()];
    let tail = hub.events_tail().await?;
    // What has aged out since the fold is one gap, however long.
    let after = Place::new(EVENTS, folded);
    let from = match hub.event_next(filters, &after, &tail).await? {
        EventStep::Gap { last, .. } => last.seq,
        _ => folded,
    };
    let mut steps = futures::stream::iter(from..tail.seq)
        .map(|before| async move {
            let (after, at) = (Place::new(EVENTS, before), Place::new(EVENTS, before + 1));
            hub.event_next(filters, &after, &at).await
        })
        .buffered(AHEAD);
    while let Some(step) = steps.next().await {
        match step? {
            EventStep::Event(m) => record.add(task, *m)?,
            EventStep::Unread(m) => bail!("unreadable decision at {}", m.place),
            _ => {}
        }
    }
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
    writeln!(out, "  reason: {}", field("reason"))?;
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

pub async fn why(hub: &dyn Hub, task: &Task) -> Result<Done> {
    let Record { decisions, gone } = record(hub, task).await?;
    let blocked = blocked(hub, task).await?;
    if !gone.is_empty() {
        // The result has no field for these, so say it beside the result.
        eprintln!(
            "coordinator: {} earlier decision(s) are no longer on the hub: {}",
            gone.len(),
            gone.join(", ")
        );
    }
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
    let decisions: Vec<Value> = decisions.values().map(|m| shown(task, m)).collect();
    // No task is taken from a seat in v3: doc.bridge.seat.v2 replaced the
    // document that held a release, and has none.
    let value = json!({"task":task,"decisions":decisions,"taken":[],"blocked":blocked});
    Ok(Done::new(value, out))
}
