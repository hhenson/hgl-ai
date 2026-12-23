//! An account whose allowance comes back is an event of no task (#2994). A
//! task that is refused while N and its repository have room is listed with
//! each account and model that its usage held back then. The watcher follows
//! the usage documents and the times at which a stop ends. Once one of those
//! can be used again it publishes one decision, which the coordinator
//! consumes in EVT order and offers the room by. A task that is refused again
//! is listed anew, so the same refusal is never tried twice for one reset.
use crate::{Rules, Task, UsageRecord};
use anyhow::Result;
use futures::{FutureExt, StreamExt, stream::SelectAll};
use hgl_ai_kit::{Hub, HubError, Revision, Time};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const WAITS: &str = "doc.coordinator.allowances";
const ACCOUNTS: &str = "doc.usage.account.";
const RULES: &str = "doc.rules.rules";
pub(crate) const RULE: &str = "allowance-reset";

/// A model on an account, as the mix offers it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Offered {
    pub account: String,
    pub model: String,
}

/// What usage held back when a task was refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Short {
    /// The event of that try. It names the one wake.
    pub at: u64,
    pub spent: BTreeSet<Offered>,
}

pub(crate) type Listed = BTreeMap<Task, Short>;

/// The list, and the usage documents that the bridges' readings go to. A
/// document that is not written yet is in no listing of the hub, so its name
/// comes from the reading's event, whichever of the two is first.
#[derive(Clone, Default, PartialEq)]
struct Known {
    waits: Listed,
    accounts: BTreeSet<String>,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    waits: Vec<Wait>,
    #[serde(default)]
    accounts: BTreeSet<String>,
}

#[derive(Serialize, Deserialize)]
struct Wait {
    #[serde(flatten)]
    task: Task,
    #[serde(flatten)]
    short: Short,
}

impl Known {
    fn decode(value: serde_json::Value) -> Result<Self> {
        let saved: Saved = serde_json::from_value(value)?;
        let waits = saved.waits.into_iter().map(|w| (w.task, w.short));
        Ok(Self {
            waits: waits.collect(),
            accounts: saved.accounts,
        })
    }

    async fn read(hub: &dyn Hub) -> Result<(Self, Option<Revision>)> {
        Ok(match hub.doc_get(WAITS).await? {
            Some(d) if d.is_deleted() => (Self::default(), Some(d.revision)),
            Some(d) => (Self::decode(d.value)?, Some(d.revision)),
            None => (Self::default(), None),
        })
    }
}

/// The document of an account's reading.
pub(crate) fn account(runtime: &str, account: &str) -> String {
    format!("{ACCOUNTS}{runtime}.{account}")
}

/// Record that an account has readings. Only its first one writes.
pub(crate) async fn heard(hub: &dyn Hub, account: &str) -> Result<()> {
    update(hub, |known| {
        known.accounts.insert(account.into());
    })
    .await
}

/// Record what this task waits for, or that it waits for no allowance.
pub(crate) async fn set(hub: &dyn Hub, task: &Task, short: Option<&Short>) -> Result<()> {
    update(hub, |known| {
        match short {
            Some(short) => known.waits.insert(task.clone(), short.clone()),
            None => known.waits.remove(task),
        };
    })
    .await
}

/// Record what every task waits for, in one write: the watcher looks again
/// after each.
pub(crate) async fn replace(hub: &dyn Hub, all: &Listed) -> Result<()> {
    update(hub, |known| known.waits.clone_from(all)).await
}

async fn update(hub: &dyn Hub, edit: impl Fn(&mut Known)) -> Result<()> {
    loop {
        let (before, revision) = Known::read(hub).await?;
        let mut known = before.clone();
        edit(&mut known);
        if known == before {
            return Ok(());
        }
        let waits = known.waits.into_iter();
        let value = serde_json::to_value(Saved {
            waits: waits.map(|(task, short)| Wait { task, short }).collect(),
            accounts: known.accounts,
        })?;
        let written = match revision {
            Some(r) => hub.doc_update(WAITS, value, r).await,
            None => hub.doc_create(WAITS, value).await,
        };
        match written {
            Ok(_) => return Ok(()),
            // Another writer moved the list: read it again.
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Publish a wake if a listed task can use an account again. One wake offers
/// the room to every task that waits, so give no more than one for each look.
/// Gives the time at which the next stop ends by itself.
async fn look(hub: &dyn Hub, waits: &Listed) -> Result<Option<Time>> {
    if waits.is_empty() {
        return Ok(None);
    }
    // Rules that change offer the room by their own event.
    let rules = hub.doc_get(RULES).await?;
    let Some(rules) = rules.and_then(|d| serde_json::from_value::<Rules>(d.value).ok()) else {
        return Ok(None);
    };
    let mut usage: Vec<UsageRecord> = Vec::new();
    for key in hub.doc_keys(ACCOUNTS).await? {
        let doc = hub.doc_get(&key).await?;
        usage.extend(doc.and_then(|d| serde_json::from_value(d.value).ok()));
    }
    let now = hub.clock().now();
    for (task, short) in waits {
        let Some(o) = short.spent.iter().find(|o| rules.usable(o, &usage, now)) else {
            continue;
        };
        let id = format!("allowance-{}-{}", short.at, crate::review::scope(task));
        // This one is out already, for another task's reset or before a stop.
        if hub.fetch(&id).await?.is_some() {
            continue;
        }
        let why = format!("{} on {} can be used again", o.model, o.account);
        crate::wake::once(hub, task, id, short.at, RULE, "again", why).await?;
        break;
    }
    Ok(rules.usage_dispatch.next_release(&usage, now))
}

/// Look once at what is listed now.
pub(crate) async fn wakes(hub: &dyn Hub) -> Result<()> {
    let (known, _) = Known::read(hub).await?;
    look(hub, &known.waits).await.map(drop)
}

/// Follow the list and, while a task is on it, the usage documents. As in
/// `wake`, each look follows the opened watches, and a restart resumes from
/// the list.
pub(crate) async fn watch(hub: Arc<dyn Hub>) -> Result<()> {
    let mut lists = hub.doc_watch(WAITS).await?;
    let clock = hub.clock();
    let (mut known, _) = Known::read(hub.as_ref()).await?;
    let mut accounts = SelectAll::new();
    let mut watched = BTreeSet::new();
    loop {
        if known.waits.is_empty() {
            accounts = SelectAll::new();
            watched.clear();
        } else {
            let written = hub.doc_keys(ACCOUNTS).await?;
            for key in written.into_iter().chain(known.accounts.iter().cloned()) {
                if !watched.contains(&key) {
                    accounts.push(hub.doc_watch(&key).await?);
                    watched.insert(key);
                }
            }
        }
        // One look serves every change that is here already.
        while let Some(Some(doc)) = accounts.next().now_or_never() {
            doc?;
        }
        let next = look(hub.as_ref(), &known.waits).await?;
        let due = async {
            match next {
                Some(at) => clock.until(at).await,
                None => futures::future::pending().await,
            }
        };
        tokio::select! {
            doc = lists.next() => {
                let Some(doc) = doc else { return Ok(()) };
                let doc = doc?;
                known = if doc.is_deleted() {
                    Known::default()
                } else {
                    Known::decode(doc.value)?
                };
            }
            Some(doc) = accounts.next(), if !accounts.is_empty() => {
                doc?;
            }
            () = due => (),
        }
    }
}
