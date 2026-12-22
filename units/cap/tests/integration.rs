#![cfg(feature = "integration")]

use hgl_ai_kit::testing::player::{Contracts, UnitToml};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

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
    let mut cmd = Command::new(binary());
    cmd.arg("cap").args(args);
    cmd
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
        let soft: Value = serde_json::from_str(line).unwrap_or_else(|_| panic!("{stderr}"));
        assert_eq!(soft["cap"], "soft");
        record["lines"].as_array_mut().unwrap().push(soft);
    }
    if last.starts_with("hgl-ai cap: ") {
        record["error"] = json!(last);
    } else {
        let result: Value = serde_json::from_str(last).unwrap_or_else(|_| panic!("{stderr}"));
        assert_eq!(result["status"], code);
        if result["memory_limit"] == false
            && result["time_limit"] == false
            && result["stopped"] == false
        {
            assert_eq!(result["command_status"], code);
        }
        record["result"] = result;
    }
    let inputs = inputs::Inputs::new();
    let unit = UnitToml::load(&inputs.unit_toml()).unwrap();
    assert_eq!(unit.provides, ["cmd.cap.run.v1"]);
    assert!(unit.consumes.is_empty());
    let mut schemas = Contracts::open(&[inputs.contracts()]).unwrap();
    let errors = schemas.check(&unit.provides[0], &record);
    assert!(errors.is_empty(), "{errors:?} {record}");
    record
}

#[test]
fn a_cap_child_argument_that_is_not_utf8_still_runs() {
    use std::os::unix::ffi::OsStrExt as _;
    let arg = std::ffi::OsStr::from_bytes(b"a\xffb");
    let out = std::process::Command::new(binary())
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
        Command::new(binary())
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
    let mut child = cap(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut lines = String::new();
    for _ in 0..2 {
        assert_ne!(stderr.read_line(&mut lines).unwrap(), 0, "{lines}");
        let line: Value = serde_json::from_str(lines.lines().last().unwrap()).unwrap();
        assert_eq!(line["cap"], "soft");
    }
    child.stdin.take().unwrap().write_all(b"continued").unwrap();
    let mut out = child.wait_with_output().unwrap();
    assert_eq!(out.stdout, b"continued");
    assert_ne!(stderr.read_line(&mut lines).unwrap(), 0);
    assert_eq!(stderr.read_line(&mut lines).unwrap(), 0);
    out.stderr = lines.into_bytes();
    let record = check(&args, &out);
    assert_eq!(record["exit"], 0);
    assert_eq!(record["lines"][0]["soft"], "0s");
    assert_eq!(record["lines"][1]["soft"], "1B");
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
    let out = Command::new("sh")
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
    for profile in ["seat", "fetch"] {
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
        let scratch = Path::new(std::str::from_utf8(&out.stdout).unwrap());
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
if [ "$PROFILE" = reviewer ]; then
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
for file in $READS; do cat -- "$file"; done
for file in $DENIED; do
    if cat -- "$file" 2>/dev/null; then exit 11; fi
done
"#;
    let unit = ["--binding", "binding.json", "--cwd", "task"];
    let cases: [(&[&str], &str, &str); 6] = [
        (
            &["--host-file", explicit, "run"],
            "binding.json task/source host/explicit.toml",
            default,
        ),
        (
            &["--host-file=host/explicit.toml", "run"],
            "binding.json task/source host/explicit.toml",
            default,
        ),
        (
            &["--json", "run", "--host-file", explicit],
            "binding.json task/source host/explicit.toml",
            default,
        ),
        (
            &["--host-file", "--binding", "run"],
            "binding.json task/source --binding",
            "host/explicit.toml .config/hgl-ai/host.toml",
        ),
        (
            &["--request", "--cwd", "run"],
            "binding.json task/source .config/hgl-ai/host.toml",
            "host/explicit.toml --binding",
        ),
        (
            &["--request=--cwd", "--host-file", "--binding", "run"],
            "binding.json task/source --binding",
            "host/explicit.toml .config/hgl-ai/host.toml",
        ),
    ];
    for adaptor in ["seat-agy", "seat-codex", "seat-claude"] {
        let seat = root.join(adaptor);
        fs::write(&seat, script).unwrap();
        fs::set_permissions(&seat, fs::Permissions::from_mode(0o700)).unwrap();
        let program = format!("./{adaptor}");
        for (kit, reads, denied) in cases {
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
                .env("READS", reads)
                .env("DENIED", denied)
                .output()
                .unwrap();
            if checked_sandbox_run(&args, &out) {
                let expected: String = reads.split(' ').map(|f| format!("{f}\n")).collect();
                assert_eq!(String::from_utf8(out.stdout).unwrap(), expected, "{args:?}");
            }
        }
    }
}

// A command the seat runs reads the host file the flag named, as the seat does:
// the child's environment names it. Without the flag the environment is the
// caller's, and the unselected default stays denied.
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
