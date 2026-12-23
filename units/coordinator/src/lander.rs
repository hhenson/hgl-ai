//! The other answers to a land ask: where it stands, an operator's drop and
//! the watcher's report of a gate that was not run. `refusal.rs` reads a
//! refusal. Read typed fields only: a line of text never decides a step.
use crate::events::commit;
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    About, Message,
    hub::{is_head, is_id, is_repo},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One statement about the ask for a pull request at a head. The lander can
/// omit the task, so a reader finds it by repository and pull request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Answer {
    pub repo: String,
    pub pr: u64,
    pub issue: Option<u64>,
    /// Absent only where the lander has not read the head.
    pub head: Option<String>,
    pub seq: u64,
    /// The request whose ask this is about. The watcher names none.
    pub request: Option<String>,
    pub what: What,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum What {
    /// Where the ask stands. It never ends the ask.
    Status(Review, Signoff),
    /// The operator took the ask out of the queue: the entry's issue, or its
    /// PR where that is its own task. `None` if the record does not say.
    Dropped(Option<u64>),
    /// The watcher reports a gate that waits as not run (workflow 4): the
    /// builds and test runs that the attempt lacked.
    NotRun { ids: Vec<String> },
}

/// What the lander says of the review.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Review {
    Holds,
    Missing,
    /// The lander did not come to judge the review.
    Unjudged,
    /// A receipt is of one of these families, which wrote the change.
    Wrote(Vec<String>),
    /// Who wrote the change is not known: a turn is missing at this head.
    Breaks(String),
}

/// What the lander says of the signoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Signoff {
    Holds,
    Missing,
    /// It judges in order, and did not come to this.
    Unjudged,
}

fn unmet(b: &Value, name: &str) -> bool {
    let line = |l: &Value| l["name"] == name && l["status"] != "holds";
    b["lines"].as_array().into_iter().flatten().any(line)
}

impl Signoff {
    fn read(b: &Value) -> Self {
        if !unmet(b, "sign-off") {
            Self::Holds
        } else if unmet(b, "receipt") || unmet(b, "pull request") {
            Self::Unjudged
        } else {
            Self::Missing
        }
    }
}

impl Review {
    fn read(b: &Value) -> Self {
        let unmet = |name: &str| unmet(b, name);
        if !unmet("receipt") {
            return Self::Holds;
        }
        let why = &b["review"];
        if let Some(head) = text(&why["breaks_at"]) {
            return Self::Breaks(head);
        }
        match why["wrote"].as_array() {
            Some(wrote) => Self::Wrote(wrote.iter().filter_map(text).collect()),
            // It judges in order, and states the rest as missing too.
            None if unmet("pull request") => Self::Unjudged,
            None => Self::Missing,
        }
    }
}

fn text(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

fn target(v: &Value) -> Result<(String, u64, Option<String>)> {
    let head = text(&v["head"]);
    ensure!(head.as_deref().is_none_or(is_head), "invalid head");
    Ok((
        text(&v["repo"])
            .filter(|r| is_repo(r))
            .context("missing repository")?,
        v["pr"]
            .as_u64()
            .filter(|n| *n > 0)
            .context("missing pull request")?,
        head,
    ))
}

/// `None`: a valid message that says nothing about a land ask.
pub(crate) fn read(m: &Message) -> Result<Option<Answer>> {
    let b = &m.body;
    let about = m.env.about.clone().unwrap_or_default();
    let named = |(repo, pr, head): &(String, u64, Option<String>), a: &About| {
        a.repo.as_ref() == Some(repo) && a.pr == Some(*pr) && a.head == *head
    };
    let (target, request, what) = match (m.env.kind.as_str(), m.env.v) {
        ("evt.lander.status", 1) => {
            ensure!(
                m.env.sender == "lander"
                    && crate::schema::accepts("evt.lander.status.v1", b)
                    && (b["main"].is_null() || b["main"].as_str().is_some_and(commit)),
                "invalid lander status"
            );
            let t = target(b)?;
            ensure!(named(&t, &about), "status names another change");
            (
                t,
                text(&b["request"]),
                What::Status(Review::read(b), Signoff::read(b)),
            )
        }
        ("evt.lander.override", 1) => {
            ensure!(
                m.env.sender == "lander" && crate::schema::accepts("override-record.v1", b),
                "invalid override record"
            );
            if b["way"] != "drop" || b["outcome"] != "done" {
                return Ok(None);
            }
            let item = &b["item"];
            ensure!(
                item["id"].as_str().is_some_and(is_id) && item["head"].is_string(),
                "missing dropped ask"
            );
            let t = target(item)?;
            // The lander leaves the task out where the PR is its own.
            let entry = b["before"].as_object();
            let task = entry.map(|e| e.get("issue").and_then(Value::as_u64).unwrap_or(t.1));
            (t, text(&item["id"]), What::Dropped(task))
        }
        ("evt.watcher.stall", 1) => {
            ensure!(
                m.env.sender == "watcher" && crate::schema::accepts("evt.watcher.stall.v1", b),
                "invalid stall"
            );
            if b["kind"] != "not_run_wait" || b["target"] != "gate" {
                return Ok(None);
            }
            let t = target(b)?;
            ensure!(named(&t, &about), "stall names another change");
            let ids = b["ids"].as_array().into_iter().flatten();
            let what = What::NotRun {
                ids: ids.filter_map(text).collect(),
            };
            (t, None, what)
        }
        _ => anyhow::bail!("unsupported event"),
    };
    let (repo, pr, head) = target;
    Ok(Some(Answer {
        repo,
        pr,
        issue: about.issue.filter(|n| *n > 0),
        head,
        seq: m.place.seq,
        request,
        what,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::Place;
    use serde_json::json;

    fn example(path: &str) -> Value {
        let path = format!("../../contracts/{path}");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }
    fn answer(v: &Value) -> Result<Option<Answer>> {
        read(&Message::decode(&serde_json::to_vec(v).unwrap(), Place::new("EVT", 9)).unwrap())
    }
    #[test]
    fn a_status_reports_the_review_from_its_typed_line() {
        let breaks = "0f0e0d0c0b0a09080706050403020100ffeeddcc";
        for (name, review) in [
            ("ready", Review::Holds),
            ("missing-gate", Review::Holds),
            (
                "review-missing-families-wrote",
                Review::Wrote(vec!["claude".into(), "gpt".into()]),
            ),
            ("review-missing-chain-breaks", Review::Breaks(breaks.into())),
        ] {
            let mut v = example(&format!(
                "lander/evt.lander.status.v1.examples/ok/{name}.json"
            ));
            // Text that claims otherwise changes nothing.
            v["body"]["summary"] = json!("missing: receipt; all hold");
            let a = answer(&v).unwrap().unwrap();
            let What::Status(said, _) = a.what else {
                panic!("{name}");
            };
            assert_eq!(said, review, "{name}");
            assert_eq!(a.request.as_deref(), v["body"]["request"].as_str());
            assert_eq!((a.repo.as_str(), a.pr, a.seq), ("hgl-ai", 2410, 9));
        }
    }

    #[test]
    fn a_receipt_that_was_not_judged_is_not_missing() {
        let mut v = example("lander/evt.lander.status.v1.examples/ok/ready.json");
        let said = |v: &Value| answer(v).unwrap().unwrap().what;
        let holds = What::Status(Review::Holds, Signoff::Holds);
        assert_eq!(said(&v), holds);
        assert_eq!(v["body"]["lines"][2]["name"], "sign-off");
        // It judges in order: what comes after an unmet line says nothing.
        for (line, review, signoff) in [
            (2, Review::Holds, Signoff::Missing),
            (1, Review::Missing, Signoff::Unjudged),
            (0, Review::Unjudged, Signoff::Unjudged),
        ] {
            v["body"]["lines"][line]["status"] = json!("missing");
            assert_eq!(said(&v), What::Status(review, signoff));
        }
    }

    #[test]
    fn a_drop_and_a_gate_stall_name_the_change_and_others_say_nothing() {
        let mut drop = example("common/override-record.v1.examples/ok/rewrite-done.json");
        drop["env"]["kind"] = json!("evt.lander.override");
        drop["env"]["sender"] = json!("lander");
        assert_eq!(answer(&drop).unwrap(), None);
        drop["body"]["way"] = json!("drop");
        assert!(answer(&drop).is_err());
        drop["body"]["item"] =
            json!({"repo":"demo","pr":34,"head":"a".repeat(40),"at":1,"id":"ask-1"});
        let a = answer(&drop).unwrap().unwrap();
        assert_eq!((a.pr, a.what), (34, What::Dropped(Some(34))));
        assert_eq!(a.request.as_deref(), Some("ask-1"));
        drop["body"]["before"]["issue"] = json!(12);
        let a = answer(&drop).unwrap().unwrap();
        assert_eq!(a.what, What::Dropped(Some(12)));
        drop["body"].as_object_mut().unwrap().remove("before");
        let a = answer(&drop).unwrap().unwrap();
        assert_eq!(a.what, What::Dropped(None));
        drop["body"]["outcome"] = json!("refused");
        drop["body"]["refusal"] = json!("entry changed");
        assert_eq!(answer(&drop).unwrap(), None);

        let mut stall = example("watcher/evt.watcher.stall.v1.examples/ok/not-run-wait-gate.json");
        let a = answer(&stall).unwrap().unwrap();
        let ids = ["20261218-172959-0c1d2e", "20261218-172240-4b5c6d"];
        let ids = ids.map(str::to_owned).to_vec();
        assert_eq!((a.pr, a.what), (2420, What::NotRun { ids }));
        stall["env"]["about"]["pr"] = json!(2421);
        assert!(answer(&stall).is_err());
        let build = example("watcher/evt.watcher.stall.v1.examples/ok/not-run-wait.json");
        assert_eq!(answer(&build).unwrap(), None);
    }

    #[test]
    fn another_sender_cannot_answer_for_the_lander() {
        for path in [
            "lander/evt.lander.status.v1.examples/ok/ready.json",
            "watcher/evt.watcher.stall.v1.examples/ok/not-run-wait-gate.json",
        ] {
            let mut v = example(path);
            v["env"]["sender"] = json!("forge");
            assert!(answer(&v).is_err(), "{path}");
        }
    }
}
