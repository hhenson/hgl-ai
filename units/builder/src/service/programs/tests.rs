//! The looks, the claims and the store, with a main and builds of the test's own.
use super::*;
use crate::service::tests::{Waits, on, worker};
use hgl_ai_kit::{clock::ScriptedClock, hub::memory::MemoryHub};
use std::sync::mpsc;
use tokio::sync::Notify;

const DEMO: &str = "demo";
const PEER: &str = "host-b";
/// A repository that cannot be looked at.
const BROKEN: &str = "broken";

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
    ids: Mutex<Vec<String>>,
    /// Its recipe has every step for other platforms alone.
    elsewhere: AtomicBool,
    fails: Mutex<Option<&'static str>>,
    /// The next build tells the one and waits for the other.
    hold: Mutex<Option<(tokio::sync::oneshot::Sender<()>, mpsc::Receiver<()>)>>,
    stopped: Arc<Notify>,
    /// The stop that the commands of the last build go by.
    stop: Mutex<Option<crate::exec::BuildStop>>,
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
    fn look(&self, repo: &str, commits: &[String], rows: &[Row]) -> Result<Seen> {
        ensure!(repo != BROKEN, "no such repository");
        let main = self.commits.lock().unwrap();
        let elsewhere = rows.iter().filter(|_| self.elsewhere.load(SeqCst));
        let behind = |c: &String| {
            let at = main.iter().position(|m| m == c)?;
            Some((c.clone(), (main.len() - 1 - at) as u64))
        };
        Ok(Seen {
            tip: main.last().context("no main")?.clone(),
            landed: commits.iter().filter_map(behind).collect(),
            elsewhere: elsewhere
                .map(|row| (row.unit.clone(), row.step.clone()))
                .collect(),
        })
    }

    fn build(&self, ask: &Ask, cancel: &Cancel) -> Result<Built> {
        self.built.lock().unwrap().push(ask.main_sha.clone());
        *self.stop.lock().unwrap() = Some(crate::exec::build_stop());
        let stopped = self.stopped.clone();
        let _hook = cancel.hook(move || stopped.notify_one());
        self.ids.lock().unwrap().push(ask.id.clone());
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
    looks: Looks,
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
        worker.admit();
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
            looks: Default::default(),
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

    fn follow(&self) -> tokio::task::JoinHandle<()> {
        self.follow_on(self.h.clone())
    }

    fn follow_on(&self, h: Bus) -> tokio::task::JoinHandle<()> {
        let worker = self.worker.clone();
        tokio::spawn(async move { worker.follow_programs(&h).await })
    }

    /// One look, and the builds that it asks for.
    async fn look(&mut self) {
        self.worker
            .look_at_programs(self.h.as_ref(), &mut self.looks)
            .await
            .unwrap();
        loop {
            let next = self.worker.programs.due.lock().unwrap().pop_front();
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
        let dir = self.worker.lane.cfg.root.join("programs");
        let dir = dir.join(hex::encode(<sha2::Sha256 as sha2::Digest>::digest(of)));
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
    // `kept` keeps its four-field comparison even when `max_age_hours` changes, while
    // `failed.row` compares the effective age too.
    let mut short = row.clone();
    short.max_age_hours = 1;
    assert_eq!(
        next(("host-a", now), &short, &own, &tip, true, false),
        Next::Renew
    );
    failed["failed"]["row"] = json!({"unit":"demo","step":"build","file":"out/democ",
        "with":[],"max_age_hours":72});
    assert_eq!(decide(&failed, true, false), Next::Rest);
    assert_eq!(
        next(("host-a", now), &short, &failed, &tip, true, false),
        Next::Build
    );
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
    let follow = site.follow();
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
    let mut looks = Looks::default();
    site.worker
        .look_at_programs(site.h.as_ref(), &mut looks)
        .await
        .unwrap();
    let (program, due) = site
        .worker
        .programs
        .due
        .lock()
        .unwrap()
        .pop_front()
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
    let site = Site::new().await;
    let (started, go) = site.main.hold();
    let (worker, h) = (site.worker.clone(), site.h.clone());
    let mut ownership = tokio::spawn(async move {
        worker.follow_programs(&h).await;
        Ok(())
    });
    started.await.unwrap();
    // While the blocking build runs, its live build file is held for any successor to see.
    let other = crate::live::Live::new(&site.worker.lane.cfg.root);
    assert_eq!(other.others().unwrap().builds.len(), 1);
    assert!(!site.doc().await.unwrap()["trying"].is_null());

    // Handover must wait until the blocking build finishes and `end_program` clears `trying`.
    let mut handing = Box::pin(site.worker.hand_over(site.h.as_ref(), &mut ownership));
    assert!(futures::poll!(&mut handing).is_pending());
    // Wait until `run_program` cancels the build on `none_starts()`.
    site.main.stopped.notified().await;
    assert!(futures::poll!(&mut handing).is_pending());
    assert_eq!(other.others().unwrap().builds.len(), 1);
    assert!(!site.doc().await.unwrap()["trying"].is_null());

    go.send(()).unwrap();
    site.main.ended.notified().await;
    assert!(handing.await);
    assert!(ownership.is_finished());
    let doc = site.doc().await.unwrap();
    assert!(doc["trying"].is_null() && doc["failed"].is_null() && doc["kept"].is_null());
    assert!(other.others().unwrap().builds.is_empty());
    assert!(!site.worker.slots.written().await);
}

#[tokio::test(start_paused = true)]
async fn a_second_stop_kills_a_program_build_that_does_not_end() {
    // Also after its limit, when no stop has come yet.
    for late in [false, true] {
        let site = Site::new().await;
        let (started, go) = site.main.hold();
        let follow = site.follow();
        started.await.unwrap();
        if late {
            site.clock
                .advance(chrono::Duration::from_std(LIMIT).unwrap());
        } else {
            site.worker.quiesce();
        }
        site.main.stopped.notified().await;
        let kill = site.main.stop.lock().unwrap().clone().unwrap().kill;
        assert!(!kill.is_cancelled(), "its grace is not over");
        // What `cli::serve` does at the second stop.
        follow.abort();
        let _ = follow.await;
        assert!(kill.is_cancelled(), "late: {late}");
        go.send(()).unwrap();
        site.main.ended.notified().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_builder_resumed_while_it_looks_still_starts_its_programs() {
    let site = Site::new().await;
    let control = "doc.builder.control.host-a";
    let set = |state| owner::replace(site.h.as_ref(), control, json!({"state":state}));
    set("draining").await.unwrap();
    // The look has read `draining`, and the state changes before it goes on.
    let read = site.memory.gate(&format!("get:{control}"));
    let follow = site.follow();
    read.reached().await;
    set("active").await.unwrap();
    read.open();
    assert_eq!(site.kept('a').await["kept"]["main_sha"], commit('a'));
    follow.abort();
}

#[tokio::test(start_paused = true)]
async fn a_drained_or_unadmitted_builder_does_not_claim_or_build_programs() {
    let site = Site::new().await;
    let control = "doc.builder.control.host-a";
    owner::replace(site.h.as_ref(), control, json!({"state":"draining"}))
        .await
        .unwrap();
    let drained_read = site.memory.gate(&format!("get:{control}"));
    let follow = site.follow();
    // Wait until `build_programs` reads `draining` from the control document.
    drained_read.reached().await;
    drained_read.open();
    tokio::task::yield_now().await;
    assert!(site.doc().await.is_none());
    assert!(site.main.built().is_empty());

    // A landing while drained still neither claims `trying` nor builds.
    let look_rules = site.memory.gate(&format!("get:{RULES}"));
    site.main.land('b');
    site.worker.landed_programs(DEMO);
    look_rules.reached().await;
    look_rules.open();
    tokio::task::yield_now().await;
    assert!(site.doc().await.is_none());
    assert!(site.main.built().is_empty());

    // Resuming lets the queued program build start immediately.
    owner::replace(site.h.as_ref(), control, json!({"state":"active"}))
        .await
        .unwrap();
    let doc = site.kept('b').await;
    assert_eq!(doc["kept"]["main_sha"], commit('b'));
    follow.abort();

    // Draining while waiting for a slot cancels the claim once the slot comes free.
    let site = Site::new().await;
    let end = Cancel::default();
    let busy = {
        let first = json!({"id":"first","repo":DEMO,"purpose":"ready","issue":1});
        site.worker.slots.for_build(&first, &end).await.unwrap()
    };
    let row = rows_of(DEMO, &json!([rule()])).unwrap().remove(0);
    let program = (DEMO.to_owned(), "democ".to_owned());
    let due = Due { row, again: false };
    let mut made = Box::pin(site.worker.make_program(&site.h, program, due));
    assert!(futures::poll!(&mut made).is_pending());
    owner::replace(site.h.as_ref(), control, json!({"state":"draining"}))
        .await
        .unwrap();
    drop(busy);
    assert!(!made.await.unwrap());
    assert!(site.doc().await.is_none());
    assert!(site.main.built().is_empty());

    // Before `admit()` (`can_start` false), `make_program` also refuses to claim or build.
    let (memory, _clock) = MemoryHub::scripted();
    let (memory, h) = on(memory);
    let root = tempfile::tempdir().unwrap();
    let main = Arc::new(Main {
        root: root.path().join("builder"),
        ..Default::default()
    });
    main.land('a');
    let worker = worker(root.path()).await.with_programs(main.clone());
    let rules = memory.connect("rules");
    owner::replace(&rules, RULES, json!({"turn_programs":{DEMO:[rule()]}}))
        .await
        .unwrap();
    let row = rows_of(DEMO, &json!([rule()])).unwrap().remove(0);
    let started = worker
        .make_program(&h, (DEMO.into(), "democ".into()), Due { row, again: false })
        .await
        .unwrap();
    assert!(!started);
    assert!(main.built().is_empty());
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
    let follow = site.follow();
    for seconds in [30, 60, 120, 240, 480, 960] {
        let pause = loop {
            // The last pause can be armed twice, as the rules are heard meanwhile.
            let wait = waits.recv().await.unwrap();
            if wait.num_seconds() >= seconds {
                break wait;
            }
        };
        assert_eq!(pause.num_seconds(), seconds);
        site.clock.advance(pause);
    }
    site.main.land('a');
    site.worker.landed_programs(DEMO);
    site.kept('a').await;
    follow.abort();
}

#[test]
fn a_repository_that_fails_delays_its_own_looks_alone() {
    let now = parse_stamp("20270103T000000Z").unwrap();
    let row = |hours: u32| {
        let mut row = rule();
        row["max_age_hours"] = hours.into();
        rows_of(DEMO, &json!([row])).unwrap().remove(0)
    };
    let program = |repo: &str| (repo.to_owned(), "democ".to_owned());
    let mut looks = Looks::default();
    assert_eq!(looks.due(), Time::MAX_UTC);
    looks.rows.insert(program(DEMO), (row(1), now));
    // The rules have a shorter age than the last look that went well.
    looks.rows.insert(program(BROKEN), (row(72), now));
    let rows = [row(8), row(2)];
    let retry = chrono::Duration::minutes(1);
    let minutes = chrono::Duration::minutes;
    // The pause never passes a quarter of the age of its own rows.
    for (fails, pause) in [1, 2, 4, 8, 16, 30, 30].into_iter().enumerate() {
        looks.failed(BROKEN, &rows, now, retry);
        assert_eq!(looks.late[BROKEN], (fails as u32 + 1, now + minutes(pause)));
        assert_eq!(looks.due(), now + minutes(pause.min(15)));
    }
    // Overdue rows of the one that fails ask for nothing before that.
    looks.rows.get_mut(&program(BROKEN)).unwrap().1 = now - minutes(300);
    assert_eq!(looks.due(), now + minutes(15));
}

#[tokio::test(start_paused = true)]
async fn a_failing_repository_does_not_stop_the_periodic_look_of_another() {
    let site = Site::new().await;
    let mut hourly = rule();
    hourly["max_age_hours"] = 1.into();
    site.set(json!({BROKEN:[rule()], DEMO:[hourly]})).await;
    let follow = site.follow();
    site.kept('a').await;
    site.main.land('b');
    site.clock.advance(chrono::Duration::minutes(15));
    site.kept('b').await;
    follow.abort();
}

#[tokio::test(start_paused = true)]
async fn a_program_whose_main_moves_waits_behind_the_others() {
    let site = Site::new().await;
    let mut other = rule();
    other["name"] = "another".into();
    other["file"] = "out/another".into();
    site.set(json!({DEMO:[other, rule()]})).await;
    let mut looks = Looks::default();
    let order = || {
        let due = site.worker.programs.due.lock().unwrap();
        let names = due.iter().map(|((_, name), _)| name.clone());
        names.collect::<Vec<_>>()
    };
    let h = site.h.as_ref();
    site.worker.look_at_programs(h, &mut looks).await.unwrap();
    assert_eq!(order(), ["another", "democ"]);
    for c in ['b', 'c'] {
        let first = site.worker.programs.due.lock().unwrap().pop_front();
        let (program, due) = first.unwrap();
        let name = program.1.clone();
        site.worker
            .make_program(&site.h, program, due)
            .await
            .unwrap();
        site.main.land(c);
        // Each asks for the same again, once.
        for _ in 0..2 {
            site.worker.ask_look(DEMO);
            site.worker.look_at_programs(h, &mut looks).await.unwrap();
        }
        assert_eq!(order().last(), Some(&name));
        assert_eq!(order().len(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn a_tip_that_only_the_last_fetch_has_seen_is_built_next() {
    for fails in [None, Some("step build failed")] {
        let site = Site::new().await;
        let (started, go) = site.main.hold();
        let follow = site.follow();
        started.await.unwrap();
        *site.main.fails.lock().unwrap() = fails;
        let mut docs = site.h.doc_watch(&site.name()).await.unwrap();
        // Neither an event nor the clock tells of it.
        site.main.land('b');
        go.send(()).unwrap();
        while docs.next().await.unwrap().unwrap().value["trying"]["main_sha"] != commit('b') {}
        follow.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn after_its_limit_the_last_command_of_a_build_holds_up_the_next_program() {
    let site = Site::new().await;
    let (started, go) = site.main.hold();
    let row = rows_of(DEMO, &json!([rule()])).unwrap().remove(0);
    let program = (DEMO.to_owned(), "democ".to_owned());
    let due = Due { row, again: false };
    let mut made = Box::pin(site.worker.make_program(&site.h, program, due));
    tokio::select! {
        ended = &mut made => panic!("ended before its build: {ended:?}"),
        up = started => up.unwrap(),
    }
    let used = || site.worker.slots.counts().1;
    assert_eq!(used(), 1);
    site.clock.advance(chrono::Duration::hours(4));
    assert!(futures::poll!(&mut made).is_pending());
    // Its place is free for the builds of others.
    assert_eq!(used(), 0);
    assert!(!site.doc().await.unwrap()["trying"].is_null());
    go.send(()).unwrap();
    made.await.unwrap();
    let doc = site.doc().await.unwrap();
    assert_eq!(doc["failed"]["reason"], "the build took too long");
    assert!(doc["trying"].is_null());
}

#[tokio::test(start_paused = true)]
async fn a_failure_of_a_row_that_is_gone_leaves_nothing_and_a_new_row_is_built() {
    let site = Site::new().await;
    let (started, go) = site.main.hold();
    let follow = site.follow();
    started.await.unwrap();
    *site.main.fails.lock().unwrap() = Some("step build failed");
    let mut docs = site.h.doc_watch(&site.name()).await.unwrap();
    site.set(json!({})).await;
    go.send(()).unwrap();
    loop {
        let doc = docs.next().await.unwrap().unwrap().value;
        assert!(doc["failed"].is_null(), "{doc}");
        if doc.is_null() {
            break;
        }
    }
    *site.main.fails.lock().unwrap() = None;
    let mut row = rule();
    row["step"] = "other".into();
    site.set(json!({DEMO:[row]})).await;
    assert_eq!(site.kept('a').await["kept"]["step"], "other");
    follow.abort();
}

#[tokio::test(start_paused = true)]
async fn the_first_failed_look_is_tried_again_within_a_quarter_of_the_age() {
    let site = Site::new().await;
    let waits = &site.worker.lane.cfg.waits;
    waits
        .apply_rules(json!({"rules_retry":3600}), || Ok(()))
        .unwrap();
    let mut hourly = rule();
    hourly["max_age_hours"] = 1.into();
    site.set(json!({BROKEN:[hourly]})).await;
    let mut looks = Looks::default();
    let h = site.h.as_ref();
    site.worker.look_at_programs(h, &mut looks).await.unwrap();
    assert!(looks.rows.is_empty());
    assert_eq!(looks.due(), h.clock().now() + chrono::Duration::minutes(15));
}

#[tokio::test(start_paused = true)]
async fn a_sweep_that_fails_is_tried_again_after_the_last_row_is_gone() {
    let mut site = Site::new().await;
    site.look().await;
    assert_eq!(site.bytes().len(), 1);
    // No sweep can remove this as a directory.
    let stray = site.worker.lane.cfg.root.join("programs/stray");
    std::fs::write(&stray, "").unwrap();
    site.set(json!({})).await;
    for seconds in [30, 60, 120] {
        site.look().await;
        assert_eq!(site.doc().await, None);
        // The one holds up no other.
        assert!(site.bytes().is_empty());
        let pause = chrono::Duration::seconds(seconds);
        assert_eq!(site.looks.due(), site.h.clock().now() + pause);
    }
    std::fs::remove_file(stray).unwrap();
    site.look().await;
    assert_eq!(site.looks.due(), Time::MAX_UTC);
}

/// The hub takes the write that ends the claim, and its answer is lost.
#[tokio::test(start_paused = true)]
async fn a_look_follows_a_build_whose_last_write_lost_its_answer() {
    use crate::service::{Fault, Faulty};
    for gone in [false, true] {
        let clock = ScriptedClock::at_epoch();
        let (armed, mut waits) = tokio::sync::mpsc::unbounded_channel();
        let memory = MemoryHub::new(Arc::new(Waits {
            clock: clock.clone(),
            armed,
        }));
        let site = Site::with(memory, clock).await;
        let first = AtomicBool::new(true);
        let lossy = Faulty::picked(&site.h, move |_, name, value| {
            let ends = name.starts_with(PROGRAMS)
                && value["repo"] == DEMO
                && value["trying"].is_null()
                && first.swap(false, SeqCst);
            if ends { Fault::Lost } else { Fault::No }
        });
        let (started, go) = site.main.hold();
        let follow = site.follow_on(lossy);
        started.await.unwrap();
        let mut docs = site.h.doc_watch(&site.name()).await.unwrap();
        if gone {
            *site.main.fails.lock().unwrap() = Some("step build failed");
            site.set(json!({})).await;
        } else {
            site.main.land('b');
        }
        go.send(()).unwrap();
        let retry = site.worker.lane.cfg.waits.get().result_retry;
        let retry = chrono::Duration::from_std(retry).unwrap();
        while waits.recv().await.unwrap() != retry {}
        site.clock.advance(retry);
        loop {
            let doc = docs.next().await.unwrap().unwrap().value;
            if (gone && doc.is_null()) || doc["trying"]["main_sha"] == commit('b') {
                break;
            }
        }
        follow.abort();
    }
}

/// Another builder made the program after this one had read the rules without its row.
#[tokio::test(start_paused = true)]
async fn a_look_by_older_rules_leaves_a_program_whose_row_is_back() {
    use crate::service::Faulty;
    let mut site = Site::new().await;
    site.look().await;
    site.set(json!({})).await;
    let (slow, reached, resume) = Faulty::before_get(&site.h, site.name());
    let mut looks = Looks::default();
    let publish = async {
        reached.await.unwrap();
        site.set(json!({DEMO:[rule()]})).await;
        site.write(|doc| doc["kept"]["host"] = PEER.into()).await;
        let made = site.doc().await;
        resume.send(()).unwrap();
        made
    };
    let look = site.worker.look_at_programs(slow.as_ref(), &mut looks);
    let (made, looked) = tokio::join!(publish, look);
    looked.unwrap();
    assert!(made.is_some());
    assert_eq!(site.doc().await, made);
}

#[tokio::test(start_paused = true)]
async fn a_step_that_left_the_platform_during_the_wait_is_skipped() {
    let mut site = Site::new().await;
    site.worker
        .look_at_programs(site.h.as_ref(), &mut site.looks)
        .await
        .unwrap();
    let due = site.worker.programs.due.lock().unwrap().pop_front();
    let (program, due) = due.unwrap();
    site.main.elsewhere.store(true, SeqCst);
    *site.main.fails.lock().unwrap() = Some("no step build for this platform");
    site.worker
        .make_program(&site.h, program, due)
        .await
        .unwrap();
    assert_eq!(site.doc().await, None);
    assert!(site.main.built().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_row_corrected_while_the_builder_was_down_is_built_at_the_failed_tip() {
    let mut site = Site::new().await;
    let mut hourly = rule();
    hourly["max_age_hours"] = 1.into();
    site.set(json!({DEMO:[hourly]})).await;
    *site.main.fails.lock().unwrap() = Some("no step build for this platform");
    site.look().await;
    let doc = site.doc().await.unwrap();
    check(&doc);
    assert_eq!(doc["failed"]["row"]["max_age_hours"], 1);
    // A start knows no former row, and is no reason to try the same one again.
    site.looks = Looks::default();
    site.look().await;
    assert_eq!(site.main.built().len(), 1);

    // Changing only `max_age_hours` while down retries at the same tip on restart.
    let mut explicit = rule();
    explicit["max_age_hours"] = 72.into();
    site.set(json!({DEMO:[explicit]})).await;
    site.looks = Looks::default();
    site.look().await;
    assert_eq!(site.main.built().len(), 2);
    assert_eq!(
        site.doc().await.unwrap()["failed"]["row"]["max_age_hours"],
        72
    );
    // The default age is also 72, so omitting it is the same effective age.
    site.set(json!({DEMO:[rule()]})).await;
    site.looks = Looks::default();
    site.look().await;
    assert_eq!(site.main.built().len(), 2);

    *site.main.fails.lock().unwrap() = None;
    let mut row = rule();
    row["step"] = "compile".into();
    site.set(json!({DEMO:[row]})).await;
    site.looks = Looks::default();
    site.look().await;
    let doc = site.doc().await.unwrap();
    assert_eq!(doc["kept"]["step"], "compile", "{doc}");
    assert!(doc["failed"].is_null());
}

#[tokio::test(start_paused = true)]
async fn the_id_of_a_build_has_the_time_of_the_hubs_clock() {
    let mut site = Site::new().await;
    site.look().await;
    let ids = site.main.ids.lock().unwrap().clone();
    crate::build::check_build_id(&ids[0]).unwrap();
    assert!(ids[0].starts_with("20261218-000000-"), "{ids:?}");
}
