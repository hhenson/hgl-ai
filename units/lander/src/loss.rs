//! What a landing can rest on where a part of EVT is gone for good (#3257).
//! The bridge's seat documents keep every turn of a task. Where each turn
//! that could write began after the loss, so did the head, and nothing lost
//! can be about it. A carried head can be older, so a task that starts from one
//! waits. What is lost stays missing in the copy (`history.rs`).
use crate::{evidence, schema};
use anyhow::Result;
use hgl_ai_kit::{
    Hub, HubError, Message, Time,
    hub::{self, Seat},
};
use serde_json::Value;
use std::ops::RangeInclusive;

const PREFIX: &str = "doc.bridge.seat.";
/// Every seat document, for the time when the hub made their stream.
pub(crate) const SEATS: &str = "doc.bridge.seat.>";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lost {
    /// In order, each at its own places.
    pub ranges: Vec<RangeInclusive<u64>>,
    /// When EVT was made again: all that the one before held is lost too.
    pub remade: Option<Time>,
    /// When the hub made the bridge's stream, if that was saved before the loss.
    pub seats: Option<Time>,
}

impl Lost {
    /// The last lost place. An EVT made again lost what was before place 1.
    fn last(&self) -> u64 {
        self.ranges.last().map_or(0, |r| *r.end())
    }
}

/// The part that a change has to come after.
impl std::fmt::Display for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.ranges.last(), self.remade) {
            (Some(r), _) => write!(f, "EVT {} to {}", r.start(), r.end()),
            (None, Some(at)) => write!(f, "all from before EVT was made again at {at:?}"),
            (None, None) => f.write_str("nothing"),
        }
    }
}

/// A turn that could write the task's branch.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Turn {
    id: String,
    seat: Seat,
}

impl Turn {
    fn began(&self, m: &Message, last: u64) -> bool {
        m.place.seq > last && m.body["phase"] == "started" && self.is_of(m)
    }

    fn is_of(&self, m: &Message) -> bool {
        evidence::turn(m)
            && m.body["id"] == *self.id
            && serde_json::from_value::<Seat>(m.body["seat"].clone())
                .is_ok_and(|seat| seat == self.seat)
    }
}

/// `Err`: why the documents prove nothing.
pub(crate) type Turns = Result<Vec<Turn>, String>;

/// Whether the bridge's stream is the one from before the loss. In another one
/// the turns from before it are not there.
pub(crate) async fn same_seats(hub: &dyn Hub, lost: &Lost) -> Result<Result<(), String>, HubError> {
    let Some(saved) = lost.seats else {
        let why = "it was not saved before that when the bridge's seat documents were made";
        return Ok(Err(why.into()));
    };
    let now = hub.stream_state(SEATS).await?.created;
    Ok(match now == saved {
        true => Ok(()),
        false => Err(format!(
            "the bridge's seat documents were made again at {now:?}"
        )),
    })
}

/// Every turn of the task's workers and topics that could write, ended or
/// running. Read them before the events: a turn that starts later is news.
pub(crate) async fn turns(hub: &dyn Hub, lost: &Lost, repo: &str, issue: u64) -> Result<Turns> {
    let repo = hub::key_token(repo).map_err(anyhow::Error::msg)?;
    let task = format!(".{repo}.{issue}");
    let mut found = Vec::new();
    for kind in ["worker", "topic"] {
        for name in hub.doc_keys(&format!("{PREFIX}{kind}.")).await? {
            if !name.ends_with(&task) {
                continue;
            }
            let doc = hub.doc_get(&name).await?;
            let Some(turns) = doc.and_then(|d| writing(&d.value, &name[PREFIX.len()..])) else {
                return Ok(Err(format!("{name} cannot be read")));
            };
            found.extend(turns);
        }
    }
    // An id begins with its time, so the first one named is the oldest.
    found.sort_by(|a, b| a.id.cmp(&b.id));
    // Asked last: the documents above are of the stream that this is about.
    Ok(same_seats(hub, lost).await?.map(|()| found))
}

/// `None`: not a document of this seat that can be read. A turn that does not
/// say that it could not write counts, as in the writer chain. One that the
/// bridge rewrote without all its turns (`renewed`) would hide a turn (#4396).
fn writing(doc: &Value, key: &str) -> Option<Vec<Turn>> {
    let seat: Seat = serde_json::from_value(doc["seat"].clone()).ok()?;
    let known = ["doc.bridge.seat.v2", "doc.bridge.seat.v3"];
    if !known.iter().any(|id| schema::accepts(id, doc)) || seat.key().ok()? != key {
        return None;
    }
    let mut renewed = doc["renewed"].as_array().into_iter().flatten();
    if !renewed.all(|r| r["turns_whole"] == true) {
        return None;
    }
    let ended = doc["turns"].as_array().into_iter().flatten();
    let ended = ended.map(|t| (&t["body"], &t["body"]["id"]));
    let running = doc.get("turn").map(|t| (&t["start"], &t["id"]));
    ended
        .chain(running)
        .filter(|(said, _)| said["can_write"] != false)
        .map(|(_, id)| {
            Some(Turn {
                id: id.as_str()?.to_owned(),
                seat: seat.clone(),
            })
        })
        .collect()
}

/// Why something lost can be about the change. `None`: nothing can.
/// `events`: those about the change in the lander's copy.
pub(crate) fn unproved(lost: &Lost, turns: &Turns, events: &[Message]) -> Option<String> {
    let turns = match turns {
        Ok(turns) => turns,
        Err(why) => return Some(format!("{lost} is lost, and {why}: nothing lands")),
    };
    let began = |t: &&Turn| events.iter().any(|m| t.began(m, lost.last()));
    if let Some(turn) = turns.iter().find(|t| !began(t)) {
        let seat = turn.seat.key().unwrap_or_default();
        return Some(format!(
            "{lost} is lost, and turn {} of {seat} is not shown to have begun after that: \
             land the change by a new task and pull request",
            turn.id
        ));
    }
    // The writer chain then ends at that head, not on `main`.
    let carried = |m: &&Message| {
        let stamped = ["carried", "wrote"].iter().any(|k| m.body.get(k).is_some());
        stamped && turns.iter().any(|t| t.is_of(m))
    };
    let turn = events.iter().find(carried)?.body["id"].as_str();
    Some(format!(
        "{lost} is lost, and turn {} started from a carried head, which can be older: \
         land the change by a new task and pull request that start from main",
        turn.unwrap_or_default()
    ))
}

fn earlier_turn(m: &Message, repo: &str, issue: u64) -> bool {
    if !evidence::turn(m) || m.body["can_write"] == false {
        return false;
    }
    let b = &m.body;
    let named = ["task", "seat"]
        .iter()
        .any(|k| b[k]["repo"] == repo && b[k]["issue"] == issue);
    let about = m.env.about.as_ref();
    let about = about.is_some_and(|a| a.repo.as_deref() == Some(repo) && a.issue == Some(issue));
    let from = match m.env.from_seat() {
        Some(Seat::Worker {
            repo: r, issue: n, ..
        })
        | Some(Seat::Topic {
            repo: r, issue: n, ..
        }) => r == repo && n == issue,
        _ => false,
    };
    named || about || from
}

fn earlier_pull(m: &Message, repo: &str, pr: u64) -> bool {
    let about = m.env.about.as_ref();
    m.env.sender == "forge"
        && m.env.kind == "evt.forge.pr"
        && about.is_some_and(|a| a.repo.as_deref() == Some(repo) && a.pr == Some(pr))
}

/// Whether at least one writing turn of `(repo, issue)` exists, every such turn
/// is proved to have begun after `lost` without a carried head, and no earlier
/// writing turn or pull-request event for `pr` appears at or before `lost`.
pub(crate) fn proved_after(
    lost: &Lost,
    turns: &Turns,
    events: &[Message],
    repo: &str,
    issue: u64,
    pr: u64,
) -> bool {
    let Ok(turns) = turns else {
        return false;
    };
    if turns.is_empty() {
        return false;
    }
    let Ok(originals) = evidence::originals(events) else {
        return false;
    };
    let last = lost.last();
    let began = |t: &&Turn| originals.iter().any(|m| t.began(m, last));
    if !turns.iter().all(began) {
        return false;
    }
    let carried = |m: &&&Message| {
        let stamped = ["carried", "wrote"].iter().any(|k| m.body.get(k).is_some());
        stamped && turns.iter().any(|t| t.is_of(m))
    };
    if originals.iter().any(carried) {
        return false;
    }
    let earlier = |m: &&&Message| {
        m.place.seq <= last && (earlier_turn(m, repo, issue) || earlier_pull(m, repo, pr))
    };
    !originals.iter().any(earlier)
}

#[cfg(test)]
mod tests;
