//! The worker with real local builds, on a scripted hub.
use super::*;
use crate::integration::LinkedFixture;
use std::fs;

const PLACE: &str = "host-a=hgl-ai=12";
const RETRY: chrono::Duration = chrono::Duration::minutes(7);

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
        let recipe = format!("repo='hgl-ai'\nunit='demo'\n{recipe}");
        let mut fixture = LinkedFixture::with_recipe(&recipe).await;
        let src = fixture.linked("task", ".tasks/hgl-ai#12", &fixture.head);
        fixture.play("make", PLACE, &src);
        let free = json!({"key":PLACE,"freed":true});
        fs::write(fixture.root.join("free.json"), free.to_string()).unwrap();
        fixture.lane.cfg.resources.concurrency = 1;
        let clock = hgl_ai_kit::clock::ScriptedClock::at_epoch();
        let (sender, armed) = tokio::sync::mpsc::unbounded_channel();
        let (memory, h) = on(MemoryHub::new(Arc::new(Waits {
            clock: clock.clone(),
            armed: sender,
        })));
        let worker = Worker::new(Lane::new(fixture.lane.cfg.clone()).await.unwrap());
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
}

/// Paused time moves only while nothing runs, so a wait that nothing can end
/// ends here at once.
pub(super) async fn soon<T>(what: &str, wait: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(3600), wait)
        .await
        .unwrap_or_else(|_| panic!("{what} waits for ever"))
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
    let slot = site.worker.slots.acquire().await.unwrap();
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
    gate.open();

    site.worker.quiesce();
    drop(slot);
    soon("the handover", site.worker.drained()).await;
    for id in [SECOND, THIRD] {
        let row = site.saved(id).await;
        assert_eq!(row["status"], "queued", "{row}");
        assert!(row["taking_tree"].is_null(), "{row}");
    }

    let next = Worker::new(Lane::new(site.fixture.lane.cfg.clone()).await.unwrap());
    next.reconcile_runs(site.h.clone()).await.unwrap();
    soon("the successor", next.drained()).await;
    let fresh = site.saved(THIRD).await;
    assert_eq!(fresh["status"], "pass", "{fresh}");
    assert!(fresh["reused"].is_null(), "{fresh}");
    let follower = site.saved(SECOND).await;
    assert_eq!(follower["status"], "pass", "{follower}");
    assert_eq!(follower["reused"]["from"], THIRD);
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
    let new = report("new", "<failure message=\"second\"/>");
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
            .prepare(&site.ask(FIRST), Value::Null, &Default::default())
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
        .prepare(&site.ask(FIRST), Value::Null, &Default::default())
        .unwrap();
    let s = lane
        .execute_job(&job, &Cancel::default(), &mut |_| {})
        .unwrap();
    let step = s.steps.iter().find(|s| s.name == "check").unwrap();
    assert!(step.flaky, "{step:?}");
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
    soon("the stop", site.worker.drained()).await;
    assert!(!root.join("freed").exists());
    let wake = owner::late_doc("host-a");
    assert!(site.h.doc_get(&wake).await.unwrap().is_some());
    ownership.abort();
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
    use std::io::Write;
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let (reached, mut release) = site.fixture.hang_fetch();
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
    let second = {
        let lane = site.worker.lane.clone();
        let (record, cancel) = (site.ask(SECOND), waiting.clone());
        tokio::task::spawn_blocking(move || lane.prepare(&record, Value::Null, &cancel))
    };
    waiting.cancel();
    site.worker.active.lock().unwrap()[FIRST].cancel();
    // Only now can a fetch that nobody ended go on, and pass.
    release.write_all(b"go\n").unwrap();

    assert_eq!(second.await.unwrap().err().unwrap().to_string(), "ended");
    let first = site.ended(FIRST).await;
    assert_eq!(first["status"], "not-run", "{first}");
    assert_eq!(first["reason"], "ended", "{first}");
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
    std::thread::scope(|s| {
        let fetch = s.spawn(|| {
            let exec = &fixture.lane.exec;
            exec.fetch_main(src.to_str().unwrap(), "hgl-ai", &cancel)
        });
        cancel.cancel();
        // Only now can a wait that nobody ended go on.
        drop(held);
        assert!(fetch.join().unwrap().is_err());
    });
    assert!(!fixture.common.join("fetches").exists());
}
