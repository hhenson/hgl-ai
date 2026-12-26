//! `note.triage` names a repository and no issue (hgl-ai#4554): its turn is the control
//! seat's own, and the coordinator waits for the end of it on the hub.
use super::*;

fn triage_rules(holds: Value) -> Value {
    let mut rules = rules(holds);
    rules["seat"][0]["role"] = json!("triage");
    rules
}

async fn pass(h: &H, id: &str, repo: &str) -> Place {
    let about = kit::About {
        repo: Some(repo.into()),
        ..Default::default()
    };
    let note = Draft::new("note.triage", json!({"cause":"daily"}));
    h.p.connect("coordinator")
        .send_note("desk", note.id(id).about(about))
        .await
        .unwrap()
        .place
}

/// The start and the end of the one turn of each note, in the order of the hub. Each
/// names the seat and the note, and no task.
fn turns(h: &H, notes: &[&str]) -> Vec<(Message, Message)> {
    let mut events = h.events("evt.bridge.turn").into_iter();
    let turns: Vec<_> = notes
        .iter()
        .map(|note| {
            let (start, end) = (events.next().unwrap(), events.next().unwrap());
            assert_eq!(start.body["phase"], "started");
            assert_eq!(start.body["id"], end.body["id"]);
            for event in [&start, &end] {
                let body = &event.body;
                assert_eq!(body["seat"], json!({"kind":"control","name":"desk"}));
                assert_eq!(body["role"], "triage");
                assert_eq!(body["notes"].as_array().unwrap().len(), 1);
                assert_eq!(body["notes"][0]["id"], *note);
                assert_eq!(body["notes"][0]["kind"], "triage");
                assert_eq!(body["can_write"], false);
                assert!(body.get("task").is_none() && body.get("binding").is_none());
            }
            (start, end)
        })
        .collect();
    assert!(events.next().is_none());
    turns
}

fn opened_no_topic(h: &H) {
    let writes = h.p.hub.writes();
    assert!(
        writes
            .iter()
            .all(|w| !w.name.starts_with("doc.bridge.seat.topic."))
    );
    for seat in writes.iter().filter(|w| w.name == SEAT) {
        assert_eq!(seat.value["topics"], json!([]));
    }
}

crate::integration_items!("tests_contracts_triage.rs");

async fn wait_for_build_request(h: &H) {
    h.until_without_crash(|hub| !messages(hub, "req.builder.run").is_empty())
        .await;
}
