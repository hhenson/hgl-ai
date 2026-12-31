//! Deploy rolls itself: what the agent notes before it installs its own program, and
//! what becomes of the order when it is cut off. The service that puts a version back is
//! hgl-ai#4069's. `back` and `Cut` do what it does, by the same literal path and content.
use super::*;

const STAMP: &str = "2222222222222222222222222222222222222222.20261218-161010-aaaaaa\n";

fn path(f: &Fleet) -> PathBuf {
    f.dir.path().join("agent.lock.rolling")
}
fn noted(f: &Fleet) -> Option<String> {
    std::fs::read_to_string(path(f)).ok()
}
fn agent(f: &Fleet) -> hgl_ai_deploy::local::Config {
    hgl_ai_deploy::local::Config {
        platform: "linux-x86_64".into(),
        units: Default::default(),
        observed: Default::default(),
        reboot: "disabled".into(),
        lock: f.dir.path().join("agent.lock"),
    }
}

/// An order for deploy itself, and the helper of an agent that will be replaced.
async fn own() -> (Fleet, hgl_ai_kit::Running, Plan, Fake) {
    let (mut f, running) = memory().await;
    f.opts.agent = Some(agent(&f));
    f.seed().await;
    f.pin(&["builder"]).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().unit, "deploy");
    let mut local = Fake::new(false);
    local.replaced = true;
    (f, running, p, local)
}

/// systemd starts this when the agent has failed. True if it put a version back.
fn back(f: &Fleet, local: &Fake) -> bool {
    let mut image = local.image.lock().unwrap();
    let Inspection::Complete {
        installed,
        previous,
    } = &*image
    else {
        unreachable!()
    };
    if noted(f) != Some(format!("{}\n", installed.stamp())) {
        return false;
    }
    *image = Inspection::Complete {
        installed: previous.clone().unwrap(),
        previous: Some(installed.clone()),
    };
    true
}

async fn unit(f: &Fleet) -> Value {
    f.report().await["units"]["deploy"].clone()
}

#[tokio::test(start_paused = true)]
async fn the_order_stays_open_until_the_new_agent_runs() {
    let (f, running, p, mut local) = own().await;
    for _ in 0..2 {
        f.apply(&p, &local).await.unwrap();
        assert_eq!(unit(&f).await["state"], "verifying");
        assert_eq!(noted(&f).as_deref(), Some(STAMP));
    }
    // The agent ends without a fault, and its successor goes on.
    local.replaced = false;
    f.apply(&p, &local).await.unwrap();
    let rolled = unit(&f).await;
    assert_eq!(
        (&rolled["state"], &rolled["installed"]),
        (&json!("idle"), &json!(MAIN))
    );
    assert_eq!(rolled["failed"], json!({}));
    assert!(noted(&f).is_none());
    // A later crash puts nothing back.
    assert!(!back(&f, &local));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn cut_off_after_the_marker_nothing_is_put_back() {
    let (f, running, p, mut local) = own().await;
    local.stop = Some(tokio::sync::Notify::new());
    tokio::select! {
        _ = f.apply(&p, &local) => panic!("the install ended"),
        () = local.stop.as_ref().unwrap().notified() => {}
    }
    assert_eq!(noted(&f).as_deref(), Some(STAMP));
    assert!(!back(&f, &local), "the version before is still there");
    f.apply(&p, &local).await.unwrap();
    let ended = unit(&f).await;
    assert_eq!(
        (&ended["state"], &ended["installed"]),
        (&json!("idle"), &json!(OLD))
    );
    assert_eq!(ended["reason"], "interrupted ticket");
    assert_eq!(ended["failed"], json!({}));
    assert!(noted(&f).is_none());
    running.stop().await.unwrap();
}

/// Cut off before the report says so. The order can be given again.
#[tokio::test(start_paused = true)]
async fn cut_off_after_the_install_the_version_did_not_fail() {
    for crashed in [false, true] {
        let (f, running, p, mut local) = own().await;
        f.apply(&p, &local).await.unwrap();
        let h = f.hub("deploy");
        let mut doc = h.doc_get(HOST).await.unwrap().unwrap();
        doc.value["units"]["deploy"]["state"] = json!("installing");
        doc.value["units"]["deploy"]["installed"] = json!(OLD);
        doc.value["units"]["deploy"]["build"] = json!(BASE);
        h.doc_update(HOST, doc.value, doc.revision).await.unwrap();
        if crashed {
            assert!(back(&f, &local));
        }
        local.replaced = false;
        f.apply(&p, &local).await.unwrap();
        let ended = unit(&f).await;
        let version = if crashed { OLD } else { MAIN };
        assert_eq!(
            (&ended["state"], &ended["installed"]),
            (&json!("idle"), &json!(version))
        );
        assert_eq!(ended["failed"], json!({}));
        assert!(noted(&f).is_none());
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_agent_that_does_not_start_is_a_failed_roll_with_its_pin() {
    let (f, running, p, mut local) = own().await;
    f.apply(&p, &local).await.unwrap();
    assert!(back(&f, &local));
    assert!(!back(&f, &local), "once");
    // The old program starts again.
    local.replaced = false;
    let ((), pin) = tokio::join!(
        async { f.apply(&p, &local).await.unwrap() },
        f.answer("rules", "req.rules.set", json!({"changed":1}))
    );
    assert_eq!(pin.body["key"], "pins.deploy");
    assert_eq!(pin.body["value"]["version"], OLD);
    assert_eq!(pin.body["value"]["reason"], "the new agent did not start");
    let failed = unit(&f).await;
    assert_eq!(
        (&failed["state"], &failed["installed"]),
        (&json!("idle"), &json!(OLD))
    );
    assert_eq!(failed["failed"][MAIN], "the new agent did not start");
    assert_eq!(failed["failed_builds"], json!([DEPLOY_BUILD]));
    assert!(noted(&f).is_none());
    // The helper was not asked to roll back a second time.
    assert!(!local.calls.lock().unwrap().contains(&"rollback"));
    assert!(f.tick().await.flight.is_none());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_never_ends_for_the_new_one_rolls_back() {
    let (f, running, p, local) = own().await;
    f.apply(&p, &local).await.unwrap();
    f.memory
        .as_ref()
        .unwrap()
        .1
        .advance(chrono::Duration::seconds(300));
    let ((), pin) = tokio::join!(
        async { f.apply(&p, &local).await.unwrap() },
        f.answer("rules", "req.rules.set", json!({"changed":1}))
    );
    assert_eq!(pin.body["value"]["reason"], "the new agent did not start");
    assert_eq!(unit(&f).await["installed"], OLD);
    assert!(local.calls.lock().unwrap().contains(&"rollback"));
    assert!(noted(&f).is_none());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_wait_for_an_agent_to_end_is_a_setting_of_a_running_agent() {
    let (f, running, p, local) = own().await;
    f.apply(&p, &local).await.unwrap();
    limits::write_limits(&f, "own_end_seconds = 500");
    let clock = &f.memory.as_ref().unwrap().1;
    // Past `health_seconds`, and within the setting: the roll waits.
    clock.advance(chrono::Duration::seconds(400));
    f.apply(&p, &local).await.unwrap();
    assert_ne!(unit(&f).await["installed"], OLD);
    assert!(!local.calls.lock().unwrap().contains(&"rollback"));
    assert_eq!(f.report().await["limits"]["own_end_seconds"], 500);
    clock.advance(chrono::Duration::seconds(100));
    let ((), pin) = tokio::join!(
        async { f.apply(&p, &local).await.unwrap() },
        f.answer("rules", "req.rules.set", json!({"changed":1}))
    );
    assert_eq!(pin.body["value"]["reason"], "the new agent did not start");
    assert!(local.calls.lock().unwrap().contains(&"rollback"));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_broken_roll_keeps_its_way_back_until_the_order_is_ended() {
    let (f, mut running, p, mut local) = own().await;
    let flight = p.flight.as_ref().unwrap().id().to_owned();
    // The new program fails its check, and the helper cannot roll back.
    (local.fail, local.broken) = (true, true);
    f.apply(&p, &local).await.unwrap();
    assert_eq!(unit(&f).await["state"], "broken");
    assert_eq!(noted(&f).as_deref(), Some(STAMP));
    // The old agent ends for the new program, which does not start.
    assert!(back(&f, &local));
    assert!(!back(&f, &local), "once");
    f.apply(&p, &local).await.unwrap();
    assert_eq!(unit(&f).await["state"], "broken");

    ends::asked(&f, &mut running, "e1", &flight).await;
    let p = f.tick().await;
    // While the marker cannot go, the request has no answer.
    std::fs::remove_file(path(&f)).unwrap();
    std::fs::create_dir(path(&f)).unwrap();
    f.apply(&p, &local).await.unwrap();
    let open = unit(&f).await;
    assert_eq!(
        (&open["state"], &open["repair"]),
        (&json!("broken"), &Value::Null)
    );
    std::fs::remove_dir(path(&f)).unwrap();
    std::fs::write(path(&f), STAMP).unwrap();
    let ((), _) = tokio::join!(
        async { f.apply(&p, &local).await.unwrap() },
        f.answer("rules", "req.rules.set", json!({"changed":1}))
    );
    let ended = unit(&f).await;
    assert_eq!(
        (&ended["state"], &ended["installed"]),
        (&json!("idle"), &json!(OLD))
    );
    assert_eq!(ended["failed_builds"], json!([DEPLOY_BUILD]));
    assert!(noted(&f).is_none());
    running.stop().await.unwrap();
}

/// A report that says the roll is over, with the marker there: the next crash would
/// put the version before back under it.
#[tokio::test(start_paused = true)]
async fn the_order_is_not_over_while_the_marker_cannot_go() {
    let (f, running, p, mut local) = own().await;
    f.apply(&p, &local).await.unwrap();
    local.replaced = false;
    // An unlink fails on a directory.
    std::fs::remove_file(path(&f)).unwrap();
    std::fs::create_dir(path(&f)).unwrap();
    for _ in 0..2 {
        f.apply(&p, &local).await.unwrap();
        let open = unit(&f).await;
        assert_eq!(
            (&open["state"], &open["pending"]),
            (&json!("verifying"), &Value::Null)
        );
        assert_ne!(open["completed"], json!(p.flight.as_ref().unwrap().id()));
    }
    std::fs::remove_dir(path(&f)).unwrap();
    f.apply(&p, &local).await.unwrap();
    let over = unit(&f).await;
    assert_eq!(
        (&over["state"], &over["installed"]),
        (&json!("idle"), &json!(MAIN))
    );
    running.stop().await.unwrap();
}

/// Neither can the marker be written nor what is in its place removed. Once it can, the
/// refusal is still one, and the order is not given again.
#[tokio::test(start_paused = true)]
async fn a_refusal_stays_one_while_the_marker_cannot_go() {
    let (f, running, p, local) = own().await;
    std::fs::create_dir(path(&f)).unwrap();
    for _ in 0..2 {
        f.apply(&p, &local).await.unwrap();
        let open = unit(&f).await;
        assert_eq!(open["state"], "installing");
        assert_ne!(open["completed"], json!(p.flight.as_ref().unwrap().id()));
    }
    std::fs::remove_dir(path(&f)).unwrap();
    f.apply(&p, &local).await.unwrap();
    let ended = unit(&f).await;
    assert_eq!(
        (&ended["state"], &ended["installed"]),
        (&json!("idle"), &json!(OLD))
    );
    let why = ended["reason"].as_str().unwrap();
    assert!(why.starts_with("cannot note the roll: "), "{why}");
    assert_eq!(ended["interrupted"], Value::Null);
    assert_eq!(*local.calls.lock().unwrap(), ["check"]);
    running.stop().await.unwrap();
}

/// The marker is gone and the report does not say yet that the order is over. The next
/// agent ends it as refused, and not as one that was cut off and can be given again.
#[tokio::test(start_paused = true)]
async fn a_refusal_stays_one_if_the_agent_is_killed_at_the_removal() {
    use futures::FutureExt;
    for there in [false, true] {
        let (f, running, p, mut local) = own().await;
        if there {
            std::fs::write(path(&f), STAMP).unwrap();
        }
        (local.refuse, local.killed) = (true, true);
        let cut = std::panic::AssertUnwindSafe(f.apply(&p, &local));
        assert!(cut.catch_unwind().await.is_err(), "not killed");
        assert!(noted(&f).is_none());
        let id = p.flight.as_ref().unwrap().id();
        assert_ne!(unit(&f).await["completed"], json!(id));

        (local.refuse, local.killed) = (false, false);
        f.apply(&p, &local).await.unwrap();
        let ended = unit(&f).await;
        assert_eq!(
            (&ended["state"], &ended["installed"], &ended["completed"]),
            (&json!("idle"), &json!(OLD), &json!(id))
        );
        assert_eq!(ended["reason"], "check refused");
        assert_eq!(ended["interrupted"], Value::Null);
        assert_eq!(*local.calls.lock().unwrap(), ["check"]);
        running.stop().await.unwrap();
    }
}

/// The answer to `override end` goes out with the end of the order, also where the disk
/// fails at any removal of the marker.
#[tokio::test(start_paused = true)]
async fn a_repair_is_answered_once_the_marker_is_gone() {
    // The repair left the new version, or the one before, of an order that failed or was
    // taken back.
    for (version, withdrawn) in [(MAIN, false), (OLD, false), (OLD, true)] {
        for unsynced in [vec![true], vec![false, true]] {
            let case = format!("{version}, withdrawn: {withdrawn}, {unsynced:?}");
            let (f, mut running, p, mut local) = own().await;
            let flight = p.flight.as_ref().unwrap().id().to_owned();
            (local.fail, local.broken) = (true, true);
            f.apply(&p, &local).await.unwrap();
            assert_eq!(unit(&f).await["state"], "broken", "{case}");
            let h = f.hub("deploy");
            let mut doc = h.doc_get(HOST).await.unwrap().unwrap();
            doc.value["units"]["deploy"]["withdrawn"] = json!(withdrawn);
            h.doc_update(HOST, doc.value, doc.revision).await.unwrap();

            (local.fail, local.replaced) = (false, false);
            *local.image.lock().unwrap() = complete(version == MAIN);
            *local.unsynced.lock().unwrap() = unsynced;
            ends::asked(&f, &mut running, "e1", &flight).await;
            let p = f.tick().await;
            for _ in 0..2 {
                round(&f, &p, &local).await;
            }
            let ended = unit(&f).await;
            assert_eq!(
                (&ended["state"], &ended["installed"], &ended["completed"]),
                (&json!("idle"), &json!(version), &json!(flight)),
                "{case}"
            );
            f.tick().await;
            let answer = ends::outcome(&f, &mut running, "e1", &flight).await;
            assert_eq!(answer["refusal"], Value::Null, "{case}");
            running.stop().await.unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn without_a_marker_nothing_is_installed() {
    let (mut f, running, p, local) = own().await;
    f.opts.agent.as_mut().unwrap().lock = f.dir.path().join("none/agent.lock");
    f.apply(&p, &local).await.unwrap();
    assert_eq!(*local.calls.lock().unwrap(), ["check"]);
    let ended = unit(&f).await;
    assert_eq!(
        (&ended["state"], &ended["installed"]),
        (&json!("idle"), &json!(OLD))
    );
    let why = ended["reason"].as_str().unwrap();
    assert!(why.starts_with("cannot note the roll: "), "{why}");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn another_unit_has_no_marker_and_does_not_wait() {
    let (mut f, running) = memory().await;
    f.opts.agent = Some(agent(&f));
    f.seed_builder().await;
    let mut local = Fake::new(false);
    local.replaced = true;
    local.stop = Some(tokio::sync::Notify::new());
    let p = f.tick().await;
    tokio::select! {
        _ = f.apply(&p, &local) => panic!("the install ended"),
        () = local.stop.as_ref().unwrap().notified() => {}
    }
    assert!(noted(&f).is_none());
    local.stop = None;
    f.apply(&p, &local).await.unwrap();
    assert!(f.tick().await.flight.is_none());
    f.apply(&f.tick().await, &local).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["installed"], MAIN);
    running.stop().await.unwrap();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_agent_that_starts_keeps_the_marker_of_its_own_order_alone() {
    for (state, kept) in [("idle", false), ("broken", true), ("verifying", true)] {
        let (f, running, _, _) = own().await;
        let h = f.hub("deploy");
        let mut doc = h.doc_get(HOST).await.unwrap().unwrap();
        doc.value["units"]["deploy"]["state"] = json!(state);
        h.doc_update(HOST, doc.value, doc.revision).await.unwrap();
        std::fs::write(path(&f), STAMP).unwrap();
        let mut reports = h.doc_watch(HOST).await.unwrap();
        reports.next().await.unwrap().unwrap();
        let boot = BOOT.to_owned().into();
        // It has looked by its first report. Then it stops at the order, as its settings
        // have no unit.
        let ended = hgl_ai_deploy::serve(f.clients["deploy"].clone(), &f.opts, &boot).await;
        let why = ended.unwrap_err().to_string();
        assert!(why.starts_with("unknown unit deploy"), "{why}");
        reports.next().await.unwrap().unwrap();
        assert_eq!(noted(&f).is_some(), kept, "{state}");
        running.stop().await.unwrap();
    }
}

/// The step of a roll of deploy itself after which all of it stops. The marker is there
/// from `Marked` until `Unmarked`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Marked,
    Journaled,
    Replaced,
    Installed,
    /// The old agent has ended, and the new one was just started.
    Started,
    Unmarked,
    Over,
    /// The new one failed, and the helper goes back.
    BackJournaled,
    BackReplaced,
    Back,
    /// The new one was refused, the helper could not go back, and the old one has ended.
    Broken,
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stop {
    /// Of the agent, or of the way back if that runs.
    Kill,
    Reboot,
}

/// What is on this host when it stops, and what the service does with it.
struct Cut {
    f: Fleet,
    running: hgl_ai_kit::Running,
    p: Plan,
    local: Fake,
    /// The program there now.
    disk: &'static str,
    /// The program of the run that was stopped.
    ran: &'static str,
}

fn image(version: &str, build: &str) -> Image {
    Image {
        version: version.into(),
        build: build.into(),
    }
}
fn complete(new: bool) -> Inspection {
    let (main, base) = (image(MAIN, DEPLOY_BUILD), image(OLD, BASE));
    let (installed, previous) = if new { (main, base) } else { (base, main) };
    Inspection::Complete {
        installed,
        previous: Some(previous),
    }
}

impl Cut {
    async fn after(step: Step) -> Self {
        let (f, running, p, mut local) = own().await;
        if step == Step::Broken {
            (local.fail, local.broken) = (true, true);
        }
        let before = match step {
            Step::Marked | Step::Journaled | Step::Replaced | Step::Installed => {
                local.stop = Some(tokio::sync::Notify::new());
                tokio::select! {
                    _ = f.apply(&p, &local) => panic!("the install ended"),
                    () = local.stop.as_ref().unwrap().notified() => {}
                }
                local.stop = None;
                None
            }
            _ => {
                f.apply(&p, &local).await.unwrap();
                Some(f.hub("deploy").doc_get(HOST).await.unwrap().unwrap().value)
            }
        };
        assert_eq!(noted(&f).as_deref(), Some(STAMP));
        if matches!(step, Step::Unmarked | Step::Over) {
            local.replaced = false;
            f.apply(&p, &local).await.unwrap();
            assert!(noted(&f).is_none());
        }
        if step == Step::Unmarked {
            // The report does not say it yet.
            let h = f.hub("deploy");
            let doc = h.doc_get(HOST).await.unwrap().unwrap();
            h.doc_update(HOST, before.unwrap(), doc.revision)
                .await
                .unwrap();
        }
        // A program that was cut off is no fault of the helper, which works again.
        (local.fail, local.broken) = (false, false);
        let halfway = || Inspection::Incomplete {
            candidate: image(MAIN, DEPLOY_BUILD),
            prior: image(OLD, BASE),
        };
        let (found, disk, ran) = match step {
            Step::Marked => (complete(false), OLD, OLD),
            Step::Journaled => (halfway(), OLD, OLD),
            Step::Replaced => (halfway(), MAIN, OLD),
            Step::Installed | Step::Broken => (complete(true), MAIN, OLD),
            Step::Started | Step::Unmarked | Step::Over => (complete(true), MAIN, MAIN),
            Step::BackJournaled => (halfway(), MAIN, MAIN),
            Step::BackReplaced => (halfway(), OLD, MAIN),
            Step::Back => (complete(false), OLD, MAIN),
        };
        *local.image.lock().unwrap() = found;
        Self {
            f,
            running,
            p,
            local,
            disk,
            ran,
        }
    }

    /// The service's own step once a run has failed, before the next start. True if it
    /// put the version before back.
    fn way_back(&mut self) -> bool {
        // The run began with another program: that one failed, not the one there now.
        if self.ran != self.disk {
            return false;
        }
        let mut found = self.local.image.lock().unwrap();
        let (Inspection::Complete {
            installed: image, ..
        }
        | Inspection::Incomplete {
            candidate: image, ..
        }) = &*found;
        if noted(&self.f) != Some(format!("{}\n", image.stamp())) {
            return false;
        }
        *found = complete(false);
        self.disk = OLD;
        true
    }

    /// systemd starts what is there until one runs. Each start, in order.
    fn start(&mut self, good: bool) -> Vec<&'static str> {
        let mut starts = vec![];
        loop {
            self.ran = self.disk;
            starts.push(self.disk);
            if self.disk == OLD || good {
                return starts;
            }
            assert!(self.way_back(), "a program that cannot start stays");
        }
    }

    /// The agent that runs takes its next round.
    async fn round(&mut self) {
        self.local.replaced = false;
        round(&self.f, &self.p, &self.local).await;
    }
}

/// A round of the agent. Rules answer if it asks for a pin.
async fn round(f: &Fleet, p: &Plan, local: &Fake) {
    let pinned = async {
        f.answer("rules", "req.rules.set", json!({"changed":1}))
            .await;
        std::future::pending().await
    };
    tokio::select! {
        ended = f.apply(p, local) => ended.unwrap(),
        () = pinned => {}
    }
}

/// The new version starts or not, the starts, the version at the end, why it failed.
type Row = (
    Step,
    Stop,
    bool,
    &'static [&'static str],
    &'static str,
    Option<&'static str>,
);

/// A stop after each step, and who goes on: what systemd starts, and how the order ends.
#[tokio::test(start_paused = true)]
async fn a_stop_after_any_step_leaves_an_agent_that_ends_the_order() {
    use {Step::*, Stop::*};
    const NEW: &str = MAIN;
    const HALF: &str = "incomplete transaction";
    const FAILED: &str = "the new agent did not start";
    let table: &[Row] = &[
        (Marked, Kill, true, &[OLD], OLD, None),
        (Marked, Reboot, true, &[OLD], OLD, None),
        (Journaled, Kill, true, &[OLD], OLD, None),
        (Journaled, Reboot, true, &[OLD], OLD, None),
        (Replaced, Kill, true, &[NEW], OLD, None),
        (Replaced, Reboot, true, &[NEW], OLD, None),
        (Installed, Kill, true, &[NEW], NEW, None),
        (Installed, Reboot, true, &[NEW], NEW, None),
        // The new one is taken for one that fails.
        (Started, Kill, true, &[OLD], OLD, Some(FAILED)),
        (Started, Reboot, true, &[NEW], NEW, None),
        (Unmarked, Kill, true, &[NEW], NEW, None),
        (Unmarked, Reboot, true, &[NEW], NEW, None),
        (Over, Kill, true, &[NEW], NEW, None),
        (Over, Reboot, true, &[NEW], NEW, None),
        (Marked, Kill, false, &[OLD], OLD, None),
        (Marked, Reboot, false, &[OLD], OLD, None),
        (Journaled, Kill, false, &[OLD], OLD, None),
        (Journaled, Reboot, false, &[OLD], OLD, None),
        (Replaced, Kill, false, &[NEW, OLD], OLD, None),
        (Replaced, Reboot, false, &[NEW, OLD], OLD, None),
        (Installed, Kill, false, &[NEW, OLD], OLD, None),
        (Installed, Reboot, false, &[NEW, OLD], OLD, None),
        (Started, Kill, false, &[OLD], OLD, Some(FAILED)),
        (Started, Reboot, false, &[NEW, OLD], OLD, Some(FAILED)),
        (BackJournaled, Kill, false, &[NEW, OLD], OLD, Some(FAILED)),
        (BackJournaled, Reboot, false, &[NEW, OLD], OLD, Some(FAILED)),
        (BackReplaced, Kill, false, &[OLD], OLD, Some(HALF)),
        (BackReplaced, Reboot, false, &[OLD], OLD, Some(HALF)),
        (Back, Kill, false, &[OLD], OLD, Some(FAILED)),
        (Back, Reboot, false, &[OLD], OLD, Some(FAILED)),
    ];
    for &(step, stop, good, starts, version, failed) in table {
        let case = format!("{step:?}, {stop:?}, the new one starts: {good}");
        let mut cut = Cut::after(step).await;
        // A way back that was killed is not repeated before the next start.
        let backing = matches!(step, BackJournaled | BackReplaced | Back);
        if stop == Kill && !backing {
            cut.way_back();
        }
        assert_eq!(cut.start(good), starts, "{case}");
        cut.round().await;
        let ended = unit(&cut.f).await;
        assert_eq!(
            (&ended["state"], &ended["installed"]),
            (&json!("idle"), &json!(version)),
            "{case}"
        );
        assert_eq!(ended["failed"][MAIN], json!(failed), "{case}");
        // Neither moved nor failed: the same version can be ordered again.
        let id = cut.p.flight.as_ref().unwrap().id();
        let again = version == OLD && failed.is_none();
        assert_eq!(
            ended["interrupted"],
            json!(again.then_some(id)),
            "{case}: {}",
            ended["reason"]
        );
        let Inspection::Complete { installed, .. } = cut.local.image.lock().unwrap().clone() else {
            panic!("{case}: left halfway");
        };
        assert_eq!(installed.version, version, "{case}");
        assert!(noted(&cut.f).is_none(), "{case}");
        cut.running.stop().await.unwrap();
    }
}

/// The same for an order that is broken. An agent runs again, and the operator ends it.
#[tokio::test(start_paused = true)]
async fn a_stop_of_a_broken_roll_leaves_an_agent() {
    for stop in [Stop::Kill, Stop::Reboot] {
        let mut cut = Cut::after(Step::Broken).await;
        assert_eq!(unit(&cut.f).await["state"], "broken");
        if stop == Stop::Kill {
            assert!(!cut.way_back(), "the old one failed");
        }
        assert_eq!(cut.start(false), [MAIN, OLD], "{stop:?}");
        cut.round().await;
        assert_eq!(unit(&cut.f).await["state"], "broken");
        assert_eq!(noted(&cut.f).as_deref(), Some(STAMP));
        cut.running.stop().await.unwrap();
    }
}
