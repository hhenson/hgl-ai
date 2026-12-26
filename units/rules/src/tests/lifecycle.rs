//! A screen rule's way from shadow to act and out of it (v2's `check_act` cases).
use super::*;
use hgl_ai_kit::clock::parse_stamp;

const KEY: &str = "screen_rules.r1";
const FIRST: &str = "q-1234abcd";
const SECOND: &str = "q-5678abcd";
const THIRD: &str = "q-9abcabcd";
const ADDED: &str = "20261218T000000Z";
const WEEK: &str = "20261225T000000Z";

fn shadow() -> Value {
    fleet()["screen_rules"]["r1"].clone()
}
fn act(mut row: Value, thread: &str) -> Value {
    row["mode"] = json!("act");
    row["act_thread"] = json!(thread);
    row
}
fn edited(mut row: Value) -> Value {
    row["when"] = json!("Another policy.");
    row
}
fn on(thread: &str, mut m: Message) -> Message {
    m.body["thread"] = json!(thread);
    m
}
fn at(clock: &ScriptedClock, stamp: &str) {
    clock.set(parse_stamp(stamp).unwrap());
}
/// A question that was asked and answered at these times. The answer: `r1` may act.
async fn answer(bus: &MemoryHub, thread: &str, asked: &str, at: &str) {
    let value = json!({
        "id":thread,"kind":"question","title":"Rules","state":"answered","seat":"control",
        "created_at":asked,"updated_at":at,"seq":1,
        "answer":{"choice":"other","text":"r1 may act","user":"github:owner-login","at":at}
    });
    bus.connect("owner")
        .doc_create(&format!("doc.owner.thread.{thread}"), value)
        .await
        .unwrap();
}
async fn row(ctx: &Ctx) -> Value {
    current(ctx).await["screen_rules"]["r1"].clone()
}
async fn refuse_for(ctx: &Ctx, m: &Message, why: &str) {
    let log = store::log(ctx.hub.as_ref()).await.unwrap();
    let reply = format!("{:?}", Rules.request(ctx, m).await);
    assert!(reply.contains(why), "{why}: {reply}");
    // The document and its revision, then the history, are as they were.
    refuse(ctx, m).await;
    assert_eq!(store::log(ctx.hub.as_ref()).await.unwrap(), log);
}
/// `r1` acts on [`FIRST`]. The replies are of its shadow and its act revision.
async fn acting() -> (MemoryHub, ScriptedClock, Ctx, Value, Value) {
    let (bus, clock) = MemoryHub::scripted();
    let ctx = context(&bus);
    let added = ok(&ctx, &set("add", KEY, shadow())).await;
    answer(&bus, FIRST, ADDED, ADDED).await;
    at(&clock, WEEK);
    let m = on(FIRST, set("act", KEY, act(shadow(), FIRST)));
    let active = ok(&ctx, &m).await;
    (bus, clock, ctx, added, active)
}

#[tokio::test]
async fn a_shadow_rule_acts_on_the_owners_answer() {
    let (bus, clock) = MemoryHub::scripted();
    let ctx = context(&bus);
    let mut m = on(FIRST, set("act", KEY, act(shadow(), FIRST)));
    refuse_for(&ctx, &m, "must start in shadow").await;
    ok(&ctx, &set("add", KEY, shadow())).await;
    at(&clock, "20261224T235959Z");
    m.env.id = "too-soon".into();
    refuse_for(&ctx, &m, "needs 7 days").await;
    at(&clock, WEEK);
    m.env.id = "no-answer".into();
    refuse_for(&ctx, &m, "no owner thread").await;
    answer(&bus, FIRST, ADDED, WEEK).await;
    let unnamed = set("unnamed", KEY, act(shadow(), FIRST));
    refuse_for(&ctx, &unnamed, "needs its owner thread").await;
    let wrong_thread = on(SECOND, set("wrong-thread", KEY, act(shadow(), FIRST)));
    refuse_for(&ctx, &wrong_thread, "needs its owner thread").await;
    let changed = on(FIRST, set("changed", KEY, edited(act(shadow(), FIRST))));
    refuse_for(&ctx, &changed, "definition in shadow first").await;
    // The whole section is held to the same steps as one row.
    let section = json!({"r1":edited(act(shadow(), FIRST))});
    let section = on(FIRST, set("section", "screen_rules", section));
    refuse_for(&ctx, &section, "definition in shadow first").await;
    m.env.id = "answered".into();
    ok(&ctx, &m).await;
    assert_eq!(row(&ctx).await, act(shadow(), FIRST));
}

#[tokio::test]
async fn an_expired_rule_does_not_act() {
    let (bus, clock) = MemoryHub::scripted();
    let ctx = context(&bus);
    ok(&ctx, &set("add", KEY, shadow())).await;
    answer(&bus, FIRST, ADDED, ADDED).await;
    at(&clock, shadow()["expires"].as_str().unwrap());
    let m = on(FIRST, set("act", KEY, act(shadow(), FIRST)));
    refuse_for(&ctx, &m, "expired").await;
}

#[tokio::test]
async fn an_acting_rule_keeps_its_definition_and_thread() {
    let (bus, _, ctx, _, _) = acting().await;
    answer(&bus, SECOND, ADDED, WEEK).await;
    let changed = on(FIRST, set("edit", KEY, edited(act(shadow(), FIRST))));
    refuse_for(&ctx, &changed, "definition in shadow first").await;
    let moved = on(SECOND, set("move", KEY, act(shadow(), SECOND)));
    refuse_for(&ctx, &moved, "move to shadow first").await;
    let mut retired = act(shadow(), FIRST);
    retired["retired_at"] = json!("20261218T010000Z");
    let bent = set("bent", KEY, edited(retired.clone()));
    refuse_for(&ctx, &bent, "definition in shadow first").await;
    // Other keys, and the same rule with a default written out, need no new answer.
    ok(&ctx, &set("cap", "tasks_in_hand", json!(2))).await;
    let mut same = act(shadow(), FIRST);
    same["reply"] = json!("");
    ok(&ctx, &set("same", KEY, same)).await;
    ok(&ctx, &set("retire", KEY, retired.clone())).await;
    assert_eq!(row(&ctx).await, retired);
}

#[tokio::test]
async fn an_edited_definition_needs_a_newer_question_and_its_own_week() {
    let (bus, clock, ctx, _, _) = acting().await;
    // Back in shadow with nothing edited, the answer still stands.
    ok(&ctx, &set("back", KEY, shadow())).await;
    let again = on(FIRST, set("again", KEY, act(shadow(), FIRST)));
    ok(&ctx, &again).await;
    at(&clock, "20261226T000000Z");
    ok(&ctx, &set("edit", KEY, edited(shadow()))).await;
    let mut old = on(FIRST, set("old", KEY, edited(act(shadow(), FIRST))));
    refuse_for(&ctx, &old, "needs 7 days").await;
    at(&clock, "20270102T000000Z");
    old.env.id = "old-answer".into();
    refuse_for(&ctx, &old, "older than").await;
    // Asked about the old words and answered after the edit: no answer on the new ones.
    answer(&bus, SECOND, WEEK, "20261227T000000Z").await;
    let crossed = on(SECOND, set("crossed", KEY, edited(act(shadow(), SECOND))));
    refuse_for(&ctx, &crossed, "older than").await;
    // Nor does an answer return with the old words.
    ok(&ctx, &set("restore", KEY, shadow())).await;
    at(&clock, "20270109T000000Z");
    let restored = on(FIRST, set("restored", KEY, act(shadow(), FIRST)));
    refuse_for(&ctx, &restored, "older than").await;
    ok(&ctx, &set("edit2", KEY, edited(shadow()))).await;
    answer(&bus, THIRD, "20270109T000000Z", "20270110T000000Z").await;
    at(&clock, "20270116T000000Z");
    let new = on(THIRD, set("new", KEY, edited(act(shadow(), THIRD))));
    ok(&ctx, &new).await;
    assert_eq!(row(&ctx).await, edited(act(shadow(), THIRD)));
}

#[tokio::test]
async fn a_revert_restores_a_retired_rule_but_does_not_revive_it() {
    let (_, _, ctx, added, active) = acting().await;
    let mut retired = act(shadow(), FIRST);
    retired["retired_at"] = json!("20261225T010000Z");
    let end = ok(&ctx, &set("retire", KEY, retired.clone())).await;
    let undo = on(FIRST, revert("undo", &active["revision"]));
    refuse_for(&ctx, &undo, "retired").await;
    let revive = on(FIRST, set("revive", KEY, act(shadow(), FIRST)));
    refuse_for(&ctx, &revive, "retired").await;
    assert_eq!(row(&ctx).await, retired);
    // Nor does it once the row is gone.
    ok(&ctx, &set("remove", KEY, Value::Null)).await;
    let undo_missing = on(FIRST, revert("undo-missing", &active["revision"]));
    refuse_for(&ctx, &undo_missing, "must start in shadow").await;
    // The retired row itself comes back, over no row and over one in shadow. An edit
    // may not write one.
    refuse_for(
        &ctx,
        &set("write", KEY, retired.clone()),
        "must start in shadow",
    )
    .await;
    ok(&ctx, &revert("gone", &end["revision"])).await;
    assert_eq!(row(&ctx).await, retired);
    let undo_restored = on(FIRST, revert("undo-restored", &active["revision"]));
    refuse_for(&ctx, &undo_restored, "retired").await;
    ok(&ctx, &revert("shadow", &added["revision"])).await;
    assert_eq!(row(&ctx).await, shadow());
    ok(&ctx, &revert("over", &end["revision"])).await;
    assert_eq!(row(&ctx).await, retired);
}

#[tokio::test]
async fn a_revert_to_act_is_held_to_the_same_steps() {
    let (_, _, ctx, _, active) = acting().await;
    ok(&ctx, &set("back", KEY, shadow())).await;
    let unnamed = revert("unnamed", &active["revision"]);
    refuse_for(&ctx, &unnamed, "needs its owner thread").await;
    let undo = on(FIRST, revert("undo", &active["revision"]));
    ok(&ctx, &undo).await;
    assert_eq!(row(&ctx).await, act(shadow(), FIRST));
    ok(&ctx, &set("edit", KEY, edited(shadow()))).await;
    let undo = on(FIRST, revert("undo2", &active["revision"]));
    refuse_for(&ctx, &undo, "definition in shadow first").await;
}

#[tokio::test]
async fn recovery_keeps_an_expired_act_rule_but_a_requested_revert_cannot_reactivate_it() {
    let (_, clock, ctx, _, active) = acting().await;
    at(&clock, shadow()["expires"].as_str().unwrap());
    recover_latest(&ctx).await;
    assert_eq!(row(&ctx).await, act(shadow(), FIRST));
    ok(&ctx, &set("back", KEY, shadow())).await;
    let undo = on(FIRST, revert("undo", &active["revision"]));
    refuse_for(&ctx, &undo, "expired").await;
}
