use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::{Driven, Meta, Options, drive_at_width};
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
    fn prepare(&self, _: &Checkout) -> Result<Workspace, Prep> {
        unreachable!()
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
        _: &Path,
        _: &Cancel,
    ) -> Vec<PathBuf> {
        Vec::new()
    }
    fn git(&self, _: &str, args: &[&str]) -> Result<Out, HostError> {
        if args.first() == Some(&"show") {
            return Ok(Out {
                ok: true,
                code: Some(0),
                stdout: format!("{} {}\n", "a".repeat(40), "c".repeat(40)),
                stderr: String::new(),
            });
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
        let tmp = tempfile::tempdir().unwrap();
        let opts = Options {
            log_dir: tmp.path().join("logs"),
            ..Default::default()
        };
        Self {
            tmp,
            recipe: Recipe::parse(&text).unwrap(),
            opts,
        }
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
            &Meta::default(),
            &self.opts,
            cancel,
            &mut progress,
        )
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
    let exec = Script(|step: &StepSpec, _: &Path, cancel: &Cancel| {
        match step.name.as_str() {
            "failure" => {
                busy.wait();
                finished.wait();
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
