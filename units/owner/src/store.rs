//! The threads on the hub, and the steps from the owner's input to the seat's note. v2's
//! `apply`, `owner_event`, `start_conversation`, `list`, `show_full` (`crates/owner/src/
//! lib.rs`) over the kit's put-if-revision.
//!
//! An input is recorded on its thread first, by revision, so one answer alone is taken;
//! then `evt.owner.answer` or `evt.owner.said` is published, and the unit's own read of
//! that event sends the note. `doc.owner.pending.<request>` holds the input from before
//! the first of these writes until the event is out, so a unit that stopped or lost the
//! hub between them goes on with it.
//!
//! A decision goes the same way to `evt.owner.decided`, which sends no note. What that event
//! says is fixed in the pending document before the record is written, since the record then
//! no longer shows what a correction changed.
//!
//! The owner's tap on a proposal or on a plain button is an input too, and its steps are the gate's
//! ([`crate::gate`]).
//!
//! Words of the terminal are recorded on the thread of their day, and that is all: they have
//! no event and no note.

use futures::future::join_all;
use hgl_ai_kit::{
    About, Doc, Draft, HeldDocs, Hub, HubError, Message, Place, Revision, Seat,
    clock::{parse_stamp, utc_stamp},
    hub::nats::{MAX_DOC_BYTES, MAX_MESSAGE_BYTES},
    redact::redact,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, to_value};

use crate::{
    event::{
        Ask, Body, Event, Opens, Refused, Sender, Signed, closed_note_text, fold, note_text,
        refuse, title_line,
    },
    gate,
    import::{answer_decision, mark_id},
    kept,
    links::Links,
    mend,
    model::{
        self, Answer, Change, ChangeKind, Choice, Decision, DecisionRef, Fate, Leave, Left, Limits,
        OPERATOR, OWNER, Priority, Speaker, Thread, ThreadKind, ThreadState, Via, check_id,
        conversation_id, derived, parse_issue,
    },
    release::{Cut, RELEASE, Release, YES},
    way::close,
};

pub const RULES: &str = "doc.rules.rules";
pub const ANSWER: &str = "evt.owner.answer";
pub const SAID: &str = "evt.owner.said";
pub const RELEASE_QUESTION: &str = "evt.release.question";
/// The deputy's role, and its name where its section of the rules states none.
pub(crate) const DEPUTY: &str = "deputy";
pub(crate) const DECIDED: &str = "evt.owner.decided";
pub const THREAD: &str = "doc.owner.thread.";
/// How a thread was opened ([`Opened`]). This one and the seven below are the unit's own.
pub const OPENED: &str = "doc.owner.opened.";
/// `<thread>.<message id>`: a message that the record has shortened or dropped ([`Whole`]).
pub(crate) const WHOLE: &str = "doc.owner.whole.";
/// An answer that the record has shortened.
pub(crate) const ANSWERED: &str = "doc.owner.answered.";
/// `<thread>.<decision>`: a decision that the record has dropped ([`Dropped`]).
pub(crate) const DECISION: &str = "doc.owner.decision.";
/// `<thread>.<change>`: a change that the record has dropped.
pub(crate) const CHANGE: &str = "doc.owner.change.";
pub(crate) const PENDING: &str = "doc.owner.pending.";
/// `<note>`: whose words a note of the unit carries ([`Carried`]).
pub(crate) const NOTE: &str = "doc.owner.note.";
/// Room in the hub's largest message for the envelope and the body's other fields.
pub const ENVELOPE_ROOM: usize = 4096;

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
    /// It is the deputy's thread, whatever the rules say later.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deputy: bool,
    /// The task that the notes and events of the thread name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<About>,
    /// The question, whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<Ask>,
    /// A thread of v2: the digest of what came in ([`crate::import`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import: Option<String>,
    /// It has its end in v2, so it is v2's no more.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ended: bool,
    /// Unit release asked, about this version and commit. `seat` is then its name, and no
    /// note goes there: it reads the event of the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<Cut>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Whole {
    pub message: model::Message,
    /// Its number in the thread, once the record has dropped it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u64>,
}

/// A decision as the record had it last.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Dropped {
    pub decision: Decision,
    /// The record's revision that had it: a later one is newer.
    pub of: u64,
}

/// The owner's words that a note carries: the bridge says what became of it by its id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Carried {
    pub thread: String,
    pub message: String,
    /// They are the thread's answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub answer: bool,
    /// The row of the menu that the deputy is to answer with; `None`: the menu's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The proposal that passed them on: what became of the note goes there, and not on the
    /// owner's message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<String>,
}

pub(crate) fn encode<T: Serialize>(v: &T) -> Value {
    to_value(v).expect("a record is JSON")
}

pub(crate) fn decode<T: serde::de::DeserializeOwned>(doc: Doc) -> Result<T> {
    let name = doc.name;
    serde_json::from_value(doc.value).map_err(|e| {
        let mut why = format!("{name} cannot be read: {e}");
        if let Some(id) = name.strip_prefix(THREAD) {
            why = match check_id(id) {
                Ok(()) => format!("{why} ({} mends it)", close(id)),
                Err(_) => no_key(id),
            };
        } else if let Some(id) = mend::beside(&name) {
            why = format!("{why} ({} mends it)", close(id));
        }
        HubError::Invalid(why).into()
    })
}

/// Why the record under the key `id`, which is of no thread, stops the landings. The way out
/// `close` cannot name such a key.
pub(crate) fn no_key(id: &str) -> String {
    format!(
        "{THREAD}{id} is the key of no thread, so nothing lands, and no command removes it yet: \
         tell of it on hgl-ai#4779"
    )
}

/// What is wrong with the record `doc` as the hub has it, for a reader that goes by the
/// contract, as the lander does: a null, say, is lost once the record is read.
fn flaw(doc: &Doc) -> Option<String> {
    let id = doc.name.strip_prefix(THREAD)?;
    if check_id(id).is_err() {
        return Some(no_key(id));
    }
    let bad = mend::readable(&doc.value, id).is_none();
    bad.then(|| {
        format!(
            "{} is not the doc.owner.thread.v1 of its key, so nothing lands ({} mends it)",
            doc.name,
            close(id)
        )
    })
}

/// The refusal of what v3 cannot do in the thread `id`, which is v2's.
pub(crate) fn v2s(id: &str) -> Refused {
    refuse(format!(
        "{id} is v2's until v2 is retired. Once v2 is gone, {} ends it",
        close(id)
    ))
}

pub(crate) async fn read<T: serde::de::DeserializeOwned>(
    hub: &dyn Hub,
    name: &str,
) -> Result<Option<T>> {
    hub.doc_get(name).await?.map(decode).transpose()
}

/// `false`: it was there.
pub(crate) async fn create<T: Serialize>(hub: &dyn Hub, name: &str, value: &T) -> Result<bool> {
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

pub(crate) async fn thread_doc(hub: &dyn Hub, id: &str) -> Result<Option<(Thread, Revision)>> {
    let Some(doc) = hub.doc_get(&format!("{THREAD}{id}")).await? else {
        return Ok(None);
    };
    let revision = doc.revision;
    Ok(Some((record_of(doc, id)?, revision)))
}

/// The thread `id` of its record `doc`. The words of another thread that stands there are not its.
fn record_of(doc: Doc, id: &str) -> Result<Thread> {
    let t: Thread = decode(doc)?;
    if t.id != id {
        let why = match check_id(id) {
            Ok(()) => format!(
                "{THREAD}{id} cannot be read: it holds the thread {} ({} mends it)",
                t.id,
                close(id)
            ),
            Err(_) => no_key(id),
        };
        return Err(HubError::Invalid(why).into());
    }
    Ok(t)
}

pub(crate) async fn opened(hub: &dyn Hub, id: &str) -> Result<Option<Opened>> {
    Ok(opened_at(hub, id).await?.map(|(how, _)| how))
}

/// How a thread was opened, and the revision that says it.
pub(crate) async fn opened_at(hub: &dyn Hub, id: &str) -> Result<Option<(Opened, Revision)>> {
    let Some(doc) = hub.doc_get(&format!("{OPENED}{id}")).await? else {
        return Ok(None);
    };
    let revision = doc.revision;
    let mut how: Opened = decode(doc)?;
    // One written before its repository was checked: the hub takes no message about it.
    how.about = how.about.filter(|about| about.check().is_ok());
    Ok(Some((how, revision)))
}

/// Write `value` over `revision`, or where nothing is yet.
pub(crate) async fn put<T: Serialize>(
    hub: &dyn Hub,
    name: &str,
    value: &T,
    revision: Option<Revision>,
) -> Result<()> {
    match revision {
        Some(r) => hub.doc_update(name, encode(value), r).await?,
        None => hub.doc_create(name, encode(value)).await?,
    };
    Ok(())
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

/// The message kept as the document `name`, and its revision. One that is not the message of its
/// key, or not the same as in `messages`, whose first has the number `older`, is an error: its words
/// would become those of another.
async fn whole_at(
    hub: &dyn Hub,
    name: &str,
    messages: &[model::Message],
    older: u64,
) -> Result<Option<(Whole, Revision)>> {
    let Some(doc) = hub.doc_get(name).await? else {
        return Ok(None);
    };
    let revision = doc.revision;
    let whole: Whole = decode(doc)?;
    if !mend::is_its_own(name, &whole, messages, older) {
        return Err(not_its_own(name));
    }
    Ok(Some((whole, revision)))
}

fn not_its_own(name: &str) -> Error {
    let way = close(mend::beside(name).unwrap_or_default());
    HubError::Invalid(format!(
        "{name} holds the words of another ({way} mends it)"
    ))
    .into()
}

/// Before a message of the thread `id` is kept by its own id `key`: move the one with no id that was
/// kept by that number before, so that both stay. `older` is the number of the record's first
/// message. What is no such message stays, for [`whole_at`] to refuse.
async fn make_room(hub: &dyn Hub, id: &str, key: &str, older: u64) -> Result<()> {
    let name = format!("{WHOLE}{id}.{key}");
    // Only a number can be such a key.
    if key.parse::<u64>().is_err() {
        return Ok(());
    }
    while let Some(doc) = hub.doc_get(&name).await? {
        let whole = serde_json::from_value::<Whole>(doc.value.clone());
        let moves = |w: &Whole| w.message.id.is_none() && mend::is_its_own(&name, w, &[], older);
        if !whole.is_ok_and(|whole| moves(&whole)) {
            break;
        }
        // Where a stop came before the delete, one of them has the copy. One that has something else
        // stays, and the next is tried.
        let first = format!("{WHOLE}{id}.{}{key}", mend::NUMBERED);
        let mut to = first.clone();
        for n in 0u64.. {
            let there = match create(hub, &to, &doc.value).await? {
                true => break,
                false => hub.doc_get(&to).await?,
            };
            if there.is_some_and(|there| there.value == doc.value) {
                break;
            }
            to = format!("{first}.{n}");
        }
        match hub.doc_delete(&name, doc.revision).await {
            Ok(()) => break,
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Keep beside the record what it leaves out, before it is written over `of`.
pub(crate) async fn keep(hub: &dyn Hub, id: &str, left: &Left, of: Option<Revision>) -> Result<()> {
    for c in &left.changes {
        create(hub, &format!("{CHANGE}{id}.{}", c.id), c).await?;
    }
    let of = of.map_or(0, |r| r.0);
    for d in &left.decisions {
        let name = format!("{DECISION}{id}.{}", d.id);
        let dropped = Dropped {
            decision: d.clone(),
            of,
        };
        if create(hub, &name, &dropped).await? {
            continue;
        }
        // It was dropped before, and brought back since.
        while let Some(doc) = hub.doc_get(&name).await? {
            let revision = doc.revision;
            if decode::<Dropped>(doc)?.of >= of
                || written(hub.doc_update(&name, encode(&dropped), revision).await)?
            {
                break;
            }
        }
    }
    for m in &left.cut {
        // One with no id is kept once it is dropped.
        let Some(message) = &m.id else {
            continue;
        };
        let whole = Whole {
            message: m.clone(),
            n: None,
        };
        // One that is there is this message, kept before it was shortened.
        let name = format!("{WHOLE}{id}.{message}");
        make_room(hub, id, message, left.older).await?;
        if !create(hub, &name, &whole).await? {
            whole_at(hub, &name, std::slice::from_ref(m), 0).await?;
        }
    }
    for (n, m) in &left.dropped {
        let (name, first) = match &m.id {
            Some(message) => {
                make_room(hub, id, message, left.older).await?;
                (format!("{WHOLE}{id}.{message}"), 0)
            }
            None => (format!("{WHOLE}{id}.{}{n}", mend::NUMBERED), *n),
        };
        loop {
            let there = whole_at(hub, &name, std::slice::from_ref(m), first).await?;
            let revision = there.as_ref().map(|(_, r)| *r);
            let there = there.map(|(whole, _)| whole);
            // The text is whole there, and the rest is newer in the record.
            let mut whole = Whole {
                message: m.clone(),
                n: Some(*n),
            };
            if let Some(there) = &there {
                whole.message.body.clone_from(&there.message.body);
                whole.message.links.clone_from(&there.message.links);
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
        let name = format!("{ANSWERED}{id}");
        if !create(hub, &name, a).await?
            && let Some(there) = read::<Answer>(hub, &name).await?
            && !a.is_of(&there)
        {
            return Err(not_its_own(&name));
        }
    }
    // The last, as this is the end of an act: nothing before it can fail any more.
    for p in &left.proposals {
        gate::keep(hub, id, p).await?;
    }
    Ok(())
}

/// Before the first record of `t`: take the number from each message that an import which was
/// stopped left there, and that `t` does not have.
pub(crate) async fn unplace(hub: &dyn Hub, t: &Thread) -> Result<()> {
    for name in hub.doc_keys(&format!("{WHOLE}{}.", t.id)).await? {
        while let Some(doc) = hub.doc_get(&name).await? {
            let revision = doc.revision;
            let mut whole: Whole = decode(doc)?;
            let own = whole.message.id.as_deref().is_some_and(|id| t.has(id));
            if own || whole.n.take().is_none() {
                break;
            }
            if written(hub.doc_update(&name, encode(&whole), revision).await)? {
                break;
            }
        }
    }
    Ok(())
}

/// A thread before and after an event, and the revision that has it.
pub struct Recorded {
    /// `None`: the event was recorded before.
    pub before: Option<Value>,
    pub after: Thread,
    pub revision: Revision,
    notify: Option<Notify>,
}

/// Whether the event or request `id` is in the thread, also where the record has dropped
/// its message.
async fn has(hub: &dyn Hub, t: &Thread, id: &str) -> Result<bool> {
    if t.has(id) || t.older == 0 {
        return Ok(t.has(id));
    }
    let whole = read::<Whole>(hub, &format!("{WHOLE}{}.{id}", t.id)).await?;
    let whole = whole.filter(|w| w.message.id.as_deref() == Some(id));
    Ok(whole.and_then(|w| w.n).is_some_and(|n| n < t.older))
}

/// The thread with the decision `id` in it, also where the record has dropped that one.
async fn with_decision(hub: &dyn Hub, mut t: Thread, id: &str) -> Result<Thread> {
    if t.cut && t.decision(id).is_none() {
        let dropped = read::<Dropped>(hub, &format!("{DECISION}{}.{id}", t.id)).await?;
        t.decisions.extend(dropped.map(|d| d.decision));
    }
    Ok(t)
}

/// Whether `t`, which `how` opened, is a thread of v2, which takes the words for it
/// ([`crate::import`]), also where the record has dropped the message that says so.
pub(crate) async fn is_v2s(hub: &dyn Hub, t: &Thread, how: Option<&Opened>) -> Result<bool> {
    if t.is_v2s() {
        return Ok(true);
    }
    if t.older == 0 || how.is_none_or(|how| how.import.is_none() || how.ended) {
        return Ok(false);
    }
    Ok(match t.state {
        // One that has its end in v2 came in with it, and no thread of v2 opens again here.
        ThreadState::Open => true,
        // Closed here, or in v2 before the opening said so.
        ThreadState::Closed => whole(hub, t.clone()).await?.is_v2s(),
        _ => false,
    })
}

/// What `ev` is folded into: the question whole, and the decision that `ev` changes. Refused
/// where the thread is v2's, but for the operator's close.
async fn base(hub: &dyn Hub, t: Thread, ev: &Event, opened: Option<&Opened>) -> Result<Thread> {
    if !matches!(ev.body, Body::Closed { .. }) && is_v2s(hub, &t, opened).await? {
        return Err(refuse(format!(
            "{} is v2's until v2 is retired: answer it there, and what is said there comes in \
             with the next import. Once v2 is gone, {} ends it",
            t.id,
            close(&t.id)
        ))
        .into());
    }
    let t = with_question(t, opened);
    match &ev.body {
        Body::Correct { decision, .. } | Body::Strike { decision } => {
            with_decision(hub, t, decision).await
        }
        _ => Ok(t),
    }
}

/// Whether the seat that sent `msg` may speak in the thread that `how` opened: in the
/// deputy's the deputy alone answers. It is known by its role, which its bridge stamps, so
/// also under a new name. In the thread of a release its unit alone speaks, and it speaks in
/// no other. [`question`] also hears a seat to which a question of the deputy's thread was
/// passed ([`gate::passed_to`]).
fn may_speak(how: Option<&Opened>, msg: &Message) -> std::result::Result<(), Refused> {
    let unit = msg.env.kind == RELEASE_QUESTION;
    if how.is_some_and(|how| how.release.is_some() != unit) {
        return Err(refuse(match unit {
            true => "the thread is no question of unit release",
            false => "in the question of a release its unit alone speaks",
        }));
    }
    if how.is_none_or(|how| !how.deputy) || msg.env.role.as_deref() == Some(DEPUTY) {
        return Ok(());
    }
    let from = msg.env.from_seat().map(|seat| seat.written());
    Err(refuse(format!(
        "in the deputy's thread the deputy alone answers, not {}",
        from.unwrap_or_default()
    )))
}

/// The record that the operator's close writes over, as the hub has it.
struct Raw {
    value: Value,
    /// It cannot be read, so it was mended.
    broken: bool,
    /// Dropped messages that get a new id ([`mend::one_each`]).
    moved: Vec<(String, Whole)>,
}

/// The record that `ev` is folded into. For the operator's close one that cannot be read is
/// mended, and each is given as the hub has it too.
async fn at_hand(
    hub: &dyn Hub,
    ev: &Event,
    opened: Option<&Opened>,
) -> Result<Option<(Thread, Revision, Option<Raw>)>> {
    if !matches!(ev.body, Body::Closed { .. }) {
        let there = thread_doc(hub, &ev.thread).await?;
        return Ok(there.map(|(t, revision)| (t, revision, None)));
    }
    let Some(doc) = hub.doc_get(&format!("{THREAD}{}", ev.thread)).await? else {
        return Ok(None);
    };
    let (mut t, mut broken) = match mend::readable(&doc.value, &ev.thread) {
        Some(t) => (t, false),
        None => (mend::mended(&ev.thread, &doc.value, opened, &ev.at)?, true),
    };
    // Two under one id cannot both be kept beside the record, which would stop this close too.
    let renamed = mend::one_each(hub, &mut t, &ev.id).await?;
    broken |= renamed.any;
    let raw = Raw {
        value: doc.value,
        broken,
        moved: renamed.moved,
    };
    Ok(Some((t, doc.revision, Some(raw))))
}

/// `<request>`: what the operator's close `request` writes ([`Closing`]).
const CLOSING: &str = "doc.owner.closing.";
/// `<request>`: the thread's record that it writes over, as the hub had it.
const CLOSED_OVER: &str = "doc.owner.closed-over.";
/// `<request>`: the kit's own record of an override.
const OVERRIDE: &str = "doc.owner.override.";

/// How many revisions after its [`Closing`] a close looks for its own write, at most.
const NEAR: u64 = 32;

/// The seat waiting on an open question that an operator's close ends, to send `note.answer`
/// with `closed` true.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Notify {
    seat: Seat,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    deputy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    about: Option<About>,
}

/// The rewrite of a close, written down before it is done. So the close can still say what it
/// changed where the answer to its write was lost, or a stop came before the override's record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Closing {
    /// The revision that it writes over.
    of: u64,
    after: Thread,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notify: Option<Notify>,
}

/// What the operator's close changed.
pub struct Closed {
    /// The records before and after, as the override's record has them: each with what was mended
    /// beside it, where something was ([`mend::changed`]).
    pub before: Option<Value>,
    pub after: Value,
    /// `None`: later writes have pushed it out of the hub's history, or nearly.
    pub revision: Option<u64>,
    /// The thread as it is now.
    pub now: Thread,
}

/// Write `value` as the document `name`, whatever is there.
pub(crate) async fn write_down(hub: &dyn Hub, name: &str, value: &Value) -> Result<()> {
    loop {
        let done = match hub.doc_get(name).await? {
            Some(there) if there.value == *value => return Ok(()),
            Some(there) => hub.doc_update(name, value.clone(), there.revision).await,
            None => hub.doc_create(name, value.clone()).await,
        };
        if written(done)? {
            return Ok(());
        }
    }
}

/// The seat waiting on `base` where `base` is an open question whose answer would send a
/// `note.answer`.
async fn waiter(hub: &dyn Hub, base: &Thread, how: &Opened) -> Result<Option<Notify>> {
    if base.kind != ThreadKind::Question || !base.is_open() || how.release.is_some() {
        return Ok(None);
    }
    if how.import.is_some() && !how.ended {
        return Ok(None);
    }
    if is_v2s(hub, base, Some(how)).await? {
        return Ok(None);
    }
    Ok(Some(Notify {
        seat: how.seat.clone(),
        deputy: how.deputy,
        about: how.about.clone(),
    }))
}

/// Tell the seat waiting on an open question that the operator closed it without an answer
/// (hgl-ai#4731): one `note.answer` with `closed` true, no `by` and no `evt.owner.answer`.
async fn send_closed_note(
    hub: &dyn Hub,
    thread: &str,
    request: &str,
    reason: &str,
    notify: &Notify,
    limits: &Limits,
) -> Result<()> {
    let text = closed_note_text(thread, reason, limits.quote);
    let body = json!({ "text": text, "closed": true });
    let mut about = notify.about.clone().unwrap_or_default();
    about.ask = Some(thread.to_owned());
    let draft = Draft::new("note.answer", body)
        .id(derived("close-note", request))
        .about(about);
    let seat = seat_for(hub, notify.deputy, &notify.seat).await?;
    hub.send_note_to(&seat, draft).await?;
    Ok(())
}

/// The record that the close `request` writes over the revision `of`, which is `before`: the one
/// that it wrote down first, where it comes again.
async fn closing(
    hub: &dyn Hub,
    request: &str,
    of: Revision,
    before: &Value,
    after: Thread,
    notify: Option<Notify>,
) -> Result<(Thread, Option<Notify>)> {
    let name = format!("{CLOSING}{request}");
    if let Some(there) = read::<Closing>(hub, &name).await?
        && there.of == of.0
    {
        return Ok((there.after, there.notify));
    }
    write_down(hub, &format!("{CLOSED_OVER}{request}"), before).await?;
    let closing = Closing {
        of: of.0,
        after,
        notify,
    };
    write_down(hub, &name, &encode(&closing)).await?;
    Ok((closing.after, closing.notify))
}

/// The operator's close `ev`, and what it changed, also where it was done before. For an open
/// question that a seat waits on, it sends one `note.answer` with `closed` true.
pub async fn close_thread(hub: &dyn Hub, ev: &Event, limits: &Limits) -> Result<Closed> {
    // What earlier ones wrote down goes once the kit has their records.
    for name in hub.doc_keys(CLOSING).await? {
        let request = name.strip_prefix(CLOSING).unwrap_or_default();
        let recorded = format!("{OVERRIDE}{request}");
        if request != ev.id && hub.doc_get(&recorded).await?.is_some() {
            gate::forget(hub, &format!("{CLOSED_OVER}{request}")).await?;
            gate::forget(hub, &name).await?;
        }
    }
    let Recorded {
        before,
        after: now,
        revision,
        mut notify,
    } = record(hub, ev, limits).await?;
    let there = match before {
        Some(_) => None,
        None => hub.doc_get(&format!("{CLOSING}{}", ev.id)).await?,
    };
    let closed = if let Some(there) = there {
        let written_down = there.revision;
        let closing: Closing = decode(there)?;
        notify = closing.notify;
        let after = encode(&closing.after);
        let over = hub.doc_get(&format!("{CLOSED_OVER}{}", ev.id)).await?;
        // The first write after the one that the close writes over is its own. That is known only
        // while the hub still has the older one, as it drops the oldest first.
        let name = format!("{THREAD}{}", ev.thread);
        let mut at = None;
        let of = hub.doc_get_at(&name, Revision(closing.of)).await?;
        if of.is_some() {
            // The record is written right after `closing`, and the bucket counts them together. So
            // what was written in it before does not count here.
            let last = revision.0.min(written_down.0 + NEAR);
            for n in written_down.0 + 1..=last {
                if let Some(doc) = hub.doc_get_at(&name, Revision(n)).await? {
                    at = (doc.value == after).then_some(n);
                    break;
                }
            }
        }
        let before = over.map(|doc| doc.value);
        let (before, after) = mend::changed(hub, &ev.id, before, after).await?;
        Closed {
            before,
            after,
            revision: at,
            now,
        }
    } else {
        let (before, after) = mend::changed(hub, &ev.id, before, encode(&now)).await?;
        Closed {
            before,
            after,
            revision: Some(revision.0),
            now,
        }
    };
    if let (Some(notify), Body::Closed { reason, .. }) = (notify, &ev.body) {
        send_closed_note(hub, &ev.thread, &ev.id, reason, &notify, limits).await?;
    }
    Ok(closed)
}

/// Fold `ev` into the record of its thread, once.
pub async fn record(hub: &dyn Hub, ev: &Event, limits: &Limits) -> Result<Recorded> {
    let name = format!("{THREAD}{}", ev.thread);
    let opened = match opened(hub, &ev.thread).await {
        // The way out does not need it.
        Err(Error::Hub(HubError::Invalid(why))) if matches!(ev.body, Body::Closed { .. }) => {
            tracing::warn!(thread = ev.thread, %why, "closed without how it was opened");
            None
        }
        read => read?,
    };
    let seat = opened.as_ref().map(|o| o.seat.written());
    let seat = seat.as_deref().unwrap_or_default();
    loop {
        let mut ev = ev.clone();
        let mut raw = None;
        let old = at_hand(hub, &ev, opened.as_ref()).await?;
        let old = old.map(|(t, revision, there)| {
            raw = there;
            (t, revision)
        });
        let mut unread = Vec::new();
        if let Body::Closed { mended, .. } = &mut ev.body {
            if let Some((t, _)) = &old {
                unread = mend::unread(hub, t).await?;
            }
            // Also what this close mended before it was stopped.
            let beside = !unread.is_empty() || mend::has_mended(hub, &ev.id).await?;
            let broken = beside || raw.as_ref().is_some_and(|raw| raw.broken);
            *mended = match &old {
                Some((t, _)) if !broken => gate::has_lost(hub, t, &ev.id).await?,
                _ => broken,
            };
        }
        let ev = &ev;
        // A close that comes again has written down what it writes. Another message with its id
        // would make it one that is done.
        if raw.is_some()
            && let Some((t, _)) = &old
            && has(hub, t, &ev.id).await?
            && hub.doc_get(&format!("{CLOSING}{}", ev.id)).await?.is_none()
        {
            let why = "a message of the thread has the id of this request: ask under another";
            return Err(refuse(why).into());
        }
        // A thread's own first event is not a message of a question's record.
        let first = matches!(
            ev.body,
            Body::Ask(_) | Body::Start { .. } | Body::Act { .. }
        ) && opened.as_ref().is_some_and(|o| o.by == ev.id);
        let (base, revision) = match old {
            Some((t, revision)) if first || has(hub, &t, &ev.id).await? => {
                return Ok(Recorded {
                    before: None,
                    after: t,
                    revision,
                    notify: None,
                });
            }
            Some((t, revision)) => (Some(t), Some(revision)),
            None => (None, None),
        };
        let (before, moved) = raw.map(|raw| (raw.value, raw.moved)).unzip();
        let before = before.or_else(|| base.as_ref().map(encode));
        let before = before.unwrap_or(Value::Null);
        let base = match base {
            Some(t) => Some(self::base(hub, t, ev, opened.as_ref()).await?),
            None => None,
        };
        let mut after = fold(base.as_ref(), ev, seat)?;
        let notify = match (&ev.body, &base, &opened) {
            (Body::Closed { .. }, Some(base), Some(how)) => waiter(hub, base, how).await?,
            _ => None,
        };
        // It has no issue that would name its repository.
        if let Some(how) = opened.as_ref().filter(|how| how.release.is_some()) {
            let repo = how.about.as_ref().and_then(|about| about.repo.clone());
            after.projects.extend(repo);
        }
        if let (Some(base), Some(of)) = (&base, revision)
            && let Some(event) = decided(hub, ev, base, &after).await?
        {
            plan(hub, &ev.id, &event, of).await?;
        }
        // Before `keep`, which reads what is there. The close has a record to end by now.
        for (name, whole) in moved.iter().flatten() {
            // It is there where this close comes again.
            create(hub, name, whole).await?;
        }
        if let Some(base) = &base {
            mend::anew(hub, &ev.id, base, &unread).await?;
        }
        // With every card, also one that the record drops now.
        let all = matches!(ev.body, Body::Closed { .. }).then(|| after.clone());
        keep(hub, &ev.thread, &after.bound(limits), revision).await?;
        let (after, notify) = if let (Some(all), Some(of)) = (all, revision) {
            // Once all else is kept: a close that is refused there has ended no act. The thread is
            // then shown with what is beside its record.
            let beside = gate::end_lost(hub, &all, &ev.id).await?;
            after.cut |= beside;
            mend::settled(hub, &ev.id).await?;
            closing(hub, &ev.id, of, &before, after, notify).await?
        } else {
            (after, notify)
        };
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
                    notify,
                });
            }
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

// ---- Decisions and changes ----

/// The message `id` of `t`, whole, also where the record has dropped it.
pub(crate) async fn message(hub: &dyn Hub, t: &Thread, id: &str) -> Result<Option<model::Message>> {
    let kept = t.messages.iter().find(|m| m.id.as_deref() == Some(id));
    let name = format!("{WHOLE}{}.{id}", t.id);
    let whole = match t.partial() {
        true => whole_at(hub, &name, &t.messages, t.older).await?,
        false => None,
    };
    let whole = whole.map(|(whole, _)| whole);
    let whole = whole.filter(|whole| whole.message.id.as_deref() == Some(id));
    Ok(match (kept, whole) {
        (Some(m), Some(whole)) => Some(model::Message {
            body: whole.message.body,
            links: whole.message.links,
            ..m.clone()
        }),
        (Some(m), None) => Some(m.clone()),
        (None, Some(whole)) if whole.n.is_some_and(|n| n < t.older) => Some(whole.message),
        (None, _) => None,
    })
}

/// How many bytes of the message `m` of `t`, by the id that the decision `d` rests on, it can be told
/// with again. `None` where that cannot be what it was made with, as the record was damaged: it was
/// said after the decision, its place or the decision's own message is in doubt, or the decision was
/// first told with another.
async fn sure(
    hub: &dyn Hub,
    t: &Thread,
    m: &model::Message,
    d: &Decision,
) -> Result<Option<usize>> {
    if m.at > d.at {
        return Ok(None);
    }
    let all = m.body.len();
    let id = m.id.as_deref().unwrap_or_default();
    // Of one second, the places tell.
    let said = places(hub, t, &|other| other == id, &|_| true).await?;
    let decided = places(hub, t, &|other| d.came_by(other), &|m| d.is_said_in(m)).await?;
    let request = match (said.as_deref(), decided.as_deref()) {
        // An import makes it of the answer, and names the message of that time.
        (Some([_]), Some([])) if d.id == answer_decision(&t.id) => {
            return Ok((m.at == d.at).then_some(all));
        }
        // The deputy's came by no message. Any other has lost its own.
        (Some([_]), Some([])) => match gate::act_of(hub, &t.id, d).await? {
            Some(act) => act,
            None => return Ok(None),
        },
        (Some([(said, _)]), Some([(decided, own)])) if said <= decided => own.clone(),
        _ => return Ok(None),
    };
    let told = match hub.fetch(&derived("event", &request)).await {
        Ok(told) => told.filter(|told| told.env.kind == DECIDED),
        Err(e @ HubError::Unreachable { .. }) => return Err(e.into()),
        Err(_) => None,
    };
    // The hub drops an event in time. An imported decision has none, nor has an answer's.
    Ok(told.map_or(Some(all), |told| told_with(&told.body, m)))
}

/// How many bytes of the words of `m` the event `told` of a decision has; `None` where it was told with
/// another message, or with other words.
fn told_with(told: &Value, m: &model::Message) -> Option<usize> {
    let first = &told["message"];
    if first["id"] != json!(m.id) || first["at"] != json!(m.at) {
        return None;
    }
    // The words say nothing of whether they were cut: the same event is made of these.
    let mut again = told.clone();
    again["message"]["text"] = json!(m.body);
    let cut = clip(&mut again, m.body.len());
    let text = first["text"].as_str().unwrap_or_default();
    let same = again["message"]["text"] == *text;
    let marker = if cut { model::CLIPPED.len() } else { 0 };
    same.then(|| text.len().saturating_sub(marker))
}

/// Cut the text of the message in the event `b` to its first `sure` bytes, and to what the hub's largest
/// message holds. Whether any was cut.
fn clip(b: &mut Value, sure: usize) -> bool {
    // Each byte cut is one byte or more of the encoded text.
    let over = (b.to_string().len() + 2 * ENVELOPE_ROOM).saturating_sub(MAX_MESSAGE_BYTES);
    let mut text = b["message"]["text"].as_str().unwrap_or_default().to_owned();
    let mut max = text.len().saturating_sub(over);
    if sure < text.len() {
        max = max.min(sure + model::CLIPPED.len());
    }
    let cut = model::shorten_with(&mut text, max, model::CLIPPED);
    if cut {
        b["message"]["text"] = json!(text);
    }
    cut
}

/// The numbers in `t` of the messages whose id `is` the one, each with that id: in the record, and
/// where the record has dropped one. `None` where one is in doubt: it is not `fit` to be that message,
/// or it is kept beside the record with no number of a dropped one, and is not the whole one of the
/// record's either.
pub(crate) async fn places(
    hub: &dyn Hub,
    t: &Thread,
    is: &(dyn Fn(&str) -> bool + Send + Sync),
    fit: &(dyn Fn(&model::Message) -> bool + Send + Sync),
) -> Result<Option<Vec<(u64, String)>>> {
    let mut all = Vec::new();
    for (n, m) in (t.older..).zip(&t.messages) {
        if let Some(id) = m.id.as_ref().filter(|id| is(id)) {
            if !fit(m) {
                return Ok(None);
            }
            all.push((n, id.clone()));
        }
    }
    if t.older == 0 {
        return Ok(Some(all));
    }
    let of = format!("{WHOLE}{}.", t.id);
    for name in hub.doc_keys(&of).await? {
        let Some(id) = name.strip_prefix(&of).filter(|id| is(id)) else {
            continue;
        };
        let whole = match hub.doc_get(&name).await {
            Ok(None) => continue,
            Ok(Some(doc)) => serde_json::from_value::<Whole>(doc.value).ok(),
            Err(HubError::Invalid(_)) => None,
            Err(e) => return Err(e.into()),
        };
        let Some(Whole { message, n }) = whole else {
            return Ok(None);
        };
        if message.id.as_deref() != Some(id) || !fit(&message) {
            return Ok(None);
        }
        match n.filter(|n| *n < t.older) {
            Some(n) => all.push((n, id.to_owned())),
            None => {
                let mut there = t.messages.iter().filter(|m| m.id.as_deref() == Some(id));
                if !there.any(|m| m.is_of(&message)) {
                    return Ok(None);
                }
            }
        }
    }
    Ok(Some(all))
}

/// The body of `evt.owner.decided` for `ev`, which makes `after` of `base`; `None` where
/// `ev` is no decision. Refused where it names a message or a decision that is not there.
pub(crate) async fn decided(
    hub: &dyn Hub,
    ev: &Event,
    base: &Thread,
    after: &Thread,
) -> Result<Option<Value>> {
    let what = match &ev.body {
        Body::Decide { .. } => "decided",
        Body::Correct { .. } => "corrected",
        Body::Strike { .. } => "struck",
        _ => return Ok(None),
    };
    let id = ev.body.decision(&ev.id).unwrap_or_default();
    let Some(d) = after.decision(&id) else {
        return Err(refuse(format!("no decision {id} in {}", after.id)).into());
    };
    let mut b = json!({ "id": id, "thread": after.id, "what": what, "line": d.line, "by": d.by });
    if let Some(issue) = &d.issue {
        b["issue"] = json!(issue);
    }
    let was = base.decision(&id).and_then(|d| d.issue.as_ref());
    if let Some(was) = was.filter(|was| Some(*was) != d.issue.as_ref()) {
        b["was_issue"] = json!(was);
    }
    if let Some(older) = &d.replaces {
        if what == "decided" {
            replaceable(hub, older).await?;
        }
        b["replaces"] = json!(older);
    }
    let Some(message) = &d.message else {
        return Ok(Some(b));
    };
    let there = self::message(hub, base, message).await?;
    let sure = match &there {
        Some(m) if what != "decided" => sure(hub, base, m, d).await?,
        there => there.as_ref().map(|m| m.body.len()),
    };
    match (there, sure) {
        (Some(m), Some(sure)) if m.sender == OWNER => {
            b["message"] = json!({ "id": message, "text": m.body, "at": m.at });
            if let Some(handle) = &m.handle {
                b["message"]["handle"] = json!(handle);
            }
            clip(&mut b, sure);
        }
        _ if what != "decided" => {}
        (Some(_), _) => return Err(refuse(format!("message {message} is not the owner's")).into()),
        (None, _) => return Err(refuse(format!("no message {message} in {}", after.id)).into()),
    }
    Ok(Some(b))
}

/// Refused where `older` is not there, or another decision has replaced it.
pub(crate) async fn replaceable(hub: &dyn Hub, older: &DecisionRef) -> Result<()> {
    let there = match thread_doc(hub, &older.thread).await? {
        Some((t, _)) => with_decision(hub, t, &older.id).await?,
        None => return Err(refuse(format!("no thread {}", older.thread)).into()),
    };
    match there.decision(&older.id).map(|d| &d.replaced_by) {
        Some(None) => Ok(()),
        Some(Some(by)) => Err(refuse(format!("{older} is replaced already, by {by}")).into()),
        None => Err(refuse(format!("no decision {} in {}", older.id, older.thread)).into()),
    }
}

/// Fix what the event of `request` says before the record's revision `of` is written over.
async fn plan(hub: &dyn Hub, request: &str, event: &Value, of: Revision) -> Result<()> {
    let name = pending_name(request);
    // Without the document the input is finished, and the record's write finds that.
    while let Some(doc) = hub.doc_get(&name).await? {
        let mut value = doc.value;
        if value["of"].as_u64().is_some_and(|there| there >= of.0) {
            break;
        }
        value["event"] = event.clone();
        value["of"] = json!(of.0);
        if written(hub.doc_update(&name, value, doc.revision).await)? {
            break;
        }
    }
    Ok(())
}

/// Mark the decision `older` as replaced by `newer` in its own thread, once.
pub(crate) async fn replace(
    hub: &dyn Hub,
    older: &DecisionRef,
    newer: &DecisionRef,
    limits: &Limits,
) -> Result<()> {
    while let Some((t, revision)) = thread_doc(hub, &older.thread).await? {
        let mut t = with_decision(hub, t, &older.id).await?;
        // The first one stands, where two came at once.
        let Some(d) = t
            .touch_decision(&older.id)
            .filter(|d| d.replaced_by.is_none())
        else {
            break;
        };
        d.replaced_by = Some(newer.clone());
        keep(hub, &older.thread, &t.bound(limits), Some(revision)).await?;
        let name = format!("{THREAD}{}", older.thread);
        if written(hub.doc_update(&name, encode(&t), revision).await)? {
            break;
        }
    }
    Ok(())
}

/// The steps of a decision after its record: the mark on the one that it replaces, and the
/// event as it was planned. `repeated`: the record already had the request, so an earlier run
/// may have published the event, longer ago than the hub knows an id again.
async fn announce(
    hub: &dyn Hub,
    ev: &Event,
    id: String,
    repeated: bool,
    limits: &Limits,
) -> Result<()> {
    let doc = hub.doc_get(&pending_name(&ev.id)).await?;
    // Recorded and with no plan: it was finished before, and is asked again.
    let Some(doc) = doc.filter(|d| d.value.get("event").is_some()) else {
        return Ok(());
    };
    let event = doc.value["event"].clone();
    if let Body::Decide {
        replaces: Some(older),
        ..
    } = &ev.body
    {
        let newer = DecisionRef {
            thread: ev.thread.clone(),
            id,
        };
        replace(hub, older, &newer, limits).await?;
    }
    let event_id = derived("event", &ev.id);
    if repeated && let Some(seq) = published(hub, DECIDED, &event_id).await? {
        return placed(hub, &ev.thread, seq).await;
    }
    let about = event["issue"].as_str().and_then(parse_issue);
    let mut draft = Draft::new(DECIDED, event).id(event_id);
    if let Some((repo, issue)) = about {
        draft = draft.about(About {
            repo: Some(repo),
            issue: Some(issue),
            ..About::default()
        });
    }
    let sent = hub.publish(draft).await?;
    placed(hub, &ev.thread, sent.place.seq).await
}

/// Whether `key` of the rules is a hold, or all of them.
pub(crate) fn is_hold(key: &str) -> bool {
    key == "dispatch_hold" || key.starts_with("dispatch_hold.")
}

/// Record a change of the rules on the thread that it names: `msg` is an
/// `evt.rules.changed`, whose body its contract accepts. One that names no thread of this
/// unit changes nothing, and neither does one that the gate asked for: that is recorded from
/// the reply.
pub async fn rules_changed(hub: &dyn Hub, msg: &Message, limits: &Limits) -> Result<()> {
    let b = &msg.body;
    let Some(thread) = b["thread"].as_str().filter(|id| check_id(id).is_ok()) else {
        return Ok(());
    };
    if let Some(request) = b["request"].as_str()
        && gate::sent(hub, thread, request).await?
    {
        return Ok(());
    }
    let keys: Vec<&str> = b["keys"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(Value::as_str)
        .collect();
    let reason = b["reason"].as_str().unwrap_or_default();
    let mut what = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    // One key has its own field.
    if keys.len() > 1 || what.is_empty() {
        what = format!("{what} ({})", keys.join(", "))
            .trim_start()
            .to_owned();
    }
    let change = Change {
        id: msg.env.id.clone(),
        at: b["stamp"].as_str().unwrap_or_default().to_owned(),
        kind: match !keys.is_empty() && keys.iter().all(|key| is_hold(key)) {
            true => ChangeKind::Hold,
            false => ChangeKind::Rule,
        },
        what,
        by: Leave::Command,
        repo: None,
        issue: None,
        pr: None,
        key: match keys[..] {
            [key] => Some(key.to_owned()),
            _ => None,
        },
        revision: b["revision"].as_u64(),
    };
    while let Some((mut t, revision)) = thread_doc(hub, thread).await? {
        let beside = format!("{CHANGE}{thread}.{}", change.id);
        if t.changes.iter().any(|c| c.id == change.id)
            || t.cut && hub.doc_get(&beside).await?.is_some()
        {
            break;
        }
        t.changes.push(change.clone());
        t.find_projects();
        t.seq = t.seq.max(msg.place.seq);
        t.updated_at = t.updated_at.max(utc_stamp(msg.env.time));
        keep(hub, thread, &t.bound(limits), Some(revision)).await?;
        let name = format!("{THREAD}{thread}");
        if written(hub.doc_update(&name, encode(&t), revision).await)? {
            break;
        }
    }
    Ok(())
}

/// Give each thread of the records `docs` from before the projects were recorded its own. One that
/// has them is not written, so each gets them once.
pub(crate) async fn find_projects(hub: &dyn Hub, docs: &HeldDocs) -> Result<()> {
    for (name, doc) in docs.iter() {
        let id = name.strip_prefix(THREAD).unwrap_or_default();
        let t = match kept::now(hub, doc).await {
            Ok(Some(doc)) => record_of(doc, id),
            Ok(None) => continue,
            Err(e) => Err(e.into()),
        };
        let t = match t {
            Ok(t) => t,
            Err(Error::Hub(HubError::Invalid(why))) => {
                tracing::warn!(%why, "a thread gets no projects");
                continue;
            }
            Err(e) => return Err(e),
        };
        let mut next = t.clone();
        next.find_projects();
        if next.projects == t.projects {
            continue;
        }
        while let Some((mut t, revision)) = thread_doc(hub, id).await? {
            t.find_projects();
            if written(hub.doc_update(name, encode(&t), revision).await)? {
                break;
            }
        }
    }
    Ok(())
}

// ---- The agents' words ----

/// What lets the message `msg` open its conversation, and the task of a new one. `None` unless
/// the deputy says it in the turn of a wake, with what the bridge writes on it: the wake's
/// title and issue. The deputy may have found another thread on the subject than the one that
/// the wake names. That one opens again where it is closed, but is not made
/// ([`Opens::named`]).
///
/// An older bridge let the role write those two, and any role chooses its thread and task. So
/// what is used is the wake's own, read from the notifier's note. Of the message only the
/// note's id is trusted, which every bridge writes itself.
async fn of_wake(hub: &dyn Hub, msg: &Message) -> Result<Option<(Opens, Option<About>)>> {
    let field = |name: &str| msg.body[name].as_str();
    let (Some(title), Some(note)) = (field("title"), field("note")) else {
        return Ok(None);
    };
    let Some(rules) = hub.doc_get(RULES).await? else {
        return Ok(None);
    };
    let Ok(deputy) = gate::from_deputy(&rules.value, msg) else {
        return Ok(None);
    };
    let wake = match hub.fetch(note).await {
        Ok(Some(wake)) => wake,
        Ok(None) => return Ok(None),
        // The message is then an ordinary one, and holds up none behind it.
        Err(e @ HubError::Denied { .. }) => {
            tracing::warn!(note, "a wake cannot be read: {e}");
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };
    let ask = |m: &Message| m.env.about.as_ref().and_then(|a| a.ask.clone());
    let (env, own) = (&wake.env, ask(&wake));
    if env.kind != "note.wake"
        || env.sender != "notifier"
        || env.to.as_deref() != Some(deputy.as_str())
    {
        return Ok(None);
    }
    let about = task(env.about.as_ref());
    let named = about
        .as_ref()
        .and_then(|a| Some((a.repo.as_ref()?, a.issue?)));
    let opens = Opens {
        named: own.is_some() && own == ask(msg),
        title: title_line(wake.body["event"]["title"].as_str().unwrap_or_default()),
        issue: named.map(|(repo, issue)| format!("{repo}#{issue}")),
    };
    let stamped = title_line(title) == opens.title && field("issue") == opens.issue.as_deref();
    Ok(stamped.then_some((opens, about)))
}

/// Record an `evt.roles.question` or an `evt.release.question`, whose body its contract
/// accepts.
pub async fn question(hub: &dyn Hub, msg: &Message, limits: &Limits) -> Result<()> {
    let env = &msg.env;
    let about = env.about.as_ref();
    let thread = about
        .and_then(|a| a.ask.clone())
        .ok_or_else(|| refuse("it names no thread"))?;
    check_id(&thread).map_err(refuse)?;
    let seat = match env.kind == RELEASE_QUESTION {
        true => Seat::Control {
            name: RELEASE.into(),
        },
        false => env.from_seat().ok_or_else(|| refuse("it names no seat"))?,
    };
    let mut body: Body =
        serde_json::from_value(msg.body.clone()).map_err(|e| refuse(e.to_string()))?;
    let mut woken = None;
    if let Body::Message { model, opens, .. } = &mut body {
        model.clone_from(&env.model);
        if let Some((by, task)) = of_wake(hub, msg).await? {
            woken = by.named.then_some(task);
            *opens = Some(by);
        }
    }
    let mut release = None;
    if env.kind == RELEASE_QUESTION {
        match &mut body {
            Body::Ask(ask) => {
                let asked = Release::of(&msg.body, ask)?;
                // Its parts come first: the record cuts a long text at its end.
                ask.context = match ask.context.trim() {
                    "" => asked.text(),
                    given => format!("{}\n\n{given}", asked.text()),
                };
                release = Some(asked.cut);
            }
            Body::Withdraw { .. } => Release::check_withdraw(&msg.body)?,
            _ => {}
        }
    }
    let ev = Event {
        thread,
        id: env.id.clone(),
        sender: Sender::Seat(seat.written()),
        at: utc_stamp(env.time),
        seq: Some(msg.place.seq),
        body,
    };
    if let Some(task) = woken
        && thread_doc(hub, &ev.thread).await?.is_none()
    {
        fold(None, &ev, "")?;
        let how = Opened {
            by: ev.id.clone(),
            seat: seat.clone(),
            deputy: true,
            about: task,
            ask: None,
            import: None,
            ended: false,
            release: None,
        };
        // One that is there is this message's own, or of one that did not come to its record.
        create(hub, &format!("{OPENED}{}", ev.thread), &how).await?;
    }
    if let Body::Ask(ask) = &ev.body {
        fold(None, &ev, "")?;
        if release.is_none() {
            ask.check_references().map_err(refuse)?;
        }
        let how = Opened {
            by: ev.id.clone(),
            seat,
            deputy: env.role.as_deref() == Some(DEPUTY),
            about: task(about),
            ask: Some(ask.clone()),
            import: None,
            ended: false,
            release,
        };
        if !create(hub, &format!("{OPENED}{}", ev.thread), &how).await?
            && let Some(there) = opened(hub, &ev.thread).await?
            && there.by != ev.id
        {
            // Unit release asks again after a restart, under the same thread.
            let same = how.release.is_some() && there.release == how.release;
            return match thread_doc(hub, &ev.thread).await? {
                Some((t, _)) if same && (t.is_open() || t.answer.is_some()) => Ok(()),
                _ => Err(refuse(format!("thread {} exists", ev.thread)).into()),
            };
        }
    }
    let how = opened(hub, &ev.thread).await?;
    if let Err(why) = may_speak(how.as_ref(), msg) {
        // In no thread but the deputy's: a release's stays its unit's alone.
        let deputys = how.is_some_and(|how| how.deputy);
        if !deputys || !gate::passed_to(hub, &ev.thread, msg).await? {
            return Err(why.into());
        }
    }
    record(hub, &ev, limits).await.map(|_| ())
}

// ---- The owner's words ----

/// The deputy's name in the rules `rules`; `None` where they have no deputy.
pub(crate) fn deputy_name(rules: &Value) -> Option<&str> {
    let deputy = rules.get("deputy")?;
    Some(deputy["name"].as_str().unwrap_or(DEPUTY))
}

/// The seat that the notes of a thread go to: the one that it was opened with, or the deputy
/// under the name that it has now.
async fn seat_for(hub: &dyn Hub, deputy: bool, seat: &Seat) -> Result<Seat> {
    if deputy
        && let Some(rules) = hub.doc_get(RULES).await?
        && let Some(name) = deputy_name(&rules.value)
    {
        return Ok(Seat::Control { name: name.into() });
    }
    Ok(seat.clone())
}

async fn seat_now(hub: &dyn Hub, how: &Opened) -> Result<Seat> {
    seat_for(hub, how.deputy, &how.seat).await
}

/// The roles of `seat` in the rules that the owner can talk to.
const ADDRESSED: [&str; 3] = ["controller", "architect", "designer"];

/// The control seat that a conversation goes to, and whether it is the deputy. The one that
/// is asked for: the deputy, or one whose role is of [`ADDRESSED`]. With none asked for the
/// deputy, or the controller's where the rules have no section `deputy`.
pub async fn conversation_seat(hub: &dyn Hub, wanted: Option<&str>) -> Result<(Seat, bool)> {
    let rules = hub.doc_get(RULES).await?;
    let rules = rules.ok_or_else(|| refuse("the rules are not there, so no seat is known"))?;
    if let Some(name) =
        deputy_name(&rules.value).filter(|name| wanted.is_none_or(|wanted| wanted == *name))
    {
        return Ok((Seat::Control { name: name.into() }, true));
    }
    let rows = rules.value["seat"].as_array().cloned().unwrap_or_default();
    let found = rows.iter().find(|row| match wanted {
        Some(name) => row["name"] == name && ADDRESSED.iter().any(|role| row["role"] == *role),
        None => row["role"] == "controller",
    });
    match found.and_then(|row| row["name"].as_str()) {
        Some(name) => Ok((Seat::Control { name: name.into() }, false)),
        None if wanted.is_some() => Err(refuse(
            "conversations address the deputy, the controller, the architect or a designer",
        )
        .into()),
        None => Err(refuse(
            "the rules have no controller seat: the owner or the operator sets one with \
             `hgl-ai rules set seat JSON --reason TEXT`",
        )
        .into()),
    }
}

/// The rows of the deputy's menu of models by their names; none where there is no deputy.
async fn menu(hub: &dyn Hub) -> Result<Vec<String>> {
    let rules = hub.doc_get(RULES).await?;
    let models = rules.and_then(|r| r.value["deputy"]["models"].as_object().cloned());
    let models = models.unwrap_or_default().into_iter();
    Ok(models.map(|(name, _)| name).collect())
}

/// The id of the conversation that `by` opens, and whether it is opened.
pub(crate) async fn conversation(hub: &dyn Hub, by: &str) -> Result<(String, bool)> {
    let mut salt = 0;
    loop {
        let thread = conversation_id(by, salt);
        match opened(hub, &thread).await? {
            Some(o) if o.by == by => return Ok((thread, true)),
            Some(_) => salt += 1,
            None => return Ok((thread, false)),
        }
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
    let mut body: Body = serde_json::from_value(msg.body.clone()).map_err(bad)?;
    let mut signed: Signed = serde_json::from_value(msg.body.clone()).map_err(bad)?;
    signed.via = match msg.env.sender.as_str() {
        "console" => Some(Via::Page),
        "slack" => Some(Via::Slack),
        OPERATOR => Some(Via::Terminal),
        _ => None,
    };
    // v1 has neither `model_stays` nor `session`, so there each is a field that nobody knows.
    if msg.env.v > 1
        && let Body::OwnerMessage { model_stays, .. } = &mut body
    {
        *model_stays = msg.body["model_stays"] == true;
    }
    if msg.env.v > 1
        && let Some(session) = msg.body["session"].as_str()
    {
        if signed.via != Some(Via::Page) {
            return Err(refuse("only the page has a session that a passkey opened").into());
        }
        signed.session = Some(session.to_owned());
    }
    // The hub lets the faces and the operator alone ask. The operator only relays, and a
    // face has the owner before it.
    match (msg.env.sender == OPERATOR, signed.relayed) {
        (true, false) => {
            return Err(refuse("the operator's request is not marked as relayed").into());
        }
        (false, true) => return Err(refuse("only the operator relays the owner's words").into()),
        _ => {}
    }
    if matches!(body, Body::Accept { .. } | Body::Act { .. }) {
        gate::proved(msg)?;
    }
    if let Body::Accept { touched_at, .. } | Body::Act { touched_at, .. } = &body
        && touched_at.is_some()
        && signed.via != Some(Via::Page)
    {
        return Err(refuse("only the page has a touch of the passkey").into());
    }
    let id = &msg.env.id;
    let mut sender = Sender::Owner(signed.clone());
    let (thread, opening) = match &body {
        Body::Start { seat, issue, .. } => match conversation(hub, id).await? {
            (thread, true) => (thread, None),
            (thread, false) => {
                let about = issue.as_deref().and_then(parse_issue);
                let (seat, deputy) = conversation_seat(hub, seat.as_deref()).await?;
                let how = Opened {
                    by: id.clone(),
                    seat,
                    deputy,
                    about: about.map(|(repo, issue)| About {
                        repo: Some(repo),
                        issue: Some(issue),
                        ..About::default()
                    }),
                    ask: None,
                    import: None,
                    ended: false,
                    release: None,
                };
                (thread, Some(how))
            }
        },
        Body::Act { .. } if msg.body["id"].is_string() => {
            let thread = msg.body["id"].as_str().unwrap_or_default();
            check_id(thread).map_err(refuse)?;
            match thread_doc(hub, thread).await? {
                None => return Err(refuse(format!("no thread {thread}")).into()),
                Some((t, _)) if is_v2s(hub, &t, opened(hub, thread).await?.as_ref()).await? => {
                    return Err(v2s(thread).into());
                }
                Some(_) => (thread.to_owned(), None),
            }
        }
        // It gets a conversation of its own, in which the owner can go on.
        Body::Act { .. } => match conversation(hub, id).await? {
            (thread, true) => (thread, None),
            (thread, false) => {
                let (seat, deputy) = conversation_seat(hub, None).await?;
                let how = Opened {
                    by: id.clone(),
                    seat,
                    deputy,
                    about: None,
                    ask: None,
                    import: None,
                    ended: false,
                    release: None,
                };
                (thread, Some(how))
            }
        },
        Body::Record { day, of, .. } => {
            if msg.env.sender != OPERATOR {
                return Err(refuse("only the operator records the terminal's words").into());
            }
            if *of == Speaker::Operator {
                sender = Sender::Operator;
            }
            // No request has such an id.
            let by = format!("day:{day}");
            let (thread, there) = conversation(hub, &by).await?;
            let how = Opened {
                by,
                seat: Seat::Control {
                    name: OPERATOR.into(),
                },
                deputy: false,
                about: None,
                ask: None,
                import: None,
                ended: false,
                release: None,
            };
            (thread, (!there).then_some(how))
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
        sender,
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

/// The owner's tap that `i` is, and its proposal.
fn tap(i: &Input) -> Option<(&str, gate::Tap)> {
    let (proposal, accept, shown, touched_at) = match &i.ev.body {
        Body::Accept {
            proposal,
            shown,
            touched_at,
        } => (proposal, true, shown.clone(), touched_at.clone()),
        Body::Decline { proposal } => (proposal, false, None, None),
        _ => return None,
    };
    let tap = gate::Tap {
        request: i.ev.id.clone(),
        user: i.signed.user.clone().filter(|user| !user.is_empty()),
        accept,
        shown,
        relayed: i.signed.relayed,
        touched_at,
    };
    Some((proposal, tap))
}

/// The bytes that a note with this text takes on the hub, at most.
fn note_size(text: &str) -> usize {
    encode(&text).to_string().len() + ENVELOPE_ROOM
}

/// The note's text, with less of the agent's text where the hub would not take it. The
/// size of the smallest one, where that is too large too. Its links to `forge` are left out
/// where they do not fit, so they never make it too long.
fn fitting(
    t: &Thread,
    body: &Body,
    signed: &Signed,
    at: &str,
    quote: usize,
    forge: Option<&str>,
) -> std::result::Result<Option<String>, usize> {
    let links = Links::of(forge, t);
    let mut quote = quote;
    loop {
        let Some(text) = note_text(t, body, signed, at, quote) else {
            return Ok(None);
        };
        let size = note_size(&text);
        if size <= MAX_MESSAGE_BYTES {
            let linked = links.text(&text);
            let fits = note_size(&linked) <= MAX_MESSAGE_BYTES;
            return Ok(Some(if fits { linked } else { text }));
        }
        if quote <= 1024 {
            return Err(size);
        }
        quote /= 2;
    }
}

/// Whether the thread that `how` opened takes these words of the owner. A release's question
/// takes a yes from the page alone, in a session that a passkey opened: with any other it would
/// be answered, and nothing would go out. It takes no message, which nobody would be told of.
fn may_answer(how: &Opened, i: &Input) -> std::result::Result<(), Refused> {
    let Some(cut) = &how.release else {
        return Ok(());
    };
    match &i.ev.body {
        Body::Answer {
            choice: Choice::Option,
            option: Some(option),
            ..
        } if option == YES && i.signed.session.is_none() => Err(refuse(format!(
            "a yes to release {} counts only from the console's page, signed in with a passkey: \
             the question stays open, tap it there",
            cut.version
        ))),
        Body::OwnerMessage { .. } => Err(refuse(
            "unit release asks this and reads no message: answer it, or start a conversation",
        )),
        _ => Ok(()),
    }
}

/// Whether the input can be taken, before anything is written: the fold, who may answer, the
/// model, what a decision names, and the note's size (v2's `owner_event`).
async fn check(hub: &dyn Hub, i: &Input, limits: &Limits, console: Option<&str>) -> Result<()> {
    if let Some((proposal, tap)) = tap(i) {
        return gate::may_tap(hub, &i.ev.thread, proposal, &tap, limits).await;
    }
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
    if let Some(button) = button(i) {
        let seat = opened.as_ref().map(|o| o.seat.written());
        let t = match old {
            Some(t) => t,
            None => fold(None, &i.ev, seat.as_deref().unwrap_or_default())?,
        };
        return gate::may_press(hub, &t, &button, limits, console).await;
    }
    if matches!(i.ev.body, Body::Start { .. }) && old.is_some() {
        return Ok(());
    }
    let old = match old {
        Some(t) => Some(base(hub, t, &i.ev, opened.as_ref()).await?),
        None => None,
    };
    let seat = opened.as_ref().map(|o| o.seat.written());
    let next = fold(old.as_ref(), &i.ev, seat.as_deref().unwrap_or_default())?;
    if let Some(how) = &opened {
        may_answer(how, i)?;
    }
    if let Some(model) = i.ev.body.model() {
        let rows = menu(hub).await?;
        if !rows.iter().any(|row| row == model) {
            let why = match rows.is_empty() {
                true => "the rules have no menu of models".to_owned(),
                false => format!("the menu has {}", rows.join(", ")),
            };
            return Err(refuse(format!("no model {model:?}: {why}")).into());
        }
    }
    if let Some(old) = &old {
        decided(hub, &i.ev, old, &next).await?;
    }
    if let Err(size) = fitting(&next, &i.ev.body, &i.signed, &i.ev.at, limits.quote, None) {
        return Err(refuse(format!(
            "too long to deliver: its note would be {size} bytes, over the hub's limit of \
             {MAX_MESSAGE_BYTES}; shorten it by {} bytes or more",
            size - MAX_MESSAGE_BYTES
        ))
        .into());
    }
    let size = kept_size(next, &i.ev.id, limits);
    if size > MAX_DOC_BYTES {
        return Err(refuse(format!(
            "too long to keep: with the text of its option it would be {size} bytes, over the \
             hub's limit of {MAX_DOC_BYTES}; shorten it by {} bytes or more",
            size - MAX_DOC_BYTES
        ))
        .into());
    }
    Ok(())
}

/// The size of the largest document that [`record`] writes for `t` with the new message
/// `id`, with room for what comes later: the message's number and the end of its note.
fn kept_size(mut t: Thread, id: &str, limits: &Limits) -> usize {
    let left = t.bound(limits);
    let own = left.cut.iter().filter(|m| m.id.as_deref() == Some(id));
    let own = own.map(|m| encode(m).to_string().len());
    let answer = left.answer.iter().map(|a| encode(a).to_string().len());
    own.chain(answer).fold(t.encoded_len(), usize::max) + ENVELOPE_ROOM
}

/// The plain button that the input is.
fn button(i: &Input) -> Option<gate::Button> {
    let Body::Act {
        act,
        request,
        touched_at,
    } = &i.ev.body
    else {
        return None;
    };
    Some(gate::Button {
        request: i.ev.id.clone(),
        user: i.signed.user.clone().filter(|user| !user.is_empty()),
        act: *act,
        asks: request.clone(),
        relayed: i.signed.relayed,
        touched_at: touched_at.clone(),
    })
}

/// The input's thread, and whether it was recorded before.
#[derive(Debug, PartialEq)]
pub struct Taken {
    pub thread: String,
    pub repeated: bool,
    /// The decision that it made or changed.
    pub decision: Option<String>,
}

/// What becomes of an input.
#[derive(Debug)]
pub enum Outcome {
    Taken(Taken),
    /// It is on the hub and not finished: [`resume`] goes on with it.
    Unfinished(HubError),
}

/// The body of a `record` with its secrets masked, and refused where the hub's largest
/// message does not hold it with what stands around it.
pub fn masked(mut body: Value) -> std::result::Result<Value, Refused> {
    if let Some(text) = body["body"].as_str() {
        body["body"] = json!(redact(text));
    }
    let size = body.to_string().len() + ENVELOPE_ROOM;
    if size > MAX_MESSAGE_BYTES {
        return Err(refuse(format!(
            "too long to record: shorten it by {} bytes or more",
            size - MAX_MESSAGE_BYTES
        )));
    }
    Ok(body)
}

/// Take one `req.owner.answer`. An `Err` of the hub: nothing is known to be written. `console` is
/// the console's address.
pub async fn take(
    hub: &dyn Hub,
    msg: &Message,
    limits: &Limits,
    console: Option<&str>,
) -> Result<Outcome> {
    let mut msg = msg.clone();
    if msg.body["type"] == "record" {
        msg.body = masked(msg.body)?;
    }
    let msg = &msg;
    let i = input(hub, msg).await?;
    check(hub, &i, limits, console).await?;
    let pending = json!({ "message": msg.to_json(), "place": msg.place });
    create(hub, &pending_name(&msg.env.id), &pending).await?;
    match finish(hub, msg, limits, console).await {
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

/// The input that the pending document `name` holds.
async fn waiting(hub: &dyn Hub, name: &str) -> Result<Option<Message>> {
    let Some(doc) = hub.doc_get(name).await? else {
        return Ok(None);
    };
    let invalid = |why: String| Error::Hub(HubError::Invalid(format!("{name}: {why}")));
    let bytes = doc.value["message"].to_string();
    let place: Place =
        serde_json::from_value(doc.value["place"].clone()).map_err(|e| invalid(e.to_string()))?;
    let msg = Message::decode(bytes.as_bytes(), place).map_err(|e| invalid(e.to_string()))?;
    Ok(Some(msg))
}

/// Go on with the inputs that a stop or a lost hub left between their steps. One that
/// cannot go on or be read stays, for the health check to name, and holds up no other.
pub async fn resume(hub: &dyn Hub, limits: &Limits, console: Option<&str>) -> Result<()> {
    for name in pending(hub).await? {
        let msg = match waiting(hub, &name).await {
            Ok(Some(msg)) => msg,
            Ok(None) => continue,
            Err(Error::Hub(HubError::Invalid(why))) => {
                tracing::error!(%why, "an input cannot be read");
                continue;
            }
            Err(e) => return Err(e),
        };
        match finish(hub, &msg, limits, console).await {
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
async fn finish(
    hub: &dyn Hub,
    msg: &Message,
    limits: &Limits,
    console: Option<&str>,
) -> Result<Taken> {
    let done = steps(hub, msg, limits, console).await;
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

async fn steps(
    hub: &dyn Hub,
    msg: &Message,
    limits: &Limits,
    console: Option<&str>,
) -> Result<Taken> {
    let i = input(hub, msg).await?;
    let thread = i.ev.thread.clone();
    if let Some((proposal, tap)) = tap(&i) {
        let repeated = gate::tap(hub, &thread, proposal, &tap, limits).await?;
        return Ok(Taken {
            thread,
            repeated,
            decision: None,
        });
    }
    if let Some(how) = &i.opening
        && !create(hub, &format!("{OPENED}{thread}"), how).await?
        && opened(hub, &thread).await?.map(|o| o.by).as_ref() != Some(&how.by)
    {
        return Err(HubError::Invalid(format!("{thread} was opened meanwhile")).into());
    }
    if let Some(button) = button(&i) {
        if thread_doc(hub, &thread).await?.is_none() {
            record(hub, &i.ev, limits).await?;
        }
        let repeated = gate::press(hub, &thread, &button, limits, console).await?;
        return Ok(Taken {
            thread,
            repeated,
            decision: None,
        });
    }
    let recorded = record(hub, &i.ev, limits).await?;
    let taken = Taken {
        repeated: recorded.before.is_none(),
        thread,
        decision: i.ev.body.decision(&i.ev.id),
    };
    if let (Body::Decide { .. } | Body::Correct { .. } | Body::Strike { .. }, Some(id)) =
        (&i.ev.body, &taken.decision)
    {
        announce(hub, &i.ev, id.clone(), taken.repeated, limits).await?;
        return Ok(taken);
    }
    let how = opened(hub, &taken.thread).await?;
    let Some((kind, body)) = event_body(&i, &recorded.after) else {
        return Ok(taken);
    };
    let event = derived("event", &i.ev.id);
    // The message's choice, or else the thread's. The menu can have lost the row since: then
    // its default answers.
    let chosen = i.ev.body.model().or(recorded.after.model.as_deref());
    let model = match chosen {
        Some(row) if kind == SAID && how.as_ref().is_some_and(|how| how.deputy) => {
            menu(hub).await?.into_iter().find(|there| there == row)
        }
        _ => None,
    };
    // Before the event, and so before its note: what becomes of the note finds the words.
    let carried = Carried {
        thread: taken.thread.clone(),
        message: i.ev.id.clone(),
        answer: kind == ANSWER,
        model,
        proposal: None,
    };
    let name = format!("{NOTE}{}", derived("note", &event));
    // It was there: an earlier run may have published the event, longer ago than the hub
    // knows an id again.
    if !create(hub, &name, &carried).await?
        && let Some(seq) = published(hub, kind, &event).await?
    {
        placed(hub, &taken.thread, seq).await?;
        return Ok(taken);
    }
    let mut draft = Draft::new(kind, body).id(event);
    if let Some(about) = how.and_then(|o| o.about) {
        draft = draft.about(about);
    }
    let sent = hub.publish(draft).await?;
    placed(hub, &taken.thread, sent.place.seq).await?;
    Ok(taken)
}

/// The place of the unit's own event `id` of `kind`, asked for by its id. `None`: the hub holds
/// none, so it was not published, or is past the age of the events.
pub(crate) async fn published(hub: &dyn Hub, kind: &str, id: &str) -> Result<Option<u64>> {
    match hub.fetch(id).await {
        Ok(found) => Ok(found.filter(|m| m.env.kind == kind).map(|m| m.place.seq)),
        // No event has the id. The hub then looks among the notes, which this unit only writes.
        Err(HubError::Denied { subject, .. }) if subject.starts_with("note.") => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The record's `seq`: its place in the events' stream once the owner's event has one.
pub(crate) async fn placed(hub: &dyn Hub, id: &str, seq: u64) -> Result<()> {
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
            set("session", i.signed.session.as_deref());
            ANSWER
        }
        Body::OwnerMessage { body, .. } => {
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

/// Send the note that carries the unit's own event `msg` to the thread's seat. Unit release
/// reads the event itself. `forge` is the forge's address, for the links in it.
pub async fn deliver(
    hub: &dyn Hub,
    msg: &Message,
    limits: &Limits,
    forge: Option<&str>,
) -> Result<()> {
    let invalid = |why: String| Error::Hub(HubError::Invalid(why));
    let id = msg.body["id"].as_str().unwrap_or_default();
    let (Some((t, _)), Some(how)) = (thread_doc(hub, id).await?, opened(hub, id).await?) else {
        return Err(invalid(format!("there is no thread {id}")));
    };
    if how.release.is_some() {
        return Ok(());
    }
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
    let text = match fitting(&t, &body, &signed, &at, limits.quote, forge) {
        Ok(Some(text)) => text,
        Ok(None) => return Err(invalid(format!("{} makes no note", msg.env.kind))),
        Err(size) => return Err(invalid(format!("its note would be {size} bytes"))),
    };
    let mut note = json!({ "text": text });
    if let Some(by) = &signed.handle {
        note["by"] = json!(by);
    }
    let id = derived("note", &msg.env.id);
    if !answer {
        note["thread"] = json!(t.id);
        // It is written before the event.
        if let Some(carried) = read::<Carried>(hub, &format!("{NOTE}{id}")).await? {
            note["message"] = json!(carried.message);
            if let Some(model) = carried.model {
                note["model"] = json!(model);
            }
        }
    }
    let mut about = how.about.clone();
    if answer {
        // The asker's bridge ends its wait by it.
        about.get_or_insert_default().ask = Some(t.id.clone());
    }
    let kind = if answer { "note.answer" } else { "note.said" };
    let mut draft = Draft::new(kind, note).id(id);
    if let Some(about) = about {
        draft = draft.about(about);
    }
    hub.send_note_to(&seat_now(hub, &how).await?, draft).await?;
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
    if let Some(proposal) = &carried.proposal {
        let at = utc_stamp(msg.env.time);
        return gate::note_ended(hub, &carried.thread, proposal, &fate, &at).await;
    }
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
    let own = whole.message.id.as_deref() == Some(of.message.as_str());
    if !own || !set(&mut whole.message.fate) {
        return Ok(true);
    }
    written(hub.doc_update(&name, encode(&whole), revision).await)
}

/// `false`: another write was first.
pub(crate) fn written(done: hgl_ai_kit::hub::Result<Revision>) -> Result<bool> {
    match done {
        Ok(_) => Ok(true),
        Err(HubError::Conflict { .. }) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

// ---- Reads ----

/// The records that are read at the same time. In a control seat's turn each read is a
/// connection of its own to the turn's relay, and the bridge closes those past 8. Half of
/// that leaves room for the ones that it has answered and not counted off yet.
const READS: usize = 4;

/// Every thread, newest first, and what is wrong with the records of others. One that can be
/// read and that its contract refuses is in both.
pub async fn list(hub: &dyn Hub) -> Result<(Vec<Thread>, Vec<String>)> {
    let (mut all, mut bad) = (Vec::new(), Vec::new());
    for names in hub.doc_keys(THREAD).await?.chunks(READS) {
        let reads = names.iter().map(|name| hub.doc_get(name));
        for read in join_all(reads).await {
            let doc = match read {
                Ok(Some(doc)) => doc,
                Ok(None) => continue,
                Err(HubError::Invalid(why)) => {
                    bad.push(why);
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let flaw = flaw(&doc);
            let id = doc.name.strip_prefix(THREAD).unwrap_or_default().to_owned();
            match record_of(doc, &id) {
                Ok(t) => {
                    all.push(t);
                    bad.extend(flaw);
                }
                Err(Error::Hub(HubError::Invalid(why))) => bad.push(why),
                Err(e) => return Err(e),
            }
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
    Ok(show_checked(hub, id).await?.map(|(t, _)| t))
}

/// [`show_full`], and what is wrong with the record as the hub has it ([`flaw`]).
pub(crate) async fn show_checked(
    hub: &dyn Hub,
    id: &str,
) -> Result<Option<(Thread, Option<String>)>> {
    check_id(id).map_err(refuse)?;
    match hub.doc_get(&format!("{THREAD}{id}")).await? {
        Some(doc) => checked(hub, doc, id).await.map(Some),
        None => Ok(None),
    }
}

/// [`show_checked`] of the record `doc`, which the thread `id` has.
pub(crate) async fn checked(hub: &dyn Hub, doc: Doc, id: &str) -> Result<(Thread, Option<String>)> {
    check_id(id).map_err(refuse)?;
    let flaw = flaw(&doc);
    let t = record_of(doc, id)?;
    match all_of(hub, t.clone()).await {
        Ok(whole) => Ok((whole, flaw)),
        Err(Error::Hub(e @ HubError::Unreachable { .. })) => Err(e.into()),
        Err(why) => {
            tracing::warn!(thread = id, %why, "only the record can be read here");
            Ok((in_order(t), flaw))
        }
    }
}

/// The whole of the record `t`, or an error where a part of it cannot be read. It is still
/// partial where messages are missing.
pub(crate) async fn all_of(hub: &dyn Hub, t: Thread) -> Result<Thread> {
    Ok(in_order(match t.partial() {
        false => t,
        true => whole(hub, t).await?,
    }))
}

fn in_order(mut t: Thread) -> Thread {
    // The record has them as they were written; a reader wants them as they were made.
    t.decisions
        .sort_by(|a, b| (&a.at, &a.id).cmp(&(&b.at, &b.id)));
    t.changes
        .sort_by_key(|c| (c.at.clone(), c.revision, c.id.clone()));
    // Of one second, those that the record has dropped came first.
    t.proposals.sort_by(|a, b| a.at.cmp(&b.at));
    t
}

async fn whole(hub: &dyn Hub, t: Thread) -> Result<Thread> {
    let id = t.id.clone();
    let how = opened(hub, &id).await?;
    let mut t = with_question(t, how.as_ref());
    let mut dropped = Vec::new();
    for name in hub.doc_keys(&format!("{WHOLE}{id}.")).await? {
        let Some((whole, _)) = whole_at(hub, &name, &t.messages, t.older).await? else {
            continue;
        };
        // One with no id is beside the record only once it is dropped.
        let id = whole.message.id.as_ref();
        let kept = t
            .messages
            .iter_mut()
            .find(|m| id.is_some() && m.id.as_ref() == id);
        match (kept, whole.n) {
            (Some(m), _) => {
                m.body = whole.message.body;
                m.links = whole.message.links;
            }
            (None, Some(n)) if n < t.older => {
                // One with no id is there twice where a stop came while it was moved.
                let one = (n, whole.message);
                if !dropped.contains(&one) {
                    dropped.push(one);
                }
            }
            // Of an event that was refused in the end.
            _ => {}
        }
    }
    // With none in the record it is of a write that did not come to its end.
    let name = format!("{ANSWERED}{id}");
    if let Some(a) = &mut t.answer
        && let Some(whole) = read::<Answer>(hub, &name).await?
    {
        if !a.is_of(&whole) {
            return Err(not_its_own(&name));
        }
        (a.text, a.note) = (whole.text, whole.note);
    }
    // The record is newer than what is beside it.
    for name in hub.doc_keys(&format!("{DECISION}{id}.")).await? {
        let there = read::<Dropped>(hub, &name).await?.map(|d| d.decision);
        let there = there.filter(|d| t.decision(&d.id).is_none());
        t.decisions.extend(there);
    }
    for name in hub.doc_keys(&format!("{CHANGE}{id}.")).await? {
        let there = read::<Change>(hub, &name).await?;
        let there = there.filter(|c| t.changes.iter().all(|kept| kept.id != c.id));
        t.changes.extend(there);
    }
    gate::whole(hub, &mut t).await?;
    // An import once gave the messages new numbers, and left the mark of a thread that was no
    // longer v2's under one that another message had then.
    let more = dropped.len() as u64 > t.older;
    t.older = t.older.saturating_sub(dropped.len() as u64);
    // The mark keeps its number, and is shown while it holds.
    let ended = matches!(t.state, ThreadState::Answered | ThreadState::Withdrawn);
    if more || ended || how.is_some_and(|how| how.ended) {
        let mark = mark_id(&t.id);
        dropped.retain(|(_, m)| m.id.as_ref() != Some(&mark));
    }
    dropped.sort_by_key(|(n, _)| *n);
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

    /// A quote that was cut goes on to be told with what was told of it, and with no words after that.
    #[test]
    fn a_cut_quote_is_told_with_the_same_words() {
        let message = |body: String| -> model::Message {
            let m = json!({ "id": "r-1", "sender": "owner", "at": "20261224T100000Z",
                "body": body });
            serde_json::from_value(m).unwrap()
        };
        let long = "w".repeat(MAX_MESSAGE_BYTES);
        let m = message(long.clone());
        let event = |line: &str| {
            json!({ "id": "d-1", "line": line,
                "message": { "id": "r-1", "text": long, "at": "20261224T100000Z" } })
        };
        let mut told = event("A line that takes some room.");
        assert!(clip(&mut told, long.len()));
        let sure = told_with(&told, &m).unwrap();
        assert!(sure < long.len());
        // There is more room now.
        let mut again = event("x");
        assert!(clip(&mut again, sure));
        assert_eq!(again["message"], told["message"]);
        // Other words at the start, and too few of them.
        assert!(told_with(&told, &message(format!("x{}", &long[1..]))).is_none());
        assert!(told_with(&told, &message(long[..sure].to_owned())).is_none());
    }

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
            projects: Default::default(),
            model: None,
            day: None,
            decisions: vec![],
            changes: vec![],
            proposals: vec![],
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
