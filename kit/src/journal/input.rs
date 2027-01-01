//! How a message comes into its lane whole, with no document left behind.

use serde_json::Value;

use super::cause::{Entry, Input, Whole};
use super::record::{Mark, Record};
use super::{EVENTS, Lane, NOTES};
use crate::clock::Time;
use crate::hub::{HubError, Message, Result, new_id};

/// The most bytes of an input that the lane's document has itself. That document has one
/// limit for all its entries.
const HERE: usize = 4 << 10;

/// An input that is stored and has no entry yet. Dropped so, as where its wait is, its
/// document goes with a later write of the lane.
pub(super) struct Stored<'a> {
    lane: &'a Lane,
    pub input: Input,
    open: bool,
}

impl Stored<'_> {
    /// In the write that appends its entry, or finds that none is wanted.
    pub fn settle(&self, r: &mut Record, used: bool, now: Time) {
        if let Input::Doc(name) = &self.input {
            r.out.settle_input(name, used, now);
        }
    }

    /// That write is made.
    pub fn settled(mut self) {
        self.open = false;
    }
}

impl Drop for Stored<'_> {
    fn drop(&mut self) {
        if let (true, Input::Doc(name)) = (self.open, &self.input) {
            self.lane.kept().left.push(name.clone());
        }
    }
}

impl Lane {
    /// Store `value` while the lane wants it; `None`: it does not. One with a document of its
    /// own is named in the lane's first, so that whoever has the lane next can delete it.
    pub(super) async fn store(
        &self,
        value: Value,
        wanted: impl Fn(&Record) -> bool,
    ) -> Result<Option<Stored<'_>>> {
        let stored = |input| Stored {
            lane: self,
            input,
            open: true,
        };
        if value.to_string().len() <= HERE {
            return Ok(Some(stored(Input::Here(value))));
        }
        // Of this input alone: an id, and a place, can come twice.
        let name = format!("doc.{}.lane-input.{}.{}", self.unit, self.key, new_id());
        let stored = stored(Input::Doc(name.clone()));
        let named = self.write(false, |r| {
            let wanted = wanted(r);
            if wanted {
                // Nothing else is in a new document: it goes if this comes to nothing.
                r.closed |= r.epoch.is_empty();
                r.out.inputs.push(name.clone());
            }
            wanted
        });
        if !named.await? {
            stored.settled();
            return Ok(None);
        }
        // A conflict: another owner has the lane, and dropped this input, or the answer to
        // a create that was made was lost. This owner then opens the lane again.
        self.hub.doc_create_new(&name, value).await?;
        Ok(Some(stored))
    }

    /// Append a message of the unit's serial durable, whole; acknowledge it after that.
    /// `false`: it was appended before, as where its acknowledgement was lost.
    pub async fn take(&self, msg: &Message) -> Result<bool> {
        if ![EVENTS, NOTES].contains(&msg.place.stream.as_str()) {
            let why = format!("{} is no event or note", msg.place);
            return Err(HubError::Invalid(why));
        }
        if !self.kept().record.is_new(msg) {
            return Ok(false);
        }
        let Some(stored) = self.store(msg.to_json(), |r| r.is_new(msg)).await? else {
            return Ok(false);
        };
        let (place, at) = (msg.place.clone(), msg.accepted_at());
        let input = stored.input.clone();
        let whole = Whole { input, place, at };
        let now = self.hub.clock().now();
        let new = self
            .write(false, |r| {
                let new = r.is_new(msg);
                stored.settle(r, new, now);
                if new {
                    let (place, at) = (whole.place.clone(), whole.at);
                    let mark = Mark { place, at };
                    r.taken.insert(msg.place.stream.clone(), mark);
                    r.push(Entry::Message(whole.clone()));
                }
                new
            })
            .await?;
        stored.settled();
        Ok(new)
    }
}
