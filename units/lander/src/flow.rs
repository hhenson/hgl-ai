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
    /// Unindexed member claim. Proof indexes are assigned after combining bounds.
    pub mark: Option<Value>,
    pub support: Option<(Time, Value)>,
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

pub(crate) async fn health(hub: &dyn Hub, limits: &Limits) -> Check {
    let Ok(doc) = hub.doc_get(PolicyDoc::RULES).await else {
        return Check::warn("flow", "cannot read flow rules", "check the rules document");
    };
    if let Some(doc) = doc
        && let Some(flow) = doc.value.get("flow")
    {
        let policy = PolicyDoc::from_current(hub, &doc, limits).await;
        if policy.rows().is_err() {
            let why = if crate::schema::flow_rules(flow) {
                "Cannot read retained rules. Landing is blocked"
            } else {
                "Malformed flow invalidates the rules document. Landing is blocked"
            };
            return Check::warn(
                "flow",
                why,
                "check the retained revision and its flow and review rows against doc.rules.v2",
            );
        }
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

/// Same destination test as the receiver, before evaluating member conditions.
pub(crate) fn applies(doc: &Value, repo: &str) -> bool {
    doc["flow"].as_array().into_iter().flatten().any(|r| {
        r["steps"].get("land").is_some()
            && r.pointer("/when/repo").is_none_or(|patterns| {
                patterns.as_array().into_iter().flatten().any(|p| {
                    p.as_str()
                        .is_some_and(|pattern| hgl_ai_kit::glob(pattern, repo))
                })
            })
    })
}

impl Flow {
    #[cfg(test)]
    pub fn read(doc: &Value, t: Target<'_>, change: &Change, limits: &Limits, now: Time) -> Self {
        Self::for_push(doc, t, change, limits, now, false)
    }
    pub fn for_push(
        doc: &Value,
        t: Target<'_>,
        change: &Change,
        limits: &Limits,
        now: Time,
        enabled: bool,
    ) -> Self {
        let v5 = enabled && applies(doc, t.repo);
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
        let mut mark = v5.then(|| {
            let needs: Vec<_> = land.iter().map(|name| json!({"name":name})).collect();
            json!({"needs":needs,"omitted":[]})
        });
        if let (Some(m), Some(r)) = (&mut mark, row) {
            m["row"] = json!({"id":r["id"],"rev":r["set"]["rev"].as_u64().unwrap_or(0)});
        }
        let mut support = None;
        for proof in JOIN.into_iter().chain(["tested"]) {
            let waiver = doc["waivers"]
                .as_object()
                .into_iter()
                .flat_map(|w| w.iter())
                .filter(|(_, w)| {
                    (v5 || proof != "tested")
                        && w["repo"] == t.repo
                        && w["issue"] == t.issue
                        && w["head"] == t.head
                        && w["proof"] == proof
                })
                .find_map(|(id, w)| {
                    let end = parse_stamp(w["until"].as_str()?)?;
                    (now < end).then_some((end, id, w))
                });
            if waiver.is_some() {
                join.retain(|p| p != proof);
            }
            let omitted = !land.iter().any(|p| p == proof);
            if let Some(m) = &mut mark {
                if omitted {
                    let mut entry = json!({"name":proof});
                    if let Some(set) = row.and_then(|r| r.get("set")) {
                        entry["set"] = set.clone();
                    }
                    m["omitted"].as_array_mut().unwrap().push(entry);
                }
                if let Some((end, id, w)) = waiver {
                    let claim = json!({"id":id,"value":w});
                    if proof == "tested" {
                        support = Some((end, claim.clone()));
                    }
                    if !omitted {
                        for n in m["needs"].as_array_mut().unwrap() {
                            if n["name"] == proof {
                                n["waiver"] = claim.clone();
                            }
                        }
                    }
                }
            }
            let (kind, set) = if omitted {
                ("omitted", &row.expect("only a row omits a proof")["set"])
            } else if let Some((end, _, w)) = waiver {
                until = Some(until.map_or(end, |old: Time| old.min(end)));
                land.retain(|p| p != proof);
                ("waived", &w["set"])
            } else {
                continue;
            };
            let mut exception = json!({"kind":kind,"proof":proof});
            if !set.is_null() {
                exception["by"] = set["by"].clone();
                exception["reason"] = set["reason"].clone();
            }
            if v5
                && kind == "waived"
                && let Some((_, _, w)) = waiver
            {
                exception["until"] = w["until"].clone();
            }
            exceptions.push(exception);
        }
        let report = v5 || row.is_some() || !exceptions.is_empty();
        judged["exceptions"] = json!(exceptions);
        Self {
            join,
            land,
            mark,
            support,
            judged: report.then_some(judged),
            until,
            minutes: doc["lander"]["review_wait"][t.repo].as_u64().unwrap_or(20),
        }
    }
    pub fn land(&self, n: usize) -> bool {
        (n == 5 && self.mark.is_none()) || self.land.iter().any(|p| p == LINES[n - 1])
    }
    pub fn live(&self, now: Time) -> bool {
        self.until.is_none_or(|end| now < end)
    }
    pub fn gate<'a>(members: impl IntoIterator<Item = &'a Self>) -> bool {
        let mut waived = false;
        let mut supported = true;
        for f in members {
            if f.land(5) {
                return true;
            }
            supported &= f.support.is_some();
            waived |= f.test_waived();
        }
        waived && !supported
    }
    pub fn test_waived(&self) -> bool {
        self.mark.as_ref().is_some_and(|m| {
            m["needs"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|n| n["name"] == "tested" && n.get("waiver").is_some())
        })
    }
    /// Status reflects the whole proposed train. A waiver that cannot
    /// cover this train does not excuse any of its required test proofs.
    pub fn describe_testing(&mut self, tested: bool, waived: bool) {
        let Some((_, claim)) = &self.support else {
            return;
        };
        let Some(entries) = self
            .judged
            .as_mut()
            .and_then(|j| j["exceptions"].as_array_mut())
        else {
            return;
        };
        if tested {
            entries.retain(|e| e["proof"] != "tested" || e["kind"] != "waived");
        } else if waived
            && entries
                .iter()
                .any(|e| e["proof"] == "tested" && e["kind"] == "omitted")
        {
            let w = &claim["value"];
            entries.push(json!({"proof":"tested","kind":"waived","by":w["set"]["by"],"reason":w["set"]["reason"],"until":w["until"]}));
        }
    }

    pub fn exception(&self, item: usize) -> Option<String> {
        self.mark.as_ref()?;
        let mut lines = Vec::new();
        for e in self.judged.as_ref()?["exceptions"]
            .as_array()?
            .iter()
            .filter(|e| e["proof"] == LINES[item - 1])
        {
            let mut line = format!("{} {}", e["proof"].as_str()?, e["kind"].as_str()?);
            if let Some(by) = e["by"].as_str() {
                line += &format!(" by {by}");
            }
            if let Some(until) = e["until"].as_str() {
                line += &format!(" until {until}");
            }
            if let Some(reason) = e["reason"].as_str() {
                line += &format!(" ({reason})");
            }
            lines.push(line);
        }
        (!lines.is_empty()).then(|| lines.join(". "))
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
    async fn health_distinguishes_rejected_rules_from_default_needs_and_recovers()
    -> anyhow::Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let rules = hub.connect("rules");
        let lander = hub.connect("lander");
        let limits = Limits::default();
        let review: toml::Table = toml::from_str(crate::review_policy::DEC19)?;
        let mut doc = json!({"review":review, "flow":[{"id":"fast","when":{"future-condition":["urgent"]},
            "steps":{"join":{"needs":[]}}}]});
        let mut revision = rules.doc_create(PolicyDoc::RULES, doc.clone()).await?;
        let warning = health(&lander, &limits).await.line();
        assert!(
            warning.contains("flow row 1") && warning.contains("default needs"),
            "{warning}"
        );
        doc["flow"][0]["when"] = json!({"labels":["urgent"]});
        for flow in [
            json!({}),
            json!([{"id":"fast"}]),
            json!([{"id":"fast","steps":{"join":{"needs":"invalid"}}}]),
        ] {
            revision = rules
                .doc_update(
                    PolicyDoc::RULES,
                    json!({"review":review,"flow":flow}),
                    revision,
                )
                .await?;
            let policy = PolicyDoc::read(&lander, &limits).await.unwrap();
            assert_eq!(policy.rows().err(), Some("invalid rules document"));
            let warning = health(&lander, &limits).await.line();
            assert!(
                warning.contains("Landing is blocked") && !warning.contains("default needs"),
                "{warning}"
            );
        }
        let row = &doc["flow"][0];
        revision = rules
            .doc_update(
                PolicyDoc::RULES,
                json!({"review":review, "flow":[row,row]}),
                revision,
            )
            .await?;
        assert!(
            PolicyDoc::read(&lander, &limits)
                .await
                .unwrap()
                .rows()
                .is_ok()
        );
        assert!(
            health(&lander, &limits)
                .await
                .line()
                .contains("default needs")
        );
        rules.doc_update(PolicyDoc::RULES, doc, revision).await?;
        assert!(
            health(&lander, &limits)
                .await
                .line()
                .contains("conditions understood")
        );
        Ok(())
    }
}
