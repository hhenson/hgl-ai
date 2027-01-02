use std::collections::BTreeSet;
use std::path::Path;

use super::{Driven, Meta, Options, Trigger, drive_at_width};
use crate::build::{BuildStatus, Platform, StepStatus, Summary};
use crate::exec::{Cancel, Executor, HostError, StepRun, StepSpec, Workspace};
use crate::recipe::Recipe;

mod after_failure;
mod budget;
mod commands;
mod failed;
mod repeats;
mod scope;

pub(super) struct Script<F>(pub(super) F);
impl<F: Fn(&StepSpec, &Path, &Cancel) -> StepRun + Send + Sync> Executor for Script<F> {
    fn prepare_step_dirs(&self, ws: &Workspace, indices: &[usize]) -> Result<String, HostError> {
        for index in indices {
            std::fs::create_dir_all(Path::new(&ws.tmp).join(format!("s{index}")))
                .map_err(|e| HostError::Failed(e.to_string()))?;
        }
        Ok(ws.tmp.clone())
    }
    fn platform(&self) -> Platform {
        Platform::Linux
    }
    fn kind(&self) -> &'static str {
        "fake"
    }
    fn sdk_names(&self) -> Vec<String> {
        Vec::new()
    }
    fn sdk(&self, name: &str) -> Option<String> {
        matches!(name, "hgraph-sdks" | "hgraph-deps").then(|| name.to_owned())
    }
    fn has_tool(&self, _: &str) -> Result<bool, HostError> {
        Ok(true)
    }
    fn tool_blocked(
        &self,
        tool: &str,
        _: &[(String, String)],
        _: &Path,
        _: &Cancel,
    ) -> Option<String> {
        if tool == "stopped-while-probing" {
            // Scheduling runs on the test's thread: the stop lands during the probe.
            STOP_IN_PROBE.take().expect("armed by the test").cancel();
        }
        matches!(tool, "sandboxed" | "stopped-while-probing").then(|| "denied here".into())
    }
    fn check_command(&self, script: &str) -> Result<(), String> {
        match script {
            "unstartable" => Err("`unstartable` is not accepted".into()),
            _ => Ok(()),
        }
    }
    fn run_step(&self, _: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun {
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
    ) -> crate::exec::Collected {
        Default::default()
    }
}

// Each gate has one waiter. Ordering comes from messages, progress callbacks
// and the executor's stop hook.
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
            .recv()
            .expect("scripted step was never released");
    }

    fn wait_guarded(&self) {
        self.rx
            .lock()
            .unwrap()
            // test-sleeps: exception: bounds a deadlock if a sibling never dispatches
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("scripted sibling never signalled");
    }
}

/// Wait until `cancel` fires after signaling `ready`, then report a stopped step.
fn wait_until_stopped(ready: &Gate, cancel: &Cancel) -> StepRun {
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
fn repeated_logs_share_one_suite_budget_and_contiguous_offsets() {
    let mut build = Build::from_recipe(
        Recipe::parse("repo='fixture'\n[[step]]\nname='suite'\nrun='suite'\nparser='cargo'")
            .unwrap(),
    );
    build.opts.times = 3;
    let writes = [
        b"test a ... ok\n".as_slice(),
        b"test b ... FAILED\n",
        b"test c ... ok\n",
    ];
    let count = std::sync::atomic::AtomicUsize::new(0);
    let exec = Script(|spec: &StepSpec, log: &Path, _: &Cancel| {
        let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let used = writes[..n].iter().map(|w| w.len() as u64).sum::<u64>();
        assert_eq!(spec.log_budget, crate::exec::launch::PIPED_LOG_BYTES - used);
        std::fs::write(log, writes[n]).unwrap();
        pass()
    });
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    let joined = std::fs::read(build.opts.log_dir.join("suite.log")).unwrap();
    assert_eq!(joined, writes.concat());
    assert_eq!(s.steps[0].log_bytes, joined.len() as u64);
    let failure = &s.tests.failures[0];
    assert_eq!(
        &joined[failure.start as usize..failure.end as usize].trim_ascii(),
        &writes[1].trim_ascii()
    );
}

#[test]
fn missing_parser_input_cannot_clear_a_failure_or_pass_a_repetition() {
    for times in [1, 2] {
        let mut build = Build::from_recipe(
            Recipe::parse("repo='fixture'\n[[step]]\nname='suite'\nrun='suite'\nparser='cargo'")
                .unwrap(),
        );
        build.opts.times = times;
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let exec = Script(|_: &StepSpec, log: &Path, _: &Cancel| {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                let line = if times == 1 {
                    "test a ... FAILED\n"
                } else {
                    "test a ... ok\n"
                };
                std::fs::write(log, line).unwrap();
                pass()
            } else {
                // The process printed a failure, but the suite budget was spent.
                std::fs::write(log, []).unwrap();
                StepRun {
                    output_incomplete: true,
                    ..pass()
                }
            }
        });
        let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
        assert_eq!(calls.into_inner(), 2);
        assert_eq!(s.status, BuildStatus::NotRun);
        assert!(!s.steps[0].flaky);
        assert_eq!(s.steps[0].first_attempt.is_some(), times == 1);
    }
}

#[test]
fn unpinned_progress_carries_the_invocation_timeout() {
    let mut build = Build::new(&[("test", &[])]);
    build.recipe.steps[0].time = Some("2h".into());
    let exec = Script(|spec: &StepSpec, _: &Path, _: &Cancel| {
        assert_eq!(spec.time.as_secs(), 7200);
        pass()
    });
    let mut observed = false;
    build.run::<1>(&exec, &Cancel::default(), |s| {
        if statuses(s) == [StepStatus::Running] {
            assert_eq!(s.recipe_rev, None);
            assert_eq!(s.steps[0].time_limit_secs, Some(7200));
            observed = true;
        }
    });
    assert!(observed);
}

fn pass() -> StepRun {
    StepRun {
        exit: Some(0),
        ..Default::default()
    }
}

/// The result, and the steps that were started.
fn run<const WIDTH: usize>(build: &Build, cancel: &Cancel) -> (Summary, Vec<String>) {
    let ran = std::sync::Mutex::new(Vec::new());
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        ran.lock().unwrap().push(step.name.clone());
        pass()
    });
    let s = build.run::<WIDTH>(&exec, cancel, |_| {}).summary;
    (s, ran.into_inner().unwrap())
}

fn statuses(s: &Summary) -> Vec<StepStatus> {
    s.steps.iter().map(|step| step.status).collect()
}

#[test]
fn supervision_loss_after_log_rotation_keeps_both_attempts_measurements() {
    use std::time::Duration;
    let build = Build::new(&[("suite", &[])]);
    let exec = Script(|_: &StepSpec, log: &Path, _: &Cancel| {
        let retry = log.with_file_name("suite@first.log").exists();
        std::fs::write(log, if retry { "retry" } else { "failed" }).unwrap();
        StepRun {
            exit: (!retry).then_some(1),
            unreachable: retry,
            wall: Duration::from_millis(if retry { 23 } else { 15 }),
            cpu: Some(Duration::from_millis(if retry { 8 } else { 12 })),
            peak: Some(if retry { 78 } else { 45 }),
            cap: Some(1024),
            ..Default::default()
        }
    });
    let done = build.run::<1>(&exec, &Cancel::default(), |_| {});
    assert!(done.unreachable);
    let row = &done.summary.steps[0];
    assert_eq!(row.status, StepStatus::Stopped);
    assert_eq!(row.first_attempt.as_ref().unwrap().wall_ms, 15);
    assert_eq!(row.wall_ms, 38);
    assert_eq!(row.cpu_ms, Some(20));
    assert_eq!(row.peak_bytes, Some(78));
    assert_eq!(row.cap_bytes, Some(1024));
    assert_eq!(row.log_bytes, 5);
}

#[test]
fn retry_republishes_the_running_step_with_one_attempt_budget() {
    fn check<const WIDTH: usize>() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut build = Build::new(&[("test", &[])]);
        build.recipe.steps[0].time = Some("60s".into());
        let first = AtomicBool::new(true);
        let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| {
            if first.swap(false, Ordering::SeqCst) {
                StepRun {
                    exit: Some(1),
                    wall: std::time::Duration::from_secs(50),
                    ..Default::default()
                }
            } else {
                pass()
            }
        });
        let mut progress = Vec::new();
        let done = build.run::<WIDTH>(&exec, &Cancel::default(), |s| {
            if statuses(s) == [StepStatus::Running] {
                progress.push((first.load(Ordering::SeqCst), s.steps[0].time_limit_secs));
            }
        });
        assert_eq!(progress, [(true, Some(60)), (false, Some(60))]);
        assert!(done.summary.steps[0].flaky);
    }
    check::<1>();
    check::<2>();
}

#[test]
fn packed_retry_keeps_the_first_failure_without_coverage() {
    use crate::driver::test_retry::{IDS, MODE};

    let first = concat!(
        "hgl-test-programs-plan [\"core:lists\",\"sdk:length\",\"sdk:other\"]\n",
        "hgl-test-program [\"core:lists\",false]\n",
        "hgl-test-program [\"sdk:length\",false]\n",
        "hgl-test-program [\"sdk:other\",true]\n",
        "hgl-test-programs-complete 3\n",
    );
    for (exit, limit, retry, expected) in [
        (
            0,
            None,
            concat!(
                "hgl-test-programs-plan [\"core:lists\",\"sdk:length\"]\n",
                "hgl-test-program [\"core:lists\",true]\n",
                "hgl-test-program [\"sdk:length\",true]\n",
                "hgl-test-programs-complete 2\n",
            ),
            StepStatus::Pass,
        ),
        (
            101,
            None,
            "hgl-test-program [\"core:lists\",false]\nhgl-test-programs-complete 1\n",
            StepStatus::Fail,
        ),
        (
            0,
            None,
            "hgl-test-programs-plan [\"sdk:other\"]\nhgl-test-program [\"sdk:other\",true]\nhgl-test-programs-complete 1\n",
            StepStatus::Fail,
        ),
        (143, Some("time"), "interrupted retry\n", StepStatus::Fail),
        (137, Some("memory"), "interrupted retry\n", StepStatus::Fail),
    ] {
        let mut build = Build::new(&[("suite", &[])]);
        build.recipe.steps[0].env.insert(MODE.into(), "1".into());
        let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
            let ids = step.env.iter().find(|(k, _)| k == IDS);
            let (text, exit, limit) = if log.with_file_name("suite@first.log").exists() {
                assert_eq!(
                    ids.map(|(_, v)| v.as_str()),
                    Some("[\"core:lists\",\"sdk:length\"]")
                );
                (retry, exit, limit)
            } else {
                assert!(ids.is_none());
                (first, 101, None)
            };
            std::fs::write(log, text).unwrap();
            StepRun {
                exit: Some(exit),
                limit,
                ..Default::default()
            }
        });
        let done = build.run::<1>(&exec, &Cancel::default(), |_| {});
        let row = &done.summary.steps[0];
        assert_eq!(row.status, expected);
        assert_eq!(row.flaky, expected == StepStatus::Pass);
        if (exit == 0 && expected == StepStatus::Fail) || limit.is_some() {
            assert_eq!(row.exit, Some(101));
            assert_eq!(row.limit.as_deref(), limit);
            let log = std::fs::read_to_string(build.opts.log_dir.join("suite.log")).unwrap();
            assert!(log.starts_with(first));
            assert!(!log.contains("interrupted retry"));
        } else {
            assert!(row.first_attempt.is_some());
        }
    }
}

#[test]
fn gate_retries_before_fail_fast_and_keeps_both_logs() {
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
            let s = build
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
        let mut starts = 0;
        let s = build
            .run::<1>(&exec, &cancel, |s| {
                if statuses(s) == [StepStatus::Running] {
                    starts += 1;
                }
            })
            .summary;
        assert_eq!(starts, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(s.steps[0].first_attempt.is_none());
        assert!(!s.steps[0].flaky);
    }
}

/// hgl-ai#3856: `exit` is what cap reports for a retry that it stopped, and nothing for one
/// that was stopped before its launch.
#[test]
fn a_stop_that_cuts_off_a_retry_leaves_the_first_failure() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for (exit, by_user, gate) in [
        (Some(143), false, false),
        (Some(143), false, true),
        (None, false, false),
        (Some(143), true, false),
        (None, true, false),
    ] {
        let mut build = Build::new(&[("unit", &[]), ("other", &[])]);
        build.opts.gate = gate;
        let external = Cancel::default();
        let (retried, calls) = (Gate::new(), AtomicUsize::new(0));
        let exec = Script(|step: &StepSpec, log: &Path, cancel: &Cancel| {
            let failed = StepRun {
                exit: Some(1),
                ..Default::default()
            };
            if step.name == "other" {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    retried.wait();
                }
                if by_user {
                    external.cancel();
                    return StepRun {
                        stopped: true,
                        ..Default::default()
                    };
                }
                std::fs::write(log, "error: other").unwrap();
                return failed;
            }
            if !log.with_file_name("unit@first.log").exists() {
                std::fs::write(log, "error: first").unwrap();
                return failed;
            }
            std::fs::write(log, "error: cut off").unwrap();
            let stop = Gate::new();
            let tx = stop.tx.clone();
            let _hook = cancel.hook(move || tx.send(()).unwrap());
            retried.open();
            stop.wait();
            StepRun {
                exit,
                stopped: true,
                ..Default::default()
            }
        });
        let s = build.run::<2>(&exec, &external, |_| {}).summary;
        let unit = &s.steps[0];
        let status = if by_user {
            StepStatus::Stopped
        } else {
            StepStatus::Fail
        };
        assert_eq!((unit.status, unit.exit), (status, Some(1)));
        assert_eq!(unit.reason.as_deref(), Some("the retry was stopped"));
        assert!(unit.first_attempt.is_none());
        let build_status = if by_user {
            BuildStatus::Stopped
        } else {
            BuildStatus::Fail
        };
        assert_eq!(s.status, build_status);
        assert_eq!(
            (s.errors[0].step.as_str(), s.errors[0].message.as_str()),
            ("unit", "first")
        );
        assert_eq!(s.errors_total, if by_user { 1 } else { 2 });
        let text = crate::summary::render(&s);
        let failed = if by_user { 0 } else { 2 };
        assert!(text.contains(&format!("{failed} failed")), "{text}");
        assert!(text.contains("  first  [unit.log 0-12]"), "{text}");
        assert!(!text.contains("cut off"), "{text}");
        // The ranges of the errors are of this log, and the stop reason follows them.
        let slice = crate::log::read(&build.opts.log_dir, &s, Some("unit"), Some("0-12")).unwrap();
        assert_eq!(slice, b"error: first");
        let log = crate::log::read(&build.opts.log_dir, &s, Some("unit"), None).unwrap();
        let expected = match exit {
            Some(code) => {
                format!("error: first\nhgl-ai tester: step stopped: cancelled (exit {code})\n")
            }
            None => "error: first\nhgl-ai tester: step stopped: cancelled\n".into(),
        };
        assert_eq!(log, expected.as_bytes());
    }
}

#[test]
fn retry_limit_before_launch_appends_reason_and_preserves_first_ranges() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let recipe = "repo = 'fixture'\n[[step]]\nname = 'unit'\nrun = 'true'\ntime = '5m'\n";
    let build = Build::from_recipe(Recipe::parse(recipe).unwrap());
    let first = AtomicBool::new(true);
    let exec = Script(|_: &StepSpec, log: &Path, _: &Cancel| {
        if first.swap(false, Ordering::SeqCst) {
            std::fs::write(log, "error: first").unwrap();
            return StepRun {
                exit: Some(1),
                ..Default::default()
            };
        }
        StepRun {
            limit: Some("time"),
            ..Default::default()
        }
    });
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(s.steps[0].limit.as_deref(), Some("time"));
    let slice = crate::log::read(&build.opts.log_dir, &s, Some("unit"), Some("0-12")).unwrap();
    assert_eq!(slice, b"error: first");
    let log = crate::log::read(&build.opts.log_dir, &s, Some("unit"), None).unwrap();
    assert_eq!(
        log,
        b"error: first\nhgl-ai tester: step stopped: reached its 5m time limit\n"
    );
    assert_eq!(s.steps[0].log_bytes, log.len() as u64);
}

struct VerifyScript<F, V> {
    platform: Platform,
    run: Script<F>,
    verify: V,
}

impl<F, V> Executor for VerifyScript<F, V>
where
    F: Fn(&StepSpec, &Path, &Cancel) -> StepRun + Send + Sync,
    V: Fn() -> bool + Send + Sync,
{
    fn platform(&self) -> Platform {
        self.platform
    }
    fn kind(&self) -> &'static str {
        self.run.kind()
    }
    fn sdk_names(&self) -> Vec<String> {
        self.run.sdk_names()
    }
    fn sdk(&self, name: &str) -> Option<String> {
        self.run.sdk(name)
    }
    fn has_tool(&self, tool: &str) -> Result<bool, HostError> {
        self.run.has_tool(tool)
    }
    fn run_step(&self, ws: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun {
        self.run.run_step(ws, step, log, cancel)
    }
    fn collect(
        &self,
        ws: &Workspace,
        cwd: &str,
        patterns: &[String],
        env: &[(String, String)],
        target: crate::exec::ArtifactTarget<'_>,
        cancel: &Cancel,
    ) -> crate::exec::Collected {
        self.run.collect(ws, cwd, patterns, env, target, cancel)
    }
    fn verify_retry(&self) -> bool {
        (self.verify)()
    }
}

#[test]
fn verify_retry_time_budget_exhaustion_records_time_limit_not_input_change() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Tracked inputs verified unchanged, but retry verification exhausted the time budget.
    let mut build = Build::new(&[("unit", &[])]);
    build.recipe.steps[0].time = Some("0s".into());
    let calls = AtomicUsize::new(0);
    let verified_calls = AtomicUsize::new(0);
    let exec = VerifyScript {
        platform: Platform::Linux,
        run: Script(|_: &StepSpec, log: &Path, _: &Cancel| {
            calls.fetch_add(1, Ordering::SeqCst);
            std::fs::write(log, "error: first").unwrap();
            StepRun {
                exit: Some(1),
                ..Default::default()
            }
        }),
        verify: || {
            verified_calls.fetch_add(1, Ordering::SeqCst);
            true
        },
    };
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(verified_calls.load(Ordering::SeqCst), 1);
    assert_eq!(s.steps[0].status, StepStatus::Fail);
    assert_eq!(s.steps[0].exit, Some(1));
    assert_eq!(s.steps[0].limit.as_deref(), Some("time"));
    assert_eq!(s.steps[0].reason, None);
    assert!(s.steps[0].first_attempt.is_none());
    assert!(!s.steps[0].flaky);
    let slice = crate::log::read(&build.opts.log_dir, &s, Some("unit"), Some("0-12")).unwrap();
    assert_eq!(slice, b"error: first");
    let log = crate::log::read(&build.opts.log_dir, &s, Some("unit"), None).unwrap();
    assert_eq!(
        log,
        b"error: first\nhgl-ai tester: step stopped: reached its 0s time limit\n"
    );
    assert_eq!(s.steps[0].log_bytes, log.len() as u64);

    // Fallback test-failure parsing still stays inside the first attempt's child bytes.
    let mut build = Build::new(&[("suite", &[])]);
    build.recipe.steps[0].time = Some("0s".into());
    let pytest = b"=== FAILURES ===\n___ test_x ___\nassert 1 == 2\n";
    let exec = VerifyScript {
        platform: Platform::Linux,
        run: Script(|_: &StepSpec, log: &Path, _: &Cancel| {
            std::fs::write(log, pytest).unwrap();
            StepRun {
                exit: Some(1),
                ..Default::default()
            }
        }),
        verify: || true,
    };
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(s.steps[0].limit.as_deref(), Some("time"));
    assert_eq!(s.steps[0].reason, None);
    assert_eq!(s.tests.failures.len(), 1);
    let f = &s.tests.failures[0];
    assert_eq!(f.name, "test_x");
    assert!(f.end <= pytest.len() as u64, "{f:?}");
    assert!(!f.message.contains("hgl-ai tester"), "{}", f.message);
    let log = std::fs::read_to_string(build.opts.log_dir.join("suite.log")).unwrap();
    assert!(log.ends_with("hgl-ai tester: step stopped: reached its 0s time limit\n"));

    // Changed/unverified inputs still report verification failure even with zero budget left.
    let mut build = Build::new(&[("unit", &[])]);
    build.recipe.steps[0].time = Some("0s".into());
    let calls = AtomicUsize::new(0);
    let exec = VerifyScript {
        platform: Platform::Linux,
        run: Script(|_: &StepSpec, log: &Path, _: &Cancel| {
            calls.fetch_add(1, Ordering::SeqCst);
            std::fs::write(log, "error: first").unwrap();
            StepRun {
                exit: Some(1),
                ..Default::default()
            }
        }),
        verify: || false,
    };
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(s.steps[0].status, StepStatus::Fail);
    assert_eq!(s.steps[0].limit, None);
    assert_eq!(
        s.steps[0].reason.as_deref(),
        Some("retry refused: tracked inputs changed or could not be verified")
    );
    let log = crate::log::read(&build.opts.log_dir, &s, Some("unit"), None).unwrap();
    assert_eq!(log, b"error: first");
    assert_eq!(s.steps[0].log_bytes, log.len() as u64);

    // Cancellation arriving during verify_retry still takes precedence over time expiry.
    let mut build = Build::new(&[("unit", &[])]);
    build.recipe.steps[0].time = Some("0s".into());
    let external = Cancel::default();
    let cancel_in_verify = external.clone();
    let calls = AtomicUsize::new(0);
    let exec = VerifyScript {
        platform: Platform::Linux,
        run: Script(|_: &StepSpec, log: &Path, _: &Cancel| {
            calls.fetch_add(1, Ordering::SeqCst);
            std::fs::write(log, "error: first").unwrap();
            StepRun {
                exit: Some(1),
                ..Default::default()
            }
        }),
        verify: move || {
            cancel_in_verify.cancel();
            true
        },
    };
    let s = build.run::<1>(&exec, &external, |_| {}).summary;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(s.steps[0].status, StepStatus::Stopped);
    assert_eq!(s.steps[0].limit, None);
    assert_eq!(s.steps[0].reason.as_deref(), Some("the retry was stopped"));
    let log = crate::log::read(&build.opts.log_dir, &s, Some("unit"), None).unwrap();
    assert_eq!(
        log,
        b"error: first\nhgl-ai tester: step stopped: cancelled\n"
    );
    assert_eq!(s.steps[0].log_bytes, log.len() as u64);
}

#[test]
fn stop_diagnostic_stays_outside_parsed_child_output() {
    use crate::cap::CapSpec;

    // Cargo panic section cut off by timeout: diagnostic is in the log, not in the panic message.
    let recipe =
        "repo = 'fixture'\n[[step]]\nname = 'suite'\nrun = 'true'\nparser = 'cargo'\ntime = '5m'\n";
    let build = Build::from_recipe(Recipe::parse(recipe).unwrap());
    let child =
        b"test a ... FAILED\n---- a stdout ----\nthread 'a' panicked at src/lib.rs:3:5:\nboom\n";
    let exec = Script(|spec: &StepSpec, log: &Path, _: &Cancel| {
        std::fs::write(log, child).unwrap();
        let run = StepRun {
            exit: Some(143),
            limit: Some("time"),
            parsed_bytes: Some(child.len() as u64),
            ..Default::default()
        };
        let cap = CapSpec::new(spec.mem_bytes).with_time(spec.time);
        crate::exec::launch::append_stop_reason(log, &run, &cap).unwrap();
        run
    });
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(s.tests.failures.len(), 1);
    let f = &s.tests.failures[0];
    assert_eq!(f.name, "a");
    assert!(!f.message.contains("hgl-ai tester"), "{}", f.message);
    assert!(f.end <= child.len() as u64, "{f:?}");
    let log = std::fs::read_to_string(build.opts.log_dir.join("suite.log")).unwrap();
    assert!(log.ends_with("hgl-ai tester: step stopped: reached its 5m time limit (exit 143)\n"));

    // CTest failure at EOF keeps its end offset inside the child output.
    let recipe =
        "repo = 'fixture'\n[[step]]\nname = 'suite'\nrun = 'true'\nparser = 'ctest'\ntime = '5m'\n";
    let build = Build::from_recipe(Recipe::parse(recipe).unwrap());
    let ctest = b"1/2 Test #1: alpha ....................   Passed    0.01 sec\n\
                  2/2 Test #2: beta .....................***Failed    0.02 sec\n";
    let exec = Script(|spec: &StepSpec, log: &Path, _: &Cancel| {
        std::fs::write(log, ctest).unwrap();
        let run = StepRun {
            exit: Some(143),
            limit: Some("time"),
            parsed_bytes: Some(ctest.len() as u64),
            ..Default::default()
        };
        let cap = CapSpec::new(spec.mem_bytes).with_time(spec.time);
        crate::exec::launch::append_stop_reason(log, &run, &cap).unwrap();
        run
    });
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(s.tests.failures.len(), 1);
    let f = &s.tests.failures[0];
    assert_eq!(f.name, "beta");
    assert!(f.end <= ctest.len() as u64, "{f:?}");
    assert!(!f.message.contains("hgl-ai tester"), "{}", f.message);

    // Open pytest failure section via failed::tell excludes the supervisor diagnostic.
    let build = Build::new(&[("suite", &[])]);
    let pytest = b"=== FAILURES ===\n___ test_x ___\nassert 1 == 2\n";
    let exec = Script(|spec: &StepSpec, log: &Path, _: &Cancel| {
        std::fs::write(log, pytest).unwrap();
        let run = StepRun {
            exit: Some(143),
            limit: Some("time"),
            parsed_bytes: Some(pytest.len() as u64),
            ..Default::default()
        };
        let cap = CapSpec::new(spec.mem_bytes).with_time(spec.time);
        crate::exec::launch::append_stop_reason(log, &run, &cap).unwrap();
        run
    });
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(s.tests.failures.len(), 1);
    let f = &s.tests.failures[0];
    assert_eq!(f.name, "test_x");
    assert!(f.end <= pytest.len() as u64, "{f:?}");
    assert!(!f.message.contains("hgl-ai tester"), "{}", f.message);

    // Lines parser with custom error pattern 'time limit' produces no error on empty child output.
    let recipe = "repo = 'fixture'\n[[step]]\nname = 'suite'\nrun = 'true'\nparser = 'lines'\n\
                  time = '5m'\npatterns = { error = ['time limit'] }\n";
    let build = Build::from_recipe(Recipe::parse(recipe).unwrap());
    let exec = Script(|spec: &StepSpec, log: &Path, _: &Cancel| {
        std::fs::write(log, b"").unwrap();
        let run = StepRun {
            exit: Some(143),
            limit: Some("time"),
            parsed_bytes: Some(0),
            ..Default::default()
        };
        let cap = CapSpec::new(spec.mem_bytes).with_time(spec.time);
        crate::exec::launch::append_stop_reason(log, &run, &cap).unwrap();
        run
    });
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(s.errors_total, 0, "{:?}", s.errors);
    let log = std::fs::read_to_string(build.opts.log_dir.join("suite.log")).unwrap();
    assert_eq!(
        log,
        "hgl-ai tester: step stopped: reached its 5m time limit (exit 143)\n"
    );
}

#[test]
fn repeated_timeout_open_section_does_not_span_diagnostic_into_next_repetition() {
    use crate::cap::CapSpec;
    use std::sync::atomic::{AtomicBool, Ordering};

    let mut build = Build::new(&[("suite", &[])]);
    build.opts.times = 2;
    let first = AtomicBool::new(true);
    let rep1 = b"=== FAILURES ===\n___ test_x ___\nassert 1 == 2\n";
    let exec = Script(|spec: &StepSpec, log: &Path, _: &Cancel| {
        if first.swap(false, Ordering::SeqCst) {
            std::fs::write(log, rep1).unwrap();
            let run = StepRun {
                exit: Some(143),
                limit: Some("time"),
                parsed_bytes: Some(rep1.len() as u64),
                ..Default::default()
            };
            let cap = CapSpec::new(spec.mem_bytes).with_time(spec.time);
            crate::exec::launch::append_stop_reason(log, &run, &cap).unwrap();
            run
        } else {
            std::fs::write(log, b"starting again\n").unwrap();
            StepRun {
                exit: Some(1),
                ..Default::default()
            }
        }
    });
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(s.tests.failures.len(), 1, "{:?}", s.tests.failures);
    let f = &s.tests.failures[0];
    assert_eq!(f.name, "test_x");
    assert!(f.end <= rep1.len() as u64, "{f:?}");
    assert!(!f.message.contains("hgl-ai tester"), "{}", f.message);
    assert!(!f.message.contains("starting again"), "{}", f.message);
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
            b"original failure\nhgl-ai tester: step stopped: cancelled\n"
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

#[test]
fn a_step_may_read_the_sdks_that_it_needs_and_no_other() {
    let build = Build::new(&[
        ("plain", &[]),
        ("one", &["sdk:hgraph-deps"]),
        ("both", &["sdk:hgraph-deps", "sdk:hgraph-sdks"]),
    ]);
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        let want: &[&str] = match step.name.as_str() {
            "plain" => &[],
            "one" => &["hgraph-deps"],
            _ => &["hgraph-deps", "hgraph-sdks"],
        };
        assert_eq!(step.sdks, want, "{}", step.name);
        pass()
    });
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(s.status, BuildStatus::Pass);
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
fn oversized_explicit_cap_is_refused_before_prerequisites() {
    let host = super::admission::Host::new(24 << 30, 8, true);
    let mut build = Build::new(&[("image", &["sdk:missing", "tool:stopped-while-probing"])]);
    build.recipe.steps[0].memcap_gb = Some(28);
    build.opts.admission = Some(host.build());
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| panic!("no step starts"));
    let result = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(result.status, BuildStatus::NotRun);
    assert_eq!(statuses(&result), [StepStatus::NotRun]);
    assert_eq!(
        result.reason.as_deref(),
        Some(
            "step image requests 30064771072 bytes, host step budget is 25769803776 bytes. In tests.toml, lower the `memcap_gb = 28` line for this step"
        )
    );
}

/// hgl-ai#6124: a step names its compiler in `CC` or `CXX` and in no need. A value for all
/// steps says nothing of one.
#[test]
fn a_blocked_compiler_that_a_step_names_leaves_the_step_not_run() {
    let recipe = "repo='fixture'\nenv={CXX='sandboxed'}\n\
                  [[step]]\nname='compiles'\nrun='true'\nenv={CC='sandboxed'}\n\
                  [[step]]\nname='other'\nrun='true'\n";
    let build = Build::from_recipe(Recipe::parse(recipe).unwrap());
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        assert_eq!(step.name, "other");
        pass()
    });
    let result = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(statuses(&result), [StepStatus::NotRun, StepStatus::Pass]);
    assert_eq!(
        result.steps[0].reason.as_deref(),
        Some("needs CC=sandboxed: denied here")
    );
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
    build.opts.without = Some("dependent".into());
    let omitted = build.run::<2>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(statuses(&omitted), statuses(&full));
    assert_eq!(
        omitted.steps[2].reason.as_deref(),
        Some("needs step bad, which did not pass")
    );
    build.opts.without = None;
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
        s.parallel_safe = true;
        s.memcap_gb = Some(cap);
        s.memory_per_job_mib = Some(cap as u32 * 1024);
        s.cargo_group = group.map(str::to_owned);
    }
    b.opts.admission = Some(host.build());
    b
}

#[test]
fn only_a_step_that_the_pool_admitted_is_marked_so() {
    let host = super::admission::Host::new(8 << 30, 8, true);
    for pooled in [true, false] {
        let mut build = pooled_build(&host, &[("a", 1, None)]);
        if !pooled {
            build.opts.admission = None;
        }
        // The recipe's own word for it counts for nothing.
        let forged = ("HGL_AI_STEP_POOLED".to_owned(), "1".to_owned());
        build.recipe.env.extend([forged]);
        let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
            assert_eq!(step.pooled, pooled);
            pass()
        });
        let done = build.run::<1>(&exec, &Cancel::default(), |_| {});
        assert_eq!(statuses(&done.summary), [StepStatus::Pass]);
    }
}

#[test]
fn ready_steps_keep_cargo_groups_exclusive() {
    use super::admission::Host;
    let host = Host::new(12 << 30, 32, true);
    let mut build = pooled_build(
        &host,
        &[
            ("first", 4, None),
            ("same", 1, Some("default")),
            ("large", 12, Some("compile")),
            ("small", 4, Some("lint")),
        ],
    );
    build.recipe.env.extend([
        ("CMAKE_BUILD_PARALLEL_LEVEL".into(), "2".into()),
        ("CARGO_BUILD_JOBS".into(), "90".into()),
        ("RUST_TEST_THREADS".into(), "2".into()),
        ("TMPDIR".into(), "wrong".into()),
        ("HOME".into(), "wrong".into()),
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
        let (index, _group) = match step.name.as_str() {
            "first" => {
                release.wait();
                (0, "")
            }
            "same" => (1, ""),
            "large" => (2, "/groups/compile"),
            "small" => (3, "/groups/lint"),
            _ => unreachable!(),
        };
        assert!(std::path::Path::new(get("TMPDIR")).ends_with(format!("s{index}")));
        assert!(std::path::Path::new(get("HOME")).ends_with(format!("s{index}.home")));
        let jobs = get("CARGO_BUILD_JOBS").parse::<usize>().unwrap();
        assert_eq!(jobs, 1);
        assert_eq!(get("RUST_TEST_THREADS"), jobs.min(2).to_string());
        assert_eq!(get("CMAKE_BUILD_PARALLEL_LEVEL"), jobs.min(2).to_string());
        pass()
    });
    let mut released = false;
    let summary = build
        .run::<1>(&exec, &Cancel::default(), |s| {
            if !released && s.steps.iter().any(|st| st.name == "first") {
                release.open();
                released = true;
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
    assert!(released);
    assert_eq!(statuses(&summary), [StepStatus::Pass; 4]);
}

#[test]
fn audited_linux_recipe_fits_two_builds_of_four_independent_steps() {
    use super::admission::Host;
    let host = Host::new(128 << 30, 32, true);
    let recipe = Recipe::parse(include_str!("../../tests/fixtures/recipes/hgl-ai.toml")).unwrap();
    let names = ["test", "clippy", "web", "fmt"];
    // Check the four steps selected below, even when other parallel steps precede fmt.
    let steps: Vec<_> = recipe
        .steps
        .iter()
        .take_while(|s| s.parallel_safe)
        .filter(|s| names.contains(&s.name.as_str()))
        .collect();
    assert!(steps.iter().map(|s| s.name.as_str()).eq(names));
    assert_eq!(
        steps.iter().map(|s| s.memcap_bytes()).sum::<u64>(),
        64 << 30
    );
    let groups: BTreeSet<_> = steps.iter().map(|s| s.cargo_group.as_deref()).collect();
    assert_eq!(groups.len(), names.len());

    // Neither build releases a worker until all eight have started.
    let together = std::sync::Barrier::new(8);
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        together.wait();
        for var in ["CARGO_BUILD_JOBS", "RUST_TEST_THREADS"] {
            assert!(
                step.env
                    .iter()
                    .any(|(k, v)| k == var && (2..=8).contains(&v.parse::<usize>().unwrap()))
            );
        }
        pass()
    });
    let run = || {
        let mut build = Build::from_recipe(recipe.clone());
        build.opts.only = Some(names.map(String::from).to_vec());
        build.opts.admission = Some(host.build());
        let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
        assert_eq!(statuses(&summary), [StepStatus::Pass; 4]);
    };
    std::thread::scope(|scope| {
        scope.spawn(run);
        run();
    });
}

#[test]
fn macos_session_steps_overlap_until_the_pool_is_full() {
    use super::admission::Host;

    let names = [
        "macos-runtime-plain-test",
        "macos-sdk-plain",
        "macos-core-cases",
    ];
    let mut host = Host::new(14 << 30, 4, false);
    host.session();
    let tick = host.script_clock();
    let mut build = Build::from_recipe(super::compiler_recipe());
    build.opts.only = Some(names.map(String::from).to_vec());
    build.opts.trigger = Trigger::Manual;
    build.opts.admission = Some(host.build());

    let runtime_started = Gate::new();
    let release_sdk = Gate::new();
    let core_started = Gate::new();
    let exec = VerifyScript {
        platform: Platform::Macos,
        run: Script(|step: &StepSpec, _: &Path, _: &Cancel| {
            assert!(!step.limit_slice && !step.track_profile);
            match step.name.as_str() {
                name if name == names[0] => {
                    runtime_started.open();
                    core_started.wait_guarded();
                }
                name if name == names[1] => {
                    runtime_started.wait_guarded();
                    release_sdk.wait_guarded();
                }
                name if name == names[2] => core_started.open(),
                name => panic!("unexpected test step {name}"),
            }
            pass()
        }),
        verify: || true,
    };

    let mut waited_for_memory = false;
    let summary = build
        .run::<1>(&exec, &Cancel::default(), |summary| {
            if !waited_for_memory && summary.waiting_jobs.get(names[2]) == Some(&4) {
                assert_eq!(statuses(summary), [StepStatus::Running; 2]);
                let admission = summary.admission.as_ref().unwrap();
                assert_eq!(admission.step, names[2]);
                assert_eq!(admission.reason, "memory-pool");
                assert_eq!(admission.request_bytes, 8 << 30);
                assert_eq!(admission.available_bytes, None);
                assert_eq!(admission.pool_free_bytes, Some(0));
                tick(7);
                waited_for_memory = true;
                release_sdk.open();
            }
        })
        .summary;
    assert!(waited_for_memory);
    assert!(summary.admission.is_none());
    assert_eq!(statuses(&summary), [StepStatus::Pass; 3]);
    for ((step, name), cap) in summary.steps.iter().zip(names).zip([2, 12, 8]) {
        assert_eq!(step.name, name);
        assert_eq!(step.jobs, Some(4));
        assert_eq!(step.reserved_bytes, Some(cap << 30));
    }
    assert_eq!(summary.steps[2].admission_wait_ms, Some(7_000));
}

#[test]
fn queued_cancellation_and_reap_return_the_startup_charge() {
    use super::admission::Host;
    let host = Host::new(64 << 30, 32, true);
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
fn a_fence_before_or_during_a_step_returns_a_partial_build_for_redelivery() {
    for before in [true, false] {
        let host = super::admission::Host::new(2 << 30, 4, false);
        let build = pooled_build(&host, &[("step", 1, None)]);
        if before {
            host.fence.set("profile did not drain".into()).unwrap();
        }
        let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| {
            assert!(!before);
            host.fence.set("profile did not drain".into()).unwrap();
            StepRun {
                unreachable: true,
                ..Default::default()
            }
        });
        let result = build.run::<1>(&exec, &Cancel::default(), |_| {});
        assert!(result.unreachable);
        assert_eq!(
            result.summary.reason.as_deref(),
            Some("profile did not drain")
        );
        assert!(!result.summary.status.is_final());
        assert!(result.summary.ended_at.is_none());
        assert!(!statuses(&result.summary).contains(&StepStatus::NotRun));
    }
}

#[test]
fn a_failed_prerequisites_group_does_not_take_a_worker() {
    let mut host = super::admission::Host::new(12 << 30, 12, false);
    std::sync::Arc::get_mut(&mut host).unwrap().profiles = true;
    let mut build = pooled_build(
        &host,
        &[
            ("bad", 4, None),
            ("ready", 4, Some("ready")),
            ("skipped", 4, Some("skip")),
        ],
    );
    build.opts.keep_going = true;
    build.recipe.steps[0].parallel_safe = false;
    build.recipe.steps[1].memory_per_job_mib = Some(256);
    build.recipe.steps[1].jobs = Some(12);
    build.recipe.steps[2].needs.push("step:bad".into());
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        if step.name == "bad" {
            return StepRun {
                exit: Some(2),
                ..Default::default()
            };
        }
        assert_eq!(step.name, "ready");
        assert!(step.env.contains(&("CARGO_BUILD_JOBS".into(), "12".into())));
        pass()
    });
    let result = build.run::<1>(&exec, &Cancel::default(), |_| {});
    assert_eq!(
        statuses(&result.summary),
        [StepStatus::Fail, StepStatus::Pass, StepStatus::Skipped]
    );
}

#[test]
fn a_limit_on_a_profiled_step_spares_its_sibling_and_a_gate_failure_stops_it() {
    use StepStatus::{Fail, Pass, Stopped};
    let mut host = super::admission::Host::new(9 << 30, 12, false);
    std::sync::Arc::get_mut(&mut host).unwrap().profiles = true;
    // Profiled steps overlap: a limit kills only its own step.
    let mut limited = pooled_build(&host, &[("over", 4, None), ("peer", 4, Some("sdk"))]);
    limited.opts.keep_going = true;
    let (started, release) = (Gate::new(), Gate::new());
    let exec = Script(|spec: &StepSpec, _: &Path, _: &Cancel| {
        assert!(spec.track_profile);
        if spec.name == "peer" {
            started.open();
            release.wait();
            return pass();
        }
        started.wait();
        StepRun {
            exit: Some(137),
            limit: Some("memory"),
            ..Default::default()
        }
    });
    let mut released = false;
    let result = limited.run::<1>(&exec, &Cancel::default(), |s| {
        if !released && statuses(s) == [Fail, StepStatus::Running] {
            released = true;
            release.open();
        }
    });
    assert!(released);
    assert_eq!(statuses(&result.summary), [Fail, Pass]);

    // A failing gate step stops its running sibling.
    let mut gate = pooled_build(&host, &[("busy", 4, None), ("failure", 4, Some("b"))]);
    gate.opts.gate = true;
    let started = Gate::new();
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let exec = Script(
        |spec: &StepSpec, _: &Path, cancel: &Cancel| match spec.name.as_str() {
            "busy" => {
                assert!(spec.track_profile);
                let stop = Gate::new();
                let tx = stop.tx.clone();
                let _hook = cancel.hook(move || tx.send(()).unwrap());
                started.open();
                stop.wait();
                StepRun {
                    stopped: true,
                    ..Default::default()
                }
            }
            _ => {
                assert!(spec.track_profile);
                // A gate retries the failure once; only the first attempt waits.
                if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    started.wait();
                }
                StepRun {
                    exit: Some(1),
                    ..Default::default()
                }
            }
        },
    );
    let summary = gate.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(statuses(&summary), [Stopped, Fail]);
}

#[test]
fn profiled_steps_overlap_without_slices_and_keep_their_caps() {
    use super::admission::Host;
    let mut host = Host::new(8 << 30, 12, false);
    std::sync::Arc::get_mut(&mut host).unwrap().profiles = true;
    let mut build = pooled_build(
        &host,
        &[
            ("first", 4, None),
            ("second", 4, Some("sdk")),
            ("third", 4, Some("core")),
        ],
    );
    for step in &mut build.recipe.steps {
        step.memory_per_job_mib = Some(512);
        step.jobs = Some(6);
    }
    let release = Gate::new();
    let exec = Script(|spec: &StepSpec, _: &Path, _: &Cancel| {
        assert!(spec.track_profile && !spec.limit_slice);
        if spec.name != "third" {
            for key in [
                "CARGO_BUILD_JOBS",
                "RUST_TEST_THREADS",
                "CMAKE_BUILD_PARALLEL_LEVEL",
            ] {
                assert!(spec.env.contains(&(key.into(), "6".into())));
            }
        }
        if spec.name != "third" {
            release.wait();
        }
        pass()
    });
    let mut overlap = false;
    let result = build.run::<1>(&exec, &Cancel::default(), |s| {
        if statuses(s) == [StepStatus::Running; 2] {
            assert!(host.build().client(|| {}).take(1, false).is_none());
            overlap = true;
            release.open();
            release.open();
        }
    });
    assert!(overlap);
    assert_eq!(statuses(&result.summary), [StepStatus::Pass; 3]);
    assert!(host.build().client(|| {}).take(8 << 30, false).is_some());
}

#[test]
fn pooled_gate_failure_stops_siblings_and_skips_pending_even_with_keep_going() {
    use StepStatus::{Fail, Skipped, Stopped};
    let host = super::admission::Host::new(2 << 30, 32, true);
    let mut build = pooled_build(
        &host,
        &[
            ("busy", 1, None),
            ("failure", 1, Some("b")),
            ("pending", 1, Some("c")),
        ],
    );
    build.opts.gate = true;
    build.opts.keep_going = true;
    let started = Gate::new();
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let exec = Script(
        |step: &StepSpec, _: &Path, cancel: &Cancel| match step.name.as_str() {
            "busy" => wait_until_stopped(&started, cancel),
            "failure" => {
                // The retry fails at once: only its final failure stops `busy`.
                if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    started.wait();
                }
                StepRun {
                    exit: Some(1),
                    ..Default::default()
                }
            }
            other => panic!("dispatched {other} after failure"),
        },
    );
    let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(statuses(&summary), [Stopped, Fail, Skipped]);
    assert_eq!(attempts.into_inner(), 2);
    assert!(summary.steps[1].first_attempt.is_some());
    assert_eq!(summary.steps[2].reason.as_deref(), Some("earlier failure"));
    assert_eq!(summary.status, BuildStatus::Fail);
}

#[test]
fn compiler_gate_starts_eight_groups_before_any_worker_returns() {
    let host = super::admission::Host::new(88 << 30, 128, true);
    let mut build = Build::from_recipe(super::compiler_recipe());
    build.opts.admission = Some(host.build());
    build.opts.gate = true;
    for step in &mut build.recipe.steps {
        match step.name.as_str() {
            "test" | "clippy" => step.jobs = Some(12),
            "core-cases" => step.jobs = Some(9),
            "sdk-plain" | "sdk-sanitize" => step.jobs = Some(20),
            "core-doc-examples" => step.jobs = Some(4),
            _ => {}
        }
    }
    // A full PR exercises the native groups and skips the nightly variants.
    build.opts.trigger = Trigger::PullRequest {
        base: None,
        full: true,
    };
    let initial = [
        "fmt",
        "test",
        "runtime-plain",
        "runtime-sanitize",
        "sdk-plain",
        "sdk-sanitize",
        "build-tool-test",
        "core-doc-examples",
    ];
    let release = Gate::new();
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        if initial.contains(&step.name.as_str()) {
            release.wait();
        }
        let jobs = |key| {
            step.env
                .iter()
                .find(|(k, _)| k == key)
                .unwrap()
                .1
                .parse::<usize>()
                .unwrap()
        };
        let n = jobs("CARGO_BUILD_JOBS");
        assert_eq!(n, jobs("CMAKE_BUILD_PARALLEL_LEVEL"));
        assert_eq!(n, jobs("RUST_TEST_THREADS"));
        match step.name.as_str() {
            "test" | "clippy" => assert_eq!(n, 12),
            "sdk-plain" | "sdk-sanitize" => assert_eq!(n, 20),
            "core-cases" => assert_eq!(n, 9),
            "core-doc-examples" => assert_eq!(n, 4),
            _ => {}
        }
        pass()
    });
    let mut released = false;
    let mut summary = build
        .run::<1>(&exec, &Cancel::default(), |s| {
            let mut active = s.steps.iter().filter(|s| s.trigger_skip.is_none());
            if !released && active.clone().count() == initial.len() {
                for _ in initial {
                    release.open();
                }
                released = true;
                assert!(active.clone().map(|s| s.name.as_str()).eq(initial));
                assert!(active.all(|s| s.status == StepStatus::Running));
            }
        })
        .summary;
    assert!(released);
    summary.steps.retain(|s| s.trigger_skip.is_none());
    assert_eq!(statuses(&summary), [StepStatus::Pass; 12]);
    assert!(summary.steps.iter().all(|s| s.admission_wait_ms.is_some()));
    assert!(summary.steps.iter().all(|s| s.cmake_jobs.is_none()));
    assert_eq!(
        summary
            .steps
            .iter()
            .find(|s| s.name == "sdk-sanitize")
            .unwrap()
            .jobs,
        Some(20)
    );
    assert!(crate::summary::render(&summary).contains(" admission "));
}

#[test]
fn a_larger_ceiling_is_clamped_before_the_step_starts() {
    let host = super::admission::Host::new(64 << 30, 8, true);
    let mut build = Build::new(&[("first", &[]), ("second", &[])]);
    build.opts.admission = Some(host.build());
    build.recipe.steps[1].jobs = Some(9);
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
    let result = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(result.status, BuildStatus::Pass);
    assert_eq!(result.steps[1].jobs, Some(8));
}

#[test]
fn serial_summary_reports_a_narrower_native_budget() {
    let mut build = Build::new(&[("sdk", &[])]);
    build.recipe.steps[0].jobs = Some(8);
    build
        .recipe
        .env
        .insert("CMAKE_BUILD_PARALLEL_LEVEL".into(), "3".into());
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
    let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    let step = &summary.steps[0];
    assert_eq!((step.jobs, step.cmake_jobs), (Some(8), Some(3)));
}

#[test]
fn pooled_summary_distinguishes_cargo_freshness_from_the_native_budget() {
    let host = super::admission::Host::new(64 << 30, 32, true);
    let mut build = Build::new(&[("sdk", &[])]);
    build.opts.admission = Some(host.build());
    build.recipe.steps[0].jobs = Some(32);
    build.recipe.steps[0].parser = crate::recipe::ParserKind::Cargo;
    build
        .recipe
        .env
        .insert("CMAKE_BUILD_PARALLEL_LEVEL".into(), "16".into());
    let exec = Script(|_: &StepSpec, log: &Path, _: &Cancel| {
        std::fs::write(log, r#"{"reason":"compiler-artifact","fresh":true}"#).unwrap();
        pass()
    });
    let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    let step = &summary.steps[0];
    assert_eq!((step.jobs, step.cmake_jobs), (Some(32), Some(16)));
    let text = crate::summary::render(&summary);
    assert!(text.contains(" jobs 32 cmake 16"), "{text}");
    assert!(text.contains(" Cargo cache hit"), "{text}");
}

#[test]
fn unaudited_steps_are_exclusive_barriers_even_across_distinct_groups() {
    let host = super::admission::Host::new(2 << 30, 32, true);
    let mut build = pooled_build(
        &host,
        &[("a", 1, None), ("b", 1, Some("b")), ("c", 1, Some("c"))],
    );
    build.recipe.steps[1].parallel_safe = false;
    for s in &mut build.recipe.steps {
        s.memcap_gb = Some(2);
        s.jobs = Some(1);
    }
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        assert_eq!(step.mem_bytes, 2 << 30);
        pass()
    });
    let summary = build
        .run::<1>(&exec, &Cancel::default(), |s| {
            assert!(
                s.steps
                    .iter()
                    .filter(|s| s.status == StepStatus::Running)
                    .count()
                    <= 1
            );
            assert!(
                s.steps
                    .iter()
                    .map(|s| s.name.as_str())
                    .eq(["a", "b", "c"].into_iter().take(s.steps.len()))
            );
        })
        .summary;
    assert_eq!(statuses(&summary), [StepStatus::Pass; 3]);
}

#[test]
fn failure_delivered_in_progress_prevents_the_next_launch() {
    check_progress_rollback(
        Build::new(&[("fails", &[]), ("prepared", &[])]),
        None,
        || {},
    );
}

#[test]
fn failure_delivered_in_progress_keeps_the_unlaunched_steps_wait() {
    let mut host = super::admission::Host::new(2 << 30, 32, true);
    let time = host.script_clock();
    let held = host.build().client(|| {}).take(1 << 30, false).unwrap();
    let build = pooled_build(&host, &[("fails", 1, None), ("prepared", 1, Some("other"))]);
    check_progress_rollback(build, Some(7000), || {
        host.wait_for_queued();
        time(7);
        drop(held);
    });
}

fn check_progress_rollback(
    mut build: Build,
    expected_wait: Option<u64>,
    on_start: impl FnOnce() + Send,
) {
    build.opts.gate = true;
    let release = Gate::new();
    let delivered = Gate::new();
    let hook = std::sync::Mutex::new(None);
    let first = std::sync::Mutex::new(Some(on_start));
    let exec = Script(|step: &StepSpec, _: &Path, cancel: &Cancel| {
        assert_eq!(step.name, "fails");
        let tx = delivered.tx.clone();
        *hook.lock().unwrap() = Some(cancel.hook(move || tx.send(()).unwrap()));
        // Only the retry's failure is final; it fails at once.
        if let Some(on_start) = first.lock().unwrap().take() {
            on_start();
            release.wait();
        }
        StepRun {
            exit: Some(1),
            ..Default::default()
        }
    });
    let mut published_wait = None;
    let summary = build
        .run::<2>(&exec, &Cancel::default(), |s| {
            if statuses(s) == [StepStatus::Running; 2] {
                published_wait = s.steps[1].admission_wait_ms;
                release.open();
                delivered.wait();
            }
        })
        .summary;
    assert_eq!(statuses(&summary), [StepStatus::Fail, StepStatus::Skipped]);
    assert_eq!(summary.steps[1].reason.as_deref(), Some("earlier failure"));
    assert!(summary.steps[1].start_offset_ms.is_none());
    assert_eq!(published_wait, expected_wait);
    assert_eq!(summary.steps[1].admission_wait_ms, published_wait);
}

#[test]
fn a_sibling_failure_during_worker_setup_fences_process_launch() {
    let mut build = Build::new(&[("preparing", &[]), ("fails", &[])]);
    build.opts.gate = true;
    let ready = Gate::new();
    let exec = Script(|step: &StepSpec, _: &Path, cancel: &Cancel| {
        if step.name == "fails" {
            ready.wait();
            return StepRun {
                exit: Some(1),
                limit: Some("time"),
                ..Default::default()
            };
        }
        let stopped = Gate::new();
        let tx = stopped.tx.clone();
        let _hook = cancel.hook(move || tx.send(()).unwrap());
        ready.open();
        stopped.wait();
        let launch = cancel.launch(|| Ok::<_, ()>(((), || {}))).unwrap();
        assert!(launch.is_none());
        StepRun {
            stopped: true,
            ..Default::default()
        }
    });
    let s = build.run::<2>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(statuses(&s), [StepStatus::Stopped, StepStatus::Fail]);
    assert!(s.steps[0].start_offset_ms.is_none());
}

#[test]
fn host_oom_stops_even_an_iteration_but_a_step_cap_fails_the_head() {
    use crate::build::HOST_OOM;
    for host in [false, true] {
        let mut build = Build::new(&[("killed", &[]), ("pending", &[])]);
        build.opts.keep_going = true;
        build.opts.gate = !host;
        let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
            assert_eq!(step.name, "killed");
            StepRun {
                exit: Some(137),
                error: host.then(|| HOST_OOM.into()),
                limit: (!host).then_some("memory"),
                ..Default::default()
            }
        });
        let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
        assert_eq!(s.steps[1].status, StepStatus::Skipped);
        if host {
            assert_eq!(s.status, BuildStatus::NotRun);
            assert_eq!(s.steps[0].status, StepStatus::NotRun);
            assert_eq!(s.not_run_reason().as_deref(), Some(HOST_OOM));
        } else {
            assert_eq!(s.status, BuildStatus::Fail);
            assert_eq!(s.steps[0].status, StepStatus::Fail);
        }
    }
}

#[test]
fn backfill_reports_only_waiters_that_can_run_beside_it() {
    let mut host = super::admission::Host::new(12 << 30, 32, true);
    let _time = host.script_clock();
    let peer = host.build().client(|| {});
    let held = peer.take(8 << 30, false).unwrap();
    hgl_ai_kit::testing::admission::backfill(held, |steps, show| {
        let build = pooled_build(&host, steps);
        let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
        let result = build.run::<3>(&exec, &Cancel::default(), |s| {
            show(s.waiting_jobs.keys().cloned().collect());
        });
        assert_eq!(statuses(&result.summary), [StepStatus::Pass; 3]);
    });
}

#[test]
fn diagnostic_selection_does_not_retry_or_accept_unreported_programs() {
    use crate::driver::test_retry::{IDS, MODE};
    let mut build = Build::new(&[
        ("suite", &[]),
        ("pass", &[]),
        ("absent", &[]),
        ("setup", &[]),
        ("blocked", &["setup"]),
        ("other", &[]),
    ]);
    build.recipe.steps[0].env.insert(MODE.into(), "1".into());
    build.opts.program_ids = Some(
        [
            ("suite".into(), vec!["crate:lists".into()]),
            ("blocked".into(), vec!["check".into()]),
        ]
        .into(),
    );
    build.opts.only = Some(vec![
        "suite".into(),
        "pass".into(),
        "absent".into(),
        "setup".into(),
        "blocked".into(),
    ]);
    build.opts.keep_going = true;
    let calls = std::sync::Mutex::new(Vec::new());
    let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
        let name = log.file_stem().unwrap().to_str().unwrap();
        calls.lock().unwrap().push(name.to_owned());
        #[cfg(unix)]
        assert_eq!(step.final_output_only, name == "suite");
        match name {
            "suite" => {
                assert!(
                    step.env
                        .iter()
                        .any(|(key, value)| key == IDS && value == r#"["crate:lists"]"#)
                );
                std::fs::write(
                    log,
                    concat!(
                        "hgl-test-programs-plan [\"crate:lists\"]\n",
                        "hgl-test-program [\"crate:lists\",false]\n",
                        "hgl-test-programs-complete 1\n"
                    ),
                )
                .unwrap();
                StepRun {
                    exit: Some(1),
                    ..Default::default()
                }
            }
            "pass" => {
                std::fs::write(log, []).unwrap();
                pass()
            }
            "absent" => StepRun {
                absent: true,
                error: Some("missing".into()),
                ..Default::default()
            },
            "setup" => StepRun {
                exit: Some(1),
                ..Default::default()
            },
            _ => panic!("unselected or blocked step"),
        }
    });
    let done = build.run::<1>(&exec, &Cancel::default(), |_| {});
    assert_eq!(
        statuses(&done.summary),
        [
            StepStatus::Fail,
            StepStatus::Pass,
            StepStatus::NotRun,
            StepStatus::Fail,
            StepStatus::Skipped
        ]
    );
    assert_eq!(calls.into_inner().unwrap().len(), 4);
}

#[test]
fn diagnostic_requires_the_requested_report_and_the_final_program_start() {
    use crate::driver::test_retry::{IDS, MODE};
    let mut build = Build::new(&[("first", &[]), ("second", &[]), ("inline", &[])]);
    for step in &mut build.recipe.steps[..2] {
        step.env.insert(MODE.into(), "1".into());
    }
    build.opts.program_ids = Some(
        [
            ("first".into(), vec!["suite".into()]),
            ("second".into(), vec!["suite.exe".into()]),
            ("inline".into(), vec!["check".into()]),
        ]
        .into(),
    );
    build.opts.keep_going = true;
    let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
        #[cfg(unix)]
        assert!(step.final_output_only);
        if step.name == "inline" {
            return StepRun {
                exit: Some(1),
                packed_final_missing: true,
                ..Default::default()
            };
        }
        let expected = if step.name == "first" {
            r#"["suite"]"#
        } else {
            r#"["suite.exe"]"#
        };
        assert!(step.env.iter().any(|(k, v)| k == IDS && v == expected));
        std::fs::write(
            log,
            concat!(
                "hgl-test-programs-plan [\"suite\"]\n",
                "hgl-test-program [\"suite\",true]\n",
                "hgl-test-programs-complete 1\n"
            ),
        )
        .unwrap();
        pass()
    });
    let result = build.run::<1>(&exec, &Cancel::default(), |_| {});
    assert_eq!(
        statuses(&result.summary),
        [StepStatus::Pass, StepStatus::NotRun, StepStatus::NotRun]
    );
}

pub(crate) fn ready_retry(prior: crate::plan::resume::Resume, scratch_failure: bool) -> Summary {
    let mut build = Build::new(&[("unit", &[]), ("contract", &[]), ("integration", &[])]);
    build.opts.ready = true;
    build.opts.release = true;
    build.opts.resume = Some(prior);
    build.recipe.steps[2].parser = crate::recipe::ParserKind::Cargo;
    if scratch_failure {
        std::fs::write(build.tmp.path().join("s2"), "occupied").unwrap();
    }
    let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
        assert_eq!(step.name, "integration");
        std::fs::write(log, "test final ... ok\n").unwrap();
        pass()
    });
    build.run::<1>(&exec, &Cancel::default(), |_| {}).summary
}

#[test]
fn partial_parser_output_is_counted_only_on_the_completed_attempt() {
    let mut build = Build::from_recipe(
        Recipe::parse(
            "repo='fixture'\n[[step]]\nname='done'\nrun='done'\nparser='cargo'\n\
         [[step]]\nname='suite'\nrun='suite'\nparser='cargo'",
        )
        .unwrap(),
    );
    let exec = Script(|spec: &StepSpec, log: &Path, _: &Cancel| {
        std::fs::write(log, "test a ... ok\ntest b ... ignored\n").unwrap();
        StepRun {
            output_incomplete: spec.name == "suite",
            ..pass()
        }
    });
    let first = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(statuses(&first), [StepStatus::Pass, StepStatus::NotRun]);
    assert_eq!((first.tests.passed, first.tests.skipped), (2, 2));
    build.opts.resume = Some(
        crate::plan::resume::Resume::from_run(&serde_json::json!({
            "id":"first","steps":first.steps
        }))
        .unwrap(),
    );
    let retry = Script(|spec: &StepSpec, log: &Path, _: &Cancel| {
        assert_eq!(spec.name, "suite");
        std::fs::write(log, "test a ... ok\ntest b ... ignored\ntest c ... ok\n").unwrap();
        pass()
    });
    let last = build.run::<1>(&retry, &Cancel::default(), |_| {}).summary;
    assert_eq!(last.status, BuildStatus::Pass);
    assert_eq!((last.tests.passed, last.tests.skipped), (3, 2));

    // Without per-step counts, the earlier partial output cannot be
    // separated from the pass. Measure both steps again.
    let mut old = serde_json::json!({"id":"legacy","steps":first.steps,"tests":first.tests});
    for row in old["steps"].as_array_mut().unwrap() {
        row.as_object_mut().unwrap().remove("tests");
    }
    build.opts.resume = Some(crate::plan::resume::Resume::from_run(&old).unwrap());
    let complete = Script(|_: &StepSpec, log: &Path, _: &Cancel| {
        std::fs::write(log, "test final ... ok\n").unwrap();
        pass()
    });
    let last = build
        .run::<1>(&complete, &Cancel::default(), |_| {})
        .summary;
    assert!(last.steps.iter().all(|s| s.carried_from.is_none()));
    assert_eq!((last.tests.passed, last.tests.skipped), (2, 0));
}

#[test]
fn changed_generator_output_invalidates_read_only_checks() {
    let mut build = Build::new(&[
        ("generate", &[]),
        ("check", &["generate"]),
        ("consume", &["check"]),
        ("sibling", &["generate"]),
        ("independent", &[]),
    ]);
    build.opts.keep_going = true;
    let input = build.tmp.path().join("generated");
    std::fs::write(&input, "A").unwrap();
    let accepts = |expected: &str| std::fs::read_to_string(&input).unwrap() == expected;
    assert!(accepts("A"));
    build.opts.resume = Some(
        crate::plan::resume::Resume::from_run(&serde_json::json!({
            "id":"first","steps":[
                {"name":"generate","status":"pass"},
                {"name":"check","status":"pass","unchanged":true},
                {"name":"consume","status":"not-run"},
                {"name":"sibling","status":"pass","unchanged":true},
                {"name":"independent","status":"pass"}
            ]
        }))
        .unwrap(),
    );
    let exec = Script(|spec: &StepSpec, _: &Path, _: &Cancel| {
        let ok = match spec.name.as_str() {
            "generate" => {
                std::fs::write(&input, "B").unwrap();
                true
            }
            "check" | "sibling" => accepts("A"),
            "consume" => accepts("B"),
            other => panic!("unexpected execution of {other}"),
        };
        StepRun {
            exit: Some(i32::from(!ok)),
            ..pass()
        }
    });
    let result = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(result.status, BuildStatus::Fail);
    use StepStatus::{Fail, Pass, Skipped};
    assert_eq!(statuses(&result), [Pass, Fail, Skipped, Fail, Pass]);
    assert_eq!(result.steps[4].carried_from.as_deref(), Some("first"));
}

#[test]
fn reuse_dir_expands_from_top_level_env_and_omits_when_unset() {
    let recipe = Recipe::parse(
        r#"
repo = "demo"

[env]
CACHE = "${HGL_AI_REUSE_DIR}"

[[step]]
name = "inherited"
run = "tests/check"

[[step]]
name = "overridden"
run = "tests/check"
env = { CACHE = "plain" }

[[step]]
name = "step-opt-in"
run = "tests/check"
env = { CACHE = "plain", OTHER = "$HGL_AI_REUSE_DIR" }
"#,
    )
    .unwrap();
    let get = |env: &[(String, String)], key: &str| {
        env.iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };

    // Without a reuse store (e.g. non-Unix), unset HGL_AI_REUSE_DIR entries are omitted
    // rather than passed literally.
    let without = Build::from_recipe(recipe.clone());
    let seen = std::sync::Mutex::new(std::collections::BTreeMap::new());
    let exec = Script(|spec: &StepSpec, _: &Path, _: &Cancel| {
        seen.lock().unwrap().insert(
            spec.name.clone(),
            (
                get(&spec.env, "HGL_AI_REUSE_DIR"),
                get(&spec.env, "CACHE"),
                get(&spec.env, "OTHER"),
            ),
        );
        pass()
    });
    let summary = without.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(summary.status, BuildStatus::Pass);
    let seen = seen.into_inner().unwrap();
    assert_eq!(seen["inherited"], (None, None, None));
    assert_eq!(seen["overridden"], (None, Some("plain".into()), None));
    assert_eq!(seen["step-opt-in"], (None, Some("plain".into()), None));

    // With a reuse store on Unix, top-level [env] opts in steps that do not override it.
    #[cfg(unix)]
    {
        let mut with_store = Build::from_recipe(recipe);
        with_store.opts.reuse = Some(crate::lane::reuse::Store::new(
            with_store.tmp.path(),
            60,
            "demo",
            &serde_json::json!({"kind": "release", "purpose": "ready"}),
            &serde_json::json!({"repo": "demo", "purpose": "ready"}),
        ));
        let seen = std::sync::Mutex::new(std::collections::BTreeMap::new());
        let exec = Script(|spec: &StepSpec, _: &Path, _: &Cancel| {
            seen.lock().unwrap().insert(
                spec.name.clone(),
                (
                    get(&spec.env, "HGL_AI_REUSE_DIR"),
                    get(&spec.env, "CACHE"),
                    get(&spec.env, "OTHER"),
                    spec.reuse.is_some(),
                ),
            );
            pass()
        });
        let summary = with_store
            .run::<1>(&exec, &Cancel::default(), |_| {})
            .summary;
        assert_eq!(summary.status, BuildStatus::Pass);
        let seen = seen.into_inner().unwrap();
        let (dir, cache, other, has_view) = &seen["inherited"];
        assert!(dir.as_deref().is_some_and(|p| p.ends_with("/reuse")));
        assert_eq!(cache, dir);
        assert_eq!(other, &None);
        assert!(has_view);
        assert_eq!(
            seen["overridden"],
            (None, Some("plain".into()), None, false)
        );
        let (dir, cache, other, has_view) = &seen["step-opt-in"];
        assert!(dir.as_deref().is_some_and(|p| p.ends_with("/reuse")));
        assert_eq!(cache.as_deref(), Some("plain"));
        assert_eq!(other, dir);
        assert!(has_view);
    }
}

#[test]
fn unpooled_drive_does_not_rerun_serial_job_resolution() {
    struct LocalKind<F>(F);
    impl<F: Fn(&StepSpec, &Path, &Cancel) -> StepRun + Send + Sync> Executor for LocalKind<F> {
        fn platform(&self) -> Platform {
            Platform::current().unwrap_or(Platform::Linux)
        }
        fn kind(&self) -> &'static str {
            "local"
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
        fn run_step(&self, _: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun {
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
        ) -> crate::exec::Collected {
            Default::default()
        }
    }

    let mut build = Build::new(&[("unresolved", &[]), ("resolved", &[]), ("large", &[])]);
    build.recipe.steps[0].jobs = None;
    build.recipe.steps[1].jobs = Some(4);
    build.recipe.steps[2].jobs = Some(1024);
    let env_jobs = std::sync::Mutex::new(std::collections::BTreeMap::new());
    let exec = LocalKind(|spec: &StepSpec, _: &Path, _: &Cancel| {
        let cargo = spec
            .env
            .iter()
            .rev()
            .find(|(k, _)| k == "CARGO_BUILD_JOBS")
            .map(|(_, v)| v.clone());
        env_jobs.lock().unwrap().insert(spec.name.clone(), cargo);
        pass()
    });
    let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(summary.status, BuildStatus::Pass);
    assert_eq!(summary.steps[0].jobs, None);
    assert_eq!(summary.steps[1].jobs, Some(4));
    assert_eq!(summary.steps[2].jobs, Some(1024));
    let env_jobs = env_jobs.into_inner().unwrap();
    assert_eq!(env_jobs["unresolved"], None);
    assert_eq!(env_jobs["resolved"].as_deref(), Some("4"));
    assert_eq!(env_jobs["large"].as_deref(), Some("1024"));
}
