//! Queue membership belongs to the task fold. For a later fold, trace the
//! interval from the known label through that fold, including skipped events.
use crate::{
    Complexity, Task,
    events::{Fact, fact},
    evt::At,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::Hub;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Part {
    #[serde(flatten)]
    task: Task,
    part: Option<usize>,
    parts: Option<usize>,
    rows: Vec<Event>,
    folded: Fold,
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
    let part: Part = serde_json::from_value(doc.value)?;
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

/// The notes of the task that a bridge took and that no turn or drop ended, each as
/// its last row tells of it. One that was moved is among them, with the seat that it
/// left.
pub(crate) async fn open_notes(hub: &dyn Hub, task: &Task) -> Result<BTreeMap<String, Value>> {
    let parts = read_parts(hub, task).await?.unwrap_or_default();
    let mut rows: Vec<_> = parts.into_iter().flat_map(|p| p.rows).collect();
    rows.sort_by_key(|row| row.place);
    let mut open = BTreeMap::new();
    for note in rows.into_iter().filter_map(|row| row.note) {
        let Some(id) = note["id"].as_str().map(str::to_owned) else {
            continue;
        };
        if matches!(note["end"].as_str(), Some("turn" | "drop")) {
            open.remove(&id);
        } else {
            open.insert(id, note);
        }
    }
    Ok(open)
}

/// The task's retained events of one kind in EVT order, and the place
/// through which the state unit has folded the timeline (none when it is
/// absent).
pub(crate) async fn events(
    hub: &dyn Hub,
    task: &Task,
    kind: &str,
) -> Result<(Vec<(String, u64)>, Option<u64>)> {
    let Some(parts) = read_parts(hub, task).await? else {
        return Ok((Vec::new(), None));
    };
    let folded = parts.iter().map(|p| p.folded.place).max();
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
    let Some(parts) = read_parts(hub, task).await? else {
        return Ok(None);
    };
    // The first part is written last.
    let header = |p: &Part| (p.parts, p.folded.place, p.folded.id.clone());
    let now = read_part(hub, task, 1).await?;
    if now.as_ref().map(header) != parts.first().map(header) {
        return Ok(None);
    }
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
            .fetch(&event.id)
            .await?
            .context("missing timeline issue event")?;
        ensure!(
            m.env.kind == event.kind
                && m.env.sender == "forge"
                && m.place.stream == "EVT"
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
