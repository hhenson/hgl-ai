//! The built front with an isolated install root and a live JetStream health case.

mod closed_stdout;
mod non_utf8_args;
#[path = "../tests/support/mod.rs"]
mod support;

use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use hgl_ai_kit::testing::{command_player::CommandPlayer, player::Contracts};
use serde_json::{Value, json};
use support::{examples, install};

hgl_ai_kit::command_player_test!();

const RUN: &str = "cmd.cli.run.v1";

fn binary() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        return dir.parent().unwrap().join("bin/hgl-ai");
    }
    env!("CARGO_BIN_EXE_hgl-ai").into()
}

fn cli(root: &Path) -> Command {
    let mut command = Command::new(binary());
    command
        .env("HGL_AI_ROOT", root)
        .env_remove("HGL_AI_CONFIG")
        .env_remove("HGL_AI_ROLES_CLIENT");
    command
}

/// Makes the program at `path` with the shell command `make`, given `from` as `$1` and
/// `path` as `$2`. A child writes it: a fork by another test can inherit a writable
/// descriptor of this process, and Linux refuses to run a file held so (ETXTBSY).
fn program(path: &Path, make: &str, from: impl AsRef<OsStr>) {
    let made = Command::new("/bin/sh")
        .args(["-c", &format!(r#"{make} && chmod 755 "$2""#), "sh"])
        .arg(from)
        .arg(path)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
}

fn script(path: &Path, body: &str) {
    let text = format!("#!/bin/sh\n{body}\n");
    program(path, r#"printf %s "$1" >"$2""#, text);
}

fn copy(from: &Path, path: &Path) {
    program(path, r#"cp "$1" "$2""#, from);
}

#[test]
fn managed_worker_dispatch_preserves_the_seat_wrapper() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("seat");
    let root = home.join(".local/bin/v3");
    fs::create_dir_all(home.join("queue-bridge")).unwrap();
    let owner = install(&root, "builder", &["build"]);
    script(
        &owner,
        r#"echo 'Only status and log are available on this seat' >&2; exit 2"#,
    );
    let pair = dir.path().join("units/builder/bin");
    fs::create_dir_all(&pair).unwrap();
    script(&pair.join("builder"), "exit 0");
    let output = cli(&root).args(["build", "run"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        output.stderr,
        b"Only status and log are available on this seat\n"
    );
}

#[test]
fn a_turn_s_client_serves_its_unit_and_only_a_failed_start_falls_back() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    script(&install(root, "roles", &["note"]), "echo installed");
    script(&install(root, "forge", &["issues"]), "echo forge");
    let client = root.join("client");
    script(&client, r#"echo "client $*"; exit 7"#);
    let run = |args: &[&str]| {
        let mut command = cli(root);
        let output = command.env("HGL_AI_ROLES_CLIENT", &client).args(args);
        let output = output.output().unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (
            output.status.code(),
            text(output.stdout),
            text(output.stderr),
        )
    };
    // As the front reads the words, also after a `--`. The client's failure is its own.
    for args in [&["--json", "note", "send"][..], &["--", "note", "send"]] {
        let said = format!("client {}\n", args.join(" "));
        assert_eq!(run(args), (Some(7), said, "".into()));
    }
    assert_eq!(run(&["issues"]), (Some(0), "forge\n".into(), "".into()));
    let falls_back = || {
        let (code, out, err) = run(&["note"]);
        assert_eq!((code, out.as_str()), (Some(0), "installed\n"));
        assert!(err.contains("cannot run the serving roles client"), "{err}");
    };
    fs::set_permissions(&client, fs::Permissions::from_mode(0o600)).unwrap();
    falls_back();
    fs::remove_file(&client).unwrap();
    falls_back();
}

#[test]
fn installed_programs_answer_from_the_examples() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let roots = examples(root);
    let player = |unit, group| {
        let path = install(root, unit, &[group]);
        let player = CommandPlayer::new(&roots, RUN, path.parent().unwrap()).unwrap();
        copy(player.program(), &path);
        player
    };
    let owner = player("owner", "thread");
    let deploy = player("deploy", "deploy");
    for example in Contracts::open(&roots).unwrap().examples(RUN).unwrap().0 {
        let args: Vec<String> = serde_json::from_value(example.value["args"].clone()).unwrap();
        let output = cli(root).args(&args).output().unwrap();
        assert_eq!(
            json!(output.status.code()),
            example.value["exit"],
            "{args:?}: {output:?}"
        );
        if let Some(unit) = example.value.get("unit") {
            let runs = if unit == "owner" {
                owner.runs()
            } else {
                deploy.runs()
            };
            assert_eq!(
                runs.last().unwrap()["args"],
                json!(args.iter().filter(|a| *a != "--json").collect::<Vec<_>>())
            );
        } else {
            assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).unwrap(),
                example.value["result"]
            );
        }
    }
    assert_eq!(owner.runs().len(), 4);
    assert_eq!(deploy.runs().len(), 1);
}

#[test]
fn the_binary_discovers_a_new_unit_beside_its_bin_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("bin")).unwrap();
    let path = root.join("bin/hgl-ai");
    copy(&binary(), &path);
    let help = || {
        let output = Command::new(&path)
            .env_remove("HGL_AI_ROOT")
            .arg("help")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(!help().contains("restart"));
    script(&install(root, "deploy", &["deploy", "restart"]), "exit 3");
    assert!(help().contains("restart (deploy)"));
    let output = Command::new(path)
        .env_remove("HGL_AI_ROOT")
        .arg("restart")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
}

/// As deploy asks a version that it has just put in its place.
#[test]
fn the_binary_answers_health_where_deploy_starts_it() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("cli/bin");
    fs::create_dir_all(&bin).unwrap();
    let path = bin.join("cli");
    copy(&binary(), &path);
    let output = Command::new(path)
        .env_clear()
        .args(["--json", "health"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let health: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(health["unit"], "cli");
    assert_eq!(health["checks"][0]["level"], "ok");
}

#[test]
fn no_program_or_two_owners_runs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = install(root, "owner", &["thread"]);
    let refused = |expected| {
        let output = cli(root)
            .args(["thread", "list", "--json"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["error"], expected);
    };
    refused("no program");
    script(&path, "exit 42");
    script(&install(root, "console", &["thread"]), "exit 42");
    refused("group of two units");
    let help = cli(root).args(["help", "--json"]).output().unwrap();
    assert_eq!(help.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&help.stdout).unwrap();
    assert_eq!(
        result["conflicts"],
        json!([{"group":"thread", "units":["console", "owner"]}])
    );
}

#[test]
fn original_arguments_environment_and_streams() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    script(
        &install(root, "owner", &["thread"]),
        r#"
printf '%s\n' "$@"
printf '%s\n' "$HGL_AI_CONFIG" >&2
cat
exit 7"#,
    );
    for args in [
        vec![
            "--config", "deploy", "--json", "thread", "list", "--", "--json", "",
        ],
        vec!["--config=a file", "thread", "--help", "--version", "--json"],
        vec!["thread", "list", "--config", "two words", "--json"],
        vec!["help", "thread", "list"],
    ] {
        let mut child = cli(root)
            .env("HGL_AI_CONFIG", "inherited")
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"input").unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(7), "{out:?}");
        assert_eq!(out.stdout, format!("{}\ninput", args.join("\n")).as_bytes());
        assert_eq!(out.stderr, b"inherited\n");
    }
}

#[test]
fn unreachable_hub_is_status_10() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for group in ["state", "build"] {
        script(
            &install(root, group, &[group]),
            "echo 'hub unreachable' >&2\nexit 10",
        );
    }
    for args in [&["state", "get", "prs"][..], &["build", "watch"]] {
        let o = cli(root).args(args).output().unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(10), "{err}");
        assert!(err.contains("hub unreachable"), "{err}");
    }
}

#[tokio::test]
async fn operator_health_counts_retained_jetstream_events() {
    use std::sync::Arc;

    use hgl_ai_kit::testing::layout::{LaidOut, Layout};
    use hgl_ai_kit::{Draft, Hub, UtcClock};

    let layout = Layout::built().unwrap();
    let live = LaidOut::start(&layout, &["builder.test", "operator"]).await;
    let writer = live
        .connect("builder.test", Arc::new(UtcClock))
        .await
        .unwrap();
    for kind in [
        "evt.builder.progress",
        "evt.builder.built",
        "evt.builder.progress",
    ] {
        writer.publish(Draft::new(kind, json!({}))).await.unwrap();
    }
    let root = tempfile::tempdir().unwrap();
    let credential = root.path().join("operator.cred");
    fs::write(&credential, live.credential("operator").render()).unwrap();
    let settings = root.path().join("operator.toml");
    fs::write(
        &settings,
        toml::to_string(&json!({
            "hub": {"url": live.url(), "credential": credential}
        }))
        .unwrap(),
    )
    .unwrap();

    let output = cli(root.path())
        .env("HGL_AI_HOST_FILE", &settings)
        .env_remove("HGL_AI_NOTE_ENDPOINT")
        .env_remove("HGL_AI_RELAY")
        .args(["health", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["checks"][1]["level"], "ok", "{report}");
    let minutes = report["events_per_minute"].as_array().unwrap();
    assert_eq!(minutes.len(), 10);
    for (kind, expected) in [("evt.builder.progress", 2), ("evt.builder.built", 1)] {
        let count: u64 = minutes
            .iter()
            .filter_map(|minute| minute["counts"][kind].as_u64())
            .sum();
        assert_eq!(count, expected);
    }

    let output = cli(root.path())
        .env("HGL_AI_HOST_FILE", settings)
        .env_remove("HGL_AI_NOTE_ENDPOINT")
        .env("HGL_AI_RELAY", "127.0.0.1:9")
        .args(["health", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["checks"].as_array().unwrap().len(), 1);
    assert!(report.get("events_per_minute").is_none());
}
