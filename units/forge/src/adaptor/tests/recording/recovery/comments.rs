//! Comments that no webhook brought come from a read of the item (#4079).
use super::*;
use hgl_ai_kit::Message;

const COMMENTS: &str = "repos/Owner/alpha/issues/12/comments?limit=50";
const PR_COMMENTS: &str = "repos/Owner/alpha/issues/40/comments?limit=50";
const EARLIER: &str = "2026-12-17T17:00:00Z";
const LATER: &str = "2026-12-18T18:00:00Z";

fn comment(id: u64, text: &str, updated: &str) -> Value {
    json!({"id":id,"body":text,"user":{"login":"person"},"created_at":EARLIER,"updated_at":updated})
}

/// The forge with issue 12 open, and these comments on it.
fn forge(rows: &[Value]) -> Scripted {
    let mut item = issue(12);
    item["comments"] = json!(rows.len());
    Scripted::new(API)
        .page(OPEN, r#"[{"number":12}]"#, 1, None)
        .ok(ISSUE, &item.to_string())
        .page(COMMENTS, &json!(rows).to_string(), rows.len(), None)
}

fn events(bus: &MemoryHub) -> Vec<Message> {
    let stored = bus.stored().into_iter();
    stored.map(|s| s.decode().unwrap()).collect()
}

/// The kind, the ID and the text of each comment event.
fn comments(bus: &MemoryHub) -> Vec<Value> {
    let found = events(bus).into_iter();
    found
        .filter(|m| m.env.kind == "evt.forge.comment")
        .map(|m| json!([m.body["kind"], m.body["comment"], m.body["body"]]))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn comments_from_before_the_start_are_published_once() {
    let (bus, _) = MemoryHub::scripted();
    // The adaptor tracks the issue already, and knows of no comment.
    let known = scripted(&bus, Scripted::new(API).ok(ISSUE, &issue(12).to_string()));
    read(&known, 12, None).await.unwrap();
    assert_eq!(bus.stored().len(), 2);
    // The list is not in order.
    let rows = [comment(9, "second", EARLIER), comment(8, "first", EARLIER)];
    let first = scripted(&bus, forge(&rows));
    assert!(first.reconcile().await.unwrap().is_empty());
    let both = [
        json!(["comment-created", 8, "first"]),
        json!(["comment-created", 9, "second"]),
    ];
    assert_eq!(comments(&bus), both);
    let dir = contracts();
    for m in &events(&bus)[2..] {
        assert_eq!(m.env.about.as_ref().unwrap().issue, Some(12));
        assert_eq!(m.body["author"], "person");
        assert_eq!(m.body["at"], EARLIER);
        let roots = [dir.path().to_owned()];
        let errors = contract::check(&roots, "evt.forge.comment.v1", &m.to_json());
        assert!(errors.is_empty(), "{errors:?}");
    }
    let restarted = scripted(
        &bus,
        forge(&rows).ok("repos/Owner/alpha/issues/comments/8", &rows[1].to_string()),
    );
    restarted.reconcile().await.unwrap();
    // Nor does an explicit read or a late webhook repeat one.
    read(&restarted, 12, Some("asked")).await.unwrap();
    let late = json!({"action":"created","issue":issue(12),"comment":rows[1]});
    delivery(&restarted, signed("issue_comment", late))
        .await
        .unwrap();
    assert_eq!(comments(&bus), both);
}

#[tokio::test(start_paused = true)]
async fn a_new_issue_has_its_comments_before_its_labels() {
    let (bus, _) = MemoryHub::scripted();
    let ingress = scripted(&bus, forge(&[comment(8, "first", EARLIER)]));
    ingress.reconcile().await.unwrap();
    let kinds = events(&bus).into_iter().map(|m| m.body["kind"].clone());
    assert_eq!(
        kinds.collect::<Vec<_>>(),
        ["issue-opened", "comment-created", "issue-labelled"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_comment_edited_while_down_is_published_again_once() {
    let (bus, _) = MemoryHub::scripted();
    let before = scripted(&bus, forge(&[comment(8, "one", EARLIER)]));
    before.reconcile().await.unwrap();
    let edited = comment(8, "two", LATER);
    for _ in 0..2 {
        let restarted = scripted(
            &bus,
            forge(std::slice::from_ref(&edited))
                .ok("repos/Owner/alpha/issues/comments/8", &edited.to_string()),
        );
        restarted.reconcile().await.unwrap();
        // The webhook of that same edit adds nothing.
        let hook = json!({"action":"edited","issue":issue(12),"comment":edited});
        delivery(&restarted, signed("issue_comment", hook))
            .await
            .unwrap();
        assert_eq!(
            comments(&bus),
            [
                json!(["comment-created", 8, "one"]),
                json!(["comment-edited", 8, "two"]),
            ]
        );
    }
}

/// The times of the forge are in whole seconds, so such an edit shows only in the text.
#[tokio::test(start_paused = true)]
async fn an_edit_in_the_second_of_the_creation_is_published_once() {
    let (bus, _) = MemoryHub::scripted();
    let mut told = vec![json!(["comment-created", 8, "one"])];
    // The last one is as the comment was made, and is an edit all the same.
    for text in ["one", "two", "three", "one"] {
        if told.last().unwrap()[2] != text {
            told.push(json!(["comment-edited", 8, text]));
        }
        let row = comment(8, text, EARLIER);
        for _ in 0..2 {
            let restarted = scripted(
                &bus,
                forge(std::slice::from_ref(&row))
                    .ok("repos/Owner/alpha/issues/comments/8", &row.to_string()),
            );
            restarted.reconcile().await.unwrap();
            assert_eq!(comments(&bus), told);
            if told.len() > 1 {
                // The webhook of that same edit adds nothing.
                let hook = json!({"action":"edited","issue":issue(12),"comment":row});
                delivery(&restarted, signed("issue_comment", hook))
                    .await
                    .unwrap();
                assert_eq!(comments(&bus), told);
            }
        }
    }
}

/// A start with this one comment on the issue.
async fn start_with(bus: &MemoryHub, row: Value) {
    scripted(bus, forge(&[row])).reconcile().await.unwrap();
}

/// The stored creation of the only comment.
fn creation(bus: &MemoryHub) -> Message {
    let mut found = events(bus).into_iter();
    found.find(|m| m.body["kind"] == "comment-created").unwrap()
}

/// The receipt of the creation as it was before #4633: its place alone.
async fn old_receipt(bus: &MemoryHub) {
    let made = creation(bus);
    let hub = bus.connect(ROLE);
    let name = format!("doc.forge.seen.{}", made.env.id);
    let doc = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(doc.value["seq"], made.place.seq);
    let place = json!(made.place.seq);
    hub.doc_update(&name, place, doc.revision).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_long_comment_is_edited_only_if_its_whole_text_differs() {
    // The first is cut by its length, the second by its escapes in the event.
    for text in ["a".repeat(300_000), "\u{1}".repeat(200_000)] {
        for old in [false, true] {
            let (bus, _) = MemoryHub::scripted();
            let mut row = comment(8, &text, EARLIER);
            start_with(&bus, row.clone()).await;
            if old {
                old_receipt(&bus).await;
            }
            // A longer name leaves less room for the text in the event.
            row["user"]["login"] = json!("person-with-more");
            start_with(&bus, row).await;
            assert_eq!(comments(&bus).len(), 1, "old {old}");
            // The event does not show the last byte, so an old receipt cannot tell.
            let mut other = text.clone();
            other.pop();
            other.push('b');
            if old {
                other.push('b');
            }
            for _ in 0..2 {
                start_with(&bus, comment(8, &other, EARLIER)).await;
                assert_eq!(comments(&bus).len(), 2, "old {old}");
            }
            assert_eq!(comments(&bus)[1][0], "comment-edited");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_edit_in_the_second_of_the_creation_is_found_after_the_event_is_gone() {
    let (bus, _) = MemoryHub::scripted();
    start_with(&bus, comment(8, "one", EARLIER)).await;
    bus.remove(&creation(&bus).place);
    start_with(&bus, comment(8, "one", EARLIER)).await;
    assert_eq!(comments(&bus), Vec::<Value>::new());
    for _ in 0..2 {
        start_with(&bus, comment(8, "two", EARLIER)).await;
        assert_eq!(comments(&bus), [json!(["comment-edited", 8, "two"])]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_creation_that_a_start_completes_keeps_the_digest_of_its_text() {
    let (bus, _) = MemoryHub::scripted();
    bus.cut("evt.forge.comment", 0);
    let stopped = scripted(&bus, forge(&[comment(8, "one", EARLIER)]));
    assert!(stopped.reconcile().await.is_err());
    drop(stopped);
    for _ in 0..2 {
        start_with(&bus, comment(8, "two", EARLIER)).await;
        assert_eq!(
            comments(&bus),
            [
                json!(["comment-created", 8, "one"]),
                json!(["comment-edited", 8, "two"]),
            ]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_comment_known_only_by_an_edit_gets_its_creation() {
    let (bus, _) = MemoryHub::scripted();
    let edited = comment(8, "two", LATER);
    let ingress = scripted(
        &bus,
        forge(std::slice::from_ref(&edited))
            .ok("repos/Owner/alpha/issues/comments/8", &edited.to_string()),
    );
    let hook = json!({"action":"edited","issue":issue(12),"comment":edited});
    delivery(&ingress, signed("issue_comment", hook))
        .await
        .unwrap();
    for _ in 0..2 {
        ingress.reconcile().await.unwrap();
        // Only the creation names the author.
        assert_eq!(
            comments(&bus),
            [
                json!(["comment-edited", 8, "two"]),
                json!(["comment-created", 8, "two"]),
            ]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_between_two_comments_is_completed_by_the_next_start() {
    let rows = [comment(8, "first", EARLIER), comment(9, "second", EARLIER)];
    for after in [0, 1] {
        let (bus, _) = MemoryHub::scripted();
        bus.cut("evt.forge.comment", after);
        let stopped = scripted(&bus, forge(&rows));
        assert!(stopped.reconcile().await.is_err());
        assert!(comments(&bus).len() < 2);
        drop(stopped);
        for _ in 0..2 {
            scripted(&bus, forge(&rows)).reconcile().await.unwrap();
            assert_eq!(
                comments(&bus),
                [
                    json!(["comment-created", 8, "first"]),
                    json!(["comment-created", 9, "second"]),
                ]
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_comments_of_an_open_pull_request_are_published_once() {
    let (bus, _) = MemoryHub::scripted();
    for _ in 0..2 {
        let rows = json!([comment(8, "first", EARLIER)]);
        let ingress = scripted(
            &bus,
            Scripted::new(API)
                .page(OPEN, r#"[{"number":40}]"#, 1, None)
                .ok(PR_ISSUE, r#"{"number":40,"pull_request":{},"comments":1}"#)
                .ok(PR, &pr().to_string())
                .page(PR_COMMENTS, &rows.to_string(), 1, None),
        );
        assert!(ingress.reconcile().await.unwrap().is_empty());
        assert_eq!(comments(&bus), [json!(["comment-created", 8, "first"])]);
    }
    let found = events(&bus).into_iter();
    let found = found.filter(|m| m.env.kind == "evt.forge.comment");
    let about = found.map(|m| m.env.about.unwrap()).collect::<Vec<_>>();
    assert_eq!((about[0].pr, about[0].issue), (Some(40), None));
}

#[tokio::test(start_paused = true)]
async fn an_unreadable_list_defers_the_item_at_the_start() {
    let (bus, _) = MemoryHub::scripted();
    let mut item = issue(12);
    item["comments"] = json!(1);
    let ingress = scripted(
        &bus,
        Scripted::new(API)
            .page(OPEN, r#"[{"number":12}]"#, 1, None)
            .ok(ISSUE, &item.to_string())
            .status(COMMENTS, 503),
    );
    let deferred = ingress.reconcile().await.unwrap();
    assert_eq!(deferred.iter().map(|(_, n)| *n).collect::<Vec<_>>(), [12]);
    assert!(bus.stored().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_reopened_issue_gets_the_comments_of_when_it_was_closed() {
    for readable in [true, false] {
        let (bus, _) = MemoryHub::scripted();
        let mut item = issue(12);
        item["comments"] = json!(1);
        let script = Scripted::new(API).ok(ISSUE, &item.to_string());
        let rows = json!([comment(8, "first", EARLIER)]).to_string();
        let script = if readable {
            script.page(COMMENTS, &rows, 1, None)
        } else {
            script.status(COMMENTS, 503)
        };
        let ingress = scripted(&bus, script);
        let hook = json!({"action":"reopened","issue":issue(12)});
        delivery(&ingress, signed("issues", hook)).await.unwrap();
        // The reopening is recorded in any case, and a read follows it.
        assert_eq!(events(&bus)[0].body["kind"], "issue-opened");
        assert_eq!(comments(&bus).len(), usize::from(readable));
        assert_eq!(ingress.deferred.items().len(), usize::from(!readable));
    }
}

#[tokio::test(start_paused = true)]
async fn a_reopening_brings_comments_only_when_they_are_subscribed() {
    let mut item = issue(12);
    item["comments"] = json!(1);
    let mut pull = pr();
    pull["comments"] = json!(1);
    for (header, key, row, path, list, subscription) in [
        ("issues", "issue", item, ISSUE, COMMENTS, "issue_comment"),
        (
            "pull_request",
            "pull_request",
            pull,
            PR,
            PR_COMMENTS,
            "pull_request_comment",
        ),
    ] {
        for subscribed in [true, false] {
            let (bus, _) = MemoryHub::scripted();
            let rows = json!([comment(8, "first", EARLIER)]).to_string();
            let script = Arc::new(
                Scripted::new(API)
                    .ok(path, &row.to_string())
                    .page(list, &rows, 1, None),
            );
            let mut ingress = fixture(Arc::new(bus.connect(ROLE)), provider(script.clone()));
            if !subscribed {
                let service = Arc::get_mut(&mut ingress).unwrap();
                service.subscriptions.retain(|s| s != subscription);
            }
            let mut hook = json!({"action":"reopened"});
            hook[key] = row.clone();
            delivery(&ingress, signed(header, hook)).await.unwrap();
            assert_eq!(comments(&bus).len(), usize::from(subscribed), "{header}");
            assert_eq!(script.calls().iter().any(|c| c == list), subscribed);
            assert!(ingress.deferred.items().is_empty());
        }
    }
}
