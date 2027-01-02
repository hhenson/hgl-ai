use std::collections::BTreeSet;
use std::path::Path;

use super::{Driven, Meta, Options, Trigger, drive_at_width};
use crate::build::{BuildStatus, Platform, StepStatus, Summary};
use crate::exec::{
    Cancel, Checkout, Executor, HostError, Out, Prep, Probe, StepRun, StepSpec, Workspace,
};
use crate::recipe::Recipe;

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
        opts: &Options,
        _: Option<&str>,
        cancel: &Cancel,
        waiting: &mut dyn FnMut(Option<crate::build::AdmissionWait>),
    ) -> Result<Option<(String, String)>, String> {
        if let Some(policy) = &opts.admission {
            let wait = crate::exec::ResourceWait::new(cancel);
            return policy
                .provision(32 << 30, &wait, waiting)
                .map(|_permit| None);
        }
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
        let root = Path::new(url);
        let history = std::fs::read_to_string(root.join("history"))
            .unwrap_or_else(|_| format!("{} {}", "b".repeat(40), "c".repeat(40)));
        let mut store = crate::exec::CxxStore::new(root, repo, 1 << 20);
        store.seed = store.select(&history).unwrap();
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
            // A test leaves this file when the remote is to be away from then on.
            if log.with_file_name("away").exists() {
                return StepRun {
                    unreachable: true,
                    ..Default::default()
                };
            }
            // And this one when the time of the retry is spent by then.
            return StepRun {
                limit: log.with_file_name("late").exists().then_some("time"),
                ..pass()
            };
        }
        (self.0)(step, log, cancel)
    }
    fn collect(
        &self,
        _: &Workspace,
        _: &str,
        patterns: &[String],
        _: &[(String, String)],
        target: crate::exec::ArtifactTarget<'_>,
        cancel: &Cancel,
    ) -> crate::exec::Collected {
        let mut got = crate::exec::Collected::default();
        // Files of these names are never kept.
        for name in patterns.iter().filter(|p| p.ends_with(".large")) {
            got.leave(name, format!("is over {}", target.limit));
        }
        // The host fails each copy of the first, and one copy of the second.
        for name in patterns.iter().filter(|p| p.ends_with(".lost")) {
            while target.again.again(cancel) {}
            got.lose(name, "disk fault");
        }
        for name in patterns.iter().filter(|p| p.ends_with(".late")) {
            if !target.again.again(cancel) {
                got.lose(name, "disk fault");
            }
        }
        got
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
            .recv()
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

    /// The place of this build, and what the builder says of it.
    fn job(&self) -> (Workspace, Meta) {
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
        let meta = Meta {
            builder_job,
            head: self.opts.gate.then(|| "a".repeat(40)),
            ..Default::default()
        };
        (ws, meta)
    }

    fn run<const WIDTH: usize>(
        &self,
        exec: &impl Executor,
        cancel: &Cancel,
        mut progress: impl FnMut(&Summary),
    ) -> Driven {
        let (ws, meta) = self.job();
        let (recipe, opts) = (&self.recipe, &self.opts);
        drive_at_width::<WIDTH>(exec, &ws, recipe, &meta, opts, cancel, &mut progress)
    }

    /// Up to `pack`, with what waits for it.
    fn run_for_pack(
        &self,
        exec: &impl Executor,
        ws: &Workspace,
        meta: &Meta,
    ) -> (Driven, super::Candidates) {
        let (recipe, opts) = (&self.recipe, &self.opts);
        let cancel = Cancel::default();
        super::drive_for_pack(exec, ws, recipe, meta, opts, None, &cancel, &mut |_| {})
    }
}

#[test]
fn nonlocal_job_keeps_executor_failure_paths() {
    let mut build = Build::new(&[("test", &[])]);
    build.opts.sdk_authority = super::SdkAuthority::Current;
    let reason = "cannot read /mnt/hgl/src/input";
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| StepRun {
        error: Some(reason.into()),
        ..Default::default()
    });
    let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(summary.steps[0].reason.as_deref(), Some(reason));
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
                assert_eq!(var("CCACHE_BASEDIR"), root.to_str());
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
            url: Some(lane.path().display().to_string()),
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
        let s = b.run::<1>(&ex, &Cancel::default(), |_| {}).summary;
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

/// hgl-ai#5707: a passing gate on the active recipe publishes a candidate, and
/// once its tree lands on main's first-parent history a later gate uses it as a
/// read-only seed; another recipe, a failure and a trimmed cache publish none
/// and log why.
#[tokio::test(start_paused = true)]
async fn gate_cache_candidates_renew_seed_and_log_skip_reasons() {
    use std::cell::RefCell;
    use std::os::unix::fs::MetadataExt as _;

    // Global subscriber at INFO writing into a thread-local buffer: a scoped
    // subscriber can miss events whose callsite another test thread registered
    // first with no subscriber.
    thread_local! {
        static LOGS: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
    }
    struct ThreadLog;
    impl std::io::Write for ThreadLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            LOGS.with(|l| {
                if let Some(out) = l.borrow_mut().as_mut() {
                    out.extend_from_slice(buf);
                }
            });
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    struct LogSink;
    impl LogSink {
        fn take(&self) -> String {
            LOGS.with(|l| {
                let bytes = std::mem::take(l.borrow_mut().as_mut().unwrap());
                String::from_utf8(bytes).unwrap()
            })
        }
    }
    impl Drop for LogSink {
        fn drop(&mut self) {
            LOGS.with(|l| *l.borrow_mut() = None);
        }
    }
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(|| ThreadLog)
            .finish();
        tracing::subscriber::set_global_default(subscriber).unwrap();
    });
    LOGS.with(|l| *l.borrow_mut() = Some(Vec::new()));
    let sink = LogSink;

    let recipe = Recipe::parse(&format!(
        "{}\n[[step]]\nname = 'post-check'\nrun = 'check'\n",
        include_str!("../../tests/fixtures/ccache.toml")
    ))
    .unwrap();
    let lane = tempfile::tempdir().unwrap();
    let tree_c = "c".repeat(40);
    let tree_d = "d".repeat(40);
    let older_main = "1".repeat(40);
    let landed_main = "2".repeat(40);
    let history_before = format!("{older_main} {tree_d}\n");
    let history_after = format!("{landed_main} {tree_c}\n{history_before}");
    std::fs::write(lane.path().join("history"), &history_before).unwrap();

    let clean_stats = "0\n".repeat(30);
    let trimmed_stats = format!("{}1\n", "0\n".repeat(29));

    let run_gate = |active: bool, fail_step: Option<&str>, trimmed: bool, want_seed: bool| {
        let mut b = Build::from_recipe(recipe.clone());
        b.opts.gate = true;
        b.opts.sdk_authority = super::SdkAuthority::Current;
        b.opts.cxx_origin = Some(super::CxxOrigin {
            url: Some(lane.path().display().to_string()),
            active,
        });
        let job_root = b.tmp.path().to_path_buf();
        let cache = job_root.join("ccache");
        let store_root = lane.path().join("cxx-store");
        let stats_body = if trimmed {
            trimmed_stats.clone()
        } else {
            clean_stats.clone()
        };
        let ex = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
            if step.name != "post-check" {
                assert_eq!(step.cxx_seed.is_some(), want_seed, "{}", step.name);
                if let Some(seed) = &step.cxx_seed {
                    assert!(seed.starts_with(store_root.canonicalize().unwrap()));
                    assert!(!seed.starts_with(&job_root));
                    assert_eq!(std::fs::metadata(seed).unwrap().mode() & 0o222, 0);
                    let remote = step
                        .env
                        .iter()
                        .rev()
                        .find(|(k, _)| k == "CCACHE_REMOTE_STORAGE")
                        .map(|(_, v)| v.as_str())
                        .expect("remote storage");
                    let suffix = " @layout=local read-only=true";
                    assert!(remote.ends_with(suffix), "{remote}");
                }
                let shard = cache.join("0");
                std::fs::create_dir_all(&shard).unwrap();
                std::fs::write(shard.join("stats"), &stats_body).unwrap();
                std::fs::write(cache.join("object"), "compiled").unwrap();
                let scratch = step.scratch.as_deref().unwrap();
                std::fs::create_dir_all(scratch).unwrap();
                std::fs::write(
                    Path::new(scratch).join("ccache.stats"),
                    "# unit.cpp\ndirect_cache_hit\n",
                )
                .unwrap();
            }
            if fail_step == Some(step.name.as_str()) {
                return StepRun {
                    exit: Some(2),
                    ..Default::default()
                };
            }
            pass()
        });
        let summary = b.run::<1>(&ex, &Cancel::default(), |_| {}).summary;
        (summary, cache.exists())
    };

    // Another recipe, a failing cache step, a failing non-cache step and a trimmed
    // cache each leave no candidate and log why.
    for (active, fail_step, trimmed, want_status, want_cache_kept, want_reason) in [
        (
            false,
            None,
            false,
            BuildStatus::Pass,
            true,
            "not on the active recipe",
        ),
        (
            true,
            Some("sdk-sanitize"),
            false,
            BuildStatus::Fail,
            true,
            "build did not pass",
        ),
        (
            true,
            Some("post-check"),
            false,
            BuildStatus::Fail,
            true,
            "build did not pass",
        ),
        (
            true,
            None,
            true,
            BuildStatus::Pass,
            false,
            "incomplete C++ cache after cleanup",
        ),
    ] {
        let (summary, cache_kept) = run_gate(active, fail_step, trimmed, false);
        assert_eq!(summary.status, want_status, "{want_reason}");
        assert_eq!(cache_kept, want_cache_kept, "{want_reason}");
        // Only a cache that was to be saved and could not be is in the summary (#6257).
        let unsaved = trimmed.then_some(want_reason);
        assert_eq!(summary.cxx_cache_unsaved.as_deref(), unsaved);
        let log = sink.take();
        assert!(log.contains("WARN"), "{log}");
        assert!(log.contains("skipping C++ cache candidate"), "{log}");
        assert!(log.contains(want_reason), "{log}");
        assert!(
            crate::exec::CxxStore::new(lane.path(), "demo", 1 << 20)
                .select(&history_after)
                .unwrap()
                .is_none(),
            "{want_reason}"
        );
    }

    // A passing gate on the active recipe publishes a candidate, which stays
    // unpromoted until its tree appears on main's first-parent history.
    let (first, cache_kept) = run_gate(true, None, false, false);
    assert_eq!(first.status, BuildStatus::Pass);
    assert_eq!(first.cxx_cache_unsaved, None);
    assert!(!cache_kept);
    let log = sink.take();
    assert!(log.contains("published C++ cache candidate"), "{log}");

    let (unlanded, _) = run_gate(false, None, false, false);
    assert_eq!(unlanded.status, BuildStatus::Pass);
    assert_eq!(unlanded.steps[0].cxx_cache.as_ref().unwrap().seed, None);
    let _ = sink.take();

    // Once the gate's tree lands on main, the next gate selects it as its seed.
    std::fs::write(lane.path().join("history"), &history_after).unwrap();
    let (seeded, _) = run_gate(false, None, false, true);
    assert_eq!(seeded.status, BuildStatus::Pass);
    for step in &seeded.steps[..2] {
        let seed = step.cxx_cache.as_ref().unwrap().seed.as_deref();
        assert_eq!(seed, Some(landed_main.as_str()));
    }
    let _ = sink.take();

    // A second passing gate for the already-seeded tree on unchanged main renews
    // the seed to a new folder, while stale history still refuses rollback.
    let first_seed = crate::exec::CxxStore::new(lane.path(), "demo", 1 << 20)
        .select(&history_after)
        .unwrap()
        .unwrap();
    let (renewed, cache_kept) = run_gate(true, None, false, true);
    assert_eq!(renewed.status, BuildStatus::Pass);
    assert!(!cache_kept);
    let log = sink.take();
    assert!(log.contains("published C++ cache candidate"), "{log}");
    let second_seed = crate::exec::CxxStore::new(lane.path(), "demo", 1 << 20)
        .select(&history_after)
        .unwrap()
        .unwrap();
    assert_eq!(second_seed.commit, landed_main);
    assert_ne!(second_seed.path, first_seed.path);
    assert!(
        crate::exec::CxxStore::new(lane.path(), "demo", 1 << 20)
            .select(&history_before)
            .unwrap()
            .is_none()
    );
    drop((first_seed, second_seed));

    // Pre-store skips (unavailable tool, all cache steps skipped, cold build)
    // still log why no candidate was published.
    {
        let mut unavailable = recipe.clone();
        unavailable.sources[0].name = "unavailable".into();
        for step in &mut unavailable.steps {
            if let Some(c) = &mut step.cxx_cache {
                c.source = "unavailable".into();
            }
        }
        let mut b = Build::from_recipe(unavailable);
        b.opts.gate = true;
        b.opts.sdk_authority = super::SdkAuthority::Current;
        b.opts.cxx_origin = Some(super::CxxOrigin {
            url: Some(lane.path().display().to_string()),
            active: true,
        });
        let ex = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
        let s = b.run::<1>(&ex, &Cancel::default(), |_| {}).summary;
        assert_eq!(s.status, BuildStatus::Pass);
        let log = sink.take();
        assert!(log.contains("skipping C++ cache candidate"), "{log}");
        assert!(log.contains("ccache unavailable"), "{log}");
        assert_eq!(s.cxx_cache_unsaved, None);
    }
    // A cache was made and there is nowhere to save it, or one compiler had none: the
    // summary of a build that passed says so (hgl-ai#6271).
    for (partly, passes, reason) in [
        (true, true, "ccache tool unavailable for a selected step"),
        (true, false, "build did not pass"),
        (false, true, "the builder has no Git URL of the repository"),
        (false, false, "build did not pass"),
    ] {
        let mut recipe = recipe.clone();
        if partly {
            let mut other = recipe.sources[0].clone();
            other.name = "unavailable".into();
            recipe.sources.push(other);
            recipe.steps[1].cxx_cache.as_mut().unwrap().source = "unavailable".into();
        }
        let mut b = Build::from_recipe(recipe);
        b.opts.gate = true;
        b.opts.sdk_authority = super::SdkAuthority::Current;
        b.opts.cxx_origin = Some(super::CxxOrigin {
            url: partly.then(|| lane.path().display().to_string()),
            active: true,
        });
        let ex = Script(|step: &StepSpec, _: &Path, _: &Cancel| StepRun {
            exit: Some(i32::from(step.name == "post-check" && !passes)),
            ..Default::default()
        });
        let s = b.run::<1>(&ex, &Cancel::default(), |_| {}).summary;
        assert_eq!(s.status == BuildStatus::Pass, passes);
        assert_eq!(s.cxx_cache_unsaved.as_deref(), passes.then_some(reason));
        let log = sink.take();
        assert!(log.contains(reason), "{log}");
    }
    {
        let mut b = Build::from_recipe(recipe.clone());
        b.opts.gate = true;
        b.opts.sdk_authority = super::SdkAuthority::Current;
        b.opts.cxx_origin = Some(super::CxxOrigin {
            url: Some(lane.path().display().to_string()),
            active: true,
        });
        let skipped = crate::selection::StepPlan {
            omitted: true,
            ..Default::default()
        };
        b.opts.plan = Some(std::collections::BTreeMap::from([
            ("runtime-plain".into(), skipped),
            ("sdk-sanitize".into(), skipped),
        ]));
        let ex = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
        let s = b.run::<1>(&ex, &Cancel::default(), |_| {}).summary;
        assert_eq!(s.status, BuildStatus::Pass);
        let log = sink.take();
        assert!(log.contains("skipping C++ cache candidate"), "{log}");
        assert!(log.contains("no C++ cache steps selected"), "{log}");
    }
    {
        let mut b = Build::from_recipe(recipe.clone());
        b.opts.gate = true;
        b.opts.sdk_authority = super::SdkAuthority::Current;
        b.opts.env.push(("HGL_AI_BUILD_COLD".into(), "1".into()));
        b.opts.cxx_origin = Some(super::CxxOrigin {
            url: Some(lane.path().display().to_string()),
            active: true,
        });
        let ex = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
        let s = b.run::<1>(&ex, &Cancel::default(), |_| {}).summary;
        assert_eq!(s.status, BuildStatus::Pass);
        let log = sink.take();
        assert!(log.contains("skipping C++ cache candidate"), "{log}");
        assert!(log.contains("cold build"), "{log}");
    }

    // Deferred publication (`drive_for_pack`): packing failure skips publication
    // and logs why; only a final Pass publishes.
    let deferred_lane = tempfile::tempdir().unwrap();
    std::fs::write(deferred_lane.path().join("history"), &history_before).unwrap();
    for final_status in [BuildStatus::Fail, BuildStatus::NotRun, BuildStatus::Pass] {
        let mut b = Build::from_recipe(recipe.clone());
        b.opts.gate = true;
        b.opts.sdk_authority = super::SdkAuthority::Current;
        b.opts.cxx_origin = Some(super::CxxOrigin {
            url: Some(deferred_lane.path().display().to_string()),
            active: true,
        });
        let cache = b.tmp.path().join("ccache");
        let (ws, meta) = b.job();
        let stats_body = clean_stats.clone();
        let ex = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
            if step.name != "post-check" {
                let shard = cache.join("0");
                std::fs::create_dir_all(&shard).unwrap();
                std::fs::write(shard.join("stats"), &stats_body).unwrap();
                std::fs::write(cache.join("object"), "packed").unwrap();
            }
            pass()
        });
        let cancel = Cancel::default();
        let (driven, pending) = b.run_for_pack(&ex, &ws, &meta);
        assert_eq!(driven.summary.status, BuildStatus::Pass);
        let pending = pending.cxx.expect("deferred candidate");
        // Not indexed before packing finishes.
        assert!(cache.exists());
        assert!(
            crate::exec::CxxStore::new(deferred_lane.path(), "demo", 1 << 20)
                .select(&history_after)
                .unwrap()
                .is_none()
        );
        assert_eq!(pending.finish(&ws, final_status, &cancel), None);
        let log = sink.take();
        if final_status == BuildStatus::Pass {
            assert!(!cache.exists());
            assert!(log.contains("published C++ cache candidate"), "{log}");
            let seed = crate::exec::CxxStore::new(deferred_lane.path(), "demo", 1 << 20)
                .select(&history_after)
                .unwrap();
            assert!(seed.is_some());
        } else {
            assert!(cache.exists());
            assert!(log.contains("skipping C++ cache candidate"), "{log}");
            assert!(log.contains("packing did not pass"), "{log}");
            assert!(
                crate::exec::CxxStore::new(deferred_lane.path(), "demo", 1 << 20)
                    .select(&history_after)
                    .unwrap()
                    .is_none()
            );
        }
    }

    crate::exec::CxxStore::new(deferred_lane.path(), "demo", 0)
        .select(&history_after)
        .unwrap();
    crate::exec::CxxStore::new(lane.path(), "demo", 0)
        .select(&history_after)
        .unwrap();
}

/// hgl-ai#8279: a Ready whose steps are all left out saved a folder that it had not built.
#[test]
fn only_a_build_that_runs_a_step_has_a_rust_candidate() {
    for runs in [true, false] {
        let mut b = Build::new(&[("check", &[])]);
        b.opts.gate = true;
        b.opts.sdk_authority = super::SdkAuthority::Current;
        b.opts.cxx_origin = Some(super::CxxOrigin {
            url: None,
            active: true,
        });
        b.opts.rust_seed = Some(std::sync::Arc::new(crate::exec::RustSeed::idle()));
        if !runs {
            b.opts.left_out.insert("check".into());
        }
        let (ws, meta) = b.job();
        let ex = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
        let (driven, pending) = b.run_for_pack(&ex, &ws, &meta);
        assert_eq!(driven.summary.status, BuildStatus::Pass);
        assert!(driven.summary.tree.is_some());
        assert_eq!(pending.rust.is_some(), runs);
    }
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
        checks_proof_base: None,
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

/// The paths the scripted comparison reports as changed.
const CHANGED: &str = "crates/a/src/lib.rs crates/b/tests/it.rs";
/// Every changed path, filter or none.
const CHANGED_ALL: &str = "crates/a/src/lib.rs crates/b/tests/it.rs rust-toolchain.toml";

/// hgl-ai#1698: an iteration build gives a matched step that asks its changed paths, and
/// marks it narrowed; a gate or Ready build of the same comparison never does, so its result
/// can be a verdict. Neither gives them to a step that does not ask, nor to a step chosen for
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
    for proof in ["", "gate", "gate_rerun", "ready"] {
        let whole = !proof.is_empty();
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
            gate: proof == "gate",
            gate_rerun: proof == "gate_rerun",
            ready: proof == "ready",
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
        assert_eq!(s.status, BuildStatus::Pass, "{proof}");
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
        let test = if whole {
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
            "{proof}"
        );
        let counts: Vec<_> = s.steps.iter().map(|st| st.changed_paths).collect();
        let want = if whole { None } else { Some(2) };
        assert_eq!(counts, [None, want, None], "{proof}");
        assert_eq!(s.narrowed(), !whole);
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
fn a_retry_restores_workspace_outputs_across_an_unaudited_barrier() {
    for (producer_safe, consumer_safe, retain) in [
        (true, false, false),
        (false, true, false),
        (true, true, true),
    ] {
        let mut build = Build::new(&[("producer", &[]), ("consumer", &[])]);
        build.recipe.steps[0].parallel_safe = producer_safe;
        build.recipe.steps[1].parallel_safe = consumer_safe;
        build.opts.prior_passes =
            vec![crate::build::StepSummary::new("producer", StepStatus::Pass)];
        let producer_ran = std::sync::atomic::AtomicBool::new(false);
        let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
            if step.name == "producer" {
                producer_ran.store(true, std::sync::atomic::Ordering::SeqCst);
            } else {
                assert_eq!(
                    producer_ran.load(std::sync::atomic::Ordering::SeqCst),
                    !retain
                );
            }
            pass()
        });
        let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
        assert_eq!(statuses(&summary), [StepStatus::Pass; 2]);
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

/// hgl-ai#3897: the reason names the files, and a second run would only leave out the same.
#[test]
fn a_step_whose_artifact_is_left_out_fails_without_a_retry() {
    use std::sync::atomic::{AtomicU32, Ordering};
    for (exit, artifacts, runs, reason) in [
        (0, vec!["a.txt"], 1, None),
        (
            0,
            vec!["a.large"],
            1,
            Some("artifact left out: a.large is over 7"),
        ),
        (
            0,
            vec!["a.large", "b.large", "c.large", "d.large", "e.large"],
            1,
            Some(
                "artifact left out: a.large is over 7; b.large is over 7; c.large is over 7; and 2 more",
            ),
        ),
        // It failed on its own, so it has its retry.
        (
            1,
            vec!["a.large"],
            2,
            Some("artifact left out: a.large is over 7"),
        ),
    ] {
        let mut build = Build::new(&[("test", &[])]);
        build.recipe.steps[0].artifacts = artifacts.into_iter().map(String::from).collect();
        build.opts.artifact_limit.set(7);
        let ran = AtomicU32::new(0);
        let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| {
            ran.fetch_add(1, Ordering::SeqCst);
            StepRun {
                exit: Some(exit),
                ..pass()
            }
        });
        let done = build.run::<1>(&exec, &Cancel::default(), |_| {});
        let step = &done.summary.steps[0];
        let status = match reason {
            None => StepStatus::Pass,
            Some(_) => StepStatus::Fail,
        };
        assert_eq!((step.status, step.reason.as_deref()), (status, reason));
        assert_eq!((ran.into_inner(), step.exit), (runs, Some(exit)));
        assert!(!step.flaky);
    }
}

/// hgl-ai#4038: a copy that the host fails is tried again, and is no verdict on the change.
#[test]
fn a_fault_of_the_host_in_a_copy_does_not_fail_the_change() {
    use std::{sync::atomic::*, time::Duration};
    let tried = Duration::from_secs(3600);
    let lost = "the builder could not copy an artifact (waits.artifact_copy): a.lost: disk fault";
    let both = format!("artifact left out: b.large is over 7; {lost}");
    for (exit, artifacts, tries, runs, status, reason) in [
        (0, vec!["a.late"], tried, 1, StepStatus::Pass, None),
        (
            0,
            vec!["a.lost"],
            Duration::ZERO,
            1,
            StepStatus::NotRun,
            Some(lost),
        ),
        // What the change left out fails it all the same.
        (
            0,
            vec!["a.lost", "b.large"],
            Duration::ZERO,
            1,
            StepStatus::Fail,
            Some(both.as_str()),
        ),
        // So does its own failure, which has its retry.
        (
            1,
            vec!["a.lost"],
            Duration::ZERO,
            2,
            StepStatus::Fail,
            Some(lost),
        ),
    ] {
        let mut build = Build::new(&[("test", &[])]);
        build.recipe.steps[0].artifacts = artifacts.into_iter().map(String::from).collect();
        build.opts.gate = true;
        build.opts.artifact_limit.set(7);
        build.opts.waits.set(crate::waits::Waits {
            artifact_copy: tries,
            artifact_retry: Duration::ZERO,
            ..Default::default()
        });
        let ran = AtomicU32::new(0);
        let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| {
            ran.fetch_add(1, Ordering::SeqCst);
            StepRun {
                exit: Some(exit),
                ..pass()
            }
        });
        let done = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
        let step = &done.steps[0];
        assert_eq!((step.status, step.reason.as_deref()), (status, reason));
        assert_eq!((ran.into_inner(), step.exit), (runs, Some(exit)));
        let build = match status {
            StepStatus::Pass => BuildStatus::Pass,
            StepStatus::NotRun => BuildStatus::NotRun,
            _ => BuildStatus::Fail,
        };
        assert_eq!(done.status, build);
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

/// The lint of a kept gate and the command of its row share one retry and one log.
#[test]
fn an_integration_lint_shares_the_retry_and_the_log_of_its_step() {
    // The exits in order, whether the step passes, and the log of its first attempt.
    type Case<'a> = (&'a [(&'a str, i32)], bool, Option<&'a str>);
    let cases: [Case; 5] = [
        (&[("lint", 0), ("unit", 0)], true, None),
        (
            &[("lint", 1), ("lint", 0), ("unit", 0)],
            true,
            Some("error: lint 1"),
        ),
        (&[("lint", 1), ("lint", 2)], false, Some("error: lint 1")),
        (
            &[("lint", 0), ("unit", 1), ("unit", 0)],
            true,
            Some("error: unit 1"),
        ),
        (
            &[("lint", 1), ("lint", 0), ("unit", 2)],
            false,
            Some("error: lint 1"),
        ),
    ];
    for (runs, pass, first_log) in cases {
        let mut build = Build::new(&[("unit", &[])]);
        build.opts.gate = true;
        build.opts.integration_lint = Some(
            Recipe::parse(
                "repo = 'fixture'\n[[step]]\nname = 'unit'\nrun = 'lint'\nparser = 'cargo'\n",
            )
            .unwrap()
            .steps
            .remove(0),
        );
        let left = std::sync::Mutex::new(runs.iter());
        let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
            let (script, exit) = left.lock().unwrap().next().unwrap();
            assert_eq!(step.script, *script);
            let word = if *exit == 0 { "warning" } else { "error" };
            std::fs::write(log, format!("{word}: {script} {exit}")).unwrap();
            StepRun {
                exit: Some(*exit),
                wall: std::time::Duration::from_millis(10),
                ..Default::default()
            }
        });
        let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
        assert!(left.lock().unwrap().next().is_none(), "{runs:?}");
        let unit = &s.steps[0];
        let status = if pass {
            StepStatus::Pass
        } else {
            StepStatus::Fail
        };
        assert_eq!(unit.status, status, "{runs:?}");
        assert_eq!(unit.flaky, pass && first_log.is_some(), "{runs:?}");
        assert_eq!(unit.wall_ms, 10 * runs.len() as u64);
        let read = |name| crate::log::read(&build.opts.log_dir, &s, Some(name), None).unwrap();
        let (last, exit) = runs[runs.len() - 1];
        let log = match (last, exit) {
            ("lint", _) => format!("error: lint {exit}"),
            (_, 0) => "warning: lint 0\nwarning: unit 0".into(),
            _ => format!("warning: lint 0\nerror: unit {exit}"),
        };
        assert_eq!(read("unit"), log.as_bytes(), "{runs:?}");
        assert_eq!(unit.log_bytes, log.len() as u64);
        assert!(!build.opts.log_dir.join("unit@lint.log").exists());
        assert_eq!(unit.first_attempt.is_some(), first_log.is_some());
        if let (Some(first), Some(text)) = (&unit.first_attempt, first_log) {
            assert_eq!(read("unit@first"), text.as_bytes());
            let reason = text.contains("lint").then_some("integration lint: failed");
            assert_eq!(first.reason.as_deref(), reason);
        }
        if last == "lint" {
            assert_eq!(unit.reason.as_deref(), Some("integration lint: failed"));
        }
        // Each finding still names its own line of the joined log.
        for found in &s.errors {
            let range = found.start as usize..found.end as usize;
            assert!(log[range].contains(&found.message), "{found:?} in {log:?}");
        }
        assert_eq!(s.errors_total, u64::from(!pass), "{runs:?}");
    }
}

/// hgl-ai#3009
#[test]
fn a_retry_that_cannot_start_leaves_the_failure() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut build = Build::new(&[("unit", &[])]);
    build.opts.gate = true;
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
            error: Some("cap could not start command".into()),
            ..Default::default()
        }
    });
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert!(!first.load(Ordering::SeqCst));
    assert_eq!(s.status, BuildStatus::Fail);
    let unit = &s.steps[0];
    assert_eq!((unit.status, unit.exit), (StepStatus::Fail, Some(1)));
    assert_eq!(
        unit.reason.as_deref(),
        Some("the retry could not start: cap could not start command")
    );
    assert!(unit.first_attempt.is_none() && !unit.flaky);
    assert_eq!(s.errors_total, 1);
    let log = crate::log::read(&build.opts.log_dir, &s, Some("unit"), None).unwrap();
    assert_eq!(log, b"error: first");
}

/// hgl-ai#3217: the remote is away at the check before the retry, or at the retry itself, also
/// where the first log cannot be put back.
#[test]
fn a_remote_lost_before_the_retry_leaves_the_failure_and_stops_the_lane() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for (at_check, log_gone) in [(true, false), (false, false), (false, true)] {
        let mut build = Build::new(&[("unit", &[]), ("next", &[])]);
        // Only a gate always has the check. Without one, only the signal stops `next`.
        build.opts.gate = at_check;
        build.opts.keep_going = true;
        let calls = AtomicUsize::new(0);
        let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
            assert_eq!(step.name, "unit");
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                std::fs::write(log, "error: first").unwrap();
                if at_check {
                    std::fs::write(log.with_file_name("away"), "").unwrap();
                }
                return StepRun {
                    exit: Some(1),
                    ..Default::default()
                };
            }
            if log_gone {
                std::fs::remove_file(log.with_file_name("unit@first.log")).unwrap();
            }
            StepRun {
                unreachable: true,
                ..Default::default()
            }
        });
        let driven = build.run::<1>(&exec, &Cancel::default(), |_| {});
        assert!(driven.unreachable);
        assert_eq!(calls.into_inner(), if at_check { 1 } else { 2 });
        let s = driven.summary;
        assert_eq!(statuses(&s), [StepStatus::Fail]);
        let unit = &s.steps[0];
        assert_eq!(unit.exit, Some(1));
        assert!(unit.first_attempt.is_none() && !unit.flaky);
        assert_eq!(s.errors_total, 1);
        let why = unit.reason.as_deref().unwrap();
        if log_gone {
            assert!(
                why.starts_with("could not restore the first log: "),
                "{why}"
            );
            continue;
        }
        assert_eq!(why, "the retry could not start: the remote dropped");
        let log = crate::log::read(&build.opts.log_dir, &s, Some("unit"), None).unwrap();
        assert_eq!(log, b"error: first");
    }
}

/// The second ruling on #4676: the comparison that decides the step serves the alert too.
#[test]
fn an_excused_step_runs_no_command_for_its_alert_alone() {
    let found = serde_json::json!({"rule":"r","file":"f","message":"m"});
    let report = |at: &str| format!("at {at}\n{}\n", serde_json::json!({"findings":[found]}));
    let mut build = Build::new(&[("checks-units", &[])]);
    let main = std::sync::Arc::new(super::known::Main {
        commit: "older".into(),
        ..Default::default()
    });
    build.opts.main = Some(main.clone());
    let ran = std::sync::Mutex::new(Vec::new());
    let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
        ran.lock().unwrap().push(step.name.clone());
        let compares = step.name.ends_with("@main");
        std::fs::write(log, report("tree") + &report("older")).unwrap();
        StepRun {
            exit: Some(if compares { 0 } else { 3 }),
            ..Default::default()
        }
    });
    let driven = build.run::<1>(&exec, &Cancel::default(), |_| {});
    assert_eq!(statuses(&driven.summary), [StepStatus::Pass]);
    assert_eq!(*ran.lock().unwrap(), ["checks-units", "checks-units@main"]);
    assert_eq!(main.met.lock().unwrap()[0].findings, [found]);
}

/// hgl-ai#8424: a step of the recipe that only runs the program of main is compared as a
/// built-in check is. Where that one met the fault too, it alone tells it.
#[test]
fn a_recipe_step_of_the_checks_program_is_compared_with_main() {
    let found = serde_json::json!({"rule":"r","file":"f","message":"m"});
    let report = |at: &str| format!("at {at}\n{}\n", serde_json::json!({"findings":[found]}));
    let literals = "\"$HGL_AI_CHECKS\" literals";
    let layers = "\"$HGL_AI_CHECKS\" layers --root . AGENTS.md";
    let both = &[("checks-literals", literals), ("literals", literals)][..];
    let (pass, fail) = (StepStatus::Pass, StepStatus::Fail);
    for (steps, without, changed, status, told) in [
        (
            &[("layers", layers)][..],
            None,
            "other",
            pass,
            &["layers"][..],
        ),
        (&[("layers", layers)], None, "f", fail, &[]),
        (both, None, "other", pass, &["checks-literals"]),
        // The built-in check is left out, and the step of the recipe tells it.
        (both, Some("checks-literals"), "other", pass, &["literals"]),
        (&[("literals", "literals")], None, "other", fail, &[]),
    ] {
        let mut text = "repo = 'fixture'\n".to_owned();
        for (name, run) in steps {
            text.push_str(&format!("[[step]]\nname = '{name}'\nrun = '{run}'\n"));
        }
        let mut build = Build::from_recipe(Recipe::parse(&text).unwrap());
        let main = std::sync::Arc::new(super::known::Main {
            commit: "older".into(),
            changed: [changed.to_owned()].into(),
            ..Default::default()
        });
        build.opts.main = Some(main.clone());
        build.opts.keep_going = true;
        build.opts.without = without.map(str::to_owned);
        let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
            let compared = step.name.strip_suffix("@main");
            if let Some(of) = compared {
                let (_, run) = steps.iter().find(|(name, _)| *name == of).unwrap();
                let of_main = format!("{run} --root \"$main\" --json");
                assert!(step.script.contains(&of_main), "{}", step.script);
            }
            std::fs::write(log, report("tree") + &report("older")).unwrap();
            StepRun {
                exit: Some(if compared.is_some() { 0 } else { 3 }),
                ..Default::default()
            }
        });
        let driven = build.run::<1>(&exec, &Cancel::default(), |_| {});
        for step in &driven.summary.steps {
            if Some(step.name.as_str()) != without {
                assert_eq!(step.status, status, "{}", step.name);
            }
        }
        let met = main.take_met();
        let met: Vec<_> = met.iter().map(|fault| fault.step.as_str()).collect();
        assert_eq!(met, told, "{steps:?}");
    }
}

#[test]
fn only_a_plain_check_of_the_whole_repository_is_a_guard() {
    for (args, cwd, is) in [
        (" literals", "", true),
        ("\tliterals", ".", true),
        (" checks \t units --rule tests --rule script\n", "", true),
        (" literals", "units/demo", true),
        (" layers --root . AGENTS.md", "", true),
        (" layers --root=. AGENTS.md", "", true),
        (" layers --root . AGENTS.md", "units/demo", false),
        (" layers --root sub AGENTS.md", "", false),
        (" layers --root=sub AGENTS.md", "", false),
        (" layers --root . --root sub AGENTS.md", "", false),
        (" units --request tree.json", "", false),
        (" units --request=tree.json", "", false),
        (" change", "", false),
        ("\tchecks\tchange", "", false),
        (" --json change", "", false),
        (" checks --json change", "", false),
        (" literals; exit 3", "", false),
        (" literals\nexit 3", "", false),
        (" literals > out", "", false),
        ("literals", "", false),
        ("", "", false),
    ] {
        let script = format!("\"$HGL_AI_CHECKS\"{args}");
        assert_eq!(
            super::known::guard(&script, cwd),
            is,
            "{script:?} in {cwd:?}"
        );
    }
    assert!(!super::known::guard("literals", ""));
}

/// A step of the recipe keeps what the built-in checks did not meet, each line of it.
#[test]
fn a_finding_is_told_for_one_step_of_a_build() {
    use super::known::{Fault, Main};
    let found =
        |rule: &str, line| serde_json::json!({"rule":rule,"file":"f","line":line,"message":"m"});
    let fault = |step: &str, findings: &[serde_json::Value]| Fault {
        step: step.into(),
        findings: findings.to_vec(),
    };
    let main = Main::default();
    *main.met.lock().unwrap() = vec![
        fault("plans", &[found("a", 1), found("b", 1), found("b", 2)]),
        fault("again", &[found("a", 1)]),
        fault("checks-units", &[found("a", 1)]),
    ];
    assert_eq!(
        main.take_met(),
        [
            fault("checks-units", &[found("a", 1)]),
            fault("plans", &[found("b", 1), found("b", 2)]),
        ]
    );
    assert!(main.met.lock().unwrap().is_empty());

    // Two steps of the recipe, in either order of their ends. Their messages differ only
    // after the cut of what an event tells.
    let long = |end: &str| {
        let message = "m ".repeat(1 << 20) + end;
        serde_json::json!({"rule":"r","file":"f","message":message})
    };
    for steps in [["a", "b"], ["b", "a"]] {
        *main.met.lock().unwrap() = steps.map(|step| fault(step, &[long(step)])).into();
        let met = main.take_met();
        let met: Vec<_> = met.iter().map(|fault| fault.step.as_str()).collect();
        assert_eq!(met, ["a"], "{steps:?}");
    }
}

/// A first run that judged nothing, or whose comparison did not finish, leaves the findings
/// of the retry to be compared. One that found a fault of the change is compared once.
#[test]
fn the_findings_of_a_retry_are_compared_with_main_too() {
    let found = |rule: &str| serde_json::json!({"rule":rule,"file":"f","message":"m"});
    let report = |at: &str, rule: &str| {
        format!(
            "at {at}\n{}\n",
            serde_json::json!({"findings":[found(rule)]})
        )
    };
    // The exits of the check and of its comparison, in order, and the rule found in main.
    // In the last case the first comparison ends well without its report of main.
    for (exits, main_has, status, ran) in [
        (&[1, 3, 0][..], "r", StepStatus::Pass, "tree tree main"),
        (&[3, 1, 3, 0], "r", StepStatus::Pass, "tree main tree main"),
        (&[1, 3, 0], "other", StepStatus::Fail, "tree tree main"),
        (&[3, 0, 3], "other", StepStatus::Fail, "tree main tree"),
        (&[3, 0, 3, 0], "r", StepStatus::Pass, "tree main tree main"),
    ] {
        let cut = ran == "tree main tree main" && exits[1] == 0;
        let mut build = Build::new(&[("checks-units", &[])]);
        let main = std::sync::Arc::new(super::known::Main {
            commit: "older".into(),
            ..Default::default()
        });
        build.opts.main = Some(main.clone());
        let done = std::sync::Mutex::new(Vec::new());
        let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
            let mut done = done.lock().unwrap();
            let exit = exits[done.len()];
            let compares = step.name.ends_with("@main");
            done.push(if compares { "main" } else { "tree" });
            let of_main = match cut && done.len() == 2 {
                true => "at older\n".to_owned(),
                false => report("older", main_has),
            };
            std::fs::write(log, report("tree", "r") + &of_main).unwrap();
            StepRun {
                exit: Some(exit),
                ..Default::default()
            }
        });
        let driven = build.run::<1>(&exec, &Cancel::default(), |_| {});
        let step = &driven.summary.steps[0];
        assert_eq!((step.status, step.flaky), (status, false), "{exits:?}");
        assert_eq!(done.lock().unwrap().join(" "), ran);
        let met = main.met.lock().unwrap().len();
        assert_eq!(met, usize::from(status == StepStatus::Pass));
        assert!(step.first_attempt.is_some());
    }
}

fn one_step(name: &str, run: &str) -> Recipe {
    let text = format!("repo = 'fixture'\n[[step]]\nname = '{name}'\nrun = '{run}'\n");
    Recipe::parse(&text).unwrap()
}

/// hgl-ai#8488: the finding that stands after a retry without an exit is that of the first
/// attempt, and the limit is the retry's. A limit of the finding's own attempt is one still.
#[test]
fn a_retry_at_its_limit_leaves_the_finding_of_an_outdated_program_no_verdict() {
    let finding = serde_json::json!({"findings":[{"rule":"r","file":"f","message":"m"}]});
    let report = format!("at tree\n{finding}\nat older\n{{\"findings\":[]}}\n");
    let layers = "\"$HGL_AI_CHECKS\" layers --root . AGENTS.md";
    let (fail, not_run) = (StepStatus::Fail, StepStatus::NotRun);
    for (name, run, outdated, own, status) in [
        ("checks-units", "checks-units", true, None, not_run),
        ("layers", layers, true, None, not_run),
        ("checks-units", "checks-units", false, None, fail),
        ("layers", layers, false, None, fail),
        ("checks-units", "checks-units", true, Some("time"), fail),
        ("layers", layers, true, Some("time"), fail),
    ] {
        let mut build = Build::from_recipe(one_step(name, run));
        build.opts.main = Some(std::sync::Arc::new(super::known::Main {
            commit: "older".into(),
            judge: "checks aaaaaaaaaaaa of build x".into(),
            outdated: outdated.then(|| "b".repeat(40)),
            ..Default::default()
        }));
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
            std::fs::write(log, &report).unwrap();
            if step.name.ends_with("@main") {
                return pass();
            }
            match attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => StepRun {
                    exit: Some(3),
                    limit: own,
                    ..Default::default()
                },
                _ => StepRun {
                    limit: Some("time"),
                    ..Default::default()
                },
            }
        });
        let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
        let step = &s.steps[0];
        let case = format!("{name} {outdated} {own:?}");
        assert_eq!((step.status, step.exit), (status, Some(3)), "{case}");
        assert_eq!(step.limit.as_deref(), Some("time"), "{case}");
        assert_eq!(s.status == BuildStatus::NotRun, status == not_run, "{case}");
        let retried = own.is_none();
        assert_eq!(attempts.into_inner(), 1 + usize::from(retried), "{case}");
        let why = step.reason.as_deref().unwrap_or_default();
        let of_retry = why.contains("the retry reached its time limit");
        assert_eq!(of_retry, retried, "{case}: {why}");
        let no_verdict = why.contains("no verdict on the change");
        assert_eq!(no_verdict, status == not_run, "{case}: {why}");
    }
}

/// The same where the check of the tree before the retry reaches the limit.
#[test]
fn a_limit_before_the_retry_leaves_the_finding_of_an_outdated_program_no_verdict() {
    for (outdated, status) in [(true, StepStatus::NotRun), (false, StepStatus::Fail)] {
        let mut build = Build::new(&[("checks-change", &[])]);
        build.opts.gate = true;
        build.opts.main = Some(std::sync::Arc::new(super::known::Main {
            outdated: outdated.then(|| "b".repeat(40)),
            ..Default::default()
        }));
        let exec = Script(|_: &StepSpec, log: &Path, _: &Cancel| {
            std::fs::write(log.with_file_name("late"), "").unwrap();
            StepRun {
                exit: Some(3),
                ..Default::default()
            }
        });
        let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
        let step = &s.steps[0];
        assert_eq!((step.status, step.exit), (status, Some(3)), "{outdated}");
        assert_eq!(step.limit.as_deref(), Some("time"), "{outdated}");
        let why = step.reason.as_deref().unwrap();
        assert!(
            why.contains("retry refused: verification reached its time limit"),
            "{why}"
        );
        assert_eq!(why.contains("no verdict on the change"), outdated, "{why}");
    }
}

/// hgl-ai#8350: a program that main has passed by gives no verdict on a change. One of main
/// does, and the log of the step names either.
#[test]
fn the_findings_of_an_outdated_program_fail_no_change() {
    let report = |at: &str, rules: &[&str]| {
        let found = |rule: &&str| serde_json::json!({"rule":rule,"file":"f","message":"m"});
        let found: Vec<_> = rules.iter().map(found).collect();
        format!("at {at}\n{}\n", serde_json::json!({"findings":found}))
    };
    let newest = "b".repeat(40);
    let layers = "\"$HGL_AI_CHECKS\" layers --root . AGENTS.md";
    let below = "\"$HGL_AI_CHECKS\" layers --root sub AGENTS.md";
    let more = "\"$HGL_AI_CHECKS\" literals; exit 3";
    // The step, or its command where it is one of the recipe, its exit, whether main has all
    // that it finds, and if the program is outdated.
    for (run, exit, of_main, outdated, status) in [
        ("checks-units", 3, false, true, StepStatus::NotRun),
        ("checks-units", 3, false, false, StepStatus::Fail),
        ("checks-change", 3, false, true, StepStatus::NotRun),
        // A fault of main is one by any program.
        ("checks-units", 3, true, true, StepStatus::Pass),
        ("checks-units", 0, false, true, StepStatus::Pass),
        // It did not judge, or is no built-in check.
        ("checks-units", 1, false, true, StepStatus::Fail),
        ("unit", 3, false, true, StepStatus::Fail),
        // hgl-ai#8601: a step of the recipe that only runs the program is as good as one.
        (layers, 3, false, true, StepStatus::NotRun),
        (layers, 3, false, false, StepStatus::Fail),
        (layers, 3, true, true, StepStatus::Pass),
        (layers, 1, false, true, StepStatus::Fail),
        // No comparison with main, and its finding is the program's all the same.
        (below, 3, false, true, StepStatus::NotRun),
        (more, 3, false, true, StepStatus::Fail),
    ] {
        let name = if run.starts_with('"') { "unit" } else { run };
        let mut build = Build::from_recipe(one_step(name, run));
        build.opts.main = Some(std::sync::Arc::new(super::known::Main {
            commit: "older".into(),
            judge: "checks aaaaaaaaaaaa of build x".into(),
            outdated: outdated.then(|| newest.clone()),
            ..Default::default()
        }));
        let main_has: &[&str] = if of_main { &["old", "new"] } else { &["old"] };
        let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
            let both = report("tree", &["old", "new"]) + &report("older", main_has);
            std::fs::write(log, both).unwrap();
            let compares = step.name.ends_with("@main");
            StepRun {
                exit: Some(if compares { 0 } else { exit }),
                ..Default::default()
            }
        });
        let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
        let step = &s.steps[0];
        let case = format!("{run} {exit} {of_main} {outdated}");
        assert_eq!(step.status, status, "{case}");
        let why = step.reason.as_deref().unwrap_or_default();
        let named = why.contains("aaaaaaaaaaaa") && why.contains(&newest[..12]);
        assert_eq!(named, status == StepStatus::NotRun, "{case}: {why}");
        if status == StepStatus::NotRun {
            assert_eq!(s.status, BuildStatus::NotRun, "{case}");
        }
        let log = std::fs::read_to_string(build.opts.log_dir.join(format!("{name}.log"))).unwrap();
        let last = log.lines().last().unwrap();
        let judged = last.starts_with("judged by checks aaaaaaaaaaaa of build x");
        assert_eq!(judged, name != "unit", "{case}: {last}");
        assert_eq!(
            judged && last.contains(&newest[..12]),
            judged && outdated,
            "{case}: {last}"
        );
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

/// hgl-ai#3823: `exit` is what cap reports for a retry that it stopped, and nothing for one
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
        // The ranges of the errors are of this log.
        let log = crate::log::read(&build.opts.log_dir, &s, Some("unit"), None).unwrap();
        assert_eq!(log, b"error: first");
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

// Readers know such a step by the words alone, so they are the contract's
// (hgl-ai#3315).
#[test]
fn a_step_that_the_landed_recipe_leaves_out_is_written_as_the_contract_has_it() {
    let example: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../contracts/builder/doc.builder.build.v2.examples/ok/gate-step-left-out-by-landed-recipe.json"
    ))
    .unwrap();
    // What says why a step is in or out. The rest is of one run.
    let marks = |build: &serde_json::Value| -> Vec<_> {
        let rows = build["steps"].as_array().unwrap().iter();
        rows.map(|row| {
            ["name", "status", "reason", "selection", "trigger_skip"].map(|key| row[key].clone())
        })
        .collect()
    };
    let expected = marks(&example);
    let names: Vec<_> = expected
        .iter()
        .map(|row| row[0].as_str().unwrap())
        .collect();
    let steps: Vec<(&str, &[&str])> = names.iter().map(|name| (*name, &[][..])).collect();
    let mut build = Build::new(&steps);
    build.opts.left_out = expected
        .iter()
        .filter(|row| row[1] == "skipped")
        .map(|row| row[0].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(build.opts.left_out.len(), 1);
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
    let written = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(marks(&serde_json::to_value(&written).unwrap()), expected);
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
fn a_host_job_default_is_capped_by_processors_and_step_memory() {
    let host = super::admission::Host::new(8 << 30, 4, true);
    let cfg = crate::config::Builder {
        step_jobs: Some(8),
        step_pool_gib: Some(8),
        step_reserve_gib: Some(0),
        ..Default::default()
    };
    host.adjust(&cfg).unwrap();

    let mut build = pooled_build(&host, &[("fmt", 4, None)]);
    let step = &mut build.recipe.steps[0];
    step.memory_per_job_mib = Some(512);
    assert_eq!(host.jobs(step).unwrap(), 4);
    step.job_budget_mib = Some(1024);

    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        for name in [
            "CARGO_BUILD_JOBS",
            "CMAKE_BUILD_PARALLEL_LEVEL",
            "RUST_TEST_THREADS",
        ] {
            assert!(
                step.env
                    .iter()
                    .any(|(key, value)| key == name && value == "2")
            );
        }
        pass()
    });
    let done = build.run::<1>(&exec, &Cancel::default(), |_| {});
    assert_eq!(statuses(&done.summary), [StepStatus::Pass]);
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

/// hgl-ai#3165: the peak has the time at which the executor saw its command end. Here the
/// step that the build takes up first ended last.
#[test]
fn a_peak_has_the_time_at_which_its_command_ended() {
    let host = super::admission::Host::new(12 << 30, 32, true);
    let build = pooled_build(&host, &[("first", 1, None), ("second", 1, None)]);
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| StepRun {
        peak: Some(1 << 20),
        ended: chrono::DateTime::from_timestamp_micros(if step.name == "first" { 2 } else { 1 }),
        ..pass()
    });
    let run = build.run::<1>(&exec, &Cancel::default(), |_| {});
    let ended: Vec<_> = run.summary.steps.iter().map(|s| s.peak_at_us).collect();
    assert_eq!(ended, [Some(2), Some(1)]);
}

/// hgl-ai#4399: the record of a build and its text have what a step reserved and used, and
/// the next build reserves by it. The limit stays the recipe's.
#[test]
fn a_build_shows_what_its_step_reserved_and_used() {
    const MIB: u64 = 1 << 20;
    let host = super::admission::Host::new(12 << 30, 32, true);
    let mut build = pooled_build(&host, &[("test", 4, None)]);
    build.recipe.steps[0].memory_per_job_mib = None;
    let mut run = |n: i64, id: &str, purpose: &str| {
        let build_record = serde_json::json!({"repo":"demo","unit":"common","purpose":purpose});
        build.opts.measured_as = super::peaks::scope(&build_record);
        let exec = Script(move |step: &StepSpec, _: &Path, _: &Cancel| {
            assert_eq!(step.mem_bytes, 4096 * MIB);
            StepRun {
                peak: Some(600 * MIB),
                cap: Some(step.mem_bytes),
                ended: chrono::DateTime::from_timestamp_micros(n),
                ..pass()
            }
        });
        let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
        let row = &serde_json::to_value(&summary).unwrap()["steps"][0];
        assert_eq!(row["peak_bytes"], 600 * MIB, "{id}");
        let text = crate::summary::render(&summary);
        (row["reserved_bytes"].as_u64().unwrap() / MIB, text)
    };
    let (first, text) = run(1, "first", "gate");
    assert_eq!(first, 4096);
    assert!(text.contains(" reserved 4G peak 600M/4G"), "{text}");
    let (later, text) = run(2, "later", "gate");
    assert_eq!(later, 600 + 256);
    assert!(text.contains(" reserved 856M peak 600M/4G"), "{text}");
    assert_eq!(run(3, "other", "artifact").0, 600 + 256);
}

/// hgl-ai#3068: the next build reserves by what the step was sampled to hold. A step that
/// its memory limit ended had no cache left, so its whole peak counts.
#[test]
fn a_build_reserves_what_its_step_held_without_the_page_cache() {
    const MIB: u64 = 1 << 20;
    for (limit, then) in [(None, 600 + 256), (Some("memory"), 3000 + 300)] {
        let host = super::admission::Host::new(12 << 30, 32, true);
        let mut build = pooled_build(&host, &[("test", 4, None)]);
        build.recipe.steps[0].memory_per_job_mib = None;
        let run = |n: i64| {
            let exec = Script(move |_: &StepSpec, _: &Path, _: &Cancel| StepRun {
                peak: Some(3000 * MIB),
                held: Some(600 * MIB),
                limit,
                ended: chrono::DateTime::from_timestamp_micros(n),
                ..pass()
            });
            let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
            // The record keeps the kernel's own peak.
            assert_eq!(summary.steps[0].peak_bytes, Some(3000 * MIB));
            summary.steps[0].reserved_bytes.unwrap() / MIB
        };
        assert_eq!(run(1), 4096);
        assert_eq!(run(2), then, "{limit:?}");
    }
}

/// hgl-ai#2904: a build waiting at the step pool shows what holds its step and
/// the pool's charged and resident bytes, and drops the wait once it starts.
#[test]
fn a_waiting_step_shows_what_holds_it_until_it_starts() {
    let host = super::admission::Host::new(12 << 30, 32, true);
    let peer = host.build().client(|| {});
    let held = peer.take(8 << 30, false);
    let build = pooled_build(&host, &[("large", 8, None)]);
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
    let mut seen = Vec::new();
    let result = std::thread::scope(|scope| {
        // The queue ends the wait, not its report: a lost report cannot hang this.
        scope.spawn(|| {
            host.wait_for_queued();
            drop(held);
        });
        build.run::<1>(&exec, &Cancel::default(), |s| {
            seen.push(s.admission.clone());
        })
    });
    let wait = seen
        .iter()
        .flatten()
        .next()
        .expect("progress showed the wait");
    assert_eq!(wait.step, "large");
    assert_eq!(wait.reason, crate::build::AdmissionBlock::MemoryPool);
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

/// `step_max_parallel` over a 12 GiB pool.
fn set_width(host: &super::admission::Host, width: u32) {
    let cfg = crate::config::Builder {
        step_pool_gib: Some(12),
        step_reserve_gib: Some(0),
        step_max_parallel: Some(width),
        // No step is small enough to pass a protected request.
        step_small_mib: Some(0),
        ..Default::default()
    };
    host.adjust(&cfg).unwrap();
}

/// As in v2's #3152: the steps already running can fill a lowered width. The step still
/// queued cannot start then, so it holds back no other build.
#[test]
fn a_build_full_at_a_lowered_width_withdraws_its_request() {
    let mut host = super::admission::Host::new(12 << 30, 32, true);
    let time = host.script_clock();
    let peer = host.build().client(|| {});
    let build = pooled_build(
        &host,
        &[
            ("a", 1, Some("a")),
            ("b", 1, Some("b")),
            ("c", 1, Some("c")),
            ("large", 12, Some("d")),
        ],
    );
    let release = Gate::new();
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        if step.name != "large" {
            release.wait();
        }
        pass()
    });
    // Whether the peer waited before the change and after it, and whether the wait was
    // still shown then. The steps end one after another whatever the build does.
    let (mut held, mut after, mut shown) = (None, None, None);
    let mut ended = 0;
    let result = build.run::<1>(&exec, &Cancel::default(), |s| {
        let waits = s.admission.as_ref().is_some_and(|w| w.step == "large");
        let passed = s.steps.iter().filter(|s| s.status == StepStatus::Pass);
        let passed = passed.count();
        if held.is_none() && waits {
            time(120);
            held = Some(peer.take(1 << 30, false).is_none());
            set_width(&host, 2);
            release.open();
        } else if passed > ended && passed < 3 {
            // The build has looked again since the first of them ended: two still ran.
            if passed == 2 {
                after = Some(peer.take(1 << 30, false).is_none());
                shown = Some(waits);
            }
            release.open();
        }
        ended = passed;
    });
    assert_eq!((held, after), (Some(true), Some(false)), "withdrawn");
    assert_eq!(shown, Some(false), "and not reported");
    assert_eq!(statuses(&result.summary), [StepStatus::Pass; 4]);
}

/// After its report a waiting build looks again only when something wakes it, also
/// where each look finds another reason.
#[test]
fn a_reported_wait_is_looked_at_again_only_after_a_wake() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    // One grant of 4 GiB leaves 8 in the pool. MemAvailable leaves 7 and 9 in turn.
    // The grant itself is the first look.
    let (looks, wakes) = (AtomicUsize::new(0), Arc::new(AtomicUsize::new(1)));
    let idle_looks = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = std::sync::mpsc::channel();
    let (looked, woken, idle) = (tx.clone(), wakes.clone(), idle_looks.clone());
    let host = super::admission::Host::with_sample(12 << 30, move || {
        let look = looks.fetch_add(1, Ordering::SeqCst);
        if look > woken.load(Ordering::SeqCst) {
            idle.fetch_add(1, Ordering::SeqCst);
        }
        let _ = looked.send(());
        Ok(super::capacity::Capacity {
            bytes: if look % 2 == 1 { 11 << 30 } else { 13 << 30 },
        })
    });
    let peer = host.build().client(|| {});
    let _held = peer.take(4 << 30, false).unwrap();
    let build = pooled_build(&host, &[("large", 12, None)]);
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
    let stop = Cancel::default();
    let mut reports = 0;
    std::thread::scope(|scope| {
        scope.spawn(|| {
            // One wake for each look of the build, then its stop.
            for () in rx.into_iter().skip(1).take(50) {
                wakes.fetch_add(1, Ordering::SeqCst);
                host.wake_waiters();
            }
            stop.cancel();
        });
        build.run::<1>(&exec, &stop, |s| {
            reports += usize::from(s.admission.is_some());
        });
        // A build that ended early leaves the thread above nothing to wait for.
        (0..51).for_each(|_| tx.send(()).unwrap_or_default());
    });
    assert_eq!(idle_looks.load(Ordering::SeqCst), 0, "looks without a wake");
    assert!(reports > 1, "each look finds another reason");
}

/// hgl-ai#3221: an SDK installation that waits for the pool shows it before the first
/// step, and no longer once it starts or the build is stopped.
#[test]
fn an_sdk_installation_shows_its_wait_until_it_starts_or_ends() {
    for stopped in [false, true] {
        let host = super::admission::Host::new(40 << 30, 32, true);
        let peer = host.build().client(|| {});
        let mut held = peer.take(16 << 30, false);
        let mut build = pooled_build(&host, &[("sdk", 1, None)]);
        build.recipe.steps[0].needs = vec!["sdk:hgraph-sdks".into()];
        build.opts.sdk_authority = super::SdkAuthority::Current;
        let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
        let cancel = Cancel::default();
        let mut seen = Vec::new();
        let result = build.run::<1>(&exec, &cancel, |s| {
            seen.push((s.admission.clone(), s.steps.len()));
            if stopped {
                cancel.cancel();
            } else {
                drop(held.take());
            }
        });
        let (wait, steps) = &seen[0];
        let wait = wait.as_ref().expect("the wait is shown first");
        assert_eq!(wait.step, "SDK installation");
        assert_eq!(wait.reason, crate::build::AdmissionBlock::MemoryPool);
        assert_eq!(
            (wait.request_bytes, wait.charged_bytes),
            (32 << 30, Some(16 << 30))
        );
        // Without a row of a step the service publishes no progress event.
        assert_eq!((*steps, &seen[1]), (0, &(None, 0)));
        assert!(seen[1..].iter().all(|(wait, _)| wait.is_none()));
        assert_eq!(result.summary.admission, None);
        let end = if stopped {
            StepStatus::Stopped
        } else {
            StepStatus::Pass
        };
        assert_eq!(statuses(&result.summary), [end]);
    }
}

/// hgl-ai#8244: the recipe of a repository can switch it off for all steps.
#[test]
fn the_trial_of_incremental_compiling_is_above_the_recipe() {
    for on in [false, true] {
        let mut build = Build::new(&[("compile", &[])]);
        build.opts.incremental = on;
        let off = ("CARGO_INCREMENTAL".to_owned(), "0".to_owned());
        build.recipe.env.extend([off]);
        let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
            let set: Vec<_> = (step.env.iter())
                .filter(|(k, _)| k == "CARGO_INCREMENTAL")
                .map(|(_, v)| v.as_str())
                .collect();
            assert_eq!(set, [if on { "1" } else { "0" }]);
            pass()
        });
        let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
        assert_eq!(summary.status, BuildStatus::Pass);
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
fn overlapping_profiled_steps_end_alone_at_a_limit_and_together_in_a_gate() {
    use StepStatus::{Fail, Pass, Stopped};
    let mut host = super::admission::Host::new(9 << 30, 12, false);
    std::sync::Arc::get_mut(&mut host).unwrap().profiles = true;
    assert_eq!(host.mode(), "distinct step trees verified");
    // A limit kills only its own step.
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
        step.memory_per_job_mib = None;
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
    assert_eq!(
        summary.steps[0].reason.as_deref(),
        Some(crate::build::FAIL_FAST_STOP)
    );
    assert_eq!(attempts.into_inner(), 2);
    assert!(summary.steps[1].first_attempt.is_some());
    assert_eq!(summary.steps[2].reason.as_deref(), Some("earlier failure"));
    assert_eq!(summary.status, BuildStatus::Fail);
}

#[test]
fn pooled_memory_failure_marks_the_sibling_it_stops() {
    let host = super::admission::Host::new(2 << 30, 32, true);
    let mut build = pooled_build(&host, &[("busy", 1, None), ("failure", 1, Some("b"))]);
    build.opts.keep_going = false;
    let started = Gate::new();
    let exec = Script(|step: &StepSpec, _: &Path, cancel: &Cancel| {
        if step.name == "busy" {
            let stop = Gate::new();
            let tx = stop.tx.clone();
            let _hook = cancel.hook(move || tx.send(()).unwrap());
            started.open();
            stop.wait();
            StepRun {
                stopped: true,
                ..Default::default()
            }
        } else {
            started.wait();
            StepRun {
                exit: Some(137),
                limit: Some("memory"),
                ..Default::default()
            }
        }
    });
    let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(statuses(&summary), [StepStatus::Stopped, StepStatus::Fail]);
    assert_eq!(summary.steps[1].limit.as_deref(), Some("memory"));
    assert_eq!(
        summary.steps[0].reason.as_deref(),
        Some(crate::build::FAIL_FAST_STOP)
    );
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
        s.memcap_gb = Some(44);
        s.jobs = Some(1);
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

/// One run of the base-marker fixture (hgl-ai#2913): each step's status
/// and the `HGL_AI_BASE_SHA` values it saw.
fn run_markers(
    build: &Build,
    base_sha: Option<String>,
    builder_job: bool,
) -> (Summary, Vec<(String, Vec<String>)>) {
    let seen = std::sync::Mutex::new(Vec::new());
    // An unmarked step keeps whatever the caller gave it, as in v2.
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        let marked = step.env.iter().any(|(k, _)| k == "HGL_AI_REQUIRES_BASE");
        let bases = step
            .env
            .iter()
            .filter(|(key, _)| marked && key.eq_ignore_ascii_case("HGL_AI_BASE_SHA"))
            .map(|(_, value)| value.clone())
            .collect();
        seen.lock().unwrap().push((step.name.clone(), bases));
        pass()
    });
    let path = build.tmp.path().display().to_string();
    let ws = Workspace {
        src: path.clone(),
        build: path.clone(),
        tmp: path.clone(),
        job: builder_job.then(|| path.clone()),
        clone: None,
        base_sha: base_sha.clone(),
        slot: false,
    };
    let meta = Meta {
        builder_job,
        // The scripted checkout's commit, for a local job's checks.
        head: Some("a".repeat(40)),
        base_sha,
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
    let mut seen = seen.into_inner().unwrap();
    seen.sort();
    (done.summary, seen)
}

fn marker_build() -> Build {
    let mut build = Build::from_recipe(
        Recipe::parse(include_str!("../../tests/fixtures/base-markers.toml")).unwrap(),
    );
    // Neither the recipe nor the caller can supply the comparison base.
    for step in &mut build.recipe.steps {
        if step.requires_base() {
            step.env.insert("HGL_AI_BASE_SHA".into(), "forged".into());
        }
    }
    build
        .opts
        .env
        .push(("hgl_ai_base_sha".into(), "stale".into()));
    build.opts.trigger = Trigger::PullRequest {
        base: None,
        full: false,
    };
    build
}

fn seen(pairs: &[(&str, Option<&str>)]) -> Vec<(String, Vec<String>)> {
    pairs
        .iter()
        .map(|(name, base)| {
            (
                name.to_string(),
                base.iter().map(|b| b.to_string()).collect(),
            )
        })
        .collect()
}

#[test]
fn an_unbased_iteration_skips_a_strict_comparison_and_runs_a_fallback() {
    use StepStatus::{Pass, Skipped};
    let build = marker_build();
    let (s, ran) = run_markers(&build, None, false);
    assert_eq!(
        statuses(&s),
        [Skipped, Pass, Pass],
        "{:?} {:?}",
        s.status,
        s.reason
    );
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(
        s.steps[0].reason.as_deref(),
        Some("iteration build has no comparison base")
    );
    assert_eq!(ran, seen(&[("fallback", Some("none")), ("ordinary", None)]));
    // No trigger excluded the guard: the build did not run in full.
    assert_eq!(s.steps[0].trigger_skip, None);
    assert!(!s.ran_full());
}

#[test]
fn a_ready_build_without_a_base_skips_a_strict_comparison_and_runs_a_fallback() {
    use StepStatus::{Pass, Skipped};
    let mut build = marker_build();
    build.opts.ready = true;
    let (s, ran) = run_markers(&build, None, false);
    assert_eq!(statuses(&s), [Skipped, Pass, Pass]);
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(
        s.steps[0].reason.as_deref(),
        Some("build has no comparison base")
    );
    assert_eq!(ran, seen(&[("fallback", Some("none")), ("ordinary", None)]));
    assert!(!s.ran_full());
}

#[test]
fn a_prepared_base_reaches_both_markers_on_every_kind_of_build() {
    let prepared = "a".repeat(40);
    let mut build = marker_build();
    let want = seen(&[
        ("compare", Some(&prepared)),
        ("fallback", Some(&prepared)),
        ("ordinary", None),
    ]);
    for (ready, gate, gate_rerun) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        build.opts.ready = ready;
        build.opts.gate = gate;
        build.opts.gate_rerun = gate_rerun;
        let (s, ran) = run_markers(&build, Some(prepared.clone()), false);
        assert_eq!(
            statuses(&s),
            [StepStatus::Pass; 3],
            "{ready} {gate} {gate_rerun}"
        );
        assert!(s.steps.iter().all(|st| st.reason.is_none()));
        assert_eq!(ran, want, "{ready} {gate} {gate_rerun}");
    }
}

#[test]
fn any_build_without_a_base_skips_a_strict_comparison_and_runs_a_fallback() {
    use StepStatus::{Pass, Skipped};
    let mut build = marker_build();
    let unbased = seen(&[("fallback", Some("none")), ("ordinary", None)]);
    build.opts.gate = true;
    let (s, ran) = run_markers(&build, None, false);
    assert_eq!(statuses(&s), [Skipped, Pass, Pass]);
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(
        s.steps[0].reason.as_deref(),
        Some("build has no comparison base")
    );
    assert_eq!(ran, unbased);
    assert!(!s.ran_full());

    build.opts.gate = false;
    build.opts.gate_rerun = true;
    let (s, ran) = run_markers(&build, None, false);
    assert_eq!(statuses(&s), [Skipped, Pass, Pass]);
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(
        s.steps[0].reason.as_deref(),
        Some("build has no comparison base")
    );
    assert_eq!(ran, unbased);

    build.opts.gate_rerun = false;
    build.opts.only = Some(vec!["compare".into(), "fallback".into()]);
    let (s, ran) = run_markers(&build, None, false);
    assert_eq!(statuses(&s), [Skipped, Pass]);
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(
        s.steps[0].reason.as_deref(),
        Some("build has no comparison base")
    );
    assert_eq!(ran, seen(&[("fallback", Some("none"))]));

    // A full request without a base also skips the strict step.
    build.opts.only = None;
    build.opts.trigger = Trigger::PullRequest {
        base: None,
        full: true,
    };
    let (s, ran) = run_markers(&build, None, false);
    assert_eq!(statuses(&s), [Skipped, Pass, Pass]);
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(ran, unbased);
}

#[test]
fn only_a_local_pr_build_takes_its_comparison_base_from_the_trigger() {
    use StepStatus::{Pass, Skipped};
    let local = "b".repeat(40);
    let mut build = marker_build();
    let pr = |base: Option<&str>| Trigger::PullRequest {
        base: base.map(String::from),
        full: true,
    };
    for (trigger, builder_job, expected) in [
        (pr(Some(&local)), false, Some(local.as_str())),
        (pr(Some(&local)), true, None),
        (pr(Some("main")), false, None),
        (Trigger::Manual, false, None),
    ] {
        build.opts.trigger = trigger;
        // A builder's gate skips the scripted checkout proof; its base is the
        // prepared one, never the trigger's.
        build.opts.gate = builder_job;
        let (s, ran) = run_markers(&build, None, builder_job);
        assert_eq!(s.status, BuildStatus::Pass, "{expected:?}");
        if let Some(sha) = expected {
            assert_eq!(statuses(&s), [Pass, Pass, Pass], "{sha}");
            let want = seen(&[
                ("compare", Some(sha)),
                ("fallback", Some(sha)),
                ("ordinary", None),
            ]);
            assert_eq!(ran, want, "{builder_job}");
        } else {
            assert_eq!(statuses(&s), [Skipped, Pass, Pass], "{builder_job}");
            assert_eq!(
                s.steps[0].reason.as_deref(),
                Some("build has no comparison base")
            );
            let want = seen(&[("fallback", Some("none")), ("ordinary", None)]);
            assert_eq!(ran, want, "{builder_job}");
        }
    }
}

/// The shown wait stays while a step of another group starts beside it.
#[test]
fn a_backfill_leaves_the_shown_wait_in_place() {
    let mut host = super::admission::Host::new(12 << 30, 32, true);
    let _time = host.script_clock();
    let peer = host.build().client(|| {});
    let held = std::sync::Mutex::new(peer.take(8 << 30, false));
    let steps = [
        ("first", 1, Some("a")),
        ("large", 8, None),
        ("small", 1, Some("a")),
    ];
    let build = pooled_build(&host, &steps);
    let queued = Gate::new();
    let stop = Cancel::default();
    let (started, start) = std::sync::mpsc::channel();
    let exec = Script(|step: &StepSpec, _: &Path, cancel: &Cancel| {
        match step.name.as_str() {
            "first" => {
                let tx = queued.tx.clone();
                let _guard = cancel.hook(move || {
                    let _ = tx.send(());
                });
                queued.wait();
            }
            "small" => {
                let _ = started.send(());
                drop(held.lock().unwrap().take());
            }
            _ => {}
        }
        pass()
    });
    let mut seen = Vec::new();
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            host.wait_for_queued();
            queued.open();
        });
        let guard = stop.clone();
        scope.spawn(move || {
            let limit = std::time::Duration::from_secs(60);
            // test-sleeps: exception: cancel a hung build if backfill never starts small.
            if start.recv_timeout(limit).is_err() {
                guard.cancel();
            }
        });
        let result = build.run::<3>(&exec, &stop, |s| {
            let small = s.steps.iter().any(|st| st.name == "small");
            seen.push((small, s.admission.as_ref().map(|w| w.step.clone())));
        });
        let _ = started.send(());
        result
    });
    assert_eq!(statuses(&result.summary), [StepStatus::Pass; 3]);
    let start = seen.iter().find(|(small, _)| *small).unwrap();
    assert_eq!(start.1.as_deref(), Some("large"), "{seen:?}");
    seen.dedup_by(|a, b| a.1 == b.1);
    assert_eq!(seen.iter().filter(|s| s.1.is_some()).count(), 1, "{seen:?}");
    assert_eq!(seen.last().unwrap().1, None);
}

/// hgl-ai#3247: a step refused in the same look that starts a later one is shown as the
/// later one starts, where it could start beside it.
#[test]
fn a_backfill_shows_the_wait_that_it_passes() {
    for (group, shown) in [(Some("lint"), Some("large")), (None, None)] {
        let mut host = super::admission::Host::new(12 << 30, 32, true);
        let _time = host.script_clock();
        let peer = host.build().client(|| {});
        let mut held = peer.take(8 << 30, false);
        let build = pooled_build(&host, &[("large", 8, None), ("small", 1, group)]);
        let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
        let mut seen = Vec::new();
        let result = build.run::<2>(&exec, &Cancel::default(), |s| {
            seen.push(s.admission.as_ref().map(|w| w.step.clone()));
            // The peer releases while the later step starts.
            drop(held.take());
        });
        assert_eq!(statuses(&result.summary), [StepStatus::Pass; 2]);
        assert_eq!(seen[0].as_deref(), shown, "{group:?}: {seen:?}");
        assert_eq!(seen.last(), Some(&None), "{group:?}");
    }
}

#[test]
fn checks_compile_receives_only_the_prepared_proof_base() {
    use crate::lane::scripted::{HEAD, Script as LaneScript};
    use crate::unit::HOME;

    const VAR: &str = "HGL_AI_CHECKS_PROOF_BASE";
    let staged = "d".repeat(40);
    let mut build = Build::from_recipe(
        Recipe::parse(&format!(
            "repo = '{HOME}'\nunit = 'checks'\n\
             [[step]]\nname = 'compile'\nrun = 'sh pack.sh'\n\
             [[step]]\nname = 'other'\nrun = 'true'\nneeds = ['step:compile']\n",
        ))
        .unwrap(),
    );
    build.recipe.env.insert(VAR.into(), "recipe".into());
    build.recipe.steps[0].env.insert(VAR.into(), "step".into());
    build
        .opts
        .env
        .push((VAR.to_ascii_lowercase(), "caller".into()));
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
    let mut meta = Meta {
        builder_job: true,
        repo: HOME.into(),
        head: Some(HEAD.into()),
        ..Default::default()
    };
    let exec = LaneScript::default();
    let fetched = exec
        .git(&ws.src, &["rev-parse", "origin/main"])
        .unwrap()
        .stdout;
    assert_ne!(fetched, staged);
    for (purpose, base, expected) in [
        ("gate", Some(staged.as_str()), Some(staged.as_str())),
        ("compile", Some(staged.as_str()), Some("")),
        ("ready", Some(fetched.as_str()), Some(fetched.as_str())),
        ("artifact", None, Some("")),
        ("release", None, Some("")),
        ("iterate", None, Some("")),
        ("gate", None, None),
        ("ready", None, None),
        ("gate", Some("origin/main"), None),
    ] {
        build.opts.compile_only = purpose == "compile";
        let purpose = if build.opts.compile_only {
            "gate"
        } else {
            purpose
        };
        ws.base_sha = base.map(String::from);
        meta.base_sha = match purpose {
            "gate" => ws.base_sha.clone(),
            "artifact" | "release" => Some(HEAD.into()),
            _ => None,
        };
        meta.base = if matches!(purpose, "gate" | "ready") {
            ws.base_sha.clone()
        } else {
            None
        };
        let request = serde_json::json!({"purpose": purpose});
        build.opts.trigger = crate::request::trigger(&request);
        build.opts.gate = purpose == "gate";
        build.opts.judge = true;
        build.opts.ready = purpose == "ready";
        let ran = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = ran.clone();
        let expected_base = expected.map(String::from);
        *exec.run.lock().unwrap() = Some(std::sync::Arc::new(move |_, step, _, _| {
            let values: Vec<_> = step
                .env
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case(VAR))
                .map(|(_, value)| value.as_str())
                .collect();
            let want = if step.name == "compile" {
                expected_base
                    .as_deref()
                    .expect("a baseless proof must not run")
            } else {
                ""
            };
            assert_eq!(values, [want]);
            observed.lock().unwrap().push(step.name.clone());
            LaneScript::pass()
        }));
        let driven = super::drive(
            &exec,
            &ws,
            &build.recipe,
            &meta,
            &build.opts,
            &Cancel::default(),
            &mut |_| {},
        );
        let ran = ran.lock().unwrap();
        if expected.is_some() {
            assert_eq!(driven.summary.status, BuildStatus::Pass, "{purpose}");
            assert_eq!(ran.as_slice(), ["compile", "other"]);
        } else {
            assert_eq!(driven.summary.status, BuildStatus::NotRun, "{purpose}");
            assert_eq!(
                driven.summary.reason.as_deref(),
                Some("checks proof has no prepared comparison base")
            );
            assert!(ran.is_empty());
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
            let mut waits = Vec::new();
            if let Some(wait) = &s.admission {
                waits.push(wait.step.clone());
                waits.extend(wait.other_jobs.keys().cloned());
            }
            show(waits);
        });
        assert_eq!(statuses(&result.summary), [StepStatus::Pass; 3]);
    });
}

#[test]
fn a_transient_width_change_cannot_omit_the_final_step() {
    let mut host = super::admission::Host::new(12 << 30, 16, true);
    let _time = host.script_clock();
    let build = pooled_build(&host, &[("first", 1, None), ("required", 1, None)]);
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
    let mut changed = false;
    let result = build.run::<8>(&exec, &Cancel::default(), |s| {
        if !changed && statuses(s) == [StepStatus::Pass] {
            // The scheduler sees eight places both before and after the locked check.
            assert_eq!(host.build().width(), 8);
            *host.next_admission_width.lock().unwrap() = Some(1);
            changed = true;
        }
    });
    assert!(changed && host.next_admission_width.lock().unwrap().is_none());
    assert_eq!(result.summary.status, BuildStatus::Pass);
    assert_eq!(statuses(&result.summary), [StepStatus::Pass; 2]);
}
