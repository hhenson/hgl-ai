//! A note of a kind that roles does not know (hgl-ai#8585). No turn can act on it. It ends
//! with that reason in its result and not as a crash, and the bridge settles the note.
//! The bridge would run a note of the deputy once more after a first turn that is `blocked`
//! and published nothing, so there it is `clean` with the reason. Where the request also owes
//! a round end, that round end runs first (hgl-ai#8712).
use crate::redact::single_line;
use serde_json::{Value, json};

/// What the unit consumes is the one list of the kinds that it knows.
const UNIT: &str = include_str!("../unit.toml");

fn known(kind: &str) -> bool {
    UNIT.contains(&format!("\"{kind}.v"))
}

/// The first unknown note kind in `request`, if it has one. A note without a kind
/// is a bad request, which the turn's own check refuses.
pub fn kind(request: &Value) -> Option<&str> {
    let notes = request["notes"].as_array()?;
    let mut kinds = notes
        .iter()
        .filter_map(|n| n["note"]["env"]["kind"].as_str());
    kinds.find(|kind| !known(kind))
}

/// Whether `request` owes a round end from an earlier turn.
pub fn owes(request: &Value) -> bool {
    request.get("owed").is_some_and(|v| !v.is_null())
}

/// `request` without its notes, so the owed round end alone can run first.
pub fn without_notes(request: &Value) -> Value {
    let mut alone = request.clone();
    if let Some(fields) = alone.as_object_mut() {
        fields.remove("notes");
    }
    alone
}

fn outcome(request: &Value) -> &'static str {
    if request["role"] == crate::deputy::ROLE {
        "clean"
    } else {
        "blocked"
    }
}

fn why(kind: &str) -> String {
    single_line(
        &format!("roles does not know a note of the kind {kind}: nothing was done for it"),
        512,
    )
}

/// The result of a turn with a note of an unknown kind, when no round end is owed.
pub fn result(request: &Value, kind: &str) -> Value {
    json!({"outcome":outcome(request),"why":why(kind),"messages":[]})
}

/// Finish a turn whose owed round end ran first before an unknown note.
/// Where the owed round end itself did not succeed, its own failure stands.
pub fn finish(request: &Value, kind: &str, result: &mut Value) {
    if result["outcome"] != "clean" {
        return;
    }
    let outcome = outcome(request);
    let why = why(kind);
    result["outcome"] = json!(outcome);
    result["why"] = json!(why);
    if let Some(record) = result.get_mut("record").and_then(Value::as_object_mut) {
        record.insert("outcome".into(), json!(outcome));
        record.insert("error".into(), json!(why));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Roles, job::example};
    use hgl_ai_kit::command::{Command as _, Ctx};

    fn with_kind(kind: &str) -> Value {
        let mut request = example("assign");
        request["notes"][0]["note"]["env"]["kind"] = json!(kind);
        request
    }

    fn turn(request: Value) -> anyhow::Result<Value> {
        let ctx = Ctx {
            host_file: None,
            json: true,
            args: vec!["roles".into(), "turn".into()],
            request: Some(request),
            env: Default::default(),
        };
        Ok(Roles::default().run(&ctx)?.value)
    }

    #[test]
    fn a_turn_with_an_unknown_kind_ends_with_its_name_in_the_result() {
        let mut controller = with_kind("note.new-thing");
        controller["role"] = json!("controller");
        controller["seat"] = json!({"kind":"control","name":"controller"});
        let mut deputy = controller.clone();
        deputy["role"] = json!("deputy");
        deputy["seat"]["name"] = json!("deputy");
        for (request, outcome) in [
            (with_kind("note.new-thing"), "blocked"),
            (controller, "blocked"),
            (deputy, "clean"),
        ] {
            let result = turn(request).unwrap();
            assert_eq!(result["outcome"], outcome, "{result}");
            let why = result["why"].as_str().unwrap();
            assert!(why.contains("note.new-thing"), "{why}");
            assert_eq!(result["messages"], json!([]));
        }
    }

    #[test]
    fn one_unknown_note_of_several_is_found() {
        let mut request = example("assign");
        let more = with_kind("note.new-thing")["notes"][0].clone();
        request["notes"].as_array_mut().unwrap().push(more);
        assert_eq!(kind(&request), Some("note.new-thing"));
    }

    #[test]
    fn a_kind_that_the_unit_consumes_and_a_note_without_one_go_on() {
        for name in ["note.assign", "note.place", "note.landed", "note.triage"] {
            assert_eq!(kind(&with_kind(name)), None, "{name}");
        }
        let mut request = example("assign");
        let env = &mut request["notes"][0]["note"]["env"];
        env.as_object_mut().unwrap().remove("kind");
        assert_eq!(kind(&request), None);
        request.as_object_mut().unwrap().remove("notes");
        assert_eq!(kind(&request), None);
        // The start of a known kind is not that kind.
        assert_eq!(kind(&with_kind("note.assig")), Some("note.assig"));
    }

    #[test]
    fn an_unknown_note_with_an_owed_round_end_parses_the_owed_turn_first() {
        let mut request = with_kind("note.new-thing");
        assert!(!owes(&request));
        request["owed"] = Value::Null;
        assert!(!owes(&request));
        assert_eq!(turn(request.clone()).unwrap()["outcome"], "blocked");

        // With `owed`, roles does not short-circuit before parsing the turn.
        request["owed"] = json!({"turn": ""});
        assert!(owes(&request));
        assert!(turn(request).is_err());

        // A valid owed turn without notes parses cleanly for the owed round end alone.
        let mut valid = with_kind("note.new-thing");
        valid["owed"] = json!({"turn": "evt-0111-7c1e"});
        let alone = without_notes(&valid);
        assert!(alone.get("notes").is_none());
        let job = crate::job::Job::parse(&alone).unwrap();
        assert!(job.notes.is_none() && job.owed.is_some());
    }

    #[test]
    fn finishing_an_owed_turn_turns_clean_into_blocked_and_keeps_failures() {
        let request = with_kind("note.new-thing");
        let mut paid = json!({
            "outcome": "clean",
            "owed_end": {"turn": "evt-1", "head": "a".repeat(40), "pushed": true},
            "handoff": {"role": {"turn": request["turn_id"], "head": "a".repeat(40)}},
            "record": {"outcome": "clean", "from_turn": "evt-1"},
            "messages": [],
        });
        finish(&request, "note.new-thing", &mut paid);
        assert_eq!(paid["outcome"], "blocked");
        assert!(paid["why"].as_str().unwrap().contains("note.new-thing"));
        assert_eq!(paid["record"]["outcome"], "blocked");
        assert_eq!(paid["record"]["error"], paid["why"]);
        assert_eq!(paid["owed_end"]["pushed"], true);
        assert_eq!(paid["handoff"]["role"]["head"], "a".repeat(40));

        let mut failed = json!({
            "outcome": "failed",
            "failure": {"turn_id": request["turn_id"], "why": "push refused", "ending": {"kind": "crashed"}},
            "owed_end": {"turn": "evt-1", "head": "a".repeat(40), "pushed": false, "refusal": "push refused"},
            "messages": [],
        });
        let before = failed.clone();
        finish(&request, "note.new-thing", &mut failed);
        assert_eq!(failed, before);
    }
}
