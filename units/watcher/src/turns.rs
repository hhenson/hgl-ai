//! Count time-limited ends in delivery order, using the hub's acceptance times.
use std::collections::BTreeSet;

use chrono::TimeDelta;
use hgl_ai_kit::clock::utc_stamp;
use hgl_ai_kit::hub::{Place, is_host};
use hgl_ai_kit::{Hub, HubError, Message, Time};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::ledger::{self, Ledger};
use crate::rules::{RULES_KEY, Rules};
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
    let body = &msg.body;
    if !matches!(body["phase"].as_str(), Some("ended" | "failed"))
        || body["ending"]["kind"] != "limit"
        || body["ending"]["limit"] != "time"
    {
        return Ok(());
    }
    let Some(host) = body["host"].as_str().filter(|host| is_host(host)) else {
        return Ok(());
    };
    let Some(at) = msg.accepted_at() else {
        return Ok(());
    };
    let id = body["id"].as_str().expect("validated turn id");
    let (mut ledger, revision) = ledger::open(hub).await?;
    if let Some(end) = ledger.ends.get_mut(id) {
        if end.last < msg.place {
            end.last = msg.place.clone();
            ledger::save(hub, &ledger, revision).await?;
        }
        return Ok(());
    }

    let limits = match hub.doc_get(RULES_KEY).await? {
        Some(doc) => Rules::from_value(&doc.value)
            .map_err(HubError::Invalid)?
            .limits(),
        None => Default::default(),
    };
    let period = limits
        .turns_at_limit
        .map_or(TimeDelta::zero(), |(_, period)| period);
    forget_expired(hub, &mut ledger, at, period).await?;
    let task = body
        .get("task")
        .map(|task| serde_json::from_value(task.clone()))
        .transpose()
        .map_err(|e| HubError::Invalid(format!("invalid turn task: {e}")))?;
    let end = End {
        host: host.to_owned(),
        at,
        last: msg.place.clone(),
        task,
    };
    let prefix = format!("{PREFIX}{host}:");
    let mut stall = None;
    if let Some((threshold, period)) = limits.turns_at_limit {
        let previous: Vec<_> = ledger
            .ends
            .values()
            .filter(|other| other.host == host && at - other.at <= period)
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
            stall = Some(Stall::simple(
                format!("{prefix}{id}"),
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
