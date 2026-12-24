//! The figures that limit a refresh, and requests whose time is over.
use super::review::asked;
use super::*;

#[tokio::test(start_paused = true)]
async fn a_refresh_answers_at_most_the_configured_number_of_requests() {
    let asks = 2;
    let rig = Rig::new().await;
    let rig = rig
        .limited(Figures {
            asks,
            ..Figures::default()
        })
        .await;
    rig.idle().await;
    let begin = rig.bus.gate(&format!("put:{DOC}"));
    for id in ["a", "b", "c"] {
        rig.ingress.docs.risk.read_asked("alpha", 40, id);
    }
    begin.reached().await;
    begin.open();
    rig.idle().await;
    let writes = rig.bus.writes().into_iter();
    let results = writes.filter(|w| w.name == DOC && w.value["state"] == "read");
    let named = results.map(|w| w.value["read"]["refresh"]["asks"].clone());
    let named = named.filter(|asks| !asks.is_null()).collect::<Vec<_>>();
    assert_eq!(named, [json!(["a", "b"]), json!(["c"])]);
}

/// The issues that a shown review cites are not the pull request's (#3767).
#[tokio::test(start_paused = true)]
async fn a_shown_review_that_cites_more_issues_than_the_limit_changes_nothing() {
    // As many as the pull request's own text names.
    let references = 2;
    let rig = Rig::new().await;
    let rig = rig
        .limited(Figures {
            references,
            ..Figures::default()
        })
        .await;
    let before = asked(&rig, "a").await["read"].clone();
    assert_eq!(before["complete"], true);
    let example = "roles/evt.roles.receipt.v2.examples/ok/findings.json";
    let example = std::fs::read(contracts().path().join(example)).unwrap();
    let mut body = serde_json::from_slice::<Value>(&example).unwrap()["body"].take();
    let cited = (100..200).map(|n| format!("see #{n}, !{n} and owner/tools#{n}\n"));
    body["evidence"] = json!(cited.collect::<String>());
    let shown = format!("{}\n\n<!-- marker -->", receipts::text(&body));
    rig.world(|w| w.comments = vec![json!({"id":1,"body":shown})]);
    let after = asked(&rig, "b").await["read"].clone();
    assert_eq!(after["complete"], true);
    assert_eq!(after["closing"], before["closing"]);
    // The same words of a person count.
    rig.world(|w| w.comments = vec![json!({"id":2,"body":body["evidence"]})]);
    assert_eq!(asked(&rig, "c").await["read"]["complete"], false);
}

#[tokio::test(start_paused = true)]
async fn a_document_over_the_configured_size_can_still_be_marked_old() {
    let rig = Rig::new().await;
    rig.idle().await;
    let whole = rig.doc().await.unwrap().value["read"].clone();
    let result_bytes = 100;
    let rig = rig
        .limited(Figures {
            result_bytes,
            ..Figures::default()
        })
        .await;
    rig.idle().await;
    let msg = rig.request("ask-1", HEAD, json!({"by":"opened"}));
    assert_eq!(rig.ask(&msg).await.state, ReplyState::Refused);
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(
        (&doc["state"], &doc["read"]),
        (&json!("refreshing"), &whole)
    );
    assert_eq!(doc["refreshing"]["asks"], json!(["ask-1"]));
}

#[tokio::test(start_paused = true)]
async fn a_removal_older_than_the_first_row_that_is_left_out_proves_nothing() {
    let rig = Rig::new().await;
    rig.world(|w| {
        let row = event(340, false, "risk-high", DATE, owner());
        w.item(41).timeline.push(row);
    });
    let doc = asked(&rig, "a").await;
    assert_eq!(doc["read"]["complete"], true);
    rig.idle().await;
    // Rows of an issue that is not in the set, more than fit below.
    let mut doc = rig.doc().await.unwrap();
    let rows = (0..400).map(|i| {
        let label = format!("{i:03}{}", "x".repeat(200));
        json!({"full_repo":"owner/tools","number":5,"label":label,"from":400})
    });
    doc.value["seen"] = json!({"whole":true,"labels":rows.collect::<Vec<_>>()});
    let hub = rig.bus.connect(ROLE);
    hub.doc_update(DOC, doc.value, doc.revision).await.unwrap();
    let result_bytes = 60_000;
    let rig = rig
        .limited(Figures {
            result_bytes,
            ..Figures::default()
        })
        .await;
    let doc = asked(&rig, "b").await;
    assert_eq!(
        (&doc["seen"]["whole"], &doc["seen"]["from"]),
        (&json!(false), &json!(400))
    );
    assert!(!seen(&doc).is_empty());
    let row = subject(&doc["read"], HERE, 41);
    assert_eq!(row["transitions"]["state"], "unknown");
    assert_eq!(doc["read"]["complete"], false);
    assert_eq!(doc["kept"]["complete"], true);
    assert!(doc.to_string().len() <= result_bytes);
}

#[tokio::test(start_paused = true)]
async fn a_request_whose_time_is_over_asks_for_nothing_more() {
    let rig = Rig::new().await;
    rig.idle().await;
    let begun = rig.bus.gate(&format!("wrote:{DOC}"));
    let mut msg = rig.request("ask-1", HEAD, json!({"by":"opened"}));
    let now = rig.ingress.hub.clock().now();
    msg.env.until = Some(now + chrono::Duration::seconds(10));
    let late = async {
        begun.reached().await;
        rig.clock.advance(chrono::Duration::seconds(10));
        std::future::pending::<()>().await;
    };
    let reply = tokio::select! {
        reply = rig.ask(&msg) => reply,
        () = late => unreachable!(),
    };
    assert_eq!(reply.state, ReplyState::Refused);
    // The pull request moves, so the attempt is made again.
    rig.world(|w| {
        w.at("issues/41/labels", 1, |w| {
            w.edit("closes #12, closes #41", "2026-12-18T17:00:01Z");
        });
    });
    begun.open();
    rig.idle().await;
    // The document does not stay `refreshing`, and nobody is named.
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(doc["state"], "read");
    let refresh = &doc["read"]["refresh"];
    assert_eq!(refresh["causes"], json!(["reconcile"]));
    assert!(refresh.get("asks").is_none());
}
