//! A workspace build may unify dependency features that a package build
//! omits. Use the census only to find omissions. List each command with Cargo.
use super::*;

// Check the path contract even on a full gate. Today every Rust test step
// runs on all triggers. Accept only positive pathspecs and known scopes.
fn check_plan(step: &Step, dir: &str, target: &str) -> Result<()> {
    ensure!(step.on.is_none(), "{}: restricted test trigger", step.name);
    let Some(paths) = &step.paths else {
        return Ok(());
    };
    let has = |pattern: &str| paths.iter().any(|s| s == pattern);
    ensure!(
        !paths.iter().any(|p| p.starts_with(':')),
        "{}: unsupported pathspec",
        step.name
    );
    if step.name == "test" {
        ensure!(
            has("crates/**") && has("**/*.rs"),
            "workspace test paths omit Rust inputs"
        );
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

pub(crate) fn run() -> Result<u8> {
    let steps = steps()?;
    let mut commands = vec![];
    for step in steps.iter().filter(|s| s.name != "web") {
        if step.name == "test" {
            check_plan(step, "", "")?;
        }
        for line in step.invocations()? {
            validate_args(line).with_context(|| step.name.clone())?;
            commands.push((step, line));
        }
    }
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
    fn process_cases_require_their_package_paths_and_triggers() {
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
        step.on = Some(vec!["main".into()]);
        assert!(check_plan(&step, "crates/build", "lib:hgl_ai_build").is_err());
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
}
