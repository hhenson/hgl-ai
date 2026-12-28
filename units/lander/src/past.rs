//! A gate on an earlier `main` (hgl-ai#4751). It counts on the `main` of now for as long
//! as each path that differs is known to be none of its inputs. What cannot be told
//! apart from an input is taken as one. The same holds of a gate on the staged merge of the
//! asks ahead (hgl-ai#4864, `stack.rs`).
use crate::{
    evidence::carry::files,
    git::{GitWorkspace, full_head},
    landing::Staged,
    plan,
    standing::Unmet,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
};

/// The main of a gate, and the tree of the head's merge with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Base {
    pub main: String,
    pub tree: String,
    /// It is a staged merge that this lander saved for the ask, and no `main`.
    pub staged: bool,
}

impl Base {
    /// How a status names it.
    pub(crate) fn name(&self) -> String {
        let what = if self.staged { "staged merge" } else { "main" };
        format!("{what} {}", &self.main[..12])
    }
}

/// The main that a gate is asked for on. Gates with live admission are saved after dispatch.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AskedOn {
    /// The request of the ask.
    pub request: String,
    pub unit: String,
    pub platform: String,
    pub main: String,
    /// The requests of the asks under it, if `main` is a staged merge of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on: Vec<String>,
    /// True only while a dispatched fresh request timed out without a reply or build
    /// record yet (e.g. still in builder admission). Inactive for ordering until promoted
    /// once a build record appears, preserving its original dispatch position ahead of later
    /// asks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
}

impl AskedOn {
    /// Whether the lander keeps this base on the forge (`landing::ahead_ref`).
    pub(crate) fn is_staged(&self) -> bool {
        !self.on.is_empty()
    }

    pub(crate) fn is_of(&self, request: &str, unit: &str, platform: &str) -> bool {
        (&*self.request, &*self.unit, &*self.platform) == (request, unit, platform)
    }
}

/// The other units whose files the build or the tests of this one read. These are the rows of
/// `units/checks/unit-reads.tsv`, also those that only a test in a checkout reads
/// (hgl-ai#5517). `checks units` refuses a read that has no row there.
fn reads(unit: &str) -> &'static [&'static str] {
    match unit {
        "builder" => &["cap", "checks", "usage"],
        "install" => &[
            "builder",
            "cap",
            "checks",
            "cli",
            "console",
            "coordinator",
            "deploy",
            "forge",
            "lander",
            "notifier",
            "release",
            "roles",
            "rules",
            "seat-agy",
            "seat-claude",
            "seat-codex",
            "state",
            "tester",
            "tree",
            "usage",
        ],
        "tester" => &["builder", "cap"],
        _ => &[],
    }
}

/// Whether a gate of this unit can count on a later main at all. Each path can be an
/// input of a whole repository, and the plans of an area are in a unit.
fn carries(unit: &str) -> bool {
    !plan::is_area(unit) && ![plan::REPOSITORY, plan::RELEASE].contains(&unit)
}

/// Whether this path is of the plan that the builder holds a first unit to. It reads that
/// from main (units/builder/src/lane/reviewed.rs).
fn plans(unit: &str, path: &str) -> bool {
    let below = path.strip_prefix("units/builder/plans/");
    below.is_some_and(|below| below.split('/').nth(1) == Some(unit))
}

/// The unit that judges every other. Its gate runs the changed checks over the whole tree
/// (hgl-ai#5722), so a pass is of that tree alone (hgl-ai#6035).
const CHECKS: &str = "checks";

/// Whether this path is known to be no input of the unit's gate. `units/checks` judges
/// every unit, and each path is an input of its own gate.
fn spares(unit: &str, path: &str) -> bool {
    if unit == CHECKS || plans(unit, path) {
        return false;
    }
    let mut parts = path.splitn(3, '/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("design" | "docs"), Some(_), _) => true,
        (Some("units"), Some(other), Some(_)) => {
            other != unit && other != CHECKS && !reads(unit).contains(&other)
        }
        _ => false,
    }
}

/// Whether a gate of this unit no longer counts once a change of these paths has landed.
/// It is the one test of whether a change depends on another.
pub(crate) fn voided_by(unit: &str, paths: &BTreeSet<String>) -> bool {
    !carries(unit) || !paths.iter().all(|path| spares(unit, path))
}

/// Whether the inputs of a gate of this unit are the same at both commits. Two that cannot
/// be compared differ.
pub(crate) async fn same_inputs(ws: &GitWorkspace, unit: &str, from: &str, to: &str) -> bool {
    if from == to {
        return true;
    }
    match files(ws, from, to, false).await {
        Ok(paths) => !voided_by(unit, &paths),
        Err(_) => false,
    }
}

/// The gates of one change on the earlier `main`s of its staged merge.
pub struct Past<'a> {
    ws: &'a GitWorkspace,
    staged: &'a Staged,
    /// The target that changed.
    unit: &'a str,
    /// The gates of this ask alone.
    asked: &'a [AskedOn],
    known: Mutex<BTreeMap<String, Option<Base>>>,
}

impl<'a> Past<'a> {
    pub fn new(
        ws: &'a GitWorkspace,
        staged: &'a Staged,
        unit: &'a str,
        asked: &'a [AskedOn],
    ) -> Self {
        Self {
            ws,
            staged,
            unit,
            asked,
            known: Default::default(),
        }
    }

    /// The gates of the ask, as they were saved.
    pub(crate) fn own(&self) -> &'a [AskedOn] {
        self.asked
    }

    /// The main that this gate was last asked for on.
    pub(crate) fn asked_on(&self, request: &str, unit: &str, platform: &str) -> Option<&str> {
        let mut rows = self.asked.iter();
        let row = rows.find(|row| !row.pending && row.is_of(request, unit, platform))?;
        Some(&row.main)
    }

    /// This earlier main, or staged merge that the ask was gated on, if a gate on it counts
    /// on the staged main.
    pub(crate) async fn counts(&self, main: &str) -> Result<Option<Base>> {
        let staged = |row: &AskedOn| row.main == main && row.is_staged();
        self.counts_as(main, self.asked.iter().any(staged)).await
    }

    async fn counts_as(&self, main: &str, staged: bool) -> Result<Option<Base>> {
        if !carries(self.unit) || !full_head(main) || main == self.staged.main {
            return Ok(None);
        }
        let known = self.known.lock().expect("mains").get(main).cloned();
        if let Some(known) = known {
            return Ok(known);
        }
        let base = Box::pin(self.compare(main, staged)).await?;
        let mut known = self.known.lock().expect("mains");
        known.insert(main.to_owned(), base.clone());
        Ok(base)
    }

    async fn compare(&self, main: &str, saved: bool) -> Result<Option<Base>> {
        let (ws, staged) = (self.ws, self.staged);
        // Those under a staged merge can land as other merges, so it is no ancestor.
        if !saved && !ws.is_ancestor(main, &staged.main).await? {
            return Ok(None);
        }
        let spared = |paths: &BTreeSet<String>| !voided_by(self.unit, paths);
        // The recipe is read from main, all else from the merge.
        match files(ws, main, &staged.main, false).await {
            Ok(paths) if spared(&paths) => {}
            Ok(_) => return Ok(None),
            Err(e) if e.is::<Unmet>() => return Ok(None),
            Err(e) => return Err(e),
        }
        let Some(tree) = ws.merge_tree(main, &staged.head).await? else {
            return Ok(None);
        };
        match files(ws, &tree, &staged.tree, false).await {
            Ok(paths) if spared(&paths) => {}
            Ok(_) => return Ok(None),
            Err(e) if e.is::<Unmet>() => return Ok(None),
            Err(e) => return Err(e),
        }
        Ok(Some(Base {
            main: main.to_owned(),
            tree,
            staged: saved,
        }))
    }

    /// [Self::counts], for a pass that was found so before.
    pub(crate) async fn require(&self, base: &Base) -> Result<()> {
        let now = self.counts_as(&base.main, base.staged).await?;
        now.filter(|now| now == base)
            .map(drop)
            .with_context(|| format!("the gate on {} does not count now", base.name()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_path_that_is_known_to_be_no_input_is_spared() {
        for (unit, path, spared) in [
            ("tree", "units/cap/src/lib.rs", true),
            ("tree", "units/builder/recipe.toml", true),
            ("tree", "units/builder/plans/hgl-ai/tree/recipe.toml", false),
            ("tree", "units/builder/plans/hgl-ai/tree", false),
            ("tree", "units/builder/plans/hgl-ai/cap/recipe.toml", true),
            ("tree", "docs/roles.md", true),
            ("tree", "design/v3/5-build-and-change.md", true),
            ("tree", "units/tree/src/lib.rs", false),
            ("tree", "units/checks/src/change.rs", false),
            ("tree", "units/rules/unit.toml", true),
            ("install", "units/rules/unit.toml", false),
            ("install", "units/release/unit.toml", false),
            ("install", "units/deploy/unit.toml", false),
            ("install", "units/seat-agy/unit.toml", false),
            ("install", "units/tree/unit.toml", false),
            ("install", "units/lander/src/lib.rs", false),
            ("install", "units/watcher/unit.toml", true),
            ("tester", "units/builder/tests.toml", false),
            ("tester", "units/builder/plans/hgl-ai/kit/tests.toml", false),
            (
                "tester",
                "units/builder/plans/hgl-ai/contracts/tests.toml",
                false,
            ),
            ("tester", "units/cap/src/lib.rs", false),
            ("tester", "units/tree/unit.toml", true),
            ("builder", "units/cap/src/lib.rs", false),
            ("builder", "units/usage/src/main.rs", false),
            ("builder", "units/tester/tests.toml", true),
            ("tree", "units/README.md", false),
            ("tree", "units", false),
            ("tree", "docs", false),
            ("tree", "kit/src/lib.rs", false),
            ("tree", "contracts/a.json", false),
            ("tree", "Cargo.lock", false),
            ("tree", "rust-toolchain.toml", false),
            ("tree", ".cargo/config.toml", false),
            ("tree", "recipes/a.toml", false),
            ("tree", "ci/a", false),
            ("tree", "new", false),
            // Its own gate reads the whole tree.
            ("checks", "units/checks/src/change.rs", false),
            ("checks", "units/tree/src/lib.rs", false),
            (
                "checks",
                "units/builder/plans/hgl-ai/cap/recipe.toml",
                false,
            ),
            ("checks", "docs/roles.md", false),
            ("checks", "design/v3/5-build-and-change.md", false),
            ("checks", "kit/src/lib.rs", false),
            ("checks", "new", false),
        ] {
            assert_eq!(spares(unit, path), spared, "{unit} {path}");
        }
    }

    /// Two commits of one tree differ in no path. So the gate of the checks can still stand
    /// on those ahead, and counts once they have landed as other merges.
    #[test]
    fn any_path_voids_a_gate_of_the_checks_and_the_same_tree_does_not() {
        let paths = |all: &[&str]| all.iter().map(|path| path.to_string()).collect();
        assert!(!voided_by("checks", &paths(&[])));
        for path in ["units/tree/a", "docs/a", "units/checks/a"] {
            assert!(voided_by("checks", &paths(&[path])), "{path}");
        }
        assert!(!voided_by("tree", &paths(&["units/cap/a", "docs/a"])));
    }

    #[test]
    fn only_the_gate_of_a_unit_can_count_on_a_later_main() {
        for target in ["repository", "kit", "contracts", "release"] {
            assert!(!carries(target), "{target}");
        }
        for unit in ["tree", "install", "checks"] {
            assert!(carries(unit), "{unit}");
        }
    }
}
