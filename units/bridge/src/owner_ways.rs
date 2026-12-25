//! The owner's ways of working (design/v3/9-chat.md, "What it remembers"; hgl-ai#3985): the
//! rows of `ways` in the rules, as a turn's request gives them. [`ways`] is the unit's ways out.
use super::*;
use bindings::list;
use sha2::{Digest, Sha256};

/// The id of a line in a request. The rules can still hold a row from before they checked
/// the ids (units/rules/src/ways.rs), which `cmd.roles.turn` refuses. Its text counts all
/// the same, so it goes under a stand-in that is the same each time. An id that looks like a
/// stand-in gets one too, so that no row has the id of another's.
fn line_id(id: &str) -> String {
    let fits = |c: char| c.is_ascii_alphanumeric() || "_.=-".contains(c);
    let stands_in = id.strip_prefix("way-").is_some_and(|rest| {
        rest.len() == 16 && rest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    });
    let valid =
        (1..=100).contains(&id.len()) && !id.starts_with(['.', '=']) && id.chars().all(fits);
    if valid && !stands_in {
        return id.into();
    }
    let digest = hex::encode(Sha256::digest(id));
    format!("way-{}", &digest[..16])
}

/// The lines of `ways` that are for `role`, and those for all.
fn lines(ways: &Value, role: &str) -> Vec<Value> {
    let ours = |row: &Value| {
        let mut roles = list(row, "roles").iter();
        roles.any(|of| *of == "all" || *of == role)
    };
    let rows = ways.as_object().into_iter().flatten();
    rows.filter(|(_, row)| ours(row))
        .map(|(id, row)| json!({"id":line_id(id),"text":row["text"]}))
        .collect()
}

/// What a turn of `role` is given of `ways`, the section of the rules at `revision`: its
/// lines whole. `binding` is the one whose session the turn goes on with, if any. Then `since` says what changed after what that session was given last. With
/// every line taken back there are none, and `since` alone says so. None: there is nothing
/// to say.
pub(super) fn given(
    ways: &Value,
    revision: u64,
    role: &str,
    binding: Option<&Value>,
) -> Option<Value> {
    let lines = lines(ways, role);
    let session = binding.filter(|b| b["session"].is_string());
    let last = session.map_or(&[][..], |b| list(&b["ways"], "lines"));
    if lines.is_empty() && last.is_empty() {
        return None;
    }
    let mut given = json!({"revision":revision,"lines":lines});
    let Some(session) = session else {
        return Some(given);
    };
    let new = lines.iter().filter(|line| !last.contains(line));
    let changed: Vec<_> = new.map(|line| &line["id"]).collect();
    let stays = |old: &Value| lines.iter().any(|line| line["id"] == old["id"]);
    let gone: Vec<_> = last.iter().filter(|old| !stays(old)).collect();
    if !changed.is_empty() || !gone.is_empty() {
        given["since"] = json!({"changed":changed,"gone":gone});
        if let Some(at) = session["ways"].get("revision") {
            given["since"]["revision"] = at.clone();
        }
    }
    Some(given)
}

/// What the seat's document keeps of `given`, for the session's next turn. The texts too: the
/// hub keeps few revisions of the rules.
pub(super) fn kept(given: &Value) -> Value {
    json!({"revision":given["revision"],"lines":given["lines"]})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(id: &str, text: &str) -> Value {
        json!({"id":id,"text":text})
    }

    #[test]
    fn a_role_has_its_own_lines_and_those_for_all() {
        let ways = json!({"a":{"text":"Plain.","roles":["all"]},
            "b":{"text":"Short.","roles":["deputy","architect"]}});
        let of = |role: &str| given(&ways, 4, role, None);
        let (a, b) = (line("a", "Plain."), line("b", "Short."));
        assert_eq!(of("deputy"), Some(json!({"revision":4,"lines":[a, b]})));
        assert_eq!(of("reviewer"), Some(json!({"revision":4,"lines":[a]})));
        let one = json!({"b":ways["b"]});
        for none in [&one, &json!({}), &Value::Null] {
            assert_eq!(given(none, 4, "reviewer", None), None);
        }
    }

    #[test]
    fn an_id_that_the_request_cannot_have_gets_a_stand_in() {
        let long = "x".repeat(101);
        for id in ["a b", "", ".a", "=a", "é", &long] {
            let fit = line_id(id);
            assert!(fit.starts_with("way-") && fit.len() == 20, "{id}: {fit}");
            // A row that has this very id is another line.
            assert_ne!(line_id(&fit), fit);
        }
        assert_ne!(line_id("a b"), line_id("a  b"));
        for id in ["short-first", "way-short", "_a.b=c", &long[..100]] {
            assert_eq!(line_id(id), id);
        }
        // With both there, the one that is taken back is told.
        let twin = line_id("a b");
        let row = json!({"text":"Short.","roles":["all"]});
        let both = json!({"a b":row,(twin.as_str()):row});
        let had = given(&both, 3, "deputy", None).unwrap();
        let session = json!({"session":"s","ways":kept(&had)});
        let left = json!({(twin.as_str()):row});
        let told = given(&left, 4, "deputy", Some(&session)).unwrap();
        assert_eq!(told["since"]["gone"], json!([line(&twin, "Short.")]));
        assert_eq!(told["since"]["changed"], json!([]));
        // The request's contract takes the line.
        let mut p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let (examples, _) = p.contracts.examples("cmd.roles.turn.v2").unwrap();
        let mut turn = examples
            .into_iter()
            .map(|e| e.value)
            .find(|v| v["request"].get("ways").is_some())
            .unwrap();
        let ways = json!({"a b":{"text":"Short.","roles":["all"]}});
        turn["request"]["ways"] = given(&ways, 4, "deputy", None).unwrap();
        let faults = p.contracts.check_value("cmd.roles.turn.v2", &turn);
        assert!(faults.is_empty(), "{faults:?}");
    }

    #[test]
    fn only_a_session_that_goes_on_is_told_what_changed() {
        let ways = json!({"a":{"text":"Plain.","roles":["all"]}});
        let a = line("a", "Plain.");
        let whole = json!({"revision":7,"lines":[a]});
        let to = |ways: &Value, binding: Value| given(ways, 7, "designer", Some(&binding));
        let had = |lines: Value| json!({"session":"s","ways":{"revision":3,"lines":lines}});
        let since = |changed: Value, gone: Value| {
            let mut told = whole.clone();
            told["since"] = json!({"revision":3,"changed":changed,"gone":gone});
            told
        };
        // A new session, and one that has the same lines from an older revision.
        assert_eq!(to(&ways, json!({"number":1})), Some(whole.clone()));
        assert_eq!(to(&ways, had(json!([a]))), Some(whole.clone()));
        // One that was never given any.
        let mut first = whole.clone();
        first["since"] = json!({"changed":["a"],"gone":[]});
        assert_eq!(to(&ways, json!({"session":"s"})), Some(first));
        let old = had(json!([line("a", "Fancy."), line("b", "Short.")]));
        let told = since(json!(["a"]), json!([line("b", "Short.")]));
        assert_eq!(to(&ways, old), Some(told));
        // The last line was taken back. That is said once.
        let mut none = since(json!([]), json!([a]));
        none["lines"] = json!([]);
        assert_eq!(to(&Value::Null, had(json!([a]))), Some(none.clone()));
        let kept = json!({"session":"s","ways":kept(&none)});
        assert_eq!(to(&Value::Null, kept), None);
    }
}
