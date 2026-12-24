//! doc.state.usual.<repo>: how long each step of a task usually takes
//! (hgl-ai#3880). A replay folds the same changes at the same hub times, so
//! it gives the same figures.
use super::*;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

// The median is of the last durations alone, so it follows a change of pace.
const KEPT: usize = 50;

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
pub struct Usual {
    #[serde(with = "saved::nested")]
    repos: BTreeMap<String, BTreeMap<RowKey, VecDeque<u64>>>,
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
            if recent.len() == KEPT {
                recent.pop_front();
            }
            recent.push_back(step.seconds);
        }
        self.changed.insert(repo.into(), e.folded.clone());
    }

    /// The documents that changed since the last call. A replay asks once,
    /// at its end, since each document has every row of its repository.
    pub fn documents(&mut self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.changed)
            .into_iter()
            .map(|(repo, folded)| {
                let rows: Vec<_> = self.repos[&repo].iter().map(row).collect();
                (
                    format!("doc.state.usual.{}", token(&repo)),
                    json!({"repo":repo,"folded":folded,"rows":rows}),
                )
            })
            .collect()
    }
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
