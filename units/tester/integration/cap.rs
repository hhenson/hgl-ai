//! The real cap of this tree, not the stand-in that takes any name. It is built from
//! `units/cap`, which a pack does not hold, so `tests.toml` has no step for this program:
//! the integration tier runs it from a checkout (hgl-ai#3597).
#![cfg(all(feature = "integration", target_os = "linux"))]
use hgl_ai_tester::exec::{
    launch::{PROFILE, packed::ARG},
    share::{SLICE_ENV, Share},
};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::Path,
    process::{Command, Stdio},
    sync::OnceLock,
};

/// A build directory of its own, as the builder's test of this cap has: Cargo's settings
/// for this test would rebuild shared dependencies (hgl-ai#3474), and `units/cli` also
/// builds a program named `hgl-ai` (hgl-ai#3445).
fn real_cap() -> String {
    static CAP: OnceLock<String> = OnceLock::new();
    CAP.get_or_init(|| {
        let test = std::env::current_exe().unwrap();
        let own = test.parent().unwrap().join("real-cap");
        let out = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
            .args(["build", "--locked", "--bin", "hgl-ai"])
            .args(["--message-format=json", "--manifest-path"])
            .arg("../cap/Cargo.toml")
            .env("CARGO_TARGET_DIR", &own)
            .env("CARGO_BUILD_BUILD_DIR", &own)
            .output()
            .unwrap();
        let why = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{why}");
        // With a target triple set, the program is not in `debug/`. Cargo says where.
        let cap = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find_map(|v| Some(v["executable"].as_str()?.to_owned()))
            .unwrap();
        assert!(Path::new(&cap).starts_with(&own), "{cap}");
        cap
    })
    .clone()
}

#[test]
fn real_cap_knows_the_profile_of_a_step_and_lets_it_only_read_an_sdk() {
    let program = real_cap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (work, sdk) = (root.join("work"), root.join("sdk"));
    for dir in [&work, &sdk] {
        std::fs::create_dir(dir).unwrap();
    }
    std::fs::write(sdk.join("version"), "one").unwrap();
    let ask = |profile: &str, grant: bool, script: &str| {
        let mut cap = Command::new(&program);
        cap.args(["cap", "1G", "--profile", profile, "--writable"])
            .arg(&work);
        if grant {
            cap.arg("--readable").arg(&sdk);
        }
        cap.args(["--", "/bin/sh", "-c", script, "step"]).arg(&sdk);
        cap.output().unwrap()
    };
    let read = r#"cat "$1/version""#;
    let out = ask(PROFILE, true, read);
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{why}");
    assert_eq!(out.stdout, b"one");
    // Without the grant the same read is refused, and with it a write still is.
    assert!(!ask(PROFILE, false, read).status.success());
    assert!(!ask(PROFILE, true, r#": >"$1/new""#).status.success());
    assert!(!sdk.join("new").exists());
    // cap does judge the name: an unknown one is a usage error.
    assert_eq!(ask("unknown", true, read).status.code(), Some(2));
}

const FAKE_SYSTEMD_RUN: &str = r#"
use std::os::unix::process::ExitStatusExt;
use std::process::Command;

unsafe extern "C" {
    fn raise(sig: i32) -> i32;
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let Some(sep) = args.iter().position(|a| a == "--") else {
        std::process::exit(2);
    };
    let cmd = &args[sep + 1..];
    if cmd.len() == 1 && cmd[0] == "true" {
        std::process::exit(0);
    }
    let report = std::env::var_os("HGL_AI_CAP_REPORT").expect("missing report");
    let scratch = std::env::var_os("FAKE_SCOPE_SCRATCH").expect("missing scratch");
    let peak = std::env::var("FAKE_SCOPE_PEAK").expect("missing peak");
    let status = Command::new(&cmd[0])
        .args(&cmd[1..])
        .env("HGL_AI_CAP_REPORT", &scratch)
        .status()
        .expect("spawn reporter");
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    let body = format!(
        "started\nrc {code}\noom_kill 0\noom_group_kill 0\n\
         local oom_kill 0\nlocal oom_group_kill 0\npeak {peak}\n"
    );
    std::fs::write(&report, body).expect("write report");
    if let Some(sig) = status.signal() {
        unsafe { raise(sig) };
    }
    std::process::exit(code);
}
"#;

fn build_fake_systemd_run(dir: &Path) {
    let src = dir.join("systemd-run.rs");
    let bin = dir.join("systemd-run");
    std::fs::write(&src, FAKE_SYSTEMD_RUN).unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let out = Command::new(rustc)
        .args(["--edition", "2024", "-o"])
        .arg(&bin)
        .arg(&src)
        .output()
        .unwrap();
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{why}");
}

#[test]
fn packed_normal_exit_137_near_the_peak_is_not_a_sigkill() {
    let cap_bin = real_cap();
    let tester_bin = Path::new(env!("CARGO_BIN_EXE_hgl-ai-tester"));
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let work = root.join("work");
    let bin = root.join("bin");
    let runtime = root.join("runtime");
    for d in [&work, &bin, &runtime] {
        std::fs::create_dir(d).unwrap();
    }
    let _bus = UnixListener::bind(runtime.join("bus")).unwrap();
    build_fake_systemd_run(&bin);
    let path = match std::env::var_os("PATH") {
        Some(existing) => {
            let mut dirs = vec![bin];
            dirs.extend(std::env::split_paths(&existing));
            std::env::join_paths(dirs).unwrap()
        }
        None => bin.into_os_string(),
    };
    for (name, body) in [("exit137", "exit 137"), ("sigkill", "kill -KILL $$")] {
        let script = work.join(name);
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let near_peak: u64 = 99 << 20;
    let low_peak: u64 = 50 << 20;
    for (name, peak, want_limit) in [
        ("exit137", near_peak, false),
        ("sigkill", near_peak, true),
        ("sigkill", low_peak, false),
    ] {
        let scratch = root.join(format!("{name}-{peak}.report"));
        std::fs::write(&scratch, []).unwrap();
        let mut child = Command::new(&cap_bin)
            .args(["cap", "100M", "--profile", PROFILE, "--writable"])
            .arg(&work)
            .arg("--")
            .arg(tester_bin)
            .arg(ARG)
            .arg(&work)
            .arg(format!("./{name}"))
            .arg("{}")
            .current_dir(&work)
            .env("HGL_AI_STEP_POOLED", "1")
            .env_remove("HGL_AI_SLICE")
            .env_remove("HGL_AI_CAP_SHARE")
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("PATH", &path)
            .env("FAKE_SCOPE_SCRATCH", &scratch)
            .env("FAKE_SCOPE_PEAK", peak.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.as_mut().unwrap().write_all(b"run\n").unwrap();
        drop(child.stdin.take());
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(137), "{name}@{peak}: {stderr}");
        assert_eq!(out.stdout, b"R", "{name}@{peak}: {stderr}");
        let lines: Vec<&str> = stderr.lines().collect();
        let has_exit = lines.contains(&"tester-packed-exit=137");
        assert!(has_exit, "{name}@{peak}: {stderr}");
        let result: Value = serde_json::from_str(lines.last().unwrap()).unwrap();
        assert_eq!(result["cap"], "result", "{name}@{peak}: {result}");
        assert_eq!(result["method"], "scope", "{name}@{peak}: {result}");
        assert_eq!(result["started"], true, "{name}@{peak}: {result}");
        assert_eq!(result["status"], 137, "{name}@{peak}: {result}");
        assert_eq!(result["command_status"], 137, "{name}@{peak}: {result}");
        assert_eq!(result["oom_kills"], 0, "{name}@{peak}: {result}");
        assert_eq!(result["peak_bytes"], peak, "{name}@{peak}: {result}");
        let mem = result["memory_limit"].as_bool();
        assert_eq!(mem, Some(want_limit), "{name}@{peak}: {result}");
        let text = result["text"].as_str().unwrap_or_default();
        let limited = text.contains("memory limit was reached");
        assert_eq!(limited, want_limit, "{name}@{peak}: {result}");
        let reporter = std::fs::read_to_string(&scratch).unwrap();
        let started = reporter.starts_with("started\nrc 137\n");
        assert!(started, "{name}@{peak}: {reporter}");
    }
}

/// `systemctl --user` with `args`: what it prints, or `None` where it fails.
fn systemctl(args: &[&str]) -> Option<String> {
    let out = Command::new("systemctl").arg("--user").args(args).output();
    let out = out.ok().filter(|out| out.status.success())?;
    Some(String::from_utf8(out.stdout).unwrap().trim().to_owned())
}

/// Needs the user's systemd (hgl-ai#6635).
#[test]
fn one_or_more_steps_share_one_slice_whose_weight_changes_while_they_run() {
    if systemctl(&["show-environment"]).is_none() {
        eprintln!("not run: no systemd of this user");
        return;
    }
    let program = real_cap();
    let dir = tempfile::tempdir().unwrap();
    let share = Share::of(&dir.path().join("records"), true);
    let slice = share.slice().unwrap();
    let weight = || systemctl(&["show", "--property=CPUWeight", "--value", slice]).unwrap();
    // It says where it is, and runs until its input ends.
    let start = || {
        let mut child = Command::new(&program)
            .args(["cap", "64M", "--", "/bin/sh", "-c"])
            .arg("grep ^0:: /proc/self/cgroup; read -r end; exit 0")
            .env("HGL_AI_STEP_POOLED", "1")
            .env(SLICE_ENV, slice)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut group = String::new();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        out.read_line(&mut group).unwrap();
        (child, out, group.trim().to_owned())
    };
    share.apply(100);
    let (mut first, _first_out, one) = start();
    assert_eq!(weight(), "100");
    let (mut second, _second_out, two) = start();
    let parent = |group: &str| {
        let (parent, scope) = group.rsplit_once('/').unwrap();
        assert!(scope.ends_with(".scope"), "{group}");
        assert!(parent.ends_with(&format!("/{slice}")), "{group}");
        parent.to_owned()
    };
    assert_eq!(parent(&one), parent(&two));
    assert_ne!(one, two);
    assert_eq!(weight(), "100");
    share.apply(40);
    assert_eq!(weight(), "40");
    // The end of one leaves the other and the slice.
    drop(first.stdin.take());
    assert!(first.wait().unwrap().success());
    assert!(second.try_wait().unwrap().is_none());
    assert_eq!(weight(), "40");
    drop(second.stdin.take());
    assert!(second.wait().unwrap().success());
    systemctl(&["stop", slice]);
    systemctl(&["revert", slice]);
}
