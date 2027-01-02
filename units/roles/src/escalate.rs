//! The controller's turn for one `note.escalate` (hgl-ai#3642): what the coordinator could
//! not decide. It takes no tree and has no round end. Its finding is the summary of the
//! turn's record, and what it settles goes out through the relay while it runs.
//! A control seat's turn for the owner's words ([`crate::said`]) runs the same way, and so
//! does the controller's for a failure of main ([`crate::main_failure`]) and for a seat's
//! place ([`crate::place`]).
use crate::{
    Env,
    bare::{Bare, stopped},
    base,
    job::{Job, id},
    limits::Limits,
    prompt,
    soft_limit::Control,
    turn::{fail, session},
};
use anyhow::{Result, ensure};
use serde_json::Value;
use std::io::Write;

/// Why `note send` is refused. State would show a `blocked` in place of the escalation's
/// reason.
pub const NO_NOTE: &str = "a controller's turn sends no note. End with what you did, or what \
     you could not do and who can: that is the summary of the turn";

/// The longest `text` of the coordinator's notes to the controller, in characters.
pub const MAX_TEXT: usize = 8192;

/// As [`given`], of a note that names a decision. What else it is about is for the caller to
/// check.
pub fn sent<'a>(j: &'a Job, kind: &str) -> Result<&'a Value> {
    let note = given(j, kind)?;
    ensure!(
        note["env"]["about"]["step"].as_str().is_some_and(id),
        "expected the coordinator's {kind} with its decision"
    );
    Ok(note)
}

/// The one note of a controller's turn, where it is the coordinator's `kind` to this seat.
pub fn given<'a>(j: &'a Job, kind: &str) -> Result<&'a Value> {
    let [item] = j.items() else {
        anyhow::bail!("expected one {kind}")
    };
    let env = &item.note["env"];
    let text = item.note["body"]["text"].as_str();
    ensure!(
        j.create.is_none()
            && j.owed.is_none()
            && item.delivery > 0
            && item.seq > 0
            && env["id"].as_str().is_some_and(id)
            && env["kind"] == kind
            && env["v"] == 1
            && env["sender"] == "coordinator"
            && env["to"] == j.seat["name"]
            && env.get("to_parts").is_none()
            && text.is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= MAX_TEXT),
        "expected the coordinator's {kind} to this seat, with a text"
    );
    Ok(&item.note)
}

/// The one note of the turn. [`Job::parse`] has checked the seat, its topic and the binding.
/// `coordinator again` names its decision.
pub fn check(j: &Job) -> Result<()> {
    let about = &sent(j, "note.escalate")?["env"]["about"];
    ensure!(
        about["repo"] == j.repo() && about["issue"] == j.issue(),
        "a controller's turn takes the coordinator's escalation of its topic's task alone"
    );
    ensure!(
        j.resume().is_none_or(|s| s == j.session_name()),
        "foreign controller session"
    );
    Ok(())
}

/// The turn of a control seat without a checkout.
pub async fn turn(
    env: &Env,
    j: &Job,
    out: &mut dyn Write,
    control: &mut Control<'_>,
) -> Result<Value> {
    let (bare, idle) = Bare::take(env, j).await?;
    let base = base::start(env, j, control).await;
    if let Some(result) = stopped(j, control, None) {
        return Ok(bare.finish(j, result, None));
    }
    let (limits, relay) = (Limits::read(env), control.bridge.is_some());
    let limit = crate::review::prompt_limit(env, &j.binding.runtime)?;
    let base_text = prompt::start(&base);
    let fitted = if j.owners_words() {
        prompt::said_fitted(j, &limits, relay, &base_text, bare.dir(), limit)?
    } else if j.main_failed() {
        prompt::main_failure_fitted(j, &limits, relay, &base_text, bare.dir(), limit)?
    } else if j.placed() {
        prompt::place_fitted(j, &limits, relay, &base_text, bare.dir(), limit)?
    } else {
        prompt::escalate_fitted(j, &limits, relay, &base_text, bare.dir(), limit)?
    };
    // A turn without a topic has no number of a binding, so there is nothing to prepare.
    if !j.taskless()
        && let Some(result) = bare.refused(j, control, session(j)).await
    {
        return Ok(bare.finish(j, result, None));
    }
    let (mut result, run) = bare.run(env, j, fitted.prompt, idle, out, control).await;
    base.state(env, j, &mut result, &run);
    if result["outcome"] == "clean" {
        let messages = result["messages"].as_array().map_or(&[][..], Vec::as_slice);
        let words = run.capture.as_ref().and_then(|c| c.summary.as_deref());
        let owed = crate::said::owes(j, messages);
        if let Some(why) = owed.or_else(|| crate::main_failure::owes(j, words)) {
            fail(j, &mut result, &why, None);
        }
    }
    Ok(bare.finish(j, result, Some(&run)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::{contract, example};
    use serde_json::json;

    const WITH_PR: &str = "review-route";
    const WITHOUT_PR: &str = "unavailable-fact-no-pr";

    /// As the bridge delivers the contract's example in the controller's topic of its task.
    fn escalated(name: &str) -> Value {
        let mut v = example("control-seat-topic");
        let path = format!("roles/note.escalate.v1.examples/ok/{name}.json");
        let note = contract(&path);
        let about = &note["env"]["about"];
        let topic = json!({"kind":"topic","name":"controller","repo":about["repo"],
            "issue":about["issue"]});
        v["role"] = json!("controller");
        v["seat"]["name"] = json!("controller");
        v["topic"] = json!({"seat":topic});
        v["topics"] = json!([topic]);
        v["rules"] = json!({"revision":7,"text":"Prefer the smaller step.\n"});
        v["thread"] = json!({"revision":3,"text":{"issue":{"title":"Fix drain"}}});
        v["notes"][0]["note"] = note;
        v
    }

    #[test]
    fn a_control_seat_is_told_of_the_installed_groups_alone() {
        use crate::groups::{Groups, NAMED};
        for lacks in NAMED {
            let j = Job::parse(&escalated(WITH_PR)).unwrap();
            let rows = NAMED.iter().filter(|group| **group != lacks);
            let rows: Vec<_> = rows.map(|group| json!({"group":group})).collect();
            let _ = j.groups.set(Groups::of(Ok(json!({"groups":rows}))));
            let s = prompt::escalate(&j, &Limits::default(), true);
            for group in NAMED {
                let named = s.contains(&format!("`hgl-ai {group} "));
                assert_eq!(named, group != lacks, "{group}: {s}");
            }
            assert!(
                s.contains(&format!("installed here: `hgl-ai {lacks}`.")),
                "{s}"
            );
        }
    }

    #[test]
    fn an_escalation_names_its_decision_and_its_text_fits() {
        for name in [WITH_PR, WITHOUT_PR] {
            let v = escalated(name);
            let mut bad = v.clone();
            let about = &mut bad["notes"][0]["note"]["env"]["about"];
            about.as_object_mut().unwrap().remove("step");
            assert!(Job::parse(&bad).is_err(), "{name}");
            for step in [json!(""), json!("two words"), json!(120950), Value::Null] {
                let mut bad = v.clone();
                bad["notes"][0]["note"]["env"]["about"]["step"] = step.clone();
                assert!(Job::parse(&bad).is_err(), "{name} {step}");
            }
        }
        let mut v = escalated(WITHOUT_PR);
        // Characters count, not bytes.
        for (length, fits) in [(MAX_TEXT, true), (MAX_TEXT + 1, false)] {
            v["notes"][0]["note"]["body"]["text"] = json!("é".repeat(length));
            assert_eq!(Job::parse(&v).is_ok(), fits, "{length}");
        }
        for name in ["no-text", "empty-text", "text-over-bound"] {
            let bad = contract(&format!("roles/note.escalate.v1.examples/bad/{name}.json"));
            v["notes"][0]["note"]["body"] = bad["body"].clone();
            assert!(Job::parse(&v).is_err(), "{name}");
        }
    }

    fn told(v: &Value, relay: bool) -> String {
        prompt::escalate(&Job::parse(v).unwrap(), &Limits::default(), relay)
    }

    #[test]
    fn the_controller_takes_an_escalation_of_its_topic_and_nothing_else() {
        for name in [WITH_PR, WITHOUT_PR] {
            let v = escalated(name);
            let j = Job::parse(&v).unwrap();
            assert!(j.escalated() && j.control() && !j.writes() && j.review.is_none());
            assert_eq!(j.seat, v["topic"]["seat"]);
        }
        let v = escalated(WITH_PR);
        for (path, value) in [
            ("/role", json!("architect")),
            ("/role", json!("designer")),
            ("/role", json!("triage")),
            ("/role", json!("implementor")),
            ("/role", json!("reviewer")),
            ("/seat", v["topic"]["seat"].clone()),
            ("/seat/name", json!("other")),
            (
                "/seat",
                json!({"kind":"worker","role":"impl","repo":"demo","issue":12}),
            ),
            ("/target", json!({"kind":"tree","repo":"demo","issue":12})),
            ("/topic", Value::Null),
            ("/topic/seat/name", json!("other")),
            ("/topic/seat/issue", json!(40)),
            ("/topic/session", json!("another-session")),
            ("/binding/number", json!(0)),
            ("/thread", Value::Null),
            ("/owed", json!({"turn":"evt-1"})),
            ("/notes", json!([])),
            (
                "/notes",
                json!([v["notes"][0].clone(), v["notes"][0].clone()]),
            ),
            ("/notes/0/note/env/kind", json!("note.assign")),
            ("/notes/0/note/env/kind", json!("note.said")),
            ("/notes/0/note/env/kind", json!("note.signoff")),
            ("/notes/0/note/env/v", json!(2)),
            ("/notes/0/note/env/sender", json!("architect")),
            ("/notes/0/note/env/sender", json!("bridge.host-a")),
            ("/notes/0/note/env/to", json!("other")),
            ("/notes/0/note/env/to", Value::Null),
            ("/notes/0/note/env/to_parts", v["topic"]["seat"].clone()),
            ("/notes/0/note/env/about/repo", json!("other")),
            ("/notes/0/note/env/about/issue", json!(40)),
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
    fn the_prompt_has_the_rules_the_task_the_note_and_the_commands() {
        let v = escalated(WITH_PR);
        let s = told(&v, true);
        for part in [
            "controller-demo#12",
            "at revision 7\nPrefer the smaller step.",
            "Fix drain",
            "escalate-review-no-family-120801",
            "Rule: review-first.",
            "no assignment",
            "hgl-ai status",
            "hgl-ai rules set",
            "hgl-ai build again",
            "hgl-ai coordinator again",
            "does not serve it in a turn yet",
            "what you could not do and who can",
            "hgl-ai ask --title",
            "for ESCALATION, is `about.step`",
            r#""step":"route-review-no-family-120801""#,
        ] {
            assert!(s.contains(part), "{part}: {s}");
        }
        assert!(!s.contains("--kind"), "{s}");
        let alone = told(&v, false);
        assert!(alone.contains("No command reaches the hub"), "{alone}");
        assert!(!alone.contains("rules set"), "{alone}");

        // A saved session has the thread already. The rules can be new.
        let mut saved = v.clone();
        let name = Job::parse(&v).unwrap().session_name();
        saved["topic"]["session"] = json!(name);
        saved.as_object_mut().unwrap().remove("thread");
        let s = told(&saved, true);
        assert!(!s.contains("Task thread") && s.contains("Prefer the smaller step."));
        saved.as_object_mut().unwrap().remove("rules");
        assert!(told(&saved, true).contains("There are no text rules"));
    }
}
