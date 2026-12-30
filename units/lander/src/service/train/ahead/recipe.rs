use super::*;

pub(in crate::service::train) struct RecipePlan {
    pub quick: Vec<String>,
    pub tests: Value,
    pub builds: Vec<Value>,
    pub test_rev: u64,
}

fn applies(step: &Value, os: &str, cpu: &str) -> bool {
    let run = &step["run"];
    (run.is_string() || run[os].is_string() || run["default"].is_string())
        && [("platforms", os), ("arch", cpu)]
            .iter()
            .all(|(key, here)| {
                step[*key]
                    .as_array()
                    .is_none_or(|a| a.iter().any(|s| s == *here))
            })
}

fn skip(step: &Value, night: bool) -> Option<&'static str> {
    let on = step["on"].as_array()?;
    if on.iter().any(|s| {
        if night {
            s == "nightly"
        } else {
            s == "pull-request" || s == "train"
        }
    }) {
        return None;
    }
    Some(if on.iter().all(|s| s == "main") {
        "main-only"
    } else if on.iter().all(|s| s == "release") {
        "release-only"
    } else if on.iter().all(|s| s == "release" || s == "main") {
        "main-release-only"
    } else {
        "trigger-mismatch"
    })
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
        let (os, arch) = platform.split_once('-').context("invalid gate platform")?;
        let cpu = if arch == "arm64" { "aarch64" } else { arch };
        let test_rev = plan::recipe_rev(tests.as_bytes());
        let mut quick = Vec::new();
        let mut builds = Vec::new();
        let mut rows = Vec::new();
        if checks {
            for name in [
                "checks-change",
                "checks-contracts",
                "checks-units",
                "checks-literals",
            ] {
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
                .filter(|s| applies(s, os, cpu))
            {
                let name = step["name"].as_str().context("missing gate step name")?;
                let mut row = json!({"name":name});
                if !building && !whole {
                    if step["on"]
                        .as_array()
                        .is_some_and(|on| on.iter().all(|t| t == "nightly"))
                    {
                        continue;
                    }
                } else if let Some(reason) = skip(step, night) {
                    if !building || name != "pack" {
                        row["trigger_skip"] = reason.into();
                    }
                } else if building && whole && step["paths"].is_array() {
                    row["selection"] = json!(if night { "nightly" } else { "full" });
                }
                if building {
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
    ) -> Result<Self> {
        let tip = gate.tip();
        let base = &gate.members[0].staged.main;
        let whole = unit == plan::REPOSITORY;
        let reviewed = plan::is_area(unit)
            || (plan::is_unit(unit)
                && !ws
                    .unit_manifests(base, "units/ in compile base", &[])
                    .await?
                    .contains_key(unit));
        let dir = if whole {
            String::new()
        } else if reviewed {
            format!("units/builder/plans/{repo}/{unit}/")
        } else {
            format!("units/{unit}/")
        };
        let files = [
            format!("{base}:{dir}recipe.toml"),
            if reviewed {
                format!("{base}:{dir}tests.toml")
            } else {
                plan::tests_file_at(repo, unit, base, &tip.merge)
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
