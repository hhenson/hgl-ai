use super::*;

#[tokio::test(start_paused = true)]
async fn live_evidence_must_survive_claim_and_a_known_unsent_claim_can_be_reused() {
    for change in ["label", "head", "base"] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let msg = ready_note(&ingress);
        let key = binding_key();
        let claim = bus.gate(&format!("wrote:{key}"));
        let intervene = async {
            claim.reached().await;
            let mut f = state.lock().unwrap();
            match change {
                "head" => {
                    f.head = NEXT;
                    f.path = "outside/paths";
                }
                "label" => f.issue["labels"] = json!([]),
                _ => f.main = NEXT,
            }
            claim.open();
        };
        let (result, ()) = tokio::join!(apply(&ingress, &msg), intervene);
        if change == "base" {
            assert!(matches!(result, Handled::Stuck(_)));
        } else {
            assert!(matches!(result, Handled::Refused(_)));
        }
        let saved = ingress.hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(saved.value["unsent"], true);
        assert!(bus.stored().is_empty());
        {
            let mut f = state.lock().unwrap();
            assert_eq!(f.posts, 0);
            *f = Forge::default();
        }
        let restarted = start(&bus, &state);
        assert_eq!(
            apply(&restarted, &ready_note(&restarted)).await,
            Handled::Done
        );
        assert_eq!(state.lock().unwrap().posts, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_corrupt_comparison_reply_is_deferred_and_not_refused() {
    // The tree body is a proxy's page, or the commit count has no header.
    for criss_cross in [false, true] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            corrupt: true,
            criss_cross,
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let msg = ready_note(&service);
        assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
        assert_eq!(state.lock().unwrap().posts, 0);
        {
            let mut f = state.lock().unwrap();
            f.corrupt = false;
            f.criss_cross = false;
        }
        assert_eq!(apply(&service, &msg).await, Handled::Done);
        assert_eq!(state.lock().unwrap().posts, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn fixed_commit_range_over_page_limit_is_refused_but_transport_failure_is_deferred() {
    for capped in [true, false] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            capped,
            unavailable: !capped,
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let result = ready::handle(&service, service.hub.as_ref(), &ready_note(&service)).await;
        let queue = service.hub.doc_keys("doc.forge.retry.").await.unwrap();
        if capped {
            assert!(matches!(result, Handled::Refused(why) if why.contains("page limit")));
            assert!(queue.is_empty());
        } else {
            assert_eq!(result, Handled::Done);
            assert_eq!(queue.len(), 1);
        }
        assert_eq!(state.lock().unwrap().posts, 0);
    }
}

fn binding_key() -> String {
    format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12)))
}

#[tokio::test(start_paused = true)]
async fn rejected_creation_can_be_retried_after_restart() {
    for failure in [Err(crate::Error::NotSent), Ok(Reply::new(429, ""))] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            rejected: Some(failure),
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let msg = ready_note(&service);
        assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
        let key = binding_key();
        let saved = service.hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(saved.value["unsent"], true);
        assert!(bus.stored().is_empty());
        drop(service);

        let restarted = start(&bus, &state);
        assert_eq!(apply(&restarted, &msg).await, Handled::Done);
        assert_eq!(apply(&restarted, &msg).await, Handled::Done);
        let bound = restarted.hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(bound.value["marker"], saved.value["marker"]);
        assert_eq!(bound.value["unsent"], false);
        assert_eq!(bound.value["pr"], 40);
        assert_eq!(state.lock().unwrap().posts, 2);
        assert_eq!(bus.stored().len(), 3);
    }
}

#[tokio::test(start_paused = true)]
async fn permanent_rejection_releases_the_task_for_a_corrected_ready() {
    for status in [400, 401, 403, 404, 409, 422, 501] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            rejected: Some(Ok(Reply::new(status, "private message"))),
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let hub = service.hub.as_ref();
        let result = ready::handle(&service, hub, &ready_note(&service)).await;
        assert!(matches!(result, Handled::Refused(why) if !why.contains("private")));
        assert!(hub.doc_keys("doc.forge.retry.").await.unwrap().is_empty());
        assert_eq!(bus.stored().len(), 1);
        let refusal = &super::refused::events(&bus)[0].body;
        assert_eq!(
            (&refusal["cause"], &refusal["to"]),
            (&json!("forge"), &json!("operator"))
        );
        drop(service);

        let restarted = start(&bus, &state);
        assert_eq!(
            apply(&restarted, &ready_note(&restarted)).await,
            Handled::Done
        );
        assert_eq!(state.lock().unwrap().posts, 2);
    }
}

#[tokio::test(start_paused = true)]
async fn a_rejection_keeps_its_reason_if_the_refusal_is_not_saved_at_first() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        rejected: Some(Ok(Reply::new(422, ""))),
        ..Default::default()
    }));
    let service = start(&bus, &state);
    let msg = ready_note(&service);
    bus.cut(&format!("doc.forge.refused.{}", msg.env.id), 0);
    let first = ready::handle(&service, service.hub.as_ref(), &msg).await;
    assert!(matches!(first, Handled::Stuck(_)), "{first:?}");
    let restarted = start(&bus, &state);
    let again = ready::handle(&restarted, restarted.hub.as_ref(), &msg).await;
    assert!(matches!(&again, Handled::Refused(why) if why.contains("HTTP 422")));
    let events = super::refused::events(&bus);
    assert!(
        events[0].body["line"]
            .as_str()
            .unwrap()
            .contains("HTTP 422")
    );
    assert_eq!((events.len(), state.lock().unwrap().posts), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn uncertain_reply_after_creation_never_reposts_despite_a_stale_list() {
    for status in [201, 202, 408, 499, 500, 502, 503, 504] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            after_create: Some(Reply::new(status, "{")),
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let msg = ready_note(&service);
        assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
        drop(service);

        let created = state.lock().unwrap().pulls.pop().unwrap();
        let restarted = start(&bus, &state);
        assert!(matches!(apply(&restarted, &msg).await, Handled::Stuck(_)));
        assert!(bus.stored().is_empty());
        state.lock().unwrap().pulls.push(created);
        assert_eq!(apply(&restarted, &msg).await, Handled::Done);
        assert_eq!(state.lock().unwrap().posts, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn interrupted_reset_preserves_refusal_before_and_after_commit() {
    for committed in [false, true] {
        let (bus, clock) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            rejected: Some(Ok(Reply::new(422, ""))),
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let hub = service.hub.as_ref();
        let msg = ready_note(&service);
        let key = binding_key();
        bus.cut(&key, 2); // create and claim succeed, reset gets no acknowledgement
        let attempt = ready::handle(&service, hub, &msg);
        tokio::pin!(attempt);
        assert!(futures::poll!(&mut attempt).is_pending());
        let mut claim = hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(claim.value["unsent"], false);
        // The reset takes the time of the create with it; dispatch time is not stamped yet.
        let sent = claim.value.as_object_mut().unwrap().remove("sent");
        assert!(sent.is_some());
        assert!(claim.value.get("dispatched_at").is_none());
        claim.value["unsent"] = json!(true);
        claim.value["refused"] = json!([msg.env.id]);
        claim.value["reasons"] = json!({(msg.env.id.as_str()): {"cause":"forge","to":"operator",
            "line":"forge rejected PR creation (HTTP 422)"}});
        // Model the server committing the interrupted write before the retry.
        let written = if committed {
            Some(
                hub.doc_update(&key, claim.value.clone(), claim.revision)
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        clock.advance(chrono::Duration::seconds(1));
        assert!(matches!(attempt.await, Handled::Refused(_)));
        let saved = hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(saved.value, claim.value);
        if let Some(revision) = written {
            assert_eq!(saved.revision, revision);
        }
        assert!(hub.doc_keys("doc.forge.retry.").await.unwrap().is_empty());
        assert_eq!(state.lock().unwrap().posts, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn rejected_creation_cannot_reset_a_newer_claim() {
    for other_assignment in [false, true] {
        concurrent_claim(other_assignment).await;
    }
}

async fn concurrent_claim(other_assignment: bool) {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        rejected: Some(Ok(Reply::new(422, ""))),
        ..Default::default()
    }));
    let service = start(&bus, &state);
    let msg = ready_note(&service);
    let key = binding_key();
    let claimed = bus.gate(&format!("wrote:{key}"));
    let intervene = async {
        claimed.reached().await;
        let mut newer = service.hub.doc_get(&key).await.unwrap().unwrap();
        if other_assignment {
            // An unsent binding for a different writer is not our reset.
            newer.value["unsent"] = json!(true);
            newer.value["writer_id"] = json!(8);
        } else {
            newer.value["tips"] = json!([HEAD]);
        }
        service
            .hub
            .doc_update(&key, newer.value.clone(), newer.revision)
            .await
            .unwrap();
        claimed.open();
        newer.value
    };
    let (result, newer) = tokio::join!(apply(&service, &msg), intervene);
    assert!(matches!(result, Handled::Stuck(_)));
    assert_eq!(
        service.hub.doc_get(&key).await.unwrap().unwrap().value,
        newer
    );
    let replay = apply(&start(&bus, &state), &msg).await;
    if other_assignment {
        assert!(matches!(replay, Handled::Refused(_)));
    } else {
        assert!(matches!(replay, Handled::Stuck(_)));
    }
    assert_eq!(state.lock().unwrap().posts, 1);
}

pub(super) fn settle() -> chrono::Duration {
    chrono::Duration::seconds(WriteFigures::default().settle_s.into())
}

/// The create never arrived and its answer was lost. After `settle_s` it is sent again.
#[tokio::test(start_paused = true)]
async fn a_create_that_never_arrived_is_sent_again_once_it_can_arrive_no_more() {
    let (bus, clock) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        delay_commit: true,
        ..Default::default()
    }));
    let service = start(&bus, &state);
    let msg = ready_note(&service);
    assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
    {
        let mut f = state.lock().unwrap();
        f.in_flight = None;
        f.delay_commit = false;
    }
    // Also after a stop.
    let service = start(&bus, &state);
    clock.advance(settle() - chrono::Duration::seconds(1));
    let Handled::Stuck(why) = apply(&service, &msg).await else {
        panic!("not stuck")
    };
    assert!(why.contains("is sent again 120 seconds after"), "{why}");
    assert_eq!(state.lock().unwrap().posts, 1);
    clock.advance(chrono::Duration::seconds(1));
    assert_eq!(apply(&service, &msg).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 2);
    assert_eq!(state.lock().unwrap().pulls.len(), 2);
    let bound = bus.stored().iter().map(|m| m.decode().unwrap()).any(|m| {
        m.body["whole"] == true && m.env.about.as_ref().is_some_and(|a| a.issue == Some(12))
    });
    assert!(bound);
}

/// The first create arrives between the look and the second one, which the forge refuses.
#[tokio::test(start_paused = true)]
async fn a_second_create_that_is_refused_leaves_the_claim_to_the_first() {
    let (bus, clock) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        delay_commit: true,
        ..Default::default()
    }));
    let service = start(&bus, &state);
    let msg = ready_note(&service);
    assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
    let first = {
        let mut f = state.lock().unwrap();
        f.delay_commit = false;
        f.rejected = Some(Ok(Reply::new(409, "")));
        f.in_flight.take().unwrap()
    };
    clock.advance(settle());
    let Handled::Stuck(why) = apply(&service, &msg).await else {
        panic!("not stuck")
    };
    assert!(why.contains("HTTP 409"), "{why}");
    // The first one can have been open at this tip.
    let saved = service.hub.doc_get(&binding_key()).await.unwrap().unwrap();
    assert_eq!(saved.value["tips"], json!([HEAD]));
    state.lock().unwrap().pulls.push(first);
    assert_eq!(apply(&service, &msg).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 2);
    assert_eq!(state.lock().unwrap().pulls.len(), 2);
}

/// The task's queue goes on after it, and a new Ready does not wait to send another.
#[tokio::test(start_paused = true)]
async fn a_second_create_that_is_rejected_for_good_refuses_the_ready_once() {
    for status in [400, 403, 404, 422, 501] {
        let (bus, clock) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            delay_commit: true,
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let hub = service.hub.as_ref();
        let msg = ready_note(&service);
        assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
        {
            let mut f = state.lock().unwrap();
            f.delay_commit = false;
            f.in_flight = None;
            f.rejected = Some(Ok(Reply::new(status, "")));
        }
        clock.advance(settle());
        for _ in 0..2 {
            let outcome = ready::handle(&service, hub, &msg).await;
            let reason = format!("HTTP {status}");
            assert!(
                matches!(&outcome, Handled::Refused(why) if why.contains(&reason)),
                "{outcome:?}"
            );
        }
        assert!(hub.doc_keys("doc.forge.retry.").await.unwrap().is_empty());
        assert_eq!(super::refused::events(&bus).len(), 1);
        assert_eq!(state.lock().unwrap().posts, 2);
        assert_eq!(apply(&service, &ready_note(&service)).await, Handled::Done);
        assert_eq!(state.lock().unwrap().posts, 3);
    }
}

/// The forge took nothing, so the next try does not wait for `settle_s` again.
#[tokio::test(start_paused = true)]
async fn a_second_create_that_made_nothing_is_sent_again_at_once() {
    for failure in [Ok(Reply::new(429, "")), Err(crate::Error::NotSent)] {
        let (bus, clock) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            delay_commit: true,
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let msg = ready_note(&service);
        assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
        {
            let mut f = state.lock().unwrap();
            f.delay_commit = false;
            f.in_flight = None;
            f.rejected = Some(failure);
        }
        clock.advance(settle());
        assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
        assert_eq!(state.lock().unwrap().posts, 2);
        assert_eq!(apply(&service, &msg).await, Handled::Done);
        assert_eq!(state.lock().unwrap().posts, 3);
    }
}

/// The first create arrives with the second one's rejection: the Ready waits for it.
#[tokio::test(start_paused = true)]
async fn a_rejected_second_create_refuses_nothing_if_the_first_has_arrived() {
    let (bus, clock) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        delay_commit: true,
        ..Default::default()
    }));
    let service = start(&bus, &state);
    let msg = ready_note(&service);
    assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
    {
        let mut f = state.lock().unwrap();
        f.delay_commit = false;
        f.rejected = Some(Ok(Reply::new(422, "")));
        // The look before the claim, the one before the create, and the one after it.
        f.change = Some(("pulls/main/", 3, |f| {
            let first = f.in_flight.take().unwrap();
            f.pulls.push(first);
        }));
    }
    clock.advance(settle());
    assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
    assert!(state.lock().unwrap().change.is_none());
    assert_eq!(apply(&service, &msg).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 2);
}

/// The look for the first create fails after the second one's rejection.
#[tokio::test(start_paused = true)]
async fn a_rejection_is_kept_until_the_forge_shows_whether_the_first_create_arrived() {
    for arrived in [false, true] {
        let (bus, clock) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            delay_commit: true,
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let msg = ready_note(&service);
        assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
        {
            let mut f = state.lock().unwrap();
            f.delay_commit = false;
            f.rejected = Some(Ok(Reply::new(422, "")));
            // The look before the claim, the one before the create, and the one after it.
            f.change = Some(("pulls/main/", 3, |f| f.fail_after_post = true));
        }
        // Also after a stop, and however long it lasts.
        for _ in 0..3 {
            clock.advance(settle());
            let service = start(&bus, &state);
            assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
            assert_eq!(state.lock().unwrap().posts, 2);
        }
        clock.advance(settle());
        {
            let mut f = state.lock().unwrap();
            assert!(f.change.is_none());
            f.fail_after_post = false;
            let first = f.in_flight.take().unwrap();
            if arrived {
                f.pulls.push(first);
            }
        }
        let outcome = apply(&service, &msg).await;
        if arrived {
            assert_eq!(outcome, Handled::Done);
        } else {
            assert!(
                matches!(&outcome, Handled::Refused(why) if why.contains("HTTP 422")),
                "{outcome:?}"
            );
        }
        assert_eq!(state.lock().unwrap().posts, 2);
    }
}

/// The branch was at the tips before it when it had no pull request.
#[tokio::test(start_paused = true)]
async fn a_pull_request_of_the_second_create_has_no_move_from_before_it() {
    let (bus, clock) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        delay_commit: true,
        ..Default::default()
    }));
    let service = start(&bus, &state);
    let msg = ready_note(&service);
    // The second attempt saves the tip.
    for _ in 0..2 {
        assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
    }
    {
        let mut f = state.lock().unwrap();
        f.in_flight = None;
        f.delay_commit = false;
        f.lose_reply = true;
        f.head = NEXT;
        f.opening = NEXT;
        f.timeline = json!([push(81, NEXT)]);
    }
    clock.advance(settle());
    let mut next = ready_note(&service);
    next.env.about.as_mut().unwrap().head = Some(NEXT.into());
    assert!(matches!(apply(&service, &next).await, Handled::Stuck(_)));
    let saved = service.hub.doc_get(&binding_key()).await.unwrap().unwrap();
    assert_eq!(saved.value["tips"], json!([HEAD, NEXT]));
    assert_eq!(apply(&service, &next).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 2);
}

/// The first create arrives between the two looks for it that come before the second one.
#[tokio::test(start_paused = true)]
async fn a_create_that_arrives_before_it_is_sent_again_is_read_into_the_copy() {
    let (bus, clock) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        delay_commit: true,
        ..Default::default()
    }));
    let service = start(&bus, &state);
    let msg = ready_note(&service);
    assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
    assert!(service.find.take_heard().is_empty());
    state.lock().unwrap().change = Some(("pulls/main/", 2, |f| {
        let first = f.in_flight.take().unwrap();
        f.pulls.push(first);
    }));
    clock.advance(settle());
    let Handled::Stuck(why) = apply(&service, &msg).await else {
        panic!("not stuck")
    };
    assert!(why.contains("appeared on the forge just now"), "{why}");
    assert_eq!(state.lock().unwrap().posts, 1);
    assert_eq!(service.find.take_heard(), [("demo".to_owned(), 40)]);
}

/// A claim from before dispatch time (or any time) was saved waits from the first look at it.
#[tokio::test(start_paused = true)]
async fn a_lost_create_of_an_older_version_is_sent_again_too() {
    for remove_sent in [true, false] {
        let (bus, clock) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            delay_commit: true,
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let msg = ready_note(&service);
        assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
        let key = format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12)));
        let hub = service.hub.clone();
        let mut doc = hub.doc_get(&key).await.unwrap().unwrap();
        let obj = doc.value.as_object_mut().unwrap();
        assert!(obj.remove("dispatched_at").is_some());
        if remove_sent {
            assert!(obj.remove("sent").is_some());
        } else {
            assert!(obj.contains_key("sent"));
        }
        hub.doc_update(&key, doc.value, doc.revision).await.unwrap();
        state.lock().unwrap().delay_commit = false;
        clock.advance(settle());
        assert!(
            matches!(apply(&service, &msg).await, Handled::Stuck(_)),
            "{remove_sent}"
        );
        assert_eq!(state.lock().unwrap().posts, 1, "{remove_sent}");
        clock.advance(settle());
        assert_eq!(apply(&service, &msg).await, Handled::Done, "{remove_sent}");
        assert_eq!(state.lock().unwrap().posts, 2, "{remove_sent}");
    }
}

#[tokio::test(start_paused = true)]
async fn failed_first_doc_create_does_not_leak_branch_claim() {
    for doc_get_ok in [true, false] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let mut service = start(&bus, &state);
        bind(&bus, "demo", 13, "host-a").await;
        let key12 = binding_key();
        let first = super::taken::ready(&service, "first", 12, BRANCH, "host-a");
        if doc_get_ok {
            bus.cut(&key12, 0);
            let outcome = apply(&service, &first).await;
            assert!(matches!(outcome, Handled::Stuck(_)), "{doc_get_ok}");
        } else {
            let away = Arc::new(skip::fault::FailReads::new(service.hub.clone()));
            Arc::get_mut(&mut service).unwrap().hub = away.clone();
            let creating = bus.gate(&format!("create:{key12}"));
            let fail = async {
                creating.reached().await;
                away.reads.lock().unwrap().push_back(key12.clone());
                bus.cut(&key12, 0);
                creating.open();
            };
            let (outcome, ()) = tokio::join!(apply(&service, &first), fail);
            assert!(
                matches!(outcome, Handled::Stuck(_)),
                "{doc_get_ok}: {outcome:?}"
            );
        }
        assert!(service.hub.doc_get(&key12).await.unwrap().is_none());
        assert_eq!(state.lock().unwrap().posts, 0);

        // Without restarting the adaptor, another task can now claim the branch.
        {
            let mut f = state.lock().unwrap();
            f.task = Task {
                issue: 13,
                branch: BRANCH,
                pr: 41,
            };
            f.issue = json!({"number":13,"state":"open","labels":[{"name":"unit:demo"}]});
        }
        let second = super::taken::ready(&service, "second", 13, BRANCH, "host-a");
        let outcome = apply(&service, &second).await;
        assert_eq!(outcome, Handled::Done, "doc_get_ok={doc_get_ok}");
        assert_eq!(state.lock().unwrap().posts, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn rejected_first_open_allows_a_later_ready_on_a_corrected_branch() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        rejected: Some(Ok(Reply::new(422, ""))),
        ..Default::default()
    }));
    let service = start(&bus, &state);
    let hub = service.hub.as_ref();
    let first = super::taken::ready(&service, "first", 12, BRANCH, "host-a");
    let outcome = ready::handle(&service, hub, &first).await;
    assert!(matches!(&outcome, Handled::Refused(why) if why.contains("HTTP 422")));

    // Replaying the refused Ready stays refused without posting again.
    let replay = ready::handle(&service, hub, &first).await;
    assert!(matches!(&replay, Handled::Refused(why) if why.contains("HTTP 422")));
    assert_eq!(state.lock().unwrap().posts, 1);

    // A later Ready from the worker on a corrected branch succeeds.
    const FIXED: &str = "tasks/demo-12-fixed";
    state.lock().unwrap().task.branch = FIXED;
    let second = super::taken::ready(&service, "second", 12, FIXED, "host-a");
    assert_eq!(ready::handle(&service, hub, &second).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 2);
    let saved = hub.doc_get(&binding_key()).await.unwrap().unwrap().value;
    assert_eq!(saved["branch"], FIXED);
    assert_eq!(saved["unsent"], false);
    assert_eq!(saved["pr"], 40);

    // Once a PR exists on FIXED, switching to another branch is refused.
    let third = super::taken::ready(&service, "third", 12, "tasks/demo-12-other", "host-a");
    let Handled::Refused(why) = ready::handle(&service, hub, &third).await else {
        panic!("expected branch refusal");
    };
    let expected = "the task's branch is tasks/demo-12-fixed, not tasks/demo-12-other";
    assert!(why.contains(expected), "{why}");
}

#[tokio::test(start_paused = true)]
async fn an_older_ready_without_branch_reuses_an_unsent_saved_branch() {
    for failure in [Ok(Reply::new(422, "")), Err(crate::Error::NotSent)] {
        let (bus, _) = MemoryHub::scripted();
        let rejected = failure.is_ok();
        let state = Arc::new(StdMutex::new(Forge {
            rejected: Some(failure),
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let hub = service.hub.as_ref();
        let first = super::taken::ready(&service, "first", 12, BRANCH, "host-a");
        let outcome = apply(&service, &first).await;
        if rejected {
            let ok = matches!(outcome, Handled::Refused(_));
            assert!(ok, "{outcome:?}");
        } else {
            let ok = matches!(outcome, Handled::Stuck(_));
            assert!(ok, "{outcome:?}");
        }
        let saved = hub.doc_get(&binding_key()).await.unwrap().unwrap().value;
        assert_eq!(saved["unsent"], true);

        let mut second = super::taken::ready(&service, "second", 12, BRANCH, "host-a");
        second.body = json!({"text": "Ready"});
        assert_eq!(ready::handle(&service, hub, &second).await, Handled::Done);
        assert_eq!(state.lock().unwrap().posts, 2);
    }
}

#[tokio::test(start_paused = true)]
async fn ready_settlement_is_measured_at_absence_read_start() {
    let (bus, clock) = MemoryHub::scripted();
    let figures = WriteFigures {
        settle_s: 31,
        ..Default::default()
    };
    let state = Arc::new(StdMutex::new(Forge {
        delay_commit: true,
        ..Default::default()
    }));
    let mut service = start(&bus, &state);
    Arc::get_mut(&mut service).unwrap().writes =
        write::Writes::new(figures, crate::http::TIMEOUT_S, None);
    let stall = super::skip::stall::Stall::over(&mut service, "/pulls/main/", false);
    let msg = ready_note(&service);
    assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
    {
        let mut f = state.lock().unwrap();
        f.in_flight = None;
        f.delay_commit = false;
    }
    assert_eq!(state.lock().unwrap().posts, 1);

    // Start the absence read 1 s before the 31 s deadline, finishing 1 s after.
    clock.advance(chrono::Duration::seconds(30));
    stall.on.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut second = Box::pin(apply(&service, &msg));
    tokio::select! {
        biased;
        outcome = &mut second => panic!("{outcome:?} before the forge answered"),
        () = stall.reached.notified() => (),
    }
    clock.advance(chrono::Duration::seconds(2));
    stall.on.store(false, std::sync::atomic::Ordering::SeqCst);
    stall.release.notify_waiters();
    assert!(matches!(second.await, Handled::Stuck(_)));
    assert_eq!(state.lock().unwrap().posts, 1);

    // A fresh absence read started after the deadline permits the retry.
    assert_eq!(apply(&service, &msg).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 2);
}

#[tokio::test(start_paused = true)]
async fn ready_settle_clock_starts_at_http_dispatch() {
    let figures = WriteFigures {
        settle_s: 31,
        ..Default::default()
    };
    let key = binding_key();
    for point in ["put", "wrote"] {
        let (bus, clock) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            delay_commit: true,
            ..Default::default()
        }));
        let mut service = start(&bus, &state);
        Arc::get_mut(&mut service).unwrap().writes =
            write::Writes::new(figures, crate::http::TIMEOUT_S, None);
        let msg = ready_note(&service);
        let saving = bus.gate(&format!("{point}:{key}"));
        let delay = async {
            saving.reached().await;
            // Pre-dispatch hub save takes 5 s before HTTP dispatch.
            clock.advance(chrono::Duration::seconds(5));
            saving.open();
        };
        let (outcome, ()) = tokio::join!(apply(&service, &msg), delay);
        assert!(matches!(outcome, Handled::Stuck(_)), "{point}: {outcome:?}");
        assert_eq!(state.lock().unwrap().posts, 1, "{point}");
        {
            let mut f = state.lock().unwrap();
            f.in_flight = None;
            f.delay_commit = false;
        }
        // At t0 + 31 s and t0 + 35 s (30 s after dispatch), must not resend.
        for step in [26, 4] {
            clock.advance(chrono::Duration::seconds(step));
            assert!(
                matches!(apply(&service, &msg).await, Handled::Stuck(_)),
                "{point}"
            );
            assert_eq!(state.lock().unwrap().posts, 1, "{point}");
        }
        // At t0 + 36 s (31 s after dispatch), settlement elapses and retry succeeds.
        clock.advance(chrono::Duration::seconds(1));
        assert_eq!(apply(&service, &msg).await, Handled::Done, "{point}");
        assert_eq!(state.lock().unwrap().posts, 2, "{point}");
    }

    // Restart after a delayed pre-dispatch save before `dispatched_at` is persisted
    // (same stored shape as an unresolved legacy claim with `sent` but no `dispatched_at`):
    // recovery anchors settlement rather than resending inside the HTTP window.
    let (bus, clock) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        delay_commit: true,
        ..Default::default()
    }));
    let mut service = start(&bus, &state);
    Arc::get_mut(&mut service).unwrap().writes =
        write::Writes::new(figures, crate::http::TIMEOUT_S, None);
    let msg = ready_note(&service);
    let saving = bus.gate(&format!("wrote:{key}"));
    let mut first = Box::pin(apply(&service, &msg));
    tokio::select! {
        biased;
        outcome = &mut first => panic!("{outcome:?} before save gate"),
        () = saving.reached() => (),
    }
    clock.advance(chrono::Duration::seconds(5));
    let persist = bus.gate(&format!("put:{key}"));
    saving.open();
    tokio::select! {
        biased;
        outcome = &mut first => panic!("{outcome:?} before persist gate"),
        () = persist.reached() => (),
    }
    assert_eq!(state.lock().unwrap().posts, 1);
    drop(first);
    let stored = service.hub.doc_get(&key).await.unwrap().unwrap();
    assert!(stored.value.get("sent").is_some());
    assert!(stored.value.get("dispatched_at").is_none());

    {
        let mut f = state.lock().unwrap();
        f.in_flight = None;
        f.delay_commit = false;
    }
    let mut restarted = start(&bus, &state);
    Arc::get_mut(&mut restarted).unwrap().writes =
        write::Writes::new(figures, crate::http::TIMEOUT_S, None);
    // Recover at t0 + 31 s (only 26 s after dispatch): must anchor and wait 31 s.
    clock.advance(chrono::Duration::seconds(26));
    assert!(matches!(apply(&restarted, &msg).await, Handled::Stuck(_)));
    assert_eq!(state.lock().unwrap().posts, 1);
    for step in [4, 26] {
        clock.advance(chrono::Duration::seconds(step));
        assert!(matches!(apply(&restarted, &msg).await, Handled::Stuck(_)));
        assert_eq!(state.lock().unwrap().posts, 1);
    }
    clock.advance(chrono::Duration::seconds(1));
    assert_eq!(apply(&restarted, &msg).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 2);
}

#[tokio::test(start_paused = true)]
async fn comparison_limits_reload_from_host_file_and_refusal_names_count_and_limit() {
    use hgl_ai_kit::Level;

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("host.toml");
    let write = |section: &str| {
        let text = format!(
            "[forge]\nurl='http://127.0.0.1:1/x'\nevents=[]\nsecret_file='s'\ntoken_file='t'\n\
             api_base='https://forge.example'\nowner='o'\nrepositories=[]\nmain_branch='main'\n\
             review_bot=''\n[forge.hub]\nurl='nats://h'\ncredential='c'\n{section}"
        );
        std::fs::write(&file, text).unwrap();
    };
    write("[forge.comparison]\nmax_boundary = 2\n");

    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        merges: 2,
        ..Default::default()
    }));
    let mut service = start(&bus, &state);
    let limits = ComparisonFigures {
        max_boundary: 2,
        ..Default::default()
    };
    Arc::get_mut(&mut service).unwrap().comparison = Comparison::new(limits, Some(file.clone()));
    let hub = service.hub.as_ref();

    let first = super::taken::ready(&service, "first", 12, BRANCH, "host-a");
    let outcome = ready::handle(&service, hub, &first).await;
    let Handled::Refused(why) = outcome else {
        panic!("expected refusal, got {outcome:?}");
    };
    assert!(why.contains("3 merge base candidates"), "{why}");
    assert!(why.contains("max_boundary (2)"), "{why}");
    assert!(!why.contains("without merges"), "{why}");
    assert_eq!(state.lock().unwrap().posts, 0);

    let check = service.comparison.check();
    assert_eq!(check.level, Level::Ok);
    assert_eq!(
        check.detail,
        "max_boundary 2, max_pages 1000, max_page_bytes 8388608, max_bytes 67108864"
    );

    // Invalid values keep the last good limits in force and warn in health.
    let expected =
        "max_boundary 2, max_pages 1000, max_page_bytes 8388608, max_bytes 67108864, as last read: ";
    for bad in [
        "max_boundary = 0",
        "max_pages = 0",
        "max_page_bytes = 0",
        "max_bytes = 0",
        "max_boundary = 'x'",
        "unknown = 1",
    ] {
        write(&format!("[forge.comparison]\n{bad}\n"));
        let check = service.comparison.check();
        assert_eq!(check.level, Level::Warn, "{bad}");
        assert!(check.detail.starts_with(expected), "{}", check.detail);
    }

    // Raising the limit in the host file lets the next Ready succeed without a restart.
    write("[forge.comparison]\nmax_boundary = 3\n");
    let check = service.comparison.check();
    assert_eq!(check.level, Level::Ok);
    assert!(
        check.detail.starts_with("max_boundary 3,"),
        "{}",
        check.detail
    );

    let second = super::taken::ready(&service, "second", 12, BRANCH, "host-a");
    assert_eq!(ready::handle(&service, hub, &second).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 1);
}
