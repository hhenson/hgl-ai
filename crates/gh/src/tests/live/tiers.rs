use super::*;
use crate::forge::http::{Method, Reply};
use crate::testutil::forgejo::{Fixture, Hook};
use serde_json::json;

const MAIN: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const NEXT: &str = "cccccccccccccccccccccccccccccccccccccccc";
const LAST: &str = "dddddddddddddddddddddddddddddddddddddddd";
const LABELS: &str = "repos/hhenson/hgl-ai/issues/7/labels";
const TOPIC: &str = "topic";
const READY_AT: &str = "2026-11-29T18:30:01Z";
const LATER: &str = "2026-11-29T18:35:01Z";

fn batch(head: &str, comment_head: &str, author: &str, at: &str) -> Fixture {
    let fx = Fixture::new(&["hgl-ai"]);
    fx.api.set(|r| {
        r.main = MAIN.into();
        r.pull(7, head).branch = Some(TOPIC.into());
        r.issue(7).comments.push(
            json!({"id":1,"user":{"login":author},"created_at":at,"updated_at":at,
            "body":format!("[codex] Ready: hgl-ai#7 at {comment_head}")}),
        );
        for id in 1..=3 {
            r.labels.insert(id, format!("tier-{id}"));
        }
    });
    fx
}

fn comparison(head: &str, at: &str, path: &str, labels: &[&str]) -> Fixture {
    let fx = batch(head, head, "octo", at);
    fx.api.set(|r| {
        if labels.contains(&"TIER-1") {
            r.labels.insert(1, "TIER-1".into());
        }
        r.set_labels(7, labels);
        r.change_file(7, path, "", "added");
    });
    fx
}

fn writes(fx: &Fixture) -> Vec<(Method, String, Option<serde_json::Value>)> {
    fx.api
        .calls()
        .into_iter()
        .filter(|c| c.method != Method::Get)
        .map(|c| (c.method, c.path, c.body))
        .collect()
}

fn add(label: &str) -> (Method, String, Option<serde_json::Value>) {
    (Method::Post, LABELS.into(), Some(json!({"labels":[label]})))
}
fn remove_first() -> (Method, String, Option<serde_json::Value>) {
    (Method::Delete, format!("{LABELS}/1"), None)
}
fn no_tier_read(fx: &Fixture) {
    // The scan reads reviews, but tiering also fetches the individual pull.
    assert!(!fx.api.calls().iter().any(|c| c.path.ends_with("/pulls/7")));
    assert!(writes(fx).is_empty());
}
async fn run(fx: &Fixture, b: &Bus) -> crate::Result<()> {
    let options = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    fx.run(Box::pin(coord::run(
        &fx.gh,
        &fx.s,
        Some(b),
        &options,
        &mut Vec::new(),
    )))
    .await
}

#[tokio::test]
async fn ready_tiers_recompute_at_a_new_head_and_preserve_a_higher_tier() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let first = comparison(HEAD, READY_AT, "README.md", &["bug"]);
    first.api.state().issue(7).comments[0]["body"] =
        json!(format!("[codex] Ready: hgl-ai#7 at {}", &HEAD[..8]));
    run(&first, &b).await.unwrap();
    assert_eq!(writes(&first), [add("tier-1")]);
    let repeat = batch(HEAD, HEAD, "octo", READY_AT);
    run(&repeat, &b).await.unwrap();
    no_tier_read(&repeat);
    let waiting = batch(NEXT, HEAD, "octo", READY_AT);
    run(&waiting, &b).await.unwrap();
    no_tier_read(&waiting);
    let new = comparison(NEXT, LATER, "src/ordinary.rs", &["TIER-1", "bug"]);
    run(&new, &b).await.unwrap();
    assert_eq!(writes(&new), [add("tier-2"), remove_first()]);
    let low = comparison(LAST, LATER, "README.md", &["tier-2", "bug"]);
    run(&low, &b).await.unwrap();
    assert!(
        low.api
            .calls()
            .iter()
            .any(|c| c.url.contains(&format!("sha={LAST}&not={MAIN}")))
    );
    assert!(writes(&low).is_empty());
}

#[tokio::test]
async fn ready_tiers_use_registered_split_pr_task() {
    for (issue_label, expected) in [("bug", "tier-1"), ("risk-high", "tier-3")] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        register_pr_author(&b, "hgl-ai").await;
        let mut tree = b.trees().await.unwrap().pop().unwrap();
        b.tree_del(&tree.key()).await.unwrap();
        tree.task.issue = 53;
        tree.branch = Some(TOPIC.into());
        b.tree_put(&tree).await.unwrap();
        let fx = comparison(HEAD, READY_AT, "src/lib.rs", &[]);
        fx.api.state().set_labels(53, &[issue_label]);
        run(&fx, &b).await.unwrap();
        assert_eq!(writes(&fx), [add(expected)]);
    }
}

#[tokio::test]
async fn ready_tiers_refuse_a_moved_head_or_main_and_foreign_ready() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let foreign = batch(HEAD, HEAD, "outside", READY_AT);
    run(&foreign, &b).await.unwrap();
    no_tier_read(&foreign);
    for main_moved in [false, true] {
        let fx = comparison(HEAD, READY_AT, "README.md", &[]);
        fx.api.change_on_read("issues/7/timeline", 1, move |r| {
            if main_moved {
                r.commit(NEXT, MAIN);
                r.main = NEXT.into();
            } else {
                r.commit(NEXT, HEAD);
                r.pulls.get_mut(&7).unwrap().head = NEXT.into();
            }
        });
        run(&fx, &b).await.unwrap();
        assert!(
            fx.api
                .calls()
                .iter()
                .any(|c| c.path.ends_with("/pulls/7/files"))
        );
        assert!(writes(&fx).is_empty());
        assert!(b.state_get("coord.tiers").await.unwrap().is_none());
    }
}

#[tokio::test]
async fn ready_tiers_resume_after_add_and_preserve_risk_and_other_labels() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let initial = || comparison(HEAD, READY_AT, "README.md", &["tier-1", "risk-high", "bug"]);
    let first = initial();
    let s = &first.s;
    // Lose the reply after persistence, then resume on this same repository.
    first.api.on(
        Method::Post,
        LABELS,
        1,
        Hook::After(Box::new(|_| {
            Err(Error::Invalid(
                "transport failure with untrusted response text\nsecret=never-print".into(),
            ))
        })),
    );
    let err = run(&first, &b).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "hgl-ai#7: could not write the Ready review tier label"
    );
    assert_eq!(writes(&first), [add("tier-3")]);
    let saved = b.state_get("coord.tiers").await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&saved.value).unwrap(),
        json!({
            "7": {"head": HEAD, "at": READY_AT, "failure": {"reason": "label_write", "notified": true}},
        })
    );

    let denied = initial();
    denied.api.on(
        Method::Post,
        LABELS,
        1,
        Hook::Fail(Reply::new(403, "denied")),
    );
    assert!(run(&denied, &b).await.is_err());
    let ignored = initial();
    // A successful add lists the label but the next pull read still lacks it.
    for n in 1..=3 {
        ignored.api.on(
            Method::Post,
            LABELS,
            n,
            Hook::Fail(Reply::new(200, r#"[{"id":3,"name":"tier-3"}]"#)),
        );
    }
    assert!(matches!(
        run(&ignored, &b).await,
        Err(Error::ReadyTierWrite { .. })
    ));
    assert_eq!(writes(&ignored).len(), 3);
    assert_eq!(
        b.state_get("coord.tiers").await.unwrap().unwrap().revision,
        saved.revision
    );
    let notes = b
        .read_notes(std::slice::from_ref(&s.controller), 1, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    let note = &notes[0].note;
    assert_eq!(note.sender, s.coord_seat);
    assert_eq!(note.head.as_deref(), Some(HEAD));
    assert_eq!(note.issue, 7);
    assert!(
        note.body
            .contains("could not write the Ready review tier label")
    );
    assert!(!note.body.contains("secret=never-print"));

    run(&first, &b).await.unwrap();
    assert_eq!(writes(&first), [add("tier-3"), remove_first()]);
    let labels = first.api.set(|r| {
        r.issues[&7]
            .labels
            .iter()
            .map(|id| r.labels[id].clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(labels, ["risk-high", "bug", "tier-3"]);
    let applied = b.state_get("coord.tiers").await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&applied.value).unwrap(),
        json!({
            "7": {"head": HEAD, "at": READY_AT},
        })
    );
}

#[tokio::test]
async fn ready_tier_alerts_recover_before_and_after_publish() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let no_ready = batch(NEXT, HEAD, "octo", READY_AT);
    let s = &no_ready.s;
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    let stream = js.get_stream(hgl_ai_proto::STREAM_NOTES).await.unwrap();
    let mut config = stream.cached_info().config.clone();
    config.duplicate_window = Duration::from_millis(100);
    js.update_stream(&config).await.unwrap();
    let pending = json!({"head": HEAD, "at": READY_AT, "failure": {"reason": "label_write", "notified": false}});
    let record = json!({"7": pending, "8": pending, "9": {"head": HEAD, "at": READY_AT}});
    let revision = b
        .state_update("coord.tiers", &record.to_string(), 0)
        .await
        .unwrap();
    // Stop after saving both failures and publishing #8's alert, before marking it sent.
    let mut note = Note::new(
        s.coord_seat.clone(),
        s.controller.clone(),
        Kind::Note,
        "prior alert",
    );
    note.repo = Some("hgl-ai".into());
    note.issue = 8;
    note.head = Some(HEAD.into());
    b.send_with_id(&note, &format!("coord-tier/{revision}/8"))
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(250)).await;
    let restarted = Bus::connect_url(&h.url, None).await.unwrap();
    run(&no_ready, &restarted).await.unwrap();
    let notes = restarted
        .read_notes(std::slice::from_ref(&s.controller), 1, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(
        notes.iter().map(|n| n.note.issue).collect::<Vec<_>>(),
        [8, 7]
    );
    assert_eq!(
        restarted
            .state_get("coord.tiers")
            .await
            .unwrap()
            .unwrap()
            .value,
        "{}"
    );
    assert!(writes(&no_ready).is_empty());
}

#[tokio::test]
async fn ready_tiers_serialize_two_coordinator_runs() {
    let Some(h) = hub() else { return };
    let (b, other_bus) = (bus(&h).await, bus(&h).await);
    let first = comparison(HEAD, READY_AT, "README.md", &[]);
    let (arrived, read) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    first
        .api
        .on(Method::Get, "pulls/7/files", 1, Hook::Hold(arrived, wait));
    let second = batch(HEAD, HEAD, "octo", READY_AT);
    let one = run(&first, &b);
    tokio::pin!(one);
    tokio::select! {
        result = &mut one => panic!("missed comparison hold: {result:?}"),
        result = read => result.unwrap(),
    }
    run(&second, &other_bus).await.unwrap();
    resume.send(()).unwrap();
    one.await.unwrap();
    assert_eq!(writes(&first), [add("tier-1")]);
    no_tier_read(&second);
}
