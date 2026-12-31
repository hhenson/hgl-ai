//! A turn whose command never ran, as the bridge was told to stop while it waited for an open
//! file or a process, is given back (hgl-ai#7576): the seat waits again for what its notes
//! ended, the notes are open with the overrides that they had, and no event says anything of
//! the turn.
//!
//! That takes writes in several documents, and a bind can take the turn between two of them.
//! So the first write decides it, in the seat's document: the turn has there what it took
//! ([`mark`]). From then on whoever finds the turn, this bridge at a later try, the next one or
//! a bind, carries that through ([`reopen`], then [`take`]) and never takes it for one that
//! ran. A bind that was first took the turn out, and the mark is never written.
use super::*;
use bindings::list;

const MARK: &str = "given_back";

/// What the admission of a turn took.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, Deserialize)]
pub(super) struct Undo {
    /// The asks that its note ended, as the seat's document had them.
    pub asks: Vec<Value>,
    /// The same of the control seat of a topic.
    pub parent: Vec<Value>,
    /// The notes that it gave their end. One that runs again has it by an earlier turn.
    pub notes: Vec<Open>,
    /// The row of `again` that a control seat's turn was by.
    pub again: Option<Value>,
}

/// A note as it was before the claim.
#[derive(Clone, Debug, PartialEq, serde::Serialize, Deserialize)]
pub(super) struct Open {
    pub note: String,
    /// Null where its document had none.
    pub overrides: Value,
}

impl Undo {
    pub fn note(&mut self, note: &str, before: &Value) {
        self.notes.push(Open {
            note: note.into(),
            overrides: before["overrides"].clone(),
        });
    }
}

/// What the document's turn is given back by, where that is decided.
pub(super) fn marked(value: &Value) -> Result<Option<Undo>> {
    let mark = value["turn"].get(MARK).cloned();
    Ok(mark.map(serde_json::from_value).transpose()?)
}

/// Decide in the document's next value that its turn is given back.
pub(super) fn mark(next: &mut Value, undo: &Undo) {
    if next["turn"].get(MARK).is_none() {
        next["turn"][MARK] = json!(undo);
    }
}

/// Leave the mark out of what the bridge says of the turn.
pub(super) fn hide(turn: &mut serde_json::Map<String, Value>) {
    turn.remove(MARK);
}

/// Decide it for the turn `id` of a worker or a topic. False: the turn is not there.
pub(super) async fn decide(bus: &Bus, doc: &mut Record, id: &str, undo: &Undo) -> Result<bool> {
    doc.amend(bus, &|value: &Value| {
        if value["turn"]["id"] != id {
            return Ok(None);
        }
        let mut next = value.clone();
        mark(&mut next, undo);
        Ok((next != *value).then_some(next))
    })
    .await?;
    Ok(doc.value["turn"]["id"] == id)
}

/// Take the ends by the turn `id` out of the documents of its notes. An override that let one
/// start stands again.
pub(super) async fn reopen(bus: &Bus, id: &Value, undo: &Undo) -> Result<()> {
    for Open { note, overrides } in &undo.notes {
        let key = dispatch::note_key(note);
        while let Some(old) = bus.hub.doc_get(&key).await? {
            let mut value = old.value;
            if !ended_by(&value, id) {
                break;
            }
            if let Some(note) = value.as_object_mut() {
                note.remove("end");
            }
            if !overrides.is_null() {
                value["overrides"] = overrides.clone();
            }
            match bus.put(&key, value, Some(old.revision)).await {
                Err(kit::HubError::Conflict { .. }) => continue,
                other => other?,
            };
            break;
        }
    }
    Ok(())
}

/// Take the turn out of the document's next value. Of one that is given back, the seat waits
/// again for what it ended.
pub(super) fn take(next: &mut Value) -> Result<()> {
    let undo = marked(next)?;
    next.as_object_mut().context("no document")?.remove("turn");
    if let Some(undo) = undo {
        wait_again(next, &undo.asks);
        if let Some(row) = undo.again {
            deputy::owe_again(next, row);
        }
    }
    Ok(())
}

/// Have the seat wait again for the asks `rows`, before those that it has since.
pub(super) fn wait_again(value: &mut Value, rows: &[Value]) {
    let asks = list(value, "asks");
    let has = |row: &&Value| asks.iter().any(|ask| ask["id"] == row["id"]);
    let mut all: Vec<_> = rows.iter().filter(|row| !has(row)).cloned().collect();
    if !all.is_empty() {
        all.extend(asks.iter().cloned());
        value["asks"] = json!(all);
    }
}

/// Whether the turn `id`, which its document has no more, was given back, by this bridge with
/// the answer to its write lost or by another. An end that was decided for it instead leaves
/// its notes theirs.
pub(super) async fn over(bus: &Bus, id: &Value, undo: &Undo) -> Result<bool> {
    for Open { note, .. } in &undo.notes {
        let note = bus.hub.doc_get(&dispatch::note_key(note)).await?;
        if note.is_some_and(|note| ended_by(&note.value, id)) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn ended_by(note: &Value, turn: &Value) -> bool {
    note["end"]["kind"] == "turn" && note["end"]["turn"] == *turn
}
