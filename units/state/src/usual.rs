//! doc.state.usual.<repo>: how long each step of a task usually takes
//! (hgl-ai#3880). A replay folds the same changes at the same hub times, so
//! it gives the same figures.
use super::*;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

// The fold keeps this many whatever the setting is. So the setting is no part of
// a saved picture, and a change of it needs no full read. It is also the most that
// can be shown: the console refuses a document with more in a row (hgl-ai#7157).
const KEPT: usize = 50;
// The bound of a document's rows, well below the hub's limit. HEAD is room for
// the fields beside the rows.
#[cfg(test)]
const BYTES: usize = 512 * 1024;
const HEAD: usize = 1024;

/// How many of the last durations a document shows, and its median is of:
/// `usual_durations`. Of few, the median follows a change of pace sooner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shown(usize);
impl Default for Shown {
    fn default() -> Self {
        Self(KEPT)
    }
}
impl Shown {
    pub fn new(durations: i64) -> Result<Self> {
        usize::try_from(durations)
            .ok()
            .filter(|n| (1..=KEPT).contains(n))
            .map(Self)
            .with_context(|| format!("usual_durations is {durations}, and not from 1 to {KEPT}"))
    }
}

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
    // The last event of each repository that gave a duration.
    folded: BTreeMap<String, Value>,
    // The repositories whose document is behind.
    changed: BTreeSet<String>,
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
        self.folded.insert(repo.into(), e.folded.clone());
        self.changed.insert(repo.into());
    }

    /// The documents that changed since the last call. A replay asks once,
    /// at its end, since each document has every row of its repository.
    pub fn documents(&mut self, shown: Shown, budget: usize) -> Vec<(String, Value)> {
        std::mem::take(&mut self.changed)
            .iter()
            .map(|repo| self.document(repo, shown, budget))
            .collect()
    }

    /// The document of every repository, changed or not.
    pub fn all(&self, shown: Shown, budget: usize) -> Vec<(String, Value)> {
        self.repos
            .keys()
            .map(|repo| self.document(repo, shown, budget))
            .collect()
    }

    fn document(&self, repo: &str, shown: Shown, budget: usize) -> (String, Value) {
        let rows = fitting(&self.repos[repo], shown, budget);
        (
            format!("doc.state.usual.{}", token(repo)),
            json!({"repo":repo,"folded":self.folded[repo],"rows":rows}),
        )
    }
}

/// The rows that fit the document. A unit's row whose last duration is the
/// oldest is left out first. Rows over all tasks are left out last. Of rows with a duration from the same event, the
/// first by key goes first. A row left out is kept, and a new duration makes it
/// one of the newest.
fn fitting(steps: &BTreeMap<RowKey, Recent>, shown: Shown, budget: usize) -> Vec<Value> {
    let rows: Vec<_> = steps
        .iter()
        .map(|(key, recent)| {
            let row = row(key, &recent.seconds, shown);
            let size = row.to_string().len() + 1;
            (key, recent.place, row, size)
        })
        .collect();
    let mut bytes = HEAD + rows.iter().map(|(.., size)| size).sum::<usize>();
    let mut oldest: Vec<_> = (0..rows.len()).filter(|&i| rows[i].0.2.is_some()).collect();
    // Stable, so rows of one event go in the order of their keys.
    oldest.sort_by_key(|&i| rows[i].1);
    let overall = (0..rows.len()).filter(|&i| rows[i].0.2.is_none());
    let mut cut = BTreeSet::new();
    for i in oldest.into_iter().chain(overall) {
        if bytes <= budget {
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

fn row((state, on, unit): &RowKey, kept: &VecDeque<u64>, shown: Shown) -> Value {
    let earlier = kept.len().saturating_sub(shown.0);
    let recent: Vec<_> = kept.iter().copied().skip(earlier).collect();
    let mut row = json!({"state":state,"usual_s":median(&recent),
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
fn median(recent: &[u64]) -> u64 {
    let mut sorted = recent.to_vec();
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
        usual.folded.insert("demo".into(), folded);
        usual.changed.insert("demo".into());
        let most = Shown(KEPT);
        let docs = usual.documents(most, BYTES);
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
        usual.changed.insert("demo".into());
        let (_, doc) = usual.documents(most, BYTES).pop().unwrap();
        assert!(
            rows(&doc["rows"])
                .iter()
                .any(|r| r["unit"] == unit(UNITS - 1))
        );
        assert!(serde_json::to_vec(&doc).unwrap().len() <= BYTES);
    }

    #[test]
    fn the_setting_takes_one_to_what_is_kept() {
        assert_eq!(Shown::default(), Shown::new(50).unwrap());
        for good in [1, KEPT as i64] {
            assert_eq!(Shown::new(good).unwrap(), Shown(good as usize));
        }
        for bad in [i64::MIN, -1, 0, KEPT as i64 + 1, i64::MAX] {
            let why = Shown::new(bad).unwrap_err().to_string();
            assert!(why.contains("from 1 to 50"), "{why}");
        }
    }
}
