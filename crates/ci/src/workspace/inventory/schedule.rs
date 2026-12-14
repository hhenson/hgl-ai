//! Use workspace lists where the profile and package features match. Ask
//! Cargo directly for the other selections (including the release profile).
use super::*;

/// The Cargo and libtest options used in this recipe. Reject new selectors
/// until we know how to account for them.
fn select(
    step: &str,
    line: &str,
    compiled: &Cases,
    ignored: &BTreeSet<Identity<'_>>,
) -> Result<Option<Cases>> {
    let (_, args) = rust_args(line)?;
    let args: Vec<_> = args.split_whitespace().collect();
    let mut packages = vec![];
    let mut targets = vec![];
    let mut filters = vec![];
    let mut skips = vec![];
    let mut features = vec![];
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        let mut value = || {
            iter.next()
                .with_context(|| format!("missing value for {arg}"))
        };
        match arg {
            "-p" => packages.push(value()?),
            "--features" => features.extend(value()?.split(',')),
            "--all-features" => {}
            "--lib" => targets.push("lib:".to_owned()),
            "--test" | "--bin" => targets.push(format!("{}:{}", &arg[2..], value()?)),
            "--skip" => skips.push(value()?),
            "--" | "--locked" | "--release" | "--show-output" | "--exact" | "--ignored" => {}
            _ if arg.starts_with("--test-threads=") => {}
            _ if arg.starts_with('-') => bail!("unsupported test option {arg}"),
            _ => filters.push(arg),
        }
    }
    ensure!(
        (features.contains(&"integration-tests") || args.contains(&"--all-features"))
            && !packages.is_empty(),
        "expected feature-enabled package selection"
    );
    features.sort_unstable();
    if args.contains(&"--release")
        || args.contains(&"--all-features")
        || packages.iter().any(|&p| {
            let mut cases = compiled.keys().filter(|c| c.package == p).peekable();
            cases.peek().is_none() || cases.any(|c| c.profile != "test" || c.features != features)
        })
    {
        return Ok(None);
    }
    let matches = |name: &str, pattern: &str| {
        if args.contains(&"--exact") {
            name == pattern
        } else {
            name.contains(pattern)
        }
    };
    let mut selected = Cases::new();
    for case in compiled
        .keys()
        .filter(|c| packages.contains(&c.package.as_str()))
    {
        if !targets.is_empty()
            && !targets
                .iter()
                .any(|t| case.target == *t || (t == "lib:" && case.target.starts_with(t)))
        {
            continue;
        }
        if (!filters.is_empty() && !filters.iter().any(|p| matches(&case.name, p)))
            || skips.iter().any(|p| matches(&case.name, p))
            || ignored.contains(&case.identity()) != args.contains(&"--ignored")
        {
            continue;
        }
        insert(
            &mut selected,
            Case {
                step: step.into(),
                ..case.clone()
            },
            "listed",
        )?;
    }
    check_filters(step, env::consts::OS, &args, &selected)?;
    ensure!(!selected.is_empty(), "empty test selection {line}");
    Ok(Some(selected))
}

fn defaults(default: Cases, ignored: &Cases) -> Result<Vec<Row>> {
    let names: BTreeSet<_> = ignored.keys().map(Case::identity).collect();
    let mut rows = vec![];
    for mut row in reconcile(default, None)? {
        if names.contains(&row.case.identity()) {
            exclusion(&row.case)
                .with_context(|| format!("unexpected default ignore {:?}", row.case))?;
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
        for line in step.invocations()? {
            commands.push((step, line));
        }
    }
    let mut rows = defaults(census(false, false)?, &census(false, true)?)?;
    let compiled = census(true, false)?;
    let ignored = census(true, true)?;
    let ignored = ignored.keys().map(Case::identity).collect();
    for (step, line) in commands {
        match select(&step.name, line, &compiled, &ignored).with_context(|| step.name.clone())? {
            Some(selected) => rows.extend(reconcile(selected, None)?),
            None => {
                rows.extend(rust(step, line, Mode::Schedule).with_context(|| step.name.clone())?)
            }
        }
    }
    require_release(&rows)?;
    rows.retain(|r| r.case.profile == "test");
    let total = compiled.len();
    account(&mut rows, compiled, false)?;
    eprintln!("checked recipe selections for {total} compiled Rust cases");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignored_default_only_cases_need_a_disposition() {
        let mut c = template("unscheduled");
        c.name = "unit_only".into();
        let default = Cases::from([(c.clone(), "listed".into())]);
        c.step = "ignored".into();
        let ignored = Cases::from([(c, "listed".into())]);
        assert!(defaults(default, &ignored).is_err());
    }

    #[test]
    fn release_and_different_features_need_their_own_list() {
        let mut c = template("release-profile-override-integration");
        c.package = "hgl-ai-config".into();
        c.target = "lib:hgl_ai_config".into();
        c.name = "install::tests::test_profile_override_is_compiled_only_into_dev_builds".into();
        c.features = vec!["test-profile".into()];
        let dev = Cases::from([(c.clone(), "listed".into())]);
        for flags in ["--release --all-features", "--features integration-tests"] {
            let line = format!("cargo test -p hgl-ai-config {flags} --lib test_profile");
            assert!(
                select(&c.step, &line, &dev, &BTreeSet::new())
                    .unwrap()
                    .is_none()
            );
        }
        let mut rows = reconcile(dev, None).unwrap();
        assert!(require_release(&[]).is_err());
        assert!(require_release(&rows).is_err());
        rows[0].case.profile = "release".into();
        require_release(&rows).unwrap();
        rows[0].case.features.clear();
        assert!(require_release(&rows).is_err());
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
    fn a_matching_sibling_cannot_hide_a_missing_case_or_empty_filter() {
        let compiled = [
            ("lib:demo", "driver::stalled"),
            ("lib:demo", "driver::other"),
            ("test:recipes", "shared_inputs"),
            ("test:recipes", "other"),
        ]
        .map(|(target, name)| {
            (
                Case {
                    package: "demo".into(),
                    target: target.into(),
                    name: name.into(),
                    features: vec!["integration-tests".into()],
                    ..template("unscheduled")
                },
                "listed".into(),
            )
        })
        .into_iter()
        .collect::<Cases>();
        let check = |lib: &str, recipes: &str| -> Result<()> {
            let mut rows = vec![];
            for args in [
                format!("--lib -- {lib}"),
                format!("--test recipes -- {recipes}"),
            ] {
                let line = format!("cargo test -p demo --features integration-tests {args}");
                rows.extend(reconcile(
                    select("fixture", &line, &compiled, &BTreeSet::new())?.unwrap(),
                    None,
                )?);
            }
            account(&mut rows, compiled.clone(), false)
        };
        check("driver::", "--exact shared_inputs other").unwrap();
        for (lib, recipes, missing) in [
            ("other", "other shared", "driver::stalled"),
            ("driver::", "other", "shared_inputs"),
            ("driver:: --skip stalled", "other shared", "driver::stalled"),
            ("driver::", "other shared stale", "empty filter stale"),
            ("driver::", "--exact other shared", "empty filter shared"),
        ] {
            let error = check(lib, recipes).unwrap_err();
            assert!(error.to_string().contains(missing), "{error}");
        }
    }
}
