//! Process tests of the cap. The rlimit fallback is tested everywhere; the
//! Linux systemd scope only where `systemd-run --user --scope` works (else
//! skipped with the reason printed on Linux). Memory hogs re-run this binary
//! as a helper (`HGL_AI_CAP_TEST_HELPER`). Tests that go over a cap on purpose
//! (the kernel or the watchdog kills them, which a desktop reports as an
//! out-of-memory kill) run only with `HGL_AI_OOM_TESTS=1`, as CI sets it.

#![cfg(feature = "integration-tests")]

use std::io::{BufRead as _, Read};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use hgl_ai_cap::admission::Nested;
use hgl_ai_cap::{CapCommand, CapSpec, Method, STATUS_KILL, STATUS_TERM};

const HELPER: &str = "HGL_AI_CAP_TEST_HELPER";
const MIB: u64 = 1 << 20;

/// Its cgroup, and the memory limit of the slice that is in.
#[cfg(target_os = "linux")]
const WHERE: &str = r#"read -r cg < /proc/self/cgroup
read -r max < "/sys/fs/cgroup$(dirname "${cg#0::}")/memory.max"
printf '%s\nlimit %s\n' "$cg" "$max" >&2"#;

/// Not a test: the body of a helper process. `alloc:MIB:HOLD_MS` touches MIB of
/// memory and holds it; `tree:K:MIB:HOLD_MS` starts K such children.
#[test]
fn helper() {
    let Ok(mode) = std::env::var(HELPER) else {
        return;
    };
    let f: Vec<&str> = mode.split(':').collect();
    match f[..] {
        ["alloc", mib, hold] => {
            let n = mib.parse::<usize>().unwrap() << 20;
            let mut v: Vec<u8> = Vec::with_capacity(n);
            for i in (0..n).step_by(4096) {
                // SAFETY: within capacity; the page is touched so it is resident.
                unsafe { v.as_mut_ptr().add(i).write(1) };
            }
            std::thread::sleep(Duration::from_millis(hold.parse().unwrap()));
            std::hint::black_box(&v);
            std::process::exit(0);
        }
        // A cap inside the cap: `SIZE` for `alloc:MIB:0`, with the detected method.
        ["nested", size, mib] => {
            let spec = CapSpec::new(size.parse::<u64>().unwrap() << 20);
            let inner = helper_cmd(&format!("alloc:{mib}:0"));
            let argv: Vec<std::ffi::OsString> = std::iter::once(inner.get_program().to_owned())
                .chain(inner.get_args().map(|a| a.to_owned()))
                .collect();
            // The helper's own settings, as the environment carries them.
            inner.get_envs().for_each(|(k, v)| {
                // SAFETY: single-threaded at this point of the helper.
                unsafe {
                    match v {
                        Some(v) => std::env::set_var(k, v),
                        None => std::env::remove_var(k),
                    }
                }
            });
            let code = hgl_ai_cap::run(&spec, &argv).unwrap();
            std::process::exit(code);
        }
        ["tree", k, mib, hold] => {
            let kids: Vec<_> = (0..k.parse::<usize>().unwrap())
                .map(|_| helper_cmd(&format!("alloc:{mib}:{hold}")).spawn().unwrap())
                .collect();
            for mut c in kids {
                c.wait().unwrap();
            }
            std::process::exit(0);
        }
        // A scope run whose command exits 42: the test tells the two runs apart by
        // the status, so a fallback to `Method::Rlimit` shows as 42 instead of 143.
        ["run-with-scope", size] => {
            let spec = CapSpec::new(size.parse::<u64>().unwrap() << 20);
            let argv: Vec<std::ffi::OsString> = ["sh", "-c", "exit 42"]
                .into_iter()
                .map(Into::into)
                .collect();
            let code = hgl_ai_cap::run_with(&spec, Method::Scope, &argv).unwrap();
            std::process::exit(code);
        }
        // Holds a share of a scripted host until it is killed.
        #[cfg(target_os = "linux")]
        ["share", space] => {
            let _share = shared_host(space).admit(40 << 30, |_| ()).unwrap();
            // stderr: the harness writes on stdout.
            eprintln!("held");
            std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
            std::process::exit(0);
        }
        // An admitted cap of 1G runs the helper `INNER`.
        #[cfg(target_os = "linux")]
        ["admitted", space, ref inner @ ..] => {
            let inner = &inner.join(":");
            let share = shared_host(space).admit(1024 * MIB, |_| ()).unwrap();
            // SAFETY: single-threaded at this point of the helper.
            unsafe { std::env::set_var(HELPER, inner) };
            let me = helper_cmd(inner);
            let argv: Vec<std::ffi::OsString> = std::iter::once(me.get_program().to_owned())
                .chain(me.get_args().map(|a| a.to_owned()))
                .collect();
            let spec = CapSpec::new(1024 * MIB);
            let code = hgl_ai_cap::run_admitted(&spec, &argv, &share.admitted()).unwrap();
            std::process::exit(code);
        }
        // Inside an admitted cap: a larger cap's cgroup, then the credit for 600M that two
        // processes share.
        #[cfg(target_os = "linux")]
        ["within"] => {
            let argv = ["sh", "-c", WHERE].map(Into::into);
            hgl_ai_cap::run(&CapSpec::new(2048 * MIB), &argv).unwrap();
            let v = std::hint::black_box(vec![1u8; 600 << 20]);
            let share = std::env::var(hgl_ai_cap::SHARE_ENV).unwrap();
            assert!(share.ends_with("/slice"), "no slice was made: {share}");
            // The child ends when this process closes the pipe, also by a panic.
            let (mut reader, writer) = std::io::pipe().unwrap();
            // SAFETY: the child only reads, closes and exits.
            let child = unsafe { libc::fork() };
            assert!(child >= 0, "{}", std::io::Error::last_os_error());
            if child == 0 {
                drop(writer);
                let _ = reader.read(&mut [0]);
                // SAFETY: ends the child without the harness's exit handlers.
                unsafe { libc::_exit(0) };
            }
            let credit = hgl_ai_cap::admission::credit(&share).expect("its slice is found");
            eprintln!("credit {credit}");
            drop(writer);
            // SAFETY: the child is this process's own and not reaped yet.
            unsafe { libc::waitpid(child, std::ptr::null_mut(), 0) };
            drop(v);
            std::process::exit(0);
        }
        // Inside an admitted cap: leaves this many caps running behind it.
        #[cfg(target_os = "linux")]
        ["leaves", space, count] => {
            let leave = |_| {
                let mut left = helper_cmd(&format!("left:{space}"))
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                let lines = std::io::BufReader::new(left.stdout.take().unwrap()).lines();
                assert!(lines.map_while(Result::ok).any(|l| l.contains("joined")));
                left
            };
            let _left: Vec<_> = (0..count.parse::<u32>().unwrap()).map(leave).collect();
            std::process::exit(0);
        }
        // The cap it leaves: runs until stdin closes.
        #[cfg(target_os = "linux")]
        ["left", space] => {
            let var = |name| std::env::var(name).ok();
            let (share, slice) = (var(hgl_ai_cap::SHARE_ENV), var(hgl_ai_cap::SLICE_ENV));
            let host = shared_host(space);
            let nested = host.join(share.as_deref(), slice.as_deref(), |_| ());
            let argv = ["/bin/sh", "-c", "read -r _"].map(Into::into);
            let spec = CapSpec::new(64 * MIB);
            match nested.unwrap() {
                Nested::Inside(_held) => {
                    println!("joined");
                    hgl_ai_cap::run(&spec, &argv).unwrap();
                }
                Nested::Loose => {
                    let share = host.admit_now(30 << 30, |_| ()).unwrap();
                    println!("joined");
                    hgl_ai_cap::run_admitted(&spec, &argv, &share.admitted()).unwrap();
                }
                Nested::Outside => panic!("not in the outer cap"),
            }
            std::process::exit(0);
        }
        _ => panic!("unknown helper mode {mode}"),
    }
}

/// Whether the tests that go over a cap on purpose run here; says why not when they do not.
fn oom_tests(name: &str) -> bool {
    if std::env::var_os("HGL_AI_OOM_TESTS").is_some_and(|v| v == "1") {
        return true;
    }
    eprintln!(
        "skipped: {name} goes over a memory cap on purpose; set HGL_AI_OOM_TESTS=1 to run it"
    );
    false
}

// The helper is another libtest harness. Keep its partial "test helper ..."
// lines out of the parent results even when the helper is killed. CapCommand
// builds its own stdio, so it needs the same redirect as direct spawns.
fn capped_helper(spec: CapSpec, cmd: &Command) -> CapCommand {
    CapCommand::new(spec, cmd).stdout(Stdio::null())
}

fn helper_cmd(mode: &str) -> Command {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", "helper", "--nocapture", "--test-threads", "1"])
        .env(HELPER, mode)
        // One malloc arena, so the per-process address-space limit is not spent on reservations.
        .env("MALLOC_ARENA_MAX", "1")
        .stdout(Stdio::null());
    c
}

fn sh(script: &str) -> Command {
    let mut c = Command::new("sh");
    c.args(["-c", script]);
    c
}

/// The methods to test here: the fallback always, the scope where it works.
fn methods() -> Vec<Method> {
    let mut m = vec![Method::Rlimit];
    if Method::detect() == Method::Scope {
        m.push(Method::Scope);
    } else if cfg!(target_os = "linux") {
        eprintln!("scope path skipped: systemd-run --user --scope is not available here");
    }
    m
}

fn quiet(spec: CapSpec, cmd: &Command, method: Method) -> CapCommand {
    CapCommand::new(spec, cmd)
        .method(method)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
}

#[test]
fn status_passes_through() {
    for m in methods() {
        let spec = CapSpec::new(512 * MIB);
        for (script, want) in [
            ("exit 0", 0),
            ("exit 7", 7),
            ("kill -USR1 $$", 128 + libc_sigusr1()),
        ] {
            let o = quiet(spec, &sh(script), m).spawn().unwrap().wait().unwrap();
            assert_eq!(o.status, want, "{m:?} {script}");
            assert!(!o.limit_reached() && !o.stopped && o.started, "{m:?} {o:?}");
            assert!(o.report(&spec).is_empty());
        }
    }
}

fn libc_sigusr1() -> i32 {
    if cfg!(target_os = "linux") { 10 } else { 30 }
}

#[test]
fn env_cwd_and_stdout_are_carried_over() {
    for m in methods() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = sh("printf '%s %s' \"$CAP_TEST\" \"$(pwd)\"; echo ${CAP_GONE:-unset}");
        cmd.env("CAP_TEST", "value")
            .env_remove("CAP_GONE")
            .current_dir(dir.path());
        let mut child = CapCommand::new(CapSpec::new(512 * MIB), &cmd)
            .method(m)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = String::new();
        child
            .take_stdout()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(child.wait().unwrap().status, 0);
        let want = format!(
            "value {}unset\n",
            dir.path().canonicalize().unwrap().display()
        );
        assert_eq!(out, want, "{m:?}");
    }
}

#[test]
#[cfg(feature = "integration-tests")]
fn time_limit_terms_then_kills() {
    let limit = Duration::from_secs(1);
    let spec = CapSpec::new(512 * MIB)
        .with_time(limit)
        .with_kill_after(Duration::from_secs(1));
    for m in methods() {
        for (script, status, killed, report) in [
            (
                r#": > "$1"; exec sleep 30"#,
                STATUS_TERM,
                false,
                "the 1s time limit was reached; sent TERM",
            ),
            (
                r#"trap '' TERM; : > "$1"; exec sleep 30"#,
                STATUS_KILL,
                true,
                "did not stop within 1s of TERM and was killed (exit status 137)",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let ready = dir.path().join("ready");
            let mut cmd = sh(script);
            cmd.arg("cap-test").arg(&ready);
            let child = quiet(spec, &cmd, m).spawn().unwrap();
            let watchdog = Instant::now() + Duration::from_secs(30);
            let mut ready_at = None;
            let o = child
                .wait_with_time_limit_clock(|now| {
                    // Scope startup counts toward the production limit. In this
                    // fixture, advance it only once the child has set up TERM.
                    if ready.exists() {
                        ready_at = Some(now);
                        limit
                    } else if now >= watchdog {
                        // Reap a stalled child before failing the readiness check.
                        limit
                    } else {
                        Duration::ZERO
                    }
                })
                .unwrap();
            let ready_at = ready_at.unwrap_or_else(|| panic!("{m:?} never became ready: {o:?}"));
            assert!(o.started, "{m:?} {o:?}");
            assert_eq!(
                (o.status, o.time_limit, o.killed),
                (status, true, killed),
                "{m:?} {o:?}"
            );
            if killed {
                assert!(ready_at.elapsed() >= spec.kill_after, "{m:?} {o:?}");
            }
            assert!(o.report(&spec)[0].contains(report), "{:?}", o.report(&spec));
            eprintln!("{m:?} reached the time limit and exited with {status}");
        }
    }
}

#[test]
#[cfg(feature = "integration-tests")]
fn stopper_ends_the_tree() {
    for m in methods() {
        let spec = CapSpec::new(512 * MIB).with_kill_after(Duration::from_secs(1));
        let mut child = quiet(spec, &sh("sleep 30 & sleep 30 & echo ready; wait"), m)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Stop a running tree, not one still starting: a stop that reaches a scope before
        // its command runs ends it as not started (hgl-ai#932) or misses the command, which
        // is then killed (hgl-ai#260). `ready` comes from the command itself, after both
        // children exist.
        let mut line = String::new();
        std::io::BufReader::new(child.take_stdout().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "ready\n", "{m:?}");
        child.stopper().stop();
        let start = Instant::now();
        let o = child.wait().unwrap();
        assert_eq!(
            (o.status, o.stopped, o.time_limit),
            (STATUS_TERM, true, false),
            "{m:?} {o:?}"
        );
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(
            !o.limit_reached() && o.started && o.report(&spec).is_empty(),
            "{m:?} {o:?}"
        );
    }
}

/// A TERM forwarded before the scope's inner shell wrote `started` ends the run; it
/// is not a reason to fall back to `Method::Rlimit` and rerun the command the user
/// just interrupted (hgl-ai#1140). A stand-in `systemd-run` on the helper's `PATH`
/// never writes the report; its marker file says the cap has spawned it.
#[test]
#[cfg(feature = "integration-tests")]
fn a_forwarded_signal_before_start_is_not_rerun() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let ready = dir.path().join("scope-started");
    let fake = dir.path().join("systemd-run");
    std::fs::write(
        &fake,
        "#!/bin/sh\ncase \" $* \" in *--property=MemoryMax=*) : > \"$HGL_AI_CAP_TEST_SCOPE_READY\"; exec sleep 30;; esac\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = helper_cmd("run-with-scope:256");
    let mut child = cmd
        .env("PATH", path)
        .env("HGL_AI_CAP_TEST_SCOPE_READY", &ready)
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(30);
    while !ready.exists() {
        assert!(Instant::now() < end, "the stand-in scope never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    // SAFETY: the helper is our child; TERM is a signal `run` forwards.
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    let status = child.wait().unwrap();
    // 42 is the command an Rlimit fallback would rerun; 143 is the forwarded TERM.
    assert_eq!(status.code(), Some(STATUS_TERM), "{status:?}");
}

#[test]
fn fallback_watchdog_kills_a_tree_over_the_cap() {
    if !oom_tests("fallback_watchdog_kills_a_tree_over_the_cap") {
        return;
    }
    // Each process stays under its own address-space limit; together they pass the cap.
    let spec = CapSpec::new(300 * MIB);
    let o = capped_helper(spec, &helper_cmd("tree:3:150:5000"))
        .method(Method::Rlimit)
        .spawn()
        .unwrap()
        .wait()
        .unwrap();
    assert!(o.memory_limit, "{o:?}");
    assert_eq!(o.status, STATUS_KILL);
    assert!(o.oom_kills >= 1);
    assert!(o.peak_bytes.unwrap() > spec.mem_bytes);
    let report = o.report(&spec);
    assert!(
        report[0]
            .starts_with("hgl-ai cap: the 300M memory limit was reached (sampled resident total"),
        "{report:?}"
    );
    assert!(o.peak_line(&spec).unwrap().ends_with("of 300M (sampled)"));
}

// macOS accepts RLIMIT_AS but does not enforce it; there the cap's resident-memory
// watchdog is what limits a command tree (see the tree-wide watchdog tests).
#[test]
#[cfg_attr(target_os = "macos", ignore = "macOS does not enforce RLIMIT_AS")]
fn fallback_limits_one_process() {
    if !oom_tests("fallback_limits_one_process") {
        return;
    }
    let spec = CapSpec::new(200 * MIB);
    let o = capped_helper(spec, &helper_cmd("alloc:512:0"))
        .method(Method::Rlimit)
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
        .wait()
        .unwrap();
    assert_ne!(
        o.status, 0,
        "the allocation must fail under the address-space limit: {o:?}"
    );
}

#[test]
fn scope_kills_a_command_over_the_cap() {
    if !oom_tests("scope_kills_a_command_over_the_cap") {
        return;
    }
    if Method::detect() != Method::Scope {
        eprintln!("skipped: systemd-run --user --scope is not available here");
        return;
    }
    let spec = CapSpec::new(100 * MIB);
    let o = capped_helper(spec, &helper_cmd("alloc:512:1000"))
        .method(Method::Scope)
        .spawn()
        .unwrap()
        .wait()
        .unwrap();
    // The kernel's `oom_kill` count can lag the kill; the limit is known either way.
    assert!(o.memory_limit, "{o:?}");
    assert!([STATUS_KILL, STATUS_TERM].contains(&o.status), "{o:?}");
    let report = o.report(&spec);
    assert_eq!(report.len(), 1, "{report:?}");
    assert!(
        report[0].starts_with("hgl-ai cap: the 100M memory limit was reached; the kernel killed")
            && report[0].ends_with(&format!("(exit status {})", o.status)),
        "{report:?}"
    );

    // A run under the cap reports its peak.
    let o = capped_helper(CapSpec::new(512 * MIB), &helper_cmd("alloc:64:0"))
        .method(Method::Scope)
        .spawn()
        .unwrap()
        .wait()
        .unwrap();
    assert_eq!(o.status, 0, "{o:?}");
    if let Some(p) = o.peak_bytes {
        assert!(p >= 64 * MIB, "peak {p}");
    } else {
        eprintln!("memory.peak not available on this kernel");
    }
}

#[test]
fn run_reports_a_missing_command() {
    let argv = ["hgl-ai-cap-no-such-command".into()];
    assert_eq!(
        hgl_ai_cap::run_with(&CapSpec::new(64 * MIB), Method::Rlimit, &argv).unwrap(),
        127
    );
    assert_eq!(
        hgl_ai_cap::run_with(&CapSpec::new(64 * MIB), Method::Rlimit, &["true".into()]).unwrap(),
        0
    );
}

#[test]
fn without_the_address_limit_only_the_watchdog_limits() {
    let inherited = sh("ulimit -v").output().unwrap();
    assert!(inherited.status.success());
    let inherited = String::from_utf8(inherited.stdout).unwrap();
    let read = |spec: CapSpec| {
        let mut child = CapCommand::new(spec, &sh("ulimit -v"))
            .method(Method::Rlimit)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = String::new();
        child
            .take_stdout()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(child.wait().unwrap().status, 0);
        out.trim().to_string()
    };
    let on = CapSpec::new(512 * MIB);
    if cfg!(target_os = "linux") {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is valid storage for the inherited limit.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut limit) }, 0);
        let expected = (512 * MIB as libc::rlim_t).min(limit.rlim_max) / 1024;
        assert_eq!(read(on), expected.to_string());
    }
    assert_eq!(read(on.with_address_limit(false)), inherited.trim());
    assert!(
        !Method::Rlimit
            .warning(&on.with_address_limit(false))
            .unwrap()
            .contains("address-space")
    );
    // The watchdog still kills a tree over the cap.
    if !oom_tests("without_the_address_limit_only_the_watchdog_limits (its over-cap part)") {
        return;
    }
    let o = capped_helper(
        CapSpec::new(200 * MIB).with_address_limit(false),
        &helper_cmd("alloc:400:5000"),
    )
    .method(Method::Rlimit)
    .spawn()
    .unwrap()
    .wait()
    .unwrap();
    assert!(o.memory_limit, "{o:?}");
}

/// A process that left the parent chain (its parent exited) is still in the command's
/// process group, and the group is signalled (all a macOS reaper has, hgl-ai#10).
/// The end is triggered by the stopper, not a fixed time limit, so the signal provably
/// lands after the orphan is in the group: under builder load a short limit can expire
/// before the script's first line ran, leaving no pid file to read (hgl-ai#894). The
/// time-limit and stop paths end the tree with the same group signal.
#[test]
#[cfg(feature = "integration-tests")]
fn the_process_group_reaches_an_orphan() {
    for m in methods() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        let script = format!(
            "(sleep 60 </dev/null >/dev/null 2>&1 & echo $! > {}); sleep 60",
            pid.display()
        );
        let child = quiet(
            CapSpec::new(512 * MIB).with_kill_after(Duration::from_millis(500)),
            &sh(&script),
            m,
        )
        .process_group()
        .spawn()
        .unwrap();
        assert_eq!(child.pgid(), Some(child.id()));
        let stop = child.stopper();
        let end = Instant::now() + Duration::from_secs(30);
        while !pid.exists() {
            assert!(
                Instant::now() < end,
                "{m:?}: the script never wrote its pid file"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        stop.stop();
        let o = child.wait().unwrap();
        assert!(o.stopped && !o.time_limit, "{m:?} {o:?}");
        let orphan: i32 = std::fs::read_to_string(&pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        // SAFETY: signal 0 only checks existence.
        while unsafe { libc::kill(orphan, 0) } == 0 && !zombie(orphan) {
            assert!(
                Instant::now() < end,
                "{m:?}: the orphan {orphan} outlived the cap"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn zombie(pid: i32) -> bool {
    u32::try_from(pid)
        .ok()
        .and_then(hgl_ai_cap::procs::get)
        .is_some_and(|p| p.zombie)
}

/// A turn's slice holds the turn's limit for the caps run inside it (Carbon's probe of
/// hgl-ai PR 1: a 128M turn ran a 512M cap that allocated 250M).
#[test]
fn a_cap_inside_a_turn_slice_is_held_to_the_turn_limit() {
    if Method::detect() != Method::Scope {
        eprintln!("skipped: systemd-run --user --scope is not available here");
        return;
    }
    if !oom_tests("a_cap_inside_a_turn_slice_is_held_to_the_turn_limit") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let slice = hgl_ai_cap::turn_slice(&format!("cap-test-{}", std::process::id()));
    let mut cmd = helper_cmd("nested:512:250");
    cmd.env("TMPDIR", tmp.path());
    let o = capped_helper(CapSpec::new(128 * MIB), &cmd)
        .method(Method::Scope)
        .slice(&slice)
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
        .wait()
        .unwrap();
    assert_eq!(
        o.command_status, STATUS_KILL,
        "the inner cap reports the kill: {o:?}"
    );
}

/// A turn's slice is named to its command, holds it, takes its report file in the
/// command's `TMPDIR`, and is gone with the run.
#[test]
fn a_turn_slice_is_named_to_its_command_and_removed() {
    if Method::detect() != Method::Scope {
        eprintln!("skipped: systemd-run --user --scope is not available here");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let slice = hgl_ai_cap::turn_slice(&format!("cap-test-named-{}", std::process::id()));
    assert!(slice.starts_with("app-hgl_ai_turn_cap_test_named_") && slice.ends_with(".slice"));
    let mut cmd = sh("printf '%s\\n' \"$HGL_AI_SLICE\"; cat /proc/self/cgroup; ls \"$TMPDIR\"");
    cmd.env("TMPDIR", tmp.path());
    let mut child = CapCommand::new(CapSpec::new(128 * MIB), &cmd)
        .method(Method::Scope)
        .slice(&slice)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = String::new();
    child
        .take_stdout()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert_eq!(child.wait().unwrap().status, 0);
    let mut lines = out.lines();
    assert_eq!(lines.next(), Some(slice.as_str()));
    assert!(
        lines.next().unwrap().contains(&format!("/{slice}/")),
        "{out}"
    );
    assert!(
        lines.any(|l| l.starts_with("hgl-ai-cap-")),
        "the report file is in the command's TMPDIR: {out}"
    );
    // Stopping the slice is asynchronous; allow systemd time to finish.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let show = Command::new("systemctl")
            .args(["--user", "show", "-p", "ActiveState,LoadState", &slice])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&show.stdout);
        if show.status.success()
            && state
                .lines()
                .any(|line| line == "ActiveState=inactive" || line == "LoadState=not-found")
        {
            break;
        }
        assert!(Instant::now() < deadline, "slice did not stop: {show:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The slice of a bridge that died before it could stop it is removed by the next one.
#[test]
fn a_dead_bridges_turn_slice_is_removed() {
    if Method::detect() != Method::Scope {
        eprintln!("skipped: systemd-run --user --scope is not available here");
        return;
    }
    let mut c = Command::new("true").spawn().unwrap();
    let dead = c.id();
    c.wait().unwrap();
    let slice = hgl_ai_cap::turn_slice(&format!("cap-test-{dead}-0"));
    let live = hgl_ai_cap::turn_slice(&format!("cap-test-{}-0", std::process::id()));
    for s in [&slice, &live] {
        assert!(
            Command::new("systemctl")
                .args(["--user", "set-property", "--runtime", s, "MemoryMax=1G"])
                .status()
                .unwrap()
                .success()
        );
    }
    let gone = hgl_ai_cap::remove_stale_turn_slices();
    assert!(gone.contains(&slice), "{gone:?}");
    assert!(!gone.contains(&live), "a live process's slice stays");
    let _ = Command::new("systemctl")
        .args(["--user", "revert", &live])
        .output();
}

/// hgl-ai#3051: an admitted cap's slice has its limit and holds the caps inside it, larger
/// ones too; memory two processes share is credited once; the slice goes with the cap.
#[cfg(target_os = "linux")]
#[test]
fn an_admitted_cap_holds_the_caps_inside_it() {
    if Method::detect() != Method::Scope {
        eprintln!("skipped: systemd-run --user --scope is not available here");
        return;
    }
    let space = format!("hgl-ai-cap-within-{}", std::process::id());
    let out = helper_cmd(&format!("admitted:{space}:within"))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}");
    let inner = text.lines().find_map(|l| l.strip_prefix("0::")).unwrap();
    let slice = std::path::Path::new(inner).parent().unwrap();
    let name = slice.file_name().unwrap().to_str().unwrap();
    assert!(name.contains("-hgl_ai_cap_"), "{text}");
    assert!(text.contains(&format!("limit {}", 1024 * MIB)), "{text}");
    let credit = text.lines().find_map(|l| l.strip_prefix("credit "));
    let credit: u64 = credit.unwrap().parse().unwrap();
    // Two copies would be 1200M.
    assert!((600 * MIB..750 * MIB).contains(&credit), "{text}");
    let dir = format!("/sys/fs/cgroup{}", slice.display());
    assert!(!std::path::Path::new(&dir).exists(), "{dir}");
}

/// hgl-ai#3051: a cap left running by an admitted one keeps that one's share of the host,
/// and gives it back when it ends.
#[cfg(target_os = "linux")]
#[test]
fn a_cap_left_running_keeps_the_share_of_the_outer_one() {
    if Method::detect() != Method::Scope {
        eprintln!("skipped: systemd-run --user --scope is not available here");
        return;
    }
    let space = format!("hgl-ai-cap-left-{}", std::process::id());
    // All there is for caps, so not beside the outer cap's 1G.
    let said = wait_for_caps_left(&space, 1, 70 << 30, helper_cmd);
    assert!(said[0].contains("(1G pid "), "{said:?}");
}

/// hgl-ai#3051: where no slice can be made, caps left running by an admitted one have
/// shares of their own, as nothing holds them together.
#[cfg(target_os = "linux")]
#[test]
fn caps_left_running_without_a_slice_have_their_own_shares() {
    let space = format!("hgl-ai-cap-loose-{}", std::process::id());
    // Each of the two took 30G, and 10G is left.
    let said = wait_for_caps_left(&space, 2, 11 << 30, |mode| {
        let mut cmd = helper_cmd(mode);
        // No systemd-run here.
        cmd.env("PATH", "/nonexistent");
        cmd
    });
    assert!(said[0].contains("room for 10G"), "{said:?}");
    assert!(said[0].contains("(30G pid "), "{said:?}");
}

/// Run an admitted cap that leaves `count` caps running, then ask for `bytes`, which do not
/// fit until those end: what the wait said.
#[cfg(target_os = "linux")]
fn wait_for_caps_left(
    space: &str,
    count: u32,
    bytes: u64,
    helper: impl Fn(&str) -> Command,
) -> Vec<String> {
    let mut outer = helper(&format!("admitted:{space}:leaves:{space}:{count}"))
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = outer.stdin.take();
    let mut stderr = outer.stderr.take().unwrap();
    let status = outer.wait().unwrap();
    if !status.success() {
        drop(stdin.take());
        let mut text = String::new();
        stderr.read_to_string(&mut text).unwrap();
        panic!("{status}: {text}");
    }
    let mut said = Vec::new();
    let share = shared_host(space).admit(bytes, |line| {
        if stdin.take().is_some() {
            // The caps left behind have the other end of stderr until they end.
            stderr.read_to_end(&mut Vec::new()).unwrap();
        }
        said.push(line);
    });
    share.unwrap();
    assert_eq!(said.len(), 2, "{said:?}");
    said
}

/// hgl-ai#3051: a turn's slice gets its CPU limit, over the command and the caps inside
/// it; without one it gets none. This reads the slice's own drop-ins: a host may have
/// others for every turn, which apply too.
#[test]
fn a_turn_slice_gets_its_cpu_limit() {
    if Method::detect() != Method::Scope {
        eprintln!("skipped: systemd-run --user --scope is not available here");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let unit = |name: &str, cpus| {
        let slice = hgl_ai_cap::turn_slice(&format!("cap-test-{name}-{}", std::process::id()));
        let mut cmd = sh("systemctl --user cat \"$HGL_AI_SLICE\"");
        cmd.env("TMPDIR", tmp.path());
        let mut child = CapCommand::new(CapSpec::new(128 * MIB), &cmd)
            .method(Method::Scope)
            .slice(&slice)
            .slice_cpus(cpus)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = String::new();
        child
            .take_stdout()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(child.wait().unwrap().status, 0);
        assert!(
            out.contains(&format!("{slice}.d/50-MemoryMax.conf")),
            "{out}"
        );
        (out, format!("{slice}.d/50-CPUQuota.conf"))
    };
    let (out, file) = unit("cpus", Some(3));
    let own = out.split_once(&file).unwrap_or_else(|| panic!("{out}")).1;
    let own = own.split("\n# /").next().unwrap();
    assert!(own.contains("CPUQuota=300.00%"), "{out}");
    let (out, file) = unit("nocpus", None);
    assert!(!out.contains(&file), "{out}");
}

/// 70 GiB for caps: two of 40 do not fit together.
#[cfg(target_os = "linux")]
fn shared_host(space: &str) -> hgl_ai_cap::admission::Host {
    hgl_ai_cap::admission::Host::scripted(space, 90 << 30, 20 << 30)
}

/// hgl-ai#3051: a cap in another process holds its share of the host until that process
/// is gone, killed without a chance to give it back.
#[cfg(target_os = "linux")]
#[test]
fn a_killed_cap_frees_its_share_of_the_host() {
    let space = format!("hgl-ai-cap-killed-{}", std::process::id());
    let mut holder = helper_cmd(&format!("share:{space}"))
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufReader::new(holder.stderr.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "held\n");
    let pid = holder.id();
    let mut said = Vec::new();
    let share = shared_host(&space).admit(40 << 30, |line| {
        if said.is_empty() {
            // Reaped, so its sockets are closed before the next check.
            holder.kill().unwrap();
            holder.wait().unwrap();
        }
        said.push(line);
    });
    holder.wait().unwrap();
    share.unwrap();
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said[0].contains(&format!("40G pid {pid}")), "{said:?}");
    assert!(said[1].starts_with("the host has room"), "{said:?}");
}
