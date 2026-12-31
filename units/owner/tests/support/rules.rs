//! The gate and the rules: a change goes out on the value that the card showed.

use std::collections::HashMap;

use futures::StreamExt as _;
use hgl_ai_kit::{Message, clock::utc_stamp, hub::memory::Stored};

use super::{
    gate::{Gate, leftovers, of, why},
    *,
};

const SET: &str = "req.rules.set";

pub(super) fn set(id: &str, key: &str, value: Value) -> Value {
    let act = if key.starts_with("ways") {
        "way"
    } else {
        "rule"
    };
    json!({ "id": id, "act": act, "sentence": "Change it.", "request": { "kind": SET,
        "body": { "key": key, "value": value, "reason": "The owner wants it." } } })
}

/// A hold as the model writes it, in the owner's name.
fn held(id: u64) -> Value {
    json!({ "id": id, "host": "host-a", "reason": "New disk.", "by": "owner",
        "at": "20261224T100000Z" })
}

/// Write `value` at `key`, as unit rules reads a key.
fn put(rules: &mut Value, key: &str, value: Value) {
    match key.splitn(3, '.').collect::<Vec<_>>()[..] {
        ["dispatch_hold", id] if value.is_null() => {
            let holds = rules["dispatch_hold"]["holds"].as_array_mut().unwrap();
            let id = id.parse::<u64>().ok();
            holds.retain(|hold| hold["id"].as_u64() != id);
        }
        ["dispatch_hold", _] => {
            let holds = &mut rules["dispatch_hold"];
            holds["next"] = json!(value["id"].as_u64().unwrap() + 1);
            holds["holds"].as_array_mut().unwrap().push(value);
        }
        [section, field, name] => rules[section][field][name] = value,
        [section, name] => rules[section][name] = value,
        _ => rules[key] = value,
    }
}

/// What unit rules does with a request (`units/rules/src/store.rs`): the tap, the revision,
/// the write, the event.
async fn answer(hub: &dyn Hub, m: &Message) -> Reply {
    let b = &m.body;
    let key = b["key"].as_str().unwrap();
    let mut rules = hub.doc_get(RULES).await.unwrap().unwrap();
    let host = |account: &Value| account["host"].clone();
    let kept = match key.split_once('.') {
        Some(("accounts", name)) => host(&b["value"]) != host(&rules.value["accounts"][name]),
        _ => key.starts_with("powers") || key == "review",
    };
    if kept && b["tapped"] != true {
        let mut reply = Reply::refused(format!("{key} needs a tap by the owner"));
        reply.value = Some(json!({ "needs": "tap" }));
        return reply;
    }
    let before = rules.value.clone();
    put(&mut rules.value, key, b["value"].clone());
    let there = rules.value == before;
    if b["if_revision"] != rules.revision.0 && !there {
        let stale = json!({ "expected": b["if_revision"], "current": rules.revision });
        return Reply::value(json!({ "state": "stale", "stale": stale }));
    }
    if there {
        return Reply::value(json!({ "state": "unchanged", "revision": rules.revision }));
    }
    let done = hub.doc_update(RULES, rules.value, rules.revision).await;
    let revision = done.unwrap();
    let event = json!({ "revision": revision, "keys": [key], "reason": b["reason"],
        "stamp": utc_stamp(hub.clock().now()), "by": b["by"], "request": m.env.id,
        "thread": b["thread"] });
    let draft = Draft::new("evt.rules.changed", event).id(format!("rules-rev-{revision}"));
    hub.publish(draft).await.unwrap();
    Reply::value(json!({ "state": "changed", "revision": revision }))
}

impl Gate {
    /// The rules let the deputy change them as `leave` says, where the owner asked.
    pub(super) async fn ruled(leave: &str) -> Self {
        let gate = Gate::new().await;
        let row = json!({ "asked": leave, "alone": "tap" });
        gate.fleet.table(json!({ "rule": row, "way": row })).await;
        for (key, value) in [
            ("tasks_in_hand", json!(6)),
            ("fleet", json!({ "open_prs": { "demo": 4 } })),
            ("dispatch_hold", json!({ "next": 7, "holds": [] })),
            ("ways", json!({})),
        ] {
            gate.changes(key, value).await;
        }
        gate
    }

    /// Another changes the rules, and names no thread.
    pub(super) async fn changes(&self, key: &str, value: Value) {
        let hub = self.fleet.bus.connect("rules");
        let mut rules = hub.doc_get(RULES).await.unwrap().unwrap().value;
        put(&mut rules, key, value);
        self.fleet.set_rules(rules).await;
    }

    /// Unit rules answers from here on, also what waits. It answers an id once: the hub gives a
    /// request that is settled to it again, and then its receipt says what was done.
    pub(super) fn rules(&self) {
        self.rules_to(|_| true);
    }

    /// The same, and the requests that `hears` does not take get no reply.
    pub(super) fn rules_to(&self, hears: impl Fn(&Message) -> bool + Send + 'static) {
        let hub = self.fleet.bus.connect("rules");
        let clock = self.fleet.clock.clone();
        tokio::spawn(async move {
            let mut asked = hub.requests("rules").await.unwrap();
            let mut receipts = HashMap::<String, Reply>::new();
            // NATS keeps the reply to a request for who asks again. The hub in memory does so only
            // until the request is settled, so a question whether a tap is needed never is.
            let mut open = HashMap::new();
            while let Some(Ok(d)) = asked.next().await {
                let m = d.message.clone().unwrap();
                if !hears(&m) {
                    d.ack().await.unwrap();
                    continue;
                }
                if open.contains_key(&m.env.id) {
                    open.insert(m.env.id.clone(), d);
                    continue;
                }
                let reply = match receipts.get(&m.env.id) {
                    Some(reply) => reply.clone().repeated(),
                    None => answer(&hub, &m).await,
                };
                // As unit rules, which keeps none of a refusal.
                if reply.state == State::Done {
                    receipts.insert(m.env.id.clone(), reply.clone());
                }
                hub.answer(&m, reply.body(&m.env.id)).await.unwrap();
                if m.env.id.ends_with("-untapped") {
                    // What is written next is later, as on a hub whose clock runs.
                    clock.advance(Duration::milliseconds(1));
                    open.insert(m.env.id.clone(), d);
                } else {
                    d.ack().await.unwrap();
                }
            }
        });
    }

    /// The owner's tap on a card that shows `now`.
    pub(super) async fn taps_on(&self, id: &str, proposal: &str, now: Value) -> Reply {
        let with = json!({ "session": "ses-1", "shown": now });
        self.taps("console", id, "accept", proposal, with).await
    }

    /// Once `n` requests that can change the rules are out.
    async fn asks(&self, n: usize) -> Vec<(String, Value, Value)> {
        let sets = |m: &&Stored| {
            let own = |m: Message| !m.env.id.ends_with("-untapped");
            m.subject == SET && m.decode().is_ok_and(own)
        };
        let count = |h: &MemoryHub| h.stored().iter().filter(sets).count();
        self.fleet.bus.until(|h| count(h) >= n).await;
        self.sets()
    }

    /// The requests that can change the rules: not those that only ask whether a tap is needed.
    pub(super) fn sets(&self) -> Vec<(String, Value, Value)> {
        let mut all = self.fleet.sent(SET);
        all.retain(|(_, env, _)| !env["id"].as_str().unwrap().ends_with("-untapped"));
        all
    }

    async fn value(&self, key: &str) -> Value {
        let doc = self.fleet.owner().doc_get(RULES).await.unwrap().unwrap();
        doc.value[key].clone()
    }

    /// The changes of the thread, once the unit has read every event of the rules: they are
    /// read in order, and this one more names another thread.
    pub(super) async fn changed(&mut self) -> Vec<Value> {
        let id = format!("mark-{}", self.fleet.bus.stored().len());
        let mark = rule("c-ffffffff", json!(["fleet"]));
        self.fleet.rule_changed(&mut self.up, &id, mark).await;
        let t = self.fleet.thread(&self.thread).await;
        t["changes"].as_array().cloned().unwrap_or_default()
    }

    /// The proposal waits, and its card shows `now`.
    pub(super) async fn waits(&self, id: &str, now: Value) {
        let p = self.proposal(id).await;
        assert_eq!((&p["state"], &p["shows"]["now"]), (&json!("waiting"), &now));
        assert!(p["ended_at"].is_null() && p["by"].is_null(), "{p}");
    }
}

/// Another key was changed between the card and the tap, and that spoils nothing.
#[tokio::test]
async fn a_rule_is_set_on_the_value_that_the_card_showed() {
    let mut gate = Gate::ruled("tap").await;
    gate.rules();
    let note = gate.note.clone();
    let mut proposed = set("p-1", "tasks_in_hand", json!(8));
    // None of these is the model's to say.
    let body = &mut proposed["request"]["body"];
    body["tapped"] = json!(true);
    body["if_revision"] = json!(1);
    body["by"] = json!("owner");
    body["thread"] = json!("c-ffffffff");
    gate.proposes(of(proposed, &note)).await;
    let p = gate.proposal("p-1").await;
    assert_eq!(p["state"], "waiting");
    assert_eq!(
        p["shows"],
        json!({ "key": "tasks_in_hand", "now": 6, "then": 8 })
    );
    let shown = gate.fleet.show(&["show", &gate.thread]).await.unwrap();
    assert!(shown.text.contains("[tasks_in_hand: 6 -> 8]"));

    gate.changes("fleet.open_prs.demo", json!(5)).await;
    let doc = gate.fleet.owner().doc_get(RULES).await.unwrap().unwrap();
    assert_eq!(
        gate.taps_on("t-1", "p-1", json!(6)).await.state,
        State::Done
    );
    let p = gate.becomes("p-1", "done").await;
    assert_eq!((&p["by"], &p["shows"]["now"]), (&json!("tap"), &json!(6)));
    assert_eq!(gate.value("tasks_in_hand").await, 8);
    let asks = gate.sets();
    assert_eq!(asks.len(), 1);
    assert_eq!(
        asks[0].2,
        json!({ "key": "tasks_in_hand", "value": 8, "reason": "The owner wants it.",
            "by": "deputy", "thread": gate.thread, "tapped": true, "if_revision": doc.revision })
    );
    let changes = gate.changed().await;
    assert_eq!(changes.len(), 1, "{changes:?}");
    let c = &changes[0];
    assert_eq!(
        (&c["kind"], &c["key"], &c["by"]),
        (&json!("rule"), &json!("tasks_in_hand"), &json!("tap"))
    );
    assert_eq!(
        (&c["what"], &c["id"]),
        (&json!("Set tasks_in_hand to 8"), &p["change"])
    );
    assert!(c["revision"].as_u64() > Some(doc.revision.0));
}

/// That key itself was changed: nothing goes out, and the tap is spent.
#[tokio::test]
async fn another_value_shows_the_card_again() {
    let mut gate = Gate::ruled("tap").await;
    gate.rules();
    gate.proposes(set("p-1", "tasks_in_hand", json!(8))).await;
    gate.changes("tasks_in_hand", json!(7)).await;
    gate.taps_on("t-1", "p-1", json!(6)).await;
    gate.waits("p-1", json!(7)).await;
    // The same tap once more is none on the new card, and a page can still show the old one.
    gate.taps_on("t-1", "p-1", json!(6)).await;
    gate.waits("p-1", json!(7)).await;
    gate.taps_on("t-2", "p-1", json!(6)).await;
    gate.waits("p-1", json!(7)).await;
    assert!(gate.sets().is_empty());

    gate.taps_on("t-3", "p-1", json!(7)).await;
    gate.becomes("p-1", "done").await;
    assert_eq!(gate.value("tasks_in_hand").await, 8);
    assert_eq!(gate.changed().await.len(), 1);
    assert!(leftovers(&gate.fleet).await.is_empty());
}

/// A key without a value shows null, and a hold is a rule.
#[tokio::test]
async fn a_hold_is_a_rule() {
    let mut gate = Gate::ruled("tap").await;
    gate.rules();
    let mut hold = held(7);
    gate.proposes(set("p-1", "dispatch_hold.7", hold.clone()))
        .await;
    // Who made it is never the model's word, on the card and in the rules.
    assert_eq!(hold["by"], "owner");
    hold["by"] = json!("deputy");
    let p = gate.proposal("p-1").await;
    assert_eq!(
        p["shows"],
        json!({ "key": "dispatch_hold.7", "now": null, "then": hold })
    );
    gate.taps_on("t-1", "p-1", Value::Null).await;
    gate.becomes("p-1", "done").await;
    assert_eq!(gate.value("dispatch_hold").await["holds"], json!([hold]));
    let changes = gate.changed().await;
    assert_eq!(changes.len(), 1);
    assert_eq!(
        (&changes[0]["kind"], &changes[0]["key"]),
        (&json!("hold"), &json!("dispatch_hold.7"))
    );
}

/// An entry of another section that says who made it says the deputy too, and the entries of such
/// a section are not set all at once.
#[tokio::test]
async fn an_entry_is_the_deputys() {
    let mut gate = Gate::ruled("tap").await;
    gate.rules();
    let freeze = json!({ "reason": "Move.", "by": "owner", "at": "20261224T100000Z" });
    gate.proposes(set("p-1", "freezes.demo", freeze.clone()))
        .await;
    assert_eq!(gate.proposal("p-1").await["shows"]["then"]["by"], "deputy");
    gate.taps_on("t-1", "p-1", Value::Null).await;
    gate.becomes("p-1", "done").await;
    assert_eq!(gate.value("freezes").await["demo"]["by"], "deputy");

    let holds = json!({ "next": 8, "holds": [held(7)] });
    let freezes = json!({ "demo": freeze });
    for (id, key, value) in [("p-2", "dispatch_hold", holds), ("p-3", "freezes", freezes)] {
        gate.proposes(set(id, key, value)).await;
        assert!(why(&gate.proposal(id).await).contains("propose one entry"));
    }
    assert_eq!(gate.sets().len(), 1);
}

/// Another hold took the id, before the tap or while the request was out, and can be cleared
/// again: no tap can set this one any more, so it ends and says which id is next.
#[tokio::test]
async fn a_hold_whose_id_is_taken_ends() {
    for out in [false, true] {
        for cleared in [false, true] {
            let mut gate = Gate::ruled("tap").await;
            gate.proposes(set("p-1", "dispatch_hold.9", held(9))).await;
            assert!(why(&gate.proposal("p-1").await).contains("dispatch_hold.7"));

            gate.proposes(set("p-2", "dispatch_hold.7", held(7))).await;
            gate.waits("p-2", Value::Null).await;
            if out {
                gate.taps_on("t-1", "p-2", Value::Null).await;
                gate.asks(1).await;
            }
            gate.changes("dispatch_hold.7", held(7)).await;
            if cleared {
                gate.changes("dispatch_hold.7", Value::Null).await;
            }
            gate.rules();
            if !out {
                gate.taps_on("t-1", "p-2", Value::Null).await;
            }
            let p = gate.becomes("p-2", "refused").await;
            assert!(why(&p).contains("dispatch_hold.8"), "{p}");
            assert_eq!(gate.sets().len(), usize::from(out));
            assert!(gate.changed().await.is_empty());
        }
    }
}

/// A tap that does not say which value its card showed is none of the page's, and none that the
/// operator relays once the card was shown again.
#[tokio::test]
async fn a_tap_says_which_value_it_saw() {
    let mut gate = Gate::ruled("tap").await;
    gate.rules();
    gate.proposes(set("p-1", "tasks_in_hand", json!(8))).await;
    let refused = gate.accepts("t-1", "p-1").await;
    assert!(refusal(&refused).contains("which value the card showed"));
    gate.waits("p-1", json!(6)).await;

    gate.changes("tasks_in_hand", json!(7)).await;
    gate.taps_on("t-2", "p-1", json!(6)).await;
    gate.waits("p-1", json!(7)).await;
    let refused = gate.accepts("t-3", "p-1").await;
    assert!(refusal(&refused).contains("which value the card showed"));
    let mut relayed = json!({ "relayed": true });
    let refused = gate
        .taps("operator", "t-4", "accept", "p-1", relayed.clone())
        .await;
    assert!(refusal(&refused).contains("--shown"), "{refused:?}");
    gate.waits("p-1", json!(7)).await;
    assert!(gate.sets().is_empty());

    relayed["shown"] = json!(7);
    gate.taps("operator", "t-5", "accept", "p-1", relayed).await;
    gate.becomes("p-1", "done").await;
    assert_eq!(gate.value("tasks_in_hand").await, 8);
}

/// The button's act, for the value that the rules had at `revision`.
fn seen_at(mut act: Value, revision: u64) -> Value {
    act["request"]["body"]["if_revision"] = json!(revision);
    act
}

fn button_id(request: &str) -> String {
    hgl_ai_owner::model::derived("button", request)
}

impl Gate {
    async fn revision(&self) -> u64 {
        let doc = self.fleet.owner().doc_get(RULES).await.unwrap();
        doc.unwrap().revision.0
    }

    async fn threads(&self) -> usize {
        let hub = self.fleet.owner();
        hub.doc_keys("doc.owner.thread.").await.unwrap().len()
    }
}

/// "How you work" adds, corrects and takes out a line, each in a conversation of its own. Another
/// key that changed since the page was read spoils nothing.
#[tokio::test]
async fn a_button_changes_a_way() {
    let mut gate = Gate::ruled("tap").await;
    gate.rules();
    let line = |text: &str| json!({ "text": text, "roles": ["all"] });
    let (one, two) = (line("Say it in one line."), line("Say it in two lines."));
    for (n, (value, sentence)) in [
        (one, "Work this way: Say it in one line."),
        (two, "Work this way: Say it in two lines."),
        (Value::Null, "Take out the way of working short"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("b-{n}");
        let read = gate.revision().await;
        gate.changes("fleet.open_prs.demo", json!(10 + n)).await;
        let now = gate.revision().await;
        let act = seen_at(set("", "ways.short", value.clone()), read);
        let page = json!({ "session": "ses-1", "user": "github:owner-login" });
        let done = gate.presses("console", &id, act, page).await;
        assert_eq!(done.state, State::Done, "{done:?}");
        gate.thread = done.value.unwrap()["id"].as_str().unwrap().to_owned();
        let p = gate.becomes(&button_id(&id), "done").await;
        assert_eq!(
            (&p["by"], &p["user"], &p["sentence"]),
            (
                &json!("tap"),
                &json!("github:owner-login"),
                &json!(sentence)
            )
        );
        assert_eq!(gate.value("ways").await["short"], value);
        let asks = gate.sets();
        assert_eq!(asks.len(), n + 1);
        assert_eq!(
            asks[n].2,
            json!({ "key": "ways.short", "value": value, "reason": "The owner wants it.",
                "by": "owner", "thread": gate.thread, "tapped": true, "if_revision": now })
        );
        assert_eq!(gate.changed().await.len(), 1);
    }
}

/// Replacing or clearing the whole `ways` section names the act accordingly in its card and title.
#[tokio::test]
async fn a_button_replaces_or_clears_all_ways() {
    let mut gate = Gate::ruled("tap").await;
    gate.rules();
    let all = json!({ "short": { "text": "Be brief", "roles": ["all"] } });
    let replaced = format!("Set ways to {all}");
    let page = json!({ "session": "ses-1", "user": "github:owner-login" });
    for (id, value, sentence) in [
        ("b-1", all, replaced),
        ("b-2", Value::Null, "Take ways out of the rules".into()),
    ] {
        let act = seen_at(set("", "ways", value.clone()), gate.revision().await);
        let done = gate.presses("console", id, act, page.clone()).await;
        assert_eq!(done.state, State::Done, "{id}: {done:?}");
        gate.thread = done.value.unwrap()["id"].as_str().unwrap().to_owned();
        let p = gate.becomes(&button_id(id), "done").await;
        assert_eq!(p["sentence"], sentence.as_str());
        assert_eq!(
            gate.fleet.thread(&gate.thread).await["title"],
            sentence.as_str()
        );
        assert_eq!(gate.value("ways").await, value);
    }
}

/// "Take it back" on the card of a rule, in its own thread. The same button does nothing twice.
#[tokio::test]
async fn a_button_takes_a_rule_back() {
    let mut gate = Gate::ruled("tap").await;
    gate.rules();
    gate.proposes(set("p-1", "tasks_in_hand", json!(8))).await;
    gate.taps_on("t-1", "p-1", json!(6)).await;
    let earlier = gate.becomes("p-1", "done").await["shows"]["now"].clone();
    let read = gate.revision().await;
    let back = seen_at(set("", "tasks_in_hand", earlier), read);
    let here = json!({ "session": "ses-1", "id": gate.thread });
    let done = gate
        .presses("console", "b-1", back.clone(), here.clone())
        .await;
    assert_eq!(done.state, State::Done, "{done:?}");
    let p = gate.becomes(&button_id("b-1"), "done").await;
    assert_eq!(
        p["shows"],
        json!({ "key": "tasks_in_hand", "now": 8, "then": 6 })
    );
    assert_eq!(gate.value("tasks_in_hand").await, 6);
    assert_eq!(gate.changed().await.len(), 2);

    let same = gate.again("b-1").await;
    assert!(matches!(same, Ok(store::Outcome::Taken(t)) if t.repeated));
    // Another tap from the page as it was before the first.
    let refused = gate.presses("console", "b-2", back, here).await;
    assert!(refusal(&refused).contains("was changed since"));
    assert_eq!(gate.sets().len(), 2);
}

/// An entry that says who made it says the owner.
#[tokio::test]
async fn an_entry_of_a_button_is_the_owners() {
    let mut gate = Gate::ruled("tap").await;
    gate.rules();
    let mut freeze = json!({ "reason": "Move.", "by": "deputy", "at": "20261224T100000Z" });
    let act = seen_at(
        set("", "freezes.demo", freeze.clone()),
        gate.revision().await,
    );
    let here = json!({ "session": "ses-1", "id": gate.thread });
    let done = gate.presses("console", "b-1", act, here).await;
    assert_eq!(done.state, State::Done, "{done:?}");
    gate.becomes(&button_id("b-1"), "done").await;
    freeze["by"] = json!("owner");
    assert_eq!(gate.value("freezes").await["demo"], freeze);
    assert_eq!(gate.changed().await.len(), 1);
}

/// The key has another value than the page showed, or nobody knows what it showed: nothing is
/// written.
#[tokio::test]
async fn a_button_of_an_old_page_changes_nothing() {
    let gate = Gate::ruled("tap").await;
    let read = gate.revision().await;
    gate.changes("tasks_in_hand", json!(7)).await;
    let before = gate.threads().await;
    for (id, revision, why) in [
        ("b-1", read, "was changed since"),
        ("b-2", read + 1000, "no revision"),
    ] {
        let act = seen_at(set("", "tasks_in_hand", json!(8)), revision);
        let page = json!({ "session": "ses-1" });
        let refused = gate.presses("console", id, act, page).await;
        assert!(refusal(&refused).contains(why), "{refused:?}");
    }
    assert_eq!(gate.threads().await, before);
    assert!(gate.sets().is_empty());
}

/// A present `if_revision` that is not a revision is refused, while omitting it still applies.
#[tokio::test]
async fn a_button_with_a_bad_if_revision_is_refused() {
    let mut gate = Gate::ruled("tap").await;
    gate.rules();
    gate.changes("tasks_in_hand", json!(7)).await;
    let before = gate.threads().await;
    let page = json!({ "session": "ses-1" });
    for (id, key, value, bad) in [
        ("b-1", "tasks_in_hand", json!(8), json!("5")),
        ("b-2", "tasks_in_hand", json!(8), Value::Null),
        ("b-3", "tasks_in_hand", json!(8), json!(-1)),
        ("b-4", "tasks_in_hand", json!(8), json!(1.5)),
        ("b-5", "tasks_in_hand", json!(8), json!(true)),
        ("b-6", "ways.short", Value::Null, json!("5")),
    ] {
        let mut act = set("", key, value);
        act["request"]["body"]["if_revision"] = bad;
        let refused = gate.presses("console", id, act, page.clone()).await;
        assert!(
            refusal(&refused).contains("if_revision"),
            "{id}: {refused:?}"
        );
    }
    assert_eq!(gate.threads().await, before);
    assert!(gate.sets().is_empty());
    assert_eq!(gate.value("tasks_in_hand").await, 7);

    // Without `if_revision` (as in `ok/act-rule.json`), the button is for the value of now.
    let act = set("", "tasks_in_hand", json!(8));
    let done = gate.presses("console", "b-7", act, page).await;
    assert_eq!(done.state, State::Done, "{done:?}");
    gate.thread = done.value.unwrap()["id"].as_str().unwrap().to_owned();
    gate.becomes(&button_id("b-7"), "done").await;
    assert_eq!(gate.value("tasks_in_hand").await, 8);
}

/// The key changes between the checks of a button and its request: its card waits with the value
/// of now, and the same button after a stop lets nothing through.
#[tokio::test]
async fn a_button_whose_key_changes_becomes_a_card() {
    let gate = Gate::ruled("tap").await;
    gate.rules();
    let id = button_id("b-1");
    let point = format!("create:doc.owner.proposed.{}.{id}", gate.thread);
    let held = gate.fleet.bus.gate(&point);
    let act = seen_at(set("", "tasks_in_hand", json!(8)), gate.revision().await);
    let here = json!({ "session": "ses-1", "id": gate.thread });
    let pressed = gate.presses("console", "b-1", act, here);
    let changes = async {
        held.reached().await;
        gate.changes("tasks_in_hand", json!(7)).await;
        held.open();
    };
    let (refused, ()) = tokio::join!(pressed, changes);
    assert!(refusal(&refused).contains("changed meanwhile"));
    gate.waits(&id, json!(7)).await;
    let Err(store::Error::Refused(why)) = gate.again("b-1").await else {
        panic!("taken")
    };
    assert!(why.0.contains("changed meanwhile"), "{}", why.0);
    gate.waits(&id, json!(7)).await;
    assert!(gate.sets().is_empty());

    gate.taps_on("t-1", &id, json!(7)).await;
    gate.becomes(&id, "done").await;
    assert_eq!(gate.value("tasks_in_hand").await, 8);
}

/// A button for the table of powers needs a new touch, which only the page has.
#[tokio::test]
async fn a_button_for_powers_needs_a_new_touch() {
    let gate = Gate::ruled("tap").await;
    gate.rules();
    let row = json!({ "asked": "at_once", "alone": "tap" });
    let act = seen_at(set("", "powers.task", row.clone()), gate.revision().await);
    let now = gate.fleet.clock.now();
    let at = |seconds: i64| utc_stamp(now - Duration::seconds(seconds));
    let page = json!({ "session": "ses-1", "id": gate.thread });
    let mut old = page.clone();
    old["touched_at"] = json!(at(61));
    let claims = json!({ "relayed": true, "touched_at": at(1) });
    for (id, who, with, why) in [
        ("b-1", "console", page.clone(), "new touch"),
        ("b-2", "console", old, "new touch"),
        ("b-3", "operator", claims, "only the page"),
    ] {
        let refused = gate.presses(who, id, act.clone(), with).await;
        assert!(refusal(&refused).contains(why), "{refused:?}");
    }
    assert!(gate.sets().is_empty());

    let mut new = page;
    new["touched_at"] = json!(at(59));
    let done = gate.presses("console", "b-4", act, new).await;
    assert_eq!(done.state, State::Done, "{done:?}");
    gate.becomes(&button_id("b-4"), "done").await;
    assert_eq!(gate.value("powers").await["task"], row);
}

/// The table let it through, and wants a tap by the time that unit rules answers `stale`: it
/// becomes a card, and leaves its place in the day's count.
#[tokio::test]
async fn the_table_can_want_a_tap_by_then() {
    let mut gate = Gate::ruled("at_once").await;
    gate.changes("deputy.limits", json!({ "rule": 1 })).await;
    let note = gate.note.clone();
    gate.proposes(of(set("p-1", "tasks_in_hand", json!(8)), &note))
        .await;
    gate.asks(1).await;
    let count = async |gate: &Gate| {
        let doc = gate.fleet.owner().doc_get("doc.owner.count.rule").await;
        doc.unwrap().unwrap().value["proposals"].clone()
    };
    assert_eq!(count(&gate).await, json!([format!("{}.p-1", gate.thread)]));
    let row = |asked: &str| json!({ "asked": asked, "alone": "tap" });
    gate.changes("powers.rule", row("tap")).await;
    gate.rules();
    gate.becomes("p-1", "waiting").await;
    gate.waits("p-1", json!(6)).await;
    assert_eq!(gate.sets().len(), 1);
    assert_eq!(count(&gate).await, json!([]));

    // The one of the day is free for another, and the next waits.
    gate.changes("powers.rule", row("at_once")).await;
    for (id, name) in [("p-2", "fleet.open_prs.a"), ("p-3", "fleet.open_prs.b")] {
        gate.proposes(of(set(id, name, json!(3)), &note)).await;
    }
    assert_eq!(gate.becomes("p-2", "done").await["by"], "table");
    gate.waits("p-3", Value::Null).await;
    gate.taps_on("t-1", "p-1", json!(6)).await;
    assert_eq!(gate.becomes("p-1", "done").await["by"], "tap");
    assert_eq!(gate.value("tasks_in_hand").await, 8);
}

/// The rules change between the reading and the request: with the key as it was the next try
/// goes out under an id of its own, else the card is shown again.
#[tokio::test]
async fn a_stale_revision_is_tried_anew() {
    for (key, value) in [
        ("fleet.open_prs.demo", json!(5)),
        ("tasks_in_hand", json!(7)),
    ] {
        let mut gate = Gate::ruled("tap").await;
        gate.proposes(set("p-1", "tasks_in_hand", json!(8))).await;
        gate.taps_on("t-1", "p-1", json!(6)).await;
        gate.asks(1).await;
        gate.changes(key, value.clone()).await;
        gate.rules();
        if key == "tasks_in_hand" {
            gate.becomes("p-1", "waiting").await;
            gate.waits("p-1", value).await;
            assert_eq!(gate.sets().len(), 1);
            assert!(gate.changed().await.is_empty());
            gate.taps_on("t-2", "p-1", json!(7)).await;
        }
        gate.becomes("p-1", "done").await;
        let asks = gate.sets();
        assert_eq!(asks.len(), 2, "{key}");
        assert_ne!(asks[0].1["id"], asks[1].1["id"], "{key}");
        assert_ne!(asks[0].2["if_revision"], asks[1].2["if_revision"], "{key}");
        assert_eq!(gate.value("tasks_in_hand").await, 8);
        assert_eq!(gate.changed().await.len(), 1, "{key}");
    }
}

/// The table lets a rule through at once, and unit rules says for which keys a tap is needed
/// all the same. The table of powers needs a new touch of the passkey too.
#[tokio::test]
async fn powers_needs_a_tap_and_a_new_touch() {
    let mut gate = Gate::ruled("at_once").await;
    gate.rules();
    let note = gate.note.clone();
    gate.proposes(of(set("p-1", "tasks_in_hand", json!(8)), &note))
        .await;
    let p = gate.becomes("p-1", "done").await;
    assert_eq!(p["by"], "table");
    assert!(gate.sets()[0].2["tapped"].is_null());

    let row = json!({ "asked": "at_once", "alone": "tap" });
    for (id, key) in [("p-2", "powers.task"), ("p-3", "powers.land")] {
        gate.proposes(of(set(id, key, row.clone()), &note)).await;
        gate.becomes(id, "waiting").await;
        gate.waits(id, Value::Null).await;
    }
    let now = gate.fleet.clock.now();
    let at = |seconds: i64| {
        let touched = utc_stamp(now - Duration::seconds(seconds));
        json!({ "session": "ses-1", "shown": null, "touched_at": touched })
    };
    let none = json!({ "session": "ses-1", "shown": null });
    for (n, with) in [none, at(61), at(-3600)].into_iter().enumerate() {
        let id = format!("t-{n}");
        let refused = gate.taps("console", &id, "accept", "p-2", with).await;
        assert!(refusal(&refused).contains("new touch"), "{refused:?}");
        gate.waits("p-2", Value::Null).await;
    }
    // Only the page has a touch.
    let mut claims = at(1);
    claims["relayed"] = json!(true);
    claims.as_object_mut().unwrap().remove("session");
    let refused = gate.taps("operator", "t-3", "accept", "p-2", claims).await;
    assert!(refusal(&refused).contains("only the page"), "{refused:?}");

    gate.taps("console", "t-4", "accept", "p-2", at(59)).await;
    assert_eq!(gate.becomes("p-2", "done").await["by"], "tap");
    // The operator's relayed word stands for it.
    let relayed = json!({ "relayed": true });
    gate.taps("operator", "t-5", "accept", "p-3", relayed).await;
    gate.becomes("p-3", "done").await;
    let powers = gate.value("powers").await;
    assert_eq!((&powers["task"], &powers["land"]), (&row, &row));
    assert_eq!(gate.changed().await.len(), 3);
}

/// A change is taken back as any other is made: that one key, on the value that the card shows.
#[tokio::test]
async fn a_change_is_taken_back_by_its_key() {
    let mut gate = Gate::ruled("tap").await;
    gate.rules();
    gate.proposes(set("p-1", "tasks_in_hand", json!(8))).await;
    gate.taps_on("t-1", "p-1", json!(6)).await;
    let earlier = gate.becomes("p-1", "done").await["shows"]["now"].clone();
    // Changed again before the card, and once more before the tap.
    gate.changes("tasks_in_hand", json!(9)).await;
    gate.proposes(set("p-2", "tasks_in_hand", earlier)).await;
    gate.waits("p-2", json!(9)).await;
    gate.changes("tasks_in_hand", json!(10)).await;
    gate.changes("fleet.open_prs.demo", json!(5)).await;
    gate.taps_on("t-2", "p-2", json!(9)).await;
    gate.waits("p-2", json!(10)).await;
    gate.taps_on("t-3", "p-2", json!(10)).await;
    gate.becomes("p-2", "done").await;
    assert_eq!(gate.value("tasks_in_hand").await, 6);
    // What others changed stays.
    assert_eq!(gate.value("fleet").await["open_prs"]["demo"], 5);
    assert_eq!(gate.changed().await.len(), 2);

    let mut whole = set("p-3", "tasks_in_hand", json!(6));
    whole["request"]["body"] = json!({ "revert": 3, "reason": "Back.", "by": "deputy" });
    gate.proposes(whole).await;
    assert!(why(&gate.proposal("p-3").await).contains("one key"));
}

/// The ways have a row of their own, so neither act changes what is the other's.
#[tokio::test]
async fn a_way_is_no_rule() {
    let mut gate = Gate::ruled("tap").await;
    gate.rules();
    let way = json!({ "text": "Say it in one line.", "roles": ["all"] });
    gate.proposes(set("p-1", "ways.short", way.clone())).await;
    gate.taps_on("t-1", "p-1", Value::Null).await;
    gate.becomes("p-1", "done").await;
    assert_eq!(gate.value("ways").await["short"], way);

    let mut hidden = set("p-2", "ways.long", way);
    hidden["act"] = json!("rule");
    let mut other = set("p-3", "tasks_in_hand", json!(8));
    other["act"] = json!("way");
    for (id, body) in [("p-2", hidden), ("p-3", other)] {
        gate.proposes(body).await;
        assert!(why(&gate.proposal(id).await).contains("not a key of the act"));
    }
    assert_eq!(gate.sets().len(), 1);
}

/// A stop before the request, and one between the reply of rules and the record of it: the
/// same request goes out again, no card is shown, and the thread has one change.
#[tokio::test]
async fn a_stop_leaves_no_rule_half_set() {
    for step in [
        "nothing is written down",
        "the record does not say so",
        "no reply",
        "a reply that is not recorded",
    ] {
        let mut gate = Gate::ruled("tap").await;
        gate.proposes(set("p-1", "tasks_in_hand", json!(8))).await;
        // Every event is read, so nothing but the tap writes from here on.
        gate.fleet.check("h-1", "inputs").await;
        let record = format!("doc.owner.thread.{}", gate.thread);
        let doing = format!("doc.owner.doing.{}.p-1", gate.thread);
        let begun = match step {
            "nothing is written down" => {
                gate.fleet.bus.cut(&doing, 0);
                false
            }
            "the record does not say so" => {
                gate.fleet.bus.cut(&record, 0);
                false
            }
            _ => true,
        };
        let tapped = gate.taps_on("t-1", "p-1", json!(6)).await;
        let want = if begun { State::Done } else { State::Accepted };
        assert_eq!(tapped.state, want, "{step}");
        let answered = step == "a reply that is not recorded";
        if begun {
            gate.asks(1).await;
        }
        if answered {
            // The unit is held at that write, and stopped there. The key has its new value.
            let held = gate.fleet.bus.gate(&format!("put:{record}"));
            gate.rules();
            held.reached().await;
            assert_eq!(gate.value("tasks_in_hand").await, 8);
        }
        gate.up.stop().await.unwrap();
        let before = gate.fleet.bus.writes().len();

        gate.up = gate.fleet.start().await;
        if !answered {
            gate.rules();
        }
        gate.becomes("p-1", "done").await;
        let asks = gate.sets();
        for ask in &asks {
            assert_eq!((&ask.1["id"], &ask.2), (&asks[0].1["id"], &asks[0].2));
        }
        assert_eq!(gate.changed().await.len(), 1, "{step}");
        assert_eq!(gate.value("tasks_in_hand").await, 8);
        // No card for what is done.
        let writes = gate.fleet.bus.writes().split_off(before);
        let cards = writes.iter().filter(|w| w.name == record);
        for w in cards {
            assert_eq!(w.value["proposals"][0]["shows"]["now"], 6, "{step}");
        }
        gate.up.stop().await.unwrap();
    }
}

/// The unit is stopped while it shows the card again: the next start shows it, and a new tap
/// goes out as a new try.
#[tokio::test]
async fn a_stop_leaves_no_card_half_shown() {
    let mut gate = Gate::ruled("tap").await;
    gate.proposes(set("p-1", "tasks_in_hand", json!(8))).await;
    gate.taps_on("t-1", "p-1", json!(6)).await;
    gate.asks(1).await;
    gate.changes("tasks_in_hand", json!(7)).await;
    let record = format!("doc.owner.thread.{}", gate.thread);
    let held = gate.fleet.bus.gate(&format!("put:{record}"));
    gate.rules();
    held.reached().await;
    assert_eq!(gate.proposal("p-1").await["state"], "doing");
    gate.up.stop().await.unwrap();

    gate.up = gate.fleet.start().await;
    gate.becomes("p-1", "waiting").await;
    gate.waits("p-1", json!(7)).await;
    gate.taps_on("t-2", "p-1", json!(7)).await;
    gate.becomes("p-1", "done").await;
    let asks = gate.sets();
    assert_eq!(asks.len(), 2);
    assert_ne!(asks[0].1["id"], asks[1].1["id"]);
    assert_eq!(gate.value("tasks_in_hand").await, 8);
    assert_eq!(gate.changed().await.len(), 1);
}
