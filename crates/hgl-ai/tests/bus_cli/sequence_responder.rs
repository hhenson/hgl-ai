//! hgl-ai#1466: the coordinator responder against live JetStream and a scripted Forgejo.

use hgl_ai_bus::{BusError, ScriptedClock, StreamNote, TickClock};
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
    clock: Option<ScriptedClock>,
}

impl Responder {
    async fn during(
        &self,
        fixture: &Fixture,
        path: &'static str,
        change: impl Future<Output = ()>,
    ) -> Outcome {
        self.during_nth(fixture, path, 0, change).await
    }

    async fn during_nth(
        &self,
        fixture: &Fixture,
        path: &'static str,
        skip: usize,
        change: impl Future<Output = ()>,
    ) -> Outcome {
        let (entered, wait) = tokio::sync::oneshot::channel();
        let (resume, paused) = tokio::sync::oneshot::channel();
        *fixture.pause.lock().unwrap() = Some(Pause {
            path,
            skip,
            entered,
            resume: paused,
        });
        // The pass and the racing hub write both live across the pause.
        let change = Box::pin(change);
        let mut pass = Box::pin(self.pass(false));
        tokio::time::timeout(Duration::from_secs(60), async {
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
        self.try_pass(manual).await.unwrap()
    }

    async fn try_pass(&self, manual: bool) -> Result<Outcome, Box<hgl_ai_gh::Error>> {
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
                || {
                    self.clock.as_ref().map_or_else(chrono::Utc::now, |clock| {
                        chrono::DateTime::from_timestamp(clock.now_secs(), 0).unwrap()
                    })
                },
                &Seat::new("coord").unwrap(),
                "coordinator under test",
                manual,
            ),
        )
        .await
        .map_err(Box::new)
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn findings_receipt_during_final_forge_reads_refuses_cap_and_clean_seat() {
    Box::pin(exercise_responder(Scenario::Findings)).await;
}

enum Scenario {
    Lifecycle,
    Race,
    Bind,
    Findings,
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
    super::uncapped_intake(&bus, "alpha").await;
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
    let mut responder = Responder {
        clock: None,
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
        "host":"test-host","seats":[
            {
                "seat":"w1","role":"implementor","runtime":"claude","family":"claude",
                "model":"test-fable","profile":"test-profile"
            },
            {
                "seat":"r1","role":"reviewer","runtime":"claude","family":"claude",
                "model":"test-fable","profile":"test-profile"
            }
        ],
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

    // Keep the mutually exclusive scenarios in separate poll frames. In
    // debug builds the temporaries of every await otherwise share the
    // responder's test thread stack, even for branches it never takes.
    let mut findings = async || {
        *fixture.main.lock().unwrap() = Some(MERGE.into());
        let post_findings = |pr: u64, head: &str| {
            let mut note = Note::new(
                Seat::new("r1").unwrap(),
                controller_seat.clone(),
                Kind::Receipt,
                json!({
                    "repo": "alpha",
                    "pr": pr,
                    "head": head,
                    "main": MERGE,
                    "reviewer": "r1",
                    "family": "claude",
                    "model": "test-fable",
                    "verdict": "findings",
                    "evidence": "P2 finding during final forge read",
                    "limitations": "test"
                })
                .to_string(),
            );
            note.repo = Some("alpha".into());
            note.issue = pr;
            note.head = Some(head.into());
            note
        };
        let add_clean_pr = |pr: u64, head: &str, branch: &str, owner: &str, cap: u32| {
            fixture.pulls.lock().unwrap().insert(
                pr,
                json!({
                    "number":pr,"state":"open","merged":false,"draft":false,"labels":[],
                    "head":{"ref":branch,"sha":head,"repo":{"full_name":"example/alpha"}},
                    "base":{"ref":"main","repo":{"full_name":"example/alpha"}}
                }),
            );
            let mut covered = tree.clone();
            covered.seat = Seat::new(owner).unwrap();
            covered.task.issue = pr;
            covered.branch = Some(branch.into());
            covered.families = vec![hgl_ai_proto::Family::Gpt];
            let snap = json!({
                "feature_intake":true,
                "observed":chrono::Utc::now().timestamp(),"cadence_secs":300,"through":end,"pending":[],
                "repos":{"alpha":{"main":MERGE,"count":1,"cap":cap,"pulls":[{
                    "number":pr,"head":head,"branch":branch,"draft":false,"ready":true,
                    "clean":true,"exempt":false,"reason":"clean",
                    "release":{"authors":["gpt"],"simple":false,"skipped_verdicts":false}
                }],"tasks":[]}}
            });
            (covered, snap)
        };

        // 1) A clean PR alone fills the cap even without a finding.
        let (covered, snap) = add_clean_pr(77, REVIEWED, "covered", "w3", 1);
        bus.tree_put(&covered).await.unwrap();
        bus.state_put("caps", &snap.to_string()).await.unwrap();
        let cap_refused = responder.pass(false).await;
        assert!(
            matches!(&cap_refused, Outcome::Blocked { codes, .. } if codes == &["dispatch_capacity"]),
            "{cap_refused:?}"
        );
        let detail = status().await["recorded"]["reasons"][0]["detail"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(detail.contains("cap reached: alpha 1 of 1"), "{detail}");
        assert!(detail.contains("#77 clean"), "{detail}");
        assert!(
            inbox(&bus, "w1")
                .await
                .iter()
                .all(|n| n.note.kind != Kind::Assign)
        );

        // 2) Seat held through landing: repo cap = 2 is open, w1 holds clean PR #78;
        // a findings receipt arrives during releases.confirm's final /branches/main read.
        bus.tree_del_of(&covered).await.unwrap();
        fixture.pulls.lock().unwrap().remove(&77);
        responder.settings.open_pr_caps.insert("alpha".into(), 2);
        let (owned, snap) = add_clean_pr(78, NEXT, "covered-78", "w1", 2);
        bus.tree_put(&owned).await.unwrap();
        bus.state_put("caps", &snap.to_string()).await.unwrap();
        let seat_refused = responder
            .during_nth(&fixture, "/branches/main", 1, async {
                bus.send(&post_findings(78, NEXT)).await.unwrap();
            })
            .await;
        assert!(
            matches!(&seat_refused, Outcome::Blocked { codes, .. } if codes == &["dispatch_capacity"]),
            "{seat_refused:?}"
        );
        let detail = status().await["recorded"]["reasons"][0]["detail"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(detail.contains("w1: holds alpha#78"), "{detail}");
        assert!(detail.contains("review changed"), "{detail}");
        assert!(
            inbox(&bus, "w1")
                .await
                .iter()
                .all(|n| n.note.kind != Kind::Assign)
        );

        // 3) Sendback + registered tree for alpha#7 on w2 during final forge reads:
        // Work::read retires w2's pending assignment into work.trees, and check_admission
        // refuses the start to w1 because w2 holds the live worktree (even with cap open).
        bus.tree_del_of(&owned).await.unwrap();
        fixture.pulls.lock().unwrap().remove(&78);
        let (covered_80, snap_80) = add_clean_pr(80, NEXT, "covered-80", "w3", 2);
        bus.tree_put(&covered_80).await.unwrap();
        bus.state_put("caps", &snap_80.to_string()).await.unwrap();
        let mut w2_tree = tree.clone();
        w2_tree.seat = Seat::new("w2").unwrap();
        w2_tree.branch = Some("codex/q7-w2".into());
        let holder_refused = responder
            .during_nth(&fixture, "/branches/main", 1, async {
                let mut sendback = Note::new(
                    controller_seat.clone(),
                    Seat::new("w2").unwrap(),
                    Kind::Sendback,
                    "moved to w2",
                );
                sendback.repo = Some("alpha".into());
                sendback.issue = 7;
                sendback.head = Some(HEAD.into());
                let sb_seq = bus.send(&sendback).await.unwrap().seq;
                w2_tree.seq = Some(sb_seq);
                w2_tree.handoff_seq = Some(sb_seq);
                bus.tree_put(&w2_tree).await.unwrap();
            })
            .await;
        assert!(
            matches!(&holder_refused, Outcome::Blocked { codes, .. } if codes == &["dispatch_capacity"]),
            "{holder_refused:?}"
        );
        let detail = status().await["recorded"]["reasons"][0]["detail"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            detail.contains("already held by w2 (live worktree registered)"),
            "{detail}"
        );
        assert!(
            inbox(&bus, "w1")
                .await
                .iter()
                .all(|n| n.note.kind != Kind::Assign)
        );
        let w2_end = bus.send(&post_findings(80, NEXT)).await.unwrap().seq;
        bus.ended_put(&Seat::new("w2").unwrap(), &task, w2_end)
            .await
            .unwrap();
        bus.tree_del_of(&w2_tree).await.unwrap();
        bus.tree_del_of(&covered_80).await.unwrap();
        fixture.pulls.lock().unwrap().remove(&80);

        // 4) Closed for another seat during final forge reads keeps a prior reservation
        // from row.tasks (count = 2 == cap 2 with clean #79), while a broadcast
        // Closed withdraws it so #79 alone (count = 1 < 2) admits item B.
        let (covered_79, mut snap_79) = add_clean_pr(79, REVIEWED, "covered-79", "w3", 2);
        snap_79["through"] = json!(w2_end);
        snap_79["repos"]["alpha"]["tasks"] = json!([99]);
        snap_79["repos"]["alpha"]["count"] = json!(2);
        bus.tree_put(&covered_79).await.unwrap();
        bus.state_put("caps", &snap_79.to_string()).await.unwrap();
        let kept_refused = responder
            .during(&fixture, "/branches/main", async {
                let mut closed_other = Note::new(
                    controller_seat.clone(),
                    Seat::new("w2").unwrap(),
                    Kind::Closed,
                    "closed for another seat",
                );
                closed_other.repo = Some("alpha".into());
                closed_other.issue = 99;
                bus.send(&closed_other).await.unwrap();
            })
            .await;
        assert!(
            matches!(&kept_refused, Outcome::Blocked { codes, .. } if codes == &["dispatch_capacity"]),
            "{kept_refused:?}"
        );
        let detail = status().await["recorded"]["reasons"][0]["detail"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(detail.contains("cap reached: alpha 2 of 2"), "{detail}");
        assert!(detail.contains("task #99"), "{detail}");
        assert!(
            inbox(&bus, "w1")
                .await
                .iter()
                .all(|n| n.note.kind != Kind::Assign)
        );

        let mut closed_all = Note::new(
            controller_seat.clone(),
            Seat::broadcast(),
            Kind::Closed,
            "closed for all",
        );
        closed_all.repo = Some("alpha".into());
        closed_all.issue = 99;
        bus.send(&closed_all).await.unwrap();
        assert!(matches!(responder.pass(false).await, Outcome::Queued { item, .. } if item == "B"));
    };
    if matches!(scenario, Scenario::Findings) {
        return Box::pin(findings()).await;
    }

    let race = async || {
        let mut snapshot = json!({"observed":chrono::Utc::now().timestamp(),"cadence_secs":300,
            "through":end,"pending":[],"repos":{"alpha":{"main":MERGE,"count":0,"cap":1,"pulls":[],"tasks":[]}}});
        // A legacy coordinator has not explicitly authorized feature intake.
        bus.state_put("caps", &snapshot.to_string()).await.unwrap();
        assert!(matches!(responder.pass(false).await,
            Outcome::Blocked { ref codes, .. } if codes == &["dispatch_capacity"]));
        assert!(
            status().await["recorded"]["reasons"][0]["detail"]
                .as_str()
                .unwrap()
                .contains("feature intake paused")
        );
        snapshot["feature_intake"] = json!(true);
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
            assert!(status().await["intent"].is_null());
            assert_eq!(
                responder.pass(false).await,
                Outcome::Waiting {
                    phase: Phase::Waiting
                }
            );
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
        // Even a clean PR holds the final slot until landing.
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
        snapshot["repos"]["alpha"]["count"] = json!(1);
        snapshot["repos"]["alpha"]["pulls"] = json!([{
            "number":77,"head":REVIEWED,"branch":"covered","draft":false,"ready":true,
            "clean":true,"exempt":false,"reason":"clean",
            "release":{"authors":["gpt"],"simple":false,"skipped_verdicts":false}
        }]);
        bus.state_put("caps", &snapshot.to_string()).await.unwrap();
        let moved = responder.pass(false).await;
        assert!(
            matches!(&moved, Outcome::Blocked { codes, .. } if codes == &["dispatch_capacity"]),
            "{moved:?}"
        );
        let blocked = status().await;
        assert!(
            blocked["recorded"]["reasons"][0]["detail"]
                .as_str()
                .unwrap()
                .contains("cap reached: alpha 1 of 1"),
            "{blocked}"
        );
        fixture.pulls.lock().unwrap().remove(&77);
        bus.tree_del_of(&covered).await.unwrap();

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
                controller_seat.clone(),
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
    };
    if race_assign {
        return Box::pin(race()).await;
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
        intent.as_object_mut().unwrap().remove("hub_claim");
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
    started.sequence_start = Some(Box::new(hgl_ai_proto::SequenceAdmission {
        seq: start.seq,
        message_id: start.msg_id.clone().unwrap(),
        ordinal: 1,
    }));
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transfer_keeps_one_start_across_both_inboxes() {
    for accounts in [false, true] {
        for (responder_first, recreate) in [(false, false), (true, false), (false, true)] {
            tokio::time::timeout(
                Duration::from_secs(90),
                Box::pin(transfer(accounts, responder_first, recreate)),
            )
            .await
            .unwrap();
        }
    }
}

struct TransferFixture {
    hub: Hub,
    admin: String,
    console: String,
    bus: Bus,
    tree: TreeRecord,
    fixture: Arc<Fixture>,
    responder: Responder,
    record: Value,
}

async fn transfer_fixture(accounts: bool) -> TransferFixture {
    let mut registry = Registry::default();
    let admin = registry.issue("test-admin", HubRole::Admin, false).unwrap();
    let console = registry
        .issue("test-console", HubRole::Console, false)
        .unwrap();
    let coord = registry.issue("test-coord", HubRole::Coord, false).unwrap();
    let auth = if accounts {
        Auth::Accounts(&registry)
    } else {
        Auth::Users(&registry)
    };
    let hub = Hub::start_conf("sequence-transfer", &console, |dir| {
        let store = dir.join("store");
        std::fs::create_dir_all(&store).unwrap();
        render_conf("127.0.0.1", 0, &store, &auth)
    })
    .unwrap();
    let bus = Bus::connect_with(&hub.url, parse_credential(&admin).unwrap())
        .await
        .unwrap();
    bus.provision().await.unwrap();
    super::uncapped_intake(&bus, "alpha").await;
    let task = TaskKey {
        repo: "alpha".into(),
        issue: 7,
    };
    let tree: TreeRecord = serde_json::from_value(json!({
        "host":"test-host","seat":"w2","task":task,"path":"fixture",
        "branch":"codex/q7-item-42","created_at":utc_now_stamp()
    }))
    .unwrap();
    bus.tree_put(&tree).await.unwrap();
    let fixture = Arc::new(Fixture::default());
    *fixture.parent.lock().unwrap() = json!({"number":7,"state":"open","labels":[]});
    fixture.pull(41, HEAD, Some(MERGE));
    fixture
        .labels
        .lock()
        .unwrap()
        .extend([(7, json!([])), (41, json!([]))]);
    configure_forge(&hub, &serve(fixture.clone()).await);
    let cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    bus.state_put(
        hgl_ai_proto::usage_dispatch::KEY,
        r#"{"guards":{},"reservations":[]}"#,
    )
    .await
    .unwrap();
    let seats = ["w1", "w2"].map(|seat| {
        json!({
            "seat":seat,"role":"implementor","runtime":"claude","family":"claude",
            "model":"test-fable","profile":"test-profile"
        })
    });
    bus.host_put(&serde_json::from_value(json!({
        "host":"test-host","seats":seats,"memcap_gb":32,"work_root_free_gb":100,"updated_at":utc_now_stamp()
    })).unwrap()).await.unwrap();
    // A fresh assign for w1 follows the predecessor's confirmed cleanup.
    let mut landed = Note::new(
        Seat::new("controller").unwrap(),
        Seat::broadcast(),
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
    bus.ended_put(&Seat::new("w1").unwrap(), &task, end)
        .await
        .unwrap();
    let responder = Responder {
        clock: None,
        bus: Bus::connect_with(&hub.url, parse_credential(&coord).unwrap())
            .await
            .unwrap(),
        settings: hgl_ai_gh::Settings::from_config(&cfg).unwrap(),
        task: task.clone(),
    };
    let plan = json!({
        "seat":"w1","priority":{"level":"priority","source":"fixture"},
        "items":[{"id":"A","instructions":"First"},{"id":"B","instructions":"Second"}]
    });
    let record = json!({
        "version":1,"task":task,"plan":plan,"responder":true,
        "completed":[{"binding":{"pr":41,"head":HEAD},"merge":MERGE,
                      "target_branch":"trunk","acknowledged_at":utc_now_stamp()}],
        "intent":{"item":"B","generation":1,"recipient":"w1","sender":"coord",
                  "start":"assign","message_id":"sequence-start/fixture/g1/B/w1",
                  "claimed_at":utc_now_stamp(),"hub_claim":true,"by":"coord","delivery":{"state":"claimed"}}
    });
    TransferFixture {
        hub,
        admin,
        console,
        bus,
        tree,
        fixture,
        responder,
        record,
    }
}

#[tokio::test]
async fn eligibility_ages_a_heartbeat_after_the_predecessor_read() {
    let mut f = transfer_fixture(false).await;
    let key = hgl_ai_gh::sequence::key(&f.responder.task);
    f.bus
        .state_create(&key, &f.record.to_string())
        .await
        .unwrap();
    f.bus.tree_del(&f.tree.key()).await.unwrap();
    let mut host = f.bus.hosts().await.unwrap().pop().unwrap();
    let at = hgl_ai_proto::parse_stamp("20261207T180000Z").unwrap();
    let clock = ScriptedClock::new(at.timestamp());
    f.responder.clock = Some(clock.clone());
    host.updated_at = utc_stamp(at);
    f.bus.host_put(&host).await.unwrap();
    clock.advance(hgl_ai_bus::HOSTS_TTL.as_secs() as i64);
    let stale = f.responder.pass(false).await;
    assert!(
        matches!(&stale, Outcome::Blocked { codes, .. } if codes == &["record_unavailable"]),
        "{stale:?}"
    );
    let fresh = f
        .responder
        .during(&f.fixture, "/pulls/41", async {
            clock.advance(1);
            host.updated_at =
                utc_stamp(chrono::DateTime::from_timestamp(clock.now_secs(), 0).unwrap());
            f.bus.host_put(&host).await.unwrap();
        })
        .await;
    assert!(matches!(fresh, Outcome::Queued { .. }), "{fresh:?}");
}

#[tokio::test]
async fn binding_fences_a_stalled_publisher_and_keeps_an_accepted_start() {
    for sent in [false, true] {
        let mut f = transfer_fixture(false).await;
        f.use_existing_tree();
        f.fixture.pull(42, NEXT, None);
        let key = hgl_ai_gh::sequence::key(&f.responder.task);
        f.bus
            .state_create(&key, &f.record.to_string())
            .await
            .unwrap();
        let pause = if sent {
            f.responder.bus.pause_write_fixture(&key, 1)
        } else {
            f.responder
                .bus
                .pause_write_fixture(&f.tree.seat.subject(), 0)
        };
        let mut publisher = Box::pin(f.responder.try_pass(false));
        tokio::select! {
            _ = pause.wait() => {}
            result = &mut publisher => panic!("publisher did not pause: {result:?}"),
        }
        let pending = f.bus.state_get(&key).await.unwrap().unwrap();
        let reservation: Value = serde_json::from_str(&pending.value).unwrap();
        assert_eq!(reservation["intent"]["delivery"]["state"], "publishing");
        let busy = f.bind(pending.revision).await;
        assert_eq!(busy.status.code(), Some(3), "{busy:?}");
        assert!(String::from_utf8_lossy(&busy.stderr).contains("coordinator under test"));

        // Displace the stalled lease without waiting for its TTL.
        let lease = key.replacen("sequence.", "sequence-start.", 1);
        let snapshot = f.bus.lock_snapshot(&lease).await.unwrap().unwrap();
        assert!(snapshot.release_unchanged().await.unwrap());
        let rev = revision(&f.bind(pending.revision).await);
        let saved = f.bus.state_get(&key).await.unwrap().unwrap();
        assert_eq!(saved.revision.to_string(), rev);
        let bound: Value = serde_json::from_str(&saved.value).unwrap();
        assert_eq!(bound["binding"]["pr"], 42);
        assert_eq!(bound["generation"], 1);
        if sent {
            assert_eq!(bound["intent"]["delivery"]["state"], "queued");
        } else {
            assert!(bound["intent"].is_null());
        }
        let (_, late) = tokio::join!(pause.wait(), publisher);
        assert!(matches!(
            *late.unwrap_err(),
            hgl_ai_gh::Error::Bus(BusError::LeaseLost { .. })
        ));
        let notes = inbox(&f.bus, "w2").await;
        assert_eq!(notes.len(), usize::from(sent));
        if sent {
            assert_eq!(bound["intent"]["delivery"]["seq"], notes[0].seq);
        }
    }
}

#[tokio::test]
async fn adopting_a_successor_closes_a_legacy_bound_items_reservation() {
    let mut f = transfer_fixture(false).await;
    let key = hgl_ai_gh::sequence::key(&f.responder.task);
    let position = f.bus.reserve_note_position().await.unwrap();
    f.record["plan"]["seat"] = json!("w2");
    f.record["plan"]["items"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"C","instructions":"Third"}));
    f.record["binding"] = json!({"pr":42,"head":NEXT});
    f.record["intent"]["delivery"] = json!({
        "state":"publishing", "after":position.after, "stream_created":position.stream_created
    });
    f.fixture.pull(42, NEXT, Some(NEXT_MERGE));
    f.fixture.pull(43, LAST, None);
    f.bus
        .append_line(
            "landed.log",
            &format!("20261207T180000Z alpha #42 {NEXT_MERGE}"),
        )
        .await
        .unwrap();
    let rev = f
        .bus
        .state_create(&key, &f.record.to_string())
        .await
        .unwrap();
    ok(&run(
        &f.hub,
        &f.hub.dir.0.join("hub.token"),
        &[
            "--json",
            "sequence",
            "bind",
            "alpha",
            "7",
            "C",
            "43",
            LAST,
            "--if-revision",
            &rev.to_string(),
        ],
    )
    .await);
    assert!(f.bus.notes_tail().await.unwrap().1 > position.after);
    let saved: Value =
        serde_json::from_str(&f.bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(saved["completed"][1]["binding"]["pr"], 42);
    assert_eq!(saved["binding"]["pr"], 43);
    assert!(saved["intent"].is_null());
}

#[tokio::test]
async fn publication_gates_after_reservation_preserve_one_recoverable_start() {
    let f = transfer_fixture(false).await;
    let key = hgl_ai_gh::sequence::key(&f.responder.task);
    f.bus
        .state_create(&key, &f.record.to_string())
        .await
        .unwrap();
    f.bus.tree_del(&f.tree.key()).await.unwrap();
    let hold = r#"{"next":2,"holds":[{"id":1,"reason":"maintenance","by":"controller","at":"20261207T175939Z"}]}"#;
    for (gate, value, clear, code) in [
        ("dispatch.hold", hold, "{}", "dispatch_hold"),
        ("mode", "drain", "normal", "drain"),
    ] {
        // Stop immediately before the durable Publishing CAS, after the initial checks.
        let pause = f.responder.bus.pause_write_fixture(&key, 0);
        let mut publisher = Box::pin(f.responder.pass(false));
        tokio::select! {
            _ = pause.wait() => {}
            result = &mut publisher => panic!("missing Publishing CAS: {result:?}"),
        }
        f.bus.state_put(gate, value).await.unwrap();
        let (_, blocked) = tokio::join!(pause.wait(), publisher);
        assert!(
            matches!(&blocked, Outcome::Blocked {codes, ..} if codes == &[code]),
            "{blocked:?}"
        );
        let saved = f.bus.state_get(&key).await.unwrap().unwrap();
        let saved: Value = serde_json::from_str(&saved.value).unwrap();
        assert_eq!(saved["intent"]["delivery"]["state"], "publishing");
        assert_eq!(
            saved["intent"]["message_id"],
            f.record["intent"]["message_id"]
        );
        assert!(
            inbox(&f.bus, "w1")
                .await
                .iter()
                .all(|n| n.note.kind != Kind::Assign)
        );
        f.bus.state_put(gate, clear).await.unwrap();
    }
    let Outcome::Queued { seq, .. } = f.responder.pass(false).await else {
        panic!("the unblocked reservation should recover")
    };
    let _ = f.responder.pass(false).await;
    let notes = inbox(&f.bus, "w1").await;
    assert_eq!(
        notes
            .iter()
            .filter(|n| n.note.kind == Kind::Assign)
            .map(|n| n.seq)
            .collect::<Vec<_>>(),
        [seq]
    );
}

impl TransferFixture {
    fn use_existing_tree(&mut self) {
        self.record["plan"]["seat"] = json!("w2");
        self.record["intent"]["recipient"] = json!("w2");
        self.record["intent"]["message_id"] = json!("sequence-start/fixture/g1/B/w2");
        self.record["intent"]["start"] = json!("note");
    }

    async fn bind(&self, revision: u64) -> Output {
        run(
            &self.hub,
            &self.hub.dir.0.join("hub.token"),
            &[
                "--json",
                "sequence",
                "bind",
                "alpha",
                "7",
                "B",
                "42",
                NEXT,
                "--if-revision",
                &revision.to_string(),
            ],
        )
        .await
    }

    // Capture the actual reservation between broker acceptance and the queued CAS.
    async fn publish(&self) -> (String, u64) {
        let key = hgl_ai_gh::sequence::key(&self.responder.task);
        self.bus
            .state_create(&key, &self.record.to_string())
            .await
            .unwrap();
        // The destination acquires the tree only after the original publication.
        self.bus.tree_del(&self.tree.key()).await.unwrap();
        let pause = self.responder.bus.pause_write_fixture(&key, 1);
        let mut publisher = Box::pin(self.responder.pass(false));
        tokio::select! {
            _ = pause.wait() => {}
            result = &mut publisher => panic!("missing queued CAS: {result:?}"),
        }
        let pending = self.bus.state_get(&key).await.unwrap().unwrap();
        let (_, result) = tokio::join!(pause.wait(), publisher);
        self.bus.tree_put(&self.tree).await.unwrap();
        let Outcome::Queued { seq, .. } = result else {
            panic!("expected a queued start")
        };
        let saved: Value = serde_json::from_str(&pending.value).unwrap();
        let reservation = &saved["intent"]["delivery"];
        assert_eq!(reservation["state"], "publishing");
        assert_eq!(reservation["after"], seq - 1);
        assert_eq!(
            reservation["stream_created"],
            self.bus.notes_tail().await.unwrap().0
        );
        (pending.value, seq)
    }

    async fn retry(&self, revision: u64) {
        ok(&run(
            &self.hub,
            &self.hub.dir.0.join("hub.token"),
            &[
                "--json",
                "sequence",
                "responder",
                "alpha",
                "7",
                "on",
                "--if-revision",
                &revision.to_string(),
            ],
        )
        .await);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_legacy_reservation_recovers_a_retained_start_by_id() {
    let f = transfer_fixture(false).await;
    let key = hgl_ai_gh::sequence::key(&f.responder.task);
    let (pending, seq) = f.publish().await;
    let mut legacy: Value = serde_json::from_str(&pending).unwrap();
    legacy["intent"]["delivery"]
        .as_object_mut()
        .unwrap()
        .remove("stream_created");
    f.bus.state_put(&key, &legacy.to_string()).await.unwrap();
    assert_eq!(
        f.responder.pass(false).await,
        Outcome::Queued {
            item: "B".into(),
            seq
        }
    );
    assert_eq!(inbox(&f.bus, "w1").await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ordinary_assignment_in_the_exact_slot_does_not_admit_the_start() {
    let f = transfer_fixture(false).await;
    let key = hgl_ai_gh::sequence::key(&f.responder.task);
    let position = f.bus.reserve_note_position().await.unwrap();
    let mut record = f.record.clone();
    record["intent"]["delivery"] = json!({
        "state":"publishing", "after":position.after, "stream_created":position.stream_created
    });
    f.bus.state_create(&key, &record.to_string()).await.unwrap();
    let mut tree = f.tree.clone();
    tree.seat = Seat::new("w1").unwrap();
    let mut ordinary = Note::new(
        Seat::new("controller").unwrap(),
        tree.seat.clone(),
        Kind::Assign,
        "Take alpha#7",
    );
    ordinary.repo = Some(tree.task.repo.clone());
    ordinary.issue = tree.task.issue;
    let seq = f.bus.send(&ordinary).await.unwrap().seq;
    assert_eq!(seq, position.after + 1);
    tree.seq = Some(seq);
    tree.handoff_seq = Some(seq);
    tree.assign_done_seq = Some(seq);
    f.bus.tree_del(&f.tree.key()).await.unwrap();
    f.bus.tree_put(&tree).await.unwrap();
    nats_for(&f.hub, &f.admin)
        .await
        .get_stream(STREAM_NOTES)
        .await
        .unwrap()
        .delete_message(seq)
        .await
        .unwrap();
    assert!(matches!(f.responder.pass(false).await,
        Outcome::Blocked { ref codes, .. } if codes == &["delivery_ambiguous"]));
    let blocked = f.bus.state_get(&key).await.unwrap().unwrap();
    f.retry(blocked.revision).await;
    assert!(matches!(f.responder.pass(false).await, Outcome::Queued { seq: new, .. } if new > seq));
    let notes = inbox(&f.bus, "w1").await;
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].note.kind, Kind::Note);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_reservation_checks_exact_admission_before_retry() {
    let f = transfer_fixture(false).await;
    let key = hgl_ai_gh::sequence::key(&f.responder.task);
    let (pending, seq) = f.publish().await;
    let stream = nats_for(&f.hub, &f.admin)
        .await
        .get_stream(STREAM_NOTES)
        .await
        .unwrap();
    stream.delete_message(seq).await.unwrap();
    f.bus.state_put(&key, &pending).await.unwrap();
    f.bus.tree_del(&f.tree.key()).await.unwrap();
    let mut tree = f.tree.clone();
    tree.seat = Seat::new("w1").unwrap();
    tree.handoff_seq = Some(seq + 1);
    f.bus.tree_put(&tree).await.unwrap();
    assert!(matches!(f.responder.pass(false).await,
        Outcome::Blocked { ref codes, .. } if codes == &["delivery_ambiguous"]));
    let blocked = f.bus.state_get(&key).await.unwrap().unwrap();
    let saved: Value = serde_json::from_str(&blocked.value).unwrap();
    assert_eq!(saved["intent"]["delivery"]["seq"], seq);

    // Even a start for a different generation can reuse this sequence.
    tree.sequence_start = Some(Box::new(hgl_ai_proto::SequenceAdmission {
        seq,
        message_id: "sequence-start/fixture/g2/B/w1".into(),
        ordinal: 1,
    }));
    f.bus.tree_put(&tree).await.unwrap();
    assert!(matches!(f.responder.pass(false).await,
        Outcome::Blocked { ref codes, .. } if codes == &["delivery_ambiguous"]));

    // A report read the reused tree before the new admission. Its
    // previous HGL_NOTES stream had already passed this sequence.
    let mut delayed = tree.clone();
    delayed.sequence_start.as_mut().unwrap().seq = seq + 10;
    tree.sequence_start = Some(Box::new(hgl_ai_proto::SequenceAdmission {
        seq,
        message_id: saved["intent"]["message_id"].as_str().unwrap().into(),
        ordinal: 2,
    }));
    f.bus.tree_put(&tree).await.unwrap();
    for report in [&delayed, &tree] {
        let merged = f.bus.tree_merge(report).await.unwrap();
        assert_eq!(merged.sequence_start, tree.sequence_start);
    }
    f.retry(blocked.revision).await;
    assert_eq!(
        f.responder.pass(false).await,
        Outcome::Admitted {
            item: "B".into(),
            seq
        }
    );
    assert!(inbox(&f.bus, "w1").await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_successor_pr_preempts_queue_expiry_and_explicit_retry() {
    let f = transfer_fixture(false).await;
    let key = hgl_ai_gh::sequence::key(&f.responder.task);
    let (_, seq) = f.publish().await;
    let queued = f.bus.state_get(&key).await.unwrap().unwrap();
    nats_for(&f.hub, &f.admin)
        .await
        .get_stream(STREAM_NOTES)
        .await
        .unwrap()
        .delete_message(seq)
        .await
        .unwrap();
    f.bus.tree_del(&f.tree.key()).await.unwrap();
    let mut tree = f.tree.clone();
    tree.seat = Seat::new("w1").unwrap();
    f.bus.tree_put(&tree).await.unwrap();
    assert!(matches!(
        f.responder.pass(false).await,
        Outcome::Blocked { .. }
    ));
    let blocked = f.bus.state_get(&key).await.unwrap().unwrap();
    f.fixture.pull(42, NEXT, None);
    f.fixture.labels.lock().unwrap().insert(42, json!([]));
    // A manual bind preserves the broker acknowledgement even after expiry.
    ok(&f.bind(blocked.revision).await);
    let bound: Value =
        serde_json::from_str(&f.bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(bound["binding"]["pr"], 42);
    assert_eq!(bound["intent"]["delivery"]["state"], "queued");
    assert_eq!(bound["intent"]["delivery"]["seq"], seq);

    f.bus
        .state_put("prs", "# taskpr\talpha\t7\t42\n")
        .await
        .unwrap();
    for retry in [false, true] {
        if retry {
            let rev = f.bus.state_put(&key, &blocked.value).await.unwrap();
            f.retry(rev).await;
        } else {
            f.bus.state_put(&key, &queued.value).await.unwrap();
        }
        assert_eq!(
            f.responder.pass(false).await,
            Outcome::Waiting {
                phase: Phase::Waiting
            }
        );
        let saved: Value =
            serde_json::from_str(&f.bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
        assert_eq!(saved["binding"]["pr"], 42);
        assert_eq!(saved["intent"]["delivery"]["state"], "admitted");
        assert!(inbox(&f.bus, "w1").await.is_empty());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_watermarks_cannot_admit_an_unread_start_on_a_recreated_stream() {
    let mut f = transfer_fixture(false).await;
    let js = nats_for(&f.hub, &f.admin).await;
    let key = hgl_ai_gh::sequence::key(&f.responder.task);
    let mut old = Note::new(
        Seat::new("controller").unwrap(),
        f.tree.seat.clone(),
        Kind::Assign,
        "Take alpha#7",
    );
    old.repo = Some(f.tree.task.repo.clone());
    old.issue = f.tree.task.issue;
    f.tree.seq = Some(f.bus.send(&old).await.unwrap().seq);
    let through = f.bus.send_with_id(&old, "later-handoff").await.unwrap().seq;
    f.tree.handoff_seq = Some(through);
    f.bus.tree_put(&f.tree).await.unwrap();
    let mut host = f.bus.hosts().await.unwrap().pop().unwrap();
    let seat = host
        .seats
        .iter_mut()
        .find(|s| s.seat == f.tree.seat)
        .unwrap();
    seat.turn = Some(
        serde_json::from_value(json!({
            "task": f.tree.task, "through": through, "started_at": "20261207T180000Z"
        }))
        .unwrap(),
    );

    js.delete_stream(STREAM_NOTES).await.unwrap();
    f.bus.provision().await.unwrap();
    f.use_existing_tree();
    f.bus
        .state_create(&key, &f.record.to_string())
        .await
        .unwrap();
    let queued = f.responder.pass(false).await;
    let Outcome::Queued { seq, .. } = queued else {
        panic!("{queued:?}")
    };
    assert_eq!(f.tree.seq, Some(seq));
    assert!(through > seq);
    assert_eq!(f.responder.pass(false).await, queued, "reused tree");

    // Deliver the old heartbeat after publication, with no tree evidence.
    f.bus.tree_del(&f.tree.key()).await.unwrap();
    f.bus.host_put(&host).await.unwrap();
    assert_eq!(f.responder.pass(false).await, queued, "delayed turn");
    js.get_stream(STREAM_NOTES)
        .await
        .unwrap()
        .delete_message(seq)
        .await
        .unwrap();
    assert!(matches!(f.responder.pass(false).await,
        Outcome::Blocked { ref codes, .. } if codes == &["delivery_ambiguous"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recreated_stream_cannot_disprove_a_previous_send() {
    let f = transfer_fixture(false).await;
    let key = hgl_ai_gh::sequence::key(&f.responder.task);
    let js = nats_for(&f.hub, &f.admin).await;
    let unrelated = || async {
        js.publish("hgl.notes._fence", Default::default())
            .await
            .unwrap()
            .await
            .unwrap()
            .sequence
    };
    unrelated().await;
    let (pending, seq) = f.publish().await;
    let queued = f.bus.state_get(&key).await.unwrap().unwrap();
    js.delete_stream(STREAM_NOTES).await.unwrap();
    f.bus.provision().await.unwrap();
    // First the new tail is lower, then another message occupies the old slot.
    for reused in [false, true] {
        if reused {
            while f.bus.notes_tail().await.unwrap().1 < seq {
                unrelated().await;
            }
        }
        f.bus.state_put(&key, &pending).await.unwrap();
        assert!(matches!(f.responder.pass(false).await,
            Outcome::Blocked { ref codes, .. } if codes == &["delivery_ambiguous"]));
        assert!(inbox(&f.bus, "w1").await.is_empty());
        assert!(inbox(&f.bus, "w2").await.is_empty());
    }

    // A previous broker acknowledgement cannot make a replacement
    // stream's tree or turn watermark evidence of this delivery.
    let mut tree = f.tree.clone();
    tree.seat = Seat::new("w1").unwrap();
    tree.handoff_seq = Some(seq);
    f.bus.tree_put(&tree).await.unwrap();
    f.bus.state_put(&key, &queued.value).await.unwrap();
    assert!(matches!(f.responder.pass(false).await,
        Outcome::Blocked { ref codes, .. } if codes == &["delivery_ambiguous"]));
    f.bus.tree_del(&tree.key()).await.unwrap();
    let mut host = f.bus.hosts().await.unwrap().pop().unwrap();
    let seat = host.seats.iter_mut().find(|s| s.seat == tree.seat).unwrap();
    seat.turn = Some(
        serde_json::from_value(json!({
            "task": tree.task, "through": seq + 1, "started_at": "20261207T180000Z"
        }))
        .unwrap(),
    );
    f.bus.host_put(&host).await.unwrap();
    assert!(matches!(f.responder.pass(false).await,
        Outcome::Blocked { ref codes, .. } if codes == &["delivery_ambiguous"]));
}

async fn transfer(accounts: bool, responder_first: bool, recreate: bool) {
    let TransferFixture {
        hub,
        admin,
        console,
        bus,
        responder,
        record,
        tree,
        ..
    } = transfer_fixture(accounts).await;
    let task = responder.task.clone();
    let key = hgl_ai_gh::sequence::key(&task);
    let mut plan = record["plan"].clone();
    plan["seat"] = json!("w2");
    let file = hub.dir.0.join("plan.json");
    std::fs::write(&file, plan.to_string()).unwrap();
    let cred = hub.dir.0.join("hub.token");
    let register = |revision: u64| {
        let (hub, cred, file) = (&hub, &cred, &file);
        async move {
            run(
                hub,
                cred,
                &[
                    "--json",
                    "sequence",
                    "register",
                    "alpha",
                    "7",
                    "--plan",
                    file.to_str().unwrap(),
                    "--if-revision",
                    &revision.to_string(),
                ],
            )
            .await
        }
    };
    // A legacy clock 24 hours fast can make an expired note look 13d 1h old.
    let mut expired = record.clone();
    expired["intent"]
        .as_object_mut()
        .unwrap()
        .remove("hub_claim");
    expired["intent"]["claimed_at"] = json!(utc_stamp(
        chrono::Utc::now() - chrono::Duration::hours(13 * 24 + 1)
    ));
    let expired_rev = bus.state_create(&key, &expired.to_string()).await.unwrap();
    ok(&register(expired_rev).await);
    let saved: Value =
        serde_json::from_str(&bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(saved["intent"]["delivery"]["state"], "ambiguous");
    assert_eq!(saved["intent"]["recipient"], "w1");

    // Pause the editor after refresh, just before committing its absence decision.
    let rev = bus.state_put(&key, &record.to_string()).await.unwrap();
    let console = Bus::connect_with(&hub.url, parse_credential(&console).unwrap())
        .await
        .unwrap();
    let forge = ForgejoForge::from_resolved(
        responder.settings.resolved_repo("alpha"),
        responder.settings.role_credential_for("alpha"),
    )
    .unwrap();
    let editor = TaskSequence {
        bus: &console,
        forge: &forge,
        task: &task,
        full_repo: "example/alpha",
        target_branch: "trunk",
        branch_prefix: "codex/",
    };
    let edit_pause = console.pause_write_fixture(&key, 0);
    let mut stale_edit = Box::pin(editor.register(rev, serde_json::from_value(plan).unwrap()));
    tokio::select! {
        _ = edit_pause.wait() => {}
        result = &mut stale_edit => panic!("editor did not pause: {result:?}"),
    }
    let lease = key.replacen("sequence.", "sequence-start.", 1);
    let expire = || async {
        let snapshot = bus.lock_snapshot(&lease).await.unwrap().unwrap();
        assert!(snapshot.release_unchanged().await.unwrap());
    };
    expire().await;

    // Either stop after publishing but before the queued CAS (unknown outcome),
    // or between the publisher's last lease refresh and the actual send.
    let publish_pause = if responder_first {
        responder.bus.pause_write_fixture(&key, 1)
    } else {
        responder
            .bus
            .pause_write_fixture(&Seat::new("w1").unwrap().subject(), 0)
    };
    // The editor observed w2, but its lease expired. Restore the pre-transfer
    // state for the w1 publisher, then return the tree to w2 for the retry.
    bus.tree_del(&tree.key()).await.unwrap();
    let mut publisher = Box::pin(responder.try_pass(false));
    tokio::select! {
        _ = publish_pause.wait() => {}
        result = &mut publisher => panic!("publisher did not pause: {result:?}"),
    }
    bus.tree_put(&tree).await.unwrap();
    let (_, edited) = tokio::join!(edit_pause.wait(), stale_edit);
    assert!(matches!(
        edited,
        Err(hgl_ai_gh::Error::Bus(BusError::Conflict { .. }))
    ));
    let pending = bus.state_get(&key).await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&pending.value).unwrap()["intent"]["delivery"]["state"],
        "publishing"
    );
    let busy = register(pending.revision).await;
    assert_eq!(busy.status.code(), Some(3), "{busy:?}");
    assert!(String::from_utf8_lossy(&busy.stderr).contains("coordinator under test"));
    expire().await;
    ok(&register(pending.revision).await);
    if recreate {
        // Deliver the replacement, then reuse the paused publisher's exact
        // expected tail on a fresh stream before letting its request reach NATS.
        assert!(matches!(
            responder.pass(false).await,
            Outcome::Queued { .. }
        ));
        assert!(inbox(&bus, "w1").await.is_empty());
        assert_eq!(inbox(&bus, "w2").await.len(), 1);
        let after =
            serde_json::from_str::<Value>(&pending.value).unwrap()["intent"]["delivery"]["after"]
                .as_u64()
                .unwrap();
        let js = nats_for(&hub, &admin).await;
        js.delete_stream(STREAM_NOTES).await.unwrap();
        bus.provision().await.unwrap();
        for _ in 0..after {
            bus.reserve_note_position().await.unwrap();
        }
        assert_eq!(bus.notes_tail().await.unwrap().1, after);
    }
    let (_, published) = tokio::join!(publish_pause.wait(), publisher);
    let error = published.unwrap_err();
    assert!(
        matches!(*error, hgl_ai_gh::Error::Bus(BusError::LeaseLost { .. })),
        "{error:?}"
    );
    if recreate {
        assert!(
            inbox(&bus, "w1").await.is_empty(),
            "stale send crossed stream recreation"
        );
        return;
    }
    let queued = responder.pass(false).await;
    assert_eq!(responder.pass(false).await, queued);
    let old = inbox(&bus, "w1").await;
    let new = inbox(&bus, "w2").await;
    assert_eq!(
        (old.len(), new.len()),
        if responder_first { (1, 0) } else { (0, 1) }
    );
    let start = old.first().or_else(|| new.first()).unwrap();
    assert_eq!(
        queued,
        Outcome::Queued {
            item: "B".into(),
            seq: start.seq
        }
    );
    let saved: Value =
        serde_json::from_str(&bus.state_get(&key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(saved["plan"]["seat"], "w2");
    assert_eq!(saved["generation"], 2);
    assert_eq!(
        saved["intent"]["generation"],
        if responder_first { 1 } else { 2 }
    );
    assert_eq!(
        saved["intent"]["message_id"] == record["intent"]["message_id"],
        responder_first
    );
    assert_eq!(
        saved["intent"]["recipient"],
        if responder_first { "w1" } else { "w2" }
    );
    assert_eq!(
        saved["intent"]["message_id"].as_str(),
        start.msg_id.as_deref()
    );
    assert_eq!(saved["intent"]["delivery"]["seq"], start.seq);
    if responder_first {
        // Simulate retention passing while the original seat is offline.
        nats_for(&hub, &admin)
            .await
            .get_stream(STREAM_NOTES)
            .await
            .unwrap()
            .delete_message(start.seq)
            .await
            .unwrap();
        assert!(matches!(responder.pass(false).await,
            Outcome::Blocked { ref codes, .. } if codes == &["delivery_ambiguous"]));
        assert!(inbox(&bus, "w2").await.is_empty());
        let blocked = bus.state_get(&key).await.unwrap().unwrap();
        let retry_pause = console.pause_write_fixture(&key, 0);
        let mut stale_retry = Box::pin(editor.switch(blocked.revision, true));
        tokio::select! {
            _ = retry_pause.wait() => {}
            result = &mut stale_retry => panic!("retry did not pause: {result:?}"),
        }
        expire().await;
        editor.switch(blocked.revision, true).await.unwrap();
        let retry = responder.pass(false).await;
        let (_, retried) = tokio::join!(retry_pause.wait(), stale_retry);
        assert!(matches!(
            retried,
            Err(hgl_ai_gh::Error::Bus(BusError::Conflict { .. }))
        ));
        assert_eq!(responder.pass(false).await, retry);
        let new = inbox(&bus, "w2").await;
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].note.kind, Kind::Note);
        assert_ne!(new[0].msg_id, start.msg_id);
        assert_eq!(
            retry,
            Outcome::Queued {
                item: "B".into(),
                seq: new[0].seq
            }
        );
    } else {
        assert_eq!(start.note.kind, Kind::Note);
        assert_eq!(start.note.task(), Some(task));
    }
}

#[tokio::test]
async fn capacity_change_fences_a_sequence_assignment_after_the_publishing_cas() {
    let f = transfer_fixture(false).await;
    let key = hgl_ai_gh::sequence::key(&f.responder.task);
    f.bus
        .state_create(&key, &f.record.to_string())
        .await
        .unwrap();
    f.bus.tree_del(&f.tree.key()).await.unwrap();
    let pause = f
        .responder
        .bus
        .pause_write_fixture(&Seat::new("w1").unwrap().subject(), 0);
    let mut publisher = Box::pin(f.responder.try_pass(false));
    tokio::select! {
        _ = pause.wait() => {}
        result = &mut publisher => panic!("publisher did not pause: {result:?}"),
    }
    let pending = f.bus.state_get(&key).await.unwrap().unwrap();
    let saved: Value = serde_json::from_str(&pending.value).unwrap();
    assert_eq!(saved["intent"]["delivery"]["state"], "publishing");
    let caps = f.bus.state_get("caps").await.unwrap().unwrap();
    let mut value: Value = serde_json::from_str(&caps.value).unwrap();
    value["feature_intake"] = json!(false);
    f.bus
        .state_update("caps", &value.to_string(), caps.revision)
        .await
        .unwrap();
    let (_, result) = tokio::join!(pause.wait(), publisher);
    // The responder retries the broker conflict and reads the new pause.
    assert!(
        matches!(&result, Ok(Outcome::Blocked { codes, .. }) if codes == &["dispatch_capacity"]),
        "{result:?}"
    );
    assert!(
        inbox(&f.bus, "w1")
            .await
            .iter()
            .all(|n| n.note.kind != Kind::Assign)
    );
    f.bus.state_put("caps", &caps.value).await.unwrap();
    assert!(matches!(
        f.responder.pass(false).await,
        Outcome::Queued { .. }
    ));
}
