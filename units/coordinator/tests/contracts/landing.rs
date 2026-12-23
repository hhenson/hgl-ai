//! Which landing records may close a task.
use super::*;

/// After both receipts of `review-two-stages`, EVT 41 and 53.
const LANDED: u64 = 54;

/// A landing of the task in hand, whose review seats are that task's.
fn landed(name: &str) -> Message {
    let mut m = Message::decode(
        &serde_json::to_vec(&example(&format!(
            "lander/evt.lander.landed.v1.examples/ok/{name}.json"
        )))
        .unwrap(),
        Place::new("EVT", LANDED),
    )
    .unwrap();
    let about = m.env.about.as_mut().unwrap();
    about.repo = Some("hgl-ai".into());
    about.issue = Some(2385);
    if let Some(review) = m.body.get_mut("review") {
        for stage in review["stages"].as_array_mut().unwrap() {
            assert!(stage["seq"].as_u64().unwrap() < LANDED);
            stage["seat"]["repo"] = json!("hgl-ai");
            stage["seat"]["issue"] = json!(2385);
        }
    }
    m
}

/// Give a landing to a task in hand: the answer, and whether the task ended.
/// A refused landing also leaves main unsaved.
async fn close_with(m: &Message) -> (Handled, bool) {
    let (p, unit, ctx, labelled) = setup().await;
    let answering = p.answer_requests(&unit).await;
    assert_eq!(dispatch().handle(&ctx, &labelled).await, Handled::Done);
    let task = json!({"repo":"hgl-ai","issue":2385});
    let outcome = dispatch().handle(&ctx, m).await;
    let main = ctx
        .hub
        .doc_get("doc.coordinator.main.hgl-ai")
        .await
        .unwrap();
    assert_eq!(main.is_none(), matches!(outcome, Handled::Refused(_)));
    let pool = ctx
        .hub
        .doc_get("doc.coordinator.pool")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pool.value["row"]["task"], task);
    assert!(answering.findings().is_empty());
    (outcome, pool.value["row"]["work"]["ended"] == true)
}

#[tokio::test]
async fn a_landing_with_or_without_review_evidence_closes_its_task() {
    for name in ["by-rules", "by-override", "by-owner", "review-two-stages"] {
        assert_eq!(
            close_with(&landed(name)).await,
            (Handled::Done, true),
            "{name}"
        );
    }
    // An absent mark is a landing by the rules.
    let mut m = landed("review-two-stages");
    m.body.as_object_mut().unwrap().remove("mark");
    assert_eq!(close_with(&m).await, (Handled::Done, true));
}

/// The mark `followed` has the owner's shape, with or without the main before it.
#[tokio::test]
async fn a_followed_landing_closes_its_task_without_override_or_review() {
    let mut m = landed("by-owner");
    m.body["mark"] = json!("followed");
    assert_eq!(close_with(&m).await, (Handled::Done, true));
    m.body["merge"]["previous_main"] = json!("a".repeat(40));
    assert_eq!(close_with(&m).await, (Handled::Done, true));
    for (field, value) in [
        ("override", landed("by-override").body["override"].clone()),
        ("review", landed("review-two-stages").body["review"].clone()),
        ("override", Value::Null),
        ("review", Value::Null),
        ("merge", json!({})),
    ] {
        let mut m = m.clone();
        m.body[field] = value;
        let (outcome, ended) = close_with(&m).await;
        assert!(
            matches!(outcome, Handled::Refused(_)),
            "{field}: {outcome:?}"
        );
        assert!(!ended, "{field}");
    }
}

#[tokio::test]
async fn invalid_review_evidence_never_closes_a_task() {
    let review = landed("review-two-stages").body["review"].clone();
    let mut bad = Vec::new();
    // The three examples that #2903 left out.
    for name in ["by-override", "by-owner"] {
        let mut m = landed(name);
        m.body["review"] = review.clone();
        bad.push((name, m));
    }
    let mut change = |why, edit: fn(&mut Value)| {
        let mut m = landed("review-two-stages");
        edit(&mut m.body["review"]);
        bad.push((why, m));
    };
    change("missing seq", |r| {
        r["stages"][1].as_object_mut().unwrap().remove("seq");
    });
    change("zero seq", |r| r["stages"][0]["seq"] = json!(0));
    change("null", |r| *r = Value::Null);
    change("no revision", |r| {
        r.as_object_mut().unwrap().remove("revision");
    });
    change("stages by name", |r| r["stages"] = json!({"first":41}));
    change("a seat's written name", |r| {
        r["stages"][0]["seat"] = json!("review-demo#12")
    });
    change("unknown carry", |r| r["stages"][0]["carry"] = json!("text"));
    for (why, m) in bad {
        let (outcome, ended) = close_with(&m).await;
        assert!(matches!(outcome, Handled::Refused(_)), "{why}: {outcome:?}");
        assert!(!ended, "{why}");
    }
}

/// Each stage holds on its own. The control differs only in what is refused.
#[tokio::test]
async fn inconsistent_review_stages_never_close_a_task() {
    type Edit = fn(&mut Value);
    let cases: [(&str, Edit, Edit); 3] = [
        (
            "one receipt for two stages",
            |s| s[1]["seq"] = json!(41),
            |s| s[1]["seq"] = json!(42),
        ),
        (
            "two stages of one name",
            |s| s[1]["stage"] = json!("first"),
            |s| s[1]["stage"] = json!("second"),
        ),
        (
            "no stages",
            |s| s.as_array_mut().unwrap().clear(),
            |s| s.as_array_mut().unwrap().truncate(1),
        ),
    ];
    for (why, bad, good) in cases {
        let mut m = landed("review-two-stages");
        bad(&mut m.body["review"]["stages"]);
        let (outcome, ended) = close_with(&m).await;
        assert!(matches!(outcome, Handled::Refused(_)), "{why}: {outcome:?}");
        assert!(!ended, "{why}");
        let mut m = landed("review-two-stages");
        good(&mut m.body["review"]["stages"]);
        assert_eq!(close_with(&m).await, (Handled::Done, true), "{why}");
    }
}

/// The schema refuses a commit of zeros in each place that a landing has one.
#[tokio::test]
async fn a_landing_with_a_commit_of_zeros_never_closes_a_task() {
    for field in ["merge_commit", "resulting_main", "previous_main"] {
        for (commit, ends) in [("0".repeat(40), false), ("a".repeat(40), true)] {
            let mut m = landed("by-rules");
            m.body["merge"][field] = json!(commit);
            let (outcome, ended) = close_with(&m).await;
            assert_eq!(ended, ends, "{field} {commit}");
            assert_eq!(matches!(outcome, Handled::Refused(_)), !ends, "{outcome:?}");
        }
    }
}
