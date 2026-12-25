//! Which landings are reviewed (hgl-ai#4352): one row for each pull request of a released
//! repository, `doc.release.landing.<repo>.<pr>`, from the lander's events, the reviewers'
//! receipts, and the issue that this unit files for a landing without a review. A landing with
//! no pull request has a row by its commit, for that issue alone. The hub keeps events for 14
//! days, and a release can be older, so the rows are written as the events come. No other unit
//! reads them. The request to the coordinator for the review is [`request`]'s (hgl-ai#4639).

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result};
use hgl_ai_kit::{
    Hub, Message, Time,
    clock::{parse_stamp, utc_stamp},
    hub::{Revision, Seat, is_head, is_host},
    key_token,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    cut::headline,
    redact::redact,
    revoked::Revoked,
    run::Change,
    sources::{Landing, wrong},
    waits,
};

mod request;

use request::Request;
pub use request::{Follow, follow};

const PREFIX: &str = "doc.release.landing.";
/// By the number of the issue that asks for a review: the row of its landing.
const ASKED: &str = "doc.release.asked.";
/// In a row that cannot be read: the receipts that came for it since.
const MISSED: &str = "missed";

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
}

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
    /// From before its row was mended. It counts for nothing, and only tells a copy of itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    old: bool,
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
    /// The lander has said what the landing was, or never will: it has no pull request.
    pub heard: bool,
}

impl Row {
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
        // The head of an old one can be lost, and a request is for one head.
        for receipt in self.verdicts.iter().filter(|r| r.old || r.head == head) {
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
            if !covered && !receipt.old {
                counted.push(receipt);
            }
        }
        counted
    }

    fn review(&self, commit: &str, second: Option<&String>, revoked: &Revoked) -> Review {
        let landed = self.landed.as_ref();
        if landed.is_some_and(|l| l.commit == commit && l.reviewed) {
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

/// The key of the row of a landing.
fn key_of(repo: &str, pr: Option<u64>, commit: &str) -> Result<String> {
    match pr {
        Some(pr) => key(repo, pr),
        None => key(repo, commit),
    }
}

async fn read(hub: &dyn Hub, key: &str) -> Result<Option<(Row, Revision)>> {
    let Some(doc) = hub.doc_get(key).await? else {
        return Ok(None);
    };
    let row = serde_json::from_value(doc.value)
        .map_err(|_| wrong(format!("{key}, what is known of a landing, cannot be read")))?;
    Ok(Some((row, doc.revision)))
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
    change(hub, key(repo, pr)?, |row| row.landed = Some(landed)).await
}

/// Keep what is to be filed for a landing, before it is asked. What an earlier try kept stays:
/// that one is to be asked.
pub async fn filing(hub: &dyn Hub, repo: &str, pr: Option<u64>, new: Filing) -> Result<Filing> {
    let key = key_of(repo, pr, &new.commit)?;
    let kept = read(hub, &key).await?.and_then(|(row, _)| row.filing);
    if let Some(kept) = kept.filter(|kept| kept.commit == new.commit) {
        return Ok(kept);
    }
    change(hub, key, |row| row.filing = Some(new.clone())).await?;
    Ok(new)
}

/// Keep the issue that asks for the review of a landing, and the head that it names.
pub async fn asked(
    hub: &dyn Hub,
    repo: &str,
    pr: Option<u64>,
    (commit, head): (&str, Option<&String>),
    issue: u64,
) -> Result<()> {
    let (commit, head) = (commit.to_owned(), head.cloned());
    let key = key_of(repo, pr, &commit)?;
    let of = asked_key(repo, issue)?;
    if hub.doc_get(&of).await?.is_none() {
        hub.doc_create(&of, json!({ "row": key })).await?;
    }
    change(hub, key, |row| {
        let asked = Asked {
            commit,
            issue,
            head,
        };
        (row.asked, row.filing) = (Some(asked), None);
    })
    .await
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
        old: false,
    };
    let key = key(repo, pr)?;
    if missed(hub, &key, &new).await? {
        return Ok(());
    }
    change(hub, key, |row| {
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

/// Keep a receipt beside what is in a row that cannot be read, for [`Row::rest`]. The row stays
/// as unreadable as it is. Whether it is such a row.
async fn missed(hub: &dyn Hub, key: &str, new: &Receipt) -> Result<bool> {
    let Some(doc) = hub.doc_get(key).await? else {
        return Ok(false);
    };
    if serde_json::from_value::<Row>(doc.value.clone()).is_ok() {
        return Ok(false);
    }
    let mut raw = match doc.value.is_object() {
        true => doc.value,
        false => json!({ "verdicts": 0 }),
    };
    let mut all = raw[MISSED].as_array().cloned().unwrap_or_default();
    if !all.iter().any(|old| old["seq"] == new.seq) {
        tracing::warn!(%key, seq = new.seq, "its row cannot be read, so the receipt does not count");
        all.push(json!(new));
        raw[MISSED] = json!(all);
        hub.doc_update(key, raw, doc.revision).await?;
    }
    Ok(true)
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
    hub: &dyn Hub,
    repo: &str,
    pr: Option<u64>,
    landing: &Landing,
    revoked: &Revoked,
) -> Result<Reviewed> {
    let row = read(hub, &key_of(repo, pr, &landing.commit)?).await?;
    let row = row.map(|(row, _)| row).unwrap_or_default();
    let landed = row.landed.as_ref();
    Ok(Reviewed {
        review: match pr {
            Some(_) => row.review(&landing.commit, landing.second.as_ref(), revoked),
            None => Review::Never,
        },
        issue: row.issue(&landing.commit),
        heard: pr.is_none() || landed.is_some_and(|l| l.commit == landing.commit),
    })
}

/// Whether one of the landings mended what a review found: by the lander's word it closed
/// the issue of that review, after the receipt at the place `found`.
pub async fn mended(
    hub: &dyn Hub,
    repo: &str,
    changes: &[Change],
    issue: u64,
    found: u64,
) -> Result<bool> {
    for change in changes {
        let Some(pr) = change.pr else { continue };
        let row = read(hub, &key(repo, pr)?).await?;
        let landed = row.and_then(|(row, _)| row.landed);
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
pub async fn stand(
    hub: &dyn Hub,
    repo: &str,
    changes: &[Change],
    revoked: &Revoked,
) -> Result<bool> {
    for change in changes {
        let Some(pr) = change.pr else { continue };
        let Some((row, _)) = read(hub, &key(repo, pr)?).await? else {
            continue;
        };
        let Some(asked) = row.asked.as_ref().filter(|a| a.commit == change.commit) else {
            continue;
        };
        let stands = match row.review(&change.commit, asked.head.as_ref(), revoked) {
            Review::Clean => true,
            Review::Findings(_, at) => mended(hub, repo, changes, asked.issue, at).await?,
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

pub async fn closed(
    hub: &dyn Hub,
    repo: &str,
    pr: Option<u64>,
    commit: &str,
    issue: u64,
) -> Result<Closed> {
    let Some(pr) = pr else {
        return Ok(Closed::Unknown);
    };
    let row = read(hub, &key(repo, pr)?).await?;
    let landed = row.and_then(|(row, _)| row.landed);
    Ok(match landed.filter(|l| l.commit == commit) {
        None => Closed::Unheard,
        Some(l) if l.issue == Some(issue) => Closed::Yes,
        Some(l) if l.ours => Closed::No,
        Some(_) => Closed::Unknown,
    })
}

/// Mend the rows that cannot be read, before a new run. What can be read of one is kept: above
/// all the issue that asks for its review, since a landing has no second one. A landing
/// without its receipts counts as one without a review, so nothing passes by this: it is asked
/// for again. `line`: the landings of `main`.
pub async fn clear(hub: &dyn Hub, repo: &str, line: &[Landing]) -> Result<()> {
    let prefix = prefix(repo)?;
    for key in hub.doc_keys(&prefix).await? {
        let Some(doc) = hub.doc_get(&key).await? else {
            continue;
        };
        if serde_json::from_value::<Row>(doc.value.clone()).is_ok() {
            continue;
        }
        let mut row = Row::rest(&doc.value);
        let of = landing_of(line, &key[prefix.len()..]);
        row.asked = issue_of(hub, repo, &key, &doc.value["asked"], (&row, of)).await?;
        if row.asked.is_some() {
            row.filing = None;
        }
        match row == Row::default() {
            true => {
                tracing::warn!(%key, "it cannot be read, and is taken away");
                hub.doc_delete(&key, doc.revision).await?;
            }
            false => {
                tracing::warn!(%key, "it cannot be read, and what can be is kept");
                hub.doc_update(&key, json!(row), doc.revision).await?;
            }
        }
    }
    Ok(())
}

/// The landing whose row has this name: its pull request, or else its commit.
fn landing_of<'a>(line: &'a [Landing], row: &str) -> Option<&'a Landing> {
    let pr = row.parse::<u64>().ok();
    line.iter().rfind(|landing| match pr {
        Some(_) => headline(&landing.subject).1 == pr,
        None => landing.commit == row,
    })
}

impl Row {
    /// What can be read of a row that as a whole cannot, but for its issue. No receipt counts any
    /// more, and no request waits for one: a later one with findings can be lost, and an older
    /// clean one would pass the landing. Each still tells a copy of itself, which a bridge can
    /// send again, also after it was revoked.
    fn rest(raw: &Value) -> Self {
        fn part<T: serde::de::DeserializeOwned>(raw: &Value) -> Option<T> {
            serde_json::from_value(raw.clone()).ok()
        }
        let lists = [&raw["verdicts"], &raw[MISSED]].map(Value::as_array);
        let lists = lists.into_iter().flatten().flatten();
        let mut verdicts: Vec<_> = lists.map(Receipt::rest).collect();
        verdicts.sort_by_key(|receipt| receipt.seq);
        let landed = part(&raw["landed"]);
        Self {
            landed: landed.filter(|l: &Landed| is_head(&l.commit) && is_head(&l.head)),
            verdicts,
            filing: part(&raw["filing"]),
            closing: part(&raw["closing"]),
            ..Self::default()
        }
    }
}

impl Receipt {
    /// What tells a copy of a receipt, by what can be read of it: the request, the bridge and
    /// the place. One whose place is lost is taken for older than any revocation.
    fn rest(raw: &Value) -> Self {
        let text = |key: &str| raw[key].as_str().unwrap_or_default().to_owned();
        Self {
            seq: raw["seq"].as_u64().unwrap_or_default(),
            head: text("head"),
            issue: raw["issue"].as_u64().unwrap_or_default(),
            clean: raw["clean"].as_bool().unwrap_or(true),
            by: text("by"),
            checkout: raw["checkout"].as_u64(),
            at: text("at"),
            words: None,
            declined: false,
            old: true,
        }
    }
}

/// The issue that asks for the review of a landing whose row cannot be read, by the document
/// that sends the issue's events to the row. What is left in the row, `raw`, only says which of
/// several: a receipt for any other task must not pass the landing. The commit and the head are
/// those of the landing on `main`, or else what the row has of them.
/// `None`: it is not known for sure, and another is filed. Those documents then are as the row.
async fn issue_of(
    hub: &dyn Hub,
    repo: &str,
    key: &str,
    raw: &Value,
    (row, of): (&Row, Option<&Landing>),
) -> Result<Option<Asked>> {
    let mut own = Vec::new();
    let prefix = asked_prefix(repo)?;
    for name in hub.doc_keys(&prefix).await? {
        if let Ok(issue) = name[prefix.len()..].parse::<u64>()
            && let Some(doc) = hub.doc_get(&name).await?
            && doc.value["row"] == key
        {
            own.push((issue, name, doc.revision));
        }
    }
    let issue = match own[..] {
        [(issue, ..)] => Some(issue),
        _ => raw["issue"].as_u64(),
    };
    let issue = issue.filter(|issue| own.iter().any(|(own, ..)| own == issue));
    let word = |key: &str| raw[key].as_str().filter(|word| is_head(word));
    let landed = row.landed.as_ref();
    let filing = row.filing.as_ref().map(|filing| filing.commit.as_str());
    let commit = of
        .map(|landing| landing.commit.as_str())
        .or(landed.map(|landed| landed.commit.as_str()))
        .or(filing.filter(|commit| is_head(commit)))
        .or(word("commit"));
    let asked = issue.zip(commit).map(|(issue, commit)| {
        let landed = landed.filter(|landed| landed.commit == commit);
        let second = of.and_then(|landing| landing.second.as_deref());
        let own = word("head").filter(|_| raw["commit"] == commit);
        let head = landed.map(|landed| landed.head.as_str());
        Asked {
            commit: commit.to_owned(),
            issue,
            head: head.or(second).or(own).map(str::to_owned),
        }
    });
    let kept = asked.as_ref().map(|asked| asked.issue);
    for (_, name, revision) in own.iter().filter(|(issue, ..)| Some(*issue) != kept) {
        hub.doc_delete(name, *revision).await?;
    }
    Ok(asked)
}

/// Take away the rows that no later release needs: of the landings that are `out`, and of
/// what has not landed and got no receipt since `before`.
pub async fn prune(hub: &dyn Hub, repo: &str, out: &BTreeSet<&str>, before: Time) -> Result<()> {
    for key in hub.doc_keys(&prefix(repo)?).await? {
        let Some((row, revision)) = read(hub, &key).await? else {
            continue;
        };
        let old = |r: &Receipt| parse_stamp(&r.at).is_none_or(|at| at < before);
        let landed = row.landed.as_ref().map(|landed| &landed.commit);
        let asked = row.asked.as_ref().map(|asked| &asked.commit);
        let filing = row.filing.as_ref().map(|filing| &filing.commit);
        let gone = match landed.or(asked).or(filing) {
            Some(commit) => out.contains(commit.as_str()),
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
