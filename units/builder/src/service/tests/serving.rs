//! The worker on a scripted hub, checkout, executor and clock.
mod gates;
mod listed;
mod merged;
mod newer;
mod programs;
mod recovery;
mod rolls;
use super::{
    faulty::{Fault, Faulty},
    *,
};
use crate::exec::{StepRun, StepSpec, Workspace};
use crate::lane::scripted::{HEAD, Script, Tree};
use std::sync::mpsc;
use std::{fs, path::Path};
use tokio::sync::oneshot;

const PLACE: &str = "host-a=hgl-ai=12";
const RETRY: chrono::Duration = chrono::Duration::minutes(7);
const BUILT: &str = "evt.builder.built";

/// One slot, one task checkout and a recipe of the test's own.
struct Site {
    root: tempfile::TempDir,
    script: Arc<Script>,
    memory: MemoryHub,
    h: Bus,
    worker: Worker,
    clock: hgl_ai_kit::clock::ScriptedClock,
    armed: tokio::sync::mpsc::UnboundedReceiver<chrono::Duration>,
}

impl Site {
    async fn new(recipe: &str) -> Self {
        Self::with(recipe, |_| {}).await
    }

    async fn with(recipe: &str, set: impl FnOnce(&mut crate::config::Builder)) -> Self {
        Self::with_unit("demo", recipe, None, set).await
    }

    async fn with_unit(
        unit: &'static str,
        recipe: &str,
        ready_base: Option<&'static str>,
        set: impl FnOnce(&mut crate::config::Builder),
    ) -> Self {
        Self::with_repo(
            crate::unit::HOME,
            unit,
            recipe,
            ready_base,
            Some(crate::unit::HOME),
            set,
        )
        .await
    }

    async fn with_lib(
        unit: &'static str,
        recipe: &str,
        set: impl FnOnce(&mut crate::config::Builder),
    ) -> Self {
        Self::with_repo_target(
            crate::unit::HOME,
            unit,
            true,
            recipe,
            None,
            Some(crate::unit::HOME),
            set,
        )
        .await
    }

    async fn with_repo(
        repo: &str,
        unit: &'static str,
        recipe: &str,
        ready_base: Option<&'static str>,
        judge: Option<&str>,
        set: impl FnOnce(&mut crate::config::Builder),
    ) -> Self {
        Self::with_repo_target(repo, unit, false, recipe, ready_base, judge, set).await
    }

    async fn with_repo_target(
        repo: &str,
        unit: &'static str,
        is_lib: bool,
        recipe: &str,
        ready_base: Option<&'static str>,
        judge: Option<&str>,
        set: impl FnOnce(&mut crate::config::Builder),
    ) -> Self {
        let recipe = format!("repo='{repo}'\nunit='{unit}'\n{recipe}");
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        let task = dir.join("task");
        let target_dir = if is_lib {
            crate::unit::lib_dir(unit)
        } else {
            crate::unit::dir(unit)
        };
        let tests = task
            .join("src")
            .join(crate::unit::path_in(&target_dir, "tests.toml"));
        fs::create_dir_all(tests.parent().unwrap()).unwrap();
        fs::write(&tests, "").unwrap();
        let checks = dir.join("checks");
        fs::write(&checks, "checks").unwrap();
        let mut cfg: crate::lane::Settings = serde_json::from_value(json!({
            "host":"host-a", "root":dir.join("service"), "tree":"unused", "checks":checks,
            "toolchain":"fixture", "judge_repository":judge
        }))
        .unwrap();
        let file = dir.join("host.toml");
        fs::write(&file, "[builder]\n").unwrap();
        cfg.waits = crate::waits::Live::of(file);
        let script = Arc::new(Script {
            recipe,
            unit: Some(unit),
            is_lib,
            ready_base,
            ..Default::default()
        });
        *script.tree.lock().unwrap() = Tree {
            checkout: json!({"key":format!("host-a={repo}=12"), "dir":task}),
            list: Some(json!([])),
            ..Default::default()
        };
        cfg.script = Some(script.clone());
        cfg.resources.concurrency = 1;
        set(&mut cfg.resources);
        let clock = hgl_ai_kit::clock::ScriptedClock::at_epoch();
        let (sender, armed) = tokio::sync::mpsc::unbounded_channel();
        let (memory, h) = on(MemoryHub::new(Arc::new(Waits {
            clock: clock.clone(),
            armed: sender,
        })));
        let worker = Worker::new(Lane::new(cfg).await.unwrap());
        worker.shows.send_replace(Some(1));
        Self {
            root,
            script,
            memory,
            h,
            worker,
            clock,
            armed,
        }
    }

    fn run(
        &self,
        run: impl Fn(&Workspace, &StepSpec, &Path, &Cancel) -> StepRun + Send + Sync + 'static,
    ) {
        *self.script.run.lock().unwrap() = Some(Arc::new(run));
    }

    /// The first step tells the test when to proceed. Dropping the sender also
    /// releases it, including on an assertion failure.
    fn hold_step(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (started, up) = oneshot::channel();
        let (go, resume) = oneshot::channel();
        let weak = Arc::downgrade(&self.script);
        let first = Mutex::new(Some((started, resume)));
        self.run(move |_, _, _, cancel| {
            let pending = first.lock().unwrap().take();
            if let Some((started, resume)) = pending {
                let _ = started.send(());
                let (stop, stopped) = oneshot::channel();
                let stop = Mutex::new(Some(stop));
                let _hook = cancel.hook(move || {
                    let _ = stop.lock().unwrap().take().unwrap().send(());
                });
                futures::executor::block_on(futures::future::select(resume, stopped));
                if cancel.is_cancelled() {
                    weak.upgrade()
                        .unwrap()
                        .tree
                        .lock()
                        .unwrap()
                        .events
                        .push(json!("exited"));
                    return StepRun {
                        stopped: true,
                        ..Default::default()
                    };
                }
            }
            Script::pass()
        });
        (up, go)
    }

    fn list_build(&self) {
        let mut tree = self.script.tree.lock().unwrap();
        tree.list = Some(
            json!([{"host":"host-a","key":PLACE,"path":tree.checkout["dir"],
            "user":{"kind":"build","build":FIRST}}]),
        );
    }

    async fn hold_make(&self) -> mpsc::Sender<()> {
        self.hold_phase(&self.script.make, FIRST, self.submit(FIRST))
            .await
    }

    async fn hold_phase(
        &self,
        hook: &Mutex<Option<Box<dyn FnOnce() + Send>>>,
        id: &str,
        trigger: impl Future<Output = ()>,
    ) -> mpsc::Sender<()> {
        let (started, up) = oneshot::channel();
        let (go, resume) = mpsc::channel();
        *hook.lock().unwrap() = Some(Box::new(move || {
            let _ = started.send(());
            let _ = resume.recv();
        }));
        trigger.await;
        tokio::select! {
            started = up => started.unwrap(),
            row = self.ended(id) => panic!("ended before the held phase: {row}"),
        }
        go
    }

    /// Once this worker, which has lost its build, waits for its next try to free the
    /// checkout: that try is then due. No other wait has [`RETRY`].
    async fn next_try(&mut self) {
        let waits = async { while self.armed.recv().await.unwrap() != RETRY {} };
        tokio::select! {
            () = waits => self.clock.advance(RETRY),
            () = self.worker.drained() => panic!("the checkout was given up"),
        }
    }

    /// The hub does not take the first write after the build's inputs are known.
    async fn submit_and_lose_the_next_write(&self, id: &str, ask: Value) {
        let wrote = format!("wrote:{}", key(id));
        let mut gate = self.memory.gate(&wrote);
        self.worker.submit(self.h.clone(), ask).await.unwrap();
        loop {
            gate.reached().await;
            if self.saved(id).await["fingerprint"].is_string() {
                self.memory.cut(&key(id), 0);
                gate.open();
                return;
            }
            let next = self.memory.gate(&wrote);
            gate.open();
            gate = next;
        }
    }

    async fn saved(&self, id: &str) -> Value {
        get(self.h.as_ref(), id).await.unwrap().value
    }

    async fn passes_after_waiting<G>(&self, waiting: &tokio::sync::Notify, held: G) {
        self.submit(FIRST).await;
        tokio::select! {
            () = waiting.notified() => {},
            row = self.ended(FIRST) => panic!("build ended before waiting for the resource: {row}"),
        }
        self.clock.advance(chrono::Duration::hours(1));
        drop(held);
        let row = self.ended(FIRST).await;
        assert_eq!(row["status"], "pass", "{row}");
        self.worker.drained().await;
    }

    /// [`Self::ended`], where each next try to save the result is due at once.
    async fn ended_after_tries(&mut self, id: &str) -> Value {
        let retry = crate::waits::Waits::default().result_retry;
        let retry = chrono::Duration::from_std(retry).unwrap();
        let none = tokio::sync::mpsc::unbounded_channel().1;
        let mut armed = std::mem::replace(&mut self.armed, none);
        let retries = async {
            while let Some(wait) = armed.recv().await {
                if wait == retry {
                    self.clock.advance(retry);
                }
            }
        };
        tokio::select! {
            row = self.ended(id) => row,
            () = retries => unreachable!("the site has the clock"),
        }
    }
}

/// Exercise the same worker API with either checkout.
trait Requests {
    fn parts(&self) -> (&Worker, &Bus, &str);

    fn ask(&self, id: &str) -> Value {
        let (worker, hub, head) = self.parts();
        let body = json!({"id":id,"repo":"hgl-ai","issue":12,"unit":"demo","head":head,
            "purpose":"ready"});
        let asked = json!({"request":{"env":{"id":format!("ask-{id}")},"body":body}});
        worker.initial(hub.as_ref(), id, asked)
    }

    async fn submit(&self, id: &str) {
        let (worker, hub, _) = self.parts();
        worker.submit(hub.clone(), self.ask(id)).await.unwrap();
    }

    async fn ended(&self, id: &str) -> Value {
        let (_, hub, _) = self.parts();
        let mut updates = hub.doc_watch(&key(id)).await.unwrap();
        loop {
            let row = updates.next().await.unwrap().unwrap().value;
            if !pending(&row) {
                return row;
            }
        }
    }

    async fn over(&self, id: &str, body: Value) -> Result<Changed> {
        let (worker, hub, _) = self.parts();
        let ov = serde_json::from_value(body.clone()).unwrap();
        let mut ask = message(&body);
        ask.env.id = id.into();
        worker.way(hub.clone(), &ask, &ov).await
    }
}

impl Requests for Site {
    fn parts(&self) -> (&Worker, &Bus, &str) {
        (&self.worker, &self.h, HEAD)
    }
}

/// hgl-ai#3024
#[tokio::test(start_paused = true)]
async fn a_handover_ends_while_a_build_waits_for_a_queued_fresh_build() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    site.submit(FIRST).await;
    let old = site.ended(FIRST).await;
    assert_eq!(old["status"], "pass", "{old}");
    site.worker.drained().await;

    // SECOND finds FIRST's result. Another build takes the slot, and only
    // then is FIRST replaced: its fresh build queues behind that slot.
    let gate = site
        .memory
        .gate(&format!("get:{}", field(&old, "fingerprint").unwrap()));
    site.submit(SECOND).await;
    gate.reached().await;
    // SECOND has the only place until it waits for THIRD.
    let mut fresh = site.ask(THIRD);
    fresh["replaces"] = FIRST.into();
    let first = get(site.h.as_ref(), FIRST).await.unwrap();
    let mut replaced = first.value;
    replaced["replaced"] = json!({"by":THIRD,"override":"fresh"});
    replaced["replacement"] = fresh.clone();
    site.h
        .doc_update(&key(FIRST), replaced, first.revision)
        .await
        .unwrap();
    site.worker.submit(site.h.clone(), fresh).await.unwrap();
    site.worker.quiesce();
    gate.open();
    site.worker.drained().await;
    for id in [SECOND, THIRD] {
        let row = site.saved(id).await;
        assert_eq!(row["status"], "queued", "{row}");
        assert!(row["taking_tree"].is_null(), "{row}");
    }

    let next = Worker::new(Lane::new(site.worker.lane.cfg.clone()).await.unwrap());
    next.reconcile_runs(site.h.clone()).await.unwrap();
    next.drained().await;
    let fresh = site.saved(THIRD).await;
    assert_eq!(fresh["status"], "pass", "{fresh}");
    assert!(fresh["reused"].is_null(), "{fresh}");
    let follower = site.saved(SECOND).await;
    assert_eq!(follower["status"], "pass", "{follower}");
    assert_eq!(follower["reused"]["from"], THIRD);
}

#[tokio::test(start_paused = true)]
async fn repeated_ready_retains_an_independent_pass_and_runs_the_timed_out_step() {
    fn step<'a>(row: &'a Value, name: &str) -> &'a Value {
        row["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["name"] == name)
            .unwrap_or_else(|| panic!("missing step {name}: {row}"))
    }

    let site = Site::new(
        "[[source]]
name='ccache-linux'
url='https://example.invalid/ccache.tar.gz'
sha256='0bc8e7d2f7f23a9c31d824955d51e6b61eb4ffbe32ae2615696769d87c3a07a2'
[[step]]
name='lint'
run='cargo clippy --message-format=json'
parser='cargo'
parallel_safe=true
[[step]]
name='runtime-plain'
run='cmake --build cpp-plain'
env={CXX='g++-15'}
cxx_cache={source='ccache-linux', mode='plain'}
parser='gcc'
parallel_safe=true
[[step]]
name='runtime-plain-test'
run='ctest --test-dir cpp-plain'
needs=['step:runtime-plain']
parser='ctest'
parallel_safe=true
[[step]]
name='compile'
run='true'
parallel_safe=true
[[step]]
name='check'
run='true'
needs=['step:compile']
parallel_safe=true
",
    )
    .await;
    site.run(|_, step, log, _| match step.name.as_str() {
        "lint" | "compile" | "runtime-plain" => Script::pass(),
        "runtime-plain-test" => {
            fs::write(log, "1/1 Test #1: smoke .... Passed 0.01 sec\n").unwrap();
            Script::pass()
        }
        "check" => StepRun {
            exit: Some(1),
            limit: Some("time"),
            ..Default::default()
        },
        name => panic!("unexpected step {name}"),
    });
    site.submit(FIRST).await;
    let first = site.ended(FIRST).await;
    assert_eq!(step(&first, "lint")["status"], "pass", "{first}");
    assert_eq!(step(&first, "check")["limit"], "time", "{first}");
    site.worker.drained().await;

    site.run(|_, step, _, _| {
        assert!(matches!(step.name.as_str(), "compile" | "check"));
        Script::pass()
    });
    site.submit(SECOND).await;
    let second = site.ended(SECOND).await;
    assert_eq!(second["status"], "pass", "{second}");
    let retained = format!("passed in {FIRST}");
    for name in ["lint", "runtime-plain", "runtime-plain-test"] {
        assert_eq!(step(&second, name)["reason"], retained, "{second}");
    }
    let tests = json!([1, 0, 0]);
    assert_eq!(step(&first, "runtime-plain-test")["test_counts"], tests);
    assert_eq!(step(&second, "runtime-plain-test")["test_counts"], tests);
    let logs = site.worker.lane.log_dir(SECOND).unwrap();
    let summary = crate::store::saved_builder_result(&logs, SECOND, None).unwrap();
    assert_eq!(summary.tests.passed, 1);
    for name in ["compile", "check"] {
        let rerun = step(&second, name);
        assert_eq!(rerun["status"], "pass", "{second}");
        assert!(rerun["reason"].is_null(), "{second}");
    }
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn immediate_reuse_keeps_its_pass_when_takeover_pauses_cleanup() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    site.submit(FIRST).await;
    let first = site.ended(FIRST).await;
    assert_eq!(first["status"], "pass", "{first}");
    site.worker.drained().await;

    // FIRST already passed. SECOND goes straight from the claim read to cleanup.
    let inputs = field(&first, "fingerprint").unwrap();
    let claim = site.memory.gate(&format!("get:{inputs}"));
    site.submit(SECOND).await;
    claim.reached().await;
    let cleanup = site.memory.gate(&format!("wrote:{}", key(SECOND)));
    claim.open();
    cleanup.reached().await;
    assert_eq!(site.saved(SECOND).await["phase"], "cleanup");
    let paused = site.worker.slots.pause();
    assert!(paused.idle().now_or_never().is_none());
    cleanup.open();

    let row = site.ended(SECOND).await;
    assert_eq!(row["status"], "pass", "{row}");
    assert_eq!(row["reused"]["from"], FIRST);
    assert!(row["taking_tree"].is_null());
    paused.idle().await;
    site.worker.drained().await;
}

async fn follower_behind_a_failed_leader(site: &Site) -> (String, queue::Hold) {
    site.submit(FIRST).await;
    let old = site.ended(FIRST).await;
    assert_eq!(old["status"], "pass", "{old}");
    site.worker.drained().await;
    let inputs = field(&old, "fingerprint").unwrap();
    let h = site.h.as_ref();
    owner::replace(h, inputs, json!({"id":THIRD}))
        .await
        .unwrap();
    let mut leader = site.ask(THIRD);
    leader["host"] = "host-b".into();
    leader["status"] = "running".into();
    leader["fingerprint"] = inputs.into();
    let revision = h.doc_create(&key(THIRD), leader.clone()).await.unwrap();

    let slots = &site.worker.slots;
    let gate = site.memory.gate(&format!("get:{inputs}"));
    let (entered, started) = oneshot::channel();
    let (go, wait) = mpsc::channel::<()>();
    *site.script.free.lock().unwrap() = Some(Box::new(move || {
        let _ = entered.send(());
        let _ = wait.recv();
    }));
    site.submit(SECOND).await;
    gate.reached().await;
    // It has the only place, and lets it go to wait for THIRD.
    assert_eq!(slots.available_permits(), 0);
    gate.open();
    started.await.unwrap();
    assert_eq!(site.saved(SECOND).await["phase"], "cleanup");
    drop(go);
    let busy = slots.beside_build(Some(queue::tree(&site.ask(FIRST))), FIRST, &Value::Null);
    leader["status"] = "not-run".into();
    leader["published"] = true.into();
    h.doc_update(&key(THIRD), leader, revision).await.unwrap();
    slots.asked().await;
    (inputs.into(), busy)
}

#[tokio::test(start_paused = true)]
async fn a_follower_shows_the_second_preparation_after_a_failed_leader() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let (_, busy) = follower_behind_a_failed_leader(&site).await;
    let rows = site.h.doc_watch(&key(SECOND)).await.unwrap();
    let waiting = rows
        .filter(|row| std::future::ready(row.as_ref().unwrap().value["reason"].is_string()))
        .next()
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(
        waiting["reason"],
        format!(
            "waits for the checkout of {FIRST} (queue order: ready) (first by age at 20261218T010000Z)"
        )
    );
    assert_eq!(waiting["queue_position"], 1);
    let go = site
        .hold_phase(&site.script.make, SECOND, async { drop(busy) })
        .await;
    let preparing = site.saved(SECOND).await;
    assert_eq!(preparing["phase"], "prepare: checkout");
    assert!(preparing["reason"].is_null() && preparing["queue_position"].is_null());
    drop(go);
    assert_eq!(site.ended(SECOND).await["status"], "pass");
    site.worker.drained().await;
}

/// hgl-ai#4955: it had let its place go to wait for another build, which gave no result.
/// Then the owner task ends, and with it what this builder knows of the others' places.
#[tokio::test(start_paused = true)]
async fn a_build_that_waits_for_a_place_again_is_queued_once_none_is_given() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let (inputs, _busy) = follower_behind_a_failed_leader(&site).await;
    let h = site.h.as_ref();
    // The follower owns no slot while waiting to lead. Neither a long
    // wait nor losing the places can turn it into a timeout fault.
    site.clock.advance(chrono::Duration::hours(1));
    // Its checkout is free by now. A list of tree that fails must not cost it its place in
    // the queue.
    site.script.tree.lock().unwrap().list = None;
    assert!(site.worker.lane.free_owned(SECOND).is_err());

    let other = crate::live::Live::new(&site.worker.lane.cfg.root);
    other.begin().unwrap();
    drop(site.worker.look_beside(h).await.unwrap());
    // No build ends, and nothing fences or stops this one yet.
    site.worker.drained().await;
    let row = site.saved(SECOND).await;
    assert_eq!(row["status"], "queued", "{row}");
    assert!(row["taking_tree"].is_null(), "{row}");
    assert!(h.doc_get(&inputs).await.unwrap().is_none());

    site.script.tree.lock().unwrap().list = Some(json!([]));
    let next = Worker::new(Lane::new(site.worker.lane.cfg.clone()).await.unwrap());
    next.reconcile_runs(site.h.clone()).await.unwrap();
    next.drained().await;
    let row = site.saved(SECOND).await;
    assert_eq!(row["status"], "pass", "{row}");
}

/// hgl-ai#3229: a handover through `builder serve`, both on one root. The outgoing one
/// has the root to the end of its last step, and an admission beside it counts that step.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_handover_through_serve_keeps_one_root_and_one_ledger() {
    const MIB: u64 = 1 << 20;
    const CONTROL: &str = "doc.builder.control.host-a";
    let recipe = "[[step]]\nname='lint'\nrun='true'\n";
    let mut site = Site::with(recipe, |r| {
        r.step_reserve_gib = Some(0);
        r.step_unmeasured_gib = Some(1);
    })
    .await;
    // With an identity of its host a builder shows when it stops taking requests.
    site.memory = MemoryHub::scripted().0;
    site.memory.rights(&crate::rights(true));
    site.h = Arc::new(site.memory.connect("builder.host-a"));
    let h = site.h.as_ref();
    let serve = || {
        let cfg = site.worker.lane.cfg.clone();
        crate::cli::serve(
            site.h.clone(),
            cfg,
            futures::stream::pending(),
            Default::default(),
        )
    };
    let reserved = |row: &Value| {
        assert_eq!(row["status"], "pass", "{row}");
        let steps = row["steps"].as_array().unwrap();
        let lint = steps.iter().find(|s| s["name"] == "lint").unwrap();
        lint["reserved_bytes"].clone()
    };

    h.doc_create(&key(FIRST), site.ask(FIRST)).await.unwrap();
    let (up, go) = site.hold_step();
    let (at_unlock, withdrawn_lock_held) = oneshot::channel();
    let (unlock, release_lock) = oneshot::channel();
    *site.script.before_unlock.lock().unwrap() = Some((at_unlock, release_lock));
    let mut outgoing = std::pin::pin!(serve());
    tokio::select! {
        ended = &mut outgoing => panic!("{:?}", ended.err()),
        row = site.ended(FIRST) => panic!("{row}"),
        line = up => line.unwrap(),
    }

    let handover = json!({"state":"handover"});
    owner::replace(h, CONTROL, handover.clone()).await.unwrap();
    let mut signs = h.doc_watch("doc.builder.sign.host-a").await.unwrap();
    let withdrawn =
        async { while signs.next().await.unwrap().unwrap().value["holds_secs"] != 0 {} };
    tokio::select! {
        ended = &mut outgoing => panic!("{:?}", ended.err()),
        () = withdrawn => {}
    }
    let mut second = site.ask(SECOND);
    second["replaces"] = FIRST.into();
    h.doc_create(&key(SECOND), second).await.unwrap();

    let owner = owner::owner_doc("host-a");
    let before = h.doc_get(&owner).await.unwrap().unwrap().revision;
    tokio::select! {
        ended = &mut outgoing => panic!("{:?}", ended.err()),
        held = withdrawn_lock_held => held.unwrap(),
    }

    // The successor comes too early. It is up, and takes neither the lane nor the handover.
    let mut successor = std::pin::pin!(serve());
    let ups = |h: &MemoryHub| {
        let stored = h.stored().into_iter();
        stored.filter(|s| s.subject == "evt.builder.up").count()
    };
    tokio::select! {
        ended = &mut outgoing => panic!("{:?}", ended.err()),
        ended = &mut successor => panic!("{:?}", ended.err()),
        () = site.memory.until(|h| ups(h) == 2) => {}
    }
    assert_eq!(h.doc_get(&owner).await.unwrap().unwrap().revision, before);
    let control = h.doc_get(CONTROL).await.unwrap().unwrap();
    assert_eq!(control.value, handover);
    assert_eq!(site.saved(FIRST).await["status"], "running");

    // One request stays in the queue across the release. Never leave the
    // blocking task waiting if an assertion unwinds before the retry.
    struct Stop(Cancel);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.cancel();
        }
    }
    let stop = Stop(Cancel::default());
    let wait = crate::exec::ResourceWait::unbounded("handover", &stop.0);
    let pool = site.worker.lane.pool().unwrap();
    let (_, all) = pool.figures();
    let build = pool.build();
    let mut incoming =
        tokio::task::spawn_blocking(move || build.provision(all, &wait, &mut |_| ()).map(drop));
    tokio::select! {
        ended = &mut outgoing => panic!("{:?}", ended.err()),
        early = &mut incoming => panic!("not held back by the running step: {early:?}"),
        () = pool.blocked.notified() => {}
    }
    unlock.send(()).unwrap();
    go.send(()).unwrap();
    outgoing.await.unwrap();
    pool.wake_waiters();
    incoming.await.unwrap().unwrap();
    assert_eq!(reserved(&site.saved(FIRST).await), 1024 * MIB);
    assert_eq!(site.saved(SECOND).await["status"], "queued");

    let row = tokio::select! {
        ended = &mut successor => panic!("{:?}", ended.err()),
        row = site.ended(SECOND) => row,
    };
    // As the outgoing one measured the step.
    assert_eq!(reserved(&row), (64 + 256) * MIB, "{row}");
    assert!(row["reused"].is_null(), "{row}");
    let control = h.doc_get(CONTROL).await.unwrap().unwrap();
    assert_eq!(control.value, json!({"state":"active"}));
    owner::replace(h, CONTROL, handover).await.unwrap();
    successor.await.unwrap();
}

/// hgl-ai#4090: the first stop would leave the running build to its end.
#[tokio::test(start_paused = true)]
async fn a_second_stop_ends_the_running_build_and_leaves_the_queued_one() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let (up, _go) = site.hold_step();
    let h = site.h.as_ref();
    for id in [FIRST, SECOND] {
        h.doc_create(&key(id), site.ask(id)).await.unwrap();
    }
    let (stop, stops) = futures::channel::mpsc::unbounded();
    let cfg = site.worker.lane.cfg.clone();
    let mut served = std::pin::pin!(crate::cli::serve(
        site.h.clone(),
        cfg,
        stops,
        Default::default()
    ));

    tokio::select! {
        ended = &mut served => panic!("{:?}", ended.err()),
        row = site.ended(FIRST) => panic!("ended before the step started: {row}"),
        row = site.ended(SECOND) => panic!("ended before the step started: {row}"),
        line = up => line.unwrap(),
    }
    // Either of them can have the one place.
    let mut ids = [FIRST, SECOND];
    if site.saved(FIRST).await["status"] != "running" {
        ids.reverse();
    }
    for _ in 0..2 {
        stop.unbounded_send(()).unwrap();
    }
    served.await.unwrap();
    let [ended, left] = [site.saved(ids[0]).await, site.saved(ids[1]).await];
    assert_eq!(ended["status"], "not-run", "{ended}");
    assert_eq!(ended["reason"], "ended", "{ended}");
    assert_eq!(left["status"], "queued", "{left}");
    // A stop is no order to a later builder.
    let control = h.doc_get("doc.builder.control.host-a").await.unwrap();
    assert!(control.is_none(), "{control:?}");
}

/// The start fails at the second record. The build of the first one is accepted by then, and
/// waits for the look at the checkouts, which such a start never comes to.
#[tokio::test(start_paused = true)]
async fn a_start_that_fails_begins_no_build() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    for id in [FIRST, SECOND] {
        let ask = site.ask(id);
        site.h.doc_create(&key(id), ask).await.unwrap();
    }
    site.memory.cut(&key(SECOND), 0);
    let cfg = site.worker.lane.cfg.clone();
    let served = crate::cli::serve(
        site.h.clone(),
        cfg,
        futures::stream::pending(),
        Default::default(),
    );
    assert!(served.await.is_err());
    for id in [FIRST, SECOND] {
        let left = site.saved(id).await;
        assert_eq!(left["status"], "queued", "{left}");
    }
    assert!(site.script.tree.lock().unwrap().makes.is_empty());
}

/// hgl-ai#4399: a builder that starts with an empty disk knows from the hub's records what
/// the steps of former builds used.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_step_reserves_what_the_records_show_after_a_start() {
    const MIB: u64 = 1 << 20;
    let mut site = Site::with("[[step]]\nname='lint'\nrun='true'\n", |r| {
        r.step_reserve_gib = Some(0);
        r.step_unmeasured_gib = Some(1);
    })
    .await;
    let lint = |row: &Value| {
        assert_eq!(row["status"], "pass", "{row}");
        let steps = row["steps"].as_array().unwrap();
        steps.iter().find(|s| s["name"] == "lint").unwrap().clone()
    };
    site.submit(FIRST).await;
    let first = lint(&site.ended(FIRST).await);
    assert_eq!(first["reserved_bytes"], 1024 * MIB, "{first}");
    // As the scripted executor reports for each step.
    assert_eq!(first["peak_bytes"], 64 * MIB);
    site.worker.drained().await;

    fs::remove_file(site.worker.lane.cfg.root.join("ledger/.peaks.v2")).unwrap();
    site.worker = Worker::new(Lane::new(site.worker.lane.cfg.clone()).await.unwrap());
    site.worker.shows.send_replace(Some(1));
    let ended = site.saved(FIRST).await;
    assert_eq!(ended["published"], true);
    let name = key(FIRST);
    let read = site.memory.gate(&format!("get:{name}"));
    tokio::select! {
        biased;
        () = read.reached() => panic!("startup read a historical build by key"),
        result = site.worker.reconcile_runs(site.h.clone()) => result.unwrap(),
    }
    read.open();
    let mut fresh = site.ask(SECOND);
    fresh["replaces"] = FIRST.into();
    site.worker.submit(site.h.clone(), fresh).await.unwrap();
    let second = lint(&site.ended(SECOND).await);
    assert_eq!(second["reserved_bytes"], (64 + 256) * MIB, "{second}");
    site.worker.drained().await;
}

/// hgl-ai#3847: the worker asked again while the host was not well, and got a copy of the
/// failure. It waits for an answer to that ask.
#[tokio::test(start_paused = true)]
async fn a_fresh_build_answers_the_last_ask_that_took_over_the_old_result() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    site.run(|_, _, _, _| StepRun {
        exit: Some(1),
        ..Script::pass()
    });
    let h = site.h.as_ref();
    for id in [FIRST, SECOND, THIRD] {
        site.submit(id).await;
        let row = site.ended(id).await;
        assert_eq!(row["status"], "fail", "{row}");
        site.worker.drained().await;
    }
    let third = site.saved(THIRD).await;
    assert_eq!(third["reused"]["from"], FIRST);
    // The same with an asker elsewhere, and one that has asked for something else since.
    for (id, host, issue, from) in [
        ("20261218-170000-00000a", "host-b", 13, FIRST),
        ("20261218-170000-00000b", "host-a", 14, FIRST),
        (
            "20261218-170000-00000c",
            "host-a",
            14,
            "20261218-170000-00000c",
        ),
    ] {
        let mut r = third.clone();
        (r["id"], r["host"]) = (id.into(), host.into());
        r["asked"]["request"]["body"]["issue"] = issue.into();
        r["issue"] = issue.into();
        r["reused"]["from"] = from.into();
        h.doc_create(&key(id), r).await.unwrap();
    }
    let old = site.saved(FIRST).await;
    let ask = message(&json!({}));
    let refused = site.worker.again(site.h.clone(), &ask, &old, "again");
    let refused = refused.await.unwrap_err().to_string();
    assert!(
        refused.contains(&format!("override fresh {FIRST}")),
        "{refused}"
    );

    site.run(|_, _, _, _| Script::pass());
    let body = json!({"way":"fresh","item":{"id":FIRST},"reason":"the host is well"});
    let ov = serde_json::from_value(body.clone()).unwrap();
    let mut told = Vec::new();
    // The second time as a redelivery.
    for _ in 0..2 {
        let ask = message(&body);
        let change = site.worker.way(site.h.clone(), &ask, &ov);
        told.push(change.await.unwrap().after.unwrap());
        site.worker.drained().await;
    }
    assert_eq!(told[0], told[1]);
    let after = &told[0];
    assert_eq!(after["again"], json!(["20261218-170000-00000a"]), "{after}");
    assert_eq!(after["answers"].as_array().unwrap().len(), 1, "{after}");
    let fresh = site.saved(field(after, "id").unwrap()).await;
    assert_eq!(
        (&fresh["status"], &fresh["reused"]),
        (&json!("pass"), &Value::Null)
    );
    let answer = site.saved(after["answers"][0].as_str().unwrap()).await;
    assert_eq!(answer["status"], "pass", "{answer}");
    assert_eq!(answer["reused"]["from"], fresh["id"]);
    assert_eq!(answer["asked"], third["asked"]);
    let told = |s: &hgl_ai_kit::hub::memory::Stored| s.subject == BUILT;
    let sent = site.memory.stored().into_iter().filter(told).count();
    assert_eq!(sent, 5, "three failures, the new build and the last ask");
}

/// hgl-ai#3877: all of it from the record, as the console reads it.
#[tokio::test(start_paused = true)]
async fn a_record_follows_its_build_from_the_queue_to_the_end() {
    let recipe = "[[step]]\nname='lint'\nrun='true'\n\
         [[step]]\nname='night'\non=['nightly']\nrun='true'\n\
         [[step]]\nname='test'\nneeds=['step:lint']\nrun='true'\n";
    let site = Site::new(recipe).await;
    let mut contracts = Contracts::built().unwrap();
    let slot = site.worker.slots.acquire().await.unwrap();
    let mut rows = site.h.doc_watch(&key(FIRST)).await.unwrap();
    site.submit(FIRST).await;
    let (mut slot, mut seen) = (Some(slot), Vec::new());
    let last = loop {
        let row = rows.next().await.unwrap().unwrap().value;
        if row["status"] == "queued" && !row["queue_position"].is_null() {
            assert_eq!(row["queue_position"], 1);
            let why = "waits for its turn on host-a, which runs one build at a time (queue order: ready) (first by age at 20261218T010000Z)";
            assert_eq!(row["reason"], why);
            drop(slot.take().expect("one place in the queue"));
        }
        if row["status"] == "running" {
            assert!(
                row["queue_position"].is_null() && row["reason"].is_null(),
                "{row}"
            );
        }
        if !pending(&row) {
            break row;
        }
        // The site's request has not the whole envelope.
        let mut errors = contracts.check("doc.builder.build.v2", &row);
        errors.retain(|e| !e.starts_with("/asked/request/env"));
        assert!(errors.is_empty(), "{errors:?} {row}");
        seen.push(row);
    };
    assert!(slot.is_none(), "the queue was never stated");
    assert_eq!(last["status"], "pass", "{last}");
    let steps = |r: &Value| r["steps"].as_array().unwrap().clone();
    let runs = |r: &Value| {
        let all = steps(r).into_iter();
        all.filter(|s| s["trigger_skip"].is_null())
            .collect::<Vec<_>>()
    };
    assert_eq!(last["total_steps"], steps(&last).len());
    let total = runs(&last).len();
    assert_eq!(steps(&last).len(), total + 1);
    for name in ["lint", "test", "pack"] {
        let at = |r: &&Value| {
            let mut now = runs(r).into_iter();
            now.any(|s| s["name"] == name && s["status"] == "running")
        };
        let row = seen.iter().find(at).unwrap_or_else(|| panic!("no {name}"));
        assert_eq!(row["total_steps"], total, "{row}");
        assert!(steps(row).iter().all(|s| s["log"].is_null()), "{row}");
    }
    let night = |r: &Value| {
        let mut all = steps(r).into_iter();
        all.any(|s| s["name"] == "night" && s["status"] == "skipped")
    };
    assert!(seen.iter().any(night), "left out only at the end");
}

/// hgl-ai#3877: the usual length is in the record before the first step, and with the
/// steps where that write was lost.
#[tokio::test(start_paused = true)]
async fn a_record_states_how_long_such_a_build_usually_takes() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    // After 40 and 90 the upper median must be 90, regardless of host load.
    for (id, lost, usual, sample) in [
        (FIRST, false, Value::Null, Some(40)),
        (SECOND, false, json!(40), Some(90)),
        (THIRD, true, json!(90), None),
    ] {
        let mut rows = site.h.doc_watch(&key(id)).await.unwrap();
        // A cold build does the work itself.
        let mut ask = site.ask(id);
        ask["asked"]["request"]["body"]["cold"] = true.into();
        if lost {
            site.submit_and_lose_the_next_write(id, ask).await;
        } else {
            site.worker.submit(site.h.clone(), ask).await.unwrap();
        }
        let mut early = false;
        let last = loop {
            let row = rows.next().await.unwrap().unwrap().value;
            if row["steps"].as_array().unwrap().is_empty() {
                early |= !row["usual_ms"].is_null();
            } else {
                assert_eq!(row["usual_ms"], usual, "{row}");
            }
            if !pending(&row) {
                break row;
            }
        };
        assert_eq!(last["status"], "pass", "{last}");
        assert!(last["reused"].is_null(), "{last}");
        assert!(
            last["wall_ms"].is_u64(),
            "completed build {id} expected numeric wall_ms, got {}",
            last["wall_ms"]
        );
        assert_eq!(early, !usual.is_null() && !lost, "{id}");
        site.worker.drained().await;
        if let Some(ms) = sample {
            let mut row = site.saved(id).await;
            row["wall_ms"] = json!(ms);
            owner::replace(site.h.as_ref(), &key(id), row)
                .await
                .unwrap();
        }
    }
}

/// hgl-ai#3877: what the hub does not take of the steps costs the build nothing.
#[tokio::test(start_paused = true)]
async fn a_build_outlives_a_step_that_its_record_does_not_take() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    site.submit_and_lose_the_next_write(FIRST, site.ask(FIRST))
        .await;
    let row = site.ended(FIRST).await;
    assert_eq!(row["status"], "pass", "{row}");
    site.worker.drained().await;
}

/// hgl-ai#3025
#[tokio::test(start_paused = true)]
async fn a_build_outlives_the_progress_that_the_hub_does_not_take() {
    let progress = "evt.builder.progress";
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    site.memory.cut(progress, 0);
    site.submit(FIRST).await;
    let row = site.ended(FIRST).await;
    assert_eq!(row["status"], "pass", "{row}");
    site.worker.drained().await;
    let events: Vec<_> = site
        .memory
        .stored()
        .into_iter()
        .filter(|m| m.subject == progress)
        .map(|m| m.decode().unwrap())
        .filter(|m| m.body["fields"][0]["value"] == m.body["fields"][0]["total"])
        .collect();
    let steps = row["steps"].as_array().unwrap().len();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].body["fields"][0],
        json!({"name":"steps","value":steps,"total":steps})
    );
}

async fn save_result_with_final_progress(site: &Site) -> Value {
    let mut row = record(FIRST, "pass");
    row["notify"] = "seat-a".into();
    row["purpose"] = "iterate".into();
    row["final_progress"] = json!({
        "work":{"kind":"build","id":FIRST},
        "platform":"linux-x86_64",
        "fields":[{"name":"steps","value":1,"total":1}]
    });
    site.h.doc_create(&key(FIRST), row.clone()).await.unwrap();
    row
}

#[tokio::test(start_paused = true)]
async fn stalled_final_progress_leaves_the_result_and_note_deliverable() {
    let site = Site::new("").await;
    let row = save_result_with_final_progress(&site).await;
    let held = site.memory.gate("publish:evt.builder.progress");
    publish(site.h.as_ref(), &row, &site.worker.lane)
        .now_or_never()
        .expect("result delivery waited for progress")
        .unwrap();
    assert!(held.reached().now_or_never().is_some());
    let ended = site.saved(FIRST).await;
    assert_eq!(ended["published"], true);
    assert_eq!(ended["final_progress"], row["final_progress"]);
    let stored = site.memory.stored();
    let subjects: Vec<_> = stored.iter().map(|m| m.subject.as_str()).collect();
    assert_eq!(subjects, [BUILT, "note.seat-a"]);

    held.open();
    site.worker
        .retry_published_progress(site.h.as_ref(), &mut String::new())
        .await
        .unwrap();
    let events = site.memory.stored();
    assert_eq!(events.len(), 3);
    let progress = events[2].decode().unwrap();
    assert_eq!(progress.env.id, format!("progress-final-{FIRST}"));
    assert_eq!(progress.body, row["final_progress"]);
    assert!(site.saved(FIRST).await.get("final_progress").is_none());
}

#[tokio::test(start_paused = true)]
async fn a_progress_rejection_leaves_the_result_and_note_deliverable() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let h = Faulty::picked(&site.h, |call, name, _| {
        if call == "publish" && name == "evt.builder.progress" {
            Fault::Invalid
        } else {
            Fault::No
        }
    });
    let row = save_result_with_final_progress(&site).await;
    site.worker.reconcile_runs(h).await.unwrap();

    let ended = site.saved(FIRST).await;
    assert_eq!(ended["status"], "pass");
    assert_eq!(ended["published"], true);
    assert!(ended["final_progress"].is_object());
    let stored = site.memory.stored();
    let subjects: Vec<_> = stored.iter().map(|m| m.subject.as_str()).collect();
    assert!(subjects.contains(&BUILT));
    assert!(subjects.contains(&"note.seat-a"));
    assert!(!subjects.contains(&"evt.builder.progress"));

    // Startup can reconcile the published row even if clearing its marker would fail.
    let marker = key(FIRST);
    let fail_clear = Faulty::picked(&site.h, move |call, name, value| {
        if call == "put" && name == marker && value.get("final_progress").is_none() {
            Fault::Away
        } else {
            Fault::No
        }
    });
    site.worker
        .reconcile_runs(fail_clear.clone())
        .await
        .unwrap();
    let mut after = String::new();
    site.worker
        .retry_published_progress(fail_clear.as_ref(), &mut after)
        .await
        .unwrap();
    assert!(site.saved(FIRST).await.get("final_progress").is_some());
    for _ in 0..2 {
        site.worker
            .retry_published_progress(site.h.as_ref(), &mut after)
            .await
            .unwrap();
    }
    let events: Vec<_> = site
        .memory
        .stored()
        .into_iter()
        .map(|m| m.decode().unwrap())
        .filter(|m| m.env.id == format!("progress-final-{FIRST}"))
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].body, row["final_progress"]);
    assert!(site.saved(FIRST).await.get("final_progress").is_none());
}

#[tokio::test(start_paused = true)]
async fn final_progress_retry_batches_advance_past_rejected_snapshots() {
    let site = Site::new("").await;
    for n in 0..9 {
        let id = format!("20261218-163500-{n:06x}");
        let mut row = record(&id, "pass");
        row["published"] = true.into();
        row["final_progress"] = json!({
            "work":{"kind":"build","id":id},"platform":"linux-x86_64",
            "fields":[{"name":"steps","value":1,"total":1}]
        });
        site.h.doc_create(&key(&id), row).await.unwrap();
    }
    let h = Faulty::at(
        &site.h,
        "publish",
        "evt.builder.progress",
        Fault::Invalid,
        8,
    );
    let mut after = String::new();
    site.worker
        .retry_published_progress(h.as_ref(), &mut after)
        .await
        .unwrap();
    assert_eq!(after, key("20261218-163500-000007"));
    assert!(site.memory.stored().is_empty());
    site.worker
        .retry_published_progress(h.as_ref(), &mut after)
        .await
        .unwrap();
    let events = site.memory.stored();
    assert_eq!(events.len(), 8);
    assert_eq!(
        events[0].decode().unwrap().body["work"]["id"],
        "20261218-163500-000008"
    );
}

/// hgl-ai#4518: the hub is away for the last progress of a pass and for the reads after it.
#[tokio::test(start_paused = true)]
async fn a_pass_outlives_a_hub_that_is_away_as_it_ends() {
    let mut site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let missed = Arc::new(Mutex::new(0));
    let (name, reads, count) = (key(FIRST), Mutex::new(0), missed.clone());
    let away = Faulty::picked(&site.h, move |call, doc, value| {
        let mut reads = reads.lock().unwrap();
        let packed = value["steps"].as_array().is_some_and(|steps| {
            let mut steps = steps.iter();
            steps.any(|s| s["name"] == "pack" && s["status"] != "running")
        });
        if doc == name && call == "put" && value["status"] == "running" && packed {
            *reads = 3;
            return Fault::Away;
        }
        if doc == name && call == "get" && *reads > 0 {
            *reads -= 1;
            *count.lock().unwrap() += 1;
            return Fault::Away;
        }
        Fault::No
    });
    let ask = site.ask(FIRST);
    site.worker.submit(away, ask).await.unwrap();
    let row = site.ended_after_tries(FIRST).await;
    assert_eq!(row["status"], "pass", "{row}");
    assert!(*missed.lock().unwrap() >= 3);
    site.worker.drained().await;
    // The final count is told once, after ownership is confirmed again.
    let told = site
        .memory
        .stored()
        .into_iter()
        .map(|m| m.decode().unwrap());
    let steps = told
        .filter(|m| m.env.kind == "evt.builder.progress")
        .map(|m| m.body["fields"][0].clone());
    assert_eq!(
        steps
            .filter(|steps| steps["value"] == steps["total"])
            .count(),
        1
    );
}

/// hgl-ai#6162: main has moved on since the former builder of the build chose it. And the
/// build was here before, so its files are in the way.
#[tokio::test(start_paused = true)]
async fn a_build_that_moved_uses_what_its_former_attempt_had_chosen() {
    for recipe in [None, Some(1)] {
        let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
        let main = "9".repeat(40);
        let mut row = site.ask(FIRST);
        row["moved"] = json!([{"from":"host-a","at":"20261218T170000Z"},
            {"from":"host-b","at":"20261218T180000Z"}]);
        row["resolved"] = json!({"main":main,"recipe_rev":recipe});
        let logs = site.root.path().join("task/logs").join(FIRST);
        let stale = logs.join("artifacts/lint@first/report");
        fs::create_dir_all(stale.parent().unwrap()).unwrap();
        fs::write(&stale, "old").unwrap();
        site.worker.submit(site.h.clone(), row).await.unwrap();
        let row = site.ended(FIRST).await;
        site.worker.drained().await;
        if recipe.is_some() {
            assert_eq!(row["status"], "not-run", "{row}");
            let why = row["reason"].as_str().unwrap();
            assert!(why.starts_with("the recipe is not the one"), "{why}");
            continue;
        }
        assert_eq!(row["status"], "pass", "{row}");
        assert_eq!(row["checked_base"], main);
        assert!(logs.is_dir() && !stale.exists());
    }
}

#[tokio::test(start_paused = true)]
async fn an_end_still_stops_a_step_that_runs() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let (up, _go) = site.hold_step();
    site.submit(FIRST).await;
    let started = |m: &MemoryHub| {
        m.stored().iter().any(|s| {
            s.subject == "evt.builder.progress"
                && s.decode().unwrap().body["fields"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f["name"] == "step" && f["value"] == "lint")
        })
    };
    tokio::select! {
        (_, signal) = async { tokio::join!(site.memory.until(started), up) } => signal.unwrap(),
        row = site.ended(FIRST) => panic!("ended before step start and progress: {row}"),
    }
    let row = site
        .worker
        .end(site.h.as_ref(), FIRST, None)
        .await
        .unwrap()
        .value;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["not_run_cause"], "ended", "{row}");
    site.worker.drained().await;
    assert_eq!(site.script.tree.lock().unwrap().events[0], "exited");
}

/// hgl-ai#4310: an adoption starts the build once `end` has found no job of it.
#[tokio::test(start_paused = true)]
async fn an_end_frees_the_checkout_only_after_the_step_of_a_job_that_has_just_started() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let (started, _go) = site.hold_step();
    let name = key(FIRST);
    site.h.doc_create(&name, site.ask(FIRST)).await.unwrap();

    let read = site.memory.gate(&format!("get:{name}"));
    let end = site.worker.stop(site.h.as_ref(), FIRST);
    let adopt = async {
        read.reached().await;
        site.worker.adopt(&site.h).await.unwrap();
        tokio::select! {
            up = started => up.unwrap(),
            row = site.ended(FIRST) => panic!("ended before the step started: {row}"),
        }
        assert_eq!(site.saved(FIRST).await["taking_tree"], true);
        site.list_build();
        read.open();
    };
    let (ended, ()) = tokio::join!(end, adopt);
    // A step that `end` has left would never end.
    for left in site.worker.active.lock().unwrap().values() {
        left.cancel();
    }
    site.worker.drained().await;
    let ended = ended.unwrap().0.value;
    assert_eq!(ended["not_run_cause"], "ended", "{ended}");
    let events = site.script.tree.lock().unwrap().events.clone();
    assert_eq!(events[0], "exited");
    assert!(events[1..].iter().any(|v| v["key"] == PLACE), "{events:?}");
    assert!(site.saved(FIRST).await["taking_tree"].is_null());
}

/// #5993. The blocking call outlives its waiter. Its checkout cannot be given back
/// until the writer has returned, even on an explicit sweep.
#[tokio::test(start_paused = true)]
async fn overall_limit_ends_prepare_and_pack_even_with_live_host_beats() {
    use hgl_ai_kit::Clock as _;
    for (phase, step) in [
        ("prepare: checkout", "lint"),
        ("pack", "lint"),
        ("pack", "pack"),
        ("cleanup", "lint"),
    ] {
        let site = Site::new(&format!("[[step]]\nname='{step}'\nrun='true'\n")).await;
        let (entered, up) = oneshot::channel();
        let (go, resume) = mpsc::channel::<()>();
        let wait = match phase {
            "prepare: checkout" => &site.script.make,
            "pack" => &site.script.pack,
            _ => &site.script.free,
        };
        *wait.lock().unwrap() = Some(Box::new(move || {
            let _ = entered.send(crate::exec::build_stop());
            let _ = resume.recv();
        }));
        site.list_build();
        site.submit(FIRST).await;
        let signals = tokio::select! {
            started = up => started.unwrap(),
            row = site.ended(FIRST) => panic!("ended before {phase}: {row}"),
        };
        assert!(!signals.stop.is_cancelled());
        site.clock.advance(chrono::Duration::minutes(4));
        alive::beat(
            site.h.as_ref(),
            "host-a",
            1,
            std::time::Duration::from_secs(120),
            true,
        )
        .await
        .unwrap();
        let mut running = site.saved(FIRST).await;
        assert_eq!(running["phase"], phase, "{running}");
        crate::render::progress_age(&mut running, site.clock.now());
        assert!(crate::render::status(&running).contains("no progress for 4 min"));
        // A live reduction counts from admission, even for an already running build.
        site.worker.lane.cfg.waits.set(crate::waits::Waits {
            build_limit: std::time::Duration::from_secs(240),
            ..Default::default()
        });
        let row = site.ended(FIRST).await;
        assert_eq!(row["status"], "not-run", "{row}");
        assert!(row["not_run_cause"].is_null(), "{row}");
        assert!(
            row["reason"]
                .as_str()
                .unwrap()
                .contains(&format!("240s during {phase}")),
            "{row}"
        );
        assert!(
            row["steps"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["status"] != "running")
        );
        site.worker.drained().await;
        assert_eq!(site.worker.slots.available_permits(), 1);
        assert!(
            !site
                .worker
                .free_owned(site.h.as_ref(), FIRST)
                .await
                .unwrap()
        );
        assert!(site.script.tree.lock().unwrap().events.is_empty());
        assert_eq!(site.saved(FIRST).await["taking_tree"], true);
        assert!(signals.stop.is_cancelled());
        assert!(!signals.kill.is_cancelled());
        site.clock.advance(chrono::Duration::seconds(25));
        cancelled(&signals.kill).await;
        drop(go);
        site.script.freed.notified().await;
        let changes = site.h.doc_watch(&key(FIRST)).await.unwrap();
        let mut free = changes
            .filter(|row| std::future::ready(row.as_ref().unwrap().value["taking_tree"].is_null()));
        let freed = free.next().await.unwrap().unwrap().value;
        assert_eq!(freed["status"], "not-run");
        // The same record after a restart gives no second result.
        site.worker.reconcile_runs(site.h.clone()).await.unwrap();
        let events = site.memory.stored();
        assert_eq!(
            events
                .iter()
                .filter(|s| s.subject == "evt.builder.not_run")
                .count(),
            1
        );
        assert!(!events.iter().any(|s| s.subject == BUILT));
    }
}

#[tokio::test(start_paused = true)]
async fn cleanup_retries_a_busy_generation_without_touching_current_jobs() {
    use crate::exec::{Executor, local::Local};
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let mut lane = Lane::new(site.worker.lane.cfg.clone()).await.unwrap();
    let root = &lane.cfg.root;
    let open = || {
        Local::new(root.clone(), Default::default(), Default::default())
            .toolchain_host(root.join("no-tools").into_os_string(), None)
            .recorded_with(crate::cap::Method::Rlimit)
            .unwrap()
    };
    let outgoing = open();
    let old = root.join("fetch.1/archive");
    fs::create_dir_all(&old).unwrap();
    let successor = open();
    successor.take_over(&Default::default()).unwrap();
    let current = successor.jobs_dir().join(FIRST);
    fs::create_dir_all(&current).unwrap();
    lane.exec = Arc::new(successor);
    let next = Worker::new(lane);
    next.free_kept(site.h.as_ref(), None).await;
    assert!(old.exists());
    drop(outgoing);
    next.free_kept(site.h.as_ref(), None).await;
    assert!(!old.exists());
    assert!(current.exists());
}

async fn successor_with_record(site: &Site, what: &str, writable: String) -> (Worker, String) {
    use crate::exec::{
        local::Local,
        record::{Container, Record, Records},
    };
    let root = site.worker.lane.cfg.root.clone();
    let nonce = crate::exec::launch::new_nonce().unwrap();
    let records = Records::new(root.join("records"));
    drop(
        records
            .create(Record {
                nonce: nonce.clone(),
                what: what.into(),
                owner: 1,
                container: Container::Session {
                    sid: Some(u32::MAX),
                    leader: Some(1),
                },
                roots: vec![writable],
                boot: crate::procs::boot_id(),
                slice: None,
            })
            .unwrap(),
    );
    let mut lane = Lane::new(site.worker.lane.cfg.clone()).await.unwrap();
    lane.exec = Arc::new(
        Local::new(root, Default::default(), Default::default())
            .recorded_with(crate::cap::Method::Rlimit)
            .unwrap(),
    );
    let next = Worker::new(lane);
    next.lane.exec.unit_launcher().unwrap().take_over().unwrap();
    (next, nonce)
}

#[tokio::test(start_paused = true)]
async fn a_successor_cannot_free_a_tree_with_an_unproven_local_writer() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    site.list_build();
    let mut row = site.ask(FIRST);
    row["status"] = "running".into();
    row["taking_tree"] = true.into();
    site.h.doc_create(&key(FIRST), row).await.unwrap();
    let (next, nonce) = successor_with_record(&site, "tree", "/".into()).await;
    next.reconcile_runs(site.h.clone()).await.unwrap();
    let row = site.saved(FIRST).await;
    assert_eq!(row["status"], "not-run");
    assert_eq!(row["taking_tree"], true);
    assert!(site.script.tree.lock().unwrap().events.is_empty());
    next.lane.exec.set_aside(&nonce).unwrap();
    next.free_kept(site.h.as_ref(), None).await;
    assert!(site.saved(FIRST).await["taking_tree"].is_null());
    assert_eq!(site.script.tree.lock().unwrap().events.len(), 1);
}

/// hgl-ai#8919: a kept record of another repository does not block a gate build, before or
/// after an exchange of the builder, and settles itself once its roots are gone.
#[tokio::test(start_paused = true)]
async fn a_record_of_another_repository_does_not_stop_a_gate_before_or_after_an_exchange() {
    use crate::exec::{
        local::Local,
        record::{Container, Record, Records},
    };
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let work = tempfile::tempdir().unwrap();
    let other_root = work
        .path()
        .join(".tasks/hgl-compiler-5252/hgl-compiler-5252/build");
    fs::create_dir_all(&other_root).unwrap();
    let gate_task_dir = work.path().join(".tasks/hgl-ai-12/hgl-ai-12");
    fs::create_dir_all(&gate_task_dir).unwrap();
    site.script.tree.lock().unwrap().list = Some(json!([
        {
            "host": "host-a",
            "key": "host-a=hgl-ai=12",
            "path": gate_task_dir.display().to_string(),
            "kind": "task",
            "user": null
        }
    ]));
    let root = site.worker.lane.cfg.root.clone();
    let nonce = crate::exec::launch::new_nonce().unwrap();
    let records = Records::new(root.join("records"));
    drop(
        records
            .create(Record {
                nonce: nonce.clone(),
                what: "step".into(),
                owner: 1,
                container: Container::Session {
                    sid: Some(std::process::id()),
                    leader: Some(1),
                },
                roots: vec![other_root.display().to_string()],
                boot: crate::procs::boot_id(),
                slice: None,
            })
            .unwrap(),
    );
    let make_lane = |cfg: crate::lane::Settings| async move {
        let mut lane = Lane::new(cfg.clone()).await.unwrap();
        lane.exec = Arc::new(
            Local::new(cfg.root, Default::default(), Default::default())
                .on_host(&cfg.host)
                .recorded_with(crate::cap::Method::Rlimit)
                .unwrap(),
        );
        lane.exec.unit_launcher().unwrap().take_over().unwrap();
        lane
    };

    // Before exchange: the record of hgl-compiler#5252 stays kept, does not poison the
    // host, still refuses hgl-compiler#5252, and allows a new hgl-ai#12=gate checkout.
    let first = make_lane(site.worker.lane.cfg.clone()).await;
    assert!(first.exec.unsettled());
    first.look_new();
    assert!(!first.refuses());
    assert!(first.before_change("host-a=hgl-ai=12=gate", None).unwrap());
    assert!(first.before_change("host-a=hgl-ai=99", None).unwrap());
    let own_err = first
        .before_change("host-a=hgl-compiler=5252", None)
        .unwrap_err()
        .to_string();
    assert!(own_err.contains(&nonce), "{own_err}");

    // Exchange the builder while the record still exists: the successor keeps the same
    // behavior and allows the hgl-ai gate checkout.
    drop(first);
    let exchanged = make_lane(site.worker.lane.cfg.clone()).await;
    assert!(exchanged.exec.unsettled());
    exchanged.look_new();
    assert!(!exchanged.refuses());
    assert!(
        exchanged
            .before_change("host-a=hgl-ai=12=gate", None)
            .unwrap()
    );
    assert!(
        exchanged
            .before_change("host-a=hgl-compiler=5252", None)
            .is_err()
    );
    // Releasing without a workspace or gate dir still scopes the None fallback by key.
    assert_eq!(
        exchanged
            .release("host-a=hgl-ai=12=gate", "build-gate")
            .unwrap(),
        Outcome::Freed
    );
    assert_eq!(
        exchanged
            .release("host-a=hgl-compiler=5252", "build-other")
            .unwrap(),
        Outcome::Kept
    );

    // Once its roots are all gone, an exchange settles the record itself.
    fs::remove_dir_all(&other_root).unwrap();
    drop(exchanged);
    let after = make_lane(site.worker.lane.cfg.clone()).await;
    assert!(!after.exec.unsettled());
    assert!(!root.join(format!("records/{nonce}.json")).exists());
}

/// hgl-ai#8919: when one kept record refuses a second build, the builder alerts once as a
/// host health warning naming the record and the settle command, and clears on settle.
#[tokio::test(start_paused = true)]
async fn a_kept_record_alerts_once_on_a_second_refused_build_and_clears_on_settle() {
    use hgl_ai_kit::{Check, Ctx, Level, Unit as _};
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let (worker, nonce) = successor_with_record(&site, "tree", "/".into()).await;
    let builder = Builder::new(Contracts::built().unwrap(), worker.clone());
    let ctx = Ctx {
        hub: site.h.clone(),
        unit: "builder".into(),
    };
    let kept_check = |checks: &[Check]| checks.iter().find(|c| c.name == "kept records").cloned();

    let reason = worker
        .lane
        .exec
        .settle(Some("/"))
        .unwrap_err()
        .into_reason();
    let full_reason = format!("the checkout is not free: {reason}");
    let err = anyhow::anyhow!(full_reason.clone());

    // First build refused: no host alert yet.
    let mut first = site.ask(FIRST);
    first["status"] = "running".into();
    site.h.doc_create(&key(FIRST), first).await.unwrap();
    worker
        .recover(site.h.as_ref(), FIRST, Some(&err))
        .await
        .unwrap();
    assert!(kept_check(&builder.checks(&ctx).await).is_none());
    // Same build retried does not count as a second build.
    assert!(worker.note_record_refusal(FIRST, &full_reason).is_none());
    assert!(kept_check(&builder.checks(&ctx).await).is_none());

    // A cancelled build finishing through recover does not count toward the host alert.
    let cancelled = "20260409-120004-ca0001";
    let mut cancelled_doc = site.ask(cancelled);
    cancelled_doc["status"] = "running".into();
    cancelled_doc["purpose"] = "gate".into();
    cancelled_doc["asked"]["request"]["env"]["sender"] = "lander".into();
    site.h
        .doc_create(&key(cancelled), cancelled_doc)
        .await
        .unwrap();
    site.memory
        .connect("lander")
        .doc_create(
            &format!("doc.lander.cancel.{cancelled}"),
            json!({"id": cancelled, "reason": format!("ended: replaced by {}", "a".repeat(40))}),
        )
        .await
        .unwrap();
    worker
        .recover(site.h.as_ref(), cancelled, Some(&err))
        .await
        .unwrap();
    assert!(kept_check(&builder.checks(&ctx).await).is_none());

    // Second distinct build refused by the same record: alert once with full untruncated
    // record path and settle command even when the stored build reason was truncated.
    let mut second = site.ask(SECOND);
    second["status"] = "running".into();
    site.h.doc_create(&key(SECOND), second).await.unwrap();
    worker
        .recover(site.h.as_ref(), SECOND, Some(&err))
        .await
        .unwrap();
    let expected_path = site
        .worker
        .lane
        .cfg
        .root
        .join(format!("records/{nonce}.json"))
        .display()
        .to_string();
    let check = kept_check(&builder.checks(&ctx).await).expect("host alert after 2nd refusal");
    assert_eq!(check.level, Level::Warn);
    assert!(check.detail.contains("host-a"), "{}", check.detail);
    assert!(check.detail.contains(&nonce), "{}", check.detail);
    assert!(
        check.detail.contains(&expected_path) && !check.detail.contains('…'),
        "expected full record path {expected_path}, got: {}",
        check.detail
    );
    let fix = check.fix.expect("settle command");
    assert!(
        fix.contains(&format!("hgl-ai build override settle {nonce}")) && !fix.contains('…'),
        "{fix}"
    );

    // Third distinct build does not emit a second alert; health warning reflects 3 builds.
    assert!(worker.note_record_refusal(THIRD, &full_reason).is_none());
    let check = kept_check(&builder.checks(&ctx).await).unwrap();
    assert!(check.detail.contains("3 builds"), "{}", check.detail);

    // Settling the record clears the host alert.
    worker.lane.exec.set_aside(&nonce).unwrap();
    assert!(kept_check(&builder.checks(&ctx).await).is_none());
}

#[tokio::test(start_paused = true)]
async fn a_successor_sees_a_parked_filesystem_writer_after_the_worker_is_gone() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let mut r = site.ask(FIRST);
    r["status"] = "running".into();
    r["taking_tree"] = true.into();
    site.h.doc_create(&key(FIRST), r.clone()).await.unwrap();
    let old = site.worker;
    assert!(old.live.take(FIRST).unwrap());
    let slots = old.slots.clone();
    let cfg = old.lane.cfg.clone();
    let (entered, started) = oneshot::channel();
    let (go, wait) = mpsc::channel::<()>();
    let active = deadline::Active(&old, FIRST);
    tokio::select! {
        result = old.blocking(old.writing(&r).unwrap(), move || {
            let _ = entered.send(());
            let _ = wait.recv();
        }) => panic!("writer returned early: {result:?}"),
        result = started => result.unwrap(),
    }
    drop(active);
    drop(old);
    let next = Worker::new(Lane::new(cfg).await.unwrap());
    let _beside = next.look_beside(site.h.as_ref()).await.unwrap();
    next.reconcile_runs(site.h.clone()).await.unwrap();
    assert!(next.held_beside(FIRST));
    assert_eq!(
        get(site.h.as_ref(), FIRST).await.unwrap().value["status"],
        "running"
    );
    assert_eq!(next.slots.available_permits(), 0);
    drop(go);
    slots.writer_done(FIRST).await;
}

/// `work` of the build FIRST calls `hook` beside its supervisor, and the hook hangs. The end
/// of the build reaches it, and it counts as the build's writer until it has returned.
async fn stops_as_a_writer<T>(
    site: &Site,
    hook: &Mutex<Option<Box<dyn FnOnce() + Send>>>,
    work: impl Future<Output = T>,
) {
    let (entered, started) = oneshot::channel();
    let (go, wait) = mpsc::channel::<()>();
    let supervisor = std::thread::current().id();
    *hook.lock().unwrap() = Some(Box::new(move || {
        assert_ne!(supervisor, std::thread::current().id());
        let _ = entered.send(crate::exec::build_stop());
        let _ = wait.recv();
    }));
    let stop = crate::exec::BuildStop::default();
    let signals = tokio::select! {
        _ = crate::exec::BUILD_STOP.scope(stop.clone(), work) => panic!("returned early"),
        signals = started => signals.unwrap(),
    };
    stop.stop.cancel();
    stop.kill.cancel();
    assert!(signals.stop.is_cancelled() && signals.kill.is_cancelled());
    let slots = &site.worker.slots;
    assert!(slots.releasing(FIRST).await.is_none());
    drop(go);
    slots.writer_done(FIRST).await;
}

#[tokio::test(start_paused = true)]
async fn release_git_runs_as_a_writer_after_the_hub_reads() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let mut input = site.ask(FIRST);
    let worker = &site.worker;
    let job = worker
        .lane
        .prepare(&input, &[], &Default::default())
        .unwrap();
    input["unit"] = "release".into();
    let (cancel, told) = (Cancel::default(), tokio::sync::mpsc::unbounded_channel().0);
    let resolve = worker.prepare_packages(site.h.as_ref(), &input, job, &cancel, &told);
    stops_as_a_writer(&site, &site.script.release, resolve).await;
}

#[tokio::test(start_paused = true)]
async fn a_stalled_recovery_is_stopped_and_keeps_its_writer_until_it_returns() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    site.list_build();
    let (entered, started) = oneshot::channel();
    let (go, wait) = mpsc::channel::<()>();
    *site.script.free.lock().unwrap() = Some(Box::new(move || {
        let _ = entered.send(crate::exec::build_stop());
        let _ = wait.recv();
    }));
    let worker = &site.worker;
    let mut release = Box::pin(worker.free_owned(site.h.as_ref(), FIRST));
    let signals = tokio::select! {
        result = &mut release => panic!("release returned early: {result:?}"),
        signals = started => signals.unwrap(),
    };
    site.clock.advance(chrono::Duration::minutes(15));
    assert!(release.await.unwrap_err().to_string().contains("900s"));
    assert!(signals.stop.is_cancelled());
    let next_start = crate::live::Live::new(&worker.lane.cfg.root);
    assert!(!next_start.take(FIRST).unwrap());
    site.clock.advance(chrono::Duration::seconds(25));
    cancelled(&signals.kill).await;
    let mut next = Box::pin(worker.free_owned(site.h.as_ref(), FIRST));
    assert!(next.as_mut().now_or_never().is_none());
    drop(go);
    assert!(next.await.unwrap());
    assert!(next_start.take(FIRST).unwrap());
}

#[tokio::test(start_paused = true)]
async fn shutdown_stops_a_sweep_before_its_deadline() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let (entered, started) = oneshot::channel();
    let sweep = site.worker.cleanup_attempt(site.h.as_ref(), async {
        let _ = entered.send(crate::exec::build_stop());
        std::future::pending::<Result<()>>().await
    });
    let signals = tokio::select! {
        result = sweep => panic!("sweep ended early: {result:?}"),
        signals = started => signals.unwrap(),
    };
    assert!(signals.kill.is_cancelled());
    assert!(signals.stop.is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn a_stalled_spawn_cannot_hold_up_the_expiry_result() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let make = site.hold_make().await;
    let cancel = site.worker.active.lock().unwrap()[FIRST].clone();
    let (entered, started) = oneshot::channel();
    let (go, wait) = mpsc::channel::<()>();
    let (called, stopped) = tokio::sync::mpsc::unbounded_channel();
    let launch = tokio::task::spawn_blocking(move || {
        cancel
            .launch(|| {
                let _ = entered.send(());
                let _ = wait.recv();
                anyhow::Ok(((), move || {
                    let _ = called.send(());
                }))
            })
            .unwrap()
            .unwrap()
    });
    started.await.unwrap();
    site.clock.advance(chrono::Duration::minutes(15));
    let row = site.ended(FIRST).await;
    assert_eq!(row["status"], "not-run");
    assert!(row["reason"].as_str().unwrap().contains("overall limit"));
    drop(go);
    let _hook = launch.await.unwrap();
    let mut stopped = stopped;
    stopped.recv().await.unwrap();
    drop(make);
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn an_expired_writer_delays_root_replacement_without_using_a_slot() {
    let places = queue::Places::new(1);
    let slot = places.acquire().await.unwrap();
    let writing = places.writer(FIRST, Some(None)).unwrap();
    let paused = places.pause();
    drop(slot);
    assert_eq!(places.available_permits(), 1);
    let mut idle = Box::pin(paused.idle());
    assert!(idle.as_mut().now_or_never().is_none());
    drop(writing);
    idle.await;
    let mut release = Box::pin(places.releasing(SECOND));
    assert!(release.as_mut().now_or_never().is_none());
    drop(paused);
    assert!(release.await.is_some());
}

/// Expiry gives the slot back before publication. The next user of this
/// checkout must wait through both publication and the actual tree release.
#[tokio::test(start_paused = true)]
async fn expiry_keeps_a_queued_build_out_until_cleanup_returns() {
    wait_for_checkout(false).await;
}

#[tokio::test(start_paused = true)]
async fn expiry_keeps_a_queued_build_out_before_kept_registration() {
    wait_for_checkout(true).await;
}

async fn wait_for_checkout(before_registration: bool) {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    site.list_build();
    let make = site.hold_make().await;
    site.h
        .doc_create(&key(SECOND), site.ask(SECOND))
        .await
        .unwrap();
    let mut d = get(site.h.as_ref(), SECOND).await.unwrap();
    let cancel = Cancel::default();
    let mut next = Box::pin(site.worker.claim(site.h.as_ref(), &mut d, &cancel));
    assert!(next.as_mut().now_or_never().is_none());
    let publish = site.memory.gate(&format!("put:{}", key(FIRST)));
    let (started, freeing) = oneshot::channel();
    let (finish, release) = mpsc::channel::<()>();
    *site.script.free.lock().unwrap() = Some(Box::new(move || {
        let _ = started.send(());
        let _ = release.recv();
    }));
    site.clock.advance(chrono::Duration::minutes(15));
    publish.reached().await;
    drop(make);
    site.worker.slots.writer_done(FIRST).await;
    assert_eq!(site.worker.slots.available_permits(), 1);
    if before_registration {
        assert!(
            next.as_mut().now_or_never().is_none(),
            "claimed before registration"
        );
    }
    publish.open();
    freeing.await.unwrap();
    assert!(
        next.as_mut().now_or_never().is_none(),
        "claimed during cleanup"
    );
    assert_eq!(site.saved(SECOND).await["status"], "queued");
    drop(finish);
    let _claimed = next.await.unwrap().unwrap();
    assert_eq!(site.saved(SECOND).await["status"], "running");
    site.worker.drained().await;
}

/// #5993. The writer of an expired build may never end. Its checkout stays reserved, but a
/// queued build of the change does not hold the landing line behind it for good.
#[tokio::test(start_paused = true)]
async fn a_checkout_that_is_never_freed_ends_the_builds_that_wait_for_it() {
    const FOURTH: &str = "20261218-163500-4c2a22";
    let mut site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    site.list_build();
    let make = site.hold_make().await;
    site.submit(SECOND).await;
    site.worker.slots.asked().await;
    // The wait behind a build that still runs does not count.
    site.clock.advance(chrono::Duration::minutes(15));
    assert_eq!(site.ended(FIRST).await["status"], "not-run");
    let limit = std::time::Duration::from_secs(20 * 60);
    site.worker.lane.cfg.waits.set(crate::waits::Waits {
        build_limit: limit,
        ..Default::default()
    });
    let whole = chrono::Duration::from_std(limit).unwrap();
    while site.armed.recv().await.unwrap() != whole {}
    assert_eq!(site.saved(SECOND).await["status"], "queued");

    site.clock.advance(whole);
    let row = site.ended(SECOND).await;
    assert_eq!(row["status"], "not-run", "{row}");
    // The coordinator asks again for a host fault, not for a build that was ended.
    assert!(row["not_run_cause"].is_null(), "{row}");
    let reason = row["reason"].as_str().unwrap();
    assert!(reason.contains(FIRST) && reason.contains("1200s"), "{row}");
    // Another try does not wait as long again.
    site.submit(THIRD).await;
    assert_eq!(site.ended(THIRD).await["status"], "not-run");
    site.worker.drained().await;
    assert!(site.worker.kept.has(FIRST));
    assert!(site.script.tree.lock().unwrap().events.is_empty());
    let told = |id: &str| {
        let stored = site.memory.stored();
        let of = |s: &&hgl_ai_kit::hub::memory::Stored| {
            s.subject == "evt.builder.not_run" && s.decode().unwrap().body["id"] == id
        };
        stored.iter().filter(of).count()
    };
    assert_eq!([told(FIRST), told(SECOND), told(THIRD)], [1, 1, 1]);

    drop(make);
    let rows = site.h.doc_watch(&key(FIRST)).await.unwrap();
    let mut free =
        rows.filter(|row| std::future::ready(row.as_ref().unwrap().value["taking_tree"].is_null()));
    free.next().await.unwrap().unwrap();
    site.submit(FOURTH).await;
    assert_eq!(site.ended(FOURTH).await["status"], "pass");
    site.worker.drained().await;
}

/// FIRST has expired, and its writer keeps the checkout until the sender is dropped.
async fn expired(site: &Site) -> mpsc::Sender<()> {
    site.list_build();
    let make = site.hold_make().await;
    site.clock.advance(chrono::Duration::minutes(15));
    assert_eq!(site.ended(FIRST).await["status"], "not-run");
    make
}

/// The hub never answers the write that says what the build waits for.
#[tokio::test(start_paused = true)]
async fn a_stuck_queue_report_holds_up_neither_the_deadline_nor_an_end() {
    for end in [false, true] {
        let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
        let make = expired(&site).await;
        let report = site.memory.gate(&format!("put:{}", key(SECOND)));
        site.submit(SECOND).await;
        report.reached().await;
        let row = if end {
            let ended = site.worker.end(site.h.as_ref(), SECOND, None).await;
            ended.unwrap().value
        } else {
            site.clock.advance(chrono::Duration::minutes(15));
            site.ended(SECOND).await
        };
        assert_eq!(row["status"], "not-run", "{row}");
        if end {
            assert_eq!(row["not_run_cause"], "ended", "{row}");
        } else {
            assert!(row["reason"].as_str().unwrap().contains(FIRST), "{row}");
        }
        site.worker.drained().await;
        drop(make);
    }
}

/// The same, but the checkout comes free. The build reads its record again and runs.
#[tokio::test(start_paused = true)]
async fn a_stuck_queue_report_does_not_hold_up_a_free_checkout() {
    let mut site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let make = expired(&site).await;
    let report = site.memory.gate(&format!("put:{}", key(SECOND)));
    site.submit(SECOND).await;
    report.reached().await;
    while site.armed.try_recv().is_ok() {}
    drop(make);
    let retry = crate::waits::Waits::default().owner_retry;
    let retry = chrono::Duration::from_std(retry).unwrap();
    while site.armed.recv().await.unwrap() != retry {}
    site.clock.advance(retry);
    let row = site.ended(SECOND).await;
    assert_eq!(row["status"], "pass", "{row}");
    site.worker.drained().await;
}

/// The waiter sees the free slot first. Then the holder is kept, and the hub does not take
/// its event, so its job does not end.
#[tokio::test(start_paused = true)]
async fn a_waiter_learns_of_a_kept_checkout_before_its_build_is_published() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    site.list_build();
    let make = site.hold_make().await;
    site.submit(SECOND).await;
    site.worker.slots.asked().await;
    let save = site.memory.gate(&format!("put:{}", key(FIRST)));
    let publish = site.memory.gate("publish:evt.builder.not_run");
    site.clock.advance(chrono::Duration::minutes(15));
    save.reached().await;
    assert_eq!(site.worker.slots.available_permits(), 1);
    // Let the waiter look at the line without the slot.
    tokio::task::yield_now().await;
    save.open();
    publish.reached().await;
    assert!(site.worker.kept.has(FIRST));
    assert!(site.worker.active.lock().unwrap().contains_key(FIRST));
    site.clock.advance(chrono::Duration::minutes(15));
    let row = site.ended(SECOND).await;
    assert_eq!(row["status"], "not-run", "{row}");
    assert!(row["reason"].as_str().unwrap().contains(FIRST), "{row}");
    publish.open();
    site.worker.drained().await;
    drop(make);
}

/// A former process has stated the end of its build, before this start or after it, and
/// still holds it for a writer. Or it lets the build go, with or without a stated end, and
/// this builder cannot read the record. The deadline counts, but nothing is freed.
#[tokio::test(start_paused = true)]
async fn a_checkout_that_a_former_process_never_frees_ends_the_builds_that_wait_for_it() {
    use hgl_ai_kit::Clock as _;
    for (before, after, lets_go) in [
        (true, false, false),
        (false, true, false),
        (true, false, true),
        (false, false, true),
    ] {
        let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
        site.list_build();
        let (h, next) = (site.h.as_ref(), &site.worker);
        let former = crate::live::Live::new(&next.lane.cfg.root);
        assert!(former.take(FIRST).unwrap());
        let mut r = site.ask(FIRST);
        r["status"] = "running".into();
        r["taking_tree"] = true.into();
        h.doc_create(&key(FIRST), r).await.unwrap();
        let end = async || {
            let mut d = get(h, FIRST).await.unwrap();
            d.value["status"] = "not-run".into();
            d.value["reason"] = "build limit".into();
            d.value["ended_at"] = utc_stamp(site.clock.now()).into();
            d.value["published"] = true.into();
            h.doc_update(&d.name, d.value, d.revision).await.unwrap();
        };
        if before {
            end().await;
        }
        let beside = next.look_beside(h).await.unwrap();
        next.reconcile_runs(site.h.clone()).await.unwrap();
        let waits = async {
            site.submit(SECOND).await;
            next.slots.asked().await;
            if after {
                // A build that still runs there has a limit of its own.
                site.clock.advance(chrono::Duration::hours(1));
                end().await;
                let mut ended = next.beside.ended();
                ended.wait_for(|e| e.contains_key(FIRST)).await.unwrap();
                assert_eq!(site.saved(SECOND).await["status"], "queued");
            }
            let mut finished = next.finished.subscribe();
            let mut read = None;
            if lets_go {
                let held = site.memory.gate(&format!("get:{}", key(FIRST)));
                former.release(FIRST);
                held.reached().await;
                read = Some(held);
            }
            site.clock.advance(chrono::Duration::minutes(15));
            let row = site.ended(SECOND).await;
            assert_eq!(row["status"], "not-run", "{row}");
            assert!(row["reason"].as_str().unwrap().contains(FIRST), "{row}");
            assert_eq!(next.held_beside(FIRST), !lets_go);
            assert!(!next.kept.has(FIRST));
            assert_eq!(next.slots.available_permits(), 0);
            assert_eq!(site.saved(FIRST).await["taking_tree"], true);
            assert!(site.script.tree.lock().unwrap().events.is_empty());

            // Once that process lets it go, this one frees the checkout.
            match read {
                Some(held) => held.open(),
                None => former.release(FIRST),
            }
            while next.held_beside(FIRST) || next.slots.available_permits() == 0 {
                finished.changed().await.unwrap();
            }
            assert!(site.saved(FIRST).await["taking_tree"].is_null());
            site.submit(THIRD).await;
            assert_eq!(site.ended(THIRD).await["status"], "pass");
        };
        tokio::select! {
            ended = next.follow_beside(&site.h, beside) => panic!("{ended:?}"),
            () = waits => {}
        }
        next.drained().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_recipe_keeps_the_units_longer_limit_until_its_first_pass() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let mut previous = site.ask(FIRST);
    previous["status"] = "pass".into();
    previous["wall_ms"] = 180_000.into();
    previous["recipe_rev"] = 1.into();
    site.h.doc_create(&key(FIRST), previous).await.unwrap();
    let (started, finish) = site.hold_step();
    site.submit(SECOND).await;
    tokio::select! {
        result = started => result.unwrap(),
        row = site.ended(SECOND) => panic!("ended before the step: {row}"),
    }
    assert!(site.saved(SECOND).await["usual_ms"].is_null());
    site.clock.advance(chrono::Duration::minutes(16));
    let _ = finish.send(());
    let row = site.ended(SECOND).await;
    assert_eq!(row["status"], "pass", "{row}");
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn a_peer_can_hold_the_ledger_gate_past_the_build_limit() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let (gate, contended) = site.worker.lane.pool().unwrap().hold_gate();
    site.passes_after_waiting(contended, gate).await;
}

#[tokio::test(start_paused = true)]
async fn a_build_can_wait_for_memory_longer_than_its_overall_limit() {
    let site = Site::with("[[step]]\nname='lint'\nrun='true'\n", |r| {
        r.step_pool_gib = Some(32);
        r.step_reserve_gib = Some(0);
    })
    .await;
    let pool = site.worker.lane.pool().unwrap();
    let wait = crate::exec::ResourceWait::unbounded("the test", &Cancel::default());
    let held = pool.build().provision(1 << 30, &wait, &mut |_| ()).unwrap();
    site.passes_after_waiting(&pool.idle, held).await;
}

#[tokio::test(start_paused = true)]
async fn overall_limit_counts_from_the_slot_through_driver_progress() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let (started, _release) = site.hold_step();
    let make = site.hold_make().await;
    site.clock.advance(chrono::Duration::minutes(14));
    drop(make);
    started.await.unwrap();
    site.clock.advance(chrono::Duration::minutes(1));
    let ended = site.ended(FIRST).await;
    assert!(
        ended["reason"]
            .as_str()
            .unwrap()
            .contains("overall limit of 900s"),
        "{ended}"
    );
    site.worker.drained().await;
    site.worker.slots.writer_done(FIRST).await;
    assert_eq!(site.script.tree.lock().unwrap().events[0], "exited");
    site.submit(SECOND).await;
    assert_eq!(site.ended(SECOND).await["status"], "pass");
}

#[tokio::test(start_paused = true)]
async fn overall_limit_excludes_the_queue_and_interrupts_a_progress_write() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let slot = site.worker.slots.acquire().await.unwrap();
    let gate = site.memory.gate("publish:evt.builder.progress");
    site.list_build();
    site.submit(FIRST).await;
    site.worker.slots.asked().await;
    site.clock.advance(chrono::Duration::hours(2));
    drop(slot);
    tokio::select! {
        () = gate.reached() => (),
        row = site.ended(FIRST) => panic!("ended before progress: {row}"),
    }
    site.clock.advance(chrono::Duration::minutes(15));
    let row = site.ended(FIRST).await;
    assert_eq!(row["status"], "not-run");
    site.script.freed.notified().await;
    gate.open();
    site.worker.drained().await;
    assert_eq!(site.saved(FIRST).await["status"], "not-run");
}

#[tokio::test(start_paused = true)]
async fn cancellation_wins_over_expiry_while_tree_is_blocked() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    site.list_build();
    let make = site.hold_make().await;
    let mut end = Box::pin(site.worker.end(site.h.as_ref(), FIRST, None));
    assert!(end.as_mut().now_or_never().is_none());
    site.clock.advance(chrono::Duration::minutes(15));
    let ended = end.await.unwrap().value;
    assert_eq!(ended["not_run_cause"], "ended");
    drop(make);
    site.script.freed.notified().await;
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn a_lost_job_is_ended_once_and_releases_its_active_entry() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let fault = Faulty::picked(&site.h, |call, _, value| {
        if call == "put" && value["status"] == "running" && value["taking_tree"] == true {
            panic!("lost job before preparation");
        }
        Fault::No
    });
    site.worker.submit(fault, site.ask(FIRST)).await.unwrap();
    let ended = site.ended(FIRST).await;
    assert_eq!(
        ended["reason"],
        "builder host fault: build job panicked during prepare: checkout"
    );
    site.worker.drained().await;
    assert_eq!(site.worker.slots.available_permits(), 1);
    assert_eq!(
        site.worker
            .end(site.h.as_ref(), FIRST, None)
            .await
            .unwrap()
            .value["status"],
        "not-run"
    );
}

const ARTIFACT_PATH: &str = "artifacts/lint/report";
const ARTIFACT_DATA: &[u8] = b"artifact bytes\0\xff";
const ARTIFACT_LOG: &[u8] = b"lint passed\n";

async fn artifact_site() -> Site {
    let site =
        Site::new("[[step]]\nname='lint'\nartifacts=['$HGL_AI_BUILD_DIR/report']\nrun='true'\n")
            .await;
    site.run(|ws, _, log, _| {
        fs::write(Path::new(&ws.build).join("report"), ARTIFACT_DATA).unwrap();
        fs::write(log, ARTIFACT_LOG).unwrap();
        Script::pass()
    });
    site.submit(FIRST).await;
    assert_eq!(site.ended(FIRST).await["status"], "pass");
    site.worker.drained().await;

    site
}

/// hgl-ai#6392
#[tokio::test]
async fn artifact_reads_and_replies_leave_the_builder_responsive() {
    use hgl_ai_kit::Answer;

    let site = artifact_site().await;
    let clock = site.h.clock();
    let until = clock.now() + chrono::Duration::minutes(5);
    let operator = site.memory.connect("operator");
    site.memory.only("req.builder.health", &["operator"]);
    let hold_piece = |n| {
        let id = format!("piece-{n}");
        // No other task is polled between storing the request and arming the gate.
        let (pending, request) = start_artifact_request(&site.memory, &operator, &id, None, until);
        let subject = request.env.reply.expect("artifact reply inbox");
        let gate = site.memory.gate(&format!("answer:{subject}"));
        (subject, gate, pending)
    };
    let args = [FIRST.into()];
    let log = || async {
        let reply = crate::cli::client(&operator, "log", &args, None)
            .await
            .unwrap();
        assert_eq!(reply.text.as_bytes(), ARTIFACT_LOG);
        assert_eq!(
            STANDARD
                .decode(reply.value["data"].as_str().unwrap())
                .unwrap(),
            ARTIFACT_LOG
        );
    };

    // The callback runs after opening the artifact and before reading its bytes.
    let (started, read_started) = oneshot::channel();
    let (finish, read_finish) = oneshot::channel();
    *site.script.artifact_read.lock().unwrap() = Some(Box::new(move || {
        let _ = started.send(());
        let _ = futures::executor::block_on(read_finish);
    }));
    let first_piece = hold_piece(0);
    let examples = hosts::examples::Examples::new();
    let service = serve_artifact_fixture(&site, site.h.clone(), &examples).await;
    tokio::select! {
        result = read_started => result.unwrap(),
        () = first_piece.1.reached() => {
            // A refusal reaches the inbox without ever entering the file read.
            first_piece.1.open();
            match first_piece.2.await {
                Ok(Answer::Reply(reply)) => panic!("reply before the read barrier: {}", reply.body),
                answer => panic!("artifact request ended before the read barrier: {answer:?}"),
            }
        }
    }
    log().await;
    finish.send(()).unwrap();
    // Each request is stored and its gate armed in one poll of this task.
    let mut pieces = vec![first_piece];
    pieces.extend((1..16).map(hold_piece));
    for (_, gate, _) in &pieces {
        gate.reached().await;
    }
    log().await;
    let status = crate::cli::client(&operator, "status", &args, None)
        .await
        .unwrap();
    assert_eq!(status.value["id"], FIRST);
    assert_eq!(status.value["status"], "pass");
    let Answer::Reply(health) = operator
        .request(Draft::new("req.builder.health", json!({})), until)
        .await
        .unwrap()
    else {
        panic!("no health reply");
    };
    assert_eq!(health.body["state"], "done");
    assert_eq!(health.body["value"]["unit"], "builder");
    let checks = health.body["value"]["checks"].as_array().unwrap();
    assert!(!checks.is_empty());
    assert!(
        checks.iter().all(|check| check["level"] == "ok"),
        "{health:?}"
    );

    let request = site.ask(SECOND);
    let mut body = request["asked"]["request"]["body"].clone();
    body["purpose"] = "gate".into();
    body["base"] = crate::lane::scripted::MAIN.into();
    body["platform"] = json!(site.worker.lane.exec.platform());
    body["arch"] = site.worker.lane.arch.clone().into();
    let head = body["head"].as_str().unwrap().to_owned();
    let gate = Draft::new("req.builder.run", body)
        .v(2)
        .about(hgl_ai_kit::About {
            repo: Some("hgl-ai".into()),
            pr: Some(12),
            head: Some(head),
            ..Default::default()
        });
    let lander = site.memory.connect("lander");
    let Answer::Reply(reply) = lander.request(gate, until).await.unwrap() else {
        panic!("no gate reply");
    };
    assert_eq!(reply.body["state"], "accepted", "{}", reply.body);
    assert_eq!(reply.body["value"]["id"], SECOND);
    assert!(
        pieces
            .iter()
            .all(|(subject, _, _)| site.memory.take_reply(subject).is_none())
    );

    for (_, gate, _) in &pieces {
        gate.open();
    }
    for (_, _, pending) in pieces {
        let Answer::Reply(reply) = pending.await.unwrap() else {
            panic!("no artifact reply");
        };
        assert_eq!(reply.body["state"], "done", "{}", reply.body);
        let data = reply.body["value"]["data"].as_str().unwrap();
        assert_eq!(STANDARD.decode(data).unwrap(), ARTIFACT_DATA);
    }
    let row = site.saved(FIRST).await;
    let b = THIRD;
    let c = "20261218-163500-4c2a22";
    for id in [b, c] {
        let mut row = row.clone();
        row["id"] = id.into();
        let file = site
            .worker
            .lane
            .cfg
            .root
            .join("artifacts")
            .join(id)
            .join("lint/report");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, ARTIFACT_DATA).unwrap();
        site.h.doc_create(&key(id), row).await.unwrap();
    }
    let read = async |h: &dyn Hub, id| {
        site.worker
            .local_read(
                h,
                "req.builder.artifact",
                &json!({"id":id,"step":ARTIFACT_PATH}),
                false,
            )
            .await
    };
    for id in [b, FIRST, c] {
        assert!(read(site.h.as_ref(), id).await.is_ok());
    }
    // Reduce a populated cache while the remaining inventories are still hits.
    let waits = &site.worker.lane.cfg.waits;
    let config = site.root.path().join("host.toml");
    fs::write(
        &config,
        "[builder.waits]\nartifact_cache=2\nreply_refusals=2\nreply_sweep_floor=2\n",
    )
    .unwrap();
    waits.reread();
    let good = waits.get();
    assert_eq!(
        (
            good.artifact_cache,
            good.reply_refusals,
            good.reply_sweep_floor
        ),
        (2, 2, 2)
    );
    for name in ["artifact_cache", "reply_refusals", "reply_sweep_floor"] {
        fs::write(&config, format!("[builder.waits]\n{name}=0\n")).unwrap();
        waits.reread();
        assert_eq!(waits.get(), good);
        assert!(waits.shown().refused.unwrap().contains(name));
    }

    let unreadable = Faulty::picked(&site.h, |call, name, _| {
        if call == "get" && name.starts_with(PREFIX) {
            Fault::Invalid
        } else {
            Fault::No
        }
    });
    for id in [FIRST, c] {
        let value = read(unreadable.as_ref(), id).await.unwrap().value.unwrap();
        assert_eq!(
            STANDARD.decode(value["data"].as_str().unwrap()).unwrap(),
            ARTIFACT_DATA
        );
    }
    assert!(read(unreadable.as_ref(), b).await.is_err());

    service.stop().await.unwrap();
    site.worker.drained().await;
}

// The caller keeps the schema files alive until the service stops.
async fn serve_artifact_fixture(
    site: &Site,
    hub: Bus,
    examples: &hosts::examples::Examples,
) -> hgl_ai_kit::Running {
    let contracts = Contracts::open(&examples.roots()).unwrap();
    let service = Builder::service(hub)
        .start(Builder::new(contracts, site.worker.clone()))
        .await
        .unwrap();
    site.worker.admit();
    service
}

fn start_artifact_request<'a>(
    memory: &MemoryHub,
    h: &'a dyn Hub,
    id: &str,
    taken: Option<&str>,
    until: hgl_ai_kit::Time,
) -> (
    futures::future::BoxFuture<'a, hgl_ai_kit::hub::Result<hgl_ai_kit::Answer>>,
    Message,
) {
    let mut body = json!({"id":FIRST,"step":ARTIFACT_PATH});
    if let Some(taken) = taken {
        body["taken"] = taken.into();
    }
    let mut pending = h.request(Draft::new("req.builder.artifact", body).id(id), until);
    if let Some(answer) = pending.as_mut().now_or_never() {
        panic!("request {id} ended before delivery: {answer:?}");
    }
    let request = memory
        .stored()
        .into_iter()
        .filter_map(|entry| entry.decode().ok())
        .find(|m| m.env.kind == "req.builder.artifact" && m.env.id == id)
        .expect("stored artifact request");
    assert_eq!(request.env.sender, h.identity());
    assert_eq!(request.body["taken"].as_str(), taken);
    (pending, request)
}

async fn take_artifact_piece(
    service: &mut hgl_ai_kit::Running,
    memory: &MemoryHub,
    h: &dyn Hub,
    id: &str,
    taken: Option<&str>,
    seconds: i64,
) {
    let until = h.clock().now() + chrono::Duration::seconds(seconds);
    let (pending, request) = start_artifact_request(memory, h, id, taken, until);
    let place = request.place;
    let status = service
        .wait(|status| {
            status.settled.contains(&place) || status.deferred.iter().any(|deferred| deferred == id)
        })
        .await;
    assert!(
        status.answered.iter().any(|answered| answered == id),
        "{status:?}"
    );
    let Some(Ok(hgl_ai_kit::Answer::Reply(reply))) = pending.now_or_never() else {
        panic!("no reply for settled request {id}");
    };
    assert_eq!(reply.body["state"], "done", "{id}: {}", reply.body);
    assert_eq!(
        STANDARD
            .decode(reply.body["value"]["data"].as_str().unwrap())
            .unwrap(),
        ARTIFACT_DATA
    );
}

#[tokio::test]
async fn taking_artifacts_uses_the_current_sweep_floor() {
    let site = artifact_site().await;
    let examples = hosts::examples::Examples::new();
    let mut service = serve_artifact_fixture(&site, site.h.clone(), &examples).await;
    let worker = &site.worker;
    let operator = site.memory.connect("operator");
    take_artifact_piece(&mut service, &site.memory, &operator, "a", None, 1).await;
    take_artifact_piece(&mut service, &site.memory, &operator, "b", Some("a"), 10).await;
    take_artifact_piece(&mut service, &site.memory, &operator, "c", Some("b"), 20).await;
    assert_eq!(worker.replies.tracked_taken("operator"), ["a", "b"]);
    site.clock.advance(chrono::Duration::seconds(2));
    worker.lane.cfg.waits.set(crate::waits::Waits {
        reply_sweep_floor: 2,
        ..Default::default()
    });
    take_artifact_piece(&mut service, &site.memory, &operator, "d", Some("c"), 20).await;
    assert_eq!(worker.replies.tracked_taken("operator"), ["b", "c"]);
    take_artifact_piece(&mut service, &site.memory, &operator, "e", Some("d"), 20).await;
    site.clock.advance(chrono::Duration::seconds(9));
    take_artifact_piece(&mut service, &site.memory, &operator, "f", Some("e"), 20).await;
    assert_eq!(
        worker.replies.tracked_taken("operator"),
        ["b", "c", "d", "e"]
    );
    worker.lane.cfg.waits.set(crate::waits::Waits {
        reply_sweep_floor: 5,
        ..Default::default()
    });
    take_artifact_piece(&mut service, &site.memory, &operator, "g", Some("f"), 20).await;
    assert_eq!(
        worker.replies.tracked_taken("operator"),
        ["b", "c", "d", "e", "f"]
    );
    take_artifact_piece(&mut service, &site.memory, &operator, "h", Some("g"), 20).await;
    assert_eq!(
        worker.replies.tracked_taken("operator"),
        ["c", "d", "e", "f", "g"]
    );
    service.stop().await.unwrap();
}

#[tokio::test]
async fn taking_artifacts_counts_refusals_and_retries_outages() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    for (limit, lower_live, attempts, freed) in
        [(2, false, 3, 0), (5, false, 4, 1), (5, true, 4, 0)]
    {
        let mut site = artifact_site().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let hub = Faulty::picked(&site.h, move |call, id, value| {
            if call != "answer"
                || id != "retry-a"
                || !value["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.starts_with("this piece was taken"))
            {
                return Fault::No;
            }
            match (lower_live, counter.fetch_add(1, Ordering::SeqCst)) {
                (false, 0) | (true, 2) => Fault::Away,
                (_, 0..=2) | (true, 3) => Fault::Invalid,
                _ => Fault::No,
            }
        });
        let examples = hosts::examples::Examples::new();
        let mut service = serve_artifact_fixture(&site, hub, &examples).await;
        let worker = &site.worker;
        let retry = chrono::Duration::seconds(7);
        let set_limit = |reply_refusals| {
            worker.lane.cfg.waits.set(crate::waits::Waits {
                reply_refusals,
                result_retry: retry.to_std().unwrap(),
                ..Default::default()
            })
        };
        set_limit(limit);
        let mut settled = worker.replies.settled.subscribe();
        let operator = site.memory.connect("operator");
        take_artifact_piece(&mut service, &site.memory, &operator, "retry-a", None, 60).await;
        take_artifact_piece(
            &mut service,
            &site.memory,
            &operator,
            "retry-b",
            Some("retry-a"),
            60,
        )
        .await;
        assert_eq!(worker.replies.tracked_taken("operator"), ["retry-a"]);
        let armed = &mut site.armed;
        let mut next_retry = async || {
            while armed.recv().await.unwrap() != retry {}
        };
        for completed in 1..attempts {
            tokio::select! {
                () = next_retry() => {}
                _ = settled.changed() => panic!("cleanup stopped after {completed} calls"),
            }
            if lower_live && completed == 2 {
                set_limit(2);
            }
            assert_eq!(calls.load(Ordering::SeqCst), completed);
            site.clock.advance(retry);
        }
        tokio::select! {
            () = next_retry() => panic!("cleanup scheduled a retry after {attempts} calls"),
            result = settled.changed() => result.unwrap(),
        }
        assert_eq!(calls.load(Ordering::SeqCst), attempts);
        assert_eq!(*worker.replies.freed.borrow(), freed);
        service.stop().await.unwrap();
    }
}

/// hgl-ai#3026
#[tokio::test(start_paused = true)]
async fn a_cargo_log_with_other_bytes_still_packs_its_programs() {
    let site = Site::new("[[step]]\nname='compile'\nparser='cargo'\nrun='true'\n").await;
    site.run(|ws, _, log, _| {
        use std::io::Write;
        let mut log = fs::File::create(log).unwrap();
        let noise = b"caf\xe9\n";
        log.write_all(noise).unwrap();
        for name in ["one","two"] {
            let file = Path::new(&ws.build).join(name);
            fs::write(&file, name).unwrap();
            let artifact = json!({"reason":"compiler-artifact", "target":{"name":name,"kind":["bin"]},
                "profile":{"test":false},"executable":file});
            writeln!(log, "{artifact}").unwrap();
            log.write_all(noise).unwrap();
        }
        Script::pass()
    });
    for (id, reused) in [(FIRST, None), (SECOND, Some(FIRST))] {
        site.submit(id).await;
        let row = site.ended(id).await;
        assert_eq!(row["status"], "pass", "{row}");
        assert_eq!(row["reused"]["from"].as_str(), reused, "{row}");
        site.worker.drained().await;
    }
    let packed = site.worker.lane.cfg.root.join("artifacts").join(FIRST);
    for name in ["one", "two"] {
        let program = packed.join("pack/bin").join(name);
        assert_eq!(fs::read_to_string(program).unwrap(), name);
    }
}

/// hgl-ai#7846
#[tokio::test(start_paused = true)]
async fn a_named_test_or_step_runs_what_main_alone_runs_and_a_ready_does_not() {
    let site = Site::new(
        "[[step]]\nname='lint'\nrun='true'\n\
         [[step]]\nname='programs'\nrun='true'\non=['main']\nartifacts=['$HGL_AI_BUILD_DIR/t.tar']\n\
         [[step]]\nname='slow'\nrun='true'\non=['main']\nneeds=['step:programs']\n\
         [[step]]\nname='night'\nrun='true'\non=['nightly']\n\
         [[step]]\nname='mac'\nrun='true'\nplatforms=['macos']\n",
    )
    .await;
    let lane = &site.worker.lane;
    let src = lane.cfg.root.parent().unwrap().join("task/src");
    let tests = "repo='hgl-ai'\nunit='demo'\n\
                 [[step]]\nname='unit'\nrun='tar -xf artifacts/programs/t.tar && tests/unit'\n\
                 [[step]]\nname='lost'\nrun='tar -xf artifacts/programs/u.tar && tests/unit'\n";
    fs::write(src.join("units/demo/tests.toml"), tests).unwrap();
    site.run(|ws, step, _, _| {
        if step.name == "programs" {
            fs::write(Path::new(&ws.build).join("t.tar"), "programs").unwrap();
        }
        Script::pass()
    });
    let ready = site.ask(FIRST);
    let prepare = |id: &str, more: Value| {
        let mut ask = site.ask(id);
        ask["purpose"] = "iterate".into();
        let request = &mut ask["asked"]["request"];
        request["env"]["sender"] = "bridge.host-a".into();
        request["body"]["purpose"] = "iterate".into();
        for (key, value) in more.as_object().unwrap() {
            request["body"][key] = value.clone();
        }
        lane.prepare(&ask, &[], &Default::default())
    };
    let passed = |job: &crate::lane::Prepared| -> Vec<String> {
        let s = lane
            .execute_job(job, &Cancel::default(), &mut |_| {})
            .unwrap();
        assert_eq!(s.status, crate::build::BuildStatus::Pass, "{s:?}");
        let steps = s.steps.into_iter();
        steps
            .filter(|s| s.status == crate::build::StepStatus::Pass)
            .map(|s| s.name)
            .filter(|name| !name.starts_with("checks-") && name != "pack")
            .collect()
    };

    let named = prepare(SECOND, json!({"test":{"steps":["unit"]}})).unwrap();
    assert!(named.ready_key.is_none());
    assert_eq!(passed(&named), ["lint", "programs"]);
    let file = (lane.cfg.root.join("artifacts").join(SECOND)).join("programs/t.tar");
    assert_eq!(fs::read_to_string(file).unwrap(), "programs");

    let steps = json!({"steps":["slow"],"worktree_trigger":"manual"});
    let steps = prepare(THIRD, steps).unwrap();
    assert!(steps.ready_key.is_none());
    assert_eq!(passed(&steps), ["programs", "slow"]);

    for (more, part) in [
        (
            json!({"test":{"steps":["lost"]}}),
            "artifacts/programs/u.tar",
        ),
        (
            json!({"steps":["night"],"worktree_trigger":"manual"}),
            "step night does not run on main",
        ),
        (
            json!({"steps":["mac"],"worktree_trigger":"manual"}),
            "step mac does not run on linux",
        ),
    ] {
        let error = prepare(SECOND, more).err().unwrap();
        assert!(error.is::<crate::lane::InvalidSteps>(), "{error}");
        assert!(error.to_string().contains(part), "{error}");
    }

    // The plain build and Ready keep to `on`, and share no work with the others.
    let plain = prepare("20261218-163500-4c2a2f", json!({})).unwrap();
    assert_eq!(passed(&plain), ["lint"]);
    let ready = lane.prepare(&ready, &[], &Default::default()).unwrap();
    assert_eq!(passed(&ready), ["lint"]);
    let keys = [&named, &steps, &plain, &ready].map(|job| job.work_key.clone());
    assert_eq!(keys.iter().collect::<BTreeSet<_>>().len(), 4);
}

/// hgl-ai#8244: only the place that a task keeps takes part in the two trials.
#[tokio::test(start_paused = true)]
async fn the_trials_are_for_their_repository_and_not_for_a_cold_build() {
    let site = Site::new("[[step]]\nname='check'\nrun='true'\n").await;
    let lane = &site.worker.lane;
    let prepare = |cold: bool| {
        let mut ask = site.ask(FIRST);
        ask["asked"]["request"]["body"]["cold"] = cold.into();
        let job = lane.prepare(&ask, &[], &Default::default()).unwrap();
        (job.opts.incremental, job.opts.rust_seed_gib)
    };
    // Zero has the builder clear what a trial left.
    assert_eq!(prepare(false), (false, Some(0)));
    let repo = site.ask(FIRST)["repo"].as_str().unwrap().to_owned();
    for (named, kept) in [
        (repo.as_str(), (true, Some(40))),
        ("other", (false, Some(0))),
    ] {
        let section = json!({
            "cargo_incremental":{&lane.cfg.host:{named:true}},
            "rust_seed_gib":{&lane.cfg.host:{named:40}},
        });
        let (rules, _) = crate::operating::Rules::parse(&section, &lane.cfg.host).unwrap();
        lane.operating.set(rules);
        assert_eq!(prepare(false), kept, "{named}");
        assert_eq!(prepare(true), (false, None), "{named}");
    }
}

/// hgl-ai#4038: the builder's own disk is no fault of the change.
#[tokio::test(start_paused = true)]
async fn a_pack_that_the_host_fails_is_not_run() {
    use crate::build::{BuildStatus, StepStatus};
    let site = Site::new("[[step]]\nname='check'\nrun='true'\n").await;
    let lane = &site.worker.lane;
    let job = lane
        .prepare(&site.ask(FIRST), &[], &Default::default())
        .unwrap();
    let packs = lane.cfg.root.join("artifacts");
    let _ = fs::remove_dir_all(&packs);
    fs::write(&packs, "in the way").unwrap();
    let s = lane
        .execute_job(&job, &Cancel::default(), &mut |_| {})
        .unwrap();
    assert_eq!(s.status, BuildStatus::NotRun, "{s:?}");
    let pack = s.steps.iter().find(|s| s.name == "pack").unwrap();
    assert_eq!(pack.status, StepStatus::NotRun);
    assert!(s.not_run_reason().is_some());
}

/// hgl-ai#3009
#[tokio::test(start_paused = true)]
async fn a_retry_counts_only_the_reports_that_it_wrote() {
    use crate::build::{BuildStatus, StepStatus};
    let report = |name: &str, failure: &str| {
        format!(
            "<testsuite><testcase name=\"kept\"/><testcase name=\"{name}\">{failure}</testcase></testsuite>"
        )
    };
    let old = report("old", "<failure message=\"first\"/>");
    let new = report("new", "<failure message=\"again\"/>");
    for (retry, status, passed, failing) in [
        ("fail", BuildStatus::Fail, 0, None),
        ("pass", BuildStatus::Pass, 0, None),
        ("replace", BuildStatus::Fail, 1, Some("new")),
    ] {
        let site = Site::new("[[step]]\nname='check'\nparser='junit'\nartifacts=['$HGL_AI_BUILD_DIR/report.xml']\nrun='true'\n").await;
        let (old, new) = (old.clone(), new.clone());
        site.run(move |ws, _, _, _| {
            let report = Path::new(&ws.build).join("report.xml");
            if !report.exists() {
                fs::write(report, &old).unwrap();
            } else if retry == "replace" {
                let replacement = report.with_extension("new");
                fs::write(&replacement, &new).unwrap();
                fs::rename(replacement, report).unwrap();
            } else if retry == "pass" {
                return Script::pass();
            }
            StepRun {
                exit: Some(1),
                ..Script::pass()
            }
        });
        let lane = &site.worker.lane;
        let job = lane
            .prepare(&site.ask(FIRST), &[], &Default::default())
            .unwrap();
        let s = lane
            .execute_job(&job, &Cancel::default(), &mut |_| {})
            .unwrap();
        assert_eq!(s.status, status, "{retry}: {s:?}");
        let step = s.steps.iter().find(|s| s.name == "check").unwrap();
        assert_eq!(step.flaky, step.status == StepStatus::Pass);
        assert!(step.first_attempt.is_some());
        let failures: Vec<_> = s.tests.failures.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(failures, Vec::from_iter(failing), "{retry}");
        assert_eq!(
            (s.tests.passed, s.tests.failed),
            (passed, failures.len() as u64)
        );
        // The step still has its report, which the pack of a passing build needs.
        assert_eq!(step.artifacts, ["artifacts/check/report.xml"], "{retry}");
    }
}

/// hgl-ai#3217: the build has no verdict, and its record still says what failed, also where
/// the hub is away for the last progress and for the first write of the end.
#[tokio::test(start_paused = true)]
async fn a_record_keeps_the_failure_whose_retry_lost_the_host() {
    for away in [false, true] {
        let mut site = Site::new("[[step]]\nname='lint'\nrun='exit 7'\n").await;
        let failed = std::sync::atomic::AtomicBool::new(false);
        site.run(move |_, _, _, _| {
            if failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                StepRun {
                    unreachable: true,
                    ..Default::default()
                }
            } else {
                StepRun {
                    exit: Some(7),
                    ..Script::pass()
                }
            }
        });
        let missed = Arc::new(Mutex::new(Vec::new()));
        let (name, lost) = (key(FIRST), missed.clone());
        let h = Faulty::picked(&site.h, move |call, doc, value| {
            let steps = value["steps"].as_array();
            let failed = steps.is_some_and(|steps| {
                let mut steps = steps.iter();
                steps.any(|s| s["name"] == "lint" && s["status"] == "fail")
            });
            let ends = value["status"] == "not-run";
            let mut lost = lost.lock().unwrap();
            // Once each.
            if away && doc == name && call == "put" && (failed || ends) && !lost.contains(&ends) {
                lost.push(ends);
                return Fault::Away;
            }
            Fault::No
        });
        let ask = site.ask(FIRST);
        site.worker.submit(h, ask).await.unwrap();
        let row = site.ended_after_tries(FIRST).await;
        let expected: &[bool] = if away { &[false, true] } else { &[] };
        assert_eq!(*missed.lock().unwrap(), expected);
        assert_eq!(row["status"], "not-run", "{row}");
        assert_eq!(row["reason"], "executor lost supervision", "{row}");
        let steps = row["steps"].as_array().unwrap();
        let lint = steps.iter().find(|s| s["name"] == "lint").unwrap();
        assert_eq!(
            (&lint["status"], &lint["exit"]),
            (&json!("fail"), &json!(7)),
            "{lint}"
        );
        let why = "the retry could not start: the remote dropped";
        assert!(lint["reason"].as_str().unwrap().ends_with(why), "{lint}");
        site.worker.drained().await;
        let terminal: Vec<_> = site
            .memory
            .stored()
            .into_iter()
            .map(|m| m.decode().unwrap())
            .filter(|m| {
                m.env.id == format!("progress-final-{FIRST}") || m.env.kind == "evt.builder.not_run"
            })
            .collect();
        assert_eq!(terminal.len(), 2);
        assert_eq!(terminal[0].env.kind, "evt.builder.progress");
        assert_eq!(terminal[0].body["fields"][0]["value"], steps.len());
        assert_eq!(terminal[1].env.kind, "evt.builder.not_run");
    }
}

/// hgl-ai#3009: an unchanged file does not replace a new one of its name, and both
/// attempts' files share the limits of one attempt.
#[tokio::test(start_paused = true)]
async fn a_retry_keeps_its_new_file_and_one_budget() {
    let recipe = "[[step]]\nname='check'\nartifacts=['new/report.txt', 'old/report.txt', 'more/*']\nrun='true'\n";
    let site = Site::new(recipe).await;
    site.run(|ws, step, _, _| {
        let dir = Path::new(&ws.src).join(&step.cwd);
        let report = dir.join("new/report.txt");
        let retry = report.exists();
        if !retry {
            for sub in ["new", "old", "more"] {
                fs::create_dir(dir.join(sub)).unwrap();
            }
            fs::write(dir.join("old/report.txt"), "other\n").unwrap();
        }
        fs::write(report, if retry { "second\n" } else { "first\n" }).unwrap();
        for i in 1..=60 {
            fs::write(
                dir.join(format!("more/a{i}")),
                if retry { "again\n" } else { "a\n" },
            )
            .unwrap();
            if !retry {
                fs::write(dir.join(format!("more/b{i}")), "b\n").unwrap();
            }
        }
        StepRun {
            exit: Some(i32::from(!retry)),
            ..Script::pass()
        }
    });
    let lane = &site.worker.lane;
    let job = lane
        .prepare(&site.ask(FIRST), &[], &Default::default())
        .unwrap();
    let s = lane
        .execute_job(&job, &Cancel::default(), &mut |_| {})
        .unwrap();
    let step = s.steps.iter().find(|s| s.name == "check").unwrap();
    // hgl-ai#3897: the retry passes, and what it could not keep fails the step.
    assert_eq!((step.exit, step.flaky), (Some(0), false), "{step:?}");
    let why = step.reason.as_deref().unwrap();
    assert!(why.contains(": a step keeps at most 100 files"), "{why}");
    assert!(why.ends_with("; and 18 more"), "{why}");
    let saved = job.opts.log_dir.join("artifacts/check");
    let report = fs::read_to_string(saved.join("report.txt")).unwrap();
    assert_eq!(report, "second\n");
    assert_eq!(step.artifacts.len(), 100);
    assert_eq!(fs::read_dir(&saved).unwrap().count(), 100);
    assert!(saved.join("a60").is_file() && saved.join("b1").is_file());
}

/// hgl-ai#3028, item 2: tree gives the checkout only after the takeover.
#[tokio::test(start_paused = true)]
async fn a_checkout_that_comes_after_a_takeover_is_given_back() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    site.list_build();
    let late = site.hold_make().await;
    site.worker.fenced.cancel();
    for c in site.worker.active.lock().unwrap().values() {
        c.cancel();
    }
    late.send(()).unwrap();
    site.worker.drained().await;
    let freed = site.script.tree.lock().unwrap().events.clone();
    assert_eq!(freed.len(), 1);
    assert_eq!(freed[0]["key"], PLACE);
    assert_eq!(freed[0]["user"]["build"], FIRST);
    assert_eq!(site.saved(FIRST).await["status"], "running");
}

/// A build whose checkout tree gives only after a successor has ended it.
struct Late {
    ownership: tokio::task::JoinHandle<Result<()>>,
    reply: mpsc::Sender<()>,
}

impl Late {
    /// `next` is the successor's lane.
    async fn new(site: &Site, mut next: crate::lane::Settings) -> Self {
        let root = site.root.path();

        let waits = "[builder.waits]\nkept_retry = '7m'\n";
        fs::write(root.join("host.toml"), waits).unwrap();
        site.worker.lane.cfg.waits.reread();
        let reply = site.hold_make().await;
        // The successor finds no checkout and ends the build.
        let file = root.join("next.toml");
        fs::write(&file, "[builder]\n").unwrap();
        next.root = root.join("next");
        next.waits = crate::waits::Live::of(file);
        let next = Worker::new(Lane::new(next).await.unwrap());
        let ownership = next.start(site.h.clone()).await.unwrap();
        next.slots.first_look().await;
        let ended = site.saved(FIRST).await;
        assert!(
            !pending(&ended) && ended["taking_tree"].is_null(),
            "{ended}"
        );
        site.list_build();
        site.worker.fenced.cancel();
        for c in site.worker.active.lock().unwrap().values() {
            c.cancel();
        }
        Self { ownership, reply }
    }

    /// The former builder gets the checkout.
    fn give(self) -> tokio::task::JoinHandle<Result<()>> {
        self.reply.send(()).unwrap();
        self.ownership
    }
}

/// The lane of a successor on another machine, whose tree has no checkout.
fn elsewhere(site: &Site) -> crate::lane::Settings {
    let mut next = site.worker.lane.cfg.clone();
    let other = Script::default();
    other.tree.lock().unwrap().list = Some(json!([]));
    next.script = Some(Arc::new(other));
    next
}

/// hgl-ai#3028, item 2: the former builder cannot free such a checkout, and the record of
/// the build, which the successor has ended, says nothing of it.
#[tokio::test(start_paused = true)]
async fn a_checkout_that_the_former_builder_could_not_free_is_the_successors_to_free() {
    let mut site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;

    let late = Late::new(&site, site.worker.lane.cfg.clone()).await;
    // Tree refuses to take it back.
    site.script.tree.lock().unwrap().refuse_free = true;
    // The first such wake, so the successor has looked only in its start until now.
    let wake = owner::late_doc("host-a");
    let told = site.memory.gate(&format!("get:{wake}"));
    let ownership = late.give();
    told.reached().await;
    site.script.freed.notified().await;
    {
        let mut tree = site.script.tree.lock().unwrap();
        assert_eq!(tree.events.len(), 1);
        tree.events.clear();
        tree.refuse_free = false;
    }
    told.open();
    site.script.freed.notified().await;
    let freed = site.script.tree.lock().unwrap().events.clone();
    assert_eq!(freed.len(), 1);
    assert_eq!(freed[0]["key"], PLACE);
    assert_eq!(freed[0]["user"]["build"], FIRST);
    // The former builder finds at its next try that nothing is left to free.
    site.script.tree.lock().unwrap().list = Some(json!([]));
    site.next_try().await;
    site.worker.drained().await;
    ownership.abort();
}

/// hgl-ai#3028, item 2: the successor is on another machine, whose tree does not have it.
#[tokio::test(start_paused = true)]
async fn a_checkout_that_the_successor_cannot_see_is_freed_by_the_former_builder() {
    let mut site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let next = elsewhere(&site);
    let other = next.script.clone().unwrap();
    let late = Late::new(&site, next).await;
    site.script.tree.lock().unwrap().refuse_free = true;
    let wrote = site
        .memory
        .gate(&format!("get:{}", owner::late_doc("host-a")));
    let ownership = late.give();
    // The first try has failed.
    wrote.reached().await;
    {
        let mut tree = site.script.tree.lock().unwrap();
        assert_eq!(tree.events.len(), 1);
        tree.events.clear();
        tree.refuse_free = false;
    }
    // A stop does not end the tries: nothing shows that a command keeps it.
    site.worker.quiesce();
    wrote.open();
    site.next_try().await;
    site.worker.drained().await;
    let freed = site.script.tree.lock().unwrap().events.clone();
    assert_eq!(freed.len(), 1);
    assert_eq!(freed[0]["key"], PLACE);
    assert_eq!(freed[0]["user"]["build"], FIRST);
    assert!(other.tree.lock().unwrap().events.is_empty());
    ownership.abort();
}

/// hgl-ai#3028, item 2: that successor takes the build and ends it after the former
/// builder has seen that the build is still its own.
#[tokio::test(start_paused = true)]
async fn a_checkout_is_given_back_when_the_build_is_lost_during_its_recovery() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let root = site.root.path();
    // It does not hear of the takeover.
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    site.worker.slots.first_look().await;
    ownership.abort();
    // Tree gives the checkout, but the answer is lost.
    let made = site.script.tree.lock().unwrap().checkout.take();
    let preparing = site.memory.gate(&format!("wrote:{}", key(FIRST)));
    site.submit(FIRST).await;
    // Of the writes of the record, that of `taking_tree` is the last before tree is asked.
    preparing.reached().await;
    let preparing = {
        let mut last = preparing;
        while site.saved(FIRST).await["taking_tree"].is_null() {
            let next = site.memory.gate(&format!("wrote:{}", key(FIRST)));
            last.open();
            next.reached().await;
            last = next;
        }
        last
    };
    site.script.tree.lock().unwrap().list =
        Some(json!([{"host":"host-a","key":PLACE,"path":made["dir"],
        "user":{"kind":"build","build":FIRST}}]));
    let seen = site.memory.gate(&format!("get:{}", key(FIRST)));
    preparing.open();
    seen.reached().await;
    let mut next = elsewhere(&site);
    next.root = root.join("next");
    let next = Worker::new(Lane::new(next).await.unwrap());
    let ownership = next.start(site.h.clone()).await.unwrap();
    let ended = site.saved(FIRST).await;
    assert!(!pending(&ended), "{ended}");
    assert!(site.script.tree.lock().unwrap().events.is_empty());
    seen.open();
    site.worker.drained().await;
    let freed = site.script.tree.lock().unwrap().events.clone();
    assert_eq!(freed.len(), 1);
    assert_eq!(freed[0]["key"], PLACE);
    assert_eq!(freed[0]["user"]["build"], FIRST);
    ownership.abort();
}

/// hgl-ai#3028, item 2: a command that may never end keeps such a checkout.
#[tokio::test(start_paused = true)]
async fn a_stop_does_not_wait_for_a_command_that_may_never_end() {
    let mut site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;

    let late = Late::new(&site, elsewhere(&site)).await;
    site.script
        .kept
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(site.worker.lane.exec.unsettled());
    let ownership = late.give();
    // It is tried again until the stop.
    site.next_try().await;
    site.worker.quiesce();
    site.worker.drained().await;
    assert!(site.script.tree.lock().unwrap().events.is_empty());
    let wake = owner::late_doc("host-a");
    assert!(site.h.doc_get(&wake).await.unwrap().is_some());
    ownership.abort();
}

/// The cleanup of FIRST, a lost build, has reached its limit, and the successor hears of
/// it. Its writer has the checkout until the sender is dropped.
async fn expired_cleanup(site: &Site) -> mpsc::Sender<()> {
    site.list_build();
    let make = site.hold_make().await;
    let (entered, freeing) = oneshot::channel();
    let (go, wait) = mpsc::channel::<()>();
    *site.script.free.lock().unwrap() = Some(Box::new(move || {
        let _ = entered.send(());
        let _ = wait.recv();
    }));
    let wake = owner::late_doc("host-a");
    let mut told = site.h.doc_watch(&wake).await.unwrap();
    site.worker.fence();
    drop(make);
    freeing.await.unwrap();
    site.clock.advance(chrono::Duration::minutes(15));
    // The successor hears of it only after the limit.
    told.next().await.unwrap().unwrap();
    go
}

/// hgl-ai#6013: the cleanup of a lost build reaches its limit, and its writer goes on. The
/// tree is freed once, whether a stop comes first or the writer ends.
#[tokio::test(start_paused = true)]
async fn an_expired_cleanup_of_a_lost_build_holds_up_no_stop() {
    for stop in [true, false] {
        let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
        let go = expired_cleanup(&site).await;
        let worker = &site.worker;
        assert!(worker.drained().now_or_never().is_none());
        if stop {
            worker.quiesce();
            worker.drained().await;
            assert!(worker.slots.writing(FIRST));
            let next = crate::live::Live::new(&worker.lane.cfg.root);
            assert!(!next.take(FIRST).unwrap());
            drop(go);
            worker.slots.writer_done(FIRST).await;
        } else {
            // It goes on at the writer's end, without the next try being due.
            site.script.tree.lock().unwrap().list = Some(json!([]));
            drop(go);
            worker.drained().await;
            assert!(worker.reserved.lock().unwrap().is_empty());
        }
        let events = site.script.tree.lock().unwrap().events.clone();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["user"]["build"], FIRST);
    }
}

/// hgl-ai#6013: the new owner of a remote root frees the checkout, so this worker tries no
/// more. Its expired writer still goes on, and the exit does not wait for it.
#[tokio::test(start_paused = true)]
async fn an_expired_cleanup_on_a_superseded_root_holds_up_no_exit() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    site.script
        .superseded
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let go = expired_cleanup(&site).await;
    let worker = &site.worker;
    // Without a stop.
    worker.drained().await;
    assert!(worker.slots.writing(FIRST));
    assert_eq!(worker.leaves_writers().now_or_never(), Some(true));
    let next = crate::live::Live::new(&worker.lane.cfg.root);
    assert!(!next.take(FIRST).unwrap());
    drop(go);
    worker.slots.writer_done(FIRST).await;
    assert!(!worker.leaves_writers().await);
}

/// hgl-ai#6013: one sweep has freed the checkout and still writes the record when another
/// one starts, which then fails.
#[tokio::test(start_paused = true)]
async fn a_failed_sweep_beside_one_that_freed_the_checkout_leaves_no_live_file() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    site.list_build();
    let mut row = site.ask(FIRST);
    row["status"] = "not-run".into();
    row["taking_tree"] = true.into();
    site.h.doc_create(&key(FIRST), row.clone()).await.unwrap();
    let worker = &site.worker;
    assert!(worker.live.take(FIRST).unwrap());
    worker.kept.add(&row);
    let place = owner::place(&row);

    let update = site.memory.gate(&format!("put:{}", key(FIRST)));
    let mut first = Box::pin(worker.free_kept(site.h.as_ref(), Some(&place)));
    tokio::select! {
        () = update.reached() => {}
        () = &mut first => panic!("the sweep wrote no record"),
    }
    let (entered, listing) = oneshot::channel();
    let (go, wait) = mpsc::channel::<()>();
    *site.script.list.lock().unwrap() = Some(Box::new(move || {
        let _ = entered.send(());
        let _ = wait.recv();
    }));
    let mut second = Box::pin(worker.free_kept(site.h.as_ref(), Some(&place)));
    tokio::select! {
        listing = listing => listing.unwrap(),
        () = &mut second => panic!("the second sweep did not list"),
    }
    update.open();
    first.await;
    let file = worker.lane.cfg.root.join("live").join(FIRST);
    assert!(worker.kept.has(FIRST) && file.exists());
    // Its list fails, so the next sweep has to let the build go.
    site.script.tree.lock().unwrap().list = None;
    drop(go);
    second.await;
    assert!(!worker.slots.writing(FIRST));
    assert!(worker.kept.has(FIRST) && file.exists());
    site.script.tree.lock().unwrap().list = Some(json!([]));
    worker.free_kept(site.h.as_ref(), Some(&place)).await;
    assert!(!worker.kept.has(FIRST) && !file.exists());
    assert!(site.saved(FIRST).await["taking_tree"].is_null());
}

/// hgl-ai#4390: from the drain to the build that waited for its end.
#[tokio::test(start_paused = true)]
async fn a_build_that_waits_on_a_drained_builder_runs_after_a_resume() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let control = "doc.builder.control.host-a";
    let drained = json!({"state":"draining"});
    site.h.doc_create(control, drained.clone()).await.unwrap();
    let mut rows = site.h.doc_watch(&key(FIRST)).await.unwrap();
    site.submit(FIRST).await;
    let why = loop {
        let row = rows.next().await.unwrap().unwrap().value;
        assert_eq!(row["status"], "queued", "{row}");
        if let Some(why) = row["reason"].as_str() {
            break why.to_owned();
        }
    };
    let way = "`hgl-ai build override resume host-a --reason TEXT`";
    assert!(why.contains(way), "{why}");
    let body = json!({"way":"resume","item":{"id":"host-a"},"reason":"its disk is replaced"});
    let done = site.over("o1", body).await.unwrap();
    assert_eq!(done.before, Some(drained));
    let row = site.ended(FIRST).await;
    assert_eq!(row["status"], "pass", "{row}");
    site.worker.drained().await;
}

/// hgl-ai#3028, item 2: the same request comes to the successor while it takes over what
/// the former builder accepted.
#[tokio::test(start_paused = true)]
async fn a_repeat_during_an_adoption_leaves_the_build_to_one_job() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    let busy = site.worker.slots.acquire().await.unwrap();
    let name = key(FIRST);
    site.h.doc_create(&name, site.ask(FIRST)).await.unwrap();
    let listed = site.memory.gate(&format!("newest:{PREFIX}"));
    let (worker, h) = (site.worker.clone(), site.h.clone());
    let mut adoption = tokio::spawn(async move { worker.adopt(&h).await });
    listed.reached().await;
    // The next to read the record: the one job, or an adoption that would write it too.
    let read = site.memory.gate(&format!("get:{name}"));
    // A job looks here once it has the queued record.
    let job = site.memory.gate("get:doc.builder.control.host-a");
    listed.open();
    read.reached().await;
    site.submit(FIRST).await;
    // An adoption that still has the record goes on only when the repeat's job has the
    // same revision.
    let adopted = tokio::select! {
        adopted = &mut adoption => {
            read.open();
            adopted
        }
        () = job.reached() => {
            read.open();
            adoption.await
        }
    };
    adopted.unwrap().unwrap();
    job.open();
    drop(busy);
    let row = site.ended(FIRST).await;
    assert_eq!(row["status"], "pass", "{row}");
    site.worker.drained().await;
    ownership.abort();
}

/// hgl-ai#3128: the owner or the operator corrects a figure in the rules document, and
/// the step that it holds starts in the same process.
#[tokio::test(start_paused = true)]
async fn a_held_step_starts_when_the_rules_document_changes_its_figure() {
    let recipe = "[[step]]\nname='lint'\nrun='true'\n";
    let site = Site::with(recipe, |r| {
        r.step_pool_gib = Some(32);
        r.step_reserve_gib = Some(0);
    })
    .await;
    let rules = site.memory.connect("rules");
    let set = async |builder: Value| {
        let name = "doc.rules.rules";
        let value = json!({"builder":builder});
        match rules.doc_get(name).await.unwrap() {
            Some(d) => rules.doc_update(name, value, d.revision).await,
            None => rules.doc_create(name, value).await,
        }
        .unwrap()
        .0
    };
    let mut shown = {
        let follow = site.worker.follow_resources(site.h.clone()).await;
        let name = "doc.builder.resources.host-a";
        (follow, site.h.doc_watch(name).await.unwrap())
    };
    let mut next = async || shown.1.next().await.unwrap().unwrap().value;
    let start = next().await;
    assert_eq!(start["in_force"]["figures"]["step_pool_gib"], 32, "{start}");
    assert_eq!(start["in_force"]["pool_bytes"], 32u64 << 30);

    // A bad value, with a good one beside it: nothing changes, and the reason shows.
    let bad = set(json!({"step_pool_gib":{"host-a":40},"step_poll_ms":{"host-a":0}})).await;
    let row = next().await;
    assert_eq!(row["in_force"], start["in_force"]);
    let why = "step_poll_ms must be from 100 to 60000, not 0";
    assert_eq!(row["refused"], json!({"rules_revision":bad,"error":why}));
    let mut contracts = Contracts::built().unwrap();
    for row in [&start, &row] {
        let errors = contracts.check_value("doc.builder.resources.v1", row);
        assert!(errors.is_empty(), "{errors:?}: {row}");
    }

    // Each built-in check asks for 32 GiB. Another step holds 1 to the end of the test.
    let pool = site.worker.lane.pool().unwrap();
    let wait = crate::exec::ResourceWait::unbounded("the test", &Cancel::default());
    let _held = pool.build().provision(1 << 30, &wait, &mut |_| ()).unwrap();
    site.submit(FIRST).await;
    tokio::select! {
        () = pool.blocked.notified() => {},
        row = site.ended(FIRST) => panic!("no admission wait: {row}"),
    }

    let good = set(json!({"step_pool_gib":{"host-a":40,"host-b":7},"later":{"host-a":1}})).await;
    // Grants and releases also publish rows, including the previous revision.
    let mut applied = async |revision: u64| loop {
        let row = next().await;
        if row["in_force"]["rules_revision"] == revision {
            return row;
        }
    };
    let row = applied(good).await;
    assert_eq!(row["in_force"]["figures"]["step_pool_gib"], 40, "{row}");
    assert_eq!(row["in_force"]["rules_revision"], good);
    assert_eq!(
        (&row["refused"], &row["unknown"]),
        (&Value::Null, &json!(["later"]))
    );
    let ended = site.ended(FIRST).await;
    assert_eq!(ended["status"], "pass", "{ended}");
    site.worker.drained().await;

    // Without the row the host file's figure is in force again.
    let reset = set(json!({})).await;
    let row = applied(reset).await;
    assert_eq!(row["in_force"]["figures"], start["in_force"]["figures"]);
    // Both values clamp to the same site count. The saved set must name
    // the rules revision that actually supplied it.
    for jobs in [5, 6] {
        let revision = set(json!({"step_jobs":{"host-a":jobs}})).await;
        let row = applied(revision).await;
        assert_eq!(row["in_force"]["figures"]["step_jobs"], 2);
        assert_eq!(row["in_force"]["set"]["step_jobs"], jobs);
    }
    shown.0.abort();
}

/// hgl-ai#3319: the rules document has a bad set when the builder starts again, and the
/// former builder has not ended yet.
#[tokio::test(start_paused = true)]
async fn a_restart_keeps_the_last_good_figures_and_shows_its_own_alone() {
    const ROW: &str = "doc.builder.resources.host-a";
    let site = Site::with("[[step]]\nname='lint'\nrun='true'\n", |r| {
        r.step_pool_gib = Some(32);
        r.step_reserve_gib = Some(0);
    })
    .await;
    let h = site.h.as_ref();
    let rules = site.memory.connect("rules");
    let name = "doc.rules.rules";
    let set = |figures: Value| json!({"builder":figures});
    let good = set(json!({"step_backfill_seconds":{"host-a":60}}));
    let good = rules.doc_create(name, good).await.unwrap();
    // Takes the document as it is, and shows it if the row is its own.
    let follow = async |worker: &Worker| {
        worker.follow_resources(site.h.clone()).await.abort();
        h.doc_get(ROW).await.unwrap().unwrap().value
    };
    let before = follow(&site.worker).await;
    assert_eq!(before["owner"], 1);
    let bad = set(json!({"step_backfill_seconds":{"host-a":60},
        "step_reserve_gib":{"host-a":65536}}));
    let bad = rules.doc_update(name, bad, good).await.unwrap();

    // The host file has changed meanwhile. That counts where the rules set nothing.
    let mut cfg = site.worker.lane.cfg.clone();
    cfg.resources.step_small_mib = Some(7);
    let mut starts = Vec::new();
    for epoch in [2, 3] {
        let next = Worker::new(Lane::new(cfg.clone()).await.unwrap());
        // Before it has taken over the row is its predecessor's.
        assert_eq!(follow(&next).await["owner"], epoch - 1);
        let (figures, _) = next.lane.pool().unwrap().figures();
        assert_eq!(figures["step_backfill_seconds"], 60, "{figures}");
        assert_eq!(figures["step_small_mib"], 7, "{figures}");
        assert_eq!(figures["step_jobs"], 2);
        next.shows.send_replace(Some(epoch));
        let row = follow(&next).await;
        assert_eq!(row["owner"], epoch);
        for (name, value) in figures.as_object().unwrap() {
            assert_eq!(&row["in_force"]["figures"][name], value);
        }
        assert_eq!(row["in_force"]["rules_revision"], good.0);
        assert_eq!(row["refused"]["rules_revision"], bad.0, "{row}");
        starts.push(next);
    }

    let last = set(json!({"step_backfill_seconds":{"host-a":90}}));
    let last = rules.doc_update(name, last, bad).await.unwrap();
    let row = follow(&starts[1]).await;
    assert_eq!(row["in_force"]["rules_revision"], last.0);
    for former in [&site.worker, &starts[0]] {
        assert_eq!(follow(former).await, row);
        let (figures, _) = former.lane.pool().unwrap().figures();
        assert_eq!(figures["step_backfill_seconds"], 90, "it drains by them");
    }

    // A set that this host cannot have is not taken either.
    let gone = json!({"step_reserve_gib":65536});
    let mut old = row.clone();
    old["in_force"]["set"] = gone;
    owner::replace(h, ROW, old).await.unwrap();
    let bad = set(json!({"step_poll_ms":{"host-a":0}}));
    rules.doc_update(name, bad, last).await.unwrap();
    let next = Worker::new(Lane::new(cfg).await.unwrap());
    next.shows.send_replace(Some(4));
    let row = follow(&next).await;
    assert_eq!(row["in_force"]["figures"]["step_backfill_seconds"], 120);
    assert_eq!(row["in_force"]["set"], json!({}));
}

#[tokio::test(start_paused = true)]
async fn operating_rules_change_and_reset_on_the_existing_watch() {
    let site = Site::with("[[step]]\nname='lint'\nrun='true'\n", |_| {}).await;
    let rules = site.memory.connect("rules");
    let name = "doc.rules.rules";
    let follow = site.worker.follow_resources(site.h.clone()).await;
    let mut rows = site
        .h
        .doc_watch("doc.builder.resources.host-a")
        .await
        .unwrap();
    let mut next = async || rows.next().await.unwrap().unwrap().value;
    let defaults = next().await;
    let lane = &site.worker.lane;
    let default_waits = lane.cfg.waits.get();
    let good = json!({"builder":{
        "waits":{"host-a":{"kept_retry":45}},
        "source_cache_bytes":{"host-a":0},
        "cxx_history_rows":{"host-a":20},
        "cargo_incremental":{"host-a":{"demo":true}},
        "rust_seed_gib":{"host-a":{"demo":40}},
        "source":{"host-a":{"depth":8}},
        "probe_ms":{"host-a":50},
        "peer_slots":{"host-a":{"unconfigured":2}}
    }});
    let revision = rules.doc_create(name, good.clone()).await.unwrap();
    let applied = next().await;
    assert!(applied["refused"].is_null());
    assert_eq!(applied["in_force"]["figures"]["source_cache_bytes"], 0);
    assert_eq!(applied["in_force"]["figures"]["cxx_history_rows"], 20);
    assert_eq!(applied["in_force"]["figures"]["source"]["depth"], 8);
    let figures = &applied["in_force"]["figures"];
    assert_eq!(figures["cargo_incremental"], json!({"demo":true}));
    assert_eq!(figures["rust_seed_gib"], json!({"demo":40}));
    assert_eq!(
        lane.cfg.waits.get().kept_retry,
        std::time::Duration::from_secs(45)
    );
    assert!(lane.operating.read().peer_slots.is_empty());
    assert_eq!(lane.operating.read().probe_ms, Some(50));

    let mut bad = good;
    bad["builder"]["waits"]["host-a"]["kept_retry"] = json!(90);
    bad["builder"]["probe_ms"]["host-a"] = json!(49);
    let revision = rules.doc_update(name, bad, revision).await.unwrap();
    let refused = next().await;
    assert!(
        refused["refused"]["error"]
            .as_str()
            .unwrap()
            .contains("probe_ms")
    );
    assert_eq!(refused["in_force"], applied["in_force"]);
    assert_eq!(
        lane.cfg.waits.get().kept_retry,
        std::time::Duration::from_secs(45)
    );

    rules.doc_update(name, json!({}), revision).await.unwrap();
    let reset = next().await;
    assert!(reset["refused"].is_null());
    assert_eq!(
        reset["in_force"]["figures"],
        defaults["in_force"]["figures"]
    );
    assert_eq!(lane.cfg.waits.get(), default_waits);
    assert_eq!(lane.operating.read().probe_ms, None);
    follow.abort();
}

/// hgl-ai#3897: also on a lane without a step pool, and for the next step that ends.
#[tokio::test(start_paused = true)]
async fn the_rules_document_changes_what_a_step_may_keep() {
    let recipe = "[[step]]\nname='compile'\nartifacts=['$HGL_AI_BUILD_DIR/tests.tar']\n\
         run='true'\n";
    let site = Site::with(recipe, |r| r.concurrency = 0).await;
    site.run(|ws, _, _, _| {
        fs::File::create(Path::new(&ws.build).join("tests.tar"))
            .unwrap()
            .set_len(2 << 20)
            .unwrap();
        Script::pass()
    });
    let rules = site.memory.connect("rules");
    let set = async |limit: Value| {
        let name = "doc.rules.rules";
        let value = json!({"builder":{"step_artifacts_mib":{"host-a":limit}}});
        match rules.doc_get(name).await.unwrap() {
            Some(d) => rules.doc_update(name, value, d.revision).await,
            None => rules.doc_create(name, value).await,
        }
        .unwrap();
    };
    let follow = site.worker.follow_resources(site.h.clone()).await;
    let mut rows = site
        .h
        .doc_watch("doc.builder.resources.host-a")
        .await
        .unwrap();
    let mut next = async || rows.next().await.unwrap().unwrap().value;
    let limit = |row: &Value| row["in_force"]["figures"]["step_artifacts_mib"].clone();
    let row = next().await;
    assert_eq!(
        (limit(&row), &row["in_force"]["pool_bytes"]),
        (json!(256), &Value::Null)
    );
    let lane = &site.worker.lane;
    // Prepared once: a running build follows the figure too.
    let job = lane
        .prepare(&site.ask(FIRST), &[], &Default::default())
        .unwrap();
    let compile = || {
        let s = lane
            .execute_job(&job, &Cancel::default(), &mut |_| {})
            .unwrap();
        s.steps.into_iter().find(|s| s.name == "compile").unwrap()
    };
    set(json!(1)).await;
    assert_eq!(limit(&next().await), 1);
    let step = compile();
    let log = fs::read_to_string(job.opts.log_dir.join("compile.log")).unwrap();
    assert_eq!(
        (step.status, step.exit),
        (crate::build::StepStatus::Fail, Some(0)),
        "{log}"
    );
    assert_eq!(
        step.reason.as_deref().unwrap(),
        "artifact left out: tests.tar (2M): a step keeps 1M of artifacts (step_artifacts_mib)"
    );
    assert!(step.first_attempt.is_none() && step.artifacts.is_empty());

    // A bad value keeps the last good one.
    set(json!("2")).await;
    let row = next().await;
    assert_eq!(limit(&row), 1);
    let why = row["refused"]["error"].as_str().unwrap();
    assert!(
        why.starts_with("step_artifacts_mib must be from 0 to "),
        "{why}"
    );

    set(json!(2)).await;
    assert_eq!(limit(&next().await), 2);
    let step = compile();
    assert_eq!(step.status, crate::build::StepStatus::Pass, "{step:?}");
    assert_eq!(step.artifacts, ["artifacts/compile/tests.tar"]);
    follow.abort();
}

/// The hub refuses a write of the row that shows the figures. The changes to the figures
/// count all the same, and the row is written again after the wait in force.
#[tokio::test(start_paused = true)]
async fn figures_change_while_the_row_that_shows_them_cannot_be_written() {
    const ROW: &str = "doc.builder.resources.host-a";
    let site = Site::with("[[step]]\nname='lint'\nrun='true'\n", |r| {
        r.step_pool_gib = Some(32);
        r.step_reserve_gib = Some(0);
    })
    .await;
    let clock = hgl_ai_kit::clock::ScriptedClock::at_epoch();
    let (armed, mut waits) = tokio::sync::mpsc::unbounded_channel();
    let memory = MemoryHub::new(Arc::new(Waits {
        clock: clock.clone(),
        armed,
    }));
    let h: Bus = Arc::new(memory.connect("builder"));
    let rules = memory.connect("rules");
    let set = async |builder: Value| {
        let name = "doc.rules.rules";
        let value = json!({"builder":builder});
        match rules.doc_get(name).await.unwrap() {
            Some(d) => rules.doc_update(name, value, d.revision).await,
            None => rules.doc_create(name, value).await,
        }
        .unwrap()
        .0
    };
    let pool = |row: &Value| row["in_force"]["figures"]["step_pool_gib"].clone();
    let follow = site.worker.follow_resources(h.clone()).await;
    let mut rows = h.doc_watch(ROW).await.unwrap();
    let mut next = async || rows.next().await.unwrap().unwrap().value;
    let mut armed = async || waits.recv().await.unwrap();
    let row = next().await;
    assert_eq!((pool(&row), &row["retry"]), (json!(32), &json!("30s")));

    memory.cut(ROW, 0);
    set(json!({"step_pool_gib":{"host-a":40}})).await;
    // Armed once the write has failed.
    assert_eq!(armed().await, chrono::Duration::seconds(30));
    let good = set(json!({"step_pool_gib":{"host-a":48}})).await;
    let row = next().await;
    assert_eq!(pool(&row), 48, "{row}");
    assert_eq!(row["in_force"]["rules_revision"], good);
    // A value for no host is no reset of this host's.
    let bad = set(json!({"step_pool_gib":40})).await;
    let row = next().await;
    assert_eq!(pool(&row), 48, "{row}");
    assert_eq!(row["refused"]["rules_revision"], bad, "{row}");

    let file = site.root.path().join("host.toml");
    fs::write(file, "[builder.waits]\nrules_retry = '1m'\n").unwrap();
    site.worker.lane.cfg.waits.reread();
    assert_eq!(next().await["retry"], "60s");
    memory.cut(ROW, 0);
    set(json!({})).await;
    assert_eq!(armed().await, chrono::Duration::seconds(60));
    clock.advance(chrono::Duration::seconds(60));
    let row = next().await;
    assert_eq!((pool(&row), &row["refused"]), (json!(32), &Value::Null));
    follow.abort();
}

/// hgl-ai#3311: the bucket of the rules is made again, so its revisions start again below
/// the one in force. The figures there count after one retry, and each later change.
#[tokio::test(start_paused = true)]
async fn figures_are_followed_into_a_rules_bucket_made_again() {
    let site = Site::with("[[step]]\nname='lint'\nrun='true'\n", |r| {
        r.step_pool_gib = Some(32);
        r.step_reserve_gib = Some(0);
    })
    .await;
    let clock = hgl_ai_kit::clock::ScriptedClock::at_epoch();
    let (armed, mut waits) = tokio::sync::mpsc::unbounded_channel();
    let memory = MemoryHub::new(Arc::new(Waits {
        clock: clock.clone(),
        armed,
    }));
    let h: Bus = Arc::new(memory.connect("builder"));
    let rules = memory.connect("rules");
    let name = "doc.rules.rules";
    let kept = |n: u32| json!({"builder":{"step_peaks_kept":{"host-a":n}}});
    let mut old = rules.doc_create(name, kept(60)).await.unwrap();
    for n in 61..80 {
        old = rules.doc_update(name, kept(n), old).await.unwrap();
    }
    let follow = site.worker.follow_resources(h.clone()).await;
    let mut rows = h.doc_watch("doc.builder.resources.host-a").await.unwrap();
    let mut next = async || {
        let row = rows.next().await.unwrap().unwrap().value;
        let now = &row["in_force"];
        let kept = now["figures"]["step_peaks_kept"].as_u64();
        (kept.unwrap(), now["rules_revision"].as_u64())
    };
    assert_eq!(next().await, (79, Some(old.0)));

    memory.remake_stream("KV_doc_rules");
    let new = rules.doc_create(name, kept(200)).await.unwrap();
    assert!(new < old);
    let retry = waits.recv().await.unwrap();
    assert_eq!(retry, chrono::Duration::seconds(30));
    clock.advance(retry);
    assert_eq!(next().await, (200, Some(new.0)));
    let later = rules.doc_update(name, kept(300), new).await.unwrap();
    assert_eq!(next().await, (300, Some(later.0)));
    follow.abort();
}

#[tokio::test(start_paused = true)]
async fn a_kept_writer_only_blocks_its_own_pool_checkout() {
    let site = Site::new("").await;
    let lane = &site.worker.lane;
    let first = crate::lane::FIRST_POOL_TREE;
    let second = format!("host-a=demo={}", first + 1);
    let kept = site.root.path().canonicalize().unwrap();
    let dir = kept.join("busy");
    fs::create_dir(&dir).unwrap();
    *site.script.kept_dir.lock().unwrap() = Some(dir.to_str().unwrap().into());
    site.script
        .kept
        .store(true, std::sync::atomic::Ordering::Relaxed);
    {
        let mut tree = site.script.tree.lock().unwrap();
        tree.checkout["key"] = second.clone().into();
        tree.list = Some(json!([
            {"host":"host-a","key":format!("host-a=demo={first}"),"path":dir,
             "user":{"kind":"build","build":FIRST}},
            {"host":"host-a","key":second,"path":tree.checkout["dir"]}
        ]));
    }
    let row = landed_artifact(SECOND, "two", 1);
    let cancel = Cancel::default();
    // An unknown writer still fences even the second directory.
    let scoped = site.script.kept_dir.lock().unwrap().take();
    assert!(lane.take(&row, &cancel).is_err());
    *site.script.kept_dir.lock().unwrap() = scoped;
    let (_, taken) = lane.take(&row, &cancel).unwrap();
    assert_eq!(taken, second);
    assert!(lane.free(&taken, SECOND).unwrap());
    let tree = site.script.tree.lock().unwrap();
    assert_eq!(tree.makes.len(), 1);
    assert_eq!(tree.makes[0]["task"]["issue"], first + 1);
}

fn landed_artifact(id: &str, unit: &str, seq: u64) -> Value {
    let mut r = record(id, "queued");
    r["purpose"] = "artifact".into();
    r["unit"] = unit.into();
    r["landing"] = 12.into();
    r["landing_seq"] = seq.into();
    r["head"] = HEAD.into();
    r
}

#[tokio::test(start_paused = true)]
async fn landed_units_run_together_and_a_later_unit_waits_for_activation() {
    let site = Site::with("", |r| r.slots = Some(3)).await;
    let (worker, h) = (&site.worker, site.h.as_ref());
    let cancel = Cancel::default();
    let slots = &worker.slots;
    let one = landed_artifact(FIRST, "one", 1);
    let running = slots.for_build(&one, &cancel).await.unwrap();
    let two = landed_artifact(SECOND, "two", 1);
    let other = slots.for_build(&two, &cancel).await.unwrap();
    let next = landed_artifact(THIRD, "one", 2);
    h.doc_create(&key(THIRD), next).await.unwrap();
    let mut d = get(h, THIRD).await.unwrap();
    let mut waits = Box::pin(worker.claim(h, &mut d, &cancel));
    assert!(waits.as_mut().now_or_never().is_none());
    assert_eq!(
        site.saved(THIRD).await["reason"],
        format!(
            "waits for build {FIRST} of the same unit (queue order: artifact) (first by age at 20261218T173500Z)"
        )
    );
    assert_eq!(slots.available_permits(), 1);

    // No waiting or running landing holds main. Earlier turns still proceed.
    let refresh = slots.try_activation().unwrap();
    drop(running);
    let _held = waits.await.unwrap().unwrap();
    drop(other);
    let later = landed_artifact(SECOND, "two", 3);
    h.doc_create(&key(SECOND), later).await.unwrap();
    let mut later = get(h, SECOND).await.unwrap();
    let mut waits = Box::pin(worker.claim(h, &mut later, &cancel));
    assert!(waits.as_mut().now_or_never().is_none());
    assert_eq!(
        site.saved(SECOND).await["reason"],
        "waits for recipe activation on host-a"
    );
    assert_eq!(slots.available_permits(), 2);
    drop(refresh);
    assert!(waits.await.unwrap().is_some());
}

#[tokio::test(start_paused = true)]
async fn a_newer_landing_during_a_slot_wait_ends_the_old_build_before_checkout() {
    let site = Site::new("").await;
    let (worker, h) = (&site.worker, site.h.as_ref());
    let old = landed_artifact(SECOND, "one", 7);
    h.doc_create(&key(SECOND), old.clone()).await.unwrap();
    let mut d = get(h, SECOND).await.unwrap();
    let busy = worker.slots.acquire().await.unwrap();
    let cancel = Cancel::default();
    let mut waits = Box::pin(worker.claim(h, &mut d, &cancel));
    assert!(waits.as_mut().now_or_never().is_none());
    let mut new = landed_artifact(FIRST, "one", 8);
    new["landing"] = 3.into();
    new["head"] = "c".repeat(40).into();
    for field in ["repo", "unit", "platform", "arch", "purpose", "status"] {
        let mut different = new.clone();
        different[field] = "not-run".into();
        assert_eq!(landing::newer(&old, [&different].into_iter()), None);
    }
    assert_eq!(landing::newer(&new, [&old].into_iter()), None);
    let mut retry = old.clone();
    retry["retry_of"] = THIRD.into();
    assert_eq!(landing::newer(&retry, [&new].into_iter()), None);
    h.doc_create(&key(FIRST), new).await.unwrap();
    drop(busy);
    assert!(waits.await.unwrap().is_none());
    let saved = site.saved(SECOND).await;
    assert_eq!(saved["status"], "not-run");
    assert_eq!(saved["superseded_by"], FIRST);
    assert_eq!(saved["published"], true);
    assert!(saved["queue_position"].is_null());
    assert!(saved["reason"].as_str().unwrap().contains(FIRST));
    assert!(site.script.tree.lock().unwrap().makes.is_empty());
    assert_eq!(worker.slots.available_permits(), 1);
    had_place(h, "host-a", "demo", 12).await;
    let end = ended_with(h, 9, json!([SECOND])).await;
    worker.record_landing(h, "demo", 12, end).await.unwrap();
    assert_eq!(site.script.tree.lock().unwrap().removed, ["host-a=demo=12"]);
}

/// hgl-ai#6654: tree tells the opening once, as it gives the checkout.
#[tokio::test(start_paused = true)]
async fn a_build_keeps_the_opening_of_its_place_and_the_end_removes_that_one() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let sound = "[[step]]\nname='lint'\nrun='true'\n";
    // Also where the checkout is good for nothing.
    let broken = "[[step]]\nname='lint'\n";
    for (recipe, lost) in [
        (sound, false),
        (sound, true),
        (broken, false),
        (broken, true),
    ] {
        let mut site = Site::new(recipe).await;
        site.script.tree.lock().unwrap().checkout["opening"] = "first".into();
        let fenced = Arc::new(AtomicBool::new(false));
        let (lane, seen) = (site.worker.lane.clone(), fenced.clone());
        *site.script.make.lock().unwrap() = Some(Box::new(move || {
            seen.store(lane.is_fenced(PLACE), SeqCst);
        }));
        // The hub takes the first write that has the opening, and its answer is lost.
        let left = AtomicBool::new(lost);
        let h = faulty::Faulty::picked(&site.h, move |call, name, value| {
            let opening = call == "put" && name == key(FIRST) && !value["openings"].is_null();
            match opening && left.swap(false, SeqCst) {
                true => faulty::Fault::Lost,
                false => faulty::Fault::No,
            }
        });
        let ask = site.ask(FIRST);
        site.worker.submit(h, ask).await.unwrap();
        let row = site.ended_after_tries(FIRST).await;
        assert_eq!(row["status"] == "pass", recipe == sound, "{lost}: {row}");
        assert_ne!(row["reason"], "builder restarted", "{lost}: {row}");
        assert!(fenced.load(SeqCst));
        assert!(!site.worker.lane.is_fenced(PLACE));
        site.worker.drained().await;
        let h = site.h.as_ref();
        let evt = h.stream_state("evt.coordinator.decision").await.unwrap();
        let had = site.saved(FIRST).await["openings"]["host-a"].clone();
        assert_eq!(had["id"], "first", "{lost}");
        assert_eq!(had["evt"], json!(evt.created));
        assert!(had["seen"].as_u64().unwrap() <= evt.last);

        site.clock.advance(chrono::Duration::seconds(2));
        let at = (&site.memory, h);
        let end = decided(at, "landed", ("hgl-ai", 12), evt.last + 1).await;
        let place = crate::lane::scripted::Place {
            opening: Some("first".into()),
            ..Default::default()
        };
        site.script.tree.lock().unwrap().place = Some(place);
        site.worker.handle(site.h.clone(), &end).await.unwrap();
        let part = json!({"builds":[],"landed_seq":evt.last + 1,"landed_evt":evt.created});
        let landed = site.worker.record_landing(h, "hgl-ai", 12, part);
        landed.await.unwrap();
        assert_eq!(site.script.tree.lock().unwrap().removed, [PLACE]);
        assert_eq!(site.saved(FIRST).await["gone"], true);
    }
}

/// hgl-ai#3465: the kit fences the hub of an unskipped landing once its handler returns,
/// and the build that the handler queued is claimed only after that.
#[tokio::test(start_paused = true)]
async fn an_unskipped_landing_builds_once_when_its_claim_comes_after_the_handler() {
    for per_host in [false, true] {
        let mut site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
        if per_host {
            site.memory.unit("builder", "builder", true);
            site.h = Arc::new(site.memory.connect("builder.host-a"));
        }
        let root = site.root.path();
        let landed = HEAD;
        let first_tree = crate::lane::FIRST_POOL_TREE;
        let checkout = format!("host-a=hgl-ai={}", first_tree + 1);
        {
            let mut tree = site.script.tree.lock().unwrap();
            tree.busy = 1;
            tree.checkout["key"] = checkout.clone().into();
        }
        // Of all waits, only that for a claim that failed has this length.
        let waits = "[builder.waits]\nowner_retry = '7m'\n";
        fs::write(root.join("host.toml"), waits).unwrap();
        site.worker.lane.cfg.waits.reread();

        let mut event: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/lander/evt.lander.landed.v1.examples/ok/by-rules.json"
        ))
        .unwrap();
        let platform = site.worker.lane.platform();
        event["body"]["merge"]["resulting_main"] = landed.into();
        event["body"]["units"] = json!([{"unit":"demo","platforms":[platform]}]);
        let bytes = serde_json::to_vec(&event).unwrap();
        let landed = Message::decode(&bytes, hgl_ai_kit::Place::new("EVT", 1)).unwrap();
        let id = next_id(&landed, &format!("demo-{platform}"));
        let name = key(&id);

        // Hold the job's read on the worker's own connection. The handler can
        // read the same key while projecting a claim, even before it is queued.
        let (started, claim) = oneshot::channel();
        let started = Mutex::new(Some(started));
        let memory = site.memory.clone();
        let build = name.clone();
        let own = Faulty::picked(&site.h, move |call, key, _| {
            if call == "get"
                && key == build
                && let Some(tx) = started.lock().unwrap().take()
            {
                let _ = tx.send(memory.gate(&format!("get:{key}")));
            }
            Fault::No
        });
        let ownership = site.worker.start(own).await.unwrap();
        site.worker.slots.first_look().await;
        let examples = hosts::examples::Examples::new();
        let contracts = Contracts::open(&examples.roots()).unwrap();
        let mut service = Builder::service(site.h.clone())
            .start(Builder::new(contracts, site.worker.clone()))
            .await
            .unwrap();
        site.worker.admit();
        if per_host {
            let alive = "doc.builder.sign.host-a";
            let mut signs = site.h.doc_watch(alive).await.unwrap();
            signs.next().await.unwrap().unwrap();
        }

        // The first write of the landing fails, so the event is stuck and then skipped.
        let first = if per_host {
            format!("doc.builder.artifact-owner.{id}")
        } else {
            name.clone()
        };
        site.memory.cut(&first, 0);
        site.memory.inject("evt.lander.landed", bytes);
        service.wait(|s| s.stuck.is_some()).await;
        site.memory.only("req.builder.override", &["operator"]);
        let operator = site.memory.connect("operator");
        let until = operator.clock().now() + chrono::Duration::minutes(5);
        let ask = |way: &str| {
            let body = json!({"way":way,"item":{"id":event["env"]["id"]},"reason":"a test"});
            let draft = Draft::new("req.builder.override", body).v(2).id(way);
            operator.request(draft, until)
        };
        let answered = |answer: hgl_ai_kit::hub::Result<hgl_ai_kit::Answer>| {
            let hgl_ai_kit::Answer::Reply(reply) = answer.unwrap() else {
                panic!("no reply")
            };
            assert_eq!(reply.body["state"], "done", "{}", reply.body);
        };
        answered(ask("skip").await);
        assert!(site.h.doc_get(&name).await.unwrap().is_none());

        answered(ask("unskip").await);
        {
            let failed = async { while site.armed.recv().await.unwrap() != RETRY {} };
            tokio::pin!(failed);
            let claim = tokio::select! {
                gate = claim => gate.unwrap(),
                () = site.worker.drained() => panic!("no job claimed {name} after unskip"),
                () = &mut failed => panic!("claim retried before reading {name}"),
            };
            claim.reached().await;
            assert!(site.memory.stored().iter().all(|s| s.subject != BUILT));
            claim.open();
            tokio::select! {
                () = site.worker.drained() => {}
                () = &mut failed => panic!("the claim failed on the hub of the handler"),
            }
        }
        let row = site.saved(&id).await;
        assert_eq!(row["status"], "pass", "{row}");
        assert_eq!(row["published"], true, "{row}");
        {
            let tree = site.script.tree.lock().unwrap();
            assert_eq!(tree.makes.len(), 2);
            for (make, issue) in tree.makes.iter().zip([first_tree, first_tree + 1]) {
                assert_eq!(make["task"], json!({"repo":"hgl-ai","issue":issue}));
                assert_eq!(make["at"], HEAD);
                assert_eq!(make["user"]["build"], id);
            }
            assert!(tree.events.iter().any(|e| e["key"] == checkout));
        }
        let sent = site.memory.stored();
        assert_eq!(sent.iter().filter(|s| s.subject == BUILT).count(), 1);
        service.stop().await.unwrap();
        ownership.abort();
    }
}

crate::integration_items! {
    #[cfg(feature = "integration")]
    #[path = "../../../integration/commands.rs"]
    mod commands;
}

#[tokio::test(start_paused = true)]
async fn the_lane_passes_the_checks_proof_base_only_to_proof_compile() {
    use crate::unit::HOME;

    const STAGED: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    const BRANCH_POINT: &str = "ffffffffffffffffffffffffffffffffffffffff";
    const VAR: &str = "HGL_AI_CHECKS_PROOF_BASE";
    for (purpose, base, expected) in [
        ("gate", Some(STAGED), STAGED),
        ("ready", None, BRANCH_POINT),
        ("artifact", None, ""),
    ] {
        let site = Site::with_unit(
            "checks",
            "[[step]]\nname='compile'\nrun='sh pack.sh'\n",
            Some(BRANCH_POINT),
            |_| {},
        )
        .await;
        if purpose == "artifact" {
            site.script.tree.lock().unwrap().checkout["key"] =
                format!("host-a={HOME}={}", crate::lane::FIRST_POOL_TREE).into();
        }
        let record = json!({
            "id": FIRST, "repo": HOME, "unit": "checks", "head": HEAD, "base": base,
            "purpose": purpose, "issue": 12,
            "asked": {"request": {
                "env": {"about": {"issue": 12}},
                "body": {"repo": HOME, "unit": "checks", "head": HEAD,
                         "purpose": purpose, "issue": 12}
            }}
        });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let observed = seen.clone();
        site.run(move |_, step, _, _| {
            assert_eq!(step.name, "compile");
            let values: Vec<_> = step
                .env
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case(VAR))
                .map(|(_, value)| value.clone())
                .collect();
            observed.lock().unwrap().push(values);
            Script::pass()
        });

        let lane = &site.worker.lane;
        let cancel = Cancel::default();
        let prepared = lane.prepare(&record, &[], &cancel).unwrap();
        let result = lane.execute_job(&prepared, &cancel, &mut |_| {}).unwrap();
        assert_eq!(
            result.status,
            BuildStatus::Pass,
            "{purpose}: {:?}",
            result.steps
        );
        assert_eq!(
            *seen.lock().unwrap(),
            [vec![expected.to_owned()]],
            "{purpose}"
        );
    }
}

async fn run_fixed_main(recipe: &str) -> (Site, Value, Value, String) {
    use crate::unit::HOME;
    let site = Site::new(recipe).await;
    let unit = "demo";
    let tests = site
        .root
        .path()
        .join("task/src")
        .join(crate::unit::path(unit, "tests.toml"));
    let original =
        format!("repo='{HOME}'\nunit='{unit}'\n[[step]]\nname='suite'\nrun='test'\non=['main']\n");
    fs::write(&tests, &original).unwrap();
    let changed = original.replace("run='test'", "run='other'");
    site.run(move |_, _, _, _| {
        fs::write(&tests, &changed).unwrap();
        Script::pass()
    });
    let body = json!({"repo":HOME,"unit":unit,"purpose":"main","id":FIRST,"batch":"batch","head":HEAD,"platform":site.worker.lane.exec.platform(),"arch":site.worker.lane.arch});
    let asked = json!({"request":{"body":body,"env":{"kind":"req.builder.run","v":4,"id":"fixed","sender":"operator","reply":"_INBOX.operator.fixed","time":"20261218T163500Z","until":"20261218T164000Z"}}});
    let mut row = site.worker.initial(site.h.as_ref(), FIRST, asked);
    row["batch"] = "batch".into();
    row["ask"] = "fixed".into();
    row["main_head"] = crate::lane::scripted::MAIN.into();
    site.worker
        .submit(site.h.clone(), row.clone())
        .await
        .unwrap();
    let result = site.ended(FIRST).await;
    site.worker.drained().await;
    assert_eq!(
        result["total_steps"],
        result["steps"].as_array().unwrap().len()
    );
    (site, row, result, original)
}

#[tokio::test(start_paused = true)]
async fn fixed_main_archive_cannot_replace_a_dependency_blocked_pack() {
    let (_, _, result, _) = run_fixed_main(
        r#"
[[step]]
name="prepare"
on=["nightly"]
run="true"
[[step]]
name="pack"
on=["main"]
needs=["step:prepare"]
run="true"
"#,
    )
    .await;
    assert_eq!(result["status"], "fail", "{result}");
    assert!(result.get("handoff").is_none());
    let pack = &result["steps"][1];
    assert_eq!(pack["name"], "pack");
    assert_eq!(pack["status"], "skipped");
    assert_eq!(pack["reason"], "needs step prepare, which did not pass");
}

async fn main_fixture(recipe: &str) -> Value {
    let (site, mut row, result, original) = run_fixed_main(recipe).await;
    assert_eq!(result["status"], "pass", "{result}");
    assert_eq!(result["checkout_sha"], HEAD);
    assert_eq!(
        result["handoff"]["test_plan"],
        json!([{"name":"suite","status":"planned"}])
    );
    let steps = result["steps"].as_array().unwrap();
    let archive = steps.last().unwrap();
    let runs = steps.iter().filter(|step| step["status"] == "pass").count();
    let writes = site.memory.writes();
    let packing = writes
        .iter()
        .find(|w| {
            w.name == key(FIRST)
                && w.value["status"] == "running"
                && w.value["steps"].as_array().is_some_and(|rows| {
                    rows.iter()
                        .any(|s| s["name"] == archive["name"] && s["status"] == "running")
                })
        })
        .expect("missing archive progress");
    assert_eq!(packing.value["total_steps"], runs, "{}", packing.value);
    assert_eq!(archive["status"], "pass");
    let starts: Vec<_> = site
        .memory
        .stored()
        .into_iter()
        .filter(|event| event.subject == "evt.builder.progress")
        .map(|event| event.decode().unwrap().body)
        .filter(|body| body["fields"][1]["name"] == "step")
        .map(|body| body["fields"][1]["value"].clone())
        .collect();
    assert_eq!(starts.last(), Some(&archive["name"]), "{starts:?}");
    if archive["name"] != "pack" {
        assert!(!starts.contains(&json!("pack")));
    }
    assert!(
        archive["artifacts"]
            .as_array()
            .unwrap()
            .contains(&json!("artifacts/pack/tests.toml"))
    );
    let packed = site
        .worker
        .lane
        .cfg
        .root
        .join("artifacts")
        .join(FIRST)
        .join("pack/tests.toml");
    assert_eq!(fs::read_to_string(packed).unwrap(), original);
    let examples = crate::examples::Examples::new();
    let mut contracts = Contracts::open(&examples.roots()).unwrap();
    assert_eq!(
        contracts.check("doc.builder.build.v5", &result),
        Vec::<String>::new(),
        "{result}"
    );
    site.worker
        .submit(site.h.clone(), row.clone())
        .await
        .unwrap();
    assert_eq!(site.saved(FIRST).await["handoff"], result["handoff"]);
    row["asked"]["request"]["body"]["batch"] = "other".into();
    assert!(site.worker.submit(site.h.clone(), row).await.is_err());
    result
}

#[tokio::test(start_paused = true)]
async fn fixed_main_builds_the_requested_commit_and_reserves_one_test_plan() {
    let result = main_fixture(
        r#"
[[left_out]]
what="package"
package="skip"
by="review"
on="2026-12-01"
why="not shipped"
[[step]]
name="compile"
run="true"
on=["main"]
[[step]]
name="other"
run="false"
on=["nightly"]
[[step]]
name="omitted"
package="skip"
run="false"
[[step]]
name="pack"
platforms=["windows"]
run="false"
"#,
    )
    .await;
    assert_eq!(result["steps"][0]["status"], "pass");
    for index in 1..=3 {
        assert_eq!(result["steps"][index]["status"], "skipped");
        assert!(result["steps"][index]["reason"].is_string());
    }
    assert_eq!(result["steps"][3]["name"], "pack");
    assert_eq!(result["steps"][4]["name"], "test-archive");
}

#[tokio::test(start_paused = true)]
async fn fixed_main_packs_scripts_when_every_command_is_excluded() {
    for (name, filter, archive) in [
        ("build", "platforms=['windows']", "pack"),
        ("build", "on=['nightly']", "pack"),
        ("pack", "on=['nightly']", "test-archive"),
    ] {
        let result = main_fixture(&format!("[[step]]\nname='{name}'\nrun='false'\n{filter}")).await;
        assert_eq!(result["steps"][0]["status"], "skipped");
        assert_eq!(result["steps"][1]["name"], archive);
    }
}

/// hgl-ai#7851: a person reads it in the record. No other build has it, and no event.
#[tokio::test(start_paused = true)]
async fn only_the_record_of_an_artifact_names_the_kit_of_its_landed_commit() {
    use crate::unit::HOME;

    for purpose in ["ready", "artifact"] {
        let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
        let mut ask = site.ask(FIRST);
        if purpose == "artifact" {
            site.script.tree.lock().unwrap().checkout["key"] =
                format!("host-a={HOME}={}", crate::lane::FIRST_POOL_TREE).into();
            let body = json!({"id":FIRST,"repo":HOME,"unit":"demo","head":HEAD,
                "purpose":purpose,"platform":"linux","arch":site.worker.lane.arch});
            let asked = json!({"event":{"body":body}});
            ask = site.worker.initial(site.h.as_ref(), FIRST, asked);
        }
        site.worker.submit(site.h.clone(), ask).await.unwrap();
        let row = site.ended(FIRST).await;
        site.worker.drained().await;
        assert_eq!(row["status"], "pass", "{row}");
        let kit = json!({"commit":crate::lane::scripted::MAIN,"time":"20261216T093012Z"});
        let expected = if purpose == "artifact" {
            kit
        } else {
            Value::Null
        };
        assert_eq!(row["kit"], expected, "{row}");
        let errors = Contracts::built()
            .unwrap()
            .check_value("doc.builder.build.v2", &row);
        assert!(errors.iter().all(|e| !e.contains("kit")), "{errors:?}");
        let sent = site.memory.stored();
        let built = sent.iter().find(|s| s.subject == BUILT).unwrap();
        assert!(built.decode().unwrap().body["kit"].is_null());
    }
}

/// hgl-ai#8688: `[builder].judge_repository` selects which repository receives generated
/// checks, checks proof base, landed checks, train merge proof and reviewed first-unit plans.
#[tokio::test(start_paused = true)]
async fn judge_repository_configuration_drives_checks_plans_and_train_merges() {
    use crate::lane::scripted::{MAIN, RESTAGED_TIP, Train};
    use crate::unit::HOME;

    // Validation refuses invalid repository names and matches exact case.
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    for bad in ["", "a/b", "../demo", "demo repo"] {
        let mut cfg: crate::lane::Settings = serde_json::from_value(json!({
            "host":"host-a","root":dir.join("bad"),"tree":"unused","checks":"unused",
            "toolchain":"fixture","judge_repository":bad
        }))
        .unwrap();
        cfg.script = Some(Arc::new(Script::default()));
        let err = Lane::new(cfg).await.err().unwrap().to_string();
        assert!(err.contains("invalid judge_repository"), "{bad}: {err}");
    }

    // Configure a second repository ("second") as judge_repository.
    const COMPILE: &str = "[[step]]\nname='compile'\nrun='sh pack.sh'\n";

    // 1. Exact matching, generated checks, checks proof base and ready_key policy.
    for (repo, expect_judge) in [("second", true), ("Second", false), (HOME, false)] {
        let site = Site::with_repo(repo, "checks", COMPILE, None, Some("second"), |_| {}).await;
        let worker = &site.worker;
        assert_eq!(worker.lane.cfg.is_judge(repo), expect_judge);
        assert_eq!(
            worker.lane.installed_checks(repo).unwrap().is_some(),
            expect_judge
        );

        let base = "e".repeat(40);
        let record = json!({
            "id": FIRST, "repo": repo, "unit": "checks", "head": HEAD, "base": base,
            "purpose": "gate", "issue": 12,
            "asked": {"request": {
                "env": {"about": {"issue": 12}},
                "body": {"repo": repo, "unit": "checks", "head": HEAD,
                         "purpose": "gate", "issue": 12}
            }}
        });
        let job = worker
            .lane
            .prepare(&record, &[], &Cancel::default())
            .unwrap();
        let names: Vec<_> = job.recipe.steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(job.opts.judge, expect_judge, "{repo}");
        assert_eq!(job.opts.main.is_some(), expect_judge, "{repo}");
        assert_eq!(
            names.iter().any(|n| n.starts_with("checks-")),
            expect_judge,
            "{repo}: {names:?}"
        );
        if expect_judge {
            assert_eq!(
                names,
                [
                    "checks-change",
                    "checks-contracts",
                    "checks-units",
                    "checks-literals",
                    "compile"
                ]
            );
        } else {
            assert_eq!(names, ["compile"]);
        }
        assert_eq!(
            crate::driver::checks_proof_base(&job.recipe, &job.ws, &job.opts, job.meta.builder_job),
            Ok(expect_judge.then_some(base.as_str())),
            "{repo}"
        );
        assert!(worker.lane.free_owned(FIRST).unwrap());

        // Reviewed first-unit plans apply only to the configured judge repository.
        let src = job.ws.src.as_str();
        assert_eq!(
            worker
                .lane
                .planned_by_main(src, repo, "brand-new", MAIN)
                .unwrap(),
            expect_judge,
            "planned_by_main for {repo}"
        );

        // Ready key separates full repository policy for judge vs non-judge.
        let full_repo = json!({"repo":repo,"unit":crate::unit::REPOSITORY,"head":HEAD,"full":true});
        let partial_repo = json!({"repo":repo,"unit":crate::unit::REPOSITORY,"head":HEAD});
        let key_with_judge = worker
            .lane
            .ready_key(&full_repo, MAIN, &Value::Null)
            .unwrap();
        let unjudged = Site::with_repo(repo, "checks", COMPILE, None, None, |_| {}).await;
        let key_without_judge = unjudged
            .worker
            .lane
            .ready_key(&full_repo, MAIN, &Value::Null)
            .unwrap();
        assert_eq!(key_with_judge != key_without_judge, expect_judge, "{repo}");
        assert_eq!(
            worker.lane.ready_key(&partial_repo, MAIN, &Value::Null),
            unjudged
                .worker
                .lane
                .ready_key(&partial_repo, MAIN, &Value::Null)
        );
    }

    // 2. Worker::landed_checks selects landed units/checks artifacts from judge_repository only.
    let site = Site::with_repo("second", "demo", COMPILE, None, Some("second"), |_| {}).await;
    let worker = &site.worker;
    for (id, repo) in [(FIRST, "second"), (SECOND, HOME)] {
        let bin = worker
            .lane
            .cfg
            .root
            .join("artifacts")
            .join(id)
            .join("pack/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("hgl-ai-checks"), "bin").unwrap();
        assert_eq!(
            worker
                .lane
                .landed_checks(&json!({"repo":repo,"unit":"checks","version":MAIN}), id)
                .is_some(),
            repo == "second"
        );
    }
    let rows = [
        json!({"id":FIRST,"repo":"second","unit":"checks","purpose":"artifact","status":"pass",
            "host":"host-a","platform":"linux","arch":worker.lane.arch,"version":MAIN}),
        json!({"id":SECOND,"repo":HOME,"unit":"checks","purpose":"artifact","status":"pass",
            "host":"host-a","platform":"linux","arch":worker.lane.arch,"version":MAIN}),
    ];
    let found = worker.landed_checks(rows.iter());
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].build, FIRST);

    // 3. Train merge proof passes the configured judge repository to merge_trees.
    let site = Site::with_repo("second", "demo", COMPILE, None, Some("second"), |_| {}).await;
    *site.script.train.lock().unwrap() = Train::Staged(12);
    let record = json!({
        "id": FIRST, "repo": "second", "unit": "demo", "head": RESTAGED_TIP, "base": MAIN,
        "purpose": "gate", "issue": 12,
        "asked": {"request": {
            "env": {"about": {"repo": "second", "pr": 12, "issue": 12}},
            "body": {"repo": "second", "unit": "demo", "head": RESTAGED_TIP, "base": MAIN,
                     "purpose": "gate", "issue": 12, "full": true}
        }}
    });
    let _job = site
        .worker
        .lane
        .prepare(&record, &[], &Cancel::default())
        .unwrap();
    assert_eq!(*site.script.merge_repos.lock().unwrap(), ["second"]);
    assert!(site.worker.lane.free_owned(FIRST).unwrap());
}

/// hgl-ai#8782: built-in `checks-units` compares against the prepared base rather than
/// a moving `origin/main`, and pre-fix judged Ready keys do not answer a gate.
#[tokio::test(start_paused = true)]
async fn built_in_checks_units_uses_prepared_base_and_invalidates_unbased_ready_keys() {
    use crate::lane::scripted::MAIN;
    use crate::unit::HOME;
    use sha2::{Digest, Sha256};

    const STAGED: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    const MOVED: &str = "1111111111111111111111111111111111111111";
    const COMPILE: &str = "[[step]]\nname='compile'\nrun='cargo test --no-run --message-format=json'\nparser='cargo'\n";

    for (purpose, base, compile_only, expected_base) in [
        ("ready", Some(STAGED), false, STAGED),
        ("ready", None, false, MAIN),
        ("gate", Some(STAGED), false, STAGED),
        ("gate", Some(STAGED), true, STAGED),
        ("artifact", None, false, HEAD),
    ] {
        let site = Site::with_unit("demo", COMPILE, None, |_| {}).await;
        if purpose == "artifact" {
            site.script.tree.lock().unwrap().checkout["key"] =
                format!("host-a={HOME}={}", crate::lane::FIRST_POOL_TREE).into();
        }
        let mut body = json!({
            "repo": HOME, "unit": "demo", "head": HEAD, "purpose": purpose, "issue": 12
        });
        if let Some(base) = base {
            body["base"] = base.into();
        }
        if compile_only {
            body["compile_only"] = json!({"quick_steps": ["checks-units"]});
        }
        let mut record = json!({
            "id": FIRST, "repo": HOME, "unit": "demo", "head": HEAD,
            "purpose": purpose, "issue": 12,
            "asked": {"request": {
                "env": {"about": {"issue": 12}},
                "body": body
            }}
        });
        if let Some(base) = base {
            if purpose == "ready" {
                record["ready_main"] = base.into();
            } else {
                record["base"] = base.into();
            }
        }
        let prepared = site
            .worker
            .lane
            .prepare(&record, &[], &Cancel::default())
            .unwrap();
        // Another task advances origin/main after preparation; the prepared command stays pinned.
        *site.script.main.lock().unwrap() = Some(MOVED);
        let units = prepared
            .recipe
            .steps
            .iter()
            .find(|s| s.name == "checks-units")
            .expect("checks-units step");
        assert_eq!(
            units.run_for(site.worker.lane.exec.platform()),
            Some(format!("\"$HGL_AI_CHECKS\" units --base {expected_base}").as_str()),
            "{purpose} base={base:?} compile_only={compile_only}"
        );
        assert!(site.worker.lane.free_owned(FIRST).unwrap());
    }

    // A Ready pass recorded before checks-units took --base must not answer a gate.
    let site = Site::with_unit("demo", COMPILE, None, |_| {}).await;
    let lane = &site.worker.lane;
    let installed = lane.installed_checks(HOME).unwrap();
    let checks = lane.checks_choice(installed.as_ref(), &[]);
    assert!(!checks.is_null());
    let ready = json!({"repo": HOME, "unit": "demo", "head": HEAD, "purpose": "ready"});
    let input = lane.ready_input(&ready, MAIN, &checks).unwrap();
    let pre_fix = hex::encode(Sha256::digest(json!(["ready.v7", input]).to_string()));
    let current = lane.ready_key(&ready, MAIN, &checks).unwrap();
    assert_ne!(pre_fix, current);

    std::fs::create_dir_all(lane.cfg.root.join("artifacts").join(FIRST)).unwrap();
    let mut gate = record(SECOND, "running");
    gate["repo"] = HOME.into();
    gate["purpose"] = "gate".into();
    gate["head"] = HEAD.into();
    gate["base"] = MAIN.into();
    gate["asked"] = json!({"request":{"body":{
        "repo": HOME, "unit": "demo", "head": HEAD, "base": MAIN, "purpose": "gate"
    }}});
    let name = key(FIRST);
    for (stored, answers) in [(pre_fix, false), (current, true)] {
        let mut proof = record(FIRST, "pass");
        proof["repo"] = HOME.into();
        proof["head"] = HEAD.into();
        proof["ready_key"] = stored.into();
        owner::replace(site.h.as_ref(), &name, proof).await.unwrap();
        let answer = site
            .worker
            .ready_gate(site.h.as_ref(), &gate)
            .await
            .unwrap();
        assert_eq!(answer.is_some(), answers);
    }
}

/// hgl-ai#8916, hgl-ai#8918: a build keeps failed-attempt artifacts (`@first/`) in the
/// pack, writes `artifacts/@artifacts.txt`, bounds `steps[].artifacts` and `first_attempt`
/// in hub records/events/notes according to `step_artifacts_listed`, serves `@artifacts.txt`
/// and past-the-cut paths (including `@first/`), verifies packs via `@artifacts.txt`, and
/// drops `artifacts_total` when pruning area build records.
#[tokio::test(start_paused = true)]
async fn pack_keeps_failed_attempt_writes_inventory_and_bounds_hub_records() {
    let recipe = "[[step]]\nname='check'\nartifacts=['out/*']\nrun='true'\n";
    let site = Site::with(recipe, |cfg| cfg.step_artifacts_listed = Some(5)).await;
    site.run(|ws, step, _, _| {
        let dir = Path::new(&ws.src).join(&step.cwd).join("out");
        let retry = dir.exists();
        fs::create_dir_all(&dir).unwrap();
        for i in 0..12 {
            let tag = if retry { "retry" } else { "first" };
            fs::write(dir.join(format!("f{i:02}.txt")), format!("{tag}-{i}")).unwrap();
        }
        StepRun {
            exit: Some(i32::from(!retry)),
            ..Script::pass()
        }
    });
    site.submit(FIRST).await;
    let row = site.ended(FIRST).await;
    assert_eq!(row["status"], "pass", "{row}");

    // Hub record has bounded lists (5) and true totals (12) on both retry and failed attempt.
    let check = row["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "check")
        .unwrap();
    assert_eq!(check["artifacts"].as_array().unwrap().len(), 5);
    assert_eq!(check["artifacts_total"], 12);
    assert_eq!(
        check["first_attempt"]["artifacts"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert_eq!(check["first_attempt"]["artifacts_total"], 12);

    // Published evt.builder.built carries the same bounded step lists.
    site.worker.drained().await;
    let built = site
        .memory
        .stored()
        .into_iter()
        .map(|m| m.decode().unwrap())
        .find(|m| m.env.kind == BUILT)
        .unwrap();
    let built_check = built.body["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "check")
        .unwrap();
    assert_eq!(built_check["artifacts"].as_array().unwrap().len(), 5);
    assert_eq!(built_check["artifacts_total"], 12);

    // Complete inventory file on disk lists retry, @first, and pack/tests.toml.
    let inv_path = site
        .worker
        .lane
        .cfg
        .root
        .join("artifacts")
        .join(FIRST)
        .join("@artifacts.txt");
    let inv_text = fs::read_to_string(&inv_path).unwrap();
    let lines: BTreeSet<&str> = inv_text.lines().collect();
    assert!(lines.contains("artifacts/check/f11.txt"), "{inv_text}");
    assert!(
        lines.contains("artifacts/check@first/f11.txt"),
        "{inv_text}"
    );
    assert!(lines.contains("artifacts/pack/tests.toml"), "{inv_text}");
    assert_eq!(lines.len(), 25);

    // req.builder.artifact serves @artifacts.txt, a past-the-cut retry file, and a past-the-cut @first file.
    let fetch = |step: &str| {
        let worker = site.worker.clone();
        let h = site.h.clone();
        let step = step.to_owned();
        async move {
            worker
                .local_read(
                    h.as_ref(),
                    "req.builder.artifact",
                    &json!({"id": FIRST, "step": step}),
                    false,
                )
                .await
        }
    };
    let decode = |reply: Reply| {
        STANDARD
            .decode(reply.value.unwrap()["data"].as_str().unwrap())
            .unwrap()
    };
    assert_eq!(
        decode(fetch(crate::build::ARTIFACT_INVENTORY).await.unwrap()),
        inv_text.as_bytes()
    );
    assert_eq!(
        decode(fetch("artifacts/check/f11.txt").await.unwrap()),
        b"retry-11"
    );
    assert_eq!(
        decode(fetch("artifacts/check@first/f11.txt").await.unwrap()),
        b"first-11"
    );
    assert!(fetch("artifacts/check/unlisted.txt").await.is_err());

    // verify_pack succeeds using @artifacts.txt.
    site.worker
        .verify_pack(site.h.as_ref(), &row)
        .await
        .unwrap();

    // Pruning an area build record drops both `artifacts` and `artifacts_total`.
    let name = key(FIRST);
    let mut area = row.clone();
    area["unit"] = "contracts".into();
    owner::replace(site.h.as_ref(), &name, area).await.unwrap();
    site.worker
        .mark_gone(site.h.as_ref(), FIRST, false)
        .await
        .unwrap();
    let pruned = site.h.doc_get(&name).await.unwrap().unwrap().value;
    let pruned_check = pruned["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "check")
        .unwrap();
    assert!(pruned_check.get("artifacts").is_none());
    assert!(pruned_check.get("artifacts_total").is_none());
}

/// hgl-ai#8916 review finding 1: reusing a pre-upgrade uncut build (no `@artifacts.txt`) or
/// a build produced under a higher `step_artifacts_listed` must preserve the producer's exact
/// `steps` (`artifacts` and `artifacts_total`) instead of re-cutting them.
#[tokio::test(start_paused = true)]
async fn reusing_legacy_or_higher_limit_build_preserves_producer_steps() {
    use crate::build::{BuildStatus, ReuseKind, Reused, StepStatus, StepSummary, Summary};

    let site = Site::with("[[step]]\nname='check'\nrun='true'\n", |cfg| {
        cfg.step_artifacts_listed = Some(5);
    })
    .await;

    // Case (a): reusing a legacy uncut build (25 artifacts, no artifacts_total, no @artifacts.txt).
    let legacy_paths: Vec<String> = (0..25)
        .map(|i| format!("artifacts/pack/f{i:02}.json"))
        .collect();
    let mut legacy_summary: Summary = serde_json::from_value(json!({
        "v": 1, "id": SECOND, "repo": crate::unit::HOME, "host": "host-a",
        "platform": "linux", "executor": "local", "status": "pass",
        "started_at": "20270102T100000Z", "log_dir": "", "steps": []
    }))
    .unwrap();
    let mut pack_step = StepSummary::new("pack", StepStatus::Pass);
    pack_step.artifacts = legacy_paths.clone();
    legacy_summary.steps.push(pack_step);
    legacy_summary.reused = Some(Reused {
        from: FIRST.into(),
        host: "host-a".into(),
        how: ReuseKind::Pass,
    });

    let mut running = record(SECOND, "running");
    running["repo"] = crate::unit::HOME.into();
    running["unit"] = "demo".into();
    running["head"] = HEAD.into();
    running["purpose"] = "gate".into();
    running["asked"] = json!({"request":{"body":{
        "id": SECOND, "repo": crate::unit::HOME, "unit": "demo", "head": HEAD, "purpose": "gate"
    }}});
    site.h
        .doc_create(&key(SECOND), running.clone())
        .await
        .unwrap();
    let doc = site.h.doc_get(&key(SECOND)).await.unwrap().unwrap();
    site.worker
        .complete(site.h.as_ref(), doc, legacy_summary, &Cancel::default())
        .await
        .unwrap();
    let reused_legacy = site.h.doc_get(&key(SECOND)).await.unwrap().unwrap().value;
    assert_eq!(reused_legacy["status"], "pass");
    assert_eq!(reused_legacy["steps"][0]["artifacts"], json!(legacy_paths));
    assert!(reused_legacy["steps"][0].get("artifacts_total").is_none());

    // Case (b): reusing a build produced under a higher limit (10) after lowering live to 5
    // keeps producer and follower `steps` equal for `req.builder.gate`.
    let producer_paths: Vec<String> = (0..10)
        .map(|i| format!("artifacts/pack/p{i:02}.json"))
        .collect();
    let mut producer_summary: Summary = serde_json::from_value(json!({
        "v": 1, "id": THIRD, "repo": crate::unit::HOME, "host": "host-a",
        "platform": "linux", "executor": "local", "status": "pass",
        "started_at": "20270102T100500Z", "log_dir": "", "steps": []
    }))
    .unwrap();
    let mut cut_step = StepSummary::new("pack", StepStatus::Pass);
    cut_step.artifacts = producer_paths.clone();
    cut_step.artifacts_total = Some(12);
    producer_summary.status = BuildStatus::Pass;
    producer_summary.steps.push(cut_step);
    producer_summary.reused = Some(Reused {
        from: FIRST.into(),
        host: "host-a".into(),
        how: ReuseKind::Pass,
    });

    let mut running_b = record(THIRD, "running");
    running_b["repo"] = crate::unit::HOME.into();
    running_b["unit"] = "demo".into();
    running_b["head"] = HEAD.into();
    running_b["purpose"] = "gate".into();
    running_b["asked"] = json!({"request":{"body":{
        "id": THIRD, "repo": crate::unit::HOME, "unit": "demo", "head": HEAD, "purpose": "gate"
    }}});
    site.h
        .doc_create(&key(THIRD), running_b.clone())
        .await
        .unwrap();
    let doc_b = site.h.doc_get(&key(THIRD)).await.unwrap().unwrap();
    // Lower the live setting below the producer's 10 listed paths.
    site.worker.lane.artifacts_listed.set(5);
    site.worker
        .complete(site.h.as_ref(), doc_b, producer_summary, &Cancel::default())
        .await
        .unwrap();
    let reused_cut = site.h.doc_get(&key(THIRD)).await.unwrap().unwrap().value;
    assert_eq!(reused_cut["status"], "pass");
    assert_eq!(reused_cut["steps"][0]["artifacts"], json!(producer_paths));
    assert_eq!(reused_cut["steps"][0]["artifacts_total"], 12);
}
