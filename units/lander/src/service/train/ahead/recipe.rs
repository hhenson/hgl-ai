use super::*;

pub(in crate::service::train) struct RecipePlan {
    pub quick: Vec<String>,
    pub tests: Value,
    pub builds: Vec<Value>,
    pub test_rev: u64,
}

impl RecipePlan {
    pub(super) fn read(
        build: &str,
        tests: &str,
        platform: &str,
        whole: bool,
        night: bool,
        checks: bool,
    ) -> Result<Self> {
        let (os, cpu) = plan::host(platform)?;
        let trigger = if night { "nightly" } else { "pull-request" };
        let test_rev = plan::recipe_rev(tests.as_bytes());
        let mut quick = Vec::new();
        let mut builds = Vec::new();
        let mut rows = Vec::new();
        if checks {
            for name in plan::BUILT_IN_CHECKS {
                quick.push(name.to_owned());
                builds.push(json!({"name":name}));
            }
        }
        for (building, text) in [(true, build), (false, tests)] {
            let parsed: Value =
                toml::from_str(text).map_err(|_| anyhow::anyhow!("unreadable gate recipe"))?;
            for step in parsed["step"]
                .as_array()
                .context("no gate steps")?
                .iter()
                .filter(|s| plan::command(s, os, cpu).is_some())
            {
                let name = step["name"].as_str().context("missing gate step name")?;
                let mut row = json!({"name":name});
                let on = step
                    .get("on")
                    .map(|v| serde_json::from_value::<Vec<String>>(v.clone()))
                    .transpose()
                    .context("invalid gate triggers")?;
                let on = on.as_deref();
                if !building && !whole {
                    if on.is_some_and(|on| on.iter().all(|t| t == "nightly")) {
                        continue;
                    }
                } else if let Some(reason) = hgl_ai_kit::kept_gate::trigger_skip(on, trigger) {
                    if !building || name != "pack" {
                        row["trigger_skip"] = reason.into();
                    }
                } else if building && whole && step["paths"].is_array() {
                    row["selection"] = json!(if night { "nightly" } else { "full" });
                }
                if building {
                    ensure!(
                        !checks || !name.starts_with("checks-"),
                        "reserved check step {name}"
                    );
                    if !matches!(name, "compile" | "pack") && row["trigger_skip"].is_null() {
                        quick.push(name.to_owned());
                    }
                    builds.push(row);
                } else {
                    rows.push(row);
                }
            }
        }
        if !builds.iter().any(|r| r["name"] == "pack") {
            builds.push(json!({"name":"pack"}));
        }
        ensure!(!rows.is_empty(), "empty full release plan");
        Ok(Self {
            quick,
            tests: Value::Array(rows),
            builds,
            test_rev,
        })
    }

    pub(super) async fn load(
        ws: &GitWorkspace,
        repo: &str,
        gate: &TrainGate,
        unit: &str,
        platform: &str,
        checks: bool,
        judge: bool,
    ) -> Result<Self> {
        let tip = gate.tip();
        let base = &gate.members[0].staged.main;
        let whole = unit == plan::REPOSITORY;
        let has_unit = plan::is_unit(unit)
            && ws
                .unit_manifests(base, "units/ in compile base", &[])
                .await?
                .contains_key(unit);
        let has_lib = plan::is_unit(unit)
            && !has_unit
            && ws
                .lib_manifests(base, "libs/ in compile base", &[])
                .await?
                .contains_key(unit);
        let own = plan::own_dir(unit, has_unit, has_lib, judge);
        let reviewed = !whole && own == plan::OwnDir::Reviewed;
        let dir = plan::recipe_dir_in(repo, unit, own);
        let files = [
            format!("{base}:{dir}recipe.toml"),
            if reviewed {
                format!("{base}:{dir}tests.toml")
            } else {
                plan::tests_file_in(repo, unit, own == plan::OwnDir::Lib, base, &tip.merge)
            },
        ];
        let texts = ws.texts(&files).await?;
        let [Some(build), Some(tests)] = texts.as_slice() else {
            anyhow::bail!("missing gate recipe for {unit}")
        };
        let night = if whole {
            let changed = crate::evidence::carry::files(ws, base, &tip.merge, false).await?;
            Change::of(tests, &changed)?.nightly()
        } else {
            false
        };
        Self::read(build, tests, platform, whole, night, checks)
    }
}
