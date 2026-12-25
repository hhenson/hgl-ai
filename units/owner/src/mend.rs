//! A thread's record that cannot be read, or that its contract refuses. The lander takes no
//! such record, so one stops every landing. The way out `close` writes it anew from what can
//! still be read; the override's record has the one before. It does the same for what is kept
//! beside a record, as one that cannot be read there stops each write that has to use it.

use std::collections::BTreeMap;

use hgl_ai_kit::{Hub, HubError, hub::nats::MAX_MESSAGE_BYTES};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::{
    gate::forget,
    import::answer_decision,
    model::{
        Answer, Change, Decision, Message, OWNER, Thread, ThreadKind, ThreadState, decision_id,
        derived,
    },
    schema,
    store::{
        ANSWERED, CHANGE, DECISION, Dropped, ENVELOPE_ROOM, Opened, Result, WHOLE, Whole, encode,
        places, write_down, written,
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

/// What [`one_each`] did.
#[derive(Default)]
pub(crate) struct Renamed {
    /// Several messages had one id.
    pub any: bool,
    /// Those of them that the record had dropped, as they are to be kept now, by the document's name.
    pub moved: Vec<(String, Whole)>,
}

/// Give each message of `t` an id of its own, for the operator's close `request`. Where several have
/// one id, also one that the record dropped before, [`twins`] says which keeps it. Another keeps its
/// words under a new id, and the same one again goes.
pub(crate) async fn one_each(hub: &dyn Hub, t: &mut Thread, request: &str) -> Result<Renamed> {
    let mut count = BTreeMap::new();
    for id in t.messages.iter().flat_map(|m| m.id.clone()) {
        *count.entry(id).or_insert(0) += 1;
    }
    let mut done = Renamed::default();
    let mut decisions = None;
    for (id, count) in count {
        if count == 1 && t.older == 0 {
            continue;
        }
        let name = format!("{WHOLE}{}.{id}", t.id);
        // As it was before this close, which can have mended it before it was stopped.
        let key = name.strip_prefix(OWN).unwrap_or(&name);
        let kept = match beside_as(hub, &format!("{UNREAD}{request}.{key}")).await? {
            Some(was) => was,
            None => beside_as(hub, &name).await?.flatten(),
        };
        // Where the record dropped it, and has none that is the same.
        let place = kept.as_ref().and_then(|(message, n)| {
            let n = n.as_u64().filter(|n| *n < t.older)?;
            let whole = Whole {
                message: message.clone(),
                n: Some(n),
            };
            let mut there = t.messages.iter().filter(|m| m.id.as_ref() == Some(&id));
            // One with no id can be kept by its number, and gets another key.
            let gone = message.id.is_some()
                && is_its_own(&name, &whole, &[], t.older)
                && !there.any(|m| m.is_of(message));
            gone.then_some(n)
        });
        if count == 1 && place.is_none() {
            continue;
        }
        done.any = true;
        if decisions.is_none() {
            let mut all = t.decisions.clone();
            all.extend(dropped(hub, t).await?);
            decisions = Some(all);
        }
        let kept = kept.map(|(kept, _)| kept);
        let all = decisions.as_deref().unwrap_or_default();
        let mut rests = Vec::new();
        for d in all.iter().filter(|d| d.message.as_ref() == Some(&id)) {
            let decided = places(hub, t, &|other| d.came_by(other), &|m| d.is_said_in(m)).await?;
            // Where that is in doubt, only the first message is surely from before it.
            let decided = decided.map_or(Some(0), |all| all.into_iter().map(|(n, _)| n).min());
            rests.push((d, decided));
        }
        let (others, again) = twins(t, &rests, &id, kept.as_ref(), place);
        let mut tries = 0;
        for i in others {
            let Some(m) = t.messages.get(i) else {
                // The dropped one, whose place stays.
                if let Some(kept) = &kept {
                    let message = renamed(hub, t, kept, request, &mut tries, place).await?;
                    let new = message.id.as_deref().unwrap_or_default();
                    let name = format!("{WHOLE}{}.{new}", t.id);
                    done.moved.push((name, Whole { message, n: place }));
                }
                continue;
            };
            let mut m = m.clone();
            // Its whole words go with it, out of the document that the holder of the id gets.
            if let Some(kept) = kept.as_ref().filter(|kept| m.is_of(kept)) {
                m.body.clone_from(&kept.body);
                m.links.clone_from(&kept.links);
            }
            t.messages[i] = renamed(hub, t, &m, request, &mut tries, None).await?;
        }
        for i in again.into_iter().rev() {
            t.messages.remove(i);
        }
    }
    Ok(done)
}

/// The message `m` of `t` under a new id, which neither the close `request` has nor anything else.
/// `tries` is how many were tried. `place` is its number where the record has dropped it.
async fn renamed(
    hub: &dyn Hub,
    t: &Thread,
    m: &Message,
    request: &str,
    tries: &mut u64,
    place: Option<u64>,
) -> Result<Message> {
    let id = m.id.as_deref().unwrap_or_default();
    loop {
        let new = derived("message-again", &format!("{}.{id}.{tries}", t.id));
        *tries += 1;
        // The close's own message has the request's id.
        if new == request || t.has(&new) {
            continue;
        }
        let mut named = Message {
            id: Some(new.clone()),
            ..m.clone()
        };
        // The links of an imported decision go by its id.
        if !named.may_link() {
            named.links.clear();
        }
        let Some(there) = beside_as(hub, &format!("{WHOLE}{}.{new}", t.id)).await? else {
            return Ok(named);
        };
        // One of another message is taken, also of one with the same words that the record dropped
        // before. This one can be there from a try before.
        let here = |n: &Value| match place {
            Some(_) => n.as_u64() == place,
            None => n.is_null() || n.as_u64().is_some_and(|n| n >= t.older),
        };
        if there.is_some_and(|(there, n)| named.is_of(&there) && here(&n)) {
            return Ok(named);
        }
    }
}

/// The decisions that the record `t` has dropped, without those that cannot be read: the close
/// removes them.
async fn dropped(hub: &dyn Hub, t: &Thread) -> Result<Vec<Decision>> {
    let mut all = Vec::new();
    for name in hub.doc_keys(&format!("{DECISION}{}.", t.id)).await? {
        let doc = match hub.doc_get(&name).await {
            Err(HubError::Invalid(_)) => continue,
            doc => doc?,
        };
        let Some(doc) = doc else {
            continue;
        };
        let there = serde_json::from_value::<Decision>(doc.value["decision"].clone()).ok();
        // One that the record has is newer there.
        let own = |d: &Decision| key(&name) == Some(d.id.as_str()) && t.decision(&d.id).is_none();
        all.extend(there.filter(own));
    }
    Ok(all)
}

/// The message that is kept as the document `name`, and its number there: `None` with no document,
/// and `Some(None)` where it cannot be read.
async fn beside_as(hub: &dyn Hub, name: &str) -> Result<Option<Option<(Message, Value)>>> {
    match hub.doc_get(name).await {
        Ok(doc) => Ok(doc.map(|doc| {
            let message = serde_json::from_value(doc.value["message"].clone()).ok()?;
            Some((message, doc.value["n"].clone()))
        })),
        Err(HubError::Invalid(_)) => Ok(Some(None)),
        Err(e) => Err(e.into()),
    }
}

/// The messages of `t` with this `id` that need another one, and those that are there again.
/// `rests` are the decisions that rest on it, also the dropped ones, each with the number of its own
/// message where it has one. The owner's message keeps the id before a seat's, as a decision, the
/// answer's note and the owner's words that a note carries go by it. One that was said after a decision
/// which rests on that id does not: then a seat's keeps it, whose words are never told as the
/// decision's. Of several it is the answer itself, where the answer's decision
/// names it, as both have one time. Then the one that is `kept` whole by it, then one from before the
/// time of each decision that rests on it, then the answer where no decision does, and then the first.
/// `gone` is the number in the thread of the one that is `kept`, where the record has dropped it. Then
/// it is one of them, and is given as the one after the last message.
fn twins(
    t: &Thread,
    rests: &[(&Decision, Option<u64>)],
    id: &str,
    kept: Option<&Message>,
    gone: Option<u64>,
) -> (Vec<usize>, Vec<usize>) {
    // Any other decision has its own time, and its message was said before.
    let answers = [decision_id(id), answer_decision(&t.id)];
    let (of_answer, of_others): (Vec<_>, Vec<_>) =
        rests.iter().partition(|(d, _)| answers.contains(&d.id));
    let none = of_answer.is_empty() && of_others.is_empty();
    let answer = t.answer.as_ref().filter(|_| none);
    let mut all: Vec<_> = t.messages.iter().enumerate().collect();
    all.retain(|(_, m)| m.id.as_deref() == Some(id));
    let end = t.messages.len();
    if let Some(kept) = kept.filter(|_| gone.is_some()) {
        all.insert(0, (end, kept));
    }
    let after = |i: usize, m: &Message, d: &Decision, decided: Option<u64>| {
        let place = gone.filter(|_| i == end).unwrap_or(t.older + i as u64);
        decided.is_some_and(|decided| place > decided) || m.at > d.at
    };
    // The first of those with the least.
    let own = all.iter().min_by_key(|(i, m)| {
        let owners = m.sender == OWNER;
        let answers = of_answer.iter().any(|(d, _)| d.at == m.at);
        let fits = answers || !of_others.iter().any(|(d, at)| after(*i, m, d, *at));
        (
            !(owners && fits),
            owners && !fits,
            !answers,
            !kept.is_some_and(|kept| m.is_of(kept)),
            of_others.iter().any(|(d, _)| m.at >= d.at),
            answer.is_none_or(|a| a.at != m.at),
        )
    });
    let Some(&(own, holder)) = own else {
        return Default::default();
    };
    let mut there = vec![holder];
    let (mut others, mut again) = (Vec::new(), Vec::new());
    for (i, m) in all.into_iter().filter(|(i, _)| *i != own) {
        if there.iter().any(|there| m.is_of(there)) {
            again.push(i);
        } else {
            there.push(m);
            others.push(i);
        }
    }
    again.retain(|i| *i < end);
    (others, again)
}

// ---- Beside the record ----

/// `<request>.<key>`: the document `doc.owner.<key>` that could not be read, as it was before the
/// operator's close `request` mended it. It stays.
const UNREAD: &str = "doc.owner.unread.";
/// `<request>.<key>`: the same document as that close leaves it; none where there is none then. It
/// stays too.
const MENDED: &str = "doc.owner.mended.";
const OWN: &str = "doc.owner.";

/// The thread beside whose record the document `name` is kept.
pub(crate) fn beside(name: &str) -> Option<&str> {
    let mut all = [WHOLE, DECISION, CHANGE, ANSWERED].into_iter();
    let key = all.find_map(|prefix| name.strip_prefix(prefix))?;
    key.split('.').next()
}

/// Whether `whole`, kept as the document `name`, is the message of that key, and the same as that one
/// is in `messages`, whose first has the number `older`.
pub(crate) fn is_its_own(name: &str, whole: &Whole, messages: &[Message], older: u64) -> bool {
    let (Some(key), message) = (key(name), &whole.message) else {
        return false;
    };
    let linked = message.links.is_empty() || message.may_link();
    if let Some(id) = &message.id {
        let there = messages.iter().find(|m| m.id.as_deref() == Some(key));
        return id == key && there.map_or(linked, |m| m.is_of(message));
    }
    // One with no id is kept by its number, and was dropped, or is about to be.
    let Some(n) = number(key).filter(|n| whole.n == Some(*n)) else {
        return false;
    };
    let Some(at) = n.checked_sub(older) else {
        return linked;
    };
    let there = usize::try_from(at).ok().and_then(|at| messages.get(at));
    there.is_some_and(|m| m.id.is_none() && m.is_of(message))
}

/// Before the number in the key of a message that has no id: no id has a dot, so none is such a key.
/// It was the number alone before, which can be the id of another.
pub(crate) const NUMBERED: &str = "n.";

/// The number of the message with no id that is kept by `key`: `n.<number>`, more after a dot where
/// that was taken, or the number alone.
fn number(key: &str) -> Option<u64> {
    let digits = match key.strip_prefix(NUMBERED) {
        Some(rest) => rest.split('.').next()?,
        None => key,
    };
    let n = digits.parse::<u64>().ok()?;
    (n.to_string() == digits).then_some(n)
}

/// What the document `name` beside a record is kept by there: the id of a message, say.
fn key(name: &str) -> Option<&str> {
    let mut all = [WHOLE, DECISION, CHANGE].into_iter();
    let rest = all.find_map(|prefix| name.strip_prefix(prefix))?;
    rest.split_once('.').map(|(_, key)| key)
}

/// What becomes of a document beside a record.
#[derive(Debug, PartialEq)]
enum Mend {
    /// It can be read and is what its key says, so it stays.
    Good,
    Anew(Value),
    Removed,
}

/// A message or a decision stays only as a whole: with a part of it left out it could say
/// something else, such as that a struck decision stands. One of another key, or that is
/// not the same in the record `t`, goes. What is lost of its place in the thread is
/// left out, unless its key has it.
fn mend(name: &str, value: &Value, t: &Thread) -> Mend {
    fn read<T: DeserializeOwned>(value: &Value) -> Option<T> {
        serde_json::from_value(value.clone()).ok()
    }
    let (good, new) = if name.starts_with(WHOLE) {
        let own = |whole: &Whole| is_its_own(name, whole, &t.messages, t.older);
        let new = read::<Message>(&value["message"]).map(|message| {
            // The key has the number of one with no id.
            let of_key = key(name).filter(|_| message.id.is_none()).and_then(number);
            let n = value["n"].as_u64().or(of_key);
            Whole { message, n }
        });
        let good = read::<Whole>(value).is_some_and(|whole| own(&whole));
        (good, new.filter(own).as_ref().map(encode))
    } else if name.starts_with(DECISION) {
        // Any that the record has is newer.
        let own = |d: &Decision| key(name) == Some(d.id.as_str());
        let new = read::<Decision>(&value["decision"]).filter(own);
        let good = new.is_some() && read::<Dropped>(value).is_some();
        let new = new.map(|decision| {
            let of = value["of"].as_u64().unwrap_or_default();
            encode(&Dropped { decision, of })
        });
        (good, new)
    } else if name.starts_with(CHANGE) {
        let own = |c: &Change| key(name) == Some(c.id.as_str());
        (read::<Change>(value).is_some_and(|c| own(&c)), None)
    } else {
        let own = |whole: &Answer| t.answer.as_ref().is_none_or(|a| a.is_of(whole));
        (read::<Answer>(value).is_some_and(|a| own(&a)), None)
    };
    match (good, new) {
        (true, _) => Mend::Good,
        (false, Some(new)) => Mend::Anew(new),
        (false, None) => Mend::Removed,
    }
}

/// The documents beside the record `t` that cannot be read or are not what their key says, by name.
/// One that is no JSON is not among them, as it cannot be kept.
pub(crate) async fn unread(hub: &dyn Hub, t: &Thread) -> Result<Vec<String>> {
    let thread = &t.id;
    let mut names = vec![format!("{ANSWERED}{thread}")];
    for prefix in [WHOLE, DECISION, CHANGE] {
        names.extend(hub.doc_keys(&format!("{prefix}{thread}.")).await?);
    }
    let mut bad = Vec::new();
    for name in names {
        match hub.doc_get(&name).await {
            Ok(Some(doc)) if mend(&name, &doc.value, t) != Mend::Good => bad.push(name),
            Ok(_) => {}
            Err(HubError::Invalid(why)) => tracing::warn!(name, %why, "not mended"),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(bad)
}

/// Mend each of `names`, which are beside the record `t`, for the operator's close `request`, once
/// the one before is kept.
pub(crate) async fn anew(hub: &dyn Hub, request: &str, t: &Thread, names: &[String]) -> Result<()> {
    for name in names {
        let key = name.strip_prefix(OWN).unwrap_or(name);
        while let Some(doc) = hub.doc_get(name).await? {
            let new = mend(name, &doc.value, t);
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

/// Write down each document that the close `request` mended as it is now: right before the close
/// writes the thread, as what the record drops is kept there too.
pub(crate) async fn settled(hub: &dyn Hub, request: &str) -> Result<()> {
    let of = format!("{UNREAD}{request}.");
    for copy in hub.doc_keys(&of).await? {
        let key = copy.strip_prefix(&of).unwrap_or(&copy);
        let name = format!("{MENDED}{request}.{key}");
        match hub.doc_get(&format!("{OWN}{key}")).await? {
            Some(doc) => write_down(hub, &name, &doc.value).await?,
            None => forget(hub, &name).await?,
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
/// those documents by name: `null` for one that the close left removed. One that has no room there
/// is `{"kept": NAME}`, by the document that has it.
pub(crate) async fn changed(
    hub: &dyn Hub,
    request: &str,
    before: Option<Value>,
    after: Value,
) -> Result<(Option<Value>, Value)> {
    let of = format!("{UNREAD}{request}.");
    let mut kept = hub.doc_keys(&of).await?;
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
        let key = copy.strip_prefix(&of).unwrap_or(&copy);
        let name = format!("{OWN}{key}");
        let mended = format!("{MENDED}{request}.{key}");
        let left = hub.doc_get(&mended).await?;
        let (mut was, mut is) = (doc.value, left.map_or(Value::Null, |doc| doc.value));
        if size(&was) + size(&is) + 2 * name.len() > room {
            was = json!({ "kept": copy });
            if !is.is_null() {
                is = json!({ "kept": mended });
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

    /// Of the messages with one id the owner's keeps it, then the one that is kept by it, then the
    /// first. The same one again is one.
    #[test]
    fn one_message_keeps_the_id() {
        let seats = |body: &str| {
            let mut m = message("m-1");
            m["sender"] = json!("seat-a");
            m["body"] = json!(body);
            m
        };
        let later = |mut m: Value| {
            m["at"] = json!("20261224T110000Z");
            m
        };
        let (own, one, two) = (message("m-1"), seats("One."), seats("Two."));
        let then = later(own.clone());
        let mut last = own.clone();
        last["at"] = json!("20261224T120000Z");
        let (cites, answers) = ("d-1".to_owned(), decision_id("m-1"));
        for (id, all, kept, others, again) in [
            (
                &cites,
                vec![&one, &own, &one, &own],
                Some(&one),
                vec![0],
                vec![2, 3],
            ),
            (&cites, vec![&one, &two], Some(&two), vec![0], vec![]),
            (&cites, vec![&one, &two, &two], None, vec![1], vec![2]),
            // The owner said it after the decision, so it is not what that one rests on.
            (&cites, vec![&last, &one], None, vec![0], vec![]),
            // A decision rests on what was said before it. The answer's is of the same time.
            (&cites, vec![&own, &then], Some(&own), vec![1], vec![]),
            (&cites, vec![&then, &own], None, vec![0], vec![]),
            (&answers, vec![&own, &then], Some(&own), vec![0], vec![]),
            (
                &answer_decision(ID),
                vec![&own, &then],
                None,
                vec![0],
                vec![],
            ),
        ] {
            let decision = json!([{ "id": id, "at": then["at"], "line": "So.", "by": "owner",
                "message": "m-1" }]);
            let raw = json!({ "messages": all, "decisions": decision });
            let t = mended(ID, &raw, None, AT).unwrap();
            assert_eq!(t.messages.len(), all.len());
            let rests: Vec<_> = t.decisions.iter().map(|d| (d, None)).collect();
            let kept: Option<Message> = kept.map(|m| serde_json::from_value(m.clone()).unwrap());
            assert_eq!(
                twins(&t, &rests, "m-1", kept.as_ref(), None),
                (others, again),
                "{raw}"
            );
        }
    }

    /// What is beside a record stays whole or not at all: no part of it says something else.
    #[test]
    fn what_is_beside_the_record_stays_whole_or_goes() {
        let whole = format!("{WHOLE}{ID}.m-1");
        let decision = format!("{DECISION}{ID}.d-1");
        let line = json!({ "id": "d-1", "at": AT, "line": "Do it.", "by": "owner" });
        let mut legacy = message("m-1");
        legacy.as_object_mut().unwrap().remove("id");
        let by_id = format!("{WHOLE}{ID}.123");
        let not_dropped = format!("{WHOLE}{ID}.124");
        let numbered = format!("{WHOLE}{ID}.n.123");
        let t = json!({ "older": 124, "messages": [message("m-1"), message("123")] });
        let t = mended(ID, &t, None, AT).unwrap();
        let mut seats = message("m-1");
        seats["sender"] = json!("seat-a");
        let mut dropped = message("m-2");
        dropped["links"] = json!([{ "to": "demo#99", "text": "x".repeat(1100) }]);
        let mut seats_link = dropped.clone();
        seats_link["sender"] = json!("seat-a");
        let by_other = format!("{WHOLE}{ID}.m-2");
        let imported = crate::model::decision_message("dec-1");
        let by_decision = format!("{WHOLE}{ID}.{imported}");
        let imported = json!({ "id": imported, "sender": "owner", "at": AT,
            "body": "Decision dec-1: So.", "links": [{ "to": "demo#99" }] });
        let mut signed = imported.clone();
        signed["user"] = json!("github:o");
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
            // The words of another message, and of another sender.
            (
                &whole,
                json!({ "message": message("m-9"), "n": 0 }),
                Mend::Removed,
            ),
            (&whole, json!({ "message": seats, "n": "?" }), Mend::Removed),
            (
                &format!("{DECISION}{ID}.d-2"),
                json!({ "decision": line, "of": 4 }),
                Mend::Removed,
            ),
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
            // The owner's words have no links, but for a decision that was brought in.
            (
                &by_other,
                json!({ "message": dropped, "n": 3 }),
                Mend::Removed,
            ),
            (
                &by_other,
                json!({ "message": seats_link, "n": 3 }),
                Mend::Good,
            ),
            (
                &by_decision,
                json!({ "message": imported, "n": 3 }),
                Mend::Good,
            ),
            // The owner said the same here, under the same id.
            (
                &by_decision,
                json!({ "message": signed, "n": 3 }),
                Mend::Removed,
            ),
            // One with no id, by the number that it was dropped with, also where that is the id of
            // another message by now.
            (&by_id, json!({ "message": legacy, "n": 123 }), Mend::Good),
            (
                &by_id,
                json!({ "message": legacy, "n": "?" }),
                Mend::Anew(json!({ "message": legacy, "n": 123 })),
            ),
            (&by_id, json!({ "message": legacy, "n": 3 }), Mend::Removed),
            (
                &not_dropped,
                json!({ "message": legacy, "n": 124 }),
                Mend::Removed,
            ),
            (
                &numbered,
                json!({ "message": legacy, "n": 123 }),
                Mend::Good,
            ),
            (&format!("{CHANGE}{ID}.c-1"), json!([]), Mend::Removed),
            (&format!("{ANSWERED}{ID}"), json!("yes"), Mend::Removed),
        ] {
            assert_eq!(beside(name), Some(ID));
            assert_eq!(mend(name, &value, &t), new, "{name} {value}");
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
