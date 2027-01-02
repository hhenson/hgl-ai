//! Derive the unit gate from the destination and each link, independently
//! of the list in the mark. No checkout, recipe or program from the push runs.
use super::{Member, Pass, Train, plan};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

mod objects;
pub(super) use objects::Objects;
#[cfg(test)]
mod tests;

type Names = BTreeSet<String>;
type Files = BTreeMap<String, (String, String)>;
const BOTH: [&str; 2] = ["linux-x86_64", "macos-arm64"];

pub(super) struct RepositoryGate {
    pub platforms: Names,
    pub recipes_changed: bool,
    /// For v9, one release run for each platform beside those it reuses.
    /// Older marks may bind more than one.
    pub one_run: bool,
    pub root: plan::Root,
}

#[derive(Deserialize)]
pub(in crate::receiver) struct Gate {
    #[serde(default)]
    verdicts: Vec<String>,
    #[serde(default)]
    units: BTreeMap<String, Row>,
    #[serde(default)]
    owner_bar: bool,
    #[serde(default)]
    bar: Option<String>,
    #[serde(default)]
    signoff_paths: Vec<String>,
    #[serde(default)]
    read_paths: Vec<String>,
    #[serde(default)]
    followed: bool,
    pub(in crate::receiver) owner_question_labels: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Row {
    verdicts: Vec<String>,
    #[serde(default)]
    left_out: Vec<String>,
    paths: Option<Vec<String>>,
}

pub(super) struct Change {
    paths: Names,
    regular_edits: bool,
}

pub(super) trait Source {
    fn merge(&self, member: &Member, parent: &str) -> Result<String>;
    fn fork(&self, parent: &str, head: &str) -> Result<String>;
    fn paths(&self, from: &str, to: &str) -> Result<Change>;
    fn inventory(&self, at: &str) -> Result<Names>;
    fn manifest(&self, at: &str, unit: &str, whole: bool) -> Result<Option<String>>;
    fn files_below(&self, at: &str, dir: &str) -> Result<Files>;
    fn file(&self, at: &str, path: &str) -> Result<String>;
    fn release(&self, at: &str) -> Result<String>;
}

fn concrete(name: &str) -> bool {
    !matches!(name, "repository" | "kit" | "contracts")
}

fn unit_name(name: &str) -> bool {
    name.len() <= 32
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        && concrete(name)
}

fn platform(name: &str) -> &str {
    match name {
        "linux" => "linux-x86_64",
        "mac" | "macos" => "macos-arm64",
        "windows" => "windows-x86_64",
        other => other,
    }
}

/// Validate even the fields that do not select a target. Do not include
/// untrusted file contents or TOML parser excerpts in a refusal.
fn checked(text: &str, schema: &str) -> Result<Value> {
    let value = toml::from_str(text).ok().context("invalid gate TOML")?;
    ensure!(crate::schema::accepts(schema, &value), "invalid {schema}");
    Ok(value)
}

pub(in crate::receiver) fn destination(dir: &Path) -> Result<&str> {
    // facts::bind checks this canonical directory against the destination
    // repository ID under lock. Forge stores its name in lower case.
    dir.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".git"))
        .context("missing destination name")
}

impl Gate {
    pub(super) fn read(dir: &Path, file: &Path, digest: &str) -> Result<(String, Self)> {
        let (repo, gate) = Self::settings(dir, file, digest)?;
        ensure!(
            gate.units.keys().any(|u| u != "repository"),
            "expected a served repository with units"
        );
        Ok((repo, gate))
    }

    pub(in crate::receiver) fn settings(
        dir: &Path,
        file: &Path,
        digest: &str,
    ) -> Result<(String, Self)> {
        let name = destination(dir)?;
        let bytes = super::super::checked_settings(digest, file)?;
        let settings = checked(std::str::from_utf8(&bytes)?, "file.lander.landing.v1")?;
        let mut matches = settings["github"]["gate"]
            .as_object()
            .context("missing gates")?
            .iter()
            .filter(|(repo, _)| repo.eq_ignore_ascii_case(name));
        let (repo, row) = matches.next().context("missing destination gate")?;
        ensure!(matches.next().is_none(), "ambiguous destination gate");
        let gate: Gate = serde_json::from_value(row.clone())
            .ok()
            .context("invalid destination gate")?;
        ensure!(!gate.followed, "cannot land in a followed repository");
        Ok((repo.clone(), gate))
    }

    /// Check settings and each merge independently. A later member can
    /// undo a path change without undoing its review dependencies.
    pub(super) fn scoped(
        dir: &Path,
        cfg: &crate::receiver::Config,
        main: &crate::receiver::Update,
        land: &super::Landing,
        tasks: &mut crate::receiver::hub::Tasks,
    ) -> Result<Option<RepositoryGate>> {
        let (digest, bounds) = land.evidence().context("missing scoped evidence")?;
        let file = cfg
            .landing_settings
            .as_deref()
            .context("scoped landing requires local settings")?;
        let (repo, gate) = Self::settings(dir, file, digest)?;
        if let Some(proof) = &mut tasks.compile {
            // The mark may spell the name in another case. Recipes, rules and
            // evidence have the one of the settings.
            proof.repo = repo;
        }
        let units = gate.units.keys().any(|u| u != "repository");
        ensure!(
            !tasks.tested()
                || units
                    == tasks
                        .compile
                        .as_ref()
                        .map_or_else(|| matches!(land, super::Landing::Units(..)), |c| c.units()),
            "wrong gate for protected settings"
        );
        let mut required = if units || !tasks.tested() {
            None
        } else {
            let text = Objects(cfg).file(&main.new, "tests.toml")?;
            let stacked = matches!(land, super::Landing::Train(t) if t.members.len() > 1);
            let mut root = plan::Root::repository(&text, stacked)?;
            root.observe(&Objects(cfg).paths(&main.old, &main.new)?.paths)?;
            Some(RepositoryGate {
                platforms: gate.repository_platforms()?,
                recipes_changed: false,
                one_run: tasks.group_of_one,
                root,
            })
        };
        let architect = gate.owner_bar && gate.bar.as_deref() != Some("owner");

        let mut check =
            |parent: &str, head: &str, merge: &str, member: Option<&Value>| -> Result<()> {
                let bound =
                    |need, subject| crate::receiver::flow::bound(member, need, bounds, subject);
                let due = |name| member.is_none_or(|m| crate::receiver::flow::needs(m, name));
                if required.is_none() && !due("reviewed") && !due("signed") {
                    return Ok(());
                }
                let change = Objects(cfg).paths(parent, merge)?;
                if let Some(repository) = &mut required {
                    let fork = Objects(cfg).fork(parent, head)?;
                    let branch = Objects(cfg).paths(&fork, head)?;
                    for paths in [&branch.paths, &change.paths] {
                        gate.repository_paths(paths)?;
                        if matches!(land, super::Landing::Train(_)) {
                            repository.root.observe(paths)?;
                        }
                        repository.recipes_changed |=
                            paths.contains("recipe.toml") || paths.contains("tests.toml");
                    }
                }
                let touches = |prefixes: &[String]| {
                    change
                        .paths
                        .iter()
                        .any(|p| prefixes.iter().any(|prefix| p.starts_with(prefix)))
                };
                let designer = due("reviewed")
                    && (touches(&gate.read_paths)
                        || (units && change.paths.iter().any(|p| p.starts_with("contracts/"))));
                if designer {
                    ensure!(
                        bound("reviewed", "evt.roles.done")
                            && bound("reviewed", "evt.coordinator.decision"),
                        "missing designer evidence"
                    );
                    ensure!(
                        bound("reviewed", "evt.roles.blocked"),
                        "missing objection bound"
                    );
                }
                if due("signed")
                    && architect
                    && (gate.signoff_paths.is_empty() || touches(&gate.signoff_paths))
                {
                    ensure!(
                        bound("signed", "evt.roles.blocked"),
                        "missing objection bound"
                    );
                }
                Ok(())
            };
        match land {
            super::Landing::Single(single) => check(&main.old, &single.head, &main.new, None)?,
            super::Landing::Train(t) | super::Landing::Units(t, _) => {
                let mut parent = main.old.as_str();
                for (i, m) in t.members.iter().enumerate() {
                    check(
                        parent,
                        &m.head,
                        &m.merge,
                        tasks.flow.as_ref().map(|l| &l["members"][i]),
                    )?;
                    parent = &m.merge;
                }
            }
        }
        if let Some(proof) = &mut tasks.compile {
            let super::Landing::Train(train) = land else {
                anyhow::bail!("expected a compile train");
            };
            let targets = if let Some(repository) = &required {
                proof.nightly = repository.root.nightly;
                repository
                    .platforms
                    .iter()
                    .map(|p| ("repository".into(), p.clone()))
                    .collect()
            } else {
                let mut root = if proof.has_repository() {
                    plan::Root::repository(
                        &Objects(cfg).file(&train.tip, "tests.toml")?,
                        train.members.len() > 1,
                    )?
                } else {
                    plan::Root::default()
                };
                let targets = gate.targets(train, &Objects(cfg), &mut root)?;
                proof.nightly = root.nightly;
                targets
            };
            proof.targets(targets)?;
        }
        Ok(required)
    }

    fn repository_platforms(&self) -> Result<Names> {
        ensure!(self.units.len() == 1, "expected one repository gate");
        self.row("repository")
    }

    fn repository_paths(&self, paths: &Names) -> Result<()> {
        let row = self
            .units
            .get("repository")
            .context("missing repository gate")?;
        ensure!(
            !paths.is_empty()
                && paths
                    .iter()
                    .all(|path| row.paths.as_ref().is_none_or(|prefixes| prefixes
                        .iter()
                        .any(|p| !p.is_empty() && path.starts_with(p)))),
            "empty or uncovered repository change"
        );
        Ok(())
    }

    /// A dependency refresh may also update the lock files of the units.
    /// Other moves across scopes, including a rename, are refused.
    fn primary<'a>(&self, change: &'a Change) -> Result<&'a str> {
        let paths = &change.paths;
        let dependency = |p: &str| matches!(p, "kit/Cargo.toml" | "kit/Cargo.lock");
        let lock = |p: &str| {
            p.strip_prefix("units/")
                .and_then(|p| p.strip_suffix("/Cargo.lock"))
                .is_some_and(unit_name)
        };
        if change.regular_edits
            && paths.iter().any(|p| dependency(p))
            && paths.iter().all(|p| dependency(p) || lock(p))
        {
            return Ok("kit");
        }
        let mut primary = None;
        for path in paths {
            let mut parts = path.splitn(3, '/');
            let unit = match (parts.next(), parts.next(), parts.next()) {
                (Some("units"), Some(unit), Some(_)) => {
                    ensure!(unit_name(unit), "invalid or reserved unit directory");
                    unit
                }
                (Some(area @ ("kit" | "contracts")), Some(_), _) => area,
                _ => {
                    let row = self
                        .units
                        .get("repository")
                        .context("uncovered repository path")?;
                    ensure!(
                        row.paths.as_ref().is_none_or(|paths| paths
                            .iter()
                            .any(|p| !p.is_empty() && path.starts_with(p))),
                        "uncovered repository path"
                    );
                    "repository"
                }
            };
            ensure!(
                primary.replace(unit).is_none_or(|old| old == unit),
                "member crosses units"
            );
        }
        primary.context("empty train member")
    }

    fn row(&self, unit: &str) -> Result<Names> {
        let row = self
            .units
            .get(unit)
            .with_context(|| format!("missing gate row for {unit}"))?;
        let platforms: Names = row.verdicts.iter().cloned().collect();
        ensure!(
            row.left_out.is_empty()
                && !platforms.is_empty()
                && platforms.len() == row.verdicts.len(),
            "incomplete or repeated platforms for {unit}"
        );
        if matches!(unit, "kit" | "contracts") {
            ensure!(
                BOTH.iter().all(|p| platforms.contains(*p)),
                "incomplete area gate"
            );
        }
        Ok(platforms)
    }

    fn check_manifest(
        &self,
        src: &impl Source,
        unit: &str,
        platforms: &Names,
        pair: [&str; 2],
        whole: bool,
    ) -> Result<()> {
        #[derive(Deserialize)]
        struct Manifest {
            name: String,
            platforms: Vec<String>,
        }
        let mut seen = false;
        for at in pair {
            let Some(text) = src.manifest(at, unit, whole)? else {
                ensure!(!whole, "missing kit member manifest");
                continue;
            };
            let m: Manifest = serde_json::from_value(checked(&text, "file.unit.v1")?)
                .ok()
                .context("unreadable unit manifest")?;
            ensure!(
                m.name == unit && !m.platforms.is_empty(),
                "invalid unit manifest"
            );
            for p in m.platforms {
                ensure!(
                    !self.verdicts.iter().any(|v| platform(v) == p) || platforms.contains(&p),
                    "the gate row of {unit} lacks a manifest platform"
                );
            }
            seen = true;
        }
        ensure!(seen, "no manifest for {unit}");
        Ok(())
    }

    /// Apply the single-change checks before taking the union. A later
    /// revert cannot erase a member or a platform it added.
    pub(super) fn verify(
        &self,
        train: &Train,
        gate: &[Pass],
        src: &impl Source,
    ) -> Result<plan::Root> {
        let mut root = plan::Root::read(src, train, gate)?;
        let mut required = self.targets(train, src, &mut root)?;
        ensure!(
            gate.len() == required.len()
                && gate
                    .iter()
                    .all(|pass| required.remove(&(pass.unit.clone(), pass.platform.clone()))),
            "unit gate differs from the required targets"
        );
        Ok(root)
    }

    fn targets(
        &self,
        train: &Train,
        src: &impl Source,
        root: &mut plan::Root,
    ) -> Result<BTreeSet<(String, String)>> {
        let mut required = BTreeSet::new();
        let mut parent = train.base.as_str();
        for m in &train.members {
            let fork = src.fork(parent, &m.head)?;
            let branch = src.paths(&fork, &m.head)?;
            let merged = src.paths(parent, &m.merge)?;
            let primary = self.primary(&branch)?;
            ensure!(
                self.primary(&merged)? == primary,
                "member changes unit on merge"
            );
            root.observe(&branch.paths)?;
            root.observe(&merged.paths)?;
            let mut targets = vec![primary];
            if primary == "kit" {
                let expected: Names = self.units.keys().filter(|u| concrete(u)).cloned().collect();
                ensure!(
                    !expected.is_empty()
                        && src.inventory(parent)? == expected
                        && src.inventory(&m.merge)? == expected,
                    "kit inventory differs from gate rows"
                );
                targets.extend(
                    self.units
                        .keys()
                        .filter(|u| concrete(u))
                        .map(String::as_str),
                );
            }
            for unit in targets {
                let platforms = self.row(unit)?;
                if concrete(unit) {
                    self.check_manifest(
                        src,
                        unit,
                        &platforms,
                        [parent, &m.merge],
                        primary == "kit",
                    )?;
                }
                if unit == "release" {
                    no_packed_inputs(&src.release(&m.merge)?)?;
                }
                required.extend(platforms.into_iter().map(|p| (unit.to_owned(), p)));
            }
            parent = &m.merge;
        }
        Ok(required)
    }
}

/// Packed release inputs have no gate plan yet (#4358).
fn no_packed_inputs(text: &str) -> Result<()> {
    #[derive(Deserialize)]
    struct List {
        release: Vec<Release>,
    }
    #[derive(Deserialize)]
    struct Release {
        #[serde(default)]
        platform: Vec<Platform>,
    }
    #[derive(Deserialize)]
    struct Platform {
        #[serde(default)]
        units: Vec<String>,
    }
    let list: List = serde_json::from_value(checked(text, "file.release.release.v1")?)
        .ok()
        .context("invalid release list")?;
    ensure!(
        list.release
            .iter()
            .flat_map(|r| &r.platform)
            .all(|p| p.units.is_empty()),
        "unplanned packed release inputs"
    );
    Ok(())
}
