//! `req.owner.find` and its commands, on the hub in memory.

use std::collections::BTreeSet;

use hgl_ai_owner::{
    find::{Bounds, find, printed},
    index::{Index, Noted},
    schema,
};

use super::*;

const RESULT: &str = "find-result.v1";

fn minutes(n: i64) -> Duration {
    Duration::minutes(n)
}

/// A day's document, as unit state writes it.
fn day(day: &str, lines: Value) -> Value {
    json!({ "day": day, "folded": { "place": 1, "id": "evt-1" }, "lines": lines })
}

/// The ids of the threads of a result, its hits' ids, and the texts of its lines.
fn ids(v: &Value) -> Vec<&str> {
    let all = v["threads"].as_array().unwrap().iter();
    all.map(|t| t["id"].as_str().unwrap()).collect()
}

fn hits(v: &Value) -> Vec<(&str, &str)> {
    let all = v["threads"].as_array().unwrap().iter();
    let all = all.flat_map(|t| t["hits"].as_array().into_iter().flatten());
    all.map(|h| {
        let id = h["message"].as_str().or(h["decision"]["id"].as_str());
        (id.unwrap(), h["hit"].as_str().unwrap_or_default())
    })
    .collect()
}

fn lines(v: &Value) -> Vec<&str> {
    let all = v["days"].as_array().unwrap().iter();
    all.map(|l| l["text"].as_str().unwrap()).collect()
}

impl Fleet {
    async fn asks(&self, body: Value) -> Reply {
        let id = format!("f-{}", self.bus.stored().len());
        self.request("console", "req.owner.find", &id, body).await
    }

    /// The result of a search, which is as its contract has it.
    async fn finds(&self, body: Value) -> Value {
        let reply = self.asks(body.clone()).await;
        assert_eq!(reply.state, State::Done, "{body}: {reply:?}");
        let value = reply.value.unwrap();
        assert!(schema::accepts(RESULT, &value), "{body}: {value}");
        value
    }

    /// A conversation begun with `body`, a minute after what was before it.
    async fn begins(&self, id: &str, title: &str, body: &str) -> String {
        self.clock.advance(minutes(1));
        let start = json!({ "type": "start", "user": "slack:U0123", "title": title,
            "body": body });
        self.said(id, start).await
    }

    async fn says(&self, id: &str, thread: &str, body: &str) {
        self.clock.advance(minutes(1));
        self.said(id, say(thread, body)).await;
    }

    async fn writes_day(&self, name: &str, doc: Value) {
        let state = self.bus.connect("state");
        let name = format!("doc.state.day.{name}");
        state.doc_create(&name, doc).await.unwrap();
    }

    fn now(&self) -> String {
        hgl_ai_kit::clock::utc_stamp(self.clock.now())
    }

    /// Every page of the search `body`, `limit` rows each: the rows by their ids.
    async fn pages(&self, body: &Value, limit: u64) -> Vec<Vec<String>> {
        let (mut all, mut body) = (Vec::new(), body.clone());
        body["limit"] = json!(limit);
        loop {
            let v = self.finds(body.clone()).await;
            all.push(ids(&v).into_iter().map(String::from).collect());
            match v["next"].as_str() {
                Some(next) => body["after"] = json!(next),
                None => return all,
            }
        }
    }
}

#[tokio::test]
async fn every_word_is_in_the_thread() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let zones = fleet
        .begins("r-1", "Times", "Use zoned_datetime. The café is open.")
        .await;
    fleet
        .says(
            "r-2",
            &zones,
            "Weekly is too much.\nEvery two weeks, please.",
        )
        .await;
    // Right after the write, at each of these.
    let v = fleet.finds(json!({ "words": "zone" })).await;
    assert_eq!(
        (ids(&v), hits(&v)),
        (vec![zones.as_str()], vec![("r-1", "zone")])
    );
    let v = fleet
        .finds(json!({ "words": "WEEKS \"cafe is\" times" }))
        .await;
    assert_eq!(hits(&v), [("r-1", "café is"), ("r-2", "weeks")]);
    let hit = &v["threads"][0]["hits"][1];
    assert_eq!(
        (&hit["before"], &hit["after"]),
        (&json!("Every two "), &json!(", please."))
    );
    // One word is not there, or the phrase is not.
    for words in ["zone wording", "\"weeks two\""] {
        assert_eq!(ids(&fleet.finds(json!({ "words": words })).await), [""; 0]);
    }
    // The title or the question alone: a row with no hits.
    for words in ["drain", "\"keep the wording\"", Q, "demo#12"] {
        let v = fleet.finds(json!({ "words": words })).await;
        assert_eq!((ids(&v), hits(&v)), (vec![Q], vec![]), "{words}");
    }
    // The answer, by its message and by the decision that it makes.
    fleet.said("r-3", accept(Q)).await;
    let v = fleet.finds(json!({ "words": "\"change it\"" })).await;
    let found = hits(&v);
    assert_eq!((found[0], found[1].1), (("r-3", "Change it"), "Change it"));
    // A decision is not told twice, by its own message too.
    let decision = fleet
        .decides("r-4", decide(&zones, "Ship on Fridays."))
        .await;
    let v = fleet.finds(json!({ "words": "fridays" })).await;
    assert_eq!(hits(&v), [(decision.as_str(), "Fridays")]);
    let none = fleet.asks(json!({ "words": "\"\"" })).await;
    assert!(refusal(&none).contains("no word"));
}

#[tokio::test]
async fn filters_combine() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let began = fleet.now();
    let a = fleet.begins("r-1", "One", "The cadence.").await;
    let between = fleet.now();
    let b = fleet.begins("r-2", "Two", "The cadence too.").await;
    let hub = fleet.bus.connect("operator");
    let relay = relayed(say(&b, "From the terminal."));
    let until = hub.clock().now() + minutes(60);
    let sent = hub
        .request(Draft::new("req.owner.answer", relay), until)
        .await;
    sent.unwrap();
    fleet
        .rule_changed(&mut up, "rules-1", rule(&a, json!(["fleet.x"])))
        .await;
    fleet.clock.advance(minutes(1));
    fleet.says("r-3", &a, "Said later.").await;

    let found = async |body: Value| {
        let v = fleet.finds(body).await;
        ids(&v).into_iter().map(String::from).collect::<Vec<_>>()
    };
    // No field at all: the list by time, the newest first.
    assert_eq!(found(json!({})).await, [a.as_str(), &b, Q]);
    // A thread stands at each time at which something was said in it, not at its last.
    assert_eq!(found(json!({ "to": between })).await, [Q]);
    let from = json!({ "from": between, "words": "cadence" });
    assert_eq!(found(from).await, [a.as_str(), &b]);
    let both = json!({ "from": began, "to": fleet.now(), "words": "one" });
    assert_eq!(found(both).await, [a.as_str()]);
    assert_eq!(found(json!({ "projects": ["demo", "other"] })).await, [Q]);
    assert_eq!(found(json!({ "projects": ["other"] })).await, [""; 0]);
    assert_eq!(
        found(json!({ "changes": ["rule", "land"] })).await,
        [a.as_str()]
    );
    assert_eq!(found(json!({ "changes": ["land"] })).await, [""; 0]);
    assert_eq!(found(json!({ "via": "terminal" })).await, [b.as_str()]);
    let two = json!({ "via": "page", "changes": ["rule"], "words": "later" });
    assert_eq!(found(two).await, [a.as_str()]);
    let two = json!({ "via": "terminal", "changes": ["rule"] });
    assert_eq!(found(two).await, [""; 0]);
}

#[tokio::test]
async fn a_row_for_each_decision() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let c = fleet.begins("r-1", "Cadence", "How often?").await;
    let mut made = Vec::new();
    for (n, line) in ["Weekly.", "On Fridays.", "By hand."].iter().enumerate() {
        fleet.clock.advance(minutes(1));
        made.push(fleet.decides(&format!("d-{n}"), decide(&c, line)).await);
    }
    fleet.decides("s-1", strike(&c, &made[2])).await;
    let other = fleet.begins("r-2", "Again", "Too often.").await;
    let mut newer = decide(&other, "Every two weeks.");
    newer["replaces"] = json!({ "thread": c, "id": made[0] });
    newer["issue"] = json!("demo#7");
    let newer = fleet.decides("d-9", newer).await;

    let v = fleet.finds(json!({ "decided": true })).await;
    assert_eq!(ids(&v), [other.as_str(), &c, &c]);
    assert_eq!(
        hits(&v),
        [
            (newer.as_str(), ""),
            (made[1].as_str(), ""),
            (made[0].as_str(), "")
        ]
    );
    let old = &v["threads"][2]["hits"][0]["decision"];
    assert_eq!(old["replaced_by"], json!({ "thread": other, "id": newer }));
    let v = fleet
        .finds(json!({ "decided": true, "words": "week" }))
        .await;
    assert_eq!(
        hits(&v),
        [(newer.as_str(), "week"), (made[0].as_str(), "Week")]
    );
    let v = fleet
        .finds(json!({ "decided": true, "projects": ["demo"] }))
        .await;
    assert_eq!(hits(&v), [(newer.as_str(), "")]);
    // One row at a time, with two of one thread among them.
    let body = json!({ "decided": true });
    let pages = fleet.pages(&body, 1).await;
    assert_eq!(pages.concat(), [other.as_str(), &c, &c]);
}

#[tokio::test]
async fn the_lines_of_the_day_stand_among_the_threads() {
    let fleet = Fleet::new().await;
    let start = fleet.now();
    fleet.clock.advance(minutes(10));
    let landed = fleet.now();
    let date = format!("{}-{}-{}", &landed[..4], &landed[4..6], &landed[6..8]);
    let rolled = {
        fleet.clock.advance(minutes(10));
        fleet.now()
    };
    let doc = day(
        &date,
        json!([
            { "at": landed, "kind": "landing", "text": "A build names its step.", "repo": "demo",
              "issue": 12, "pr": 40 },
            { "at": rolled, "kind": "deploy", "text": "tester rolled.", "unit": "tester",
              "version": "a1", "hosts": ["host-a"] },
        ]),
    );
    fleet.writes_day(&date, doc).await;
    fleet.writes_day("2026-01-01", json!({ "day": "no" })).await;
    let _up = fleet.start().await;
    let c = fleet.begins("r-1", "Steps", "Which step?").await;

    let v = fleet.finds(json!({})).await;
    assert_eq!(lines(&v), ["tester rolled.", "A build names its step."]);
    assert_eq!(
        (ids(&v), &v["days"][0]["day"]),
        (vec![c.as_str()], &json!(date))
    );
    let v = fleet.finds(json!({ "words": "step" })).await;
    assert_eq!(
        (ids(&v).len(), lines(&v)),
        (1, vec!["A build names its step."])
    );
    for body in [
        json!({ "words": "demo#40" }),
        json!({ "projects": ["demo"] }),
        json!({ "from": start, "to": rolled }),
    ] {
        let v = fleet.finds(body.clone()).await;
        assert_eq!((ids(&v).len(), lines(&v).len()), (0, 1), "{body}");
    }
    for body in [
        json!({ "decided": true }),
        json!({ "changes": ["land"] }),
        json!({ "via": "page" }),
    ] {
        assert_eq!(lines(&fleet.finds(body.clone()).await), [""; 0], "{body}");
    }
    // The rows nearest to a time, and they too the newest first.
    let near = json!({ "around": landed, "limit": 2 });
    let v = fleet.finds(near.clone()).await;
    assert_eq!(
        (ids(&v).len(), lines(&v)),
        (0, vec!["tester rolled.", "A build names its step."])
    );
    let mut rest = near;
    rest["after"] = v["next"].clone();
    let v = fleet.finds(rest).await;
    assert_eq!((ids(&v), lines(&v).len()), (vec![c.as_str()], 0));
    assert!(v["next"].is_null());

    let v = fleet.finds(json!({})).await;
    let text = printed(&v, None);
    let first = text.lines().map(|l| l.split('\t').nth(1).unwrap());
    assert_eq!(
        first.collect::<Vec<_>>(),
        [
            c.as_str(),
            "deploy: tester rolled.",
            "landing: A build names its step."
        ]
    );
    let (level, detail) = fleet.check("h-1", "texts").await;
    assert_eq!(level, Level::Warn);
    assert!(
        detail.contains("1 threads and 2 lines of 1 days"),
        "{detail}"
    );
    assert!(detail.contains("first 2026-01-01"), "{detail}");
}

/// A day that unit state writes, changes or takes away while the unit runs.
#[tokio::test]
async fn the_days_are_followed() {
    let fleet = Fleet::new().await;
    let (hub, live) = (fleet.owner(), Live::default());
    let index = Index::new(fleet.clock.now());
    let state = fleet.bus.connect("state");
    let name = "doc.state.day.2026-12-22";
    let line = |text: &str| json!([{ "at": "20261222T090000Z", "kind": "rule", "text": text }]);
    let bounds = Tuning::default().found();
    let found = || {
        let v = find(&index.held(), &index.boot, &json!({}), &bounds).unwrap();
        lines(&v).into_iter().map(String::from).collect::<Vec<_>>()
    };
    let writes = async {
        let first = day("2026-12-22", line("one"));
        let r = state.doc_create(name, first).await.unwrap();
        index.days_read(1).await;
        assert_eq!(found(), ["one"]);
        let second = day("2026-12-22", line("two"));
        let r = state.doc_update(name, second, r).await.unwrap();
        index.days_read(2).await;
        assert_eq!(found(), ["two"]);
        state.doc_delete(name, r).await.unwrap();
        index.days_read(3).await;
        assert_eq!(found(), [""; 0]);
    };
    tokio::select! {
        biased;
        () = index.follow_days(hub.as_ref(), &live) => unreachable!(),
        () = writes => {}
    }
}

#[tokio::test]
async fn the_messages_around_a_place() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let c = fleet.begins("r-0", "Long", "message 0").await;
    let long = format!("{} END", "w".repeat(20 << 10));
    fleet.said("r-1", say(&c, &long)).await;
    for n in 2..70 {
        fleet
            .said(&format!("r-{n}"), say(&c, &format!("message {n}!")))
            .await;
    }
    assert_eq!(fleet.thread(&c).await["older"], 20);
    // One that the record left out is found, and opened with those around it.
    let v = fleet.finds(json!({ "words": "\"message 3!\"" })).await;
    assert_eq!(hits(&v), [("r-3", "message 3!")]);
    let place = json!({ "thread": c, "message": "r-3", "before": 2, "after": 1 });
    let v = fleet.finds(place).await;
    let texts = v["messages"].as_array().unwrap().iter();
    let texts: Vec<_> = texts.map(|m| m["body"].as_str().unwrap()).collect();
    assert_eq!(
        texts,
        [long.as_str(), "message 2!", "message 3!", "message 4!"]
    );
    assert_eq!((&v["older"], &v["newer"]), (&json!(1), &json!(65)));
    let text = printed(&v, None);
    assert!(text.starts_with(&format!("(1 older: hgl-ai thread show {c} --at r-1)")));
    assert!(text.ends_with(&format!("(65 newer: hgl-ai thread show {c} --at r-4)\n")));
    // By default, and at most, the setting's number on each side.
    for more in [json!({}), json!({ "before": 500, "after": 500 })] {
        let mut place = json!({ "thread": c, "message": "r-40" });
        place
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        let v = fleet.finds(place).await;
        assert_eq!(v["messages"].as_array().unwrap().len(), 41);
        assert_eq!((&v["older"], &v["newer"]), (&json!(20), &json!(9)));
    }
    for (thread, message) in [(c.as_str(), "r-99"), ("c-ffffffff", "r-1")] {
        let none = json!({ "thread": thread, "message": message });
        assert!(refusal(&fleet.asks(none).await).starts_with("no "));
    }
}

/// A message from before the messages had ids gets the same one always, wherever it is.
#[tokio::test]
async fn a_message_with_no_id_gets_one() {
    let fleet = Fleet::new().await;
    let up = fleet.start().await;
    let c = fleet.begins("r-0", "Old", "first").await;
    fleet.said("r-1", say(&c, "second")).await;
    up.stop().await.unwrap();
    let name = format!("doc.owner.thread.{c}");
    let doc = fleet.owner().doc_get(&name).await.unwrap().unwrap();
    let mut old = doc.value;
    for m in old["messages"].as_array_mut().unwrap() {
        m.as_object_mut().unwrap().remove("id");
    }
    let hub = fleet.owner();
    hub.doc_update(&name, old, doc.revision).await.unwrap();
    let _up = fleet.start().await;
    let made = async || {
        let v = fleet.finds(json!({ "words": "first" })).await;
        let first = hits(&v)[0].0.to_owned();
        let v = fleet.finds(json!({ "words": "second" })).await;
        [first, hits(&v)[0].0.to_owned()]
    };
    let ids = made().await;
    assert_ne!(ids[0], ids[1]);
    // The record drops the first, and then the second too.
    for n in 2..52 {
        let later = say(&c, &format!("later {n}"));
        fleet.said(&format!("r-{n}"), later).await;
        assert_eq!(made().await, ids, "{n}");
    }
    assert_eq!(fleet.thread(&c).await["older"], 2);
    let place = json!({ "thread": c, "message": ids[0], "after": 2 });
    let v = fleet.finds(place).await;
    assert_eq!(v["messages"][0]["body"], "first");
    assert_eq!(
        (&v["older"], &v["messages"][2]["id"]),
        (&json!(0), &json!("r-2"))
    );
}

/// Between two pages the threads change: none is given twice, and none is passed over.
#[tokio::test]
async fn a_search_goes_on_while_threads_change() {
    let fleet = Fleet::new().await;
    let up = fleet.start().await;
    let mut all = Vec::new();
    for n in 0..6 {
        all.push(fleet.begins(&format!("r-{n}"), "Cadence", "Weekly?").await);
    }
    all.reverse();
    let body = json!({ "words": "weekly" });
    assert_eq!(fleet.pages(&body, 4).await, [&all[..4], &all[4..]]);
    let ask = |after: &Value| {
        let mut body = json!({ "words": "weekly", "limit": 2 });
        body["after"] = after.clone();
        body
    };
    let first = fleet.finds(json!({ "words": "weekly", "limit": 2 })).await;
    assert_eq!(ids(&first), all[..2]);
    // One that is still to come, one that was given and a new one: with no time gone by,
    // and later.
    fleet.said("s-1", say(&all[3], "A word more.")).await;
    fleet.said("s-2", say(&all[0], "And one.")).await;
    let second = fleet.finds(ask(&first["next"])).await;
    assert_eq!(ids(&second), all[2..4]);
    fleet.says("s-3", &all[5], "Later.").await;
    fleet.begins("r-9", "Cadence", "Weekly again?").await;
    let third = fleet.finds(ask(&second["next"])).await;
    assert_eq!(ids(&third), all[4..]);
    assert!(third["next"].is_null());
    // A new search has them as they are now.
    let now = fleet.finds(json!({ "words": "weekly" })).await;
    assert_eq!((ids(&now).len(), ids(&now)[1]), (7, all[5].as_str()));

    let mut other = ask(&first["next"]);
    other["words"] = json!("cadence");
    assert!(refusal(&fleet.asks(other).await).contains("other fields"));
    up.stop().await.unwrap();
    let _up = fleet.start().await;
    let late = fleet.asks(ask(&first["next"])).await;
    assert!(refusal(&late).contains("search anew"));
}

/// What does not fit in one answer comes with the next, and a place gives what fits.
#[tokio::test]
async fn an_answer_is_bounded() {
    let fleet = Fleet::new().await;
    let up = fleet.start().await;
    let c = fleet.begins("r-0", "Long", "word").await;
    for n in 1..9 {
        let text = format!("A word {n}. {}", "x".repeat(300));
        fleet.said(&format!("r-{n}"), say(&c, &text)).await;
    }
    for n in 0..5 {
        fleet.begins(&format!("s-{n}"), "More", "word").await;
    }
    up.stop().await.unwrap();
    let hub = fleet.owner();
    let index = Index::new(fleet.clock.now());
    index.load(hub.as_ref()).await.unwrap();
    let bounds = Bounds {
        rows: 100,
        hits: 3,
        side: 5,
        around: 100,
        size: 1200,
    };
    let ask = |body: &Value| find(&index.held(), &index.boot, body, &bounds).unwrap();
    let mut body = json!({ "words": "word" });
    let (mut seen, mut pages) = (BTreeSet::new(), 0);
    loop {
        let v = ask(&body);
        assert!(v.to_string().len() < 1500 && schema::accepts(RESULT, &v));
        assert!(ids(&v).into_iter().all(|id| seen.insert(id.to_owned())));
        for t in v["threads"].as_array().unwrap() {
            let hits = t["hits"].as_array().unwrap();
            assert!(hits.len() <= 3 && hits.iter().all(|h| h["hit"] == "word"));
        }
        pages += 1;
        match &v["next"] {
            Value::Null => break,
            next => body["after"] = next.clone(),
        }
    }
    assert!(pages > 1 && seen.len() == 6);
    // One thread with more hits than an answer holds: its row has those that fit.
    let many = Bounds {
        hits: 100,
        size: 600,
        ..bounds
    };
    let one = json!({ "words": "word long" });
    let v = find(&index.held(), &index.boot, &one, &many).unwrap();
    assert!(v.to_string().len() < 900 && schema::accepts(RESULT, &v));
    assert_eq!(ids(&v), [c.as_str()]);
    let found = hits(&v);
    assert!((1..9).contains(&found.len()), "{found:?}");
    assert_eq!(found.last().unwrap().0, "r-8", "the newest are kept");
    let v = ask(&json!({ "thread": c, "message": "r-4" }));
    let given = v["messages"].as_array().unwrap();
    assert!(v.to_string().len() < 1500 && given.iter().any(|m| m["id"] == "r-4"));
    let left = v["older"].as_u64().unwrap() + v["newer"].as_u64().unwrap();
    assert_eq!(given.len() as u64 + left, 9);
    let small = Bounds {
        size: 100,
        ..bounds
    };
    let huge = json!({ "thread": c, "message": "r-4" });
    let why = find(&index.held(), &index.boot, &huge, &small).unwrap_err();
    assert!(why.0.contains("does not fit"));
}

/// A row whose own fields are larger than an answer is cut, and the search goes on after it.
#[tokio::test]
async fn a_row_larger_than_an_answer_is_cut() {
    let fleet = Fleet::new().await;
    let up = fleet.start().await;
    let small = fleet.begins("r-0", "Small", "word").await;
    let large = fleet.begins("r-1", "Large", "word").await;
    up.stop().await.unwrap();
    let hub = fleet.owner();
    let name = format!("doc.owner.thread.{large}");
    let doc = hub.doc_get(&name).await.unwrap().unwrap();
    let mut t = doc.value;
    let repos: Vec<_> = (0..10_500).map(|n| format!("{n:0>100}")).collect();
    t["projects"] = json!(repos);
    t["decisions"] = json!([{ "id": "dec-1", "at": t["created_at"], "line": "A word.",
        "by": "s".repeat(MAX_MESSAGE_BYTES) }]);
    hub.doc_update(&name, t, doc.revision).await.unwrap();
    let index = Index::new(fleet.clock.now());
    index.load(hub.as_ref()).await.unwrap();
    let bounds = Tuning::default().found();
    let ask = |body: &Value| {
        let v = find(&index.held(), &index.boot, body, &bounds).unwrap();
        assert!(v.to_string().len() < bounds.size + 300);
        assert!(schema::accepts(RESULT, &v));
        v
    };
    let mut body = json!({ "words": "word", "limit": 1 });
    let v = ask(&body);
    assert_eq!(
        (ids(&v), hits(&v)),
        (vec![large.as_str()], vec![("r-1", "word")])
    );
    assert!(!v["threads"][0]["projects"].as_array().unwrap().is_empty());
    body["after"] = v["next"].clone();
    assert_eq!(ids(&ask(&body)), [small.as_str()]);
    let v = ask(&json!({ "decided": true }));
    assert_eq!(
        (ids(&v), hits(&v)),
        (vec![large.as_str()], vec![("dec-1", "")])
    );
}

/// A decision is whole where its row fits in an answer, however much of it that takes.
#[tokio::test]
async fn a_large_decision_is_whole() {
    let fleet = Fleet::new().await;
    let up = fleet.start().await;
    let c = fleet.begins("r-0", "One", "word").await;
    up.stop().await.unwrap();
    let hub = fleet.owner();
    let name = format!("doc.owner.thread.{c}");
    let doc = hub.doc_get(&name).await.unwrap().unwrap();
    let mut t = doc.value;
    let by = "s".repeat(600 << 10);
    t["decisions"] = json!([{ "id": "dec-1", "at": t["created_at"], "line": "So.", "by": by }]);
    hub.doc_update(&name, t, doc.revision).await.unwrap();
    let index = Index::new(fleet.clock.now());
    index.load(hub.as_ref()).await.unwrap();
    let bounds = Tuning::default().found();
    let body = json!({ "decided": true });
    let v = find(&index.held(), &index.boot, &body, &bounds).unwrap();
    assert!(v["threads"][0]["hits"][0]["decision"]["by"] == json!(by));
}

/// A thread that was written and cannot be read again is not left out in silence.
#[tokio::test]
async fn a_written_thread_waits_until_it_is_read() {
    let fleet = Fleet::new().await;
    let up = fleet.start().await;
    let c = fleet.begins("r-0", "One", "before").await;
    up.stop().await.unwrap();
    let hub = fleet.owner();
    let index = Arc::new(Index::new(fleet.clock.now()));
    index.load(hub.as_ref()).await.unwrap();
    let noted = Noted {
        hub: hub.as_ref(),
        index: &index,
    };
    let name = format!("doc.owner.thread.{c}");
    let doc = noted.doc_get(&name).await.unwrap().unwrap();
    let mut value = doc.value;
    value["messages"][0]["body"] = json!("after");
    noted.doc_update(&name, value, doc.revision).await.unwrap();
    // Read by one who may not, as while the hub is away.
    let away = fleet.bus.connect("bridge.host-a");
    fleet.bus.reads("bridge", &["doc.rules.>".to_owned()]);
    index.catch_up(&away).await.unwrap_err();
    index.catch_up(&away).await.unwrap_err();
    index.catch_up(hub.as_ref()).await.unwrap();
    let bounds = Tuning::default().found();
    let v = find(
        &index.held(),
        &index.boot,
        &json!({ "words": "after" }),
        &bounds,
    );
    assert_eq!(ids(&v.unwrap()), [c.as_str()]);
}

#[tokio::test]
async fn the_slowest_search_is_told_once() {
    let fleet = Fleet::new().await;
    let index = Index::new(fleet.clock.now());
    let slow = Tuning::default().slow();
    let ms = std::time::Duration::from_millis;
    assert!(index.checks(slow)[0].detail.contains("no search"));
    for time in [ms(3), ms(20), ms(7)] {
        index.took(time);
    }
    let check = index.checks(slow)[0].clone();
    assert_eq!(check.level, Level::Ok);
    assert!(
        check.detail.contains("took 20 ms (a warning from 500 ms)"),
        "{}",
        check.detail
    );
    index.took(ms(500));
    assert_eq!(index.checks(slow)[0].level, Level::Warn);
    assert_eq!(index.checks(slow)[0].level, Level::Ok);
}

/// The commands, in a control seat's turn too: there they go by the turn's relay.
#[tokio::test]
async fn the_commands_search() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let c = fleet
        .begins("r-0", "Cadence", "Weekly\x1b[2J is too much.")
        .await;
    fleet.says("r-1", &c, "Every two weeks.").await;
    let bridge = fleet.bus.connect("bridge.host-a");
    let relay = PlayedRelay::serve(
        Arc::new(bridge),
        "seat-ctl",
        "controller",
        &[("req.owner.find", 1)],
    )
    .await;
    let relay = relay.unwrap();
    let relay = RelayHub::of(&relay.env(), Arc::new(fleet.clock.clone()));
    let relay = relay.unwrap().unwrap();
    let operator = fleet.bus.connect("operator");
    let hubs: [&dyn Hub; 2] = [&operator, &relay];
    for hub in hubs {
        let run = async |args: &[&str]| {
            let command::Cmd::Find(order) = command::parse(args).unwrap() else {
                panic!("{args:?}")
            };
            order
                .find(hub, Duration::hours(1), |v| printed(v, None))
                .await
        };
        let done = run(&["thread", "find", "two weeks", "cadence"])
            .await
            .unwrap();
        assert_eq!(ids(&done.value), [c.as_str()]);
        assert!(
            done.text.contains("r-1: Every [two weeks]."),
            "{}",
            done.text
        );
        let none = run(&["find", "nowhere"]).await.unwrap();
        assert_eq!(none.text, "nothing found\n");
        let done = run(&["show", &c, "--at", "r-0", "--after", "0"])
            .await
            .unwrap();
        assert!(
            done.text.contains("Weekly [2J is too much."),
            "{}",
            done.text
        );
        assert_eq!(done.value["newer"], 1);
        let none = run(&["show", &c, "--at", "r-9"]).await.unwrap_err();
        assert!(none.to_string().contains("no message r-9"), "{none}");
    }
}
