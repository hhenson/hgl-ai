//! A new row in the place of one that cannot be read (hgl-ai#5029, the ruling of 25 December).
//! Nothing of the old one is evidence, so nothing of it is taken over. The landing gets a new
//! review issue. The forge gives no number twice, so no receipt from before can name that one.
//!
//! In this order, each of which can be done again after a stop:
//!
//! 1. The old row is copied to `doc.release.aside.REPO.ROW.REVISION`. That is for a person: no
//!    code reads it.
//! 2. Each `doc.release.asked.REPO.ISSUE` that names the row is taken away, so the events of an
//!    old issue change nothing.
//! 3. The row is replaced at that revision by one that has only `renewed`.
//!
//! What a request is for, and what came of it, is in `doc.release.renewed.ID` before the first
//! step: after the second the old issues stand nowhere else. No other unit reads it.

use anyhow::Result;
use hgl_ai_kit::{Hub, HubError, hub::Revision};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{PREFIX, Row, asked_key, asked_prefix, name_of, prefix};
use crate::{redact::line, way};

const RENEWED: &str = "doc.release.renewed.";
const ASIDE: &str = "doc.release.aside.";

/// The longest id of a request, which becomes a part of the key by which the new issue is filed.
pub const MAX_ID: usize = 100;

/// The operator's request.
pub struct Renew<'a> {
    pub id: &'a str,
    pub repo: &'a str,
    /// The last part of the document's name.
    pub row: &'a str,
    /// The revision that the operator read.
    pub at: Revision,
}

/// What was done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Renewed {
    /// The issues that asked for the review before.
    pub issues: Vec<u64>,
    /// The new row's.
    pub revision: Revision,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Record {
    /// The row's document. Empty: it was refused before one was found.
    row: String,
    at: Revision,
    issues: Vec<u64>,
    came: Came,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Came {
    /// It may have acted.
    Open,
    /// The new row is at this revision.
    Done(Revision),
    Refused(String),
}

/// `held_up`: why a new request is refused, whatever the row is. One that had begun is finished.
pub async fn renew(
    hub: &dyn Hub,
    asked: &Renew<'_>,
    held_up: Option<String>,
) -> Result<Result<Renewed, String>> {
    let name = format!("{RENEWED}{}", asked.id);
    loop {
        let Some(doc) = hub.doc_get(&name).await? else {
            let new = match &held_up {
                Some(why) => Err(why.clone()),
                None => find(hub, asked).await?,
            };
            let new = new.unwrap_or_else(|why| Record {
                row: String::new(),
                at: asked.at,
                issues: Vec::new(),
                came: Came::Refused(line(&why)),
            });
            // Another delivery of it may have been first. What is written counts.
            match hub.doc_create(&name, json!(new)).await {
                Ok(_) | Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        };
        let Ok(mut record) = serde_json::from_value::<Record>(doc.value) else {
            return Ok(Err(format!(
                "{name}, what this request was for, cannot be read"
            )));
        };
        match record.came {
            Came::Done(revision) => {
                return Ok(Ok(Renewed {
                    issues: record.issues,
                    revision,
                }));
            }
            Came::Refused(why) => return Ok(Err(why)),
            Came::Open => {}
        }
        record.came = replace(hub, asked, &record).await?;
        match hub.doc_update(&name, json!(record), doc.revision).await {
            Ok(_) | Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// The row that the request names, with the issues that name it, or why it is refused.
async fn find(hub: &dyn Hub, asked: &Renew<'_>) -> Result<Result<Record, String>> {
    let Renew { id, repo, row, at } = *asked;
    if id.len() > MAX_ID {
        return Ok(Err(format!(
            "the id of the request has more than {MAX_ID} characters"
        )));
    }
    // A repeated number has a row for each further merge, whose name ends with the commit.
    let mut found = Vec::new();
    for key in hub.doc_keys(&prefix(repo)?).await? {
        if name_of(&key) != row {
            continue;
        }
        match hub.doc_get(&key).await {
            Ok(None) => {}
            Ok(Some(doc)) => {
                let reads = serde_json::from_value::<Row>(doc.value).is_ok();
                found.push((key, doc.revision, reads));
            }
            // No JSON at all. Asked again it is the same.
            Err(HubError::Invalid(why)) => return Ok(Err(why)),
            Err(e) => return Err(e.into()),
        }
    }
    let named = found.iter().find(|(_, revision, _)| *revision == at);
    let key = match named {
        Some((key, _, false)) => key.clone(),
        Some((key, _, true)) => return Ok(Err(format!("{key} can be read, so it stays"))),
        None => {
            let bad = found.iter().find(|(_, _, reads)| !reads);
            return Ok(Err(match (bad, found.first()) {
                (Some((key, now, _)), _) => {
                    let command = way::renewing(repo, row, *now);
                    format!("{key} is at the revision {now}, not {at}. Look again: `{command}`")
                }
                (None, Some((key, ..))) => format!("{key} can be read, so it stays"),
                (None, None) => format!("{repo} has no row {row} of a landing"),
            }));
        }
    };
    let mut issues = Vec::new();
    for of in hub.doc_keys(&asked_prefix(repo)?).await? {
        let doc = hub.doc_get(&of).await?;
        if doc.is_some_and(|doc| doc.value["row"] == key)
            && let Ok(issue) = name_of(&of).parse::<u64>()
        {
            issues.push(issue);
        }
    }
    issues.sort_unstable();
    Ok(Ok(Record {
        row: key,
        at,
        issues,
        came: Came::Open,
    }))
}

/// The three steps, from wherever an earlier try stopped.
async fn replace(hub: &dyn Hub, asked: &Renew<'_>, record: &Record) -> Result<Came> {
    let (key, at) = (record.row.as_str(), record.at);
    let Some(old) = hub.doc_get(key).await? else {
        return Ok(Came::Refused(format!("{key} is not there any more")));
    };
    if old.revision != at {
        // This request's own, also where the next run has written in it since.
        let row = serde_json::from_value::<Row>(old.value).ok();
        let own = row.is_some_and(|row| row.renewed.as_deref() == Some(asked.id));
        return Ok(match own {
            true => Came::Done(old.revision),
            false => Came::Refused(format!("{key} is at the revision {} by now", old.revision)),
        });
    }
    let row = key.strip_prefix(PREFIX).unwrap_or(key);
    match hub
        .doc_create(&format!("{ASIDE}{row}.{at}"), old.value)
        .await
    {
        // It is there from an earlier try: a revision has one value.
        Ok(_) | Err(HubError::Conflict { .. }) => {}
        Err(e) => return Err(e.into()),
    }
    for issue in &record.issues {
        let of = asked_key(asked.repo, *issue)?;
        if let Some(doc) = hub.doc_get(&of).await?
            && doc.value["row"] == key
        {
            hub.doc_delete(&of, doc.revision).await?;
        }
    }
    let new = Row {
        renewed: Some(asked.id.to_owned()),
        ..Row::default()
    };
    // Where another came first this is an error, and the next try sees what it did.
    let revision = hub.doc_update(key, json!(new), at).await?;
    tracing::info!(%key, id = %asked.id, issues = ?record.issues, "a row is replaced");
    Ok(Came::Done(revision))
}
