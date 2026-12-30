//! Project one retained rules document onto this task at this look.
use crate::{
    evidence::Target,
    review_facts::Change,
    review_judge::{Limits, matches_flow},
    review_policy::When,
};
use hgl_ai_kit::{Time, clock::parse_stamp};
use serde_json::{Value, json};

const JOIN: [&str; 6] = [
    "pull-request",
    "reviewed",
    "signed",
    "no-finding",
    "merges",
    "no-hold",
];
const LINES: [&str; 7] = [
    "pull-request",
    "reviewed",
    "signed",
    "no-finding",
    "tested",
    "merges",
    "no-hold",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Flow {
    join: Vec<String>,
    land: Vec<String>,
    pub judged: Option<Value>,
    pub until: Option<Time>,
    pub minutes: u64,
}

fn select<'a>(doc: &'a Value, change: &Change, limits: &Limits) -> Option<&'a Value> {
    for row in doc["flow"].as_array()? {
        let condition: When = match row.get("when") {
            None => When::default(),
            Some(v) => serde_json::from_value(v.clone()).ok()?,
        };
        if matches_flow(&condition, change, limits)? {
            return Some(row);
        }
    }
    None
}

impl Flow {
    pub fn read(doc: &Value, t: Target<'_>, change: &Change, limits: &Limits, now: Time) -> Self {
        let row = select(doc, change, limits);
        let needs = |step: &str| -> Vec<String> {
            row.and_then(|r| r["steps"][step]["needs"].as_array())
                .map(|a| {
                    a.iter()
                        .map(|v| v.as_str().unwrap_or("").to_owned())
                        .collect()
                })
                .unwrap_or_else(|| {
                    JOIN.into_iter()
                        .chain((step == "land").then_some("tested"))
                        .map(String::from)
                        .collect()
                })
        };
        let mut join = needs("join");
        let mut land = needs("land");
        let mut judged = json!({"exceptions":[]});
        if let Some(r) = row {
            judged["rule"] =
                json!({"id":r["id"],"rev":r["set"]["rev"].as_u64().unwrap_or(0),"needs":land});
        }
        let mut exceptions = vec![];
        let mut until = None;
        // The receiver still requires the gate, even if absent from the row.
        for proof in JOIN {
            let waiver = doc["waivers"]
                .as_object()
                .into_iter()
                .flat_map(|w| w.values())
                .filter(|w| {
                    w["repo"] == t.repo
                        && w["issue"] == t.issue
                        && w["head"] == t.head
                        && w["proof"] == proof
                })
                .find_map(|w| {
                    let end = parse_stamp(w["until"].as_str()?)?;
                    (now < end).then_some((end, &w["set"]))
                });
            if waiver.is_some() {
                join.retain(|p| p != proof);
            }
            let (kind, set) = if !land.iter().any(|p| p == proof) {
                ("omitted", &row.expect("only a row omits a proof")["set"])
            } else if let Some((end, set)) = waiver {
                until = Some(until.map_or(end, |old: Time| old.min(end)));
                land.retain(|p| p != proof);
                ("waived", set)
            } else {
                continue;
            };
            let mut exception = json!({"kind":kind,"proof":proof});
            if !set.is_null() {
                exception["by"] = set["by"].clone();
                exception["reason"] = set["reason"].clone();
            }
            exceptions.push(exception);
        }
        let report = row.is_some() || !exceptions.is_empty();
        judged["exceptions"] = json!(exceptions);
        Self {
            join,
            land,
            judged: report.then_some(judged),
            until,
            minutes: doc["lander"]["review_wait"][t.repo].as_u64().unwrap_or(20),
        }
    }
    pub fn land(&self, n: usize) -> bool {
        n == 5 || self.land.iter().any(|p| p == LINES[n - 1])
    }
    pub fn join(&self, n: usize) -> bool {
        self.join.iter().any(|p| p == LINES[n - 1])
    }
    pub fn unknown(&self, join: bool) -> Option<&str> {
        let list = if join { &self.join } else { &self.land };
        list.iter().map(String::as_str).find(|p| !LINES.contains(p))
    }
}
