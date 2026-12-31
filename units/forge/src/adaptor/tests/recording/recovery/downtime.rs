//! What a delivery or an event stream missed comes back from a read.
use super::*;
use futures::StreamExt;

const TIMELINE: &str = "repos/Owner/alpha/issues/40/timeline?page=0";
const UNSKIP: &str = "unskip:blocked";

fn lifecycle(bus: &MemoryHub) -> Vec<Value> {
    bus.stored()
        .into_iter()
        .map(|s| s.decode().unwrap().body["kind"].clone())
        .filter(|kind| {
            ["opened", "closed", "merged"]
                .iter()
                .any(|end| kind.as_str().unwrap().ends_with(end))
        })
        .collect()
}

fn closed_pr(merged: bool) -> Value {
    let mut row = pr();
    row["state"] = json!("closed");
    row["merged"] = json!(merged);
    row["closed_at"] = json!(DATE);
    row["base"] = json!({"ref":"main","sha":HEAD,"repo":{"full_name":"Owner/alpha"}});
    if merged {
        row["merged_at"] = json!(DATE);
        row["merge_commit_sha"] = json!("b".repeat(40));
    }
    row
}

/// The adaptor saw issue 12 and PR 40 open, then stopped.
async fn seen_open(bus: &MemoryHub) {
    let ingress = scripted(
        bus,
        Scripted::new(API)
            .page(OPEN, r#"[{"number":12},{"number":40}]"#, 2, None)
            .ok(ISSUE, &issue(12).to_string())
            .ok(PR_ISSUE, r#"{"number":40,"pull_request":{}}"#)
            .ok(PR, &pr().to_string()),
    );
    assert!(ingress.reconcile().await.unwrap().is_empty());
    assert_eq!(lifecycle(bus), ["issue-opened", "pull-request-opened"]);
}

fn closed_while_down(merged: bool) -> Scripted {
    let mut done = issue(12);
    done["state"] = json!("closed");
    done["closed_at"] = json!(DATE);
    Scripted::new(API)
        .page(OPEN, "[]", 0, None)
        .ok(ISSUE, &done.to_string())
        .ok(PR_ISSUE, r#"{"number":40,"pull_request":{}}"#)
        .ok(PR, &closed_pr(merged).to_string())
        .ok(
            TIMELINE,
            &json!([{"id":80,"type":"close","created_at":DATE}]).to_string(),
        )
        .ok(PULL_REF, &stored_head(HEAD))
}

#[tokio::test(start_paused = true)]
async fn items_closed_or_merged_while_down_are_published_once_on_restart() {
    for (merged, kind) in [
        (false, "pull-request-closed"),
        (true, "pull-request-merged"),
    ] {
        let (bus, _) = MemoryHub::scripted();
        seen_open(&bus).await;
        let before = bus.stored().len();
        let ingress = scripted(&bus, closed_while_down(merged));
        assert!(ingress.reconcile().await.unwrap().is_empty());
        assert_eq!(lifecycle(&bus)[2..], ["issue-closed", kind]);
        assert_eq!(bus.stored().len(), before + 2);
        // Neither is read again: only the open list is.
        let script = Arc::new(Scripted::new(API).page(OPEN, "[]", 0, None));
        let ingress = fixture(Arc::new(bus.connect(ROLE)), provider(script.clone()));
        ingress.reconcile().await.unwrap();
        assert_eq!(script.calls(), [OPEN]);
        assert_eq!(bus.stored().len(), before + 2);
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_before_the_closure_is_settled_reads_the_item_again() {
    let (control, _) = MemoryHub::scripted();
    seen_open(&control).await;
    let open = control
        .connect(ROLE)
        .doc_keys("doc.forge.open.")
        .await
        .unwrap();
    assert_eq!(open.len(), 2);
    // The closure is published. Its entry's removal and its cursor are cut.
    for cut in [open[0].clone(), open[1].clone(), "evt.forge.pr".into()] {
        let (bus, _) = MemoryHub::scripted();
        seen_open(&bus).await;
        bus.cut(&cut, 0);
        let stopped = scripted(&bus, closed_while_down(false));
        assert!(stopped.reconcile().await.is_err(), "{cut}");
        let restarted = scripted(&bus, closed_while_down(false));
        restarted.reconcile().await.unwrap();
        assert_eq!(
            lifecycle(&bus)[2..],
            ["issue-closed", "pull-request-closed"],
            "{cut}"
        );
        let left = restarted.hub.doc_keys("doc.forge.open.").await.unwrap();
        assert!(left.is_empty(), "{cut}: {left:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_deleted_item_is_dropped_without_an_event_or_a_retry() {
    let (bus, _) = MemoryHub::scripted();
    seen_open(&bus).await;
    let before = bus.stored().len();
    let ingress = scripted(
        &bus,
        Scripted::new(API)
            .page(OPEN, "[]", 0, None)
            .status(ISSUE, 404)
            .status(PR_ISSUE, 503),
    );
    // A missing item is dropped. An unreadable one is tried again.
    let deferred = ingress.reconcile().await.unwrap();
    assert_eq!(deferred.iter().map(|(_, n)| *n).collect::<Vec<_>>(), [40]);
    assert_eq!(bus.stored().len(), before);
    let left = ingress.hub.doc_keys("doc.forge.open.").await.unwrap();
    assert_eq!(left.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn deliveries_refused_during_an_unskip_are_read_once_after_it() {
    let (bus, _) = MemoryHub::scripted();
    seen_open(&bus).await;
    let before = bus.stored().len();
    let script = Arc::new(closed_while_down(false));
    let ingress = fixture(Arc::new(bus.connect(ROLE)), provider(script.clone()));
    let hub = ingress.hub.clone();
    let key = record::key("alpha", 40);
    let at = hub.doc_get(&key).await.unwrap().unwrap().revision;
    hub.doc_update(&key, json!({"request":UNSKIP}), at)
        .await
        .unwrap();
    for action in ["edited", "closed"] {
        let hook = signed(
            "pull_request",
            json!({"action":action,"number":40,"pull_request":closed_pr(false)}),
        );
        assert_eq!(delivery(&ingress, hook).await, Err(StatusCode::LOCKED));
    }
    assert!(script.calls().is_empty());
    assert_eq!(ingress.deferred.items().len(), 1);
    let receipt = format!("doc.forge.read.{}", crate::fact::digest(&UNSKIP));
    let waiting = bus.gate(&format!("get:{key}"));
    let mut cursor = hub.doc_watch(&key).await.unwrap();
    cursor.next().await;
    let story = async {
        waiting.reached().await;
        waiting.open();
        // The unskip finishes. Forgejo sends neither delivery again.
        hub.doc_create(&receipt, json!(key)).await.unwrap();
        bus.until(|b| b.stored().len() > before).await;
        // Its cursor is clear once the closure has drained.
        while !cursor.next().await.unwrap().unwrap().value.is_null() || bus.stored().len() == before
        {
        }
    };
    tokio::select! {
        () = ingress.refreshes() => panic!("refresh stopped"),
        () = story => (),
    }
    assert_eq!(lifecycle(&bus)[2..], ["pull-request-closed"]);
    let reads = script.calls().iter().filter(|c| *c == PR_ISSUE).count();
    assert_eq!(reads, 1);
}

#[tokio::test(start_paused = true)]
async fn a_deferred_read_of_a_deleted_item_untracks_it_and_ends() {
    let (bus, clock) = MemoryHub::scripted();
    seen_open(&bus).await;
    let before = bus.stored().len();
    let script = Arc::new(Scripted::new(API).status(ISSUE, 404).status(PR_ISSUE, 404));
    let ingress = fixture(Arc::new(bus.connect(ROLE)), provider(script.clone()));
    let repo = &ingress.repos["owner/alpha"];

    // Deleted PR: untracked on the first try and never retried.
    ingress.defer(repo, 40);
    ingress.refresh(repo, 40).await;
    assert_eq!(script.calls(), [PR_ISSUE]);
    assert!(ingress.deferred.items().is_empty());
    let left = ingress.hub.doc_keys("doc.forge.open.").await.unwrap();
    assert_eq!(left.len(), 1);

    // Deleted issue with a transient hub failure on untrack: retries once, then ends.
    let open_12 = left[0].clone();
    bus.cut(&open_12, 0);
    ingress.defer(repo, 12);
    let mut refresh = std::pin::pin!(ingress.refresh(repo, 12));
    assert!(futures::poll!(refresh.as_mut()).is_pending());
    assert_eq!(script.calls(), [PR_ISSUE, ISSUE]);
    assert_eq!(ingress.snapshots.checks().len(), 1);
    assert_eq!(ingress.hub.doc_keys("doc.forge.open.").await.unwrap(), left);
    clock.advance(chrono::Duration::seconds(1));
    refresh.await;
    assert_eq!(script.calls(), [PR_ISSUE, ISSUE, ISSUE]);
    assert!(ingress.snapshots.checks().is_empty());
    assert!(ingress.deferred.items().is_empty());
    let left = ingress.hub.doc_keys("doc.forge.open.").await.unwrap();
    assert!(left.is_empty());
    assert_eq!(bus.stored().len(), before);
}

#[tokio::test(start_paused = true)]
async fn a_listed_item_deleted_before_reconcile_reads_it_is_dropped() {
    let (bus, _) = MemoryHub::scripted();
    seen_open(&bus).await;
    let before = bus.stored().len();
    let ingress = scripted(
        &bus,
        Scripted::new(API)
            .page(OPEN, r#"[{"number":12}]"#, 1, None)
            .status(ISSUE, 404)
            .status(PR_ISSUE, 404),
    );
    assert!(ingress.reconcile().await.unwrap().is_empty());
    assert_eq!(bus.stored().len(), before);
    let left = ingress.hub.doc_keys("doc.forge.open.").await.unwrap();
    assert!(left.is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_explicit_read_of_a_deleted_item_is_refused() {
    let (bus, _) = MemoryHub::scripted();
    bus.only("req.forge.override", &["operator"]);
    let ingress = scripted(&bus, Scripted::new(API).status(ISSUE, 404));
    let hub = ingress.hub.clone();
    let now = hub.clock().now();
    let running = Service::new(ROLE, "test", hub)
        .boot(now, None)
        .started(now)
        .ways(&["read"])
        .start(read::Reader(ingress))
        .await
        .unwrap();
    let operator = bus.connect("operator");
    let ask = hgl_ai_kit::Draft::new(
        "req.forge.override",
        json!({"way":"read","item":{"repo":"alpha","number":12},"reason":"missing update"}),
    )
    .id("read-gone");
    let hgl_ai_kit::Answer::Reply(reply) = operator
        .request(ask, now + chrono::Duration::minutes(1))
        .await
        .unwrap()
    else {
        panic!("missing reply")
    };
    assert_eq!(reply.body["state"], "refused", "{:?}", reply.body);
    let reason = reply.body["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("it is not on the forge"), "{reason}");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn receipt_recovery_retries_a_transient_read_in_place() {
    let (bus, clock) = MemoryHub::scripted();
    let hub = binding::skip::fault::FailReads::new(Arc::new(bus.connect(ROLE)));
    let key = "doc.forge.receipt.old";
    hub.doc_create(key, json!({"settled":true})).await.unwrap();
    hub.reads.lock().unwrap().push_back(key.into());
    let ingress = fixture(Arc::new(hub), provider(Arc::new(Scripted::new(API))));
    let mut load = std::pin::pin!(receipts::load(&ingress));
    assert!(futures::poll!(load.as_mut()).is_pending());
    clock.advance(chrono::Duration::seconds(1));
    load.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_second_start_skips_settled_receipts() {
    let (bus, _) = MemoryHub::scripted();
    let hub = Arc::new(bus.connect(ROLE));
    let key = "doc.forge.receipt.old";
    hub.doc_create(key, json!({"settled":true})).await.unwrap();
    receipts::load(&receiver(&bus)).await.unwrap();
    let mut faults = binding::skip::fault::FailReads::new(hub);
    faults.invalid = Some(key);
    let ingress = fixture(Arc::new(faults), provider(Arc::new(Scripted::new(API))));
    receipts::load(&ingress).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn repeated_forbidden_snapshots_back_off() {
    let (bus, clock) = MemoryHub::scripted();
    let script = Arc::new(
        Scripted::new(API)
            .page(OPEN, r#"[{"number":12}]"#, 1, None)
            .status(ISSUE, 403),
    );
    let ingress = fixture(Arc::new(bus.connect(ROLE)), provider(script.clone()));
    let deferred = ingress.reconcile().await.unwrap();
    let checks = ingress.snapshots.checks();
    assert_eq!(checks.len(), 1);
    for part in ["alpha#12", "403", "retry at"] {
        assert!(checks[0].detail.contains(part), "{}", checks[0].detail);
    }
    let [(repo, number)] = deferred.as_slice() else {
        panic!("missing deferred item")
    };
    ingress.defer(repo, *number);
    let mut refresh = std::pin::pin!(ingress.refresh(repo, *number));
    assert!(futures::poll!(refresh.as_mut()).is_pending());
    clock.advance(chrono::Duration::seconds(1));
    assert!(futures::poll!(refresh.as_mut()).is_pending());
    let calls = script.calls();
    clock.advance(chrono::Duration::seconds(1));
    assert!(futures::poll!(refresh.as_mut()).is_pending());
    assert_eq!(script.calls(), calls);
}

#[tokio::test(start_paused = true)]
async fn startup_retries_a_failed_pending_listing_and_reports_a_terminal_read() {
    let (bus, clock) = MemoryHub::scripted();
    let mut hub = binding::skip::fault::FailReads::new(Arc::new(bus.connect(ROLE)));
    hub.reads.lock().unwrap().push_back(record::PENDING.into());
    let key = "doc.forge.pending.old";
    hub.invalid = Some(key);
    hub.doc_create(key, Value::Null).await.unwrap();
    let ingress = fixture(Arc::new(hub), provider(Arc::new(Scripted::new(API))));
    let mut start = std::pin::pin!(ingress.reconcile());
    assert!(futures::poll!(start.as_mut()).is_pending());
    clock.advance(chrono::Duration::seconds(1));
    let Some(error) = start.await.err() else {
        panic!("expected terminal read error")
    };
    let reason = error.to_string();
    for part in ["read document", key, "unreadable document"] {
        assert!(reason.contains(part), "{reason}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_stale_worker_cannot_clear_a_newer_work_marker() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect(ROLE);
    let key = "doc.forge.tier.task";
    let prefix = "doc.forge.tier.";
    hub.doc_create(key, json!({"settled":true})).await.unwrap();
    let ingress = receiver(&bus);
    assert!(ingress.unfinished(prefix).await.unwrap().is_empty());
    use crate::adaptor::recovery as index;
    index::mark(&hub, key).await.unwrap();
    let old = index::ticket(&hub, key).await.unwrap();
    index::mark(&hub, key).await.unwrap();
    let doc = hub.doc_get(key).await.unwrap().unwrap();
    hub.doc_update(key, json!({"settled":false}), doc.revision)
        .await
        .unwrap();
    index::clear(&hub, key, old).await;
    let work = receiver(&bus).unfinished(prefix).await.unwrap();
    assert_eq!(work.len(), 1);
    assert_eq!(work[0].name, key);
}

#[tokio::test(start_paused = true)]
async fn startup_retries_the_receipt_inside_pending_replay() {
    let (bus, clock) = MemoryHub::scripted();
    bus.cut("evt.forge.issue", 0);
    let hook = signed("issues", json!({"action":"opened","issue":issue(12)}));
    assert_eq!(
        delivery(&receiver(&bus), hook).await,
        Err(StatusCode::SERVICE_UNAVAILABLE)
    );
    let hub = binding::skip::fault::FailReads::new(Arc::new(bus.connect(ROLE)));
    let pending = hub
        .doc_get(&record::key("alpha", 12))
        .await
        .unwrap()
        .unwrap();
    let id = pending.value["id"].as_str().unwrap();
    hub.reads
        .lock()
        .unwrap()
        .push_back(format!("doc.forge.seen.{id}"));
    let script = Scripted::new(API)
        .page(OPEN, "[]", 0, None)
        .ok(ISSUE, &issue(12).to_string());
    let ingress = fixture(Arc::new(hub), provider(Arc::new(script)));
    let mut start = std::pin::pin!(ingress.reconcile());
    assert!(futures::poll!(start.as_mut()).is_pending());
    clock.advance(chrono::Duration::seconds(1));
    assert!(start.await.unwrap().is_empty());
    assert_eq!(lifecycle(&bus), ["issue-opened"]);
}

#[tokio::test(start_paused = true)]
async fn startup_retries_a_listed_issues_revision_lookup() {
    let (bus, clock) = MemoryHub::scripted();
    let hub = binding::skip::fault::FailReads::new(Arc::new(bus.connect(ROLE)));
    hub.reads
        .lock()
        .unwrap()
        .push_back(record::key("alpha", 12));
    let script = Scripted::new(API)
        .page(OPEN, r#"[{"number":12}]"#, 1, None)
        .ok(ISSUE, &issue(12).to_string());
    let ingress = fixture(Arc::new(hub), provider(Arc::new(script)));
    let mut start = std::pin::pin!(ingress.reconcile());
    assert!(futures::poll!(start.as_mut()).is_pending());
    clock.advance(chrono::Duration::seconds(1));
    assert!(start.await.unwrap().is_empty());
    assert_eq!(lifecycle(&bus), ["issue-opened"]);
}

#[tokio::test(start_paused = true)]
async fn a_deferred_close_reports_the_timeline_failure() {
    let (bus, _) = MemoryHub::scripted();
    let ingress = scripted(
        &bus,
        Scripted::new(API)
            .page(OPEN, r#"[{"number":40}]"#, 1, None)
            .ok(PR_ISSUE, r#"{"number":40,"pull_request":{}}"#)
            .ok(PR, &closed_pr(false).to_string())
            .status(TIMELINE, 403),
    );
    assert_eq!(ingress.reconcile().await.unwrap().len(), 1);
    let checks = ingress.snapshots.checks();
    assert!(checks[0].detail.contains("403"), "{}", checks[0].detail);
}

#[tokio::test(start_paused = true)]
async fn a_failed_unskip_lookup_replaces_a_stale_provider_warning() {
    let (bus, _) = MemoryHub::scripted();
    let hub = Arc::new(binding::skip::fault::FailReads::new(Arc::new(
        bus.connect(ROLE),
    )));
    let script = Scripted::new(API)
        .page(OPEN, r#"[{"number":12}]"#, 1, None)
        .status(ISSUE, 403);
    let ingress = fixture(hub.clone(), provider(Arc::new(script)));
    ingress.reconcile().await.unwrap();
    let repo = &ingress.repos["owner/alpha"];
    hub.reads
        .lock()
        .unwrap()
        .push_back(record::key("alpha", 12));
    ingress.defer(repo, 12);
    let mut refresh = std::pin::pin!(ingress.refresh(repo, 12));
    assert!(futures::poll!(refresh.as_mut()).is_pending());
    let checks = ingress.snapshots.checks();
    assert!(!checks[0].detail.contains("403"), "{}", checks[0].detail);
    assert!(checks[0].detail.contains("retry at"));
}

#[tokio::test(start_paused = true)]
async fn an_empty_queue_lists_no_subject_per_old_receipt() {
    use crate::adaptor::recovery as index;
    let (bus, _) = MemoryHub::scripted();
    let hub = Arc::new(binding::skip::fault::FailReads::new(Arc::new(
        bus.connect(ROLE),
    )));
    let ingress = fixture(hub.clone(), provider(Arc::new(Scripted::new(API))));
    let prefix = "doc.forge.receipt.";
    ingress.unfinished(prefix).await.unwrap();
    for id in 0..64 {
        let key = format!("{prefix}{id}");
        index::mark(hub.as_ref(), &key).await.unwrap();
        let ticket = index::ticket(hub.as_ref(), &key).await.unwrap();
        hub.doc_create(&key, json!({"settled":true})).await.unwrap();
        index::clear(hub.as_ref(), &key, ticket).await;
    }
    let retry = "doc.forge.retry.";
    assert!(ingress.outstanding(retry).await.unwrap().is_empty());
    let slot = "doc.forge.retry.task.0";
    let revision = hub.doc_create(slot, json!({})).await.unwrap();
    hub.doc_delete(slot, revision).await.unwrap();
    hub.listings.lock().unwrap().clear();
    assert!(ingress.unfinished(prefix).await.unwrap().is_empty());
    assert!(ingress.outstanding(retry).await.unwrap().is_empty());
    // LastPerSubject includes PURGE headers. Count distinct subjects even
    // for documents that MemoryHub no longer returns from doc_keys.
    let listed = hub.listings.lock().unwrap();
    assert!(!listed.iter().any(|p| slot.starts_with(p.as_str())));
    let subjects = bus
        .writes()
        .into_iter()
        .map(|w| w.name)
        .filter(|key| listed.iter().any(|prefix| key.starts_with(prefix.as_str())))
        .collect::<std::collections::BTreeSet<_>>();
    assert!(
        subjects.len() <= 1,
        "{} historical subjects",
        subjects.len()
    );
}

#[tokio::test(start_paused = true)]
async fn an_overflow_entry_stays_reachable_when_the_parent_has_room_again() {
    use crate::adaptor::recovery as index;
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect(ROLE);
    let ingress = receiver(&bus);
    let prefix = "doc.forge.receipt.";
    assert!(ingress.outstanding(prefix).await.unwrap().is_empty());
    // These synthetic keys only appear as fields in the index.
    let suffix = "x".repeat(MAX_DOC_BYTES / 2);
    let first = format!("{prefix}a{suffix}");
    let second = format!("{prefix}b{suffix}");
    index::mark(&hub, &first).await.unwrap();
    index::mark(&hub, &second).await.unwrap();
    let first_ticket = index::ticket(&hub, &first).await.unwrap();
    index::clear(&hub, &first, first_ticket).await;
    let old = index::ticket(&hub, &second).await.unwrap();
    assert!(old.is_some());
    index::mark(&hub, &second).await.unwrap();
    index::clear(&hub, &second, old).await;
    let work = receiver(&bus).outstanding(prefix).await.unwrap();
    assert_eq!(work.len(), 1);
    assert!(work[0] == second);
    let current = index::ticket(&hub, &second).await.unwrap();
    index::clear(&hub, &second, current).await;
    assert!(ingress.outstanding(prefix).await.unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_index_page_reserves_the_longest_revision_header() {
    use crate::adaptor::recovery as index;
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect(ROLE);
    let root = "doc.forge.owed.v2.receipt";
    let first = &format!("doc.forge.receipt.a{}", "x".repeat(MAX_DOC_BYTES / 2));
    index::mark(&hub, first).await.unwrap();
    let mut full = hub.doc_get(root).await.unwrap().unwrap().value;
    let second = "doc.forge.receipt.b";
    full["entries"][second] = full["entries"][first.as_str()].clone();
    // The two entries would fit the JSON budget exactly.
    let padding = MAX_DOC_BYTES - serde_json::to_vec(&full).unwrap().len();
    let key = format!("{second}{}", "x".repeat(padding));
    index::mark(&hub, &key).await.unwrap();
    let header = format!(
        "NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: {}\r\n\r\n",
        u64::MAX
    );
    for write in bus.writes() {
        let bytes = serde_json::to_vec(&write.value).unwrap().len() + header.len();
        assert!(bytes <= MAX_DOC_BYTES, "{} needs {bytes} bytes", write.name);
    }
    assert!(index::ticket(&hub, &key).await.unwrap().is_some());
}

#[tokio::test(start_paused = true)]
async fn migrating_live_receipts_writes_the_page_once() {
    let (bus, _) = MemoryHub::scripted();
    let ingress = receiver(&bus);
    let prefix = "doc.forge.receipt.";
    for id in 0..64 {
        ingress
            .hub
            .doc_create(&format!("{prefix}{id}"), json!({"settled":false}))
            .await
            .unwrap();
    }
    assert_eq!(ingress.unfinished(prefix).await.unwrap().len(), 64);
    let pages = bus
        .writes()
        .into_iter()
        .filter(|w| w.name.starts_with("doc.forge.owed."))
        .count();
    assert_eq!(pages, 1);
}

#[tokio::test(start_paused = true)]
async fn migration_resumes_after_a_lost_overflow_page_reply() {
    use crate::adaptor::recovery as index;
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect(ROLE);
    let prefix = "doc.forge.receipt.";
    let root = "doc.forge.owed.v2.receipt";
    let key = "doc.forge.receipt.old";
    hub.doc_create(key, json!({"settled":false})).await.unwrap();
    // Fill the root exactly with an unrelated marker before backfill.
    index::mark(&hub, "doc.forge.receipt.other").await.unwrap();
    let doc = hub.doc_get(root).await.unwrap().unwrap();
    let header = format!(
        "NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: {}\r\n\r\n",
        u64::MAX
    );
    let padding = MAX_DOC_BYTES - header.len() - serde_json::to_vec(&doc.value).unwrap().len();
    let mut page = doc.value;
    let entries = page["entries"].as_object_mut().unwrap();
    let other = "doc.forge.receipt.other";
    let token = entries.remove(other).unwrap();
    entries.insert(format!("{other}{}", "x".repeat(padding)), token);
    hub.doc_update(root, page, doc.revision).await.unwrap();

    let mut faults = binding::skip::fault::FailReads::new(Arc::new(bus.connect(ROLE)));
    let digest = crate::fact::digest(key);
    faults.lose_create = Some(format!("{root}.{}", &digest[..1]));
    {
        let ingress = fixture(Arc::new(faults), provider(Arc::new(Scripted::new(API))));
        let mut load = std::pin::pin!(ingress.outstanding(prefix));
        assert!(futures::poll!(load.as_mut()).is_pending());
    }
    let saved = index::ticket(&hub, key).await.unwrap().unwrap();
    assert!(
        hub.doc_get("doc.forge.indexed.v2.receipt")
            .await
            .unwrap()
            .is_none()
    );
    let work = receiver(&bus).outstanding(prefix).await.unwrap();
    assert!(work.iter().any(|name| name == key));
    assert_eq!(index::ticket(&hub, key).await.unwrap(), Some(saved));
}
