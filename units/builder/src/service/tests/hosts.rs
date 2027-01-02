//! Two independent builder roots, identities and consumers on one scripted hub.
use super::*;
use crate::{build::Platform, exec::local::Local};
use hgl_ai_kit::{Answer, Running, clock::ScriptedClock};
use std::{fs, path::Path};

mod absent;
mod admission;
mod away;
mod claims;
mod election;
pub(super) use crate::examples;
mod gone;
mod listing;
mod newer;
mod own;
mod placement;
mod reads;
mod ready_placement;
mod ready_rebuild;
mod repository;
mod windows;

const RECIPE: &str = "repo='demo'\nunit='demo'\n[[step]]\nname='lint'\nrun='true'\n";
const LINUX: &str = "host-a";
const MAC: &str = "host-b";

fn fleet() -> (MemoryHub, ScriptedClock) {
    let (hub, clock) = MemoryHub::scripted();
    hub.rights(&crate::rights(true));
    hub.unit("bridge", "bridge", true);
    (hub, clock)
}

struct Site {
    h: Bus,
    worker: Worker,
    root: tempfile::TempDir,
}

impl Site {
    async fn scripted(memory: &MemoryHub, host: &str) -> Self {
        let mut site = Self::new(memory, host).await;
        let mut cfg = site.worker.lane.cfg.clone();
        let script = crate::lane::scripted::Script::default();
        script.tree.lock().unwrap().list = Some(json!([]));
        cfg.script = Some(Arc::new(script));
        let mut lane = Lane::for_shell(cfg).await.unwrap();
        lane.arch = site.worker.lane.arch.clone();
        site.worker = Worker::new(lane);
        site
    }
    async fn new(memory: &MemoryHub, host: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        let h: Bus = Arc::new(memory.connect(&format!("builder.{host}")));
        let linux = json!({"platform":"linux","arch":"x86_64"});
        let mac = json!({"platform":"macos","arch":"aarch64"});
        let (here, peer, other) = if host == LINUX {
            (linux, MAC, mac)
        } else {
            (mac, LINUX, linux)
        };
        let cfg = serde_json::from_value(json!({"host":host, "root":path.join("service"),
            "tree":path.join("tree"), "checks":Path::new("tests/support/checks").canonicalize().unwrap(),
            "toolchain":"fixture","peers":{(peer):other}})).unwrap();
        let mut lane = Lane::for_shell(cfg).await.unwrap();
        let local = Local::new(
            lane.cfg.root.clone(),
            Default::default(),
            Default::default(),
        )
        .on_platform(serde_json::from_value(here["platform"].clone()).unwrap());
        lane.exec = Arc::new(local.recorded().unwrap());
        lane.arch = here["arch"].as_str().unwrap().into();
        fs::create_dir_all(lane.cfg.installed_recipes("demo")).unwrap();
        fs::write(lane.cfg.installed_recipes("demo").join("demo"), RECIPE).unwrap();
        sign(h.as_ref(), host).await;
        Self {
            h,
            worker: Worker::new(lane),
            root,
        }
    }

    async fn serve(&self) -> Running {
        let late = standby::Late::new(true);
        late.begin(Builder::new(
            Contracts::built().unwrap(),
            self.worker.clone(),
        ));
        Builder::service(self.h.clone())
            .boot(self.h.clock().now(), Some("Display-Name"))
            .started(self.h.clock().now())
            .start(late)
            .await
            .unwrap()
    }

    async fn control(&self, state: &str) {
        owner::replace(
            self.h.as_ref(),
            &format!("doc.builder.control.{}", self.h.host().unwrap()),
            json!({"state":state}),
        )
        .await
        .unwrap();
    }

    pub(super) async fn set_judge(&mut self, repo: Option<&str>) {
        let mut cfg = self.worker.lane.cfg.clone();
        cfg.judge_repository = repo.map(str::to_owned);
        let mut lane = Lane::for_shell(cfg).await.unwrap();
        lane.exec = self.worker.lane.exec.clone();
        lane.arch = self.worker.lane.arch.clone();
        self.worker = Worker::new(lane);
    }
}

/// A builder that runs, where a test needs no more of it.
async fn up(memory: &MemoryHub, host: &str) {
    let h = memory.connect(&format!("builder.{host}"));
    sign(&h, host).await;
}

async fn sign(h: &dyn Hub, host: &str) {
    let holds = crate::waits::Waits::default().alive_for;
    alive::beat(h, host, 0, holds, true).await.unwrap();
}

fn ready(id: &str) -> Draft {
    let head = "a".repeat(40);
    Draft::new(
        "req.builder.run",
        json!({"id":id,"repo":"demo","issue":12,"unit":"demo",
        "head":head,"purpose":"ready","platform":"linux","arch":"x86_64"}),
    )
    .v(2)
    .id("original")
    .from_seat("seat-a", "implementor")
    .about(About {
        repo: Some("demo".into()),
        issue: Some(12),
        head: Some(head),
        ..Default::default()
    })
}

fn reply(answer: hgl_ai_kit::hub::Result<Answer>) -> Box<Message> {
    let Answer::Reply(m) = answer.unwrap() else {
        panic!("no reply")
    };
    m
}

#[tokio::test(start_paused = true)]
async fn mac_seat_asks_linux_once_even_if_passer_stops_before_ack() {
    let (memory, clock) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    linux.control("draining").await;
    let bridge = memory.connect("bridge.host-b");
    let ask = bridge.request(
        ready(FIRST),
        bridge.clock().now() + chrono::Duration::seconds(30),
    );
    tokio::pin!(ask);
    assert!(ask.as_mut().now_or_never().is_none());
    let original = memory.stored()[0].decode().unwrap();
    memory.cut(&format!("ack:{}", original.place), 0);
    assert!(mac.serve().await.join().await.is_err());
    assert!(records(mac.h.as_ref()).await.unwrap().is_empty());
    let mut queue = mac.h.requests("builder").await.unwrap();
    let again = queue.next().await.unwrap().unwrap();
    assert_eq!(again.place(), &original.place);
    drop(queue);
    let mut service = linux.serve().await;
    let answer = reply(ask.await);
    assert_eq!(answer.env.sender, "builder.host-a");
    assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
    assert_eq!(answer.body["id"], "original");
    assert_eq!(answer.body["value"]["id"], FIRST);
    clock.advance(chrono::Duration::seconds(31));
    drop(again);
    service.wait(|s| s.settled.contains(&original.place)).await;
    assert_eq!(memory.replies().len(), 1);
    let saved = get(linux.h.as_ref(), FIRST).await.unwrap().value;
    let mut expected = original.to_json();
    expected["env"]["host"] = LINUX.into();
    assert_eq!(saved["asked"]["request"], expected);
    assert_eq!(saved["host"], LINUX);
    assert_eq!(saved["notify"], "seat-a");
    assert_eq!(change(&saved).ask.as_deref(), Some("original"));
    assert!(!mac.root.path().join("make.json").exists());
    assert!(mac.worker.active.lock().unwrap().is_empty());
    service.stop().await.unwrap();
    linux.worker.quiesce();
    linux.worker.drained().await;
}

/// hgl-ai#8247: a passed request keeps the original hub time, both on a remote first
/// choice and when a local choice stops before creating the build and is passed later.
#[tokio::test(start_paused = true)]
async fn a_passed_build_keeps_when_the_hub_took_the_original() {
    for local_first in [false, true] {
        let (memory, clock) = fleet();
        clock.advance(chrono::Duration::milliseconds(345));
        let linux = Site::new(&memory, LINUX).await;
        let mac = Site::new(&memory, MAC).await;
        linux.control("draining").await;
        let bridge = memory.connect("bridge.host-b");
        let asked = bridge.clock().now();
        let ask = bridge.request(ready(FIRST), asked + chrono::Duration::hours(2));
        tokio::pin!(ask);
        assert!(ask.as_mut().now_or_never().is_none());
        let route = "doc.builder.request-host.req.builder.run.original";
        if local_first {
            memory.cut("doc.builder.request-claim.req.builder.run.original", 0);
            assert!(linux.serve().await.join().await.is_err());
            assert!(records(linux.h.as_ref()).await.unwrap().is_empty());
            let saved = linux.h.doc_get(route).await.unwrap().unwrap().value;
            assert_eq!(saved["host"], LINUX);
            assert_eq!(saved["passed"], false);
        }
        clock.advance(chrono::Duration::minutes(61));
        sign(linux.h.as_ref(), LINUX).await;
        sign(mac.h.as_ref(), MAC).await;
        let mut passer = mac.serve().await;
        passer.wait(|s| !s.passed.is_empty()).await;
        let copy = memory.stored().last().unwrap().decode().unwrap();
        passer.stop().await.unwrap();
        let saved = linux.h.doc_get(route).await.unwrap().unwrap().value;
        assert_eq!(saved["passed"], true);
        clock.advance(chrono::Duration::minutes(5));
        sign(linux.h.as_ref(), LINUX).await;
        // Before the kit attaches the route's original time, a passed copy has none,
        // and `date` falls back to the copy's hub acceptance time, not local now.
        assert_eq!(copy.original_accepted_at(), None);
        let copy_at = copy.accepted_at().unwrap();
        assert!(copy_at > asked && copy_at < linux.h.clock().now());
        let mut fallback = json!({"purpose":"ready"});
        date(linux.h.as_ref(), &copy, &mut fallback);
        assert_eq!(crate::rank::of_record(&fallback).asked, Some(copy_at));
        let service = linux.serve().await;
        let answer = reply(ask.await);
        assert_eq!(answer.env.sender, "builder.host-a");
        assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
        let saved = get(linux.h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(
            crate::rank::of_record(&saved).asked,
            Some(asked),
            "local_first={local_first}"
        );
        service.stop().await.unwrap();
        linux.worker.quiesce();
        linux.worker.drained().await;
    }
}

/// Ask at once for a range of the log and of the piece that [`log_fixture`] made with
/// `abcdef`, and check both answers.
async fn reads_log_and_piece(op: &dyn Hub, host: Option<&str>) {
    let until = op.clock().now() + chrono::Duration::seconds(30);
    let read = |kind: &str, step: &str| {
        let draft = Draft::new(kind, json!({"id":FIRST,"step":step,"bytes":"0-3"}));
        let draft = match host {
            Some(host) => draft.host(host),
            None => draft,
        };
        op.request(draft, until)
    };
    let (log, piece) = tokio::join!(
        read("req.builder.log", "check"),
        read("req.builder.artifact", "artifacts/check/report")
    );
    for (answer, want) in [(log, b"abc"), (piece, b"rep")] {
        let answer = reply(answer);
        assert_eq!(answer.env.sender, "builder.host-a");
        assert_eq!(answer.body["state"], "done", "{}", answer.body);
        let data = answer.body["value"]["data"].as_str().unwrap();
        assert_eq!(STANDARD.decode(data).unwrap(), want);
    }
}

/// hgl-ai#4858: also where another host passes the read on.
#[tokio::test(start_paused = true)]
async fn a_piece_and_a_log_range_leave_no_document_and_a_run_keeps_its_claim() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    linux.control("draining").await;
    log_fixture(&linux.worker.lane.cfg.root, linux.h.as_ref(), b"abcdef").await;
    // The kit's `request-claim` and `request-host`.
    let kept = || -> Vec<String> {
        let names = memory.writes().into_iter().map(|w| w.name);
        names
            .filter(|n| n.starts_with("doc.builder.request-"))
            .collect()
    };
    let op = memory.connect("operator");

    // Only the other host serves at first, and passes both on.
    let mut passer = mac.serve().await;
    let serve = async {
        passer.wait(|s| s.passed.len() == 2).await;
        passer.stop().await.unwrap();
        linux.serve().await
    };
    let ((), service) = tokio::join!(reads_log_and_piece(&op, None), serve);
    for host in [None, Some(LINUX)] {
        reads_log_and_piece(&op, host).await;
    }
    assert!(kept().is_empty(), "{:?}", kept());

    let bridge = memory.connect("bridge.host-b");
    let until = bridge.clock().now() + chrono::Duration::seconds(30);
    reply(bridge.request(ready(SECOND).host(LINUX), until).await);
    assert_eq!(
        kept(),
        ["doc.builder.request-claim.req.builder.run.original"]
    );
    service.stop().await.unwrap();
    linux.worker.quiesce();
    linux.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn stale_or_misaddressed_work_is_refused_without_admission() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    let mut service = mac.serve().await;
    let bridge = memory.connect("bridge.host-b");
    let until = bridge.clock().now() + chrono::Duration::seconds(30);
    let wrong = reply(bridge.request(ready(FIRST).host(MAC), until).await);
    assert_eq!(wrong.body["state"], "refused");
    let ask = bridge.request(ready(SECOND).id("stale"), until);
    let receive = async {
        service.wait(|s| !s.passed.is_empty()).await;
        linux.control("retired").await;
        linux.serve().await
    };
    let (answer, other) = tokio::join!(ask, receive);
    let answer = reply(answer);
    assert_eq!(answer.env.sender, "builder.host-a");
    assert_eq!(answer.body["state"], "refused");
    assert!(records(mac.h.as_ref()).await.unwrap().is_empty());
    other.stop().await.unwrap();
    let mut ask = ready(THIRD).id("unsupported");
    ask.body["arch"] = "aarch64".into();
    assert_eq!(
        reply(bridge.request(ask, until).await).body["state"],
        "accepted"
    );
    let saved = get(mac.h.as_ref(), THIRD).await.unwrap().value;
    assert_eq!(saved["not_run_cause"], "no-builder");
    assert_eq!(saved["arch"], "aarch64");
    assert_eq!(saved["platform"], "linux");
    assert!(
        memory
            .writes()
            .iter()
            .all(|d| !d.name.starts_with(PREFIX) || !pending(&d.value))
    );
    assert_eq!(memory.replies().len(), 3);
    service.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn pinned_copy_reaches_only_its_own_host() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    mac.worker
        .slots
        .resize(mac.worker.slots.limit(), [("demo".into(), 1)].into());
    mac.control("draining").await;
    let mut first = linux.serve().await;
    let bridge = memory.connect("bridge.host-b");
    let until = bridge.clock().now() + chrono::Duration::seconds(30);
    let mut draft = ready(FIRST);
    draft.body["purpose"] = "iterate".into();
    draft.body["steps"] = json!(["lint"]);
    draft.body["tree"] = "host-b=demo=12=debug".into();
    for field in ["platform", "arch"] {
        draft.body.as_object_mut().unwrap().remove(field);
    }
    let rejected = reply(
        bridge
            .request(draft.clone().id("wrong").host(LINUX), until)
            .await,
    );
    assert_eq!(rejected.body["state"], "refused");
    assert!(records(linux.h.as_ref()).await.unwrap().is_empty());
    let (answer, second) = tokio::join!(bridge.request(draft, until), async {
        first.wait(|s| !s.passed.is_empty()).await;
        mac.serve().await
    });
    let answer = reply(answer);
    assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
    assert_eq!(answer.env.sender, "builder.host-b");
    assert_eq!(get(mac.h.as_ref(), FIRST).await.unwrap().value["host"], MAC);
    assert!(linux.worker.active.lock().unwrap().is_empty());
    first.stop().await.unwrap();
    second.stop().await.unwrap();
    mac.worker.quiesce();
    mac.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn placement_combines_pins_cpu_sdk_load_and_change_affinity() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    up(&memory, MAC).await;
    let mut cfg = site.worker.lane.cfg.clone();
    let peer = cfg.peers.get_mut(MAC).unwrap();
    peer.platform = Platform::Linux;
    peer.sdks.insert("compiler".into());
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.arch = "x86_64".into();
    lane.exec = site.worker.lane.exec.clone();
    let mut b = ready(FIRST).body;
    let worker = Worker::new(lane);
    let worker_ref = &worker;
    let hub = site.h.as_ref();
    let select = |b: Value| async move {
        worker_ref
            .select(hub, &b, Some("bridge.host-b"), None)
            .await
            .unwrap()
    };
    assert_eq!(select(b.clone()).await.as_deref(), Some(LINUX));
    b["arch"] = "aarch64".into();
    assert_eq!(select(b.clone()).await.as_deref(), Some(MAC));
    b.as_object_mut().unwrap().remove("arch");
    fs::write(
        worker.lane.cfg.installed_recipes("demo").join("demo"),
        format!("{RECIPE}needs=['sdk:compiler']\n"),
    )
    .unwrap();
    assert_eq!(select(b.clone()).await.as_deref(), Some(MAC));
    b["host"] = LINUX.into();
    assert_eq!(select(b.clone()).await, None);
    b["tree"] = "host-b=demo=12=test".into();
    assert!(
        worker
            .select(site.h.as_ref(), &b, None, None)
            .await
            .is_err()
    );
    b.as_object_mut().unwrap().remove("host");
    fs::write(
        worker.lane.cfg.installed_recipes("demo").join("demo"),
        RECIPE,
    )
    .unwrap();
    assert_eq!(select(b.clone()).await.as_deref(), Some(MAC));
    b.as_object_mut().unwrap().remove("tree");
    b.as_object_mut().unwrap().remove("platform");
    assert_eq!(select(b.clone()).await.as_deref(), Some(MAC));
    let mut cfg = worker.lane.cfg.clone();
    cfg.peers.get_mut(MAC).unwrap().arch = "x86_64".into();
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.arch = "x86_64".into();
    lane.exec = worker.lane.exec.clone();
    let pair = Worker::new(lane);
    b["platform"] = "linux".into();
    let mut warm = record(SECOND, "pass");
    warm["host"] = MAC.into();
    warm["head"] = b["head"].clone();
    warm["issue"] = 12.into();
    let rev = hub.doc_create(&key(SECOND), warm.clone()).await.unwrap();
    assert_eq!(
        pair.select(hub, &b, None, None).await.unwrap().as_deref(),
        Some(MAC)
    );
    warm["status"] = "running".into();
    hub.doc_update(&key(SECOND), warm, rev).await.unwrap();
    assert_eq!(
        pair.select(hub, &b, None, None).await.unwrap().as_deref(),
        Some(LINUX)
    );
}

#[tokio::test(start_paused = true)]
async fn reads_and_retry_follow_saved_work_even_through_reuse() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    linux.control("draining").await;
    let h = linux.h.as_ref();
    log_fixture(&linux.worker.lane.cfg.root, h, b"output").await;
    let mut reuse = record(SECOND, "pass");
    reuse["purpose"] = "iterate".into();
    reuse["host"] = MAC.into();
    reuse["reused"] = json!({"from":FIRST,"host":LINUX,"how":"pass"});
    h.doc_create(&key(SECOND), reuse).await.unwrap();
    let mut ended = record(THIRD, "not-run");
    ended["asked"] = json!({"request":{"env":{"seat":"seat-a","id":"first-ask","sender":"bridge.host-b"},
        "body":ready(THIRD).body}});
    h.doc_create(&key(THIRD), ended).await.unwrap();
    let mut mac_service = mac.serve().await;
    let op = memory.connect("operator");
    let until = h.clock().now() + chrono::Duration::seconds(30);
    for (index, (kind, id, step)) in [
        ("log", SECOND, "check"),
        ("artifact", SECOND, "artifacts/check/report"),
        ("again", THIRD, ""),
    ]
    .iter()
    .enumerate()
    {
        let mut draft = Draft::new(format!("req.builder.{kind}"), json!({"id":id})).id(*kind);
        if step.is_empty() {
            draft = draft.v(2);
        } else {
            draft.body["step"] = (*step).into();
        }
        let (answer, service) = tokio::join!(op.request(draft, until), async {
            mac_service.wait(|s| s.passed.len() == index + 1).await;
            linux.serve().await
        });
        let answer = reply(answer);
        assert_eq!(answer.env.sender, "builder.host-a");
        assert_ne!(answer.body["state"], "refused", "{}", answer.body);
        if step.is_empty() {
            let id = answer.body["value"]["id"].as_str().unwrap();
            let saved = get(h, id).await.unwrap().value;
            assert_eq!(saved["host"], LINUX);
            assert_eq!(saved["notify"], "seat-a");
            assert_eq!(change(&saved).ask.as_deref(), Some("first-ask"));
        } else {
            let bytes = STANDARD
                .decode(answer.body["value"]["data"].as_str().unwrap())
                .unwrap();
            assert_eq!(bytes, if *kind == "log" { b"output" } else { b"report" });
            assert!(answer.body["value"].get("purpose").is_none());
            assert_eq!(records(h).await.unwrap().len(), 3);
        }
        service.stop().await.unwrap();
    }
    assert_eq!(memory.replies().len(), 3);
    let mut custom = ready(FIRST).body;
    custom["purpose"] = "custom".into();
    custom["for"] = SECOND.into();
    assert_eq!(
        mac.worker
            .select(mac.h.as_ref(), &custom, None, None)
            .await
            .unwrap()
            .as_deref(),
        Some(LINUX)
    );
    assert!(mac.worker.active.lock().unwrap().is_empty());
    mac_service.stop().await.unwrap();
    linux.worker.quiesce();
    linux.worker.drained().await;
}

fn landed(head: &str) -> Message {
    let mut event: Value = serde_json::from_str(include_str!(
        "../../../../../contracts/lander/evt.lander.landed.v1.examples/ok/by-rules.json"
    ))
    .unwrap();
    event["env"]["about"]["repo"] = "demo".into();
    event["body"]["merge"]["resulting_main"] = head.into();
    event["body"]["units"][0]["unit"] = "demo".into();
    Message::decode(
        &serde_json::to_vec(&event).unwrap(),
        hgl_ai_kit::Place::new("EVT", 1),
    )
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn competing_consumers_restart_after_election_before_any_queue_write() {
    for mac_first in [true, false] {
        let (memory, _) = fleet();
        let linux = Site::new(&memory, LINUX).await;
        let mac = Site::new(&memory, MAC).await;
        linux.control("draining").await;
        mac.control("draining").await;
        let event = landed(&"a".repeat(40));
        let id = next_id(&event, "demo-linux-x86_64");
        let claim = format!("doc.builder.artifact-owner.{id}");
        let gate = memory.gate(&format!("get:{claim}"));
        memory.cut(&key(&id), 0);
        let (first, second) = if mac_first {
            (&mac, &linux)
        } else {
            (&linux, &mac)
        };
        let (a, b) = tokio::join!(first.worker.handle(first.h.clone(), &event), async {
            gate.reached().await;
            let result = second.worker.handle(second.h.clone(), &event).await;
            gate.open();
            result
        });
        assert_eq!((a.is_ok(), b.is_ok()), (mac_first, !mac_first));
        assert!(linux.h.doc_get(&key(&id)).await.unwrap().is_none());
        assert_eq!(
            linux.h.doc_get(&claim).await.unwrap().unwrap().value["host"],
            LINUX
        );
        let mut lane = Lane::for_shell(linux.worker.lane.cfg.clone())
            .await
            .unwrap();
        lane.exec = linux.worker.lane.exec.clone();
        lane.arch = linux.worker.lane.arch.clone();
        let restarted = Worker::new(lane);
        restarted.reconcile_runs(linux.h.clone()).await.unwrap();
        for _ in 0..2 {
            restarted.handle(linux.h.clone(), &event).await.unwrap();
            mac.worker.handle(mac.h.clone(), &event).await.unwrap();
        }
        assert_eq!(records(linux.h.as_ref()).await.unwrap().len(), 2);
        for (platform, host) in [("linux-x86_64", LINUX), ("macos-arm64", MAC)] {
            let id = next_id(&event, &format!("demo-{platform}"));
            let writes = memory.writes();
            // A later write only states what the queued build waits for.
            let builds: Vec<_> = writes
                .iter()
                .filter(|d| d.name == key(&id) && d.value["queue_position"].is_null())
                .collect();
            assert_eq!(builds.len(), 1);
            assert_eq!(builds[0].writer, format!("builder.{host}"));
            assert_eq!(builds[0].value["host"], host);
            let claims: Vec<_> = writes
                .iter()
                .filter(|d| d.name == format!("doc.builder.artifact-owner.{id}"))
                .collect();
            assert_eq!(claims.len(), 2);
            assert_eq!(claims[1].value["submission"], builds[0].value);
            assert!(claims[1].revision.0 < builds[0].revision.0);
        }
        for worker in [&mac.worker, &restarted] {
            worker.quiesce();
            worker.drained().await;
        }
    }
}

async fn second_linux(site: &Site, linux: &Site) -> Worker {
    let mut lane = Lane::for_shell(site.worker.lane.cfg.clone()).await.unwrap();
    lane.arch = "x86_64".into();
    lane.exec = linux.worker.lane.exec.clone();
    Worker::new(lane)
}

#[tokio::test(start_paused = true)]
async fn unsubmitted_claim_moves_after_retirement_and_cannot_move_after_submission() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let other = Site::new(&memory, MAC).await;
    let standby = second_linux(&other, &linux).await;
    other.control("draining").await;
    let mut event = landed(&"a".repeat(40));
    event.body["units"][0]["platforms"] = json!(["linux-x86_64"]);
    standby.handle(other.h.clone(), &event).await.unwrap();
    let id = next_id(&event, "demo-linux-x86_64");
    let claim = format!("doc.builder.artifact-owner.{id}");
    let h = other.h.as_ref();
    assert_eq!(
        h.doc_get(&claim).await.unwrap().unwrap().value["host"],
        LINUX
    );
    assert!(h.doc_get(&key(&id)).await.unwrap().is_none());
    linux.control("retired").await;
    standby
        .resume_artifacts(other.h.clone(), false)
        .await
        .unwrap();
    assert_eq!(get(h, &id).await.unwrap().value["host"], MAC);
    assert_eq!(h.doc_get(&claim).await.unwrap().unwrap().value["host"], MAC);
    linux.control("active").await;
    other.control("retired").await;
    linux.worker.reconcile_runs(linux.h.clone()).await.unwrap();
    linux.worker.handle(linux.h.clone(), &event).await.unwrap();
    assert_eq!(
        memory
            .writes()
            .iter()
            .filter(|w| w.name == key(&id))
            .count(),
        1
    );
    assert!(linux.worker.active.lock().unwrap().is_empty());
    standby.quiesce();
    standby.drained().await;
}

#[tokio::test(start_paused = true)]
async fn retired_owner_can_restart_and_settle_a_claim_with_no_alternative() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    let mut event = landed(&"a".repeat(40));
    event.body["units"][0]["platforms"] = json!(["linux-x86_64"]);
    mac.worker.handle(mac.h.clone(), &event).await.unwrap();
    linux.control("retired").await;
    linux.worker.reconcile_runs(linux.h.clone()).await.unwrap();
    mac.worker.handle(mac.h.clone(), &event).await.unwrap();
    let id = next_id(&event, "demo-linux-x86_64");
    let r = get(linux.h.as_ref(), &id).await.unwrap().value;
    assert_eq!(r["not_run_cause"], "no-builder");
    assert_eq!(r["published"], true);
    assert!(linux.worker.active.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_different_revision_cannot_veto_a_new_step_or_landed_platform() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let h = site.h.as_ref();
    let mut body = ready(FIRST).body;
    body["purpose"] = "iterate".into();
    body["steps"] = json!(["new"]);
    body["worktree_trigger"] = "manual".into();
    let select = |b: Value| {
        let worker = &site.worker;
        async move { worker.select(h, &b, None, None).await.unwrap() }
    };
    assert_eq!(select(body.clone()).await.as_deref(), Some(LINUX));
    let placement = site.worker.lane.cfg.root.join("placement");
    let stale = format!("{RECIPE}platforms=['macos']\n");
    let installed = site.worker.lane.cfg.installed_recipes("demo");
    fs::write(installed.join("demo"), &stale).unwrap();
    let mut artifact = ready(SECOND).body;
    artifact["purpose"] = "artifact".into();
    assert_eq!(select(artifact.clone()).await.as_deref(), Some(LINUX));
    let exact = placement.join("a".repeat(40));
    fs::create_dir(&exact).unwrap();
    fs::write(exact.join("demo"), stale).unwrap();
    assert_eq!(select(artifact).await, None);
    assert_eq!(select(body).await, None);
}

#[tokio::test(start_paused = true)]
async fn without_and_again_check_only_the_remaining_sdk_needs() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    site.control("draining").await;
    let dir = site
        .worker
        .lane
        .cfg
        .root
        .join("placement")
        .join("a".repeat(40));
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("demo"),
        format!("{RECIPE}[[step]]\nname='compile'\nrun='true'\nneeds=['sdk:compiler']\n"),
    )
    .unwrap();
    let h = site.h.as_ref();
    let mut b = ready(FIRST).body;
    b["purpose"] = "artifact".into();
    let mut old = record(FIRST, "not-run");
    old["purpose"] = "artifact".into();
    old["planned"] = json!(["lint", "compile"]);
    old["asked"] = json!({"event":{"body":b}});
    h.doc_create(&key(FIRST), old.clone()).await.unwrap();
    assert!(
        site.worker
            .validate_local(h, &old["asked"], None, None)
            .await
            .is_err()
    );
    let mut msg = landed(&"a".repeat(40));
    msg.body = json!({"value":"compile"});
    for way in ["without", "again"] {
        let reply = site
            .worker
            .again(site.h.clone(), &msg, &old, way)
            .await
            .unwrap();
        let id = reply.value.unwrap()["id"].as_str().unwrap().to_owned();
        old = get(h, &id).await.unwrap().value;
        assert_eq!(old["status"], "queued");
        assert_eq!(old["without"], "compile");
        old["status"] = "not-run".into();
    }
    site.worker.quiesce();
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn release_follows_complete_inputs_even_on_a_draining_peer() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let other = Site::new(&memory, MAC).await;
    linux.control("draining").await;
    let pair = second_linux(&other, &linux).await;
    let dir = pair.lane.cfg.root.join("placement");
    fs::write(
        pair.lane.cfg.installed_recipes("demo").join("release"),
        RECIPE.replace("unit='demo'", "unit='release'"),
    )
    .unwrap();
    let h = other.h.as_ref();
    let mut b = ready(SECOND).body;
    b["unit"] = "release".into();
    b["purpose"] = "release".into();
    let mut input = record(FIRST, "pass");
    input["purpose"] = "artifact".into();
    input["version"] = "b".repeat(40).into();
    input["head"] = b["head"].clone();
    h.doc_create(&key(FIRST), input.clone()).await.unwrap();
    // An unknown index leaves package resolution to checkout.
    assert_eq!(
        pair.select(h, &b, None, None).await.unwrap().as_deref(),
        Some(MAC)
    );
    fs::create_dir_all(linux.worker.lane.cfg.root.join("artifacts").join(FIRST)).unwrap();
    linux.worker.refresh_presence(h, FIRST).await.unwrap();
    let exact = dir.join("a".repeat(40));
    fs::create_dir(&exact).unwrap();
    fs::write(
        exact.join("packages.json"),
        json!({"linux-x86_64":{"demo":input["version"]}}).to_string(),
    )
    .unwrap();
    let mut wrong = input.clone();
    wrong["id"] = THIRD.into();
    wrong["host"] = MAC.into();
    wrong["version"] = "c".repeat(40).into();
    h.doc_create(&key(THIRD), wrong).await.unwrap();
    assert_eq!(
        pair.select(h, &b, None, None).await.unwrap().as_deref(),
        Some(LINUX)
    );
    input["replaced"] = json!({"by":THIRD});
    owner::replace(h, &key(FIRST), input).await.unwrap();
    let mut ask = placement::gate();
    ask.body = b;
    pair.request(other.h.clone(), &ask).await.unwrap();
    let missing = get(h, SECOND).await.unwrap().value;
    assert_eq!(missing["status"], "not-run");
    assert_eq!(missing["reason"], "release input unavailable");
    assert!(missing["not_run_cause"].is_null());
    assert!(missing["published"] == true);
}

/// hgl-ai#3219: a former command keeps host-a from making a new checkout. The inputs come
/// first, and among those that have them all the one that can make it.
#[tokio::test(start_paused = true)]
async fn a_release_goes_behind_only_a_peer_with_all_its_inputs() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let other = Site::new(&memory, MAC).await;
    let pair = second_linux(&other, &linux).await;
    let recipe = RECIPE.replace("unit='demo'", "unit='release'");
    let recipes = pair.lane.cfg.installed_recipes("demo");
    fs::write(recipes.join("release"), recipe).unwrap();
    let h = other.h.as_ref();
    let mut b = ready(SECOND).body;
    b["unit"] = "release".into();
    b["purpose"] = "release".into();
    let version = "b".repeat(40);
    let packages = json!({"linux-x86_64":{"demo":version}});
    let mut input = record(FIRST, "pass");
    input["purpose"] = "artifact".into();
    input["version"] = version.into();
    input["head"] = b["head"].clone();
    let holds = crate::waits::Waits::default().alive_for;
    alive::give(linux.h.as_ref(), LINUX, 0, holds, true, true)
        .await
        .unwrap();
    // While the inputs are not known, the claim stays: host-a may be the only one with them.
    let claimed = pair.recheck_claim(h, &b, Some(LINUX)).await.unwrap();
    assert!(matches!(&claimed, routing::Placement::Run(host)
            | routing::Placement::AwaitingPackages(host) if host == LINUX));
    let exact = pair.lane.cfg.root.join("placement").join("a".repeat(40));
    fs::create_dir(&exact).unwrap();
    fs::write(exact.join("packages.json"), packages.to_string()).unwrap();
    for (id, host, worker) in [(FIRST, LINUX, &linux.worker), (THIRD, MAC, &pair)] {
        input["id"] = id.into();
        input["host"] = host.into();
        h.doc_create(&key(id), input.clone()).await.unwrap();
        fs::create_dir_all(worker.lane.cfg.root.join("artifacts").join(id)).unwrap();
        worker.refresh_presence(h, id).await.unwrap();
        // First host-a alone has the input, then both.
        let chosen = pair.select(h, &b, None, None).await.unwrap();
        assert_eq!(chosen.as_deref(), Some(host));
    }
}

crate::integration_items!("src_service_tests_hosts.rs");
