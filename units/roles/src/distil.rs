//! The last turn of a control seat on a task whose role distils (hgl-ai#3424; workflow 13),
//! started by the coordinator's `landed` or `closed` note. The model proposes a short change
//! to its role's layer, or none. The role opens a task for a proposal. Nothing is pushed.
//!
//! The bridge runs a closing turn again until its end is saved. So what became of the close is
//! kept on disk: a later run sends the same write and starts no model, one that was settled
//! says the same again, and the tries are counted. A run on another host has no such file.
//! There the key of the write, which is the note's alone, keeps the forge from a second task.
use crate::{
    Env,
    bare::{Bare, stopped},
    base::{self, Base},
    issue::started,
    job::{Job, id},
    limits::Limits,
    prepared::Bridge,
    prompt,
    redact::{redact, single_line},
    relay::{self, FIND, WRITE},
    soft_limit::Control,
    turn::{session, state_dir},
};
use anyhow::{Context as _, Result, anyhow, ensure};
use hgl_ai_kit::{Reply, State, hub::key_token};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::{ErrorKind, Write},
    path::Path,
    time::Duration,
};

/// Why `note send` and `ask` are refused: the topic is cleared after this turn.
pub const NOTHING_SENT: &str = "the last turn on a task sends no note and no question. End \
     with the JSON of your proposal";

/// The first line of a task that this turn opens. The closing turn of such a task proposes
/// nothing more.
pub const MARKER: &str = "<!-- hgl-ai:layer-change -->";
const RULES: &str = "doc.rules.rules";
/// How often the close is tried up to the model's answer, and then how often its write is
/// sent. Else a fault that stays would keep the topic for good.
const TRIES: u32 = 10;
const MAX_LINES: usize = 10;
/// As a layer line of handoff.v1, in characters.
const MAX_LINE: usize = 400;
const MAX_TITLE: usize = 160;
/// The longest `summary` of a turn's record.
const MAX_SUMMARY: usize = 8192;

/// Where the layer of a role is, by the rules.
#[derive(Debug, PartialEq)]
pub struct Place {
    pub repo: String,
    pub path: String,
}

#[derive(Debug, PartialEq)]
struct Line {
    line: String,
    rests_on: String,
    replaces: Option<String>,
}

#[derive(Debug, PartialEq)]
struct Proposal {
    title: String,
    lines: Vec<Line>,
}

/// A close is kept on disk so long, for a bridge that did not save its end. So is where a
/// session has its layers from, from its last turn on.
const KEPT_FOR: Duration = Duration::from_secs(30 * 24 * 3600);

/// What became of a close so far.
#[derive(Debug, Default, Deserialize, Serialize)]
struct Kept {
    /// Of the write, where there is one, and else of the runs before it.
    tries: u32,
    /// What went wrong last.
    #[serde(default)]
    why: String,
    write: Option<Value>,
    settled: Option<Settled>,
}

/// How the close ended, for the turn's record.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
struct Settled {
    summary: Option<String>,
    why: Option<String>,
}

/// What the turn has to do.
enum Plan {
    /// With the rules, which place the layers.
    Ask(Place, Value),
    Send(Value),
    /// No model runs.
    End(Settled),
}

#[derive(Debug, PartialEq)]
enum Filed {
    /// The issue's number and title.
    Made(u64, String),
    /// Not known to be made. The forge also refuses a write that it took and does not show
    /// yet, so a refusal is no proof. The same write again is safe.
    Open(String),
}

/// The one note of the turn. [`Job::parse`] has checked the seat, its topic and the binding.
pub fn check(j: &Job) -> Result<()> {
    let [item] = j.items() else {
        anyhow::bail!("deliver a closing note alone")
    };
    let env = &item.note["env"];
    let about = &env["about"];
    let addressed = match (env.get("to"), env.get("to_parts")) {
        (Some(to), None) => *to == j.seat["name"],
        (None, Some(parts)) => *parts == j.seat || *parts == j.reviewer(),
        _ => false,
    };
    ensure!(
        j.create.is_none()
            && j.owed.is_none()
            && item.delivery > 0
            && item.seq > 0
            && env["id"].as_str().is_some_and(id)
            && env["v"] == 1
            && env["sender"] == "coordinator"
            && addressed
            && about["repo"] == j.repo()
            && about["issue"] == j.issue()
            && item.note["body"]["text"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
        "bad or foreign closing note"
    );
    ensure!(
        j.resume().is_none_or(|s| s == j.session_name()),
        "foreign session of the topic"
    );
    Ok(())
}

pub async fn turn(
    env: &Env,
    j: &Job,
    out: &mut dyn Write,
    control: &mut Control<'_>,
) -> Result<Value> {
    let (bare, idle) = Bare::take(env, j).await?;
    let bridge = control
        .bridge
        .clone()
        .context("the last turn on a task needs its bridge")?;
    // Before anything runs: no error may lose what a run did.
    let first = started(&j.turn_id).context("no time in the turn's ID")?;
    let note = j.items()[0].note["env"]["id"].as_str().unwrap_or_default();
    let dir = state_dir(env)?;
    let file = record_file(&dir, &format!("closing-{note}.json"))?;
    prune(env, file.parent().expect("closing file has a parent"));
    let mut kept = read_kept(&file);
    let plan = if let Some(settled) = &kept.settled {
        Plan::End(settled.clone())
    } else if let Some(write) = &kept.write {
        Plan::Send(write.clone())
    } else if kept.tries >= TRIES {
        Plan::End(nothing(&format!("{TRIES} tries failed: {}", kept.why)))
    } else {
        // Counted first, so that a role that dies comes to an end too.
        kept.tries += 1;
        let counted = keep(&file, &kept);
        match control.step(plan(&bridge, j)).await {
            Ok(plan) => plan,
            Err(e) if counted => {
                kept.why = single_line(&e.to_string(), 300);
                keep(&file, &kept);
                return Err(e);
            }
            Err(e) => Plan::End(nothing(&e.to_string())),
        }
    };
    // As the bridge has it: a turn that prepares `none` runs no model.
    let (runs, base, prepared_prompt) = match &plan {
        Plan::Ask(place, rules) => {
            crate::groups::read(env, j, control).await;
            let base = base::load(env, j, Ok(rules.clone()), &[], control).await;
            let has = base.versions().get("role").is_some();
            let limit = crate::review::prompt_limit(env, &j.binding.runtime)?;
            let fitted = prompt::distil_fitted(
                j,
                place,
                has,
                &Limits::read(env),
                &prompt::start(&base),
                bare.dir(),
                limit,
            )?;
            (session(j), base, Some((has, fitted.prompt)))
        }
        _ => ("none", Base::default(), None),
    };
    if let Some(result) = stopped(j, control, None) {
        return Ok(bare.finish(j, result, None));
    }
    if let Some(result) = bare.refused(j, control, runs).await {
        return Ok(bare.finish(j, result, None));
    }

    let mut result = json!({"outcome":"clean","messages":[]});
    let mut run = None;
    let mut end = Settled::default();
    let write = match plan {
        Plan::End(settled) => {
            end = settled;
            None
        }
        Plan::Send(write) => Some(write),
        Plan::Ask(place, _) => {
            let (has, prompt) = prepared_prompt.expect("prompt fitted for Ask");
            let (ended, ran) = bare.run(env, j, prompt, idle, out, control).await;
            result = ended;
            base.state(env, j, &mut result, &ran);
            let ran = run.insert(ran);
            let said = ran.capture.as_ref().and_then(|c| c.summary.as_deref());
            let said = said.or(ran.result["summary"].as_str()).unwrap_or_default();
            if result["outcome"] == "clean" {
                match taken(said, |p| write(j, (note, &first), (&place, has), p)) {
                    Ok(write) => {
                        kept.tries = 0;
                        write
                    }
                    Err(e) => {
                        end.why = Some(format!("no proposal can be taken from the answer: {e}"));
                        None
                    }
                }
            } else {
                // A run that failed or was cut short proposes nothing.
                let why = result["failure"]["why"].as_str();
                let why = why.or(result["why"].as_str()).unwrap_or_default();
                kept.why = single_line(why, 300);
                None
            }
        }
    };
    if let Some(write) = write {
        // The run of the last try can have died before it settled the close.
        let spent = kept.tries >= TRIES;
        if !spent {
            kept.tries += 1;
        }
        kept.write = Some(write.clone());
        let last = !keep(&file, &kept) || kept.tries >= TRIES;
        let filed = control.step(async {
            let sent = if spent {
                Filed::Open(format!("it was sent {TRIES} times"))
            } else {
                send(&bridge, &write).await
            };
            match sent {
                // Another run of this close can have opened it, with other words.
                Filed::Open(why) if last => look(&bridge, j, &write, note)
                    .await
                    .unwrap_or(Filed::Open(why)),
                filed => filed,
            }
        });
        match filed.await {
            Filed::Made(number, title) => {
                let repo = write["repo"].as_str().unwrap_or_default();
                end.summary = Some(format!("Opened {repo}#{number}: {title}"));
            }
            Filed::Open(why) => {
                let why = single_line(&why, 300);
                // Whole in the record, also of a turn that comes again: that can be on
                // another host.
                end.summary = Some(format!("{}\n{why}", whole(&write)));
                end.why = Some(format!(
                    "the task for the layer is not known to be open, and may be: {why}"
                ));
                if !last {
                    result["outcome"] = json!("busy");
                }
            }
        }
    }
    if result["outcome"] != "busy" {
        // As the bridge decides whether the close is over (its `work::ended`).
        if result["outcome"] == "clean" || result.get("run").is_some() {
            kept.settled = Some(end.clone());
        }
        keep(&file, &kept);
    }
    if let Some(why) = &end.why {
        result["why"] = json!(single_line(why, 512));
    }
    let mut result = bare.finish(j, result, run.as_ref());
    if let Some(text) = &end.summary {
        result["record"]["summary"] = json!(single_line(text, MAX_SUMMARY));
    }
    Ok(result)
}

fn nothing(why: &str) -> Settled {
    Settled {
        summary: Some(format!("No change to a layer is proposed: {why}.")),
        why: None,
    }
}

/// The proposal as the record has it where no task is known to be open.
fn whole(write: &Value) -> String {
    let text = |key: &str| write[key].as_str().unwrap_or_default();
    format!("Not known to be filed: {}\n{}", text("title"), text("body"))
}

/// The write for the model's last words. The record has to hold its proposal whole beside
/// the reason why no task is known to be open. None: there is no proposal.
fn taken(said: &str, write: impl FnOnce(&Proposal) -> Value) -> Result<Option<Value>> {
    let Some(proposal) = proposal(said)? else {
        return Ok(None);
    };
    let write = write(&proposal);
    let bytes = single_line(&whole(&write), usize::MAX).len();
    ensure!(
        bytes + 700 <= MAX_SUMMARY,
        "it is too long: the task would have {bytes} bytes"
    );
    Ok(Some(write))
}

/// One that cannot be read is as none: the model is asked again.
fn read_kept(file: &Path) -> Kept {
    let read = crate::read_regular(file).and_then(|text| Ok(serde_json::from_str(&text)?));
    read.unwrap_or_else(|e| {
        if e.kind() != ErrorKind::NotFound {
            tracing::warn!("what is kept of a close is not read: {e}");
        }
        Kept::default()
    })
}

/// Whether it is on disk.
fn keep(file: &Path, kept: &Kept) -> bool {
    let write = || -> Result<()> {
        let dir = file.parent().context("no state directory")?;
        let mut new = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut new, kept)?;
        new.as_file().sync_all()?;
        new.persist(file)?;
        Ok(())
    };
    let written = write();
    if let Err(e) = &written {
        tracing::warn!("a close is not kept on disk: {e:#}");
    }
    written.is_ok()
}

/// Whether a file of the state directory is what is kept of a close or of a session's layers
/// ([`crate::base`]). The directory also has the
/// locks of trees and topics, whose names start with that of the host.
fn is_kept(name: &str) -> bool {
    let Some(name) = name.strip_suffix(".json") else {
        return false;
    };
    let digest = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    name.strip_prefix("closing-").is_some_and(id)
        || name.strip_prefix("layers-").is_some_and(digest)
}

/// Move old records on first use. A concurrent writer's new record wins.
pub(crate) fn record_file(root: &Path, name: &str) -> Result<std::path::PathBuf> {
    let dir = root.join("expiring");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(name);
    let old = root.join(name);
    if !path.try_exists()? && old.try_exists()? {
        migrate(&old, &path)?;
    }
    Ok(path)
}

fn migrate(old: &Path, path: &Path) -> std::io::Result<()> {
    match std::fs::hard_link(old, path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    let _ = std::fs::remove_file(old);
    Ok(())
}

/// One sweeper per account. Only the first pass visits the old mixed directory.
pub(crate) fn prune(env: &Env, dir: &Path) {
    let Ok(lock) = crate::turn::open_lock(&dir.join("sweep.lock")) else {
        return;
    };
    if lock.try_lock().is_err() {
        return;
    }
    let stamp = dir.join("swept");
    if let Ok(last) = stamp.metadata().and_then(|m| m.modified()) {
        if last
            .elapsed()
            .is_ok_and(|age| age < Limits::read(env).get(&crate::limits::STATE_SWEEP))
        {
            return;
        }
    } else if let Some(root) = dir.parent() {
        for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
            if entry.file_name().to_str().is_some_and(is_kept) {
                let _ = migrate(&entry.path(), &dir.join(entry.file_name()));
            }
        }
    }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| is_kept(name)) else {
            continue;
        };
        let changed = entry.metadata().and_then(|m| m.modified()).ok();
        let age = changed.and_then(|at| at.elapsed().ok());
        if age.is_some_and(|age| age > KEPT_FOR)
            && (name.starts_with("layers-") || read_kept(&entry.path()).settled.is_some())
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let _ = std::fs::write(stamp, []);
}

async fn plan(bridge: &Bridge, j: &Job) -> Result<Plan> {
    let rules = document(bridge, RULES).await?;
    let Some(place) = place(&rules, &j.role) else {
        return Ok(Plan::End(nothing(&format!(
            "the rules name no place for the layer of the role {}",
            j.role
        ))));
    };
    let repo = key_token(j.repo()).map_err(|e| anyhow!(e))?;
    let thread = document(bridge, &format!("doc.state.thread.{repo}.{}", j.issue())).await?;
    Ok(if changes_layer(&thread) {
        Plan::End(nothing("the task was itself a change to a layer"))
    } else {
        Plan::Ask(place, rules)
    })
}

/// A document as the bridge reads it, null where there is none.
pub(crate) async fn document(bridge: &Bridge, name: &str) -> Result<Value> {
    let line = relay::own(bridge, "read", &json!({"doc":name})).await;
    let line = line.map_err(|e| anyhow!("{name}: {e}"))?;
    let mut reply: Value = serde_json::from_slice(&line.unwrap_or_default())
        .with_context(|| format!("{name}: a bad answer of the bridge"))?;
    if let Some(why) = reply["error"].as_str() {
        anyhow::bail!("{name}: {why}");
    }
    ensure!(
        reply["ok"].is_object(),
        "{name}: a bad answer of the bridge"
    );
    Ok(reply["ok"]["value"].take())
}

fn place(rules: &Value, role: &str) -> Option<Place> {
    let layer = &rules["context"]["layers"][role];
    let text = |key: &str| layer[key].as_str().filter(|s| !s.is_empty());
    Some(Place {
        repo: text("repo")?.into(),
        path: text("path")?.into(),
    })
}

fn changes_layer(thread: &Value) -> bool {
    let body = thread["issue_text"]["body"].as_str();
    body.is_some_and(|b| b.trim_start().starts_with(MARKER))
}

/// The proposal in the model's last words. None: it has none.
fn proposal(said: &str) -> Result<Option<Proposal>> {
    // Some models put a fence or a sentence around it.
    let (from, to) = said
        .find('{')
        .zip(said.rfind('}'))
        .filter(|(from, to)| from < to)
        .context("it has no JSON object")?;
    let v: Value = serde_json::from_str(&said[from..=to]).context("its JSON is not valid")?;
    let lines = v["lines"].as_array().context("it has no `lines`")?;
    if lines.is_empty() {
        return Ok(None);
    }
    ensure!(
        lines.len() <= MAX_LINES,
        "it has more than {MAX_LINES} lines"
    );
    // Masked first: a mask can be longer than what it hides.
    let text = |v: &Value, key: &str, most: usize| {
        let text = redact(v[key].as_str().unwrap_or_default().trim());
        ensure!(
            (1..=most).contains(&text.chars().count()) && !text.contains(char::is_control),
            "`{key}` is not one line of 1 to {most} characters"
        );
        Ok(text)
    };
    let title = text(&v, "title", MAX_TITLE)?;
    let lines = lines.iter().map(|l| -> Result<Line> {
        let replaces = !l["replaces"].is_null() && l["replaces"] != "";
        Ok(Line {
            line: text(l, "line", MAX_LINE)?,
            rests_on: text(l, "rests_on", MAX_LINE)?,
            replaces: replaces
                .then(|| text(l, "replaces", MAX_LINE))
                .transpose()?,
        })
    });
    Ok(Some(Proposal {
        title,
        lines: lines.collect::<Result<_>>()?,
    }))
}

/// How the title of a role's task starts.
fn title(role: &str) -> String {
    crate::lines::Layer::Role(role.into()).title_prefix()
}

/// The line of a task that names the note it comes from.
fn note_line(note: &str) -> String {
    format!("The closing note: {note}")
}

/// The task for the change, in the layer's repository. `has`: whether the seat had the text
/// of the layer as it was in this turn.
fn write(
    j: &Job,
    (note, first): (&str, &str),
    (place, has): (&Place, bool),
    p: &Proposal,
) -> Value {
    let role = &j.role;
    let mut body = format!(
        "{MARKER}\nThe seat `{}` proposes this change to the layer of the role {role}, `{}` in {}, from its work on {}#{}.\n\n",
        j.seat["name"].as_str().unwrap_or_default(),
        place.path,
        place.repo,
        j.repo(),
        j.issue()
    );
    for l in &p.lines {
        body += &format!("- {} (rests on {})\n", l.line, l.rests_on);
        if let Some(old) = &l.replaces {
            body += &format!("  - in place of: {old}\n");
        }
    }
    // `look` finds the task by the note, and `lines` finds an open one by the layer.
    let layer = crate::lines::Layer::Role(role.clone());
    body += &format!("\n{}\n\n{}\n", layer.marker_line(), note_line(note));
    body += if has {
        "\nThe seat had the text of the layer, which can have changed since."
    } else {
        "\nThe seat did not have the current text of the layer: check each line against it first."
    };
    body += " Nothing is changed yet. The change is built, reviewed and landed as any other.\n";
    // Of the note and the seat alone: the forge binds a key to one text and one sender for
    // good, so no run of this close with other words or on another host makes a second task.
    let digest = Sha256::digest(json!([note, j.seat]).to_string());
    json!({"op":"create_issue","key":format!("distil:{digest:x}"),"repo":place.repo,
        "title":format!("{}{}", title(role), p.title),"body":body,"labels":[],
        "first_attempt":first})
}

async fn send(bridge: &Bridge, write: &Value) -> Filed {
    let asked = json!({"kind":WRITE,"body":write});
    match relay::own(bridge, "send", &asked).await {
        Ok(Some(line)) => filed(write, &line),
        Ok(None) => Filed::Open("no answer came".into()),
        Err(why) => Filed::Open(why),
    }
}

/// The task that a run of this close opened, if the forge's search has it. The search can be
/// behind, and leaves out a private repository.
async fn look(bridge: &Bridge, j: &Job, write: &Value, note: &str) -> Option<Filed> {
    let words = format!("\"{}\"", note_line(note));
    let asked = json!({"kind":FIND,"body":{"words":words,"repos":[write["repo"]]}});
    let line = relay::own(bridge, "send", &asked).await.ok()??;
    found(&serde_json::from_slice(&line).ok()?, j, write, note)
}

/// The one issue with the title of such a task whose own text has the note's line, alone on
/// it. The search also gives comments, quotes and longer words.
fn found(reply: &Value, j: &Job, write: &Value, note: &str) -> Option<Filed> {
    let (title, line) = (title(&j.role), note_line(note));
    let names = |hit: &Value| {
        let empty = |key: &str| hit[key].as_str().is_none_or(str::is_empty);
        hit["comment"].is_null() && hit["hit"] == line && empty("before") && empty("after")
    };
    let ours = |i: &&Value| {
        i["repo"] == write["repo"]
            && i["title"].as_str().is_some_and(|t| t.starts_with(&title))
            && i["hits"].as_array().is_some_and(|h| h.iter().any(names))
    };
    let mut all = reply["ok"]["value"]["issues"]
        .as_array()?
        .iter()
        .filter(ours);
    let (Some(one), None) = (all.next(), all.next()) else {
        return None;
    };
    Some(Filed::Made(
        one["issue"].as_u64()?,
        one["title"].as_str()?.into(),
    ))
}

fn filed(write: &Value, line: &[u8]) -> Filed {
    let reply: Value = serde_json::from_slice(line).unwrap_or_default();
    if let Some(why) = reply["error"].as_str() {
        // The forge's unit can be away for a while.
        return Filed::Open(why.into());
    }
    let Some((_, reply)) = Reply::of(&reply["ok"]) else {
        return Filed::Open("the answer is no reply".into());
    };
    if reply.state == State::Refused {
        return Filed::Open(reply.with_reason().reason.unwrap_or_default());
    }
    let made = reply.value.unwrap_or_default();
    match made["number"].as_u64() {
        Some(number) if number > 0 && made["key"] == write["key"] => {
            Filed::Made(number, write["title"].as_str().unwrap_or_default().into())
        }
        _ => Filed::Open("the answer names no issue".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::{contract, example};

    fn closing(role: &str, kind: &str) -> Value {
        let mut v = example("control-seat-topic");
        let name = if kind == "landed" { "landed" } else { "closed" };
        let mut note = example("landed-distil")["notes"][0]["note"].take();
        if name == "closed" {
            note = contract("roles/note.closed.v1.examples/ok/closed.json");
        }
        note["env"]["to"] = json!(role);
        let topic = json!({"kind":"topic","name":role,"repo":"demo","issue":12});
        v["role"] = json!(role);
        v["seat"]["name"] = json!(role);
        v["topic"] = json!({"seat":topic});
        v["topics"] = json!([topic]);
        v["thread"] = json!({"revision":3,"text":{"issue_text":{"title":"Fix drain"}}});
        v["notes"][0]["note"] = note;
        v
    }

    fn at() -> Place {
        Place {
            repo: "farm".into(),
            path: "skill/architect.md".into(),
        }
    }

    #[test]
    fn a_control_seat_takes_the_end_of_its_topic_s_task_and_no_other_note() {
        for role in ["architect", "designer", "controller"] {
            for kind in ["landed", "closed"] {
                let v = closing(role, kind);
                assert!(!crate::close::is_closing(&v), "{role} {kind}");
                let j = Job::parse(&v).unwrap();
                assert!(j.closes() && j.apart() && !j.escalated() && !j.writes());
            }
        }
        let v = closing("architect", "landed");
        let mut parts = v.clone();
        let env = parts["notes"][0]["note"]["env"].as_object_mut().unwrap();
        env.remove("to");
        for to in [
            v["topic"]["seat"].clone(),
            json!({"kind":"control","name":"architect"}),
        ] {
            parts["notes"][0]["note"]["env"]["to_parts"] = to;
            assert!(Job::parse(&parts).is_ok());
        }
        parts["notes"][0]["note"]["env"]["to_parts"] =
            json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        assert!(Job::parse(&parts).is_err());
        for (path, value) in [
            ("/seat/name", json!("other")),
            ("/topic", Value::Null),
            ("/topic/session", json!("another-session")),
            ("/thread", Value::Null),
            ("/owed", json!({"turn":"evt-1"})),
            (
                "/notes",
                json!([v["notes"][0].clone(), v["notes"][0].clone()]),
            ),
            ("/notes/0/note/env/v", json!(2)),
            ("/notes/0/note/env/sender", json!("designer")),
            ("/notes/0/note/env/to", json!("other")),
            ("/notes/0/note/env/about/repo", json!("other")),
            ("/notes/0/note/env/about/issue", json!(13)),
            ("/notes/0/note/body/text", json!("")),
        ] {
            let mut bad = v.clone();
            let (parent, key) = path.rsplit_once('/').unwrap();
            bad.pointer_mut(parent).unwrap()[key] = value.clone();
            assert!(Job::parse(&bad).is_err(), "{path} {value}");
        }
    }

    #[test]
    fn the_place_comes_from_the_rules_and_the_marker_from_the_issue() {
        let path = "rules/doc.rules.v2.examples/ok/v3-accounts-mix-and-holds.json";
        let rules = contract(path);
        let found = place(&rules, "architect").unwrap();
        assert_eq!(found.path, "skill/architect.md");
        assert_eq!(place(&rules, "designer"), None);
        assert_eq!(place(&Value::Null, "architect"), None);

        let j = Job::parse(&closing("architect", "landed")).unwrap();
        let p = proposal(r#"{"title":"T","lines":[{"line":"A","rests_on":"demo#1"}]}"#);
        let w = write(
            &j,
            ("note-1", "2026-12-19T08:00:00Z"),
            (&at(), false),
            &p.unwrap().unwrap(),
        );
        assert!(changes_layer(&json!({"issue_text":{"body":w["body"]}})));
        assert!(
            w["body"]
                .as_str()
                .unwrap()
                .contains("\nLayer: role architect\n")
        );
        assert!(!changes_layer(&json!({"issue_text":{"body":"Fix drain"}})));
        assert!(!changes_layer(&Value::Null));
    }

    #[test]
    fn a_proposal_is_read_whole_or_not_at_all() {
        let whole = json!({"title":" Drain ","lines":[
            {"line":"A drain waits.","rests_on":"demo#12","replaces":"A drain stops."},
            {"line":"One lock.","rests_on":"FND-12","replaces":""}]});
        let p = proposal(&whole.to_string()).unwrap().unwrap();
        assert_eq!(p.title, "Drain");
        assert_eq!(p.lines[0].replaces.as_deref(), Some("A drain stops."));
        assert_eq!(p.lines[1].replaces, None);
        let fenced = format!("Here it is.\n```json\n{whole}\n```\n");
        assert_eq!(proposal(&fenced).unwrap().unwrap(), p);
        assert_eq!(proposal(r#"{"lines":[]}"#).unwrap(), None);

        for said in ["", "none", "} {", "{no}", r#"{"title":"T"}"#] {
            assert!(proposal(said).is_err(), "{said}");
        }
        let line = |line: &str, rests: &str| json!({"line":line,"rests_on":rests});
        for (title, lines) in [
            ("", vec![line("A", "demo#1")]),
            ("two\nlines", vec![line("A", "demo#1")]),
            ("T", vec![line("", "demo#1")]),
            ("T", vec![line("A", " ")]),
            ("T", vec![line(&"x".repeat(MAX_LINE + 1), "demo#1")]),
            ("T", vec![line("A", "demo#1"); MAX_LINES + 1]),
        ] {
            let said = json!({"title":title,"lines":lines}).to_string();
            assert!(proposal(&said).is_err(), "{said}");
        }
    }

    #[test]
    fn the_prompt_names_the_layer_the_end_and_the_form_of_the_answer() {
        let mut v = closing("architect", "landed");
        let of = |v: &Value, has: bool| {
            prompt::distil(&Job::parse(v).unwrap(), &at(), has, &Limits::default())
        };
        assert!(of(&v, true).contains("was given the text of the layer"));
        let told = |v: &Value| of(v, false);
        let s = told(&v);
        assert!(s.contains("does not have the current text of the layer") && !s.contains("{text}"));
        for part in [
            "architect-demo#12",
            "`skill/architect.md` in the repository `farm`",
            "Fix drain",
            "Landed on demo main",
            r#"{"lines":[]}"#,
            "hgl-ai status",
        ] {
            assert!(s.contains(part), "{part}: {s}");
        }
        // A saved session has the thread already.
        v["topic"]["session"] = json!(Job::parse(&v).unwrap().session_name());
        v.as_object_mut().unwrap().remove("thread");
        assert!(!told(&v).contains("Task thread"));
    }

    #[test]
    fn only_a_number_under_the_key_settles_the_write() {
        let write = json!({"key":"distil:1","title":"T"});
        let read = |reply: Value| filed(&write, reply.to_string().as_bytes());
        let done = |value: Value| json!({"ok":{"id":"req-1","state":"done","value":value}});
        assert_eq!(
            read(done(json!({"key":"distil:1","number":57}))),
            Filed::Made(57, "T".into())
        );
        let refused = json!({"ok":{"id":"req-1","state":"refused","reason":"no such repository"}});
        assert_eq!(read(refused), Filed::Open("no such repository".into()));
        for open in [
            done(json!({"key":"distil:2","number":57})),
            done(json!({"key":"distil:1","number":0})),
            json!({"error":"no route"}),
            json!({"error":"no answer in time","unknown":"req-1"}),
            json!({"ok":7}),
        ] {
            assert!(matches!(read(open.clone()), Filed::Open(_)), "{open}");
        }
        assert!(matches!(filed(&write, b"{"), Filed::Open(_)));
    }

    #[test]
    fn the_key_is_the_note_s_and_the_seat_s_whatever_the_words_are() {
        let key = |role: &str, note: &str, title: &str| {
            let j = Job::parse(&closing(role, "landed")).unwrap();
            let p = Proposal {
                title: title.into(),
                lines: vec![],
            };
            write(&j, (note, "2026-12-19T08:00:00Z"), (&at(), true), &p)["key"].clone()
        };
        let first = key("architect", "note-1", "A");
        assert_eq!(first, key("architect", "note-1", "B"));
        assert_ne!(first, key("architect", "note-2", "A"));
        assert_ne!(first, key("designer", "note-1", "A"));
    }

    #[test]
    fn a_proposal_that_the_record_cannot_hold_whole_is_not_taken() {
        let j = Job::parse(&closing("architect", "landed")).unwrap();
        let of = |chars: usize| {
            let line = json!({"line":"x".repeat(chars),"rests_on":"demo#12",
                "replaces":"y".repeat(chars)});
            let said = json!({"title":"T","lines":vec![line; MAX_LINES]}).to_string();
            let first = "2026-12-19T08:00:00Z";
            taken(&said, |p| write(&j, ("note-1", first), (&at(), true), p))
        };
        let shown = single_line(&whole(&of(200).unwrap().unwrap()), MAX_SUMMARY - 700);
        assert!(shown.contains("landed as any other"), "{shown}");
        assert!(of(MAX_LINE).is_err());
    }

    #[test]
    fn a_task_is_found_by_its_title_and_the_line_of_its_note() {
        let j = Job::parse(&closing("architect", "landed")).unwrap();
        let write = json!({"repo":"farm"});
        let row = |repo: &str, title: &str, hit: Value| json!({"repo":repo,"issue":57,"title":title,"hits":[hit]});
        let look = |issues: Value| {
            let reply = json!({"ok":{"id":"req-1","state":"done",
                "value":{"as_of":"20261219T100000Z","issues":issues}}});
            found(&reply, &j, &write, "note-1")
        };
        let title = "Layer of the role architect: Other words";
        let line = json!({"hit":"The closing note: note-1"});
        let ours = row("farm", title, line.clone());
        // An unrelated and newer one, whose comment quotes the note.
        let mut said = line.clone();
        said["comment"] = json!(901);
        let made = Some(Filed::Made(57, title.into()));
        assert_eq!(look(json!([row("farm", title, said.clone()), ours])), made);
        let mut longer = line.clone();
        longer["after"] = json!("0");
        let mut quoted = line.clone();
        quoted["before"] = json!("> ");
        for other in [
            json!([]),
            json!([row("farm", title, said)]),
            json!([row("farm", title, longer)]),
            json!([row("farm", title, quoted)]),
            json!([row("demo", title, line.clone())]),
            json!([row("farm", "Layer of the role designer: T", line.clone())]),
            json!([row("farm", "About that note", line)]),
            // Not known which of them it is.
            json!([ours, ours]),
        ] {
            assert_eq!(look(other.clone()), None, "{other}");
        }
        assert_eq!(
            found(&json!({"error":"no route"}), &j, &write, "note-1"),
            None
        );
    }

    #[test]
    fn migration_keeps_pending_writes_and_leaves_claims_and_proofs_in_place() {
        let host = crate::limits::HostFile::new();
        let root = state_dir(&host.env).unwrap();
        let old = "closing-note-1.json";
        let lock = root.join("demo=task.lock");
        let proof = root.join("demo=task.follow");
        std::fs::write(&lock, "held").unwrap();
        std::fs::create_dir(&proof).unwrap();
        let pending = Kept {
            write: Some(json!({"key":"pending"})),
            ..Kept::default()
        };
        assert!(keep(&root.join(old), &pending));
        let file = record_file(&root, "closing-note-2.json").unwrap();
        let dir = file.parent().unwrap();
        prune(&host.env, dir);
        assert_eq!(read_kept(&dir.join(old)).write, pending.write);
        assert!(!root.join(old).exists());
        assert!(lock.is_file() && proof.is_dir());
        assert!(dir.join("swept").is_file());
    }

    #[test]
    fn only_what_is_kept_of_a_close_or_a_session_is_removed() {
        assert!(is_kept("closing-note-landed-1.json"));
        assert!(is_kept(&format!("layers-{}.json", "0a".repeat(32))));
        for other in [
            "closing-a=demo=12.lock",
            "closing-a=demo=12=architect.lock",
            "closing-a=demo=12.json",
            "closing-a.lock",
            "closing-.json",
            "layers-a=demo=12.json",
            "settings.json",
        ] {
            assert!(!is_kept(other), "{other}");
        }
    }
}
