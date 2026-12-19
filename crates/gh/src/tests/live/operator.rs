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
        // Recovery must use the status stream and replace the bad revision by CAS.
        let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
        let kv = js.get_key_value(hgl_ai_proto::KV_STATE).await.unwrap();
        kv.put(operator::KEY, vec![0xff].into()).await.unwrap();
    }
    let mut duplicate = ask("alpha");
    duplicate.created_at = utc_stamp(sent.time + TimeDelta::minutes(9));
    bus.send_with_id(&duplicate, "duplicate").await.unwrap();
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
    bus.send(&ask("beta")).await.unwrap();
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
async fn the_first_retained_copy_has_its_own_sequence_age_and_page() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let fx = current();
    let mut history = History::default();
    let filler = control("alpha", "Unrelated note");
    for i in 1..10 {
        bus.send_with_id(&filler, &format!("other-{i}"))
            .await
            .unwrap();
    }
    let first = bus.send(&ask("alpha")).await.unwrap().seq;
    assert_eq!(first, 10);
    check_with(&bus, &fx, start() + TimeDelta::minutes(21), &mut history)
        .await
        .unwrap();
    assert!(snapshot(&bus).await.open[0].alerted);

    for i in 11..15 {
        bus.send_with_id(&filler, &format!("other-{i}"))
            .await
            .unwrap();
    }
    let asked = start() + TimeDelta::minutes(30);
    let mut copy = ask("alpha");
    copy.created_at = utc_stamp(asked);
    let next = bus.send_with_id(&copy, "duplicate").await.unwrap().seq;
    assert_eq!(next, 15);
    check_with(&bus, &fx, asked, &mut history).await.unwrap();
    assert_eq!(snapshot(&bus).await.open[0].seq, first);
    expire(&h, first);

    let now = asked + TimeDelta::minutes(21);
    let asks = land::queue::history(&bus, &fx.s).await.unwrap();
    let pending = fx
        .run(land::queue::reconcile_pending(&bus, asks, now, |repo| {
            crate::forge::for_repo(&fx.gh, &fx.s, repo).map_err(Box::new)
        }))
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].seq, next);
    assert_eq!(pending[0].asked_at, copy.created_at);

    for cache in [&mut history, &mut History::default()] {
        check_with(&bus, &fx, now, cache).await.unwrap();
        let saved = snapshot(&bus).await;
        assert_eq!(saved.open.len(), 1);
        assert_eq!(saved.open[0].seq, next);
        assert_eq!(saved.open[0].asked_at, asked);
        assert!(!saved.open[0].acknowledged && saved.open[0].alerted);
    }
    let mut after = 0;
    for seq in [first, next] {
        let msg = bus
            .owner_event_next(&status_subject(), after)
            .await
            .unwrap()
            .unwrap();
        let page: hgl_ai_owner::event::OperatorAlert =
            serde_json::from_slice(&msg.payload).unwrap();
        assert_eq!(page.operator_silent.seq, seq);
        after = msg.seq;
    }
    assert!(
        bus.owner_event_next(&status_subject(), after)
            .await
            .unwrap()
            .is_none()
    );
}

async fn advance_tail_during_exact_read(h: &Hub, fx: &Fixture) {
    // Only the refresh after the exact PR read has a new page to read.
    let other = Bus::connect_url(&h.url, None).await.unwrap();
    fx.api.on(
        Method::Get,
        "pulls/7",
        1,
        Hook::BeforeAsync(Box::pin(async move {
            other
                .send(&control("alpha", "Unrelated note"))
                .await
                .unwrap();
        })),
    );
}

#[tokio::test]
async fn withdrawal_beyond_the_sampled_tail_prevents_paging() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let fx = current();
    let mut history = History::default();
    let seq = bus.send(&ask("alpha")).await.unwrap().seq;
    check_with(&bus, &fx, start(), &mut history).await.unwrap();
    advance_tail_during_exact_read(&h, &fx).await;
    let other = Bus::connect_url(&h.url, None).await.unwrap();
    history.before_read = Some(Box::pin(async move {
        let body = format!("Land update: alpha#7 Land ask {seq} withdrawn");
        other.send(&control("alpha", &body)).await.unwrap();
    }));
    check_with(&bus, &fx, start() + TimeDelta::minutes(21), &mut history)
        .await
        .unwrap();
    assert!(
        bus.owner_event_last(&status_subject())
            .await
            .unwrap()
            .is_none()
    );
    assert!(snapshot(&bus).await.open.is_empty());
}

#[tokio::test]
async fn reused_sequence_in_a_new_stream_has_its_own_projection_and_page() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let fx = current();
    let now = start() + TimeDelta::minutes(31);
    let mut history = History::default();
    let mut first = None;
    for replace in [false, true] {
        if replace {
            let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
            let stream = js.get_stream(hgl_ai_proto::STREAM_NOTES).await.unwrap();
            js.delete_stream(hgl_ai_proto::STREAM_NOTES).await.unwrap();
            js.create_stream(stream.cached_info().config.clone())
                .await
                .unwrap();
        }
        let seq = bus.send(&ask("alpha")).await.unwrap().seq;
        let (stream, _) = bus.notes_tail().await.unwrap();
        check_with(&bus, &fx, now, &mut history).await.unwrap();
        let saved = snapshot(&bus).await;
        assert_eq!(saved.stream, stream);
        assert_eq!(saved.open[0].seq, seq);
        assert!(saved.open[0].alerted);
        let page = bus
            .owner_event_last(&status_subject())
            .await
            .unwrap()
            .unwrap();
        check(&bus, &fx, now).await.unwrap();
        assert_eq!(
            bus.owner_event_last(&status_subject())
                .await
                .unwrap()
                .unwrap()
                .seq,
            page.seq
        );
        let pending = land::queue::at(land::queue::history(&bus, &fx.s).await.unwrap(), now);
        assert_eq!(pending[0].seq, seq);
        assert_eq!(json!(&pending[0])["stream"], stream);
        let identity = format!("ask seq {seq}, stream {stream}");
        assert!(pending[0].line().contains(&identity));
        assert!(
            land::queue::status_warning(&pending)
                .unwrap()
                .contains(&identity)
        );
        if let Some((old, original, alert)) = first {
            assert_ne!(stream, old);
            assert_eq!(seq, original);
            assert_ne!(page.seq, alert);
        }
        first = Some((stream, seq, page.seq));
    }
}

#[tokio::test]
async fn replacing_the_notes_stream_during_final_refresh_prevents_paging() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let fx = current();
    let mut history = History::default();
    bus.send(&ask("alpha")).await.unwrap();
    check_with(&bus, &fx, start(), &mut history).await.unwrap();
    let old = snapshot(&bus).await.stream;
    advance_tail_during_exact_read(&h, &fx).await;
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    history.before_read = Some(Box::pin(async move {
        let stream = js.get_stream(hgl_ai_proto::STREAM_NOTES).await.unwrap();
        js.delete_stream(hgl_ai_proto::STREAM_NOTES).await.unwrap();
        js.create_stream(stream.cached_info().config.clone())
            .await
            .unwrap();
    }));
    let now = start() + TimeDelta::minutes(21);
    let result = check_with(&bus, &fx, now, &mut history).await;
    assert!(
        bus.owner_event_last(&status_subject())
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(result, Err(crate::Error::Invalid(_))));

    check_with(&bus, &fx, now, &mut history).await.unwrap();
    let saved = snapshot(&bus).await;
    assert_ne!(saved.stream, old);
    assert!(saved.open.is_empty());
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

#[tokio::test]
async fn a_duplicate_land_ask_keeps_its_sol_approval() {
    use crate::gate::policy::SolApproval;
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let fx = current();
    let key = SolApproval::key("alpha", 7);
    let original = SolApproval {
        main: "a".repeat(40),
        head: HEAD.into(),
        reviewer: "r2".into(),
        model: "gpt-6.2-sol".into(),
    };
    SolApproval::record(&b, "alpha", 7, 0, Some(original))
        .await
        .unwrap();
    let before = b.state_get(&key).await.unwrap().unwrap();
    b.send(&ask("alpha")).await.unwrap();
    let open = crate::land::queue::history(&b, &fx.s).await.unwrap();
    let forge = crate::forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
    fx.run(crate::land::check::record_ask_review(
        &forge,
        &fx.s,
        &b,
        &open[0],
        Some(&"a".repeat(40)),
    ))
    .await
    .unwrap();
    let after = b.state_get(&key).await.unwrap().unwrap();
    assert_eq!(after.value, before.value);
    assert_eq!(after.revision, before.revision);

    // A second duplicate captured M1, but M2 won and published its new
    // citations before the duplicate read the open queue.
    let mut replacement: SolApproval = serde_json::from_str(&after.value).unwrap();
    replacement.main = "b".repeat(40);
    SolApproval::record(&b, "alpha", 7, after.revision, Some(replacement))
        .await
        .unwrap();
    let mut newest = ask("alpha");
    newest.body.push_str("\nBuilds: 123abc");
    b.send(&newest).await.unwrap();
    let result = fx
        .run(land::check::record_ask_review_at(
            &forge,
            &fx.s,
            &b,
            &open[0],
            Some(&"a".repeat(40)),
            Some(after),
        ))
        .await;
    assert!(result.unwrap_err().to_string().contains("approval changed"));
    let queued = land::queue::history(&b, &fx.s).await.unwrap();
    assert_eq!(queued[0].body, newest.body);
}

/// The controller turn's Land ask guard, as the bridge runs it, over the fixture forge.
struct LandGuard {
    s: crate::Settings,
    gh: crate::testutil::forgejo::NoGh,
    bus: std::sync::Arc<Bus>,
}

impl hgl_ai_roles::LandCheck for LandGuard {
    fn check<'a>(&'a self, note: &'a Note) -> futures::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let parsed = land::citations::from_note(note, &self.s.controller)
                .map_err(|e| e.to_string())?
                .expect("a Land ask");
            land::citations::check_builds_line(&self.s, &parsed).map_err(|e| e.to_string())?;
            let forge = crate::forge::for_repo(&self.gh, &self.s, &parsed.ask.repo)
                .map_err(|e| e.to_string())?;
            land::citations::guard_ask(&forge, &self.s, &self.bus, &parsed)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// A controller turn behind the bridge endpoint. With `lose_reply`, its first
/// publication never answers, as a bridge that stops after the hub stored the note.
struct ControllerTurn {
    bus: std::sync::Arc<Bus>,
    controller: Seat,
    guard: std::sync::Arc<LandGuard>,
    lose_reply: std::sync::atomic::AtomicBool,
    published: tokio::sync::Notify,
}

impl hgl_ai_bridge::note_send::Handler for ControllerTurn {
    fn send<'a>(
        &'a self,
        draft: hgl_ai_bridge::note_send::Draft,
    ) -> futures::future::BoxFuture<'a, Result<hgl_ai_bridge::note_send::Sent, String>> {
        Box::pin(async move {
            let sent = hgl_ai_roles::publish_land_fixture(
                &self.bus,
                self.controller.clone(),
                ("claude", "claude-opus-5-5", "claude"),
                self.guard.clone(),
                draft,
            )
            .await;
            if self
                .lose_reply
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                self.published.notify_one();
                std::future::pending::<()>().await;
            }
            sent
        })
    }
}

/// hgl-ai#2275: an eligible Land ask sent through the bridge endpoint passes the real
/// guard, with its full Land check, and is retained. A reply lost after publication
/// reads as an unknown outcome, never a refusal. The same body sent again passes the
/// guard again; the hub may keep a second copy, and the open queue keeps the one ask
/// at its first sequence.
#[tokio::test]
async fn an_eligible_land_ask_survives_a_lost_reply_and_a_same_body_retry() {
    use crate::gate::policy::SolApproval;
    use crate::testutil::forgejo::git::Repos;
    use hgl_ai_bridge::note_send::{Draft, Endpoint, submit};
    let (hub, b) = review_hub().await;
    review_host(&b, &[("r1", "reviewer", "gpt", "gpt-6.2-sol")]).await;
    let git = Repos::new();
    let head = git.head(7);
    let remote = super::git_http::GitHttp::start(git.forge.clone()).await;
    let mut fx = Fixture::with_clone_url("alpha", &remote.url);
    authorize_review_hub(&hub, &b, &mut fx.s);
    fx.api.set(|r| {
        r.main = git.base.clone();
        r.pull(7, &head);
        r.change_file(7, "src/lib.rs", "", "new line");
        r.set_labels(980, &["complexity:standard"]);
    });
    crate::authors::record(&b, "alpha", 7, [980], [hgl_ai_proto::Family::Gpt])
        .await
        .unwrap();
    let mut body = crate::testutil::json("receipt.json");
    body["head"] = head.clone().into();
    body["main"] = git.base.clone().into();
    body["family"] = "gpt".into();
    body["model"] = "gpt-6.2-sol".into();
    let mut receipt = Note::new(
        Seat::new("r1").unwrap(),
        fx.s.controller.clone(),
        Kind::Receipt,
        body.to_string(),
    );
    receipt.repo = Some("alpha".into());
    receipt.issue = 7;
    receipt.head = Some(head.clone());
    receipt.receipt_identity = Some((
        hgl_ai_proto::Role::Reviewer,
        "gpt".into(),
        "gpt-6.2-sol".into(),
    ));
    assign_review(&b, &fx.s, &mut receipt).await;
    b.send(&receipt).await.unwrap();

    let bus = std::sync::Arc::new(b);
    let guard = std::sync::Arc::new(LandGuard {
        s: fx.s.clone(),
        gh: fx.gh.clone(),
        bus: bus.clone(),
    });
    let turn = |lose_reply: bool| ControllerTurn {
        bus: bus.clone(),
        controller: fx.s.controller.clone(),
        guard: guard.clone(),
        lose_reply: lose_reply.into(),
        published: tokio::sync::Notify::new(),
    };
    let draft: Draft = serde_json::from_value(json!({
        "kind": "note", "to": "operator", "repo": "alpha", "issue": 7, "head": head,
        "body": format!("Land: alpha#7 head {head}\n"),
    }))
    .unwrap();
    fx.run(async {
        // The reply is lost after the hub stored the ask.
        let lost = turn(true);
        let endpoint = Endpoint::bind().await.unwrap();
        let (_stop, rx) = tokio::sync::watch::channel(false);
        let mut server = Box::pin(endpoint.serve(rx, &lost));
        let address = endpoint.address();
        let request = submit(&address, endpoint.token(), draft.clone());
        tokio::pin!(request);
        tokio::select! {
            _ = lost.published.notified() => {}
            result = &mut request => panic!("answered before publication: {result:?}"),
            () = &mut server => panic!("the endpoint stopped"),
        }
        drop(server);
        let error = request.await.unwrap_err();
        assert!(error.contains("outcome unknown"), "{error}");
        assert!(error.contains("hgl-ai land pending"), "{error}");
        let pending = land::queue::history(&bus, &fx.s).await.unwrap();
        assert_eq!(pending.len(), 1, "{pending:?}");
        let first = pending[0].clone();
        assert_eq!((first.pr, first.head.as_str()), (7, head.as_str()));
        let approval = bus
            .state_get(&SolApproval::key("alpha", 7))
            .await
            .unwrap()
            .unwrap();
        // The clean Sol receipt made the guard run the full Land check, which passed.
        let saved: Option<SolApproval> = serde_json::from_str(&approval.value).unwrap();
        let saved = saved.expect("the full check saved its Sol approval");
        assert_eq!(
            (saved.head.as_str(), saved.main.as_str()),
            (head.as_str(), git.base.as_str())
        );

        // The same body, resubmitted after checking, passes the real guard again.
        let retry = turn(false);
        let endpoint = Endpoint::bind().await.unwrap();
        let (stop, rx) = tokio::sync::watch::channel(false);
        let client = async {
            let sent = submit(&endpoint.address(), endpoint.token(), draft.clone())
                .await
                .unwrap();
            stop.send(true).unwrap();
            sent
        };
        let ((), sent) = tokio::join!(endpoint.serve(rx, &retry), client);
        assert!(sent.duplicate || sent.seq > first.seq, "{sent:?}");
        let retained = bus
            .read_subjects_page(vec![Seat::new("operator").unwrap().subject()], 1, 100, None)
            .await
            .unwrap()
            .0
            .into_iter()
            .filter(|n| n.note.body == first.body)
            .count();
        assert_eq!(retained, if sent.duplicate { 1 } else { 2 });
        let pending = land::queue::history(&bus, &fx.s).await.unwrap();
        assert_eq!(pending, [first], "the open queue keeps the first ask");
        assert_eq!(
            bus.state_get(&SolApproval::key("alpha", 7))
                .await
                .unwrap()
                .unwrap()
                .revision,
            approval.revision,
            "the retry keeps the saved Land decision"
        );
    })
    .await;
}

#[tokio::test]
async fn a_reissued_land_ask_rechecks_sol_on_the_verified_new_main() {
    use crate::gate::policy::SolApproval;
    use crate::land::check::dispatch_fixture::BEFORE_APPROVAL_WRITE;
    use crate::testutil::forgejo::git::Repos;
    let (hub, b) = review_hub().await;
    review_host(&b, &[("r1", "reviewer", "gpt", "gpt-6.2-sol")]).await;
    let git = Repos::new();
    let head = git.head(7);
    let first = "d".repeat(40);
    let remote = super::git_http::GitHttp::start(git.forge.clone()).await;
    let mut fx = Fixture::with_clone_url("alpha", &remote.url);
    authorize_review_hub(&hub, &b, &mut fx.s);
    fx.api.set(|r| {
        r.main = git.base.clone();
        r.pull(7, &head);
        r.change_file(7, "src/lib.rs", "", "new line");
        r.set_labels(980, &["complexity:standard"]);
    });
    crate::authors::record(&b, "alpha", 7, [980], [hgl_ai_proto::Family::Gpt])
        .await
        .unwrap();
    let mut body = crate::testutil::json("receipt.json");
    body["head"] = head.clone().into();
    body["main"] = git.base.clone().into();
    body["family"] = "gpt".into();
    body["model"] = "gpt-6.2-sol".into();
    let mut receipt = Note::new(
        Seat::new("r1").unwrap(),
        fx.s.controller.clone(),
        Kind::Receipt,
        body.to_string(),
    );
    receipt.repo = Some("alpha".into());
    receipt.issue = 7;
    receipt.head = Some(head.clone());
    receipt.receipt_identity = Some((
        hgl_ai_proto::Role::Reviewer,
        "gpt".into(),
        "gpt-6.2-sol".into(),
    ));
    assign_review(&b, &fx.s, &mut receipt).await;
    b.send(&receipt).await.unwrap();
    let mut approval = SolApproval {
        main: first.clone(),
        head: head.clone(),
        reviewer: "r1".into(),
        model: "gpt-6.2-sol".into(),
    };
    SolApproval::record(&b, "alpha", 7, 0, Some(approval.clone()))
        .await
        .unwrap();
    b.send(&control(
        "alpha",
        &format!("Land: alpha#7 head {head} onto main {first}"),
    ))
    .await
    .unwrap();
    let mut ask = crate::land::queue::history(&b, &fx.s)
        .await
        .unwrap()
        .remove(0);
    ask.body = format!("Land: alpha#7 head {head} onto main {}", git.base);
    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
        let key = SolApproval::key("alpha", 7);
        let before = b.state_get(&key).await.unwrap().unwrap();
        fx.api
            .on(Method::Get, "pulls", 1, Hook::Fail(Reply::new(502, "{}")));
        let inconclusive = Box::pin(land::check::record_ask_review(
            &forge,
            &fx.s,
            &b,
            &ask,
            Some(&git.base),
        ))
        .await;
        let inconclusive = inconclusive.unwrap_err().to_string();
        assert!(
            inconclusive.contains("Land verification incomplete: a forge pull list read failed"),
            "{inconclusive}"
        );
        assert_eq!(
            before.revision,
            b.state_get(&key).await.unwrap().unwrap().revision
        );
        // hgl-ai#2275 r2: a listed peer whose own read fails is unconfirmed, so
        // the decision is not saved either.
        fx.api.set(|r| {
            r.pull(8, &head);
        });
        fx.api
            .on(Method::Get, "pulls/8", 1, Hook::Fail(Reply::new(502, "{}")));
        let unread_peer = Box::pin(land::check::record_ask_review(
            &forge,
            &fx.s,
            &b,
            &ask,
            Some(&git.base),
        ))
        .await
        .unwrap_err()
        .to_string();
        assert!(
            unread_peer.contains("Land verification incomplete"),
            "{unread_peer}"
        );
        assert_eq!(
            before.revision,
            b.state_get(&key).await.unwrap().unwrap().revision
        );
        fx.api.set(|r| r.issue(8).closed = true);
        register_author(&b, "alpha", hgl_ai_proto::Family::Gpt).await;
        let mut tree = b.trees().await.unwrap().pop().unwrap();
        tree.seat = receipt.sender.clone();
        b.tree_put(&tree).await.unwrap();
        let self_review = Box::pin(land::check::check(
            &forge,
            &fx.s,
            &b,
            "alpha",
            7,
            Some(&head),
        ))
        .await
        .unwrap();
        assert_eq!(
            self_review.lines[1].status,
            land::check::Status::Missing,
            "{}",
            self_review.text()
        );
        b.tree_del(&tree.key()).await.unwrap();
        // Pause the first replacement after it read main over Git. Let the
        // next base win and publish its ask before the first one resumes.
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let replace = async |ask: &land::queue::LandAsk, base: &str| {
            Box::pin(land::check::record_ask_review(
                &forge,
                &fx.s,
                &b,
                ask,
                Some(base),
            ))
            .await
        };
        let mut delayed =
            Box::pin(BEFORE_APPROVAL_WRITE.scope(barrier.clone(), replace(&ask, &git.base)));
        tokio::select! {
            result = &mut delayed => panic!("missed the approval write: {result:?}"),
            _ = barrier.wait() => {},
        }
        let main = git.advance_main();
        fx.api.set(|r| {
            r.commit(&main, &git.base);
            r.main = main.clone();
        });
        body["main"] = main.clone().into();
        receipt.body = body.to_string();
        assign_review(&b, &fx.s, &mut receipt).await;
        b.send(&receipt).await.unwrap();
        let mut newest = ask.clone();
        newest.body = format!("Land: alpha#7 head {head} onto main {main}");
        let report = Box::pin(land::check::check(
            &forge,
            &fx.s,
            &b,
            "alpha",
            7,
            Some(&head),
        ))
        .await
        .unwrap();
        assert_eq!(report.main.as_ref(), Some(&main), "{}", report.text());
        assert_eq!(
            report.lines[7].status,
            land::check::Status::Missing,
            "{}",
            report.text()
        );
        replace(&newest, &main).await.unwrap();
        b.send(&control("alpha", &newest.body)).await.unwrap();
        let (_, result) = tokio::join!(barrier.wait(), delayed);
        assert!(matches!(
            result,
            Err(crate::Error::Bus(hgl_ai_bus::BusError::Conflict { .. }))
        ));
        let retry = replace(&ask, &git.base).await.unwrap_err();
        assert!(retry.to_string().contains("main changed"), "{retry}");
        replace(&newest, &main).await.unwrap();
        let saved = b
            .state_get(&SolApproval::key("alpha", 7))
            .await
            .unwrap()
            .unwrap();
        approval.main = main;
        assert_eq!(
            saved.value,
            serde_json::to_string(&approval).unwrap(),
            "{}",
            report.text()
        );
    })
    .await;
}
