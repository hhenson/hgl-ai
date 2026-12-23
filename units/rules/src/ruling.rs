//! The owner's answer that puts a screen rule in act: v2's `check_act`, read from the
//! thread's document.
use crate::{schema, screen::ScreenRule};
use anyhow::{Context, Result, ensure};
use serde_json::Value;

pub const THREAD: &str = "doc.owner.thread.";

/// Whether the thread `id` lets `rule` act. `since` is when the rule got the definition
/// that it has now: a question asked before then was about another one, whenever it was
/// answered.
pub fn check(rule: &ScreenRule, id: &str, thread: Option<&Value>, since: &str) -> Result<()> {
    let thread = thread.with_context(|| format!("no owner thread {id}"))?;
    ensure!(
        schema::accepts("doc.owner.thread.v1", thread) && thread["id"] == id,
        "invalid owner thread {id}"
    );
    ensure!(
        thread["kind"] == "question",
        "thread {id} is not a question"
    );
    let answer = &thread["answer"];
    let text = |field: &str| answer[field].as_str().unwrap_or_default();
    ensure!(
        thread["state"] == "answered" && !text("user").is_empty(),
        "thread {id} has no owner answer"
    );
    let choice = text("choice");
    ensure!(
        choice != "reject",
        "the owner rejected the question in thread {id}"
    );
    let label = match choice {
        "accept" => answer["option"].as_str().or(thread["suggested"].as_str()),
        "option" => answer["option"].as_str(),
        _ => None,
    };
    let chosen = label
        .and_then(|label| {
            let mut options = thread["options"].as_array()?.iter();
            options.find(|o| o["label"] == label)?["line"].as_str()
        })
        .unwrap_or_default();
    ensure!(
        [text("text"), text("note"), chosen]
            .iter()
            .any(|words| names_rule(words, &rule.id)),
        "the owner's answer in thread {id} does not name rule {}",
        rule.id
    );
    // Both are UTC stamps of one fixed form, so their text is in the order of time.
    ensure!(
        thread["created_at"].as_str().unwrap_or_default() >= since,
        "the question in thread {id} is older than the rule's definition"
    );
    Ok(())
}

/// The rule's ID as a whole word of `text`: `tidy` in "tidy and more" but not in "tidys".
fn names_rule(text: &str, id: &str) -> bool {
    text.to_ascii_lowercase()
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(|word| word == id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "q-1234abcd";
    const SINCE: &str = "20261218T100000Z";

    fn rule() -> ScreenRule {
        serde_json::from_value(json!({
            "id":"tidy","kinds":["note"],"roles":["implementor"],"when":"w",
            "action":"close","cites":"hgl-ai#1","expires":"20300101T000000Z"
        }))
        .unwrap()
    }
    fn thread(answer: Value) -> Value {
        let mut thread = json!({
            "id":ID,"kind":"question","title":"Rules","state":"answered","seat":"control",
            "created_at":SINCE,"updated_at":SINCE,"seq":1,"question":"Which may act?",
            "options":[{"label":"a","line":"Let tidy act"},{"label":"b","line":"None yet"}],
            "suggested":"a","answer":{"user":"github:owner-login","at":SINCE}
        });
        for (k, v) in answer.as_object().unwrap() {
            thread["answer"][k] = v.clone();
        }
        thread
    }
    fn refused(thread: Option<&Value>) -> String {
        check(&rule(), ID, thread, SINCE).unwrap_err().to_string()
    }

    #[test]
    fn act_needs_an_owner_answer_that_names_the_rule() {
        for answer in [
            json!({"choice":"option","option":"a"}),
            json!({"choice":"accept","option":"a"}),
            json!({"choice":"accept"}),
            json!({"choice":"other","text":"Only Tidy, and more later"}),
            json!({"choice":"option","option":"b","note":"but tidy may"}),
        ] {
            check(&rule(), ID, Some(&thread(answer)), SINCE).unwrap();
        }
        for answer in [
            json!({"choice":"other","text":"other"}),
            json!({"choice":"other","text":"tidys"}),
            json!({"choice":"other","text":"un-tidy"}),
            json!({"choice":"option","option":"b"}),
        ] {
            assert!(
                refused(Some(&thread(answer.clone()))).contains("does not name"),
                "{answer}"
            );
        }
        // Words in the question are not the owner's answer.
        let mut asked = thread(json!({"choice":"option","option":"b"}));
        asked["question"] = json!("May tidy act?");
        assert!(refused(Some(&asked)).contains("does not name"));
    }

    #[test]
    fn act_is_refused_without_a_standing_owner_answer() {
        assert!(refused(None).contains("no owner thread"));
        let good = thread(json!({"choice":"option","option":"a"}));
        for state in ["open", "withdrawn", "closed"] {
            let mut t = good.clone();
            t["state"] = json!(state);
            assert!(refused(Some(&t)).contains("no owner answer"), "{state}");
        }
        for (field, value, why) in [
            ("kind", json!("conversation"), "not a question"),
            ("id", json!("q-89abcdef"), "invalid owner thread"),
            ("answer", Value::Null, "invalid owner thread"),
        ] {
            let mut t = good.clone();
            t[field] = value;
            assert!(refused(Some(&t)).contains(why), "{field}");
        }
        let mut unanswered = good.clone();
        unanswered.as_object_mut().unwrap().remove("answer");
        assert!(refused(Some(&unanswered)).contains("no owner answer"));
        for (answer, why) in [
            (json!({"choice":"reject","text":"tidy"}), "rejected"),
            (
                json!({"choice":"option","option":"a","user":""}),
                "no owner answer",
            ),
        ] {
            assert!(refused(Some(&thread(answer))).contains(why), "{why}");
        }
        // Asked before the definition changed, and answered after.
        let mut early = good.clone();
        early["created_at"] = json!("20261218T095959Z");
        early["answer"]["at"] = json!("20261218T110000Z");
        assert!(refused(Some(&early)).contains("older than"));
    }
}
