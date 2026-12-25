//! doc.state.usual.<repo>: how long each step of a task usually takes
//! (hgl-ai#3880). A replay folds the same changes at the same hub times, so
//! it gives the same figures.
use super::*;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

// The median is of the last durations alone, so it follows a change of pace.
const KEPT: usize = 50;
// The bound of a document's rows, well below the hub's limit. HEAD is room for
// the fields beside the rows.
const BYTES: usize = 512 * 1024;
const HEAD: usize = 1024;

/// A step that a task has left.
pub struct Step {
    pub state: String,
    /// What a WAITING task waited for, and otherwise empty.
    pub on: String,
    pub units: BTreeSet<String>,
    pub seconds: u64,
}

// The state, what it waited for, and the unit. No unit: over all tasks.
type RowKey = (String, String, Option<String>);

#[derive(Clone, Default, Serialize, Deserialize)]
struct Recent {
    /// The place in EVT of the event that gave the last duration.
    place: u64,
    seconds: VecDeque<u64>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Usual {
    #[serde(with = "saved::nested")]
    repos: BTreeMap<String, BTreeMap<RowKey, Recent>>,
    // The last event folded of each repository whose document is behind.
    changed: BTreeMap<String, Value>,
}

impl Usual {
    pub fn add(&mut self, repo: &str, step: Step, e: &Event) {
        let steps = self.repos.entry(repo.into()).or_default();
        for unit in std::iter::once(None).chain(step.units.into_iter().map(Some)) {
            let recent = steps
                .entry((step.state.clone(), step.on.clone(), unit))
                .or_default();
            if recent.seconds.len() == KEPT {
                recent.seconds.pop_front();
            }
            recent.seconds.push_back(step.seconds);
            recent.place = e.msg.place.seq;
        }
        self.changed.insert(repo.into(), e.folded.clone());
    }

    /// The documents that changed since the last call. A replay asks once,
    /// at its end, since each document has every row of its repository.
    pub fn documents(&mut self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.changed)
            .into_iter()
            .map(|(repo, folded)| {
                let rows = shown(&self.repos[&repo]);
                (
                    format!("doc.state.usual.{}", token(&repo)),
                    json!({"repo":repo,"folded":folded,"rows":rows}),
                )
            })
            .collect()
    }
}

/// The rows that fit the document. A unit's row whose last duration is the
/// oldest is left out first, and the rows over all tasks never are: there is
/// one for each step alone. Of rows with a duration from the same event, the
/// first by key goes first. A row left out is kept, and a new duration makes it
/// one of the newest.
fn shown(steps: &BTreeMap<RowKey, Recent>) -> Vec<Value> {
    let rows: Vec<_> = steps
        .iter()
        .map(|(key, recent)| {
            let row = row((key, &recent.seconds));
            let size = row.to_string().len() + 1;
            (key, recent.place, row, size)
        })
        .collect();
    let mut bytes = HEAD + rows.iter().map(|(.., size)| size).sum::<usize>();
    let mut oldest: Vec<_> = (0..rows.len()).filter(|&i| rows[i].0.2.is_some()).collect();
    // Stable, so rows of one event go in the order of their keys.
    oldest.sort_by_key(|&i| rows[i].1);
    let mut cut = BTreeSet::new();
    for i in oldest {
        if bytes <= BYTES {
            break;
        }
        bytes -= rows[i].3;
        cut.insert(i);
    }
    rows.into_iter()
        .enumerate()
        .filter(|(i, _)| !cut.contains(i))
        .map(|(_, (_, _, row, _))| row)
        .collect()
}

fn row(((state, on, unit), recent): (&RowKey, &VecDeque<u64>)) -> Value {
    let mut row = json!({"state":state,"usual_s":median(recent),
        "count":recent.len(),"recent_s":recent});
    if !on.is_empty() {
        row["for"] = json!(on);
    }
    if let Some(unit) = unit {
        row["unit"] = json!(unit);
    }
    row
}

/// The units that an issue's labels name, as `unit:<unit>`. A name that the
/// contract does not take has no row.
pub fn labelled_units(names: &[Value]) -> BTreeSet<String> {
    names
        .iter()
        .filter_map(|name| text(name).strip_prefix("unit:"))
        .filter(|unit| {
            unit.len() <= 32
                && unit.starts_with(|c: char| c.is_ascii_lowercase())
                && unit
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        .map(str::to_owned)
        .collect()
}

// Of an even count, the mean of the middle two, in whole seconds.
fn median(recent: &VecDeque<u64>) -> u64 {
    let mut sorted: Vec<_> = recent.iter().copied().collect();
    sorted.sort_unstable();
    let n = sorted.len();
    (sorted[(n - 1) / 2] + sorted[n / 2]) / 2
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(n: u64) -> String {
        format!("unit-{n:04}")
    }

    #[test]
    fn a_document_keeps_to_its_bytes_and_leaves_out_the_oldest_units() {
        const UNITS: u64 = 2_000;
        let row_of = |place| Recent {
            place,
            seconds: (0..KEPT as u64).map(|n| 1_000_000 + n).collect(),
        };
        let mut steps = BTreeMap::new();
        // The oldest of all, and yet it stays: it is over all tasks.
        steps.insert(("CODING".to_owned(), String::new(), None), row_of(1));
        for n in 0..UNITS {
            // The first by name has the newest duration.
            let key = ("CODING".to_owned(), String::new(), Some(unit(n)));
            steps.insert(key, row_of(UNITS + 1 - n));
        }
        let mut usual = Usual::default();
        usual.repos.insert("demo".into(), steps);
        let folded = json!({"id":"e".repeat(160),"place":u64::MAX});
        usual.changed.insert("demo".into(), folded.clone());
        let docs = usual.documents();
        let [(key, doc)] = docs.as_slice() else {
            panic!("{} documents", docs.len())
        };
        assert_eq!(key, "doc.state.usual.demo");
        assert!(schema::accepts("doc.state.usual.v1", doc));
        let size = serde_json::to_vec(doc).unwrap().len();
        assert!(size <= BYTES && size > BYTES - 4_096, "{size}");
        let all = rows(&doc["rows"]);
        assert!(all[0].get("unit").is_none());
        let units: Vec<_> = all[1..].iter().map(|r| text(&r["unit"])).collect();
        let newest: Vec<_> = (0..units.len() as u64).map(unit).collect();
        assert_eq!(units, newest);
        assert!(units.len() < UNITS as usize);

        // One that was left out is shown once its duration is the newest.
        let last = ("CODING".to_owned(), String::new(), Some(unit(UNITS - 1)));
        let steps = usual.repos.get_mut("demo").unwrap();
        assert_eq!(steps.len() as u64, UNITS + 1, "none is forgotten");
        steps.get_mut(&last).unwrap().place = UNITS + 2;
        usual.changed.insert("demo".into(), folded);
        let (_, doc) = usual.documents().pop().unwrap();
        assert!(
            rows(&doc["rows"])
                .iter()
                .any(|r| r["unit"] == unit(UNITS - 1))
        );
        assert!(serde_json::to_vec(&doc).unwrap().len() <= BYTES);
    }
}
