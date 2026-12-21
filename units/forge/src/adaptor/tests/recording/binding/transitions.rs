use super::*;

async fn opened() -> (MemoryHub, Arc<StdMutex<Forge>>, Arc<Ingress>) {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    assert_eq!(apply(&ingress, &ready_note(&ingress)).await, Handled::Done);
    (bus, state, ingress)
}

fn at(ingress: &Ingress, state: &StdMutex<Forge>, head: &'static str) -> Message {
    let mut f = state.lock().unwrap();
    f.head = head;
    f.pulls[1]["head"]["sha"] = json!(head);
    let mut msg = ready_note(ingress);
    msg.env.about.as_mut().unwrap().head = Some(head.into());
    msg
}

fn sync_hook(state: &StdMutex<Forge>) -> Request {
    signed(
        "pull_request",
        json!({"repository":{"full_name":REPO}, "action":"synchronized",
            "sender":{"id":8}, "pull_request":state.lock().unwrap().pulls[1]}),
    )
}

fn snapshots(bus: &MemoryHub) -> Vec<Message> {
    bus.stored()
        .into_iter()
        .filter(|m| m.subject == "evt.forge.pr")
        .map(|m| m.decode().unwrap())
        .filter(|m| m.body["kind"] != "pull-request-labelled")
        .collect()
}

#[tokio::test(start_paused = true)]
async fn delayed_webhook_cannot_replay_a_ready_push_after_another_move() {
    let (bus, state, ingress) = opened().await;
    let next = at(&ingress, &state, NEXT);
    let delayed = sync_hook(&state);
    assert_eq!(apply(&ingress, &next).await, Handled::Done);
    let mut back = push(83, HEAD);
    back["user"]["id"] = json!(9);
    state.lock().unwrap().timeline = json!([push(81, HEAD), push(82, NEXT), back]);
    assert_eq!(
        apply(&ingress, &at(&ingress, &state, HEAD)).await,
        Handled::Done
    );
    let events = snapshots(&bus);
    assert_eq!(events.len(), 3);
    assert_eq!(events[1].body["push"], 82);
    assert_eq!(events[2].body["push"], 83);
    let before = bus.stored().len();
    delivery(&start(&bus, &state), delayed).await.unwrap();
    assert_eq!(bus.stored().len(), before);
}

#[tokio::test(start_paused = true)]
async fn webhook_first_still_allows_ready_to_supply_the_comparison() {
    let (bus, state, ingress) = opened().await;
    let next = at(&ingress, &state, NEXT);
    delivery(&ingress, sync_hook(&state)).await.unwrap();
    assert_eq!(apply(&ingress, &next).await, Handled::Done);
    delivery(&ingress, sync_hook(&state)).await.unwrap();
    let events = snapshots(&bus);
    assert_eq!(events.len(), 3);
    assert_eq!(events[1].body["push"], 82);
    let supplement = &events[2];
    assert_eq!(supplement.body["kind"], "pull-request-opened");
    assert_eq!(supplement.env.about.as_ref().unwrap().issue, Some(12));
    assert_eq!(supplement.body["files"], json!(["units/demo/src/lib.rs"]));
    assert_eq!(supplement.body["whole"], true);
}

#[tokio::test(start_paused = true)]
async fn returning_head_waits_for_a_new_push_after_a_live_read() {
    for webhook in [false, true] {
        let (bus, state, ingress) = opened().await;
        let next = at(&ingress, &state, NEXT);
        if webhook {
            delivery(&ingress, sync_hook(&state)).await.unwrap();
        } else {
            assert_eq!(apply(&ingress, &next).await, Handled::Done);
        }
        at(&ingress, &state, HEAD);
        ingress.reconcile().await.unwrap();
        let before = bus.stored().len();
        let again = at(&ingress, &state, NEXT);
        assert!(matches!(apply(&ingress, &again).await, Handled::Stuck(_)));
        assert_eq!(bus.stored().len(), before);
        state.lock().unwrap().timeline = json!([
            push(81, HEAD),
            push(82, NEXT),
            push(83, HEAD),
            push(84, NEXT)
        ]);
        assert_eq!(apply(&ingress, &again).await, Handled::Done);
        let events = snapshots(&bus);
        assert_eq!(events.len(), 4);
        assert_eq!(events[3].body["push"], 84);
        assert_eq!(events[3].body["whole"], true);
    }
}

#[tokio::test(start_paused = true)]
async fn ordered_ready_can_pass_an_earlier_empty_range_in_the_same_second() {
    let (bus, state, ingress) = opened().await;
    let next = at(&ingress, &state, NEXT);
    let mut empty = push(82, HEAD);
    empty["body"] = json!(json!({"is_force_push":false,"commit_ids":[]}).to_string());
    state.lock().unwrap().timeline = json!([empty, push(83, NEXT)]);
    // A signed webhook from this author could be for either push.
    assert_eq!(
        delivery(&ingress, sync_hook(&state)).await,
        Err(StatusCode::BAD_GATEWAY)
    );
    empty["user"]["id"] = json!(9);
    state.lock().unwrap().timeline = json!([empty, push(83, NEXT)]);
    assert_eq!(apply(&ingress, &next).await, Handled::Done);
    assert_eq!(snapshots(&bus)[1].body["push"], 83);
}

#[tokio::test(start_paused = true)]
async fn expired_legacy_opening_distinguishes_a_supplement_from_a_move() {
    for (scan, head) in [(false, HEAD), (false, NEXT), (true, HEAD), (true, NEXT)] {
        let (bus, state, ingress) = opened().await;
        let key = format!(
            "doc.forge.last.{}",
            crate::fact::digest(&("demo", None::<u64>, 40, "open"))
        );
        let saved = ingress.hub.doc_get(&key).await.unwrap().unwrap();
        let legacy = json!({"id":"forge-expired","value":saved.value["value"]});
        ingress
            .hub
            .doc_update(&key, legacy, saved.revision)
            .await
            .unwrap();
        let restarted = start(&bus, &state);
        if scan {
            restarted.reconcile().await.unwrap();
            // A later mergeability update changes the snapshot digest
            // even when the checked branch hasn't moved.
            state.lock().unwrap().pulls[1]["mergeable"] = json!(true);
        }
        let msg = at(&restarted, &state, head);
        assert_eq!(apply(&restarted, &msg).await, Handled::Done);
        let events = snapshots(&bus);
        assert_eq!(events.len(), 2);
        if head == HEAD {
            assert_eq!(events[1].body["kind"], "pull-request-opened");
        } else {
            assert_eq!(events[1].body["push"], 82);
        }
        assert_eq!(events[1].body["whole"], true);
    }
}
