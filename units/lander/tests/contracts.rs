use hgl_ai_kit::{Message, Place, clock::parse_stamp};
use hgl_ai_lander::queue::Queue;
use serde_json::{Value, json};

fn request() -> Message {
    Message::decode(
        include_bytes!("../../../contracts/lander/req.lander.land.v1.examples/ok/coordinator.json"),
        Place::new("REQ", 1),
    )
    .unwrap()
}
fn queue() -> Queue {
    serde_json::from_str(include_str!(
        "../../../contracts/lander/doc.lander.queue.v1.examples/ok/two-asks.json"
    ))
    .unwrap()
}

#[test]
fn pending_matches_the_fold_at_a_scripted_time() {
    let queue = queue();
    queue.check("hgl-ai").unwrap();
    let expected: Value = serde_json::from_str(include_str!(
        "../../../contracts/lander/cmd.lander.pending.v1.examples/ok/two-asks.json"
    ))
    .unwrap();
    assert_eq!(
        json!(queue.pending(parse_stamp("20261218T204000Z").unwrap())),
        expected["result"]
    );
    let at = queue.pending(parse_stamp("20261218T203000Z").unwrap());
    assert!(!at[0].overdue);
}

#[test]
fn withdrawal_matches_the_original_request_even_after_a_retry() {
    let mut q = queue();
    let drop: Value = serde_json::from_str(include_str!(
        "../../../contracts/lander/override.lander.v1.examples/ok/drop.json"
    ))
    .unwrap();
    let item = &drop["body"]["item"];
    q.withdraw(item).unwrap();
    let mut retried = queue().asks[1].clone();
    retried.request = "land-2376-7".into();
    q.asks.push(retried);
    assert!(q.withdraw(item).is_err());
    assert_eq!(q.asks.len(), 2);
}

#[test]
fn only_the_front_begins_and_a_lost_response_freezes_it() {
    let mut q = queue();
    let mut m = request();
    let front = q.asks[0].clone();
    assert!(q.apply(&m).is_err());
    q.settle(&front, false).unwrap();
    m.env.id = "another".into();
    q.apply(&m).unwrap();
    assert_eq!(q.asks[0].revision, 5);
    assert_eq!(q.asks[0].request, front.request);
    assert_eq!(q.asks[0].asked_at, front.asked_at);
    assert!(q.begin(&front).is_err());
    assert!(q.begin(&q.asks[1].clone()).is_err());
    q.begin(&q.asks[0].clone()).unwrap();
    let active = q.asks[0].clone();
    q.settle(&active, true).unwrap();
    assert!(q.settle(&active, true).is_err());
    assert_eq!(q.asks[0].pr, 2376);
}

#[test]
fn a_push_replaces_the_ask_and_a_foreign_request_changes_nothing() {
    let mut q = queue();
    let mut m = request();
    q.settle(&q.asks[0].clone(), false).unwrap();
    m.env.id = "new-head".into();
    m.env.about.as_mut().unwrap().head = Some("b".repeat(40));
    q.apply(&m).unwrap();
    assert_eq!(q.asks.len(), 2);
    assert_eq!(q.asks[0].request, "new-head");
    let before = q.clone();
    m.env.sender = "bridge.host-a".into();
    assert!(q.apply(&m).is_err());
    m.env.sender = "coordinator".into();
    m.env.about.as_mut().unwrap().pr = None;
    assert!(q.apply(&m).is_err());
    assert_eq!(q, before);
}

use hgl_ai_kit::{Hub, hub::memory::MemoryHub};
use hgl_ai_lander::{builds::Want, evidence::Target};

#[tokio::test]
async fn both_build_versions_require_current_originals_for_the_build_and_run() {
    let mut built = Message::decode(
        include_bytes!("../../../contracts/builder/evt.builder.built.v2.examples/ok/gate.json"),
        Place::new("EVT", 3),
    )
    .unwrap();
    let run: Value = serde_json::from_str(include_str!(
        "../../../contracts/tester/doc.tester.run.v2.examples/ok/gate.json"
    ))
    .unwrap();
    let mut verdict = built.clone();
    verdict.place.seq = 4;
    verdict.env.id = "verdict".into();
    verdict.env.kind = "evt.tester.verdict".into();
    verdict.env.sender = "tester".into();
    verdict.env.v = 1;
    verdict.body = run.clone();
    verdict.body.as_object_mut().unwrap().remove("asked");
    verdict.body["word"] = json!("pass");
    let want = Want {
        target: Target {
            repo: "demo",
            pr: 11,
            issue: 7,
            head: run["head"].as_str().unwrap(),
            main: run["base_sha"].as_str().unwrap(),
        },
        unit: "demo",
        tree: "",
        platform: "linux-x86_64",
        build_recipe: 41,
        test_recipe: 7,
        packed: &Default::default(),
    };
    let mut maker = built.body.clone();
    maker["id"] = json!("20261220-070100-abcdef");
    let mut original = run.clone();
    original["id"] = json!("20261220-070200-abcdef");
    original["build"] = maker["id"].clone();
    original["asked"]["event"]["build"] = maker["id"].clone();
    built.body["reused"] = json!({"from":maker["id"],"host":maker["host"],"how":"pass"});
    verdict.body["reused"] = json!({"from":original["id"],"host":original["host"],"how":"pass"});
    let mut restated = run.clone();
    restated["reused"] = verdict.body["reused"].clone();
    for replaced in [0, 1] {
        let (hub, _) = MemoryHub::scripted();
        let h = hub.connect("lander");
        let mut records = vec![];
        for (who, kind, value) in [
            ("builder", "build", &maker),
            ("tester", "run", &original),
            ("builder", "build", &built.body),
            ("tester", "run", &restated),
        ] {
            let name = format!("doc.{who}.{kind}.{}", value["id"].as_str().unwrap());
            let writer = hub.connect(who);
            let rev = writer.doc_create(&name, value.clone()).await.unwrap();
            records.push((writer, name, rev, value.clone()));
        }
        for version in [1, 2] {
            built.env.v = version;
            assert_eq!(
                want.verdict_state(&h, &built, &verdict)
                    .await
                    .unwrap()
                    .records
                    .len(),
                4
            );
        }
        for field in [
            "head",
            "base_sha",
            "build",
            "purpose",
            "arch",
            "unit",
            "recipe_rev",
        ] {
            let mut wrong = verdict.clone();
            wrong.body[field] = json!("other");
            assert!(
                want.verdict_state(&h, &built, &wrong).await.is_err(),
                "{field}"
            );
        }
        let (writer, key, rev, mut value) = records.swap_remove(replaced);
        value["replaced"] = json!({"by":"20261220-080000-bbbbbb","override":"fresh"});
        writer.doc_update(&key, value, rev).await.unwrap();
        assert!(want.verdict_state(&h, &built, &verdict).await.is_err());
    }
}

#[test]
fn a_drop_after_a_missed_push_matches_the_pre_recovery_entry() {
    let mut q = queue();
    let front = q.asks[0].clone();
    let mut item = json!({"repo":front.repo,"pr":front.pr,"head":front.head,"id":front.request,"at":front.revision});
    assert!(q.withdraw(&item).is_err());
    item["at"] = json!(front.revision - 1);
    assert!(q.withdraw_missed(&front, &item).is_err());
    item["at"] = json!(front.revision);
    q.withdraw_missed(&front, &item).unwrap();
    assert_eq!(q.asks.len(), 1);
    assert!(q.withdraw_missed(&front, &item).is_err());
}
