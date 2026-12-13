use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::{Driven, Meta, Options, Trigger, drive_at_width};
use crate::exec::{
    Cancel, Checkout, Executor, HostError, Out, Prep, Probe, StepRun, StepSpec, Workspace,
};
use crate::recipe::Recipe;
use hgl_ai_proto::build::{BuildStatus, Platform, StepStatus, Summary};

pub(super) struct Script<F>(pub(super) F);
impl<F: Fn(&StepSpec, &Path, &Cancel) -> StepRun + Send + Sync> Executor for Script<F> {
    fn platform(&self) -> Platform {
        Platform::Linux
    }
    fn kind(&self) -> &'static str {
        "fake"
    }
    fn sdk_names(&self) -> Vec<String> {
        Vec::new()
    }
    fn sdk(&self, _: &str) -> Option<String> {
        None
    }
    fn has_tool(&self, _: &str) -> Result<bool, HostError> {
        Ok(true)
    }
    fn tool_blocked(&self, tool: &str, _: &Path, _: &Cancel) -> Option<String> {
        if tool == "stopped-while-probing" {
            // Scheduling runs on the test's thread: the stop lands during the probe.
            STOP_IN_PROBE.take().expect("armed by the test").cancel();
        }
        matches!(tool, "sandboxed" | "stopped-while-probing").then(|| "denied here".into())
    }
    fn prepare(&self, _: &Checkout) -> Result<Workspace, Prep> {
        unreachable!()
    }
    fn run_step(&self, _: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun {
        if step.name.ends_with("@verify") {
            assert!(step.script.contains(&"c".repeat(40)));
            assert!(step.script.contains("read-tree"));
            return pass();
        }
        (self.0)(step, log, cancel)
    }
    fn collect(
        &self,
        _: &Workspace,
        _: &str,
        _: &[String],
        _: &[(String, String)],
        _: crate::exec::ArtifactTarget<'_>,
        _: &Cancel,
    ) -> Vec<PathBuf> {
        Vec::new()
    }
    fn git(&self, _: &str, args: &[&str]) -> Result<Out, HostError> {
        let answer = |code: i32, stdout: String| {
            Ok(Out {
                ok: code == 0,
                code: Some(code),
                stdout,
                stderr: String::new(),
            })
        };
        if args.first() == Some(&"show") {
            return answer(0, format!("{} {}\n", "a".repeat(40), "c".repeat(40)));
        }
        // A pull request comparison (BUILD-15): HEAD descends from the base and differs.
        if args.contains(&"rev-parse") {
            return answer(0, format!("{}\n", "b".repeat(40)));
        }
        if args.contains(&"merge-base") {
            return answer(0, String::new());
        }
        if args.contains(&"--quiet") {
            return answer(1, String::new());
        }
        if args.contains(&"--name-only") {
            let list = if args.last() == Some(&"--") {
                CHANGED_ALL
            } else {
                CHANGED
            };
            return answer(0, list.replace(' ', "\0") + "\0");
        }
        Ok(Out::default())
    }
    fn cleanup(&self, _: &Workspace) -> Result<(), HostError> {
        Ok(())
    }
    fn clean_all(&self, _: &BTreeSet<String>) -> Result<(), HostError> {
        Ok(())
    }
    fn cargo_cache_slots(&self) -> Result<Vec<String>, HostError> {
        Ok(Vec::new())
    }
    fn cargo_cache_path(&self, slot: &str) -> String {
        slot.to_string()
    }
    fn cargo_cache_size(&self, _: &str) -> Result<u64, HostError> {
        Ok(0)
    }
    fn remove_cargo_cache(&self, _: &str) -> Result<(), HostError> {
        Ok(())
    }
    fn probe(&self, _: &[String]) -> Result<Probe, HostError> {
        unreachable!()
    }
    fn shell(&self, _: &Workspace, _: &[(String, String)]) -> std::io::Result<i32> {
        unreachable!()
    }
}

// Each gate has one waiter. The watchdog only bounds a broken test; ordering
// comes entirely from messages, progress callbacks and the executor's stop hook.
struct Gate {
    tx: std::sync::mpsc::Sender<()>,
    rx: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl Gate {
    fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Self {
            tx,
            rx: std::sync::Mutex::new(rx),
        }
    }

    fn open(&self) {
        self.tx.send(()).unwrap();
    }

    fn wait(&self) {
        self.rx
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("scripted step was never released");
    }
}

struct Build {
    tmp: tempfile::TempDir,
    recipe: Recipe,
    opts: Options,
}

impl Build {
    fn new(steps: &[(&str, &[&str])]) -> Self {
        let mut text = "repo = 'fixture'\n".to_owned();
        for (name, needs) in steps {
            text.push_str(&format!(
                "[[step]]\nname = '{name}'\nrun = '{name}'\nneeds = {needs:?}\n"
            ));
        }
        Self::from_recipe(Recipe::parse(&text).unwrap())
    }

    fn from_recipe(recipe: Recipe) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let opts = Options {
            log_dir: tmp.path().join("logs"),
            ..Default::default()
        };
        Self { tmp, recipe, opts }
    }

    fn run<const WIDTH: usize>(
        &self,
        exec: &impl Executor,
        cancel: &Cancel,
        mut progress: impl FnMut(&Summary),
    ) -> Driven {
        let path = self.tmp.path().display().to_string();
        let ws = Workspace {
            src: path.clone(),
            build: path.clone(),
            tmp: path,
            job: None,
            clone: None,
            base_sha: None,
            slot: false,
        };
        drive_at_width::<WIDTH>(
            exec,
            &ws,
            &self.recipe,
            &Meta {
                head: self.opts.gate.then(|| "a".repeat(40)),
                ..Default::default()
            },
            &self.opts,
            cancel,
            &mut progress,
        )
    }
}

#[test]
fn another_checkout_cannot_publish_a_pass() {
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| -> StepRun {
        panic!("a step ran on another commit")
    });
    let ws = Workspace {
        src: String::new(),
        build: String::new(),
        tmp: String::new(),
        job: None,
        clone: None,
        base_sha: None,
        slot: false,
    };
    let meta = Meta {
        builder_job: true,
        head: Some("b".repeat(40)),
        ..Default::default()
    };
    let recipe = Recipe::parse("repo='demo'\n[[step]]\nname='check'\nrun='true'\n").unwrap();
    let s = super::drive(
        &exec,
        &ws,
        &recipe,
        &meta,
        &Options::default(),
        &Cancel::default(),
        &mut |_| {},
    )
    .summary;
    assert_eq!(s.status, BuildStatus::NotRun);
    assert!(s.reason.unwrap().contains("verify the prepared checkout"));
    assert!(s.tree.is_none());
}

/// The paths the scripted comparison reports as changed.
const CHANGED: &str = "crates/a/src/lib.rs crates/b/tests/it.rs";
/// Every changed path, filter or none.
const CHANGED_ALL: &str = "crates/a/src/lib.rs crates/b/tests/it.rs rust-toolchain.toml";

/// hgl-ai#1698: an iteration build gives a matched step that asks its changed paths, and
/// marks it narrowed; a gate build of the same comparison never does, so its result can
/// be a verdict. Neither gives them to a step that does not ask, nor to a step chosen for
/// another reason.
#[test]
fn only_an_iteration_build_gives_a_step_its_changed_paths() {
    let recipe = Recipe::parse(
        r#"
repo = 'fixture'
[[step]]
name = 'prep'
run = 'prep'
paths = ['docs/**']
[[step]]
name = 'test'
run = 'test'
paths = ['crates/**']
needs = ['step:prep']
env = { HGL_AI_TEST_SELECT = 'changed-paths', HGL_AI_CHANGED_PATHS = 'forged', HGL_AI_CHANGED_ALL = 'forged' }
[[step]]
name = 'other'
run = 'other'
paths = ['crates/**']
"#,
    )
    .unwrap();
    let seen = std::sync::Mutex::new(Vec::new());
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        let given: Vec<_> = step
            .env
            .iter()
            .filter(|(k, _)| {
                k == crate::selection::CHANGED_ENV || k == crate::selection::CHANGED_ALL_ENV
            })
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        seen.lock().unwrap().push((step.name.clone(), given));
        pass()
    });
    for gate in [false, true] {
        seen.lock().unwrap().clear();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().display().to_string();
        let ws = Workspace {
            src: path.clone(),
            build: path.clone(),
            tmp: path,
            job: None,
            clone: None,
            base_sha: Some("a".repeat(40)),
            slot: false,
        };
        let opts = Options {
            trigger: Trigger::PullRequest {
                base: Some("a".repeat(40)),
                full: false,
            },
            gate,
            log_dir: tmp.path().join("logs"),
            ..Default::default()
        };
        let s = drive_at_width::<1>(
            &exec,
            &ws,
            &recipe,
            &Meta::default(),
            &opts,
            &Cancel::default(),
            &mut |_| {},
        )
        .summary;
        assert_eq!(s.status, BuildStatus::Pass, "gate {gate}");
        let mut seen = seen.lock().unwrap().clone();
        seen.sort();
        // Every step sets both, empty without an offer, so a value the executor would
        // inherit from the builder's own environment never reaches it (r23).
        let empty = || {
            vec![
                "HGL_AI_CHANGED_PATHS=".to_owned(),
                "HGL_AI_CHANGED_ALL=".to_owned(),
            ]
        };
        let test = if gate {
            empty()
        } else {
            vec![
                format!("HGL_AI_CHANGED_PATHS={CHANGED}"),
                format!("HGL_AI_CHANGED_ALL={CHANGED_ALL}"),
            ]
        };
        assert_eq!(
            seen,
            [
                ("other".to_owned(), empty()),
                ("prep".to_owned(), empty()),
                ("test".to_owned(), test),
            ],
            "gate {gate}"
        );
        let counts: Vec<_> = s.steps.iter().map(|st| st.changed_paths).collect();
        let want = if gate { None } else { Some(2) };
        assert_eq!(counts, [None, want, None], "gate {gate}");
        assert_eq!(s.narrowed(), !gate);
        assert!(!s.ran_full());
    }
}

fn pass() -> StepRun {
    StepRun {
        exit: Some(0),
        ..Default::default()
    }
}

fn statuses(s: &Summary) -> Vec<StepStatus> {
    s.steps.iter().map(|step| step.status).collect()
}

#[test]
fn gate_retries_before_fail_fast_and_keeps_both_logs() {
    use hgl_ai_proto::build::{VerdictValue, VerdictWord};
    use std::sync::atomic::{AtomicUsize, Ordering};
    for keep_going in [false, true] {
        for second in [0, 2] {
            let mut build = Build::new(&[("unit", &[]), ("next", &["unit"])]);
            build.opts.gate = true;
            build.opts.keep_going = keep_going;
            let calls = AtomicUsize::new(0);
            let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
                let exit = match (calls.fetch_add(1, Ordering::SeqCst), step.name.as_str()) {
                    (0, "unit") => 1,
                    (1, "unit") => second,
                    (2, "next") if second == 0 => 0,
                    _ => panic!("unexpected dispatch"),
                };
                let line = if exit == 0 {
                    "ok".into()
                } else {
                    format!("error: {exit}")
                };
                std::fs::write(log, line).unwrap();
                StepRun {
                    exit: Some(exit),
                    ..Default::default()
                }
            });
            let mut s = build
                .run::<2>(&exec, &Cancel::default(), |s| {
                    if second == 0 {
                        assert!(!statuses(s).contains(&StepStatus::Fail));
                    }
                })
                .summary;
            let pass = second == 0;
            assert_eq!(calls.load(Ordering::SeqCst), if pass { 3 } else { 2 });
            assert_eq!(
                s.steps[1].status,
                if pass {
                    StepStatus::Pass
                } else {
                    StepStatus::Skipped
                }
            );
            let unit = &s.steps[0];
            assert_eq!(unit.flaky, pass);
            assert_eq!(unit.exit, Some(second));
            let first = unit.first_attempt.as_ref().unwrap();
            assert_eq!((first.exit, first.errors), (Some(1), 1));
            assert_eq!(s.errors_total, u64::from(!pass));
            let read = |name| crate::log::read(&build.opts.log_dir, &s, Some(name), None).unwrap();
            assert_eq!(read("unit@first"), b"error: 1");
            assert_eq!(
                read("unit"),
                if pass { "ok" } else { "error: 2" }.as_bytes()
            );
            let label = if pass { "flaky" } else { "retried" };
            assert!(crate::summary::render(&s).contains(label));
            s.head = Some("a".repeat(40));
            s.base_sha = Some("b".repeat(40));
            s.id = "20261201-123456-aaaaaa".into();
            s.host = "builder".into();
            let v = VerdictValue::parse(&VerdictValue::of(&s).unwrap().render()).unwrap();
            assert_eq!(
                v.word,
                if pass {
                    VerdictWord::Pass
                } else {
                    VerdictWord::Fail
                }
            );
            assert!(v.reason.unwrap().contains(&format!("{label}: unit")));
        }
    }
}

#[test]
fn replay_matching_tree_platform_and_step_outcomes() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // hgl-ai#2068, 2026-12-13 through 17:08 UTC. Each failure had a pass
    // on the same tree and platform. One failure hit its cap.
    let mut recovered = 0;
    for (name, exit, limit, count) in [
        ("bridge-live-integration", 101, None, 1),
        ("build-jobs-integration", 101, None, 5),
        ("build-signal-integration", 101, None, 1),
        ("build_cli", 101, None, 4),
        ("bus-integration", 101, None, 2),
        ("clippy", 101, None, 1),
        ("controller-delivery-integration", 101, None, 1),
        ("gh-gate-integration", 101, None, 2),
        ("gh-live-integration", 101, None, 6),
        ("hgl-ai-cli-integration", 101, None, 8),
        ("install-hub-integration", 101, None, 4),
        ("precheck-worker-integration", 101, None, 2),
        ("roles-fixtures-integration", 143, Some("time"), 1),
        ("structure", 1, None, 1),
        ("test", 1, None, 1),
        ("test-workspace", 101, None, 1),
        ("timer-loops", 1, None, 1),
    ] {
        for _ in 0..count {
            let build = Build::new(&[(name, &[])]);
            let calls = AtomicUsize::new(0);
            let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| {
                match calls.fetch_add(1, Ordering::SeqCst) {
                    0 => StepRun {
                        exit: Some(exit),
                        limit,
                        ..Default::default()
                    },
                    1 if limit.is_none() => pass(),
                    _ => panic!("unexpected retry of {name}"),
                }
            });
            let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
            assert_eq!(s.steps[0].flaky, limit.is_none());
            if s.status == BuildStatus::Pass {
                recovered += 1;
            }
        }
    }
    assert_eq!(recovered, 41);
}

#[test]
fn passes_limits_stops_and_cancellation_do_not_retry() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for (result, stop) in [
        (pass(), false),
        (
            StepRun {
                limit: Some("memory"),
                ..Default::default()
            },
            false,
        ),
        (
            StepRun {
                limit: Some("time"),
                ..Default::default()
            },
            false,
        ),
        (
            StepRun {
                stopped: true,
                ..Default::default()
            },
            false,
        ),
        (
            StepRun {
                exit: Some(1),
                ..Default::default()
            },
            true,
        ),
    ] {
        let build = Build::new(&[("unit", &[])]);
        let calls = AtomicUsize::new(0);
        let cancel = Cancel::default();
        let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| {
            calls.fetch_add(1, Ordering::SeqCst);
            if stop {
                cancel.cancel();
            }
            result.clone()
        });
        let s = build.run::<1>(&exec, &cancel, |_| {}).summary;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(s.steps[0].first_attempt.is_none());
        assert!(!s.steps[0].flaky);
    }
}

#[test]
fn only_the_retry_excludes_parallel_checkout_writers() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut build = Build::new(&[("unit", &[])]);
    build.opts.gate = true;
    let (running, release) = (Gate::new(), Gate::new());
    let first = AtomicBool::new(true);
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| {
        running.open();
        release.wait();
        if first.swap(false, Ordering::SeqCst) {
            StepRun {
                exit: Some(1),
                ..Default::default()
            }
        } else {
            pass()
        }
    });
    let cancel = Cancel::default();
    let ctx = super::step::StepContext {
        exec: &exec,
        ws: &Workspace {
            src: "src".into(),
            build: "build".into(),
            tmp: "scratch".into(),
            job: None,
            clone: None,
            base_sha: None,
            slot: false,
        },
        tree: Some("c".repeat(40)),
        checkout: Default::default(),
        build_stop: &cancel,
        recipe: &build.recipe,
        opts: &build.opts,
        build_env: vec![],
        mirrors: Default::default(),
        changed: Default::default(),
        cargo_root: "cargo".into(),
        scratch_root: "scratch".into(),
    };
    let step = &build.recipe.steps[0];
    let spec = ctx.prepare(0, step).unwrap();
    let st = hgl_ai_proto::build::StepSummary::new("unit", StepStatus::Running);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| ctx.execute(step, spec, st, &Cancel::default()));
        running.wait();
        let shared = ctx.checkout.try_read().is_ok();
        let guarded = ctx.checkout.try_write().is_err();
        release.open();
        running.wait();
        let exclusive = ctx.checkout.try_read().is_err();
        release.open();
        assert!(worker.join().unwrap().summary.flaky);
        assert!(shared && guarded && exclusive);
    });
}

#[test]
fn build_stop_before_forwarding_prevents_retry_launch() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut build = Build::new(&[("unit", &[])]);
    build.opts.gate = true;
    let first = AtomicBool::new(true);
    let (setup, decided) = (Gate::new(), Gate::new());
    let release = Arc::new(Gate::new());
    let external = Cancel::default();
    // Registered before the scheduler's forwarding hook. The worker tries
    // to launch while the build has stopped but the child hasn't heard yet.
    let _block = external.hook({
        let tx = decided.tx.clone();
        let release = release.clone();
        move || {
            tx.send(()).unwrap();
            release.wait();
        }
    });
    let exec = Script(|_: &StepSpec, log: &Path, cancel: &Cancel| {
        if first.swap(false, Ordering::SeqCst) {
            std::fs::write(log, "original failure").unwrap();
            return StepRun {
                exit: Some(1),
                ..Default::default()
            };
        }
        std::fs::write(log, "").unwrap();
        setup.open();
        decided.wait();
        let child = cancel.launch(|| Ok::<_, ()>(((), || {}))).unwrap();
        release.open();
        assert!(child.is_none());
        StepRun {
            stopped: true,
            ..Default::default()
        }
    });
    std::thread::scope(|scope| {
        scope.spawn(|| {
            setup.wait();
            external.cancel();
        });
        let s = build.run::<1>(&exec, &external, |_| {}).summary;
        assert_eq!(s.steps[0].status, StepStatus::Stopped);
        assert!(s.steps[0].first_attempt.is_none());
        assert!(!crate::summary::render(&s).contains("retried"));
        assert_eq!(
            std::fs::read(build.opts.log_dir.join("unit.log")).unwrap(),
            b"original failure"
        );
    });
}

#[test]
fn dependency_dispatch_and_log_ranges_survive_reversed_completion() {
    use StepStatus::{Pass, Running};
    let build = Build::new(&[
        ("first", &[]),
        ("after-first", &["first"]),
        ("fast", &[]),
        ("after-fast", &["fast"]),
    ]);
    let release = Gate::new();
    let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
        if step.name == "first" {
            release.wait();
        }
        std::fs::write(log, format!("{}\nerror: shared\n", step.name)).unwrap();
        pass()
    });
    let mut released = false;
    let s = build
        .run::<2>(&exec, &Cancel::default(), |s| {
            if statuses(s) == [Running, Pass, Pass] {
                assert_eq!(
                    s.steps
                        .iter()
                        .map(|st| st.name.as_str())
                        .collect::<Vec<_>>(),
                    ["first", "fast", "after-fast"]
                );
                assert_eq!(s.errors[0].step, "fast");
                assert_eq!(s.total_steps, Some(4));
                release.open();
                released = true;
            }
        })
        .summary;
    assert!(released);
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(
        s.steps
            .iter()
            .map(|st| st.name.as_str())
            .collect::<Vec<_>>(),
        ["first", "after-first", "fast", "after-fast"]
    );
    assert_eq!(statuses(&s), [Pass; 4]);
    assert_eq!(
        (s.errors_total, s.errors[0].count, s.errors[0].step.as_str()),
        (1, 4, "first")
    );
    for step in &s.steps {
        let bytes = std::fs::read(step.log.as_ref().unwrap()).unwrap();
        assert_eq!(bytes.len() as u64, step.log_bytes);
        assert_eq!(bytes, format!("{}\nerror: shared\n", step.name).as_bytes());
    }
    let diag = &s.errors[0];
    let first = std::fs::read(s.steps[0].log.as_ref().unwrap()).unwrap();
    assert_eq!(
        &first[diag.start as usize..diag.end as usize],
        b"error: shared"
    );
}

#[test]
fn fail_fast_joins_interrupted_siblings_and_keeps_genuine_completions() {
    use StepStatus::{Fail, Pass, Skipped, Stopped};
    let build = Build::new(&[
        ("busy", &[]),
        ("finished", &[]),
        ("failure", &[]),
        ("pending", &[]),
    ]);
    let busy = Gate::new();
    let finished = Gate::new();
    let external = Cancel::default();
    let reaped = std::sync::atomic::AtomicBool::new(false);
    let first = std::sync::atomic::AtomicBool::new(true);
    let exec = Script(|step: &StepSpec, _: &Path, cancel: &Cancel| {
        match step.name.as_str() {
            "failure" => {
                if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    busy.wait();
                    finished.wait();
                }
                StepRun {
                    exit: Some(1),
                    ..Default::default()
                }
            }
            "busy" | "finished" => {
                // Both reports arrive after fail-fast: the executor identifies
                // which process was interrupted and which had already exited.
                let stop = Gate::new();
                let tx = stop.tx.clone();
                let _hook = cancel.hook(move || tx.send(()).unwrap());
                if step.name == "busy" {
                    busy.open();
                } else {
                    finished.open();
                }
                stop.wait();
                if step.name == "finished" {
                    return pass();
                }
                reaped.store(true, std::sync::atomic::Ordering::SeqCst);
                StepRun {
                    stopped: true,
                    ..Default::default()
                }
            }
            other => panic!("dispatched {other} after failure"),
        }
    });
    let result = build.run::<3>(&exec, &external, |_| {});
    assert!(!result.unreachable);
    assert!(!external.is_cancelled());
    assert!(reaped.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(result.summary.status, BuildStatus::Fail);
    assert_eq!(statuses(&result.summary), [Stopped, Pass, Fail, Skipped]);
    assert_eq!(
        result.summary.steps[3].reason.as_deref(),
        Some("failure did not pass")
    );
}

#[test]
fn missing_need_interrupts_sibling_even_before_its_hook_registers() {
    let build = Build::new(&[
        ("busy", &[]),
        ("missing", &["sdk:absent"]),
        ("pending", &[]),
    ]);
    let exec = Script(|step: &StepSpec, _: &Path, cancel: &Cancel| {
        assert_eq!(step.name, "busy");
        let stop = Gate::new();
        let tx = stop.tx.clone();
        let _hook = cancel.hook(move || tx.send(()).unwrap());
        stop.wait();
        StepRun {
            stopped: true,
            ..Default::default()
        }
    });
    let result = build.run::<2>(&exec, &Cancel::default(), |_| {});
    assert_eq!(result.summary.status, BuildStatus::NotRun);
    assert_eq!(
        statuses(&result.summary),
        [StepStatus::Stopped, StepStatus::NotRun, StepStatus::Skipped]
    );
    assert_eq!(
        result.summary.steps[2].reason.as_deref(),
        Some("missing did not run")
    );
}

thread_local! {
    static STOP_IN_PROBE: std::cell::Cell<Option<Cancel>> = const { std::cell::Cell::new(None) };
}

/// hgl-ai#1842: a stop during a probe stops the build; the step is not reported unusable.
#[test]
fn a_stop_during_a_tool_probe_stops_its_step() {
    let build = Build::new(&[("image", &["tool:stopped-while-probing"]), ("other", &[])]);
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| panic!("no step starts"));
    let cancel = Cancel::default();
    STOP_IN_PROBE.set(Some(cancel.clone()));
    let result = build.run::<1>(&exec, &cancel, |_| {}).summary;
    assert_eq!(result.status, BuildStatus::Stopped);
    assert_eq!(
        statuses(&result),
        [StepStatus::Stopped, StepStatus::Stopped]
    );
}

/// hgl-ai#1842: a tool that cannot run here leaves its step not run; without
/// `keep_going` the other steps still run, and its dependents are skipped.
#[test]
fn a_blocked_tool_leaves_its_step_not_run_and_the_rest_run() {
    let build = Build::new(&[
        ("image", &["tool:sandboxed"]),
        ("dependent", &["image"]),
        ("other", &[]),
    ]);
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        assert_eq!(step.name, "other");
        pass()
    });
    let result = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(result.status, BuildStatus::NotRun);
    assert_eq!(
        statuses(&result),
        [StepStatus::NotRun, StepStatus::Skipped, StepStatus::Pass]
    );
    assert_eq!(
        result.steps[0].reason.as_deref(),
        Some("needs tool:sandboxed: denied here")
    );
    assert!(result.steps[0].log.is_none());
}

#[test]
fn keep_going_skips_failed_dependencies_but_explicit_steps_can_omit_them() {
    let mut build = Build::new(&[
        ("bad", &[]),
        ("dependent", &["bad"]),
        ("transitive", &["dependent"]),
        ("independent", &[]),
    ]);
    build.opts.keep_going = true;
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        if step.name == "bad" {
            StepRun {
                exit: Some(2),
                ..Default::default()
            }
        } else {
            pass()
        }
    });
    let full = build.run::<2>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(
        statuses(&full),
        [
            StepStatus::Fail,
            StepStatus::Skipped,
            StepStatus::Skipped,
            StepStatus::Pass
        ]
    );
    assert_eq!(
        full.steps[2].reason.as_deref(),
        Some("needs step dependent, which did not pass")
    );
    build.opts.only = Some(vec!["transitive".into()]);
    let partial = build.run::<2>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(partial.total_steps, Some(1));
    assert_eq!(statuses(&partial), [StepStatus::Pass]);
}

#[test]
fn shutdown_and_remote_loss_drain_workers_and_preserve_the_retry_signal() {
    for remote_drop in [true, false] {
        let external = Cancel::default();
        let build = Build::new(&[("busy", &[]), ("stop", &[]), ("pending", &[])]);
        let ready = Gate::new();
        let exec = Script(
            |step: &StepSpec, _: &Path, cancel: &Cancel| match step.name.as_str() {
                "busy" => {
                    let stop = Gate::new();
                    let tx = stop.tx.clone();
                    let _hook = cancel.hook(move || tx.send(()).unwrap());
                    ready.open();
                    stop.wait();
                    StepRun {
                        stopped: true,
                        ..Default::default()
                    }
                }
                "stop" => {
                    ready.wait();
                    if !remote_drop {
                        external.cancel();
                    }
                    StepRun {
                        stopped: true,
                        unreachable: remote_drop,
                        ..Default::default()
                    }
                }
                name => panic!("unexpected dispatch: {name}"),
            },
        );
        let result = build.run::<2>(&exec, &external, |_| {});
        assert_eq!(result.unreachable, remote_drop);
        assert_eq!(external.is_cancelled(), !remote_drop);
        if remote_drop {
            assert_eq!(statuses(&result.summary), [StepStatus::Stopped; 2]);
        } else {
            assert_eq!(result.summary.status, BuildStatus::Stopped);
            assert_eq!(statuses(&result.summary), [StepStatus::Stopped; 3]);
        }
    }
}

fn pooled_build(
    host: &std::sync::Arc<super::admission::Host>,
    steps: &[(&str, u64, Option<&str>)],
) -> Build {
    let mut b = Build::new(
        &steps
            .iter()
            .map(|&(name, _, _)| (name, &[][..]))
            .collect::<Vec<_>>(),
    );
    for (s, &(_, cap, group)) in b.recipe.steps.iter_mut().zip(steps) {
        s.memcap_gb = Some(cap);
        s.cargo_group = group.map(str::to_owned);
    }
    b.opts.admission = Some(host.build("fixture", 1));
    b
}

#[test]
fn ready_steps_backfill_within_share_and_keep_cargo_groups_exclusive() {
    use super::admission::Host;
    let host = Host::new(16 << 30, 32, 2, [("fixture".into(), 1)].into(), true);
    let mut build = pooled_build(
        &host,
        &[
            ("first", 4, None),
            ("same", 1, Some("default")),
            ("large", 9, Some("compile")),
            ("small", 4, Some("lint")),
        ],
    );
    build.opts.cargo = Some(crate::exec::CargoPaths::BuilderLease("slot".into()));
    build.recipe.env.extend([
        ("CMAKE_BUILD_PARALLEL_LEVEL".into(), "2".into()),
        ("CARGO_BUILD_JOBS".into(), "90".into()),
        ("RUST_TEST_THREADS".into(), "2".into()),
        ("TMPDIR".into(), "wrong".into()),
        ("CARGO_TARGET_DIR".into(), "wrong".into()),
    ]);
    let release = Gate::new();
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        let get = |k: &str| {
            step.env
                .iter()
                .rev()
                .find(|(key, _)| key == k)
                .unwrap()
                .1
                .as_str()
        };
        let (index, group) = match step.name.as_str() {
            "first" => {
                release.wait();
                (0, "")
            }
            "same" => (1, ""),
            "large" => (2, "/groups/compile"),
            "small" => (3, "/groups/lint"),
            _ => unreachable!(),
        };
        assert!(get("TMPDIR").ends_with(&format!("/s{index}")));
        assert_eq!(get("CARGO_TARGET_DIR"), format!("slot{group}/target"));
        assert_eq!(
            get("CARGO_BUILD_BUILD_DIR"),
            format!("slot{group}/intermediates")
        );
        assert_eq!(get("CARGO_BUILD_JOBS"), "4");
        assert_eq!(get("RUST_TEST_THREADS"), "2");
        assert_eq!(get("CMAKE_BUILD_PARALLEL_LEVEL"), "2");
        pass()
    });
    let mut backfilled = false;
    let summary = build
        .run::<1>(&exec, &Cancel::default(), |s| {
            if !backfilled
                && s.steps
                    .iter()
                    .any(|st| st.name == "small" && st.status == StepStatus::Pass)
            {
                assert_eq!(
                    s.steps
                        .iter()
                        .map(|st| st.name.as_str())
                        .collect::<Vec<_>>(),
                    ["first", "small"]
                );
                release.open();
                backfilled = true;
            }
            if s.steps
                .iter()
                .any(|st| st.name == "large" && st.status == StepStatus::Running)
            {
                assert_eq!(
                    s.steps
                        .iter()
                        .filter(|st| st.status == StepStatus::Running)
                        .count(),
                    1
                );
            }
        })
        .summary;
    assert!(backfilled);
    assert_eq!(statuses(&summary), [StepStatus::Pass; 4]);
}

#[test]
fn audited_linux_recipe_fits_two_builds_of_four_independent_steps() {
    use super::admission::Host;
    let host = Host::new(128 << 30, 32, 2, [("hgl-ai".into(), 7)].into(), true);
    let recipe = Recipe::parse(include_str!("../../../../recipes/hgl-ai.toml")).unwrap();
    let names = ["test", "clippy", "web", "fmt"];
    let steps = &recipe.steps[..names.len()];
    assert!(steps.iter().map(|s| s.name.as_str()).eq(names));
    assert_eq!(
        steps.iter().map(|s| s.memcap_bytes()).sum::<u64>(),
        64 << 30
    );
    let groups: BTreeSet<_> = steps.iter().map(|s| s.cargo_group.as_deref()).collect();
    assert_eq!(groups.len(), names.len());

    // Neither build releases a worker until both own their full share.
    let together = std::sync::Barrier::new(8);
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        together.wait();
        for var in ["CARGO_BUILD_JOBS", "RUST_TEST_THREADS"] {
            assert!(step.env.iter().any(|(k, v)| k == var && v == "4"));
        }
        pass()
    });
    let run = || {
        let mut build = Build::from_recipe(recipe.clone());
        build.opts.only = Some(names.map(String::from).to_vec());
        build.opts.admission = Some(host.build("hgl-ai", 7));
        let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
        assert_eq!(statuses(&summary), [StepStatus::Pass; 4]);
    };
    std::thread::scope(|scope| {
        scope.spawn(run);
        run();
    });
}

#[test]
fn queued_cancellation_and_reap_return_the_whole_cap() {
    use super::admission::Host;
    let host = Host::new(64 << 30, 32, 2, [("fixture".into(), 1)].into(), true);
    let build = pooled_build(&host, &[("oversize", 40, None)]);
    let (started, stopping, reap) = (Gate::new(), Gate::new(), Gate::new());
    let cancel = Cancel::default();
    let queued_cancel = Cancel::default();
    let busy = Script(|_: &StepSpec, _: &Path, cancel: &Cancel| {
        let tx = stopping.tx.clone();
        let _hook = cancel.hook(move || tx.send(()).unwrap());
        started.open();
        reap.wait();
        StepRun {
            stopped: true,
            ..Default::default()
        }
    });
    std::thread::scope(|scope| {
        let first = scope.spawn(|| build.run::<1>(&busy, &cancel, |_| {}));
        started.wait();
        let queued = scope.spawn(|| {
            let never = Script(|_: &StepSpec, _: &Path, _: &Cancel| panic!("queued step ran"));
            build.run::<1>(&never, &queued_cancel, |_| {})
        });
        host.wait_for_queued();
        queued_cancel.cancel();
        assert_eq!(
            statuses(&queued.join().unwrap().summary),
            [StepStatus::Stopped]
        );
        cancel.cancel();
        stopping.wait();
        let next = scope.spawn(|| {
            let success = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
            build.run::<1>(&success, &Cancel::default(), |_| {})
        });
        host.wait_for_queued(); // cancellation alone did not return the running permit
        reap.open();
        assert_eq!(
            statuses(&first.join().unwrap().summary),
            [StepStatus::Stopped]
        );
        assert_eq!(statuses(&next.join().unwrap().summary), [StepStatus::Pass]);
    });
}

#[test]
fn unfundable_step_names_requested_and_maximum_caps() {
    let host = super::admission::Host::new(16 << 30, 16, 2, Default::default(), false);
    let mut build = pooled_build(&host, &[("large", 17, None), ("small", 1, None)]);
    build.opts.keep_going = true;
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        assert_eq!(step.name, "small");
        pass()
    });
    let result = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(statuses(&result), [StepStatus::NotRun, StepStatus::Pass]);
    let why = result.steps[0].reason.as_deref().unwrap();
    for gb in [16u64, 17] {
        assert!(why.contains(&(gb << 30).to_string()));
    }
    assert!(result.steps[0].log.is_none());
}
