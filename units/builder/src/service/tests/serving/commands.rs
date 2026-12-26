//! Real Git fetch, process records, and filesystem metadata on a running clock.
use super::super::*;
use crate::integration::LinkedFixture;
use std::fs;

const PLACE: &str = "host-a=hgl-ai=12";
struct Site {
    fixture: LinkedFixture,
    h: Bus,
    worker: Worker,
}

impl Site {
    async fn new(recipe: &str) -> Self {
        let recipe = format!("repo='hgl-ai'\nunit='demo'\n{recipe}");
        let mut fixture = LinkedFixture::with_recipe(&recipe).await;
        fixture.change();
        let src = fixture.linked("task", ".tasks/hgl-ai#12", &fixture.head);
        fixture.play("make", PLACE, &src);
        let free = json!({"key":PLACE,"freed":true});
        fs::write(fixture.root.join("free.json"), free.to_string()).unwrap();
        fixture.lane.cfg.resources.concurrency = 0;
        let (_, h) = on(MemoryHub::new(Arc::new(hgl_ai_kit::UtcClock)));
        let worker = Worker::new(Lane::new(fixture.lane.cfg.clone()).await.unwrap());
        worker.shows.send_replace(Some(1));
        Self { fixture, h, worker }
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

async fn over(site: &Site, id: &str, body: Value) -> Result<Changed> {
    let ov = serde_json::from_value(body.clone()).unwrap();
    let mut ask = message(&body);
    ask.env.id = id.into();
    site.worker.way(site.h.clone(), &ask, &ov).await
}

/// hgl-ai#4390: from the start that keeps the checkout to a build in it.
#[tokio::test]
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

/// hgl-ai#3217: the retry keeps the inode, length and mtime. Only ctime
/// distinguishes the report that it wrote.
#[tokio::test]
async fn a_retry_rewrites_a_report_in_place_and_restores_its_mtime() {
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
    let retry = format!(
        "version() {{ stat -c %i:%s:%y report.xml 2>/dev/null || stat -f %i:%z:%Fm report.xml; }}\n\
         v=$(version) && [ -n \"$v\" ] || {{ rm report.xml; exit 1; }}\n\
         touch -r report.xml stamp && printf '%s' '{new}' > report.xml &&\n\
         touch -r stamp report.xml && [ \"$v\" = \"$(version)\" ] || rm report.xml\nexit 1"
    );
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
    assert_eq!(s.status, BuildStatus::Fail, "{s:?}");
    let step = s.steps.iter().find(|s| s.name == "check").unwrap();
    assert_eq!(step.status, StepStatus::Fail);
    assert!(step.first_attempt.is_some());
    assert_eq!((s.tests.passed, s.tests.failed), (1, 1));
    assert_eq!(s.tests.failures[0].name, "new");
    assert_eq!(step.artifacts, ["artifacts/check/report.xml"]);
}
