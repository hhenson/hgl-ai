//! Pure recipe and run-binding predicates for kept gates.
use anyhow::{Context, Result, ensure};
use serde_json::Value;

/// Whether the step selects this exact trigger. An omitted list selects all triggers.
/// Forge's `Step::selected` will call this function in #7056.
pub fn trigger_selected(on: Option<&[String]>, trigger: &str) -> bool {
    on.is_none_or(|on| on.iter().any(|entry| entry == trigger))
}

/// The gate's skip reason. A pull-request gate also accepts train steps.
/// Forge's `Step::skip` will call this function in #7056.
pub fn trigger_skip(on: Option<&[String]>, trigger: &str) -> Option<&'static str> {
    if trigger_selected(on, trigger) || (trigger == "pull-request" && trigger_selected(on, "train"))
    {
        return None;
    }
    let on = on?;
    Some(if on.iter().all(|s| s == "main") {
        "main-only"
    } else if on.iter().all(|s| s == "release") {
        "release-only"
    } else if on.iter().all(|s| s == "main" || s == "release") {
        "main-release-only"
    } else {
        "trigger-mismatch"
    })
}

/// Check that a schema-validated run binds to the admission on its schema-validated build.
/// The caller verifies the admission request and journal evidence separately.
/// Forge's `kept::admission` will call this function in #7056.
pub fn check_run_binding(build: &Value, run: &Value) -> Result<()> {
    let gate = build.get("gate").context("missing gate admission")?;
    let scope = &gate["request"]["body"];
    ensure!(
        gate["run"] == run["id"]
            && gate["event"] == run["asked"]["event"]["id"]
            && run["build"] == build["id"]
            && run["builder"] == build["host"]
            && run["recipe_rev"] == scope["test_rev"]
            && run["full"] == true
            && ["tree", "base_sha", "unit", "platform", "arch", "head"]
                .iter()
                .all(|key| run[*key] == build[*key])
            && if build["unit"] == "repository" {
                run["test_plan"] == scope["plan"]
            } else {
                run.get("test_plan").is_none()
            },
        "wrong admitted gate run"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trigger_selection_and_gate_skip() {
        assert!(trigger_selected(None, "pull-request"));
        assert_eq!(trigger_skip(None, "pull-request"), None);
        for (on, selected, skip) in [
            (vec!["pull-request"], true, None),
            (vec!["train"], false, None),
            (vec!["main"], false, Some("main-only")),
            (vec!["release"], false, Some("release-only")),
            (vec!["main", "release"], false, Some("main-release-only")),
            (vec!["nightly"], false, Some("trigger-mismatch")),
        ] {
            let on: Vec<_> = on.into_iter().map(str::to_owned).collect();
            assert_eq!(trigger_selected(Some(&on), "pull-request"), selected);
            assert_eq!(trigger_skip(Some(&on), "pull-request"), skip);
        }
        let train = ["train".to_owned()];
        assert_eq!(
            trigger_skip(Some(&train), "nightly"),
            Some("trigger-mismatch")
        );
    }

    #[test]
    fn run_must_match_its_admission() {
        let build = json!({
            "id": "build", "host": "builder", "unit": "repository",
            "tree": "tree", "base_sha": "base", "head": "head",
            "platform": "linux", "arch": "x86_64",
            "gate": {"run": "run", "event": "event", "request": {"body": {
                "test_rev": 2, "plan": [{"name": "test"}]
            }}}
        });
        let run = json!({
            "id": "run", "asked": {"event": {"id": "event"}}, "build": "build",
            "builder": "builder", "recipe_rev": 2, "full": true,
            "tree": "tree", "base_sha": "base", "head": "head",
            "unit": "repository", "platform": "linux", "arch": "x86_64",
            "test_plan": [{"name": "test"}]
        });
        assert!(check_run_binding(&build, &run).is_ok());
        for path in [
            "/id",
            "/asked/event/id",
            "/build",
            "/builder",
            "/recipe_rev",
            "/full",
            "/tree",
            "/base_sha",
            "/head",
            "/unit",
            "/platform",
            "/arch",
            "/test_plan",
        ] {
            let mut wrong = run.clone();
            *wrong.pointer_mut(path).unwrap() = Value::Null;
            assert!(check_run_binding(&build, &wrong).is_err(), "{path}");
        }
        let mut without_gate = build.clone();
        without_gate.as_object_mut().unwrap().remove("gate");
        assert!(check_run_binding(&without_gate, &run).is_err());

        let mut unit_build = build;
        let mut unit_run = run;
        unit_build["unit"] = json!("example");
        unit_run["unit"] = json!("example");
        assert!(check_run_binding(&unit_build, &unit_run).is_err());
        unit_run["test_plan"] = Value::Null;
        assert!(check_run_binding(&unit_build, &unit_run).is_err());
        unit_run.as_object_mut().unwrap().remove("test_plan");
        assert!(check_run_binding(&unit_build, &unit_run).is_ok());
    }
}
