#![cfg(feature = "integration")]

use hgl_ai_kit::testing::player::{Contracts, UnitToml};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

#[path = "../tests/inputs/mod.rs"]
mod inputs;

/// The built command: `bin/hgl-ai` beside the pack's `tests/`, else Cargo's. A pack
/// without it fails; it never falls back to the build that made it.
fn binary() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        return dir.parent().unwrap().join("bin/hgl-ai");
    }
    env!("CARGO_BIN_EXE_hgl-ai").into()
}

fn err(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

fn cap(args: &[&str]) -> Command {
    let mut cmd = in_step(Command::new(binary()));
    cmd.arg("cap").args(args);
    cmd
}

/// `cmd` in the step that runs this test. In a sandbox its caps can take no share, and the
/// cap of the step, which holds them, may be of a version without shares. So they run as in
/// a step that was admitted. The cases of the admission itself remove `POOLED_ENV`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn in_step(mut cmd: Command) -> Command {
    if hgl_ai_cap::host::confined() {
        cmd.env(hgl_ai_cap::POOLED_ENV, "1");
    }
    cmd
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn in_step(cmd: Command) -> Command {
    cmd
}

fn soft_warning(line: &str) -> Value {
    let warning: Value = serde_json::from_str(line)
        .unwrap_or_else(|error| panic!("expected a soft warning, got {line:?}: {error}"));
    assert_eq!(warning["cap"], "soft", "{line}");
    warning
}

fn line_record(line: &str) -> Value {
    let record: Value = serde_json::from_str(line)
        .unwrap_or_else(|error| panic!("expected a cap line record, got {line:?}: {error}"));
    assert!(
        matches!(record["cap"].as_str(), Some("soft" | "waiting")),
        "{line}"
    );
    record
}

/// Build a record from what the executable actually wrote. A result is
/// always last, and may never be followed by another result or error.
fn check(args: &[&str], out: &Output) -> Value {
    let code = out.status.code().unwrap();
    let mut record = json!({"args":args,"exit":code,"lines":[]});
    let stderr = err(out);
    let mut lines = stderr.lines().collect::<Vec<_>>();
    let last = lines.pop().expect("no result or error");
    for line in lines {
        // Plain-text diagnostics (e.g. method warning) are outside structured records.
        if line.starts_with("hgl-ai cap: ") {
            continue;
        }
        record["lines"]
            .as_array_mut()
            .unwrap()
            .push(line_record(line));
    }
    if last.starts_with("hgl-ai cap: ") {
        record["error"] = json!(last);
    } else {
        let result: Value = serde_json::from_str(last).unwrap_or_else(|_| panic!("{stderr}"));
        assert_eq!(result["status"], code);
        if result["admitted"] == false {
            assert_eq!(code, 125);
            assert!(result.get("command_status").is_none(), "{result}");
        } else if result["memory_limit"] == false
            && result["time_limit"] == false
            && result["stopped"] == false
        {
            assert_eq!(result["command_status"], code);
        }
        record["result"] = result;
    }
    let inputs = inputs::Inputs::new();
    let unit = UnitToml::load(&inputs.unit_toml()).unwrap();
    assert_eq!(unit.provides, ["cmd.cap.run.v2", "cmd.cap.run.v3"]);
    assert!(unit.consumes.is_empty());
    let mut schemas = Contracts::open(&[inputs.contracts()]).unwrap();
    let errors = schemas.check("cmd.cap.run.v3", &record);
    assert!(errors.is_empty(), "cmd.cap.run.v3: {errors:?} {record}");
    record
}

#[test]
fn a_cap_child_argument_that_is_not_utf8_still_runs() {
    use std::os::unix::ffi::OsStrExt as _;
    let arg = std::ffi::OsStr::from_bytes(b"a\xffb");
    let out = in_step(Command::new(binary()))
        .args(["cap", "1G", "--time", "20s", "--", "/bin/echo"])
        .arg(arg)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"a\xffb\n");
}
#[test]
fn cap_passes_status_and_reports_limits() {
    let cap = |args: &[&str]| {
        in_step(Command::new(binary()))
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
    let args = ["512M", "--time", "1", "--kill-after", "1", "--", "cat"];
    let timed = blocked(&args);
    assert_eq!(check(&args, &timed)["result"]["time_limit"], true);
    assert_eq!(timed.status.code(), Some(143), "{}", err(&timed));
    assert!(
        err(&timed).contains("the 1s time limit was reached"),
        "{}",
        err(&timed)
    );

    let usage = cap(&["lots", "--", "true"]);
    assert_eq!(usage.status.code(), Some(2));
    assert!(err(&usage).contains("invalid size"), "{}", err(&usage));
    let missing = cap(&["64M", "--", "hgl-ai-no-such-command"]);
    assert_eq!(missing.status.code(), Some(127));
}

fn blocked(args: &[&str]) -> Output {
    let mut child = cap(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _input = child.stdin.take().unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn command_exits_and_errors_are_distinct() {
    for (args, status, ran) in [
        (vec!["1G", "--", "true"], 0, true),
        (vec!["1G", "--", "sh", "-c", "exit 101"], 101, true),
        (vec!["1G", "--", "sh", "-c", "exit 127"], 127, true),
        (vec!["1G", "--", "sh", "-c", "exit 137"], 137, true),
        (vec!["1G", "--", "hgl-ai-no-such-command"], 127, false),
        (vec!["1G", "--", "."], 126, false),
        (vec!["1G", "--soft", "0G", "--", "true"], 2, false),
        (vec!["1G", "--soft-time", "2x", "--", "true"], 2, false),
        (vec!["1G", "--profile", "unknown", "--", "true"], 2, false),
    ] {
        let record = check(&args, &cap(&args).output().unwrap());
        assert_eq!(record["exit"], status, "{record}");
        assert_eq!(record["result"].is_object(), ran, "{record}");
    }
}

#[test]
fn both_soft_warnings_arrive_before_the_command_is_released() {
    let args = ["1G", "--soft-time", "0s", "--soft", "1B", "--", "cat"];
    check_soft_warnings(&args, None);
}

#[test]
fn soft_time_warning_reports_the_monotonic_launch_deadline() {
    let args = [
        "1G",
        "--time",
        "1h",
        "--soft-time",
        "0s",
        "--soft",
        "1B",
        "--",
        "cat",
    ];
    check_soft_warnings(&args, Some(3_600_000));
}

fn monotonic_ms() -> u64 {
    #[cfg(target_os = "linux")]
    let clock = libc::CLOCK_MONOTONIC;
    #[cfg(target_os = "macos")]
    let clock = libc::CLOCK_UPTIME_RAW;
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: now is writable and the host supports this clock.
    assert_eq!(unsafe { libc::clock_gettime(clock, &mut now) }, 0);
    now.tv_sec as u64 * 1000 + now.tv_nsec as u64 / 1_000_000
}

fn check_soft_warnings(args: &[&str], hard_limit_ms: Option<u64>) {
    let before_launch = hard_limit_ms.map(|_| monotonic_ms());
    let mut child = cap(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut lines = String::new();
    let mut warnings = 0;
    while warnings < 2 {
        let start = lines.len();
        assert_ne!(stderr.read_line(&mut lines).unwrap(), 0, "{lines}");
        let line = lines[start..].trim_end_matches(['\r', '\n']);
        if serde_json::from_str::<Value>(line).is_ok_and(|v| v["cap"] == "waiting") {
            continue;
        }
        soft_warning(line);
        warnings += 1;
    }
    let after_warning = hard_limit_ms.map(|_| monotonic_ms());
    child.stdin.take().unwrap().write_all(b"continued").unwrap();
    let mut out = child.wait_with_output().unwrap();
    assert_eq!(out.stdout, b"continued");
    assert_ne!(stderr.read_line(&mut lines).unwrap(), 0);
    assert_eq!(stderr.read_line(&mut lines).unwrap(), 0);
    out.stderr = lines.into_bytes();
    let record = check(args, &out);
    assert_eq!(record["exit"], 0);
    let soft_lines: Vec<&Value> = record["lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["cap"] == "soft")
        .collect();
    assert_eq!(soft_lines[0]["soft"], "0s");
    assert_eq!(soft_lines[1]["soft"], "1B");
    let time = soft_lines[0];
    assert!(soft_lines[1].get("hard_at_ms").is_none(), "{record}");
    if let Some(limit) = hard_limit_ms {
        let deadline = time["hard_at_ms"].as_u64().expect("hard deadline in ms");
        let bounds = before_launch.unwrap() + limit..=after_warning.unwrap() + limit;
        assert!(bounds.contains(&deadline), "{record}, expected {bounds:?}");
    } else {
        assert!(time.get("hard_at_ms").is_none(), "{record}");
    }
    assert!(record["result"]["peak_bytes"].as_u64().unwrap() > 0);
}

#[test]
fn hard_time_limit_stops_a_term_resistant_tree() {
    let args = [
        "1G",
        "--time",
        "1",
        "--kill-after",
        "0",
        "--",
        "sh",
        "-c",
        "trap '' TERM; exec 3<&0; cat <&3 & echo $$ $!; wait",
    ];
    let out = blocked(&args);
    let record = check(&args, &out);
    assert_eq!(record["result"]["time_limit"], true, "{record}");
    assert_eq!(record["result"]["killed"], true);
    assert_eq!(record["exit"], 137);
    let ids = String::from_utf8(out.stdout).unwrap();
    assert_eq!(ids.split_whitespace().count(), 2);
    for pid in ids.split_whitespace() {
        assert!(
            hgl_ai_cap::procs::get(pid.parse().unwrap()).is_none_or(|p| p.zombie),
            "{pid} survived"
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn leader_exit_sends_term_through_a_detached_session() {
    // The leader exits only after the detached shell's child has its trap
    // installed. Keep stdin open so the child cannot finish by reading EOF.
    let dir = tempfile::tempdir().unwrap();
    let args = [
        "1G",
        "--",
        "sh",
        "-ec",
        r#"mkfifo ready
        exec 3<&0
        setsid sh -c 'sh -c "$1" <&3 & wait' sh "$1" &
        read -r event <ready"#,
        "sh",
        r#"trap 'echo received; exit 0' TERM
        echo ready >ready
        read -r event"#,
    ];
    let mut child = cap(&args)
        .current_dir(dir.path())
        .env("XDG_RUNTIME_DIR", dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _input = child.stdin.take().unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(check(&args, &out)["exit"], 0);
    assert_eq!(out.stdout, b"received\n");
}

/// The method a run gets here without a fault: `scope`, or `rlimit` without user systemd.
#[cfg(target_os = "linux")]
fn method() -> Value {
    let args = ["512M", "--", "true"];
    check(&args, &cap(&args).output().unwrap())["result"]["method"].clone()
}

#[test]
#[cfg(target_os = "linux")]
fn a_command_that_loses_the_scope_report_runs_once() {
    let method = method();
    for (lose, status) in [
        (r#"find "$TMPDIR" -type f -delete"#, 0),
        (r#"find "$TMPDIR" -type f -delete"#, 3),
        (
            r#"for f in "$TMPDIR"/*; do if [ -f "$f" ]; then : >"$f"; fi; done"#,
            3,
        ),
        (r#"rm -rf "$TMPDIR""#, 3),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let script = format!("echo ran; {lose}; exit {status}");
        let args = ["512M", "--", "sh", "-c", script.as_str()];
        let out = cap(&args).env("TMPDIR", dir.path()).output().unwrap();
        let record = check(&args, &out);
        assert_eq!(out.stdout, b"ran\n", "{lose}: {record}");
        assert_eq!(record["exit"], status, "{lose}: {record}");
        assert_eq!(record["result"]["method"], method, "{lose}: {record}");
        assert_eq!(record["result"]["started"], true, "{lose}: {record}");
    }
}

/// A file size limit of 0 fails every write to the report, as a full filesystem does.
/// The command writes to a pipe, which has no such limit.
#[test]
#[cfg(target_os = "linux")]
fn an_unwritable_scope_report_falls_back_before_the_command_runs() {
    let args = ["512M", "--", "sh", "-c", "echo ran; exit 5"];
    let out = in_step(Command::new("sh"))
        .args(["-c", r#"trap '' XFSZ; ulimit -f 0; exec "$@""#, "sh"])
        .arg(binary())
        .arg("cap")
        .args(args)
        .output()
        .unwrap();
    let record = check(&args, &out);
    assert_eq!(out.stdout, b"ran\n", "{record}");
    assert_eq!(record["exit"], 5, "{record}");
    assert_eq!(record["result"]["method"], "rlimit", "{record}");
}

/// A scope that never starts still leaves the run to the fallback, once.
#[test]
#[cfg(target_os = "linux")]
fn a_scope_that_fails_to_start_falls_back_once() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("systemd-run");
    std::fs::write(
        &fake,
        "#!/bin/sh\ncase \" $* \" in *--property=MemoryMax=*) exit 1;; esac\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap()
    );
    let args = ["512M", "--", "sh", "-c", "echo ran; exit 5"];
    let out = cap(&args).env("PATH", path).output().unwrap();
    let record = check(&args, &out);
    assert_eq!(out.stdout, b"ran\n", "{record}");
    assert_eq!(record["exit"], 5, "{record}");
    assert_eq!(record["result"]["method"], "rlimit", "{record}");
}

#[test]
fn resident_helper() {
    if std::env::var_os("CAP_RESIDENT_HELPER").is_some() {
        let v = vec![42u8; 32 << 20];
        std::hint::black_box(&v);
        std::thread::park();
        std::hint::black_box(v);
    }
}

#[test]
fn hard_memory_limit_reports_the_sampled_peak() {
    // Select the sampled method even on a host with a user bus. This proof
    // runs on both platforms without requesting a kernel OOM.
    let dir = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let args = [
        "16M",
        "--no-address-limit",
        "--",
        exe.to_str().unwrap(),
        "--exact",
        "resident_helper",
    ];
    let out = cap(&args)
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("CAP_RESIDENT_HELPER", "1")
        .output()
        .unwrap();
    let record = check(&args, &out);
    assert_eq!(record["exit"], 137, "{record}");
    assert_eq!(record["result"]["memory_limit"], true);
    assert!(record["result"]["peak_bytes"].as_u64().unwrap() > 16 << 20);
}

// The macOS gate itself runs under Seatbelt. In that environment require
// refusal before exec, even when the outer profile allows the test directory.
// Everywhere else require the payload to run and enforce the grants.
fn checked_sandbox_run(args: &[&str], out: &Output) -> bool {
    let record = check(args, out);
    if cfg!(target_os = "macos") && hgl_ai_cap::seatbelt::probe::is_confined().unwrap() {
        assert_eq!(record["exit"], 1);
        assert_eq!(
            record["error"],
            "hgl-ai cap: cannot apply a nested Seatbelt profile"
        );
        assert!(out.stdout.is_empty());
        false
    } else {
        assert_eq!(record["exit"], 0, "{record}");
        true
    }
}

#[test]
fn fetch_reads_the_checkout_and_writes_only_to_disjoint_grants() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("work/src")).unwrap();
    std::fs::create_dir(root.join("cache")).unwrap();
    let manifest = root.join("work/Cargo.toml");
    std::fs::write(&manifest, "fixture").unwrap();
    let args = [
        "1G",
        "--profile",
        "fetch",
        "--writable",
        "cache",
        "--readable",
        "work",
        "--",
        "sh",
        "-ec",
        r#"cat work/Cargo.toml > cache/copy
        if (echo forbidden > work/Cargo.toml) 2>/dev/null; then exit 11; fi
        if (echo forbidden > work/src/new) 2>/dev/null; then exit 12; fi
        if rm work/Cargo.toml 2>/dev/null; then exit 13; fi"#,
    ];
    let out = cap(&args).current_dir(root).output().unwrap();
    if checked_sandbox_run(&args, &out) {
        assert_eq!(std::fs::read(root.join("cache/copy")).unwrap(), b"fixture");
    }
    assert_eq!(std::fs::read(manifest).unwrap(), b"fixture");
    assert!(!root.join("work/src/new").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn fetch_rejects_overlapping_writes_before_exec() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("work/src")).unwrap();
    std::fs::create_dir(root.join("other")).unwrap();
    // The second checkout is held to the same rule as the first.
    for first in ["work", "other"] {
        for extra in [".", "work", "work/src"] {
            let args = [
                "1G",
                "--profile",
                "fetch",
                "--readable",
                first,
                "--readable",
                "work",
                "--writable",
                extra,
                "--",
                "echo",
                "ran",
            ];
            let out = cap(&args).current_dir(root).output().unwrap();
            assert_eq!(
                check(&args, &out)["error"],
                "hgl-ai cap: fetch writes overlap the checkout"
            );
            assert!(out.stdout.is_empty());
        }
    }
}

// Git's own fetch writes its clone, wherever the clone stands among the grants.
#[test]
fn every_writable_grant_of_a_fetch_is_writable() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for grants in [vec!["clone"], vec!["clone", "tmp"], vec!["tmp", "clone"]] {
        for name in ["clone", "tmp"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        let mut args = vec!["1G", "--profile", "fetch"];
        for dir in &grants {
            args.extend(["--writable", dir]);
        }
        args.extend([
            "--",
            "sh",
            "-ec",
            r#"for d; do echo ok > "$d/new"; done"#,
            "sh",
        ]);
        args.extend(&grants);
        let out = cap(&args).current_dir(root).output().unwrap();
        let ran = checked_sandbox_run(&args, &out);
        for name in ["clone", "tmp"] {
            let written = ran && grants.contains(&name);
            assert_eq!(root.join(name).join("new").exists(), written, "{grants:?}");
            std::fs::remove_dir_all(root.join(name)).unwrap();
        }
    }
}

/// What a change of a file's metadata would alter. Any change sets the last two.
fn state(path: &std::path::Path) -> [i64; 6] {
    use std::os::unix::fs::MetadataExt;
    let m = path.symlink_metadata().unwrap();
    let (mode, owner) = (m.mode().into(), m.uid().into());
    [
        mode,
        owner,
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    ]
}

/// The listing and the extraction of a recipe source, as the builder runs them.
#[test]
fn a_source_run_extracts_into_its_run_directory_and_writes_nowhere_else() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["made/tree", "run/tree", "other"] {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    let file = root.join("made/tree/file");
    std::fs::write(&file, "fixture").unwrap();
    // The archive's mode and time, which the extraction sets.
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o500)).unwrap();
    let times = std::fs::FileTimes::new().set_modified(old);
    std::fs::File::open(&file)
        .unwrap()
        .set_times(times)
        .unwrap();
    std::fs::write(root.join("other/private"), "private").unwrap();
    let before = ["other", "other/private"].map(|name| state(&root.join(name)));
    let made = Command::new("tar")
        .args(["-czf", "run/archive", "-C", "made/tree", "file"])
        // On macOS, no second entry for the file's attributes.
        .env("COPYFILE_DISABLE", "1")
        .current_dir(root)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let run = |command: &[&str]| {
        let mut args = vec!["1G", "--time", "5m", "--profile", "source"];
        args.extend(["--writable", "run", "--"]);
        args.extend(command);
        let out = cap(&args).current_dir(root).output().unwrap();
        (checked_sandbox_run(&args, &out), out)
    };
    let (ran, out) = run(&["tar", "-tf", "run/archive"]);
    if ran {
        assert_eq!(out.stdout, b"file\n");
    }
    let (ran, _) = run(&["tar", "-xf", "run/archive", "-C", "run/tree"]);
    if ran {
        assert_eq!(
            std::fs::read(root.join("run/tree/file")).unwrap(),
            b"fixture"
        );
        let made = root.join("run/tree/file").metadata().unwrap();
        assert_eq!(made.permissions().mode() & 0o7777, 0o500);
        assert_eq!(made.modified().unwrap(), old);
    }
    run(&[
        "sh",
        "-ec",
        r#"if tar -xf run/archive -C other 2>/dev/null; then exit 11; fi
        if (echo no > other/new) 2>/dev/null; then exit 12; fi
        if (echo no > new) 2>/dev/null; then exit 13; fi
        if cat other/private 2>/dev/null; then exit 14; fi
        for name in other other/private; do
            if chmod 700 "$name" 2>/dev/null; then exit 15; fi
            if touch -t 200001010000 "$name" 2>/dev/null; then exit 16; fi
        done
        chmod 700 run/tree/file
        touch -t 200001010000 run/tree/file"#,
    ]);
    let after = ["other", "other/private"].map(|name| state(&root.join(name)));
    assert_eq!(after, before);
    assert!(!root.join("new").exists());
    let left: Vec<_> = std::fs::read_dir(root.join("other"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["private"]);
}

/// Runs only as the command of the test below, with `run` writable, and `other/file`
/// outside it both by name and as standard input.
#[test]
#[cfg(target_os = "linux")]
fn metadata_helper() {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let Some(root) = std::env::var_os("CAP_METADATA").map(PathBuf::from) else {
        return;
    };
    // FS_IOC_SETFLAGS, and the number of fchmodat2, which libc may not wrap.
    const SET_FLAGS: usize = 0x4008_6602;
    const FCHMODAT2: libc::c_long = 452;
    let call = |nr: libc::c_long, args: [usize; 5]| {
        let [a, b, c, d, e] = args;
        // SAFETY: each pointer among the arguments is null or to a value that is live.
        errno(unsafe { libc::syscall(nr, a, b, c, d, e) })
    };
    let here = libc::AT_FDCWD as usize;
    let (itself, empty) = (
        libc::AT_SYMLINK_NOFOLLOW as usize,
        libc::AT_EMPTY_PATH as usize,
    );
    let times = [0i64; 4];
    let times = times.as_ptr() as usize;

    let dir = std::fs::File::open(root.join("run")).unwrap();
    let dir = dir.as_raw_fd() as usize;
    let absolute = root.join("other/file");
    // `run/leads` is a link to the file outside.
    for (at, name) in [
        (here, absolute.to_str().unwrap()),
        (here, "other/file"),
        (here, "other"),
        (here, "run/leads"),
        (here, "run/../other/file"),
        (here, "/proc/self/cwd/other/file"),
        (here, "/proc/self/fd/0"),
        (dir, "../other/file"),
        (dir, "leads"),
        (dir, ".."),
    ] {
        let path = CString::new(name).unwrap();
        let path = path.as_ptr() as usize;
        for (nr, args) in [
            (libc::SYS_fchmodat, [at, path, 0o700, 0, 0]),
            (FCHMODAT2, [at, path, 0o700, 0, 0]),
            (libc::SYS_utimensat, [at, path, times, 0, 0]),
            (libc::SYS_utimensat, [at, path, 0, 0, 0]),
        ] {
            assert_eq!(call(nr, args), libc::EPERM, "{name} {nr}");
        }
        #[cfg(target_arch = "x86_64")]
        if at == here {
            assert_eq!(
                call(libc::SYS_chmod, [path, 0o700, 0, 0, 0]),
                libc::EPERM,
                "{name}"
            );
        }
    }

    // Open files: standard input, and one opened by its place only.
    let pinned = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(&absolute)
        .unwrap();
    let none = c"".as_ptr() as usize;
    for fd in [0, pinned.as_raw_fd() as usize] {
        for (nr, args) in [
            (libc::SYS_fchmod, [fd, 0o700, 0, 0, 0]),
            (FCHMODAT2, [fd, none, 0o700, empty, 0]),
            (libc::SYS_utimensat, [fd, 0, times, 0, 0]),
            (libc::SYS_utimensat, [fd, none, times, empty, 0]),
        ] {
            assert_eq!(call(nr, args), libc::EPERM, "{fd} {nr}");
        }
    }

    // Refused for every file, the run's own too.
    let file = root.join("run/file");
    let path = CString::new(file.to_str().unwrap()).unwrap();
    let path = path.as_ptr() as usize;
    let name = c"user.cap".as_ptr() as usize;
    let keep = usize::MAX;
    for (nr, args) in [
        (libc::SYS_fchownat, [here, path, keep, keep, 0]),
        (libc::SYS_fchown, [0, keep, keep, 0, 0]),
        (libc::SYS_setxattr, [path, name, name, 1, 0]),
        (libc::SYS_fsetxattr, [0, name, name, 1, 0]),
        (libc::SYS_removexattr, [path, name, 0, 0, 0]),
    ] {
        assert_eq!(call(nr, args), libc::EPERM, "{nr}");
    }
    let flags = 0i64;
    let flags = &raw const flags as usize;
    assert_eq!(
        call(libc::SYS_ioctl, [0, SET_FLAGS, flags, 0, 0]),
        libc::ENOTTY
    );
    // A listener of its own. The kernel would refuse the null filter with EFAULT.
    let listener = [
        libc::SECCOMP_SET_MODE_FILTER as usize,
        libc::SECCOMP_FILTER_FLAG_NEW_LISTENER as usize,
        0,
        0,
        0,
    ];
    assert_eq!(call(libc::SYS_seccomp, listener), libc::EACCES);
    #[cfg(target_arch = "x86_64")]
    {
        assert_eq!(call(libc::SYS_utimes, [path, 0, 0, 0, 0]), libc::EPERM);
        // fchmod, fchown and utimensat.
        for (nr, args) in [(94, [0, 0o700, 0]), (95, [0, -1, -1]), (320, [0, 0, 0])] {
            assert_eq!(call32(nr, args), -libc::EPERM, "{nr}");
        }
        assert_eq!(call32(54, [0, 0x4004_6602, 0]), -libc::ENOTTY);
    }

    // What stays, by each way to name a file of the run.
    let mode = |path: &std::path::Path| path.metadata().unwrap().mode() & 0o7777;
    let set = |path: &std::path::Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set(&file, 0o640);
    assert_eq!(mode(&file), 0o640);
    let open = std::fs::File::open(&file).unwrap();
    open.set_permissions(std::fs::Permissions::from_mode(0o600))
        .unwrap();
    assert_eq!(mode(&file), 0o600);
    let fd = open.as_raw_fd() as usize;
    assert_eq!(call(libc::SYS_utimensat, [fd, 0, times, 0, 0]), 0);
    assert_eq!(file.metadata().unwrap().mtime(), 0);
    let by_fd = CString::new(format!("/proc/self/fd/{fd}")).unwrap();
    let by_fd = [here, by_fd.as_ptr() as usize, 0o640, 0, 0];
    assert_eq!(call(libc::SYS_fchmodat, by_fd), 0);
    let short = c"file".as_ptr() as usize;
    assert_eq!(call(FCHMODAT2, [dir, short, 0o400, itself, 0]), 0);
    assert_eq!(mode(&file), 0o400);
    // A link itself has times and no mode.
    let link = c"leads".as_ptr() as usize;
    assert_eq!(call(libc::SYS_utimensat, [dir, link, times, itself, 0]), 0);
    let leads = root.join("run/leads").symlink_metadata().unwrap();
    assert_eq!((leads.mtime(), leads.mtime_nsec()), (0, 0));
    let link = [dir, link, 0o700, itself, 0];
    assert_eq!(call(FCHMODAT2, link), libc::EOPNOTSUPP);
    // A directory that its mode closes can be opened again.
    let sub = root.join("run/sub");
    std::fs::create_dir(&sub).unwrap();
    set(&sub, 0);
    set(&sub, 0o700);
    let dot = c".".as_ptr() as usize;
    assert_eq!(call(libc::SYS_utimensat, [dir, dot, times, 0, 0]), 0);

    // Only a directory can have a last slash.
    let change = |path: &str, mode| {
        let path = CString::new(path).unwrap();
        call(FCHMODAT2, [here, path.as_ptr() as usize, mode, 0, 0])
    };
    assert_eq!(change("run/sub/", 0o710), 0);
    assert_eq!(change("run/sub/.", 0o700), 0);
    let before = state(&file);
    for name in ["run/file", &format!("/proc/self/fd/{fd}")] {
        for end in ["/", "/."] {
            let path = CString::new(format!("{name}{end}")).unwrap();
            let path = path.as_ptr() as usize;
            for (nr, args) in [
                (libc::SYS_fchmodat, [here, path, 0o700, 0, 0]),
                (FCHMODAT2, [here, path, 0o700, itself, 0]),
                (libc::SYS_utimensat, [here, path, 0, 0, 0]),
                (libc::SYS_utimensat, [here, path, 0, itself, 0]),
            ] {
                assert_eq!(call(nr, args), libc::ENOTDIR, "{name}{end} {nr}");
            }
        }
    }
    assert_eq!(state(&file), before);

    // The longest path, and one byte more. Neither starts at the start of a page.
    let mut pages = vec![0u8; 3 * 4096];
    let start = 4096 - pages.as_ptr() as usize % 4096 + 100;
    for (first, dots, want) in [("run//", 2043, 0), ("run/", 2044, libc::ENAMETOOLONG)] {
        let path = format!("{first}{}file", "./".repeat(dots));
        assert_eq!(path.len(), if want == 0 { 4095 } else { 4096 });
        pages[start..start + path.len()].copy_from_slice(path.as_bytes());
        let path = pages[start..].as_ptr() as usize;
        assert_eq!(call(FCHMODAT2, [here, path, 0o440, 0, 0]), want);
    }

    // Its own working directory, which is not cap's. The same name exists below both.
    let near = sub.join("run/file");
    std::fs::create_dir(sub.join("run")).unwrap();
    std::fs::write(&near, "near").unwrap();
    std::os::unix::fs::symlink("/proc/self/cwd", sub.join("here")).unwrap();
    std::env::set_current_dir(&sub).unwrap();
    let before = state(&file);
    for (path, bits) in [
        ("run/file", 0o711),
        ("/proc/self/cwd/run/file", 0o722),
        ("/proc/thread-self/cwd/run/file", 0o733),
    ] {
        assert_eq!(change(path, bits), 0, "{path}");
        assert_eq!(mode(&near), bits as u32, "{path}");
    }
    // Through a link cap would find its own, so this is refused.
    assert_eq!(change("here/run/file", 0o744), libc::ELOOP);
    assert_eq!(mode(&near), 0o733);
    assert_eq!(state(&file), before);
}

/// Neither by name, through a link nor by an open file. What the run owns it can change.
#[test]
#[cfg(target_os = "linux")]
fn a_source_run_changes_metadata_in_its_own_directory_only() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    for dir in ["run", "other"] {
        std::fs::create_dir(root.join(dir)).unwrap();
        std::fs::write(root.join(dir).join("file"), dir).unwrap();
    }
    std::os::unix::fs::symlink("../other/file", root.join("run/leads")).unwrap();
    let outside = ["", "other", "other/file"].map(|name| root.join(name));
    let before = outside.each_ref().map(|path| state(path));
    let exe = std::env::current_exe().unwrap();
    let args = [
        "1G",
        "--profile",
        "source",
        "--writable",
        "run",
        "--",
        exe.to_str().unwrap(),
        "--exact",
        "metadata_helper",
        // The process's first thread, which any kernel lets cap serve.
        "--test-threads=1",
    ];
    let out = cap(&args)
        .current_dir(&root)
        .env("CAP_METADATA", &root)
        .stdin(std::fs::File::open(root.join("other/file")).unwrap())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("1 passed"), "{out:?}");
    check(&args, &out);
    assert_eq!(outside.each_ref().map(|path| state(path)), before);
}

/// Runs only as the command of the test below, which gives the address it listens on.
#[test]
fn source_network_helper() {
    use std::io::ErrorKind::PermissionDenied;
    use std::net::{TcpListener, TcpStream, UdpSocket};
    let Some(address) = std::env::var_os("CAP_SOURCE_NETWORK") else {
        return;
    };
    let near = TcpStream::connect(address.to_str().unwrap()).map(drop);
    if std::env::var_os("CAP_SOURCE_OPEN").is_some() {
        near.unwrap();
        return;
    }
    let refused =
        |made: std::io::Result<()>| assert_eq!(made.unwrap_err().kind(), PermissionDenied);
    refused(near);
    // An address of no host (RFC 5737): the sandbox answers, not the network.
    refused(TcpStream::connect("192.0.2.1:443").map(drop));
    refused(TcpListener::bind("127.0.0.1:0").map(drop));
    refused(
        UdpSocket::bind("127.0.0.1:0")
            .and_then(|udp| udp.send_to(b"x", "192.0.2.1:53"))
            .map(drop),
    );
    #[cfg(target_os = "linux")]
    {
        for family in [
            libc::AF_UNIX,
            libc::AF_INET,
            libc::AF_INET6,
            libc::AF_NETLINK,
            libc::AF_PACKET,
            libc::AF_VSOCK,
        ] {
            // SAFETY: socket takes no pointers.
            let made = unsafe { libc::socket(family, libc::SOCK_DGRAM, 0) };
            assert_eq!(errno(made.into()), libc::EACCES, "{family}");
        }
        let mut ends = [0; 2];
        // SAFETY: ends has room for the two descriptors.
        let made =
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, ends.as_mut_ptr()) };
        assert_eq!(errno(made.into()), libc::EACCES);
        // SAFETY: the filter refuses it before the kernel looks at the null pointer.
        let ring = unsafe { libc::syscall(libc::SYS_io_uring_setup, 1, 0) };
        assert_eq!(errno(ring), libc::EPERM);
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    for (nr, family) in [(102, 1), (359, libc::AF_INET), (360, libc::AF_UNIX)] {
        let made = call32(nr, [family, libc::SOCK_STREAM, 0]);
        assert_eq!(made, -libc::EACCES, "{nr}");
    }
}

/// Neither loopback nor another host. The first run shows that the listener is there.
#[test]
fn a_source_run_has_no_network() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let exe = std::env::current_exe().unwrap();
    let command = [
        "--",
        exe.to_str().unwrap(),
        "--exact",
        "source_network_helper",
    ];
    for open in [true, false] {
        let mut args = vec!["1G"];
        if !open {
            args.extend(["--profile", "source"]);
        }
        args.extend(command);
        let mut cmd = cap(&args);
        cmd.env("CAP_SOURCE_NETWORK", &address);
        if open {
            cmd.env("CAP_SOURCE_OPEN", "1");
        }
        let out = cmd.output().unwrap();
        if open {
            assert_eq!(check(&args, &out)["exit"], 0, "{out:?}");
        } else if !checked_sandbox_run(&args, &out) {
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("1 passed"), "{out:?}");
    }
}

// A step reads its source and the shared clone, and writes only its build directory.
#[test]
fn a_readable_directory_is_never_writable_and_can_hold_a_writable_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["src/build", "clone", "private"] {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    for name in ["src/file", "clone/file", "private/file"] {
        std::fs::write(root.join(name), "fixture").unwrap();
    }
    // Without a profile a readable directory alone selects a sandbox too.
    for profile in [
        vec!["--profile", "build"],
        vec!["--profile", "test"],
        vec![],
    ] {
        for writable in [true, false] {
            let mut args = vec!["1G"];
            args.extend(&profile);
            args.extend(["--readable", "src", "--readable", "clone"]);
            if writable {
                args.extend(["--writable", "src/build"]);
            }
            args.extend([
                "--",
                "sh",
                "-ec",
                r#"cat src/file clone/file
                if (echo no > src/file) 2>/dev/null; then exit 11; fi
                if (echo no > src/new) 2>/dev/null; then exit 12; fi
                if (echo no > clone/new) 2>/dev/null; then exit 13; fi
                if rm clone/file 2>/dev/null; then exit 14; fi
                if cat private/file 2>/dev/null; then exit 15; fi
                if (echo ok > src/build/out) 2>/dev/null; then
                  test "$1" = true || exit 16
                else
                  test "$1" = false || exit 17
                fi"#,
                "sh",
                if writable { "true" } else { "false" },
            ]);
            let out = cap(&args).current_dir(root).output().unwrap();
            let ran = checked_sandbox_run(&args, &out);
            if ran {
                assert_eq!(out.stdout, b"fixturefixture");
            }
            let built = root.join("src/build/out");
            assert_eq!(built.exists(), ran && writable);
            if built.exists() {
                std::fs::remove_file(built).unwrap();
            }
        }
    }
    for name in ["src/file", "clone/file"] {
        assert_eq!(std::fs::read(root.join(name)).unwrap(), b"fixture");
    }
}

/// A HOME as the single-user install makes it, with a credential, and the person's own.
#[cfg(target_os = "macos")]
fn single_user_home(root: &std::path::Path) -> PathBuf {
    let home = root.join("stack");
    for dir in [home.join("single-user"), root.join("person")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for file in [
        home.join("single-user/credential"),
        root.join("person/file"),
    ] {
        std::fs::write(file, "private").unwrap();
    }
    home
}

/// Run `script` under each profile, with `work` writable and as its directory. It gets
/// `work` as `$WORK` and `params` as its parameters, and has to reach its end.
///
/// The script runs under `-e`. There the shell of macOS gives 1 for a start that is refused,
/// as for a program that ran and failed. Without `-e` it gives 126, so a script starts what
/// has to be refused in a `/bin/sh -c` of its own.
#[cfg(target_os = "macos")]
fn in_every_profile(
    home: &std::path::Path,
    work: &std::path::Path,
    script: &str,
    params: &[&std::path::Path],
) {
    let profiles = [
        "seat",
        "implementor",
        "reviewer",
        "build",
        "test",
        "fetch",
        "source",
    ];
    in_profiles(&profiles, home, work, &[], script, params, &[]);
}

/// As [`in_every_profile`], under `profiles` alone, with the directories `readable` and with
/// `env` set for cap.
#[cfg(target_os = "macos")]
fn in_profiles(
    profiles: &[&str],
    home: &std::path::Path,
    work: &std::path::Path,
    readable: &[&std::path::Path],
    script: &str,
    params: &[&std::path::Path],
    env: &[(&str, &str)],
) {
    let script = format!("WORK=$1; shift\n{script}\necho ok > \"$WORK/out\"");
    let work_arg = work.to_str().unwrap();
    for profile in profiles {
        let mut args = vec!["1G", "--profile", profile, "--writable", work_arg];
        for dir in readable {
            args.extend(["--readable", dir.to_str().unwrap()]);
        }
        args.extend(["--", "/bin/sh", "-ceu", &script, "sh", work_arg]);
        args.extend(params.iter().map(|p| p.to_str().unwrap()));
        let out = cap(&args)
            .env("HOME", home)
            .envs(env.iter().copied())
            .current_dir(work)
            .output()
            .unwrap();
        if checked_sandbox_run(&args, &out) {
            std::fs::remove_file(work.join("out")).unwrap();
        }
    }
}

// What the single-user install asks of cap before it starts a service (hgl-ai#5423).
#[cfg(target_os = "macos")]
#[test]
fn a_single_user_stack_hides_its_credential_the_person_and_launchctl() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = single_user_home(&root);
    let work = root.join("work");
    std::fs::create_dir(&work).unwrap();
    let script = r#"for file do
    if (cat "$file") >/dev/null 2>&1; then exit 11; fi
done
code=0
/bin/sh -c '/bin/launchctl version >/dev/null 2>&1 || exit $?' || code=$?
test "$code" = 126 || exit 12"#;
    let hidden = [
        home.join("single-user/credential"),
        root.join("person/file"),
    ];
    in_every_profile(&home, &work, script, &[&hidden[0], &hidden[1]]);
}

/// The probe's own observation, in a run of [`no_profile_starts_the_keychain_tool`].
#[cfg(target_os = "macos")]
#[test]
fn keychain_probe_helper() {
    if std::env::var_os("CAP_KEYCHAIN_HELPER").is_some() {
        // Every Mac has this one.
        let keychain: PathBuf = ["/Library", "Keychains", "System.keychain"]
            .iter()
            .collect();
        assert!(hgl_ai_cap::seatbelt::probe::denies_keychain(&keychain).unwrap());
    }
}

// The tool could open a dialog and wait (hgl-ai#6561). `help` opens none, so a missing rule
// fails here without one. A shell gives 126 for a start that is refused, and 127 for a
// program that is not there. Then the probe asks the kernel and starts it itself.
#[cfg(target_os = "macos")]
#[test]
fn no_profile_starts_the_keychain_tool() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let single = single_user_home(&root);
    let (multi, work) = (root.join("multi"), root.join("work"));
    for dir in [&multi, &work] {
        std::fs::create_dir(dir).unwrap();
    }
    // In `work` each profile can run it.
    std::fs::copy(std::env::current_exe().unwrap(), work.join("probe")).unwrap();
    let script = r#"test -f /usr/bin/security || exit 11
code=0
/bin/sh -c '/usr/bin/security help >/dev/null 2>&1 || exit $?' || code=$?
test "$code" = 126 || exit 12
seen=$(CAP_KEYCHAIN_HELPER=1 "$WORK/probe" --exact keychain_probe_helper 2>&1) || {
    echo "$seen" >&2
    exit 13
}
case $seen in *"1 passed"*) ;; *) exit 14 ;; esac"#;
    for home in [&multi, &single] {
        in_every_profile(home, &work, script, &[]);
    }
}

// Apple's compiler makes an object between source and program. It belongs in the run's
// `TMPDIR`, never in the account's Darwin temporary directory (hgl-ai#6440). Under an outer
// profile, as in a Mac builder step, this checks nothing: it needs an unconfined Mac.
#[cfg(target_os = "macos")]
#[test]
fn the_real_clang_keeps_its_temporary_objects_in_the_runs_directory() {
    if hgl_ai_cap::seatbelt::probe::is_confined().unwrap() {
        return;
    }
    let ask = |program: &str, args: &[&str]| {
        let out = Command::new(program).args(args).output().unwrap();
        assert!(out.status.success(), "{program} {args:?}: {out:?}");
        let path = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim());
        path.canonicalize().unwrap()
    };
    let developer = ask("/usr/bin/xcode-select", &["-p"]);
    let clang = ask("/usr/bin/xcrun", &["--find", "clang"]);
    let sdk = ask("/usr/bin/xcrun", &["--sdk", "macosx", "--show-sdk-path"]);
    let account = ask("/usr/bin/getconf", &["DARWIN_USER_TEMP_DIR"]);
    // A name of the form that clang gives. Outside a profile the account can make it.
    let object = tempfile::Builder::new()
        .prefix("unit-")
        .suffix(".o")
        .tempfile_in(&account)
        .unwrap()
        .into_temp_path();
    let object_path = object.to_path_buf();
    object.close().unwrap();

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let single = single_user_home(&root);
    let (multi, work) = (root.join("multi"), root.join("work"));
    for dir in [&multi, &work, &work.join("tmp")] {
        std::fs::create_dir(dir).unwrap();
    }
    std::fs::write(work.join("unit.c"), "int main(void) { return 0; }\n").unwrap();
    // First cap's own directory, then one that a step sets, as the builder does.
    let script = r#"if (: > "$3") 2>/dev/null; then rm -f "$3"; exit 11; fi
for tmp in "$TMPDIR" "$PWD/tmp"; do
    TMPDIR=$tmp "$1" -isysroot "$2" -v unit.c -o program 2>log || { cat log >&2; exit 12; }
    grep -qF -- "-o $tmp/unit-" log || { cat log >&2; exit 13; }
    ./program || exit 14
    for left in "$tmp"/unit-*; do test ! -e "$left" || exit 15; done
    rm program
done"#;
    for home in [&multi, &single] {
        let profiles = ["build", "test", "implementor"];
        let params = [&*clang, &*sdk, &*object_path];
        in_profiles(&profiles, home, &work, &[&developer], script, &params, &[]);
        assert!(!object_path.exists());
    }
}

// A dependency's build script starts `cc` by its name. Preprocessed assembly, as in `psm`,
// needs a file between the two steps, and `/usr/bin/cc` would put that into the account's
// Darwin temporary directory (hgl-ai#7300). It needs an unconfined Mac.
#[cfg(target_os = "macos")]
#[test]
fn a_seat_compiles_c_and_assembly_with_the_cc_on_its_path() {
    if hgl_ai_cap::seatbelt::probe::is_confined().unwrap() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let single = single_user_home(&root);
    let (multi, work) = (root.join("multi"), root.join("work"));
    for dir in [&multi, &work] {
        std::fs::create_dir(dir).unwrap();
    }
    let main = "#include <stdio.h>\nint nothing(void);\nint main(void) { nothing(); return 0; }\n";
    std::fs::write(work.join("main.c"), main).unwrap();
    let assembly = "#define NAME _nothing\n.globl NAME\nNAME:\n    ret\n";
    std::fs::write(work.join("nothing.s"), assembly).unwrap();
    let script = r#"test "$(command -v cc)" != /usr/bin/cc || exit 11
test -d "$SDKROOT" || exit 12
cc -c main.c -o main.o 2>log || { cat log >&2; exit 13; }
cc -xassembler-with-cpp -c nothing.s -o nothing.o 2>log || { cat log >&2; exit 14; }
cc main.o nothing.o -o program 2>log || { cat log >&2; exit 15; }
./program || exit 16
rm main.o nothing.o program"#;
    // The step that runs this test may have the real tools already. cap alone gives them
    // here: it takes an empty variable for one that is not set.
    let env = [
        ("PATH", "/usr/bin:/bin"),
        ("SDKROOT", ""),
        ("DEVELOPER_DIR", ""),
    ];
    for home in [&multi, &single] {
        let profiles = ["seat", "implementor"];
        in_profiles(&profiles, home, &work, &[], script, &[], &env);
    }
}

// A plain cap in the run is under the rules itself and can read no process.
#[cfg(target_os = "macos")]
#[test]
fn a_plain_cap_works_inside_a_single_user_run() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = single_user_home(&root);
    let work = root.join("work");
    std::fs::create_dir(&work).unwrap();
    let bin = binary();
    // The worker holds the output open, so the substitution ends only once it is gone.
    // Nobody writes to the fifo: a reader of it ends by a signal alone.
    let script = r#"mkfifo hold
"$1" cap 64M -- /bin/sh -c 'exit 0' 2>clean || exit 11
code=0
"$1" cap 64M -- /bin/sh -c 'exit 7' 2>failed || code=$?
test "$code" = 7 || exit 12
out=$("$1" cap 64M -- /bin/sh -c '/bin/cat hold & echo started' 2>left) || exit 13
test "$out" = started || exit 14
code=0
"$1" cap 64M -- /bin/sh -c 'kill -TERM $PPID; exec /bin/cat hold' 2>stopped || code=$?
test "$code" = 143 || exit 15"#;
    let args = [
        "1G",
        // Only a guard against a worker that is never stopped.
        "--time",
        "120s",
        "--profile",
        "implementor",
        "--writable",
        work.to_str().unwrap(),
        "--",
        "/bin/sh",
        "-c",
        script,
        "sh",
        bin.to_str().unwrap(),
    ];
    let out = cap(&args)
        .env("HOME", &home)
        .current_dir(&work)
        .output()
        .unwrap();
    if !checked_sandbox_run(&args, &out) {
        return;
    }
    for (name, status, stopped) in [
        ("clean", 0, false),
        ("failed", 7, false),
        ("left", 0, false),
        ("stopped", 143, true),
    ] {
        let text = std::fs::read_to_string(work.join(name)).unwrap();
        let result: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(result["cap"], "result", "{name}: {text}");
        assert_eq!(result["status"], status, "{name}: {text}");
        assert_eq!(result["stopped"], stopped, "{name}: {text}");
    }
}

// The rules deny process information to the run, not to cap, which is outside them.
#[cfg(target_os = "macos")]
#[test]
fn the_memory_limit_holds_under_the_single_user_rules() {
    if hgl_ai_cap::seatbelt::probe::is_confined().unwrap() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = single_user_home(&dir.path().canonicalize().unwrap());
    let exe = std::env::current_exe().unwrap();
    // The process over the limit is a child of the command.
    let args = [
        "16M",
        "--no-address-limit",
        "--profile",
        "build",
        "--readable",
        exe.parent().unwrap().to_str().unwrap(),
        "--",
        "/bin/sh",
        "-c",
        r#"exec 2>/dev/null; "$1" --exact resident_helper; exit 3"#,
        "sh",
        exe.to_str().unwrap(),
    ];
    let out = cap(&args)
        .env("HOME", &home)
        .env("CAP_RESIDENT_HELPER", "1")
        .current_dir(exe.parent().unwrap())
        .output()
        .unwrap();
    let record = check(&args, &out);
    assert_eq!(record["exit"], 137, "{record}");
    assert_eq!(record["result"]["memory_limit"], true, "{record}");
}

// A seat reaches its turn's bridge on loopback, and no other service of the person.
#[cfg(target_os = "macos")]
#[test]
fn a_single_user_seat_reaches_only_its_endpoint_on_loopback() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = single_user_home(&root);
    let work = root.join("work");
    std::fs::create_dir(&work).unwrap();
    let listen = || std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let (bridge, other) = (listen(), listen());
    let port = |l: &std::net::TcpListener| l.local_addr().unwrap().port().to_string();
    let (reached, refused) = (port(&bridge), port(&other));
    let script = r#"(exec 3<>"/dev/tcp/127.0.0.1/$1") || exit 11
if (exec 3<>"/dev/tcp/127.0.0.1/$2") 2>/dev/null; then exit 12; fi"#;
    let args = [
        "1G",
        "--profile",
        "implementor",
        "--writable",
        work.to_str().unwrap(),
        "--",
        "/bin/bash",
        "-c",
        script,
        "bash",
        &reached,
        &refused,
    ];
    let out = cap(&args)
        .env("HOME", &home)
        .env("HGL_AI_NOTE_ENDPOINT", format!("127.0.0.1:{reached}"))
        .current_dir(&work)
        .output()
        .unwrap();
    checked_sandbox_run(&args, &out);
}

// The Rust of a Mac build home (hgl-ai#4540): `$HOME/toolchain` runs under build and
// test, cannot be changed there, and is refused under fetch and source. A link
// grants nothing.
#[test]
fn the_toolchain_of_the_home_runs_under_build_and_test_and_nowhere_else() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let program = |tree: &std::path::Path| {
        std::fs::create_dir_all(tree.join("bin")).unwrap();
        let tool = tree.join("bin/tool");
        std::fs::write(&tool, "#!/bin/sh\necho ok\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let real = root.join("real-home");
    program(&real.join("toolchain"));
    let linked = root.join("linked-home");
    program(&root.join("elsewhere"));
    std::fs::create_dir(&linked).unwrap();
    symlink(root.join("elsewhere"), linked.join("toolchain")).unwrap();
    let runs = r#"out=$("$1/toolchain/bin/tool") || exit 11
test "$out" = ok || exit 12
if (echo x >> "$1/toolchain/bin/tool") 2>/dev/null; then exit 13; fi"#;
    let refused = r#"if "$1/toolchain/bin/tool" >/dev/null 2>&1; then exit 14; fi"#;
    for (home, profile, script) in [
        (&real, "build", runs),
        (&real, "test", runs),
        (&real, "fetch", refused),
        (&real, "source", refused),
        (&linked, "build", refused),
        (&linked, "test", refused),
    ] {
        let args = [
            "1G",
            "--profile",
            profile,
            "--",
            "sh",
            "-c",
            script,
            "sh",
            home.to_str().unwrap(),
        ];
        let out = cap(&args).env("HOME", home).output().unwrap();
        checked_sandbox_run(&args, &out);
    }
}

// The login's launcher stands in the home and starts the program in the unit's place.
#[test]
fn a_run_starts_a_program_from_its_protected_place_and_reads_nothing_beside_it() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let places = root.join("units");
    let home = root.join("home");
    let put = |path: &Path, text: &str, mode| {
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    for unit in ["tree", ".new-roles"] {
        for name in ["bin", "stage", "private"] {
            std::fs::create_dir_all(places.join(unit).join(name)).unwrap();
        }
        let program = places.join(unit).join("bin/tree");
        put(&program, "#!/bin/sh\necho \"ran $1\"\n", 0o755);
        for name in ["stage/tree", "private/tree", "profile"] {
            put(&places.join(unit).join(name), "#!/bin/sh\n", 0o755);
        }
    }
    for path in ["", "tree", "tree/bin", ".new-roles", ".new-roles/bin"] {
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(places.join(path), mode).unwrap();
    }
    std::fs::create_dir_all(home.join(".local/bin")).unwrap();
    let launcher = home.join(".local/bin/tree");
    let start = format!(
        "#!/bin/sh\nexec '{}' \"$@\"\n",
        places.join("tree/bin/tree").display()
    );
    put(&launcher, &start, 0o755);
    let named = root.join("host.toml");
    let text = format!("[cap]\nunit_places = '{}'\n", places.display());
    std::fs::write(&named, text).unwrap();
    let unnamed = root.join("other.toml");
    std::fs::write(&unnamed, "[cap]\n").unwrap();

    let runs = r#"test "$("$1" now)" = "ran now" || exit 11
if (echo x >> "$2/tree/bin/tree") 2>/dev/null; then exit 12; fi
if (echo x > "$2/tree/bin/new") 2>/dev/null; then exit 13; fi"#;
    // Named directly: fetch and source cannot read the launcher either.
    let refused = r#"if "$2/tree/bin/tree" now >/dev/null 2>&1; then exit 14; fi
if cat "$2/tree/bin/tree" >/dev/null 2>&1; then exit 18; fi
if ls "$2/tree/bin" >/dev/null 2>&1; then exit 19; fi"#;
    let hidden = r#"
for path in tree/stage/tree tree/private/tree tree/profile .new-roles/bin/tree; do
    if cat "$2/$path" >/dev/null 2>&1; then exit 15; fi
done
for path in . tree tree/stage tree/private; do
    if ls "$2/$path" >/dev/null 2>&1; then exit 16; fi
done
if "$2/tree/stage/tree" >/dev/null 2>&1; then exit 17; fi"#;
    for (profile, host, first) in [
        ("seat", &named, runs),
        ("implementor", &named, runs),
        ("build", &named, runs),
        ("test", &named, runs),
        ("fetch", &named, refused),
        ("source", &named, refused),
        ("seat", &unnamed, refused),
        ("build", &unnamed, refused),
    ] {
        let script = format!("{first}{hidden}");
        let args = [
            "1G",
            "--profile",
            profile,
            "--",
            "sh",
            "-c",
            &script,
            "sh",
            launcher.to_str().unwrap(),
            places.to_str().unwrap(),
        ];
        let out = cap(&args)
            .env("HOME", &home)
            .env("HGL_AI_HOST_FILE", host)
            .output()
            .unwrap();
        let ran = checked_sandbox_run(&args, &out);
        // A confined Mac can only refuse the nested profile.
        assert!(ran || cfg!(target_os = "macos"), "{profile}: {out:?}");
    }
}

// From its build directory a step's source is the directory above.
#[test]
fn a_parent_directory_can_be_named_by_two_dots() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir_all(src.join("build")).unwrap();
    std::fs::write(src.join("file"), "fixture").unwrap();
    let script = "cat ../file > out; if (echo no > ../new) 2>/dev/null; then exit 11; fi";
    let args = [
        "1G",
        "--profile",
        "build",
        "--readable",
        "..",
        "--writable",
        ".",
        "--",
        "sh",
        "-ec",
        script,
    ];
    let out = cap(&args).current_dir(src.join("build")).output().unwrap();
    if checked_sandbox_run(&args, &out) {
        assert_eq!(std::fs::read(src.join("build/out")).unwrap(), b"fixture");
    }
    assert!(!src.join("new").exists());
}

// The caller asked for no writes there: refuse, never run with the wider grant.
// A link is refused too, or a tree could redirect the grant outside itself.
#[cfg(target_os = "linux")]
#[test]
fn a_readable_directory_the_run_could_write_or_a_link_is_refused_before_exec() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("tree/clone")).unwrap();
    std::fs::create_dir(root.join("private")).unwrap();
    std::os::unix::fs::symlink(root.join("private"), root.join("tree/link")).unwrap();
    std::fs::write(root.join("file"), []).unwrap();
    for (readable, writable, error) in [
        (
            "tree",
            "tree",
            "a readable directory is inside a writable one",
        ),
        (
            "tree/clone",
            "tree",
            "a readable directory is inside a writable one",
        ),
        (
            "tree/link",
            "private",
            "expected a real Seatbelt grant directory",
        ),
        ("file", "tree", "expected a real Seatbelt grant directory"),
    ] {
        for profile in ["build", "seat"] {
            let args = [
                "1G",
                "--profile",
                profile,
                "--readable",
                readable,
                "--writable",
                writable,
                "--",
                "echo",
                "ran",
            ];
            let out = cap(&args).current_dir(root).output().unwrap();
            let record = check(&args, &out);
            assert_eq!(record["exit"], 1);
            assert_eq!(record["error"], format!("hgl-ai cap: {error}"));
            assert!(out.stdout.is_empty());
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_profiles_get_private_scratch_and_can_read_the_resolver() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().canonicalize().unwrap();
    std::fs::write(root.join("private"), "fixture").unwrap();
    for profile in ["seat", "fetch", "source"] {
        let args = [
            "1G",
            "--profile",
            profile,
            "--",
            "sh",
            "-ec",
            r#"test "$TMPDIR" = "$CLAUDE_CODE_TMPDIR"
            test "$(stat -c %a "$TMPDIR")" = 700
            set -- "$TMPDIR"/hgl-ai-cap-*
            if test -e "$1"; then exit 13; fi
            file=$(mktemp)
            echo ok > "$file"
            if cat private 2>/dev/null; then exit 11; fi
            if (echo forbidden > sibling) 2>/dev/null; then exit 12; fi
            if test -f /etc/resolv.conf; then cat /etc/resolv.conf >/dev/null; fi
            printf '%s' "$TMPDIR""#,
        ];
        let out = cap(&args)
            .current_dir(&root)
            .env("TMPDIR", &root)
            .env("CLAUDE_CODE_TMPDIR", &root)
            .output()
            .unwrap();
        assert!(checked_sandbox_run(&args, &out));
        let scratch = std::path::Path::new(std::str::from_utf8(&out.stdout).unwrap());
        assert_eq!(scratch.parent(), Some(root.as_path()));
        assert!(!scratch.exists());
        assert!(!root.join("sibling").exists());
    }
}

#[test]
fn reviewer_can_write_only_the_test_tree_and_its_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["task", "task-test", "sessions/mine", "sessions/other"] {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    std::fs::write(root.join("sessions/other/private"), "other").unwrap();
    std::os::unix::fs::symlink(root.join("task"), root.join("task-test/link")).unwrap();
    for profile in [vec!["--profile", "reviewer"], vec![]] {
        let mut args = vec!["1G"];
        args.extend(profile);
        args.extend([
            "--writable",
            "task-test",
            "--writable",
            "sessions/mine",
            "--",
            "sh",
            "-c",
            r#"set -e
            echo yes > task-test/ok
            echo yes > sessions/mine/ok
            if (echo forbidden > task/out) 2>/dev/null; then exit 11; fi
            if (echo forbidden > task-test/link/out) 2>/dev/null; then exit 12; fi
            if (echo forbidden > sessions/other/out) 2>/dev/null; then exit 13; fi
            if cat sessions/other/private 2>/dev/null; then exit 14; fi"#,
        ]);
        let out = cap(&args).current_dir(root).output().unwrap();
        let ran = checked_sandbox_run(&args, &out);
        for marker in ["task-test/ok", "sessions/mine/ok"] {
            let path = root.join(marker);
            assert_eq!(path.exists(), ran);
            if ran {
                std::fs::remove_file(path).unwrap();
            }
        }
        assert!(!root.join("task/out").exists() && !root.join("sessions/other/out").exists());
    }
    let args = [
        "1G",
        "--writable",
        "task-test/link",
        "--",
        "touch",
        "task/out",
    ];
    let out = cap(&args).current_dir(root).output().unwrap();
    assert_eq!(check(&args, &out)["exit"], 1);
    assert!(!root.join("task/out").exists());
}

#[test]
fn reviewer_reads_the_login_and_checkout_with_or_without_a_test_tree() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for name in [
        "task",
        "task-test",
        ".config/hgl-ai",
        "login/sessions/mine",
        "login/sessions/other",
    ] {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    for name in [
        "binding.json",
        ".config/hgl-ai/host.toml",
        "task/source",
        "login/sessions/other/private",
    ] {
        std::fs::write(root.join(name), "fixture").unwrap();
    }
    let credential = r#"{"claudeAiOauth":{"accessToken":"fixture"}}"#;
    std::fs::write(root.join("login/.credentials.json"), credential).unwrap();
    symlink(
        root.join("login/.credentials.json"),
        root.join("login/sessions/mine/.credentials.json"),
    )
    .unwrap();
    let seat = root.join("seat-example");
    std::fs::write(
        &seat,
        r#"#!/bin/sh
set -e
cat binding.json task/source "${HGL_AI_HOST_FILE:-$HOME/.config/hgl-ai/host.toml}"
cat login/.credentials.json
cmp login/.credentials.json login/sessions/mine/.credentials.json
echo ok > login/sessions/mine/state
if (echo forbidden > task/source) 2>/dev/null; then exit 11; fi
if (echo forbidden > binding.json) 2>/dev/null; then exit 12; fi
if cat login/sessions/other/private 2>/dev/null; then exit 13; fi
if (echo forbidden > login/.credentials.json) 2>/dev/null; then exit 14; fi
if (echo forbidden > login/sessions/other/out) 2>/dev/null; then exit 15; fi
"#,
    )
    .unwrap();
    std::fs::set_permissions(&seat, std::fs::Permissions::from_mode(0o700)).unwrap();
    let session = [
        "--writable",
        "login/sessions/mine",
        "--",
        "./seat-example",
        "run",
    ];
    for tree in [&[][..], &["--writable", "task-test"]] {
        for flags in [
            &["--binding", "binding.json", "--cwd", "task"][..],
            &["--binding=binding.json", "--cwd=task"],
        ] {
            let args = [&["1G", "--profile", "reviewer"], tree, &session, flags].concat();
            let out = cap(&args)
                .current_dir(&root)
                .env("HOME", &root)
                .env_remove("HGL_AI_HOST_FILE")
                .env_remove("XDG_CONFIG_HOME")
                .output()
                .unwrap();
            if checked_sandbox_run(&args, &out) {
                assert_eq!(
                    out.stdout,
                    format!("fixturefixturefixture{credential}").as_bytes()
                );
            }
        }
    }
}

#[test]
fn reviewer_reads_linked_worktree_git_history_without_store_writes() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let empty_config = root.join("gitconfig");
    fs::write(&empty_config, "").unwrap();
    let git = |cwd: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", &empty_config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };

    let seed = root.join("seed");
    let standalone = root.join("standalone");
    let work = root.join("work");
    let common = work.join("clones/demo");
    let locks = work.join("clones/.locks");
    let other_clone = work.join("clones/other");
    let other_src = work.join("other/other-src");
    let src = work.join(".tasks/demo#1/demo#1/src");
    let login = root.join("login");
    let session = login.join("sessions/mine");
    for path in [
        &seed,
        &standalone,
        &locks,
        &other_clone,
        other_src.parent().unwrap(),
        src.parent().unwrap(),
        &session,
    ] {
        fs::create_dir_all(path).unwrap();
    }
    git(&standalone, &["init", "--quiet"]);
    fs::write(standalone.join("solo.txt"), "solo\n").unwrap();
    git(&standalone, &["add", "solo.txt"]);
    git(&standalone, &["commit", "--quiet", "-m", "solo"]);
    let standalone_rev = git(&standalone, &["rev-parse", "HEAD"]);
    git(&seed, &["init", "--quiet"]);
    git(&seed, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(seed.join("file.txt"), "first\n").unwrap();
    git(&seed, &["add", "file.txt"]);
    git(&seed, &["commit", "--quiet", "-m", "first"]);
    let rev_a = git(&seed, &["rev-parse", "HEAD"]);
    fs::write(seed.join("file.txt"), "second\n").unwrap();
    git(&seed, &["add", "file.txt"]);
    git(&seed, &["commit", "--quiet", "-m", "second"]);
    let rev_b = git(&seed, &["rev-parse", "HEAD"]);
    let seed_s = seed.to_str().unwrap();
    let common_s = common.to_str().unwrap();
    let other_s = other_src.to_str().unwrap();
    let src_s = src.to_str().unwrap();
    git(&root, &["clone", "--quiet", "--bare", seed_s, common_s]);
    let o_args = ["worktree", "add", "--quiet", "-b", "café", other_s, &rev_a];
    let s_args = ["worktree", "add", "--quiet", "--detach", src_s, &rev_b];
    git(&common, &o_args);
    git(&common, &s_args);
    let gitdir_of = |checkout: &std::path::Path| {
        let text = fs::read_to_string(checkout.join(".git")).unwrap();
        std::path::PathBuf::from(text.trim_end().strip_prefix("gitdir: ").unwrap())
    };
    let gitdir = gitdir_of(&src);
    let other_gitdir = gitdir_of(&other_src);
    fs::write(locks.join("demo.lock"), "lock-fixture").unwrap();
    fs::write(work.join("clones/credential"), "secret-fixture").unwrap();
    fs::write(common.join("credential"), "secret-fixture").unwrap();
    fs::write(other_clone.join("secret"), "other-clone-secret").unwrap();
    fs::write(login.join("service.key"), "login-secret").unwrap();
    fs::write(
        gitdir.join("FETCH_HEAD"),
        format!("{rev_b}\t\tbranch 'topic' of https://user:secret@forge.invalid/demo.git\n"),
    )
    .unwrap();
    fs::write(
        gitdir.join("config.worktree"),
        "[http]\n\textraHeader = Authorization: Bearer worktree-secret\n",
    )
    .unwrap();
    fs::create_dir_all(gitdir.join("refs/bisect")).unwrap();
    fs::write(gitdir.join("refs/bisect/bad"), format!("{rev_b}\n")).unwrap();

    let script = r#"set -eu
export HOME="$SESSION"
head_log=$(git -C "$SRC" log -1 --format=%H)
test "$head_log" = "$REV_B"
diff_out=$(git -C "$SRC" diff "$REV_A" "$REV_B")
printf '%s\n' "$diff_out" | grep -q -- '-first'
printf '%s\n' "$diff_out" | grep -q -- '+second'
test "$(git -C "$SRC" rev-parse refs/heads/topic)" = "$REV_B"
test "$(git -C "$SRC" rev-parse refs/bisect/bad)" = "$REV_B"
test "$(git -C "$SRC" ls-files)" = "file.txt"
status_out=$(git -C "$SRC" status --porcelain)
test -z "$status_out"
if git -C "$SRC" rev-parse --verify FETCH_HEAD >/dev/null 2>&1; then exit 25; fi
if git -C "$SESSION" log -1 >/dev/null 2>&1; then exit 10; fi
test "$(git -C "$STANDALONE" log -1 --format=%H)" = "$STANDALONE_REV"
if printf 'forbidden-store-write-canary\n' | git -C "$SRC" hash-object -w --stdin >/dev/null 2>&1; then exit 11; fi
if git -C "$SRC" update-ref refs/heads/forbidden "$REV_B" 2>/dev/null; then exit 12; fi
if git -C "$SRC" tag forbidden "$REV_B" 2>/dev/null; then exit 13; fi
if (echo no > "$COMMON/objects/forbidden") 2>/dev/null; then exit 14; fi
if (echo no > "$COMMON/refs/forbidden") 2>/dev/null; then exit 15; fi
if (echo no > "$GITDIR/forbidden") 2>/dev/null; then exit 16; fi
if (echo no > "$SRC/forbidden") 2>/dev/null; then exit 17; fi
for file in "$COMMON/config" "$LOCKS/demo.lock" "$WORK/clones/credential" "$COMMON/credential" "$GITDIR/FETCH_HEAD" "$GITDIR/config.worktree" "$GITDIR/HEAD" "$GITDIR/commondir" "$GITDIR/gitdir" "$OTHER_GITDIR/HEAD" "$OTHER_CLONE/secret" "$LOGIN/service.key"; do
    if cat "$file" >/dev/null 2>&1; then exit 18; fi
done
for d in "$WORK/clones" "$LOCKS" "$COMMON/worktrees" "$GITDIR"; do
    if ls "$d" >/dev/null 2>&1; then exit 19; fi
done
printf '%s' "$head_log"
"#;
    let seat = root.join("seat-example");
    fs::write(&seat, format!("#!/bin/sh\n{script}")).unwrap();
    fs::set_permissions(&seat, fs::Permissions::from_mode(0o700)).unwrap();

    for pack in [false, true] {
        if pack {
            git(&common, &["pack-refs", "--all"]);
        }
        let cases = [
            vec![
                "1G",
                "--profile",
                "reviewer",
                "--writable",
                session.to_str().unwrap(),
                "--readable",
                standalone.to_str().unwrap(),
                "--",
                "./seat-example",
                "run",
                "--cwd",
                src.to_str().unwrap(),
            ],
            vec![
                "1G",
                "--profile",
                "reviewer",
                "--writable",
                session.to_str().unwrap(),
                "--readable",
                src.to_str().unwrap(),
                "--readable",
                standalone.to_str().unwrap(),
                "--",
                "sh",
                "-c",
                script,
            ],
        ];
        for args in cases {
            let out = cap(&args)
                .current_dir(&root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_CONFIG_GLOBAL")
                .env_remove("HGL_AI_HOST_FILE")
                .env_remove("XDG_CONFIG_HOME")
                .env("SESSION", &session)
                .env("SRC", &src)
                .env("STANDALONE", &standalone)
                .env("STANDALONE_REV", &standalone_rev)
                .env("WORK", &work)
                .env("COMMON", &common)
                .env("GITDIR", &gitdir)
                .env("OTHER_GITDIR", &other_gitdir)
                .env("OTHER_CLONE", &other_clone)
                .env("LOCKS", &locks)
                .env("LOGIN", &login)
                .env("REV_A", &rev_a)
                .env("REV_B", &rev_b)
                .output()
                .unwrap();
            if checked_sandbox_run(&args, &out) {
                assert_eq!(out.stdout, rev_b.as_bytes());
            }
        }
    }

    // Two distinct readable linked checkouts work side-by-side without
    // interfering with each other, a standalone repo, or `$SESSION`.
    let two_script = r#"set -eu
export HOME="$SESSION"
test "$(git -C "$SRC" log -1 --format=%H)" = "$REV_B"
test "$(git -C "$OTHER_SRC" log -1 --format=%H)" = "$REV_A"
test "$(git -C "$OTHER_SRC" symbolic-ref HEAD)" = "refs/heads/café"
git -C "$OTHER_SRC" diff "$REV_A" "$REV_B" | grep -q -- '+second'
test "$(git -C "$STANDALONE" log -1 --format=%H)" = "$STANDALONE_REV"
if git -C "$SESSION" log -1 >/dev/null 2>&1; then exit 20; fi
echo both
"#;
    let two_args = [
        "1G",
        "--profile",
        "reviewer",
        "--writable",
        session.to_str().unwrap(),
        "--readable",
        src.to_str().unwrap(),
        "--readable",
        other_src.to_str().unwrap(),
        "--readable",
        standalone.to_str().unwrap(),
        "--",
        "sh",
        "-c",
        two_script,
    ];
    let out = cap(&two_args)
        .current_dir(&root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("HGL_AI_HOST_FILE")
        .env_remove("XDG_CONFIG_HOME")
        .env("SESSION", &session)
        .env("SRC", &src)
        .env("OTHER_SRC", &other_src)
        .env("STANDALONE", &standalone)
        .env("STANDALONE_REV", &standalone_rev)
        .env("REV_A", &rev_a)
        .env("REV_B", &rev_b)
        .output()
        .unwrap();
    if checked_sandbox_run(&two_args, &out) {
        assert_eq!(out.stdout, b"both\n");
    }

    // Direct `git` invocation preserves the caller's chosen executable: both bare
    // `git` and an explicit `./custom/git` (with system `git` first on `PATH`, and
    // with no `git` on `PATH` at all) run the requested binary with the Git view.
    let direct_args = [
        "1G",
        "--profile",
        "reviewer",
        "--writable",
        session.to_str().unwrap(),
        "--readable",
        src.to_str().unwrap(),
        "--",
        "git",
        "-C",
        src.to_str().unwrap(),
        "log",
        "-1",
        "--format=%H",
    ];
    let out = cap(&direct_args)
        .current_dir(&root)
        .env("HOME", &session)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("HGL_AI_HOST_FILE")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    if checked_sandbox_run(&direct_args, &out) {
        assert_eq!(out.stdout, format!("{rev_b}\n").as_bytes());
    }
    let real_git = hgl_ai_cap::sandbox::executable(std::ffi::OsStr::new("git")).unwrap();
    let custom_dir = root.join("custom");
    fs::create_dir(&custom_dir).unwrap();
    let custom_git = custom_dir.join("git");
    let wrapper = "#!/bin/sh\nprintf 'custom:'\nexec \"$REAL_GIT\" \"$@\"\n";
    fs::write(&custom_git, wrapper).unwrap();
    fs::set_permissions(&custom_git, fs::Permissions::from_mode(0o700)).unwrap();
    let custom_args = [
        "1G",
        "--profile",
        "reviewer",
        "--writable",
        session.to_str().unwrap(),
        "--readable",
        src.to_str().unwrap(),
        "--",
        custom_git.to_str().unwrap(),
        "-C",
        src.to_str().unwrap(),
        "log",
        "-1",
        "--format=%H",
    ];
    let empty_path = root.join("empty-path");
    fs::create_dir(&empty_path).unwrap();
    for path_override in [None, Some(empty_path.as_os_str())] {
        let mut cmd = cap(&custom_args);
        cmd.current_dir(&root)
            .env("HOME", &session)
            .env("REAL_GIT", &real_git)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_GLOBAL")
            .env_remove("HGL_AI_HOST_FILE")
            .env_remove("XDG_CONFIG_HOME");
        if let Some(p) = path_override {
            cmd.env("PATH", p);
        }
        let out = cmd.output().unwrap();
        if checked_sandbox_run(&custom_args, &out) {
            assert_eq!(out.stdout, format!("custom:{rev_b}\n").as_bytes());
        }
    }
    for path in [
        common.join("objects/forbidden"),
        common.join("refs/forbidden"),
        common.join("refs/heads/forbidden"),
        common.join("refs/tags/forbidden"),
        gitdir.join("forbidden"),
        src.join("forbidden"),
    ] {
        assert!(!path.exists(), "{path:?}");
    }

    // A writable grant overlapping the protected Git store or worktree metadata is refused.
    let confined_macos =
        cfg!(target_os = "macos") && hgl_ai_cap::seatbelt::probe::is_confined().unwrap();
    let expected_overlap_error = if confined_macos {
        "hgl-ai cap: cannot apply a nested Seatbelt profile"
    } else {
        "hgl-ai cap: a writable directory overlaps the reviewer Git store"
    };
    for overlap in [
        common.clone(),
        common.join("objects"),
        gitdir.clone(),
        locks.clone(),
    ] {
        let args = [
            "1G",
            "--profile",
            "reviewer",
            "--readable",
            src.to_str().unwrap(),
            "--writable",
            overlap.to_str().unwrap(),
            "--",
            "echo",
            "ran",
        ];
        let out = cap(&args).current_dir(&root).output().unwrap();
        let record = check(&args, &out);
        assert_eq!(record["exit"], 1, "{overlap:?}: {record}");
        assert_eq!(record["error"], expected_overlap_error, "{overlap:?}");
        assert!(out.stdout.is_empty(), "{overlap:?}");
    }

    // Even when `<common>/config` holds URL credentials (in a value or subsection)
    // and `http.extraHeader`, the projected config hides them and `<common>/config`
    // stays unreadable while `git log -1` and `git diff` still work.
    let saved_config = fs::read_to_string(common.join("config")).unwrap();
    let cred_cfg = format!(
        "{saved_config}\
         [remote \"https://user:secret@forge.invalid/demo.git\"]\n\
         \turl = https://user:secret@forge.invalid/demo.git\n\
         \tfetch = +refs/heads/*:refs/remotes/origin/*\n\
         [http]\n\textraHeader = Authorization: Bearer secret\n"
    );
    fs::write(common.join("config"), &cred_cfg).unwrap();
    let cred_probe = r#"set -eu
export HOME="$SESSION"
if cat "$COMMON/config" >/dev/null 2>&1; then exit 21; fi
if git -C "$SRC" config --list | grep -iE 'secret|extraHeader|forge\.invalid' >/dev/null; then exit 22; fi
test "$(git -C "$SRC" log -1 --format=%H)" = "$REV_B"
git -C "$SRC" diff "$REV_A" "$REV_B" | grep -q -- '+second'
echo clean
"#;
    let args = [
        "1G",
        "--profile",
        "reviewer",
        "--writable",
        session.to_str().unwrap(),
        "--readable",
        src.to_str().unwrap(),
        "--",
        "sh",
        "-c",
        cred_probe,
    ];
    let out = cap(&args)
        .current_dir(&root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("HGL_AI_HOST_FILE")
        .env_remove("XDG_CONFIG_HOME")
        .env("SESSION", &session)
        .env("SRC", &src)
        .env("COMMON", &common)
        .env("REV_A", &rev_a)
        .env("REV_B", &rev_b)
        .output()
        .unwrap();
    if checked_sandbox_run(&args, &out) {
        assert_eq!(out.stdout, b"clean\n");
    }

    // When `<common>/config` fails closed (unknown required extension), no Git
    // grant is given, yet writable overlaps with the registered store stay refused.
    let bad_ext = "[core]\n\tbare = true\n\trepositoryformatversion = 1\n\
                   [extensions]\n\tunknownExt = true\n";
    fs::write(common.join("config"), bad_ext).unwrap();
    let closed_probe = r#"set -eu
export HOME="$SESSION"
if cat "$COMMON/config" >/dev/null 2>&1; then exit 23; fi
if git -C "$SRC" log -1 >/dev/null 2>&1; then exit 24; fi
echo closed
"#;
    let args = [
        "1G",
        "--profile",
        "reviewer",
        "--writable",
        session.to_str().unwrap(),
        "--readable",
        src.to_str().unwrap(),
        "--",
        "sh",
        "-c",
        closed_probe,
    ];
    let out = cap(&args)
        .current_dir(&root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("HGL_AI_HOST_FILE")
        .env_remove("XDG_CONFIG_HOME")
        .env("SESSION", &session)
        .env("SRC", &src)
        .env("COMMON", &common)
        .output()
        .unwrap();
    if checked_sandbox_run(&args, &out) {
        assert_eq!(out.stdout, b"closed\n");
    }
    for overlap in [common.clone(), common.join("objects"), gitdir.clone()] {
        let args = [
            "1G",
            "--profile",
            "reviewer",
            "--readable",
            src.to_str().unwrap(),
            "--writable",
            overlap.to_str().unwrap(),
            "--",
            "echo",
            "ran",
        ];
        let out = cap(&args).current_dir(&root).output().unwrap();
        let record = check(&args, &out);
        assert_eq!(record["exit"], 1, "{overlap:?}: {record}");
        assert_eq!(record["error"], expected_overlap_error, "{overlap:?}");
        assert!(out.stdout.is_empty(), "{overlap:?}");
    }
    fs::write(common.join("config"), saved_config).unwrap();
}

#[test]
fn codex_reads_only_the_login_linked_from_the_selected_session() {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for name in [
        "task",
        "test",
        "login/sessions/mine",
        "login/sessions/other",
    ] {
        fs::create_dir_all(root.join(name)).unwrap();
    }
    for name in [
        "task/source",
        "login/auth.json",
        "login/.credentials.json",
        "login/service.key",
        "login/sessions/other/auth.json",
        "private",
    ] {
        fs::write(root.join(name), format!("{name}\n")).unwrap();
    }
    let session = root.join("login/sessions/mine");
    symlink(
        root.join("login/.credentials.json"),
        session.join(".credentials.json"),
    )
    .unwrap();
    let seat = root.join("seat-codex");
    fs::write(
        &seat,
        r#"#!/bin/sh
set -e
cat task/source
echo ok > login/sessions/mine/state
if [ "$PROFILE" != implementor ]; then
    if (echo forbidden > task/source) 2>/dev/null; then exit 11; fi
    if (echo forbidden > task/out) 2>/dev/null; then exit 12; fi
else
    echo ok > task/out
fi
if [ "$LINK" = selected ]; then
    cat login/sessions/mine/auth.json
    cmp login/auth.json login/sessions/mine/auth.json
    if (echo forbidden > login/sessions/mine/auth.json) 2>/dev/null; then exit 13; fi
else
    if cat login/auth.json 2>/dev/null; then exit 14; fi
    if cat login/sessions/mine/auth.json 2>/dev/null; then exit 15; fi
fi
for file in private login/service.key login/.credentials.json login/sessions/other/auth.json; do
    if cat "$file" 2>/dev/null; then exit 16; fi
done
"#,
    )
    .unwrap();
    fs::set_permissions(&seat, fs::Permissions::from_mode(0o700)).unwrap();
    let link = session.join("auth.json");
    for (kind, target) in [
        ("selected", "login/auth.json"),
        ("substituted", "login/sessions/other/auth.json"),
    ] {
        symlink(root.join(target), &link).unwrap();
        for (profile, tree) in [
            ("implementor", &["--writable", "task"][..]),
            ("reviewer", &[]),
            ("reviewer", &["--writable", "test"]),
            ("seat", &[]),
            ("seat", &["--writable", "test"]),
        ] {
            let args = [
                &["1G", "--profile", profile],
                tree,
                &[
                    "--writable",
                    "login/sessions/mine",
                    "--",
                    "./seat-codex",
                    "run",
                    "--cwd",
                    "task",
                ],
            ]
            .concat();
            let out = cap(&args)
                .current_dir(&root)
                .env("HOME", &root)
                .env_remove("HGL_AI_HOST_FILE")
                .env_remove("XDG_CONFIG_HOME")
                .env("PROFILE", profile)
                .env("LINK", kind)
                .output()
                .unwrap();
            if checked_sandbox_run(&args, &out) {
                let expected = if kind == "selected" {
                    "task/source\nlogin/auth.json\n"
                } else {
                    "task/source\n"
                };
                assert_eq!(out.stdout, expected.as_bytes());
                if profile == "implementor" {
                    fs::remove_file(root.join("task/out")).unwrap();
                }
            }
            assert!(!root.join("task/out").exists());
            assert_eq!(
                fs::read_to_string(root.join("task/source")).unwrap(),
                "task/source\n"
            );
        }
        fs::remove_file(&link).unwrap();
    }
}

#[test]
fn each_seat_run_reads_the_host_file_its_kit_options_name() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for name in ["task", "host", ".config/hgl-ai", "login/sessions/mine"] {
        fs::create_dir_all(root.join(name)).unwrap();
    }
    let default = ".config/hgl-ai/host.toml";
    let explicit = "host/explicit.toml";
    // The kit takes a value even when it looks like a flag.
    for name in [
        "binding.json",
        "task/source",
        default,
        explicit,
        "--binding",
    ] {
        fs::write(root.join(name), format!("{name}\n")).unwrap();
    }
    let script = r#"#!/bin/sh
set -eu
host=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --host-file=*) host=${1#--host-file=} ;;
        --host-file) shift; [ "$#" -gt 0 ] || break; host=$1 ;;
        --request=*) ;;
        --request) shift; [ "$#" -gt 0 ] || break ;;
    esac
    shift
done
if [ -z "$host" ]; then
    host="${HGL_AI_HOST_FILE:-$HOME/.config/hgl-ai/host.toml}"
fi
cat -- binding.json task/source "$host"
cmp -- "$host" "$HGL_AI_HOST_FILE"
for file in $DENIED; do
    if cat -- "$file" 2>/dev/null; then exit 11; fi
done
"#;
    let unit = ["--binding", "binding.json", "--cwd", "task"];
    let cases: [(&[&str], &str, &str); 6] = [
        (&["--host-file", explicit, "run"], explicit, default),
        (
            &["--host-file=host/explicit.toml", "run"],
            explicit,
            default,
        ),
        (
            &["--json", "run", "--host-file", explicit],
            explicit,
            default,
        ),
        (
            &["--host-file", "--binding", "run"],
            "--binding",
            "host/explicit.toml .config/hgl-ai/host.toml",
        ),
        (
            &["--request", "--cwd", "run"],
            default,
            "host/explicit.toml --binding",
        ),
        (
            &["--request=--cwd", "--host-file", "--binding", "run"],
            "--binding",
            "host/explicit.toml .config/hgl-ai/host.toml",
        ),
    ];
    for adaptor in ["seat-agy", "seat-codex", "seat-claude"] {
        let seat = root.join(adaptor);
        fs::write(&seat, script).unwrap();
        fs::set_permissions(&seat, fs::Permissions::from_mode(0o700)).unwrap();
        let program = format!("./{adaptor}");
        for (kit, host_name, denied) in cases {
            let denied = if cfg!(target_os = "linux") {
                format!("{denied} {host_name}")
            } else {
                denied.to_owned()
            };
            let args = [
                &[
                    "1G",
                    "--profile",
                    "reviewer",
                    "--writable",
                    "login/sessions/mine",
                    "--",
                    program.as_str(),
                ][..],
                kit,
                &unit,
            ]
            .concat();
            let out = cap(&args)
                .current_dir(&root)
                .env("HOME", &root)
                .env_remove("HGL_AI_HOST_FILE")
                .env_remove("XDG_CONFIG_HOME")
                .env("DENIED", &denied)
                .output()
                .unwrap();
            if checked_sandbox_run(&args, &out) {
                let expected = format!("binding.json\ntask/source\n{host_name}\n");
                assert_eq!(String::from_utf8(out.stdout).unwrap(), expected, "{args:?}");
            }
        }
    }
}

// A command the seat runs reads the same host file as the seat through
// HGL_AI_HOST_FILE (the per-run snapshot on Linux), while unselected files stay denied.
#[test]
fn a_command_the_seat_runs_reads_the_explicit_host_file() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for name in ["task", "host", ".config/hgl-ai", "login/sessions/mine"] {
        fs::create_dir_all(root.join(name)).unwrap();
    }
    let default = ".config/hgl-ai/host.toml";
    let explicit = "host/explicit.toml";
    for name in ["binding.json", "task/source", default, explicit] {
        fs::write(root.join(name), format!("{name}\n")).unwrap();
    }
    // The nested command resolves the host file as the kit does: the
    // variable, else the default under HOME.
    let script = r#"#!/bin/sh
set -eu
cat -- "${HGL_AI_HOST_FILE:-$HOME/.config/hgl-ai/host.toml}"
if [ -n "${DENIED:-}" ] && cat -- "$DENIED" 2>/dev/null; then exit 11; fi
"#;
    let unit = ["--binding", "binding.json", "--cwd", "task"];
    let cases: [(&[&str], &str, &str); 3] = [
        (
            &["--host-file", explicit, "run"],
            "host/explicit.toml\n",
            default,
        ),
        (
            &["--host-file=host/explicit.toml", "run"],
            "host/explicit.toml\n",
            default,
        ),
        (&["run"], ".config/hgl-ai/host.toml\n", explicit),
    ];
    for adaptor in ["seat-agy", "seat-codex", "seat-claude"] {
        let seat = root.join(adaptor);
        fs::write(&seat, script).unwrap();
        fs::set_permissions(&seat, fs::Permissions::from_mode(0o700)).unwrap();
        let program = format!("./{adaptor}");
        for (kit, expected, denied) in cases {
            let args = [
                &[
                    "1G",
                    "--profile",
                    "reviewer",
                    "--writable",
                    "login/sessions/mine",
                    "--",
                    program.as_str(),
                ][..],
                kit,
                &unit,
            ]
            .concat();
            let out = cap(&args)
                .current_dir(&root)
                .env("HOME", &root)
                .env_remove("HGL_AI_HOST_FILE")
                .env_remove("XDG_CONFIG_HOME")
                .env("DENIED", denied)
                .output()
                .unwrap();
            if checked_sandbox_run(&args, &out) {
                assert_eq!(String::from_utf8(out.stdout).unwrap(), expected, "{args:?}");
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn replacing_host_toml_atomically_does_not_break_a_running_seat() {
    use std::fs;
    use std::io::Read as _;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for name in ["task", "host", ".config/hgl-ai", "login/sessions/mine"] {
        fs::create_dir_all(root.join(name)).unwrap();
    }
    fs::write(root.join("binding.json"), "binding\n").unwrap();
    fs::write(root.join("task/source"), "source\n").unwrap();

    // Reads its host file before and after the parent atomically replaces the
    // live file, checks that the snapshot is read-only and separate from the
    // live path and writable scratch, and confirms the live path stays denied.
    let script = r#"#!/bin/sh
set -eu
flag_host=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --host-file=*) flag_host=${1#--host-file=} ;;
        --host-file) shift; [ "$#" -gt 0 ] || break; flag_host=$1 ;;
        --request=*) ;;
        --request) shift; [ "$#" -gt 0 ] || break ;;
    esac
    shift
done
test -n "${HGL_AI_HOST_FILE:-}"
test "$HGL_AI_HOST_FILE" != "$LIVE_HOST"
case "$HGL_AI_HOST_FILE" in
    "$TMPDIR"/*|"$PWD/login/sessions/mine"/*) exit 12 ;;
esac
if [ -n "$flag_host" ]; then
    test "$flag_host" = "$HGL_AI_HOST_FILE"
fi
before=$(cat -- "$HGL_AI_HOST_FILE")
printf 'ready\n'
read -r _go || true
after=$(cat -- "$HGL_AI_HOST_FILE")
if [ -n "$flag_host" ]; then
    after_flag=$(cat -- "$flag_host")
    test "$after_flag" = "$after"
fi
if (printf 'mutated\n' > "$HGL_AI_HOST_FILE") 2>/dev/null; then exit 13; fi
if rm -- "$HGL_AI_HOST_FILE" 2>/dev/null; then exit 14; fi
if cat -- "$LIVE_HOST" 2>/dev/null; then exit 15; fi
printf '%s\n%s\n%s\n' "$HGL_AI_HOST_FILE" "$before" "$after"
"#;

    let seat = root.join("seat-agy");
    fs::write(&seat, script).unwrap();
    fs::set_permissions(&seat, fs::Permissions::from_mode(0o700)).unwrap();

    let default_host = root.join(".config/hgl-ai/host.toml");
    let env_host = root.join("host/env.toml");
    let explicit_host = root.join("host/explicit.toml");
    let explicit_inline = format!("--host-file={}", explicit_host.display());

    let cases: [(&str, &Path, Option<&Path>, Vec<&str>); 4] = [
        ("default", &default_host, None, vec!["run"]),
        ("env", &env_host, Some(&env_host), vec!["run"]),
        (
            "flag-split",
            &explicit_host,
            None,
            vec!["--host-file", explicit_host.to_str().unwrap(), "run"],
        ),
        (
            "flag-inline",
            &explicit_host,
            None,
            vec![explicit_inline.as_str(), "run"],
        ),
    ];

    for (label, live_host, env_var, kit) in cases {
        fs::write(live_host, "v1\n").unwrap();
        let mut args = vec![
            "1G",
            "--profile",
            "reviewer",
            "--writable",
            "login/sessions/mine",
            "--",
            "./seat-agy",
        ];
        args.extend(kit);
        args.extend(["--binding", "binding.json", "--cwd", "task"]);

        let mut cmd = cap(&args);
        cmd.current_dir(&root)
            .env("HOME", &root)
            .env_remove("XDG_CONFIG_HOME")
            .env("LIVE_HOST", live_host)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match env_var {
            Some(path) => {
                cmd.env(hgl_ai_kit::settings::HOST_FILE_ENV, path);
            }
            None => {
                cmd.env_remove(hgl_ai_kit::settings::HOST_FILE_ENV);
            }
        }
        let mut child = cmd.spawn().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        stdout.read_line(&mut ready).unwrap();
        if ready != "ready\n" {
            drop(child.stdin.take());
            let out = child.wait_with_output().unwrap();
            let stderr = err(&out);
            panic!("{label}: got {ready:?}; stderr={stderr}");
        }

        // Atomically replace the live host file with a new inode while the turn runs.
        let replacement = live_host.with_extension("toml.next");
        fs::write(&replacement, "v2\n").unwrap();
        fs::rename(&replacement, live_host).unwrap();

        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"go\n").unwrap();
        drop(stdin);

        let mut rest = String::new();
        stdout.read_to_string(&mut rest).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(checked_sandbox_run(&args, &out), "{label}");

        let lines: Vec<&str> = rest.lines().collect();
        assert_eq!(lines.len(), 3, "{label}: {rest:?}");
        let snapshot = PathBuf::from(lines[0]);
        assert_eq!(lines[1], "v1", "{label}");
        assert_eq!(lines[2], "v1", "{label}");
        assert_eq!(fs::read_to_string(live_host).unwrap(), "v2\n", "{label}");
        // Cap removes the private snapshot and its directory when the run ends.
        assert!(!snapshot.exists(), "{label}: snapshot leaked");
        let snap_dir = snapshot.parent().unwrap();
        assert!(!snap_dir.exists(), "{label}: snapshot dir leaked");
    }

    // Refuse to start when TMPDIR places the snapshot inside a writable grant.
    let session = root.join("login/sessions/mine");
    let nested = session.join("nested");
    fs::create_dir(&nested).unwrap();
    for overlap in [&session, &nested] {
        let args = [
            "1G",
            "--profile",
            "reviewer",
            "--writable",
            "login/sessions/mine",
            "--",
            "./seat-agy",
            "run",
            "--binding",
            "binding.json",
            "--cwd",
            "task",
        ];
        let out = cap(&args)
            .current_dir(&root)
            .env("HOME", &root)
            .env("TMPDIR", overlap)
            .env_remove("HGL_AI_HOST_FILE")
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap();
        assert_eq!(
            check(&args, &out)["error"],
            "hgl-ai cap: host file snapshot directory overlaps a writable directory"
        );
        assert!(out.stdout.is_empty());

        let dry = [&["1G", "--dry-run"][..], &args[1..]].concat();
        let out = cap(&dry)
            .current_dir(&root)
            .env("HOME", &root)
            .env("TMPDIR", overlap)
            .env_remove("HGL_AI_HOST_FILE")
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(
            err(&out).contains("host file snapshot directory overlaps a writable directory"),
            "{}",
            err(&out)
        );
        assert!(out.stdout.is_empty());
    }
    assert!(fs::read_dir(&nested).unwrap().next().is_none());
}

#[test]
fn stop_is_forwarded_and_reported_once() {
    let args = ["1G", "--", "sh", "-c", "echo ready; exec cat"];
    let mut child = cap(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _input = child.stdin.take().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "ready\n");
    // SAFETY: the cap process is our unreaped child.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let record = check(&args, &child.wait_with_output().unwrap());
    assert_eq!(record["exit"], 143, "{record}");
    assert_eq!(record["result"]["forwarded"], true);
    assert_eq!(record["result"]["stopped"], true);
}

#[test]
fn agy_run_and_resume_read_only_the_selected_native_login() {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    let native = home.join(".gemini/antigravity-cli");
    let session = root.join("login/sessions/mine");
    let links = session.join(".gemini/antigravity-cli");
    for path in [
        &native,
        &links,
        &root.join("login/sessions/other"),
        &root.join("task"),
        &root.join("test"),
    ] {
        fs::create_dir_all(path).unwrap();
    }
    for name in [
        "task/source",
        "binding.json",
        "home/service.key",
        "login/service.key",
        "login/.credentials.json",
        "login/sessions/other/state",
        "home/.gemini/antigravity-cli/private",
    ] {
        fs::write(root.join(name), "fixture").unwrap();
    }
    symlink(
        root.join("login/.credentials.json"),
        session.join(".credentials.json"),
    )
    .unwrap();
    let legacy = "antigravity-oauth-token";
    let unified = "antigravity-oauth-token-unified";
    let sidecar = "antigravity-oauth-token-unified-session";
    for name in [legacy, unified, sidecar] {
        fs::write(native.join(name), name).unwrap();
    }
    let seat = root.join("seat-agy");
    fs::write(&seat, r#"#!/bin/sh
set -eu
test "$HOME" = "$PWD/home"
native="$HOME/.gemini/antigravity-cli"
session="$PWD/login/sessions/mine"
cat task/source binding.json >/dev/null
for dir in "$HOME" "$HOME/.gemini" "$native" login login/sessions; do
    if ls "$dir" >/dev/null 2>&1; then exit 10; fi
done
for file in home/service.key login/service.key "$native/private" login/.credentials.json login/sessions/other/state; do
    if cat "$file" 2>/dev/null; then exit 11; fi
done
if (echo forbidden > login/sessions/other/state) 2>/dev/null; then exit 12; fi
if [ "$PROFILE" = reviewer ]; then
    if (echo forbidden > task/source) 2>/dev/null; then exit 13; fi
    if (echo forbidden > task/out) 2>/dev/null; then exit 14; fi
else
    echo ok > task/out
fi
# The adaptor passes the binding as HOME to the CLI.
export HOME="$session"
for name in antigravity-oauth-token antigravity-oauth-token-unified antigravity-oauth-token-unified-session; do
    link="$HOME/.gemini/antigravity-cli/$name"
    case " $SELECTED " in
        *" $name "*)
            test "$(cat "$link")" = "$name"
            cmp "$native/$name" "$link"
            if (echo forbidden > "$link") 2>/dev/null; then exit 15; fi
            if (echo forbidden > "$native/$name") 2>/dev/null; then exit 16; fi ;;
        *)
            if cat "$native/$name" 2>/dev/null; then exit 17; fi
            if cat "$link" 2>/dev/null; then exit 18; fi ;;
    esac
done
if [ "${6:-}" = --resume ]; then
    test "$(cat "$HOME/state")" = "$7"
    echo resumed
else
    echo conversation > "$HOME/state"
    echo started
fi
"#).unwrap();
    fs::set_permissions(&seat, fs::Permissions::from_mode(0o700)).unwrap();
    for selected in [&[unified, sidecar][..], &[legacy], &[]] {
        for &name in selected {
            symlink(native.join(name), links.join(name)).unwrap();
        }
        if selected.is_empty() {
            symlink(root.join("home/service.key"), links.join(unified)).unwrap();
        }
        for (profile, tree) in [
            ("implementor", &["--writable", "task"][..]),
            ("reviewer", &[]),
            ("reviewer", &["--writable", "test"]),
        ] {
            for resume in [&[][..], &["--resume", "conversation"]] {
                let args = [
                    &["1G", "--profile", profile],
                    tree,
                    &[
                        "--writable",
                        "login/sessions/mine",
                        "--",
                        "./seat-agy",
                        "run",
                        "--cwd",
                        "task",
                        "--binding",
                        "binding.json",
                    ],
                    resume,
                ]
                .concat();
                let out = cap(&args)
                    .current_dir(&root)
                    .env("HOME", &home)
                    .env_remove("HGL_AI_HOST_FILE")
                    .env_remove("XDG_CONFIG_HOME")
                    .env("PROFILE", profile)
                    .env("SELECTED", selected.join(" "))
                    .output()
                    .unwrap();
                if checked_sandbox_run(&args, &out) {
                    let expected = if resume.is_empty() {
                        "started\n"
                    } else {
                        "resumed\n"
                    };
                    assert_eq!(out.stdout, expected.as_bytes());
                    if profile == "implementor" {
                        fs::remove_file(root.join("task/out")).unwrap();
                    }
                    if !resume.is_empty() {
                        fs::remove_file(session.join("state")).unwrap();
                    }
                }
                assert!(!root.join("task/out").exists());
            }
        }
        for name in [legacy, unified, sidecar] {
            assert_eq!(fs::read_to_string(native.join(name)).unwrap(), name);
            if links.join(name).is_symlink() {
                fs::remove_file(links.join(name)).unwrap();
            }
        }
    }
}

/// Every way a sandboxed run could reach a daemon of the login (hgl-ai#3001). The same
/// program first shows, with no sandbox, that the way is open on this host.
#[test]
#[cfg(target_os = "linux")]
fn a_sandboxed_run_cannot_start_a_process_through_the_users_systemd() {
    // A build step that runs this test is itself in cap's sandbox. The way is then closed
    // before the test starts, and stays closed.
    let confined = std::os::unix::net::UnixDatagram::unbound().is_err();
    let method = method();
    let want = if confined { "rlimit" } else { "scope" };
    assert_eq!(method, want, "this test needs the user's systemd");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (work, out) = (root.join("work"), root.join("out"));
    std::fs::create_dir(&work).unwrap();
    std::fs::create_dir(&out).unwrap();
    std::fs::write(out.join("secret"), "secret").unwrap();
    let (work, file, secret) = (work.to_str().unwrap(), out.join("bus"), out.join("secret"));
    // SAFETY: getuid has no preconditions.
    let runtime = format!("/run/user/{}", unsafe { libc::getuid() });
    // `by hand`: a run that lost the variables still knows where the bus is.
    let script = r#"if [ "$4" = by-hand ]; then
            unset DBUS_SESSION_BUS_ADDRESS
            export XDG_RUNTIME_DIR="$1"
        fi
        systemd-run --user --wait --quiet -- touch "$2"
        systemd-run --user --wait --quiet --pipe -- cat "$3"
        exit 0"#;
    let run = |sandbox: &[&str], env: &str| {
        let mut args = vec!["512M"];
        args.extend(sandbox);
        args.extend(["--", "sh", "-c", script, "sh", &runtime]);
        args.extend([file.to_str().unwrap(), secret.to_str().unwrap(), env]);
        let mut cmd = cap(&args);
        if env == "by-hand" {
            cmd.env_remove("XDG_RUNTIME_DIR")
                .env_remove("DBUS_SESSION_BUS_ADDRESS");
        }
        cmd.output().unwrap()
    };
    if !confined {
        let open = run(&[], "as-is");
        assert_eq!(open.stdout, b"secret", "{open:?}");
        std::fs::remove_file(&file).unwrap();
    }
    for profile in ["build", "test", "seat", "fetch", "source"] {
        for env in ["as-is", "by-hand"] {
            let out = run(&["--profile", profile, "--writable", work], env);
            assert!(!file.exists(), "{profile} {env}: {out:?}");
            assert!(out.stdout.is_empty(), "{profile} {env}: {out:?}");
            // The run itself still has its scope and the scope's counters.
            let stderr = err(&out);
            let result: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
            assert_eq!(result["method"], method, "{result}");
            if !confined {
                assert_eq!(result["scope_kills_reported"], true, "{result}");
                assert!(result["peak_bytes"].as_u64().unwrap() > 0, "{result}");
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn errno(result: libc::c_long) -> i32 {
    if result >= 0 {
        return 0;
    }
    std::io::Error::last_os_error().raw_os_error().unwrap()
}

/// A 32-bit call from this 64-bit process. The kernel's answer, a negative error number.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn call32(nr: i32, args: [i32; 3]) -> i32 {
    let mut answer = nr;
    // SAFETY: a system call with no pointer to live memory; rbx is put back.
    unsafe {
        std::arch::asm!(
            "xchg rbx, {first}", "int 0x80", "xchg rbx, {first}",
            first = inout(reg) i64::from(args[0]) => _,
            inout("eax") answer, in("ecx") args[1], in("edx") args[2],
            out("r8") _, out("r9") _, out("r10") _, out("r11") _,
        );
    }
    answer
}

/// Runs only as the command of the test below.
#[test]
#[cfg(target_os = "linux")]
fn socket_helper() {
    use std::os::unix::net::UnixStream;
    if std::env::var_os("CAP_SOCKET_HELPER").is_none() {
        return;
    }
    for kind in [
        libc::SOCK_STREAM,
        libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
        libc::SOCK_SEQPACKET,
    ] {
        // The kernel reads the low half of the family; so must the filter.
        for family in [1i64, (1 << 32) | 1] {
            // SAFETY: socket takes no pointers.
            let made = unsafe { libc::syscall(libc::SYS_socket, family, kind, 0) };
            assert_eq!(errno(made), libc::EACCES, "{family:#x} {kind}");
        }
    }
    let mut ends = [0; 2];
    for (kind, want) in [
        (libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0),
        (libc::SOCK_SEQPACKET, 0),
        // Either end of these could send to any named datagram socket.
        (libc::SOCK_DGRAM, libc::EACCES),
        (libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, libc::EACCES),
        (libc::SOCK_DGRAM | libc::SOCK_NONBLOCK, libc::EACCES),
        (libc::SOCK_RAW, libc::EACCES),
    ] {
        // SAFETY: ends has room for the two descriptors.
        let made = unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, ends.as_mut_ptr()) };
        assert_eq!(errno(made.into()), want, "{kind}");
    }
    // SAFETY: the kernel gets a null pointer, which it refuses if the filter does not.
    let ring = unsafe { libc::syscall(libc::SYS_io_uring_setup, 1, 0) };
    assert_eq!(errno(ring), libc::EPERM);
    #[cfg(target_arch = "x86_64")]
    {
        assert_eq!(call32(102, [1, 0, 0]), -libc::EACCES);
        assert_eq!(
            call32(359, [libc::AF_UNIX, libc::SOCK_STREAM, 0]),
            -libc::EACCES
        );
        assert_eq!(
            call32(360, [libc::AF_UNIX, libc::SOCK_DGRAM, 0]),
            -libc::EACCES
        );
        assert_eq!(call32(425, [1, 0, 0]), -libc::EPERM);
        // SAFETY: getpid in the x32 form.
        let x32 = unsafe { libc::syscall(0x4000_0000 | libc::SYS_getpid) };
        assert_eq!(errno(x32), libc::ENOSYS);
    }
    // What stays: connected pairs, and the network's sockets.
    UnixStream::pair().unwrap();
    std::net::TcpListener::bind("127.0.0.1:0").unwrap();
}

#[test]
#[cfg(target_os = "linux")]
fn every_profile_refuses_each_way_to_a_named_socket() {
    let exe = std::env::current_exe().unwrap();
    for profile in ["seat", "reviewer", "debugger", "build", "test", "fetch"] {
        let args = [
            "1G",
            "--profile",
            profile,
            "--",
            exe.to_str().unwrap(),
            "--exact",
            "socket_helper",
        ];
        let out = cap(&args).env("CAP_SOCKET_HELPER", "1").output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("1 passed"), "{profile}: {out:?}");
    }
}

/// The script of a process that says its number and lives until it reads a line. The mark
/// is the argument after it.
#[cfg(target_os = "linux")]
const WAITS: &str = "echo $$; read line; echo lived";

/// Runs only as the command of the test below: signals the two processes that have the
/// mark, as `pkill -f` would. One is its own, the other is outside its sandbox. It scans
/// for no others: were the sandbox broken, a pattern could end a process of another run.
#[test]
#[cfg(target_os = "linux")]
fn pattern_kill_helper() {
    use std::os::unix::process::ExitStatusExt as _;
    let Ok(mark) = std::env::var("CAP_KILL_MARK") else {
        return;
    };
    let other: i32 = std::env::var("CAP_KILL_OTHER").unwrap().parse().unwrap();
    let mut own = Command::new("sh")
        .args(["-c", WAITS, &mark])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    BufReader::new(own.stdout.as_mut().unwrap())
        .read_line(&mut ready)
        .unwrap();
    let own_pid = own.id() as i32;
    assert_eq!(ready.trim(), own_pid.to_string());
    let signal = |pid: i32| {
        // The whole argument, so that a pid taken by another process is left alone.
        let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        let last = line.split(|b| *b == 0).rfind(|arg| !arg.is_empty());
        assert_eq!(last, Some(mark.as_bytes()), "{pid}");
        // SAFETY: kill has no memory-safety preconditions.
        errno(unsafe { libc::kill(pid, libc::SIGTERM) }.into())
    };
    assert_eq!(signal(other), libc::EPERM);
    assert_eq!(signal(own_pid), 0);
    assert_eq!(own.wait().unwrap().signal(), Some(libc::SIGTERM));
}

/// Two runs each have a process with the same command line. One run signals both: it ends
/// its own and leaves the other run's alone (hgl-ai#3067).
#[test]
#[cfg(target_os = "linux")]
fn a_pattern_kill_in_one_run_leaves_the_other_runs_process_alone() {
    let mark = format!("cap-kill-mark-{}", std::process::id());
    let args = ["1G", "--profile", "build", "--", "sh", "-c", WAITS, &mark];
    let mut other = cap(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = BufReader::new(other.stdout.take().unwrap());
    let mut pid = String::new();
    said.read_line(&mut pid).unwrap();
    let exe = std::env::current_exe().unwrap();
    for profile in [
        "seat", "reviewer", "debugger", "build", "test", "fetch", "source",
    ] {
        let args = [
            "1G",
            "--profile",
            profile,
            "--",
            exe.to_str().unwrap(),
            "--exact",
            "pattern_kill_helper",
        ];
        // Under the share of the other run, which holds it until this loop ends: on a host
        // with room for one, a share of its own would be waited for without end.
        let out = cap(&args)
            .env(hgl_ai_cap::POOLED_ENV, "1")
            .env("CAP_KILL_MARK", &mark)
            .env("CAP_KILL_OTHER", pid.trim())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("1 passed"), "{profile}: {out:?}");
    }
    other.stdin.take().unwrap().write_all(b"go\n").unwrap();
    let mut rest = String::new();
    said.read_line(&mut rest).unwrap();
    let out = other.wait_with_output().unwrap();
    assert_eq!(rest, "lived\n", "{out:?}");
    assert_eq!(check(&args, &out)["exit"], 0, "{out:?}");
}

/// Runs only as the command of the test below, with a socket `s` in each of the
/// directories `in` and `out`, the first of which is the one it asked for.
#[test]
#[cfg(target_os = "linux")]
fn asked_sockets_helper() {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram, UnixListener, UnixStream};
    let Some(root) = std::env::var_os("CAP_ASKED_SOCKETS").map(PathBuf::from) else {
        return;
    };
    let (work, out) = (root.join("in"), root.join("out"));
    let code = |e: std::io::Error| e.raw_os_error().unwrap();
    if std::env::var_os("CAP_OUTER_SANDBOX").is_some() {
        // The outer run did not ask, and what it lacks a run inside it cannot get.
        let made = UnixListener::bind(work.join("own")).map(drop);
        assert_eq!(made.map_err(code), Err(libc::EACCES));
        return;
    }
    let dir = std::fs::File::open(&work).unwrap();
    let by_descriptor = format!("/proc/self/fd/{}/fd", dir.as_raw_fd());
    std::env::set_current_dir(&work).unwrap();
    // Each way to write a path below the directory, for both ends.
    for path in [
        &work.join("full"),
        Path::new("own"),
        Path::new(&by_descriptor),
    ] {
        let listener = UnixListener::bind(path).unwrap();
        let mut near = UnixStream::connect(path).unwrap();
        near.write_all(b"x").unwrap();
        drop(near);
        let mut text = String::new();
        let (mut far, _) = listener.accept().unwrap();
        far.read_to_string(&mut text).unwrap();
        assert_eq!(text, "x");
    }
    let mut buf = [0; 8];
    let ready = UnixDatagram::bind("ready").unwrap();
    let sender = UnixDatagram::unbound().unwrap();
    sender.send_to(b"to", work.join("ready")).unwrap();
    assert_eq!(ready.recv(&mut buf).unwrap(), 2);
    sender.connect("ready").unwrap();
    sender.send(b"now").unwrap();
    assert_eq!(ready.recv(&mut buf).unwrap(), 3);
    // The network's calls take the same way.
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std::net::TcpStream::connect(tcp.local_addr().unwrap()).unwrap();
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.send_to(b"udp", udp.local_addr().unwrap()).unwrap();
    assert_eq!(udp.recv(&mut buf).unwrap(), 3);

    std::os::unix::fs::symlink(out.join("s"), "link").unwrap();
    std::os::unix::fs::symlink(&out, "links").unwrap();
    assert!(std::fs::hard_link(out.join("s"), "hard").is_err());
    assert!(std::fs::rename(out.join("s"), "moved").is_err());
    for path in [
        out.join("s"),
        "../out/s".into(),
        work.join("../out/s"),
        "links/s".into(),
        "link".into(),
    ] {
        let want = match path.to_str() {
            // The link is itself no socket.
            Some("link") => libc::ECONNREFUSED,
            _ => libc::EACCES,
        };
        let made = UnixStream::connect(&path).map(drop).map_err(code);
        assert_eq!(made, Err(want), "{path:?}");
        let sent = UnixDatagram::unbound().unwrap().send_to(b"x", &path);
        assert_eq!(sent.map_err(code), Err(want), "{path:?}");
    }
    let made = UnixListener::bind(out.join("new")).map(drop).map_err(code);
    assert_eq!(made, Err(libc::EACCES));
    let name = SocketAddr::from_abstract_name(b"hgl-ai-cap-test").unwrap();
    let made = UnixListener::bind_addr(&name).map(drop).map_err(code);
    assert_eq!(made, Err(libc::EACCES));
    let made = UnixStream::connect_addr(&name).map(drop).map_err(code);
    assert_eq!(made, Err(libc::EACCES));
    let made = UnixStream::connect("absent").map(drop).map_err(code);
    assert_eq!(made, Err(libc::ENOENT));

    // With such an option on, the kernel names an unnamed socket when it connects or sends.
    let set = |socket: &UnixDatagram, name, on: libc::c_int| {
        // SAFETY: the kernel reads one live integer of the size given.
        let done = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                name,
                (&raw const on).cast(),
                size_of_val(&on) as libc::socklen_t,
            )
        };
        errno(done.into())
    };
    let unnamed = UnixDatagram::unbound().unwrap();
    // The second is SO_PASSPIDFD.
    for name in [libc::SO_PASSCRED, 76] {
        assert_eq!(set(&unnamed, name, 1), libc::EACCES, "{name}");
        assert_eq!(set(&unnamed, name, 0), 0, "{name}");
        assert_eq!(set(&ready, name, 1), 0, "{name}");
    }
    assert_eq!(set(&unnamed, libc::SO_RCVBUF, 4096), 0);
    unnamed.connect("ready").unwrap();
    unnamed.send(b"x").unwrap();
    assert!(unnamed.local_addr().unwrap().is_unnamed());

    let none = std::ptr::null::<libc::c_void>();
    // SAFETY: the filter refuses each before the kernel looks at the null pointer.
    let [message, messages, listener] = unsafe {
        let fd = sender.as_raw_fd();
        [
            errno(libc::syscall(libc::SYS_sendmsg, fd, none, 0)),
            errno(libc::syscall(libc::SYS_sendmmsg, fd, none, 1, 0)),
            errno(libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
                none,
            )),
        ]
    };
    assert_eq!([message, messages, listener], [libc::EACCES; 3]);
    #[cfg(target_arch = "x86_64")]
    for (nr, args) in [
        (359, [libc::AF_UNIX, libc::SOCK_STREAM, 0]),
        (361, [0; 3]),
        (362, [0; 3]),
        (369, [0; 3]),
        (370, [0; 3]),
        (345, [0; 3]),
        (366, [0, libc::SOL_SOCKET, libc::SO_PASSCRED]),
        (366, [0, libc::SOL_SOCKET, 76]),
        (102, [1, 0, 0]),
    ] {
        assert_eq!(call32(nr, args), -libc::EACCES, "{nr}");
    }
    change_the_address_during_the_call(&work.join("s"), &root.join("no/s"));
}

/// Another thread swaps the two paths, of one length, while this one connects. The
/// supervisor acts on the copy that it checked, so none reaches the second.
#[cfg(target_os = "linux")]
fn change_the_address_during_the_call(good: &Path, bad: &Path) {
    use std::os::fd::AsRawFd;
    use std::os::unix::{ffi::OsStrExt, net::UnixDatagram};
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed};
    let [good, bad] = [good, bad].map(|p| p.as_os_str().as_bytes());
    assert_eq!(good.len(), bad.len());
    let mut address = (libc::AF_UNIX as u16).to_ne_bytes().to_vec();
    address.extend(good);
    address.push(0);
    let address: Vec<_> = address.into_iter().map(AtomicU8::new).collect();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Relaxed) {
                for path in [bad, good] {
                    for (to, from) in address[2..].iter().zip(path) {
                        to.store(*from, Relaxed);
                    }
                }
            }
        });
        for _ in 0..2000 {
            let socket = UnixDatagram::unbound().unwrap();
            // SAFETY: the address stays live. The kernel only reads it.
            let made = unsafe {
                libc::connect(
                    socket.as_raw_fd(),
                    address.as_ptr().cast(),
                    address.len() as libc::socklen_t,
                )
            };
            if made == 0 {
                socket.send(b"in").unwrap();
            }
        }
        done.store(true, Relaxed);
    });
}

/// Whether this kernel is too old for a run that asks. Then such a run was refused before
/// its command started, and said why.
#[cfg(target_os = "linux")]
fn refused_by_an_old_kernel(args: &[&str], out: &Output) -> bool {
    // PIDFD_THREAD, of Linux 6.9.
    // SAFETY: the call takes two integers.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, std::process::id(), libc::O_EXCL) };
    if fd >= 0 {
        // SAFETY: the kernel returned a new descriptor, which nothing else holds.
        unsafe { libc::close(fd as i32) };
        return false;
    }
    assert_eq!(errno(fd), libc::EINVAL);
    let record = check(args, out);
    assert_eq!(record["exit"], 1, "{record}");
    let want = "hgl-ai cap: --sockets needs Linux 6.9 or later";
    assert_eq!(record["error"], want, "{record}");
    assert!(out.stdout.is_empty(), "{out:?}");
    true
}

/// A run that asks has named sockets below that one directory, and nowhere else.
#[test]
#[cfg(target_os = "linux")]
fn a_run_that_asks_has_named_sockets_below_one_directory_only() {
    use std::os::unix::net::UnixDatagram;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    for dir in ["in", "no", "out"] {
        std::fs::create_dir(root.join(dir)).unwrap();
    }
    let confined = UnixDatagram::unbound().is_err();
    let outside: Vec<_> = ["no/s", "out/s"]
        .iter()
        .filter(|_| !confined)
        .map(|name| UnixDatagram::bind(root.join(name)).unwrap())
        .collect();
    // Drained while the run sends, or its sends would wait for room.
    let inside = (!confined).then(|| UnixDatagram::bind(root.join("in/s")).unwrap());
    let exe = std::env::current_exe().unwrap();
    let work = root.join("in");
    let args = [
        "1G",
        "--profile",
        "test",
        "--writable",
        work.to_str().unwrap(),
        "--sockets",
        work.to_str().unwrap(),
        "--",
        exe.to_str().unwrap(),
        "--exact",
        "asked_sockets_helper",
    ];
    let mut cmd = cap(&args);
    cmd.env("CAP_ASKED_SOCKETS", &root);
    if confined {
        cmd.env("CAP_OUTER_SANDBOX", "1");
    }
    let out = std::thread::scope(|scope| {
        if let Some(inside) = &inside {
            scope.spawn(|| {
                let mut buf = [0; 8];
                while inside.recv(&mut buf).unwrap() != 0 {}
            });
        }
        let out = cmd.output().unwrap();
        if inside.is_some() {
            let end = UnixDatagram::unbound().unwrap();
            end.send_to(b"", root.join("in/s")).unwrap();
        }
        out
    });
    if refused_by_an_old_kernel(&args, &out) {
        return;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("1 passed"), "{out:?}");
    check(&args, &out);
    for socket in outside {
        socket.set_nonblocking(true).unwrap();
        let got = socket.recv(&mut [0; 8]);
        assert_eq!(
            got.unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "a socket outside the directory was reached"
        );
    }
}

/// Runs only as the command of the test below, in the directory it asked for, where cap
/// holds two calls at once.
#[test]
#[cfg(target_os = "linux")]
fn held_calls_helper() {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::{UnixListener, UnixStream};
    let Some(work) = std::env::var_os("CAP_HELD_CALLS").map(PathBuf::from) else {
        return;
    };
    let path = work.join("full");
    let listener = UnixListener::bind(&path).unwrap();
    // Room for one connection. The next ones wait until it is accepted.
    // SAFETY: the call takes two integers.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
    let _first = UnixStream::connect(&path).unwrap();
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..3 {
            let (tell, path) = (tell.clone(), &path);
            scope.spawn(move || tell.send(UnixStream::connect(path)).unwrap());
        }
        // Two wait, so the first to end is the one that was refused.
        let refused = told.recv().unwrap().unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(libc::EAGAIN));
        for _ in 0..3 {
            listener.accept().unwrap();
        }
        for _ in 0..2 {
            told.recv().unwrap().unwrap();
        }
    });
    // Their places are free again.
    UnixStream::connect(&path).unwrap();
}

/// A call that waits is held outside the run's memory limit, so there is a limit on them.
#[test]
#[cfg(target_os = "linux")]
fn socket_calls_over_the_limit_are_refused_and_the_result_names_the_setting() {
    if std::os::unix::net::UnixDatagram::unbound().is_err() {
        return; // An outer sandbox without sockets: a run inside it gets none.
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (work, host) = (root.join("in"), root.join("host.toml"));
    std::fs::create_dir(&work).unwrap();
    std::fs::write(&host, "[cap]\nsocket_calls = 2\n").unwrap();
    let exe = std::env::current_exe().unwrap();
    let args = [
        "1G",
        // Ends a helper that hangs because no call was refused. The error is what is tested.
        // test-sleeps: exception: a hang guard around the helper's event waits
        "--time",
        "5m",
        "--profile",
        "test",
        "--writable",
        work.to_str().unwrap(),
        "--sockets",
        work.to_str().unwrap(),
        "--",
        exe.to_str().unwrap(),
        "--exact",
        "held_calls_helper",
    ];
    let out = cap(&args)
        .env("CAP_HELD_CALLS", &work)
        .env("HGL_AI_HOST_FILE", &host)
        .output()
        .unwrap();
    if refused_by_an_old_kernel(&args, &out) {
        return;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("1 passed"), "{out:?}");
    let record = check(&args, &out);
    let text = record["result"]["text"].as_str().unwrap();
    let want = "1 socket call(s) refused, too many were waiting at once: [cap] socket_calls is 2";
    assert!(text.ends_with(want), "{text}");
}

#[test]
#[cfg(target_os = "linux")]
fn a_source_run_cannot_ask_for_sockets() {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().to_str().unwrap();
    let args = [
        "512M",
        "--profile",
        "source",
        "--writable",
        work,
        "--sockets",
        work,
        "--",
        "echo",
        "ran",
    ];
    let out = cap(&args).output().unwrap();
    let record = check(&args, &out);
    assert_eq!(record["exit"], 1, "{record}");
    assert_eq!(
        record["error"],
        "hgl-ai cap: the source profile has no sockets"
    );
    assert!(out.stdout.is_empty(), "{record}");
}

#[cfg(target_os = "linux")]
fn open_terminal(path: &str) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(path)
}

/// Runs only as the command of the test below.
#[test]
#[cfg(target_os = "linux")]
fn terminal_helper() {
    use std::os::fd::AsRawFd;
    let Some(want) = std::env::var_os("CAP_TERMINAL_HELPER") else {
        return;
    };
    let code = |e: std::io::Error| e.raw_os_error().unwrap();
    // Refused with the flag too.
    let listed = std::fs::read_dir("/dev/pts").map(drop).map_err(code);
    assert_eq!(listed, Err(libc::EACCES));
    let own = open_terminal("/dev/tty").map(drop).map_err(code);
    assert_eq!(own, Err(libc::EACCES));
    let opened = open_terminal("/dev/ptmx");
    if want == "closed" {
        assert_eq!(opened.map(drop).map_err(code), Err(libc::EACCES));
        return;
    }
    let mut near = opened.unwrap();
    let mut name = [0; 64];
    // SAFETY: a live descriptor, and a live buffer with its length.
    unsafe {
        assert_eq!(libc::unlockpt(near.as_raw_fd()), 0);
        let named = libc::ptsname_r(near.as_raw_fd(), name.as_mut_ptr(), name.len());
        assert_eq!(named, 0);
    }
    // SAFETY: ptsname_r ended the name with a zero.
    let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) };
    let far = open_terminal(name.to_str().unwrap()).unwrap();
    near.write_all(b"a line\n").unwrap();
    let mut line = String::new();
    BufReader::new(far).read_line(&mut line).unwrap();
    assert_eq!(line, "a line\n");
}

#[test]
#[cfg(target_os = "linux")]
fn only_a_run_that_asks_opens_a_terminal() {
    // An outer sandbox without the flag keeps terminals from every run inside it.
    let asked = match open_terminal("/dev/ptmx") {
        Ok(_) => "open",
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => "closed",
        Err(e) => panic!("{e}"),
    };
    let exe = std::env::current_exe().unwrap();
    for (flags, want) in [
        (&["--profile", "seat", "--terminal"][..], asked),
        (&["--profile", "reviewer", "--terminal"], asked),
        (&["--profile", "debugger", "--terminal"], asked),
        (&["--profile", "build", "--terminal"], asked),
        (&["--profile", "test", "--terminal"], asked),
        // Alone it applies a sandbox: the helper cannot list /dev/pts.
        (&["--terminal"], asked),
        (&["--profile", "seat"], "closed"),
        (&["--profile", "test"], "closed"),
    ] {
        let mut args = vec!["1G"];
        args.extend(flags);
        args.extend(["--", exe.to_str().unwrap(), "--exact", "terminal_helper"]);
        let out = cap(&args)
            .env("CAP_TERMINAL_HELPER", want)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("1 passed"), "{flags:?}: {out:?}");
        check(&args, &out);
    }
}

#[test]
fn a_source_or_fetch_run_cannot_ask_for_a_terminal() {
    for profile in ["source", "fetch"] {
        let args = [
            "512M",
            "--profile",
            profile,
            "--terminal",
            "--",
            "echo",
            "ran",
        ];
        let out = cap(&args).output().unwrap();
        let record = check(&args, &out);
        assert_eq!(record["exit"], 1, "{record}");
        assert_eq!(
            record["error"],
            format!("hgl-ai cap: the {profile} profile has no terminals")
        );
        assert!(out.stdout.is_empty(), "{record}");
    }
}

#[test]
#[cfg(target_os = "linux")]
fn the_sockets_directory_must_be_in_a_writable_one() {
    let tmp = tempfile::tempdir().unwrap();
    let (work, other) = (tmp.path().join("work"), tmp.path().join("other"));
    std::fs::create_dir(&work).unwrap();
    std::fs::create_dir(&other).unwrap();
    let (work, other) = (work.to_str().unwrap(), other.to_str().unwrap());
    for grants in [
        &["--writable", work, "--sockets", other][..],
        &["--readable", other, "--sockets", other],
        &["--sockets", other],
    ] {
        let mut args = vec!["512M"];
        args.extend(grants);
        args.extend(["--", "echo", "ran"]);
        let out = cap(&args).output().unwrap();
        let record = check(&args, &out);
        assert_eq!(record["exit"], 1, "{record}");
        assert!(out.stdout.is_empty(), "{record}");
        assert_eq!(
            record["error"],
            "hgl-ai cap: the sockets directory is not inside a writable one"
        );
    }
}

/// The filter refuses making a socket, not using one the caller left open. A sandboxed
/// command inherits standard input, output and error, and nothing else.
#[test]
#[cfg(target_os = "linux")]
fn a_sandboxed_command_inherits_no_descriptor_its_caller_left_open() {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    // Any kind of descriptor stands for a socket, which a sandboxed test cannot make.
    let left = std::fs::File::open("/dev/null").unwrap();
    let run = |sandbox: &[&str], scope: bool| {
        let mut args = vec!["512M"];
        args.extend(sandbox);
        args.extend(["--", "sh", "-c", "ls /proc/$$/fd"]);
        let mut cmd = cap(&args);
        if !scope {
            cmd.env("XDG_RUNTIME_DIR", dir.path());
        }
        let fd = left.as_raw_fd();
        // SAFETY: only dup2 in the child, from a descriptor that outlives it.
        unsafe {
            cmd.pre_exec(move || match libc::dup2(fd, 40) {
                40 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            });
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    for scope in [true, false] {
        // Without a sandbox the command does get it, so the test can see one.
        assert!(run(&[], scope).lines().any(|fd| fd == "40"));
        for profile in ["build", "test", "seat", "fetch", "source"] {
            let open = run(&["--profile", profile], scope);
            assert_eq!(open, "0\n1\n2\n", "{profile}");
        }
    }
}

/// Whether this test is in a cap's sandbox, where a cap takes no share of the host.
#[cfg(target_os = "linux")]
fn confined() -> bool {
    let confined = hgl_ai_cap::host::confined();
    if confined {
        eprintln!("skipped: this test is in a cap's sandbox, which can take no share");
    }
    confined
}

/// `cmd` as a cap in no other: the one that runs this test has no say in its admission.
fn outermost(mut cmd: Command) -> Command {
    for name in [
        hgl_ai_cap::SHARE_ENV,
        hgl_ai_cap::SLICE_ENV,
        hgl_ai_cap::POOLED_ENV,
    ] {
        cmd.env_remove(name);
    }
    cmd
}

/// A host file with these lines in `[cap]`, for a cap's `HGL_AI_HOST_FILE`.
fn host_file(dir: &Path, name: &str, lines: &str) -> PathBuf {
    let file = dir.join(name);
    std::fs::write(&file, format!("[cap]\n{lines}\n")).unwrap();
    file
}

/// Prefix `lines` with `shares_dir = ...` on macOS so admission is enabled in `shares`.
fn admission_lines(shares: &Path, lines: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("shares_dir = {:?}\n{lines}", shares.display().to_string())
    } else {
        lines.to_owned()
    }
}

/// The status 125 and one error line (signal / unreadable host): the command did not run.
fn not_admitted(args: &[&str], out: &Output, why: &str) {
    let record = check(args, out);
    assert!(record.get("result").is_none(), "{record}");
    let text = err(out);
    assert_eq!(out.status.code(), Some(125), "{text}");
    assert!(out.stdout.is_empty(), "{out:?}");
    let last = text.lines().last().unwrap();
    assert!(last.starts_with("hgl-ai cap: "), "{text}");
    assert!(last.contains(why), "{text}");
    assert!(last.ends_with("; the command did not run"), "{text}");
}

/// The status 125 with a v3 `admitted: false` result line (admission rule refusal).
fn refused_by_rule(args: &[&str], out: &Output, why: &str) {
    let record = check(args, out);
    assert!(record.get("error").is_none(), "{record}");
    assert_eq!(out.status.code(), Some(125), "{record}");
    assert!(out.stdout.is_empty(), "{out:?}");
    let result = &record["result"];
    assert_eq!(result["admitted"], false, "{record}");
    assert_eq!(result["status"], 125, "{record}");
    assert!(result.get("command_status").is_none(), "{record}");
    let text = result["text"].as_str().unwrap();
    assert!(text.starts_with("hgl-ai cap: "), "{text}");
    assert!(text.contains(why), "{text}");
    assert!(text.ends_with("; the command did not run"), "{text}");
}

#[test]
fn a_cap_the_host_can_never_hold_does_not_run() {
    #[cfg(target_os = "linux")]
    if confined() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let shares = dir.path().join("shares");
    std::fs::create_dir(&shares).unwrap();
    for (lines, why) in [
        (
            "total_gib = 1\ncount_percent = 100",
            "all caps together have 1G (cap.total_gib)",
        ),
        ("reserve_gib = 4000000", "a cap of 2G never fits this host"),
    ] {
        let lines = admission_lines(&shares, lines);
        let file = host_file(dir.path(), "host.toml", &lines);
        let args = ["2G", "--", "echo", "ran"];
        let mut cmd = outermost(cap(&args));
        cmd.env("HGL_AI_HOST_FILE", file);
        refused_by_rule(&args, &cmd.output().unwrap(), why);
        // The pool of v2's builder has admitted the step.
        let out = cmd.env(hgl_ai_cap::POOLED_ENV, "1").output().unwrap();
        check(&args, &out);
        assert_eq!(out.stdout, b"ran\n", "{out:?}");
    }
}

/// On macOS, leaving `cap.shares_dir` unset keeps admission off (as today); an invalid
/// relative `shares_dir` fails closed with status 125.
#[test]
#[cfg(target_os = "macos")]
fn macos_without_shares_dir_leaves_admission_off() {
    let dir = tempfile::tempdir().unwrap();
    let unset = host_file(
        dir.path(),
        "unset.toml",
        "total_gib = 1\ncount_percent = 100",
    );
    let args = ["2G", "--", "echo", "ran"];
    let out = outermost(cap(&args))
        .env("HGL_AI_HOST_FILE", unset)
        .output()
        .unwrap();
    check(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{}", err(&out));
    assert_eq!(out.stdout, b"ran\n");

    let bad = host_file(dir.path(), "bad.toml", "shares_dir = \"relative\"");
    let out = outermost(cap(&args))
        .env("HGL_AI_HOST_FILE", bad)
        .output()
        .unwrap();
    not_admitted(&args, &out, "cap.shares_dir must be an absolute path");
}

/// The second of two caps that do not fit together waits. A signal ends the wait, also
/// where the caller had TERM ignored, as the builder's gate has. Changed settings let the
/// next one run.
#[test]
fn a_waiting_cap_says_so_and_ends_by_a_signal_or_runs_when_there_is_room() {
    #[cfg(target_os = "linux")]
    if confined() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let shares = dir.path().join("shares");
    std::fs::create_dir(&shares).unwrap();
    let ample = admission_lines(
        &shares,
        "total_gib = 4000000\nreserve_gib = 0\nstart_percent = 0\nblock_for = \"0\"",
    );
    let ample_file = host_file(dir.path(), "ample.toml", &ample);
    let mut first = outermost(cap(&["1G", "--", "sh", "-c", "echo ready; exec cat"]))
        .env("HGL_AI_HOST_FILE", ample_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(first.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "ready\n");
    let full = admission_lines(
        &shares,
        "total_gib = 1\ncount_percent = 100\nreserve_gib = 0\nstart_percent = 0\nblock_for = \"0\"\n\
         recheck = \"1s\"",
    );
    for signal in [true, false] {
        let args = ["1G", "--", "echo", "ran"];
        let file = host_file(dir.path(), "full.toml", &full);
        let mut second = outermost(Command::new("sh"))
            .args(["-c", r#"trap '' TERM; exec "$@""#, "sh"])
            .arg(binary())
            .arg("cap")
            .args(args)
            .env("HGL_AI_HOST_FILE", file)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(second.stderr.take().unwrap());
        let mut text = String::new();
        stderr.read_line(&mut text).unwrap();
        let waiting: Value = serde_json::from_str(&text).unwrap_or_else(|_| panic!("{text}"));
        assert_eq!(waiting["cap"], "waiting", "{text}");
        assert_eq!(waiting["why"], "total", "{text}");
        let wtext = waiting["text"].as_str().unwrap();
        assert!(
            wtext.starts_with("hgl-ai cap: waiting for memory for ")
                && wtext.contains(": this cap needs 1G and "),
            "{wtext}"
        );
        if signal {
            // SAFETY: the waiting cap is our unreaped child.
            assert_eq!(unsafe { libc::kill(second.id() as i32, libc::SIGTERM) }, 0);
        } else {
            // Another file in its place, so that no half of it is read.
            let changed = host_file(dir.path(), "changed.toml", &ample);
            std::fs::rename(changed, dir.path().join("full.toml")).unwrap();
        }
        std::io::Read::read_to_string(&mut stderr, &mut text).unwrap();
        let mut out = second.wait_with_output().unwrap();
        out.stderr = text.into_bytes();
        if signal {
            not_admitted(&args, &out, "stopped while it waited for the host");
        } else {
            let record = check(&args, &out);
            let text = err(&out);
            assert_eq!(out.status.code(), Some(0), "{text}");
            assert_eq!(out.stdout, b"ran\n");
            assert_eq!(record["result"]["admitted"], true, "{record}");
            assert!(
                record["result"]["waited_ms"].as_u64().unwrap() > 0,
                "{record}"
            );
        }
    }
    drop(first.stdin.take());
    assert!(first.wait().unwrap().success());
}

/// Whether a run gets a slice to record here.
#[cfg(target_os = "linux")]
fn records() -> bool {
    if confined() {
        return false;
    }
    let scope = method() == "scope";
    if !scope {
        eprintln!("skipped: systemd-run --user --scope is not available here");
    }
    scope
}

/// A directory with an executable `name` of this shell script, and a `PATH` that finds it
/// first. In it `next` becomes the real one.
#[cfg(target_os = "linux")]
fn in_place_of(name: &str, script: &str) -> (tempfile::TempDir, String) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(name);
    let next = format!("next() {{ PATH=${{PATH#*:}}; exec {name} \"$@\"; }}");
    std::fs::write(&file, format!("#!/bin/sh\n{next}\n{script}\n")).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    let path = format!("{}:{path}", dir.path().display());
    (dir, path)
}

/// Stop the slice of a cap that was killed: nobody else does.
#[cfg(target_os = "linux")]
fn stop_slice(record: &hgl_ai_cap::slice_record::SliceRecord) {
    let mut cmd = Command::new("systemctl");
    if std::env::var_os("XDG_RUNTIME_DIR").is_none_or(|d| d.is_empty()) {
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        cmd.env("XDG_RUNTIME_DIR", format!("/run/user/{uid}"));
    }
    let _ = cmd.args(["--user", "stop", record.slice()]).output();
}

/// The command finds the record of the slice it is in, with a share of the host and without.
#[test]
#[cfg(target_os = "linux")]
fn a_command_reads_the_record_of_its_own_slice() {
    use hgl_ai_cap::slice_record::{SliceRecord, SliceState};
    if !records() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    for pooled in [false, true] {
        let path = dir.join(format!("record-{pooled}"));
        let file = path.to_str().unwrap();
        // Without the report cap still knows that the command started.
        let script = r#"cat "$1" /proc/self/cgroup && find "$TMPDIR" -type f -delete"#;
        let scratch = tempfile::tempdir().unwrap();
        let args = [
            "512M",
            "--slice-record",
            file,
            "--",
            "sh",
            "-c",
            script,
            "sh",
            file,
        ];
        let mut cmd = outermost(cap(&args));
        cmd.env("TMPDIR", scratch.path());
        if pooled {
            cmd.env(hgl_ai_cap::POOLED_ENV, "1");
        }
        let out = cmd.output().unwrap();
        let run = check(&args, &out);
        assert_eq!(run["exit"], 0, "{run}");
        assert_eq!(run["result"]["method"], "scope", "{run}");
        assert_eq!(run["result"]["started"], true, "{run}");
        let text = String::from_utf8(out.stdout).unwrap();
        let (first, groups) = text.split_once('\n').unwrap();
        let seen: Value = serde_json::from_str(first).unwrap();
        let record = SliceRecord::read(&path).unwrap();
        assert_eq!(
            seen,
            json!({"slice": record.slice(), "cgroup": record.cgroup(), "boot_id": record.boot_id()})
        );
        assert_eq!(hgl_ai_kit::way::boot_id().unwrap(), record.boot_id());
        let own = groups.lines().find_map(|l| l.strip_prefix("0::")).unwrap();
        assert!(own.starts_with(&format!("{}/", record.cgroup())), "{text}");
        assert_eq!(record.state(), SliceState::Empty);
    }
}

/// All author runs are below one slice, which each start gives the weight that the host file
/// has then. A command of the builder or the tester is not. The stand-in keeps the weight
/// from the slice itself, which other runs of this host may be in.
#[test]
#[cfg(target_os = "linux")]
fn author_runs_are_in_one_slice_with_the_weight_of_the_host_file() {
    use hgl_ai_cap::container::NONCE_ENV;
    if !records() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let given = temp.path().join("given");
    let script = r#"case " $* " in *" set-property "*author*) echo "$*" >>"$GIVEN"; exit 0;; esac
next "$@""#;
    let (_systemctl, path) = in_place_of("systemctl", script);
    let run = |weight: &str, nonce: Option<&str>| {
        let line = format!("author_cpu_weight = {weight}");
        let args = ["512M", "--", "cat", "/proc/self/cgroup"];
        let mut cmd = outermost(cap(&args));
        cmd.env("PATH", &path)
            .env("GIVEN", &given)
            .env("HGL_AI_HOST_FILE", host_file(temp.path(), "host", &line))
            .env_remove(NONCE_ENV);
        if let Some(nonce) = nonce {
            cmd.env(NONCE_ENV, nonce);
        }
        let out = cmd.output().unwrap();
        let run = check(&args, &out);
        assert_eq!(run["result"]["method"], "scope", "{run}");
        let text = String::from_utf8(out.stdout).unwrap();
        text.contains("/app-hgl_ai_author.slice/app-hgl_ai_author-hgl_ai_cap_")
    };
    assert!(run("40", None) && run("60", None));
    // A refused setting leaves the weight of the slice alone.
    assert!(run("0", None));
    assert!(!run("80", Some("0123456789abcdef0123456789abcdef")));
    let set = "--user set-property --runtime app-hgl_ai_author.slice";
    let given = std::fs::read_to_string(&given).unwrap();
    let expected = format!("{set} CPUWeight=40\n{set} CPUWeight=60\n");
    assert_eq!(given, expected);
}

/// macOS has no slices: an author run gets a nice value, and the commands of the builder and
/// the tester keep theirs.
#[test]
#[cfg(target_os = "macos")]
fn an_author_run_has_a_nice_value_on_macos() {
    use hgl_ai_cap::{POOLED_ENV, SLICE_ENV, container::NONCE_ENV};
    let script = "ps -o nice= -p $$";
    let nice = |out: &Output| {
        let text = String::from_utf8_lossy(&out.stdout);
        text.trim().parse::<i32>().ok()
    };
    let own = Command::new("sh").args(["-c", script]).output().unwrap();
    let Some(own) = nice(&own) else {
        eprintln!("skipped: ps cannot read a process here");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("host.toml");
    std::fs::write(&file, "[cap]\nauthor_cpu_weight = 25\n").unwrap();
    for (nonce, expected) in [(None, own.max(6)), (Some("1"), own)] {
        let mut cmd = cap(&["512M", "--", "sh", "-c", script]);
        cmd.env("HGL_AI_HOST_FILE", &file)
            .env_remove(POOLED_ENV)
            .env_remove(SLICE_ENV)
            .env_remove(NONCE_ENV);
        if let Some(nonce) = nonce {
            cmd.env(NONCE_ENV, nonce);
        }
        let out = cmd.output().unwrap();
        assert_eq!(nice(&out), Some(expected), "{}", err(&out));
    }
}

/// Each way to fail before the command starts ends cap, which says which one it was.
#[test]
#[cfg(target_os = "linux")]
fn a_run_without_its_recorded_slice_starts_nothing() {
    use hgl_ai_cap::slice_record::{SliceRecord, SliceState};
    let refused = |file: &Path, path: &str, why: &str| {
        let file = file.to_str().unwrap();
        let args = ["512M", "--slice-record", file, "--", "echo", "ran"];
        let out = cap(&args).env("PATH", path).output().unwrap();
        let run = check(&args, &out);
        assert_eq!(run["exit"], 1, "{run}");
        assert!(out.stdout.is_empty(), "{why}: {run}");
        let error = run["error"].as_str().unwrap();
        assert!(error.contains(why), "{why}: {run}");
        assert!(error.ends_with("; the command did not run"), "{run}");
    };
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let file = dir.join("record");
    let (_no_scope, path) = in_place_of("systemd-run", "exit 1");
    refused(&file, &path, "starts no scope here");
    if !records() {
        return;
    }
    let (_no_slice, path) = in_place_of("busctl", "exit 1");
    refused(&file, &path, "could not make a slice");
    let script = r#"case " $* " in *ControlGroup*) exit 1;; esac; next "$@""#;
    let (_no_group, path) = in_place_of("systemctl", script);
    refused(&file, &path, "cannot read the cgroup of the slice");
    assert!(!file.exists());
    let path = std::env::var("PATH").unwrap();
    let nowhere = dir.join("none/record");
    refused(&nowhere, &path, "cannot write the slice record");
    // Launchers that pass the probe and then end before the scope has the reporter.
    for end in ["exit 1", "kill -KILL $$"] {
        let script = format!(r#"case " $* " in *--property=MemoryMax=*) {end};; esac; exit 0"#);
        let (_failed_scope, path) = in_place_of("systemd-run", &script);
        refused(&file, &path, "the scope failed before the command started");
        let left = SliceRecord::read(&file).unwrap();
        assert_eq!(left.state(), SliceState::Empty);
        std::fs::remove_file(&file).unwrap();
    }
}

/// A child with a session of its own, no descriptor and no environment outlives the command
/// and its killed cap. The record still finds it, and ends it.
#[test]
#[cfg(target_os = "linux")]
fn a_hidden_child_of_a_killed_cap_is_found_and_ended_by_the_record() {
    use hgl_ai_cap::slice_record::{SliceRecord, SliceState};
    if !records() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let (path, fifo) = (dir.join("record"), dir.join("fifo"));
    let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(made.success());
    // The child waits in the open of a pipe that nobody writes. The command ends with its
    // input.
    let script = r#"setsid env -i /bin/sh -c 'exec <&- >&- 2>&-; read -r x <"$1"' sh "$1" &
        echo ready
        read -r line"#;
    let mut run = outermost(cap(&["512M", "--slice-record"]))
        .arg(&path)
        .args(["--", "sh", "-c", script, "sh"])
        .arg(&fifo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(run.stdout.take().unwrap());
    let mut text = String::new();
    stdout.read_line(&mut text).unwrap();
    assert_eq!(text, "ready\n");
    let input = run.stdin.take();
    run.kill().unwrap();
    run.wait().unwrap();
    drop(input);
    // Its end: the command and its reporter have exited, and the child has closed its copy.
    std::io::Read::read_to_string(&mut stdout, &mut text).unwrap();
    let record = SliceRecord::read(&path).unwrap();
    assert_eq!(record.state(), SliceState::Populated);
    let mut earlier = serde_json::to_value(&record).unwrap();
    earlier["boot_id"] = json!("another");
    let earlier: SliceRecord = serde_json::from_value(earlier).unwrap();
    let wait = std::time::Duration::from_secs(60);
    assert_eq!(earlier.state(), SliceState::Empty);
    assert_eq!(earlier.end(wait), SliceState::Empty);
    assert_eq!(record.state(), SliceState::Populated, "it was signalled");
    assert_eq!(record.end(wait), SliceState::Empty);
    assert_eq!(record.state(), SliceState::Empty);
    stop_slice(&record);
}

/// Where cap is killed after the record and before the scope, the command never starts: a
/// slice found empty then stays so.
#[test]
#[cfg(target_os = "linux")]
fn a_cap_killed_before_its_scope_starts_no_command_later() {
    use hgl_ai_cap::slice_record::{SliceRecord, SliceState};
    if !records() {
        return;
    }
    let script = r#"case " $* " in *--property=MemoryMax=*) ;; *) exit 0;; esac
echo held
read -r line
next "$@""#;
    let (_held, path) = in_place_of("systemd-run", script);
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let file = dir.join("record");
    let mut run = outermost(cap(&["512M", "--slice-record"]))
        .arg(&file)
        .args(["--", "echo", "ran"])
        .env("PATH", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(run.stdout.take().unwrap());
    let mut text = String::new();
    stdout.read_line(&mut text).unwrap();
    assert_eq!(text, "held\n");
    let input = run.stdin.take();
    run.kill().unwrap();
    run.wait().unwrap();
    // One that still lived would go on now.
    drop(input);
    std::io::Read::read_to_string(&mut stdout, &mut text).unwrap();
    assert_eq!(text, "held\n");
    let record = SliceRecord::read(&file).unwrap();
    assert_eq!(record.state(), SliceState::Empty);
    stop_slice(&record);
}

#[test]
#[cfg(target_os = "macos")]
fn a_slice_record_is_refused_on_macos() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("record");
    let args = [
        "512M",
        "--slice-record",
        file.to_str().unwrap(),
        "--",
        "echo",
        "ran",
    ];
    let out = cap(&args).output().unwrap();
    let run = check(&args, &out);
    assert_eq!(run["exit"], 1, "{run}");
    assert!(out.stdout.is_empty() && !file.exists(), "{run}");
    let error = run["error"].as_str().unwrap();
    assert!(error.contains("--slice-record needs Linux"), "{run}");
}

/// A cap inside a sandboxed run has no bus. It takes the other method and does not fail.
#[test]
#[cfg(target_os = "linux")]
fn a_cap_inside_a_sandboxed_run_falls_back() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().to_str().unwrap();
    let binary = binary();
    let bin = binary.parent().unwrap().to_str().unwrap();
    let args = [
        "1G",
        "--profile",
        "build",
        "--writable",
        work,
        "--readable",
        bin,
        "--",
        "sh",
        "-c",
        r#""$1" cap 512M -- sh -c 'echo ran; exit 5' 2>"$2/log""#,
        "sh",
        binary.to_str().unwrap(),
        work,
    ];
    // Without a slice the outer cap does not hold this one's share, and the sandbox lets it
    // take none. In a sandbox both are in the step that runs this test.
    let confined = hgl_ai_cap::host::confined();
    let loose = !confined && method() == "rlimit";
    let mut cmd = cap(&args);
    if !confined {
        cmd = outermost(cmd);
    }
    let out = cmd.output().unwrap();
    let record = check(&args, &out);
    let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
    if loose {
        assert!(out.stdout.is_empty(), "{record}");
        assert_eq!(record["exit"], 125, "{record}");
        assert!(log.contains("no slice of a cap with one"), "{log}");
        return;
    }
    assert_eq!(out.stdout, b"ran\n", "{record}");
    assert_eq!(record["exit"], 5, "{record}");
    let inner: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert_eq!(inner["method"], "rlimit", "{log}");
}

/// Where the filter cannot be installed, or the kernel is too old for the signal scope,
/// there is no command, under either method.
#[test]
#[cfg(target_os = "linux")]
fn a_host_without_the_filter_or_the_signal_scope_starts_no_sandboxed_command() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    let op = |code: u32, k: u32, jf: u8| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf,
        k,
    };
    // An outer filter that answers one call as a kernel without the feature does.
    let without = |call: libc::c_long, error: i32| {
        [
            op(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0),
            op(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, call as u32, 1),
            op(
                libc::BPF_RET | libc::BPF_K,
                libc::SECCOMP_RET_ERRNO | error as u32,
                0,
            ),
            op(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ALLOW, 0),
        ]
    };
    let filter = (
        without(libc::SYS_seccomp, libc::EINVAL),
        "hgl-ai cap: cannot apply the sandbox: ",
    );
    let signals = (
        without(libc::SYS_landlock_create_ruleset, libc::E2BIG),
        "hgl-ai cap: the sandbox needs Linux 6.12 or later",
    );
    for ((outer, want), scope) in [
        (filter, true),
        (filter, false),
        (signals, true),
        (signals, false),
    ] {
        let args = ["512M", "--profile", "build", "--", "echo", "ran"];
        let mut cmd = cap(&args);
        if !scope {
            cmd.env("XDG_RUNTIME_DIR", dir.path());
        }
        // SAFETY: only prctl in the child, on a filter the closure owns.
        unsafe {
            cmd.pre_exec(move || {
                let program = libc::sock_fprog {
                    len: outer.len() as u16,
                    filter: outer.as_ptr().cast_mut(),
                };
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0
                    || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let out = cmd.output().unwrap();
        let record = check(&args, &out);
        assert!(out.stdout.is_empty(), "{record}");
        assert_eq!(record["exit"], 1, "{record}");
        let error = record["error"].as_str().unwrap();
        assert!(error.starts_with(want), "{error}");
    }
}

/// The step inside the scope only takes rights away. Without a ruleset it starts nothing.
#[test]
#[cfg(target_os = "linux")]
fn the_inner_step_starts_nothing_without_a_ruleset() {
    let step = hgl_ai_cap::sandbox::STEP;
    // No descriptor, and one that is no ruleset.
    for ruleset in ["-1", "77", "0"] {
        let out = Command::new(binary())
            .args([step, "--", "echo", "ran"])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{out:?}");
        let out = Command::new(binary())
            .args([
                step,
                "--ruleset",
                ruleset,
                "--refused",
                "2",
                "--",
                "echo",
                "ran",
            ])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        assert!(err(&out).contains("cannot apply the sandbox"), "{out:?}");
    }
}

/// A command that cannot start is an error line with cap's status, in a sandbox too.
#[test]
#[cfg(target_os = "linux")]
fn a_sandboxed_command_that_cannot_start_is_an_error() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script");
    std::fs::write(&script, format!("#!{}/absent\n", dir.path().display())).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let args = ["512M", "--profile", "build", "--", script.to_str().unwrap()];
    let record = check(&args, &cap(&args).output().unwrap());
    let error = record["error"].as_str().expect("an error line");
    assert!(error.starts_with("hgl-ai cap: "), "{error}");
    assert!(
        [126, 127].contains(&record["exit"].as_i64().unwrap()),
        "{record}"
    );
}

#[test]
fn cap_health_cli_matches_health_v1_contract() {
    let inputs = inputs::Inputs::new();
    let mut schemas = Contracts::open(&[inputs.contracts()]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let valid_file = dir.path().join("valid-host.toml");
    let invalid_file = dir.path().join("invalid-host.toml");

    std::fs::write(
        &valid_file,
        "[cap]\n\
         total_gib = 256\n\
         count_percent = 50\n\
         reserve_gib = 16\n\
         start_percent = 20\n\
         block_for = \"120s\"\n\
         recheck = \"3s\"\n\
         report_every = \"2m\"\n\
         slice_wait = \"2s\"\n\
         socket_calls = 64\n\
         census_limit = \"45s\"\n\
         census_retries = 4\n\
         author_cpu_weight = 40\n",
    )
    .unwrap();
    std::fs::write(&invalid_file, "[cap]\ntotal_gib = 0\n").unwrap();

    // Valid settings with `--json` and explicit `--host-file`.
    // Derive the expected exit status from reported checks so settings and schema
    // validation still run if the live platform sandbox is degraded (e.g. Landlock ABI < 6).
    let out = Command::new(binary())
        .args(["cap", "health", "--json", "--host-file"])
        .arg(&valid_file)
        .output()
        .unwrap();
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    let errors = schemas.check("health.v1", &value);
    assert!(errors.is_empty(), "{errors:?}: {value}");
    assert_eq!(value["unit"], "cap");
    assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
    let checks = value["checks"].as_array().unwrap();
    let live_any_fail = checks.iter().any(|c| c["level"] == "fail");
    assert_eq!(
        out.status.code(),
        Some(if live_any_fail { 1 } else { 0 }),
        "stdout={value} stderr={}",
        err(&out)
    );
    assert_eq!(out.stderr.is_empty(), !live_any_fail, "{}", err(&out));
    let find = |name: &str| checks.iter().find(|c| c["name"] == name).unwrap();
    let settings = find("settings");
    assert_eq!(settings["level"], "ok");
    let detail = settings["detail"].as_str().unwrap();
    for expected in [
        "total_gib=256",
        "count_percent=50",
        "reserve_gib=16",
        "start_percent=20",
        "block_for=2m",
        "recheck=3s",
        "report_every=2m",
        "slice_wait=2s",
        "socket_calls=64",
        "census_limit=45s",
        "census_retries=4",
        "author_cpu_weight=40",
    ] {
        assert!(detail.contains(expected), "{expected}: {detail}");
    }
    assert!(checks.iter().any(|c| c["name"] == "method"));
    assert!(checks.iter().any(|c| c["name"] == "shares"));
    #[cfg(target_os = "linux")]
    {
        for name in ["landlock", "seccomp", "sockets"] {
            assert!(checks.iter().any(|c| c["name"] == name), "missing {name}");
        }
        let shares_detail = find("shares")["detail"].as_str().unwrap();
        assert!(shares_detail.contains("size="), "{shares_detail}");
        assert!(shares_detail.contains("held="), "{shares_detail}");
    }
    #[cfg(target_os = "macos")]
    assert!(checks.iter().any(|c| c["name"] == "seatbelt"));

    // Human-readable output without `--json`.
    let human = Command::new(binary())
        .args(["cap", "health", "--host-file"])
        .arg(&valid_file)
        .output()
        .unwrap();
    assert_eq!(
        human.status.code(),
        Some(if live_any_fail { 1 } else { 0 }),
        "{}",
        err(&human)
    );
    assert_eq!(human.stderr.is_empty(), !live_any_fail, "{}", err(&human));
    let text = String::from_utf8(human.stdout).unwrap();
    assert!(text.starts_with("cap "), "{text}");
    assert!(text.contains("\nok   settings: "), "{text}");

    // Fallback to HGL_AI_HOST_FILE when --host-file is omitted.
    let via_env = Command::new(binary())
        .args(["cap", "health", "--json"])
        .env(hgl_ai_kit::settings::HOST_FILE_ENV, &valid_file)
        .output()
        .unwrap();
    let env_val: Value = serde_json::from_slice(&via_env.stdout).unwrap();
    assert!(schemas.check("health.v1", &env_val).is_empty());
    let env_fail = env_val["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["level"] == "fail");
    assert_eq!(
        via_env.status.code(),
        Some(if env_fail { 1 } else { 0 }),
        "{}",
        err(&via_env)
    );
    let env_detail = env_val["checks"][0]["detail"].as_str().unwrap();
    assert!(env_detail.contains("total_gib=256"));

    // Leading `--json` forms (CLI front and deploy command_health).
    for argv in [&["--json", "cap", "health"][..], &["--json", "health"][..]] {
        let out = Command::new(binary())
            .args(argv)
            .arg("--host-file")
            .arg(&valid_file)
            .output()
            .unwrap();
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(schemas.check("health.v1", &v).is_empty(), "{argv:?}: {v}");
        let any_fail = v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["level"] == "fail");
        assert_eq!(
            out.status.code(),
            Some(if any_fail { 1 } else { 0 }),
            "{argv:?}: {}",
            err(&out)
        );
    }

    // Invalid [cap] settings: exit 1, valid health.v1 JSON with failing settings check.
    let bad_json = Command::new(binary())
        .args(["cap", "health", "--json", "--host-file"])
        .arg(&invalid_file)
        .output()
        .unwrap();
    assert_eq!(bad_json.status.code(), Some(1));
    assert!(!bad_json.stderr.is_empty());
    let bad_val: Value = serde_json::from_slice(&bad_json.stdout).unwrap();
    let errors = schemas.check("health.v1", &bad_val);
    assert!(errors.is_empty(), "{errors:?}: {bad_val}");
    assert_eq!(bad_val["checks"][0]["name"], "settings");
    assert_eq!(bad_val["checks"][0]["level"], "fail");
    assert!(bad_val["checks"][0]["fix"].is_string());

    // Invalid [cap] settings without `--json`: exit 1, shows FAIL line and fix.
    let bad_human = Command::new(binary())
        .args(["cap", "health", "--host-file"])
        .arg(&invalid_file)
        .output()
        .unwrap();
    assert_eq!(bad_human.status.code(), Some(1));
    let bad_text = String::from_utf8(bad_human.stdout).unwrap();
    assert!(bad_text.contains("\nFAIL settings: "), "{bad_text}");
    assert!(bad_text.contains("; fix: "), "{bad_text}");

    // Unknown flag to `cap health` returns usage exit 2.
    let usage = Command::new(binary())
        .args(["cap", "health", "--no-such-flag"])
        .output()
        .unwrap();
    assert_eq!(usage.status.code(), Some(2));
    assert!(usage.stdout.is_empty());
    let usage_err = err(&usage);
    assert!(usage_err.starts_with("hgl-ai cap: "), "{usage_err}");

    // Without `--profile`, no `profile` check is emitted.
    assert!(checks.iter().all(|c| c["name"] != "profile"));

    // `--profile NAME` (before or after `health`) adds a `profile` check in health.v1.
    for (argv, expected_name) in [
        (
            &["cap", "health", "--json", "--profile", "build"][..],
            "build",
        ),
        (
            &["cap", "--profile=source", "health", "--json"][..],
            "source",
        ),
    ] {
        let out = Command::new(binary())
            .args(argv)
            .arg("--host-file")
            .arg(&valid_file)
            .output()
            .unwrap();
        let val: Value = serde_json::from_slice(&out.stdout).unwrap();
        let errors = schemas.check("health.v1", &val);
        assert!(errors.is_empty(), "{argv:?}: {errors:?}: {val}");
        let list = val["checks"].as_array().unwrap();
        let any_fail = list.iter().any(|c| c["level"] == "fail");
        assert_eq!(
            out.status.code(),
            Some(if any_fail { 1 } else { 0 }),
            "{argv:?}: stdout={val} stderr={}",
            err(&out)
        );
        let profile_check = list.iter().find(|c| c["name"] == "profile").unwrap();
        let detail = profile_check["detail"].as_str().unwrap();
        assert!(detail.contains(expected_name), "{profile_check}");
        #[cfg(target_os = "macos")]
        if hgl_ai_cap::seatbelt::probe::is_confined().unwrap_or(false) {
            assert_eq!(profile_check["level"], "fail", "{profile_check}");
            assert_eq!(out.status.code(), Some(1));
        }
    }

    // Invalid `--profile` name returns usage exit 2.
    for argv in [
        &["cap", "health", "--profile", "no-such-profile"][..],
        &["cap", "--profile=no-such-profile", "health"][..],
    ] {
        let bad = Command::new(binary()).args(argv).output().unwrap();
        assert_eq!(bad.status.code(), Some(2), "{argv:?}: {}", err(&bad));
        assert!(bad.stdout.is_empty(), "{argv:?}");
        assert!(err(&bad).starts_with("hgl-ai cap: "), "{argv:?}");
    }
}

#[test]
#[cfg(target_os = "linux")]
fn cap_health_detects_outer_seccomp_and_nonblocking_bus_and_nonexec_systemd_run() {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::process::CommandExt as _;

    let dir = tempfile::tempdir().unwrap();
    let host_file = dir.path().join("host.toml");
    std::fs::write(&host_file, "[cap]\n").unwrap();

    // 1. An outer seccomp filter returning EINVAL on SYS_seccomp fails the seccomp check
    // even though /proc/self/status still shows Seccomp: 2 and a positive filter count.
    let op = |code: u32, k: u32, jf: u8| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf,
        k,
    };
    let block_seccomp = [
        op(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0),
        op(
            libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
            libc::SYS_seccomp as u32,
            1,
        ),
        op(
            libc::BPF_RET | libc::BPF_K,
            libc::SECCOMP_RET_ERRNO | libc::EINVAL as u32,
            0,
        ),
        op(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ALLOW, 0),
    ];
    let mut cmd = Command::new(binary());
    cmd.args(["cap", "health", "--json", "--host-file"])
        .arg(&host_file);
    // SAFETY: only prctl in the child on a filter owned by the closure.
    unsafe {
        cmd.pre_exec(move || {
            let program = libc::sock_fprog {
                len: block_seccomp.len() as u16,
                filter: block_seccomp.as_ptr().cast_mut(),
            };
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0
                || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", err(&out));
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    let checks = val["checks"].as_array().unwrap();
    let seccomp = checks.iter().find(|c| c["name"] == "seccomp").unwrap();
    assert_eq!(seccomp["level"], "fail", "{seccomp}");
    assert!(seccomp["detail"].as_str().unwrap().contains("SYS_seccomp"));
    let sockets = checks.iter().find(|c| c["name"] == "sockets").unwrap();
    assert_eq!(sockets["level"], "warn", "{sockets}");
    let d = sockets["detail"].as_str().unwrap();
    if d.contains("PIDFD_THREAD supported") {
        assert!(d.contains("listener"), "{sockets}");
    } else {
        assert!(d.contains("PIDFD_THREAD unavailable"), "{sockets}");
    }

    // 2. Non-executable `systemd-run` on PATH reports rlimit (not scope).
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir(&bin_dir).unwrap();
    let fake_sr = bin_dir.join("systemd-run");
    std::fs::write(&fake_sr, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&fake_sr, std::fs::Permissions::from_mode(0o644)).unwrap();
    let out = Command::new(binary())
        .args(["cap", "health", "--json", "--host-file"])
        .arg(&host_file)
        .env("PATH", &bin_dir)
        .output()
        .unwrap();
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    let method = val["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "method")
        .unwrap();
    assert_eq!(method["level"], "warn", "{method}");
    let method_detail = method["detail"].as_str().unwrap();
    assert!(method_detail.contains("not executable"), "{method}");

    // 3. A listening bus socket with a full accept queue must not hang `cap health`.
    if confined() {
        return;
    }
    std::fs::set_permissions(&fake_sr, std::fs::Permissions::from_mode(0o755)).unwrap();
    let bus_path = dir.path().join("bus");
    if bus_path.as_os_str().as_bytes().len() >= 107 {
        return;
    }
    let make_addr = |p: &Path| {
        // SAFETY: zeroed sockaddr_un is valid.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = p.as_os_str().as_bytes();
        for (dst, &src) in addr.sun_path.iter_mut().zip(bytes) {
            *dst = src as libc::c_char;
        }
        let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
        (addr, len as libc::socklen_t)
    };
    // SAFETY: creating a local Unix listener for this test.
    let listen_fd =
        unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(listen_fd >= 0);
    // SAFETY: listen_fd is a fresh descriptor.
    let listener = unsafe { OwnedFd::from_raw_fd(listen_fd) };
    let (addr, len) = make_addr(&bus_path);
    // SAFETY: valid sockaddr_un and open socket.
    assert_eq!(
        unsafe {
            libc::bind(
                listener.as_raw_fd(),
                (&raw const addr).cast::<libc::sockaddr>(),
                len,
            )
        },
        0
    );
    // SAFETY: open bound socket with backlog 1.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 1) }, 0);
    let mut clients = Vec::new();
    for _ in 0..8 {
        // SAFETY: nonblocking client socket to fill the accept queue.
        let fd = unsafe {
            libc::socket(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
            )
        };
        assert!(fd >= 0);
        // SAFETY: fd is a fresh descriptor.
        let client = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: valid sockaddr_un and open socket.
        let rc = unsafe {
            libc::connect(
                client.as_raw_fd(),
                (&raw const addr).cast::<libc::sockaddr>(),
                len,
            )
        };
        if rc == 0 {
            clients.push(client);
        } else {
            break;
        }
    }
    let out = Command::new(binary())
        .args(["cap", "health", "--json", "--host-file"])
        .arg(&host_file)
        .env("PATH", &bin_dir)
        .env("XDG_RUNTIME_DIR", dir.path())
        .output()
        .unwrap();
    drop(clients);
    drop(listener);
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    let method = val["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "method")
        .unwrap();
    assert_eq!(method["level"], "warn", "{method}");
    let detail = method["detail"].as_str().unwrap();
    assert!(detail.contains("unconfirmed"), "{method}");
    assert!(detail.contains("busy"), "{method}");
    assert!(!detail.starts_with("rlimit"), "{method}");
}

#[test]
fn cap_dry_run_prints_plan_and_never_executes_command() {
    use std::os::unix::ffi::OsStrExt as _;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let work = root.join("work");
    let src = root.join("src");
    let sock = work.join("sock");
    let marker = root.join("ran");
    for path in [&work, &src, &sock] {
        std::fs::create_dir_all(path).unwrap();
    }
    let work_s = work.to_str().unwrap();
    let src_s = src.to_str().unwrap();
    let sock_s = sock.to_str().unwrap();
    let marker_s = marker.to_str().unwrap();
    let confined_macos =
        cfg!(target_os = "macos") && hgl_ai_cap::seatbelt::probe::is_confined().unwrap();

    // Unsandboxed --dry-run --json works everywhere (even with a missing TMPDIR) and never runs CMD.
    let missing_tmp = root.join("no-such-tmpdir");
    let plain = cap(&[
        "1G",
        "--dry-run",
        "--json",
        "--",
        "sh",
        "-c",
        r#"touch "$1""#,
        "sh",
        marker_s,
    ])
    .env("TMPDIR", &missing_tmp)
    .output()
    .unwrap();
    assert!(plain.status.success(), "{}", err(&plain));
    assert!(plain.stderr.is_empty(), "{}", err(&plain));
    assert!(!marker.exists(), "dry-run must never execute CMD");
    let plain_val: Value = serde_json::from_slice(&plain.stdout).unwrap();
    assert!(plain_val["sandbox"].is_null());
    let plain_method = plain_val["method"].as_str().unwrap();
    assert!(matches!(plain_method, "scope" | "rlimit"));
    assert_eq!(plain_val["limits"]["rlimit_address_limit"], true);
    assert_eq!(
        plain_val["limits"]["address_limit"],
        plain_method == "rlimit"
    );

    // Non-UTF-8 argv bytes stay distinct from literal U+FFFD in both JSON and human output.
    let raw_arg = std::ffi::OsStr::from_bytes(b"a\xffb");
    let rep_arg = "a\u{FFFD}b";
    let non_utf8_json = cap(&["1G", "--dry-run", "--json", "--", "/bin/echo"])
        .arg(raw_arg)
        .arg(rep_arg)
        .output()
        .unwrap();
    assert!(non_utf8_json.status.success(), "{}", err(&non_utf8_json));
    let nu_val: Value = serde_json::from_slice(&non_utf8_json.stdout).unwrap();
    assert_eq!(nu_val["command"]["argv"][1]["bytes_hex"], "61ff62");
    assert_eq!(nu_val["command"]["argv"][2], rep_arg);
    let non_utf8_human = cap(&["1G", "--dry-run", "--", "/bin/echo"])
        .arg(raw_arg)
        .arg(rep_arg)
        .output()
        .unwrap();
    assert!(non_utf8_human.status.success(), "{}", err(&non_utf8_human));
    let nu_text = String::from_utf8(non_utf8_human.stdout).unwrap();
    assert!(nu_text.contains(r#"b"a\xffb""#), "{nu_text}");
    assert!(nu_text.contains("\"a\u{FFFD}b\""), "{nu_text}");

    // Human-readable and JSON sandboxed --dry-run (or nested Seatbelt refusal on confined macOS).
    let mut human_args = vec![
        "2G",
        "--time",
        "2m",
        "--kill-after",
        "15s",
        "--no-address-limit",
        "--soft",
        "1G",
        "--soft-time",
        "30s",
        "--profile",
        "build",
        "--writable",
        work_s,
        "--readable",
        src_s,
        "--terminal",
        "--dry-run",
    ];
    #[cfg(target_os = "linux")]
    let mut sockets_active = true;
    #[cfg(not(target_os = "linux"))]
    let sockets_active = false;
    #[cfg(target_os = "linux")]
    human_args.extend(["--sockets", sock_s]);
    human_args.extend(["--", "sh", "-c", r#"touch "$1""#, "sh", marker_s]);
    #[cfg(target_os = "linux")]
    let mut human_out = cap(&human_args).output().unwrap();
    #[cfg(not(target_os = "linux"))]
    let human_out = cap(&human_args).output().unwrap();
    assert!(!marker.exists(), "dry-run must never execute CMD");
    #[cfg(target_os = "linux")]
    if refused_by_an_old_kernel(&human_args, &human_out) {
        sockets_active = false;
        let idx = human_args.iter().position(|a| *a == "--sockets").unwrap();
        human_args.drain(idx..idx + 2);
        human_out = cap(&human_args).output().unwrap();
        assert!(!marker.exists(), "dry-run must never execute CMD");
    }
    if confined_macos {
        assert_eq!(human_out.status.code(), Some(1));
        assert!(human_out.stdout.is_empty());
        assert!(
            err(&human_out).contains("cannot apply a nested Seatbelt profile"),
            "{}",
            err(&human_out)
        );
        return;
    }
    assert!(human_out.status.success(), "{}", err(&human_out));
    assert!(human_out.stderr.is_empty(), "{}", err(&human_out));
    let human = String::from_utf8(human_out.stdout).unwrap();
    assert!(human.contains("dry-run: hgl-ai cap"), "{human}");
    assert!(human.contains("memory: 2G (2147483648 bytes,"), "{human}");
    assert!(human.contains("time: 2m (kill-after: 15s)"), "{human}");
    assert!(human.contains("soft: memory=1G, time=30s"), "{human}");
    assert!(
        human.contains("sandbox: profile=build role=builder-step"),
        "{human}"
    );
    assert!(human.contains(&format!("{work_s:?}")), "{human}");
    assert!(human.contains(&format!("{src_s:?}")), "{human}");
    if sockets_active {
        assert!(human.contains(&format!("{sock_s:?}")), "{human}");
    }

    // Structured --dry-run --json prints valid JSON and never runs CMD.
    let mut json_args = vec!["--json"];
    json_args.extend(human_args);
    let json_out = cap(&json_args).output().unwrap();
    assert!(json_out.status.success(), "{}", err(&json_out));
    assert!(json_out.stderr.is_empty(), "{}", err(&json_out));
    assert!(!marker.exists(), "dry-run --json must never execute CMD");
    let val: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(val["dry_run"], true);
    assert!(matches!(val["method"].as_str(), Some("scope" | "rlimit")));
    assert_eq!(val["limits"]["mem_bytes"], 2u64 << 30);
    assert_eq!(val["limits"]["mem"], "2G");
    assert_eq!(val["limits"]["time_secs"], 120);
    assert_eq!(val["limits"]["kill_after_secs"], 15);
    assert_eq!(val["limits"]["address_limit"], false);
    assert_eq!(val["limits"]["rlimit_address_limit"], false);
    assert_eq!(val["limits"]["soft"]["memory_bytes"], 1u64 << 30);
    assert_eq!(val["limits"]["soft"]["memory"], "1G");
    assert_eq!(val["limits"]["soft"]["time_secs"], 30);
    assert_eq!(val["limits"]["soft"]["time"], "30s");
    assert!(val["admission"]["mode"].is_string());
    assert_eq!(val["sandbox"]["profile"], "build");
    assert_eq!(val["sandbox"]["role"], "builder-step");
    assert_eq!(val["sandbox"]["writable"], json!([work_s]));
    assert_eq!(val["sandbox"]["readable"], json!([src_s]));
    assert_eq!(val["sandbox"]["terminal_flag"], true);
    assert_eq!(val["sandbox"]["terminal"], true);
    if sockets_active {
        assert_eq!(val["sandbox"]["sockets"], sock_s);
    } else {
        assert!(val["sandbox"]["sockets"].is_null());
    }
    let want_argv = json!(["sh", "-c", r#"touch "$1""#, "sh", marker_s]);
    assert_eq!(val["command"]["argv"], want_argv);

    // --terminal alone selects the seat sandbox profile.
    let term = cap(&["1G", "--dry-run", "--json", "--terminal", "--", "true"])
        .output()
        .unwrap();
    assert!(term.status.success(), "{}", err(&term));
    let term_val: Value = serde_json::from_slice(&term.stdout).unwrap();
    assert_eq!(term_val["sandbox"]["profile"], "seat");
    assert_eq!(term_val["sandbox"]["terminal_flag"], true);
    assert_eq!(term_val["sandbox"]["terminal"], true);
}

#[test]
fn cap_dry_run_rejects_invalid_flags_and_refused_sandbox_combinations() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let work = root.join("work");
    let inside = work.join("inside");
    let outside = root.join("outside");
    let link = root.join("link");
    for path in [&inside, &outside] {
        std::fs::create_dir_all(path).unwrap();
    }
    std::os::unix::fs::symlink(&work, &link).unwrap();
    let work_s = work.to_str().unwrap();
    let inside_s = inside.to_str().unwrap();
    let outside_s = outside.to_str().unwrap();
    let link_s = link.to_str().unwrap();
    let confined_macos =
        cfg!(target_os = "macos") && hgl_ai_cap::seatbelt::probe::is_confined().unwrap();

    let assert_refused = |args: &[&str], expected: &str| {
        let out = cap(args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", err(&out));
        assert!(out.stdout.is_empty(), "{args:?}");
        let stderr = err(&out);
        assert!(stderr.starts_with("hgl-ai cap: "), "{args:?}: {stderr}");
        assert!(stderr.contains(expected), "{args:?}: {stderr}");
    };
    let sock_outside_err = if cfg!(target_os = "linux") {
        "not inside a writable"
    } else {
        "Linux only"
    };
    let sock_source_err = if cfg!(target_os = "linux") {
        "source profile has no sockets"
    } else {
        "Linux only"
    };
    let overlap_read_err = if confined_macos {
        "cannot apply a nested Seatbelt profile"
    } else {
        "readable directory is inside a writable one"
    };
    let overlap_fetch_err = if confined_macos {
        "cannot apply a nested Seatbelt profile"
    } else {
        "fetch writes overlap the checkout"
    };

    // Refused sandbox profile/path combinations exit 1 with an error on stderr.
    assert_refused(
        &[
            "1G",
            "--dry-run",
            "--profile",
            "fetch",
            "--terminal",
            "--",
            "true",
        ],
        "fetch profile has no terminals",
    );
    assert_refused(
        &[
            "1G",
            "--dry-run",
            "--profile",
            "source",
            "--terminal",
            "--",
            "true",
        ],
        "source profile has no terminals",
    );
    assert_refused(
        &[
            "1G",
            "--dry-run",
            "--writable",
            work_s,
            "--readable",
            inside_s,
            "--",
            "true",
        ],
        overlap_read_err,
    );
    assert_refused(
        &[
            "1G",
            "--dry-run",
            "--profile",
            "fetch",
            "--readable",
            work_s,
            "--writable",
            inside_s,
            "--",
            "true",
        ],
        overlap_fetch_err,
    );
    assert_refused(
        &[
            "1G",
            "--dry-run",
            "--writable",
            work_s,
            "--sockets",
            outside_s,
            "--",
            "true",
        ],
        sock_outside_err,
    );
    assert_refused(
        &[
            "1G",
            "--dry-run",
            "--profile",
            "source",
            "--writable",
            work_s,
            "--sockets",
            inside_s,
            "--",
            "true",
        ],
        sock_source_err,
    );
    assert_refused(
        &["1G", "--dry-run", "--writable", link_s, "--", "true"],
        "expected a real Seatbelt grant directory",
    );

    // Fetch refuses TMPDIR set inside a readable checkout without creating any directory.
    let tmp_overlap = cap(&[
        "1G",
        "--dry-run",
        "--profile",
        "fetch",
        "--readable",
        work_s,
        "--",
        "true",
    ])
    .env("TMPDIR", &inside)
    .output()
    .unwrap();
    assert_eq!(tmp_overlap.status.code(), Some(1), "{}", err(&tmp_overlap));
    assert!(tmp_overlap.stdout.is_empty());
    assert!(
        err(&tmp_overlap).contains(overlap_fetch_err),
        "{}",
        err(&tmp_overlap)
    );
    assert_eq!(std::fs::read_dir(&inside).unwrap().count(), 0);

    // Usage errors exit 2, including --json without --dry-run.
    let assert_usage = |args: &[&str]| {
        let out = cap(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", err(&out));
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(err(&out).starts_with("hgl-ai cap: "), "{args:?}");
    };
    assert_usage(&["1G", "--json", "--", "true"]);
    assert_usage(&["lots", "--dry-run", "--", "true"]);
    assert_usage(&["1G", "--dry-run", "--profile", "unknown", "--", "true"]);

    // Nonexistent target command exits 127.
    let missing = cap(&["1G", "--dry-run", "--", "hgl-ai-no-such-command"])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(127));
    assert!(missing.stdout.is_empty());
    assert!(err(&missing).contains("command not found"));
}

#[test]
fn grant_read_opens_only_the_named_regular_files_and_refuses_unsafe_ones() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let login = root.join("login");
    let work = root.join("work");
    std::fs::create_dir_all(&login).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let token_a = login.join("token-a");
    let token_b = login.join("token-b");
    let sibling = login.join("sibling");
    let missing = login.join("absent");
    std::fs::write(&token_a, "alpha").unwrap();
    std::fs::write(&token_b, "beta").unwrap();
    std::fs::write(&sibling, "secret").unwrap();
    let [a_s, b_s, sib_s, miss_s, login_s, work_s] =
        [&token_a, &token_b, &sibling, &missing, &login, &work].map(|p| p.to_str().unwrap());

    // Repeatable --grant-read works alone (selecting the seat sandbox) and across profiles,
    // skips missing files, and exposes neither writes nor siblings nor directory listings.
    for profile in [
        vec![],
        vec!["--profile", "seat"],
        vec!["--profile", "build"],
        vec!["--profile", "source"],
    ] {
        let mut args = vec!["1G"];
        args.extend(&profile);
        args.extend([
            "--grant-read",
            a_s,
            "--grant-read",
            miss_s,
            "--grant-read",
            b_s,
            "--",
            "sh",
            "-ec",
            r#"cat "$1" "$2"
            if (echo no > "$1") 2>/dev/null; then exit 11; fi
            if rm "$1" 2>/dev/null; then exit 12; fi
            if cat "$3" 2>/dev/null; then exit 13; fi
            if ls "$4" >/dev/null 2>&1; then exit 14; fi"#,
            "sh",
            a_s,
            b_s,
            sib_s,
            login_s,
        ]);
        let out = cap(&args).current_dir(&root).output().unwrap();
        let ran = checked_sandbox_run(&args, &out);
        if ran {
            assert_eq!(out.stdout, b"alphabeta", "{profile:?}");
        }
    }

    // Refusals fail before exec with exit 1 and no command output.
    let link_file = login.join("link");
    std::os::unix::fs::symlink(&token_a, &link_file).unwrap();
    let link_dir = root.join("link-dir");
    std::os::unix::fs::symlink(&login, &link_dir).unwrap();
    let hard_link = login.join("hard-link");
    std::fs::hard_link(&sibling, &hard_link).unwrap();
    let in_work = work.join("key");
    std::fs::write(&in_work, "writable").unwrap();
    let link_dir_token = link_dir.join("token-a");

    let assert_refused = |grant: &str, expected: Option<&str>| {
        let args = [
            "1G",
            "--profile",
            "seat",
            "--writable",
            work_s,
            "--grant-read",
            grant,
            "--",
            "echo",
            "ran",
        ];
        let out = cap(&args).current_dir(&root).output().unwrap();
        let record = check(&args, &out);
        assert_eq!(record["exit"], 1, "{grant}");
        assert!(out.stdout.is_empty(), "{grant}");
        if let Some(expected) = expected {
            assert_eq!(
                record["error"],
                format!("hgl-ai cap: {expected}"),
                "{grant}"
            );
        }
    };

    assert_refused("login/token-a", None);
    assert_refused(
        in_work.to_str().unwrap(),
        Some("a granted file is inside a writable one"),
    );
    assert_refused(link_file.to_str().unwrap(), None);
    assert_refused(link_dir_token.to_str().unwrap(), None);
    assert_refused(login_s, None);
    assert_refused(hard_link.to_str().unwrap(), None);
    if rustix::process::geteuid().as_raw() != 0
        && let Ok(hosts) = std::path::Path::new("/etc/hosts").canonicalize()
        && hosts.symlink_metadata().is_ok_and(|m| m.is_file())
    {
        assert_refused(hosts.to_str().unwrap(), None);
    }
}
