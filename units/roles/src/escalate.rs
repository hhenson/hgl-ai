//! The controller's turn for one `note.escalate` (hgl-ai#3642): what the coordinator could
//! not decide. It takes no tree and has no round end. Its finding is the summary of the
//! turn's record, and what it settles goes out through the relay while it runs.
//! A control seat's turn for the owner's words ([`crate::said`]) runs the same way.
use crate::{
    Env, Git, Trees,
    job::{Job, id},
    launch::{self, Run},
    limits::Limits,
    note_send::TurnHandler,
    prepared, prompt, record,
    redact::single_line,
    run_lock::{Idle, RunLock},
    soft_limit::Control,
    turn::{claim_lock, fail, session},
    work::WorkRecord,
};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{fs::Permissions, io::Write, os::unix::fs::PermissionsExt as _, path::Path};

/// Why `note send` is refused. State would show a `blocked` in place of the escalation's
/// reason.
pub const NO_NOTE: &str = "a controller's turn sends no note. End with what you did, or what \
     you could not do and who can: that is the summary of the turn";

/// The longest `text` of note.escalate.v1, in characters.
const MAX_TEXT: usize = 8192;

/// The one note of the turn. [`Job::parse`] has checked the seat, its topic and the binding.
pub fn check(j: &Job) -> Result<()> {
    let [item] = j.items() else {
        anyhow::bail!("expected one escalation")
    };
    let env = &item.note["env"];
    let about = &env["about"];
    let text = item.note["body"]["text"].as_str();
    ensure!(
        j.create.is_none()
            && j.owed.is_none()
            && item.delivery > 0
            && item.seq > 0
            && env["id"].as_str().is_some_and(id)
            && env["kind"] == "note.escalate"
            && env["v"] == 1
            && env["sender"] == "coordinator"
            && env["to"] == j.seat["name"]
            && env.get("to_parts").is_none()
            && about["repo"] == j.repo()
            && about["issue"] == j.issue()
            // The decision, which `coordinator again` names.
            && about["step"].as_str().is_some_and(id)
            && text.is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= MAX_TEXT),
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
    // Not the key of the task's tree: a worker can have its turn there meanwhile.
    let seat = j.seat["name"].as_str().unwrap_or_default();
    let host = &j.binding.host;
    let key = if j.inbox() {
        format!("{host}={seat}")
    } else {
        format!("{host}={}={}={seat}", j.repo(), j.issue())
    };
    let _claim = claim_lock(env, &key)?;
    let idle = RunLock::new(env, &key)?.settle().await?;
    let private = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let cwd = private.path().canonicalize()?;
    let draft = record::Draft::new(j);
    let mut result = json!({"outcome":"clean","messages":[]});

    let prepared = prepared::request((&j.turn_id, j.binding.number), false, None, session(j));
    let refused = control.prepare(&prepared).await.denied();
    let ended = control.ended();
    if refused.is_some() || ended.is_some() {
        if let Some((why, ending)) = ended {
            fail(j, &mut result, &why, Some(ending));
        } else {
            result["outcome"] = "prep-failed".into();
            result["why"] = json!(single_line(&refused.unwrap_or_default(), 512));
        }
        result["record"] = draft.finish(j, &result, "", &cwd, None);
        return Ok(result);
    }

    let (limits, relay) = (Limits::read(env), control.bridge.is_some());
    let prompt = if j.owners_words() {
        prompt::said(j, &limits, relay)
    } else {
        prompt::escalate(j, &limits, relay)
    };
    let (mut result, run, mut messages) = run_apart(env, j, &cwd, prompt, idle, out, control).await;
    if result["outcome"] == "clean"
        && let Some(why) = crate::said::owes(j, &messages)
    {
        fail(j, &mut result, &why, None);
    }
    // As a worker's, its words go out whatever became of the run: the seat has their ids.
    if let Some(usage) = result["messages"].as_array_mut() {
        messages.append(usage);
    }
    result["messages"] = json!(messages);
    let ran = run.launched.then_some(&run);
    result["record"] = draft.finish(j, &result, "", &cwd, ran);
    Ok(result)
}

/// The run of a turn that has no checkout, in the private directory `cwd`: the turn's
/// result without its record, the run, and what the run gave to send.
pub async fn run_apart(
    env: &Env,
    j: &Job,
    cwd: &Path,
    prompt: String,
    idle: Idle,
    out: &mut dyn Write,
    control: &mut Control<'_>,
) -> (Value, Run, Vec<Value>) {
    let mut result = json!({"outcome":"clean","messages":[]});
    // The handler of every turn has a checkout. This one's is the private directory, and no
    // operation that would use it as one is open to these roles.
    let trees = Trees::new(cwd.to_owned(), Git::default());
    let kept = WorkRecord::default();
    let handler = TurnHandler {
        job: j,
        trees: &trees,
        dir: cwd,
        scope: None,
        kept: &kept,
        out: Default::default(),
    };
    let mut run = Run::default();
    let launched = launch::launch(env, &handler, cwd, prompt, idle, out, control, &mut run);
    if let Err(e) = launched.await {
        run.failed(e);
    }
    if let Some(why) = &run.error {
        fail(j, &mut result, why, run.ending.take());
    } else if run.quota {
        result["outcome"] = json!("quota");
        result["why"] = json!("allowance spent");
    }
    if let Some(proof) = run.proof.take() {
        result["run"] = proof;
    }
    if run.launched {
        result["messages"] = json!([record::usage(j, &run)]);
    }
    let sent = handler.out.into_inner().messages;
    (result, run, sent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::{contract, example};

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
