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

crate::integration_items!("src_tests_local_tests.rs");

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
    steps: std::sync::Mutex<Vec<String>>,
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
            steps: Default::default(),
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
        crate::exec::FetchInputs { steps, sources }: crate::exec::FetchInputs<'_>,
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
        self.steps
            .lock()
            .unwrap()
            .extend(steps.iter().map(|s| s.name.clone()));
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
        only: Some(vec!["clippy".into()]),
        log_dir: tmp.path().join("logs"),
        ..Options::default()
    };
    let recipe = crate::Recipe::parse(
        "repo = \"demo\"\n[[step]]\nname = \"clippy\"\nrun = 'cargo clippy --locked'\nmemcap_gb = 1\n\
         [[step]]\nname = \"other\"\nrun = 'cargo test --manifest-path other/Cargo.toml'\nmemcap_gb = 1\n",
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
    assert_eq!(*ex.steps.lock().unwrap(), ["clippy"]);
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
            below: &[],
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
            below: &[],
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
            below: &[],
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
                below: &[],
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

struct ArtifactFixture {
    root: tempfile::TempDir,
    job: std::path::PathBuf,
    ex: Local,
    ws: crate::exec::Workspace,
}

impl ArtifactFixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let job = root.path().canonicalize().unwrap().join("work");
        let ex = Local::new(
            root.path().join("builder"),
            Default::default(),
            Git::default(),
        );
        let ws = crate::exec::Workspace {
            src: job.join("src").display().to_string(),
            build: job.join("build").display().to_string(),
            tmp: job.join("tmp").display().to_string(),
            job: Some(job.display().to_string()),
            clone: None,
            base_sha: None,
            slot: false,
        };
        Self { root, job, ex, ws }
    }
}

/// hgl-ai#3897: a file that is not kept is named, with its size and the limit.
#[test]
fn an_artifact_that_is_not_kept_is_named_with_its_size_and_the_limit() {
    use crate::exec::Cancel;
    use std::{fs, os::unix::ffi::OsStrExt as _};
    let f = ArtifactFixture::new();
    let src = f.job.join("src");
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
    let collect = |dest: &str, limit: u64, files: usize| {
        let mut spent = crate::exec::Spent {
            files,
            ..Default::default()
        };
        let target = crate::exec::ArtifactTarget {
            dir: &f.root.path().join(dest),
            below: &[],
            kept: &[],
            spent: &mut spent,
            seen: &mut Default::default(),
            limit,
            again: &mut Never,
        };
        let patterns = ["out/*.tar".to_owned()];
        let mut got =
            f.ex.collect(&f.ws, ".", &patterns, &[], target, &Cancel::default());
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
            dir: &f.root.path().join("odd"),
            below: &[],
            kept: &[],
            spent: &mut Default::default(),
            seen: &mut Default::default(),
            limit: u64::MAX,
            again: &mut Never,
        };
        let got =
            f.ex.collect(&f.ws, ".", &patterns, &[], target, &Cancel::default());
        assert!(got.left_out.iter().any(|left| left.contains("not UTF-8")));
    }
}

/// hgl-ai#8610: of two files with one path below their roots, neither pass takes the second.
#[test]
fn a_file_with_the_path_of_another_one_is_left_out_over_both_passes() {
    use crate::exec::{ArtifactTarget, Cancel, Spent};
    use std::{collections::BTreeSet, fs, path::PathBuf};
    let f = ArtifactFixture::new();
    for part in ["src", "build"] {
        fs::create_dir_all(f.job.join(part).join("bin")).unwrap();
        fs::write(f.job.join(part).join("bin/tool"), part).unwrap();
    }
    let dest = f.root.path().join("collected");
    let collect = |below: &[String], spent: &mut Spent, patterns: &[&str], kept: &[PathBuf]| {
        let target = ArtifactTarget {
            dir: &dest,
            below,
            kept,
            spent,
            seen: &mut BTreeSet::new(),
            limit: u64::MAX,
            again: &mut Never,
        };
        let patterns: Vec<_> = patterns.iter().map(|p| (*p).to_owned()).collect();
        let env = [("BUILD".to_owned(), f.ws.build.clone())];
        f.ex.collect(&f.ws, ".", &patterns, &env, target, &Cancel::default())
    };
    let below = [f.ws.src.clone(), f.ws.build.clone()];
    let left = ["tool has the path of another artifact, bin/tool"];
    let saved = dest.join("bin/tool");
    let mut spent = Spent::default();
    let got = collect(&below, &mut spent, &["bin/*", "$BUILD/bin/*"], &[]);
    assert_eq!(got.files, std::slice::from_ref(&saved));
    assert_eq!(got.left_out, left);
    assert_eq!(fs::read(&saved).unwrap(), b"src");
    // The retry wrote the one, and the first attempt the other.
    let mut spent = Spent::default();
    let got = collect(&below, &mut spent, &["$BUILD/bin/*"], &[]);
    assert_eq!((got.files.len(), got.left_out.len()), (1, 0));
    let kept = got.files;
    let got = collect(&below, &mut spent, &["bin/*"], &kept);
    assert_eq!(
        (got.files.len(), got.left_out),
        (0, left.map(String::from).into())
    );
    // The same file again is no other one.
    let got = collect(&below, &mut spent, &["$BUILD/bin/*"], &[]);
    assert_eq!((got.files.len(), got.left_out.len()), (1, 0));
    // By their names alone the later one still replaces the first.
    let mut spent = Spent::default();
    let got = collect(&[], &mut spent, &["bin/*", "$BUILD/bin/*"], &[]);
    assert_eq!((got.files.len(), got.left_out.len()), (2, 0));
    assert_eq!(fs::read(dest.join("tool")).unwrap(), b"build");
}

/// hgl-ai#8610: two artifacts with one relative path fail the step when paths are kept.
#[test]
fn two_artifacts_with_one_path_fail_the_step() {
    use crate::build::{StepStatus, StepSummary};
    use crate::driver::Options;
    use crate::exec::Cancel;
    use std::{collections::BTreeSet, fs};
    let f = ArtifactFixture::new();
    for (rel, body) in [
        ("src/units/demo/out/bin/democ", "first"),
        ("build/out/bin/democ", "second"),
    ] {
        let file = f.job.join(rel);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, body).unwrap();
    }
    let step = crate::Recipe::parse(
        "repo='hgl-ai'\n\
         [[step]]\nname='build'\nrun='build'\ncwd='units/demo'\n\
         artifacts=['out/bin/*','$HGL_AI_BUILD_DIR/out/bin/*']\n",
    )
    .unwrap()
    .steps
    .remove(0);
    let opts = Options {
        artifact_paths: true,
        log_dir: f.root.path().join("logs"),
        ..Default::default()
    };
    let env = [("HGL_AI_BUILD_DIR".to_owned(), f.ws.build.clone())];
    let mut st = StepSummary::new("build", StepStatus::Pass);
    let (_, left_out) = crate::driver::collect_artifacts(
        &f.ex,
        &f.ws,
        (&step, &env),
        &opts,
        &Cancel::default(),
        &mut BTreeSet::new(),
        &mut st,
    );
    assert!(left_out);
    assert_eq!(st.status, StepStatus::Fail);
    assert_eq!(
        st.reason.as_deref(),
        Some("artifact left out: democ has the path of another artifact, out/bin/democ")
    );
    assert_eq!(st.artifacts, ["artifacts/build/out/bin/democ"]);
    assert_eq!(
        fs::read(f.root.path().join("logs/artifacts/build/out/bin/democ")).unwrap(),
        b"first"
    );
}

/// hgl-ai#8918: the builder refuses to keep an artifact whose name has a line break.
#[test]
fn collect_refuses_artifact_name_with_line_break() {
    use crate::exec::Cancel;
    use std::fs;
    let f = ArtifactFixture::new();
    let out = f.job.join("src/out");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("good.txt"), "ok").unwrap();
    if fs::write(out.join("bad\nname.txt"), "nope").is_err() {
        return;
    }
    let patterns = ["out/*.txt".to_owned()];
    let target = crate::exec::ArtifactTarget {
        dir: &f.root.path().join("kept"),
        below: &[],
        kept: &[],
        spent: &mut Default::default(),
        seen: &mut Default::default(),
        limit: u64::MAX,
        again: &mut Never,
    };
    let got =
        f.ex.collect(&f.ws, ".", &patterns, &[], target, &Cancel::default());
    assert_eq!(got.files.len(), 1);
    assert!(got.files[0].ends_with("good.txt"));
    assert_eq!(got.left_out.len(), 1, "{:?}", got.left_out);
    assert!(
        got.left_out[0].contains("has a line break in its name"),
        "{:?}",
        got.left_out
    );
}
