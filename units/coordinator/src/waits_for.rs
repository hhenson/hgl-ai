//! What a blocked task waits for (#7240), by `waits_for` of its worker's
//! `evt.roles.blocked` and in `doc.coordinator.waiting.<repo>.<n>`.
//!
//! The task's row has the wait, and this document states it for readers. The
//! coordinator sees each landing and closure itself (dispatch/waiting.rs). A thread
//! with the owner gives it no event, so the watcher here publishes one decision for
//! each thread that is over, and the coordinator then looks at the task again.
use crate::{Task, evt::At, redact, schema, wake};
use anyhow::Result;
use futures::{FutureExt, StreamExt};
use hgl_ai_kit::{
    Hub, HubError, Message, Time,
    clock::{parse_stamp, utc_stamp},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub(crate) const PREFIX: &str = "doc.coordinator.waiting.";
const THREADS: &str = "doc.owner.thread.";
const SCHEMA: &str = "doc.coordinator.waiting.v1";
/// The rule of the decision that has the coordinator look again.
pub(crate) const THREAD_OVER: &str = "wait-thread-over";
/// The rule of the decision that starts the worker again.
pub(crate) const OVER: &str = "wait-over";
/// The contract's bound of the list.
const MOST: usize = 8;

/// One thing that a task waits for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    /// An issue or a pull request.
    Issue(Task),
    /// A thread with the owner.
    Thread(String),
    /// What the operator has to do.
    Operator(String),
    /// Of a kind that this version does not know.
    Other(String),
}

impl Entry {
    fn read(v: &Value) -> Option<Self> {
        let (kind, value) = v.as_object()?.iter().next()?;
        Some(match kind.as_str() {
            "issue" => Self::Issue(serde_json::from_value(value.clone()).ok()?),
            "thread" => Self::Thread(value.as_str()?.to_owned()),
            "operator" => Self::Operator(value.as_str()?.to_owned()),
            other => Self::Other(other.to_owned()),
        })
    }

    /// For a person, on one line.
    pub fn shown(&self) -> String {
        match self {
            Self::Issue(Task { repo, issue }) => format!("{repo}#{issue}"),
            Self::Thread(id) => format!("the owner's word on {id}"),
            Self::Operator(what) => format!("the operator: {}", redact::line(what)),
            Self::Other(kind) => format!("other ({})", redact::line(kind)),
        }
    }
}

/// The reader's checks of a list: 1 to 8 entries, each with its kind alone.
fn sound(list: &[Value]) -> bool {
    (1..=MOST).contains(&list.len())
        && list.iter().all(|v| {
            v.as_object().is_some_and(|entry| entry.len() == 1) && Entry::read(v).is_some()
        })
}

pub(crate) fn entries(list: &[Value]) -> Vec<Entry> {
    list.iter().filter_map(Entry::read).collect()
}

/// The list of a blocked event whose schema holds. One that fails a check counts
/// as absent, and so does one beside a refused commit.
pub(crate) fn listed(m: &Message) -> Option<Vec<Value>> {
    if m.body["commit_refused"].is_object() {
        return None;
    }
    let list = m.body["waits_for"].as_array()?;
    sound(list).then(|| list.clone())
}

/// A wait, as the task's row has it.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Wait {
    pub waits_for: Vec<Value>,
    pub since: String,
    /// Who said it, as the document has it.
    said: Value,
    /// The blocked event.
    pub event: String,
    /// The first event of this wait. It stays while the same entries are named, and
    /// tells this wait from any other, also of the same second.
    pub first: String,
    /// The role of the worker that waits.
    pub role: String,
    /// The last note that gave it work by then. Another one ends the wait.
    pub prior_note: Option<String>,
    /// The issues of which the controller knows that they closed with no landing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub told: Vec<Task>,
    /// The tasks of the ring through this one of which the controller knows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ring: Vec<String>,
    /// Why the worker could not be started, as the controller knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

/// A start that was refused and that the controller does not know of yet.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Owed {
    pub role: String,
    pub why: String,
    /// The last note that gave the worker work by then. Another one settles it.
    pub prior_note: Option<String>,
}

/// Whether both name the same entries.
fn same(a: &[Value], b: &[Value]) -> bool {
    a.iter().all(|v| b.contains(v)) && b.iter().all(|v| a.contains(v))
}

impl Wait {
    /// The wait that this event gives, after the one that the task had.
    pub fn of(
        m: &Message,
        role: &str,
        list: Vec<Value>,
        before: Option<&Self>,
        note: Option<String>,
    ) -> Self {
        // What is known of the list holds, whoever names it.
        let same = before.filter(|old| same(&old.waits_for, &list));
        let worker = same.filter(|old| old.role == role && old.prior_note == note);
        let mut said = json!({"event":m.env.id,"sender":m.env.sender});
        if let Some(parts) = &m.env.seat_parts {
            said["seat_parts"] = json!(parts.seat);
        }
        if let Some(role) = &m.env.role {
            said["role"] = json!(role);
        }
        Self {
            since: same.map_or_else(
                || utc_stamp(m.accepted_at().unwrap_or(m.env.time)),
                |old| old.since.clone(),
            ),
            told: same.map(|old| old.told.clone()).unwrap_or_default(),
            ring: same.map(|old| old.ring.clone()).unwrap_or_default(),
            refused: worker.and_then(|old| old.refused.clone()),
            role: role.to_owned(),
            waits_for: list,
            said,
            event: m.env.id.clone(),
            first: same.map_or_else(|| m.env.id.clone(), |old| old.first.clone()),
            prior_note: note,
        }
    }

    pub fn entries(&self) -> Vec<Entry> {
        entries(&self.waits_for)
    }

    fn document(&self, task: &Task) -> Value {
        json!({"task":task,"waits_for":self.waits_for,"since":self.since,"said":self.said})
    }
}

/// The reason of an escalation that is out.
#[derive(Serialize, Deserialize)]
pub(crate) struct Said {
    /// What it says and the head that the worker had.
    key: String,
    /// The escalation's ID.
    pub id: String,
    /// When its reminder is due, and how long that was from the telling. None until it
    /// is out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<(Time, usize)>,
}

/// The list whose end started a worker.
#[derive(Serialize, Deserialize)]
struct Woken {
    role: String,
    list: Vec<Value>,
}

/// What the row keeps of the waits of its workers.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Waits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now: Option<Wait>,
    /// The place of the last event that was taken as a wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<At>,
    /// The last start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    woke: Option<Woken>,
    /// The event of the wait that the document states.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    document: Option<String>,
    /// The last block of each worker that the controller was told of, by its role.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    said: BTreeMap<String, Said>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owed: Option<Owed>,
}

impl Waits {
    pub fn is_empty(&self) -> bool {
        self.now.is_none()
            && self.at.is_none()
            && self.woke.is_none()
            && self.document.is_none()
            && self.said.is_empty()
            && self.owed.is_none()
    }

    /// Whether a route leaves nothing to do here.
    pub fn settled(&self) -> bool {
        self.now.is_none() && self.owed.is_none() && self.document.is_none()
    }

    /// The escalation that told this already, if its reminder is not due yet.
    pub fn told(&self, key: &str, now: Time) -> Option<&Said> {
        let said = self.said.values().find(|s| s.key == key)?;
        said.until.is_none_or(|(at, _)| now < at).then_some(said)
    }

    pub fn tell(&mut self, role: &str, key: String, id: String) {
        let until = None;
        self.said.insert(role.to_owned(), Said { key, id, until });
    }

    /// The escalation with this ID is out, and its reminder is due then.
    pub fn reminds(&mut self, id: &str, at: Time, seconds: usize) {
        if let Some(said) = self.said.values_mut().find(|s| s.id == id) {
            said.until = Some((at, seconds));
        }
    }

    /// Whether this worker was started last since this list was over.
    pub fn woken(&self, role: &str, list: &[Value]) -> bool {
        let woke = self.woke.as_ref();
        woke.is_some_and(|w| w.role == role && same(&w.list, list))
    }

    pub fn wake(&mut self, role: String, list: Vec<Value>) {
        self.woke = Some(Woken { role, list });
    }

    /// A worker of this role is assigned again.
    pub fn end_of(&mut self, role: &str) {
        self.now.take_if(|w| w.role == role);
        self.owed.take_if(|o| o.role == role);
    }

    /// Write or delete the document, if it does not state the row's wait. True if
    /// the row has to be saved.
    pub async fn state(&mut self, hub: &dyn Hub, task: &Task) -> Result<bool> {
        let event = self.now.as_ref().map(|w| w.event.clone());
        // The document leads each later event here until a refused start is told.
        if event == self.document || (event.is_none() && self.owed.is_some()) {
            return Ok(false);
        }
        let name = key(task);
        loop {
            let old = hub.doc_get(&name).await?;
            let done = match (&self.now, old) {
                (Some(wait), Some(doc)) => {
                    let value = wait.document(task);
                    if doc.value == value {
                        break;
                    }
                    hub.doc_update(&name, value, doc.revision).await.map(drop)
                }
                (Some(wait), None) => hub.doc_create(&name, wait.document(task)).await.map(drop),
                (None, Some(doc)) => hub.doc_delete(&name, doc.revision).await,
                (None, None) => break,
            };
            match done {
                Ok(()) => break,
                // Another writer moved it: read it again.
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        self.document = event;
        Ok(true)
    }
}

/// What tells one reason of a block from another: the words, whatever their
/// layout, and the head.
pub(crate) fn reason(text: &str, head: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    let words: Vec<_> = text.split_whitespace().collect();
    let all = format!("{}\n{}", head.unwrap_or_default(), words.join(" "));
    format!("{:x}", Sha256::digest(all))
}

fn key(task: &Task) -> String {
    format!("{PREFIX}{}", task.key())
}

/// A task's wait, as its document states it.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Waiting {
    pub task: Task,
    pub since: String,
    pub waits_for: Vec<Value>,
    pub said: Value,
}

impl Waiting {
    pub fn read(name: &str, value: &Value) -> Result<Self, String> {
        if !schema::accepts(SCHEMA, value) {
            return Err("it breaks its contract".into());
        }
        let task: Task = serde_json::from_value(value["task"].clone())
            .map_err(|e| redact::line(&e.to_string()))?;
        if name != key(&task) {
            return Err("task does not match document key".into());
        }
        let waits_for = value["waits_for"].as_array().cloned().unwrap_or_default();
        if !sound(&waits_for) {
            return Err("invalid waits_for".into());
        }
        // The schema of the parts takes any seat.
        let seat = &value["said"]["seat_parts"];
        if !seat.is_null() && seat["kind"] != "worker" {
            return Err("said by a seat that is no worker".into());
        }
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        Ok(Self {
            task,
            since: text(&value["since"]),
            waits_for,
            said: value["said"].clone(),
        })
    }

    pub fn entries(&self) -> Vec<Entry> {
        entries(&self.waits_for)
    }

    fn event(&self) -> &str {
        self.said["event"].as_str().unwrap_or("operator")
    }

    /// For a person, on one line.
    pub fn shown(&self) -> String {
        let all: Vec<_> = self.entries().iter().map(Entry::shown).collect();
        let role = self.said["role"].as_str();
        let by = role.or_else(|| self.said["sender"].as_str());
        format!(
            "waits since {} for {} (said by {})",
            redact::line(&self.since),
            all.join("; "),
            redact::line(by.unwrap_or("unknown"))
        )
    }
}

/// The wait of this task, if its document states one.
pub(crate) async fn of(hub: &dyn Hub, task: &Task) -> Result<Option<Result<Waiting, String>>> {
    let name = key(task);
    let doc = hub.doc_get(&name).await?;
    Ok(doc.map(|d| Waiting::read(&name, &d.value)))
}

/// Each task that waits. A document that cannot be read holds up no other task;
/// `blocked` shows it.
pub(crate) async fn all(hub: &dyn Hub) -> Result<Vec<Waiting>> {
    let mut found = Vec::new();
    for name in hub.doc_keys(PREFIX).await? {
        if let Some(doc) = hub.doc_get(&name).await?
            && let Ok(waiting) = Waiting::read(&name, &doc.value)
        {
            found.push(waiting);
        }
    }
    Ok(found)
}

/// A thread that a task waits for.
pub(crate) struct Thread(Value);

impl Thread {
    /// None if there is no such thread, which says nothing of it.
    pub async fn read(hub: &dyn Hub, id: &str) -> Result<Option<Self>> {
        let doc = hub.doc_get(&format!("{THREADS}{id}")).await?;
        Ok(doc.map(|d| Self(d.value)))
    }

    /// `answered`, `withdrawn` or `closed`.
    pub fn over(&self) -> Option<&str> {
        let state = self.0["state"].as_str()?;
        matches!(state, "answered" | "withdrawn" | "closed").then_some(state)
    }

    /// Whether the note of the answer, or of the close, starts by itself the worker
    /// that has this document of the bridge: it asked, and no turn has taken that
    /// note yet. One that is not taken within `seconds` is waited for no longer.
    ///
    /// The thread has the written name of the seat that asked, which can name two.
    /// The bridge keeps the question in the document of the very seat until a turn
    /// takes the note.
    pub fn starts(&self, worker: &Value, since: &str, now: Time, seconds: usize) -> bool {
        let thread = &self.0;
        let mut asks = worker["asks"].as_array().into_iter().flatten();
        if !asks.any(|ask| ask["kind"] == "question" && ask["id"] == thread["id"]) {
            return false;
        }
        let Some(at) = thread["updated_at"].as_str().and_then(parse_stamp) else {
            return false;
        };
        let owed = match self.over() {
            Some("answered") => {
                let answer = &thread["answer"];
                answer["taken_by"].is_null() && answer["dropped"].is_null()
            }
            Some("closed") => parse_stamp(since).is_some_and(|since| at >= since),
            _ => false,
        };
        owed && now < at + chrono::Duration::seconds(seconds as i64)
    }
}

/// Publish one decision for each thread that is over and that a task waits for.
pub(crate) async fn wakes(hub: &dyn Hub) -> Result<()> {
    look(hub, &mut BTreeSet::new()).await
}

/// `told` spares a look at what this watcher has said. A restart finds it on the hub.
async fn look(hub: &dyn Hub, told: &mut BTreeSet<String>) -> Result<()> {
    let mut now = BTreeSet::new();
    for waiting in all(hub).await? {
        for entry in waiting.entries() {
            let Entry::Thread(thread) = entry else {
                continue;
            };
            let read = Thread::read(hub, &thread).await?;
            let Some(state) = read.as_ref().and_then(Thread::over) else {
                continue;
            };
            let id = id(&waiting, &thread);
            if !told.contains(&id) {
                let why = format!("{thread}, which the task waits for, is {state}");
                let task = &waiting.task;
                wake::once(hub, task, id.clone(), 0, THREAD_OVER, "again", why).await?;
            }
            now.insert(id);
        }
    }
    *told = now;
    Ok(())
}

/// An event's ID can be as long as one may be.
fn id(waiting: &Waiting, thread: &str) -> String {
    use sha2::{Digest, Sha256};
    let event = format!("{:x}", Sha256::digest(waiting.event()));
    let scope = crate::review::scope(&waiting.task);
    format!("{THREAD_OVER}-{thread}-{}-{scope}", &event[..16])
}

/// Follow the waits and the threads. A restart resumes from the documents.
pub(crate) async fn watch(hub: Arc<dyn Hub>) -> Result<()> {
    let mut waits = hub.doc_watch_all(PREFIX).await?;
    let mut threads = hub.doc_watch_all(THREADS).await?;
    let mut told = BTreeSet::new();
    loop {
        // One look serves every change that is here already.
        while let Some(doc) = waits.next().now_or_never() {
            let Some(doc) = doc else { return Ok(()) };
            doc?;
        }
        while let Some(doc) = threads.next().now_or_never() {
            let Some(doc) = doc else { return Ok(()) };
            doc?;
        }
        look(hub.as_ref(), &mut told).await?;
        let next = tokio::select! {
            doc = waits.next() => doc,
            doc = threads.next() => doc,
        };
        let Some(doc) = next else { return Ok(()) };
        doc?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_counts_only_if_each_entry_has_its_kind_alone() {
        let issue = json!({"issue":{"repo":"demo","issue":41}});
        for (list, counts) in [
            (json!([issue]), true),
            (json!([issue, {"release":{"unit":"kit"}}]), true),
            (json!([]), false),
            (json!([issue, {}]), false),
            (
                json!([{"thread":"q-0a1b2c3d","operator":"Sign in."}]),
                false,
            ),
            (json!(vec![issue.clone(); MOST]), true),
            (json!(vec![issue.clone(); MOST + 1]), false),
        ] {
            assert_eq!(sound(list.as_array().unwrap()), counts, "{list}");
        }
    }

    #[test]
    fn a_reason_is_its_words_and_the_head() {
        let one = reason("Waits for\n the builder.", Some("a"));
        assert_eq!(one, reason("Waits for the  builder.\n", Some("a")));
        assert_ne!(one, reason("Waits for the builder.", Some("b")));
        assert_ne!(one, reason("Waits for the tester.", Some("a")));
    }

    #[test]
    fn only_the_answer_to_its_own_question_starts_a_worker_by_itself() {
        const Q: &str = "q-0123abcd";
        let asked = |id: &str, kind: &str| json!({"asks":[{"id":id,"kind":kind}]});
        let own = asked(Q, "question");
        let at = "20270101T080000Z";
        let now = parse_stamp(at).unwrap() + chrono::Duration::seconds(10);
        // A reviewer of final-x#12 and a final reviewer of x#12 have this one name.
        let name = "review-final-x#12";
        let thread = |state: &str, answer: Value| {
            Thread(json!({"id":Q,"seat":name,"state":state,"updated_at":at,"answer":answer}))
        };
        for (thread, since, starts) in [
            (thread("answered", json!({})), at, true),
            (thread("answered", json!({"taken_by":name})), at, false),
            (thread("answered", json!({"dropped":"x"})), at, false),
            (thread("withdrawn", Value::Null), at, false),
            (thread("closed", Value::Null), at, true),
            // Its note came before the worker said that it waits.
            (thread("closed", Value::Null), "20270101T090000Z", false),
        ] {
            let why = thread.0.to_string();
            assert_eq!(thread.starts(&own, since, now, 60), starts, "{why}");
            assert!(!thread.starts(&own, since, now, 10), "{why}");
            for other in [
                json!({}),
                asked("q-89abcdef", "question"),
                asked(Q, "build"),
            ] {
                assert!(!thread.starts(&other, since, now, 60), "{why} {other}");
            }
        }
    }
}
