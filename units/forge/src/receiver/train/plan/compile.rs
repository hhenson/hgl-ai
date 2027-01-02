//! Derive compile rows only from the activated build recipe.
use super::*;
use crate::receiver::{Config, train::scope::Objects};
use hgl_ai_kit::compile_command::{self, Kind};

pub(in crate::receiver::train) fn check(
    cfg: &Config,
    repo: &str,
    train: &Train,
    body: &Value,
    nightly: bool,
) -> Result<()> {
    let src = Objects(cfg);
    let job = &body["job"];
    same_list(job)?;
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
    // Steps of kit and contracts run in the kit package.
    let package = match unit {
        REPOSITORY => String::new(),
        "kit" | "contracts" => "kit/".into(),
        _ => format!("units/{unit}/"),
    };
    verify(&recipe, body, trigger, |path| {
        src.file(&train.tip, &format!("{package}{path}"))
    })
}

/// The builder and the lander planned with the command list of this receiver.
fn same_list(job: &Value) -> Result<()> {
    let classifier = job["classifier"]
        .as_str()
        .context("missing compile classifier")?;
    Ok(compile_command::check_digest(classifier)?)
}

/// Select again with the kit's list what the builder had to run. `script` reads
/// a pinned script of the unit from the tip that was compiled.
fn verify(
    recipe: &Recipe,
    body: &Value,
    trigger: &str,
    script: impl Fn(&str) -> Result<String>,
) -> Result<()> {
    let job = &body["job"];
    let unit = job["unit"].as_str().context("missing compile unit")?;
    let os = job["platform"]
        .as_str()
        .context("missing compile platform")?;
    let cpu = job["arch"]
        .as_str()
        .context("missing compile architecture")?;
    let steps = recipe
        .step
        .iter()
        .filter(|step| step.here(os, cpu) && step.skip(trigger).is_none())
        .map(|step| {
            Ok(compile_command::Step {
                unit,
                name: &step.name,
                run: step.command(os).context("missing compile command")?,
                cwd: &step.cwd,
                mark: step
                    .compile
                    .as_deref()
                    .map(|mark| Kind::parse(mark).context("unknown compile mark"))
                    .transpose()?,
                cargo_parser: step.parser.as_deref() == Some("cargo"),
                needs: &step.needs,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let selected = compile_command::select(&steps)?;
    for pinned in selected.iter().filter_map(|s| s.command.script.as_ref()) {
        pinned.check(script(pinned.path())?.as_bytes())?;
    }
    let rows = body["steps"].as_array().context("missing compile steps")?;
    ensure!(
        rows.len() == selected.len()
            && rows.iter().zip(&selected).all(|(row, s)| {
                row["name"] == steps[s.index].name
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

    fn recipe() -> Value {
        serde_json::from_str(include_str!("../../../../../../contracts/builder/file.builder.recipe.v2.examples/ok/group-build-only.json")).unwrap()
    }

    fn body() -> Value {
        let mut event: Value = serde_json::from_str(include_str!("../../../../../../contracts/builder/evt.builder.compiled.v1.examples/ok/build-only.json")).unwrap();
        event["body"].take()
    }

    fn check(recipe: &Value, body: &Value, script: &str) -> Result<()> {
        let recipe = serde_json::from_value(recipe.clone()).unwrap();
        verify(&recipe, body, "pull-request", |path| {
            assert_eq!(path, "pack.sh");
            Ok(script.to_owned())
        })
    }

    fn refusal(recipe: &Value, body: &Value, script: &str) -> String {
        check(recipe, body, script).unwrap_err().to_string()
    }

    #[test]
    fn ordered_producers_include_prerequisites_once_and_no_release_work() {
        let (mut value, body) = (recipe(), body());
        check(&value, &body, "").unwrap();
        let mut wrong = body.clone();
        wrong["steps"].as_array_mut().unwrap().reverse();
        assert_eq!(refusal(&value, &wrong, ""), "wrong compile steps");
        value["step"][1]["compile"] = json!("check");
        check(&value, &body, "").unwrap();
        value["step"][1]["needs"] = json!(["fmt"]);
        assert_eq!(refusal(&value, &body, ""), "wrong compile steps");
        let mut full = body.clone();
        full["steps"]
            .as_array_mut()
            .unwrap()
            .insert(0, json!({"name":"fmt","status":"pass"}));
        check(&value, &full, "").unwrap();
        value["step"][0]["on"] = json!(["nightly"]);
        assert!(refusal(&value, &full, "").contains("no earlier step of this gate"));
    }

    #[test]
    fn a_plan_of_another_command_list_is_refused() {
        let mut job = body()["job"].take();
        assert_eq!(
            same_list(&job).unwrap_err().to_string(),
            "compile command list differs"
        );
        job["classifier"] = json!(compile_command::digest());
        same_list(&job).unwrap();
        job.as_object_mut().unwrap().remove("classifier");
        assert!(same_list(&job).is_err());
    }

    #[test]
    fn unmarked_commands_follow_the_shared_list_for_the_platform() {
        let (mut value, body) = (recipe(), body());
        for step in value["step"].as_array_mut().unwrap() {
            step.as_object_mut().unwrap().remove("compile");
        }
        check(&value, &body, "").unwrap();
        for (run, parser, refused) in [
            ("cargo test --locked", None, "compile step build runs tests"),
            (
                "cargo xtask",
                None,
                "unknown compile step build: recipe step lacks compile",
            ),
            (
                "make all",
                Some("cargo"),
                "unknown compile step build: recipe step lacks compile",
            ),
        ] {
            let mut bad = value.clone();
            bad["step"][2]["run"] = json!({"linux":run,"default":"cargo build --locked"});
            bad["step"][2]["parser"] = json!(parser);
            assert_eq!(refusal(&bad, &body, ""), refused);
        }
        // A mark permits no command that runs tests.
        value["step"][2]["run"] = json!("cargo test --locked");
        value["step"][2]["compile"] = json!("build");
        assert_eq!(refusal(&value, &body, ""), "compile step build runs tests");
        value["step"] = json!([{"name":"fmt","run":"cargo fmt --check"}]);
        assert_eq!(refusal(&value, &body, ""), "no compile producer");
    }

    #[test]
    fn a_pinned_script_is_checked_at_the_tip() {
        let (mut value, body) = (recipe(), body());
        value["step"][2]["run"] = json!("sh pack.sh");
        let script = include_str!("../../../../pack.sh");
        check(&value, &body, script).unwrap();
        assert_eq!(
            refusal(&value, &body, &format!("{script}\n")),
            "unreviewed compile script pack.sh of repository"
        );
    }
}
