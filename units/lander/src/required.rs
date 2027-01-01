//! What a change has to prove before it lands (hgl-ai#2656): each target on
//! each platform. It is worked out from the staged main and merge, the owner's
//! rows and the installed `checks`, again at each check of an attempt. No ask,
//! label or result adds a target or takes one away.
use crate::{
    git::{GitWorkspace, MOST_LIST, small_enough},
    journal::{GateUnit, platforms},
    landing::Staged,
    plan::{self, KIT, RELEASE, REPOSITORY},
    standing::{Unmet, blocked, fails, on},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

/// The platforms of the kit and of the contracts, whatever their rows say.
const BOTH: [&str; 2] = ["linux-x86_64", "macos-arm64"];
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

/// The platforms that a manifest names.
pub(crate) fn manifest(unit: &str, text: Option<&str>) -> Result<Vec<String>> {
    let manifest: Option<Value> = text.and_then(|text| toml::from_str(text).ok());
    let platforms = manifest
        .filter(|m| m["name"] == unit)
        .and_then(|m| serde_json::from_value::<Vec<String>>(m["platforms"].clone()).ok())
        .filter(|platforms| !platforms.is_empty());
    platforms.ok_or_else(|| {
        let why = format!("units/{unit}/unit.toml does not name the unit and its platforms");
        fails(1, why)
    })
}

/// Every platform that one of these manifests of a unit names. At least one
/// manifest has to be there.
fn either(unit: &str, found: &[Option<String>]) -> Result<Vec<String>> {
    let mut all = BTreeSet::new();
    for text in found.iter().flatten() {
        all.extend(manifest(unit, Some(text))?);
    }
    if all.is_empty() {
        return manifest(unit, None);
    }
    Ok(all.into_iter().collect())
}

/// v2 names a system alone, and each stands for one platform.
fn platform(name: &str) -> &str {
    match name {
        "linux" => "linux-x86_64",
        "mac" | "macos" => "macos-arm64",
        "windows" => "windows-x86_64",
        name => name,
    }
}

/// The repository's own `verdicts`, v2's names as file.lander.landing.v1 maps
/// them. Without the key there are none, as in v2.
fn defaults(file: &Value, repo: &str) -> BTreeSet<String> {
    let names = file["github"]["gate"][repo]["verdicts"].as_array();
    let names = names.into_iter().flatten().filter_map(Value::as_str);
    names.map(|name| platform(name).to_owned()).collect()
}

/// The file at this path of a commit, as it is. `None`: there is no such file.
/// An [Unmet] says that it is too large to be read. Any other error is git's alone, never
/// one of what is in the tree.
async fn blob(ws: &GitWorkspace, commit: &str, path: &str) -> Result<Option<Vec<u8>>> {
    let args = ["ls-tree", "-l", "-z", "--full-tree", commit, "--", path];
    let entry = ws.run_checked_limited(&args, path, MOST_LIST).await?;
    // The size is set in with blanks.
    let mut fields = entry.split(['\t', ' ']).filter(|field| !field.is_empty());
    let (kind, object, size) = (fields.nth(1), fields.next(), fields.next());
    let Some(object) = object.filter(|_| kind == Some("blob")) else {
        return Ok(None);
    };
    let size = size
        .and_then(|size| size.parse().ok())
        .context("git ls-tree gave no size")?;
    small_enough(path, size)?;
    let args = ["cat-file", "blob", object];
    let out = ws.run_raw_limited(&args, path, size as usize).await?;
    ensure!(out.status.success(), "git cat-file failed");
    Ok(Some(out.stdout))
}

/// The `unit.toml` of each of these units, as it is. One that is too large to be read counts
/// as none. An error is git's alone,
/// never one of what another lander let in.
async fn manifests(
    ws: &GitWorkspace,
    commit: &str,
    units: &[String],
) -> Result<Vec<Option<Vec<u8>>>> {
    let mut found = Vec::new();
    for unit in units {
        let text = match blob(ws, commit, &format!("units/{unit}/unit.toml")).await {
            Err(e) if e.is::<Unmet>() => {
                tracing::warn!(why = %e, "a unit of a merge is not recorded");
                None
            }
            text => text?,
        };
        found.push(text);
    }
    Ok(found)
}

/// The release list, whose `[[release.platform]]` rows name the units that the
/// builder packs into the release unit (`release_units` in
/// units/builder/src/service/packages.rs).
const RELEASE_LIST: &str = "units/release/release.toml";

/// The release unit has an ordinary gate only while its list packs no unit: the
/// inputs of one that does are not planned yet (#4358).
fn packs_nothing(list: Option<&[u8]>) -> Result<()> {
    let Some(list) = list else {
        return Err(fails(1, format!("{RELEASE_LIST} is missing")));
    };
    let unreadable = || fails(1, format!("{RELEASE_LIST} is not a readable release list"));
    let list = std::str::from_utf8(list).ok();
    let list: Value = list
        .and_then(|text| toml::from_str(text).ok())
        .ok_or_else(unreadable)?;
    // A list that is absent has no rows. Another type is no list.
    let rows = |of: &Value| match of {
        Value::Null => Ok(Vec::new()),
        Value::Array(rows) => Ok(rows.clone()),
        _ => Err(unreadable()),
    };
    // The builder needs this one.
    let releases = list["release"].as_array().ok_or_else(unreadable)?;
    for release in releases {
        for platform in rows(&release["platform"])? {
            if !rows(&platform["units"])?.is_empty() {
                let why = format!(
                    "no packed inputs for the release unit: {RELEASE_LIST} has a \
                     [[release.platform]] row with units"
                );
                return Err(on(1, why));
            }
        }
    }
    Ok(())
}

/// Of the units that a merge by another lander touched, those left in the tree, each
/// with the platforms of its gate: those of the owner's row. A followed
/// repository needs no rows. Then they are those of the manifest, and of them only
/// the ones that the repository's own `verdicts` name, where it has any.
pub(crate) async fn touched(
    ws: &GitWorkspace,
    file: &Value,
    repo: &str,
    merge: &str,
    units: BTreeSet<String>,
) -> Result<Vec<GateUnit>> {
    let units: Vec<String> = units.into_iter().collect();
    let texts = manifests(ws, merge, &units).await?;
    let (rows, defaults) = (plan::rows(file, repo), defaults(file, repo));
    let mut found = Vec::new();
    for (unit, text) in units.into_iter().zip(texts) {
        let Some(text) = text else { continue };
        let Ok(text) = String::from_utf8(text) else {
            tracing::warn!(repo, %unit, "a unit of a merge has an unreadable unit.toml");
            continue;
        };
        let platforms: BTreeSet<String> = match rows[unit.as_str()]["verdicts"].as_array() {
            Some(row) => row
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect(),
            None => match manifest(&unit, Some(&text)) {
                Ok(named) => named
                    .into_iter()
                    .filter(|p| defaults.is_empty() || defaults.contains(p))
                    .collect(),
                Err(e) => {
                    tracing::warn!(repo, why = %e, "a unit of a merge is not recorded");
                    continue;
                }
            },
        };
        if !platforms.is_empty() {
            let platforms = platforms.into_iter().collect();
            found.push(GateUnit { unit, platforms });
        }
    }
    Ok(found)
}

/// A row too short for its target would prove less than the change needs.
fn covers<'a>(row: &GateUnit, needed: impl IntoIterator<Item = &'a str>) -> Result<()> {
    let lacks = |platform: &&str| !row.platforms.iter().any(|p| p == platform);
    match needed.into_iter().find(lacks) {
        None => Ok(()),
        Some(platform) => {
            let why = format!("the landing settings' row {} lacks {platform}", row.unit);
            Err(fails(1, why))
        }
    }
}

fn member_scope(
    repo: &str,
    rows: &Value,
    primary: &str,
    paths: &crate::tier::MemberPaths,
) -> Result<()> {
    for side in [&paths.branch, &paths.merged] {
        if side.is_empty() || plan::unit_of(repo, rows, side)? != primary {
            return Err(blocked("train member changes target on merge"));
        }
    }
    Ok(())
}

impl Source<'_> {
    /// The combined review scope can hide a different primary on one
    /// side of the merge, in particular a lock file in a kit refresh.
    pub(crate) async fn member_targets(
        &self,
        primary: &str,
        paths: &crate::tier::MemberPaths,
    ) -> Result<Vec<GateUnit>> {
        member_scope(self.repo, plan::rows(self.file, self.repo), primary, paths)?;
        if let Some(program) = self.checks {
            self.confirm(program, primary, &paths.fork, &self.staged.head)
                .await?;
        }
        // Check the first-parent change and its own before/after inventory.
        self.targets(primary).await
    }

    /// Every target of a change of `primary`, which is the first.
    pub(crate) async fn targets(&self, primary: &str) -> Result<Vec<GateUnit>> {
        let rows = plan::rows(self.file, self.repo);
        match self.checks {
            _ if plan::whole(rows) => {}
            Some(program) => {
                self.confirm(program, primary, &self.staged.main, &self.staged.merge)
                    .await?
            }
            None if plan::is_area(primary) => {
                let why = format!(
                    "a change of {primary}/ needs the installed checks: set lander.checks \
                     in the host's settings"
                );
                return Err(fails(1, why));
            }
            None => {}
        }
        let changed = self.row(primary)?;
        if plan::is_area(primary) {
            covers(&changed, BOTH)?;
        }
        let defaults = defaults(self.file, self.repo);
        // What the repository asks for where a unit runs.
        let needed = |platforms: &[String]| -> BTreeSet<String> {
            let named = platforms.iter().filter(|p| defaults.contains(*p));
            named.cloned().collect()
        };
        if plan::is_unit(primary) && !defaults.is_empty() {
            let platforms = self.own_platforms(primary).await?;
            covers(&changed, needed(&platforms).iter().map(String::as_str))?;
        }
        let mut targets = vec![changed];
        if primary == KIT {
            for (unit, platforms) in self.units(rows).await? {
                let row = self.row(&unit)?;
                covers(&row, needed(&platforms).iter().map(String::as_str))?;
                targets.push(row);
            }
        }
        if targets.iter().any(|target| target.unit == RELEASE) {
            let list = blob(self.ws, &self.staged.merge, RELEASE_LIST).await?;
            packs_nothing(list.as_deref())?;
        }
        Ok(targets)
    }

    /// The platforms of a changed unit, by its manifests on main and in the
    /// merge: the change cannot drop one, and one that it adds counts at once.
    async fn own_platforms(&self, unit: &str) -> Result<Vec<String>> {
        let Staged { main, merge, .. } = self.staged;
        let files = [main, merge].map(|at| format!("{at}:units/{unit}/unit.toml"));
        let found = self.ws.texts(&files).await?;
        either(unit, &found)
    }

    /// The platforms of a gate are those of the owner's row. A manifest can only
    /// show that the row lacks one.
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
    async fn confirm(&self, program: &Path, primary: &str, from: &str, to: &str) -> Result<()> {
        let list = self
            .ws
            .run_checked_limited(
                &[
                    "diff",
                    "-z",
                    "--name-status",
                    "--no-renames",
                    "--ignore-submodules=none",
                    "--no-ext-diff",
                    from,
                    to,
                    "--",
                ],
                "the change's path list",
                MOST_LIST,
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

    /// Every unit of the merge, by its tree and by the owner's rows, with the
    /// platforms of its manifest on main.
    async fn units(&self, rows: &Value) -> Result<Vec<(String, Vec<String>)>> {
        let there = self
            .ws
            .unit_manifests(&self.staged.merge, "units/ in the merge", &MANIFESTS)
            .await?;
        let before = self
            .ws
            .unit_manifests(&self.staged.main, "units/ in main", &MANIFESTS)
            .await?;
        if before != there {
            let names: BTreeSet<_> = before.keys().chain(there.keys()).collect();
            let moved = names
                .into_iter()
                .filter(|u| before.get(*u) != there.get(*u));
            let units = listed(&moved.cloned().collect());
            let why =
                format!("a change of the kit adds or removes a unit or its manifest: {units}");
            return Err(blocked(why));
        }
        whole(&there, rows)?;
        let units: Vec<String> = there.into_keys().collect();
        let main = &self.staged.main;
        let files: Vec<_> = units
            .iter()
            .map(|unit| format!("{main}:units/{unit}/unit.toml"))
            .collect();
        let texts = self.ws.texts(&files).await?;
        let mut found = Vec::new();
        for (unit, text) in units.into_iter().zip(texts) {
            let platforms = manifest(&unit, text.as_deref())?;
            found.push((unit, platforms));
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kit_refresh_cannot_hide_a_lock_only_branch_or_merge() {
        let rows = json!({"kit":{}, "alpha":{}});
        let mut paths = crate::tier::MemberPaths {
            fork: "f".repeat(40),
            branch: BTreeSet::from(["kit/Cargo.toml".into()]),
            merged: BTreeSet::from(["units/alpha/Cargo.lock".into()]),
        };
        assert_eq!(
            plan::unit_of("demo", &rows, &paths.combined()).unwrap(),
            KIT
        );
        assert!(member_scope("demo", &rows, KIT, &paths).is_err());
        std::mem::swap(&mut paths.branch, &mut paths.merged);
        assert!(member_scope("demo", &rows, KIT, &paths).is_err());
        paths.branch.insert("kit/Cargo.lock".into());
        member_scope("demo", &rows, KIT, &paths).unwrap();
        paths.merged.clear();
        assert!(member_scope("demo", &rows, KIT, &paths).is_err());
    }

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
    fn a_row_that_lacks_a_needed_platform_is_named() {
        let file = |verdicts: Value| json!({"github":{"gate":{"demo":{"verdicts":verdicts}}}});
        let of = |verdicts: Value| defaults(&file(verdicts), "demo");
        assert!(of(Value::Null).is_empty());
        assert!(of(json!(["linux", "mac"])).iter().eq(BOTH));
        assert!(
            of(json!(["macos", "linux-arm64"]))
                .iter()
                .eq(["linux-arm64", "macos-arm64"])
        );
        let row = GateUnit {
            unit: "kit".into(),
            platforms: vec!["linux-x86_64".into()],
        };
        covers(&row, ["linux-x86_64"]).unwrap();
        let e = covers(&row, BOTH).unwrap_err();
        assert!(e.to_string().contains("row kit lacks macos-arm64"), "{e}");
        // The owner can still set it.
        assert!(!ends_ask(&e));
    }

    #[test]
    fn a_manifest_names_its_unit_and_a_platform() {
        let whole = "name='tree'\nplatforms=['linux-x86_64']\n";
        assert_eq!(manifest("tree", Some(whole)).unwrap(), ["linux-x86_64"]);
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

    #[test]
    fn only_a_list_without_packed_units_gives_the_release_unit_a_gate() {
        let first = "[[release]]\nrepo='a'\n[[release]]\nrepo='b'\n[[release.platform]]\n";
        let row = |units: &str| format!("{first}{units}\n");
        for list in [
            "release=[]\n".to_owned(),
            "[[release]]\nrepo='a'\nproof=[{platform='macos-arm64'}]\n".into(),
            row("name='linux-x86_64'"),
            row("units=[]"),
        ] {
            packs_nothing(Some(list.as_bytes())).unwrap();
        }
        let packed = "no packed inputs for the release unit";
        let unreadable = "release.toml is not a readable release list";
        let text = |text: &str| Some(text.as_bytes().to_vec());
        for (list, why) in [
            (None, "release.toml is missing"),
            (text(&row("units=['tree']")), packed),
            (text(&row("units='tree'")), unreadable),
            (text("[[release]]\nplatform='linux-x86_64'\n"), unreadable),
            (text("release="), unreadable),
            (text("release='a'\n"), unreadable),
            (text("[[sync]]\nrepo='c'\n"), unreadable),
            (Some(b"release=[] # \xff\n".to_vec()), unreadable),
        ] {
            let e = packs_nothing(list.as_deref()).unwrap_err();
            assert!(e.to_string().contains(why), "{e}");
            // As before, the ask waits.
            assert!(!ends_ask(&e), "{why}");
        }
    }

    #[test]
    fn a_change_adds_a_platform_to_its_unit_and_drops_none() {
        let of = |on: &str| Some(format!("name='tree'\nplatforms=[{on}]\n"));
        let (linux, mac) = ("'linux-x86_64'", "'macos-arm64'");
        let both = format!("{linux},{mac}");
        for (main, merge, all) in [
            (of(linux), of(&both), &BOTH[..]),
            (of(&both), of(linux), &BOTH[..]),
            (of(linux), of(mac), &BOTH[..]),
            (None, of(linux), &BOTH[..1]),
            (of(linux), None, &BOTH[..1]),
        ] {
            assert_eq!(either("tree", &[main, merge]).unwrap(), all);
        }
        assert!(either("tree", &[None, None]).is_err());
        assert!(either("tree", &[of(linux), Some("name=".into())]).is_err());
    }
}
