//! A gate on an earlier `main` (hgl-ai#4751). It counts on the `main` of now for as long
//! as each path that differs is known to be none of its inputs. What cannot be told
//! apart from an input is taken as one. The same holds of a gate on the staged merge of the
//! asks ahead (hgl-ai#4864, `stack.rs`).
use crate::{
    evidence::carry::files,
    git::{GitWorkspace, full_head},
    landing::Staged,
    libs::{LibUsers, read_users_for_past},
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

/// Whether this path is known to be no input of the unit's gate, given the transitive
/// users of each shared library from `libs/<name>/lib.toml`. `units/checks` judges every
/// unit, and each path is an input of its own gate. Any library absent from `lib_users`
/// (unreadable, cyclic, or not loaded) is conservatively treated as an input.
fn spares_with(unit: &str, path: &str, lib_users: &LibUsers) -> bool {
    if unit == CHECKS || plans(unit, path) {
        return false;
    }
    let mut parts = path.splitn(3, '/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("design" | "docs"), Some(_), _) => true,
        (Some("units"), Some(other), Some(_)) => other != unit && other != CHECKS,
        (Some("libs"), Some(lib), Some(_)) => {
            lib != unit
                && lib_users
                    .get(lib)
                    .is_some_and(|users| !users.contains(unit))
        }
        _ => false,
    }
}

#[cfg(test)]
fn spares(unit: &str, path: &str) -> bool {
    spares_with(unit, path, &LibUsers::new())
}

/// Whether a gate of this unit no longer counts once a change of these paths has landed.
/// It is the one test of whether a change depends on another.
#[cfg(test)]
pub(crate) fn voided_by(unit: &str, paths: &BTreeSet<String>) -> bool {
    voided_by_with(unit, paths, &LibUsers::new())
}

/// [voided_by] with transitive library users read from `libs/<name>/lib.toml`.
pub(crate) fn voided_by_with(unit: &str, paths: &BTreeSet<String>, lib_users: &LibUsers) -> bool {
    !carries(unit) || !paths.iter().all(|path| spares_with(unit, path, lib_users))
}

fn touches_libs(paths: &BTreeSet<String>) -> bool {
    paths.iter().any(|path| path.starts_with("libs/"))
}

/// Whether the inputs of a gate of this unit are the same at both commits. Two that cannot
/// be compared differ.
pub(crate) async fn same_inputs(ws: &GitWorkspace, unit: &str, from: &str, to: &str) -> bool {
    if from == to {
        return true;
    }
    match files(ws, from, to, false).await {
        Ok(paths) => {
            let lib_users = if touches_libs(&paths) {
                read_users_for_past(ws, &[from, to]).await
            } else {
                LibUsers::new()
            };
            !voided_by_with(unit, &paths, &lib_users)
        }
        Err(_) => false,
    }
}

/// The gates of one change on the earlier `main`s of its staged merge.
pub struct Past<'a> {
    ws: &'a GitWorkspace,
    staged: &'a Staged,
    /// Every target gated by this change (the changed target first).
    targets: Vec<String>,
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
        Self::for_targets(ws, staged, vec![unit.to_owned()], asked)
    }

    pub(crate) fn for_targets(
        ws: &'a GitWorkspace,
        staged: &'a Staged,
        targets: Vec<String>,
        asked: &'a [AskedOn],
    ) -> Self {
        Self {
            ws,
            staged,
            targets,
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
        if self.targets.is_empty()
            || !self.targets.iter().all(|t| carries(t))
            || !full_head(main)
            || main == self.staged.main
        {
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

    async fn spared_between(&self, from: &str, to: &str) -> Result<bool> {
        let paths = match files(self.ws, from, to, false).await {
            Ok(paths) => paths,
            Err(e) if e.is::<Unmet>() => return Ok(false),
            Err(e) => return Err(e),
        };
        let lib_users = if touches_libs(&paths) {
            read_users_for_past(self.ws, &[from, to]).await
        } else {
            LibUsers::new()
        };
        Ok(self
            .targets
            .iter()
            .all(|target| !voided_by_with(target, &paths, &lib_users)))
    }

    async fn compare(&self, main: &str, saved: bool) -> Result<Option<Base>> {
        let (ws, staged) = (self.ws, self.staged);
        // Those under a staged merge can land as other merges, so it is no ancestor.
        if !saved && !ws.is_ancestor(main, &staged.main).await? {
            return Ok(None);
        }
        // The recipe is read from main, all else from the merge.
        if !self.spared_between(main, &staged.main).await? {
            return Ok(None);
        }
        let Some(tree) = ws.merge_tree(main, &staged.head).await? else {
            return Ok(None);
        };
        if !self.spared_between(&tree, &staged.tree).await? {
            return Ok(None);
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
            // No hardcoded cross-unit reads remain: units meet only at contracts and libraries.
            ("install", "units/rules/unit.toml", true),
            ("install", "units/release/unit.toml", true),
            ("install", "units/deploy/unit.toml", true),
            ("install", "units/seat-agy/unit.toml", true),
            ("install", "units/tree/unit.toml", true),
            ("install", "units/usage/unit.toml", true),
            ("tester", "units/cap/src/lib.rs", true),
            ("builder", "units/cap/src/lib.rs", true),
            ("builder", "units/usage/src/main.rs", true),
            ("tester", "units/builder/tests.toml", true),
            ("tester", "units/builder/plans/hgl-ai/kit/tests.toml", true),
            (
                "tester",
                "units/builder/plans/hgl-ai/contracts/tests.toml",
                true,
            ),
            ("tester", "units/tree/unit.toml", true),
            ("builder", "units/tester/tests.toml", true),
            ("tree", "units/README.md", false),
            ("tree", "libs/README.md", false),
            ("tree", "libs/recipe/src/lib.rs", false),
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
            ("checks", "libs/recipe/src/lib.rs", false),
            ("checks", "new", false),
        ] {
            assert_eq!(spares(unit, path), spared, "{unit} {path}");
        }
    }

    #[test]
    fn a_library_change_voids_its_transitive_users_and_spares_all_others() {
        let mut lib_users = LibUsers::new();
        let set = |names: &[&str]| {
            names
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>()
        };
        // recipe -> [checks, engine] -> engine -> [builder, tester]
        lib_users.insert(
            "recipe".into(),
            set(&["builder", "checks", "engine", "tester"]),
        );
        lib_users.insert("engine".into(), set(&["builder", "tester"]));
        lib_users.insert("capcall".into(), set(&["roles"]));
        for (unit, path, spared) in [
            // Direct and transitive users of `recipe` are voided.
            ("recipe", "libs/recipe/src/lib.rs", false),
            ("engine", "libs/recipe/src/lib.rs", false),
            ("builder", "libs/recipe/src/lib.rs", false),
            ("tester", "libs/recipe/src/lib.rs", false),
            ("checks", "libs/recipe/src/lib.rs", false),
            // Non-users of `recipe` are spared.
            ("tree", "libs/recipe/src/lib.rs", true),
            ("roles", "libs/recipe/src/lib.rs", true),
            ("capcall", "libs/recipe/src/lib.rs", true),
            // `engine` voids `builder` and `tester`, spares `recipe` and `tree`.
            ("builder", "libs/engine/src/lib.rs", false),
            ("tester", "libs/engine/src/lib.rs", false),
            ("recipe", "libs/engine/src/lib.rs", true),
            ("tree", "libs/engine/src/lib.rs", true),
            // `checks` is never spared by any library.
            ("checks", "libs/capcall/src/lib.rs", false),
            // An unknown library (absent from `lib_users`) is conservatively not spared.
            ("tree", "libs/unknown/src/lib.rs", false),
            // A file directly under `libs/` is not spared.
            ("tree", "libs/README.md", false),
        ] {
            assert_eq!(spares_with(unit, path, &lib_users), spared, "{unit} {path}");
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
