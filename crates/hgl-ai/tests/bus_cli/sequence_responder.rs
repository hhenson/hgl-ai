//! hgl-ai#1466: the coordinator responder against live JetStream and a scripted Forgejo.

use hgl_ai_bus::StreamNote;
use hgl_ai_gh::forge::forgejo::ForgejoForge;
use hgl_ai_gh::sequence::responder::{blocks_key, purge_superseded};
use hgl_ai_gh::sequence::{Outcome, Phase, TaskSequence};
use hgl_ai_proto::utc_stamp;

use super::*;

const LAST: &str = "6666666666666666666666666666666666666666";
const LAST_MERGE: &str = "7777777777777777777777777777777777777777";

struct Responder {
    bus: Bus,
    settings: hgl_ai_gh::Settings,
    task: TaskKey,
}

impl Responder {
    async fn during(
        &self,
        fixture: &Fixture,
        path: &'static str,
        change: impl Future<Output = ()>,
    ) -> Outcome {
        let (entered, wait) = tokio::sync::oneshot::channel();
        let (resume, paused) = tokio::sync::oneshot::channel();
        *fixture.pause.lock().unwrap() = Some(Pause {
            path,
            entered,
            resume: paused,
        });
        tokio::time::timeout(Duration::from_secs(60), async {
            let pass = self.pass(false);
            tokio::pin!(pass);
            tokio::select! {
                result = &mut pass => panic!("expected read of {path}, got {result:?}"),
                result = wait => result.unwrap(),
            }
            change.await;
            resume.send(()).unwrap();
            pass.await
        })
        .await
        .unwrap()
    }

    async fn pass(&self, manual: bool) -> Outcome {
        let resolved = self.settings.resolved_repo("alpha");
        let full_repo = resolved.full_name();
        let forge =
            ForgejoForge::from_resolved(resolved, self.settings.role_credential_for("alpha"))
                .unwrap();
        Box::pin(
            TaskSequence {
                bus: &self.bus,
                forge: &forge,
                task: &self.task,
                full_repo: &full_repo,
                target_branch: "trunk",
                branch_prefix: &self.settings.branch_prefix,
            }
            .respond(
                &self.settings,
                chrono::Utc::now(),
                &Seat::new("coord").unwrap(),
                "coordinator under test",
                manual,
            ),
        )
        .await
        .unwrap()
    }
}

async fn inbox(bus: &Bus, seat: &str) -> Vec<StreamNote> {
    bus.read_notes(&[Seat::new(seat).unwrap()], 1, 200, Duration::ZERO)
        .await
        .unwrap()
}

async fn reports(bus: &Bus, controller: &Seat) -> Vec<String> {
    bus.read_notes(std::slice::from_ref(controller), 1, 200, Duration::ZERO)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.note.body.starts_with("[sequence]"))
        .map(|n| n.note.body)
        .collect()
}

/// Rewrite the stored start, as a crash at that point would leave it.
async fn rewrite_intent(bus: &Bus, task: &TaskKey, edit: impl FnOnce(&mut Value)) {
    let key = hgl_ai_gh::sequence::key(task);
    let (entry, revision) = bus.state_last(&key).await.unwrap();
    let mut record: Value = serde_json::from_str(&entry.unwrap().value).unwrap();
    edit(&mut record["intent"]);
    bus.state_replace(&key, &record.to_string(), revision)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_responder_starts_exactly_one_successor_on_live_jetstream() {
    Box::pin(exercise_responder(Scenario::Lifecycle)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn assign_and_sequence_race_for_the_last_slot() {
    Box::pin(exercise_responder(Scenario::Race)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn manual_binding_supersedes_an_unsent_sequence_claim() {
    Box::pin(exercise_responder(Scenario::Bind)).await;
}

enum Scenario {
    Lifecycle,
    Race,
    Bind,
}

async fn exercise_responder(scenario: Scenario) {
    let race_assign = !matches!(scenario, Scenario::Lifecycle);
    let mut registry = Registry::default();
    let admin = registry.issue("test-admin", HubRole::Admin, false).unwrap();
    let controller = registry
        .issue("test-controller", HubRole::Controller, false)
        .unwrap();
    let coord = registry.issue("test-coord", HubRole::Coord, false).unwrap();
    let seat = registry.issue("test-seat", HubRole::Seat, false).unwrap();
    let auth = Auth::Users(&registry);
    let hub = Hub::start_conf("sequence-responder", &seat, |dir| {
        let store = dir.join("store");
        std::fs::create_dir_all(&store).unwrap();
        render_conf("127.0.0.1", 0, &store, &auth)
    })
    .unwrap();
    let write = |name, contents: &str| {
        let file = hub.dir.0.join(name);
        std::fs::write(&file, contents).unwrap();
        file
    };
    let admin_cred = write("admin.cred", &admin);
    let controller_cred = write("controller.cred", &controller);
    ok(&run(&hub, &admin_cred, &["init"]).await);
    let bus = Bus::connect_with(&hub.url, parse_credential(&admin).unwrap())
        .await
        .unwrap();
    let task = TaskKey {
        repo: "alpha".into(),
        issue: 7,
    };
    let w1 = Seat::new("w1").unwrap();
    let tree: TreeRecord = serde_json::from_value(json!({
        "host": "test-host", "seat": "w1", "task": task, "path": "fixture",
        "branch": "codex/q7-item-41", "created_at": "20261207T175939Z", "class": "complex"
    }))
    .unwrap();
    bus.tree_put(&tree).await.unwrap();
    let fixture = Arc::new(Fixture::default());
    *fixture.parent.lock().unwrap() = json!({"number":7,"state":"open","labels":[]});
    fixture.labels.lock().unwrap().extend([
        (7, json!([])),
        (41, json!([])),
        (42, json!([])),
        (43, json!([])),
    ]);
    fixture.pull(41, HEAD, None);
    configure_forge(&hub, &serve(fixture.clone()).await);
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    if race_assign {
        cfg.fleet.open_prs.insert("alpha".into(), 1);
        cfg.github.implementor_pool.seats = vec![w1.clone(), Seat::new("w2").unwrap()];
        cfg.save(&hub.config).unwrap();
    }
    let settings = hgl_ai_gh::Settings::from_config(&cfg).unwrap();
    let controller_seat = settings.controller.clone();
    let responder = Responder {
        bus: Bus::connect_with(&hub.url, parse_credential(&coord).unwrap())
            .await
            .unwrap(),
        settings,
        task: task.clone(),
    };
    let status = || async {
        let output = run(
            &hub,
            &controller_cred,
            &["--json", "sequence", "status", "alpha", "7"],
        )
        .await;
        serde_json::from_str::<Value>(&ok(&output)).unwrap()
    };
    let cli = |args: Vec<String>| {
        let (hub, cred) = (&hub, &controller_cred);
        async move {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            run(hub, cred, &args).await
        }
    };
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();

    let items: Vec<Value> = ["A", "B", "C"]
        .iter()
        .map(|id| json!({"id":id,"instructions":format!("Implement {id}")}))
        .collect();
    let plan = write(
        "plan.json",
        &json!({"seat":"w1","priority":{"level":"owner-priority","source":"owner request #7"},"items":items})
            .to_string(),
    );
    let rev = revision(
        &cli(args(&[
            "--json",
            "sequence",
            "register",
            "alpha",
            "7",
            "--plan",
            plan.to_str().unwrap(),
            "--if-revision",
            "0",
        ]))
        .await,
    );
    let rev = revision(
        &cli(args(&[
            "--json",
            "sequence",
            "bind",
            "alpha",
            "7",
            "A",
            "41",
            HEAD,
            "--if-revision",
            &rev,
        ]))
        .await,
    );
    ok(&run(
        &hub,
        &controller_cred,
        &[
            "state",
            "put",
            hgl_ai_proto::usage_dispatch::KEY,
            r#"{"guards":{},"reservations":[]}"#,
        ],
    )
    .await);
    let host: HostRecord = serde_json::from_value(json!({
        "host":"test-host","seats":[{
            "seat":"w1","role":"implementor","runtime":"claude","family":"claude",
            "model":"test-fable","profile":"test-profile"
        }],
        "memcap_gb":32,"work_root_free_gb":100,"updated_at":utc_now_stamp()
    }))
    .unwrap();
    bus.host_put(&host).await.unwrap();

    // Off until switched on after reconciling the current item.
    assert_eq!(responder.pass(false).await, Outcome::Off);
    ok(&cli(args(&[
        "--json",
        "sequence",
        "responder",
        "alpha",
        "7",
        "on",
        "--if-revision",
        &rev,
    ]))
    .await);
    assert_eq!(
        responder.pass(false).await,
        Outcome::Waiting {
            phase: Phase::Waiting
        }
    );

    // A merge without the operator's acknowledgement is surfaced once, through restarts.
    fixture.pull(41, HEAD, Some(MERGE));
    for _ in 0..2 {
        assert!(matches!(
            responder.pass(false).await,
            Outcome::Blocked { ref codes, .. } if codes == &["landing_unconfirmed"]
        ));
    }
    let told = reports(&bus, &controller_seat).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0].contains("landed.log has no acknowledgement"),
        "{told:?}"
    );

    // Acknowledged: the landed item's tree is still registered, so the start waits quietly.
    // The coordinator's wake watch sees the operator's acknowledgement.
    let mut wake = responder
        .bus
        .state_watch(&hgl_ai_gh::sequence::responder::wake_keys())
        .await
        .unwrap();
    bus.append_line("landed.log", &format!("20261207T175939Z alpha #41 {MERGE}"))
        .await
        .unwrap();
    let woken = tokio::time::timeout(Duration::from_secs(30), wake.next())
        .await
        .unwrap();
    assert_eq!(woken.unwrap().unwrap(), "landed.log");
    drop(wake);
    assert!(matches!(
        responder.pass(false).await,
        Outcome::Blocked { ref codes, .. } if codes == &["predecessor_cleanup"]
    ));
    assert_eq!(reports(&bus, &controller_seat).await.len(), 1);
    assert!(status().await["recorded"]["reasons"][0]["code"] == "predecessor_cleanup");

    // The bridge processes the predecessor's landed note: it ends and removes the tree.
    let mut landed = Note::new(
        controller_seat.clone(),
        w1.clone(),
        Kind::Landed,
        "Landed: alpha#41\n",
    );
    landed.repo = Some("alpha".into());
    landed.issue = 7;
    landed.pr = Some(41);
    landed.head = Some(HEAD.into());
    landed.branch = Some("codex/q7-item-41".into());
    landed.base = Some(MERGE.into());
    let end = bus.send(&landed).await.unwrap().seq;
    bus.ended_put(&w1, &task, end).await.unwrap();
    bus.tree_del_of(&tree).await.unwrap();

    // A hold racing the claim blocks it and is reported once; clearing it resumes the item.
    let hold = r#"{"next":2,"holds":[{"id":1,"reason":"maintenance","by":"controller","at":"20261207T175939Z"}]}"#;
    bus.state_put("dispatch.hold", hold).await.unwrap();
    for _ in 0..2 {
        assert!(matches!(
            responder.pass(false).await,
            Outcome::Blocked { ref codes, .. } if codes == &["dispatch_hold"]
        ));
    }
    let told = reports(&bus, &controller_seat).await;
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told[1].contains("item B") && told[1].contains("dispatch.hold #1"));
    bus.state_put("dispatch.hold", "{}").await.unwrap();

    if race_assign {
        let snapshot = json!({"observed":chrono::Utc::now().timestamp(),"cadence_secs":300,
            "through":end,"pending":[],"repos":{"alpha":{"main":MERGE,"count":0,"cap":1,"pulls":[],"tasks":[]}}});
        bus.state_put("caps", &snapshot.to_string()).await.unwrap();
        // Force a capacity refusal before racing for the reopened slot, regardless
        // of which publisher wins the race below.
        let mut other = Note::new(
            controller_seat.clone(),
            Seat::new("w2").unwrap(),
            Kind::Assign,
            "other work",
        );
        other.repo = Some("alpha".into());
        other.issue = 9;
        bus.send(&other).await.unwrap();
        assert!(matches!(
            responder.pass(false).await,
            Outcome::Blocked { ref codes, .. } if codes == &["dispatch_capacity"]
        ));
        if matches!(scenario, Scenario::Bind) {
            // The seat started B independently while the capacity refusal
            // left the sequence's own send unacknowledged.
            let mut underway = tree.clone();
            underway.branch = Some("codex/q7-item-42".into());
            let mut manual = Note::new(
                controller_seat.clone(),
                w1.clone(),
                Kind::Note,
                "B underway",
            );
            manual.repo = Some("alpha".into());
            manual.issue = 7;
            underway.seq = Some(bus.send(&manual).await.unwrap().seq);
            bus.tree_put(&underway).await.unwrap();
            fixture.pull(42, NEXT, None);
            let rev = status().await["revision"].to_string();
            ok(&cli(args(&[
                "--json",
                "sequence",
                "bind",
                "alpha",
                "7",
                "B",
                "42",
                NEXT,
                "--if-revision",
                &rev,
            ]))
            .await);
            assert_eq!(
                responder.pass(false).await,
                Outcome::Waiting {
                    phase: Phase::Waiting
                }
            );
            assert!(status().await["intent"].is_null());
            fixture.pull(42, NEXT, Some(NEXT_MERGE));
            bus.append_line(
                "landed.log",
                &format!("20261207T180000Z alpha #42 {NEXT_MERGE}"),
            )
            .await
            .unwrap();
            underway.branch = Some("codex/q7-next".into());
            bus.tree_put(&underway).await.unwrap();
            assert!(
                matches!(responder.pass(false).await, Outcome::Queued {item, ..} if item == "C")
            );
            let starts = inbox(&bus, "w1").await;
            assert!(
                !starts
                    .iter()
                    .any(|n| n.note.body.contains("Start sequence item B"))
            );
            assert_eq!(
                starts
                    .iter()
                    .filter(|n| n.note.body.contains("Start sequence item C"))
                    .count(),
                1
            );
            return;
        }
        bus.state_put("dispatch.hold", hold).await.unwrap();
        other.kind = Kind::Closed;
        bus.send(&other).await.unwrap();
        assert!(matches!(
            responder.pass(false).await,
            Outcome::Blocked { ref codes, .. } if codes == &["dispatch_hold"]
        ));
        bus.state_put("dispatch.hold", "{}").await.unwrap();
        bus.state_put("mode", "drain").await.unwrap();
        assert!(matches!(
            responder.pass(false).await,
            Outcome::Blocked { ref codes, .. } if codes == &["drain"]
        ));
        bus.state_put("mode", "normal").await.unwrap();
        fixture.parent.lock().unwrap()["state"] = json!("closed");
        assert_eq!(responder.pass(false).await, Outcome::Complete);
        assert!(
            inbox(&bus, "w1")
                .await
                .iter()
                .all(|n| n.note.kind != Kind::Assign)
        );
        fixture.parent.lock().unwrap()["state"] = json!("open");
        // These changes happen inside the eligibility callback, after the
        // first reading of their respective gates.
        let held = responder
            .during(&fixture, "/issues/7/labels", async {
                bus.state_put("dispatch.hold", hold).await.unwrap();
            })
            .await;
        assert!(
            matches!(&held, Outcome::Blocked { codes, .. } if codes == &["dispatch_hold"]),
            "{held:?}"
        );
        bus.state_put("dispatch.hold", "{}").await.unwrap();
        let drained = responder
            .during(&fixture, "/issues/7/labels", async {
                bus.state_put("mode", "drain").await.unwrap();
            })
            .await;
        assert!(
            matches!(&drained, Outcome::Blocked { codes, .. } if codes == &["drain"]),
            "{drained:?}"
        );
        bus.state_put("mode", "normal").await.unwrap();
        let closed = responder
            .during(&fixture, "/pulls/41", async {
                fixture.parent.lock().unwrap()["state"] = json!("closed");
            })
            .await;
        assert_eq!(closed, Outcome::Complete);
        assert!(
            inbox(&bus, "w1")
                .await
                .iter()
                .all(|n| n.note.kind != Kind::Assign)
        );
        fixture.parent.lock().unwrap()["state"] = json!("open");
        // The capacity callback reads the parent. Move main while it is
        // paused and require the clean release to be rejected on resume.
        *fixture.main.lock().unwrap() = Some(MERGE.into());
        fixture.pulls.lock().unwrap().insert(
            77,
            json!({
                "number":77,"state":"open","merged":false,"draft":false,"labels":[],
                "head":{"ref":"covered","sha":REVIEWED,"repo":{"full_name":"example/alpha"}},
                "base":{"ref":"main","repo":{"full_name":"example/alpha"}}
            }),
        );
        let mut covered = tree.clone();
        covered.seat = Seat::new("w3").unwrap();
        covered.task.issue = 77;
        covered.branch = Some("covered".into());
        covered.families = vec![hgl_ai_proto::Family::Gpt];
        bus.tree_put(&covered).await.unwrap();
        let mut snapshot = snapshot;
        snapshot["repos"]["alpha"]["pulls"] = json!([{
            "number":77,"head":REVIEWED,"branch":"covered","draft":false,"ready":true,
            "clean":true,"exempt":false,"reason":"clean",
            "release":{"authors":["gpt"],"skipped_verdicts":false}
        }]);
        bus.state_put("caps", &snapshot.to_string()).await.unwrap();
        let moved = responder
            .during(&fixture, "/issues/7", async {
                *fixture.main.lock().unwrap() = Some(NEXT_MERGE.into());
            })
            .await;
        assert!(
            matches!(&moved, Outcome::Blocked { codes, .. } if codes == &["dispatch_capacity"]),
            "{moved:?}"
        );
        let blocked = status().await;
        assert!(
            blocked["recorded"]["reasons"][0]["detail"]
                .as_str()
                .unwrap()
                .contains("main moved"),
            "{blocked}"
        );
        *fixture.main.lock().unwrap() = Some(MERGE.into());

        let assign = cli(args(&[
            "note",
            "send",
            "--kind",
            "assign",
            "--from",
            "controller",
            "--to",
            "w2",
            "--repo",
            "alpha",
            "--issue",
            "8",
            "--body",
            "work",
        ]));
        let (automatic, manual) = tokio::join!(responder.pass(false), assign);
        let mut all = inbox(&bus, "w1").await;
        all.extend(inbox(&bus, "w2").await);
        let starts = all
            .iter()
            .filter(|n| n.note.kind == Kind::Assign && n.note.issue != other.issue)
            .collect::<Vec<_>>();
        assert_eq!(starts.len(), 1, "{automatic:?} {}", err(&manual));
        if starts[0].note.recipient == w1 {
            assert!(matches!(automatic, Outcome::Queued { .. }));
            assert_eq!(manual.status.code(), Some(3), "{}", err(&manual));
            assert!(err(&manual).contains("cap reached: alpha 1 of 1"));
        } else {
            ok(&manual);
            assert!(
                matches!(automatic, Outcome::Blocked { ref codes, .. } if codes == &["dispatch_capacity"])
            );
            let mut close = Note::new(
                controller_seat,
                Seat::new("w2").unwrap(),
                Kind::Closed,
                "withdrawn",
            );
            close.repo = Some("alpha".into());
            close.issue = 8;
            bus.send(&close).await.unwrap();
            assert!(matches!(
                responder.pass(false).await,
                Outcome::Queued { .. }
            ));
        }
        return;
    }

    // Two consumers race: the coordinator and the controller's manual takeover.
    let manual = cli(args(&["--json", "sequence", "start", "alpha", "7"]));
    let (automatic, manual) = tokio::join!(responder.pass(false), manual);
    let manual: Value = serde_json::from_str(&ok(&manual)).unwrap();
    let starts: Vec<_> = inbox(&bus, "w1")
        .await
        .into_iter()
        .filter(|n| n.note.kind == Kind::Assign)
        .collect();
    assert_eq!(starts.len(), 1, "{automatic:?} {manual}");
    let start = &starts[0];
    assert!(start.seq > end);
    assert_eq!(start.note.base.as_deref(), Some(MERGE));
    assert_eq!(start.note.task(), Some(task.clone()));
    assert!(
        start
            .note
            .body
            .starts_with("[sequence] Start sequence item B\n")
    );
    assert!(start.note.body.contains("Keep the parent issue open"));
    let queued = Outcome::Queued {
        item: "B".into(),
        seq: start.seq,
    };
    assert!(automatic == queued || matches!(automatic, Outcome::Busy { .. }));
    assert!(manual == serde_json::to_value(&queued).unwrap() || manual["outcome"] == "busy");
    // Both passes have returned, so the winner's committed start is what status reads; the
    // loser may have found the lease held and written nothing (hgl-ai#1570).
    let shown = status().await;
    assert_eq!(shown["current"]["id"], "B", "{shown}");
    assert_eq!(shown["intent"]["delivery"]["seq"], start.seq, "{shown}");
    assert!(
        shown["recorded"].is_null(),
        "{automatic:?} {manual} {shown}"
    );

    // Repeated or out-of-order landings, and a crash after publishing but before the
    // queued mark, reconcile with the retained note instead of sending again.
    bus.append_line("landed.log", &format!("20261207T175940Z alpha #41 {MERGE}"))
        .await
        .unwrap();
    assert_eq!(responder.pass(false).await, queued);
    rewrite_intent(&bus, &task, |intent| {
        intent["delivery"] = json!({"state":"claimed"})
    })
    .await;
    // Even under a new hold, finish recording a start the broker already accepted.
    bus.state_put("dispatch.hold", hold).await.unwrap();
    assert_eq!(responder.pass(false).await, queued);
    bus.state_put("dispatch.hold", "{}").await.unwrap();
    assert_eq!(
        inbox(&bus, "w1").await.len(),
        2,
        "the landed note and one start"
    );

    // The seat's bridge makes the tree for the start: admitted, then its PR is bound from the
    // coordinator's PR table without a controller turn.
    let mut started = tree.clone();
    started.branch = Some("codex/q7-start-sequence-item-b".into());
    started.seq = Some(start.seq);
    bus.tree_put(&started).await.unwrap();
    assert_eq!(
        responder.pass(false).await,
        Outcome::Admitted {
            item: "B".into(),
            seq: start.seq
        }
    );
    fixture.pull(42, NEXT, None);
    bus.state_put("prs", "# taskpr\talpha\t7\t42\n")
        .await
        .unwrap();
    assert_eq!(
        responder.pass(false).await,
        Outcome::Waiting {
            phase: Phase::Waiting
        }
    );
    assert_eq!(status().await["binding"]["pr"], 42);

    // B lands; the seat keeps its tree on another branch, so C starts by a task note.
    fixture.pull(42, NEXT, Some(NEXT_MERGE));
    bus.append_line(
        "landed.log",
        &format!("20261207T180000Z alpha #42 {NEXT_MERGE}"),
    )
    .await
    .unwrap();
    let Outcome::Queued { item, seq } = responder.pass(false).await else {
        panic!("C should start");
    };
    assert_eq!(item, "C");
    let notes = inbox(&bus, "w1").await;
    let note = notes.iter().find(|n| n.seq == seq).unwrap();
    assert_eq!(note.note.kind, Kind::Note);
    assert!(note.note.body.contains("final item"));

    // A start neither retained nor recent is a visible delivery block until re-enabled.
    let old = utc_stamp(chrono::Utc::now() - chrono::Duration::days(15));
    rewrite_intent(&bus, &task, |intent| {
        intent["delivery"] = json!({"state":"claimed"});
        intent["message_id"] = json!("sequence-start/never-published");
        intent["claimed_at"] = json!(old);
    })
    .await;
    assert!(matches!(
        responder.pass(false).await,
        Outcome::Blocked { ref codes, .. } if codes == &["delivery_ambiguous"]
    ));
    assert_eq!(reports(&bus, &controller_seat).await.len(), 3);

    // A publishing pass purges only the blocks revision it read under its lease: a newer
    // holder's record, written while that pass stalled, survives (hgl-ai#1570).
    let blocks = blocks_key(&task);
    let (read, read_rev) = bus.state_last(&blocks).await.unwrap();
    let mut newer: Value = serde_json::from_str(&read.unwrap().value).unwrap();
    newer["updated_at"] = json!("20261207T180200Z");
    let newer_rev = bus
        .state_replace(&blocks, &newer.to_string(), read_rev)
        .await
        .unwrap();
    assert!(!purge_superseded(&bus, &task, read_rev).await.unwrap());
    let (kept, kept_rev) = bus.state_last(&blocks).await.unwrap();
    assert_eq!(kept_rev, newer_rev);
    assert_eq!(
        serde_json::from_str::<Value>(&kept.unwrap().value).unwrap(),
        newer
    );
    let rev = status().await["revision"].to_string();
    ok(&cli(args(&[
        "--json",
        "sequence",
        "responder",
        "alpha",
        "7",
        "on",
        "--if-revision",
        &rev,
    ]))
    .await);
    let Outcome::Queued { seq: resent, .. } = responder.pass(false).await else {
        panic!("a re-enabled start is published once");
    };
    assert!(resent > seq);
    let shown = status().await;
    assert_eq!(shown["generation"], 2);
    // The publishing pass itself clears the block it replaced (hgl-ai#1570).
    assert!(shown["recorded"].is_null(), "{shown}");

    // The final item lands: complete, and no work note follows.
    fixture.pull(43, LAST, None);
    bus.state_put("prs", "# taskpr\talpha\t7\t43\n")
        .await
        .unwrap();
    assert_eq!(
        responder.pass(false).await,
        Outcome::Waiting {
            phase: Phase::Waiting
        }
    );
    fixture.pull(43, LAST, Some(LAST_MERGE));
    bus.append_line(
        "landed.log",
        &format!("20261207T180100Z alpha #43 {LAST_MERGE}"),
    )
    .await
    .unwrap();
    let before = inbox(&bus, "w1").await.len();
    assert_eq!(responder.pass(false).await, Outcome::Complete);
    assert_eq!(responder.pass(false).await, Outcome::Complete);
    assert_eq!(inbox(&bus, "w1").await.len(), before);
    assert_eq!(reports(&bus, &controller_seat).await.len(), 3);
}
