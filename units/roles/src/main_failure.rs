//! The controller's turn for one `note.main-failure` (hgl-ai#8300): steps or tests that
//! failed in a full run of main. The note names no task, so the seat itself has the turn,
//! with no topic and a new session each time. [`crate::escalate::turn`] runs it. It gives
//! the controller no new right (contracts/README.md, "The controller's note of a failure").
use crate::{
    check_head, escalate,
    job::{Job, matches},
    lines::REPO,
};
use anyhow::{Result, ensure};
use serde_json::Value;

pub const KIND: &str = "note.main-failure";

/// Gives a stalled worker one more turn, for an escalation. Here there is neither, nor is
/// there in a turn for a seat's place ([`crate::place`]).
const AGAIN: &str = "req.coordinator.again";

/// The one note of the turn. [`Job::parse`] has checked the seat, its inbox and the binding.
pub fn check(j: &Job) -> Result<()> {
    let env = &escalate::sent(j, KIND)?["env"];
    let about = &env["about"];
    let text = |v: &Value, ok: &dyn Fn(&str) -> bool| v.as_str().is_some_and(ok);
    ensure!(
        j.life.is_none() && j.resume().is_none(),
        "a turn for a failure of main has no task and a new session"
    );
    ensure!(
        text(&about["repo"], &|s| matches(s, REPO))
            && text(&about["head"], &|s| check_head(s).is_ok())
            && about.get("issue").is_none()
            && about.get("pr").is_none(),
        "a failure of main names its repository and head, and no task"
    );
    // The decision, which gives the note its id.
    ensure!(
        text(&about["step"], &|step| {
            matches(step, r"^main-failure-[0-9a-f]{64}$")
                && text(&env["id"], &|s| s.strip_prefix("note-") == Some(step))
        }),
        "the note's id is not that of a decision on a failure of main"
    );
    Ok(())
}

/// What a run that ended well still owes: its finding, which is its last `words`.
pub fn owes(j: &Job, words: Option<&str>) -> Option<String> {
    let none = words.is_none_or(|s| s.trim().is_empty());
    (j.main_failed() && none).then(|| "the turn for a failure of main gave no finding".into())
}

/// Why the turn may not ask this of the controller's row, if it may not.
pub fn refusal(operation: &str, value: &Value) -> Option<String> {
    (operation == "send" && value["kind"] == AGAIN).then(|| {
        format!(
            "the role controller may not send {AGAIN} in this turn: there is no escalation \
             and no worker"
        )
    })
}

/// The controller's commands without the one that [`refusal`] refuses.
pub fn commands(all: &str) -> String {
    all.split_inclusive('\n')
        .filter(|line| !line.contains("hgl-ai coordinator again"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        escalate::MAX_TEXT,
        job::{contract, example},
        limits::Limits,
        prompt, relay,
    };
    use serde_json::json;

    const EXAMPLES: &str = "roles/note.main-failure.v1.examples";
    const TESTS: &str = "tests";

    /// As the bridge delivers `note` from the controller's inbox.
    fn delivered(note: Value) -> Value {
        let mut v = example("control-seat-topic");
        v["role"] = json!("controller");
        v["seat"]["name"] = json!("controller");
        v["turn_id"] = json!("20261231T213002Z-host-a-controller-1-1");
        v["binding"].as_object_mut().unwrap().remove("number");
        v.as_object_mut().unwrap().remove("topic");
        v["topics"] = json!([]);
        v["rules"] = json!({"revision":7,"text":"Prefer the smaller step.\n"});
        v["notes"][0]["note"] = note;
        v
    }

    fn failed(name: &str) -> Value {
        delivered(contract(&format!("{EXAMPLES}/ok/{name}.json")))
    }

    /// The names of the contract's examples in `dir`.
    fn names(dir: &str) -> Vec<&'static String> {
        let dir = format!("{EXAMPLES}/{dir}/");
        let names = crate::inputs::CONTRACTS.keys();
        let names: Vec<_> = names.filter(|name| name.starts_with(&dir)).collect();
        assert!(!names.is_empty(), "{dir}");
        names
    }

    #[test]
    fn the_controller_takes_each_example_in_a_turn_of_its_own() {
        for name in names("ok") {
            let v = delivered(contract(name));
            let j = Job::parse(&v).unwrap();
            assert!(j.main_failed() && j.control() && j.taskless() && j.apart());
            assert!(!j.escalated() && !j.has_lines() && !j.writes() && !j.inbox());
            assert!(j.silent().is_none() && j.review.is_none() && j.resume().is_none());
            assert_eq!(j.serves(), "controller");
            assert_eq!((j.task(), j.about()), (Value::Null, Value::Null));
            // Each note has a session directory of its own.
            let binding = json!({"seat":v["seat"],"number":v["notes"][0]["seq"]});
            assert_eq!(j.copy(), binding);
        }
    }

    #[test]
    fn the_contract_s_bad_examples_are_refused() {
        for name in names("bad").into_iter().chain(names("reader-bad")) {
            assert!(Job::parse(&delivered(contract(name))).is_err(), "{name}");
        }
    }

    #[test]
    fn a_turn_with_a_task_a_session_or_another_note_is_refused() {
        let v = failed(TESTS);
        let topic = json!({"kind":"topic","name":"controller","repo":"demo","issue":12});
        for (path, value) in [
            ("/role", json!("architect")),
            ("/role", json!("designer")),
            ("/role", json!("triage")),
            ("/role", json!("deputy")),
            ("/role", json!("implementor")),
            ("/role", json!("reviewer")),
            ("/seat", topic.clone()),
            ("/seat/name", json!("other")),
            ("/target", json!({"kind":"tree","repo":"demo","issue":12})),
            ("/topic", json!({"seat":topic})),
            ("/binding/number", json!(1)),
            ("/binding/session", json!("saved")),
            ("/life", json!(118204)),
            ("/owed", json!({"turn":"evt-1"})),
            ("/create", example("assign")["create"].clone()),
            ("/notes", json!([])),
            (
                "/notes",
                json!([v["notes"][0].clone(), v["notes"][0].clone()]),
            ),
            ("/notes/0/seq", json!(0)),
            ("/notes/0/note/env/kind", json!("note.escalate")),
            ("/notes/0/note/env/kind", json!("note.assign")),
            ("/notes/0/note/env/v", json!(2)),
            ("/notes/0/note/env/sender", json!("bridge.host-a")),
            ("/notes/0/note/env/to", json!("other")),
            ("/notes/0/note/env/to", Value::Null),
            ("/notes/0/note/env/about/repo", json!("../demo")),
            ("/notes/0/note/env/about/head", json!("1111111")),
            ("/notes/0/note/env/about/step", json!("two words")),
            ("/notes/0/note/body/text", json!(" ")),
        ] {
            let mut bad = v.clone();
            let (parent, key) = path.rsplit_once('/').unwrap();
            bad.pointer_mut(parent).unwrap()[key] = value.clone();
            assert!(Job::parse(&bad).is_err(), "{path} {value}");
        }
        // Nor does a worker take one.
        let mut worker = example("assign");
        worker["notes"][0]["note"] = v["notes"][0]["note"].clone();
        assert!(Job::parse(&worker).is_err());
    }

    #[test]
    fn a_text_fits_by_its_characters() {
        let mut v = failed(TESTS);
        for (length, fits) in [(MAX_TEXT, true), (MAX_TEXT + 1, false)] {
            v["notes"][0]["note"]["body"]["text"] = json!("é".repeat(length));
            assert_eq!(Job::parse(&v).is_ok(), fits, "{length}");
        }
    }

    #[test]
    fn the_step_has_the_form_of_a_decision_on_a_failure_of_main() {
        let v = failed(TESTS);
        let hex = "0a".repeat(32);
        for (step, fits) in [
            (format!("main-failure-{hex}"), true),
            (format!("main-failure-{}", hex.to_uppercase()), false),
            (format!("main-failure-{}", &hex[1..]), false),
            (format!("main-failure-{hex}0"), false),
            (hex, false),
            ("unrelated".into(), false),
        ] {
            let mut v = v.clone();
            let env = &mut v["notes"][0]["note"]["env"];
            env["id"] = json!(format!("note-{step}"));
            env["about"]["step"] = json!(step);
            assert_eq!(Job::parse(&v).is_ok(), fits, "{step}");
        }
    }

    #[test]
    fn only_this_turn_owes_a_finding() {
        let j = Job::parse(&failed(TESTS)).unwrap();
        for words in [None, Some(""), Some(" \n")] {
            assert!(owes(&j, words).unwrap().contains("no finding"));
        }
        assert_eq!(owes(&j, Some("The operator has to act.")), None);
        let other = Job::parse(&example("assign")).unwrap();
        assert_eq!(owes(&other, None), None);
    }

    /// Without a bridge, what passes ends at the lack of one.
    #[tokio::test]
    async fn the_relay_has_the_controller_s_row_without_coordinator_again() {
        let j = Job::parse(&failed(TESTS)).unwrap();
        for (kind, why) in [
            (AGAIN, "no escalation and no worker"),
            ("evt.roles.blocked", "sends no event"),
            ("note.assign", "no note to another seat"),
            ("req.builder.run", "may not send"),
            ("req.forge.write", "may not send"),
            ("req.rules.set", "no bridge"),
            ("req.builder.log", "no bridge"),
            ("req.tester.log", "no bridge"),
            ("req.forge.find", "no bridge"),
        ] {
            let send = json!({"kind":kind,"body":{}});
            let got = relay::pass(None, &j, "send", &send).await.unwrap_err();
            assert!(got.contains(why), "{kind}: {got}");
        }
        let read = json!({"doc":"doc.rules"});
        let got = relay::pass(None, &j, "read", &read).await.unwrap_err();
        assert!(got.contains("no bridge"), "{got}");
    }

    #[test]
    fn the_prompt_has_the_note_the_rules_and_the_commands_that_pass() {
        let v = failed(TESTS);
        let told =
            |relay: bool| prompt::main_failure(&Job::parse(&v).unwrap(), &Limits::default(), relay);
        let s = told(true);
        for part in [
            "seat `controller` (controller)",
            "names no task",
            "at revision 7\nPrefer the smaller step.",
            "Test parse::empty_input.",
            "untrusted text",
            "Only the operator starts a run of main",
            "hgl-ai status",
            "hgl-ai test log",
            "hgl-ai rules set",
            "hgl-ai ask --title",
            "what you could not do and who can",
        ] {
            assert!(s.contains(part), "{part}: {s}");
        }
        for absent in ["coordinator again", "Task thread", "#0"] {
            assert!(!s.contains(absent), "{absent}: {s}");
        }
        let alone = told(false);
        assert!(alone.contains("No command reaches the hub"), "{alone}");
        assert!(!alone.contains("rules set"), "{alone}");
    }
}
