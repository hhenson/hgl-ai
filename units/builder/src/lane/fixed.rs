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

fn manifest(path: &str) -> Option<&str> {
    let name = path
        .strip_prefix("units/")
        .and_then(|rest| rest.strip_suffix("/unit.toml"))
        .or_else(|| {
            path.strip_prefix("libs/")
                .and_then(|rest| rest.strip_suffix("/lib.toml"))
        })?;
    (!name.contains('/')).then_some(name)
}

fn unit_pairs(name: &str, text: &str) -> Result<Vec<Pair>> {
    #[derive(Deserialize)]
    struct Unit {
        name: String,
        platforms: Vec<String>,
    }
    ensure!(
        crate::recipe::unit_ok(name) && !unit::is_area(name) && name != unit::REPOSITORY,
        "invalid unit directory {name}"
    );
    let spec: Unit = toml::from_str(text)?;
    ensure!(spec.name == name, "wrong unit manifest for {name}");
    pairs(&spec.platforms)
}

impl Settings {
    fn repository_targets(
        &self,
        repo: &str,
        root: &str,
        manifests: &BTreeMap<String, String>,
    ) -> Result<request::MainTargets> {
        let mut targets = request::MainTargets::new();
        let mut add = |name: &str, pairs: Vec<Pair>| {
            targets.extend(
                pairs
                    .into_iter()
                    .map(|(os, arch)| (name.to_owned(), os.to_owned(), arch.to_owned())),
            );
        };
        for entry in root.split_terminator('\0') {
            let (info, name) = entry.split_once('\t').context("invalid root tree entry")?;
            match name {
                "recipe.toml" => {
                    ensure!(info.starts_with("100"), "root recipe is not a file");
                    add(unit::REPOSITORY, self.main_pairs(repo, unit::REPOSITORY)?)
                }
                unit::KIT | unit::CONTRACTS if info.starts_with("040000 tree ") => {
                    add(name, self.main_pairs(repo, name)?)
                }
                _ => (),
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for (path, text) in manifests {
            let name = manifest(path).context("invalid unit path")?;
            ensure!(seen.insert(name), "duplicate target {name}");
            add(name, unit_pairs(name, text)?);
        }
        ensure!(!targets.is_empty(), "no main targets at head");
        Ok(targets)
    }
}

impl Lane {
    pub(crate) fn fixed_main(
        &self,
        repo: &str,
        head: &str,
        only: Option<&str>,
    ) -> Result<(String, request::MainTargets)> {
        crate::check_head(head)?;
        self.with_main(repo, |src, tip| {
            self.git(src, &["merge-base", "--is-ancestor", head, tip])
                .context("head is not on main")?;
            let targets = if let Some(name) = only {
                ensure!(crate::recipe::unit_ok(name), "invalid unit");
                let pairs = if name == unit::REPOSITORY || unit::is_area(name) {
                    self.cfg.main_pairs(repo, name)?
                } else {
                    let dir = self
                        .dir_at(src, head, name)?
                        .unwrap_or_else(|| unit::dir(name));
                    let path = unit::path_in(&dir, unit::manifest_name(&dir));
                    unit_pairs(name, &self.git(src, &["show", &format!("{head}:{path}")])?)?
                };
                pairs
                    .into_iter()
                    .map(|(os, arch)| (name.into(), os.into(), arch.into()))
                    .collect()
            } else {
                let root = self.git(
                    src,
                    &[
                        "ls-tree",
                        "-z",
                        head,
                        "--",
                        "recipe.toml",
                        unit::KIT,
                        unit::CONTRACTS,
                    ],
                )?;
                let manifests = self.read_tree_files(src, head, ["units", "libs"], |path| {
                    manifest(path).is_some()
                })?;
                self.cfg.repository_targets(repo, &root, &manifests)?
            };
            Ok((tip.into(), targets))
        })
    }

    pub(super) fn fixed_plan(
        &self,
        src: &str,
        unit: &str,
        dir: &str,
        recipe: &Recipe,
        reviewed: Option<&Reviewed>,
        left_out: &std::collections::BTreeSet<String>,
    ) -> Result<(Value, String)> {
        let text = if let Some(plan) = reviewed {
            Some(plan.tests.clone())
        } else {
            let file = unit::path_in(dir, "tests.toml");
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
    fn full_main_combines_root_areas_and_direct_unit_manifests() {
        let cfg: Settings = serde_json::from_value(json!({
            "host":"host-a","root":"unused","tree":"unused","checks":"unused","toolchain":"fixture",
            "main_platforms":{"demo":{"platforms":["linux"], "units":{"kit":["mac"]}}}
        }))
        .unwrap();
        let root = "040000 tree a\tkit\x00040000 tree b\tcontracts\x00100644 blob c\trecipe.toml\0";
        let files = BTreeMap::from([(
            "units/cli/unit.toml".into(),
            "name='cli'\nplatforms=['linux','linux-arm64']".into(),
        )]);
        assert!(manifest("units/cli/nested/unit.toml").is_none());
        let targets = cfg.repository_targets("demo", root, &files).unwrap();
        assert_eq!(
            targets,
            [
                ("repository", "linux", "x86_64"),
                ("kit", "macos", "aarch64"),
                ("contracts", "linux", "x86_64"),
                ("cli", "linux", "x86_64"),
                ("cli", "linux", "aarch64")
            ]
            .map(|(unit, os, arch)| (unit.into(), os.into(), arch.into()))
            .into()
        );
        assert_eq!(cfg.repository_targets("demo", "", &files).unwrap().len(), 2);
        assert!(
            cfg.repository_targets("demo", "", &BTreeMap::new())
                .is_err()
        );
    }

    #[test]
    fn full_main_includes_library_manifests_and_refuses_name_collisions() {
        let cfg: Settings = serde_json::from_value(json!({
            "host":"host-a","root":"unused","tree":"unused","checks":"unused","toolchain":"fixture",
            "main_platforms":{"demo":{"platforms":["linux"]}}
        }))
        .unwrap();
        let files = BTreeMap::from([
            (
                "units/cli/unit.toml".into(),
                "name='cli'\nplatforms=['linux-x86_64']".into(),
            ),
            (
                "libs/recipe/lib.toml".into(),
                "name='recipe'\njob='reads recipes'\nplatforms=['linux-x86_64','macos-arm64']\nusers=['cli']".into(),
            ),
        ]);
        assert!(manifest("libs/recipe/nested/lib.toml").is_none());
        let targets = cfg.repository_targets("demo", "", &files).unwrap();
        assert_eq!(
            targets,
            [
                ("cli", "linux", "x86_64"),
                ("recipe", "linux", "x86_64"),
                ("recipe", "macos", "aarch64"),
            ]
            .map(|(unit, os, arch)| (unit.into(), os.into(), arch.into()))
            .into()
        );
        let dup = BTreeMap::from([
            (
                "units/recipe/unit.toml".into(),
                "name='recipe'\nplatforms=['linux-x86_64']".into(),
            ),
            (
                "libs/recipe/lib.toml".into(),
                "name='recipe'\nplatforms=['linux-x86_64']".into(),
            ),
        ]);
        assert!(cfg.repository_targets("demo", "", &dup).is_err());
    }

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
