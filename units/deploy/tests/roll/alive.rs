//! An agent at work saves its report between any two waits (hgl-ai#3012).
use super::*;

/// Notes the report's revision at the start of each wait.
struct Watched<'a> {
    fleet: &'a Fleet,
    local: Fake,
    refuse_hand_over: bool,
    waits: Mutex<Vec<(&'static str, u64)>>,
}

async fn revision(f: &Fleet) -> u64 {
    let doc = f.hub("deploy").doc_get(HOST).await.unwrap().unwrap();
    doc.revision.0
}

impl<'a> Watched<'a> {
    fn new(fleet: &'a Fleet, local: Fake) -> Self {
        Self {
            fleet,
            local,
            refuse_hand_over: false,
            waits: Mutex::default(),
        }
    }
    async fn wait(&self, what: &'static str) {
        let at = revision(self.fleet).await;
        self.waits.lock().unwrap().push((what, at));
    }
    /// Each wait of a pass that began at `start` follows a save of its own.
    fn check_saves(&self, start: u64, expected: &[&str]) {
        let waits = std::mem::take(&mut *self.waits.lock().unwrap());
        let names: Vec<_> = waits.iter().map(|(what, _)| *what).collect();
        assert_eq!(names, expected);
        let mut last = start;
        for (what, at) in waits {
            assert!(at > last, "no save before {what}");
            last = at;
        }
    }
}

#[async_trait::async_trait]
impl Helper for Watched<'_> {
    async fn inspect(&self) -> Result<Inspection> {
        self.wait("inspect").await;
        self.local.inspect().await
    }
    async fn check(
        &self,
        hub: &dyn Hub,
        build: &Value,
        main: &Image,
        base: &Image,
        report: &mut dyn Report,
    ) -> Result<()> {
        self.wait("selection").await;
        report.before_wait().await?;
        self.wait("fetch").await;
        let clock = &self.fleet.memory.as_ref().unwrap().1;
        let before = revision(self.fleet).await;
        // Two parts within `fetch_save_seconds` and one after it.
        for (seconds, saves) in [(30, 0), (29, 0), (1, 1), (59, 1)] {
            clock.advance(chrono::Duration::seconds(seconds));
            report.while_waiting().await?;
            assert_eq!(revision(self.fleet).await, before + saves);
        }
        report.before_wait().await?;
        self.wait("check").await;
        self.local.check(hub, build, main, base, report).await
    }
    async fn install(&self) -> Result<()> {
        self.wait("install").await;
        self.local.install().await
    }
    async fn rollback(&self) -> Result<()> {
        self.wait("rollback").await;
        self.local.rollback().await
    }
    async fn hand_over(&self, report: &mut dyn Report) -> Result<()> {
        self.wait("selection").await;
        report.before_wait().await?;
        self.wait("start").await;
        anyhow::ensure!(!self.refuse_hand_over, "refused");
        Ok(())
    }
    async fn settle(&self, success: bool) -> Result<Settled> {
        self.wait(if success { "drain" } else { "abandon" }).await;
        self.local.settle(success).await
    }
    async fn command_health(&self) -> Result<Value> {
        self.wait("health").await;
        self.local.command_health().await
    }
}

async fn apply(f: &Fleet, p: &Plan, local: &dyn Helper) -> Result<()> {
    let mut store = Store::load(f.hub("deploy"), &f.opts.host).await?;
    store.apply(p, &f.opts, &f.schemas, local).await
}

async fn unit(f: &Fleet) -> Value {
    f.report().await["units"]["builder"].clone()
}

const CHECKS: [&str; 5] = ["inspect", "selection", "fetch", "check", "install"];
const BACK: [&str; 4] = ["rollback", "inspect", "abandon", "health"];

#[tokio::test(start_paused = true)]
async fn each_wait_of_a_roll_and_of_a_roll_back_follows_a_save() {
    let started = ["inspect", "selection", "start"];
    for (fail, refuse, then) in [
        (false, false, &["health", "drain"][..]),
        (true, false, &["health"]),
        (false, true, &[]),
    ] {
        let (f, running) = memory().await;
        f.seed_builder().await;
        let p = f.tick().await;
        let mut local = Watched::new(&f, Fake::new(fail));
        local.refuse_hand_over = refuse;
        let start = revision(&f).await;
        let back = fail || refuse;
        if back {
            let pin = f.answer("rules", "req.rules.set", json!({"changed":1}));
            let (done, _) = tokio::join!(apply(&f, &p, &local), pin);
            done.unwrap();
        } else {
            apply(&f, &p, &local).await.unwrap();
        }
        let mut expected = [&CHECKS[..], &started, then].concat();
        if back {
            expected.extend(BACK);
        }
        local.check_saves(start, &expected);
        let installed = if back { OLD } else { MAIN };
        assert_eq!(unit(&f).await["installed"], installed);
        running.stop().await.unwrap();
    }
}

// A later pass starts with a report as old as its wait for a wake.
#[tokio::test(start_paused = true)]
async fn a_pass_that_goes_on_saves_before_its_first_wait() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let p = f.tick().await;
    let mut stopped = Fake::new(false);
    stopped.stop = Some(tokio::sync::Notify::new());
    tokio::select! {
        r = f.apply(&p, &stopped) => panic!("not stopped: {r:?}"),
        () = stopped.stop.as_ref().unwrap().notified() => {}
    }
    stopped.stop = None;
    stopped.install().await.unwrap();
    let state = unit(&f).await;
    assert_eq!(state["state"], "installing");
    let start = revision(&f).await;
    let local = Watched::new(&f, stopped);
    apply(&f, &p, &local).await.unwrap();
    let expected = ["inspect", "selection", "start", "health", "drain"];
    local.check_saves(start, &expected);
    running.stop().await.unwrap();
}

/// PC-10: a save that fails ends the pass. Wherever that is, the later passes finish the
/// roll or its roll-back, and the install is asked once.
#[tokio::test(start_paused = true)]
async fn a_pass_that_ends_at_any_save_is_finished_by_the_next() {
    for (fail, installed) in [(false, MAIN), (true, OLD)] {
        let mut cuts = 0;
        loop {
            let (f, running) = memory().await;
            f.seed_builder().await;
            let hub = f.memory.as_ref().unwrap().0.clone();
            let local = Watched::new(&f, Fake::new(fail));
            hub.cut(HOST, cuts);
            let run = async {
                let mut ended = 0;
                loop {
                    let p = f.tick().await;
                    if p.flight.is_none() {
                        // An order that ended before its install is given again.
                        let calls = local.local.calls.lock().unwrap();
                        if calls.contains(&"install") {
                            return ended;
                        }
                        continue;
                    }
                    ended += usize::from(apply(&f, &p, &local).await.is_err());
                }
            };
            let pins = async {
                loop {
                    let value = json!({"changed":1});
                    f.answer("rules", "req.rules.set", value).await;
                }
            };
            let ended = tokio::select! {
                ended = run => ended,
                () = pins => unreachable!(),
            };
            let record = unit(&f).await;
            assert_eq!(record["installed"], installed, "cut {cuts}: {record}");
            assert_eq!(record["state"], "idle");
            let calls = local.local.calls.lock().unwrap().clone();
            let count = |name| calls.iter().filter(|call| **call == name).count();
            assert_eq!(count("install"), 1, "cut {cuts}: {calls:?}");
            assert_eq!(count("rollback"), usize::from(fail), "cut {cuts}");
            running.stop().await.unwrap();
            if ended == 0 {
                break;
            }
            cuts += 1;
        }
        assert!(cuts > 12, "{cuts}");
    }
}
