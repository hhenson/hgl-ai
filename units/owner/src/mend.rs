//! A thread's record that cannot be read, or that its contract refuses. The lander takes no
//! such record, so one stops every landing. The way out `close` writes it anew from what can
//! still be read; the override's record has the one before. It does the same for what is kept
//! beside a record, as one that cannot be read there stops each write that has to use it.

use hgl_ai_kit::{Hub, HubError, hub::nats::MAX_MESSAGE_BYTES};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::{
    model::{Answer, Change, Decision, Message, Thread, ThreadKind, ThreadState},
    schema,
    store::{
        ANSWERED, CHANGE, DECISION, Dropped, ENVELOPE_ROOM, Opened, Result, WHOLE, Whole, encode,
        write_down, written,
    },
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

// ---- Beside the record ----

/// `<request>.<key>`: the document `doc.owner.<key>` that could not be read, as it was before the
/// operator's close `request` mended it. It stays.
const UNREAD: &str = "doc.owner.unread.";
const OWN: &str = "doc.owner.";

/// The thread beside whose record the document `name` is kept.
pub(crate) fn beside(name: &str) -> Option<&str> {
    let mut all = [WHOLE, DECISION, CHANGE, ANSWERED].into_iter();
    let key = all.find_map(|prefix| name.strip_prefix(prefix))?;
    key.split('.').next()
}

/// What becomes of a document beside a record.
#[derive(Debug, PartialEq)]
enum Mend {
    /// It can be read, so it stays.
    Good,
    Anew(Value),
    Removed,
}

/// A message or a decision stays only as a whole: with a part of it left out it could say
/// something else, such as that a struck decision stands. What is lost of its place in the thread
/// is left out.
fn mend(name: &str, value: &Value) -> Mend {
    fn read<T: DeserializeOwned>(value: &Value) -> Option<T> {
        serde_json::from_value(value.clone()).ok()
    }
    let (good, new) = if name.starts_with(WHOLE) {
        let new = read::<Message>(&value["message"]).map(|message| {
            let n = value["n"].as_u64();
            encode(&Whole { message, n })
        });
        (read::<Whole>(value).is_some(), new)
    } else if name.starts_with(DECISION) {
        // Any that the record has is newer.
        let new = read::<Decision>(&value["decision"]).map(|decision| {
            let of = value["of"].as_u64().unwrap_or_default();
            encode(&Dropped { decision, of })
        });
        (read::<Dropped>(value).is_some(), new)
    } else if name.starts_with(CHANGE) {
        (read::<Change>(value).is_some(), None)
    } else {
        (read::<Answer>(value).is_some(), None)
    };
    match (good, new) {
        (true, _) => Mend::Good,
        (false, Some(new)) => Mend::Anew(new),
        (false, None) => Mend::Removed,
    }
}

/// The documents beside the record of `thread` that cannot be read, by name. One that is no JSON
/// is not among them, as it cannot be kept.
pub(crate) async fn unread(hub: &dyn Hub, thread: &str) -> Result<Vec<String>> {
    let mut names = vec![format!("{ANSWERED}{thread}")];
    for prefix in [WHOLE, DECISION, CHANGE] {
        names.extend(hub.doc_keys(&format!("{prefix}{thread}.")).await?);
    }
    let mut bad = Vec::new();
    for name in names {
        match hub.doc_get(&name).await {
            Ok(Some(doc)) if mend(&name, &doc.value) != Mend::Good => bad.push(name),
            Ok(_) => {}
            Err(HubError::Invalid(why)) => tracing::warn!(name, %why, "not mended"),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(bad)
}

/// Mend each of `names` for the operator's close `request`, once the one before is kept.
pub(crate) async fn anew(hub: &dyn Hub, request: &str, names: &[String]) -> Result<()> {
    for name in names {
        let key = name.strip_prefix(OWN).unwrap_or(name);
        while let Some(doc) = hub.doc_get(name).await? {
            let new = mend(name, &doc.value);
            if new == Mend::Good {
                break;
            }
            write_down(hub, &format!("{UNREAD}{request}.{key}"), &doc.value).await?;
            let done = match new {
                Mend::Anew(new) => written(hub.doc_update(name, new, doc.revision).await)?,
                _ => match hub.doc_delete(name, doc.revision).await {
                    Ok(()) => true,
                    Err(HubError::Conflict { .. }) => false,
                    Err(e) => return Err(e.into()),
                },
            };
            if done {
                break;
            }
        }
    }
    Ok(())
}

/// Whether the operator's close `request` has mended something beside a record.
pub(crate) async fn has_mended(hub: &dyn Hub, request: &str) -> Result<bool> {
    let kept = hub.doc_keys(&format!("{UNREAD}{request}.")).await?;
    Ok(!kept.is_empty())
}

/// What the override's record says of the close `request`, which made the thread's record `after`
/// of `before`. Where it mended something beside it, each of the two is `record`, and `beside` with
/// those documents by name: `null` for one that was removed. One that has no room there is
/// `{"kept": NAME}`, by the document that has it.
pub(crate) async fn changed(
    hub: &dyn Hub,
    request: &str,
    before: Option<Value>,
    after: Value,
) -> Result<(Option<Value>, Value)> {
    let mut kept = hub.doc_keys(&format!("{UNREAD}{request}.")).await?;
    if kept.is_empty() {
        return Ok((before, after));
    }
    kept.sort();
    let size = |value: &Value| value.to_string().len();
    let taken = before.as_ref().map_or(0, size) + size(&after) + 4 * ENVELOPE_ROOM;
    let mut room = MAX_MESSAGE_BYTES.saturating_sub(taken);
    let (mut old, mut new) = (Map::new(), Map::new());
    for copy in kept {
        let Some(doc) = hub.doc_get(&copy).await? else {
            continue;
        };
        let key = copy.strip_prefix(&format!("{UNREAD}{request}."));
        let name = format!("{OWN}{}", key.unwrap_or(&copy));
        let (mut was, mut is) = (doc.value, Value::Null);
        if let Mend::Anew(value) = mend(&name, &was) {
            is = value;
        }
        if size(&was) + size(&is) + 2 * name.len() > room {
            was = json!({ "kept": copy });
            if !is.is_null() {
                is = json!({ "kept": name });
            }
        }
        room = room.saturating_sub(size(&was) + size(&is) + 2 * name.len());
        old.insert(name.clone(), was);
        new.insert(name, is);
    }
    Ok((
        Some(json!({ "record": before, "beside": old })),
        json!({ "record": after, "beside": new }),
    ))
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

    /// What is beside a record stays whole or not at all: no part of it says something else.
    #[test]
    fn what_is_beside_the_record_stays_whole_or_goes() {
        let whole = format!("{WHOLE}{ID}.m-1");
        let decision = format!("{DECISION}{ID}.d-1");
        let line = json!({ "id": "d-1", "at": AT, "line": "Do it.", "by": "owner" });
        let mut struck = line.clone();
        struck["struck_at"] = json!(3);
        for (name, value, new) in [
            (&whole, json!({ "message": message("m-1") }), Mend::Good),
            (
                &whole,
                json!({ "message": message("m-1"), "n": "?" }),
                Mend::Anew(json!({ "message": message("m-1") })),
            ),
            (&whole, json!({ "n": 3 }), Mend::Removed),
            (
                &decision,
                json!({ "decision": line, "of": "?" }),
                Mend::Anew(json!({ "decision": line, "of": 0 })),
            ),
            (
                &decision,
                json!({ "decision": struck, "of": 4 }),
                Mend::Removed,
            ),
            (&format!("{CHANGE}{ID}.c-1"), json!([]), Mend::Removed),
            (&format!("{ANSWERED}{ID}"), json!("yes"), Mend::Removed),
        ] {
            assert_eq!(beside(name), Some(ID));
            assert_eq!(mend(name, &value), new, "{name} {value}");
        }
        assert_eq!(beside("doc.owner.thread.q-0123abcd"), None);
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
