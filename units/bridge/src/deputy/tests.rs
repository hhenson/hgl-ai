//! The rules, the coordinator's document and a turn's end as values: no hub and no program.
use super::*;

const NOW: &str = "20261224T120000Z";

fn rules() -> Value {
    json!({
        "accounts":{"a":{"host":"one","user":"hgl","runtime":"claude"},
            "b":{"host":"one","user":"hgl","runtime":"claude"},
            "x":{"host":"one","user":"hgl","runtime":"codex"},
            "far":{"host":"two","user":"hgl","runtime":"claude"}},
        "models":{"m":{"family":"claude"},"n":{"family":"gpt"}},
        "deputy":{"host":"one","default":"quick","models":{
            "quick":{"model":"m","accounts":["a","b"]},
            "deep":{"model":"n","accounts":["x"],"effort":"high"},
            "lost":{"model":"gone","accounts":["a"]},
            "away":{"model":"m","accounts":["far"]}}}
    })
}

fn at(stamp: &str) -> Time {
    kit::clock::parse_stamp(stamp).unwrap()
}

fn said(body: Value) -> Message {
    let (env, body) = Draft::new("note.said", body).stamp("owner", &kit::ScriptedClock::at_epoch());
    Message {
        env,
        body,
        place: kit::Place::new("notes", 1),
    }
}

#[test]
fn the_section_alone_makes_the_seat_on_its_host() {
    let seat = config(&rules(), "one").unwrap();
    assert_eq!((seat.name.as_str(), seat.role.as_str()), ("deputy", ROLE));
    assert_eq!(seat.binding["account"], "a");
    assert!(config(&rules(), "two").is_none());
    let mut other = rules();
    other["deputy"]["name"] = json!("chat");
    assert_eq!(config(&other, "one").unwrap().name, "chat");
    // The name of another seat would give two holders of one document.
    other["seat"] = json!([{"name":"chat","role":"designer"}]);
    assert!(config(&other, "one").is_none());
    // A menu that binds nothing still has a seat, whose notes wait.
    let mut bare = rules();
    bare["deputy"]["default"] = json!("lost");
    let seat = config(&bare, "one").unwrap();
    assert_eq!(seat.binding, json!({"host":"one"}));
    let mut none = rules();
    none.as_object_mut().unwrap().remove("deputy");
    assert!(config(&none, "one").is_none());
}

#[test]
fn a_row_has_a_binding_for_each_account_in_order() {
    let rules = rules();
    let seat = config(&rules, "one").unwrap();
    let accounts = |row: &str| -> Vec<Result<Value, String>> {
        bindings_of(&seat, &rules, row)
            .into_iter()
            .map(|bound| bound.map(|cfg| cfg.binding["account"].clone()))
            .collect()
    };
    assert_eq!(accounts("quick"), [Ok(json!("a")), Ok(json!("b"))]);
    assert!(accounts("lost")[0].as_ref().unwrap_err().contains("gone"));
    assert!(accounts("away")[0].as_ref().unwrap_err().contains("far"));
    let deep = bindings_of(&seat, &rules, "deep").remove(0).unwrap();
    assert_eq!(
        deep.binding,
        json!({"index":0,"host":"one","runtime":"codex","family":"gpt","model":"n",
            "account":"x","effort":"high"})
    );
}

#[test]
fn a_note_takes_its_row_or_the_menus_default() {
    let mut rules = rules();
    let deep = said(json!({"text":"x","model":"deep","thread":"c-0123abcd"}));
    assert_eq!(row_of(&rules, &deep), "deep");
    assert_eq!(thread_of(&deep), Some("c-0123abcd"));
    let plain = said(json!({"text":"x","thread":"../other"}));
    assert_eq!(row_of(&rules, &plain), "quick");
    assert_eq!(thread_of(&plain), None);
    assert_eq!(named(&rules, &deep), Some("deep"));
    assert_eq!(named(&rules, &plain), None);
    // The menu lost the row since the owner chose it.
    let menu = rules["deputy"]["models"].as_object_mut().unwrap();
    menu.remove("deep");
    assert_eq!(row_of(&rules, &deep), "quick");
    assert_eq!(named(&rules, &deep), None);
}

#[test]
fn each_note_that_is_to_run_again_keeps_its_own_row() {
    let mut doc = json!({});
    let row = |note: &str| json!({"note":note,"turn":format!("turn-{note}")});
    owe(&mut doc, row("a"));
    owe(&mut doc, row("b"));
    assert!(pay(&mut doc, "b") && !pay(&mut doc, "b"));
    assert_eq!(owed(&doc, "a"), Some(&row("a")));
    assert!(pay(&mut doc, "a"));
    assert_eq!(doc, json!({}));
}

#[test]
fn an_event_that_the_hub_refused_was_not_said() {
    let mut doc = json!({});
    unsaid(&mut doc, "turn", "one");
    assert_eq!(doc, json!({}));
    doc["turn"] = json!({"id":"turn"});
    says(&mut doc["turn"], "one");
    says(&mut doc["turn"], "two");
    unsaid(&mut doc, "other", "one");
    assert_eq!(doc["turn"]["spoke"], json!(["one", "two"]));
    unsaid(&mut doc, "turn", "one");
    assert_eq!(doc["turn"]["spoke"], json!(["two"]));
}

#[test]
fn a_turn_in_doubt_is_decided_by_what_became_of_its_drafts() {
    let doc = || {
        let mut doc = json!({"events":[{"id":"one"},{"id":"two"}],
            "turns":[{"body":{"id":"turn"},"published":true}]});
        let row = json!({"note":"note","turn":"turn","events":["one","two"],
            "notice":{"reason":"why"}});
        doubt(&mut doc, row);
        doc
    };
    let mut open = doc();
    assert!(resolve(&mut open).is_empty() && open == doc() && keeps(&open, "note"));

    // Both are refused: nobody heard anything, so the note runs again.
    let mut refused = doc();
    for id in ["one", "two"] {
        unsaid(&mut refused, "turn", id);
    }
    assert!(resolve(&mut refused).is_empty());
    assert_eq!(owed(&refused, "note").unwrap()["turn"], "turn");
    assert!(refused.get("undecided").is_none());

    // One is out: the note is over, and that is still to be told.
    let mut out = doc();
    out["events"] = json!([]);
    unsaid(&mut out, "turn", "one");
    assert_eq!(resolve(&mut out), ["note"]);
    assert!(!keeps(&out, "note"));
    assert_eq!(out["turns"][0]["died"], json!({"reason":"why"}));
    assert_eq!(out["turns"][0]["untold"], true);
}

#[test]
fn only_a_spent_allowance_and_a_sign_in_count_in_the_coordinators_words() {
    let binding = json!({"account":"a","model":"m"});
    let of_model = |said: Value| json!({"accounts":{"a":{"open":true,"models":{"m":said}}}});
    let block = |accounts: &Value| stated(accounts, &binding, at(NOW));
    for (cause, spent) in [("spent", true), ("stop", true), ("signed-out", false)] {
        let found = block(&of_model(json!({"open":false,"cause":cause}))).unwrap();
        assert_eq!(found.spent, spent, "{cause}");
        assert!(found.why.unwrap().starts_with("login a: "));
    }
    for cause in ["full", "off", "hold", "unread", "reserved"] {
        let accounts = of_model(json!({"open":false,"cause":cause}));
        assert!(block(&accounts).is_none(), "{cause}");
    }
    assert!(block(&of_model(json!({"open":true}))).is_none());
    assert!(block(&Value::Null).is_none());

    let until = |until: &str| of_model(json!({"open":false,"cause":"spent","until":until}));
    let found = block(&until("20261224T120001Z")).unwrap();
    assert_eq!(found.until.as_deref(), Some("20261224T120001Z"));
    assert!(block(&until(NOW)).is_none());

    // No worker gets the model here: what is of the whole login holds.
    let of_login = |said: Value| json!({"accounts":{"a":said}});
    for (said, holds) in [
        (json!({"cause":"signed-out","models":{}}), true),
        (json!({"cause":"spent","scope":"all","models":{}}), true),
        (json!({"cause":"spent","scope":"other","models":{}}), false),
        (json!({"cause":"off","models":{}}), false),
    ] {
        assert_eq!(block(&of_login(said.clone())).is_some(), holds, "{said}");
    }
}

#[test]
fn a_turn_that_dies_runs_again_once_and_only_where_it_said_nothing() {
    let id = "20261224T120000Z-one-deputy-1";
    let seat = json!({"kind":"control","name":"deputy"});
    let turn = |extra: Value| {
        let mut turn = json!({"id":id,"notes":["note"],"start":{"role":ROLE,"seat":seat},
            "notice":{"note":"note","seat":seat,"kind":"note.said","sender":"owner","state":"taken"}});
        turn.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        turn
    };
    let crashed = TurnOut::failed("crashed");
    let none = json!({});
    let Some(Died::Again(row)) = died(&none, &turn(json!({})), &crashed).unwrap() else {
        panic!("not again")
    };
    assert_eq!(row, json!({"note":"note","turn":id}));
    for (extra, why) in [
        (json!({"spoke":["event"]}), "after it had published"),
        (json!({"again":row}), "died twice"),
    ] {
        let Some(Died::Over(notice)) = died(&none, &turn(extra), &crashed).unwrap() else {
            panic!("not over")
        };
        assert!(notice["reason"].as_str().unwrap().contains(why));
        assert_eq!(notice["state"], "ended");
        assert_eq!(notice["turn"], id);
    }
    // What it said is a draft yet, and the hub can refuse it.
    let drafts = json!({"events":[{"id":"event"}]});
    let spoke = turn(json!({"spoke":["event"]}));
    let Some(Died::Unsure(row)) = died(&drafts, &spoke, &crashed).unwrap() else {
        panic!("decided")
    };
    assert_eq!(row["events"], json!(["event"]));
    // A spent allowance answered nobody either.
    let mut out = TurnOut::failed("crashed");
    out.outcome = "quota".into();
    out.ending = None;
    assert!(died(&none, &turn(json!({})), &out).unwrap().is_some());
    out.outcome = "clean".into();
    assert!(died(&none, &turn(json!({})), &out).unwrap().is_none());
    let ended = TurnOut::failed("controller-ended");
    assert!(died(&none, &turn(json!({})), &ended).unwrap().is_none());
    for extra in [
        json!({gather::ENDED_BY:"operator"}),
        json!({gather::ENDED_BY:"operator","spoke":["event"]}),
        json!({gather::ENDED_BY:"operator","again":{"note":"note","turn":id}}),
    ] {
        assert!(died(&none, &turn(extra), &crashed).unwrap().is_none());
    }
    // No other control seat runs a note again.
    let desk = turn(json!({"start":{"role":"designer","seat":seat}}));
    assert!(died(&none, &desk, &crashed).unwrap().is_none());
}

/// hgl-ai#7576: a stop came before the command of the turn ran. That takes none of the tries
/// of its notes, and the seat waits again for what they answer.
#[test]
fn a_turn_that_never_ran_is_given_back_and_has_both_its_tries() {
    let seat = json!({"kind":"control","name":"desk"});
    let ask = json!({"id":"ask-a","kind":"question"});
    let later = json!({"id":"ask-b","kind":"question"});
    let crashed = TurnOut::failed("crashed");
    for (role, kind) in [
        (ROLE, "said"),
        ("designer", "assign"),
        ("architect", "distil"),
    ] {
        let turn = |id: &str| {
            json!({"id":id,"notes":["note"],
                "start":{"role":role,"seat":seat,"notes":[{"id":"note","kind":kind}]},
                "notice":{"note":"note","seat":seat,"kind":format!("note.{kind}"),
                    "sender":"owner","state":"taken"}})
        };
        let mut doc = json!({"asks":[later]});
        give_back(&mut doc, &turn("one"), std::slice::from_ref(&ask));
        assert_eq!(doc["asks"], json!([ask, later]), "{role}");
        let row = owed(&doc, "note").unwrap().clone();
        assert_eq!(row["notes"].is_array(), kind == "distil", "{role}");
        assert_eq!(
            (&row["turn"], &row[UNSTARTED]),
            (&json!("one"), &json!(true))
        );

        // Neither does the next one: the note's end is still by the first.
        assert!(pay(&mut doc, "note"));
        let mut next = turn("two");
        next["again"] = row.clone();
        give_back(&mut doc, &next, std::slice::from_ref(&ask));
        assert_eq!(owed(&doc, "note"), Some(&row), "{role}");
        assert_eq!(list(&doc, "asks").len(), 2, "{role}");

        // One that ran and died has another try, by the turn that the note's end names.
        next["id"] = json!("three");
        let mut left = json!({});
        if let Some(row) = gather::died(&next, &crashed) {
            owe(&mut left, row);
        }
        if let Some(Died::Again(row)) = died(&left, &next, &crashed).unwrap() {
            owe(&mut left, row);
        }
        let again = owed(&left, "note");
        assert_eq!(again.is_some(), role != "designer", "{role}");
        let Some(again) = again.cloned() else {
            continue;
        };
        assert_eq!(again["turn"], "one");
        assert!(again.get(UNSTARTED).is_none());
        // That try was not used where a stop came before it ran.
        next["again"] = again.clone();
        let mut left = json!({});
        give_back(&mut left, &next, &[]);
        assert_eq!(owed(&left, "note"), Some(&again), "{role}");
        assert!(second(&next), "{role}");
    }
    // Its words can still be refused: then it runs again by the first turn too.
    let mut next = json!({"id":"two","notes":["note"],"spoke":["event"],
        "again":{"note":"note","turn":"one",(UNSTARTED):true},
        "start":{"role":ROLE,"seat":seat},
        "notice":{"note":"note","seat":seat,"kind":"note.said","sender":"owner","state":"taken"}});
    let drafts = json!({"events":[{"id":"event"}]});
    let Some(Died::Unsure(mut row)) = died(&drafts, &next, &crashed).unwrap() else {
        panic!("decided")
    };
    row["events"] = json!([]);
    next = json!({"undecided":[row]});
    resolve(&mut next);
    assert_eq!(next["again"], json!([{"note":"note","turn":"one"}]));
}

#[test]
fn a_session_is_noted_once_until_it_is_forgotten() {
    let binding = json!({"index":0,"host":"one","account":"a","runtime":"claude","model":"m"});
    let mut doc = json!({});
    leaves(&mut doc, &binding);
    leaves(&mut doc, &binding);
    let session = json!({"host":"one","account":"a","runtime":"claude"});
    assert_eq!(doc["sessions"], json!([session]));
}
