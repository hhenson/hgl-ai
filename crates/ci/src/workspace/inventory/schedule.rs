//! A workspace build may unify dependency features that a package build
//! omits. Use the census only to find omissions. List each command with Cargo.
use super::*;

fn check_triggers(step: &Step) -> Result<()> {
    if let Some(on) = &step.on {
        ensure!(
            !matches!(step.name.as_str(), "test" | "web")
                && on.len() == 2
                && on.iter().any(|trigger| trigger == "nightly")
                && on.iter().any(|trigger| trigger == "release"),
            "{}: tests must run on every trigger or on both nightly and release",
            step.name
        );
    }
    Ok(())
}

// Check the path contract even on a full gate. Accept only positive pathspecs
// and known scopes.
fn check_plan(step: &Step, dir: &str, target: &str) -> Result<()> {
    let Some(paths) = &step.paths else {
        return Ok(());
    };
    let has = |pattern: &str| paths.iter().any(|s| s == pattern);
    ensure!(
        !paths.iter().any(|p| p.starts_with(':')),
        "{}: unsupported pathspec",
        step.name
    );
    // Every Rust file of the workspace is under `crates/`; v3's packages beside it
    // are gated by the `v3` steps (hgl-ai#2382).
    if step.name == "test" {
        ensure!(has("crates/**"), "workspace test paths omit Rust inputs");
        return Ok(());
    }
    if (dir.starts_with("crates/") && has("crates/**")) || has(&format!("{dir}/**")) {
        return Ok(());
    }
    // A few focused steps name the test file or module instead of the
    // package. Keep those scopes explicit instead of interpreting globs.
    let covered = if let Some(name) = target.strip_prefix("test:") {
        has(&format!("{dir}/tests/{name}.rs"))
    } else {
        let required: &[&str] = match (step.name.as_str(), dir) {
            ("fetch-integration", "crates/build") => &["src/exec/**"],
            ("forge-transport-integration", "crates/install") => &["src/forge/api.rs"],
            ("bridge-controller-integration", "crates/roles") => &["src/tests/controller.rs"],
            ("release-import-integration", "crates/gh") => &["src/tests/live/bump*.rs"],
            ("release-import-integration", "crates/forge") => &["src/forge/github/git.rs"],
            ("forge-write-integration", "crates/gh") => &[
                "src/forge/tests/forgejo_live_write.rs",
                "src/forge/tests/forgejo_live_write/**",
            ],
            ("release-back-credentials", "crates/forge") => &["src/forge/github/app/**"],
            ("backtest-archive-integration", "crates/hgl-ai") => {
                &["src/cmd/backtest.rs", "src/cmd/backtest/**"]
            }
            _ => &[],
        };
        !required.is_empty() && required.iter().all(|p| has(&format!("{dir}/{p}")))
    };
    ensure!(covered, "{}: paths omit {dir} {target}", step.name);
    Ok(())
}

fn validate_args(line: &str) -> Result<()> {
    let (_, args) = rust_args(line)?;
    let mut package = false;
    let mut enabled = false;
    let mut iter = args.split_whitespace();
    while let Some(arg) = iter.next() {
        let mut value = || {
            iter.next()
                .filter(|s| !s.starts_with('-'))
                .with_context(|| format!("missing value for {arg}"))
        };
        match arg {
            "-p" => {
                value()?;
                package = true;
            }
            "--features" => enabled |= value()?.split(',').any(|f| f == "integration-tests"),
            // A default-only ignore can only be selected without integration-tests.
            "--all-features" | "--ignored" => enabled = true,
            "--test" | "--bin" | "--skip" => {
                value()?;
            }
            "--" | "--lib" | "--locked" | "--release" | "--show-output" | "--exact" => {}
            _ if arg.starts_with("--test-threads=") => {}
            _ if arg.starts_with('-') => bail!("unsupported test option {arg}"),
            _ => {}
        }
    }
    ensure!(
        package && enabled,
        "expected feature-enabled or explicit ignored package selection"
    );
    Ok(())
}

fn defaults(default: Cases, ignored: &Cases, selections: &[Row]) -> Result<Vec<Row>> {
    let names: BTreeSet<_> = ignored.keys().map(Case::identity).collect();
    let explicit: BTreeSet<_> = selections
        .iter()
        .filter(|r| r.outcome == "explicit")
        .map(|r| r.case.identity())
        .collect();
    let mut rows = vec![];
    for mut row in reconcile(default, None)? {
        if names.contains(&row.case.identity()) {
            ensure!(
                explicit.contains(&row.case.identity()) || exclusion(&row.case).is_some(),
                "unexpected default ignore {:?}",
                row.case
            );
        } else {
            row.case.step = "test".into();
            rows.push(row);
        }
    }
    Ok(rows)
}

fn require_release(rows: &[Row]) -> Result<()> {
    ensure!(
        rows.iter().any(|r| {
            let c = &r.case;
            c.step == "release-profile-override-integration"
                && c.profile == "release"
                && c.package == "hgl-ai-config"
                && c.target == "lib:hgl_ai_config"
                && c.features.iter().any(|f| f == "test-profile")
                && c.name
                    == "install::tests::test_profile_override_is_compiled_only_into_dev_builds"
        }),
        "missing release-profile-override-integration release test"
    );
    Ok(())
}

/// Read every audited step without building a test: the closed list, the
/// recognised `cargo test` commands, their guards and options, and the path
/// contract of the workspace step. `run` and the gate's unit test share it.
fn read_steps(steps: &[Step]) -> Result<Vec<(&Step, &str)>> {
    let mut commands = vec![];
    for step in steps {
        check_triggers(step)?;
        if step.name == "web" {
            continue;
        }
        if step.name == "test" {
            check_plan(step, "", "")?;
        }
        for line in step.invocations()? {
            validate_args(line).with_context(|| step.name.clone())?;
            commands.push((step, line));
        }
    }
    Ok(commands)
}

pub(crate) fn run() -> Result<u8> {
    let steps = steps()?;
    let commands = read_steps(&steps)?;
    let dirs = crate::select::package_dirs(Path::new("."))?;
    let default = census(false, false)?;
    let ignored = census(false, true)?;
    let compiled = census(true, false)?;
    let mut rows = vec![];
    for (step, line) in commands {
        let selected =
            rust(step, line, Mode::Schedule).with_context(|| format!("{}: {line}", step.name))?;
        for row in &selected {
            let dir = dirs.get(&row.case.package).context("unknown package")?;
            check_plan(step, dir, &row.case.target)?;
        }
        rows.extend(selected);
    }
    require_release(&rows)?;
    rows.retain(|r| r.case.profile == "test");
    rows.extend(defaults(default, &ignored, &rows)?);
    let total = compiled.len();
    account(&mut rows, compiled, false)?;
    eprintln!("checked recipe selections for {total} compiled Rust cases");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_cases_require_their_package_paths() {
        let mut step: Step = toml::from_str(
            r#"
            name = "process-fixtures-integration"
            run = ""
            platforms = ["linux"]
            paths = ["crates/roles/**"]
        "#,
        )
        .unwrap();
        for target in ["lib:hgl_ai_build", "test:recipes"] {
            assert!(check_plan(&step, "crates/build", target).is_err());
        }
        step.paths = Some(vec!["crates/**".into()]);
        check_plan(&step, "crates/build", "lib:hgl_ai_build").unwrap();
    }

    // hgl-ai#2382: `**/*.rs` would select the workspace suite for each v3 change.
    #[test]
    fn the_workspace_step_needs_every_crate_and_not_every_rust_file() {
        let mut step: Step = toml::from_str(
            r#"
            name = "test"
            run = ""
            platforms = ["linux"]
            paths = ["crates/**", "Cargo.*"]
        "#,
        )
        .unwrap();
        check_plan(&step, "", "").unwrap();
        step.paths = Some(vec!["**/*.rs".into(), "Cargo.*".into()]);
        assert!(check_plan(&step, "", "").is_err());
    }

    #[test]
    fn default_ignores_need_explicit_selection_or_a_manual_exclusion() {
        let mut c = template("unscheduled");
        c.name = "unit_only".into();
        let default = Cases::from([(c.clone(), "listed".into())]);
        c.step = "ignored".into();
        let ignored = Cases::from([(c.clone(), "listed".into())]);
        assert!(defaults(default.clone(), &ignored, &[]).is_err());
        c.step = "fixture".into();
        c.features = vec!["integration-tests".into()];
        let mut rows = reconcile(Cases::from([(c, "listed".into())]), None).unwrap();
        assert!(defaults(default.clone(), &ignored, &rows).is_err());
        rows[0].outcome = "explicit".into();
        assert!(defaults(default, &ignored, &rows).unwrap().is_empty());
    }

    #[test]
    fn release_requires_its_own_list() {
        let mut c = template("release-profile-override-integration");
        c.package = "hgl-ai-config".into();
        c.target = "lib:hgl_ai_config".into();
        c.name = "install::tests::test_profile_override_is_compiled_only_into_dev_builds".into();
        c.features = vec!["test-profile".into()];
        let mut rows = reconcile(Cases::from([(c, "listed".into())]), None).unwrap();
        assert!(require_release(&[]).is_err());
        assert!(require_release(&rows).is_err());
        rows[0].case.profile = "release".into();
        require_release(&rows).unwrap();
        rows[0].case.features.clear();
        assert!(require_release(&rows).is_err());
    }

    #[test]
    fn a_matching_sibling_cannot_hide_an_empty_filter() {
        let mut c = template("fixture");
        c.name = "shared_inputs".into();
        let selected = Cases::from([(c, "listed".into())]);
        for args in ["shared stale", "--exact shared_inputs shared"] {
            let args: Vec<_> = args.split_whitespace().collect();
            assert!(check_filters("fixture", "linux", &args, &selected).is_err());
        }
    }

    #[test]
    fn only_the_macos_build_signal_command_can_omit_contention() {
        let mut c = template("build-signal-integration");
        c.name = "turn_term_preserves_an_earlier_failure".into();
        c.target = "test:build_cli".into();
        let args = [
            "-p",
            "hgl-ai",
            "--test",
            "build_cli",
            "--",
            "--exact",
            "turn_term_preserves_an_earlier_failure",
            "turn_term_preserves_an_earlier_failure_under_contention",
        ];
        let expected = Cases::from([(c, "listed".into())]);
        check_filters("build-signal-integration", "macos", &args, &expected).unwrap();
        assert!(check_filters("other", "macos", &args, &expected).is_err());
        assert!(check_filters("build-signal-integration", "linux", &args, &expected).is_err());
    }

    #[test]
    fn only_the_macos_install_fixtures_can_omit_linux_only_cases() {
        let mut c = template("process-fixtures-integration");
        c.package = "hgl-ai-install".into();
        c.name = "sys::tests::exec_runs".into();
        let expected = Cases::from([(c, "listed".into())]);
        for linux_only in [
            "host::deploy::tests::git_refuses_a_redirect",
            "service::standby::only_the_configured_uid",
        ] {
            let args = [
                "-p",
                "hgl-ai-install",
                "--lib",
                "--",
                "sys::tests::exec_",
                linux_only,
            ];
            check_filters("process-fixtures-integration", "macos", &args, &expected).unwrap();
            assert!(
                check_filters("process-fixtures-integration", "linux", &args, &expected).is_err()
            );
            assert!(check_filters("other", "macos", &args, &expected).is_err());
            let other = [
                "-p",
                "hgl-ai",
                "--lib",
                "--",
                "sys::tests::exec_",
                linux_only,
            ];
            assert!(
                check_filters("process-fixtures-integration", "macos", &other, &expected).is_err()
            );
        }
        let args = ["-p", "hgl-ai-install", "--lib", "--", "sys::tests::stale"];
        assert!(check_filters("process-fixtures-integration", "macos", &args, &expected).is_err());
    }

    const RUNNER: &str = "cargo run --locked -p hgl-ai-ci -- test-workspace --message-format=json --verify-test-list";

    // A recipe with the two required steps and one more, whose script is `run`.
    fn recipe_with(name: &str, run: &str, extra: &str) -> String {
        format!(
            "[[step]]\nname = \"test\"\nrun = \"{RUNNER}\"\nplatforms = [\"linux\"]\n\n\
             [[step]]\nname = \"web\"\nrun = \"true\"\nplatforms = [\"linux\"]\n\n\
             [[step]]\nname = \"{name}\"\nrun = '''\n{run}\n'''\nplatforms = [\"linux\"]\n{extra}"
        )
    }

    fn read(name: &str, run: &str, extra: &str) -> Result<usize> {
        let steps = audited(&recipe_with(name, run, extra), "linux")?;
        read_steps(&steps).map(|commands| commands.len())
    }

    const SUPPORTED: &str =
        "cargo test --locked -p demo --features integration-tests --lib -- works";

    #[test]
    fn a_scheduled_test_runs_on_nightly_and_release() {
        let both = "on = [\"nightly\", \"release\"]\n";
        assert_eq!(read("demo-integration", SUPPORTED, both).unwrap(), 1);
        for on in ["nightly", "release", "main"] {
            assert!(read("demo-integration", SUPPORTED, &format!("on = [\"{on}\"]\n")).is_err());
        }
        let recipe = recipe_with("demo-integration", SUPPORTED, both);
        for name in ["test", "web"] {
            let entry = format!("name = \"{name}\"\n");
            let recipe = recipe.replace(&entry, &format!("{entry}{both}"));
            assert!(read_steps(&audited(&recipe, "linux").unwrap()).is_err());
        }
    }

    #[test]
    fn a_step_outside_the_list_needs_a_recognised_test_command() {
        assert_eq!(read("demo-integration", SUPPORTED, "").unwrap(), 1);
        let misses = [
            // A line continuation and a literal tab are not read as `cargo test`.
            "cargo \\\ntest --locked -p demo --features integration-tests --lib",
            "cargo --locked test -p demo --features integration-tests --lib",
            "echo no cargo here",
            "cargo build --locked",
            "true || cargo test -p demo --features integration-tests --lib",
            "# cargo test -p demo --features integration-tests --lib",
            "cargo clippy --locked && cargo test -p demo --features integration-tests --lib &&\nfoo",
        ];
        for run in misses {
            assert!(read("demo-integration", run, "").is_err(), "{run}");
        }
    }

    #[test]
    fn a_new_step_that_is_not_a_test_step_fails_until_its_name_is_listed() {
        assert!(read("lint-docs", "echo ok", "").is_err());
        for listed in NOT_TEST_STEPS {
            assert_eq!(read(listed, "echo ok", "").unwrap(), 0, "{listed}");
        }
    }

    #[test]
    fn an_unsupported_guard_or_option_fails_the_read() {
        let guarded = format!("if [ -f x ]; then\n  {SUPPORTED}\nfi");
        assert!(read("demo-integration", &guarded, "").is_err());
        let option = SUPPORTED.replace("--lib", "--nocapture-all");
        assert!(read("demo-integration", &option, "").is_err());
        let unselected = "cargo test --locked --lib -- works";
        assert!(read("demo-integration", unselected, "").is_err());
    }

    #[test]
    fn a_restricted_workspace_step_fails_the_read() {
        let steps = audited(
            &recipe_with("demo-integration", SUPPORTED, "").replace(
                "name = \"test\"\n",
                "name = \"test\"\npaths = [\"docs/**\"]\n",
            ),
            "linux",
        )
        .unwrap();
        assert!(read_steps(&steps).is_err());
    }

    // The gate runs this on every pull request, on Linux and macOS, with no
    // Cargo test build: a step the nightly audit could not read fails here.
    #[test]
    fn the_recipe_reads_without_a_test_build() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes/hgl-ai.toml");
        let recipe = fs::read_to_string(path).unwrap();
        for platform in ["linux", "macos"] {
            let steps = audited(&recipe, platform).unwrap();
            let commands = read_steps(&steps).unwrap();
            assert!(!commands.is_empty(), "{platform}");
        }
    }
}
