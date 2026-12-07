//! A local copy of the hub's note history and turn records, which the hub keeps 14 days
//! (`NOTES_MAX_AGE`, `TURNS_MAX_AGE`). Read only on the hub; each file is replaced whole.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;

use anyhow::Context as _;
use hgl_ai_bus::Bus;
use hgl_ai_proto::turns::{TURNS_PREFIX, TurnRecord};
use hgl_ai_proto::{Note, SUBJECT_PREFIX};
use serde::{Deserialize, Serialize};

use super::files;

pub(super) const NOTES: &str = "notes.jsonl";
pub(super) const TURNS: &str = "turns.jsonl";
const LOCK: &str = ".lock";
const PAGE: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ArchivedNote {
    pub seq: u64,
    pub note: Note,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ArchivedTurn {
    pub seq: u64,
    pub record: TurnRecord,
}

/// The subjects the archive reads: every note subject, seat notes (`hgl.notes.<seat>`)
/// and the owner's, screen's, builders' and build-recovery notices
/// (`hgl.notes.owner.<seat>`, `hgl.notes.screen.<seat>`, `hgl.notes.builder.<seat>`,
/// `hgl.notes.build-recovery.<seat>`, PROTO-20, hgl-ai#1383). A single-token filter would
/// miss the nested ones.
pub(super) fn note_subjects() -> Vec<String> {
    vec![format!("{SUBJECT_PREFIX}.>")]
}

/// What the hub still holds.
pub(super) trait History {
    /// Every note on [`note_subjects`] after stream sequence `after`, in order.
    fn notes_after(&self, after: u64) -> impl Future<Output = anyhow::Result<Vec<ArchivedNote>>>;
    /// Every turn record after stream sequence `after`, in order.
    fn turns_after(&self, after: u64) -> impl Future<Output = anyhow::Result<Vec<ArchivedTurn>>>;
}

impl History for Bus {
    async fn notes_after(&self, after: u64) -> anyhow::Result<Vec<ArchivedNote>> {
        let mut out = Vec::new();
        let mut from = after.saturating_add(1);
        loop {
            let (page, last) = self
                .read_subjects_page(note_subjects(), from, PAGE, None)
                .await?;
            out.extend(page.into_iter().map(|n| ArchivedNote {
                seq: n.seq,
                note: n.note,
            }));
            match last {
                Some(last) if last >= from => from = last.saturating_add(1),
                _ => return Ok(out),
            }
        }
    }

    async fn turns_after(&self, after: u64) -> anyhow::Result<Vec<ArchivedTurn>> {
        let mut out = Vec::new();
        self.history_find(
            hgl_ai_proto::STREAM_TURNS,
            &format!("{TURNS_PREFIX}.>"),
            chrono::DateTime::UNIX_EPOCH,
            |m| {
                if m.seq > after
                    && let Ok(record) = serde_json::from_slice::<TurnRecord>(&m.payload)
                    && record.subject() == m.subject
                {
                    out.push(ArchivedTurn { seq: m.seq, record });
                }
                false
            },
        )
        .await?;
        Ok(out)
    }
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct Counts {
    pub notes: usize,
    pub notes_new: usize,
    pub turns: usize,
    pub turns_new: usize,
}

/// Add what `hub` holds beyond the archive in `dir` (created if missing). One run at a
/// time per directory (a second waits for the first); a crash leaves each file whole, and
/// a rerun adds what is missing.
pub(super) async fn update(hub: &impl History, dir: &Path) -> anyhow::Result<Counts> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let _lock = files::lock(&dir.join(LOCK), files::Wait::Yes)?;
    let mut counts = Counts::default();

    let notes = load(&dir.join(NOTES), |n: &ArchivedNote| n.seq)?;
    let after = notes.keys().next_back().copied().unwrap_or(0);
    let (notes, new) = merge(notes, hub.notes_after(after).await?, |n| n.seq);
    files::write_lines(&dir.join(NOTES), &notes)?;
    (counts.notes, counts.notes_new) = (notes.len(), new);

    let turns = load(&dir.join(TURNS), |t: &ArchivedTurn| t.seq)?;
    let after = turns.keys().next_back().copied().unwrap_or(0);
    let (turns, new) = merge(turns, hub.turns_after(after).await?, |t| t.seq);
    files::write_lines(&dir.join(TURNS), &turns)?;
    (counts.turns, counts.turns_new) = (turns.len(), new);
    Ok(counts)
}

/// The archived notes in `dir`, in stream order.
pub(super) fn load_notes(dir: &Path) -> anyhow::Result<Vec<ArchivedNote>> {
    let path = dir.join(NOTES);
    if !path.exists() {
        anyhow::bail!(
            "{} holds no archive; run `hgl-ai backtest archive` first",
            dir.display()
        );
    }
    Ok(load(&path, |n: &ArchivedNote| n.seq)?
        .into_values()
        .collect())
}

fn load<T: serde::de::DeserializeOwned>(
    path: &Path,
    seq: impl Fn(&T) -> u64,
) -> anyhow::Result<BTreeMap<u64, T>> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    Ok(files::read_lines(path)?
        .into_iter()
        .map(|v| (seq(&v), v))
        .collect())
}

/// `old` with each of `fresh` whose sequence it lacks; the archive's copy wins.
fn merge<T>(mut old: BTreeMap<u64, T>, fresh: Vec<T>, seq: impl Fn(&T) -> u64) -> (Vec<T>, usize) {
    let mut new = 0;
    for v in fresh {
        if let std::collections::btree_map::Entry::Vacant(e) = old.entry(seq(&v)) {
            e.insert(v);
            new += 1;
        }
    }
    (old.into_values().collect(), new)
}
