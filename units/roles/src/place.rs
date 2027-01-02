//! The controller's turn for one `note.place` (hgl-ai#8585): another standing seat moved to
//! another account, waits for room, or has room again. The note names no task, so the seat
//! itself has the turn, as for a failure of main ([`crate::main_failure`]).
//! [`crate::escalate::turn`] runs it. Most such notes need no act, so it owes no finding.
use crate::{
    escalate,
    job::{Job, id, matches},
};
use anyhow::{Result, ensure};

pub const KIND: &str = "note.place";

/// The longest `text` of the note, in characters.
const MAX_TEXT: usize = 1024;

/// The one note of the turn. [`Job::parse`] has checked the seat, its inbox and the binding.
pub fn check(j: &Job) -> Result<()> {
    let note = escalate::given(j, KIND)?;
    let (env, body) = (&note["env"], &note["body"]);
    ensure!(
        j.life.is_none() && j.resume().is_none(),
        "a turn for a seat's place has no task and a new session"
    );
    ensure!(
        env.get("about").is_none(),
        "a note of a seat's place has no `about`"
    );
    let text = body["text"].as_str().unwrap_or_default();
    let seat = body["seat"].as_str().unwrap_or_default();
    ensure!(
        text.chars().count() <= MAX_TEXT && matches(seat, r"^[a-z0-9][a-z0-9_-]{0,31}$"),
        "a note of a seat's place names the seat, with a text of at most {MAX_TEXT} characters"
    );
    let event = body["event"].as_str().filter(|event| id(event));
    ensure!(
        event.is_some_and(|event| env["id"].as_str() == Some(&format!("note-{event}"))),
        "the note's id is not that of its event"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        job::{contract, example},
        limits::Limits,
        prompt, relay,
    };
    use serde_json::{Value, json};

    const EXAMPLES: &str = "roles/note.place.v1.examples";

    /// As the bridge delivers `note` from the controller's inbox.
    fn delivered(note: Value) -> Value {
        let mut v = example("control-seat-topic");
        v["role"] = json!("controller");
        v["seat"]["name"] = json!("controller");
        v["turn_id"] = json!("20261231T213002Z-host-a-controller-1-1");
        v["binding"].as_object_mut().unwrap().remove("number");
        v.as_object_mut().unwrap().remove("topic");
        v["topics"] = json!([]);
        v["notes"][0]["note"] = note;
        v
    }

    fn examples(dir: &str) -> Vec<Value> {
        let dir = format!("{EXAMPLES}/{dir}/");
        let names = crate::inputs::CONTRACTS.keys();
        let found: Vec<_> = names
            .filter(|name| name.starts_with(&dir))
            .map(|name| delivered(contract(name)))
            .collect();
        assert!(!found.is_empty(), "{dir}");
        found
    }

    #[test]
    fn the_controller_takes_each_example_in_a_turn_of_its_own() {
        for v in examples("ok") {
            let j = Job::parse(&v).unwrap();
            assert!(j.placed() && j.reported() && j.control() && j.taskless() && j.apart());
            assert!(!j.main_failed() && !j.escalated() && !j.has_lines() && !j.writes());
            assert!(j.review.is_none() && j.resume().is_none());
            assert_eq!((j.task(), j.about()), (Value::Null, Value::Null));
            let note = &v["notes"][0];
            let binding = json!({"seat":v["seat"],"number":note["seq"]});
            assert_eq!(j.copy(), binding);
            for relay in [true, false] {
                let s = prompt::place(&j, &Limits::default(), relay);
                assert!(s.contains(note["note"]["body"]["text"].as_str().unwrap()));
                assert!(s.contains("end with one line"), "{s}");
                assert!(!s.contains("coordinator again"), "{s}");
                assert_eq!(s.contains("hgl-ai rules set"), relay, "{s}");
            }
        }
    }

    #[test]
    fn bad_examples_and_what_has_no_place_in_the_turn_are_refused() {
        for v in examples("bad") {
            assert!(Job::parse(&v).is_err(), "{v}");
        }
        let v = examples("ok").remove(0);
        for (path, value) in [
            ("/role", json!("architect")),
            ("/role", json!("triage")),
            ("/binding/number", json!(1)),
            ("/binding/session", json!("saved")),
            ("/life", json!(118204)),
            ("/owed", json!({"turn":"evt-1"})),
            (
                "/notes",
                json!([v["notes"][0].clone(), v["notes"][0].clone()]),
            ),
            ("/notes/0/note/env/id", json!("note-other")),
            ("/notes/0/note/env/v", json!(2)),
            ("/notes/0/note/env/sender", json!("bridge.host-a")),
            ("/notes/0/note/env/to", json!("other")),
            ("/notes/0/note/env/about", json!({"repo":"demo"})),
            ("/notes/0/note/env/about", json!({"repo":"demo","issue":12})),
            ("/notes/0/note/env/about", json!({"pr":12})),
            ("/notes/0/note/env/about", json!({})),
            ("/notes/0/note/env/about", Value::Null),
            ("/notes/0/note/body/seat", json!("Two words")),
            ("/notes/0/note/body/event", json!("two words")),
            ("/notes/0/note/body/text", json!("é".repeat(MAX_TEXT + 1))),
        ] {
            let mut bad = v.clone();
            let (parent, key) = path.rsplit_once('/').unwrap();
            bad.pointer_mut(parent).unwrap()[key] = value.clone();
            assert!(Job::parse(&bad).is_err(), "{path} {value}");
        }
        let mut longest = v;
        longest["notes"][0]["note"]["body"]["text"] = json!("é".repeat(MAX_TEXT));
        assert!(Job::parse(&longest).is_ok());
    }

    /// Without a bridge, what passes ends at the lack of one.
    #[tokio::test]
    async fn the_relay_has_the_controller_s_row_without_coordinator_again() {
        let j = Job::parse(&examples("ok").remove(0)).unwrap();
        for (kind, why) in [
            ("req.coordinator.again", "no escalation and no worker"),
            ("req.coordinator.move", "may not send"),
            ("req.rules.set", "no bridge"),
        ] {
            let send = json!({"kind":kind,"body":{}});
            let got = relay::pass(None, &j, "send", &send).await.unwrap_err();
            assert!(got.contains(why), "{kind}: {got}");
        }
    }
}
