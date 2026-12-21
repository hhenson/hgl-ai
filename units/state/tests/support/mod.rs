use hgl_ai_kit::{Ctx, Handled, Message, Place, Unit, hub::nats::MAX_DOC_BYTES};
use hgl_ai_state::{Projector, command};
use serde_json::{Value, json};

fn event(v: &Value, seq: u64) -> Message {
    Message::decode(&serde_json::to_vec(v).unwrap(), Place::new("EVT", seq)).unwrap()
}

// Run the same fault sequence against MemoryHub and the real bucket limit.
pub async fn large_skips(c: &Ctx) {
    let turn: Value = serde_json::from_str(include_str!(
        "../../../../contracts/bridge/evt.bridge.turn.v2.examples/ok/ended.json"
    ))
    .unwrap();
    let mut skip: Value = serde_json::from_str(include_str!(
        "../../../../contracts/common/override-record.v1.examples/ok/skip-done.json"
    ))
    .unwrap();
    let p = Projector::default();
    for seq in [1, 3] {
        let mut wire = turn.clone();
        let id = format!("turn-{seq}");
        wire["env"]["id"] = json!(id);
        wire["body"]["thinking"] =
            json!({"kind":"full","runtime":"claude","text":"x".repeat(600_000)});
        let m = event(&wire, seq);
        skip["env"]["id"] = json!(format!("skip-{seq}"));
        skip["body"]["request"] = json!(format!("request-{seq}"));
        skip["body"]["item"]["id"] = json!(id);
        skip["body"]["aside"] = json!(id);
        c.hub
            .doc_create(
                &format!("doc.state.aside.{id}"),
                json!({"message":m.to_json(),"place":m.place,"skip":skip["body"]["request"]}),
            )
            .await
            .unwrap();
        assert_eq!(p.handle(c, &event(&skip, seq + 1)).await, Handled::Done);
    }
    for projector in [&p, &Projector::default()] {
        assert_eq!(projector.handle(c, &event(&skip, 4)).await, Handled::Done);
        let first = c
            .hub
            .doc_get("doc.state.unit.state")
            .await
            .unwrap()
            .unwrap()
            .value;
        assert!(serde_json::to_vec(&first).unwrap().len() <= MAX_DOC_BYTES);
        assert_eq!(first["parts"], 2);
        let second = c
            .hub
            .doc_get("doc.state.unit.state.2")
            .await
            .unwrap()
            .unwrap()
            .value;
        assert!(serde_json::to_vec(&second).unwrap().len() <= MAX_DOC_BYTES);
        assert_eq!(second["part"], 2);
        assert_eq!(second["folded"], first["folded"]);
        for (part, n) in [(&first, 1), (&second, 3)] {
            let item = &part["aside"][0];
            assert_eq!(item["place"]["seq"], n);
            assert_eq!(
                item["message"]["body"]["thinking"]["text"]
                    .as_str()
                    .unwrap()
                    .len(),
                600_000
            );
        }
        let status = command::run(c.hub.as_ref(), &["status".into()])
            .await
            .unwrap();
        assert_eq!(status.value["aside"].as_array().unwrap().len(), 2);
        assert!(!status.text.contains("thinking"));
    }
    let args = ["get".into(), "unit.state.2".into()];
    assert!(command::run(c.hub.as_ref(), &args).await.is_ok());
    skip["env"]["id"] = json!("give-back");
    skip["body"]["way"] = json!("unskip");
    skip["body"]["request"] = json!("retry");
    assert_eq!(p.handle(c, &event(&skip, 5)).await, Handled::Done);
    assert!(command::run(c.hub.as_ref(), &args).await.is_err());
    let status = command::run(c.hub.as_ref(), &["status".into()])
        .await
        .unwrap();
    assert_eq!(status.value["aside"].as_array().unwrap().len(), 1);
    assert_eq!(status.value["aside"][0]["id"], "turn-1");
}

pub async fn oversized_rebuild(c: &Ctx) {
    use hgl_ai_kit::WayOutcome;
    let p = Projector::default();
    let key = "doc.state.unit.lander.2";
    for seq in 1..=2 {
        let mut v: Value = serde_json::from_str(include_str!(
            "../../../../contracts/common/override-record.v1.examples/ok/merge-done.json"
        ))
        .unwrap();
        v["env"]["id"] = json!(format!("merge-{seq}"));
        v["body"]["request"] = json!(format!("request-{seq}"));
        v["body"]["reason"] = json!("x".repeat(600_000));
        assert_eq!(p.handle(c, &event(&v, seq)).await, Handled::Done);
    }
    let mut old = c.hub.doc_get(key).await.unwrap().unwrap();
    old.value["overrides"][0]["outcome"] = json!("refused");
    let revision = c
        .hub
        .doc_update(key, old.value.clone(), old.revision)
        .await
        .unwrap();
    let mut v: Value = serde_json::from_str(include_str!(
        "../../../../contracts/state/override.state.v1.examples/ok/rebuild.json"
    ))
    .unwrap();
    v["body"]["item"]["id"] = json!(key);
    let req = event(&v, 3);
    let ov = serde_json::from_value(req.body.clone()).unwrap();
    assert!(matches!(p.way(c, &req, &ov).await, WayOutcome::Refused(_)));
    let current = c.hub.doc_get(key).await.unwrap().unwrap();
    assert_eq!(current.revision, revision);
    assert!(current.value == old.value);
}
