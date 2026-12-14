//! Match the recipe against two workspace builds. Replaying each Cargo
//! invocation here would rebuild the same packages in many feature sets.
use super::*;

/// The Cargo and libtest options used in this recipe. Reject new selectors
/// until we know how to account for them.
fn select(line: &str, compiled: &Cases, ignored: &BTreeSet<Identity<'_>>) -> Result<Cases> {
    let (_, args) = rust_args(line)?;
    let args: Vec<_> = args.split_whitespace().collect();
    let mut packages = vec![];
    let mut targets = vec![];
    let mut filters = vec![];
    let mut skips = vec![];
    let mut integration = false;
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        let mut value = || {
            iter.next()
                .with_context(|| format!("missing value for {arg}"))
        };
        match arg {
            "-p" => packages.push(value()?),
            "--features" => integration |= value()?.split(',').any(|f| f == "integration-tests"),
            "--all-features" => integration = true,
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
        integration && !packages.is_empty(),
        "expected feature-enabled package selection"
    );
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
        insert(&mut selected, case.clone(), "listed")?;
    }
    check_filters(&args, &selected)?;
    ensure!(!selected.is_empty(), "empty test selection {line}");
    Ok(selected)
}

pub(crate) fn run() -> Result<u8> {
    let steps = steps()?;
    ensure!(
        steps
            .iter()
            .any(|s| s.name == "test" && s.run.contains("test-workspace")),
        "missing test-workspace invocation"
    );
    let mut default = census(false, false)?;
    let default_ignored = census(false, true)?;
    let names: BTreeSet<_> = default_ignored.keys().map(Case::identity).collect();
    default.retain(|c, _| !names.contains(&c.identity()));
    let mut rows = reconcile(default, None)?;
    let compiled = census(true, false)?;
    let ignored = census(true, true)?;
    let ignored = ignored.keys().map(Case::identity).collect();
    for step in steps.iter().filter(|s| s.name != "test") {
        for line in step.invocations() {
            let selected = select(line, &compiled, &ignored).with_context(|| step.name.clone())?;
            rows.extend(reconcile(selected, None)?);
        }
    }
    let total = compiled.len();
    account(&mut rows, compiled, false)?;
    eprintln!("checked recipe selections for {total} compiled Rust cases");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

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
                    select(&line, &compiled, &BTreeSet::new())?,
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
