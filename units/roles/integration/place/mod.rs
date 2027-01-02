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

#[test]
fn an_unknown_kind_pays_an_owed_round_end_first() {
    let f = Fixture::new();
    let hook = f.forge.join("hooks/pre-receive");
    script(&hook, "exit 1");
    let first_req = assign();
    let first_res = f.turn(&first_req);
    assert_eq!(first_res["outcome"], "failed", "{first_res}");
    assert_eq!(first_res["round_end"]["pushed"], false);
    assert_eq!(first_res["handoff"]["role"]["owed"], true);
    let head = f.head();

    let mut req = assign();
    req["turn_id"] = json!("20261219T084500Z-host-a-impl-demo-12-1-2");
    req["owed"] = json!({"turn": "evt-first", "writer": first_req["turn_id"], "committed": head});
    req["notes"][0]["note"]["env"]["kind"] = json!("note.new-thing");

    // While the push still fails, the owed round end's failure stands.
    let still = f.turn(&req);
    assert_eq!(still["outcome"], "failed", "{still}");
    assert_eq!(still["owed_end"]["turn"], "evt-first");
    assert_eq!(still["owed_end"]["pushed"], false);
    assert_eq!(still["handoff"]["role"]["owed"], true);
    assert_eq!(f.run.runs().len(), 1);

    // Once the forge accepts the push, the owed round end is paid and the unknown note is blocked.
    fs::remove_file(hook).unwrap();
    req["turn_id"] = json!("20261219T085000Z-host-a-impl-demo-12-1-3");
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "blocked", "{r}");
    assert!(r["why"].as_str().unwrap().contains("note.new-thing"), "{r}");
    assert_eq!(r["owed_end"]["turn"], "evt-first");
    assert_eq!(r["owed_end"]["head"], head);
    assert_eq!(r["owed_end"]["committed"], head);
    assert_eq!(r["owed_end"]["commits"], json!([head]));
    assert_eq!(r["owed_end"]["pushed"], true);
    assert_eq!(r["handoff"]["role"]["head"], head);
    assert!(r["handoff"]["role"].get("owed").is_none());
    assert_eq!(r["record"]["from_turn"], "evt-first");
    assert_eq!(r["record"]["outcome"], "blocked");
    assert_eq!(r["record"]["error"], r["why"]);
    assert!(r.get("round_end").is_none() && r.get("run").is_none());
    assert_eq!(f.run.runs().len(), 1);
    assert_eq!(
        f.git
            .run(&f.forge, ["rev-parse", "q12-fix"])
            .unwrap()
            .trim(),
        head
    );
}
