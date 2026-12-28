//! What a gate or Ready build of hgl-ai is for, and by which plan (hgl-ai#2688). The
//! target follows from the change itself, before any recipe is read. A unit on main has
//! the recipe there. The kit, the contracts and a unit that main does not have yet get
//! the plan that main holds for them in `units/builder/plans/` (README.md).
use super::Lane;
use crate::{
    Recipe,
    exec::Workspace,
    recipe::{Run, Step},
    unit::{self, CONTRACTS, KIT, REPOSITORY},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// The change is not one of the unit that the request names. No retry changes that.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct WrongTarget(String);

macro_rules! demand {
    ($cond:expr, $($why:tt)*) => {
        if !$cond {
            return Err(WrongTarget(format!($($why)*)));
        }
    };
}

mod train;

/// The one target of a change, from the exit and the result of `checks change`.
fn primary(exit: Option<i32>, result: &Value) -> Result<String, WrongTarget> {
    let why = result["findings"][0]["message"].as_str();
    let why = why
        .or(result["error"].as_str())
        .unwrap_or("no reason given");
    demand!(exit == Some(0), "checks change refuses the change: {why}");
    let areas: Option<BTreeSet<_>> = result["areas"]
        .as_array()
        .and_then(|areas| areas.iter().map(Value::as_str).collect());
    let Some(mut areas) = areas else {
        return Err(WrongTarget("checks change names no areas".into()));
    };
    demand!(!areas.is_empty(), "the change touches no file");
    let named = |area: &str| {
        let unit = area.strip_prefix("units/")?;
        let ok = crate::recipe::unit_ok(unit) && unit != REPOSITORY && !unit::is_area(unit);
        ok.then(|| unit.to_owned())
    };
    let all: Vec<_> = areas.iter().copied().collect();
    let all = all.join(", ");
    // Only the one row of units/checks/one-area.tsv gives `other` a second area.
    if areas.remove("other") {
        demand!(
            areas.is_empty() || areas.iter().eq([&CONTRACTS]),
            "no target for a change of {all}"
        );
        return Ok(REPOSITORY.into());
    }
    // The kit's dependencies, with the locks of the units that have them.
    if areas.remove(KIT) {
        demand!(
            areas.iter().all(|area| named(area).is_some()),
            "no target for a change of {all}"
        );
        return Ok(KIT.into());
    }
    let one = areas.first().filter(|_| areas.len() == 1);
    match one {
        Some(&CONTRACTS) => Ok(CONTRACTS.into()),
        Some(area) => named(area).ok_or(WrongTarget(format!("no target for a change of {all}"))),
        None => Err(WrongTarget(format!("no target for a change of {all}"))),
    }
}

/// Files of a commit below one directory: path, mode and object.
type Files = BTreeMap<String, (String, String)>;

/// A plan for a target without a recipe on main, read from main.
pub struct Reviewed {
    pub recipe: Recipe,
    /// Its `tests.toml`, for the pack.
    pub tests: String,
    /// The tree of its directory, an input of the work.
    pub tree: String,
    files: Files,
}

/// What a pack takes from a unit besides its programs and tests.
fn packaging(path: &str) -> bool {
    path == "rehearsal.toml" || path.starts_with("scripts/") || path.starts_with("rehearsal/")
}

/// The tracked file that a step names and that its plan does not hold: `own` are the files
/// of the directory in which the steps run.
fn unreviewed<'a>(steps: &[Step], own: &'a Files, plan: &Files) -> Option<(String, &'a str)> {
    steps.iter().find_map(|step| {
        let runs: Vec<_> = match &step.run {
            Run::One(run) => vec![run],
            Run::PerPlatform(runs) => runs.values().collect(),
        };
        let words = runs.into_iter().flat_map(|run| {
            run.split(|c: char| !(c.is_ascii_alphanumeric() || "_-./+@%".contains(c)))
        });
        words.into_iter().find_map(|word| {
            let mut parts = Vec::new();
            for part in step.cwd.split('/').chain(word.split('/')) {
                match part {
                    "" | "." => {}
                    ".." => {
                        parts.pop();
                    }
                    part => parts.push(part),
                }
            }
            let (path, _) = own.get_key_value(&parts.join("/"))?;
            (!plan.contains_key(path)).then(|| (step.name.clone(), path.as_str()))
        })
    })
}

impl Lane {
    fn commit_files(&self, src: &str, rev: &str, dir: &str) -> Result<Files> {
        let args = ["--literal-pathspecs", "ls-tree", "-r", "-z", rev, "--", dir];
        let list = self.git(src, &args)?;
        let entries = list.split_terminator('\0').map(|entry| {
            let (info, path) = entry.split_once('\t').context("invalid Git entry")?;
            let rel = path.strip_prefix(dir).and_then(|p| p.strip_prefix('/'));
            let mut info = info.split(' ');
            let mode = info.next().context("invalid Git entry")?;
            let object = info.nth(1).context("invalid Git entry")?;
            Ok((
                rel.context("not a directory")?.to_owned(),
                (mode.to_owned(), object.to_owned()),
            ))
        });
        entries.collect()
    }

    /// A file as it is: [`Lane::git`] cuts the end of a text.
    pub(super) fn blob(&self, src: &str, object: &str) -> Result<String> {
        let out = self.exec.git(src, &["cat-file", "blob", object]);
        let out = out.map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ensure!(out.ok, "cannot read {object}");
        Ok(out.stdout)
    }

    /// Return whether the checks depend on a proved train. A Ready build
    /// always has a single target, even if its head claims a batch.
    pub(super) fn check_target(
        &self,
        ws: &Workspace,
        (unit, purpose): (&str, &str),
        main: &str,
        tree: &str,
        judge: &super::checks::Judge,
        tip: Option<(&str, Option<u64>)>,
    ) -> Result<bool> {
        let base = self.branched_at(ws, main)?;
        let target = |from: &str, to: &str| -> Result<String> {
            let request = self.change(&ws.src, from, to)?;
            let (exit, result) = self.checks_change(ws, &judge.path, &request)?;
            primary(exit, &result).map_err(|WrongTarget(why)| {
                WrongTarget(format!("{why} (by {})", judge.name)).into()
            })
        };
        let train = match tip {
            Some((head, pr)) => self.train_targets(&ws.src, &base, head, pr, target)?,
            None => None,
        };
        let is_train = train.is_some();
        let targets = match train {
            Some(targets) => targets,
            None => BTreeSet::from([target(&base, tree)?]),
        };
        if targets.contains(unit) {
            return Ok(is_train);
        }
        let member = purpose == "gate"
            && targets.contains(KIT)
            && unit != REPOSITORY
            && !unit::is_area(unit)
            && self.on_main(&ws.src, unit, main)?;
        if !member {
            let of = targets.into_iter().collect::<Vec<_>>().join(", ");
            return Err(WrongTarget(format!("the change is one of {of}, not of {unit}")).into());
        }
        Ok(is_train)
    }

    /// The change between two trees as `cmd.checks.change.v1` takes it. Git names every
    /// changed path, a renamed one twice. The rule reads no text, so each text here only
    /// says which side has the file and that the two differ.
    pub(super) fn change(&self, src: &str, base: &str, tree: &str) -> Result<Value> {
        let list = self.git(
            src,
            &[
                "--no-replace-objects",
                "diff-tree",
                "-r",
                "-z",
                "--name-status",
                "--no-renames",
                "--ignore-submodules=none",
                base,
                tree,
            ],
        )?;
        let (mut before, mut after) = (json!({}), json!({}));
        let mut fields = list.split_terminator('\0');
        while let Some(status) = fields.next() {
            let path = fields.next().context("invalid Git diff")?;
            ensure!(
                !path.contains(char::REPLACEMENT_CHARACTER),
                "a changed path is not UTF-8"
            );
            ensure!(matches!(status, "A" | "D" | "M" | "T"), "invalid Git diff");
            if status != "A" {
                before[path] = "before".into();
            }
            if status != "D" {
                after[path] = "after".into();
            }
        }
        Ok(json!({"base":before,"tree":after}))
    }

    fn on_main(&self, src: &str, unit: &str, main: &str) -> Result<bool> {
        let dir = unit::dir(unit);
        let args = ["--literal-pathspecs", "ls-tree", main, "--", &dir];
        Ok(!self.git(src, &args)?.is_empty())
    }

    /// Whether `unit` needs a reviewed plan. A unit whose recipe is missing on main is
    /// there all the same, and is no first unit.
    pub(super) fn planned_by_main(
        &self,
        src: &str,
        repo: &str,
        unit: &str,
        main: &str,
    ) -> Result<bool> {
        ensure!(crate::recipe::name_ok(unit), "bad unit");
        Ok(unit::is_area(unit)
            || repo == unit::HOME && unit != REPOSITORY && !self.on_main(src, unit, main)?)
    }

    /// The plan that `main` holds for `unit`, once it is one that proves the whole unit.
    /// `for_host`: require the plan to cover this builder's platform and CPU.
    pub(super) fn reviewed(
        &self,
        src: &str,
        repo: &str,
        unit: &str,
        main: &str,
        for_host: bool,
    ) -> Result<Reviewed> {
        let dir = unit::plan(repo, unit);
        let files = self.commit_files(src, main, &dir)?;
        ensure!(
            !files.is_empty(),
            "main has no recipe of {unit} and no reviewed plan in {dir}"
        );
        let read = |name: &str| -> Result<(String, Recipe)> {
            let (_, object) = files
                .get(name)
                .with_context(|| format!("no {dir}/{name}"))?;
            let text = self.blob(src, object)?;
            let recipe = Recipe::parse(&text)
                .map_err(crate::recipe::RecipeError::told)
                .with_context(|| format!("{dir}/{name}"))?;
            ensure!(
                recipe.repo == repo && recipe.unit.as_deref() == Some(unit),
                "{dir}/{name} names another unit or repository"
            );
            // No step of it may be left out of a proof.
            ensure!(
                recipe.left_out.is_empty()
                    && recipe.release.is_none()
                    && recipe
                        .steps
                        .iter()
                        .all(|s| s.on.is_none() && s.paths.is_none()),
                "{dir}/{name} leaves out a step"
            );
            Ok((text, recipe))
        };
        ensure!(
            files.values().all(|(mode, _)| mode.starts_with("100")),
            "{dir} holds a link or a submodule"
        );
        if unit::is_area(unit) {
            ensure!(files.len() == 2, "{dir} holds more than its two recipes");
        } else {
            let (_, object) = files
                .get("unit.toml")
                .with_context(|| format!("no {dir}/unit.toml"))?;
            let manifest = self.blob(src, object)?;
            let manifest: Value = toml::from_str(&manifest)?;
            ensure!(
                manifest["name"] == unit,
                "{dir}/unit.toml names another unit"
            );
            let listed = manifest["platforms"].as_array();
            if for_host {
                ensure!(
                    listed.is_some_and(|all| all.iter().any(|p| *p == self.platform())),
                    "{dir}/unit.toml does not list {}",
                    self.platform()
                );
            } else {
                let any = listed.is_some_and(|all| !all.is_empty());
                let strings = listed.is_some_and(|all| all.iter().all(Value::is_string));
                ensure!(any && strings, "{dir}/unit.toml lists no platforms");
            }
        }
        let (_, recipe) = read("recipe.toml")?;
        let (tests, release) = read("tests.toml")?;
        if for_host {
            for (name, recipe) in [("recipe.toml", &recipe), ("tests.toml", &release)] {
                let platform = self.exec.platform();
                ensure!(
                    recipe
                        .steps
                        .iter()
                        .any(|s| s.applies(platform) && s.on_arch(Some(&self.arch))),
                    "{dir}/{name} has no step for {}",
                    self.platform()
                );
            }
        }
        Ok(Reviewed {
            recipe,
            tests,
            tree: self.git(src, &["rev-parse", &format!("{main}:{dir}")])?,
            files,
        })
    }

    /// The candidate takes nothing of its own into what its plan decides: a first unit has
    /// each file of the plan as it was reviewed, and no step names another file.
    pub(super) fn follows(&self, src: &str, unit: &str, plan: &Reviewed) -> Result<()> {
        let package = unit::package(unit);
        let own = self.commit_files(src, "HEAD", &unit::dir(package))?;
        if !unit::is_area(unit) {
            for (path, file) in &plan.files {
                ensure!(
                    own.get(path) == Some(file),
                    "units/{unit}/{path} is not the reviewed one"
                );
            }
            if let Some(path) = own
                .keys()
                .find(|path| packaging(path) && !plan.files.contains_key(*path))
            {
                anyhow::bail!("units/{unit}/{path} is not in its reviewed plan");
            }
        }
        let tests = Recipe::parse(&plan.tests)?;
        for steps in [&plan.recipe.steps, &tests.steps] {
            if let Some((step, path)) = unreviewed(steps, &own, &plan.files) {
                anyhow::bail!("step {step} names {path}, which is not in its reviewed plan");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
