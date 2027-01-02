//! Two processes of the unit run until the drain. Either can answer.
use super::*;

const PIN: &str = "req.rules.set";

struct Answer {
    id: Option<&'static str>,
    ok: bool,
    /// The detail of a check that is OK. Of the old process, why its handoff failed.
    detail: Option<&'static str>,
    /// The field of `health.v1`.
    standby: Option<bool>,
    /// Another process of the new version starts just before this answer.
    starts: Option<&'static str>,
    /// How many seconds it takes.
    takes: i64,
}
const fn says(id: &'static str, ok: bool) -> Answer {
    Answer {
        id: Some(id),
        ok,
        detail: None,
        standby: None,
        starts: None,
        takes: 0,
    }
}
/// As state answers beside the one that it replaces.
const fn stands_by(id: &'static str) -> Answer {
    Answer {
        detail: Some("standby: reading"),
        ..field(id, true)
    }
}
/// As one answers that has the field.
const fn field(id: &'static str, standby: bool) -> Answer {
    Answer {
        standby: Some(standby),
        ..says(id, true)
    }
}

async fn as_service(f: &Fleet) {
    f.seed_builder().await;
    let h = f.hub("deploy");
    let mut doc = h.doc_get(HOST).await.unwrap().unwrap();
    doc.value["services"] = json!(["builder"]);
    h.doc_update(HOST, doc.value, doc.revision).await.unwrap();
}

async fn up(f: &Fleet, id: &str, version: &str) {
    start(f, id, Some(version)).await;
}

async fn start(f: &Fleet, id: &str, commit: Option<&str>) {
    let mut up = example("common/up.v1.examples/ok/started")["body"].clone();
    up.as_object_mut().unwrap().remove("running_commit");
    if let Some(commit) = commit {
        up["running_commit"] = json!(commit);
    }
    up["boot"] = json!(BOOT);
    up["host"] = json!("demo");
    up["id"] = json!(id);
    f.check("up.v1", &up);
    let up = Draft::new("evt.builder.up", up);
    f.hub("builder").publish(up).await.unwrap();
}

// Play both processes behind the one consumer that they share. The last
// answer repeats. Returns how often deploy asked.
async fn apply(f: &Fleet, p: &Plan, local: &Fake, answers: &[Answer]) -> usize {
    let builder = f.hub("builder");
    let mut stream = builder.requests("builder").await.unwrap();
    let mut asked = 0;
    let play = async {
        loop {
            let delivery = stream.next().await.unwrap().unwrap();
            let m = delivery.message.as_ref().unwrap();
            assert_eq!(m.env.kind, "req.builder.health");
            let a = &answers[asked.min(answers.len() - 1)];
            if let Some(id) = a.starts {
                up(f, id, MAIN).await;
            }
            if let Some((_, clock)) = f.memory.as_ref().filter(|_| a.takes > 0) {
                clock.advance(chrono::Duration::seconds(a.takes));
            }
            let name = if a.ok { "healthy" } else { "a-failed-check" };
            let mut health = example(&format!("common/health.v1.examples/ok/{name}"));
            if let Some(id) = a.id {
                health["id"] = json!(id);
            }
            if let Some(detail) = a.detail {
                let (name, level) = match a.id {
                    Some("old") => ("handoff", "warn"),
                    _ => ("picture", "ok"),
                };
                let check = json!({"name":name,"level":level,"detail":detail});
                health["checks"].as_array_mut().unwrap().push(check);
            }
            if let Some(standby) = a.standby {
                health["standby"] = json!(standby);
            }
            match a.id {
                Some("new") => health["running_commit"] = json!(MAIN),
                Some("kept") => health["running_commit"] = json!(OLD),
                Some("unstamped") => {
                    health.as_object_mut().unwrap().remove("running_commit");
                }
                _ => {}
            }
            asked += 1;
            builder
                .answer(m, Reply::value(health).body(&m.env.id))
                .await
                .unwrap();
            delivery.ack().await.unwrap();
        }
    };
    tokio::select! {
        r = f.apply(p, local) => r.unwrap(),
        () = play => {}
    }
    asked
}

async fn verifying(f: &Fleet) -> (Plan, Fake) {
    as_service(f).await;
    let local = Fake::new(false);
    let p = f.tick().await;
    f.apply(&p, &local).await.unwrap();
    assert_eq!(state(f).await, "verifying");
    up(f, "new", MAIN).await;
    (f.tick().await, local)
}

/// Of a unit as state is.
async fn taking_over(f: &Fleet) -> (Plan, Fake) {
    let (p, mut local) = verifying(f).await;
    local.takes_over = true;
    (p, local)
}

async fn state(f: &Fleet) -> String {
    let report = f.report().await;
    report["units"]["builder"]["state"].as_str().unwrap().into()
}

async fn installed(f: &Fleet) -> Value {
    f.report().await["units"]["builder"]["installed"].clone()
}

// The restored process is another one again, with a start of its own.
async fn restored(f: &Fleet, local: &Fake, answers: &[Answer]) -> usize {
    restored_as(f, local, Some(OLD), answers).await
}

async fn restored_as(f: &Fleet, local: &Fake, commit: Option<&str>, answers: &[Answer]) -> usize {
    assert_eq!(state(f).await, "restoring");
    start(f, "restored", commit).await;
    let p = f.tick().await;
    let (asked, pin) = tokio::join!(
        async {
            let asked = apply(f, &p, local, answers).await;
            // Checked here: a host left broken never asks for the pin.
            assert_eq!(
                (state(f).await.as_str(), installed(f).await),
                ("idle", json!(OLD))
            );
            asked
        },
        f.answer("rules", PIN, json!({"changed":1}))
    );
    assert_eq!(pin.body["value"]["version"], OLD);
    asked
}

#[tokio::test(start_paused = true)]
async fn a_failing_new_process_is_rolled_back_though_the_old_one_answers_first() {
    let (f, running) = memory().await;
    let (p, local) = verifying(&f).await;
    let asked = apply(&f, &p, &local, &[says("old", true), says("new", false)]).await;
    assert_eq!(asked, 2);
    let asked = restored(&f, &local, &[says("new", false), says("restored", true)]).await;
    assert_eq!(asked, 2);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_healthy_new_process_is_kept_though_a_stuck_old_one_answers_first() {
    let (f, running) = memory().await;
    let (p, local) = verifying(&f).await;
    let answers = [says("old", false), says("old", false), says("new", true)];
    assert_eq!(apply(&f, &p, &local, &answers).await, 3);
    assert_eq!(
        (state(&f).await.as_str(), installed(&f).await),
        ("idle", json!(MAIN))
    );
    assert_eq!(*local.calls.lock().unwrap(), ["check", "install"]);
    running.stop().await.unwrap();
}

/// The old process hands over later, so it works on through the roll and its roll-back, and
/// its own `up` is from before both.
#[tokio::test(start_paused = true)]
async fn an_old_process_that_was_kept_proves_the_roll_back_without_a_new_start() {
    for ok in [true, false] {
        let (f, running) = memory().await;
        up(&f, "kept", OLD).await;
        let (p, mut local) = verifying(&f).await;
        local.alone = true;
        // The two after the first were on their way when that process was ended. The second
        // of them does not say what it runs, which is no proof.
        let answers = [
            says("new", false),
            says("new", true),
            says("unstamped", true),
            says("kept", ok),
        ];
        let play = apply(&f, &p, &local, &answers);
        if !ok {
            assert_eq!(play.await, 4);
            assert_eq!(state(&f).await, "broken");
            running.stop().await.unwrap();
            continue;
        }
        let pin = f.answer("rules", PIN, json!({"changed":1}));
        let (asked, pin) = tokio::join!(play, pin);
        assert_eq!((asked, &pin.body["value"]["version"]), (4, &json!(OLD)));
        assert_eq!(state(&f).await, "idle");
        assert_eq!(installed(&f).await, OLD);
        assert_eq!(*local.proved.lock().unwrap(), None);
        running.stop().await.unwrap();
    }
}

/// The first try to end the new process fails. What the helper sees counts once it is done,
/// and the next version rolls over the process that was kept.
#[tokio::test(start_paused = true)]
async fn a_kept_process_is_proved_after_a_late_clean_up_and_can_be_rolled_again() {
    let (f, running) = memory().await;
    up(&f, "kept", OLD).await;
    let (p, mut local) = verifying(&f).await;
    local.alone = true;
    *local.unsettled.lock().unwrap() = 1;
    assert_eq!(apply(&f, &p, &local, &[says("new", false)]).await, 1);
    assert_eq!(state(&f).await, "rolling_back");
    let answers = [says("kept", true)];
    let (asked, _) = tokio::join!(
        apply(&f, &p, &local, &answers),
        f.answer("rules", PIN, json!({"changed":1}))
    );
    assert_eq!((asked, state(&f).await.as_str()), (1, "idle"));
    assert!(f.tick().await.flight.is_none());

    f.pin(&[]).await; // Lift the rollback pin before the next landing.
    let (build, run) = ("20261219-100000-aaaaaa", "20261219-100001-aaaaaa");
    limits::land_next(&f, "builder", build, run).await;
    let p = f.tick().await;
    let op = p.flight.as_ref().expect("the next roll").op();
    assert_eq!((op.build.as_str(), op.prior.as_str()), (build, OLD));
    let next = op.version.clone();
    f.apply(&p, &local).await.unwrap();
    assert_eq!(state(&f).await, "verifying");
    up(&f, "next", &next).await;
    let p = f.tick().await;
    // What was seen in the roll before says nothing here.
    let answers = [says("kept", true), says("next", true)];
    assert_eq!(apply(&f, &p, &local, &answers).await, 2);
    assert_eq!(installed(&f).await, json!(next));
    running.stop().await.unwrap();
}

/// A process that was told to stop works on past the time that a failing helper has. The
/// agent asks until it has ended, and one failure right after that is not the last one.
#[tokio::test(start_paused = true)]
async fn a_roll_back_waits_for_work_that_takes_longer_than_the_health_limit() {
    let (f, running) = memory().await;
    up(&f, "kept", OLD).await;
    let (p, mut local) = verifying(&f).await;
    local.alone = true;
    *local.pending.lock().unwrap() = 3;
    *local.unsettled.lock().unwrap() = 1;
    apply(&f, &p, &local, &[says("new", false)]).await;
    for _ in 0..2 {
        assert_eq!(state(&f).await, "rolling_back");
        in_stage_for(&f, 400).await;
        f.apply(&p, &local).await.unwrap();
    }
    assert_eq!(*local.pending.lock().unwrap(), 0);
    f.apply(&p, &local).await.unwrap();
    assert_eq!(*local.unsettled.lock().unwrap(), 0);
    assert_eq!(state(&f).await, "rolling_back");
    let answers = [says("kept", true)];
    let (asked, _) = tokio::join!(
        apply(&f, &p, &local, &answers),
        f.answer("rules", PIN, json!({"changed":1}))
    );
    assert_eq!((asked, state(&f).await.as_str()), (1, "idle"));
    assert_eq!(installed(&f).await, OLD);
    // The report has the whole of it.
    let seconds = f.report().await["units"]["builder"]["seconds"]["rollback"].clone();
    assert!(seconds.as_u64().unwrap() >= 800, "{seconds}");
    running.stop().await.unwrap();
}

/// The roll-back of an earlier order left a kept process. This order breaks before it began.
#[tokio::test(start_paused = true)]
async fn what_was_seen_for_one_order_repairs_no_other() {
    let (f, mut running) = memory().await;
    up(&f, "kept", OLD).await;
    as_service(&f).await;
    let h = f.hub("deploy");
    let mut doc = h.doc_get(HOST).await.unwrap().unwrap();
    let unit = &mut doc.value["units"]["builder"];
    unit["alone"] = json!("an-earlier-order");
    unit["switch_seq"] = json!(1_000_000);
    h.doc_update(HOST, doc.value, doc.revision).await.unwrap();
    let local = Fake::new(false);
    let base = local.image.lock().unwrap().clone();
    let p = f.tick().await;
    *local.image.lock().unwrap() = Inspection::Complete {
        installed: Image {
            version: MAIN.into(),
            build: BUILD.into(),
        },
        previous: None,
    };
    f.apply(&p, &local).await.unwrap();
    assert_eq!(state(&f).await, "broken");
    *local.image.lock().unwrap() = base;
    let flight = p.flight.as_ref().unwrap().id();
    ends::asked(&f, &mut running, "e1", flight).await;
    let p = f.tick().await;
    assert_eq!(apply(&f, &p, &local, &[says("kept", true)]).await, 0);
    f.tick().await;
    let refused = ends::outcome(&f, &mut running, "e1", flight).await;
    let why = refused["refusal"].as_str().unwrap();
    assert!(why.contains("did not start since the switch"), "{why}");
    running.stop().await.unwrap();
}

/// The new process may still run, so the health of the old one ends nothing.
#[tokio::test(start_paused = true)]
async fn a_failed_clean_up_leaves_the_repair_to_a_new_start() {
    let (f, mut running) = memory().await;
    up(&f, "kept", OLD).await;
    let (p, mut local) = verifying(&f).await;
    local.alone = true;
    *local.unsettled.lock().unwrap() = usize::MAX;
    // Of an earlier roll-back, before the clock was set back. It gives this one no time.
    let h = f.hub("deploy");
    let mut doc = h.doc_get(HOST).await.unwrap().unwrap();
    let unit = &mut doc.value["units"]["builder"];
    unit["works_us"] = json!(unit["since_us"].as_i64().unwrap() + 36_000_000_000);
    h.doc_update(HOST, doc.value, doc.revision).await.unwrap();
    apply(&f, &p, &local, &[says("new", false)]).await;
    assert_eq!(state(&f).await, "rolling_back");
    in_stage_for(&f, 300).await;
    f.apply(&p, &local).await.unwrap();
    assert_eq!(state(&f).await, "broken");
    let flight = p.flight.as_ref().unwrap().id();
    ends::asked(&f, &mut running, "e1", flight).await;
    let p = f.tick().await;
    assert_eq!(apply(&f, &p, &local, &[says("kept", true)]).await, 0);
    f.tick().await;
    let refused = ends::outcome(&f, &mut running, "e1", flight).await;
    let why = refused["refusal"].as_str().unwrap();
    assert!(why.contains("did not start since the switch"), "{why}");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_drain_is_told_which_process_was_proved() {
    let (f, running) = memory().await;
    let (p, local) = verifying(&f).await;
    apply(&f, &p, &local, &[says("new", true)]).await;
    let pid = p.up["demo"]["builder"]["pid"].as_u64().unwrap() as u32;
    assert_eq!(*local.proved.lock().unwrap(), Some(pid));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_restored_process_is_not_judged_by_the_failed_one() {
    let (f, running) = memory().await;
    let (p, local) = verifying(&f).await;
    apply(&f, &p, &local, &[says("new", false)]).await;
    assert_eq!(state(&f).await, "restoring");
    up(&f, "restored", OLD).await;
    let p = f.tick().await;
    let answers = [says("new", true), says("restored", false)];
    assert_eq!(apply(&f, &p, &local, &answers).await, 2);
    assert_eq!(state(&f).await, "broken");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_answer_only_from_another_process_fails_the_roll_in_time() {
    // An answer without an ID says nothing about which process gave it.
    for id in [Some("old"), None] {
        let (f, running) = memory().await;
        let (p, local) = verifying(&f).await;
        let start = tokio::time::Instant::now();
        let asked = apply(
            &f,
            &p,
            &local,
            &[Answer {
                id,
                ..says("", true)
            }],
        )
        .await;
        assert!(asked > 2);
        assert!(start.elapsed() <= std::time::Duration::from_secs(300));
        // The version put back runs alone, so there it is enough.
        let answers = [Answer {
            id: None,
            ..says("", true)
        }];
        restored(&f, &local, &answers).await;
        running.stop().await.unwrap();
    }
}

/// hgl-ai#3507
#[tokio::test(start_paused = true)]
async fn only_a_version_put_back_may_start_without_a_commit_stamp() {
    let (f, running) = memory().await;
    as_service(&f).await;
    let local = Fake::new(false);
    let p = f.tick().await;
    f.apply(&p, &local).await.unwrap();
    // The new version must name its commit.
    start(&f, "new", None).await;
    let p = f.tick().await;
    assert_eq!(apply(&f, &p, &local, &[says("new", true)]).await, 0);
    assert_eq!(state(&f).await, "verifying");
    in_stage_for(&f, 300).await;
    f.apply(&p, &local).await.unwrap();
    // The previous one can be from before the stamp. Another process's
    // answer still does not count for it.
    let answers = [says("new", true), says("restored", true)];
    assert_eq!(restored_as(&f, &local, None, &answers).await, 2);
    running.stop().await.unwrap();
}

// The hub's clock stands still, so move the start of the stage instead.
async fn in_stage_for(f: &Fleet, seconds: i64) {
    let h = f.hub("deploy");
    let mut doc = h.doc_get(HOST).await.unwrap().unwrap();
    let since = &mut doc.value["units"]["builder"]["since_us"];
    *since = json!(since.as_i64().unwrap() - seconds * 1_000_000);
    h.doc_update(HOST, doc.value, doc.revision).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_healthy_answer_after_the_deadline_does_not_save_the_roll() {
    // At 299 seconds the second question, two seconds on, is too late. At 300
    // there is none.
    for (spent, most) in [(299, 1), (300, 0), (400, 0)] {
        let (f, running) = memory().await;
        let (p, local) = verifying(&f).await;
        in_stage_for(&f, spent).await;
        let start = tokio::time::Instant::now();
        let asked = apply(&f, &p, &local, &[says("old", true), says("new", true)]).await;
        assert_eq!((asked, state(&f).await.as_str()), (most, "restoring"));
        assert!(start.elapsed() <= std::time::Duration::from_secs(1));
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_restored_process_is_still_asked_after_the_agent_was_away() {
    let (f, running) = memory().await;
    let (p, local) = verifying(&f).await;
    apply(&f, &p, &local, &[says("new", false)]).await;
    in_stage_for(&f, 400).await;
    restored(&f, &local, &[says("restored", true)]).await;
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_time_for_a_healthy_answer_is_a_setting_of_a_running_agent() {
    let seconds = std::time::Duration::from_secs;
    let (f, running) = memory().await;
    let (p, local) = verifying(&f).await;
    limits::write_limits(&f, "health_seconds = 90");
    let start = tokio::time::Instant::now();
    apply(&f, &p, &local, &[says("old", true)]).await;
    assert!((seconds(90)..seconds(91)).contains(&start.elapsed()));
    assert_eq!(state(&f).await, "restoring");
    assert_eq!(f.report().await["limits"]["health_seconds"], 90);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_time_for_a_daemon_to_start_is_a_setting_of_a_running_agent() {
    let (f, running) = memory().await;
    as_service(&f).await;
    let local = Fake::new(false);
    let p = f.tick().await;
    limits::write_limits(&f, "ready_seconds = 50");
    f.apply(&p, &local).await.unwrap();
    let clock = &f.memory.as_ref().unwrap().1;
    clock.advance(chrono::Duration::seconds(49));
    // This file is refused, so it is still 50 seconds.
    limits::write_limits(&f, "ready_seconds = 0");
    f.apply(&p, &local).await.unwrap();
    assert_eq!(state(&f).await, "verifying");
    let limits = &f.report().await["limits"];
    assert_eq!(limits["ready_seconds"], 50);
    let refused = limits["refused"].as_str().unwrap();
    assert!(refused.contains("0 < ready_seconds 0"), "{refused}");
    clock.advance(chrono::Duration::seconds(1));
    f.apply(&p, &local).await.unwrap();
    assert_eq!(state(&f).await, "restoring");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_pace_and_the_restored_minimum_are_settings_of_a_running_agent() {
    let seconds = std::time::Duration::from_secs;
    let (f, running) = memory().await;
    let (p, local) = verifying(&f).await;
    limits::write_limits(
        &f,
        "health_every_seconds = 50\nhealth_restored_seconds = 100",
    );
    let start = tokio::time::Instant::now();
    let asked = apply(&f, &p, &local, &[says("old", true)]).await;
    assert!((6..=7).contains(&asked), "{asked}");
    // The minimum gives a roll no time after its deadline.
    assert!((seconds(300)..seconds(301)).contains(&start.elapsed()));
    assert_eq!(state(&f).await, "restoring");

    // This file is refused, so the minimum is still 100 seconds.
    limits::write_limits(&f, "health_restored_seconds = 1000");
    up(&f, "restored", OLD).await;
    in_stage_for(&f, 400).await;
    let p = f.tick().await;
    let start = tokio::time::Instant::now();
    let asked = apply(&f, &p, &local, &[says("new", true)]).await;
    assert!((2..=3).contains(&asked), "{asked}");
    assert!((seconds(100)..seconds(101)).contains(&start.elapsed()));
    assert_eq!(state(&f).await, "broken");
    let limits = &f.report().await["limits"];
    assert_eq!(limits["health_every_seconds"], 50);
    assert_eq!(limits["health_restored_seconds"], 100);
    let refused = limits["refused"].as_str().unwrap();
    assert!(refused.contains("1000 <= health_seconds 300"), "{refused}");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_new_process_that_restarts_is_known_by_its_latest_start() {
    let (f, running) = memory().await;
    let (p, local) = verifying(&f).await;
    up(&f, "again", MAIN).await;
    f.tick().await;
    assert_eq!(apply(&f, &p, &local, &[says("again", true)]).await, 1);
    assert_eq!(installed(&f).await, MAIN);
    running.stop().await.unwrap();
}

#[cfg(feature = "integration")]
struct Checked(bool);
#[cfg(feature = "integration")]
#[async_trait::async_trait]
impl hgl_ai_kit::Unit for Checked {
    async fn checks(&self, _: &hgl_ai_kit::Ctx) -> Vec<hgl_ai_kit::Check> {
        match self.0 {
            true => vec![hgl_ai_kit::Check::ok("own", "fine")],
            false => vec![hgl_ai_kit::Check::fail("own", "broken", "replace it")],
        }
    }
}

// A real builder service. A test build has no commit stamp, so its own `up`
// is repeated with the commit that this process stands for.
#[cfg(feature = "integration")]
async fn process(f: &Fleet, ok: bool, version: &str) -> hgl_ai_kit::Running {
    let hub = f.clients["builder"].clone();
    let running = hgl_ai_kit::Service::new("builder", "0.1.0", hub.clone())
        .boot(parse_stamp(BOOT).unwrap(), Some("demo"))
        .start(Checked(ok))
        .await
        .unwrap();
    let operator = f.hub("operator");
    let mut ups = operator
        .consume("ups", &["evt.builder.up".into()])
        .await
        .unwrap();
    loop {
        let d = ups.next().await.unwrap().unwrap();
        let mut up = d.message.as_ref().unwrap().body.clone();
        d.ack().await.unwrap();
        // The repeat of an earlier process, not this one's own.
        if up["running_commit"] == OLD || up["running_commit"] == MAIN {
            continue;
        }
        up["running_commit"] = json!(version);
        hub.publish(Draft::new("evt.builder.up", up)).await.unwrap();
        return running;
    }
}

#[cfg(feature = "integration")]
#[tokio::test]
async fn two_live_services_are_told_apart_on_jetstream() {
    for good in [false, true] {
        jetstream(async |f| {
            as_service(f).await;
            // The old process passes its check exactly when the new one fails.
            let old = process(f, !good, OLD).await;
            let local = Fake::new(false);
            f.apply(&f.tick().await, &local).await.unwrap();
            assert_eq!(state(f).await, "verifying");
            let new = process(f, good, MAIN).await;
            f.apply(&f.tick().await, &local).await.unwrap();
            if good {
                assert_eq!(state(f).await, "idle");
                assert_eq!(installed(f).await, MAIN);
                old.stop().await.unwrap();
                new.stop().await.unwrap();
                return;
            }
            assert_eq!(state(f).await, "restoring");
            // As the helper does: stop the new one, restart the old one.
            new.stop().await.unwrap();
            old.stop().await.unwrap();
            let restored = process(f, true, OLD).await;
            let p = f.tick().await;
            let ((), pin) = tokio::join!(
                async { f.apply(&p, &local).await.unwrap() },
                f.answer("rules", PIN, json!({"changed":1}))
            );
            assert_eq!(pin.body["value"]["version"], OLD);
            assert_eq!(state(f).await, "idle");
            assert_eq!(installed(f).await, OLD);
            restored.stop().await.unwrap();
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_repaired_service_ends_its_flight_only_once_it_has_started() {
    let (f, mut running) = memory().await;
    let (p, mut local) = verifying(&f).await;
    local.broken = true;
    apply(&f, &p, &local, &[says("new", false)]).await;
    assert_eq!(state(&f).await, "broken");
    let flight = p.flight.as_ref().unwrap().id();
    ends::put(&local, false);
    ends::asked(&f, &mut running, "e1", flight).await;
    // Nothing answers: there is no process to ask.
    f.apply(&f.tick().await, &local).await.unwrap();
    f.tick().await;
    let refused = ends::outcome(&f, &mut running, "e1", flight).await;
    let why = refused["refusal"].as_str().unwrap();
    assert!(why.contains("did not start since the switch"), "{why}");

    // The version from before the stamp and the IDs, hours after the hand-over.
    let clock = &f.memory.as_ref().unwrap().1;
    clock.advance(chrono::Duration::hours(2));
    start(&f, "restored", None).await;
    ends::asked(&f, &mut running, "e2", flight).await;
    let p = f.tick().await;
    let plain = [Answer {
        id: None,
        ..says("", true)
    }];
    let (asked, pin) = tokio::join!(
        apply(&f, &p, &local, &plain),
        f.answer("rules", PIN, json!({"changed":1}))
    );
    assert_eq!((asked, &pin.body["value"]["version"]), (1, &json!(OLD)));
    f.tick().await;
    let done = ends::outcome(&f, &mut running, "e2", flight).await;
    assert_eq!(done["before"]["unit"], "builder");
    running.stop().await.unwrap();
}

// The clock is set between the start of the agent and that of the new process.
#[tokio::test(start_paused = true)]
async fn a_new_process_of_the_same_boot_is_kept_whatever_its_clock_said() {
    for (id, same) in [("this", true), ("another", false)] {
        let (f, running) = memory().await;
        as_service(&f).await;
        let h = f.hub("deploy");
        let mut doc = h.doc_get(HOST).await.unwrap().unwrap();
        doc.value["boot_id"] = json!("this");
        h.doc_update(HOST, doc.value, doc.revision).await.unwrap();
        let local = Fake::new(false);
        f.apply(&f.tick().await, &local).await.unwrap();
        let mut up = example("common/up.v1.examples/ok/started")["body"].clone();
        up["running_commit"] = json!(MAIN);
        // The other boot has this one's stamp.
        up["boot"] = json!(if same { "20260101T000000Z" } else { BOOT });
        up["boot_id"] = json!(id);
        up["host"] = json!("demo");
        up["id"] = json!("new");
        f.check("up.v1", &up);
        let up = Draft::new("evt.builder.up", up);
        f.hub("builder").publish(up).await.unwrap();
        let p = f.tick().await;
        let asked = apply(&f, &p, &local, &[says("new", true)]).await;
        assert_eq!(asked, usize::from(same), "{id}");
        let expected = if same { "idle" } else { "verifying" };
        assert_eq!(state(&f).await, expected, "{id}");
        running.stop().await.unwrap();
    }
}

/// Longer than a whole reason may be.
const LONG: &str = "standby: reads its history from the start: 1234567 of 7654321 entries of the \
                    index, 1234 of 4321 archived parts, and then the events that came since the \
                    last round of the reader, one after the other";

/// What the report shows of the wait for a takeover.
async fn waits(f: &Fleet) -> String {
    let report = f.report().await;
    let shown = &report["units"]["builder"]["takeover"]["shown"];
    shown.as_str().unwrap_or_default().into()
}
fn drains(local: &Fake) -> [usize; 2] {
    *local.drains.lock().unwrap()
}
async fn later(f: &Fleet, seconds: i64) -> Plan {
    let clock = &f.memory.as_ref().unwrap().1;
    clock.advance(chrono::Duration::seconds(seconds));
    f.tick().await
}

/// hgl-ai#8557: long after the health limit, and only once the new one serves.
#[tokio::test(start_paused = true)]
async fn a_standby_that_takes_over_late_ends_the_roll_only_then() {
    let (f, running) = memory().await;
    let (mut p, local) = taking_over(&f).await;
    let order = p.flight.as_ref().unwrap().id().to_owned();
    for again in 0..4 {
        apply(&f, &p, &local, &[says("old", true), stands_by("new")]).await;
        assert_eq!(state(&f).await, "verifying");
        assert_eq!(waits(&f).await, "waits to take over: standby: reading");
        assert_eq!(drains(&local), [1, again]);
        p = later(&f, 1000).await;
        assert_eq!(p.flight.as_ref().unwrap().id(), order);
    }
    // One that leaves the field out proves nothing. Nobody is signalled for it.
    apply(&f, &p, &local, &[says("new", true)]).await;
    assert_eq!(state(&f).await, "verifying");
    assert!(waits(&f).await.contains("does not say"));
    let p = later(&f, 60).await;
    apply(&f, &p, &local, &[says("old", true), field("new", false)]).await;
    assert_eq!(
        (state(&f).await.as_str(), installed(&f).await),
        ("idle", json!(MAIN))
    );
    assert_eq!((drains(&local), waits(&f).await), ([1, 3], "".into()));
    assert!(f.report().await["units"]["builder"]["reason"].is_null());
    assert!(f.tick().await.flight.is_none());
    running.stop().await.unwrap();
}

/// hgl-ai#8557: the service manager starts one that withdrew again. Each time the old one
/// serves on and is asked again. In the end the version is taken back, and that is over only
/// once the version put back serves.
#[tokio::test(start_paused = true)]
async fn a_standby_that_withdraws_is_no_roll_and_is_taken_back_at_the_limit() {
    let (f, running) = memory().await;
    let (p, local) = taking_over(&f).await;
    apply(&f, &p, &local, &[stands_by("new")]).await;
    up(&f, "again", MAIN).await;
    let p = later(&f, 60).await;
    let long = || Answer {
        detail: Some(LONG),
        ..stands_by("again")
    };
    apply(&f, &p, &local, &[long()]).await;
    assert_eq!(state(&f).await, "verifying");
    let shown = waits(&f).await;
    assert!(
        shown.ends_with("last handoff failed: the new process started again"),
        "{shown}"
    );
    assert_eq!(drains(&local), [1, 1]);

    let p = later(&f, 10_800).await;
    apply(&f, &p, &local, &[long()]).await;
    assert_eq!(
        (state(&f).await.as_str(), installed(&f).await),
        ("restoring", json!(OLD))
    );
    let failed = f.report().await["units"]["builder"]["failed"][MAIN].clone();
    let why = failed.as_str().unwrap();
    let start = "the new version did not take over in 10800 s (takeover_seconds), \
                 last handoff failed: the new process started again: standby: ";
    assert!(why.starts_with(start), "{why}");
    // What rules takes as the reason of a pin.
    assert!(why.len() <= 200, "{why}");

    up(&f, "restored", OLD).await;
    let p = f.tick().await;
    apply(&f, &p, &local, &[stands_by("restored")]).await;
    assert_eq!(state(&f).await, "restoring");
    // Its switch is over, so that one is asked for at once.
    assert_eq!(drains(&local), [1, 2]);
    let p = later(&f, 1000).await;
    let answers = [field("restored", false)];
    let (_, pin) = tokio::join!(
        apply(&f, &p, &local, &answers),
        f.answer("rules", PIN, json!({"changed":1}))
    );
    assert_eq!(pin.body["value"]["version"], OLD);
    assert_eq!(pin.body["reason"], why);
    assert_eq!(state(&f).await, "idle");
    running.stop().await.unwrap();
}

/// hgl-ai#8557
#[tokio::test(start_paused = true)]
async fn a_version_put_back_that_never_takes_over_breaks_the_unit() {
    let (f, running) = memory().await;
    let (p, local) = taking_over(&f).await;
    apply(&f, &p, &local, &[says("new", false)]).await;
    up(&f, "restored", OLD).await;
    let p = f.tick().await;
    apply(&f, &p, &local, &[stands_by("restored")]).await;
    let p = later(&f, 10_800).await;
    apply(&f, &p, &local, &[stands_by("restored")]).await;
    assert_eq!(state(&f).await, "broken");
    let reason = f.report().await["units"]["builder"]["reason"].clone();
    let why = reason.as_str().unwrap();
    assert!(
        why.starts_with("the version put back did not take over"),
        "{why}"
    );
    running.stop().await.unwrap();
}

/// hgl-ai#8557: no answer for a while is no failure, as the old one serves.
#[tokio::test(start_paused = true)]
async fn a_standby_that_is_gone_is_taken_back_after_the_health_limit() {
    let (f, running) = memory().await;
    let (p, local) = taking_over(&f).await;
    apply(&f, &p, &local, &[stands_by("new")]).await;
    let p = later(&f, 299).await;
    apply(&f, &p, &local, &[says("old", true)]).await;
    assert_eq!(state(&f).await, "verifying");
    assert!(waits(&f).await.contains("no healthy answer"));
    assert_eq!(drains(&local), [1, 0]);
    let p = later(&f, 1).await;
    apply(&f, &p, &local, &[says("old", true)]).await;
    assert_eq!(state(&f).await, "restoring");
    running.stop().await.unwrap();
}

/// hgl-ai#8557: the old process of a bridge ends its work, for hours. Nobody waits for it,
/// and a second signal would cut it short.
#[tokio::test(start_paused = true)]
async fn a_standby_that_needs_nothing_of_the_old_process_ends_the_roll_at_once() {
    let (f, running) = memory().await;
    let (p, local) = verifying(&f).await;
    let bridge = Answer {
        detail: Some("no work until the other bridge ends"),
        ..says("new", true)
    };
    apply(&f, &p, &local, &[bridge]).await;
    assert_eq!((state(&f).await.as_str(), drains(&local)), ("idle", [1, 0]));
    running.stop().await.unwrap();
}

/// hgl-ai#8557: a scheduler waits for a lease that another host can hold for good. So there is
/// no handoff to wait for, in a roll and in a roll-back.
#[tokio::test(start_paused = true)]
async fn a_standby_for_a_lease_of_another_host_ends_the_roll_and_the_roll_back() {
    const ELSEWHERE: &str = "standby: waiting for generator lease";
    let waits = |id| Answer {
        detail: Some(ELSEWHERE),
        ..says(id, true)
    };
    for good in [true, false] {
        let (f, running) = memory().await;
        let (p, local) = verifying(&f).await;
        if good {
            apply(&f, &p, &local, &[waits("new")]).await;
            assert_eq!(installed(&f).await, MAIN);
            assert_eq!((state(&f).await.as_str(), drains(&local)), ("idle", [1, 0]));
        } else {
            apply(&f, &p, &local, &[says("new", false)]).await;
            restored(&f, &local, &[waits("restored")]).await;
        }
        running.stop().await.unwrap();
    }
}

/// hgl-ai#8557: the reader is the same healthy process throughout. Only the old one knows that
/// it gave up the wait, also where the new one answers first each time.
#[tokio::test(start_paused = true)]
async fn a_handoff_that_timed_out_is_shown_as_the_old_process_tells_it() {
    let (f, running) = memory().await;
    let (p, local) = taking_over(&f).await;
    apply(&f, &p, &local, &[stands_by("new")]).await;
    let old = Answer {
        detail: Some("standby did not catch up in time"),
        ..says("old", true)
    };
    let p = later(&f, 7200).await;
    apply(&f, &p, &local, &[stands_by("new"), stands_by("new"), old]).await;
    for _ in 0..2 {
        assert_eq!(state(&f).await, "verifying");
        assert_eq!(
            waits(&f).await,
            "waits to take over: standby: reading, last handoff failed: standby did not catch \
             up in time"
        );
        let p = later(&f, 60).await;
        apply(&f, &p, &local, &[stands_by("new")]).await;
    }
    running.stop().await.unwrap();
}

/// hgl-ai#8557: the first answer of a process that serves comes after the limit, or none does.
#[tokio::test(start_paused = true)]
async fn a_takeover_counts_only_within_its_limit() {
    for (after, asked, expected) in [(10_799, 1, "idle"), (10_800, 0, "restoring")] {
        let (f, running) = memory().await;
        let (p, local) = taking_over(&f).await;
        apply(&f, &p, &local, &[stands_by("new")]).await;
        let p = later(&f, after).await;
        assert_eq!(apply(&f, &p, &local, &[field("new", false)]).await, asked);
        assert_eq!(state(&f).await, expected);
        running.stop().await.unwrap();
    }
    // The questions end with the limit, too.
    let (f, running) = memory().await;
    let (p, local) = taking_over(&f).await;
    apply(&f, &p, &local, &[stands_by("new")]).await;
    let p = later(&f, 10_790).await;
    // One each 2 s in the 10 s that are left, and not for `health_restored_seconds`.
    let asked = apply(&f, &p, &local, &[says("old", true)]).await;
    assert!((1..=6).contains(&asked), "{asked}");
    running.stop().await.unwrap();
}

/// hgl-ai#8557: nothing is left to go back to, so a late one is kept.
#[tokio::test(start_paused = true)]
async fn a_version_put_back_can_take_over_after_the_limit() {
    let (f, running) = memory().await;
    let (p, local) = taking_over(&f).await;
    apply(&f, &p, &local, &[says("new", false)]).await;
    up(&f, "restored", OLD).await;
    let p = f.tick().await;
    apply(&f, &p, &local, &[stands_by("restored")]).await;
    let p = later(&f, 10_800).await;
    let answers = [field("restored", false)];
    tokio::join!(
        apply(&f, &p, &local, &answers),
        f.answer("rules", PIN, json!({"changed":1}))
    );
    assert_eq!(state(&f).await, "idle");
    running.stop().await.unwrap();
}

/// hgl-ai#8676: after the drain the same new process has to say that it took over. What it
/// leaves out and what the old one says prove nothing.
#[tokio::test(start_paused = true)]
async fn only_the_new_process_itself_ends_the_wait_where_it_has_the_field() {
    let (f, running) = memory().await;
    let (p, local) = verifying(&f).await;
    apply(&f, &p, &local, &[field("new", true)]).await;
    assert_eq!(waits(&f).await, "waits to take over: stands by");
    for answer in [field("old", false), says("new", true), field("new", true)] {
        let p = later(&f, 60).await;
        apply(&f, &p, &local, &[answer]).await;
        assert_eq!(state(&f).await, "verifying");
    }
    let p = later(&f, 60).await;
    apply(&f, &p, &local, &[field("new", false)]).await;
    assert_eq!(state(&f).await, "idle");
    assert_eq!(installed(&f).await, MAIN);
    running.stop().await.unwrap();
}

/// hgl-ai#8676: what was said before the drain is asked for again, of the same process.
#[tokio::test(start_paused = true)]
async fn an_answer_from_before_the_drain_is_no_takeover() {
    for (then, expected) in [
        (field("new", false), "idle"),
        (field("new", true), "verifying"),
        (says("new", true), "verifying"),
        (field("again", false), "verifying"),
    ] {
        let (f, running) = memory().await;
        let (p, local) = verifying(&f).await;
        let first = Answer {
            starts: (then.id == Some("again")).then_some("again"),
            ..field("new", false)
        };
        assert!(apply(&f, &p, &local, &[first, then]).await >= 2);
        assert_eq!(state(&f).await, expected);
        running.stop().await.unwrap();
    }
}

/// hgl-ai#8676: a process that takes the place of the one that waited proves it anew.
#[tokio::test(start_paused = true)]
async fn a_replacement_ends_the_wait_only_with_an_answer_of_its_own_wait() {
    let (f, running) = memory().await;
    let (p, local) = taking_over(&f).await;
    apply(&f, &p, &local, &[field("new", true)]).await;
    up(&f, "again", MAIN).await;
    for expected in ["verifying", "idle"] {
        let p = later(&f, 60).await;
        apply(&f, &p, &local, &[field("again", false)]).await;
        assert_eq!(state(&f).await, expected);
    }
    running.stop().await.unwrap();
}

/// hgl-ai#8676: the old process serves on after a roll-back too, so an answer without an ID
/// can be its own. And one that leaves the field out proves nothing here either.
#[tokio::test(start_paused = true)]
async fn a_version_put_back_proves_its_takeover_by_its_id_and_the_field() {
    let (f, running) = memory().await;
    let (p, local) = taking_over(&f).await;
    apply(&f, &p, &local, &[says("new", false)]).await;
    up(&f, "restored", OLD).await;
    let nameless = Answer {
        id: None,
        ..field("", false)
    };
    let p = later(&f, 10).await;
    apply(&f, &p, &local, &[nameless, stands_by("restored")]).await;
    assert_eq!(state(&f).await, "restoring");
    let p = later(&f, 10).await;
    apply(&f, &p, &local, &[says("restored", true)]).await;
    assert_eq!(state(&f).await, "restoring");
    let p = later(&f, 10).await;
    let answers = [field("restored", false)];
    tokio::join!(
        apply(&f, &p, &local, &answers),
        f.answer("rules", PIN, json!({"changed":1}))
    );
    assert_eq!(state(&f).await, "idle");
    running.stop().await.unwrap();
}

/// hgl-ai#8676: a reader is no repair, and a scheduler that waits for another host is one.
#[tokio::test(start_paused = true)]
async fn a_broken_unit_is_repaired_only_by_a_process_that_took_over() {
    for takes_over in [true, false] {
        let (f, mut running) = memory().await;
        let (p, mut local) = verifying(&f).await;
        (local.broken, local.takes_over) = (true, takes_over);
        apply(&f, &p, &local, &[says("new", false)]).await;
        assert_eq!(state(&f).await, "broken");
        let flight = p.flight.as_ref().unwrap().id();
        ends::put(&local, false);
        up(&f, "restored", OLD).await;
        ends::asked(&f, &mut running, "e1", flight).await;
        let p = f.tick().await;
        if takes_over {
            // The same process says that it stands by, and then nothing of it.
            let mut p = p;
            for (answer, event, next, why) in [
                (stands_by("restored"), "e1", "e2", "standby: reading"),
                (says("restored", true), "e2", "e3", "does not say"),
            ] {
                apply(&f, &p, &local, &[answer]).await;
                f.tick().await;
                let refused = ends::outcome(&f, &mut running, event, flight).await;
                let refusal = refused["refusal"].as_str().unwrap();
                let why = format!("has not taken over: {why}");
                assert!(refusal.contains(&why), "{refusal}");
                ends::asked(&f, &mut running, next, flight).await;
                p = f.tick().await;
            }
        }
        let p = f.tick().await;
        let answers = [match takes_over {
            true => field("restored", false),
            false => Answer {
                standby: None,
                ..stands_by("restored")
            },
        }];
        tokio::join!(
            apply(&f, &p, &local, &answers),
            f.answer("rules", PIN, json!({"changed":1}))
        );
        assert_eq!(state(&f).await, "idle");
        running.stop().await.unwrap();
    }
}

/// hgl-ai#8557: the old process answers only after the limit. Nobody is signalled then.
#[tokio::test(start_paused = true)]
async fn a_question_to_the_old_process_that_outlasts_the_limit_ends_the_wait() {
    for (takes, expected, again) in [(4, "verifying", 1), (5, "restoring", 0)] {
        let (f, running) = memory().await;
        let (p, local) = taking_over(&f).await;
        apply(&f, &p, &local, &[stands_by("new")]).await;
        let p = later(&f, 10_795).await;
        let old = Answer {
            takes,
            ..says("old", true)
        };
        apply(&f, &p, &local, &[stands_by("new"), old]).await;
        assert_eq!(state(&f).await, expected);
        assert_eq!(drains(&local), [1, again]);
        running.stop().await.unwrap();
    }
}
