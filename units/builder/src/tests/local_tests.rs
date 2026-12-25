use crate::exec::local::Local;
use crate::exec::{Checkout, Executor};
use crate::git::Git;
use std::collections::BTreeMap;
use std::path::Path;
#[cfg(feature = "integration")]
use std::process::Command;

#[cfg(feature = "integration")]
fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// Carbon's second review of #12, finding 8: a step sees every SDK the builder has, not
/// only the ones it needs (an optional prefix, as `recipes/hgraph.toml` reads).
#[test]
#[cfg(feature = "integration")]
fn every_configured_sdk_reaches_a_step() {
    use crate::driver::{self, Meta, Options};
    use crate::exec::{Cancel, Workspace};
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let ex = Local::new(
        tmp.path().join("builder"),
        BTreeMap::from([("hgraph-deps".to_string(), "/opt/hgraph-deps".to_string())]),
        Git::default(),
    );
    let recipe = crate::Recipe::parse(
        "repo = \"demo\"\n[[step]]\nname = \"configure\"\nrun = 'echo \"deps=${HGL_SDK_HGRAPH_DEPS:-none}\"'\nmemcap_gb = 1\n",
    )
    .unwrap();
    let ws = Workspace {
        src: src.display().to_string(),
        build: tmp.path().join("build").display().to_string(),
        tmp: tmp.path().display().to_string(),
        job: None,
        clone: None,
        base_sha: None,
        slot: false,
    };
    let logs = tmp.path().join("logs");
    let opts = Options {
        log_dir: logs.clone(),
        ..Options::default()
    };
    let d = driver::drive(
        &ex,
        &ws,
        &recipe,
        &Meta::default(),
        &opts,
        &Cancel::default(),
        &mut |_| {},
    );
    assert_eq!(d.summary.status.as_str(), "pass");
    assert_eq!(
        std::fs::read_to_string(logs.join("configure.log")).unwrap(),
        "deps=/opt/hgraph-deps\n"
    );
}

/// hgl-ai#883: a step the request names but the recipe does not define is marked as the
/// requester's error; a valid step blocked by a missing need is not.
#[test]
fn a_rejected_step_request_is_marked_but_a_blocked_step_is_not() {
    use crate::build::{BuildStatus, NotRunCause, StepStatus};
    use crate::driver::{self, Meta, Options};
    use crate::exec::{Cancel, Workspace};
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let ex = OfflineFetch::plain(tmp.path(), Fetch::NoSources);
    let recipe = crate::Recipe::parse(
        "repo = \"demo\"\n[[step]]\nname = \"check\"\nrun = \"true\"\nmemcap_gb = 1\nneeds = [\"tool:no-such-tool-for-hgl-ai-tests\"]\n",
    )
    .unwrap();
    let ws = Workspace {
        src: src.display().to_string(),
        build: tmp.path().join("build").display().to_string(),
        tmp: tmp.path().display().to_string(),
        job: None,
        clone: None,
        base_sha: None,
        slot: false,
    };
    let drive = |only: &[&str]| {
        let opts = Options {
            only: Some(only.iter().map(|s| s.to_string()).collect()),
            log_dir: tmp.path().join("logs"),
            ..Options::default()
        };
        driver::drive(
            &ex,
            &ws,
            &recipe,
            &Meta::default(),
            &opts,
            &Cancel::default(),
            &mut |_| {},
        )
        .summary
    };
    let rejected = drive(&["help"]);
    assert_eq!(rejected.status, BuildStatus::NotRun);
    assert_eq!(rejected.not_run_cause, Some(NotRunCause::InvalidRequest));
    assert!(rejected.steps.is_empty());
    assert!(
        rejected
            .reason
            .as_deref()
            .unwrap_or_default()
            .contains("help")
    );
    let blocked = drive(&["check"]);
    assert_eq!(blocked.status, BuildStatus::NotRun);
    assert_eq!(blocked.not_run_cause, None);
    assert_eq!(blocked.steps.len(), 1);
    assert_eq!(blocked.steps[0].status, StepStatus::NotRun);
}

/// hgl-ai#691: rejecting an unknown or wrong-platform step request names the valid
/// steps for that platform and the exact `hgl-ai build recipe show` command for the
/// rejected build's repository and revision.
#[test]
fn rejected_step_request_lists_valid_steps_and_inspection_command() {
    use crate::build::{BuildStatus, NotRunCause, Platform};
    use crate::driver::{self, Meta, Options};
    use crate::exec::{Cancel, Workspace};
    use crate::summary;
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let ex = OfflineFetch::plain(tmp.path(), Fetch::NoSources);
    let platform = ex.platform();
    let other_platform = match platform {
        Platform::Linux => Platform::Macos,
        Platform::Macos | Platform::Windows => Platform::Linux,
    };
    let recipe = crate::Recipe::parse(&format!(
        "repo = \"hgraph\"\n\
         [[step]]\nname = \"configure\"\nrun = \"true\"\nplatforms = [\"{platform}\"]\n\
         [[step]]\nname = \"other-only\"\nrun = \"true\"\nplatforms = [\"{other_platform}\"]\n\
         [[step]]\nname = \"test\"\nrun = \"true\"\n"
    ))
    .unwrap();
    let ws = Workspace {
        src: src.display().to_string(),
        build: tmp.path().join("build").display().to_string(),
        tmp: tmp.path().display().to_string(),
        job: None,
        clone: None,
        base_sha: None,
        slot: false,
    };
    let meta = Meta {
        repo: "hgraph".into(),
        recipe_rev: Some(36190),
        ..Meta::default()
    };
    let drive = |only: &[&str]| {
        let opts = Options {
            only: Some(only.iter().map(|s| s.to_string()).collect()),
            log_dir: tmp.path().join("logs"),
            ..Options::default()
        };
        driver::drive(
            &ex,
            &ws,
            &recipe,
            &meta,
            &opts,
            &Cancel::default(),
            &mut |_| {},
        )
        .summary
    };

    for requested in ["help", "other-only"] {
        let rejected = drive(&[requested]);
        assert_eq!(rejected.status, BuildStatus::NotRun);
        assert_eq!(rejected.not_run_cause, Some(NotRunCause::InvalidRequest));
        assert!(rejected.steps.is_empty());
        let reason = rejected.reason.as_deref().unwrap_or_default();
        assert!(reason.contains(requested), "{reason}");
        assert!(
            reason.contains("hgl-ai build recipe show hgraph --rev 36190"),
            "{reason}"
        );
        let (_, valid_part) = reason
            .split_once(&format!("valid {platform} steps: "))
            .unwrap_or_else(|| panic!("missing valid steps in: {reason}"));
        assert_eq!(valid_part, "configure, test");
        let text = summary::render(&rejected);
        assert!(
            text.contains("hgl-ai build recipe show hgraph --rev 36190"),
            "{text}"
        );
        assert!(text.contains("configure, test"), "{text}");
    }
}

/// `Local`, but its dependency fetch fails as a builder without network does, or
/// (hgl-ai#636) stages the sources asked for under a directory, or stages none.
struct OfflineFetch {
    inner: Local,
    fetched: std::sync::atomic::AtomicUsize,
    fetch: Fetch,
    asked: std::sync::Mutex<Vec<String>>,
    /// The checkout and the unit's directory that the fetch and the preflight had.
    places: std::sync::Mutex<Vec<(String, String)>>,
    /// The URL its checkout's `origin` answers, or `None` as a plain directory does.
    origin_url: Option<String>,
}

enum Fetch {
    Offline,
    #[cfg(feature = "integration")]
    Stage(std::path::PathBuf),
    NoSources,
    /// The fetch stages nothing and the gate preflight finds the builder's Cargo cache
    /// incomplete, as a macOS profiled builder may (hgl-ai#1073).
    CacheMiss,
}

impl OfflineFetch {
    fn plain(root: &Path, fetch: Fetch) -> Self {
        Self {
            inner: Local::new(root.join("builder"), BTreeMap::new(), Git::default()),
            fetched: Default::default(),
            fetch,
            asked: Default::default(),
            places: Default::default(),
            origin_url: None,
        }
    }
}

impl Executor for OfflineFetch {
    fn kind(&self) -> &'static str {
        self.inner.kind()
    }
    fn platform(&self) -> crate::build::Platform {
        self.inner.platform()
    }
    fn sdk(&self, name: &str) -> Option<String> {
        self.inner.sdk(name)
    }
    fn sdk_names(&self) -> Vec<String> {
        self.inner.sdk_names()
    }
    fn has_tool(&self, tool: &str) -> Result<bool, crate::exec::HostError> {
        self.inner.has_tool(tool)
    }
    fn git(&self, cwd: &str, args: &[&str]) -> Result<crate::exec::Out, crate::exec::HostError> {
        if args == ["remote", "get-url", "origin"] {
            return Ok(match &self.origin_url {
                Some(url) => crate::exec::Out {
                    ok: true,
                    code: Some(0),
                    stdout: format!("{url}\n"),
                    stderr: String::new(),
                },
                None => crate::exec::Out {
                    code: Some(128),
                    stderr: "fatal: No such remote 'origin'".into(),
                    ..Default::default()
                },
            });
        }
        #[cfg(feature = "integration")]
        {
            self.inner.git(cwd, args)
        }
        #[cfg(not(feature = "integration"))]
        {
            // checkout_repo probes the prefix even for a plain directory.
            assert_eq!(args, ["rev-parse", "--show-prefix"], "{cwd}");
            Ok(crate::exec::Out {
                code: Some(128),
                ..Default::default()
            })
        }
    }
    fn prepare(&self, c: &Checkout) -> Result<crate::exec::Workspace, crate::exec::Prep> {
        self.inner.prepare(c)
    }
    fn fetch_dependencies(
        &self,
        ws: &crate::exec::Workspace,
        dir: &str,
        _: Option<&crate::exec::CargoPaths>,
        sources: &[crate::recipe::Source],
        _: &Path,
        _: &crate::exec::Cancel,
    ) -> Result<Vec<(String, String)>, String> {
        let place = (ws.src.clone(), dir.to_owned());
        self.places.lock().unwrap().push(place);
        self.fetched
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.asked
            .lock()
            .unwrap()
            .extend(sources.iter().map(|s| s.name.clone()));
        match &self.fetch {
            Fetch::Offline => {}
            Fetch::NoSources | Fetch::CacheMiss => return Ok(Vec::new()),
            #[cfg(feature = "integration")]
            Fetch::Stage(dir) => {
                return Ok(sources
                    .iter()
                    .map(|s| {
                        (
                            crate::recipe::source_var(&s.name),
                            dir.join(&s.sha256).display().to_string(),
                        )
                    })
                    .collect());
            }
        }
        Err(
            "cargo: exit 101: error: Could not resolve host: index.crates.io (log fetch-cargo.log)"
                .into(),
        )
    }
    fn gate_preflight(
        &self,
        ws: &crate::exec::Workspace,
        dir: &str,
        _: &Path,
        _: &crate::exec::Cancel,
    ) -> Option<String> {
        let place = (ws.src.clone(), dir.to_owned());
        self.places.lock().unwrap().push(place);
        matches!(self.fetch, Fetch::CacheMiss).then(|| crate::store::CARGO_CACHE_MISS.into())
    }
    fn prepare_step_dirs(
        &self,
        ws: &crate::exec::Workspace,
        indices: &[usize],
    ) -> Result<String, crate::exec::HostError> {
        self.inner.prepare_step_dirs(ws, indices)
    }
    fn run_step(
        &self,
        ws: &crate::exec::Workspace,
        step: &crate::exec::StepSpec,
        log: &Path,
        cancel: &crate::exec::Cancel,
    ) -> crate::exec::StepRun {
        assert!(
            !matches!(self.fetch, Fetch::Offline | Fetch::CacheMiss),
            "step {} ran after a failed dependency fetch or gate preflight",
            step.name
        );
        self.inner.run_step(ws, step, log, cancel)
    }
    fn collect(
        &self,
        ws: &crate::exec::Workspace,
        cwd: &str,
        patterns: &[String],
        env: &[(String, String)],
        dest: crate::exec::ArtifactTarget<'_>,
        cancel: &crate::exec::Cancel,
    ) -> crate::exec::Collected {
        self.inner.collect(ws, cwd, patterns, env, dest, cancel)
    }
    fn cleanup(&self, ws: &crate::exec::Workspace) -> Result<(), crate::exec::HostError> {
        self.inner.cleanup(ws)
    }
    fn clean_all(
        &self,
        keep: &std::collections::BTreeSet<String>,
    ) -> Result<(), crate::exec::HostError> {
        self.inner.clean_all(keep)
    }
    fn cargo_cache_slots(&self) -> Result<Vec<String>, crate::exec::HostError> {
        self.inner.cargo_cache_slots()
    }
    fn cargo_cache_path(&self, slot: &str) -> String {
        self.inner.cargo_cache_path(slot)
    }
    fn cargo_cache_size(&self, path: &str) -> Result<u64, crate::exec::HostError> {
        self.inner.cargo_cache_size(path)
    }
    fn remove_cargo_cache(&self, path: &str) -> Result<(), crate::exec::HostError> {
        self.inner.remove_cargo_cache(path)
    }
    fn probe(&self, tools: &[String]) -> Result<crate::exec::Probe, crate::exec::HostError> {
        self.inner.probe(tools)
    }
    fn shell(&self, ws: &crate::exec::Workspace, env: &[(String, String)]) -> std::io::Result<i32> {
        self.inner.shell(ws, env)
    }
}

/// hgl-ai#555: a dependency fetch that fails (the network, a registry) is the
/// builder's, not the change's: the build is not run, never failed, and no step runs.
#[test]
fn a_failed_dependency_fetch_is_not_run_not_fail() {
    use crate::build::BuildStatus;
    use crate::driver::{self, Meta, Options};
    use crate::exec::{Cancel, Workspace};
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let ex = OfflineFetch::plain(tmp.path(), Fetch::Offline);
    let ws = Workspace {
        src: src.display().to_string(),
        build: tmp.path().join("build").display().to_string(),
        tmp: tmp.path().display().to_string(),
        job: None,
        clone: None,
        base_sha: None,
        slot: false,
    };
    let opts = Options {
        log_dir: tmp.path().join("logs"),
        ..Options::default()
    };
    let recipe = crate::Recipe::parse(
        "repo = \"demo\"\n[[step]]\nname = \"clippy\"\nrun = 'cargo clippy --locked'\nmemcap_gb = 1\n",
    )
    .unwrap();
    let d = driver::drive(
        &ex,
        &ws,
        &recipe,
        &Meta::default(),
        &opts,
        &Cancel::default(),
        &mut |_| {},
    );
    assert_eq!(d.summary.status, BuildStatus::NotRun);
    assert!(!d.unreachable);
    assert!(d.summary.steps.is_empty());
    let reason = d.summary.reason.unwrap();
    assert!(
        reason.starts_with("dependency fetch: cargo: exit 101"),
        "{reason}"
    );
    assert_eq!(ex.fetched.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// hgl-ai#1073 (r16 on #1118): a full gate build chooses no step by path, and still runs
/// the gate preflight. A builder cache the steps would miss offline is not run, never a
/// failure, and no step runs. Both see the whole checkout of the unit (hgl-ai#4609).
#[test]
fn a_full_gate_build_runs_the_gate_preflight() {
    use crate::build::BuildStatus;
    use crate::driver::{self, Meta, Options, Trigger};
    use crate::exec::{Cancel, Workspace};
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let ex = OfflineFetch::plain(tmp.path(), Fetch::CacheMiss);
    let ws = Workspace {
        src: src.display().to_string(),
        build: tmp.path().join("build").display().to_string(),
        tmp: tmp.path().display().to_string(),
        job: None,
        clone: None,
        base_sha: None,
        slot: false,
    };
    let recipe = crate::Recipe::parse(
        "repo = \"demo\"\nunit = \"demo\"\n[[step]]\nname = \"it\"\nrun = 'cargo test --locked'\npaths = [\"other/**\"]\nmemcap_gb = 1\n",
    )
    .unwrap();
    let meta = Meta {
        builder_job: true,
        ..Meta::default()
    };
    let opts = Options {
        trigger: Trigger::Full,
        gate: true,
        log_dir: tmp.path().join("logs"),
        ..Options::default()
    };
    let d = driver::drive(
        &ex,
        &ws,
        &recipe,
        &meta,
        &opts,
        &Cancel::default(),
        &mut |_| {},
    );
    assert_eq!(d.summary.status, BuildStatus::NotRun, "{:?}", d.summary);
    assert_eq!(
        d.summary.reason.as_deref(),
        Some(crate::store::CARGO_CACHE_MISS)
    );
    assert!(d.summary.steps.is_empty());
    let place = (ws.src.clone(), "units/demo".to_owned());
    assert_eq!(*ex.places.lock().unwrap(), [place.clone(), place]);
}

/// hgl-ai#887: a local run selects a recipe by repository, but its checkout is the
/// caller's. Another repository's checkout is not run: a compiler recipe in a core
/// checkout would fail on core's missing manifest and be recorded as a compiler test
/// failure. The verdict is `not-run` and names both repositories.
#[test]
#[cfg(feature = "integration")]
fn a_recipe_is_not_run_in_another_repositorys_checkout() {
    use crate::build::BuildStatus;
    use crate::driver::{self, Meta, Options};
    use crate::exec::{Cancel, Workspace};
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    // A checkout is its repository's top level (hgl-ai#1196); the fake names its origin.
    git(&src, &["init", "--quiet"]);
    let ex = OfflineFetch {
        inner: Local::new(tmp.path().join("builder"), BTreeMap::new(), Git::default()),
        fetched: Default::default(),
        // If the diagnosis is missing, the fetch passes and the step runs (and fails).
        fetch: Fetch::NoSources,
        asked: Default::default(),
        places: Default::default(),
        origin_url: Some("https://forge.example.test/owner/hgl_core.git".into()),
    };
    let ws = Workspace {
        src: src.display().to_string(),
        build: tmp.path().join("build").display().to_string(),
        tmp: tmp.path().display().to_string(),
        job: None,
        clone: None,
        base_sha: None,
        slot: false,
    };
    let recipe = crate::Recipe::parse(
        "repo = \"hgl-compiler\"\n[[step]]\nname = \"fmt\"\nrun = \"test -f Cargo.toml\"\nmemcap_gb = 1\n",
    )
    .unwrap();
    let meta = Meta {
        repo: "hgl-compiler".into(),
        ..Meta::default()
    };
    let opts = Options {
        log_dir: tmp.path().join("logs"),
        ..Options::default()
    };
    let d = driver::drive(
        &ex,
        &ws,
        &recipe,
        &meta,
        &opts,
        &Cancel::default(),
        &mut |_| {},
    );
    let s = d.summary;
    assert_eq!(
        s.status,
        BuildStatus::NotRun,
        "{}",
        s.reason.as_deref().unwrap_or_default()
    );
    assert!(s.steps.is_empty(), "{:?}", s.steps);
    let reason = s.reason.unwrap_or_default();
    assert!(reason.contains("hgl_core"), "{reason}");
    assert!(reason.contains("hgl-compiler"), "{reason}");
}

/// hgl-ai#2219: a review clone's origin is another local checkout whose basename differs
/// from the repository. Resolve through that checkout's own origin: a clone sourced from
/// `source-cache` may run the hgl-ai recipe. The old direct-basename guard refused it.
#[test]
#[cfg(feature = "integration")]
fn a_local_origin_clone_runs_its_repositorys_recipe() {
    use crate::build::BuildStatus;
    use crate::driver::{self, Meta, Options};
    use crate::exec::{Cancel, Workspace};
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source-cache");
    std::fs::create_dir_all(&source).unwrap();
    git(&source, &["init", "--quiet", "-b", "main"]);
    git(
        &source,
        &["commit", "--quiet", "--allow-empty", "-m", "seed"],
    );
    git(
        &source,
        &[
            "remote",
            "add",
            "origin",
            "https://forge.example.test/owner/hgl-ai.git",
        ],
    );
    let review = tmp.path().join("pr2212-d211810-r22");
    git(
        tmp.path(),
        &[
            "clone",
            "--quiet",
            source.to_str().unwrap(),
            review.to_str().unwrap(),
        ],
    );
    let ex = Local::new(tmp.path().join("builder"), BTreeMap::new(), Git::default());
    let ws = Workspace {
        src: review.display().to_string(),
        build: tmp.path().join("build").display().to_string(),
        tmp: tmp.path().display().to_string(),
        job: None,
        clone: None,
        base_sha: None,
        slot: false,
    };
    let recipe = crate::Recipe::parse(
        "repo = \"hgl-ai\"\n[[step]]\nname = \"it\"\nrun = \"true\"\nmemcap_gb = 1\n",
    )
    .unwrap();
    let meta = Meta {
        repo: "hgl-ai".into(),
        ..Meta::default()
    };
    let opts = Options {
        log_dir: tmp.path().join("logs"),
        ..Options::default()
    };
    let d = driver::drive(
        &ex,
        &ws,
        &recipe,
        &meta,
        &opts,
        &Cancel::default(),
        &mut |_| {},
    );
    assert_eq!(
        d.summary.status,
        BuildStatus::Pass,
        "{:?}",
        d.summary.reason
    );
    assert_eq!(d.summary.steps.len(), 1, "{:?}", d.summary.steps);
}

/// hgl-ai#2219: resolving through a local origin still refuses a genuine
/// cross-repository checkout before any recipe step, even when the local source's
/// basename (`hgl-ai`) matches the requested recipe: the old basename guard ran it.
#[test]
#[cfg(feature = "integration")]
fn a_local_origin_clone_of_another_repository_is_not_run() {
    use crate::build::BuildStatus;
    use crate::driver::{self, Meta, Options};
    use crate::exec::{Cancel, Workspace};
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("hgl-ai");
    std::fs::create_dir_all(&source).unwrap();
    git(&source, &["init", "--quiet", "-b", "main"]);
    git(
        &source,
        &["commit", "--quiet", "--allow-empty", "-m", "seed"],
    );
    git(
        &source,
        &[
            "remote",
            "add",
            "origin",
            "https://forge.example.test/owner/hgl_core.git",
        ],
    );
    let review = tmp.path().join("pr2212-d211810-r22");
    git(
        tmp.path(),
        &[
            "clone",
            "--quiet",
            source.to_str().unwrap(),
            review.to_str().unwrap(),
        ],
    );
    let ex = Local::new(tmp.path().join("builder"), BTreeMap::new(), Git::default());
    let ws = Workspace {
        src: review.display().to_string(),
        build: tmp.path().join("build").display().to_string(),
        tmp: tmp.path().display().to_string(),
        job: None,
        clone: None,
        base_sha: None,
        slot: false,
    };
    let recipe = crate::Recipe::parse(
        "repo = \"hgl-ai\"\n[[step]]\nname = \"it\"\nrun = \"true\"\nmemcap_gb = 1\n",
    )
    .unwrap();
    let meta = Meta {
        repo: "hgl-ai".into(),
        ..Meta::default()
    };
    let opts = Options {
        log_dir: tmp.path().join("logs"),
        ..Options::default()
    };
    let d = driver::drive(
        &ex,
        &ws,
        &recipe,
        &meta,
        &opts,
        &Cancel::default(),
        &mut |_| {},
    );
    let s = d.summary;
    assert_eq!(
        s.status,
        BuildStatus::NotRun,
        "{}",
        s.reason.as_deref().unwrap_or_default()
    );
    assert!(s.steps.is_empty(), "{:?}", s.steps);
    let reason = s.reason.unwrap_or_default();
    assert!(reason.contains("hgl_core"), "{reason}");
    assert!(reason.contains("hgl-ai"), "{reason}");
}

#[cfg(feature = "integration")]
fn checkout_with_origin(dir: &Path, origin: &str) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "--quiet", "-b", "main"]);
    git(dir, &["commit", "--quiet", "--allow-empty", "-m", "seed"]);
    git(dir, &["remote", "add", "origin", origin]);
}

#[cfg(feature = "integration")]
fn local_recipe_summary(root: &Path, src: &Path, repo: &str) -> crate::build::Summary {
    use crate::driver::{self, Meta, Options};
    use crate::exec::{Cancel, Workspace};
    let ex = Local::new(root.join("builder"), BTreeMap::new(), Git::default());
    let ws = Workspace {
        src: src.display().to_string(),
        build: root.join("build").display().to_string(),
        tmp: root.display().to_string(),
        job: None,
        clone: None,
        base_sha: None,
        slot: false,
    };
    let recipe = crate::Recipe::parse(&format!(
        "repo = \"{repo}\"\n[[step]]\nname = \"it\"\nrun = \"true\"\nmemcap_gb = 1\n"
    ))
    .unwrap();
    let meta = Meta {
        repo: repo.into(),
        ..Meta::default()
    };
    let opts = Options {
        log_dir: root.join("logs"),
        ..Options::default()
    };
    driver::drive(
        &ex,
        &ws,
        &recipe,
        &meta,
        &opts,
        &Cancel::default(),
        &mut |_| {},
    )
    .summary
}

/// hgl-ai#2219: a `file://localhost` origin decodes its escaped path before probing.
#[test]
#[cfg(feature = "integration")]
fn a_local_origin_file_url_decodes_escapes_and_accepts_localhost() {
    use crate::build::BuildStatus;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = root.join("space dir/source-cache");
    checkout_with_origin(&source, "https://forge.example.test/owner/hgl-ai.git");
    let encoded = source.display().to_string().replace(' ', "%20");
    let review = root.join("review");
    checkout_with_origin(&review, &format!("file://localhost{encoded}"));
    let s = local_recipe_summary(root, &review, "hgl-ai");
    assert_eq!(s.status, BuildStatus::Pass, "{:?}", s.reason);
}

/// hgl-ai#2266: a clone of a directory whose name ends in two line feeds.
#[test]
#[cfg(feature = "integration")]
fn a_local_origin_that_ends_in_line_feeds_keeps_its_identity() {
    use crate::build::BuildStatus;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = root.join("source\n\n");
    checkout_with_origin(&source, "https://forge.example.test/owner/hgl_core.git");
    let review = root.join("review");
    checkout_with_origin(&review, source.to_str().unwrap());
    let wrong = local_recipe_summary(root, &review, "hgl-ai");
    assert_eq!(wrong.status, BuildStatus::NotRun, "{:?}", wrong.reason);
    assert!(wrong.reason.unwrap_or_default().contains("hgl_core"));
    assert!(wrong.steps.is_empty(), "{:?}", wrong.steps);
    let right = local_recipe_summary(root, &review, "hgl_core");
    assert_eq!(right.status, BuildStatus::Pass, "{:?}", right.reason);
}

/// Git keeps a literal percent and still decodes an immediately following escape.
#[test]
#[cfg(feature = "integration")]
fn a_local_origin_file_url_keeps_literal_percents() {
    use crate::build::BuildStatus;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    checkout_with_origin(
        &root.join("100%/hgl-ai"),
        "https://forge.example.test/owner/hgl_core.git",
    );
    for (name, path) in [("literal", "100%/hgl-ai"), ("adjacent", "100%%2Fhgl-ai")] {
        let url = format!("file://{}/{path}", root.display());
        git(root, &["clone", "--quiet", &url, name]);
        let s = local_recipe_summary(root, &root.join(name), "hgl-ai");
        assert_eq!(s.status, BuildStatus::NotRun, "{url}: {:?}", s.reason);
        assert!(s.reason.as_deref().unwrap_or_default().contains("hgl_core"));
        assert!(s.steps.is_empty());
    }
}

/// Even non-bare Git metadata directories report an empty worktree prefix.
#[test]
#[cfg(feature = "integration")]
fn a_local_origin_accepts_git_roots_but_not_metadata_subdirectories() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = root.join("source");
    let linked = root.join("linked");
    let bare = root.join("bare.git");
    let origin = "https://forge.example.test/owner/hgl_core.git";
    checkout_with_origin(&source, origin);
    git(
        &source,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            linked.to_str().unwrap(),
        ],
    );
    git(root, &["init", "--quiet", "--bare", "bare.git"]);
    git(&bare, &["remote", "add", "origin", origin]);
    let git_dir = source.join(".git");
    let resolve = |dir: &Path| {
        crate::driver::resolve_checkout_repo(dir.to_str().unwrap(), &|cwd, args| {
            let out = Command::new("git")
                .current_dir(cwd)
                .args(args)
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
        })
    };
    for dir in [&source, &linked, &git_dir, &bare] {
        assert_eq!(resolve(dir).as_deref(), Some("hgl_core"), "{dir:?}");
    }
    for dir in [git_dir.join("objects"), bare.join("objects")] {
        assert_eq!(resolve(&dir), None, "{dir:?}");
    }

    // An invalid hop must not borrow the enclosing repository's origin.
    let nested = git_dir.join("hgl-ai");
    std::fs::create_dir(&nested).unwrap();
    let review = root.join("review");
    checkout_with_origin(&review, nested.to_str().unwrap());
    assert_eq!(resolve(&review).as_deref(), Some("hgl-ai"));
}

/// hgl-ai#2219: Git's suffixless origin for a bare clone finds `<name>.git`.
#[test]
#[cfg(feature = "integration")]
fn a_local_origin_without_git_suffix_finds_the_bare_repository() {
    use crate::build::BuildStatus;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let bare = root.join("cache-mirror.git");
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--quiet", "--bare", "-b", "main"]);
    git(
        &bare,
        &[
            "remote",
            "add",
            "origin",
            "https://forge.example.test/owner/hgl-ai.git",
        ],
    );
    let review = root.join("review");
    checkout_with_origin(&review, &root.join("cache-mirror").display().to_string());
    let s = local_recipe_summary(root, &review, "hgl-ai");
    assert_eq!(s.status, BuildStatus::Pass, "{:?}", s.reason);
}

/// hgl-ai#2219: an unprefixed relative origin resolves under the checkout root.
#[test]
#[cfg(feature = "integration")]
fn a_local_origin_unprefixed_relative_path_resolves_under_the_checkout() {
    use crate::build::BuildStatus;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let review = root.join("review");
    checkout_with_origin(&review, "cache/source-cache");
    let source = review.join("cache/source-cache");
    checkout_with_origin(&source, "https://forge.example.test/owner/hgl-ai.git");
    let s = local_recipe_summary(root, &review, "hgl-ai");
    assert_eq!(s.status, BuildStatus::Pass, "{:?}", s.reason);
}

/// hgl-ai#2219: a plain directory inside another checkout is not that checkout, so it
/// does not borrow the enclosing repository's origin (hgl-ai#1196).
#[test]
#[cfg(feature = "integration")]
fn a_local_origin_plain_directory_inside_another_checkout_keeps_its_name() {
    use crate::build::BuildStatus;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let outer = root.join("hgl_core");
    checkout_with_origin(&outer, "https://forge.example.test/owner/hgl_core.git");
    let plain = outer.join("hgl-ai");
    std::fs::create_dir_all(&plain).unwrap();
    let review = root.join("review");
    checkout_with_origin(&review, &plain.display().to_string());
    let s = local_recipe_summary(root, &review, "hgl-ai");
    assert_eq!(s.status, BuildStatus::Pass, "{:?}", s.reason);
}

/// hgl-ai#2219: an originless bare hop must not erase a known cross-repository identity.
#[test]
#[cfg(feature = "integration")]
fn a_local_origin_originless_bare_hop_keeps_the_known_identity() {
    use crate::build::BuildStatus;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let store = root.join("core store.git");
    std::fs::create_dir_all(&store).unwrap();
    git(&store, &["init", "--quiet", "--bare", "-b", "main"]);
    let core = root.join("hgl_core");
    checkout_with_origin(&core, &store.display().to_string());
    let review = root.join("review");
    checkout_with_origin(&review, &core.display().to_string());
    let s = local_recipe_summary(root, &review, "hgl-ai");
    assert_eq!(s.status, BuildStatus::NotRun, "{:?}", s.reason);
    let reason = s.reason.unwrap_or_default();
    assert!(reason.contains("hgl_core"), "{reason}");
    assert!(reason.contains("hgl-ai"), "{reason}");
    assert!(s.steps.is_empty(), "{:?}", s.steps);
}

/// hgl-ai#2219: a percent-escaped file origin falls back to the decoded checkout path
/// when its bare origin has no origin remote.
#[test]
#[cfg(feature = "integration")]
fn a_local_origin_encoded_file_url_uses_the_decoded_bare_name() {
    use crate::build::BuildStatus;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let bare = root.join("hgl_core.git");
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--quiet", "--bare", "-b", "main"]);
    let encoded = bare.display().to_string().replace('_', "%5F");
    let review = root.join("review");
    checkout_with_origin(&review, &format!("file://{encoded}"));
    let s = local_recipe_summary(root, &review, "hgl-ai");
    assert_eq!(s.status, BuildStatus::NotRun, "{:?}", s.reason);
    let reason = s.reason.unwrap_or_default();
    assert!(reason.contains("hgl_core"), "{reason}");
    assert!(reason.contains("hgl-ai"), "{reason}");
    assert!(s.steps.is_empty(), "{:?}", s.steps);
}

/// hgl-ai#2219: an unprefixed relative origin with a slash before its colon is a local
/// path as Git classifies it.
#[test]
#[cfg(feature = "integration")]
fn a_local_origin_relative_path_with_a_colon_resolves() {
    use crate::build::BuildStatus;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let review = root.join("review");
    checkout_with_origin(&review, "cache/source:mirror");
    let source = review.join("cache/source:mirror");
    checkout_with_origin(&source, "https://forge.example.test/owner/hgl-ai.git");
    let s = local_recipe_summary(root, &review, "hgl-ai");
    assert_eq!(s.status, BuildStatus::Pass, "{:?}", s.reason);
}

/// hgl-ai#2219: a backslash is a literal Unix filename character, not a separator, so
/// an originless bare `mirror\hgl_core.git` does not supply a false hgl_core identity.
#[cfg(unix)]
#[test]
#[cfg(feature = "integration")]
fn a_local_origin_backslash_in_bare_name_is_not_a_separator() {
    use crate::build::BuildStatus;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let bare = root.join("mirror\\hgl_core.git");
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--quiet", "--bare", "-b", "main"]);
    let encoded = bare.display().to_string().replace('\\', "%5C");
    let review = root.join("review");
    checkout_with_origin(&review, &format!("file://{encoded}"));
    let s = local_recipe_summary(root, &review, "hgl-ai");
    assert_eq!(s.status, BuildStatus::Pass, "{:?}", s.reason);
}

/// hgl-ai#1196: a plain directory is no repository's checkout, even inside another
/// repository's tree (a test fixture under a target dir in a checkout, as on GitHub CI).
/// The enclosing repository's origin names another repository, and the recipe still runs.
#[test]
#[cfg(feature = "integration")]
fn a_plain_directory_inside_another_repository_runs_its_recipe() {
    use crate::build::BuildStatus;
    use crate::driver::{self, Meta, Options};
    use crate::exec::{Cancel, Workspace};
    let tmp = tempfile::tempdir().unwrap();
    let outer = tmp.path().join("outer");
    let src = outer.join("target/tmp/src");
    std::fs::create_dir_all(&src).unwrap();
    git(&outer, &["init", "--quiet"]);
    git(
        &outer,
        &[
            "remote",
            "add",
            "origin",
            "https://forge.example.test/owner/hgl_core.git",
        ],
    );
    let ex = Local::new(tmp.path().join("builder"), BTreeMap::new(), Git::default());
    let ws = Workspace {
        src: src.display().to_string(),
        build: tmp.path().join("build").display().to_string(),
        tmp: tmp.path().display().to_string(),
        job: None,
        clone: None,
        base_sha: None,
        slot: false,
    };
    let recipe = crate::Recipe::parse(
        "repo = \"demo\"\n[[step]]\nname = \"it\"\nrun = \"true\"\nmemcap_gb = 1\n",
    )
    .unwrap();
    let meta = Meta {
        repo: "demo".into(),
        ..Meta::default()
    };
    let opts = Options {
        log_dir: tmp.path().join("logs"),
        ..Options::default()
    };
    let d = driver::drive(
        &ex,
        &ws,
        &recipe,
        &meta,
        &opts,
        &Cancel::default(),
        &mut |_| {},
    );
    assert_eq!(
        d.summary.status,
        BuildStatus::Pass,
        "{:?}",
        d.summary.reason
    );
    assert_eq!(d.summary.steps.len(), 1, "{:?}", d.summary.steps);
}

/// hgl-ai#636: the recipe of [`a_step_reads_the_sources_it_needs_from_the_fetch`].
#[cfg(feature = "integration")]
const SOURCES: &str = r#"repo = "demo"

[[source]]
name = "date"
url = "https://example.invalid/date.tar.gz"
sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

[[source]]
name = "catch2"
url = "https://example.invalid/catch2.tar.gz"
sha256 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"

[[source]]
name = "unused"
url = "https://example.invalid/unused.tar.gz"
sha256 = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"

[[step]]
name = "configure"
run = 'echo "date=$HGL_AI_SOURCE_DATE"'
needs = ["source:date"]
memcap_gb = 1

[[step]]
name = "plain"
run = 'echo "date=${HGL_AI_SOURCE_DATE:-none}"'
memcap_gb = 1

[[step]]
name = "elsewhere"
run = "true"
platforms = ["OTHER"]
needs = ["source:unused"]

[[step]]
name = "tests"
run = "true"
needs = ["source:catch2"]
memcap_gb = 1
"#;

/// hgl-ai#636: the fetch is asked for the sources of the steps that run here, and no
/// other. A step that needs one sees its directory, as does every other step. Where the
/// executor stages none, a step that needs one is not run, and says why.
#[test]
#[cfg(feature = "integration")]
fn a_step_reads_the_sources_it_needs_from_the_fetch() {
    use crate::build::{BuildStatus, Platform, StepStatus};
    use crate::driver::{self, Meta, Options};
    use crate::exec::{Cancel, Workspace};
    let here = Platform::current().unwrap();
    let other = [Platform::Linux, Platform::Macos, Platform::Windows]
        .into_iter()
        .find(|p| *p != here)
        .unwrap();
    let recipe = crate::Recipe::parse(&SOURCES.replace("OTHER", other.as_str())).unwrap();
    let run = |fetch: Fetch| {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let ex = OfflineFetch {
            inner: Local::new(tmp.path().join("builder"), BTreeMap::new(), Git::default()),
            fetched: Default::default(),
            fetch,
            asked: Default::default(),
            places: Default::default(),
            origin_url: None,
        };
        let ws = Workspace {
            src: src.display().to_string(),
            build: tmp.path().join("build").display().to_string(),
            tmp: tmp.path().display().to_string(),
            job: None,
            clone: None,
            base_sha: None,
            slot: false,
        };
        let logs = tmp.path().join("logs");
        let opts = Options {
            log_dir: logs.clone(),
            keep_going: true,
            ..Options::default()
        };
        let d = driver::drive(
            &ex,
            &ws,
            &recipe,
            &Meta::default(),
            &opts,
            &Cancel::default(),
            &mut |_| {},
        );
        let log = |step: &str| std::fs::read_to_string(logs.join(format!("{step}.log"))).ok();
        let logs = [log("configure"), log("plain")];
        (d.summary, ex.asked.into_inner().unwrap(), logs)
    };

    let (s, asked, [configure, plain]) = run(Fetch::Stage("/sources".into()));
    assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
    assert_eq!(asked, ["date", "catch2"]);
    let want = format!("date=/sources/{}\n", "a".repeat(64));
    assert_eq!(configure.as_deref(), Some(want.as_str()));
    assert_eq!(plain.as_deref(), Some(want.as_str()));

    let (s, _, [configure, plain]) = run(Fetch::NoSources);
    assert_eq!(s.status, BuildStatus::NotRun, "{s:?}");
    let status = |name: &str| s.steps.iter().find(|st| st.name == name).unwrap();
    assert_eq!(status("configure").status, StepStatus::NotRun);
    assert_eq!(
        status("configure").reason.as_deref(),
        Some("needs source:date: this builder does not stage sources")
    );
    assert_eq!(status("plain").status, StepStatus::Pass);
    assert_eq!(status("tests").status, StepStatus::NotRun);
    assert_eq!(configure, None);
    assert_eq!(plain.as_deref(), Some("date=none\n"));
}

/// No second try.
struct Never;
impl crate::exec::Again for Never {
    fn again(&mut self, _: &crate::exec::Cancel) -> bool {
        false
    }
}

/// The declared artifacts of a step share its limit. Each packed file has it alone.
#[test]
fn a_packed_file_leaves_the_limit_of_the_next_one_whole() {
    use crate::exec::{Cancel, Spent, Tries, Workspace};
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let dir = |name: &str| root.join("work").join(name).display().to_string();
    let ws = Workspace {
        src: dir("src"),
        build: dir("build"),
        tmp: dir("tmp"),
        job: Some(root.join("work").display().to_string()),
        clone: None,
        base_sha: None,
        slot: false,
    };
    std::fs::create_dir_all(&ws.src).unwrap();
    for (name, size) in [("a", 600), ("b", 600), ("c", 1001)] {
        std::fs::write(std::path::Path::new(&ws.src).join(name), vec![0; size]).unwrap();
    }
    let ex = Local::new(root.join("builder"), Default::default(), Git::default());
    for (mut spent, names) in [(Spent::each(), &["a", "b"][..]), (Spent::default(), &["a"])] {
        let dest = root.join(names.concat());
        let target = crate::exec::ArtifactTarget {
            dir: &dest,
            kept: &[],
            spent: &mut spent,
            seen: &mut Default::default(),
            limit: 1000,
            again: &mut Tries::new(Default::default()),
        };
        let all = ["a", "b", "c"].map(String::from);
        let got = ex.collect(&ws, ".", &all, &[], target, &Cancel::default());
        let kept: Vec<_> = names.iter().map(|name| dest.join(name)).collect();
        assert_eq!(got.files, kept, "{got:?}");
    }
}

/// hgl-ai#4038: the destination cannot be made until the first try is over.
#[test]
fn a_local_copy_that_the_host_fails_is_tried_again() {
    use crate::exec::{Again, ArtifactTarget, Cancel, Workspace};
    use std::fs;
    struct Repair(std::path::PathBuf, bool, u32);
    impl Again for Repair {
        fn again(&mut self, _: &Cancel) -> bool {
            self.2 += 1;
            if self.1 {
                fs::remove_file(&self.0).unwrap();
            }
            self.1
        }
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let src = root.join("work/src");
    fs::create_dir_all(&src).unwrap();
    for name in ["a.txt", "b.txt"] {
        fs::write(src.join(name), name).unwrap();
    }
    let ex = Local::new(root.join("builder"), Default::default(), Git::default());
    let dir = |name: &str| root.join("work").join(name).display().to_string();
    let ws = Workspace {
        src: dir("src"),
        build: dir("build"),
        tmp: dir("tmp"),
        job: Some(root.join("work").display().to_string()),
        clone: None,
        base_sha: None,
        slot: false,
    };
    for repaired in [true, false] {
        let dest = root.join(format!("collected-{repaired}"));
        fs::write(&dest, "in the way").unwrap();
        let mut again = Repair(dest.clone(), repaired, 0);
        let target = ArtifactTarget {
            dir: &dest,
            kept: &[],
            spent: &mut Default::default(),
            seen: &mut Default::default(),
            limit: u64::MAX,
            again: &mut again,
        };
        let got = ex.collect(&ws, ".", &["*.txt".into()], &[], target, &Cancel::default());
        assert_eq!(got.left_out, Vec::<String>::new());
        if repaired {
            assert_eq!(got.files, [dest.join("a.txt"), dest.join("b.txt")]);
            assert_eq!(fs::read(&got.files[0]).unwrap(), b"a.txt");
            assert!(got.fault().is_none());
        } else {
            assert_eq!(got.files, Vec::<std::path::PathBuf>::new());
            assert_eq!(got.lost.len(), 2, "{got:?}");
            let why = got.fault().unwrap().to_string();
            assert!(
                why.contains(": a.txt: ") && why.contains("; b.txt: "),
                "{why}"
            );
        }
        assert_eq!(again.2, if repaired { 1 } else { 2 });
    }
}

#[test]
fn artifacts_are_regular_files_opened_within_the_workspace() {
    use crate::exec::{Cancel, Workspace};
    use std::{fs, os::unix::fs::symlink};
    let root = tempfile::tempdir().unwrap();
    let job = root.path().join("job");
    let src = job.join("src");
    let build = job.join("build");
    let other = root.path().join("other");
    for path in [&src, &build, &other] {
        fs::create_dir_all(path).unwrap();
    }
    fs::write(build.join("inside.xml"), b"inside").unwrap();
    fs::write(other.join("outside.xml"), b"outside").unwrap();
    symlink(&other, src.join("alias")).unwrap();
    symlink(other.join("outside.xml"), src.join("leaf.xml")).unwrap();
    let env = vec![
        ("OTHER".into(), other.display().to_string()),
        ("BUILD".into(), build.display().to_string()),
    ];
    let patterns = [
        "alias/*.xml",
        "$OTHER/*.xml",
        "*.xml",
        "../../other/*.xml",
        "$BUILD/*.xml",
    ]
    .map(str::to_owned);
    let ex = Local::new(
        root.path().join("builder"),
        Default::default(),
        Git::default(),
    );
    for daemon in [true, false] {
        let ws = Workspace {
            src: src.display().to_string(),
            build: build.display().to_string(),
            tmp: job.join("tmp").display().to_string(),
            job: daemon.then(|| job.display().to_string()),
            clone: None,
            base_sha: None,
            slot: false,
        };
        let dest = root.path().join(format!("collected-{daemon}"));
        let target = crate::exec::ArtifactTarget {
            dir: &dest,
            kept: &[],
            spent: &mut Default::default(),
            seen: &mut Default::default(),
            limit: u64::MAX,
            again: &mut Never,
        };
        let got = ex.collect(&ws, ".", &patterns, &env, target, &Cancel::default());
        assert_eq!(got.left_out, ["leaf.xml is not a regular file"]);
        let saved = got.files;
        assert_eq!(saved, [dest.join("inside.xml")]);
        assert_eq!(fs::read(&saved[0]).unwrap(), b"inside");
        // hgl-ai#3009: where `dest` takes two spellings for one name, both are one file,
        // as these two are.
        let kept = [dest.join("Inside.xml")];
        fs::write(&kept[0], b"newer").unwrap();
        // A volume that ignores case has done so already.
        if fs::read(&saved[0]).unwrap() != b"newer" {
            fs::remove_file(&saved[0]).unwrap();
            fs::hard_link(&kept[0], &saved[0]).unwrap();
        }
        for (kept, new) in [(&kept[..], false), (&[dest.join("other.xml")], true)] {
            let target = crate::exec::ArtifactTarget {
                dir: &dest,
                kept,
                spent: &mut Default::default(),
                seen: &mut Default::default(),
                limit: u64::MAX,
                again: &mut Never,
            };
            let got = ex.collect(&ws, ".", &patterns, &env, target, &Cancel::default());
            assert_eq!(!got.files.is_empty(), new, "{kept:?}");
            assert_eq!(got.left_out.len(), 1, "{got:?}");
        }
    }
}

/// hgl-ai#3897: a file that is not kept is named, with its size and the limit.
#[test]
fn an_artifact_that_is_not_kept_is_named_with_its_size_and_the_limit() {
    use crate::exec::{Cancel, Workspace};
    use std::{fs, os::unix::ffi::OsStrExt as _};
    let root = tempfile::tempdir().unwrap();
    let job = root.path().canonicalize().unwrap().join("work");
    let src = job.join("src");
    fs::create_dir_all(src.join("out/dir.tar")).unwrap();
    for (name, size) in [("a.tar", 3 << 20), ("b.tar", 1 << 20), ("c.tar", 2 << 20)] {
        let file = fs::File::create(src.join("out").join(name)).unwrap();
        file.set_len(size).unwrap();
    }
    // Not every file system takes such a name.
    let odd = src
        .join("out")
        .join(std::ffi::OsStr::from_bytes(b"\xff.tar"));
    let odd = fs::write(odd, b"").is_ok();
    let ex = Local::new(
        root.path().join("builder"),
        Default::default(),
        Git::default(),
    );
    let ws = Workspace {
        src: src.display().to_string(),
        build: job.join("build").display().to_string(),
        tmp: job.join("tmp").display().to_string(),
        job: Some(job.display().to_string()),
        clone: None,
        base_sha: None,
        slot: false,
    };
    let collect = |dest: &str, limit: u64, files: usize| {
        let mut spent = crate::exec::Spent {
            files,
            ..Default::default()
        };
        let target = crate::exec::ArtifactTarget {
            dir: &root.path().join(dest),
            kept: &[],
            spent: &mut spent,
            seen: &mut Default::default(),
            limit,
            again: &mut Never,
        };
        let patterns = ["out/*.tar".to_owned()];
        let mut got = ex.collect(&ws, ".", &patterns, &[], target, &Cancel::default());
        got.left_out.retain(|left| !left.contains("UTF-8"));
        got
    };
    let names = |got: &crate::exec::Collected| {
        let name = |p: &std::path::PathBuf| p.file_name().unwrap().to_str().unwrap().to_owned();
        got.files.iter().map(name).collect::<Vec<_>>()
    };
    let got = collect("small", 2 << 20, 0);
    assert_eq!(names(&got), ["b.tar"]);
    assert_eq!(
        got.left_out,
        [
            "a.tar (3M): a step keeps 2M of artifacts (step_artifacts_mib)",
            "c.tar (2M): a step keeps 2M of artifacts (step_artifacts_mib), 1M used",
            "dir.tar is not a regular file",
        ]
    );
    let why = got.why().unwrap();
    assert!(why.starts_with("artifact left out: a.tar (3M): "), "{why}");
    let got = collect("full", u64::MAX, crate::exec::ARTIFACT_FILES - 1);
    assert_eq!(names(&got), ["a.tar"]);
    assert_eq!(
        got.left_out[0],
        "b.tar (1M): a step keeps at most 100 files"
    );
    // Without a limit only the directory and the odd name are left.
    let got = collect("all", u64::MAX, 0);
    assert_eq!(names(&got), ["a.tar", "b.tar", "c.tar"]);
    assert_eq!(got.left_out, ["dir.tar is not a regular file"]);
    if odd {
        let patterns = ["out/*.tar".to_owned()];
        let target = crate::exec::ArtifactTarget {
            dir: &root.path().join("odd"),
            kept: &[],
            spent: &mut Default::default(),
            seen: &mut Default::default(),
            limit: u64::MAX,
            again: &mut Never,
        };
        let got = ex.collect(&ws, ".", &patterns, &[], target, &Cancel::default());
        assert!(got.left_out.iter().any(|left| left.contains("not UTF-8")));
    }
}
