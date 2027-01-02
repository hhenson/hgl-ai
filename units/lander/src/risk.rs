//! The forge's retained risk evidence, `doc.forge.risk.v1`, and the request
//! that has it read again, `req.forge.refresh-risk.v1` (#2930, #3292). v2
//! read the forge at each use: `issue_labels_with_forge` and
//! `risk_high_with_forge` in crates/gh/src/tier.rs. Only a document proven
//! current gives labels. Any other is an error, so the ask waits.
use crate::{
    closing,
    evidence::Target,
    git::full_head,
    schema,
    standing::blocked,
    tier::{LabelHistory, Labels, Seen, has_label},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{About, Answer, Doc, Draft, Hub, Message, Reply, Revision, State, Time, hub};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub(crate) const HIGH: &str = "risk-high";
pub(crate) const SENSITIVE: &str = "risk:sensitive";

/// Issues by repository, as an event names it, and number.
pub type Issues = BTreeSet<(String, u64)>;

/// The last part of a full name: what `about.repo` holds. Two owners' `demo`
/// fall together here, which can only add evidence.
pub(crate) fn short(repo: &str) -> String {
    let name = repo.rsplit('/').next().unwrap_or_default();
    name.to_ascii_lowercase()
}

/// The stay at the head: since the pull request was opened, or since a push.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Stay {
    Opened,
    Push(u64),
}

impl Stay {
    fn json(self) -> Value {
        match self {
            Self::Opened => json!({"by":"opened"}),
            Self::Push(push) => json!({"by":"push","push":push}),
        }
    }
}

pub(crate) fn key(repo: &str, pr: u64) -> Result<String> {
    let repo = hub::key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("doc.forge.risk.{repo}.{pr}"))
}

/// An answered refresh. It proves one dispatch and is never saved.
pub struct Proof {
    request: String,
    refresh: String,
    revision: Revision,
}

/// Have the forge read again, under the caller's lease. `until` is whole
/// seconds in the envelope, so it is cut and never outlives the lease.
pub(crate) async fn ask(hub: &dyn Hub, t: Target<'_>, stay: Stay, until: Time) -> Result<Proof> {
    let until = Time::from_timestamp(until.timestamp(), 0).context("no time")?;
    ensure!(hub.clock().now() < until, "no time to refresh the risk");
    let id = format!("risk-{}", hub::new_id());
    let request = Draft::new("req.forge.refresh-risk", json!({"visit":stay.json()}))
        .id(&id)
        .about(About {
            repo: Some(t.repo.into()),
            issue: Some(t.issue),
            pr: Some(t.pr),
            head: Some(t.head.into()),
            ..Default::default()
        });
    ensure!(
        schema::accepts("req.forge.refresh-risk.v1", &request.body),
        "invalid risk refresh"
    );
    let Answer::Reply(m) = hub.request(request, until).await? else {
        anyhow::bail!("the forge did not refresh the risk in time");
    };
    ensure!(hub.clock().now() < until, "the risk refresh came too late");
    proof(&m, id)
}

/// Give a quiet held PR another read. This request supplies no dispatch
/// proof. Formation judges the new document against its own event history.
pub(crate) async fn recheck(hub: &dyn Hub, t: Target<'_>, stay: Stay, until: Time) -> Result<bool> {
    let Some(doc) = hub.doc_get(&key(t.repo, t.pr)?).await? else {
        return Ok(false);
    };
    let read = &doc.value["read"];
    if doc.value["state"] != "read" || read["head"] != t.head || read["complete"] != false {
        return Ok(false);
    }
    // A failed timeline read can leave the current visit unknown. Ask
    // about the stay validated by both reads that established the hold.
    ask(hub, t, stay, until).await?;
    Ok(true)
}

fn proof(m: &Message, id: String) -> Result<Proof> {
    let (_, reply) = Reply::of(&m.body)
        .filter(|(of, _)| *of == id && m.env.sender == "forge")
        .context("invalid reply to a risk refresh")?;
    if reply.state == State::Refused {
        let why = reply.reason.unwrap_or_default();
        anyhow::bail!("the forge refused to refresh the risk: {why}");
    }
    ensure!(
        reply.state == State::Done && !reply.repeated,
        "the risk refresh is not of this request"
    );
    let value = reply.value.unwrap_or_default();
    let (Some(revision), Some(refresh)) = (value["revision"].as_u64(), value["refresh"].as_str())
    else {
        anyhow::bail!("incomplete reply to a risk refresh");
    };
    Ok(Proof {
        request: id,
        refresh: refresh.into(),
        revision: Revision(revision),
    })
}

/// Every issue that the document names, so that their events are read, and
/// the numbers of those in the pull request's own repository `full`, for the
/// question to the forge's receiver. That refuses a number which is not
/// there, so an issue that moved away or that only an older read named is not
/// asked about.
/// Without a usable document there is none, and nothing lands either.
pub(crate) async fn issues(
    hub: &dyn Hub,
    repo: &str,
    full: &str,
    pr: u64,
) -> Result<(Issues, BTreeSet<u64>)> {
    let doc = hub.doc_get(&key(repo, pr)?).await?;
    Ok(subjects(doc.as_ref(), full, pr))
}

pub(crate) fn subjects(doc: Option<&Doc>, full: &str, pr: u64) -> (Issues, BTreeSet<u64>) {
    let value = doc.map_or(&Value::Null, |d| &d.value);
    (named(value), within(&value["read"], full, pr).collect())
}

/// The subjects in the repository `full` beside the pull request, which the
/// receiver always covers. Another owner's repository of that name is not it.
fn within(read: &Value, full: &str, pr: u64) -> impl Iterator<Item = u64> {
    let all = read["subjects"].as_array().into_iter().flatten();
    let own = all.filter_map(|s| s["full_repo"].as_str().zip(s["number"].as_u64()));
    let own = own.filter(move |(repo, n)| *repo == full && *n != pr);
    own.map(|(_, n)| n)
}

/// A moved issue is here under both its names: its older events have the
/// first one.
pub(crate) fn named(doc: &Value) -> Issues {
    let mut issues = Issues::new();
    for part in ["read", "kept"].map(|part| &doc[part]) {
        let list = |v: &'_ Value| v.as_array().cloned().unwrap_or_default();
        let references = list(&part["closing"]["references"]).into_iter();
        let names = references.chain([part["task"].clone()]);
        let names = names.map(|r| r["named"].clone());
        for id in list(&part["subjects"]).into_iter().chain(names) {
            if let Ok((repo, n)) = identity(&id) {
                issues.insert((short(&repo), n));
            }
        }
    }
    issues
}

/// The events read so far, against which a document is current or not.
pub(crate) struct Read<'a, M = Arc<Message>> {
    pub events: &'a [M],
    /// The issues whose events are among them.
    pub issues: &'a Issues,
    pub seen: &'a Seen,
}

/// The document as it was found. The attempt binds its key and revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct At {
    gap: Option<Gap>,
    pub key: String,
    pub revision: Revision,
    /// The issues that it names in the pull request's own repository.
    issues: BTreeSet<u64>,
    /// The issues beside the task that landing the pull request closes.
    others: Vec<String>,
}

impl At {
    pub(crate) fn complete(&self) -> bool {
        self.gap.is_none()
    }

    /// The receiver answers for the issues that it was asked about. A newer
    /// document can name more, whose labels no part of the attempt covers.
    pub fn covered(&self, asked: &[u64]) -> Result<()> {
        let missed = self.issues.iter().find(|n| !asked.contains(n));
        ensure!(
            missed.is_none(),
            "the forge's receiver was not asked about issue #{}",
            missed.copied().unwrap_or_default()
        );
        Ok(())
    }

    /// v2's rule for the title and the description (hgl-ai#1380), by the
    /// forge's own record, which has the comments too.
    pub fn closes_only_the_task(&self) -> Result<()> {
        if self.others.is_empty() {
            return Ok(());
        }
        Err(blocked(format!(
            "the title, the description or a comment would close {}, which is not the task",
            self.others.join(", ")
        )))
    }

    /// The latest value still is the one judged.
    pub async fn verify(&self, hub: &dyn Hub) -> Result<()> {
        ensure!(
            hub.doc_get(&self.key)
                .await?
                .is_some_and(|d| d.revision == self.revision),
            "risk evidence changed during gate"
        );
        Ok(())
    }
}

/// The labels by the latest document. Without a proof this only tells where
/// the ask stands: no landing rests on it.
pub(crate) async fn labels<M: Borrow<Message>>(
    hub: &dyn Hub,
    t: Target<'_>,
    full: &str,
    read: &Read<'_, M>,
    proof: Option<&Proof>,
) -> Result<(At, Labels)> {
    let doc = document(hub, t.repo, t.pr).await?;
    from_doc(doc.as_ref(), t, full, read, proof)
}

pub(crate) async fn document(hub: &dyn Hub, repo: &str, pr: u64) -> Result<Option<Doc>> {
    Ok(hub.doc_get(&key(repo, pr)?).await?)
}

/// The labels by this one read of the document.
pub(crate) fn from_doc<M: Borrow<Message>>(
    doc: Option<&Doc>,
    t: Target<'_>,
    full: &str,
    read: &Read<'_, M>,
    proof: Option<&Proof>,
) -> Result<(At, Labels)> {
    let doc = doc.context("the forge has no risk evidence for the pull request")?;
    if let Some(proof) = proof {
        let refresh = &doc.value["read"]["refresh"];
        ensure!(
            doc.revision == proof.revision
                && refresh["id"] == proof.refresh
                && refresh["asks"]
                    .as_array()
                    .is_some_and(|asks| asks.iter().any(|id| *id == proof.request)),
            "the risk evidence is not of this refresh"
        );
    }
    let labels = judge(&doc.value, t, full, read)?;
    let at = At {
        gap: gap(&doc.value),
        key: key(t.repo, t.pr)?,
        revision: doc.revision,
        issues: within(&doc.value["read"], full, t.pr).collect(),
        others: others(&doc.value["read"], full)?,
    };
    Ok((at, labels))
}

// Compare the unknown histories, not the refresh metadata or unrelated labels.
// judge has already checked the visit, task, closing issues and current names.
type Gap = BTreeMap<Identity, Unknown>;

/// The part of the forge's fixed reason that says which label it means. The
/// committed read that a proof names has that label first.
const FIRST: &str = "the first of this subject in seen.labels";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Unknown {
    reason: String,
    /// The one label that the reason means, where it means one.
    first: Option<String>,
    labels: BTreeSet<String>,
}

fn gap(doc: &Value) -> Option<Gap> {
    let read = &doc["read"];
    if read["complete"] == true {
        return None;
    }
    let mut gaps = Gap::new();
    for s in read["subjects"].as_array().into_iter().flatten() {
        if let Some(reason) = s["transitions"]["reason"].as_str()
            && let Ok(id) = identity(s)
        {
            let mut labels = doc["seen"]["labels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|r| identity(r).as_ref().ok() == Some(&id))
                .filter_map(|r| r["label"].as_str().map(str::to_owned))
                .peekable();
            let first = labels.peek().filter(|_| reason.contains(FIRST)).cloned();
            let labels = labels.collect();
            let reason = reason.to_owned();
            gaps.insert(
                id,
                Unknown {
                    reason,
                    first,
                    labels,
                },
            );
        }
    }
    Some(gaps)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Persistent {
    pub stay: Stay,
    pub reason: String,
}

impl std::fmt::Display for Persistent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for Persistent {}

/// Only two distinct requested reads can displace a passed train member.
/// A failed request, stale document or changed gap leaves the gate in place.
pub(crate) async fn train_proof<M: Borrow<Message>>(
    hub: &dyn Hub,
    t: Target<'_>,
    full: &str,
    read: &Read<'_, M>,
    lease: Time,
    wait: chrono::Duration,
) -> Result<Proof> {
    let refresh = async || {
        let until = lease.min(hub.clock().now() + wait);
        let proof = ask(hub, t, read.seen.stay, until).await?;
        let (at, _) = labels(hub, t, full, read, Some(&proof)).await?;
        anyhow::Ok((proof, at.gap))
    };
    let (first, gap) = refresh().await?;
    let Some(gap) = gap else { return Ok(first) };
    let (second, next) = refresh().await?;
    ensure!(
        first.refresh != second.refresh && second.revision.0 > first.revision.0,
        "risk refresh was repeated"
    );
    let Some(next) = next else { return Ok(second) };
    ensure!(
        gap == next,
        "risk evidence for PR #{} is still changing",
        t.pr
    );
    let ((repo, number), unknown) = gap
        .first_key_value()
        .context("incomplete risk evidence without an unknown history")?;
    let names = match &unknown.first {
        Some(first) => first.clone(),
        None => Vec::from_iter(unknown.labels.iter().cloned()).join(", "),
    };
    let names = if names.is_empty() {
        names
    } else {
        format!(" ({names})")
    };
    let reason = format!(
        "PR #{} needs a complete risk read. {repo}#{number}{names} after two refreshes: {}",
        t.pr, unknown.reason
    );
    Err(Persistent {
        stay: read.seen.stay,
        reason,
    }
    .into())
}

/// The issues that the pull request closes beside its task, each where it is
/// now. A reference to a pull request closes no issue.
fn others(read: &Value, full: &str) -> Result<Vec<String>> {
    let task = identity(&read["task"]["to"])?;
    let mut others = BTreeSet::new();
    let references = read["closing"]["references"].as_array();
    for r in references.into_iter().flatten() {
        if r["is"] == "issue" {
            others.insert(identity(&r["to"])?);
        }
    }
    others.remove(&task);
    let name = |(repo, n): &Identity| closing::name(full, repo, *n);
    Ok(others.iter().map(name).collect())
}

type Identity = (String, u64);

fn identity(v: &Value) -> Result<Identity> {
    let repo = v["full_repo"].as_str();
    repo.map(str::to_owned)
        .zip(v["number"].as_u64())
        .context("invalid risk subject")
}

/// What the schema leaves to the reader, then the rule for `risk-high`.
pub(crate) fn judge<M: Borrow<Message>>(
    doc: &Value,
    t: Target<'_>,
    full: &str,
    now: &Read<'_, M>,
) -> Result<Labels> {
    ensure!(
        schema::accepts("doc.forge.risk.v1", doc) && doc["repo"] == t.repo && doc["pr"] == t.pr,
        "invalid risk evidence"
    );
    ensure!(doc["state"] == "read", "risk evidence is being refreshed");
    let read = &doc["read"];
    ensure!(
        read["full_repo"] == full,
        "risk evidence of another repository"
    );
    ensure!(
        read["head"] == t.head && read["visit"] == now.seen.stay.json(),
        "risk evidence of another stay at the head"
    );
    // The tail when the forge was read, so it can lie past the events here.
    // The caller's own read of the tail covers those between.
    let through = read["refresh"]["through"]
        .as_u64()
        .context("invalid risk evidence")?;

    // Each subject with every name it has here. What was seen of an issue
    // before it moved was seen under the name it had.
    let own = (full.to_owned(), t.pr);
    let mut named = BTreeMap::from([(own.clone(), BTreeSet::from([own.clone()]))]);
    let mut resolve = |r: &Value| {
        let (name, to) = (identity(&r["named"])?, identity(&r["to"])?);
        let names = named.entry(to.clone()).or_default();
        names.extend([name, to.clone()]);
        anyhow::Ok(to)
    };
    // The labels of the pull request are never those of its task.
    let task = &read["task"];
    ensure!(
        t.issue != t.pr
            && task["is"] == "issue"
            && identity(&task["named"])? == (full.to_owned(), t.issue),
        "risk evidence without the task"
    );
    let task = resolve(task)?;
    ensure!(task != own, "the task is the pull request itself");
    let closing = &read["closing"];
    ensure!(closing["state"] == "known", "closing issues unknown");
    for r in closing["references"].as_array().into_iter().flatten() {
        match r["is"].as_str() {
            Some("issue") => _ = resolve(r)?,
            Some("pull-request") => {}
            _ => anyhow::bail!("a closing issue is unknown"),
        }
    }
    let mut subjects = BTreeMap::new();
    for s in read["subjects"].as_array().into_iter().flatten() {
        ensure!(
            subjects.insert(identity(s)?, s).is_none(),
            "a risk subject is there twice"
        );
    }
    ensure!(
        subjects.keys().eq(named.keys()),
        "risk subjects are not those named"
    );
    let own_events = |(repo, n): &Identity| (short(repo), *n);
    ensure!(
        named
            .values()
            .flatten()
            .filter(|s| **s != own && **s != (full.to_owned(), t.issue))
            .all(|s| now.issues.contains(&own_events(s))),
        "events of a closing issue are still to be read"
    );
    let about: Issues = named.values().flatten().map(own_events).collect();
    if let Some(m) = now
        .events
        .iter()
        .map(Borrow::borrow)
        .find(|m| m.place.seq > through && begins(m, t, &about))
    {
        anyhow::bail!("risk evidence is older than EVT {}", m.place.seq);
    }

    let memory = &doc["seen"];
    let left_out = (memory["whole"] == false).then(|| memory["from"].as_u64());
    let mut found = BTreeMap::new();
    for (id, s) in &subjects {
        let names = &named[id];
        let all = || memory["labels"].as_array().into_iter().flatten();
        // Such a row holds only until the history is known again.
        ensure!(
            !(known(&s["labels"]) && known(&s["transitions"]))
                || !all().any(|r| r["from"].is_u64() && identity(r).is_ok_and(|r| r == *id)),
            "a label seen on {}#{} is not accounted for",
            id.0,
            id.1
        );
        let remembered = |name: &str| {
            all().any(|r| {
                let label = r["label"].as_str().unwrap_or_default();
                label.eq_ignore_ascii_case(name) && identity(r).is_ok_and(|r| names.contains(&r))
            })
        };
        let shown = |seen: &Issues| {
            names
                .iter()
                .map(own_events)
                .any(|name| seen.contains(&name))
        };
        let what = match id {
            id if *id == own => "PR",
            id if *id == task => "task",
            _ => "closing issue",
        };
        let name = format!("{what} {}", closing::name(full, &id.0, id.1));
        let high = shown(&now.seen.high);
        let mut labels = subject(s, &name, remembered(HIGH), high, left_out)?;
        let on = has_label(&labels.current, SENSITIVE);
        let once =
            row(s, SENSITIVE).is_some() || remembered(SENSITIVE) || shown(&now.seen.sensitive);
        // A memory that is not whole can have left out any label. An unknown
        // history can hide one too: `high` always counts that, with what ends it.
        labels.sensitive = (on || once || left_out.is_some()).then(|| {
            let when = match (on, once) {
                (true, _) => "on",
                (false, true) => "earlier on",
                (false, false) => "possible earlier on",
            };
            format!("{SENSITIVE} {when} {name}, which no removal clears")
        });
        found.insert(id.clone(), labels);
    }
    let pr = found[&own].clone();
    let issue = found[&task].clone();
    Ok(Labels {
        task: closing::name(full, &task.0, task.1),
        issue,
        pr,
        closing: found
            .into_iter()
            .filter(|(id, _)| *id != own && *id != task)
            .map(|(_, labels)| labels)
            .collect(),
        subjects: about,
    })
}

/// Whether the adaptor reads the forge again after this event, so that the
/// document is known to be out of date.
fn begins(m: &Message, t: Target<'_>, subjects: &Issues) -> bool {
    let Some(a) = m.env.about.as_ref().filter(|_| m.env.sender == "forge") else {
        return false;
    };
    let repo = a.repo.as_deref().unwrap_or_default();
    match m.env.kind.as_str() {
        "evt.forge.pr" => {
            let same = a.head.as_deref().filter(|h| full_head(h)) == Some(t.head);
            repo == t.repo && a.pr == Some(t.pr) && !(m.body["kind"] == "pull-request-read" && same)
        }
        "evt.forge.issue" => m.body["number"]
            .as_u64()
            .is_none_or(|n| subjects.contains(&(short(repo), n))),
        // Their texts can name a closing issue.
        "evt.forge.comment" | "evt.forge.review" => {
            let of = a.pr.or(m.body["number"].as_u64());
            repo == t.repo && of.is_none_or(|n| n == t.pr)
        }
        _ => false,
    }
}

fn known(part: &Value) -> bool {
    part["state"] == "known"
}

fn names(s: &Value) -> Option<Vec<String>> {
    serde_json::from_value(s["labels"]["names"].clone()).ok()
}

fn row<'a>(s: &'a Value, label: &str) -> Option<&'a Value> {
    s["transitions"]["latest"].as_array()?.iter().find(|r| {
        r["label"]
            .as_str()
            .is_some_and(|l| l.eq_ignore_ascii_case(label))
    })
}

/// v2's `risk_high_with_forge`. `remembered`: risk-high may be in the
/// document's memory, and a removal on record can be older than that
/// sighting, so none clears it. `seen`: an event showed it, so an empty
/// history does not clear it. An unknown history clears nothing either.
/// Unknown labels can also hide an owner question. `left_out`: the memory is
/// not whole, so any label may have been seen, and only a removal with at
/// least this id is later. With no id, none is. `name` is for the reason.
fn subject(
    s: &Value,
    name: &str,
    remembered: bool,
    seen: bool,
    left_out: Option<Option<u64>>,
) -> Result<LabelHistory> {
    let id = || format!("{}#{}", s["full_repo"].as_str().unwrap_or("?"), s["number"]);
    let current = names(s).with_context(|| format!("labels of {} unknown", id()))?;
    let last = s["transitions"]["last"].as_u64();
    let mut once = BTreeSet::new();
    for r in s["transitions"]["latest"].as_array().into_iter().flatten() {
        let label = r["label"].as_str().unwrap_or_default();
        ensure!(
            once.insert(label.to_ascii_lowercase())
                && has_label(&current, label) == (r["action"] == "added"),
            "labels and history of {} disagree",
            id()
        );
        ensure!(
            last.is_none_or(|last| r["id"].as_u64().is_some_and(|id| id <= last)),
            "the history of {} has a record after its last",
            id()
        );
    }
    let later = |r: &Value| match left_out {
        None => true,
        Some(from) => from.is_some_and(|from| r["id"].as_u64().is_some_and(|id| id >= from)),
    };
    let cleared = !remembered
        && known(&s["transitions"])
        && match row(s, HIGH) {
            Some(r) => r["action"] == "removed" && r["actor"]["owner"] == true && later(r),
            None => !seen && left_out.is_none(),
        };
    let on = has_label(&current, HIGH);
    let high = (on || !cleared).then(|| {
        let whole = known(&s["transitions"]);
        let fact = match (on, whole) {
            (true, _) => format!("{HIGH} on {name}"),
            (false, true) => format!("{HIGH} seen or possible earlier on {name}"),
            (false, false) => format!("unknown label history of {name}"),
        };
        if left_out == Some(None) {
            return format!("{fact}, which no removal clears");
        }
        // Each condition of `cleared` that is still to be met.
        let mut ends = Vec::new();
        let removal = on || whole || remembered || seen || left_out.is_some();
        if removal {
            let by = match (on, whole) {
                (true, _) => "the owner removes it",
                (false, true) => "the owner adds it and removes it again",
                (false, false) => "a removal of risk-high by the owner is on record",
            };
            let from = left_out
                .flatten()
                .map(|id| format!(" (record {id} or later)"));
            ends.push(format!("{by}{}", from.unwrap_or_default()));
        }
        if !whole {
            let only = match removal {
                true => "",
                false => " with no risk-high that the owner did not remove",
            };
            ends.push(format!("the forge reads the history whole{only}"));
        }
        if remembered {
            ends.push("a read accounts for the risk-high that it remembers".into());
        }
        format!("{fact}, until {}", ends.join(" and "))
    });
    Ok(LabelHistory {
        current,
        high,
        ..Default::default()
    })
}

#[cfg(test)]
pub(crate) mod tests;
