//! A gate on an earlier `main` (hgl-ai#4751). It counts on the `main` of now for as long
//! as nothing that it was built and tested from differs. The installed `checks` names
//! the areas that differ, as it does for a change. Where it cannot, the gate does not count.
use crate::{
    evidence::carry::files,
    git::{GitWorkspace, full_head},
    landing::Staged,
    plan,
    required::{area, ask_checks},
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Mutex,
};

/// How many earlier `main`s are searched for a gate that is still under way. A pass is
/// found on any of them, by its own statement.
const LOOKED_BACK: u32 = 16;

/// The staged main of a gate, and the tree that it built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Base {
    pub main: String,
    pub tree: String,
}

/// By the name that `checks change` gives the area of a target.
pub(crate) fn area_of(target: &str) -> String {
    match target {
        plan::REPOSITORY => "other".into(),
        area if plan::is_area(area) => area.into(),
        unit => format!("units/{unit}"),
    }
}

/// Whether the gate of `target` rests on this area. Beside its own directory, the kit and
/// the contracts, each build reads what `checks` puts in no area, such as the toolchain,
/// and is judged by the program of `units/checks`. The kit and the contracts have their
/// plans in `units/builder` (units/builder/README.md). The gate of a whole repository can
/// rest on every path.
pub(crate) fn rests_on(target: &str, area: &str) -> bool {
    if target == plan::REPOSITORY {
        return true;
    }
    match area.strip_prefix("units/") {
        Some("checks") => true,
        Some("builder") if plan::is_area(target) => true,
        Some(unit) => unit == target,
        None => true,
    }
}

/// An earlier main, with the areas that differ since.
type Moved = Option<(Base, BTreeSet<String>)>;

/// The gates of one head on the earlier `main`s of its staged merge.
pub struct Past<'a> {
    ws: &'a GitWorkspace,
    checks: Option<&'a Path>,
    staged: &'a Staged,
    moved: Mutex<BTreeMap<String, Moved>>,
}

/// The areas that the installed `checks` gives these paths. They can be of several
/// landings, so the refusal of a change of two areas is an answer too.
fn named(code: Option<i32>, said: &Value) -> Option<BTreeSet<String>> {
    let areas = said["areas"].as_array().filter(|_| {
        // As the kit's commands end: passed, or with findings.
        matches!(code, Some(0 | 3))
    })?;
    let areas = areas.iter().map(|a| a.as_str().map(str::to_owned));
    areas.collect()
}

impl<'a> Past<'a> {
    pub fn new(ws: &'a GitWorkspace, checks: Option<&'a Path>, staged: &'a Staged) -> Self {
        Self {
            ws,
            checks,
            staged,
            moved: Default::default(),
        }
    }

    /// The mains before the staged one, the newest first.
    pub(crate) async fn mains(&self) -> Result<Vec<String>> {
        if self.checks.is_none() {
            return Ok(Vec::new());
        }
        let most = format!("--max-count={LOOKED_BACK}");
        let args = [
            "rev-list",
            "--first-parent",
            "--skip=1",
            &most,
            &self.staged.main,
        ];
        let mains = self.ws.run_checked(&args, None, None).await?;
        Ok(mains.lines().map(String::from).collect())
    }

    /// The gate of `target` on this earlier main, if it counts on the staged one.
    pub(crate) async fn counts(&self, main: &str, target: &str) -> Result<Option<Base>> {
        // Each path can be one of its inputs.
        if target == plan::REPOSITORY {
            return Ok(None);
        }
        let known = self.moved.lock().expect("mains").get(main).cloned();
        let moved = match known {
            Some(moved) => moved,
            None => {
                let moved = Box::pin(self.since(main)).await?;
                let mut all = self.moved.lock().expect("mains");
                all.insert(main.to_owned(), moved.clone());
                moved
            }
        };
        Ok(moved
            .filter(|(_, areas)| !areas.iter().any(|area| rests_on(target, area)))
            .map(|(base, _)| base))
    }

    async fn since(&self, main: &str) -> Result<Moved> {
        let (ws, staged) = (self.ws, self.staged);
        let Some(checks) = self.checks else {
            return Ok(None);
        };
        if !full_head(main) || main == staged.main || !ws.is_ancestor(main, &staged.main).await? {
            return Ok(None);
        }
        let Some(tree) = ws.merge_tree(main, &staged.head).await? else {
            return Ok(None);
        };
        // The recipe and the plans are read from main, all else from the merge.
        let mut paths = files(ws, main, &staged.main, false).await?;
        paths.extend(files(ws, &tree, &staged.tree, false).await?);
        let base = Base {
            main: main.to_owned(),
            tree,
        };
        if paths.is_empty() {
            return Ok(Some((base, BTreeSet::new())));
        }
        // The rule reads no text here, so each side only says that it differs.
        let side =
            |text: &str| -> Value { paths.iter().map(|p| (p.clone(), json!(text))).collect() };
        let request = json!({"base":side("before"),"tree":side("after")});
        let Ok((code, said)) = ask_checks(ws, checks, &request).await else {
            return Ok(None);
        };
        let ours: BTreeSet<_> = paths.iter().map(|path| area(path)).collect();
        // One that sees fewer areas than there are would let too much count.
        Ok(named(code, &said)
            .filter(|areas| *areas == ours)
            .map(|areas| (base, areas)))
    }

    /// [Self::counts], for a pass that was found so before.
    pub(crate) async fn require(&self, base: &Base, target: &str) -> Result<()> {
        let counts = self.counts(&base.main, target).await?;
        counts
            .filter(|now| now == base)
            .map(drop)
            .with_context(|| format!("the gate on main {} does not count now", base.main))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gate_rests_on_its_unit_the_kit_the_contracts_and_what_has_no_area() {
        for (target, area, rests) in [
            ("tree", "units/tree", true),
            ("tree", "units/cap", false),
            ("tree", "units/builder", false),
            ("tree", "units/checks", true),
            ("tree", "kit", true),
            ("tree", "contracts", true),
            ("tree", "other", true),
            ("kit", "units/tree", false),
            ("kit", "units/builder", true),
            ("kit", "contracts", true),
            ("contracts", "units/builder", true),
            ("contracts", "units/tree", false),
            ("repository", "units/tree", true),
        ] {
            assert_eq!(rests_on(target, area), rests, "{target} {area}");
        }
        for target in ["tree", "kit", "contracts", "repository"] {
            assert!(rests_on(target, &area_of(target)), "{target}");
        }
    }

    #[test]
    fn only_an_answer_that_names_its_areas_tells_what_differs() {
        let two = json!({"areas":["units/a","units/b"],"findings":[{"message":"two areas"}]});
        let areas = named(Some(3), &two).unwrap();
        assert!(areas.iter().eq(["units/a", "units/b"]));
        assert!(named(Some(0), &json!({"areas":["kit"]})).is_some());
        for (code, said) in [
            (None, two.clone()),
            (Some(1), two),
            (Some(0), Value::Null),
            (Some(0), json!({"areas":["kit", 1]})),
        ] {
            assert_eq!(named(code, &said), None, "{code:?} {said}");
        }
    }
}
