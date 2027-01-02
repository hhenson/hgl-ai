//! The operator's commands on a run that is open: `again`, `withdraw` and `abandon` of
//! `req.release.run` (hgl-ai#4783, from hgl-ai#4357). Each writes the run's document alone, by
//! the revision that it read. None of them goes to GitHub, moves a tag or answers a question.
//!
//! A request can come twice, also with others between and after a restart. What each was for is
//! written down before it acts, in `doc.release.acted.ID`, and then what came of it, a refusal
//! too: the same request finishes that or says it again, and never acts on a later run or a
//! later stop. No other unit reads it. It stays, as the kit's own claim of the request does.

use anyhow::{Context as _, Result};
use hgl_ai_kit::{Hub, clock::utc_stamp, hub::Revision};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Preparer, Started};
use crate::{
    list::Entry,
    redact::line,
    run::{self, Doc, Run, State},
    waits,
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
    /// The run that the sender read, by [`run::handle`], and its version there.
    pub run: Option<&'a str>,
    pub version: Option<&'a str>,
    pub reason: Option<&'a str>,
    pub act: Act<'a>,
}

/// What a request was for, and what came of it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Acted {
    repo: String,
    act: String,
    /// The number to abandon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    /// The run's id and its stop, as its document had them at `revision`.
    run: Value,
    stop: Value,
    revision: Option<Revision>,
    came: Came,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Came {
    /// It may have acted.
    Open,
    Done,
    Refused(String),
}

impl Acted {
    fn new(asked: &Asked<'_>, doc: Option<&Doc>) -> Self {
        let part = |key: &str| doc.map_or(Value::Null, |doc| doc.value[key].clone());
        let (act, version) = match asked.act {
            Act::Again => ("again", None),
            Act::Withdraw => ("withdraw", None),
            Act::Abandon(version) => ("abandon", Some(version.to_owned())),
        };
        Self {
            repo: asked.repo.to_owned(),
            act: act.to_owned(),
            version,
            run: part("id"),
            stop: part("stop"),
            revision: doc.map(|doc| doc.revision),
            came: Came::Open,
        }
    }

    /// What it was to do. The kit lets no other request come under its id.
    fn act(&self) -> Act<'_> {
        match (self.act.as_str(), &self.version) {
            ("again", _) => Act::Again,
            (_, Some(version)) => Act::Abandon(version),
            _ => Act::Withdraw,
        }
    }

    /// Whether the run still waits for what the request is to do. One that has stopped
    /// meanwhile is still the one to end.
    fn waits(&self, doc: &Doc) -> bool {
        let over = doc.run.as_ref().is_ok_and(|run| run.state.over());
        let same = !self.run.is_null()
            && self.run == doc.value["id"]
            && (self.act() != Act::Again || self.stop == doc.value["stop"]);
        !over && (same || self.revision == Some(doc.revision))
    }

    /// Whether the run that it was for ended in another way than it asked for.
    fn missed(&self, doc: &Doc) -> Option<String> {
        let repo = &self.repo;
        let mut numbers = doc.value["abandoned"].as_array().into_iter().flatten();
        let same = self.run == doc.value["id"];
        match (self.act(), &doc.run) {
            // Before another run came what was done was written down.
            (Act::Again, _) if !same => Some(format!("the run of {repo} that it was for is over")),
            // Its stop was never lifted.
            (Act::Again, Ok(run)) if run.state.over() && self.stop == doc.value["stop"] => {
                Some(over(repo, run))
            }
            (Act::Abandon(version), _) if !numbers.any(|n| n["version"] == version) => {
                Some(format!(
                    "the run of {repo} that it was for is over, and {version} is not abandoned"
                ))
            }
            (Act::Withdraw, Ok(run))
                if same && !matches!(run.state, State::Withdrawn | State::Abandoned) =>
            {
                Some(over(repo, run))
            }
            _ => None,
        }
    }
}

const ACTED: &str = "doc.release.acted.";

/// Write down what came of each request that was cut off, before another run takes the place of
/// the one that it was for: only that one's document shows it.
pub(super) async fn settle(hub: &dyn Hub, repo: &str, doc: &Doc) -> Result<()> {
    for key in hub.doc_keys(ACTED).await? {
        let Some(held) = hub.doc_get(&key).await? else {
            continue;
        };
        // One that cannot be read is refused when it comes again.
        let acted = serde_json::from_value::<Acted>(held.value).ok();
        let open = |acted: &Acted| acted.repo == repo && acted.came == Came::Open;
        if let Some(mut acted) = acted.filter(open) {
            acted.came = match acted.missed(doc) {
                None => Came::Done,
                Some(why) => Came::Refused(line(&why)),
            };
            hub.doc_update(&key, json!(acted), held.revision).await?;
        }
    }
    Ok(())
}

fn over(repo: &str, run: &Run) -> String {
    let state = run.state.word();
    format!("{repo} has no open run: the last one is {state}")
}

/// The record of one request, for its next write.
struct Record {
    key: String,
    revision: Option<Revision>,
}

impl Record {
    async fn put(&mut self, hub: &dyn Hub, acted: &Acted) -> Result<()> {
        let value = json!(acted);
        self.revision = Some(match self.revision {
            Some(revision) => hub.doc_update(&self.key, value, revision).await?,
            None => hub.doc_create(&self.key, value).await?,
        });
        Ok(())
    }
}

/// What can be read of a run's document, as a run that is open: all of one that reads, and of
/// another each part that the contract takes. Each number that was abandoned and can be read is
/// kept, since none of them may be used again.
fn mended(repo: &str, doc: &Doc, id: &str, now: &str) -> Value {
    if doc.run.is_ok() {
        return doc.value.clone();
    }
    let mut out = json!({ "repo": repo, "id": id, "state": "preparing", "started_at": now });
    let raw = &doc.value;
    let mut kept = Vec::new();
    // Another repository's says nothing of this one.
    let other = run::is_foreign(repo, raw);
    // Keep related fields together and read the question before its answer.
    if !other {
        let mut with = out.clone();
        with["missing"] = raw["missing"].clone();
        with["override"] = raw["override"].clone();
        if Run::read(with.clone()).is_ok() {
            out = with;
        }
    }
    let mut take = |key: &str, value: Value| {
        let mut with = out.clone();
        with[key] = value;
        if Run::read(with.clone()).is_ok() {
            out = with;
        }
    };
    for (key, value) in raw.as_object().into_iter().flatten().filter(|_| !other) {
        match (key.as_str(), value.as_array()) {
            ("repo" | "state" | "missing" | "override" | "answer", _) => {}
            ("abandoned", Some(numbers)) => {
                kept = numbers
                    .iter()
                    .filter_map(|n| number(repo, n, now))
                    .collect();
            }
            _ => take(key, value.clone()),
        }
    }
    if !other && let Some(answer) = raw.get("answer") {
        take("answer", answer.clone());
    }
    // Its own, where it was abandoned and the list lost it.
    if !other
        && raw["state"] == "abandoned"
        && let Some(version) = run::version_of(raw)
        && !kept.iter().any(|n: &Value| n["version"] == version)
    {
        let own = json!({
            "version": version, "at": raw["ended_at"], "commit": raw["commit"],
            "reason": raw["reason"],
        });
        kept.extend(number(repo, &own, now));
    }
    if !kept.is_empty() {
        out["abandoned"] = json!(kept);
    }
    out
}

/// A number that was abandoned, whatever else its row has lost. `None`: the version itself
/// cannot be read.
fn number(repo: &str, raw: &Value, now: &str) -> Option<Value> {
    let reads = |number: &Value| {
        Run::read(json!({
            "repo": repo, "id": "any", "state": "preparing", "started_at": now,
            "abandoned": [number],
        }))
        .is_ok()
    };
    let mut kept = json!({ "version": raw["version"], "at": now });
    if !reads(&kept) {
        return None;
    }
    for (key, value) in raw.as_object().into_iter().flatten() {
        let mut with = kept.clone();
        with[key] = value.clone();
        if reads(&with) {
            kept = with;
        }
    }
    Some(kept)
}

/// Whether a run is already published (delivered `evt.release.published` on the hub, `forge-tag`
/// marked `done`, or the forge holds the tag at the cut), or whether the forge could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PublishedState {
    No,
    Published,
    Unknown,
}

/// Result of inspecting publication evidence for a run document.
enum Inspection {
    /// Neither a delivered `evt.release.published` nor a forge tag at the cut was found.
    NotPublished,
    /// Concrete proof that the release is already published, with a human-readable explanation.
    Published(String),
    /// Publication could not be ruled out because the forge could not be read or the document
    /// lacks the version needed to check the forge tag.
    Unchecked(Option<anyhow::Error>),
}

impl Preparer {
    /// Inspect publication evidence for `doc` of `repo`, using `version` (when supplied by
    /// `abandon`) or the document's own version. Hub errors are propagated; forge read errors and
    /// missing version evidence yield [`Inspection::Unchecked`].
    async fn inspect_published(
        &self,
        repo: &str,
        doc: &Doc,
        version: Option<&str>,
    ) -> Result<Inspection> {
        let hub = self.hub.as_ref();
        // A misplaced document naming another repository says nothing about `repo`.
        if run::is_foreign(repo, &doc.value) {
            return Ok(Inspection::NotPublished);
        }
        if let Some(id) = run::id_of(&doc.value)
            && let Some(event) = waits::published_event(hub, repo, id).await?
            && self.published_at(repo, &event).await?.is_some()
        {
            return Ok(Inspection::Published(format!(
                "the release of {repo} is already published (event {event})"
            )));
        }
        let version = version.or_else(|| run::version_of(&doc.value));
        let tag = self
            .list
            .release(repo)
            .zip(version)
            .map(|(r, v)| (v, r.how.tag_of(v)));
        if run::is_tagged_on_forge(repo, &doc.value) {
            let detail = match tag {
                Some((version, tag)) => format!(
                    "the release {version} of {repo} is already published: the forge has the tag \
                     {tag}"
                ),
                None => format!("the release of {repo} is already published on the forge"),
            };
            return Ok(Inspection::Published(detail));
        }
        let check_forge = run::forge_tag_step(repo, &doc.value).is_some()
            || doc
                .run
                .as_ref()
                .is_ok_and(|run| run.state == State::Publishing)
            || (doc.run.is_err() && run::may_have_tag(&doc.value));
        if !check_forge {
            return Ok(Inspection::NotPublished);
        }
        let Some((version, tag)) = tag else {
            return Ok(Inspection::Unchecked(None));
        };
        if let Err(e) = self
            .forge
            .look(repo)
            .await
            .context("the forge cannot be read")
        {
            return Ok(Inspection::Unchecked(Some(e)));
        }
        let at = match self
            .forge
            .own_tag(repo, &tag)
            .await
            .context("the tag on the forge cannot be read")
        {
            Ok(at) => at,
            Err(e) => return Ok(Inspection::Unchecked(Some(e))),
        };
        let cut = doc.value["commit"].as_str();
        if let Some(at) = at
            && cut.is_none_or(|cut| cut == at)
        {
            return Ok(Inspection::Published(format!(
                "the release {version} of {repo} is already published: the forge has the tag \
                 {tag} at {at}"
            )));
        }
        Ok(Inspection::NotPublished)
    }

    /// Inspect publication evidence for operator advice without failing on transient forge errors.
    /// Hub errors are propagated.
    pub(super) async fn published_state(&self, repo: &str, doc: &Doc) -> Result<PublishedState> {
        Ok(match self.inspect_published(repo, doc, None).await? {
            Inspection::NotPublished => PublishedState::No,
            Inspection::Published(_) => PublishedState::Published,
            Inspection::Unchecked(_) => PublishedState::Unknown,
        })
    }

    /// Refusal message for overrides (`base`, `renew`) that require no open run on `repo`.
    pub(super) async fn open_run_refusal(&self, repo: &str, doc: &Doc) -> Result<String> {
        Ok(match self.published_state(repo, doc).await? {
            PublishedState::Published => {
                format!("{repo} has a run that is already published: finish publication first")
            }
            PublishedState::Unknown => {
                let way = run::way_past(repo, &doc.value);
                format!(
                    "{repo} has a run that is not over; whether it is already published on the \
                     forge could not be checked (if not, `{way}` ends it first)"
                )
            }
            PublishedState::No => {
                let way = run::way_past(repo, &doc.value);
                format!("{repo} has a run that is not over: `{way}` ends it first")
            }
        })
    }

    /// Do what the operator asks of the open run. An error is the hub's, and nothing is known
    /// of what was written.
    pub async fn act(&self, asked: &Asked<'_>) -> Result<Started> {
        let _turn = self.take(asked.repo).await;
        let (hub, repo) = (self.hub.as_ref(), asked.repo);
        let mut record = Record {
            // An id is a part of a key as it is, as in the kit's own claim.
            key: format!("{ACTED}{}", asked.id),
            revision: None,
        };
        let mut before = None;
        if let Some(doc) = hub.doc_get(&record.key).await? {
            record.revision = Some(doc.revision);
            let Ok(acted) = serde_json::from_value::<Acted>(doc.value) else {
                return Ok(Started::No(format!(
                    "{}, what this request was for, cannot be read",
                    record.key
                )));
            };
            match acted.came {
                Came::Open => before = Some(acted),
                Came::Done => return Ok(Started::Yes),
                Came::Refused(why) => return Ok(Started::No(why)),
            }
        }
        let mut doc = match self.released(repo) {
            Ok(r) => match run::of(hub, repo).await? {
                Some(doc) => Ok((r, doc)),
                None => Err(format!("{repo} has no run")),
            },
            Err(why) => Err(why),
        };
        if let Ok((_, ref mut doc)) = doc {
            self.reconcile_doc(doc).await?;
        }
        let at = utc_stamp(self.now());
        // The run as it is to be. `None`: that was done before the answer was lost.
        let next = match &doc {
            Err(why) => Err(why.clone()),
            Ok((r, doc)) => match &before {
                Some(before) if !before.waits(doc) => before.missed(doc).map_or(Ok(None), Err),
                _ => self.acted_on(r, asked, doc, &at).await?.map(Some),
            },
        };
        let doc = doc.ok().map(|(_, doc)| doc);
        let mut acted = before
            .clone()
            .unwrap_or_else(|| Acted::new(asked, doc.as_ref()));
        let next = match next {
            Ok(next) => next,
            Err(why) => {
                let why = line(&why);
                acted.came = Came::Refused(why.clone());
                record.put(hub, &acted).await?;
                return Ok(Started::No(why));
            }
        };
        if let (Some(value), Some(doc)) = (next, &doc) {
            let written = Run::read(value.clone())?;
            if before.is_none() {
                record.put(hub, &acted).await?;
            }
            hub.doc_update(&run::key(repo)?, value, doc.revision)
                .await?;
            tracing::info!(%repo, id = %asked.id, act = ?asked.act, "by the operator");
            if written
                .question
                .as_ref()
                .is_some_and(|q| q.withdrawn.is_some())
                && let Err(e) = self.flush_withdraw(&written).await
            {
                tracing::warn!(
                    %repo,
                    id = %asked.id,
                    why = %line(&format!("{e:#}")),
                    "withdrawal will be flushed on the next look"
                );
            }
        }
        self.wake();
        acted.came = Came::Done;
        // It is done. Without this the same request finds that by the run's document.
        if let Err(e) = record.put(hub, &acted).await {
            tracing::warn!(id = %asked.id, why = %line(&format!("{e:#}")), "not written: done");
        }
        Ok(Started::Yes)
    }
    /// The run once the request has acted on it. An inner error says why it may not; an outer
    /// error is a transient hub or forge read failure, so the refusal is not recorded for good.
    async fn acted_on(
        &self,
        r: &Entry,
        asked: &Asked<'_>,
        doc: &Doc,
        at: &str,
    ) -> Result<Result<Value, String>> {
        let needs_advice = match asked.act {
            Act::Withdraw => true,
            Act::Again => doc.run.is_err(),
            Act::Abandon(_) => asked.run.is_none() && run::id_of(&doc.value).is_none(),
        };
        let published = match needs_advice {
            true => self.published_state(&r.repo, doc).await?,
            false => PublishedState::No,
        };
        if let Err(why) = may(asked, doc, published) {
            return Ok(Err(why));
        }
        if let Act::Abandon(version) = asked.act
            && let Some(why) = self.published_evidence(&r.repo, doc, version).await?
        {
            self.wake();
            return Ok(Err(why));
        }
        Ok(Ok(apply_act(asked, doc, at)))
    }

    /// Whether the release is already out on the forge (final tag at the cut) or already has a
    /// delivered `evt.release.published` on the hub (for an unreadable run document). A tag at
    /// another commit is not evidence that this release is published and still allows `abandon`.
    async fn published_evidence(
        &self,
        repo: &str,
        doc: &Doc,
        version: &str,
    ) -> Result<Option<String>> {
        match self.inspect_published(repo, doc, Some(version)).await? {
            Inspection::NotPublished | Inspection::Unchecked(None) => Ok(None),
            Inspection::Published(why) => Ok(Some(why)),
            Inspection::Unchecked(Some(e)) => Err(e),
        }
    }
}

/// Apply an already-validated action to the run document.
fn apply_act(asked: &Asked<'_>, doc: &Doc, at: &str) -> Value {
    let mut value = mended(asked.repo, doc, asked.id, at);
    // Whoever reads the run sees it, in each place.
    let reason = asked.reason.map(line);
    match asked.act {
        Act::Again => goes_on(&mut value, at),
        Act::Withdraw => ends(&mut value, "withdrawn", reason, doc, at),
        Act::Abandon(version) => {
            let mut number = json!({ "version": version, "at": at });
            for (key, word) in [
                ("commit", value["commit"].as_str()),
                ("reason", reason.as_deref()),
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
            ends(&mut value, "abandoned", reason, doc, at);
        }
    }
    value
}

/// Whether the run is the one that the sender read, in the state that the command is for. An
/// error says why not.
fn may(asked: &Asked<'_>, doc: &Doc, published: PublishedState) -> Result<(), String> {
    let repo = asked.repo;
    let own = run::handle(doc);
    match asked.run {
        Some(run) if run != own => {
            return Err(format!("the run of {repo} is not {run} any more"));
        }
        // Another can have come in its place, and nothing would show it.
        None if run::id_of(&doc.value).is_none() => {
            return match published {
                PublishedState::Published => Err(format!(
                    "the run of {repo} cannot be read and is already published: repair the \
                     document to finish publication"
                )),
                PublishedState::Unknown => Err(format!(
                    "the run of {repo} has no id that can be read, so the request has to name it \
                     as {own}; if not already published on the forge, `{}` ends it",
                    run::way_past(repo, &doc.value)
                )),
                PublishedState::No => Err(format!(
                    "the run of {repo} has no id that can be read, so the request has to name it \
                     as {own}. `{}` does",
                    run::way_past(repo, &doc.value)
                )),
            };
        }
        _ => {}
    }
    if let Ok(run) = &doc.run
        && run.state.over()
    {
        return Err(over(repo, run));
    }
    let version = match asked.act {
        Act::Abandon(version) => Some(version),
        _ => asked.version,
    };
    let lost = doc.run.is_err() && matches!(asked.act, Act::Abandon(_));
    match (version, run::version_of(&doc.value)) {
        (Some(version), Some(own)) if own != version => {
            return Err(format!("the run of {repo} is for {own}"));
        }
        // The operator names the one that is lost.
        (Some(_), None) if !lost => {
            return Err(format!("the run of {repo} has no version yet"));
        }
        _ => {}
    }
    match (asked.act, &doc.run) {
        (Act::Again, Err(e)) => match published {
            PublishedState::Published => Err(format!(
                "the run of {repo} cannot be read: {e:#}. The release is already published, so it \
                 cannot be abandoned: repair the document to finish publication"
            )),
            PublishedState::Unknown => Err(format!(
                "the run of {repo} cannot be read: {e:#}; if not already published on the forge, \
                 `{}` ends it",
                run::way_past(repo, &doc.value)
            )),
            PublishedState::No => Err(format!(
                "the run of {repo} cannot be read: {e:#}. `{}` ends it",
                run::way_past(repo, &doc.value)
            )),
        },
        (Act::Again, Ok(run)) if run.stop.is_none() => Err(format!(
            "the run of {repo} has not stopped: `hgl-ai release status` says what it waits for"
        )),
        (Act::Withdraw, _) if published == PublishedState::Published => {
            Err(format!("the release of {repo} is already published"))
        }
        (Act::Withdraw, _) if run::may_have_tag(&doc.value) => match published {
            PublishedState::Unknown => Err(format!(
                "the run of {repo} may have its tag; if not already published on the forge, `{}` \
                 ends it",
                run::way_past(repo, &doc.value)
            )),
            _ => Err(format!(
                "the run of {repo} may have its tag: `{}` ends it",
                run::way_past(repo, &doc.value)
            )),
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

fn ends(value: &mut Value, state: &str, given: Option<String>, doc: &Doc, at: &str) {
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
