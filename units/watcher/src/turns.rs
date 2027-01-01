//! Count time-limited ends in delivery order, using the hub's acceptance times.
use std::collections::BTreeSet;
use std::num::NonZeroUsize;

use chrono::TimeDelta;
use hgl_ai_kit::clock::utc_stamp;
use hgl_ai_kit::hub::{EVENTS, EventStep, Place, is_host};
use hgl_ai_kit::way::Aside;
use hgl_ai_kit::{Hub, HubError, Message, Time};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ledger::{self, Ledger};
use crate::rules::{RULES_KEY, Rules};
use crate::schema;
use crate::stall::Stall;

pub const KIND: &str = "evt.bridge.turn";
pub const PREFIX: &str = "turns-at-limit:";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct End {
    host: String,
    at: Time,
    // A later copy extends retention without moving the end in the window.
    last: Place,
    task: Option<Task>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Task {
    repo: String,
    issue: u64,
}

impl Task {
    fn read(value: &Value) -> Option<Self> {
        let repo = value["repo"].as_str()?.to_owned();
        // JSON Schema accepts 12.0 as an integer. State and Notifier need
        // a u64 reference. A larger issue still contributes its turn.
        let number = &value["issue"];
        let issue = number.as_u64().or_else(|| {
            let n = number.as_f64()?;
            (n < u64::MAX as f64).then_some(n as u64)
        })?;
        Some(Self { repo, issue })
    }
}

fn end(msg: &Message) -> Option<(&str, End)> {
    let body = &msg.body;
    if !matches!(body["phase"].as_str(), Some("ended" | "failed"))
        || body["ending"]["kind"] != "limit"
        || body["ending"]["limit"] != "time"
    {
        return None;
    }
    let host = body["host"].as_str().filter(|host| is_host(host))?;
    let id = body["id"].as_str()?;
    Some((
        id,
        End {
            host: host.to_owned(),
            at: msg.accepted_at()?,
            last: msg.place.clone(),
            task: Task::read(&body["task"]),
        },
    ))
}

/// The first delivery bounds the prefix already passed by the old tick-only
/// reader, including turns before an outstanding tick. The acknowledgement
/// floor alone misses those turns. Leave the delivery itself for normal handling.
pub async fn seed(hub: &dyn Hub, ledger: &mut Ledger, delivery: &Place) -> Result<bool, HubError> {
    if ledger.turns_seeded {
        return Ok(false);
    }
    // An unskip can arrive before the first live delivery.
    if hub.settled(hub.identity(), "watcher", delivery).await? {
        return Ok(false);
    }
    let through = Place::new(EVENTS, delivery.seq.saturating_sub(1));
    // A failed first write can leave the ledger unseeded after a skip. The
    // event is still in EVT, but only unskip may give that delivery back.
    let mut skipped = BTreeSet::new();
    for doc in hub.doc_list("doc.watcher.aside.", 16).await? {
        let aside: Aside = serde_json::from_value(doc.value)
            .map_err(|e| HubError::Invalid(format!("invalid {}: {e}", doc.name)))?;
        skipped.insert(aside.place);
    }
    let mut cursor = Place::new(EVENTS, 0);
    let filters = [KIND.to_owned()];
    while cursor < through {
        // The first step can skip the entire expired prefix.
        let size = NonZeroUsize::new(if cursor.seq == 0 { 1 } else { 4096 }).unwrap();
        let steps = hub.event_batch(&filters, &cursor, &through, size).await?;
        cursor = steps
            .last()
            .and_then(EventStep::place)
            .cloned()
            .ok_or_else(|| HubError::Invalid("incomplete watcher turn history".into()))?;
        for step in steps {
            let EventStep::Event(msg) = step else {
                continue;
            };
            if skipped.contains(&msg.place) {
                continue;
            }
            let contract = match msg.env.v {
                2 => "evt.bridge.turn.v2",
                3 => "evt.bridge.turn.v3",
                _ => continue,
            };
            if let Some((id, end)) = end(&msg)
                && schema::accepts(contract, &msg.body)
            {
                if let Some(first) = ledger.ends.get_mut(id) {
                    first.keep_copy(&end);
                } else {
                    let latest = ledger.last_end.entry(end.host.clone()).or_default();
                    *latest = (*latest).max(end.last.seq);
                    ledger.ends.insert(id.to_owned(), end);
                }
            }
        }
    }
    ledger.turns_seeded = true;
    Ok(true)
}

impl End {
    /// A late original corrects the window without shortening retention
    /// of a newer copy or changing a crossing already reported.
    fn keep_copy(&mut self, copy: &Self) -> bool {
        let changed = copy.at < self.at || copy.last > self.last;
        self.at = self.at.min(copy.at);
        if copy.last > self.last {
            self.last = copy.last.clone();
        }
        changed
    }
}

/// The hub can retain events longer than the configured window. Check the oldest
/// eligible record first, keeping the rest while it still exists.
async fn forget_expired(
    hub: &dyn Hub,
    ledger: &mut Ledger,
    at: Time,
    period: TimeDelta,
) -> Result<(), HubError> {
    let mut expired: Vec<_> = ledger
        .ends
        .iter()
        .filter(|(_, end)| at - end.at > period)
        .map(|(id, end)| (end.last.clone(), id.clone()))
        .collect();
    expired.sort_unstable();
    for (place, id) in expired {
        if hub.read_at(&place).await?.is_some() {
            break;
        }
        ledger.ends.remove(&id);
    }
    Ok(())
}

pub async fn record(hub: &dyn Hub, msg: &Message) -> Result<(), HubError> {
    let Some((id, end)) = end(msg) else {
        return Ok(());
    };
    let (mut ledger, revision) = ledger::open(hub).await?;
    let seeded = seed(hub, &mut ledger, &msg.place).await?;
    if let Some(first) = ledger.ends.get_mut(id) {
        if first.keep_copy(&end) || seeded {
            ledger::save(hub, &ledger, revision).await?;
        }
        return Ok(());
    }

    let host = &end.host;
    let at = end.at;
    // An unskipped end can supply evidence for a later window, but it
    // cannot reopen or clear the crossing already decided for this host.
    if ledger
        .last_end
        .get(host)
        .is_some_and(|seq| *seq >= msg.place.seq)
    {
        ledger.ends.insert(id.to_owned(), end);
        ledger::save(hub, &ledger, revision).await?;
        return Ok(());
    }
    ledger.last_end.insert(host.clone(), msg.place.seq);
    let limits = match hub.doc_get(RULES_KEY).await? {
        Some(doc) => Rules::from_value(&doc.value)
            .map_err(HubError::Invalid)?
            .limits(),
        None => Default::default(),
    };
    let period = limits.turns_at_limit_period.unwrap_or_default();
    forget_expired(hub, &mut ledger, at, period).await?;
    let prefix = format!("{PREFIX}{host}:");
    let mut stall = None;
    if let Some(threshold) = limits.turns_at_limit.filter(|_| period > TimeDelta::zero()) {
        let previous: Vec<_> = ledger
            .ends
            .values()
            .filter(|other| other.host == *host && other.at <= at && at - other.at <= period)
            .collect();
        // Rearm before adding this end, even if the count crosses again immediately.
        let already_reported = previous.len() >= threshold as usize
            && ledger.active.keys().any(|key| key.starts_with(&prefix));
        if already_reported {
            ledger.ends.insert(id.to_owned(), end);
            ledger::save(hub, &ledger, revision).await?;
            return Ok(());
        }
        let count = previous.len() + 1;
        if count >= threshold as usize {
            let tasks: BTreeSet<_> = previous
                .iter()
                .filter_map(|other| other.task.as_ref())
                .chain(end.task.as_ref())
                .collect();
            let key = format!("{prefix}{id}");
            // The old end may have expired on another host's round. A new
            // crossing with its id still needs a fresh outbox event.
            ledger.active.remove(&key);
            stall = Some(Stall::simple(
                key,
                None,
                json!({
                    "kind": "turns_at_limit", "host": host, "turns": count,
                    "tasks": tasks, "turn": id, "since": utc_stamp(at),
                    "limit": {"name": "turns_at_limit", "turns": threshold, "seconds": period.num_seconds()}
                }),
                format!(
                    "{count} turns on {host} reached their time limit in {} seconds",
                    period.num_seconds()
                ),
            ));
        }
    }
    ledger.ends.insert(id.to_owned(), end);
    ledger::publish_scoped(
        hub,
        &mut ledger,
        revision,
        stall.as_slice(),
        at,
        true,
        |key| key.starts_with(&prefix),
    )
    .await?;
    Ok(())
}
