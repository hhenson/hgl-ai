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
    fn provision_hgraph_sdk(
        &self,
        _: &Workspace,
        _: &Recipe,
        _: &Options,
        _: Option<&str>,
        cancel: &Cancel,
    ) -> Result<Option<(String, String)>, String> {
        cancel.cancel();
        Err("stopped".into())
    }
    fn sdk(&self, name: &str) -> Option<String> {
        matches!(name, "hgraph-sdks" | "hgraph-deps").then(|| name.to_owned())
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
    fn cxx_store(
        &self,
        _: &Workspace,
        repo: &str,
        url: &str,
        _: &Cancel,
    ) -> Option<crate::exec::CxxStore> {
        let mut store = crate::exec::CxxStore::new(Path::new(url), repo, 1 << 20);
        store.seed = store
            .select(&format!("{} {}", "b".repeat(40), "c".repeat(40)))
            .unwrap();
        Some(store)
    }
    fn stage_ccache(
        &self,
        ws: &Workspace,
        source: &crate::recipe::Source,
        _: &Path,
        _: &Cancel,
    ) -> Option<crate::exec::CxxTools> {
        let root = Path::new(&ws.tmp);
        std::fs::create_dir(root.join(&source.name)).unwrap();
        (source.name != "unavailable").then(|| crate::exec::CxxTools {
            launcher: root.join("launcher"),
            ccache: root.join("ccache"),
        })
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
        // The prepared base's root tree (hgl-ai#2932).
        let base = "b".repeat(40);
        if args.contains(&"show") && args.contains(&base.as_str()) {
            return answer(0, format!("{base} {}\n", "d".repeat(40)));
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
        let builder_job = matches!(self.opts.sdk_authority, super::SdkAuthority::Current);
        let ws = Workspace {
            src: path.clone(),
            build: path.clone(),
            job: builder_job.then(|| path.clone()),
            tmp: path,
            clone: None,
            base_sha: None,
            slot: false,
        };
        drive_at_width::<WIDTH>(
            exec,
            &ws,
            &self.recipe,
            &Meta {
                builder_job,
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

#[test]
fn ccache_counts_only_its_step_and_skips_provisioning_for_cold_and_nightly() {
    let recipe = Recipe::parse(include_str!("../../tests/fixtures/ccache.toml")).unwrap();
    let shared = &recipe.steps[0];
    assert!(shared.applies(Platform::Linux) && shared.applies(Platform::Windows));
    for (trigger, cold, available) in [
        (Trigger::Full, false, true),
        (Trigger::Full, true, true),
        (Trigger::Nightly, false, true),
        (Trigger::ReleaseTag, false, true),
        (Trigger::Full, false, false),
    ] {
        let mut b = Build::from_recipe(recipe.clone());
        let root = b.tmp.path();
        let source = if available {
            "ccache-linux"
        } else {
            "unavailable"
        };
        // Two tool archives must still use the same writable directory.
        let mut other = b.recipe.sources[0].clone();
        other.name = "alternate".into();
        b.recipe.sources.push(other);
        b.recipe.steps[0].cxx_cache.as_mut().unwrap().source = "alternate".into();
        b.recipe.sources[0].name = source.into();
        b.recipe.steps[1].cxx_cache.as_mut().unwrap().source = source.into();
        b.recipe.validate().unwrap();
        let stage = !cold && matches!(trigger, Trigger::Full);
        b.opts.trigger = trigger;
        b.opts.sdk_authority = super::SdkAuthority::Current;
        for key in [
            "CCACHE_REMOTE_STORAGE",
            "CCACHE_NOSTATS",
            "CCACHE_SLOPPINESS",
        ] {
            b.opts.env.push((key.into(), "unexpected".into()));
        }
        if cold {
            b.opts.env.push(("HGL_AI_BUILD_COLD".into(), "1".into()));
        }
        let ex = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
            let var = |key: &str| {
                step.env
                    .iter()
                    .rev()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.as_str())
            };
            assert_eq!(var("CCACHE_REMOTE_STORAGE"), None);
            assert_eq!(var("CCACHE_NOSTATS"), None);
            assert_eq!(var("CCACHE_SLOPPINESS"), None);
            if stage && (available || step.name == "runtime-plain") {
                assert_eq!(var("CCACHE_COMPILERCHECK"), Some("content"));
                assert_eq!(var("CCACHE_BASEDIR"), None);
                assert_eq!(var("CCACHE_DIR"), root.join("ccache").to_str());
                assert_eq!(var("CCACHE_MAXSIZE"), Some("32G"));
                let log = Path::new(var("CCACHE_STATSLOG").unwrap());
                std::fs::create_dir(log.parent().unwrap()).unwrap();
                if step.name == "sdk-sanitize" {
                    assert_eq!(var("CCACHE_NAMESPACE"), Some("demo:sanitize"));
                    assert_eq!(var("CXX"), root.join("launcher").to_str());
                    assert_eq!(var("HGL_AI_REAL_CXX"), Some("g++-15"));
                    std::fs::write(log, "# a\ndirect_cache_hit\n# b\npreprocessed_cache_hit\n# c\ncache_miss\ndirect_cache_miss\n# d\nunsupported_code_directive\n").unwrap();
                } else {
                    assert_eq!(var("CCACHE_NAMESPACE"), Some("demo:plain"));
                    assert_eq!(
                        var("CMAKE_CXX_COMPILER_LAUNCHER"),
                        root.join("launcher").to_str()
                    );
                    std::fs::write(log, "# a\ncache_miss\n").unwrap();
                }
            } else {
                assert_eq!(var("CCACHE_DISABLE"), Some("1"));
                assert_eq!(var("CXX"), Some("g++-15"));
                assert_eq!(var("CCACHE_DIR"), None);
                if step.name == shared.name {
                    assert_eq!(var("CMAKE_CXX_COMPILER_LAUNCHER"), Some(""));
                    let body = crate::exec::ssh::Dialect::PowerShell.step_body(
                        ".",
                        &step.env,
                        &step.script,
                    );
                    assert!(body.contains("$env:CMAKE_CXX_COMPILER_LAUNCHER = ''"));
                }
            }
            pass()
        });
        let s = b.run::<1>(&ex, &Cancel::default(), |_| {}).summary;
        assert_eq!(s.status, BuildStatus::Pass);
        assert_eq!(root.join(source).exists(), stage);
        assert_eq!(root.join("alternate").exists(), stage);
        assert!(!root.join("ccache-macos").exists());
        let text = crate::summary::render(&s);
        assert_eq!(text.contains("ccache 0/1 (0%)"), stage);
        assert_eq!(
            text.contains("ccache 2/3 (66%) 1 uncacheable"),
            stage && available
        );
    }
}

#[test]
fn only_an_active_build_passing_every_selected_cache_step_can_seed() {
    let recipe = Recipe::parse(include_str!("../../tests/fixtures/ccache.toml")).unwrap();
    let lane = tempfile::tempdir().unwrap();
    for (active, fails, seeded) in [
        (false, false, false),
        (true, true, false),
        (true, false, false),
        (false, false, true),
    ] {
        let mut b = Build::from_recipe(recipe.clone());
        b.opts.gate = true;
        b.opts.sdk_authority = super::SdkAuthority::Current;
        b.opts.cxx_origin = Some(super::CxxOrigin {
            url: lane.path().display().to_string(),
            active,
        });
        let cache = b.tmp.path().join("ccache");
        let ex = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
            assert_eq!(step.cxx_seed.is_some(), seeded);
            assert_eq!(
                step.env.iter().any(|(k, _)| k == "CCACHE_REMOTE_STORAGE"),
                seeded
            );
            std::fs::create_dir_all(&cache).unwrap();
            std::fs::write(cache.join("object"), "data").unwrap();
            let scratch = step.scratch.as_deref().unwrap();
            std::fs::create_dir_all(scratch).unwrap();
            if seeded && step.name == "sdk-sanitize" {
                // Exactly 16 MiB of hits. Ambiguity must cost no data bytes.
                let hits = "# ordinary.cpp\ndirect_cache_hit\n".repeat(1 << 19);
                assert_eq!(hits.len(), 16 << 20);
                std::fs::write(Path::new(scratch).join("ccache.stats"), hits).unwrap();
                std::fs::create_dir(Path::new(scratch).join("ccache.stats.ambiguous")).unwrap();
                return pass();
            }
            // A larger per-bypass marker would lose the entire summary,
            // including the seed, to the 16 MiB log limit.
            let calls = if seeded && step.name == "runtime-plain" {
                700_000
            } else {
                1
            };
            std::fs::write(
                Path::new(scratch).join("ccache.stats"),
                "#\0:exp\n".repeat(calls),
            )
            .unwrap();
            if fails && step.name == "sdk-sanitize" {
                return StepRun {
                    exit: Some(2),
                    ..Default::default()
                };
            }
            pass()
        });
        let log = b.tmp.path().join("builder.log");
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(std::fs::File::create(&log).unwrap())
            .finish();
        let s = tracing::subscriber::with_default(subscriber, || {
            b.run::<1>(&ex, &Cancel::default(), |_| {}).summary
        });
        let log = std::fs::read_to_string(log).unwrap();
        assert_eq!(
            log.contains("passed build gave no C++ cache candidate"),
            !active && !fails
        );
        assert_eq!(
            log.contains("recipe key and revision not confirmed active"),
            !active && !fails
        );
        assert_eq!(s.status == BuildStatus::Fail, fails);
        assert_eq!(cache.exists(), !active || fails);
        if seeded {
            let stats = s.steps[0].cxx_cache.as_ref().unwrap();
            assert_eq!(stats.seed.as_deref(), Some("b".repeat(40).as_str()));
            assert_eq!(stats.uncacheable, 700_000);
            assert_eq!(stats.breakdown.as_ref().unwrap().explicit_pch, 700_000);
            let full = s.steps[1].cxx_cache.as_ref().unwrap();
            assert_eq!(full.seed, stats.seed);
            assert_eq!((full.hits, full.misses, full.uncacheable), (1 << 19, 0, 0));
            assert_eq!(full.breakdown, None);
        }
        assert_eq!(
            crate::summary::render(&s).contains(&format!(
                "ccache 0/0 700000 uncacheable (explicit PCH 700000, implicit PCH 0, other bypass 0, ccache 0) selected seed {}",
                "b".repeat(40)
            )),
            seeded
        );
    }
    crate::exec::CxxStore::new(lane.path(), "demo", 0)
        .select(&format!("{} {}", "b".repeat(40), "c".repeat(40)))
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn deps_only_steps_recheck_the_selected_sdk() {
    let b = Build::new(&[("consumer", &["sdk:hgraph-deps"])]);
    let ex = Script(|_: &StepSpec, _: &Path, _: &Cancel| -> StepRun { panic!("step started") });
    let ctx = super::StepContext {
        seed: None,
        cxx_tools: Default::default(),
        started: tokio::time::Instant::now().into_std(),
        build_stop: &Cancel::default(),
        tree: None,
        selected_sdk: Some(("1.2.3".into(), "a".repeat(40))),
        builder_job: false,
        exec: &ex,
        ws: &Workspace {
            src: String::new(),
            build: String::new(),
            tmp: String::new(),
            job: None,
            clone: None,
            base_sha: None,
            slot: false,
        },
        recipe: &b.recipe,
        opts: &b.opts,
        build_env: Vec::new(),
        mirrors: Default::default(),
        changed: Default::default(),
        cargo_root: String::new(),
        scratch_root: String::new(),
    };
    assert!(
        matches!(ctx.prepare(0,&b.recipe.steps[0]),Err(HostError::Failed(why)) if why.contains("no longer marked"))
    );
}

#[test]
fn cancellation_during_provisioning_stops_the_build() {
    let mut b = Build::new(&[("sdk", &["sdk:hgraph-sdks"])]);
    b.opts.sdk_authority = super::SdkAuthority::Current;
    let ex = Script(|_: &StepSpec, _: &Path, _: &Cancel| -> StepRun { panic!("step started") });
    let s = b.run::<1>(&ex, &Cancel::default(), |_| {}).summary;
    assert_eq!(s.status, BuildStatus::Stopped);
    assert_eq!(statuses(&s), [StepStatus::Stopped]);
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

#[test]
fn projected_gate_steps_compare_against_the_prepared_base() {
    let recipe = Recipe::parse(include_str!("../../../../recipes/hgl-ai.toml")).unwrap();
    let mut build = Build::from_recipe(recipe);
    let path = build.tmp.path().display().to_string();
    let mut ws = Workspace {
        src: path.clone(),
        build: path.clone(),
        tmp: path.clone(),
        job: Some(path),
        clone: None,
        base_sha: None,
        slot: false,
    };
    let key = "HGL_AI_STRUCTURE_BASE";
    assert!(!super::build_env("gate", &ws).iter().any(|(k, _)| k == key));

    let projected = "b".repeat(40);
    ws.base_sha = Some(projected.clone());
    build.opts.env = super::build_env("gate", &ws);
    build.opts.gate = true;
    build.opts.trigger = Trigger::PullRequest {
        base: ws.base_sha.clone(),
        full: true,
    };
    build.opts.only = Some(["structure", "v3", "v3-hub"].map(String::from).to_vec());
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        let mut bases = step.env.iter().filter(|(k, _)| k == key).map(|(_, v)| v);
        assert_eq!(bases.next(), Some(&projected), "{}", step.name);
        assert_eq!(bases.next(), None);
        pass()
    });
    let meta = Meta {
        builder_job: true,
        head: Some("a".repeat(40)),
        base_sha: ws.base_sha.clone(),
        ..Default::default()
    };
    let done = super::drive(
        &exec,
        &ws,
        &build.recipe,
        &meta,
        &build.opts,
        &Cancel::default(),
        &mut |_| {},
    );
    assert_eq!(statuses(&done.summary), [StepStatus::Pass; 3]);
    // The verdict names both trees that those comparisons read (hgl-ai#2932).
    let verdict = hgl_ai_proto::build::VerdictValue::of(&done.summary).unwrap();
    assert_eq!(verdict.tree, Some("c".repeat(40)));
    assert_eq!(verdict.base_tree, Some("d".repeat(40)));
}

#[test]
fn unbased_iterations_still_run_gates_with_a_fallback() {
    let mut recipe = Recipe::parse(include_str!("../../../../recipes/hgl-ai.toml")).unwrap();
    recipe
        .steps
        .retain(|s| matches!(s.name.as_str(), "structure" | "v3" | "v3-hub"));
    assert!(recipe.steps.iter().all(|s| s.requires_base()));
    let mut build = Build::from_recipe(recipe);
    build.opts.trigger = Trigger::PullRequest {
        base: None,
        full: false,
    };
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        assert!(!step.env.iter().any(|(k, _)| k == "HGL_AI_STRUCTURE_BASE"));
        pass()
    });
    let done = build.run::<1>(&exec, &Cancel::default(), |_| {});
    assert_eq!(statuses(&done.summary), [StepStatus::Pass; 3]);
}

#[test]
fn a_marked_step_gets_the_prepared_base_or_the_local_pr_base() {
    let mut build = Build::new(&[("compare", &[])]);
    let env = &mut build.recipe.steps[0].env;
    env.insert("HGL_AI_REQUIRES_BASE".into(), "1".into());
    env.insert("HGL_AI_BASE_SHA".into(), "forged".into());
    build
        .opts
        .env
        .push(("hgl_ai_base_sha".into(), "stale".into()));
    let path = build.tmp.path().display().to_string();
    let prepared = "a".repeat(40);
    let local = "b".repeat(40);
    let pr = |base| Trigger::PullRequest { base, full: true };
    for (base_sha, trigger, expected) in [
        (Some(prepared.clone()), Trigger::Manual, prepared.as_str()),
        (None, pr(Some(local.clone())), local.as_str()),
        (None, pr(None), "none"),
        (None, pr(Some("main".into())), "none"),
    ] {
        build.opts.trigger = trigger;
        let ws = Workspace {
            src: path.clone(),
            build: path.clone(),
            tmp: path.clone(),
            job: None,
            clone: None,
            base_sha,
            slot: false,
        };
        let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
            let mut bases = step
                .env
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case("HGL_AI_BASE_SHA"))
                .map(|(_, value)| value.as_str());
            assert_eq!(bases.next(), Some(expected));
            assert_eq!(bases.next(), None);
            pass()
        });
        let done = super::drive(
            &exec,
            &ws,
            &build.recipe,
            &Meta::default(),
            &build.opts,
            &Cancel::default(),
            &mut |_| {},
        );
        assert_eq!(statuses(&done.summary), [StepStatus::Pass]);
    }
}

#[test]
fn only_implicit_iteration_skips_a_comparison_without_a_base() {
    let mut build = Build::new(&[("compare", &[]), ("ordinary", &[])]);
    let step = &mut build.recipe.steps[0];
    step.env.insert("HGL_AI_REQUIRES_BASE".into(), "1".into());
    step.paths = Some(vec!["src/**".into()]);
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
    let run = |build: &Build| statuses(&build.run::<1>(&exec, &Cancel::default(), |_| {}).summary);
    use StepStatus::{Pass, Skipped};
    build.opts.trigger = Trigger::PullRequest {
        base: None,
        full: false,
    };
    let iteration = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(statuses(&iteration), [Skipped, Pass]);
    assert_eq!(
        iteration.steps[0].reason.as_deref(),
        Some("iteration build has no comparison base")
    );
    build.opts.gate = true;
    assert_eq!(run(&build), [Pass, Pass]);
    build.opts.gate = false;
    build.opts.gate_rerun = true;
    assert_eq!(run(&build), [Pass, Pass]);
    build.opts.gate_rerun = false;
    build.opts.only = Some(vec!["compare".into()]);
    assert_eq!(run(&build), [Pass]);
    build.opts.only = None;
    build.opts.trigger = Trigger::PullRequest {
        base: Some("invalid".into()),
        full: false,
    };
    assert_eq!(run(&build), [Pass, Pass]);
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
    for (gate, gate_rerun) in [(false, false), (true, false), (false, true)] {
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
            gate_rerun,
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
        let test = if gate || gate_rerun {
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
        let want = if gate || gate_rerun { None } else { Some(2) };
        assert_eq!(counts, [None, want, None], "gate {gate}");
        assert_eq!(s.narrowed(), !(gate || gate_rerun));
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
fn two_drives_keep_the_interrupted_steps_and_independent_logs() {
    use crate::{log, store};
    use hgl_ai_proto::build::{VerdictValue, VerdictWord};

    let build = Build::new(&[("unit", &[]), ("check", &["unit"])]);
    let root = &build.opts.log_dir;
    let job = crate::admit::tests::job("20261201-123456-aaaaaa");
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(root.join("request.json"), serde_json::to_vec(&job).unwrap()).unwrap();
    let meta = Meta {
        id: job.id.clone(),
        repo: job.repo.clone(),
        host: "builder".into(),
        builder_job: true,
        requester: Some(job.requester.clone()),
        head: Some(job.head.clone()),
        base_sha: Some("b".repeat(40)),
        ..Default::default()
    };
    let path = build.tmp.path().display().to_string();
    let ws = Workspace {
        src: path.clone(),
        build: path.clone(),
        tmp: path,
        job: None,
        clone: None,
        base_sha: meta.base_sha.clone(),
        slot: false,
    };
    let saved = || store::saved_progress(root, &job, &meta.host, 7).unwrap();
    let mut hub = None;
    let mut checkpoint = |s: &Summary| {
        store::write_builder_progress(root, s, 7).unwrap();
        // A restart on either side of the progress put sees this delivery's
        // complete snapshot. A different generation cannot recover it.
        assert_eq!(saved(), *s);
        assert!(store::saved_progress(root, &job, &meta.host, 8).is_none());
        if let Some(previous) = &hub {
            assert_eq!(store::recover_progress(root, previous, 7).as_ref(), Some(s));
        }
        let bytes = serde_json::to_vec(&crate::summary::bounded(s)).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains(&*s.log_dir));
        hub = Some(serde_json::from_slice::<Summary>(&bytes).unwrap());
        let current = hub.as_ref().unwrap();
        assert_eq!(current.previous_attempts, s.previous_attempts);
        assert_eq!(store::recover_progress(root, current, 7).as_ref(), Some(s));
    };
    for n in [1, 2] {
        let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
            std::fs::write(log, format!("drive {n}")).unwrap();
            if n == 1 && step.name == "check" {
                StepRun {
                    unreachable: true,
                    ..Default::default()
                }
            } else {
                pass()
            }
        });
        let opts = Options {
            gate: true,
            log_dir: log::attempt_dir(root, n),
            ..Default::default()
        };
        let mut initial = super::start(&meta, &exec, root, BuildStatus::Running);
        if n == 1 {
            initial.attempt = Some(1);
            initial.started_at = "20261201T123456Z".into();
        } else {
            super::next_attempt(&mut initial, &saved(), "20261201T123500Z");
        }
        checkpoint(&initial);
        let driven = super::drive_started::<1>(
            &exec,
            &ws,
            &build.recipe,
            &meta,
            &opts,
            &Cancel::default(),
            initial,
            &mut checkpoint,
        );
        assert_eq!(driven.unreachable, n == 1);
        if n == 1 {
            let partial = super::interrupted(driven.summary, "20261201T123459Z".into());
            checkpoint(&partial);
            assert_eq!(statuses(&saved()), [StepStatus::Pass, StepStatus::Stopped]);
            assert!(!saved().status.is_final());
            continue;
        }
        let result = driven.summary;
        assert_eq!(result.attempt, Some(2));
        assert_eq!(result.previous_attempts.len(), 1);
        let first = &result.previous_attempts[0];
        assert_eq!(first.number, 1);
        assert_eq!(first.started_at, "20261201T123456Z");
        assert_eq!(first.ended_at, "20261201T123459Z");
        assert_eq!(first.tree, Some("c".repeat(40)));
        assert_eq!(first.steps[1].status, StepStatus::Stopped);
        assert_eq!(first.steps[1].log_bytes, Some(7));
        assert_eq!(statuses(&result), [StepStatus::Pass; 2]);
        assert_eq!(VerdictValue::of(&result).unwrap().word, VerdictWord::Pass);
        assert!(result.ran_full());
        assert_eq!(
            log::read(root, &result, Some("unit"), None).unwrap(),
            b"drive 2"
        );
        assert_eq!(
            log::read(root, &result, Some("attempt-1/unit"), None).unwrap(),
            b"drive 1"
        );
        assert!(log::read(root, &result, Some("attempt-1/../unit"), None).is_err());
        assert!(log::read(root, &result, Some("attempt-3/unit"), None).is_err());

        let mut later = result.clone();
        for _ in 3..=4 {
            let mut fresh = super::start(&meta, &exec, root, BuildStatus::Running);
            super::next_attempt(&mut fresh, &later, "20261201T123501Z");
            later = fresh;
        }
        store::write_builder_progress(root, &later, 7).unwrap();
        assert_eq!(crate::summary::bounded(&later).previous_attempts.len(), 2);
        assert_eq!(
            log::read(root, &saved(), Some("attempt-1/unit"), None).unwrap(),
            b"drive 1"
        );

        // Interrupt the two-file final save after summary.json commits.
        let tmp = root.join("status.json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        assert!(store::write_builder_final(root, &result, 7).is_err());
        let recovered = store::saved_builder_result(root, &job.id, Some(7)).unwrap();
        assert_eq!(recovered, result);
        std::fs::remove_dir(tmp).unwrap();
        store::write_builder_final(root, &recovered, 7).unwrap();
        assert_eq!(store::read_status(root), Some(result));
    }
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
fn cargo_retry_dispatches_the_failed_target_and_keeps_the_result() {
    use crate::driver::test_retry::{MODE, TARGETS};

    let first = concat!(
        r#"{"reason":"compiler-artifact","package_id":"path+file:///work#core@1.0.0","target":{"kind":["test"],"name":"lists"},"executable":"target/lists"}"#,
        "\n",
        r#"{"reason":"build-finished","success":true}"#,
        "\nRunning tests/lists.rs (target/lists)\ntest result: FAILED.\n",
        "error: test failed, to rerun pass `-p core --test lists`\n",
    );
    for second in [0, 101] {
        let mut build = Build::new(&[("suite", &[])]);
        build.recipe.steps[0].env.insert(MODE.into(), "1".into());
        build.recipe.steps[0].parser = crate::recipe::ParserKind::Cargo;
        let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
            let targets = step.env.iter().find(|(key, _)| key == TARGETS);
            let exit = if log.with_file_name("suite@first.log").exists() {
                assert_eq!(targets.map(|(_, v)| v.as_str()), Some("core:lists"));
                second
            } else {
                assert!(targets.is_none());
                std::fs::write(log, first).unwrap();
                101
            };
            StepRun {
                exit: Some(exit),
                ..Default::default()
            }
        });
        let run = build.run::<1>(&exec, &Cancel::default(), |_| {});
        let row = &run.summary.steps[0];
        assert_eq!(row.exit, Some(second));
        assert_eq!(row.flaky, second == 0);
        assert!(row.first_attempt.is_some());
    }
}

#[test]
fn compiler_gate_does_not_start_workspace_tests_after_a_list_failure() {
    use std::sync::atomic::{AtomicBool, Ordering};

    for trigger in [
        Trigger::PullRequest {
            base: None,
            full: true,
        },
        Trigger::ReleaseTag,
        Trigger::Nightly,
    ] {
        let mut build = Build::from_recipe(super::compiler_recipe());
        build.opts.gate = true;
        build.opts.trigger = trigger;
        let checked = AtomicBool::new(false);
        let exec = Script(
            |step: &StepSpec, _: &Path, _: &Cancel| match step.name.as_str() {
                "check-lists" => {
                    checked.store(true, Ordering::SeqCst);
                    StepRun {
                        exit: Some(1),
                        ..Default::default()
                    }
                }
                "test" | "test-full" => panic!("workspace tests started after a list failure"),
                _ => pass(),
            },
        );
        let done = build.run::<1>(&exec, &Cancel::default(), |_| {});
        assert!(checked.load(Ordering::SeqCst));
        assert_eq!(done.summary.status, BuildStatus::Fail);
    }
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

/// hgl-ai#2146: the driver emits the local-run wording for a missing SDK unless it is
/// a builder job, and `missing_sdk()` reads only the builder-job wording.
#[test]
fn a_missing_sdk_reason_follows_the_job() {
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| -> StepRun { panic!("step started") });
    let local = Build::new(&[("missing", &["sdk:absent"])]);
    let summary = local.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(summary.status, BuildStatus::NotRun);
    let reason = summary.steps[0].reason.as_deref().unwrap();
    assert_eq!(
        reason,
        "needs sdk:absent: send the build to a builder (`--platform PLATFORM` or `hgl-ai build gate`)"
    );
    assert_eq!(crate::request::missing_sdk(reason), None);

    let mut job = Build::new(&[("missing", &["sdk:absent"])]);
    job.opts.sdk_authority = super::SdkAuthority::Current;
    let summary = job.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(summary.status, BuildStatus::NotRun);
    let reason = summary.steps[0].reason.as_deref().unwrap();
    assert_eq!(
        reason,
        "needs sdk:absent: set its prefix in [builder.sdk] of this host"
    );
    assert_eq!(crate::request::missing_sdk(reason), Some("absent"));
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
        s.parallel_safe = true;
        s.memcap_gb = Some(cap);
        s.memory_per_job_mib = Some(cap as u32 * 1024);
        s.cargo_group = group.map(str::to_owned);
    }
    b.opts.admission = Some(host.build());
    b
}

/// hgl-ai#3051: a step's caps go without a share of the host only where the pool counted
/// the step; a recipe cannot claim it.
#[test]
fn only_a_pooled_step_is_marked_as_admitted() {
    let host = super::admission::Host::new(8 << 30, 8, true);
    for pooled in [true, false] {
        let mut build = pooled_build(&host, &[("a", 1, None)]);
        if !pooled {
            build.opts.admission = None;
        }
        let forged = (super::POOLED_ENV.to_owned(), "forged".to_owned());
        build.recipe.env.extend([forged]);
        let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
            let marks: Vec<_> = step
                .env
                .iter()
                .filter(|(k, _)| k == super::POOLED_ENV)
                .map(|(_, v)| v.as_str())
                .collect();
            assert_eq!(marks, if pooled { vec!["1"] } else { vec![] });
            pass()
        });
        let done = build.run::<1>(&exec, &Cancel::default(), |_| {});
        assert_eq!(statuses(&done.summary), [StepStatus::Pass]);
    }
}

#[test]
fn only_dispatchable_waiters_can_hold_up_other_builds() {
    for (group, busy, peer_can_start) in [
        ("default", 0, true), // the backfill takes the waiter's group
        ("lint", 7, true),    // the backfill takes the last slot
        ("lint", 0, false),   // the waiter is still first in line
    ] {
        let mut host = super::admission::Host::new((12 + busy) << 30, 32, true);
        let _clock = host.script_clock();
        let peer = host.build().client(|| {});
        let mut held = peer.take(8 << 30, false);
        let mut steps = ["a", "b", "c", "d", "e", "f", "g"]
            .into_iter()
            .take(busy as usize)
            .map(|name| (name, 1, Some(name)))
            .collect::<Vec<_>>();
        steps.extend([("large", 8, None), ("backfill", 4, Some(group))]);
        let build = pooled_build(&host, &steps);
        let release = Gate::new();
        let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
            if step.name.len() == 1 {
                release.wait();
            }
            pass()
        });
        let mut observed = None;
        let result = build.run::<1>(&exec, &Cancel::default(), |s| {
            if held.is_some() && s.steps.iter().any(|st| st.name == "backfill") {
                // The large step now fits, but can it actually dispatch?
                drop(held.take());
                observed = Some(peer.take(8 << 30, false).is_some());
                for _ in 0..busy {
                    release.open();
                }
            }
        });
        assert_eq!(observed, Some(peer_can_start), "{group}, {busy} busy");
        assert_eq!(
            statuses(&result.summary),
            vec![StepStatus::Pass; steps.len()]
        );
    }
}

/// hgl-ai#2904: a build waiting at the step pool shows what holds its step and
/// the pool's charged and resident bytes, and drops the wait once it starts.
#[test]
fn a_waiting_step_shows_what_holds_it_until_it_starts() {
    let host = super::admission::Host::new(12 << 30, 32, true);
    let peer = host.build().client(|| {});
    let mut held = peer.take(8 << 30, false);
    let build = pooled_build(&host, &[("large", 8, None)]);
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
    let mut seen = Vec::new();
    let result = build.run::<1>(&exec, &Cancel::default(), |s| {
        seen.push(s.admission.clone());
        if s.admission.is_some() {
            drop(held.take());
        }
    });
    let wait = seen
        .iter()
        .flatten()
        .next()
        .expect("progress showed the wait");
    assert_eq!(wait.step, "large");
    assert_eq!(wait.reason, hgl_ai_proto::build::AdmissionBlock::MemoryPool);
    assert_eq!(
        (
            wait.request_bytes,
            wait.pool_bytes,
            wait.charged_bytes,
            wait.available_bytes
        ),
        (8 << 30, 12 << 30, Some(8 << 30), Some(4 << 30))
    );
    assert_eq!(seen.iter().flatten().count(), 1, "one record per change");
    assert_eq!(seen.last(), Some(&None));
    assert_eq!(result.summary.admission, None);
    assert_eq!(statuses(&result.summary), [StepStatus::Pass]);
}

/// hgl-ai#3066 (owner, 22 December 2026): "critical so we can fix manually when
/// something is not working as expected". A file that cannot be used changes nothing;
/// the next good one starts the waiting step in the same process.
#[test]
fn a_step_held_by_a_figure_starts_once_the_file_changes() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    let write = |backfill, growth| {
        let mut cfg = hgl_ai_config::Config::new("lab1");
        cfg.builder.step_memory_gib = Some(12);
        cfg.builder.step_reserve_gib = Some(0);
        cfg.builder.step_backfill_seconds = Some(backfill);
        let text = toml::to_string(&cfg).unwrap();
        let text = text.replace(
            "[builder]",
            &format!("[builder]\nstep_growth_percent = {growth}"),
        );
        std::fs::write(&file, text).unwrap();
    };
    write(120, 25);
    let mut host = super::admission::Host::new(12 << 30, 32, true);
    let time = host.script_clock();
    host.follow(&file);
    let peer = host.build().client(|| {});
    let running = peer.take(6 << 30, false).unwrap();
    assert!(peer.take(8 << 30, true).is_none());
    time(120);
    // It fits beside the running step, but the older request holds it back.
    let build = pooled_build(&host, &[("held", 4, None)]);
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
    let mut seen = Vec::new();
    let result = build.run::<1>(&exec, &Cancel::default(), |s| {
        let Some(wait) = &s.admission else { return };
        assert_eq!(wait.reason, hgl_ai_proto::build::AdmissionBlock::Backfill);
        seen.push(wait.figures.clone().unwrap());
        match seen.len() {
            1 => write(0, 101),
            _ => write(0, 25),
        }
    });
    assert_eq!(statuses(&result.summary), [StepStatus::Pass]);
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen[0].contains("step_backfill_seconds=120 "), "{seen:?}");
    assert!(seen[1].contains("step_backfill_seconds=120 "), "{seen:?}");
    let why = "builder.step_growth_percent must be from 0 to 100";
    assert!(
        seen[1].contains("configuration file refused ") && seen[1].contains(why),
        "{seen:?}"
    );
    let now = host.figures();
    assert!(
        now.contains("step_backfill_seconds=0 ") && now.contains("(changed "),
        "{now}"
    );
    assert!(!now.contains("refused"), "{now}");
    drop(running);
}

/// `[builder] step_max_parallel` over a 12 GiB pool.
fn write_width(file: &Path, width: u32) {
    let mut cfg = hgl_ai_config::Config::new("lab1");
    cfg.builder.step_memory_gib = Some(12);
    cfg.builder.step_reserve_gib = Some(0);
    cfg.builder.step_max_parallel = Some(width);
    cfg.save(file).unwrap();
}

/// r5 on #3152: a step queued while the width was larger headed the queue for good
/// once an earlier step became the only one that could run next.
#[test]
fn a_width_lowered_to_one_does_not_leave_a_later_step_at_the_head() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    write_width(&file, 8);
    let host = super::admission::Host::new(12 << 30, 32, true);
    host.follow(&file);
    let mut build = pooled_build(
        &host,
        &[
            ("first", 4, Some("a")),
            ("second", 4, Some("b")),
            ("large", 12, Some("c")),
        ],
    );
    build.recipe.steps[1].needs = vec!["step:first".into()];
    let release = Gate::new();
    let order = std::sync::Mutex::new(Vec::new());
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        order.lock().unwrap().push(step.name.clone());
        if step.name == "first" {
            release.wait();
        }
        pass()
    });
    let mut lowered = false;
    let result = build.run::<1>(&exec, &Cancel::default(), |s| {
        if !lowered && s.admission.as_ref().is_some_and(|w| w.step == "large") {
            write_width(&file, 1);
            lowered = true;
            release.open();
        }
    });
    assert!(lowered);
    assert_eq!(statuses(&result.summary), [StepStatus::Pass; 3]);
    assert_eq!(*order.lock().unwrap(), ["first", "second", "large"]);
}

/// r5 on #3152: the steps already running can fill a lowered width. The step still
/// queued cannot start then, so it holds back no other build.
#[test]
fn a_build_full_at_a_lowered_width_withdraws_its_request() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    write_width(&file, 8);
    let mut host = super::admission::Host::new(12 << 30, 32, true);
    let time = host.script_clock();
    host.follow(&file);
    let peer = host.build().client(|| {});
    let build = pooled_build(
        &host,
        &[
            ("a", 1, Some("a")),
            ("b", 1, Some("b")),
            ("large", 12, Some("c")),
        ],
    );
    let release = Gate::new();
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        if step.name != "large" {
            release.wait();
        }
        pass()
    });
    // Over step_small_mib, so it may not pass the waiting step.
    let ask = || peer.take(2 << 30, false);
    let mut held = None;
    let result = build.run::<1>(&exec, &Cancel::default(), |s| {
        let waits = s.admission.as_ref().is_some_and(|w| w.step == "large");
        match held {
            None if waits => {
                time(120);
                held = Some(ask().is_none());
                write_width(&file, 2);
                host.retry_waiter();
            }
            Some(true) if !waits => {
                assert!(ask().is_some());
                held = Some(false);
                release.open();
                release.open();
            }
            _ => {}
        }
    });
    assert_eq!(held, Some(false));
    assert_eq!(statuses(&result.summary), [StepStatus::Pass; 3]);
}

#[test]
fn ready_steps_backfill_and_keep_cargo_groups_exclusive() {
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
        let jobs = get("CARGO_BUILD_JOBS").parse::<usize>().unwrap();
        assert_eq!(jobs, 1);
        assert_eq!(get("RUST_TEST_THREADS"), jobs.min(2).to_string());
        assert_eq!(get("CMAKE_BUILD_PARALLEL_LEVEL"), jobs.min(2).to_string());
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
    let host = Host::new(128 << 30, 32, true);
    let recipe = Recipe::parse(include_str!("../../../../recipes/hgl-ai.toml")).unwrap();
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
        46 << 30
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
fn unfundable_job_names_requested_and_available_bytes() {
    let host = super::admission::Host::new(16 << 30, 16, false);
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
fn a_failed_prerequisites_group_does_not_take_idle_cores() {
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
fn a_fallback_serializes_queued_steps_without_stopping_a_peer_build() {
    use super::admission::Host;
    let mut host = Host::new(9 << 30, 12, false);
    std::sync::Arc::get_mut(&mut host).unwrap().profiles = true;
    let peer = pooled_build(
        &host,
        &[
            ("first", 4, None),
            ("second", 4, Some("sdk")),
            ("third", 2, Some("core")),
            ("fourth", 2, Some("tools")),
        ],
    );
    let aborted = pooled_build(&host, &[("lost", 1, None)]);
    let release = Gate::new();
    let busy = Script(|spec: &StepSpec, _: &Path, _: &Cancel| {
        if matches!(spec.name.as_str(), "first" | "second") {
            assert!(spec.track_profile);
            release.wait();
        } else {
            assert!(!spec.track_profile);
        }
        pass()
    });
    std::thread::scope(|scope| {
        let running = scope.spawn(|| {
            peer.run::<1>(&busy, &Cancel::default(), |s| {
                if s.steps.len() >= 3 {
                    assert!(
                        statuses(s)
                            .iter()
                            .filter(|s| **s == StepStatus::Running)
                            .count()
                            <= 1
                    );
                }
            })
        });
        host.wait_for_queued();
        let lost = Script(|spec: &StepSpec, _: &Path, _: &Cancel| {
            assert!(spec.track_profile);
            host.fall_back("test");
            assert_eq!(host.build().width(), 1);
            assert!(host.build().client(|| {}).take(1, false).is_none());
            StepRun {
                unreachable: true,
                ..Default::default()
            }
        });
        assert!(
            aborted
                .run::<1>(&lost, &Cancel::default(), |_| {})
                .unreachable
        );
        assert!(host.fence.get().is_none());
        release.open();
        release.open();
        let result = running.join().unwrap();
        assert!(!result.unreachable);
        assert_eq!(statuses(&result.summary), [StepStatus::Pass; 4]);
    });
    let retry = Script(|spec: &StepSpec, _: &Path, _: &Cancel| {
        assert!(!spec.track_profile);
        pass()
    });
    assert_eq!(
        statuses(&aborted.run::<1>(&retry, &Cancel::default(), |_| {}).summary),
        [StepStatus::Pass]
    );
}

#[test]
fn a_lost_process_count_gives_the_build_its_cause() {
    let mut host = super::admission::Host::new(2 << 30, 4, false);
    std::sync::Arc::get_mut(&mut host).unwrap().profiles = true;
    let build = pooled_build(&host, &[("step", 1, None)]);
    let exec = Script(|spec: &StepSpec, _: &Path, _: &Cancel| {
        assert!(spec.track_profile);
        StepRun {
            unreachable: true,
            error: Some("no complete count".into()),
            ..Default::default()
        }
    });
    let result = build.run::<1>(&exec, &Cancel::default(), |_| {});
    assert!(result.unreachable);
    assert_eq!(result.summary.reason.as_deref(), Some("no complete count"));
}

#[test]
fn a_census_abort_retry_keeps_parallel_steps_unless_the_probe_fails() {
    for works in [true, false] {
        let mut host = super::admission::Host::new(9 << 30, 12, false);
        let pool = std::sync::Arc::get_mut(&mut host).unwrap();
        pool.profiles = true;
        pool.probe = Some(Box::new(move || match works {
            true => Ok(()),
            false => Err(std::io::Error::other("no profile")),
        }));
        host.recheck();
        let build = pooled_build(&host, &[("one", 4, None), ("two", 4, Some("sdk"))]);
        let release = Gate::new();
        let exec = Script(|spec: &StepSpec, _: &Path, _: &Cancel| {
            assert_eq!(spec.track_profile, works);
            if works {
                release.wait();
            }
            pass()
        });
        let mut overlap = false;
        let result = build.run::<1>(&exec, &Cancel::default(), |s| {
            if !overlap && statuses(s) == [StepStatus::Running; 2] {
                overlap = true;
                release.open();
                release.open();
            }
        });
        assert_eq!(overlap, works);
        assert_eq!(statuses(&result.summary), [StepStatus::Pass; 2]);
        assert_eq!(
            host.mode(),
            if works {
                "distinct step trees verified"
            } else {
                "serial steps (cannot distinguish process trees: probe failed after a \
                 census abort: no profile; probing again)"
            }
        );
    }
}

#[test]
fn a_reprobed_pool_runs_new_builds_in_parallel_and_keeps_serial_builds_serial() {
    use StepStatus::{Fail, Pass, Stopped};
    let mut host = super::admission::Host::new(9 << 30, 12, false);
    let pool = std::sync::Arc::get_mut(&mut host).unwrap();
    pool.profiles = true;
    pool.probe = Some(Box::new(|| Ok(())));
    host.fall_back("census abort: test");
    let serial = pooled_build(&host, &[("one", 4, None), ("two", 4, Some("sdk"))]);
    // Recovery after an unprofiled grant must not widen this build.
    let exec = Script(|spec: &StepSpec, _: &Path, _: &Cancel| {
        assert!(!spec.track_profile);
        if spec.name == "one" {
            assert!(host.reprobe().unwrap().is_ok());
            assert_eq!(host.mode(), "distinct step trees verified");
        }
        pass()
    });
    let result = serial.run::<1>(&exec, &Cancel::default(), |s| {
        assert!(
            statuses(s)
                .iter()
                .filter(|s| **s == StepStatus::Running)
                .count()
                <= 1
        );
    });
    assert_eq!(statuses(&result.summary), [Pass, Pass]);

    // A new build overlaps profiled steps: a limit kills only its own step.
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
    assert_eq!(host.build().width(), 1);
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
            "busy" => {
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
    // A full PR exercises the native groups and skips the nightly variants.
    build.opts.trigger = Trigger::PullRequest {
        base: None,
        full: true,
    };
    // `check-lists` has the group of `test` and goes first (compiler#2694).
    let initial = [
        "fmt",
        "check-lists",
        "check-analyser-layers",
        "runtime-plain",
        "runtime-sanitize",
        "sdk-plain",
        "sdk-sanitize",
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
            "check-lists" | "check-lists-pins" | "test" | "clippy" => {
                assert!((1..=12).contains(&n))
            }
            "sdk-plain" | "sdk-sanitize" => assert_eq!(n, 20),
            "core-cases" => assert!((1..=9).contains(&n)),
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
    assert_eq!(statuses(&summary), [StepStatus::Pass; 15]);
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
fn pooled_summary_distinguishes_cargo_freshness_from_the_native_budget() {
    let host = super::admission::Host::new(64 << 30, 32, true);
    let mut build = Build::new(&[("sdk", &[])]);
    build.opts.admission = Some(host.build());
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
        s.memcap_gb = Some(44);
    }
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        assert_eq!(step.mem_bytes, 44 << 30);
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
    use hgl_ai_proto::build::HOST_OOM;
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
