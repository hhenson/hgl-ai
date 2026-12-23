//! The threads on the hub, and the steps from the owner's input to the seat's note. v2's
//! `apply`, `owner_event`, `start_conversation`, `list`, `show_full` (`crates/owner/src/
//! lib.rs`) over the kit's put-if-revision.
//!
//! An input is recorded on its thread first, by revision, so one answer alone is taken;
//! then `evt.owner.answer` or `evt.owner.said` is published, and the unit's own read of
//! that event sends the note. `doc.owner.pending.<request>` holds the input from before
//! the first of these writes until the event is out, so a unit that stopped or lost the
//! hub between them goes on with it.

use hgl_ai_kit::{
    About, Doc, Draft, Hub, HubError, Message, Place, Revision, Seat,
    clock::{parse_stamp, utc_stamp},
    hub::nats::MAX_MESSAGE_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, to_value};

use crate::{
    event::{Ask, Body, Event, Refused, Sender, Signed, fold, note_text, refuse},
    model::{
        self, Answer, Choice, Fate, Left, Limits, OPERATOR, Priority, Thread, check_id,
        conversation_id, derived, parse_issue,
    },
};

pub const RULES: &str = "doc.rules.rules";
pub const ANSWER: &str = "evt.owner.answer";
pub const SAID: &str = "evt.owner.said";
const THREAD: &str = "doc.owner.thread.";
/// How a thread was opened ([`Opened`]). This one and the five below are the unit's own.
const OPENED: &str = "doc.owner.opened.";
/// `<thread>.<message id>`: a message that the record has shortened or dropped ([`Whole`]).
const WHOLE: &str = "doc.owner.whole.";
/// An answer that the record has shortened.
const ANSWERED: &str = "doc.owner.answered.";
const PENDING: &str = "doc.owner.pending.";
/// `<note>`: whose words a note of the unit carries ([`Carried`]).
const NOTE: &str = "doc.owner.note.";
/// Room in the hub's largest message for the envelope and the body's other fields.
const ENVELOPE_ROOM: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Hub(#[from] HubError),
    #[error(transparent)]
    Refused(#[from] Refused),
}

pub type Result<T> = std::result::Result<T, Error>;

/// How a thread was opened: what its record does not hold whole.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Opened {
    /// The message that opened it.
    pub by: String,
    /// The seat that its notes go to, by its parts: a written name can name two.
    pub seat: Seat,
    /// The task that the notes and events of the thread name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<About>,
    /// The question, whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<Ask>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Whole {
    message: model::Message,
    /// Its number in the thread, once the record has dropped it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    n: Option<u64>,
}

/// The owner's words that a note carries: the bridge says what became of it by its id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Carried {
    thread: String,
    message: String,
    /// They are the thread's answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    answer: bool,
}

fn encode<T: Serialize>(v: &T) -> Value {
    to_value(v).expect("a record is JSON")
}

fn decode<T: serde::de::DeserializeOwned>(doc: Doc) -> Result<T> {
    let name = doc.name;
    serde_json::from_value(doc.value)
        .map_err(|e| HubError::Invalid(format!("{name} cannot be read: {e}")).into())
}

async fn read<T: serde::de::DeserializeOwned>(hub: &dyn Hub, name: &str) -> Result<Option<T>> {
    hub.doc_get(name).await?.map(decode).transpose()
}

/// `false`: it was there.
async fn create<T: Serialize>(hub: &dyn Hub, name: &str, value: &T) -> Result<bool> {
    match hub.doc_create(name, encode(value)).await {
        Ok(_) => Ok(true),
        Err(HubError::Conflict { .. }) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// The task of a thread, for its events and notes: never a head, which moves on.
fn task(about: Option<&About>) -> Option<About> {
    let a = about?;
    a.repo.as_ref()?;
    Some(About {
        repo: a.repo.clone(),
        issue: a.issue,
        pr: a.pr,
        ..About::default()
    })
}

// ---- The record ----

async fn thread_doc(hub: &dyn Hub, id: &str) -> Result<Option<(Thread, Revision)>> {
    let Some(doc) = hub.doc_get(&format!("{THREAD}{id}")).await? else {
        return Ok(None);
    };
    let revision = doc.revision;
    Ok(Some((decode(doc)?, revision)))
}

async fn opened(hub: &dyn Hub, id: &str) -> Result<Option<Opened>> {
    read(hub, &format!("{OPENED}{id}")).await
}

/// The record with the question whole: an answer's note and message quote it and the
/// option chosen.
fn with_question(mut t: Thread, opened: Option<&Opened>) -> Thread {
    if let Some(ask) = opened.and_then(|o| o.ask.as_ref()) {
        t.context.clone_from(&ask.context);
        t.question.clone_from(&ask.question);
        t.options.clone_from(&ask.options);
        t.reason.clone_from(&ask.reason);
        t.example.clone_from(&ask.example);
    }
    t
}

/// Keep beside the record what it leaves out, before it is written.
async fn keep(hub: &dyn Hub, id: &str, left: &Left) -> Result<()> {
    let name = |m: &model::Message, n: u64| match &m.id {
        Some(message) => format!("{WHOLE}{id}.{message}"),
        None => format!("{WHOLE}{id}.{n}"),
    };
    for m in left.cut.iter().filter(|m| m.id.is_some()) {
        let whole = Whole {
            message: m.clone(),
            n: None,
        };
        // One that is there is this message, kept before it was shortened.
        create(hub, &name(m, 0), &whole).await?;
    }
    for (n, m) in &left.dropped {
        let name = name(m, *n);
        loop {
            let there = hub.doc_get(&name).await?;
            let revision = there.as_ref().map(|d| d.revision);
            let there = there.map(decode::<Whole>).transpose()?;
            // The text is whole there, and the rest is newer in the record.
            let mut whole = Whole {
                message: m.clone(),
                n: Some(*n),
            };
            if let Some(there) = &there {
                whole.message.body.clone_from(&there.message.body);
            }
            if there.as_ref() == Some(&whole) {
                break;
            }
            let written = match revision {
                Some(r) => hub.doc_update(&name, encode(&whole), r).await,
                None => hub.doc_create(&name, encode(&whole)).await,
            };
            match written {
                Ok(_) => break,
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    if let Some(a) = &left.answer {
        create(hub, &format!("{ANSWERED}{id}"), a).await?;
    }
    Ok(())
}

/// A thread before and after an event, and the revision that has it.
pub struct Recorded {
    /// `None`: the event was recorded before.
    pub before: Option<Value>,
    pub after: Thread,
    pub revision: Revision,
}

/// Whether the event or request `id` is in the thread, also where the record has dropped
/// its message.
async fn has(hub: &dyn Hub, t: &Thread, id: &str) -> Result<bool> {
    if t.has(id) || t.older == 0 {
        return Ok(t.has(id));
    }
    let whole = read::<Whole>(hub, &format!("{WHOLE}{}.{id}", t.id)).await?;
    Ok(whole.and_then(|w| w.n).is_some_and(|n| n < t.older))
}

/// Fold `ev` into the record of its thread, once.
pub async fn record(hub: &dyn Hub, ev: &Event, limits: &Limits) -> Result<Recorded> {
    let name = format!("{THREAD}{}", ev.thread);
    let opened = opened(hub, &ev.thread).await?;
    let seat = opened.as_ref().map(|o| o.seat.written());
    let seat = seat.as_deref().unwrap_or_default();
    loop {
        let old = thread_doc(hub, &ev.thread).await?;
        // A thread's own first event is not a message of a question's record.
        let first = matches!(ev.body, Body::Ask(_) | Body::Start { .. })
            && opened.as_ref().is_some_and(|o| o.by == ev.id);
        let (base, revision) = match old {
            Some((t, revision)) if first || has(hub, &t, &ev.id).await? => {
                return Ok(Recorded {
                    before: None,
                    after: t,
                    revision,
                });
            }
            Some((t, revision)) => (Some(t), Some(revision)),
            None => (None, None),
        };
        let before = base.as_ref().map(encode).unwrap_or(Value::Null);
        let base = base.map(|t| with_question(t, opened.as_ref()));
        let mut after = fold(base.as_ref(), ev, seat)?;
        keep(hub, &ev.thread, &after.bound(limits)).await?;
        let written = match revision {
            Some(r) => hub.doc_update(&name, encode(&after), r).await,
            None => hub.doc_create(&name, encode(&after)).await,
        };
        match written {
            Ok(revision) => {
                return Ok(Recorded {
                    before: Some(before),
                    after,
                    revision,
                });
            }
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

// ---- The agents' words ----

/// Record an `evt.roles.question`, whose body its contract accepts.
pub async fn question(hub: &dyn Hub, msg: &Message, limits: &Limits) -> Result<()> {
    let env = &msg.env;
    let about = env.about.as_ref();
    let thread = about
        .and_then(|a| a.ask.clone())
        .ok_or_else(|| refuse("it names no thread"))?;
    check_id(&thread).map_err(refuse)?;
    let seat = env.from_seat().ok_or_else(|| refuse("it names no seat"))?;
    let body: Body = serde_json::from_value(msg.body.clone()).map_err(|e| refuse(e.to_string()))?;
    let ev = Event {
        thread,
        id: env.id.clone(),
        sender: Sender::Seat(seat.written()),
        at: utc_stamp(env.time),
        seq: Some(msg.place.seq),
        body,
    };
    if let Body::Ask(ask) = &ev.body {
        fold(None, &ev, "")?;
        let how = Opened {
            by: ev.id.clone(),
            seat,
            about: task(about),
            ask: Some(ask.clone()),
        };
        if !create(hub, &format!("{OPENED}{}", ev.thread), &how).await?
            && opened(hub, &ev.thread).await?.map(|o| o.by).as_ref() != Some(&ev.id)
        {
            return Err(refuse(format!("thread {} exists", ev.thread)).into());
        }
    }
    record(hub, &ev, limits).await.map(|_| ())
}

// ---- The owner's words ----

/// The control seat of the rules that a conversation goes to: the one that is asked for,
/// where its role is the controller's or the architect's, or else the controller's.
pub async fn conversation_seat(hub: &dyn Hub, wanted: Option<&str>) -> Result<Seat> {
    let rules = hub.doc_get(RULES).await?;
    let rules = rules.ok_or_else(|| refuse("the rules are not there, so no seat is known"))?;
    let rows = rules.value["seat"].as_array().cloned().unwrap_or_default();
    let found = rows.iter().find(|row| match wanted {
        Some(name) => {
            row["name"] == name && (row["role"] == "controller" || row["role"] == "architect")
        }
        None => row["role"] == "controller",
    });
    match found.and_then(|row| row["name"].as_str()) {
        Some(name) => Ok(Seat::Control { name: name.into() }),
        None if wanted.is_some() => {
            Err(refuse("conversations address the controller or architect").into())
        }
        None => Err(refuse("the rules have no controller seat").into()),
    }
}

/// An input read from `req.owner.answer`, whose body its contract accepts.
struct Input {
    ev: Event,
    signed: Signed,
    /// How a conversation is opened; it is written before its record.
    opening: Option<Opened>,
}

async fn input(hub: &dyn Hub, msg: &Message) -> Result<Input> {
    let bad = |e: serde_json::Error| refuse(e.to_string());
    let body: Body = serde_json::from_value(msg.body.clone()).map_err(bad)?;
    let signed: Signed = serde_json::from_value(msg.body.clone()).map_err(bad)?;
    // The hub lets the faces and the operator alone ask. The operator only relays, and a
    // face has the owner before it.
    match (msg.env.sender == OPERATOR, signed.relayed) {
        (true, false) => {
            return Err(refuse("the operator's request is not marked as relayed").into());
        }
        (false, true) => return Err(refuse("only the operator relays the owner's words").into()),
        _ => {}
    }
    let id = &msg.env.id;
    let (thread, opening) = match &body {
        Body::Start { seat, issue, .. } => {
            let mut salt = 0;
            loop {
                let thread = conversation_id(id, salt);
                match opened(hub, &thread).await? {
                    Some(o) if o.by == *id => break (thread, None),
                    Some(_) => salt += 1,
                    None => {
                        let about = issue.as_deref().and_then(parse_issue);
                        let how = Opened {
                            by: id.clone(),
                            seat: conversation_seat(hub, seat.as_deref()).await?,
                            about: about.map(|(repo, issue)| About {
                                repo: Some(repo),
                                issue: Some(issue),
                                ..About::default()
                            }),
                            ask: None,
                        };
                        break (thread, Some(how));
                    }
                }
            }
        }
        _ => {
            let thread = msg.body["id"].as_str().unwrap_or_default();
            check_id(thread).map_err(refuse)?;
            (thread.to_owned(), None)
        }
    };
    let ev = Event {
        thread,
        id: id.clone(),
        sender: Sender::Owner(signed.clone()),
        at: utc_stamp(msg.env.time),
        seq: None,
        body,
    };
    Ok(Input {
        ev,
        signed,
        opening,
    })
}

/// The note's text, with less of the agent's text where the hub would not take it. The
/// size of the smallest one, where that is too large too.
fn fitting(
    t: &Thread,
    body: &Body,
    signed: &Signed,
    at: &str,
    quote: usize,
) -> std::result::Result<Option<String>, usize> {
    let mut quote = quote;
    loop {
        let Some(text) = note_text(t, body, signed, at, quote) else {
            return Ok(None);
        };
        let size = encode(&text).to_string().len() + ENVELOPE_ROOM;
        if size <= MAX_MESSAGE_BYTES {
            return Ok(Some(text));
        }
        if quote <= 1024 {
            return Err(size);
        }
        quote /= 2;
    }
}

/// Whether the input can be taken, before anything is written: the fold and the note's
/// size (v2's `owner_event`).
async fn check(hub: &dyn Hub, i: &Input, limits: &Limits) -> Result<()> {
    let old = thread_doc(hub, &i.ev.thread).await?.map(|(t, _)| t);
    if let Some(t) = &old
        && has(hub, t, &i.ev.id).await?
    {
        return Ok(());
    }
    let opened = match &i.opening {
        Some(how) => Some(how.clone()),
        None => opened(hub, &i.ev.thread).await?,
    };
    if matches!(i.ev.body, Body::Start { .. }) && old.is_some() {
        return Ok(());
    }
    let old = old.map(|t| with_question(t, opened.as_ref()));
    let seat = opened.as_ref().map(|o| o.seat.written());
    let next = fold(old.as_ref(), &i.ev, seat.as_deref().unwrap_or_default())?;
    if let Err(size) = fitting(&next, &i.ev.body, &i.signed, &i.ev.at, limits.quote) {
        return Err(refuse(format!(
            "too long to deliver: its note would be {size} bytes, over the hub's limit of \
             {MAX_MESSAGE_BYTES}; shorten it by {} bytes or more",
            size - MAX_MESSAGE_BYTES
        ))
        .into());
    }
    Ok(())
}

/// The input's thread, and whether it was recorded before.
#[derive(Debug, PartialEq)]
pub struct Taken {
    pub thread: String,
    pub repeated: bool,
}

/// What becomes of an input.
#[derive(Debug)]
pub enum Outcome {
    Taken(Taken),
    /// It is on the hub and not finished: [`resume`] goes on with it.
    Unfinished(HubError),
}

/// Take one `req.owner.answer`. An `Err` of the hub: nothing is known to be written.
pub async fn take(hub: &dyn Hub, msg: &Message, limits: &Limits) -> Result<Outcome> {
    let i = input(hub, msg).await?;
    check(hub, &i, limits).await?;
    let pending = json!({ "message": msg.to_json(), "place": msg.place });
    create(hub, &pending_name(&msg.env.id), &pending).await?;
    match finish(hub, msg, limits).await {
        Ok(taken) => Ok(Outcome::Taken(taken)),
        Err(Error::Hub(e)) => Ok(Outcome::Unfinished(e)),
        Err(e) => Err(e),
    }
}

fn pending_name(request: &str) -> String {
    format!("{PENDING}{request}")
}

/// The names of the inputs that are not finished.
pub async fn pending(hub: &dyn Hub) -> Result<Vec<String>> {
    Ok(hub.doc_keys(PENDING).await?)
}

/// Go on with the inputs that a stop or a lost hub left between their steps. One that
/// cannot go on stays, for the health check to name, and holds up no other.
pub async fn resume(hub: &dyn Hub, limits: &Limits) -> Result<()> {
    for name in pending(hub).await? {
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        let bytes = doc.value["message"].to_string();
        let place: Place = serde_json::from_value(doc.value["place"].clone())
            .map_err(|e| HubError::Invalid(format!("{name}: {e}")))?;
        let msg = Message::decode(bytes.as_bytes(), place)
            .map_err(|e| HubError::Invalid(format!("{name}: {e}")))?;
        match finish(hub, &msg, limits).await {
            Ok(taken) => tracing::info!(thread = taken.thread, "an unfinished input is recorded"),
            // The thread moved on before it was recorded.
            Err(Error::Refused(why)) => {
                tracing::warn!(request = msg.env.id, %why, "an unfinished input is refused");
            }
            Err(Error::Hub(e @ HubError::Unreachable { .. })) => return Err(e.into()),
            Err(Error::Hub(why)) => {
                tracing::error!(request = msg.env.id, %why, "an input cannot be finished");
            }
        }
    }
    Ok(())
}

/// The steps of an input, each done once however often this runs; then its pending
/// document goes. A refusal is before the first of them.
async fn finish(hub: &dyn Hub, msg: &Message, limits: &Limits) -> Result<Taken> {
    let done = steps(hub, msg, limits).await;
    if !matches!(done, Err(Error::Hub(_))) {
        let name = pending_name(&msg.env.id);
        if let Some(doc) = hub.doc_get(&name).await? {
            match hub.doc_delete(&name, doc.revision).await {
                Ok(()) | Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    done
}

async fn steps(hub: &dyn Hub, msg: &Message, limits: &Limits) -> Result<Taken> {
    let i = input(hub, msg).await?;
    let thread = i.ev.thread.clone();
    if let Some(how) = &i.opening
        && !create(hub, &format!("{OPENED}{thread}"), how).await?
        && opened(hub, &thread).await?.map(|o| o.by).as_ref() != Some(&how.by)
    {
        return Err(HubError::Invalid(format!("{thread} was opened meanwhile")).into());
    }
    let recorded = record(hub, &i.ev, limits).await?;
    let taken = Taken {
        repeated: recorded.before.is_none(),
        thread,
    };
    let how = opened(hub, &taken.thread).await?;
    let Some((kind, body)) = event_body(&i, &recorded.after) else {
        return Ok(taken);
    };
    // Before the event, and so before its note: what becomes of the note finds the words.
    let event = derived("event", &i.ev.id);
    let carried = Carried {
        thread: taken.thread.clone(),
        message: i.ev.id.clone(),
        answer: kind == ANSWER,
    };
    let note = derived("note", &event);
    create(hub, &format!("{NOTE}{note}"), &carried).await?;
    let mut draft = Draft::new(kind, body).id(event);
    if let Some(about) = how.and_then(|o| o.about) {
        draft = draft.about(about);
    }
    let sent = hub.publish(draft).await?;
    placed(hub, &taken.thread, sent.place.seq).await?;
    Ok(taken)
}

/// The record's `seq`: its place in the events' stream once the owner's event has one.
async fn placed(hub: &dyn Hub, id: &str, seq: u64) -> Result<()> {
    while let Some((mut t, revision)) = thread_doc(hub, id).await? {
        if t.seq >= seq {
            break;
        }
        t.seq = seq;
        match hub
            .doc_update(&format!("{THREAD}{id}"), encode(&t), revision)
            .await
        {
            Ok(_) => break,
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// `evt.owner.answer` or `evt.owner.said`; a close is the state of the thread alone.
fn event_body(i: &Input, t: &Thread) -> Option<(&'static str, Value)> {
    let mut b = json!({ "id": t.id });
    let mut set = |field: &str, v: Option<&str>| {
        if let Some(v) = v.filter(|v| !v.is_empty()) {
            b[field] = json!(v);
        }
    };
    set("user", i.signed.user.as_deref());
    set("handle", i.signed.handle.as_deref());
    let kind = match &i.ev.body {
        Body::Answer {
            choice, text, note, ..
        } => {
            set("type", Some("answer"));
            set("choice", Some(choice.as_str()));
            // The option taken, also where the owner accepted the suggested one.
            let taken = t.answer.as_ref().and_then(|a| a.option.as_deref());
            set("option", taken);
            set("text", (*choice == Choice::Other).then_some(text.as_str()));
            set("note", Some(note));
            ANSWER
        }
        Body::OwnerMessage { body } => {
            set("type", Some("owner_message"));
            set("body", Some(body));
            SAID
        }
        Body::Start {
            title, issue, body, ..
        } => {
            set("type", Some("start"));
            set("seat", Some(&t.seat));
            set("title", Some(title.trim()));
            set("issue", issue.as_deref());
            set("body", Some(body));
            SAID
        }
        _ => return None,
    };
    if i.signed.relayed {
        b["relayed"] = json!(true);
    }
    Some((kind, b))
}

/// Send the note that carries the unit's own event `msg` to the thread's seat.
pub async fn deliver(hub: &dyn Hub, msg: &Message, limits: &Limits) -> Result<()> {
    let invalid = |why: String| Error::Hub(HubError::Invalid(why));
    let id = msg.body["id"].as_str().unwrap_or_default();
    let (Some((t, _)), Some(how)) = (thread_doc(hub, id).await?, opened(hub, id).await?) else {
        return Err(invalid(format!("there is no thread {id}")));
    };
    let mut t = with_question(t, Some(&how));
    let body: Body =
        serde_json::from_value(msg.body.clone()).map_err(|e| invalid(e.to_string()))?;
    let signed: Signed =
        serde_json::from_value(msg.body.clone()).map_err(|e| invalid(e.to_string()))?;
    // When the owner said it, not when the event went out.
    let said = |m: &&model::Message| {
        let id = m.id.as_deref();
        id.is_some_and(|id| derived("event", id) == msg.env.id)
    };
    let at = t.messages.iter().find(said).map(|m| m.at.clone());
    let at = at.unwrap_or_else(|| utc_stamp(msg.env.time));
    // The event has the answer whole, which the record may not.
    if let Body::Answer {
        choice,
        option,
        text,
        note,
    } = &body
    {
        t.answer = Some(Answer {
            choice: *choice,
            option: option.clone(),
            text: text.clone(),
            note: note.clone(),
            user: signed.user(),
            handle: signed.handle.clone(),
            at: at.clone(),
            relayed: signed.relayed,
            fate: Fate::default(),
        });
    }
    let answer = matches!(body, Body::Answer { .. });
    let text = match fitting(&t, &body, &signed, &at, limits.quote) {
        Ok(Some(text)) => text,
        Ok(None) => return Err(invalid(format!("{} makes no note", msg.env.kind))),
        Err(size) => return Err(invalid(format!("its note would be {size} bytes"))),
    };
    let mut note = json!({ "text": text });
    if let Some(by) = &signed.handle {
        note["by"] = json!(by);
    }
    let mut about = how.about.clone();
    if answer {
        // The asker's bridge ends its wait by it.
        about.get_or_insert_default().ask = Some(t.id.clone());
    }
    let kind = if answer { "note.answer" } else { "note.said" };
    let mut draft = Draft::new(kind, note).id(derived("note", &msg.env.id));
    if let Some(about) = about {
        draft = draft.about(about);
    }
    hub.send_note_to(&how.seat, draft).await?;
    Ok(())
}

/// Record what became of a note of this unit: `msg` is an `evt.bridge.note`, whose body its
/// contract accepts. One of another unit's note, or of a move, changes nothing: a note that
/// is moved has its end later.
pub async fn ended(hub: &dyn Hub, msg: &Message) -> Result<()> {
    let b = &msg.body;
    let fate = match b["end"].as_str() {
        Some("turn") => {
            let seat: Seat = serde_json::from_value(b["seat"].clone())
                .map_err(|e| refuse(format!("its seat cannot be read: {e}")))?;
            Fate {
                taken_by: Some(seat.written()),
                taken_at: Some(utc_stamp(msg.env.time)),
                dropped: None,
            }
        }
        Some("drop") => Fate {
            dropped: Some(match b["reason"].as_str() {
                Some("cleared") | None => "the seat was cleared".into(),
                Some(why) => why.into(),
            }),
            ..Fate::default()
        },
        _ => return Ok(()),
    };
    // An end of a note that the hub no longer held names neither.
    if b["sender"].as_str().is_some_and(|s| s != "owner") {
        return Ok(());
    }
    let note = b["note"].as_str().unwrap_or_default();
    let Some(carried) = read::<Carried>(hub, &format!("{NOTE}{note}")).await? else {
        return Ok(());
    };
    while !mark(hub, &carried, &fate).await? {}
    Ok(())
}

/// Write `fate` where the words are, once. `false`: something was written meanwhile.
async fn mark(hub: &dyn Hub, of: &Carried, fate: &Fate) -> Result<bool> {
    let set = |there: &mut Fate| {
        let new = !there.known();
        if new {
            there.clone_from(fate);
        }
        new
    };
    let Some((mut t, revision)) = thread_doc(hub, &of.thread).await? else {
        return Ok(true);
    };
    let is = |m: &model::Message| m.id.as_deref() == Some(&of.message);
    let kept = t.messages.iter_mut().find(|m| is(m));
    let dropped = kept.is_none();
    let mut new = kept.is_some_and(|m| set(&mut m.fate));
    if let Some(a) = t.answer.as_mut().filter(|_| of.answer) {
        new |= set(&mut a.fate);
    }
    let name = format!("{THREAD}{}", of.thread);
    if new && !written(hub.doc_update(&name, encode(&t), revision).await)? {
        return Ok(false);
    }
    if !dropped {
        return Ok(true);
    }
    // The record no longer holds the message.
    let name = format!("{WHOLE}{}.{}", of.thread, of.message);
    let Some(doc) = hub.doc_get(&name).await? else {
        return Ok(true);
    };
    let revision = doc.revision;
    let mut whole: Whole = decode(doc)?;
    if !set(&mut whole.message.fate) {
        return Ok(true);
    }
    written(hub.doc_update(&name, encode(&whole), revision).await)
}

/// `false`: another write was first.
fn written(done: hgl_ai_kit::hub::Result<Revision>) -> Result<bool> {
    match done {
        Ok(_) => Ok(true),
        Err(HubError::Conflict { .. }) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

// ---- Reads ----

/// Every thread, newest first. One that cannot be read is named and left out.
pub async fn list(hub: &dyn Hub) -> Result<(Vec<Thread>, Vec<String>)> {
    let (mut all, mut bad) = (Vec::new(), Vec::new());
    for name in hub.doc_keys(THREAD).await? {
        match read::<Thread>(hub, &name).await {
            Ok(Some(t)) => all.push(t),
            Ok(None) => {}
            Err(Error::Hub(HubError::Invalid(why))) => bad.push(why),
            Err(e) => return Err(e),
        }
    }
    all.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
    Ok((all, bad))
}

/// Open questions first, by priority then age; then the rest, newest first.
pub fn by_urgency(mut v: Vec<Thread>) -> Vec<Thread> {
    v.sort_by(|a, b| {
        let key = |t: &Thread| (!t.is_open(), t.priority.unwrap_or(Priority::P3));
        key(a).cmp(&key(b)).then_with(|| {
            if a.is_open() {
                a.created_at.cmp(&b.created_at)
            } else {
                b.updated_at.cmp(&a.updated_at)
            }
        })
    });
    v
}

/// The whole thread, every message and every word. The bridge of a control seat's turn may
/// read the record alone: the thread is then as the record has it, still marked as partial.
pub async fn show_full(hub: &dyn Hub, id: &str) -> Result<Option<Thread>> {
    check_id(id).map_err(refuse)?;
    let Some((t, _)) = thread_doc(hub, id).await? else {
        return Ok(None);
    };
    if !t.partial() {
        return Ok(Some(t));
    }
    match whole(hub, t.clone()).await {
        Ok(whole) => Ok(Some(whole)),
        Err(Error::Hub(e @ HubError::Unreachable { .. })) => Err(e.into()),
        Err(why) => {
            tracing::warn!(thread = id, %why, "only the record can be read here");
            Ok(Some(t))
        }
    }
}

async fn whole(hub: &dyn Hub, t: Thread) -> Result<Thread> {
    let id = t.id.clone();
    let mut t = with_question(t, opened(hub, &id).await?.as_ref());
    let mut dropped = Vec::new();
    for name in hub.doc_keys(&format!("{WHOLE}{id}.")).await? {
        let Some(whole) = read::<Whole>(hub, &name).await? else {
            continue;
        };
        let kept = t.messages.iter_mut().find(|m| m.id == whole.message.id);
        match (kept, whole.n) {
            (Some(m), _) => m.body = whole.message.body,
            (None, Some(n)) if n < t.older => dropped.push((n, whole.message)),
            // Of an event that was refused in the end.
            _ => {}
        }
    }
    if let Some(a) = read::<Answer>(hub, &format!("{ANSWERED}{id}")).await? {
        let fate = t.answer.take().map(|a| a.fate).unwrap_or_default();
        t.answer = Some(Answer { fate, ..a });
    }
    dropped.sort_by_key(|(n, _)| *n);
    t.older -= dropped.len() as u64;
    let kept = std::mem::take(&mut t.messages);
    t.messages = dropped.into_iter().map(|(_, m)| m).chain(kept).collect();
    t.cut = t.older > 0;
    Ok(t)
}

/// The list's line: v2's, with the time that the thread was opened, in UTC.
pub fn line(t: &Thread) -> String {
    let opened = parse_stamp(&t.created_at)
        .map(|at| at.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| t.created_at.clone());
    format!("{}\t{opened}", t.line())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ThreadKind, ThreadState};

    #[test]
    fn urgency_order() {
        let t = |id: &str, p: Option<Priority>, st: ThreadState, at: &str| Thread {
            id: id.into(),
            kind: ThreadKind::Question,
            title: id.into(),
            issue: None,
            priority: p,
            state: st,
            seat: "claude".into(),
            created_at: at.into(),
            updated_at: at.into(),
            context: String::new(),
            question: "q".into(),
            options: vec![],
            suggested: None,
            reason: String::new(),
            example: String::new(),
            answer: None,
            messages: vec![],
            seq: 1,
            older: 0,
            cut: false,
        };
        let v = by_urgency(vec![
            t("q-00000001", Some(Priority::P3), ThreadState::Open, "1"),
            t("q-00000002", Some(Priority::P1), ThreadState::Answered, "9"),
            t("q-00000003", Some(Priority::P1), ThreadState::Open, "5"),
            t("q-00000004", Some(Priority::P1), ThreadState::Open, "2"),
            t("q-00000005", None, ThreadState::Closed, "8"),
        ]);
        let ids: Vec<&str> = v.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "q-00000004",
                "q-00000003",
                "q-00000001",
                "q-00000002",
                "q-00000005"
            ]
        );
    }
}
