//! A control seat's turn for the owner's words (hgl-ai#3867): the `note.answer` to its
//! question (or word that the operator closed it without one, hgl-ai#4731), or a
//! `note.said`. It runs in the seat's topic of the task that the note names, or from its
//! inbox where the note names none. It has no checkout, and [`crate::escalate::turn`] runs
//! it.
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

/// Why `note send` is refused when the operator closed the question with no answer.
pub const NO_NOTE_CLOSED: &str = "a turn for a closed question sends no note. End with one \
     or two sentences on what you did";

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
        // The bridge finds the topic by the task, but where the note is for the topic itself.
        let own = env.get("to_parts") == Some(&j.seat);
        let is = |key: &str, of: Value| about.get(key).map_or(own, |v| *v == of);
        is("repo", j.repo().into()) && is("issue", j.issue().into())
    };
    let body = &item.note["body"];
    let closed_ok = !answers(j)
        || (body.get("closed").is_none_or(Value::is_boolean)
            && !(closed(j) && body.get("by").is_some()));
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
            && body["text"].as_str().is_some_and(|s| !s.trim().is_empty())
            && closed_ok,
        "bad or foreign words of the owner"
    );
    let named = match thread(j) {
        Some(id) if answers(j) => ask::names_question(id),
        Some(id) => ask::names_thread(id),
        None => !answers(j),
    };
    ensure!(
        named,
        "the owner's words name no thread that can be replied in"
    );
    ensure!(
        j.resume()
            .is_none_or(|s| !j.inbox() && s == j.session_name()),
        "foreign control seat session"
    );
    Ok(())
}

/// Whether the note answers a question of this seat (or says that the operator closed it).
pub fn answers(j: &Job) -> bool {
    j.items()
        .first()
        .is_some_and(|i| i.note["env"]["kind"] == "note.answer")
}

/// Whether the note says that the operator closed the question with no answer (hgl-ai#4731).
pub fn closed(j: &Job) -> bool {
    answers(j)
        && j.items()
            .first()
            .is_some_and(|i| i.note["body"]["closed"] == true)
}

/// The thread of the owner's words. A message can be in none. The question that an answer
/// ends is `about.ask` alone, as for the owner unit and the bridge.
pub fn thread(j: &Job) -> Option<&str> {
    let note = &j.items().first()?.note;
    let asked = note["env"]["about"].get("ask");
    let said = note["body"].get("thread").filter(|_| !answers(j));
    said.or(asked)?.as_str()
}

/// What `messages` still owe the owner: a reply to a message in its thread, or the outcome
/// of an answer in its question's. A question closed without an answer owes nothing.
pub fn owes(j: &Job, messages: &[Value]) -> Option<String> {
    if closed(j) {
        return None;
    }
    let id = thread(j).filter(|_| j.owners_words())?;
    let outcome = answers(j);
    if ask::replied(messages, id, outcome) {
        return None;
    }
    Some(if outcome {
        format!("the owner's answer to {id} got no outcome")
    } else {
        format!("the owner's message in {id} got no reply")
    })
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
                assert!(!j.escalated() && !j.writes() && j.apart());
                assert!(j.review.is_none());
                assert_eq!(j.seat, v["topic"]["seat"]);
            }
            let j = Job::parse(&from_inbox(role)).unwrap();
            assert!(j.owners_words() && j.control() && j.inbox() && !j.writes());
            assert_eq!(j.serves(), role);
            assert_eq!(j.task(), Value::Null);
            let seat = json!({"kind":"control","name":role});
            // Each note has a session directory of its own.
            assert_eq!(j.copy(), json!({"seat":seat,"number":j.items()[0].seq}));
        }
    }

    #[test]
    fn words_of_another_or_for_another_seat_are_refused() {
        let inbox = from_inbox("designer");
        let topic = in_topic("answer", "designer");
        let both = [
            ("/role", json!("triage")),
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
            (&topic, "/notes/0/note/env/about/ask", json!("c-39470001")),
            // Addressed by the seat's name, with no task or half of one.
            (
                &topic,
                "/notes/0/note/env/about",
                json!({"ask":"q-0123abcd"}),
            ),
            (
                &topic,
                "/notes/0/note/env/about",
                json!({"repo":"demo","ask":"q-0123abcd"}),
            ),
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
    fn only_a_note_for_the_topic_itself_may_leave_its_task_out() {
        for kind in ["answer", "said"] {
            let v = in_topic(kind, "designer");
            for (parts, bare) in [(&v["topic"]["seat"], true), (&v["seat"], false)] {
                let mut by_parts = v.clone();
                let env = by_parts["notes"][0]["note"]["env"].as_object_mut().unwrap();
                env.remove("to");
                env.insert("to_parts".into(), parts.clone());
                assert!(Job::parse(&by_parts).is_ok(), "{kind} {parts}");
                by_parts["notes"][0]["note"]["env"]["about"] = json!({"ask":"q-0123abcd"});
                assert_eq!(Job::parse(&by_parts).is_ok(), bare, "{kind} {parts}");
            }
        }
    }

    #[test]
    fn an_answer_is_to_the_question_that_its_envelope_names() {
        let mut v = in_topic("answer", "designer");
        v["notes"][0]["note"]["body"]["thread"] = json!("c-39470001");
        assert_eq!(thread(&Job::parse(&v).unwrap()), Some("q-0123abcd"));
        let env = &mut v["notes"][0]["note"]["env"];
        env["about"].as_object_mut().unwrap().remove("ask");
        assert!(Job::parse(&v).is_err());
    }

    #[test]
    fn a_message_needs_a_reply_in_its_thread_and_an_answer_an_outcome() {
        let reply = |id: &str, kind: &str| json!({"kind":"evt.roles.question","about":{"ask":id},"body":{"type":kind}});
        let outcome = |id: &str, is: bool| {
            let mut message = reply(id, "message");
            message["body"]["outcome"] = json!(is);
            message
        };
        let v = from_inbox("architect");
        let j = Job::parse(&v).unwrap();
        let id = v["notes"][0]["note"]["body"]["thread"].as_str().unwrap();
        for other in [reply("q-0123abcd", "message"), reply("q-0123abcd", "ask")] {
            assert!(owes(&j, &[other]).unwrap().contains(id));
        }
        assert!(owes(&j, &[]).unwrap().contains("got no reply"));
        assert_eq!(owes(&j, &[reply(id, "message")]), None);

        let j = Job::parse(&in_topic("answer", "architect")).unwrap();
        let id = "q-0123abcd";
        for short in [
            vec![],
            vec![reply(id, "message")],
            vec![outcome(id, false)],
            vec![reply(id, "withdraw")],
            vec![outcome("q-89ab4567", true)],
        ] {
            let why = owes(&j, &short).unwrap();
            assert!(why.contains(id) && why.contains("no outcome"), "{why}");
        }
        assert_eq!(owes(&j, &[reply(id, "message"), outcome(id, true)]), None);
        // Words in no thread have none to reply in.
        let j = Job::parse(&in_topic("said", "architect")).unwrap();
        assert_eq!(owes(&j, &[]), None);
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

    /// As the bridge delivers `closed-without-an-answer.json` in the topic of demo#12.
    fn closed_in_topic(role: &str) -> Value {
        let mut v = in_topic("answer", role);
        let mut note = contract("roles/note.answer.v1.examples/ok/closed-without-an-answer.json");
        note["env"]["to"] = json!(role);
        v["notes"][0]["note"] = note;
        v
    }

    #[test]
    fn a_closed_question_owes_nothing_and_names_the_operators_reason() {
        for role in ["architect", "designer", "controller"] {
            let v = closed_in_topic(role);
            let j = Job::parse(&v).unwrap();
            assert!(j.owners_words() && answers(&j) && closed(&j), "{role}");
            assert_eq!(thread(&j), Some("q-feedf00d"));
            assert_eq!(owes(&j, &[]), None);
        }
        // Closed without a task (from the inbox) works the same way.
        let mut inbox = closed_in_topic("designer");
        inbox["notes"][0]["note"]["env"]["about"] = json!({"ask":"q-feedf00d"});
        for key in ["topic", "thread"] {
            inbox.as_object_mut().unwrap().remove(key);
        }
        inbox["binding"].as_object_mut().unwrap().remove("number");
        let j = Job::parse(&inbox).unwrap();
        assert!(j.inbox() && closed(&j) && owes(&j, &[]).is_none());
        let s = prompt::said(&j, &Limits::default(), false);
        assert!(
            s.contains("names no task") && !s.contains("ask the owner back"),
            "{s}"
        );

        // `closed: false` is still the owner's answer and owes an outcome.
        let mut open = in_topic("answer", "controller");
        open["notes"][0]["note"]["body"]["closed"] = json!(false);
        let j = Job::parse(&open).unwrap();
        assert!(!closed(&j));
        assert!(owes(&j, &[]).unwrap().contains("no outcome"));

        // `closed: true` with `by` (`closed-by-the-owner.json`), or a non-boolean `closed`, is
        // refused.
        let mut with_by = closed_in_topic("architect");
        let mut bad_note = contract("roles/note.answer.v1.examples/bad/closed-by-the-owner.json");
        bad_note["env"]["to"] = json!("architect");
        with_by["notes"][0]["note"] = bad_note;
        assert!(Job::parse(&with_by).is_err());
        for (key, value) in [("closed", json!("true")), ("closed", Value::Null)] {
            let mut bad = closed_in_topic("architect");
            bad["notes"][0]["note"]["body"][key] = value.clone();
            assert!(Job::parse(&bad).is_err(), "{key} {value}");
        }

        let mut v = closed_in_topic("controller");
        v["rules"] = json!({"revision":7,"text":"Prefer the smaller step."});
        let s = prompt::said(&Job::parse(&v).unwrap(), &Limits::default(), true);
        for part in [
            "seat `controller-demo#12` (controller)",
            "q-feedf00d",
            "operator's reason",
            "no decision of the owner",
            "owe no outcome",
            "asked again as q-feedf00e",
            "Fix drain",
            "Prefer the smaller step.",
            "hgl-ai ask --title",
        ] {
            assert!(s.contains(part), "{part}: {s}");
        }
        for absent in [
            "owner's words",
            "It answers your question",
            "ask reply q-feedf00d --outcome",
            "Without that outcome",
            "Without a reply",
        ] {
            assert!(!s.contains(absent), "{absent}: {s}");
        }
    }
}
