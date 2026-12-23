//! That a worker has nothing open is in its turn's end, with what was refused
//! (hgl-ai#3641).
use super::*;
use futures::StreamExt;
use hgl_ai_kit::Deliveries;

const WHY: &str = "no builder reads this address";

async fn builder(w: &W) -> (std::sync::Arc<dyn hgl_ai_kit::Hub>, Deliveries) {
    let hub = w.h.p.connect(&w.h.p.identity("builder"));
    let requests = hub.requests("builder").await.unwrap();
    (hub, requests)
}

/// The builder refuses the next request. Its id.
async fn refuse(
    (hub, requests): &mut (std::sync::Arc<dyn hgl_ai_kit::Hub>, Deliveries),
    why: &str,
) -> String {
    let asked = requests.next().await.unwrap().unwrap();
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

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_refused_ready_build_leaves_its_worker_idle_with_the_reason() {
    let mut w = W::new().await;
    let mut service = builder(&w).await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.answers(with_usage(H1));
    w.assign("work").await;
    let id = refuse(&mut service, WHY).await;
    let end = ends(&w, DOC, 1).await.remove(0);
    assert_eq!(end["outcome"], "clean");
    assert_eq!(end["idle"], refusal(&id));
    // Nothing is kept to send again, here or after a restart.
    assert_eq!(w.h.doc(DOC).await["asks"], json!([]));
    w.beats(2).await;
    running.stop().await.unwrap();
    let running = w.start().await;
    w.beats(1).await;
    assert_eq!(requested(&w), 1);
    // A turn whose build is accepted waits for it.
    w.assign("again").await;
    let asked = service.1.next().await.unwrap().unwrap();
    let m = asked.message.clone().unwrap();
    let reply = json!({"id":m.env.id,"state":"accepted","value":{"id":m.body["id"]}});
    service.0.answer(&m, reply).await.unwrap();
    asked.ack().await.unwrap();
    assert!(ends(&w, DOC, 2).await[1].get("idle").is_none());
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_open_ask_or_a_waiting_note_leaves_no_worker_idle() {
    for note in [false, true] {
        let mut w = W::new().await;
        let mut service = builder(&w).await;
        let running = w.start().await;
        w.bind("impl", 1).await;
        w.roles.answer(1, with_usage(H1));
        w.assign("work").await;
        let asked = service.1.next().await.unwrap().unwrap();
        // The turn still runs: it waits for the builder's reply.
        if note {
            w.assign("next").await;
            w.h.p
                .hub
                .until(|hub| {
                    messages(hub, "evt.bridge.note")
                        .iter()
                        .any(|e| e.body["note"] == "next" && e.body["state"] == "taken")
                })
                .await;
        } else {
            let row = json!({"id":"q-0123abcd","kind":"question"});
            w.amend(PLAYED_HOST, DOC, |d| {
                d["asks"].as_array_mut().unwrap().push(row)
            })
            .await;
        }
        let m = asked.message.clone().unwrap();
        let reply = json!({"id":m.env.id,"state":"refused","reason":WHY});
        service.0.answer(&m, reply).await.unwrap();
        asked.ack().await.unwrap();
        let ended = ends(&w, DOC, if note { 2 } else { 1 }).await;
        assert_eq!(ended[0]["outcome"], "clean");
        assert!(ended[0].get("idle").is_none(), "{}", ended[0]);
        if note {
            // Nothing waits behind the last one, which had nothing refused.
            assert_eq!(ended[1]["idle"], json!({}));
        }
        running.stop().await.unwrap();
        w.check();
    }
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_worker_that_handed_its_work_over_is_not_idle() {
    let text = json!({"text":"[codex] It is with you."});
    let ready = json!({"text":"[codex] Ready.","branch":"task"});
    let receipt: Value = serde_json::from_slice(
        &std::fs::read(contracts().join("roles/evt.roles.receipt.v2.examples/ok/batch.json"))
            .unwrap(),
    )
    .unwrap();
    for (role, message) in [
        ("impl", json!({"kind":"evt.roles.blocked","body":text})),
        (
            "impl",
            json!({"kind":"evt.roles.ready","body":ready,"about":{"head":H1}}),
        ),
        (
            "review",
            json!({"kind":"evt.roles.receipt","body":receipt["body"],
                "about":{"repo":"demo","pr":41,"head":H1}}),
        ),
    ] {
        let mut w = W::new().await;
        let running = w.start().await;
        w.bind(role, 1).await;
        let mut answer = if role == "impl" { wrote(H1) } else { quiet() };
        answer["messages"] = json!([message]);
        w.roles.answers(answer);
        w.note(role, "work", "note.assign", json!({"text":"work"}))
            .await;
        let doc = format!("doc.bridge.seat.worker.{role}.demo.12");
        let end = ends(&w, &doc, 1).await.remove(0);
        assert_eq!(end["outcome"], "clean", "{end}");
        assert!(end.get("idle").is_none(), "{end}");
        assert_eq!(w.h.events(message["kind"].as_str().unwrap()).len(), 1);
        running.stop().await.unwrap();
        w.check();
    }
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_failed_turn_a_round_end_alone_and_a_closing_turn_say_nothing_of_idle() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.answer(1, refused(H1));
    w.roles.answer(2, alone(H1));
    w.roles.answers(quiet());
    w.assign("work").await;
    ends(&w, DOC, 2).await;
    w.note("impl", "landed", "note.landed", json!({"text":"Landed"}))
        .await;
    let ended = ends(&w, DOC, 3).await;
    let outcomes: Vec<_> = ended.iter().map(|e| e["outcome"].clone()).collect();
    assert_eq!(outcomes, ["failed", "clean", "clean"]);
    assert!(ended.iter().all(|e| e.get("idle").is_none()), "{ended:#?}");
    running.stop().await.unwrap();
    w.check();
}

/// The bridge stops before the write that decides the end, and between that
/// write and the end's publication.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_restart_after_a_refusal_states_one_end_and_asks_for_no_build() {
    for decided in [false, true] {
        let mut w = W::new().await;
        let mut service = builder(&w).await;
        let running = w.start().await;
        w.bind("impl", 1).await;
        w.roles.answer(1, with_usage(H1));
        w.roles.answers(alone(H1));
        if decided {
            // The turn's start goes out, and its end does not.
            w.h.p.hub.cut("evt.bridge.turn", 1);
        }
        w.assign("work").await;
        let asked = service.1.next().await.unwrap().unwrap();
        let m = asked.message.clone().unwrap();
        let resolved = w.h.p.hub.gate(&format!("put:{DOC}"));
        let end = w.h.p.hub.gate(&format!("put:{DOC}"));
        let reply = json!({"id":m.env.id,"state":"refused","reason":WHY});
        service.0.answer(&m, reply).await.unwrap();
        asked.ack().await.unwrap();
        resolved.reached().await;
        resolved.open();
        end.reached().await;
        if decided {
            end.open();
            w.until(DOC, |d| d["turns"][0]["published"] == false).await;
            running.stop().await.unwrap();
        } else {
            running.stop().await.unwrap();
            end.open();
        }
        assert!(w.turns("ended").is_empty() && w.turns("failed").is_empty());
        let running = w.start().await;
        let ended = ends(&w, DOC, if decided { 1 } else { 2 }).await;
        let turn = w.turns("started")[0].body["id"].clone();
        let of_turn: Vec<_> = ended.iter().filter(|e| e["id"] == turn).collect();
        assert_eq!(of_turn.len(), 1);
        if decided {
            assert_eq!(of_turn[0]["idle"], refusal(&m.env.id));
        } else {
            // It failed, which its end says. That is no idle worker's end.
            assert_eq!(of_turn[0]["ending"]["kind"], "restart");
            assert!(ended.iter().all(|e| e.get("idle").is_none()), "{ended:#?}");
        }
        assert_eq!(w.h.doc(DOC).await["asks"], json!([]));
        w.beats(1).await;
        assert_eq!(requested(&w), 1);
        running.stop().await.unwrap();
        w.check();
    }
}
