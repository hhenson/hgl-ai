//! Admission and recipe inputs for an operator's fixed main.
use super::*;
use crate::{build::Trigger, unit};

#[derive(Clone, Debug, Deserialize)]
pub struct MainPlatforms {
    /// setting: rights: default platforms admitted for this repository
    #[serde(default)]
    platforms: Vec<String>,
    /// setting: rights: platform allowlist replacing the repository default per unit
    #[serde(default)]
    units: BTreeMap<String, Vec<String>>,
}

pub(crate) type Pair = (&'static str, &'static str);

fn pairs(names: &[String]) -> Result<Vec<Pair>> {
    ensure!(!names.is_empty(), "empty main platform matrix");
    let mut result = Vec::new();
    for name in names {
        let pair = match name.as_str() {
            "linux" | "linux-x86_64" => ("linux", "x86_64"),
            "linux-arm64" => ("linux", "aarch64"),
            "mac" | "macos" | "macos-arm64" => ("macos", "aarch64"),
            "macos-x86_64" => ("macos", "x86_64"),
            "windows" | "windows-x86_64" => ("windows", "x86_64"),
            "windows-arm64" => ("windows", "aarch64"),
            _ => bail!("unknown main platform {name}"),
        };
        if !result.contains(&pair) {
            result.push(pair);
        }
    }
    Ok(result)
}

impl Settings {
    pub(crate) fn main_pairs(&self, repo: &str, unit: &str) -> Result<Vec<Pair>> {
        let m = self
            .main_platforms
            .get(repo)
            .context("missing builder.main_platforms entry")?;
        pairs(m.units.get(unit).unwrap_or(&m.platforms))
    }
}

impl Lane {
    pub(crate) fn fixed_main(
        &self,
        repo: &str,
        unit: &str,
        head: &str,
    ) -> Result<(String, Vec<Pair>)> {
        crate::check_head(head)?;
        ensure!(crate::recipe::unit_ok(unit), "invalid unit");
        self.with_main(repo, |src, tip| {
            self.git(src, &["merge-base", "--is-ancestor", head, tip])
                .context("head is not on main")?;
            let matrix = if unit == unit::REPOSITORY || unit::is_area(unit) {
                self.cfg.main_pairs(repo, unit)?
            } else {
                #[derive(Deserialize)]
                struct Unit {
                    name: String,
                    platforms: Vec<String>,
                }
                let file = unit::path(unit, "unit.toml");
                let text = self.git(src, &["show", &format!("{head}:{file}")])?;
                let spec: Unit = toml::from_str(&text)?;
                ensure!(spec.name == unit, "wrong unit manifest");
                pairs(&spec.platforms)?
            };
            Ok((tip.into(), matrix))
        })
    }

    pub(super) fn fixed_plan(
        &self,
        src: &str,
        unit: &str,
        recipe: &Recipe,
        reviewed: Option<&Reviewed>,
        left_out: &std::collections::BTreeSet<String>,
    ) -> Result<(Value, String)> {
        let text = if let Some(plan) = reviewed {
            Some(plan.tests.clone())
        } else {
            let file = unit::path(unit, "tests.toml");
            let found = self.git(src, &["ls-tree", "HEAD", "--", &file])?;
            (!found.is_empty())
                .then(|| self.blob(src, &format!("HEAD:{file}")))
                .transpose()?
        };
        let tests = text
            .as_deref()
            .map(|s| Recipe::test_steps(s, true).map_err(crate::recipe::RecipeError::told))
            .transpose()?;
        if let Some(t) = &tests {
            ensure!(
                t.repo == recipe.repo && t.unit.as_deref().is_none_or(|u| u == unit),
                "wrong main tests"
            );
        }
        let text = match text {
            Some(text) => text,
            None => toml::to_string(&json!({"repo":recipe.repo,"unit":unit,"step":[]}))?,
        };
        let os = self.exec.platform();
        let mut build = plan(recipe, os, &self.arch);
        for row in &mut build {
            if left_out.contains(field(row, "name")?) {
                row["status"] = "skipped".into();
                row["reason"] = "left out by the landed recipe".into();
            }
        }
        let tests = tests
            .as_ref()
            .map(|r| plan(r, os, &self.arch))
            .unwrap_or_default();
        let mut result = json!({"tests":tests});
        // Keep a recipe skip distinct from the archive that carries the tester inputs.
        let pack = build.iter().find(|s| s["name"] == "pack");
        if pack.is_none_or(|s| s["status"] == "skipped") {
            let mut name = "pack".to_owned();
            if pack.is_some() {
                let mut index = 0;
                name = "test-archive".into();
                while build.iter().any(|s| s["name"] == name) {
                    index += 1;
                    name = format!("test-archive-{index}");
                }
                result["archive"] = name.clone().into();
            }
            build.push(json!({"name":name,"status":"planned"}));
        }
        result["build"] = build.into();
        Ok((result, text))
    }
}

fn plan(recipe: &Recipe, os: Platform, arch: &str) -> Vec<Value> {
    recipe
        .steps
        .iter()
        .map(|s| {
            let why = if !s.applies(os) || !s.on_arch(Some(arch)) {
                Some("excluded by platform or architecture")
            } else if s.trigger_skip(&Trigger::Full).is_some() {
                Some("excluded by main trigger")
            } else {
                None
            };
            match why {
                Some(reason) => json!({"name":s.name,"status":"skipped","reason":reason}),
                None => json!({"name":s.name,"status":"planned"}),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aliases_are_one_wire_pair() {
        assert_eq!(
            pairs(&[
                "mac".into(),
                "macos-arm64".into(),
                "linux".into(),
                "windows".into()
            ])
            .unwrap(),
            [
                ("macos", "aarch64"),
                ("linux", "x86_64"),
                ("windows", "x86_64")
            ]
        );
        assert!(pairs(&[]).is_err());
        assert!(pairs(&["other".into()]).is_err());
    }

    #[test]
    fn main_ignores_paths_and_keeps_skips_in_recipe_order() {
        assert!(
            Recipe::test_steps("repo=\"demo\"\nstep=[]", true)
                .unwrap()
                .steps
                .is_empty()
        );
        let recipe = Recipe::test_plan(
            r#"
repo="demo"
[[step]]
name="first"
run="one"
paths=["src/**"]
[[step]]
name="second"
run="two"
on=["nightly"]
[[step]]
name="third"
run="three"
on=["main"]
"#,
        )
        .unwrap();
        let rows = plan(&recipe, Platform::Linux, "x86_64");
        assert_eq!(rows[0]["status"], "planned");
        assert_eq!(rows[1]["status"], "skipped");
        assert!(rows[1]["reason"].is_string());
        assert_eq!(rows[2]["status"], "planned");
    }
}
