//! Process tests of the cap. The rlimit fallback is tested everywhere; the
//! Linux systemd scope only where `systemd-run --user --scope` works (else
//! skipped with the reason printed on Linux). Memory hogs re-run this binary
//! as a helper (`HGL_AI_CAP_TEST_HELPER`). Tests that go over a cap on purpose
//! (the kernel or the watchdog kills them, which a desktop reports as an
//! out-of-memory kill) run only with `HGL_AI_OOM_TESTS=1`, as CI sets it.

#![cfg(feature = "integration")]

use std::io::{BufRead as _, Read};
use std::process::{Command, Stdio};
use std::time::Duration;

use hgl_ai_cap::host::{Nested, Settings};
use hgl_ai_cap::{CapCommand, CapSpec, Method, STATUS_KILL, STATUS_TERM};

mod support;

const HELPER: &str = "HGL_AI_CAP_TEST_HELPER";
const MIB: u64 = 1 << 20;

/// Its cgroup, and the memory limit of the slice that is in.
#[cfg(target_os = "linux")]
const WHERE: &str = r#"read -r cg < /proc/self/cgroup
read -r max < "/sys/fs/cgroup$(dirname "${cg#0::}")/memory.max"
printf '%s\nlimit %s\n' "$cg" "$max" >&2"#;

/// Not a test: the body of a helper process. `alloc:MIB:HOLD` touches MIB of
/// memory and holds it; `tree:K:MIB:HOLD` starts K such children.
#[test]
fn helper() {
    let Ok(mode) = std::env::var(HELPER) else {
        return;
    };
    hgl_ai_cap::set_scope_reporter(support::binary()).unwrap();
    let f: Vec<&str> = mode.split(':').collect();
    match f[..] {
        ["alloc", mib, hold] => {
            let n = mib.parse::<usize>().unwrap() << 20;
            let mut v: Vec<u8> = Vec::with_capacity(n);
            for i in (0..n).step_by(4096) {
                // SAFETY: within capacity; the page is touched so it is resident.
                unsafe { v.as_mut_ptr().add(i).write(1) };
            }
            if hold != "0" {
                // Remain resident until the watchdog kills the tree.
                std::thread::park();
            }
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
        // A process that no other may inspect runs a command without a slice record and
        // then with one. Each lists its descriptors in this directory.
        #[cfg(target_os = "linux")]
        ["recorded", ref dir @ ..] => {
            let dir = std::path::PathBuf::from(dir.join(":"));
            // SAFETY: changes only who may inspect this process.
            assert_eq!(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) }, 0);
            let list = |name: &str| {
                let mut cmd = sh(r#"ls -l /proc/$$/fd >"$1" && exit 42"#);
                cmd.arg("sh").arg(dir.join(name));
                cmd
            };
            let (spec, soft) = (CapSpec::new(512 * MIB), hgl_ai_cap::SoftLimits::default);
            let (plain, recorded) = (list("plain"), list("recorded"));
            let scope = Method::Scope;
            let code = hgl_ai_cap::run_command(&spec, scope, &plain, soft(), None, None);
            assert_eq!(code.unwrap(), 42);
            let file = dir.join("record");
            let code = hgl_ai_cap::run_recorded(&spec, scope, &recorded, soft(), None, None, &file);
            std::process::exit(code.unwrap());
        }
        // Holds a share of a scripted host until it is killed.
        ["share", space] => {
            let _share = shared_host(space).admit(40 << 30, |_| ()).unwrap();
            // stderr: the harness writes on stdout.
            eprintln!("held");
            std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
            std::process::exit(0);
        }
        // An admitted cap of 1G runs the helper `INNER`.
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
        // Inside an admitted cap: a larger cap's cgroup. Then it removes the directory that
        // the mode names, if any, which is the test's own.
        #[cfg(target_os = "linux")]
        ["within", ref removed @ ..] => {
            let argv = ["sh", "-c", WHERE].map(Into::into);
            hgl_ai_cap::run(&CapSpec::new(2048 * MIB), &argv).unwrap();
            let share = std::env::var(hgl_ai_cap::SHARE_ENV).unwrap();
            assert!(share.ends_with("/slice"), "no slice was made: {share}");
            if !removed.is_empty() {
                std::fs::remove_dir_all(removed.join(":")).unwrap();
            }
            std::process::exit(0);
        }
        // Inside an admitted cap: this many caps run in it until stdin closes.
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
            // stderr: the harness writes on stdout.
            // Only the outer cap's own slice: without one the variable can name a turn's.
            let var = |name| std::env::var(name).unwrap_or_default();
            let sliced = var(hgl_ai_cap::SHARE_ENV).ends_with("/slice");
            let slice = if sliced {
                var(hgl_ai_cap::SLICE_ENV)
            } else {
                String::new()
            };
            eprintln!("left {slice}");
            std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
            std::process::exit(0);
        }
        // The cap it leaves: runs until stdin closes.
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

fn capped(spec: CapSpec, cmd: &Command) -> CapCommand {
    hgl_ai_cap::set_scope_reporter(support::binary()).unwrap();
    CapCommand::new(spec, cmd)
}

// The helper is another libtest harness. Keep its partial "test helper ..."
// lines out of the parent results even when the helper is killed. CapCommand
// builds its own stdio, so it needs the same redirect as direct spawns.
fn capped_helper(spec: CapSpec, cmd: &Command) -> CapCommand {
    capped(spec, cmd).stdout(Stdio::null())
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

/// `systemctl --user` on the manager the library uses: without `XDG_RUNTIME_DIR`
/// (a tester's cleared environment) it falls back to `/run/user/UID` too.
fn systemctl() -> Command {
    let mut c = Command::new("systemctl");
    c.arg("--user");
    if std::env::var_os("XDG_RUNTIME_DIR").is_none_or(|d| d.is_empty()) {
        // SAFETY: getuid has no preconditions.
        c.env(
            "XDG_RUNTIME_DIR",
            format!("/run/user/{}", unsafe { libc::getuid() }),
        );
    }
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

fn ready(child: &mut hgl_ai_cap::CapChild) {
    let mut line = String::new();
    std::io::BufReader::new(child.take_stdout().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "ready\n");
}

fn quiet(spec: CapSpec, cmd: &Command, method: Method) -> CapCommand {
    capped(spec, cmd)
        .method(method)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
}

/// This harness has no reporter dispatch. Exercise the library launch even
/// without a user bus by replacing only systemd-run's move into a scope.
#[cfg(target_os = "linux")]
#[test]
fn library_caller_runs_the_selected_reporter() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let runner = dir.path().join("systemd-run");
    std::fs::write(
        &runner,
        r#"#!/bin/sh
while [ "$#" -gt 0 ] && [ "$1" != -- ]; do shift; done
shift
exec "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "echo ran; exit 37"])
        .current_dir(dir.path())
        .env("PATH", dir.path())
        .env("HGL_AI_CAP", "unrelated");
    let mut child = capped(CapSpec::new(512 * MIB), &cmd)
        .method(Method::Scope)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = String::new();
    child
        .take_stdout()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    let outcome = child.wait().unwrap();
    assert!(outcome.started);
    assert_eq!(outcome.command_status, 37);
    assert_eq!(output, "ran\n");
}

#[test]
fn status_passes_through() {
    for m in methods() {
        let spec = CapSpec::new(512 * MIB);
        for (script, want) in [
            ("exit 0", 0),
            ("exit 7", 7),
            ("exit 137", STATUS_KILL),
            ("kill -KILL $$", STATUS_KILL),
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
        let mut child = capped(CapSpec::new(512 * MIB), &cmd)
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
#[cfg(feature = "integration")]
fn time_limit_terms_then_kills() {
    let limit = Duration::from_secs(1);
    let spec = CapSpec::new(512 * MIB)
        .with_time(limit)
        .with_kill_after(Duration::from_secs(1));
    for m in methods() {
        for (script, status, killed, report) in [
            (
                "echo ready; exec cat",
                STATUS_TERM,
                false,
                "the 1s time limit was reached; sent TERM",
            ),
            (
                "trap '' TERM; echo ready; exec cat",
                STATUS_KILL,
                true,
                "did not stop within 1s of TERM and was killed (exit status 137)",
            ),
        ] {
            let mut child = quiet(spec, &sh(script), m)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let _input = child.take_stdin().unwrap();
            ready(&mut child);
            let o = child.wait_with_time_limit_clock(|_| limit).unwrap();
            assert!(o.started, "{m:?} {o:?}");
            assert_eq!(
                (o.status, o.time_limit, o.killed),
                (status, true, killed),
                "{m:?} {o:?}"
            );
            assert!(o.report(&spec)[0].contains(report), "{:?}", o.report(&spec));
            eprintln!("{m:?} reached the time limit and exited with {status}");
        }
    }
}

#[test]
#[cfg(feature = "integration")]
fn stopper_ends_the_tree() {
    for m in methods() {
        let spec = CapSpec::new(512 * MIB).with_kill_after(Duration::from_secs(1));
        let mut child = quiet(
            spec,
            &sh("exec 3<&0; cat <&3 & cat <&3 & echo ready; wait"),
            m,
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
        // Stop a running tree, not one still starting: a stop that reaches a scope before
        // its command runs ends it as not started (hgl-ai#932) or misses the command, which
        // is then killed (hgl-ai#260). `ready` comes from the command itself, after both
        // children exist.
        let _input = child.take_stdin().unwrap();
        ready(&mut child);
        child.stopper().stop();
        let o = child.wait().unwrap();
        assert_eq!(
            (o.status, o.stopped, o.time_limit),
            (STATUS_TERM, true, false),
            "{m:?} {o:?}"
        );

        assert!(
            !o.limit_reached() && o.started && o.report(&spec).is_empty(),
            "{m:?} {o:?}"
        );
    }
}

/// A TERM forwarded before the scope's reporter wrote `started` ends the run; it
/// is not a reason to fall back to `Method::Rlimit` and rerun the command the user
/// just interrupted (hgl-ai#1140). A stand-in `systemd-run` on the helper's `PATH`
/// never writes the report; its marker file says the cap has spawned it.
#[test]
#[cfg(feature = "integration")]
fn a_forwarded_signal_before_start_is_not_rerun() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();

    let fake = dir.path().join("systemd-run");
    std::fs::write(
        &fake,
        "#!/bin/sh\ncase \" $* \" in *--property=MemoryMax=*) echo ready >&2; exec cat;; esac\nexit 0\n",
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
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    let _input = child.stdin.take().unwrap();
    let mut output = std::io::BufReader::new(child.stderr.take().unwrap());
    output.read_line(&mut line).unwrap();
    assert_eq!(line, "ready\n");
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
    let o = capped_helper(spec, &helper_cmd("tree:3:150:hold"))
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
    let o = capped_helper(spec, &helper_cmd("alloc:512:hold"))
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
        let mut child = capped(spec, &sh("ulimit -v"))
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
        let expected = (512 * MIB as libc::rlim_t)
            .min(limit.rlim_max)
            .min(limit.rlim_cur)
            / 1024;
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
        &helper_cmd("alloc:400:hold"),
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
#[cfg(feature = "integration")]
fn the_process_group_reaches_an_orphan() {
    for m in methods() {
        let mut child = quiet(
            CapSpec::new(512 * MIB).with_kill_after(Duration::from_millis(500)),
            &sh("exec 3<&0; (cat <&3 & echo $!); exec cat"),
            m,
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .process_group()
        .spawn()
        .unwrap();
        assert_eq!(child.pgid(), Some(child.id()));
        let _input = child.take_stdin().unwrap();
        let mut output = std::io::BufReader::new(child.take_stdout().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        let orphan = line.trim().parse().unwrap();
        child.stopper().stop();
        let o = child.wait().unwrap();
        assert!(o.stopped && !o.time_limit, "{m:?} {o:?}");
        // EOF requires every inheritor of stdout, including the orphan, to exit.
        assert_eq!(output.read_line(&mut line).unwrap(), 0);
        assert!(hgl_ai_cap::procs::get(orphan).is_none_or(|p| p.zombie));
    }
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
    let mut child = capped_helper(CapSpec::new(128 * MIB), &cmd)
        .method(Method::Scope)
        .slice(&slice)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = child.take_stderr().unwrap();
    let o = child.wait().unwrap();
    assert_eq!(
        o.command_status, STATUS_KILL,
        "the inner cap reports the kill: {o:?}"
    );
    // The slice ran out, not the inner cap's 512M (hgl-ai#3004).
    let mut text = String::new();
    stderr.read_to_string(&mut text).unwrap();
    let inner: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert_eq!(inner["method"], "scope", "{inner}");
    assert_eq!(inner["memory_limit"], false, "{inner}");
    assert_eq!(inner["local_oom"], false, "{inner}");
    // The kernel's count can lag the kill.
    if inner["oom_kills"].as_u64().unwrap() > 0 {
        let text = inner["text"].as_str().unwrap();
        assert!(text.contains("an enclosing slice or the host"), "{inner}");
    }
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
    let mut child = capped(CapSpec::new(128 * MIB), &cmd)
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
    // A synchronous stop joins any pending no-block stop.
    let stop = systemctl().args(["stop", &slice]).output().unwrap();
    let show = systemctl()
        .args(["show", "-p", "ActiveState,LoadState", &slice])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&show.stdout);
    assert!(
        state
            .lines()
            .any(|line| line == "ActiveState=inactive" || line == "LoadState=not-found"),
        "{stop:?} {show:?}"
    );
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
            systemctl()
                .args(["set-property", "--runtime", s, "MemoryMax=1G"])
                .status()
                .unwrap()
                .success()
        );
    }
    let gone = hgl_ai_cap::remove_stale_turn_slices();
    assert!(gone.contains(&slice), "{gone:?}");
    assert!(!gone.contains(&live), "a live process's slice stays");
    let _ = systemctl().args(["revert", &live]).output();
}

/// The start of a recorded run is told also where nobody may look into cap's `/proc`, and
/// the command gets no descriptor for it.
#[cfg(target_os = "linux")]
#[test]
fn a_cap_that_cannot_be_inspected_starts_a_recorded_command() {
    if Method::detect() != Method::Scope {
        eprintln!("skipped: systemd-run --user --scope is not available here");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let out = helper_cmd(&format!("recorded:{}", dir.display()))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(42), "{text}");
    assert!(dir.join("record").is_file(), "{text}");
    let pipes = |name: &str| {
        let list = std::fs::read_to_string(dir.join(name)).unwrap();
        list.lines().filter(|l| l.contains("pipe:")).count()
    };
    // Standard error is one, so an empty list does not pass.
    assert_ne!(pipes("plain"), 0, "{text}");
    assert_eq!(pipes("recorded"), pipes("plain"), "{text}");
}

/// Whether shares can be tested here: a build step's own sandbox refuses their names.
#[cfg(target_os = "linux")]
fn shares() -> bool {
    let confined = hgl_ai_cap::host::confined();
    if confined {
        eprintln!("skipped: this test is in a cap's sandbox, which can take no share");
    }
    !confined
}

/// An admitted cap's slice has its limit and holds the caps inside it, larger
/// ones too; the slice goes with the cap, also where the command removed its `TMPDIR`.
#[cfg(target_os = "linux")]
#[test]
fn an_admitted_cap_holds_the_caps_inside_it() {
    if !shares() {
        return;
    }
    if Method::detect() != Method::Scope {
        eprintln!("skipped: systemd-run --user --scope is not available here");
        return;
    }
    let space = format!("hgl-ai-cap-within-{}", std::process::id());
    for removed in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let mut mode = format!("admitted:{space}:within");
        if removed {
            mode = format!("{mode}:{}", temp.path().to_str().unwrap());
        }
        let out = helper_cmd(&mode)
            .env("TMPDIR", temp.path())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{text}");
        assert_eq!(temp.path().exists(), !removed, "{text}");
        let inner = text.lines().find_map(|l| l.strip_prefix("0::")).unwrap();
        let slice = std::path::Path::new(inner).parent().unwrap();
        let name = slice.file_name().unwrap().to_str().unwrap();
        assert!(name.contains("-hgl_ai_cap_"), "{text}");
        assert!(text.contains(&format!("limit {}", 1024 * MIB)), "{text}");
        let dir = format!("/sys/fs/cgroup{}", slice.display());
        assert!(!std::path::Path::new(&dir).exists(), "{dir}");
    }
}

/// A cap that outlives the killed one it is in keeps that one's share of the host, and
/// gives it back when it ends.
#[cfg(target_os = "linux")]
#[test]
fn a_cap_left_running_keeps_the_share_of_the_outer_one() {
    if !shares() {
        return;
    }
    if Method::detect() != Method::Scope {
        eprintln!("skipped: systemd-run --user --scope is not available here");
        return;
    }
    let space = format!("hgl-ai-cap-left-{}", std::process::id());
    // All there is for caps, so not beside the outer cap's 1G.
    let said = wait_for_caps_left(&space, 1, 70 << 30, helper_cmd);
    assert!(said[0].contains(": 1G pid "), "{said:?}");
}

/// Where no slice can be made, caps that outlive the killed one they are in have shares of
/// their own, as nothing holds them together.
#[test]
fn caps_left_running_without_a_slice_have_their_own_shares() {
    let check_loose = |space: &str| {
        // Each of the two took 30G, and 10G is left.
        let said = wait_for_caps_left(space, 2, 11 << 30, |mode| {
            let mut cmd = helper_cmd(mode);
            // No systemd-run here.
            cmd.env("PATH", "/nonexistent");
            cmd
        });
        assert!(
            said[0].contains("2 running cap(s) have 60G of 70G"),
            "{said:?}"
        );
        assert!(said[0].contains(": 30G pid "), "{said:?}");
    };
    let dir = tempfile::tempdir().unwrap();
    check_loose(dir.path().to_str().unwrap());
    #[cfg(target_os = "linux")]
    if shares() {
        let space = format!("hgl-ai-cap-loose-{}", std::process::id());
        check_loose(&space);
    }
}

/// Run an admitted cap with `count` caps in it, kill its supervisor alone, which so stops
/// none of them, then ask for `bytes`, which do not fit until they end: what the wait said.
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
    let mut stderr = std::io::BufReader::new(outer.stderr.take().unwrap());
    let mut text = String::new();
    let slice = loop {
        let start = text.len();
        assert_ne!(stderr.read_line(&mut text).unwrap(), 0, "{text}");
        if let Some(slice) = text[start..].strip_prefix("left ") {
            break slice.trim().to_owned();
        }
    };
    outer.kill().unwrap();
    outer.wait().unwrap();
    let mut said = Vec::new();
    let share = shared_host(space).admit(bytes, |line| {
        if stdin.take().is_some() {
            // The caps left behind have the other end of stderr until they end.
            stderr.read_to_end(&mut Vec::new()).unwrap();
        }
        said.push(line);
    });
    share.unwrap();
    #[cfg(target_os = "linux")]
    if !slice.is_empty() {
        // Its cap was killed, so nobody else stops it.
        let _ = systemctl().args(["stop", &slice]).output();
    }
    #[cfg(not(target_os = "linux"))]
    let _ = slice;
    assert_eq!(said.len(), 2, "{said:?}");
    said
}

/// 70 GiB for all caps: two of 40 do not fit together.
/// An absolute path uses lock files; any other string uses Linux abstract sockets.
fn shared_host(space: &str) -> hgl_ai_cap::host::Host {
    let settings = Settings {
        count: hgl_ai_cap::host::Count::Size,
        total: 70 << 30,
        reserve: 0,
        count_percent: 100,
        start_percent: 25,
        growth_percent: hgl_ai_cap::host::DEFAULT_GROWTH_PERCENT,
        growth_largest_percent: hgl_ai_cap::host::DEFAULT_GROWTH_LARGEST_PERCENT,
        small: hgl_ai_cap::host::DEFAULT_SMALL,
        alone_percent: hgl_ai_cap::host::DEFAULT_ALONE_PERCENT,
        alone_wait: hgl_ai_cap::host::DEFAULT_ALONE_WAIT,
        block_for: Duration::from_secs(300),
        recheck: Duration::from_secs(2),
        report_every: Duration::from_secs(60),
        slice_wait: Duration::from_secs(1),
        held_step: hgl_ai_cap::host::DEFAULT_HELD_STEP,
    };
    if space.starts_with('/') {
        return hgl_ai_cap::host::Host::scripted_in(std::path::PathBuf::from(space), settings);
    }
    #[cfg(target_os = "linux")]
    {
        hgl_ai_cap::host::Host::scripted(space, settings)
    }
    #[cfg(not(target_os = "linux"))]
    panic!("non-path space requires Linux abstract sockets: {space}");
}

fn killed_cap_frees_share(space: &str) {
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
    let share = shared_host(space).admit(40 << 30, |line| {
        if said.is_empty() {
            // Reaped, so its sockets or lock files are closed before the next check.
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

/// A cap in another process holds its share of the host until that process
/// is gone, killed without a chance to give it back.
#[test]
fn a_killed_cap_frees_its_share_of_the_host() {
    let dir = tempfile::tempdir().unwrap();
    killed_cap_frees_share(dir.path().to_str().unwrap());
    // Stale lock file from the SIGKILLed holder was cleaned up; only persistent locks may remain.
    let entries: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        entries
            .iter()
            .all(|name| matches!(name.as_str(), "gate.lock" | ".gc.lock")),
        "leftover lock files: {entries:?}"
    );
    #[cfg(target_os = "linux")]
    if shares() {
        let space = format!("hgl-ai-cap-killed-{}", std::process::id());
        killed_cap_frees_share(&space);
    }
}
