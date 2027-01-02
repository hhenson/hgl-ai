//! v2's command and store cases at the new request boundary.
mod deputy;
#[path = "../tests/support/fault.rs"]
mod fault;
mod flow;
mod health;
#[path = "../tests/support/inputs.rs"]
mod inputs;
mod lifecycle;
mod log;
mod receipts;
crate::integration_items! {
    #[cfg(all(test, feature = "integration"))]
    #[path = "../integration/relay.rs"]
    mod relay;
}
mod repos;
mod review;
mod show_diff;
mod stall_limits;
mod standing;
mod tap;
mod turn_programs;
mod waiver;
mod ways;

use super::*;
use futures::FutureExt;
use hgl_ai_kit::{Clock, Draft, Place, ScriptedClock, State, hub::memory::MemoryHub};
use serde_json::{Value, json};

fn fixture() -> (MemoryHub, Ctx) {
    let (h, _) = MemoryHub::scripted();
    let ctx = context(&h);
    (h, ctx)
}
fn context(h: &MemoryHub) -> Ctx {
    // As contracts/lander/hub.toml has it.
    h.only("req.lander.check-rules", &["rules"]);
    Ctx {
        unit: "rules".into(),
        hub: Arc::new(h.connect("rules")),
    }
}
fn message(sender: &str, id: &str, body: Value) -> Message {
    let (env, body) = Draft::new("req.rules.set", body)
        .id(id)
        .stamp(sender, &ScriptedClock::at_epoch());
    Message {
        env,
        body,
        place: Place::new("REQ", 1),
    }
}
fn set(id: &str, key: &str, value: Value) -> Message {
    message(
        "operator",
        id,
        json!({"key":key,"value":value,"by":"op","reason":"adjust"}),
    )
}
fn controller(mut m: Message) -> Message {
    m.env.sender = "bridge.host-a".into();
    m.env.seat = Some("control".into());
    m.env.role = Some("controller".into());
    m
}
async fn ok(ctx: &Ctx, m: &Message) -> Value {
    let r = Rules.request(ctx, m).await;
    assert_eq!(r.state, State::Done, "{r:?}");
    r.value.unwrap()
}
async fn refuse(ctx: &Ctx, m: &Message) {
    let before = ctx.hub.doc_get(RULES).await.unwrap();
    assert_eq!(
        Rules.request(ctx, m).await.state,
        State::Refused,
        "{:?}",
        m.body
    );
    assert_eq!(ctx.hub.doc_get(RULES).await.unwrap(), before);
}
async fn current(ctx: &Ctx) -> Value {
    ctx.hub.doc_get(RULES).await.unwrap().unwrap().value
}
fn fleet() -> Value {
    serde_json::from_str(include_str!(
        "../../../contracts/rules/doc.rules.v2.examples/ok/fleet.json"
    ))
    .unwrap()
}

#[tokio::test]
async fn roles_figures_are_edited_per_host() {
    let (_, ctx) = fixture();
    ctx.hub.doc_create(RULES, json!({})).await.unwrap();
    let jobs = "roles.cargo_build_jobs.linux192";
    for (id, key, count) in [
        ("jobs", jobs, 2),
        ("threads", "roles.rust_test_threads.linux192", 7),
        ("other-jobs", "roles.cargo_build_jobs.mac192", 1),
    ] {
        ok(&ctx, &set(id, key, json!(count))).await;
    }
    let mut expected = json!({"roles":{
        "cargo_build_jobs":{"linux192":2,"mac192":1},
        "rust_test_threads":{"linux192":7},
    }});
    assert_eq!(current(&ctx).await, expected);

    ok(&ctx, &set("max-jobs", jobs, json!(256))).await;
    expected["roles"]["cargo_build_jobs"]["linux192"] = json!(256);
    assert_eq!(current(&ctx).await, expected);

    ok(&ctx, &set("clear-jobs", jobs, Value::Null)).await;
    expected["roles"]["cargo_build_jobs"] = json!({"mac192":1});
    assert_eq!(current(&ctx).await, expected);

    for figure in ["cargo_build_jobs", "rust_test_threads"] {
        for (i, (host, value)) in [
            ("linux192", json!(0)),
            ("linux192", json!(257)),
            ("linux192", json!(1.5)),
            ("bad_host", json!(2)),
        ]
        .into_iter()
        .enumerate()
        {
            let key = format!("roles.{figure}.{host}");
            refuse(
                &ctx,
                &set(&format!("{figure}-{i}-entry"), &key, value.clone()),
            )
            .await;
            let whole = json!({(figure):{(host):value}});
            refuse(&ctx, &set(&format!("{figure}-{i}-section"), "roles", whole)).await;
        }
    }
}

#[tokio::test]
async fn a_stored_bad_roles_host_can_be_removed_and_blocks_no_other_edit() {
    let (_, ctx) = fixture();
    let stored = json!({"roles":{"cargo_build_jobs":{"bad_host":2,"host-a":3}}});
    ctx.hub.doc_create(RULES, stored.clone()).await.unwrap();

    let kept = ok(&ctx, &set("other", "tasks_in_hand", json!(2))).await;
    assert_eq!(current(&ctx).await["roles"], stored["roles"]);
    let key = "roles.cargo_build_jobs.bad_host";
    refuse(&ctx, &set("change", key, json!(4))).await;
    ok(&ctx, &set("clear", key, Value::Null)).await;
    let expected = json!({"cargo_build_jobs":{"host-a":3}});
    assert_eq!(current(&ctx).await["roles"], expected);
    refuse(&ctx, &revert("restore", &kept["revision"])).await;
}

#[tokio::test]
async fn restart_between_each_durable_write() {
    for (point, after) in [
        (RULES.to_string(), 0),
        (runbook::revision_key(2), 0),
        ("evt.rules.changed".into(), 0),
        (store::receipt("edit"), 0),
        ("doc.rules.journal".into(), 1),
    ] {
        let (bus, ctx) = fixture();
        bus.cut(&point, after);
        let req = set("edit", "tasks_in_hand", json!(4));
        // The service stops while it waits to try again.
        assert!(
            Rules.request(&ctx, &req).now_or_never().is_none(),
            "{point}"
        );
        let new = bus.connect("rules");
        store::apply(&new, store::Input::Initialize).await.unwrap();
        let retry = Rules.request(&ctx, &req).await;
        assert!(retry.repeated, "{point}");
        assert_eq!(retry.value.unwrap()["revision"], 2);
        assert_eq!(store::log(&new).await.unwrap().len(), 1);
        assert_eq!(bus.stored().len(), 1);
        assert_eq!(bus.writes().iter().filter(|w| w.name == RULES).count(), 1);
    }
}

#[tokio::test]
async fn a_passing_hub_error_is_retried_within_the_request() {
    let journal = "doc.rules.journal".to_string();
    for (point, after, value, state) in [
        (journal.clone(), 0, 4, "changed"),
        (RULES.into(), 0, 4, "changed"),
        // The first change takes sequences 1 to 5, the second's journal entry 6.
        (runbook::revision_key(7), 0, 4, "changed"),
        ("evt.rules.changed".into(), 0, 4, "changed"),
        (store::receipt("edit"), 0, 4, "changed"),
        (journal.clone(), 1, 4, "changed"),
        (journal.clone(), 0, 3, "unchanged"),
        (store::receipt("edit"), 0, 3, "unchanged"),
        (journal, 1, 3, "unchanged"),
    ] {
        let (bus, clock) = MemoryHub::scripted();
        let ctx = context(&bus);
        ok(&ctx, &set("first", "tasks_in_hand", json!(3))).await;
        // The hub is back only as the caller's wait ends.
        let mut req = set("edit", "tasks_in_hand", json!(value));
        req.env.until = Some(clock.now() + chrono::Duration::seconds(1));
        bus.cut(&point, after);
        let mut asked = Rules.request(&ctx, &req);
        assert!((&mut asked).now_or_never().is_none(), "{point} {after}");
        clock.advance(chrono::Duration::seconds(1));
        let reply = asked.await;
        assert_eq!(reply.state, State::Done, "{point} {after}: {reply:?}");
        let value = reply.value.unwrap();
        assert_eq!(value["state"], state, "{point} {after}");
        let doc = ctx.hub.doc_get(RULES).await.unwrap().unwrap();
        assert_eq!(value["revision"], doc.revision.0, "{point} {after}");
        let changes = if state == "changed" { 2 } else { 1 };
        let log = store::log(ctx.hub.as_ref()).await.unwrap();
        assert_eq!(log.len(), changes, "{point} {after}");
        assert_eq!(bus.stored().len(), changes, "{point} {after}");
        let written = bus.writes().iter().filter(|w| w.name == RULES).count();
        assert_eq!(written, changes, "{point} {after}");
    }
}

#[tokio::test]
async fn lost_races_are_retried_within_the_request() {
    let (bus, clock) = MemoryHub::scripted();
    let ctx = context(&bus);
    ok(&ctx, &set("first", "tasks_in_hand", json!(1))).await;
    let late = set("late", "tasks_in_hand", json!(99));
    let mut asked = Rules.request(&ctx, &late);
    let mut gate = bus.gate("put:doc.rules.journal");
    for n in 0..ATTEMPTS {
        assert!((&mut asked).now_or_never().is_none());
        let rival = set(&format!("rival-{n}"), "tasks_in_hand", json!(n + 2));
        ok(&ctx, &rival).await;
        // Hold the next attempt too, but not the one after the wait.
        let held = gate;
        gate = match n + 1 < ATTEMPTS {
            true => bus.gate("put:doc.rules.journal"),
            false => held.clone(),
        };
        held.open();
    }
    assert!((&mut asked).now_or_never().is_none());
    clock.advance(chrono::Duration::seconds(1));
    assert_eq!(asked.await.value.unwrap()["state"], "changed");
    assert_eq!(current(&ctx).await["tasks_in_hand"], 99);
    let log = store::log(ctx.hub.as_ref()).await.unwrap();
    assert_eq!(log.len(), ATTEMPTS + 2);
}

#[tokio::test]
async fn a_failed_read_of_a_revert_is_not_recorded_as_stale() {
    let (bus, clock) = MemoryHub::scripted();
    let ctx = context(&bus);
    let first = ok(&ctx, &set("first", "tasks_in_hand", json!(1))).await;
    ok(&ctx, &set("second", "tasks_in_hand", json!(2))).await;
    ok(&ctx, &set("third", "tasks_in_hand", json!(1))).await;
    let n = first["revision"].as_u64().unwrap();
    let away = fault::FailOnce::new(ctx.hub.clone());
    away.arm(&format!("get:{}", runbook::revision_key(n)), 0, false);
    let mut undo = revert("undo", &first["revision"]);
    undo.body["if_revision"] = first["revision"].clone();
    let mut asked = Box::pin(store::request(away.as_ref(), &undo));
    assert!((&mut asked).now_or_never().is_none());
    assert!(away.fired());
    clock.advance(chrono::Duration::seconds(1));
    assert_eq!(asked.await.unwrap().value.unwrap()["state"], "unchanged");
}

#[tokio::test]
async fn if_revision_refuses_a_stale_writer_and_converges_on_retry() {
    let (bus, ctx) = fixture();
    let initial = ok(&ctx, &set("first", "tasks_in_hand", json!(2))).await;
    let mut a = set("a", "tasks_in_hand", json!(3));
    a.body["if_revision"] = initial["revision"].clone();
    let mut b = set("b", "tasks_in_hand", json!(4));
    b.body["if_revision"] = initial["revision"].clone();
    let gate = bus.gate("put:doc.rules.journal");
    let (stale, won) = tokio::join!(ok(&ctx, &a), async {
        gate.reached().await;
        let won = ok(&ctx, &b).await;
        gate.open();
        won
    });
    assert_eq!(
        stale["stale"],
        json!({"expected":initial["revision"],"current":won["revision"]})
    );
    assert_eq!(current(&ctx).await["tasks_in_hand"], 4);
    a.env.id = "retry".into();
    a.body["if_revision"] = won["revision"].clone();
    assert_eq!(ok(&ctx, &a).await["state"], "changed");
    assert_eq!(ok(&ctx, &b).await, won);
    b.body["value"] = json!(99);
    refuse(&ctx, &b).await;
    assert_eq!(current(&ctx).await["tasks_in_hand"], 3);
}

#[tokio::test]
async fn state_commands() {
    let (_, ctx) = fixture();
    for (id, key, n) in [("first", "demo.one", 2), ("second", "demo", 4)] {
        ok(
            &ctx,
            &controller(set(id, &format!("fleet.open_prs.{key}"), json!(n))),
        )
        .await;
    }
    assert_eq!(
        current(&ctx).await["fleet"]["open_prs"],
        json!({"demo.one":2,"demo":4})
    );
    refuse(&ctx, &set("map", "fleet.open_prs", json!({}))).await;
    refuse(&ctx, &set("bad", "fleet.open_prs.demo", json!(-1))).await;
    refuse(&ctx, &set("gate", "gate", json!({}))).await;
    ok(&ctx, &set("del", "fleet.open_prs.demo", Value::Null)).await;
    assert_eq!(
        current(&ctx).await["fleet"]["open_prs"],
        json!({"demo.one":2})
    );
}

#[tokio::test]
async fn owner_only_across_replacement_removal_and_revert() {
    let (_, ctx) = fixture();
    let before = ok(&ctx, &controller(set("init", "tasks_in_hand", json!(1)))).await;
    let mut row = set("hosts", "fleet.bridge_hosts.build-a", json!(["ctrl"]));
    refuse(&ctx, &controller(row.clone())).await;
    let hosts = json!({"bridge_hosts":{"build-a":["ctrl"]},"feature_intake":true});
    refuse(&ctx, &controller(set("add", "fleet", hosts.clone()))).await;
    row.env.id = "operator-hosts".into();
    ok(&ctx, &row).await;
    let mut update = controller(set("update", "fleet", hosts.clone()));
    ok(&ctx, &update).await;
    assert_eq!(current(&ctx).await["fleet"], hosts);
    update.env.id = "stale".into();
    update.body["if_revision"] = before["revision"].clone();
    update.body["value"]["feature_intake"] = json!(false);
    assert_eq!(ok(&ctx, &update).await["state"], "stale");
    for mut m in [
        set(
            "change",
            "fleet",
            json!({"bridge_hosts":{"build-a":["other"]}}),
        ),
        set("replace", "fleet", json!({})),
        set("drop", "fleet", Value::Null),
        set("seat", "seat", json!([])),
        message(
            "operator",
            "undo",
            json!({"by":"owner","reason":"undo","revert":before["revision"]}),
        ),
    ] {
        refuse(&ctx, &controller(m.clone())).await;
        m.env.id.push_str("-conditional");
        m.body["if_revision"] = before["revision"].clone();
        refuse(&ctx, &controller(m)).await;
    }
    let mut m = controller(set("role", "tasks_in_hand", json!(5)));
    m.env.role = Some("reviewer".into());
    refuse(&ctx, &m).await;
    m.env.sender = "other".into();
    m.env.role = Some("controller".into());
    refuse(&ctx, &m).await;
}

fn from(sender: &str, mut m: Message) -> Message {
    m.env.sender = sender.into();
    m
}
/// Asked by unit owner, after the owner's tap.
fn tapped(m: Message) -> Message {
    let mut m = from("owner", m);
    m.body["tapped"] = json!(true);
    m
}
fn revert(id: &str, revision: &Value) -> Message {
    message(
        "operator",
        id,
        json!({"by":"op","reason":"undo","revert":revision}),
    )
}
// A refusal leaves the document, its revision and its history as they were.
async fn refuse_intact(ctx: &Ctx, m: &Message) {
    let log = store::log(ctx.hub.as_ref()).await.unwrap();
    let revision = ctx.hub.doc_get(RULES).await.unwrap().map(|d| d.revision);
    refuse(ctx, m).await;
    let mut stale = m.clone();
    stale.env.id = format!("{}-stale", m.env.id);
    stale.body["if_revision"] = json!(0);
    refuse(ctx, &stale).await;
    assert_eq!(store::log(ctx.hub.as_ref()).await.unwrap(), log);
    assert_eq!(
        ctx.hub.doc_get(RULES).await.unwrap().map(|d| d.revision),
        revision
    );
}

#[tokio::test]
async fn each_owner_field_changes_only_through_an_owner_channel() {
    let ctx = with_model().await;
    assert_eq!(
        Rules.handle(&ctx, &login("b", 2, true)).await,
        Handled::Done
    );
    let account = current(&ctx).await["accounts"]["a"].clone();
    let rule = fleet()["screen_rules"]["r1"].clone();
    let mut retired = rule.clone();
    retired["retired_at"] = json!("20261218T123000Z");
    let place = json!({"repo":"hgl-ai","path":"context/implementor"});
    let mut actions = json!(fleet::default_owner_only());
    actions[0] = json!("release tags only");
    let cases = [
        ("runbook", fleet()["runbook"].clone()),
        ("seat", json!([control()])),
        ("context.layers.implementor", place.clone()),
        (
            "context",
            json!({"layers":{"implementor":place},"distil":["architect"]}),
        ),
        ("screen_rules.r1", rule.clone()),
        ("screen_rules", json!({"r1":retired})),
        ("accounts.b", account.clone()),
        ("fleet.bridge_hosts.build-a", json!(["control"])),
        ("fleet", json!({"bridge_hosts":{"build-b":["control"]}})),
        ("fleet", json!({"owner_only":actions})),
        ("builder.step_growth_percent.build-1", json!(50)),
        ("builder", json!({"step_growth_percent":{"build-1":25}})),
        ("tester.step_pool_gib.test-1", json!(96)),
        ("tester", json!({"step_pool_gib":{"test-1":48}})),
    ];
    for (i, (key, value)) in cases.into_iter().enumerate() {
        let m = set(&format!("c{i}"), key, value);
        refuse_intact(&ctx, &controller(m.clone())).await;
        let mut m = if i % 2 == 0 { m } else { tapped(m) };
        m.env.id.push_str("-allowed");
        let done = ok(&ctx, &m).await;
        assert_eq!(done["state"], "changed", "{key} from {}", m.env.sender);
    }
    // Every owner field is now set: a controller may neither clear nor
    // replace one, and an owner's identical write is no revision.
    let doc = current(&ctx).await;
    for (key, value) in [
        ("runbook", Value::Null),
        ("seat", Value::Null),
        ("context", json!({})),
        ("screen_rules", json!({})),
        ("accounts.b", Value::Null),
        ("fleet", json!({})),
        ("builder", json!({})),
        ("builder.step_growth_percent.build-1", Value::Null),
        ("tester", json!({})),
        ("tester.step_pool_gib.test-1", Value::Null),
    ] {
        refuse_intact(&ctx, &controller(set(&format!("clear-{key}"), key, value))).await;
    }
    for key in [
        "runbook",
        "seat",
        "context",
        "screen_rules",
        "accounts",
        "fleet",
        "builder",
        "tester",
    ] {
        let same = ok(&ctx, &set(&format!("same-{key}"), key, doc[key].clone())).await;
        assert_eq!(same["state"], "unchanged", "{key}");
    }
    // The controller still tunes an account's limits, not its placement.
    let mut limits = account.clone();
    limits["workers"] = json!(2);
    ok(
        &ctx,
        &controller(set("limits", "accounts.a", limits.clone())),
    )
    .await;
    for field in ["host", "user", "runtime"] {
        let mut moved = limits.clone();
        moved[field] = json!("other");
        let edit = controller(set(&format!("move-{field}"), "accounts.a", moved));
        refuse_intact(&ctx, &edit).await;
    }
    refuse_intact(&ctx, &controller(set("drop", "accounts", Value::Null))).await;
    assert_eq!(current(&ctx).await["accounts"]["a"], limits);
}

#[tokio::test]
async fn the_controller_neither_sets_a_step_figure_nor_reverts_past_one() {
    for section in ["builder", "tester"] {
        let (_, ctx) = fixture();
        let first = ok(&ctx, &controller(set("one", "tasks_in_hand", json!(1)))).await;
        let key = format!("{section}.step_pool_gib.host-a");
        let figure = set("figure", &key, json!(96));
        let refused = Rules.request(&ctx, &controller(figure.clone())).await;
        assert_eq!(refused.state, State::Refused);
        let why = format!("only the owner and the operator may set {key}");
        assert!(format!("{refused:?}").contains(&why), "{refused:?}");
        ok(&ctx, &figure).await;
        refuse_intact(&ctx, &controller(revert("undo", &first["revision"]))).await;
        assert_eq!(
            current(&ctx).await[section],
            json!({"step_pool_gib":{"host-a":96}})
        );
        // Its own keys stay open beside the figure.
        ok(&ctx, &controller(set("two", "tasks_in_hand", json!(2)))).await;
    }
}

/// hgl-ai#3311: the edit of one host needs the figure's own words in the schema.
#[tokio::test]
async fn the_step_peaks_kept_are_set_by_host_up_to_their_bound() {
    let (_, ctx) = fixture();
    let kept = |id: &str, n: u32| set(id, "builder.step_peaks_kept.build-1", json!(n));
    ok(&ctx, &kept("most", 1000)).await;
    refuse(&ctx, &kept("past", 1001)).await;
    assert_eq!(
        current(&ctx).await["builder"],
        json!({"step_peaks_kept":{"build-1":1000}})
    );
}

#[tokio::test]
async fn test_slots_edit_one_repository_on_one_host() {
    let (_, ctx) = fixture();
    let key = "builder.test_slots.build-1.demo.lib";
    ok(&ctx, &set("one", key, json!(2))).await;
    ok(
        &ctx,
        &set("two", "builder.test_slots.build-1.demo", json!(0)),
    )
    .await;
    refuse(&ctx, &controller(set("denied", key, json!(3)))).await;
    refuse(&ctx, &set("negative", key, json!(-1))).await;
    refuse(
        &ctx,
        &set("host", "builder.test_slots.bad_host.demo", json!(1)),
    )
    .await;
    refuse(
        &ctx,
        &set("missing", "builder.test_slots.build-1", json!(1)),
    )
    .await;
    let invalid = json!({"test_slots":{"build-1":{"bad/repo":1}}});
    refuse(&ctx, &set("section", "builder", invalid)).await;
    assert_eq!(
        current(&ctx).await["builder"]["test_slots"],
        json!({"build-1":{"demo.lib":2,"demo":0}})
    );
    ok(&ctx, &set("clear", key, Value::Null)).await;
    assert_eq!(
        current(&ctx).await["builder"]["test_slots"],
        json!({"build-1":{"demo":0}})
    );
}

#[tokio::test]
async fn a_step_map_keeps_its_whole_host_row() {
    let (_, ctx) = fixture();
    let row = json!({"compile.lib":2});
    ok(
        &ctx,
        &set("jobs", "builder.jobs_by_step.host-1", row.clone()),
    )
    .await;
    refuse(
        &ctx,
        &set("step", "builder.jobs_by_step.host-1.compile.lib", json!(3)),
    )
    .await;
    assert_eq!(
        current(&ctx).await["builder"]["jobs_by_step"]["host-1"],
        row
    );
}

#[tokio::test]
async fn rules_set_and_clear_pairs_at_the_v1_limit() {
    let (bus, ctx) = fixture();
    bus.only("req.rules.set", &["operator"]);
    let service = start(Arc::new(bus.connect("rules"))).await.unwrap();
    let operator = bus.connect("operator");
    let host = "h".repeat(32);
    let repo = format!("demo.{}", "r".repeat(62));
    for (section, field, value) in [
        ("roles", "author_cargo", json!(false)),
        ("builder", "test_slots", json!(2)),
    ] {
        let key = format!("{section}.{field}.{host}.{repo}");
        for input in [value, Value::Null] {
            let args = [
                "rules",
                "set",
                &key,
                &input.to_string(),
                "--reason",
                "adjust",
            ]
            .map(String::from);
            let done = command::run(&operator, &args, None).await.unwrap();
            assert_eq!(done.value["state"], "changed");
            let doc = store::current(ctx.hub.as_ref()).await.unwrap();
            assert_eq!(doc.value[section][field][&host][&repo], input);
            let id = format!("rules-rev-{}", doc.revision);
            let event = ctx.hub.fetch(&id).await.unwrap().unwrap();
            assert_eq!(event.env.v, 1);
            assert_eq!(event.body["keys"], json!([key]));
        }
    }
    service.stop().await.unwrap();
}

#[tokio::test]
async fn an_oversized_pair_is_refused_before_sending_the_request() {
    let (bus, ctx) = fixture();
    let operator = bus.connect("operator");
    let host = "h".repeat(32);
    let repo = "r".repeat(68);
    for (field, value) in [("roles.author_cargo", "false"), ("builder.test_slots", "2")] {
        let key = format!("{field}.{host}.{repo}");
        let expected = format!("{key} has 101 characters in HOST.REPO, limit 100");
        for input in [value, "null"] {
            let args = ["rules", "set", &key, input, "--reason", "adjust"].map(String::from);
            let err = command::run(&operator, &args, None).await.unwrap_err();
            assert_eq!(err.to_string(), expected);
        }
        let request = set("long", &key, Value::Null);
        let args = ["rules", "set"].map(String::from);
        let err = command::run(&operator, &args, Some(&request.body))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), expected);
        let reply = Rules.request(&ctx, &request).await;
        assert_eq!(reply.state, State::Refused);
        assert_eq!(reply.reason.as_deref(), Some(expected.as_str()));
    }
    assert!(bus.sent_calls().is_empty());
}

#[tokio::test]
async fn author_cargo_edits_one_repository_and_keeps_the_other_entries() {
    let (_, ctx) = fixture();
    let row = "roles.author_cargo.host-1";
    let key = "roles.author_cargo.host-1.demo.lib";
    ok(&ctx, &set("row", row, json!({"demo":true}))).await;
    ok(&ctx, &set("off", key, json!(false))).await;
    ok(
        &ctx,
        &set("other", "roles.author_cargo.host-2.demo.lib", json!(true)),
    )
    .await;
    refuse(&ctx, &controller(set("denied", key, json!(true)))).await;
    assert_eq!(
        current(&ctx).await["roles"]["author_cargo"],
        json!({"host-1":{"demo":true,"demo.lib":false},"host-2":{"demo.lib":true}})
    );
    ok(&ctx, &set("clear", key, Value::Null)).await;
    assert_eq!(
        current(&ctx).await["roles"]["author_cargo"],
        json!({"host-1":{"demo":true},"host-2":{"demo.lib":true}})
    );
    ok(
        &ctx,
        &set("last", "roles.author_cargo.host-1.demo", Value::Null),
    )
    .await;
    assert_eq!(
        current(&ctx).await["roles"]["author_cargo"],
        json!({"host-2":{"demo.lib":true}})
    );
    let unchanged = ok(&ctx, &set("again", key, Value::Null)).await;
    assert_eq!(unchanged["state"], "unchanged");
}

#[tokio::test]
async fn a_legacy_repository_can_stay_or_go_but_cannot_change_or_return() {
    let (_, ctx) = fixture();
    let row = "roles.author_cargo.host-1";
    let stored = json!({"roles":{"author_cargo":{"host-1":{"bad/repo":false}}}});
    ctx.hub.doc_create(RULES, stored).await.unwrap();

    ok(&ctx, &set("other", "tasks_in_hand", json!(2))).await;
    ok(
        &ctx,
        &set("sibling", "roles.author_cargo.host-1.demo", json!(true)),
    )
    .await;
    let expected = json!({"bad/repo":false,"demo":true});
    assert_eq!(
        current(&ctx).await["roles"]["author_cargo"]["host-1"],
        expected
    );
    refuse(
        &ctx,
        &set("change", row, json!({"bad/repo":true,"demo":true})),
    )
    .await;
    ok(&ctx, &set("remove", row, json!({"demo":true}))).await;
    refuse(&ctx, &set("restore", row, expected)).await;
}

#[tokio::test]
async fn host_repository_refusals_name_the_key_and_expected_input() {
    let (_, ctx) = fixture();
    for (id, key, value, expected) in [
        (
            "missing",
            "roles.author_cargo.host-1",
            json!(false),
            "roles.author_cargo.HOST.REPO",
        ),
        (
            "host",
            "roles.author_cargo.bad_host.demo",
            json!(false),
            "host name",
        ),
        (
            "repo",
            "roles.author_cargo.host-1.",
            Value::Null,
            "repository name",
        ),
        (
            "row",
            "roles.author_cargo.host-1",
            json!({"demo":"false"}),
            "a map of repository names to true or false",
        ),
        (
            "text",
            "roles.author_cargo.host-1.demo",
            json!("false"),
            "true or false",
        ),
        (
            "number",
            "roles.author_cargo.host-1.demo",
            json!(0),
            "true or false",
        ),
        (
            "slots",
            "builder.test_slots.host-1.demo",
            json!(-1),
            "integer from 0 to 4294967295",
        ),
    ] {
        let reply = Rules.request(&ctx, &set(id, key, value)).await;
        assert_eq!(reply.state, State::Refused);
        let reason = reply.reason.unwrap();
        assert!(
            reason.contains(key) && reason.contains(expected),
            "{reason}"
        );
    }
    refuse(
        &ctx,
        &set(
            "section",
            "roles",
            json!({"author_cargo":{"host-1":{"bad/repo":false}}}),
        ),
    )
    .await;
}

#[tokio::test]
async fn a_builder_figure_is_set_only_for_a_host_name() {
    let (_, ctx) = fixture();
    let figure = "builder.step_backfill_seconds";
    ok(&ctx, &set("host", &format!("{figure}.build-1"), json!(60))).await;
    for host in ["build_1", "Build-1", "-build", "build.1"] {
        let one = set(
            &format!("one-{host}"),
            &format!("{figure}.{host}"),
            json!(60),
        );
        let refused = Rules.request(&ctx, &one).await;
        assert!(
            format!("{refused:?}").contains("builder.step_backfill_seconds needs a host name"),
            "{host}: {refused:?}"
        );
        refuse(&ctx, &one).await;
        let section = json!({"step_backfill_seconds":{"build-1":60,host:60}});
        refuse(&ctx, &set(&format!("section-{host}"), "builder", section)).await;
    }
    // A figure of a later version keeps its own keys.
    let section = json!({"step_backfill_seconds":{"build-2":60},"step_later":{"build_1":1}});
    ok(&ctx, &set("later", "builder", section.clone())).await;
    assert_eq!(current(&ctx).await["builder"], section);
}

/// Earlier versions stored such keys.
#[tokio::test]
async fn a_stored_bad_builder_host_can_be_removed_and_blocks_no_other_edit() {
    let (_, ctx) = fixture();
    let stored =
        json!({"builder":{"step_backfill_seconds":{"build-1":60,"build_1":60,"build_2":60}}});
    ctx.hub.doc_create(RULES, stored).await.unwrap();
    let bad = "builder.step_backfill_seconds.build_1";
    ok(&ctx, &set("other", "tasks_in_hand", json!(2))).await;
    refuse(&ctx, &set("change", bad, json!(90))).await;
    ok(&ctx, &set("remove", bad, Value::Null)).await;
    assert_eq!(
        current(&ctx).await["builder"],
        json!({"step_backfill_seconds":{"build-1":60,"build_2":60}})
    );
    refuse(&ctx, &set("again", bad, json!(60))).await;
    let good = json!({"step_backfill_seconds":{"build-1":60}});
    ok(&ctx, &set("section", "builder", good.clone())).await;
    assert_eq!(current(&ctx).await["builder"], good);
}

/// hgl-ai#8511: the figures come from the schema, so that the next one is covered too.
#[tokio::test]
async fn a_figure_by_host_and_repository_takes_no_repository_that_cannot_exist() {
    let (_, ctx) = fixture();
    let mut seen = Vec::new();
    for section in ["builder", "roles"] {
        for (figure, shape) in validate::map(&schema::sections()[section]["properties"]) {
            let Some(of_name) = shape["additionalProperties"].get("additionalProperties") else {
                continue;
            };
            let below = validate::below_host(shape);
            assert!(
                below.is_some(),
                "{section}.{figure}: its description must say what is below the host"
            );
            if below != Some(validate::Below::Repository) {
                continue;
            }
            let value = match of_name["type"].as_str() {
                Some("boolean") => json!(true),
                Some("integer") => json!(1),
                Some("array") => json!([]),
                kind => panic!("{section}.{figure}: give {kind:?} a value here"),
            };
            let good = json!({figure:{"host-1":{"demo.lib":value}}});
            ok(&ctx, &set(&format!("good-{figure}"), section, good.clone())).await;
            let bad = json!({figure:{"host-1":{"demo.lib":value,"bad/repo":value}}});
            let edit = set(&format!("bad-{figure}"), section, bad);
            let refused = Rules.request(&ctx, &edit).await;
            assert_eq!(refused.state, State::Refused, "{section}.{figure}");
            let why = format!("invalid repository name in {section}.{figure}");
            assert!(format!("{refused:?}").contains(&why), "{refused:?}");
            assert_eq!(current(&ctx).await[section], good);
            seen.push(figure.as_str());
        }
    }
    for figure in [
        "test_slots",
        "author_steps",
        "author_step_slots",
        "cargo_incremental",
        "rust_seed_gib",
        "author_cargo",
    ] {
        assert!(seen.contains(&figure), "{figure}");
    }
}

/// Earlier versions stored such names.
#[tokio::test]
async fn a_stored_bad_repository_can_be_removed_and_blocks_no_other_edit() {
    let (_, ctx) = fixture();
    let stored = json!({"builder":{"cargo_incremental":{"host-1":{"bad/repo":true}}}});
    ctx.hub.doc_create(RULES, stored).await.unwrap();
    let host = "builder.cargo_incremental.host-1";
    ok(&ctx, &set("other", "tasks_in_hand", json!(2))).await;
    let beside = json!({"bad/repo":true,"demo":true});
    ok(&ctx, &set("beside", host, beside)).await;
    refuse(&ctx, &set("change", host, json!({"bad/repo":false}))).await;
    ok(&ctx, &set("remove", host, json!({"demo":true}))).await;
    refuse(&ctx, &set("again", host, json!({"bad/repo":true}))).await;
    assert_eq!(
        current(&ctx).await["builder"],
        json!({"cargo_incremental":{"host-1":{"demo":true}}})
    );
}

/// By its contract the key of an edit cannot name such a repository, so a write of the
/// section removes it.
#[tokio::test]
async fn a_stored_bad_test_slots_repository_goes_with_a_write_of_the_section() {
    let (_, ctx) = fixture();
    let stored = json!({"builder":{"test_slots":{"host-1":{"bad/repo":1,"demo":2}}}});
    ctx.hub.doc_create(RULES, stored).await.unwrap();
    let pair = |repo: &str| format!("builder.test_slots.host-1.{repo}");
    ok(&ctx, &set("beside", &pair("demo"), json!(3))).await;
    refuse(&ctx, &set("pair", &pair("bad/repo"), Value::Null)).await;
    let good = json!({"test_slots":{"host-1":{"demo":3}}});
    ok(&ctx, &set("section", "builder", good.clone())).await;
    assert_eq!(current(&ctx).await["builder"], good);
}

#[tokio::test]
async fn a_controller_revert_keeps_the_owner_fields_or_is_refused() {
    let (_, ctx) = fixture();
    let first = ok(&ctx, &set("cap", "tasks_in_hand", json!(1))).await;
    let rule = fleet()["screen_rules"]["r1"].clone();
    ok(&ctx, &set("rule", "screen_rules.r1", rule)).await;
    let ruled = ok(&ctx, &controller(set("cap2", "tasks_in_hand", json!(2)))).await;
    ok(&ctx, &controller(set("cap3", "tasks_in_hand", json!(3)))).await;
    ok(&ctx, &set("book", "runbook", fleet()["runbook"].clone())).await;
    // Back past the owner's runbook and screen rule: refused whole.
    for to in [&first, &ruled] {
        refuse_intact(
            &ctx,
            &controller(revert(&format!("undo-{}", to["revision"]), &to["revision"])),
        )
        .await;
    }
    assert_eq!(current(&ctx).await["tasks_in_hand"], 3);
    // An owner change since then is the same for every reader: allowed.
    ok(&ctx, &set("unbook", "runbook", Value::Null)).await;
    let back = ok(
        &ctx,
        &controller(revert("undo-after-unbook", &ruled["revision"])),
    )
    .await;
    assert_eq!(back["state"], "changed");
    assert_eq!(current(&ctx).await["tasks_in_hand"], 2);
    let log = store::log(ctx.hub.as_ref()).await.unwrap();
    assert_eq!(log.last().unwrap()["keys"], json!(["tasks_in_hand"]));
    // The owner may revert the screen rule away.
    ok(&ctx, &tapped(revert("owner", &first["revision"]))).await;
    assert!(current(&ctx).await.get("screen_rules").is_none());
}

// r15 on #2918: an owner edit that leaves only nested defaults behind
// still lets the controller revert its own change; a real one does not.
#[tokio::test]
async fn a_controller_revert_compares_nested_owner_defaults_by_effective_value() {
    let core = json!({"repo":"hgl-ai","path":"context/core"});
    let place = json!({"repo":"hgl-ai","path":"context/implementor"});
    let rule = fleet()["screen_rules"]["r1"].clone();
    assert!(rule.get("mode").is_none());
    let mut shadow = rule.clone();
    shadow["mode"] = json!("shadow");
    let mut reply = shadow.clone();
    reply["reply"] = json!("");
    let mut changed = rule.clone();
    changed["when"] = json!("a different policy");
    type Edits = Vec<(&'static str, Value)>;
    let cases: [(Value, Edits, bool); 6] = [
        (
            json!({"context":{"core":core}}),
            vec![
                ("context.layers.implementor", place.clone()),
                ("context.layers.implementor", Value::Null),
            ],
            true,
        ),
        (
            json!({"context":{"core":core}}),
            vec![("context.layers.implementor", place.clone())],
            false,
        ),
        (
            json!({"screen_rules":{"r1":rule}}),
            vec![("screen_rules.r1", shadow)],
            true,
        ),
        (
            json!({"screen_rules":{"r1":rule}}),
            vec![("screen_rules.r1", reply)],
            true,
        ),
        (
            json!({"screen_rules":{"r1":rule}}),
            vec![("screen_rules.r1", changed)],
            false,
        ),
        (
            json!({"runbook":fleet()["runbook"]}),
            vec![("runbook", {
                let mut b = fleet()["runbook"].clone();
                b["text"] = json!("- A different standing rule.\n");
                b
            })],
            false,
        ),
    ];
    for (i, (start, edits, allowed)) in cases.into_iter().enumerate() {
        let (_, ctx) = fixture();
        for (key, value) in start.as_object().unwrap() {
            ok(&ctx, &set("start", key, value.clone())).await;
        }
        let saved = ok(&ctx, &set("one", "tasks_in_hand", json!(1))).await;
        ok(&ctx, &controller(set("two", "tasks_in_hand", json!(2)))).await;
        for (n, (key, value)) in edits.into_iter().enumerate() {
            ok(&ctx, &set(&format!("owner{n}"), key, value)).await;
        }
        let undo = controller(revert("undo", &saved["revision"]));
        if allowed {
            assert_eq!(ok(&ctx, &undo).await["state"], "changed", "case {i}");
            assert_eq!(current(&ctx).await["tasks_in_hand"], 1, "case {i}");
        } else {
            refuse_intact(&ctx, &undo).await;
            assert_eq!(current(&ctx).await["tasks_in_hand"], 2, "case {i}");
        }
    }
}

#[tokio::test]
async fn controller_fleet_edits_compare_owner_fields_by_effective_value() {
    let (_, ctx) = fixture();
    ok(
        &ctx,
        &controller(set("plain", "fleet", json!({"feature_intake":true}))),
    )
    .await;
    // Explicitly empty hosts and the default owner-only list are no change.
    let defaults =
        json!({"feature_intake":true,"bridge_hosts":{},"owner_only":fleet::default_owner_only()});
    let same = ok(&ctx, &controller(set("defaults", "fleet", defaults))).await;
    assert_eq!(same["state"], "changed");
    let host = set("host", "fleet.bridge_hosts.build-a", json!(["b", "a"]));
    ok(&ctx, &tapped(host)).await;
    // Seats are a set: their order is no change.
    let reordered = json!({"feature_intake":false,"bridge_hosts":{"build-a":["a","b"]}});
    ok(&ctx, &controller(set("order", "fleet", reordered))).await;
    // Removing the last host leaves an empty map, which equals none.
    ok(
        &ctx,
        &set("last", "fleet.bridge_hosts.build-a", Value::Null),
    )
    .await;
    assert_eq!(current(&ctx).await["fleet"]["bridge_hosts"], json!({}));
    ok(
        &ctx,
        &controller(set("after", "fleet", json!({"feature_intake":true}))),
    )
    .await;
    let again = ok(
        &ctx,
        &controller(set("again", "fleet", json!({"feature_intake":true}))),
    )
    .await;
    assert_eq!(again["state"], "unchanged");
    ok(
        &ctx,
        &controller(set("cap", "fleet.open_prs.demo", json!(3))),
    )
    .await;
    assert_eq!(
        current(&ctx).await["fleet"],
        json!({"feature_intake":true,"open_prs":{"demo":3}})
    );
    // An edit that changes an owner field with an ordinary one is refused whole.
    let mixed = json!({"feature_intake":false,"open_prs":{"demo":3},"owner_only":["release tags"]});
    refuse_intact(&ctx, &controller(set("mixed", "fleet", mixed))).await;
    refuse_intact(
        &ctx,
        &controller(set("owner_only", "fleet.owner_only", json!(["x"]))),
    )
    .await;
    assert_eq!(current(&ctx).await["fleet"]["feature_intake"], true);
}

#[tokio::test]
async fn controller_topics_are_distinct_request_senders() {
    let (_, ctx) = fixture();
    let mut m = controller(set("topic", "tasks_in_hand", json!(2)));
    m.env.seat = None;
    refuse(&ctx, &m).await;
    m.env.seat_parts = Some(
        hub::Seat::Worker {
            role: "implementor".into(),
            repo: "demo".into(),
            issue: 1,
        }
        .into(),
    );
    refuse(&ctx, &m).await;
    let topic = |issue| {
        hub::Seat::Topic {
            name: "control".into(),
            repo: "demo".into(),
            issue,
        }
        .into()
    };
    m.env.seat_parts = Some(topic(1));
    m.env.check().unwrap();
    ok(&ctx, &m).await;
    assert!(Rules.request(&ctx, &m).await.repeated);
    m.env.seat_parts = Some(topic(2));
    refuse(&ctx, &m).await;
}

/// The last change's actor, and each hold's id and author.
async fn actors(ctx: &Ctx) -> (Value, Value) {
    let event = store::log(ctx.hub.as_ref()).await.unwrap().pop().unwrap();
    let doc = current(ctx).await;
    let holds = doc["dispatch_hold"]["holds"].as_array();
    let by = holds
        .into_iter()
        .flatten()
        .map(|h| json!([h["id"], h["by"]]))
        .collect();
    (event["by"].clone(), by)
}

#[tokio::test]
async fn a_controllers_change_and_its_holds_carry_its_seats_name() {
    let (_, ctx) = fixture();
    let by = |name: &str, mut m: Message| {
        m.body["by"] = json!(name);
        m
    };
    let hold = |id: u64, by: &str| json!({"id":id,"host":"build-1","reason":"disk","by":by,"at":"20261218T160000Z"});

    let cap = controller(set("cap", "tasks_in_hand", json!(2)));
    ok(&ctx, &by("owner", cap)).await;
    assert_eq!(actors(&ctx).await, (json!("control"), json!([])));
    let event = store::log(ctx.hub.as_ref()).await.unwrap().pop().unwrap();
    assert!(
        !event["line"].as_str().unwrap().contains("owner"),
        "{event}"
    );

    // The operator's request keeps its own names.
    ok(&ctx, &set("h1", "dispatch_hold.1", hold(1, "lead"))).await;
    assert_eq!(actors(&ctx).await, (json!("op"), json!([[1, "lead"]])));

    let one = controller(set("h2", "dispatch_hold.2", hold(2, "deploy")));
    let added = ok(&ctx, &by("deploy", one)).await;
    let both = json!([[1, "lead"], [2, "control"]]);
    assert_eq!(actors(&ctx).await, (json!("control"), both.clone()));

    // In a whole section no `by` of the body counts, for a hold in force or an added one.
    let mut section = json!({"next":3,"holds":[hold(1, "owner"), hold(2, "deploy")]});
    let same = controller(set("same", "dispatch_hold", section.clone()));
    assert_eq!(ok(&ctx, &same).await["state"], "unchanged");
    assert_eq!(actors(&ctx).await.1, both);
    section["holds"]
        .as_array_mut()
        .unwrap()
        .push(hold(3, "deploy"));
    ok(&ctx, &controller(set("more", "dispatch_hold", section))).await;
    let three = json!([[1, "lead"], [2, "control"], [3, "control"]]);
    assert_eq!(actors(&ctx).await, (json!("control"), three));

    // A clear leaves the other holds as they were.
    let before = current(&ctx).await["dispatch_hold"]["holds"].clone();
    let clear = controller(set("clear", "dispatch_hold.2", Value::Null));
    ok(&ctx, &by("owner", clear)).await;
    assert_eq!(actors(&ctx).await.0, json!("control"));
    let left = current(&ctx).await["dispatch_hold"]["holds"].clone();
    assert_eq!(left, json!([before[0], before[2]]));

    // A revert adds the holds that it restores. The one in force keeps its author.
    ok(&ctx, &set("lift", "dispatch_hold.3", Value::Null)).await;
    let undo = controller(revert("undo", &added["revision"]));
    ok(&ctx, &by("owner", undo)).await;
    let restored = json!([[1, "lead"], [4, "control"]]);
    assert_eq!(actors(&ctx).await, (json!("control"), restored));
    ok(&ctx, &set("gone", "dispatch_hold.1", Value::Null)).await;
    let undo = controller(revert("again", &added["revision"]));
    ok(&ctx, &undo).await;
    let holds = actors(&ctx).await.1;
    let holds = holds.as_array().unwrap();
    assert_eq!(holds.len(), 2);
    assert!(holds.iter().all(|h| h[1] == "control"), "{holds:?}");

    // A topic's name has its task, in at most 64 bytes.
    for (n, repo, name) in [
        (5, "demo".to_string(), "control-demo#7".to_string()),
        (6, "r".repeat(100), format!("control-{}…", "r".repeat(53))),
    ] {
        let mut m = controller(set(&format!("topic{n}"), "tasks_in_hand", json!(n)));
        m.env.seat = None;
        m.env.seat_parts = Some(
            hub::Seat::Topic {
                name: "control".into(),
                repo,
                issue: 7,
            }
            .into(),
        );
        ok(&ctx, &m).await;
        assert_eq!(actors(&ctx).await.0, json!(name));
    }

    let review = controller(set("review", "review", json!({})));
    let refused = Rules.request(&ctx, &by("owner", review)).await;
    assert_eq!(refused.state, State::Refused);
    let why = "only the owner and the operator may set review";
    assert!(format!("{refused:?}").contains(why), "{refused:?}");
}

#[tokio::test]
async fn deploy_can_only_manage_its_restart_hold_and_set_a_pin() {
    let (_, ctx) = fixture();
    let deploy = |id: &str, k: &str, v: Value| {
        message(
            "deploy",
            id,
            json!({"by":"deploy","reason":"reboot","value":v,"key":k}),
        )
    };
    let mut hold = fleet()["dispatch_hold"]["holds"][1].clone();
    hold["id"] = json!(1);
    ok(&ctx, &deploy("restart", "dispatch_hold.1", hold.clone())).await;
    let own = (json!("deploy"), json!([[1, "deploy"]]));
    assert_eq!(actors(&ctx).await, own);
    let pin = fleet()["pins"]["bridge"].clone();
    ok(&ctx, &deploy("pin", "pins.bridge", pin.clone())).await;
    refuse(&ctx, &deploy("lift", "pins.bridge", Value::Null)).await;
    refuse(&ctx, &deploy("replace", "pins", json!({"bridge":pin}))).await;
    refuse(&ctx, &deploy("cap", "tasks_in_hand", json!(8))).await;
    ok(&ctx, &deploy("end", "dispatch_hold.1", Value::Null)).await;
    hold["id"] = json!(2);
    hold["restart"] = json!(false);
    refuse(&ctx, &deploy("ordinary", "dispatch_hold.2", hold.clone())).await;
    ok(&ctx, &set("regular", "dispatch_hold.2", hold)).await;
    refuse(&ctx, &deploy("clear", "dispatch_hold.2", Value::Null)).await;
}

/// Deploy clears only a restart hold of its own name: one that comes back under the
/// controller's would hold the host for good.
#[tokio::test]
async fn a_controller_neither_adds_nor_brings_back_a_restart_hold() {
    let (_, ctx) = fixture();
    let deploy = |id: &str, key: &str, value: Value| {
        message(
            "deploy",
            id,
            json!({"by":"deploy","reason":"reboot","key":key,"value":value}),
        )
    };
    let mut hold = fleet()["dispatch_hold"]["holds"][1].clone();
    hold["id"] = json!(1);
    let held = ok(&ctx, &deploy("restart", "dispatch_hold.1", hold.clone())).await;

    // One in force stays through a controller's other changes and its revert.
    ok(&ctx, &controller(set("cap", "tasks_in_hand", json!(2)))).await;
    ok(&ctx, &controller(revert("calm", &held["revision"]))).await;
    assert_eq!(actors(&ctx).await.1, json!([[1, "deploy"]]));
    let mut moved = hold.clone();
    moved["host"] = json!("build-2");
    let moved = json!({"next":2,"holds":[moved]});
    refuse_intact(&ctx, &controller(set("move", "dispatch_hold", moved))).await;

    ok(&ctx, &deploy("end", "dispatch_hold.1", Value::Null)).await;
    let undo = revert("undo", &held["revision"]);
    let mut next = hold.clone();
    next["id"] = json!(2);
    for m in [
        undo.clone(),
        set("one", "dispatch_hold.2", next),
        set("all", "dispatch_hold", json!({"next":2,"holds":[hold]})),
    ] {
        let asked = controller(m.clone());
        let refused = format!("{:?}", Rules.request(&ctx, &asked).await);
        let why = "only the owner and the operator may set a restart hold";
        assert!(refused.contains(why), "{refused}");
        refuse_intact(&ctx, &asked).await;
        // Unit owner without a tap has the controller's rights.
        let mut m = from("owner", m);
        m.env.id.push_str("-table");
        refuse_intact(&ctx, &m).await;
    }

    // The operator's revert keeps deploy's name, so deploy can clear it.
    ok(&ctx, &revert("operator-undo", &held["revision"])).await;
    assert_eq!(actors(&ctx).await.1, json!([[2, "deploy"]]));
    ok(&ctx, &deploy("end2", "dispatch_hold.2", Value::Null)).await;
    assert_eq!(actors(&ctx).await.1, json!([]));
}

async fn hold_command(h: &dyn Hub, args: &[&str]) -> anyhow::Result<Value> {
    let args: Vec<String> = std::iter::once("hold")
        .chain(args.iter().copied())
        .map(String::from)
        .collect();
    Ok(command::run(h, &args, None).await?.value)
}

/// The last change's key, actor and reason, which must be an unset, and the holds left.
async fn last_unset(ctx: &Ctx) -> (Value, Vec<u64>) {
    let event = store::log(ctx.hub.as_ref()).await.unwrap().pop().unwrap();
    let rev = &event["revision"];
    let sent = ctx.hub.fetch(&format!("rules-rev-{rev}")).await.unwrap();
    assert_eq!(sent.unwrap().body, event);
    let key = event["keys"][0].as_str().unwrap();
    let verb = format!(" rules unset {key} (revision {rev}): ");
    assert!(event["line"].as_str().unwrap().contains(&verb), "{event}");
    let left = current(ctx).await["dispatch_hold"]["holds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["id"].as_u64().unwrap())
        .collect();
    (json!([key, event["by"], event["reason"]]), left)
}

#[tokio::test]
async fn hold_clears_are_recorded_as_an_unset_of_what_they_clear() {
    let (bus, ctx) = fixture();
    bus.only("req.rules.set", &["operator", "deploy"]);
    let service = start(Arc::new(bus.connect("rules"))).await.unwrap();
    let (operator, deploy) = (bus.connect("operator"), bus.connect("deploy"));
    for seat in ["w1", "w2", "w2", "w3", "w4"] {
        let set = ["set", "--seat", seat, "--reason", "disk", "--by", "lead"];
        hold_command(&operator, &set).await.unwrap();
    }

    // One hold by its id, under its own key and the caller's name and reason.
    let one = ["clear", "1", "--by", " lead ", "--reason", "disk\nchecked"];
    let gone = hold_command(&operator, &one).await.unwrap();
    assert_eq!(gone[0]["id"], 1);
    let (said, left) = last_unset(&ctx).await;
    assert_eq!(said[0], "dispatch_hold.1");
    assert_eq!(said[1], "lead");
    assert!(!said[2].as_str().unwrap().contains('\n'));
    assert_eq!(left, [2, 3, 4, 5]);

    // Each hold of a scope has an event of its own.
    let before = store::log(ctx.hub.as_ref()).await.unwrap().len();
    let scope = ["clear", "--seat", "w2", "--by", "lead"];
    let gone = hold_command(&operator, &scope).await.unwrap();
    assert_eq!(gone.as_array().unwrap().len(), 2);
    let log = store::log(ctx.hub.as_ref()).await.unwrap();
    let keys: Vec<_> = log[before..].iter().map(|e| e["keys"].clone()).collect();
    assert_eq!(
        keys,
        [json!(["dispatch_hold.2"]), json!(["dispatch_hold.3"])]
    );
    assert_eq!(last_unset(&ctx).await.1, [4, 5]);

    // An unknown id clears nothing, not even the known one beside it.
    assert!(hold_command(&operator, &["clear", "4", "9"]).await.is_err());
    for empty in ["--by", "--reason"] {
        let clear = ["clear", "4", empty, " "];
        assert!(hold_command(&operator, &clear).await.is_err());
    }
    assert_eq!(last_unset(&ctx).await.1, [4, 5]);

    // Deploy clears its own restart hold, and no other.
    let mut row = fleet()["dispatch_hold"]["holds"][1].clone();
    row["id"] = json!(6);
    let body = json!({"key":"dispatch_hold.6","value":row,"by":"deploy","reason":"reboot"});
    command::ask(&deploy, body).await.unwrap();
    let mine = ["clear", "6", "--by", "deploy", "--reason", "services up"];
    hold_command(&deploy, &mine).await.unwrap();
    let (said, left) = last_unset(&ctx).await;
    assert_eq!(said, json!(["dispatch_hold.6", "deploy", "services up"]));
    assert_eq!(left, [4, 5]);
    let other = ["clear", "4", "--by", "deploy"];
    assert!(hold_command(&deploy, &other).await.is_err());

    // All of them are one unset of the section. A second one changes nothing.
    let all = ["clear", "--all", "--by", "lead"];
    let gone = hold_command(&operator, &all).await.unwrap();
    assert_eq!(gone.as_array().unwrap().len(), 2);
    let (said, left) = last_unset(&ctx).await;
    assert_eq!(said, json!(["dispatch_hold", "lead", "hold cleared"]));
    assert!(left.is_empty());
    let before = ctx.hub.doc_get(RULES).await.unwrap();
    assert_eq!(hold_command(&operator, &all).await.unwrap(), json!([]));
    assert_eq!(ctx.hub.doc_get(RULES).await.unwrap(), before);
    service.stop().await.unwrap();
}

/// Rules, where each request comes from the controller's seat.
struct FromController;
#[async_trait::async_trait]
impl Unit for FromController {
    async fn request(&self, ctx: &Ctx, m: &Message) -> Reply {
        Rules.request(ctx, &controller(m.clone())).await
    }
}

#[tokio::test]
async fn hold_set_answers_with_the_hold_as_recorded() {
    let (bus, ctx) = fixture();
    bus.only("req.rules.set", &["operator"]);
    let hub = Arc::new(bus.connect("rules"));
    store::apply(hub.as_ref(), store::Input::Initialize)
        .await
        .unwrap();
    let service = Service::new("rules", "0", hub)
        .start(FromController)
        .await
        .unwrap();
    let args = ["hold", "set", "--all", "--reason", "disk", "--by", "deploy"].map(String::from);
    let done = command::run(&bus.connect("operator"), &args, None)
        .await
        .unwrap();
    assert_eq!(done.value["by"], "control");
    assert!(done.text.contains("(by control at "), "{}", done.text);
    let holds = current(&ctx).await["dispatch_hold"]["holds"].clone();
    assert_eq!(holds, json!([done.value]));
    service.stop().await.unwrap();
}

#[tokio::test]
async fn a_clear_goes_on_past_another_writers_change() {
    let (bus, ctx) = fixture();
    bus.only("req.rules.set", &["operator"]);
    let service = start(Arc::new(bus.connect("rules"))).await.unwrap();
    let operator = bus.connect("operator");
    for by in ["one", "two"] {
        let set = ["set", "--all", "--reason", "disk", "--by", by];
        hold_command(&operator, &set).await.unwrap();
    }
    // The service has the clear in hand when the other change lands.
    let gate = bus.gate("put:doc.rules.journal");
    let clear = ["clear", "1", "2", "--by", "lead"];
    let (gone, ()) = tokio::join!(hold_command(&operator, &clear), async {
        gate.reached().await;
        ok(&ctx, &set("between", "tasks_in_hand", json!(4))).await;
        gate.open();
    });
    assert_eq!(gone.unwrap().as_array().unwrap().len(), 2);
    let now = current(&ctx).await;
    assert_eq!(now["tasks_in_hand"], 4);
    assert_eq!(now["dispatch_hold"], json!({"next":3,"holds":[]}));
    service.stop().await.unwrap();
}

#[tokio::test]
async fn clearing_no_holds_is_unchanged_in_every_form_of_the_section() {
    for section in [
        None,
        Some(json!({})),
        Some(json!({"holds":[]})),
        Some(json!({"next":0,"holds":[]})),
        Some(json!({"next":7,"holds":[]})),
    ] {
        let (_, ctx) = fixture();
        let mut doc = json!({"tasks_in_hand":2});
        if let Some(section) = &section {
            doc["dispatch_hold"] = section.clone();
        }
        ctx.hub.doc_create(RULES, doc.clone()).await.unwrap();
        let clear = set("clear", "dispatch_hold", Value::Null);
        assert_eq!(ok(&ctx, &clear).await["state"], "unchanged", "{section:?}");
        assert_eq!(current(&ctx).await, doc);
        assert!(store::log(ctx.hub.as_ref()).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn restored_holds_are_renumbered_in_order_and_expire_once() {
    let (_, ctx) = fixture();
    let holds = fleet()["dispatch_hold"].clone();
    let rev = ok(&ctx, &set("add", "dispatch_hold", holds.clone())).await;
    assert_eq!(current(&ctx).await["dispatch_hold"]["next"], 10);
    ok(&ctx, &set("clear", "dispatch_hold.9", Value::Null)).await;
    let revert = message(
        "operator",
        "undo",
        json!({"by":"op","reason":"undo","revert":rev["revision"]}),
    );
    ok(&ctx, &revert).await;
    let restored = current(&ctx).await;
    assert_eq!(restored["dispatch_hold"]["holds"][0]["id"], 8);
    assert_eq!(restored["dispatch_hold"]["holds"][1]["id"], 10);
    assert_eq!(
        store::log(ctx.hub.as_ref()).await.unwrap()[2]["renumbered"],
        json!([{"was":9,"id":10}])
    );
    assert_eq!(
        ok(&ctx, &set("old", "dispatch_hold.9", Value::Null)).await["state"],
        "unchanged"
    );
    for (stamp, count) in [
        ("20261218T175959Z", 2),
        ("20261218T180000Z", 1),
        ("20261218T180000Z", 1),
    ] {
        store::expire(
            ctx.hub.as_ref(),
            hgl_ai_kit::clock::parse_stamp(stamp).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            current(&ctx).await["dispatch_hold"]["holds"]
                .as_array()
                .unwrap()
                .len(),
            count
        );
    }
    assert_eq!(store::log(ctx.hub.as_ref()).await.unwrap().len(), 4);
    ok(&ctx, &set("remove", "dispatch_hold", Value::Null)).await;
    assert_eq!(
        current(&ctx).await["dispatch_hold"],
        json!({"next":11,"holds":[]})
    );
    for (i, invalid) in [
        json!({"next":u64::MAX,"holds":holds["holds"]}),
        json!({"holds":[holds["holds"][0],holds["holds"][0]]}),
        json!({"holds":vec![holds["holds"][0].clone();65]}),
    ]
    .into_iter()
    .enumerate()
    {
        refuse(&ctx, &set(&format!("invalid{i}"), "dispatch_hold", invalid)).await;
    }
}

#[tokio::test]
async fn schedule_add_list_and_remove() {
    let (_, ctx) = fixture();
    let schedule = fleet()["schedules"]["watch"].clone();
    ok(&ctx, &set("add", "schedules.watch", schedule.clone())).await;
    assert_eq!(current(&ctx).await["schedules"]["watch"], schedule);
    refuse(&ctx, &set("mismatch", "schedules.other", schedule)).await;
    ok(&ctx, &set("remove", "schedules.watch", Value::Null)).await;
    assert_eq!(current(&ctx).await["schedules"], json!({}));
}

#[tokio::test]
async fn screen_changes_are_audited_and_read_by_revision() {
    let (_, ctx) = fixture();
    let rule = fleet()["screen_rules"]["r1"].clone();
    refuse(&ctx, &set("wrong", "screen_rules.r2", rule.clone())).await;
    ok(&ctx, &set("add", "screen_rules.r1", rule.clone())).await;
    let mut retired = rule.clone();
    retired["retired_at"] = json!("20261218T123000Z");
    ok(&ctx, &set("retire", "screen_rules.r1", retired.clone())).await;
    assert_eq!(current(&ctx).await["screen_rules"]["r1"], retired);
    let log = store::log(ctx.hub.as_ref()).await.unwrap();
    assert_eq!(log[1]["request"], "retire");
    assert_eq!(
        store::at(ctx.hub.as_ref(), log[0]["revision"].as_u64().unwrap())
            .await
            .unwrap()["screen_rules"]["r1"],
        rule
    );
}

#[tokio::test]
async fn publish_counts_revisions_and_skips_unchanged_text() {
    let (_, ctx) = fixture();
    let book = fleet()["runbook"].clone();
    let first = ok(&ctx, &set("first", "runbook", book.clone())).await;
    let same = ok(&ctx, &set("same", "runbook", book.clone())).await;
    assert_eq!(same["state"], "unchanged");
    assert_eq!(same["revision"], first["revision"]);
}
#[tokio::test]
async fn the_cadence_is_planned_and_compared_like_the_text() {
    let (_, ctx) = fixture();
    let mut book = fleet()["runbook"].clone();
    ok(&ctx, &set("init", "runbook", book.clone())).await;
    book["status_post_secs"] = json!(60);
    assert_eq!(
        ok(&ctx, &set("cadence", "runbook", book)).await["state"],
        "changed"
    );
}
#[tokio::test]
async fn an_invalid_request_is_refused_even_when_the_text_is_unchanged() {
    let (_, ctx) = fixture();
    let book = fleet()["runbook"].clone();
    ok(&ctx, &set("init", "runbook", book.clone())).await;
    for field in ["reason", "source", "author"] {
        let mut invalid = book.clone();
        invalid[field] = json!(" ");
        refuse(&ctx, &set(&format!("bad-{field}"), "runbook", invalid)).await;
    }
}

#[tokio::test]
async fn a_current_key_that_disagrees_with_its_history_is_refused() {
    let (_, ctx) = fixture();
    let result = ok(&ctx, &set("init", "tasks_in_hand", json!(4))).await;
    let rev = result["revision"].as_u64().unwrap();
    let name = runbook::revision_key(rev);
    let doc = ctx.hub.doc_get(&name).await.unwrap().unwrap();
    ctx.hub
        .doc_update(&name, json!({"document":{}}), doc.revision)
        .await
        .unwrap();
    assert!(store::at(ctx.hub.as_ref(), rev).await.is_err());
}
use crate::usage_dispatch::{Policy, TaskKey};
const AT: &str = "20261201T120000Z";
const RESET: &str = "20261201T120100Z";

fn policy() -> Policy {
    serde_json::from_value(json!({
        "guards": {"designer": {
            "runtime": "claude", "profile": "test-profile", "model": "test-fable",
            "account": "0123456789ab", "max_age_s": 120,
            "limits": [
                {"scope":"fable","window":"week","stop_at_pct":50},
                {"scope":"all","window":"week","stop_at_pct":75}
            ],
            "waivers": [{"task":{"repo":"hgl_spec","issue":365},"account":"0123456789ab","owner_comment":43557,"require_seat":true}]
        }},
        "reservations": [{
            "id":"fallback-1","seat":"design-spike","runtime":"claude","account":"0123456789ab",
            "since":AT,"until":RESET
        }]
    })).unwrap()
}

#[test]
fn waiver_is_task_and_account_scoped() {
    let mut policy = policy();
    assert!(policy.validate().is_ok());
    let seat = Seat::new("designer").unwrap();
    let guard = &policy.guards[&seat];
    for (repo, issue, waived) in [
        ("HGL_SPEC", 365, true),
        ("hgl_spec", 366, false),
        ("other", 365, false),
    ] {
        let task = TaskKey {
            repo: repo.into(),
            issue,
        };
        let waiver = guard.waiver_for(&task);
        assert_eq!(
            policy.required_seat(&task).map(|(seat, _)| seat),
            waived.then_some(&seat)
        );
        assert_eq!(
            waiver.map(|rule| rule.owner_comment),
            waived.then_some(43557)
        );
    }
    policy.guards.get_mut(&seat).unwrap().account = "fedcba987654".into();
    assert!(
        policy.validate().is_err(),
        "an account change requires reauthorizing the waiver"
    );
}
#[test]
fn dispatch_holds_can_overlap_and_clear_independently() {
    let seat = Seat::new("w1").unwrap();
    let hold = |id, host, seats| dispatch_hold::Hold {
        id,
        host,
        seats,
        reason: "maintenance".into(),
        by: "controller".into(),
        at: AT.into(),
        until: None,
        restart: None,
        covers: None,
        extra: Default::default(),
    };
    let mut holds = dispatch_hold::Holds {
        next: 5,
        holds: vec![
            hold(1, None, vec![]),
            hold(2, Some("host-a".into()), vec![]),
            hold(3, None, vec![seat.clone()]),
            hold(4, Some("host-b".into()), vec![seat.clone()]),
        ],
    };
    let inspect = |holds: &dispatch_hold::Holds, name: &str, role: &str| {
        let seat = hub::Seat::Control { name: name.into() };
        let at = dispatch_hold::Served {
            host: "host-a",
            account: None,
            role,
            seat: &seat,
        };
        holds
            .holds
            .iter()
            .filter(|h| h.covers(&at))
            .map(|h| format!("dispatch.hold #{}", h.id))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        inspect(&holds, "w1", "designer"),
        ["dispatch.hold #1", "dispatch.hold #2", "dispatch.hold #3"]
    );
    assert!(inspect(&holds, "controller", "controller").is_empty());
    holds.remove(|hold| hold.id <= 2);
    assert_eq!(inspect(&holds, "w1", "designer"), ["dispatch.hold #3"]);
    holds.remove(|hold| hold.id == 3);
    assert!(inspect(&holds, "w1", "designer").is_empty());
}

#[test]
fn durations() {
    assert_eq!(
        parse_duration("3d"),
        Some(std::time::Duration::from_secs(259200))
    );
    assert_eq!(
        parse_duration("90m"),
        Some(std::time::Duration::from_secs(5400))
    );
    assert_eq!(
        parse_duration("45"),
        Some(std::time::Duration::from_secs(45))
    );
    assert_eq!(parse_duration("2w"), None);
    assert_eq!(parse_duration(""), None);
}

fn login(name: &str, seq: u64, separate: bool) -> Message {
    let mut m = Message::decode(
        include_bytes!("../../../contracts/bridge/evt.bridge.account.v1.examples/ok/spent.json"),
        Place::new("EVT", seq),
    )
    .unwrap();
    m.body["login"] = json!(name);
    m.body["adaptor"]["login_dir"]["available"] = json!(separate);
    m
}

#[tokio::test]
async fn login_belongs_to_its_bridge_runtime_and_user_and_must_still_be_signed_in() {
    let (_, ctx) = fixture();
    let mut m = login("a", 1, true);
    let row = json!({"user":m.body["user"],"host":"host-a","runtime":"claude"});
    let add = set("a", "accounts.a", row.clone());
    refuse(&ctx, &add).await;
    m.env.sender = "bridge.host-b".into();
    assert!(matches!(Rules.handle(&ctx, &m).await, Handled::Refused(_)));
    m.env.sender = "bridge.host-a".into();
    assert_eq!(Rules.handle(&ctx, &m).await, Handled::Done);
    for (k, v) in [
        ("host", "host-b"),
        ("user", "another"),
        ("runtime", "codex"),
    ] {
        let mut wrong = row.clone();
        wrong[k] = json!(v);
        refuse(&ctx, &set(&format!("wrong-{k}"), "accounts.a", wrong)).await;
    }
    let rev = ok(&ctx, &set("a-signed-in", "accounts.a", row.clone())).await;
    let b = set("b", "accounts.b", row.clone());
    assert_eq!(
        Rules.handle(&ctx, &login("b", 2, false)).await,
        Handled::Done
    );
    refuse(&ctx, &b).await;
    assert_eq!(
        Rules.handle(&ctx, &login("b", 3, true)).await,
        Handled::Done
    );
    ok(&ctx, &set("b-signed-in", "accounts.b", row.clone())).await;
    let mut gone = login("a", 4, true);
    gone.body["signed_in"] = json!(false);
    gone.body.as_object_mut().unwrap().remove("host");
    for reading in [gone, m] {
        assert_eq!(Rules.handle(&ctx, &reading).await, Handled::Done);
    }
    refuse(&ctx, &set("again", "accounts.a", row)).await;
    // A signed-out login cannot prevent another account's removal by revert,
    // unrelated edits or its own removal.
    ok(&ctx, &tapped(revert("undo", &rev["revision"]))).await;
    assert!(current(&ctx).await["accounts"].get("b").is_none());
    ok(&ctx, &set("cap", "tasks_in_hand", json!(1))).await;
    ok(&ctx, &set("remove", "accounts.a", Value::Null)).await;
}

fn signed_out(name: &str, seq: u64) -> Message {
    let mut m = login(name, seq, true);
    m.body["signed_in"] = json!(false);
    m.body.as_object_mut().unwrap().remove("host");
    m
}

#[tokio::test]
async fn an_unrelated_revert_succeeds_with_a_signed_out_login() {
    let ctx = with_model().await;
    let first = ok(&ctx, &set("one", "tasks_in_hand", json!(1))).await;
    ok(&ctx, &set("two", "tasks_in_hand", json!(2))).await;
    assert_eq!(Rules.handle(&ctx, &signed_out("a", 2)).await, Handled::Done);
    let accounts = current(&ctx).await["accounts"].clone();
    // Naming the accounts still asserts them.
    refuse(&ctx, &set("section", "accounts", accounts.clone())).await;
    refuse(&ctx, &set("row", "accounts.a", accounts["a"].clone())).await;
    let done = ok(&ctx, &revert("undo", &first["revision"])).await;
    assert_eq!(done["state"], "changed");
    let doc = current(&ctx).await;
    assert_eq!(doc["tasks_in_hand"], 1);
    assert_eq!(doc["accounts"], accounts);
    let event = store::log(ctx.hub.as_ref()).await.unwrap().pop().unwrap();
    assert_eq!(event["revision"], done["revision"]);
    assert_eq!(event["keys"], json!(["tasks_in_hand"]));
    assert_eq!(event["request"], "undo");
    assert_eq!(event["reverted_to"], first["revision"]);
    assert_eq!(event["by"], "op");
    assert_eq!(event["reason"], "undo");
}

#[tokio::test]
async fn a_revert_that_changes_an_account_needs_its_live_login() {
    let ctx = with_model().await;
    let row = current(&ctx).await["accounts"]["a"].clone();
    let first = ok(&ctx, &set("cap", "tasks_in_hand", json!(1))).await;
    let mut undo = revert("undo", &first["revision"]);
    // The login moved to another user: its old placement is no longer valid.
    let mut report = login("a", 2, true);
    report.body["user"] = json!("other");
    assert_eq!(Rules.handle(&ctx, &report).await, Handled::Done);
    let mut moved = row.clone();
    moved["user"] = json!("other");
    ok(&ctx, &set("move", "accounts.a", moved)).await;
    refuse(&ctx, &undo).await;
    // Bringing back a removed account needs its login too.
    ok(&ctx, &set("remove", "accounts.a", Value::Null)).await;
    assert_eq!(Rules.handle(&ctx, &signed_out("a", 3)).await, Handled::Done);
    undo.env.id = "undo-signed-out".into();
    refuse(&ctx, &undo).await;
    assert_eq!(
        Rules.handle(&ctx, &login("a", 4, true)).await,
        Handled::Done
    );
    let retry = revert("undo-signed-in", &first["revision"]);
    assert_eq!(ok(&ctx, &retry).await["state"], "changed");
    assert_eq!(current(&ctx).await["accounts"]["a"], row);
}

#[tokio::test]
async fn an_effective_no_op_revert_leaves_history_and_events_unchanged() {
    let (bus, ctx) = fixture();
    let h = ctx.hub.as_ref();
    let hold = |id: u64| {
        let mut row = fleet()["dispatch_hold"]["holds"][1].clone();
        row["id"] = json!(id);
        row
    };
    let first = ok(&ctx, &set("one", "dispatch_hold.1", hold(1))).await;
    ok(&ctx, &set("two", "dispatch_hold.2", hold(2))).await;
    ok(&ctx, &set("clear", "dispatch_hold.2", Value::Null)).await;
    let before = h.doc_get(RULES).await.unwrap().unwrap();
    // The documents differ only in the next hold id, which never goes back.
    let old = store::at(h, first["revision"].as_u64().unwrap())
        .await
        .unwrap();
    assert_ne!(old, before.value);
    let log = store::log(h).await.unwrap();
    let events = bus.stored().len();
    let undo = revert("undo", &first["revision"]);
    let mut stale = revert("stale", &first["revision"]);
    stale.body["if_revision"] = first["revision"].clone();
    let same = json!({"state":"unchanged","revision":before.revision});
    for m in [&undo, &stale, &revert("now", &json!(before.revision))] {
        assert_eq!(ok(&ctx, m).await, same);
    }
    assert_eq!(h.doc_get(RULES).await.unwrap().unwrap(), before);
    assert_eq!(store::log(h).await.unwrap(), log);
    assert_eq!(bus.stored().len(), events);
    // Its redelivery does not undo a later change. A new request does, unless
    // it is conditional on an older revision.
    ok(&ctx, &set("later", "tasks_in_hand", json!(5))).await;
    assert_eq!(ok(&ctx, &undo).await, same);
    stale.env.id = "stale-again".into();
    assert_eq!(ok(&ctx, &stale).await["state"], "stale");
    assert_eq!(current(&ctx).await["tasks_in_hand"], 5);
    let again = ok(&ctx, &revert("again", &first["revision"])).await;
    assert_eq!(again["state"], "changed");
    assert_eq!(current(&ctx).await, before.value);
}

fn hold_ids(doc: &Value) -> Vec<u64> {
    let holds = doc["dispatch_hold"]["holds"].as_array().unwrap();
    holds.iter().map(|h| h["id"].as_u64().unwrap()).collect()
}

#[tokio::test]
async fn a_revert_to_renumbered_holds_in_force_is_unchanged() {
    let (bus, ctx) = fixture();
    let h = ctx.hub.as_ref();
    let mut both = Value::Null;
    for id in [1, 2] {
        let mut row = fleet()["dispatch_hold"]["holds"][1].clone();
        row["id"] = json!(id);
        both = ok(
            &ctx,
            &set(&format!("add{id}"), &format!("dispatch_hold.{id}"), row),
        )
        .await;
    }
    ok(&ctx, &set("clear", "dispatch_hold.1", Value::Null)).await;
    let back = ok(&ctx, &revert("back", &both["revision"])).await;
    assert_eq!(back["state"], "changed");
    let before = h.doc_get(RULES).await.unwrap().unwrap();
    assert_eq!(hold_ids(&before.value), [2, 3]);
    let log = store::log(h).await.unwrap();
    assert_eq!(log.last().unwrap()["renumbered"], json!([{"was":1,"id":3}]));
    let events = bus.stored().len();
    let mut stale = revert("stale", &back["revision"]);
    stale.body["if_revision"] = both["revision"].clone();
    for m in [&revert("now", &back["revision"]), &stale] {
        assert_eq!(
            ok(&ctx, m).await,
            json!({"state":"unchanged","revision":before.revision})
        );
    }
    assert_eq!(h.doc_get(RULES).await.unwrap().unwrap(), before);
    assert_eq!(store::log(h).await.unwrap(), log);
    assert_eq!(bus.stored().len(), events);
}

/// Earlier versions stored a renumbered hold before those with lower ids.
#[tokio::test]
async fn holds_stored_out_of_order_are_no_change_in_a_revert() {
    let (bus, ctx) = fixture();
    let h = ctx.hub.as_ref();
    let rows: Vec<_> = [3, 2]
        .into_iter()
        .map(|id| {
            let mut row = fleet()["dispatch_hold"]["holds"][1].clone();
            row["id"] = json!(id);
            row
        })
        .collect();
    let stored = json!({"tasks_in_hand":1,"dispatch_hold":{"next":4,"holds":rows}});
    let n = h.doc_create(RULES, stored.clone()).await.unwrap();
    let before = h.doc_get(RULES).await.unwrap().unwrap();
    let mut stale = revert("stale", &json!(n));
    stale.body["if_revision"] = json!(0);
    for m in [&revert("now", &json!(n)), &stale] {
        assert_eq!(ok(&ctx, m).await, json!({"state":"unchanged","revision":n}));
    }
    assert_eq!(h.doc_get(RULES).await.unwrap().unwrap(), before);
    assert!(store::log(h).await.unwrap().is_empty());
    assert!(bus.stored().is_empty());
    // An effective revert names only what changed.
    ok(&ctx, &set("cap", "tasks_in_hand", json!(2))).await;
    let undo = ok(&ctx, &revert("undo", &json!(n))).await;
    assert_eq!(undo["state"], "changed");
    assert_eq!(current(&ctx).await, stored);
    let log = store::log(h).await.unwrap();
    assert_eq!(log.last().unwrap()["keys"], json!(["tasks_in_hand"]));
}

async fn with_model() -> Ctx {
    let (_, ctx) = fixture();
    let m = login("a", 1, true);
    assert_eq!(Rules.handle(&ctx, &m).await, Handled::Done);
    ok(
        &ctx,
        &set(
            "account",
            "accounts.a",
            json!({"host":"host-a","runtime":"claude","user":m.body["user"]}),
        ),
    )
    .await;
    ok(&ctx, &set("model", "models.m", json!({"family":"gpt"}))).await;
    ctx
}
fn control() -> Value {
    json!({"name":"control","role":"controller","account":"a","model":"m"})
}
#[tokio::test]
async fn rejects_bad_bindings() {
    let ctx = with_model().await;
    for (field, val) in [
        ("model", "missing"),
        ("family", "other"),
        ("account", "absent"),
        ("role", "reviewer"),
        ("host", "host-a"),
    ] {
        let mut seat = control();
        seat[field] = json!(val);
        refuse(&ctx, &set(&format!("bad-{field}"), "seat", json!([seat]))).await;
    }
    refuse(
        &ctx,
        &set("duplicates", "seat", json!([control(), control()])),
    )
    .await;
    ok(&ctx, &set("control", "seat", json!([control()]))).await;
    refuse(&ctx, &set("del", "models.m", Value::Null)).await;
    refuse(&ctx, &set("drop", "accounts.a", Value::Null)).await;
}
#[tokio::test]
async fn mix_checks_model_and_account_on_every_change() {
    let ctx = with_model().await;
    let mix = |model: &str, name: &str| json!([{"role":"impl","class":"complex","models":[{"model":model,"accounts":[name]}]}]);
    for (i, v) in [mix("m", "missing"), mix("missing", "a")]
        .into_iter()
        .enumerate()
    {
        refuse(&ctx, &set(&format!("unknown{i}"), "mix", v)).await;
    }
    ok(&ctx, &set("bind", "mix", mix("m", "a"))).await;
    for key in ["accounts", "models"] {
        refuse(&ctx, &set(&format!("delete-{key}"), key, Value::Null)).await;
    }
}
/// A guard of the login `profile` for `model`, with one limit of `scope`.
fn usage_guard(profile: &str, model: &str, scope: &str) -> Value {
    json!({"runtime":"claude","profile":profile,"model":model,"account":"0123456789ab",
        "max_age_s":120,"limits":[{"scope":scope,"window":"week","stop_at_pct":50}]})
}
fn usage(guards: &[&Value]) -> Value {
    let mut policy = json!({"guards":{},"reservations":[]});
    for (i, guard) in guards.iter().enumerate() {
        policy["guards"][format!("g{i}")] = (*guard).clone();
    }
    policy
}
fn offers(models: &[&str]) -> Value {
    let offer = |model: &&str| json!({"model":model,"accounts":["a"]});
    let models: Vec<_> = models.iter().map(offer).collect();
    json!([{"role":"impl","class":"complex","models":models}])
}
const N_UNGUARDED: &str = "the mix offers account a with model n: no usage guard";
async fn with_two_models() -> Ctx {
    let ctx = with_model().await;
    ok(&ctx, &set("n", "models.n", json!({"family":"gpt"}))).await;
    ctx
}
#[tokio::test]
async fn a_mix_that_adds_an_unguarded_model_is_stored_with_a_warning() {
    let ctx = with_two_models().await;
    let narrow = usage(&[&usage_guard("a", "m", "fable")]);
    let done = ok(&ctx, &set("guard", "usage_dispatch", narrow)).await;
    assert_eq!(done.get("warnings"), None);
    let done = ok(&ctx, &set("covered", "mix", offers(&["m"]))).await;
    assert_eq!(done.get("warnings"), None);

    let add = set("add", "mix", offers(&["m", "n"]));
    let done = ok(&ctx, &add).await;
    assert_eq!(done["state"], "changed");
    assert_eq!(done["warnings"], json!([N_UNGUARDED]));
    assert_eq!(current(&ctx).await["mix"], offers(&["m", "n"]));
    // The same request again has the same answer. An edit of another key warns of nothing.
    let again = Rules.request(&ctx, &add).await;
    assert!(again.repeated);
    assert_eq!(again.value, Some(done));
    // A new request for what is stored already changes nothing and still warns.
    let same = set("same", "mix", offers(&["m", "n"]));
    let done = ok(&ctx, &same).await;
    assert_eq!(done["state"], "unchanged");
    assert_eq!(done["warnings"], json!([N_UNGUARDED]));
    assert_eq!(Rules.request(&ctx, &same).await.value, Some(done));
    let done = ok(&ctx, &set("other", "tasks_in_hand", json!(3))).await;
    assert_eq!(done.get("warnings"), None);
}
#[tokio::test]
async fn a_usage_policy_that_uncovers_a_model_is_stored_with_a_warning() {
    let ctx = with_two_models().await;
    let m = usage_guard("a", "m", "fable");
    let both = usage(&[&m, &usage_guard("a", "n", "opus")]);
    ok(&ctx, &set("both", "usage_dispatch", both)).await;
    let done = ok(&ctx, &set("mix", "mix", offers(&["m", "n"]))).await;
    assert_eq!(done.get("warnings"), None);

    let left = usage(&[&m]);
    let done = ok(&ctx, &set("drop", "usage_dispatch", left.clone())).await;
    assert_eq!(done["state"], "changed");
    assert_eq!(done["warnings"], json!([N_UNGUARDED]));
    assert_eq!(current(&ctx).await["usage_dispatch"], left);
    // So does an edit of one guard or of the account that changes nothing.
    let account = current(&ctx).await["accounts"]["a"].clone();
    for (key, value) in [
        ("usage_dispatch", left),
        ("usage_dispatch.guards.g0", m.clone()),
        ("accounts.a", account),
    ] {
        let done = ok(&ctx, &set(&format!("same-{key}"), key, value)).await;
        assert_eq!(done["state"], "unchanged", "{key}");
        assert_eq!(done["warnings"], json!([N_UNGUARDED]), "{key}");
    }

    // A guard of another account does not cover this one, whatever its scope.
    let peer = usage(&[&m, &usage_guard("b", "n", "all")]);
    let done = ok(&ctx, &set("peer", "usage_dispatch", peer)).await;
    assert_eq!(done["warnings"], json!([N_UNGUARDED]));
    // A limit of all models does, though its guard names the other model.
    let all = usage(&[&usage_guard("a", "m", "all")]);
    let done = ok(&ctx, &set("all", "usage_dispatch", all)).await;
    assert_eq!(done.get("warnings"), None);
}
/// Without its warnings the plan just fits the journal, so they may take no room there.
#[tokio::test]
async fn many_warnings_are_cut_and_refuse_no_edit_for_its_size() {
    let (_, ctx) = fixture();
    let h = ctx.hub.as_ref();
    let names: Vec<_> = (0..100).map(|i| format!("m{i:03}")).collect();
    let models: Vec<_> = names.iter().map(String::as_str).collect();
    let mut doc = json!({
        "accounts":{"a":{"host":"host-a","runtime":"claude","user":"hgl-v3"}},
        "models":{},
        "mix":offers(&models),
        "usage_dispatch":usage(&[&usage_guard("a", "m000", "all")]),
        "pins":{"other":fleet()["pins"]["bridge"]},
    });
    for name in &names {
        doc["models"][name] = json!({"family":"gpt"});
    }
    let used = serde_json::to_vec(&doc).unwrap().len();
    let room = hub::nats::MAX_MESSAGE_BYTES - used - 1024;
    doc["pins"]["other"]["reason"] = json!("x".repeat(room));
    h.doc_create(RULES, doc).await.unwrap();

    let drop = set("drop", "usage_dispatch", Value::Null);
    let done = ok(&ctx, &drop).await;
    assert_eq!(done["state"], "changed");
    let lines = done["warnings"].as_array().unwrap();
    assert_eq!(lines.len(), 21);
    assert_eq!(
        lines[0],
        "the mix offers account a with model m000: no usage guard"
    );
    assert_eq!(lines[20], "80 more offers of the mix have no usage guard");
    assert_eq!(Rules.request(&ctx, &drop).await.value, Some(done));
}
#[tokio::test]
async fn the_set_command_shows_the_operator_the_warning() {
    let (bus, ctx) = fixture();
    bus.only("req.rules.set", &["operator"]);
    let service = start(Arc::new(bus.connect("rules"))).await.unwrap();
    let account = login("a", 1, true);
    assert_eq!(Rules.handle(&ctx, &account).await, Handled::Done);
    let row = json!({"host":"host-a","runtime":"claude","user":account.body["user"]});
    ok(&ctx, &set("account", "accounts.a", row)).await;
    ok(&ctx, &set("n", "models.n", json!({"family":"gpt"}))).await;
    let mix = offers(&["n"]).to_string();
    let args = ["rules", "set", "mix", &mix, "--reason", "more"].map(String::from);
    let done = command::run(&bus.connect("operator"), &args, None)
        .await
        .unwrap();
    assert_eq!(done.value["warnings"], json!([N_UNGUARDED]));
    assert!(done.text.contains(N_UNGUARDED), "{}", done.text);
    service.stop().await.unwrap();
}
#[tokio::test]
async fn seat_cost_and_qualities_round_trip_and_validate() {
    let ctx = with_model().await;
    let mut row = control();
    row["cost"] = json!("scarce");
    row["qualities"] = json!(["checks contracts"]);
    ok(&ctx, &set("cost", "seat", json!([row]))).await;
    assert_eq!(current(&ctx).await["seat"][0], row);
    for (i, qualities) in [
        json!([" "]),
        json!(["a\nb"]),
        json!(["x".repeat(201)]),
        json!(vec!["a"; 33]),
    ]
    .into_iter()
    .enumerate()
    {
        row["qualities"] = qualities;
        refuse(&ctx, &set(&format!("quality{i}"), "seat", json!([row]))).await;
    }
}
#[tokio::test]
async fn headless_is_for_a_controller() {
    let ctx = with_model().await;
    let mut row = control();
    row["headless"] = json!(true);
    ok(&ctx, &set("allowed", "seat", json!([row]))).await;
    row["role"] = json!("designer");
    refuse(&ctx, &set("other", "seat", json!([row]))).await;
}
#[tokio::test]
async fn reserved_seat_names() {
    let ctx = with_model().await;
    for name in [
        "all",
        "owner",
        "console",
        "screen",
        "precheck",
        "builder-lab1",
        "r-20261127-083000-3fa9c1",
        "logs-test",
    ] {
        let mut seat = control();
        seat["name"] = json!(name);
        refuse(
            &ctx,
            &set(&format!("reserved-{name}"), "seat", json!([seat])),
        )
        .await;
    }
}
#[tokio::test]
async fn config_parses_and_validates_scheduler_schedules() {
    let (_, ctx) = fixture();
    let mut schedules = fleet()["schedules"].clone();
    schedules["once"] = json!({"name":"once","spec":{"schedule":{"at":{"at":24}},"grace":0,"not_after":120},"by":"op","at":AT});
    ok(&ctx, &set("init", "schedules", schedules.clone())).await;
    assert_eq!(current(&ctx).await["schedules"], schedules);
}
#[tokio::test]
async fn rejects_invalid_scheduler_entries() {
    let (_, ctx) = fixture();
    for (i, schedule) in [
        json!({}),
        json!({"every":{"period":5,"offset":0}}),
        json!({"cron":{"expr":"* * * * *","tz":"No/Zone"}}),
        json!({"cron":{"expr":"* * *","tz":"UTC"}}),
        json!({"at":{"at":1},"every":{"period":12,"offset":2}}),
        json!({"window":{"tz":"UTC","spans":[{"days":127,"start":100,"end":50}]}}),
    ]
    .into_iter()
    .enumerate()
    {
        let mut row = fleet()["schedules"]["watch"].clone();
        row["spec"]["schedule"] = schedule;
        refuse(&ctx, &set(&format!("bad{i}"), "schedules.watch", row)).await;
    }
    let mut row = fleet()["schedules"]["watch"].clone();
    row["spec"]["not_after"] = json!(0);
    refuse(&ctx, &set("bad-not-after", "schedules.watch", row)).await;
}
#[tokio::test]
async fn a_schedule_refuses_unknown_fields_at_every_level() {
    let (_, ctx) = fixture();
    let forms = [
        json!({"every":{"period":300,"offset":0}}),
        json!({"cron":{"expr":"0 2 * * *","tz":"UTC"}}),
        json!({"at":{"at":24}}),
        json!({"window":{"tz":"UTC","spans":[{"days":127,"start":50,"end":100}],"except":["2026-12-25"]}}),
    ];
    for (i, form) in forms.into_iter().enumerate() {
        let mut row = fleet()["schedules"]["watch"].clone();
        row["spec"]["schedule"] = form.clone();
        ok(&ctx, &set(&format!("s{i}"), "schedules.watch", row.clone())).await;
        let kind = form.as_object().unwrap().keys().next().unwrap();
        let mut places = vec![
            String::new(),
            "/spec".into(),
            "/spec/schedule".into(),
            format!("/spec/schedule/{kind}"),
        ];
        if kind == "window" {
            places.push("/spec/schedule/window/spans/0".into());
        }
        for (j, place) in places.into_iter().enumerate() {
            let mut extra = row.clone();
            extra.pointer_mut(&place).unwrap()["extra"] = json!(1);
            refuse(
                &ctx,
                &set(&format!("extra-{i}-{j}"), "schedules.watch", extra),
            )
            .await;
        }
    }
}
#[tokio::test]
async fn schedule_authors_are_one_bounded_line() {
    let (_, ctx) = fixture();
    let mut row = fleet()["schedules"]["watch"].clone();
    for (i, by) in ["a".repeat(64), "é".repeat(32)].into_iter().enumerate() {
        row["by"] = json!(by);
        ok(
            &ctx,
            &set(&format!("by{i}"), "schedules.watch", row.clone()),
        )
        .await;
    }
    for (i, by) in bad_lines(64).into_iter().enumerate() {
        row["by"] = json!(by);
        refuse(
            &ctx,
            &set(&format!("bad{i}"), "schedules.watch", row.clone()),
        )
        .await;
    }
}
/// Texts that are not one line of 1 to `max` bytes; `max` is even.
fn bad_lines(max: usize) -> Vec<String> {
    let mut bad = ["", " ", "\t", "a\nb", "a\u{7f}", "a\u{85}b"]
        .map(String::from)
        .to_vec();
    // The bound counts bytes, not characters.
    bad.extend(["a".repeat(max + 1), "é".repeat(max / 2 + 1)]);
    bad
}
#[tokio::test]
async fn pins_name_units_and_freezes_name_repositories() {
    let (_, ctx) = fixture();
    let pin = fleet()["pins"]["bridge"].clone();
    let freeze = fleet()["freezes"]["other-repo"].clone();
    let long = "a".repeat(32);
    for (section, row, good, bad) in [
        (
            "pins",
            pin,
            ["bridge", "seat-claude", long.as_str()],
            vec!["Bridge", "seat_claude", "a.b", "1a", "-a", "", "a/b"],
        ),
        (
            "freezes",
            freeze,
            ["other-repo", "Demo_1", "demo.one"],
            vec![".demo", "o/demo", "", "a b", "é"],
        ),
    ] {
        for (i, name) in good.into_iter().enumerate() {
            let id = format!("{section}-{i}");
            ok(&ctx, &set(&id, section, json!({name:row}))).await;
        }
        let over = "a".repeat(if section == "pins" { 33 } else { 101 });
        for (i, name) in bad.into_iter().chain([over.as_str()]).enumerate() {
            refuse(
                &ctx,
                &set(&format!("bad-{section}-{i}"), section, json!({name:row})),
            )
            .await;
        }
    }
}
#[tokio::test]
async fn pin_and_freeze_reasons_and_authors_are_bounded_lines() {
    let (_, ctx) = fixture();
    for (key, row) in [
        ("pins.bridge", fleet()["pins"]["bridge"].clone()),
        ("freezes.demo", fleet()["freezes"]["other-repo"].clone()),
    ] {
        for (field, max) in [("reason", 200), ("by", 64)] {
            let mut edge = row.clone();
            edge[field] = json!("a".repeat(max));
            let id = format!("{}-{field}", key.replace('.', "-"));
            ok(&ctx, &set(&id, key, edge.clone())).await;
            for (i, text) in bad_lines(max).into_iter().enumerate() {
                edge[field] = json!(text);
                refuse(&ctx, &set(&format!("bad-{id}-{i}"), key, edge.clone())).await;
            }
        }
    }
}
#[tokio::test]
async fn context_layers_go_by_the_role_of_a_turn() {
    let (_, ctx) = fixture();
    let place = json!({"repo":"hgl-ai","path":"context/role"});
    for role in [
        "controller",
        "architect",
        "triage",
        "implementor",
        "reviewer",
        "debugger",
        "test-writer",
        "pin-updater",
        "screen",
        "designer",
        "deputy",
    ] {
        let key = format!("context.layers.{role}");
        ok(&ctx, &set(role, &key, place.clone())).await;
    }
    for role in ["Impl", "review-", "review-Final", "impl-1", "core", ""] {
        refuse(
            &ctx,
            &set(
                &format!("bad-{role}"),
                "context",
                json!({"layers":{role:place}}),
            ),
        )
        .await;
    }
    for (worker, turn) in [
        ("impl", "implementor"),
        ("review", "reviewer"),
        ("review-light", "reviewer"),
        ("review-final", "reviewer"),
        ("debug", "debugger"),
        ("test", "test-writer"),
        ("pin", "pin-updater"),
    ] {
        let key = format!("context.layers.{worker}");
        for m in [
            set(&format!("row-{worker}"), &key, place.clone()),
            set(
                &format!("section-{worker}"),
                "context",
                json!({"layers":{worker:place}}),
            ),
        ] {
            refuse(&ctx, &m).await;
            let reason = Rules.request(&ctx, &m).await.reason.unwrap();
            assert!(reason.contains(&key), "{reason}");
            let right = format!("use context.layers.{turn}");
            assert!(reason.contains(&right), "{reason}");
        }
    }
}
/// Earlier versions took a worker's role.
#[tokio::test]
async fn a_stored_layer_of_a_workers_role_can_only_be_removed() {
    let (_, ctx) = fixture();
    let place = json!({"repo":"hgl-ai","path":"context/role"});
    let stored = json!({"context":{"layers":{"impl":place}}});
    ctx.hub.doc_create(RULES, stored).await.unwrap();

    let kept = ok(&ctx, &set("other", "tasks_in_hand", json!(2))).await;
    let right = set("right", "context.layers.implementor", place.clone());
    ok(&ctx, &right).await;
    assert_eq!(current(&ctx).await["context"]["layers"]["impl"], place);
    let gone = ok(&ctx, &set("gone", "context.layers.impl", Value::Null)).await;
    assert_eq!(gone["state"], "changed");
    let layers = current(&ctx).await["context"]["layers"].clone();
    assert_eq!(layers, json!({"implementor":place}));

    let back = revert("back", &kept["revision"]);
    refuse(&ctx, &back).await;
    let reason = Rules.request(&ctx, &back).await.reason.unwrap();
    assert!(reason.contains("context.layers.implementor"), "{reason}");
}
/// Earlier versions stored such rows.
#[tokio::test]
async fn stored_rows_that_break_a_later_check_block_nothing_else() {
    let (_, ctx) = fixture();
    let h = ctx.hub.as_ref();
    let pin = fleet()["pins"]["bridge"].clone();
    let freeze = fleet()["freezes"]["other-repo"].clone();
    let watch = fleet()["schedules"]["watch"].clone();
    let place = json!({"repo":"hgl-ai","path":"context/role"});
    let with = |row: &Value, field: &str, v: Value| {
        let mut row = row.clone();
        row[field] = v;
        row
    };
    let stored = json!({
        "pins":{"Bridge":pin, "deploy":with(&pin, "reason", json!("a".repeat(300)))},
        "freezes":{"demo":with(&freeze, "by", json!("a".repeat(65)))},
        "context":{"layers":{"impl":place}},
        "schedules":{"watch":with(&watch, "extra", json!(1))},
        "dispatch_hold":fleet()["dispatch_hold"],
    });
    h.doc_create(RULES, stored.clone()).await.unwrap();
    validate::typed(&stored).unwrap();

    let kept = ok(&ctx, &set("other", "tasks_in_hand", json!(2))).await;
    let end = hgl_ai_kit::clock::parse_stamp("20261218T180000Z").unwrap();
    store::expire(h, end).await.unwrap();
    let now = current(&ctx).await;
    assert_eq!(now["dispatch_hold"]["holds"].as_array().unwrap().len(), 1);
    for section in ["pins", "freezes", "context", "schedules"] {
        assert_eq!(now[section], stored[section], "{section}");
    }
    recover_latest(&ctx).await;

    // Another bad value is refused by the row's key. Each row is then settled
    // while the rows after it are still bad.
    let moved = json!({"repo":"hgl-ai","path":"context/other"});
    for (i, (key, bad, good)) in [
        (
            "pins.Bridge",
            with(&pin, "reason", json!("again")),
            Value::Null,
        ),
        (
            "pins.deploy",
            with(&pin, "reason", json!("b".repeat(300))),
            pin.clone(),
        ),
        (
            "freezes.demo",
            with(&freeze, "by", json!("b".repeat(65))),
            freeze.clone(),
        ),
        ("context.layers.impl", moved, Value::Null),
        (
            "schedules.watch",
            with(&watch, "extra", json!(2)),
            watch.clone(),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let reply = Rules
            .request(&ctx, &set(&format!("bad{i}"), key, bad))
            .await;
        assert_eq!(reply.state, State::Refused, "{key}");
        let reason = reply.reason.unwrap();
        assert!(reason.contains(key), "{reason}");
        let done = ok(&ctx, &set(&format!("settle{i}"), key, good)).await;
        assert_eq!(done["state"], "changed", "{key}");
    }
    // A revert may not bring the settled rows back.
    refuse(&ctx, &revert("back", &kept["revision"])).await;
}
#[test]
fn reasons_are_one_bounded_line() {
    assert!(edit::check_reason("scarcity").is_ok());
    for s in ["", " ", "line\nbreak", &"a".repeat(201), &"é".repeat(101)] {
        assert!(edit::check_reason(s).is_err())
    }
}
#[tokio::test]
async fn an_empty_runbook_is_refused() {
    let (_, ctx) = fixture();
    let mut book = fleet()["runbook"].clone();
    book["text"] = json!(" \n");
    refuse(&ctx, &set("blank", "runbook", book)).await;
}
#[tokio::test]
async fn decision_lines_name_the_change_from_the_state_written() {
    let (_, ctx) = fixture();
    let mut m = set("change", "tasks_in_hand", json!(4));
    m.body["thread"] = json!("q-1234abcd");
    let reply = ok(&ctx, &m).await;
    let rev = &reply["revision"];
    let event = ctx
        .hub
        .fetch(&format!("rules-rev-{rev}"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        event.body["line"],
        format!("20261218T000000Z rules set tasks_in_hand (revision {rev}): adjust")
    );
    assert_eq!(event.body["thread"], m.body["thread"]);
    assert_eq!(event.body["by"], m.body["by"]);
}
#[tokio::test]
async fn no_op_redelivery_does_not_undo_a_later_change() {
    let (_, ctx) = fixture();
    let clear = set("absent", "dispatch_hold.1", Value::Null);
    let same = ok(&ctx, &clear).await;
    assert_eq!(same["state"], "unchanged");
    let mut row = fleet()["dispatch_hold"]["holds"][1].clone();
    row["id"] = json!(1);
    ok(&ctx, &set("add", "dispatch_hold.1", row)).await;
    assert_eq!(ok(&ctx, &clear).await, same);
    assert_eq!(current(&ctx).await["dispatch_hold"]["next"], 2);
}

#[tokio::test]
async fn mixed_case_repository_names_are_rejected() {
    let (_, ctx) = fixture();
    for (i, v) in [json!(["Demo"]), json!(["demo", "demo"])]
        .into_iter()
        .enumerate()
    {
        refuse(&ctx, &set(&format!("priority{i}"), "queue_priority", v)).await;
    }
}
#[tokio::test]
async fn stale_retry_already_at_the_requested_value_is_unchanged() {
    let (_, ctx) = fixture();
    let stored = ok(&ctx, &set("init", "tasks_in_hand", json!(4))).await;
    let mut retry = set("converged", "tasks_in_hand", json!(4));
    retry.body["if_revision"] = json!(0);
    assert_eq!(
        ok(&ctx, &retry).await,
        json!({"state":"unchanged","revision":stored["revision"]})
    );
}
#[tokio::test]
async fn notification_policy() {
    let (_, ctx) = fixture();
    store::apply(ctx.hub.as_ref(), store::Input::Initialize)
        .await
        .unwrap();
    let doc = current(&ctx).await;
    // v2's rows, then what v3 alone has to tell the owner (#2400, #3329, #4748, #8131, #8416).
    let mut urgent = fleet()["urgent"].clone();
    urgent.as_array_mut().unwrap().extend([
        json!({"event":"evt.coordinator.decision",
            "when":{"action":["escalate"],"state":["applied"]}}),
        json!({"event":"evt.deploy.rolled_back"}),
        json!({"event":"evt.receiver.report"}),
        json!({"event":"evt.release.stopped"}),
        json!({"event":"evt.watcher.stall",
            "when":{"kind":["hub_store"],"level":["critical"]}}),
        json!({"event":"evt.watcher.stall","when":{"kind":["bucket_size"]}}),
    ]);
    assert_eq!(doc["urgent"], urgent);
    assert_eq!(doc["stall_limits"], fleet()["stall_limits"]);
    assert_eq!(doc["fleet"]["idle_intake_minutes"], 30);
    assert_eq!(doc["fleet"]["priority_idle_minutes"], 30);
    for (i, v) in [
        json!({"controller_inbox_overdue":"0s"}),
        json!({"stale_after":"18446744073709551615d"}),
        json!({"bad_limit":"5m"}),
    ]
    .into_iter()
    .enumerate()
    {
        refuse(&ctx, &set(&format!("limit{i}"), "stall_limits", v)).await;
    }
}
#[tokio::test]
async fn usage_policy_is_checked_at_write_time() {
    let (_, ctx) = fixture();
    let mut value = json!(policy());
    ok(&ctx, &set("policy", "usage_dispatch", value.clone())).await;
    value["reservations"][0]["until"] = json!(AT);
    refuse(&ctx, &set("end", "usage_dispatch", value.clone())).await;
    value["reservations"][0]["until"] = Value::Null;
    let guard = &mut value["guards"]["designer"];
    guard["limits"][1] = guard["limits"][0].clone();
    refuse(&ctx, &set("duplicate", "usage_dispatch", value)).await;
}

#[tokio::test]
async fn a_missing_current_key_resumes_after_the_newest_archive() {
    let (_, ctx) = fixture();
    ok(&ctx, &set("first", "tasks_in_hand", json!(2))).await;
    ok(&ctx, &set("second", "tasks_in_hand", json!(3))).await;
    recover_latest(&ctx).await;
}

async fn recover_latest(ctx: &Ctx) {
    let h = ctx.hub.as_ref();
    let before = h.doc_get(RULES).await.unwrap().unwrap();
    h.doc_delete(RULES, before.revision).await.unwrap();
    store::apply(h, store::Input::Initialize).await.unwrap();
    let after = h.doc_get(RULES).await.unwrap().unwrap();
    assert_eq!(after.value, before.value);
    assert!(after.revision > before.revision);
    assert_eq!(
        store::log(h).await.unwrap().last().unwrap()["reverted_to"],
        before.revision.0
    );
}

#[tokio::test]
async fn recovery_of_an_empty_document_is_a_new_revision() {
    let (_, ctx) = fixture();
    ok(&ctx, &set("add", "tasks_in_hand", json!(2))).await;
    ok(&ctx, &set("remove", "tasks_in_hand", Value::Null)).await;
    assert_eq!(current(&ctx).await, json!({}));
    recover_latest(&ctx).await;
}

#[tokio::test]
async fn recovery_still_refuses_a_malformed_archive() {
    let (_, ctx) = fixture();
    let h = ctx.hub.as_ref();
    h.doc_create(
        &runbook::revision_key(42),
        json!({"document":{"tasks_in_hand":"invalid"}}),
    )
    .await
    .unwrap();
    assert!(store::apply(h, store::Input::Initialize).await.is_err());
    assert!(h.doc_get(RULES).await.unwrap().is_none());
}

#[tokio::test]
async fn recovery_keeps_an_account_even_without_a_live_login() {
    let (_, ctx) = fixture();
    let report = login("a", 1, true);
    let row = json!({"user":report.body["user"],"host":"host-a","runtime":"claude"});
    assert_eq!(Rules.handle(&ctx, &report).await, Handled::Done);
    ok(&ctx, &set("add", "accounts.a", row.clone())).await;
    let mut gone = login("a", 2, true);
    gone.body["signed_in"] = json!(false);
    gone.body.as_object_mut().unwrap().remove("host");
    assert_eq!(Rules.handle(&ctx, &gone).await, Handled::Done);
    recover_latest(&ctx).await;
    let keys = ctx.hub.doc_keys("doc.rules.login.").await.unwrap();
    let key = &keys[0];
    let login = ctx.hub.doc_get(key).await.unwrap().unwrap();
    ctx.hub.doc_delete(key, login.revision).await.unwrap();
    recover_latest(&ctx).await;
    refuse(&ctx, &set("again", "accounts.a", row)).await;
    ok(&ctx, &set("remove", "accounts.a", Value::Null)).await;
}

/// The build lists the folder of examples, so one that is added later is tested too.
#[test]
fn every_mix_example_is_accepted_but_the_one_without_models() {
    // From before the document had `models`. An example is never changed, readers still
    // accept its shape, and rules never infers a model's family (hgl-ai#3117).
    const WITHOUT_MODELS: &str = "rules/doc.rules.v2.examples/ok/v3-accounts-mix-and-holds.json";
    // The same document with them.
    const WITH_MODELS: &str = "rules/doc.rules.v2.examples/ok/v3-mix-with-model-families.json";
    let mut old = None;
    let mut passed = Vec::new();
    for (name, text) in inputs::CONTRACTS
        .iter()
        .filter(|(name, _)| name.starts_with("rules/doc.rules.v2.examples/ok/"))
    {
        let doc: Value = serde_json::from_str(text).unwrap();
        if doc.get("mix").is_none() {
            continue;
        }
        assert!(schema::accepts("doc.rules.v2", &doc), "{name}");
        if name == WITHOUT_MODELS {
            old = Some(doc);
            continue;
        }
        validate::typed(&doc).unwrap_or_else(|e| panic!("{name}: {e}"));
        passed.push(name.as_str());
    }
    assert!(passed.contains(&WITH_MODELS), "{passed:?}");

    let mut old = old.expect(WITHOUT_MODELS);
    let refused = |doc: &Value| validate::typed(doc).unwrap_err().to_string();
    // Its control seats are checked before its mix.
    assert_eq!(refused(&old), "missing model or mismatched family");
    old.as_object_mut().unwrap().remove("seat").unwrap();
    assert_eq!(refused(&old), "unknown mix model");
}

#[tokio::test]
async fn stuck_account_report_names_the_failed_read() {
    let (_, mut ctx) = fixture();
    let cut = fault::FailOnce::new(ctx.hub);
    ctx.hub = cut.clone();
    cut.arm("get:doc.rules.login.", 0, false);
    let report = login("a", 1, true);
    let Handled::Stuck(why) = Rules.handle(&ctx, &report).await else {
        panic!("failed read must hold the report");
    };
    assert!(cut.fired());
    assert!(why.contains("failed at get:doc.rules.login."), "{why}");
    assert_eq!(Rules.handle(&ctx, &report).await, Handled::Done);
}

#[test]
fn stuck_detail_keeps_context_and_masks_the_cause() {
    let err = anyhow::anyhow!("read failed\ntoken=fixture end").context("loading journal");
    assert_eq!(
        stuck(&err),
        Handled::Stuck(
            r"rules change incomplete: loading journal: read failed\n[redacted] end".into()
        )
    );
}

#[tokio::test]
async fn live_rules_limits_apply_on_set_and_clear() {
    let ctx = with_two_models().await;
    let mix = offers(&["m", "n"]);
    let old = ok(&ctx, &set("first-mix", "mix", mix.clone())).await;
    assert_eq!(old["warnings"].as_array().unwrap().len(), 2);

    let tuned = ok(
        &ctx,
        &set("operating", "rules", json!({
            "attempts": 1, "max_warnings": 1, "max_ways": 1, "max_preview_bytes": 4, "max_log_keys": 1
        })),
    ).await;
    assert_eq!(operating::attempts(ctx.hub.as_ref()).await.unwrap(), 1);
    let live = ok(&ctx, &set("live-mix", "mix", mix.clone())).await;
    assert_eq!(
        live["warnings"][1],
        "1 more offers of the mix have no usage guard"
    );

    let way = json!({"text":"Keep it short.","roles":["all"]});
    ok(&ctx, &set("first-way", "ways.first", way.clone())).await;
    refuse(&ctx, &set("too-many-ways", "ways.second", way.clone())).await;
    refuse(&ctx, &set("zero-attempts", "rules.attempts", json!(0))).await;
    refuse(
        &ctx,
        &set("over-ceiling", "rules.max_preview_bytes", json!(201)),
    )
    .await;
    refuse(
        &ctx,
        &controller(set("controller", "rules.max_warnings", json!(2))),
    )
    .await;

    let args = [
        "rules",
        "diff",
        &old["revision"].to_string(),
        &tuned["revision"].to_string(),
    ]
    .map(str::to_owned);
    let small = command::run(ctx.hub.as_ref(), &args, None).await.unwrap();
    assert!(small.text.contains("+ rules: {…"), "{}", small.text);

    ok(&ctx, &set("clear-operating", "rules", Value::Null)).await;
    assert_eq!(operating::attempts(ctx.hub.as_ref()).await.unwrap(), 8);
    let restored = ok(&ctx, &set("restored-mix", "mix", mix)).await;
    assert_eq!(restored["warnings"].as_array().unwrap().len(), 2);
    assert_ne!(restored["warnings"][1], live["warnings"][1]);
    ok(&ctx, &set("second-way", "ways.second", way)).await;
    let full = command::run(ctx.hub.as_ref(), &args, None).await.unwrap();
    assert!(
        full.text.contains("\"max_preview_bytes\":4"),
        "{}",
        full.text
    );
    assert_eq!(small.value, full.value);
}

#[tokio::test]
async fn operating_edits_refuse_document_conflicts() {
    let (_, ctx) = fixture();
    ok(&ctx, &set("lease", "scheduler.lease_ttl", json!(30))).await;
    for (id, key, value) in [
        ("refresh", "scheduler.lease_refresh_every", json!(30)),
        ("host", "kit.alive_every.bad_host", json!(1)),
        (
            "repo",
            "coordinator.follow",
            json!({".demo":{"enabled":false}}),
        ),
        (
            "notifier",
            "notifier",
            json!({"retry_min_seconds":2,"retry_max_seconds":1}),
        ),
        (
            "thresholds",
            "install.client.host-a",
            json!({"store_warn_percent":90,"store_fail_percent":80}),
        ),
    ] {
        refuse(&ctx, &set(id, key, value)).await;
    }
    ok(
        &ctx,
        &set("valid-refresh", "scheduler.lease_refresh_every", json!(29)),
    )
    .await;
}

#[tokio::test]
async fn schedules_follow_the_live_minimum_period() {
    let (_, ctx) = fixture();
    let mut row = fleet()["schedules"]["watch"].clone();
    row["spec"]["schedule"] = json!({"every":{"period":10,"offset":0}});
    ok(
        &ctx,
        &set("original-schedule", "schedules.watch", row.clone()),
    )
    .await;
    refuse(
        &ctx,
        &set("conflicting-floor", "scheduler.min_period", json!(11)),
    )
    .await;
    ok(
        &ctx,
        &set("remove-schedule", "schedules.watch", Value::Null),
    )
    .await;
    ok(&ctx, &set("raise-floor", "scheduler.min_period", json!(11))).await;
    refuse(&ctx, &set("short-period", "schedules.watch", row.clone())).await;
    ok(
        &ctx,
        &set("clear-floor", "scheduler.min_period", Value::Null),
    )
    .await;
    ok(&ctx, &set("restored-period", "schedules.watch", row)).await;
}

#[tokio::test]
async fn new_operating_edits_reject_typos_and_impossible_partial_limits() {
    let (_, ctx) = fixture();
    ok(&ctx, &set("warnings", "rules.max_warnings", json!(1))).await;
    ok(
        &ctx,
        &set("cadence", "bridge.usage_every_s.host-a", json!(600)),
    )
    .await;
    for (id, key, value) in [
        ("typo", "rules", json!({"max_warning": 2})),
        ("nested-typo", "deploy.limits", json!({"health_second": 5})),
        ("admission", "deploy.limits", json!({"pressure": 1})),
        (
            "recovery",
            "deploy.limits",
            json!({"helper_seconds":600,"missing_round_seconds":300}),
        ),
        (
            "inherited-recovery",
            "deploy.limits.helper_seconds",
            json!(86400),
        ),
        (
            "inherited-renewal",
            "seat_claude.usage_timeout.host-b",
            json!(14400),
        ),
    ] {
        refuse(&ctx, &set(id, key, value)).await;
    }
    assert_eq!(current(&ctx).await["rules"]["max_warnings"], 1);
}

/// The bridge reads a `claude` login by its host file's interval, so the live one is free.
#[tokio::test]
async fn a_live_usage_interval_is_not_held_to_the_claude_renewal_window() {
    let (_, ctx) = fixture();
    let renew = "seat_claude.renew_before.host-a";
    let timeout = "seat_claude.usage_timeout.host-a";
    let every = "bridge.usage_every_s.host-a";
    ok(&ctx, &set("window", renew, json!(1800))).await;
    ok(&ctx, &set("timeout", timeout, json!(120))).await;
    ok(&ctx, &set("as-long", every, json!(1800))).await;
    ok(&ctx, &set("longer", every, json!(7200))).await;
    // The window and the time-out are still held to each other.
    refuse(&ctx, &set("window-short", renew, json!(420))).await;
    refuse(&ctx, &set("timeout-long", timeout, json!(1500))).await;
    ok(&ctx, &set("window-least", renew, json!(421))).await;
    let now = current(&ctx).await;
    assert_eq!(now["bridge"]["usage_every_s"]["host-a"], 7200);
    assert_eq!(now["seat_claude"]["renew_before"]["host-a"], 421);
}
