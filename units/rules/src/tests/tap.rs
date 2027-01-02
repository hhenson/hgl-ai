//! Unit owner asks with the owner's tap or without it (hgl-ai#3965).
use super::*;

fn untapped(m: Message) -> Message {
    from("owner", m)
}
/// A section of a good example of the document.
macro_rules! example {
    ($file:literal, $section:literal) => {{
        let example: Value = serde_json::from_str(include_str!(concat!(
            "../../../../contracts/rules/doc.rules.v2.examples/ok/",
            $file
        )))
        .unwrap();
        example[$section].clone()
    }};
}
fn powers() -> Value {
    example!("powers.json", "powers")
}
fn review() -> Value {
    example!("review-2026-12-14.json", "review")
}
/// Account `a` is signed in there, and its row says so.
async fn placed(ctx: &Ctx, seq: u64, host: &str, user: &str, runtime: &str) -> Value {
    let mut m = login("a", seq, true);
    m.env.sender = format!("bridge.{host}");
    m.body["host"] = json!(host);
    m.body["user"] = json!(user);
    m.body["runtime"] = json!(runtime);
    m.body["adaptor"]["runtime"] = json!(runtime);
    assert_eq!(Rules.handle(ctx, &m).await, Handled::Done);
    json!({"host":host,"user":user,"runtime":runtime})
}
async fn needs_tap(ctx: &Ctx, m: &Message) {
    refuse_intact(ctx, m).await;
    let reply = Rules.request(ctx, m).await;
    assert_eq!(reply.value, Some(json!({"needs":"tap"})), "{reply:?}");
    let reason = reply.reason.unwrap();
    assert!(reason.ends_with(" needs a tap by the owner"), "{reason}");
}
/// Refused for `why`, and not for want of a tap.
async fn refused(ctx: &Ctx, m: &Message, why: &str) {
    refuse_intact(ctx, m).await;
    let reply = Rules.request(ctx, m).await;
    assert_eq!(reply.value, None, "{reply:?}");
    let reason = reply.reason.unwrap();
    assert!(reason.contains(why), "{reason}, not {why}");
}
async fn last_event(ctx: &Ctx) -> Value {
    store::log(ctx.hub.as_ref()).await.unwrap().pop().unwrap()
}

#[tokio::test]
async fn each_row_of_setters_needs_the_tap() {
    let ctx = with_model().await;
    let mut actions = json!(fleet::default_owner_only());
    actions[0] = json!("release tags only");
    let user = placed(&ctx, 2, "host-a", "other", "claude").await;
    let cases = [
        ("accounts.*.user", "accounts.a", user),
        ("accounts.*.runtime", "accounts.a", Value::Null),
        ("accounts.*.host", "accounts.a", Value::Null),
        ("runbook", "runbook", fleet()["runbook"].clone()),
        ("seat", "seat", json!([control()])),
        (
            "context",
            "context.layers.implementor",
            json!({"repo":"hgl-ai","path":"context/implementor"}),
        ),
        (
            "screen_rules",
            "screen_rules.r1",
            fleet()["screen_rules"]["r1"].clone(),
        ),
        ("review", "review", review()),
        (
            "flow",
            "flow",
            json!([{"id":"f","steps":{"ready":{"needs":[]}}}]),
        ),
        ("lander", "lander.batch.hgl-ai", json!(5)),
        (
            "deputy",
            "deputy",
            json!({
                "host":"host-b",
                "models":{"quick":{"model":"m","accounts":["a"]}},
                "default":"quick",
            }),
        ),
        ("powers", "powers", powers()),
        ("ways", "ways", example!("ways.json", "ways")),
        ("wakes", "wakes", example!("wakes.json", "wakes")),
        ("builder", "builder.step_pool_gib.build-1", json!(96)),
        (
            "tester",
            "tester",
            example!("tester-figures.json", "tester"),
        ),
        ("roles", "roles.cargo_build_jobs.host-a", json!(2)),
        (
            "turn_programs",
            "turn_programs",
            example!("turn-programs.json", "turn_programs"),
        ),
        ("hosts", "hosts", example!("hosts.json", "hosts")),
        (
            "fleet.bridge_hosts",
            "fleet",
            json!({"bridge_hosts":{"build-a":["control"]}}),
        ),
        (
            "fleet.owner_only",
            "fleet",
            json!({"bridge_hosts":{"build-a":["control"]},"owner_only":actions}),
        ),
        (
            "waivers",
            "waivers.restore",
            json!({"repo":"demo","issue":1,"head":"a".repeat(40),"proof":"reviewed","until":"20261219T000000Z"}),
        ),
    ];
    let mut tried: Vec<_> = cases.iter().map(|(row, ..)| *row).collect();
    let mut rows: Vec<_> = edit::rows().collect();
    tried.sort_unstable();
    rows.sort_unstable();
    assert_eq!(tried, rows);
    for (i, (row, key, mut value)) in cases.into_iter().enumerate() {
        // One field at a time, each with the login that the row needs.
        match row {
            "accounts.*.runtime" => value = placed(&ctx, 3, "host-a", "other", "codex").await,
            "accounts.*.host" => value = placed(&ctx, 4, "host-b", "other", "codex").await,
            _ => {}
        }
        let m = set(&format!("row{i}"), key, value);
        needs_tap(&ctx, &untapped(m.clone())).await;
        let mut no = untapped(m.clone());
        no.env.id.push_str("-explicit");
        no.body["tapped"] = json!(false);
        needs_tap(&ctx, &no).await;
        let mut denied = controller(m.clone());
        denied.env.id.push_str("-controller");
        refused(&ctx, &denied, "only the owner").await;
        let mut approved = tapped(m);
        approved.env.id.push_str("-tap");
        if row == "waivers" {
            // The tap authorizes the edit. The waiver itself still needs a reader.
            refuse(&ctx, &approved).await;
            let reply = Rules.request(&ctx, &approved).await;
            assert!(
                reply
                    .reason
                    .unwrap()
                    .contains("can honor waiver of reviewed")
            );
        } else {
            assert_eq!(ok(&ctx, &approved).await["state"], "changed", "{row}");
        }
    }
}

#[tokio::test]
async fn a_whole_account_needs_the_tap_only_for_a_new_place() {
    let ctx = with_model().await;
    let mut row = current(&ctx).await["accounts"]["a"].clone();
    row["workers"] = json!(2);
    ok(&ctx, &untapped(set("limit", "accounts.a", row.clone()))).await;
    assert_eq!(current(&ctx).await["accounts"]["a"], row);

    let user = row["user"].as_str().unwrap().to_owned();
    placed(&ctx, 2, "host-b", &user, "claude").await;
    row["host"] = json!("host-b");
    let one = set("one", "accounts.a", row.clone());
    needs_tap(&ctx, &untapped(one.clone())).await;
    let all = set("all", "accounts", json!({"a":row}));
    needs_tap(&ctx, &untapped(all)).await;
    let mut approved = tapped(one);
    approved.env.id.push_str("-tap");
    ok(&ctx, &approved).await;
    assert_eq!(current(&ctx).await["accounts"]["a"], row);
}

#[tokio::test]
async fn the_controller_does_not_set_powers() {
    let (_, ctx) = fixture();
    let first = ok(&ctx, &set("first", "tasks_in_hand", json!(1))).await;
    let why = "only the owner and the operator may set powers";
    let act = json!({"asked":"at_once","alone":"tap"});
    let whole = set("whole", "powers", powers());
    refused(&ctx, &controller(whole.clone()), why).await;
    ok(&ctx, &whole).await;
    for m in [
        set("one", "powers.task", act),
        set("drop", "powers", Value::Null),
        revert("back", &first["revision"]),
    ] {
        refused(&ctx, &controller(m), why).await;
    }
    assert_eq!(current(&ctx).await["powers"], powers());
}

#[tokio::test]
async fn roles_figures_need_the_operator_or_the_owners_tap() {
    let (_, ctx) = fixture();
    ctx.hub.doc_create(RULES, json!({})).await.unwrap();
    let before = ok(&ctx, &set("first", "tasks_in_hand", json!(1))).await;
    let jobs = "roles.cargo_build_jobs.host-a";
    let threads = "roles.rust_test_threads.host-a";
    let thread_edit = set("threads", threads, json!(7));
    needs_tap(&ctx, &untapped(thread_edit.clone())).await;
    ok(&ctx, &tapped(set("approved-threads", threads, json!(7)))).await;
    ok(&ctx, &set("jobs", jobs, json!(2))).await;
    let why = "only the owner and the operator may set roles";
    for m in [
        set("change-jobs", jobs, json!(3)),
        set("clear-jobs", jobs, Value::Null),
        set("change-threads", threads, json!(8)),
        set("clear-threads", threads, Value::Null),
        set("replace", "roles", json!({"cargo_build_jobs":{"host-a":4}})),
        set("clear", "roles", Value::Null),
        revert("back", &before["revision"]),
    ] {
        needs_tap(&ctx, &untapped(m.clone())).await;
        let mut denied = controller(m);
        denied.env.id.push_str("-controller");
        refused(&ctx, &denied, why).await;
    }
}

/// hgl-ai#8599: without the section two keys have other defaults, so absent is not empty.
#[tokio::test]
async fn places_closures_and_order_are_the_owners() {
    let (_, ctx) = fixture();
    let absent = ok(&ctx, &set("first", "tasks_in_hand", json!(1))).await;
    let closed = json!({"places":{"default":{"build":0}}});
    let why = "only the owner and the operator may set hosts";
    for m in [
        set("close", "hosts", closed.clone()),
        set("empty", "hosts", json!({})),
        set("one", "hosts.closed.host-a", json!(["demo"])),
    ] {
        needs_tap(&ctx, &untapped(m.clone())).await;
        let mut denied = controller(m);
        denied.env.id.push_str("-controller");
        refused(&ctx, &denied, why).await;
    }
    let empty = ok(&ctx, &tapped(set("owner-empty", "hosts", json!({})))).await;
    let back = revert("to-absent", &absent["revision"]);
    needs_tap(&ctx, &untapped(back.clone())).await;
    let mut denied = controller(back);
    denied.env.id.push_str("-controller");
    refused(&ctx, &denied, why).await;
    ok(&ctx, &set("operator", "hosts", closed)).await;
    let back = controller(revert("to-empty", &empty["revision"]));
    refused(&ctx, &back, why).await;
    ok(&ctx, &set("drop", "hosts", Value::Null)).await;
    let back = controller(revert("from-absent", &empty["revision"]));
    refused(&ctx, &back, why).await;
    // Other keys stay open.
    ok(&ctx, &controller(set("cap", "tasks_in_hand", json!(2)))).await;
    assert!(current(&ctx).await.get("hosts").is_none());
}

#[tokio::test]
async fn powers_are_checked() {
    let (_, ctx) = fixture();
    for (i, row) in [
        json!({"asked":"always","alone":"tap"}),
        json!({"asked":"tap"}),
        json!({"alone":"tap"}),
        json!("tap"),
    ]
    .into_iter()
    .enumerate()
    {
        let one = set(&format!("one{i}"), "powers.task", row.clone());
        refuse(&ctx, &tapped(one)).await;
        let whole = set(&format!("whole{i}"), "powers", json!({"task":row}));
        refuse(&ctx, &whole).await;
    }
}

#[tokio::test]
async fn the_first_document_has_no_powers() {
    let (_, ctx) = fixture();
    store::apply(ctx.hub.as_ref(), store::Input::Initialize)
        .await
        .unwrap();
    assert!(current(&ctx).await.get("powers").is_none());
}

#[tokio::test]
async fn tapped_is_refused_from_any_other_sender() {
    let (_, ctx) = fixture();
    ok(&ctx, &set("first", "tasks_in_hand", json!(1))).await;
    let mut pin = set("pin", "pins.bridge", fleet()["pins"]["bridge"].clone());
    pin.body["by"] = json!("deploy");
    let pin = from("deploy", pin);
    let cap = set("cap", "tasks_in_hand", json!(2));
    for m in [
        cap.clone(),
        controller(set("review", "review", review())),
        controller(cap.clone()),
        pin.clone(),
        from("console", cap.clone()),
    ] {
        for tap in [true, false] {
            let mut m = m.clone();
            m.body["tapped"] = json!(tap);
            refused(&ctx, &m, "tapped is taken from unit owner only").await;
        }
    }
    // Without the field these pass.
    ok(&ctx, &pin).await;
    ok(&ctx, &cap).await;
}

#[tokio::test]
async fn a_revert_that_brings_back_a_kept_key_needs_the_tap() {
    let (_, ctx) = fixture();
    let with = ok(&ctx, &set("add", "powers", powers())).await;
    let without = ok(&ctx, &set("drop", "powers", Value::Null)).await;
    ok(&ctx, &untapped(set("cap", "tasks_in_hand", json!(2)))).await;
    let back = revert("back", &with["revision"]);
    needs_tap(&ctx, &untapped(back.clone())).await;
    // One that leaves such keys as they are does not.
    ok(&ctx, &untapped(revert("cap-off", &without["revision"]))).await;
    ok(&ctx, &tapped(revert("approved", &with["revision"]))).await;
    assert_eq!(current(&ctx).await, json!({"powers":powers()}));
}

#[tokio::test]
async fn the_record_says_the_tap_the_thread_and_who() {
    let (_, ctx) = fixture();
    let by_owner = |id: &str, n: u32| {
        let mut m = set(id, "tasks_in_hand", json!(n));
        m.body["by"] = json!("owner");
        m.body["thread"] = json!("c-39650001");
        m
    };
    ok(&ctx, &tapped(by_owner("tap", 2))).await;
    let event = last_event(&ctx).await;
    assert_eq!(event["tapped"], true);
    assert_eq!(event["thread"], "c-39650001");
    assert_eq!(event["by"], "owner");

    ok(&ctx, &untapped(by_owner("table", 3))).await;
    let event = last_event(&ctx).await;
    assert!(event.get("tapped").is_none(), "{event}");
    assert_eq!(event["thread"], "c-39650001");
    assert_eq!(event["by"], "owner");
}

#[tokio::test]
async fn console_and_slack_are_no_askers() {
    let (_, ctx) = fixture();
    let cap = set("cap", "tasks_in_hand", json!(2));
    for sender in ["console", "slack"] {
        let m = from(sender, cap.clone());
        refused(&ctx, &m, "sender may not change rules").await;
    }
}
