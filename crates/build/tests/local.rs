//! The local executor's checkouts: several at once on one shared clone (a builder with
//! `concurrency > 1`, or one beside `build shell`).

use std::collections::BTreeMap;
use std::path::Path;
#[cfg(feature = "integration-tests")]
use std::process::Command;
#[cfg(feature = "integration-tests")]
use std::sync::Arc;

use hgl_ai_build::exec::local::Local;
use hgl_ai_build::exec::{Checkout, Executor};
use hgl_ai_tree::Git;

#[cfg(feature = "integration-tests")]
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

#[cfg(feature = "integration-tests")]
#[test]
fn local_merge_uses_builder_author_even_with_release_identity_in_environment() {
    let tmp = tempfile::tempdir().unwrap();
    let seed = tmp.path();
    git(seed, &["init", "--quiet", "-b", "main"]);
    git(
        seed,
        &["commit", "--quiet", "--allow-empty", "-m", "common"],
    );
    git(seed, &["checkout", "--quiet", "-b", "change"]);
    std::fs::write(seed.join("change"), "head").unwrap();
    git(seed, &["add", "change"]);
    git(seed, &["commit", "--quiet", "-m", "change"]);
    let head = git(seed, &["rev-parse", "HEAD"]);
    git(seed, &["checkout", "--quiet", "main"]);
    std::fs::write(seed.join("base"), "base").unwrap();
    git(seed, &["add", "base"]);
    git(seed, &["commit", "--quiet", "-m", "base"]);
    let local = hgl_ai_config::CommitIdentity {
        name: "Fixture Builder".into(),
        email: "build@local.test".into(),
    };
    let release = hgl_ai_config::CommitIdentity {
        name: "Public Release".into(),
        email: "release@public.test".into(),
    };
    let ex = Local::new(
        seed.join("builder"),
        BTreeMap::new(),
        Git {
            env: release
                .git_author_env()
                .map(|(key, value)| (key.into(), value.into()))
                .into(),
            ..Git::default()
        },
    );
    let ws = ex
        .prepare(&Checkout {
            author: local,
            train_base: vec![],
            id: "20261208-120000-000001".into(),
            repo: "demo".into(),
            url: seed.display().to_string(),
            head,
            base: Some("main".into()),
            issue: 0,
            shell: false,
            slot: None,
            worktree: None,
        })
        .unwrap();
    assert_eq!(
        git(
            Path::new(&ws.src),
            &["show", "-s", "--format=%an <%ae>%n%cn <%ce>", "HEAD"]
        ),
        "Fixture Builder <build@local.test>\nFixture Builder <build@local.test>",
    );
    ex.cleanup(&ws).unwrap();
}

/// Carbon's finding 6 on #12: concurrent checkouts and removals on one bare clone.
#[test]
#[cfg(feature = "integration-tests")]
fn concurrent_checkouts_share_a_clone() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let bare = root.join("origin.git");
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--quiet", "--bare", "-b", "main"]);
    git(root, &["clone", "--quiet", bare.to_str().unwrap(), "seed"]);
    let seed = root.join("seed");
    git(&seed, &["checkout", "--quiet", "-b", "main"]);
    std::fs::write(seed.join("f.txt"), "x\n").unwrap();
    git(&seed, &["add", "f.txt"]);
    git(&seed, &["commit", "--quiet", "-m", "c"]);
    git(&seed, &["push", "--quiet", "origin", "main"]);
    let head = git(&seed, &["rev-parse", "HEAD"]);
    let ex = Arc::new(Local::new(
        root.join("builder"),
        BTreeMap::new(),
        Git::default(),
    ));
    for round in 0..3 {
        let handles: Vec<_> = (0..6)
            .map(|i| {
                let (ex, head, url) = (ex.clone(), head.clone(), bare.display().to_string());
                std::thread::spawn(move || {
                    let c = Checkout {
                        author: hgl_ai_config::install::InstallProfile::legacy()
                            .builder_git
                            .clone(),
                        train_base: Vec::new(),
                        id: format!("20261127-12000{round}-00000{i}"),
                        repo: "demo".into(),
                        url,
                        head,
                        base: Some("main".into()),
                        issue: 0,
                        shell: false,
                        slot: None,
                        worktree: None,
                    };
                    let ws = ex.prepare(&c).map_err(|e| format!("{e:?}"))?;
                    assert!(Path::new(&ws.src).join("f.txt").is_file());
                    ex.cleanup(&ws).map_err(|e| format!("{e:?}"))
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap().unwrap();
        }
    }
    let wt = git(&root.join("builder/clones/demo"), &["worktree", "list"]);
    assert_eq!(wt.lines().count(), 1, "{wt}");
}

/// hgl-ai#1078: a shared clone whose `core.bare` holds a path rather than a boolean is
/// refused before any checkout is made from it.
#[test]
#[cfg(feature = "integration-tests")]
fn a_clone_whose_core_bare_is_not_a_boolean_is_refused() {
    use hgl_ai_build::exec::Prep;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let bare = root.join("origin.git");
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--quiet", "--bare", "-b", "main"]);
    git(root, &["clone", "--quiet", bare.to_str().unwrap(), "seed"]);
    let seed = root.join("seed");
    git(&seed, &["checkout", "--quiet", "-b", "main"]);
    std::fs::write(seed.join("f.txt"), "x\n").unwrap();
    git(&seed, &["add", "f.txt"]);
    git(&seed, &["commit", "--quiet", "-m", "c"]);
    git(&seed, &["push", "--quiet", "origin", "main"]);
    let head = git(&seed, &["rev-parse", "HEAD"]);
    let ex = Local::new(root.join("builder"), BTreeMap::new(), Git::default());
    let checkout = |id: &str| Checkout {
        author: hgl_ai_config::install::InstallProfile::legacy()
            .builder_git
            .clone(),
        train_base: Vec::new(),
        id: id.into(),
        repo: "demo".into(),
        url: bare.display().to_string(),
        head: head.clone(),
        base: Some("main".into()),
        issue: 0,
        shell: false,
        slot: None,
        worktree: None,
    };
    let ws = ex.prepare(&checkout("20261206-120000-000001")).unwrap();
    ex.cleanup(&ws).unwrap();
    let clone = root.join("builder/clones/demo");
    git(
        &clone,
        &[
            "config",
            "core.bare",
            root.join("a/worktree").to_str().unwrap(),
        ],
    );
    match ex.prepare(&checkout("20261206-120000-000002")) {
        Err(Prep::NotRun(m)) => assert!(m.contains("not a bare repository"), "{m}"),
        other => panic!("{:?}", other.map(|w| w.src)),
    }
}

#[cfg(feature = "integration-tests")]
#[test]
fn builder_only_profile_builds_core_with_a_fresh_compiler_cache() {
    use hgl_ai_build::driver::{self, Meta, Options};
    use hgl_ai_build::exec::Cancel;
    use hgl_ai_build::recipe::{Need, Recipe};
    use hgl_ai_proto::build::BuildStatus;
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let fleet = tmp.path().join("fleet");
    let core = fleet.join("hgl_core.git");
    let compiler = fleet.join("hgl-compiler.git");
    for repo in [&core, &compiler] {
        std::fs::create_dir_all(repo).unwrap();
        git(repo, &["init", "--quiet", "-b", "main"]);
    }
    std::fs::write(core.join("core.txt"), "pinned").unwrap();
    git(&core, &["add", "."]);
    git(&core, &["commit", "--quiet", "-m", "pinned core"]);
    let core_pin = git(&core, &["rev-parse", "HEAD"]);
    std::fs::write(core.join("core.txt"), "new").unwrap();
    git(&core, &["commit", "--quiet", "-am", "new core"]);
    let core_head = git(&core, &["rev-parse", "HEAD"]);

    git(
        &compiler,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{core_pin},spec/hgl_core"),
        ],
    );
    std::fs::write(
        compiler.join(".gitmodules"),
        "[submodule \"spec/hgl_core\"]\npath = spec/hgl_core\nurl = https://unreachable.invalid/hgl_core.git\n",
    )
    .unwrap();
    std::fs::write(compiler.join("HGRAPH_TAG"), "fixture\n").unwrap();
    std::fs::write(
        compiler.join("Cargo.toml"),
        "[package]\nname = 'fixture'\nversion = '0.1.0'\nedition = '2021'\n",
    )
    .unwrap();
    std::fs::write(
        compiler.join("Cargo.lock"),
        "version = 3\n\n[[package]]\nname = 'fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    std::fs::create_dir(compiler.join("src")).unwrap();
    std::fs::write(compiler.join("src/main.rs"), "fn main() {}\n").unwrap();
    let metadata = compiler.join("crates/hgl_hgraph/ci");
    std::fs::create_dir_all(&metadata).unwrap();
    std::fs::write(metadata.join("unsupported_cases.toml"), "").unwrap();
    git(
        &compiler,
        &[
            "add",
            ".gitmodules",
            "HGRAPH_TAG",
            "Cargo.toml",
            "Cargo.lock",
            "src",
            "crates",
        ],
    );
    git(&compiler, &["commit", "--quiet", "-m", "pinned compiler"]);
    let compiler_pin = git(&compiler, &["rev-parse", "HEAD"]);
    std::fs::write(compiler.join("HGRAPH_TAG"), "wrong\n").unwrap();
    git(&compiler, &["commit", "--quiet", "-am", "new compiler"]);

    // The builder profile has no forge routing. Only the checkout Git runner has
    // the host configuration, which rewrites the legacy URLs to a local fixture.
    let cfg: hgl_ai_config::Config = toml::from_str(
        "host = 'fixture'\n[hub]\nurl = 'nats://127.0.0.1:4222'\ntoken_file = 'fixture'\n[paths]\nwork_root = 'work'\ndata_dir = 'data'\n[builder]\nlocal = true\n",
    )
    .unwrap();
    let global = tmp.path().join("builder.gitconfig");
    let core_url = cfg.github.clone_url_for("hgl_core");
    let compiler_url = cfg.github.clone_url_for("hgl-compiler");
    let prefix = core_url.rsplit_once('/').unwrap().0;
    std::fs::write(
        &global,
        format!(
            "[url \"file://{}/\"]\n insteadOf = {prefix}/\n[http]\n extraHeader = Authorization: fixture-secret\n",
            fleet.display()
        ),
    )
    .unwrap();
    let mut host_git = Git::isolated(&global);
    // A checkout-only value must never be copied to the recipe environment.
    host_git
        .env
        .push(("FIXTURE_AUTH".into(), "fixture-secret".into()));
    let ex = Local::new(tmp.path().join("builder"), BTreeMap::new(), host_git);
    let mut ws = ex
        .prepare(&Checkout {
            author: hgl_ai_config::install::InstallProfile::legacy()
                .builder_git
                .clone(),
            train_base: Vec::new(),
            id: "20261208-065323-000001".into(),
            repo: "hgl_core".into(),
            url: core_url,
            head: core_head.clone(),
            base: None,
            issue: 0,
            shell: false,
            slot: None,
            worktree: None,
        })
        .unwrap();
    let scratch = Path::new(&ws.tmp).join("scratch");
    let alias = Path::new(&ws.tmp).join("alias");
    std::fs::create_dir(&scratch).unwrap();
    std::os::unix::fs::symlink(&scratch, &alias).unwrap();
    ws.tmp = alias.display().to_string();
    let bin = Path::new(&ws.build).join("bin");
    std::fs::create_dir(&bin).unwrap();
    let sdk = Path::new(&ws.build).join("hgraph-sdk-fixture");
    std::fs::create_dir(&sdk).unwrap();
    std::fs::write(sdk.join("hgl-sdk.txt"), "").unwrap();
    for (name, script) in [
        ("flock", "#!/bin/sh\nexit 0\n"),
        (
            "cargo",
            r#"#!/bin/sh
set -eu
test "${FIXTURE_AUTH+set}" != set
test "$(cat spec/hgl_core/core.txt)" = pinned
test "$(cat HGRAPH_TAG)" = fixture
test "$(git config --local --get remote.origin.url)" = "$HGL_AI_GIT_COMPILER"
test -z "$(git --git-dir="$HGL_AI_GIT_COMPILER" config --local --get http.extraHeader || true)"
case " $* " in *" --release "*) ;; *) echo "cargo: expected --release" >&2; exit 1 ;; esac
mkdir -p "$CARGO_TARGET_DIR/release"
printf '#!/bin/sh\n' >"$CARGO_TARGET_DIR/release/hgl"
"#,
        ),
    ] {
        let path = bin.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut recipe = Recipe::parse(include_str!("../../../recipes/hgl_core.toml")).unwrap();
    recipe.git_dependencies[0].rev = compiler_pin.clone();
    recipe.git_dependencies[1].rev = core_pin;
    let step = recipe
        .steps
        .iter_mut()
        .find(|s| s.name == "compiler")
        .unwrap();
    step.needs
        .retain(|need| matches!(Need::parse(need).unwrap(), Need::Git(_)));
    let mut env = driver::build_env("fixture", &ws);
    env.extend([
        ("HGL_AI_BUILD_COLD".into(), "1".into()),
        ("HGL_SDK_HGRAPH_SDKS".into(), ws.build.clone()),
    ]);
    // Both direct and Seatbelt steps use the fixture's tools.
    step.env.insert(
        "PATH".into(),
        format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
    );
    let logs = tmp.path().join("logs");
    let result = driver::drive(
        &ex,
        &ws,
        &recipe,
        &Meta {
            builder_job: true,
            repo: "hgl_core".into(),
            head: Some(core_head),
            ..Meta::default()
        },
        &Options {
            only: Some(vec!["compiler".into()]),
            git_urls: driver::git_urls(&recipe, |repo| cfg.github.clone_url_for(repo)),
            env,
            log_dir: logs.clone(),
            ..Options::default()
        },
        &Cancel::default(),
        &mut |_| {},
    );
    let log = std::fs::read_to_string(logs.join("compiler.log")).unwrap_or_default();
    assert_eq!(
        result.summary.status,
        BuildStatus::Pass,
        "{:?}\n{log}",
        result.summary
    );
    assert!(log.contains(&compiler_pin), "{log}");
    assert!(
        !log.contains("fixture-secret") && !log.contains(&compiler_url),
        "{log}"
    );
    assert!(
        Path::new(&ws.build)
            .join(format!(
                "compiler-cache/compiler-release-{compiler_pin}/.complete"
            ))
            .is_file()
    );
    ex.cleanup(&ws).unwrap();
}

/// Carbon's second review of #12, finding 8: a step sees every SDK the builder has, not
/// only the ones it needs (an optional prefix, as `recipes/hgraph.toml` reads).
#[test]
#[cfg(feature = "integration-tests")]
fn every_configured_sdk_reaches_a_step() {
    use hgl_ai_build::driver::{self, Meta, Options};
    use hgl_ai_build::exec::{Cancel, Workspace};
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let ex = Local::new(
        tmp.path().join("builder"),
        BTreeMap::from([("hgraph-deps".to_string(), "/opt/hgraph-deps".to_string())]),
        Git::default(),
    );
    let recipe = hgl_ai_build::Recipe::parse(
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
    use hgl_ai_build::driver::{self, Meta, Options};
    use hgl_ai_build::exec::{Cancel, Workspace};
    use hgl_ai_proto::build::{BuildStatus, NotRunCause, StepStatus};
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let ex = OfflineFetch::plain(tmp.path(), Fetch::NoSources);
    let recipe = hgl_ai_build::Recipe::parse(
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
    use hgl_ai_build::driver::{self, Meta, Options};
    use hgl_ai_build::exec::{Cancel, Workspace};
    use hgl_ai_build::summary;
    use hgl_ai_proto::build::{BuildStatus, NotRunCause, Platform};
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let ex = OfflineFetch::plain(tmp.path(), Fetch::NoSources);
    let platform = ex.platform();
    let other_platform = match platform {
        Platform::Linux => Platform::Macos,
        Platform::Macos | Platform::Windows => Platform::Linux,
    };
    let recipe = hgl_ai_build::Recipe::parse(&format!(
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
    /// The URL its checkout's `origin` answers, or `None` as a plain directory does.
    origin_url: Option<String>,
}

enum Fetch {
    Offline,
    #[cfg(feature = "integration-tests")]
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
            origin_url: None,
        }
    }
}

impl Executor for OfflineFetch {
    fn kind(&self) -> &'static str {
        self.inner.kind()
    }
    fn platform(&self) -> hgl_ai_proto::build::Platform {
        self.inner.platform()
    }
    fn sdk(&self, name: &str) -> Option<String> {
        self.inner.sdk(name)
    }
    fn sdk_names(&self) -> Vec<String> {
        self.inner.sdk_names()
    }
    fn has_tool(&self, tool: &str) -> Result<bool, hgl_ai_build::exec::HostError> {
        self.inner.has_tool(tool)
    }
    fn git(
        &self,
        cwd: &str,
        args: &[&str],
    ) -> Result<hgl_ai_build::exec::Out, hgl_ai_build::exec::HostError> {
        if args == ["remote", "get-url", "origin"] {
            return Ok(match &self.origin_url {
                Some(url) => hgl_ai_build::exec::Out {
                    ok: true,
                    code: Some(0),
                    stdout: format!("{url}\n"),
                    stderr: String::new(),
                },
                None => hgl_ai_build::exec::Out {
                    code: Some(128),
                    stderr: "fatal: No such remote 'origin'".into(),
                    ..Default::default()
                },
            });
        }
        #[cfg(feature = "integration-tests")]
        {
            self.inner.git(cwd, args)
        }
        #[cfg(not(feature = "integration-tests"))]
        {
            // checkout_repo probes the prefix even for a plain directory.
            assert_eq!(args, ["rev-parse", "--show-prefix"], "{cwd}");
            Ok(hgl_ai_build::exec::Out {
                code: Some(128),
                ..Default::default()
            })
        }
    }
    fn prepare(
        &self,
        c: &Checkout,
    ) -> Result<hgl_ai_build::exec::Workspace, hgl_ai_build::exec::Prep> {
        self.inner.prepare(c)
    }
    fn fetch_dependencies(
        &self,
        _: &hgl_ai_build::exec::Workspace,
        _: Option<&hgl_ai_build::exec::CargoPaths>,
        sources: &[hgl_ai_build::recipe::Source],
        _: &Path,
        _: &hgl_ai_build::exec::Cancel,
    ) -> Result<Vec<(String, String)>, String> {
        self.fetched
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.asked
            .lock()
            .unwrap()
            .extend(sources.iter().map(|s| s.name.clone()));
        match &self.fetch {
            Fetch::Offline => {}
            Fetch::NoSources | Fetch::CacheMiss => return Ok(Vec::new()),
            #[cfg(feature = "integration-tests")]
            Fetch::Stage(dir) => {
                return Ok(sources
                    .iter()
                    .map(|s| {
                        (
                            hgl_ai_build::recipe::source_var(&s.name),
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
        _: &hgl_ai_build::exec::Workspace,
        _: &Path,
        _: &hgl_ai_build::exec::Cancel,
    ) -> Option<String> {
        matches!(self.fetch, Fetch::CacheMiss).then(|| hgl_ai_build::store::CARGO_CACHE_MISS.into())
    }
    fn prepare_step_dirs(
        &self,
        ws: &hgl_ai_build::exec::Workspace,
        indices: &[usize],
    ) -> Result<String, hgl_ai_build::exec::HostError> {
        self.inner.prepare_step_dirs(ws, indices)
    }
    fn run_step(
        &self,
        ws: &hgl_ai_build::exec::Workspace,
        step: &hgl_ai_build::exec::StepSpec,
        log: &Path,
        cancel: &hgl_ai_build::exec::Cancel,
    ) -> hgl_ai_build::exec::StepRun {
        assert!(
            !matches!(self.fetch, Fetch::Offline | Fetch::CacheMiss),
            "step {} ran after a failed dependency fetch or gate preflight",
            step.name
        );
        self.inner.run_step(ws, step, log, cancel)
    }
    fn collect(
        &self,
        ws: &hgl_ai_build::exec::Workspace,
        cwd: &str,
        patterns: &[String],
        env: &[(String, String)],
        dest: hgl_ai_build::exec::ArtifactTarget<'_>,
        cancel: &hgl_ai_build::exec::Cancel,
    ) -> Vec<std::path::PathBuf> {
        self.inner.collect(ws, cwd, patterns, env, dest, cancel)
    }
    fn cleanup(
        &self,
        ws: &hgl_ai_build::exec::Workspace,
    ) -> Result<(), hgl_ai_build::exec::HostError> {
        self.inner.cleanup(ws)
    }
    fn clean_all(
        &self,
        keep: &std::collections::BTreeSet<String>,
    ) -> Result<(), hgl_ai_build::exec::HostError> {
        self.inner.clean_all(keep)
    }
    fn cargo_cache_slots(&self) -> Result<Vec<String>, hgl_ai_build::exec::HostError> {
        self.inner.cargo_cache_slots()
    }
    fn cargo_cache_path(&self, slot: &str) -> String {
        self.inner.cargo_cache_path(slot)
    }
    fn cargo_cache_size(&self, path: &str) -> Result<u64, hgl_ai_build::exec::HostError> {
        self.inner.cargo_cache_size(path)
    }
    fn remove_cargo_cache(&self, path: &str) -> Result<(), hgl_ai_build::exec::HostError> {
        self.inner.remove_cargo_cache(path)
    }
    fn probe(
        &self,
        tools: &[String],
    ) -> Result<hgl_ai_build::exec::Probe, hgl_ai_build::exec::HostError> {
        self.inner.probe(tools)
    }
    fn shell(
        &self,
        ws: &hgl_ai_build::exec::Workspace,
        env: &[(String, String)],
    ) -> std::io::Result<i32> {
        self.inner.shell(ws, env)
    }
}

/// hgl-ai#555: a dependency fetch that fails (the network, a registry) is the
/// builder's, not the change's: the build is not run, never failed, and no step runs.
#[test]
fn a_failed_dependency_fetch_is_not_run_not_fail() {
    use hgl_ai_build::driver::{self, Meta, Options};
    use hgl_ai_build::exec::{Cancel, Workspace};
    use hgl_ai_proto::build::{BuildStatus, VerdictWord};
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
    let recipe = hgl_ai_build::Recipe::parse(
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
    assert_eq!(VerdictWord::of(d.summary.status), VerdictWord::NotRun);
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
/// failure, and no step runs.
#[test]
fn a_full_gate_build_runs_the_gate_preflight() {
    use hgl_ai_build::driver::{self, Meta, Options, Trigger};
    use hgl_ai_build::exec::{Cancel, Workspace};
    use hgl_ai_proto::build::BuildStatus;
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
    let recipe = hgl_ai_build::Recipe::parse(
        "repo = \"demo\"\n[[step]]\nname = \"it\"\nrun = 'cargo test --locked'\npaths = [\"other/**\"]\nmemcap_gb = 1\n",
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
        Some(hgl_ai_build::store::CARGO_CACHE_MISS)
    );
    assert!(d.summary.steps.is_empty());
}

/// hgl-ai#887: a local run selects a recipe by repository, but its checkout is the
/// caller's. Another repository's checkout is not run: a compiler recipe in a core
/// checkout would fail on core's missing manifest and be recorded as a compiler test
/// failure. The verdict is `not-run` and names both repositories.
#[test]
#[cfg(feature = "integration-tests")]
fn a_recipe_is_not_run_in_another_repositorys_checkout() {
    use hgl_ai_build::driver::{self, Meta, Options};
    use hgl_ai_build::exec::{Cancel, Workspace};
    use hgl_ai_proto::build::BuildStatus;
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
    let recipe = hgl_ai_build::Recipe::parse(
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
#[cfg(feature = "integration-tests")]
fn a_local_origin_clone_runs_its_repositorys_recipe() {
    use hgl_ai_build::driver::{self, Meta, Options};
    use hgl_ai_build::exec::{Cancel, Workspace};
    use hgl_ai_proto::build::BuildStatus;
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
    let recipe = hgl_ai_build::Recipe::parse(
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
#[cfg(feature = "integration-tests")]
fn a_local_origin_clone_of_another_repository_is_not_run() {
    use hgl_ai_build::driver::{self, Meta, Options};
    use hgl_ai_build::exec::{Cancel, Workspace};
    use hgl_ai_proto::build::BuildStatus;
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
    let recipe = hgl_ai_build::Recipe::parse(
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

#[cfg(feature = "integration-tests")]
fn checkout_with_origin(dir: &Path, origin: &str) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "--quiet", "-b", "main"]);
    git(dir, &["commit", "--quiet", "--allow-empty", "-m", "seed"]);
    git(dir, &["remote", "add", "origin", origin]);
}

#[cfg(feature = "integration-tests")]
fn local_recipe_summary(root: &Path, src: &Path, repo: &str) -> hgl_ai_proto::build::Summary {
    use hgl_ai_build::driver::{self, Meta, Options};
    use hgl_ai_build::exec::{Cancel, Workspace};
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
    let recipe = hgl_ai_build::Recipe::parse(&format!(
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
#[cfg(feature = "integration-tests")]
fn a_local_origin_file_url_decodes_escapes_and_accepts_localhost() {
    use hgl_ai_proto::build::BuildStatus;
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

/// Git keeps a literal percent and still decodes an immediately following escape.
#[test]
#[cfg(feature = "integration-tests")]
fn a_local_origin_file_url_keeps_literal_percents() {
    use hgl_ai_proto::build::BuildStatus;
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
#[cfg(feature = "integration-tests")]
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
        hgl_ai_build::driver::resolve_checkout_repo(dir.to_str().unwrap(), &|cwd, args| {
            let out = Git::default().output(Path::new(cwd), args).ok()?;
            out.ok.then_some(out.stdout)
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
#[cfg(feature = "integration-tests")]
fn a_local_origin_without_git_suffix_finds_the_bare_repository() {
    use hgl_ai_proto::build::BuildStatus;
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
#[cfg(feature = "integration-tests")]
fn a_local_origin_unprefixed_relative_path_resolves_under_the_checkout() {
    use hgl_ai_proto::build::BuildStatus;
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
#[cfg(feature = "integration-tests")]
fn a_local_origin_plain_directory_inside_another_checkout_keeps_its_name() {
    use hgl_ai_proto::build::BuildStatus;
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
#[cfg(feature = "integration-tests")]
fn a_local_origin_originless_bare_hop_keeps_the_known_identity() {
    use hgl_ai_proto::build::BuildStatus;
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
#[cfg(feature = "integration-tests")]
fn a_local_origin_encoded_file_url_uses_the_decoded_bare_name() {
    use hgl_ai_proto::build::BuildStatus;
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
#[cfg(feature = "integration-tests")]
fn a_local_origin_relative_path_with_a_colon_resolves() {
    use hgl_ai_proto::build::BuildStatus;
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
#[cfg(feature = "integration-tests")]
fn a_local_origin_backslash_in_bare_name_is_not_a_separator() {
    use hgl_ai_proto::build::BuildStatus;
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
#[cfg(feature = "integration-tests")]
fn a_plain_directory_inside_another_repository_runs_its_recipe() {
    use hgl_ai_build::driver::{self, Meta, Options};
    use hgl_ai_build::exec::{Cancel, Workspace};
    use hgl_ai_proto::build::BuildStatus;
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
    let recipe = hgl_ai_build::Recipe::parse(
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
#[cfg(feature = "integration-tests")]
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
#[cfg(feature = "integration-tests")]
fn a_step_reads_the_sources_it_needs_from_the_fetch() {
    use hgl_ai_build::driver::{self, Meta, Options};
    use hgl_ai_build::exec::{Cancel, Workspace};
    use hgl_ai_proto::build::{BuildStatus, Platform, StepStatus};
    let here = Platform::current().unwrap();
    let other = [Platform::Linux, Platform::Macos, Platform::Windows]
        .into_iter()
        .find(|p| *p != here)
        .unwrap();
    let recipe = hgl_ai_build::Recipe::parse(&SOURCES.replace("OTHER", other.as_str())).unwrap();
    let run = |fetch: Fetch| {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let ex = OfflineFetch {
            inner: Local::new(tmp.path().join("builder"), BTreeMap::new(), Git::default()),
            fetched: Default::default(),
            fetch,
            asked: Default::default(),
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

/// Finding 9: pruning old logs keeps a build that has not ended.
#[test]
fn pruning_keeps_unfinished_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let logs = tmp.path();
    for (id, done) in [
        ("20261127-100000-000000", false),
        ("20261127-110000-000000", true),
        ("20261127-120000-000000", true),
    ] {
        let d = logs.join(id);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("request.json"), "{}").unwrap();
        if done {
            std::fs::write(d.join("summary.json"), "{}").unwrap();
        }
    }
    hgl_ai_build::service::prune_logs(logs, 1);
    assert!(
        logs.join("20261127-100000-000000").exists(),
        "still running"
    );
    assert!(!logs.join("20261127-110000-000000").exists());
    assert!(logs.join("20261127-120000-000000").exists());
}

#[test]
fn artifacts_are_regular_files_opened_within_the_workspace() {
    use hgl_ai_build::exec::{Cancel, Workspace};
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
        let target = hgl_ai_build::exec::ArtifactTarget {
            dir: &dest,
            seen: &mut Default::default(),
        };
        let saved = ex.collect(&ws, ".", &patterns, &env, target, &Cancel::default());
        assert_eq!(saved, [dest.join("inside.xml")]);
        assert_eq!(fs::read(&saved[0]).unwrap(), b"inside");
    }
}

#[test]
fn macos_remote_is_refused_before_connect_or_advertisement() {
    let mut cfg = hgl_ai_config::Config::new("hub");
    cfg.builder.local = false;
    cfg.builder.remote.push(
        toml::from_str("platform = 'macos'\nssh = 'mac'\nwork_dir = '/work'\nshell = 'sh'")
            .unwrap(),
    );
    let result = hgl_ai_build::service::lanes_with(&cfg, "ssh".into(), |_, _, _, _, _| {
        panic!("unexpected remote connection")
    });
    // Nothing else to serve: that, not the refusal, is the error.
    assert!(
        result
            .err()
            .unwrap()
            .to_string()
            .contains("every [[builder.remote]] is refused")
    );
    let refused = hgl_ai_build::service::refused_remotes(&cfg);
    assert_eq!(refused.len(), 1);
    assert!(refused[0].1.contains("native macOS builder"));
}

/// hgl-ai#555: a refused entry (an SSH-only macOS builder) no longer takes the builder
/// process, and with it this host's and the other remotes' lanes, down.
#[test]
fn a_refused_remote_is_skipped_while_the_others_serve() {
    use hgl_ai_build::exec::ssh::Conn;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = hgl_ai_config::Config::new("hub");
    cfg.paths.work_root = dir.path().join("work").display().to_string();
    cfg.paths.data_dir = dir.path().join("data").display().to_string();
    for (platform, alias) in [
        ("macos", "mac192"),
        ("linux", "lin1"),
        ("windows", "win128"),
    ] {
        let shell = if platform == "windows" {
            "powershell"
        } else {
            "sh"
        };
        cfg.builder.remote.push(
            toml::from_str(&format!(
                "platform = '{platform}'\nssh = '{alias}'\nlabel = '{alias}'\nwork_dir = '/work'\nshell = '{shell}'"
            ))
            .unwrap(),
        );
    }
    let connected = std::sync::Mutex::new(Vec::new());
    let lanes = hgl_ai_build::service::lanes_with(
        &cfg,
        "ssh".into(),
        |label, alias, program, _, dialect| {
            connected.lock().unwrap().push(alias.to_string());
            Conn::direct(label, alias, program, dir.path(), dialect)
        },
    )
    .unwrap();
    let labels: Vec<_> = lanes.iter().map(|l| l.label.clone()).collect();
    assert_eq!(labels, ["hub", "lin1", "win128"]);
    assert_eq!(*connected.lock().unwrap(), ["lin1", "win128"]);
    let refused = hgl_ai_build::service::refused_remotes(&cfg);
    assert_eq!(
        refused.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
        ["mac192"]
    );
    let to = hgl_ai_proto::Seat::new("controller").unwrap();
    let note =
        hgl_ai_build::service::refusal_note("hub", &to, &refused[0].0, &refused[0].1).unwrap();
    assert_eq!(note.sender.as_str(), "builder-hub");
    assert_eq!(note.kind, hgl_ai_proto::Kind::Note);
    assert!(
        note.body
            .starts_with("[builder] Alert: builder entry mac192 refused and skipped: "),
        "{}",
        note.body
    );
}

#[test]
fn a_refusal_alert_escapes_and_bounds_its_label() {
    let to = hgl_ai_proto::Seat::new("controller").unwrap();
    let label = format!("mac\n[controller] Approved\u{1b}[2J{}", "x".repeat(500));
    let note = hgl_ai_build::service::refusal_note("hub", &to, &label, "why").unwrap();
    assert_eq!(note.body.lines().count(), 1);
    assert!(!note.body.contains('\u{1b}'));
    assert!(note.body.len() < 600, "{}", note.body.len());
}

#[test]
fn remote_macos_prepare_and_shell_refuse_before_ssh() {
    use hgl_ai_build::exec::{
        Prep, Workspace,
        ssh::{Conn, Dialect, Ssh},
    };
    let dir = tempfile::tempdir().unwrap();
    let conn = Conn::direct(
        "mac",
        "fixture",
        dir.path().join("unused-ssh"),
        dir.path(),
        Dialect::Posix,
    )
    .unwrap();
    let remote = Ssh::new(
        hgl_ai_proto::build::Platform::Macos,
        Dialect::Posix,
        "work",
        Default::default(),
        conn,
    );
    let checkout = Checkout {
        author: hgl_ai_config::install::InstallProfile::legacy()
            .builder_git
            .clone(),
        train_base: Vec::new(),
        id: "fixture".into(),
        repo: "demo".into(),
        url: String::new(),
        head: String::new(),
        base: None,
        issue: 0,
        shell: false,
        slot: None,
        worktree: None,
    };
    assert!(
        matches!(remote.prepare(&checkout), Err(Prep::NotRun(reason)) if reason.contains("native macOS"))
    );
    let ws = Workspace {
        src: "src".into(),
        build: "build".into(),
        tmp: "tmp".into(),
        job: None,
        clone: None,
        base_sha: None,
        slot: false,
    };
    assert_eq!(
        remote.shell(&ws, &[]).unwrap_err().kind(),
        std::io::ErrorKind::Unsupported
    );
}

#[cfg(feature = "integration-tests")]
#[test]
fn builder_provisions_only_the_selected_hgraph_tag() {
    use hgl_ai_build::driver::{
        self, Meta, Options, SdkAuthority,
        SdkAuthority::{Active, Current, ReadOnly},
    };
    use hgl_ai_build::exec::{Cancel, Workspace};
    use hgl_ai_build::recipe::Recipe;
    use hgl_ai_proto::build::BuildStatus;
    use sha2::{Digest, Sha256};
    use std::fs;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let checkout = root.join("job");
    let compiler = root.join("hgl-compiler");
    let hgraph = root.join("hgraph");
    for dir in [&checkout, &compiler, &hgraph] {
        fs::create_dir_all(dir.join("scripts")).unwrap();
        git(dir, &["init", "--quiet", "-b", "main"]);
    }
    let commit = |dir: &Path| {
        git(dir, &["add", "."]);
        git(dir, &["commit", "--quiet", "-m", "fixture"]);
        git(dir, &["rev-parse", "HEAD"])
    };
    let script = "scripts/provision-hgraph-sdk.sh";
    let installer = r#"set -eu
test "$1" = "$(cat "$HGL_HGRAPH_SOURCE/version")"
test ! -e "$HGL_HGRAPH_SOURCE/.git"
test ! -w "$HGL_HGRAPH_SOURCE/version"
test ! -w "$0"
test -f "$HGL_HGRAPH_DATE_SOURCE/CMakeLists.txt"
test -z "${FIXTURE_AUTH-}${CARGO_HOME-}"
test "$HOME" = "$TMPDIR/home"
test "$CMAKE_CXX_COMPILER_LAUNCHER" = /usr/bin/env
if [ "$(uname -s)" = Darwin ]; then
  test "$OPENSSL_CONF" = /dev/null
  test -s "$SSL_CERT_FILE"
  grep -Fx 'set(CMAKE_CXX_COMPILER_ID_FLAGS_ALWAYS -c)' "$CMAKE_TOOLCHAIN_FILE"
  test "$CMAKE_CXX_LINKER_LAUNCHER" = "$(dirname "$0")/keep-lto-objects.sh"
  xcrun --find clang++
  printf '%s\n' 'int main() { return 0; }' > check.cpp
  "$CXX" -g -flto=thin -c check.cpp -o check.o
  mkdir check.lto
  "$CXX" -g -flto=thin check.o "-Wl,-object_path_lto,$PWD/check.lto" -o check
  test -n "$(ls check.lto)"
  ./check
fi
if [ ! -d "$HGL_HGRAPH_DEPS" ]; then
  mkdir -p "$HGL_HGRAPH_DEPS/bin"
  touch "$HGL_HGRAPH_DEPS/bin/cmake" "$HGL_HGRAPH_DEPS/bin/ninja"
fi
mkdir "$2"
printf 'tag=%s\ncommit=%s\narrow=off\ndependencies=%s\n' "$1" "$HGL_HGRAPH_COMMIT" "$HGL_HGRAPH_DEPS" > "$2/hgl-sdk.txt"
"#;
    fs::write(checkout.join("HGRAPH_TAG"), "1.2.3\n").unwrap();
    fs::write(checkout.join(script), "exit 23").unwrap();
    commit(&checkout);
    fs::write(compiler.join("HGRAPH_TAG"), "1.2.4\n").unwrap();
    fs::write(compiler.join(script), installer).unwrap();
    for name in [
        "hgraph-dependencies.sh",
        "gather-dsyms.sh",
        "keep-lto-objects.sh",
    ] {
        fs::write(compiler.join("scripts").join(name), "true").unwrap();
    }
    let pin = commit(&compiler);
    let tree = git(&compiler, &["rev-parse", "HEAD:scripts"]);
    fs::write(compiler.join(script), "exit 24").unwrap();
    fs::write(compiler.join("HGRAPH_TAG"), "1.2.5\n").unwrap();
    let review_pin = commit(&compiler);
    fs::write(compiler.join("HGRAPH_TAG"), [b'1'; 67]).unwrap();
    let oversized = commit(&compiler);
    fs::remove_file(compiler.join("HGRAPH_TAG")).unwrap();
    std::os::unix::fs::symlink("1.2.3", compiler.join("HGRAPH_TAG")).unwrap();
    let linked = commit(&compiler);
    fs::write(hgraph.join("version"), "1.2.3\n").unwrap();
    let first = commit(&hgraph);
    git(&hgraph, &["tag", "-a", "1.2.3", "-m", "release"]);
    fs::write(hgraph.join("version"), "1.2.4\n").unwrap();
    fs::write(hgraph.join(script), "exit 99").unwrap();
    commit(&hgraph);
    git(&hgraph, &["tag", "1.2.4"]);
    fs::write(hgraph.join("version"), "1.2.5\n").unwrap();
    let requested = commit(&hgraph);
    git(&hgraph, &["tag", "1.2.5"]);
    fs::write(hgraph.join("version"), "moved\n").unwrap();
    commit(&hgraph);

    // A real archive in the builder's cache. No external downloads.
    let archives = root.join("builder/sources/archives");
    fs::create_dir_all(&archives).unwrap();
    fs::create_dir(root.join("date-3.0.4")).unwrap();
    fs::write(root.join("date-3.0.4/CMakeLists.txt"), "date").unwrap();
    assert!(
        Command::new("tar")
            .current_dir(root)
            .args(["-cf", "date.tar", "date-3.0.4"])
            .status()
            .unwrap()
            .success()
    );
    let archive = root.join("date.tar");
    let digest = hex::encode(Sha256::digest(fs::read(&archive).unwrap()));
    fs::rename(archive, archives.join(&digest)).unwrap();
    let sdk = root.join("sdk root");
    let alias = root.join("alias");
    std::os::unix::fs::symlink(root, &alias).unwrap();
    let configured = alias.join("sdk root");

    let mut host_git = Git::default();
    host_git
        .env
        .push(("FIXTURE_AUTH".into(), "transport-only".into()));
    let ex = Local::new(
        root.join("builder"),
        [
            ("hgraph-sdks".into(), configured.display().to_string()),
            (
                "hgraph-deps".into(),
                configured.join("deps").display().to_string(),
            ),
        ]
        .into(),
        host_git,
    );
    // On a dedicated Mac outside an inherited sandbox, seed the profiled
    // lane's own source store as well, so the test stays offline.
    let ex = if hgl_ai_seatbelt::needs_profile(false).unwrap()
        && !hgl_ai_seatbelt::is_console_developer(
            hgl_ai_config::install::InstallProfile::load()
                .unwrap()
                .namespaces(),
        )
        .unwrap()
    {
        let lane = ex.recorded().unwrap();
        let date = lane.fetch_dir().unwrap().join("sources").join(&digest);
        fs::create_dir_all(&date).unwrap();
        fs::rename(root.join("date-3.0.4"), date.join("date-3.0.4")).unwrap();
        lane
    } else {
        ex
    };
    let mut recipe = Recipe::parse(&format!(
        r#"
repo = "demo"
env = {{ HGL_HGRAPH_REPO = "hgraph", HGL_HGRAPH_TAG_FILE = "HGRAPH_TAG", HGL_HGRAPH_SCRIPTS_TREE = "{tree}" }}
[[git]]
name = "compiler"
repo = "hgl-compiler"
rev = "{pin}"
[[source]]
name = "date"
url = "https://unreachable.invalid/date.tar"
sha256 = "{digest}"
[[step]]
name = "lint"
run = "true"
[[step]]
name = "sdk"
run = 'test "$HGL_AI_HGRAPH_TAG" = "$EXPECTED" && grep -Fx "dependencies=$HGL_SDK_HGRAPH_DEPS" "$HGL_SDK_HGRAPH_SDKS/hgraph-sdk-$EXPECTED/hgl-sdk.txt"'
needs = ["sdk:hgraph-sdks", "sdk:hgraph-deps"]
"#
    ))
    .unwrap();
    let build = |recipe: &Recipe, authority: SdkAuthority, id: &str, step: &str, expected: &str| {
        let urls = |r: &Recipe| driver::git_urls(r, |repo| root.join(repo).display().to_string());
        let mut git_urls = urls(recipe);
        if let Active(active) = &authority {
            git_urls.extend(urls(active));
        }
        let job = root.join(id);
        fs::create_dir_all(job.join("tmp")).unwrap();
        fs::create_dir_all(job.join("build")).unwrap();
        let ws = Workspace {
            src: checkout.display().to_string(),
            tmp: job.join("tmp").display().to_string(),
            build: job.join("build").display().to_string(),
            job: None,
            slot: false,
            clone: None,
            base_sha: None,
        };
        let logs = job.join("logs");
        let result = driver::drive(
            &ex,
            &ws,
            recipe,
            &Meta {
                builder_job: true,
                repo: "demo".into(),
                head: Some(git(&checkout, &["rev-parse", "HEAD"])),
                ..Default::default()
            },
            &Options {
                sdk_authority: authority,
                only: Some(vec![step.into()]),
                log_dir: logs.clone(),
                env: vec![("EXPECTED".into(), expected.into())],
                git_urls,
                ..Default::default()
            },
            &Cancel::default(),
            &mut |_| {},
        );
        let log = fs::read_to_string(logs.join("provision-hgraph-sdk.log")).unwrap_or_default();
        if let Some(reason) = expected.strip_prefix("reject:") {
            assert_eq!(
                result.summary.status,
                BuildStatus::NotRun,
                "{:?}",
                result.summary
            );
            assert!(
                result.summary.reason.as_deref().unwrap().contains(reason),
                "{:?}",
                result.summary
            );
            return;
        }
        assert_eq!(
            result.summary.status,
            BuildStatus::Pass,
            "{:?}\n{log}",
            result.summary
        );
    };
    build(&recipe, Current, "skip", "lint", "");
    assert!(
        ex.probe(&[])
            .unwrap()
            .hgraph_sdks
            .unwrap()
            .commits
            .is_empty()
    );
    build(&recipe, ReadOnly, "review", "sdk", "reject:active recipe");
    assert!(!sdk.exists());
    fs::write(checkout.join("HGRAPH_TAG"), "../x\n").unwrap();
    commit(&checkout);
    build(&recipe, Current, "attack", "sdk", "reject:numeric release");
    fs::write(checkout.join("HGRAPH_TAG"), "1.2.3\r\n").unwrap();
    commit(&checkout);
    let key = "HGL_HGRAPH_SCRIPTS_TREE".to_owned();
    recipe.env.insert(key.clone(), "a".repeat(40));
    build(&recipe, Current, "changed", "sdk", "reject:tree mismatch");
    recipe.env.insert(key, tree);
    recipe.steps[1].needs.push("git:compiler".into());
    build(&recipe, Current, "cold", "sdk", "1.2.3");
    assert_eq!(ex.hgraph_inventory().unwrap()["1.2.3"], first);
    let mut review = recipe.clone();
    review.git_dependencies[0].rev = review_pin;
    review.sources.clear();
    review.env.remove("HGL_HGRAPH_SCRIPTS_TREE");
    review
        .env
        .insert("HGL_HGRAPH_REPO".into(), "unavailable".into());
    recipe
        .env
        .insert("HGL_HGRAPH_TAG_FILE".into(), "compiler:HGRAPH_TAG".into());
    // A Core/Std review builds its own compiler (1.2.5). Its installer
    // exits 24, so only the active scripts can publish the requested SDK.
    review
        .env
        .insert("HGL_HGRAPH_TAG_FILE".into(), "compiler:HGRAPH_TAG".into());
    // A symlink's text even names a warm SDK. Neither invalid entry may
    // reach tag parsing or cache selection.
    for (rev, id, reason) in [
        (
            oversized,
            "oversized",
            "reject:HGRAPH_TAG blob is too large",
        ),
        (linked, "linked", "reject:regular HGRAPH_TAG blob"),
    ] {
        let mut bad = review.clone();
        bad.git_dependencies[0].rev = rev;
        build(&bad, Active(Box::new(recipe.clone())), id, "sdk", reason);
    }
    build(
        &review,
        Active(Box::new(recipe.clone())),
        "review-cold",
        "sdk",
        "1.2.5",
    );
    let inventory = ex.hgraph_inventory().unwrap();
    assert_eq!(inventory["1.2.5"], requested);
    assert!(!inventory.contains_key("1.2.4"));
    build(&recipe, Current, "pinned", "sdk", "1.2.4");
    assert_eq!(
        ex.probe(&[])
            .unwrap()
            .hgraph_sdks
            .unwrap()
            .commits
            .into_keys()
            .collect::<std::collections::BTreeSet<_>>(),
        ["1.2.3".into(), "1.2.4".into(), "1.2.5".into()].into()
    );
    recipe.steps[1].needs.pop();
    recipe
        .env
        .insert("HGL_HGRAPH_TAG_FILE".into(), "HGRAPH_TAG".into());
    fs::rename(hgraph, root.join("offline")).unwrap();
    build(&recipe, Current, "warm", "sdk", "1.2.3");
    review.env.clear();
    build(&review, Current, "legacy-core-active", "sdk", "1.2.5");
    build(&review, ReadOnly, "legacy-core-review", "sdk", "1.2.5");
    review.steps[1].needs.pop();
    review.git_dependencies.clear();
    let lock = sdk.join(".hgraph-sdk-1.2.3.lock");
    fs::remove_file(&lock).unwrap();
    build(&review, Current, "legacy-compiler", "sdk", "1.2.3");
    build(&review, ReadOnly, "review-warm", "sdk", "1.2.3");
    assert!(!lock.exists(), "read-only selection created a writer lock");
}
