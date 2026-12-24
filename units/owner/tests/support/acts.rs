//! What the cards of each act say of it: `doc.owner.acts`.

use super::{
    gate::{Gate, commit, decision, deploy, filed, of, priority, queued, rolled, task},
    rules::set,
    *,
};

const ACTS: &str = "doc.owner.acts";

fn row_of(doc: &Value, act: &str) -> Option<Value> {
    let mut rows = doc["rows"].as_array()?.iter();
    rows.find(|row| row["act"] == act).cloned()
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
        assert_eq!(gate.proposed("p-1").await["undone"].is_string(), undone);
        assert!(gate.proposed("p-2").await["undone"].is_null());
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
    assert_eq!(gate.proposed("p-1").await["needs_tap"], true);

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
}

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
        gate.fleet.clock.advance(Duration::days(1));
    }
}

/// Also where another than the deputy rolls the earlier version.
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
    gate.fleet.clock.advance(Duration::days(1));
    gate.tells("deploy", "evt.deploy.rolled", None, to(&old))
        .await;
    gate.row("deploy", [1, 1, 0, 0, 1]).await;
}
