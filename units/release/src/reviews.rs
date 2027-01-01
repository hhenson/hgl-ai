//! Which landings are reviewed (hgl-ai#4352): one row for each landing of a released
//! repository, keyed by pull request and, for repeated numbers, merge commit. It keeps the
//! lander's events, receipts and the issue filed for a missing review. A landing with
//! no pull request has a row by its commit, for that issue alone. The hub keeps events for 14
//! days, and a release can be older, so the rows are written as the events come. No other unit
//! reads them. The request to the coordinator for the review is [`request`]'s (hgl-ai#4639).
//! A row that cannot be read whole is no evidence of anything: the operator replaces it
//! ([`renew()`], hgl-ai#5029).

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
};

use anyhow::{Context as _, Result};
use hgl_ai_kit::{
    Hub, HubError, Message, Time,
    clock::{parse_stamp, utc_stamp},
    hub::{Revision, Seat, is_head, is_host},
    key_token,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    redact::{line, redact},
    revoked::Revoked,
    run::Change,
    sources::Landing,
    waits,
};

mod renew;
mod request;

pub use renew::{MAX_ID, Renew, Renewed, renew};
use request::Request;
pub use request::{Follow, follow};

const PREFIX: &str = "doc.release.landing.";
/// By the number of the issue that asks for a review: the row of its landing.
const ASKED: &str = "doc.release.asked.";

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
struct Row {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    landed: Option<Landed>,
    /// Every receipt, in the order of the events. A bridge can be revoked later, and then an
    /// earlier one counts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    verdicts: Vec<Receipt>,
    /// The landing has no second issue, whatever becomes of this one and of the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked: Option<Asked>,
    /// The issue is being filed, and no number of it is known yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    filing: Option<Filing>,
    /// The last closing of the issue, until it is opened again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closing: Option<Closing>,
    /// The coordinator's decisions that asked for a review for the issue, by their ids, and
    /// whether it has ended the issue's task since, and that review with it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    decisions: BTreeMap<String, bool>,
    /// The last request for the review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request: Option<Request>,
    /// The operator's request that put this row in the place of one that could not be read. What
    /// was known before is lost, so only a receipt for an issue that is filed since passes the
    /// landing, and never the lander's word, also where that comes again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    renewed: Option<String>,
}

/// Rows that cannot be read whole, each at its revision. Nothing in one counts, however sound
/// it looks, and trying again does not mend it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unread {
    pub rows: Vec<(String, Revision)>,
}

impl Unread {
    pub fn join(&mut self, other: Self) {
        for row in other.rows {
            if !self.rows.contains(&row) {
                self.rows.push(row);
            }
        }
    }
}

impl std::fmt::Display for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let rows = self.rows.iter().map(|(key, at)| format!("{key} at {at}"));
        let rows = rows.collect::<Vec<_>>().join(", ");
        write!(f, "what is known of a landing cannot be read: {rows}")
    }
}

impl std::error::Error for Unread {}

/// The issue of a landing as it was first asked of the forge adaptor. Its reply can be lost
/// and the run withdrawn: another run then has to make the same write, not a second issue.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Filing {
    pub commit: String,
    pub issue: waits::Asked,
    /// When the run that asked first had started.
    pub first: String,
}

/// The issue of this unit that asks for the review of a landing.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Asked {
    commit: String,
    issue: u64,
    /// The head that landed, where a receipt can name one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Closing {
    /// The forge's time, which tells one closing from another.
    at: String,
    /// Its place among the events.
    seq: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Landed {
    /// Its place among the events.
    seq: u64,
    /// The merge, which is the landing on `main`.
    commit: String,
    /// `main` before it, where the lander knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base: Option<String>,
    head: String,
    /// The task, which is the one issue that a landing by the lander closes.
    issue: Option<u64>,
    /// It landed on its review, or by rules that ask for none.
    reviewed: bool,
    /// The lander merged it. Of another's merge it is not known what it closed.
    ours: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Receipt {
    /// Its place among the events: the newest counts, in whatever order they come.
    seq: u64,
    head: String,
    issue: u64,
    clean: bool,
    /// The bridge that sent it.
    by: String,
    /// The request that it answers, by a checkout that holds. A clean one always has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkout: Option<u64>,
    at: String,
    /// What it found, for the issue that asked for it, until that is written there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    words: Option<String>,
    /// The forge declined to write that, so it is not there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    declined: bool,
}

/// The review of a landing: the one that it landed on, or else the newest receipt for its head
/// and for the issue that asks for it. That issue is filed after the landing, so no receipt
/// from before counts (the ruling of 24 December on hgl-ai#4524).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Review {
    Clean,
    /// It found something in this head, and stands at this place among the events.
    Findings(String, u64),
    /// There is none for this head.
    Missing(String),
    /// No receipt can name what landed.
    Never,
}

/// What the row of a landing says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reviewed {
    pub review: Review,
    /// The issue that asks for it.
    pub issue: Option<u64>,
    /// The lander has said what the landing was, or never will: it has no pull request, or its
    /// row was replaced, and the word is lost with the old one.
    pub heard: bool,
}

impl Row {
    fn commit(&self) -> Option<&str> {
        self.asked
            .as_ref()
            .map(|a| a.commit.as_str())
            .or_else(|| self.filing.as_ref().map(|f| f.commit.as_str()))
            .or_else(|| self.landed.as_ref().map(|l| l.commit.as_str()))
    }

    fn issue(&self, commit: &str) -> Option<u64> {
        let asked = self.asked.as_ref();
        Some(asked.filter(|a| a.commit == commit)?.issue)
    }

    /// The head that landed. Without the lander's word, as of a landing from before the unit
    /// kept these rows, the merge itself has it.
    fn head(&self, commit: &str, second: Option<&String>) -> Option<String> {
        let landed = self.landed.as_ref().filter(|l| l.commit == commit);
        landed.map(|l| &l.head).or(second).cloned()
    }

    /// The receipts of the head that count, the oldest first, by the lander's rule. What a
    /// revoked bridge sent up to its place does not, nor does a copy that it sent again after
    /// that. Of two answers to one request the first stands, unless the second has findings.
    /// Findings that name no request are never taken for a copy: they can hold a release, and
    /// pass none.
    fn counted(&self, head: &str, revoked: &Revoked) -> Vec<&Receipt> {
        let (mut gone, mut first) = (BTreeSet::new(), BTreeMap::new());
        let mut counted = Vec::new();
        for receipt in self.verdicts.iter().filter(|r| r.head == head) {
            let covered = revoked.covers(&receipt.by, receipt.seq);
            if let Some(request) = receipt.checkout {
                if gone.contains(&(&receipt.by, request)) {
                    continue;
                }
                if covered {
                    gone.insert((&receipt.by, request));
                } else if let Some(clean) = first.insert(request, receipt.clean)
                    && (receipt.clean || !clean)
                {
                    first.insert(request, clean);
                    continue;
                }
            }
            if !covered {
                counted.push(receipt);
            }
        }
        counted
    }

    fn review(&self, commit: &str, second: Option<&String>, revoked: &Revoked) -> Review {
        let landed = self.landed.as_ref();
        let by_word = self.renewed.is_none();
        if by_word && landed.is_some_and(|l| l.commit == commit && l.reviewed) {
            return Review::Clean;
        }
        let Some(head) = self.head(commit, second) else {
            return Review::Never;
        };
        let issue = self.issue(commit);
        let mut counted = self.counted(&head, revoked).into_iter();
        match counted.rfind(|r| Some(r.issue) == issue) {
            None => Review::Missing(head),
            Some(receipt) if receipt.clean => Review::Clean,
            Some(receipt) => Review::Findings(head, receipt.seq),
        }
    }
}

fn asked_prefix(repo: &str) -> Result<String> {
    let repo = key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("{ASKED}{repo}."))
}

fn asked_key(repo: &str, issue: u64) -> Result<String> {
    Ok(format!("{}{issue}", asked_prefix(repo)?))
}

fn prefix(repo: &str) -> Result<String> {
    let repo = key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("{PREFIX}{repo}."))
}

fn key(repo: &str, row: impl std::fmt::Display) -> Result<String> {
    Ok(format!("{}{row}", prefix(repo)?))
}

/// What the operator names a row by: the last part of its document's name, which is the pull
/// request's number or the commit.
pub fn name_of(key: &str) -> &str {
    key.rsplit('.').next().unwrap_or(key)
}

/// The row of a landing.
struct Found {
    key: String,
    /// As it is to begin, where there is none.
    row: Arc<Row>,
    /// `None`: there is none yet.
    revision: Option<Revision>,
}

impl Found {
    fn new(key: String, saved: Option<Saved>) -> Self {
        let (row, revision) = saved.unzip();
        Self {
            key,
            row: row.unwrap_or_default(),
            revision,
        }
    }
}

/// Keep the original PR row, including receipts from before the landing. Historical
/// subjects can repeat its number. Give each additional merge a row of its own, even
/// after the first row is pruned.
async fn select(rows: &Rows<'_>, pr: Option<u64>, commit: &str) -> Result<Found> {
    let repo = rows.repo;
    let Some(pr) = pr else {
        let name = key(repo, commit)?;
        let saved = rows.read(&name).await?;
        return Ok(Found::new(name, saved));
    };
    let primary = key(repo, pr)?;
    let separate = format!("{primary}.{commit}");
    if let Some(saved) = rows.read(&separate).await? {
        return Ok(Found::new(separate, Some(saved)));
    }
    let saved = rows.read(&primary).await?;
    if let Some((row, _)) = &saved
        && row.commit().is_some_and(|other| other != commit)
    {
        // The row that was lost can have been this landing's, and another merge took its place.
        let row = Row {
            renewed: row.renewed.clone(),
            ..Row::default()
        };
        return Ok(Found {
            key: separate,
            row: Arc::new(row),
            revision: None,
        });
    }
    Ok(Found::new(primary, saved))
}

async fn read(hub: &dyn Hub, key: &str) -> Result<Option<(Row, Revision)>> {
    let Some(doc) = hub.doc_get(key).await? else {
        return Ok(None);
    };
    match serde_json::from_value(doc.value) {
        Ok(row) => Ok(Some((row, doc.revision))),
        Err(e) => Err(no_row(key, doc.revision, &e.to_string())),
    }
}

type Saved = (Arc<Row>, Revision);

/// A row of the held copy, or why it is none.
type Kept = Result<Arc<Row>, String>;

/// The rows of one repository, as one pass over its landings reads them.
pub struct Rows<'a> {
    hub: &'a dyn Hub,
    repo: &'a str,
    /// All of them, by their keys. `None`: each is asked of the hub.
    copy: Option<BTreeMap<String, (Kept, Revision)>>,
}

impl<'a> Rows<'a> {
    /// Each row as the hub has it when it is read: for who writes one.
    pub fn direct(hub: &'a dyn Hub, repo: &'a str) -> Self {
        let copy = None;
        Self { hub, repo, copy }
    }

    async fn read(&self, key: &str) -> Result<Option<Saved>> {
        let Some(copy) = &self.copy else {
            let saved = read(self.hub, key).await?;
            return Ok(saved.map(|(row, revision)| (Arc::new(row), revision)));
        };
        match copy.get(key) {
            None => Ok(None),
            Some((Ok(row), revision)) => Ok(Some((row.clone(), *revision))),
            Some((Err(why), revision)) => Err(no_row(key, *revision, why)),
        }
    }
}

/// The held copies of the rows, by repository. The first read of one reads every row at once, and
/// each later one only what was written since.
#[derive(Default)]
pub struct Copies(Mutex<BTreeMap<String, Arc<hgl_ai_kit::Held>>>);

impl Copies {
    /// The rows with all that the hub has now. A copy is whole or none: where one document of the
    /// repository cannot be given, as one that is no JSON, each row is read by itself, so that it
    /// holds up its own landing alone.
    pub async fn rows<'a>(&self, hub: &'a dyn Hub, repo: &'a str) -> Result<Rows<'a>> {
        let prefix = prefix(repo)?;
        let held = || self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let known = held().get(repo).cloned();
        let docs = async {
            let copy = match known {
                Some(copy) => copy,
                None => {
                    let copy = Arc::new(hub.doc_hold(&prefix).await?);
                    held().insert(repo.to_owned(), copy.clone());
                    copy
                }
            };
            copy.newest().await
        };
        let docs = match docs.await {
            Ok(docs) => docs,
            Err(HubError::Invalid(why)) => {
                tracing::warn!(%repo, why = %line(&why), "each row of a landing is read by itself");
                return Ok(Rows::direct(hub, repo));
            }
            Err(e) => return Err(e.into()),
        };
        let mut copy = BTreeMap::new();
        for (key, doc) in docs.iter() {
            let row = Row::deserialize(&doc.value).map(Arc::new);
            let row = row.map_err(|e| e.to_string());
            copy.insert(key.clone(), (row, doc.revision));
        }
        let copy = Some(copy);
        Ok(Rows { hub, repo, copy })
    }
}

fn no_row(key: &str, revision: Revision, why: &str) -> anyhow::Error {
    tracing::warn!(%key, why = %line(why), "it is no row");
    let rows = vec![(key.to_owned(), revision)];
    Unread { rows }.into()
}

/// Those of the rows of these landings that cannot be read.
pub async fn unread(rows: &Rows<'_>, landings: &[(Option<u64>, &str)]) -> Result<Unread> {
    let mut all = Unread::default();
    for (pr, commit) in landings {
        if let Err(e) = select(rows, *pr, commit).await {
            all.join(e.downcast()?);
        }
    }
    Ok(all)
}

/// A landing event or a filing can be the first to claim a PR row. Check ownership
/// on the revision we write, and choose again if another landing got there first.
async fn claim<T>(
    hub: &dyn Hub,
    repo: &str,
    pr: Option<u64>,
    commit: &str,
    with: impl Fn(&mut Row) -> T,
) -> Result<T> {
    loop {
        let Found {
            key,
            row: old,
            revision,
        } = select(&Rows::direct(hub, repo), pr, commit).await?;
        let mut row = Row::clone(&old);
        if row.commit().is_some_and(|other| other != commit) {
            anyhow::bail!("{key} belongs to another landing");
        }
        let result = with(&mut row);
        let saved = match revision {
            None => hub.doc_create(&key, json!(row)).await,
            Some(_) if *old == row => return Ok(result),
            Some(rev) => hub.doc_update(&key, json!(row), rev).await,
        };
        match saved {
            Ok(_) => return Ok(result),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Change a row by its revision. Another writer's change is an error, and the event comes
/// again.
async fn change(hub: &dyn Hub, key: String, with: impl FnOnce(&mut Row)) -> Result<()> {
    let (old, revision) = read(hub, &key).await?.unzip();
    let mut row = old.clone().unwrap_or_default();
    with(&mut row);
    match revision {
        None => hub.doc_create(&key, json!(row)).await?,
        Some(_) if old.as_ref() == Some(&row) => return Ok(()),
        Some(revision) => hub.doc_update(&key, json!(row), revision).await?,
    };
    Ok(())
}

/// Keep a landing. The event has been checked against its contract and is the lander's.
pub async fn landed(hub: &dyn Hub, msg: &Message) -> Result<()> {
    let Some(about) = &msg.env.about else {
        return Ok(());
    };
    let (Some(repo), Some(pr), Some(head)) = (&about.repo, about.pr, &about.head) else {
        return Ok(());
    };
    let body = &msg.body;
    let mark = body["mark"].as_str().unwrap_or("rules");
    // An override names each prerequisite that did not hold. Where these two did, it landed
    // on its review all the same.
    let open = |line: &Value| line["name"] == "receipt" || line["name"] == "findings";
    let unmet = body["override"]["unmet"].as_array();
    let commit = body["merge"]["merge_commit"].as_str().unwrap_or_default();
    let landed = Landed {
        seq: msg.place.seq,
        commit: commit.to_owned(),
        base: body["merge"]["previous_main"].as_str().map(str::to_owned),
        head: head.clone(),
        issue: about.issue,
        reviewed: match mark {
            // Also where the settings ask for no review of it.
            "rules" => true,
            "override" => unmet.is_some_and(|unmet| !unmet.iter().any(open)),
            _ => false,
        },
        ours: matches!(mark, "rules" | "override"),
    };
    claim(hub, repo, Some(pr), commit, |row| {
        row.landed = Some(landed.clone());
    })
    .await
}

/// Keep what is to be filed for a landing, before it is asked. What an earlier try kept stays:
/// that one is to be asked. The key for a row that was replaced is its own, so the forge adaptor
/// cannot answer with the issue from before. It is short: a key has at most 128 characters.
pub async fn filing(hub: &dyn Hub, repo: &str, pr: Option<u64>, new: Filing) -> Result<Filing> {
    claim(hub, repo, pr, &new.commit, |row| {
        let renewed = row.renewed.clone();
        let first = || {
            let mut new = new.clone();
            if let Some(id) = &renewed {
                let commit = new.commit.get(..12).unwrap_or(&new.commit);
                new.issue.key = format!("review:{commit}:{id}");
            }
            new
        };
        row.filing.get_or_insert_with(first).clone()
    })
    .await
}

/// Keep the issue that asks for the review of a landing, and the head that it names.
pub async fn asked(
    hub: &dyn Hub,
    repo: &str,
    pr: Option<u64>,
    (commit, head): (&str, Option<&String>),
    issue: u64,
) -> Result<()> {
    let Found { key, row, revision } = select(&Rows::direct(hub, repo), pr, commit).await?;
    let mut row = Arc::unwrap_or_clone(row);
    let revision = revision.context("the landing has no filing")?;
    anyhow::ensure!(row.commit() == Some(commit), "another landing owns {key}");
    let of = asked_key(repo, issue)?;
    if let Some(doc) = hub.doc_get(&of).await? {
        anyhow::ensure!(doc.value["row"] == key, "another landing owns {of}");
    } else {
        hub.doc_create(&of, json!({ "row": key })).await?;
    }
    if let Some(asked) = row.asked {
        anyhow::ensure!(asked.issue == issue, "{key} already has an issue");
        return Ok(());
    }
    row.asked = Some(Asked {
        commit: commit.to_owned(),
        issue,
        head: head.cloned(),
    });
    row.filing = None;
    hub.doc_update(&key, json!(row), revision).await?;
    Ok(())
}

/// Keep that the issue of a review was closed at the forge's time `closed_at`, by the event at
/// the place `seq`, or with no time that it was opened again. Whether it is one of a review.
pub async fn closing(
    hub: &dyn Hub,
    repo: &str,
    issue: u64,
    closed_at: Option<&str>,
    seq: u64,
) -> Result<bool> {
    let Some(of) = hub.doc_get(&asked_key(repo, issue)?).await? else {
        return Ok(false);
    };
    let key = of.value["row"].as_str().context("it names no row")?;
    let at = closed_at.map(str::to_owned);
    change(hub, key.to_owned(), |row| {
        // The same closing told again stays at its place.
        if row.closing.as_ref().map(|c| &c.at) != at.as_ref() {
            row.closing = at.map(|at| Closing { at, seq });
        }
    })
    .await?;
    Ok(true)
}

/// Keep that the coordinator asked for a review for the issue of one, or that it ended the
/// issue's task. Whether it ended one. A closing alone ends no review for sure: the coordinator
/// can hear of it at any time later than this unit. Its own events have the order in which it
/// acted, and a review that it asked for after the end is not over.
pub async fn decided(hub: &dyn Hub, msg: &Message) -> Result<bool> {
    let about = msg.env.about.as_ref();
    let about = about.and_then(|about| Some((about.repo.as_deref()?, about.issue?)));
    let action = msg.body["action"].as_str();
    let ends = matches!(action, Some("closed" | "landed"));
    let Some((repo, issue)) = about.filter(|_| ends || action == Some("review")) else {
        return Ok(false);
    };
    if msg.body["state"] != "applied" {
        return Ok(false);
    }
    let Some(of) = hub.doc_get(&asked_key(repo, issue)?).await? else {
        return Ok(false);
    };
    let key = of.value["row"].as_str().context("it names no row")?;
    change(hub, key.to_owned(), |row| match ends {
        true => row.decisions.values_mut().for_each(|over| *over = true),
        // One that is told again stays as it is.
        false => {
            row.decisions.entry(msg.env.id.clone()).or_default();
        }
    })
    .await?;
    Ok(ends)
}

/// Keep a receipt that a bridge took from a reviewer, for a task. Any other says nothing. Of
/// what it found, at most `most` characters are kept.
pub async fn receipt(hub: &dyn Hub, msg: &Message, most: usize) -> Result<()> {
    let (env, body) = (&msg.env, &msg.body);
    let Some(about) = &env.about else {
        return Ok(());
    };
    let (Some(repo), Some(pr), Some(head)) = (&about.repo, about.pr, &about.head) else {
        return Ok(());
    };
    let Some(issue) = about.issue else {
        return Ok(());
    };
    let by_bridge = env.sender.strip_prefix("bridge.").is_some_and(is_host);
    let own = env.from_seat().is_some_and(|seat| {
        let reviews = matches!(&seat, Seat::Worker { role, repo: of, .. }
            if (role == "review" || role.starts_with("review-")) && of == repo);
        let named = serde_json::from_value::<Seat>(body["reviewer"].clone());
        reviews && named.is_ok_and(|named| named == seat)
    });
    let same = body["repo"] == **repo && body["pr"] == pr && body["head"] == **head;
    if !(by_bridge && own && same && env.role.as_deref() == Some("reviewer")) {
        tracing::warn!(id = %env.id, "a receipt that is no reviewer's own is not counted");
        return Ok(());
    }
    let clean = body["verdict"] == "clean";
    let checkout = checkout(msg, issue);
    if clean && checkout.is_none() {
        tracing::warn!(id = %env.id, "a clean receipt with no checkout that holds is not counted");
        return Ok(());
    }
    let mut new = Receipt {
        seq: msg.place.seq,
        head: head.clone(),
        issue,
        clean,
        by: env.sender.clone(),
        checkout,
        at: utc_stamp(env.time),
        words: None,
        declined: false,
    };
    let primary = key(repo, pr)?;
    let index = hub.doc_get(&asked_key(repo, issue)?).await?;
    let indexed = index.as_ref().and_then(|doc| doc.value["row"].as_str());
    let prefix = format!("{primary}.");
    let separate = indexed.filter(|k| k.strip_prefix(&prefix).is_some_and(is_head));
    let target = separate.map_or(primary, str::to_owned);
    change(hub, target, |row| {
        let at = row.verdicts.partition_point(|old| old.seq < new.seq);
        if row.verdicts.get(at).is_some_and(|old| old.seq == new.seq) {
            return;
        }
        if !clean && row.asked.as_ref().is_some_and(|a| a.issue == issue) {
            new.words = Some(words(pr, head, body, most));
        }
        row.verdicts.insert(at, new);
    })
    .await
}

/// The request that a reviewer's own receipt answers, where all holds that the lander asks of
/// one. Without it a copy that a bridge sends again could not be told from a new answer.
fn checkout(msg: &Message, issue: u64) -> Option<u64> {
    let (env, body) = (&msg.env, &msg.body);
    let of_task = matches!(env.from_seat(), Some(Seat::Worker { issue: of, .. }) if of == issue);
    let model = env.account.as_ref().and(env.model.as_ref());
    let model = model.is_some_and(|model| !model.trim().is_empty() && body["model"] == **model);
    let identity = json!(["reviewer", body["family"], body["model"]]);
    let identity = body.get("receipt_identity").is_none_or(|i| *i == identity);
    let evidence = body["evidence"].as_str();
    let evidence = evidence.is_some_and(|said| !said.trim().is_empty());
    let (main, checkout) = (&body["main"], body.get("receipt_checkout")?);
    let base = checkout["base"].as_str();
    let base = base.is_some_and(|base| !base.is_empty() && (!is_head(base) || main == base));
    let holds = of_task && model && identity && evidence && base && checkout["main"] == *main;
    let request = checkout["request"].as_u64();
    request.filter(|request| holds && *request > 0)
}

/// What a review found, for the issue that asked for it. Another's text stands in a code
/// block: there it mentions nobody and is no markup.
fn words(pr: u64, head: &str, body: &Value, most: usize) -> String {
    let word = |key: &str| body[key].as_str().unwrap_or_default();
    let mut said = word("evidence").to_owned();
    let rules = body["findings"].as_array().into_iter().flatten();
    for rule in rules.filter_map(|finding| finding["rule"].as_str()) {
        said = format!("{said}\n- {rule}");
    }
    if !word("limitations").is_empty() {
        said = format!("{said}\n\nLimitations: {}", word("limitations"));
    }
    let safe = redact(&said);
    let mut said: String = safe.trim().chars().take(most).collect();
    if said.len() < safe.trim().len() {
        said.push_str("\n[cut here]");
    }
    let ticks = said.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(ticks.max(2) + 1);
    let model = redact(word("model")).replace(['`', '\n', '\r'], " ");
    format!(
        "The review of #{pr} at {head}, which has landed, has findings. The forge adaptor writes \
         the whole receipt on #{pr}.\n\nThis issue needs an author now. Land the change that \
         mends them, reviewed as any other, with this issue as its task: the two together stand \
         for a clean receipt.\n\nWhere there is nothing to mend, say why here, take off the label \
         that gives this issue to an author, and close it. Once `hgl-ai release status` says \
         that it has to be opened again, open it: the unit then asks for one more review, with \
         these findings and the closing.\n\n\
         From `{model}`:\n\n{fence}text\n{said}\n{fence}"
    )
}

/// The review of a landing of the pull request. One without a pull request can have none.
pub async fn review(
    rows: &Rows<'_>,
    pr: Option<u64>,
    landing: &Landing,
    revoked: &Revoked,
) -> Result<Reviewed> {
    let row = select(rows, pr, &landing.commit).await?.row;
    let landed = row.landed.as_ref();
    Ok(Reviewed {
        review: match pr {
            Some(_) => row.review(&landing.commit, landing.second.as_ref(), revoked),
            None => Review::Never,
        },
        issue: row.issue(&landing.commit),
        heard: pr.is_none()
            || row.renewed.is_some()
            || landed.is_some_and(|l| l.commit == landing.commit),
    })
}

/// Whether one of the landings mended what a review found: by the lander's word it closed
/// the issue of that review, after the receipt at the place `found`.
pub async fn mended(rows: &Rows<'_>, changes: &[Change], issue: u64, found: u64) -> Result<bool> {
    for change in changes {
        let Some(pr) = change.pr else { continue };
        let row = select(rows, Some(pr), &change.commit).await?.row;
        let landed = row.landed.as_ref();
        if landed
            .is_some_and(|l| l.commit == change.commit && l.issue == Some(issue) && l.seq > found)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether each of the landings that passed by a receipt still does. A bridge can have been
/// revoked since. One that landed on its review does not come to this.
pub async fn stand(rows: &Rows<'_>, changes: &[Change], revoked: &Revoked) -> Result<bool> {
    for change in changes {
        let Some(pr) = change.pr else { continue };
        let row = select(rows, Some(pr), &change.commit).await?.row;
        let Some(asked) = row.asked.as_ref().filter(|a| a.commit == change.commit) else {
            // One that was replaced has no review until its new issue has one.
            if row.renewed.is_some() {
                return Ok(false);
            }
            continue;
        };
        let stands = match row.review(&change.commit, asked.head.as_ref(), revoked) {
            Review::Clean => true,
            Review::Findings(_, at) => mended(rows, changes, asked.issue, at).await?,
            Review::Missing(_) | Review::Never => false,
        };
        if !stands {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether the landing `commit` closed the issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closed {
    Yes,
    No,
    /// Another than the lander merged it, and nothing says what that closed.
    Unknown,
    /// The lander has not said yet what it was.
    Unheard,
}

pub async fn closed(rows: &Rows<'_>, pr: Option<u64>, commit: &str, issue: u64) -> Result<Closed> {
    let Some(pr) = pr else {
        return Ok(Closed::Unknown);
    };
    let row = select(rows, Some(pr), commit).await?.row;
    Ok(match row.landed.as_ref().filter(|l| l.commit == commit) {
        None => Closed::Unheard,
        Some(l) if l.issue == Some(issue) => Closed::Yes,
        Some(l) if l.ours => Closed::No,
        Some(_) => Closed::Unknown,
    })
}

/// Whether the repository has a row at all.
pub async fn any(hub: &dyn Hub, repo: &str) -> Result<bool> {
    Ok(!hub.doc_keys(&prefix(repo)?).await?.is_empty())
}

/// Take away the rows that no later release needs: of the landings that are `out`, and of
/// what has not landed and got no receipt since `before`. One that cannot be read stays, for the
/// operator. So does one that was replaced, while its landing is not known to be out: without it
/// the lander's word would count again.
pub async fn prune(hub: &dyn Hub, repo: &str, out: &BTreeSet<&str>, before: Time) -> Result<()> {
    for key in hub.doc_keys(&prefix(repo)?).await? {
        let (row, revision) = match read(hub, &key).await {
            Ok(Some(saved)) => saved,
            Ok(None) => continue,
            Err(e) => {
                let unread: Unread = e.downcast()?;
                tracing::warn!(%repo, why = %unread, "a row is left");
                continue;
            }
        };
        let old = |r: &Receipt| parse_stamp(&r.at).is_none_or(|at| at < before);
        let landed = row.landed.as_ref().map(|landed| &landed.commit);
        let asked = row.asked.as_ref().map(|asked| &asked.commit);
        let filing = row.filing.as_ref().map(|filing| &filing.commit);
        let gone = match landed.or(asked).or(filing) {
            Some(commit) => out.contains(commit.as_str()),
            None if row.renewed.is_some() => out.contains(name_of(&key)),
            None => row.verdicts.iter().all(old),
        };
        if gone {
            if let Some(asked) = &row.asked {
                let of = asked_key(repo, asked.issue)?;
                if let Some(doc) = hub.doc_get(&of).await? {
                    hub.doc_delete(&of, doc.revision).await?;
                }
            }
            hub.doc_delete(&key, revision).await?;
        }
    }
    Ok(())
}
