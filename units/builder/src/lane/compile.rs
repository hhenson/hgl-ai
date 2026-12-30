//! Select producers from the landed build recipe only. tests.toml is an
//! input to packing, never a source of steps for this build.
use super::*;
use std::collections::BTreeSet;

fn runs_tests(command: &str) -> bool {
    command.split(['\n', ';', '&', '|']).any(|part| {
        let words: Vec<_> = part.split_whitespace().collect();
        words
            .first()
            .is_some_and(|cmd| cmd.contains("tests/") || cmd.ends_with("/test"))
            || part.contains("hgl-ai-tester")
            || part.contains("req.tester.")
            || part.contains("hgl-ai test ")
            || words
                .iter()
                .any(|word| matches!(*word, "pytest" | "ctest" | "nextest"))
            || words
                .windows(2)
                .any(|w| matches!(w, ["make" | "npm" | "go", "test"]))
            || words.contains(&"cargo") && words.contains(&"test") && !words.contains(&"--no-run")
    })
}

pub(crate) fn select(recipe: &mut Recipe, b: &Value, platform: Platform) -> Result<()> {
    let quick: Vec<String> = serde_json::from_value(
        b["compile_only"]
            .get("quick_steps")
            .cloned()
            .unwrap_or_else(|| json!([])),
    )?;
    recipe.plan(platform, Some(&quick)).map_err(InvalidSteps)?;
    let mut names = BTreeSet::new();
    let trigger = request::trigger(b);
    for s in &recipe.steps {
        if s.applies(platform)
            && s.trigger_skip_for(&trigger, "gate".into()).is_none()
            && (matches!(s.name.as_str(), "compile" | "build" | "pack")
                || !s.artifacts.is_empty()
                || s.run_for(platform)
                    .is_some_and(|cmd| cmd.contains("--no-run") || cmd.contains("cargo build")))
        {
            names.insert(s.name.clone());
        }
    }
    ensure!(
        !names.is_empty(),
        "recipe has no compilation or packing step"
    );
    names.extend(quick);
    loop {
        let count = names.len();
        for step in &recipe.steps {
            if !names.contains(&step.name) {
                continue;
            }
            ensure!(
                step.applies(platform) && step.trigger_skip_for(&trigger, "gate".into()).is_none(),
                "step {} unavailable at gate",
                step.name
            );
            ensure!(
                !runs_tests(step.run_for(platform).unwrap()),
                "step {} runs tests",
                step.name
            );
            for need in step.needs() {
                if let crate::Need::Step(name) = need {
                    names.insert(name);
                }
            }
        }
        if names.len() == count {
            break;
        }
    }
    recipe.steps.retain(|s| names.contains(&s.name));
    ensure!(
        recipe.steps.len() == names.len(),
        "missing compile prerequisite"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn producers_dependencies_and_requested_checks_only() {
        let recipe = Recipe::parse(
            r#"
repo="demo"
[[step]]
name="fmt"
run="cargo fmt --check"
[[step]]
name="generate"
run="make sources"
[[step]]
name="compile"
run="cargo test --no-run"
needs=["step:generate"]
[[step]]
name="lint"
run="cargo clippy"
[[step]]
name="suite"
run="cargo test"
"#,
        )
        .unwrap();
        let plan = |quick: Value| {
            let mut r = recipe.clone();
            select(
                &mut r,
                &json!({"purpose":"gate","compile_only":{"quick_steps":quick}}),
                Platform::Linux,
            )?;
            Ok::<_, anyhow::Error>(r.steps.into_iter().map(|s| s.name).collect::<Vec<_>>())
        };
        assert_eq!(plan(json!([])).unwrap(), ["generate", "compile"]);
        assert_eq!(
            plan(json!(["fmt"])).unwrap(),
            ["fmt", "generate", "compile"]
        );
        assert!(plan(json!(["suite"])).is_err());
        assert!(plan(json!(["unknown"])).is_err());
    }
}
