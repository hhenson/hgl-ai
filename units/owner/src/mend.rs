//! A thread's record that cannot be read, or that its contract refuses. The lander takes no
//! such record, so one stops every landing. The way out `close` writes it anew from what can
//! still be read; the override's record has the one before.

use hgl_ai_kit::HubError;
use serde_json::{Value, json};

use crate::{
    model::{Thread, ThreadKind, ThreadState},
    schema,
    store::{Opened, Result},
};

const CONTRACT: &str = "doc.owner.thread.v1";

/// `value` as the record of the thread `id`, where every reader can take it as that.
pub(crate) fn readable(value: &Value, id: &str) -> Option<Thread> {
    let t: Thread = serde_json::from_value(value.clone()).ok()?;
    let question = t.kind == ThreadKind::Question;
    let own = t.id == id && id.starts_with("q-") == question;
    (own && schema::accepts(CONTRACT, value)).then_some(t)
}

/// The record of the thread `id` with each part of `raw` that can be read. A state that says how
/// the thread ended stays. With none that can be read it is open, or answered where its answer is
/// there. `at` stands for a time that is lost. A `raw` that names another thread gives nothing:
/// the words in it are of that one, and none is turned into a word on this one.
pub(crate) fn mended(id: &str, raw: &Value, opened: Option<&Opened>, at: &str) -> Result<Thread> {
    let kind = match id.starts_with("q-") {
        true => ThreadKind::Question,
        false => ThreadKind::Conversation,
    };
    let ask = opened.and_then(|how| how.ask.as_ref());
    let title = ask.map_or("The title could not be read", |ask| ask.title.as_str());
    let seat = opened.map_or_else(|| "unknown".to_owned(), |how| how.seat.written());
    let mut base = json!({ "id": id, "kind": kind, "title": title, "state": ThreadState::Open,
        "seat": seat, "created_at": at, "updated_at": at, "seq": 0 });
    if let Some(ask) = ask {
        base["priority"] = json!(ask.priority);
        if let Some(issue) = &ask.issue {
            base["issue"] = json!(issue);
        }
    }
    let another = raw["id"].as_str().is_some_and(|there| there != id);
    let raw = if another { &Value::Null } else { raw };
    // Each part is tried by itself in a record that is good without it.
    let with = |field: &str, part: Value| {
        let mut value = base.clone();
        value[field] = part;
        readable(&value, id).is_some()
    };
    let mut value = base.clone();
    for (field, part) in raw.as_object().into_iter().flatten() {
        if ["id", "kind"].contains(&field.as_str()) {
            continue;
        }
        if with(field, part.clone()) {
            value[field] = part.clone();
        } else if let Some(parts) = part.as_array().filter(|_| with(field, json!([]))) {
            let good = parts.iter().filter(|part| with(field, json!([part])));
            value[field] = good.cloned().collect();
        }
    }
    if !with("state", raw["state"].clone()) && !value["answer"].is_null() {
        value["state"] = json!(ThreadState::Answered);
    }
    readable(&value, id)
        .ok_or_else(|| HubError::Invalid(format!("the record of {id} cannot be mended")).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "q-0123abcd";
    const AT: &str = "20261224T100000Z";

    fn message(id: &str) -> Value {
        json!({ "id": id, "sender": "owner", "at": AT, "body": id })
    }

    #[test]
    fn what_can_be_read_stays() {
        let raw = json!({ "id": ID, "kind": "question", "title": "Which?", "issue": "demo#12",
            "state": "open", "seat": "seat-a", "created_at": AT, "updated_at": "yesterday",
            "seq": 7, "messages": [message("m-1"), { "body": 3 }, message("m-2")] });
        assert!(readable(&raw, ID).is_none());
        let t = mended(ID, &raw, None, "20261224T110000Z").unwrap();
        let ids: Vec<_> = t.messages.iter().flat_map(|m| m.id.as_deref()).collect();
        assert_eq!(ids, ["m-1", "m-2"]);
        assert_eq!((t.title.as_str(), t.seq), ("Which?", 7));
        assert_eq!(t.issue.as_deref(), Some("demo#12"));
        assert_eq!(
            (t.created_at.as_str(), t.updated_at.as_str()),
            (AT, "20261224T110000Z")
        );
        assert_eq!(t.state, ThreadState::Open);
    }

    /// A list in the place of one value is no part of it.
    #[test]
    fn a_list_replaces_no_single_value() {
        let raw = json!({ "id": ID, "title": [1], "state": [], "seat": ["seat-a"], "seq": [],
            "messages": [message("m-1"), 3] });
        let t = mended(ID, &raw, None, AT).unwrap();
        assert_eq!(
            (t.seq, t.seat.as_str(), t.messages.len()),
            (0, "unknown", 1)
        );
        assert_eq!(t.state, ThreadState::Open);
    }

    /// The owner's words on another question are none on this one.
    #[test]
    fn nothing_of_another_thread_is_taken() {
        let raw = json!({ "id": "q-89ab4567", "kind": "question", "title": "Another?",
            "state": "answered", "seat": "seat-a", "created_at": AT, "updated_at": AT, "seq": 7,
            "answer": { "choice": "reject", "user": "github:o", "at": AT },
            "messages": [message("m-1")] });
        assert!(readable(&raw, ID).is_none());
        let t = mended(ID, &raw, None, AT).unwrap();
        assert_eq!((t.id.as_str(), t.state), (ID, ThreadState::Open));
        assert!(t.answer.is_none() && t.messages.is_empty() && t.title != "Another?");
    }

    /// How a thread ended is never turned, and nothing at all still makes a record.
    #[test]
    fn an_end_stays() {
        let answer = json!({ "choice": "reject", "user": "github:o", "at": AT });
        for (raw, state) in [
            (
                json!({ "state": "withdrawn", "seq": "x" }),
                ThreadState::Withdrawn,
            ),
            (
                json!({ "state": "answered", "answer": answer }),
                ThreadState::Answered,
            ),
            (
                json!({ "state": "?", "answer": answer }),
                ThreadState::Answered,
            ),
            (json!({ "state": "?" }), ThreadState::Open),
            (json!("nothing"), ThreadState::Open),
        ] {
            let t = mended(ID, &raw, None, AT).unwrap();
            assert_eq!(t.state, state, "{raw}");
        }
    }
}
