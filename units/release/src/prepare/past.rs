//! The operator's commands on a run that is open: `again`, `withdraw` and `abandon` of
//! `req.release.run` (hgl-ai#4783, from hgl-ai#4357). Each writes the run's document alone, by
//! the revision that it read. None of them goes to GitHub, moves a tag or answers a question.
//!
//! A request can come twice. What it was for is written down before it acts, in
//! `doc.release.acted.REPO`, which no other unit reads: the same request then finishes that, or
//! says that it is done, and never acts on a later run or a later stop.

use anyhow::Result;
use hgl_ai_kit::{Hub, clock::utc_stamp, hub::Revision, key_token};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Preparer, Started};
use crate::{
    redact::line,
    run::{self, Doc, Run},
};

/// What the operator asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act<'a> {
    /// Go on at the step that stopped, with a new limit.
    Again,
    /// End a run that has no tag.
    Withdraw,
    /// End the run, and never use its version again.
    Abandon(&'a str),
}

pub struct Asked<'a> {
    /// The request's own id.
    pub id: &'a str,
    pub repo: &'a str,
    /// The run that the sender read.
    pub run: Option<&'a str>,
    pub reason: Option<&'a str>,
    pub act: Act<'a>,
}

/// The last request that acted on a run of the repository.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Acted {
    request: String,
    /// The run's id and its stop, as its document had them.
    run: Value,
    stop: Value,
}

fn key(repo: &str) -> Result<String> {
    let repo = key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("doc.release.acted.{repo}"))
}

/// The record. One that cannot be read is written over.
async fn acted(hub: &dyn Hub, key: &str) -> Result<(Option<Acted>, Option<Revision>)> {
    let doc = hub.doc_get(key).await?;
    let revision = doc.as_ref().map(|doc| doc.revision);
    let acted = doc.and_then(|doc| serde_json::from_value(doc.value).ok());
    Ok((acted, revision))
}

/// What can be read of a run's document, as a run that is open: all of one that reads, and of
/// another each part that the contract takes. The numbers that were abandoned are looked at one
/// by one, since none of them may be used again.
fn mended(repo: &str, doc: &Doc, id: &str, now: &str) -> Value {
    if doc.run.is_ok() {
        return doc.value.clone();
    }
    let mut out = json!({ "repo": repo, "id": id, "state": "preparing", "started_at": now });
    let raw = &doc.value;
    // Another repository's says nothing of this one.
    let other = raw["repo"].as_str().is_some_and(|of| of != repo);
    let mut take = |key: &str, value: Value| {
        let mut with = out.clone();
        with[key] = value;
        if Run::read(with.clone()).is_ok() {
            out = with;
        }
    };
    for (key, value) in raw.as_object().into_iter().flatten().filter(|_| !other) {
        match (key.as_str(), value.as_array()) {
            ("repo" | "state", _) => {}
            ("abandoned", Some(numbers)) => {
                let reads = |number: &&Value| {
                    let mut with = json!({
                        "repo": repo, "id": id, "state": "preparing", "started_at": now,
                    });
                    with["abandoned"] = json!([number]);
                    Run::read(with).is_ok()
                };
                let kept: Vec<_> = numbers.iter().filter(reads).cloned().collect();
                take(key, json!(kept));
            }
            _ => take(key, value.clone()),
        }
    }
    out
}

impl Preparer {
    /// Do what the operator asks of the open run. An error is the hub's, and nothing is known
    /// of what was written.
    pub async fn act(&self, asked: &Asked<'_>) -> Result<Started> {
        let _busy = self.busy.lock().await;
        let (hub, repo) = (self.hub.as_ref(), asked.repo);
        let no = |why: String| Ok(Started::No(why));
        if let Err(why) = self.released(repo) {
            return no(why);
        }
        let Some(doc) = run::of(hub, repo).await? else {
            return no(format!("{repo} has no run"));
        };
        let key = key(repo)?;
        let (before, revision) = acted(hub, &key).await?;
        let new = Acted {
            request: asked.id.to_owned(),
            run: doc.value["id"].clone(),
            stop: doc.value["stop"].clone(),
        };
        let over = doc.run.as_ref().is_ok_and(|run| run.state.over());
        let before = before.filter(|before| before.request == asked.id);
        let twice = before.is_some();
        let same = before.is_some_and(|before| {
            // A run that has stopped meanwhile is still the one to end.
            before.run == new.run && (asked.act != Act::Again || before.stop == new.stop)
        });
        if twice && (over || !same) {
            // It was done before its answer was lost.
            self.wake();
            return Ok(Started::Yes);
        }
        let at = utc_stamp(self.now());
        let mut value = mended(repo, &doc, asked.id, &at);
        if let Err(why) = may(asked, &doc, &value) {
            return no(why);
        }
        match asked.act {
            Act::Again => goes_on(&mut value, &at),
            Act::Withdraw => ends(&mut value, "withdrawn", asked, &doc, &at),
            Act::Abandon(version) => {
                let mut number = json!({ "version": version, "at": at });
                for (key, word) in [
                    ("commit", value["commit"].as_str()),
                    ("reason", asked.reason),
                ] {
                    if let Some(word) = word {
                        number[key] = json!(word);
                    }
                }
                value["version"] = json!(version);
                let mut numbers = value["abandoned"].as_array().cloned().unwrap_or_default();
                numbers.retain(|n| n["version"] != version);
                numbers.push(number);
                value["abandoned"] = json!(numbers);
                ends(&mut value, "abandoned", asked, &doc, &at);
            }
        }
        Run::read(value.clone())?;
        if !twice {
            match revision {
                Some(revision) => hub.doc_update(&key, json!(new), revision).await?,
                None => hub.doc_create(&key, json!(new)).await?,
            };
        }
        hub.doc_update(&run::key(repo)?, value, doc.revision)
            .await?;
        tracing::info!(%repo, id = %asked.id, act = ?asked.act, "by the operator");
        self.wake();
        Ok(Started::Yes)
    }
}

/// Whether the run is in the state that the command is for. An error says why not. `value` is
/// what can be read of it.
fn may(asked: &Asked<'_>, doc: &Doc, value: &Value) -> Result<(), String> {
    let repo = asked.repo;
    let id = doc.value["id"].as_str();
    if let Some(run) = asked.run.filter(|run| id != Some(run)) {
        return Err(format!("the run of {repo} is not {run} any more"));
    }
    if let Ok(run) = &doc.run
        && run.state.over()
    {
        let state = run.state.word();
        return Err(format!("{repo} has no open run: the last one is {state}"));
    }
    match (asked.act, &doc.run) {
        (Act::Again, Err(e)) => Err(format!(
            "the run of {repo} cannot be read: {e:#}. `{}` ends it",
            run::way_past(repo, &doc.value)
        )),
        (Act::Again, Ok(run)) if run.stop.is_none() => Err(format!(
            "the run of {repo} has not stopped: `hgl-ai release status` says what it waits for"
        )),
        (Act::Withdraw, _) if run::may_have_tag(&doc.value) => Err(format!(
            "the run of {repo} may have its tag: `{}` ends it",
            run::way_past(repo, &doc.value)
        )),
        (Act::Abandon(version), _) => match value["version"].as_str() {
            Some(own) if own != version => Err(format!("the run of {repo} is for {own}")),
            None if doc.run.is_ok() => Err(format!("the run of {repo} has no version yet")),
            _ => Ok(()),
        },
        _ => Ok(()),
    }
}

/// The step that stopped is open, and its next failure begins a new limit.
fn goes_on(value: &mut Value, at: &str) {
    let run = value.as_object_mut().expect("a run is an object");
    let name = run.remove("stop").map(|mut stop| stop["step"].take());
    let steps = run.get_mut("steps").and_then(Value::as_array_mut);
    let step = steps.and_then(|s| s.iter_mut().find(|s| Some(&s["name"]) == name.as_ref()));
    if let Some(step) = step.and_then(Value::as_object_mut) {
        step.insert("state".into(), json!("open"));
        step.insert("at".into(), json!(at));
        for of_the_last_try in ["tries", "until"] {
            step.remove(of_the_last_try);
        }
    }
}

fn ends(value: &mut Value, state: &str, asked: &Asked<'_>, doc: &Doc, at: &str) {
    let given = asked.reason.map(line);
    let reason = match &doc.run {
        Ok(_) => given,
        Err(_) => {
            let lost = "its document could not be read, and has only what could be";
            Some(given.map_or_else(|| lost.into(), |given| format!("{given} ({lost})")))
        }
    };
    value["state"] = json!(state);
    value["ended_at"] = json!(at);
    if let Some(question) = value.get_mut("question")
        && question["withdrawn"].is_null()
        && value["answer"].is_null()
    {
        value["question"]["withdrawn"] =
            json!({ "at": at, "reason": format!("the run is {state}") });
    }
    if let Some(reason) = reason {
        value["reason"] = json!(reason);
    }
}
