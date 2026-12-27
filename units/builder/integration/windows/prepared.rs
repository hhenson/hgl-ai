//! Two installed services share the same builder root through handover.
use super::*;
use serde_json::{Value, json};
use std::{
    io::{BufRead, Write},
    path::Path,
    process::{Child, ChildStdout},
};

const FIRST: &str = "20261227-110000-123456";
const SECOND: &str = "20261227-110001-123456";
const THIRD: &str = "20261227-110002-123456";

struct Service(Child, Option<io::BufReader<ChildStdout>>);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Service {
    fn launch(root: &Path, tree: &Path, prefix: &str) -> Self {
        Self::spawn(root, tree, prefix, "--prepared")
    }

    fn spawn(root: &Path, tree: &Path, prefix: &str, mode: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hgl-ai-builder"))
            .args(["builder", "serve", mode])
            .arg(root)
            .arg(tree)
            .env("GIT_DIR", tree.join(".git"))
            .env("EVENTS", prefix)
            .env("PID_FILE", tree.join("pids"))
            .env(
                "DESCENDANT",
                hgl_ai_builder::powershell::encode_ps(DESCENDANT),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let reader = io::BufReader::new(child.stdout.take().unwrap());
        Service(child, Some(reader))
    }

    fn start(root: &Path, tree: &Path, prefix: &str) -> Self {
        let mut service = Self::launch(root, tree, prefix);
        let state = service.read();
        if state["status"] == "standby" {
            assert_eq!(service.read()["status"], "active");
        } else {
            assert_eq!(state["status"], "active");
        }
        service
    }

    fn read(&mut self) -> Value {
        let mut input = self.1.take().unwrap();
        let reader = std::thread::spawn(move || {
            let mut line = String::new();
            input.read_line(&mut line).unwrap();
            (input, line)
        });
        wait_for_first(&[&reader], "service reply");
        let (input, line) = reader.join().unwrap();
        self.1 = Some(input);
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{line:?}: {e}"))
    }

    fn ask(&mut self, request: Value, status: &str) -> Value {
        writeln!(self.0.stdin.as_mut().unwrap(), "{request}").unwrap();
        let reply = self.read();
        assert_eq!(reply["status"], status, "{request} -> {reply}");
        if let Some(id) = request.get("id")
            && status != "refused"
        {
            assert_eq!(&reply["id"], id);
        }
        reply
    }

    fn exit(mut self, success: bool) {
        wait_for_first(&[&self.0], "service exit");
        assert_eq!(self.0.wait().unwrap().success(), success);
    }
}

fn exercise(crash: bool) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("builder root");
    let first = dir.path().join("first tree");
    let second = dir.path().join("second tree");
    for path in [&first, &second] {
        fs::create_dir(path).unwrap();
        fs::write(
            path.join("recipe.toml"),
            format!(
                "{RECIPE}\n{}",
                r#"
[[step]]
name = "ok"
run.windows = "Write-Output 'not a service reply'"
[[step]]
name = "bad"
run.windows = "exit 37"
"#
            ),
        )
        .unwrap();
    }
    let prefix = format!(r"Local\prepared-{}-{crash}", std::process::id());
    let ready = Event::new(&prefix, "ready");
    let _finish = Event::new(&prefix, "finish");
    let _rescue = Event::new(&prefix, "rescue");
    let mut old = Service::start(&root, &first, &prefix);
    old.ask(json!({"cmd":"run","id":FIRST,"step":"hold"}), "running");
    wait_for_first(&[&ready.0, &old.0], "running step and descendant");
    let pids = fs::read_to_string(first.join("pids")).unwrap();
    let (step, child) = pids.split_once(' ').unwrap();
    let step = live_process(step);
    let child = live_process(child);
    let settled = || {
        assert_ne!(exit_code(&child), STILL_ACTIVE as u32);
        assert_ne!(exit_code(&step), STILL_ACTIVE as u32);
        assert!(Checkout::try_open(&first).unwrap().is_some());
    };
    let other = json!({"cmd":"run","id":SECOND,"step":"ok"});
    if crash {
        old.0.kill().unwrap();
        old.exit(false);
        let mut next = Service::start(&root, &first, &prefix);
        next.ask(json!({"cmd":"wait","id":FIRST}), "stopped");
        settled();
        next.ask(other, "running");
        next.ask(json!({"cmd":"wait","id":SECOND}), "pass");
        next.ask(json!({"cmd":"handover"}), "handover");
        next.exit(true);
    } else {
        old.ask(json!({"cmd":"drain"}), "draining");
        old.ask(other.clone(), "refused");
        old.ask(json!({"cmd":"status","id":FIRST}), "running");
        old.ask(json!({"cmd":"resume"}), "active");
        old.ask(other.clone(), "refused"); // Same checkout.
        let mut next = Service::launch(&root, &second, &prefix);
        assert_eq!(next.read()["status"], "standby");
        old.ask(json!({"cmd":"handover"}), "handover");
        assert_eq!(next.read()["status"], "active");
        next.ask(json!({"cmd":"run","id":FIRST,"step":"ok"}), "refused");
        next.ask(other, "running");
        let done = next.ask(json!({"cmd":"wait","id":SECOND}), "pass");
        assert_eq!(done["code"], 0);
        assert_eq!(exit_code(&child), STILL_ACTIVE as u32);
        next.ask(json!({"cmd":"status","id":FIRST}), "running");
        next.ask(json!({"cmd":"cancel","id":FIRST}), "stopped");
        settled();
        old.exit(true);
        next.ask(json!({"cmd":"handover"}), "handover");
        next.exit(true);
    }
    let mut again = Service::start(&root, &first, &prefix);
    again.ask(json!({"cmd":"status","id":FIRST}), "stopped");
    again.ask(json!({"cmd":"cancel","id":SECOND}), "pass");
    again.ask(json!({"cmd":"run","id":SECOND,"step":"ok"}), "refused");
    again.ask(json!({"cmd":"run","id":"../bad","step":"ok"}), "refused");
    again.ask(json!({"cmd":"run","id":THIRD,"step":"bad"}), "running");
    let failed = again.ask(json!({"cmd":"wait","id":THIRD}), "fail");
    assert_eq!(failed["code"], 37);
    again.ask(json!({"cmd":"handover"}), "handover");
    again.exit(true);
}

#[test]
fn handover_keeps_work_live_and_routes_cancellation_to_the_owner() {
    exercise(false);
}

#[test]
fn restart_after_service_death_waits_for_cleanup_before_reuse() {
    exercise(true);
}

#[test]
fn fetch_publishes_the_requested_commit_log_artifact_and_failures() {
    use crate::revision::{ABSENT, revisions};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("builder root");
    let source = dir.path().join("git source");
    let (good, bad) = revisions(&source);
    let mut service = Service::spawn(&root, &source, "fetch", "--fetch");
    assert_eq!(service.read()["status"], "active");
    service.ask(json!({"cmd":"run","id":FIRST,"head":"HEAD"}), "refused");
    service.ask(json!({"cmd":"run","id":FIRST,"step":"prepare"}), "refused");
    service.ask(
        json!({"cmd":"run","id":FIRST,"head":good,"source":"other"}),
        "refused",
    );
    let mut settled = Vec::new();
    for (id, head, expected) in [
        (FIRST, good.as_str(), "pass"),
        (SECOND, bad.as_str(), "fail"),
        (THIRD, ABSENT, "not-run"),
    ] {
        service.ask(json!({"cmd":"run","id":id,"head":head}), "running");
        let reply = service.ask(json!({"cmd":"wait","id":id}), expected);
        assert_eq!(reply["head"], head);
        assert_eq!(reply["verified"], head != ABSENT);
        let result = root.join("results").join(id);
        assert_eq!(reply["result"], format!("results/{id}/result.json"));
        let manifest: Value =
            serde_json::from_slice(&fs::read(result.join("result.json")).unwrap()).unwrap();
        assert_eq!(manifest["status"], expected);
        assert_eq!(manifest["head"], head);
        assert_eq!(manifest["id"], id);
        let log = fs::read_to_string(result.join("build.log")).unwrap();
        if id == FIRST {
            assert_eq!(reply["code"], 0);
            assert!(
                log.contains("prepared requested revision") && log.contains("collected"),
                "{log}"
            );
            let item = "artifacts/collect/commit.txt";
            assert_eq!(manifest["artifacts"], json!([item]));
            assert_eq!(fs::read_to_string(result.join(item)).unwrap(), good);
        } else if id == SECOND {
            assert_eq!(reply["code"], 37);
            assert_eq!(reply["step"], "broken");
            assert!(log.contains("failed at the new tip"), "{log}");
            assert_eq!(manifest["artifacts"], json!([]));
        } else {
            assert!(reply["code"].is_null());
            assert!(log.contains("revision unavailable"), "{log}");
            assert!(!log.contains("failed at the new tip"));
            assert_eq!(manifest["artifacts"], json!([]));
        }
        settled.push((id, expected, reply));
    }
    service.ask(json!({"cmd":"handover"}), "handover");
    service.exit(true);
    let mut restarted = Service::spawn(&root, &source, "fetch", "--fetch");
    assert_eq!(restarted.read()["status"], "active");
    for (id, expected, reply) in settled {
        assert_eq!(
            restarted.ask(json!({"cmd":"status","id":id}), expected),
            reply
        );
    }
    restarted.ask(json!({"cmd":"run","id":FIRST,"head":bad}), "refused");
    restarted.ask(json!({"cmd":"handover"}), "handover");
    restarted.exit(true);
}

#[test]
fn fetch_cancellation_across_handover_and_reparse_artifact_refusal() {
    use crate::revision::{commit, revisions};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let source = dir.path().join("source");
    revisions(&source);
    let hold = commit(&source, RECIPE);
    let link = commit(
        &source,
        r#"
repo = "tiny"
[[step]]
name = "redirect"
run.windows = '''
$ErrorActionPreference = 'Stop'
New-Item -ItemType Junction -Path alias -Target $env:HGL_AI_BUILD_DIR | Out-Null
Set-Content "$env:HGL_AI_BUILD_DIR\secret.txt" "not an artifact"
'''
artifacts = ["alias/secret.txt"]
"#,
    );
    let prefix = format!(r"Local\fetch-{}", std::process::id());
    let ready = Event::new(&prefix, "ready");
    let _finish = Event::new(&prefix, "finish");
    let _rescue = Event::new(&prefix, "rescue");
    let mut old = Service::spawn(&root, &source, &prefix, "--fetch");
    assert_eq!(old.read()["status"], "active");
    old.ask(json!({"cmd":"run","id":FIRST,"head":hold}), "running");
    wait_for_first(&[&ready.0, &old.0], "fetched step to start");
    let storage = BuilderRoot::open(&root).unwrap();
    assert!(storage.try_build(FIRST).unwrap().is_none());
    let result = root.join("results").join(FIRST);
    assert!(!result.exists());
    old.ask(json!({"cmd":"handover"}), "handover");
    let mut next = Service::spawn(&root, &source, &prefix, "--fetch");
    assert_eq!(next.read()["status"], "active");
    next.ask(json!({"cmd":"status","id":FIRST}), "running");
    next.ask(json!({"cmd":"run","id":FIRST,"head":link}), "refused");
    let stopped = next.ask(json!({"cmd":"cancel","id":FIRST}), "stopped");
    assert_eq!(stopped["head"], hold);
    assert!(result.join("result.json").is_file());
    assert!(result.join("build.log").is_file());
    old.exit(true);

    next.ask(json!({"cmd":"run","id":SECOND,"head":link}), "running");
    let refused = next.ask(json!({"cmd":"wait","id":SECOND}), "fail");
    assert!(
        refused["code"].is_null(),
        "expected a successful script and rejected artifact: {refused}"
    );
    assert_eq!(refused["artifacts"], json!([]));
    let output = root.join("results").join(SECOND);
    assert!(!output.join("artifacts/redirect/secret.txt").exists());
    assert!(
        fs::read_to_string(output.join("build.log"))
            .unwrap()
            .contains("artifact collection failed")
    );
    next.ask(json!({"cmd":"handover"}), "handover");
    next.exit(true);
}
