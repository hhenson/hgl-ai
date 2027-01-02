//! v2 admission, recovery and publication cases on the scripted hub.
use super::*;
mod askers;
mod ended_places;
pub(super) mod faulty;
mod finishing;
mod full_hub;
mod hosts;
mod reservations;
mod serving;
mod train;
use futures::FutureExt;
use hgl_ai_kit::hub::memory::MemoryHub;

pub(super) const FIRST: &str = "20261218-163500-4c2a19";
const SECOND: &str = "20261218-163500-4c2a20";
const THIRD: &str = "20261218-163500-4c2a21";
const CLAIM: &str = "doc.builder.admit.inputs";

impl Worker {
    /// Drive both delivery and the owner's cleanup step in worker fixtures.
    async fn handle(&self, h: Bus, m: &Message) -> Result<()> {
        self.deliver(h.clone(), m).await?;
        self.remove_saved(h.as_ref()).await;
        Ok(())
    }
}

fn record(id: &str, status: &str) -> Value {
    json!({"v":1,"id":id,"repo":"demo","unit":"demo","purpose":"ready","host":"host-a",
    "platform":"linux","arch":"x86_64","executor":"local","status":status,
    "started_at":"20261218T163500Z","log_dir":"","steps":[],"fingerprint":CLAIM})
}
/// What the row of a task keeps of an end at the place `seq` of today's EVT, after each build
/// so far.
async fn ended(h: &dyn Hub, seq: u64) -> Value {
    let evt = h.stream_state("evt.coordinator.decision").await.unwrap();
    let at = "2027-01-01T00:00:00Z".parse().unwrap();
    let evt = evt.created;
    landing::Ending { seq, evt, at }.part("end")
}
/// [`ended`] of a task with these artifact builds.
async fn ended_with(h: &dyn Hub, seq: u64, builds: Value) -> Value {
    let mut end = ended(h, seq).await;
    end["builds"] = builds;
    end
}
/// The build `r`, asked for at the start of EVT, to which tree gave the first opening of its
/// task's place.
async fn placed(h: &dyn Hub, mut r: Value) -> Value {
    let evt = h.stream_state("evt.coordinator.decision").await.unwrap();
    let host = r["host"].as_str().unwrap().to_owned();
    r["openings"][host] = json!({"id":"first","evt":evt.created,"seen":0});
    r["admitted"] = json!({"evt":evt.created,"seen":0});
    r
}
/// A build of the task that had its place on `host`, and ended.
async fn had_place(h: &dyn Hub, host: &str, repo: &str, issue: u64) {
    let mut r = record("20261201-120000-aaaaaa", "pass");
    r["repo"] = repo.into();
    r["issue"] = issue.into();
    r["host"] = host.into();
    r["purpose"] = "iterate".into();
    r["started_at"] = "20261201T120000Z".into();
    r["published"] = true.into();
    let r = placed(h, r).await;
    h.doc_create(&key("20261201-120000-aaaaaa"), r)
        .await
        .unwrap();
}
/// Another event, which takes the next place in EVT.
fn pass_place(memory: &MemoryHub) {
    let next = memory.stored().len();
    let event = json!({"env":{"id":format!("other-{next}"),"kind":"evt.demo.other","v":1,
        "time":"20261218T000000Z","sender":"demo"},"body":{}});
    memory.inject("evt.demo.other", event.to_string().into_bytes());
}
/// The task ended before, at the next place of EVT, and that is cleared. Only so does its next
/// closure count.
async fn ended_once((memory, h): (&MemoryHub, &dyn Hub), (repo, issue): (&str, u64)) {
    pass_place(memory);
    let evt = h.stream_state("evt.coordinator.decision").await.unwrap();
    let (seq, evt, at) = (evt.last, evt.created, h.clock().now());
    let mut row = landing::Ending { seq, evt, at }.part("before");
    row["repo"] = repo.into();
    row["issue"] = issue.into();
    row["builds"] = json!([]);
    row["ended_told"] = (seq + 1).into();
    row["done"] = true.into();
    let name = landing::landing(h, repo, issue);
    h.doc_create(&name, row).await.unwrap();
}
/// The decision on the end of a task, by the event at the place `seq` in EVT. That is stored
/// if EVT is not so far yet.
async fn decided(
    (memory, h): (&MemoryHub, &dyn Hub),
    action: &str,
    (repo, issue): (&str, u64),
    seq: u64,
) -> Message {
    let last = h.stream_state("evt.coordinator.decision").await.unwrap();
    if last.last < seq {
        for _ in last.last + 1..seq {
            pass_place(memory);
        }
        let (kind, about, body) = match action {
            "landed" => (
                "evt.lander.landed",
                json!({"repo":repo,"issue":issue,"pr":40,"head":"a".repeat(40)}),
                json!({}),
            ),
            _ => (
                "evt.forge.issue",
                json!({"repo":repo}),
                json!({"kind":"issue-closed","number":issue,"closed_at":"2026-12-18T00:00:00Z"}),
            ),
        };
        let event = json!({"env":{"id":format!("event-{seq}"),"kind":kind,"v":1,
            "time":"20261218T000000Z","sender":"forge","about":about},"body":body});
        let place = memory.inject(kind, event.to_string().into_bytes());
        assert_eq!(place.seq, seq);
    }
    let mut about = json!({"repo":repo,"issue":issue});
    if action == "landed" {
        let place = hgl_ai_kit::Place::new("EVT", seq);
        let landing = h.read_at(&place).await.unwrap().unwrap();
        let of = landing.env.about.unwrap();
        about["pr"] = json!(of.pr);
        about["head"] = json!(of.head);
    }
    let event = json!({"env":{"id":format!("decision-{seq}"),"kind":"evt.coordinator.decision",
        "v":2,"time":"20261228T052000Z","sender":"coordinator",
        "about":about},
        "body":{"action":action,"state":"applied","trigger":seq}});
    let place = hgl_ai_kit::Place::new("EVT", seq + 1);
    Message::decode(event.to_string().as_bytes(), place).unwrap()
}
pub(super) fn hub() -> (MemoryHub, Bus) {
    on(MemoryHub::scripted().0)
}
pub(super) fn on(hub: MemoryHub) -> (MemoryHub, Bus) {
    hub.rights(&crate::rights(false));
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
async fn repeated_ready_checks_step_outcomes_before_reusing_a_result() {
    for (status, check, legacy_skip, reuse) in [
        (
            "fail",
            json!({"name":"check","status":"fail","limit":"time","exit":1}),
            false,
            false,
        ),
        (
            "fail",
            json!({"name":"check","status":"stopped"}),
            false,
            false,
        ),
        (
            "fail",
            json!({"name":"check","status":"stopped"}),
            true,
            true,
        ),
        (
            "fail",
            json!({"name":"check","status":"stopped","reason":"the remote dropped"}),
            true,
            false,
        ),
        (
            "fail",
            json!({"name":"check","status":"stopped","reason":crate::build::FAIL_FAST_STOP}),
            false,
            true,
        ),
        (
            "not-run",
            json!({"name":"check","status":"stopped","reason":"the remote dropped"}),
            false,
            false,
        ),
        (
            "fail",
            json!({"name":"check","status":"fail","exit":1}),
            false,
            true,
        ),
        (
            "pass",
            json!({"name":"check","status":"pass","exit":0}),
            false,
            true,
        ),
    ] {
        let (_, h) = hub();
        h.doc_create(CLAIM, json!({"id":FIRST})).await.unwrap();
        let mut leader = record(FIRST, status);
        leader["steps"] = json!([{"name":"compile","status":"pass"}, check]);
        if status == "fail" && leader["steps"][1]["status"] == "stopped" {
            // An ordinary failure can mask a stopped sibling in the overall status.
            leader["steps"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":"other","status":"fail","exit":1}));
        }
        if legacy_skip {
            leader["purpose"] = "gate".into();
            leader["steps"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":"pending","status":"skipped","reason":"earlier failure"}));
        }
        h.doc_create(&key(FIRST), leader).await.unwrap();
        let answer = admit_work(
            h.as_ref(),
            &record(SECOND, "running"),
            CLAIM,
            &Cancel::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            answer.map(|(s, how)| (s.id, how)),
            reuse.then(|| (FIRST.to_owned(), ReuseKind::Pass))
        );
        let claimed = if reuse { FIRST } else { SECOND };
        assert_eq!(
            h.doc_get(CLAIM).await.unwrap().unwrap().value["id"],
            claimed
        );
    }
}
#[test]
fn a_ready_retry_does_not_discard_first_attempt_failures() {
    let mut prior = record(FIRST, "fail");
    prior["steps"] = json!([
        {"name":"clean","status":"pass"},
        {"name":"flaky","status":"pass","flaky":true},
        {"name":"retried","status":"pass","first_attempt":{
            "exit":1,"reason":null,"wall_ms":0,"log_bytes":0,"errors":0,"warnings":0,"artifacts":[]
        }}
    ]);
    let passes = ready_passes(&prior);
    assert_eq!(passes.len(), 1);
    assert_eq!(passes[0].name, "clean");
}

/// hgl-ai#4996: a leader whose inputs changed is queued again, and leads this work no more.
#[tokio::test(start_paused = true)]
async fn a_follower_leads_once_its_leader_is_queued_again() {
    let (_, h) = hub();
    let claim = h.doc_create(CLAIM, json!({"id":FIRST})).await.unwrap();
    let rev = h
        .doc_create(&key(FIRST), record(FIRST, "running"))
        .await
        .unwrap();
    let follower = record(SECOND, "running");
    let cancel = Cancel::default();
    let waiting = admit_work(h.as_ref(), &follower, CLAIM, &cancel);
    tokio::pin!(waiting);
    assert!(waiting.as_mut().now_or_never().is_none());
    h.doc_delete(CLAIM, claim).await.unwrap();
    let mut queued = record(FIRST, "queued");
    queued.as_object_mut().unwrap().remove("fingerprint");
    h.doc_update(&key(FIRST), queued, rev).await.unwrap();
    assert!(waiting.await.unwrap().is_none());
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

/// hgl-ai#3024: the stop comes after the follower has read the leader's record.
#[tokio::test(start_paused = true)]
async fn a_waiting_follower_leaves_a_queued_leader_at_a_stop_and_keeps_a_running_one() {
    for (status, leaves) in [("queued", true), ("running", false)] {
        let (_, h) = hub();
        h.doc_create(CLAIM, json!({"id":FIRST})).await.unwrap();
        let leader = record(FIRST, status);
        let written = h.doc_create(&key(FIRST), leader).await.unwrap();
        let follower = record(THIRD, "running");
        let (cancel, shutdown) = (Cancel::default(), Cancel::default());
        let free = async { Ok(()) };
        let waiting = admit_while(None, h.as_ref(), &follower, CLAIM, &cancel, &shutdown, free);
        tokio::pin!(waiting);
        assert!(waiting.as_mut().now_or_never().is_none());
        shutdown.cancel();
        if leaves {
            assert!(matches!(waiting.await.unwrap(), Admitted::Successor));
            continue;
        }
        assert!(waiting.as_mut().now_or_never().is_none());
        let mut passed = record(FIRST, "pass");
        passed["fingerprint"] = CLAIM.into();
        h.doc_update(&key(FIRST), passed, written).await.unwrap();
        assert!(matches!(waiting.await.unwrap(), Admitted::Answer(..)));
    }
}

pub(super) async fn worker(root: &std::path::Path) -> Worker {
    let mut cfg: crate::lane::Settings = serde_json::from_value(json!({
        "host":"host-a", "root":root, "tree":"unused", "checks":"unused", "toolchain":"example"
    }))
    .unwrap();
    cfg.script = Some(Default::default());
    Worker::new(Lane::new(cfg).await.unwrap())
}

#[tokio::test(start_paused = true)]
async fn a_leader_keeps_priority_until_its_last_gate_leaves() {
    for keep in [true, false] {
        let (_, h) = hub();
        let root = tempfile::tempdir().unwrap();
        let worker = worker(root.path()).await;
        worker.slots.resize(1, BTreeMap::new());
        let busy = worker.slots.acquire().await.unwrap();
        let ready = record(FIRST, "queued");
        h.doc_create(CLAIM, json!({"id":FIRST})).await.unwrap();
        h.doc_create(&key(FIRST), ready.clone()).await.unwrap();
        let cancel = Cancel::default();
        let other = record(SECOND, "queued");
        let mut earlier = Box::pin(worker.slots.for_build(&other, &cancel));
        let mut leader = Box::pin(worker.slots.for_build(&ready, &cancel));
        assert!(earlier.as_mut().now_or_never().is_none());
        assert!(leader.as_mut().now_or_never().is_none());
        let mut gate = record(THIRD, "running");
        gate["purpose"] = "gate".into();
        let extra = worker.attach_gate(FIRST);
        let mut waiting = Box::pin(admit_while(
            Some(&worker),
            h.as_ref(),
            &gate,
            CLAIM,
            &cancel,
            &worker.shutdown,
            async { Ok(()) },
        ));
        assert!(waiting.as_mut().now_or_never().is_none());
        drop(extra);
        let _live = keep.then_some(waiting);
        drop(busy);
        let (first, mut second) = if keep {
            (leader, earlier)
        } else {
            (earlier, leader)
        };
        assert!(second.as_mut().now_or_never().is_none());
        first.now_or_never().unwrap().unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn lander_ends_a_queued_build_once_without_a_verdict() -> Result<()> {
    let (memory, h) = hub();
    let root = tempfile::tempdir()?;
    let worker = worker(root.path()).await;
    let _permit = worker.slots.acquire().await?;
    let reason = "ended: the gate failed on macos-arm64";
    let body = json!({"id":FIRST,"reason":reason});
    let mut r = record(FIRST, "queued");
    r["head"] = "1".repeat(40).into();
    r["purpose"] = "gate".into();
    r["asked"] = json!({"request":{"env":{"sender":"lander"},"body":{"id":FIRST}}});
    h.doc_create(&key(FIRST), r).await?;
    worker.dispatch(h.clone(), FIRST.into());
    let mut m = message(&body);
    m.env.kind = "req.builder.cancel".into();
    m.env.v = 1;
    m.env.sender = "lander".into();
    let lander = memory.connect("lander");
    lander
        .doc_create(&format!("doc.lander.cancel.{FIRST}"), body)
        .await?;
    worker.request(h.clone(), &m).await?;
    worker.drained().await;
    let ended = get(h.as_ref(), FIRST).await?;
    assert_eq!(ended.value["status"], "not-run");
    assert_eq!(ended.value["reason"], reason);
    assert_eq!(ended.value["not_run_cause"], "ended");
    worker.request(h.clone(), &m).await?;
    assert_eq!(get(h.as_ref(), FIRST).await?.revision, ended.revision);
    m.env.sender = "bridge.host-a".into();
    assert!(worker.request(h, &m).await.is_err());
    Ok(())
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
    let ended = worker.end(h.as_ref(), FIRST, None).await.unwrap();
    assert_eq!(ended.value["status"], "not-run");
    assert_eq!(ended.value["not_run_cause"], "ended");
    worker.drained().await;
}

/// hgl-ai#3319: such a build has left this worker with its record still pending.
#[tokio::test(start_paused = true)]
async fn an_end_does_not_wait_for_a_build_whose_last_write_failed() {
    let (_hub, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    h.doc_create(&key(FIRST), record(FIRST, "running"))
        .await
        .unwrap();
    let cancel = Cancel::default();
    let running = |id: &str| (id.to_owned(), cancel.clone());
    worker
        .active
        .lock()
        .unwrap()
        .extend([running(FIRST), running(SECOND)]);
    let end = worker.end(h.as_ref(), FIRST, None);
    tokio::pin!(end);
    assert!(end.as_mut().now_or_never().is_none());
    assert!(cancel.is_cancelled());
    for (id, ends) in [(SECOND, false), (FIRST, true)] {
        worker.active.lock().unwrap().remove(id);
        worker.finished.send_replace(());
        match end.as_mut().now_or_never() {
            Some(ended) => {
                assert!(ends);
                assert_eq!(ended.unwrap().value["not_run_cause"], "ended");
            }
            None => assert!(!ends),
        }
    }
}

/// hgl-ai#4310: a build of a former start that `worker` cannot settle, as its `field` is
/// `bad`, keeps no other build waiting.
async fn check_unsettled(worker: &Worker, field: &str, bad: Value) {
    let (_hub, h) = hub();
    let mut stuck = record(FIRST, "running");
    stuck[field] = bad;
    h.doc_create(&key(FIRST), stuck).await.unwrap();
    let mut next = record(SECOND, "queued");
    next["head"] = "1".repeat(40).into();
    h.doc_create(&key(SECOND), next).await.unwrap();
    worker.reconcile_runs(h.clone()).await.unwrap();
    worker.drained().await;
    let row = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["not_run_cause"], "ended", "{field}: {row}");
    let row = get(h.as_ref(), SECOND).await.unwrap().value;
    assert_eq!(row["status"], "not-run", "{field}: {row}");
}

#[tokio::test(start_paused = true)]
async fn a_start_goes_on_past_a_build_whose_result_it_cannot_state() {
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    check_unsettled(&worker, "notify_parts", json!(5)).await;
    assert!(!worker.kept.has(FIRST));
}

#[tokio::test(start_paused = true)]
async fn a_start_goes_on_past_a_build_whose_checkout_it_cannot_free() {
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await; // No answer from tree.
    check_unsettled(&worker, "taking_tree", json!(true)).await;
    // The checkout is tried again.
    assert!(worker.kept.has(FIRST));
}

/// hgl-ai#4518: the kit has no outcome yet, and the same request comes with a new time. The
/// last time a builder from before `first-asked` had made the build of `fresh`.
#[tokio::test(start_paused = true)]
async fn an_override_that_is_sent_again_names_the_build_that_it_made() {
    for way in ["fresh", "without"] {
        let (_memory, h) = hub();
        let root = tempfile::tempdir().unwrap();
        let worker = worker(root.path()).await;
        h.doc_create("doc.builder.control.host-a", json!({"state":"draining"}))
            .await
            .unwrap();
        let mut old = record(FIRST, "pass");
        old["purpose"] = "artifact".into();
        old["asked"] = json!({"event":{"kind":"evt.lander.landed","id":"landing","body":{
            "id":FIRST,"repo":"demo","unit":"demo","purpose":"artifact","head":"1".repeat(40)}}});
        h.doc_create(&key(FIRST), old).await.unwrap();
        let mut body = json!({"way":way,"item":{"id":FIRST},"reason":"again"});
        if way == "without" {
            body["value"] = "pack".into();
        }
        let ov = serde_json::from_value(body.clone()).unwrap();
        let mut ask = message(&body);
        let mut told = Vec::new();
        for earlier in [false, false, true] {
            if earlier && way == "fresh" {
                let first = h.doc_get("doc.builder.first-asked.ask").await.unwrap();
                let first = first.unwrap();
                h.doc_delete(&first.name, first.revision).await.unwrap();
            }
            let done = worker.way(h.clone(), &ask, &ov).await.unwrap();
            told.push(done.after.unwrap()["id"].clone());
            ask.env.time += chrono::Duration::hours(1);
        }
        assert!(told.iter().all(|id| *id == told[0]), "{way}: {told:?}");
        assert_eq!(records(h.as_ref()).await.unwrap().len(), 2, "{way}");
        if way == "fresh" {
            let old = get(h.as_ref(), FIRST).await.unwrap().value;
            assert_eq!(old["replaced"]["by"], told[0]);
        }
        worker.quiesce();
        worker.drained().await;
    }
}

/// hgl-ai#4310: a pending record that no job of its builder has.
#[tokio::test(start_paused = true)]
async fn a_build_that_its_builder_lost_is_ended_and_asked_again() {
    for status in ["queued", "running"] {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, h) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let worker = worker(root.path()).await;
        let control = "doc.builder.control.host-a";
        h.doc_create(control, json!({"state":"draining"}))
            .await
            .unwrap();
        let mut lost = record(FIRST, status);
        lost["asked"] = json!({"event":{"kind":"evt.lander.landed","id":"landing","body":{
            "id":FIRST,"repo":"demo","unit":"demo","purpose":"artifact","head":"1".repeat(40)}}});
        h.doc_create(&key(FIRST), lost).await.unwrap();
        // The hub is away as the end is stated.
        memory.cut("evt.builder.not_run", 0);
        let ended = full_hub::with_time(&clock, worker.end(h.as_ref(), FIRST, None))
            .await
            .unwrap()
            .value;
        assert_eq!(ended["not_run_cause"], "ended", "{ended}");
        assert_eq!(ended["published"], true);
        let mut ask = message(&json!({"id":FIRST}));
        ask.env.kind = "req.builder.again".into();
        worker.request(h.clone(), &ask).await.unwrap();
        let next = get(h.as_ref(), &next_id(&ask, "again")).await.unwrap();
        assert_eq!(next.value["status"], "queued");
        worker.quiesce();
        worker.drained().await;
    }
}

/// hgl-ai#4310: an adoption while such a build is ended starts no job for it.
#[tokio::test(start_paused = true)]
async fn a_build_that_is_being_ended_is_not_dispatched() {
    let (memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    h.doc_create(&key(FIRST), record(FIRST, "queued"))
        .await
        .unwrap();
    let ending = memory.gate(&format!("put:{}", key(FIRST)));
    let end = worker.end(h.as_ref(), FIRST, None);
    let adopt = async {
        ending.reached().await;
        assert!(worker.active.lock().unwrap().contains_key(FIRST));
        worker.adopt(&h).await.unwrap();
        ending.open();
    };
    let (ended, ()) = tokio::join!(end, adopt);
    let ended = ended.unwrap().value;
    assert_eq!(ended["not_run_cause"], "ended", "{ended}");
    assert!(worker.active.lock().unwrap().is_empty());
}

struct Activation;
impl Admin for Activation {
    fn remove_place(&self, key: &str, _: &str, _: Option<u64>) -> Result<Value> {
        Ok(json!({"key":key,"marked":true}))
    }
    fn refresh(&self, repo: &str, unit: &str) -> Result<()> {
        assert_eq!((repo, unit), ("hgl-ai", "demo"));
        Ok(())
    }
}

fn message(body: &Value) -> Message {
    let m = json!({"env":{"id":"ask","v":2,"kind":"req.builder.override",
        "time":"20261218T172001Z","sender":"operator"},"body":body});
    Message::decode(m.to_string().as_bytes(), hgl_ai_kit::Place::new("REQ", 1)).unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_build_ending_while_waiting_drops_its_admission_report() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let mut row = record(FIRST, "running");
    row["admission"] = json!({"step":"test","jobs":8,"reason":"paused",
        "pool_bytes":1024,"request_bytes":512,"held_jobs":{"other/compile":4}});
    h.doc_create(&key(FIRST), row).await.unwrap();
    let running = get(h.as_ref(), FIRST).await.unwrap();
    let answer = serde_json::from_value(record(FIRST, "not-run")).unwrap();
    worker
        .complete(h.as_ref(), running, answer, &Cancel::default())
        .await
        .unwrap();
    let ended = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(ended["status"], "not-run");
    assert!(ended.get("admission").is_none(), "{ended}");
}

/// hgl-ai#6271, review 15010: a follower has the answer of its leader when a stop comes.
#[tokio::test(start_paused = true)]
async fn only_a_build_that_ends_as_passed_keeps_the_reason_of_an_unsaved_cache() {
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    for stopped in [false, true] {
        let (_, h) = hub();
        let row = record(SECOND, "running");
        h.doc_create(&key(SECOND), row.clone()).await.unwrap();
        let running = get(h.as_ref(), SECOND).await.unwrap();
        let mut leader: Summary = serde_json::from_value(record(FIRST, "pass")).unwrap();
        leader.cxx_cache_unsaved = Some("no space".into());
        let own = serde_json::from_value(row).unwrap();
        let answer = admit::answer(own, &leader, ReuseKind::Attached, h.clock().now());
        let cancel = Cancel::default();
        if stopped {
            cancel.cancel();
        }
        let done = worker.complete(h.as_ref(), running, answer, &cancel);
        done.await.unwrap();
        let ended = get(h.as_ref(), SECOND).await.unwrap().value;
        assert_eq!(ended["status"] == "pass", !stopped, "{ended}");
        assert_eq!(ended.get("cxx_cache_unsaved").is_none(), stopped, "{ended}");
    }
}

/// hgl-ai#3028, item 1
#[tokio::test(start_paused = true)]
async fn a_tree_removal_leaves_a_waiting_build_its_record() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await.with_admin(Arc::new(Activation));
    for (id, status) in [(FIRST, "pass"), (SECOND, "running"), (THIRD, "queued")] {
        let mut r = record(id, status);
        r["issue"] = 13.into();
        h.doc_create(&key(id), r).await.unwrap();
    }
    // SECOND freed its tree and waits for another task's build.
    let waiting = get(h.as_ref(), SECOND).await.unwrap();
    let place = "host-a=demo=13";
    let body =
        json!({"way":"tree-remove","item":{"id":place,"host":"host-a"},"reason":"stale place"});
    let ov = serde_json::from_value(body.clone()).unwrap();
    worker.way(h.clone(), &message(&body), &ov).await.unwrap();
    for (id, gone) in [(FIRST, true), (SECOND, false), (THIRD, false)] {
        let row = get(h.as_ref(), id).await.unwrap().value;
        assert_eq!(row["gone"] == true, gone, "{row}");
    }
    let leader: Summary = serde_json::from_value(record(FIRST, "pass")).unwrap();
    let own: Summary = serde_json::from_value(waiting.value.clone()).unwrap();
    let answer = admit::answer(own, &leader, ReuseKind::Attached, h.clock().now());
    worker
        .complete(h.as_ref(), waiting, answer, &Cancel::default())
        .await
        .unwrap();
    let row = get(h.as_ref(), SECOND).await.unwrap().value;
    assert_eq!(
        (&row["status"], &row["reused"]["from"]),
        (&"pass".into(), &FIRST.into())
    );
}

/// hgl-ai#3028, item 2: `builder.lock` does not cover another machine or root.
#[tokio::test(start_paused = true)]
async fn a_builder_that_lost_its_lane_leaves_queued_builds_to_the_successor() {
    let (memory, clock) = MemoryHub::scripted();
    let (memory, h) = on(memory);
    let roots = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let (first, second) = (worker(roots[0].path()).await, worker(roots[1].path()).await);
    let _busy = first.slots.acquire().await.unwrap();
    let _slot = second.slots.acquire().await.unwrap();
    let ownership = first.start(h.clone()).await.unwrap();
    let mut r = record(FIRST, "queued");
    r["head"] = "1".repeat(40).into();
    first.submit(h.clone(), r.clone()).await.unwrap();
    let next = second.start(h.clone()).await.unwrap();
    let error = ownership.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "successor took over");
    first.drained().await;
    let row = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["status"], "queued", "{row}");
    assert!(memory.stored().is_empty());
    // What the first is still asked goes to the second, which had looked at the queue.
    r["id"] = SECOND.into();
    // It is not accepted while the second may have missed it.
    memory.cut(&owner::late_doc("host-a"), 0);
    let mut submission = Box::pin(first.submit(h.clone(), r.clone()));
    assert!(submission.as_mut().now_or_never().is_none());
    clock.advance(chrono::Duration::from_std(first.lane.cfg.waits.get().result_retry).unwrap());
    assert!(!submission.await.unwrap().repeated);
    assert!(first.submit(h.clone(), r).await.unwrap().repeated);
    first.drained().await;
    let owner = second.generation.load(std::sync::atomic::Ordering::SeqCst);
    let mut late = h.doc_watch(&key(SECOND)).await.unwrap();
    while late.next().await.unwrap().unwrap().value["owner"] != owner {
        assert!(!next.is_finished());
    }
    assert!(second.active.lock().unwrap().contains_key(SECOND));
    next.abort();
}

/// hgl-ai#3028, item 2: the first builder has not heard of the takeover yet.
#[tokio::test(start_paused = true)]
async fn a_takeover_ends_the_writes_that_were_under_way() {
    let (_, h) = hub();
    let roots = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let (first, second) = (worker(roots[0].path()).await, worker(roots[1].path()).await);
    let _busy = first.slots.acquire().await.unwrap();
    let _slot = second.slots.acquire().await.unwrap();
    first.start(h.clone()).await.unwrap().abort();
    let mut r = record(FIRST, "queued");
    r["head"] = "1".repeat(40).into();
    h.doc_create(&key(FIRST), r).await.unwrap();
    let mut read = get(h.as_ref(), FIRST).await.unwrap();
    let next = second.start(h.clone()).await.unwrap();
    assert!(!first.fenced.is_cancelled());

    read.value["status"] = "running".into();
    let late = first.save(h.as_ref(), &mut read).await.unwrap_err();
    assert!(
        matches!(late.downcast_ref(), Some(HubError::Conflict { .. })),
        "{late}"
    );
    let failed = anyhow::anyhow!("a build error");
    let late = first
        .recover(h.as_ref(), FIRST, Some(&failed))
        .await
        .unwrap_err();
    assert_eq!(late.to_string(), "successor took over");
    assert!(first.lost(h.as_ref(), FIRST).await && !second.lost(h.as_ref(), FIRST).await);
    let row = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["status"], "queued", "{row}");
    next.abort();
}

/// hgl-ai#3028, item 2: the fence comes while a build is recovered, before the successor
/// has claimed its record.
#[tokio::test(start_paused = true)]
async fn a_fenced_builder_does_not_end_a_record_that_nobody_has_claimed() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    h.doc_create(&key(FIRST), record(FIRST, "running"))
        .await
        .unwrap();
    worker.fenced.cancel();
    let error = worker.recover(h.as_ref(), FIRST, None).await.unwrap_err();
    assert_eq!(error.to_string(), "successor took over");
    let row = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["status"], "running", "{row}");
}

/// hgl-ai#3028, item 2: the hub answers the look at the owner for the request, but not the
/// one for the job.
#[tokio::test(start_paused = true)]
async fn an_accepted_build_stays_queued_while_its_owner_cannot_be_read() {
    let clock = hgl_ai_kit::clock::ScriptedClock::at_epoch();
    let (armed, mut waits) = tokio::sync::mpsc::unbounded_channel();
    let memory = MemoryHub::new(Arc::new(Waits {
        clock: clock.clone(),
        armed,
    }));
    memory.grant("lane", "doc.builder.>");
    let h: Bus = Arc::new(memory.connect("lane"));
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let ownership = worker.start(h.clone()).await.unwrap();
    ownership.abort();
    // There is no tree here to list the checkouts.
    worker.slots.looked();
    let _busy = worker.slots.acquire().await.unwrap();
    let asked = memory.gate("get:doc.builder.owner.host-a");
    let mut r = record(FIRST, "queued");
    r["head"] = "1".repeat(40).into();
    let refuse = async {
        asked.reached().await;
        memory.reads("lane", &["doc.builder.build.>".into()]);
        asked.open();
    };
    tokio::join!(worker.submit(h.clone(), r), refuse).0.unwrap();
    let retry = chrono::Duration::seconds(30);
    let wait = async { while waits.recv().await.unwrap() != retry {} };
    tokio::select! {
        () = wait => {}
        () = worker.drained() => panic!("the build was given up"),
    }
    let row = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["status"], "queued", "{row}");

    memory.reads("lane", &["doc.builder.>".into()]);
    let mut rows = h.doc_watch(&key(FIRST)).await.unwrap();
    clock.advance(retry);
    let owner = worker.generation.load(std::sync::atomic::Ordering::SeqCst);
    let row = loop {
        let row = rows.next().await.unwrap().unwrap().value;
        if row["owner"] == owner {
            break row;
        }
    };
    assert_eq!(row["status"], "queued", "{row}");
}

/// A scripted clock that tells how long each wait is, once it is armed.
pub(super) struct Waits {
    pub(super) clock: hgl_ai_kit::clock::ScriptedClock,
    pub(super) armed: tokio::sync::mpsc::UnboundedSender<chrono::Duration>,
}

#[async_trait]
impl hgl_ai_kit::Clock for Waits {
    fn now(&self) -> hgl_ai_kit::clock::Time {
        self.clock.now()
    }
    async fn until(&self, time: hgl_ai_kit::clock::Time) {
        let _ = self.armed.send(time - self.clock.now());
        self.clock.until(time).await;
    }
}

/// A worker with a working tree, whose only wait of 30 seconds is the one before it looks
/// at the landings again.
struct Looks {
    _root: tempfile::TempDir,
    memory: MemoryHub,
    h: Bus,
    worker: Worker,
    clock: hgl_ai_kit::clock::ScriptedClock,
    waits: tokio::sync::mpsc::UnboundedReceiver<chrono::Duration>,
}

impl Looks {
    const LANDING: &str = "doc.builder.landing.demo.12";

    async fn new() -> Self {
        let clock = hgl_ai_kit::clock::ScriptedClock::at_epoch();
        let (armed, waits) = tokio::sync::mpsc::unbounded_channel();
        let memory = MemoryHub::new(Arc::new(Waits {
            clock: clock.clone(),
            armed,
        }));
        // An identity whose reads of the builder's documents the test can refuse.
        memory.grant("lane", "doc.builder.>");
        let h: Bus = Arc::new(memory.connect("lane"));
        let root = tempfile::tempdir().unwrap();
        // Tree works, so only a listing that fails needs a retry.
        let script = crate::lane::scripted::Script::default();
        script.tree.lock().unwrap().list = Some(json!([]));
        let file = root.path().join("host.toml");
        let others = "[builder.waits]\nreread = '1h'\nkept_retry = '1h'\nrules_retry = '1h'\nalive_every = '20m'\nalive_for = '1h'\n";
        std::fs::write(&file, others).unwrap();
        let mut cfg: crate::lane::Settings = serde_json::from_value(json!({"host":"host-a",
            "root":root.path(),"tree":"unused","checks":"unused",
            "toolchain":"example"}))
        .unwrap();
        cfg.script = Some(Arc::new(script));
        cfg.waits = crate::waits::Live::of(file);
        let worker = Worker::new(Lane::new(cfg).await.unwrap());
        Self {
            _root: root,
            memory,
            h,
            worker,
            clock,
            waits,
        }
    }

    /// A landing whose cleanup is still to be done.
    async fn save_landing(&self) {
        let row = json!({"repo":"demo","issue":12,"builds":[],"ended":true,"salvaged":true});
        self.h.doc_create(Self::LANDING, row).await.unwrap();
    }

    /// Once the next look is armed: it is then due.
    async fn next_look(&mut self) {
        let retry = chrono::Duration::seconds(30);
        while self.waits.recv().await.unwrap() != retry {}
        self.clock.advance(retry);
    }

    async fn done(&self) {
        let mut landing = self.h.doc_watch(Self::LANDING).await.unwrap();
        while landing.next().await.unwrap().unwrap().value["done"] != true {}
    }
}

/// hgl-ai#3028, item 3
#[tokio::test(start_paused = true)]
async fn a_failed_listing_of_the_landings_is_tried_again() {
    let mut site = Looks::new().await;
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    site.save_landing().await;
    site.memory.reads("lane", &["doc.builder.owner.>".into()]);
    site.worker.retry_landing.notify_one();
    site.next_look().await;
    // The refused listing arms the next one.
    let listing = ("lane".to_owned(), "doc.builder.landing.>".to_owned());
    site.next_look().await;
    assert!(site.memory.refused_reads().contains(&listing));
    site.memory.reads("lane", &["doc.builder.>".into()]);
    site.done().await;
    ownership.abort();
}

/// hgl-ai#3217: the listing that fails is the one of the start.
#[tokio::test(start_paused = true)]
async fn a_start_outlives_a_failed_listing_of_the_landings() {
    use faulty::{Fault, Faulty};
    let mut site = Looks::new().await;
    site.save_landing().await;
    let away = Faulty::at(&site.h, "hold", "doc.builder.landing.", Fault::Away, 1);
    let ownership = site.worker.start(away).await.unwrap();
    let row = site.h.doc_get(Looks::LANDING).await.unwrap().unwrap().value;
    assert!(row["done"].is_null(), "{row}");
    site.next_look().await;
    site.done().await;
    ownership.abort();
}

/// hgl-ai#3023
#[tokio::test(start_paused = true)]
async fn an_activation_during_a_main_build_leaves_its_end_answerable() {
    let (memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await.with_admin(Arc::new(Activation));
    let way = |body: Value| {
        let ov: Override = serde_json::from_value(body.clone()).unwrap();
        let m = message(&body);
        let (worker, h) = (worker.clone(), h.clone());
        async move { worker.way(h, &m, &ov).await }
    };
    let activate = json!({"way":"recipe","item":{"id":"demo"},"reason":"landed"});
    let mut build = record(FIRST, "queued");
    build["purpose"] = "artifact".into();
    build["head"] = "1".repeat(40).into();
    h.doc_create(&key(FIRST), build).await.unwrap();
    // The build is held just after it took its turn.
    let gate = memory.gate(&format!("wrote:{}", key(FIRST)));
    worker.dispatch(h.clone(), FIRST.into());
    gate.reached().await;
    let done = way(activate.clone()).await.unwrap();
    assert_eq!(done.after, Some(json!({"repo":"hgl-ai","unit":"demo"})));
    let end = way(json!({"way":"end","item":{"id":FIRST},"reason":"stop"}));
    let (ended, ()) = tokio::join!(end, async { gate.open() });
    let ended = ended.unwrap().after.unwrap();
    assert_eq!(ended["not_run_cause"], "ended", "{ended}");
    worker.drained().await;
    let done = way(activate).await.unwrap();
    assert_eq!(done.after, Some(json!({"repo":"hgl-ai","unit":"demo"})));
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
async fn replay_after_each_publication_and_ack_boundary() {
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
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
        assert!(publish(&h, &done, &worker.lane).await.is_err(), "{point}");
        memory.grant("builder", "note.>");
        publish(&h, &done, &worker.lane).await.unwrap();
        let calls: Vec<_> = memory.stored().iter().map(|s| s.subject.clone()).collect();
        assert_eq!(calls, ["evt.builder.built", "note.seat-a"], "{point}");
        assert_eq!(get(&h, FIRST).await.unwrap().value["published"], true);
    }
}

#[tokio::test(start_paused = true)]
async fn a_follower_yields_its_tree_before_the_fresh_build_starts() {
    let (_, h) = hub();
    h.doc_create(CLAIM, json!({"id":FIRST})).await.unwrap();
    let mut old = record(FIRST, "pass");
    old["replaced"] = json!({"by":SECOND});
    h.doc_create(&key(FIRST), old).await.unwrap();
    let waiting = record(THIRD, "running");
    let cancel = Cancel::default();
    let (released, observed) = tokio::sync::oneshot::channel();
    let running = Cancel::default();
    let follower = admit_while(
        None,
        h.as_ref(),
        &waiting,
        CLAIM,
        &cancel,
        &running,
        async {
            released.send(()).unwrap();
            Ok(())
        },
    );
    let fresh = async {
        observed.await.unwrap();
        h.doc_create(&key(SECOND), record(SECOND, "pass"))
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(follower, fresh);
    let Admitted::Answer(result, _) = result.unwrap() else {
        panic!("the fresh build answers")
    };
    assert_eq!(result.id, SECOND);
}

#[tokio::test(start_paused = true)]
async fn a_handover_leaves_a_follower_of_unstarted_work_to_the_successor() {
    // The leader is queued, or named by the replaced record and not written yet.
    for written in [true, false] {
        // The stop comes before the wait, or during it.
        for early in [true, false] {
            let (_, h) = hub();
            h.doc_create(CLAIM, json!({"id":FIRST})).await.unwrap();
            let mut old = record(FIRST, "pass");
            old["replaced"] = json!({"by":SECOND});
            h.doc_create(&key(FIRST), old).await.unwrap();
            if written {
                let mut fresh = record(SECOND, "queued");
                fresh.as_object_mut().unwrap().remove("fingerprint");
                h.doc_create(&key(SECOND), fresh).await.unwrap();
            }
            let follower = record(THIRD, "running");
            let (cancel, shutdown) = (Cancel::default(), Cancel::default());
            if early {
                shutdown.cancel();
            }
            let mut released = false;
            let waiting = admit_while(
                None,
                h.as_ref(),
                &follower,
                CLAIM,
                &cancel,
                &shutdown,
                async {
                    released = true;
                    Ok(())
                },
            );
            let answer = {
                tokio::pin!(waiting);
                if !early {
                    assert!(waiting.as_mut().now_or_never().is_none());
                    shutdown.cancel();
                }
                waiting.now_or_never().expect("the follower still waits")
            };
            assert!(matches!(answer.unwrap(), Admitted::Successor));
            assert!(released);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_handover_still_gives_a_follower_its_running_leaders_result() {
    let (_, h) = hub();
    h.doc_create(CLAIM, json!({"id":FIRST})).await.unwrap();
    let rev = h
        .doc_create(&key(FIRST), record(FIRST, "running"))
        .await
        .unwrap();
    let follower = record(SECOND, "running");
    let (cancel, shutdown) = (Cancel::default(), Cancel::default());
    let waiting = admit_while(
        None,
        h.as_ref(),
        &follower,
        CLAIM,
        &cancel,
        &shutdown,
        async { Ok(()) },
    );
    tokio::pin!(waiting);
    assert!(waiting.as_mut().now_or_never().is_none());
    shutdown.cancel();
    assert!(waiting.as_mut().now_or_never().is_none());
    h.doc_update(&key(FIRST), record(FIRST, "pass"), rev)
        .await
        .unwrap();
    let Admitted::Answer(result, how) = waiting.await.unwrap() else {
        panic!("the running build answers")
    };
    assert_eq!((result.id.as_str(), how), (FIRST, ReuseKind::Attached));
}

crate::integration_items!("src_service_tests.rs");

#[tokio::test(start_paused = true)]
async fn a_drain_records_new_builds_and_starts_them_on_resume() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let key_control = "doc.builder.control.host-a";
    let rev = h
        .doc_create(key_control, json!({"state":"draining"}))
        .await
        .unwrap();
    let r = record(FIRST, "queued");
    h.doc_create(&key(FIRST), r).await.unwrap();
    let mut d = get(h.as_ref(), FIRST).await.unwrap();
    let stop = Cancel::default();
    let claim = worker.claim(h.as_ref(), &mut d, &stop);
    tokio::pin!(claim);
    assert!(claim.as_mut().now_or_never().is_none());
    assert_eq!(
        get(h.as_ref(), FIRST).await.unwrap().value["status"],
        "queued"
    );
    h.doc_update(key_control, json!({"state":"active"}), rev)
        .await
        .unwrap();
    assert!(claim.await.unwrap().is_some());
    assert_eq!(
        get(h.as_ref(), FIRST).await.unwrap().value["status"],
        "running"
    );
}

#[tokio::test(start_paused = true)]
async fn a_drain_during_the_running_claim_keeps_the_job_queued() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let r = record(FIRST, "queued");
    h.doc_create(&key(FIRST), r).await.unwrap();
    let mut d = get(h.as_ref(), FIRST).await.unwrap();
    let permit = worker.slots.acquire().await.unwrap();
    let stop = Cancel::default();
    let claim = worker.claim(h.as_ref(), &mut d, &stop);
    tokio::pin!(claim);
    assert!(claim.as_mut().now_or_never().is_none());
    h.doc_create("doc.builder.control.host-a", json!({"state":"draining"}))
        .await
        .unwrap();
    drop(permit);
    assert!(claim.as_mut().now_or_never().is_none());
    assert_eq!(
        get(h.as_ref(), FIRST).await.unwrap().value["status"],
        "queued"
    );
    worker.quiesce();
    assert!(claim.await.unwrap().is_none());
    assert_eq!(
        get(h.as_ref(), FIRST).await.unwrap().value["status"],
        "queued"
    );
}

/// hgl-ai#4090: the stop comes while the hub writes that the build runs.
#[tokio::test(start_paused = true)]
async fn a_stop_during_the_running_claim_keeps_the_job_queued() {
    let (memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let r = record(FIRST, "queued");
    h.doc_create(&key(FIRST), r).await.unwrap();
    let mut d = get(h.as_ref(), FIRST).await.unwrap();
    let write = memory.gate(&format!("put:{}", key(FIRST)));
    let end = Cancel::default();
    let stop = async {
        write.reached().await;
        worker.close();
        write.open();
    };
    let (claimed, ()) = tokio::join!(worker.claim(h.as_ref(), &mut d, &end), stop);
    assert!(claimed.unwrap().is_none());
    let left = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(left["status"], "queued", "{left}");
    assert_eq!(worker.slots.available_permits(), 1);
}

/// hgl-ai#3877: position and words, as the builds before it leave the line.
#[tokio::test(start_paused = true)]
async fn queued_records_say_what_they_wait_for() {
    let (memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let mut docs = Vec::new();
    for (id, issue) in [(FIRST, 12), (SECOND, 12), (THIRD, 13)] {
        let mut r = record(id, "queued");
        r["issue"] = issue.into();
        h.doc_create(&key(id), r).await.unwrap();
        docs.push(get(h.as_ref(), id).await.unwrap());
    }
    let [first, second, third] = &mut docs[..] else {
        unreachable!()
    };
    let ends = [(); 3].map(|()| Cancel::default());
    let says = async |id: &str| {
        let r = get(h.as_ref(), id).await.unwrap().value;
        let reason = r["reason"].as_str().unwrap_or_default().to_owned();
        (r["queue_position"].as_u64(), reason)
    };
    assert_eq!(worker.slots.available_permits(), 1);
    let busy = worker.slots.acquire().await.unwrap();
    let mut one = Box::pin(worker.claim_as(h.as_ref(), first, &ends[0], 11));
    let mut two = Box::pin(worker.claim_as(h.as_ref(), second, &ends[1], 12));
    let mut three = Box::pin(worker.claim_as(h.as_ref(), third, &ends[2], 13));
    assert!(one.as_mut().now_or_never().is_none());
    assert!(two.as_mut().now_or_never().is_none());
    let tree = format!(
        "waits for the checkout of {FIRST} (queue order: ready) (ahead: ready 1; first by age at 20261218T173500Z)"
    );
    assert_eq!(says(SECOND).await, (Some(2), tree.clone()));
    // THIRD came last, but its checkout is free. The hub loses the reply to nothing here: it
    // refuses one write, which the next try makes good.
    memory.cut(&key(THIRD), 0);
    assert!(three.as_mut().now_or_never().is_none());
    assert_eq!(says(THIRD).await, (None, String::new()));
    assert!(two.as_mut().now_or_never().is_none());
    assert_eq!(
        says(SECOND).await,
        (
            Some(3),
            format!(
                "waits for the checkout of {FIRST} (queue order: ready) (ahead: ready 2; first by age at 20261218T173500Z)"
            )
        )
    );
    ends[0].cancel();
    assert!(one.await.is_err());
    assert!(three.as_mut().now_or_never().is_none());
    let (position, reason) = says(THIRD).await;
    assert_eq!(position, Some(2));
    assert!(reason.contains("host-a"), "{reason}");
    // The checkout of SECOND is free now, and it asked before THIRD.
    assert!(two.as_mut().now_or_never().is_none());
    assert_eq!(
        says(SECOND).await,
        (
            Some(1),
            "waits for its turn on host-a, which runs one build at a time (queue order: ready) (first by age at 20261218T173500Z)".to_owned()
        )
    );
    drop(busy);
    assert!(three.as_mut().now_or_never().is_none());
    drop(two.await.unwrap().unwrap());
    let (_tree, _slot) = three.await.unwrap().unwrap();
    assert_eq!(says(THIRD).await, (None, String::new()));
    let row = get(h.as_ref(), THIRD).await.unwrap().value;
    assert_eq!(row["status"], "running");
}

#[tokio::test(start_paused = true)]
async fn checkout_wait_precedes_a_capped_test_in_the_queue() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    worker.slots.resize(2, BTreeMap::from([("demo".into(), 1)]));
    let mut test = record(FIRST, "queued");
    test["purpose"] = "iterate".into();
    test["issue"] = 12.into();
    let mut gate = record(SECOND, "queued");
    gate["purpose"] = "gate".into();
    gate["asked"] = json!({"request":{"env":{"about":{"issue":13}}}});
    let busy_test = json!({"id":THIRD,"repo":"demo","purpose":"iterate"});
    let _busy = worker
        .slots
        .beside_build(Some(queue::tree(&gate)), THIRD, &busy_test);
    h.doc_create(&key(FIRST), test).await.unwrap();
    h.doc_create(&key(SECOND), gate).await.unwrap();
    let mut test = get(h.as_ref(), FIRST).await.unwrap();
    let mut gate = get(h.as_ref(), SECOND).await.unwrap();
    let end = Cancel::default();
    let mut a = Box::pin(worker.claim(h.as_ref(), &mut test, &end));
    let mut b = Box::pin(worker.claim(h.as_ref(), &mut gate, &end));
    assert!(a.as_mut().now_or_never().is_none());
    assert!(b.as_mut().now_or_never().is_none());
    assert!(a.as_mut().now_or_never().is_none());
    assert_eq!(
        get(h.as_ref(), SECOND).await.unwrap().value["queue_position"],
        1
    );
    assert_eq!(
        get(h.as_ref(), FIRST).await.unwrap().value["queue_position"],
        2
    );
}

/// hgl-ai#3139
#[tokio::test(start_paused = true)]
async fn a_gate_gets_the_first_free_place() {
    const LAST: &str = "20261218-163500-4c2a22";
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    worker.slots.resize(1, BTreeMap::from([("demo".into(), 2)]));
    // The first gate is of the task of a build that waits already.
    let asked = [
        (FIRST, "iterate", 1),
        (SECOND, "iterate", 2),
        (THIRD, "gate", 1),
        (LAST, "gate", 3),
    ];
    let mut docs = Vec::new();
    for (id, purpose, issue) in asked {
        let mut r = record(id, "queued");
        r["asked"] = json!({"request":{"env":{"about":{"repo":"demo","issue":issue}}}});
        r["purpose"] = purpose.into();
        h.doc_create(&key(id), r).await.unwrap();
        docs.push(get(h.as_ref(), id).await.unwrap());
    }
    let end = Cancel::default();
    assert_eq!(worker.slots.available_permits(), 1);
    let busy = worker.slots.acquire().await.unwrap();
    let mut claims = Vec::new();
    for d in &mut docs {
        let asked = worker.slots.number();
        claims.push(Box::pin(worker.claim_as(h.as_ref(), d, &end, asked)));
    }
    // The hub held up the job of the first gate, so the second is in line before it.
    for i in [0, 1, 3, 2] {
        assert!(claims[i].as_mut().now_or_never().is_none());
    }
    // FIRST needs the checkout that goes to THIRD.
    for (i, position) in [4, 3, 1, 2].into_iter().enumerate() {
        assert!(claims[i].as_mut().now_or_never().is_none());
        let r = get(h.as_ref(), asked[i].0).await.unwrap().value;
        assert_eq!(r["queue_position"], position);
        // No build has the checkout yet. THIRD asked later, but gets it first.
        let reason = r["reason"].as_str().unwrap();
        assert_eq!(
            reason
                == format!(
                    "waits for the checkout of {THIRD} (queue order: iterate) (ahead: gate 2, iterate 1; first by age at 20261218T173500Z)"
                ),
            i == 0,
            "{reason}"
        );
    }
    drop(busy);
    let order = [2, 3, 0, 1];
    for (n, &next) in order.iter().enumerate() {
        for &later in &order[n + 1..] {
            assert!(claims[later].as_mut().now_or_never().is_none());
        }
        let (_tree, _slot) = claims[next].as_mut().await.unwrap().unwrap();
    }
}

/// hgl-ai#3139: a build that has started keeps its checkout, and the place that is free
/// goes to a build that can use it.
#[tokio::test(start_paused = true)]
async fn a_gate_whose_checkout_is_in_use_holds_up_no_other_build() {
    let places = queue::Places::new(2);
    let end = Cancel::default();
    let task = |n: u64| Some(("demo".to_owned(), n));
    let first = places
        .both(1, rank::of("ready"), task(1), &end)
        .await
        .unwrap();
    let mut gate = Box::pin(places.both(2, rank::of("gate"), task(1), &end));
    assert!(gate.as_mut().now_or_never().is_none());
    assert!(places.asked().now_or_never().is_some());
    let other = places
        .both(3, rank::of("ready"), task(2), &end)
        .await
        .unwrap();
    drop(other);
    drop(first);
    assert!(gate.await.is_ok());
}

/// hgl-ai#3139: a gate that cannot start changes the order of no other build.
#[tokio::test(start_paused = true)]
async fn a_gate_whose_checkout_is_in_use_moves_no_other_build() {
    let places = queue::Places::new(2);
    let end = Cancel::default();
    let task = |n: u64| Some(("demo".to_owned(), n));
    let running = places
        .both(1, rank::of("ready"), task(1), &end)
        .await
        .unwrap();
    let busy = places.acquire().await.unwrap();
    let mut iterate = Box::pin(places.both(2, rank::of("iterate"), task(2), &end));
    let mut artifact = Box::pin(places.both(3, rank::of("iterate"), None, &end));
    let mut gate = Box::pin(places.both(4, rank::of("gate"), task(1), &end));
    assert!(iterate.as_mut().now_or_never().is_none());
    assert!(artifact.as_mut().now_or_never().is_none());
    assert!(gate.as_mut().now_or_never().is_none());
    drop(busy);
    assert!(gate.as_mut().now_or_never().is_none());
    assert!(artifact.as_mut().now_or_never().is_none());
    let started = iterate.await.unwrap();
    // As soon as its checkout is free the gate passes even the earlier artifact.
    drop(running);
    assert!(artifact.as_mut().now_or_never().is_none());
    let gate = gate.await.unwrap();
    drop(started);
    assert!(artifact.await.is_ok());
    drop(gate);
}

/// hgl-ai#3139: a gate goes first only among the builds that wait for its checkout.
#[tokio::test(start_paused = true)]
async fn a_gate_that_waits_for_a_checkout_is_shown_before_the_builds_of_its_task() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let mut worker = worker(root.path()).await;
    worker.slots = queue::Places::new(3);
    worker.slots.resize(3, BTreeMap::from([("demo".into(), 1)]));
    let end = Cancel::default();
    let task = |n: u64| Some(("demo".to_owned(), n));
    let mut running = Vec::new();
    let unit = queue::tree(&json!({"purpose":"artifact","repo":"demo","unit":"demo"}));
    for (asked, tree) in [(1, task(1)), (2, unit), (3, task(2))] {
        let build = worker.slots.both(asked, rank::of("iterate"), tree, &end);
        running.push(build.await.unwrap());
    }
    // The artifact waits for the earlier build of its unit.
    let asked = [
        (FIRST, "iterate", 1),
        (SECOND, "artifact", 9),
        (THIRD, "gate", 2),
        ("20261218-163500-4c2a22", "gate", 1),
    ];
    let mut docs = Vec::new();
    for (id, purpose, issue) in asked {
        let mut r = record(id, "queued");
        r["asked"] = json!({"request":{"env":{"about":{"repo":"demo","issue":issue}}}});
        r["purpose"] = purpose.into();
        h.doc_create(&key(id), r).await.unwrap();
        docs.push(get(h.as_ref(), id).await.unwrap());
    }
    let mut claims = Vec::new();
    for (n, d) in (4..).zip(&mut docs) {
        claims.push(Box::pin(worker.claim_as(h.as_ref(), d, &end, n)));
    }
    let mut shown = async |waiting: usize| {
        // The first look joins the line, and the second sees all that have joined.
        for _ in 0..2 {
            for claim in &mut claims[..waiting] {
                assert!(claim.as_mut().now_or_never().is_none());
            }
        }
        let mut positions = Vec::new();
        for (id, ..) in &asked[..waiting] {
            let r = get(h.as_ref(), id).await.unwrap().value;
            positions.push(r["queue_position"].as_u64().unwrap());
        }
        positions
    };
    assert_eq!(shown(2).await, [1, 2]);
    assert_eq!(shown(3).await, [1, 2, 3]);
    assert_eq!(shown(4).await, [4, 2, 3, 1]);
    for (id, kind, _) in [asked[0], asked[3]] {
        let row = get(h.as_ref(), id).await.unwrap().value;
        let reason = format!("waits for the checkout of demo#1 (queue order: {kind}");
        assert!(crate::render::status(&row).contains(&reason), "{row}");
        assert!(crate::render::list(&[row]).contains(&reason));
    }
}

#[tokio::test(start_paused = true)]
async fn a_second_activation_does_not_overtake_a_build_waiting_on_the_first() {
    let places = queue::Places::new(1);
    let end = Cancel::default();
    let lent = places.try_activation().unwrap();
    assert!(places.try_activation().is_none());
    let row = json!({"id":FIRST,"purpose":"ready","issue":12,"repo":"demo"});
    let mut waits = Box::pin(places.for_build(&row, &end));
    assert!(waits.as_mut().now_or_never().is_none());
    drop(lent);
    let _second = places.try_activation().unwrap();
    assert!(waits.await.is_ok());
}

/// hgl-ai#3877: the hub wrote what a queued build waits for and its reply was lost.
#[tokio::test(start_paused = true)]
async fn a_lost_reply_to_a_statement_ends_no_build() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    h.doc_create(&key(FIRST), record(FIRST, "queued"))
        .await
        .unwrap();
    let mut d = get(h.as_ref(), FIRST).await.unwrap();
    let mut stated = d.value.clone();
    stated["queue_position"] = 1.into();
    h.doc_update(&d.name, stated, d.revision).await.unwrap();
    let mut row = Row::of(&mut d);
    let state = |r: &mut Value| r["queue_position"] = 2.into();
    assert!(!worker.state(h.as_ref(), &mut row, state).await);
    assert!(worker.state(h.as_ref(), &mut row, state).await);
    let saved = get(h.as_ref(), FIRST).await.unwrap();
    assert_eq!(saved.value["queue_position"], 2);
    assert_eq!(saved.revision, d.revision);

    // A successor's record is not written, however often it is tried.
    let mut taken = saved.value;
    taken["owner"] = 9.into();
    h.doc_update(&d.name, taken.clone(), d.revision)
        .await
        .unwrap();
    worker
        .generation
        .store(8, std::sync::atomic::Ordering::SeqCst);
    let mut row = Row::of(&mut d);
    for _ in 0..3 {
        let state = |r: &mut Value| r["queue_position"] = 3.into();
        assert!(!worker.state(h.as_ref(), &mut row, state).await);
    }
    assert_eq!(get(h.as_ref(), FIRST).await.unwrap().value, taken);
}

/// hgl-ai#3877
#[tokio::test(start_paused = true)]
async fn a_restart_leaves_no_step_running_and_no_place_in_the_queue() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let mut r = record(FIRST, "running");
    r["queue_position"] = 2.into();
    r["total_steps"] = 3.into();
    r["steps"] = json!([{"name":"lint","status":"pass"},{"name":"test","status":"running"}]);
    h.doc_create(&key(FIRST), r).await.unwrap();
    worker.recover(h.as_ref(), FIRST, None).await.unwrap();
    let r = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(r["reason"], "builder restarted");
    assert_eq!(r["steps"][0]["status"], "pass");
    assert_eq!(r["steps"][1]["status"], "stopped");
    assert!(r["queue_position"].is_null() && r["total_steps"].is_null());
}

// v2 tests/jobs.rs, using the document and request boundary.
#[tokio::test(start_paused = true)]
async fn a_malformed_id_is_refused_and_writes_nothing() {
    let (_, h) = hub();
    let dir = tempfile::tempdir().unwrap();
    let worker = worker(&dir.path().join("builder")).await;
    let bad = record("../escaped", "queued");
    assert!(worker.submit(h.clone(), bad).await.is_err());
    assert!(records(h.as_ref()).await.unwrap().is_empty());
    assert!(!dir.path().join("escaped").exists());
}

#[tokio::test(start_paused = true)]
async fn a_finished_id_is_not_replayed_for_another_request() {
    let (memory, h) = hub();
    let dir = tempfile::tempdir().unwrap();
    let worker = worker(dir.path()).await;
    let mut first = record(FIRST, "pass");
    first["asked"] = json!({"request":{"env":{"seat":"seat-a"},"body":{"head":"a".repeat(40)}}});
    let rev = h.doc_create(&key(FIRST), first.clone()).await.unwrap();
    let mut retry = first.clone();
    retry["asked"]["request"]["env"]["reply"] = "_INBOX.new".into();
    assert!(worker.submit(h.clone(), retry).await.unwrap().repeated);
    for (field, value) in [("head", "b".repeat(40)), ("notify", "seat-b".into())] {
        let mut other = first.clone();
        other["asked"]["request"]["body"][field] = value.into();
        assert!(worker.submit(h.clone(), other).await.is_err());
    }
    let kept = get(h.as_ref(), FIRST).await.unwrap();
    assert_eq!(kept.value, first);
    assert_eq!(kept.revision, rev);
    assert!(memory.stored().is_empty());
}

pub(super) async fn log_fixture(root: &std::path::Path, h: &dyn Hub, bytes: &[u8]) -> Worker {
    let worker = worker(root).await;
    let mut row = record(FIRST, "pass");
    // Synthetic packing has no separate log.
    row["steps"] = json!([{"name":"check","status":"pass","wall_ms":1,"log":"check.log",
        "artifacts":["artifacts/check/report"]},{"name":"pack","status":"pass","wall_ms":0}]);
    let dir = root.join("logs").join(FIRST);
    let artifacts = root.join("artifacts").join(FIRST).join("check");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&artifacts).unwrap();
    std::fs::write(artifacts.join("report"), "report").unwrap();
    std::fs::write(dir.join("check.log"), bytes).unwrap();
    worker.lane.remember_log(FIRST, &dir).unwrap();
    crate::store::write_final(&dir, &serde_json::from_value(row.clone()).unwrap()).unwrap();
    h.doc_create(&key(FIRST), row).await.unwrap();
    worker
}

async fn log_read(
    worker: &Worker,
    h: &dyn Hub,
    step: &str,
    bytes: Option<&str>,
) -> Result<Vec<u8>> {
    let kind = if step.starts_with("artifacts/") {
        "req.builder.artifact"
    } else {
        "req.builder.log"
    };
    let reply = worker
        .local_read(
            h,
            kind,
            &json!({"id":FIRST,"step":step,"bytes":bytes}),
            false,
        )
        .await?;
    Ok(STANDARD.decode(reply.value.unwrap()["data"].as_str().unwrap())?)
}

#[tokio::test(start_paused = true)]
async fn default_log_skips_pack_and_bounds_expanding_redactions() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let mut data = b"seed=s\n".repeat(9000);
    data.extend_from_slice(b"diagnostic\xff\n");
    let worker = log_fixture(root.path(), h.as_ref(), &data).await;
    let got = worker
        .local_read(
            h.as_ref(),
            "req.builder.log",
            &json!({"id":FIRST,"step":null}),
            false,
        )
        .await
        .unwrap();
    let bytes = STANDARD
        .decode(got.value.unwrap()["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(bytes.len(), crate::log::MAX as usize);
    assert!(bytes.starts_with(b"[redacted]"));
    let result = log_read(&worker, h.as_ref(), "check", Some("63000-64000"))
        .await
        .unwrap();
    assert_eq!(result, b"diagnostic?\n");
}

#[tokio::test(start_paused = true)]
async fn log_ranges_are_bounded() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = log_fixture(root.path(), h.as_ref(), &vec![b'x'; 100_000]).await;
    for bytes in [Some("0-999999"), None] {
        assert_eq!(
            log_read(&worker, h.as_ref(), "check", bytes)
                .await
                .unwrap()
                .len(),
            64 << 10
        );
    }
}

#[tokio::test(start_paused = true)]
async fn only_the_local_tester_can_opt_in_to_a_file() {
    use std::os::unix::fs::MetadataExt;
    let memory = MemoryHub::scripted().0;
    memory.rights(&crate::rights(true));
    let h = memory.connect("builder.host-a");
    let root = tempfile::tempdir().unwrap();
    let builder = root.path().canonicalize().unwrap();
    let worker = log_fixture(&builder, &h, b"").await;
    let file = builder.join("artifacts").join(FIRST).join("check/report");
    let mut ask = message(&json!({"id":FIRST,"step":"artifacts/check/report","bytes":"0-999999"}));
    ask.env.kind = "req.builder.artifact".into();
    ask.env.host = Some("host-a".into());
    ask.env.sender = "tester.host-a".into();
    let read = async |m: &Message| worker.read(&h, m).await.unwrap().value.unwrap();
    assert_eq!(read(&ask).await["data"], STANDARD.encode("report"));
    ask.body["local"] = true.into();
    let offer = read(&ask).await;
    let meta = file.metadata().unwrap();
    assert_eq!(
        offer,
        json!({"path":file,"size":6,
        "mode":meta.mode() & 0o777,"dev":meta.dev(),"ino":meta.ino()})
    );
    for sender in ["tester.host-b", "operator", "tester", "deploy.host-a"] {
        ask.env.sender = sender.into();
        let v = read(&ask).await;
        assert!(v.get("path").is_none());
        assert_eq!(v["data"], STANDARD.encode("report"));
    }
    std::fs::write(&file, vec![1; 800_000]).unwrap();
    for (large, bytes, size) in [
        (false, json!("0-999999"), 64 << 10),
        (true, json!(null), 64 << 10),
        (true, json!("0-524288"), 512 << 10),
        (true, json!("0-999999"), 756 << 10),
        (true, json!("774144-999999"), 800_000 - (756 << 10)),
    ] {
        ask.body["large"] = large.into();
        ask.body["bytes"] = bytes;
        let data = read(&ask).await;
        assert_eq!(
            STANDARD
                .decode(data["data"].as_str().unwrap())
                .unwrap()
                .len(),
            size
        );
    }
    ask.env.sender = "tester.host-a".into();
    std::fs::write(&file, b"").unwrap();
    ask.body["bytes"] = "0-65536".into();
    let first = read(&ask).await;
    assert_eq!(first["path"], json!(file));
    assert_eq!(first["size"], 0);
    ask.body["bytes"] = "65536-131072".into();
    let later = read(&ask).await;
    assert!(later.get("path").is_none());
    assert_eq!(later["data"], "");
    assert_eq!(later["size"], 0);
    ask.body["bytes"] = "0-65536".into();
    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(root.path().join("logs").join(FIRST).join("check.log"), file)
        .unwrap();
    assert!(worker.read(&h, &ask).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn artifact_reads_walk_from_the_configured_root() {
    let (_, h) = hub();
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let root = base.join("builder");
    let worker = log_fixture(&base.join("builder/"), h.as_ref(), b"").await;
    let ask = json!({"id":FIRST,"step":"artifacts/check/report","bytes":"0-3","local":true});
    let read = |local| worker.local_read(h.as_ref(), "req.builder.artifact", &ask, local);
    let artifacts = root.join("artifacts");
    let build = artifacts.join(FIRST);
    let check = build.join("check");
    let moved = dir.path().join("moved");
    for path in [&artifacts, &build, &check, &root] {
        std::fs::rename(path, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, path).unwrap();
        for local in [true, false] {
            assert!(read(local).await.is_err(), "{path:?}, local={local}");
        }
        std::fs::remove_file(path).unwrap();
        std::fs::rename(&moved, path).unwrap();
    }

    // An alias above the configured root still permits the normal byte
    // read, but must never turn into a canonicalized offer.
    std::fs::rename(&base, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &base).unwrap();
    let reply = read(true).await.unwrap().value.unwrap();
    assert!(reply.get("path").is_none());
    assert_eq!(reply["data"], STANDARD.encode("rep"));
}

#[tokio::test(start_paused = true)]
async fn log_access_is_limited_to_summary_steps_and_artifacts() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = log_fixture(root.path(), h.as_ref(), b"abcdef").await;
    assert_eq!(
        log_read(&worker, h.as_ref(), "check", Some("1-4"))
            .await
            .unwrap(),
        b"bcd"
    );
    let report = "artifacts/check/report";
    assert_eq!(
        log_read(&worker, h.as_ref(), report, None).await.unwrap(),
        b"report"
    );
    for path in ["status.json", "../status.json", "artifacts/check/other"] {
        assert!(log_read(&worker, h.as_ref(), path, None).await.is_err());
    }
    let file = root
        .path()
        .join("artifacts")
        .join(FIRST)
        .join("check/report");
    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(
        root.path().join("logs").join(FIRST).join("status.json"),
        file,
    )
    .unwrap();
    assert!(log_read(&worker, h.as_ref(), report, None).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_log_that_is_not_there_is_refused_with_the_names_of_those_that_are() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = log_fixture(root.path(), h.as_ref(), b"abcdef").await;
    // `pack` is a step without a log.
    for step in ["compile", "pack"] {
        let why = log_read(&worker, h.as_ref(), step, None).await.unwrap_err();
        assert_eq!(
            why.to_string(),
            format!("no log {step:?}: the steps with a log are check")
        );
    }
}

/// hgl-ai#4334
#[tokio::test(start_paused = true)]
async fn a_worker_reads_the_logs_of_its_own_task_alone() {
    const RELEASE: &str = "20261218-163500-4c2a22";
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = log_fixture(root.path(), h.as_ref(), b"abcdef").await;
    // FIRST is of task 40, and the others have its work as their answer.
    let mut first = get(h.as_ref(), FIRST).await.unwrap();
    first.value["issue"] = 40.into();
    h.doc_update(&first.name, first.value, first.revision)
        .await
        .unwrap();
    for (id, purpose) in [(SECOND, "ready"), (THIRD, "artifact"), (RELEASE, "release")] {
        let mut r = record(id, "pass");
        r["purpose"] = purpose.into();
        r["issue"] = 12.into();
        r["reused"] = json!({"from":FIRST});
        h.doc_create(&key(id), r).await.unwrap();
    }
    let ask = async |sender: &str, draft: Draft| {
        let (env, body) = draft.stamp(sender, &*h.clock());
        let m = json!({"env":env,"body":body}).to_string();
        let m = Message::decode(m.as_bytes(), hgl_ai_kit::Place::new("REQ", 1)).unwrap();
        let reply = worker.request(h.clone(), &m).await?;
        let data = reply.value.unwrap()["data"].as_str().unwrap().to_owned();
        Ok::<_, anyhow::Error>(STANDARD.decode(data)?)
    };
    let log = |id: &str| Draft::new("req.builder.log", json!({"id":id,"step":"check"}));
    let task = |repo: &str, issue| Seat::Worker {
        role: "impl".into(),
        repo: repo.into(),
        issue,
    };
    for (repo, issue, id, served) in [
        ("demo", 40, FIRST, true),
        ("demo", 12, SECOND, true),
        ("demo", 12, FIRST, false),
        ("demo", 40, SECOND, false),
        ("other", 12, SECOND, false),
        ("demo", 12, THIRD, false),
        ("demo", 12, RELEASE, false),
    ] {
        let draft = log(id).from_parts(task(repo, issue), "implementor");
        match ask("bridge.host-a", draft).await {
            Ok(data) => assert!(served && data == b"abcdef", "{repo}#{issue} {id}"),
            Err(why) => {
                let why = why.to_string();
                assert!(!served, "{why}");
                assert!(why.contains(&format!("your task {repo}#{issue},")), "{why}");
                assert!(why.contains("the ID of the task's own build"), "{why}");
            }
        }
    }
    let topic = Seat::Topic {
        name: "design".into(),
        repo: "demo".into(),
        issue: 12,
    };
    for (sender, draft) in [
        ("bridge.host-a", log(FIRST).from_parts(topic, "designer")),
        ("bridge.host-a", log(FIRST).from_seat("desk", "controller")),
        ("operator", log(FIRST)),
    ] {
        assert_eq!(ask(sender, draft).await.unwrap(), b"abcdef");
    }
    // The check is of the logs alone.
    let artifact = json!({"id":FIRST,"step":"artifacts/check/report"});
    let draft = Draft::new("req.builder.artifact", artifact);
    let draft = draft.from_parts(task("demo", 12), "implementor");
    assert_eq!(ask("bridge.host-a", draft).await.unwrap(), b"report");
}

#[tokio::test(start_paused = true)]
async fn macos_remote_is_refused_before_connect_or_advertisement() {
    let dir = tempfile::tempdir().unwrap();
    let cfg=serde_json::from_value(json!({"host":"host-a","root":dir.path(),"tree":"unused","checks":"unused","toolchain":"example",
       "remote":{"platform":"macos","dialect":"sh","ssh":"unused","arch":"aarch64","alias":"mac","root":"work"}})).unwrap();
    let err = Lane::new(cfg).await.err().unwrap();
    assert!(err.to_string().contains("macOS builder must run locally"));
}

#[test]
fn release_takes_each_local_unit_once() {
    let list = json!({"release":[
        {"platform":[
            {"name":"linux-arm64","units":["foreign"]},
            {"name":"macos-x86_64","units":["other"]},
            {"name":"macos-arm64","units":["one","release","two","one"]}
        ]},
        {"platform":[{"name":"macos-arm64","units":["two","three"]}]}
    ]});
    assert_eq!(
        release_units(&list, "macos", "aarch64").unwrap(),
        ["one", "two", "three"]
    );
    assert_eq!(release_units(&list, "macos", "x86_64").unwrap(), ["other"]);
}

#[tokio::test(start_paused = true)]
async fn publication_fills_missing_change_metadata_from_the_build() {
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    for (purpose, asked, status) in [
        ("artifact", json!({"event":{"id":"landed"}}), "pass"),
        (
            "artifact",
            json!({"request":{"env":{"id":"ask"}}}),
            "not-run",
        ),
        ("release", json!({"request":{"env":{"id":"ask"}}}), "pass"),
    ] {
        let (memory, h) = hub();
        let mut build = record(FIRST, status);
        build["head"] = "1".repeat(40).into();
        build["purpose"] = purpose.into();
        build["asked"] = asked;
        h.doc_create(&key(FIRST), build.clone()).await.unwrap();
        publish(h.as_ref(), &build, &worker.lane).await.unwrap();
        let event = memory.stored()[0].decode().unwrap();
        let about = event.env.about.unwrap();
        assert_eq!(about.repo.as_deref(), Some("demo"));
        assert_eq!(about.head.as_deref(), build["head"].as_str());
        assert_eq!(
            about.ask.as_deref(),
            build["asked"]["request"]["env"]["id"].as_str()
        );
    }
}

#[cfg(feature = "integration")]
async fn check_salvage(contracts: Contracts, action: &str, decision_first: bool, restart: bool) {
    use std::{fs, path::Path};
    let (memory, h) = hub();
    if action == "closed" {
        ended_once((&memory, h.as_ref()), ("demo", 12)).await;
    }
    let place = tempfile::tempdir().unwrap();
    let root = place.path().canonicalize().unwrap();
    let tree = root.join("tree");
    std::fs::write(
        root.join("list.json"),
        r#"[{"key":"host-a=demo=12","life":0}]"#,
    )
    .unwrap();
    std::os::unix::fs::symlink(
        Path::new("tests/support/tree").canonicalize().unwrap(),
        &tree,
    )
    .unwrap();
    let cfg: crate::lane::Settings = serde_json::from_value(json!({"host":"host-a","root":root,
        "tree":tree,"checks":"unused","toolchain":"example"}))
    .unwrap();
    let ctx = Ctx {
        unit: "builder".into(),
        hub: h.clone(),
    };
    let mut builder = Builder::new(
        contracts,
        Worker::new(Lane::new(cfg.clone()).await.unwrap()),
    );
    let mut gate = record(FIRST, "pass");
    gate["purpose"] = "gate".into();
    gate["asked"]["request"]["env"]["about"] = json!({"repo":"demo","issue":12,"pr":34});
    gate["published"] = true.into();
    gate["started_at"] = "20261201T120000Z".into();
    let gate = placed(h.as_ref(), gate).await;
    h.doc_create(&key(FIRST), gate).await.unwrap();
    let artifacts = root.join("artifacts").join(FIRST);
    fs::create_dir_all(&artifacts).unwrap();
    let logs = root.join("logs").join(FIRST);
    builder.jobs.lane.remember_log(FIRST, &logs).unwrap();

    let play = |example: &str| {
        let ex: Value = serde_json::from_str(example).unwrap();
        fs::write(root.join("remove.json"), ex["result"].to_string()).unwrap();
        fs::write(root.join("remove.exit"), ex["exit"].to_string()).unwrap();
        ex["result"].clone()
    };
    play(include_str!(
        "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/not-on-forge.json"
    ));
    let next = if action == "closed" { 2 } else { 1 };
    let mut decision = decided((&memory, h.as_ref()), action, ("demo", 12), next).await;
    let more = json!({"rule":"end","to":null,"reason":"task ended","candidates":[]});
    let body = decision.body.as_object_mut().unwrap();
    body.extend(more.as_object().unwrap().clone());
    let mut events = vec![decision];
    if action == "landed" {
        let mut landed: Value = serde_json::from_str(include_str!(
            "../../../../contracts/lander/evt.lander.landed.v1.examples/ok/by-rules.json"
        ))
        .unwrap();
        landed["env"]["about"]["repo"] = "demo".into();
        landed["env"]["about"]["issue"] = 12.into();
        landed["env"]["about"]["pr"] = 34.into();
        landed["body"]["units"] = json!([]);
        let place = hgl_ai_kit::Place::new("EVT", 1);
        events.push(Message::decode(landed.to_string().as_bytes(), place).unwrap());
        if !decision_first {
            events.reverse();
        }
    }
    for message in &events {
        assert_eq!(builder.handle(&ctx, message).await, Handled::Done);
        assert_eq!(builder.handle(&ctx, message).await, Handled::Done);
        builder.jobs.remove_saved(h.as_ref()).await;
    }
    let landing = "doc.builder.landing.demo.12";
    assert_eq!(
        h.doc_get(landing).await.unwrap().unwrap().value["waiting_for_salvage"],
        true
    );
    if restart {
        builder.jobs = Worker::new(Lane::new(cfg).await.unwrap());
        let ownership = builder.jobs.start(h.clone()).await.unwrap();
        ownership.abort();
    }
    assert_eq!(
        fs::read_to_string(root.join("removed")).unwrap(),
        "host-a=demo=12\n"
    );
    assert_eq!(builder.jobs.lane.log_dir(FIRST).unwrap(), logs);
    assert!(artifacts.exists());
    let doc = get(h.as_ref(), FIRST).await.unwrap();
    assert_ne!(doc.value["gone"], true);
    assert_ne!(doc.value["removed"], true);

    let saved = play(include_str!(
        "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/removed-with-salvage.json"
    ));
    let mut request: Value = serde_json::from_str(include_str!(
        "../../../../contracts/builder/override.builder.v2.examples/ok/tree-remove.json"
    ))
    .unwrap();
    request["body"]["item"]["id"] = "host-a=demo=12".into();
    let message = Message::decode(
        &serde_json::to_vec(&request).unwrap(),
        hgl_ai_kit::hub::Place::new("REQ", 1),
    )
    .unwrap();
    let ov = serde_json::from_value(message.body.clone()).unwrap();
    let WayOutcome::Done(change) = builder.way(&ctx, &message, &ov).await else {
        panic!("salvage refused")
    };
    assert_eq!(change.after, Some(saved));
    assert!(
        fs::read_to_string(root.join("removed"))
            .unwrap()
            .ends_with("host-a=demo=12 --salvage\n")
    );
    assert_eq!(get(h.as_ref(), FIRST).await.unwrap().value["gone"], true);

    assert_eq!(get(h.as_ref(), FIRST).await.unwrap().value["removed"], true);
    assert_eq!(
        h.doc_get(landing).await.unwrap().unwrap().value["done"],
        true
    );
    assert!(!artifacts.exists());
}

/// A reader of v1 would take a step that the plan left out for one that ran.
#[tokio::test(start_paused = true)]
async fn a_result_with_a_comparison_or_a_plan_goes_out_as_v2() {
    let roots = hosts::examples::Examples::new();
    let mut contracts = Contracts::open(&roots.roots()).unwrap();
    let gate = include_str!(
        "../../../../contracts/builder/doc.builder.build.v2.examples/ok/gate-test-plan.json"
    );
    let ready = include_str!(
        "../../../../contracts/builder/doc.builder.build.v2.examples/ok/ready-test-plan.json"
    );
    let gate: Value = serde_json::from_str(gate).unwrap();
    // The Ready of a control seat, which has a name and no parts.
    let mut control: Value = serde_json::from_str(ready).unwrap();
    control.as_object_mut().unwrap().remove("notify_parts");
    control["notify"] = "desk".into();
    let env = control["asked"]["request"]["env"].as_object_mut().unwrap();
    env.remove("seat_parts");
    env.insert("seat".into(), "desk".into());
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    for whole in [gate, control] {
        for (gone, v) in [
            (&[][..], 2),
            (&["compared"], 2),
            (&["test_plan"], 2),
            (&PLAN, 1),
        ] {
            for status in ["pass", "not-run"] {
                let mut row = whole.clone();
                row["status"] = status.into();
                row["reason"] = "ended".into();
                for k in gone {
                    row.as_object_mut().unwrap().remove(*k);
                }
                let (memory, h) = hub();
                let name = key(field(&row, "id").unwrap());
                h.doc_create(&name, row.clone()).await.unwrap();
                publish(h.as_ref(), &row, &worker.lane).await.unwrap();
                let [event] = &memory.stored()[..] else {
                    panic!("{:?}", memory.sent_calls());
                };
                let event = event.decode().unwrap();
                let contract = format!("{}.v{}", event.env.kind, event.env.v);
                let errors = contracts.check(&contract, &event.to_json());
                assert!(errors.is_empty(), "{contract}: {errors:?}");
                if status == "pass" {
                    assert_eq!(contract, format!("evt.builder.built.v{v}"), "{gone:?}");
                    assert!(PLAN.iter().all(|k| event.body[*k] == row[*k]));
                } else {
                    assert_eq!(contract, "evt.builder.not_run.v1");
                    assert!(PLAN.iter().all(|k| event.body[*k].is_null()));
                }
            }
        }
    }
}

/// hgl-ai#3595: a gate answers for its own `full`, and only from a pass with a plan.
#[tokio::test(start_paused = true)]
async fn a_whole_repositorys_ready_answers_a_gate_with_its_plan() {
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let (head, main) = ("a".repeat(40), "b".repeat(40));
    let ask = |unit: &str, full: Value| json!({"repo":"demo","unit":unit,"head":head,"purpose":"ready","full":full});
    let of = |unit: &str, full| {
        w.lane
            .ready_key(&ask(unit, full), &main, &Value::Null)
            .unwrap()
    };
    assert_eq!(of("demo", Value::Null), of("demo", true.into()));
    let k = of("repository", Value::Null);
    assert_eq!(k, of("repository", false.into()));
    assert_ne!(k, of("repository", true.into()));
    let input = w
        .lane
        .ready_input(&ask("repository", Value::Null), &main, &Value::Null);
    use sha2::{Digest, Sha256};
    let input = input.unwrap();
    // The second is from before a build had the pins of its commit (hgl-ai#4140).
    for old in [
        json!(["ready.v2", input]),
        json!(["ready.v3", input, {"plan":1,"full":false}]),
    ] {
        assert_ne!(k, hex::encode(Sha256::digest(old.to_string())));
    }

    std::fs::create_dir_all(root.path().join("artifacts").join(FIRST)).unwrap();
    let (_, h) = hub();
    let mut proof = record(FIRST, "pass");
    proof["unit"] = "repository".into();
    proof["ready_key"] = k.into();
    proof["compared"] = main.clone().into();
    h.doc_create(&key(FIRST), proof).await.unwrap();
    for (full, answers) in [(false, true), (true, false)] {
        let mut gate = record(SECOND, "running");
        gate["base"] = main.clone().into();
        gate["asked"] = json!({"request":{"body":ask("repository", full.into())}});
        let answer = w.ready_gate(h.as_ref(), &gate).await.unwrap();
        assert_eq!(answer.is_some(), answers);
    }

    let mut gate = record(SECOND, "running");
    gate["base"] = main.clone().into();
    gate["asked"] = json!({"request":{"body":ask("repository", false.into())}});
    // A matching stored key cannot override a deferral in either file.
    let original = get(h.as_ref(), FIRST).await.unwrap();
    for rows in ["steps", "test_plan"] {
        let mut marked = original.value.clone();
        marked[rows] =
            json!([{"name":"slow","trigger_skip":"trigger-mismatch","left_for":"train"}]);
        if rows == "steps" {
            marked[rows][0]["status"] = "skipped".into();
        }
        let revision = get(h.as_ref(), FIRST).await.unwrap().revision;
        h.doc_update(&key(FIRST), marked, revision).await.unwrap();
        assert!(w.ready_gate(h.as_ref(), &gate).await.unwrap().is_none());
    }
    let revision = get(h.as_ref(), FIRST).await.unwrap().revision;
    let mut alias = original.value.clone();
    alias["id"] = THIRD.into();
    alias["reused"] = json!({"from":FIRST,"host":"host-a","how":"pass"});
    let mut stale = original.value;
    stale["ready_key"] = Value::Null;
    stale["compared"] = "c".repeat(40).into();
    h.doc_update(&key(FIRST), stale, revision).await.unwrap();
    h.doc_create(&key(THIRD), alias).await.unwrap();
    assert!(w.ready_gate(h.as_ref(), &gate).await.unwrap().is_none());
}

/// hgl-ai#2913: a Ready pass stored before base markers bound Ready reuse
/// may cover a marked recipe with no prepared base. At the same head and
/// main it answers no gate; a pass under the current policy still does.
#[tokio::test(start_paused = true)]
async fn a_ready_pass_from_before_the_base_policy_answers_no_gate() {
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let (head, main) = ("a".repeat(40), "b".repeat(40));
    let ready = json!({"repo":"demo","unit":"demo","head":head,"purpose":"ready"});
    use sha2::{Digest, Sha256};
    let input = w.lane.ready_input(&ready, &main, &Value::Null).unwrap();
    let key_of = |input: Value| hex::encode(Sha256::digest(input.to_string()));
    let old = key_of(input.clone());
    // From before a build had the pins of its commit (hgl-ai#4140).
    let old_pins = key_of(json!(["ready.v3", input]));
    let before_batch_check = key_of(json!(["ready.v4", input]));
    let before_external_batch_check = key_of(json!(["ready.v5", input]));
    let before_integration_lint = key_of(json!(["ready.v6", input]));
    let current = w.lane.ready_key(&ready, &main, &Value::Null).unwrap();
    assert!(old != current && old_pins != current);
    let mut gate = record(SECOND, "running");
    gate["purpose"] = "gate".into();
    gate["base"] = main.clone().into();
    gate["asked"] = json!({"request":{"body":
        {"repo":"demo","unit":"demo","head":head,"base":main,"purpose":"gate"}}});
    std::fs::create_dir_all(root.path().join("artifacts").join(FIRST)).unwrap();
    let (_, h) = hub();
    let h = h.as_ref();
    let name = key(FIRST);
    for (stored, answers) in [
        (old, false),
        (old_pins, false),
        (before_batch_check, false),
        (before_external_batch_check, false),
        (before_integration_lint, false),
        (current.clone(), true),
    ] {
        let mut proof = record(FIRST, "pass");
        proof["ready_key"] = stored.into();
        owner::replace(h, &name, proof).await.unwrap();
        let answer = w.ready_gate(h, &gate).await.unwrap();
        assert_eq!(answer.is_some(), answers);
    }
    // Older Ready passes could reuse an iterate build under the same fingerprint.
    let mut test = record(FIRST, "pass");
    test["purpose"] = "iterate".into();
    owner::replace(h, &name, test).await.unwrap();
    let mut proof = record(THIRD, "pass");
    proof["ready_key"] = current.into();
    proof["reused"] = json!({"from":FIRST,"host":"host-a","how":"pass"});
    h.doc_create(&key(THIRD), proof).await.unwrap();
    assert!(w.ready_gate(h, &gate).await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn a_running_builder_takes_up_changed_waits_and_shows_them() {
    let (memory, clock) = MemoryHub::scripted();
    memory.rights(&crate::rights(false));
    let h: Bus = Arc::new(memory.connect("builder"));
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("host.toml");
    let set = |waits: &str| std::fs::write(&file, format!("[builder.waits]\n{waits}")).unwrap();
    let start = async |h: &Bus| {
        let mut cfg: crate::lane::Settings = serde_json::from_value(
            json!({"host":"host-a","root":root.path().join("root"),"tree":"unused","checks":"unused","toolchain":"example"}),
        )
        .unwrap();
        cfg.waits = crate::waits::Live::of(file.clone());
        let worker = Worker::new(Lane::for_shell(cfg).await.unwrap());
        let task = worker.start(h.clone()).await.unwrap();
        (worker, task)
    };
    let watch = h.doc_watch(&waits_doc("host-a")).await.unwrap();
    let mut watch = watch.map(|doc| {
        let mut shown = doc.unwrap().value;
        let owner = shown.as_object_mut().unwrap().remove("owner");
        assert!(owner.unwrap().is_i64());
        shown
    });

    set("kept_retry = '1h'");
    let (worker, task) = start(&h).await;
    let shown = watch.next().await.unwrap();
    let first = json!({"reread":"30s","kept_retry":"3600s","owner_retry":"30s","build_limit":"0s","fetch_main":"600s","remote_grace":"10s",
        "step_output":"5s","cap_grace":"25s","alive_every":"30s","alive_for":"120s","ready_placement":false,"ready_ask":"30s","warm_wait":"300s","absent_for":"2700s","rules_retry":"30s",
        "result_retry":"15s","reply_kept":"30s","look_retry":"30s","claim_look":"120s","claim_late":"3600s","author_wait":"0s","author_late":"1800s","left_look":"600s","left_measure":"21600s","artifact_copy":"60s",
        "artifact_retry":"5s","fault_known":"604800s","standby_return":"2s",
        "keep_limit":"86400s","keep_sweep":"60s","transfer_idle":"300s","kept_bytes":68_719_476_736u64,"artifact_cache":16,"reply_refusals":5,"reply_sweep_floor":1000,"progress_per_minute":4});
    assert_eq!(shown, json!({ "in_force": first, "host_file": first }));

    // A wait that runs takes up the change, without a restart.
    let retry = worker.clone();
    let clock_now = h.clock();
    let kept = tokio::spawn(async move {
        let waits = &retry.lane.cfg.waits;
        waits.pause(clock_now.as_ref(), |w| w.kept_retry).await;
    });
    tokio::task::yield_now().await;
    set("kept_retry = '30s'\nbuild_limit = '40m'\nprogress_per_minute = 2");
    clock.advance(chrono::Duration::seconds(30));
    let shown = watch.next().await.unwrap();
    let good = json!({"reread":"30s","kept_retry":"30s","owner_retry":"30s","build_limit":"2400s","fetch_main":"600s","remote_grace":"10s",
        "step_output":"5s","cap_grace":"25s","alive_every":"30s","alive_for":"120s","ready_placement":false,"ready_ask":"30s","warm_wait":"300s","absent_for":"2700s","rules_retry":"30s",
        "result_retry":"15s","reply_kept":"30s","look_retry":"30s","claim_look":"120s","claim_late":"3600s","author_wait":"0s","author_late":"1800s","left_look":"600s","left_measure":"21600s","artifact_copy":"60s",
        "artifact_retry":"5s","fault_known":"604800s","standby_return":"2s",
        "keep_limit":"86400s","keep_sweep":"60s","transfer_idle":"300s","kept_bytes":68_719_476_736u64,"artifact_cache":16,"reply_refusals":5,"reply_sweep_floor":1000,"progress_per_minute":2});
    assert_eq!(shown, json!({ "in_force": good, "host_file": good }));
    kept.await.unwrap();

    set("kept_retry = '0s'");
    clock.advance(chrono::Duration::seconds(30));
    let bad = json!({"in_force":good,"host_file":good,"refused":"waits.kept_retry is not from 1s to 3600s"});
    assert_eq!(watch.next().await.unwrap(), bad);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    // So does a builder that starts with the bad table.
    let (_worker, task) = start(&h).await;
    assert_eq!(watch.next().await.unwrap(), bad);
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn a_checkout_is_kept_when_the_ended_build_cannot_be_published() {
    let (memory, _) = MemoryHub::scripted();
    let h = memory.connect("builder");
    let root = tempfile::tempdir().unwrap();
    let kept = |worker: &Worker| worker.kept.has(FIRST);
    for (id, taking) in [(FIRST, true), (SECOND, false)] {
        let mut row = record(id, "running");
        if taking {
            row["taking_tree"] = true.into();
        }
        h.doc_create(&key(id), row).await.unwrap();
        let first = worker(root.path()).await;
        let d = get(&h, id).await.unwrap();
        assert!(!kept(&first));
        memory.cut("evt.builder.not_run", 0);
        first.finish(&h, d, Some("ended")).await.unwrap_err();
        let row = get(&h, id).await.unwrap().value;
        assert_eq!(row["status"], "not-run");
        assert!(row["published"].is_null());
        assert_eq!(kept(&first), taking);
        // A restart finds it in the ended row.
        let next = worker(root.path()).await;
        memory.cut("evt.builder.not_run", 0);
        next.recover(&h, id, None).await.unwrap_err();
        assert_eq!(kept(&next), taking);
    }
}

#[tokio::test(start_paused = true)]
async fn priority_and_age_survive_rejoining_the_queue() {
    let (memory, clock) = MemoryHub::scripted();
    let (memory, h) = on(memory);
    let root = tempfile::tempdir().unwrap();
    let state = memory.connect("state");
    state
        .doc_create(
            "doc.state.task.demo.2",
            json!({"repo":"demo","issue":2,"priority":true}),
        )
        .await
        .unwrap();
    let start = h.clock().now();
    for (id, issue, purpose) in [
        (FIRST, 1, "ready"),
        (SECOND, 2, "ready"),
        (THIRD, 3, "gate"),
    ] {
        let mut r = record(id, "queued");
        r["purpose"] = purpose.into();
        r["asked"] = json!({"request":{"env":{"about":{"issue":issue}}}});
        r["started_at"] = utc_stamp(h.clock().now()).into();
        h.doc_create(&key(id), r).await.unwrap();
        clock.advance(chrono::Duration::minutes(1));
    }
    let end = Cancel::default();
    for restart in [false, true] {
        let worker = worker(root.path()).await;
        let busy = worker.slots.acquire().await.unwrap();
        let mut docs = Vec::new();
        for id in [FIRST, SECOND, THIRD] {
            docs.push(get(h.as_ref(), id).await.unwrap());
        }
        let mut claims: Vec<_> = docs
            .iter_mut()
            .map(|d| Box::pin(worker.claim(h.as_ref(), d, &end)))
            .collect();
        for claim in &mut claims {
            assert!(claim.as_mut().now_or_never().is_none());
        }
        let check = async |id: &str, pos: u64, rule: &str| {
            let row = get(h.as_ref(), id).await.unwrap().value;
            assert_eq!(row["queue_position"], pos, "{row}");
            assert!(crate::render::status(&row).contains(rule), "{row}");
            assert!(crate::render::list(&[row]).contains(rule));
        };
        if !restart {
            for claim in &mut claims {
                assert!(claim.as_mut().now_or_never().is_none());
            }
            check(FIRST, 3, "queue order: ready)").await;
            check(SECOND, 2, "queue order: ready, priority").await;
            check(THIRD, 1, "queue order: gate").await;
            clock.advance(start + chrono::Duration::minutes(59) - h.clock().now());
            continue;
        }
        assert!(claims[0].as_mut().now_or_never().is_none());
        check(FIRST, 3, "queue order: ready)").await;
        clock.advance(chrono::Duration::minutes(1));
        assert!(claims[0].as_mut().now_or_never().is_none());
        check(FIRST, 1, "waited 60 min").await;
        drop(busy);
        assert!(claims[2].as_mut().now_or_never().is_none());
        drop(claims[0].as_mut().await.unwrap());
        drop(claims[2].as_mut().await.unwrap());
        drop(claims[1].as_mut().await.unwrap());
    }
}

/// A worker beside the priority task 2 of `demo`.
async fn with_priority_task(memory: &MemoryHub) -> (tempfile::TempDir, Worker) {
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let task = json!({"repo":"demo","issue":2,"priority":true});
    let state = memory.connect("state");
    let made = state.doc_create("doc.state.task.demo.2", task).await;
    made.unwrap();
    (root, worker)
}

/// The hub may or may not have the last statement of the queue, so the record is read again.
#[tokio::test(start_paused = true)]
async fn a_lost_statement_of_the_queue_leaves_the_rank_of_the_grant() {
    let (memory, h) = hub();
    let (_root, worker) = with_priority_task(&memory).await;
    let mut r = record(FIRST, "queued");
    r["asked"] = json!({"request":{"env":{"about":{"issue":2}}}});
    h.doc_create(&key(FIRST), r).await.unwrap();
    let mut d = get(h.as_ref(), FIRST).await.unwrap();
    let busy = worker.slots.acquire().await.unwrap();
    let end = Cancel::default();
    let mut claim = Box::pin(worker.claim(h.as_ref(), &mut d, &end));
    memory.cut(&key(FIRST), 0);
    assert!(claim.as_mut().now_or_never().is_none());
    let row = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_ne!(row["rank"]["priority"], true, "{row}");
    drop(busy);
    drop(claim.await.unwrap().unwrap());
    let row = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["status"], "running");
    assert_eq!(row["rank"]["priority"], true, "{row}");
}

/// The wait counts from when the hub took the request, or the `again` of a build that is
/// asked again. A sender's clock can be wrong either way.
#[tokio::test(start_paused = true)]
async fn the_hub_dates_an_ask_and_not_its_sender() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    worker.quiesce();
    let now = h.clock().now();
    let old = record(FIRST, "not-run");
    h.doc_create(&key(FIRST), old.clone()).await.unwrap();
    let ms = chrono::Duration::milliseconds;
    for (n, (skew, taken, original, want)) in [
        (-90, Some(now - ms(1500)), None, now - ms(1500)),
        (90, Some(now - ms(1500)), None, now - ms(1500)),
        // The hub's clock is ahead of this host's.
        (-90, Some(now + ms(1500)), None, now + ms(1500)),
        // A carried original acceptance time wins over the copy's own.
        (
            -90,
            Some(now - ms(100)),
            Some(now - ms(5000)),
            now - ms(5000),
        ),
        (-90, None, None, now),
    ]
    .into_iter()
    .enumerate()
    {
        let id = &format!("20261218-170000-00000{n}");
        let mut m = message(&json!({}));
        m.env.time = now + chrono::Duration::minutes(skew);
        if let Some(at) = taken {
            m.place = m.place.with_accepted_at(at);
        }
        if let Some(at) = original {
            m = m.with_original_accepted_at(at);
        }
        let mut r = json!({"purpose":"ready"});
        date(h.as_ref(), &m, &mut r);
        assert_eq!(rank::of_record(&r).asked, Some(want), "{id}");
        let again = worker.again_as(h.clone(), &m, &old, "again", id.clone());
        again.await.unwrap();
        let again = get(h.as_ref(), id).await.unwrap().value;
        assert_eq!(rank::of_record(&again).asked, Some(want), "{id}");
    }
}

#[test]
fn a_move_keeps_the_age_of_a_record_without_a_rank() {
    let old = json!({"purpose":"ready","started_at":"20261218T163500Z"});
    let mut next = json!({"purpose":"ready","started_at":"20261218T173500Z",
        "rank":{"class":"ready","asked":"2026-12-18T17:35:00Z"}});
    absent::keep(&old, &mut next);
    assert_eq!(next["started_at"], old["started_at"]);
    assert_eq!(rank::of_record(&next), rank::of_record(&old));
}

/// hgl-ai#8247: its steps wait by this rank, so it has the priority without a wait too.
#[tokio::test(start_paused = true)]
async fn a_build_that_starts_at_once_records_the_rank_of_its_ask() {
    let (memory, clock) = MemoryHub::scripted();
    let (memory, h) = on(memory);
    let (_root, worker) = with_priority_task(&memory).await;
    let asked = h.clock().now();
    for (id, issue) in [(FIRST, 1), (SECOND, 2)] {
        let request = json!({"env":{"about":{"issue":issue}},
            "body":{"id":id,"repo":"demo","unit":"unit","purpose":"ready"}});
        let r = worker.initial(h.as_ref(), id, json!({ "request": request }));
        h.doc_create(&key(id), r).await.unwrap();
    }
    clock.advance(chrono::Duration::minutes(5));
    let end = Cancel::default();
    for (id, priority) in [(FIRST, false), (SECOND, true)] {
        let mut d = get(h.as_ref(), id).await.unwrap();
        let claim = worker.claim(h.as_ref(), &mut d, &end).await;
        drop(claim.unwrap().unwrap());
        let row = get(h.as_ref(), id).await.unwrap().value;
        assert_eq!(row["status"], "running");
        let rank = rank::of_record(&row);
        assert_eq!((rank.class.as_str(), rank.priority), ("ready", priority));
        assert_eq!(rank.asked, Some(asked));
    }
}

#[tokio::test(start_paused = true)]
async fn landed_artifacts_take_priority_from_the_landing_issue() {
    let (memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let busy = worker.slots.acquire().await.unwrap();
    memory
        .connect("state")
        .doc_create(
            "doc.state.task.demo.42",
            json!({"repo":"demo","issue":42,"priority":true}),
        )
        .await
        .unwrap();
    let artifact = async |id: &str, unit: &str, issue: u64| {
        let body = json!({"id":id,"repo":"demo","unit":unit,"purpose":"artifact"});
        let asked = json!({"event":{"kind":"evt.lander.landed","id":id,"body":body}});
        let mut r = worker.initial(h.as_ref(), id, asked);
        r["landing"] = issue.into();
        r["landing_seq"] = issue.into();
        h.doc_create(&key(id), r).await.unwrap();
        get(h.as_ref(), id).await.unwrap()
    };
    let mut first = artifact(FIRST, "one", 41).await;
    let mut second = artifact(SECOND, "two", 42).await;
    let end = Cancel::default();
    let mut ordinary = Box::pin(worker.claim(h.as_ref(), &mut first, &end));
    let mut priority = Box::pin(worker.claim(h.as_ref(), &mut second, &end));
    assert!(ordinary.as_mut().now_or_never().is_none());
    assert!(priority.as_mut().now_or_never().is_none());
    let row = get(h.as_ref(), SECOND).await.unwrap().value;
    assert_eq!(row["queue_position"], 1);
    assert!(crate::render::status(&row).contains("queue order: artifact, priority"));
    drop(busy);
    assert!(ordinary.as_mut().now_or_never().is_none());
    drop(priority.await.unwrap().unwrap());
    drop(ordinary.await.unwrap().unwrap());
}
