use super::*;
use hgl_ai_kit::{
    Ctx, Draft, Handled, Message, Unit,
    hub::nats::{MAX_DOC_BYTES, MAX_MESSAGE_BYTES},
};
use std::sync::atomic::{AtomicBool, Ordering};

mod comments;
mod downtime;
mod ordering;
mod threads;

const API: &str = "https://forge.example/api/v1";
const PR: &str = "repos/Owner/alpha/pulls/40";
const ISSUE: &str = "repos/Owner/alpha/issues/12";
const PR_ISSUE: &str = "repos/Owner/alpha/issues/40";
const PULL_REF: &str = "repos/Owner/alpha/git/refs/pull/40/head";
const OPEN: &str = "repos/Owner/alpha/issues?state=open&limit=50";

struct JamsOnce(AtomicBool);

#[async_trait::async_trait]
impl Unit for JamsOnce {
    async fn handle(&self, _: &Ctx, _: &Message) -> Handled {
        if self.0.swap(false, Ordering::Relaxed) {
            Handled::Stuck("jammed".into())
        } else {
            Handled::Done
        }
    }
}

#[tokio::test(start_paused = true)]
async fn later_hub_trims_recovered_history_after_acknowledgment() {
    let (bus, clock) = MemoryHub::scripted();
    let ingress = receiver(&bus);
    let wrapped = Arc::new(later::LaterHub::new(ingress.clone()));
    let hub = &ingress.hub;
    let kind = "evt.forge.jam";
    let sent = hub.publish(Draft::new(kind, json!({}))).await.unwrap();
    let ack = bus.gate(&format!("ack:{}", sent.place));
    let name = format!("doc.{ROLE}.stuck.{}", sent.id);
    let retry = chrono::Duration::seconds(30);
    let now = hub.clock().now();
    let mut service = Service::new(ROLE, "test", wrapped)
        .boot(now, None)
        .started(now)
        .boot_id("test")
        .retry(retry)
        .consume(&[kind])
        .start(JamsOnce(true.into()))
        .await
        .unwrap();

    service.wait(|s| s.stuck.is_some()).await;
    let stuck = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(stuck.value["hold"], "stuck");
    clock.advance(retry);
    ack.reached().await;
    let past = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(past.value["hold"], "past");
    assert!(
        hub.doc_get_at(&name, stuck.revision)
            .await
            .unwrap()
            .is_some()
    );
    let mut current = past.value.clone();
    current["why"] = json!("a newer write");
    let newer = hub
        .doc_update(&name, current.clone(), past.revision)
        .await
        .unwrap();

    ack.open();
    service.wait(|s| !s.handled.is_empty()).await;
    assert!(
        hub.doc_get_at(&name, stuck.revision)
            .await
            .unwrap()
            .is_none()
    );
    let kept = hub.doc_get_at(&name, past.revision).await.unwrap().unwrap();
    assert_eq!(kept.value, past.value);
    let kept = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(kept.revision, newer);
    assert_eq!(kept.value, current);
    service.stop().await.unwrap();
}

fn stored_head(sha: &str) -> String {
    json!([{"ref":"refs/pull/40/head","object":{"type":"commit","sha":sha}}]).to_string()
}

fn scripted(bus: &MemoryHub, script: Scripted) -> Arc<Ingress> {
    fixture(Arc::new(bus.connect(ROLE)), provider(Arc::new(script)))
}

fn pr() -> Value {
    json!({"number":40,"state":"open","head":{"sha":HEAD},"updated_at":DATE,"labels":[]})
}

async fn read(
    ingress: &Ingress,
    number: u64,
    request: Option<&str>,
) -> std::result::Result<(), StatusCode> {
    ingress
        .read(
            ingress.hub.as_ref(),
            &ingress.repos["owner/alpha"],
            number,
            request,
        )
        .await
}

#[tokio::test(start_paused = true)]
async fn wire_bound_precedes_pending_and_legacy_oversize_is_recoverable() {
    let (bus, _) = MemoryHub::scripted();
    let escaped = "\u{1}".repeat(180_000);
    let legacy = json!({"kind":"evt.forge.comment","id":"original","about":{"repo":"alpha","issue":12},
        "body":{"kind":"comment-created","number":12,"comment":8,"body":escaped}});
    let size = serde_json::to_vec(&legacy).unwrap().len();
    assert!((MAX_MESSAGE_BYTES + 1..MAX_DOC_BYTES).contains(&size));
    let ingress = scripted(
        &bus,
        Scripted::new(API).ok(
            "repos/Owner/alpha/issues/comments/9",
            &json!({"id":9,"body":escaped}).to_string(),
        ),
    );
    let key = record::key("alpha", 12);
    ingress.hub.doc_create(&key, legacy).await.unwrap();
    record::resume(ingress.hub.as_ref(), &ingress.docs, &key)
        .await
        .unwrap();
    assert!(
        ingress
            .hub
            .doc_get(&key)
            .await
            .unwrap()
            .unwrap()
            .value
            .is_null()
    );
    assert_eq!(
        ingress
            .hub
            .doc_keys("doc.forge.rejected.")
            .await
            .unwrap()
            .len(),
        1
    );
    delivery(
        &ingress,
        signed(
            "issue_comment",
            json!({"action":"created","issue":issue(12),
        "comment":{"id":9,"body":escaped}}),
        ),
    )
    .await
    .unwrap();
    let messages = bus.stored();
    assert_eq!(messages.len(), 1);
    assert!(messages[0].bytes.len() <= MAX_MESSAGE_BYTES);
    let m = messages[0].decode().unwrap();
    assert_eq!(m.body["comment"], 9);
    assert!(m.body.get("body").is_none());
    assert_eq!(m.body["wire_cut"]["original_bytes"], 180_000);
    assert!(
        bus.writes()
            .iter()
            .filter(|w| w.name == key)
            .skip(1)
            .all(|w| w.value["body"].get("body").is_none())
    );
}

#[tokio::test(start_paused = true)]
async fn invalid_required_fields_never_commit_a_partial_batch() {
    let (bus, _) = MemoryHub::scripted();
    let mut row = issue(12);
    row["labels"][0]["name"] = json!("\u{1}".repeat(180_000));
    let ingress = scripted(&bus, Scripted::new(API).ok(ISSUE, &row.to_string()));
    assert_eq!(
        read(&ingress, 12, None).await,
        Err(StatusCode::PAYLOAD_TOO_LARGE)
    );
    assert!(bus.writes().is_empty());
    assert!(bus.stored().is_empty());
}

#[tokio::test(start_paused = true)]
async fn stopped_after_first_review_recovers_the_entire_large_batch() {
    let reviews: Vec<_> = (1..=3)
        .map(|id| {
            json!({"id":id,"user":{"id":2,"login":"person"},
        "state":"APPROVED","commit_id":HEAD,"body":"\u{1}".repeat(70_000)})
        })
        .collect();
    assert!(serde_json::to_vec(&reviews).unwrap().len() > MAX_DOC_BYTES);
    for (key, after) in [
        (record::key("alpha", 40), 1),
        ("evt.forge.review".to_owned(), 1),
    ] {
        let (bus, _) = MemoryHub::scripted();
        let ingress = scripted(
            &bus,
            Scripted::new(API)
                .ok(PR, &pr().to_string())
                .ok(&format!("{PR}/reviews?page=0"), &json!(reviews).to_string()),
        );
        bus.cut(&key, after);
        let req = signed(
            "pull_request_approved",
            json!({"action":"reviewed","pull_request":pr(),
            "sender":{"id":2,"login":"person"},"review":{"type":"pull_request_review_approved"}}),
        );
        assert_eq!(
            delivery(&ingress, req).await,
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        assert_eq!(bus.stored().len(), 1);
        drop(ingress);
        let restarted = scripted(&bus, Scripted::new(API).page(OPEN, "[]", 0, None));
        restarted.reconcile().await.unwrap();
        restarted.reconcile().await.unwrap();
        let ids = bus
            .stored()
            .iter()
            .map(|s| s.decode().unwrap().body["review"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, [1, 2, 3]);
        assert_eq!(bus.sent_calls().len(), 3);
    }
}

#[tokio::test(start_paused = true)]
async fn read_retry_uses_the_committed_snapshot_even_after_the_forge_moves() {
    for cut in [false, true] {
        let (bus, _) = MemoryHub::scripted();
        let ingress = scripted(&bus, Scripted::new(API).ok(ISSUE, &issue(12).to_string()));
        if cut {
            bus.cut("evt.forge.issue", 1);
        }
        assert_eq!(read(&ingress, 12, Some("one")).await.is_err(), cut);
        drop(ingress);
        let mut moved = issue(12);
        moved["labels"] = json!([]);
        let script = Arc::new(Scripted::new(API).ok(ISSUE, &moved.to_string()));
        let restarted = fixture(Arc::new(bus.connect(ROLE)), provider(script.clone()));
        read(&restarted, 12, Some("one")).await.unwrap();
        assert!(script.calls().is_empty());
        assert_eq!(bus.stored().len(), 2);
        assert_eq!(
            bus.stored()[1].decode().unwrap().body["labels"],
            json!([1, 8])
        );
        read(&restarted, 12, Some("two")).await.unwrap();
        assert_eq!(bus.stored()[3].decode().unwrap().body["labels"], json!([]));
        read(&restarted, 12, Some("one")).await.unwrap();
        assert_eq!(script.calls(), [ISSUE]);
        assert_eq!(bus.stored().len(), 4);
    }
}

#[tokio::test(start_paused = true)]
async fn stale_labels_cannot_undo_current_state_and_same_second_returns_survive() {
    for (header, path, key, mut a) in [
        ("issues", ISSUE, "issue", issue(12)),
        ("pull_request", PR, "pull_request", pr()),
    ] {
        let (bus, _) = MemoryHub::scripted();
        a["labels"] = json!([{"id":1,"name":"first"}]);
        let mut b = a.clone();
        b["labels"] = json!([{"id":2,"name":"second"}]);
        let mut stale = b.clone();
        stale["updated_at"] = json!("2026-12-17T17:00:00Z");
        stale["labels"] = json!([{"id":3,"name":"older"}]);
        let script = [&a, &a, &b, &a, &a]
            .into_iter()
            .fold(Scripted::new(API), |api, row| {
                api.ok(path, &row.to_string())
            });
        let ingress = scripted(&bus, script);
        for item in [&a, &stale, &b, &a, &b] {
            let mut payload = json!({"action":"label_updated"});
            payload[key] = item.clone();
            delivery(&ingress, signed(header, payload)).await.unwrap();
        }
        let events = bus
            .stored()
            .into_iter()
            .map(|m| m.decode().unwrap())
            .filter(|m| m.env.kind != "evt.forge.review")
            .collect::<Vec<_>>();
        assert_eq!(
            events
                .iter()
                .map(|m| m.body["labels"][0].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [1, 2, 1]
        );
        assert_ne!(events[0].env.id, events[2].env.id);
    }
}

#[tokio::test(start_paused = true)]
async fn open_pr_tracks_mergeability_at_the_same_head_and_time() {
    let (bus, _) = MemoryHub::scripted();
    let mut current = pr();
    let script = [
        Value::Null,
        json!(true),
        json!(false),
        json!(true),
        json!(true),
    ]
    .into_iter()
    .fold(
        Scripted::new(API).ok(PR_ISSUE, r#"{"number":40,"pull_request":{}}"#),
        |s, value| {
            current["mergeable"] = value;
            s.ok(PR, &current.to_string())
        },
    );
    let ingress = scripted(&bus, script);
    for _ in 0..5 {
        read(&ingress, 40, None).await.unwrap();
    }
    let states = bus
        .stored()
        .iter()
        .map(|s| s.decode().unwrap())
        .filter(|m| m.body["kind"] == "pull-request-opened")
        .map(|m| m.body["mergeable"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        states,
        json!([null, true, false, true]).as_array().unwrap().clone()
    );
}

#[tokio::test(start_paused = true)]
async fn merge_to_another_branch_is_a_closure_on_delivery_and_read() {
    let (bus, _) = MemoryHub::scripted();
    let closed = json!({"state":"closed","number":40,"merged":true,"base":{"ref":"other"},"closed_at":DATE,"head":{"sha":"c".repeat(40)}});
    let ingress = scripted(
        &bus,
        Scripted::new(API)
            .ok(PR_ISSUE, r#"{"number":40,"pull_request":{}}"#)
            .ok(PULL_REF, &stored_head(HEAD))
            .ok(PR, &closed.to_string()),
    );
    delivery(
        &ingress,
        signed(
            "pull_request",
            json!({"action":"closed","pull_request":closed}),
        ),
    )
    .await
    .unwrap();
    read(&ingress, 40, Some("again")).await.unwrap();
    assert_eq!(bus.stored().len(), 2);
    for event in bus.stored() {
        let event = event.decode().unwrap();
        assert_eq!(event.body["kind"], "pull-request-closed");
        assert_eq!(event.env.about.unwrap().head.as_deref(), Some(HEAD));
    }
}

#[tokio::test(start_paused = true)]
async fn fork_sync_records_the_current_base_pr_without_reading_the_fork() {
    let (bus, _) = MemoryHub::scripted();
    let mut current = pr();
    current["head"]["repo"] = json!({"full_name":"another/alpha"});
    let script = Arc::new(Scripted::new(API).ok(PR, &current.to_string()));
    let ingress = fixture(Arc::new(bus.connect(ROLE)), provider(script.clone()));
    let mut delivered = current.clone();
    delivered["user"] = json!({"id":8});
    delivery(
        &ingress,
        signed(
            "pull_request",
            json!({"action":"synchronized","sender":{"id":8},"pull_request":delivered}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(script.calls(), [PR, &format!("{PR}/reviews?page=0")]);
    let event = bus.stored()[1].decode().unwrap();
    assert_eq!(event.body["kind"], "pull-request-opened");
    assert_eq!(event.env.about.unwrap().head.as_deref(), Some(HEAD));
}

#[tokio::test(start_paused = true)]
async fn list_uses_numbered_pages_on_the_configured_api_only() {
    let script = Arc::new(
        Scripted::new("http://127.0.0.1:3000/api/v1")
            .page(
                OPEN,
                r#"[{"id":3}]"#,
                2,
                Some("https://public.example/api/v1/repos/Owner/alpha/issues?page=2"),
            )
            .page(&format!("{OPEN}&page=2"), r#"[{"id":4}]"#, 2, None),
    );
    let repo = provider(script.clone());
    let rows = repo
        .list("open issues", "repos/Owner/alpha/issues?state=open")
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(script.calls(), [OPEN, &format!("{OPEN}&page=2")]);
}

#[tokio::test(start_paused = true)]
async fn a_counted_list_refuses_a_timeline_and_asks_nothing() {
    let script = Arc::new(Scripted::new(API));
    let repo = provider(script.clone());
    for query in ["", "?page=0", "/?since=2026"] {
        let path = format!("{ISSUE}/timeline{query}");
        let read = repo.list("issue timeline", &path).await;
        assert!(matches!(read, Err(crate::Error::Invalid(_))), "{query}");
    }
    assert!(script.calls().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_timeline_of_exactly_a_page_is_whole_only_if_the_next_page_has_nothing_new() {
    let whole = format!("{ISSUE}/timeline?page=0");
    let text = |ids| json!(remarks(ids)).to_string();
    for size in [30, 50] {
        let next = format!("{ISSUE}/timeline?limit={size}&page=2");
        let (full, more) = (1..size + 1, 1..size + 2);
        // The next page, the list after it, and how many rows are read.
        let cases = [
            ("null".to_owned(), None, Some(size)),
            // Rows that Forgejo hides move others of the list to the next page.
            (text(size - 1..size + 1), None, Some(size)),
            // It came between the two reads.
            (text(size + 1..size + 2), Some(more), Some(size + 1)),
            // The forge cuts the list.
            (text(size + 1..size + 9), Some(full.clone()), None),
        ];
        for (page, again, rows) in cases {
            let mut script = Scripted::new(API)
                .ok(&whole, &text(full.clone()))
                .ok(&next, &page);
            let mut calls = vec![whole.clone(), next.clone()];
            if let Some(again) = again {
                script = script.ok(&whole, &text(again));
                calls.push(whole.clone());
            }
            let script = Arc::new(script);
            let read = provider(script.clone()).timeline(ISSUE).await;
            let read = read.ok().map(|rows| rows.len() as u64);
            assert_eq!(read, rows, "{size} {page}");
            assert_eq!(script.calls(), calls, "{size} {page}");
        }
    }
}

/// The limit that `timeline_opt` states: with a row hidden, a cut list has no size of a
/// page, and nothing more is asked.
#[tokio::test(start_paused = true)]
async fn a_timeline_of_another_size_than_a_page_takes_one_read() {
    let whole = format!("{ISSUE}/timeline?page=0");
    for size in [1, 29, 31, 49, 51] {
        let rows = json!(remarks(1..size + 1)).to_string();
        let script = Arc::new(Scripted::new(API).ok(&whole, &rows));
        let read = provider(script.clone()).timeline(ISSUE).await.unwrap();
        assert_eq!(read.len() as u64, size);
        assert_eq!(script.calls(), [whole.as_str()], "{size}");
    }
}

#[test]
fn only_subscriptions_with_events_are_admitted() {
    assert!(!Delivery::supports_subscription("push"));
    assert!(Delivery::supports_subscription("pull_request_sync"));
}

#[tokio::test(start_paused = true)]
async fn opening_webhooks_include_current_labels_only_when_subscribed() {
    for (header, path, key, row, kind, subscription) in [
        ("issues", ISSUE, "issue", issue(12), "issue", "issue_label"),
        (
            "pull_request",
            PR,
            "pull_request",
            pr(),
            "pull-request",
            "pull_request_label",
        ),
    ] {
        for action in ["opened", "reopened"] {
            for subscribed in [true, false] {
                let (bus, _) = MemoryHub::scripted();
                let mut current = row.clone();
                current["labels"] =
                    json!([{"id":4,"name":"risk:sensitive"},{"id":2,"name":"ready"}]);
                let mut ingress = scripted(&bus, Scripted::new(API).ok(path, &current.to_string()));
                if !subscribed {
                    Arc::get_mut(&mut ingress)
                        .unwrap()
                        .subscriptions
                        .retain(|s| s != subscription);
                }
                let hook = |action: &str| {
                    let mut payload = json!({"action":action});
                    payload[key] = row.clone();
                    signed(header, payload)
                };
                delivery(&ingress, hook(action)).await.unwrap();
                let events = bus.stored();
                assert_eq!(
                    events[usize::from(path == PR)].decode().unwrap().body["kind"],
                    format!("{kind}-opened")
                );
                assert_eq!(
                    events.len(),
                    1 + usize::from(subscribed) + usize::from(path == PR)
                );
                if subscribed {
                    let labels = events[1 + usize::from(path == PR)].decode().unwrap();
                    assert_eq!(labels.body["kind"], format!("{kind}-labelled"));
                    assert_eq!(labels.body["names"], json!(["ready", "risk:sensitive"]));
                }
                delivery(&ingress, hook("label_updated")).await.unwrap();
                delivery(&ingress, hook(action)).await.unwrap();
                assert_eq!(bus.sent_calls().len(), events.len());
            }
        }
    }
}
