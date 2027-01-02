//! The document of a lane.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cause::Entry;
use super::out::Out;
use crate::clock::Time;
use crate::hub::{Hub, HubError, Message, Place, Result, Revision, new_id};

/// The form of the document. One of a later form is refused, and not written over.
const V: u32 = 1;

/// The last message taken of a stream. The hub gives a serial durable its messages in
/// order, so one at or before it was taken, unless the stream was made again since.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mark {
    pub place: Place,
    pub at: Option<Time>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    pub v: u32,
    /// Of this document since it was last made: numbers of hands count within it.
    pub epoch: String,
    /// Each write of the owner's counts it up; one that only appends leaves it.
    pub turn: u64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "some_value"
    )]
    pub state: Option<Value>,
    pub entries: VecDeque<Entry>,
    /// Why the first entry cannot go on.
    pub hold: Option<String>,
    pub out: Out,
    /// By stream.
    pub taken: BTreeMap<String, Mark>,
    /// By the lane that handed: its epoch and its last number taken.
    pub handed: BTreeMap<String, (String, u64)>,
    /// The work is over: the document goes once its last entry has.
    pub closed: bool,
    /// The last override `skip` request that popped a held entry, and any aside id it wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<(String, Option<String>)>,
}

impl Record {
    /// An entry that comes to a lane whose work is over begins it anew.
    pub fn push(&mut self, entry: Entry) {
        if self.entries.is_empty() {
            self.closed = false;
        }
        self.entries.push_back(entry);
    }

    /// It has no work, and names no document.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.out.inputs.is_empty()
    }

    pub fn is_new(&self, msg: &Message) -> bool {
        self.taken.get(&msg.place.stream).is_none_or(|last| {
            msg.place.seq > last.place.seq || (last.at.is_some() && msg.accepted_at() > last.at)
        })
    }

    /// The state of work that is over goes with its last entry.
    pub fn rest(&mut self) {
        if self.closed {
            self.state = None;
            self.closed = self.entries.is_empty();
        }
    }
}

fn some_value<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

pub fn prefix(unit: &str) -> String {
    format!("doc.{unit}.lane.")
}

/// The keys of the lanes that `unit` has documents of.
pub async fn lanes(hub: &dyn Hub, unit: &str) -> Result<Vec<String>> {
    let prefix = prefix(unit);
    let names = hub.doc_keys(&prefix).await?;
    let key = |name: String| name.strip_prefix(&prefix).map(str::to_owned);
    Ok(names.into_iter().filter_map(key).collect())
}

pub async fn load(hub: &dyn Hub, name: &str) -> Result<(Record, Option<Revision>)> {
    let Some(doc) = hub.doc_get(name).await? else {
        return Ok(Default::default());
    };
    let invalid = |why: String| HubError::Invalid(format!("{name}: {why}"));
    let record: Record = serde_json::from_value(doc.value).map_err(|e| invalid(e.to_string()))?;
    if record.v != V {
        return Err(invalid(format!("its form is v{}, not v{V}", record.v)));
    }
    Ok((record, Some(doc.revision)))
}

pub async fn put(
    hub: &dyn Hub,
    name: &str,
    record: &mut Record,
    at: Option<Revision>,
) -> Result<Revision> {
    if at.is_none() {
        (record.v, record.epoch) = (V, new_id());
    }
    let value = serde_json::to_value(&*record).expect("a record is JSON");
    match at {
        Some(revision) => hub.doc_update(name, value, revision).await,
        None => hub.doc_create(name, value).await,
    }
}
