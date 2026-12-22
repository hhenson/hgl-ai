//! The worker with real local builds, on a scripted hub.
use super::*;
use crate::integration::LinkedFixture;
use std::fs;

const PLACE: &str = "host-a=hgl-ai=12";

/// One slot, one task checkout and a recipe of the test's own.
struct Site {
    fixture: LinkedFixture,
    memory: MemoryHub,
    h: Bus,
    worker: Worker,
}

impl Site {
    async fn new(recipe: &str) -> Self {
        Self::with(recipe, |_| {}).await
    }

    async fn with(recipe: &str, set: impl FnOnce(&mut crate::config::Builder)) -> Self {
        let recipe = format!("repo='hgl-ai'\nunit='demo'\n{recipe}");
        let mut fixture = LinkedFixture::with_recipe(&recipe).await;
        let src = fixture.linked("task", ".tasks/hgl-ai#12", &fixture.head);
        fixture.play("make", PLACE, &src);
        let free = json!({"key":PLACE,"freed":true});
        fs::write(fixture.root.join("free.json"), free.to_string()).unwrap();
        fixture.lane.cfg.resources.concurrency = 1;
        set(&mut fixture.lane.cfg.resources);
        let (memory, h) = hub();
        let worker = Worker::new(Lane::new(fixture.lane.cfg.clone()).await.unwrap());
        Self {
            fixture,
            memory,
            h,
            worker,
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
async fn soon<T>(what: &str, wait: impl std::future::Future<Output = T>) -> T {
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

/// hgl-ai#3028, item 2: the former builder cannot free such a checkout, and the record of
/// the build, which the successor has ended, says nothing of it.
#[tokio::test]
async fn a_checkout_that_the_former_builder_could_not_free_is_the_successors_to_free() {
    use std::io::{Read, Write};
    // Dropped after the site: tree opens this pipe twice for one request.
    let asked;
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let root = &site.fixture.root;
    let answer = fs::read(root.join("make-response.json")).unwrap();
    fs::remove_file(root.join("make-response.json")).unwrap();
    let late = root.join("response.json");
    let made = std::process::Command::new("mkfifo").arg(&late).status();
    assert!(made.unwrap().success());
    site.submit(FIRST).await;
    // It opens once tree has the request.
    let open = move || fs::File::options().write(true).open(late).unwrap();
    let mut late = tokio::task::spawn_blocking(open).await.unwrap();
    // The successor finds no checkout and ends the build.
    let mut cfg = site.fixture.lane.cfg.clone();
    cfg.root = root.join("next");
    let next = Worker::new(Lane::new(cfg).await.unwrap());
    let ownership = next.start(site.h.clone()).await.unwrap();
    let ended = site.saved(FIRST).await;
    assert!(
        !pending(&ended) && ended["taking_tree"].is_null(),
        "{ended}"
    );
    // Then the former builder gets it, and tree refuses to take it back.
    let dir: Value = serde_json::from_slice(&answer).unwrap();
    let row = json!([{"host":"host-a","key":PLACE,"path":dir["dir"],
        "user":{"kind":"build","build":FIRST}}]);
    fs::write(root.join("list.json"), row.to_string()).unwrap();
    let free = fs::read(root.join("free.json")).unwrap();
    fs::remove_file(root.join("free.json")).unwrap();
    site.worker.fenced.cancel();
    for c in site.worker.active.lock().unwrap().values() {
        c.cancel();
    }
    // The first such wake, so the successor has looked only in its start until now.
    let wake = owner::late_doc("host-a");
    let told = site.memory.gate(&format!("get:{wake}"));
    late.write_all(&answer).unwrap();
    drop(late);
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
    site.worker.drained().await;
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
    let repeat = async {
        listed.reached().await;
        let read = site.memory.gate(&format!("get:{name}"));
        listed.open();
        read.reached().await;
        site.submit(FIRST).await;
        tokio::task::yield_now().await;
        read.open();
    };
    let (adopted, ()) = tokio::join!(site.worker.adopt(&site.h), repeat);
    adopted.unwrap();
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
    let start = soon("the first figures", next()).await;
    assert_eq!(start["in_force"]["figures"]["step_pool_gib"], 32, "{start}");
    assert_eq!(start["in_force"]["pool_bytes"], 32u64 << 30);

    // A bad value, with a good one beside it: nothing changes, and the reason shows.
    // Before the build: paused time cannot end a wait while a step waits in its thread.
    let bad = set(json!({"step_pool_gib":{"host-a":40},"step_poll_ms":{"host-a":0}})).await;
    let row = soon("the refused set", next()).await;
    assert_eq!(row["in_force"], start["in_force"]);
    let why = "step_poll_ms must be from 100 to 60000, not 0";
    assert_eq!(row["refused"], json!({"rules_revision":bad,"error":why}));

    // Each built-in check asks for 32 GiB. Another step holds 1 to the end of the test.
    let pool = site.worker.lane.pool().unwrap();
    let wait = crate::exec::ResourceWait::unbounded("the test", &Cancel::default());
    let _held = pool.build().provision(1 << 30, &wait).unwrap();
    site.submit(FIRST).await;
    soon("the refusal", pool.blocked.notified()).await;

    let good = set(json!({"step_pool_gib":{"host-a":40,"host-b":7},"later":{"host-a":1}})).await;
    let row = soon("the new figures", next()).await;
    assert_eq!(row["in_force"]["figures"]["step_pool_gib"], 40, "{row}");
    assert_eq!(row["in_force"]["rules_revision"], good);
    assert_eq!(
        (&row["refused"], &row["unknown"]),
        (&Value::Null, &json!(["later"]))
    );
    let ended = soon("the held step", site.ended(FIRST)).await;
    assert_eq!(ended["status"], "pass", "{ended}");
    site.worker.drained().await;

    // Without the row the host file's figure is in force again.
    set(json!({})).await;
    let row = soon("the host file's figures", next()).await;
    assert_eq!(row["in_force"]["figures"], start["in_force"]["figures"]);
    shown.0.abort();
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
    let mut next = async || soon("the row", rows.next()).await.unwrap().unwrap().value;
    let mut armed = async || soon("the retry", waits.recv()).await.unwrap();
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
