//! Count time-limited ends in delivery order, using the hub's acceptance times.
use std::collections::BTreeMap;
use std::num::NonZeroUsize;

use chrono::TimeDelta;
use hgl_ai_kit::clock::utc_stamp;
use hgl_ai_kit::hub::{EVENTS, EventStep, Place, is_host};
use hgl_ai_kit::{Hub, HubError, Message, Time};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value, json};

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Task {
    repo: String,
    issue: Number,
}

impl Task {
    fn read(value: &Value) -> Option<Self> {
        let repo = value["repo"].as_str()?.to_owned();
        let number = value["issue"].as_number()?;
        // JSON Schema accepts 12.0 as an integer. Keep exact integers exact,
        // including those outside the precision of a double.
        let issue = match number.as_f64() {
            Some(n) if number.is_f64() && n < u64::MAX as f64 => Number::from(n as u64),
            _ => number.clone(),
        };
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

/// The old tick-only durable has already passed turns before its acknowledgement
/// floor. Read just that prefix once, before opening it with the new filters.
/// A fresh durable receives its history normally. Seeding never publishes.
pub async fn seed(hub: &dyn Hub) -> Result<(), HubError> {
    let (mut ledger, revision) = ledger::load(hub).await?;
    if ledger.turns_seeded {
        return Ok(());
    }
    let Some(reader) = hub.reader_state(hub.identity(), "watcher", EVENTS).await? else {
        return Ok(());
    };
    if reader.settled == 0 {
        return Ok(());
    }
    let through = Place::new(EVENTS, reader.settled);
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
            let contract = match msg.env.v {
                2 => "evt.bridge.turn.v2",
                3 => "evt.bridge.turn.v3",
                _ => continue,
            };
            if let Some((id, end)) = end(&msg)
                && schema::accepts(contract, &msg.body)
            {
                if let Some(first) = ledger.ends.get_mut(id) {
                    first.last = end.last;
                } else {
                    ledger.last_end.insert(end.host.clone(), end.last.seq);
                    ledger.ends.insert(id.to_owned(), end);
                }
            }
        }
    }
    ledger.turns_seeded = true;
    match ledger::save(hub, &ledger, revision).await {
        Ok(_) => Ok(()),
        Err(HubError::Conflict { .. }) if ledger::load(hub).await?.0.turns_seeded => Ok(()),
        Err(e) => Err(e),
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
    if let Some(first) = ledger.ends.get_mut(id) {
        if first.last < msg.place {
            first.last = msg.place.clone();
            ledger::save(hub, &ledger, revision).await?;
        }
        return Ok(());
    }

    ledger.turns_seeded = true;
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
            let tasks: BTreeMap<_, _> = previous
                .iter()
                .filter_map(|other| other.task.as_ref())
                .chain(end.task.as_ref())
                .map(|task| ((&task.repo, task.issue.to_string()), task))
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
                    "tasks": tasks.values().collect::<Vec<_>>(), "turn": id, "since": utc_stamp(at),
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
