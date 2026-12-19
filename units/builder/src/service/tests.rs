//! v2 admission, recovery and publication cases on the scripted hub.
use super::*;
use futures::FutureExt;
use hgl_ai_kit::{hub::memory::MemoryHub, testing::player::Player};

#[path = "../../tests/support/examples.rs"]
mod examples;
const FIRST: &str = "20261218-163500-4c2a19";
const SECOND: &str = "20261218-163500-4c2a20";
const THIRD: &str = "20261218-163500-4c2a21";
const CLAIM: &str = "doc.builder.admit.inputs";

fn record(id: &str, status: &str) -> Value {
    json!({"v":1,"id":id,"repo":"demo","unit":"demo","purpose":"ready","host":"host-a",
    "platform":"linux","arch":"x86_64","executor":"local","status":status,
    "started_at":"20261218T163500Z","log_dir":"","steps":[],"fingerprint":CLAIM})
}
fn hub() -> (MemoryHub, Bus) {
    let (hub, _) = MemoryHub::scripted();
    hub.rights(&toml::from_str(include_str!("../../../../contracts/builder/hub.toml")).unwrap());
    let client = Arc::new(hub.connect("builder"));
    (hub, client)
}
#[tokio::test(start_paused = true)]
async fn the_first_job_leads_and_records_itself() {
    let (_, h) = hub();
    let r = record(FIRST, "running");
    for _ in 0..2 {
        assert!(
            admit_work(h.as_ref(), &r, CLAIM, &Cancel::default())
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(h.doc_get(CLAIM).await.unwrap().unwrap().value["id"], FIRST);
}
#[tokio::test(start_paused = true)]
async fn identical_jobs_attach_to_the_one_running_build() {
    let (_, h) = hub();
    h.doc_create(CLAIM, json!({"id":FIRST})).await.unwrap();
    let rev = h
        .doc_create(&key(FIRST), record(FIRST, "running"))
        .await
        .unwrap();
    let follower = record(SECOND, "running");
    let cancel = Cancel::default();
    let waiting = admit_work(h.as_ref(), &follower, CLAIM, &cancel);
    tokio::pin!(waiting);
    assert!(waiting.as_mut().now_or_never().is_none());
    h.doc_update(&key(FIRST), record(FIRST, "fail"), rev)
        .await
        .unwrap();
    let (result, kind) = waiting.await.unwrap().unwrap();
    assert_eq!(kind, ReuseKind::Attached);
    assert_eq!(result.status, BuildStatus::Fail);
    assert_eq!(result.id, FIRST);
}
#[tokio::test(start_paused = true)]
async fn a_follower_runs_when_its_leader_did_not_judge() {
    let (_, h) = hub();
    h.doc_create(CLAIM, json!({"id":FIRST})).await.unwrap();
    h.doc_create(&key(FIRST), record(FIRST, "not-run"))
        .await
        .unwrap();
    assert!(
        admit_work(
            h.as_ref(),
            &record(SECOND, "running"),
            CLAIM,
            &Cancel::default()
        )
        .await
        .unwrap()
        .is_none()
    );
    assert_eq!(h.doc_get(CLAIM).await.unwrap().unwrap().value["id"], SECOND);
}
#[tokio::test(start_paused = true)]
async fn a_cancelled_follower_returns_its_job() {
    let (_, h) = hub();
    h.doc_create(CLAIM, json!({"id":FIRST})).await.unwrap();
    h.doc_create(&key(FIRST), record(FIRST, "running"))
        .await
        .unwrap();
    let follower = record(SECOND, "running");
    let cancel = Cancel::default();
    let waiting = admit_work(h.as_ref(), &follower, CLAIM, &cancel);
    tokio::pin!(waiting);
    assert!(waiting.as_mut().now_or_never().is_none());
    cancel.cancel();
    assert!(waiting.await.is_err());
    assert_eq!(h.doc_get(CLAIM).await.unwrap().unwrap().value["id"], FIRST);
}
#[tokio::test(start_paused = true)]
async fn fresh_waits_for_the_new_record_and_checks_its_inputs() {
    for (fingerprint, reuse) in [(CLAIM, true), ("other-inputs", false)] {
        let (_, h) = hub();
        let mut original = record(FIRST, "pass");
        original["replaced"] = json!({"by":SECOND,"override":"again"});
        h.doc_create(CLAIM, json!({"id":FIRST})).await.unwrap();
        h.doc_create(&key(FIRST), original).await.unwrap();
        let follower = record(THIRD, "running");
        let cancel = Cancel::default();
        let waiting = admit_work(h.as_ref(), &follower, CLAIM, &cancel);
        tokio::pin!(waiting);
        assert!(waiting.as_mut().now_or_never().is_none());
        let mut fresh = record(SECOND, "pass");
        fresh["fingerprint"] = fingerprint.into();
        h.doc_create(&key(SECOND), fresh).await.unwrap();
        assert_eq!(
            waiting.await.unwrap().map(|(s, _)| s.id),
            reuse.then(|| SECOND.to_owned())
        );
    }
}

async fn worker(root: &std::path::Path) -> Worker {
    let cfg=serde_json::from_value(json!({"host":"host-a","root":root,"contracts":"unused","tree":"unused","checks":"unused","toolchain":"example"})).unwrap();
    Worker::new(Lane::new(cfg).await.unwrap())
}

#[tokio::test(start_paused = true)]
async fn end_cancels_a_queued_build_even_with_every_slot_taken() {
    let (_hub, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let _permit = worker.slots.acquire().await.unwrap();
    let mut r = record(FIRST, "queued");
    r["head"] = "1".repeat(40).into();
    h.doc_create(&key(FIRST), r).await.unwrap();
    worker.dispatch(h.clone(), FIRST.into());
    let ended = worker.end(h.as_ref(), FIRST).await.unwrap();
    assert_eq!(ended.value["status"], "not-run");
    assert_eq!(ended.value["not_run_cause"], "ended");
    worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn a_restart_ends_running_work_and_replays_only_missing_publications() {
    let (memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let mut running = record(FIRST, "running");
    running["notify"] = "seat-a".into();
    h.doc_create(&key(FIRST), running).await.unwrap();
    let mut done = record(SECOND, "pass");
    done["notify"] = "seat-a".into();
    done["purpose"] = "iterate".into();
    h.doc_create(&key(SECOND), done).await.unwrap();
    for _ in 0..2 {
        worker.reconcile_runs(h.clone()).await.unwrap();
    }
    let ended = get(h.as_ref(), FIRST).await.unwrap();
    assert_eq!(ended.value["not_run_cause"], "ended");
    let calls: Vec<_> = memory.stored().iter().map(|s| s.subject.clone()).collect();
    assert_eq!(
        calls,
        ["evt.builder.not_run", "evt.builder.built", "note.seat-a"]
    );
}

#[tokio::test(start_paused = true)]
async fn old_tree_examples_end_without_checkout_or_note() {
    let fixtures = examples::Examples::new();
    assert!(fixtures.manifest().is_file());
    let roots = fixtures.roots();
    let (ok, _) = Contracts::open(&roots)
        .unwrap()
        .examples("req.builder.run.v1")
        .unwrap();
    for ex in ok
        .into_iter()
        .filter(|ex| ex.value["body"]["worktree"] == true)
    {
        // Different roles use the same example id. Each case starts on
        // an empty hub, exactly as a first request from that role would.
        let mut player = Player::new(&roots).unwrap();
        let root = tempfile::tempdir().unwrap();
        let worker = worker(root.path()).await;
        let h = player.connect("builder");
        let service = Builder::<Worker>::service(h.clone())
            .start(Builder::new(
                Contracts::open(&roots).unwrap(),
                worker.clone(),
            ))
            .await
            .unwrap();
        let (ask, _) = player.give(&ex.value, false).unwrap();
        player.hub.until(|_| player.reply(&ask).is_some()).await;
        let (_, reply) = Reply::of(&player.reply(&ask).unwrap().body).unwrap();
        assert_eq!(reply.state, hgl_ai_kit::State::Accepted);
        worker.drained().await;
        service.stop().await.unwrap();
        let calls = player.hub.stored();
        assert!(!calls.iter().any(|s| s.subject.starts_with("note.")
            || s.subject == "evt.builder.built"
            || s.subject == "evt.builder.progress"));
        let events: Vec<_> = calls
            .iter()
            .filter(|s| s.subject == "evt.builder.not_run")
            .collect();
        assert_eq!(events.len(), 1);
        let result = events[0].decode().unwrap();
        assert_eq!(result.body["reason"], "a pushed head is required");
        let errors = player
            .contracts
            .check("evt.builder.not_run.v1", &result.to_json());
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn replay_after_each_publication_and_ack_boundary() {
    for point in ["evt.builder.built", "note.seat-a", &key(FIRST)] {
        let (memory, _) = MemoryHub::scripted();
        let h = memory.connect("builder");
        let mut done = record(FIRST, "fail");
        done["notify"] = "seat-a".into();
        h.doc_create(&key(FIRST), done.clone()).await.unwrap();
        // The memory hub supports cuts on events and documents. To
        // interrupt the note write, withhold the writer's grant once.
        if point != "note.seat-a" {
            memory.grant("builder", "note.>");
            memory.cut(point, 0);
        }
        assert!(publish(&h, &done).await.is_err(), "{point}");
        memory.grant("builder", "note.>");
        publish(&h, &done).await.unwrap();
        let calls: Vec<_> = memory.stored().iter().map(|s| s.subject.clone()).collect();
        assert_eq!(calls, ["evt.builder.built", "note.seat-a"], "{point}");
        assert_eq!(get(&h, FIRST).await.unwrap().value["published"], true);
    }
}
