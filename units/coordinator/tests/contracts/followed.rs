//! A repository that the landing settings only follow starts no task (#3110).
use super::room::{assigned, label, roomy};
use super::step::{assign, refusal, request};
use super::*;
use hgl_ai_kit::way::Override;

/// hgl-ai is followed, and demo has no such line.
pub(super) fn follows() -> Dispatch {
    Dispatch {
        landing: serde_json::from_value(json!({
            "github":{"gate":{"demo":{"tier3_paths":[]},"hgl-ai":{"followed":true}}},
            "landing":{"overriders":[]}
        }))
        .unwrap(),
        ..dispatch()
    }
}

fn rules_changed(seq: u64) -> Message {
    let e = example("rules/evt.rules.changed.v1.examples/ok/set.json");
    Message::decode(&serde_json::to_vec(&e).unwrap(), Place::new("EVT", seq)).unwrap()
}

#[tokio::test]
async fn a_followed_repository_starts_no_task_and_a_served_one_does() {
    let (mut p, unit, ctx, m) = setup().await;
    roomy(&p, 5).await;
    let answering = p.answer_requests(&unit).await;
    assert_eq!(follows().handle(&ctx, &m).await, Handled::Done);
    assert!(p.hub.stored().is_empty());
    let wait = crate::waiting::wait_of(&ctx, "hgl-ai", 2385).await.unwrap();
    assert_eq!(wait.on, "followed");
    assert_eq!(wait.owed_by, hgl_ai_kit::wait::Debtor::Owner);

    let served = label(&p, &m, 2, ("demo", 66)).await;
    assert_eq!(follows().handle(&ctx, &served).await, Handled::Done);
    assert_eq!(assigned(&p), [66]);
    // An offer of room passes the followed one by.
    let before = p.hub.stored().len();
    let changed = rules_changed(5);
    assert_eq!(follows().handle(&ctx, &changed).await, Handled::Done);
    assert_eq!(p.hub.stored().len(), before);

    // Settings without the line serve it, and the task did not get lost.
    let changed = rules_changed(6);
    assert_eq!(dispatch().handle(&ctx, &changed).await, Handled::Done);
    assert_eq!(assigned(&p), [66, 2385]);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn an_operators_step_is_refused_in_a_followed_repository() {
    let (p, _, ctx, m) = setup().await;
    assert_eq!(follows().handle(&ctx, &m).await, Handled::Done);
    let mut land = request("ov-2", 2385, json!({"step":"land"}));
    land.body["item"]["pr"] = json!(40);
    land.body["item"]["head"] = json!("0e9d8c7b6a5f4e3d2c1b0a99887766554433221f");
    for ask in [request("ov-1", 2385, assign()), land] {
        let ov: Override = serde_json::from_value(ask.body.clone()).unwrap();
        let why = refusal(follows().way(&ctx, &ask, &ov).await);
        assert!(why.contains("hgl-ai is followed"), "{why}");
    }
    // An end starts and lands nothing there, so only its own terms hold.
    let ask = request("ov-3", 2385, json!({"step":"closed"}));
    let ov: Override = serde_json::from_value(ask.body.clone()).unwrap();
    let why = refusal(follows().way(&ctx, &ask, &ov).await);
    assert!(why.contains("close it first"), "{why}");
    assert!(p.hub.stored().is_empty());
}

#[tokio::test]
async fn health_says_of_each_repository_whether_it_is_followed() {
    let (_p, _, ctx, _) = setup().await;
    let checks = follows().checks(&ctx).await;
    let check = checks.iter().find(|c| c.name == "followed").unwrap();
    assert_eq!(check.detail, "demo: served; hgl-ai: followed");
}
