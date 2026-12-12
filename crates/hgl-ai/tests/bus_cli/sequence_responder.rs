//! hgl-ai#1466: the coordinator responder against live JetStream and a scripted Forgejo.

use hgl_ai_bus::{BusError, StreamNote};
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
    async fn pass(&self, manual: bool) -> Outcome {
        self.try_pass(manual).await.unwrap()
    }

    async fn try_pass(&self, manual: bool) -> Result<Outcome, Box<hgl_ai_gh::Error>> {
        let resolved = self.settings.resolved_repo("alpha");
        let full_repo = resolved.full_name();
        let forge =
            ForgejoForge::from_resolved(resolved, self.settings.role_credential_for("alpha"))
                .unwrap();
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
    let cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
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
    bus.state_put(
        "dispatch.hold",
        r#"{"next":2,"holds":[{"id":1,"reason":"maintenance","by":"controller","at":"20261207T175939Z"}]}"#,
    )
    .await
    .unwrap();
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
    assert_eq!(responder.pass(false).await, queued);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transfer_keeps_one_start_across_both_inboxes() {
    for accounts in [false, true] {
        for responder_first in [false, true] {
            tokio::time::timeout(
                Duration::from_secs(90),
                Box::pin(transfer(accounts, responder_first)),
            )
            .await
            .unwrap();
        }
    }
}

async fn transfer(accounts: bool, responder_first: bool) {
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
    configure_forge(&hub, &serve(fixture.clone()).await);
    let cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    let responder = Responder {
        bus: Bus::connect_with(&hub.url, parse_credential(&coord).unwrap())
            .await
            .unwrap(),
        settings: hgl_ai_gh::Settings::from_config(&cfg).unwrap(),
        task: task.clone(),
    };
    let key = hgl_ai_gh::sequence::key(&task);
    let mut plan = json!({
        "seat":"w1","priority":{"level":"priority","source":"fixture"},
        "items":[{"id":"A","instructions":"First"},{"id":"B","instructions":"Second"}]
    });
    let record = json!({
        "version":1,"task":task,"plan":plan,"responder":true,
        "completed":[{"binding":{"pr":41,"head":HEAD},"merge":MERGE,
                      "target_branch":"trunk","acknowledged_at":utc_now_stamp()}],
        "intent":{"item":"B","generation":1,"recipient":"w1","sender":"coord",
                  "start":"assign","message_id":"sequence-start/fixture/g1/B/w1",
                  "claimed_at":utc_now_stamp(),"by":"coord","delivery":{"state":"claimed"}}
    });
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
    // An absence near retention is unsafe even if the caller's clock is behind.
    let mut expired = record.clone();
    expired["intent"]["claimed_at"] = json!(utc_stamp(
        chrono::Utc::now() - chrono::Duration::hours(14 * 24 - 1)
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
    let mut publisher = Box::pin(responder.try_pass(false));
    tokio::select! {
        _ = publish_pause.wait() => {}
        result = &mut publisher => panic!("publisher did not pause: {result:?}"),
    }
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
    let (_, published) = tokio::join!(publish_pause.wait(), publisher);
    let error = published.unwrap_err();
    assert!(
        matches!(*error, hgl_ai_gh::Error::Bus(BusError::LeaseLost { .. })),
        "{error:?}"
    );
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
