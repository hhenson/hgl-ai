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
use hgl_ai_bus::{Bus, ScriptedClock};
use hgl_ai_cap::procs;
use hgl_ai_proto::build::{BUILD_VERSION, BuildJob, BuildStatus, Platform, reply_seat};
use hgl_ai_proto::{Kind, Note, Seat};

/// The fake `ssh`; its POSIX remotes run the test build of the remote helper.
fn fake_ssh() -> PathBuf {
    hgl_ai_build::exec::ssh::set_helper_source(PathBuf::from(env!(
        "CARGO_BIN_EXE_hgl-ai-remote-helper"
    )));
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

/// Remove `path` through directory handles with no-follow semantics (`remove_at`), so
/// `World` drops cleanly even if a test fails while a fixture directory is read-only and
/// never follows a swapped symlink (hgl-ai#1309).
fn remove_confined(path: &Path) {
    use std::os::unix::ffi::OsStrExt as _;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return;
    };
    let Ok(dir) = std::fs::File::open(parent) else {
        return;
    };
    let Ok(name) = std::ffi::CString::new(name.as_bytes()) else {
        return;
    };
    let _ = hgl_ai_seatbelt::remove_at(&dir, &name);
}

impl Drop for World {
    fn drop(&mut self) {
        remove_confined(&self.root);
    }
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
            author: hgl_ai_config::install::InstallProfile::legacy()
                .builder_git
                .clone(),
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

    /// Supply the simulated remote's process tree from its own PID records. The
    /// builder's Seatbelt profile bars the host pgrep's sysmond lookup (#1501).
    fn track_step_children(&self) -> PathBuf {
        let dir = self.state.join("step-children");
        std::fs::create_dir(&dir).unwrap();
        std::os::unix::fs::symlink(fake_ssh().with_file_name("pgrep"), dir.join("pgrep")).unwrap();
        std::fs::write(self.state.join("path"), dir.as_os_str().as_encoded_bytes()).unwrap();
        dir
    }

    fn jobs_dir(&self) -> PathBuf {
        match std::fs::read_to_string(self.remote.join("generation")) {
            Ok(g) if !g.trim().is_empty() => self.remote.join(format!("jobs.{}", g.trim())),
            _ => self.remote.join("jobs"),
        }
    }

    fn jobs(&self) -> Vec<String> {
        std::fs::read_dir(self.jobs_dir())
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// A child of the step shell, with a PID record shared by pgrep and the test.
struct StepChild(PathBuf);

impl StepChild {
    fn new(dir: &Path, name: &str) -> Self {
        Self(dir.join(format!("{name}.pid")))
    }

    fn start(&self) -> String {
        format!(
            "sleep 60 </dev/null >/dev/null 2>&1 &\nprintf '%s %s\\n' \"$$\" \"$!\" > {}\n",
            Dialect::Posix.quote(self.0.to_str().unwrap())
        )
    }

    fn pids(&self) -> Option<(u32, u32)> {
        let record = std::fs::read_to_string(&self.0).ok()?;
        let (parent, child) = record.trim_end().split_once(' ')?;
        Some((parent.parse().ok()?, child.parse().ok()?))
    }
}

impl Drop for StepChild {
    fn drop(&mut self) {
        // Kill survivors on unwind after the assertion has checked their liveness.
        if let Some((parent, child)) = self.pids() {
            for pid in [child, parent] {
                if pid_alive(pid)
                    && let Ok(process) = procs::Process::open(pid)
                {
                    let _ = process.signal(libc::SIGKILL);
                }
            }
        }
        let _ = std::fs::remove_file(&self.0);
    }
}

fn pid_alive(pid: u32) -> bool {
    procs::get(pid).is_some_and(|p| !p.zombie)
}

fn wait_for_step_child_to_exit(pid: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while pid_alive(pid) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

fn alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// A proxy must fail in prepare when fetch fails, or when Git claims success
/// without resolving the requested commit.
#[test]
fn remote_checkout_refuses_failed_or_empty_fetches() {
    let w = World::new();
    let posix = Dialect::Posix;
    // The failing and empty fetches are a checked-in `git` shim ahead of the remote's PATH
    // (the fake ssh's `path` file), configured by the files beside its symlink. No
    // executable is written by the test: a script written and then run can fail to start
    // with "text file busy" when a concurrent test's fork holds its write descriptor
    // (Linux; "the remote does not answer", hgl-ai#1811).
    let shims = shim_dir(&w, "git-shims", "git-shim", &["git"]);
    std::fs::write(w.state.join("path"), shims.display().to_string()).unwrap();
    let marker = shims.join("fetch-failure");
    let empty = shims.join("empty-fetch");
    let conn = Conn::direct(
        "win1",
        w.state.to_str().unwrap(),
        fake_ssh(),
        &w.socket_path,
        posix,
    )
    .unwrap();
    conn.connect().unwrap();
    let ex = Ssh::new(
        Platform::Windows,
        posix,
        w.remote.to_str().unwrap(),
        BTreeMap::new(),
        conn.clone(),
    );
    let checkout = w.checkout("20261208-120000-aaaaaa");
    std::fs::write(&marker, "").unwrap();
    assert_eq!(
        ex.prepare(&checkout),
        Err(Prep::NotRun(
            "fetching demo (exit 128): fatal: authentication required".into()
        ))
    );
    std::fs::remove_file(marker).unwrap();
    std::fs::write(&empty, "").unwrap();
    assert_eq!(
        ex.prepare(&checkout),
        Err(Prep::NotRun(format!(
            "head {} is missing from the demo clone after fetch",
            &w.head[..12]
        )))
    );
    std::fs::remove_file(empty).unwrap();
    let absent = Checkout {
        head: "0123456789abcdef0123456789abcdef01234567".into(),
        ..checkout
    };
    let result = ex.prepare(&absent);
    assert!(
        matches!(&result, Err(Prep::NotRun(why)) if why.contains("fetching demo (exit ")),
        "{result:?}"
    );
    assert!(w.jobs().is_empty());
    conn.close();
}

/// A directory `dir` in `w` of symlinks `names` to the checked-in `tests/support/<script>`.
/// Each shim finds its test's files beside its link. A symlink holds no writable
/// descriptor, so a concurrent test's fork cannot make a later run of it fail with "text
/// file busy" (Linux; hgl-ai#1718, hgl-ai#1811, hgl-ai#1815).
fn shim_dir(w: &World, dir: &str, script: &str, names: &[&str]) -> PathBuf {
    let dir = w.root.join(dir);
    std::fs::create_dir_all(&dir).unwrap();
    for name in names {
        std::os::unix::fs::symlink(fake_ssh().with_file_name(script), dir.join(name)).unwrap();
    }
    dir
}

/// The checked-in `sh` shim (`support/windows-shim`) symlinked in `w` as `name`, running
/// the Windows stand-in (`support/fake-windows.rs`) with `mode` and `state`, one argument
/// per line, from files beside the link. No executable is written by the test: a script
/// written and then run can fail to start with "text file busy" when a concurrent test's
/// fork holds its write descriptor (Linux; hgl-ai#1815). The `ssh` and `scp` links share
/// a directory because `copy_bundle` finds `scp` beside the ssh program.
fn windows_fake(w: &World, name: &str, mode: &str, state: &[&Path]) -> PathBuf {
    let dir = shim_dir(w, "windows-fakes", "windows-shim", &[name]);
    std::fs::write(
        dir.join(format!("{name}.program")),
        env!("CARGO_BIN_EXE_hgl-ai-fake-windows"),
    )
    .unwrap();
    std::fs::write(dir.join(format!("{name}.mode")), mode).unwrap();
    let state: String = state
        .iter()
        .map(|path| format!("{}\n", path.display()))
        .collect();
    std::fs::write(dir.join(format!("{name}.state")), state).unwrap();
    dir.join(name)
}

#[test]
fn windows_checkout_imports_proxy_objects_and_checks_each_stage() {
    use hgl_ai_build::exec::ssh::OwnerMarker;

    let w = World::new();
    // Model the PowerShell transport, using real Git on both sides of the bundle.
    let ssh = windows_fake(&w, "ssh", "checkout-ssh", &[&w.state]);
    windows_fake(&w, "scp", "scp", &[&w.state]);
    let conn = Conn::borrowed(
        "win1",
        w.state.to_str().unwrap(),
        ssh,
        &w.socket_path,
        Dialect::PowerShell,
    )
    .unwrap();
    if !conn.socket().as_os_str().is_empty() {
        std::fs::write(conn.socket(), "fixture master").unwrap();
    }
    conn.connect().unwrap();
    let mut proxy_git = hgl_ai_tree::Git::default();
    proxy_git
        .env
        .push(("GIT_ALLOW_PROTOCOL".into(), "file".into()));
    let ex = Ssh::new(
        Platform::Windows,
        Dialect::PowerShell,
        w.remote.to_str().unwrap(),
        BTreeMap::new(),
        conn.clone(),
    )
    .with_proxy_git(proxy_git)
    .with_owner(OwnerMarker {
        locks: 100,
        generation: 1,
    });
    let seed = w.root.join("seed");
    let make_module = |name: &str| {
        let repo = w.root.join(format!("{name}.git"));
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "--quiet", "-b", "main"]);
        std::fs::write(repo.join("pin.txt"), name).unwrap();
        git(&repo, &["add", "pin.txt"]);
        git(&repo, &["commit", "--quiet", "-m", "pin"]);
        repo
    };
    let add_module = |parent: &Path, repo: &Path, path: &str| {
        git(
            parent,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--quiet",
                repo.to_str().unwrap(),
                path,
            ],
        );
    };
    // Mirror hgraph's topology: the root and its audit submodule both use
    // hgraph_spec, at independent commits from the same origin.
    let spec = make_module("hgraph_spec");
    let direct_pin = git(&spec, &["rev-parse", "HEAD"]);
    add_module(&seed, &spec, "external/hgraph_spec");
    std::fs::write(spec.join("pin.txt"), "audit spec version").unwrap();
    git(&spec, &["commit", "--quiet", "-am", "audit pin"]);
    let audit_pin = git(&spec, &["rev-parse", "HEAD"]);
    assert_ne!(direct_pin, audit_pin);

    let stdlib = make_module("stdlib");
    let audit = make_module("hgraph_spec_audit");
    add_module(&audit, &spec, "spec");
    add_module(&audit, &stdlib, "stdlib");
    git(
        &audit,
        &["commit", "--quiet", "-m", "pin audit dependencies"],
    );
    add_module(&seed, &audit, "external/hgraph_spec_audit");
    let modules = [
        ("external/hgraph_spec", direct_pin, "hgraph_spec"),
        (
            "external/hgraph_spec_audit",
            git(&audit, &["rev-parse", "HEAD"]),
            "hgraph_spec_audit",
        ),
        (
            "external/hgraph_spec_audit/spec",
            audit_pin,
            "audit spec version",
        ),
        (
            "external/hgraph_spec_audit/stdlib",
            git(&stdlib, &["rev-parse", "HEAD"]),
            "stdlib",
        ),
    ];
    git(&seed, &["commit", "--quiet", "-m", "head"]);
    let head = git(&seed, &["rev-parse", "HEAD"]);
    git(&seed, &["push", "origin", "main"]);
    git(&seed, &["checkout", "--quiet", "-b", "target", &w.head]);
    git(&seed, &["commit", "--allow-empty", "-m", "base"]);
    let base = git(&seed, &["rev-parse", "HEAD"]);
    git(&seed, &["push", "origin", "target"]);
    let mut c = w.checkout("20261208-120010-aaaaaa");
    c.head = head.clone();
    c.base = Some(base.clone());
    c.train_base = vec![base.clone()];
    let job_dir = w.jobs_dir().join(&c.id);
    let bundle_left = || {
        [&job_dir, &job_dir.join("tmp")].into_iter().any(|dir| {
            std::fs::read_dir(dir).is_ok_and(|entries| {
                entries
                    .flatten()
                    .any(|f| f.file_name().to_string_lossy().ends_with(".bundle"))
            })
        })
    };

    for (flag, expected) in [
        ("failed-copy", "transferring Git bundle (exit 1)"),
        ("empty-import", "clone after fetch"),
        ("wrong-head", "worktree did not resolve"),
        ("failed-submodule-copy", "transferring Git bundle (exit 1)"),
    ] {
        let flag = w.state.join(flag);
        std::fs::write(&flag, "").unwrap();
        let result = ex.prepare(&c);
        assert!(
            matches!(&result, Err(Prep::NotRun(why)) if why.contains(expected)),
            "{result:?}"
        );
        assert!(!bundle_left(), "checkout left a bundle after {flag:?}");
        if flag.ends_with("failed-submodule-copy") {
            assert!(
                !job_dir.exists(),
                "failed submodule transfer left a checkout"
            );
        }
        std::fs::remove_file(flag).unwrap();
    }
    let ws = ex.prepare(&c).unwrap();
    let src = Path::new(&ws.src);
    assert_eq!(git(src, &["rev-parse", "HEAD^1"]), base);
    assert_eq!(git(src, &["rev-parse", "HEAD^2"]), head);
    assert!(!bundle_left(), "successful checkout left a bundle");
    let assert_checkout = || {
        let status = git(src, &["submodule", "status", "--recursive"]);
        assert_eq!(status.lines().count(), modules.len(), "{status}");
        let pins: BTreeMap<_, _> = status
            .lines()
            .map(|line| {
                let mut fields = line.split_whitespace();
                let pin = fields.next().unwrap();
                let path = fields.next().unwrap();
                (path, pin)
            })
            .collect();
        for (path, pin, contents) in &modules {
            let module = src.join(path);
            assert_eq!(pins[path], pin, "{status}");
            assert_eq!(&git(&module, &["rev-parse", "HEAD"]), pin);
            assert_eq!(
                std::fs::read_to_string(module.join("pin.txt")).unwrap(),
                *contents
            );
        }
        for dir in std::iter::once(src.to_path_buf())
            .chain(modules.iter().map(|(path, _, _)| src.join(path)))
        {
            assert!(git(&dir, &["remote"]).is_empty(), "{}", dir.display());
            let config = git(&dir, &["config", "--local", "--list"]);
            assert!(config.lines().all(|entry| {
                entry.split_once('=').is_none_or(|(key, value)| {
                    !key.ends_with(".url") && !value.ends_with(".bundle")
                })
            }));
        }
    };
    assert_checkout();
    git(src, &["submodule", "update", "--recursive"]);
    assert_checkout();
    ex.cleanup(&ws).unwrap();

    // A stalled bare-clone probe exits on the bootstrap deadline, with its local
    // child reaped. Further mutations wait until the cancellation is confirmed.
    std::fs::write(w.state.join("no-ack"), "").unwrap();
    let fail_fence = w.state.join("fail-fence");
    std::fs::write(&fail_fence, "").unwrap();
    let result = ex.prepare(&c);
    assert!(
        matches!(&result, Err(Prep::NotRun(why))
        if why.contains("checking whether the demo clone is bare")
            && why.contains("did not acknowledge its script before the startup deadline")
            && why.contains("fencing pending")),
        "{result:?}"
    );
    assert!(!alive(
        &std::fs::read_to_string(w.state.join("no-ack-pid")).unwrap()
    ));
    let blocked = ex.prepare(&c);
    assert!(
        matches!(&blocked, Err(Prep::NotRun(why))
        if why.contains("could not fence Windows PowerShell start")),
        "{blocked:?}"
    );
    std::fs::remove_file(fail_fence).unwrap();
    let ws = ex.prepare(&c).unwrap();
    let fences = std::fs::read_dir(w.remote.join("records/100.1")).unwrap();
    assert!(fences.flatten().any(|entry| {
        entry
            .file_name()
            .to_string_lossy()
            .ends_with(".cancel.part")
    }));

    // Cancel only after the SSH stand-in starts, before it reads the payload.
    let event = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    std::fs::write(
        w.state.join("no-ack"),
        event.local_addr().unwrap().to_string(),
    )
    .unwrap();
    let cancel = Cancel::default();
    let stopped = std::thread::scope(|scope| {
        scope.spawn(|| {
            event.accept().unwrap();
            cancel.cancel();
        });
        ex.run_step(
            &ws,
            &step("unit", "exit 0", Duration::from_secs(90)),
            &w.root.join("before-payload.log"),
            &cancel,
        )
    });
    assert!(stopped.stopped && stopped.exit.is_none(), "{stopped:?}");

    std::fs::write(w.state.join("no-ack"), "").unwrap();
    let result = ex.run_step(
        &ws,
        &step("unacknowledged", "exit 0", Duration::from_secs(3)),
        &w.root.join("unacknowledged.log"),
        &Cancel::default(),
    );
    assert_eq!(result.launched, None);
    assert_eq!(result.wall, Duration::ZERO);
    assert_eq!(result.limit, Some("time"), "{result:?}");
    assert!(
        matches!(&result.error, Some(why)
        if why.contains("starting remote step") && why.contains("startup deadline")),
        "{result:?}"
    );
    assert!(!alive(
        &std::fs::read_to_string(w.state.join("no-ack-pid")).unwrap()
    ));

    let log = w.root.join("quiet.log");
    let result = ex.run_step(
        &ws,
        &step("quiet", "# quiet-startup-test", Duration::from_secs(90)),
        &log,
        &Cancel::default(),
    );
    assert_eq!(
        (result.exit, result.limit, result.error),
        (Some(0), None, None)
    );
    assert!(result.launched.is_some());
    assert_eq!(std::fs::read(&log).unwrap(), b"");
    ex.cleanup(&ws).unwrap();
    conn.close();
}

fn step(name: &str, script: &str, time: Duration) -> StepSpec {
    StepSpec {
        cxx_seed: None,
        limit_slice: false,
        track_profile: false,
        slice: Default::default(),
        scratch: None,
        cargo: None,
        name: name.into(),
        script: script.into(),
        cwd: ".".into(),
        env: vec![("GREETING".into(), "it's here".into())],
        mem_bytes: 1 << 30,
        time,
        address_limit: true,
        macos_debug: false,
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
    let children = w.track_step_children();
    let child = StepChild::new(&children, "slow");
    let script = format!("{}wait", child.start());
    let t0 = Instant::now();
    let r = ex.run_step(
        &ws,
        &step("slow", &script, Duration::from_secs(1)),
        &logs.join("slow.log"),
        &Cancel::default(),
    );
    assert_eq!(r.limit, Some("time"), "{r:?}");
    assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
    let (_, pid) = child.pids().expect("the slow step started its child");
    assert!(wait_for_step_child_to_exit(pid), "the remote child is gone");
    drop(child);

    // A stop before the remote's pid has arrived still kills the remote tree.
    let shell_pid = w.root.join("early-shell.pid");
    let child = StepChild::new(&children, "early");
    let script = format!(
        "echo $$ > {}\n{}wait",
        Dialect::Posix.quote(shell_pid.to_str().unwrap()),
        child.start()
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
    if let Ok(pid) = std::fs::read_to_string(&shell_pid) {
        assert!(!alive(&pid), "the early step shell is still running");
    }
    if let Some((_, pid)) = child.pids() {
        assert!(!pid_alive(pid), "the early step child is still running");
    }
    drop(child);

    // Cancel does the same.
    let cancel = Cancel::default();
    let c2 = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        c2.cancel();
    });
    let r = ex.run_step(
        &ws,
        &step("stop", "exec sleep 30", Duration::from_secs(60)),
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
    let mut seen = Default::default();
    let got = ex.collect(
        &ws,
        ".",
        &["$HGL_AI_BUILD_DIR/*.xml".to_string()],
        &env,
        hgl_ai_build::exec::ArtifactTarget {
            dir: &logs.join("artifacts"),
            seen: &mut seen,
        },
        &Cancel::default(),
    );
    assert_eq!(got.len(), 1);
    assert!(
        ex.collect(
            &ws,
            ".",
            &["$HGL_AI_BUILD_DIR/*.xml".to_string()],
            &env,
            hgl_ai_build::exec::ArtifactTarget {
                dir: &logs.join("retry"),
                seen: &mut seen
            },
            &Cancel::default()
        )
        .is_empty()
    );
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
        hgl_ai_build::exec::ArtifactTarget {
            dir: &logs.join("bins"),
            seen: &mut Default::default(),
        },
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
    let absent = ex.prepare(&c);
    assert!(
        matches!(&absent, Err(Prep::NotRun(why)) if why.contains("fetching demo (exit ")),
        "{absent:?}"
    );
    assert!(w.jobs().is_empty(), "absent head left a job directory");

    // The whole driver, parsing on the proxy's side.
    let ws = ex.prepare(&w.checkout("20261127-083000-cccccc")).unwrap();
    let recipe = Recipe::parse(
        r#"repo = "demo"
[[step]]
name = "ok"
cargo_group = "first"
run = '''
test -f main.c && test "$TMP" = "$TEMP" && test "$TMP" = "$TMPDIR" &&
touch "$TMPDIR/first" && test "${CARGO_TARGET_DIR%/target}" = "${CARGO_BUILD_BUILD_DIR%/intermediates}" &&
test "${CARGO_TARGET_DIR%/groups/first/target}" != "$CARGO_TARGET_DIR"
'''
[[step]]
name = "cc"
run = '''
test -d "$TMPDIR" && test ! -e "$TMPDIR/first" && echo 'main.c:1:5: error: expected ; before }' >&2
exit 1
'''
parser = "gcc"
"#,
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
    let child = StepChild::new(&w.track_step_children(), "orphan");
    // Drop the link only after the sleeper has registered for the reconnect kill.
    let script = format!(
        "{}: > {}\nwait",
        child.start(),
        Dialect::Posix.quote(w.state.join("down").to_str().unwrap())
    );
    let r = ex.run_step(
        &ws,
        &step("long", &script, Duration::from_secs(60)),
        &w.root.join("long.log"),
        &Cancel::default(),
    );
    assert!(r.unreachable, "{r:?}");
    assert!(!conn.is_reachable());
    assert!(ex.cleanup(&ws).is_err(), "cleanup waits for the remote");
    let (_, orphan) = child
        .pids()
        .expect("the disconnected step started its child");
    assert!(pid_alive(orphan), "the remote went on without us");
    w.down(false);
    conn.connect().unwrap();
    ex.cleanup(&ws).unwrap();
    assert!(
        wait_for_step_child_to_exit(orphan),
        "the orphaned tree is killed on reconnect"
    );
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
        measurement: false,
        worktree_trigger: None,
        at_ready: false,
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
async fn scheduled_restart_drains_the_lane_until_a_healthy_new_boot() {
    let w = World::new();
    let (_socket_dir, socket_path) = match std::env::var_os("HGL_AI_TASK_DIR") {
        Some(task) => {
            let dir = tempfile::Builder::new()
                .prefix("restart")
                .tempdir_in(task)
                .unwrap();
            let path = dir.path().canonicalize().unwrap();
            (dir, path)
        }
        None => short::socket_tempdir("win1"),
    };
    let n = nats();
    let bus = Arc::new(
        Bus::connect_url(n.url(), Some(n.token().to_string()))
            .await
            .unwrap(),
    );
    bus.provision().await.unwrap();
    let release = w.remote.join("release");
    let started = w.remote.join("started");
    let recipe = format!(
        r#"repo = "demo"
[[step]]
name = "build"
run = """touch {}
while [ ! -f {} ]; do sleep 0.1; done"""
time = "5m"
"#,
        Dialect::Posix.quote(started.to_str().unwrap()),
        Dialect::Posix.quote(release.to_str().unwrap()),
    );
    store::recipe_put(&bus, &recipe, None).await.unwrap();

    let mut cfg = hgl_ai_config::Config::new("lab1");
    cfg.paths.work_root = w.root.join("work").display().to_string();
    cfg.paths.data_dir = w.root.join("data").display().to_string();
    cfg.builder.local = false;
    // These tests count executions: identical jobs each run (BUILD-26 off).
    cfg.builder.dedupe = false;
    cfg.builder.remote.push(
        toml::from_str(&format!(
            r#"platform = "windows"
ssh = "{}"
work_dir = "{}"
shell = "sh"
label = "win1"
concurrency = 2
[restart_window]
cron = "0 2 * * 0"
drain_before = "10m"
duration = "30m"
"#,
            w.state.display(),
            w.remote.display(),
        ))
        .unwrap(),
    );
    cfg.validate().unwrap();
    let mut lanes = service::lanes_with(&cfg, fake_ssh(), |label, alias, program, _, dialect| {
        Conn::new(label, alias, program, &socket_path, dialect)
    })
    .unwrap();
    let starts_at = hgl_ai_proto::parse_stamp("20261206T020000Z").unwrap();
    let start = starts_at.timestamp();
    let clock = ScriptedClock::new(start - 601);
    Arc::get_mut(&mut lanes[0])
        .unwrap()
        .set_restart_clock(clock.clone());
    let origin = w.origin.clone();
    let settings = Settings {
        author: hgl_ai_config::install::InstallProfile::legacy()
            .builder_git
            .clone(),
        clone_url: Arc::new(move |_| origin.clone()),
        toolchains: vec!["git".into()],
        heartbeat: Duration::from_secs(1),
        verdict_write_denial: None,
        pr_ended: None,
        wait_for_outgoing: false,
        handover_timeout: None,
    };
    let old_boot = start - 86_400;
    let boot_path = w.state.join("boot");
    std::fs::write(&boot_path, format!("hgl-ai-boot {old_boot}\n")).unwrap();
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let mut svc = tokio::spawn(service::serve(bus.clone(), lanes, settings, stop_rx));
    let ready = |b: &hgl_ai_proto::build::BuilderRecord| {
        b.ready()
            && b.remote_boot
                .is_some_and(|boot| boot.at.timestamp() == old_boot && boot.previous_at.is_none())
    };
    wait_for_lane(&bus, "the active lane and its initial boot", ready).await;

    let first = "20261206-010000-aaaaaa";
    let (note, reply) = job(first, &w.head);
    bus.send(&note).await.unwrap();
    until("the running build", 45, || async { started.is_file() }).await;

    clock.set(start - 600);
    // A resume tombstone must not mask the advertised restart drain.
    bus.state_put("builder.win1", "drain").await.unwrap();
    bus.state_del("builder.win1").await.unwrap();
    wait_for_lane(&bus, "the scheduled drain with a free slot", |b| {
        b.reachable
            && b.state == "draining"
            && b.busy == 1
            && b.slots == 2
            && b.restart_window.is_some_and(|w| w.starts_at == starts_at)
    })
    .await;
    let second = "20261206-010000-bbbbbb";
    let (note, queued_reply) = job(second, &w.head);
    bus.send(&note).await.unwrap();
    std::fs::write(&release, "").unwrap();
    let done = receipt(&bus, &reply, first, &w, Duration::from_secs(45), &mut svc).await;
    assert_eq!(
        store::parse_receipt(&done, first).unwrap().status,
        BuildStatus::Pass
    );

    clock.set(start + 60);
    w.down(true);
    wait_for_lane(&bus, "an outage during the restart window", |b| {
        !b.reachable
            && b.restart_window
                .is_some_and(|w| w.expects_outage(starts_at))
            && b.remote_boot
                .is_some_and(|boot| boot.at.timestamp() == old_boot)
    })
    .await;
    until("the queued job during the restart", 45, || async {
        store::run_get(&bus, second)
            .await
            .unwrap()
            .is_some_and(|s| s.status == BuildStatus::Queued && s.queue_position == Some(1))
    })
    .await;

    // SSH coming back without boot evidence is insufficient to end the window.
    std::fs::write(&boot_path, "hgl-ai-boot invalid\n").unwrap();
    w.down(false);
    wait_for_lane(&bus, "SSH back while still drained", |b| {
        b.reachable
            && b.state == "draining"
            && b.restart_window.is_some()
            && b.remote_boot
                .is_some_and(|boot| boot.at.timestamp() == old_boot)
    })
    .await;
    assert_eq!(
        store::run_get(&bus, second).await.unwrap().unwrap().status,
        BuildStatus::Queued
    );

    let new_boot = start + 30;
    std::fs::write(&boot_path, format!("hgl-ai-boot {new_boot}\n")).unwrap();
    wait_for_lane(&bus, "the resumed lane with a changed boot", |b| {
        b.reachable
            && b.state == "active"
            && b.restart_window.is_none()
            && b.remote_boot.is_some_and(|boot| {
                boot.at.timestamp() == new_boot
                    && boot
                        .previous_at
                        .is_some_and(|at| at.timestamp() == old_boot)
            })
    })
    .await;
    let done = receipt(
        &bus,
        &queued_reply,
        second,
        &w,
        Duration::from_secs(45),
        &mut svc,
    )
    .await;
    assert_eq!(
        store::parse_receipt(&done, second).unwrap().status,
        BuildStatus::Pass
    );

    clock.set(start + 180);
    w.down(true);
    wait_for_lane(&bus, "another outage in the same restart window", |b| {
        !b.reachable
            && b.restart_window
                .is_some_and(|w| w.expects_outage(starts_at))
            && b.remote_boot
                .is_some_and(|boot| boot.at.timestamp() == new_boot)
    })
    .await;
    let next_boot = start + 120;
    std::fs::write(&boot_path, format!("hgl-ai-boot {next_boot}\n")).unwrap();
    w.down(false);
    wait_for_lane(&bus, "the next boot after the second outage", |b| {
        b.ready()
            && b.remote_boot.is_some_and(|boot| {
                boot.at.timestamp() == next_boot
                    && boot
                        .previous_at
                        .is_some_and(|at| at.timestamp() == new_boot)
            })
    })
    .await;

    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(60), svc)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

async fn wait_for_lane(
    bus: &Bus,
    what: &str,
    check: impl Fn(&hgl_ai_proto::build::BuilderRecord) -> bool,
) {
    until(what, 45, || async {
        bus.builders().await.unwrap().iter().any(&check)
    })
    .await;
}

fn proxy_service(w: &World) -> (Vec<Arc<service::Lane>>, Settings) {
    let mut cfg = hgl_ai_config::Config::new("lab1");
    cfg.paths.work_root = w.root.join("work").display().to_string();
    cfg.paths.data_dir = w.root.join("data").display().to_string();
    cfg.builder.local = false;
    // These tests count executions: identical jobs each run (BUILD-26 off).
    cfg.builder.dedupe = false;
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
        author: hgl_ai_config::install::InstallProfile::legacy()
            .builder_git
            .clone(),
        clone_url: Arc::new(move |_| origin.clone()),
        toolchains: vec!["git".into()],
        heartbeat: Duration::from_secs(2),
        verdict_write_denial: None,
        pr_ended: None,
        wait_for_outgoing: false,
        handover_timeout: None,
    };
    (lanes, settings)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_after_forwarding_a_drop_without_any_local_checkpoint() {
    use hgl_ai_test_hub::signal::{Gate, Signal};
    let w = World::new();
    if w.conn().is_none() {
        return;
    }
    let n = nats();
    let bus = Arc::new(
        Bus::connect_url(n.url(), Some(n.token().to_string()))
            .await
            .unwrap(),
    );
    bus.provision().await.unwrap();
    let (lanes, settings) = proxy_service(&w);
    let id = "20261219-200001-abcdef";
    let dir = lanes[0].logs.join(id);
    let started = Signal::new(&w.root.join("started"));
    let gate = Gate::new(&w.root.join("release"));
    let recipe = format!(
        r#"repo = "demo"
[[step]]
name = "build"
run = 'echo start > {0}/started && read -r token < {0}/release'
"#,
        w.root.display()
    );
    store::recipe_put(&bus, &recipe, None).await.unwrap();
    let (stop, rx) = tokio::sync::watch::channel(false);
    let svc = tokio::spawn(service::serve(bus.clone(), lanes, settings, rx));
    let (note, _) = job(id, &w.head);
    bus.send(&note).await.unwrap();
    assert_eq!(started.next().await, "start");
    for name in ["status.json.tmp", "interrupted.json.tmp"] {
        std::fs::create_dir(dir.join(name)).unwrap();
    }
    w.down(true);
    let drained = bus.wait_run(id, |s| s.ended_at.is_some()).await.unwrap();
    stop.send(true).unwrap();
    gate.release();
    svc.await.unwrap().unwrap();
    let result = store::run_get(&bus, id).await.unwrap().unwrap();
    assert_eq!(result.status, BuildStatus::NotRun);
    assert_eq!(
        result.reason.as_deref(),
        Some("could not save interrupted build attempt")
    );
    assert_eq!(result.steps, drained.steps);
    assert_eq!(
        result.steps[0].status,
        hgl_ai_proto::build::StepStatus::Stopped
    );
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

    let (lanes, settings) = proxy_service(&w);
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

    // A job waits rather than fails, shown queued with why (hgl-ai#1530).
    let (note, reply) = job("20261127-090000-aaaaaa", &w.head);
    bus.send(&note).await.unwrap();
    until("the job shown queued while unreachable", 60, || {
        let bus = bus.clone();
        async move {
            store::run_get(&bus, "20261127-090000-aaaaaa")
                .await
                .unwrap()
                .is_some_and(|s| {
                    s.status == BuildStatus::Queued
                        && s.queue_position == Some(1)
                        && s.reason.as_deref() == Some("the builder is unreachable")
                })
        }
    })
    .await;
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

    // A drop during the step: retried once on reconnect, not a failure. Only a slot's
    // build directory holds the marker (the retry has no slot); the pattern names the
    // remote's cache, not any `cargo-cache` the scratch root may sit under (hgl-ai#1540).
    let hold = r#"
repo = "demo"
[[step]]
name = "build"
run = '''
test -f main.c || exit 1
case "$CARGO_BUILD_BUILD_DIR" in
*/remote/cargo-cache/windows/*)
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
    assert_eq!(s.attempt, Some(2));
    assert_eq!(s.previous_attempts.len(), 1);
    let first = &s.previous_attempts[0];
    assert_eq!(first.tree, s.tree);
    assert_eq!(first.steps[0].name, "build");
    assert_eq!(
        first.steps[0].status,
        hgl_ai_proto::build::StepStatus::Stopped
    );
    let run = store::run_get(&bus, &s.id).await.unwrap().unwrap();
    assert_eq!(run.previous_attempts, s.previous_attempts);
    assert!(w.jobs().is_empty(), "{:?}", w.jobs());
    assert_eq!(std::fs::read_dir(cache).unwrap().count(), 0);
    // The retry checked out in a directory of its own, which no stale cleanup of the
    // first attempt can remove (Carbon's second review of #12, finding 5).
    let log = std::fs::read_to_string(w.state.join("log")).unwrap();
    let jobs_name = w
        .jobs_dir()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(
        log.contains(&format!("{jobs_name}/20261127-090000-bbbbbb-r1/src")),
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
    // Publish the ready file only once the complete PID has been written.
    let long = r#"
repo = "demo"
[[step]]
name = "lint"
run = "false"
[[step]]
name = "build"
run = 'sleep 60 & pidfile=../../../../long.pid; echo $! > "$pidfile.tmp" && mv "$pidfile.tmp" "$pidfile"; wait'
time = "5m"
"#;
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
    // A leftover's own directories are given their rights back (hgl-ai#1707), so its
    // parent refuses here. It is the generation before the takeover's: no build uses it.
    let older = w.remote.join("jobs");
    let mode = |m: u32| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&older, std::fs::Permissions::from_mode(m)).unwrap();
    };
    mode(0o500);
    if std::fs::write(older.join("probe"), "").is_ok() {
        // Permissions do not hold (root): nothing to test.
        mode(0o755);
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
    // These tests count executions: identical jobs each run (BUILD-26 off).
    cfg.builder.dedupe = false;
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
        author: hgl_ai_config::install::InstallProfile::legacy()
            .builder_git
            .clone(),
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
        w.jobs_dir().join(ids[0]).join("src/main.c").is_file(),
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

/// hgl-ai#1309: a read-only remote jobs fixture left on an early test exit is still
/// removed via confined directory handles before `World::_tmp` drops, without touching
/// any symlinked directory outside `World::root`.
#[test]
fn dropping_world_removes_a_read_only_remote_jobs_fixture() {
    use std::os::unix::fs::PermissionsExt as _;
    struct RestoreMode(PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }
    let outside_dir = tempfile::tempdir().unwrap();
    let outside = outside_dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("kept"), "yes").unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o500)).unwrap();
    let _restore_outside = RestoreMode(outside.clone());

    let root = {
        let w = World::new();
        let leftover = w.remote.join("jobs/20261126-000000-000000");
        std::fs::create_dir_all(leftover.join("src")).unwrap();
        let jobs = w.remote.join("jobs");
        std::os::unix::fs::symlink(&outside, jobs.join("external")).unwrap();
        std::fs::set_permissions(&jobs, std::fs::Permissions::from_mode(0o500)).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&jobs)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o500
        );
        w.root.clone()
    };
    assert!(
        !root.exists(),
        "World::drop must remove read-only fixtures before TempDir drops: {}",
        root.display()
    );
    assert_eq!(
        std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
        0o500
    );
    assert_eq!(
        std::fs::read_to_string(outside.join("kept")).unwrap(),
        "yes"
    );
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

/// BUILD-19 & BUILD-20 scripted remote takeover suite (docs/build.md §2b, hgl-ai#779).
mod remote_takeover {
    use super::*;
    use std::collections::BTreeSet;

    use hgl_ai_build::exec::HostError;
    use hgl_ai_build::exec::ssh::{OwnerMarker, RemoteContainer, RemoteRecord};

    const HELPER_ENV: &str = "HGL_AI_PROXY_TAKEOVER_HELPER";
    const WATCHDOG: Duration = Duration::from_secs(120);

    fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
        let end = Instant::now() + WATCHDOG;
        while !f() {
            assert!(Instant::now() < end, "waited too long for {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn read_pid(file: &Path) -> u32 {
        wait_until(&format!("pid in {}", file.display()), || {
            std::fs::read_to_string(file).is_ok_and(|t| t.trim().parse::<u32>().is_ok())
        });
        std::fs::read_to_string(file)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    fn signal_pid(pid: u32, sig: i32) {
        if let Ok(p) = procs::Process::open(pid) {
            let _ = p.signal(sig);
        }
    }

    /// Ensures any process spawned by a test is killed on drop (including panic unwind).
    struct KillOnDrop(Vec<u32>);
    impl KillOnDrop {
        fn new() -> Self {
            Self(Vec::new())
        }
        fn push(&mut self, pid: u32) {
            self.0.push(pid);
        }
    }
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            for &p in &self.0 {
                signal_pid(p, libc::SIGCONT);
                signal_pid(p, libc::SIGKILL);
            }
        }
    }

    fn direct_ssh(
        w: &World,
        label: &str,
        program: PathBuf,
        dialect: Dialect,
        owner: OwnerMarker,
    ) -> (Arc<Conn>, Ssh) {
        direct_ssh_at(w, &w.state, label, program, dialect, owner)
    }

    /// [`direct_ssh`] over the fake ssh state directory `state`: a second state directory
    /// reaches the same remote with its own `path` shims.
    fn direct_ssh_at(
        w: &World,
        state: &Path,
        label: &str,
        program: PathBuf,
        dialect: Dialect,
        owner: OwnerMarker,
    ) -> (Arc<Conn>, Ssh) {
        let conn = Conn::direct(
            label,
            state.to_str().unwrap(),
            program,
            &w.socket_path,
            dialect,
        )
        .unwrap();
        conn.connect().unwrap();
        let ex = Ssh::new(
            Platform::Windows,
            dialect,
            w.remote.to_str().unwrap(),
            BTreeMap::new(),
            conn.clone(),
        )
        .with_owner(owner);
        (conn, ex)
    }

    /// r25 on #1851: an older jobs directory that cannot be listed stops neither the other
    /// generations nor the report.
    #[test]
    fn clean_all_goes_on_past_a_jobs_directory_it_cannot_list() {
        use std::os::unix::fs::PermissionsExt;
        let w = World::new();
        if w.conn().is_none() {
            return;
        }
        let older = ["jobs", "jobs.1"].map(|d| w.remote.join(d));
        for dir in &older {
            std::fs::create_dir_all(dir.join("20261126-000000-000000")).unwrap();
        }
        let owner = OwnerMarker {
            locks: 100,
            generation: 1,
        };
        let (_, ex) = direct_ssh(&w, "win1-list", fake_ssh(), Dialect::Posix, owner);
        let generation = ex
            .take_over(&Cancel::default())
            .unwrap()
            .generation
            .unwrap();
        assert!(generation > 1, "{generation}");
        let finished = PathBuf::from(ex.jobs_dir()).join("20261127-000000-000000");
        std::fs::create_dir_all(&finished).unwrap();
        let mode = |m: u32| {
            for dir in &older {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(m)).unwrap();
            }
        };
        mode(0o000);
        if std::fs::read_dir(&older[0]).is_ok() {
            // Permissions do not hold (root): nothing to test.
            mode(0o755);
            return;
        }
        // A job still in use: an unlisted directory is not removed whole.
        let keep = BTreeSet::from(["20261128-000000-000000".to_string()]);
        let cleaned = ex.clean_all(&keep);
        mode(0o755);
        let why = format!("{:?}", cleaned.unwrap_err());
        for dir in &older {
            assert!(
                why.contains(&format!("listing {}:", dir.display())),
                "{why}"
            );
        }
        assert!(!finished.exists(), "{why}");
    }

    /// Child-process helper for [`a_paused_proxy_is_taken_over_and_its_kill_and_cleanup_exit_on_the_marker_check`].
    /// Does nothing in an ordinary test run.
    #[test]
    fn helper() {
        let Ok(mode) = std::env::var(HELPER_ENV) else {
            return;
        };
        assert_eq!(mode, "paused-proxy");
        let state = PathBuf::from(std::env::var_os("HGL_AI_HELPER_STATE").unwrap());
        let remote = PathBuf::from(std::env::var_os("HGL_AI_HELPER_REMOTE").unwrap());
        let origin = std::env::var("HGL_AI_HELPER_ORIGIN").unwrap();
        let head = std::env::var("HGL_AI_HELPER_HEAD").unwrap();
        let pidfile = PathBuf::from(std::env::var_os("HGL_AI_HELPER_PIDFILE").unwrap());
        let report = PathBuf::from(std::env::var_os("HGL_AI_HELPER_REPORT").unwrap());
        let logs = PathBuf::from(std::env::var_os("HGL_AI_HELPER_LOGS").unwrap());

        let conn = Conn::direct(
            "win1",
            state.to_str().unwrap(),
            fake_ssh(),
            &logs,
            Dialect::Posix,
        )
        .unwrap();
        conn.connect().unwrap();
        let ex = Ssh::new(
            Platform::Windows,
            Dialect::Posix,
            remote.to_str().unwrap(),
            BTreeMap::new(),
            conn,
        )
        .with_owner(OwnerMarker {
            locks: 100,
            generation: 1,
        });
        ex.take_over(&Cancel::default()).unwrap();
        let ws = ex
            .prepare(&Checkout {
                author: hgl_ai_config::install::InstallProfile::legacy()
                    .builder_git
                    .clone(),
                train_base: Vec::new(),
                id: "20261207-100000-000001".into(),
                repo: "demo".into(),
                url: origin,
                head,
                base: None,
                issue: 0,
                shell: false,
                slot: None,
                worktree: None,
            })
            .unwrap();
        let script = format!("echo $$ > '{}'; exec sleep 600", pidfile.display());
        let step_res = ex.run_step(
            &ws,
            &step("hold", &script, Duration::from_secs(600)),
            &logs.join("p1-step.log"),
            &Cancel::default(),
        );
        // After SIGCONT (post-takeover): attempt cleanup, clean_all, git and a new step.
        let cleanup_err = format!("{:?}", ex.cleanup(&ws));
        let clean_all_err = format!("{:?}", ex.clean_all(&BTreeSet::new()));
        let git_err = format!("{:?}", ex.git(&ws.src, &["status"]));
        let late_step = ex.run_step(
            &ws,
            &step("late", "touch SHOULD_NOT_RUN", Duration::from_secs(30)),
            &logs.join("p1-late.log"),
            &Cancel::default(),
        );
        std::fs::write(
            &report,
            format!(
                "step_exit={:?}\ncleanup={cleanup_err}\nclean_all={clean_all_err}\ngit={git_err}\nlate_error={:?}\n",
                step_res.exit, late_step.error
            ),
        )
        .unwrap();
    }

    /// BUILD-20: a paused proxy (`SIGSTOP`) with a live child; a second proxy takes the
    /// remote before its first job; the first proxy's cleanup and kill commands exit on
    /// the marker check without touching the second proxy's files or live child.
    #[test]
    fn a_paused_proxy_is_taken_over_and_its_kill_and_cleanup_exit_on_the_marker_check() {
        let w = World::new();
        let mut guards = KillOnDrop::new();
        let logs = w.root.join("p1-logs");
        std::fs::create_dir_all(&logs).unwrap();
        let p1_pidfile = w.root.join("p1-child.pid");
        let report = w.root.join("p1-report.txt");

        let mut p1 = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "remote_takeover::helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(HELPER_ENV, "paused-proxy")
            .env("HGL_AI_HELPER_STATE", &w.state)
            .env("HGL_AI_HELPER_REMOTE", &w.remote)
            .env("HGL_AI_HELPER_ORIGIN", &w.origin)
            .env("HGL_AI_HELPER_HEAD", &w.head)
            .env("HGL_AI_HELPER_PIDFILE", &p1_pidfile)
            .env("HGL_AI_HELPER_REPORT", &report)
            .env("HGL_AI_HELPER_LOGS", &logs)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let p1_pid = p1.id();
        guards.push(p1_pid);

        let child_pid = read_pid(&p1_pidfile);
        guards.push(child_pid);
        assert!(pid_alive(child_pid), "proxy 1's remote child is alive");
        assert!(
            w.remote.join("owner/100.1").is_file(),
            "proxy 1 created its owner marker"
        );
        wait_until("proxy 1 record json", || {
            std::fs::read_dir(w.remote.join("records/100.1"))
                .ok()
                .is_some_and(|mut rd| {
                    rd.any(|e| {
                        e.ok()
                            .is_some_and(|f| f.path().extension().is_some_and(|x| x == "json"))
                    })
                })
        });

        // Pause proxy 1 while its remote child is live.
        signal_pid(p1_pid, libc::SIGSTOP);
        assert!(
            pid_alive(child_pid),
            "remote child keeps running while proxy 1 is paused"
        );

        // Proxy 2 takes over the remote before its first job.
        let (conn2, p2) = direct_ssh(
            &w,
            "win1-p2",
            fake_ssh(),
            Dialect::Posix,
            OwnerMarker {
                locks: 100,
                generation: 2,
            },
        );
        let t = p2.take_over(&Cancel::default()).unwrap();
        assert!(t.replaced, "sh remote replaces every root: {t:?}");
        assert_eq!(t.records, 1, "saw proxy 1's live record: {t:?}");
        assert!(t.killed >= 1, "killed proxy 1's remote child: {t:?}");
        assert!(w.remote.join("owner/100.2").is_file());
        wait_until("proxy 1's remote child to exit after takeover", || {
            !pid_alive(child_pid)
        });
        assert!(
            !w.remote.join("records/100.1").exists(),
            "lower marker records drained"
        );

        // Proxy 2 starts its own checkout and live child in the new generation.
        let ws2 = p2.prepare(&w.checkout("20261207-100000-000002")).unwrap();
        let sentinel = Path::new(&ws2.src).join("proxy2-untouched.txt");
        std::fs::write(&sentinel, "proxy2\n").unwrap();
        let p2_pidfile = w.root.join("p2-child.pid");
        let p2_release = w.root.join("p2-release");
        let p2_script = format!(
            "echo $$ > '{}'; while [ ! -e '{}' ]; do sleep 0.05; done",
            p2_pidfile.display(),
            p2_release.display()
        );
        let p2_ws = ws2.clone();
        let p2_log = w.root.join("p2-step.log");
        let p2_cancel = Cancel::default();
        let p2_handle = std::thread::spawn({
            let p2_cancel = p2_cancel.clone();
            let p2_conn = conn2.clone();
            let p2_remote = w.remote.to_str().unwrap().to_string();
            move || {
                let ex = Ssh::new(
                    Platform::Windows,
                    Dialect::Posix,
                    &p2_remote,
                    BTreeMap::new(),
                    p2_conn,
                )
                .with_owner(OwnerMarker {
                    locks: 100,
                    generation: 2,
                });
                ex.run_step(
                    &p2_ws,
                    &step("p2", &p2_script, Duration::from_secs(120)),
                    &p2_log,
                    &p2_cancel,
                )
            }
        });
        let p2_child = read_pid(&p2_pidfile);
        guards.push(p2_child);
        assert!(pid_alive(p2_child));

        // Resume proxy 1: its cleanup, clean_all, git and late step must exit on the marker check.
        signal_pid(p1_pid, libc::SIGCONT);
        wait_until("proxy 1 helper exits", || {
            p1.try_wait().ok().flatten().is_some()
        });
        let rep = std::fs::read_to_string(&report).unwrap();
        assert!(
            rep.contains("cleanup=Err(Failed(\"remote ownership lost:"),
            "cleanup exited on marker check: {rep}"
        );
        assert!(
            rep.contains("clean_all=Err(Failed(\"remote ownership lost:"),
            "clean_all exited on marker check: {rep}"
        );
        assert!(
            rep.contains("git=Err(Failed(\"remote ownership lost:"),
            "git exited on marker check: {rep}"
        );
        assert!(
            rep.contains("late_error=Some(\"remote ownership lost:"),
            "late step exited on marker check: {rep}"
        );

        // Also prove directly that proxy 1's guarded kill command exits on the marker check
        // without killing a live child: start a fresh proxy 1b with owner 100.3, advance
        // the marker to 100.4 while 100.3's step is running, then cancel proxy 1b.
        std::fs::write(&p2_release, "").unwrap();
        let r2 = p2_handle.join().unwrap();
        assert_eq!(r2.exit, Some(0), "proxy 2's step was untouched: {r2:?}");
        assert_eq!(
            std::fs::read_to_string(&sentinel).unwrap(),
            "proxy2\n",
            "proxy 2's checkout was untouched"
        );
        p2.cleanup(&ws2).unwrap();

        let (_, p3) = direct_ssh(
            &w,
            "win1-p3",
            fake_ssh(),
            Dialect::Posix,
            OwnerMarker {
                locks: 100,
                generation: 3,
            },
        );
        p3.take_over(&Cancel::default()).unwrap();
        let ws3 = p3.prepare(&w.checkout("20261207-100000-000003")).unwrap();
        let p3_pidfile = w.root.join("p3-child.pid");
        let p3_cancel = Cancel::default();
        let p3_thread = std::thread::spawn({
            let ws3 = ws3.clone();
            let cancel = p3_cancel.clone();
            let log = w.root.join("p3-step.log");
            let script = format!("echo $$ > '{}'; exec sleep 600", p3_pidfile.display());
            move || {
                p3.run_step(
                    &ws3,
                    &step("p3", &script, Duration::from_secs(120)),
                    &log,
                    &cancel,
                )
            }
        });
        let p3_child = read_pid(&p3_pidfile);
        guards.push(p3_child);
        assert!(pid_alive(p3_child));

        // Write higher marker 100.4 BEFORE cancelling p3: p3's guarded kill command MUST
        // exit on the marker check, leaving p3_child alive until p4's takeover kills it.
        std::fs::write(w.remote.join("owner/100.4"), "other-instance\n").unwrap();
        p3_cancel.cancel();
        let _r3 = p3_thread.join().unwrap();
        assert!(
            pid_alive(p3_child),
            "former holder's guarded kill exited on marker check and did not kill p3_child"
        );

        // Now proxy 4 (100.5) takes over and kills p3_child.
        let (_, p4) = direct_ssh(
            &w,
            "win1-p4",
            fake_ssh(),
            Dialect::Posix,
            OwnerMarker {
                locks: 100,
                generation: 5,
            },
        );
        let t4 = p4.take_over(&Cancel::default()).unwrap();
        assert!(t4.killed >= 1, "{t4:?}");
        wait_until("p3_child killed by proxy 4 takeover", || {
            !pid_alive(p3_child)
        });
    }

    /// BUILD-20: a lower marker created late (same or lower lock bucket) changes nothing:
    /// the late takeover is refused, and the current owner keeps serving unimpeded.
    #[test]
    fn a_lower_marker_created_late_changes_nothing() {
        let w = World::new();
        let mut guards = KillOnDrop::new();
        let (conn2, p2) = direct_ssh(
            &w,
            "win1-hi",
            fake_ssh(),
            Dialect::Posix,
            OwnerMarker {
                locks: 100,
                generation: 10,
            },
        );
        let t2 = p2.take_over(&Cancel::default()).unwrap();
        let gen2 = t2.generation.unwrap();
        let ws2 = p2.prepare(&w.checkout("20261207-101000-000001")).unwrap();
        let keep_file = Path::new(&ws2.src).join("keep.txt");
        std::fs::write(&keep_file, "owner-100.10\n").unwrap();

        let pidfile = w.root.join("p2-live.pid");
        let release = w.root.join("p2-live.release");
        let step_handle = std::thread::spawn({
            let ws2 = ws2.clone();
            let conn2 = conn2.clone();
            let remote = w.remote.to_str().unwrap().to_string();
            let log = w.root.join("p2-live.log");
            let script = format!(
                "echo $$ > '{}'; while [ ! -e '{}' ]; do sleep 0.05; done",
                pidfile.display(),
                release.display()
            );
            move || {
                let ex = Ssh::new(
                    Platform::Windows,
                    Dialect::Posix,
                    &remote,
                    BTreeMap::new(),
                    conn2,
                )
                .with_owner(OwnerMarker {
                    locks: 100,
                    generation: 10,
                });
                ex.run_step(
                    &ws2,
                    &step("live", &script, Duration::from_secs(120)),
                    &log,
                    &Cancel::default(),
                )
            }
        });
        let live_pid = read_pid(&pidfile);
        guards.push(live_pid);

        // Late lower markers: both 100.9 (numeric < 100.10!) and 99.999 (lower locks).
        for lower in [
            OwnerMarker {
                locks: 100,
                generation: 9,
            },
            OwnerMarker {
                locks: 99,
                generation: 999,
            },
        ] {
            let (_, late) = direct_ssh(&w, "win1-late", fake_ssh(), Dialect::Posix, lower);
            let err = late.take_over(&Cancel::default()).unwrap_err();
            assert!(
                matches!(err, HostError::Failed(ref s) if s.contains("remote ownership lost")),
                "late takeover for {lower:?} must be refused: {err:?}"
            );
            assert!(
                matches!(
                    late.clean_all(&BTreeSet::new()),
                    Err(HostError::Failed(ref s)) if s.contains("remote ownership lost")
                ),
                "late clean_all refused"
            );
        }

        // Current owner's live child, generation, files, and subsequent commands are untouched.
        assert!(pid_alive(live_pid), "owner 100.10's child stayed alive");
        assert_eq!(
            std::fs::read_to_string(w.remote.join("generation"))
                .unwrap()
                .trim()
                .parse::<u64>()
                .unwrap(),
            gen2
        );
        assert_eq!(
            std::fs::read_to_string(&keep_file).unwrap(),
            "owner-100.10\n"
        );
        assert!(p2.git(&ws2.src, &["rev-parse", "HEAD"]).unwrap().ok);
        std::fs::write(&release, "").unwrap();
        let r = step_handle.join().unwrap();
        assert_eq!(r.exit, Some(0), "{r:?}");
        p2.cleanup(&ws2).unwrap();
    }

    /// BUILD-20: lockless ordering proof without a remote lock:
    /// (a) a command that checks the marker JUST BEFORE the successor creates its marker
    ///     was already recorded and is seen and killed by the takeover;
    /// (b) a command that writes its record before and checks JUST AFTER the successor
    ///     creates its marker exits on the marker check without running its payload.
    #[test]
    fn a_command_checking_just_before_the_marker_is_seen_by_takeover_and_one_after_exits() {
        let w = World::new();
        let mut guards = KillOnDrop::new();

        // The checked-in `awk` (pauses after `hgl_hi` reads the owner) and `mv` (pauses after
        // writing `<nonce>.json` and BEFORE `hgl_hi` lists `owner/`) hooks, ahead of PATH
        // ONLY for proxies 1 and 3: the fake ssh's `path` file in a state directory of
        // their own, so they run the checked-in fake ssh too. The test writes no
        // executable: a script written and then run can fail to start with "text file
        // busy" when a concurrent test's fork holds its write descriptor (Linux; the "the
        // remote does not answer" flake, hgl-ai#1718).
        let hook_bin = shim_dir(&w, "hook-bin", "hook-shim", &["awk", "mv"]);
        let mode_file = hook_bin.join("mode");
        let reached_file = hook_bin.join("reached");
        let release_file = hook_bin.join("release");
        let hooked_state = w.root.join("winbox-hooked");
        std::fs::create_dir_all(&hooked_state).unwrap();
        std::fs::write(hooked_state.join("path"), hook_bin.display().to_string()).unwrap();

        // --- Case (a): command checks just BEFORE successor creates marker ---
        let (_, p1) = direct_ssh_at(
            &w,
            &hooked_state,
            "win1-race1",
            fake_ssh(),
            Dialect::Posix,
            OwnerMarker {
                locks: 100,
                generation: 1,
            },
        );
        p1.take_over(&Cancel::default()).unwrap();
        let ws1 = p1.prepare(&w.checkout("20261207-102000-000001")).unwrap();

        let payload_ran = w.root.join("payload-a-ran");
        std::fs::write(&mode_file, "after-check").unwrap();
        let t_a = std::thread::spawn({
            let ws1 = ws1.clone();
            let log = w.root.join("race-a.log");
            let payload_ran = payload_ran.clone();
            move || {
                p1.run_step(
                    &ws1,
                    &step(
                        "race-a",
                        &format!("touch '{}'", payload_ran.display()),
                        Duration::from_secs(60),
                    ),
                    &log,
                    &Cancel::default(),
                )
            }
        });
        // Wait until `hgl_hi` already read `100.1` and is frozen right before returning it.
        let awk_pid = read_pid(&reached_file);
        guards.push(awk_pid);

        // Proxy 2 (100.2) now creates its marker and runs takeover: MUST see proxy 1's
        // record (written before `hgl_hi`) and kill its session before payload runs!
        let (_, p2) = direct_ssh(
            &w,
            "win1-race2",
            fake_ssh(),
            Dialect::Posix,
            OwnerMarker {
                locks: 100,
                generation: 2,
            },
        );
        let t = p2.take_over(&Cancel::default()).unwrap();
        assert_eq!(
            t.records, 1,
            "takeover saw the command that checked before marker: {t:?}"
        );
        assert!(
            t.killed >= 1,
            "takeover killed that command's session: {t:?}"
        );
        wait_until("frozen command killed by takeover", || !pid_alive(awk_pid));
        let _ = t_a.join().unwrap();
        assert!(
            !payload_ran.exists(),
            "killed before payload could run after passing check"
        );

        // --- Case (b): command writes record before, checks just AFTER marker ---
        let _ = std::fs::remove_file(&reached_file);
        let _ = std::fs::remove_file(&release_file);
        let _ = std::fs::remove_file(&mode_file);
        let (_, p3) = direct_ssh_at(
            &w,
            &hooked_state,
            "win1-race3",
            fake_ssh(),
            Dialect::Posix,
            OwnerMarker {
                locks: 100,
                generation: 3,
            },
        );
        p3.take_over(&Cancel::default()).unwrap();
        let ws3 = p3.prepare(&w.checkout("20261207-102000-000002")).unwrap();

        let payload_b_ran = w.root.join("payload-b-ran");
        std::fs::write(&mode_file, "before-check").unwrap();
        let t_b = std::thread::spawn({
            let ws3 = ws3.clone();
            let log = w.root.join("race-b.log");
            let payload_b_ran = payload_b_ran.clone();
            move || {
                p3.run_step(
                    &ws3,
                    &step(
                        "race-b",
                        &format!("touch '{}'", payload_b_ran.display()),
                        Duration::from_secs(60),
                    ),
                    &log,
                    &Cancel::default(),
                )
            }
        });
        let awk_pid_b = read_pid(&reached_file);
        guards.push(awk_pid_b);
        // Record is already on disk before the check ran.
        assert!(
            std::fs::read_dir(w.remote.join("records/100.3"))
                .unwrap()
                .next()
                .is_some(),
            "record was written before owner check"
        );
        // Successor creates marker 100.4 while command is paused right before checking.
        std::fs::write(w.remote.join("owner/100.4"), "successor\n").unwrap();
        std::fs::write(&release_file, "").unwrap();
        let r_b = t_b.join().unwrap();
        assert!(
            r_b.error
                .as_deref()
                .is_some_and(|e| e.contains("remote ownership lost")),
            "command checking after marker must exit fenced: {r_b:?}"
        );
        assert!(!payload_b_ran.exists(), "fenced command never ran payload");
        assert!(
            std::fs::read_dir(w.remote.join("records/100.3"))
                .map(|mut rd| rd.next().is_none())
                .unwrap_or(true),
            "fenced command removed its own unused record"
        );
    }

    /// BUILD-19 & #999: on an `sh` remote, takeover replaces every root (`jobs.<n>`,
    /// `clone.<n>`, and B1 build slots), so a hidden worker that escaped the session and
    /// cleared its environment writes into the replaced root while the successor's root
    /// and slot are untouched. `build shell` is neither recorded nor killed and its
    /// `clones/` and `shells/` stay untouched.
    #[test]
    fn sh_remote_takeover_replaces_every_root_and_slot_and_leaves_build_shell_alone() {
        let w = World::new();
        let mut guards = KillOnDrop::new();
        let (_, p1) = direct_ssh(
            &w,
            "win1-s1",
            fake_ssh(),
            Dialect::Posix,
            OwnerMarker {
                locks: 100,
                generation: 1,
            },
        );
        let t1 = p1.take_over(&Cancel::default()).unwrap();
        let gen1 = t1.generation.unwrap();

        // Start an unrecorded `build shell` checkout (under `shells/` + `clones/`) and a
        // live process reading it.
        let unrec_conn = Conn::direct(
            "win1-shell",
            w.state.to_str().unwrap(),
            fake_ssh(),
            &w.socket_path,
            Dialect::Posix,
        )
        .unwrap();
        unrec_conn.connect().unwrap();
        let shell_ex = Ssh::new(
            Platform::Windows,
            Dialect::Posix,
            w.remote.to_str().unwrap(),
            BTreeMap::new(),
            unrec_conn,
        );
        let mut shell_co = w.checkout("20261207-103000-shell1");
        shell_co.shell = true;
        let shell_ws = shell_ex.prepare(&shell_co).unwrap();
        assert!(shell_ws.src.contains("/shells/"));
        let mut shell_proc = Command::new("/bin/sh")
            .args(["-c", "exec sleep 600"])
            .current_dir(&shell_ws.src)
            .spawn()
            .unwrap();
        let shell_pid = shell_proc.id();
        guards.push(shell_pid);

        // Proxy 1 runs a step that leaves an escaped worker (new session + `env -i`)
        // poised to write into its old checkout path once released.
        let ws1 = p1.prepare(&w.checkout("20261207-103000-000001")).unwrap();
        let worker_pidfile = w.root.join("hidden.pid");
        let worker_go = w.root.join("hidden.go");
        let worker_done = w.root.join("hidden.done");
        let escaped = format!(
            "'{helper}' __remote-helper session /usr/bin/env -i /bin/sh -c \
             'echo $$ > \"$1\"; while [ ! -e \"$2\" ]; do sleep 0.05; done; mkdir -p \"$3\"; echo late > \"$3/poison\"; touch \"$4\"' \
             sh '{}' '{}' '{}' '{}' >/dev/null 2>&1 & exit 0",
            worker_pidfile.display(),
            worker_go.display(),
            ws1.src,
            worker_done.display(),
            helper = env!("CARGO_BIN_EXE_hgl-ai-remote-helper"),
        );
        let r1 = p1.run_step(
            &ws1,
            &step("escape", &escaped, Duration::from_secs(60)),
            &w.root.join("escape.log"),
            &Cancel::default(),
        );
        assert_eq!(r1.exit, Some(0), "{r1:?}");
        let hidden_pid = read_pid(&worker_pidfile);
        guards.push(hidden_pid);
        assert!(pid_alive(hidden_pid), "hidden worker escaped session");

        // Proxy 2 takes over: replaces every root (`gen2 > gen1`).
        let (_, p2) = direct_ssh(
            &w,
            "win1-s2",
            fake_ssh(),
            Dialect::Posix,
            OwnerMarker {
                locks: 100,
                generation: 2,
            },
        );
        let t2 = p2.take_over(&Cancel::default()).unwrap();
        assert!(t2.replaced, "sh takeover always replaces roots: {t2:?}");
        let gen2 = t2.generation.unwrap();
        assert!(gen2 > gen1, "gen2={gen2} > gen1={gen1}");

        // `build shell` was neither recorded nor killed; clean_all leaves shells/ and clones/.
        assert!(pid_alive(shell_pid), "build shell was not killed");
        p2.clean_all(&BTreeSet::new()).unwrap();
        assert!(
            Path::new(&shell_ws.src).is_dir(),
            "build shell directory kept"
        );
        assert!(
            w.remote.join("clones/demo/HEAD").is_file(),
            "build shell's clones/ kept"
        );
        assert!(
            !w.remote.join(format!("clone.{gen1}")).exists(),
            "older generation clone removed"
        );

        // Proxy 2 checks out the SAME build id in its new generation.
        let ws2 = p2.prepare(&w.checkout("20261207-103000-000001")).unwrap();
        assert_ne!(ws2.src, ws1.src, "successor uses a fresh generation root");

        // Release the hidden worker: its late write lands in the replaced root, never in ws2.
        std::fs::write(&worker_go, "").unwrap();
        wait_until("hidden worker finished its late write", || {
            worker_done.is_file()
        });
        assert!(
            Path::new(&ws1.src).join("poison").is_file(),
            "late write landed in replaced root"
        );
        assert!(
            !Path::new(&ws2.src).join("poison").exists(),
            "successor checkout is untouched"
        );

        let _ = shell_proc.kill();
        let _ = shell_proc.wait();
        p2.cleanup(&ws2).unwrap();
    }

    /// BUILD-20: a recorded container id (`sid`) reused by an unrelated process is not
    /// signalled at takeover.
    #[test]
    fn a_reused_remote_session_id_is_not_signalled_at_takeover() {
        let w = World::new();
        let mut guards = KillOnDrop::new();

        // Start an unrelated process in its own session (no `HGL_AI_RECORD` env).
        let pidfile = w.root.join("unrelated.pid");
        let mut unrelated = Command::new(env!("CARGO_BIN_EXE_hgl-ai-remote-helper"))
            .args([
                "__remote-helper",
                "session",
                "/bin/sh",
                "-c",
                &format!("echo $$ > '{}'; exec sleep 600", pidfile.display()),
            ])
            .env_remove(hgl_ai_cap::container::NONCE_ENV)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let sid = read_pid(&pidfile);
        guards.push(sid);
        assert!(pid_alive(sid));

        // Fabricate a lower-marker record naming `sid` with a stale leader token and nonce.
        let nonce = "abcdef0123456789abcdef0123456789";
        let rdir = w.remote.join("records/100.1");
        std::fs::create_dir_all(&rdir).unwrap();
        std::fs::create_dir_all(w.remote.join("owner")).unwrap();
        std::fs::write(w.remote.join("owner/100.1"), "old\n").unwrap();
        let rec = RemoteRecord {
            nonce: nonce.into(),
            what: "step".into(),
            owner: "100.1".into(),
            container: RemoteContainer::Session {
                sid,
                leader: Some("p:999999999999".into()),
            },
            roots: vec![w.remote.join("jobs.1/x").display().to_string()],
        };
        std::fs::write(
            rdir.join(format!("{nonce}.json")),
            serde_json::to_vec(&rec).unwrap(),
        )
        .unwrap();

        let (_, p2) = direct_ssh(
            &w,
            "win1-reuse",
            fake_ssh(),
            Dialect::Posix,
            OwnerMarker {
                locks: 100,
                generation: 2,
            },
        );
        let t = p2.take_over(&Cancel::default()).unwrap();
        assert_eq!(t.records, 1, "{t:?}");
        assert_eq!(t.killed, 0, "must not signal unrelated process: {t:?}");
        assert!(
            pid_alive(sid),
            "unrelated process reusing the recorded session id stayed alive"
        );
        let _ = unrelated.kill();
        let _ = unrelated.wait();
    }

    fn write_exec(path: &Path, text: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn staged_helpers(w: &World) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(w.remote.join("bin"))
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    /// hgl-ai#1445: a POSIX remote needs neither Perl nor Python. Its startup stages the
    /// proxy's helper, refused for another system or machine; a recorded step reports its
    /// exit and its left worker is drained; a cancelled step is killed through its record;
    /// a successor's takeover kills the former holder's live session and fences it; a
    /// reconnect stages a helper the remote lost. Shims ahead of the remote's PATH record
    /// any interpreter call and fail it.
    #[test]
    fn a_posix_remote_runs_without_perl_or_python() {
        use std::os::unix::fs::PermissionsExt as _;
        let w = World::new();
        let mut guards = KillOnDrop::new();
        let shims = w.root.join("shims");
        std::fs::create_dir_all(&shims).unwrap();
        let used = w.root.join("interpreters");
        for name in ["perl", "python3", "python"] {
            write_exec(
                &shims.join(name),
                &format!("#!/bin/sh\necho \"$0\" >> '{}'\nexit 127\n", used.display()),
            );
        }
        std::fs::write(w.state.join("path"), shims.display().to_string()).unwrap();

        // Another system and machine: nothing is staged and the lane does not start.
        write_exec(
            &shims.join("uname"),
            "#!/bin/sh\ncase $1 in -s) echo Plan9 ;; *) echo mips ;; esac\n",
        );
        let owner1 = OwnerMarker {
            locks: 100,
            generation: 1,
        };
        let (_, p1) = direct_ssh(&w, "win1-np1", fake_ssh(), Dialect::Posix, owner1);
        let err = format!("{:?}", p1.take_over(&Cancel::default()).unwrap_err());
        assert!(err.contains("the remote is plan9/mips"), "{err}");
        assert_eq!(staged_helpers(&w), Vec::<String>::new());
        std::fs::remove_file(shims.join("uname")).unwrap();

        p1.take_over(&Cancel::default()).unwrap();
        let staged = staged_helpers(&w);
        assert_eq!(staged.len(), 1, "{staged:?}");
        assert!(staged[0].starts_with("hgl-ai-helper-"), "{staged:?}");
        let mode = std::fs::metadata(w.remote.join("bin").join(&staged[0]))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);

        // Exit reporting, and the drain of a worker left in the step's session.
        let ws1 = p1.prepare(&w.checkout("20261208-120000-000001")).unwrap();
        let worker = w.root.join("np-worker.pid");
        let script = format!("sleep 600 & echo $! > '{}'; exit 7", worker.display());
        let r = p1.run_step(
            &ws1,
            &step("leave", &script, Duration::from_secs(60)),
            &w.root.join("np-leave.log"),
            &Cancel::default(),
        );
        assert_eq!(r.exit, Some(7), "{r:?}");
        let wp = read_pid(&worker);
        guards.push(wp);
        wait_until("the left worker drained", || !pid_alive(wp));
        let records = w.remote.join("records/100.1");
        let left = std::fs::read_dir(&records).map_or(0, |d| d.count());
        assert_eq!(left, 0, "the step's record is removed");

        // A cancelled step is killed through its record.
        let held = w.root.join("np-held.pid");
        let cancel = Cancel::default();
        let r = std::thread::scope(|s| {
            let (c, f) = (cancel.clone(), held.clone());
            let watcher = s.spawn(move || {
                let pid = read_pid(&f);
                c.cancel();
                pid
            });
            let r = p1.run_step(
                &ws1,
                &step(
                    "hold",
                    &format!("echo $$ > '{}'; exec sleep 600", held.display()),
                    Duration::from_secs(600),
                ),
                &w.root.join("np-held.log"),
                &cancel,
            );
            let pid = watcher.join().unwrap();
            guards.push(pid);
            wait_until("the cancelled step killed", || !pid_alive(pid));
            r
        });
        assert!(r.stopped, "{r:?}");

        // A successor takes the remote while the former holder's step runs: its session is
        // killed and the former holder is refused from then on.
        let live = w.root.join("np-live.pid");
        let owner2 = OwnerMarker {
            locks: 100,
            generation: 2,
        };
        let (conn2, p2) = direct_ssh(&w, "win1-np2", fake_ssh(), Dialect::Posix, owner2);
        std::thread::scope(|s| {
            let running = s.spawn(|| {
                p1.run_step(
                    &ws1,
                    &step(
                        "live",
                        &format!("echo $$ > '{}'; exec sleep 600", live.display()),
                        Duration::from_secs(600),
                    ),
                    &w.root.join("np-live.log"),
                    &Cancel::default(),
                )
            });
            let lp = read_pid(&live);
            guards.push(lp);
            let t2 = p2.take_over(&Cancel::default()).unwrap();
            assert!(t2.killed >= 1 && t2.replaced, "{t2:?}");
            wait_until("the former holder's step killed", || !pid_alive(lp));
            let r = running.join().unwrap();
            assert_ne!(r.exit, Some(0), "{r:?}");
        });
        let late = p1.run_step(
            &ws1,
            &step("late", "touch SHOULD_NOT_RUN", Duration::from_secs(30)),
            &w.root.join("np-late.log"),
            &Cancel::default(),
        );
        let why = late.error.unwrap_or_default();
        assert!(why.starts_with("remote ownership lost:"), "{why}");
        assert!(!Path::new(&ws1.src).join("SHOULD_NOT_RUN").exists());

        // The remote loses its helper while the connection is down: the reconnected lane
        // stages it again before its next recorded command.
        std::fs::remove_dir_all(w.remote.join("bin")).unwrap();
        conn2.mark_down("the remote was reinstalled");
        conn2.connect().unwrap();
        let ws2 = p2.prepare(&w.checkout("20261208-120000-000002")).unwrap();
        assert_eq!(staged_helpers(&w), staged);
        let r = p2.run_step(
            &ws2,
            &step("ok", "exit 0", Duration::from_secs(60)),
            &w.root.join("np-ok.log"),
            &Cancel::default(),
        );
        assert_eq!(r.exit, Some(0), "{r:?}");

        assert!(
            !used.exists(),
            "an interpreter ran on the remote: {}",
            std::fs::read_to_string(&used).unwrap_or_default()
        );
    }

    /// hgl-ai#1445: `session` leads a new session, also when started as a session leader
    /// (sshd's child is one): then it waits for its child and reports the child's status.
    #[test]
    fn the_helper_session_leads_a_new_session_from_either_start() {
        use std::os::unix::process::CommandExt as _;
        let dir = tempfile::tempdir().unwrap();
        let mut guards = KillOnDrop::new();
        let helper = env!("CARGO_BIN_EXE_hgl-ai-remote-helper");
        for leader in [false, true] {
            let pidfile = dir.path().join(format!("child-{leader}.pid"));
            let mut cmd = Command::new(helper);
            cmd.args(["__remote-helper", "session", "/bin/sh", "-c"])
                .arg(format!("echo $$ > '{}'; exec sleep 600", pidfile.display()))
                .stdin(Stdio::null());
            if leader {
                // SAFETY: setsid is async-signal-safe and runs only in the child.
                unsafe {
                    cmd.pre_exec(|| {
                        if libc::setsid() < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
            let mut started = cmd.spawn().unwrap();
            guards.push(started.id());
            let child = read_pid(&pidfile);
            guards.push(child);
            let sid = procs::Process::open(child).unwrap().session().unwrap();
            assert_eq!(sid, child, "the child leads its session");
            // Exec'd in place, or a parent waiting in its own session.
            assert_eq!(child == started.id(), !leader);
            signal_pid(child, libc::SIGKILL);
            let status = started.wait().unwrap();
            if leader {
                assert_eq!(status.code(), Some(128 + libc::SIGKILL), "{status:?}");
            }
        }
        let token = Command::new(helper)
            .args(["__remote-helper", "token", &std::process::id().to_string()])
            .output()
            .unwrap();
        let own = procs::Process::open(std::process::id())
            .unwrap()
            .start_token()
            .unwrap();
        let prefix = if cfg!(target_os = "macos") { "u" } else { "p" };
        assert_eq!(
            String::from_utf8_lossy(&token.stdout).trim(),
            format!("{prefix}:{own}")
        );
    }

    /// BUILD-19 & #999: PowerShell (proving container: named Job Object) keeps roots and
    /// B1 build slots when all lower records' Job Objects prove empty, and replaces roots
    /// (leaving the stuck record on disk) when a Job Object fails to empty. Verified via
    /// a scripted PowerShell protocol stand-in driving `Ssh` (`Dialect::PowerShell`).
    #[test]
    fn powershell_remote_takeover_keeps_roots_when_job_objects_empty_and_replaces_when_stuck() {
        let w = World::new();
        let log_path = w.root.join("takeover.log");
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_env_filter("warn,hgl_ai_build::takeover=info")
            .with_writer(std::fs::File::create(&log_path).unwrap())
            .finish();
        // Use the builder's process-wide logging setup while proxy tests run in parallel.
        tracing::subscriber::set_global_default(subscriber).unwrap();
        // The Windows stand-in decodes our `-EncodedCommand` bootstrap, reads the UTF-8
        // PowerShell script from stdin, and executes the exact owner-marker / record /
        // generation / Job-Object protocol against `w.remote`.
        let fake_ps = windows_fake(
            &w,
            "fake-ps-ssh",
            "takeover-ssh",
            &[&w.remote, &w.root.join("stuck-jobs.txt")],
        );

        // Case A: lower marker 100.1 has a JobObject record that proves empty -> roots KEPT.
        let nonce_a = "11111111111111111111111111111111";
        let rdir1 = w.remote.join("records/100.1");
        std::fs::create_dir_all(&rdir1).unwrap();
        std::fs::create_dir_all(w.remote.join("owner")).unwrap();
        std::fs::write(w.remote.join("owner/100.1"), "old\n").unwrap();
        let rec_a = RemoteRecord {
            nonce: nonce_a.into(),
            what: "step".into(),
            owner: "100.1".into(),
            container: RemoteContainer::JobObject {
                name: format!(r"Local\hgl-ai-{nonce_a}"),
            },
            roots: vec![w.remote.join("jobs.1/a").display().to_string()],
        };
        std::fs::write(
            rdir1.join(format!("{nonce_a}.json")),
            serde_json::to_vec(&rec_a).unwrap(),
        )
        .unwrap();

        let (_, p2) = direct_ssh(
            &w,
            "win-ps2",
            fake_ps.clone(),
            Dialect::PowerShell,
            OwnerMarker {
                locks: 100,
                generation: 2,
            },
        );
        let t2 = p2.take_over(&Cancel::default()).unwrap();
        assert!(!t2.replaced, "proving Job Object keeps roots: {t2:?}");
        assert_eq!(t2.generation, Some(1));
        assert_eq!(t2.records, 1);
        assert_eq!(t2.killed, 1);
        assert!(!rdir1.exists(), "empty Job Object record removed");

        // Case B: lower marker 100.2 has a stuck JobObject that fails to empty -> roots REPLACED.
        let nonce_b = "22222222222222222222222222222222";
        let job_b = format!(r"Local\hgl-ai-{nonce_b}");
        std::fs::write(w.root.join("stuck-jobs.txt"), format!("{job_b}\n")).unwrap();
        let rdir2 = w.remote.join("records/100.2");
        std::fs::create_dir_all(&rdir2).unwrap();
        let rec_b = RemoteRecord {
            nonce: nonce_b.into(),
            what: "step".into(),
            owner: "100.2".into(),
            container: RemoteContainer::JobObject { name: job_b },
            roots: vec![w.remote.join("jobs.1/b").display().to_string()],
        };
        std::fs::write(
            rdir2.join(format!("{nonce_b}.json")),
            serde_json::to_vec(&rec_b).unwrap(),
        )
        .unwrap();

        let (_, p3) = direct_ssh(
            &w,
            "win-ps3",
            fake_ps.clone(),
            Dialect::PowerShell,
            OwnerMarker {
                locks: 100,
                generation: 3,
            },
        );
        let t3 = p3.take_over(&Cancel::default()).unwrap();
        assert!(t3.replaced, "stuck Job Object replaces roots: {t3:?}");
        assert_eq!(t3.generation, Some(2));
        assert_eq!(t3.records, 1);
        assert!(
            rdir2.join(format!("{nonce_b}.json")).is_file(),
            "stuck Job Object record stays for the next start"
        );

        // Case C: late lower marker 100.1 is refused without changing generation or owner/100.3.
        let (_, late) = direct_ssh(
            &w,
            "win-ps-late",
            fake_ps.clone(),
            Dialect::PowerShell,
            OwnerMarker {
                locks: 100,
                generation: 1,
            },
        );
        let err = late.take_over(&Cancel::default()).unwrap_err();
        assert!(
            matches!(err, HostError::Failed(ref s) if s.contains("remote ownership lost")),
            "{err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(w.remote.join("generation"))
                .unwrap()
                .trim(),
            "2"
        );

        // A failed generation write leaves the evidence needed to replace roots on retry.
        std::fs::remove_file(w.root.join("stuck-jobs.txt")).unwrap();
        let rdir3 = w.remote.join("records/100.3");
        std::fs::create_dir_all(&rdir3).unwrap();
        let malformed = rdir3.join("33333333333333333333333333333333.json");
        std::fs::write(&malformed, "{").unwrap();
        let fail = w.remote.join("fail-generation-write");
        std::fs::write(&fail, "").unwrap();
        let (_, p4) = direct_ssh(
            &w,
            "win-ps4",
            fake_ps,
            Dialect::PowerShell,
            OwnerMarker {
                locks: 100,
                generation: 4,
            },
        );
        let err = p4.take_over(&Cancel::default()).unwrap_err();
        assert!(
            matches!(err, HostError::Failed(ref why) if why.contains("writing remote generation")),
            "{err:?}"
        );
        assert!(malformed.exists());
        std::fs::remove_file(fail).unwrap();
        let t4 = p4.take_over(&Cancel::default()).unwrap();
        assert!(t4.replaced, "{t4:?}");
        assert_eq!(t4.generation, Some(3));
        assert!(!malformed.exists());

        let log = std::fs::read_to_string(log_path).unwrap();
        for (event, step) in [
            ("step finished", "creating remote owner marker"),
            ("step failed", "writing remote generation"),
            ("step finished", "writing remote generation"),
            ("step finished", "creating remote jobs root"),
        ] {
            assert!(
                log.lines().any(|line| {
                    line.contains("win-ps4")
                        && line.contains(event)
                        && line.contains(step)
                        && line.contains("elapsed=")
                }),
                "missing {event} for {step} with elapsed time: {log}"
            );
        }
    }

    /// End-to-end live NATS JetStream + `service::serve`: proxy 1 on host A starts a
    /// remote build whose child survives proxy 1's loss; proxy 2 on host B takes the
    /// label over, creates the higher `owner/<locks>.<generation>` marker, kills proxy
    /// 1's remote child, replaces roots, and serves the next build cleanly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cross_proxy_service_takeover_kills_former_child_and_serves_next_job() {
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
        let mut guards = KillOnDrop::new();

        // Pre-populate a surviving former-holder remote child and its lower owner marker
        // (with a lower lease generation than the real NATS lease proxy 2 will acquire).
        let pidfile = w.root.join("former-svc.pid");
        let nonce = "33333333333333333333333333333333";
        let mut former = Command::new(env!("CARGO_BIN_EXE_hgl-ai-remote-helper"))
            .args([
                "__remote-helper",
                "session",
                "/bin/sh",
                "-c",
                &format!("echo $$ > '{}'; exec sleep 600", pidfile.display()),
            ])
            .env(hgl_ai_cap::container::NONCE_ENV, nonce)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let former_pid = read_pid(&pidfile);
        guards.push(former_pid);
        assert!(pid_alive(former_pid));

        // Capture its real leader token via `hgl_ai_cap::procs` (matches `remote_owner`'s
        // `p:<starttime>` on Linux and `u:<uniqueid>` on macOS without invoking setuid `ps`).
        let tok = procs::Process::open(former_pid)
            .unwrap()
            .start_token()
            .unwrap();
        let leader = if cfg!(target_os = "macos") {
            format!("u:{tok}")
        } else {
            format!("p:{tok}")
        };
        std::fs::create_dir_all(w.remote.join("owner")).unwrap();
        std::fs::write(w.remote.join("owner/1.1"), "former\n").unwrap();
        let rdir = w.remote.join("records/1.1");
        std::fs::create_dir_all(&rdir).unwrap();
        let rec = RemoteRecord {
            nonce: nonce.into(),
            what: "step".into(),
            owner: "1.1".into(),
            container: RemoteContainer::Session {
                sid: former_pid,
                leader: Some(leader),
            },
            roots: vec![w.remote.join("jobs.1/old").display().to_string()],
        };
        std::fs::write(
            rdir.join(format!("{nonce}.json")),
            serde_json::to_vec(&rec).unwrap(),
        )
        .unwrap();

        let recipe = r#"
repo = "demo"
[[step]]
name = "ok"
run = 'test -f main.c'
time = "2m"
"#;
        store::recipe_put(&bus, recipe, None).await.unwrap();

        let mut cfg = hgl_ai_config::Config::new("proxy-b");
        cfg.paths.work_root = w.root.join("work-b").display().to_string();
        cfg.paths.data_dir = w.root.join("data-b").display().to_string();
        cfg.builder.local = false;
        // These tests count executions: identical jobs each run (BUILD-26 off).
        cfg.builder.dedupe = false;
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
            author: hgl_ai_config::install::InstallProfile::legacy()
                .builder_git
                .clone(),
            clone_url: Arc::new(move |_| origin.clone()),
            toolchains: vec!["git".into()],
            heartbeat: Duration::from_secs(1),
            verdict_write_denial: None,
            pr_ended: None,
            wait_for_outgoing: false,
            handover_timeout: None,
        };
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let mut svc = tokio::spawn(service::serve(bus.clone(), lanes, settings, stop_rx));

        // Proxy B starts, writes its higher `owner/<locks>.<gen>` marker, kills the
        // former remote child, and runs the queued build job cleanly.
        let (note, reply) = job("20261207-104000-aaaaaa", &w.head);
        bus.send(&note).await.unwrap();
        let r = receipt(
            &bus,
            &reply,
            "20261207-104000-aaaaaa",
            &w,
            Duration::from_secs(60),
            &mut svc,
        )
        .await;
        let s = store::parse_receipt(&r, "20261207-104000-aaaaaa").unwrap();
        assert_eq!(s.status, BuildStatus::Pass, "{s:?}");

        let _ = former.try_wait();
        wait_until("former child killed by proxy B takeover", || {
            let _ = former.try_wait();
            !pid_alive(former_pid)
        });
        assert!(!rdir.exists(), "former records drained");
        let markers: Vec<String> = std::fs::read_dir(w.remote.join("owner"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            markers.len(),
            1,
            "only proxy B's marker remains: {markers:?}"
        );
        let m = OwnerMarker::parse(&markers[0]).unwrap();
        assert!(
            m > OwnerMarker {
                locks: 1,
                generation: 1
            },
            "proxy B wrote a higher owner marker: {m:?}"
        );

        // Confirm B1 kept a warm slot on the first start; after a restart of the `sh`
        // proxy, takeover replaces every root and discards the old slot so the next build
        // runs cold in a fresh slot directory and the old slot is removed.
        let cache = w.remote.join("cargo-cache/windows");
        let first_slots: Vec<String> = std::fs::read_dir(&cache)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(first_slots.len(), 1, "B1 kept one slot: {first_slots:?}");

        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(60), svc)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        let lanes2 = service::lanes_with(&cfg, fake_ssh(), |label, alias, program, _, dialect| {
            Conn::new(label, alias, program, &w.socket_path, dialect)
        })
        .unwrap();
        let origin2 = w.origin.clone();
        let settings2 = Settings {
            author: hgl_ai_config::install::InstallProfile::legacy()
                .builder_git
                .clone(),
            clone_url: Arc::new(move |_| origin2.clone()),
            toolchains: vec!["git".into()],
            heartbeat: Duration::from_secs(1),
            verdict_write_denial: None,
            pr_ended: None,
            wait_for_outgoing: false,
            handover_timeout: None,
        };
        let (stop_tx2, stop_rx2) = tokio::sync::watch::channel(false);
        let mut svc2 = tokio::spawn(service::serve(bus.clone(), lanes2, settings2, stop_rx2));

        let (note2, reply2) = job("20261207-104000-bbbbbb", &w.head);
        bus.send(&note2).await.unwrap();
        let r2 = receipt(
            &bus,
            &reply2,
            "20261207-104000-bbbbbb",
            &w,
            Duration::from_secs(60),
            &mut svc2,
        )
        .await;
        let s2 = store::parse_receipt(&r2, "20261207-104000-bbbbbb").unwrap();
        assert_eq!(s2.status, BuildStatus::Pass, "{s2:?}");
        assert_eq!(
            s2.slot,
            Some(hgl_ai_proto::build::SlotUse::Cold),
            "sh restart replaced B1 slot: {s2:?}"
        );
        let second_slots: Vec<String> = std::fs::read_dir(&cache)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(second_slots.len(), 1, "{second_slots:?}");
        assert_ne!(
            second_slots[0], first_slots[0],
            "old B1 slot was discarded and replaced"
        );

        stop_tx2.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(60), svc2)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
