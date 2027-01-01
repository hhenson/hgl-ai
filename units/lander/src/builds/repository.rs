//! The unit `repository` (hgl-ai#3548). Its builder can leave out a step of
//! either recipe file, by its `on` or its `paths`, and names what the tester
//! runs. The lander checks that the records agree. It does not plan again.
use super::{BUILD, Want, string};
use crate::standing::Unmet;
use crate::{evidence::carry, git::GitWorkspace, landing::Staged, plan::REPOSITORY};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeSet;

/// What the lander itself reads of a change: the staged merge against its main.
#[derive(Debug)]
pub struct Change {
    /// A train needs the comparison base of the actual work, even when the
    /// builder reports no path skips. The analyser itself reads that base.
    train_tag: Option<String>,
    /// It touches `recipe.toml` or `tests.toml`.
    recipes: bool,
    /// The branch of a member touches a path that the builder's comparison does not show.
    /// It could leave out a step for that path, so the request has to be for all of them.
    /// Not set for a unit train, whose requests and evidence are always for all steps.
    hidden: bool,
    /// The recipe can select the nightly trigger for a release cut.
    has_release: bool,
    /// The steps that `[release]` asks for, where the change is a release cut.
    release: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Tests {
    release: Option<Release>,
    #[serde(default)]
    step: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    name: String,
}

#[derive(Deserialize)]
struct Release {
    paths: Vec<String>,
    steps: Vec<String>,
}

/// As the builder reads it (units/builder/src/recipe.rs `generated_path_ok`). A
/// pattern would cover nothing here, and the cut would pass as another change.
fn plain(path: &str) -> bool {
    !path.contains(['\\', ':', '[', ']', '*', '?', '{', '}', '!'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|p| !matches!(p, "" | "." | ".."))
}

fn covers(listed: &str, path: &str) -> bool {
    path.strip_prefix(listed)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

impl Tests {
    fn parse(text: &str) -> Result<Self> {
        toml::from_str(text).map_err(|_| anyhow::anyhow!("tests.toml of the merge cannot be read"))
    }
}

impl Release {
    fn cut(&self, paths: &BTreeSet<String>) -> bool {
        paths
            .iter()
            .any(|path| self.paths.iter().any(|p| covers(p, path)))
    }
}

pub(crate) fn changes_recipe(paths: &BTreeSet<String>) -> bool {
    paths.contains("recipe.toml") || paths.contains("tests.toml")
}

impl Change {
    /// A unit train asks for full path coverage, even if changes cancel
    /// out at the tip. The builder still chooses just one trigger there.
    pub(crate) fn unit_train(
        tests: &str,
        earlier: &[crate::tier::MemberPaths],
        next: &crate::tier::MemberPaths,
        compared: &BTreeSet<String>,
    ) -> Result<Self> {
        let sides = || {
            let members = earlier.iter().chain([next]);
            members.flat_map(|m| [&m.branch, &m.merged])
        };
        // The builder selects one trigger for both recipes at the tip.
        // A nightly plan can skip PR-only steps even with every path
        // visible. A recipe edit can change those steps or their selectors.
        let recipes = sides().any(changes_recipe);
        if !earlier.is_empty() && recipes {
            return Err(crate::standing::on(5, "a recipe change needs its own gate"));
        }
        let tests = Tests::parse(tests)?;
        let cut = |paths| tests.release.as_ref().is_some_and(|r| r.cut(paths));
        let nightly = cut(compared);
        if sides().any(|paths| cut(paths) != nightly) {
            return Err(crate::standing::on(
                5,
                "release and pull-request triggers need separate gates",
            ));
        }
        let mut change = Self::from_tests(tests, compared)?;
        // Forge reads the branch too.
        change.recipes |= recipes;
        Ok(change)
    }

    /// A single comparison can cover a union only while every path that a
    /// merge changes remains visible. Park the member that would hide one
    /// from the builder. A path of the branch that its merge leaves as it
    /// was needs no place there: main or an earlier member already holds the
    /// edit. The gate then runs every step, so none for that path is missing.
    pub(crate) fn union(
        tests: &str,
        earlier: &[crate::tier::MemberPaths],
        next: &crate::tier::MemberPaths,
        compared: &BTreeSet<String>,
    ) -> Result<Self> {
        // Forge refuses such a member at the push.
        if next.merged.is_empty() {
            return Err(crate::standing::on(
                5,
                "its merge changes nothing: all its edits are already there",
            ));
        }
        let mut merged = earlier.iter().chain([next]).flat_map(|m| &m.merged);
        if let Some(path) = merged.find(|path| !compared.contains(*path)) {
            return Err(crate::standing::on(
                5,
                format!("the train's comparison with published main omits {path}"),
            ));
        }
        let mut change = Self::unit_train(tests, earlier, next, compared)?;
        let mut members = earlier.iter().chain([next]);
        change.hidden = !members.all(|m| m.branch.is_subset(compared));
        Ok(change)
    }

    pub(crate) fn hides_path(&self) -> bool {
        self.hidden
    }

    pub(crate) fn is_train(&self) -> bool {
        self.train_tag.is_some()
    }

    /// Bind retries to the same ordered members and visits.
    pub(crate) fn for_train(mut self, tag: String) -> Self {
        self.train_tag = Some(tag);
        self
    }

    pub async fn read(ws: &GitWorkspace, staged: &Staged) -> Result<Self> {
        let tests = format!("{}:tests.toml", staged.merge);
        let tests = ws.texts(&[tests]).await?.pop().flatten();
        let tests = tests.context("missing tests.toml in the merge")?;
        let paths = match carry::files(ws, &staged.main, &staged.merge, false).await {
            Ok(paths) => paths,
            Err(e) if e.is::<Unmet>() => return Err(e),
            Err(e) => return Err(e.context("the merge cannot be compared")),
        };
        Self::of(&tests, &paths)
    }

    pub(crate) fn nightly(&self) -> bool {
        self.release.is_some()
    }

    pub(crate) fn of(tests: &str, paths: &BTreeSet<String>) -> Result<Self> {
        Self::from_tests(Tests::parse(tests)?, paths)
    }

    fn from_tests(tests: Tests, paths: &BTreeSet<String>) -> Result<Self> {
        let has_release = tests.release.is_some();
        let mut release = None;
        if let Some(rule) = tests.release {
            ensure!(
                !rule.paths.is_empty()
                    && rule.paths.iter().all(|p| plain(p))
                    && !rule.steps.is_empty()
                    && rule
                        .steps
                        .iter()
                        .all(|s| tests.step.iter().any(|t| t.name == *s)),
                "[release] of tests.toml in the merge cannot be read"
            );
            release = rule.cut(paths).then_some(rule.steps);
        }
        Ok(Self {
            train_tag: None,
            recipes: changes_recipe(paths),
            hidden: false,
            has_release,
            release,
        })
    }
}

/// Whether the builder may have left out steps of this work.
pub(super) fn planned(d: &Value) -> bool {
    d["unit"] == REPOSITORY && matches!(string(&d["purpose"]), "gate" | "ready")
}

fn rows<'a>(d: &'a Value, key: &str) -> &'a [Value] {
    d[key].as_array().map_or(&[], Vec::as_slice)
}

fn test_plan(build: &Value) -> Option<&[Value]> {
    let plan = build["test_plan"].as_array().filter(|_| planned(build));
    plan.map(Vec::as_slice)
}

/// One row of a planned build or run. `plan_agrees` holds a run to its plan.
pub(super) fn step(kind: &str, r: &Value) -> bool {
    let (selection, trigger) = (&r["selection"], &r["trigger_skip"]);
    if r.get("changed_paths").is_some() {
        return false;
    }
    match string(&r["status"]) {
        // Of a build it is why the paths chose the step: `matched`, `required`.
        "pass" => {
            trigger.is_null()
                && (selection.is_null()
                    || selection == "full"
                    || kind == BUILD && selection != "unrelated")
        }
        "skipped" if r["reason"].is_null() => {
            (selection == "unrelated" && trigger.is_null())
                || (selection.is_null() && trigger.is_string())
        }
        "skipped" => {
            kind == BUILD
                && selection.is_null()
                && trigger.is_null()
                && r["reason"] == "left out by the landed recipe"
        }
        _ => false,
    }
}

/// Work with no step that passed: a plan has left out each one.
pub(super) fn may_be_empty(kind: &str, d: &Value) -> bool {
    !rows(d, "steps").is_empty() && (kind != BUILD || test_plan(d).is_some())
}

/// The tester's record can hold the plan that it was given.
pub(super) fn same_plan(run: &Value, build: &Value) -> Result<()> {
    ensure!(
        run["test_plan"].is_null() || run["test_plan"] == build["test_plan"],
        "the tests had the plan of another build"
    );
    Ok(())
}

/// The run did what its build names, and without a plan every step.
pub(super) fn plan_agrees(run: &Value, build: &Value) -> Result<()> {
    same_plan(run, build)?;
    let plan = test_plan(build);
    let by_path = plan.is_some_and(|p| p.iter().any(|row| !row["selection"].is_null()));
    ensure!(
        run["full"] == !by_path,
        "`full` of the tests differs from their plan"
    );
    let ran = rows(run, "steps");
    let same = |row: &Value| {
        let runs = row["selection"].is_null() && row["trigger_skip"].is_null();
        ran.iter().any(|r| {
            ["name", "selection", "trigger_skip", "left_for"]
                .iter()
                .all(|k| r[k] == row[k])
                && r["status"] == if runs { "pass" } else { "skipped" }
        })
    };
    ensure!(
        match plan {
            // No name is twice in the plan (`check`), so this is one for one.
            Some(plan) => plan.len() == ran.len() && plan.iter().all(same),
            None => ran.iter().all(|r| r["status"] == "pass"),
        },
        "the tests differ from their plan"
    );
    Ok(())
}

pub(super) fn left_out_by_path(build: &Value) -> bool {
    ["steps", "test_plan"]
        .iter()
        .flat_map(|key| rows(build, key))
        .any(|row| row["selection"] == "unrelated")
}

/// `builds`: the statement's record, then all work behind it and its tests.
pub(super) fn check(want: &Want<'_>, builds: &[&Value], run: &Value) -> Result<()> {
    if want.unit != REPOSITORY {
        return Ok(());
    }
    let change = want.change.context("the change was not compared")?;
    if let Some(tag) = &change.train_tag {
        let record = builds.first().context("missing train build")?;
        let id = string(&record["asked"]["request"]["env"]["id"]);
        ensure!(
            id.starts_with(&format!("gate-{tag}-")),
            "gate request of another train"
        );
    }
    for build in builds {
        if change.train_tag.is_some() {
            ensure!(
                build["tree"] == want.tree
                    && build["compared"] == want.target.main
                    && (build["purpose"] == "ready" || build["base_sha"] == want.target.main),
                "the work does not prove the train tree against published main"
            );
        }
        let mut names = BTreeSet::new();
        let mut plan = rows(build, "test_plan").iter();
        ensure!(
            plan.all(|row| names.insert(string(&row["name"]))),
            "a test plan names a step twice"
        );
    }
    if builds.iter().any(|b| left_out_by_path(b)) {
        ensure!(
            !change.recipes,
            "a path left out a step, and the change touches a recipe file"
        );
        ensure!(
            !change.hidden,
            "a path left out a step, and the comparison does not show each path of the change"
        );
        ensure!(
            builds.iter().all(|b| b["compared"] == want.target.main),
            "a path left out a step by a comparison with another commit"
        );
    }
    let Some(steps) = &change.release else {
        if change.has_release {
            // An unproven comparison may have selected nightly. A generic
            // trigger mismatch can then hide a step required for this PR.
            ensure!(
                builds.iter().all(|build| {
                    build["compared"] == want.target.main
                        || !["steps", "test_plan"].iter().any(|key| {
                            rows(build, key)
                                .iter()
                                .any(|row| row["trigger_skip"] == "trigger-mismatch")
                        })
                }),
                "a trigger may have left out a pull-request step without a comparison with staged main"
            );
        }
        return Ok(());
    };
    // By its steps, not by `compared` (v2: crates/gh/src/gate/release.rs).
    let plan = builds.first().and_then(|b| test_plan(b));
    let plan = plan.context("a release cut without a test plan")?;
    let mut here = steps
        .iter()
        .filter(|s| plan.iter().any(|row| row["name"] == **s))
        .peekable();
    ensure!(
        here.peek().is_some(),
        "no step of [release] is in the test plan"
    );
    let passed = |s: &String| {
        rows(run, "steps")
            .iter()
            .any(|r| r["name"] == *s && r["status"] == "pass")
    };
    ensure!(
        here.all(passed),
        "a release cut whose [release] steps did not pass"
    );
    Ok(())
}
