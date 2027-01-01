//! What the cards of each act say of it: `doc.owner.acts`.

use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt as _;
use hgl_ai_kit::clock::utc_stamp;

use super::{
    gate::{
        Gate, commit, decision, deploy, filed, land, leftovers, of, priority, queued, rolled, task,
    },
    rules::set,
    *,
};

const ACTS: &str = "doc.owner.acts";

fn row_of(doc: &Value, act: &str) -> Option<Value> {
    let mut rows = doc["rows"].as_array()?.iter();
    rows.find(|row| row["act"] == act).cloned()
}

/// One card is enough.
fn one() -> Tuning {
    Tuning {
        acts_cards: 1,
        ..Tuning::default()
    }
}

impl Gate {
    /// The row of `act`, once it has these figures: cards, unchanged, declined, replaced and
    /// undone.
    async fn row(&self, act: &str, figures: [u64; 5]) -> Value {
        let fields = ["cards", "unchanged", "declined", "replaced", "undone"];
        let has = |row: &Value| fields.iter().zip(figures).all(|(f, n)| row[*f] == n);
        let is = |h: &MemoryHub| {
            let last = h.writes().into_iter().rfind(|w| w.name == ACTS);
            last.is_some_and(|w| row_of(&w.value, act).is_some_and(|row| has(&row)))
        };
        self.fleet.bus.until(is).await;
        row_of(&self.doc(ACTS).await, act).unwrap()
    }

    async fn doc(&self, name: &str) -> Value {
        let doc = self.fleet.owner().doc_get(name).await.unwrap();
        doc.unwrap().value
    }

    async fn proposed(&self, id: &str) -> Value {
        let name = format!("doc.owner.proposed.{}.{id}", self.thread);
        self.doc(&name).await
    }

    /// What is known of the act beyond its proposal.
    async fn since(&self, id: &str) -> Value {
        self.proposed(id).await["since"].clone()
    }

    /// Wait until it is written down whether unit rules takes the change of `id` without a tap.
    async fn free(&self, id: &str, free: bool) {
        let name = format!("doc.owner.proposed.{}.{id}", self.thread);
        let is = |h: &MemoryHub| {
            let last = h.writes().into_iter().rfind(|w| w.name == name);
            last.is_some_and(|w| w.value["since"]["free"] == free)
        };
        self.fleet.bus.until(is).await;
    }

    /// Wait until the row of `act` is offered or not.
    async fn offers(&self, act: &str, offer: bool) {
        let is = |h: &MemoryHub| {
            let last = h.writes().into_iter().rfind(|w| w.name == ACTS);
            last.is_some_and(|w| row_of(&w.value, act).is_some_and(|row| row["offer"] == offer))
        };
        self.fleet.bus.until(is).await;
    }

    /// The owner lets the change of `key` from `now` to `then` through, and it is done.
    async fn sets_rule(&mut self, id: &str, key: &str, now: Value, then: Value) {
        self.proposes(set(id, key, then)).await;
        self.taps_on(&format!("t-{id}"), id, now).await;
        self.becomes(id, "done").await;
        self.changed().await;
    }

    /// The rules say that `keys` changed, by `by`, at the revision that they have now or at
    /// `revision`.
    async fn hears(&mut self, keys: Value, by: &str, revision: Option<u64>) {
        let doc = self.fleet.owner().doc_get(RULES).await.unwrap().unwrap();
        let mut event = rule("c-ffffffff", keys);
        event["revision"] = json!(revision.unwrap_or(doc.revision.0));
        event["stamp"] = json!(utc_stamp(self.fleet.clock.now()));
        event["by"] = json!(by);
        let id = format!("e-{}", self.fleet.bus.stored().len());
        self.fleet.rule_changed(&mut self.up, &id, event).await;
    }
}

/// Only a card that had the owner's word counts: nothing that the table did, no button, and
/// none that still waits.
#[tokio::test]
async fn only_cards_count() {
    let mut gate = Gate::new().await;
    gate.forge(filed);
    let note = gate.note.clone();
    gate.proposes(of(task("p-1"), &note)).await;
    assert_eq!(gate.becomes("p-1", "done").await["by"], "table");
    let page = json!({ "session": "ses-1", "id": gate.thread });
    let done = gate.presses("console", "b-1", task(""), page).await;
    assert_eq!(done.state, State::Done, "{done:?}");
    for id in ["p-2", "p-3", "p-4", "p-6"] {
        gate.proposes(task(id)).await;
    }
    let mut better = task("p-5");
    better["replaces"] = json!("p-4");
    gate.proposes(better).await;
    gate.accepts("t-1", "p-2").await;
    gate.becomes("p-2", "done").await;
    let no = json!({ "session": "ses-1" });
    gate.taps("console", "t-2", "decline", "p-3", no).await;
    let row = gate.row("task", [3, 1, 1, 1, 0]).await;
    assert_eq!(row["offer"], false);
}

/// The setting says how many are enough, and the count is the same after a new start.
#[tokio::test]
async fn an_act_is_offered_once_its_cards_are_enough() {
    let mut gate = Gate::new().await;
    gate.forge(filed);
    gate.up.stop().await.unwrap();
    let tuning = Tuning {
        acts_cards: 2,
        ..Tuning::default()
    };
    let live = Arc::new(Live::fixed(tuning));
    let started = service::start(gate.fleet.owner(), live.clone()).await;
    gate.up = started.unwrap();
    for (id, cards, offer) in [("p-1", 1, false), ("p-2", 2, true)] {
        gate.proposes(task(id)).await;
        gate.accepts(&format!("t-{id}"), id).await;
        let row = gate.row("task", [cards, cards, 0, 0, 0]).await;
        assert_eq!(row["offer"], offer, "{id}");
    }
    let (level, _) = gate.fleet.check("h-1", "acts").await;
    assert_eq!(level, Level::Ok);
    gate.up.stop().await.unwrap();
    gate.up = service::start(gate.fleet.owner(), live).await.unwrap();
    gate.proposes(task("p-3")).await;
    gate.taps(
        "console",
        "t-3",
        "decline",
        "p-3",
        json!({ "session": "s" }),
    )
    .await;
    let row = gate.row("task", [2, 1, 1, 0, 0]).await;
    assert_eq!(row["offer"], false);
}

#[tokio::test]
async fn changing_the_rules_recounts_cards_without_a_thread_write() {
    let mut gate = Gate::new().await;
    gate.forge(filed);
    for id in ["p-1", "p-2"] {
        gate.proposes(task(id)).await;
        gate.accepts(&format!("t-{id}"), id).await;
    }
    let row = gate.row("task", [2, 2, 0, 0, 0]).await;
    assert_eq!(row["offer"], false);

    let local = gate.doc(RULES).await;
    let mut overridden = local.clone();
    overridden["owner"] = json!({ "acts_cards": 1 });
    for (id, rules, cards, offer) in [
        ("rules-override", overridden, 1, true),
        ("rules-restore", local, 2, false),
    ] {
        gate.fleet.set_rules(rules).await;
        let doc = gate.fleet.owner().doc_get(RULES).await.unwrap().unwrap();
        let mut event = rule(&gate.thread, json!(["owner.acts_cards"]));
        event.as_object_mut().unwrap().remove("thread");
        event["revision"] = json!(doc.revision.0);
        gate.fleet.rule_changed(&mut gate.up, id, event).await;
        let row = gate.row("task", [cards, cards, 0, 0, 0]).await;
        assert_eq!(row["offer"], offer);
    }
    gate.up.stop().await.unwrap();
}

/// A rule that has its earlier value again on the seventh day was undone, and on the eighth
/// it was changed.
#[tokio::test]
async fn a_rule_is_undone_within_a_week() {
    for (hours, undone) in [(7 * 24 - 1, true), (7 * 24 + 1, false)] {
        let mut gate = Gate::ruled("tap").await;
        gate.rules();
        gate.proposes(set("p-1", "tasks_in_hand", json!(8))).await;
        gate.taps_on("t-1", "p-1", json!(6)).await;
        gate.becomes("p-1", "done").await;
        gate.row("rule", [1, 1, 0, 0, 0]).await;
        gate.fleet.clock.advance(Duration::hours(hours));
        gate.proposes(set("p-2", "tasks_in_hand", json!(6))).await;
        gate.taps_on("t-2", "p-2", json!(8)).await;
        gate.becomes("p-2", "done").await;
        // Every event of the rules is read then.
        gate.changed().await;
        assert_eq!(gate.since("p-1").await["undone"].is_string(), undone);
        assert!(gate.since("p-2").await["undone"].is_null());
        gate.row("rule", [2, 2, 0, 0, u64::from(undone)]).await;
        gate.up.stop().await.unwrap();
    }
}

/// A key of which unit rules says that it needs a tap is a card whatever the table says, so it
/// says nothing of the row. A way is never offered.
#[tokio::test]
async fn a_key_that_needs_a_tap_does_not_count() {
    let mut gate = Gate::ruled("at_once").await;
    gate.rules();
    let note = gate.note.clone();
    let row = json!({ "asked": "at_once", "alone": "tap" });
    gate.proposes(of(set("p-1", "powers.task", row), &note))
        .await;
    gate.becomes("p-1", "waiting").await;
    let relayed = json!({ "relayed": true });
    gate.taps("operator", "t-1", "accept", "p-1", relayed).await;
    gate.becomes("p-1", "done").await;
    gate.free("p-1", false).await;

    let way = json!({ "text": "Say it in one line.", "roles": ["all"] });
    gate.proposes(set("p-2", "ways.short", way)).await;
    gate.taps_on("t-2", "p-2", Value::Null).await;
    let row = gate.row("way", [1, 1, 0, 0, 0]).await;
    assert_eq!(row["offer"], false);
    assert!(row_of(&gate.doc(ACTS).await, "rule").is_none());
}

#[tokio::test]
async fn a_struck_decision_is_undone() {
    let mut gate = Gate::new().await;
    let tap = json!({ "asked": "tap", "alone": "tap" });
    gate.fleet.table(json!({ "decision": tap })).await;
    gate.proposes(decision("p-1", "r-1")).await;
    gate.accepts("t-1", "p-1").await;
    gate.row("decision", [1, 1, 0, 0, 0]).await;
    let t = gate.fleet.thread(&gate.thread).await;
    let id = t["decisions"][0]["id"].as_str().unwrap().to_owned();
    gate.fleet.decides("r-2", strike(&gate.thread, &id)).await;
    gate.row("decision", [1, 1, 0, 0, 1]).await;
    // It came by no message, and is told with the one that it rests on.
    let told = gate.fleet.decided().pop().unwrap().1;
    assert_eq!(
        (&told["what"], &told["message"]["text"]),
        (&json!("struck"), &json!("Weekly?"))
    );
}

/// The record names other words for the deputy's decision than its proposal did. It is not told with
/// them, also where the hub no longer has the event that first told it.
#[tokio::test]
async fn a_decision_is_told_with_the_words_of_its_proposal_alone() {
    for gone in [false, true] {
        let mut gate = Gate::new().await;
        let tap = json!({ "asked": "tap", "alone": "tap" });
        gate.fleet.table(json!({ "decision": tap })).await;
        gate.proposes(decision("p-1", "r-1")).await;
        gate.accepts("t-1", "p-1").await;
        gate.row("decision", [1, 1, 0, 0, 0]).await;
        gate.fleet.said("r-3", say(&gate.thread, "Other.")).await;
        let hub = gate.fleet.owner();
        let name = format!("doc.owner.thread.{}", gate.thread);
        let doc = hub.doc_get(&name).await.unwrap().unwrap();
        let mut t = doc.value;
        t["decisions"][0]["message"] = json!("r-3");
        let id = t["decisions"][0]["id"].as_str().unwrap().to_owned();
        hub.doc_update(&name, t, doc.revision).await.unwrap();
        if gone {
            let first = gate.fleet.decided().remove(0).0;
            let first = hub.fetch(first["id"].as_str().unwrap()).await.unwrap();
            gate.fleet.bus.remove(&first.unwrap().place);
        }
        gate.fleet.decides("r-2", strike(&gate.thread, &id)).await;
        let told = gate.fleet.decided().pop().unwrap().1;
        assert_eq!(told["what"], "struck");
        assert!(told["message"].is_null(), "{gone}: {told}");
    }
}

/// Within one second too.
#[tokio::test]
async fn a_priority_that_is_taken_off_again_is_undone() {
    let mut gate = Gate::new().await;
    gate.forge(|m| Reply::value(json!({ "op": m.body["op"], "key": "k" })));
    for (id, op, undone) in [("p-1", "add_label", 0), ("p-2", "remove_label", 1)] {
        gate.proposes(priority(id, op, "priority")).await;
        gate.accepts(&format!("t-{id}"), id).await;
        gate.becomes(id, "done").await;
        gate.row("priority", [1 + undone, 1 + undone, 0, 0, undone])
            .await;
    }
}

/// Also where another than the deputy rolls the earlier version, and within one second. Another
/// host says nothing of it.
#[tokio::test]
async fn a_roll_to_the_version_before_undoes_a_deploy() {
    let mut gate = Gate::acts("tap").await;
    let (old, new) = (commit('a'), commit('b'));
    gate.runs("host-a", &old).await;
    gate.answers("deploy", |m| Some(queued(&m.env.id)));
    gate.proposes(deploy("p-1", &new)).await;
    gate.accepts("t-1", "p-1").await;
    gate.taken("p-1").await;
    let to = |version: &str| rolled("host-a", version);
    gate.tells("deploy", "evt.deploy.rolled", None, to(&new))
        .await;
    gate.row("deploy", [1, 1, 0, 0, 0]).await;
    gate.tells("deploy", "evt.deploy.rolled", None, rolled("host-c", &old))
        .await;
    assert!(gate.since("p-1").await["undone"].is_null());
    gate.tells("deploy", "evt.deploy.rolled", None, to(&old))
        .await;
    gate.row("deploy", [1, 1, 0, 0, 1]).await;
}

/// The host has another version by the time of the tap than on the card, and another one still as
/// the roll comes to it: the one before is that which the roll replaced.
#[tokio::test]
async fn the_version_before_is_the_one_that_was_replaced() {
    let mut gate = Gate::acts("tap").await;
    let [card, tap, before, new] = ['a', 'b', 'c', 'd'].map(commit);
    gate.runs("host-a", &card).await;
    gate.answers("deploy", |m| Some(queued(&m.env.id)));
    gate.proposes(deploy("p-1", &new)).await;
    gate.runs("host-a", &tap).await;
    gate.accepts("t-1", "p-1").await;
    gate.taken("p-1").await;
    assert_eq!(gate.since("p-1").await["hosts"]["host-a"]["before"], *tap);
    let mut done = rolled("host-a", &new);
    done["prior"] = json!(before);
    gate.tells("deploy", "evt.deploy.rolled", None, done).await;
    for (version, undone) in [(&card, false), (&tap, false), (&before, true)] {
        let to = rolled("host-a", version);
        gate.tells("deploy", "evt.deploy.rolled", None, to).await;
        assert_eq!(gate.since("p-1").await["undone"].is_string(), undone);
    }
}

/// A version whose health failed is put back at once: the card was taken, and undone.
#[tokio::test]
async fn a_roll_that_is_rolled_back_is_undone() {
    let mut gate = Gate::acts("tap").await;
    let (old, new) = (commit('a'), commit('b'));
    gate.runs("host-a", &old).await;
    gate.answers("deploy", |m| Some(queued(&m.env.id)));
    gate.proposes(deploy("p-1", &new)).await;
    gate.accepts("t-1", "p-1").await;
    gate.taken("p-1").await;
    let mut back = rolled("host-a", &new);
    back["prior"] = json!(old);
    back["prior_build"] = json!("20261218-021509-7f3a09");
    back["reason"] = json!("health: hub check failed");
    gate.tells("deploy", "evt.deploy.rolled_back", None, back)
        .await;
    assert_eq!(gate.proposal("p-1").await["state"], "refused");
    gate.row("deploy", [1, 1, 0, 0, 1]).await;
}

/// Unit deploy refused the roll, so nothing that comes later is of it: neither a roll of the same
/// version by another, nor that one's end.
#[tokio::test]
async fn a_later_roll_is_not_of_a_refused_one() {
    let mut gate = Gate::acts("tap").await;
    let (old, new) = (commit('a'), commit('b'));
    gate.runs("host-a", &old).await;
    gate.answers("deploy", |_| Some(Reply::refused("the host is held")));
    gate.proposes(deploy("p-1", &new)).await;
    gate.accepts("t-1", "p-1").await;
    gate.becomes("p-1", "refused").await;
    gate.tells("deploy", "evt.deploy.rolled", None, rolled("host-a", &new))
        .await;
    gate.tells("deploy", "evt.deploy.rolled", None, rolled("host-a", &old))
        .await;
    let mut back = rolled("host-a", &new);
    back["prior"] = json!(old);
    back["prior_build"] = json!("20261218-021509-7f3a09");
    back["reason"] = json!("health: hub check failed");
    gate.tells("deploy", "evt.deploy.rolled_back", None, back)
        .await;
    let since = gate.since("p-1").await;
    assert!(since["undone"].is_null(), "{since}");
    assert!(since["hosts"]["host-a"]["rolled"].is_null(), "{since}");
    gate.row("deploy", [1, 1, 0, 0, 0]).await;
}

/// What the count needs of a roll cannot be written down: the act has its end all the same, and is
/// not offered.
#[tokio::test]
async fn a_roll_ends_without_what_the_count_needs() {
    for (kind, state, undone) in [
        ("evt.deploy.rolled", "done", 0),
        ("evt.deploy.rolled_back", "refused", 1),
    ] {
        let mut gate = Gate::with(Live::fixed(one())).await;
        let tap = json!({ "asked": "tap", "alone": "tap" });
        gate.fleet.table(json!({ "deploy": tap })).await;
        let (old, new) = (commit('a'), commit('b'));
        gate.runs("host-a", &old).await;
        gate.answers("deploy", |m| Some(queued(&m.env.id)));
        gate.proposes(deploy("p-1", &new)).await;
        // The tap's own write is the one before.
        let name = format!("doc.owner.proposed.{}.p-1", gate.thread);
        let begins = undone == 1;
        if begins {
            gate.fleet.bus.cut(&name, 1);
        }
        gate.accepts("t-1", "p-1").await;
        gate.taken("p-1").await;
        assert_eq!(gate.since("p-1").await["hosts"].is_null(), begins);
        if !begins {
            gate.fleet.bus.cut(&name, 0);
        }
        let mut body = rolled("host-a", &new);
        if state == "refused" {
            body["prior"] = json!(old);
            body["prior_build"] = json!("20261218-021509-7f3a09");
            body["reason"] = json!("health: hub check failed");
        }
        gate.tells("deploy", kind, None, body).await;
        assert_eq!(gate.proposal("p-1").await["state"], state);
        let row = gate.row("deploy", [1, 1, 0, 0, undone]).await;
        assert_eq!(row["offer"], false, "{kind}");
        gate.up.stop().await.unwrap();
    }
}

/// The owner ended the wait for a roll that can still come: what became of it is not known.
#[tokio::test]
async fn a_roll_that_is_not_waited_for_is_not_offered() {
    let mut gate = Gate::with(Live::fixed(one())).await;
    let tap = json!({ "asked": "tap", "alone": "tap" });
    gate.fleet.table(json!({ "deploy": tap })).await;
    gate.runs("host-a", &commit('a')).await;
    gate.answers("deploy", |m| Some(queued(&m.env.id)));
    gate.proposes(deploy("p-1", &commit('b'))).await;
    gate.accepts("t-1", "p-1").await;
    gate.taken("p-1").await;
    let page = json!({ "session": "ses-1" });
    gate.taps("console", "t-2", "decline", "p-1", page).await;
    let row = gate.row("deploy", [1, 1, 0, 0, 0]).await;
    assert_eq!(row["offer"], false);
}

/// The owner ends the wait for a landing that the table let through: that is no word on a card.
#[tokio::test]
async fn the_end_of_a_wait_is_no_card() {
    let mut gate = Gate::acts("at_once").await;
    let head = commit('a');
    gate.head(&head).await;
    gate.answers("lander", |m| Some(queued(&m.env.id)));
    let note = gate.note.clone();
    gate.proposes(of(land("p-1", &head), &note)).await;
    gate.taken("p-1").await;
    gate.proposes(land("p-2", &head)).await;
    gate.accepts("t-2", "p-2").await;
    gate.taken("p-2").await;
    let page = json!({ "session": "ses-1" });
    for id in ["p-1", "p-2"] {
        let tap = format!("no-{id}");
        gate.taps("console", &tap, "decline", id, page.clone())
            .await;
        assert_eq!(gate.proposal(id).await["state"], "declined");
    }
    // The other had its tap before.
    gate.row("land", [1, 1, 0, 0, 0]).await;
}

/// With the table at `tap` too, unit rules says of each change whether it needs one: a change of
/// an account's limit counts, and one of its host does not.
#[tokio::test]
async fn each_change_says_whether_it_needs_a_tap() {
    let mut gate = Gate::ruled("tap").await;
    gate.rules();
    let first = json!({ "host": "host-a", "workers": 1 });
    let moved = json!({ "host": "host-b", "workers": 1 });
    let more = json!({ "host": "host-b", "workers": 2 });
    gate.changes("accounts", json!({ "a": first })).await;
    gate.sets_rule("p-1", "accounts.a", first, moved.clone())
        .await;
    gate.sets_rule("p-2", "accounts.a", moved, more).await;
    let review = json!({ "rows": [] });
    gate.sets_rule("p-3", "review", Value::Null, review).await;
    for (id, free) in [("p-1", false), ("p-2", true), ("p-3", false)] {
        gate.free(id, free).await;
    }
    gate.row("rule", [1, 1, 0, 0, 0]).await;
}

/// What is asked for the count holds up no change: it can get no reply, and what it says can fail
/// to be written down. Then the row is not offered.
#[tokio::test]
async fn the_question_of_the_tap_holds_up_no_change() {
    for answered in [false, true] {
        let mut gate = Gate::with(Live::fixed(one())).await;
        let tap = json!({ "asked": "tap", "alone": "tap" });
        gate.fleet.table(json!({ "rule": tap })).await;
        gate.changes("tasks_in_hand", json!(6)).await;
        gate.proposes(set("p-1", "tasks_in_hand", json!(8))).await;
        gate.taps_on("t-1", "p-1", json!(6)).await;
        let bus = gate.fleet.bus.clone();
        if answered {
            // The rules are not changed before the answer is at its write, so that is the one
            // which fails, and not what the event of the change writes there.
            let name = format!("doc.owner.proposed.{}.p-1", gate.thread);
            let change = bus.gate(&format!("put:{RULES}"));
            let answer = bus.gate(&format!("put:{name}"));
            gate.rules();
            answer.reached().await;
            change.reached().await;
            bus.cut(&name, 0);
            // The hub comes to this point also where the write failed.
            let failed = bus.gate(&format!("wrote:{name}"));
            answer.open();
            failed.reached().await;
            failed.open();
            change.open();
        } else {
            gate.rules_to(|m| !m.env.id.ends_with("-untapped"));
        }
        gate.becomes("p-1", "done").await;
        // Every event of the rules is read then.
        gate.changed().await;
        assert_eq!(gate.sets().len(), 1);
        let row = gate.row("rule", [1, 1, 0, 0, 0]).await;
        assert_eq!(row["offer"], false, "{answered}");
        let since = gate.since("p-1").await;
        assert!(since["free"].is_null(), "{since}");
        assert!(since["set"].is_object(), "{since}");
        gate.up.stop().await.unwrap();
    }
}

/// The unit is stopped with the rule set, before it has written down whether that needed the tap.
/// The next start asks the same again, and the answer from before the change stands, also where the
/// rules of then would give another.
#[tokio::test]
async fn a_stop_does_not_lose_whether_a_rule_needed_its_tap() {
    let account = |host: &str, workers: u64| json!({ "host": host, "workers": workers });
    for (key, now, then, later, free) in [
        ("tasks_in_hand", json!(6), json!(8), json!(7), true),
        // To set `then` again needs no tap at `later`, and in the next one it does.
        (
            "accounts.a",
            account("host-a", 1),
            account("host-b", 1),
            account("host-b", 2),
            false,
        ),
        (
            "accounts.a",
            account("host-a", 1),
            account("host-a", 2),
            account("host-b", 2),
            true,
        ),
    ] {
        let mut gate = Gate::ruled("tap").await;
        gate.changes("accounts", json!({ "a": account("host-a", 1) }))
            .await;
        gate.proposes(set("p-1", key, then)).await;
        gate.taps_on("t-1", "p-1", now).await;
        // As above: the rules wait until the answer is at its write.
        let bus = gate.fleet.bus.clone();
        let name = format!("doc.owner.proposed.{}.p-1", gate.thread);
        let change = bus.gate(&format!("put:{RULES}"));
        let answer = bus.gate(&format!("put:{name}"));
        gate.rules();
        answer.reached().await;
        change.reached().await;
        change.open();
        gate.becomes("p-1", "done").await;
        assert!(gate.since("p-1").await["free"].is_null(), "{key}");
        gate.changes(key, later).await;
        gate.up.stop().await.unwrap();
        assert_eq!(leftovers(&gate.fleet).await.len(), 1, "{key}");

        gate.up = gate.fleet.start().await;
        gate.free("p-1", free).await;
        gate.changed().await;
        assert_eq!(gate.sets().len(), 1, "{key}");
        let gone = async {
            let hub = gate.fleet.owner();
            let mut writes = hub.doc_watch_all("doc.owner.doing.").await.unwrap();
            while !leftovers(&gate.fleet).await.is_empty() {
                writes.next().await.unwrap().unwrap();
            }
        };
        gone.await;
        gate.up.stop().await.unwrap();
    }
}

/// The host of an account was to change, which needs a tap. Another moves it before the request
/// comes, so the card is shown again and changes only the workers, which needs none.
#[tokio::test]
async fn a_card_shown_again_is_judged_anew() {
    let mut gate = Gate::ruled("tap").await;
    let first = json!({ "host": "host-a", "workers": 1 });
    let moved = json!({ "host": "host-b", "workers": 1 });
    let then = json!({ "host": "host-b", "workers": 2 });
    gate.changes("accounts", json!({ "a": first })).await;
    gate.proposes(set("p-1", "accounts.a", then)).await;
    // Only the question is answered at first.
    let all = Arc::new(AtomicBool::new(false));
    let hears = all.clone();
    gate.rules_to(move |m| m.env.id.ends_with("-untapped") || hears.load(Ordering::Relaxed));
    gate.taps_on("t-1", "p-1", first).await;
    gate.free("p-1", false).await;
    gate.changes("accounts.a", moved.clone()).await;

    // The change is asked for again at the start.
    gate.up.stop().await.unwrap();
    all.store(true, Ordering::Relaxed);
    gate.up = gate.fleet.start().await;
    gate.becomes("p-1", "waiting").await;
    gate.waits("p-1", moved.clone()).await;
    assert!(gate.since("p-1").await["free"].is_null());
    gate.taps_on("t-2", "p-1", moved).await;
    gate.becomes("p-1", "done").await;
    gate.free("p-1", true).await;
    gate.row("rule", [1, 1, 0, 0, 0]).await;
}

/// The key has the value already, and nothing is changed: that needs no tap where unit rules says
/// so. Without its word it is not known, as for a key that always needs one.
#[tokio::test]
async fn a_value_that_is_there_needs_no_tap() {
    for (key, value, answered) in [
        ("tasks_in_hand", json!(6), true),
        ("tasks_in_hand", json!(6), false),
        ("review", json!({ "rows": [] }), false),
    ] {
        let mut gate = Gate::with(Live::fixed(one())).await;
        let tap = json!({ "asked": "tap", "alone": "tap" });
        gate.fleet.table(json!({ "rule": tap })).await;
        gate.changes(key, value.clone()).await;
        gate.rules_to(move |m| answered || !m.env.id.ends_with("-untapped"));
        gate.sets_rule("p-1", key, value.clone(), value).await;
        if answered {
            gate.free("p-1", true).await;
            gate.offers("rule", true).await;
        } else {
            let row = gate.row("rule", [1, 1, 0, 0, 0]).await;
            assert_eq!(row["offer"], false, "{key}");
            assert!(gate.since("p-1").await["free"].is_null(), "{key}");
        }
        gate.up.stop().await.unwrap();
    }
}

/// A hold that ends in its time was not taken back, whatever changes of the holds follow.
#[tokio::test]
async fn a_hold_that_ends_in_its_time_is_not_undone() {
    for (by, undone) in [("rules", false), ("operator", true)] {
        let mut gate = Gate::ruled("tap").await;
        gate.rules();
        let hold = json!({ "id": 7, "host": "host-a", "reason": "New disk.", "by": "owner",
            "at": "20261224T100000Z" });
        gate.sets_rule("p-1", "dispatch_hold.7", Value::Null, hold)
            .await;
        // Of another hold.
        gate.hears(json!(["dispatch_hold.8"]), "operator", None)
            .await;
        assert!(gate.since("p-1").await["undone"].is_null());
        gate.changes("dispatch_hold.7", Value::Null).await;
        gate.hears(json!(["dispatch_hold.7"]), by, None).await;
        gate.hears(json!(["dispatch_hold"]), "operator", None).await;
        let since = gate.since("p-1").await;
        assert_eq!(since["undone"].is_string(), undone, "{by}");
        gate.row("rule", [1, 1, 0, 0, u64::from(undone)]).await;
        gate.up.stop().await.unwrap();
    }
}

/// The rules of now do not stand for a revision that the hub no longer has: the act is not
/// offered then.
#[tokio::test]
async fn a_revision_that_is_gone_says_nothing() {
    let mut gate = Gate::with(Live::fixed(one())).await;
    let tap = json!({ "asked": "tap", "alone": "tap" });
    gate.fleet.table(json!({ "rule": tap })).await;
    gate.changes("tasks_in_hand", json!(6)).await;
    gate.rules();
    gate.sets_rule("p-1", "tasks_in_hand", json!(6), json!(8))
        .await;
    gate.offers("rule", true).await;
    gate.changes("tasks_in_hand", json!(6)).await;
    let gone = Some(1_000_000);
    gate.hears(json!(["tasks_in_hand"]), "operator", gone).await;
    let since = gate.since("p-1").await;
    assert_eq!(since["unsure"], true);
    assert!(since["undone"].is_null());
    gate.offers("rule", false).await;
    // A later one that is there still tells.
    gate.hears(json!(["tasks_in_hand"]), "operator", None).await;
    gate.row("rule", [1, 1, 0, 0, 1]).await;
}

/// The key gets its earlier value before the unit has recorded that its change is done.
#[tokio::test]
async fn a_rule_that_is_taken_back_before_its_end_is_undone() {
    let mut gate = Gate::ruled("tap").await;
    gate.proposes(set("p-1", "tasks_in_hand", json!(8))).await;
    gate.taps_on("t-1", "p-1", json!(6)).await;
    let record = format!("put:doc.owner.thread.{}", gate.thread);
    let held = gate.fleet.bus.gate(&record);
    gate.rules();
    held.reached().await;
    gate.changed().await;
    gate.changes("tasks_in_hand", json!(6)).await;
    gate.hears(json!(["tasks_in_hand"]), "operator", None).await;
    assert_eq!(gate.proposal("p-1").await["state"], "doing");
    held.open();
    gate.becomes("p-1", "done").await;
    gate.row("rule", [1, 1, 0, 0, 1]).await;
}
