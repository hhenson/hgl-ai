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
//! the watcher publishes one decision for each question of a task with a worker.
//! The coordinator then offers the room.
use crate::{Task, Worker, wake};
use anyhow::Result;
use futures::{FutureExt, StreamExt, stream::SelectAll};
use hgl_ai_kit::{About, Draft, Hub, HubError, Message, Revision};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc};

const HELD: &str = "doc.coordinator.held";
const THREADS: &str = "doc.owner.thread.";
/// The rule of the decision that says what a task waits for.
const RULE: &str = "owner-question";
/// The rule of the decision that has the coordinator look again.
pub(crate) const OVER: &str = "owner-question-over";
/// The rule of the decision that a question holds a task with a worker.
pub(crate) const ASKED: &str = "owner-question-asked";
/// Threads asked for at once.
const AHEAD: usize = 64;

/// An open question of a task.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Question {
    pub id: String,
    /// The text of the issue names it. The question itself names another
    /// issue, or none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    text: bool,
}

fn is_open(thread: &Value) -> bool {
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

/// Whether a text names this question, and not a longer word that holds its ID.
fn mentions(text: &str, id: &str) -> bool {
    text.match_indices(id).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + id.len()..].chars().next();
        !before.is_some_and(|c| c.is_alphanumeric() || c == '-' || c == '_')
            && !after.is_some_and(char::is_alphanumeric)
    })
}

fn text_key(task: &Task) -> String {
    format!("doc.state.thread.{}", task.key())
}

/// The text of the task's issue, as state holds it.
async fn text(hub: &dyn Hub, task: &Task) -> Result<String> {
    let doc = hub.doc_get(&text_key(task)).await?;
    let body = doc.and_then(|d| d.value["issue_text"]["body"].as_str().map(str::to_owned));
    Ok(body.unwrap_or_default())
}

/// Every open question to the owner, as its thread.
pub(crate) async fn all(hub: &dyn Hub) -> Result<Vec<Value>> {
    let keys = hub.doc_keys(THREADS).await?;
    let mut docs = futures::stream::iter(keys)
        .map(|key| async move { hub.doc_get(&key).await })
        .buffered(AHEAD);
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
        let text = text(hub, task).await?;
        let named = others.into_iter().filter(|id| mentions(&text, id));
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
    task: &Task,
    trigger: u64,
    questions: &[Question],
) -> Result<()> {
    loop {
        let (before, revision) = List::read(hub).await?;
        let mut list = before.clone();
        list.held.retain(|h| h.task != *task);
        if !questions.is_empty() {
            list.held.push(Held {
                task: task.clone(),
                trigger,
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
        if q.text && !mentions(&text(hub, &held.task).await?, &q.id) {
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

/// Say once of each open question that it holds a task with a worker. Gives the
/// tasks whose texts can still name one. `told` spares a look at what this
/// watcher has said already, and a restart finds it on the hub.
async fn tell_asked(hub: &dyn Hub, told: &mut BTreeSet<(Task, String)>) -> Result<BTreeSet<Task>> {
    let open = all(hub).await?;
    if open.is_empty() {
        return Ok(BTreeSet::new());
    }
    let tasks = with_worker(hub).await?;
    for task in &tasks {
        // State names the pull request, as for the cap of the repository.
        let key = format!("doc.state.task.{}", task.key());
        let row = hub.doc_get(&key).await?;
        let pull = row.and_then(|d| d.value["pr"]["number"].as_u64());
        for q in of(hub, &open, task, pull.as_slice()).await? {
            if !told.insert((task.clone(), q.id.clone())) {
                continue;
            }
            let id = format!("{ASKED}-{}-{}", q.id, crate::review::scope(task));
            let why = format!("the question {} to the owner holds the task", q.id);
            wake::once(hub, task, id, 0, ASKED, "again", why).await?;
        }
    }
    Ok(tasks)
}

/// Look once at what is listed now, and at the questions that are open.
pub(crate) async fn wakes(hub: &dyn Hub) -> Result<()> {
    let (list, _) = List::read(hub).await?;
    look(hub, &list).await?;
    tell_asked(hub, &mut BTreeSet::new()).await.map(drop)
}

/// Follow the list, the questions, and the text of each issue that names one.
/// While a question is open, follow the text of each task with a worker too: an
/// edit can name it. A watch gives the current text first, so a look follows
/// each that is opened, and a restart resumes from the list.
pub(crate) async fn watch(hub: Arc<dyn Hub>) -> Result<()> {
    let mut lists = hub.doc_watch(HELD).await?;
    let mut threads = hub.doc_watch_all(THREADS).await?;
    let mut texts = SelectAll::new();
    let mut watched = BTreeSet::new();
    let mut told = BTreeSet::new();
    let (mut list, _) = List::read(hub.as_ref()).await?;
    loop {
        // One look serves every change that is here already.
        while let Some(Some(text)) = texts.next().now_or_never() {
            text?;
        }
        while let Some(thread) = threads.next().now_or_never() {
            let Some(thread) = thread else { return Ok(()) };
            thread?;
        }
        look(hub.as_ref(), &list).await?;
        let mut named = tell_asked(hub.as_ref(), &mut told).await?;
        let by_text = |h: &&Held| h.questions.iter().any(|q| q.text);
        named.extend(list.held.iter().filter(by_text).map(|h| h.task.clone()));
        if named != watched {
            texts = SelectAll::new();
            for task in &named {
                texts.push(hub.doc_watch(&text_key(task)).await?);
            }
            watched = named;
        }
        tokio::select! {
            doc = lists.next() => {
                let Some(doc) = doc else { return Ok(()) };
                let doc = doc?;
                list = if doc.is_deleted() {
                    List::default()
                } else {
                    serde_json::from_value(doc.value)?
                };
            }
            thread = threads.next() => {
                let Some(thread) = thread else { return Ok(()) };
                thread?;
            }
            Some(doc) = texts.next(), if !texts.is_empty() => {
                doc?;
            }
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
