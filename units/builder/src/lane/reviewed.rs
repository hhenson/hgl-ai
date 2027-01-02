//! What a gate or Ready build of hgl-ai is for, and by which plan (hgl-ai#2688). The
//! target follows from the change itself, before any recipe is read. A unit on main has
//! the recipe there. The kit, the contracts and a unit that main does not have yet get
//! the plan that main holds for them in `units/builder/plans/` (docs/recipes.md).
use super::{Lane, Told, checks::Judge};
use crate::{
    Recipe,
    driver::known::{FOUND, no_verdict},
    exec::{Cancel, Lines, Workspace},
    recipe::{Run, Step},
    unit::{self, CONTRACTS, KIT, REPOSITORY},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    iter::Peekable,
};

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

mod shared;
mod train;
pub(super) use shared::Shared;
use shared::Targets;

/// The targets of a change, and which of them are shared libraries under `libs/`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChangeTargets {
    units: BTreeSet<String>,
    libs: BTreeSet<String>,
}

/// The targets of a change, from the exit and the result of `checks change`.
fn targets_of(exit: Option<i32>, result: &Value) -> Result<ChangeTargets, WrongTarget> {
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
    let ok_name =
        |name: &str| crate::recipe::unit_ok(name) && name != REPOSITORY && !unit::is_area(name);
    let unit_named = |area: &str| {
        let unit = area.strip_prefix("units/")?;
        ok_name(unit).then(|| unit.to_owned())
    };
    let lib_named = |area: &str| {
        let lib = area.strip_prefix("libs/")?;
        ok_name(lib).then(|| lib.to_owned())
    };
    let all: Vec<_> = areas.iter().copied().collect();
    let all = all.join(", ");
    // Only the one row of units/checks/one-area.tsv gives `other` a second area.
    if areas.remove("other") {
        demand!(
            areas.is_empty() || areas.iter().eq([&CONTRACTS]),
            "no target for a change of {all}"
        );
        return Ok(ChangeTargets {
            units: BTreeSet::from([REPOSITORY.into()]),
            libs: BTreeSet::new(),
        });
    }
    // The kit's dependencies, with the locks of the units or libraries that have them.
    if areas.remove(KIT) {
        demand!(
            areas
                .iter()
                .all(|area| unit_named(area).is_some() || lib_named(area).is_some()),
            "no target for a change of {all}"
        );
        return Ok(ChangeTargets {
            units: BTreeSet::from([KIT.into()]),
            libs: BTreeSet::new(),
        });
    }
    if areas.len() == 1 && areas.contains(CONTRACTS) {
        return Ok(ChangeTargets {
            units: BTreeSet::from([CONTRACTS.into()]),
            libs: BTreeSet::new(),
        });
    }
    let mut unit_targets = BTreeSet::new();
    let mut lib_targets = BTreeSet::new();
    for area in areas {
        if let Some(u) = unit_named(area) {
            unit_targets.insert(u);
        } else if let Some(l) = lib_named(area) {
            lib_targets.insert(l);
        } else {
            return Err(WrongTarget(format!("no target for a change of {all}")));
        }
    }
    demand!(
        unit_targets.len() <= 1
            && unit_targets.is_disjoint(&lib_targets)
            && (!unit_targets.is_empty() || !lib_targets.is_empty()),
        "no target for a change of {all}"
    );
    let mut units = unit_targets;
    units.extend(lib_targets.iter().cloned());
    Ok(ChangeTargets {
        units,
        libs: lib_targets,
    })
}

#[cfg(test)]
fn primary(exit: Option<i32>, result: &Value) -> Result<String, WrongTarget> {
    let found = targets_of(exit, result)?;
    demand!(found.units.len() == 1, "multiple targets");
    Ok(found.units.into_iter().next().unwrap())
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
    /// The directory of the target (`units/<name>`, `libs/<name>`, `kit`, or `contracts`).
    pub(crate) dir: String,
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
        let mut paths = runs
            .into_iter()
            .flat_map(|run| hgl_ai_kit::command_path::candidates(&step.cwd, run));
        paths.find_map(|name| {
            let (path, _) = own.get_key_value(&name)?;
            (!plan.contains_key(path)).then(|| (step.name.clone(), path.as_str()))
        })
    })
}

/// Whether `path` is `libs/<name>/lib.toml`.
fn is_lib_manifest(path: &str) -> bool {
    path.strip_prefix("libs/")
        .and_then(|rest| rest.strip_suffix("/lib.toml"))
        .is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

/// Populate real blob contents for `libs/<name>/lib.toml` entries so `checks change`
/// can validate user-list edits against `base` and `tree`. Keep `"before"`/`"after"`
/// placeholders when either side is not a readable blob (e.g. a gitlink) or both sides
/// have identical text (e.g. a mode-only change), so `checks change` keeps the path in
/// `areas` and refuses invalid changes cleanly.
fn apply_lib_manifests(
    base: &str,
    tree: &str,
    change: &mut Value,
    mut read_blob: impl FnMut(&str, &str) -> Result<Option<String>>,
) -> Result<()> {
    let mut paths = BTreeSet::new();
    for side in ["base", "tree"] {
        for (path, _) in change[side].as_object().into_iter().flatten() {
            if is_lib_manifest(path) {
                paths.insert(path.clone());
            }
        }
    }
    for path in paths {
        let in_base = change["base"].get(&path).is_some();
        let in_tree = change["tree"].get(&path).is_some();
        match (in_base, in_tree) {
            (true, true) => {
                let before = read_blob(base, &path)?;
                let after = read_blob(tree, &path)?;
                if let (Some(b), Some(t)) = (before, after)
                    && b != t
                {
                    change["base"][&path] = b.into();
                    change["tree"][&path] = t.into();
                }
            }
            (true, false) => {
                if let Some(b) = read_blob(base, &path)? {
                    change["base"][&path] = b.into();
                }
            }
            (false, true) => {
                if let Some(t) = read_blob(tree, &path)? {
                    change["tree"][&path] = t.into();
                }
            }
            (false, false) => {}
        }
    }
    Ok(())
}

const DIFF: [&str; 7] = [
    "--no-replace-objects",
    "diff-tree",
    "-r",
    "-z",
    "--name-status",
    "--no-renames",
    "--ignore-submodules=none",
];

/// One change of a Git diff, up to the next commit or the end.
fn sides<'a>(fields: &mut Peekable<impl Iterator<Item = &'a str>>) -> Result<Value> {
    let (mut before, mut after) = (json!({}), json!({}));
    while let Some(status) = fields.next_if(|field| crate::check_head(field).is_err()) {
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

    /// The raw bytes of a Git blob: [`Lane::git`] cuts the end of a text and decodes UTF-8.
    pub(super) fn blob_bytes(&self, src: &str, object: &str) -> Result<Vec<u8>> {
        let out = self.exec.git_bytes(src, &["cat-file", "blob", object]);
        let out = out.map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ensure!(out.ok, "cannot read {object}");
        Ok(out.stdout)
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
        (repo, unit, purpose): (&str, &str, &str),
        (main, tree): (&str, &str),
        judge: &Judge,
        tip: Option<(&str, Option<u64>)>,
        (cancel, told): (&Cancel, Told<'_>),
    ) -> Result<bool> {
        let base = self.branched_at(ws, main)?;
        let alone = || -> Result<Targets> {
            told("prepare: target of the change");
            let change = self.change(&ws.src, &base, tree)?;
            let mut units = BTreeSet::new();
            let mut libs = BTreeSet::new();
            for found in self.targets(ws, judge, &[change])? {
                units.extend(found.units);
                libs.extend(found.libs);
            }
            Ok(Targets {
                units,
                libs,
                train: false,
            })
        };
        let Targets {
            units: targets,
            libs,
            train: is_train,
        } = match tip {
            // The tree is that of the tip, so each build of it has these targets.
            Some((tip, pr)) => {
                let question = shared::Question {
                    base: base.clone(),
                    tip: tip.to_owned(),
                    pr,
                    judge: judge.identity.to_string(),
                };
                let waits = || told("prepare: waits for the group's check");
                self.gate_targets.get(&question, cancel, waits, || {
                    let train = self.train_targets(ws, repo, (&base, tip, pr), judge, told)?;
                    train.map_or_else(&alone, |(units, libs)| {
                        Ok(Targets {
                            units,
                            libs,
                            train: true,
                        })
                    })
                })?
            }
            None => alone()?,
        };
        if targets.contains(unit) {
            return Ok(is_train);
        }
        let member = purpose == "gate"
            && unit != REPOSITORY
            && !unit::is_area(unit)
            && (targets.contains(KIT) || self.is_library_user(&ws.src, main, tree, &libs, unit)?)
            && self.on_main(&ws.src, unit, main)?;
        if !member {
            let of = targets.into_iter().collect::<Vec<_>>().join(", ");
            return Err(WrongTarget(format!("the change is one of {of}, not of {unit}")).into());
        }
        Ok(is_train)
    }

    /// Whether `unit` is a direct or transitive user of any library in `libs`,
    /// reading `libs/<name>/lib.toml` at `main` and `tree`.
    fn is_library_user(
        &self,
        src: &str,
        main: &str,
        tree: &str,
        libs: &BTreeSet<String>,
        unit: &str,
    ) -> Result<bool> {
        if libs.is_empty() {
            return Ok(false);
        }
        let mut pending: Vec<String> = libs.iter().cloned().collect();
        let mut seen = BTreeSet::new();
        while let Some(lib) = pending.pop() {
            if !seen.insert(lib.clone()) {
                continue;
            }
            for rev in [main, tree] {
                let spec = format!("{rev}:libs/{lib}/lib.toml");
                let out = self
                    .exec
                    .git(src, &["cat-file", "blob", &spec])
                    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
                if !out.ok {
                    continue;
                }
                let Ok(manifest) = toml::from_str::<Value>(&out.stdout) else {
                    continue;
                };
                for user in manifest["users"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if user == unit {
                        return Ok(true);
                    }
                    if crate::recipe::unit_ok(user) && !seen.contains(user) {
                        pending.push(user.to_owned());
                    }
                }
            }
        }
        Ok(false)
    }

    /// The targets of each change, by the program that judges this build.
    fn targets(
        &self,
        ws: &Workspace,
        judge: &Judge,
        changes: &[Value],
    ) -> Result<Vec<ChangeTargets>> {
        // A member's own change is mostly the one that its merge makes.
        let mut requests: Vec<&Value> = Vec::new();
        let mut of = Vec::new();
        for change in changes {
            let at = requests.iter().position(|r| *r == change);
            of.push(at.unwrap_or(requests.len()));
            if at.is_none() {
                requests.push(change);
            }
        }
        let answers = self.checks_changes(ws, &judge.path, &requests)?;
        // No target all the same. It is asked for again, and the change is not blamed.
        if let Some(newest) = &judge.outdated
            && let Some((_, result)) = answers.iter().find(|(exit, _)| *exit == Some(FOUND))
        {
            let found = result["findings"][0]["message"].as_str();
            let found = found.unwrap_or("no reason given");
            anyhow::bail!("{}: {found}", no_verdict(&judge.name, newest));
        }
        let units = answers.iter().map(|(exit, result)| {
            targets_of(*exit, result)
                .map_err(|WrongTarget(why)| WrongTarget(format!("{why} (by {})", judge.name)))
        });
        let units = units.collect::<Result<Vec<_>, _>>()?;
        Ok(of.into_iter().map(|at| units[at].clone()).collect())
    }

    /// Read a blob tolerantly: `Ok(None)` when the path is not a readable blob (e.g. a
    /// gitlink/submodule), propagating host/transport errors.
    fn try_blob(&self, src: &str, object: &str) -> Result<Option<String>> {
        let out = self
            .exec
            .git(src, &["cat-file", "blob", object])
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        Ok(out.ok.then_some(out.stdout))
    }

    fn fill_lib_manifests(
        &self,
        src: &str,
        base: &str,
        tree: &str,
        change: &mut Value,
    ) -> Result<()> {
        apply_lib_manifests(base, tree, change, |rev, path| {
            self.try_blob(src, &format!("{rev}:{path}"))
        })
    }

    /// The change between two trees as `cmd.checks.change.v1` takes it. Git names every
    /// changed path, a renamed one twice. For `libs/*/lib.toml`, include the real text so
    /// user-list edits can be checked; other paths only say which side has the file.
    pub(super) fn change(&self, src: &str, base: &str, tree: &str) -> Result<Value> {
        let list = self.git(src, &[&DIFF[..], &[base, tree]].concat())?;
        let mut fields = list.split_terminator('\0').peekable();
        let mut change = sides(&mut fields)?;
        ensure!(fields.next().is_none(), "invalid Git diff");
        self.fill_lib_manifests(src, base, tree, &mut change)?;
        Ok(change)
    }

    /// [`Self::change`] for each commit from the other one beside it, in one command.
    fn changes(&self, src: &str, commits: &[[&String; 2]]) -> Result<Vec<Value>> {
        // Git compares the first commit with the second as if that was its parent.
        let lines: Vec<_> = commits
            .iter()
            .map(|[to, from]| format!("{to} {from}"))
            .collect();
        let args = [&DIFF[..], &["--stdin", "--always"]].concat();
        let list = self.git_lines(src, &args, Lines::Read(&lines.join("\n")))?;
        let mut fields = list.split_terminator('\0').peekable();
        let mut changes = Vec::new();
        for [to, from] in commits {
            ensure!(fields.next() == Some(to), "invalid Git diff");
            let mut change = sides(&mut fields)?;
            self.fill_lib_manifests(src, from, to, &mut change)?;
            changes.push(change);
        }
        ensure!(fields.next().is_none(), "invalid Git diff");
        Ok(changes)
    }

    fn git_lines(&self, src: &str, args: &[&str], lines: Lines<'_>) -> Result<String> {
        let out = self
            .exec
            .git_input(src, args, lines)
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ensure!(out.ok, "cannot verify checkout ({})", args[1]);
        Ok(out.stdout)
    }

    /// The directory of `unit` at `rev` (`units/<unit>`, `libs/<unit>`, `kit`, `contracts`,
    /// or `.`), or `None` if neither `units/<unit>` nor `libs/<unit>` exists there.
    pub(crate) fn dir_at(&self, src: &str, rev: &str, unit: &str) -> Result<Option<String>> {
        if unit == REPOSITORY || unit::is_area(unit) {
            return Ok(Some(unit::dir(unit)));
        }
        let unit_dir = unit::dir(unit);
        let lib_dir = unit::lib_dir(unit);
        let args = [
            "--literal-pathspecs",
            "ls-tree",
            rev,
            "--",
            &unit_dir,
            &lib_dir,
        ];
        unit::from_ls_tree(unit, &self.git(src, &args)?)
    }

    fn on_main(&self, src: &str, unit: &str, main: &str) -> Result<bool> {
        Ok(self.dir_at(src, main, unit)?.is_some())
    }

    /// Whether `unit` needs a reviewed plan, given whether `main` already has its directory.
    pub(super) fn planned_by_main_with(
        &self,
        repo: &str,
        unit: &str,
        on_main: bool,
    ) -> Result<bool> {
        ensure!(crate::recipe::name_ok(unit), "bad unit");
        Ok(unit::is_area(unit) || self.cfg.is_judge(repo) && unit != REPOSITORY && !on_main)
    }

    /// Whether `unit` needs a reviewed plan. A unit whose recipe is missing on main is
    /// there all the same, and is no first unit.
    #[cfg(test)]
    pub(crate) fn planned_by_main(
        &self,
        src: &str,
        repo: &str,
        unit: &str,
        main: &str,
    ) -> Result<bool> {
        self.planned_by_main_with(repo, unit, self.on_main(src, unit, main)?)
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
            let recipe = if name == "tests.toml" {
                Recipe::test_plan(&text)
            } else {
                Recipe::parse(&text)
            }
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
        let target_dir = if unit::is_area(unit) {
            ensure!(files.len() == 2, "{dir} holds more than its two recipes");
            unit::dir(unit)
        } else {
            ensure!(
                !(files.contains_key("unit.toml") && files.contains_key("lib.toml")),
                "{dir} holds both unit.toml and lib.toml"
            );
            let (manifest_file, target_dir, (_, object)) =
                if let Some(entry) = files.get("unit.toml") {
                    ("unit.toml", unit::dir(unit), entry)
                } else if let Some(entry) = files.get("lib.toml") {
                    ("lib.toml", unit::lib_dir(unit), entry)
                } else {
                    anyhow::bail!("no {dir}/unit.toml");
                };
            let manifest = self.blob(src, object)?;
            let manifest: Value = toml::from_str(&manifest)?;
            ensure!(
                manifest["name"] == unit,
                "{dir}/{manifest_file} names another unit"
            );
            let listed = manifest["platforms"].as_array();
            if for_host {
                ensure!(
                    listed.is_some_and(|all| all.iter().any(|p| *p == self.platform())),
                    "{dir}/{manifest_file} does not list {}",
                    self.platform()
                );
            } else {
                let any = listed.is_some_and(|all| !all.is_empty());
                let strings = listed.is_some_and(|all| all.iter().all(Value::is_string));
                ensure!(any && strings, "{dir}/{manifest_file} lists no platforms");
            }
            if manifest_file == "lib.toml" {
                let users = manifest["users"].as_array();
                ensure!(
                    users.is_some_and(|all| all.iter().all(Value::is_string)),
                    "{dir}/{manifest_file} has no users list"
                );
            }
            target_dir
        };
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
            dir: target_dir,
            files,
        })
    }

    /// The candidate takes nothing of its own into what its plan decides: a first unit or
    /// library has each file of the plan as it was reviewed, and no step names another file.
    pub(super) fn follows(&self, src: &str, unit: &str, plan: &Reviewed) -> Result<()> {
        let dir = unit::package_dir(unit, &plan.dir);
        let own = self.commit_files(src, "HEAD", &dir)?;
        if !unit::is_area(unit) {
            for (path, file) in &plan.files {
                ensure!(
                    own.get(path) == Some(file),
                    "{dir}/{path} is not the reviewed one"
                );
            }
            if let Some(path) = own
                .keys()
                .find(|path| packaging(path) && !plan.files.contains_key(*path))
            {
                anyhow::bail!("{dir}/{path} is not in its reviewed plan");
            }
        }
        let tests = Recipe::test_plan(&plan.tests)?;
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
