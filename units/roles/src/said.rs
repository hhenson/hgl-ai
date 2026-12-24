//! A control seat's turn for the owner's words (hgl-ai#3867): the `note.answer` to its
//! question, or a `note.said`. It runs in the seat's topic of the task that the note names,
//! or from its inbox where the note names none. It has no checkout, and
//! [`crate::escalate::turn`] runs it.
use crate::{
    ask,
    job::{Job, id},
};
use anyhow::{Result, ensure};
use serde_json::Value;

/// Why `note send` is refused: the owner reads the thread, and the coordinator waits for
/// nothing from this turn.
pub const NO_NOTE: &str = "a turn for the owner's words sends no note. Say it to the owner \
     with `hgl-ai ask reply ID --body-file -`";

/// The one note of the turn. [`Job::parse`] has checked the seat, its topic and the binding.
pub fn check(j: &Job) -> Result<()> {
    let [item] = j.items() else {
        anyhow::bail!("expected one note of the owner")
    };
    let env = &item.note["env"];
    let about = &env["about"];
    let addressed = match (env.get("to"), env.get("to_parts")) {
        (Some(to), None) => *to == j.seat["name"],
        (None, Some(parts)) => *parts == j.seat || *parts == j.reviewer(),
        _ => false,
    };
    let of_task = if j.inbox() {
        about.get("repo").is_none() || about.get("issue").is_none()
    } else {
        about.get("repo").is_none_or(|r| r == j.repo())
            && about.get("issue").is_none_or(|n| n == j.issue())
    };
    ensure!(
        j.create.is_none()
            && j.owed.is_none()
            && item.delivery > 0
            && item.seq > 0
            && env["id"].as_str().is_some_and(id)
            && env["v"] == 1
            && env["sender"] == "owner"
            && addressed
            && of_task
            && item.note["body"]["text"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty()),
        "bad or foreign words of the owner"
    );
    ensure!(
        thread(j).map_or(!answers(j), ask::names_thread),
        "the owner's words name no thread that can be replied in"
    );
    ensure!(
        j.resume().is_none_or(|s| s == j.session_name()),
        "foreign control seat session"
    );
    Ok(())
}

/// Whether the note answers a question of this seat.
pub fn answers(j: &Job) -> bool {
    j.items()
        .first()
        .is_some_and(|i| i.note["env"]["kind"] == "note.answer")
}

/// The thread of the owner's words. A message can be in none.
pub fn thread(j: &Job) -> Option<&str> {
    let note = &j.items().first()?.note;
    let said: Option<&Value> = note["body"].get("thread");
    said.or(note["env"]["about"].get("ask"))?.as_str()
}

/// The thread of a message that `messages` do not reply to. An answer needs no reply: it
/// ended the question.
pub fn unanswered<'a>(j: &'a Job, messages: &[Value]) -> Option<&'a str> {
    if !j.owners_words() || answers(j) {
        return None;
    }
    thread(j).filter(|id| !ask::replied(messages, id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        job::{contract, example},
        limits::Limits,
        prompt,
    };
    use serde_json::json;

    /// As the bridge delivers a contract's example of `kind` in the topic of demo#12.
    fn in_topic(kind: &str, role: &str) -> Value {
        let mut v = example("control-seat-topic");
        let name = if kind == "answer" { "answer" } else { "said" };
        let mut note = contract(&format!("roles/note.{kind}.v1.examples/ok/{name}.json"));
        note["env"]["to"] = json!(role);
        let topic = json!({"kind":"topic","name":role,"repo":"demo","issue":12});
        v["role"] = json!(role);
        v["seat"]["name"] = json!(role);
        v["topic"] = json!({"seat":topic});
        v["topics"] = json!([topic]);
        v["thread"] = json!({"revision":3,"text":{"issue":{"title":"Fix drain"}}});
        v["notes"][0]["note"] = note;
        v
    }

    /// A conversation that names no task. The bridge gives no topic and no number.
    fn from_inbox(role: &str) -> Value {
        let mut v = in_topic("said", role);
        let path = "roles/note.said.v1.examples/ok/in-a-thread-no-model.json";
        v["notes"][0]["note"] = contract(path);
        v["notes"][0]["note"]["env"]["to"] = json!(role);
        for key in ["topic", "thread"] {
            v.as_object_mut().unwrap().remove(key);
        }
        v["binding"].as_object_mut().unwrap().remove("number");
        v
    }

    #[test]
    fn each_control_seat_takes_the_owners_words_in_its_topic_or_its_inbox() {
        for role in ["architect", "designer", "controller"] {
            for kind in ["answer", "said"] {
                let v = in_topic(kind, role);
                let j = Job::parse(&v).unwrap();
                assert!(
                    j.owners_words() && j.control() && !j.inbox(),
                    "{role} {kind}"
                );
                assert!(!j.escalated() && !j.writes() && !j.checkout());
                assert!(j.review.is_none());
                assert_eq!(j.seat, v["topic"]["seat"]);
            }
            let j = Job::parse(&from_inbox(role)).unwrap();
            assert!(j.owners_words() && j.control() && j.inbox() && !j.writes());
            assert_eq!(j.serves(), role);
            assert_eq!(j.task(), Value::Null);
            let seat = json!({"kind":"control","name":role});
            assert_eq!(j.copy(), json!({"seat":seat,"number":1}));
        }
    }

    #[test]
    fn words_of_another_or_for_another_seat_are_refused() {
        let inbox = from_inbox("designer");
        let topic = in_topic("answer", "designer");
        let both = [
            ("/role", json!("triage")),
            ("/role", json!("deputy")),
            ("/seat/name", json!("other")),
            ("/target", json!({"kind":"tree","repo":"demo","issue":12})),
            ("/owed", json!({"turn":"evt-1"})),
            ("/notes/0/note/env/sender", json!("coordinator")),
            ("/notes/0/note/env/sender", json!("bridge.host-a")),
            ("/notes/0/note/env/v", json!(2)),
            ("/notes/0/note/env/to", json!("other")),
            (
                "/notes/0/note/env/to_parts",
                json!({"kind":"control","name":"designer"}),
            ),
            ("/notes/0/note/env/kind", json!("note.assign")),
            ("/notes/0/note/body/text", json!(" ")),
        ];
        let own = [
            (&topic, "/topic", Value::Null),
            (&topic, "/thread", Value::Null),
            (&topic, "/binding/number", json!(0)),
            (&topic, "/topic/session", json!("another-session")),
            (&topic, "/notes/0/note/env/about/repo", json!("other")),
            (&topic, "/notes/0/note/env/about/issue", json!(40)),
            (&topic, "/notes/0/note/env/about/ask", json!("evt-1")),
            (&topic, "/notes/0/note/env/about/ask", Value::Null),
            (&inbox, "/binding/number", json!(1)),
            (&inbox, "/binding/session", json!("saved")),
            (
                &inbox,
                "/notes/0/note/env/about",
                json!({"repo":"demo","issue":12}),
            ),
            (&inbox, "/notes/0/note/body/thread", json!("evt-1")),
        ];
        let both = both
            .iter()
            .flat_map(|(path, value)| [(&topic, *path, value), (&inbox, *path, value)]);
        let own = own.iter().map(|(v, path, value)| (*v, *path, value));
        for (v, path, value) in both.chain(own) {
            let mut bad = v.clone();
            let (parent, key) = path.rsplit_once('/').unwrap();
            bad.pointer_mut(parent).unwrap()[key] = value.clone();
            assert!(Job::parse(&bad).is_err(), "{path} {value}");
        }
        let mut two = topic.clone();
        let again = two["notes"][0].clone();
        two["notes"].as_array_mut().unwrap().push(again);
        assert!(Job::parse(&two).is_err());
    }

    #[test]
    fn only_a_message_in_a_thread_needs_a_reply_there() {
        let reply = |id: &str, kind: &str| json!({"kind":"evt.roles.question","about":{"ask":id},"body":{"type":kind}});
        let v = from_inbox("architect");
        let j = Job::parse(&v).unwrap();
        let id = v["notes"][0]["note"]["body"]["thread"].as_str().unwrap();
        assert_eq!(unanswered(&j, &[]), Some(id));
        assert_eq!(unanswered(&j, &[reply("q-0123abcd", "message")]), Some(id));
        assert_eq!(unanswered(&j, &[reply("q-0123abcd", "ask")]), Some(id));
        assert_eq!(unanswered(&j, &[reply(id, "message")]), None);
        for kind in ["answer", "said"] {
            let j = Job::parse(&in_topic(kind, "architect")).unwrap();
            assert_eq!(unanswered(&j, &[]), None, "{kind}");
        }
    }

    #[test]
    fn the_prompt_names_the_thread_and_what_to_say_in_it() {
        let told = |v: &Value, relay: bool| {
            prompt::said(&Job::parse(v).unwrap(), &Limits::default(), relay)
        };
        let mut v = in_topic("answer", "controller");
        v["rules"] = json!({"revision":7,"text":"Prefer the smaller step."});
        let s = told(&v, true);
        for part in [
            "seat `controller-demo#12` (controller)",
            "hgl-ai ask reply q-0123abcd --outcome",
            "Use the card's wording.",
            "Fix drain",
            "Prefer the smaller step.",
            "hgl-ai rules set",
            "hgl-ai ask --title",
        ] {
            assert!(s.contains(part), "{part}: {s}");
        }
        let s = told(&in_topic("said", "designer"), false);
        assert!(
            s.contains("It is in no thread") && !s.contains("text rules"),
            "{s}"
        );
        assert!(s.contains("No other command reaches the hub"), "{s}");
        let s = told(&from_inbox("designer"), false);
        for part in [
            "seat `designer` (designer)",
            "names no task",
            "hgl-ai ask reply c-39470001 --body-file -",
            "Did the last release break anything?",
        ] {
            assert!(s.contains(part), "{part}: {s}");
        }
        assert!(!s.contains("Task thread"), "{s}");
    }
}
