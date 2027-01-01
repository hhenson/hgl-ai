//! Queue membership belongs to the task fold. For a later fold, trace the
//! interval from the known label through that fold, including skipped events.
use crate::{
    Complexity, Task,
    events::{Fact, fact},
    evt::{At, Origin},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{EventStep, Hub, Place, Time, hub::EVENTS};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

const NOTE: &str = "evt.bridge.note";

#[derive(Deserialize)]
struct Part {
    #[serde(flatten)]
    task: Task,
    part: Option<usize>,
    parts: Option<usize>,
    rows: Vec<Event>,
    folded: Fold,
    /// When state wrote it.
    #[serde(skip)]
    created: Option<Time>,
}

/// The first timeline part, which carries the folded place.
pub(crate) fn key(task: &Task) -> String {
    format!("doc.state.timeline.{}", task.key())
}

/// The place a first timeline part, or a task's document, is folded through.
pub(crate) fn folded_in(first: &serde_json::Value) -> Option<u64> {
    first["folded"]["place"].as_u64()
}

async fn read_part(hub: &dyn Hub, task: &Task, number: usize) -> Result<Option<Part>> {
    let mut key = key(task);
    if number > 1 {
        key.push_str(&format!(".{number}"));
    }
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok(None);
    };
    let mut part: Part = serde_json::from_value(doc.value)?;
    part.created = Some(doc.created);
    ensure!(
        part.task == *task && part.part.unwrap_or(1) == number,
        "wrong timeline part"
    );
    Ok(Some(part))
}

async fn read_parts(hub: &dyn Hub, task: &Task) -> Result<Option<Vec<Part>>> {
    let Some(first) = read_part(hub, task, 1).await? else {
        return Ok(None);
    };
    let count = first.parts.unwrap_or(1);
    let mut parts = vec![first];
    for number in 2..=count {
        let Some(part) = read_part(hub, task, number).await? else {
            return Ok(None);
        };
        parts.push(part);
    }
    Ok(Some(parts))
}

/// All parts as one fold left them.
async fn still(hub: &dyn Hub, task: &Task) -> Result<Option<Vec<Part>>> {
    let Some(parts) = read_parts(hub, task).await? else {
        return Ok(None);
    };
    // The first part is written last.
    let header = |p: &Part| (p.parts, p.folded.place, p.folded.id.clone());
    let now = read_part(hub, task, 1).await?;
    let same = now.as_ref().map(header) == parts.first().map(header);
    Ok(same.then_some(parts))
}

#[derive(Deserialize)]
struct Fold {
    place: u64,
    id: String,
}

#[derive(Deserialize)]
struct Event {
    place: u64,
    id: String,
    kind: String,
    /// What a bridge said of a note.
    #[serde(default)]
    note: Option<Value>,
}

/// The notes of a task that a bridge took and that no turn or drop ended, by their IDs.
/// Each has the last that was said of it. One that was moved is among them, with the seat
/// that it left.
#[derive(Default)]
pub(crate) struct OpenNotes(pub BTreeMap<String, Value>);

impl OpenNotes {
    fn hear(&mut self, id: &Value, said: Value) {
        let Some(id) = id.as_str() else {
            return;
        };
        if matches!(said["end"].as_str(), Some("turn" | "drop")) {
            self.0.remove(id);
        } else {
            self.0.insert(id.to_owned(), said);
        }
    }
}

/// The notes that wait by the task's timeline, or none while state writes it anew. With
/// `ahead` also by what the bridges said after its last event, which state can have yet
/// to fold: so many places are asked for at once.
pub(crate) async fn open_notes(
    hub: &dyn Hub,
    task: &Task,
    ahead: Option<usize>,
) -> Result<Option<OpenNotes>> {
    let parts = still(hub, task).await?;
    if parts.is_none() && hub.doc_get(&key(task)).await?.is_some() {
        return Ok(None);
    }
    // Without a timeline the bridges alone tell of them.
    let parts = parts.unwrap_or_default();
    let last = parts.first().map(|p| (p.folded.place, p.created));
    let mut open = OpenNotes::default();
    // The rows are in the hub's order, also across an EVT that was made again.
    for note in parts
        .into_iter()
        .flat_map(|p| p.rows)
        .filter_map(|r| r.note)
    {
        open.hear(&note["id"].clone(), note);
    }
    let Some(ahead) = ahead else {
        return Ok(Some(open));
    };
    let after = match last {
        Some(fold) => suffix_start(hub, fold).await?,
        None => 0,
    };
    let task = json!(task);
    let of_task = |body: &Value| {
        let seat = json!({"repo":body["seat"]["repo"],"issue":body["seat"]["issue"]});
        body["task"] == task || seat == task
    };
    crate::evt::steps_since(hub, NOTE, after, ahead, |step| {
        if let EventStep::Event(m) = step
            && m.env.sender.starts_with("bridge.")
            && of_task(&m.body)
        {
            open.hear(&m.body["note"].clone(), m.body);
        }
    })
    .await?;
    Ok(Some(open))
}

pub(crate) type DatedFold = (u64, Option<Time>);

/// A place in an EVT that has gone says nothing of today's suffix.
pub(crate) async fn suffix_start(hub: &dyn Hub, (place, saved): DatedFold) -> Result<u64> {
    Ok(if Origin::left(hub, place, saved).await?.is_some() {
        0
    } else {
        place
    })
}

/// The task's retained events of one kind in EVT order, and the dated place
/// through which the state unit has folded the timeline (none when it is
/// absent).
pub(crate) async fn events(
    hub: &dyn Hub,
    task: &Task,
    kind: &str,
) -> Result<(Vec<(String, u64)>, Option<DatedFold>)> {
    let Some(parts) = read_parts(hub, task).await? else {
        return Ok((Vec::new(), None));
    };
    let folded = parts.first().map(|p| (p.folded.place, p.created));
    let mut turns: Vec<_> = parts
        .into_iter()
        .flat_map(|p| p.rows)
        .filter(|e| e.kind == kind)
        .map(|e| (e.id, e.place))
        .collect();
    turns.sort_by_key(|(_, at)| *at);
    Ok((turns, folded))
}

/// A task's retained events as one fold left them.
pub(crate) struct Line(Vec<Event>);

impl Line {
    /// The ID and the EVT place of each event of one kind, in EVT order.
    pub fn of(&self, kind: &str) -> Vec<(String, u64)> {
        let rows = self.0.iter().filter(|e| e.kind == kind);
        rows.map(|e| (e.id.clone(), e.place)).collect()
    }
}

/// The task's whole timeline, or none while state has not written all of it or
/// is writing it anew. A landing in it has every earlier event beside it.
pub(crate) async fn whole(hub: &dyn Hub, task: &Task) -> Result<Option<Line>> {
    let Some(parts) = still(hub, task).await? else {
        return Ok(None);
    };
    let rows: Vec<_> = parts.into_iter().flat_map(|p| p.rows).collect();
    let ordered = rows.windows(2).all(|pair| pair[0].place < pair[1].place);
    Ok(ordered.then_some(Line(rows)))
}

pub(crate) struct Label {
    pub at: At,
    pub id: String,
    pub class: Option<Complexity>,
    pub names: Vec<String>,
}

pub(crate) async fn labels(
    hub: &dyn Hub,
    task: &Task,
    anchor: (u64, &str),
    through: (u64, &str),
    history: &crate::review::History,
) -> Result<Vec<Label>> {
    if anchor == through {
        return Ok(Vec::new());
    }
    let parts = read_parts(hub, task)
        .await?
        .context("waiting for task timeline")?;
    ensure!(
        parts.iter().any(|p| p.folded.place > through.0
            || (p.folded.place == through.0 && p.folded.id == through.1)),
        "timeline behind task"
    );

    let rows: Vec<_> = parts
        .into_iter()
        .flat_map(|p| p.rows)
        .filter(|e| e.place >= anchor.0 && e.place <= through.0)
        .collect();
    ensure!(
        rows.first()
            .is_some_and(|e| (e.place, e.id.as_str()) == anchor && e.kind == "evt.forge.issue")
            && rows
                .last()
                .is_some_and(|e| (e.place, e.id.as_str()) == through)
            && rows.windows(2).all(|pair| pair[0].place < pair[1].place),
        "timeline does not cover label through task fold"
    );
    let mut found = Vec::new();
    let mut ids = std::collections::BTreeSet::new();
    for event in rows.iter().skip(1).filter(|e| e.kind == "evt.forge.issue") {
        if history.seen(&event.id) || !ids.insert(&event.id) {
            continue;
        }
        let m = hub
            .read_at(&Place::new(EVENTS, event.place))
            .await?
            .context("missing timeline issue event")?;
        ensure!(
            m.env.id == event.id
                && m.env.kind == event.kind
                && m.env.sender == "forge"
                && m.place.stream == EVENTS
                && m.place.seq == event.place
                && m.env.about.as_ref().and_then(|a| a.repo.as_ref()) == Some(&task.repo)
                && m.body["number"] == task.issue,
            "timeline issue mismatch"
        );
        if let Fact::Labelled(_, class) = fact(&m)? {
            found.push(Label {
                at: At::read(hub, &m).await?,
                id: event.id.clone(),
                names: serde_json::from_value(m.body["names"].clone())?,
                class,
            });
        }
    }
    Ok(found)
}

#[cfg(test)]
#[tokio::test]
async fn reads_the_timeline_copy_of_a_repeated_label() {
    use crate::review::History;
    use hgl_ai_kit::{About, Draft, hub::memory::MemoryHub};

    let (memory, _) = MemoryHub::scripted();
    let forge = memory.connect("forge");
    let hub = memory.connect("coordinator");
    let task = Task {
        repo: "demo".into(),
        issue: 12,
    };
    let kind = "evt.forge.issue";
    let about = About {
        repo: Some(task.repo.clone()),
        issue: Some(task.issue),
        ..About::default()
    };
    let anchor = forge
        .publish(
            Draft::new(kind, json!({"number": task.issue}))
                .id("anchor")
                .about(about.clone()),
        )
        .await
        .unwrap();
    let first = forge
        .publish(
            Draft::new(
                kind,
                json!({
                    "kind": "issue-labelled",
                    "number": task.issue,
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z",
                    "labels": [],
                    "names": ["queued"]
                }),
            )
            .id("label")
            .about(about),
        )
        .await
        .unwrap();
    let message = hub.read_at(&first.place).await.unwrap().unwrap();
    let copy = memory.inject("evt.forge.issue.v1", message.encode());
    assert_eq!(
        hub.fetch("label").await.unwrap().unwrap().place,
        first.place
    );
    assert!(copy.seq > first.place.seq);

    memory
        .connect("state")
        .doc_create(
            &key(&task),
            json!({
                "repo": task.repo, "issue": task.issue,
                "folded": {"place": copy.seq, "id": "label"},
                "rows": [
                    {"place": anchor.place.seq, "id": "anchor", "kind": kind},
                    {"place": copy.seq, "id": "label", "kind": kind}
                ]
            }),
        )
        .await
        .unwrap();

    let found = labels(
        &hub,
        &task,
        (anchor.place.seq, "anchor"),
        (copy.seq, "label"),
        &History::default(),
    )
    .await
    .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, "label");
    assert_eq!(found[0].at.seq, copy.seq);
    assert_eq!(found[0].names, ["queued"]);
}
