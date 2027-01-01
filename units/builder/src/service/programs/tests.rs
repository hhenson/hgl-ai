//! The looks, the claims and the store, with a main and builds of the test's own.
use super::*;
use crate::service::tests::{Waits, on, worker};
use hgl_ai_kit::{clock::ScriptedClock, hub::memory::MemoryHub};
use std::sync::mpsc;
use tokio::sync::Notify;

const DEMO: &str = "demo";
const PEER: &str = "host-b";

fn commit(c: char) -> String {
    c.to_string().repeat(40)
}

/// Main of the one repository, and what was asked of its builder.
#[derive(Default)]
struct Main {
    root: std::path::PathBuf,
    /// The commits of main, the tip last.
    commits: Mutex<Vec<String>>,
    built: Mutex<Vec<String>>,
    fails: Mutex<Option<&'static str>>,
    /// The next build tells the one and waits for the other.
    hold: Mutex<Option<(tokio::sync::oneshot::Sender<()>, mpsc::Receiver<()>)>>,
    ended: Notify,
}

impl Main {
    fn land(&self, c: char) {
        self.commits.lock().unwrap().push(commit(c));
    }

    fn hold(&self) -> (tokio::sync::oneshot::Receiver<()>, mpsc::Sender<()>) {
        let (started, up) = tokio::sync::oneshot::channel();
        let (go, resume) = mpsc::channel();
        *self.hold.lock().unwrap() = Some((started, resume));
        (up, go)
    }

    fn built(&self) -> Vec<String> {
        self.built.lock().unwrap().clone()
    }
}

impl Maker for Main {
    fn look(&self, _: &str, commits: &[String], _: &[Row]) -> Result<Seen> {
        let main = self.commits.lock().unwrap();
        let behind = |c: &String| {
            let at = main.iter().position(|m| m == c)?;
            Some((c.clone(), (main.len() - 1 - at) as u64))
        };
        Ok(Seen {
            tip: main.last().context("no main")?.clone(),
            landed: commits.iter().filter_map(behind).collect(),
            elsewhere: Default::default(),
        })
    }

    fn build(&self, ask: &Ask, cancel: &Cancel) -> Result<Built> {
        self.built.lock().unwrap().push(ask.main_sha.clone());
        let hold = self.hold.lock().unwrap().take();
        if let Some((started, resume)) = hold {
            let _ = started.send(());
            let _ = resume.recv();
        }
        self.ended.notify_one();
        ensure!(!cancel.is_cancelled(), "ended");
        if let Some(why) = *self.fails.lock().unwrap() {
            bail!("{why}");
        }
        Ok(Built::of(&self.root, ask.main_sha.as_bytes()))
    }
}

struct Site {
    _root: tempfile::TempDir,
    memory: MemoryHub,
    clock: ScriptedClock,
    h: Bus,
    worker: Worker,
    main: Arc<Main>,
    looked: BTreeMap<Program, (Row, Time)>,
}

fn rule() -> Value {
    json!({"name":"democ","unit":"demo","step":"build","file":"out/democ","for":"Compiles."})
}

impl Site {
    async fn new() -> Self {
        let (memory, clock) = MemoryHub::scripted();
        Self::with(memory, clock).await
    }

    async fn with(memory: MemoryHub, clock: ScriptedClock) -> Self {
        let (memory, h) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let worker = worker(root.path()).await;
        let main = Arc::new(Main {
            root: worker.lane.cfg.root.clone(),
            ..Default::default()
        });
        main.land('a');
        let site = Self {
            _root: root,
            memory,
            clock,
            h,
            worker: worker.with_programs(main.clone()),
            main,
            looked: Default::default(),
        };
        site.set(json!({DEMO:[rule()]})).await;
        site
    }

    async fn set(&self, programs: Value) {
        let rules = self.memory.connect("rules");
        let value = json!({"turn_programs":programs});
        owner::replace(&rules, RULES, value).await.unwrap();
    }

    fn name(&self) -> String {
        let of = program_key(DEMO, &self.worker.lane.platform(), "democ").unwrap();
        format!("{PROGRAMS}{of}")
    }

    async fn doc(&self) -> Option<Value> {
        let doc = self.h.doc_get(&self.name()).await.unwrap();
        doc.map(|d| d.value)
    }

    async fn write(&self, change: impl FnOnce(&mut Value)) {
        let mut doc = self.h.doc_get(&self.name()).await.unwrap().unwrap();
        change(&mut doc.value);
        self.h
            .doc_update(&doc.name, doc.value, doc.revision)
            .await
            .unwrap();
    }

    /// One look, and the builds that it asks for.
    async fn look(&mut self) {
        self.worker
            .look_at_programs(self.h.as_ref(), &mut self.looked, &mut Value::Null)
            .await
            .unwrap();
        loop {
            let next = self.worker.programs.due.lock().unwrap().pop_first();
            let Some((program, due)) = next else { return };
            self.worker
                .make_program(&self.h, program, due)
                .await
                .unwrap();
        }
    }

    /// Once the document names the commit `c`.
    async fn kept(&self, c: char) -> Value {
        let mut docs = self.h.doc_watch(&self.name()).await.unwrap();
        loop {
            let doc = docs.next().await.unwrap().unwrap().value;
            if doc["kept"]["main_sha"] == commit(c) {
                return doc;
            }
        }
    }

    fn bytes(&self) -> Vec<String> {
        let of = self.name().strip_prefix(PROGRAMS).unwrap().to_owned();
        let dir = self.worker.lane.cfg.root.join("programs").join(of);
        let entries = std::fs::read_dir(dir).into_iter().flatten();
        let names = entries.map(|e| e.unwrap().file_name().into_string().unwrap());
        names.collect()
    }

    async fn ask(&self, main_sha: &str, digest: &str, bytes: &str) -> Reply {
        let mut ask: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/builder/req.builder.program.v1.examples/ok/first-chunk.json"
        ))
        .unwrap();
        let platform = self.worker.lane.platform();
        ask["body"] = json!({"repo":DEMO,"platform":platform,"name":"democ",
            "main_sha":main_sha,"digest":digest,"bytes":bytes});
        let place = hgl_ai_kit::Place::new("REQ", 1);
        let ask = Message::decode(ask.to_string().as_bytes(), place).unwrap();
        self.worker.request(self.h.clone(), &ask).await.unwrap()
    }
}

/// The document by its published schema.
fn check(doc: &Value) {
    let errors = Contracts::built()
        .unwrap()
        .check("doc.builder.program.v1", doc);
    assert!(errors.is_empty(), "{errors:?} in {doc}");
}

#[test]
fn a_row_is_taken_by_the_reader_checks() {
    assert_eq!(
        rows_of(DEMO, &json!([rule()])).unwrap()[0].max_age_hours,
        72
    );
    let named = |i: usize| {
        let mut row = rule();
        row["name"] = format!("p{i}").into();
        row["file"] = format!("out/p{i}").into();
        row
    };
    assert!(rows_of(DEMO, &(0..8).map(named).collect()).is_ok());
    assert!(rows_of(DEMO, &(0..9).map(named).collect()).is_err());
    assert!(rows_of(DEMO, &json!([rule(), rule()])).is_err());
    assert!(rows_of("../demo", &json!([rule()])).is_err());
    let mut other = rule();
    other["file"] = "out/other".into();
    assert!(rows_of(DEMO, &json!([other])).is_err());
}

#[test]
fn what_is_due_follows_main_the_row_the_bytes_and_the_age() {
    let row = &rows_of(DEMO, &json!([rule()])).unwrap()[0];
    let now = parse_stamp("20270103T000000Z").unwrap();
    let (tip, old) = (commit('b'), commit('a'));
    let decide = |doc: &Value, bytes, again| next(("host-a", now), row, doc, &tip, bytes, again);
    let kept = |host: &str, at: &str| {
        json!({"kept":{"main_sha":tip,"unit":"demo","step":"build","file":"out/democ",
            "host":host,"current_at":at}})
    };
    assert_eq!(decide(&Value::Null, false, false), Next::Build);
    let own = kept("host-a", "20270102T000000Z");
    assert_eq!(decide(&own, true, false), Next::Renew);
    assert_eq!(decide(&own, false, false), Next::Build);
    // Another host's program is its own to renew, until half of the 72 hours.
    let fresh = kept(PEER, "20270101T120001Z");
    assert_eq!(decide(&fresh, false, false), Next::Rest);
    let stale = kept(PEER, "20270101T120000Z");
    assert_eq!(decide(&stale, false, false), Next::Build);
    for (field, value) in [
        ("main_sha", json!(old)),
        ("unit", json!("other")),
        ("step", json!("other")),
        ("file", json!("other/democ")),
        ("with", json!(["out/lib"])),
    ] {
        let mut doc = own.clone();
        doc["kept"][field] = value;
        assert_eq!(decide(&doc, true, false), Next::Build, "{field}");
    }
    let mut failed = own.clone();
    failed["kept"]["main_sha"] = old.into();
    failed["failed"] = json!({"main_sha":tip});
    assert_eq!(decide(&failed, true, false), Next::Rest);
    assert_eq!(decide(&failed, true, true), Next::Build);
    for (host, until, due) in [
        (PEER, "20270103T000001Z", Next::Rest),
        (PEER, "20270103T000000Z", Next::Build),
        // No other process of this host builds.
        ("host-a", "20270103T000001Z", Next::Build),
    ] {
        let doc = json!({"trying":{"main_sha":tip,"host":host,"until":until}});
        assert_eq!(decide(&doc, false, false), due, "{host} {until}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_start_a_landing_a_setting_and_the_clock_each_build_the_tip() {
    let site = Site::new().await;
    let follow = {
        let (worker, h) = (site.worker.clone(), site.h.clone());
        tokio::spawn(async move { worker.follow_programs(&h).await })
    };
    check(&site.kept('a').await);

    // The commit that the event names is not in main.
    site.main.land('b');
    let mut event: Value = serde_json::from_str(include_str!(
        "../../../../../contracts/lander/evt.lander.landed.v1.examples/ok/by-rules.json"
    ))
    .unwrap();
    event["env"]["about"]["repo"] = DEMO.into();
    event["body"]["merge"]["resulting_main"] = commit('f').into();
    event["body"]["units"] = json!([]);
    let place = hgl_ai_kit::Place::new("EVT", 1);
    let event = Message::decode(event.to_string().as_bytes(), place).unwrap();
    site.worker.deliver(site.h.clone(), &event).await.unwrap();
    site.kept('b').await;

    site.main.land('c');
    let mut row = rule();
    row["with"] = json!(["out/lib"]);
    site.set(json!({DEMO:[row]})).await;
    let doc = site.kept('c').await;
    assert_eq!(doc["kept"]["with"], json!(["out/lib"]));
    check(&doc);

    // No event came for this one.
    site.main.land('d');
    site.clock.advance(chrono::Duration::hours(18));
    site.kept('d').await;
    assert_eq!(site.main.built(), ['a', 'b', 'c', 'd'].map(commit));
    follow.abort();
}

#[tokio::test(start_paused = true)]
async fn gates_and_ready_builds_go_first_and_the_tip_is_read_after_the_wait() {
    let site = Site::new().await;
    let end = Cancel::default();
    let busy = {
        let first = json!({"id":"first","repo":DEMO,"purpose":"ready","issue":1});
        site.worker.slots.for_build(&first, &end).await.unwrap()
    };
    let mut looked = BTreeMap::new();
    site.worker
        .look_at_programs(site.h.as_ref(), &mut looked, &mut Value::Null)
        .await
        .unwrap();
    let (program, due) = site
        .worker
        .programs
        .due
        .lock()
        .unwrap()
        .pop_first()
        .unwrap();
    let mut made = Box::pin(site.worker.make_program(&site.h, program, due));
    assert!(futures::poll!(&mut made).is_pending());
    let ready = json!({"id":"ready","repo":DEMO,"purpose":"ready","issue":2});
    let mut later = Box::pin(site.worker.slots.for_build(&ready, &end));
    assert!(futures::poll!(&mut later).is_pending());
    drop(busy);
    assert!(futures::poll!(&mut made).is_pending());
    let ready = later.await.unwrap();
    assert!(futures::poll!(&mut made).is_pending());
    // Nothing is claimed while it waits.
    assert_eq!(site.doc().await, None);
    site.main.land('b');
    site.main.land('c');
    drop(ready);
    made.await.unwrap();
    assert_eq!(site.main.built(), [commit('c')]);
}

#[tokio::test(start_paused = true)]
async fn a_failed_build_keeps_the_last_program_and_waits_for_the_periodic_look() {
    let mut site = Site::new().await;
    site.look().await;
    let kept = site.doc().await.unwrap()["kept"].clone();
    site.main.land('b');
    *site.main.fails.lock().unwrap() = Some("step build failed\nwith a second line");
    site.look().await;
    let doc = site.doc().await.unwrap();
    check(&doc);
    assert_eq!(doc["kept"], kept);
    assert_eq!(doc["failed"]["main_sha"], commit('b'));
    assert!(doc["trying"].is_null());
    assert_eq!(site.bytes(), [field(&kept, "digest").unwrap()]);

    *site.main.fails.lock().unwrap() = None;
    site.look().await;
    assert_eq!(site.main.built().len(), 2);
    site.clock.advance(chrono::Duration::hours(18));
    site.look().await;
    let doc = site.doc().await.unwrap();
    assert_eq!(doc["kept"]["main_sha"], commit('b'));
    assert!(doc["failed"].is_null());
    // The replaced one is gone with the next sweep.
    site.look().await;
    assert_eq!(site.bytes(), [field(&doc["kept"], "digest").unwrap()]);
}

#[tokio::test(start_paused = true)]
async fn only_the_host_with_the_bytes_says_that_a_program_is_current() {
    let mut site = Site::new().await;
    site.look().await;
    site.clock.advance(chrono::Duration::hours(1));
    site.look().await;
    let doc = site.doc().await.unwrap();
    assert_eq!(doc["kept"]["current_at"], utc_stamp(site.h.clock().now()));
    assert_eq!(site.main.built().len(), 1);

    let of = site.name().strip_prefix(PROGRAMS).unwrap().to_owned();
    let path = Store::new(&site.worker.lane.cfg.root)
        .path(&of, field(&doc["kept"], "digest").unwrap())
        .unwrap();
    std::fs::write(path, "other bytes").unwrap();
    site.look().await;
    assert_eq!(site.main.built().len(), 2);

    site.write(|doc| doc["kept"]["host"] = PEER.into()).await;
    let current = site.doc().await.unwrap();
    site.clock.advance(chrono::Duration::hours(35));
    site.look().await;
    assert_eq!(site.doc().await.unwrap(), current);
    assert!(site.bytes().is_empty());
    site.clock.advance(chrono::Duration::hours(1));
    site.look().await;
    assert_eq!(site.doc().await.unwrap()["kept"]["host"], "host-a");
    assert_eq!(site.main.built().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_commit_that_left_main_and_a_removed_row_lose_their_program() {
    let mut site = Site::new().await;
    site.look().await;
    *site.main.commits.lock().unwrap() = vec![commit('e')];
    *site.main.fails.lock().unwrap() = Some("no");
    site.look().await;
    let doc = site.doc().await.unwrap();
    assert!(doc["kept"].is_null(), "{doc}");
    assert_eq!(doc["failed"]["main_sha"], commit('e'));
    site.look().await;
    assert!(site.bytes().is_empty());

    *site.main.fails.lock().unwrap() = None;
    site.main.land('f');
    site.look().await;
    assert_eq!(site.bytes().len(), 1);
    // What cannot be read says nothing of a row.
    site.set(json!({DEMO:[{"name":"democ"}]})).await;
    site.look().await;
    assert_eq!(site.bytes().len(), 1);
    site.set(json!({DEMO:[]})).await;
    site.look().await;
    assert_eq!(site.doc().await, None);
    assert!(site.bytes().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_build_that_main_or_its_row_has_left_behind_names_no_program() {
    for how in ["left main", "older", "no row", "taken over"] {
        let mut site = Site::new().await;
        site.look().await;
        site.main.land('b');
        let (started, go) = site.main.hold();
        let main = site.main.clone();
        let (h, memory) = (site.h.clone(), site.memory.clone());
        let name = site.name();
        let change = async {
            started.await.unwrap();
            let mut doc = h.doc_get(&name).await.unwrap().unwrap();
            assert_eq!(doc.value["trying"]["main_sha"], commit('b'));
            check(&doc.value);
            match how {
                "left main" => *main.commits.lock().unwrap() = ['a', 'c'].map(commit).into(),
                "older" => {
                    main.land('c');
                    doc.value["kept"]["main_sha"] = commit('c').into();
                    doc.value["kept"]["host"] = PEER.into();
                }
                "no row" => {
                    let rules = memory.connect("rules");
                    owner::replace(&rules, RULES, json!({})).await.unwrap();
                }
                _ => doc.value["trying"]["host"] = PEER.into(),
            }
            let last = doc.value["kept"].clone();
            h.doc_update(&name, doc.value, doc.revision).await.unwrap();
            go.send(()).unwrap();
            last
        };
        let (last, ()) = tokio::join!(change, site.look());
        let doc = site.doc().await.unwrap();
        assert_eq!(doc["kept"], last, "{how}");
        assert!(doc["failed"].is_null(), "{how}");
        let trying = &doc["trying"];
        assert_eq!(trying["host"] == PEER, how == "taken over", "{how} {doc}");
        assert_eq!(trying.is_null(), how != "taken over", "{how} {doc}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_ends_the_build_and_its_claim_and_says_nothing_of_the_commit() {
    let mut site = Site::new().await;
    let (started, go) = site.main.hold();
    let (worker, main) = (site.worker.clone(), site.main.clone());
    let stop = async {
        started.await.unwrap();
        worker.quiesce();
    };
    tokio::join!(stop, site.look());
    let doc = site.doc().await.unwrap();
    assert!(doc["trying"].is_null() && doc["failed"].is_null() && doc["kept"].is_null());
    // Its thread has the checkout until it is done.
    go.send(()).unwrap();
    main.ended.notified().await;
    assert!(!worker.slots.written().await);
}

#[tokio::test(start_paused = true)]
async fn only_the_program_that_the_document_names_is_served() {
    let mut site = Site::new().await;
    site.look().await;
    let doc = site.doc().await.unwrap();
    let (main, digest) = (
        commit('a'),
        field(&doc["kept"], "digest").unwrap().to_owned(),
    );
    let reply = site.ask(&main, &digest, "10-4096").await;
    let value = reply.value.unwrap();
    assert_eq!(value["size"], 40);
    let data = STANDARD.decode(field(&value, "data").unwrap()).unwrap();
    assert_eq!(data, &main.as_bytes()[10..]);
    for (main, digest) in [
        (commit('b'), digest.clone()),
        (main.clone(), "0".repeat(64)),
    ] {
        let reply = site.ask(&main, &digest, "0-10").await;
        assert_eq!(reply.state, hgl_ai_kit::State::Refused);
        assert!(reply.value.is_none());
    }
    site.main.land('b');
    site.look().await;
    let reply = site.ask(&main, &digest, "0-10").await;
    assert_eq!(reply.state, hgl_ai_kit::State::Refused);
}

#[tokio::test(start_paused = true)]
async fn a_look_that_fails_is_tried_again_after_a_growing_pause() {
    let clock = ScriptedClock::at_epoch();
    let (armed, mut waits) = tokio::sync::mpsc::unbounded_channel();
    let memory = MemoryHub::new(Arc::new(Waits {
        clock: clock.clone(),
        armed,
    }));
    let site = Site::with(memory, clock).await;
    site.main.commits.lock().unwrap().clear();
    let follow = {
        let (worker, h) = (site.worker.clone(), site.h.clone());
        tokio::spawn(async move { worker.follow_programs(&h).await })
    };
    for seconds in [30, 60, 120, 240, 480, 960] {
        let pause = loop {
            // The last pause can be armed twice, as the rules are heard meanwhile. Without a
            // row that was looked at, the periodic look is never.
            let wait = waits.recv().await.unwrap();
            if wait.num_seconds() >= seconds && wait < chrono::Duration::days(1) {
                break wait;
            }
        };
        assert_eq!(pause.num_seconds(), seconds);
        site.clock.advance(pause);
    }
    site.main.land('a');
    site.worker.programs.look.notify_one();
    site.kept('a').await;
    follow.abort();
}
