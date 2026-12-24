//! The last turn of a control seat on a task whose role distils (hgl-ai#3424; workflow 13),
//! started by the coordinator's `landed` or `closed` note. The model proposes a short change
//! to its role's layer, or none. The role opens a task for a proposal. Nothing is pushed.
//!
//! The bridge runs a closing turn that ends `busy` again. So the write is kept on disk until
//! the forge has answered it, and a later run sends that same one and starts no model.
use crate::{
    Env,
    bare::Bare,
    issue::started,
    job::{Job, id},
    limits::Limits,
    prepared::Bridge,
    prompt,
    redact::{redact, single_line},
    relay::{self, WRITE},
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
};

/// Why `note send` and `ask` are refused: the topic is cleared after this turn.
pub const NOTHING_SENT: &str = "the last turn on a task sends no note and no question. End \
     with the JSON of your proposal";

/// The first line of a task that this turn opens. The closing turn of such a task proposes
/// nothing more.
const MARKER: &str = "<!-- hgl-ai:layer-change -->";
const RULES: &str = "doc.rules.rules";
/// How often one write is sent before the turn gives it up. Else a forge that never answers
/// would keep the topic for good.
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

/// A write that the forge has not answered yet.
#[derive(Debug, Deserialize, Serialize)]
struct Kept {
    write: Value,
    tries: u32,
}

/// What the turn has to do.
enum Plan {
    Ask(Place),
    Send(Kept),
    /// No model runs, for this reason.
    Nothing(String),
}

#[derive(Debug, PartialEq)]
enum Filed {
    Made(u64),
    /// The forge's own no.
    Refused(String),
    /// It may have been made or not. The same write again is safe.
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
    let file = state_dir(env)?.join(format!("closing-{note}.json"));
    let plan = match kept(&file) {
        Some(kept) => Plan::Send(kept),
        None => control.step(plan(&bridge, j)).await?,
    };
    // As the bridge has it: a turn that prepares `none` runs no model.
    let runs = match plan {
        Plan::Ask(_) => session(j),
        _ => "none",
    };
    if let Some(result) = bare.refused(j, control, runs).await {
        return Ok(bare.finish(j, result, None));
    }

    let mut result = json!({"outcome":"clean","messages":[]});
    let mut run = None;
    let mut summary = None;
    let write = match plan {
        Plan::Nothing(why) => {
            summary = Some(format!("No change to a layer is proposed: {why}."));
            None
        }
        Plan::Send(kept) => Some(kept),
        Plan::Ask(place) => {
            let prompt = prompt::distil(j, &place, &Limits::read(env));
            let (ended, ran) = bare.run(env, j, prompt, idle, out, control).await;
            result = ended;
            let ran = run.insert(ran);
            let said = ran.capture.as_ref().and_then(|c| c.summary.as_deref());
            let said = said.or(ran.result["summary"].as_str()).unwrap_or_default();
            // A run that failed or was cut short proposes nothing.
            let read = (result["outcome"] == "clean").then(|| proposal(said));
            match read {
                Some(Ok(Some(p))) => Some(Kept {
                    write: write(j, (note, &first), &place, &p),
                    tries: 0,
                }),
                Some(Err(e)) => {
                    let why = format!("no proposal can be read in the answer: {e}");
                    result["why"] = json!(single_line(&why, 512));
                    None
                }
                Some(Ok(None)) | None => None,
            }
        }
    };
    if let Some(mut kept) = write {
        // Counted before it is sent, so that a role that dies here comes to an end too.
        kept.tries += 1;
        let saved = keep(&file, &kept);
        if let Err(e) = &saved {
            tracing::warn!("the proposal is sent once only, as it cannot be kept: {e:#}");
        }
        let last = kept.tries >= TRIES || saved.is_err();
        let (repo, title) = (&kept.write["repo"], &kept.write["title"]);
        let named = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let not_filed = |why: &str| {
            let text = named(&kept.write["body"]);
            format!("Not filed ({why}): {}. {text}", named(title))
        };
        match control.step(send(&bridge, &kept.write)).await {
            Filed::Made(number) => {
                summary = Some(format!("Opened {}#{number}: {}", named(repo), named(title)));
            }
            Filed::Open(why) if !last => {
                result["outcome"] = json!("busy");
                let why = format!("the task for the layer is not known to be open: {why}");
                result["why"] = json!(single_line(&why, 512));
            }
            Filed::Refused(why) | Filed::Open(why) => {
                summary = Some(not_filed(&why));
                let why = format!("no task was opened for the layer: {why}");
                result["why"] = json!(single_line(&why, 512));
            }
        }
        if result["outcome"] != "busy"
            && let Err(e) = std::fs::remove_file(&file)
            && e.kind() != ErrorKind::NotFound
        {
            tracing::warn!("a proposal that is settled stays on disk: {e}");
        }
    }
    let mut result = bare.finish(j, result, run.as_ref());
    if let Some(text) = summary {
        result["record"]["summary"] = json!(single_line(&text, MAX_SUMMARY));
    }
    Ok(result)
}

/// The write of an earlier run of this close. One that cannot be read is no write: the model
/// is asked again.
fn kept(file: &Path) -> Option<Kept> {
    let text = match crate::read_regular(file) {
        Ok(text) => text,
        Err(e) => {
            if e.kind() != ErrorKind::NotFound {
                tracing::warn!("a kept proposal is not read: {e}");
            }
            return None;
        }
    };
    serde_json::from_str(&text)
        .inspect_err(|e| tracing::warn!("a kept proposal is not read: {e}"))
        .ok()
}

fn keep(file: &Path, kept: &Kept) -> Result<()> {
    let dir = file.parent().context("no state directory")?;
    let mut new = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut new, kept)?;
    new.as_file().sync_all()?;
    new.persist(file)?;
    Ok(())
}

async fn plan(bridge: &Bridge, j: &Job) -> Result<Plan> {
    let rules = document(bridge, RULES).await?;
    let Some(place) = place(&rules, &j.role) else {
        return Ok(Plan::Nothing(format!(
            "the rules name no place for the layer of the role {}",
            j.role
        )));
    };
    let repo = key_token(j.repo()).map_err(|e| anyhow!(e))?;
    let thread = document(bridge, &format!("doc.state.thread.{repo}.{}", j.issue())).await?;
    Ok(if changes_layer(&thread) {
        Plan::Nothing("the task was itself a change to a layer".into())
    } else {
        Plan::Ask(place)
    })
}

/// A document as the bridge reads it, null where there is none.
async fn document(bridge: &Bridge, name: &str) -> Result<Value> {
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

/// The task for the change, in the layer's repository.
fn write(j: &Job, (note, first): (&str, &str), place: &Place, p: &Proposal) -> Value {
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
    body += "\nThe seat did not have the text of the layer: check each line against it first. Nothing is changed yet. The change is built, reviewed and landed as any other.\n";
    let digest = Sha256::digest(json!([note, body, p.title]).to_string());
    json!({"op":"create_issue","key":format!("distil:{digest:x}"),"repo":place.repo,
        "title":format!("Layer of the role {role}: {}", p.title),"body":body,"labels":[],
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
        return Filed::Refused(reply.with_reason().reason.unwrap_or_default());
    }
    let made = reply.value.unwrap_or_default();
    match made["number"].as_u64() {
        Some(number) if number > 0 && made["key"] == write["key"] => Filed::Made(number),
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
                assert!(j.closes() && j.bare() && !j.escalated() && !j.writes());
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
            &at(),
            &p.unwrap().unwrap(),
        );
        assert!(changes_layer(&json!({"issue_text":{"body":w["body"]}})));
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
        let told = |v: &Value| prompt::distil(&Job::parse(v).unwrap(), &at(), &Limits::default());
        let s = told(&v);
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
    fn only_the_forge_s_own_no_and_a_number_settle_the_write() {
        let write = json!({"key":"distil:1"});
        let read = |reply: Value| filed(&write, reply.to_string().as_bytes());
        let done = |value: Value| json!({"ok":{"id":"req-1","state":"done","value":value}});
        assert_eq!(
            read(done(json!({"key":"distil:1","number":57}))),
            Filed::Made(57)
        );
        let refused = json!({"ok":{"id":"req-1","state":"refused","reason":"no such repository"}});
        assert_eq!(read(refused), Filed::Refused("no such repository".into()));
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
}
