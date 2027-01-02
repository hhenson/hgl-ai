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
            "demo.bad=key",
            programs(1),
            "turn_programs has an invalid repository: `demo.bad=key`",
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
        refused(&ctx, &set(&format!("one{i}"), &key, rows.clone()), why).await;
        let whole = json!({"other":programs(1),(repo):rows});
        refused(
            &ctx,
            &set(&format!("whole{i}"), "turn_programs", whole),
            why,
        )
        .await;
    }
}

/// The key of a request takes each name that `is_repo` takes.
#[tokio::test]
async fn one_repository_is_set_by_its_name() {
    let (_, ctx) = fixture();
    let longest = format!("a-{}", "b".repeat(98));
    let names = [
        "demo", "demo-app", "other.js", "Demo", "9lives", "_x", "-x", &longest,
    ];
    // Eight rows are taken, and another repository may have the same names.
    let mut all = json!({});
    for (i, name) in names.into_iter().enumerate() {
        let key = format!("turn_programs.{name}");
        let reply = Rules
            .request(&ctx, &set(&format!("set{i}"), &key, programs(8)))
            .await;
        assert_eq!(reply.state, State::Done, "{name}: {reply:?}");
        all[name] = programs(8);
        assert_eq!(current(&ctx).await["turn_programs"], all);
    }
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

const CHANGES: [&str; 5] = ["one", "whole", "drop one", "drop whole", "revert"];

/// A document with a row, and the operator's request for one of [`CHANGES`].
async fn change(name: &str) -> (Ctx, Message) {
    let (_, ctx) = fixture();
    let first = ok(&ctx, &set("first", "tasks_in_hand", json!(1))).await;
    ok(&ctx, &set("demo", "turn_programs.demo", programs(1))).await;
    let m = match name {
        "one" => set("m", "turn_programs.demo", programs(2)),
        "whole" => set("m", "turn_programs", json!({"demo":programs(2)})),
        "drop one" => set("m", "turn_programs.demo", Value::Null),
        "drop whole" => set("m", "turn_programs", Value::Null),
        _ => revert("m", &first["revision"]),
    };
    (ctx, m)
}

/// Each change that was taken is named, not the first alone.
#[tokio::test]
async fn the_controller_and_an_untapped_owner_change_nothing() {
    let mut taken = Vec::new();
    for name in CHANGES {
        for who in ["controller", "owner"] {
            let (ctx, m) = change(name).await;
            let (m, why) = match who {
                "owner" => (from("owner", m), "needs a tap by the owner"),
                _ => (
                    controller(m),
                    "only the owner and the operator may set turn_programs",
                ),
            };
            let before = current(&ctx).await;
            let reply = Rules.request(&ctx, &m).await;
            let told = reply.reason.as_deref().is_some_and(|r| r.contains(why));
            if reply.state != State::Refused || !told || current(&ctx).await != before {
                taken.push(format!("{who}: {name}"));
            }
        }
    }
    assert!(taken.is_empty(), "{taken:?}");
}

#[tokio::test]
async fn the_operator_and_the_owners_tap_make_each_change() {
    for name in CHANGES {
        for tap in [false, true] {
            let (ctx, m) = change(name).await;
            ok(&ctx, &if tap { tapped(m) } else { m }).await;
            let rows = match name {
                "one" | "whole" => programs(2),
                _ => Value::Null,
            };
            assert_eq!(current(&ctx).await["turn_programs"]["demo"], rows, "{name}");
        }
    }
}
