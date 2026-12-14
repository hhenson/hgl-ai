//! BUILD-16 (hgl-ai#775), with the installed role grants: a lane with a seat's credential
//! does not start and doctor's probe names it; a `builder` user serves an ordinary job.

use std::path::Path;
use std::sync::Arc;

use hgl_ai_build::service::{self, ServiceError, Settings};
use hgl_ai_build::store;
use hgl_ai_install::{BusHub, Hub as _};
use hgl_ai_proto::build::{BUILD_VERSION, BuildJob, BuildStatus, reply_seat};

use super::*;

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// An origin with one commit; its head.
fn origin(root: &Path) -> String {
    let bare = root.join("origin.git");
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--quiet", "--bare", "-b", "main"]);
    git(root, &["clone", "--quiet", bare.to_str().unwrap(), "seed"]);
    let seed = root.join("seed");
    git(&seed, &["checkout", "--quiet", "-b", "main"]);
    std::fs::write(seed.join("f.txt"), "one\n").unwrap();
    git(&seed, &["add", "f.txt"]);
    git(&seed, &["commit", "--quiet", "-m", "c0"]);
    git(&seed, &["push", "--quiet", "origin", "main"]);
    git(&seed, &["rev-parse", "HEAD"])
}

fn settings(origin: String, verdict_write_denial: Option<String>) -> Settings {
    Settings {
        author: hgl_ai_config::install::InstallProfile::legacy()
            .builder_git
            .clone(),
        clone_url: Arc::new(move |_| origin.clone()),
        toolchains: vec!["git".into()],
        heartbeat: Duration::from_millis(300),
        verdict_write_denial,
        pr_ended: None,
        wait_for_outgoing: false,
        handover_timeout: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lane_serves_only_as_a_builder_user() {
    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            return;
        };
        let admin = hub.bus("hub-admin").await;
        admin.provision().await.unwrap();
        let tmp = tempfile::Builder::new().prefix("hbr").tempdir().unwrap();
        let root = tmp.path();
        let head = origin(root);
        let url = root.join("origin.git").display().to_string();
        store::recipe_put(
            &admin,
            "repo = \"demo\"\n[[step]]\nname = \"check\"\nrun = \"test -f f.txt\"\nmemcap_gb = 1\ntime = \"2m\"\n",
            None,
        )
        .await
        .unwrap();
        let mut cfg = hgl_ai_config::Config::new("lab1");
        cfg.hub.url = hub.url.clone();
        cfg.paths.work_root = root.join("work").display().to_string();
        cfg.paths.data_dir = root.join("data").display().to_string();
        cfg.builder.toolchains = vec!["git".into()];
        // The rig builds no Rust: a macOS session lane seeds no toolchain (hgl-ai#778).
        cfg.builder.rust = false;

        // A seat's credential: doctor's probe names the refused grant, and no lane
        // starts nor takes the label.
        let refused = BusHub
            .builder_role(&cfg, hub.creds["build-1"].clone())
            .await
            .unwrap()
            .expect("a seat may not write verdicts");
        assert!(refused.contains("HGL_VERDICTS"), "{refused}");
        assert_eq!(
            BusHub
                .builder_role(&cfg, hub.creds["lab1-builder"].clone())
                .await
                .unwrap(),
            None
        );
        let seat = hub.bus("build-1").await;
        let denial = store::verdict_write_denial(&seat, "lab1").await.unwrap();
        assert!(denial.is_some());
        let lanes = service::lanes(&cfg, service::ssh_program()).unwrap();
        let (_stop, rx) = tokio::sync::watch::channel(false);
        let ended = tokio::time::timeout(
            Duration::from_secs(60),
            service::serve(Arc::new(seat), lanes, settings(url.clone(), denial), rx),
        )
        .await
        .expect("the service ends");
        assert!(
            matches!(ended, Err(ServiceError::NoBuilderRole(_))),
            "{ended:?}"
        );
        assert!(admin.lock_get("builder.lab1").await.unwrap().is_none());

        // A `builder` user serves an ordinary job.
        let builder = hub.bus("lab1-builder").await;
        let denial = store::verdict_write_denial(&builder, "lab1").await.unwrap();
        assert_eq!(denial, None);
        let lanes = service::lanes(&cfg, service::ssh_program()).unwrap();
        let (stop, rx) = tokio::sync::watch::channel(false);
        let svc = tokio::spawn(service::serve(
            Arc::new(builder),
            lanes,
            settings(url, denial),
            rx,
        ));
        let id = "20261206-120000-aaaaaa";
        let job = BuildJob {
            measurement: false,
            worktree_trigger: None,
            at_ready: false,
            train_base: Vec::new(),
            v: BUILD_VERSION,
            id: id.into(),
            repo: "demo".into(),
            head: head.clone(),
            base: None,
            issue: 0,
            steps: None,
            recipe_rev: None,
            keep_going: false,
            cold: false,
            worktree: false,
            source: None,
            verdict: None,
            full: false,
            reply_to: reply_seat(id).unwrap(),
            notify: None,
            requester: "build-1".into(),
        };
        let mut n = Note::new(
            Seat::new("build-1").unwrap(),
            Seat::new("builder-lab1").unwrap(),
            Kind::Build,
            serde_json::to_string(&job).unwrap(),
        );
        n.repo = Some(job.repo.clone());
        n.head = Some(head);
        hub.bus("build-1").await.send(&n).await.unwrap();
        let receipt = admin
            .reply_wait(&reply_seat(id).unwrap(), Duration::from_secs(120))
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("no receipt for {id}: the lane is stuck"));
        let s = store::parse_receipt(&receipt, id).unwrap();
        assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(60), svc)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

/// B2b submission never writes the queued run: a seat with HGL_BUILD read-only can send.
#[tokio::test]
async fn request_send_succeeds_without_a_seat_run_write_grant() {
    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| {
            let start = conf.find("SEAT_PUBLISH =").unwrap();
            let end = start + conf[start..].find('\n').unwrap();
            let line = conf[start..end]
                .replace("\"JS.HUB.API.$KV.HGL_BUILD.run.>\", ", "")
                .replace("\"$KV.HGL_BUILD.run.>\", ", "");
            assert_ne!(line, &conf[start..end]);
            format!("{}{line}{}", &conf[..start], &conf[end..])
        }) else {
            return;
        };
        let admin = hub.bus("hub-admin").await;
        admin.provision().await.unwrap();
        let seat = hub.bus("build-1").await;
        assert!(
            seat.build_put("run.20261207-120000-aaaaaa", b"no")
                .await
                .is_err()
        );
        let builder: hgl_ai_proto::build::BuilderRecord =
            serde_json::from_value(serde_json::json!({
                "label": "lab1", "inbox": "builder-lab1", "platform": "linux",
                "executor": "local", "reachable": true, "state": "active",
                "slots": 1, "busy": 0, "updated_at": "",
            }))
            .unwrap();
        let id = "20261207-120000-aaaaaa";
        let job = BuildJob {
            measurement: false,
            worktree_trigger: None,
            at_ready: false,
            train_base: Vec::new(),
            v: BUILD_VERSION,
            id: id.into(),
            repo: "demo".into(),
            head: "1".repeat(40),
            base: None,
            issue: 0,
            steps: None,
            recipe_rev: None,
            keep_going: false,
            cold: false,
            worktree: false,
            source: None,
            verdict: None,
            full: false,
            reply_to: reply_seat(id).unwrap(),
            notify: None,
            requester: "build-1".into(),
        };
        hgl_ai_build::request::send(&seat, Seat::new("build-1").unwrap(), &builder, &job)
            .await
            .unwrap();
        assert!(store::run_get(&admin, id).await.unwrap().is_none());
        let notes = admin
            .read_notes(&[Seat::new("builder-lab1").unwrap()], 1, 10, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].note.kind, Kind::Build);
    }
}

/// hgl-ai#1362 (B2c.1): additive receipt and completion grants hold on both `Hub::start()`
/// (single-account direct permissions) and `Hub::accounts()` (role-account isolation).
#[tokio::test]
async fn additive_receipt_and_completion_grants_hold_on_both_layouts() {
    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            return;
        };
        let admin = hub.bus("hub-admin").await;
        admin.provision().await.unwrap();
        let admin_js = hub.admin_js().await;

        let builder = hub.bus("lab1-builder").await;
        let coord = hub.bus("hub-coord").await;
        let seat_bus = hub.bus("build-1").await;
        let lander = hub.bus("hub-lander").await;
        let controller = hub.bus("hub-controller").await;

        let (_, builder_js) = hub.js_of("lab1-builder").await;
        let (_, coord_js) = hub.js_of("hub-coord").await;

        // Builder publishes `hgl.notes.builder.<seat>` and writes `$KV.HGL_BUILD.completion.<delivery>`.
        let builder_subj = seat("w1").builder_subject();
        builder_js
            .publish(builder_subj.clone(), b"builder-receipt".to_vec().into())
            .await
            .unwrap()
            .await
            .unwrap();
        let stored_builder = admin_js
            .get_stream(hgl_ai_proto::STREAM_NOTES)
            .await
            .unwrap()
            .get_last_raw_message_by_subject(&builder_subj)
            .await
            .unwrap();
        assert_eq!(stored_builder.payload.as_ref(), b"builder-receipt");

        let completion_key = hgl_ai_proto::build::completion_key("del-1");
        let rev = builder
            .build_update(&completion_key, b"v1", 0)
            .await
            .unwrap();
        let rev = builder
            .build_update(&completion_key, b"v2", rev)
            .await
            .unwrap();
        let got = admin.build_get(&completion_key).await.unwrap().unwrap();
        assert_eq!(got.value, b"v2");
        assert_eq!(got.revision, rev);
        // Existing bucket readers keep read access to completion keys.
        for (reader, name) in [
            (&seat_bus, "seat"),
            (&coord, "coord"),
            (&lander, "lander"),
            (&controller, "controller"),
        ] {
            let entry = reader
                .build_get(&completion_key)
                .await
                .unwrap_or_else(|e| panic!("accounts {accounts}: {name} read completion: {e}"))
                .unwrap();
            assert_eq!(entry.value, b"v2");
        }

        // Coord publishes `hgl.notes.build-recovery.<seat>`.
        let recovery_subj = seat("w1").build_recovery_subject();
        coord_js
            .publish(recovery_subj.clone(), b"recovery-notice".to_vec().into())
            .await
            .unwrap()
            .await
            .unwrap();
        let stored_recovery = admin_js
            .get_stream(hgl_ai_proto::STREAM_NOTES)
            .await
            .unwrap()
            .get_last_raw_message_by_subject(&recovery_subj)
            .await
            .unwrap();
        assert_eq!(stored_recovery.payload.as_ref(), b"recovery-notice");

        // Cross-role and non-holder denials: direct publishes are refused and leave no entry.
        let assert_note_denied = |who: &'static str, subj: String| {
            let hub = &hub;
            let admin_js = &admin_js;
            async move {
                let (c, mut rx) = spy(hub, who).await;
                c.publish(subj.clone(), "forged".into()).await.unwrap();
                c.flush().await.unwrap();
                let errs = refusals(&mut rx, 1).await;
                assert!(
                    !errs.is_empty(),
                    "accounts {accounts}: {who} was not refused on {subj}"
                );
                assert!(
                    !stored(admin_js, &subj).await,
                    "accounts {accounts}: {who} left an entry on {subj}"
                );
            }
        };

        // Builder is denied recovery notes.
        assert_note_denied(
            "lab1-builder",
            seat("denied-builder").build_recovery_subject(),
        )
        .await;
        // Coord is denied builder notes and completion keys.
        assert_note_denied("hub-coord", seat("denied-coord").builder_subject()).await;
        // Seat, Lander and Controller are denied all three.
        for (who, tag) in [
            ("build-1", "seat"),
            ("hub-lander", "lander"),
            ("hub-controller", "controller"),
        ] {
            assert_note_denied(who, seat(&format!("denied-{tag}")).builder_subject()).await;
            assert_note_denied(who, seat(&format!("denied-{tag}")).build_recovery_subject()).await;
        }
        for (who, bus, tag) in [
            ("hub-coord", &coord, "coord"),
            ("build-1", &seat_bus, "seat"),
            ("hub-lander", &lander, "lander"),
            ("hub-controller", &controller, "controller"),
        ] {
            let new_key = hgl_ai_proto::build::completion_key(&format!("denied-{tag}"));
            denied(bus.build_put(&new_key, b"forged").await);
            denied(bus.build_update(&new_key, b"forged", 0).await);
            denied(bus.build_update(&completion_key, b"forged", rev).await);
            denied(bus.build_del(&completion_key).await);
            assert!(
                !stored(&admin_js, &format!("$KV.HGL_BUILD.{new_key}")).await,
                "accounts {accounts}: {who} left {new_key}"
            );
        }
        // Existing completion entry written by Builder was neither overwritten nor deleted.
        let still = admin.build_get(&completion_key).await.unwrap().unwrap();
        assert_eq!(
            (still.value.as_slice(), still.revision),
            (b"v2".as_slice(), rev)
        );
    }
}

/// hgl-ai#1362 (B2c.1): with only the additive grants loaded, ordinary job submission,
/// `HGL_BUILD/run.>` recording across existing writers, and ordinary receipt delivery on
/// `hgl.notes.*` continue working on both `Hub::start()` and `Hub::accounts()`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ordinary_build_and_run_grants_stay_compatible_with_additive_rules() {
    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            return;
        };
        let admin = hub.bus("hub-admin").await;
        admin.provision().await.unwrap();
        let tmp = tempfile::Builder::new()
            .prefix("hbcompat")
            .tempdir()
            .unwrap();
        let root = tmp.path();
        let head = origin(root);
        let url = root.join("origin.git").display().to_string();
        store::recipe_put(
            &admin,
            "repo = \"demo\"\n[[step]]\nname = \"check\"\nrun = \"test -f f.txt\"\nmemcap_gb = 1\ntime = \"2m\"\n",
            None,
        )
        .await
        .unwrap();

        // All existing writers keep their HGL_BUILD/run.> grants at this intermediate step.
        for (who, tag) in [
            ("build-1", "seat"),
            ("hub-lander", "lander"),
            ("hub-controller", "controller"),
            ("hub-coord", "coord"),
            ("lab1-builder", "builder"),
            ("console", "console"),
        ] {
            let b = hub.bus(who).await;
            let k = format!("run.compat-{tag}");
            let r = b.build_put(&k, b"{}").await.unwrap();
            assert_eq!(b.build_get(&k).await.unwrap().unwrap().revision, r);
        }

        let mut cfg = hgl_ai_config::Config::new("lab1");
        cfg.hub.url = hub.url.clone();
        cfg.paths.work_root = root.join("work").display().to_string();
        cfg.paths.data_dir = root.join("data").display().to_string();
        cfg.builder.toolchains = vec!["git".into()];

        let builder = hub.bus("lab1-builder").await;
        let denial = store::verdict_write_denial(&builder, "lab1").await.unwrap();
        assert_eq!(denial, None);
        let lanes = service::lanes(&cfg, service::ssh_program()).unwrap();
        let replays = interrupted_receipts(&hub, &builder, &lanes[0].record()).await;
        let (stop, rx) = tokio::sync::watch::channel(false);
        let svc = tokio::spawn(service::serve(
            Arc::new(builder),
            lanes,
            settings(url, denial),
            rx,
        ));

        let record: hgl_ai_proto::build::BuilderRecord =
            serde_json::from_value(serde_json::json!({
                "label": "lab1", "inbox": "builder-lab1", "platform": "linux",
                "executor": "local", "reachable": true, "state": "active",
                "slots": 1, "busy": 0, "updated_at": "",
            }))
            .unwrap();
        let id = "20261207-120001-bbbbbb";
        let job = BuildJob {
            measurement: false,
            worktree_trigger: None,
            at_ready: false,
            train_base: Vec::new(),
            v: BUILD_VERSION,
            id: id.into(),
            repo: "demo".into(),
            head,
            base: None,
            issue: 0,
            steps: None,
            recipe_rev: None,
            keep_going: false,
            cold: false,
            worktree: false,
            source: None,
            verdict: None,
            full: false,
            reply_to: reply_seat(id).unwrap(),
            notify: None,
            requester: "build-1".into(),
        };
        let seat_bus = hub.bus("build-1").await;
        hgl_ai_build::request::send_recorded(&seat_bus, seat("build-1"), &record, &job)
            .await
            .unwrap();
        let queued = store::run_get(&seat_bus, id).await.unwrap().unwrap();
        assert!(matches!(
            queued.status,
            BuildStatus::Queued | BuildStatus::Running | BuildStatus::Pass
        ));

        // Existing reader (`Seat`) receives the ordinary receipt on `hgl.notes.r-<id>`.
        let receipt = seat_bus
            .reply_wait(&reply_seat(id).unwrap(), Duration::from_secs(120))
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("accounts {accounts}: no receipt for {id}"));
        let s = store::parse_receipt(&receipt, id).unwrap();
        assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
        let recorded = store::run_get(&seat_bus, id).await.unwrap().unwrap();
        assert_eq!(recorded.status, BuildStatus::Pass, "{recorded:?}");

        // Exercise the operator's CAS and the builder's subscription with
        // the deployed role boundaries, including an already pending stop.
        let mut active = recorded.clone();
        active.requester = Some("hub, ahead".into());
        active.status = BuildStatus::Running;
        active.ended_at = None;
        let owner = hub.bus("lab1-builder").await;
        let mut active_job = job.clone();
        active_job.requester = "hub, ahead".into();
        for (who, id, reason) in [
            ("console", "20261207-120002-bbbbbb", "cancelled by ops"),
            (
                "hub-controller",
                "20261207-120003-bbbbbb",
                "cancelled by controller",
            ),
        ] {
            active.id = id.into();
            active_job.id = id.into();
            active_job.reply_to = reply_seat(id).unwrap();
            assert!(
                store::run_put_claimed(&owner, &active, &active_job, 1)
                    .await
                    .unwrap()
            );
            let caller = hub.bus(who).await;
            let requested = store::cancel(&caller, &active.id, Some(reason), |_| true)
                .await
                .unwrap();
            assert_eq!(store::stop_reason(&requested), Some(reason));
            assert_eq!(
                owner.wait_run(&active.id, store::cancelling).await.unwrap(),
                requested
            );
        }

        // The younger build cannot start until all three replays settle.
        for (job, seq, valid) in replays {
            let to = job.notify.as_ref().unwrap();
            let id = store::ReceiptGeneration::Delivery(seq).message_id(to);
            let sent = admin.retained_note(Some(to), seq, &id).await.unwrap();
            assert_eq!(sent.is_some(), valid, "accounts {accounts}, {}", job.id);
            if let Some(sent) = sent {
                assert_eq!(
                    store::parse_receipt(&sent.note, &job.id).unwrap().status,
                    BuildStatus::Fail
                );
            } else {
                let loss = admin
                    .build_get("completion.loss.lab1")
                    .await
                    .unwrap()
                    .unwrap();
                let loss: serde_json::Value = serde_json::from_slice(&loss.value).unwrap();
                assert_eq!(loss["delivery"], seq);
            }
        }

        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(60), svc)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

/// A builder-signed ordinary reply, an ACL-protected one and a seat signing
/// an otherwise identical ordinary reply as the builder (#1899).
async fn interrupted_receipts(
    hub: &Hub,
    builder: &Bus,
    lane: &hgl_ai_proto::build::BuilderRecord,
) -> Vec<(BuildJob, u64, bool)> {
    let sender = hub.bus("build-1").await;
    let (_, js) = hub.js_of("lab1-builder").await;
    let mut inbox = builder.inbox(&lane.inbox).await.unwrap();
    let mut cases = Vec::new();
    for (id, publisher, protected) in [
        ("20261207-121001-aaaaaa", builder, false),
        ("20261207-121002-bbbbbb", builder, true),
        ("20261207-121003-cccccc", &sender, false),
    ] {
        let job = b2c2_job(id, "demo", Some("build-1"));
        hgl_ai_build::request::send(&sender, seat("build-1"), lane, &job)
            .await
            .unwrap();
        let mut result = hgl_ai_build::request::queued(&job, lane);
        result.status = BuildStatus::Fail;
        store::run_put(builder, &result).await.unwrap();
        let delivery = inbox.fetch(1, Duration::ZERO).await.unwrap().pop().unwrap();
        let msg_id = store::ReceiptGeneration::Delivery(delivery.seq).message_id(&job.reply_to);
        let mut note = Note::new(
            lane.inbox.clone(),
            job.reply_to.clone(),
            Kind::Receipt,
            store::receipt_body(&result),
        );
        note.repo = Some(job.repo.clone());
        note.issue = job.issue;
        note.head = Some(job.head.clone());
        note.base = job.base.clone();
        if protected {
            publish_js_note(&js, &job.reply_to.builder_subject(), Some(&msg_id), &note).await;
        } else {
            publisher.send_with_id(&note, &msg_id).await.unwrap();
        }
        cases.push((
            job,
            delivery,
            publisher.nkey_public() == builder.nkey_public(),
        ));
    }
    let mut replays = Vec::new();
    for (job, delivery, valid) in cases {
        delivery.nak(Duration::ZERO).await.unwrap();
        replays.push((job, delivery.seq, valid));
    }
    replays
}

fn b2c2_job(id: &str, repo: &str, notify: Option<&str>) -> BuildJob {
    BuildJob {
        measurement: false,
        worktree_trigger: None,
        at_ready: false,
        train_base: Vec::new(),
        v: BUILD_VERSION,
        id: id.into(),
        repo: repo.into(),
        head: "a".repeat(40),
        base: Some("main".into()),
        issue: 1383,
        steps: None,
        recipe_rev: Some(1),
        keep_going: false,
        cold: false,
        worktree: false,
        source: None,
        verdict: None,
        full: false,
        reply_to: reply_seat(id).unwrap(),
        notify: notify.map(seat),
        requester: "build-1".into(),
    }
}

fn b2c2_summary(job: &BuildJob, host: &str, status: BuildStatus) -> hgl_ai_proto::build::Summary {
    hgl_ai_proto::build::Summary {
        reused: None,
        builder_job: true,
        slot: None,
        worktree: job.worktree,
        reoffered_from: None,
        queued_ms: None,
        queue_position: None,
        source_head: None,
        checkout_sha: None,
        tree: None,
        v: BUILD_VERSION,
        id: job.id.clone(),
        repo: job.repo.clone(),
        head: Some(job.head.clone()),
        base: job.base.clone(),
        base_sha: None,
        dirty: false,
        host: host.into(),
        platform: hgl_ai_proto::build::Platform::Linux,
        executor: "local".into(),
        proxy: None,
        requester: Some(job.requester.clone()),
        issue: None,
        status,
        reason: (status == BuildStatus::NotRun).then(|| "builder slept past grace".into()),
        not_run_cause: None,
        recipe_rev: job.recipe_rev,
        started_at: "20261207T120000Z".into(),
        ended_at: Some("20261207T120100Z".into()),
        wall_ms: 420,
        log_dir: "logs".into(),
        steps: vec![],
        total_steps: None,
        errors: vec![],
        errors_total: 0,
        tests: Default::default(),
        warnings_total: 0,
        warnings: Default::default(),
    }
}

async fn publish_js_note(
    js: &jetstream::Context,
    subject: &str,
    msg_id: Option<&str>,
    note: &Note,
) -> u64 {
    let mut headers = async_nats::HeaderMap::new();
    if let Some(id) = msg_id {
        headers.insert(async_nats::header::NATS_MESSAGE_ID, id);
    }
    js.publish_with_headers(
        subject.to_string(),
        headers,
        serde_json::to_vec(note).unwrap().into(),
    )
    .await
    .unwrap()
    .await
    .unwrap()
    .sequence
}

/// hgl-ai#1383 (B2c.2): updating pre-B2c.2 durable seat and screen consumers adds the
/// protected builder and build-recovery filters in place without resetting `ack_floor`,
/// unacked deliveries, or `SHADOW_START`; offline inboxes receive queued protected notes on
/// reconnect; interleaved ordinary + protected notes read in strict stream sequence order.
#[tokio::test]
async fn b2c2_compatible_readers_preserve_order_floors_and_shadow_on_both_layouts() {
    use hgl_ai_proto::build::{
        BUILD_RECOVERY_VERSION, BuildRecovery, ReceiptGeneration, builder_inbox,
    };

    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            return;
        };
        let admin = hub.bus("hub-admin").await;
        admin.provision().await.unwrap();
        let admin_js = hub.admin_js().await;
        let stream = admin_js
            .get_stream(hgl_ai_proto::STREAM_NOTES)
            .await
            .unwrap();
        let (_, builder_js) = hub.js_of("lab1-builder").await;
        let (_, coord_js) = hub.js_of("hub-coord").await;
        let seat_bus = hub.bus("build-1").await;

        // 1. Seed a pre-B2c.2 durable inbox for `w1` with only the legacy 4 filters.
        let w1 = seat("w1");
        let legacy_filters = vec![
            w1.subject(),
            w1.owner_subject(),
            w1.screen_subject(),
            Seat::broadcast().subject(),
        ];
        let legacy_consumer = stream
            .create_consumer(consumer::pull::Config {
                durable_name: Some(w1.consumer()),
                deliver_policy: consumer::DeliverPolicy::All,
                ack_policy: consumer::AckPolicy::Explicit,
                filter_subjects: legacy_filters,
                ..Default::default()
            })
            .await
            .unwrap();
        let m1 = Note::new(seat("build-1"), w1.clone(), Kind::Note, "first ordinary");
        let seq1 = seat_bus.send(&m1).await.unwrap().seq;
        let m2 = Note::new(seat("build-1"), w1.clone(), Kind::Note, "second unacked");
        let seq2 = seat_bus.send(&m2).await.unwrap().seq;

        // Ack msg 1 (sets ack_floor >= seq1) and fetch msg 2 leaving it unacked.
        // Stream delivery events directly instead of `no_wait: true` (`fetch`) or a
        // fixed expiry deadline (hgl-ai#1523, hgl-ai#1941).
        let mut messages = legacy_consumer
            .stream()
            .max_messages_per_batch(2)
            .messages()
            .await
            .unwrap();
        let first = futures::StreamExt::next(&mut messages)
            .await
            .expect("legacy consumer stream ended before first pre-upgrade note")
            .unwrap();
        let second = futures::StreamExt::next(&mut messages)
            .await
            .expect("legacy consumer stream ended before second pre-upgrade note")
            .unwrap();
        drop(messages);
        let fetched = [first, second];
        assert_eq!(
            fetched
                .iter()
                .map(|m| m.info().unwrap().stream_sequence)
                .collect::<Vec<_>>(),
            vec![seq1, seq2],
            "accounts {accounts}: legacy consumer must deliver both pre-upgrade notes in order"
        );
        fetched[0].double_ack().await.unwrap();
        let floor_before = stream
            .consumer_info(w1.consumer())
            .await
            .unwrap()
            .ack_floor
            .stream_sequence;
        assert_eq!(floor_before, seq1);

        // While `w1` is offline, builder & coord publish protected notes and admin seeds an invalid one.
        let id = "20261207-120100-abcdef";
        let job = b2c2_job(id, "demo", Some("w1"));
        let sum = b2c2_summary(&job, "lab1", BuildStatus::Pass);
        let mut builder_receipt = Note::new(
            builder_inbox("lab1").unwrap(),
            w1.clone(),
            Kind::Receipt,
            serde_json::to_string(&sum).unwrap(),
        );
        builder_receipt.repo = Some("demo".into());
        builder_receipt.head = Some(job.head.clone());
        builder_receipt.base = job.base.clone();
        let seq3 = publish_js_note(
            &builder_js,
            &w1.builder_subject(),
            Some(&ReceiptGeneration::Delivery(seq1).message_id(&w1)),
            &builder_receipt,
        )
        .await;

        let expired = BuildRecovery::Expired {
            v: BUILD_RECOVERY_VERSION,
            through: seq1,
            from: "lab1".into(),
            job: job.clone(),
            summary: b2c2_summary(&job, "lab1", BuildStatus::NotRun),
        };
        let mut recovery_note = Note::new(
            seat("coord"),
            w1.clone(),
            Kind::Receipt,
            serde_json::to_string(&expired).unwrap(),
        );
        recovery_note.repo = Some("demo".into());
        recovery_note.head = Some(job.head.clone());
        recovery_note.base = job.base.clone();
        recovery_note.issue = job.issue;
        let seq4 = publish_js_note(
            &coord_js,
            &w1.build_recovery_subject(),
            Some(&ReceiptGeneration::Expired(seq1).message_id(&w1)),
            &recovery_note,
        )
        .await;

        // Invalid message on protected builder subject (disallowed kind Assign) must be terminated.
        let bad = Note::new(
            builder_inbox("lab1").unwrap(),
            w1.clone(),
            Kind::Assign,
            "forged assign",
        );
        let _seq_bad = publish_js_note(&builder_js, &w1.builder_subject(), None, &bad).await;

        // Re-open `w1`'s inbox through B2c.2 reader -> updates filter_subjects in place, keeps ack_floor & unacked msg 2!
        let mut inbox = seat_bus.inbox(&w1).await.unwrap();
        let info = stream.consumer_info(w1.consumer()).await.unwrap();
        let observed = seat_bus.inbox_info(&w1).await.unwrap();
        assert_eq!(observed.ack_floor, floor_before);
        assert_eq!(observed.filter_subjects, info.config.filter_subjects);
        assert!(
            info.config.filter_subjects.contains(&w1.builder_subject()),
            "accounts {accounts}: missing builder filter"
        );
        assert!(
            info.config
                .filter_subjects
                .contains(&w1.build_recovery_subject()),
            "accounts {accounts}: missing build-recovery filter"
        );
        assert_eq!(
            info.ack_floor.stream_sequence, floor_before,
            "accounts {accounts}: durable ack_floor must be preserved across filter upgrade"
        );
        assert_eq!(
            info.num_ack_pending, 1,
            "accounts {accounts}: unacked message seq2 must remain pending"
        );
        // Peek before acking returns all unread interleaved ordinary + protected notes in strict stream order!
        let peeked = admin.peek(&w1, 20, Duration::ZERO).await.unwrap();
        assert_eq!(
            peeked.iter().map(|n| n.seq).collect::<Vec<_>>(),
            vec![seq2, seq3, seq4],
            "accounts {accounts}: peek must preserve strict stream order across subjects"
        );
        // Queued protected notes arrive in strict stream order; invalid note is terminated.
        let delivered = inbox.fetch(10, Duration::from_secs(2)).await.unwrap();
        assert_eq!(
            delivered
                .iter()
                .map(|d| (d.seq, d.subject.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (seq3, w1.builder_subject().as_str()),
                (seq4, w1.build_recovery_subject().as_str()),
            ],
            "accounts {accounts}: expected queued protected notes in stream order"
        );
        assert_eq!(
            delivered[0].msg_id.as_deref(),
            Some(ReceiptGeneration::Delivery(seq1).message_id(&w1).as_str())
        );
        assert_eq!(
            delivered[1].msg_id.as_deref(),
            Some(ReceiptGeneration::Expired(seq1).message_id(&w1).as_str())
        );
        for d in delivered {
            d.ack().await.unwrap();
        }
        // Now ack msg 2 too so the consumer has zero pending.
        fetched[1].double_ack().await.unwrap();
        let after_info = stream.consumer_info(w1.consumer()).await.unwrap();
        assert_eq!(after_info.num_ack_pending, 0);

        // History and backtest readers return all interleaved ordinary + protected notes in strict stream order.
        let (hist, _) = admin.read_note_history_page(1, 50).await.unwrap();
        assert_eq!(
            hist.iter().map(|n| n.seq).collect::<Vec<_>>(),
            vec![seq1, seq2, seq3, seq4]
        );
        let (backtest_page, _) = admin
            .read_subjects_page(vec!["hgl.notes.>".into()], 1, 50, None)
            .await
            .unwrap();
        assert_eq!(
            backtest_page.iter().map(|n| n.seq).collect::<Vec<_>>(),
            vec![seq1, seq2, seq3, seq4]
        );

        // 2. Pre-B2c.2 `inbox-screen` upgrade preserves SHADOW_START and ack_floor and delivers builder refusal alerts.
        let controller = seat("tier-two");
        let shadow_start_seq = seq4;
        let mut old_meta = std::collections::HashMap::new();
        old_meta.insert("hgl-shadow-after".to_string(), shadow_start_seq.to_string());
        let old_screen_consumer = stream
            .create_consumer(consumer::pull::Config {
                durable_name: Some(Seat::screen().consumer()),
                deliver_policy: consumer::DeliverPolicy::All,
                ack_policy: consumer::AckPolicy::Explicit,
                max_ack_pending: 1,
                filter_subjects: vec![
                    Seat::screen().subject(),
                    Seat::screen().owner_subject(),
                    Seat::screen().screen_subject(),
                    Seat::broadcast().subject(),
                    controller.subject(),
                    controller.owner_subject(),
                ],
                metadata: old_meta,
                ..Default::default()
            })
            .await
            .unwrap();
        let screen = hub.bus("screen").await;
        // Pre-B2c.2 consumer lacking controller protected build filters is refused until re-provisioned.
        assert!(screen.shadow_inbox(&controller).await.is_err());

        let ctrl_msg = Note::new(
            seat("build-1"),
            controller.clone(),
            Kind::Note,
            "before upgrade",
        );
        let ctrl_seq = seat_bus.send(&ctrl_msg).await.unwrap().seq;
        // Stream the pre-upgrade controller note directly on the broker instead of
        // polling `consumer_info`, using `no_wait: true` (`fetch`), or bounding delivery
        // with a deadline assertion (hgl-ai#1523, hgl-ai#1941).
        let mut smessages = old_screen_consumer
            .stream()
            .max_messages_per_batch(1)
            .messages()
            .await
            .unwrap();
        let sfirst = match futures::StreamExt::next(&mut smessages).await {
            Some(message) => message.unwrap(),
            None => {
                let info = stream
                    .consumer_info(Seat::screen().consumer())
                    .await
                    .unwrap();
                panic!(
                    "accounts {accounts}: screen pull ended without the controller note: {info:?}"
                );
            }
        };
        drop(smessages);
        assert_eq!(sfirst.info().unwrap().stream_sequence, ctrl_seq);
        sfirst.double_ack().await.unwrap();

        // Re-provision updates inbox-screen in place, keeping SHADOW_START and ack_floor!
        admin
            .provision_screen_inbox(Some(&controller))
            .await
            .unwrap();
        let sinfo = stream
            .consumer_info(Seat::screen().consumer())
            .await
            .unwrap();
        let observed_screen = screen.inbox_info(&Seat::screen()).await.unwrap();
        assert_eq!(observed_screen.ack_floor, ctrl_seq);
        assert_eq!(observed_screen.shadow_start, Some(shadow_start_seq));
        assert_eq!(
            observed_screen.filter_subjects,
            sinfo.config.filter_subjects
        );
        assert_eq!(
            sinfo
                .config
                .metadata
                .get("hgl-shadow-after")
                .map(String::as_str),
            Some(shadow_start_seq.to_string().as_str()),
            "accounts {accounts}: SHADOW_START must be preserved across in-place upgrade"
        );
        assert_eq!(
            sinfo.ack_floor.stream_sequence, ctrl_seq,
            "accounts {accounts}: screen ack_floor must be preserved across in-place upgrade"
        );
        assert!(
            sinfo
                .config
                .filter_subjects
                .contains(&controller.builder_subject())
        );
        assert!(
            sinfo
                .config
                .filter_subjects
                .contains(&controller.build_recovery_subject())
        );

        // A builder refusal alert on `hgl.notes.builder.<controller>` reaches screen shadow intake!
        let mut refusal = Note::new(
            builder_inbox("lab1").unwrap(),
            controller.clone(),
            Kind::Note,
            "[builder] refused job: invalid recipe",
        );
        refusal.repo = Some("demo".into());
        let refusal_seq =
            publish_js_note(&builder_js, &controller.builder_subject(), None, &refusal).await;
        let mut shadow = screen.shadow_inbox(&controller).await.unwrap();
        let got = shadow
            .fetch(1, Duration::from_secs(2))
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(got.seq, refusal_seq);
        assert_eq!(got.subject, controller.builder_subject());
        assert_eq!(got.note, refusal);
        got.ack().await.unwrap();
    }
}

/// hgl-ai#1383 (B2c.2): live recovery lookup (`Expired` after run trim and `CompletionRef`
/// against `run.<id>` + `completion.<delivery>`), invalid-input skipping in
/// `next_build_reply`, split log path (`reply_wait` stays strictly ordinary), and restricted
/// single-user intake (role-account auth for protected build subjects, foreign-repo refusal,
/// legacy ordinary trust NOT upgraded).
#[tokio::test]
async fn b2c2_recovery_resolution_log_split_and_restricted_intake_on_both_layouts() {
    use hgl_ai_proto::build::{
        BUILD_COMPLETION_VERSION, BUILD_RECOVERY_VERSION, BuildCompletion, BuildMove,
        BuildRecovery, CompletionDedupKey, CompletionProvenance, ReceiptCheck, ReceiptGeneration,
        ReceiptTrust, RunRecord, builder_inbox, completion_delivery_key, completion_digest,
        move_key, run_key,
    };

    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            return;
        };
        let admin = hub.bus("hub-admin").await;
        admin.provision().await.unwrap();
        let builder = hub.bus("lab1-builder").await;
        let coord = hub.bus("hub-coord").await;
        let seat_bus = hub.bus("build-1").await;
        let (_, builder_js) = hub.js_of("lab1-builder").await;
        let (_, coord_js) = hub.js_of("hub-coord").await;

        // 1. Invalid inputs ahead of a valid protected builder receipt are skipped by `next_build_reply`.
        let id1 = "20261207-120201-aaaaaa";
        let job1 = b2c2_job(id1, "demo", Some("w1"));
        let sum1 = b2c2_summary(&job1, "lab1", BuildStatus::Pass);
        // Seed a dummy Kind::Build message to get a real stream sequence < reply.seq.
        let mut build_note1 = Note::new(
            seat("build-1"),
            builder_inbox("lab1").unwrap(),
            Kind::Build,
            serde_json::to_string(&job1).unwrap(),
        );
        build_note1.repo = Some("demo".into());
        build_note1.head = Some(job1.head.clone());
        let build_seq1 = seat_bus.send(&build_note1).await.unwrap().seq;
        // Invalid messages on builder and build-recovery subjects ahead of the valid receipt.
        let _ = publish_js_note(
            &builder_js,
            &job1.reply_to.builder_subject(),
            None,
            &Note::new(
                builder_inbox("lab1").unwrap(),
                job1.reply_to.clone(),
                Kind::Assign,
                "bad",
            ),
        )
        .await;
        let _ = publish_js_note(
            &coord_js,
            &job1.reply_to.build_recovery_subject(),
            None,
            &Note::new(
                seat("coord"),
                job1.reply_to.clone(),
                Kind::Note,
                "bad recovery",
            ),
        )
        .await;
        let mut valid_receipt = Note::new(
            builder_inbox("lab1").unwrap(),
            job1.reply_to.clone(),
            Kind::Receipt,
            serde_json::to_string(&sum1).unwrap(),
        );
        valid_receipt.repo = Some("demo".into());
        valid_receipt.head = Some(job1.head.clone());
        valid_receipt.base = job1.base.clone();
        let msg_id1 = ReceiptGeneration::Delivery(build_seq1).message_id(&job1.reply_to);
        let seq_valid1 = publish_js_note(
            &builder_js,
            &job1.reply_to.builder_subject(),
            Some(&msg_id1),
            &valid_receipt,
        )
        .await;
        let (got_reply, got_id) = seat_bus
            .next_build_reply(&job1.reply_to, 0, Duration::ZERO)
            .await
            .unwrap()
            .expect("valid receipt must be received after skipped invalid inputs");
        assert_eq!(got_reply.seq, seq_valid1);
        assert_eq!(got_reply.subject, job1.reply_to.builder_subject());
        assert_eq!(got_id.as_deref(), Some(msg_id1.as_str()));
        let ReceiptCheck::Valid(resolved1) = seat_bus
            .resolve_build_receipt(&got_reply, got_id.as_deref(), Some(id1))
            .await
            .unwrap()
        else {
            panic!("accounts {accounts}: protected builder receipt must resolve cleanly");
        };
        assert_eq!(resolved1.trust, ReceiptTrust::Builder);
        assert_eq!(resolved1.summary, sum1);
        assert_eq!(
            resolved1.dedup_key,
            Some(CompletionDedupKey {
                build_id: id1.into(),
                delivery: build_seq1,
                expired: false,
            })
        );

        // 2. Sleep-expiry NotRun works for BOTH r-<id> and notify seat even when run.<id> is trimmed!
        let id2 = "20261207-120202-bbbbbb";
        let job2 = b2c2_job(id2, "demo", Some("w2"));
        let sum2 = b2c2_summary(&job2, "lab1", BuildStatus::NotRun);
        let fence2 = BuildMove {
            through: build_seq1,
            job: job2.clone(),
            to: None,
            from: Some("lab1".into()),
        };
        coord
            .state_put(&move_key(id2), &serde_json::to_string(&fence2).unwrap())
            .await
            .unwrap();
        // Confirm run.<id2> does NOT exist (simulating post-trim state).
        assert!(seat_bus.build_get(&run_key(id2)).await.unwrap().is_none());
        let exp2 = BuildRecovery::Expired {
            v: BUILD_RECOVERY_VERSION,
            through: build_seq1,
            from: "lab1".into(),
            job: job2.clone(),
            summary: sum2.clone(),
        };
        for (to, expected) in [(job2.reply_to.clone(), Some(id2)), (seat("w2"), None)] {
            let mut n = Note::new(
                seat("coord"),
                to.clone(),
                Kind::Receipt,
                serde_json::to_string(&exp2).unwrap(),
            );
            n.repo = Some("demo".into());
            n.head = Some(job2.head.clone());
            n.base = job2.base.clone();
            n.issue = job2.issue;
            let mid = ReceiptGeneration::Expired(build_seq1).message_id(&to);
            let _ = publish_js_note(&coord_js, &to.build_recovery_subject(), Some(&mid), &n).await;
            let (reply, id_hdr) = seat_bus
                .next_build_reply(&to, 0, Duration::ZERO)
                .await
                .unwrap()
                .unwrap();
            let ReceiptCheck::Valid(res) = seat_bus
                .resolve_build_receipt(&reply, id_hdr.as_deref(), expected)
                .await
                .unwrap()
            else {
                panic!("accounts {accounts}: fenced expiry must validate for {to}");
            };
            assert_eq!(res.trust, ReceiptTrust::RecoveryExpired);
            assert_eq!(res.summary.status, BuildStatus::NotRun);
        }

        // 3. CompletionRef validates against winning run.<id> + builder-written completion.<delivery>
        //    and rejects orphan completion.<delivery> or historical run.<id> without provenance!
        let id3 = "20261207-120203-cccccc";
        let job3 = b2c2_job(id3, "demo", Some("w3"));
        let sum3 = b2c2_summary(&job3, "lab1", BuildStatus::Fail);
        let comp3 = BuildCompletion {
            v: BUILD_COMPLETION_VERSION,
            delivery: build_seq1,
            job: job3.clone(),
            summary: sum3.clone(),
        };
        let comp3_bytes = serde_json::to_vec(&comp3).unwrap();
        let digest3 = completion_digest(&comp3_bytes);
        let comp3_rev = builder
            .build_update(&completion_delivery_key(build_seq1), &comp3_bytes, 0)
            .await
            .unwrap();
        let run3 = RunRecord {
            summary: sum3.clone(),
            completion: Some(CompletionProvenance {
                delivery: build_seq1,
                completion_rev: comp3_rev,
                digest: digest3.clone(),
            }),
            handoff: None,
        };
        let run3_rev = builder
            .build_put(&run_key(id3), &serde_json::to_vec(&run3).unwrap())
            .await
            .unwrap();
        let cref3 = BuildRecovery::CompletionRef {
            v: BUILD_RECOVERY_VERSION,
            delivery: build_seq1,
            run_rev: run3_rev,
            completion_rev: comp3_rev,
            digest: digest3.clone(),
            host: "lab1".into(),
            job: job3.clone(),
        };
        for (to, expected) in [(job3.reply_to.clone(), Some(id3)), (seat("w3"), None)] {
            let mut n = Note::new(
                seat("coord"),
                to.clone(),
                Kind::Receipt,
                serde_json::to_string(&cref3).unwrap(),
            );
            n.repo = Some("demo".into());
            n.head = Some(job3.head.clone());
            n.base = job3.base.clone();
            n.issue = job3.issue;
            let mid = ReceiptGeneration::Recovery(build_seq1).message_id(&to);
            let _ = publish_js_note(&coord_js, &to.build_recovery_subject(), Some(&mid), &n).await;
            let (reply, id_hdr) = seat_bus
                .next_build_reply(&to, 0, Duration::ZERO)
                .await
                .unwrap()
                .unwrap();
            let ReceiptCheck::Valid(res) = seat_bus
                .resolve_build_receipt(&reply, id_hdr.as_deref(), expected)
                .await
                .unwrap()
            else {
                panic!("accounts {accounts}: valid CompletionRef must resolve for {to}");
            };
            assert_eq!(res.trust, ReceiptTrust::RecoveryCompletion);
            assert_eq!(res.summary, sum3);
            assert_eq!(
                res.dedup_key,
                Some(CompletionDedupKey {
                    build_id: id3.into(),
                    delivery: build_seq1,
                    expired: false,
                })
            );
        }

        // Historical run row (without CompletionProvenance) cannot validate CompletionRef!
        let id_hist = "20261207-120204-dddddd";
        let job_hist = b2c2_job(id_hist, "demo", None);
        let sum_hist = b2c2_summary(&job_hist, "lab1", BuildStatus::Pass);
        let hist_rev = builder
            .build_put(&run_key(id_hist), &serde_json::to_vec(&sum_hist).unwrap())
            .await
            .unwrap();
        let bad_cref = BuildRecovery::CompletionRef {
            v: BUILD_RECOVERY_VERSION,
            delivery: build_seq1,
            run_rev: hist_rev,
            completion_rev: comp3_rev,
            digest: digest3,
            host: "lab1".into(),
            job: job_hist.clone(),
        };
        let mut bad_n = Note::new(
            seat("coord"),
            job_hist.reply_to.clone(),
            Kind::Receipt,
            serde_json::to_string(&bad_cref).unwrap(),
        );
        bad_n.repo = Some("demo".into());
        bad_n.head = Some(job_hist.head.clone());
        bad_n.base = job_hist.base.clone();
        bad_n.issue = job_hist.issue;
        let bad_mid = ReceiptGeneration::Recovery(build_seq1).message_id(&job_hist.reply_to);
        let _ = publish_js_note(
            &coord_js,
            &job_hist.reply_to.build_recovery_subject(),
            Some(&bad_mid),
            &bad_n,
        )
        .await;
        let (bad_reply, bad_hdr) = seat_bus
            .next_build_reply(&job_hist.reply_to, 0, Duration::ZERO)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                seat_bus
                    .resolve_build_receipt(&bad_reply, bad_hdr.as_deref(), Some(id_hist))
                    .await
                    .unwrap(),
                ReceiptCheck::Invalid(_)
            ),
            "accounts {accounts}: historical run without provenance must be rejected"
        );

        // 4. Split log path: `reply_wait` reads strictly ordinary `hgl.notes.r-<id>`, ignoring protected subjects.
        let log_reply_seat = reply_seat("20261207-120205-eeeeee").unwrap();
        let logs_sender = hgl_ai_build::log::address("lab1").unwrap();
        // Publish something on protected builder subject first — `reply_wait` must NOT see it.
        let _ = publish_js_note(
            &builder_js,
            &log_reply_seat.builder_subject(),
            None,
            &Note::new(
                builder_inbox("lab1").unwrap(),
                log_reply_seat.clone(),
                Kind::Note,
                "not a log reply",
            ),
        )
        .await;
        assert!(
            seat_bus
                .reply_wait(&log_reply_seat, Duration::ZERO)
                .await
                .unwrap()
                .is_none(),
            "accounts {accounts}: reply_wait must ignore protected builder subjects"
        );
        let log_body = serde_json::json!({ "data": "aGVsbG8K" }).to_string();
        let log_note = Note::new(
            logs_sender.clone(),
            log_reply_seat.clone(),
            Kind::Note,
            log_body,
        );
        builder.send(&log_note).await.unwrap();
        let got_log = seat_bus
            .reply_wait(&log_reply_seat, Duration::from_secs(2))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            hgl_ai_build::log::parse_response(&got_log, &logs_sender).unwrap(),
            b"hello\n"
        );

        // 5. Restricted single-user intake on role-account layout: accepts protected builder &
        //    build-recovery for allowed repo without seat signatures, rejects foreign repo and
        //    unsigned ordinary builder/coord notes.
        if accounts {
            let mut cfg = hgl_ai_config::Config::new("client");
            cfg.hub.url = hub.url.clone();
            cfg.github.owner = "owner".into();
            cfg.github.repos = vec!["demo".into()];
            cfg.github.note_authors.push("fleet".into());
            cfg.single_user = Some(hgl_ai_config::SingleUser {
                fleet_bot: "fleet".into(),
                ..Default::default()
            });
            cfg.validate().unwrap();
            let restricted = Bus::connect_configured(&cfg, Some(hub.creds["lab2"].clone()))
                .await
                .unwrap();

            let rseat = seat("w9");
            let mut r_inbox = restricted.inbox(&rseat).await.unwrap();
            // Unsigned ordinary builder & coord notes on hgl.notes.w9 -> refused by restricted intake!
            let ord_builder = Note::new(
                builder_inbox("lab1").unwrap(),
                rseat.clone(),
                Kind::Note,
                "unsigned ordinary builder",
            );
            builder.send(&ord_builder).await.unwrap();
            let ord_coord = Note::new(
                seat("coord"),
                rseat.clone(),
                Kind::Note,
                "unsigned ordinary coord",
            );
            coord.send(&ord_coord).await.unwrap();
            // Foreign repo on protected builder subject -> refused!
            let mut foreign_alert = Note::new(
                builder_inbox("lab1").unwrap(),
                rseat.clone(),
                Kind::Note,
                "[builder] foreign repo",
            );
            foreign_alert.repo = Some("other".into());
            let _ =
                publish_js_note(&builder_js, &rseat.builder_subject(), None, &foreign_alert).await;
            // Allowed repo on protected builder subject -> accepted without seat signature!
            let mut ok_alert = Note::new(
                builder_inbox("lab1").unwrap(),
                rseat.clone(),
                Kind::Note,
                "[builder] allowed repo",
            );
            ok_alert.repo = Some("demo".into());
            let _ = publish_js_note(&builder_js, &rseat.builder_subject(), None, &ok_alert).await;

            let got = r_inbox.fetch(10, Duration::from_secs(2)).await.unwrap();
            assert_eq!(
                got.len(),
                1,
                "restricted intake should accept only the allowed protected note"
            );
            assert_eq!(got[0].note, ok_alert);
            assert_eq!(got[0].subject, rseat.builder_subject());
            got[0].ack().await.unwrap();
        }
    }
}
