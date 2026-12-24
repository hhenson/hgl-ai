//! Which landings are reviewed (hgl-ai#4352): one row for each pull request of a released
//! repository, `doc.release.landing.<repo>.<pr>`, from the lander's events and the
//! reviewers' receipts. The hub keeps events for 14 days, and a release can be older, so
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

const PREFIX: &str = "doc.release.landing.";

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
struct Row {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    landed: Option<Landed>,
    /// The newest receipt of each head.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    receipts: BTreeMap<String, Receipt>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Landed {
    /// The merge, which is the landing on `main`.
    commit: String,
    head: String,
    /// The task, which is the one issue that a landing by the lander closes.
    issue: Option<u64>,
    /// It landed on its review.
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

impl Row {
    /// Whether the landing `commit` has its review: the one that it landed on, or else the
    /// newest receipt for its head, if that is clean.
    fn reviewed(&self, commit: &str) -> bool {
        let landed = self.landed.as_ref().filter(|l| l.commit == commit);
        let clean = |head: &str| self.receipts.get(head).is_some_and(|r| r.clean);
        landed.is_some_and(|l| l.reviewed || clean(&l.head))
    }
}

fn prefix(repo: &str) -> Result<String> {
    let repo = key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("{PREFIX}{repo}."))
}

fn key(repo: &str, pr: u64) -> Result<String> {
    Ok(format!("{}{pr}", prefix(repo)?))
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
async fn change(hub: &dyn Hub, repo: &str, pr: u64, with: impl FnOnce(&mut Row)) -> Result<()> {
    let key = key(repo, pr)?;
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
        commit: commit.to_owned(),
        head: head.clone(),
        issue: about.issue,
        reviewed: match mark {
            "rules" => body["review"].is_object(),
            "override" => unmet.is_some_and(|unmet| !unmet.iter().any(open)),
            _ => false,
        },
        ours: matches!(mark, "rules" | "override"),
    };
    change(hub, repo, pr, |row| row.landed = Some(landed)).await
}

/// Keep a receipt that a bridge took from a reviewer. Any other says nothing.
pub async fn receipt(hub: &dyn Hub, msg: &Message) -> Result<()> {
    let (env, body) = (&msg.env, &msg.body);
    let Some(about) = &env.about else {
        return Ok(());
    };
    let (Some(repo), Some(pr), Some(head)) = (&about.repo, about.pr, &about.head) else {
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
    change(hub, repo, pr, |row| {
        let old = row.receipts.get(head);
        if old.is_none_or(|old| old.seq < new.seq) {
            row.receipts.insert(head.clone(), new);
        }
    })
    .await
}

/// Whether the landing `commit` of the pull request is reviewed. One without a pull request
/// cannot be.
pub async fn reviewed(hub: &dyn Hub, repo: &str, pr: Option<u64>, commit: &str) -> Result<bool> {
    let Some(pr) = pr else { return Ok(false) };
    let row = read(hub, &key(repo, pr)?).await?;
    Ok(row.is_some_and(|(row, _)| row.reviewed(commit)))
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
        let gone = match &row.landed {
            Some(landed) => out.contains(landed.commit.as_str()),
            None => row.receipts.values().all(old),
        };
        if gone {
            hub.doc_delete(&key, revision).await?;
        }
    }
    Ok(())
}
