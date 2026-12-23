//! What a change has to prove before it lands (hgl-ai#2656): each target on
//! each platform. It is worked out from the staged main and merge, the owner's
//! rows and the installed `checks`, again at each check of an attempt. No ask,
//! label or result adds a target or takes one away.
use crate::{
    git::GitWorkspace,
    journal::{GateUnit, platforms},
    landing::Staged,
    plan::{self, KIT, REPOSITORY},
    standing::{blocked, fails, on},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

/// What a directory under `units/` holds if it is a whole unit.
const MANIFESTS: [&str; 3] = ["unit.toml", "recipe.toml", "tests.toml"];

pub(crate) struct Source<'a> {
    pub ws: &'a GitWorkspace,
    /// The landing settings.
    pub file: &'a Value,
    pub repo: &'a str,
    pub staged: &'a Staged,
    /// The installed `hgl-ai-checks`.
    pub checks: Option<&'a Path>,
}

/// As `owner` in units/checks/src/change.rs.
fn area(path: &str) -> String {
    let mut parts = path.splitn(3, '/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("units"), Some(unit), Some(_)) => format!("units/{unit}"),
        (Some(top), Some(_), _) if plan::is_area(top) => top.into(),
        _ => "other".into(),
    }
}

fn listed(names: &BTreeSet<String>) -> String {
    names.iter().cloned().collect::<Vec<_>>().join(", ")
}

/// The areas that `checks change` gives a change that it passes.
fn passed(code: Option<i32>, said: &Value) -> Result<BTreeSet<String>> {
    let areas = || -> Option<BTreeSet<String>> {
        let areas = said["areas"].as_array()?.iter();
        areas.map(|a| a.as_str().map(str::to_owned)).collect()
    };
    match (code, areas()) {
        (Some(0), Some(areas)) => Ok(areas),
        (Some(3), _) => {
            let why = said["findings"][0]["message"].as_str();
            let why = why.unwrap_or("no reason given");
            Err(blocked(format!("checks change refuses the change: {why}")))
        }
        _ => Err(on(1, "the installed checks could not judge the change")),
    }
}

/// The units of a tree, which have to be those of the owner's rows. A set with
/// one missing would prove less than the change needs.
fn whole(there: &BTreeMap<String, BTreeSet<String>>, rows: &Value) -> Result<()> {
    let bad = |why: String| Err(fails(1, why));
    if there.is_empty() {
        return bad("the gate of the kit needs every unit, and the tree has none".into());
    }
    for (unit, files) in there {
        if !plan::is_unit(unit) {
            return bad(format!("units/{unit}/ has a reserved name"));
        }
        if let Some(file) = MANIFESTS.iter().find(|file| !files.contains(**file)) {
            return bad(format!(
                "the gate of the kit needs every unit whole, and units/{unit}/ has no {file}"
            ));
        }
    }
    let there: BTreeSet<String> = there.keys().cloned().collect();
    let keys = rows.as_object().into_iter().flat_map(|rows| rows.keys());
    let rows: BTreeSet<String> = keys.filter(|unit| plan::is_unit(unit)).cloned().collect();
    let unlisted: BTreeSet<_> = there.difference(&rows).cloned().collect();
    if !unlisted.is_empty() {
        let units = listed(&unlisted);
        return bad(format!("the landing settings have no row for {units}"));
    }
    let gone: BTreeSet<_> = rows.difference(&there).cloned().collect();
    if !gone.is_empty() {
        let units = listed(&gone);
        return bad(format!(
            "the landing settings have rows for units that are not in the tree: {units}"
        ));
    }
    Ok(())
}

fn manifest(unit: &str, text: Option<&str>) -> Result<()> {
    let manifest: Option<Value> = text.and_then(|text| toml::from_str(text).ok());
    let whole = manifest.is_some_and(|m| {
        m["name"] == unit && m["platforms"].as_array().is_some_and(|p| !p.is_empty())
    });
    match whole {
        true => Ok(()),
        false => Err(fails(
            1,
            format!("units/{unit}/unit.toml does not name the unit and its platforms"),
        )),
    }
}

impl Source<'_> {
    /// Every target of a change of `primary`, which is the first.
    pub(crate) async fn targets(&self, primary: &str) -> Result<Vec<GateUnit>> {
        let rows = plan::rows(self.file, self.repo);
        match self.checks {
            _ if plan::whole(rows) => {}
            Some(program) => self.confirm(program, primary).await?,
            None if plan::is_area(primary) => {
                let why = format!(
                    "a change of {primary}/ needs the installed checks: set lander.checks \
                     in the host's settings"
                );
                return Err(fails(1, why));
            }
            None => {}
        }
        let mut targets = vec![self.row(primary)?];
        if primary == KIT {
            for unit in self.units(rows).await? {
                targets.push(self.row(&unit)?);
            }
        }
        Ok(targets)
    }

    /// The owner's row alone gives the platforms. A manifest of the change
    /// neither adds one nor takes one away.
    fn row(&self, unit: &str) -> Result<GateUnit> {
        let platforms = platforms(self.file, self.repo, unit)?;
        ensure!(
            platforms.iter().collect::<BTreeSet<_>>().len() == platforms.len(),
            "the row of {unit} names a platform twice"
        );
        Ok(GateUnit {
            unit: unit.into(),
            platforms,
        })
    }

    /// The installed `checks` has to see the areas that the lander sees in the
    /// exact merge. It is asked as the builder asks it (units/builder/src/lane).
    async fn confirm(&self, program: &Path, primary: &str) -> Result<()> {
        let list = self
            .ws
            .run_checked(
                &[
                    "diff",
                    "-z",
                    "--name-status",
                    "--no-renames",
                    "--ignore-submodules=none",
                    "--no-ext-diff",
                    &self.staged.main,
                    &self.staged.merge,
                    "--",
                ],
                None,
                None,
            )
            .await?;
        // A renamed file is in both trees, under each name once. The rule reads
        // no text, so each says only that the two sides differ.
        let (mut base, mut tree) = (json!({}), json!({}));
        let mut areas = BTreeSet::new();
        let mut fields = list.split_terminator('\0');
        while let Some(status) = fields.next() {
            let path = fields.next().context("incomplete Git paths")?;
            ensure!(matches!(status, "A" | "D" | "M" | "T"), "invalid Git diff");
            if status != "A" {
                base[path] = "before".into();
            }
            if status != "D" {
                tree[path] = "after".into();
            }
            areas.insert(area(path));
        }
        let request = serde_json::to_vec(&json!({"base":base,"tree":tree}))?;
        let args = ["change", "--json", "--request", "-"];
        let out = self.ws.run_program(program, &args, &request).await;
        let out = out.map_err(|_| on(1, "the installed checks gave no answer"))?;
        let said = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        let named = passed(out.status.code(), &said)?;
        if named != areas {
            let (named, areas) = (listed(&named), listed(&areas));
            let why =
                format!("the installed checks see a change of {named}, the lander one of {areas}");
            return Err(on(1, why));
        }
        let agrees = match primary {
            // With the locks of the units that have them.
            KIT => areas.contains(KIT),
            REPOSITORY => areas.iter().eq(["other"]),
            area if plan::is_area(area) => areas.iter().eq([area]),
            unit => areas.iter().eq([&format!("units/{unit}")]),
        };
        if !agrees {
            let areas = listed(&areas);
            let why = format!("the merge is a change of {areas}, and the branch one of {primary}");
            return Err(blocked(why));
        }
        Ok(())
    }

    async fn tree(&self, commit: &str) -> Result<BTreeMap<String, BTreeSet<String>>> {
        let args = ["ls-tree", "-r", "-z", "--full-tree", "--name-only"];
        let args = [&args[..], &[commit, "--", "units/"]].concat();
        let files = self.ws.run_checked(&args, None, None).await?;
        let mut units = BTreeMap::<String, BTreeSet<String>>::new();
        for path in files.split_terminator('\0') {
            let below = path.strip_prefix("units/").and_then(|p| p.split_once('/'));
            let Some((unit, file)) = below else { continue };
            let found = units.entry(unit.into()).or_default();
            if MANIFESTS.contains(&file) {
                found.insert(file.into());
            }
        }
        Ok(units)
    }

    /// Every unit of the merge, by its tree and by the owner's rows.
    async fn units(&self, rows: &Value) -> Result<Vec<String>> {
        let there = self.tree(&self.staged.merge).await?;
        if self.tree(&self.staged.main).await? != there {
            return Err(blocked("a change of the kit adds or removes a unit"));
        }
        whole(&there, rows)?;
        if there.contains_key("release") {
            return Err(on(1, "no packed inputs for the release unit"));
        }
        let units: Vec<String> = there.into_keys().collect();
        let merge = &self.staged.merge;
        let files: Vec<_> = units
            .iter()
            .map(|unit| format!("{merge}:units/{unit}/unit.toml"))
            .collect();
        for (unit, text) in units.iter().zip(self.ws.texts(&files).await?) {
            manifest(unit, text.as_deref())?;
        }
        Ok(units)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::standing::Unmet;

    fn ends_ask(e: &anyhow::Error) -> bool {
        e.downcast_ref::<Unmet>().is_some_and(Unmet::is_end)
    }

    #[test]
    fn a_path_has_the_area_that_checks_gives_it() {
        for (path, of) in [
            ("units/tree/src/lib.rs", "units/tree"),
            ("kit/Cargo.toml", "kit"),
            ("contracts/a/b.json", "contracts"),
            ("units/README.md", "other"),
            ("kit", "other"),
            ("ci/v3-gate.sh", "other"),
        ] {
            assert_eq!(area(path), of, "{path}");
        }
    }

    #[test]
    fn only_a_pass_that_names_its_areas_counts() {
        let good = json!({"areas":["kit","units/tree"],"findings":[]});
        let areas = passed(Some(0), &good).unwrap();
        assert!(areas.iter().eq(["kit", "units/tree"]));
        for (code, said) in [
            (None, good.clone()),
            (Some(1), good.clone()),
            (Some(10), good.clone()),
            (Some(0), Value::Null),
            (Some(0), json!({"areas":"kit"})),
            (Some(0), json!({"areas":["kit",1]})),
        ] {
            let e = passed(code, &said).unwrap_err();
            assert!(e.to_string().contains("could not judge"), "{e}");
            assert!(!ends_ask(&e));
        }
        let refused = json!({"areas":["kit"],"findings":[{"message":"two areas"}]});
        let e = passed(Some(3), &refused).unwrap_err();
        assert_eq!(e.to_string(), "checks change refuses the change: two areas");
        assert!(ends_ask(&e));
    }

    #[test]
    fn a_missing_or_partial_unit_is_no_inventory() {
        let row = json!({"verdicts":["linux-x86_64"]});
        let rows = json!({"cap":row,"tree":row,"kit":row,"contracts":row,"repository":row});
        let tree = |units: &[(&str, &[&str])]| -> BTreeMap<String, BTreeSet<String>> {
            let files = |files: &[&str]| files.iter().map(|f| f.to_string()).collect();
            units
                .iter()
                .map(|(unit, names)| (unit.to_string(), files(names)))
                .collect()
        };
        whole(&tree(&[("cap", &MANIFESTS), ("tree", &MANIFESTS)]), &rows).unwrap();
        for (units, why) in [
            (tree(&[]), "the tree has none"),
            (tree(&[("cap", &MANIFESTS)]), "not in the tree: tree"),
            (
                tree(&[("cap", &MANIFESTS), ("tree", &["unit.toml", "recipe.toml"])]),
                "units/tree/ has no tests.toml",
            ),
            (
                tree(&[
                    ("cap", &MANIFESTS),
                    ("more", &MANIFESTS),
                    ("tree", &MANIFESTS),
                ]),
                "no row for more",
            ),
            (tree(&[("kit", &MANIFESTS)]), "reserved name"),
        ] {
            let e = whole(&units, &rows).unwrap_err();
            assert!(e.to_string().contains(why), "{e}");
            // The owner can set the rows, and `main` can change.
            assert!(!ends_ask(&e), "{why}");
        }
    }

    #[test]
    fn a_manifest_names_its_unit_and_a_platform() {
        manifest("tree", Some("name='tree'\nplatforms=['linux-x86_64']\n")).unwrap();
        for text in [
            None,
            Some("name="),
            Some("platforms=['linux-x86_64']\n"),
            Some("name='cap'\nplatforms=['linux-x86_64']\n"),
            Some("name='tree'\n"),
            Some("name='tree'\nplatforms=[]\n"),
        ] {
            assert!(manifest("tree", text).is_err(), "{text:?}");
        }
    }
}
