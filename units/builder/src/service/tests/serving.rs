//! The worker with real local builds, on a scripted hub.
use super::{
    faulty::{Fault, Faulty},
    *,
};
use crate::exec::{
    ArtifactTarget, CargoPaths, Checkout, Collected, Executor, HostError, Out, Prep, Probe,
    StepRun, StepSpec, Workspace,
};
use crate::integration::LinkedFixture;
use std::{fs, path::Path};

const PLACE: &str = "host-a=hgl-ai=12";
const RETRY: chrono::Duration = chrono::Duration::minutes(7);
const BUILT: &str = "evt.builder.built";

/// One slot, one task checkout and a recipe of the test's own.
struct Site {
    fixture: LinkedFixture,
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
        let recipe = format!("repo='hgl-ai'\nunit='demo'\n{recipe}");
        let mut fixture = LinkedFixture::with_recipe(&recipe).await;
        fixture.change();
        let src = fixture.linked("task", ".tasks/hgl-ai#12", &fixture.head);
        fixture.play("make", PLACE, &src);
        let free = json!({"key":PLACE,"freed":true});
        fs::write(fixture.root.join("free.json"), free.to_string()).unwrap();
        fixture.lane.cfg.resources.concurrency = 1;
        set(&mut fixture.lane.cfg.resources);
        let clock = hgl_ai_kit::clock::ScriptedClock::at_epoch();
        let (sender, armed) = tokio::sync::mpsc::unbounded_channel();
        let (memory, h) = on(MemoryHub::new(Arc::new(Waits {
            clock: clock.clone(),
            armed: sender,
        })));
        let worker = Worker::new(Lane::new(fixture.lane.cfg.clone()).await.unwrap());
        worker.shows.send_replace(Some(1));
        Self {
            fixture,
            memory,
            h,
            worker,
            clock,
            armed,
        }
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

    fn ask(&self, id: &str) -> Value {
        let head = &self.fixture.head;
        let body = json!({"id":id,"repo":"hgl-ai","issue":12,"unit":"demo","head":head,
            "purpose":"ready"});
        let asked = json!({"request":{"env":{"id":format!("ask-{id}")},"body":body}});
        self.worker.initial(self.h.as_ref(), id, asked)
    }

    async fn submit(&self, id: &str) {
        let ask = self.ask(id);
        self.worker.submit(self.h.clone(), ask).await.unwrap();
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

    async fn ended(&self, id: &str) -> Value {
        let mut updates = self.h.doc_watch(&key(id)).await.unwrap();
        loop {
            let row = updates.next().await.unwrap().unwrap().value;
            if !pending(&row) {
                return row;
            }
        }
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

    let next = Worker::new(Lane::new(site.fixture.lane.cfg.clone()).await.unwrap());
    next.reconcile_runs(site.h.clone()).await.unwrap();
    next.drained().await;
    let fresh = site.saved(THIRD).await;
    assert_eq!(fresh["status"], "pass", "{fresh}");
    assert!(fresh["reused"].is_null(), "{fresh}");
    let follower = site.saved(SECOND).await;
    assert_eq!(follower["status"], "pass", "{follower}");
    assert_eq!(follower["reused"]["from"], THIRD);
}

/// hgl-ai#4955: it had let its place go to wait for another build, which gave no result.
/// Then the owner task ends, and with it what this builder knows of the others' places.
#[tokio::test(start_paused = true)]
async fn a_build_that_waits_for_a_place_again_is_queued_once_none_is_given() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let list = site.fixture.root.join("list.json");
    fs::write(&list, "[]").unwrap();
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
    site.submit(SECOND).await;
    gate.reached().await;
    // It has the only place, and lets it go to wait for THIRD.
    assert_eq!(slots.available_permits(), 0);
    gate.open();
    let _busy = slots.acquire().await.unwrap();
    leader["status"] = "not-run".into();
    leader["published"] = true.into();
    h.doc_update(&key(THIRD), leader, revision).await.unwrap();
    slots.asked().await;
    // Its checkout is free by now. A list of tree that fails must not cost it its place in
    // the queue.
    fs::remove_file(&list).unwrap();
    assert!(site.worker.lane.free_owned(SECOND).is_err());

    let other = crate::live::Live::new(&site.worker.lane.cfg.root);
    other.begin().unwrap();
    drop(site.worker.look_beside(h).await.unwrap());
    // No build ends, and nothing fences this one.
    site.worker.quiesce();
    site.worker.drained().await;
    let row = site.saved(SECOND).await;
    assert_eq!(row["status"], "queued", "{row}");
    assert!(row["taking_tree"].is_null(), "{row}");
    assert!(h.doc_get(inputs).await.unwrap().is_none());

    fs::write(&list, "[]").unwrap();
    let next = Worker::new(Lane::new(site.fixture.lane.cfg.clone()).await.unwrap());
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
    use std::io::{BufRead, Write};
    const MIB: u64 = 1 << 20;
    const CONTROL: &str = "doc.builder.control.host-a";
    let dir = tempfile::tempdir().unwrap();
    // Open for both ends, so that a step left by a failed test comes to its end.
    let [_up, mut go] = ["up", "go"].map(|name| {
        let path = dir.path().join(name);
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());
        let both = fs::File::options().read(true).write(true).open(path);
        both.unwrap()
    });
    // Only the first build's step waits.
    let recipe = format!(
        "[[step]]\nname='lint'\n\
         run='if mkdir {0}/held; then echo up > {0}/up; read -r _ < {0}/go; fi'\n",
        dir.path().display()
    );
    let mut site = Site::with(&recipe, |r| {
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
        let cfg = site.fixture.lane.cfg.clone();
        crate::cli::serve(site.h.clone(), cfg, futures::stream::pending())
    };
    let reserved = |row: &Value| {
        assert_eq!(row["status"], "pass", "{row}");
        let steps = row["steps"].as_array().unwrap();
        let lint = steps.iter().find(|s| s["name"] == "lint").unwrap();
        lint["reserved_bytes"].clone()
    };

    h.doc_create(&key(FIRST), site.ask(FIRST)).await.unwrap();
    let up = dir.path().join("up");
    let up = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        let mut up = std::io::BufReader::new(fs::File::open(up).unwrap());
        up.read_line(&mut line).unwrap();
        line
    });
    let mut outgoing = std::pin::pin!(serve());
    tokio::select! {
        ended = &mut outgoing => panic!("{:?}", ended.err()),
        row = site.ended(FIRST) => panic!("{row}"),
        line = up => assert_eq!(line.unwrap(), "up\n"),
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

    // The successor comes too early. It is up, and takes neither the lane nor the handover.
    let owner = owner::owner_doc("host-a");
    let before = h.doc_get(&owner).await.unwrap().unwrap().revision;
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

    // The pool of another lane on that root. It gives all of its memory only to a step
    // that is alone.
    let pool = site.worker.lane.pool().unwrap().clone();
    let mut incoming = tokio::task::spawn_blocking(move || {
        let wait = crate::exec::ResourceWait::unbounded("the test", &Cancel::default());
        let (_, all) = pool.figures();
        let admitted = pool.build().provision(all, &wait, &mut |_| ());
        admitted.map(drop)
    });
    let pool = site.worker.lane.pool().unwrap();
    tokio::select! {
        ended = &mut outgoing => panic!("{:?}", ended.err()),
        early = &mut incoming => panic!("not held back by the running step: {early:?}"),
        () = pool.blocked.notified() => {}
    }

    go.write_all(b"go\n").unwrap();
    outgoing.await.unwrap();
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
    use std::io::BufRead;
    let dir = tempfile::tempdir().unwrap();
    // Open for both ends, so that a step left by a failed test does not wait for one.
    let [_up, _go] = ["up", "go"].map(|name| {
        let path = dir.path().join(name);
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());
        let both = fs::File::options().read(true).write(true).open(path);
        both.unwrap()
    });
    let recipe = format!(
        "[[step]]\nname='lint'\nrun='echo up > {0}/up; read -r _ < {0}/go'\n",
        dir.path().display()
    );
    let site = Site::new(&recipe).await;
    let h = site.h.as_ref();
    for id in [FIRST, SECOND] {
        h.doc_create(&key(id), site.ask(id)).await.unwrap();
    }
    let (stop, stops) = futures::channel::mpsc::unbounded();
    let cfg = site.fixture.lane.cfg.clone();
    let mut served = std::pin::pin!(crate::cli::serve(site.h.clone(), cfg, stops));
    let up = dir.path().join("up");
    let up = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        let mut up = std::io::BufReader::new(fs::File::open(up).unwrap());
        up.read_line(&mut line).unwrap();
    });
    tokio::select! {
        ended = &mut served => panic!("{:?}", ended.err()),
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

/// The start fails at the second record, once the build of the first one runs.
#[tokio::test(start_paused = true)]
async fn a_start_that_fails_lets_the_build_that_it_began_finish() {
    use std::io::{BufRead, Write};
    let dir = tempfile::tempdir().unwrap();
    // Open for both ends, so that a step left by a failed test does not wait for one.
    let [_up, mut go] = ["up", "go"].map(|name| {
        let path = dir.path().join(name);
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());
        let both = fs::File::options().read(true).write(true).open(path);
        both.unwrap()
    });
    let recipe = format!(
        "[[step]]\nname='lint'\nrun='echo up > {0}/up; read -r _ < {0}/go'\n",
        dir.path().display()
    );
    let site = Site::new(&recipe).await;
    for id in [FIRST, SECOND] {
        let ask = site.ask(id);
        site.h.doc_create(&key(id), ask).await.unwrap();
    }
    let second = site.memory.gate(&format!("put:{}", key(SECOND)));
    site.memory.cut(&key(SECOND), 0);
    let cfg = site.fixture.lane.cfg.clone();
    let lock = cfg.root.join("builder.lock");
    let served = crate::cli::serve(site.h.clone(), cfg, futures::stream::pending());
    let mut served = std::pin::pin!(served);
    let up = dir.path().join("up");
    let up = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        let mut up = std::io::BufReader::new(fs::File::open(up).unwrap());
        up.read_line(&mut line).unwrap();
    });
    tokio::select! {
        ended = &mut served => panic!("{:?}", ended.err()),
        (up, ()) = async { tokio::join!(up, second.reached()) } => up.unwrap(),
    }
    assert!(crate::lock::FileLock::try_lock(&lock).unwrap().is_none());

    second.open();
    go.write_all(b"go\n").unwrap();
    assert!(served.await.is_err());
    let [first, left] = [site.saved(FIRST).await, site.saved(SECOND).await];
    assert_eq!(first["status"], "pass", "{first}");
    assert_eq!(left["status"], "queued", "{left}");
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
    // As the cap double says of each step.
    assert_eq!(first["peak_bytes"], 64 * MIB);
    site.worker.drained().await;

    fs::remove_file(site.fixture.lane.cfg.root.join("ledger/.peaks")).unwrap();
    site.worker = Worker::new(Lane::new(site.fixture.lane.cfg.clone()).await.unwrap());
    site.worker.shows.send_replace(Some(1));
    site.worker.reconcile_runs(site.h.clone()).await.unwrap();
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
    let host = tempfile::tempdir().unwrap();
    let well = host.path().join("well");
    let recipe = format!("[[step]]\nname='lint'\nrun='test -e {}'\n", well.display());
    let site = Site::new(&recipe).await;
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

    fs::write(&well, "").unwrap();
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
            let why = "waits for its turn on host-a, which runs one build at a time";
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
    let mut times = Vec::new();
    for (id, lost) in [(FIRST, false), (SECOND, false), (THIRD, true)] {
        // The median, the upper one of two.
        times.sort_unstable();
        let usual = times
            .get(times.len() / 2)
            .map_or(Value::Null, |ms| json!(ms));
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
        assert_eq!(early, !usual.is_null() && !lost, "{id}");
        times.push(last["wall_ms"].as_u64().unwrap());
        site.worker.drained().await;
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
    for all in [false, true] {
        let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
        if all {
            (0..64).for_each(|_| site.memory.cut(progress, 0));
        } else {
            site.memory.cut(progress, 1);
        }
        site.submit(FIRST).await;
        let row = site.ended(FIRST).await;
        assert_eq!(row["status"], "pass", "{row}");
        site.worker.drained().await;
        let sent = site.memory.stored();
        assert_eq!(sent.iter().any(|s| s.subject == progress), !all);
    }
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
}

#[tokio::test]
async fn an_end_still_stops_a_step_that_runs() {
    let site = Site::new("[[step]]\nname='lint'\nrun='mkfifo never && read x < never'\n").await;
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
    site.memory.until(started).await;
    let row = site.worker.end(site.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["not_run_cause"], "ended", "{row}");
    site.worker.drained().await;
}

/// hgl-ai#4310: an adoption starts the build once `end` has found no job of it.
#[tokio::test]
async fn an_end_frees_the_checkout_only_after_the_step_of_a_job_that_has_just_started() {
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let made = std::process::Command::new("mkfifo").arg(&started).status();
    assert!(made.unwrap().success());
    // The step states its exit in the file where tree states what it frees.
    let recipe = format!(
        "[[step]]\nname='lint'\nrun='''\ncd {}\nmkfifo never\nexec 3<>never\n\
         trap 'echo exited >> tree/freed; exit 1' TERM\necho > started\nread x <&3\n'''\n",
        dir.path().display()
    );
    let site = Site::new(&recipe).await;
    let root = site.fixture.root.clone();
    std::os::unix::fs::symlink(&root, dir.path().join("tree")).unwrap();
    let made: Value =
        serde_json::from_slice(&fs::read(root.join("make-response.json")).unwrap()).unwrap();
    let row = json!([{"host":"host-a","key":PLACE,"path":made["dir"],
        "user":{"kind":"build","build":FIRST}}]);
    let name = key(FIRST);
    site.h.doc_create(&name, site.ask(FIRST)).await.unwrap();

    let read = site.memory.gate(&format!("get:{name}"));
    let end = site.worker.stop(site.h.as_ref(), FIRST);
    let adopt = async {
        read.reached().await;
        site.worker.adopt(&site.h).await.unwrap();
        let runs = tokio::task::spawn_blocking(move || fs::read(started));
        runs.await.unwrap().unwrap();
        assert_eq!(site.saved(FIRST).await["taking_tree"], true);
        fs::write(root.join("list.json"), row.to_string()).unwrap();
        read.open();
    };
    let (ended, ()) = tokio::join!(end, adopt);
    // A step that `end` has left would never end.
    for left in site.worker.active.lock().unwrap().values() {
        left.cancel();
    }
    site.worker.drained().await;
    let ended = ended.unwrap().value;
    assert_eq!(ended["not_run_cause"], "ended", "{ended}");
    let freed = fs::read_to_string(root.join("freed")).unwrap();
    let lines: Vec<_> = freed.lines().collect();
    assert_eq!(lines[0], "exited", "{freed}");
    assert!(lines[1..].iter().any(|l| l.contains(PLACE)), "{freed}");
    assert!(site.saved(FIRST).await["taking_tree"].is_null());
}

/// hgl-ai#3026
#[tokio::test(start_paused = true)]
async fn a_cargo_log_with_other_bytes_still_packs_its_programs() {
    let recipe = r#"[[step]]
name = "compile"
parser = "cargo"
run = '''
say() { printf '{"reason":"compiler-artifact","target":{"name":"%s","kind":["bin"]},"profile":{"test":false},"executable":"%s"}\n' "$1" "$HGL_AI_BUILD_DIR/$1"; }
for name in one two; do printf "$name" > "$HGL_AI_BUILD_DIR/$name"; done
printf 'caf\351\n'
say one
printf 'caf\351\n'
say two
printf 'caf\351\n'
'''
"#;
    let site = Site::new(recipe).await;
    for (id, reused) in [(FIRST, None), (SECOND, Some(FIRST))] {
        site.submit(id).await;
        let row = site.ended(id).await;
        assert_eq!(row["status"], "pass", "{row}");
        assert_eq!(row["reused"]["from"].as_str(), reused, "{row}");
        site.worker.drained().await;
    }
    let packed = site.fixture.lane.cfg.root.join("artifacts").join(FIRST);
    for name in ["one", "two"] {
        let program = packed.join("pack/bin").join(name);
        assert_eq!(fs::read_to_string(program).unwrap(), name);
    }
}

/// hgl-ai#4038: the builder's own disk is no fault of the change.
#[tokio::test(start_paused = true)]
async fn a_pack_that_the_host_fails_is_not_run() {
    use crate::build::{BuildStatus, StepStatus};
    let site = Site::new("[[step]]\nname='check'\nrun='true'\n").await;
    let lane = &site.fixture.lane;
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
    // One length, so that only its ctime tells an old file with new bytes. Without a
    // version to compare, or with another one, there is no report. Apple's `stat` has `-f`.
    assert_eq!(old.len(), new.len());
    let in_place = format!(
        "version() {{ stat -c %i:%s:%y report.xml 2>/dev/null || stat -f %i:%z:%Fm report.xml; }}\n\
         v=$(version) && [ -n \"$v\" ] || {{ rm report.xml; exit 1; }}\n\
         touch -r report.xml stamp && printf '%s' '{new}' > report.xml &&\n\
         touch -r stamp report.xml && [ \"$v\" = \"$(version)\" ] || rm report.xml\nexit 1"
    );
    // What the retry does, and what the build then reports.
    for (retry, status, passed, failing) in [
        ("exit 1".to_owned(), BuildStatus::Fail, 0, None),
        ("exit 0".to_owned(), BuildStatus::Pass, 0, None),
        (
            format!("printf '%s' '{new}' > report.xml; exit 1"),
            BuildStatus::Fail,
            1,
            Some("new"),
        ),
        // hgl-ai#3217
        (in_place, BuildStatus::Fail, 1, Some("new")),
    ] {
        let recipe = format!(
            "[[step]]\nname = \"check\"\nparser = \"junit\"\n\
             artifacts = [\"$HGL_AI_BUILD_DIR/report.xml\"]\nrun = \"\"\"\n\
             cd \"$HGL_AI_BUILD_DIR\"\nif [ -f report.xml ]; then {}; fi\n\
             printf '%s' '{}' > report.xml; exit 1\n\"\"\"\n",
            retry.replace('"', "\\\""),
            old.replace('"', "\\\""),
        );
        let site = Site::new(&recipe).await;
        let lane = &site.fixture.lane;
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

/// The lane's own executor, whose host goes away when `lint` runs for the second time.
struct Dropping(Arc<dyn Executor>, std::sync::atomic::AtomicUsize);

impl Executor for Dropping {
    fn run_step(&self, ws: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun {
        use std::sync::atomic::Ordering;
        if step.name == "lint" && self.1.fetch_add(1, Ordering::SeqCst) == 1 {
            return StepRun {
                unreachable: true,
                ..Default::default()
            };
        }
        self.0.run_step(ws, step, log, cancel)
    }
    fn kind(&self) -> &'static str {
        self.0.kind()
    }
    fn platform(&self) -> crate::build::Platform {
        self.0.platform()
    }
    fn sdk(&self, name: &str) -> Option<String> {
        self.0.sdk(name)
    }
    fn sdk_names(&self) -> Vec<String> {
        self.0.sdk_names()
    }
    fn has_tool(&self, tool: &str) -> Result<bool, HostError> {
        self.0.has_tool(tool)
    }
    fn git(&self, cwd: &str, args: &[&str]) -> Result<Out, HostError> {
        self.0.git(cwd, args)
    }
    fn index_tree(&self, src: &str, repo: &str) -> Result<Out, HostError> {
        self.0.index_tree(src, repo)
    }
    fn merge_tree(&self, src: &str, repo: &str, start: &str, head: &str) -> Result<Out, HostError> {
        self.0.merge_tree(src, repo, start, head)
    }
    fn fetch_main(&self, src: &str, repo: &str, cancel: &Cancel) -> Result<(), HostError> {
        self.0.fetch_main(src, repo, cancel)
    }
    fn prepare(&self, c: &Checkout) -> Result<Workspace, Prep> {
        self.0.prepare(c)
    }
    fn fetch_dependencies(
        &self,
        ws: &Workspace,
        dir: &str,
        cargo: Option<&CargoPaths>,
        sources: &[crate::recipe::Source],
        log_dir: &Path,
        cancel: &Cancel,
    ) -> Result<Vec<(String, String)>, String> {
        self.0
            .fetch_dependencies(ws, dir, cargo, sources, log_dir, cancel)
    }
    fn prepare_step_dirs(&self, ws: &Workspace, indices: &[usize]) -> Result<String, HostError> {
        self.0.prepare_step_dirs(ws, indices)
    }
    fn collect(
        &self,
        ws: &Workspace,
        cwd: &str,
        patterns: &[String],
        env: &[(String, String)],
        target: ArtifactTarget<'_>,
        cancel: &Cancel,
    ) -> Collected {
        self.0.collect(ws, cwd, patterns, env, target, cancel)
    }
    fn cleanup(&self, ws: &Workspace) -> Result<(), HostError> {
        self.0.cleanup(ws)
    }
    fn settle(&self, dir: Option<&str>) -> Result<(), HostError> {
        self.0.settle(dir)
    }
    fn settle_outside(&self, others: &[String]) -> Result<(), HostError> {
        self.0.settle_outside(others)
    }
    fn clean_all(&self, keep: &BTreeSet<String>) -> Result<(), HostError> {
        self.0.clean_all(keep)
    }
    fn cargo_cache_slots(&self) -> Result<Vec<String>, HostError> {
        self.0.cargo_cache_slots()
    }
    fn cargo_cache_path(&self, slot: &str) -> String {
        self.0.cargo_cache_path(slot)
    }
    fn cargo_cache_size(&self, path: &str) -> Result<u64, HostError> {
        self.0.cargo_cache_size(path)
    }
    fn remove_cargo_cache(&self, path: &str) -> Result<(), HostError> {
        self.0.remove_cargo_cache(path)
    }
    fn probe(&self, tools: &[String]) -> Result<Probe, HostError> {
        self.0.probe(tools)
    }
    fn shell(&self, ws: &Workspace, env: &[(String, String)]) -> std::io::Result<i32> {
        self.0.shell(ws, env)
    }
}

/// hgl-ai#3217: the build has no verdict, and its record still says what failed, also where
/// the hub is away for the last progress and for the first write of the end.
#[tokio::test(start_paused = true)]
async fn a_record_keeps_the_failure_whose_retry_lost_the_host() {
    for away in [false, true] {
        let mut site = Site::new("[[step]]\nname='lint'\nrun='exit 7'\n").await;
        let mut lane = Lane::new(site.fixture.lane.cfg.clone()).await.unwrap();
        lane.exec = Arc::new(Dropping(lane.exec.clone(), Default::default()));
        site.worker = Worker::new(lane);
        site.worker.shows.send_replace(Some(1));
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
        // On macOS the end of the failed step's output comes first.
        assert!(lint["reason"].as_str().unwrap().ends_with(why), "{lint}");
        site.worker.drained().await;
    }
}

/// hgl-ai#3009: an unchanged file does not replace a new one of its name, and both
/// attempts' files share the limits of one attempt.
#[tokio::test(start_paused = true)]
async fn a_retry_keeps_its_new_file_and_one_budget() {
    let recipe = "[[step]]\nname='check'\nartifacts=['new/report.txt', 'old/report.txt', 'more/*']\n\
         run='''\nmkdir -p new old more\nif [ -f new/report.txt ]; then\n\
         echo second > new/report.txt\n\
         for i in $(seq 60); do echo again > more/a$i; done\nexit 0\nfi\n\
         echo first > new/report.txt\necho other > old/report.txt\n\
         for i in $(seq 60); do echo a > more/a$i; echo b > more/b$i; done\nexit 1\n'''\n";
    let site = Site::new(recipe).await;
    let lane = &site.fixture.lane;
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
#[tokio::test]
async fn a_checkout_that_comes_after_a_takeover_is_given_back() {
    use std::io::Write;
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let root = &site.fixture.root;
    let answer = fs::read(root.join("make-response.json")).unwrap();
    fs::remove_file(root.join("make-response.json")).unwrap();
    let late = root.join("response.json");
    let made = std::process::Command::new("mkfifo").arg(&late).status();
    assert!(made.unwrap().success());
    let dir: Value = serde_json::from_slice(&answer).unwrap();
    let row = json!([{"host":"host-a","key":PLACE,"path":dir["dir"],
        "user":{"kind":"build","build":FIRST}}]);
    fs::write(root.join("list.json"), row.to_string()).unwrap();
    site.submit(FIRST).await;
    // It opens once tree has the request.
    let open = move || fs::File::options().write(true).open(late).unwrap();
    let mut late = tokio::task::spawn_blocking(open).await.unwrap();
    site.worker.fenced.cancel();
    for c in site.worker.active.lock().unwrap().values() {
        c.cancel();
    }
    late.write_all(&answer).unwrap();
    drop(late);
    site.worker.drained().await;
    let freed = fs::read_to_string(root.join("freed")).unwrap();
    assert!(freed.contains(PLACE) && freed.contains(FIRST), "{freed}");
    assert_eq!(site.saved(FIRST).await["status"], "running");
}

/// A build whose checkout tree gives only after a successor has ended it.
struct Late {
    ownership: tokio::task::JoinHandle<Result<()>>,
    answer: Vec<u8>,
    reply: fs::File,
}

impl Late {
    /// `next` is the successor's lane.
    async fn new(site: &Site, mut next: crate::lane::Settings) -> Self {
        let root = &site.fixture.root;
        let answer = fs::read(root.join("make-response.json")).unwrap();
        fs::remove_file(root.join("make-response.json")).unwrap();
        let reply = root.join("response.json");
        let made = std::process::Command::new("mkfifo").arg(&reply).status();
        assert!(made.unwrap().success());
        let waits = "[builder.waits]\nkept_retry = '7m'\n";
        fs::write(root.join("host.toml"), waits).unwrap();
        site.worker.lane.cfg.waits.reread();
        site.submit(FIRST).await;
        // It opens once tree has the request.
        let open = move || fs::File::options().write(true).open(reply).unwrap();
        let reply = tokio::task::spawn_blocking(open).await.unwrap();
        // The successor finds no checkout and ends the build.
        let file = root.join("next.toml");
        fs::write(&file, "[builder]\n").unwrap();
        next.root = root.join("next");
        next.waits = crate::waits::Live::of(file);
        let next = Worker::new(Lane::new(next).await.unwrap());
        let ownership = next.start(site.h.clone()).await.unwrap();
        let ended = site.saved(FIRST).await;
        assert!(
            !pending(&ended) && ended["taking_tree"].is_null(),
            "{ended}"
        );
        let dir: Value = serde_json::from_slice(&answer).unwrap();
        let row = json!([{"host":"host-a","key":PLACE,"path":dir["dir"],
            "user":{"kind":"build","build":FIRST}}]);
        fs::write(root.join("list.json"), row.to_string()).unwrap();
        site.worker.fenced.cancel();
        for c in site.worker.active.lock().unwrap().values() {
            c.cancel();
        }
        Self {
            ownership,
            answer,
            reply,
        }
    }

    /// The former builder gets the checkout.
    fn give(mut self) -> tokio::task::JoinHandle<Result<()>> {
        use std::io::Write;
        self.reply.write_all(&self.answer).unwrap();
        self.ownership
    }
}

/// The lane of a successor on another machine, whose tree has no checkout.
fn elsewhere(site: &Site) -> crate::lane::Settings {
    let mut next = site.fixture.lane.cfg.clone();
    let other = site.fixture.root.join("other");
    fs::create_dir(&other).unwrap();
    let tree = other.join("tree");
    std::os::unix::fs::symlink(fs::canonicalize(&next.tree).unwrap(), &tree).unwrap();
    fs::write(other.join("list.json"), "[]").unwrap();
    next.tree = tree;
    next
}

/// hgl-ai#3028, item 2: the former builder cannot free such a checkout, and the record of
/// the build, which the successor has ended, says nothing of it.
#[tokio::test]
async fn a_checkout_that_the_former_builder_could_not_free_is_the_successors_to_free() {
    use std::io::Read;
    // Dropped after the site: tree opens this pipe twice for one request.
    let asked;
    let mut site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let root = site.fixture.root.clone();
    let late = Late::new(&site, site.fixture.lane.cfg.clone()).await;
    // Tree refuses to take it back.
    let free = fs::read(root.join("free.json")).unwrap();
    fs::remove_file(root.join("free.json")).unwrap();
    // The first such wake, so the successor has looked only in its start until now.
    let wake = owner::late_doc("host-a");
    let told = site.memory.gate(&format!("get:{wake}"));
    let ownership = late.give();
    told.reached().await;
    assert!(root.join("freed").is_file());
    fs::remove_file(root.join("freed")).unwrap();
    fs::write(root.join("free.json"), free).unwrap();
    // The successor's own request, which the test reads as it comes.
    let freed = root.join("freed");
    let made = std::process::Command::new("mkfifo").arg(&freed).status();
    assert!(made.unwrap().success());
    let pipe = fs::File::options().read(true).write(true).open(freed);
    asked = pipe.unwrap();
    told.open();
    let mut request = asked.try_clone().unwrap();
    let read = tokio::task::spawn_blocking(move || {
        let mut bytes = [0; 4096];
        let n = request.read(&mut bytes).unwrap();
        String::from_utf8_lossy(&bytes[..n]).into_owned()
    });
    let freed = read.await.unwrap();
    assert!(freed.contains(PLACE) && freed.contains(FIRST), "{freed}");
    // The former builder finds at its next try that nothing is left to free.
    fs::write(root.join("list.json"), "[]").unwrap();
    site.next_try().await;
    site.worker.drained().await;
    ownership.abort();
}

/// hgl-ai#3028, item 2: the successor is on another machine, whose tree does not have it.
#[tokio::test]
async fn a_checkout_that_the_successor_cannot_see_is_freed_by_the_former_builder() {
    let mut site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let root = site.fixture.root.clone();
    let late = Late::new(&site, elsewhere(&site)).await;
    let free = fs::read(root.join("free.json")).unwrap();
    fs::remove_file(root.join("free.json")).unwrap();
    let wrote = site
        .memory
        .gate(&format!("get:{}", owner::late_doc("host-a")));
    let ownership = late.give();
    // The first try has failed.
    wrote.reached().await;
    fs::remove_file(root.join("freed")).unwrap();
    fs::write(root.join("free.json"), free).unwrap();
    // A stop does not end the tries: nothing shows that a command keeps it.
    site.worker.quiesce();
    wrote.open();
    site.next_try().await;
    site.worker.drained().await;
    let freed = fs::read_to_string(root.join("freed")).unwrap();
    assert!(freed.contains(PLACE) && freed.contains(FIRST), "{freed}");
    assert!(!root.join("other/freed").exists());
    ownership.abort();
}

/// hgl-ai#3028, item 2: that successor takes the build and ends it after the former
/// builder has seen that the build is still its own.
#[tokio::test]
async fn a_checkout_is_given_back_when_the_build_is_lost_during_its_recovery() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let root = site.fixture.root.clone();
    let made = fs::read(root.join("make-response.json")).unwrap();
    let made: Value = serde_json::from_slice(&made).unwrap();
    let row = json!([{"host":"host-a","key":PLACE,"path":made["dir"],
        "user":{"kind":"build","build":FIRST}}]);
    fs::write(root.join("list.json"), "[]").unwrap();
    // It does not hear of the takeover.
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    ownership.abort();
    // Tree gives the checkout, but the answer is lost.
    fs::write(root.join("make-response.json"), "{}").unwrap();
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
    fs::write(root.join("list.json"), row.to_string()).unwrap();
    let seen = site.memory.gate(&format!("get:{}", key(FIRST)));
    preparing.open();
    seen.reached().await;
    let mut next = elsewhere(&site);
    next.root = root.join("next");
    let next = Worker::new(Lane::new(next).await.unwrap());
    let ownership = next.start(site.h.clone()).await.unwrap();
    let ended = site.saved(FIRST).await;
    assert!(!pending(&ended), "{ended}");
    assert!(!root.join("freed").exists());
    seen.open();
    site.worker.drained().await;
    let freed = fs::read_to_string(root.join("freed")).unwrap();
    assert!(freed.contains(PLACE) && freed.contains(FIRST), "{freed}");
    ownership.abort();
}

/// hgl-ai#3028, item 2: a command that may never end keeps such a checkout.
#[tokio::test(start_paused = true)]
async fn a_stop_does_not_wait_for_a_command_that_may_never_end() {
    use crate::exec::record::{Container, Record, Records};
    let mut site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let root = site.fixture.root.clone();
    let late = Late::new(&site, elsewhere(&site)).await;
    let lane = site.worker.lane.clone();
    let record = Record {
        nonce: "a".repeat(32),
        what: "step".into(),
        owner: 1,
        container: Container::Session {
            sid: Some(std::process::id()),
            leader: Some(1),
        },
        roots: vec![root.display().to_string()],
        boot: crate::procs::boot_id(),
        slice: None,
    };
    drop(Records::new(lane.cfg.root.join("records")).create(record));
    lane.exec.take_over(&Cancel::default()).unwrap();
    assert!(lane.exec.unsettled());
    let ownership = late.give();
    // It is tried again until the stop.
    site.next_try().await;
    site.worker.quiesce();
    site.worker.drained().await;
    assert!(!root.join("freed").exists());
    let wake = owner::late_doc("host-a");
    assert!(site.h.doc_get(&wake).await.unwrap().is_some());
    ownership.abort();
}

async fn over(site: &Site, id: &str, body: Value) -> Result<Changed> {
    let ov = serde_json::from_value(body.clone()).unwrap();
    let mut ask = message(&body);
    ask.env.id = id.into();
    site.worker.way(site.h.clone(), &ask, &ov).await
}

/// hgl-ai#4390: from the start that keeps the checkout to a build in it.
#[tokio::test(start_paused = true)]
async fn a_checkout_that_a_former_command_keeps_is_built_in_after_a_settle() {
    use crate::exec::record::{Container, Record, Records};
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let root = site.fixture.root.clone();
    let lane = site.worker.lane.clone();
    let made = fs::read(root.join("make-response.json")).unwrap();
    let made: Value = serde_json::from_slice(&made).unwrap();
    let dir = made["dir"].as_str().unwrap();
    let row = json!([{"host":"host-a","key":PLACE,"path":dir,"kind":"task","user":null}]);
    fs::write(root.join("list.json"), row.to_string()).unwrap();
    let records = Records::new(lane.cfg.root.join("records"));
    // cap was killed. The second command wrote elsewhere.
    let elsewhere = root.join("elsewhere").display().to_string();
    let [first, second] = [('a', format!("{dir}/build")), ('b', elsewhere)].map(|(c, place)| {
        let nonce = c.to_string().repeat(32);
        let record = Record {
            nonce: nonce.clone(),
            what: "step".into(),
            owner: 1,
            container: Container::Session {
                sid: Some(std::process::id()),
                leader: Some(1),
            },
            roots: vec![place],
            boot: crate::procs::boot_id(),
            slice: None,
        };
        drop(records.create(record).unwrap());
        nonce
    });
    lane.exec.take_over(&Cancel::default()).unwrap();

    site.submit(FIRST).await;
    let row = site.ended(FIRST).await;
    site.worker.drained().await;
    assert_eq!(row["status"], "not-run", "{row}");
    let why = row["reason"].as_str().unwrap();
    let way = format!("`hgl-ai build override settle {first} --host host-a --reason TEXT`");
    assert!(why.contains(&way) && why.contains("make sure"), "{why}");

    let settle = |nonce: &str, host: &str| {
        let item = json!({"id":nonce,"host":host});
        json!({"way":"settle","item":item,"reason":"it is gone"})
    };
    over(&site, "r1", settle(&first, "host-b"))
        .await
        .unwrap_err();
    let unknown = over(&site, "r2", settle(&"c".repeat(32), "host-a")).await;
    let unknown = unknown.unwrap_err().to_string();
    assert!(unknown.contains("keeps no record"), "{unknown}");
    let done = over(&site, "o1", settle(&first, "host-a")).await.unwrap();
    assert!(done.set_aside[0].contains(&first), "{done:?}");
    // Given again after a stop, before the kit had its record; and asked by another.
    let again = over(&site, "o1", settle(&first, "host-a")).await.unwrap();
    assert_eq!(again, done);
    over(&site, "r3", settle(&first, "host-a"))
        .await
        .unwrap_err();
    assert!(lane.exec.keeps(&second).unwrap());

    site.submit(SECOND).await;
    let row = site.ended(SECOND).await;
    assert_eq!(row["status"], "pass", "{row}");
    site.worker.drained().await;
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
    let done = over(&site, "o1", body).await.unwrap();
    assert_eq!(done.before, Some(drained));
    let row = site.ended(FIRST).await;
    assert_eq!(row["status"], "pass", "{row}");
    site.worker.drained().await;
}

/// hgl-ai#3028, item 2: the same request comes to the successor while it takes over what
/// the former builder accepted.
#[tokio::test]
async fn a_repeat_during_an_adoption_leaves_the_build_to_one_job() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    let busy = site.worker.slots.acquire().await.unwrap();
    let name = key(FIRST);
    site.h.doc_create(&name, site.ask(FIRST)).await.unwrap();
    let listed = site.memory.gate(&format!("get:{name}"));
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

/// hgl-ai#3017
#[tokio::test]
async fn a_cancel_ends_the_fetch_of_main_and_the_wait_for_it() {
    use crate::lock::FileLock;
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let (reached, release) = site.fixture.hang_fetch();
    site.submit(FIRST).await;
    tokio::task::spawn_blocking(move || fs::read_to_string(reached).unwrap())
        .await
        .unwrap();
    let locks = site.fixture.fetch_locks();
    for lock in &locks {
        assert!(FileLock::try_lock(lock).unwrap().is_none(), "{lock:?}");
    }

    // Another build of the repository waits for the first one's fetch.
    let waiting = Cancel::default();
    let refused = waiting.refusals();
    let second = {
        let lane = site.worker.lane.clone();
        let (record, cancel) = (site.ask(SECOND), waiting.clone());
        tokio::task::spawn_blocking(move || lane.prepare(&record, &[], &cancel))
    };
    tokio::task::spawn_blocking(move || refused.recv().unwrap())
        .await
        .unwrap();
    // The server still hangs, so only the cancels can end the wait and then the fetch.
    waiting.cancel();
    assert_eq!(second.await.unwrap().err().unwrap().to_string(), "ended");
    site.worker.active.lock().unwrap()[FIRST].cancel();
    let first = site.ended(FIRST).await;
    assert_eq!(first["status"], "not-run", "{first}");
    assert_eq!(first["reason"], "ended", "{first}");
    drop(release);
    for lock in &locks {
        assert!(FileLock::try_lock(lock).unwrap().is_some(), "{lock:?}");
    }
    let fetches = fs::read_to_string(site.fixture.common.join("fetches")).unwrap();
    assert_eq!(fetches.lines().count(), 1);
}

/// hgl-ai#3017: `waits.fetch_main`, as it is when the fetch starts.
#[tokio::test]
async fn a_fetch_of_main_has_the_limit_in_force() {
    let fixture = LinkedFixture::with_recipe("repo='hgl-ai'\nunit='demo'\n").await;
    let src = fixture.linked("task", ".tasks/hgl-ai#12", &fixture.head);
    let fetch = || {
        let exec = &fixture.lane.exec;
        exec.fetch_main(src.to_str().unwrap(), "hgl-ai", &Cancel::default())
            .unwrap();
    };
    fetch();
    let file = fixture.root.join("host.toml");
    fs::write(file, "[builder.waits]\nfetch_main = '2m'\n").unwrap();
    fixture.lane.cfg.waits.reread();
    fetch();
    let limits = fs::read_to_string(fixture.common.join("fetch-limits")).unwrap();
    assert_eq!(limits, "600s\n120s\n");
}

/// hgl-ai#3017: tree's own Git commands take the second lock.
#[tokio::test]
async fn a_cancel_ends_the_wait_for_the_lock_of_the_shared_clone() {
    let fixture = LinkedFixture::with_recipe("repo='hgl-ai'\nunit='demo'\n").await;
    let src = fixture.linked("task", ".tasks/hgl-ai#12", &fixture.head);
    let held = crate::lock::FileLock::lock(&fixture.fetch_locks()[1]).unwrap();
    let cancel = Cancel::default();
    let refused = cancel.refusals();
    std::thread::scope(|s| {
        let fetch = s.spawn(|| {
            let exec = &fixture.lane.exec;
            exec.fetch_main(src.to_str().unwrap(), "hgl-ai", &cancel)
        });
        refused.recv().unwrap();
        cancel.cancel();
        // The lock is still held, so only the cancel can end the wait.
        assert!(fetch.join().unwrap().is_err());
    });
    drop(held);
    assert!(!fixture.common.join("fetches").exists());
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
    // Before the build: paused time cannot end a wait while a step waits in its thread.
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
    pool.blocked.notified().await;

    let good = set(json!({"step_pool_gib":{"host-a":40,"host-b":7},"later":{"host-a":1}})).await;
    let row = next().await;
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
    set(json!({})).await;
    let row = next().await;
    assert_eq!(row["in_force"]["figures"], start["in_force"]["figures"]);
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
    let mut cfg = site.fixture.lane.cfg.clone();
    cfg.resources.step_small_mib = Some(7);
    let mut starts = Vec::new();
    for epoch in [2, 3] {
        let next = Worker::new(Lane::new(cfg.clone()).await.unwrap());
        // Before it has taken over the row is its predecessor's.
        assert_eq!(follow(&next).await["owner"], epoch - 1);
        let (figures, _) = next.lane.pool().unwrap().figures();
        assert_eq!(figures["step_backfill_seconds"], 60, "{figures}");
        assert_eq!(figures["step_small_mib"], 7, "{figures}");
        next.shows.send_replace(Some(epoch));
        let row = follow(&next).await;
        assert_eq!(row["owner"], epoch);
        assert_eq!(row["in_force"]["figures"], figures);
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

/// hgl-ai#3897: also on a lane without a step pool, and for the next step that ends.
#[tokio::test(start_paused = true)]
async fn the_rules_document_changes_what_a_step_may_keep() {
    let recipe = "[[step]]\nname='compile'\nartifacts=['$HGL_AI_BUILD_DIR/tests.tar']\n\
         run='dd if=/dev/zero of=\"$HGL_AI_BUILD_DIR/tests.tar\" bs=1048576 count=2'\n";
    let site = Site::with(recipe, |r| r.concurrency = 0).await;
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

    let file = site.fixture.root.join("host.toml");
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

/// hgl-ai#3465: the kit fences the hub of an unskipped landing once its handler returns,
/// and the build that the handler queued is claimed only after that.
#[tokio::test]
async fn an_unskipped_landing_builds_once_when_its_claim_comes_after_the_handler() {
    for per_host in [false, true] {
        let mut site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
        if per_host {
            site.memory.unit("builder", "builder", true);
            site.h = Arc::new(site.memory.connect("builder.host-a"));
        }
        let root = &site.fixture.root;
        let main = "host-a=hgl-ai";
        let landed = crate::integration::git(&root.join("origin"), &["rev-parse", "main"]);
        let src = site.fixture.linked("main", "main", &landed);
        site.fixture.play("make", main, &src);
        let free = json!({"key":main,"freed":true});
        fs::write(root.join("free.json"), free.to_string()).unwrap();
        // Of all waits, only that for a claim that failed has this length.
        let waits = "[builder.waits]\nowner_retry = '7m'\n";
        fs::write(root.join("host.toml"), waits).unwrap();
        site.worker.lane.cfg.waits.reread();

        let ownership = site.worker.start(site.h.clone()).await.unwrap();
        let examples = crate::integration::examples::Examples::new();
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

        let mut event: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/lander/evt.lander.landed.v1.examples/ok/by-rules.json"
        ))
        .unwrap();
        let arch = match std::env::consts::ARCH {
            "aarch64" => "arm64",
            arch => arch,
        };
        let platform = format!("{}-{arch}", std::env::consts::OS);
        event["body"]["merge"]["resulting_main"] = landed.clone().into();
        event["body"]["units"] = json!([{"unit":"demo","platforms":[platform]}]);
        let bytes = serde_json::to_vec(&event).unwrap();
        let landed = Message::decode(&bytes, hgl_ai_kit::Place::new("EVT", 1)).unwrap();
        let id = next_id(&landed, &format!("demo-{platform}"));
        let name = key(&id);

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

        // Once the handler creates the queued build, only its job reads the record.
        let queued = site.memory.gate(&format!("create:{name}"));
        let claim = async {
            queued.reached().await;
            let claim = site.memory.gate(&format!("get:{name}"));
            queued.open();
            claim
        };
        let (answer, claim) = tokio::join!(ask("unskip"), claim);
        answered(answer);
        claim.reached().await;
        assert!(site.memory.stored().iter().all(|s| s.subject != BUILT));
        claim.open();

        let failed = async { while site.armed.recv().await.unwrap() != RETRY {} };
        tokio::select! {
            () = site.worker.drained() => {}
            () = failed => panic!("the claim failed on the hub of the handler"),
        }
        let row = site.saved(&id).await;
        assert_eq!(row["status"], "pass", "{row}");
        assert_eq!(row["published"], true, "{row}");
        let sent = site.memory.stored();
        assert_eq!(sent.iter().filter(|s| s.subject == BUILT).count(), 1);
        service.stop().await.unwrap();
        ownership.abort();
    }
}
