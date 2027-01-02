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
            .env("JOB_PROBE", std::env::current_exe().unwrap())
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

/// The step waits for an event that nobody sets, so only its time limit can end it. The limit
/// leaves room for the start of PowerShell, which the file of the script proves.
#[test]
fn a_step_that_never_ends_reaches_its_time_limit_and_frees_the_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let source = dir.path().join("source");
    crate::revision::revisions(&source);
    let head = crate::revision::commit(
        &source,
        r#"
repo = "tiny"
[[step]]
name = "hang"
time = "20s"
run.windows = '''
Set-Content started yes
$null = [Threading.ManualResetEvent]::new($false).WaitOne()
'''
[[step]]
name = "after"
time = "18446744073709551615s"
run.windows = "exit 0"
"#,
    );
    let fetched = root.join("jobs").join(SECOND);
    let fetched_src = fetched.join("src");
    for (mode, tree, cwd, request) in [
        (
            "--prepared",
            &source,
            &source,
            json!({"cmd":"run","id":FIRST,"step":"hang"}),
        ),
        (
            "--fetch",
            &fetched,
            &fetched_src,
            json!({"cmd":"run","id":SECOND,"head":head}),
        ),
    ] {
        let mut service = Service::spawn(&root, &source, "hang", mode);
        assert_eq!(service.read()["status"], "active");
        let id = request["id"].clone();
        service.ask(request, "running");
        let result = service.ask(json!({"cmd":"wait","id":id}), "fail");
        assert!(result["code"].is_null(), "{result}");
        assert!(
            cwd.join("started").is_file(),
            "{mode}: the script never ran"
        );
        assert!(Checkout::try_open(tree).unwrap().is_some(), "{mode}");
        if mode == "--prepared" {
            // The same tree takes the next step, whose limit is past any clock.
            service.ask(json!({"cmd":"run","id":THIRD,"step":"after"}), "running");
            service.ask(json!({"cmd":"wait","id":THIRD}), "pass");
        } else {
            let steps = result["steps"].as_array().unwrap();
            assert_eq!(steps.len(), 1, "{result}");
            assert_eq!(steps[0]["status"], "fail", "{result}");
            assert_eq!(steps[0]["reason"], "reached its 20s time limit", "{result}");
            let log = root.join("results").join(SECOND).join("step-0.log");
            let log = fs::read_to_string(log).unwrap();
            assert!(
                log.contains("step hang reached its 20s time limit"),
                "{log}"
            );
        }
        service.ask(json!({"cmd":"handover"}), "handover");
        service.exit(true);
    }
}

// Re-enter this test binary as a PowerShell child. A distinct exit code
// proves that the harness actually ran the probe, even if a filter changes.
#[test]
fn step_job_memory_limit() {
    use windows_sys::Win32::System::JobObjects::{
        JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        QueryInformationJobObject,
    };
    if std::env::var_os("JOB_PROBE").is_some() {
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // SAFETY: NULL selects our immediate job. The buffer has the
        // information class's size and stays live through the query.
        let ok = unsafe {
            QueryInformationJobObject(
                ptr::null_mut(),
                JobObjectExtendedLimitInformation,
                ptr::from_mut(&mut info).cast(),
                size_of_val(&info) as u32,
                ptr::null_mut(),
            )
        };
        assert_ne!(ok, 0, "{}", io::Error::last_os_error());
        let required = JOB_OBJECT_LIMIT_JOB_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        assert_eq!(info.BasicLimitInformation.LimitFlags & required, required);
        assert_eq!(info.JobMemoryLimit, 3 << 30);
        std::process::exit(43);
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let source = dir.path().join("source");
    crate::revision::revisions(&source);
    let head = crate::revision::commit(
        &source,
        r#"
repo = "tiny"
[[step]]
name = "probe"
memcap_gb = 3
run.windows = "& $env:JOB_PROBE --exact windows::prepared::step_job_memory_limit"
"#,
    );
    let status = Command::new(env!("CARGO_BIN_EXE_hgl-ai-builder"))
        .arg("build-one")
        .arg(&source)
        .arg("probe")
        .env("JOB_PROBE", std::env::current_exe().unwrap())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(43));
    acquired(std::thread::spawn({
        let source = source.clone();
        move || drop(Checkout::open(&source).unwrap())
    }));
    for (mode, request) in [
        ("--prepared", json!({"cmd":"run","id":FIRST,"step":"probe"})),
        ("--fetch", json!({"cmd":"run","id":SECOND,"head":head})),
    ] {
        let mut service = Service::spawn(&root, &source, "limits", mode);
        assert_eq!(service.read()["status"], "active");
        let id = request["id"].clone();
        service.ask(request, "running");
        let result = service.ask(json!({"cmd":"wait","id":id}), "fail");
        assert_eq!(result["code"], 43, "{result}");
        service.ask(json!({"cmd":"handover"}), "handover");
        service.exit(true);
    }
}

#[test]
fn native_hub_owner_serves_the_published_pack_and_individual_step_log_on_replay() {
    use hgl_ai_builder::{windows::prepared::hub::Native, windows_hub::Backend};
    use std::{io::Read, sync::Arc};
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    crate::revision::revisions(&source);
    let unit = source.join("units/sample");
    fs::create_dir_all(&unit).unwrap();
    fs::write(unit.join("source"), "v1").unwrap();
    crate::revision::git(&source, &["add", "units"]);
    let version =
        crate::revision::commit(&source, "repo='demo'\n[[step]]\nname='old'\nrun='exit 0'\n");
    let head = crate::revision::commit(
        &source,
        r#"
repo = "demo"
unit = "sample"
[[step]]
name = "prepare"
env = { CACHE = "$HGL_AI_BUILD_DIR/cache" }
run.windows = '''
if ($env:CACHE -ne ($env:HGL_AI_BUILD_DIR + '/cache')) { exit 9 }
Write-Output 'first output'
'''
[[step]]
name = "pack"
run.windows = '''
New-Item -ItemType Directory tests | Out-Null
Set-Content -Encoding ASCII tests/one.ps1 "Write-Output 'ok'"
@'
repo = "demo"
unit = "sample"
[[step]]
name = "example"
run.windows = "& ./tests/one.ps1"
'@ | Set-Content -Encoding ASCII tests.toml
Write-Output 'pack output'
'''
artifacts = ["./tests.toml", "./tests/*.ps1"]
"#,
    );
    let root = Arc::new(BuilderRoot::open(&dir.path().join("builder")).unwrap());
    let backend = Native::new(
        env!("CARGO_BIN_EXE_hgl-ai-builder").into(),
        root,
        source.as_os_str(),
    )
    .unwrap();
    let result = backend.build(FIRST, &head, "demo", "sample").unwrap();
    assert_eq!(result["status"], "pass", "{result}");
    assert_eq!(
        backend.build(FIRST, &head, "demo", "sample").unwrap(),
        result
    );
    assert_eq!(result["version"], version);
    let row = json!({"id":FIRST,"repo":"demo","unit":"sample","head":head,"version":version,
        "recipe_rev":result["recipe"]["rev"],"steps":result["steps"]});
    let read = |path| {
        let mut text = String::new();
        backend
            .read(&row, path)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        text
    };
    assert!(read("artifacts/pack/tests.toml").contains("one.ps1"));
    assert!(read("artifacts/pack/tests/one.ps1").contains("Write-Output"));
    let log = read(result["steps"][1]["log"].as_str().unwrap());
    assert!(
        log.contains("pack output") && !log.contains("first output"),
        "{log}"
    );
    assert!(backend.read(&row, "artifacts/../result.json").is_err());
    let mut other = row.clone();
    other["head"] = version.into();
    assert!(backend.read(&other, "artifacts/pack/tests.toml").is_err());
    let wrong = backend.build(SECOND, &head, "other", "sample").unwrap();
    assert_eq!(wrong["status"], "not-run");
    assert_eq!(wrong["steps"], json!([]));
    assert!(wrong["reason"].as_str().unwrap().contains("another unit"));
    let partial = crate::revision::commit(
        &source,
        r#"
repo = "demo"
unit = "sample"
[[step]]
name = "early"
run.windows = "Write-Output 'visible password=&quot;REVIEW_ONLY_SAMPLE WIDER_MARKER&quot; after'"
[[step]]
name = "unstaged"
needs = ["sdk:example", "step:early"]
run.windows = "exit 1"
"#,
    );
    let ended = backend.build(THIRD, &partial, "demo", "sample").unwrap();
    assert_eq!(ended["status"], "not-run", "{ended}");
    assert!(
        ended["reason"]
            .as_str()
            .unwrap()
            .contains("unstaged dependency")
    );
    let mut pending = row;
    pending["id"] = THIRD.into();
    pending["head"] = partial.into();
    pending["steps"] = ended["steps"].clone();
    pending["recipe_rev"] = ended["recipe"]["rev"].clone();
    let mut early = String::new();
    backend
        .read(&pending, "step-0.log")
        .unwrap()
        .read_to_string(&mut early)
        .unwrap();
    assert!(
        early.contains("visible") && !early.contains("WIDER_MARKER"),
        "{early}"
    );
}

struct Idle;

#[async_trait::async_trait]
impl hgl_ai_kit::Unit for Idle {}

/// Return once the running service has rules with this `alive_every` in force. Its sign of
/// life tells so, and all timing rules of a document come into force together.
async fn rules_in_force(
    signs: &mut hgl_ai_kit::Revisions,
    clock: &hgl_ai_kit::ScriptedClock,
    alive_every: u64,
) {
    use futures::StreamExt;
    loop {
        clock.advance(chrono::Duration::minutes(10));
        let sign = signs.next().await.unwrap().unwrap();
        if sign.value["every_s"] == alive_every {
            return;
        }
    }
}

/// The wait that each job drain of `output`'s processes was given, and how many of them
/// read a host file with a bad setting: the kit warns at each such read.
fn drains(output: &std::process::Output) -> (Vec<String>, usize) {
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{output:?}");
    let waits = log
        .lines()
        .filter_map(|line| line.split_once("job drain looks again after "))
        .map(|(_, wait)| wait.trim().to_owned())
        .collect();
    let local = log
        .matches("using the default wait for the end of a job")
        .count();
    (waits, local)
}

/// Run `command` with this `job_look_again` in the host file, and the log of drains.
/// Each owner and supervisor holds stderr, so its end is the end of the last of them.
fn log_drains(command: &mut Command, dir: &Path, local: &str) -> Child {
    let host_file = dir.join("host.toml");
    let settings = format!("[builder]\n[kit]\njob_look_again = {local:?}\n");
    fs::write(&host_file, settings).unwrap();
    command
        .env(hgl_ai_kit::settings::HOST_FILE_ENV, host_file)
        .env(
            hgl_ai_kit::log::HGL_AI_LOG,
            "hgl_ai_builder=debug,hgl_ai_kit=warn",
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Out of bounds: whoever reads it takes the default of 1s, and the kit warns.
const BAD: &str = "0s";

/// A source with one commit of `demo/sample`, whose one step passes.
fn sample(source: &Path) -> String {
    crate::revision::revisions(source);
    let unit = source.join("units/sample");
    fs::create_dir_all(&unit).unwrap();
    fs::write(unit.join("source"), "v1").unwrap();
    crate::revision::git(source, &["add", "units"]);
    crate::revision::commit(
        source,
        "repo = 'demo'\nunit = 'sample'\n[[step]]\nname = 'one'\nrun.windows = 'exit 0'\n",
    )
}

#[test]
fn both_jobs_of_a_hub_build_drain_with_the_interval_in_force_in_the_service() {
    let dir = tempfile::tempdir().unwrap();
    // The owners inherit stderr from the service, here a process of this test binary.
    let mut service = Command::new(std::env::current_exe().unwrap());
    service
        .args(["--exact", "windows::prepared::hub_builds_under_live_rules"])
        .args(["--ignored", "--nocapture"])
        .env("DRAIN_FIXTURE", dir.path());
    let output = log_drains(&mut service, dir.path(), BAD)
        .wait_with_output()
        .unwrap();
    let (waits, local) = drains(&output);
    // The fetch and the step of the first build, then those of the second.
    assert_eq!(waits, ["5s", "5s", "7s", "7s"], "{output:?}");
    // `Job::finish` in place of the passed interval would read the host file.
    assert_eq!(local, 0, "{output:?}");
}

#[tokio::test]
#[ignore = "the service process of the test of hub builds"]
async fn hub_builds_under_live_rules() {
    use hgl_ai_builder::{windows::prepared::hub::Native, windows_hub::Backend};
    use hgl_ai_kit::{Clock, Hub, hub::memory::MemoryHub};
    use std::sync::Arc;
    const RULES: &str = "doc.rules.rules";
    // Nothing to do where all ignored tests are asked for.
    let Some(dir) = std::env::var_os("DRAIN_FIXTURE") else {
        return;
    };
    let dir = Path::new(&dir);
    let source = dir.join("source");
    let head = sample(&source);
    let (memory, clock) = MemoryHub::scripted();
    let rules = memory.connect("rules");
    let worker = Arc::new(memory.connect("builder"));
    let running = hgl_ai_kit::Service::new("builder", "test", worker.clone())
        .boot(clock.now(), Some("test-a"))
        .start(Idle)
        .await
        .unwrap();
    let mut signs = worker.doc_watch("doc.builder.alive.test-a").await.unwrap();
    let backend = Native::new(
        env!("CARGO_BIN_EXE_hgl-ai-builder").into(),
        Arc::new(BuilderRoot::open(&dir.join("builder")).unwrap()),
        source.as_os_str(),
    )
    .unwrap();
    let mut revision = None;
    for (id, alive_every, seconds) in [(FIRST, 20, 5), (SECOND, 40, 7)] {
        let value = json!({"kit": {
            "alive_every": {"test-a": alive_every},
            "job_look_again": {"test-a": seconds},
        }});
        revision = Some(match revision {
            None => rules.doc_create(RULES, value).await.unwrap(),
            Some(last) => rules.doc_update(RULES, value, last).await.unwrap(),
        });
        rules_in_force(&mut signs, &clock, alive_every).await;
        let result = backend.build(id, &head, "demo", "sample").unwrap();
        assert_eq!(result["status"], "pass", "{result}");
    }
    running.stop().await.unwrap();
}

#[test]
fn local_builds_drain_with_the_interval_of_the_host_file() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let head = sample(&source);
    let root = dir.path().join("builder");
    let builder = || Command::new(env!("CARGO_BIN_EXE_hgl-ai-builder"));
    // The fetch and the step each read the file.
    for (id, setting, wait, reads) in [(FIRST, "2s", "2s", 0), (SECOND, BAD, "1s", 2)] {
        let mut fetch = builder();
        fetch
            .args(["builder", "serve", "--fetch"])
            .args([&root, &source]);
        let mut fetch = log_drains(&mut fetch, dir.path(), setting);
        // The end of the input lets the service end once its owner has.
        let run = json!({"cmd":"run","id":id,"head":head});
        writeln!(fetch.stdin.take().unwrap(), "{run}").unwrap();
        let output = fetch.wait_with_output().unwrap();
        let (waits, local) = drains(&output);
        assert_eq!(waits, [wait, wait], "{output:?}");
        assert_eq!(local, reads, "{output:?}");
    }
    // The supervisor of build-one has the kit read the file as it drains.
    for (setting, reads) in [("2s", 0), (BAD, 1)] {
        let mut one = builder();
        one.arg("build-one").arg(&source).arg("one");
        let one = log_drains(&mut one, dir.path(), setting);
        let output = one.wait_with_output().unwrap();
        assert_eq!(drains(&output).1, reads, "{output:?}");
    }
}

#[test]
fn an_owner_refuses_a_drain_interval_out_of_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("builder");
    let refused = Command::new(env!("CARGO_BIN_EXE_hgl-ai-builder"))
        .arg("__fetch-owner")
        .arg(&root)
        .arg(dir.path())
        .args([FIRST, &"a".repeat(40), "demo", "sample", "1", "61"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let told = String::from_utf8_lossy(&refused.stderr);
    assert!(told.contains("job drain interval"), "{told}");
    assert!(!root.exists());
}
