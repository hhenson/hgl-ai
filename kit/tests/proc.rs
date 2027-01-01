//! v2's real-process tests of the process start (`crates/seats/src/proc.rs`, the
//! `integration-tests` feature), on the shared half. Each waits on the run's end.
#![cfg(all(unix, feature = "integration"))]

#[cfg(target_os = "macos")]
use hgl_ai_kit::adaptor::proc::testing::alive_when_lookup_is_denied as unseen;
use hgl_ai_kit::adaptor::proc::testing::{limits, marker, pids, sh};
use hgl_ai_kit::adaptor::proc::{
    CmdSpec, Ended, Masker, NOTE_TOKEN_ENV, alive, launch_masker, run,
};
use hgl_ai_kit::testing::hub_process::OwnedDir;

/// A helper that cannot be read counts against each run beside it: a test that starts one
/// holds this alone, and one that needs its run reaped shares it.
static HELPER: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

async fn run_plain(spec: &CmdSpec) -> hgl_ai_kit::adaptor::proc::Run {
    run(
        spec,
        &[],
        &Masker::default(),
        limits(),
        &marker("plain"),
        |_| {},
    )
    .await
}

/// hgl-ai#876 r5: the per-turn endpoint token is a bearer credential; a child that
/// echoes it to either stream must not put it in the captured output.
#[tokio::test]
async fn the_turn_note_token_is_masked_on_stdout_and_stderr() {
    let d = OwnedDir::new("kit-proc").unwrap();
    let token = "synthetic-turn-token-0123456789abcdef";
    let mut spec = sh(
        "echo \"out=$HGL_AI_NOTE_TOKEN\"; echo \"err=$HGL_AI_NOTE_TOKEN\" >&2",
        d.path(),
    );
    spec.env.push((NOTE_TOKEN_ENV.into(), token.into()));
    let masker = launch_masker(&spec, &[]);
    let mut got = Vec::new();
    let r = run(&spec, &[], &masker, limits(), &marker("token-mask"), |l| {
        got.push(l.to_string())
    })
    .await;
    assert_eq!(got, ["out=[redacted]"]);
    assert_eq!(r.stderr_tail.trim(), "err=[redacted]");
    assert!(!got.join("\n").contains(token));
    assert!(!r.stderr_tail.contains(token));
}

#[tokio::test]
async fn lines_exit_and_stderr() {
    let _none = HELPER.read().await;
    let d = OwnedDir::new("kit-proc").unwrap();
    let mut got = Vec::new();
    let script = "echo \"$FIRST_LINE\"; printf 'b\\nc'; echo oops >&2; exit 3";
    let r = run(
        &sh(script, d.path()),
        &[("FIRST_LINE", "a")],
        &Masker::default(),
        limits(),
        &marker("t1"),
        |l| got.push(l.to_string()),
    )
    .await;
    assert_eq!(got, ["a", "b", "c"]);
    assert_eq!(r.ended, Ended::Exited(3));
    assert_eq!(r.stderr_tail.trim(), "oops");
    assert!(r.reaped);
}

#[tokio::test]
async fn an_over_long_line_is_skipped_not_fatal() {
    let d = OwnedDir::new("kit-proc").unwrap();
    let mut got = Vec::new();
    let script = "echo before; head -c 50000 /dev/zero | tr '\\0' x; echo; echo after; head -c 5000 /dev/zero | tr '\\0' y";
    let r = run(
        &sh(script, d.path()),
        &[],
        &Masker::default(),
        limits(),
        &marker("t2"),
        |l| got.push(l.to_string()),
    )
    .await;
    assert_eq!(got, ["before", "after"]);
    assert_eq!(r.long_lines, 2);
    assert!(r.ended.success());
}

/// v2's helper was `sleep 60`; a helper that waits on a file that never ends needs no
/// sleep (hgl-ai#1941).
#[tokio::test]
async fn helpers_left_after_a_clean_exit_are_reaped() {
    let _none = HELPER.read().await;
    let d = OwnedDir::new("kit-proc").unwrap();
    let f = d.path().join("pids");
    let script = format!(
        "tail -f /dev/null </dev/null >/dev/null 2>&1 & echo $! > {}; exit 0",
        f.display()
    );
    let r = run_plain(&sh(&script, d.path())).await;
    assert!(r.ended.success() && r.reaped, "{r:?}");
    let pid = pids(&f)[0];
    assert!(!alive(pid), "{}", seen(pid));
}

/// What the system says of `pid`, for the message of a failed check.
fn seen(pid: i32) -> String {
    #[cfg(target_os = "macos")]
    let lookup = hgl_ai_kit::adaptor::proc::testing::lookup(pid);
    #[cfg(not(target_os = "macos"))]
    let lookup = "not made";
    // SAFETY: getpgid(2) only returns a number.
    let group = match unsafe { libc::getpgid(pid) } {
        -1 => Err(std::io::Error::last_os_error()),
        group => Ok(group),
    };
    format!("{pid}: lookup {lookup}, group {group:?}")
}

/// A child that runs until its stdin closes.
fn running_cat() -> std::process::Child {
    std::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

/// End a [`running_cat`] and wait until it has ended. It is left to be collected by the
/// caller.
fn end_uncollected(child: &mut std::process::Child) {
    drop(child.stdin.take());
    loop {
        // SAFETY: a zeroed siginfo_t is valid and waitid only writes it.
        let ended = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let flags = libc::WEXITED | libc::WNOWAIT;
            libc::waitid(libc::P_PID, child.id(), &mut info, flags)
        };
        if ended == 0 {
            return;
        }
        // Only a signal that interrupted the wait makes it again.
        let e = std::io::Error::last_os_error();
        assert_eq!(e.kind(), std::io::ErrorKind::Interrupted, "{e}");
    }
}

const PARENT: &str = "KIT_PROC_PARENT";

/// Not a test: with [`PARENT`] set, the parent of a `cat`, which it ends on the first line
/// of its stdin and collects on the second. It tells each step on stderr, where the test
/// harness writes nothing.
#[test]
fn parent_that_collects_late() {
    if std::env::var_os(PARENT).is_none() {
        return;
    }
    let mut told = std::io::stdin().lines();
    let mut child = running_cat();
    tell_test(&child.id().to_string());
    told.next();
    end_uncollected(&mut child);
    tell_test("ended");
    told.next();
    child.wait().unwrap();
}

/// A line on stderr, past the capture of the test harness.
fn tell_test(line: &str) {
    use std::io::Write as _;
    let mut stderr = std::io::stderr();
    writeln!(stderr, "{line}").unwrap();
}

/// hgl-ai#6130: a helper that a run ended is no child of this process, and it answers signal
/// 0 until init collects it. It is not alive, also where the lookup is refused; while it
/// runs it is.
#[test]
fn one_that_another_process_has_not_collected_is_not_alive() {
    use std::io::{BufRead as _, Write as _};
    let mut parent = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["parent_that_collects_late", "--exact"])
        .env(PARENT, "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut tell = parent.stdin.take().unwrap();
    let mut says = std::io::BufReader::new(parent.stderr.take().unwrap()).lines();
    let pid: i32 = says.next().unwrap().unwrap().parse().unwrap();
    assert!(alive(pid), "{}", seen(pid));
    #[cfg(target_os = "macos")]
    assert!(unseen(pid), "{}", seen(pid));

    writeln!(tell).unwrap();
    assert_eq!(says.next().unwrap().unwrap(), "ended");
    // SAFETY: signal 0 checks existence only.
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
    assert!(!alive(pid), "{}", seen(pid));
    #[cfg(target_os = "macos")]
    assert!(!unseen(pid), "{}", seen(pid));

    writeln!(tell).unwrap();
    assert!(parent.wait().unwrap().success());
}

/// A helper that a run ended is a zombie until init collects it, and it answers signal 0
/// until then (hgl-ai#3479).
#[test]
fn one_that_ended_and_is_not_collected_is_not_alive() {
    let mut child = running_cat();
    let pid = i32::try_from(child.id()).unwrap();
    assert!(alive(pid));
    end_uncollected(&mut child);
    // SAFETY: signal 0 checks existence only.
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
    assert!(!alive(pid));
    child.wait().unwrap();
}

/// hgl-ai#3618: where libproc refuses the lookup (the single-user Seatbelt profile), the
/// answer to signal 0 alone is not an end: a running child is alive, an ended one that is
/// not collected is not, and what is no child of this process runs while it has a group.
/// The lookup itself tells a running one, a zombie and a vanished PID apart where it is
/// allowed. Where it is refused, the test accepts `denied` from it and goes by the other
/// calls alone.
#[cfg(target_os = "macos")]
#[test]
fn a_denied_lookup_is_not_an_ended_process() {
    use hgl_ai_kit::adaptor::proc::testing::lookup;
    let mut child = running_cat();
    let pid = i32::try_from(child.id()).unwrap();
    // Under the single-user Seatbelt profile the lookup says `denied` of every process: what
    // it says is then no part of the test, which goes by the other calls alone.
    let says = |what: &str| {
        let seen = lookup(pid);
        assert!(seen == what || seen == "denied", "{seen} for {what}");
    };
    says("running");
    assert!(unseen(pid));
    // Not a child of this process, and it has a group: still there.
    assert!(unseen(
        i32::try_from(std::os::unix::process::parent_id()).unwrap()
    ));
    end_uncollected(&mut child);
    says("zombie");
    assert!(!unseen(pid) && !alive(pid));
    child.wait().unwrap();
    says("gone");
    assert!(!alive(pid));
}

#[tokio::test]
async fn spawn_failures_that_a_retry_cannot_fix() {
    let d = OwnedDir::new("kit-proc").unwrap();
    for program in ["/nonexistent/agent", "hgl-ai-no-such-agent"] {
        let spec = CmdSpec {
            program: program.into(),
            ..sh("true", d.path())
        };
        let r = run_plain(&spec).await;
        assert!(
            matches!(&r.ended, Ended::CannotStart(m) if m.contains("no such executable")),
            "{:?}",
            r.ended
        );
    }
    // One argument over the system's limit (Linux: 128 KiB; macOS: 1 MiB in all).
    let mut spec = sh("true", d.path());
    spec.args.push("x".repeat(4 << 20).into());
    let r = run_plain(&spec).await;
    assert!(
        matches!(&r.ended, Ended::CannotStart(m) if m.contains("too long")),
        "{:?}",
        r.ended
    );
    // A missing directory may be made again: retried.
    let r = run_plain(&sh("true", &d.path().join("gone"))).await;
    assert!(matches!(r.ended, Ended::SpawnFailed(_)), "{:?}", r.ended);
}

#[cfg(target_os = "linux")]
mod unreadable {
    //! A helper as `ssh-agent` is: in a session of its own, and closed to other processes
    //! of its user (hgl-ai#3038). It is this program, run again.
    use super::*;
    use hgl_ai_kit::adaptor::proc::{Limits, Since, TreeId, reap_since, started};
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    const READY: &str = "KIT_PROC_HELPER_READY";

    /// Not a test: the helper, where [`READY`] names the file that it opens once closed. It
    /// ends when it is killed.
    #[test]
    fn helper() {
        let Some(ready) = std::env::var_os(READY) else {
            return;
        };
        // SAFETY: changes only this process.
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) }, 0);
        std::fs::write(ready, std::process::id().to_string()).unwrap();
        if std::env::var_os("KIT_PROC_CHECK_PIPE").is_some() {
            use std::io::Write as _;
            // The test releases us only once run has returned, while we still hold stderr.
            std::fs::read("probe").unwrap();
            let closed = std::io::stderr()
                .write_all(b"probe")
                .is_err_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe);
            std::fs::write("result", closed.to_string()).unwrap();
        }
        loop {
            // SAFETY: waits for a signal in this helper.
            unsafe { libc::pause() };
        }
    }

    /// Whether this process may read any other of its user, a closed one too
    /// (`CAP_SYS_PTRACE`, the 19th): none is then unreadable, and there is nothing to test.
    fn reads_all() -> bool {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let caps = status.lines().find_map(|l| l.strip_prefix("CapEff:"));
        let caps = u64::from_str_radix(caps.unwrap().trim(), 16).unwrap();
        let all = caps & (1 << 19) != 0;
        if all {
            eprintln!("not run: with CAP_SYS_PTRACE every helper can be read");
        }
        all
    }

    /// Ends the helper that a test started.
    struct Helper(i32);

    impl Drop for Helper {
        fn drop(&mut self) {
            // SAFETY: kill(2) only sends a signal, to this test's own process.
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }

    fn command() -> Vec<std::ffi::OsString> {
        let exe = std::env::current_exe().unwrap();
        vec![exe.into(), "--exact".into(), "unreadable::helper".into()]
    }

    #[tokio::test]
    async fn one_that_a_run_left_is_not_reported_as_reaped() {
        if reads_all() {
            return;
        }
        let _alone = HELPER.write().await;
        let d = OwnedDir::new("kit-proc").unwrap();
        // The shell reads the pid from the pipe, so the run ends once the helper is closed.
        let script = "mkfifo ready probe result; setsid \"$@\" </dev/null >/dev/null & \
            read -r pid <ready; echo \"$pid\"";
        let mut spec = sh(script, d.path());
        spec.args.push("sh".into());
        spec.args.extend(command());
        spec.env.push((READY.into(), "ready".into()));
        spec.env.push(("KIT_PROC_CHECK_PIPE".into(), "yes".into()));
        let mut pid = None;
        let limits = Limits {
            kill_grace: Duration::ZERO,
            ..limits()
        };
        let m = marker("unreadable");
        let r = run(&spec, &[], &Masker::default(), limits, &m, |l| {
            pid = l.parse().ok();
        })
        .await;
        let helper = Helper(pid.expect("the helper's pid"));
        assert!(r.ended.success() && alive(helper.0), "{r:?}");
        assert!(!r.reaped);
        std::fs::write(d.path().join("probe"), b"check").unwrap();
        assert_eq!(
            std::fs::read_to_string(d.path().join("result")).unwrap(),
            "true",
            "the stderr reader survived cleanup"
        );
    }

    /// One that was there before the run is not of it, also where both started in one tick.
    #[tokio::test]
    async fn one_from_before_the_run_does_not_count() {
        if reads_all() {
            return;
        }
        let _alone = HELPER.write().await;
        let d = OwnedDir::new("kit-proc").unwrap();
        let ready = d.path().join("ready");
        let made = Command::new("mkfifo").arg(&ready).status().unwrap();
        assert!(made.success());
        let [program, args @ ..] = &command()[..] else {
            unreachable!()
        };
        let mut child = Command::new(program)
            .args(args)
            .env(READY, &ready)
            .process_group(0)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let helper = Helper(pid);
        assert_eq!(std::fs::read_to_string(&ready).unwrap(), pid.to_string());
        let at = started(pid).unwrap();
        let tree = TreeId {
            marker: Some(marker("before")),
            pgid: None,
        };
        let reaped = async |since: Option<(u64, &[i32])>| {
            let since = since.map(|(tick, before)| Since {
                tick,
                before: before.iter().copied().collect(),
            });
            reap_since(&tree, since.as_ref(), Duration::ZERO, Duration::ZERO).await
        };
        assert!(!reaped(Some((at, &[]))).await);
        assert!(reaped(Some((at, &[pid]))).await);
        // An older one had its number.
        assert!(!reaped(Some((at - 1, &[pid]))).await);
        assert!(reaped(Some((at + 1, &[]))).await && reaped(None).await);
        drop(helper);
        child.wait().unwrap();
    }
}

/// A service as its own process under a service manager (hgl-ai#4068).
#[cfg(target_os = "linux")]
mod ready {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::sync::Arc;

    use hgl_ai_kit::command::{self, Command, Done};
    use hgl_ai_kit::hub::memory::MemoryHub;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use hgl_ai_kit::{Service, Unit};

    struct Runs;
    impl Unit for Runs {}

    struct Serve;
    impl Command for Serve {
        fn unit(&self) -> &str {
            "sample"
        }
        fn version(&self) -> &str {
            "v1"
        }
        fn run(&self, ctx: &command::Ctx) -> anyhow::Result<Done> {
            // Neither this process's children nor a turn's environment has the socket.
            anyhow::ensure!(std::env::var_os("NOTIFY_SOCKET").is_none());
            anyhow::ensure!(!ctx.env.contains_key(std::ffi::OsStr::new("NOTIFY_SOCKET")));
            // A seat's unit builds this file too, with a Tokio that has this runtime only.
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(async {
                let hub = Arc::new(MemoryHub::scripted().0.connect("sample"));
                let running = Service::new("sample", "v1", hub).start(Runs).await?;
                running.join().await?;
                Ok(Done::new(serde_json::json!({}), ""))
            })
        }
    }

    /// The child: with `KIT_READY` set, it is that service until it is killed.
    #[test]
    fn kit_ready_service() {
        if std::env::var_os("KIT_READY").is_some() {
            let code = command::main(&Serve);
            panic!("the service ended: {code:?}");
        }
    }

    #[tokio::test]
    async fn a_service_tells_the_socket_of_its_environment_and_hands_it_to_no_child() {
        let dir = OwnedDir::new("kit-ready").unwrap();
        // By a descriptor of the directory: a socket's address holds about 100 bytes. The
        // tester's sandbox takes only a process's own `self/fd`, so the service inherits this
        // descriptor: a duplicate stays open across exec.
        let open = std::fs::File::open(dir.path()).unwrap();
        // SAFETY: `dup` takes a descriptor that `open` holds.
        let fd = unsafe { libc::dup(open.as_raw_fd()) };
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        // SAFETY: `fd` is open and nothing else owns it.
        let open = unsafe { OwnedFd::from_raw_fd(fd) };
        let name = format!("/proc/self/fd/{}/notify", open.as_raw_fd());
        let manager = tokio::net::UnixDatagram::bind(&name).unwrap();
        let mut service = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["ready::kit_ready_service", "--exact", "--nocapture"])
            .env("KIT_READY", "1")
            .env("NOTIFY_SOCKET", &name)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut buf = [0; 64];
        tokio::select! {
            n = manager.recv(&mut buf) => assert_eq!(&buf[..n.unwrap()], b"READY=1"),
            ended = service.wait() => panic!("the service ended first: {ended:?}"),
        }
        service.kill().await.unwrap();
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn session_leader_with_another_group() {
    use std::os::unix::process::CommandExt;
    if std::env::var_os("KIT_SESSION_LEADER").is_none() {
        return;
    }
    // Both processes stay alive until signalled or the test closes stdin.
    let mut child = std::process::Command::new("cat")
        .process_group(0)
        .spawn()
        .unwrap();
    tell_test(&child.id().to_string());
    child.wait().unwrap();
}

/// TEMPORARY, for the measurement of hgl-ai#7928 and not to land: unrelated processes that
/// start and end all the time while the sweep runs.
struct Churn {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    threads: Vec<std::thread::JoinHandle<u32>>,
    since: std::time::Instant,
}

impl Churn {
    fn start() -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let threads = (0..16)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut ended = 0;
                    while !stop.load(Ordering::Relaxed) {
                        if std::process::Command::new("true").status().is_ok() {
                            ended += 1;
                        }
                    }
                    ended
                })
            })
            .collect();
        Self {
            stop,
            threads,
            since: std::time::Instant::now(),
        }
    }
}

impl Drop for Churn {
    fn drop(&mut self) {
        use std::io::Write;
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let ended: u32 = self.threads.drain(..).filter_map(|t| t.join().ok()).sum();
        let mut load = [0f64; 3];
        // SAFETY: load has room for the three samples.
        unsafe { libc::getloadavg(load.as_mut_ptr(), 3) };
        // Not eprintln, which the harness holds back where the test passes.
        let _ = writeln!(
            std::io::stderr(),
            "churn: {ended} processes in {:?}, load {load:?}",
            self.since.elapsed()
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn cleanup_and_cancellation_reach_another_group() {
    use hgl_ai_kit::session::{Process, Session};
    use std::{
        io::{BufRead, BufReader},
        os::unix::process::CommandExt,
        process::{Command, Stdio},
        time::Duration,
    };
    let _alone = HELPER.write().await;
    let _churn = Churn::start();
    enum Cleanup {
        Explicit,
        Cancel,
        #[cfg(target_os = "macos")]
        Unreaped,
    }
    for cleanup in [
        Cleanup::Explicit,
        Cleanup::Cancel,
        #[cfg(target_os = "macos")]
        Cleanup::Unreaped,
    ] {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["session_leader_with_another_group", "--exact"])
            .env("KIT_SESSION_LEADER", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut child = cmd.spawn().unwrap();
        let input = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let worker: i32 = lines.next().unwrap().unwrap().parse().unwrap();
        // SAFETY: getpgid only returns the process group.
        assert_eq!(unsafe { libc::getpgid(worker) }, worker);
        assert_eq!(
            Process::open(worker as u32).unwrap().session().unwrap(),
            child.id()
        );
        let wait = Duration::from_secs(5);
        let grace = Duration::from_secs(1);
        let pin = || Session::pin(Process::open(child.id()).unwrap(), wait).unwrap();
        let begun = std::time::Instant::now();
        match cleanup {
            Cleanup::Explicit => pin().cleanup(grace).unwrap(),
            Cleanup::Cancel => drop(pin()),
            #[cfg(target_os = "macos")]
            Cleanup::Unreaped => {
                assert!(
                    Session::cleanup_unreaped(child.id(), Duration::ZERO, Duration::ZERO).is_err()
                );
                child.kill().unwrap();
                end_uncollected(&mut child);
                assert!(alive(worker));
                Session::cleanup_unreaped(child.id(), grace, wait).unwrap();
            }
        }
        let _ = std::io::Write::write_fmt(
            &mut std::io::stderr(),
            format_args!("cleanup took {:?}\n", begun.elapsed()),
        );
        assert!(!alive(worker), "{}", seen(worker));
        assert!(!alive(child.id() as i32));
        drop(input);
        child.wait().unwrap();
    }
}
