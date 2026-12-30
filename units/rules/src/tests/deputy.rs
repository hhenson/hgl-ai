//! The deputy's section (hgl-ai#3954).
use super::*;

/// Accounts `a` and `c` (claude) and `x` (codex) on host-a, `far` on host-b; models `m` and `n`.
async fn farm() -> Ctx {
    let ctx = with_model().await;
    for (i, (name, host, runtime)) in [
        ("c", "host-a", "claude"),
        ("x", "host-a", "codex"),
        ("far", "host-b", "claude"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut m = login(name, i as u64 + 2, true);
        m.env.sender = format!("bridge.{host}");
        m.body["host"] = json!(host);
        m.body["runtime"] = json!(runtime);
        m.body["adaptor"]["runtime"] = json!(runtime);
        assert_eq!(Rules.handle(&ctx, &m).await, Handled::Done);
        let row = json!({"host":host,"runtime":runtime,"user":m.body["user"]});
        ok(
            &ctx,
            &set(&format!("farm-{name}"), &format!("accounts.{name}"), row),
        )
        .await;
    }
    ok(&ctx, &set("farm-n", "models.n", json!({"family":"claude"}))).await;
    ctx
}
fn section() -> Value {
    json!({
        "host":"host-a",
        "models":{
            "quick":{"model":"m","accounts":["a","c"]},
            "deep":{"model":"n","accounts":["x"],"effort":"high"},
        },
        "default":"quick",
        "limits":{"task":20},
    })
}
pub(super) async fn refused(ctx: &Ctx, m: &Message, why: &str) {
    refuse(ctx, m).await;
    let reason = Rules.request(ctx, m).await.reason.unwrap();
    assert!(reason.contains(why), "{reason}, not {why}");
}

#[tokio::test]
async fn each_check_refuses_with_its_reason() {
    let ctx = farm().await;
    let offer = |model: &str, accounts: &[&str]| json!({"model":model,"accounts":accounts});
    for (i, (at, value, why)) in [
        ("/default", json!("slow"), "deputy.default is no row"),
        ("/models", json!({}), "deputy.default is no row"),
        (
            "/models/deep",
            offer("gone", &["x"]),
            "deputy.models.deep names an unknown model: gone",
        ),
        (
            "/models/quick",
            offer("m", &["a", "gone"]),
            "deputy.models.quick names an unknown account: gone",
        ),
        (
            "/models/quick",
            offer("m", &["a", "far"]),
            "not on the host of the deputy: far",
        ),
        ("/host", json!("host-b"), "not on the host of the deputy"),
        (
            "/models/quick",
            offer("m", &["a", "x"]),
            "deputy.models.quick names an account of another runtime for m: x",
        ),
        // The same model in two rows.
        ("/models/deep", offer("m", &["x"]), "another runtime for m"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut bad = section();
        *bad.pointer_mut(at).unwrap() = value;
        refused(&ctx, &set(&format!("bad{i}"), "deputy", bad), why).await;
    }
    for name in ["owner", "builder-a"] {
        let mut bad = section();
        bad["name"] = json!(name);
        refused(&ctx, &set(name, "deputy", bad), "deputy.name is reserved").await;
    }
    assert_eq!(
        ok(&ctx, &set("good", "deputy", section())).await["state"],
        "changed"
    );
    assert_eq!(current(&ctx).await["deputy"], section());
}

#[tokio::test]
async fn a_row_of_the_menu_has_a_name_that_a_note_can_state() {
    let ctx = farm().await;
    let row = json!({"model":"m","accounts":["a"]});
    let named = |name: &str| {
        let mut section = section();
        section["models"][name] = row.clone();
        section
    };
    let long = "x".repeat(101);
    for (i, name) in ["", ".x", "=x", "a b", "a/b", "a:b", "é", "x\n", &long]
        .into_iter()
        .enumerate()
    {
        let bad = set(&format!("bad{i}"), "deputy", named(name));
        refused(&ctx, &bad, "deputy.models has a row with an invalid name").await;
    }
    for (i, name) in ["x", "-x", "_x", "A.b_c=d-9", &long[..100]]
        .into_iter()
        .enumerate()
    {
        ok(&ctx, &set(&format!("good{i}"), "deputy", named(name))).await;
    }
}

/// Earlier versions stored such a name.
#[tokio::test]
async fn a_stored_row_with_an_invalid_name_blocks_nothing_else() {
    let (_, ctx) = fixture();
    let row = json!({"model":"m","accounts":["a"]});
    let stored = json!({
        "accounts":{"a":{"host":"host-a","user":"hgl","runtime":"claude"}},
        "models":{"m":{"family":"claude"}},
        "deputy":{
            "host":"host-a",
            "models":{"quick":row,"a b":row},
            "default":"quick",
        },
    });
    ctx.hub.doc_create(RULES, stored.clone()).await.unwrap();

    ok(&ctx, &set("other", "tasks_in_hand", json!(2))).await;
    assert_eq!(current(&ctx).await["deputy"], stored["deputy"]);
    let limit = set("limit", "deputy.limits.task", json!(5));
    refused(&ctx, &limit, "an invalid name: a b").await;
    let mut right = stored["deputy"].clone();
    right["models"].as_object_mut().unwrap().remove("a b");
    ok(&ctx, &set("right", "deputy", right.clone())).await;
    assert_eq!(current(&ctx).await["deputy"], right);
}

#[tokio::test]
async fn its_name_is_no_other_seats() {
    let ctx = farm().await;
    let why = "deputy.name is the name of another seat";
    ok(&ctx, &set("seat", "seat", json!([control()]))).await;
    let mut named = section();
    named["name"] = json!("control");
    refused(&ctx, &set("taken", "deputy", named), why).await;
    ok(&ctx, &set("deputy", "deputy", section())).await;
    // Without a name it is `deputy`, which no seat may take afterwards.
    let mut seat = control();
    seat["name"] = json!("deputy");
    refused(&ctx, &set("late", "seat", json!([seat])), why).await;
}

#[tokio::test]
async fn only_the_owner_and_the_operator_set_it() {
    let ctx = farm().await;
    let row = json!({"model":"m","accounts":["a"]});
    let whole = set("whole", "deputy", section());
    let one = set("one", "deputy.models.x", row.clone());
    let why = "only the owner and the operator may set deputy";
    refused(&ctx, &controller(whole.clone()), why).await;
    let mut m = tapped(whole);
    m.env.id = "owner".into();
    let done = ok(&ctx, &m).await;
    refused(&ctx, &controller(one.clone()), why).await;
    let limit = set("limit", "deputy.limits.task", json!(99));
    refused(&ctx, &controller(limit), why).await;
    refused(&ctx, &controller(set("drop", "deputy", Value::Null)), why).await;
    let mut m = one;
    m.env.id = "operator".into();
    ok(&ctx, &m).await;
    assert_eq!(current(&ctx).await["deputy"]["models"]["x"], row);
    // Nor by a revert past a change of it.
    let back = controller(revert("back", &done["revision"]));
    refused(&ctx, &back, why).await;
    // The controller's other changes go on.
    ok(&ctx, &controller(set("cap", "tasks_in_hand", json!(3)))).await;
}

#[tokio::test]
async fn what_the_menu_names_stays_until_the_section_is_removed() {
    let ctx = farm().await;
    ok(&ctx, &set("add", "deputy", section())).await;
    let account = "names an unknown account";
    refused(&ctx, &set("c", "accounts.c", Value::Null), account).await;
    refused(&ctx, &set("all", "accounts", Value::Null), account).await;
    refused(
        &ctx,
        &set("m", "models.m", Value::Null),
        "names an unknown model: m",
    )
    .await;
    let mut moved = current(&ctx).await["accounts"]["c"].clone();
    moved["host"] = json!("host-b");
    refused(
        &ctx,
        &set("move", "accounts.c", moved),
        "not on the host of the deputy: c",
    )
    .await;
    let default = set("default", "deputy.models.quick", Value::Null);
    refused(&ctx, &default, "deputy.default is no row").await;
    // An account that the menu does not name goes.
    ok(&ctx, &set("far-off", "accounts.far", Value::Null)).await;

    let gone = ok(&ctx, &set("none", "deputy", Value::Null)).await;
    assert_eq!(gone["state"], "changed");
    assert!(current(&ctx).await.get("deputy").is_none());
    ok(&ctx, &set("c-off", "accounts.c", Value::Null)).await;
}

#[tokio::test]
async fn the_first_document_has_no_deputy() {
    let (_, ctx) = fixture();
    store::apply(ctx.hub.as_ref(), store::Input::Initialize)
        .await
        .unwrap();
    assert!(current(&ctx).await.get("deputy").is_none());
}

/// Earlier versions stored the section unchecked.
#[tokio::test]
async fn a_stored_faulty_section_blocks_nothing_else() {
    let (_, ctx) = fixture();
    let h = ctx.hub.as_ref();
    let stored = json!({
        "accounts":{"a":{"host":"host-a","user":"hgl","runtime":"claude"}},
        "models":{"m":{"family":"claude"}},
        "deputy":{
            "host":"host-a",
            "models":{"quick":{"model":"m","accounts":["gone","a"]}},
            "default":"quick",
        },
        "dispatch_hold":fleet()["dispatch_hold"],
    });
    h.doc_create(RULES, stored.clone()).await.unwrap();

    let kept = ok(&ctx, &set("other", "tasks_in_hand", json!(2))).await;
    let end = hgl_ai_kit::clock::parse_stamp("20261218T180000Z").unwrap();
    store::expire(h, end).await.unwrap();
    let now = current(&ctx).await;
    assert_eq!(now["dispatch_hold"]["holds"].as_array().unwrap().len(), 1);
    assert_eq!(now["deputy"], stored["deputy"]);
    recover_latest(&ctx).await;

    // Another change may not add a fault, and a change of the section must leave none.
    let drop = set("drop", "accounts.a", Value::Null);
    refused(&ctx, &drop, "names an unknown account: a").await;
    let gone = "names an unknown account: gone";
    let limit = set("limit", "deputy.limits.task", json!(5));
    refused(&ctx, &limit, gone).await;
    let row = json!({"model":"m","accounts":["a"]});
    ok(&ctx, &set("settle", "deputy.models.quick", row)).await;
    // A revert may not bring the fault back.
    refused(&ctx, &revert("back", &kept["revision"]), gone).await;
    ok(&ctx, &set("none", "deputy", Value::Null)).await;
}
