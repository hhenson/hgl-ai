//! The first applicable flow row supplies the whole join list. Keep the
//! original list separate from the proofs still due at this exact head.
use crate::{
    Rules, Task, Tuning,
    review_facts::Change,
    review_judge::matches_flow,
    review_policy::{When, check_globs, check_id},
};
use hgl_ai_kit::{Time, clock::parse_stamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const TODAY: [&str; 6] = [
    "pull-request",
    "reviewed",
    "signed",
    "no-finding",
    "merges",
    "no-hold",
];

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Rule {
    id: String,
    rev: u64,
    needs: Vec<String>,
}

fn decode(row: &Value) -> Option<(When, Rule)> {
    let id = row["id"].as_str()?;
    check_id("flow", id).ok()?;
    let rev = match row.get("set") {
        Some(set) => set["rev"].as_u64()?,
        None => 0,
    };
    let when = match row.get("when") {
        None => When::default(),
        Some(v) => {
            if v.as_object()?.values().any(|list| !list.is_array()) {
                return None;
            }
            When::deserialize(v).ok()?
        }
    };
    for (key, globs) in when.keys() {
        check_globs(id, key, globs).ok()?;
    }
    let steps = row["steps"].as_object()?;
    let needs = match steps.get("join") {
        Some(step) => Vec::<String>::deserialize(&step["needs"]).ok()?,
        None => TODAY.map(String::from).to_vec(),
    };
    Some((
        when,
        Rule {
            id: id.into(),
            rev,
            needs,
        },
    ))
}

pub(super) fn unreadable(flow: &Value) -> bool {
    !flow.is_null()
        && flow
            .as_array()
            .is_none_or(|rows| rows.iter().any(|r| decode(r).is_none()))
}

fn select(flow: &Value, change: &Change, tuning: &Tuning) -> Option<Rule> {
    for row in flow.as_array()? {
        let (when, rule) = decode(row)?;
        if matches_flow(&when, change, tuning)? {
            return Some(rule);
        }
    }
    None
}

impl Rules {
    pub(super) fn uses_labels(&self) -> bool {
        self.review
            .as_ref()
            .is_some_and(|policy| policy.rule.iter().any(|r| r.when.labels.is_some()))
            || self
                .flow
                .as_array()
                .is_some_and(|rows| rows.iter().any(|r| r["when"].get("labels").is_some()))
    }
}

pub(super) struct Join {
    pub pull: bool,
    pub hold: bool,
    pub rule: Option<Rule>,
    pub review: bool,
    pub sign: bool,
    pub findings: bool,
    pub merges: bool,
    pub until: Option<Time>,
}

impl Join {
    pub fn read(
        rules: &Rules,
        task: &Task,
        head: &str,
        change: &Change,
        tuning: &Tuning,
        now: Time,
    ) -> Option<Self> {
        let rule = select(&rules.flow, change, tuning);
        let mut join = Self {
            pull: false,
            hold: false,
            rule,
            review: false,
            sign: false,
            findings: false,
            merges: false,
            until: None,
        };
        let needs = join.rule.as_ref().map_or_else(
            || TODAY.to_vec(),
            |r| r.needs.iter().map(String::as_str).collect(),
        );
        for need in needs {
            if !TODAY.contains(&need) && !matches!(need, "tested" | "tested-alone") {
                return None;
            }
            let expiry = rules
                .waivers
                .as_object()
                .into_iter()
                .flat_map(|map| map.values())
                .filter(|w| {
                    w["repo"] == task.repo
                        && w["issue"] == task.issue
                        && w["head"] == head
                        && w["proof"] == need
                })
                .filter_map(|w| parse_stamp(w["until"].as_str()?))
                .filter(|end| *end > now)
                .max();
            if let Some(end) = expiry {
                join.until = Some(join.until.map_or(end, |old| old.min(end)));
                continue;
            }
            match need {
                "reviewed" => join.review = true,
                "signed" => join.sign = true,
                "no-finding" => join.findings = true,
                "merges" => join.merges = true,
                "pull-request" => join.pull = true,
                "no-hold" => join.hold = true,
                // Neither a Ready nor an earlier train proves a test pass.
                _ => return None,
            }
        }
        Some(join)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review_facts::Fact::Known;
    use serde_json::json;

    fn decide(doc: Value, labels: Option<Vec<String>>, now: Time) -> Option<Join> {
        let task = Task {
            repo: "demo".into(),
            issue: 12,
        };
        let change = Change {
            repo: Known(task.repo.clone()),
            labels,
            authors: Known(vec!["gpt".into()]),
            contributors: Known(vec![]),
            signers: Known(vec![]),
            class: Known("complex".into()),
            risk: Known("low".into()),
            last_finding: Known(None),
        };
        let rules = serde_json::from_value(doc).unwrap();
        Join::read(
            &rules,
            &task,
            &"a".repeat(40),
            &change,
            &Tuning::default(),
            now,
        )
    }

    #[test]
    fn first_match_includes_omitted_steps_and_unknown_labels_do_not_fall_through() {
        let doc = json!({"flow":[
            {"id":"urgent","when":{"repo":["d?mo"],"labels":["priority:*"]},"steps":{"ready":{"needs":[]}}},
            {"id":"rest","steps":{"join":{"needs":[]}}}
        ]});
        let pick = |labels| decide(doc.clone(), labels, Time::UNIX_EPOCH).unwrap();
        let first = pick(Some(vec!["priority:high".into()]));
        assert_eq!(
            serde_json::to_value(first.rule).unwrap(),
            json!({"id":"urgent","rev":0,"needs":TODAY})
        );
        let other = pick(Some(vec!["not-priority:high".into()]));
        assert!(!other.review && !other.sign && !other.findings);
        assert_eq!(other.rule.unwrap().id, "rest");
        let unknown = pick(None);
        assert!(unknown.rule.is_none() && unknown.review && unknown.sign);
    }

    #[test]
    fn unreadable_selector_falls_back_and_an_unknown_proof_never_passes() {
        let mut doc =
            json!({"flow":[{"id":"x","when":{"future":["*"]},"steps":{"join":{"needs":[]}}}]});
        assert!(unreadable(&doc["flow"]));
        let default = decide(doc.clone(), None, Time::UNIX_EPOCH).unwrap();
        assert!(default.review && default.rule.is_none());
        doc["flow"][0]["when"] = json!({});
        doc["flow"][0]["steps"]["join"]["needs"] = json!(["future"]);
        assert!(decide(doc, None, Time::UNIX_EPOCH).is_none());
    }

    #[test]
    fn waiver_is_for_one_proof_one_task_and_one_head_until_the_exclusive_end() {
        let end = parse_stamp("20261230T120000Z").unwrap();
        let before = end - chrono::Duration::seconds(1);
        let doc = json!({"waivers":{"one":{"repo":"demo","issue":12,"head":"a".repeat(40),
            "proof":"reviewed","until":"20261230T120000Z","set":{"rev":4,"by":"operator","reason":"urgent","at":"20261229T120000Z"}}}});
        let waived = decide(doc.clone(), None, before).unwrap();
        assert!(!waived.review && waived.sign && waived.findings && waived.rule.is_none());
        assert!(decide(doc.clone(), None, end).unwrap().review);
        for (field, wrong) in [
            ("repo", json!("other")),
            ("issue", json!(40)),
            ("head", json!("b".repeat(40))),
            ("until", json!("invalid")),
        ] {
            let mut other = doc.clone();
            other["waivers"]["one"][field] = wrong;
            assert!(decide(other, None, before).unwrap().review, "{field}");
        }
    }
}
