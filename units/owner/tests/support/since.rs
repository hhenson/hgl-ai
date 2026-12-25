//! `hgl-ai thread since`, on the hub in memory.

use std::{ffi::OsStr, net::Ipv4Addr};

use hgl_ai_kit::{command::Done, hub::relay::RELAY_ENV};
use hgl_ai_owner::since::{Start, since};
use tokio::{
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
};

use super::*;

/// What the bridge takes at the same time of one turn (`MAX_IN_FLIGHT` of its
/// `note_send.rs`).
const RELAYED: usize = 8;

/// The relay at `to` behind the bridge's bound: a connection past it is closed with no answer.
async fn bounded(to: String) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let task = tokio::spawn(async move {
        let mut open = JoinSet::new();
        while let Ok((mut from, _)) = listener.accept().await {
            while open.try_join_next().is_some() {}
            if open.len() < RELAYED {
                let to = to.clone();
                open.spawn(async move {
                    let mut to = TcpStream::connect(to).await.unwrap();
                    drop(tokio::io::copy_bidirectional(&mut from, &mut to).await);
                });
            }
        }
    });
    (address, task)
}

fn lines(done: &Done) -> Vec<&str> {
    let all = done.value["lines"].as_array().unwrap().iter();
    all.map(|l| l.as_str().unwrap()).collect()
}

impl Fleet {
    fn stamp(&self) -> String {
        hgl_ai_kit::clock::utc_stamp(self.clock.now())
    }

    /// The operator's list, a minute after what was before it.
    async fn since(&self, start: Start, most: usize) -> Done {
        self.clock.advance(Duration::minutes(1));
        let hub = self.bus.connect("operator");
        since(&hub, &start, most, None).await.unwrap()
    }

    /// The list after `last`.
    async fn next(&self, last: &Done) -> Done {
        let given = serde_json::from_value(last.value["next"].clone()).unwrap();
        self.since(Start::After(given), 20).await
    }
}

#[tokio::test]
async fn one_of_each_kind_and_then_nothing() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let first = fleet.since(Start::Back, 20).await;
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

/// The time of a change is when the rule was set. The unit can write it down after a list.
#[tokio::test]
async fn what_is_recorded_late_is_in_the_next_list() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    let c = fleet.said("r-1", start("Cadence")).await;
    let mut changed = rule(&c, json!(["fleet.x"]));
    changed["stamp"] = json!(fleet.stamp());
    let first = fleet.since(Start::Back, 20).await;
    assert_eq!(lines(&first).len(), 1);
    fleet.rule_changed(&mut up, "rules-1", changed).await;
    let next = fleet.next(&first).await;
    let change = format!("change {c}/rules-1, ");
    let told = |done: &Done| lines(done).iter().any(|l| l.starts_with(&change));
    assert!(told(&next), "{}", next.text);
    assert_eq!(fleet.next(&next).await.text, "");
}

/// It is told once, and what is new in it comes when it can be read.
#[tokio::test]
async fn a_thread_that_cannot_be_read_is_named() {
    let fleet = Fleet::new().await;
    let up = fleet.start().await;
    let c = fleet.said("r-1", start("Cadence")).await;
    up.stop().await.unwrap();
    let first = fleet.since(Start::Back, 20).await;
    let hub = fleet.owner();
    let name = format!("doc.owner.thread.{c}");
    let write = async |value: Value| {
        let there = hub.doc_get(&name).await.unwrap().unwrap().revision;
        hub.doc_update(&name, value, there).await.unwrap();
    };
    let mut whole = fleet.thread(&c).await;
    write(json!({ "id": c })).await;
    let bad = fleet.next(&first).await;
    assert_eq!(lines(&bad).len(), 1);
    let line = lines(&bad)[0];
    assert!(
        line.starts_with("threads that cannot be read: 1, the first: ") && line.contains(&c),
        "{line}"
    );
    assert_eq!(bad.value["unreadable"].as_array().unwrap().len(), 1);
    let still = fleet.next(&bad).await;
    assert_eq!(still.text, "");
    let mut second = whole["messages"][0].clone();
    second["id"] = json!("r-2");
    whole["messages"].as_array_mut().unwrap().push(second);
    write(whole).await;
    let done = fleet.next(&still).await;
    let new = format!("thread {c}, open, messages: 1, ");
    assert!(lines(&done)[0].starts_with(&new), "{}", done.text);
}

/// The session knows what was said in it. A decision there is one for the other sessions.
#[tokio::test]
async fn the_terminals_own_words_are_not_the_chats() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let words = record("2026-12-23", "owner", "Land it.");
    let day = fleet.recorded("w-1", words).await;
    let none = fleet.since(Start::Back, 20).await;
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
        // The list names a record that its contract refuses.
        let kind = match act {
            "priority" => "req.forge.write",
            _ => "req.rules.set",
        };
        json!({ "id": id, "at": fleet.stamp(), "act": act, "state": state,
            "sentence": "demo may have 6.", "request": { "kind": kind,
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
    let first = fleet.since(Start::Back, 1).await;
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
    // One that the bound leaves out is named.
    write(json!([
        card("p-4", "rule", "waiting"),
        card("p-5", "way", "waiting")
    ]))
    .await;
    let cut = fleet.since(Start::Back, 1).await;
    let rest = "2 more, 1 of them open cards on a rule: hgl-ai thread since ";
    assert!(cut.value["rest"].as_str().unwrap().starts_with(rest));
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
    let done = fleet.since(Start::At(from), 2).await;
    let newest = [&all[4], &all[3]];
    for (line, id) in lines(&done).into_iter().zip(newest) {
        assert!(line.starts_with(&format!("thread {id}, ")), "{line}");
    }
    assert_eq!((lines(&done).len(), &done.value["more"]), (2, &json!(3)));
    // From the oldest that was left out.
    let created = fleet.thread(&all[0]).await["created_at"].clone();
    let oldest = created.as_str().unwrap();
    let last = format!("\n3 more: hgl-ai thread since {oldest} --limit 5\n");
    assert!(done.text.ends_with(&last), "{}", done.text);
    let whole = fleet.since(Start::At(oldest.into()), 5).await;
    assert_eq!((lines(&whole).len(), &whole.value["more"]), (5, &json!(0)));
}

/// In a control seat's turn each read is a connection to the relay.
#[tokio::test]
async fn a_turns_relay_reads_more_threads_than_it_takes_at_once() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    for n in 0..3 * RELAYED {
        fleet.said(&format!("r-{n}"), start("Cadence")).await;
    }
    let bridge = Arc::new(fleet.bus.connect("bridge.host-a"));
    let relay = PlayedRelay::serve(bridge, "seat-ctl", "controller", &[]).await;
    let relay = relay.unwrap();
    let mut env = relay.env();
    let address = env.get_mut(OsStr::new(RELAY_ENV)).unwrap();
    let (front, task) = bounded(address.to_str().unwrap().to_owned()).await;
    *address = front.into();
    let hub = RelayHub::of(&env, Arc::new(fleet.clock.clone()));
    let hub = hub.unwrap().unwrap();
    let list = command::parse(&["list"]).unwrap();
    let list = command::read(&hub, &list, None).await.unwrap();
    assert_eq!(list.value["threads"].as_array().unwrap().len(), 3 * RELAYED);
    let done = since(&hub, &Start::Back, 100, None).await.unwrap();
    assert_eq!(lines(&done).len(), 3 * RELAYED);
    task.abort();
}

#[test]
fn the_command_takes_one_start() {
    let at = "20261224T090000Z";
    let parse = |args: &[&str]| command::parse(args);
    let is = |start: Start, limit| command::Cmd::Since { start, limit };
    assert_eq!(parse(&["thread", "since"]).unwrap(), is(Start::Back, None));
    let one = is(Start::At(at.into()), Some(7));
    assert_eq!(parse(&["since", at, "--limit", "7"]).unwrap(), one);
    let file = tempfile::NamedTempFile::new().unwrap();
    let path = file.path().to_str().unwrap();
    let after = ["since", "--after-file", path];
    let given = json!({ "at": at, "threads": {}, "unreadable": [] });
    std::fs::write(path, given.to_string()).unwrap();
    let start = Start::After(serde_json::from_value(given.clone()).unwrap());
    assert_eq!(parse(&after).unwrap(), is(start, None));
    // More than a request can be, and more than `next` can be.
    let padded = |n: usize| given.to_string() + &" ".repeat(n);
    std::fs::write(path, padded(2 << 20)).unwrap();
    assert!(matches!(
        parse(&after).unwrap(),
        command::Cmd::Since {
            start: Start::After(_),
            ..
        }
    ));
    std::fs::write(path, padded(3 << 20)).unwrap();
    assert_eq!(parse(&after).unwrap(), is(Start::Back, None));
    // Of another version.
    std::fs::write(path, "{}").unwrap();
    assert_eq!(parse(&after).unwrap(), is(Start::Back, None));
    for bad in [
        &["since", "yesterday"][..],
        &["since", at, at],
        &["since", ""],
        &["since", "--limit", "0"],
        &["since", at, "--after-file", path],
    ] {
        assert!(parse(bad).is_err(), "{bad:?}");
    }
}
