//! The owner's ways of working and the deputy's wakes (hgl-ai#3984).
use super::{deputy::refused, *};

fn way(text: &str, roles: &[&str]) -> Value {
    json!({"text":text,"roles":roles})
}
fn wakes(row: Value) -> Value {
    json!({"rows":[row]})
}
fn instead(event: &str, when: Value) -> Value {
    json!({"event":event,"when":when,"stage":"instead","minutes":10,"per_day":5})
}
async fn show(ctx: &Ctx, args: &[&str]) -> hgl_ai_kit::command::Done {
    let args = [&["rules", "show"][..], args].concat();
    let args: Vec<_> = args.iter().map(|a| a.to_string()).collect();
    command::run(ctx.hub.as_ref(), &args, None).await.unwrap()
}

#[tokio::test]
async fn each_check_of_a_way_refuses_with_its_reason() {
    let (_, ctx) = fixture();
    let one_line = "text must be one line of 1 to 200 characters: ways.x";
    for (i, (row, why)) in [
        (way("Short.\nThen the reason.", &["all"]), one_line),
        (way("Short.\u{2028}Then the reason.", &["all"]), one_line),
        (way("  ", &["all"]), one_line),
        (way(&"é".repeat(201), &["all"]), one_line),
        (json!({"roles":["all"]}), one_line),
        (way("Short.", &[]), "needs a role: ways.x"),
        (json!({"text":"Short."}), "needs a role: ways.x"),
        (
            way("Short.", &["deputy", "janitor"]),
            "no such role: ways.x names janitor",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let one = set(&format!("one{i}"), "ways.x", row.clone());
        refused(&ctx, &one, why).await;
        let whole = set(&format!("whole{i}"), "ways", json!({"x":row}));
        refused(&ctx, &tapped(whole), why).await;
    }
    let id = set("id", "ways", json!({"a b":way("Short.", &["all"])}));
    refused(&ctx, &id, "invalid id of a way of working: a b").await;
    let longest = way(&"é".repeat(200), &["deputy", "all"]);
    ok(&ctx, &tapped(set("good", "ways.x", longest.clone()))).await;
    assert_eq!(current(&ctx).await["ways"], json!({"x":longest}));
}

#[tokio::test]
async fn the_sixty_first_way_is_refused() {
    let (_, ctx) = fixture();
    let mut all: serde_json::Map<_, _> = (1..=60)
        .map(|n| (format!("w{n}"), way("Short.", &["all"])))
        .collect();
    ok(&ctx, &set("sixty", "ways", json!(all))).await;
    let why = "at most 60 ways of working, not 61";
    let more = way("Plain words.", &["deputy"]);
    refused(&ctx, &set("one", "ways.w61", more.clone()), why).await;
    all.insert("w61".into(), more.clone());
    refused(&ctx, &set("whole", "ways", json!(all)), why).await;
    // One can still be corrected, and one taken back makes place.
    ok(&ctx, &set("correct", "ways.w1", more.clone())).await;
    ok(&ctx, &set("back", "ways.w2", Value::Null)).await;
    ok(&ctx, &set("again", "ways.w61", more)).await;
}

#[tokio::test]
async fn one_line_is_taken_back() {
    let (_, ctx) = fixture();
    let (short, plain) = (way("Short.", &["deputy"]), way("Plain words.", &["all"]));
    ok(&ctx, &tapped(set("short", "ways.short", short.clone()))).await;
    let both = ok(&ctx, &tapped(set("plain", "ways.plain", plain.clone()))).await;
    ok(&ctx, &tapped(set("off", "ways.plain", Value::Null))).await;
    assert_eq!(current(&ctx).await["ways"], json!({"short":short}));
    // The take-back can be taken back too.
    ok(&ctx, &tapped(revert("undo", &both["revision"]))).await;
    assert_eq!(
        current(&ctx).await["ways"],
        json!({"short":short,"plain":plain})
    );
}

#[tokio::test]
async fn each_check_of_a_wake_refuses_with_its_reason() {
    let (_, ctx) = fixture();
    let p1 = "a p1 question never waits: wakes.rows[0]";
    let question = "evt.roles.question";
    for (i, (row, why)) in [
        (
            json!({"event":"evt.deploy.rolled_bak","stage":"count"}),
            "no such event: wakes.rows[0] names evt.deploy.rolled_bak",
        ),
        (
            json!({"event":"evt.common.up","stage":"count"}),
            "no such event",
        ),
        (
            json!({"event":"evt.watcher.stall","when":{"knd":["disk"]},"stage":"count"}),
            "evt.watcher.stall has no such field: wakes.rows[0] names knd",
        ),
        (instead(question, json!({})), p1),
        (instead(question, json!({"priority":["p2","p1"]})), p1),
        (instead(question, json!({"type":["ask"]})), p1),
        (instead(question, json!({"title":["Which host?"]})), p1),
        (instead("evt.release.question", json!({})), p1),
    ]
    .into_iter()
    .enumerate()
    {
        let m = set(&format!("bad{i}"), "wakes", wakes(row));
        refused(&ctx, &m, why).await;
        let mut approved = tapped(m);
        approved.env.id.push_str("-tap");
        refused(&ctx, &approved, why).await;
    }
    // The shape's own checks still hold.
    let shape = json!({"event":"evt.deploy.rolled_back","stage":"beside"});
    refuse(&ctx, &set("shape", "wakes", wakes(shape))).await;
}

#[tokio::test]
async fn known_events_with_their_fields_are_taken() {
    let (_, ctx) = fixture();
    let question = "evt.roles.question";
    let rows = json!([
        instead(question, json!({"priority":["p2","p3"]})),
        instead(question, json!({"type":["message"]})),
        {"event":question,"when":{"priority":["p1"]},"stage":"beside","per_day":5},
        {"event":question,"stage":"count"},
        // Fields that only an arm, or another file, gives.
        {"event":"evt.watcher.stall","when":{"kind":["disk"],"level":["critical"]},"stage":"count"},
        {"event":"evt.builder.built","when":{"platform":["linux"]},"stage":"count"},
        {"event":"evt.release.question","when":{"priority":["p1"]},"stage":"count"},
        // What the kit publishes for every unit.
        {"event":"evt.lander.override","when":{"outcome":["refused"]},"stage":"count"},
        {"event":"evt.watcher.up","when":{"host":["build-1"]},"stage":"count"},
    ]);
    let value = json!({"rows":rows,"gather_minutes":5});
    ok(&ctx, &tapped(set("good", "wakes", value.clone()))).await;
    assert_eq!(current(&ctx).await["wakes"], value);
}

#[tokio::test]
async fn only_the_owners_tap_and_the_operator_set_a_line() {
    let (_, ctx) = fixture();
    let first = ok(&ctx, &set("first", "tasks_in_hand", json!(1))).await;
    ok(&ctx, &set("way", "ways.x", way("Short.", &["all"]))).await;
    let count = json!({"event":"evt.deploy.rolled_back","stage":"count"});
    ok(&ctx, &tapped(set("wake", "wakes", wakes(count)))).await;
    let before = current(&ctx).await;
    for (m, section) in [
        (set("a", "ways.y", way("Long.", &["all"])), "ways"),
        (set("b", "ways.x", Value::Null), "ways"),
        (set("c", "wakes", Value::Null), "wakes"),
        (revert("d", &first["revision"]), "ways"),
    ] {
        let only = format!("only the owner and the operator may set {section}");
        refused(&ctx, &controller(m.clone()), &only).await;
        let mut m = from("owner", m);
        m.env.id.push_str("-table");
        refused(&ctx, &m, "needs a tap by the owner").await;
        let reply = Rules.request(&ctx, &m).await;
        assert_eq!(reply.value, Some(json!({"needs":"tap"})));
    }
    assert_eq!(current(&ctx).await, before);
}

/// Earlier versions checked only the shape of both sections.
#[tokio::test]
async fn stored_faulty_rows_block_nothing_else() {
    let (_, ctx) = fixture();
    let faulty = json!({"event":"evt.gone.away","stage":"count"});
    let mut ways: serde_json::Map<_, _> = (1..=62)
        .map(|n| (format!("w{n}"), way("Short.", &["all"])))
        .collect();
    ways.insert("tab".into(), way("Short.\tThen the reason.", &["all"]));
    let stored = json!({"ways":ways,"wakes":wakes(faulty.clone())});
    ctx.hub.doc_create(RULES, stored.clone()).await.unwrap();

    ok(&ctx, &set("other", "tasks_in_hand", json!(2))).await;
    ok(&ctx, &set("less", "ways.w1", Value::Null)).await;
    recover_latest(&ctx).await;
    let more = set("more", "ways", stored["ways"].clone());
    refused(&ctx, &more, "at most 60 ways of working, not 63").await;
    let good = json!({"event":"evt.deploy.rolled_back","stage":"count"});
    let added = json!({"rows":[faulty,good]});
    ok(&ctx, &set("added", "wakes", added)).await;
    ok(&ctx, &set("settled", "wakes", wakes(good))).await;
    let back = set("back", "wakes", wakes(faulty));
    refused(&ctx, &back, "no such event").await;
}

#[tokio::test]
async fn show_ways_prints_them_as_lines() {
    let (_, ctx) = fixture();
    let first = ok(&ctx, &set("first", "tasks_in_hand", json!(1))).await;
    let none = show(&ctx, &["ways"]).await;
    assert_eq!(none.text, "no ways of working");
    assert_eq!(none.value, json!({"revision":first["revision"],"ways":{}}));

    let mut short = way("Short: the decision first.", &["deputy", "architect"]);
    short["thread"] = json!("c-39830001");
    let ways = json!({"short":short,"plain":way("Plain words.", &["all"])});
    let done = ok(&ctx, &set("ways", "ways", ways.clone())).await;
    let shown = show(&ctx, &["ways"]).await;
    let mut lines: Vec<_> = shown.text.lines().collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            "plain (all): Plain words.",
            "short (deputy, architect): Short: the decision first. [c-39830001]",
        ]
    );
    assert_eq!(
        shown.value,
        json!({"revision":done["revision"],"ways":ways})
    );
    let old = first["revision"].to_string();
    let old = show(&ctx, &["ways", "--revision", &old]).await;
    assert_eq!(old.text, "no ways of working");
    // Without a section it is the whole document, as before.
    assert_eq!(show(&ctx, &[]).await.value["document"], current(&ctx).await);
}
