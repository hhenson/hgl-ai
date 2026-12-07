//! The ssh executor and the proxy builder against a fake `ssh` (`tests/support/fake-ssh`)
//! that runs each remote command on this host, standing in for the remote: checkout,
//! steps, streaming, the time limit's kill, cleanup, a dropped connection and its
//! reconnect, an unreachable remote holding its jobs, and shutdown. The remote shell here
//! is POSIX `sh`; that PowerShell runs the Windows scripts as intended is checked only
//! against a real Windows host. Integration tier only (hgl-ai#305, hgl-ai#940): the
//! service tests need `nats-server` on `PATH`, and a missing one fails them.

#![cfg(feature = "integration-tests")]

#[path = "support/short.rs"]
mod short;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hgl_ai_build::driver::{self, Meta, Options};
use hgl_ai_build::exec::ssh::{Conn, Dialect, Ssh};
use hgl_ai_build::exec::{Cancel, Checkout, Executor, Prep, StepSpec};
use hgl_ai_build::recipe::Recipe;
use hgl_ai_build::service::{self, Settings};
use hgl_ai_build::store;
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{BUILD_VERSION, BuildJob, BuildStatus, Platform, reply_seat};
use hgl_ai_proto::{Kind, Note, Seat};

fn fake_ssh() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/fake-ssh")
}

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
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// A scratch tree: the origin repository, the remote's state and work directory, and the
/// proxy's directories. Short paths, for the control socket.
struct World {
    _tmp: tempfile::TempDir,
    _socket_tmp: tempfile::TempDir,
    socket_path: PathBuf,
    root: PathBuf,
    origin: String,
    head: String,
    state: PathBuf,
    remote: PathBuf,
}

impl World {
    fn new() -> World {
        let tmp = tempfile::Builder::new().prefix("hb").tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        // The URL's last segment is the repository's name, as a builder's clone URL is
        // (hgl-ai#887).
        let bare = root.join("demo.git");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--quiet", "--bare", "-b", "main"]);
        let seed = root.join("seed");
        git(&root, &["clone", "--quiet", bare.to_str().unwrap(), "seed"]);
        git(&seed, &["checkout", "--quiet", "-b", "main"]);
        std::fs::write(seed.join("main.c"), "int main(void) { return 0; }\n").unwrap();
        git(&seed, &["add", "main.c"]);
        git(&seed, &["commit", "--quiet", "-m", "initial"]);
        git(&seed, &["push", "--quiet", "origin", "main"]);
        let head = git(&seed, &["rev-parse", "HEAD"]);
        let state = root.join("winbox");
        let remote = root.join("remote");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&remote).unwrap();
        let (socket_tmp, socket_path) = short::tempdir();
        World {
            origin: bare.display().to_string(),
            _tmp: tmp,
            _socket_tmp: socket_tmp,
            socket_path,
            root,
            head,
            state,
            remote,
        }
    }

    fn conn(&self) -> Option<Arc<Conn>> {
        if !short::fits(&self.socket_path, "win1") {
            let conn = Conn::direct(
                "win1",
                self.state.to_str().unwrap(),
                fake_ssh(),
                &self.socket_path,
                Dialect::Posix,
            )
            .unwrap();
            assert!(conn.opts().iter().any(|o| o == "ControlPath=none"));
            return None;
        }
        Some(
            Conn::new(
                "win1",
                self.state.to_str().unwrap(),
                fake_ssh(),
                &self.socket_path,
                Dialect::Posix,
            )
            .unwrap(),
        )
    }

    fn checkout(&self, id: &str) -> Checkout {
        Checkout {
            train_base: Vec::new(),
            id: id.into(),
            repo: "demo".into(),
            url: self.origin.clone(),
            head: self.head.clone(),
            base: None,
            issue: 0,
            shell: false,
            slot: None,
            worktree: None,
        }
    }

    fn down(&self, down: bool) {
        let p = self.state.join("down");
        if down {
            std::fs::write(p, "").unwrap();
        } else {
            let _ = std::fs::remove_file(p);
        }
    }

    fn jobs(&self) -> Vec<String> {
        std::fs::read_dir(self.remote.join("jobs"))
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

fn step(name: &str, script: &str, time: Duration) -> StepSpec {
    StepSpec {
        cargo: None,
        name: name.into(),
        script: script.into(),
        cwd: ".".into(),
        env: vec![("GREETING".into(), "it's here".into())],
        mem_bytes: 1 << 30,
        time,
        address_limit: true,
    }
}

#[test]
fn ssh_executor_checks_out_runs_streams_kills_and_cleans_up() {
    let w = World::new();
    let Some(conn) = w.conn() else { return };
    conn.connect().unwrap();
    assert!(
        w.state.join("master").is_file(),
        "the proxy owns a master connection"
    );
    let ex = Ssh::new(
        Platform::Windows,
        Dialect::Posix,
        w.remote.to_str().unwrap(),
        BTreeMap::new(),
        conn.clone(),
    );

    let ws = ex.prepare(&w.checkout("20261127-083000-aaaaaa")).unwrap();
    assert_eq!(
        std::fs::read_to_string(format!("{}/main.c", ws.src)).unwrap(),
        "int main(void) { return 0; }\n"
    );
    assert!(
        std::fs::read_to_string(w.state.join("log"))
            .unwrap()
            .contains("git -C"),
        "git ran on the remote"
    );

    let logs = w.root.join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    // Streaming: stdout and stderr together, the pid line kept out, the environment set.
    let log = logs.join("out.log");
    let r = ex.run_step(
        &ws,
        &step(
            "out",
            "echo \"$GREETING\"; echo oops >&2; test -n \"$TEMP\"; exit 3",
            Duration::from_secs(30),
        ),
        &log,
        &Cancel::default(),
    );
    assert_eq!(
        (r.exit, r.limit, r.unreachable),
        (Some(3), None, false),
        "{r:?}"
    );
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(
        text.contains("it's here\n") && text.contains("oops\n"),
        "{text}"
    );
    assert!(!text.contains("hgl-ai-pid"), "{text}");
    assert_eq!(r.cap, None, "no memory cap on a remote");

    // The time limit kills the remote tree.
    let pidfile = w.root.join("sleep.pid");
    let script = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
    let t0 = Instant::now();
    let r = ex.run_step(
        &ws,
        &step("slow", &script, Duration::from_secs(1)),
        &logs.join("slow.log"),
        &Cancel::default(),
    );
    assert_eq!(r.limit, Some("time"), "{r:?}");
    assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
    let pid = std::fs::read_to_string(&pidfile).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while alive(&pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!alive(&pid), "the remote child is gone");

    // A stop before the remote's pid has arrived still kills the remote tree.
    let (shell_pid, sleep_pid) = (
        w.root.join("early-shell.pid"),
        w.root.join("early-sleep.pid"),
    );
    let script = format!(
        "echo $$ > {}; sleep 30 & echo $! > {}; wait",
        shell_pid.display(),
        sleep_pid.display()
    );
    let t0 = Instant::now();
    let r = ex.run_step(
        &ws,
        &step("early", &script, Duration::ZERO),
        &logs.join("early.log"),
        &Cancel::default(),
    );
    assert_eq!(r.limit, Some("time"), "{r:?}");
    assert!(
        t0.elapsed() < Duration::from_secs(8),
        "killed, not left to the grace: {:?}",
        t0.elapsed()
    );
    std::thread::sleep(Duration::from_millis(500));
    for f in [&shell_pid, &sleep_pid] {
        if let Ok(pid) = std::fs::read_to_string(f) {
            assert!(!alive(&pid), "{} is still running", f.display());
        }
    }

    // Cancel does the same.
    let cancel = Cancel::default();
    let c2 = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        c2.cancel();
    });
    let r = ex.run_step(
        &ws,
        &step("stop", "sleep 30", Duration::from_secs(60)),
        &logs.join("stop.log"),
        &cancel,
    );
    assert!(r.stopped, "{r:?}");

    // Artifacts come back to the proxy.
    let env = vec![("HGL_AI_BUILD_DIR".to_string(), ws.build.clone())];
    let mut s = step(
        "report",
        &format!(
            "echo '<testsuite><testcase name=\"a\"/></testsuite>' > {}/r.xml",
            ws.build
        ),
        Duration::from_secs(30),
    );
    s.env = env.clone();
    assert_eq!(
        ex.run_step(&ws, &s, &logs.join("report.log"), &Cancel::default())
            .exit,
        Some(0)
    );
    let got = ex.collect(
        &ws,
        ".",
        &["$HGL_AI_BUILD_DIR/*.xml".to_string()],
        &env,
        &logs.join("artifacts"),
        &Cancel::default(),
    );
    assert_eq!(got.len(), 1);
    assert!(
        std::fs::read_to_string(&got[0])
            .unwrap()
            .contains("<testcase")
    );
    // An artifact over the budget is skipped, never read whole.
    std::fs::write(format!("{}/big.bin", ws.build), vec![b'x'; 5000]).unwrap();
    std::fs::write(format!("{}/small.bin", ws.build), vec![b'y'; 100]).unwrap();
    let small = Ssh::new(
        Platform::Windows,
        Dialect::Posix,
        w.remote.to_str().unwrap(),
        BTreeMap::new(),
        conn.clone(),
    )
    .with_artifact_limit(1000);
    let got = small.collect(
        &ws,
        ".",
        &["$HGL_AI_BUILD_DIR/*.bin".to_string()],
        &env,
        &logs.join("bins"),
        &Cancel::default(),
    );
    assert_eq!(got, [logs.join("bins/small.bin")]);
    assert!(!logs.join("bins/big.bin").exists());

    // Probes and needs.
    let p = ex.probe(&["git".into(), "no-such-tool".into()]).unwrap();
    assert!(p.toolchains["git"].starts_with("git version"), "{p:?}");
    assert!(!p.toolchains.contains_key("no-such-tool"));
    assert!(p.free_gb.is_some());
    assert!(ex.has_tool("git").unwrap());

    // Cleanup removes the job directory and the worktree.
    ex.cleanup(&ws).unwrap();
    assert!(w.jobs().is_empty(), "{:?}", w.jobs());
    let wt = git(&w.remote.join("clones/demo"), &["worktree", "list"]);
    assert_eq!(wt.lines().count(), 1, "{wt}");

    // A head the origin lacks is not run.
    let mut c = w.checkout("20261127-083000-bbbbbb");
    c.head = "0123456789abcdef0123456789abcdef01234567".into();
    assert!(matches!(ex.prepare(&c), Err(Prep::NotRun(r)) if r.contains("not on origin")));

    // The whole driver, parsing on the proxy's side.
    let ws = ex.prepare(&w.checkout("20261127-083000-cccccc")).unwrap();
    let recipe = Recipe::parse(
        "repo = \"demo\"\n[[step]]\nname = \"ok\"\nrun = \"test -f main.c\"\n[[step]]\nname = \"cc\"\nrun = \"echo 'main.c:1:5: error: expected ; before }' >&2; exit 1\"\nparser = \"gcc\"\n",
    )
    .unwrap();
    let meta = Meta {
        id: "20261127-083000-cccccc".into(),
        repo: "demo".into(),
        head: Some(w.head.clone()),
        host: "win1".into(),
        proxy: Some("lab1".into()),
        ..Meta::default()
    };
    let opts = Options {
        env: driver::build_env(&meta.id, &ws),
        log_dir: logs.join(&meta.id),
        ..Options::default()
    };
    let d = driver::drive(
        &ex,
        &ws,
        &recipe,
        &meta,
        &opts,
        &Cancel::default(),
        &mut |_| {},
    );
    ex.cleanup(&ws).unwrap();
    let s = d.summary;
    assert_eq!(s.status, BuildStatus::Fail);
    assert_eq!(
        (s.executor.as_str(), s.platform),
        ("ssh", Platform::Windows)
    );
    assert_eq!(s.errors[0].message, "expected ; before }");
    assert_eq!(s.errors[0].line, Some(1));

    conn.close();
    assert!(!w.state.join("master").exists(), "the master is closed");
}

#[test]
fn a_drop_during_a_step_is_not_a_build_failure() {
    let w = World::new();
    let Some(conn) = w.conn() else { return };
    conn.connect().unwrap();
    let ex = Ssh::new(
        Platform::Windows,
        Dialect::Posix,
        w.remote.to_str().unwrap(),
        BTreeMap::new(),
        conn.clone(),
    );
    let ws = ex.prepare(&w.checkout("20261127-083000-dddddd")).unwrap();
    let pidfile = w.root.join("orphan.pid");
    let state = w.state.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(700));
        std::fs::write(state.join("down"), "").unwrap();
    });
    let script = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
    let r = ex.run_step(
        &ws,
        &step("long", &script, Duration::from_secs(60)),
        &w.root.join("long.log"),
        &Cancel::default(),
    );
    assert!(r.unreachable, "{r:?}");
    assert!(!conn.is_reachable());
    assert!(ex.cleanup(&ws).is_err(), "cleanup waits for the remote");
    let orphan = std::fs::read_to_string(&pidfile).unwrap();
    assert!(alive(&orphan), "the remote went on without us");
    w.down(false);
    conn.connect().unwrap();
    ex.cleanup(&ws).unwrap();
    assert!(!alive(&orphan), "the orphaned tree is killed on reconnect");
    assert!(w.jobs().is_empty());
    conn.close();
}

/// hgl-ai#1181: a slot's cleanup removes `build` and `tmp` without following a link
/// nested inside one (Windows PowerShell 5.1's `Remove-Item -Recurse -Force` deleted
/// through a junction). The rig's remote shell is POSIX, so a symlink stands in for the
/// junction; the PowerShell script itself is checked in the unit tests.
#[test]
fn cleanup_keeps_the_target_of_a_link_nested_in_a_slot() {
    let w = World::new();
    let Some(conn) = w.conn() else { return };
    conn.connect().unwrap();
    let ex = Ssh::new(
        Platform::Windows,
        Dialect::Posix,
        w.remote.to_str().unwrap(),
        BTreeMap::new(),
        conn.clone(),
    );
    let slot = w.remote.join("cargo-cache/windows/cache-test-1");
    std::fs::create_dir_all(&slot).unwrap();
    let mut c = w.checkout("20261127-083000-eeeeee");
    c.slot = Some(slot.display().to_string());
    let ws = ex.prepare(&c).unwrap();

    // What a step can leave behind: links below `build/` and `tmp/`, at a depth the
    // top-level check of hgl-ai#1160 never saw.
    let victim = w.root.join("victim");
    std::fs::create_dir_all(victim.join("deep")).unwrap();
    std::fs::write(victim.join("deep/keep.txt"), "mine\n").unwrap();
    std::fs::create_dir_all(Path::new(&ws.build).join("sub")).unwrap();
    std::os::unix::fs::symlink(&victim, Path::new(&ws.build).join("sub/link")).unwrap();
    std::fs::create_dir_all(Path::new(&ws.tmp).join("a/b")).unwrap();
    std::os::unix::fs::symlink(&victim, Path::new(&ws.tmp).join("a/b/link")).unwrap();

    ex.cleanup(&ws).unwrap();

    assert_eq!(
        std::fs::read_to_string(victim.join("deep/keep.txt")).unwrap(),
        "mine\n",
        "the link's target is untouched"
    );
    assert!(
        !Path::new(&ws.build).exists(),
        "the slot's build is removed"
    );
    assert!(!Path::new(&ws.tmp).exists(), "the slot's tmp is removed");
    assert!(
        Path::new(&ws.src).join("main.c").is_file(),
        "the slot's checkout is kept"
    );
    conn.close();
}

/// A live JetStream hub and the token it accepts (hgl-ai-test-hub, hgl-ai#935).
struct Nats(hgl_ai_test_hub::TestHub, String);

impl Nats {
    fn url(&self) -> &str {
        self.0.url()
    }

    fn token(&self) -> &str {
        &self.1
    }
}

fn nats() -> Nats {
    let token = format!("proxy{}", std::process::id());
    let hub = hgl_ai_test_hub::HubOptions::flags()
        .auth_token(&token)
        .require(true)
        .try_start()
        .expect("nats-server is required on PATH in the integration tier");
    Nats(hub, token)
}

async fn until<F: std::future::Future<Output = bool>>(
    what: &str,
    secs: u64,
    mut f: impl FnMut() -> F,
) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !f().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn receipt(
    bus: &Bus,
    reply: &Seat,
    id: &str,
    world: &World,
    wait: Duration,
    svc: &mut tokio::task::JoinHandle<Result<(), service::ServiceError>>,
) -> Note {
    let failure = tokio::select! {
        result = svc => panic!("builder stopped while waiting for receipt to {reply}: {result:?}"),
        result = tokio::time::timeout(wait + Duration::from_secs(10), bus.reply_wait(reply, wait)) => {
            match result {
                Ok(Ok(Some(note))) => return note,
                Ok(Ok(None)) => format!("timed out waiting for receipt to {reply}"),
                Ok(Err(err)) => format!("reading receipt to {reply} failed: {err}"),
                Err(_) => format!("timed out waiting for receipt request to {reply}"),
            }
        }
    };
    let log = std::fs::read_to_string(world.state.join("log")).unwrap_or_default();
    let tail: Vec<&str> = log.lines().rev().take(15).collect();
    let (run, worker, builders) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(10), store::run_get(bus, id)),
        tokio::time::timeout(Duration::from_secs(10), bus.state_get("builder.win1")),
        tokio::time::timeout(Duration::from_secs(10), bus.builders())
    );
    panic!(
        "{failure}; run {run:?}\nworker state {worker:?}\nbuilders {builders:?}\nremote log tail: {tail:#?}"
    );
}

fn job(id: &str, head: &str) -> (Note, Seat) {
    let reply = reply_seat(id).unwrap();
    let j = BuildJob {
        train_base: Vec::new(),
        v: BUILD_VERSION,
        id: id.into(),
        repo: "demo".into(),
        head: head.into(),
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
        reply_to: reply.clone(),
        notify: None,
        requester: "w1".into(),
    };
    let mut n = Note::new(
        Seat::new("w1").unwrap(),
        Seat::new("builder-win1").unwrap(),
        Kind::Build,
        serde_json::to_string(&j).unwrap(),
    );
    n.repo = Some("demo".into());
    n.head = Some(head.into());
    (n, reply)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proxy_builder_holds_jobs_while_unreachable_retries_a_drop_and_cleans_up_at_shutdown() {
    let n = nats();
    let bus = Arc::new(
        Bus::connect_url(n.url(), Some(n.token().to_string()))
            .await
            .unwrap(),
    );
    bus.provision().await.unwrap();
    let w = World::new();
    if w.conn().is_none() {
        return;
    }
    let recipe = r#"
repo = "demo"
[[step]]
name = "build"
run = 'test -f main.c && mkdir -p "$CARGO_BUILD_BUILD_DIR" && echo warm > "$CARGO_BUILD_BUILD_DIR/marker"'
time = "2m"
"#;
    store::recipe_put(&bus, recipe, None).await.unwrap();

    let mut cfg = hgl_ai_config::Config::new("lab1");
    cfg.paths.work_root = w.root.join("work").display().to_string();
    cfg.paths.data_dir = w.root.join("data").display().to_string();
    cfg.builder.local = false;
    cfg.builder.remote.push(
        toml::from_str(&format!(
            "platform = \"windows\"\nssh = \"{}\"\nwork_dir = \"{}\"\nshell = \"sh\"\nlabel = \"win1\"\n",
            w.state.display(),
            w.remote.display()
        ))
        .unwrap(),
    );
    cfg.validate().unwrap();
    let lanes = service::lanes_with(&cfg, fake_ssh(), |label, alias, program, _, dialect| {
        Conn::new(label, alias, program, &w.socket_path, dialect)
    })
    .unwrap();
    let origin = w.origin.clone();
    let settings = Settings {
        clone_url: Arc::new(move |_| origin.clone()),
        toolchains: vec!["git".into()],
        heartbeat: Duration::from_secs(2),
        verdict_write_denial: None,
        pr_ended: None,
        wait_for_outgoing: false,
        handover_timeout: None,
    };
    // A leftover job directory and an old proxy's cache slot, removed by the startup
    // cleanup (one that cannot be removed: `leftovers_that_cannot_be_removed_hold_no_job`).
    let jobs = w.remote.join("jobs");
    std::fs::create_dir_all(jobs.join("20261126-000000-000000/src")).unwrap();
    let cache = w.remote.join("cargo-cache/windows");
    let orphan = cache.join("cache-old-label.windows-20261126-000000-aaaaaa");
    std::fs::create_dir_all(&orphan).unwrap();
    // Unreachable from the start.
    w.down(true);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let mut svc = tokio::spawn(service::serve(bus.clone(), lanes, settings, stop_rx));
    until("an unreachable record", 15, || {
        let bus = bus.clone();
        async move {
            bus.builders().await.unwrap().iter().any(|b| {
                b.label == "win1"
                    && !b.reachable
                    && b.proxy.as_deref() == Some("lab1")
                    && b.platform == Platform::Windows
            })
        }
    })
    .await;

    // A job waits rather than fails.
    let (note, reply) = job("20261127-090000-aaaaaa", &w.head);
    bus.send(&note).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        store::run_get(&bus, "20261127-090000-aaaaaa")
            .await
            .unwrap()
            .is_none(),
        "not taken while unreachable"
    );
    assert!(
        bus.reply_wait(&reply, Duration::ZERO)
            .await
            .unwrap()
            .is_none()
    );

    // Back up: the proxy reconnects, cleans up, and takes the job.
    w.down(false);
    let r = receipt(
        &bus,
        &reply,
        "20261127-090000-aaaaaa",
        &w,
        Duration::from_secs(60),
        &mut svc,
    )
    .await;
    assert!(
        !jobs.join("20261126-000000-000000").exists(),
        "the leftover is gone"
    );
    let s = store::parse_receipt(&r, "20261127-090000-aaaaaa").unwrap();
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    assert_eq!(
        (s.host.as_str(), s.proxy.as_deref(), s.executor.as_str()),
        ("win1", Some("lab1"), "ssh")
    );
    assert_eq!(r.kind, Kind::Receipt);
    // The proxy must resolve the requested review import, even though an active
    // recipe exists. Its distinct step proves which recipe actually ran.
    let review = r#"
repo = "demo"
[[step]]
name = "review-only"
run = 'test -f main.c'
"#;
    let (_, rev) = store::recipe_import(&bus, review, None, Some(&Seat::new("w1").unwrap()))
        .await
        .unwrap();
    let id = "20261127-090000-eeeeee";
    let (mut note, reply) = job(id, &w.head);
    let mut pinned: BuildJob = serde_json::from_str(&note.body).unwrap();
    pinned.recipe_rev = Some(rev);
    note.body = serde_json::to_string(&pinned).unwrap();
    bus.send(&note).await.unwrap();
    let r = receipt(&bus, &reply, id, &w, Duration::from_secs(60), &mut svc).await;
    let s = store::parse_receipt(&r, id).unwrap();
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    assert_eq!(s.recipe_rev, Some(rev));
    assert_eq!(s.steps.len(), 1);
    assert_eq!(s.steps[0].name, "review-only");
    assert_ne!(
        store::recipe_get(&bus, "demo", None)
            .await
            .unwrap()
            .unwrap()
            .revision,
        rev
    );
    until("a reachable record with toolchains", 15, || {
        let bus = bus.clone();
        async move {
            bus.builders()
                .await
                .unwrap()
                .iter()
                .any(|b| b.label == "win1" && b.reachable && b.toolchains.contains_key("git"))
        }
    })
    .await;
    assert!(
        w.jobs().is_empty(),
        "the remote job directory is gone: {:?}",
        w.jobs()
    );
    assert!(!orphan.exists(), "the previous proxy's cache is gone");
    let slot = std::fs::read_dir(&cache).unwrap().next().unwrap().unwrap();
    assert_eq!(
        std::fs::read_to_string(slot.path().join("intermediates/marker")).unwrap(),
        "warm\n"
    );

    // A drop during the step: retried once on reconnect, not a failure.
    let hold = r#"
repo = "demo"
[[step]]
name = "build"
run = '''
test -f main.c || exit 1
case "$CARGO_BUILD_BUILD_DIR" in
*/cargo-cache/*)
    test -f "$CARGO_BUILD_BUILD_DIR/marker" || exit 1 ;;
esac
sleep 3
'''
time = "2m"
"#;
    store::recipe_put(&bus, hold, None).await.unwrap();
    let (note, reply) = job("20261127-090000-bbbbbb", &w.head);
    bus.send(&note).await.unwrap();
    until("the step to start", 30, || {
        let bus = bus.clone();
        async move {
            store::run_get(&bus, "20261127-090000-bbbbbb")
                .await
                .unwrap()
                .is_some_and(|s| s.steps.iter().any(|x| x.status.as_str() == "running"))
        }
    })
    .await;
    w.down(true);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    w.down(false);
    let r = receipt(
        &bus,
        &reply,
        "20261127-090000-bbbbbb",
        &w,
        Duration::from_secs(90),
        &mut svc,
    )
    .await;
    let s = store::parse_receipt(&r, "20261127-090000-bbbbbb").unwrap();
    assert_eq!(
        s.status,
        BuildStatus::Pass,
        "retried after the reconnect: {s:?}"
    );
    assert!(w.jobs().is_empty(), "{:?}", w.jobs());
    assert_eq!(std::fs::read_dir(cache).unwrap().count(), 0);
    // The retry checked out in a directory of its own, which no stale cleanup of the
    // first attempt can remove (Carbon's second review of #12, finding 5).
    let log = std::fs::read_to_string(w.state.join("log")).unwrap();
    assert!(
        log.contains("jobs/20261127-090000-bbbbbb-r1/src"),
        "the retry reused the first attempt's directory"
    );

    // A redelivered job whose result was saved before the crash: published, not rebuilt.
    let saved = w.root.join("work/builder/logs/win1/20261127-090000-dddddd");
    std::fs::create_dir_all(&saved).unwrap();
    let mut done = s.clone();
    done.id = "20261127-090000-dddddd".into();
    done.reason = Some("saved before the crash".into());
    std::fs::write(
        saved.join("summary.json"),
        serde_json::to_vec(&done).unwrap(),
    )
    .unwrap();
    let before = std::fs::read_to_string(w.state.join("log"))
        .unwrap()
        .lines()
        .count();
    let (note, reply) = job("20261127-090000-dddddd", &w.head);
    // The same request was taken before: its log directory holds it.
    std::fs::write(saved.join("request.json"), note.body.trim()).unwrap();
    bus.send(&note).await.unwrap();
    let r = receipt(
        &bus,
        &reply,
        "20261127-090000-dddddd",
        &w,
        Duration::from_secs(30),
        &mut svc,
    )
    .await;
    let got = store::parse_receipt(&r, "20261127-090000-dddddd").unwrap();
    assert_eq!(got.reason.as_deref(), Some("saved before the crash"));
    let log = std::fs::read_to_string(w.state.join("log")).unwrap();
    assert!(
        !log.lines().skip(before).any(|l| l.contains("worktree")),
        "no checkout for a saved result"
    );
    assert_eq!(
        store::run_get(&bus, "20261127-090000-dddddd")
            .await
            .unwrap()
            .unwrap()
            .reason,
        done.reason
    );

    // Drain: the record says so.
    bus.state_put("builder.win1", "drain").await.unwrap();
    until("a draining record", 10, || {
        let bus = bus.clone();
        async move {
            bus.builders()
                .await
                .unwrap()
                .iter()
                .any(|b| b.label == "win1" && b.state == "draining")
        }
    })
    .await;
    bus.state_del("builder.win1").await.unwrap();

    // Shutdown during a build: the remote tree is killed, the job directory removed, the
    // master closed, the record gone, and the job back in the inbox.
    // With --keep-going and a failed step before it, so the aggregate is `fail`. The
    // checkout is the build slot's, `cargo-cache/<platform>/<slot>/src`.
    let long = "repo = \"demo\"\n[[step]]\nname = \"lint\"\nrun = \"false\"\n[[step]]\nname = \"build\"\nrun = \"sleep 60 & echo $! > ../../../../long.pid; wait\"\ntime = \"5m\"\n";
    store::recipe_put(&bus, long, None).await.unwrap();
    let (mut note, reply) = job("20261127-090000-cccccc", &w.head);
    let mut j: BuildJob = serde_json::from_str(note.body.trim()).unwrap();
    j.keep_going = true;
    note.body = serde_json::to_string(&j).unwrap() + "\n";
    bus.send(&note).await.unwrap();
    let pidfile = w.remote.join("long.pid");
    until("the long step", 30, || {
        let p = pidfile.clone();
        async move { p.is_file() }
    })
    .await;
    let pid = std::fs::read_to_string(&pidfile).unwrap();
    assert!(alive(&pid));
    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(60), svc)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!alive(&pid), "the remote tree is killed");
    assert!(w.jobs().is_empty(), "{:?}", w.jobs());
    assert!(!w.state.join("master").exists(), "the master is closed");
    assert!(
        bus.builders().await.unwrap().is_empty(),
        "the record is removed"
    );
    assert!(
        bus.reply_wait(&reply, Duration::ZERO)
            .await
            .unwrap()
            .is_none(),
        "no receipt for a stopped job"
    );
    let s = store::run_get(&bus, "20261127-090000-cccccc")
        .await
        .unwrap()
        .unwrap();
    assert!(
        s.reason
            .as_deref()
            .is_some_and(|r| r.contains("queued again")),
        "requeued although a step before failed: {s:?}"
    );
    assert_eq!(s.status, BuildStatus::Queued, "not the partial aggregate");
}

/// hgl-ai#1250: a leftover job directory the proxy cannot remove (on Windows, a file a
/// stray process holds open) held every job of the lane while its record said it was
/// ready. The lane takes its jobs after the first cleanup pass, in the order they came;
/// the record names the leftover; a later pass removes it beside the running build,
/// keeping that build's checkout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leftovers_that_cannot_be_removed_hold_no_job() {
    let n = nats();
    let bus = Arc::new(
        Bus::connect_url(n.url(), Some(n.token().to_string()))
            .await
            .unwrap(),
    );
    bus.provision().await.unwrap();
    let w = World::new();
    if w.conn().is_none() {
        return;
    }
    let leftover = w.remote.join("jobs/20261126-000000-000000");
    std::fs::create_dir_all(leftover.join("src")).unwrap();
    let mode = |m: u32| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&leftover, std::fs::Permissions::from_mode(m)).unwrap();
    };
    mode(0o500);
    if std::fs::remove_dir(leftover.join("src")).is_ok() {
        // Permissions do not hold (root): nothing to test.
        return;
    }
    // Each build notes its id once its checkout is in place, then waits for the release
    // marker: the first holds the lane's one slot, and its checkout, across the whole
    // cleanup pass that removes the leftover (r6 on #1251).
    let order = w.root.join("order");
    let release = w.root.join("release");
    let recipe = format!(
        "repo = \"demo\"\n[[step]]\nname = \"build\"\nrun = 'echo \"$HGL_AI_BUILD_ID\" >> {}; while [ ! -e {} ]; do sleep 0.1; done; test -f main.c'\ntime = \"2m\"\n",
        order.display(),
        release.display()
    );
    store::recipe_put(&bus, &recipe, None).await.unwrap();

    let mut cfg = hgl_ai_config::Config::new("lab1");
    cfg.paths.work_root = w.root.join("work").display().to_string();
    cfg.paths.data_dir = w.root.join("data").display().to_string();
    cfg.builder.local = false;
    // No cache slots: each build checks out under `jobs/`, beside the leftover.
    cfg.builder.remote.push(
        toml::from_str(&format!(
            "platform = \"windows\"\nssh = \"{}\"\nwork_dir = \"{}\"\nshell = \"sh\"\nlabel = \"win1\"\ncargo_cache_gib = 0\n",
            w.state.display(),
            w.remote.display()
        ))
        .unwrap(),
    );
    cfg.validate().unwrap();
    let lanes = service::lanes_with(&cfg, fake_ssh(), |label, alias, program, _, dialect| {
        Conn::new(label, alias, program, &w.socket_path, dialect)
    })
    .unwrap();
    let origin = w.origin.clone();
    let settings = Settings {
        clone_url: Arc::new(move |_| origin.clone()),
        toolchains: vec!["git".into()],
        heartbeat: Duration::from_secs(1),
        verdict_write_denial: None,
        pr_ended: None,
        wait_for_outgoing: false,
        handover_timeout: None,
    };
    let ids = [
        "20261206-115234-000001",
        "20261206-115234-000002",
        "20261206-115234-000003",
    ];
    let mut replies = Vec::new();
    for id in ids {
        let (note, reply) = job(id, &w.head);
        bus.send(&note).await.unwrap();
        replies.push(reply);
    }
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let mut svc = tokio::spawn(service::serve(bus.clone(), lanes, settings, stop_rx));

    // The first build's step runs although the leftover is still there, and the record
    // says why the lane is not clean.
    let ran = || -> Vec<String> {
        std::fs::read_to_string(&order)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    };
    until("the first build's step beside the leftover", 60, || {
        let started = ran() == [ids[0]];
        async move { started }
    })
    .await;
    until("the leftover in the record", 15, || {
        let bus = bus.clone();
        async move {
            bus.builders().await.unwrap().iter().any(|b| {
                b.label == "win1"
                    && b.reachable
                    && b.reason
                        .as_deref()
                        .is_some_and(|r| r.contains("leftovers not cleaned up"))
            })
        }
    })
    .await;
    assert!(leftover.exists());

    // Removable now: a whole pass succeeds while the first build holds its checkout.
    mode(0o755);
    until("a record without the leftover", 30, || {
        let bus = bus.clone();
        async move {
            bus.builders()
                .await
                .unwrap()
                .iter()
                .any(|b| b.label == "win1" && b.reachable && b.reason.is_none())
        }
    })
    .await;
    assert!(!leftover.exists());
    assert_eq!(ran(), [ids[0]], "the first build still holds the slot");
    assert!(
        w.remote
            .join("jobs")
            .join(ids[0])
            .join("src/main.c")
            .is_file(),
        "the pass kept the running build's checkout"
    );
    std::fs::write(&release, "").unwrap();
    for (id, reply) in ids.iter().zip(&replies) {
        let r = receipt(&bus, reply, id, &w, Duration::from_secs(60), &mut svc).await;
        let s = store::parse_receipt(&r, id).unwrap();
        assert_eq!(s.status, BuildStatus::Pass, "{id}: {s:?}");
    }
    assert_eq!(ran(), ids, "the lane takes its jobs in the order they came");
    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(60), svc)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// Carbon's second review of #12, finding 6: a session that dies with its master is a
/// drop even when the master is back before the proxy looks (here a supervisor
/// reconnects while the step's session ends).
#[test]
fn a_session_lost_with_its_master_is_a_drop_after_a_quick_reconnect() {
    let w = World::new();
    let Some(conn) = w.conn() else { return };
    conn.connect().unwrap();
    let ex = Ssh::new(
        Platform::Windows,
        Dialect::Posix,
        w.remote.to_str().unwrap(),
        BTreeMap::new(),
        conn.clone(),
    );
    let ws = ex.prepare(&w.checkout("20261127-150000-aaaaaa")).unwrap();
    let (state, c2) = (w.state.clone(), conn.clone());
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(700));
        let pid = std::fs::read_to_string(state.join("master")).unwrap();
        Command::new("kill").arg(pid.trim()).status().unwrap();
        while state.join("master").exists() {
            std::thread::sleep(Duration::from_millis(5));
        }
        // A new master before the step's session notices.
        let deadline = Instant::now() + Duration::from_secs(10);
        while c2.connect().is_err() {
            assert!(Instant::now() < deadline);
        }
        let now = std::fs::read_to_string(state.join("master")).unwrap();
        assert_ne!(now.trim(), pid.trim(), "a new master");
    });
    let r = ex.run_step(
        &ws,
        &step("long", "sleep 5", Duration::from_secs(60)),
        &w.root.join("long.log"),
        &Cancel::default(),
    );
    t.join().unwrap();
    assert!(r.unreachable, "a drop, not a failure: {r:?}");
    ex.cleanup(&ws).unwrap();
    conn.close();
}

/// Carbon's second review of #12, finding 7: two proxies' processes (a builder and a
/// `build shell`) on one remote clone take turns, not only threads of one.
#[test]
fn remote_checkouts_take_turns_across_processes() {
    let w = World::new();
    let Some(conn) = w.conn() else { return };
    conn.connect().unwrap();
    // Two executors with no state in common but the ssh directory, as two processes are.
    let a = Arc::new(Ssh::new(
        Platform::Windows,
        Dialect::Posix,
        w.remote.to_str().unwrap(),
        BTreeMap::new(),
        conn.clone(),
    ));
    let b = Arc::new(Ssh::new(
        Platform::Windows,
        Dialect::Posix,
        w.remote.to_str().unwrap(),
        BTreeMap::new(),
        conn.clone(),
    ));
    for round in 0..2 {
        let handles: Vec<_> = (0..6)
            .map(|i| {
                let ex = if i % 2 == 0 { a.clone() } else { b.clone() };
                let mut c = w.checkout(&format!("20261127-16000{round}-00000{i}"));
                c.base = Some("main".into());
                std::thread::spawn(move || {
                    let ws = ex.prepare(&c).map_err(|e| format!("{e:?}"))?;
                    ex.cleanup(&ws).map_err(|e| format!("{e:?}"))
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap().unwrap();
        }
    }
    conn.close();
}

/// Every endpoint answers with the pinned key: the resolver chooses the configured LAN
/// endpoint.
struct LanAnswers;

impl hgl_ai_lan::Probe for LanAnswers {
    async fn via(&self, _peer: &str) -> Option<std::net::IpAddr> {
        None
    }
    async fn answers(&self, _addr: std::net::SocketAddr) -> bool {
        true
    }
    async fn identity(
        &self,
        _peer: &str,
        _addr: std::net::SocketAddr,
        _s: hgl_ai_lan::Service,
    ) -> hgl_ai_lan::Identity {
        hgl_ai_lan::Identity::Verified
    }
}

/// hgl-ai#1159: the master to a remote dials a verified LAN endpoint; when that master
/// does not come up, it is forgotten and the alias (Tailscale) carries the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_master_takes_the_lan_path_and_falls_back_to_tailscale() {
    use hgl_ai_build::exec::route::{self, Dial, Target};
    let w = World::new();
    let Some(conn) = w.conn() else { return };
    // Built, not written: tracked files carry no deployment addresses.
    let ip = std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 5));
    let lan = hgl_ai_config::lan::Lan {
        peers: vec![hgl_ai_config::lan::Peer {
            name: "peer-a".into(),
            endpoints: vec![ip],
            via: false,
        }],
        ..Default::default()
    };
    let resolver = hgl_ai_lan::Resolver::new(lan, LanAnswers);
    let target = Target {
        name: "peer-a".into(),
        port: 22,
        own: None,
    };
    let dial = |d: Dial| {
        let c = conn.clone();
        async move {
            tokio::task::spawn_blocking(move || c.connect_via(&d))
                .await
                .unwrap()
        }
    };
    let dials = || {
        std::fs::read_to_string(w.state.join("dials"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
    };

    let path = route::connect(&resolver, "win1", Some(&target), dial)
        .await
        .unwrap();
    assert!(path.contains(&format!(": lan {ip}:22")), "{path}");
    assert_eq!(dials(), [ip.to_string()]);
    assert!(conn.answers(), "commands run over the LAN master");
    conn.close();

    std::fs::write(w.state.join("lan-down"), "").unwrap();
    let path = route::connect(&resolver, "win1", Some(&target), dial)
        .await
        .unwrap();
    assert!(
        path.ends_with(&format!(": tailscale (lan {ip}:22 failed)")),
        "{path}"
    );
    assert_eq!(dials(), [ip.to_string(), ip.to_string(), "alias".into()]);
    assert!(conn.is_reachable());
    assert!(conn.answers(), "commands run over the Tailscale master");
    conn.close();
}
