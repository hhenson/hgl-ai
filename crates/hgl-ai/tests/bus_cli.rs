//! The `note`, `state`, `init`, `hosts` and `cap` commands, run as the binary
//! against a live `nats-server -js`. The hub cases compile only in the integration tier
//! (`--features integration-tests`), where a missing `nats-server` fails.

#![cfg(feature = "integration-tests")]

#[cfg(feature = "integration-tests")]
#[path = "bus_cli/forge_backup.rs"]
mod forge_backup;

#[path = "bus_cli/review_policy.rs"]
mod review_policy;

#[path = "bus_cli/runbook_guard.rs"]
mod runbook_guard;

#[cfg(feature = "integration-tests")]
#[path = "bus_cli/fleet_health.rs"]
mod fleet_health;

#[cfg(feature = "integration-tests")]
#[path = "bus_cli/inbox_info.rs"]
mod inbox_info;

#[cfg(feature = "integration-tests")]
#[path = "bus_cli/scheduler_maintenance.rs"]
mod scheduler_maintenance;

#[cfg(feature = "integration-tests")]
#[path = "bus_cli/sequence.rs"]
mod sequence;

#[cfg(feature = "integration-tests")]
use std::io::Write;
#[cfg(feature = "integration-tests")]
use std::path::{Path, PathBuf};
#[cfg(feature = "integration-tests")]
use std::process::{Child, Stdio};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

#[cfg(feature = "integration-tests")]
use hgl_ai_bus::{Bus, Credential, parse_credential};
#[cfg(feature = "integration-tests")]
use hgl_ai_install::{
    nats::{Auth, render_conf},
    users::{Registry, Role as HubRole},
};
#[cfg(feature = "integration-tests")]
use hgl_ai_proto::{
    CAP_VERSION, Capability, Complexity, Family, HostRecord, KEY_DECISIONS, KV_CAPS, KV_SCREEN,
    KV_STATE, Risk, Role, Runtime, Seat, SeatRecord,
    screen::{ScreenAction, ScreenLog, ScreenMode, ScreenRule},
};

/// A scratch directory under cargo's target tmp dir, removed on drop.
#[cfg(feature = "integration-tests")]
struct Scratch(PathBuf);

#[cfg(feature = "integration-tests")]
impl Scratch {
    fn new(tag: &str) -> Scratch {
        // A process-wide counter keeps concurrent tests apart (hgl-ai#306): a
        // wall-clock stamp and the pid can coincide for two tests in the same tick.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("bus-cli-{tag}-{}-{stamp}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        Scratch(p)
    }
}

#[cfg(feature = "integration-tests")]
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(all(unix, feature = "integration-tests"))]
fn closed_pipe() -> std::os::fd::OwnedFd {
    use std::os::fd::{FromRawFd as _, OwnedFd};

    let mut pipe = [0; 2];
    // SAFETY: pipe initializes two new file descriptors on success.
    assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
    // SAFETY: pipe[0] is an open read descriptor owned by this test.
    assert_eq!(unsafe { libc::close(pipe[0]) }, 0);
    // SAFETY: pipe[1] is an open write descriptor owned by this test.
    unsafe { OwnedFd::from_raw_fd(pipe[1]) }
}

/// Synthetic tier models for fixtures; never live deployment names (hgl-ai#850).
#[cfg(feature = "integration-tests")]
fn models() -> std::collections::BTreeMap<hgl_ai_proto::Family, hgl_ai_config::TierModels> {
    let m = |f: &str, b: &str, s: &str| hgl_ai_config::TierModels {
        frontier: f.into(),
        balanced: b.into(),
        fast: s.into(),
    };
    std::collections::BTreeMap::from([
        (
            hgl_ai_proto::Family::Claude,
            m(
                "claude-test-frontier",
                "claude-test-balanced",
                "claude-test-fast",
            ),
        ),
        (
            hgl_ai_proto::Family::Gpt,
            m("gpt-test-frontier", "gpt-test-balanced", "gpt-test-fast"),
        ),
        (
            hgl_ai_proto::Family::Gemini,
            m(
                "gemini-test-frontier",
                "gemini-test-balanced",
                "gemini-test-fast",
            ),
        ),
        (
            hgl_ai_proto::Family::Kimi,
            m("kimi-test/frontier", "kimi-test/balanced", "kimi-test/fast"),
        ),
    ])
}

#[cfg(feature = "integration-tests")]
struct Hub {
    inner: hgl_ai_test_hub::TestHub,
    url: String,
    dir: Scratch,
    config: PathBuf,
}

#[cfg(feature = "integration-tests")]
impl Hub {
    fn start(tag: &str) -> Option<Hub> {
        hgl_ai_test_hub::nats_server(cfg!(feature = "integration-tests"))?;
        let dir = Scratch::new(tag);
        let token = format!("cli{}", std::process::id());
        let opts = hgl_ai_test_hub::HubOptions::flags()
            .dir(&dir.0)
            .auth_token(&token)
            .log_file(dir.0.join("nats.log"));
        Some(Self::finish(dir, &token, opts))
    }

    fn start_users(tag: &str, credential: &str, auth: &Auth<'_>) -> Option<Hub> {
        Self::start_conf(tag, credential, |dir| {
            let store = dir.join("store");
            std::fs::create_dir_all(&store).unwrap();
            render_conf("127.0.0.1", 0, &store, auth)
        })
    }

    fn start_conf(
        tag: &str,
        credential: &str,
        build_conf: impl FnOnce(&Path) -> String,
    ) -> Option<Hub> {
        hgl_ai_test_hub::nats_server(cfg!(feature = "integration-tests"))?;
        let dir = Scratch::new(tag);
        let conf = build_conf(&dir.0);
        let opts = hgl_ai_test_hub::HubOptions::conf(conf)
            .dir(&dir.0)
            .log_file(dir.0.join("nats.log"));
        Some(Self::finish(dir, credential, opts))
    }

    fn finish(dir: Scratch, credential: &str, opts: hgl_ai_test_hub::HubOptions) -> Hub {
        let inner = opts.start();
        let url = inner.url().to_string();
        let token_file = dir.0.join("hub.token");
        std::fs::write(&token_file, credential).unwrap();
        let config = dir.0.join("config.toml");
        let mut cfg = hgl_ai_config::Config::new("test-host");
        cfg.models = models();
        cfg.hub.url = url.clone();
        cfg.hub.token_file = token_file.display().to_string();
        // Seat locks and the host id stay in the scratch directory.
        cfg.paths.data_dir = dir.0.join("data").display().to_string();
        cfg.paths.work_root = dir.0.join("work").display().to_string();
        cfg.save(&config).unwrap();
        Hub {
            inner,
            url,
            dir,
            config,
        }
    }

    fn port(&self) -> u16 {
        self.inner.port()
    }

    fn stop(&mut self) {
        self.inner.stop();
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_hgl-ai"));
        c.arg("--config")
            .arg(&self.config)
            .args(args)
            .env("XDG_CONFIG_HOME", self.dir.0.join("xdg"))
            // These tests are the tool outside a bridge turn, even when the suite runs
            // inside one (hgl-ai#475).
            .env_remove("HGL_AI_SEAT")
            .env_remove("HGL_AI_CONFIG")
            .env_remove("HGL_AI_HUB_CREDENTIAL")
            .env_remove("HGL_AI_TURN")
            .env_remove("HGL_AI_NOTE_ENDPOINT")
            .env_remove("HGL_AI_NOTE_TOKEN")
            .env_remove("HGL_AI_TASK_DIR")
            .env_remove("HGL_AI_ROLE")
            .env(hgl_ai_config::install::TEST_BUNDLED_PROFILE, "1");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).stdin(Stdio::null()).output().unwrap()
    }

    fn run_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut c = self
            .cmd(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        c.wait_with_output().unwrap()
    }

    fn install_configured_gh(&self, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let mut cfg = hgl_ai_config::Config::load(&self.config).unwrap();
        let token = self.dir.0.join("test-token");
        std::fs::write(&token, "fixture").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        cfg.github.token_file = Some(token.display().to_string());
        cfg.github.merge_token_file = cfg.github.token_file.clone();
        cfg.save(&self.config).unwrap();
        let gh = self.dir.0.join("gh");
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn start_landing_helper(
        &self,
        repo: &str,
        head: &str,
        main: &str,
        operation: &serde_json::Value,
    ) -> Child {
        let mut child = self
            .cmd(&["gh", "approve-and-merge", repo, "7", head, main])
            .env("PATH", &self.dir.0)
            .env_remove("RUST_MIN_STACK")
            .stdout(Stdio::piped())
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        serde_json::to_writer(
            child.stdin.take().unwrap(),
            &serde_json::json!({"operation":operation,"json":false}),
        )
        .unwrap();
        child
    }

    fn token(&self) -> String {
        std::fs::read_to_string(self.dir.0.join("hub.token"))
            .unwrap()
            .trim()
            .to_string()
    }
}

#[cfg(feature = "integration-tests")]
struct ProcessGroup(Child);

#[cfg(feature = "integration-tests")]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let pgid = self.0.id() as i32;
        // SAFETY: this test spawned the supervisor as a new process-group leader.
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
        let _ = self.0.wait();
    }
}
#[cfg(feature = "integration-tests")]
fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[cfg(feature = "integration-tests")]
#[track_caller]
fn ok(o: &Output) -> String {
    assert_eq!(
        o.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        out(o),
        err(o)
    );
    out(o)
}

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_doctor_with_host_credential_skips_fleet_buckets() {
    use hgl_ai_proto::host::{ORDERS, consumer, subject};
    use std::os::unix::fs::PermissionsExt;

    let label = "test-host";
    let durable = consumer(label);
    let mut registry = Registry::default();
    let admin = registry.issue("test-admin", HubRole::Admin, false).unwrap();
    let host = registry
        .issue("test-host-host", HubRole::Host, false)
        .unwrap();
    let hub = Hub::start_users("host-doctor", &admin, &Auth::Accounts(&registry)).unwrap();
    ok(&hub.run(&["init"]));
    // The installed path is missing. Only the process override identifies this user.
    let installed = hub.dir.0.join("hub.token");
    std::fs::remove_file(&installed).unwrap();
    let override_path = hub.dir.0.join("agent.cred");
    std::fs::write(&override_path, &host).unwrap();
    std::fs::set_permissions(&override_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let doctor = |hub: &Hub, use_override: bool| {
        let mut cmd = hub.cmd(&["--json", "doctor", "--local"]);
        if use_override {
            cmd.env(hgl_ai_config::CREDENTIAL_ENV, "~/agent.cred");
        }
        let output = cmd.env("HOME", &hub.dir.0).output().unwrap();
        let checks: Vec<serde_json::Value> =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{}", err(&output)));
        let check = |name: &str| checks.iter().find(|c| c["name"] == name).unwrap();
        assert_eq!(check("token")["level"], "ok", "{checks:?}");
        assert!(
            check("token")["detail"]
                .as_str()
                .unwrap()
                .contains("test-host-host (host)")
        );
        assert!(
            !checks.iter().any(|c| c["name"] == "builder recipe tools"),
            "{checks:?}"
        );
        check("hub").clone()
    };

    let missing = doctor(&hub, true);
    assert_eq!(missing["level"], "fail", "{missing}");
    assert!(missing["detail"].as_str().unwrap().contains(&durable));
    let fix = missing["fix"].as_str().unwrap();
    assert!(
        fix.contains("hub admin")
            && fix.contains("hgl-ai init")
            && fix.contains("on the hub with its server configuration"),
        "{fix}"
    );

    let js = nats_for(&hub, &admin).await;
    let stream = js.get_stream(ORDERS).await.unwrap();
    // The right name and filter count are insufficient if one route is wrong.
    stream
        .create_consumer(async_nats::jetstream::consumer::pull::Config {
            durable_name: Some(durable.clone()),
            filter_subjects: vec![subject(label, false), subject("other", true)],
            ..Default::default()
        })
        .await
        .unwrap();
    let wrong = doctor(&hub, true);
    assert_eq!(wrong["level"], "fail", "{wrong}");
    assert!(wrong["detail"].as_str().unwrap().contains(&durable));
    assert_eq!(wrong["fix"], missing["fix"]);
    stream.delete_consumer(&durable).await.unwrap();

    let bus = Bus::connect_with(&hub.url, parse_credential(&admin).unwrap())
        .await
        .unwrap();
    bus.provision_host(label).await.unwrap();
    for restart in [false, true] {
        js.publish(subject(label, restart), "pending".into())
            .await
            .unwrap()
            .await
            .unwrap();
    }
    assert_eq!(doctor(&hub, true)["level"], "ok");
    std::fs::rename(&override_path, &installed).unwrap();
    assert_eq!(doctor(&hub, false)["level"], "ok");
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.host = "other".into();
    cfg.save(&hub.config).unwrap();
    let mismatch = doctor(&hub, false);
    assert_eq!(mismatch["level"], "fail");
    assert!(
        mismatch["fix"]
            .as_str()
            .unwrap()
            .contains("other-host credential")
    );

    let single = Hub::start_users("host-single", &host, &Auth::Users(&registry)).unwrap();
    std::fs::set_permissions(
        single.dir.0.join("hub.token"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let layout = doctor(&single, false);
    assert_eq!(layout["level"], "fail");
    assert!(
        layout["fix"]
            .as_str()
            .unwrap()
            .contains("one account per role")
    );
    for check in [mismatch, layout] {
        assert!(!check["fix"].as_str().unwrap().contains("hgl-ai init"));
    }
    let info = stream.consumer_info(&durable).await.unwrap();
    assert_eq!(
        (
            info.num_pending,
            info.num_ack_pending,
            info.delivered.consumer_sequence
        ),
        (2, 0, 0)
    );
    let log = std::fs::read_to_string(hub.inner.log_path().unwrap()).unwrap();
    for line in log
        .lines()
        .filter(|s| s.to_ascii_lowercase().contains("permission"))
    {
        assert!(
            !line.contains("HGL_HOSTS") && !line.contains("HGL_BUILD"),
            "{line}"
        );
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tree_remove_deregisters_missing_and_forget_is_admin_scoped() {
    use hgl_ai_proto::{Seat, TaskKey, TreeRecord};
    use hgl_ai_tree::testing::{git, remote};
    use hgl_ai_tree::{Create, Trees};

    for accounts in [false, true] {
        let mut registry = Registry::default();
        let admin = registry.issue("test-admin", HubRole::Admin, false).unwrap();
        let seat_credential = registry.issue("test-seat", HubRole::Seat, false).unwrap();
        let auth = if accounts {
            Auth::Accounts(&registry)
        } else {
            Auth::Users(&registry)
        };
        let Some(hub) = Hub::start_users("tree-remove", &seat_credential, &auth) else {
            return;
        };
        let write = |name: &str, credential: &str| {
            let file = hub.dir.0.join(name);
            std::fs::write(&file, credential).unwrap();
            file
        };
        let admin_cred = write("admin.cred", &admin);
        let seat_cred = write("seat.cred", &seat_credential);
        ok(&hub
            .cmd(&["init"])
            .env("HGL_AI_HUB_CREDENTIAL", &admin_cred)
            .output()
            .unwrap());
        let run_as = |cred: &Path, args: &[&str]| {
            hub.cmd(args)
                .env("HGL_AI_HUB_CREDENTIAL", cred)
                .env("GIT_CONFIG_GLOBAL", hub.dir.0.join("gitconfig"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap()
        };

        let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
        cfg.github.clone_url = format!("{}/{{repo}}.git", hub.dir.0.display());
        cfg.limits.min_free_gb = 0;
        cfg.save(&hub.config).unwrap();
        let g = git(&hub.dir.0);
        remote(&g, &hub.dir.0, "demo");
        // `Trees::new` reads the host's install profile (hgl-ai#1871).
        let layout = hgl_ai_tree::Layout::new(cfg.work_root().unwrap()).unwrap();
        let trees = Trees::with(layout, &cfg.host, &cfg.github, g);
        let seat = Seat::new("w1").unwrap();
        let task = |issue| TaskKey {
            repo: "demo".into(),
            issue,
        };
        let create = |issue| {
            trees
                .create(
                    &seat,
                    &task(issue),
                    &Create::Implement {
                        title: format!("Task {issue}"),
                        base: None,
                    },
                )
                .unwrap()
        };
        let live = create(1);
        std::fs::write(live.dir.join("src/wip.txt"), "keep me\n").unwrap();
        let missing = create(2);
        std::fs::remove_dir_all(&missing.dir).unwrap();

        let admin_bus = Bus::connect_with(&hub.url, parse_credential(&admin).unwrap())
            .await
            .unwrap();
        admin_bus.tree_put(&live.record).await.unwrap();
        admin_bus.tree_put(&missing.record).await.unwrap();
        let retired = |host: &str| TreeRecord {
            host: host.into(),
            seat: Seat::new("w2").unwrap(),
            task: task(3),
            review: false,
            path: format!("work/w2/{host}-demo-3"),
            branch: Some("codex/q3-retired".into()),
            created_at: "20261201T000000Z".into(),
            size_bytes: 88,
            families: vec![],
            class: None,
            class_seq: None,
            class_stream: None,
            created_stream: None,
            seq: Some(3),
            notes_stream: None,
            handoff_seq: Some(3),
            assign_seq: None,
            assign_done_stream: None,
            assign_done_seq: Some(3),
            sequence_start: None,
        };
        for rec in [
            retired("retired-host"),
            retired("other-host"),
            retired("live-host"),
        ] {
            admin_bus.tree_put(&rec).await.unwrap();
        }
        admin_bus
            .host_put(&HostRecord {
                policy: Default::default(),
                power: Default::default(),
                host: "live-host".into(),
                seats: vec![],
                memcap_gb: 32,
                work_root_free_gb: 100,
                min_free_gb: None,
                free_measured: false,
                updated_at: hgl_ai_proto::utc_now_stamp(),
                bridge: None,
                accounts_capable: true,
                seat_builds: None,
            })
            .await
            .unwrap();

        let forget = [
            "tree",
            "forget",
            "--host",
            "retired-host",
            "w2",
            "demo",
            "3",
        ];
        let refused = run_as(&seat_cred, &forget);
        assert_eq!(refused.status.code(), Some(1), "{}", out(&refused));
        assert!(
            err(&refused).contains("administrator credential"),
            "{}",
            err(&refused)
        );
        let Some(Credential::Nkey { seed, .. }) = parse_credential(&seat_credential).unwrap()
        else {
            panic!("expected an NKey");
        };
        let bare_cred = write("bare.cred", &seed);
        let forged = Credential::render_nkey("test-seat", "admin", &seed);
        let forged_cred = write("forged.cred", &forged);
        for cred in [&bare_cred, &forged_cred] {
            let refused = run_as(cred, &forget);
            assert_eq!(refused.status.code(), Some(1), "{}", out(&refused));
            assert!(
                err(&refused).contains("administrator credential"),
                "{}",
                err(&refused)
            );
        }
        assert!(
            admin_bus
                .trees()
                .await
                .unwrap()
                .contains(&retired("retired-host"))
        );

        let local = run_as(
            &admin_cred,
            &["tree", "forget", "--host", "test-host", "w1", "demo", "2"],
        );
        assert_eq!(local.status.code(), Some(1));
        assert!(err(&local).contains("use `tree remove`"), "{}", err(&local));
        assert!(admin_bus.trees().await.unwrap().contains(&missing.record));
        let live_host = run_as(
            &admin_cred,
            &["tree", "forget", "--host", "live-host", "w2", "demo", "3"],
        );
        assert_eq!(live_host.status.code(), Some(1));
        assert!(
            err(&live_host).contains("live bridge"),
            "{}",
            err(&live_host)
        );
        assert!(
            admin_bus
                .trees()
                .await
                .unwrap()
                .contains(&retired("live-host"))
        );

        // An unrelated malformed record cannot block either exact-key deregistration.
        nats_for(&hub, &admin)
            .await
            .get_key_value("HGL_TREES")
            .await
            .unwrap()
            .put("unrelated.bad", "not JSON".into())
            .await
            .unwrap();

        let forgotten = run_as(
            &admin_cred,
            &[
                "--json",
                "tree",
                "forget",
                "--host",
                "retired-host",
                "w2",
                "demo",
                "3",
            ],
        );
        let value: serde_json::Value = serde_json::from_str(&ok(&forgotten)).unwrap();
        assert_eq!(value["key"], "retired-host.w2.demo-3");
        assert_eq!(value["deregistered"], true);
        let held = admin_bus.trees().await.unwrap();
        assert!(!held.contains(&retired("retired-host")));
        assert!(
            held.contains(&retired("other-host")),
            "only the named host is forgotten"
        );

        let removed = run_as(&seat_cred, &["--json", "tree", "remove", "w1", "demo", "2"]);
        let value: serde_json::Value = serde_json::from_str(&ok(&removed)).unwrap();
        assert_eq!(value["key"], "test-host.w1.demo-2");
        assert_eq!(value["deregistered"], true);
        assert_eq!(value["freed_bytes"], 0);
        assert!(value["salvage"].is_null());
        assert!(!missing.dir.exists());
        assert!(!admin_bus.trees().await.unwrap().contains(&missing.record));
        let again = run_as(&seat_cred, &["tree", "remove", "w1", "demo", "2"]);
        assert_eq!(again.status.code(), Some(1));

        let removed = run_as(
            &admin_cred,
            &["--json", "tree", "remove", "w1", "demo", "1"],
        );
        let value: serde_json::Value = serde_json::from_str(&ok(&removed)).unwrap();
        assert_eq!(value["deregistered"], true);
        assert!(
            !value["salvage"].is_null(),
            "a live directory keeps the salvage path"
        );
        assert!(!live.dir.exists());
        assert_eq!(
            std::fs::read_dir(hub.dir.0.join("work/salvage"))
                .unwrap()
                .count(),
            1
        );
        let held = admin_bus.trees().await.unwrap();
        assert!(!held.contains(&live.record));
        assert!(held.contains(&retired("other-host")));
        assert!(held.contains(&retired("live-host")));
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn train_order_cli_recovers_bad_state_and_reports_lock_contention() {
    let Some(hub) = Hub::start("train-order") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    bus.state_put("train.order.alpha", "not-an-order")
        .await
        .unwrap();
    let held = hgl_ai_gh::lock::LandLock::acquire(&bus, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let blocked = hub.run(&["gh", "train", "order", "alpha", "set", "7", "3"]);
    assert_eq!(blocked.status.code(), Some(3), "{}", err(&blocked));
    held.release().await;
    assert_eq!(
        ok(&hub.run(&["gh", "train", "order", "alpha", "set", "7", "3"])).trim(),
        "7 3"
    );
    assert_eq!(
        ok(&hub.run(&["gh", "train", "order", "alpha", "show"])).trim(),
        "7 3"
    );
}

/// `hgl-ai init`, the system installer's upgrade step, retires the viewer's consumers on
/// `HGL_TREES`, which it no longer reads (hgl-ai#173), and leaves the fleet's alone.
#[cfg(feature = "integration-tests")]
#[test]
fn init_retires_the_viewers_tree_consumers() {
    let Some(hub) = Hub::start("retire") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let token = std::fs::read_to_string(hub.dir.0.join("hub.token")).unwrap();
    let url = hub.url.clone();
    let rt = tokio::runtime::Runtime::new().unwrap();
    // Which of the two consumers are there.
    let there = |js: &async_nats::jetstream::Context| {
        rt.block_on(async {
            let s = js.get_stream("KV_HGL_TREES").await.unwrap();
            let mut out = Vec::new();
            for n in ["fleet", "page"] {
                if s.consumer_info(n).await.is_ok() {
                    out.push(n);
                }
            }
            out
        })
    };
    let js = rt.block_on(async {
        let c = async_nats::ConnectOptions::with_token(token.trim().into())
            .connect(url.as_str())
            .await
            .unwrap();
        let js = async_nats::jetstream::new(c);
        let s = js.get_stream("KV_HGL_TREES").await.unwrap();
        for (name, deliver) in [
            ("page", format!("{}.p", hgl_ai_proto::VIEWER_INBOX)),
            ("fleet", "_INBOX.build-1.w".to_string()),
        ] {
            s.create_consumer(async_nats::jetstream::consumer::push::Config {
                name: Some(name.into()),
                durable_name: (name == "page").then(|| name.into()),
                deliver_subject: deliver,
                inactive_threshold: Duration::from_secs(60),
                ..Default::default()
            })
            .await
            .unwrap();
        }
        js
    });
    assert_eq!(there(&js), ["fleet", "page"]);
    let o = hub.run(&["init"]);
    ok(&o);
    assert!(
        err(&o).contains("retired the viewer's consumers: KV_HGL_TREES/page"),
        "{}",
        err(&o)
    );
    assert_eq!(there(&js), ["fleet"]);
}

#[test]
#[cfg(feature = "integration-tests")]
fn automatic_ready_with_invalid_coordinator_is_never_published() {
    let Some(hub) = Hub::start("invalid-ready-route") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.github.coord_seat = "bad seat".into();
    cfg.github.repos = vec!["automatic".into(), "manual".into()];
    cfg.github.review_pools.insert(
        "automatic".into(),
        hgl_ai_config::ReviewPool {
            seats: vec![Seat::new("r1").unwrap()],
            ..Default::default()
        },
    );
    cfg.save(&hub.config).unwrap();
    let head = "a".repeat(40);
    let open_pr = serde_json::json!({
        "number": 7, "state": "open", "merged": false, "draft": false,
        "mergeable": true, "mergeable_state": "clean", "merge_commit_sha": null,
        "head": { "sha": head, "ref": "work" }, "base": { "ref": "main" }
    });
    hub.install_configured_gh(&format!("#!/bin/sh\nprintf '%s\\n' '{open_pr}'\n"));

    let send = |kind: &str, to: &str, repo: &str| {
        hub.cmd(&[
            "note",
            "send",
            "--from",
            "w1",
            "--to",
            to,
            "--kind",
            kind,
            "--repo",
            repo,
            "--issue",
            "7",
            "--head",
            &head,
            "--body",
            &format!("Ready: {repo}#7"),
        ])
        .env("PATH", &hub.dir.0)
        .env("HGL_AI_ROLE", "implementor")
        .output()
        .unwrap()
    };
    for to in ["coord", "all", "controller"] {
        let refused = send("ready", to, "automatic");
        assert_eq!(refused.status.code(), Some(1), "recipient {to}");
        assert!(
            err(&refused).contains("github.coord_seat"),
            "{}",
            err(&refused)
        );
    }
    // The first broker sequence proves none of the refused notes was published.
    assert_eq!(ok(&send("ready", "controller", "manual")), "seq 1\n");
    assert_eq!(ok(&send("note", "controller", "automatic")), "seq 2\n");
}

#[test]
#[cfg(feature = "integration-tests")]
fn note_send_requires_proto19_review_receipts() {
    let Some(hub) = Hub::start("review-receipts") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let body = include_str!("../../gh/tests/fixtures/receipt.json");
    let mut review: serde_json::Value = serde_json::from_str(body).unwrap();
    let head = review["head"].as_str().unwrap().to_owned();
    let task_dir = hub.dir.0.join("review-task");
    let send = |to: &str, issue: &str, head: &str, body: &str| {
        hub.cmd(&[
            "note", "send", "--from", "r1", "--to", to, "--kind", "receipt", "--repo", "alpha",
            "--issue", issue, "--head", head, "--body", body,
        ])
        .env("HGL_AI_TASK_DIR", &task_dir)
        .stdin(Stdio::null())
        .output()
        .unwrap()
    };
    let result = hub
        .cmd(&[
            "note",
            "send",
            "--from",
            "r1",
            "--to",
            "controller",
            "--kind",
            "receipt",
            "--head",
            &head,
            "--body",
            &body.replace("alpha", "alpha..test"),
        ])
        .env("HGL_AI_TASK_DIR", &task_dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(
        err(&result).contains("bare repository name"),
        "{}",
        err(&result)
    );

    for bad in [
        "[kimi] Receipt: alpha#7 clean".to_owned(),
        r#"{"repo":"alpha","pr":7"#.to_owned(),
        r#"{"repo":"alpha","pr":7}"#.to_owned(),
        body.replace("clean", "maybe"),
    ] {
        for to in ["controller", "coord", "w1"] {
            let result = send(to, "7", &head, &bad);
            assert_eq!(result.status.code(), Some(1));
            assert!(err(&result).contains("PROTO-19 JSON"), "{}", err(&result));
        }
    }

    review["main"] = "short".into();
    let result = send("controller", "7", &head, &review.to_string());
    assert_eq!(result.status.code(), Some(1));
    assert!(err(&result).contains("mismatched task, reviewer, head, main or model"));
    assert_eq!(ok(&send("controller", "7", &head, body)), "seq 1\n");
    assert_eq!(
        ok(&send(
            "controller",
            "7",
            &head,
            &format!("```json\n{body}```")
        )),
        "seq 2\n"
    );

    let tip = "b".repeat(40);
    let batch = serde_json::json!({
        "repo": "alpha", "batch": 12, "main": "a".repeat(40), "tip": tip,
        "reviewer": "r1", "family": "kimi", "model": "kimi-test",
        "members": [{"pr": 7, "head": head, "verdict": "clean", "evidence": "Tests passed"}]
    });
    assert_eq!(
        ok(&send("controller", "8", &tip, &batch.to_string())),
        "seq 3\n"
    );
    let result = send("controller", "7", &tip, &batch.to_string());
    assert_eq!(result.status.code(), Some(1));
    assert!(err(&result).contains("batch review receipt has invalid or mismatched"));

    std::fs::create_dir(&task_dir).unwrap();
    std::fs::write(
        task_dir.join("task.json"),
        serde_json::json!({
            "seat": "r1", "repo": "alpha", "issue": 650, "review": true, "head": head,
            "base": "origin/main", "start": head, "created_at": "x"
        })
        .to_string(),
    )
    .unwrap();
    let mut review: serde_json::Value = serde_json::from_str(body).unwrap();
    review["pr"] = 647.into();
    let result = send("controller", "647", &head, &review.to_string());
    assert_eq!(result.status.code(), Some(1));
    assert!(
        err(&result).contains("receipt names #647, but the current review task is for PR #650")
    );
    review["pr"] = 650.into();
    assert_eq!(
        ok(&send("controller", "650", &head, &review.to_string())),
        "seq 4\n"
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn hub_startup_provisioning_restores_bridge_and_builder_registration() {
    use std::os::unix::process::CommandExt;

    for accounts in [false, true] {
        let mut registry = Registry::default();
        let admin = registry.issue("test-admin", HubRole::Admin, false).unwrap();
        let seat = registry.issue("test-seat", HubRole::Seat, false).unwrap();
        let builder = registry
            .issue("test-builder", HubRole::Builder, false)
            .unwrap();
        let auth = if accounts {
            Auth::Accounts(&registry)
        } else {
            Auth::Users(&registry)
        };
        let Some(nats_bin) = hgl_ai_test_hub::nats_server(cfg!(feature = "integration-tests"))
        else {
            return;
        };
        let Some(mut hub) = Hub::start_conf("startup-provisioning", &admin, |dir| {
            let store = dir.join("store");
            std::fs::create_dir_all(&store).unwrap();
            render_conf("127.0.0.1", 0, &store, &auth)
        }) else {
            return;
        };
        ok(&hub.run(&["init"]));

        let bridge = Bus::connect_with(&hub.url, parse_credential(&seat).unwrap())
            .await
            .unwrap();
        let builder_bus = Bus::connect_with(&hub.url, parse_credential(&builder).unwrap())
            .await
            .unwrap();
        let host = HostRecord {
            policy: Default::default(),
            power: Default::default(),
            host: "build-1".into(),
            seats: vec![],
            memcap_gb: 64,
            work_root_free_gb: 812,
            min_free_gb: None,
            free_measured: false,
            updated_at: "20261204T090000Z".into(),
            bridge: Some(hgl_ai_proto::BridgeInstance {
                running_version: String::new(),
                running_commit: None,
                started_at: String::new(),
                id: "machine.instance".into(),
                pid: 1234,
                upgrading: false,
                draining_since: None,
            }),
            accounts_capable: true,
            seat_builds: None,
        };
        let builder_record = hgl_ai_proto::build::BuilderRecord {
            running_version: String::new(),
            running_commit: None,
            started_at: String::new(),
            pid: None,
            projected_bases: false,
            measurement_jobs: false,
            recipe_schema: None,
            power: Default::default(),
            label: "lab1".into(),
            inbox: hgl_ai_proto::build::builder_inbox("lab1").unwrap(),
            platform: hgl_ai_proto::build::Platform::Linux,
            arch: "x86_64".into(),
            image_digest: None,
            executor: "local".into(),
            proxy: None,
            reachable: true,
            reason: None,
            state: "active".into(),
            slots: 1,
            queue: None,
            change_slots: Vec::new(),
            busy: 0,
            free_gb: Some(500),
            toolchains: Default::default(),
            missing_toolchains: Default::default(),
            sdks: None,
            hgraph_sdk_tags: None,
            provisions: Default::default(),
            updated_at: "20261204T090000Z".into(),
            restarts: None,
            outgoing: None,
            waiting: None,
            takeover_pending: false,
            step_mode: None,
            remote_boot: None,
            restart_window: None,
        };
        bridge.host_put(&host).await.unwrap();
        builder_bus.builder_put(&builder_record).await.unwrap();

        hub.stop();
        std::fs::write(
            hub.dir.0.join("nats.conf"),
            render_conf("127.0.0.1", hub.port(), &hub.dir.0.join("store"), &auth),
        )
        .unwrap();
        let supervisor_log = hub.dir.0.join(format!("supervisor-{accounts}.log"));
        let log = std::fs::File::create(&supervisor_log).unwrap();
        let mut command = hub.cmd(&[
            "server",
            "run",
            "--nats-server",
            &nats_bin.display().to_string(),
            "--nats-conf",
            &hub.dir.0.join("nats.conf").display().to_string(),
        ]);
        command
            .process_group(0)
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log));
        let mut supervisor = ProcessGroup(command.spawn().unwrap());

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (host_result, builder_result) = tokio::join!(
                bridge.host_put(&host),
                builder_bus.builder_put(&builder_record)
            );
            if host_result.is_ok() && builder_result.is_ok() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "re-registration failed on accounts={accounts}: bridge {host_result:?}; builder {builder_result:?}\n{}",
                std::fs::read_to_string(&supervisor_log).unwrap_or_default()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(supervisor.0.try_wait().unwrap().is_none());

        let admin_js = nats_for(&hub, &admin).await;
        let config = admin_js
            .get_stream("KV_HGL_HOSTS")
            .await
            .unwrap()
            .cached_info()
            .config
            .clone();
        assert_eq!(
            config.storage,
            async_nats::jetstream::stream::StorageType::Memory
        );
        assert_eq!(config.max_age, Duration::from_secs(120));
        assert_eq!(config.max_messages_per_subject, 1);
        assert_eq!(config.description.as_deref(), Some("hgl-ai live hosts"));
        let admin_bus = Bus::connect_with(&hub.url, parse_credential(&admin).unwrap())
            .await
            .unwrap();
        assert_eq!(admin_bus.hosts().await.unwrap(), vec![host]);
        assert_eq!(admin_bus.builders().await.unwrap(), vec![builder_record]);

        admin_js.delete_key_value("HGL_HOSTS").await.unwrap();
        let credential = parse_credential(&seat).unwrap().unwrap();
        let Credential::Nkey { seed, .. } = credential else {
            unreachable!()
        };
        let inbox = parse_credential(&seat)
            .unwrap()
            .unwrap()
            .inbox_prefix()
            .unwrap();
        let client = async_nats::ConnectOptions::with_nkey(seed)
            .custom_inbox_prefix(inbox)
            .connect(&hub.url)
            .await
            .unwrap();
        let writer_js = if accounts {
            async_nats::jetstream::with_prefix(client, hgl_ai_proto::HUB_API_PREFIX)
        } else {
            async_nats::jetstream::new(client)
        };
        let created = writer_js
            .create_key_value(async_nats::jetstream::kv::Config {
                bucket: "HGL_HOSTS".into(),
                storage: async_nats::jetstream::stream::StorageType::Memory,
                history: 1,
                max_age: Duration::ZERO,
                ..Default::default()
            })
            .await;
        assert!(created.is_err(), "a host writer created HGL_HOSTS");
        assert!(admin_js.get_key_value("HGL_HOSTS").await.is_err());
    }
}

#[cfg(feature = "integration-tests")]
#[test]
fn notes_send_wait_peek() {
    let Some(hub) = Hub::start("notes") else {
        return;
    };
    assert_eq!(
        ok(&hub.run(&["init"])),
        "provisioned HGL_ORDERS HGL_MANAGEMENT HGL_NOTES HGL_ROUTING HGL_OWNER HGL_USAGE_LOG HGL_STATE HGL_HOSTS HGL_TREES HGL_LOCKS HGL_ENDED HGL_THREADS HGL_METRICS HGL_CONSOLE HGL_SLACK HGL_SCREEN HGL_CAPS HGL_PRECHECK HGL_PRECHECK_REQUESTS HGL_PRECHECK_RUNS HGL_USAGE HGL_BUILD HGL_VERDICTS HGL_TIMERS\n"
    );
    let json: serde_json::Value = serde_json::from_str(&ok(&hub.run(&["--json", "init"]))).unwrap();
    assert!(
        json["provisioned"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "HGL_VERDICTS")
    );

    let sent = ok(&hub.run(&[
        "note", "send", "--from", "w1", "--to", "claude", "--kind", "note", "--body", "first",
    ]));
    assert_eq!(sent, "seq 1\n");
    let mut env_from = hub.cmd(&[
        "note",
        "send",
        "--to",
        "claude",
        "--kind",
        "question",
        "--body-file",
        "-",
    ]);
    env_from
        .env("HGL_AI_SEAT", "w2")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut child = env_from.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"from stdin\n")
        .unwrap();
    assert_eq!(ok(&child.wait_with_output().unwrap()), "seq 2\n");

    // Peeks spend no delivery, however many (hgl-ai#5, Carbon's check 3).
    for _ in 0..7 {
        ok(&hub.run(&["note", "peek", "claude"]));
    }
    let peeked = ok(&hub.run(&["note", "peek", "claude"]));
    let lines: Vec<&str> = peeked.lines().collect();
    assert_eq!(lines.len(), 4, "{peeked}");
    assert!(
        lines[0].starts_with("--- seq=1 from=w1 kind=note at "),
        "{peeked}"
    );
    assert_eq!(lines[1], "first");
    assert!(
        lines[2].starts_with("--- seq=2 from=w2 kind=question at "),
        "{peeked}"
    );
    assert_eq!(lines[3], "from stdin");

    let waited = ok(&hub.run(&["--json", "note", "wait", "claude", "--timeout", "5s"]));
    let notes: Vec<serde_json::Value> = waited
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(notes.len(), 2);
    assert_eq!(
        (notes[0]["seq"].as_u64(), notes[0]["delivered"].as_u64()),
        (Some(1), Some(1)),
        "the peeks spent no delivery"
    );
    assert_eq!(notes[1]["body"], "from stdin\n");

    let empty = hub.run(&["note", "wait", "claude", "--timeout", "1s"]);
    assert_eq!(empty.status.code(), Some(3), "{}", err(&empty));
    assert_eq!(out(&empty), "");
    assert!(
        err(&empty).contains("no note for claude within 1s"),
        "{}",
        err(&empty)
    );

    let bad = hub.run(&[
        "note", "send", "--from", "w1", "--to", "claude", "--kind", "ready", "--body", "x",
    ]);
    assert_eq!(bad.status.code(), Some(1));
    assert!(err(&bad).contains("needs a full head"), "{}", err(&bad));
    let usage = hub.run(&[
        "note", "send", "--from", "w1", "--to", "claude", "--kind", "note",
    ]);
    assert_eq!(usage.status.code(), Some(2), "a body is required");

    let screen = ok(&hub.run(&[
        "note", "send", "--from", "screen", "--to", "claude", "--kind", "answer", "--body", "seen",
    ]));
    assert_eq!(screen, "seq 3\n");
    let peeked = ok(&hub.run(&["note", "peek", "claude"]));
    assert!(
        peeked.contains("--- seq=3 from=screen kind=answer at "),
        "{peeked}"
    );
}

#[cfg(feature = "integration-tests")]
#[test]
fn bridged_seats_refuse_interactive_waits() {
    let Some(hub) = Hub::start("bridged") else {
        return;
    };
    ok(&hub.run(&["init"]));
    assert_eq!(ok(&hub.run(&["hosts"])), "");
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token()))
            .await
            .unwrap();
        bus.host_put(&HostRecord {
            policy: Default::default(),
            power: Default::default(),
            host: "build-1".into(),
            seats: vec![SeatRecord {
                profile: None,
                seat: Seat::new("w3").unwrap(),
                role: Role::Implementor,
                runtime: Runtime::Codex,
                family: Family::Gpt,
                model: "gpt-6.1-sol".into(),
                effort: None,
                turn: None,
                held: None,
                activity: None,
            }],
            memcap_gb: 64,
            work_root_free_gb: 812,
            min_free_gb: None,
            free_measured: false,
            updated_at: "20261127T083000Z".into(),
            bridge: None,
            accounts_capable: false,
            seat_builds: None,
        })
        .await
        .unwrap();
    });
    assert_eq!(
        ok(&hub.run(&["hosts"])),
        "build-1 at 20261127T083000Z memcap 64G free 812 GB: w3 implementor/codex/gpt-6.1-sol\n"
    );
    let rec: serde_json::Value =
        serde_json::from_str(ok(&hub.run(&["--json", "hosts"])).trim()).unwrap();
    assert_eq!(rec["seats"][0]["seat"], "w3");

    for sub in ["wait", "peek"] {
        let refused = hub.run(&["note", sub, "w3"]);
        assert_eq!(refused.status.code(), Some(1), "{sub}");
        assert!(
            err(&refused).contains("served by the bridge on host build-1"),
            "{}",
            err(&refused)
        );
    }
    let forced = hub.run(&["note", "wait", "w3", "--timeout", "1s", "--force"]);
    assert_eq!(forced.status.code(), Some(3), "{}", err(&forced));
    assert!(
        err(&forced)
            .contains("warning: --force: receiving for seat w3 without its lock and lease seat.w3"),
        "{}",
        err(&forced)
    );

    // A held seat lease refuses too, with no host record (a bridge between the two).
    let lease = rt.block_on(async {
        let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token()))
            .await
            .unwrap();
        bus.lock_acquire("seat.w4", "build-2 pid 7 (bridge)")
            .await
            .unwrap()
    });
    for sub in ["wait", "peek"] {
        let refused = hub.run(&["note", sub, "w4"]);
        assert_eq!(refused.status.code(), Some(1), "{sub}");
        assert!(
            err(&refused)
                .contains("seat w4 is held by build-2 pid 7 (bridge) (lease seat.w4 since"),
            "{}",
            err(&refused)
        );
    }
    let forced = hub.run(&["note", "wait", "w4", "--timeout", "1s", "--force"]);
    assert_eq!(forced.status.code(), Some(3), "{}", err(&forced));
    rt.block_on(lease.release()).unwrap();
    let free = hub.run(&["note", "wait", "w4", "--timeout", "1s"]);
    assert_eq!(free.status.code(), Some(3), "{}", err(&free));
}

/// `note wait` holds the seat lease while it waits, and gives it up when it returns, a
/// note or a signal ending it (PROTO-6).
#[cfg(feature = "integration-tests")]
#[test]
fn an_interactive_wait_holds_the_seat_lease() {
    let Some(hub) = Hub::start("held") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let bus = rt.block_on(async {
        hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token()))
            .await
            .unwrap()
    });
    let holder = || {
        rt.block_on(bus.lock_get("seat.w5"))
            .unwrap()
            .map(|r| r.holder)
    };
    let spawn_wait = || {
        hub.cmd(&["note", "wait", "w5", "--timeout", "60s"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let held_by = |c: &Child| {
        let want = format!("test-host pid {} (note wait) id ", c.id());
        let end = Instant::now() + Duration::from_secs(20);
        while !holder().is_some_and(|h| h.starts_with(&want)) {
            assert!(
                Instant::now() < end,
                "the wait took no lease: {:?}",
                holder()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        holder().unwrap()
    };

    let waiting = spawn_wait();
    held_by(&waiting);
    // The seat's lock on this host refuses a second receive here (PROTO-6).
    let refused = hub.run(&["note", "peek", "w5"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        err(&refused).contains(&format!(
            "seat w5 is served on this host by pid {}",
            waiting.id()
        )),
        "{}",
        err(&refused)
    );
    ok(&hub.run(&[
        "note", "send", "--from", "claude", "--to", "w5", "--kind", "note", "--body", "go",
    ]));
    let done = waiting.wait_with_output().unwrap();
    assert!(ok(&done).ends_with("go\n"), "{}", out(&done));
    assert_eq!(holder(), None, "released when the wait returns");

    // Interrupted, it gives the lease up too.
    let waiting = spawn_wait();
    held_by(&waiting);
    let pid = waiting.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-INT", &pid])
            .status()
            .unwrap()
            .success()
    );
    let done = waiting.wait_with_output().unwrap();
    assert_eq!(done.status.code(), Some(130), "{}", err(&done));
    assert_eq!(holder(), None, "released on SIGINT");

    // Killed with SIGKILL it releases nothing; the next wait of this host takes the lease
    // over at once instead of waiting for it to expire (Carbon's check 6).
    let mut waiting = spawn_wait();
    let stale = held_by(&waiting);
    waiting.kill().unwrap();
    waiting.wait().unwrap();
    assert_eq!(holder().as_deref(), Some(stale.as_str()));
    let again = hub.run(&["note", "wait", "w5", "--timeout", "1s"]);
    assert_eq!(again.status.code(), Some(3), "{}", err(&again));
    assert!(
        err(&again).contains(&format!("taking over the seat lease seat.w5 from {stale}")),
        "{}",
        err(&again)
    );
    assert_eq!(holder(), None, "released by the wait that took it over");
    // A holder of another machine that shares the label is not taken over.
    let other = format!("test-host pid 999999999 (note wait) id {}", "f".repeat(16));
    let lease = rt.block_on(bus.lock_acquire("seat.w5", &other)).unwrap();
    let refused = hub.run(&["note", "wait", "w5", "--timeout", "1s"]);
    assert_eq!(refused.status.code(), Some(1), "{}", err(&refused));
    assert!(err(&refused).contains(&format!("seat w5 is held by {other}")));
    rt.block_on(lease.release()).unwrap();
}

/// Closed stdout still returns unprinted deliveries and releases the receive lease.
#[cfg(all(unix, feature = "integration-tests"))]
#[test]
fn closed_stdout_note_receives_clean_up_before_exiting() {
    let Some(hub) = Hub::start("closed-stdout") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let bus = rt.block_on(async {
        hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token()))
            .await
            .unwrap()
    });
    let holder = |seat: &str| {
        rt.block_on(bus.lock_get(&format!("seat.{seat}")))
            .unwrap()
            .map(|r| r.holder)
    };
    for body in ["first", "second"] {
        ok(&hub.run(&[
            "note", "send", "--from", "w1", "--to", "w6", "--kind", "note", "--body", body,
        ]));
    }
    let closed = hub
        .cmd(&["note", "wait", "w6", "--timeout", "5s"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(closed_pipe()))
        .output()
        .unwrap();
    assert!(closed.status.success(), "{}", err(&closed));
    assert_eq!(holder("w6"), None, "wait released its lease");

    let retried = hub.run(&["note", "wait", "w6", "--timeout", "5s"]);
    let shown = ok(&retried);
    let first = shown.find("first").expect("first note redelivered");
    let second = shown.find("second").expect("second note redelivered");
    assert!(first < second, "{shown}");

    ok(&hub.run(&[
        "note", "send", "--from", "w1", "--to", "w7", "--kind", "note", "--body", "peeked",
    ]));
    let closed = hub
        .cmd(&["note", "peek", "w7"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(closed_pipe()))
        .output()
        .unwrap();
    assert!(closed.status.success(), "{}", err(&closed));
    assert_eq!(holder("w7"), None, "peek released its lease");
    assert!(ok(&hub.run(&["note", "peek", "w7"])).contains("peeked"));
}

/// Store one raw status record, as any writer of the owner stream could.
#[cfg(feature = "integration-tests")]
async fn store_status(hub: &Hub, payload: &[u8]) {
    let c = async_nats::ConnectOptions::with_token(hub.token())
        .connect(hub.url.as_str())
        .await
        .unwrap();
    async_nats::jetstream::new(c)
        .publish(
            hgl_ai_owner::event::status_subject(),
            payload.to_vec().into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
}

/// hgl-ai#721 (r6): `status list --periodic` as the binary, each case on a hub of its own
/// so no earlier record decides it. A stored array alone is a failed read (non-zero, empty
/// stdout), never `absent:`; metadata an ordinary read skips (`1e400`, 130 nested arrays)
/// leaves a report readable, matching or not. Integration tier (hgl-ai#305): three
/// `nats-server`s, which the recipe step `periodic-lookup-integration` declares, so a
/// missing broker fails rather than passes.
#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn periodic_lookup_outcomes_as_the_binary() {
    let interval = hgl_ai_proto::utc_stamp(chrono::Utc::now() - chrono::Duration::seconds(30));
    let heading = hgl_ai_proto::runbook::periodic_heading(&interval);
    let lookup = |hub: &Hub| hub.run(&["status", "list", "--periodic", &interval]);
    let report = |body: &str, extra: &str| {
        format!(
            r#"{{"v":1,"sender":"controller","at":"{}","x":{extra},"body":"{body}"}}"#,
            hgl_ai_proto::utc_now_stamp()
        )
    };

    // The array, alone, after a confirmed absence on the same empty stream.
    let Some(hub) = Hub::start("periodic-array") else {
        panic!("the integration tier needs nats-server on PATH");
    };
    ok(&hub.run(&["init"]));
    assert!(ok(&lookup(&hub)).starts_with("absent: "));
    store_status(&hub, br#"["landed"]"#).await;
    let o = lookup(&hub);
    assert_ne!(o.status.code(), Some(0), "stderr: {}", err(&o));
    assert_eq!(out(&o), "", "stderr: {}", err(&o));

    // Heavy ignored metadata: still a readable report.
    let deep = format!("{}{}", "[".repeat(130), "]".repeat(130));
    for (tag, extra) in [
        ("periodic-big", "1e400".to_string()),
        ("periodic-deep", deep),
    ] {
        let Some(hub) = Hub::start(tag) else {
            panic!("the integration tier needs nats-server on PATH");
        };
        ok(&hub.run(&["init"]));
        store_status(&hub, report("landed", &extra).as_bytes()).await;
        assert!(ok(&lookup(&hub)).starts_with("absent: "), "{tag}");
        store_status(&hub, report(&heading, &extra).as_bytes()).await;
        assert!(ok(&lookup(&hub)).starts_with("found: "), "{tag}");
    }
}

#[cfg(feature = "integration-tests")]
#[test]
fn state_commands() {
    let Some(hub) = Hub::start("state") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let missing = hub.run(&["state", "get", "prs"]);
    assert_eq!(
        (missing.status.code(), out(&missing).as_str()),
        (Some(1), "")
    );

    let rev = ok(&hub.run_stdin(&["state", "put", "prs", "-"], "# read 20261127T041100Z\n"));
    let r1: u64 = rev
        .trim()
        .strip_prefix("revision ")
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        ok(&hub.run(&["state", "get", "prs"])),
        "# read 20261127T041100Z\n"
    );
    let j: serde_json::Value =
        serde_json::from_str(&ok(&hub.run(&["--json", "state", "get", "prs"]))).unwrap();
    assert_eq!(j["revision"].as_u64(), Some(r1));

    let r1s = r1.to_string();
    ok(&hub.run(&["state", "put", "prs", "two", "--if-revision", &r1s]));
    let lost = hub.run(&["state", "put", "prs", "three", "--if-revision", &r1s]);
    assert_eq!(lost.status.code(), Some(3), "{}", err(&lost));
    assert!(
        err(&lost).contains("no longer at revision"),
        "{}",
        err(&lost)
    );
    let exists = hub.run(&["state", "put", "prs", "x", "--if-revision", "0"]);
    assert_eq!(exists.status.code(), Some(3));
    assert_eq!(ok(&hub.run(&["state", "get", "prs"])), "two\n");

    ok(&hub.run(&[
        "state",
        "append",
        "landed.log",
        "20261127T080000Z hgl-compiler #1 aaa",
    ]));
    ok(&hub.run_stdin(
        &["state", "append", "landed.log", "-"],
        "20261127T080100Z hgl-compiler #2 bbb\n",
    ));
    assert_eq!(
        ok(&hub.run(&["state", "get", "landed.log"])),
        "20261127T080000Z hgl-compiler #1 aaa\n20261127T080100Z hgl-compiler #2 bbb\n"
    );

    assert_eq!(ok(&hub.run(&["state", "put", "hold", ""])), "deleted\n");
    ok(&hub.run(&["state", "del", "prs"]));
    assert_eq!(hub.run(&["state", "get", "prs"]).status.code(), Some(1));
    let bad = hub.run(&["state", "get", "a b"]);
    assert_eq!(bad.status.code(), Some(1));
}

/// hgl-ai#1154: `hold set|list|clear` keep `dispatch.hold` by compare-and-set; ids are
/// never reused, and a clear names what it removes.
#[cfg(feature = "integration-tests")]
#[test]
fn hold_commands() {
    let Some(hub) = Hub::start("hold") else {
        return;
    };
    ok(&hub.run(&["init"]));
    assert_eq!(ok(&hub.run(&["hold", "list"])), "no dispatch hold\n");
    let none = hub.run(&["hold", "set", "--reason", "r"]);
    assert_eq!(none.status.code(), Some(1), "{}", err(&none));
    let set = ok(&hub.run(&[
        "hold",
        "set",
        "--host",
        "build-1",
        "--seat",
        "w2",
        "--seat",
        "w1",
        "--reason",
        "storage cutover",
        "--by",
        "controller",
    ]));
    assert!(
        set.starts_with("held #1 seats w1 w2 on build-1: storage cutover (by controller at "),
        "{set}"
    );
    let j: serde_json::Value = serde_json::from_str(&ok(
        &hub.run(&["--json", "hold", "set", "--all", "--reason", "fleet"])
    ))
    .unwrap();
    assert_eq!(j["id"].as_u64(), Some(2));
    let list = ok(&hub.run(&["hold", "list"]));
    assert_eq!(list.lines().count(), 2, "{list}");
    assert!(
        list.lines()
            .nth(1)
            .unwrap()
            .starts_with("#2 every seat: fleet")
    );
    let stored: serde_json::Value =
        serde_json::from_str(&ok(&hub.run(&["state", "get", "dispatch.hold"]))).unwrap();
    assert_eq!(stored["holds"].as_array().unwrap().len(), 2);
    let missing = hub.run(&["hold", "clear", "7"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(err(&missing).contains("no hold #7"), "{}", err(&missing));
    let cleared = ok(&hub.run(&[
        "hold", "clear", "--host", "build-1", "--seat", "w1", "--seat", "w2",
    ]));
    assert!(cleared.starts_with("cleared #1 "), "{cleared}");
    assert!(ok(&hub.run(&["hold", "clear", "2"])).starts_with("cleared #2 "));
    assert_eq!(ok(&hub.run(&["hold", "list"])), "no dispatch hold\n");
    let again = ok(&hub.run(&["hold", "set", "--seat", "w1", "--reason", "r"]));
    assert!(again.starts_with("held #3 "), "{again}");
    ok(&hub.run(&["state", "put", "dispatch.hold", "garbage"]));
    let bad = hub.run(&["hold", "list"]);
    assert_eq!(bad.status.code(), Some(1));
    assert!(
        out(&bad).contains("held until it is fixed"),
        "{}",
        out(&bad)
    );
    assert!(
        hub.run(&["hold", "set", "--seat", "w1", "--reason", "r"])
            .status
            .code()
            == Some(1)
    );
    ok(&hub.run(&["hold", "clear", "--all"]));
    assert_eq!(ok(&hub.run(&["hold", "list"])), "no dispatch hold\n");
}

#[cfg(feature = "integration-tests")]
#[test]
fn unreachable_hub_is_status_10() {
    let Some(hub) = Hub::start("unreachable") else {
        return;
    };
    std::fs::write(hub.dir.0.join("hub.token"), "wrong\n").unwrap();
    for args in [&["state", "get", "prs"][..], &["build", "watch"]] {
        let o = hub.run(args);
        assert_eq!(o.status.code(), Some(10), "{}", err(&o));
        assert!(err(&o).contains("hub unreachable"), "{}", err(&o));
    }
}

#[test]
fn cap_passes_status_and_reports_limits() {
    let cap = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_hgl-ai"))
            .arg("cap")
            .args(args)
            .output()
            .unwrap()
    };
    assert_eq!(
        cap(&["64M", "--", "sh", "-c", "exit 7"]).status.code(),
        Some(7)
    );
    assert_eq!(
        cap(&["64M", "sh", "-c", "echo $0 -x", "arg0"])
            .status
            .code(),
        Some(0),
        "no -- needed"
    );
    let echoed = cap(&[
        "64M",
        "--",
        "sh",
        "-c",
        "echo \"$$\" >/dev/null; printf '%s' \"$1\"",
        "sh",
        "a$b",
    ]);
    assert_eq!(
        String::from_utf8_lossy(&echoed.stdout),
        "a$b",
        "arguments reach the command unchanged"
    );
    let start = Instant::now();
    let timed = cap(&[
        "512M",
        "--time",
        "1",
        "--kill-after",
        "1",
        "--",
        "sleep",
        "30",
    ]);
    assert_eq!(timed.status.code(), Some(143), "{}", err(&timed));
    assert!(
        err(&timed).contains("the 1s time limit was reached"),
        "{}",
        err(&timed)
    );
    assert!(start.elapsed() < Duration::from_secs(10));
    let usage = cap(&["lots", "--", "true"]);
    assert_eq!(usage.status.code(), Some(2));
    assert!(err(&usage).contains("invalid size"), "{}", err(&usage));
    let missing = cap(&["64M", "--", "hgl-ai-no-such-command"]);
    assert_eq!(missing.status.code(), Some(127));
}

/// `usage collect`, `show` and `label` against a live hub, the sources being the captured
/// fixtures behind stand-in CLIs (PROTO-23, PROTO-24).
#[cfg(feature = "integration-tests")]
#[test]
fn usage_collect_show_label() {
    use std::os::unix::fs::PermissionsExt as _;
    let Some(hub) = Hub::start("usage") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let empty = hub.run(&["usage", "collect", "--dry-run"]);
    assert!(empty.status.success() && empty.stdout.is_empty());
    ok(&hub.run(&[
        "seat",
        "add",
        "w1",
        "--role",
        "implementor",
        "--runtime",
        "codex",
        "--tier",
        "frontier",
        "--fallback",
        "agy:gemini:frontier",
        "--fallback",
        "claude:claude:frontier",
    ]));
    let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("../usage/fixtures");
    let root = hub.dir.0.join("sources");
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let cli = |name: &str, auth: &str, usage: &str| {
        let p = bin.join(name);
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\ncase \"$1 $2\" in\n  'models ') echo fixture-model ;;\n  'auth status') cat '{}' ;;\n  '-p /usage') cat '{}' ;;\n  *) exit 2 ;;\nesac\n",
                fx.join(auth).display(),
                fx.join(usage).display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    let claude = cli("claude", "claude-auth.json", "claude-usage.txt");
    let agy = cli("agy", "claude-auth.json", "agy-usage.json");
    let codex = root.join("codex");
    std::fs::create_dir_all(codex.join("sessions/2026/11/27")).unwrap();
    std::fs::copy(
        fx.join("codex-auth.synthetic.json"),
        codex.join("auth.json"),
    )
    .unwrap();
    std::fs::copy(
        fx.join("codex-rollout.jsonl"),
        codex.join("sessions/2026/11/27/rollout-2026-11-27T21-00-34-a.jsonl"),
    )
    .unwrap();
    std::fs::create_dir_all(root.join(".claude")).unwrap();
    std::fs::write(
        root.join(".claude/.credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"fixture"}}"#,
    )
    .unwrap();
    let agy_home = root.join(".gemini/antigravity-cli");
    std::fs::create_dir_all(agy_home.join("log")).unwrap();
    let credential = agy_home.join("antigravity-oauth-token");
    std::fs::write(&credential, "fixture").unwrap();
    std::fs::copy(fx.join("agy-cli.log"), agy_home.join("log/cli-1.log")).unwrap();
    let run = |args: &[&str]| {
        hub.cmd(args)
            .env("HOME", &root)
            .env_remove("GEMINI_API_KEY")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("BROWSER", "unexpected")
            .env("GH_BROWSER", "unexpected")
            .env("HGL_AI_USAGE_CLAUDE", &claude)
            .env("HGL_AI_USAGE_AGY", &agy)
            .env("CODEX_HOME", &codex)
            .env("HGL_AI_USAGE_AGY_HOME", &agy_home)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };

    assert_eq!(
        ok(&hub.run(&["usage", "show"])),
        "no usage records; run `hgl-ai usage collect`\n"
    );
    let dry = ok(&run(&[
        "usage",
        "collect",
        "--dry-run",
        "--runtime",
        "codex",
    ]));
    assert_eq!(dry.lines().count(), 1, "{dry}");
    assert!(dry.contains("\"runtime\":\"codex\""), "{dry}");
    assert_eq!(
        ok(&hub.run(&["usage", "show"])),
        "no usage records; run `hgl-ai usage collect`\n",
        "a dry run publishes nothing"
    );

    let first = ok(&run(&["usage", "collect"]));
    let lines: Vec<&str> = first.lines().collect();
    assert_eq!(lines.len(), 3, "{first}");
    assert!(
        lines[0].starts_with("claude.") && lines[0].ends_with(": 2 buckets, written"),
        "{first}"
    );
    assert!(lines[1].ends_with(": 1 bucket, written"), "{first}");
    assert!(lines[2].ends_with(": 4 buckets, written"), "{first}");
    // The Codex observation is the rollout's own: the same again is stale.
    let again = ok(&run(&["usage", "--json", "collect", "--runtime", "codex"]));
    let v: serde_json::Value = serde_json::from_str(again.trim()).unwrap();
    assert_eq!(v["outcome"], "stale", "{again}");
    assert_eq!(v["host"], "test-host");

    // The Codex fixture's last turn is older than its week: not seen, so left out of
    // `show` and listed, so named, by `show --all` (hgl-ai#1219).
    let current = ok(&hub.run(&["usage", "show"]));
    assert!(!current.contains("codex"), "{current}");
    let table = ok(&hub.run(&["usage", "show", "--all"]));
    let rows: Vec<&str> = table.lines().collect();
    assert!(rows[0].starts_with("RUNTIME  ACCOUNT"), "{table}");
    assert!(rows[0].ends_with("STATE"), "{table}");
    assert_eq!(rows.len(), 1 + 2 + 1 + 4, "{table}");
    assert!(
        rows.iter().any(|r| r.starts_with("codex")
            && r.contains("promax")
            && r.contains(" 7% ")
            && r.ends_with("not seen")),
        "{table}"
    );
    for secret in ["someone@example.com", "acct-fixture", "FIXTURE-NOT-A-TOKEN"] {
        assert!(!table.contains(secret), "{secret}");
    }

    let codex_key = lines[1].split(':').next().unwrap();
    let account = codex_key.strip_prefix("codex.").unwrap();
    assert_eq!(
        ok(&hub.run(&["usage", "label", account, "team-gpt"])),
        format!("{account} labelled team-gpt\n")
    );
    let json = ok(&hub.run(&["--json", "usage", "show", "--all"]));
    let codex_rec: serde_json::Value = json
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .find(|v| v["runtime"] == "codex")
        .unwrap();
    assert_eq!(codex_rec["label"], "team-gpt");
    assert!(codex_rec["buckets"][0]["hours_to_reset"].is_number());
    assert!(!json.contains("someone@example.com"));
    assert_eq!(codex_rec["state"], "not seen");
    ok(&hub.run(&["usage", "label", account, ""]));
    assert!(!ok(&hub.run(&["usage", "show", "--all"])).contains("team-gpt"));
    // Forget deletes the account's records; a second time finds none.
    assert_eq!(
        ok(&hub.run(&["usage", "forget", account])),
        format!("{account} forgotten: {codex_key}\n")
    );
    assert!(!ok(&hub.run(&["usage", "show", "--all"])).contains("codex"));
    let none = hub.run(&["usage", "forget", account]);
    assert_eq!(none.status.code(), Some(1), "{}", err(&none));
    assert_eq!(
        String::from_utf8(none.stdout).unwrap(),
        format!("no usage record of {account}\n")
    );
    // The host signs in to another Claude account: collecting it marks the first login
    // replaced, which `show` then leaves out and `show --all` names (hgl-ai#1219).
    let first_claude = lines[0].split(':').next().unwrap().to_string();
    let second_auth = root.join("claude-auth-second.json");
    std::fs::write(
        &second_auth,
        std::fs::read_to_string(fx.join("claude-auth.json"))
            .unwrap()
            .replace("someone@example.com", "second@example.com"),
    )
    .unwrap();
    cli("claude", second_auth.to_str().unwrap(), "claude-usage.txt");
    let swapped = ok(&run(&["usage", "collect", "--runtime", "claude"]));
    assert!(
        swapped.contains(&format!("written; replaced {first_claude}")),
        "{swapped}"
    );
    let shown = ok(&hub.run(&["usage", "show"]));
    assert!(!shown.contains(&first_claude[7..]), "{shown}");
    assert!(!shown.contains("STATE"), "{shown}");
    let all = ok(&hub.run(&["usage", "show", "--all"]));
    assert!(
        all.contains(&first_claude[7..]) && all.contains("replaced"),
        "{all}"
    );
    // A previous turn left a sign-in log. The current credential has expired.
    let marker = root.join("browser-opened");
    std::fs::write(&agy, format!(r#"#!/bin/sh
if [ "$BROWSER:$GH_BROWSER" != /usr/bin/false:/usr/bin/false ] || [ ! -p /dev/fd/0 ] || read -r line; then touch '{}'; exit 1; fi
case "$*" in
  models) echo 'private diagnostic' >&2; exit 1 ;;
  '-p /usage --output-format json')
    touch '{}'
    echo '{{"status":"ERROR","error":"authentication failed or timed out","response":"private callback URL"}}'
    echo 'private diagnostic' >&2
    exit 1 ;;
  *) touch '{}'; exit 1 ;;
esac
"#, marker.display(), marker.display(), marker.display())).unwrap();
    let signed_out = run(&["usage", "collect", "--runtime", "agy", "--dry-run"]);
    assert!(signed_out.status.success() && signed_out.stdout.is_empty());
    assert_eq!(
        String::from_utf8(signed_out.stderr).unwrap().trim(),
        "agy skipped: not signed in"
    );
    assert!(!marker.exists());
    // A previous sign-in log survives logout. Missing credentials must skip the
    // CLI itself, even when a buggy executable ignores browser settings.
    std::fs::remove_file(&credential).unwrap();
    std::fs::write(&agy, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
    let missing = run(&["usage", "collect", "--runtime", "agy", "--dry-run"]);
    assert!(missing.status.success() && missing.stdout.is_empty());
    assert_eq!(
        String::from_utf8(missing.stderr).unwrap().trim(),
        "agy skipped: not signed in"
    );
    assert!(!marker.exists());
    let bad = hub.run(&["usage", "label", "nothex", "x"]);
    assert_eq!(bad.status.code(), Some(1), "{}", err(&bad));
}

#[cfg(feature = "integration-tests")]
#[test]
fn high_priority_is_restricted_to_controller_and_triage_assignments() {
    let Some(hub) = Hub::start("priority-auth") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token()))
            .await
            .unwrap();
        uncapped_intake(&bus, "demo").await;
        bus.host_put(&HostRecord {
            policy: Default::default(),
            power: Default::default(),
            host: "triage-host".into(),
            bridge: None,
            accounts_capable: false,
            seats: vec![SeatRecord {
                profile: None,
                seat: Seat::new("t1").unwrap(),
                role: Role::Triage,
                runtime: Runtime::Codex,
                family: Family::Gpt,
                model: "test".into(),
                effort: None,
                turn: None,
                held: None,
                activity: None,
            }],
            memcap_gb: 64,
            work_root_free_gb: 100,
            min_free_gb: None,
            free_measured: false,
            updated_at: hgl_ai_proto::utc_now_stamp(),
            seat_builds: None,
        })
        .await
        .unwrap();
    });
    let send = |from: &str, to: &str, kind: &str| {
        hub.run(&[
            "note",
            "send",
            "--from",
            from,
            "--to",
            to,
            "--kind",
            kind,
            "--repo",
            "demo",
            "--issue",
            "1",
            "--head",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "--priority",
            "high",
            "--body",
            "test",
        ])
    };
    ok(&send("controller", "w1", "review"));
    ok(&send("t1", "w1", "assign"));
    ok(&send("triage", "w1", "assign"));
    for (from, to, kind) in [
        ("w1", "w2", "assign"),
        ("w1", "w1", "assign"),
        ("controller", "controller", "review"),
        ("t1", "w1", "review"),
    ] {
        let result = send(from, to, kind);
        assert!(!result.status.success(), "{from} {to} {kind}");
        assert!(err(&result).contains("high priority"));
    }
    let peek = ok(&hub.run(&["note", "peek", "w1"]));
    assert_eq!(peek.matches("priority=high").count(), 3, "{peek}");
}

#[cfg(feature = "integration-tests")]
#[test]
fn precheck_rules_cli_validates_and_compares_revision() {
    let Some(hub) = Hub::start("precheck") else {
        return;
    };
    ok(&hub.run(&["init"]));
    assert_eq!(
        hub.run(&["precheck", "rules", "get"]).status.code(),
        Some(1)
    );
    let file = hub.dir.0.join("rules.json");
    std::fs::write(&file, r#"{"rules":[{"id":"PC-1","status":"trial","kind":"judgement","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["example"]}]}"#).unwrap();
    let path = file.to_str().unwrap();
    let put = |rev: &str, reason: &str| {
        hub.run(&[
            "--json",
            "precheck",
            "rules",
            "put",
            path,
            "--if-revision",
            rev,
            "--reason",
            reason,
        ])
    };
    let first = put("0", "initial");
    let json: serde_json::Value = serde_json::from_str(&ok(&first)).unwrap();
    let rev = json["revision"].as_u64().unwrap();
    let got: serde_json::Value =
        serde_json::from_str(&ok(&hub.run(&["precheck", "rules", "get"]))).unwrap();
    assert_eq!(got["revision"], rev);
    assert_eq!(got["rules"][0]["id"], "PC-1");
    assert_eq!(put("0", "stale").status.code(), Some(3));
    assert_eq!(put(&rev.to_string(), "\n").status.code(), Some(1));
    std::fs::write(&file, r#"{"rules":[{"id":"PC-1"}]}"#).unwrap();
    assert_eq!(put(&rev.to_string(), "invalid").status.code(), Some(1));
    let after: serde_json::Value =
        serde_json::from_str(&ok(&hub.run(&["precheck", "rules", "get"]))).unwrap();
    assert_eq!(after["revision"], rev);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn screen_commands_audit_and_read_on_both_hub_layouts() {
    for accounts in [false, true] {
        let mut registry = Registry::default();
        let admin = registry.issue("test-admin", HubRole::Admin, false).unwrap();
        let rules = registry
            .issue("test-rules", HubRole::ScreenRules, false)
            .unwrap();
        let screen = registry.issue("screen", HubRole::Screen, false).unwrap();
        let seat = registry.issue("test-seat", HubRole::Seat, false).unwrap();
        let auth = if accounts {
            Auth::Accounts(&registry)
        } else {
            Auth::Users(&registry)
        };
        let Some(hub) = Hub::start_conf("screen", &rules, |dir| {
            let store = dir.join("store");
            std::fs::create_dir_all(&store).unwrap();
            render_conf("127.0.0.1", 0, &store, &auth)
        }) else {
            return;
        };
        let admin_cred = hub.dir.0.join("admin.cred");
        std::fs::write(&admin_cred, &admin).unwrap();
        ok(&hub
            .cmd(&["init"])
            .env("HGL_AI_HUB_CREDENTIAL", &admin_cred)
            .output()
            .unwrap());

        // A seat name and missing role label cannot override the broker's grants.
        for (name, credential) in [("seat", &seat), ("screen", &screen)] {
            let Some(Credential::Nkey { seed, .. }) = parse_credential(credential).unwrap() else {
                panic!("expected an NKey");
            };
            let bare = hub.dir.0.join(format!("{name}.cred"));
            std::fs::write(&bare, seed).unwrap();
            let refused = hub
                .cmd(&["screen", "rule", "list"])
                .env("HGL_AI_HUB_CREDENTIAL", &bare)
                .env("HGL_AI_SEAT", "controller")
                .output()
                .unwrap();
            assert_eq!(refused.status.code(), Some(1));
            assert!(
                err(&refused).contains("may not publish"),
                "{}",
                err(&refused)
            );
        }

        let admin_client = nats_for(&hub, &admin).await;
        let state = admin_client.get_key_value(KV_STATE).await.unwrap();
        let stored_rules = admin_client.get_key_value(KV_SCREEN).await.unwrap();
        let screen = Bus::connect_with(&hub.url, parse_credential(&screen).unwrap())
            .await
            .unwrap();

        assert_eq!(
            ok(&hub.run(&["--json", "screen", "rule", "list"])).trim(),
            "[]"
        );
        let rule = r#"{
            "id":"progress", "kinds":["note"], "roles":["implementor"],
            "when":"The note reports routine progress.", "action":"close",
            "cites":"example#185", "expires":"29990101T000000Z"
        }"#;
        let act = rule.replace(r#""expires""#, r#""mode":"act", "expires""#);
        let refused = hub.run_stdin(&["screen", "rule", "add", "-"], &act);
        assert_eq!(refused.status.code(), Some(1));
        assert!(err(&refused).contains("shadow"));
        assert!(screen.screen_rules().await.unwrap().is_empty());

        // Make the second write fail without affecting the rule stream. The retry must
        // finish the missing decision and preserve a single record of each change.
        state.put(KEY_DECISIONS, vec![0xff].into()).await.unwrap();
        let failed = hub.run_stdin(&["screen", "rule", "add", "-"], rule);
        assert_eq!(failed.status.code(), Some(1));
        assert!(
            err(&failed).contains("retry this command"),
            "{}",
            err(&failed)
        );
        let pending = screen.screen_rule_get("progress").await.unwrap().unwrap();
        assert!(pending.decision_at.is_some());

        let existing = "20260101T000000Z controller: Routine progress can close.";
        state
            .put(KEY_DECISIONS, format!("{existing}\n").into())
            .await
            .unwrap();
        let add = ["--json", "screen", "rule", "add", "-"];
        let added: ScreenRule = serde_json::from_str(&ok(&hub.run_stdin(&add, rule))).unwrap();
        assert_eq!(added.mode, ScreenMode::Shadow);
        assert_eq!(
            ok(&hub.run_stdin(&add, rule)),
            serde_json::to_string(&added).unwrap() + "\n"
        );
        let other = rule
            .replace("progress", "other")
            .replace("example#185", existing);
        let rule_file = hub.dir.0.join("other.json");
        std::fs::write(&rule_file, other).unwrap();
        ok(&hub.run(&["screen", "rule", "add", rule_file.to_str().unwrap()]));
        let shown = hub.run(&["--json", "screen", "rule", "show", "progress"]);
        assert_eq!(
            serde_json::from_str::<ScreenRule>(&ok(&shown)).unwrap(),
            added
        );

        let retire = ["--json", "screen", "rule", "retire", "progress"];
        let retired: ScreenRule = serde_json::from_str(&ok(&hub.run(&retire))).unwrap();
        assert!(retired.retired_at.is_some());
        assert_eq!(
            ok(&hub.run(&retire)),
            serde_json::to_string(&retired).unwrap() + "\n"
        );
        let listed = ok(&hub.run(&["--json", "screen", "rule", "list"]));
        let listed: Vec<ScreenRule> = serde_json::from_str(&listed).unwrap();
        assert_eq!(
            listed.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["other", "progress"]
        );
        assert_eq!(listed[1], retired);
        assert_eq!(screen.screen_rules().await.unwrap(), listed);
        let stream = stored_rules.stream;
        let old = stream.get_raw_message(pending.revision).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<ScreenRule>(&old.payload).unwrap(),
            added
        );
        let current = stream
            .get_last_raw_message_by_subject("$KV.HGL_SCREEN.rule.progress")
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<ScreenRule>(&current.payload).unwrap(),
            retired
        );

        let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
        cfg.owner.timezone = serde_json::from_str("\"Asia/Dubai\"").unwrap();
        cfg.save(&hub.config).unwrap();
        let lines = ok(&hub.run(&["decision", "tail"]));
        let lines: Vec<_> = lines.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[0],
            "2026-01-01 04:00 +04:00 controller: Routine progress can close."
        );
        let machine = ok(&hub.run(&["--json", "decision", "tail"]));
        let machine: Vec<String> = machine
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(machine.len(), lines.len());
        assert_eq!(machine[0], existing);
        assert!(lines[1].contains("screen rule add progress"));
        assert!(lines[2].contains("screen rule add other"));
        assert!(lines[3].contains("screen rule retire progress"));

        for seq in [23, 2, 11, 23] {
            screen
                .screen_log_put(&ScreenLog {
                    seq,
                    rule: Some("progress".into()),
                    action: ScreenAction::Close,
                    reply: String::new(),
                    mode: ScreenMode::Shadow,
                    model: "fixture-model".into(),
                })
                .await
                .unwrap();
        }
        let log = ok(&hub.run(&["--json", "screen", "log", "--since", "2"]));
        let log: Vec<ScreenLog> = serde_json::from_str(&log).unwrap();
        assert_eq!(
            log.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            [11, 23]
        );
        assert_eq!(
            ok(&hub.run(&["--json", "screen", "log", "--since", "23"])).trim(),
            "[]"
        );
        assert!(screen.screen_log(0).await.is_err());
    }
}

/// A rule is in `act` only with its shadow record and an owner thread that names it
/// (hgl-ai#1763), on both hub layouts, with the `screen-rules` credential reading the
/// one thread by key.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn screen_rule_act_needs_a_shadow_record_and_an_owner_thread_that_names_it() {
    for accounts in [false, true] {
        let mut registry = Registry::default();
        let admin = registry.issue("test-admin", HubRole::Admin, false).unwrap();
        let rules = registry
            .issue("test-rules", HubRole::ScreenRules, false)
            .unwrap();
        let screen = registry.issue("screen", HubRole::Screen, false).unwrap();
        let auth = if accounts {
            Auth::Accounts(&registry)
        } else {
            Auth::Users(&registry)
        };
        let Some(hub) = Hub::start_conf("screen", &rules, |dir| {
            let store = dir.join("store");
            std::fs::create_dir_all(&store).unwrap();
            render_conf("127.0.0.1", 0, &store, &auth)
        }) else {
            return;
        };
        let admin_cred = hub.dir.0.join("admin.cred");
        std::fs::write(&admin_cred, &admin).unwrap();
        ok(&hub
            .cmd(&["init"])
            .env("HGL_AI_HUB_CREDENTIAL", &admin_cred)
            .output()
            .unwrap());
        let admin_client = nats_for(&hub, &admin).await;
        let threads = admin_client.get_key_value("HGL_THREADS").await.unwrap();
        let screen = Bus::connect_with(&hub.url, parse_credential(&screen).unwrap())
            .await
            .unwrap();

        let rule = r#"{
            "id":"progress", "kinds":["note"], "roles":["implementor"],
            "when":"The note reports routine progress.", "action":"close",
            "cites":"hgl-ai#1751", "expires":"29990101T000000Z"
        }"#;
        ok(&hub.run_stdin(&["screen", "rule", "add", "-"], rule));
        let act = [
            "--json",
            "screen",
            "rule",
            "act",
            "progress",
            "--thread",
            "q-1234abcd",
        ];
        let refuses = |why: &str| {
            let out = hub.run(&act);
            assert_eq!(out.status.code(), Some(1), "{why}");
            assert!(err(&out).contains(why), "{why}: {}", err(&out));
            let now: ScreenRule = serde_json::from_str(&ok(
                &hub.run(&["--json", "screen", "rule", "show", "progress"])
            ))
            .unwrap();
            assert_eq!(now.mode, ScreenMode::Shadow, "{why}");
        };
        let thread = |state: &str, answer: serde_json::Value| {
            let record = serde_json::json!({
                "id": "q-1234abcd", "kind": "question", "title": "Which rules may act?",
                "state": state, "seat": "controller",
                "created_at": "20261219T090000Z", "updated_at": "20261219T100000Z",
                "question": "Which rules may act?",
                "options": [
                    {"label": "a", "line": "progress may act"},
                    {"label": "b", "line": "none yet"}
                ],
                "suggested": "a", "answer": answer, "seq": 1
            });
            serde_json::to_vec(&record).unwrap()
        };
        let owner_answer = |option: &str| {
            serde_json::json!({
                "choice": "option", "option": option, "user": "github:owner",
                "at": "20261219T100000Z"
            })
        };

        // No shadow record, then no thread, an open thread, an answer that does not name it.
        refuses("no shadow record");
        for seq in 1..=200 {
            screen
                .screen_log_put(&ScreenLog {
                    seq,
                    rule: Some("progress".into()),
                    action: ScreenAction::Close,
                    reply: String::new(),
                    mode: ScreenMode::Shadow,
                    model: "fixture-model".into(),
                })
                .await
                .unwrap();
        }
        refuses("no owner thread");
        threads
            .put("q-1234abcd", thread("open", serde_json::Value::Null).into())
            .await
            .unwrap();
        refuses("no owner answer");
        threads
            .put("q-1234abcd", thread("answered", owner_answer("b")).into())
            .await
            .unwrap();
        refuses("does not name rule progress");

        // The owner's answer names it.
        threads
            .put("q-1234abcd", thread("answered", owner_answer("a")).into())
            .await
            .unwrap();
        let acted: ScreenRule = serde_json::from_str(&ok(&hub.run(&act))).unwrap();
        assert_eq!(acted.mode, ScreenMode::Act);
        assert_eq!(acted.act_thread.as_deref(), Some("q-1234abcd"));
        assert_eq!(
            ok(&hub.run(&act)),
            serde_json::to_string(&acted).unwrap() + "\n",
            "a repeat changes nothing"
        );
        let other = hub.run(&[
            "screen",
            "rule",
            "act",
            "progress",
            "--thread",
            "q-00000000",
        ]);
        assert!(err(&other).contains("already acts on thread q-1234abcd"));
        // Nothing but `act` writes the mode: a rule in act with no thread is invalid.
        let mut bare = acted.clone();
        bare.act_thread = None;
        assert!(screen.screen_rule_update(&bare, 1, None).await.is_err());

        let markdown = ok(&hub.run(&["screen", "rule", "list", "--markdown"]));
        assert!(
            markdown.contains("### progress (act, active)"),
            "{markdown}"
        );
        assert!(markdown.contains("Owner thread: q-1234abcd"));
        assert!(markdown.contains("200 decisions; shadow record 200 of 200 decisions"));
        assert!(markdown.contains("## Always the main controller, at once"));

        let back: ScreenRule = serde_json::from_str(&ok(&hub.run(&[
            "--json",
            "screen",
            "rule",
            "shadow",
            "progress",
            "--reason",
            "two misroutes",
        ])))
        .unwrap();
        assert_eq!(back.mode, ScreenMode::Shadow);
        assert_eq!(back.act_thread, None);
        assert_eq!(back.shadow_reason.as_deref(), Some("two misroutes"));
        let lines = ok(&hub.run(&["decision", "tail"]));
        assert!(lines.contains("screen rule add progress"));
        assert!(lines.contains("screen rule act progress"));
        assert!(lines.contains("on owner thread q-1234abcd"));
        assert!(lines.contains("screen rule shadow progress"));
        assert!(lines.contains(": two misroutes"));
        let markdown = ok(&hub.run(&["screen", "rule", "list", "--markdown"]));
        assert!(markdown.contains("Back in shadow because: two misroutes"));
    }
}

/// The capability table (hgl-ai#1069): only the controller's and the owner's (the
/// console's) credentials write. A change and its reason are one write — the
/// message that sets or removes a cell carries the reason and the decision's
/// stamp, marked until its line is in `decisions.log` — and the five tests of the
/// architect's convergence ruling (PR comment 36993): the marked message finished
/// by the same or another command, the denied credential, the reason round-trip,
/// and two unsets with one reason recorded distinctly.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn fleet_capability_commands_write_by_credential_and_record_each_change() {
    for accounts in [false, true] {
        let mut registry = Registry::default();
        let admin = registry.issue("test-admin", HubRole::Admin, false).unwrap();
        let controller = registry
            .issue("test-controller", HubRole::Controller, false)
            .unwrap();
        let console = registry
            .issue("test-console", HubRole::Console, false)
            .unwrap();
        let seat = registry.issue("test-seat", HubRole::Seat, false).unwrap();
        let auth = if accounts {
            Auth::Accounts(&registry)
        } else {
            Auth::Users(&registry)
        };
        let Some(hub) = Hub::start_conf("caps", &seat, |dir| {
            let store = dir.join("store");
            std::fs::create_dir_all(&store).unwrap();
            render_conf("127.0.0.1", 0, &store, &auth)
        }) else {
            return;
        };
        let write = |name: &str, credential: &str| {
            let file = hub.dir.0.join(name);
            std::fs::write(&file, credential).unwrap();
            file
        };
        let admin_cred = write("admin.cred", &admin);
        ok(&hub
            .cmd(&["init"])
            .env("HGL_AI_HUB_CREDENTIAL", &admin_cred)
            .output()
            .unwrap());
        let controller_cred = write("controller.cred", &controller);
        let console_cred = write("console.cred", &console);
        let run_as = |hub: &Hub, cred: &std::path::Path, args: &[&str]| {
            hub.cmd(args)
                .env("HGL_AI_HUB_CREDENTIAL", cred)
                .output()
                .unwrap()
        };
        let lines_of = |hub: &Hub| {
            ok(&hub.run(&["decision", "tail"]))
                .lines()
                .map(String::from)
                .collect::<Vec<_>>()
        };
        let decision = |reason: &str| hgl_ai_proto::CapsDecision {
            stamp: hgl_ai_proto::utc_now_stamp(),
            reason: reason.into(),
        };

        // Reading is every role's: an empty table lists as empty.
        assert_eq!(
            ok(&hub.run(&["--json", "fleet", "capability", "list"])).trim(),
            "[]"
        );

        // Writing needs the controller's or the owner's credential: a seat's role label,
        // a bare seed and a forged role label on a seat's seed are all refused.
        let Some(Credential::Nkey { seed, .. }) = parse_credential(&seat).unwrap() else {
            panic!("expected an NKey");
        };
        let forged = Credential::render_nkey("seat", "controller", &seed);
        for (name, credential) in [
            ("seat", seat.as_str()),
            ("bare", seed.as_str()),
            ("forged", forged.as_str()),
        ] {
            let cred_file = hub.dir.0.join(name);
            std::fs::write(&cred_file, credential).unwrap();
            let refused = run_as(
                &hub,
                &cred_file,
                &[
                    "fleet",
                    "capability",
                    "set",
                    "w5",
                    "implementor",
                    "--complexity",
                    "complex",
                    "--risk",
                    "any",
                    "--reason",
                    "scarcity",
                ],
            );
            assert_eq!(refused.status.code(), Some(1), "{name}");
            let text = err(&refused);
            assert!(
                text.contains(
                    "fleet capability writes need the controller's or the owner's hub credential"
                ) || text.contains("may not publish"),
                "{name}: {text}"
            );
        }
        let forged_cred = hub.dir.0.join("forged");
        assert_eq!(
            ok(&hub.run(&["--json", "fleet", "capability", "list"])).trim(),
            "[]"
        );

        // A graded cell needs a complexity and a risk; a plain role takes neither.
        let bad = run_as(
            &hub,
            &controller_cred,
            &[
                "fleet",
                "capability",
                "set",
                "w5",
                "implementor",
                "--reason",
                "scarcity",
            ],
        );
        assert_eq!(bad.status.code(), Some(1));
        assert!(
            err(&bad).contains("names a complexity and a risk"),
            "{}",
            err(&bad)
        );
        let bad = run_as(
            &hub,
            &controller_cred,
            &[
                "fleet",
                "capability",
                "set",
                "w1",
                "architect",
                "--complexity",
                "any",
                "--reason",
                "trial",
            ],
        );
        assert_eq!(bad.status.code(), Some(1));
        assert!(
            err(&bad).contains("only an implementor or reviewer"),
            "{}",
            err(&bad)
        );
        assert_eq!(
            ok(&hub.run(&["--json", "fleet", "capability", "list"])).trim(),
            "[]"
        );

        // The controller sets one cell; the owner sets another. Each change writes
        // once and clears its mark once.
        let w5 = [
            "fleet",
            "capability",
            "set",
            "w5",
            "implementor",
            "--complexity",
            "complex",
            "--risk",
            "any",
            "--family",
            "claude",
            "--reason",
            "scarcity",
        ];
        assert_eq!(ok(&run_as(&hub, &controller_cred, &w5)), "revision 1\n");
        let w1 = [
            "fleet",
            "capability",
            "set",
            "w1",
            "architect",
            "--reason",
            "design work",
        ];
        assert_eq!(ok(&run_as(&hub, &console_cred, &w1)), "revision 3\n");
        // A request that changes nothing writes nothing (guarantee 6): no cell
        // write, no log line.
        assert_eq!(
            ok(&run_as(&hub, &controller_cred, &w5)),
            "unchanged: revision 2\n"
        );
        let lines = lines_of(&hub);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains("capability set w5 implementor (revision 1): scarcity"),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].contains("capability set w1 architect (revision 3): design work"),
            "{}",
            lines[1]
        );

        // The controller's client sees both cells with their revisions.
        let controller_bus = Bus::connect_with(&hub.url, parse_credential(&controller).unwrap())
            .await
            .unwrap();
        let listed = ok(&hub.run(&["--json", "fleet", "capability", "list"]));
        let listed: Vec<serde_json::Value> = serde_json::from_str(&listed).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["seat"], "w1");
        assert_eq!(listed[0]["role"], "architect");
        assert_eq!(listed[1]["seat"], "w5");
        assert_eq!(listed[1]["complexity"], "complex");
        assert_eq!(listed[1]["risk"], "any");
        assert_eq!(listed[1]["family"], "claude");
        assert_eq!(listed[1]["revision"], 2);
        let plain = ok(&hub.run(&["fleet", "capability", "list"]));
        assert!(
            plain.contains("w5") && plain.contains("[complex; any] family claude (revision 2)"),
            "{plain}"
        );

        // A stale compare-and-set is refused: one writer's change wins, the other's
        // second write of the same revision sees the conflict (PC-11).
        let mut changed = Capability {
            v: CAP_VERSION,
            seat: Seat::new("w5").unwrap(),
            role: Role::Implementor,
            complexity: Some(Complexity::Standard),
            risk: Some(Risk::Ordinary),
            family: None,
        };
        let revision = controller_bus
            .caps_update_fixture(&changed, 2, None)
            .await
            .unwrap();
        assert_eq!(revision, 5);
        assert!(matches!(
            controller_bus.caps_update_fixture(&changed, 2, None).await,
            Err(hgl_ai_bus::BusError::Conflict { .. })
        ));
        changed.family = Some(Family::Kimi);
        assert_eq!(
            controller_bus
                .caps_update_fixture(&changed, revision, None)
                .await
                .unwrap(),
            6
        );

        // Test 1: a stop after the cell write and before the log append leaves the
        // message marked with the reason. The same command again writes exactly
        // one line and clears the mark, for set and for unset.
        let w2 = Capability {
            v: CAP_VERSION,
            seat: Seat::new("w2").unwrap(),
            role: Role::Architect,
            complexity: None,
            risk: None,
            family: None,
        };
        let marked = decision("held back");
        controller_bus
            .caps_update_fixture(&w2, 0, Some(&marked))
            .await
            .unwrap();
        assert_eq!(
            ok(&run_as(
                &hub,
                &controller_cred,
                &[
                    "fleet",
                    "capability",
                    "set",
                    "w2",
                    "architect",
                    "--reason",
                    "held back"
                ],
            )),
            "unchanged: revision 8\n"
        );
        // The line is built only from the marked message, identical whoever
        // writes it.
        // The tail displays the stamp in the owner's timezone; the marker is the
        // message's, identical whoever writes it.
        let want = hgl_ai_proto::decision_line("set", &w2.seat, w2.role, 7, &marked);
        let marker = want.split_once(' ').map_or(want.as_str(), |(_, m)| m);
        assert_eq!(
            lines_of(&hub)
                .iter()
                .filter(|l| l.ends_with(&format!(" {marker}")))
                .count(),
            1
        );
        assert_eq!(
            controller_bus
                .caps_last("cap.w2.architect")
                .await
                .unwrap()
                .decision,
            None
        );
        // The unset side: a cell, then a marked delete before the log append.
        assert_eq!(
            ok(&run_as(
                &hub,
                &controller_cred,
                &[
                    "fleet",
                    "capability",
                    "set",
                    "w9",
                    "architect",
                    "--reason",
                    "to remove"
                ],
            )),
            "revision 9\n"
        );
        let marked = decision("gone");
        let w9_rev = controller_bus
            .caps_last("cap.w9.architect")
            .await
            .unwrap()
            .revision;
        controller_bus
            .caps_purge_fixture("cap.w9.architect", w9_rev, Some(&marked))
            .await
            .unwrap();
        // The cell is already gone: the command finishes the marked delete and
        // reports that the wanted state holds.
        assert_eq!(
            ok(&run_as(
                &hub,
                &controller_cred,
                &[
                    "fleet",
                    "capability",
                    "unset",
                    "w9",
                    "architect",
                    "--reason",
                    "gone"
                ],
            )),
            "unchanged: revision 12\n"
        );
        assert_eq!(
            lines_of(&hub)
                .iter()
                .filter(|l| l.contains(": gone"))
                .count(),
            1
        );
        assert_eq!(
            controller_bus
                .caps_last("cap.w9.architect")
                .await
                .unwrap()
                .decision,
            None
        );

        // Test 2: the same stop, then the other writer changes the cell. Its
        // command writes the stranded line first, then its own, in order.
        let w8 = Capability {
            v: CAP_VERSION,
            seat: Seat::new("w8").unwrap(),
            role: Role::Architect,
            complexity: None,
            risk: None,
            family: None,
        };
        let stranded = decision("stranded");
        controller_bus
            .caps_update_fixture(&w8, 0, Some(&stranded))
            .await
            .unwrap();
        assert_eq!(
            ok(&run_as(
                &hub,
                &console_cred,
                &[
                    "fleet",
                    "capability",
                    "set",
                    "w8",
                    "architect",
                    "--family",
                    "claude",
                    "--reason",
                    "console choice",
                ],
            )),
            "revision 15\n"
        );
        let lines = lines_of(&hub);
        let stranded_at = lines
            .iter()
            .position(|l| l.contains("capability set w8 architect (revision 13): stranded"))
            .expect("the stranded line is recorded");
        let own_at = lines
            .iter()
            .position(|l| l.contains("capability set w8 architect (revision 15): console choice"))
            .expect("the console's own line is recorded");
        assert!(stranded_at < own_at, "{lines:?}");

        // Test 3: a seat's credential with a forged role label changes no cell,
        // and requests on a cell with no mark leave decisions.log unchanged.
        let before = lines_of(&hub).len();
        let refused = run_as(
            &hub,
            &forged_cred,
            &[
                "fleet",
                "capability",
                "set",
                "w8",
                "architect",
                "--reason",
                "forged change",
            ],
        );
        assert_eq!(refused.status.code(), Some(1));
        assert!(
            err(&refused).contains("may not publish"),
            "{}",
            err(&refused)
        );
        assert_eq!(lines_of(&hub).len(), before);
        let got = controller_bus
            .caps_get("cap.w8.architect")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.revision, 16);
        assert_eq!(got.cell.family, Some(Family::Claude));
        // A no-op request writes nothing at all, for a forged credential too.
        let noop = run_as(
            &hub,
            &forged_cred,
            &[
                "fleet",
                "capability",
                "set",
                "w8",
                "architect",
                "--family",
                "claude",
                "--reason",
                "forged no-op",
            ],
        );
        assert_eq!(noop.status.code(), Some(0));
        assert_eq!(ok(&noop), "unchanged: revision 16\n");
        assert_eq!(lines_of(&hub).len(), before);
        assert_eq!(
            controller_bus
                .caps_get("cap.w8.architect")
                .await
                .unwrap()
                .unwrap()
                .revision,
            16
        );

        // Test 4: a reason at the length limit and one with non-ASCII text come
        // back unchanged in the line.
        let long = "r".repeat(hgl_ai_proto::CAP_REASON_MAX);
        assert_eq!(
            ok(&run_as(
                &hub,
                &controller_cred,
                &[
                    "fleet",
                    "capability",
                    "set",
                    "w7",
                    "architect",
                    "--reason",
                    &long
                ],
            )),
            "revision 17\n"
        );
        let fancy = "pööl chànge 日本語 ✓";
        assert_eq!(
            ok(&run_as(
                &hub,
                &controller_cred,
                &[
                    "fleet",
                    "capability",
                    "set",
                    "w6",
                    "architect",
                    "--reason",
                    fancy
                ],
            )),
            "revision 19\n"
        );
        let lines = lines_of(&hub);
        assert!(
            lines
                .iter()
                .any(|l| l.ends_with(&format!(": {long}")) && l.contains("(revision 17)")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.ends_with(&format!(": {fancy}")) && l.contains("(revision 19)")),
            "{lines:?}"
        );

        // Test 5: set, unset, set, unset with one reason still gives two unset
        // lines, the purge revisions telling them apart.
        let r13 = [
            "fleet",
            "capability",
            "set",
            "r13",
            "reviewer",
            "--complexity",
            "standard",
            "--risk",
            "ordinary",
            "--reason",
            "reviews",
        ];
        let unset_r13 = [
            "fleet",
            "capability",
            "unset",
            "r13",
            "reviewer",
            "--reason",
            "reviews",
        ];
        assert_eq!(ok(&run_as(&hub, &controller_cred, &r13)), "revision 21\n");
        assert_eq!(ok(&run_as(&hub, &controller_cred, &unset_r13)), "unset\n");
        assert_eq!(ok(&run_as(&hub, &controller_cred, &r13)), "revision 25\n");
        assert_eq!(ok(&run_as(&hub, &controller_cred, &unset_r13)), "unset\n");
        let lines = lines_of(&hub);
        let unset_lines: Vec<_> = lines
            .iter()
            .filter(|l| l.contains("capability unset r13 reviewer"))
            .collect();
        assert_eq!(unset_lines.len(), 2, "{lines:?}");
        assert!(
            unset_lines[0].contains("(revision 23)"),
            "{}",
            unset_lines[0]
        );
        assert!(
            unset_lines[1].contains("(revision 27)"),
            "{}",
            unset_lines[1]
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("capability set r13 reviewer (revision 21): reviews")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("capability set r13 reviewer (revision 25): reviews")),
            "{lines:?}"
        );

        // A write based on the finishing snapshot conflicts with a message another
        // writer marked after the snapshot, instead of replacing it (the mark and
        // its decision survive), and the next command logs exactly one line.
        let w4 = Capability {
            v: CAP_VERSION,
            seat: Seat::new("w4").unwrap(),
            role: Role::Architect,
            complexity: None,
            risk: None,
            family: None,
        };
        let snapshot = controller_bus
            .caps_finish_marks("cap.w4.architect")
            .await
            .unwrap();
        let sneak = decision("sneak");
        controller_bus
            .caps_update_fixture(&w4, snapshot.revision, Some(&sneak))
            .await
            .unwrap();
        let after = controller_bus.caps_last("cap.w4.architect").await.unwrap();
        assert!(after.decision.is_some());
        assert!(matches!(
            controller_bus
                .caps_update_fixture(&w4, snapshot.revision, Some(&decision("stale")))
                .await,
            Err(hgl_ai_bus::BusError::Conflict { .. })
        ));
        assert_eq!(
            controller_bus
                .caps_last("cap.w4.architect")
                .await
                .unwrap()
                .decision
                .as_ref(),
            Some(&sneak)
        );
        let sneak_at = controller_bus
            .caps_last("cap.w4.architect")
            .await
            .unwrap()
            .revision;
        assert_eq!(
            ok(&run_as(
                &hub,
                &controller_cred,
                &[
                    "fleet",
                    "capability",
                    "set",
                    "w4",
                    "architect",
                    "--reason",
                    "sneak"
                ],
            )),
            format!("unchanged: revision {}\n", sneak_at + 1)
        );
        let marker = hgl_ai_proto::decision_line("set", &w4.seat, w4.role, sneak_at, &sneak)
            .split_once(' ')
            .map_or("", |(_, m)| m)
            .to_string();
        assert_eq!(
            lines_of(&hub)
                .iter()
                .filter(|l| l.ends_with(&format!(" {marker}")))
                .count(),
            1
        );
        assert_eq!(
            controller_bus
                .caps_last("cap.w4.architect")
                .await
                .unwrap()
                .decision,
            None
        );

        // The library entry points trim the reason before building the message, so
        // a recovery after an already-successful append dedupes to one line even
        // for a reason ending in a non-breaking space.
        let w3 = Capability {
            v: CAP_VERSION,
            seat: Seat::new("w3").unwrap(),
            role: Role::Architect,
            complexity: None,
            risk: None,
            family: None,
        };
        assert_eq!(
            controller_bus
                .caps_set(&w3, "trim me\u{00a0}", None)
                .await
                .unwrap(),
            hgl_ai_bus::CapsWrite::Changed(31)
        );
        let trimmed = lines_of(&hub)
            .iter()
            .find(|l| l.ends_with(": trim me"))
            .expect("the reason is trimmed in the line")
            .clone();
        assert!(trimmed.contains("(revision 31)"), "{trimmed}");
        // The stop after a successful append and before the mark-clearing: the
        // same command again writes no second line.
        let held = decision("held2");
        let w3b = Capability {
            v: CAP_VERSION,
            seat: Seat::new("w3b").unwrap(),
            role: Role::Architect,
            complexity: None,
            risk: None,
            family: None,
        };
        controller_bus
            .caps_update_fixture(&w3b, 0, Some(&held))
            .await
            .unwrap();
        let held_rev = controller_bus
            .caps_last("cap.w3b.architect")
            .await
            .unwrap()
            .revision;
        let held_line = hgl_ai_proto::decision_line("set", &w3b.seat, w3b.role, held_rev, &held);
        controller_bus.decision_once(&held_line).await.unwrap();
        let held_marker = held_line.split_once(' ').map_or("", |(_, m)| m).to_string();
        assert_eq!(
            ok(&run_as(
                &hub,
                &controller_cred,
                &[
                    "fleet",
                    "capability",
                    "set",
                    "w3b",
                    "architect",
                    "--reason",
                    "held2"
                ],
            )),
            format!("unchanged: revision {}\n", held_rev + 1)
        );
        assert_eq!(
            lines_of(&hub)
                .iter()
                .filter(|l| l.ends_with(&format!(" {held_marker}")))
                .count(),
            1
        );
        assert_eq!(
            controller_bus
                .caps_last("cap.w3b.architect")
                .await
                .unwrap()
                .decision,
            None
        );

        // The cell stream keeps the revisions: the newest message holds the last set.
        let admin_client = nats_for(&hub, &admin).await;
        let caps_stream = admin_client.get_key_value(KV_CAPS).await.unwrap().stream;
        let latest = caps_stream
            .get_last_raw_message_by_subject("$KV.HGL_CAPS.cap.w5.implementor")
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Capability>(&latest.payload).unwrap(),
            changed
        );
    }
}

/// `fleet capability set|unset --if-revision` (hgl-ai#1191): a writer acting on an
/// older read changes nothing and exits 3 naming the revision that holds the cell
/// now; a retry of a command that succeeded reports `unchanged` and writes nothing.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn fleet_capability_if_revision_refuses_a_stale_writer_and_converges_on_retry() {
    for accounts in [false, true] {
        let mut registry = Registry::default();
        let admin = registry.issue("test-admin", HubRole::Admin, false).unwrap();
        let controller = registry
            .issue("test-controller", HubRole::Controller, false)
            .unwrap();
        let console = registry
            .issue("test-console", HubRole::Console, false)
            .unwrap();
        let seat = registry.issue("test-seat", HubRole::Seat, false).unwrap();
        let auth = if accounts {
            Auth::Accounts(&registry)
        } else {
            Auth::Users(&registry)
        };
        let Some(hub) = Hub::start_conf("caps-revision", &seat, |dir| {
            let store = dir.join("store");
            std::fs::create_dir_all(&store).unwrap();
            render_conf("127.0.0.1", 0, &store, &auth)
        }) else {
            return;
        };
        let write = |name: &str, credential: &str| {
            let file = hub.dir.0.join(name);
            std::fs::write(&file, credential).unwrap();
            file
        };
        let admin_cred = write("admin.cred", &admin);
        ok(&hub
            .cmd(&["init"])
            .env("HGL_AI_HUB_CREDENTIAL", &admin_cred)
            .output()
            .unwrap());
        let controller_cred = write("controller.cred", &controller);
        let console_cred = write("console.cred", &console);
        let run_as = |hub: &Hub, cred: &std::path::Path, args: &[&str]| {
            hub.cmd(args)
                .env("HGL_AI_HUB_CREDENTIAL", cred)
                .output()
                .unwrap()
        };
        let lines_of = |hub: &Hub| {
            ok(&hub.run(&["decision", "tail"]))
                .lines()
                .map(String::from)
                .collect::<Vec<_>>()
        };
        let bus = Bus::connect_with(&hub.url, parse_credential(&controller).unwrap())
            .await
            .unwrap();
        let key = "cap.w5.implementor";

        // The controller sets the cell and reads it at revision 2, as the grid shows it.
        let controller_view = [
            "fleet",
            "capability",
            "set",
            "w5",
            "implementor",
            "--complexity",
            "standard",
            "--risk",
            "ordinary",
            "--family",
            "claude",
            "--reason",
            "controller view",
        ];
        assert_eq!(
            ok(&run_as(&hub, &controller_cred, &controller_view)),
            "revision 1\n"
        );
        let read = bus.caps_last(key).await.unwrap();
        assert_eq!(read.revision, 2);
        assert_eq!(read.cell.as_ref().unwrap().family, Some(Family::Claude));
        let read_revision = read.revision.to_string();
        let lines_before = lines_of(&hub).len();
        assert_eq!(lines_before, 1);

        // The console changes the same cell from its own view before the controller acts.
        assert_eq!(
            ok(&run_as(
                &hub,
                &console_cred,
                &[
                    "fleet",
                    "capability",
                    "set",
                    "w5",
                    "implementor",
                    "--complexity",
                    "complex",
                    "--risk",
                    "any",
                    "--family",
                    "kimi",
                    "--reason",
                    "owner view",
                ],
            )),
            "revision 3\n"
        );
        let changed = bus.caps_last(key).await.unwrap();
        assert_eq!(changed.revision, 4);
        let current = changed.revision.to_string();
        assert_eq!(changed.cell.as_ref().unwrap().family, Some(Family::Kimi));
        assert_eq!(lines_of(&hub).len(), lines_before + 1);

        // Both writes from the older read are refused, name the revision that holds the
        // cell now, and change nothing.
        let mut stale_set: Vec<&str> = controller_view.to_vec();
        stale_set.extend(["--if-revision", &read_revision]);
        let stale_unset = [
            "fleet",
            "capability",
            "unset",
            "w5",
            "implementor",
            "--reason",
            "controller view",
            "--if-revision",
            &read_revision,
        ];
        for (what, args) in [("set", stale_set), ("unset", stale_unset.to_vec())] {
            let refused = run_as(&hub, &controller_cred, &args);
            assert_eq!(refused.status.code(), Some(3), "{what}: {}", err(&refused));
            assert!(
                err(&refused).contains(&format!("revision {current}")),
                "{what}: {}",
                err(&refused)
            );
            let still = bus.caps_last(key).await.unwrap();
            assert_eq!(still.revision, changed.revision, "{what}");
            assert_eq!(still.cell, changed.cell, "{what}");
            assert_eq!(lines_of(&hub).len(), lines_before + 1, "{what}");
        }

        // A write from the revision just read succeeds; the exact same command again
        // reports `unchanged` and writes nothing (the retry of a command that succeeded).
        let retry_set = [
            "fleet",
            "capability",
            "set",
            "w5",
            "implementor",
            "--complexity",
            "simple",
            "--risk",
            "low",
            "--reason",
            "controller change",
            "--if-revision",
            &current,
        ];
        assert_eq!(
            ok(&run_as(&hub, &controller_cred, &retry_set)),
            "revision 5\n"
        );
        let written = bus.caps_last(key).await.unwrap();
        assert_eq!(written.revision, 6);
        assert_eq!(
            written.cell.as_ref().unwrap().complexity,
            Some(Complexity::Simple)
        );
        let lines_written = lines_of(&hub).len();
        assert_eq!(lines_written, lines_before + 2);
        assert_eq!(
            ok(&run_as(&hub, &controller_cred, &retry_set)),
            "unchanged: revision 6\n"
        );
        let unchanged = bus.caps_last(key).await.unwrap();
        assert_eq!(unchanged.revision, written.revision);
        assert_eq!(unchanged.cell, written.cell);
        assert_eq!(unchanged.decision, None);
        assert_eq!(lines_of(&hub).len(), lines_written);

        // The same for unset: written at 7 with its mark cleared at 8; the repeat converges.
        let written_revision = written.revision.to_string();
        let retry_unset = [
            "fleet",
            "capability",
            "unset",
            "w5",
            "implementor",
            "--reason",
            "controller change",
            "--if-revision",
            &written_revision,
        ];
        assert_eq!(ok(&run_as(&hub, &controller_cred, &retry_unset)), "unset\n");
        let gone = bus.caps_last(key).await.unwrap();
        assert_eq!(gone.revision, 8);
        assert_eq!(gone.cell, None);
        let lines_unset = lines_of(&hub).len();
        assert_eq!(lines_unset, lines_before + 3);
        assert_eq!(
            ok(&run_as(&hub, &controller_cred, &retry_unset)),
            "unchanged: revision 8\n"
        );
        let still_gone = bus.caps_last(key).await.unwrap();
        assert_eq!(still_gone.revision, gone.revision);
        assert_eq!(still_gone.cell, None);
        assert_eq!(lines_of(&hub).len(), lines_unset);

        // Revision 0 means never written: it creates a missing cell but does not replace
        // an existing one.
        let create_w6 = [
            "fleet",
            "capability",
            "set",
            "w6",
            "architect",
            "--reason",
            "new row",
            "--if-revision",
            "0",
        ];
        assert_eq!(
            ok(&run_as(&hub, &controller_cred, &create_w6)),
            "revision 9\n"
        );
        let replace = [
            "fleet",
            "capability",
            "set",
            "w6",
            "architect",
            "--family",
            "gpt",
            "--reason",
            "other view",
            "--if-revision",
            "0",
        ];
        let refused = run_as(&hub, &controller_cred, &replace);
        assert_eq!(refused.status.code(), Some(3), "{}", err(&refused));
        assert!(err(&refused).contains("revision 10"), "{}", err(&refused));
        let w6 = bus.caps_last("cap.w6.architect").await.unwrap();
        assert_eq!(w6.revision, 10);
        assert_eq!(w6.cell.as_ref().unwrap().family, None);
        assert_eq!(lines_of(&hub).len(), lines_unset + 1);
    }
}

#[cfg(feature = "integration-tests")]
async fn nats_for(hub: &Hub, credential: &str) -> async_nats::jetstream::Context {
    let cred = parse_credential(credential).unwrap().unwrap();
    let inbox = cred.inbox_prefix().unwrap();
    let Credential::Nkey { seed, .. } = cred else {
        panic!("expected an admin key");
    };
    async_nats::jetstream::new(
        async_nats::ConnectOptions::new()
            .nkey(seed)
            .custom_inbox_prefix(inbox)
            .connect(&hub.url)
            .await
            .unwrap(),
    )
}

#[cfg(feature = "integration-tests")]
fn landing_operation(repo: &str, head: &str, timeout: u64, once: bool) -> serde_json::Value {
    let gate = serde_json::json!({"repo":repo,"pr":7,"head":head,"triaged":false,
            "hygiene_read":false,"no_update":false,"dry_run":false,"seats":[],"no_comment":true});
    if once {
        serde_json::json!({"Once":gate})
    } else {
        serde_json::json!({"Land":{"gate":gate,"timeout":{"secs":timeout,"nanos":0},
                "interval":{"secs":60,"nanos":0},"no_pins":true}})
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delegated_forgejo_landing_reaches_the_gate_without_github() {
    let hub = Hub::start("helper-forgejo").unwrap();
    ok(&hub.run(&["init"]));
    let head = "1".repeat(40);
    let main = "2".repeat(40);
    let fixture = std::sync::Arc::new(sequence::Fixture::default());
    // The forge reports a merge at a different head. Only a real pull read can
    // give this refusal. The helper's PATH contains no gh executable.
    fixture.pull_into("main", 7, &"3".repeat(40), Some(&"4".repeat(40)));
    sequence::configure_forge(&hub, &sequence::serve(fixture).await);
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    assert!(cfg.github.token_file.is_none() && cfg.github.merge_token_file.is_none());
    cfg.forge_install.as_mut().unwrap().credential =
        Some(hgl_ai_config::forge_install::ForgeCredential {
            user: "lander".into(),
            role: hgl_ai_config::forge_install::ForgeRole::Lander,
            file: hub.dir.0.join("unused-lander.token").display().to_string(),
        });
    cfg.save(&hub.config).unwrap();
    let helper = |repo, op: &serde_json::Value| {
        hub.start_landing_helper(repo, &head, &main, op)
            .wait_with_output()
            .unwrap()
    };
    for once in [false, true] {
        let op = landing_operation("alpha", &head, 60, once);
        let denied = helper("alpha", &op);
        assert_eq!(denied.status.code(), Some(3), "{}", err(&denied));
        assert!(
            err(&denied).contains("merged at 33333333"),
            "{}",
            err(&denied)
        );
        let mismatch = helper("alpha", &landing_operation("beta", &head, 60, once));
        assert!(
            err(&mismatch).contains("landing target mismatch"),
            "{}",
            err(&mismatch)
        );
    }
    // A missing default GitHub token file must not even be opened, including
    // for a name outside the installed allowlist that would default to GitHub.
    cfg.github.token_file = Some(hub.dir.0.join("missing").display().to_string());
    cfg.save(&hub.config).unwrap();
    let refused = hub.run(&["gh", "approve-and-merge", "beta", "7", &head, &main]);
    assert!(
        err(&refused).contains("invalid landing helper target"),
        "{}",
        err(&refused)
    );
    let denied = helper("alpha", &landing_operation("alpha", &head, 60, false));
    assert!(
        err(&denied).contains("merged at 33333333"),
        "{}",
        err(&denied)
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn terminated_landing_helper_releases_its_lease_before_exit() {
    let Some(hub) = Hub::start("helper-stop") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let repo = "hgl_spec";
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.github.repos = vec![repo.into()];
    cfg.github.gate.entry(repo.into()).or_default().train = true;
    cfg.save(&hub.config).unwrap();
    // A slow GitHub read gives the helper work in flight under the lock. The stub
    // also exits if a hard kill reparents it.
    hub.install_configured_gh(
        r#"#!/bin/sh
[ "$1" = auth ] && exit 0
parent=$PPID
while kill -0 "$parent" 2>/dev/null; do /bin/sleep 0.1; done
"#,
    );
    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    let key = "lock.land.hgl_spec";

    let head = "1".repeat(40);
    let main = "2".repeat(40);
    for args in [
        vec!["gh", "approve-and-merge", "hgl-ai", "7", &head, &main],
        vec!["gh", "release-stale-local", "hgl-ai"],
    ] {
        let denied = hub.run(&args);
        assert!(!denied.status.success());
        assert!(err(&denied).contains("invalid landing helper target"));
    }
    let recovery = hub.run(&["gh", "release-stale-local", repo, "--dry-run"]);
    assert!(ok(&recovery).contains("lock.land.hgl_spec: already free"));

    let train = serde_json::json!({"cars":[{"pr":7,"own":head,"head":head,"ready_at":"20261129T000000Z"}],"left":[]});
    let revision = bus
        .state_put("train.hgl_spec", &train.to_string())
        .await
        .unwrap();
    let front = serde_json::json!({"TrainFront":{"repo":repo,"pr":7,"head":head,"main":main,"revision":revision}});
    let land = |timeout| landing_operation(repo, &head, timeout, false);
    let helper =
        |operation: &serde_json::Value| hub.start_landing_helper(repo, &head, &main, operation);
    let probe = ["gh", "check-train-local", repo];
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.github.gate.get_mut(repo).unwrap().train = false;
    cfg.save(&hub.config).unwrap();
    assert_eq!(hub.run(&probe).status.code(), Some(3));
    let disabled = helper(&front).wait_with_output().unwrap();
    assert_eq!(disabled.status.code(), Some(1));
    assert!(err(&disabled).contains("train = true"), "{disabled:?}");
    assert!(bus.lock_get(key).await.unwrap().is_none());
    cfg.github.gate.get_mut(repo).unwrap().train = true;
    cfg.save(&hub.config).unwrap();
    ok(&hub.run(&probe));
    bus.state_put("hold", "test hold").await.unwrap();
    for (op, report) in [
        (land(120), "hold active (test hold) HOLD"),
        (front.clone(), "#7: front landing HOLD"),
    ] {
        let held = helper(&op);
        let done = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || held.wait_with_output().unwrap()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(done.status.code(), Some(3), "{}", err(&done));
        assert!(
            out(&done).contains(report) || err(&done).contains(report),
            "{done:?}"
        );
        assert!(bus.lock_get(key).await.unwrap().is_none());
    }
    bus.state_del("hold").await.unwrap();
    let recovery = ["gh", "release-stale-land", repo];
    for (op, sig) in [
        (land(120), Some(libc::SIGTERM)),
        (land(120), Some(libc::SIGKILL)),
        (land(2), None),
        (front.clone(), Some(libc::SIGTERM)),
        (front, Some(libc::SIGKILL)),
    ] {
        let child = helper(&op);
        tokio::time::timeout(Duration::from_secs(10), async {
            while bus.lock_get(key).await.unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("helper acquired lock");
        if let Some(sig) = sig {
            assert_eq!(hub.run(&recovery).status.code(), Some(3), "live holder");
            assert_eq!(unsafe { libc::kill(child.id() as i32, sig) }, 0);
        }
        let done = tokio::time::timeout(
            Duration::from_secs(8),
            tokio::task::spawn_blocking(move || child.wait_with_output().unwrap()),
        )
        .await
        .unwrap()
        .unwrap();
        if sig == Some(libc::SIGKILL) {
            let snapshot = bus.lock_snapshot(key).await.unwrap().unwrap();
            assert!(
                ok(&hub.run(&["gh", "release-stale-land", "HGL_SPEC", "--dry-run"]))
                    .contains("would release")
            );
            assert!(ok(&hub.run(&recovery)).contains("released"));
            let replacement = bus.lock_acquire(key, "another holder").await.unwrap();
            assert!(
                !snapshot.release_unchanged().await.unwrap(),
                "replacement survived"
            );
            assert_eq!(hub.run(&recovery).status.code(), Some(3));
            replacement.release().await.unwrap();
        } else {
            assert_eq!(done.status.code(), Some(3), "{}", err(&done));
            assert!(
                err(&done).contains(if sig.is_some() { "SIGTERM" } else { "deadline" }),
                "{}",
                err(&done)
            );
        }
        assert!(bus.lock_get(key).await.unwrap().is_none());
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn killed_train_is_recovered_on_its_own_installation() {
    let Some(hub) = Hub::start("train-stale") else {
        return;
    };
    ok(&hub.run(&["init"]));
    hub.install_configured_gh(
        r#"#!/bin/sh
[ "$1" = auth ] && exit 0
parent=$PPID
while kill -0 "$parent" 2>/dev/null; do /bin/sleep 0.1; done
"#,
    );
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.github.repos = vec!["hgl-ai".into()];
    cfg.github.gate.entry("hgl-ai".into()).or_default().train = true;
    cfg.github.landing_via_sudo = true;
    cfg.save(&hub.config).unwrap();
    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    let key = "lock.land.hgl-ai";
    for args in [
        vec!["gh", "train", "hgl-ai"],
        vec!["gh", "train", "drop", "hgl-ai", "7"],
    ] {
        if args.contains(&"drop") {
            let head = "1".repeat(40);
            let train = serde_json::json!({
                "cars": [{"pr": 7, "own": head, "head": head, "ready_at": "20261129T000000Z"}],
                "pending": {"op": "merge", "pr": 7, "from": head, "to": "2".repeat(40), "tree": "3".repeat(40)},
                "left": []
            });
            bus.state_put("train.hgl-ai", &train.to_string())
                .await
                .unwrap();
        }
        let mut child = hub
            .cmd(&args)
            .env("PATH", &hub.dir.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while bus.lock_get(key).await.unwrap().is_none() {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "{args:?} exited before taking the lock"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("train acquired lock");
        assert_eq!(
            hub.run(&["gh", "release-stale-land", "hgl-ai"])
                .status
                .code(),
            Some(3)
        );
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            ok(&hub.run(&["gh", "release-stale-land", "hgl-ai", "--dry-run"]))
                .contains("would release")
        );
        assert!(bus.lock_get(key).await.unwrap().is_some());
        assert!(ok(&hub.run(&["gh", "release-stale-land", "hgl-ai"])).contains("released"));
        assert!(bus.lock_get(key).await.unwrap().is_none());
    }
}

#[cfg(feature = "integration-tests")]
#[test]
fn bot_run_uses_the_owners_keyring_login() {
    let Some(hub) = Hub::start("bot-keyring") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let dir = &hub.dir.0;
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.github.owner = "operator".into();
    cfg.github.repos = vec!["alpha".into()];
    cfg.save(&hub.config).unwrap();
    std::fs::write(
        dir.join("hosts.yml"),
        "github.com:\n  user: operator\n  users:\n    operator: {}\n",
    )
    .unwrap();

    let pull = include_str!("../../gh/tests/fixtures/pr-open.json");
    std::fs::write(dir.join("pull.json"), pull).unwrap();
    let pr: serde_json::Value = serde_json::from_str(pull).unwrap();
    let head = pr["head"]["sha"].as_str().unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    let table = format!("# read {now}\nalpha\t7\t{head}\topen\tnone\t0\tpending\t{now}\n");
    ok(&hub.run_stdin(&["state", "put", "prs", "-"], &table));
    hub.install_configured_gh(
        r#"#!/bin/sh
test -z "$GH_TOKEN" || exit 1
case "$*" in
    'api --hostname github.com user'|'api user') echo '{"login":"operator"}' ;;
    'api --hostname github.com --include repos/operator/alpha/issues/7/comments?per_page=100'|'api --include repos/operator/alpha/issues/7/comments?per_page=100') echo '[]' ;;
    'api --hostname github.com --include repos/operator/alpha/pulls/7/reviews?per_page=100'|'api --include repos/operator/alpha/pulls/7/reviews?per_page=100') echo '[]' ;;
    'api --hostname github.com --include -- repos/operator/alpha/pulls/7')
        printf 'HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n\r\n'
        exec /bin/cat "$GH_CONFIG_DIR/pull.json" ;;
    *) exit 1 ;;
esac
"#,
    );
    let output = hub
        .cmd(&["gh", "bot", "run", "--once", "--dry-run"])
        .env("PATH", dir)
        .env("GH_CONFIG_DIR", dir)
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .output()
        .unwrap();
    assert_eq!(
        ok(&output).trim(),
        format!("would request bot review of alpha#7 at {head}")
    );
}

/// Enter gate::fill in the real binary. The PR head changes after the gate reads
/// main, so the tier check must return WAIT and release the acquired lease.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn landing_commands_reach_the_gate_on_the_default_stack() {
    let Some(hub) = Hub::start("helper-gate") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.github.repos.push("hgl-ai".into());
    cfg.save(&hub.config).unwrap();
    let mut pr: serde_json::Value =
        serde_json::from_str(include_str!("../../gh/tests/fixtures/pr-open.json")).unwrap();
    let head = pr["head"]["sha"].as_str().unwrap().to_owned();
    let main = pr["base"]["sha"].as_str().unwrap().to_owned();
    pr["head"]["repo"]["full_name"] = "hhenson/hgl-ai".into();
    pr["base"]["repo"] = serde_json::json!({"full_name":"hhenson/hgl-ai"});
    pr["changed_files"] = 1.into();
    pr["labels"] = serde_json::json!([]);
    let dir = &hub.dir.0;
    std::fs::write(dir.join("pr"), pr.to_string()).unwrap();
    pr["head"]["sha"] = "3".repeat(40).into();
    std::fs::write(dir.join("moved"), pr.to_string()).unwrap();
    std::fs::write(
        dir.join("main"),
        serde_json::json!({"object":{"sha":main}}).to_string(),
    )
    .unwrap();
    hub.install_configured_gh(
        r#"#!/bin/sh
cd "${0%/*}" || exit 1
case "$*" in
    auth*) exit 0 ;;
    *git/ref/heads/main) : > main-read; exec /bin/cat main ;;
    *pulls/7) if [ -f main-read ]; then exec /bin/cat moved; else exec /bin/cat pr; fi ;;
    *ReviewThreads*) echo '{"data":{"rateLimit":{"cost":1,"remaining":4999,"resetAt":"2100-01-01T00:00:00Z"},"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}' ;;
    *ClosingIssues*) echo '{"data":{"rateLimit":{"cost":1,"remaining":4999,"resetAt":"2100-01-01T00:00:00Z"},"repository":{"pullRequest":{"closingIssuesReferences":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}' ;;
    *compare/*) echo '{"ahead_by":0,"files":[{"filename":"docs/help.md","status":"modified","additions":1,"deletions":0}]}' ;;
    *) exit 1 ;;
esac
"#,
    );
    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    for command in ["Land", "Once", "direct"] {
        let output = match command {
            "direct" => hub
                .cmd(&["gh", "land", "hgl-ai", "7", &head, "--timeout", "0s"])
                .env("PATH", dir)
                .env_remove("RUST_MIN_STACK")
                .output()
                .unwrap(),
            _ => hub
                .start_landing_helper(
                    "hgl-ai",
                    &head,
                    &main,
                    &landing_operation("hgl-ai", &head, 10, command == "Once"),
                )
                .wait_with_output()
                .unwrap(),
        };
        assert_eq!(output.status.code(), Some(3), "{command}: {}", err(&output));
        assert!(
            err(&output).contains("moved while checking the tier WAIT"),
            "{command}: {}",
            err(&output)
        );
        assert!(
            bus.lock_get("lock.land.hgl-ai").await.unwrap().is_none(),
            "{command}"
        );
        std::fs::remove_file(dir.join("main-read")).unwrap();
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn route_list_and_show_filter_before_the_limit() {
    let Some(hub) = Hub::start("route") else {
        return;
    };
    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    bus.provision().await.unwrap();
    let event = |id: &str, repo: &str, action: &str| hgl_ai_proto::routing::RoutingEvent {
        id: id.into(),
        at: hgl_ai_proto::utc_now_stamp(),
        task: hgl_ai_proto::TaskKey {
            repo: repo.into(),
            issue: 7,
        },
        trigger: 1,
        rule: "test".into(),
        action: action.into(),
        to: None,
        reason: "test".into(),
        candidates: vec![],
        state: "applied".into(),
        by: "coord".into(),
        supersedes: None,
    };
    let target = event("target", "foo.bar", "escalate");
    bus.publish_routing(
        "hgl.routing.event.foo=2ebar.7",
        &serde_json::to_vec(&target).unwrap(),
        "target",
    )
    .await
    .unwrap();
    let noise = serde_json::to_vec(&event("noise", "other", "review")).unwrap();
    for i in 0..10_001 {
        bus.publish_routing("hgl.routing.event.other.7", &noise, &format!("noise-{i}"))
            .await
            .unwrap();
    }
    assert_eq!(
        bus.routing_find("target").await.unwrap(),
        Some(target.clone())
    );
    assert!(bus.routing_find("missing").await.unwrap().is_none());
    let list = ok(&hub.run(&[
        "--json",
        "route",
        "list",
        "--repo",
        "FOO.BAR",
        "--exceptions",
    ]));
    let found: Vec<hgl_ai_proto::routing::RoutingEvent> = serde_json::from_str(&list).unwrap();
    assert_eq!(found, vec![target.clone()]);
    assert!(ok(&hub.run(&["route", "list", "--repo", "foo.bar"])).contains("target"));
    assert!(ok(&hub.run(&["route", "show", "target"])).contains("target"));
    let show = ok(&hub.run(&["--json", "route", "show", "target"]));
    assert_eq!(
        serde_json::from_str::<hgl_ai_proto::routing::RoutingEvent>(&show).unwrap(),
        target
    );
    assert!(out(&hub.run(&["route", "list", "--repo", "absent"])).is_empty());
    assert!(!hub.run(&["route", "show", "missing"]).status.success());
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn note_send_publishes_one_matching_event_beside_each_decision() {
    let Some(hub) = Hub::start("note-events") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let head = "f53393f1a64070639cdb34a8ad9ef0a752ce3101";
    for kind in ["ready", "receipt", "blocked"] {
        let body = if kind == "receipt" {
            serde_json::json!({
                "repo": "hgl-ai", "pr": 365, "head": head,
                "main": head,
                "reviewer": "w5", "family": "kimi", "model": "kimi-test/balanced",
                "verdict": "clean", "evidence": "test", "limitations": "live hub"
            })
            .to_string()
        } else {
            kind.into()
        };
        let sent = hub
            .cmd(&[
                "note",
                "send",
                "--from",
                "w5",
                "--to",
                "controller",
                "--kind",
                kind,
                "--repo",
                "hgl-ai",
                "--issue",
                "365",
                "--head",
                head,
                "--body",
                body.as_str(),
            ])
            .env_remove("HGL_AI_TASK_DIR")
            .env_remove("HGL_AI_ROLE")
            .output()
            .unwrap();
        assert!(sent.status.success(), "{kind}: {}", err(&sent));
        let events: Vec<hgl_ai_proto::Event> =
            serde_json::from_str(&ok(&hub.run(&["--json", "event", "tail", "--kind", kind])))
                .unwrap();
        assert_eq!(events.len(), 1, "{kind}");
        let event = &events[0];
        assert_eq!(event.by, "w5");
        assert_eq!(event.repo.as_deref(), Some("hgl-ai"));
        assert_eq!(event.commit.as_deref(), Some(head));
        assert_eq!(event.pr, (kind != "blocked").then_some(365));
        assert_eq!(event.task.as_ref().unwrap().issue, 365);
    }
    let refused = hub.run(&[
        "note",
        "send",
        "--from",
        "w5",
        "--to",
        "controller",
        "--kind",
        "ready",
        "--body",
        "missing head",
    ]);
    assert!(!refused.status.success());
    let all: Vec<hgl_ai_proto::Event> =
        serde_json::from_str(&ok(&hub.run(&["--json", "event", "tail"]))).unwrap();
    assert_eq!(all.len(), 3, "no event without its confirmed note");
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn event_tail_lists_newest_events_and_filters_by_kind() {
    let Some(hub) = Hub::start("event") else {
        return;
    };
    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    bus.provision().await.unwrap();
    let event = |id: &str, kind: hgl_ai_proto::EventKind| hgl_ai_proto::Event {
        v: 1,
        id: id.into(),
        at: hgl_ai_proto::utc_now_stamp(),
        by: "w5".into(),
        kind,
        repo: Some("hgl-ai".into()),
        commit: Some("f53393f1a64070639cdb34a8ad9ef0a752ce3101".into()),
        pr: None,
        merge: None,
        forge: None,
        task: None,
        note: None,
        turn: None,
        ending: None,
        progress: None,
        retry: None,
        tick: None,
        usage: None,
        refusal: None,
    };
    bus.publish_hub_event(&event("one", hgl_ai_proto::EventKind::Ready))
        .await
        .unwrap();
    bus.publish_hub_event(&event("two", hgl_ai_proto::EventKind::Run))
        .await
        .unwrap();

    let all: Vec<hgl_ai_proto::Event> =
        serde_json::from_str(&ok(&hub.run(&["--json", "event", "tail"]))).unwrap();
    assert_eq!(
        all.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
        ["one", "two"],
        "oldest first"
    );
    let ready: Vec<hgl_ai_proto::Event> = serde_json::from_str(&ok(
        &hub.run(&["--json", "event", "tail", "--kind", "ready"])
    ))
    .unwrap();
    assert_eq!(
        ready.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
        ["one"]
    );
    let runs = ok(&hub.run(&["--json", "event", "tail", "--kind", "run", "--n", "1"]));
    assert_eq!(
        serde_json::from_str::<Vec<hgl_ai_proto::Event>>(&runs)
            .unwrap()
            .len(),
        1
    );
    // A kind that is not an event kind is refused before the hub.
    assert!(
        !hub.run(&["event", "tail", "--kind", "no-such"])
            .status
            .success()
    );

    // A malformed retained row is skipped, never hiding the valid events.
    let client = async_nats::ConnectOptions::with_token(hub.token())
        .connect(&hub.url)
        .await
        .unwrap();
    async_nats::jetstream::new(client)
        .publish("hgl.events.ready", "not an event".into())
        .await
        .unwrap()
        .await
        .unwrap();
    let ready: Vec<hgl_ai_proto::Event> = serde_json::from_str(&ok(
        &hub.run(&["--json", "event", "tail", "--kind", "ready"])
    ))
    .unwrap();
    assert_eq!(
        ready.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
        ["one"]
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn coordinator_heartbeats_with_a_separate_main_node_client_config() {
    let Some(hub) = Hub::start("coord-main") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.power.main_node = true;
    cfg.power.portable = true;
    assert!(cfg.server.is_none());
    cfg.save(&hub.config).unwrap();
    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();

    let mut coord = hub
        .cmd(&["gh", "coord", "run"])
        .env("PATH", &hub.dir.0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(n) = bus
                .main_nodes()
                .await
                .unwrap()
                .into_iter()
                .find(|n| n.host == cfg.host)
            {
                break n.record().policy;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    coord.kill().unwrap();
    coord.wait().unwrap();
    let policy = result.expect("coordinator advertised its main-node policy");
    assert!(policy.main_node && policy.portable);
}

async fn uncapped_intake(bus: &Bus, repo: &str) {
    let row = serde_json::json!({
        "feature_intake":true, "observed":chrono::Utc::now().timestamp(),
        "cadence_secs":300, "through":0, "pending":[],
        "repos":{(repo):{"count":0, "pulls":[], "tasks":[]}}
    });
    bus.state_put("caps", &row.to_string()).await.unwrap();
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn assign_and_pick_worker_refuse_held_task_naming_seat_and_allow_after_end() {
    use hgl_ai_gh::exec::{Gh, Output};
    use hgl_ai_proto::{Family, HostRecord, Role, Runtime, Seat, SeatRecord, TaskKey, TreeRecord};

    struct OpenIssue;
    impl Gh for OpenIssue {
        async fn exec(&self, _args: Vec<String>, _: Option<Vec<u8>>) -> hgl_ai_gh::Result<Output> {
            Ok(Output {
                ok: true,
                stdout: serde_json::json!({
                    "number": 467,
                    "state": "open",
                    "labels": [{"name": "ready"}]
                })
                .to_string(),
                ..Default::default()
            })
        }
    }

    let Some(hub) = Hub::start("assign-held") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.github.owner = "owner".into();
    cfg.github.repos = vec!["demo".into()];
    cfg.github.implementor_pool.seats = vec![Seat::new("w1").unwrap(), Seat::new("w2").unwrap()];
    cfg.save(&hub.config).unwrap();

    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    bus.host_put(&HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "build-1".into(),
        bridge: None,
        seats: vec![
            SeatRecord {
                profile: None,
                seat: Seat::new("w1").unwrap(),
                role: Role::Implementor,
                runtime: Runtime::Codex,
                family: Family::Gpt,
                model: "gpt-6.2-sol".into(),
                effort: None,
                turn: None,
                held: None,
                activity: None,
            },
            SeatRecord {
                profile: None,
                seat: Seat::new("w2").unwrap(),
                role: Role::Implementor,
                runtime: Runtime::Codex,
                family: Family::Gpt,
                model: "gpt-6.2-sol".into(),
                effort: None,
                turn: None,
                held: None,
                activity: None,
            },
        ],
        memcap_gb: 32,
        work_root_free_gb: 500,
        min_free_gb: None,
        free_measured: true,
        updated_at: hgl_ai_proto::utc_now_stamp(),
        accounts_capable: true,
        seat_builds: None,
    })
    .await
    .unwrap();

    let task = TaskKey {
        repo: "demo".into(),
        issue: 467,
    };
    bus.tree_put(&TreeRecord {
        host: "build-1".into(),
        seat: Seat::new("w1").unwrap(),
        task: task.clone(),
        review: false,
        path: "work/w1/demo-467".into(),
        branch: Some("codex/q467-fix".into()),
        created_at: hgl_ai_proto::utc_now_stamp(),
        size_bytes: 0,
        families: vec![Family::Gpt],
        class: None,
        class_seq: None,
        class_stream: None,
        created_stream: None,
        seq: Some(10),
        notes_stream: None,
        handoff_seq: Some(10),
        assign_seq: None,
        assign_done_stream: None,
        assign_done_seq: Some(10),
        sequence_start: None,
    })
    .await
    .unwrap();

    // `gh pick-worker` refuses a task with a live tree and names the holding seat.
    uncapped_intake(&bus, "demo").await;
    let settings = hgl_ai_gh::Settings::from_config(&cfg).unwrap();
    let rec = hgl_ai_gh::routing::worker::recommend(&OpenIssue, &bus, &cfg, &settings, "demo", 467)
        .await
        .unwrap();
    assert_eq!(rec.seat, None);
    assert_eq!(rec.held_by, vec![Seat::new("w1").unwrap()]);
    assert!(rec.reason.contains("w1"), "{}", rec.reason);

    // `note send --kind assign` also refuses and names the holding seat.
    hub.install_configured_gh(
        "#!/bin/sh\necho '{\"number\":467,\"state\":\"open\",\"labels\":[]}'\n",
    );
    let run = |args: &[&str]| hub.cmd(args).env("PATH", &hub.dir.0).output().unwrap();
    let send_assign = |to: &str| {
        run(&[
            "note",
            "send",
            "--from",
            "controller",
            "--to",
            to,
            "--kind",
            "assign",
            "--repo",
            "demo",
            "--issue",
            "467",
            "--body",
            "[codex] Assign: demo#467",
        ])
    };
    let refused = send_assign("w2");
    assert!(!refused.status.success());
    let stderr = err(&refused);
    assert!(
        stderr.contains("already held by w1"),
        "expected holding seat in error: {stderr}"
    );

    // Once HGL_ENDED records a newer end for w1 (even if a stale tree remains), both
    // `gh pick-worker` and `note send --kind assign` allow a genuine reassignment.
    bus.ended_put(&Seat::new("w1").unwrap(), &task, 15)
        .await
        .unwrap();
    let rec = hgl_ai_gh::routing::worker::recommend(&OpenIssue, &bus, &cfg, &settings, "demo", 467)
        .await
        .unwrap();
    assert!(rec.seat.is_some(), "expected free seat after end: {rec:?}");
    assert!(rec.held_by.is_empty());
    ok(&send_assign("w2"));
    // An assign in transit occupies the seat before its bridge has created a tree.
    ok(&send_assign("w2"));
    let next = [
        "note",
        "send",
        "--from",
        "controller",
        "--to",
        "w2",
        "--kind",
        "assign",
        "--repo",
        "demo",
        "--issue",
        "468",
        "--body",
        "next",
    ];
    let refused = run(&next);
    assert_eq!(refused.status.code(), Some(3));
    assert!(
        err(&refused).contains("w2: holds demo#467"),
        "{}",
        err(&refused)
    );
    let mut bypass = next.to_vec();
    bypass.extend([
        "--second-task",
        "landing general | gate loses receipts | restore receipt lookup",
    ]);
    ok(&run(&bypass));
    assert!(
        bus.state_get("decisions.log")
            .await
            .unwrap()
            .unwrap()
            .value
            .contains(
                "--second-task landing general | gate loses receipts | restore receipt lookup"
            )
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn assign_and_pick_worker_respect_a_profile_rotation_limit() {
    use hgl_ai_gh::exec::{Gh, Output};
    use hgl_ai_proto::{
        Family, HostRecord, Role, Runtime, Seat, SeatRecord, UsageBucket, UsageRecord,
        account_fingerprint, utc_now_stamp, utc_stamp,
    };

    struct OpenIssue;
    impl Gh for OpenIssue {
        async fn exec(&self, args: Vec<String>, _: Option<Vec<u8>>) -> hgl_ai_gh::Result<Output> {
            let number: u64 = args
                .iter()
                .rev()
                .find_map(|arg| arg.rsplit('/').next()?.parse().ok())
                .unwrap_or(467);
            Ok(Output {
                ok: true,
                stdout: serde_json::json!({
                    "number": number,
                    "state": "open",
                    "labels": [{"name": "ready"}]
                })
                .to_string(),
                ..Default::default()
            })
        }
    }

    let Some(hub) = Hub::start("assign-rotation") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.github.owner = "owner".into();
    cfg.github.repos = vec!["demo".into()];
    cfg.github.implementor_pool.seats = vec![
        Seat::new("w1").unwrap(),
        Seat::new("w2").unwrap(),
        Seat::new("w3").unwrap(),
        Seat::new("w4").unwrap(),
    ];
    cfg.github.implementor_pool.max_active = 2;
    cfg.profile.insert(
        "claude-e-hn".into(),
        hgl_ai_config::Profile {
            runtime: Runtime::Claude,
            family: None,
            env_file: None,
            config_dir: Some("/nonexistent/hgl-ai-test/claude-e-hn".into()),
            oauth_token_file: None,
            rotation_limit: Some(85),
        },
    );
    cfg.seats.push(hgl_ai_config::SeatConfig {
        name: Seat::new("w4").unwrap(),
        role: Role::Implementor,
        binding: hgl_ai_config::Binding {
            runtime: Runtime::Claude,
            profile: Some("claude-e-hn".into()),
            family: None,
            tier: None,
            model: Some("claude-opus-5-5".into()),
            effort: None,
        },
        cost: None,
        qualities: Vec::new(),
        fallback: Vec::new(),
        memcap_gb: None,
        headless: false,
    });
    cfg.save(&hub.config).unwrap();
    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    let now = chrono::Utc::now();
    let record = |used: f64, observed: String| UsageRecord {
        profile: Some("claude-e-hn".into()),
        runtime: Runtime::Claude,
        account: account_fingerprint("claude-e-hn"),
        label: None,
        host: "host-a".into(),
        plan: None,
        observed_at: observed.clone(),
        collected_at: observed,
        source_age_s: 0,
        buckets: vec![
            UsageBucket {
                scope: "all".into(),
                window: "week".into(),
                used_pct: used,
                resets_at: None,
            },
            UsageBucket {
                scope: "fable".into(),
                window: "week".into(),
                used_pct: 10.0,
                resets_at: None,
            },
        ],
        exhaustion: vec![],
        limit_reached: None,
        unparsed: vec![],
        replaced_by: None,
    };
    bus.host_put(&HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "host-a".into(),
        bridge: None,
        seats: vec![
            SeatRecord {
                profile: Some("claude-e-hn".into()),
                seat: Seat::new("w1").unwrap(),
                role: Role::Implementor,
                runtime: Runtime::Codex,
                family: Family::Gpt,
                model: "gpt-6.2-sol".into(),
                effort: None,
                turn: None,
                held: None,
                activity: None,
            },
            SeatRecord {
                profile: None,
                seat: Seat::new("w2").unwrap(),
                role: Role::Implementor,
                runtime: Runtime::Codex,
                family: Family::Gpt,
                model: "gpt-6.2-sol".into(),
                effort: None,
                turn: None,
                held: None,
                activity: None,
            },
            SeatRecord {
                profile: None,
                seat: Seat::new("w4").unwrap(),
                role: Role::Implementor,
                runtime: Runtime::Claude,
                family: Family::Claude,
                model: "claude-opus-5-5".into(),
                effort: None,
                turn: None,
                held: None,
                activity: None,
            },
        ],
        memcap_gb: 32,
        work_root_free_gb: 500,
        min_free_gb: None,
        free_measured: true,
        updated_at: utc_now_stamp(),
        accounts_capable: true,
        seat_builds: None,
    })
    .await
    .unwrap();
    let settings = hgl_ai_gh::Settings::from_config(&cfg).unwrap();
    uncapped_intake(&bus, "demo").await;
    hub.install_configured_gh(
        "#!/bin/sh\necho '{\"number\":467,\"state\":\"open\",\"labels\":[]}'\n",
    );
    let send_assign = |to: &str, issue: u64| {
        hub.cmd(&[
            "note",
            "send",
            "--from",
            "controller",
            "--to",
            to,
            "--kind",
            "assign",
            "--repo",
            "demo",
            "--issue",
            &issue.to_string(),
            "--body",
            "work",
        ])
        .env("PATH", &hub.dir.0)
        .output()
        .unwrap()
    };
    let pick = |issue: u64| {
        let (bus, cfg, settings) = (&bus, &cfg, &settings);
        async move {
            hgl_ai_gh::routing::worker::recommend(&OpenIssue, bus, cfg, settings, "demo", issue)
                .await
                .unwrap()
        }
    };

    // Missing reading: the limited profile stays out of rotation.
    let rec = pick(467).await;
    assert_eq!(rec.seat, Some(Seat::new("w2").unwrap()), "{rec:?}");
    let w1 = rec
        .candidates
        .iter()
        .find(|c| c.seat == Seat::new("w1").unwrap())
        .unwrap();
    assert_eq!(
        w1.excluded_by,
        Some(hgl_ai_gh::routing::worker::Exclusion::RotationLimit)
    );
    let refused = send_assign("w1", 467);
    assert_eq!(refused.status.code(), Some(3), "{}", err(&refused));
    let why = err(&refused);
    assert!(
        why.contains("out of rotation") && why.contains("claude-e-hn"),
        "{why}"
    );

    // A stale reading (older than two collection intervals) still counts as over.
    bus.usage_put(&record(
        10.0,
        utc_stamp(now - chrono::TimeDelta::minutes(31)),
    ))
    .await
    .unwrap();
    assert!(
        pick(467)
            .await
            .seat
            .as_ref()
            .is_some_and(|s| s.as_str() == "w2")
    );
    assert!(!send_assign("w1", 467).status.success());

    // A fresh reading at the limit blocks; below it returns the seat to rotation.
    bus.usage_put(&record(
        85.0,
        utc_stamp(now - chrono::TimeDelta::minutes(5)),
    ))
    .await
    .unwrap();
    let rec = pick(467).await;
    assert_eq!(rec.seat, Some(Seat::new("w2").unwrap()), "{rec:?}");
    let refused = send_assign("w1", 467);
    assert_eq!(refused.status.code(), Some(3), "{}", err(&refused));
    assert!(err(&refused).contains("85% used"), "{}", err(&refused));

    bus.usage_put(&record(
        84.0,
        utc_stamp(now - chrono::TimeDelta::minutes(3)),
    ))
    .await
    .unwrap();
    let rec = pick(467).await;
    assert_eq!(rec.seat, Some(Seat::new("w1").unwrap()), "{rec:?}");
    // Accept an assignment while below the limit; it stays pending in transit.
    ok(&send_assign("w1", 467));

    // A newer observation of the same account from a native login overwrites the one KV
    // record and its profile field; the profile still follows the account.
    let mut native = record(45.0, utc_stamp(now - chrono::TimeDelta::minutes(1)));
    native.profile = None;
    bus.usage_put(&native).await.unwrap();
    let stored = bus.usage().await.unwrap();
    assert!(
        stored
            .iter()
            .any(|r| r.account == native.account && r.profile.is_none()),
        "{stored:?}"
    );
    let rec = pick(468).await;
    assert_eq!(rec.seat, Some(Seat::new("w1").unwrap()), "{rec:?}");

    // Another profile on the same account wins the KV record too; both still read the
    // account's fresh below-limit observation.
    let mut other = record(50.0, utc_stamp(now - chrono::TimeDelta::seconds(30)));
    other.profile = Some("claude-hh-ggl".into());
    bus.usage_put(&other).await.unwrap();
    let rec = pick(468).await;
    assert_eq!(rec.seat, Some(Seat::new("w1").unwrap()), "{rec:?}");

    // A fresh over-limit observation blocks a new task, but the pending assignment to
    // the same recipient stays exempt on resend and on the admission recheck.
    let mut over_other = record(95.0, utc_stamp(now - chrono::TimeDelta::seconds(10)));
    over_other.profile = Some("claude-hh-ggl".into());
    bus.usage_put(&over_other).await.unwrap();
    let rec = pick(468).await;
    assert_eq!(rec.seat, Some(Seat::new("w2").unwrap()), "{rec:?}");
    ok(&send_assign("w1", 467));
    let refused = send_assign("w1", 468);
    assert_eq!(refused.status.code(), Some(3), "{}", err(&refused));
    assert!(err(&refused).contains("95% used"), "{}", err(&refused));

    // A profile login change selects the newly reported account; the old account's
    // fresher below-limit observation must not admit work while the new one is over.
    let mut moved = record(90.0, utc_stamp(now - chrono::TimeDelta::seconds(5)));
    moved.profile = Some("claude-e-hn".into());
    moved.account = account_fingerprint("claude-e-hn-2");
    bus.usage_put(&moved).await.unwrap();
    let rec = pick(468).await;
    assert_eq!(rec.seat, Some(Seat::new("w2").unwrap()), "{rec:?}");

    let mut old_account = record(10.0, utc_stamp(now - chrono::TimeDelta::seconds(3)));
    old_account.profile = None;
    bus.usage_put(&old_account).await.unwrap();
    let rec = pick(468).await;
    assert_eq!(rec.seat, Some(Seat::new("w2").unwrap()), "{rec:?}");

    // A fresh below-limit observation of the new login returns the seat to rotation.
    let mut moved_healthy = record(20.0, utc_stamp(now - chrono::TimeDelta::seconds(1)));
    moved_healthy.profile = Some("claude-e-hn".into());
    moved_healthy.account = account_fingerprint("claude-e-hn-2");
    bus.usage_put(&moved_healthy).await.unwrap();
    let rec = pick(468).await;
    assert_eq!(rec.seat, Some(Seat::new("w1").unwrap()), "{rec:?}");

    // The identity is per serving host and profile: another host's same profile name on
    // another account is over the limit without blocking this host's healthy login.
    bus.host_put(&HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "host-b".into(),
        bridge: None,
        seats: vec![SeatRecord {
            profile: Some("claude-e-hn".into()),
            seat: Seat::new("w3").unwrap(),
            role: Role::Implementor,
            runtime: Runtime::Codex,
            family: Family::Gpt,
            model: "gpt-6.2-sol".into(),
            effort: None,
            turn: None,
            held: None,
            activity: None,
        }],
        memcap_gb: 32,
        work_root_free_gb: 500,
        min_free_gb: None,
        free_measured: true,
        updated_at: utc_now_stamp(),
        accounts_capable: true,
        seat_builds: None,
    })
    .await
    .unwrap();
    let mut moved_other_host = record(95.0, utc_stamp(now));
    moved_other_host.host = "host-b".into();
    moved_other_host.account = account_fingerprint("claude-e-hn-3");
    bus.usage_put(&moved_other_host).await.unwrap();
    let rec = pick(469).await;
    assert_eq!(rec.seat, Some(Seat::new("w1").unwrap()), "{rec:?}");
    let refused = send_assign("w3", 469);
    assert_eq!(refused.status.code(), Some(3), "{}", err(&refused));
    assert!(err(&refused).contains("95% used"), "{}", err(&refused));

    // A live native binding (profile=None) does not fall back to its configured primary
    // profile, in pick or assign, even while that primary is over the limit.
    let mut moved_over = record(95.0, utc_stamp(now));
    moved_over.profile = Some("claude-e-hn".into());
    moved_over.account = account_fingerprint("claude-e-hn-2");
    bus.usage_put(&moved_over).await.unwrap();
    let rec = pick(469).await;
    assert_eq!(rec.seat, Some(Seat::new("w2").unwrap()), "{rec:?}");
    let w4 = rec
        .candidates
        .iter()
        .find(|c| c.seat == Seat::new("w4").unwrap())
        .unwrap();
    assert_eq!(w4.excluded_by, None, "{w4:?}");
    ok(&send_assign("w4", 469));
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn assign_ninth_in_flight_refused_before_any_bridge_creates_a_tree() {
    let Some(hub) = Hub::start("assign-cap") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.github.owner = "owner".into();
    cfg.github.repos = vec!["demo".into()];
    cfg.github.implementor_pool.seats = (1..=8)
        .map(|i| hgl_ai_proto::Seat::new(format!("w{i}")).unwrap())
        .collect();
    cfg.fleet.open_prs.insert("demo".into(), 8);
    cfg.save(&hub.config).unwrap();
    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    hub.install_configured_gh(r#"#!/bin/sh
for arg do
  case "$arg" in
    */issues/[1-9]) printf '{"number":%s,"state":"open"}\n' "${arg##*/}"; exit 0 ;;
  esac
done
case "$*" in
  *pulls?state=open*) echo '[{"number":101,"state":"open","head":{"ref":"work","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"owner/demo"}},"draft":true}]' ;;
  *) exit 2 ;;
esac
"#);
    let run = |args: &[&str]| hub.cmd(args).env("PATH", &hub.dir.0).output().unwrap();
    let assign = |i: u64, extra: &[&str]| {
        let seat = format!("w{i}");
        let issue = i.to_string();
        let mut args = vec![
            "note",
            "send",
            "--from",
            "controller",
            "--to",
            &seat,
            "--kind",
            "assign",
            "--repo",
            "demo",
            "--issue",
            &issue,
            "--body",
            "work",
        ];
        args.extend_from_slice(extra);
        run(&args)
    };
    let missing = assign(1, &[]);
    assert_eq!(missing.status.code(), Some(3), "{}", err(&missing));
    assert!(err(&missing).contains("cap not read: demo"));
    let head = "a".repeat(40);
    let mut row = serde_json::json!({
        "observed":chrono::Utc::now().timestamp(), "cadence_secs":300, "through":0, "pending":[],
        "feature_intake":true,
        "repos":{"demo":{"cap":8, "count":1, "main":head, "tasks":[],
            "pulls":[{"number":101, "head":head, "branch":"work", "ready":false,
                     "clean":false, "exempt":false, "reason":"draft"}]}}
    });
    let check = || hub.run(&["--json", "config", "check", hub.config.to_str().unwrap()]);
    let mut omitted = row.clone();
    omitted["repos"] = serde_json::json!({});
    bus.state_put("caps", &omitted.to_string()).await.unwrap();
    let warning = check();
    assert_eq!(ok(&warning).trim(), "[]");
    assert!(err(&warning).contains("cap not read: demo (no current capacity row)"));
    for (cap, reason) in [
        (None, "coordinator has no cap for demo (local cap 8)"),
        (
            Some(4),
            "cap mismatch for demo (coordinator cap 4, local cap 8)",
        ),
    ] {
        row["repos"]["demo"]["cap"] = serde_json::json!(cap);
        bus.state_put("caps", &row.to_string()).await.unwrap();
        let refused = assign(1, &[]);
        assert_eq!(refused.status.code(), Some(3));
        assert!(err(&refused).contains(reason), "{}", err(&refused));
        let warning = check();
        assert_eq!(ok(&warning).trim(), "[]");
        assert!(err(&warning).contains(reason), "{}", err(&warning));
    }
    row["repos"]["demo"]["cap"] = serde_json::json!(8);
    bus.state_put("caps", &row.to_string()).await.unwrap();
    let matched = check();
    ok(&matched);
    assert!(!err(&matched).contains("[fleet.open_prs]"));
    let mut paused = row.clone();
    paused["feature_intake"] = serde_json::json!(false);
    bus.state_put("caps", &paused.to_string()).await.unwrap();
    let stop = assign(1, &[]);
    assert_eq!(stop.status.code(), Some(3));
    assert!(
        err(&stop).contains("feature intake paused"),
        "{}",
        err(&stop)
    );
    bus.state_put("caps", &row.to_string()).await.unwrap();

    // A coordinator-only cap must stop both entry points even below the limit.
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    let mut uncapped = cfg.clone();
    uncapped.fleet.open_prs.clear();
    uncapped.save(&hub.config).unwrap();
    let reason = "no local cap for demo (coordinator cap 8)";
    let refused = assign(1, &[]);
    assert_eq!(refused.status.code(), Some(3), "{}", err(&refused));
    assert!(err(&refused).contains(reason), "{}", err(&refused));
    let pick = run(&["gh", "pick-worker", "demo", "1"]);
    assert_eq!(pick.status.code(), Some(3), "{}", err(&pick));
    assert!(out(&pick).contains(reason), "{}", out(&pick));
    // An unreadable inventory must not erase the only evidence of a cap.
    let no_forge = hub
        .cmd(&["gh", "pick-worker", "demo", "1"])
        .env("PATH", hub.dir.0.join("empty"))
        .output()
        .unwrap();
    assert_eq!(no_forge.status.code(), Some(3), "{}", err(&no_forge));
    assert!(out(&no_forge).contains(reason), "{}", out(&no_forge));
    let warning = check();
    assert_eq!(ok(&warning).trim(), "[]");
    assert!(err(&warning).contains(reason));
    let mut stale = row.clone();
    stale["observed"] = serde_json::json!(1);
    bus.state_put("caps", &stale.to_string()).await.unwrap();
    let expired = assign(1, &[]);
    assert!(
        err(&expired).contains("cap not read: demo"),
        "{}",
        err(&expired)
    );
    let pick = run(&["gh", "pick-worker", "demo", "1"]);
    assert!(out(&pick).contains("cap not read: demo"), "{}", out(&pick));
    bus.state_put("caps", &row.to_string()).await.unwrap();
    cfg.save(&hub.config).unwrap();

    let staged = hub.dir.0.join("coordinator.toml");
    let compare = || {
        hub.run(&[
            "config",
            "check",
            hub.config.to_str().unwrap(),
            "--coordinator",
            staged.to_str().unwrap(),
        ])
    };
    cfg.github.repos = vec!["other".into()];
    cfg.save(&staged).unwrap();
    let offline = compare();
    ok(&offline);
    assert!(err(&offline).contains("demo is missing from coordinator github.repos"));
    cfg.fleet.open_prs = [("other".into(), 2)].into();
    cfg.save(&staged).unwrap();
    let offline = compare();
    ok(&offline);
    assert!(err(&offline).contains("coordinator has no cap for demo"));
    assert!(err(&offline).contains("no local cap for other"));
    for i in 1..=7 {
        ok(&assign(i, &[]));
    }
    let ninth = assign(8, &[]);
    assert_eq!(ninth.status.code(), Some(3), "{}", err(&ninth));
    let pick = run(&["gh", "pick-worker", "demo", "8"]);
    assert_eq!(pick.status.code(), Some(3), "{}", err(&pick));
    let line = out(&pick);
    assert!(
        line.starts_with("cap reached: demo 8 of 8 (#101 draft"),
        "{line}"
    );
    assert!(line.contains("task #7 no open pull request"));
    assert!(err(&ninth).contains(line.trim()), "{}", err(&ninth));
    // Even while paused, a resend and the logged landing fix below can proceed.
    bus.state_put("caps", &paused.to_string()).await.unwrap();
    ok(&assign(7, &[]));
    assert!(
        !assign(8, &["--over-cap", "   ", "--second-task", "valid"])
            .status
            .success()
    );
    assert!(bus.state_get("decisions.log").await.unwrap().is_none());
    assert!(
        !assign(8, &["--over-cap", "priority repair"])
            .status
            .success()
    );
    ok(&assign(
        8,
        &[
            "--over-cap",
            "landing #101 | merge queue stalls | fix queue wakeup",
        ],
    ));
    assert!(
        bus.state_get("decisions.log")
            .await
            .unwrap()
            .unwrap()
            .value
            .contains("--over-cap landing #101 | merge queue stalls | fix queue wakeup")
    );
    ok(&hub.run(&[
        "note",
        "send",
        "--from",
        "controller",
        "--to",
        "w8",
        "--kind",
        "sendback",
        "--repo",
        "demo",
        "--issue",
        "8",
        "--head",
        &head,
        "--body",
        "fix findings",
    ]));
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn schedule_cli_add_list_trigger_and_remove() {
    let Some(hub) = Hub::start("schedule") else {
        return;
    };
    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    bus.provision().await.unwrap();

    // Add a dynamic schedule via the CLI.
    let added: serde_json::Value = serde_json::from_str(&ok(&hub.run(&[
        "--json",
        "schedule",
        "add",
        "watch",
        "--every",
        "5m",
        "--grace",
        "1m",
        "--not-after",
        "2m",
    ])))
    .unwrap();
    assert_eq!(added["schedule"], "watch");
    assert_eq!(added["spec"], "every 5m");

    // Step the scheduler engine at t=100 to reconcile `watch` into HGL_TIMERS.
    let store = hgl_ai_bus::timers::TimerStore::try_acquire(&bus, "hub-1:1")
        .await
        .unwrap();
    let mut backend = hgl_ai_bus::scheduler::BusSchedulerBackend::new(&bus, store);
    let mut engine = hgl_ai_bus::scheduler::SchedulerEngine::new("hub-1:1", Vec::new());
    engine.step(&mut backend, 100).await.unwrap();

    // `schedule list` shows it with its next instant.
    let listed: Vec<serde_json::Value> =
        serde_json::from_str(&ok(&hub.run(&["--json", "schedule", "list"]))).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["name"], "watch");
    assert_eq!(listed[0]["source"], "dynamic");
    assert_eq!(listed[0]["last_ran"], serde_json::Value::Null);
    assert_eq!(listed[0]["next"], hgl_ai_proto::timer::secs_to_stamp(300));

    // `schedule trigger watch` writes the manual trigger request; stepping emits a manual tick.
    let trig: serde_json::Value =
        serde_json::from_str(&ok(&hub.run(&["--json", "schedule", "trigger", "watch"]))).unwrap();
    assert_eq!(trig["schedule"], "watch");
    let step = engine.step(&mut backend, 150).await.unwrap();
    assert_eq!(step.manual_ticks_published, 1);

    // `event tail --kind tick` shows the manual tick event.
    let ticks: Vec<hgl_ai_proto::Event> =
        serde_json::from_str(&ok(&hub.run(&["--json", "event", "tail", "--kind", "tick"])))
            .unwrap();
    assert_eq!(ticks.len(), 1);
    let payload = ticks[0].tick.as_ref().unwrap();
    assert_eq!(payload.schedule, "watch");
    assert!(payload.manual);

    // `schedule remove watch` deletes the dynamic schedule; next step removes its state.
    ok(&hub.run(&["schedule", "remove", "watch"]));
    engine.step(&mut backend, 160).await.unwrap();
    let after: Vec<serde_json::Value> =
        serde_json::from_str(&ok(&hub.run(&["--json", "schedule", "list"]))).unwrap();
    assert!(after.is_empty());
    assert!(backend.into_store().release().await.unwrap());
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn land_pending_reconciles_the_durable_asks_and_status_flags_their_age() {
    use hgl_ai_proto::{Kind, Note};

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const D: &str = "dddddddddddddddddddddddddddddddddddddddd";
    const E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    const F: &str = "ffffffffffffffffffffffffffffffffffffffff";

    let Some(hub) = Hub::start("land-pending") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.github.owner = "operator".into();
    cfg.github.repos = vec!["alpha".into()];
    cfg.save(&hub.config).unwrap();
    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    let controller = Seat::new("controller").unwrap();
    let operator = Seat::new("operator").unwrap();
    let mut seqs = Vec::new();
    for (pr, head, receipt) in [
        (7, A, "first receipt"),
        (7, A, "replacement receipt"),
        (8, B, "withdrawn receipt"),
        (9, C, "merged receipt"),
        (10, D, "moved-head receipt"),
        (11, E, "current receipt"),
        (13, F, "missing PR receipt"),
    ] {
        let mut note = Note::new(
            controller.clone(),
            operator.clone(),
            Kind::Note,
            format!("Land: alpha#{pr} head {head}, {receipt}\n"),
        );
        note.created_at = "20261206T000000Z".into();
        note.repo = Some("alpha".into());
        note.issue = pr;
        note.head = Some(head.into());
        seqs.push(bus.send(&note).await.unwrap().seq);
    }
    let mut foreign = Note::new(
        Seat::new("w1").unwrap(),
        operator.clone(),
        Kind::Note,
        format!("Land: alpha#12 head {F}, foreign receipt"),
    );
    foreign.repo = Some("alpha".into());
    foreign.issue = 12;
    bus.send(&foreign).await.unwrap();

    let mut withdrawal = Note::new(
        controller.clone(),
        operator.clone(),
        Kind::Note,
        format!("Land update: alpha#8 head {B}. Land ask is withdrawn.\n"),
    );
    withdrawal.repo = Some("alpha".into());
    withdrawal.issue = 8;
    bus.send(&withdrawal).await.unwrap();
    let mut landed = Note::new(
        controller.clone(),
        Seat::broadcast(),
        Kind::Landed,
        "Landed: alpha#9\n",
    );
    landed.repo = Some("alpha".into());
    landed.issue = 9;
    landed.pr = Some(9);
    landed.head = Some(C.into());
    landed.base = Some(F.into());
    bus.send(&landed).await.unwrap();

    let dir = &hub.dir.0;
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../gh/tests/fixtures/pr-open.json")).unwrap();
    for (pr, head) in [(7, A), (10, F), (11, E)] {
        let mut pull = fixture.clone();
        pull["number"] = pr.into();
        pull["head"]["sha"] = head.into();
        std::fs::write(dir.join(format!("pull-{pr}")), pull.to_string()).unwrap();
    }
    hub.install_configured_gh(
        r#"#!/bin/sh
case "$*" in
    *repos/operator/alpha/pulls/7) exec /bin/cat "$GH_CONFIG_DIR/pull-7" ;;
    *repos/operator/alpha/pulls/10) exec /bin/cat "$GH_CONFIG_DIR/pull-10" ;;
    *repos/operator/alpha/pulls/11) exec /bin/cat "$GH_CONFIG_DIR/pull-11" ;;
    *repos/operator/alpha/pulls/13) echo 'gh: Not Found (HTTP 404)' >&2; exit 1 ;;
    *) exit 1 ;;
esac
"#,
    );
    let pending = || {
        hub.cmd(&["--json", "land", "pending"])
            .env("PATH", dir)
            .env("GH_CONFIG_DIR", dir)
            .output()
            .unwrap()
    };
    let output = pending();
    let entries: Vec<serde_json::Value> = serde_json::from_str(&ok(&output)).unwrap();
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert_eq!(entries[0]["pr"], 7);
    assert_eq!(entries[0]["seq"], seqs[0]);
    let (stream, _) = bus.notes_tail().await.unwrap();
    assert_eq!(entries[0]["stream"], stream);
    let identity = format!("ask seq {}, stream {stream}", seqs[0]);
    let text = hub
        .cmd(&["land", "pending"])
        .env("PATH", dir)
        .env("GH_CONFIG_DIR", dir)
        .output()
        .unwrap();
    assert!(ok(&text).contains(&identity));
    assert!(
        entries[0]["body"]
            .as_str()
            .unwrap()
            .contains("replacement receipt")
    );
    assert_eq!(entries[1]["pr"], 11);
    assert!(entries.iter().all(|entry| entry["overdue"] == true));

    let output = hub
        .cmd(&[
            "status",
            "post",
            "--from",
            "controller",
            "--body",
            "Fleet status",
        ])
        .env("PATH", dir)
        .env("GH_CONFIG_DIR", dir)
        .output()
        .unwrap();
    ok(&output);
    let statuses = hgl_ai_owner::statuses(&bus, chrono::DateTime::UNIX_EPOCH, 1)
        .await
        .unwrap();
    let report = &statuses[0].1.body;
    assert!(report.contains("Land asks waiting over 30 min"), "{report}");
    assert!(report.contains(&identity), "{report}");
    assert!(report.contains("alpha#7"), "{report}");
    assert!(report.contains("alpha#11"), "{report}");

    let mut withdrawal = Note::new(
        controller.clone(),
        operator,
        Kind::Note,
        "Land update: alpha#11. Land ask is withdrawn.\n",
    );
    withdrawal.repo = Some("alpha".into());
    withdrawal.issue = 11;
    bus.send(&withdrawal).await.unwrap();
    landed.issue = 7;
    landed.pr = Some(7);
    landed.head = Some(A.into());
    landed.body = "Landed: alpha#7\n".into();
    bus.send(&landed).await.unwrap();
    assert_eq!(ok(&pending()).trim(), "[]");
}

#[tokio::test]
async fn resend_assign_checks_pause_repo_and_seat_before_replaying_once() {
    use hgl_ai_proto::{Kind, Note};
    let Some(hub) = Hub::start("resend-assign") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.github.owner = "owner".into();
    cfg.github.repos = vec!["demo".into()];
    cfg.github.implementor_pool.max_active = 1;
    let seat = Seat::new("w1").unwrap();
    cfg.github.implementor_pool.seats = vec![seat.clone()];
    let b = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    hub.install_configured_gh(
        r#"#!/bin/sh
for arg do
  case "$arg" in
    */issues/2) echo '{"number":2,"state":"open"}'; exit 0 ;;
  esac
done
case "$*" in
  *pulls?state=open*) echo '[]' ;;
  *) exit 2 ;;
esac
"#,
    );
    let mut inbox = b.inbox(&seat).await.unwrap();
    let mut note = Note::new(
        Seat::new("controller").unwrap(),
        seat.clone(),
        Kind::Assign,
        "work",
    );
    note.repo = Some("demo".into());
    note.issue = 1;
    let source = b.send(&note).await.unwrap().seq;
    inbox
        .fetch(1, Duration::ZERO)
        .await
        .unwrap()
        .pop()
        .unwrap()
        .ack()
        .await
        .unwrap();
    let run = || {
        hub.cmd(&[
            "note",
            "resend",
            "--seat",
            "w1",
            "--seq",
            &source.to_string(),
        ])
        .env("PATH", &hub.dir.0)
        .output()
        .unwrap()
    };
    for (cap, enabled, reason) in [
        (1, false, "feature intake paused"),
        (1, true, "cap reached: demo 1 of 1"),
        (2, true, "w1: holds demo#2"),
    ] {
        cfg.fleet.open_prs.insert("demo".into(), cap);
        cfg.save(&hub.config).unwrap();
        let row = serde_json::json!({"observed":chrono::Utc::now().timestamp(),"cadence_secs":300,
            "through":0,"pending":[],"feature_intake":enabled,
            "repos":{"demo":{"cap":cap,"count":0,"pulls":[],"tasks":[]}}});
        b.state_put("caps", &row.to_string()).await.unwrap();
        if enabled && cap == 1 {
            note.issue = 2;
            b.send(&note).await.unwrap();
        }
        let before = b.notes_tail().await.unwrap();
        let refusal = run();
        assert!(
            !refusal.status.success() && out(&refusal).contains(reason),
            "{} {}",
            out(&refusal),
            err(&refusal)
        );
        assert_eq!(b.notes_tail().await.unwrap(), before);
    }
    b.ended_put(
        &seat,
        &note.task().unwrap(),
        b.notes_tail().await.unwrap().1,
    )
    .await
    .unwrap();
    assert!(ok(&run()).contains("sent again as seq"));
    let id = hgl_ai_proto::resend_note_id(&seat, source);
    let sent = b
        .retained_note(Some(&seat), source + 1, &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sent.note.issue, 1);
    assert!(ok(&run()).contains("already sent again"));
    assert_eq!(b.notes_tail().await.unwrap().1, sent.seq);
}
