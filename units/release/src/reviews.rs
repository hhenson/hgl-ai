//! Which landings are reviewed (hgl-ai#4352): one row for each pull request of a released
//! repository, `doc.release.landing.<repo>.<pr>`, from the lander's events, the reviewers'
//! receipts, and the issue that this unit files for a landing without a review. A landing with
//! no pull request has a row by its commit, for that issue alone. The hub keeps events for 14 days, and a release can be older, so
//! the rows are written as the events come. No other unit reads them.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result};
use hgl_ai_kit::{
    Hub, Message, Time,
    clock::{parse_stamp, utc_stamp},
    hub::{Revision, Seat, is_host},
    key_token,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{run::Change, sources::Landing, waits};

const PREFIX: &str = "doc.release.landing.";

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
struct Row {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    landed: Option<Landed>,
    /// The newest receipt of each head for each task, by [`of_task`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    receipts: BTreeMap<String, Receipt>,
    /// The landing has no second issue, whatever becomes of this one and of the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked: Option<Asked>,
    /// The issue is being filed, and no number of it is known yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    filing: Option<Filing>,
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
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Landed {
    /// Its place among the events.
    seq: u64,
    /// The merge, which is the landing on `main`.
    commit: String,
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
    clean: bool,
    at: String,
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

/// A receipt is for one head and one task.
fn of_task(head: &str, issue: u64) -> String {
    format!("{head} {issue}")
}

impl Row {
    fn issue(&self, landing: &Landing) -> Option<u64> {
        let asked = self.asked.as_ref();
        Some(asked.filter(|a| a.commit == landing.commit)?.issue)
    }

    fn review(&self, landing: &Landing) -> Review {
        let landed = self.landed.as_ref();
        let landed = landed.filter(|l| l.commit == landing.commit);
        if landed.is_some_and(|l| l.reviewed) {
            return Review::Clean;
        }
        // Without the lander's word, as of a landing from before the unit kept these rows,
        // the merge itself has the head.
        let head = landed.map(|l| &l.head).or(landing.second.as_ref());
        let Some(head) = head else {
            return Review::Never;
        };
        let receipt = self.issue(landing).map(|issue| of_task(head, issue));
        match receipt.and_then(|of| self.receipts.get(&of)) {
            None => Review::Missing(head.clone()),
            Some(receipt) if receipt.clean => Review::Clean,
            Some(receipt) => Review::Findings(head.clone(), receipt.seq),
        }
    }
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
    let row = serde_json::from_value(doc.value).with_context(|| format!("{key} is no row"))?;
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

/// Keep the issue that asks for the review of a landing.
pub async fn asked(
    hub: &dyn Hub,
    repo: &str,
    pr: Option<u64>,
    commit: &str,
    issue: u64,
) -> Result<()> {
    let commit = commit.to_owned();
    let key = key_of(repo, pr, &commit)?;
    change(hub, key, |row| {
        (row.asked, row.filing) = (Some(Asked { commit, issue }), None);
    })
    .await
}

/// Keep a receipt that a bridge took from a reviewer, for a task. Any other says nothing.
pub async fn receipt(hub: &dyn Hub, msg: &Message) -> Result<()> {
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
    let new = Receipt {
        seq: msg.place.seq,
        clean: body["verdict"] == "clean",
        at: utc_stamp(env.time),
    };
    change(hub, key(repo, pr)?, |row| {
        let of = of_task(head, issue);
        if row.receipts.get(&of).is_none_or(|old| old.seq < new.seq) {
            row.receipts.insert(of, new);
        }
    })
    .await
}

/// The review of a landing of the pull request. One without a pull request can have none.
pub async fn review(
    hub: &dyn Hub,
    repo: &str,
    pr: Option<u64>,
    landing: &Landing,
) -> Result<Reviewed> {
    let row = read(hub, &key_of(repo, pr, &landing.commit)?).await?;
    let row = row.map(|(row, _)| row).unwrap_or_default();
    let landed = row.landed.as_ref();
    Ok(Reviewed {
        review: match pr {
            Some(_) => row.review(landing),
            None => Review::Never,
        },
        issue: row.issue(landing),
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
            None => row.receipts.values().all(old),
        };
        if gone {
            hub.doc_delete(&key, revision).await?;
        }
    }
    Ok(())
}
