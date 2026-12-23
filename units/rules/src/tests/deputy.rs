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
async fn refused(ctx: &Ctx, m: &Message, why: &str) {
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
    let mut m = from("console", whole);
    m.env.id = "console".into();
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
