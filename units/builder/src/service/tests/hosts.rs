//! Two independent builder roots, identities and consumers on one scripted hub.
use super::*;
use crate::{build::Platform, exec::local::Local};
use hgl_ai_kit::{Answer, Running, clock::ScriptedClock};
use std::{fs, path::Path};

#[path = "../../../tests/support/examples.rs"]
mod examples;

const RECIPE: &str = "repo='demo'\nunit='demo'\n[[step]]\nname='lint'\nrun='true'\n";
const LINUX: &str = "host-a";
const MAC: &str = "host-b";

fn fleet() -> (MemoryHub, ScriptedClock) {
    let (hub, clock) = MemoryHub::scripted();
    let mut layout: Value =
        toml::from_str(include_str!("../../../../../contracts/builder/hub.toml")).unwrap();
    layout["per_host"] = true.into();
    hub.rights(&layout);
    hub.unit("bridge", "bridge", true);
    (hub, clock)
}

struct Site {
    h: Bus,
    worker: Worker,
    root: tempfile::TempDir,
    examples: examples::Examples,
}

impl Site {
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
            "toolchain":"fixture","contracts":"unused","peers":{(peer):other}})).unwrap();
        let mut lane = Lane::for_shell(cfg).await.unwrap();
        let local = Local::new(
            lane.cfg.root.clone(),
            Default::default(),
            Default::default(),
        )
        .on_platform(serde_json::from_value(here["platform"].clone()).unwrap());
        lane.exec = Arc::new(local.recorded().unwrap());
        lane.arch = here["arch"].as_str().unwrap().into();
        fs::create_dir(lane.cfg.root.join("placement")).unwrap();
        fs::write(lane.cfg.root.join("placement/demo"), RECIPE).unwrap();
        Self {
            h,
            worker: Worker::new(lane),
            root,
            examples: examples::Examples::new(),
        }
    }

    async fn serve(&self) -> Running {
        let examples = &self.examples;
        assert!(examples.manifest().is_file());
        Builder::service(self.h.clone())
            .boot(self.h.clock().now(), Some("Display-Name"))
            .started(self.h.clock().now())
            .start(Builder::new(
                Contracts::open(&examples.roots()).unwrap(),
                self.worker.clone(),
            ))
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
    mac.control("draining").await;
    let mut first = linux.serve().await;
    let bridge = memory.connect("bridge.host-b");
    let until = bridge.clock().now() + chrono::Duration::seconds(30);
    let mut draft = ready(FIRST);
    draft.body["purpose"] = "iterate".into();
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
        worker.lane.cfg.root.join("placement/demo"),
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
    fs::write(worker.lane.cfg.root.join("placement/demo"), RECIPE).unwrap();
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
            let builds: Vec<_> = writes.iter().filter(|d| d.name == key(&id)).collect();
            assert_eq!(builds.len(), 1);
            assert_eq!(builds[0].writer, format!("builder.{host}"));
            assert_eq!(builds[0].value["host"], host);
            let claims: Vec<_> = writes
                .iter()
                .filter(|d| d.name == format!("doc.builder.artifact-owner.{id}"))
                .collect();
            assert_eq!(claims.len(), 1);
            assert!(claims[0].revision.0 < builds[0].revision.0);
        }
        for worker in [&mac.worker, &restarted] {
            worker.quiesce();
            worker.drained().await;
        }
    }
}

#[cfg(feature = "integration")]
mod execution {
    use super::*;
    use crate::integration::git;
    fn origin(root: &Path) -> String {
        let unit = root.join("units/demo");
        fs::create_dir_all(&unit).unwrap();
        fs::write(
            unit.join("recipe.toml"),
            RECIPE.replace("true", "echo ran >> $HGL_AI_BUILD_DIR/runs"),
        )
        .unwrap();
        fs::write(unit.join("unit.toml"), "name='demo'\n").unwrap();
        fs::write(unit.join("tests.toml"), "").unwrap();
        git(root, &["init", "-b", "main"]);
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "fixture"]);
        git(root, &["rev-parse", "HEAD"])
    }

    impl Site {
        fn checkout(&self, origin: &Path, task: bool) {
            let root = self.root.path().canonicalize().unwrap();
            git(&root, &["clone", "-q", origin.to_str().unwrap(), "src"]);
            let key = format!(
                "{}=demo{}",
                self.h.host().unwrap(),
                if task { "=12" } else { "" }
            );
            std::os::unix::fs::symlink(
                Path::new("tests/support/tree").canonicalize().unwrap(),
                root.join("tree"),
            )
            .unwrap();
            fs::write(root.join("list.json"), "[]").unwrap();
            fs::write(
                root.join("response.json"),
                json!({"key":key,"dir":root}).to_string(),
            )
            .unwrap();
            fs::write(
                root.join("free.json"),
                json!({"key":key,"freed":true}).to_string(),
            )
            .unwrap();
        }
        fn ran_once(&self) {
            assert_eq!(
                fs::read_to_string(self.root.path().join("build/runs")).unwrap(),
                "ran\n"
            );
            assert_eq!(
                fs::read_to_string(self.root.path().join("freed"))
                    .unwrap()
                    .lines()
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn mac_to_linux_executes_once_and_replies_to_the_asker_in_either_order() {
        let repo = tempfile::tempdir().unwrap();
        let head = origin(repo.path());
        for pass in [false, true] {
            let (memory, _) = fleet();
            let linux = Site::new(&memory, LINUX).await;
            let mac = Site::new(&memory, MAC).await;
            linux.checkout(repo.path(), true);
            let bridge = memory.connect("bridge.host-b");
            let mut draft = ready(FIRST);
            draft.body["purpose"] = "iterate".into();
            draft.body["head"] = head.clone().into();
            draft.about.as_mut().unwrap().head = Some(head.clone());
            let (a, b) = if pass { (&mac, &linux) } else { (&linux, &mac) };
            let mut first = a.serve().await;
            let (answer, second) = tokio::join!(
                bridge.request(draft, bridge.clock().now() + chrono::Duration::minutes(1)),
                async {
                    first.wait(|s| !s.settled.is_empty()).await;
                    b.serve().await
                }
            );
            let answer = reply(answer);
            assert_eq!(answer.env.sender, "builder.host-a");
            assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
            linux.worker.drained().await;
            let saved = get(linux.h.as_ref(), FIRST).await.unwrap().value;
            assert_eq!(saved["status"], "pass", "{saved}");
            assert_eq!(memory.replies().len(), 1);
            let notes: Vec<_> = memory
                .stored()
                .into_iter()
                .filter(|s| s.subject.starts_with("note."))
                .collect();
            assert_eq!(notes.len(), 1);
            assert_eq!(notes[0].subject, "note.seat-a");
            assert_eq!(
                notes[0].decode().unwrap().env.about.unwrap().ask.as_deref(),
                Some("original")
            );
            linux.ran_once();
            assert!(!mac.root.path().join("build").exists());
            assert!(!mac.worker.lane.cfg.root.join("artifacts").exists());
            first.stop().await.unwrap();
            second.stop().await.unwrap();
        }
    }

    #[tokio::test]
    async fn both_event_consumers_wait_for_the_whole_landing_in_either_order() {
        let repo = tempfile::tempdir().unwrap();
        let head = origin(repo.path());
        for mac_first in [false, true] {
            let (memory, _) = fleet();
            let linux = Site::new(&memory, LINUX).await;
            let mac = Site::new(&memory, MAC).await;
            let (a, b) = if mac_first {
                (&mac, &linux)
            } else {
                (&linux, &mac)
            };
            a.checkout(repo.path(), false);
            b.checkout(repo.path(), false);
            let owner_a = a.worker.start(a.h.clone()).await.unwrap();
            let owner_b = b.worker.start(b.h.clone()).await.unwrap();
            let mut first = a.serve().await;
            let event = landed(&head);
            let decision = json!({"env":{"id":"decision","kind":"evt.coordinator.decision","v":2,
                "time":"20261218T172001Z","sender":"coordinator","about":{"repo":"demo","issue":1007}},
                "body":{"action":"landed","state":"applied","trigger":0,"rule":"end","to":null,"reason":"task ended","candidates":[]}});
            memory.inject(
                "evt.coordinator.decision",
                serde_json::to_vec(&decision).unwrap(),
            );
            memory.inject("evt.lander.landed", event.encode());
            async fn handled(service: &mut Running) {
                let status = service
                    .wait(|s| s.handled.len() >= 2 || s.stuck.is_some())
                    .await;
                assert!(status.stuck.is_none(), "{:?}", status.stuck);
                for (_, _, outcome) in status.handled {
                    assert_eq!(outcome, Handled::Done);
                }
            }
            handled(&mut first).await;
            a.worker.drained().await;
            let rows = records(a.h.as_ref()).await.unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["status"], "pass", "{}", rows[0]);
            assert!(!a.root.path().join("removed").exists());
            let mut second = b.serve().await;
            handled(&mut second).await;
            b.worker.drained().await;
            let rows = records(a.h.as_ref()).await.unwrap();
            assert_eq!(rows.len(), 2);
            for row in &rows {
                assert_eq!(row["status"], "pass", "{row}");
            }
            memory
                .until(|m| {
                    m.writes()
                        .iter()
                        .filter(|w| {
                            w.name.starts_with("doc.builder.retire.") && w.value["done"] == true
                        })
                        .count()
                        == 2
                })
                .await;
            first.stop().await.unwrap();
            second.stop().await.unwrap();
            owner_a.abort();
            owner_b.abort();
            for site in [a, b] {
                site.worker.handle(site.h.clone(), &event).await.unwrap();
                site.worker.reconcile_runs(site.h.clone()).await.unwrap();
                site.worker.drained().await;
                site.ran_once();
                let host = site.h.host().unwrap();
                assert_eq!(
                    fs::read_to_string(site.root.path().join("removed")).unwrap(),
                    format!("{host}=demo=1007\n")
                );
                for r in &rows {
                    let id = r["id"].as_str().unwrap();
                    let owns = r["host"] == host;
                    assert_eq!(
                        owns,
                        r["platform"] == site.worker.lane.exec.platform().as_str()
                    );
                    assert_eq!(
                        site.worker
                            .lane
                            .cfg
                            .root
                            .join("artifacts")
                            .join(id)
                            .is_dir(),
                        owns
                    );
                    assert_eq!(site.worker.lane.log_dir(id).is_ok(), owns);
                }
            }
            assert_eq!(
                memory
                    .stored()
                    .iter()
                    .filter(|s| s.subject == "evt.builder.built")
                    .count(),
                2
            );
            assert!(
                memory
                    .stored()
                    .iter()
                    .all(|s| s.subject != "evt.builder.not_run")
            );
        }
    }
}
