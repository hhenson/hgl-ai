//! Real JetStream retention and progress, scripted PR reads and observation times.
use super::*;
use crate::coord::operator::{self, OperatorInbox};
use crate::forge::http::{Method, Reply};
use crate::land::queue::History;
use crate::testutil::forgejo::{Fixture, Hook};
use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_owner::event::status_subject;
use hgl_ai_proto::{parse_stamp, utc_stamp};
use serde_json::json;

fn start() -> DateTime<Utc> {
    parse_stamp("20250101T000000Z").unwrap()
}

fn control(repo: &str, body: &str) -> Note {
    let mut note = Note::new(
        settings().controller,
        Seat::new("operator").unwrap(),
        Kind::Note,
        body,
    );
    note.repo = Some(repo.into());
    note.issue = 7;
    note.created_at = utc_stamp(start());
    note
}

fn ask(repo: &str) -> Note {
    control(repo, &format!("Land: {repo}#7 head {HEAD}"))
}

fn current() -> Fixture {
    let fx = Fixture::new(&["alpha", "beta"]);
    for name in ["alpha", "beta"] {
        fx.api.repo(&fx.s.full(name)).pull(7, HEAD);
    }
    fx
}

async fn check(bus: &Bus, fx: &Fixture, now: DateTime<Utc>) -> crate::Result<()> {
    check_with(bus, fx, now, &mut History::default()).await
}

async fn check_with(
    bus: &Bus,
    fx: &Fixture,
    now: DateTime<Utc>,
    history: &mut History,
) -> crate::Result<()> {
    fx.run(operator::check(
        bus,
        &fx.s,
        Some(&[]),
        history,
        || now,
        |repo| crate::forge::for_repo(&fx.gh, &fx.s, repo).map_err(Box::new),
    ))
    .await
}

async fn snapshot(bus: &Bus) -> OperatorInbox {
    serde_json::from_str(&bus.state_get(operator::KEY).await.unwrap().unwrap().value).unwrap()
}

fn expire(h: &Hub, seq: u64) {
    let reply = js_api(
        &h.url,
        "$JS.API.STREAM.PURGE.HGL_NOTES",
        &json!({"seq":seq+1}).to_string(),
    );
    assert!(reply.contains("\"success\":true"), "{reply}");
}

#[tokio::test]
async fn notify_replays_from_the_original_ask_after_publish_before_save() {
    for corrupt in [false, true] {
        restart_after_publication(corrupt).await;
    }
}

async fn restart_after_publication(corrupt: bool) {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let first = bus.send(&ask("alpha")).await.unwrap().seq;
    check(&bus, &current(), start() + TimeDelta::minutes(21))
        .await
        .unwrap();
    let sent = bus
        .owner_event_last(&status_subject())
        .await
        .unwrap()
        .unwrap();
    let mut saved = snapshot(&bus).await;
    assert!(saved.open[0].alerted);
    // Recreate the durable observation just before the final CAS.
    saved.open[0].alerted = false;
    bus.state_put(operator::KEY, &serde_json::to_string(&saved).unwrap())
        .await
        .unwrap();
    if corrupt {
        // Recovery must retain the earlier observation's replay boundary
        // and replace the bad revision by CAS.
        let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
        let kv = js.get_key_value(hgl_ai_proto::KV_STATE).await.unwrap();
        kv.put(operator::KEY, vec![0xff].into()).await.unwrap();
    }
    let mut duplicate = ask("alpha");
    duplicate.created_at = utc_stamp(sent.time + TimeDelta::minutes(9));
    bus.send_with_id(&duplicate, "duplicate").await.unwrap();
    expire(&h, first);
    let fx = current();
    assert_eq!(
        land::queue::history(&bus, &fx.s).await.unwrap()[0].seq,
        first
    );
    let now = sent.time + TimeDelta::minutes(30);
    check(&bus, &fx, now).await.unwrap();
    check(&bus, &fx, now).await.unwrap();
    let saved = snapshot(&bus).await;
    assert_eq!(saved.open[0].seq, first);
    assert_eq!(saved.open[0].asked_at, start());
    assert!(saved.open[0].alerted);
    assert!(fx.api.calls().is_empty(), "recovery needs no new PR read");
    assert_eq!(
        bus.owner_event_last(&status_subject())
            .await
            .unwrap()
            .unwrap()
            .seq,
        sent.seq
    );
}

#[tokio::test]
async fn retained_controls_separate_reissued_asks_from_old_pages() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    bus.send(&ask("alpha")).await.unwrap();
    let last = bus.send(&ask("beta")).await.unwrap().seq;
    let now = start() + TimeDelta::minutes(21);
    check(&bus, &current(), now).await.unwrap();
    // Exercise both the saved flag and an alert published before its flag was saved.
    let mut saved = snapshot(&bus).await;
    assert!(saved.open.iter().all(|a| a.alerted));
    saved.open[1].alerted = false;
    bus.state_put(operator::KEY, &serde_json::to_string(&saved).unwrap())
        .await
        .unwrap();
    bus.send(&control("alpha", "Land update: alpha#7 withdrawn"))
        .await
        .unwrap();
    bus.send(&control(
        "beta",
        &format!("Land: beta#7 head {}", "b".repeat(40)),
    ))
    .await
    .unwrap();
    let a = bus
        .send_with_id(&ask("alpha"), "reissue-a")
        .await
        .unwrap()
        .seq;
    let b = bus
        .send_with_id(&ask("beta"), "reissue-b")
        .await
        .unwrap()
        .seq;
    expire(&h, last);
    check(&bus, &current(), now).await.unwrap();
    let saved = snapshot(&bus).await;
    assert_eq!(saved.open.iter().map(|a| a.seq).collect::<Vec<_>>(), [a, b]);
    assert!(saved.open.iter().all(|a| a.alerted));
    assert_eq!(
        hgl_ai_owner::statuses(&bus, DateTime::UNIX_EPOCH, 10)
            .await
            .unwrap()
            .len(),
        4
    );
}

#[tokio::test]
async fn withdrawal_of_an_expired_original_still_clears_its_duplicate() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let first = bus.send(&ask("alpha")).await.unwrap().seq;
    check(&bus, &current(), start()).await.unwrap();
    let mut duplicate = ask("alpha");
    duplicate.body.push_str("\nnew evidence");
    bus.send_with_id(&duplicate, "duplicate").await.unwrap();
    check(&bus, &current(), start()).await.unwrap();
    expire(&h, first);
    let fx = current();
    let pending = land::queue::history(&bus, &fx.s).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].seq, first);
    assert_eq!(pending[0].body, duplicate.body);
    check(&bus, &fx, start()).await.unwrap();
    assert_eq!(snapshot(&bus).await.open[0].seq, first);
    bus.send(&control(
        "alpha",
        &format!("Land update: alpha#7 Land ask {first} is withdrawn."),
    ))
    .await
    .unwrap();
    assert!(land::queue::history(&bus, &fx.s).await.unwrap().is_empty());
    for _ in 0..2 {
        check(&bus, &current(), start() + TimeDelta::minutes(21))
            .await
            .unwrap();
        assert!(snapshot(&bus).await.open.is_empty());
        assert!(land::queue::history(&bus, &fx.s).await.unwrap().is_empty());
    }
    assert!(
        bus.owner_event_last(&status_subject())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn failed_checkpoint_cannot_extend_the_next_round_across_expiry() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let fx = current();
    let mut history = History::default();
    bus.send(&ask("alpha")).await.unwrap();
    check_with(&bus, &fx, start(), &mut history).await.unwrap();
    let saved = bus.state_get(operator::KEY).await.unwrap().unwrap();
    let lost = bus.send_with_id(&ask("alpha"), "second").await.unwrap().seq;
    let pause = bus.pause_write_fixture(operator::KEY, 0);
    let (result, ()) = tokio::join!(check_with(&bus, &fx, start(), &mut history), async {
        pause.wait().await;
        bus.state_put(operator::KEY, &saved.value).await.unwrap();
        pause.wait().await;
    });
    assert!(matches!(
        result,
        Err(crate::Error::Bus(hgl_ai_bus::BusError::Conflict { .. }))
    ));
    let fresh = bus.send_with_id(&ask("alpha"), "third").await.unwrap().seq;
    expire(&h, lost);
    assert_eq!(
        land::queue::history(&bus, &fx.s).await.unwrap()[0].seq,
        fresh
    );
    bus.send(&control(
        "alpha",
        &format!("Land update: alpha#7 Land ask {fresh} withdrawn"),
    ))
    .await
    .unwrap();
    check_with(&bus, &fx, start(), &mut history).await.unwrap();
    assert!(snapshot(&bus).await.open.is_empty());
}

#[tokio::test]
async fn unread_retention_gap_starts_a_new_identity_warm_or_cold() {
    for (restart, interior) in [(false, false), (true, false), (false, true), (true, true)] {
        let Some(h) = hub() else { return };
        let bus = bus(&h).await;
        let fx = current();
        let mut history = History::default();
        let now = start() + TimeDelta::minutes(21);
        bus.send(&ask("alpha")).await.unwrap();
        check_with(&bus, &fx, now, &mut history).await.unwrap();
        assert!(snapshot(&bus).await.open[0].alerted);
        let lost = bus
            .send(&control("alpha", "Land update: alpha#7 withdrawn"))
            .await
            .unwrap()
            .seq;
        let new = bus
            .send_with_id(&ask("alpha"), "reissued")
            .await
            .unwrap()
            .seq;
        if interior {
            let reply = js_api(
                &h.url,
                "$JS.API.STREAM.MSG.DELETE.HGL_NOTES",
                &json!({"seq": lost}).to_string(),
            );
            assert!(reply.contains("\"success\":true"), "{reply}");
        } else {
            expire(&h, lost);
        }
        if restart {
            history = History::default();
        }
        assert_eq!(land::queue::history(&bus, &fx.s).await.unwrap()[0].seq, new);
        check_with(&bus, &fx, now, &mut history).await.unwrap();
        let saved = snapshot(&bus).await;
        assert_eq!(saved.open[0].seq, new);
        assert!(saved.open[0].alerted);
        assert_eq!(
            hgl_ai_owner::statuses(&bus, DateTime::UNIX_EPOCH, 10)
                .await
                .unwrap()
                .len(),
            2
        );
    }
}

#[tokio::test]
async fn progress_and_withdrawals_during_exact_reads_prevent_publication() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let mut inbox = bus.inbox(&Seat::new("operator").unwrap()).await.unwrap();
    let seq = bus.send(&ask("alpha")).await.unwrap().seq;
    let delivery = inbox.fetch(1, Duration::ZERO).await.unwrap().remove(0);
    let fx = current();
    fx.api.on(
        Method::Get,
        "pulls/7",
        1,
        Hook::BeforeAsync(Box::pin(async move {
            delivery.ack().await.unwrap();
        })),
    );
    let now = start() + TimeDelta::minutes(21);
    check(&bus, &fx, now).await.unwrap();
    let saved = snapshot(&bus).await;
    assert_eq!(saved.ack_floor, seq);
    assert!(saved.open[0].acknowledged);
    bus.send(&ask("beta")).await.unwrap();
    let other = Bus::connect_url(&h.url, None).await.unwrap();
    fx.api.on(
        Method::Get,
        &format!("repos/{}/pulls/7", fx.s.full("beta")),
        1,
        Hook::BeforeAsync(Box::pin(async move {
            other
                .send(&control("beta", "Land update: beta#7 withdrawn"))
                .await
                .unwrap();
        })),
    );
    check(&bus, &fx, now).await.unwrap();
    let saved = snapshot(&bus).await;
    assert_eq!(saved.open.len(), 1);
    assert!(saved.resolved.is_empty());
    assert!(
        bus.owner_event_last(&status_subject())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn snapshot_repair_never_reaches_across_a_deletion() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    bus.send(&ask("alpha")).await.unwrap();
    check(&bus, &current(), start()).await.unwrap();
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    let kv = js.get_key_value(hgl_ai_proto::KV_STATE).await.unwrap();
    kv.delete(operator::KEY).await.unwrap();
    let rev = kv.put(operator::KEY, vec![0xff].into()).await.unwrap();
    let (prior, repair) = OperatorInbox::load(&bus).await.unwrap();
    assert!(prior.is_none());
    assert_eq!(repair, rev);
}

#[tokio::test]
async fn invalid_bytes_are_replaced_and_one_bad_pr_does_not_block_another_repo() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    let kv = js.get_key_value(hgl_ai_proto::KV_STATE).await.unwrap();
    let rev = kv.put(operator::KEY, vec![0xff].into()).await.unwrap();
    assert!(bus.state_get(operator::KEY).await.is_err());
    bus.send(&ask("alpha")).await.unwrap();
    bus.send(&ask("beta")).await.unwrap();
    let fx = current();
    fx.api
        .on(Method::Get, "pulls/7", 1, Hook::Fail(Reply::new(502, "{}")));
    let now = start() + TimeDelta::minutes(21);
    let error = check(&bus, &fx, now).await.unwrap_err();
    assert_eq!(error.to_string(), "reading alpha#7 for the open Land asks");
    assert!(
        bus.state_get(operator::KEY)
            .await
            .unwrap()
            .unwrap()
            .revision
            > rev
    );
    let saved = snapshot(&bus).await;
    assert_eq!(saved.open.len(), 2);
    assert!(!saved.open[0].alerted && saved.open[1].alerted);
    assert!(saved.resolved.is_empty());
    check(&bus, &current(), now).await.unwrap();
    assert!(snapshot(&bus).await.open.iter().all(|a| a.alerted));
}

#[tokio::test]
async fn once_keeps_the_land_read_error_when_delivery_also_fails() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let fx = Fixture::new(&["alpha"]);
    let s = &fx.s;
    fx.api.set(|r| {
        for n in [11, 12] {
            let head = if n == 11 { "1" } else { "2" }.repeat(40);
            r.pull(n, &head);
            r.issue(n).comments.push(json!({"user":{"login":"octo"}, "id":n,
                "created_at":"2026-01-01T00:00:00Z", "body":format!("[codex] Ready: alpha#{n} at {head}")}));
            r.statuses.insert(head, vec![json!({"id":n,"context":"build","status":"failure"})]);
        }
    });
    // No conflict fetch. The omitted ask requires an exact read.
    fx.api.on(
        Method::Get,
        "branches/main",
        1,
        Hook::Fail(Reply::new(404, "{}")),
    );
    fx.api
        .on(Method::Get, "pulls/7", 1, Hook::Fail(Reply::new(502, "{}")));
    bus.state_put(state::KEY_PRS, &fixture("coord-prev.prs"))
        .await
        .unwrap();
    bus.send(&ask("alpha")).await.unwrap();
    refuse_delivery(&h);
    let opts = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    // A thread-local subscriber lets another test register a shared callsite
    // with no interest. Register globally, but record only this runtime thread.
    thread_local! {
        static WARNINGS: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    struct Capture(std::thread::ThreadId);
    impl std::io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.0 == std::thread::current().id() {
                WARNINGS.with_borrow_mut(|log| log.extend_from_slice(bytes));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let thread = std::thread::current().id();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .without_time()
        .with_writer(move || Capture(thread))
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    tracing::callsite::rebuild_interest_cache();
    let result = fx
        .run(Box::pin(coord::run_with_hook(
            &fx.gh,
            s,
            Some(&bus),
            &opts,
            &mut Vec::new(),
            &(),
            || async { panic!("a failed publish must stop the one-shot round before the train") },
        )))
        .await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "reading alpha#7 for the open Land asks"
    );
    let warnings = String::from_utf8(WARNINGS.take()).unwrap();
    assert!(
        warnings.lines().any(|l| {
            l.contains("later coordinator failure") && l.contains(&s.controller.subject())
        }),
        "{warnings}"
    );
    let table = Table::parse(&bus.state_get(state::KEY_PRS).await.unwrap().unwrap().value);
    assert_eq!(table.rows.len(), 2);
    let queued = bus.state_get(coord::KEY_UNSENT).await.unwrap().unwrap();
    let queued: Vec<Note> = serde_json::from_str(&queued.value).unwrap();
    assert_eq!(
        queued
            .iter()
            .filter(|n| n.issue != 0)
            .map(|n| n.issue)
            .collect::<Vec<_>>(),
        [11, 12]
    );
    assert!(bus.state_get(state::KEY_HOLD).await.unwrap().is_none());
}

pub(super) fn refuse_delivery(h: &Hub) {
    // Preserve the operator stream reads but reject controller alert delivery.
    let info = js_api(&h.url, "$JS.API.STREAM.INFO.HGL_NOTES", "");
    let mut config = serde_json::from_str::<serde_json::Value>(&info).unwrap()["config"].clone();
    config["subjects"] = json!([
        Seat::new("operator").unwrap().subject(),
        Seat::broadcast().subject()
    ]);
    let reply = js_api(
        &h.url,
        "$JS.API.STREAM.UPDATE.HGL_NOTES",
        &config.to_string(),
    );
    assert!(!reply.contains("\"error\""), "{reply}");
}
