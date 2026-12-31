use super::*;
use hgl_ai_kit::{Answer, Draft};

#[tokio::test(start_paused = true)]
async fn completed_read_replays_through_the_kit_without_touching_a_later_webhook() {
    let (bus, _) = MemoryHub::scripted();
    bus.only("req.forge.*", &["operator"]);
    let ingress = receiver(&bus);
    let hub = ingress.hub.clone();
    let now = hub.clock().now();
    let start = || {
        Service::new(ROLE, "test", hub.clone())
            .boot(now, None)
            .started(now)
            .ways(&["read"])
            .start(read::Reader(ingress.clone()))
    };
    let first = start().await.unwrap();
    bus.cut("doc.forge.override.read-before-edit", 0);
    let operator = bus.connect("operator");
    let ask = Draft::new(
        "req.forge.override",
        json!({"way":"read","item":{"repo":"alpha","number":12},"reason":"missing update"}),
    )
    .id("read-before-edit");
    let until = now + chrono::Duration::minutes(1);
    let restart = async {
        // The adaptor committed completion, but the kit lost its outcome.
        assert!(first.join().await.is_err());
        bus.cut("evt.forge.issue", 0);
        let edit = signed("issues", json!({"action":"edited","issue":issue(12)}));
        assert_eq!(
            delivery(&ingress, edit).await,
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        let key = record::key("alpha", 12);
        let pending = hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(pending.value["body"]["kind"], "issue-edited");
        let blocked = bus.gate(&format!("get:{key}"));
        let mut second = start().await.unwrap();
        tokio::select! {
            () = blocked.reached() => panic!("completed read waited on a later webhook"),
            status = second.wait(|s| s.answered.iter().any(|id| id == "read-before-edit")) => {
                assert!(status.answered.iter().any(|id| id == "read-before-edit"));
            }
        }
        let health = Draft::new("req.forge.health", json!({}));
        let Answer::Reply(reply) = operator.request(health, until).await.unwrap() else {
            panic!("missing health reply")
        };
        assert_eq!(reply.body["state"], "done");
        second.stop().await.unwrap();
        blocked.open();
        assert_eq!(
            hub.doc_get(&key).await.unwrap().unwrap().revision,
            pending.revision
        );
        record::resume(hub.as_ref(), &ingress.docs, &key)
            .await
            .unwrap();
    };
    let (answer, ()) = tokio::join!(operator.request(ask, until), restart);
    let Answer::Reply(reply) = answer.unwrap() else {
        panic!("missing read reply")
    };
    assert_eq!(reply.body["state"], "done");
    let kinds = bus
        .stored()
        .into_iter()
        .filter(|s| s.subject == "evt.forge.issue")
        .map(|s| s.decode().unwrap().body["kind"].clone())
        .collect::<Vec<_>>();
    assert_eq!(kinds, ["issue-opened", "issue-labelled", "issue-edited"]);
}

#[tokio::test(start_paused = true)]
async fn committed_override_finishes_before_the_kit_caches_its_outcome() {
    let (bus, _) = MemoryHub::scripted();
    bus.only("req.forge.override", &["operator"]);
    let script = Arc::new(Scripted::new(API).ok(ISSUE, &issue(12).to_string()));
    let hub = Arc::new(bus.connect(ROLE));
    let ingress = fixture(hub.clone(), provider(script.clone()));
    let now = hub.clock().now();
    let running = Service::new(ROLE, "test", hub)
        .boot(now, None)
        .started(now)
        .ways(&["read"])
        .start(read::Reader(ingress.clone()))
        .await
        .unwrap();
    bus.cut("evt.forge.issue", 1);
    let operator = bus.connect("operator");
    let ask = Draft::new(
        "req.forge.override",
        json!({"way":"read","item":{"repo":"alpha","number":12},"reason":"missing update"}),
    )
    .id("read-one");
    for _ in 0..2 {
        let Answer::Reply(reply) = operator
            .request(ask.clone(), now + chrono::Duration::minutes(1))
            .await
            .unwrap()
        else {
            panic!("missing reply")
        };
        assert_eq!(reply.body["state"], "done", "{:?}", reply.body);
    }
    // The copy of the issues reads it too: the webhook that was lost was its own as well.
    assert_eq!(ingress.find.take_heard(), [("alpha".to_owned(), 12)]);
    running.stop().await.unwrap();
    let events = bus
        .stored()
        .into_iter()
        .filter(|s| matches!(s.subject.as_str(), "evt.forge.issue" | "evt.forge.override"))
        .map(|s| s.decode().unwrap().body)
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["kind"], "issue-opened");
    assert_eq!(events[1]["labels"], json!([1, 8]));
    assert_eq!(events[2]["outcome"], "done");
    assert_eq!(script.calls(), [ISSUE]);
}

#[tokio::test(start_paused = true)]
async fn delayed_comment_cannot_revert_an_edit_or_resurrect_a_deletion() {
    for pull in [true, false] {
        let (bus, _) = MemoryHub::scripted();
        let comment = |action: &str| {
            signed(
                "issue_comment",
                json!({
                    "action":action, "issue":issue(12), "is_pull":pull, "comment":{"id":4,"body":"original"}
                }),
            )
        };
        let api = || {
            Scripted::new(API).ok(
                "repos/Owner/alpha/pulls/12",
                r#"{"number":12,"state":"closed"}"#,
            )
        };
        let ingress = scripted(
            &bus,
            api().ok(
                "repos/Owner/alpha/issues/comments/4",
                &json!({"id":4,"body":"current","updated_at":DATE}).to_string(),
            ),
        );

        delivery(&ingress, comment("edited")).await.unwrap();
        assert_eq!(bus.stored()[0].decode().unwrap().body["body"], "current");
        let restart = scripted(&bus, api());

        for action in ["created", "deleted", "created", "edited", "deleted"] {
            delivery(&restart, comment(action)).await.unwrap();
        }
        assert_eq!(bus.stored().len(), 2);
        assert_eq!(
            bus.stored()[1].decode().unwrap().body["kind"],
            "comment-deleted"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn closed_items_still_publish_edits_and_labels() {
    for (header, path, key, mut row, kind) in [
        ("issues", ISSUE, "issue", issue(12), "issue"),
        ("pull_request", PR, "pull_request", pr(), "pull-request"),
    ] {
        let (bus, _) = MemoryHub::scripted();
        row["state"] = json!("closed");
        row["closed_at"] = json!(DATE);
        row["title"] = json!("corrected");
        row["body"] = json!("updated");
        row["base"] = json!({"ref":"main"});
        row["labels"] = json!([{"id":2,"name":"done"}]);
        let ingress = scripted(
            &bus,
            Scripted::new(API)
                .ok(path, &row.to_string())
                .ok(PULL_REF, &stored_head(HEAD))
                .ok(TIMELINE, &json!([close_row(18, DATE)]).to_string()),
        );
        for action in ["edited", "label_updated"] {
            let mut payload = json!({"action":action});
            payload[key] = json!({"number":row["number"]});
            delivery(&ingress, signed(header, payload)).await.unwrap();
        }
        let events = bus.stored();
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0].decode().unwrap().body["kind"],
            format!("{kind}-edited")
        );
        let labels = events[1].decode().unwrap();
        assert_eq!(labels.body["kind"], format!("{kind}-labelled"));
        assert_eq!(labels.body["names"], json!(["done"]));
    }
}

#[tokio::test(start_paused = true)]
async fn changing_listing_restarts_at_page_one_before_reading_any_items() {
    let (bus, _) = MemoryHub::scripted();
    let next = format!("{OPEN}&page=2");
    let script = Arc::new(
        Scripted::new(API)
            .page(OPEN, r#"[{"number":11}]"#, 2, None)
            .page(&next, "[]", 1, None)
            .page(OPEN, r#"[{"number":12}]"#, 1, None)
            .ok(ISSUE, &issue(12).to_string()),
    );
    let ingress = fixture(Arc::new(bus.connect(ROLE)), provider(script.clone()));
    ingress.reconcile().await.unwrap();
    assert_eq!(script.calls(), [OPEN, &next, OPEN, ISSUE]);
    assert_eq!(bus.stored().len(), 2);
}

const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccc";
const TIMELINE: &str = "repos/Owner/alpha/issues/40/timeline?page=0";

fn local(head: &str) -> Value {
    let mut row = pr();
    row["head"] = json!({"sha":head,"repo":{"full_name":"Owner/alpha"}});
    row["user"] = json!({"id":1});
    row["mergeable"] = json!(true);
    row
}

fn sync() -> Request {
    signed(
        "pull_request",
        json!({
            "action":"synchronized","sender":{"id":2},"pull_request":local(B)
        }),
    )
}

fn timeline(closed: bool) -> String {
    let push = json!({"is_force_push":false,"commit_ids":[B]});
    let mut rows = vec![
        json!({"id":17,"type":"pull_push","user":{"id":2},"created_at":DATE,"body":push.to_string()}),
    ];
    if closed {
        rows.push(close_row(18, DATE));
    }
    json!(rows).to_string()
}

fn closed_pr(head: &str, date: &str) -> Value {
    let mut row = local(head);
    row["state"] = json!("closed");
    row["merged"] = json!(false);
    row["closed_at"] = json!(date);
    row
}

fn close_row(id: u64, date: &str) -> Value {
    json!({"type":"close","id":id,"created_at":date})
}

#[tokio::test(start_paused = true)]
async fn inconsistent_status_rows_leave_the_close_for_retry() {
    let (bus, _) = MemoryHub::scripted();
    let closed = closed_pr(HEAD, DATE);
    let script = Scripted::new(API)
        .ok(PR, &closed.to_string())
        .ok(PULL_REF, &stored_head(HEAD))
        .ok(TIMELINE, "[]")
        .ok(
            TIMELINE,
            &json!([close_row(18, "2026-12-18T16:59:59Z")]).to_string(),
        )
        .ok(
            TIMELINE,
            &json!([close_row(18, DATE), {"type":"reopen","id":19,"created_at":DATE}]).to_string(),
        )
        .ok(
            TIMELINE,
            &json!([close_row(20, "2026-12-18T17:00:01Z")]).to_string(),
        );
    let ingress = scripted(&bus, script);
    let hook = || {
        signed(
            "pull_request",
            json!({"action":"closed","pull_request":closed}),
        )
    };
    for _ in 0..3 {
        assert_eq!(
            delivery(&ingress, hook()).await,
            Err(StatusCode::BAD_GATEWAY)
        );
    }
    assert!(bus.writes().is_empty());
    delivery(&ingress, hook()).await.unwrap();
    delivery(&ingress, hook()).await.unwrap();
    assert_eq!(bus.stored().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn delayed_reopen_distinguishes_two_closes_in_one_second() {
    for (second_head, racing) in [(C, false), (HEAD, false), (C, true)] {
        let (bus, _) = MemoryHub::scripted();
        let first = closed_pr(HEAD, DATE);
        let second = closed_pr(second_head, DATE);
        let initial = json!([close_row(18, DATE)]);
        let later = json!([
            close_row(18, DATE),
            {"id":19,"type":"reopen","created_at":DATE},
            close_row(20, DATE),
            {"id":21,"type":"comment","created_at":DATE}
        ]);
        let during = if racing { &first } else { &second };
        let script = Scripted::new(API)
            .ok(PR, &first.to_string())
            .ok(PR, &during.to_string())
            .ok(PR, &second.to_string())
            .ok(PULL_REF, &stored_head(HEAD))
            .ok(PULL_REF, &stored_head(second_head))
            .ok(TIMELINE, &initial.to_string())
            .ok(TIMELINE, &initial.to_string())
            .ok(TIMELINE, &later.to_string());
        let ingress = scripted(&bus, script);
        let hook = |action: &str, pr: &Value| {
            signed("pull_request", json!({"action":action,"pull_request":pr}))
        };
        delivery(&ingress, hook("closed", &first)).await.unwrap();
        // A moving REST branch tip during the timeline recheck is harmless.
        // The signed reopen arrives when REST already sees the second close.
        for _ in 0..2 {
            delivery(&ingress, hook("reopened", &local(second_head)))
                .await
                .unwrap();
            delivery(&ingress, hook("closed", &second)).await.unwrap();
        }
        delivery(&ingress, hook("closed", &first)).await.unwrap();
        let events = bus
            .stored()
            .into_iter()
            .map(|m| m.decode().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 2);
        assert_ne!(events[0].env.id, events[1].env.id);
        for (event, head) in events.iter().zip([HEAD, second_head]) {
            assert_eq!(
                event.body,
                json!({"kind":"pull-request-closed","closed_at":DATE})
            );
            assert_eq!(
                event.env.about.as_ref().unwrap().head.as_deref(),
                Some(head)
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn delayed_push_preserves_the_terminal_head_in_stream_order() {
    for (merged, already_closed, live_head) in [
        (false, true, HEAD),
        (false, true, C),
        (true, true, HEAD),
        (true, true, C),
        (false, false, HEAD),
        (true, false, HEAD),
    ] {
        let (bus, _) = MemoryHub::scripted();
        let mut closed = local(HEAD);
        closed["state"] = json!("closed");
        closed["closed_at"] = json!(DATE);
        closed["merged"] = json!(merged);
        closed["base"] = json!({"ref":"main"});
        closed["merge_commit_sha"] = json!(HEAD);
        // The source branch can move independently of the closed PR.
        let mut later = closed.clone();
        later["head"]["sha"] = json!(live_head);
        let script = Scripted::new(API)
            .ok(PR, &closed.to_string())
            .ok(PR, &later.to_string())
            .ok(TIMELINE, &timeline(true))
            .page(&format!("{PR}/reviews?page=0"), "[]", 0, None)
            .ok(PULL_REF, &stored_head(HEAD));
        let ingress = scripted(&bus, script);
        let terminal = || {
            signed(
                "pull_request",
                json!({"action":"closed","pull_request":closed}),
            )
        };
        let key = record::key("alpha", 40);
        let resume = || record::resume(ingress.hub.as_ref(), &ingress.docs, &key);
        if already_closed {
            delivery(&ingress, terminal()).await.unwrap();
            // Stop on both sides of the history write. Recovery must retain
            // the decision to keep this push off the event stream.
            let committed = bus.gate(&format!("wrote:{key}"));
            tokio::select! {
                () = committed.reached() => {}
                result = delivery(&ingress, sync()) => panic!("missed commit: {result:?}"),
            }
            bus.cut(&key, 0);
            assert_eq!(resume().await, Err(StatusCode::SERVICE_UNAVAILABLE));
        } else {
            delivery(&ingress, sync()).await.unwrap();
        }
        resume().await.unwrap();
        delivery(&ingress, sync()).await.unwrap();
        delivery(&ingress, terminal()).await.unwrap();
        let events = bus
            .stored()
            .into_iter()
            .map(|s| s.decode().unwrap())
            .collect::<Vec<_>>();
        let kind = if merged {
            "pull-request-merged"
        } else {
            "pull-request-closed"
        };
        let heads = events
            .iter()
            .filter_map(|m| m.env.about.as_ref()?.head.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(heads.last(), Some(&HEAD), "merged={merged}");
        assert_eq!(events.last().unwrap().body["kind"], kind);
        assert_eq!(events.iter().filter(|m| m.body["kind"] == kind).count(), 1);
        assert_eq!(bus.sent_calls().len(), events.len());
        let history = bus
            .writes()
            .into_iter()
            .filter(|w| w.name.starts_with("doc.forge.seen.") && w.value.is_object())
            .map(|w| w.value)
            .collect::<Vec<_>>();
        if already_closed {
            assert_eq!(heads, [HEAD]);
            assert_eq!(events.len(), 1);
            assert_eq!(
                history,
                [json!({"historical_push":17,"about":{"repo":"alpha","pr":40,"head":B}})]
            );
        } else {
            assert_eq!(heads, [B, B, HEAD]);
            assert_eq!(
                events[0].body,
                json!({"kind":"review-threads","blocking":0})
            );
            assert_eq!(events[1].body["push"], 17);
            assert!(history.is_empty());
        }
        if live_head != HEAD {
            let payload = json!({"action":"label_updated","pull_request":later});
            delivery(&ingress, signed("pull_request", payload))
                .await
                .unwrap();
            let labels = bus.stored().last().unwrap().decode().unwrap();
            assert_eq!(labels.body["kind"], "pull-request-labelled");
            assert_eq!(labels.env.about.unwrap().head.as_deref(), Some(HEAD));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn repeated_reads_keep_the_closed_head_until_a_new_closure() {
    let (bus, _) = MemoryHub::scripted();
    let first = closed_pr(HEAD, DATE);
    let mut moved = closed_pr(C, DATE);
    moved["title"] = json!("corrected after closure");
    moved["body"] = json!("edited");
    moved["base"] = json!({"ref":"main"});
    let reopened = local(C);
    let later = "2026-12-18T17:01:00Z";
    let next = closed_pr(B, later);
    let script = Scripted::new(API)
        .ok(PULL_REF, &stored_head(HEAD))
        .ok(PULL_REF, &stored_head(C))
        .ok(PULL_REF, &stored_head(B))
        .ok(PR_ISSUE, r#"{"number":40,"pull_request":{}}"#);
    let script = [&first, &moved, &moved, &moved, &reopened, &moved, &next]
        .into_iter()
        .fold(script, |s, row| s.ok(PR, &row.to_string()));
    // Each new closure brackets the ref read with two timeline reads.
    // Replays of closure 18 use its saved head and need only one each.
    let script = [18, 18, 18, 18, 18, 20, 20, 22, 22]
        .into_iter()
        .fold(script, |s, id| {
            let at = if id == 22 { later } else { DATE };
            s.ok(TIMELINE, &json!([close_row(id, at)]).to_string())
        });
    let ingress = scripted(&bus, script);
    for request in [None, None, Some("reread")] {
        read(&ingress, 40, request).await.unwrap();
    }
    let payload = json!({"action":"edited","pull_request":moved});
    delivery(&ingress, signed("pull_request", payload))
        .await
        .unwrap();
    let edit = bus.stored().last().unwrap().decode().unwrap();
    assert_eq!(edit.body["kind"], "pull-request-edited");
    assert_eq!(edit.env.about.unwrap().head.as_deref(), Some(HEAD));
    for _ in 0..3 {
        read(&ingress, 40, None).await.unwrap();
    }
    let heads = bus
        .stored()
        .into_iter()
        .map(|s| s.decode().unwrap())
        .filter(|m| m.body["kind"] == "pull-request-closed")
        .map(|m| m.env.about.unwrap().head.unwrap())
        .collect::<Vec<_>>();
    // The requested reread repeats A. Reopening permits a same-second
    // closure at C, and a later closed_at also names a new closure.
    assert_eq!(heads, [HEAD, HEAD, C, B]);
}

#[tokio::test(start_paused = true)]
async fn returning_head_waits_for_its_fresh_count_even_on_an_intermediate_push() {
    for push in [false, true] {
        let (bus, _) = MemoryHub::scripted();
        let script = Scripted::new(API)
            .ok(PR_ISSUE, r#"{"number":40,"pull_request":{}}"#)
            .ok(PR, &local(B).to_string())
            .ok(PR, &local(HEAD).to_string())
            .ok(PR, &local(if push { HEAD } else { B }).to_string())
            .ok(TIMELINE, &timeline(false))
            .page(&format!("{PR}/reviews?page=0"), "[]", 0, None)
            .page(
                &format!("{PR}/reviews?page=0"),
                r#"[{"id":10,"comments_count":1}]"#,
                1,
                None,
            )
            .ok(
                &format!("{PR}/reviews/10/comments"),
                r#"[{"id":9,"path":"lib.rs","position":1,"original_position":0}]"#,
            );
        let ingress = scripted(&bus, script);
        // B was clean. The new human blocker observed at A also applies
        // when the PR returns to B, even briefly on a delayed sync.
        read(&ingress, 40, None).await.unwrap();
        read(&ingress, 40, None).await.unwrap();
        let before = bus.stored().len();
        bus.cut("evt.forge.review", 0);
        let result = if push {
            delivery(&ingress, sync()).await
        } else {
            read(&ingress, 40, None).await
        };
        assert_eq!(result, Err(StatusCode::SERVICE_UNAVAILABLE));
        assert_eq!(bus.stored().len(), before);
        drop(ingress);
        let restarted = scripted(&bus, Scripted::new(API).page(OPEN, "[]", 0, None));
        restarted.reconcile().await.unwrap();
        let events = bus.stored();
        let resumed = events[before..]
            .iter()
            .map(|stored| {
                let event = stored.decode().unwrap();
                (event.env.about.unwrap().head.unwrap(), event.body)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            resumed[0],
            (B.to_owned(), json!({"kind":"review-threads","blocking":1}))
        );
        assert_eq!(resumed[1].0, B);
        if push {
            assert_eq!(resumed[1].1["push"], 17);
            assert_eq!(
                resumed[2],
                (
                    HEAD.to_owned(),
                    json!({"kind":"review-threads","blocking":1})
                )
            );
            assert_eq!(resumed[3].0, HEAD);
            assert_eq!(resumed[3].1["kind"], "pull-request-opened");
        } else {
            assert_eq!(resumed[1].1["kind"], "pull-request-opened");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn timeline_push_and_same_second_return_to_previous_head_survive_replay() {
    for delayed in [false, true] {
        let (bus, _) = MemoryHub::scripted();
        let current = if delayed { HEAD } else { B };
        let script = Scripted::new(API)
            .ok(PR_ISSUE, r#"{"number":40,"pull_request":{}}"#)
            .ok(PR, &local(HEAD).to_string())
            .page(&format!("{PR}/reviews?page=0"), "[]", 0, None)
            .ok(PR, &local(current).to_string())
            .ok(PR, &local(current).to_string())
            .ok(PR, &local(HEAD).to_string())
            .ok(TIMELINE, &timeline(false));
        let ingress = scripted(&bus, script);
        read(&ingress, 40, None).await.unwrap();
        if delayed {
            // A stop between the signed push and current snapshot must
            // leave both in the same committed batch.
            bus.cut("evt.forge.pr", 1);
            assert_eq!(
                delivery(&ingress, sync()).await,
                Err(StatusCode::SERVICE_UNAVAILABLE)
            );
            record::resume(
                ingress.hub.as_ref(),
                &ingress.docs,
                &record::key("alpha", 40),
            )
            .await
            .unwrap();
        } else {
            delivery(&ingress, sync()).await.unwrap();
            // The same head was already recorded by the push.
            read(&ingress, 40, None).await.unwrap();
            read(&ingress, 40, None).await.unwrap();
        }
        delivery(&ingress, sync()).await.unwrap();
        read(&ingress, 40, None).await.unwrap();
        let events = bus
            .stored()
            .into_iter()
            .map(|s| s.decode().unwrap())
            .filter(|m| m.env.kind == "evt.forge.pr" && m.body["kind"] != "pull-request-labelled")
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 3);
        assert_eq!(events[1].body["push"], 17);
        assert_eq!(events[1].body.get("mergeable").is_some(), !delayed);
        assert_eq!(events[2].body["mergeable"], true);
        assert_ne!(events[0].env.id, events[2].env.id);
        let heads = events
            .iter()
            .map(|m| m.env.about.as_ref().unwrap().head.as_deref().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(heads, [HEAD, B, HEAD]);
        let thread_heads = bus
            .stored()
            .into_iter()
            .filter(|s| s.subject == "evt.forge.review")
            .map(|s| {
                let msg = s.decode().unwrap();
                assert_eq!(msg.body["blocking"], 0);
                msg.env.about.unwrap().head.unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(thread_heads, [HEAD, B, HEAD]);
    }
}

#[tokio::test(start_paused = true)]
async fn escaped_text_keeps_the_longest_wire_prefix_and_original_byte_length() {
    let (bus, _) = MemoryHub::scripted();
    let original = format!(
        "{}{}",
        "\u{1}".repeat(170_000),
        "é\t\"\\\u{1}".repeat(18_000)
    );
    let mut row = issue(12);
    row["body"] = json!(&original);
    let ingress = scripted(
        &bus,
        Scripted::new(API)
            .ok(PR, &pr().to_string())
            .ok(ISSUE, &row.to_string())
            .ok(
                "repos/Owner/alpha/issues/comments/4",
                &json!({"id":4,"body":original}).to_string(),
            ),
    );
    for (header, payload) in [
        ("issues", json!({"action":"opened","issue":issue(12)})),
        (
            "issue_comment",
            json!({"action":"created","issue":issue(12),"comment":{"id":4}}),
        ),
        (
            "pull_request_approved",
            json!({"action":"reviewed","pull_request":pr(),"sender":{"id":2},
            "review":{"id":8,"type":"pull_request_review_approved","commit_id":HEAD,"content":original}}),
        ),
    ] {
        delivery(&ingress, signed(header, payload)).await.unwrap();
    }
    assert_eq!(bus.stored().len(), 4);
    let dir = contracts();
    for event in bus.stored() {
        let mut message = event.decode().unwrap();
        let errors = contract::check(
            &[dir.path().to_owned()],
            &format!("{}.v1", message.env.kind),
            &message.to_json(),
        );
        assert!(errors.is_empty(), "{errors:?}");
        if message.body["kind"] == "issue-labelled" {
            continue;
        }
        assert_eq!(message.body["cut"], original.len());
        let prefix = message.body["body"].as_str().unwrap();
        assert!(!prefix.is_empty() && original.starts_with(prefix));
        assert!(event.bytes.len() <= MAX_MESSAGE_BYTES);
        let next = original[prefix.len()..].chars().next().unwrap();
        message.body["body"] = json!(format!("{prefix}{next}"));
        assert!(message.encode().len() > MAX_MESSAGE_BYTES);
    }
}

#[tokio::test(start_paused = true)]
async fn text_too_large_only_by_its_escapes_is_a_wire_cut_in_each_event() {
    let mixed = format!(
        "{}{}",
        "\u{1}".repeat(170_000),
        "é\t\"\\\u{1}".repeat(5_000)
    );
    for original in [mixed, "\u{1}".repeat(262_144)] {
        let (bus, _) = MemoryHub::scripted();
        let mut row = issue(12);
        row["title"] = json!("t".repeat(1025));
        row["body"] = json!(&original);
        let comment = json!({"id":4,"body":original,"created_at":DATE,"updated_at":DATE});
        let path = "repos/Owner/alpha/issues/comments/4";
        let ingress = scripted(
            &bus,
            Scripted::new(API)
                .ok(PR, &pr().to_string())
                .ok(ISSUE, &row.to_string())
                .ok(path, &comment.to_string()),
        );
        for (header, payload) in [
            ("issues", json!({"action":"opened","issue":issue(12)})),
            ("issues", json!({"action":"edited","issue":issue(12)})),
            (
                "issue_comment",
                json!({"action":"created","issue":issue(12),"comment":{"id":4}}),
            ),
            (
                "issue_comment",
                json!({"action":"edited","issue":issue(12),"comment":{"id":4}}),
            ),
            (
                "pull_request_approved",
                json!({"action":"reviewed","pull_request":pr(),"sender":{"id":2},
                "review":{"id":8,"type":"pull_request_review_approved","commit_id":HEAD,"content":original}}),
            ),
        ] {
            delivery(&ingress, signed(header, payload)).await.unwrap();
        }
        let dir = contracts();
        let mut kinds = Vec::new();
        for event in bus.stored() {
            let mut message = event.decode().unwrap();
            let kind = message.body["kind"].as_str().unwrap().to_owned();
            if kind == "issue-labelled" {
                continue;
            }
            let errors = contract::check(
                &[dir.path().to_owned()],
                &format!("{}.v1", message.env.kind),
                &message.to_json(),
            );
            assert!(errors.is_empty(), "{errors:?}");
            assert!(message.body.get("body").is_none(), "{kind}");
            assert!(message.body.get("cut").is_none(), "{kind}");
            if kind.starts_with("issue") {
                assert_eq!(message.body["title_cut"], 1025);
            }
            assert_eq!(message.body["wire_cut"]["original_bytes"], original.len());
            let prefix = message.body["wire_cut"]["prefix"].as_str().unwrap();
            assert!(!prefix.is_empty() && prefix.len() < original.len());
            assert!(original.starts_with(prefix));
            assert!(event.bytes.len() <= MAX_MESSAGE_BYTES);
            // One more character does not fit.
            let next = original[prefix.len()..].chars().next().unwrap();
            message.body["wire_cut"]["prefix"] = json!(format!("{prefix}{next}"));
            assert!(message.encode().len() > MAX_MESSAGE_BYTES);
            kinds.push(kind);
        }
        assert_eq!(
            kinds,
            [
                "issue-opened",
                "issue-edited",
                "comment-created",
                "comment-edited",
                "review"
            ]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn first_closed_observation_uses_the_pull_ref_even_if_the_branch_moved() {
    for merged in [false, true] {
        let mut row = closed_pr(C, DATE);
        row["merged"] = json!(merged);
        row["merge_commit_sha"] = json!(B);
        row["base"] = json!({"ref":"main"});
        row["title"] = json!("edited");
        row["body"] = json!("corrected");
        for action in ["label_updated", "edited", "closed", "read"] {
            let (bus, _) = MemoryHub::scripted();
            let script = Scripted::new(API)
                .ok(PR_ISSUE, r#"{"number":40,"pull_request":{}}"#)
                .ok(PR, &row.to_string())
                .ok(TIMELINE, &timeline(true))
                .ok(PULL_REF, &stored_head(HEAD));
            let ingress = scripted(&bus, script);
            if action == "read" {
                read(&ingress, 40, Some("first")).await.unwrap();
            } else {
                let payload = json!({"action":action,"pull_request":row});
                delivery(&ingress, signed("pull_request", payload))
                    .await
                    .unwrap();
            }
            let events = bus.stored();
            assert_eq!(events.len(), 1);
            let observed = events[0].decode().unwrap().env.about.unwrap();
            assert_eq!(
                observed.head.as_deref(),
                Some(HEAD),
                "{action}, merged={merged}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn invalid_pull_ref_cannot_fall_back_to_the_live_branch() {
    let (bus, _) = MemoryHub::scripted();
    let row = closed_pr(C, DATE);
    let script = Scripted::new(API)
        .ok(PR, &row.to_string())
        .ok(TIMELINE, &timeline(true))
        .ok(PULL_REF, "[]")
        .ok(PULL_REF, &stored_head(HEAD));
    let ingress = scripted(&bus, script);
    let hook = || {
        signed(
            "pull_request",
            json!({"action":"closed","pull_request":row}),
        )
    };
    assert_eq!(
        delivery(&ingress, hook()).await,
        Err(StatusCode::BAD_GATEWAY)
    );
    assert!(bus.writes().is_empty());
    delivery(&ingress, hook()).await.unwrap();
    let event = bus.stored()[0].decode().unwrap();
    assert_eq!(event.env.about.unwrap().head.as_deref(), Some(HEAD));
}

#[tokio::test(start_paused = true)]
async fn reclose_during_pull_ref_read_cannot_bind_the_new_head_to_the_old_close() {
    let (bus, _) = MemoryHub::scripted();
    let row = closed_pr(HEAD, DATE);
    let script = Scripted::new(API)
        .ok(PR, &row.to_string())
        .ok(TIMELINE, &json!([close_row(18, DATE)]).to_string())
        .ok(PULL_REF, &stored_head(C))
        .ok(
            TIMELINE,
            &json!([close_row(18, DATE),
            {"type":"reopen","id":19,"created_at":DATE}, close_row(20, DATE)])
            .to_string(),
        );
    let ingress = scripted(&bus, script);
    let hook = || {
        signed(
            "pull_request",
            json!({"action":"closed","pull_request":row}),
        )
    };
    assert_eq!(
        delivery(&ingress, hook()).await,
        Err(StatusCode::BAD_GATEWAY)
    );
    assert!(bus.writes().is_empty());
    delivery(&ingress, hook()).await.unwrap();
    let event = bus.stored()[0].decode().unwrap();
    assert_eq!(event.env.about.unwrap().head.as_deref(), Some(C));
}

#[tokio::test(start_paused = true)]
async fn a_signed_deletion_survives_a_failed_cursor_read_without_redelivery() {
    let (bus, clock) = MemoryHub::scripted();
    let hub = binding::skip::fault::FailReads::new(Arc::new(bus.connect(ROLE)));
    hub.reads
        .lock()
        .unwrap()
        .push_back(record::key("alpha", 12));
    let ingress = fixture(Arc::new(hub), provider(Arc::new(Scripted::new(API))));
    let hook = || {
        signed(
            "issue_comment",
            json!({
                "action":"deleted","issue":{"number":12},"is_pull":false,"comment":{"id":4}
            }),
        )
    };
    assert_eq!(
        delivery(&ingress, hook()).await,
        Err(StatusCode::SERVICE_UNAVAILABLE)
    );
    assert!(bus.stored().is_empty());
    assert_eq!(ingress.kept.items().len(), 1);
    let keys = ingress.hub.doc_keys("doc.forge.deletion.").await.unwrap();
    assert_eq!(keys.len(), 1);
    drop(ingress);
    let ingress = receiver(&bus);
    resend::load(&ingress).await.unwrap();
    let mut work = std::pin::pin!(resend::work(ingress.clone()));
    assert!(futures::poll!(work.as_mut()).is_pending());
    clock.advance(chrono::Duration::seconds(1));
    assert!(futures::poll!(work.as_mut()).is_pending());
    assert!(ingress.kept.items().is_empty());
    assert!(ingress.hub.doc_get(&keys[0]).await.unwrap().is_none());
    let event = bus.stored()[0].decode().unwrap();
    assert_eq!(event.body["kind"], "comment-deleted");
    assert_eq!(event.body["comment"], 4);
    delivery(&ingress, hook()).await.unwrap();
    assert_eq!(bus.stored().len(), 1);
}
