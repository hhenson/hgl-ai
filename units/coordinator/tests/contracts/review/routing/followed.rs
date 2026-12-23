//! No review and no landing is asked for in a followed repository (#3110).
use super::landing::{asked, give, lands};
use super::*;

/// As `lands`, but demo is followed.
pub(super) fn follows() -> Dispatch {
    let landing = json!({
        "github":{"gate":{"demo":{"followed":true,"tier3_paths":["sensitive/"],
            "review_receipt":false,"units":{"repository":{"verdicts":["linux-x86_64"]}}}}},
        "landing":{"overriders":[]}
    });
    Dispatch {
        landing: serde_json::from_value(landing).unwrap(),
        ..lands()
    }
}

/// What went to a seat or to another unit.
fn sent(p: &Player) -> Vec<String> {
    let all = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    all.map(|m| m.env.kind)
        .filter(|k| k.starts_with("note.") || k.starts_with("req."))
        .collect()
}

#[tokio::test]
async fn a_change_that_is_ready_is_landed_only_where_the_repository_is_served() {
    for followed in [false, true] {
        let (p, unit, ctx) = prepared().await;
        let answering = p.answer_requests(&unit).await;
        let by = || if followed { follows() } else { lands() };
        for m in [
            pr(4, "read", HEAD, None),
            pr(5, "opened-with-files", HEAD, Some(12)),
            ready(6, HEAD, Some(40)),
        ] {
            assert_eq!(by().handle(&ctx, &m).await, Handled::Done);
        }
        let inputs = by().review_inputs(ctx.hub.as_ref()).await.unwrap();
        if followed {
            assert_eq!(by().handle(&ctx, &changed(7)).await, Handled::Done);
            assert_eq!(sent(&p), Vec::<String>::new());
            assert!(!all(&p, "evt.coordinator.decision").iter().any(on_inputs));
            assert!(inputs.is_empty());
            // It is Ready and quiet. Once it is served, any offer takes it up.
            give(&ctx, &changed(8)).await;
            assert_eq!(sent(&p), ["req.lander.land"]);
            let all = all(&p, "evt.coordinator.decision");
            assert_eq!(all.iter().filter(|m| on_inputs(m)).count(), 1);
        } else {
            assert_eq!(sent(&p), ["req.lander.land"]);
            assert_eq!(inputs.len(), 1);
        }
        assert!(answering.findings().is_empty());
    }
}

/// The settings can stop to serve a repository with a change under review.
#[tokio::test]
async fn a_change_under_review_is_not_landed_while_its_repository_is_followed() {
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let clean = receipt(&asks(&p)[0], 41, NEON, "clean");
    let before = sent(&p);
    for m in [clean, changed(42)] {
        assert_eq!(follows().handle(&ctx, &m).await, Handled::Done);
    }
    assert_eq!(sent(&p), before);

    // The review that came meanwhile counts once it is served again.
    give(&ctx, &changed(43)).await;
    assert_eq!(asked(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

/// Other rules, which offer every held task again.
pub(super) fn offer(p: &Player, id: &str) -> Message {
    let mut m = changed(0);
    m.env.id = id.into();
    inject(p, &mut m);
    m
}
