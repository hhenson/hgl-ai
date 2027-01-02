//! A note of a kind that roles does not know (hgl-ai#8585). No turn can act on it. It ends
//! with that reason in its result and not as a crash, and the bridge settles the note.
//! The bridge would run a note of the deputy once more after a first turn that is `blocked`
//! and published nothing, so there it is `clean` with the reason.
use crate::redact::single_line;
use serde_json::{Value, json};

/// What the unit consumes is the one list of the kinds that it knows.
const UNIT: &str = include_str!("../unit.toml");

fn known(kind: &str) -> bool {
    UNIT.contains(&format!("\"{kind}.v"))
}

/// The result of a turn with a note of an unknown kind, if it has one. A note without a kind
/// is a bad request, which the turn's own check refuses.
pub fn result(request: &Value) -> Option<Value> {
    let notes = request["notes"].as_array()?;
    let mut kinds = notes
        .iter()
        .filter_map(|n| n["note"]["env"]["kind"].as_str());
    let kind = kinds.find(|kind| !known(kind))?;
    let why = format!("roles does not know a note of the kind {kind}: nothing was done for it");
    let deputy = request["role"] == crate::deputy::ROLE;
    let outcome = if deputy { "clean" } else { "blocked" };
    Some(json!({"outcome":outcome,"why":single_line(&why, 512),"messages":[]}))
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
            let ctx = Ctx {
                host_file: None,
                json: true,
                args: vec!["roles".into(), "turn".into()],
                request: Some(request),
                env: Default::default(),
            };
            let result = Roles::default().run(&ctx).unwrap().value;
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
        assert!(result(&request).is_some());
    }

    #[test]
    fn a_kind_that_the_unit_consumes_and_a_note_without_one_go_on() {
        for kind in ["note.assign", "note.place", "note.landed", "note.triage"] {
            assert_eq!(result(&with_kind(kind)), None, "{kind}");
        }
        let mut request = example("assign");
        let env = &mut request["notes"][0]["note"]["env"];
        env.as_object_mut().unwrap().remove("kind");
        assert_eq!(result(&request), None);
        request.as_object_mut().unwrap().remove("notes");
        assert_eq!(result(&request), None);
        // The start of a known kind is not that kind.
        assert!(result(&with_kind("note.assig")).is_some());
    }
}
