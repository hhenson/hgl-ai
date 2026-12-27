//! That a worker has nothing open is in its turn's end, with what was refused
//! (hgl-ai#3641).
use super::*;
use hgl_ai_kit::Deliveries;

const WHY: &str = "no builder reads this address";

async fn builder(w: &W) -> (std::sync::Arc<dyn hgl_ai_kit::Hub>, Deliveries) {
    let hub = w.h.p.connect(&w.h.p.identity("builder"));
    let requests = hub.requests("builder").await.unwrap();
    (hub, requests)
}

/// The builder refuses the next request. Its id.
async fn refuse(
    w: &W,
    (hub, requests): &mut (std::sync::Arc<dyn hgl_ai_kit::Hub>, Deliveries),
    why: &str,
) -> String {
    let asked = w.h.next_delivery(requests).await;
    let m = asked.message.clone().unwrap();
    let reply = json!({"id":m.env.id,"state":"refused","reason":why});
    hub.answer(&m, reply).await.unwrap();
    asked.ack().await.unwrap();
    m.env.id
}

fn refusal(id: &str) -> Value {
    json!({"refused":[{"id":id,"kind":"req.builder.run","reason":WHY}]})
}

/// How often the bridge sent a build request.
fn requested(w: &W) -> usize {
    let sent = w.h.p.hub.stored().into_iter();
    sent.filter_map(|s| s.decode().ok())
        .filter(|m| m.env.kind == "req.builder.run")
        .count()
}

/// The published ends in order, once the document has `n` and all are out.
async fn ends(w: &W, doc: &str, n: usize) -> Vec<Value> {
    w.until(doc, |d| {
        let turns = d["turns"].as_array();
        turns.is_some_and(|t| t.len() >= n && t.iter().all(|t| t["published"] == true))
    })
    .await;
    let turns = w.h.events("evt.bridge.turn").into_iter().map(|t| t.body);
    turns
        .filter(|t| matches!(t["phase"].as_str(), Some("ended" | "failed")))
        .collect()
}

crate::integration_items!("tests_contracts_idle.rs");
