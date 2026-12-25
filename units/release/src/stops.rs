//! One alert for each stop (hgl-ai#4564): `evt.release.stopped`, for what does not go on until
//! a person acts. The stops that have not ended are in a document, `doc.release.stops.run.REPO`
//! for a run and `doc.release.stops.sync.REPO` for a sync, each with its event as it is sent.
//! It is written before the event goes out and after it, so neither a tick nor a restart tells
//! of one again. No other unit reads it.

use std::collections::BTreeSet;

use anyhow::{Context as _, Result, ensure};
use chrono::Duration;
use hgl_ai_kit::{
    Draft, Hub, Time,
    clock::{parse_stamp, utc_stamp},
    hub::{About, Revision, new_id},
    key_token,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::schema;

const KIND: &str = "evt.release.stopped";
const PREFIX: &str = "doc.release.stops.";

/// The cause and the `of` of a run's document that cannot be read.
pub const UNREAD: &str = "unread";
pub const RUN: &str = "run";

/// Whose stops they are.
pub struct Of<'a> {
    pub repo: &'a str,
    /// `None`: the sync's.
    pub run: Option<Run<'a>>,
}

pub struct Run<'a> {
    pub id: &'a str,
    pub version: Option<&'a str>,
}

/// When a stop is told of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
    Now,
    /// If it is still there after so long, since it may go by itself.
    After(Duration),
    /// Not now, and it does not begin now. One that has begun has not ended either.
    Held,
}

/// Something that is met now and that a person has to mend.
#[derive(Clone, Debug)]
pub struct Stop {
    /// What it is known by, as the contract has them. Never the wording of `reason`.
    pub cause: String,
    pub of: Option<String>,
    /// The step of a run.
    pub step: Option<String>,
    pub reason: String,
    pub command: Option<String>,
    /// The check that met it, for whether one comes past it.
    pub check: String,
    /// Its own id, where its run's document has it.
    pub id: Option<String>,
    /// When it was met, if that is not now.
    pub at: Option<String>,
    pub when: When,
}

/// A stop that has not ended, or whose event has not gone out.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Row {
    id: String,
    /// Where it was met. It ends once all of these are past.
    checks: BTreeSet<String>,
    /// Its event is to go out, also if the stop ends before it could.
    due: bool,
    told: bool,
    /// Met again, it is another stop.
    ended: bool,
    /// The event's.
    body: Value,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
struct Record {
    stops: Vec<Row>,
}

impl Row {
    fn new(of: &Of<'_>, stop: &Stop, now: Time) -> Self {
        let mut body = json!({
            "what": if of.run.is_some() { "run" } else { "sync" },
            "cause": stop.cause,
            "reason": stop.reason,
            "at": stop.at.clone().unwrap_or_else(|| utc_stamp(now)),
        });
        let run = of.run.as_ref();
        for (key, value) in [
            ("of", stop.of.as_deref()),
            ("command", stop.command.as_deref()),
            ("run", run.map(|run| run.id)),
            ("step", run.and(stop.step.as_deref())),
            ("version", run.and_then(|run| run.version)),
        ] {
            if let Some(value) = value {
                body[key] = json!(value);
            }
        }
        Self {
            id: stop.id.clone().unwrap_or_else(new_id),
            checks: BTreeSet::from([stop.check.clone()]),
            due: false,
            told: false,
            ended: false,
            body,
        }
    }

    fn word(&self, key: &str) -> Option<&str> {
        self.body[key].as_str()
    }

    fn is(&self, stop: &Stop) -> bool {
        !self.ended
            && self.word("cause") == Some(&stop.cause)
            && self.word("of") == stop.of.as_deref()
            && stop.id.as_ref().is_none_or(|id| *id == self.id)
            // One of a run that an earlier version wrote has no id.
            && (stop.cause != "stopped" || stop.at.as_deref() == self.word("at"))
    }
}

/// The record as it was read, for its next write.
struct Held {
    key: String,
    record: Record,
    saved: Option<(Record, Revision)>,
}

impl Held {
    async fn read(hub: &dyn Hub, of: &Of<'_>) -> Result<Self> {
        let what = if of.run.is_some() { "run" } else { "sync" };
        let repo = key_token(of.repo).map_err(anyhow::Error::msg)?;
        let key = format!("{PREFIX}{what}.{repo}");
        let saved = hub.doc_get(&key).await?.map(|doc| {
            // An alert too many is better than none ever again.
            let record = serde_json::from_value(doc.value).unwrap_or_else(|_| {
                tracing::warn!(%key, "it cannot be read, so its stops are taken as new");
                Record::default()
            });
            (record, doc.revision)
        });
        let record = saved.as_ref().map(|(record, _)| record.clone());
        let record = record.unwrap_or_default();
        Ok(Self { key, record, saved })
    }

    async fn save(&mut self, hub: &dyn Hub) -> Result<()> {
        let stops = &mut self.record.stops;
        stops.retain(|row| !row.ended || row.due && !row.told);
        let value = json!(self.record);
        let revision = match &self.saved {
            Some((saved, _)) if *saved == self.record => return Ok(()),
            None if self.record.stops.is_empty() => return Ok(()),
            Some((_, revision)) => hub.doc_update(&self.key, value, *revision).await?,
            None => hub.doc_create(&self.key, value).await?,
        };
        self.saved = Some((self.record.clone(), revision));
        Ok(())
    }
}

/// Write down what is met now. A stop that is new begins. One ends when each check that met it
/// is past, as `past` says, and does not meet it now. When the next one is due that is not yet.
pub async fn keep(
    hub: &dyn Hub,
    of: &Of<'_>,
    met: &[Stop],
    past: impl Fn(&str) -> bool,
) -> Result<Option<Time>> {
    let now = hub.clock().now();
    let mut held = Held::read(hub, of).await?;
    let stops = &mut held.record.stops;
    let run = of.run.as_ref().map(|run| run.id);
    for row in &mut *stops {
        let meets = |check: &str| met.iter().any(|stop| stop.check == check && row.is(stop));
        let mut left = row.checks.clone();
        left.retain(|check| meets(check) || !past(check));
        row.ended |= left.is_empty() || row.word("run") != run;
        row.checks = left;
    }
    for stop in met.iter().filter(|stop| stop.when != When::Held) {
        match stops.iter_mut().find(|row| row.is(stop)) {
            Some(row) => {
                row.checks.insert(stop.check.clone());
            }
            None => stops.push(Row::new(of, stop, now)),
        }
    }
    let mut next: Option<Time> = None;
    for row in stops.iter_mut().filter(|row| !row.due) {
        match met.iter().find(|stop| row.is(stop)).map(|stop| stop.when) {
            // What is not met now can be gone.
            None | Some(When::Held) => {}
            Some(When::Now) => row.due = true,
            Some(When::After(wait)) => {
                let began = row.word("at").and_then(parse_stamp);
                let due = began.context("a stop has no time")? + wait;
                row.due = now >= due;
                if !row.due {
                    next = Some(next.map_or(due, |next| next.min(due)));
                }
            }
        }
    }
    held.save(hub).await?;
    Ok(next)
}

/// The run's document can be read, and nothing else of it was looked at: only the stop that it
/// could not be has ended.
pub async fn is_read(hub: &dyn Hub, of: &Of<'_>) -> Result<()> {
    let mut held = Held::read(hub, of).await?;
    for row in &mut held.record.stops {
        row.ended |= row.word("cause") == Some(UNREAD) && row.word("of") == Some(RUN);
    }
    held.save(hub).await?;
    send(hub, of).await
}

/// Send the event of each stop that is due, in their order, also of one that ended before it
/// could go out.
pub async fn send(hub: &dyn Hub, of: &Of<'_>) -> Result<()> {
    let mut held = Held::read(hub, of).await?;
    let unsent = |row: &&mut Row| row.due && !row.told;
    while let Some(row) = held.record.stops.iter_mut().find(unsent) {
        ensure!(
            schema::accepts(&format!("{KIND}.v1"), &row.body),
            "the event of a stop does not match its contract"
        );
        let about = About {
            repo: Some(of.repo.to_owned()),
            ..About::default()
        };
        let event = Draft::new(KIND, row.body.clone()).id(&row.id).about(about);
        hub.publish(event).await?;
        row.told = true;
        held.save(hub).await?;
    }
    Ok(())
}
