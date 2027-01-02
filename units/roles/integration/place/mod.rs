//! hgl-ai#8585: the controller's turn for one `note.place`, and a note of an unknown kind.
use super::said::{kinds, refused};
use super::*;

const SESSION: &str = "sessions/control.controller.1";
const WORDS: &str = "No act is needed.";

fn placed(f: &Fixture, name: &str) -> Value {
    let mut req = f.in_inbox("controller");
    let path = format!("roles/note.place.v1.examples/ok/{name}.json");
    req["notes"][0]["note"] = contract(&path);
    req
}

#[test]
fn each_example_ends_clean_with_its_last_words_or_without_any() {
    for name in ["moved", "all-full"] {
        for words in [Some(WORDS), None] {
            let f = Fixture::control("controller");
            let req = placed(&f, name);
            if let Some(words) = words {
                f.last_words(SESSION, words);
            }
            f.agent(&format!(
                "{}grep -q 'sends no note' note\n",
                refused("note send --kind done --body settled", "note"),
            ));
            let r = f.turn(&req);
            assert_eq!(r["outcome"], "clean", "{r}");
            f.no_tree(&r);
            assert_eq!(kinds(&r), ["evt.roles.run"]);
            if let Some(words) = words {
                assert_eq!(r["record"]["summary"], words);
            }
            let text = req["notes"][0]["note"]["body"]["text"].as_str().unwrap();
            assert!(f.text("prompt").contains(text));
        }
    }
}

#[test]
fn an_unknown_kind_runs_no_model_and_is_named_in_the_result() {
    let f = Fixture::control("controller");
    let mut req = placed(&f, "moved");
    req["notes"][0]["note"]["env"]["kind"] = json!("note.new-thing");
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "blocked", "{r}");
    assert!(r["why"].as_str().unwrap().contains("note.new-thing"), "{r}");
    assert!(f.run.runs().is_empty() && f.tree.runs().is_empty());
}
