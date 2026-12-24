//! One alert for each stop (hgl-ai#4564): `evt.release.stopped`, for what does not go on until
//! a person acts. The stops that have not ended are in a document, `doc.release.stops.run.REPO`
//! for a run and `doc.release.stops.sync.REPO` for a sync, each with its event as it is sent.
//! It is written before the event goes out and after it, so neither a tick nor a restart tells
//! of one again. No other unit reads it.

use anyhow::{Context as _, Result, ensure};
use chrono::Duration;
use hgl_ai_kit::{
    Draft, Hub, Time,
    clock::{parse_stamp, utc_stamp},
    hub::{About, new_id},
    key_token,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::schema;

const KIND: &str = "evt.release.stopped";
const PREFIX: &str = "doc.release.stops.";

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
    /// Its own id and time, where its run's document has them.
    pub id: Option<String>,
    pub at: Option<String>,
    pub when: When,
}

/// A stop that has not ended.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Row {
    id: String,
    told: bool,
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
            told: false,
            body,
        }
    }

    fn word(&self, key: &str) -> Option<&str> {
        self.body[key].as_str()
    }

    fn is(&self, stop: &Stop) -> bool {
        self.word("cause") == Some(&stop.cause)
            && self.word("of") == stop.of.as_deref()
            && stop.id.as_ref().is_none_or(|id| *id == self.id)
            && stop
                .at
                .as_deref()
                .is_none_or(|at| self.word("at") == Some(at))
    }
}

/// Take what is met now: a stop that is new begins, and one that is not met ends where `over`
/// says so of its cause and what that names. Then send the event of each that is due. When the
/// next one is.
pub async fn tell(
    hub: &dyn Hub,
    of: &Of<'_>,
    met: &[Stop],
    over: impl Fn(&str, Option<&str>) -> bool,
) -> Result<Option<Time>> {
    let what = if of.run.is_some() { "run" } else { "sync" };
    let repo = key_token(of.repo).map_err(anyhow::Error::msg)?;
    let key = format!("{PREFIX}{what}.{repo}");
    let now = hub.clock().now();
    let doc = hub.doc_get(&key).await?;
    let mut revision = doc.as_ref().map(|doc| doc.revision);
    let mut saved = Record::default();
    if let Some(doc) = doc {
        // An alert too many is better than none ever again.
        saved = serde_json::from_value(doc.value).unwrap_or_else(|_| {
            tracing::warn!(%key, "it cannot be read, so its stops are taken as new");
            Record::default()
        });
    }
    let mut held = saved.clone();
    held.stops.retain(|row| {
        let its = row.word("run") == of.run.as_ref().map(|run| run.id);
        let there = || met.iter().any(|stop| row.is(stop));
        its && (there() || !over(row.word("cause").unwrap_or_default(), row.word("of")))
    });
    for stop in met.iter().filter(|stop| stop.when != When::Held) {
        if !held.stops.iter().any(|row| row.is(stop)) {
            held.stops.push(Row::new(of, stop, now));
        }
    }
    let mut save = async |held: &Record| -> Result<()> {
        if *held != saved {
            let value = json!(held);
            revision = Some(match revision {
                Some(revision) => hub.doc_update(&key, value, revision).await?,
                None => hub.doc_create(&key, value).await?,
            });
            saved = held.clone();
        }
        Ok(())
    };
    save(&held).await?;
    let mut next: Option<Time> = None;
    for at in 0..held.stops.len() {
        let row = &held.stops[at];
        if row.told {
            continue;
        }
        match met.iter().find(|stop| row.is(stop)).map(|stop| stop.when) {
            // One that is not met now was to be told of at once, and could not be.
            None | Some(When::Now) => {}
            Some(When::Held) => continue,
            Some(When::After(wait)) => {
                let began = row.word("at").and_then(parse_stamp);
                let due = began.context("a stop has no time")? + wait;
                if now < due {
                    next = Some(next.map_or(due, |next| next.min(due)));
                    continue;
                }
            }
        }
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
        held.stops[at].told = true;
        save(&held).await?;
    }
    Ok(next)
}
