//! The rows of `turn_programs` (hgl-ai#7884).
use super::{deputy::refused, *};

fn program(name: &str, file: &str) -> Value {
    json!({"name":name,"unit":"compiler","step":"build","file":file,"for":"Compiles a test program."})
}
fn programs(count: usize) -> Value {
    (0..count)
        .map(|n| program(&format!("p{n}"), &format!("bin/p{n}")))
        .collect()
}
/// What the schema takes and rules refuse: a repository, its rows and the reason.
fn bad() -> [(&'static str, Value, &'static str); 5] {
    [
        (
            "demo",
            programs(9),
            "turn_programs.demo[8] (p8): a repository has at most 8 rows",
        ),
        (
            "demo",
            json!([program("democ", "bin/democ"), program("democ", "out/democ")]),
            "turn_programs.demo[1] (democ): an earlier row has this name",
        ),
        (
            "demo",
            json!([
                program("democ", "bin/democ"),
                program("check", "bin/demo-check")
            ]),
            "turn_programs.demo[1] (check): name is not the last part of file bin/demo-check",
        ),
        (
            "demo",
            json!([program("bin", "bin/democ")]),
            "turn_programs.demo[0] (bin): name is not the last part of file bin/democ",
        ),
        (
            "a b",
            programs(1),
            "turn_programs has an invalid repository: `a b`",
        ),
    ]
}

#[tokio::test]
async fn the_examples_are_taken() {
    let (_, ctx) = fixture();
    for name in [
        "turn-programs",
        "turn-programs-companion-has-the-name-of-a-row",
    ] {
        let path = format!("rules/doc.rules.v2.examples/ok/{name}.json");
        let doc: Value = serde_json::from_str(&inputs::CONTRACTS[&path]).unwrap();
        let value = doc["turn_programs"].clone();
        ok(&ctx, &tapped(set(name, "turn_programs", value.clone()))).await;
        assert_eq!(current(&ctx).await["turn_programs"], value);
    }
}

#[tokio::test]
async fn a_set_refuses_each_fault_with_its_row() {
    let (_, ctx) = fixture();
    for (i, (repo, rows, why)) in bad().into_iter().enumerate() {
        let key = format!("turn_programs.{repo}");
        // The request's own schema takes no key with a space.
        let one = if repo == "a b" {
            "invalid req.rules.set.v1"
        } else {
            why
        };
        refused(&ctx, &set(&format!("one{i}"), &key, rows.clone()), one).await;
        let whole = json!({"other":programs(1),(repo):rows});
        refused(
            &ctx,
            &set(&format!("whole{i}"), "turn_programs", whole),
            why,
        )
        .await;
    }
    // Eight rows are taken, and another repository may have the same names.
    ok(&ctx, &set("eight", "turn_programs.demo", programs(8))).await;
    ok(&ctx, &set("dot", "turn_programs.other.js", programs(8))).await;
    assert_eq!(
        current(&ctx).await["turn_programs"],
        json!({"demo":programs(8),"other.js":programs(8)})
    );
}

/// A rules with the contract and without these checks could store such a row.
#[tokio::test]
async fn a_stored_fault_blocks_nothing_else_and_no_revert_brings_it_back() {
    for (repo, rows, why) in bad() {
        let (_, ctx) = fixture();
        let stored = json!({"turn_programs":{(repo):rows}});
        ctx.hub.doc_create(RULES, stored).await.unwrap();
        let kept = ok(&ctx, &set("other", "tasks_in_hand", json!(2))).await;
        let more = set("more", "turn_programs.more", programs(1));
        refused(&ctx, &more, why).await;
        ok(&ctx, &set("drop", "turn_programs", Value::Null)).await;
        refused(&ctx, &revert("back", &kept["revision"]), why).await;
    }
}

#[tokio::test]
async fn only_the_owner_and_the_operator_change_them() {
    let (_, ctx) = fixture();
    let first = ok(&ctx, &set("first", "tasks_in_hand", json!(1))).await;
    ok(&ctx, &set("demo", "turn_programs.demo", programs(1))).await;
    for m in [
        set("one", "turn_programs.demo", programs(2)),
        set("drop", "turn_programs", Value::Null),
        revert("back", &first["revision"]),
    ] {
        let why = "only the owner and the operator may set turn_programs";
        refused(&ctx, &controller(m.clone()), why).await;
        let mut untapped = from("owner", m);
        untapped.env.id.push_str("-owner");
        refused(&ctx, &untapped, " needs a tap by the owner").await;
    }
    ok(&ctx, &tapped(revert("approved", &first["revision"]))).await;
    assert!(current(&ctx).await.get("turn_programs").is_none());
}
