//! One `wait.v1` record for each open item a unit holds.

use std::collections::BTreeMap;

use chrono::{Duration, SubsecRound};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::clock::compact;
use crate::contract::Contract;
use crate::hub::some;
use crate::{Hub, HubError, Seat, Time, key_token};

mod wire;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wait {
    pub item: Item,
    pub on: String,
    pub says: String,
    pub owed_by: Debtor,
    #[serde(with = "compact")]
    pub since: Time,
    #[serde(with = "compact")]
    pub until: Time,
    pub then: Then,
    pub tries: u32,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub way: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Task { repo: String, issue: u64 },
    Pull { repo: String, pr: u64 },
    Message { id: String },
    Pass { repo: String },
    Other(Value),
}

impl Item {
    /// The item's part of its document's name, after `doc.<unit>.wait.`.
    pub fn key(&self) -> Result<String, HubError> {
        let token = |part: &str| key_token(part).map_err(HubError::Invalid);
        Ok(match self {
            Self::Task { repo, issue } => format!("task.{}.{issue}", token(repo)?),
            Self::Pull { repo, pr } => format!("pull.{}.{pr}", token(repo)?),
            Self::Message { id } => format!("message.{}", token(id)?),
            Self::Pass { repo } => format!("pass.{}", token(repo)?),
            Self::Other(_) => {
                return Err(HubError::Invalid(
                    "an unknown item kind has no document key".into(),
                ));
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Debtor {
    Unit { name: String, host: Option<String> },
    Seat(Seat),
    Owner,
    Operator,
    Other(Value),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Then {
    Retry,
    Alarm,
}

impl Contract for Wait {
    const ID: &'static str = "wait.v1";
    const KIND: &'static str = "wait";
    const V: u32 = 1;
}

fn name(unit: &str, item: &Item) -> Result<String, HubError> {
    Ok(format!("doc.{unit}.wait.{}", item.key()?))
}

fn decode(value: Value) -> Result<Wait, HubError> {
    crate::contract::read(&value)
        .map_err(|e| HubError::Invalid(format!("invalid wait record: {e}")))
}

fn encode(wait: &Wait) -> Result<Value, HubError> {
    let value = serde_json::to_value(wait)
        .map_err(|e| HubError::Invalid(format!("invalid wait record: {e}")))?;
    decode(value.clone())?;
    Ok(value)
}

/// Store the next wait of an item. An unchanged record costs no write. A retry of the same
/// `on` and debtor keeps the original `since` and saturates the previous `tries` plus one.
pub async fn put(hub: &dyn Hub, unit: &str, wait: &Wait) -> Result<(), HubError> {
    let name = name(unit, &wait.item)?;
    let mut next = wait.clone();
    next.since = next.since.trunc_subsecs(0);
    next.until = next.until.trunc_subsecs(0);
    let mut value = encode(&next)?;
    let Some(doc) = hub.doc_get(&name).await? else {
        hub.doc_create(&name, value).await?;
        return Ok(());
    };
    let previous = decode(doc.value)?;
    if next.on == previous.on && next.owed_by == previous.owed_by {
        let mut effective = next.clone();
        effective.since = previous.since;
        effective.tries = previous.tries;
        if effective == previous {
            return Ok(());
        }
        effective.tries = previous.tries.saturating_add(1);
        next = effective;
        value = encode(&next)?;
    }
    hub.doc_update(&name, value, doc.revision).await?;
    Ok(())
}

/// Delete an item's record. Clearing an item that has none is already done.
pub async fn clear(hub: &dyn Hub, unit: &str, item: &Item) -> Result<(), HubError> {
    let name = name(unit, item)?;
    if let Some(doc) = hub.doc_get(&name).await? {
        hub.doc_delete(&name, doc.revision).await?;
    }
    Ok(())
}

pub async fn list(hub: &dyn Hub, unit: &str, reads: usize) -> Result<Vec<Wait>, HubError> {
    hub.doc_list(&format!("doc.{unit}.wait."), reads)
        .await?
        .into_iter()
        .map(|doc| decode(doc.value))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub grace: Duration,
    pub unnamed: Duration,
    pub oldest: BTreeMap<String, Duration>,
    pub oldest_default: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            grace: Duration::minutes(5),
            unnamed: Duration::minutes(15),
            oldest: BTreeMap::new(),
            oldest_default: Duration::days(1),
        }
    }
}

impl Limits {
    pub fn of(rules: &Value) -> Self {
        let wait = &rules["stall_limits"]["wait"];
        let duration = |value: &Value| {
            value
                .as_str()
                .and_then(crate::settings::parse_duration)
                .and_then(|d| Duration::from_std(d).ok())
        };
        let defaults = Self::default();
        Self {
            grace: duration(&wait["grace"]).unwrap_or(defaults.grace),
            unnamed: duration(&wait["unnamed"]).unwrap_or(defaults.unnamed),
            oldest: wait["oldest"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(on, _)| on.as_str() != "default")
                .filter_map(|(on, value)| duration(value).map(|d| (on.clone(), d)))
                .collect(),
            oldest_default: duration(&wait["oldest"]["default"]).unwrap_or(defaults.oldest_default),
        }
    }

    pub fn until(&self, on: &str, since: Time) -> Time {
        let oldest = self.oldest.get(on).copied().unwrap_or(self.oldest_default);
        since.checked_add_signed(oldest).unwrap_or(Time::MAX_UTC)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overdue {
    Unnamed(Item),
    Late(Wait),
    Old(Wait),
}

/// Identify missing records and waits past a limit. The caller applies `unnamed` to an open
/// item's own age: an [`Item`] alone has no time from which this pure rule could measure it.
pub fn overdue(open: &[Item], waits: &[Wait], limits: &Limits, now: Time) -> Vec<Overdue> {
    let mut due: Vec<_> = open
        .iter()
        .filter(|item| !waits.iter().any(|wait| &wait.item == *item))
        .cloned()
        .map(Overdue::Unnamed)
        .collect();
    for wait in waits {
        if now > limits.until(&wait.on, wait.since) {
            due.push(Overdue::Old(wait.clone()));
        } else if now
            > wait
                .until
                .checked_add_signed(limits.grace)
                .unwrap_or(Time::MAX_UTC)
        {
            due.push(Overdue::Late(wait.clone()));
        }
    }
    due
}

#[cfg(test)]
mod tests;
