//! An open question to the owner holds its task (#4503): nothing new starts
//! for it until the question is answered, withdrawn or closed.
//!
//! A question is the task's where it names the task's issue or its pull
//! request, matched as the lander does, or where the text of the issue names
//! the question. The owner's answer is no event of the task, so
//! `doc.coordinator.held` lists each task that is held. The watcher follows the
//! questions and the texts, and publishes one decision for a task when one of
//! its questions is over. The coordinator then looks again.
//!
//! A task in hand that is held gives up its place while nothing of it goes on
//! (#4570). A question that another seat asks is no event of the task either, so
//! the watcher publishes one decision for each hold of a task with a worker. The
//! coordinator then offers the room.
use crate::{
    Live, Task, Tuning, Worker,
    dispatch::{Kept, Reading, Text},
    wake,
};
use anyhow::Result;
use futures::{FutureExt, StreamExt};
use hgl_ai_kit::{About, Doc, Draft, Hub, HubError, Message, Place, Revision};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const HELD: &str = "doc.coordinator.held";
const THREADS: &str = "doc.owner.thread.";
const TEXTS: &str = "doc.state.thread.";
/// The rule of the decision that says what a task waits for.
const RULE: &str = "owner-question";
/// The rule of the decision that has the coordinator look again.
pub(crate) const OVER: &str = "owner-question-over";
/// The rule of the decision that a question holds a task with a worker.
pub(crate) const ASKED: &str = "owner-question-asked";

/// An open question of a task.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Question {
    pub id: String,
    /// The text of the issue names it. The question itself names another
    /// issue, or none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    text: bool,
}

pub(crate) fn is_open(thread: &Value) -> bool {
    thread["kind"] == "question" && thread["state"] == "open"
}

fn is_id(id: &str) -> bool {
    id.strip_prefix("q-").is_some_and(|hex| {
        hex.len() == 8
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn short(repo: &str) -> String {
    let name = repo.rsplit('/').next().unwrap_or_default();
    name.to_ascii_lowercase()
}

/// Whether the question names the task's issue or one of its pull requests, as
/// `require_clear_questions` of the lander reads it.
fn concerns(thread: &Value, task: &Task, pulls: &[u64]) -> bool {
    let named = thread["issue"].as_str().and_then(|s| s.rsplit_once('#'));
    named.is_some_and(|(repo, number)| {
        short(repo) == short(&task.repo)
            && number
                .parse::<u64>()
                .is_ok_and(|n| n == task.issue || pulls.contains(&n))
    })
}

/// Whether these bytes of the text are no part of a longer word.
fn whole(text: &str, at: usize, len: usize) -> bool {
    let before = text[..at].chars().next_back();
    let after = text[at + len..].chars().next();
    !before.is_some_and(|c| c.is_alphanumeric() || c == '-' || c == '_')
        && !after.is_some_and(char::is_alphanumeric)
}

/// Whether a text names this question, and not a longer word that holds its ID.
fn mentions(text: &str, id: &str) -> bool {
    text.match_indices(id)
        .any(|(at, id)| whole(text, at, id.len()))
}

fn text_key(task: &Task) -> String {
    format!("{TEXTS}{}", task.key())
}

/// The text of the task's issue, as state holds it.
pub(crate) async fn text(hub: &dyn Hub, task: &Task) -> Result<Text> {
    let doc = hub.doc_get(&text_key(task)).await?;
    let doc = doc.map(|d| d.value).unwrap_or_default();
    let body = doc["issue_text"]["body"].as_str().unwrap_or_default();
    Ok(Text {
        body: body.to_owned(),
        edit: edit(&doc),
    })
}

/// Every open question to the owner, as its thread, from this many reads at
/// once.
pub(crate) async fn all(hub: &dyn Hub, reads: usize) -> Result<Vec<Value>> {
    let keys = hub.doc_keys(THREADS).await?;
    let mut docs = futures::stream::iter(keys)
        .map(|key| async move { hub.doc_get(&key).await })
        .buffered(reads);
    let mut open = Vec::new();
    while let Some(doc) = docs.next().await {
        open.extend(doc?.map(|d| d.value).filter(is_open));
    }
    Ok(open)
}

/// Those of these open questions that are this task's, whose pull requests
/// these are.
pub(crate) async fn of(
    hub: &dyn Hub,
    reading: &Reading,
    open: &[Value],
    task: &Task,
    pulls: &[u64],
) -> Result<Vec<Question>> {
    let (mut found, mut others) = (Vec::new(), Vec::new());
    for thread in open {
        let Some(id) = thread["id"].as_str().filter(|id| is_id(id)) else {
            continue;
        };
        if concerns(thread, task, pulls) {
            found.push(Question {
                id: id.into(),
                text: false,
            });
        } else {
            others.push(id.to_owned());
        }
    }
    if !others.is_empty() {
        let text = reading.text(hub, task).await?;
        let named = others.into_iter().filter(|id| mentions(&text.body, id));
        found.extend(named.map(|id| Question { id, text: true }));
    }
    found.sort();
    Ok(found)
}

/// What a task with these questions waits for, for a person.
pub(crate) fn waits(questions: &[Question]) -> String {
    let ids: Vec<_> = questions.iter().map(|q| q.id.as_str()).collect();
    format!("waits for the owner to answer {}", ids.join(", "))
}

/// What a step passes over, if any question is open.
pub(crate) fn aside(questions: &[Question]) -> Option<String> {
    (!questions.is_empty()).then(|| format!("the task {}", waits(questions)))
}

/// Say once what the task waits for. Only a task that has yet to `start` waits
/// for nothing else, so state shows it as the owner's.
pub(crate) async fn tell(
    hub: &dyn Hub,
    task: &Task,
    trigger: u64,
    questions: &[Question],
    start: bool,
) -> Result<()> {
    use sha2::{Digest, Sha256};
    let waits = waits(questions);
    let set = format!("{:x}", Sha256::digest(&waits));
    let id = format!(
        "held-{trigger}-{}-{}",
        &set[..16],
        crate::review::scope(task)
    );
    if !start {
        let reason =
            format!("{waits}: it gets no new work until then, and a turn that runs goes on");
        return wake::once(hub, task, id, trigger, RULE, "park", reason).await;
    }
    if hub.fetch(&id).await?.is_some() {
        return Ok(());
    }
    let body = json!({"trigger":trigger,"rule":RULE,"action":"park","state":"applied",
        "to":null,"candidates":[],"for":"owner",
        "reason":format!("{waits}: no worker starts until then")});
    let event = Draft::new("evt.coordinator.decision", body)
        .v(2)
        .id(id)
        .about(About {
            repo: Some(task.repo.clone()),
            issue: Some(task.issue),
            ..About::default()
        });
    hub.publish(event).await?;
    Ok(())
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct List {
    held: Vec<Held>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Held {
    #[serde(flatten)]
    task: Task,
    /// The event at which the coordinator last looked. It names the one wake.
    trigger: u64,
    /// The event at which the coordinator found this hold, whatever questions
    /// have joined it. It names the hold. An edit of the text that names a
    /// question begins a new one, since the edits before it can have ended it. So
    /// do questions of which none was listed before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    since: Option<u64>,
    /// The edit of the issue's text, if it names one of the questions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    edit: Option<String>,
    questions: Vec<Question>,
}

impl List {
    async fn read(hub: &dyn Hub) -> Result<(Self, Option<Revision>)> {
        Ok(match hub.doc_get(HELD).await? {
            Some(d) if d.is_deleted() => (Self::default(), Some(d.revision)),
            Some(d) => (serde_json::from_value(d.value)?, Some(d.revision)),
            None => (Self::default(), None),
        })
    }
}

/// Record which open questions hold this task, or that none does.
pub(crate) async fn set(
    hub: &dyn Hub,
    reading: &Reading,
    task: &Task,
    trigger: u64,
    questions: &[Question],
) -> Result<()> {
    let edit = edit_of(hub, reading, task, questions).await?;
    loop {
        let (before, revision) = List::read(hub).await?;
        let mut list = before.clone();
        let known = list.held.iter().find(|h| h.task == *task);
        let known = known.filter(|h| {
            let stays = |k: &Question| questions.iter().any(|q| q.id == k.id);
            h.edit == edit && h.questions.iter().any(stays)
        });
        let since = known.and_then(|h| h.since).or(Some(trigger));
        list.held.retain(|h| h.task != *task);
        if !questions.is_empty() {
            list.held.push(Held {
                task: task.clone(),
                trigger,
                since,
                edit: edit.clone(),
                questions: questions.to_vec(),
            });
        }
        list.held.sort_by(|a, b| a.task.cmp(&b.task));
        if list == before {
            return Ok(());
        }
        let value = serde_json::to_value(&list)?;
        let written = match revision {
            Some(r) => hub.doc_update(HELD, value, r).await,
            None => hub.doc_create(HELD, value).await,
        };
        match written {
            Ok(_) => return Ok(()),
            // Another writer moved the list: read it again.
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Whether one of the questions that hold this task does so no longer.
async fn moved(hub: &dyn Hub, held: &Held) -> Result<bool> {
    for q in &held.questions {
        let thread = hub.doc_get(&format!("{THREADS}{}", q.id)).await?;
        if !thread.is_some_and(|d| is_open(&d.value)) {
            return Ok(true);
        }
        if q.text && !mentions(&text(hub, &held.task).await?.body, &q.id) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Wake each listed task of which a question is over.
async fn look(hub: &dyn Hub, list: &List) -> Result<()> {
    for held in &list.held {
        if moved(hub, held).await? {
            let (task, at) = (&held.task, held.trigger);
            let id = format!("{OVER}-{at}-{}", crate::review::scope(task));
            let why = "a question to the owner that held the task is over".into();
            wake::once(hub, task, id, at, OVER, "again", why).await?;
        }
    }
    Ok(())
}

/// The task of a decision that a question holds it.
pub(crate) fn asked(m: &Message) -> Option<Task> {
    if m.env.kind != "evt.coordinator.decision" || m.body["rule"] != ASKED {
        return None;
    }
    let about = m.env.about.as_ref()?;
    Some(Task {
        repo: about.repo.clone()?,
        issue: about.issue?,
    })
}

/// The tasks that the bridges show with a worker.
async fn with_worker(hub: &dyn Hub) -> Result<BTreeSet<Task>> {
    let mut tasks = BTreeSet::new();
    for key in hub.doc_keys("doc.bridge.seat.").await? {
        let doc = hub.doc_get(&key).await?;
        if let Some(doc) = doc.filter(|d| d.value["cleared"] != true)
            && doc.value["seat"]["kind"] == "worker"
            && let Ok(worker) = Worker::deserialize(&doc.value["seat"])
        {
            tasks.insert(worker.task);
        }
    }
    Ok(tasks)
}

/// The edit that this issue's text stands at. Each edit gives its revision, and
/// a comment on the issue moves the document alone.
fn edit(thread: &Value) -> String {
    use sha2::{Digest, Sha256};
    let revision = &thread["issue_text"]["revision"];
    if revision.is_null() {
        return "opened".into();
    }
    let digest = format!("{:x}", Sha256::digest(revision.to_string()));
    digest[..16].to_owned()
}

/// The same for the text of this task, if it names one of these questions.
async fn edit_of(
    hub: &dyn Hub,
    reading: &Reading,
    task: &Task,
    questions: &[Question],
) -> Result<Option<String>> {
    if !questions.iter().any(|q| q.text) {
        return Ok(None);
    }
    Ok(Some(reading.text(hub, task).await?.edit.clone()))
}

/// The documents that say why this question holds the task, for an event's ID.
async fn stands(hub: &dyn Hub, q: &Question, edit: Option<&str>) -> Result<String> {
    let thread = hub.doc_get(&format!("{THREADS}{}", q.id)).await?;
    let at = thread.map_or(0, |d| d.revision.0);
    Ok(match edit.filter(|_| q.text) {
        Some(edit) => format!("{at}-{edit}"),
        None => at.to_string(),
    })
}

/// Say of each hold of a task with a worker that it is there. The coordinator
/// lists the hold when it takes that in. A hold that another event has listed
/// first is said too, by the place of that event, since nothing offered the
/// room then. A text that was edited since the list was written can have let the
/// task go meanwhile, so what it names now is a new hold. `told` spares a look at what this watcher has said of the holds
/// that stand, and a restart finds it on the hub.
async fn tell_asked(
    hub: &dyn Hub,
    list: &List,
    told: &mut BTreeSet<String>,
    tuning: Tuning,
) -> Result<()> {
    let open = all(hub, tuning.document_reads).await?;
    let mut now = BTreeSet::new();
    let tasks = if open.is_empty() {
        BTreeSet::new()
    } else {
        with_worker(hub).await?
    };
    let holding = Box::pin(crate::dispatch::holding(hub, &open, tasks, tuning));
    for (task, questions) in holding.await? {
        let scope = crate::review::scope(&task);
        // An entry of before #4570 does not say when its hold began.
        let held = list.held.iter().find(|h| h.task == task);
        let held = held.and_then(|h| Some((h, h.since?)));
        let reading = Reading::new(&Kept::default(), tuning);
        let edit = edit_of(hub, &reading, &task, &questions).await?;
        let mut due = Vec::new();
        for q in &questions {
            let listed = held.is_some_and(|(h, _)| {
                let known = h.questions.iter().any(|k| k.id == q.id);
                known && (!q.text || h.edit == edit)
            });
            if !listed {
                let at = stands(hub, q, edit.as_deref()).await?;
                let why = format!("the question {} to the owner holds the task", q.id);
                due.push((format!("{ASKED}-{}-{at}-{scope}", q.id), 0, why));
            }
        }
        if let Some((_, since)) = held.filter(|_| due.is_empty() && !questions.is_empty()) {
            let id = format!("{ASKED}-{since}-{scope}");
            if !told.contains(&id) {
                let place = Place::new(hgl_ai_kit::hub::EVENTS, since);
                // One that cannot be read is said once more, which does no harm.
                let began = hub.read_at(&place).await.unwrap_or_default();
                if began.as_ref().and_then(asked).as_ref() == Some(&task) {
                    now.insert(id);
                    continue;
                }
            }
            let why = format!("the task {}", waits(&questions));
            due.push((id, since, why));
        }
        for (id, trigger, why) in due {
            if !told.contains(&id) {
                wake::once(hub, &task, id.clone(), trigger, ASKED, "again", why).await?;
            }
            now.insert(id);
        }
    }
    *told = now;
    Ok(())
}

/// Look once at what is listed now, and at the questions that are open.
pub(crate) async fn wakes(hub: &dyn Hub) -> Result<()> {
    let (list, _) = List::read(hub).await?;
    look(hub, &list).await?;
    tell_asked(hub, &list, &mut BTreeSet::new(), Tuning::default()).await
}

/// The questions that a text names.
fn named(text: &str) -> BTreeSet<String> {
    let ids = text.match_indices("q-");
    ids.filter_map(|(at, _)| Some((at, text.get(at..at + 10)?)))
        .filter(|(at, id)| is_id(id) && whole(text, *at, id.len()))
        .map(|(_, id)| id.to_owned())
        .collect()
}

/// The questions that each issue's text names and the edit that it stands at, by
/// its document. A text that names none is left out.
#[derive(Default)]
struct Texts(BTreeMap<String, (BTreeSet<String>, String)>);

impl Texts {
    /// Whether a text that names a question, or did, was edited. The watch can
    /// pass over the edits between two that name the same.
    fn moved(&mut self, doc: Doc) -> bool {
        let ids = named(doc.value["issue_text"]["body"].as_str().unwrap_or_default());
        let now = (!ids.is_empty()).then(|| (ids, edit(&doc.value)));
        let before = match &now {
            Some(now) => self.0.insert(doc.name, now.clone()),
            None => self.0.remove(&doc.name),
        };
        before != now
    }
}

/// Follow the list, the questions, and the text of every issue: an edit can
/// name a question of a task whose worker was bound at any time. Only an edit of
/// a text that names a question, or did, needs a look. A watch gives the
/// current text first, and a restart resumes from the list. A pull request that
/// becomes the task's is an event of the coordinator, which lists the hold.
pub(crate) async fn watch(hub: Arc<dyn Hub>, tuning: Live) -> Result<()> {
    let mut lists = hub.doc_watch(HELD).await?;
    let mut threads = hub.doc_watch_all(THREADS).await?;
    let mut texts = hub.doc_watch_all(TEXTS).await?;
    let mut names = Texts::default();
    let mut told = BTreeSet::new();
    let (mut list, _) = List::read(hub.as_ref()).await?;
    loop {
        // One look serves every change that is here already.
        while let Some(text) = texts.next().now_or_never() {
            let Some(text) = text else { return Ok(()) };
            names.moved(text?);
        }
        while let Some(thread) = threads.next().now_or_never() {
            let Some(thread) = thread else { return Ok(()) };
            thread?;
        }
        look(hub.as_ref(), &list).await?;
        tuning.refresh();
        tell_asked(hub.as_ref(), &list, &mut told, tuning.get()).await?;
        let mut news = false;
        while !news {
            news = tokio::select! {
                doc = lists.next() => {
                    let Some(doc) = doc else { return Ok(()) };
                    let doc = doc?;
                    list = if doc.is_deleted() {
                        List::default()
                    } else {
                        serde_json::from_value(doc.value)?
                    };
                    true
                }
                thread = threads.next() => {
                    let Some(thread) = thread else { return Ok(()) };
                    thread?;
                    true
                }
                text = texts.next() => {
                    let Some(text) = text else { return Ok(()) };
                    names.moved(text?)
                }
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_is_matched_by_the_lander_s_rule() {
        let task = Task {
            repo: "Demo".into(),
            issue: 12,
        };
        for (issue, named) in [
            ("demo#12", true),
            ("DEMO#34", true),
            ("team/demo#12", true),
            ("other#12", false),
            ("demo#35", false),
            ("demo#x", false),
            ("another topic", false),
        ] {
            let thread = json!({ "issue": issue });
            assert_eq!(concerns(&thread, &task, &[34]), named, "{issue}");
        }
        assert!(!concerns(&json!({}), &task, &[34]));
    }

    #[test]
    fn a_text_names_a_question_by_its_whole_id() {
        let id = "q-0123abcd";
        for (text, named) in [
            ("q-0123abcd", true),
            ("Waits for `q-0123abcd`.", true),
            ("q-0123abcdé, then (q-0123abcd)", true),
            ("éq-0123abcd", false),
            ("faq-0123abcd", false),
            ("q-0123abcde", false),
            ("q-0123abc", false),
            ("", false),
        ] {
            assert_eq!(mentions(text, id), named, "{text}");
            assert_eq!(super::named(text).contains(id), named, "{text}");
        }
        for (id, valid) in [
            ("q-0123abcd", true),
            ("c-0123abcd", false),
            ("q-0123ABCD", false),
            ("q-0123abc", false),
        ] {
            assert_eq!(is_id(id), valid, "{id}");
        }
    }
}
