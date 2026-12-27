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
        let mut child = Command::new(env!("CARGO_BIN_EXE_hgl-ai-builder"))
            .args(["builder", "serve", "--prepared"])
            .arg(root)
            .arg(tree)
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
