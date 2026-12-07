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
