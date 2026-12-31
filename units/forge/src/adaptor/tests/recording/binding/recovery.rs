use super::*;

#[tokio::test(start_paused = true)]
async fn only_matching_structured_writer_may_write() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let initial = ingress.hub.doc_keys("doc.forge.").await.unwrap();
    for (role, repo, issue) in [
        ("impl", "demo", 11),
        ("impl", "other", 12),
        ("review", "demo", 12),
        ("impl", "demo", 12),
    ] {
        let mut msg = ready_note(&ingress);
        msg.env.seat = None;
        msg.env.seat_parts = Some(
            Seat::Worker {
                role: role.into(),
                repo: repo.into(),
                issue,
            }
            .into(),
        );
        let outcome = ready::handle(&ingress, ingress.hub.as_ref(), &msg).await;
        if (role, repo, issue) == ("impl", "demo", 12) {
            assert_eq!(outcome, Handled::Done);
            assert_eq!(state.lock().unwrap().posts, 1);
        } else {
            assert!(matches!(outcome, Handled::Refused(_)));
            let saved = ingress.hub.doc_keys("doc.forge.").await.unwrap();
            assert!(
                saved
                    .iter()
                    .all(|key| initial.contains(key) || key.starts_with("doc.forge.refused."))
            );
            assert_eq!(state.lock().unwrap().posts, 0);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn invisible_in_flight_post_is_not_repeated_across_restart() {
    for closed in [false, true] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            delay_commit: true,
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let msg = ready_note(&service);
        assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
        drop(service);
        // The request is still in flight when the restarted process lists PRs.
        let restarted = start(&bus, &state);
        assert!(matches!(apply(&restarted, &msg).await, Handled::Stuck(_)));
        assert_eq!(state.lock().unwrap().posts, 1);
        let mut in_flight = state.lock().unwrap().in_flight.take().unwrap();
        if closed {
            in_flight["state"] = json!("closed");
        }
        state.lock().unwrap().pulls.push(in_flight);
        let outcome = apply(&restarted, &msg).await;
        if closed {
            assert!(matches!(outcome, Handled::Refused(_)));
        } else {
            assert_eq!(outcome, Handled::Done);
        }
        assert_eq!(state.lock().unwrap().posts, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn created_number_survives_failed_list_and_constrains_recovery() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        fail_after_post: true,
        ..Default::default()
    }));
    let service = start(&bus, &state);
    let msg = ready_note(&service);
    assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
    let keys = service.hub.doc_keys("doc.forge.binding.").await.unwrap();
    let saved = service.hub.doc_get(&keys[0]).await.unwrap().unwrap();
    assert_eq!(saved.value["created"], 40);
    assert!(saved.value["pr"].is_null());
    {
        let mut f = state.lock().unwrap();
        f.fail_after_post = false;
        f.pulls[1]["number"] = json!(41);
    }
    assert!(matches!(
        apply(&start(&bus, &state), &msg).await,
        Handled::Refused(_)
    ));
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn ready_requires_one_exact_branch_among_prefix_matches() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let service = start(&bus, &state);
    let exact = json!({"ref":"refs/heads/tasks/demo-12","object":{"type":"commit","sha":HEAD}});
    let sibling = json!({"ref":"refs/heads/tasks/demo-120","object":{"type":"commit","sha":HEAD}});
    for reply in [
        (404, json!(null)),
        (200, json!([sibling])),
        (200, json!([exact, exact])),
    ] {
        state.lock().unwrap().task_refs = Some(reply);
        assert!(matches!(
            apply(&service, &ready_note(&service)).await,
            Handled::Refused(_)
        ));
        assert_eq!(state.lock().unwrap().posts, 0);
    }
    state.lock().unwrap().task_refs = Some((503, json!(null)));
    assert!(matches!(
        apply(&service, &ready_note(&service)).await,
        Handled::Stuck(_)
    ));
    state.lock().unwrap().task_refs = Some((200, json!([sibling, exact])));
    assert_eq!(apply(&service, &ready_note(&service)).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn deleted_forks_do_not_reserve_an_owned_branch() {
    let (bus, _) = MemoryHub::scripted();
    let fork = pull(39, BRANCH);
    let state = Arc::new(StdMutex::new(Forge {
        pulls: vec![fork],
        ..Default::default()
    }));
    let service = start(&bus, &state);
    for repo in [
        json!({}),
        json!({"full_name":""}),
        json!({"full_name":"demo"}),
        json!({"full_name":"/demo"}),
        json!({"full_name":"owner/"}),
        json!({"full_name":"owner/ /demo"}),
        json!({"full_name":"owner/demo/extra"}),
    ] {
        state.lock().unwrap().pulls[0]["head"]["repo"] = repo.clone();
        assert!(
            matches!(
                apply(&service, &ready_note(&service)).await,
                Handled::Stuck(_)
            ),
            "{repo}"
        );
        assert_eq!(state.lock().unwrap().posts, 0);
    }
    {
        let mut f = state.lock().unwrap();
        f.pulls[0]["head"]["repo"] = Value::Null;
        let mut missing = pull(38, BRANCH);
        missing["head"].as_object_mut().unwrap().remove("repo");
        f.pulls.push(missing);
    }
    assert_eq!(apply(&service, &ready_note(&service)).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 1);
}

// The forge finds a pull request to main by its branch. One to another base is
// in the list only, here on its second page.
#[tokio::test(start_paused = true)]
async fn branch_lookup_needs_every_page_before_creation() {
    for fail in [false, true] {
        let (bus, _) = MemoryHub::scripted();
        let mut fork = pull(41, BRANCH);
        fork["head"]["repo"]["full_name"] = json!("fork/demo");
        let mut other = pull(40, BRANCH);
        other["base"]["ref"] = json!("other");
        let state = Arc::new(StdMutex::new(Forge {
            pulls: vec![fork, other],
            paged: true,
            fail_page: fail,
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let outcome = apply(&service, &ready_note(&service)).await;
        if fail {
            assert!(matches!(outcome, Handled::Stuck(_)));
        } else {
            assert!(matches!(outcome, Handled::Refused(_)));
        }
        assert_eq!(state.lock().unwrap().posts, 0);
        assert!(
            service
                .hub
                .doc_keys("doc.forge.binding.")
                .await
                .unwrap()
                .is_empty()
        );
    }
}

// It also reads a page for each 50 that are newer than the task or, once it has
// one, than its own pull request.
#[tokio::test(start_paused = true)]
async fn a_ready_makes_as_many_reads_with_2000_older_pull_requests() {
    const TASK: &str = "tasks/demo-5012";
    let mut counts = Vec::new();
    for (older, newer, pages) in [(0, 0, 1), (2000, 0, 1), (2000, 120, 3)] {
        let (bus, _) = MemoryHub::scripted();
        let mut forge = Forge {
            task: Task {
                issue: 5012,
                branch: TASK,
                pr: 5040,
            },
            ..Default::default()
        };
        forge.issue["number"] = json!(5012);
        let numbers = (1000..1000 + older).chain(6000..6000 + newer);
        forge.pulls.extend(numbers.map(|n| {
            let mut pull = pull(n, &format!("other/{n}"));
            pull["state"] = json!("closed");
            pull
        }));
        let state = Arc::new(StdMutex::new(forge));
        let service = start(&bus, &state);
        bind(&bus, "demo", 5012, "host-a").await;
        // The first looks before and after it opens the pull request.
        for (id, looks) in [("first", 2), ("second", 1)] {
            state.lock().unwrap().reads.clear();
            let msg = taken::ready(&service, id, 5012, TASK, "host-a");
            assert_eq!(apply(&service, &msg).await, Handled::Done);
            let f = state.lock().unwrap();
            let lists = f.reads.iter().filter(|path| path.starts_with("pulls?"));
            assert_eq!(lists.count(), looks * pages, "{:?}", f.reads);
            counts.push(f.reads.len());
        }
        assert_eq!(state.lock().unwrap().posts, 1);
    }
    assert_eq!(counts[..2], counts[2..4]);
    assert!(counts.iter().all(|&count| count < 100), "{counts:?}");
}

#[tokio::test(start_paused = true)]
async fn a_pull_request_made_during_the_lookup_does_not_end_it() {
    let (bus, _) = MemoryHub::scripted();
    let mut forge = Forge {
        change: Some(("pulls?state=all&limit=50&page=2", 1, |f| {
            f.pulls.push(pull(200, "newer"));
        })),
        ..Default::default()
    };
    let others = (100..160).map(|n| pull(n, &format!("other/{n}")));
    forge.pulls.extend(others);
    let state = Arc::new(StdMutex::new(forge));
    let service = start(&bus, &state);
    assert_eq!(apply(&service, &ready_note(&service)).await, Handled::Done);
    assert!(state.lock().unwrap().change.is_none());
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn another_pull_request_of_the_branch_is_refused_in_any_state_and_to_any_base() {
    for (base, closed) in [
        ("main", true),
        ("main", false),
        ("other", true),
        ("other", false),
    ] {
        let reason = if closed { "#41 of branch" } else { "#41" };
        let mut foreign = pull(41, BRANCH);
        foreign["base"]["ref"] = json!(base);
        if closed {
            foreign["state"] = json!("closed");
        }
        // Before the task has one, and beside its own, which the forge names first.
        for own in [false, true] {
            let (bus, _) = MemoryHub::scripted();
            let state = Arc::new(StdMutex::new(Forge::default()));
            let service = start(&bus, &state);
            if own {
                assert_eq!(apply(&service, &ready_note(&service)).await, Handled::Done);
            }
            state.lock().unwrap().pulls.push(foreign.clone());
            let outcome = apply(&service, &ready_note(&service)).await;
            assert!(
                matches!(&outcome, Handled::Refused(why) if why.contains(reason)),
                "{base} {closed} {own}: {outcome:?}"
            );
            assert_eq!(state.lock().unwrap().posts, usize::from(own));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn whole_comparison_must_fit_after_escaping_before_claim() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        oversize: true,
        ..Default::default()
    }));
    let service = start(&bus, &state);
    let initial = service.hub.doc_keys("doc.forge.").await.unwrap();
    let outcome = ready::handle(&service, service.hub.as_ref(), &ready_note(&service)).await;
    assert!(matches!(outcome,Handled::Refused(reason) if reason.contains("event limit")));
    assert_eq!(state.lock().unwrap().posts, 0);
    let saved = service.hub.doc_keys("doc.forge.").await.unwrap();
    assert!(
        saved
            .iter()
            .all(|key| initial.contains(key) || key.starts_with("doc.forge.refused."))
    );
}

#[tokio::test(start_paused = true)]
async fn lagging_bound_pr_retries_only_while_live_ref_matches() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let service = start(&bus, &state);
    assert_eq!(apply(&service, &ready_note(&service)).await, Handled::Done);
    let mut msg = ready_note(&service);
    msg.env.about.as_mut().unwrap().head = Some(NEXT.into());
    state.lock().unwrap().head = NEXT;
    assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
    assert!(matches!(
        apply(&service, &ready_note(&service)).await,
        Handled::Refused(_)
    ));
    state.lock().unwrap().pulls[1]["head"]["sha"] = json!(NEXT);
    state.lock().unwrap().first_push();
    assert_eq!(apply(&service, &msg).await, Handled::Done);
    let bound = bus.stored()[4].decode().unwrap();
    assert_eq!(bound.env.about.unwrap().head.as_deref(), Some(NEXT));
    assert_eq!(bound.body["whole"], true);
    assert_eq!(state.lock().unwrap().posts, 1);
}

pub(super) fn two_repos(
    bus: &MemoryHub,
    demo: &Arc<StdMutex<Forge>>,
    other: &Arc<StdMutex<Forge>>,
) -> Arc<Ingress> {
    let mut service = start(bus, demo);
    let second = Arc::into_inner(start_repo(bus, other, "other")).unwrap();
    let both = Arc::get_mut(&mut service).unwrap();
    both.rows = rows(&["demo", "other"]);
    both.repos.extend(second.repos);
    service
}

#[tokio::test(start_paused = true)]
async fn kit_keeps_consuming_past_permanent_and_transient_failures_and_recovers_in_order() {
    for permanent in [true, false] {
        let (bus, _) = MemoryHub::scripted();
        let demo = Arc::new(StdMutex::new(Forge {
            criss_cross: permanent,
            lose_reply: !permanent,
            ..Default::default()
        }));
        let other = Arc::new(StdMutex::new(Forge::default()));
        let ingress = two_repos(&bus, &demo, &other);
        let hub = ingress.hub.clone();
        let now = hub.clock().now();
        // Stop before the retry workers run. The kit must be able to
        // acknowledge each delivery and continue to the other repository.
        let mut running = Service::new(ROLE, "test", hub.clone())
            .boot(now, None)
            .started(now)
            .consume(&[ready::SUBJECT])
            .start(read::Reader(ingress))
            .await
            .unwrap();
        bus.rights(&json!({"unit":"bridge","identity":"bridge","per_host":true}));
        bus.grant("bridge", ready::SUBJECT);
        let bridge = bus.connect("bridge.host-a");
        for (repo, id) in [("demo", "first"), ("demo", "second"), ("other", "healthy")] {
            bridge
                .publish(
                    Draft::new(ready::SUBJECT, json!({"text":"ready","branch":BRANCH}))
                        .id(id)
                        .about(About {
                            repo: Some(repo.into()),
                            issue: Some(12),
                            head: Some(HEAD.into()),
                            ..Default::default()
                        })
                        .from_parts(
                            Seat::Worker {
                                role: "impl".into(),
                                repo: repo.into(),
                                issue: 12,
                            },
                            "implementor",
                        ),
                )
                .await
                .unwrap();
        }
        let status = running
            .wait(|s| s.handled.len() == 3 || s.stuck.is_some())
            .await;
        assert!(status.stuck.is_none(), "{status:?}");
        assert_eq!(status.handled[2].2, Handled::Done);
        assert_eq!(other.lock().unwrap().posts, 1);
        running.stop().await.unwrap();
        let queued = hub.doc_keys("doc.forge.retry.").await.unwrap();
        if permanent {
            assert!(matches!(status.handled[0].2, Handled::Refused(_)));
            assert!(queued.is_empty());
            assert_eq!(demo.lock().unwrap().posts, 0);
            continue;
        }
        assert_eq!(queued.len(), 2);
        let cursor = queued[0].rsplit_once('.').unwrap().0;
        for (i, id) in ["first", "second"].iter().enumerate() {
            let work = hub
                .doc_get(&format!("{cursor}.{i}"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(work.value["id"], *id);
            assert!(work.value.get("text").is_none());
        }
        let first = bus.gate(&format!("get:{cursor}.1"));
        let workers = ready::workers(&two_repos(&bus, &demo, &other));
        first.reached().await;
        assert_eq!(hub.doc_get(cursor).await.unwrap().unwrap().value, 1);
        let second = bus.gate(&format!("wrote:{cursor}"));
        first.open();
        second.reached().await;
        assert_eq!(hub.doc_get(cursor).await.unwrap().unwrap().value, 2);
        second.open();
        drop(workers);
        assert_eq!(demo.lock().unwrap().posts, 1);
        assert_eq!(
            bus.stored()
                .into_iter()
                .map(|s| s.decode().unwrap())
                .filter(|m| m.env.kind == "evt.forge.pr" && m.body["whole"] == true)
                .map(|m| m.env.about.unwrap().repo.unwrap())
                .collect::<Vec<_>>(),
            ["other", "demo", "demo"]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_created_pr_closed_before_its_first_publication_is_found_by_its_claim() {
    // Also if the answer to the create is lost, so that no number is saved.
    for lose_reply in [false, true] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            fail_after_post: !lose_reply,
            lose_reply,
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let mut msg = ready_note(&service);
        assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
        assert!(bus.stored().is_empty());
        let keys = service.hub.doc_keys("doc.forge.binding.").await.unwrap();
        let claim = service.hub.doc_get(&keys[0]).await.unwrap().unwrap().value;
        assert_eq!(claim["created"].is_null(), lose_reply);
        assert!(claim["pr"].is_null());
        // While it is open, a push to its branch is the way on.
        msg.body["branch"] = json!("tasks/demo-12b");
        let outcome = apply(&service, &msg).await;
        assert!(
            matches!(&outcome, Handled::Refused(why) if why.contains("push the work there")),
            "{outcome:?}"
        );
        {
            let mut f = state.lock().unwrap();
            f.open_items = json!([]);
            f.timeline = json!([{"id":82,"type":"close","created_at":DATE}]);
            f.pulls[1]["state"] = json!("closed");
            f.pulls[1]["closed_at"] = json!(DATE);
            // One of the same branch that is not the claim's.
            let mut foreign = pull(41, BRANCH);
            foreign["state"] = json!("closed");
            f.pulls.push(foreign);
        }
        for _ in 0..2 {
            let restarted = unlisted(&bus, &state);
            assert!(restarted.reconcile().await.unwrap().is_empty());
            let events = bus.stored();
            assert_eq!(events.len(), 1);
            let closed = events[0].decode().unwrap();
            assert_eq!(closed.body["kind"], "pull-request-closed");
            assert_eq!(closed.env.about.unwrap().pr, Some(40));
        }
        // Another branch would not help, so the refusal sends nobody there.
        let outcome = apply(&start(&bus, &state), &msg).await;
        assert!(
            matches!(&outcome, Handled::Refused(why)
                if why.contains("#40 of branch tasks/demo-12 is closed") && why.contains("the operator")),
            "{outcome:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_ready_behind_an_unfinished_unskip_says_so() {
    let (_bus, _state, ingress) = super::transitions::opened().await;
    let hub = ingress.hub.as_ref();
    let pending = record::key("demo", 40);
    let doc = hub.doc_get(&pending).await.unwrap().unwrap();
    let held = json!({"request":"unskip:other"});
    hub.doc_update(&pending, held, doc.revision).await.unwrap();
    let ready = ready_note(&ingress);
    let outcome = apply(&ingress, &ready).await;
    assert!(
        matches!(&outcome, Handled::Stuck(why)
            if why.contains("an unskip of the pull request has yet to finish")),
        "{outcome:?}"
    );
    // The unskip's receipt is of another item: the hub's record is not usable.
    let receipt = format!("doc.forge.read.{}", crate::fact::digest("unskip:other"));
    hub.doc_create(&receipt, json!("another")).await.unwrap();
    let outcome = apply(&ingress, &ready).await;
    assert!(
        matches!(&outcome, Handled::Stuck(why) if why.contains("a record on the hub")),
        "{outcome:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_read_of_a_reopened_pull_request_is_the_forges() {
    let (_bus, state, ingress) = super::transitions::opened().await;
    let hub = ingress.hub.as_ref();
    let key = format!(
        "doc.forge.last.{}",
        crate::fact::digest(&("demo", None::<u64>, 40, "open"))
    );
    // The stream last said that it is closed.
    let mut doc = hub.doc_get(&key).await.unwrap().unwrap();
    doc.value["closed_head"] = json!(HEAD);
    hub.doc_update(&key, doc.value, doc.revision).await.unwrap();
    state.lock().unwrap().pull_unavailable = true;
    let outcome = apply(&ingress, &ready_note(&ingress)).await;
    assert!(
        matches!(&outcome, Handled::Stuck(why)
            if why.contains("the forge gave no usable answer on the pull request's head")),
        "{outcome:?}"
    );
}
