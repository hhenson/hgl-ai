//! A gate on an earlier `main` (hgl-ai#4751). It counts on the `main` of now for as long
//! as each path that differs is known to be none of its inputs. What cannot be told
//! apart from an input is taken as one.
use crate::{
    evidence::carry::files,
    git::{GitWorkspace, full_head},
    landing::Staged,
    plan,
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
}

/// The main that a gate is asked for on. It is saved before the request leaves.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AskedOn {
    /// The request of the ask.
    pub request: String,
    pub unit: String,
    pub platform: String,
    pub main: String,
}

impl AskedOn {
    pub(crate) fn is_of(&self, request: &str, unit: &str, platform: &str) -> bool {
        (&*self.request, &*self.unit, &*self.platform) == (request, unit, platform)
    }
}

/// The other units whose files the build or the tests of this one read.
fn reads(unit: &str) -> &'static [&'static str] {
    match unit {
        "install" => &["rules", "release", "deploy", "seat-agy"],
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

/// Whether this path is known to be no input of the unit's gate. `units/checks` judges
/// every unit.
fn spares(unit: &str, path: &str) -> bool {
    if plans(unit, path) {
        return false;
    }
    let mut parts = path.splitn(3, '/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("design" | "docs"), Some(_), _) => true,
        (Some("units"), Some(other), Some(_)) => {
            other != unit && other != "checks" && !reads(unit).contains(&other)
        }
        _ => false,
    }
}

/// The gates of one change on the earlier `main`s of its staged merge.
pub struct Past<'a> {
    ws: &'a GitWorkspace,
    staged: &'a Staged,
    /// The target that changed.
    unit: &'a str,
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

    /// The main that this gate was last asked for on.
    pub(crate) fn asked_on(&self, request: &str, unit: &str, platform: &str) -> Option<&str> {
        let mut rows = self.asked.iter();
        let row = rows.find(|row| row.is_of(request, unit, platform))?;
        Some(&row.main)
    }

    /// This earlier main, if a gate on it counts on the staged one.
    pub(crate) async fn counts(&self, main: &str) -> Result<Option<Base>> {
        if !carries(self.unit) || !full_head(main) || main == self.staged.main {
            return Ok(None);
        }
        let known = self.known.lock().expect("mains").get(main).cloned();
        if let Some(known) = known {
            return Ok(known);
        }
        let base = Box::pin(self.compare(main)).await?;
        let mut known = self.known.lock().expect("mains");
        known.insert(main.to_owned(), base.clone());
        Ok(base)
    }

    async fn compare(&self, main: &str) -> Result<Option<Base>> {
        let (ws, staged) = (self.ws, self.staged);
        if !ws.is_ancestor(main, &staged.main).await? {
            return Ok(None);
        }
        let spared = |paths: &BTreeSet<String>| paths.iter().all(|path| spares(self.unit, path));
        // The recipe is read from main, all else from the merge.
        if !spared(&files(ws, main, &staged.main, false).await?) {
            return Ok(None);
        }
        let Some(tree) = ws.merge_tree(main, &staged.head).await? else {
            return Ok(None);
        };
        if !spared(&files(ws, &tree, &staged.tree, false).await?) {
            return Ok(None);
        }
        let main = main.to_owned();
        Ok(Some(Base { main, tree }))
    }

    /// [Self::counts], for a pass that was found so before.
    pub(crate) async fn require(&self, base: &Base) -> Result<()> {
        let now = self.counts(&base.main).await?;
        now.filter(|now| now == base)
            .map(drop)
            .with_context(|| format!("the gate on main {} does not count now", base.main))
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
            ("install", "units/tree/unit.toml", true),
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
        ] {
            assert_eq!(spares(unit, path), spared, "{unit} {path}");
        }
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
