//! A train asks for full path coverage. Even when later changes cancel a
//! path, no step can be left out by path. Triggers still apply. The builder
//! can select only one trigger for the whole repository on a given tip.
use super::{Pass, Train, scope::Source, work::Kind};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::kept_gate::{trigger_selected, trigger_skip};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub(super) mod compile;
mod reviewed;
#[cfg(test)]
pub(super) mod tests;

pub(super) const BUILD: &str = "file.builder.recipe.v2";
const TESTS: &str = "file.tester.tests.v2";
const REPOSITORY: &str = "repository";

#[derive(Clone, Deserialize)]
struct Recipe {
    repo: String,
    unit: Option<String>,
    step: Vec<Step>,
    release: Option<Release>,
    #[serde(default)]
    source: Vec<Named>,
    #[serde(default)]
    git: Vec<Named>,
    #[serde(default)]
    resource: Vec<Resource>,
}

#[derive(Clone, Deserialize)]
struct Named {
    name: String,
}

#[derive(Clone, Deserialize)]
struct Resource {
    name: String,
    mode: String,
    #[serde(default)]
    platforms: Vec<String>,
    #[serde(default)]
    git: Option<String>,
}

#[derive(Clone, Deserialize)]
struct Release {
    paths: Vec<String>,
    steps: Vec<String>,
}

#[derive(Clone, Deserialize)]
struct Step {
    name: String,
    run: Value,
    compile: Option<String>,
    parser: Option<String>,
    #[serde(default)]
    needs: Vec<String>,
    #[serde(default)]
    cwd: String,
    platforms: Option<Vec<String>>,
    arch: Option<Vec<String>>,
    on: Option<Vec<String>>,
    paths: Option<Vec<String>>,
}

impl Step {
    fn here(&self, os: &str, cpu: &str) -> bool {
        self.applies(os)
            && self
                .arch
                .as_ref()
                .is_none_or(|a| a.iter().any(|n| n == cpu))
    }

    fn applies(&self, os: &str) -> bool {
        self.platforms
            .as_ref()
            .is_none_or(|p| p.iter().any(|n| n == os))
            && self.command(os).is_some()
    }

    fn command(&self, os: &str) -> Option<&str> {
        [&self.run, &self.run[os], &self.run["default"]]
            .into_iter()
            .find_map(Value::as_str)
    }

    fn selected(&self, trigger: &str) -> bool {
        trigger_selected(self.on.as_deref(), trigger)
    }

    fn skip(&self, trigger: &str) -> Option<&'static str> {
        trigger_skip(self.on.as_deref(), trigger)
    }
}

impl Recipe {
    fn parse(text: &str, schema: &str) -> Result<Self> {
        let value: Value = toml::from_str(text).ok().context("invalid gate recipe")?;
        ensure!(
            hgl_ai_kit::testing::player::Contracts::built()
                .is_ok_and(|mut schemas| schemas.check_value(schema, &value).is_empty()),
            "invalid {schema}"
        );
        // The unit rules do not yet admit target or package omissions.
        ensure!(
            value
                .get("left_out")
                .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty)),
            "unproved recipe omission"
        );
        let recipe: Self = serde_json::from_value(value)
            .ok()
            .context("invalid gate recipe")?;
        let mut names = BTreeSet::new();
        for s in &recipe.step {
            ensure!(
                names.insert(&s.name)
                    && [&s.on, &s.paths, &s.platforms, &s.arch]
                        .iter()
                        .all(|v| v.as_ref().is_none_or(|a| !a.is_empty()))
                    && s.run.as_object().is_none_or(|rows| !rows.is_empty()
                        && rows.keys().all(|k| matches!(
                            k.as_str(),
                            "linux" | "macos" | "windows" | "default"
                        ))),
                "invalid or repeated gate step"
            );
        }
        if let Some(r) = &recipe.release {
            ensure!(
                schema == TESTS
                    && !r.paths.is_empty()
                    && r.paths.iter().all(|p| !p
                        .contains(['\\', ':', '[', ']', '*', '?', '{', '}', '!'])
                        && !p.chars().any(char::is_control)
                        && p.split('/').all(|part| !matches!(part, "" | "." | "..")))
                    && !r.steps.is_empty()
                    && r.steps.iter().all(|name| recipe
                        .step
                        .iter()
                        .any(|step| step.name == *name && step.selected("nightly"))),
                "invalid release trigger"
            );
            for os in ["linux", "macos", "windows"] {
                let applies = |step: &&Step| step.applies(os);
                let mut here = recipe.step.iter().filter(applies).peekable();
                ensure!(
                    here.peek().is_none() || here.any(|s| r.steps.contains(&s.name)),
                    "no release step for {os}"
                );
            }
        }
        if schema != TESTS {
            recipe.validate_needs()?;
        }
        Ok(recipe)
    }

    fn validate_needs(&self) -> Result<()> {
        let mut sources = BTreeSet::new();
        for src in &self.source {
            ensure!(
                sources.insert(src.name.as_str()),
                "source {} appears twice",
                src.name
            );
        }
        let mut gits = BTreeSet::new();
        for dep in &self.git {
            ensure!(
                gits.insert(dep.name.as_str()),
                "git dependency {} appears twice",
                dep.name
            );
        }
        let mut resources = BTreeSet::new();
        for res in &self.resource {
            ensure!(
                resources.insert((res.name.as_str(), res.mode.as_str()))
                    && res.git.as_deref().is_none_or(|g| gits.contains(g)),
                "invalid or duplicate resource {}/{}",
                res.name,
                res.mode
            );
        }
        let mut seen = BTreeSet::new();
        for step in &self.step {
            let mut step_resources = BTreeSet::new();
            for text in &step.needs {
                let (kind, of) = text.split_once(':').unwrap_or(("step", text.as_str()));
                ensure!(
                    !of.is_empty(),
                    "step {} has an invalid need {text}",
                    step.name
                );
                match kind {
                    "step" => ensure!(
                        seen.contains(of),
                        "step {} needs step {of}, which is not before it",
                        step.name
                    ),
                    "source" => ensure!(
                        sources.contains(of),
                        "step {} needs source {of}, which is not declared",
                        step.name
                    ),
                    "git" => ensure!(
                        gits.contains(of),
                        "step {} needs git {of}, which is not declared",
                        step.name
                    ),
                    "resource" => {
                        let (name, mode) = of.split_once('/').unwrap_or((of, "plain"));
                        ensure!(
                            resources.contains(&(name, mode)) && step_resources.insert(name),
                            "step {} needs resource {of}, which is not declared or repeated",
                            step.name
                        );
                    }
                    "sdk" | "tool" => {}
                    _ => anyhow::bail!("step {} has an invalid need {text}", step.name),
                }
            }
            ensure!(
                seen.insert(step.name.as_str()),
                "two steps have the name {}",
                step.name
            );
        }
        Ok(())
    }
}

impl Recipe {
    /// A reviewed plan has to run whole, so no filter may leave out a step.
    fn owned(&self, repo: &str, unit: &str, optional_unit: bool, reviewed: bool) -> Result<()> {
        ensure!(
            self.repo == repo
                && self
                    .unit
                    .as_deref()
                    .map_or(optional_unit, |name| name == unit),
            "wrong gate recipe owner"
        );
        ensure!(
            unit == REPOSITORY || self.release.is_none(),
            "unexpected release rule"
        );
        ensure!(
            !reviewed
                || self
                    .step
                    .iter()
                    .all(|s| s.on.is_none() && s.paths.is_none()),
            "partial reviewed plan"
        );
        Ok(())
    }
}

/// The build recipe that published main has for a unit. Every gate reads it here.
struct Activated {
    dir: String,
    /// It is a reviewed plan and not the unit's own recipe.
    reviewed: bool,
    recipe: Recipe,
    rev: u64,
}

impl Activated {
    fn read(
        src: &impl Source,
        repo: &str,
        base: &str,
        unit: &str,
        judged: bool,
        schema: &str,
        in_inventory: impl FnOnce() -> Result<bool>,
    ) -> Result<Self> {
        let whole = unit == REPOSITORY;
        let area = matches!(unit, "kit" | "contracts");
        let reviewed = area || (judged && !whole && !in_inventory()?);
        let dir = if reviewed {
            format!("units/builder/plans/{repo}/{unit}/")
        } else if whole {
            String::new()
        } else {
            format!("units/{unit}/")
        };
        let text = src.file(base, &format!("{dir}recipe.toml"))?;
        let recipe = Recipe::parse(&text, schema)?;
        recipe.owned(repo, unit, false, reviewed)?;
        Ok(Self {
            dir,
            reviewed,
            recipe,
            rev: revision(&text),
        })
    }
}

fn revision(text: &str) -> u64 {
    u64::from_be_bytes(Sha256::digest(text.as_bytes())[..8].try_into().unwrap()) >> 1
}

#[derive(Default)]
pub(super) struct Root {
    tests: Option<(Recipe, u64)>,
    pub(super) nightly: Option<bool>,
    stacked: bool,
}

pub(super) enum ReleaseGate<'a> {
    None,
    Ordinary,
    Cut(Vec<&'a str>),
}

fn validate_repository(repo: &str, build: &Recipe, tests: &Recipe, candidate: &str) -> Result<()> {
    let candidate = Recipe::parse(candidate, BUILD)?;
    ensure!(
        candidate.repo == repo && candidate.unit.as_deref() == Some(REPOSITORY),
        "wrong candidate recipe owner"
    );
    let names: BTreeSet<_> = tests.step.iter().map(|s| &s.name).collect();
    ensure!(
        [build, &candidate]
            .iter()
            .all(|r| r.step.iter().all(|s| !names.contains(&s.name))),
        "repository build and test steps share a name"
    );
    Ok(())
}

impl Root {
    pub(super) fn read(src: &impl Source, train: &Train, gate: &[Pass]) -> Result<Self> {
        if gate.iter().any(|p| p.unit == REPOSITORY) {
            let text = src.file(&train.tip, "tests.toml")?;
            return Self::repository(&text, train.members.len() > 1);
        }
        Ok(Self::default())
    }

    pub(super) fn repository(text: &str, stacked: bool) -> Result<Self> {
        Ok(Self {
            tests: Some((Recipe::parse(text, TESTS)?, revision(text))),
            nightly: None,
            stacked,
        })
    }

    // Repository-only landings normally rely on the persisted plan. A
    // kept gate needs the same independent reconstruction as a unit train.
    pub(super) fn full_repository(
        &self,
        repo: &str,
        text: &str,
        candidate: &str,
        judged: bool,
    ) -> Result<Plans> {
        let (tests, test_rev) = self.tests.as_ref().context("missing repository tests")?;
        let build = Recipe::parse(text, BUILD)?;
        validate_repository(repo, &build, tests, candidate)?;
        ensure!(
            [&build, tests]
                .iter()
                .all(|r| r.repo == repo && r.unit.as_deref() == Some(REPOSITORY)),
            "wrong gate recipe owner"
        );
        let unit = Unit {
            build,
            tests: tests.clone(),
            test_rev: *test_rev,
            nightly: self.nightly.context("missing release comparison")?,
            judged,
        };
        Ok(Plans(BTreeMap::from([(REPOSITORY.into(), unit)])))
    }

    // No release rule, an ordinary change under a release rule, or a
    // release cut with the steps required on this platform.
    pub(super) fn release_for(&self, platform: &str) -> Result<ReleaseGate<'_>> {
        let Some((recipe, _)) = &self.tests else {
            anyhow::bail!("missing merged tests.toml");
        };
        let Some(rule) = &recipe.release else {
            return Ok(ReleaseGate::None);
        };
        if !self.nightly.context("missing release comparison")? {
            return Ok(ReleaseGate::Ordinary);
        }
        let (os, arch) = platform.split_once('-').context("invalid gate platform")?;
        let cpu = if arch == "arm64" { "aarch64" } else { arch };
        let names: Vec<_> = recipe
            .step
            .iter()
            .filter(|s| rule.steps.contains(&s.name) && s.here(os, cpu))
            .map(|s| s.name.as_str())
            .collect();
        ensure!(!names.is_empty(), "no release step on this platform");
        Ok(ReleaseGate::Cut(names))
    }

    /// Consume each branch and each first-parent diff before discarding
    /// its paths. A final comparison alone cannot recover a reverted cut.
    pub(super) fn observe(&mut self, paths: &BTreeSet<String>) -> Result<()> {
        let Some((recipe, _)) = &self.tests else {
            return Ok(());
        };
        ensure!(
            !self.stacked || !(paths.contains("recipe.toml") || paths.contains("tests.toml")),
            "a repository recipe change needs its own gate"
        );
        let cut = recipe.release.as_ref().is_some_and(|r| {
            paths.iter().any(|path| {
                r.paths.iter().any(|p| {
                    path.strip_prefix(p)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                })
            })
        });
        ensure!(
            self.nightly.replace(cut).is_none_or(|old| old == cut),
            "the train requires both release and pull-request triggers"
        );
        Ok(())
    }
}

pub(super) struct Plans(BTreeMap<String, Unit>);

struct Unit {
    build: Recipe,
    tests: Recipe,
    test_rev: u64,
    nightly: bool,
    judged: bool,
}

impl Plans {
    pub(super) fn read(
        src: &impl Source,
        repo: &str,
        train: &Train,
        gate: &[Pass],
        mut root: Root,
        judged: bool,
    ) -> Result<Self> {
        let units: BTreeSet<_> = gate.iter().map(|p| p.unit.as_str()).collect();
        let mut inventory = None;
        let mut plans = BTreeMap::new();
        for unit in units {
            let whole = unit == REPOSITORY;
            let Activated {
                dir,
                reviewed,
                recipe: build,
                ..
            } = Activated::read(src, repo, &train.base, unit, judged, BUILD, || {
                let set = match &inventory {
                    Some(set) => set,
                    None => inventory.insert(src.inventory(&train.base)?),
                };
                Ok(set.contains(unit))
            })?;
            let (tests, test_rev, nightly) = if whole {
                let (tests, rev) = root.tests.take().context("missing repository tests")?;
                (tests, rev, root.nightly.context("no repository trigger")?)
            } else {
                let at = if reviewed { &train.base } else { &train.tip };
                let text = src.file(at, &format!("{dir}tests.toml"))?;
                (Recipe::parse(&text, TESTS)?, revision(&text), false)
            };
            if whole {
                validate_repository(repo, &build, &tests, &src.file(&train.tip, "recipe.toml")?)?;
            }
            tests.owned(repo, unit, !whole && !reviewed, reviewed)?;
            if reviewed {
                reviewed::check(
                    src,
                    train,
                    gate.iter()
                        .filter(|p| p.unit == unit)
                        .map(|p| p.platform.as_str()),
                    unit,
                    &dir,
                    &[&build, &tests],
                )?;
            }
            plans.insert(
                unit.to_owned(),
                Unit {
                    build,
                    tests,
                    test_rev,
                    nightly,
                    judged,
                },
            );
        }
        Ok(Self(plans))
    }

    pub(super) fn check_kept_build(
        &self,
        pass: &Pass,
        build: &Value,
        maker: &Value,
        base: &str,
    ) -> Result<()> {
        self.0
            .get(&pass.unit)
            .context("missing unit plan")?
            .check_with_pack(pass, Kind::Build, build, base, Some(maker))
    }

    pub(super) fn check(&self, pass: &Pass, kind: Kind, doc: &Value, base: &str) -> Result<()> {
        self.0
            .get(&pass.unit)
            .context("missing unit plan")?
            .check(pass, kind, doc, base)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Expected {
    Run,
    Selected(&'static str),
    Skip(&'static str),
}
use Expected::{Run, Selected, Skip};
type Rows<'a> = BTreeMap<&'a str, Expected>;

impl Unit {
    fn check(&self, pass: &Pass, kind: Kind, doc: &Value, base: &str) -> Result<()> {
        let maker = doc.get("reused").is_none().then_some(doc);
        self.check_with_pack(pass, kind, doc, base, maker)
    }

    fn check_with_pack(
        &self,
        pass: &Pass,
        kind: Kind,
        doc: &Value,
        base: &str,
        maker: Option<&Value>,
    ) -> Result<()> {
        let (os, arch) = pass
            .platform
            .split_once('-')
            .context("invalid gate platform")?;
        let cpu = if arch == "arm64" { "aarch64" } else { arch };
        let here = |s: &&Step| s.here(os, cpu);
        let whole = pass.unit == REPOSITORY;
        let trigger = if self.nightly {
            "nightly"
        } else {
            "pull-request"
        };
        let mut tests = Rows::new();
        for step in self.tests.step.iter().filter(here) {
            if whole {
                tests.insert(&step.name, step.skip(trigger).map_or(Run, Skip));
            } else if step
                .on
                .as_ref()
                .is_none_or(|on| on.iter().any(|s| s != "nightly"))
            {
                // Without a plan the tester leaves night-only steps out of a release.
                tests.insert(&step.name, Run);
            }
        }
        ensure!(!tests.is_empty(), "empty release test plan");
        if self.nightly {
            let release = self
                .tests
                .release
                .as_ref()
                .context("missing release rule")?;
            ensure!(
                release
                    .steps
                    .iter()
                    .any(|name| tests.get(name.as_str()) == Some(&Run)),
                "no release step on this platform"
            );
        }
        let kept = kind == Kind::Build && doc.get("compile_only").is_some();
        if kept {
            ensure!(
                whole || doc.get("compared").is_none(),
                "unexpected repository plan"
            );
            // A producer behind reuse may supply the pack without having
            // its own run. Check its build rows below in either case.
            if let Some(gate) = doc.get("gate") {
                let scope = &gate["request"]["body"];
                compare(&tests, &scope["plan"], true)?;
                let expected = self
                    .tests
                    .step
                    .iter()
                    .filter(|s| tests.contains_key(s.name.as_str()))
                    .map(|s| s.name.as_str());
                let actual = scope["plan"]
                    .as_array()
                    .context("missing gate plan")?
                    .iter()
                    .filter_map(|s| s["name"].as_str());
                ensure!(
                    scope["test_rev"] == self.test_rev && expected.eq(actual),
                    "wrong admitted test recipe or order"
                );
            }
        } else if whole {
            compare(&tests, &doc["test_plan"], true)?;
        } else {
            ensure!(
                doc.get("test_plan").is_none() && doc.get("compared").is_none(),
                "unexpected repository plan"
            );
        }
        if kind == Kind::Run {
            ensure!(
                doc["recipe_rev"] == self.test_rev && doc["full"] == true,
                "wrong release test recipe or partial run"
            );
            return compare(&tests, &doc["steps"], false);
        }
        ensure!(
            doc["asked"]["request"]["body"]["full"] == true && (!whole || doc["compared"] == base),
            "gate needs full coverage at published main"
        );
        let mut builds = Rows::new();
        if self.judged {
            for name in [
                "checks-change",
                "checks-contracts",
                "checks-units",
                "checks-literals",
            ] {
                builds.insert(name, Run);
            }
        }
        let mut pack_index = None;
        let offset = builds.len();
        for (i, step) in self.build.step.iter().filter(here).enumerate() {
            ensure!(
                !self.judged || !step.name.starts_with("checks-"),
                "reserved build step"
            );
            let skip = step.skip(trigger);
            if step.name == "pack" {
                // Only whole-repository builds replace a trigger skip with
                // synthetic packing. A scheduled command on the producer
                // has a one-based index. A synthetic row never does.
                ensure!(whole || skip.is_none(), "unit packing was skipped");
                pack_index = skip.is_none().then_some(offset + i + 1);
            }
            let expected = match skip {
                Some(_) if step.name == "pack" => Run,
                Some(reason) => Skip(reason),
                None if whole && step.paths.is_some() => {
                    Selected(if self.nightly { "nightly" } else { "full" })
                }
                None => Run,
            };
            builds.insert(&step.name, expected);
        }
        ensure!(builds.len() > offset, "empty gate build");
        builds.entry("pack").or_insert(Run);
        compare(&builds, &doc["steps"], false)?;
        if kept {
            quick_steps(&builds, &doc["compile_only"])?;
        }
        if let Some(maker) = maker {
            let pack = maker["steps"]
                .as_array()
                .and_then(|steps| steps.iter().find(|s| s["name"] == "pack"))
                .context("missing packing result")?;
            ensure!(
                match pack_index {
                    Some(i) => pack["index"] == i,
                    None => pack.get("index").is_none(),
                },
                "wrong scheduled or synthetic pack result"
            );
        }
        Ok(())
    }
}

fn quick_steps(builds: &Rows<'_>, options: &Value) -> Result<()> {
    let mut extras: BTreeSet<_> = builds
        .iter()
        .filter_map(|(&name, expected)| {
            (!matches!(name, "compile" | "pack") && !matches!(expected, Skip(_))).then_some(name)
        })
        .collect();
    for name in options["quick_steps"].as_array().into_iter().flatten() {
        ensure!(
            extras.remove(name.as_str().context("invalid quick step")?),
            "invalid quick step"
        );
    }
    ensure!(extras.is_empty(), "missing quick step");
    Ok(())
}

fn compare(expected: &Rows<'_>, rows: &Value, plan: bool) -> Result<()> {
    let rows = rows.as_array().context("missing plan or result")?;
    ensure!(rows.len() == expected.len(), "wrong step count");
    let mut seen = BTreeSet::new();
    for row in rows {
        let name = row["name"].as_str().context("missing gate step name")?;
        let expected = expected.get(name).context("unexpected step")?;
        let (selection, skip) = match *expected {
            Run => (None, None),
            Selected(why) => (Some(why), None),
            Skip(why) => (None, Some(why)),
        };
        ensure!(
            seen.insert(name)
                && row.get("left_for").is_none()
                && row.get("selection").map(Value::as_str) == selection.map(Some)
                && row.get("trigger_skip").map(Value::as_str) == skip.map(Some)
                && (plan || row["status"] == if skip.is_some() { "skipped" } else { "pass" })
                && (skip.is_none() || row.get("reason").is_none()),
            "wrong step or omission"
        );
    }
    Ok(())
}
