//! Derive compile rows only from the activated build recipe.
use super::*;
use crate::receiver::{Config, train::scope::Objects};

pub(in crate::receiver::train) fn check(
    cfg: &Config,
    repo: &str,
    train: &Train,
    body: &Value,
    nightly: bool,
) -> Result<()> {
    let src = Objects(cfg);
    let job = &body["job"];
    let unit = job["unit"].as_str().context("missing compile unit")?;
    let os = job["platform"]
        .as_str()
        .context("missing compile platform")?;
    let cpu = job["arch"]
        .as_str()
        .context("missing compile architecture")?;
    let reviewed = matches!(unit, "kit" | "contracts")
        || (unit != REPOSITORY
            && cfg.judge_repository.as_deref() == Some(repo)
            && !src.inventory(&train.base)?.contains(unit));
    let dir = if reviewed {
        format!("units/builder/plans/{repo}/{unit}/")
    } else if unit == REPOSITORY {
        String::new()
    } else {
        format!("units/{unit}/")
    };
    let text = src.file(&train.base, &format!("{dir}recipe.toml"))?;
    ensure!(
        job["recipe_rev"] == revision(&text),
        "wrong compile recipe revision"
    );
    let recipe = Recipe::parse(&text, "file.builder.recipe.v3")?;
    ensure!(
        recipe.repo == repo
            && recipe
                .unit
                .as_deref()
                .map_or(!reviewed && unit != REPOSITORY, |u| u == unit),
        "wrong compile recipe owner"
    );
    if reviewed {
        let arch = if cpu == "aarch64" { "arm64" } else { cpu };
        let platform = format!("{os}-{arch}");
        reviewed::check(
            &src,
            train,
            std::iter::once(platform.as_str()),
            unit,
            &dir,
            &[&recipe],
        )?;
    }
    let trigger = if nightly { "nightly" } else { "pull-request" };
    verify(&recipe, body, trigger, |_| {
        // #7987 must supply both the classifier digest and command checks.
        anyhow::bail!("compile command list unavailable")
    })
}

fn verify(
    recipe: &Recipe,
    body: &Value,
    trigger: &str,
    classify: impl Fn(&Step) -> Result<Option<&'static str>>,
) -> Result<()> {
    let os = body["job"]["platform"]
        .as_str()
        .context("missing compile platform")?;
    let cpu = body["job"]["arch"]
        .as_str()
        .context("missing compile architecture")?;
    let mut available = BTreeMap::new();
    let mut selected = BTreeSet::new();
    for (i, step) in recipe.step.iter().enumerate() {
        if step.here(os, cpu) && step.skip(trigger).is_none() {
            let inferred = classify(step)?;
            let role = step.compile.as_deref().or(inferred);
            if matches!(role, Some("build" | "suites")) {
                selected.insert(i);
            }
            if role.is_some() {
                available.insert(step.name.as_str(), i);
            }
        }
    }
    ensure!(!selected.is_empty(), "no compile producer");
    for i in (0..recipe.step.len()).rev() {
        if !selected.contains(&i) {
            continue;
        }
        for need in &recipe.step[i].needs {
            let (kind, name) = need.split_once(':').unwrap_or(("step", need));
            match kind {
                "step" => {
                    let &prior = available
                        .get(name)
                        .filter(|&&n| n < i)
                        .context("unavailable compile prerequisite")?;
                    selected.insert(prior);
                }
                "sdk" | "tool" | "source" | "git" => (),
                _ => anyhow::bail!("unreviewed compile prerequisite"),
            }
        }
    }
    let rows = body["steps"].as_array().context("missing compile steps")?;
    ensure!(
        rows.len() == selected.len()
            && rows.iter().zip(selected).all(|(row, i)| {
                row["name"] == recipe.step[i].name
                    && row["status"] == "pass"
                    && ["trigger_skip", "left_for", "reason", "reused", "selection"]
                        .iter()
                        .all(|k| row.get(*k).is_none())
            }),
        "wrong compile steps"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ordered_producers_include_prerequisites_once_and_no_release_work() {
        let mut value: Value = serde_json::from_str(include_str!("../../../../../../contracts/builder/file.builder.recipe.v2.examples/ok/group-build-only.json")).unwrap();
        let event: Value = serde_json::from_str(include_str!("../../../../../../contracts/builder/evt.builder.compiled.v1.examples/ok/build-only.json")).unwrap();
        let body = event["body"].clone();
        let check = |value: &Value, body: &Value| {
            let recipe = serde_json::from_value(value.clone()).unwrap();
            verify(&recipe, body, "pull-request", |_| Ok(None))
        };
        check(&value, &body).unwrap();
        let mut wrong = body.clone();
        wrong["steps"].as_array_mut().unwrap().reverse();
        assert!(check(&value, &wrong).is_err());
        value["step"][1]["compile"] = json!("check");
        check(&value, &body).unwrap();
        value["step"][1]["needs"] = json!(["fmt"]);
        assert!(check(&value, &body).is_err());
        let mut full = body.clone();
        full["steps"]
            .as_array_mut()
            .unwrap()
            .insert(0, json!({"name":"fmt","status":"pass"}));
        check(&value, &full).unwrap();
        value["step"][0]["on"] = json!(["nightly"]);
        assert!(check(&value, &full).is_err());
    }
}
