//! What a change has to prove before it lands (hgl-ai#2656): each target on
//! each platform. It is worked out from the staged main and merge, the owner's
//! rows and the installed `checks`, again at each check of an attempt. No ask,
//! label or result adds a target or takes one away.
use crate::{
    git::{GitWorkspace, MOST_LIST, SURE_BATCH, small_enough},
    journal::{GateUnit, platforms},
    landing::Staged,
    libs::{LibGraph, either_lib, only_own_user_change},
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
        (Some("libs"), Some(lib), Some(_)) => format!("libs/{lib}"),
        (Some(top), Some(_), _) if plan::is_area(top) => top.into(),
        _ => "other".into(),
    }
}

/// Whether `areas` reported for `paths` agree with the chosen `primary` target.
fn areas_agree(primary: &str, areas: &BTreeSet<String>, paths: &BTreeSet<String>) -> bool {
    match primary {
        // With the locks of the units that have them.
        KIT => areas.contains(KIT),
        REPOSITORY => areas.iter().eq(["other"]),
        area if plan::is_area(area) => areas.iter().eq([area]),
        unit => {
            let as_unit = format!("units/{unit}");
            let as_lib = format!("libs/{unit}");
            let has_unit = areas.contains(&as_unit);
            let has_lib = areas.contains(&as_lib);
            if has_unit == has_lib {
                return false;
            }
            let own = if has_unit { &as_unit } else { &as_lib };
            areas.iter().all(|a| {
                if a == own {
                    return true;
                }
                let Some(lib) = a.strip_prefix("libs/") else {
                    return false;
                };
                if lib == unit {
                    return false;
                }
                let manifest = format!("libs/{lib}/lib.toml");
                let mut in_area = paths.iter().filter(|p| area(p) == *a);
                in_area.next().is_some()
                    && paths
                        .iter()
                        .filter(|p| area(p) == *a)
                        .all(|p| *p == manifest)
            })
        }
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
#[cfg(test)]
fn whole(there: &BTreeMap<String, BTreeSet<String>>, rows: &Value) -> Result<()> {
    whole_with_libs(there, &BTreeSet::new(), rows)
}

fn whole_with_libs(
    there: &BTreeMap<String, BTreeSet<String>>,
    libs: &BTreeSet<String>,
    rows: &Value,
) -> Result<()> {
    let bad = |why: String| Err(fails(1, why));
    if there.is_empty() {
        return bad("the gate of the kit needs every unit, and the tree has none".into());
    }
    for (unit, files) in there {
        if !plan::is_unit(unit) {
            return bad(format!("units/{unit}/ has a reserved name"));
        }
        if libs.contains(unit) {
            return bad(format!(
                "units/ and libs/ share a name, which is forbidden: {unit}"
            ));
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
    let gone: BTreeSet<_> = rows
        .difference(&there)
        .filter(|name| !libs.contains(*name))
        .cloned()
        .collect();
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
    let mut is_lib = None;
    for side in [&paths.branch, &paths.merged] {
        if side.is_empty() {
            return Err(blocked("train member changes target on merge"));
        }
        let chosen = plan::choose(repo, rows, side)?;
        if chosen.primary != primary || is_lib.is_some_and(|was| was != chosen.is_library) {
            return Err(blocked("train member changes target on merge"));
        }
        is_lib = Some(chosen.is_library);
    }
    Ok(())
}

/// Extra targets required by a library change or a `lib.toml` user-list change,
/// computed from the `main` and `merge` library graphs (excluding `primary` itself).
fn extra_library_targets(
    primary: &str,
    is_library: bool,
    lib_users: &BTreeSet<String>,
    main_graph: &LibGraph,
    merge_graph: &LibGraph,
) -> BTreeSet<String> {
    let mut extra = BTreeSet::new();
    let mut roots: BTreeSet<&str> = lib_users.iter().map(String::as_str).collect();
    if is_library {
        roots.insert(primary);
    }
    for lib in lib_users {
        extra.insert(lib.clone());
    }
    for root in roots {
        extra.extend(main_graph.transitive_users(root));
        extra.extend(merge_graph.transitive_users(root));
    }
    extra.remove(primary);
    extra
}

/// Values sent in `base` and `tree` to `checks change` for one diff entry.
/// For `M`, equal or missing texts (e.g. a mode-only change) fall back to distinct
/// placeholders so `checks change` still sees the path as changed.
fn confirm_pair<'a>(
    status: &str,
    before: Option<&'a str>,
    after: Option<&'a str>,
) -> (Option<&'a str>, Option<&'a str>) {
    match status {
        "A" => (None, Some(after.unwrap_or("after"))),
        "D" => (Some(before.unwrap_or("before")), None),
        "M" => match (before, after) {
            (Some(b), Some(a)) if b != a => (Some(b), Some(a)),
            _ => (Some("before"), Some("after")),
        },
        _ => (Some("before"), Some("after")),
    }
}

impl Source<'_> {
    /// The combined review scope can hide a different primary on one
    /// side of the merge, in particular a lock file in a kit refresh.
    pub(crate) async fn member_targets(
        &self,
        primary: &str,
        paths: &crate::tier::MemberPaths,
    ) -> Result<Vec<GateUnit>> {
        let rows = plan::rows(self.file, self.repo);
        member_scope(self.repo, rows, primary, paths)?;
        let branch = plan::choose(self.repo, rows, &paths.branch)?;
        if !branch.lib_users.is_empty() {
            self.check_lib_user_edits(primary, &branch.lib_users, &paths.fork, &self.staged.head)
                .await?;
        }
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
        let mut diff_cache = None;
        let (is_library, lib_users) = if plan::whole(rows) || !plan::is_unit(primary) {
            (false, BTreeSet::new())
        } else {
            let entries = self
                .diff_entries(&self.staged.main, &self.staged.merge)
                .await?;
            let paths: BTreeSet<String> = entries.iter().map(|(_, p)| p.clone()).collect();
            diff_cache = Some(entries);
            if paths.is_empty() {
                let libs = self
                    .ws
                    .lib_manifests(&self.staged.merge, "libs/ in the merge", &[])
                    .await?;
                (libs.contains_key(primary), BTreeSet::new())
            } else {
                let chosen = plan::choose(self.repo, rows, &paths)?;
                if chosen.primary != primary {
                    let why = format!(
                        "the merge is a change of {}, and the branch one of {primary}",
                        chosen.primary
                    );
                    return Err(blocked(why));
                }
                (chosen.is_library, chosen.lib_users)
            }
        };
        match self.checks {
            _ if plan::whole(rows) => {}
            Some(program) => {
                let entries = match diff_cache {
                    Some(entries) => entries,
                    None => {
                        self.diff_entries(&self.staged.main, &self.staged.merge)
                            .await?
                    }
                };
                self.confirm_entries(
                    program,
                    primary,
                    &self.staged.main,
                    &self.staged.merge,
                    &entries,
                )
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
        if !lib_users.is_empty() {
            self.check_lib_user_edits(primary, &lib_users, &self.staged.main, &self.staged.merge)
                .await?;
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
            let platforms = if is_library {
                self.own_lib_platforms(primary).await?
            } else {
                self.own_platforms(primary).await?
            };
            covers(&changed, needed(&platforms).iter().map(String::as_str))?;
        }
        let mut targets = vec![changed];
        if primary == KIT {
            for (unit, platforms) in self.units(rows).await? {
                let row = self.row(&unit)?;
                covers(&row, needed(&platforms).iter().map(String::as_str))?;
                targets.push(row);
            }
        } else if is_library || !lib_users.is_empty() {
            for row in self
                .library_targets(primary, is_library, &lib_users, &defaults)
                .await?
            {
                targets.push(row);
            }
        }
        if targets.iter().any(|target| target.unit == RELEASE) {
            let list = blob(self.ws, &self.staged.merge, RELEASE_LIST).await?;
            packs_nothing(list.as_deref())?;
        }
        Ok(targets)
    }

    async fn check_lib_user_edits(
        &self,
        primary: &str,
        lib_users: &BTreeSet<String>,
        from: &str,
        to: &str,
    ) -> Result<()> {
        for lib in lib_users {
            let files = [from, to].map(|at| format!("{at}:libs/{lib}/lib.toml"));
            let found = self.ws.texts(&files).await?;
            let [before, after] = found.as_slice() else {
                anyhow::bail!("incomplete lib.toml texts for {lib}");
            };
            only_own_user_change(primary, lib, before.as_deref(), after.as_deref())?;
        }
        Ok(())
    }

    async fn library_targets(
        &self,
        primary: &str,
        is_library: bool,
        lib_users: &BTreeSet<String>,
        defaults: &BTreeSet<String>,
    ) -> Result<Vec<GateUnit>> {
        let Staged { main, merge, .. } = self.staged;
        let main_graph = LibGraph::read(self.ws, main, "libs/ in main").await?;
        let merge_graph = LibGraph::read(self.ws, merge, "libs/ in the merge").await?;
        let units_merge: BTreeSet<String> = self
            .ws
            .unit_manifests(merge, "units/ in the merge", &["unit.toml"])
            .await?
            .into_iter()
            .filter(|(_, files)| files.contains("unit.toml"))
            .map(|(unit, _)| unit)
            .collect();
        let units_main: BTreeSet<String> = self
            .ws
            .unit_manifests(main, "units/ in main", &["unit.toml"])
            .await?
            .into_iter()
            .filter(|(_, files)| files.contains("unit.toml"))
            .map(|(unit, _)| unit)
            .collect();
        main_graph.check_no_unit_collision(&units_main)?;
        merge_graph.check_no_unit_collision(&units_merge)?;
        if is_library && (units_main.contains(primary) || units_merge.contains(primary)) {
            return Err(fails(
                1,
                format!("units/ and libs/ share a name, which is forbidden: {primary}"),
            ));
        }
        let extra =
            extra_library_targets(primary, is_library, lib_users, &main_graph, &merge_graph);
        let needed = |platforms: &[String]| -> BTreeSet<String> {
            platforms
                .iter()
                .filter(|p| defaults.contains(*p))
                .cloned()
                .collect()
        };
        let mut out = Vec::with_capacity(extra.len());
        for target in extra {
            let is_lib_target =
                main_graph.libs.contains_key(&target) || merge_graph.libs.contains_key(&target);
            let is_unit_target = units_main.contains(&target) || units_merge.contains(&target);
            if is_lib_target && is_unit_target {
                return Err(fails(
                    1,
                    format!("units/ and libs/ share a name, which is forbidden: {target}"),
                ));
            }
            if !is_lib_target && !is_unit_target {
                return Err(fails(
                    1,
                    format!("a library lists user {target}, which is neither a unit nor a library"),
                ));
            }
            let row = self.row(&target)?;
            if !defaults.is_empty() {
                let platforms = if is_lib_target {
                    self.own_lib_platforms(&target).await?
                } else {
                    self.own_platforms(&target).await?
                };
                covers(&row, needed(&platforms).iter().map(String::as_str))?;
            }
            out.push(row);
        }
        Ok(out)
    }

    /// The platforms of a changed unit, by its manifests on main and in the
    /// merge: the change cannot drop one, and one that it adds counts at once.
    async fn own_platforms(&self, unit: &str) -> Result<Vec<String>> {
        let Staged { main, merge, .. } = self.staged;
        let files = [main, merge].map(|at| format!("{at}:units/{unit}/unit.toml"));
        let found = self.ws.texts(&files).await?;
        either(unit, &found)
    }

    /// The platforms of a library, by its `lib.toml` on main and in the merge.
    async fn own_lib_platforms(&self, lib: &str) -> Result<Vec<String>> {
        let Staged { main, merge, .. } = self.staged;
        let files = [main, merge].map(|at| format!("{at}:libs/{lib}/lib.toml"));
        let found = self.ws.texts(&files).await?;
        either_lib(lib, &found)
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

    async fn diff_entries(&self, from: &str, to: &str) -> Result<Vec<(String, String)>> {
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
        let mut entries = Vec::new();
        let mut fields = list.split_terminator('\0');
        while let Some(status) = fields.next() {
            let path = fields.next().context("incomplete Git paths")?;
            ensure!(matches!(status, "A" | "D" | "M" | "T"), "invalid Git diff");
            entries.push((status.to_owned(), path.to_owned()));
        }
        Ok(entries)
    }

    /// The installed `checks` has to see the areas that the lander sees in the
    /// exact merge. It is asked as the builder asks it (units/builder/src/lane).
    async fn confirm(&self, program: &Path, primary: &str, from: &str, to: &str) -> Result<()> {
        let entries = self.diff_entries(from, to).await?;
        self.confirm_entries(program, primary, from, to, &entries)
            .await
    }

    async fn confirm_entries(
        &self,
        program: &Path,
        primary: &str,
        from: &str,
        to: &str,
        entries: &[(String, String)],
    ) -> Result<()> {
        // A renamed file is in both trees, under each name once. For `libs/<name>/lib.toml`
        // we send the real texts so `checks change` can verify the user-list-only exception;
        // every other path needs only to differ between the two sides.
        let mut lib_specs = Vec::new();
        for (status, path) in entries {
            if plan::lib_manifest(path).is_some() && status != "T" {
                if status != "A" {
                    lib_specs.push((false, path.as_str(), format!("{from}:{path}")));
                }
                if status != "D" {
                    lib_specs.push((true, path.as_str(), format!("{to}:{path}")));
                }
            }
        }
        let mut lib_texts: BTreeMap<(bool, &str), String> = BTreeMap::new();
        if !lib_specs.is_empty() {
            let names: Vec<String> = lib_specs.iter().map(|(_, _, spec)| spec.clone()).collect();
            let mut texts = Vec::with_capacity(names.len());
            for group in names.chunks(SURE_BATCH) {
                texts.extend(self.ws.texts(group).await?);
            }
            for ((is_after, path, _), text) in lib_specs.into_iter().zip(texts) {
                if let Some(text) = text {
                    lib_texts.insert((is_after, path), text);
                }
            }
        }
        let (mut base, mut tree) = (json!({}), json!({}));
        let mut areas = BTreeSet::new();
        let mut paths = BTreeSet::new();
        for (status, path) in entries {
            let before = lib_texts.get(&(false, path.as_str())).map(String::as_str);
            let after = lib_texts.get(&(true, path.as_str())).map(String::as_str);
            let (base_val, tree_val) = confirm_pair(status, before, after);
            if let Some(text) = base_val {
                base[path.as_str()] = text.into();
            }
            if let Some(text) = tree_val {
                tree[path.as_str()] = text.into();
            }
            areas.insert(area(path));
            paths.insert(path.clone());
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
        if !areas_agree(primary, &areas, &paths) {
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
        let libs: BTreeSet<String> = self
            .ws
            .lib_manifests(&self.staged.merge, "libs/ in the merge", &[])
            .await?
            .into_keys()
            .collect();
        whole_with_libs(&there, &libs, rows)?;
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

    #[test]
    fn libraries_have_areas_agree_with_confirm_and_do_not_break_kit_inventory() {
        assert_eq!(area("libs/recipe/src/lib.rs"), "libs/recipe");
        assert_eq!(area("libs/recipe/lib.toml"), "libs/recipe");
        assert_eq!(area("libs/README.md"), "other");
        assert_eq!(area("libs"), "other");

        let set = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<BTreeSet<_>>();
        // Plain library change.
        assert!(areas_agree(
            "recipe",
            &set(&["libs/recipe"]),
            &set(&["libs/recipe/src/lib.rs"])
        ));
        // Unit editing provider's `lib.toml`.
        assert!(areas_agree(
            "builder",
            &set(&["units/builder", "libs/recipe"]),
            &set(&["units/builder/Cargo.toml", "libs/recipe/lib.toml"])
        ));
        // Library editing another library's `lib.toml`.
        assert!(areas_agree(
            "engine",
            &set(&["libs/engine", "libs/recipe"]),
            &set(&["libs/engine/Cargo.toml", "libs/recipe/lib.toml"])
        ));
        // Refused: provider touched non-`lib.toml` file, or unit and library share a name.
        assert!(!areas_agree(
            "builder",
            &set(&["units/builder", "libs/recipe"]),
            &set(&["units/builder/Cargo.toml", "libs/recipe/src/lib.rs"])
        ));
        assert!(!areas_agree(
            "recipe",
            &set(&["units/recipe", "libs/recipe"]),
            &set(&["units/recipe/Cargo.toml", "libs/recipe/lib.toml"])
        ));
        assert!(!areas_agree(
            "kit",
            &set(&["libs/recipe"]),
            &set(&["libs/recipe/lib.toml"])
        ));

        // Kit inventory allows rows in `landing.toml` for libraries under `libs/`.
        let row = json!({"verdicts":["linux-x86_64"]});
        let rows = json!({
            "cap": row, "tree": row, "recipe": row,
            "kit": row, "contracts": row, "repository": row
        });
        let tree = BTreeMap::from([
            ("cap".into(), set(&MANIFESTS)),
            ("tree".into(), set(&MANIFESTS)),
        ]);
        whole_with_libs(&tree, &set(&["recipe"]), &rows).unwrap();
        // Without `recipe` in `libs/`, it is still flagged as a stale row.
        assert!(whole_with_libs(&tree, &BTreeSet::new(), &rows).is_err());
        // Name collision between `units/` and `libs/` is refused.
        let e = whole_with_libs(&tree, &set(&["cap"]), &rows).unwrap_err();
        assert!(e.to_string().contains("share a name"), "{e}");
    }

    #[test]
    fn transitive_library_targets_cover_users_to_the_end_across_main_and_merge() {
        let make = |rows: &[(&str, &[&str])]| -> LibGraph {
            let mut libs = BTreeMap::new();
            for (name, users) in rows {
                let us = users
                    .iter()
                    .map(|u| format!("'{u}'"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let text = format!(
                    "name='{name}'\njob='Shared {name}.'\nplatforms=['linux-x86_64']\nusers=[{us}]\n"
                );
                libs.insert(
                    (*name).to_owned(),
                    crate::libs::parse_lib_manifest(name, Some(&text)).unwrap(),
                );
            }
            LibGraph { libs }
        };
        let set = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<BTreeSet<_>>();
        let main = make(&[
            ("recipe", &["checks", "engine"]),
            ("engine", &["builder", "tester"]),
        ]);
        let merge_add_unit = make(&[
            ("recipe", &["checks", "engine", "roles"]),
            ("engine", &["builder", "tester"]),
        ]);
        let merge_drop_user = make(&[("recipe", &["checks"]), ("engine", &["builder", "tester"])]);

        // Direct library change gates every transitive user.
        assert_eq!(
            extra_library_targets("recipe", true, &BTreeSet::new(), &main, &main),
            set(&["builder", "checks", "engine", "tester"])
        );
        // Dropping a user in the merge does not let a library change skip gating it.
        assert_eq!(
            extra_library_targets("recipe", true, &BTreeSet::new(), &main, &merge_drop_user),
            set(&["builder", "checks", "engine", "tester"])
        );
        // Unit adding itself to `libs/recipe/lib.toml` gates `recipe` and all its transitive users.
        assert_eq!(
            extra_library_targets("roles", false, &set(&["recipe"]), &main, &merge_add_unit),
            set(&["builder", "checks", "engine", "recipe", "tester"])
        );
        // Library `capcall` (used by `cli`) adding itself to `libs/recipe/lib.toml` gates both
        // libraries and the transitive users of each.
        let main_two = make(&[("recipe", &["checks"]), ("capcall", &["cli"])]);
        let merge_two = make(&[("recipe", &["checks", "capcall"]), ("capcall", &["cli"])]);
        assert_eq!(
            extra_library_targets("capcall", true, &set(&["recipe"]), &main_two, &merge_two),
            set(&["checks", "cli", "recipe"])
        );
    }

    #[test]
    fn confirm_pair_keeps_mode_only_lib_manifest_visible_to_checks() {
        let same = "name='recipe'\n";
        assert_eq!(
            confirm_pair("M", Some(same), Some(same)),
            (Some("before"), Some("after"))
        );
        assert_eq!(
            confirm_pair("M", Some("a"), Some("b")),
            (Some("a"), Some("b"))
        );
        assert_eq!(
            confirm_pair("M", Some("a"), None),
            (Some("before"), Some("after"))
        );
        assert_eq!(confirm_pair("A", None, Some("a")), (None, Some("a")));
        assert_eq!(confirm_pair("A", None, None), (None, Some("after")));
        assert_eq!(confirm_pair("D", Some("a"), None), (Some("a"), None));
        assert_eq!(confirm_pair("D", None, None), (Some("before"), None));
        assert_eq!(
            confirm_pair("T", Some(same), Some(same)),
            (Some("before"), Some("after"))
        );
    }
}
