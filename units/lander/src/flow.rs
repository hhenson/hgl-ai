//! Project one retained rules document onto this task at this look.
use crate::{
    evidence::Target,
    review_facts::Change,
    review_judge::{Limits, matches_flow},
    review_policy::{PolicyDoc, When},
};
use hgl_ai_kit::{Hub, Time, clock::parse_stamp, way::Check};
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

/// Health checks the same selectors even when the queue is empty.
fn condition(index: usize, row: &Value) -> Result<When, String> {
    match row.get("when") {
        None => Ok(When::default()),
        Some(v) => serde_json::from_value(v.clone()).map_err(|_| {
            format!(
                "flow row {} has an unknown or unreadable condition",
                index + 1
            )
        }),
    }
}

fn readable_rows(flow: &Value) -> Option<&[Value]> {
    let rows = flow.as_array()?;
    let mut ids = std::collections::BTreeSet::new();
    (rows.len() <= 64
        && crate::schema::flow_rules(flow)
        && rows.iter().all(|row| ids.insert(row["id"].as_str())))
    .then_some(rows.as_slice())
}

pub(crate) async fn health(hub: &dyn Hub) -> Check {
    let Ok(doc) = hub.doc_get(PolicyDoc::RULES).await else {
        return Check::warn("flow", "cannot read flow rules", "check the rules document");
    };
    if let Some(flow) = doc.as_ref().and_then(|d| d.value.get("flow")) {
        let Some(rows) = readable_rows(flow) else {
            return Check::warn(
                "flow",
                "unreadable flow list or row. Changes use default needs",
                "check flow rows against doc.rules.v2",
            );
        };
        for (i, row) in rows.iter().enumerate() {
            if let Err(why) = condition(i, row) {
                return Check::warn(
                    "flow",
                    format!("{why}. Changes reaching it use default needs"),
                    "check the row's when conditions",
                );
            }
        }
    }
    Check::ok("flow", "flow conditions understood")
}

fn select<'a>(
    doc: &'a Value,
    change: &Change,
    limits: &Limits,
) -> Result<Option<&'a Value>, String> {
    let Some(rows) = readable_rows(&doc["flow"]) else {
        return Ok(None);
    };
    for (i, row) in rows.iter().enumerate() {
        match matches_flow(&condition(i, row)?, change, limits) {
            Some(true) => return Ok(Some(row)),
            Some(false) => {}
            None => return Ok(None),
        }
    }
    Ok(None)
}

impl Flow {
    pub fn read(doc: &Value, t: Target<'_>, change: &Change, limits: &Limits, now: Time) -> Self {
        let row = select(doc, change, limits).unwrap_or_default();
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
        for proof in JOIN.into_iter().chain(["tested"]) {
            let waiver = doc["waivers"]
                .as_object()
                .into_iter()
                .flat_map(|w| w.values())
                .filter(|w| {
                    proof != "tested"
                        && w["repo"] == t.repo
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

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;

    #[tokio::test(start_paused = true)]
    async fn health_warns_on_unknown_conditions_until_the_row_is_corrected() -> anyhow::Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let rules = hub.connect("rules");
        let lander = hub.connect("lander");
        let mut doc = json!({"flow":[{"id":"fast","when":{"future-condition":["urgent"]},
            "steps":{"join":{"needs":[]}}}]});
        let mut revision = rules.doc_create(PolicyDoc::RULES, doc.clone()).await?;
        let warning = health(&lander).await.line();
        assert!(
            warning.contains("flow row 1") && warning.contains("default needs"),
            "{warning}"
        );
        doc["flow"][0]["when"] = json!({"labels":["urgent"]});
        for flow in [
            json!({}),
            json!([{"id":"fast"}]),
            json!([{"id":"fast","steps":{"join":{"needs":"invalid"}}}]),
            json!([doc["flow"][0], doc["flow"][0]]),
        ] {
            revision = rules
                .doc_update(PolicyDoc::RULES, json!({"flow":flow}), revision)
                .await?;
            assert!(health(&lander).await.line().contains("unreadable flow"));
        }
        rules.doc_update(PolicyDoc::RULES, doc, revision).await?;
        assert!(
            health(&lander)
                .await
                .line()
                .contains("conditions understood")
        );
        Ok(())
    }
}
