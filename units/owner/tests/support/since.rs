//! `hgl-ai thread since`, on the hub in memory.

use hgl_ai_kit::command::Done;
use hgl_ai_owner::since::since;

use super::*;

fn lines(done: &Done) -> Vec<&str> {
    let all = done.value["lines"].as_array().unwrap().iter();
    all.map(|l| l.as_str().unwrap()).collect()
}

impl Fleet {
    fn stamp(&self) -> String {
        hgl_ai_kit::clock::utc_stamp(self.clock.now())
    }

    /// The operator's list, a minute after what was before it.
    async fn since(&self, from: Option<&str>, most: usize) -> Done {
        self.clock.advance(Duration::minutes(1));
        let hub = self.bus.connect("operator");
        since(&hub, from, most).await.unwrap()
    }

    /// The list from the end of `last` on.
    async fn next(&self, last: &Done) -> Done {
        self.since(last.value["to"].as_str(), 20).await
    }
}

#[tokio::test]
async fn one_of_each_kind_and_then_nothing() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let first = fleet.since(None, 20).await;
    assert_eq!(lines(&first).len(), 1);
    let line = lines(&first)[0];
    assert!(
        line.starts_with(&format!("thread {Q}, new, open, ")),
        "{line}"
    );
    let none = fleet.next(&first).await;
    assert_eq!((lines(&none), none.text.as_str()), (vec![], ""));

    let c = fleet.said("r-1", start("Cadence\x1b[2J")).await;
    let d = fleet.decides("d-1", decide(&c, "Weekly.")).await;
    let mut changed = rule(&c, json!(["fleet.x"]));
    changed["stamp"] = json!(fleet.stamp());
    fleet.rule_changed(&mut up, "rules-1", changed).await;
    let done = fleet.next(&none).await;
    let all = lines(&done);
    assert_eq!(all.len(), 3, "{all:?}");
    assert!(all[0].starts_with(&format!("decision {c}/{d}, ")) && all[0].ends_with(": Weekly."));
    assert!(all[1].starts_with(&format!("change {c}/rules-1, ")));
    assert!(all[1].ends_with(": demo may have 6 (fleet.x, revision 45)"));
    assert!(all[2].starts_with(&format!(
        "thread {c}, new, open, messages: 2, the last from "
    )));
    assert!(all[2].ends_with(": Cadence [2J"));
    assert_eq!(done.text, all.join("\n") + "\n");

    // What becomes of the decision later.
    let line = json!({ "line": "Every two weeks." });
    fleet.decides("d-2", correct(&c, &d, line)).await;
    let done = fleet.next(&done).await;
    assert!(lines(&done)[0].ends_with(": Every two weeks."));
    fleet.decides("d-3", strike(&c, &d)).await;
    let done = fleet.next(&done).await;
    assert!(lines(&done)[0].ends_with("[struck]"));
    assert_eq!(lines(&done).len(), 2);
    assert_eq!(fleet.next(&done).await.text, "");
}

/// The session knows what was said in it. A decision there is one for the other sessions.
#[tokio::test]
async fn the_terminals_own_words_are_not_the_chats() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let words = record("2026-12-23", "owner", "Land it.");
    let day = fleet.recorded("w-1", words).await;
    let none = fleet.since(None, 20).await;
    assert_eq!(none.text, "");
    let d = fleet.decides("d-1", decide(&day, "It lands today.")).await;
    let done = fleet.next(&none).await;
    assert_eq!(lines(&done).len(), 1);
    assert!(lines(&done)[0].starts_with(&format!("decision {day}/{d}, ")));
}

/// A card on a rule stands in every list until it has its end.
#[tokio::test]
async fn an_open_card_on_a_rule_is_always_there() {
    let fleet = Fleet::new().await;
    let up = fleet.start().await;
    let c = fleet.said("r-1", start("Cadence")).await;
    up.stop().await.unwrap();
    let card = |id: &str, act: &str, state: &str| {
        json!({ "id": id, "at": fleet.stamp(), "act": act, "state": state,
            "sentence": "demo may have 6.", "request": { "kind": "req.rules.set",
                "body": { "key": "fleet.open_prs.demo", "value": 6, "reason": "asked" } } })
    };
    let hub = fleet.owner();
    let name = format!("doc.owner.thread.{c}");
    let write = async |cards: Value| {
        let doc = hub.doc_get(&name).await.unwrap().unwrap();
        let mut t = doc.value;
        t["proposals"] = cards;
        hub.doc_update(&name, t, doc.revision).await.unwrap();
    };
    let cards = json!([
        card("p-1", "rule", "declined"),
        card("p-2", "rule", "waiting"),
        card("p-3", "priority", "waiting"),
    ]);
    write(cards).await;
    let first = fleet.since(None, 1).await;
    let shown = |done: &Done| {
        let line = lines(done)[0].to_owned();
        assert!(line.starts_with(&format!("open card on a rule {c}/p-2, ")));
        assert!(
            line.ends_with(", fleet.open_prs.demo: demo may have 6."),
            "{line}"
        );
        lines(done).len()
    };
    // It comes before what the bound leaves out.
    assert_eq!((shown(&first), &first.value["more"]), (1, &json!(1)));
    let second = fleet.next(&first).await;
    assert_eq!(shown(&second), 1);
    write(json!([card("p-2", "rule", "done")])).await;
    assert_eq!(fleet.next(&second).await.text, "");
}

#[tokio::test]
async fn a_long_list_says_how_much_more_there_is() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let from = fleet.stamp();
    let mut all = Vec::new();
    for n in 0..5 {
        fleet.clock.advance(Duration::minutes(1));
        all.push(fleet.said(&format!("r-{n}"), start("Cadence")).await);
    }
    let done = fleet.since(Some(&from), 2).await;
    let newest = [&all[4], &all[3]];
    for (line, id) in lines(&done).into_iter().zip(newest) {
        assert!(line.starts_with(&format!("thread {id}, ")), "{line}");
    }
    assert_eq!((lines(&done).len(), &done.value["more"]), (2, &json!(3)));
    let last = format!("\n3 more: hgl-ai thread find --from {from}\n");
    assert!(done.text.ends_with(&last), "{}", done.text);
}

#[test]
fn the_command_takes_one_time() {
    let at = "20261224T090000Z";
    let parse = |args: &[&str]| command::parse(args);
    assert_eq!(
        parse(&["thread", "since"]).unwrap(),
        command::Cmd::Since(None)
    );
    let one = command::Cmd::Since(Some(at.into()));
    assert_eq!(parse(&["thread", "since", at]).unwrap(), one);
    for bad in [
        &["since", "yesterday"][..],
        &["since", at, at],
        &["since", ""],
    ] {
        assert!(parse(bad).is_err(), "{bad:?}");
    }
}
