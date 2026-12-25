//! The deputy's turn for the owner's words in a thread (hgl-ai#3961; design/v3/9-chat.md,
//! "The deputy"). No session is kept: each turn starts from the base layers, the thread's
//! record and what was done since the seat's last turn. It has no tree, no round end and no
//! handoff, and it can only answer, in that thread.
use crate::{
    Env,
    ask::{self, KIND},
    bare::{Bare, stopped},
    base,
    job::{Job, id},
    limits::Limits,
    prompt,
    relay::{self, THREADS},
    soft_limit::Control,
    turn::state_dir,
    utc_now_stamp,
};
use anyhow::{Context as _, Result, ensure};
use hgl_ai_kit::clock::parse_stamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io::Write, path::PathBuf};

pub const ROLE: &str = "deputy";

/// The thread that the note's words are in, as the bridge read it when the turn started.
#[derive(Deserialize)]
pub struct Thread {
    pub revision: u64,
    pub record: Value,
}

/// The owner's ways of working that are for the role.
#[derive(Deserialize)]
pub struct Ways {
    pub revision: u64,
    pub lines: Vec<Way>,
}

#[derive(Deserialize)]
pub struct Way {
    pub id: String,
    pub text: String,
}

/// The one note of the turn. [`Job::parse`] has checked the seat and the binding.
pub fn check(j: &Job) -> Result<()> {
    let [item] = j.items() else {
        anyhow::bail!("expected one note of the owner")
    };
    let (env, body) = (&item.note["env"], &item.note["body"]);
    let addressed = match (env.get("to"), env.get("to_parts")) {
        (Some(to), None) => *to == j.seat["name"],
        (None, Some(parts)) => *parts == j.seat,
        _ => false,
    };
    ensure!(
        j.create.is_none()
            && j.owed.is_none()
            && j.life.is_none()
            && j.resume().is_none()
            && item.delivery > 0
            && item.seq > 0
            && env["id"].as_str().is_some_and(id)
            && env["kind"] == "note.said"
            && env["v"] == 1
            && env["sender"] == "owner"
            && addressed
            && body["text"].as_str().is_some_and(|s| !s.trim().is_empty())
            && body
                .get("message")
                .is_none_or(|m| m.as_str().is_some_and(id)),
        "the deputy's turn takes one note.said of the owner, in a new session"
    );
    let thread = crate::said::thread(j).filter(|id| ask::names_thread(id));
    let thread = thread.context("the owner's words name no thread to answer in")?;
    ensure!(
        j.owner_thread
            .as_ref()
            .is_none_or(|t| t.record["id"] == thread),
        "the record is not of the thread that the note names"
    );
    ensure!(
        j.since.as_deref().is_none_or(|s| parse_stamp(s).is_some()),
        "`since` is no time"
    );
    let line = |w: &Way| {
        !w.id.is_empty() && !w.text.trim().is_empty() && !w.text.contains(char::is_control)
    };
    ensure!(
        j.ways
            .as_ref()
            .is_none_or(|w| w.revision > 0 && w.lines.iter().all(line)),
        "a way of working is one line with its id"
    );
    Ok(())
}

/// Why the deputy may not say `body` in `thread`, if it may not.
pub fn refusal(j: &Job, thread: Option<&str>, body: &Value) -> Option<String> {
    let own = crate::said::thread(j).unwrap_or_default();
    if body["type"] != "message" {
        return Some(format!(
            "the deputy opens and withdraws no question. Ask back in the thread: `hgl-ai ask \
             reply {own} --asks-back --body-file -`"
        ));
    }
    if thread != Some(own) {
        return Some(format!(
            "this turn answers in {own} alone, whose words it was given"
        ));
    }
    body.get("outcome").map(|_| {
        "the deputy changes nothing, so it has no outcome to state. Say what you would propose, \
         without --outcome"
            .into()
    })
}

fn messages(j: &Job) -> &[Value] {
    let record = j.owner_thread.as_ref().map(|t| &t.record["messages"]);
    record
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
}

/// The owner's messages that one run was given to answer. A thread's record does not say
/// it: a message that came while a run went on stands before that run's answer too.
#[derive(Debug, Deserialize, Serialize)]
struct Given {
    thread: String,
    /// When the run began.
    at: String,
    messages: Vec<String>,
}

/// The runs that are remembered. A note waits behind the few that came before it.
const KEPT: usize = 200;

/// What the runs on this host were given. It only spares a second answer: where it is lost,
/// or the seat has moved here, the message is answered again.
struct Memory {
    path: PathBuf,
    runs: Vec<Given>,
}

impl Memory {
    /// The caller holds the seat's claim, so nobody writes meanwhile.
    fn read(env: &Env, j: &Job) -> Result<Self> {
        let seat = j.seat["name"].as_str().unwrap_or_default();
        let path = state_dir(env)?.join(format!("{}={seat}.given.json", j.key()));
        let runs = match std::fs::read(&path) {
            Ok(text) => serde_json::from_slice(&text)
                .inspect_err(|e| tracing::warn!("what earlier runs were given is lost: {e}"))
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        Ok(Self { path, runs })
    }

    fn add(&mut self, thread: &str, messages: &[&str]) -> Result<()> {
        self.runs.push(Given {
            thread: thread.into(),
            at: utc_now_stamp(),
            messages: messages.iter().map(|m| (*m).to_owned()).collect(),
        });
        self.runs.drain(..self.runs.len().saturating_sub(KEPT));
        let dir = self.path.parent().context("no state directory")?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(&serde_json::to_vec(&self.runs)?)?;
        tmp.persist(&self.path)?;
        Ok(())
    }
}

/// Whether the thread has a message of the deputy by a run that was given `message`: by
/// the run that took its own note, or by one that was given it beside another. The seat has
/// one run at a time, so every later word is of that run or of one that read more.
fn answered(j: &Job, runs: &[Given], message: &str) -> bool {
    let name = &j.seat["name"];
    let spoke_after = |at: &str| {
        let later = |m: &Value| m["at"].as_str().is_some_and(|said| said > at);
        messages(j).iter().any(|m| m["sender"] == *name && later(m))
    };
    let taken = messages(j)
        .iter()
        .find(|m| m["id"] == message && m["taken_by"] == *name)
        .and_then(|m| m["taken_at"].as_str());
    let thread = crate::said::thread(j);
    let given = runs
        .iter()
        .filter(|g| Some(g.thread.as_str()) == thread && g.messages.iter().any(|m| m == message))
        .map(|g| g.at.as_str());
    taken.into_iter().chain(given).any(spoke_after)
}

/// The owner's messages that this turn answers: the note's own, and each later one that has
/// no answer. The notes run in order, so an earlier one had its turn.
fn waiting<'a>(j: &'a Job, runs: &[Given]) -> Vec<&'a str> {
    let Some(own) = j.items()[0].note["body"]["message"].as_str() else {
        return Vec::new();
    };
    let all = messages(j);
    // A record that no longer has it holds only later ones.
    let from = all.iter().position(|m| m["id"] == own).map_or(0, |i| i + 1);
    let later = all[from..]
        .iter()
        .filter(|m| m["sender"] == "owner" && m.get("dropped").is_none())
        .filter_map(|m| m["id"].as_str())
        .filter(|m| id(m) && !answered(j, runs, m));
    std::iter::once(own).chain(later).collect()
}

/// What was done since the seat's last turn: the rows, the newest first, and whether the
/// unit has more of them.
pub type News = std::result::Result<(Vec<Value>, bool), String>;

fn rows(line: &[u8]) -> News {
    let reply: Value = serde_json::from_slice(line).map_err(|_| "the answer is no JSON")?;
    let text = |v: &Value| v.as_str().map(str::to_owned);
    if let Some(why) = text(&reply["error"]) {
        return Err(why);
    }
    let answer = &reply["ok"];
    let value = &answer["value"];
    let (Some(threads), Some(days)) = (value["threads"].as_array(), value["days"].as_array())
    else {
        return Err(text(&answer["reason"]).unwrap_or_else(|| "the answer has no list".into()));
    };
    let mut rows: Vec<Value> = threads.iter().chain(days).cloned().collect();
    let at = |row: &Value| {
        let at = row["updated_at"].as_str().or(row["at"].as_str());
        at.unwrap_or_default().to_owned()
    };
    rows.sort_by_key(|row| std::cmp::Reverse(at(row)));
    Ok((rows, value.get("next").is_some()))
}

/// As `hgl-ai thread find --from` asks. None: the seat had no turn before.
async fn news(j: &Job, control: &mut Control<'_>) -> Option<News> {
    let since = j.since.as_deref().filter(|_| control.ended().is_none())?;
    let Some(bridge) = control.bridge.clone() else {
        return Some(Err("this turn has no bridge".into()));
    };
    let asked = json!({"kind":THREADS,"body":{"from":since}});
    let line = control.step(relay::own(&bridge, "send", &asked)).await;
    Some(match line {
        Ok(Some(line)) => rows(&line),
        Ok(None) => Err("no answer came".into()),
        Err(why) => Err(why),
    })
}

/// The layers that the rules place for the core and the role. A fault holds up no answer.
async fn layers(env: &Env, j: &Job, control: &mut Control<'_>) -> Vec<base::Layer> {
    match crate::lines::rules(j, control).await {
        Ok(rules) => base::load(env, j, &rules, None, control).await,
        Err(e) => {
            tracing::warn!("the deputy goes without its layers: {e}");
            Vec::new()
        }
    }
}

const NO_ANSWER: &str = "I have no answer: my run ended without one. Please ask again.";
const ENDED: &str = "I have no answer: my run was ended before I gave one. Please ask again if \
     you still want it.";

/// Say in the thread that no answer comes, where nothing else does. A run that died is not
/// this turn's to state: its note runs once more, and then the bridge says that it is over.
fn tell(j: &Job, result: &mut Value) {
    let thread = crate::said::thread(j).unwrap_or_default();
    let sent = result["messages"].as_array().map_or(&[][..], Vec::as_slice);
    if ask::replied(sent, thread, false) {
        return;
    }
    let text = if result["outcome"] == "clean" {
        result["why"] = json!("the run ended without an answer in the thread");
        NO_ANSWER
    } else if result["failure"]["ending"]["kind"] == "controller-ended" {
        ENDED
    } else {
        return;
    };
    let message = json!({"kind":KIND,"about":{"ask":thread},
        "body":{"type":"message","text":text,"unknown":true}});
    if let Some(messages) = result["messages"].as_array_mut() {
        messages.insert(0, message);
    }
}

pub async fn turn(
    env: &Env,
    j: &Job,
    out: &mut dyn Write,
    control: &mut Control<'_>,
) -> Result<Value> {
    let (bare, idle) = Bare::take(env, j).await?;
    let mut memory = Memory::read(env, j)?;
    let own = j.items()[0].note["body"]["message"].as_str();
    if own.is_some_and(|own| answered(j, &memory.runs, own)) {
        let mut result = bare.finish(j, json!({"outcome":"clean","messages":[]}), None);
        result["record"]["summary"] =
            json!("The message is answered in its thread already, so no model ran.");
        return Ok(result);
    }
    let base = layers(env, j, control).await;
    let news = news(j, control).await;
    // The turn has no number of a binding, so there is nothing to prepare.
    if let Some(mut result) = stopped(j, control, None) {
        tell(j, &mut result);
        return Ok(bare.finish(j, result, None));
    }
    let waiting = waiting(j, &memory.runs);
    let limits = Limits::read(env);
    let relay = control.bridge.is_some();
    let prompt = prompt::deputy(j, &base, news.as_ref(), &waiting, &limits, relay);
    // Before the run: its answer can go out though this process is stopped.
    if let Err(e) = memory.add(crate::said::thread(j).unwrap_or_default(), &waiting) {
        tracing::warn!("what this run is given is not kept: {e}");
    }
    let (mut result, run) = bare.run(env, j, prompt, idle, out, control).await;
    if run.launched {
        result["layers"] = base::versions(&base);
    }
    tell(j, &mut result);
    Ok(bare.finish(j, result, Some(&run)))
}

#[cfg(test)]
#[path = "deputy/tests.rs"]
mod tests;
