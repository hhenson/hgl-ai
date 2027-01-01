//! The other answers to a land ask: where it stands, and an operator's drop or
//! set-aside.
//! `refusal.rs` reads a refusal. Read typed fields only: a line of text never
//! decides a step.
use crate::{
    events::commit,
    evt::{At, Origin},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    About, Message,
    hub::{is_head, is_id, is_repo},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The kinds of the lander's answers that keep an ask in its queue.
pub(crate) const ANSWERS: [&str; 2] = ["evt.lander.status", "evt.lander.refused"];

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
    /// The EVT that `seq` is of, once dispatch has read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    /// The request whose ask this is about.
    pub request: Option<String>,
    pub what: What,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_tier: Option<u8>,
}

impl Answer {
    pub fn at(&self) -> At {
        At {
            seq: self.seq,
            origin: self.origin,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum What {
    /// Where the ask stands. It never ends the ask.
    Status(Review, Signoff),
    /// The operator took the ask out of the queue: the entry's issue, or its
    /// PR where that is its own task. `None` if the record does not say.
    Dropped(Option<u64>),
    /// The operator set aside an attempt that had missed before. Its ask left
    /// the queue with it, unless a refusal ends that ask. The task is as in
    /// `Dropped`.
    SetAside(Option<u64>),
}

/// What the lander says of the review.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Review {
    Holds,
    Missing,
    /// The receipt line explicitly failed, even without writer details.
    Failed,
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
            None if b["lines"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|line| line["name"] == "receipt" && line["status"] == "fails") =>
            {
                Self::Failed
            }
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

/// What a set-aside attempt means for its ask (#4324). `None` if no ask is
/// gone unlanded by it: the lander states a landing itself.
fn set_aside(b: &Value, task: Option<u64>) -> Result<Option<What>> {
    // The attempt of an override has no entry. An entry's revision rises when
    // its attempt begins, so 1 is the override's own.
    let ask = &b["before"];
    if ask["under_way"] == true && ask["revision"] == 1 {
        return Ok(None);
    }
    let after = &b["after"];
    Ok(match (after["outcome"].as_str(), after["state"].as_str()) {
        (Some("landed"), _) | (None, Some("Finished")) => None,
        // The operator's word on an attempt that was not over.
        (Some("missed"), _) => Some(What::Dropped(task)),
        (None, Some("Missed")) => Some(What::SetAside(task)),
        _ => anyhow::bail!("unreadable set-aside"),
    })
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
            let aside = b["way"] == "set-aside";
            if !(aside || b["way"] == "drop") || b["outcome"] != "done" {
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
            let what = if aside {
                set_aside(b, task)?
            } else {
                Some(What::Dropped(task))
            };
            let Some(what) = what else {
                return Ok(None);
            };
            (t, text(&item["id"]), what)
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
        origin: None,
        request,
        minimum_tier: matches!(what, What::Status(..))
            .then(|| b["minimum_tier"].as_u64())
            .flatten()
            .and_then(|tier| u8::try_from(tier).ok()),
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
        v["body"]["lines"][1]["status"] = json!("fails");
        assert_eq!(said(&v), What::Status(Review::Failed, Signoff::Holds));
        v["body"]["lines"][1]["status"] = json!("holds");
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
    fn a_drop_names_the_change_and_others_say_nothing() {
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
    }

    #[test]
    fn a_set_aside_says_what_became_of_its_ask() {
        let mut m = example("common/override-record.v1.examples/ok/rewrite-done.json");
        m["env"]["kind"] = json!("evt.lander.override");
        m["env"]["sender"] = json!("lander");
        m["body"]["way"] = json!("set-aside");
        m["body"]["item"] = json!({"repo":"demo","pr":34,"head":"a".repeat(40),"at":2,
            "id":"ask-1","attempt":"n-1","was":"r-1","receiver":"r-2"});
        m["body"]["before"] = json!({"issue":12,"revision":2,"under_way":true});
        for (state, outcome, what) in [
            ("Dispatched", json!("landed"), None),
            ("Landed", json!("landed"), None),
            ("Finished", Value::Null, None),
            ("Dispatched", json!("missed"), Some(What::Dropped(Some(12)))),
            ("Missed", Value::Null, Some(What::SetAside(Some(12)))),
        ] {
            m["body"]["after"] = json!({"attempt":"n-1","state":state,"outcome":outcome});
            let a = answer(&m).unwrap();
            assert_eq!(a.map(|a| a.what), what, "{state} {outcome}");
        }
        // The attempt of an override had no ask in the queue.
        m["body"]["before"]["revision"] = json!(1);
        assert_eq!(answer(&m).unwrap(), None);
        m["body"]["before"]["revision"] = json!(2);
        m["body"]["after"] = json!({"state":"Dispatched"});
        assert!(answer(&m).is_err());
        m["body"].as_object_mut().unwrap().remove("after");
        m["body"]["outcome"] = json!("refused");
        m["body"]["refusal"] = json!("the last attempt is not the one that was named");
        assert_eq!(answer(&m).unwrap(), None);
    }

    #[test]
    fn another_sender_cannot_answer_for_the_lander() {
        let mut v = example("lander/evt.lander.status.v1.examples/ok/ready.json");
        v["env"]["sender"] = json!("forge");
        assert!(answer(&v).is_err());
    }
}
