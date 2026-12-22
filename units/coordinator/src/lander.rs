//! The other answers to a land ask: where it stands, an operator's drop and
//! the watcher's report of a gate that was not run. `refusal.rs` reads a
//! refusal. Read typed fields only: a line of text never decides a step.
use crate::events::commit;
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    About, Message,
    hub::{is_head, is_id, is_repo},
};
use serde_json::Value;

/// One statement about the ask for a pull request at a head. The lander can
/// omit the task, so a reader finds it by repository and pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Answer {
    pub repo: String,
    pub pr: u64,
    pub issue: Option<u64>,
    /// Absent only where the lander has not read the head.
    pub head: Option<String>,
    pub seq: u64,
    pub what: What,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum What {
    /// Where the ask stands. It never ends the ask.
    Status { review_missing: bool },
    /// The operator took the ask out of the queue.
    Dropped,
    /// The watcher reports a gate that waits as not run (workflow 4).
    NotRun,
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
    let (target, what) = match (m.env.kind.as_str(), m.env.v) {
        ("evt.lander.status", 1) => {
            ensure!(
                m.env.sender == "lander"
                    && crate::schema::accepts("evt.lander.status.v1", b)
                    && (b["main"].is_null() || b["main"].as_str().is_some_and(commit)),
                "invalid lander status"
            );
            let t = target(b)?;
            ensure!(named(&t, &about), "status names another change");
            let review_missing = b["lines"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|l| l["name"] == "receipt" && l["status"] != "holds");
            (t, What::Status { review_missing })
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
            (target(item)?, What::Dropped)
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
            (t, What::NotRun)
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
        what,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::Place;
    use serde_json::json;

    fn example(path: &str) -> Value {
        let path = format!("{}/../../contracts/{path}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }
    fn answer(v: &Value) -> Result<Option<Answer>> {
        read(&Message::decode(&serde_json::to_vec(v).unwrap(), Place::new("EVT", 9)).unwrap())
    }
    #[test]
    fn a_status_reports_the_review_from_its_typed_line() {
        for (name, review_missing) in [
            ("ready", false),
            ("missing-gate", false),
            ("review-missing-families-wrote", true),
        ] {
            let mut v = example(&format!(
                "lander/evt.lander.status.v1.examples/ok/{name}.json"
            ));
            // Text that claims otherwise changes nothing.
            v["body"]["summary"] = json!("missing: receipt; all hold");
            let a = answer(&v).unwrap().unwrap();
            assert_eq!(a.what, What::Status { review_missing }, "{name}");
            assert_eq!((a.repo.as_str(), a.pr, a.seq), ("hgl-ai", 2410, 9));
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
        assert_eq!((a.pr, a.what), (34, What::Dropped));
        drop["body"]["outcome"] = json!("refused");
        drop["body"]["refusal"] = json!("entry changed");
        assert_eq!(answer(&drop).unwrap(), None);

        let mut stall = example("watcher/evt.watcher.stall.v1.examples/ok/not-run-wait-gate.json");
        let a = answer(&stall).unwrap().unwrap();
        assert_eq!((a.pr, a.what), (2420, What::NotRun));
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
