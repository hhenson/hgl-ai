//! BUILD-19 and BUILD-20 for the local executor (docs/build.md §2b, hgl-ai#778): every
//! child recorded, its container emptied when it ends, and a successor that takes the
//! executor over before it cleans. Real processes, and on Linux the user's systemd
//! (`systemd-run --user`): the integration tier only (hgl-ai#305). A former holder that
//! dies is this test binary started again as a helper and killed.

#![cfg(feature = "integration-tests")]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hgl_ai_build::exec::local::Local;
use hgl_ai_build::exec::record::{Container, Record, Records};
use hgl_ai_build::exec::{Cancel, Executor, StepSpec, Workspace};
use hgl_ai_cap::Method;
use hgl_ai_cap::procs;
use hgl_ai_tree::Git;

/// The helper's role, when this binary runs as a former holder.
const HELPER: &str = "HGL_AI_TAKEOVER_HELPER";
const HELPER_ROOT: &str = "HGL_AI_TAKEOVER_ROOT";
/// The outer bound of every wait here: a watchdog, never a timing assertion.
const WATCHDOG: Duration = Duration::from_secs(120);

/// The containers this host proves empty with: a slice on Linux, as a builder lane uses
/// them. A Linux host without the user's systemd fails here, named.
fn proving() -> Method {
    let m = Method::detect();
    if cfg!(target_os = "linux") {
        assert_eq!(
            m,
            Method::Scope,
            "these tests need `systemd-run --user` (the user's systemd)"
        );
    }
    m
}

fn lane(root: &Path, method: Method) -> Local {
    lane_with(root, method, Git::default())
}

fn lane_with(root: &Path, method: Method, git: Git) -> Local {
    // No `cargo` where the lane looks for one: a session lane provisions no toolchain.
    Local::new(root.to_path_buf(), BTreeMap::new(), git)
        .toolchain_host(root.join("no-tools").into_os_string(), None)
        .recorded_with(method)
        .unwrap()
}

/// A scripted `rustup` and its `cargo` proxy (a link to it): an install hangs while
/// `<lane>/install.hang` exists, `default` names the toolchain in `settings.toml`, and
/// `which`, `show active-toolchain` and `cargo --version` answer from `RUSTUP_HOME`.
const RUSTUP: &str = r#"#!/bin/sh
default() { sed -n 's/^default_toolchain = "\(.*\)"$/\1/p' "$RUSTUP_HOME/settings.toml" 2>/dev/null; }
full() { case "$1" in *-unknown-*) echo "$1";; *) echo "$1-x86_64-unknown-linux-gnu";; esac; }
if [ "$(basename "$0")" = cargo ]; then
  echo "cargo from $RUSTUP_HOME toolchain $(default)"; exit 0
fi
echo "$*" >> "$RUSTUP_HOME/calls"
lane=$(dirname "$RUSTUP_HOME")
case "$1 $2" in
"toolchain list") ls "$RUSTUP_HOME/toolchains" 2>/dev/null; exit 0;;
"toolchain install")
  if [ -e "$lane/install.hang" ]; then echo $$ > "$lane/install.pid"; exec sleep 600; fi
  t=$(full "$3"); mkdir -p "$RUSTUP_HOME/toolchains/$t"
  for c in rustc clippy rustfmt; do : > "$RUSTUP_HOME/toolchains/$t/component-$c"; done; exit 0;;
"component list")
  t=$(full "$5")
  for f in "$RUSTUP_HOME/toolchains/$t"/component-*; do [ -e "$f" ] && echo "${f##*/component-}-x86_64-unknown-linux-gnu"; done; exit 0;;
esac
case "$1" in
default)
  printf 'default_toolchain = "%s"\n' "$(full "$2")" > "$RUSTUP_HOME/settings.toml"; exit 0;;
which) echo "$RUSTUP_HOME/toolchains/$(default)/bin/$2"; exit 0;;
show) echo "$(default) (default)"; exit 0;;
esac
exit 1
"#;

/// A directory with the scripted `rustup` and `cargo`, and an empty host rustup home.
fn fake_rustup(dir: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = dir.join("tools");
    let host = dir.join("host-rustup");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&host).unwrap();
    std::fs::write(bin.join("rustup"), RUSTUP).unwrap();
    std::fs::set_permissions(bin.join("rustup"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("rustup", bin.join("cargo")).unwrap();
    (bin, host)
}

/// A session lane that provisions its rustup home with the scripted rustup.
fn toolchain_lane(root: &Path, bin: &Path, host: &Path, default: Option<&str>) -> Local {
    Local::new(root.to_path_buf(), BTreeMap::new(), Git::default())
        .toolchain_host(bin.as_os_str().to_owned(), Some(host.to_path_buf()))
        .rust_default(default.map(str::to_owned))
        .recorded_with(Method::Rlimit)
        .unwrap()
}

/// A step's environment with the scripted tools first on `PATH`.
fn with_tools(mut s: StepSpec, bin: &Path) -> StepSpec {
    let path = format!("{}:/usr/bin:/bin", bin.display());
    s.env.push(("PATH".into(), path));
    s
}

/// A job directory of `local`'s current generation, with its checkout directory.
fn job(local: &Local, id: &str) -> Workspace {
    let job = local.jobs_dir().join(id);
    for d in ["src", "build", "tmp"] {
        std::fs::create_dir_all(job.join(d)).unwrap();
    }
    Workspace {
        src: job.join("src").display().to_string(),
        build: job.join("build").display().to_string(),
        tmp: job.join("tmp").display().to_string(),
        job: Some(job.display().to_string()),
        clone: None,
        base_sha: None,
        slot: false,
    }
}

fn step(script: &str) -> StepSpec {
    StepSpec {
        cxx_seed: None,
        limit_slice: false,
        track_profile: false,
        slice: Default::default(),
        scratch: None,
        cargo: None,
        name: "s".into(),
        script: script.into(),
        cwd: ".".into(),
        env: Vec::new(),
        mem_bytes: 1 << 30,
        time: Duration::from_secs(600),
        address_limit: false,
        macos_debug: false,
    }
}

/// Until `f` holds, under the watchdog.
fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + WATCHDOG;
    while !f() {
        assert!(Instant::now() < end, "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn alive(pid: u32) -> bool {
    procs::get(pid).is_some_and(|p| !p.zombie)
}

fn pid_in(file: &Path) -> u32 {
    until(&format!("{}", file.display()), || {
        std::fs::read_to_string(file).is_ok_and(|t| t.trim().parse::<u32>().is_ok())
    });
    std::fs::read_to_string(file)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn kill(pid: u32) {
    if let Ok(p) = procs::Process::open(pid) {
        let _ = p.signal(libc::SIGKILL);
    }
}

fn record_files(root: &Path) -> usize {
    std::fs::read_dir(root.join("records"))
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                .count()
        })
        .unwrap_or(0)
}

/// A former holder: this binary again, running `mode` on a lane at `root` until it is
/// killed.
fn former_holder(mode: &str, root: &Path, envs: &[(&str, &Path)]) -> Child {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", "helper", "--nocapture", "--test-threads=1"])
        .env(HELPER, mode)
        .env(HELPER_ROOT, root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in envs {
        c.env(k, v);
    }
    c.spawn().unwrap()
}

/// What [`former_holder`] runs; nothing in an ordinary run.
#[test]
fn helper() {
    let Ok(mode) = std::env::var(HELPER) else {
        return;
    };
    let root = PathBuf::from(std::env::var_os(HELPER_ROOT).unwrap());
    let method = if mode.ends_with("session") {
        Method::Rlimit
    } else {
        Method::detect()
    };
    match mode.as_str() {
        // Git in `prepare`, its program one that waits (the fixture's `git`).
        "git-proving" | "git-session" => {
            let git = Git {
                program: PathBuf::from(std::env::var_os("HGL_AI_TAKEOVER_GIT").unwrap()),
                env: Vec::new(),
            };
            let local = lane_with(&root, method, git);
            let clone = local.clones_dir().join("demo");
            std::fs::create_dir_all(&clone).unwrap();
            let _ = local.git(
                &clone.display().to_string(),
                &["fetch", "--quiet", "origin"],
            );
        }
        // The lane's rustup home provisioned at its takeover, the install cut off.
        "provision-session" => {
            let bin = PathBuf::from(std::env::var_os("HGL_AI_TAKEOVER_BIN").unwrap());
            let host = PathBuf::from(std::env::var_os("HGL_AI_TAKEOVER_HOST").unwrap());
            let _ =
                toolchain_lane(&root, &bin, &host, Some("1.92.0")).take_over(&Cancel::default());
        }
        // A step that waits, cut off by the takeover.
        "step-session" | "step-proving" => {
            let local = lane(&root, method);
            let ws = job(&local, "20261207-000000-000001");
            let log = root.join("helper-step.log");
            let mark = std::env::var("HGL_AI_TAKEOVER_MARK").unwrap();
            let script = format!("echo $$ > '{mark}'; exec sleep 600");
            let _ = local.run_step(&ws, &step(&script), &log, &Cancel::default());
        }
        other => panic!("no helper mode {other}"),
    }
    // A former holder never gets here before it is killed.
    std::thread::sleep(WATCHDOG);
}

#[test]
fn an_admitted_step_limits_its_whole_slice_and_reaps_on_stop() {
    if !cfg!(target_os = "linux") {
        return;
    }
    assert!(
        hgl_ai_cap::container::step_slices_supported(),
        "needs a recorded cgroup slice under the user manager"
    );
    let dir = tempfile::tempdir().unwrap();
    let local = lane(&dir.path().join("builder"), Method::Scope);
    let ws = job(&local, "20261207-000000-000099");
    let worker = Path::new(&ws.src).join("worker");
    let log = dir.path().join("step.log");
    let mut spec = step(
        r#"set -eu
cg=$(sed -n 's/^0:://p' /proc/self/cgroup)
test "$(cat "/sys/fs/cgroup${cg%/*}/memory.max")" = 1073741824
sleep 600 & echo $! > worker
wait"#,
    );
    spec.limit_slice = true;
    let cancel = Cancel::default();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| local.run_step(&ws, &spec, &log, &cancel));
        until("step readiness or startup failure", || {
            worker.exists() || running.is_finished()
        });
        cancel.cancel();
        let result = running.join().unwrap();
        assert!(
            result.stopped,
            "{result:?}: {}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
        assert!(!alive(pid_in(&worker)));
    });
}

/// BUILD-20: on a proving container, a wrapper that completed by itself, having left a
/// background worker: the worker is killed, the record goes once the container is
/// empty, and the roots are kept across a restart.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Linux: a macOS lane's step runs under the builder-step profile; its profiled cases are exec::toolchain::live::mac"
)]
fn a_proving_container_kills_a_left_worker_and_keeps_the_roots() {
    let method = proving();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("builder");
    let local = lane(&root, method);
    let ws = job(&local, "20261207-000000-000002");
    let worker = dir.path().join("worker");
    let script = format!(
        "sleep 600 >/dev/null 2>&1 & echo $! > '{}'; exit 0",
        worker.display()
    );
    let log = dir.path().join("step.log");
    let r = local.run_step(&ws, &step(&script), &log, &Cancel::default());
    assert_eq!(r.exit, Some(0), "{r:?}");
    let pid = pid_in(&worker);
    assert!(!alive(pid), "the worker left in the container is killed");
    assert_eq!(
        record_files(&root),
        0,
        "the record goes with an empty container"
    );
    let generation = local.generation();
    let successor = lane(&root, method);
    let t = successor.take_over(&Cancel::default()).unwrap();
    if method == Method::Scope {
        assert!(!t.replaced, "{t:?}");
        assert_eq!(successor.generation(), generation, "the roots are kept");
        assert!(Path::new(&ws.src).is_dir());
    }
}

/// BUILD-20: on a session executor, a wrapper that completed by itself, having left a
/// worker that left the session and cleared its environment (invisible to any scan).
/// The successor replaces every root; the worker's late write lands in the replaced
/// root, and the successor's job directory is untouched.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Linux: a macOS lane's step runs under the builder-step profile; its profiled cases are exec::toolchain::live::mac"
)]
fn a_session_successor_replaces_the_root_a_hidden_worker_writes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("builder");
    let local = lane(&root, Method::Rlimit);
    let id = "20261207-000000-000003";
    let ws = job(&local, id);
    let (go, worker) = (dir.path().join("go"), dir.path().join("worker"));
    // A new session and `env -i`: out of the session, without the nonce (the remote
    // helper's `session`, as macOS has no `setsid` command).
    let script = format!(
        "'{helper}' __remote-helper session /usr/bin/env -i /bin/sh -c 'echo $$ > \"$1\"; while [ ! -e \"$2\" ]; do sleep 0.05; done; mkdir -p \"$3\"; echo late > \"$3/out\"' sh '{}' '{}' \"$PWD\" >/dev/null 2>&1 & exit 0",
        worker.display(),
        go.display(),
        helper = env!("CARGO_BIN_EXE_hgl-ai-remote-helper"),
    );
    let log = dir.path().join("step.log");
    let r = local.run_step(&ws, &step(&script), &log, &Cancel::default());
    assert_eq!(r.exit, Some(0), "{r:?}");
    let pid = pid_in(&worker);
    assert!(alive(pid), "a worker that left the session is not found");
    assert_eq!(record_files(&root), 0);

    // The former holder is gone. The start's order: takeover, cleanup (the former
    // generation goes as a whole), then the job.
    drop(local);
    let successor = lane(&root, Method::Rlimit);
    let t = successor.take_over(&Cancel::default()).unwrap();
    assert!(t.replaced, "{t:?}");
    successor.clean_all(&Default::default()).unwrap();
    assert!(!Path::new(ws.job.as_deref().unwrap()).exists());
    let next = job(&successor, id);
    assert_ne!(next.src, ws.src);
    std::fs::write(&go, b"").unwrap();
    let late = Path::new(&ws.src).join("out");
    until("the late write", || late.is_file());
    assert!(
        !Path::new(&next.src).join("out").exists(),
        "the successor's tree is untouched"
    );
    assert_eq!(std::fs::read_dir(&next.src).unwrap().count(), 0);
    kill(pid);
}

/// BUILD-20: the service killed while Git in `prepare` runs: the next start's takeover
/// does not return, and so does not reach `clean_all` or a job, while that Git lives.
/// Proving: the Git is killed and the roots are kept. A session: the Git is killed under
/// its own record, and every root is replaced.
#[test]
fn the_service_killed_during_git_leaves_no_git_past_the_takeover() {
    for (mode, method) in [("git-proving", proving()), ("git-session", Method::Rlimit)] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("builder");
        let (git, mark) = (dir.path().join("git"), dir.path().join("git.pid"));
        std::fs::write(
            &git,
            format!(
                "#!/bin/sh\necho $$ > '{}'\nexec sleep 600\n",
                mark.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut holder = former_holder(mode, &root, &[("HGL_AI_TAKEOVER_GIT", &git)]);
        let pid = pid_in(&mark);
        until("the record", || record_files(&root) == 1);
        holder.kill().unwrap();
        holder.wait().unwrap();
        assert!(alive(pid), "{mode}: the Git outlives its service");

        let successor = lane(&root, method);
        let t = successor.take_over(&Cancel::default()).unwrap();
        assert!(
            !alive(pid),
            "{mode}: no Git is alive past the takeover ({t:?})"
        );
        assert!(t.records == 1 && t.killed >= 1, "{mode}: {t:?}");
        assert_eq!(t.replaced, method == Method::Rlimit, "{mode}: {t:?}");
        assert_eq!(record_files(&root), 0, "{mode}");
        successor.clean_all(&Default::default()).unwrap();
    }
}

/// BUILD-20: a session command cut off by the takeover: killed under its own record
/// (its session and nonce), every root replaced.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Linux: a macOS lane's step runs under the builder-step profile; its profiled cases are exec::toolchain::live::mac"
)]
fn a_cut_off_session_step_is_killed_and_its_roots_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("builder");
    let mark = dir.path().join("step.pid");
    let mut holder = former_holder("step-session", &root, &[("HGL_AI_TAKEOVER_MARK", &mark)]);
    let pid = pid_in(&mark);
    until("the record", || record_files(&root) == 1);
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(alive(pid));
    let successor = lane(&root, Method::Rlimit);
    let t = successor.take_over(&Cancel::default()).unwrap();
    assert!(!alive(pid), "{t:?}");
    assert!(t.replaced && t.killed >= 1, "{t:?}");
}

/// BUILD-20, two slots: one slot's step reads a shared directory while another slot's
/// command ends and its container is emptied: the reader is not signalled and finishes.
/// At a takeover, a `build shell` reading a root is not signalled; the former holder's
/// step is, under its own record only.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Linux: a macOS lane's step runs under the builder-step profile; its profiled cases are exec::toolchain::live::mac"
)]
fn only_a_commands_own_container_is_signalled() {
    let method = proving();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("builder");
    let shared = dir.path().join("fetch-cache");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("data"), b"dep").unwrap();
    let local = std::sync::Arc::new(lane(&root, method));
    let reader_ws = job(&local, "20261207-000000-000004");
    let go = dir.path().join("go");
    let reader = {
        let (local, ws, go, shared) =
            (local.clone(), reader_ws.clone(), go.clone(), shared.clone());
        let log = dir.path().join("reader.log");
        std::thread::spawn(move || {
            let script = format!(
                "cd '{}' && exec 3<data && while [ ! -e '{}' ]; do sleep 0.05; done; cat <&3",
                shared.display(),
                go.display()
            );
            local.run_step(&ws, &step(&script), &log, &Cancel::default())
        })
    };
    // The other slot's command, ending with a worker left reading the same directory.
    let other = job(&local, "20261207-000000-000005");
    let script = format!(
        "cd '{}' && (exec 3<data; sleep 600) & exit 0",
        shared.display()
    );
    let r = local.run_step(
        &other,
        &step(&script),
        &dir.path().join("other.log"),
        &Cancel::default(),
    );
    assert_eq!(r.exit, Some(0), "{r:?}");
    std::fs::write(&go, b"").unwrap();
    let r = reader.join().unwrap();
    assert_eq!(r.exit, Some(0), "the reader is not signalled: {r:?}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("reader.log")).unwrap(),
        "dep"
    );

    // A takeover beside a `build shell` reading a root: never recorded, never signalled.
    let mut shell = Command::new("/bin/sh")
        .args(["-c", "exec 3<data; exec sleep 600"])
        .current_dir(&shared)
        .spawn()
        .unwrap();
    let mark = dir.path().join("step.pid");
    let mode = if method == Method::Scope {
        "step-proving"
    } else {
        "step-session"
    };
    let mut holder = former_holder(mode, &root, &[("HGL_AI_TAKEOVER_MARK", &mark)]);
    let step_pid = pid_in(&mark);
    until("the record", || record_files(&root) == 1);
    holder.kill().unwrap();
    holder.wait().unwrap();
    let t = lane(&root, method).take_over(&Cancel::default()).unwrap();
    assert!(
        !alive(step_pid),
        "the former holder's step is killed: {t:?}"
    );
    assert!(alive(shell.id()), "build shell is left alone");
    kill(shell.id());
    let _ = shell.wait();
}

/// BUILD-20: a recorded container id reused by an unrelated process is not signalled: a
/// session id whose processes do not carry the record's nonce, and a slice that no
/// longer exists.
#[test]
fn a_reused_container_id_is_not_signalled() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("builder");
    // An unrelated session leader, as if it had the recorded session's id.
    let mut unrelated = Command::new("sleep");
    unrelated.arg("600").stdin(Stdio::null());
    use std::os::unix::process::CommandExt as _;
    // SAFETY: setsid is async-signal-safe and runs only in the child.
    unsafe {
        unrelated.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut unrelated = unrelated.spawn().unwrap();
    let sid = unrelated.id();
    let records = Records::new(root.join("records"));
    let roots = vec![root.join("jobs.1").display().to_string()];
    drop(
        records
            .create(Record {
                nonce: "0123456789abcdef0123456789abcdef".into(),
                what: "step".into(),
                owner: 1,
                container: Container::Session {
                    sid: Some(sid),
                    leader: None,
                },
                roots: roots.clone(),
            })
            .unwrap(),
    );
    drop(
        records
            .create(Record {
                nonce: "fedcba9876543210fedcba9876543210".into(),
                what: "git".into(),
                owner: 1,
                container: Container::Slice {
                    name: hgl_ai_cap::container::record_slice("fedcba9876543210fedcba9876543210"),
                },
                roots,
            })
            .unwrap(),
    );
    // One naming that session's leader with a start token not its own: a leader that
    // had the pid before.
    drop(
        records
            .create(Record {
                nonce: "00112233445566778899aabbccddeeff".into(),
                what: "step".into(),
                owner: 1,
                container: Container::Session {
                    sid: Some(sid),
                    leader: Some(procs::Process::open(sid).unwrap().start_token().unwrap() ^ 1),
                },
                roots: vec![root.join("jobs.1").display().to_string()],
            })
            .unwrap(),
    );
    let t = lane(&root, Method::Rlimit)
        .take_over(&Cancel::default())
        .unwrap();
    assert_eq!(t.records, 3, "{t:?}");
    assert_eq!(t.killed, 0, "{t:?}");
    assert!(alive(sid), "the unrelated process is not signalled");
    kill(sid);
    let _ = unrelated.wait();
}

/// BUILD-20: a takeover during a toolchain installation (the lane's rustup home being
/// provisioned at its start): the successor kills the install under its record,
/// provisions another `toolchain.<n>` under that root's own lock, and its first step
/// runs that root's toolchain (`rustup which`), not the interrupted one. The fetch cache
/// is another `fetch.<n>` too, and cleanup deletes the interrupted roots.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Linux: a macOS lane's step runs under the builder-step profile; its profiled cases are exec::toolchain::live::mac"
)]
fn a_takeover_during_a_toolchain_install_provisions_another_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("builder");
    let (bin, host) = fake_rustup(dir.path());
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("install.hang"), "").unwrap();
    let mut holder = former_holder(
        "provision-session",
        &root,
        &[
            ("HGL_AI_TAKEOVER_BIN", &bin),
            ("HGL_AI_TAKEOVER_HOST", &host),
        ],
    );
    let install = pid_in(&root.join("install.pid"));
    until("the install's record", || record_files(&root) == 1);
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(alive(install), "the install outlives its service");
    std::fs::remove_file(root.join("install.hang")).unwrap();
    let interrupted = Local::new(root.clone(), BTreeMap::new(), Git::default())
        .recorded_with(Method::Rlimit)
        .unwrap();
    let (old_toolchain, old_fetch) = (
        interrupted.toolchain_dir().unwrap(),
        interrupted.fetch_dir().unwrap(),
    );
    drop(interrupted);
    assert!(
        !old_toolchain.join("settings.toml").exists(),
        "the interrupted root has no default"
    );

    let successor = toolchain_lane(&root, &bin, &host, Some("1.92.0"));
    let t = successor.take_over(&Cancel::default()).unwrap();
    assert!(!alive(install), "the install is killed: {t:?}");
    assert!(t.replaced && t.killed >= 1, "{t:?}");
    let toolchain = successor.toolchain_dir().unwrap();
    assert_ne!(toolchain, old_toolchain);
    assert_ne!(successor.fetch_dir().unwrap(), old_fetch);
    assert!(
        toolchain.join(".hgl-ai-install.lock").exists(),
        "its own lock, inside it"
    );
    let calls = std::fs::read_to_string(toolchain.join("calls")).unwrap();
    assert!(
        calls
            .lines()
            .any(|l| l.starts_with("toolchain install 1.92.0 ")),
        "{calls}"
    );
    successor.clean_all(&Default::default()).unwrap();
    assert!(!old_toolchain.exists() && !old_fetch.exists());

    let ws = job(&successor, "20261207-000000-000006");
    let log = dir.path().join("which.log");
    let r = successor.run_step(
        &ws,
        &with_tools(step("rustup which rustc"), &bin),
        &log,
        &Cancel::default(),
    );
    assert_eq!(r.exit, Some(0), "{r:?}");
    let which = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        which.trim(),
        toolchain
            .join("toolchains/1.92.0-x86_64-unknown-linux-gnu/bin/rustc")
            .display()
            .to_string()
    );
}

/// BUILD-20: an unpinned checkout (a `Cargo.lock`, no `rust-toolchain`) on a fresh
/// toolchain root: the fetch's planning resolves, and the first step runs, with the
/// provisioned default. With none configured, the host's installed default is copied,
/// and a base component it lacks (`rustfmt`) is added to the copy (hgl-ai#778 r3 7180
/// F3), never to the host's.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Linux: a macOS lane's step runs under the builder-step profile; its profiled cases are exec::toolchain::live::mac"
)]
fn an_unpinned_checkout_on_a_fresh_root_uses_the_provisioned_default() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("builder");
    let (bin, host) = fake_rustup(dir.path());
    // The host's own default, installed there: copied into the lane's new root.
    let installed = host.join("toolchains/1.91.0-x86_64-unknown-linux-gnu/bin");
    std::fs::create_dir_all(&installed).unwrap();
    std::fs::write(installed.join("rustc"), "host rustc").unwrap();
    for c in ["rustc", "clippy"] {
        std::fs::write(installed.join(format!("../component-{c}")), "").unwrap();
    }
    std::fs::write(
        host.join("settings.toml"),
        "default_toolchain = \"1.91.0-x86_64-unknown-linux-gnu\"\n",
    )
    .unwrap();
    // What a cut-off copy left where the seed goes: a directory without write
    // permission, which a copy into it would nest the source under.
    let partial = root.join("toolchain.2/toolchains/1.91.0-x86_64-unknown-linux-gnu/stale");
    std::fs::create_dir_all(&partial).unwrap();
    std::fs::write(partial.join("file"), "").unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o500)).unwrap();
    let lane = toolchain_lane(&root, &bin, &host, None);
    let t = lane.take_over(&Cancel::default()).unwrap();
    assert!(t.replaced, "{t:?}");
    let toolchain = lane.toolchain_dir().unwrap();
    assert_eq!(toolchain, root.join("toolchain.2"));
    let copied = toolchain.join("toolchains/1.91.0-x86_64-unknown-linux-gnu");
    assert!(
        !copied.join("stale").exists(),
        "the partial copy went first"
    );
    assert!(
        !copied.join("1.91.0-x86_64-unknown-linux-gnu").exists(),
        "not nested"
    );
    assert_eq!(
        std::fs::read_to_string(
            toolchain.join("toolchains/1.91.0-x86_64-unknown-linux-gnu/bin/rustc")
        )
        .unwrap(),
        "host rustc"
    );
    let calls = std::fs::read_to_string(toolchain.join("calls")).unwrap();
    let tc = "1.91.0-x86_64-unknown-linux-gnu";
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        [
            "toolchain list".to_owned(),
            format!("component list --installed --toolchain {tc}"),
            format!(
                "toolchain install {tc} --profile minimal --no-self-update -c clippy -c rustfmt"
            ),
            "toolchain list".to_owned(),
            format!("component list --installed --toolchain {tc}"),
            format!("default {tc}"),
        ],
        "copied, then completed"
    );
    assert!(
        toolchain
            .join(format!("toolchains/{tc}/component-rustfmt"))
            .is_file()
    );
    assert!(
        !host
            .join(format!("toolchains/{tc}/component-rustfmt"))
            .exists()
    );
    assert!(
        host.join("toolchains/1.91.0-x86_64-unknown-linux-gnu/bin/rustc")
            .is_file(),
        "the host's is read only"
    );

    // The fetch's planning: `rustup show active-toolchain` in the lane's root.
    let ws = job(&lane, "20261207-000000-000007");
    std::fs::write(Path::new(&ws.src).join("Cargo.lock"), "version = 4\n").unwrap();
    let rust = hgl_ai_seatbelt::fetch_env::resolve_rust(
        dir.path(),
        Some(toolchain.canonicalize().unwrap()),
        &bin.join("cargo"),
        bin.as_os_str(),
        dir.path(),
        Duration::from_secs(60),
    )
    .unwrap();
    assert_eq!(
        rust.toolchain.as_deref(),
        Some("1.91.0-x86_64-unknown-linux-gnu")
    );
    let log = dir.path().join("cargo.log");
    let r = lane.run_step(
        &ws,
        &with_tools(step("cargo --version"), &bin),
        &log,
        &Cancel::default(),
    );
    assert_eq!(r.exit, Some(0), "{r:?}");
    assert_eq!(
        std::fs::read_to_string(&log).unwrap().trim(),
        format!(
            "cargo from {} toolchain 1.91.0-x86_64-unknown-linux-gnu",
            toolchain.display()
        )
    );
}

/// BUILD-19: a lane does not serve with toolchain state it does not own or cannot
/// provision: no `[builder] rust_default` and no default in the host's rustup home, a
/// default that is not a channel, or a toolchain root that is a link elsewhere.
#[test]
fn a_lane_refuses_unowned_or_unprovisioned_toolchain_state() {
    let dir = tempfile::tempdir().unwrap();
    let (bin, host) = fake_rustup(dir.path());
    let refused = |root: &Path, default: Option<&str>| {
        let e = toolchain_lane(root, &bin, &host, default)
            .take_over(&Cancel::default())
            .unwrap_err();
        format!("{e:?}")
    };
    let e = refused(&dir.path().join("a"), None);
    assert!(
        e.contains("does not serve")
            && e.contains("rust_default is not set")
            && e.contains("names no default"),
        "{e}"
    );
    let e = refused(&dir.path().join("b"), Some("--force"));
    assert!(e.contains("is not a channel"), "{e}");
    // The next generation's root, planted as a link to the host's rustup home.
    let root = dir.path().join("c");
    std::fs::create_dir_all(&root).unwrap();
    std::os::unix::fs::symlink(&host, root.join("toolchain.2")).unwrap();
    let e = refused(&root, Some("1.92.0"));
    assert!(e.contains("toolchain.2 is a link"), "{e}");
    assert!(
        !host.join("calls").exists(),
        "nothing ran in the host's rustup home"
    );
}

/// BUILD-19 on a session executor: a command that exits leaving a worker in its session
/// with no trace of its nonce (macOS shows no other process's environment): the worker
/// is killed before the leader is reaped, while the session id is still the leader's.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Linux: a macOS lane's step runs under the builder-step profile; its profiled cases are exec::toolchain::live::mac"
)]
fn a_session_commands_left_worker_is_killed_before_its_leader_is_reaped() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("builder");
    let local = lane(&root, Method::Rlimit);
    let ws = job(&local, "20261207-000000-000009");
    let worker = dir.path().join("worker");
    let script = format!(
        "/usr/bin/env -i /bin/sleep 600 >/dev/null 2>&1 & echo $! > '{}'; exit 0",
        worker.display()
    );
    let r = local.run_step(
        &ws,
        &step(&script),
        &dir.path().join("step.log"),
        &Cancel::default(),
    );
    assert_eq!(r.exit, Some(0), "{r:?}");
    let pid = pid_in(&worker);
    assert!(!alive(pid), "the worker left in the session is killed");
    assert_eq!(record_files(&root), 0);
}

/// hgl-ai#778 r3 F3: a session command's record is complete, its session and leader
/// named, before the command runs its first instruction: the gate lets it run only
/// once its owner has recorded them.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Linux: a macOS lane's step runs under the builder-step profile; its profiled cases are exec::toolchain::live::mac"
)]
fn a_session_command_runs_only_once_its_session_is_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("builder");
    let local = lane(&root, Method::Rlimit);
    let ws = job(&local, "20261207-000000-000010");
    let seen = dir.path().join("seen.json");
    let script = format!(
        "cat '{}/records/'\"$HGL_AI_RECORD\"'.json' > '{}'; echo $$ >> '{}.pid'",
        root.display(),
        seen.display(),
        seen.display()
    );
    let r = local.run_step(
        &ws,
        &step(&script),
        &dir.path().join("step.log"),
        &Cancel::default(),
    );
    assert_eq!(r.exit, Some(0), "{r:?}");
    let record: Record = serde_json::from_slice(&std::fs::read(&seen).unwrap()).unwrap();
    let pid: u32 = std::fs::read_to_string(format!("{}.pid", seen.display()))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    match record.container {
        Container::Session { sid, leader } => {
            assert_eq!(
                sid,
                Some(pid),
                "the step is its session's leader, as recorded"
            );
            assert!(leader.is_some(), "{record:?}");
        }
        other => panic!("{other:?}"),
    }
}

/// hgl-ai#778 r3 F3, Linux: a former holder's command still starting (a `systemd-run`
/// before its scope exists) carries the record's nonce: the takeover kills it before it
/// trusts the absent cgroup, so nothing of it runs in the kept roots.
#[cfg(target_os = "linux")]
#[test]
fn a_command_still_starting_is_killed_before_its_absent_cgroup_is_trusted() {
    proving();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("builder");
    let nonce = "0123456789abcdef0123456789abcdef";
    let (unit, slice) = hgl_ai_cap::container::record_scope(nonce);
    let records = Records::new(root.join("records"));
    drop(
        records
            .create(Record {
                nonce: nonce.into(),
                what: "git".into(),
                owner: 1,
                container: Container::Scope { unit, slice },
                roots: vec![root.join("clone.1").display().to_string()],
            })
            .unwrap(),
    );
    let mut starting = Command::new("sleep")
        .arg("600")
        .env(hgl_ai_cap::container::NONCE_ENV, nonce)
        .spawn()
        .unwrap();
    let t = lane(&root, Method::Scope)
        .take_over(&Cancel::default())
        .unwrap();
    assert!(t.killed >= 1, "{t:?}");
    assert!(
        !t.replaced,
        "proven empty once nothing of it is left: {t:?}"
    );
    let _ = starting.wait();
    assert_eq!(record_files(&root), 0);
}

/// hgl-ai#778 r3 7180 F4: every writable root of the lane's generation is checked at
/// the takeover, with or without rustup: a root planted as a link, or a file in a
/// root's place, and the lane does not serve before anything is made there.
#[test]
fn a_lane_refuses_a_writable_root_that_is_not_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    for (kind, plant) in [
        ("jobs.2", "link"),
        ("clone.2", "link"),
        ("fetch.2", "file"),
        ("stepcache.2", "link"),
        ("sources.2", "file"),
        ("records", "link"),
    ] {
        let root = dir.path().join(format!("lane-{kind}"));
        std::fs::create_dir_all(&root).unwrap();
        let at = root.join(kind);
        match plant {
            "link" => std::os::unix::fs::symlink(&elsewhere, &at).unwrap(),
            _ => std::fs::write(&at, "").unwrap(),
        }
        // No `cargo` where the lane looks: rustup plays no part.
        let lane = lane(&root, Method::Rlimit);
        let e = format!("{:?}", lane.take_over(&Cancel::default()).unwrap_err());
        let why = if plant == "link" {
            "is a link"
        } else {
            "is not a directory"
        };
        assert!(
            e.contains("does not serve") && e.contains(&format!("{kind} {why}")),
            "{kind}: {e}"
        );
        assert_eq!(
            std::fs::read_dir(&elsewhere).unwrap().count(),
            0,
            "{kind}: nothing made through it"
        );
    }
}

/// hgl-ai#778 r3 7203: a takeover provisioning the lane's rustup home stops at a
/// shutdown: its cancellation ends the install it waits on, and it returns at once,
/// refused, instead of holding the service's stop for the install's whole time.
#[test]
fn a_takeover_stops_its_provisioning_when_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("builder");
    let (bin, host) = fake_rustup(dir.path());
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("install.hang"), "").unwrap();
    let cancel = Cancel::default();
    let taking = {
        let (root, bin, host, cancel) = (root.clone(), bin.clone(), host.clone(), cancel.clone());
        std::thread::spawn(move || {
            toolchain_lane(&root, &bin, &host, Some("1.92.0")).take_over(&cancel)
        })
    };
    let install = pid_in(&root.join("install.pid"));
    assert!(alive(install));
    cancel.cancel();
    until("the takeover's end", || taking.is_finished());
    let e = format!("{:?}", taking.join().unwrap().unwrap_err());
    assert!(e.contains("stopped"), "{e}");
    assert!(!alive(install), "the install is stopped with it");
    assert_eq!(record_files(&root), 0, "and its record is gone");
}

/// hgl-ai#778 r3 7203: a builder that builds no Rust (`[builder] rust = false`, the
/// test rigs) owns and replaces its rustup home and names it to its steps, but seeds
/// and installs nothing there, even with rustup on the host and a default installed.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Linux: a macOS lane's step runs under the builder-step profile; its profiled cases are exec::toolchain::live::mac"
)]
fn a_lane_that_builds_no_rust_provisions_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("builder");
    let (bin, host) = fake_rustup(dir.path());
    let installed = host.join("toolchains/1.91.0-x86_64-unknown-linux-gnu/bin");
    std::fs::create_dir_all(&installed).unwrap();
    std::fs::write(
        host.join("settings.toml"),
        "default_toolchain = \"1.91.0-x86_64-unknown-linux-gnu\"\n",
    )
    .unwrap();
    let lane = toolchain_lane(&root, &bin, &host, None).rust(false);
    let t = lane.take_over(&Cancel::default()).unwrap();
    assert!(t.replaced, "{t:?}");
    let toolchain = lane.toolchain_dir().unwrap();
    assert!(toolchain.is_dir(), "owned and made");
    assert_eq!(
        std::fs::read_dir(&toolchain).unwrap().count(),
        0,
        "nothing seeded"
    );
    let ws = job(&lane, "20261207-000000-000011");
    let log = dir.path().join("env.log");
    let r = lane.run_step(
        &ws,
        &step("echo \"$RUSTUP_HOME\""),
        &log,
        &Cancel::default(),
    );
    assert_eq!(r.exit, Some(0), "{r:?}");
    assert_eq!(
        std::fs::read_to_string(&log).unwrap().trim(),
        toolchain.display().to_string()
    );
}
