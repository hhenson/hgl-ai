//! The owner's answer that puts a screen rule in act: v2's `check_act`, read from the
//! thread's document.
use crate::{schema, screen::ScreenRule};
use anyhow::{Context, Result, bail, ensure};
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
    let option = match choice {
        "accept" => answer["option"].as_str().or(thread["suggested"].as_str()),
        "option" => answer["option"].as_str(),
        _ => None,
    };
    let chosen = option
        .and_then(|label| {
            let mut options = thread["options"].as_array()?.iter();
            options.find(|o| o["label"] == label)?["line"].as_str()
        })
        .unwrap_or_default();
    let said = [text("text"), text("note")].map(Words::of);
    let mut chosen = Words::of(chosen);
    if chosen.cut
        && let Some(label) = option
        && let Some(more) = from_message(thread, &format!("Answer: {choice} {label}: "), &chosen)
    {
        chosen = more;
    }
    let words = [&said[0], &said[1], &chosen];
    if !words.iter().any(|w| names_rule(w.whole(), &rule.id)) {
        ensure!(
            words.iter().all(|w| !w.cut),
            "the owner's answer in thread {id} is shortened in its record, and what is left \
             does not name rule {}: ask again, with the rule named early",
            rule.id
        );
        bail!(
            "the owner's answer in thread {id} does not name rule {}",
            rule.id
        );
    }
    // Both are UTC stamps of one fixed form, so their text is in the order of time.
    ensure!(
        thread["created_at"].as_str().unwrap_or_default() >= since,
        "the question in thread {id} is older than the rule's definition"
    );
    Ok(())
}

/// How the marker starts that unit owner puts at the end of a text that a record shortens.
const SHORTENED: &str = "\n[... shortened";

/// A text of the record, without the marker: that is nobody's words.
struct Words<'a> {
    text: &'a str,
    /// The record has only the start of it.
    cut: bool,
}

impl<'a> Words<'a> {
    fn of(text: &'a str) -> Self {
        match text.rsplit_once(SHORTENED) {
            Some((text, marker)) if marker.ends_with(']') => Self { text, cut: true },
            _ => Self { text, cut: false },
        }
    }

    /// Without the last word of a cut text, which can be the start of a longer one.
    fn whole(&self) -> &'a str {
        if self.cut {
            self.text.trim_end_matches(in_word)
        } else {
            self.text
        }
    }
}

/// The chosen option's line, of which the record has `kept`, from the message that recorded
/// the answer: `head`, the line, ` (note: NOTE)` and ` [WHO, WHEN]`. A message has more room
/// than an option, and can be cut too. `None`: the record no longer has it.
fn from_message<'a>(thread: &'a Value, head: &str, kept: &Words) -> Option<Words<'a>> {
    let answer = &thread["answer"];
    let line = thread["messages"]
        .as_array()?
        .iter()
        .filter(|m| {
            m["sender"] == "owner" && m["user"] == answer["user"] && m["at"] == answer["at"]
        })
        .filter_map(|m| m["body"].as_str()?.strip_prefix(head))
        .find(|line| line.starts_with(kept.text))?;
    let mut words = Words::of(line);
    if !words.cut {
        // The signature is not the answer.
        words.text = words.text.rsplit_once(" [")?.0;
    }
    Some(words)
}

fn in_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// The rule's ID as a whole word of `text`: `tidy` in "tidy and more" but not in "tidys".
fn names_rule(text: &str, id: &str) -> bool {
    text.to_ascii_lowercase()
        .split(|c: char| !in_word(c))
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

    /// The marker as unit owner writes it.
    const MARKER: &str = "\n[... shortened in the record; `hgl-ai thread show` reads it whole]";

    /// Option `a` was chosen. The record has `kept` of its line, and the owner's message
    /// has `said`.
    fn cut_option(kept: &str, said: &str) -> Value {
        let mut t = thread(json!({"choice":"option","option":"a"}));
        t["options"][0]["line"] = json!(format!("{kept}{MARKER}"));
        t["messages"] = json!([
            {"sender":"control","at":SINCE,"body":"Answer: option a: Let tidy act [x, y]"},
            {"sender":"owner","user":"github:owner-login","at":SINCE,"body":said}
        ]);
        t["cut"] = json!(true);
        t
    }
    /// Why the thread does not let the rule `id` act.
    fn why(id: &str, thread: &Value) -> String {
        let mut rule = rule();
        rule.id = id.into();
        check(&rule, ID, Some(thread), SINCE)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn a_shortened_option_is_read_whole_from_the_answers_message() {
        // The cut is before the ID, inside it and after it.
        for kept in ["Let ", "Let ti", "Let tidy act"] {
            let t = cut_option(
                kept,
                "Answer: option a: Let tidy act [thread, 18 Dec 10:00]",
            );
            check(&rule(), ID, Some(&t), SINCE).unwrap();
            // Neither the marker nor the signature is the owner's answer.
            for id in ["thread", "ti", "record", "dec"] {
                assert!(why(id, &t).contains("does not name"), "{kept} {id}");
                assert!(!why(id, &t).contains("shortened"), "{kept} {id}");
            }
        }
        // The message is another one, gone, or cut too.
        let cut = format!("Answer: option a: Let everything and tidy{MARKER}");
        for said in [
            "Answer: option b: Let tidy act [x, y]",
            "tidy",
            cut.as_str(),
        ] {
            let t = cut_option("Let ", said);
            for id in ["tidy", "thread"] {
                assert!(why(id, &t).contains("is shortened"), "{said} {id}");
            }
        }
        // What is left of the line can name the rule by itself.
        let t = cut_option("Let tidy act and", "gone");
        check(&rule(), ID, Some(&t), SINCE).unwrap();
    }

    #[test]
    fn a_shortened_answer_counts_for_its_whole_words_only() {
        for (field, answer) in [
            ("text", json!({"choice":"other"})),
            ("note", json!({"choice":"option","option":"b"})),
        ] {
            let answer = |kept: &str| {
                let mut a = answer.clone();
                a[field] = json!(format!("{kept}{MARKER}"));
                thread(a)
            };
            let named = answer("tidy may act");
            check(&rule(), ID, Some(&named), SINCE).unwrap();
            assert!(why("thread", &named).contains("is shortened"), "{field}");
            let partial = answer("not yet tidy");
            assert!(why("tidy", &partial).contains("is shortened"), "{field}");
        }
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
