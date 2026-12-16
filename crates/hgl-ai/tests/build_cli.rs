//! `hgl-ai build` and `hgl-ai builder`, run as the binary against a live
//! `nats-server -js` in the integration tier (`--features integration-tests`; a missing
//! `nats-server` fails): a builder service and `build run --platform P` through the hub,
//! P this host's own platform, on a fixture repository whose recipe has a passing and a
//! failing step.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

#[cfg(feature = "integration-tests")]
use hgl_ai_proto::build::BuilderRecord;
use hgl_ai_proto::build::Platform;

#[cfg(feature = "integration-tests")]
#[path = "build_cli/handoff.rs"]
mod handoff;

/// This host's platform: the one its builder advertises and builds.
fn platform() -> &'static str {
    Platform::current()
        .expect("a linux, macos or windows host")
        .as_str()
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        // A process-wide counter keeps concurrent tests apart: a wall-clock stamp
        // and the pid can coincide for two tests starting in the same tick, which
        // let one test see another's logs and recipe (hgl-ai#306).
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "build-cli-{tag}-{}-{stamp}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Scratch(p)
    }
}

#[test]
fn concurrent_scratch_dirs_are_distinct() {
    let dirs: Vec<Scratch> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..16 {
            handles.push(scope.spawn(|| Scratch::new("turn-term")));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut seen = std::collections::BTreeSet::new();
    for d in &dirs {
        assert!(
            seen.insert(d.0.clone()),
            "duplicate scratch dir: {}",
            d.0.display()
        );
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Kills its process on drop.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The hub and the FIFO reader both outlive the process producing their events.
struct Producer {
    child: tokio::process::Child,
    log: PathBuf,
}

impl Producer {
    fn spawn(command: Command, log: PathBuf) -> Self {
        let child = tokio::process::Command::from(command)
            .kill_on_drop(true)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        Self { child, log }
    }

    async fn expect_event<T>(&mut self, name: &str, event: impl Future<Output = T>) -> T {
        tokio::select! {
            value = event => value,
            status = self.child.wait() => panic!(
                "producer exited before {name} ({})\n{}",
                status.unwrap(),
                std::fs::read_to_string(&self.log).unwrap_or_default()
            ),
        }
    }
}

#[tokio::test]
#[should_panic(
    expected = "producer exited before shell readiness (exit status: 17)\nfixture failed"
)]
async fn producer_exit_reports_its_status_and_log_without_a_fifo_signal() {
    let dir = Scratch::new("early-exit");
    let started = hgl_ai_test_hub::signal::Signal::new(&dir.0.join("ready"));
    let mut command = Command::new("sh");
    command.args(["-c", "echo 'fixture failed' >&2; exit 17"]);
    let mut producer = Producer::spawn(command, dir.0.join("shell.log"));
    producer
        .expect_event("shell readiness", started.next())
        .await;
}

#[cfg(feature = "integration-tests")]
struct Hub {
    _nats: hgl_ai_test_hub::TestHub,
    dir: Scratch,
    config: PathBuf,
}

/// The built binary, its Git discovery bounded to the scratch tree.
///
/// Warms the binary once per test process before any caller starts a startup
/// deadline: on macOS, launching a freshly linked binary across dozens of
/// parallel test threads serializes in first-execution validation (hgl-ai#1305).
fn hgl_ai() -> Command {
    static WARM: std::sync::Once = std::sync::Once::new();
    WARM.call_once(|| {
        let status = bin_cmd()
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("warm hgl-ai binary");
        assert!(status.success(), "warm hgl-ai --version failed: {status}");
    });
    bin_cmd()
}

fn bin_cmd() -> Command {
    let mut c = in_scratch(Command::new(env!("CARGO_BIN_EXE_hgl-ai")));
    c.env(hgl_ai_config::install::TEST_BUNDLED_PROFILE, "1");
    c
}

/// Bounds `c`'s Git discovery to the scratch tree (hgl-ai#1196): a plain fixture
/// directory under a target dir inside a checkout (GitHub CI's layout) does not find
/// that checkout.
fn in_scratch(mut c: Command) -> Command {
    c.env("GIT_CEILING_DIRECTORIES", env!("CARGO_TARGET_TMPDIR"));
    c
}

fn git(dir: &Path, args: &[&str]) -> String {
    let o = in_scratch(Command::new("git"))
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
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[cfg(feature = "integration-tests")]
impl Hub {
    fn start(tag: &str) -> Option<Hub> {
        hgl_ai_test_hub::nats_server(cfg!(feature = "integration-tests"))?;
        let dir = Scratch::new(tag);
        let token = format!("build{}", std::process::id());
        let nats = hgl_ai_test_hub::HubOptions::flags()
            .dir(&dir.0)
            .auth_token(&token)
            .require(cfg!(feature = "integration-tests"))
            .try_start()?;
        let token_file = dir.0.join("hub.token");
        std::fs::write(&token_file, format!("{token}\n")).unwrap();
        let config = dir.0.join("config.toml");
        let mut cfg = hgl_ai_config::Config::new("lab1");
        cfg.hub.url = nats.url().to_string();
        cfg.hub.token_file = token_file.display().to_string();
        cfg.paths.work_root = dir.0.join("work").display().to_string();
        cfg.paths.data_dir = dir.0.join("data").display().to_string();
        cfg.github.clone_url = format!("{}/remotes/{{repo}}.git", dir.0.display());
        cfg.builder.toolchains = vec!["git".into()];
        // These tests count executions: identical jobs each run (BUILD-26 off).
        cfg.builder.dedupe = false;
        // The hub's builder builds no Rust: a macOS session lane seeds no toolchain
        // (hgl-ai#778).
        cfg.builder.rust = false;
        cfg.save(&config).unwrap();
        Some(Hub {
            _nats: nats,
            dir,
            config,
        })
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = hgl_ai();
        c.arg("--config")
            .arg(&self.config)
            .args(args)
            .env_remove("HGL_AI_SEAT")
            .env_remove("HGL_AI_TASK_DIR")
            .env_remove("HGL_AI_TURN")
            .env_remove("HGL_AI_CONFIG")
            .env_remove("HGL_AI_HUB_CREDENTIAL")
            .env_remove("HGL_AI_RECIPE_SOURCE_CONFIG")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn connection(&self) -> (tokio::runtime::Runtime, hgl_ai_bus::Bus) {
        let cfg = hgl_ai_config::Config::load(&self.config).unwrap();
        // Use only this fixture's credential, even in a seat with an override.
        let fixture = hgl_ai_bus::read_credential(Path::new(&cfg.hub.token_file)).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let bus = runtime
            .block_on(hgl_ai_bus::Bus::connect_configured(&cfg, fixture))
            .unwrap();
        (runtime, bus)
    }

    fn ready_builder(
        &self,
        command: Command,
    ) -> (tokio::runtime::Runtime, hgl_ai_bus::Bus, Producer) {
        let (runtime, bus) = self.connection();
        let builder = runtime.block_on(async {
            let mut builder = Producer::spawn(command, self.dir.0.join("builder.log"));
            builder
                .expect_event(
                    "builder readiness",
                    bus.wait_builder("lab1", BuilderRecord::ready),
                )
                .await
                .unwrap();
            builder
        });
        (runtime, bus, builder)
    }

    fn listed_builder(&self) -> BuilderRecord {
        let o = self.run(&["--json", "builder", "list"]);
        assert!(o.status.success(), "{}", text(&o));
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|l| serde_json::from_str::<BuilderRecord>(l).unwrap())
            .find(|b| b.label == "lab1")
            .unwrap_or_else(|| panic!("{}", text(&o)))
    }

    /// JetStream API requests the hub has answered so far.
    fn api_requests(&self) -> u64 {
        let cfg = hgl_ai_config::Config::load(&self.config).unwrap();
        let token = std::fs::read_to_string(cfg.hub.token_file).unwrap();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let c = async_nats::ConnectOptions::with_token(token.trim().to_string())
                .connect(cfg.hub.url.as_str())
                .await
                .unwrap();
            async_nats::jetstream::new(c)
                .query_account()
                .await
                .unwrap()
                .requests
                .total
        })
    }
}

fn text(o: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        o.status.code(),
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[cfg(feature = "integration-tests")]
#[test]
fn stop_stale_requires_local_proof_and_can_be_retried() {
    use hgl_ai_build::{orphan::ForegroundRun, store};
    use hgl_ai_proto::build::{BuildStatus, StepStatus, Summary};

    let Some(hub) = Hub::start("stop-stale") else {
        return;
    };
    let init = hub.run(&["init"]);
    assert!(init.status.success(), "{}", text(&init));
    let cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    let (runtime, bus) = hub.connection();
    let id = "20991207-180001-aaaaaa";
    let run: Summary = serde_json::from_value(serde_json::json!({
        "v": 1, "id": id, "repo": "demo", "host": cfg.host, "platform": platform(),
        "executor": "local", "status": "paused", "started_at": "20991207T180001Z",
        "log_dir": "", "steps": [
            {"name": "first", "status": "pass"},
            {"name": "second", "status": "running"}
        ]
    }))
    .unwrap();
    runtime.block_on(store::run_put(&bus, &run)).unwrap();
    let stop = || hub.run(&["build", "stop", "--stale", id, "--json"]);
    let unconfirmed = stop();
    assert!(!unconfirmed.status.success(), "{}", text(&unconfirmed));
    let supervisor = ForegroundRun::register(&cfg, id).unwrap();
    supervisor.record_start(&run).unwrap();
    let live = stop();
    assert!(!live.status.success(), "{}", text(&live));
    assert_eq!(
        runtime.block_on(store::run_get(&bus, id)).unwrap(),
        Some(run)
    );
    drop(supervisor);

    let missing_flag = hub.run(&["build", "stop", id]);
    assert!(!missing_flag.status.success(), "{}", text(&missing_flag));
    let stopped = stop();
    assert!(stopped.status.success(), "{}", text(&stopped));
    let summary: Summary = serde_json::from_slice(&stopped.stdout).unwrap();
    assert_eq!(summary.status, BuildStatus::Stopped);
    assert_eq!(summary.steps[0].status, StepStatus::Pass);
    assert_eq!(summary.steps[1].status, StepStatus::Stopped);
    let (_, revision) = runtime
        .block_on(store::run_revision(&bus, id))
        .unwrap()
        .unwrap();
    let repeat = stop();
    assert!(repeat.status.success(), "{}", text(&repeat));
    assert_eq!(
        runtime.block_on(store::run_revision(&bus, id)).unwrap(),
        Some((summary.clone(), revision))
    );

    let mut legacy = summary;
    legacy.id = "20991207-180002-bbbbbb".into();
    legacy.status = BuildStatus::Running;
    legacy.reason = None;
    legacy.ended_at = None;
    let log_root = hub.dir.0.join("legacy-logs");
    let log_dir = log_root.join(&legacy.id);
    std::fs::create_dir_all(&log_dir).unwrap();
    store::write_status(&log_dir, &legacy).unwrap();
    runtime.block_on(store::run_put(&bus, &legacy)).unwrap();
    let stop_legacy = || {
        hub.run(&[
            "build",
            "stop",
            "--stale",
            &legacy.id,
            "--log-dir",
            log_root.to_str().unwrap(),
        ])
    };
    std::fs::write(log_dir.join("pid"), std::process::id().to_string()).unwrap();
    let live = stop_legacy();
    assert!(!live.status.success(), "{}", text(&live));
    std::fs::write(log_dir.join("pid"), i32::MAX.to_string()).unwrap();
    let gone = stop_legacy();
    assert!(gone.status.success(), "{}", text(&gone));
}

#[cfg(feature = "integration-tests")]
#[test]
fn seat_local_orphans_with_missing_logs_need_a_matching_start_stamp() {
    use hgl_ai_build::{orphan::ForegroundRun, store};
    use hgl_ai_config::Config;
    use hgl_ai_proto::build::{BuildStatus, Summary};

    let Some(hub) = Hub::start("missing-run-evidence") else {
        return;
    };
    let mut cfg = Config::load(&hub.config).unwrap();
    cfg.seats.push(
        toml::from_str("name = 'w1'\nrole = 'implementor'\nruntime = 'codex'\nmodel = 'test'")
            .unwrap(),
    );
    cfg.save(&hub.config).unwrap();
    let init = hub.run(&["init"]);
    assert!(init.status.success(), "{}", text(&init));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let bus = runtime.block_on(hgl_ai_bus::Bus::connect(&cfg)).unwrap();
    let id = "20991207-180003-cccccc";
    let run: Summary = serde_json::from_value(serde_json::json!({
        "v": 1, "id": id, "repo": "demo", "host": cfg.host, "platform": platform(),
        "executor": "local", "requester": "w1", "status": "running",
        "started_at": "20991207T180003Z", "log_dir": "", "steps": []
    }))
    .unwrap();
    let stop = || hub.run(&["build", "stop", "--stale", id]);
    let put = |s: &Summary| runtime.block_on(store::run_put(&bus, s)).unwrap();
    let mut foreign = run.clone();
    foreign.host = "other".into();
    let mut builder = run.clone();
    builder.builder_job = true;
    let tree = cfg.work_root().unwrap().join("w1/demo-42");
    std::fs::create_dir_all(&tree).unwrap();
    put(&run);
    let has_tree = stop();
    assert!(!has_tree.status.success(), "{}", text(&has_tree));
    std::fs::remove_dir(&tree).unwrap();

    for ineligible in [&foreign, &builder] {
        put(ineligible);
        let refused = stop();
        assert!(!refused.status.success(), "{}", text(&refused));
    }
    let mut legacy_builder = run.clone();
    legacy_builder.id = "20991207-180004-dddddd".into();
    legacy_builder.status = BuildStatus::Queued;
    put(&legacy_builder);
    legacy_builder.status = BuildStatus::Running;
    put(&legacy_builder);
    let refused = hub.run(&["build", "stop", "--stale", &legacy_builder.id]);
    assert!(!refused.status.success(), "{}", text(&refused));

    put(&run);

    // A legacy invocation can still be running with logs outside the known roots.
    let log = hub.dir.0.join("custom-logs").join(id);
    std::fs::create_dir_all(&log).unwrap();
    store::write_status(&log, &run).unwrap();
    std::fs::write(log.join("pid"), std::process::id().to_string()).unwrap();
    let unproven = stop();
    assert!(!unproven.status.success(), "{}", text(&unproven));
    std::fs::remove_file(log.join("pid")).unwrap();
    std::fs::remove_file(log.join("status.json")).unwrap();
    std::fs::remove_dir(&log).unwrap();

    let supervisor = ForegroundRun::register(&cfg, id).unwrap();
    supervisor.record_start(&run).unwrap();
    let locked = stop();
    assert!(!locked.status.success(), "{}", text(&locked));
    assert_eq!(
        runtime.block_on(store::run_get(&bus, id)).unwrap(),
        Some(run)
    );
    drop(supervisor);
    let stopped = stop();
    assert!(stopped.status.success(), "{}", text(&stopped));
    assert_eq!(
        runtime
            .block_on(store::run_get(&bus, id))
            .unwrap()
            .unwrap()
            .status,
        BuildStatus::Stopped
    );
}

#[cfg(feature = "integration-tests")]
#[test]
fn tree_remove_reconciles_only_its_seats_local_records_before_removing_logs() {
    use hgl_ai_build::store;
    use hgl_ai_proto::build::{BuildStatus, Summary};

    let Some(hub) = Hub::start("tree-run-cleanup") else {
        return;
    };
    let init = hub.run(&["init"]);
    assert!(init.status.success(), "{}", text(&init));
    let cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let bus = runtime.block_on(hgl_ai_bus::Bus::connect(&cfg)).unwrap();
    let tree = cfg.work_root().unwrap().join("w1/demo-42");
    let mut run: Summary = serde_json::from_value(serde_json::json!({
        "v": 1, "id": "20991207-180003-cccccc", "repo": "demo", "host": cfg.host,
        "platform": platform(), "executor": "local", "requester": "w1", "status": "running",
        "started_at": "20991207T180003Z", "log_dir": "", "steps": []
    }))
    .unwrap();
    let log = tree.join("build-logs").join(&run.id);
    std::fs::create_dir_all(&log).unwrap();
    store::write_status(&log, &run).unwrap();
    std::fs::write(log.join("pid"), i32::MAX.to_string()).unwrap();
    runtime.block_on(store::run_put(&bus, &run)).unwrap();
    let id = run.id.clone();

    run.id = "20991207-180004-dddddd".into();
    run.requester = Some("w2".into());
    let other_log = cfg
        .work_root()
        .unwrap()
        .join("w2/demo-42/build-logs")
        .join(&run.id);
    std::fs::create_dir_all(&other_log).unwrap();
    store::write_status(&other_log, &run).unwrap();
    std::fs::write(other_log.join("pid"), i32::MAX.to_string()).unwrap();
    runtime.block_on(store::run_put(&bus, &run)).unwrap();

    let removed = hub.run(&["tree", "remove", "w1", "demo", "42"]);
    assert!(removed.status.success(), "{}", text(&removed));
    assert!(!tree.exists());
    assert_eq!(
        runtime
            .block_on(store::run_get(&bus, &id))
            .unwrap()
            .unwrap()
            .status,
        BuildStatus::Stopped
    );
    assert_eq!(
        runtime.block_on(store::run_get(&bus, &run.id)).unwrap(),
        Some(run.clone())
    );

    // The connection succeeds, but this hub has no build or tree buckets.
    let unavailable = Hub::start("unprovisioned-hub").unwrap();
    let mut offline = cfg.clone();
    offline.hub = hgl_ai_config::Config::load(&unavailable.config)
        .unwrap()
        .hub;
    let blocked = hub.dir.0.join("blocked-data");
    std::fs::write(&blocked, "not a directory").unwrap();
    offline.paths.data_dir = blocked.display().to_string();
    offline.save(&unavailable.config).unwrap();
    let refused = unavailable.run(&["tree", "remove", "w2", "demo", "42"]);
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(text(&refused).contains("retaining local build evidence before removal"));
    assert!(other_log.join("pid").is_file());
    assert!(other_log.join("status.json").is_file());
    offline.paths.data_dir.clone_from(&cfg.paths.data_dir);
    offline.save(&unavailable.config).unwrap();
    let pid = other_log.join("pid");
    std::fs::remove_file(&pid).unwrap();
    std::os::unix::fs::symlink("pid", &pid).unwrap();
    let refused = unavailable.run(&["tree", "remove", "w2", "demo", "42"]);
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(text(&refused).contains("retaining local build evidence before removal"));
    assert!(pid.is_symlink());
    assert!(other_log.join("status.json").is_file());
    std::fs::remove_file(&pid).unwrap();
    std::fs::write(&pid, i32::MAX.to_string()).unwrap();

    // A stale stop can hold this empty marker while trying to publish its update.
    let busy = hgl_ai_build::orphan::ForegroundRun::register(&cfg, &run.id).unwrap();
    let refused = unavailable.run(&["tree", "remove", "w2", "demo", "42"]);
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(
        text(&refused).contains("marker is held"),
        "{}",
        text(&refused)
    );
    assert!(other_log.join("pid").is_file());
    assert!(other_log.join("status.json").is_file());
    drop(busy);
    let removed = unavailable.run(&["tree", "remove", "w2", "demo", "42"]);
    assert!(removed.status.success(), "{}", text(&removed));
    assert!(text(&removed).contains("local build reconciliation deferred"));
    assert!(!other_log.exists());
    let stopped = hub.run(&["build", "stop", "--stale", &run.id]);
    assert!(stopped.status.success(), "{}", text(&stopped));
}

#[cfg(feature = "integration-tests")]
#[test]
fn a_sandboxed_foreground_build_with_custom_logs_is_reconciled_from_its_tree() {
    use hgl_ai_proto::Seat;
    use hgl_ai_proto::build::BuildStatus;
    use std::os::unix::ffi::OsStrExt as _;

    let hub = Hub::start("sandboxed-foreground").unwrap();
    let init = hub.run(&["init"]);
    assert!(init.status.success(), "{}", text(&init));
    let cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    let tree = cfg.work_root().unwrap().join("w1/demo-42");
    let src = tree.join("src");
    let home = tree.join("seat-home");
    let custom_logs = tree.join("custom-logs");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir(&home).unwrap();
    let _turn = hgl_ai_bridge::lock::FileLock::try_turn(&cfg.work_root().unwrap(), &tree)
        .unwrap()
        .unwrap();
    let blocked = hub.dir.0.join("blocked-data");
    std::fs::write(&blocked, "not a directory").unwrap();
    let mut seat_cfg = cfg.clone();
    seat_cfg.paths.data_dir = blocked.display().to_string();
    seat_cfg.save(&hub.config).unwrap();

    let fifo = tree.join("release");
    let fifo_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: the test owns this scratch path and passes a NUL-terminated name.
    assert_eq!(unsafe { libc::mkfifo(fifo_path.as_ptr(), 0o600) }, 0);
    let recipe = tree.join("recipe.toml");
    std::fs::write(
        &recipe,
        format!(
            r#"repo = "demo"
[[step]]
name = "held"
run = 'read -r signal < "$HGL_TEST_RELEASE"'
env = {{ HGL_TEST_RELEASE = {} }}
"#,
            toml::Value::String(fifo.display().to_string())
        ),
    )
    .unwrap();

    let args = [
        "build",
        "run",
        "demo",
        "--id",
        "20991207-180003-cccccc",
        "--recipe",
        recipe.to_str().unwrap(),
        "--dir",
        src.to_str().unwrap(),
        "--log-dir",
        custom_logs.to_str().unwrap(),
    ];
    let mut cmd = hub.cmd(&args);
    #[cfg(target_os = "macos")]
    if !hgl_ai_seatbelt::probe::is_confined().unwrap() {
        cmd = in_scratch(Command::new(hgl_ai_seatbelt::EXEC));
        cmd.arg("-D")
            .arg(format!("HOST_DATA={}", cfg.data_dir().unwrap().display()))
            .args([
                "-p",
                r#"(version 1)(allow default)(deny file-write* (subpath (param "HOST_DATA")))"#,
            ])
            .arg(env!("CARGO_BIN_EXE_hgl-ai"))
            .arg("--config")
            .arg(&hub.config)
            .args(args)
            .env_remove("HGL_AI_HUB_CREDENTIAL")
            .env(hgl_ai_config::install::TEST_BUNDLED_PROFILE, "1");
    }
    cmd.current_dir(&src)
        .env("HOME", &home)
        .env("HGL_AI_TASK_DIR", &tree)
        .env("HGL_AI_SEAT", "w1")
        .env("HGL_AI_TURN", "fixture")
        .stdin(Stdio::null());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let bus = runtime.block_on(hgl_ai_bus::Bus::connect(&cfg)).unwrap();
    let id = "20991207-180003-cccccc";
    let mut child = {
        let _runtime = runtime.enter();
        tokio::process::Command::from(cmd)
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    runtime.block_on(async {
        tokio::select! {
            run = bus.wait_run(id, |run| run.status == BuildStatus::Running) => { run.unwrap(); }
            res = child.wait() => panic!("foreground build exited before publishing progress: {res:?}"),
        }
    });
    assert!(tree.join("build-logs/.live").join(id).is_file());
    cfg.save(&hub.config).unwrap();
    let refused = hub.run(&["build", "stop", "--stale", id]);
    assert!(!refused.status.success(), "{}", text(&refused));

    // Opening the writer synchronizes with the step. Closing it releases the
    // step after the foreground supervisor has been killed and reaped.
    let release = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
    runtime.block_on(child.kill()).unwrap();
    drop(release);
    runtime
        .block_on(hgl_ai_build::orphan::stop_tree_runs(
            &bus,
            &cfg,
            &Seat::new("w1").unwrap(),
            &tree,
        ))
        .unwrap();
    let stopped = runtime
        .block_on(hgl_ai_build::store::run_get(&bus, id))
        .unwrap()
        .unwrap();
    assert_eq!(stopped.status, BuildStatus::Stopped);
    assert!(tree.exists());

    // If even the recovery registry is unavailable, the final summary and
    // explicit notification still reach the hub.
    std::fs::write(src.join("README.md"), "fixture\n").unwrap();
    git(&src, &["init", "-q"]);
    git(&src, &["add", "."]);
    git(&src, &["commit", "-qm", "fixture"]);
    seat_cfg.save(&hub.config).unwrap();
    std::fs::write(
        &recipe,
        "repo = 'demo'\n[[step]]\nname = 'finish'\nrun = 'true'\n",
    )
    .unwrap();
    let registry = tree.join("build-logs/.live");
    std::fs::remove_dir(&registry).unwrap();
    std::fs::write(&registry, "not a directory").unwrap();
    for (final_id, in_tree) in [
        ("20991207-180004-dddddd", false),
        ("20991207-180005-eeeeee", true),
    ] {
        let mut cmd = hub.cmd(&[
            "build",
            "run",
            "demo",
            "--id",
            final_id,
            "--recipe",
            recipe.to_str().unwrap(),
            "--dir",
            src.to_str().unwrap(),
            "--log-dir",
            custom_logs.to_str().unwrap(),
            "--build-dir",
            tree.join("fallback-build").to_str().unwrap(),
            "--notify",
            "w2",
            "--issue",
            "42",
        ]);
        if in_tree {
            cmd.env("HGL_AI_TASK_DIR", &tree).env("HGL_AI_SEAT", "w1");
        }
        let completed = cmd.output().unwrap();
        assert!(completed.status.success(), "{}", text(&completed));
        assert!(text(&completed).contains("cannot publish live progress"));
        let summary = runtime
            .block_on(hgl_ai_build::store::run_get(&bus, final_id))
            .unwrap()
            .unwrap();
        assert_eq!(summary.status, BuildStatus::Pass);
        let history = runtime
            .block_on(bus.build_history(&hgl_ai_proto::build::run_key(final_id)))
            .unwrap();
        assert_eq!(history.len(), 1);
    }
    let receipts = runtime
        .block_on(bus.read_notes(&[Seat::new("w2").unwrap()], 1, 10, Duration::ZERO))
        .unwrap();
    assert_eq!(receipts.len(), 2);
}

/// hgl-ai#1066: the nightly comparison reads the separate cold and warm verdicts of the
/// exact head, main and recipe, reports a difference, and agrees when their words agree.
#[cfg(feature = "integration-tests")]
#[test]
fn nightly_cold_comparison_reports_a_difference() {
    let Some(hub) = Hub::start("cold-compare") else {
        return;
    };
    let o = hub.run(&["init"]);
    assert!(o.status.success(), "{}", text(&o));
    let (runtime, bus) = hub.connection();
    runtime
        .block_on(hgl_ai_build::store::recipe_put(
            &bus,
            "repo = \"demo\"\n[[step]]\nname = \"check\"\nrun = \"true\"\n",
            None,
        ))
        .unwrap();
    let (head, main) = ("1".repeat(40), "2".repeat(40));
    for (pr, cold_word) in [(7, "fail"), (8, "pass")] {
        let warm_key = hgl_ai_proto::build::verdict_key("demo", pr, platform(), &head, &main, 1);
        let cold_key =
            hgl_ai_proto::build::cold_verdict_key("demo", pr, platform(), &head, &main, 1);
        runtime.block_on(async {
            bus.verdict_put(
                &warm_key,
                &format!("{head} {main} pass 20261206-230000-000001 lab1 r1"),
            )
            .await
            .unwrap();
            bus.verdict_put(
                &cold_key,
                &format!("{head} {main} {cold_word} 20261206-230000-000002 lab1 r1"),
            )
            .await
            .unwrap();
        });
    }

    let o = hub.run(&[
        "build",
        "compare",
        "demo",
        "7",
        platform(),
        "--head",
        &head,
        "--base",
        &main,
    ]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.contains(&format!("demo #7 {}: DIFFERENT", platform())),
        "{out}"
    );
    assert!(out.contains("warm:") && out.contains(" pass "), "{out}");
    assert!(out.contains("cold:") && out.contains(" fail "), "{out}");

    let o = hub.run(&[
        "--json",
        "build",
        "compare",
        "demo",
        "8",
        platform(),
        "--head",
        &head,
        "--base",
        &main,
    ]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    let report: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(report["different"], false);
    assert!(report["warm"].as_str().unwrap().contains(" pass "));
    assert!(report["cold"].as_str().unwrap().contains(" pass "));
}

#[cfg(feature = "integration-tests")]
#[test]
fn build_log_finds_retained_run_from_another_task() {
    let Some(hub) = Hub::start("task-log") else {
        return;
    };
    let o = hub.run(&["init"]);
    assert!(o.status.success(), "{}", text(&o));

    let work = hub.dir.0.join("work");
    let owner = work.join("w1/demo-1");
    let requester = work.join("w2/_inbox");
    std::fs::create_dir_all(owner.join("src")).unwrap();
    std::fs::create_dir_all(&requester).unwrap();
    let recipe = hub.dir.0.join("demo.toml");
    std::fs::write(
        &recipe,
        "repo = 'demo'\n[[step]]\nname = 'test'\nrun = 'printf abcdef'\n",
    )
    .unwrap();
    let o = hub
        .cmd(&["--json", "build", "run", "demo", "--recipe"])
        .arg(&recipe)
        .env("HGL_AI_TASK_DIR", &owner)
        .env("HGL_AI_SEAT", "w1")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let s: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    let id = s["id"].as_str().unwrap();
    let read = || {
        let mut cmd = hub.cmd(&["build", "log", id, "test", "--bytes", "1-4"]);
        cmd.current_dir(&requester)
            .env("HGL_AI_TASK_DIR", &requester)
            .env("HGL_AI_SEAT", "w2");
        cmd
    };
    let explicit = read()
        .arg("--log-dir")
        .arg(owner.join("build-logs"))
        .output()
        .unwrap();
    assert!(explicit.status.success(), "{}", text(&explicit));
    let o = read().output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(o.stdout, b"bcd\n");
    assert_eq!(o.stdout, explicit.stdout);

    // A symlink to a moved task outside the work root is not auto-discovered.
    let moved = hub.dir.0.join("moved");
    std::fs::rename(&owner, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &owner).unwrap();
    let started = Instant::now();
    let o = read().output().unwrap();
    assert!(started.elapsed() < Duration::from_secs(25));
    assert!(!o.status.success(), "{}", text(&o));
    assert!(o.stdout.is_empty(), "{}", text(&o));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains(&format!("reading build {id} log")), "{err}");
    assert!(err.contains("--log-dir"), "{err}");
}

#[cfg(feature = "integration-tests")]
const RECIPE: &str = r#"
repo = "demo"

[[step]]
name = "prepare"
run = "test -f main.c && echo prepared"
memcap_gb = 1
time = "2m"

[[step]]
name = "compile"
run = "echo 'main.c:3:5: error: unknown type name ‘widget’' >&2; echo 'main.c:7:9: warning: unused variable ‘n’ [-Wunused-variable]'; exit 1"
parser = "gcc"
memcap_gb = 1
time = "2m"

[[step]]
name = "test"
run = "echo never"
"#;

#[cfg(feature = "integration-tests")]
#[test]
fn recipe_import_checks_fixture_builders_and_reports_active_gaps() {
    let Some(hub) = Hub::start("recipe-tool-preflight") else {
        return;
    };
    let o = hub.run(&["init"]);
    assert!(o.status.success(), "{}", text(&o));
    let cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    let (runtime, bus) = hub.connection();
    let builder = |label: &str, platform: Platform, tools: &[&str]| {
        serde_json::from_value::<BuilderRecord>(serde_json::json!({
            "label": label,
            "inbox": format!("builder-{label}"),
            "platform": platform,
            "executor": "local",
            "reachable": true,
            "state": "active",
            "slots": 1,
            "busy": 0,
            "toolchains": tools.iter().map(|tool| (tool, "fixture version")).collect::<std::collections::BTreeMap<_, _>>(),
            "updated_at": hgl_ai_proto::utc_now_stamp()
        }))
        .unwrap()
    };
    let missing = |label, platform, tool: &str| {
        let mut record = builder(label, platform, &["git"]);
        record.missing_toolchains.insert(tool.into());
        record
    };
    for record in [
        missing("linux-a", Platform::Linux, "nats-server"),
        missing("mac-a", Platform::Macos, "node"),
        missing("win-a", Platform::Windows, "node"),
        builder("linux-legacy", Platform::Linux, &["git"]),
    ] {
        runtime.block_on(bus.builder_put(&record)).unwrap();
    }
    let mut stale = missing("linux-stale", Platform::Linux, "nats-server");
    stale.updated_at = "20261207T000000Z".into();
    let mut retired = missing("linux-retired", Platform::Linux, "nats-server");
    retired.state = "retired".into();
    let mut expired = missing("linux-expired", Platform::Linux, "nats-server");
    expired.power = hgl_ai_proto::Power::PresumedAsleep {
        since: 1,
        grace_until: 1,
    };
    let mut sleeping = missing("linux-sleeping", Platform::Linux, "nats-server");
    sleeping.power = hgl_ai_proto::Power::Sleeping {
        since: 1,
        grace_until: chrono::Utc::now().timestamp() + 3600,
    };
    for record in [stale, retired, expired, sleeping] {
        runtime.block_on(bus.builder_put(&record)).unwrap();
    }

    let recipe = hub.dir.0.join("tool-preflight.toml");
    std::fs::write(
        &recipe,
        r#"
repo = "demo"
[[step]]
name = "linux-test"
run = "true"
platforms = ["linux"]
needs = ["tool:git", "tool:nats-server"]
[[step]]
name = "linux-package"
run = "true"
platforms = ["linux"]
needs = ["tool:nats-server"]
[[step]]
name = "mac-test"
run = "true"
platforms = ["macos"]
needs = ["tool:node"]
[[step]]
name = "windows-test"
run = "echo ok"
platforms = ["windows"]
needs = ["tool:node"]
"#,
    )
    .unwrap();
    let path = recipe.to_str().unwrap();
    let refused = hub.run(&["build", "recipe", "import", path]);
    assert!(!refused.status.success(), "{}", text(&refused));
    let error = String::from_utf8_lossy(&refused.stderr);
    for expected in [
        "recipe demo was not activated",
        "builder linux-a (linux)",
        "tool:nats-server",
        "steps linux-test, linux-package",
        "sudo apt install nats-server",
        "brew install node",
        "choco install node",
        "--allow-missing",
    ] {
        assert!(error.contains(expected), "missing {expected:?}: {error}");
    }
    for excluded in [
        "linux-stale",
        "linux-retired",
        "linux-expired",
        "linux-legacy",
    ] {
        assert!(!error.contains(excluded), "excluded {excluded:?}: {error}");
    }
    assert!(error.contains("linux-sleeping"), "{error}");
    assert!(
        runtime
            .block_on(bus.build_get("recipe.demo"))
            .unwrap()
            .is_none(),
        "a refused import must not activate the recipe"
    );

    let reviewed = hub
        .cmd(&["build", "recipe", "import", "--review", path])
        .env("HGL_AI_SEAT", "reviewer")
        .output()
        .unwrap();
    assert!(reviewed.status.success(), "{}", text(&reviewed));
    assert_eq!(
        String::from_utf8_lossy(&reviewed.stdout),
        "review-recipe.demo revision 1\n"
    );
    assert!(
        runtime
            .block_on(bus.build_get("recipe.demo"))
            .unwrap()
            .is_none(),
        "a review import must leave the active recipe untouched"
    );

    let allowed = hub.run(&["build", "recipe", "import", "--allow-missing", path]);
    assert!(allowed.status.success(), "{}", text(&allowed));
    assert_eq!(
        String::from_utf8_lossy(&allowed.stdout),
        "recipe.demo revision 2\n"
    );
    let warning = String::from_utf8_lossy(&allowed.stderr);
    assert!(
        warning.contains("activated with --allow-missing"),
        "{warning}"
    );
    assert!(warning.contains("builder mac-a (macos)"), "{warning}");

    let listed = hub.run(&["--json", "builder", "list"]);
    assert!(listed.status.success(), "{}", text(&listed));
    let records: Vec<serde_json::Value> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (label, tool, install) in [
        ("linux-a", "nats-server", "sudo apt install nats-server"),
        (
            "linux-sleeping",
            "nats-server",
            "sudo apt install nats-server",
        ),
        ("mac-a", "node", "brew install node"),
        ("win-a", "node", "choco install node"),
    ] {
        let record = records.iter().find(|r| r["label"] == label).unwrap();
        let gap = &record["missing_tools"][0];
        assert_eq!(gap["repo"], "demo");
        assert_eq!(gap["builder"], label);
        assert_eq!(gap["missing"][0]["name"], tool);
        assert_eq!(gap["missing"][0]["install"], install);
    }
    for excluded in [
        "linux-stale",
        "linux-retired",
        "linux-expired",
        "linux-legacy",
    ] {
        let record = records.iter().find(|r| r["label"] == excluded).unwrap();
        assert!(record.get("missing_tools").is_none(), "{record}");
    }
    let human = hub.run(&["builder", "list"]);
    assert!(human.status.success(), "{}", text(&human));
    let human = String::from_utf8_lossy(&human.stdout);
    assert!(human.contains("hgl-ai unreported"), "{human}");
    assert!(
        human.contains("missing tools for active recipes: demo: tool:nats-server"),
        "{human}"
    );

    // A builder-only installation has its own role credential, not a seat hub token.
    let mut builder_only = hgl_ai_config::Config::load(&hub.config).unwrap();
    builder_only.builder.credential = Some(builder_only.hub.token_file.clone());
    builder_only.hub.token_file = hub.dir.0.join("no-seat-token").display().to_string();
    builder_only.save(&hub.config).unwrap();
    let doctor = hub.run(&["--json", "doctor"]);
    builder_only.host = "linux-a".into();
    builder_only.save(&hub.config).unwrap();
    let local = hub.run(&["--json", "doctor", "--local"]);
    cfg.save(&hub.config).unwrap();
    let local: Vec<serde_json::Value> = serde_json::from_slice(&local.stdout).unwrap();
    let gaps: Vec<_> = local
        .iter()
        .filter_map(|c| c["name"].as_str())
        .filter(|name| name.ends_with("recipe demo tools"))
        .collect();
    assert_eq!(gaps, ["builder linux-a recipe demo tools"]);
    let checks: Vec<serde_json::Value> = serde_json::from_slice(&doctor.stdout)
        .unwrap_or_else(|e| panic!("doctor JSON: {e}\n{}", text(&doctor)));
    for (label, install) in [
        ("linux-a", "sudo apt install nats-server"),
        ("linux-sleeping", "sudo apt install nats-server"),
        ("mac-a", "brew install node"),
        ("win-a", "choco install node"),
    ] {
        let check = checks
            .iter()
            .find(|check| check["name"] == format!("builder {label} recipe demo tools"))
            .unwrap_or_else(|| panic!("no doctor check for {label}: {checks:?}"));
        assert_eq!(check["level"], "fail");
        assert!(
            check["detail"]
                .as_str()
                .unwrap()
                .contains("active recipe demo")
        );
        assert_eq!(check["fix"], install);
    }
    for excluded in [
        "linux-stale",
        "linux-retired",
        "linux-expired",
        "linux-legacy",
    ] {
        assert!(
            !checks.iter().any(|check| {
                check["name"]
                    .as_str()
                    .is_some_and(|name| name.starts_with(&format!("builder {excluded} ")))
            }),
            "excluded builder {excluded} has a doctor finding"
        );
    }

    for record in [
        builder("linux-a", Platform::Linux, &["git", "nats-server"]),
        builder("linux-sleeping", Platform::Linux, &["git", "nats-server"]),
        builder("mac-a", Platform::Macos, &["git", "node"]),
        builder("win-a", Platform::Windows, &["git", "node"]),
    ] {
        runtime.block_on(bus.builder_put(&record)).unwrap();
    }
    let provisioned = hub.run(&["build", "recipe", "import", path]);
    assert!(provisioned.status.success(), "{}", text(&provisioned));
    assert_eq!(
        String::from_utf8_lossy(&provisioned.stdout),
        "recipe.demo revision 3\n"
    );

    let incompatible = format!("{RECIPE}parallel_safe = false\n");
    std::fs::write(&recipe, &incompatible).unwrap();
    let edited = hub
        .cmd(&["build", "recipe", "edit", "demo"])
        .env("VISUAL", "cp \"$RECIPE_FIXTURE\"")
        .env("RECIPE_FIXTURE", path)
        .output()
        .unwrap();
    assert!(!edited.status.success(), "{}", text(&edited));
    assert!(
        String::from_utf8_lossy(&edited.stderr).contains("step.parallel_safe"),
        "{}",
        text(&edited)
    );
    let stderr = String::from_utf8_lossy(&edited.stderr);
    let draft = stderr
        .lines()
        .find_map(|line| line.strip_prefix("draft saved at "))
        .unwrap();
    assert_eq!(std::fs::read_to_string(draft).unwrap(), incompatible);
    let refused = hub.run(&["build", "recipe", "import", "--allow-missing", path]);
    assert!(!refused.status.success(), "{}", text(&refused));
    let error = String::from_utf8_lossy(&refused.stderr);
    for expected in [
        "mac-a",
        "unreported",
        "parallel_safe",
        "--allow-old-readers",
    ] {
        assert!(error.contains(expected), "{error}");
    }
    let active = runtime
        .block_on(bus.build_get("recipe.demo"))
        .unwrap()
        .unwrap();
    assert_eq!(active.revision, 3);
    let allowed = hub.run(&["build", "recipe", "import", "--allow-old-readers", draft]);
    assert!(allowed.status.success(), "{}", text(&allowed));
    assert!(
        String::from_utf8_lossy(&allowed.stderr).contains("activated with --allow-old-readers")
    );
    let active = runtime
        .block_on(bus.build_get("recipe.demo"))
        .unwrap()
        .unwrap();
    assert_eq!(active.value, incompatible.as_bytes());
}

#[cfg(feature = "integration-tests")]
#[test]
fn builder_runs_a_remote_build_through_the_hub() {
    let Some(hub) = Hub::start("e2e") else { return };
    let o = hub.run(&["init"]);
    assert!(o.status.success(), "{}", text(&o));

    // The fixture repository: a bare remote and a checkout with one commit.
    let remotes = hub.dir.0.join("remotes");
    std::fs::create_dir_all(&remotes).unwrap();
    git(
        &remotes,
        &["init", "--quiet", "--bare", "-b", "main", "demo.git"],
    );
    let seed = hub.dir.0.join("seed");
    git(
        &hub.dir.0,
        &[
            "clone",
            "--quiet",
            &remotes.join("demo.git").display().to_string(),
            "seed",
        ],
    );
    std::fs::write(seed.join("main.c"), "int main(void) { return 0; }\n").unwrap();
    git(&seed, &["checkout", "--quiet", "-b", "main"]);
    git(&seed, &["add", "main.c"]);
    git(&seed, &["commit", "--quiet", "-m", "initial"]);
    git(&seed, &["push", "--quiet", "origin", "main"]);
    let head = git(&seed, &["rev-parse", "HEAD"]);

    let recipe = hub.dir.0.join("demo.toml");
    std::fs::write(&recipe, RECIPE).unwrap();
    let o = hub.run(&["build", "recipe", "import", &recipe.display().to_string()]);
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        "recipe.demo revision 1\n",
        "{}",
        text(&o)
    );

    // No builder yet: not run (3).
    let o = hub
        .cmd(&["build", "run", "demo", "--platform", platform()])
        .current_dir(&seed)
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(3), "{}", text(&o));

    let builder_home = hub.dir.0.join("builder-home");
    std::fs::create_dir_all(&builder_home).unwrap();
    let mut command = hub.cmd(&["builder", "run"]);
    command.env("HOME", &builder_home).env("HGL_AI_LOG", "info");
    let (runtime, bus, mut builder) = hub.ready_builder(command);
    let b = hub.listed_builder();
    assert!(b.ready(), "{b:?}");
    assert_eq!(b.platform.as_str(), platform(), "{b:?}");
    assert_eq!(
        (b.executor.as_str(), b.slots, b.busy),
        ("local", 1, 0),
        "{b:?}"
    );
    assert_eq!(b.inbox.as_str(), "builder-lab1");
    assert!(b.toolchains["git"].starts_with("git version"), "{b:?}");
    let o = hub.run(&["hosts"]);
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        "",
        "builder records are not hosts\n{}",
        text(&o)
    );

    let o = hub
        .cmd(&[
            "--json",
            "build",
            "run",
            "--platform",
            platform(),
            "--timeout",
            "2m",
        ])
        .current_dir(&seed)
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(1),
        "a failing step fails the build\n{}",
        text(&o)
    );
    let s: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(s["status"], "fail");
    assert_eq!(s["repo"], "demo");
    assert_eq!(s["head"], head);
    assert_eq!(s["host"], "lab1");
    assert_eq!(s["executor"], "local");
    let steps: Vec<(&str, &str)> = s["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| (x["name"].as_str().unwrap(), x["status"].as_str().unwrap()))
        .collect();
    assert_eq!(
        steps,
        [
            ("prepare", "pass"),
            ("compile", "fail"),
            ("test", "skipped")
        ]
    );
    assert_eq!(s["errors_total"], 1);
    let e = &s["errors"][0];
    assert_eq!(e["file"], "main.c");
    assert_eq!(e["line"], 3);
    assert_eq!(e["col"], 5);
    assert_eq!(e["step"], "compile");
    assert_eq!(e["message"], "unknown type name ‘widget’");
    assert_eq!(s["warnings"]["-Wunused-variable"], 1);
    let id = s["id"].as_str().unwrap().to_string();

    // hgl-ai#1321: the builder measured how long the job queued, a pushed build is no
    // worktree build, and `builder list` shows the host's recent queue time once the
    // builder's next heartbeat carries it (the values are not asserted: real time).
    assert!(s["queued_ms"].is_u64(), "{s}");
    assert!(s.get("worktree").is_none(), "{s}");
    runtime
        .block_on(builder.expect_event(
            "builder queue statistics",
            bus.wait_builder("lab1", |b| b.queue.is_some()),
        ))
        .unwrap();
    let q = hub.listed_builder().queue.unwrap();
    assert!(q.jobs >= 1 && q.max_ms >= q.mean_ms, "{q:?}");
    let o = hub.run(&["builder", "list"]);
    let human = String::from_utf8_lossy(&o.stdout);
    assert!(
        human
            .lines()
            .any(|l| l.starts_with("lab1 ") && l.contains(" queue last ")),
        "{human}"
    );

    let o = hub.run(&["--json", "build", "list", "--flaky", "--repo", "demo"]);
    assert!(o.status.success(), "{}", text(&o));
    let rows: Vec<serde_json::Value> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let compile = rows.iter().find(|row| row["step"] == "compile").unwrap();
    assert_eq!(compile["runs"], 1);
    assert_eq!(compile["flakes"], 0);
    assert_eq!(compile["percent"], 0.0);

    // The comparison command dispatches both missing gate builds and waits for them.
    // This fixture fails both ways, so equal failures are a match (hgl-ai#1066).
    git(
        &seed,
        &[
            "push",
            "--quiet",
            "origin",
            &format!("{head}:refs/pull/7/head"),
        ],
    );
    let o = hub
        .cmd(&[
            "build",
            "compare",
            "demo",
            "7",
            platform(),
            "--head",
            &head,
            "--base",
            &head,
            "--timeout",
            "2m",
        ])
        .current_dir(&seed)
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    let comparison = String::from_utf8_lossy(&o.stdout);
    assert!(comparison.contains(": MATCH"), "{comparison}");
    assert!(comparison.contains("warm:") && comparison.contains("cold:"));

    assert_eq!(s["log_dir"], "");
    assert!(
        s["steps"]
            .as_array()
            .unwrap()
            .iter()
            .all(|step| step.get("log").is_none())
    );
    let log_dir = hub.dir.0.join("work/builder/logs/lab1").join(&id);
    let log = std::fs::read(log_dir.join("compile.log")).unwrap();
    assert_eq!(s["steps"][1]["first_attempt"]["exit"], 1);
    let o = hub.run(&["build", "log", &id, "compile@first"]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(o.stdout, log);
    let (a, b) = (
        e["start"].as_u64().unwrap() as usize,
        e["end"].as_u64().unwrap() as usize,
    );
    assert!(String::from_utf8_lossy(&log[a..b]).starts_with("main.c:3:5: error:"));
    // The builder's host reads the range as the summary says (Carbon's second review of
    // #12, finding 4), and with --log-dir naming the run's own directory.
    let range = format!("{a}-{b}");
    let o = hub.run(&["build", "log", &id, "compile", "--bytes", &range]);
    assert!(
        String::from_utf8_lossy(&o.stdout).starts_with("main.c:3:5: error:"),
        "{}",
        text(&o)
    );
    let o = hub.run(&[
        "build",
        "log",
        &id,
        "compile",
        "--bytes",
        &range,
        "--log-dir",
        log_dir.to_str().unwrap(),
    ]);
    assert!(
        String::from_utf8_lossy(&o.stdout).starts_with("main.c:3:5: error:"),
        "{}",
        text(&o)
    );

    // A requester with its own home and work root has no local builder logs. Poison
    // the paths in the hub summary too: opening a path supplied by the summary must
    // not accidentally make this test pass. The builder retains its own status file.
    let requester = hub.dir.0.join("requester");
    let requester_home = requester.join("home");
    let requester_task = requester.join("task");
    std::fs::create_dir_all(&requester_home).unwrap();
    std::fs::create_dir_all(&requester_task).unwrap();
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.host = "requester".into();
    cfg.paths.work_root = requester.join("work").display().to_string();
    cfg.paths.data_dir = requester.join("data").display().to_string();
    let requester_config = requester.join("config.toml");
    cfg.save(&requester_config).unwrap();
    let mut remote_summary = s.clone();
    remote_summary["log_dir"] = requester.join("missing").display().to_string().into();
    for step in remote_summary["steps"].as_array_mut().unwrap() {
        if step["log"].is_string() {
            step["log"] = requester.join("missing.log").display().to_string().into();
        }
    }
    runtime
        .block_on(bus.build_put(
            &hgl_ai_proto::build::run_key(&id),
            &serde_json::to_vec(&remote_summary).unwrap(),
        ))
        .unwrap();
    let o = hgl_ai()
        .arg("--config")
        .arg(&requester_config)
        .args(["build", "log", &id, "compile", "--bytes", &range])
        .current_dir(&requester)
        .env("HOME", &requester_home)
        .env("HGL_AI_TASK_DIR", &requester_task)
        .env_remove("HGL_AI_SEAT")
        .env_remove("HGL_AI_CONFIG")
        .env_remove("HGL_AI_HUB_CREDENTIAL")
        .env_remove("HGL_AI_TURN")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(
        String::from_utf8_lossy(&o.stdout).starts_with("main.c:3:5: error:"),
        "{}",
        text(&o)
    );
    let request = runtime
        .block_on(bus.reply_wait(
            &hgl_ai_proto::Seat::new("logs-lab1").unwrap(),
            Duration::from_secs(1),
        ))
        .unwrap()
        .expect("requester did not send a log request over the hub");
    let request: serde_json::Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(request["id"], id);
    assert_eq!(request["step"], "compile");
    runtime
        .block_on(bus.build_put(
            &hgl_ai_proto::build::run_key(&id),
            &serde_json::to_vec(&s).unwrap(),
        ))
        .unwrap();

    // hgl-ai#1066 review: an interrupted cold build leaves an expired running value.
    // The next comparison treats it as missing and really dispatches a replacement.
    let expired_id = "20261127-140000-aabbcc";
    let cold_key = hgl_ai_proto::build::cold_verdict_key("demo", 7, platform(), &head, &head, 1);
    let expired = format!("{head} {head} running {expired_id} lab1 r1 until=20260101T000000Z");
    runtime.block_on(async {
        bus.state_put(&cold_key, &expired).await.unwrap();
        bus.verdict_put(&cold_key, &expired).await.unwrap();
    });
    let o = hub
        .cmd(&[
            "build",
            "compare",
            "demo",
            "7",
            platform(),
            "--head",
            &head,
            "--base",
            &head,
            "--timeout",
            "2m",
        ])
        .current_dir(&seed)
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    assert!(String::from_utf8_lossy(&o.stdout).contains(": MATCH"));
    let verdict = runtime
        .block_on(hgl_ai_build::store::recorded_verdict(
            &bus, &cold_key, &head, &head,
        ))
        .unwrap()
        .unwrap();
    let replacement = verdict.id.unwrap();
    assert_ne!(replacement, expired_id);
    let run = runtime
        .block_on(hgl_ai_build::store::run_get(&bus, &replacement))
        .unwrap()
        .expect("the replacement cold build ran");
    assert_eq!(run.slot, Some(hgl_ai_proto::build::SlotUse::Cold));

    // Cleanup is part of done: no checkout left, the clone kept, in the lane's
    // generation of roots (BUILD-19).
    let work = hub.dir.0.join("work/builder");
    let generation = std::fs::read_to_string(work.join("generation"))
        .map_or_else(|_| "1".to_owned(), |n| n.trim().to_owned());
    assert!(!work.join(format!("jobs.{generation}")).join(&id).exists());
    assert!(work.join(format!("clone.{generation}/demo/HEAD")).is_file());

    // The run is on the hub; the text summary is bounded.
    let o = hub.run(&["build", "status", &id]);
    let t = String::from_utf8_lossy(&o.stdout).into_owned();
    println!("--- sample summary ---\n{t}---");
    assert!(
        t.starts_with(&format!(
            "build {id} demo at {} on lab1 ({}): FAIL",
            &head[..12],
            platform()
        )),
        "{t}"
    );
    assert!(
        t.contains("errors: 1 (first 1)\n  main.c:3:5 unknown type name ‘widget’  [compile.log "),
        "{t}"
    );
    assert!(t.len() <= 4096);
    let o = hub.run(&["build", "list", "--repo", "demo", "--failed"]);
    assert!(
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .any(|line| line.starts_with(&format!("{id} "))),
        "{}",
        text(&o)
    );
    assert!(!hub.run(&["build", "cancel", &id]).status.success());
    // A queued hub job can be cancelled before any worker receives it.
    let queued_id = "20261127-150000-aabbcc";
    let mut queued = s.clone();
    queued["id"] = queued_id.into();
    queued["status"] = "queued".into();
    runtime
        .block_on(bus.build_put(
            &hgl_ai_proto::build::run_key(queued_id),
            &serde_json::to_vec(&queued).unwrap(),
        ))
        .unwrap();
    for command in ["cancel", "status"] {
        let output = hub.run(&["--json", "build", command, queued_id]);
        assert!(output.status.success(), "{}", text(&output));
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["status"], "not-run");
        assert_eq!(result["reason"], "cancelled while queued");
    }
    let o = hub.run(&["build", "wait", &id, "--timeout", "10s"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    // A note on the reply address that is not the builder's receipt (here one claiming a
    // pass) changes nothing, and no seat may send as a builder (Carbon's second review
    // of #12, finding 10).
    let mut forged: serde_json::Value = s.clone();
    forged["status"] = "pass".into();
    let body = hub.dir.0.join("forged.json");
    std::fs::write(&body, forged.to_string()).unwrap();
    let reply = format!("r-{id}");
    let b = body.display().to_string();
    let o = hub.run(&[
        "note",
        "send",
        "--from",
        "w2",
        "--to",
        &reply,
        "--kind",
        "note",
        "--body-file",
        &b,
    ]);
    assert!(o.status.success(), "{}", text(&o));
    // From a host without the builder's logs: the reply address and the hub.
    let logs_here = hub.dir.0.join("work/builder/logs");
    let away = hub.dir.0.join("logs-away");
    std::fs::rename(&logs_here, &away).unwrap();
    let o = hub.run(&["build", "wait", &id, "--timeout", "10s"]);
    std::fs::rename(&away, &logs_here).unwrap();
    assert_eq!(
        o.status.code(),
        Some(1),
        "still the builder's result\n{}",
        text(&o)
    );
    let o = hub.run(&[
        "note",
        "send",
        "--from",
        "builder-lab1",
        "--to",
        &reply,
        "--kind",
        "note",
        "--body-file",
        &b,
    ]);
    assert!(
        !o.status.success(),
        "a seat sent as a builder\n{}",
        text(&o)
    );

    // A passing selection, detached.
    let o = hub
        .cmd(&[
            "build",
            "run",
            "--platform",
            platform(),
            "--steps",
            "prepare",
            "--detach",
        ])
        .current_dir(&seed)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let id2 = String::from_utf8_lossy(&o.stdout).trim().to_string();
    let o = hub.run(&["build", "wait", &id2, "--timeout", "60s"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    assert!(
        String::from_utf8_lossy(&o.stdout).contains(": PASS in "),
        "{}",
        text(&o)
    );

    // Waiting on the builder's own host for a build still running (Carbon's check of
    // the round-two fixes, finding 1): the builder's run has no pid file, which is no
    // reason to call it stopped.
    let slow = hub.dir.0.join("slow.toml");
    std::fs::write(
        &slow,
        RECIPE.replace(
            "test -f main.c && echo prepared",
            "sleep 2 && test -f main.c && echo prepared",
        ),
    )
    .unwrap();
    let o = hub.run(&["build", "recipe", "import", &slow.display().to_string()]);
    assert!(o.status.success(), "{}", text(&o));
    let o = hub
        .cmd(&[
            "build",
            "run",
            "--platform",
            platform(),
            "--steps",
            "prepare",
            "--detach",
        ])
        .current_dir(&seed)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let id4 = String::from_utf8_lossy(&o.stdout).trim().to_string();
    // Once the builder has taken it (its run directory exists).
    let status = hub
        .dir
        .0
        .join("work/builder/logs/lab1")
        .join(&id4)
        .join("status.json");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !status.is_file() {
        assert!(Instant::now() < deadline, "the builder did not take it");
        std::thread::sleep(Duration::from_millis(20));
    }
    let t0 = Instant::now();
    let o = hub.run(&["build", "wait", &id4, "--timeout", "60s"]);
    assert_eq!(o.status.code(), Some(0), "waited for the end\n{}", text(&o));
    assert!(
        t0.elapsed() >= Duration::from_millis(1500),
        "{:?}",
        t0.elapsed()
    );
    let o = hub.run(&["build", "recipe", "import", &recipe.display().to_string()]);
    assert!(o.status.success(), "{}", text(&o));

    // A stray note on a build's reply address is read once, and the wait keeps its pace
    // (finding 2): a few hub requests a second, not thousands.
    let stray = "20261127-230000-abcdef";
    let o = hub.run(&[
        "note",
        "send",
        "--from",
        "w2",
        "--to",
        &format!("r-{stray}"),
        "--kind",
        "note",
        "--body",
        "x",
    ]);
    assert!(o.status.success(), "{}", text(&o));
    let before = hub.api_requests();
    let t0 = Instant::now();
    let o = hub.run(&["build", "wait", stray, "--timeout", "3s"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(t0.elapsed() >= Duration::from_secs(3), "{:?}", t0.elapsed());
    let calls = hub.api_requests() - before;
    assert!(calls < 100, "{calls} hub requests in a 3s wait");

    // A non-receipt on the reply subject must not hide a completed hub summary.
    let mut fallback = s.clone();
    fallback["id"] = stray.into();
    fallback["status"] = "pass".into();
    runtime
        .block_on(bus.build_put(
            &hgl_ai_proto::build::run_key(stray),
            &serde_json::to_vec(&fallback).unwrap(),
        ))
        .unwrap();
    let o = hub.run(&["build", "wait", stray, "--timeout", "3s"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));

    // A local run with the hub's recipe: --notify keeps its note but publishes no
    // builder-only verdict event from the local seat.
    let logs = hub.dir.0.join("logs");
    let events_before = runtime
        .block_on(bus.history(
            hgl_ai_proto::STREAM_EVENTS,
            "hgl.events.>",
            chrono::DateTime::UNIX_EPOCH,
            1000,
        ))
        .unwrap()
        .len();
    let o = hub
        .cmd(&[
            "build",
            "run",
            "--steps",
            "prepare",
            "--log-dir",
            &logs.display().to_string(),
            "--notify",
            "w2",
            "--issue",
            "7",
        ])
        .current_dir(&seed)
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    let notified = runtime
        .block_on(bus.read_notes(
            &[hgl_ai_proto::Seat::new("w2").unwrap()],
            1,
            10,
            Duration::ZERO,
        ))
        .unwrap();
    assert_eq!(notified.len(), 1, "the local receipt note remains");
    let events_after = runtime
        .block_on(bus.history(
            hgl_ai_proto::STREAM_EVENTS,
            "hgl.events.>",
            chrono::DateTime::UNIX_EPOCH,
            1000,
        ))
        .unwrap()
        .len();
    assert_eq!(events_after, events_before, "no local builder-only sidecar");

    // Detached here: wait, then read the log by byte range.
    let l = logs.display().to_string();
    let o = hub
        .cmd(&[
            "build",
            "run",
            "--steps",
            "prepare",
            "--log-dir",
            &l,
            "--detach",
        ])
        .current_dir(&seed)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let id3 = String::from_utf8_lossy(&o.stdout).trim().to_string();
    let o = hub.run(&["build", "wait", &id3, "--log-dir", &l, "--timeout", "60s"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    let o = hub.run(&[
        "build",
        "log",
        &id3,
        "prepare",
        "--log-dir",
        &l,
        "--bytes",
        "0-8",
    ]);
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        "prepared\n",
        "{}",
        text(&o)
    );

    // Shutdown removes the record.
    // SAFETY: plain kill(2) of our child.
    unsafe { libc::kill(builder.child.id().unwrap() as i32, libc::SIGTERM) };
    assert!(
        runtime.block_on(builder.child.wait()).unwrap().success(),
        "{}",
        std::fs::read_to_string(&builder.log).unwrap_or_default()
    );
    let o = hub.run(&["builder", "list"]);
    assert_eq!(String::from_utf8_lossy(&o.stdout), "", "{}", text(&o));
}

/// A seat with a private home and a separate builder account can run the
/// imported recipe on its edits without staging anything for that account.
#[cfg(feature = "integration-tests")]
#[test]
fn separate_builder_user_turn_builds_locally_without_snapshots() {
    use std::os::unix::fs::PermissionsExt as _;
    let Some(hub) = Hub::start("private-seat") else {
        return;
    };
    let init = hub.run(&["init"]);
    assert!(init.status.success(), "{}", text(&init));
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.builder.user = Some("fixture-builder".into());
    assert!(!cfg.builder.worktree);
    let home = hub.dir.0.join("seat-home");
    std::fs::create_dir(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    let work = home.join("work");
    cfg.paths.work_root = work.display().to_string();
    cfg.save(&hub.config).unwrap();
    let task = work.join("w1/demo-7");
    let src = task.join("src");
    std::fs::create_dir_all(&src).unwrap();
    git(&src, &["init", "--quiet", "-b", "main"]);
    git(
        &src,
        &["commit", "--quiet", "--allow-empty", "-m", "initial"],
    );
    std::fs::write(src.join("main.c"), "local edit").unwrap();
    let recipe = task.join("demo.toml");
    std::fs::write(&recipe, RECIPE).unwrap();
    let import = hub.run(&["build", "recipe", "import", recipe.to_str().unwrap()]);
    assert!(import.status.success(), "{}", text(&import));
    assert!(!work.join("snapshots").exists());
    let output = hub
        .cmd(&["--json", "build", "run", "demo", "--steps", "prepare"])
        .env("HGL_AI_TASK_DIR", &task)
        .env("HGL_AI_TURN", "foreground")
        .env("HGL_AI_SEAT", "w1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let run: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(run["status"], "pass", "{run}");
    assert_eq!(run["steps"][0]["status"], "pass", "{run}");
    assert_eq!(run["dirty"], true, "{run}");
    assert!(
        run["builder_job"].is_null() && run["worktree"].is_null(),
        "{run}"
    );
    assert!(run["tree"].is_null() && run["reused"].is_null(), "{run}");
    assert!(!work.join("snapshots").exists());
}

/// B2b's opt-in path: a dirty task snapshot goes only to its own host builder, returns an
/// id without waiting, and ends with a task-addressed receipt after the bundle is consumed.
#[cfg(feature = "integration-tests")]
#[test]
fn worktree_submission_and_turn_platform_run_return_for_a_session_receipt() {
    let Some(hub) = Hub::start("worktree-submit") else {
        return;
    };
    let o = hub.run(&["init"]);
    assert!(o.status.success(), "{}", text(&o));
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.builder.worktree = true;
    cfg.builder.dedupe = true;
    cfg.save(&hub.config).unwrap();

    let remotes = hub.dir.0.join("remotes");
    std::fs::create_dir_all(&remotes).unwrap();
    git(
        &remotes,
        &["init", "--quiet", "--bare", "-b", "main", "demo.git"],
    );
    let src = hub.dir.0.join("seat");
    git(
        &hub.dir.0,
        &[
            "clone",
            "--quiet",
            &remotes.join("demo.git").display().to_string(),
            "seat",
        ],
    );
    std::fs::write(src.join("tracked"), "committed\n").unwrap();
    git(&src, &["add", "tracked"]);
    git(&src, &["commit", "--quiet", "-m", "initial"]);
    git(&src, &["push", "--quiet", "origin", "main"]);
    let pushed = git(&src, &["rev-parse", "HEAD"]);
    let recipe = hub.dir.0.join("demo.toml");
    std::fs::write(
        &recipe,
        "repo = 'demo'\n[[step]]\nname = 'snapshot'\nrun = 'test \"$(cat tracked)\" = dirty && test -f untracked'\n[[step]]\nname = 'pushed'\nrun = 'true'\n",
    )
    .unwrap();
    let o = hub.run(&["build", "recipe", "import", &recipe.display().to_string()]);
    assert!(o.status.success(), "{}", text(&o));
    let (runtime, bus, mut builder) = hub.ready_builder(hub.cmd(&["builder", "run"]));
    assert!(hub.listed_builder().ready());

    let task = hub.dir.0.join("work/w1/demo-7");
    std::fs::create_dir_all(&task).unwrap();
    hgl_ai_tree::write_task(
        &task,
        &hgl_ai_tree::TaskFile {
            seat: hgl_ai_proto::Seat::new("w1").unwrap(),
            repo: "demo".into(),
            issue: 7,
            review: false,
            head: None,
            branch: Some("task".into()),
            base: "origin/main".into(),
            main: Some(pushed.clone()),
            start: pushed.clone(),
            created_at: "20261207T000000Z".into(),
            conflicts: Vec::new(),
            stamp: None,
            earlier_fetched: false,
            set: Vec::new(),
            sessions: Default::default(),
            seq: None,
            handoff_seq: None,
            assign_seq: None,
            assign_done_seq: None,
            sequence_start: None,
            families: Vec::new(),
            class: None,
            class_seq: None,
            local_branch: None,
        },
    )
    .unwrap();
    std::fs::write(src.join("tracked"), "dirty\n").unwrap();
    std::fs::write(src.join("untracked"), "snapshot me\n").unwrap();
    let refs = git(&src, &["for-each-ref"]);
    let index = std::fs::read(src.join(".git/index")).unwrap();

    // Subscribe to w1's durable inbox before submitting so all four session receipts
    // are awaited event-driven and correlated by build id (hgl-ai#1973).
    let w1 = hgl_ai_proto::Seat::new("w1").unwrap();
    let mut inbox = runtime.block_on(bus.inbox(&w1)).unwrap();

    let o = hub
        .cmd(&[
            "--json", "build", "run", "demo", "--steps", "snapshot", "--dir",
        ])
        .arg(&src)
        .env("HGL_AI_TASK_DIR", &task)
        .env("HGL_AI_SEAT", "w1")
        .env("HGL_AI_TURN", "turn-1")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let submitted: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(submitted["builder"], "lab1");
    assert_eq!(submitted["worktree"], true);
    assert!(submitted.get("status").is_none(), "not a waited summary");
    let snapshot = submitted["head"].as_str().unwrap();
    assert_ne!(snapshot, pushed);
    let id = submitted["id"].as_str().unwrap();
    assert!(git(&src, &["branch", "--contains", snapshot]).is_empty());
    assert_eq!(git(&src, &["rev-parse", "HEAD"]), pushed);
    assert_eq!(git(&src, &["for-each-ref"]), refs);
    assert_eq!(std::fs::read(src.join(".git/index")).unwrap(), index);
    assert_eq!(
        std::fs::read_to_string(src.join("tracked")).unwrap(),
        "dirty\n"
    );
    assert!(src.join("untracked").is_file());

    let o = hub.run(&["--json", "build", "wait", id, "--timeout", "60s"]);
    assert!(o.status.success(), "{}", text(&o));
    let summary: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(summary["status"], "pass", "{summary}");
    assert_eq!(summary["worktree"], true);
    assert_eq!(summary["head"], snapshot);
    assert_eq!(summary["source_head"], pushed);
    assert_eq!(
        summary["tree"],
        git(&src, &["rev-parse", &format!("{snapshot}^{{tree}}")])
    );
    assert_eq!(submitted["tree"], summary["tree"]);
    let rejected = |dir: &Path, seat: &str| {
        hub.cmd(&["build", "run", "demo", "--steps", "snapshot", "--dir"])
            .arg(dir)
            .env("HGL_AI_TASK_DIR", &task)
            .env("HGL_AI_SEAT", seat)
            .env("HGL_AI_TURN", "trial")
            .output()
            .unwrap()
    };
    let origin = git(&src, &["remote", "get-url", "origin"]);
    git(&src, &["remote", "set-url", "origin", "other.git"]);
    let nested = src.join("nested");
    std::fs::create_dir(&nested).unwrap();
    for dir in [&src, &nested] {
        let mismatch = rejected(dir, "w1");
        assert!(
            !mismatch.status.success() && text(&mismatch).contains("checkout belongs to other"),
            "{}",
            text(&mismatch)
        );
    }
    git(&src, &["remote", "set-url", "origin", &origin]);
    for name in ["core checkout ", "core checkout\r", "core checkout\n"] {
        let dir = hub.dir.0.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "--quiet", "-b", "main"]);
        git(&dir, &["commit", "--quiet", "--allow-empty", "-m", "seed"]);
        git(
            &dir,
            &[
                "remote",
                "add",
                "origin",
                "https://forge.example.test/owner/hgl_core.git",
            ],
        );
        let mismatch = rejected(&dir, "w1");
        assert!(
            !mismatch.status.success() && text(&mismatch).contains("checkout belongs to hgl_core"),
            "{name:?}: {}",
            text(&mismatch)
        );
    }
    // The caller has staged a bundle when the envelope check rejects notify.
    let invalid = rejected(&src, "owner");
    assert!(
        !invalid.status.success() && text(&invalid).contains("notify"),
        "{}",
        text(&invalid)
    );
    let leftovers = std::fs::read_dir(hub.dir.0.join("work/snapshots"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name() != format!("{id}.bundle").as_str())
        .count();
    assert_eq!(leftovers, 0);
    let staged = hub
        .dir
        .0
        .join("work/snapshots")
        .join(format!("{id}.bundle"));
    // The builder removes it after publishing the result `build wait` returns.
    let deadline = Instant::now() + Duration::from_secs(60);
    while staged.exists() {
        assert!(
            Instant::now() < deadline,
            "snapshot {} remains; request:\n{}\nbuilder log:\n{}",
            staged.display(),
            std::fs::read_to_string(
                hub.dir
                    .0
                    .join("work/builder/logs/lab1")
                    .join(id)
                    .join("request.json")
            )
            .unwrap_or_default(),
            std::fs::read_to_string(&builder.log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // Reusing the finished run's hidden --id with a different plan must
    // yield a fresh submission, even though the snapshot is identical.
    let o = hub
        .cmd(&[
            "--json", "build", "run", "demo", "--steps", "pushed", "--id", id, "--dir",
        ])
        .arg(&src)
        .env("HGL_AI_TASK_DIR", &task)
        .env("HGL_AI_SEAT", "w1")
        .env("HGL_AI_TURN", "trial")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let changed: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(changed["head"], snapshot);
    assert!(changed.get("status").is_none(), "not a waited summary");
    let fresh = changed["id"].as_str().unwrap();
    assert_ne!(fresh, id);
    let o = hub.run(&["--json", "build", "wait", fresh, "--timeout", "60s"]);
    assert!(o.status.success(), "{}", text(&o));
    let result: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(result["id"], fresh);
    assert!(
        result["steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|step| step["name"] == "pushed" && step["status"] == "pass"),
        "{result}"
    );

    // A pushed --platform request in a turn uses the same non-waiting session receipt flow.
    let o = hub
        .cmd(&[
            "--json",
            "build",
            "run",
            "demo",
            "--platform",
            platform(),
            "--head",
            &pushed,
            "--steps",
            "pushed",
        ])
        .current_dir(&src)
        .env("HGL_AI_TASK_DIR", &task)
        .env("HGL_AI_SEAT", "w1")
        .env("HGL_AI_TURN", "turn-2")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let submitted: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(submitted["builder"], "lab1");
    assert!(submitted.get("status").is_none(), "not a waited summary");
    let second = submitted["id"].as_str().unwrap();
    let o = hub.run(&["--json", "build", "wait", second, "--timeout", "60s"]);
    assert!(o.status.success(), "{}", text(&o));

    // A clean published task HEAD needs no snapshot, even on a host
    // opted into the worktree trial. The local edits above still did.
    git(&task, &["clone", "--quiet", &origin, "src"]);
    git(
        &task.join("src"),
        &[
            "remote",
            "set-url",
            "origin",
            "https://forge.example.test/owner/demo.git",
        ],
    );
    let o = hub
        .cmd(&["--json", "build", "run", "demo", "--steps", "pushed"])
        .env("HGL_AI_TASK_DIR", &task)
        .env("HGL_AI_SEAT", "w1")
        .env("HGL_AI_TURN", "turn-3")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let sent: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(sent["builder"], "lab1");
    assert!(sent.get("worktree").is_none());
    let automatic = sent["id"].as_str().unwrap();
    let msg = runtime
        .block_on(bus.retained_note(
            Some(&hgl_ai_proto::Seat::new("builder-lab1").unwrap()),
            1,
            &format!("auto-build-{automatic}"),
        ))
        .unwrap()
        .expect("automatic, movable delivery");
    let job: hgl_ai_proto::build::BuildJob = serde_json::from_str(&msg.note.body).unwrap();
    assert!(!job.worktree);
    assert_eq!(job.head, pushed);
    assert_eq!(job.notify.unwrap().as_str(), "w1");

    let expected = [
        (id, snapshot, true, "snapshot"),
        (fresh, snapshot, true, "pushed"),
        (second, pushed.as_str(), false, "pushed"),
        (automatic, pushed.as_str(), false, "pushed"),
    ];
    let received = runtime.block_on(async {
        let mut by_id = std::collections::BTreeMap::new();
        let mut msg_ids = std::collections::BTreeSet::new();
        while by_id.len() < expected.len() {
            let batch = inbox
                .fetch(expected.len() - by_id.len(), Duration::MAX)
                .await
                .unwrap();
            for delivery in batch {
                let note = delivery.note.clone();
                let msg_id = delivery.msg_id.clone().expect("receipt msg_id");
                assert!(msg_ids.insert(msg_id), "duplicate session receipt delivery");
                assert_eq!(note.kind, hgl_ai_proto::Kind::Receipt);
                assert_eq!(note.recipient, w1);
                assert_eq!(note.issue, 7);
                assert_eq!(note.repo.as_deref(), Some("demo"));
                assert_eq!(note.sender.as_str(), "builder-lab1");
                let summary: serde_json::Value = serde_json::from_str(&note.body).unwrap();
                let build_id = summary["id"].as_str().unwrap().to_string();
                assert!(
                    by_id.insert(build_id.clone(), summary).is_none(),
                    "duplicate session receipt for build {build_id}"
                );
                delivery.ack().await.unwrap();
            }
        }
        assert!(
            inbox.fetch(1, Duration::ZERO).await.unwrap().is_empty(),
            "unexpected extra session receipt"
        );
        by_id
    });
    assert_eq!(received.len(), expected.len());
    runtime.block_on(builder.child.kill()).unwrap();
    for (build_id, head, worktree, step) in expected {
        let summary = received
            .get(build_id)
            .unwrap_or_else(|| panic!("missing session receipt for {build_id}: {received:?}"));
        assert_eq!(summary["status"], "pass", "{summary}");
        assert_eq!(summary["head"], head, "{summary}");
        assert_eq!(
            summary["worktree"].as_bool().unwrap_or(false),
            worktree,
            "{summary}"
        );
        assert!(
            summary["steps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["name"] == step && s["status"] == "pass"),
            "{summary}"
        );
    }
}

/// hgl-ai#2219: a task clone of a local origin cache does not auto-route a private
/// commit. Its `refs/remotes/origin` tracks the cache, not the builder's configured remote.
#[cfg(feature = "integration-tests")]
#[test]
fn a_private_commit_in_a_local_origin_cache_stays_local() {
    let Some(hub) = Hub::start("local-origin-cache") else {
        return;
    };
    let o = hub.run(&["init"]);
    assert!(o.status.success(), "{}", text(&o));
    let remotes = hub.dir.0.join("remotes");
    std::fs::create_dir_all(&remotes).unwrap();
    git(
        &remotes,
        &["init", "--quiet", "--bare", "-b", "main", "demo.git"],
    );
    let upstream = remotes.join("demo.git");
    let seed = hub.dir.0.join("seed");
    git(
        &hub.dir.0,
        &["clone", "--quiet", &upstream.display().to_string(), "seed"],
    );
    std::fs::write(seed.join("file"), "initial\n").unwrap();
    git(&seed, &["add", "file"]);
    git(&seed, &["commit", "--quiet", "-m", "initial"]);
    git(&seed, &["push", "--quiet", "origin", "main"]);

    let cache = hub.dir.0.join("source-cache");
    git(
        &hub.dir.0,
        &[
            "clone",
            "--quiet",
            &upstream.display().to_string(),
            cache.to_str().unwrap(),
        ],
    );
    std::fs::write(cache.join("private"), "private\n").unwrap();
    git(&cache, &["add", "private"]);
    git(&cache, &["commit", "--quiet", "-m", "private"]);
    let private = git(&cache, &["rev-parse", "HEAD"]);

    let task = hub.dir.0.join("work/w1/demo-7");
    std::fs::create_dir_all(&task).unwrap();
    let src = task.join("src");
    git(&task, &["clone", "--quiet", cache.to_str().unwrap(), "src"]);
    assert_eq!(git(&src, &["rev-parse", "HEAD"]), private);
    assert!(
        git(&src, &["for-each-ref", "refs/remotes/origin/"]).contains(&private),
        "the task clone's local origin ref points at the private commit"
    );
    hgl_ai_tree::write_task(
        &task,
        &hgl_ai_tree::TaskFile {
            seat: hgl_ai_proto::Seat::new("w1").unwrap(),
            repo: "demo".into(),
            issue: 7,
            review: false,
            head: None,
            branch: Some("task".into()),
            base: "origin/main".into(),
            main: Some(private.clone()),
            start: private.clone(),
            created_at: "20261207T000000Z".into(),
            conflicts: Vec::new(),
            stamp: None,
            earlier_fetched: false,
            set: Vec::new(),
            sessions: Default::default(),
            seq: None,
            handoff_seq: None,
            assign_seq: None,
            assign_done_seq: None,
            sequence_start: None,
            families: Vec::new(),
            class: None,
            class_seq: None,
            local_branch: None,
        },
    )
    .unwrap();
    let recipe = hub.dir.0.join("demo.toml");
    std::fs::write(
        &recipe,
        "repo = 'demo'\n[[step]]\nname = 'it'\nrun = 'true'\nmemcap_gb = 1\n",
    )
    .unwrap();
    let o = hub.run(&["build", "recipe", "import", recipe.to_str().unwrap()]);
    assert!(o.status.success(), "{}", text(&o));

    let o = hub
        .cmd(&["--json", "build", "run", "demo", "--steps", "it"])
        .env("HGL_AI_TASK_DIR", &task)
        .env("HGL_AI_SEAT", "w1")
        .env("HGL_AI_TURN", "local-cache")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let summary: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(summary["status"], "pass", "{summary}");
    assert_eq!(summary["head"], private, "{summary}");
    assert!(summary["builder_job"].is_null(), "{summary}");
}

/// hgl-ai#2219: a relative clone URL equal to the task origin reaches the URL equality
/// check but cannot prove the builder resolves the same repository, so the build stays
/// on the local path.
#[cfg(feature = "integration-tests")]
#[test]
fn a_relative_clone_url_does_not_auto_route_a_local_origin() {
    let Some(hub) = Hub::start("relative-clone-url") else {
        return;
    };
    let o = hub.run(&["init"]);
    assert!(o.status.success(), "{}", text(&o));
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.github.clone_url = "../mirrors/{repo}.git".into();
    cfg.save(&hub.config).unwrap();

    let task = hub.dir.0.join("work/w1/demo-7");
    let src = task.join("src");
    std::fs::create_dir_all(&src).unwrap();
    git(&src, &["init", "--quiet", "-b", "main"]);
    git(
        &src,
        &["commit", "--quiet", "--allow-empty", "-m", "private"],
    );
    git(&src, &["remote", "add", "origin", "../mirrors/demo.git"]);
    let head = git(&src, &["rev-parse", "HEAD"]);
    git(
        &src,
        &["update-ref", "refs/remotes/origin/main", head.as_str()],
    );
    hgl_ai_tree::write_task(
        &task,
        &hgl_ai_tree::TaskFile {
            seat: hgl_ai_proto::Seat::new("w1").unwrap(),
            repo: "demo".into(),
            issue: 7,
            review: false,
            head: None,
            branch: Some("task".into()),
            base: "origin/main".into(),
            main: Some(head.clone()),
            start: head.clone(),
            created_at: "20261207T000000Z".into(),
            conflicts: Vec::new(),
            stamp: None,
            earlier_fetched: false,
            set: Vec::new(),
            sessions: Default::default(),
            seq: None,
            handoff_seq: None,
            assign_seq: None,
            assign_done_seq: None,
            sequence_start: None,
            families: Vec::new(),
            class: None,
            class_seq: None,
            local_branch: None,
        },
    )
    .unwrap();
    let recipe = hub.dir.0.join("demo.toml");
    std::fs::write(
        &recipe,
        "repo = 'demo'\n[[step]]\nname = 'it'\nrun = 'true'\nmemcap_gb = 1\n",
    )
    .unwrap();
    let o = hub.run(&["build", "recipe", "import", recipe.to_str().unwrap()]);
    assert!(o.status.success(), "{}", text(&o));

    let o = hub
        .cmd(&["--json", "build", "run", "demo", "--steps", "it"])
        .env("HGL_AI_TASK_DIR", &task)
        .env("HGL_AI_SEAT", "w1")
        .env("HGL_AI_TURN", "relative-clone-url")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let summary: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(summary["status"], "pass", "{summary}");
    assert_eq!(summary["head"], head, "{summary}");
    assert!(summary["builder_job"].is_null(), "{summary}");
}

/// hgl-ai#2219: an absolute requester origin still does not prove the selected builder's
/// clone source contains HEAD; the build stays on the local path even with a selectable
/// builder whose source lacks the commit.
#[cfg(feature = "integration-tests")]
#[test]
fn an_absolute_local_origin_with_a_builder_source_lacking_head_stays_local() {
    let Some(hub) = Hub::start("absolute-local-origin") else {
        return;
    };
    let o = hub.run(&["init"]);
    assert!(o.status.success(), "{}", text(&o));
    let requester_remotes = hub.dir.0.join("requester-remotes");
    std::fs::create_dir_all(&requester_remotes).unwrap();
    git(
        &requester_remotes,
        &["init", "--quiet", "--bare", "-b", "main", "demo.git"],
    );
    let requester_remote = requester_remotes.join("demo.git");
    let seed = hub.dir.0.join("seed");
    git(
        &hub.dir.0,
        &[
            "clone",
            "--quiet",
            &requester_remote.display().to_string(),
            "seed",
        ],
    );
    std::fs::write(seed.join("private"), "private\n").unwrap();
    git(&seed, &["add", "private"]);
    git(&seed, &["commit", "--quiet", "-m", "private"]);
    git(&seed, &["push", "--quiet", "origin", "main"]);
    let private = git(&seed, &["rev-parse", "HEAD"]);

    // The selected builder's configured clone source lacks the private commit.
    let builder_remotes = hub.dir.0.join("builder-remotes");
    std::fs::create_dir_all(&builder_remotes).unwrap();
    git(
        &builder_remotes,
        &["init", "--quiet", "--bare", "-b", "main", "demo.git"],
    );
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.github.clone_url = format!("{}/requester-remotes/{{repo}}.git", hub.dir.0.display());
    cfg.save(&hub.config).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let token = std::fs::read_to_string(&cfg.hub.token_file).unwrap();
    let bus = runtime
        .block_on(hgl_ai_bus::Bus::connect_url(
            &cfg.hub.url,
            Some(token.trim().to_string()),
        ))
        .unwrap();
    let builder: BuilderRecord = serde_json::from_value(serde_json::json!({
        "label": "other",
        "inbox": "builder-other",
        "platform": platform(),
        "executor": "local",
        "reachable": true,
        "state": "active",
        "slots": 1,
        "busy": 0,
        "toolchains": {"git": "fixture version"},
        "updated_at": hgl_ai_proto::utc_now_stamp()
    }))
    .unwrap();
    runtime.block_on(bus.builder_put(&builder)).unwrap();

    let task = hub.dir.0.join("work/w1/demo-7");
    let src = task.join("src");
    std::fs::create_dir_all(&task).unwrap();
    git(
        &task,
        &[
            "clone",
            "--quiet",
            &requester_remote.display().to_string(),
            "src",
        ],
    );
    assert_eq!(git(&src, &["rev-parse", "HEAD"]), private);
    assert_eq!(
        git(&src, &["remote", "get-url", "origin"]),
        requester_remote.display().to_string()
    );
    assert!(git(&src, &["for-each-ref", "refs/remotes/origin/"]).contains(&private));
    hgl_ai_tree::write_task(
        &task,
        &hgl_ai_tree::TaskFile {
            seat: hgl_ai_proto::Seat::new("w1").unwrap(),
            repo: "demo".into(),
            issue: 7,
            review: false,
            head: None,
            branch: Some("task".into()),
            base: "origin/main".into(),
            main: Some(private.clone()),
            start: private.clone(),
            created_at: "20261207T000000Z".into(),
            conflicts: Vec::new(),
            stamp: None,
            earlier_fetched: false,
            set: Vec::new(),
            sessions: Default::default(),
            seq: None,
            handoff_seq: None,
            assign_seq: None,
            assign_done_seq: None,
            sequence_start: None,
            families: Vec::new(),
            class: None,
            class_seq: None,
            local_branch: None,
        },
    )
    .unwrap();
    let recipe = hub.dir.0.join("demo.toml");
    std::fs::write(
        &recipe,
        "repo = 'demo'\n[[step]]\nname = 'it'\nrun = 'true'\nmemcap_gb = 1\n",
    )
    .unwrap();
    let o = hub.run(&["build", "recipe", "import", recipe.to_str().unwrap()]);
    assert!(o.status.success(), "{}", text(&o));

    let o = hub
        .cmd(&["--json", "build", "run", "demo", "--steps", "it"])
        .env("HGL_AI_TASK_DIR", &task)
        .env("HGL_AI_SEAT", "w1")
        .env("HGL_AI_TURN", "absolute-local-origin")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let summary: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(summary["status"], "pass", "{summary}");
    assert_eq!(summary["head"], private, "{summary}");
    assert!(summary["builder_job"].is_null(), "{summary}");
}

/// Carbon's finding 7 on #12: a detached build inside an agent turn would end with the
/// turn (its slice and marker are the turn's), so it is refused with the way that
/// outlives the turn.
#[test]
fn detach_inside_a_turn_is_refused() {
    let dir = Scratch::new("turn");
    let src = dir.0.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let recipe = dir.0.join("r.toml");
    std::fs::write(
        &recipe,
        "repo = \"demo\"\n[[step]]\nname = \"a\"\nrun = \"true\"\n",
    )
    .unwrap();
    let logs = dir.0.join("logs");
    let o = hgl_ai()
        .args(["build", "run", "demo", "--recipe"])
        .arg(&recipe)
        .arg("--dir")
        .arg(&src)
        .arg("--log-dir")
        .arg(&logs)
        .arg("--detach")
        .env("HGL_AI_CONFIG", dir.0.join("none.toml"))
        .env("HGL_AI_TURN", "t-1")
        .env_remove("HGL_AI_TASK_DIR")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(3), "{}", text(&o));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("--platform"),
        "{}",
        text(&o)
    );
    assert!(!logs.exists(), "nothing started");
}

#[cfg(feature = "integration-tests")]
#[test]
fn turn_term_stops_a_local_build_without_a_failure_verdict() {
    turn_term_build(false, false);
}

#[cfg(feature = "integration-tests")]
#[test]
fn turn_term_preserves_an_earlier_failure() {
    turn_term_build(true, false);
}

#[cfg(feature = "integration-tests")]
#[test]
fn turn_sigint_then_term_stops_a_local_build() {
    turn_term_build(false, true);
}

#[cfg(all(feature = "integration-tests", target_os = "linux"))]
#[test]
fn turn_term_preserves_an_earlier_failure_under_contention() {
    let size = std::mem::size_of::<libc::cpu_set_t>();
    // SAFETY: the zeroed mask is valid and the syscall writes up to its size.
    let mut allowed: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::sched_getaffinity(0, size, &mut allowed) }, 0);
    let cpus: Vec<_> = (0..libc::CPU_SETSIZE as usize)
        .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &allowed) })
        .collect();
    assert!(!cpus.is_empty(), "at least one CPU is allowed");
    // Keep all workers on one CPU, but spread independent suite processes across
    // the allowed CPUs so concurrent builder jobs do not all select the first one.
    let cpu = cpus[std::process::id() as usize % cpus.len()];
    // SAFETY: the selected CPU is within the mask and zeroed is an empty mask.
    let mut one_cpu: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    unsafe { libc::CPU_SET(cpu, &mut one_cpu) };

    let _ = hgl_ai();
    let deadline = Instant::now() + Duration::from_secs(45);
    // The worker's affinity is inherited by each runner and its step processes.
    std::thread::scope(|scope| {
        for _ in 0..16 {
            scope.spawn(move || {
                // SAFETY: pid 0 sets only this thread's mask to one allowed CPU.
                assert_eq!(unsafe { libc::sched_setaffinity(0, size, &one_cpu) }, 0);
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                for _ in 0..10 {
                    assert!(Instant::now() < deadline, "contention test timed out");
                    runtime.block_on(contended_turn_term_build(deadline));
                }
            });
        }
    });
}

#[cfg(all(feature = "integration-tests", target_os = "linux"))]
async fn contended_turn_term_build(deadline: Instant) {
    use hgl_ai_test_hub::signal::{Gate, Signal};

    let dir = Scratch::new("turn-term");
    let src = dir.0.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let ready = Signal::new(&src.join("ready.fifo"));
    let hold = Gate::new(&src.join("hold.fifo"));
    let command = turn_term_command(
        &dir.0,
        true,
        "echo started > ready.fifo && read -r token < hold.fifo",
    );
    let mut child = tokio::process::Command::from(command)
        // This non-Git fixture uses shell builtins. Keep Git probes and systemd
        // out of every invocation so the contention is between Rlimit builds.
        .env("PATH", &dir.0)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().unwrap() as i32;

    // Both phases share the original watchdog for all workers and iterations.
    let mut phase = "fixture readiness";
    let result = tokio::time::timeout_at(deadline.into(), async {
        tokio::select! {
            biased;
            status = child.wait() => return Err(status.unwrap()),
            marker = ready.next() => assert_eq!(marker, "started"),
        }
        phase = "child exit after SIGTERM";
        // SAFETY: the child leads the process group created for this build.
        assert_eq!(unsafe { libc::kill(-pid, libc::SIGTERM) }, 0);
        child.wait().await.unwrap();
        Ok(())
    })
    .await;

    let failure = match result {
        Ok(Ok(())) => None,
        Ok(Err(status)) => Some(format!("build exited before {phase} with {status}")),
        Err(_) => Some(format!("deadline waiting for {phase}")),
    };
    if let Some(failure) = failure {
        let state = match child.try_wait().unwrap() {
            Some(status) => status.to_string(),
            None => {
                // SAFETY: the unreaped child still owns its process group.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                "still running".to_owned()
            }
        };
        // Release any step still waiting on the FIFO during cleanup.
        drop(hold);
        let output = child.wait_with_output().await.unwrap();
        panic!(
            "{failure}; child {pid} was {state} before cleanup: {}",
            text(&output)
        );
    }
    assert_turn_term_result(child.wait_with_output().await.unwrap(), true);
}

#[cfg(feature = "integration-tests")]
fn turn_term_command(dir: &Path, earlier_failure: bool, step: &str) -> Command {
    use std::os::unix::process::CommandExt;

    let src = dir.join("src");
    let recipe = dir.join("recipe.toml");
    let first = if earlier_failure {
        "[[step]]\nname = \"fail\"\nrun = \"exit 1\"\n"
    } else {
        ""
    };
    std::fs::write(
        &recipe,
        format!("repo = \"demo\"\n{first}[[step]]\nname = \"test\"\nrun = \"{step}\"\n"),
    )
    .unwrap();
    let mut command = hgl_ai();
    command
        .args(["--json", "build", "run", "demo", "--keep-going", "--recipe"])
        .arg(&recipe)
        .arg("--dir")
        .arg(&src)
        .arg("--log-dir")
        .arg(dir.join("logs"))
        .arg("--build-dir")
        .arg(dir.join("build"))
        .env("HGL_AI_CONFIG", dir.join("none.toml"))
        .env("HGL_AI_TURN", "test-turn")
        .env_remove("HGL_AI_TASK_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    command
}

#[cfg(feature = "integration-tests")]
fn turn_term_build(earlier_failure: bool, interrupt_first: bool) {
    let dir = Scratch::new("turn-term");
    let src = dir.0.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let _hold_fifo = if interrupt_first {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let path = src.join("hold.fifo");
        let cpath = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `cpath` is a valid NUL-terminated path for `mkfifo`.
        assert_eq!(
            unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) },
            0,
            "mkfifo {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        // Keep the FIFO open read+write so `cat < hold.fifo` blocks on the FIFO event
        // without sleeping and unblocks automatically if the test unwinds (hgl-ai#1961).
        Some(
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap(),
        )
    } else {
        None
    };
    let step = if interrupt_first {
        // Ignore TERM before forking `cat < hold.fifo` so the background child inherits
        // SIG_IGN atomically and cannot exit from cancellation's SIGTERM before the
        // shell's `wait` runs its TERM trap (hgl-ai#1961).
        "trap '' TERM; cat < hold.fifo >/dev/null 2>&1 & bg=$!; trap 'trap - TERM; kill -9 $bg 2>/dev/null; echo cancelled; exec cat < hold.fifo' TERM; echo started; wait $bg"
    } else {
        "echo started; sleep 60"
    };
    let logs = dir.0.join("logs");
    let mut child = turn_term_command(&dir.0, earlier_failure, step)
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let deadline = Instant::now() + Duration::from_secs(15);
    let expired = || Instant::now() >= deadline;
    let poll = Duration::from_millis(20);
    let step_logged = |marker: &str| {
        std::fs::read_dir(&logs)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| {
                std::fs::read_to_string(e.path().join("test.log"))
                    .is_ok_and(|s| s.lines().any(|line| line == marker))
            })
    };
    loop {
        if child.try_wait().unwrap().is_some() {
            let output = child.wait_with_output().unwrap();
            panic!("build exited before starting: {}", text(&output));
        }
        if step_logged("started") {
            break;
        }
        if expired() {
            // SAFETY: signal only the process group created for this build.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            let output = child.wait_with_output().unwrap();
            panic!("build did not start: {}", text(&output));
        }
        std::thread::sleep(poll);
    }
    // Signal the whole group, as turn cleanup does.
    if interrupt_first {
        assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
        // The step traps cancellation's SIGTERM and stays alive. Its marker
        // proves the runner handled SIGINT before the group's SIGTERM.
        while !step_logged("cancelled") {
            if child.try_wait().unwrap().is_some() {
                // The marker may have been written between the read and the exit check.
                if step_logged("cancelled") {
                    break;
                }
                let output = child.wait_with_output().unwrap();
                panic!("build exited before SIGINT cancellation: {}", text(&output));
            }
            if expired() {
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                let output = child.wait_with_output().unwrap();
                panic!("build did not cancel after SIGINT: {}", text(&output));
            }
            std::thread::sleep(poll);
        }
    }
    assert_eq!(unsafe { libc::kill(-pid, libc::SIGTERM) }, 0);
    while child.try_wait().unwrap().is_none() {
        if expired() {
            // SAFETY: signal only the process group created for this build.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            let output = child.wait_with_output().unwrap();
            panic!("build did not stop after SIGTERM: {}", text(&output));
        }
        std::thread::sleep(poll);
    }
    assert_turn_term_result(child.wait_with_output().unwrap(), earlier_failure);
}

#[cfg(feature = "integration-tests")]
fn assert_turn_term_result(output: Output, earlier_failure: bool) {
    let summary: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{}", text(&output)));
    if earlier_failure {
        assert_eq!(output.status.code(), Some(1), "{}", text(&output));
        assert_eq!(summary["status"], "fail", "{}", text(&output));
        assert_eq!(summary["steps"][0]["status"], "fail", "{}", text(&output));
        assert_eq!(
            summary["steps"][1]["status"],
            "stopped",
            "{}",
            text(&output)
        );
    } else {
        assert_eq!(output.status.code(), Some(1), "{}", text(&output));
        assert_eq!(summary["status"], "stopped", "{}", text(&output));
        assert_eq!(summary["reason"], "turn ended");
        assert_eq!(summary["steps"][0]["status"], "stopped");
    }
}

/// hgl-ai#1742: `build recipe check --tracked` lists the tracked files no step's `paths`
/// and no `inert` pattern names, with no hub; `--strict` fails while there is one.
#[test]
fn recipe_check_tracked_lists_unnamed_files_and_strict_fails_on_them() {
    let dir = Scratch::new("unnamed");
    let src = dir.0.join("src");
    std::fs::create_dir_all(src.join("docs")).unwrap();
    git(&src, &["init", "--quiet"]);
    for f in ["a.rs", "docs/n.md", "README.md"] {
        std::fs::write(src.join(f), f).unwrap();
    }
    git(&src, &["add", "."]);
    git(&src, &["commit", "--quiet", "-m", "initial"]);
    // Untracked files are not the recipe's concern.
    std::fs::write(src.join("scratch.txt"), "x").unwrap();
    let recipe = dir.0.join("r.toml");
    let write = |inert: &str| {
        std::fs::write(
            &recipe,
            format!(
                "repo = \"demo\"\n{inert}\n[[step]]\nname = \"a\"\nrun = \"true\"\npaths = [\"*.rs\"]\n"
            ),
        )
        .unwrap();
    };
    let check = |global: &[&str], extra: &[&str]| {
        hgl_ai()
            .args(global)
            .args(["build", "recipe", "check", "--tracked"])
            .arg(&src)
            .arg("--recipe")
            .arg(&recipe)
            .args(extra)
            .env("HGL_AI_CONFIG", dir.0.join("none.toml"))
            .env_remove("HGL_AI_TASK_DIR")
            .env_remove("HGL_AI_TURN")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    write("inert = [\"README.md\"]");
    let o = check(&[], &[]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "docs/n.md\n");
    let o = check(&[], &["--strict"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    let o = check(&["--json"], &["--strict"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    let j: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(j["ok"], false);
    assert_eq!(j["enforced"], true);
    assert_eq!(j["unnamed"], serde_json::json!(["docs/n.md"]));
    // GIT_LITERAL_PATHSPECS in the environment does not hide the unnamed files.
    let o = hgl_ai()
        .args(["build", "recipe", "check", "--strict", "--tracked"])
        .arg(&src)
        .arg("--recipe")
        .arg(&recipe)
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("HGL_AI_CONFIG", dir.0.join("none.toml"))
        .env_remove("HGL_AI_TASK_DIR")
        .env_remove("HGL_AI_TURN")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "docs/n.md\n");
    write("inert = [\"README.md\", \"docs/**\"]");
    let o = check(&[], &["--strict"]);
    assert!(o.status.success(), "{}", text(&o));
    // A recipe without `inert` lists the same files and says it selects nothing by them.
    write("");
    let o = check(&[], &[]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "README.md\ndocs/n.md\n");
    assert!(String::from_utf8_lossy(&o.stderr).contains("no `inert` list"));
}

#[test]
fn local_build_from_subdirectory_discovers_dirty_checkout() {
    let dir = Scratch::new("subdir");
    let src = dir.0.join("src");
    let sub = src.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    git(&src, &["init", "--quiet"]);
    std::fs::write(src.join("root-marker"), "initial\n").unwrap();
    git(&src, &["add", "root-marker"]);
    git(&src, &["commit", "--quiet", "-m", "initial"]);
    let head = git(&src, &["rev-parse", "HEAD"]);
    std::fs::write(src.join("root-marker"), "changed\n").unwrap();
    let recipe = dir.0.join("r.toml");
    std::fs::write(
        &recipe,
        "repo = \"demo\"\n[[step]]\nname = \"root\"\nrun = \"test -f root-marker\"\n",
    )
    .unwrap();
    let o = hgl_ai()
        .args(["--json", "build", "run", "demo", "--recipe"])
        .arg(&recipe)
        .arg("--build-dir")
        .arg(dir.0.join("build"))
        .arg("--log-dir")
        .arg(dir.0.join("logs"))
        .current_dir(&sub)
        .env("HGL_AI_CONFIG", dir.0.join("none.toml"))
        .env_remove("HGL_AI_TASK_DIR")
        .env_remove("HGL_AI_TURN")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let s: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(s["head"], head);
    assert_eq!(s["dirty"], true);
}

#[cfg(feature = "integration-tests")]
#[test]
fn explicit_review_step_runs_despite_unrelated_pr_paths() {
    let Some(hub) = Hub::start("review-step") else {
        return;
    };
    let o = hub.run(&["init"]);
    assert!(o.status.success(), "{}", text(&o));
    let src = hub.dir.0.join("checkout");
    std::fs::create_dir(&src).unwrap();
    git(&src, &["init", "-q"]);
    git(&src, &["commit", "--allow-empty", "-qm", "review checkout"]);
    let head = git(&src, &["rev-parse", "HEAD"]);
    let file = hub.dir.0.join("review.toml");
    std::fs::write(&file, "run = fixture-sensitive-data").unwrap();
    let bad = hub
        .cmd(&[
            "build",
            "recipe",
            "import",
            "--review",
            file.to_str().unwrap(),
        ])
        .env("HGL_AI_SEAT", "w11")
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(
        text(&bad).contains("invalid review recipe"),
        "{}",
        text(&bad)
    );
    assert!(!text(&bad).contains("fixture-sensitive-data"));
    std::fs::write(
        &file,
        "repo='demo'\n[[step]]\nname='new-step'\non=['nightly']\npaths=['tests/**']\nrun='true'\n",
    )
    .unwrap();
    // A review import records its seat: the host name is no substitute (hgl-ai#866).
    let review_import = |seat: Option<&str>, file: &std::path::Path| {
        let mut c = hub.cmd(&[
            "build",
            "recipe",
            "import",
            "--review",
            file.to_str().unwrap(),
        ]);
        if let Some(seat) = seat {
            c.env("HGL_AI_SEAT", seat);
        }
        c.output().unwrap()
    };
    let unattributed = review_import(None, &file);
    assert!(!unattributed.status.success());
    assert!(text(&unattributed).contains("HGL_AI_SEAT"));
    let invalid = review_import(Some("Not A Seat"), &file);
    assert!(!invalid.status.success());
    let o = review_import(Some("w11"), &file);
    assert!(o.status.success(), "{}", text(&o));
    let output = String::from_utf8(o.stdout).unwrap();
    let rev: u64 = output
        .trim()
        .strip_prefix("review-recipe.demo revision ")
        .unwrap()
        .parse()
        .unwrap();
    let show = |rev: u64| {
        let shown = hub.run(&[
            "--json",
            "build",
            "recipe",
            "show",
            "demo",
            "--rev",
            &rev.to_string(),
        ]);
        assert!(shown.status.success(), "{}", text(&shown));
        serde_json::from_slice::<serde_json::Value>(&shown.stdout).unwrap()
    };
    let shown = show(rev);
    assert_eq!(shown["imported_by"], "w11", "{shown}");
    assert!(shown["text"].as_str().unwrap().contains("new-step"));
    // A leading byte-order mark still leaves a revision that reads back (hgl-ai#866).
    let bom = hub.dir.0.join("bom.toml");
    std::fs::write(
        &bom,
        "\u{feff}repo='demo'\n[[step]]\nname='bom-step'\nrun='true'\n",
    )
    .unwrap();
    let o = review_import(Some("controller"), &bom);
    assert!(o.status.success(), "{}", text(&o));
    let bom_rev: u64 = String::from_utf8(o.stdout)
        .unwrap()
        .trim()
        .strip_prefix("review-recipe.demo revision ")
        .unwrap()
        .parse()
        .unwrap();
    let shown = show(bom_rev);
    assert_eq!(shown["imported_by"], "controller", "{shown}");
    assert!(shown["text"].as_str().unwrap().contains("bom-step"));
    // An active import of a file that starts with the marker records no importer.
    let active = hub.dir.0.join("active.toml");
    std::fs::write(
        &active,
        "# imported-by: prior\nrepo='marked'\n[[step]]\nname='t'\nrun='true'\n",
    )
    .unwrap();
    let o = hub.run(&["build", "recipe", "import", active.to_str().unwrap()]);
    assert!(o.status.success(), "{}", text(&o));
    let shown = hub.run(&["--json", "build", "recipe", "show", "marked"]);
    assert!(shown.status.success(), "{}", text(&shown));
    let shown: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert!(shown["imported_by"].is_null(), "{shown}");
    let o = hub
        .cmd(&[
            "--json",
            "build",
            "run",
            "demo",
            "--steps",
            "new-step",
            "--recipe-rev",
            &rev.to_string(),
            "--pr-base",
            &head,
        ])
        .current_dir(&src)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let s: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(s["checkout_sha"], head);
    assert_eq!(s["tree"], git(&src, &["rev-parse", "HEAD^{tree}"]));
    assert_eq!(s["recipe_rev"], rev);
    assert_eq!(s["steps"][0]["name"], "new-step");
    assert_eq!(s["steps"][0]["status"], "pass");
}

#[cfg(feature = "integration-tests")]
#[test]
fn hgl_recipe_selects_crate_changes_and_skips_docs() {
    let dir = Scratch::new("recipe-paths");
    let src = dir.0.join("src");
    std::fs::create_dir(&src).unwrap();
    git(&src, &["init", "-q"]);
    git(&src, &["commit", "--allow-empty", "-qm", "base"]);

    // Keep the checked-in path filters, but use cheap commands for the selected steps.
    let recipe = hgl_ai_build::Recipe::parse(include_str!("../../../recipes/hgl-ai.toml")).unwrap();
    let mut fixture = String::from("repo = 'demo'\n");
    for step in recipe.steps {
        fixture.push_str(&format!("[[step]]\nname = '{}'\nrun = 'true'\n", step.name));
        if let Some(on) = step.on {
            fixture.push_str(&format!("on = {}\n", serde_json::to_string(&on).unwrap()));
        }
        if let Some(paths) = step.paths {
            fixture.push_str(&format!(
                "paths = {}\n",
                serde_json::to_string(&paths).unwrap()
            ));
        }
    }
    let file = dir.0.join("recipe.toml");
    std::fs::write(&file, fixture).unwrap();
    let core_steps = ["fmt", "clippy", "test", "web"];
    for (path, selected) in [
        ("docs/guide.md", &[][..]),
        ("crates/demo/src/lib.rs", &core_steps[..]),
        ("examples/hgl-github.toml", &["clippy", "test"][..]),
    ] {
        let base = git(&src, &["rev-parse", "HEAD"]);
        let changed = src.join(path);
        std::fs::create_dir_all(changed.parent().unwrap()).unwrap();
        std::fs::write(changed, "change").unwrap();
        git(&src, &["add", path]);
        git(&src, &["commit", "-qm", "change"]);
        let out = hgl_ai()
            .args([
                "--json",
                "build",
                "run",
                "demo",
                "--pr-base",
                &base,
                "--recipe",
            ])
            .arg(&file)
            .arg("--build-dir")
            .arg(dir.0.join("build"))
            .arg("--log-dir")
            .arg(dir.0.join("logs"))
            .env("GITHUB_EVENT_NAME", "pull_request")
            .env("GITHUB_REF", "refs/pull/7/merge")
            .env("HGL_AI_CONFIG", dir.0.join("none.toml"))
            .env_remove("HGL_AI_TASK_DIR")
            .env_remove("HGL_AI_TURN")
            .current_dir(&src)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        let summary: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let steps = summary["steps"].as_array().unwrap();
        for name in core_steps {
            let step = steps.iter().find(|s| s["name"] == name).unwrap();
            let expected = if selected.contains(&name) {
                "pass"
            } else {
                "skipped"
            };
            assert_eq!(step["status"], expected, "{path} {name}");
        }
        // On a PR build, package-x86_64-unknown-linux-musl is skipped as main/release only
        // even when crate sources changed (hgl-ai#1385).
        let package = steps
            .iter()
            .find(|s| s["name"] == "package-x86_64-unknown-linux-musl")
            .unwrap();
        assert_eq!(package["status"], "skipped", "{path} package step");
        assert!(
            package.get("selection").is_none(),
            "{path} package selection should stay omitted for older readers: {package}"
        );
        assert_eq!(
            package["trigger_skip"], "main-release-only",
            "{path} package trigger_skip"
        );
        let guard = steps
            .iter()
            .find(|s| s["name"] == "deployment-literals")
            .unwrap();
        assert_eq!(guard["status"], "pass", "{path} deployment-literals");
        let structure = steps.iter().find(|s| s["name"] == "structure").unwrap();
        assert_eq!(structure["status"], "pass", "{path} structure");
        if selected.is_empty() {
            assert!(steps.iter().all(|s| matches!(
                s["name"].as_str(),
                Some("deployment-literals" | "structure")
            ) || s["status"] == "skipped"));
        }
    }

    // A main build runs package-x86_64-unknown-linux-musl as well as all other steps.
    let main_out = hgl_ai()
        .args(["--json", "build", "run", "demo", "--recipe"])
        .arg(&file)
        .arg("--build-dir")
        .arg(dir.0.join("build"))
        .arg("--log-dir")
        .arg(dir.0.join("logs"))
        .env("GITHUB_EVENT_NAME", "push")
        .env("GITHUB_REF", "refs/heads/main")
        .env("HGL_AI_CONFIG", dir.0.join("none.toml"))
        .env_remove("HGL_AI_TASK_DIR")
        .env_remove("HGL_AI_TURN")
        .current_dir(&src)
        .output()
        .unwrap();
    assert!(main_out.status.success(), "{}", text(&main_out));
    let main_summary: serde_json::Value = serde_json::from_slice(&main_out.stdout).unwrap();
    let main_steps = main_summary["steps"].as_array().unwrap();
    let package = main_steps
        .iter()
        .find(|s| s["name"] == "package-x86_64-unknown-linux-musl")
        .unwrap();
    assert_eq!(package["status"], "pass", "main build runs musl package");
    assert_eq!(package["selection"], "full");
}

#[test]
fn local_build_selects_integration_by_pr_paths_and_event() {
    let dir = Scratch::new("path-selection");
    let src = dir.0.join("src");
    std::fs::create_dir_all(&src).unwrap();
    git(&src, &["init", "--quiet"]);
    std::fs::create_dir_all(src.join("integration/nested")).unwrap();
    let case = "integration/nested/case1.rs";
    std::fs::write(src.join(case), "fixture").unwrap();
    git(&src, &["add", case]);
    git(&src, &["commit", "--quiet", "-m", "base"]);
    let base = git(&src, &["rev-parse", "HEAD"]);
    std::fs::create_dir_all(src.join("other/integration/nested")).unwrap();
    std::fs::write(src.join("other").join(case), "unrelated").unwrap();
    git(&src, &["add", "other"]);
    git(&src, &["commit", "--quiet", "-m", "unrelated change"]);

    let recipe = dir.0.join("r.toml");
    std::fs::write(
        &recipe,
        r#"repo = "demo"
[[step]]
name = "prepare"
paths = ["tools/**"]
run = 'touch "$HGL_AI_BUILD_DIR/prepared"'
[[step]]
name = "integration"
paths = ["integration/**/case?.rs", "Cargo.lock"]
needs = ["step:prepare"]
run = 'test -f "$HGL_AI_BUILD_DIR/prepared" && rm "$HGL_AI_BUILD_DIR/prepared"'
"#,
    )
    .unwrap();
    let run = |event: &str, git_ref: &str, base: Option<&str>| {
        let mut cmd = hgl_ai();
        cmd.args(["--json", "build", "run", "demo", "--recipe"])
            .arg(&recipe)
            .args(["--steps", "prepare,integration"])
            .arg("--build-dir")
            .arg(dir.0.join("build"))
            .arg("--log-dir")
            .arg(dir.0.join("logs"))
            .current_dir(&src)
            .env("HGL_AI_CONFIG", dir.0.join("none.toml"))
            .env_remove("HGL_AI_TASK_DIR")
            .env_remove("HGL_AI_TURN")
            .env_remove("GITHUB_EVENT_NAME")
            .env_remove("GITHUB_REF")
            .env("GIT_LITERAL_PATHSPECS", "1");
        if !event.is_empty() {
            cmd.env("GITHUB_EVENT_NAME", event);
        }
        if !git_ref.is_empty() {
            cmd.env("GITHUB_REF", git_ref);
        }
        if let Some(base) = base {
            cmd.args(["--pr-base", base]);
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{}", text(&output));
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let unrelated = run("pull_request", "refs/pull/7/merge", Some(&base));
    assert_eq!(unrelated["status"], "pass");
    let step = &unrelated["steps"][1];
    assert_eq!(step["status"], "skipped");
    assert_eq!(step["selection"], "unrelated");
    assert!(step.get("log").is_none());
    assert_eq!(unrelated["steps"][0]["status"], "skipped");
    let explicit_base = run("", "", Some(&base));
    assert_eq!(explicit_base["steps"][1]["selection"], "unrelated");

    let missing = "0".repeat(40);
    for (event, git_ref, pr_base, reason) in [
        ("", "refs/tags/v1.0", None, "release-tag"),
        ("push", "refs/tags/v1.0", Some(base.as_str()), "release-tag"),
        ("push", "refs/heads/main", Some(base.as_str()), "full"),
        (
            "workflow_dispatch",
            "refs/heads/main",
            Some(base.as_str()),
            "workflow-dispatch",
        ),
        (
            "schedule",
            "refs/heads/main",
            Some(base.as_str()),
            "nightly",
        ),
        ("pull_request", "refs/pull/7/merge", None, "unavailable"),
        (
            "pull_request",
            "refs/pull/7/merge",
            Some(missing.as_str()),
            "unavailable",
        ),
    ] {
        let s = run(event, git_ref, pr_base);
        assert_eq!(s["steps"][1]["status"], "pass");
        assert_eq!(s["steps"][1]["selection"], reason);
    }

    // A checkout with uncommitted work cannot use a commit-only comparison.
    std::fs::write(src.join("scratch"), "dirty").unwrap();
    let dirty = run("pull_request", "refs/pull/7/merge", Some(&base));
    assert_eq!(dirty["steps"][1]["status"], "pass");
    assert_eq!(dirty["steps"][1]["selection"], "unavailable");
    std::fs::remove_file(src.join("scratch")).unwrap();

    let malformed = run(
        "pull_request",
        "refs/pull/7/merge",
        Some("fixture-sensitive\x1b\n"),
    );
    assert_eq!(malformed["steps"][1]["selection"], "unavailable");
    assert!(!malformed.to_string().contains("fixture-sensitive"));

    // A move out of the matching directory changes its old path.
    git(&src, &["mv", case, "moved.rs"]);
    git(&src, &["commit", "--quiet", "-m", "move matching file"]);
    let matched = run("pull_request", "refs/pull/7/merge", Some(&base));
    assert_eq!(matched["steps"][0]["selection"], "required");
    assert_eq!(matched["steps"][1]["status"], "pass");
    assert_eq!(matched["steps"][1]["selection"], "matched");
}

/// Carbon's finding 10 on #12: a range in an XML report is read from that report, which
/// the summary names.
#[test]
fn a_report_range_reads_the_report() {
    let dir = Scratch::new("xml");
    let src = dir.0.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let recipe = dir.0.join("r.toml");
    std::fs::write(
        &recipe,
        r#"repo = "demo"
[[step]]
name = "test"
run = "printf 'ran\n'; printf '<testsuite><testcase name=\"t1\"><failure message=\"boom\"/></testcase></testsuite>\n' > $HGL_AI_BUILD_DIR/report.xml"
parser = "junit"
artifacts = ["$HGL_AI_BUILD_DIR/report.xml"]
"#,
    )
    .unwrap();
    let logs = dir.0.join("logs");
    let run = |args: &[&str]| {
        hgl_ai()
            .args(args)
            .arg("--log-dir")
            .arg(&logs)
            .env("HGL_AI_CONFIG", dir.0.join("none.toml"))
            .env_remove("HGL_AI_TASK_DIR")
            .env_remove("HGL_AI_TURN")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let o = hgl_ai()
        .args(["--json", "build", "run", "demo", "--recipe"])
        .arg(&recipe)
        .arg("--dir")
        .arg(&src)
        .arg("--build-dir")
        .arg(dir.0.join("build"))
        .arg("--log-dir")
        .arg(&logs)
        .env("HGL_AI_CONFIG", dir.0.join("none.toml"))
        .env_remove("HGL_AI_TASK_DIR")
        .env_remove("HGL_AI_TURN")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let s: serde_json::Value =
        serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("{}", text(&o)));
    let f = &s["tests"]["failures"][0];
    let source = f["source"].as_str().unwrap().to_string();
    assert_eq!(source, "artifacts/test/report.xml");
    let id = s["id"].as_str().unwrap().to_string();
    let range = format!("{}-{}", f["start"], f["end"]);
    let o = run(&["build", "log", &id, &source, "--bytes", &range]);
    let got = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(got.starts_with("<testcase name=\"t1\">"), "{}", text(&o));
    let o = run(&["build", "status", &id]);
    let t = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(t.contains(&format!("[{source} {range}]")), "{t}");
    // Nothing outside the run's directory.
    let o = run(&["build", "log", &id, "../../r.toml"]);
    assert_ne!(o.status.code(), Some(0), "{}", text(&o));
}

/// Carbon's second review of #12, finding 7: a `build shell` checkout is not a job's,
/// so a builder starting meanwhile (its cleanup of leftover jobs) leaves it alone.
#[tokio::test]
async fn a_shell_checkout_survives_a_builder_starting() {
    use hgl_ai_test_hub::signal::{Gate, Signal};
    let dir = Scratch::new("shell");
    let remotes = dir.0.join("remotes");
    std::fs::create_dir_all(&remotes).unwrap();
    git(
        &remotes,
        &["init", "--quiet", "--bare", "-b", "main", "demo.git"],
    );
    let seed = dir.0.join("seed");
    git(
        &dir.0,
        &[
            "clone",
            "--quiet",
            &remotes.join("demo.git").display().to_string(),
            "seed",
        ],
    );
    std::fs::write(seed.join("f.txt"), "x\n").unwrap();
    git(&seed, &["checkout", "--quiet", "-b", "main"]);
    git(&seed, &["add", "f.txt"]);
    git(&seed, &["commit", "--quiet", "-m", "c"]);
    git(&seed, &["push", "--quiet", "origin", "main"]);
    let mut cfg = hgl_ai_config::Config::new("lab1");
    cfg.paths.work_root = dir.0.join("work").display().to_string();
    cfg.paths.data_dir = dir.0.join("data").display().to_string();
    cfg.github.clone_url = format!("{}/{{repo}}.git", remotes.display());
    let config = dir.0.join("config.toml");
    cfg.save(&config).unwrap();
    let (ready, go, result) = (dir.0.join("ready"), dir.0.join("go"), dir.0.join("result"));
    let started = Signal::new(&ready);
    let resume = Gate::new(&go);
    let sh = dir.0.join("shell.sh");
    std::fs::write(
        &sh,
        format!(
            "#!/bin/sh\necho ready > '{}'\nread -r token < '{}'\nif [ -f f.txt ]; then echo kept; else echo gone; fi > '{}'\n",
            ready.display(),
            go.display(),
            result.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = hgl_ai();
    command
        .arg("--config")
        .arg(&config)
        .args(["build", "shell", "--platform", platform(), "demo", "--dir"])
        .arg(&seed)
        .env("SHELL", &sh)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("HGL_AI_TASK_DIR")
        .env_remove("HGL_AI_TURN")
        .stdin(Stdio::null());
    let mut shell = Producer::spawn(command, dir.0.join("shell.log"));
    assert_eq!(
        shell.expect_event("shell readiness", started.next()).await,
        "ready"
    );
    // A builder starts on this host: it removes leftover job directories.
    use hgl_ai_build::exec::Executor;
    hgl_ai_build::exec::local::Local::new(
        dir.0.join("work/builder"),
        Default::default(),
        hgl_ai_tree::Git::default(),
    )
    .clean_all(&Default::default())
    .unwrap();
    resume.release();
    assert!(shell.child.wait().await.unwrap().success());
    assert_eq!(std::fs::read_to_string(&result).unwrap(), "kept\n");
}

/// hgl-ai#1298: `hgl-ai build shell` resolves its clone URL through the configured forge
/// profile and preserves that origin on the shared bare clone instead of resetting it to
/// the legacy `[github]` URL.
#[test]
fn a_shell_checkout_preserves_the_resolved_forge_origin() {
    let dir = Scratch::new("shell-forge");
    let remotes = dir.0.join("remotes");
    let forge_owner = remotes.join("forge-owner");
    std::fs::create_dir_all(&forge_owner).unwrap();
    git(
        &forge_owner,
        &["init", "--quiet", "--bare", "-b", "main", "demo.git"],
    );
    let forge_remote = forge_owner.join("demo.git").display().to_string();
    let seed = dir.0.join("seed");
    git(&dir.0, &["clone", "--quiet", &forge_remote, "seed"]);
    std::fs::write(seed.join("f.txt"), "forge\n").unwrap();
    git(&seed, &["checkout", "--quiet", "-b", "main"]);
    git(&seed, &["add", "f.txt"]);
    git(&seed, &["commit", "--quiet", "-m", "c"]);
    git(&seed, &["push", "--quiet", "origin", "main"]);
    let head = git(&seed, &["rev-parse", "HEAD"]);

    // Seed the shared bare clone with the resolved forge origin so `build shell` exercises
    // the `remote set-url origin` path in `crates/build/src/exec/mod.rs`.
    let clones = dir.0.join("work/builder/clones");
    std::fs::create_dir_all(&clones).unwrap();
    git(
        &clones,
        &["clone", "--quiet", "--bare", &forge_remote, "demo"],
    );

    let mut cfg: hgl_ai_config::Config = toml::from_str(&format!(
        r#"
host = "lab1"
[forge]
default_profile = "main"
[forge.profiles.main]
provider = "forgejo"
owner = "forge-owner"
web_base = "https://forge.example.test/forge"
api_base = "https://forge.example.test/forge/api/v1"
clone_url = "{}/{{owner}}/{{repo}}.git"
"#,
        remotes.display(),
    ))
    .unwrap();
    cfg.paths.work_root = dir.0.join("work").display().to_string();
    cfg.paths.data_dir = dir.0.join("data").display().to_string();
    cfg.github.repos = vec!["demo".into()];
    assert_ne!(cfg.github.clone_url_for("demo"), forge_remote);
    let config = dir.0.join("config.toml");
    cfg.save(&config).unwrap();

    let recorded = dir.0.join("head");
    let sh = dir.0.join("shell.sh");
    std::fs::write(
        &sh,
        format!("#!/bin/sh\ngit rev-parse HEAD > '{}'\n", recorded.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = hgl_ai()
        .arg("--config")
        .arg(&config)
        .args(["build", "shell", "--platform", platform(), "demo", "--dir"])
        .arg(&seed)
        .env("SHELL", &sh)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("HGL_AI_TASK_DIR")
        .env_remove("HGL_AI_TURN")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(std::fs::read_to_string(&recorded).unwrap().trim(), head);
    assert_eq!(
        git(&clones.join("demo"), &["remote", "get-url", "origin"]),
        forge_remote,
        "opening a build shell must keep the resolved forge origin"
    );
}

#[test]
fn missing_detached_status_reports_dead_process() {
    let dir = Scratch::new("dead");
    let id = "20261127-230000-abcdef";
    let run = dir.0.join(id);
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(run.join("pid"), "0\n").unwrap();
    let o = hgl_ai()
        .args(["build", "status", id, "--log-dir"])
        .arg(&dir.0)
        .env_remove("HGL_AI_TASK_DIR")
        .env("HGL_AI_CONFIG", dir.0.join("missing"))
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("stopped"),
        "{}",
        text(&o)
    );
}

#[cfg(feature = "integration-tests")]
#[test]
fn local_task_builds_initialize_missing_pinned_submodules() {
    let dir = Scratch::new("pinned-submodules");
    let seed = dir.0.join("seed");
    std::fs::create_dir(&seed).unwrap();
    git(&seed, &["init", "--quiet"]);
    for (name, file, module) in [
        ("core", "hgl/core/calendar.hgl", "spec/hgl_core"),
        ("spec", "hgl/spec/syntax.hgl", "spec/hgl_spec"),
    ] {
        let pinned = dir.0.join(format!("pinned-{name}"));
        std::fs::create_dir(&pinned).unwrap();
        git(&pinned, &["init", "--quiet"]);
        let source = pinned.join(file);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(source, "pinned\n").unwrap();
        git(&pinned, &["add", "."]);
        git(&pinned, &["commit", "--quiet", "-m", "pinned sources"]);
        git(
            &seed,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--quiet",
                pinned.to_str().unwrap(),
                module,
            ],
        );
    }
    git(&seed, &["commit", "--quiet", "-m", "pin Core and Spec"]);

    let task = dir.0.join("task");
    std::fs::create_dir(&task).unwrap();
    git(
        &task,
        &[
            "clone",
            "--quiet",
            "--no-recurse-submodules",
            seed.to_str().unwrap(),
            "src",
        ],
    );
    let src = task.join("src");
    let status = git(&src, &["submodule", "status"]);
    assert_eq!(
        status.lines().filter(|line| line.starts_with('-')).count(),
        2
    );
    assert!(!src.join("spec/hgl_core/hgl/core/calendar.hgl").exists());
    assert!(!src.join("spec/hgl_spec/hgl/spec/syntax.hgl").exists());

    let recipe = dir.0.join("recipe.toml");
    std::fs::write(
        &recipe,
        r#"repo = "seed"
[[step]]
name = "clippy"
run = """
grep -qx pinned spec/hgl_core/hgl/core/calendar.hgl &&
grep -qx pinned spec/hgl_spec/hgl/spec/syntax.hgl
"""
"#,
    )
    .unwrap();
    let gitconfig = dir.0.join("gitconfig");
    std::fs::write(&gitconfig, "[protocol \"file\"]\nallow = always\n").unwrap();
    let run = || {
        hgl_ai()
            .args(["--json", "build", "run", "seed", "--recipe"])
            .arg(&recipe)
            .current_dir(&src)
            .env("HGL_AI_TASK_DIR", &task)
            .env("HGL_AI_CONFIG", dir.0.join("missing"))
            .env("GIT_CONFIG_GLOBAL", &gitconfig)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("HGL_AI_TURN")
            .output()
            .unwrap()
    };

    let fresh = run();
    assert!(fresh.status.success(), "{}", text(&fresh));
    assert!(src.join("spec/hgl_core/hgl/core/calendar.hgl").is_file());
    assert!(src.join("spec/hgl_spec/hgl/spec/syntax.hgl").is_file());
    let initialized = run();
    assert!(initialized.status.success(), "{}", text(&initialized));
}

#[cfg(feature = "integration-tests")]
#[test]
fn local_task_builds_seed_and_reuse_an_isolated_cargo_home() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = Scratch::new("cargo-home");
    let shared = dir.0.join("shared");
    let archive = "registry/cache/demo/old.crate";
    let index = "registry/index/demo/.cache/old";
    for part in [
        archive,
        index,
        "git/db/demo/HEAD",
        "registry/src/demo/lib.rs",
    ] {
        let path = shared.join(part);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "seed\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
    }
    symlink("old.crate", shared.join("registry/cache/demo/alias")).unwrap();
    std::fs::write(shared.join("config"), "[net]\noffline = true\n").unwrap();
    std::fs::write(
        shared.join("config.toml"),
        "[source.vendored]\ndirectory = 'vendor'\n",
    )
    .unwrap();
    for name in ["credentials", "credentials.toml"] {
        std::fs::write(shared.join(name), "fixture\n").unwrap();
    }
    let task = dir.0.join("task");
    std::fs::create_dir_all(task.join("src")).unwrap();
    // Simulate interruption before the staged home was published.
    let partial = task.join("cargo-home.seed");
    std::fs::create_dir(&partial).unwrap();
    std::fs::write(partial.join("partial"), "").unwrap();
    let recipe = dir.0.join("recipe.toml");
    std::fs::write(
        &recipe,
        r#"repo = "demo"
[[step]]
name = "cached"
run = '''
set -eu
test "$CARGO_HOME" = "${HGL_AI_BUILD_DIR%/*}/cargo-home"
test -s "$CARGO_HOME/registry/cache/demo/old.crate"
test -s "$CARGO_HOME/registry/index/demo/.cache/old"
test -s "$CARGO_HOME/git/db/demo/HEAD"
grep -Fxq 'offline = true' "$CARGO_HOME/config"
test -s "$CARGO_HOME/config.toml"
test ! -e "$CARGO_HOME/credentials"
test ! -e "$CARGO_HOME/credentials.toml"
test ! -e "$CARGO_HOME/partial"
test ! -e "$CARGO_HOME/registry/cache/demo/alias"
test ! -e "$CARGO_HOME/registry/src"
'''
[[step]]
name = "download"
run = 'printf new > "$CARGO_HOME/registry/cache/demo/$HGL_AI_BUILD_ID.crate"'
"#,
    )
    .unwrap();
    let run = || {
        hgl_ai()
            .args(["--json", "build", "run", "demo", "--recipe"])
            .arg(&recipe)
            .env("HGL_AI_TASK_DIR", &task)
            .env("HGL_AI_CONFIG", dir.0.join("missing"))
            .env("CARGO_HOME", &shared)
            .env_remove("HGL_AI_TURN")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let first = run();
    let second = run();
    let local = task.join("cargo-home");
    for build in [first, second] {
        let o = build.wait_with_output().unwrap();
        assert!(o.status.success(), "{}", text(&o));
        let s: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        let id = s["id"].as_str().unwrap();
        let downloaded = format!("registry/cache/demo/{id}.crate");
        assert!(local.join(&downloaded).is_file());
        assert!(!shared.join(&downloaded).exists());
    }
    assert!(!partial.exists());

    std::fs::write(local.join(archive), "local\n").unwrap();
    // A home seeded before config carryover may have a cache and just one config file.
    std::fs::remove_file(local.join("config.toml")).unwrap();
    std::fs::write(local.join("config"), "[net]\noffline = true\n# task\n").unwrap();
    let o = run().wait_with_output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(
        std::fs::read_to_string(local.join("config")).unwrap(),
        "[net]\noffline = true\n# task\n"
    );
    let config = std::fs::read_to_string(local.join("config.toml"))
        .unwrap()
        .parse::<toml::Table>()
        .unwrap();
    assert_eq!(
        config["source"]["vendored"]["directory"].as_str().unwrap(),
        dir.0.join("vendor").to_str().unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(local.join(archive)).unwrap(),
        "local\n"
    );
    assert_eq!(
        std::fs::read_to_string(shared.join(archive)).unwrap(),
        "seed\n"
    );
}

#[cfg(feature = "integration-tests")]
#[test]
fn local_task_builds_use_the_inherited_config_relative_wrapper() {
    use std::os::unix::fs::PermissionsExt;

    let dir = Scratch::new("cargo-wrapper");
    let src = dir.0.join("src");
    // The sandbox permits checkout tools. Keep the fixture wrapper in that grant.
    let inherited = src.join("inherited config");
    let tools = inherited.join("tools");
    let shared = inherited.join(".cargo");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    let wrapper = tools.join("wrapper");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\nprintf used > \"$HGL_AI_BUILD_DIR/wrapper-used\"\nexec \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    // CI places test scratch under the repository workspace's target directory.
    std::fs::write(dir.0.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    std::fs::create_dir_all(src.join("src")).unwrap();
    std::fs::write(
        src.join("Cargo.toml"),
        "[package]\nname = 'wrapper-test'\nversion = '0.1.0'\nedition = '2021'\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(
        src.join("Cargo.lock"),
        "version = 4\n[[package]]\nname = 'wrapper-test'\nversion = '0.1.0'\n",
    )
    .unwrap();
    std::fs::write(src.join("src/lib.rs"), "pub fn example() {}\n").unwrap();
    let recipe = dir.0.join("recipe.toml");
    // The synthetic Cargo home has no toolchain shims. Use the installed binaries
    // that built the harness, which the Seatbelt toolchain grant can reach.
    let cargo_bin = Path::new(env!("CARGO"));
    let cargo = toml::Value::String(cargo_bin.display().to_string());
    let rustc = toml::Value::String(cargo_bin.with_file_name("rustc").display().to_string());
    std::fs::write(
        &recipe,
        format!(
            r#"repo = "demo"
env = {{ FIXTURE_CARGO = {cargo}, RUSTC = {rustc} }}
[[step]]
name = "check"
run = '''
set -eu
test "$CARGO_BUILD_BUILD_DIR" = "${{CARGO_TARGET_DIR%/target}}/intermediates"
"$FIXTURE_CARGO" check --locked --offline
'''
"#
        ),
    )
    .unwrap();
    // A task must be able to build even when the host builder and the copied Cargo
    // config point to intermediate paths that cannot be used as directories.
    let builder_intermediates = dir.0.join("builder-intermediates");
    let config_intermediates = inherited.join("config-intermediates");
    std::fs::write(&builder_intermediates, "builder\n").unwrap();
    std::fs::write(&config_intermediates, "config\n").unwrap();
    for (name, inherited_intermediates) in [
        ("config.toml", Some(&builder_intermediates)),
        ("config", None),
    ] {
        let conf = shared.join(name);
        std::fs::write(
            &conf,
            "[build]\nrustc-wrapper = 'tools/wrapper'\nbuild-dir = 'config-intermediates'\n",
        )
        .unwrap();
        let task = dir.0.join(name);
        let mut cmd = hgl_ai();
        cmd.args(["build", "run", "demo", "--recipe"])
            .arg(&recipe)
            .arg("--dir")
            .arg(&src)
            .env("HGL_AI_TASK_DIR", &task)
            .env("HGL_AI_CONFIG", dir.0.join("missing"))
            .env("CARGO_HOME", &shared)
            .env_remove("RUSTC_WRAPPER")
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER");
        if let Some(inherited_intermediates) = inherited_intermediates {
            cmd.env("CARGO_BUILD_BUILD_DIR", inherited_intermediates);
        } else {
            cmd.env_remove("CARGO_BUILD_BUILD_DIR");
        }
        let o = cmd.output().unwrap();
        assert!(o.status.success(), "{}", text(&o));
        assert!(
            task.join("build/wrapper-used").is_file(),
            "{name}: wrapper did not run"
        );
        std::fs::remove_file(conf).unwrap();
    }
}

#[cfg(feature = "integration-tests")]
#[test]
fn repeated_local_builds_reuse_one_cargo_output() {
    let dir = Scratch::new("repeated-builds");
    let task = dir.0.join("task");
    let src = dir.0.join("src");
    let build = task.join("build");
    let recipe = dir.0.join("recipe.toml");
    std::fs::create_dir(&task).unwrap();
    std::fs::create_dir_all(src.join("src")).unwrap();
    std::fs::write(
        src.join("Cargo.toml"),
        "[package]\nname='probe'\nversion='0.1.0'\nedition='2021'\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(
        src.join("Cargo.lock"),
        "version = 4\n[[package]]\nname='probe'\nversion='0.1.0'\n",
    )
    .unwrap();
    std::fs::write(src.join("src/lib.rs"), "#[test] fn first() {}\n").unwrap();
    git(&src, &["init", "-q"]);
    git(&src, &["add", "."]);
    git(&src, &["commit", "-qm", "first"]);
    let cargo = Path::new(env!("CARGO"));
    std::fs::write(
        &recipe,
        format!(
            r#"repo = "demo"
env = {{ FIXTURE_CARGO = {}, RUSTC = {} }}
[[step]]
name = "test"
run = 'printf "%s\n" "$CARGO_TARGET_DIR" && "$FIXTURE_CARGO" test --lib --locked --offline'
parser = "cargo"
"#,
            toml::Value::String(cargo.display().to_string()),
            toml::Value::String(cargo.with_file_name("rustc").display().to_string())
        ),
    )
    .unwrap();
    let run = || {
        let out = hgl_ai()
            .args(["--json", "build", "run", "demo", "--recipe"])
            .arg(&recipe)
            .arg("--dir")
            .arg(&src)
            .env("HGL_AI_TASK_DIR", &task)
            .env("HGL_AI_CONFIG", dir.0.join("missing"))
            .env("CARGO_HOME", dir.0.join("empty-home"))
            .env("CARGO_BUILD_BUILD_DIR", dir.0.join("inherited"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        let summary: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let log = std::fs::read_to_string(
            task.join("build-logs")
                .join(summary["id"].as_str().unwrap())
                .join("test.log"),
        )
        .unwrap();
        (PathBuf::from(log.lines().next().unwrap()), summary)
    };

    let (target, summary) = run();
    assert_eq!(summary["tests"]["passed"], 1);
    std::fs::write(
        src.join("src/lib.rs"),
        "#[test] fn first() {}\n#[test] fn second() {}\n",
    )
    .unwrap();
    git(&src, &["add", "src/lib.rs"]);
    git(&src, &["commit", "-qm", "second"]);
    let (committed, summary) = run();
    assert_eq!(summary["tests"]["passed"], 2);
    std::fs::write(
        src.join("src/lib.rs"),
        "#[test] fn first() {}\n#[test] fn second() {}\n#[test] fn third() {}\n",
    )
    .unwrap();
    let (dirty, summary) = run();
    assert_eq!(summary["tests"]["passed"], 3);
    assert_eq!(committed, target);
    assert_eq!(dirty, target);
    assert_eq!(std::fs::read_dir(build.join("cargo")).unwrap().count(), 1);
}

#[cfg(feature = "integration-tests")]
#[test]
fn local_checkouts_sharing_a_build_root_run_their_own_tests() {
    let dir = Scratch::new("checkout-tests");
    let task = dir.0.join("task");
    let build = dir.0.join("shared-build");
    let recipe = dir.0.join("recipe.toml");
    let cargo = Path::new(env!("CARGO"));
    std::fs::create_dir(&task).unwrap();
    std::fs::write(
        &recipe,
        format!(
            r#"repo = "demo"
env = {{ FIXTURE_CARGO = {}, RUSTC = {}, CARGO_TARGET_DIR = "wrong", CARGO_BUILD_BUILD_DIR = "wrong" }}
[[step]]
name = "test"
run = 'printf "%s\n" "$CARGO_TARGET_DIR" "$CARGO_BUILD_BUILD_DIR" && "$FIXTURE_CARGO" test --lib --locked --offline'
parser = "cargo"
"#,
            toml::Value::String(cargo.display().to_string()),
            toml::Value::String(cargo.with_file_name("rustc").display().to_string())
        ),
    ).unwrap();
    let mut outputs = Vec::new();
    for name in ["first", "second"] {
        let src = dir.0.join(name);
        std::fs::create_dir_all(src.join("src")).unwrap();
        std::fs::write(
            src.join("Cargo.toml"),
            "[package]\nname='probe'\nversion='0.1.0'\nedition='2021'\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(
            src.join("Cargo.lock"),
            "version = 4\n[[package]]\nname='probe'\nversion='0.1.0'\n",
        )
        .unwrap();
        std::fs::write(src.join("src/lib.rs"), format!("#[test] fn {name}() {{}}")).unwrap();
        git(&src, &["init", "-q"]);
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", name]);
        let out = hgl_ai()
            .args(["--json", "build", "run", "demo", "--recipe"])
            .arg(&recipe)
            .arg("--dir")
            .arg(&src)
            .arg("--build-dir")
            .arg(&build)
            .env("HGL_AI_TASK_DIR", &task)
            .env("HGL_AI_CONFIG", dir.0.join("missing"))
            .env("CARGO_HOME", dir.0.join("empty-home"))
            .env("CARGO_BUILD_BUILD_DIR", dir.0.join("inherited"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        let summary: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(summary["tests"]["passed"], 1);
        let log_dir = task
            .join("build-logs")
            .join(summary["id"].as_str().unwrap());
        let log = std::fs::read_to_string(log_dir.join("test.log")).unwrap();
        assert!(log.contains(&format!("test {name} ... ok")), "{log}");
        let mut lines = log.lines();
        let target = PathBuf::from(lines.next().unwrap());
        let intermediate = PathBuf::from(lines.next().unwrap());
        assert!(target.starts_with(&build) && intermediate.starts_with(&build));
        outputs.push((target, intermediate));
    }
    assert_ne!(outputs[0].0, outputs[1].0);
    assert_ne!(outputs[0].1, outputs[1].1);
}

#[cfg(feature = "integration-tests")]
#[test]
fn local_clippy_matches_cold_after_a_workspace_api_change() {
    let dir = Scratch::new("checkout-clippy");
    let task = dir.0.join("task");
    let shared = dir.0.join("shared-build");
    let recipe = dir.0.join("recipe.toml");
    std::fs::create_dir(&task).unwrap();
    let write_revision = |src: &Path, api_field: &str, caller_field: &str| {
        std::fs::write(
            src.join("api/src/lib.rs"),
            format!("pub struct Record {{\n    pub {api_field}: u32,\n}}\n"),
        )
        .unwrap();
        std::fs::write(
            src.join("caller/src/lib.rs"),
            format!(
                "pub fn record() -> cache_probe_api::Record {{\n    cache_probe_api::Record {{ {caller_field}: 1 }}\n}}\n"
            ),
        )
        .unwrap();
    };
    for name in ["old", "new"] {
        let src = dir.0.join(name);
        std::fs::create_dir_all(src.join("api/src")).unwrap();
        std::fs::create_dir_all(src.join("caller/src")).unwrap();
        std::fs::write(
            src.join("Cargo.toml"),
            "[workspace]\nmembers = [\"api\", \"caller\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        std::fs::write(
            src.join("api/Cargo.toml"),
            "[package]\nname = \"cache-probe-api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            src.join("caller/Cargo.toml"),
            "[package]\nname = \"cache-probe-caller\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncache-probe-api = { path = \"../api\" }\n",
        )
        .unwrap();
        std::fs::write(
            src.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"cache-probe-api\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"cache-probe-caller\"\nversion = \"0.1.0\"\ndependencies = [\n \"cache-probe-api\",\n]\n",
        )
        .unwrap();
        write_revision(&src, "old", "old");
        git(&src, &["init", "-q"]);
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "old API"]);
    }
    let cargo = Path::new(env!("CARGO"));
    std::fs::write(
        &recipe,
        format!(
            r#"repo = "demo"
env = {{ FIXTURE_CARGO = {}, RUSTC = {}, CARGO_TERM_COLOR = "never" }}
[[step]]
name = "clippy"
run = 'printf "%s\n" "$CARGO_TARGET_DIR" && "$FIXTURE_CARGO" clippy --workspace --all-targets --locked --offline --message-format=json -- -D warnings'
parser = "cargo"
needs = ["tool:cargo"]
"#,
            toml::Value::String(cargo.display().to_string()),
            toml::Value::String(cargo.with_file_name("rustc").display().to_string())
        ),
    )
    .unwrap();
    let run = |src: &Path, build: &Path, pass: bool| {
        let out = hgl_ai()
            .args(["--json", "build", "run", "demo", "--recipe"])
            .arg(&recipe)
            .arg("--dir")
            .arg(src)
            .arg("--build-dir")
            .arg(build)
            .env("HGL_AI_TASK_DIR", &task)
            .env("HGL_AI_CONFIG", dir.0.join("missing"))
            .env("CARGO_HOME", dir.0.join("empty-home"))
            .env("CARGO_BUILD_BUILD_DIR", dir.0.join("inherited"))
            .output()
            .unwrap();
        assert_eq!(out.status.success(), pass, "{}", text(&out));
        let summary: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(summary["status"], if pass { "pass" } else { "fail" });
        let log = std::fs::read_to_string(
            task.join("build-logs")
                .join(summary["id"].as_str().unwrap())
                .join("clippy.log"),
        )
        .unwrap();
        (PathBuf::from(log.lines().next().unwrap()), summary)
    };

    let old = dir.0.join("old");
    let new = dir.0.join("new");
    let (old_target, old_summary) = run(&old, &shared, true);
    let (new_target, new_old_summary) = run(&new, &shared, true);
    assert_ne!(old_target, new_target);
    assert_eq!(old_summary["steps"][0]["cache"], "miss");
    assert_eq!(new_old_summary["steps"][0]["cache"], "miss");

    write_revision(&new, "new", "new");
    git(&new, &["add", "."]);
    git(&new, &["commit", "-qm", "new API and caller"]);
    let (warm_target, warm) = run(&new, &shared, true);
    assert_eq!(warm_target, new_target);
    assert_eq!(warm["steps"][0]["cache"], "miss");
    let (repeat_target, repeat) = run(&new, &shared, true);
    assert_eq!(repeat_target, new_target);
    assert_eq!(repeat["steps"][0]["cache"], "hit");
    let (cold_target, cold) = run(&new, &dir.0.join("cold-pass"), true);
    assert_ne!(cold_target, new_target);
    assert_eq!(cold["steps"][0]["cache"], "miss");
    assert_eq!(cold["checkout_sha"], warm["checkout_sha"]);
    assert_eq!(cold["tree"], warm["tree"]);

    let (old_warm_target, old_warm) = run(&old, &shared, true);
    assert_eq!(old_warm_target, old_target);
    assert_eq!(old_warm["steps"][0]["cache"], "hit");
    let (old_cold_target, old_cold) = run(&old, &dir.0.join("cold-old"), true);
    assert_ne!(old_cold_target, old_target);
    assert_eq!(old_cold["steps"][0]["cache"], "miss");
    assert_eq!(old_cold["status"], old_warm["status"]);
    assert_eq!(old_cold["checkout_sha"], old_warm["checkout_sha"]);
    assert_eq!(old_cold["tree"], old_warm["tree"]);
    assert_eq!(old_warm["checkout_sha"], old_summary["checkout_sha"]);
    assert_eq!(old_warm["tree"], old_summary["tree"]);

    std::fs::write(
        new.join("caller/src/lib.rs"),
        "pub fn record() -> cache_probe_api::Record {\n    cache_probe_api::Record { old: 1 }\n}\n",
    )
    .unwrap();
    git(&new, &["add", "caller/src/lib.rs"]);
    git(&new, &["commit", "-qm", "stale caller control"]);
    let (stale_warm_target, stale_warm) = run(&new, &shared, false);
    assert_eq!(stale_warm_target, new_target);
    let stale_warm_log = std::fs::read_to_string(
        task.join("build-logs")
            .join(stale_warm["id"].as_str().unwrap())
            .join("clippy.log"),
    )
    .unwrap();
    assert!(
        stale_warm_log
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(|message| {
                message["reason"] == "compiler-artifact"
                    && message["package_id"]
                        .as_str()
                        .is_some_and(|id| id.contains("cache-probe-api"))
                    && message["fresh"] == true
            }),
        "the warm control rebuilt the API: {stale_warm_log}"
    );
    let (stale_cold_target, stale_cold) = run(&new, &dir.0.join("cold-fail"), false);
    assert_ne!(stale_cold_target, new_target);
    assert_eq!(stale_cold["steps"][0]["cache"], "miss");
    assert_eq!(stale_cold["checkout_sha"], stale_warm["checkout_sha"]);
    assert_eq!(stale_cold["tree"], stale_warm["tree"]);
    for summary in [&stale_warm, &stale_cold] {
        let error = &summary["errors"][0];
        assert_eq!(error["code"], "E0560");
        assert!(
            error["file"]
                .as_str()
                .unwrap()
                .ends_with("caller/src/lib.rs")
        );
        assert_eq!(error["line"], 2);
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("no field named `old`")
        );
    }
}

#[test]
fn local_run_isolates_environment_without_a_task() {
    let dir = Scratch::new("env");
    let src = dir.0.join("src");
    let build = dir.0.join("build");
    let logs = dir.0.join("logs");
    std::fs::create_dir_all(&src).unwrap();
    let recipe = dir.0.join("recipe.toml");
    std::fs::write(
        &recipe,
        r#"repo = "demo"
[[step]]
name = "env"
run = '''
if [ "${HGL_TEST_EXPECT_CONSOLE_DENIED:-0}" = 1 ]; then test ! -e /dev/console || exit 1; fi
printf '%s\n%s\n' "$TMPDIR" "$CARGO_TARGET_DIR"'''
"#,
    )
    .unwrap();
    let mut cmd = hgl_ai();
    #[cfg(target_os = "macos")]
    if !hgl_ai_seatbelt::probe::is_confined().unwrap() {
        // Reproduce the seat's denial before starting the real foreground CLI.
        // A second multi-user launcher would fail its console identity check.
        cmd = in_scratch(Command::new(hgl_ai_seatbelt::EXEC));
        cmd.args([
            "-p",
            r#"(version 1)(allow default)(deny file-read-metadata (literal "/dev/console"))"#,
        ])
        .arg(env!("CARGO_BIN_EXE_hgl-ai"))
        .env("HGL_TEST_EXPECT_CONSOLE_DENIED", "1");
    }
    let o = cmd
        .args(["--json", "build", "run", "demo", "--recipe"])
        .arg(&recipe)
        .arg("--dir")
        .arg(&src)
        .arg("--build-dir")
        .arg(&build)
        .arg("--log-dir")
        .arg(&logs)
        .env_remove("HGL_AI_TASK_DIR")
        .env("HGL_AI_CONFIG", dir.0.join("missing"))
        .env("TMPDIR", &dir.0)
        .env("CARGO_TARGET_DIR", dir.0.join("caller-target"))
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let summary: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    let run = logs.join(summary["id"].as_str().unwrap());
    let actual = std::fs::read_to_string(run.join("env.log")).unwrap();
    let (tmp, target) = actual.trim_end().split_once('\n').unwrap();
    assert_eq!(
        Path::new(tmp).canonicalize().unwrap(),
        run.join("tmp/s0").canonicalize().unwrap()
    );
    assert!(Path::new(target).starts_with(build.join("cargo")));
    assert!(Path::new(target).ends_with("target"));
}

/// hgl-ai#843: a confined seat submits a recipe build. The seat profile passes the
/// configuration, the configuration directory's handle (the shared client-relabel
/// lock) and the hub credential; a file in the configuration directory without its
/// own grant stays unreadable, and the run's summary reaches the hub. Composing a
/// seat profile is a supervisor operation: an already confined harness (a builder's
/// test step) cannot determine the console user and skips.
#[cfg(feature = "integration-tests")]
#[test]
fn seat_submits_a_recipe_build_under_its_profile() {
    if !cfg!(target_os = "macos") {
        eprintln!("skipped: the seat profile runs under sandbox-exec on macOS");
        return;
    }
    use hgl_ai_seatbelt::{Launch, Mode, Network, Role};
    let mode = match hgl_ai_config::install::InstallProfile::load()
        .map_err(std::io::Error::other)
        .and_then(|profile| hgl_ai_seatbelt::is_console_developer(profile.namespaces()))
    {
        Ok(true) => Mode::SingleUser,
        Ok(false) => Mode::MultiUser,
        Err(e) => {
            eprintln!(
                "skipped: cannot determine the console user to compose the seat \
                 profile: {e}"
            );
            return;
        }
    };
    let Some(hub) = Hub::start("seat-build") else {
        return;
    };
    let o = hub.run(&["init"]);
    assert!(o.status.success(), "{}", text(&o));
    let dir = &hub.dir.0;
    let task = dir.join("work/w1/demo-1");
    let src = task.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("main.c"), "int main(void) { return 0; }\n").unwrap();
    git(&src, &["init", "-q"]);
    git(&src, &["add", "."]);
    git(&src, &["commit", "-qm", "fixture"]);
    // A sibling of the configuration, in the same directory, with no grant.
    let secret = dir.join("secret.token");
    std::fs::write(&secret, "fixture\n").unwrap();
    // The recipe lives under the task directory (the seat's work grant); the
    // sibling token stays in the configuration directory without a grant.
    let recipe = task.join("recipe.toml");
    std::fs::write(
        &recipe,
        format!(
            "repo = \"demo\"\nenv = {{ SECRET = {} }}\n[[step]]\nname = \"submit\"\nrun = '''\nset -eu\nif cat \"$SECRET\" >/dev/null 2>&1; then\n  echo \"read an un-granted file\" >&2; exit 1\nfi\nprintf submitted\n'''\n",
            toml::Value::String(secret.display().to_string())
        ),
    )
    .unwrap();
    // The seat launch, as the bridge composes it (crates/seats/src/seatbelt.rs): the
    // configuration and its directory handle, the hub credential, the toolchain, and
    // the task directory as the work grant.
    let cache = dir.join("seat-cache");
    std::fs::create_dir_all(&cache).unwrap();
    let port = hgl_ai_config::Config::load(&hub.config)
        .unwrap()
        .hub
        .url
        .parse::<async_nats::ServerAddr>()
        .unwrap()
        .port();
    let mut run = match Launch::new(
        Role::Seat,
        Network::Seat(port),
        mode,
        &task,
        &cache,
        dir,
        None,
    ) {
        Ok(run) => run,
        Err(e) => {
            eprintln!("skipped: composing the seat profile: {e}");
            return;
        }
    };
    run.grant_program(Path::new(env!("CARGO_BIN_EXE_hgl-ai")))
        .unwrap();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.clone());
    run.toolchain(&home).unwrap();
    let config = run.grant(&hub.config, false).unwrap();
    run.set_env("HGL_AI_CONFIG", config);
    run.grant_dir_open(hub.config.parent().unwrap()).unwrap();
    let token = run.grant(&dir.join("hub.token"), false).unwrap();
    run.set_env("HGL_AI_HUB_CREDENTIAL", token);
    run.set_env("CARGO_HOME", cache.join("cargo"));
    let snapshots = dir.join("work/snapshots");
    std::fs::create_dir_all(&snapshots).unwrap();
    run.grant(&snapshots, true).unwrap();
    let mut cmd = run
        .command(Path::new(env!("CARGO_BIN_EXE_hgl-ai")))
        .unwrap();
    cmd.args(["--json", "build", "run", "demo", "--recipe"])
        .arg(&recipe)
        .current_dir(&task)
        .env("HGL_AI_TASK_DIR", &task)
        .env("HGL_AI_SEAT", "w1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("HGL_AI_TURN")
        .env_remove("HGL_AI_LOG");
    let o = cmd.output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let s: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(s["status"], "pass", "{}", text(&o));
    assert_eq!(s["requester"], "w1");
    let id = s["id"].as_str().unwrap();
    assert_eq!(
        std::fs::read_to_string(task.join("build-logs").join(id).join("submit.log"))
            .unwrap()
            .trim(),
        "submitted"
    );
    // The summary reached the hub through the seat's own credential.
    let o = hub.run(&["--json", "build", "status", id]);
    assert!(o.status.success(), "{}", text(&o));
    let s: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(s["status"], "pass");
    assert_eq!(s["requester"], "w1");

    // The B2b snapshot root is outside the task directory and clone. The same seat profile
    // permits its write once the bridge grants the provisioned directory.
    let o = run
        .command(Path::new("/bin/sh"))
        .unwrap()
        .args(["-c", "printf snapshot > \"$HGL_AI_SNAPSHOT_ROOT/probe\""])
        .env("HGL_AI_SNAPSHOT_ROOT", &snapshots)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(
        std::fs::read_to_string(snapshots.join("probe")).unwrap(),
        "snapshot"
    );
}

/// hgl-ai#1963: a foreground local build in a task directory (and under Seatbelt
/// confinement) caches verified `[[source]]` archives under `<task>/builder/sources/archives`
/// (single `sources` segment) instead of `<work_root>/builder/sources/sources/archives`,
/// which Seatbelt and seat sandboxes deny writing.
#[cfg(feature = "integration-tests")]
#[test]
fn local_task_build_stages_sources_without_writing_work_root_builder() {
    use sha2::Digest as _;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct RestorePermissions(PathBuf);
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    let dir = Scratch::new("local-source-cache");
    let work_root = dir.0.join("work");
    let task = work_root.join("w1/demo-1");
    let src = task.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("README.md"), "fixture\n").unwrap();
    git(&src, &["init", "-q"]);
    git(&src, &["add", "."]);
    git(&src, &["commit", "-qm", "fixture"]);

    // Build a real .tar.gz fixture archive and a bin directory with the tracked
    // curl-fixture script so the test needs no network and avoids ETXTBSY.
    let payload_root = dir.0.join("payload");
    let payload_dir = payload_root.join("fixture-1.0");
    std::fs::create_dir_all(&payload_dir).unwrap();
    std::fs::write(payload_dir.join("marker.txt"), "staged-ok\n").unwrap();

    let bin = dir.0.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let archive = bin.join("archive.tar.gz");
    let tar_ok = Command::new("tar")
        .args(["-czf"])
        .arg(&archive)
        .arg("-C")
        .arg(&payload_root)
        .arg("fixture-1.0")
        .status()
        .unwrap();
    assert!(tar_ok.success(), "creating fixture archive");
    let archive_bytes = std::fs::read(&archive).unwrap();
    let sha256 = hex::encode(sha2::Sha256::digest(&archive_bytes));
    let stub = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/build_cli/curl-fixture");
    symlink(&stub, bin.join("curl")).unwrap();

    // Mirror a seat's mapped home (`~/hgl-ai/work -> <work_root>`) and config.
    let seat_home = task.join("seat-home");
    std::fs::create_dir_all(seat_home.join("hgl-ai")).unwrap();
    symlink(&work_root, seat_home.join("hgl-ai/work")).unwrap();

    let cfg_path = dir.0.join("config.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "host = \"fixture\"\n\
             [hub]\n\
             url = \"nats://127.0.0.1:4222\"\n\
             token_file = {}\n\
             [paths]\n\
             work_root = \"~/hgl-ai/work\"\n\
             data_dir = \"~/.local/share/hgl-ai\"\n",
            toml::Value::String(dir.0.join("missing.token").display().to_string()),
        ),
    )
    .unwrap();

    let recipe = task.join("recipe.toml");
    std::fs::write(
        &recipe,
        format!(
            "repo = \"demo\"\n\
             [[source]]\n\
             name = \"fixture\"\n\
             url = \"https://example.invalid/fixture-1.0.tar.gz\"\n\
             sha256 = \"{sha256}\"\n\
             [[step]]\n\
             name = \"check\"\n\
             needs = [\"source:fixture\"]\n\
             run = 'grep -qx staged-ok \"$HGL_AI_SOURCE_FIXTURE/fixture-1.0/marker.txt\"'\n"
        ),
    )
    .unwrap();

    let mut path_entries = vec![bin.clone()];
    if let Some(existing) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&existing));
    }
    let test_path = std::env::join_paths(path_entries).unwrap();

    // Deny writes to `<work_root>` (while keeping `<task>` writable): POSIX read-only
    // everywhere, plus real Seatbelt EPERM on macOS when outside an enclosing sandbox.
    #[cfg(target_os = "macos")]
    let (work_root_real, task_real) = (
        work_root.canonicalize().unwrap(),
        task.canonicalize().unwrap(),
    );
    std::fs::set_permissions(&work_root, std::fs::Permissions::from_mode(0o555)).unwrap();
    let _restore = RestorePermissions(work_root.clone());

    let run_build = |with_task: bool, extra: &[&str]| {
        let mut cmd = hgl_ai();
        #[cfg(target_os = "macos")]
        if !hgl_ai_seatbelt::probe::is_confined().unwrap() {
            cmd = in_scratch(Command::new(hgl_ai_seatbelt::EXEC));
            cmd.arg("-D")
                .arg(format!("DENIED_WORK={}", work_root_real.display()))
                .arg("-D")
                .arg(format!("ALLOWED_TASK={}", task_real.display()))
                .args([
                    "-p",
                    concat!(
                        "(version 1)",
                        "(allow default)",
                        "(deny file-write* (subpath (param \"DENIED_WORK\")))",
                        "(allow file-write* (subpath (param \"ALLOWED_TASK\")))"
                    ),
                ])
                .arg(env!("CARGO_BIN_EXE_hgl-ai"));
        }
        cmd.args(["--json", "build", "run", "demo", "--recipe"])
            .arg(&recipe)
            .args(extra)
            .current_dir(&src)
            .env("HOME", &seat_home)
            .env("PATH", &test_path)
            .env("HGL_AI_CONFIG", &cfg_path)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("CARGO_HOME")
            .env_remove("HGL_AI_HUB_CREDENTIAL")
            .env_remove("HGL_AI_TURN")
            .env_remove("HGL_AI_LOG");
        if with_task {
            cmd.env("HGL_AI_TASK_DIR", &task);
        } else {
            cmd.env_remove("HGL_AI_TASK_DIR");
        }
        cmd.output().unwrap()
    };

    // First run downloads through curl-fixture and caches under <task>/builder/sources/archives.
    let first = run_build(true, &[]);
    assert!(first.status.success(), "{}", text(&first));
    let summary: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(summary["status"], "pass", "{}", text(&first));
    assert!(
        task.join("builder/sources/archives")
            .join(&sha256)
            .is_file(),
        "verified archive must be cached at <task>/builder/sources/archives/<sha256>"
    );
    assert!(
        !task.join("builder/sources/sources").exists(),
        "archive cache path must not double the sources segment"
    );
    assert!(
        !work_root.join("builder").exists(),
        "in-seat local build must not create <work_root>/builder"
    );

    // Second run with the fake curl offline still passes from the task's archive cache.
    std::fs::remove_file(&archive).unwrap();
    let second = run_build(true, &[]);
    assert!(second.status.success(), "{}", text(&second));
    let summary: serde_json::Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(summary["status"], "pass", "{}", text(&second));

    // Under Seatbelt without HGL_AI_TASK_DIR, the fallback stays inside --build-dir.
    #[cfg(target_os = "macos")]
    {
        std::fs::write(&archive, &archive_bytes).unwrap();
        let no_task_build = task.join("no-task-build");
        let no_task_logs = task.join("no-task-logs");
        let third = run_build(
            false,
            &[
                "--dir",
                src.to_str().unwrap(),
                "--build-dir",
                no_task_build.to_str().unwrap(),
                "--log-dir",
                no_task_logs.to_str().unwrap(),
            ],
        );
        assert!(third.status.success(), "{}", text(&third));
        let summary: serde_json::Value = serde_json::from_slice(&third.stdout).unwrap();
        assert_eq!(summary["status"], "pass", "{}", text(&third));
        assert!(
            no_task_build
                .join("hgl-ai-builder/sources/archives")
                .join(&sha256)
                .is_file()
        );
        assert!(!work_root.join("builder").exists());
    }
}

/// hgl-ai#1963 round 1: an offline local build after upgrading from the doubled
/// `<sources>/sources/archives` path reuses and verifies the legacy archive and
/// promotes it into `<sources>/archives` without touching the network.
#[cfg(feature = "integration-tests")]
#[test]
fn local_build_reuses_legacy_doubled_source_cache_offline() {
    use sha2::Digest as _;
    use std::os::unix::fs::symlink;

    let dir = Scratch::new("legacy-source-cache");
    let work_root = dir.0.join("work");
    let task = work_root.join("w1/demo-1");
    let src = task.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("README.md"), "fixture\n").unwrap();
    git(&src, &["init", "-q"]);
    git(&src, &["add", "."]);
    git(&src, &["commit", "-qm", "fixture"]);

    let payload_root = dir.0.join("payload");
    let payload_dir = payload_root.join("fixture-1.0");
    std::fs::create_dir_all(&payload_dir).unwrap();
    std::fs::write(payload_dir.join("marker.txt"), "legacy-ok\n").unwrap();

    // `bin/curl` has no `archive.tar.gz`, so any download attempt fails offline (exit 22).
    let bin = dir.0.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let stub = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/build_cli/curl-fixture");
    symlink(&stub, bin.join("curl")).unwrap();

    let tmp_archive = dir.0.join("fixture.tar.gz");
    let tar_ok = Command::new("tar")
        .args(["-czf"])
        .arg(&tmp_archive)
        .arg("-C")
        .arg(&payload_root)
        .arg("fixture-1.0")
        .status()
        .unwrap();
    assert!(tar_ok.success(), "creating fixture archive");
    let archive_bytes = std::fs::read(&tmp_archive).unwrap();
    let sha256 = hex::encode(sha2::Sha256::digest(&archive_bytes));

    let cfg_path = dir.0.join("config.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "host = \"fixture\"\n\
             [hub]\n\
             url = \"nats://127.0.0.1:4222\"\n\
             token_file = {}\n\
             [paths]\n\
             work_root = {}\n\
             data_dir = {}\n",
            toml::Value::String(dir.0.join("missing.token").display().to_string()),
            toml::Value::String(work_root.display().to_string()),
            toml::Value::String(dir.0.join("data").display().to_string()),
        ),
    )
    .unwrap();

    let recipe = task.join("recipe.toml");
    std::fs::write(
        &recipe,
        format!(
            "repo = \"demo\"\n\
             [[source]]\n\
             name = \"fixture\"\n\
             url = \"https://example.invalid/fixture-1.0.tar.gz\"\n\
             sha256 = \"{sha256}\"\n\
             [[step]]\n\
             name = \"check\"\n\
             needs = [\"source:fixture\"]\n\
             run = 'grep -qx legacy-ok \"$HGL_AI_SOURCE_FIXTURE/fixture-1.0/marker.txt\"'\n"
        ),
    )
    .unwrap();

    let mut path_entries = vec![bin];
    if let Some(existing) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&existing));
    }
    let test_path = std::env::join_paths(path_entries).unwrap();

    // Case 1 (all platforms): task-local legacy doubled cache works offline and promotes.
    let task_legacy = task.join("builder/sources/sources/archives");
    std::fs::create_dir_all(&task_legacy).unwrap();
    std::fs::write(task_legacy.join(&sha256), &archive_bytes).unwrap();
    let run_offline = |with_task: bool| {
        let mut cmd = hgl_ai();
        #[cfg(target_os = "macos")]
        if !hgl_ai_seatbelt::probe::is_confined().unwrap() {
            cmd = in_scratch(Command::new(hgl_ai_seatbelt::EXEC));
            cmd.args(["-p", "(version 1)(allow default)"])
                .arg(env!("CARGO_BIN_EXE_hgl-ai"));
        }
        cmd.args(["--json", "build", "run", "demo", "--recipe"])
            .arg(&recipe)
            .current_dir(&src)
            .env("PATH", &test_path)
            .env("HGL_AI_CONFIG", &cfg_path)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("CARGO_HOME")
            .env_remove("HGL_AI_HUB_CREDENTIAL")
            .env_remove("HGL_AI_TURN")
            .env_remove("HGL_AI_LOG");
        if with_task {
            cmd.env("HGL_AI_TASK_DIR", &task);
        } else {
            cmd.env_remove("HGL_AI_TASK_DIR");
        }
        cmd.output().unwrap()
    };

    let task_run = run_offline(true);
    assert!(task_run.status.success(), "{}", text(&task_run));
    let summary: serde_json::Value = serde_json::from_slice(&task_run.stdout).unwrap();
    assert_eq!(summary["status"], "pass", "{}", text(&task_run));
    assert_eq!(
        std::fs::read(task.join("builder/sources/archives").join(&sha256)).unwrap(),
        archive_bytes
    );

    // Case 2 (Linux unconfined non-task build): `<work_root>/builder/sources/sources/archives`
    // is reused offline and promoted to `<work_root>/builder/sources/archives`.
    #[cfg(target_os = "linux")]
    {
        let host_legacy = work_root.join("builder/sources/sources/archives");
        std::fs::create_dir_all(&host_legacy).unwrap();
        std::fs::write(host_legacy.join(&sha256), &archive_bytes).unwrap();
        let host_run = run_offline(false);
        assert!(host_run.status.success(), "{}", text(&host_run));
        let summary: serde_json::Value = serde_json::from_slice(&host_run.stdout).unwrap();
        assert_eq!(summary["status"], "pass", "{}", text(&host_run));
        assert_eq!(
            std::fs::read(work_root.join("builder/sources/archives").join(&sha256)).unwrap(),
            archive_bytes
        );
    }
}

#[test]
fn build_watch_wrapper_omits_a_blank_watermark() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let scratch = Scratch::new("watch-watermark");
    let data = scratch.0.join("hgl-ai");
    std::fs::create_dir(&data).unwrap();
    let bin = scratch.0.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let stub_src = manifest_dir.join("tests/build_cli/hgl-ai-stub");
    // Symlink a tracked, pre-existing stub and only `cat` into `bin`, then keep
    // `PATH` restricted to `bin`: writing a fresh `#!` stub inside a multi-threaded
    // test process lets concurrent `fork()`/`spawn()` calls inherit its write fd and
    // fail `execve` with `ETXTBSY`, causing `dash` to fall through `PATH` to a real
    // `hgl-ai`.
    symlink(&stub_src, bin.join("hgl-ai")).unwrap();
    let cat = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("cat"))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .expect("executable cat on PATH");
    symlink(&cat, bin.join("cat")).unwrap();
    let wrapper = manifest_dir.join("../../packaging/hgl-buildwatch");
    for (contents, expected) in [
        (None, "build\nwatch\n"),
        (Some(""), "build\nwatch\n"),
        (Some("\n"), "build\nwatch\n"),
        (Some(" \t\n"), "build\nwatch\n"),
        (
            Some("20261129-090948-b4dfc5\n"),
            "build\nwatch\n--after\n20261129-090948-b4dfc5\n",
        ),
    ] {
        if let Some(contents) = contents {
            std::fs::write(data.join("buildwatch.last"), contents).unwrap();
        }
        let output = Command::new(&wrapper)
            .env("HGL_TEST_DATA_DIR", &data)
            .env("PATH", &bin)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected,
            "{}",
            text(&output)
        );
    }
}

/// hgl-ai#1122, real processes and signals: `builder run --systemd-notify` signals
/// readiness; its replacement, started beside it, signals readiness too and waits for the
/// label; SIGHUP makes the first hand over and exit 0, and the replacement serves the label,
/// which stays `active`.
#[cfg(all(feature = "integration-tests", target_os = "linux"))]
#[test]
fn a_sighup_hands_the_builder_over_to_its_ready_replacement() {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};

    let Some(hub) = Hub::start("builder-handover") else {
        return;
    };
    let o = hub.run(&["init"]);
    assert!(o.status.success(), "{}", text(&o));
    let name = format!("hgl-builder-cli-ready-{}", std::process::id());
    let receiver =
        UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes()).unwrap()).unwrap();
    receiver
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let home = hub.dir.0.join("builder-home");
    std::fs::create_dir_all(&home).unwrap();
    let log = |n: &str| std::fs::read_to_string(hub.dir.0.join(n)).unwrap_or_default();
    let start = |n: &str| {
        Proc(
            hub.cmd(&["builder", "run", "--systemd-notify"])
                .env("HOME", &home)
                .env("HGL_AI_LOG", "info")
                .env("NOTIFY_SOCKET", format!("@{name}"))
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(hub.dir.0.join(n)).unwrap())
                .spawn()
                .unwrap(),
        )
    };
    let ready = |n: &str| {
        let mut m = [0; 32];
        let len = receiver
            .recv(&mut m)
            .unwrap_or_else(|e| panic!("no readiness from {n}: {e}\n{}", log(n)));
        assert_eq!(&m[..len], b"READY=1");
    };
    let until = |what: &str, n: &str, cond: &mut dyn FnMut() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !cond() {
            assert!(Instant::now() < deadline, "{what}\n{}", log(n));
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let active = || {
        let o = hub.run(&["--json", "builder", "list"]);
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|r| serde_json::from_str::<BuilderRecord>(r).ok())
            .any(|b| b.label == "lab1" && b.state == "active")
    };

    let mut outgoing = start("outgoing.log");
    ready("outgoing.log");
    until(
        "the first builder serves the label",
        "outgoing.log",
        &mut || log("outgoing.log").contains("serving the label") && active(),
    );
    let mut incoming = start("incoming.log");
    ready("incoming.log");
    until(
        "the replacement waits for the label",
        "incoming.log",
        &mut || log("incoming.log").contains("waiting for the outgoing builder"),
    );
    assert!(!log("incoming.log").contains("serving the label"));

    let hup = Command::new("kill")
        .args(["-HUP", &outgoing.0.id().to_string()])
        .status()
        .unwrap();
    assert!(hup.success());
    until("the outgoing builder exits", "outgoing.log", &mut || {
        outgoing.0.try_wait().unwrap().is_some()
    });
    let status = outgoing.0.wait().unwrap();
    assert!(status.success(), "{status:?}\n{}", log("outgoing.log"));
    until(
        "the replacement serves the label",
        "incoming.log",
        &mut || log("incoming.log").contains("serving the label"),
    );
    assert!(active(), "the label stays active");
    assert!(
        incoming.0.try_wait().unwrap().is_none(),
        "{}",
        log("incoming.log")
    );

    let term = Command::new("kill")
        .args(["-TERM", &incoming.0.id().to_string()])
        .status()
        .unwrap();
    assert!(term.success());
    until("the replacement stops", "incoming.log", &mut || {
        incoming.0.try_wait().unwrap().is_some()
    });
}

#[cfg(feature = "integration-tests")]
mod recipe_activation_and_drift {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    type RouteMap = BTreeMap<String, (u16, String, Vec<(String, String)>)>;

    struct LoopbackForge {
        routes: Arc<Mutex<RouteMap>>,
        reads: Arc<Mutex<Vec<String>>>,
        port: u16,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for LoopbackForge {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    impl LoopbackForge {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let routes = Arc::new(Mutex::new(RouteMap::new()));
            let reads = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let routes_bg = Arc::clone(&routes);
            let reads_bg = Arc::clone(&reads);
            let stop_bg = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !stop_bg.load(std::sync::atomic::Ordering::SeqCst) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    if stop_bg.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    reads_bg.lock().unwrap().push(path.to_string());
                    let authorized = req.lines().any(|line| {
                        line.split_once(':').is_some_and(|(key, value)| {
                            key.eq_ignore_ascii_case("authorization")
                                && value.trim() == "token fixture-token"
                        })
                    });
                    let (status, body, headers) = if authorized {
                        routes_bg
                            .lock()
                            .unwrap()
                            .get(path)
                            .cloned()
                            .unwrap_or_else(|| (404, "{}".into(), Vec::new()))
                    } else {
                        (403, "{}".into(), Vec::new())
                    };
                    let reason = match status {
                        200 => "OK",
                        403 => "Forbidden",
                        404 => "Not Found",
                        _ => "Internal Server Error",
                    };
                    let mut resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                        body.len()
                    );
                    for (k, v) in headers {
                        resp.push_str(&format!("{k}: {v}\r\n"));
                    }
                    resp.push_str("\r\n");
                    resp.push_str(&body);
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
            Self {
                routes,
                reads,
                port,
                stop,
                handle: Some(handle),
            }
        }

        fn set(&self, path: &str, status: u16, body: impl Into<String>) {
            self.routes
                .lock()
                .unwrap()
                .insert(path.into(), (status, body.into(), Vec::new()));
        }

        fn clear(&self) {
            self.routes.lock().unwrap().clear();
        }

        fn take_reads(&self) -> Vec<String> {
            std::mem::take(&mut *self.reads.lock().unwrap())
        }
    }

    fn base64_encode(input: &[u8]) -> String {
        const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in input.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
            let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TBL[((n >> 18) & 63) as usize] as char);
            out.push(TBL[((n >> 12) & 63) as usize] as char);
            out.push(if chunk.len() > 1 {
                TBL[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TBL[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    fn file_json(blob_sha: &str, text: &str) -> String {
        serde_json::json!({
            "type": "file",
            "encoding": "base64",
            "sha": blob_sha,
            "content": base64_encode(text.as_bytes()),
        })
        .to_string()
    }

    fn configure_forge(hub: &Hub, port: u16) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let token = hub.dir.0.join("forge.token");
        std::fs::write(&token, "fixture-token\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
        let base = format!("http://127.0.0.1:{port}/forge");
        let legacy_token = hub.dir.0.join("legacy.token");
        std::fs::write(&legacy_token, "legacy-fixture-token\n").unwrap();
        std::fs::set_permissions(&legacy_token, std::fs::Permissions::from_mode(0o600)).unwrap();
        cfg.github.repos = vec!["hgl-ai".into(), "alpha".into(), "beta".into()];
        cfg.github.owner = "legacy-owner".into();
        cfg.github.token_file = Some(legacy_token.display().to_string());
        cfg.server = Some(hgl_ai_config::Server {
            listen: "127.0.0.1".into(),
            port: cfg.hub.url.rsplit_once(':').unwrap().1.parse().unwrap(),
            store_dir: hub.dir.0.join("store").display().to_string(),
            nats_version: "2.11.0".into(),
            artifact_lock: None,
            auth: hgl_ai_config::HubAuth::Token,
            units: hgl_ai_config::Units::User,
            websocket_port: None,
        });
        cfg.save(&hub.config).unwrap();

        cfg.github.owner = "working-owner".into();
        cfg.github.clone_url = format!("{base}/{{owner}}/{{repo}}.git");
        cfg.github.legacy_presence = Default::default();
        cfg.github
            .profile_tokens
            .insert("working".into(), token.display().to_string());
        cfg.forge = Some(hgl_ai_config::Forge {
            default_profile: Some("working".into()),
            profiles: BTreeMap::from([(
                "working".into(),
                hgl_ai_config::ForgeProfile {
                    provider: hgl_ai_config::ForgeProvider::Forgejo,
                    owner: "working-owner".into(),
                    web_base: base.clone(),
                    api_base: format!("{base}/api/v1"),
                    clone_url: format!("{base}/{{owner}}/{{repo}}.git"),
                },
            )]),
            ..Default::default()
        });
        let source = hub.dir.0.join("recipe-source.toml");
        cfg.save(&source).unwrap();
        source
    }

    fn recipe_command(hub: &Hub, source: Option<&Path>, args: &[&str]) -> Output {
        let mut cmd = hub.cmd(args);
        if let Some(source) = source {
            cmd.env("HGL_AI_RECIPE_SOURCE_CONFIG", source);
        }
        let path = std::env::join_paths(
            std::iter::once(hub.dir.0.clone())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        cmd.env("PATH", path).output().unwrap()
    }

    const LEGACY_HEAD: &str = "7777777788888888999999990000000011111111";

    fn configure_legacy_gh(hub: &Hub, recipe: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = &hub.dir.0;
        let gh = dir.join("gh");
        std::fs::write(
            dir.join("legacy-head"),
            format!(r#"{{"object":{{"sha":"{LEGACY_HEAD}"}}}}"#),
        )
        .unwrap();
        std::fs::write(dir.join("legacy-file"), file_json(&"b".repeat(40), recipe)).unwrap();
        std::fs::write(
            &gh,
            r#"#!/bin/sh
dir=$(dirname "$0")
case "$*" in
  *repos/legacy-owner/hgl-ai/git/ref/heads/main*) reply=legacy-head ;;
  *repos/legacy-owner/hgl-ai/contents/recipes/beta.toml*) reply=legacy-file ;;
  auth*) exit 0 ;;
  *) exit 1 ;;
esac
printf '%s\n' "$reply" >> "$dir/legacy-reads"
case " $* " in *" --include "*) printf 'HTTP/1.1 200 OK\r\n\r\n' ;; esac
cat "$dir/$reply"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn assert_doctor_recipe(
        run: &impl Fn(&[&str]) -> Output,
        level: &str,
        detail: &serde_json::Value,
    ) {
        let o = run(&["--json", "doctor"]);
        let checks: Vec<serde_json::Value> =
            serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {}", text(&o)));
        let recipe = checks
            .iter()
            .find(|row| row["name"] == "recipe beta")
            .unwrap_or_else(|| panic!("no beta recipe row: {}", text(&o)));
        assert_eq!(recipe["level"], level);
        assert_eq!(&recipe["detail"], detail);
    }

    #[test]
    fn build_recipe_check_and_activate_cli_and_json() {
        let Some(hub) = Hub::start("recipe-check-activate") else {
            return;
        };
        let o = hub.run(&["init"]);
        assert!(o.status.success(), "{}", text(&o));
        let forge = LoopbackForge::start();
        let source = configure_forge(&hub, forge.port);
        let run = |args: &[&str]| recipe_command(&hub, Some(&source), args);

        let alpha_v1 = "repo = \"alpha\"\n[[step]]\nname = \"test\"\nrun = \"true\"\n";
        let beta_v1 = "repo = \"beta\"\n[[step]]\nname = \"test\"\nrun = \"true\"\n";
        let beta_v2 = "repo = \"beta\"\n[[step]]\nname = \"test\"\nrun = \"echo v2\"\nparallel_safe = true\nneeds = [\"tool:nats-server\"]\n";
        let alpha_override = "repo = \"alpha\"\n[[step]]\nname = \"override\"\nrun = \"true\"\n";

        let alpha_file = hub.dir.0.join("alpha.toml");
        let beta_file = hub.dir.0.join("beta.toml");
        std::fs::write(&alpha_file, alpha_override).unwrap();
        std::fs::write(&beta_file, beta_v1).unwrap();
        let o = hub.run(&["build", "recipe", "import", alpha_file.to_str().unwrap()]);
        assert!(o.status.success(), "{}", text(&o));
        let o = hub.run(&["build", "recipe", "import", beta_file.to_str().unwrap()]);
        assert!(o.status.success(), "{}", text(&o));
        // With no source configuration the check reads through its own config. A host's
        // default recipe source (#1802) takes precedence, so only a host without one
        // can show that; the unit tests cover the default's selection.
        let legacy_reads = hub.dir.0.join("legacy-reads");
        if !Path::new("/etc/hgl-ai/recipe-source.toml").exists() {
            configure_legacy_gh(&hub, beta_v1);
            let o = recipe_command(&hub, None, &["--json", "build", "recipe", "check", "beta"]);
            assert!(o.status.success(), "{}", text(&o));
            let parsed: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
            assert_eq!(parsed["recipes"][0]["sources"][0]["head"], LEGACY_HEAD);
            std::fs::remove_file(&legacy_reads).unwrap();
        }

        let parent_sha = "1".repeat(40);
        let merge_sha = "2222222233333333444444445555555566666666";
        let unchanged_sha = "3333333344444444555555556666666677777777";
        let blob_a = "a".repeat(40);
        let blob_b1 = "b".repeat(40);
        let blob_b2 = "c".repeat(40);

        // Initial main matches active recipes (alpha matches override on main too for clean check).
        forge.set(
            "/forge/api/v1/repos/working-owner/hgl-ai/branches/main",
            200,
            format!(r#"{{"name":"main","commit":{{"id":"{parent_sha}"}}}}"#),
        );
        forge.set(
            &format!(
                "/forge/api/v1/repos/working-owner/hgl-ai/contents/recipes/alpha.toml?ref={parent_sha}"
            ),
            200,
            file_json(&blob_a, alpha_override),
        );
        forge.set(
            &format!(
                "/forge/api/v1/repos/working-owner/hgl-ai/contents/recipes/beta.toml?ref={parent_sha}"
            ),
            200,
            file_json(&blob_b1, beta_v1),
        );

        let o = run(&["--json", "build", "recipe", "check"]);
        assert!(o.status.success(), "{}", text(&o));
        let parsed: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["recipes"][0]["sources"][0]["head"], parent_sha);
        let beta = &parsed["recipes"][1];
        assert_eq!(beta["repo"], "beta");
        assert_eq!(beta["status"], "match");
        assert_eq!(beta["sources"][0]["head"], parent_sha);
        assert!(
            beta["detail"]
                .as_str()
                .unwrap()
                .contains("Forgejo profile \"working\"")
        );
        assert_doctor_recipe(&run, "ok", &beta["detail"]);

        // Now hgl-ai main moves to merge_sha where beta changed to beta_v2, alpha unchanged.
        forge.set(
            "/forge/api/v1/repos/working-owner/hgl-ai/branches/main",
            200,
            format!(r#"{{"name":"main","commit":{{"id":"{merge_sha}"}}}}"#),
        );
        let beta_main_sha = "9".repeat(40);
        forge.set(
            "/forge/api/v1/repos/working-owner/beta/branches/main",
            200,
            format!(r#"{{"name":"main","commit":{{"id":"{beta_main_sha}"}}}}"#),
        );
        forge.set(
            &format!("/forge/api/v1/repos/working-owner/hgl-ai/git/commits/{merge_sha}?stat=false&verification=false&files=false"),
            200,
            format!(r#"{{"sha":"{merge_sha}","parents":[{{"sha":"{parent_sha}"}}]}}"#),
        );
        forge.set(
            &format!(
                "/forge/api/v1/repos/working-owner/hgl-ai/contents/recipes/alpha.toml?ref={merge_sha}"
            ),
            200,
            file_json(&blob_a, alpha_v1),
        );
        forge.set(
            &format!(
                "/forge/api/v1/repos/working-owner/hgl-ai/contents/recipes/alpha.toml?ref={parent_sha}"
            ),
            200,
            file_json(&blob_a, alpha_v1),
        );
        forge.set(
            &format!("/forge/api/v1/repos/working-owner/hgl-ai/contents/recipes/beta.toml?ref={merge_sha}"),
            200,
            file_json(&blob_b2, beta_v2),
        );

        let o = run(&["build", "recipe", "check", "beta"]);
        assert_eq!(o.status.code(), Some(1), "{}", text(&o));
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(out.contains("recipe.beta"), "{out}");
        assert!(out.contains("hgl-ai main (22222222)"), "{out}");

        let o = run(&["--json", "build", "recipe", "check", "beta"]);
        assert_eq!(o.status.code(), Some(1), "{}", text(&o));
        let parsed: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["recipes"][0]["status"], "different");
        assert_eq!(parsed["recipes"][0]["sources"][0]["head"], merge_sha);
        assert_doctor_recipe(&run, "fail", &parsed["recipes"][0]["detail"]);

        // The CLI refuses before activation, then its explicit override imports only beta
        // and leaves the alpha override untouched.
        let (runtime, bus) = hub.connection();
        let record: BuilderRecord = serde_json::from_value(serde_json::json!({
            "label": "linux-a",
            "inbox": "builder-linux-a",
            "platform": "linux",
            "executor": "local",
            "reachable": true,
            "state": "active",
            "slots": 1,
            "busy": 0,
            "toolchains": {"git": "fixture version"},
            "missing_toolchains": ["nats-server"],
            "updated_at": hgl_ai_proto::utc_now_stamp()
        }))
        .unwrap();
        runtime.block_on(bus.builder_put(&record)).unwrap();
        let refused = run(&[
            "build",
            "recipe",
            "activate",
            "hgl-ai",
            merge_sha,
            "--allow-old-readers",
        ]);
        assert!(!refused.status.success(), "{}", text(&refused));
        assert!(String::from_utf8_lossy(&refused.stderr).contains("tool:nats-server"));
        assert_eq!(
            runtime
                .block_on(bus.build_get("recipe.beta"))
                .unwrap()
                .unwrap()
                .value,
            beta_v1.as_bytes()
        );

        let o = run(&[
            "build",
            "recipe",
            "activate",
            "hgl-ai",
            merge_sha,
            "--allow-missing",
            "--allow-old-readers",
        ]);
        assert!(o.status.success(), "{}", text(&o));
        let act_out = String::from_utf8_lossy(&o.stdout);
        assert!(act_out.contains("recipe.beta revision "), "{act_out}");
        assert!(act_out.contains("22222222"), "{act_out}");
        assert!(!act_out.contains("recipe.alpha"), "{act_out}");
        assert!(String::from_utf8_lossy(&o.stderr).contains("activated with --allow-missing"));
        assert!(String::from_utf8_lossy(&o.stderr).contains("activated with --allow-old-readers"));

        // Beta now matches on main; alpha still holds its override.
        let o = run(&["build", "recipe", "check", "beta"]);
        assert!(o.status.success(), "{}", text(&o));
        let o = hub.run(&["build", "recipe", "show", "alpha"]);
        assert!(o.status.success(), "{}", text(&o));
        assert_eq!(String::from_utf8_lossy(&o.stdout), alpha_override);
        let o = hub.run(&["build", "recipe", "show", "beta"]);
        assert!(o.status.success(), "{}", text(&o));
        assert_eq!(String::from_utf8_lossy(&o.stdout), beta_v2);
        let history = |repo| {
            let o = hub.run(&["build", "recipe", "history", repo]);
            assert!(o.status.success(), "{}", text(&o));
            String::from_utf8(o.stdout).unwrap()
        };
        let repos = ["hgl-ai", "alpha", "beta"];
        let after_import = repos.map(history);
        assert!(after_import[0].is_empty());
        assert_eq!(after_import[1].lines().count(), 1);
        assert_eq!(after_import[2].lines().count(), 2);

        // Unchanged merge reports unchanged.
        forge.set(
            &format!("/forge/api/v1/repos/working-owner/hgl-ai/git/commits/{unchanged_sha}?stat=false&verification=false&files=false"),
            200,
            format!(r#"{{"sha":"{unchanged_sha}","parents":[{{"sha":"{merge_sha}"}}]}}"#),
        );
        forge.set(
            &format!(
                "/forge/api/v1/repos/working-owner/hgl-ai/contents/recipes/alpha.toml?ref={unchanged_sha}"
            ),
            200,
            file_json(&blob_a, alpha_v1),
        );
        forge.set(
            &format!(
                "/forge/api/v1/repos/working-owner/hgl-ai/contents/recipes/beta.toml?ref={unchanged_sha}"
            ),
            200,
            file_json(&blob_b2, beta_v2),
        );
        let o = run(&["build", "recipe", "activate", "hgl-ai", unchanged_sha]);
        assert!(o.status.success(), "{}", text(&o));
        assert!(
            String::from_utf8_lossy(&o.stdout).starts_with("unchanged"),
            "{}",
            text(&o)
        );
        assert_eq!(repos.map(history), after_import);

        // An unknown commit returns the same contents 404s as a missing file.
        // Activation must stop on the unknown commit before reading any recipes.
        forge.take_reads();
        let unknown = "8".repeat(40);
        let o = run(&["build", "recipe", "activate", "hgl-ai", &unknown]);
        assert_eq!(o.status.code(), Some(1), "{}", text(&o));
        assert!(o.stdout.is_empty(), "{}", text(&o));
        let err = String::from_utf8_lossy(&o.stderr);
        for part in [unknown.as_str(), "working-owner/hgl-ai", "commit not found"] {
            assert!(err.contains(part), "{err}");
        }
        assert_eq!(
            forge.take_reads(),
            [format!(
                "/forge/api/v1/repos/working-owner/hgl-ai/git/commits/{unknown}?stat=false&verification=false&files=false"
            )]
        );
        assert_eq!(repos.map(history), after_import);
        assert!(!legacy_reads.exists(), "recipe commands read legacy GitHub");

        // Unreadable forge never leaks reply body.
        forge.clear();
        forge.set(
            "/forge/api/v1/repos/working-owner/hgl-ai/branches/main",
            500,
            "secret-in-forge-body",
        );
        let o = run(&["build", "recipe", "check", "beta"]);
        assert_eq!(o.status.code(), Some(1), "{}", text(&o));
        assert!(!text(&o).contains("secret-in-forge-body"), "{}", text(&o));
    }

    #[test]
    fn build_run_emits_stderr_drift_warning_and_fails_open_when_forge_unreachable() {
        let Some(hub) = Hub::start("build-run-drift") else {
            return;
        };
        let o = hub.run(&["init"]);
        assert!(o.status.success(), "{}", text(&o));

        let src = hub.dir.0.join("beta-src");
        std::fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-b", "main"]);
        std::fs::write(src.join("README.md"), "hi\n").unwrap();
        git(&src, &["add", "README.md"]);
        git(&src, &["commit", "-m", "init"]);

        let active_recipe = "repo = \"beta\"\n[[step]]\nname = \"ok\"\nrun = \"true\"\n";
        let main_recipe = "repo = \"beta\"\n[[step]]\nname = \"ok\"\nrun = \"echo drifted\"\n";
        let recipe_file = hub.dir.0.join("beta.toml");
        std::fs::write(&recipe_file, active_recipe).unwrap();
        let o = hub.run(&["build", "recipe", "import", recipe_file.to_str().unwrap()]);
        assert!(o.status.success(), "{}", text(&o));

        let forge = LoopbackForge::start();
        let source = configure_forge(&hub, forge.port);
        let run = |args: &[&str]| recipe_command(&hub, Some(&source), args);
        let main_sha = "4444444455555555666666667777777788888888";
        forge.set(
            "/forge/api/v1/repos/working-owner/hgl-ai/branches/main",
            200,
            format!(r#"{{"name":"main","commit":{{"id":"{main_sha}"}}}}"#),
        );
        let beta_main_sha = "9".repeat(40);
        forge.set(
            "/forge/api/v1/repos/working-owner/beta/branches/main",
            200,
            format!(r#"{{"name":"main","commit":{{"id":"{beta_main_sha}"}}}}"#),
        );
        forge.set(
            &format!(
                "/forge/api/v1/repos/working-owner/hgl-ai/contents/recipes/beta.toml?ref={main_sha}"
            ),
            200,
            file_json(&"d".repeat(40), main_recipe),
        );

        let o = run(&[
            "--json",
            "build",
            "run",
            "beta",
            "--dir",
            src.to_str().unwrap(),
        ]);
        assert!(o.status.success(), "{}", text(&o));
        let summary: serde_json::Value = serde_json::from_slice(&o.stdout)
            .unwrap_or_else(|e| panic!("json stdout polluted ({e}): {}", text(&o)));
        assert_eq!(summary["status"], "pass");
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(
            stderr.contains("recipe.beta")
                && stderr.contains("differs")
                && stderr.contains("hgl-ai main (44444444)"),
            "expected drift warning on stderr: {}",
            text(&o)
        );

        // Fail-open when forge is unreachable: build still passes cleanly.
        drop(forge);
        let o = run(&[
            "--json",
            "build",
            "run",
            "beta",
            "--dir",
            src.to_str().unwrap(),
        ]);
        assert!(o.status.success(), "{}", text(&o));
        let summary: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(summary["status"], "pass");
        assert!(
            !String::from_utf8_lossy(&o.stderr).contains("differs"),
            "{}",
            text(&o)
        );
    }
}

/// hgl-ai#1445: the binary's internal entry points answer before its command line is
/// parsed: the remote helper a proxy stages on a POSIX remote, and doctor's Podman probe,
/// which prints nothing and refuses unknown arguments.
#[cfg(feature = "integration-tests")]
#[test]
fn internal_entry_points_answer_before_the_command_line() {
    let bin = env!("CARGO_BIN_EXE_hgl-ai");
    let out = Command::new(bin)
        .args(["__remote-helper", "probe"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        hgl_ai_build::exec::remote_helper::probe_line(std::env::consts::OS, std::env::consts::ARCH)
    );
    let out = Command::new(bin)
        .args(["__podman-probe", "bogus"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");
}
