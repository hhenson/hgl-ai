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
    for hub in [Hub::start(), Hub::accounts()] {
        let Some(hub) = hub else { return };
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

        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(60), svc)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
