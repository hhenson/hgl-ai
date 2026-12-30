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
        steps: Default::default(),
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
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source-cache");
    checkout_with_origin(&source, "https://forge.example.test/owner/hgl-ai.git");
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
    let s = local_recipe_summary(tmp.path(), &review, "hgl-ai");
    assert_eq!(s.status, BuildStatus::Pass, "{:?}", s.reason);
    assert_eq!(s.steps.len(), 1, "{:?}", s.steps);
}

/// hgl-ai#2219: resolving through a local origin still refuses a genuine
/// cross-repository checkout before any recipe step, even when the local source's
/// basename (`hgl-ai`) matches the requested recipe: the old basename guard ran it.
#[test]
#[cfg(feature = "integration")]
fn a_local_origin_clone_of_another_repository_is_not_run() {
    use crate::build::BuildStatus;
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("hgl-ai");
    checkout_with_origin(&source, "https://forge.example.test/owner/hgl_core.git");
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
    let s = local_recipe_summary(tmp.path(), &review, "hgl-ai");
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
    let s = local_recipe_summary(tmp.path(), &src, "demo");
    assert_eq!(s.status, BuildStatus::Pass, "{:?}", s.reason);
    assert_eq!(s.steps.len(), 1, "{:?}", s.steps);
}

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
            steps: Default::default(),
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
