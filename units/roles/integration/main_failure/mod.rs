//! hgl-ai#8300: the controller's turn for one `note.main-failure`, with the bridge played.
use super::relay::{answer, error, send};
use super::said::{kinds, refused};
use super::*;

/// The bridge gives a turn without a binding's number no `--prepared-v1`.
const ARGS: [&str; 3] = ["--request", "request", "--json"];
const SESSION: &str = "sessions/control.controller.1";
const FINDING: &str = "The failure is of the last landing. Its author has to fix it.";

/// The request as the bridge writes it for the contract's example `name`.
fn failed(f: &Fixture, name: &str) -> Value {
    let mut req = f.in_inbox("controller");
    req["rules"] = json!({"revision":7,"text":"Prefer the smaller step."});
    let path = format!("roles/note.main-failure.v1.examples/ok/{name}.json");
    req["notes"][0]["note"] = contract(&path);
    req
}

#[test]
fn each_example_starts_a_new_session_without_a_tree_and_its_finding_is_the_summary() {
    for name in ["build", "tests", "test-in-failing-step"] {
        let f = Fixture::control("controller");
        let req = failed(&f, name);
        f.last_words(SESSION, FINDING);
        f.agent(&format!(
            "{}grep -q 'sends no note' note\n\
             hgl-ai ask --title Main --priority p2 --question 'Hold it?' \
             --option a:Yes --option b:No --suggest a >asked\n",
            refused("note send --kind done --body settled", "note"),
        ));
        let r = f.turn(&req);
        assert_eq!(r["outcome"], "clean", "{r}");
        f.no_tree(&r);
        assert_eq!(kinds(&r), ["evt.roles.question", "evt.roles.run"]);
        assert_eq!(r["record"]["summary"], FINDING);
        // Nothing of the turn names a task or a binding, which it does not have.
        let asked = &r["messages"][0];
        assert!(asked["about"].get("repo").is_none() && asked["body"].get("issue").is_none());
        let usage = &r["messages"][1];
        assert!(usage.get("about").is_none(), "{usage}");
        for stated in [&usage["body"], &r["record"]] {
            assert!(stated.get("task").is_none() && stated.get("binding").is_none());
            assert_eq!(stated["seat"], req["seat"]);
        }
        let binding = json!({"seat":req["seat"],"number":req["notes"][0]["seq"]});
        assert_eq!(f.location.runs()[0]["request"]["binding"], binding);
        let runs = f.run.runs();
        let args = runs[0]["args"].as_array().unwrap();
        assert!(args.windows(2).any(|w| w == ["--serves", "controller"]));
        assert!(!args.contains(&json!("--resume")));
        let id = req["notes"][0]["note"]["env"]["id"].as_str().unwrap();
        assert!(f.text("prompt").contains(id));
    }
}

#[test]
fn the_run_reaches_the_bridge_without_the_flag_and_coordinator_again_is_refused() {
    let f = Fixture::control("controller");
    let req = failed(&f, "tests");
    f.last_words(SESSION, FINDING);
    let r = f.held(&req, &ARGS, |held| {
        // Refused here: the bridge next takes the request below.
        let again = error(held.ask(send("req.coordinator.again")));
        assert!(again.contains("no escalation and no worker"), "{again}");
        let asked = held.ask(send("req.tester.log"));
        let taken = held.taken();
        assert_eq!(taken.1["send"], send("req.tester.log")["send"]);
        let reply = r#"{"ok":{"id":"req-0101-7c1e","state":"accepted"}}"#;
        taken.answer(reply);
        assert_eq!(answer(asked), format!("{reply}\n"));
    });
    assert_eq!(r["outcome"], "clean", "{r}");
    f.no_tree(&r);
    assert_eq!(kinds(&r), ["evt.roles.run"]);
    assert!(f.text("prompt").contains("hgl-ai rules set"));
}

#[test]
fn a_run_without_a_finding_fails_the_turn() {
    // No capture at all, and one with blank last words.
    for words in [None, Some(" \n")] {
        let f = Fixture::control("controller");
        let req = failed(&f, "tests");
        if let Some(words) = words {
            f.last_words(SESSION, words);
        }
        let r = f.turn(&req);
        assert_eq!(r["outcome"], "failed", "{words:?}: {r}");
        let why = r["failure"]["why"].as_str().unwrap();
        assert!(why.contains("no finding"), "{why}");
        assert!(r["failure"].get("task").is_none(), "{r}");
        f.no_tree(&r);
        assert_eq!(kinds(&r), ["evt.roles.run"]);
    }
}
