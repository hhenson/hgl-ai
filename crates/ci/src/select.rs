//! Choose the workspace test harnesses an iteration build runs (hgl-ai#1698).
//!
//! The build driver gives `HGL_AI_CHANGED_PATHS` only to a step of an iteration build
//! whose own recipe path filter matched against the exact base; never to a gate build.
//! The runner still builds every harness with the full suite's command, so features and
//! binaries are the full suite's, and then runs those of:
//! - each package owning a changed path, and each package whose sources compile in a
//!   file of one (`include_str!("../../console/...")`);
//! - every package depending on one of those, through any kind of dependency;
//! - each package whose sources otherwise name a changed package's directory
//!   (`../seats/fixtures`, `crates/roles/src/prompt`), and each one walking up from its
//!   manifest directory with `.parent()`: their tests read those files as they run.
//!
//! A changed manifest, lockfile, Cargo configuration, toolchain file or build script,
//! or a path outside every workspace package, runs the full suite. The names are found
//! by reading the sources, not proven: the gate's full suite stays the proof.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use crate::common::normalize_path;
use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::Deserialize;

pub(crate) const CHANGED_ENV: &str = "HGL_AI_CHANGED_PATHS";
/// Every changed path, from the same comparison, outside the step's filter too.
pub(crate) const CHANGED_ALL_ENV: &str = "HGL_AI_CHANGED_ALL";

/// A child of the runner. The selection is the runner's alone: no build, list, harness
/// or doctest it starts sees it, so each runs as in the full suite (r23).
pub(crate) fn child(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    command.env_remove(CHANGED_ENV).env_remove(CHANGED_ALL_ENV);
    command
}

/// Names that change what Cargo builds for more than their own package.
const WIDE_NAMES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain",
    "rust-toolchain.toml",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Member {
    pub id: String,
    pub name: String,
    /// The manifest directory, relative to the workspace root with `/` separators.
    pub dir: String,
    /// Members this one depends on (normal, dev or build), by index.
    pub deps: BTreeSet<usize>,
    /// Build scripts, relative to the workspace root.
    pub build_scripts: BTreeSet<String>,
    /// Paths of other members (files or directories, from the root) its sources compile in.
    pub includes: BTreeSet<String>,
    /// Paths of other members its sources name otherwise.
    pub reads: BTreeSet<String>,
    /// Its sources walk up from their manifest directory with `.parent()`.
    pub reads_anywhere: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    /// Run every harness, and why.
    Full(String),
    /// Run the harnesses of these members.
    Some {
        changed: BTreeSet<usize>,
        chosen: BTreeSet<usize>,
    },
}

/// Parse the changed-path list the driver passes; `None` when it is absent or empty.
pub(crate) fn changed_from(value: Option<&str>) -> Option<Vec<String>> {
    let paths: Vec<_> = value?
        .split(' ')
        .filter(|p| !p.is_empty())
        .map(String::from)
        .collect();
    (!paths.is_empty()).then_some(paths)
}

fn usable(path: &str) -> bool {
    !path.starts_with('/')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn owner(members: &[Member], path: &str) -> Option<usize> {
    members
        .iter()
        .enumerate()
        .filter(|(_, m)| m.dir.is_empty() || path.starts_with(&format!("{}/", m.dir)))
        .max_by_key(|(_, m)| m.dir.len())
        .map(|(i, _)| i)
}

/// Choose from `changed`, the paths under the step's filter. `all` is every changed path:
/// a shared input among them widens the choice even where the filter leaves it out.
pub(crate) fn choose(members: &[Member], changed: &[String], all: &[String]) -> Choice {
    for path in all.iter().chain(changed) {
        if !usable(path) {
            return Choice::Full(format!("{path}: not a plain repository path"));
        }
        let name = path.rsplit('/').next().unwrap_or(path);
        if WIDE_NAMES.contains(&name)
            || path.split('/').any(|part| part == ".cargo")
            || members.iter().any(|m| m.build_scripts.contains(path))
        {
            return Choice::Full(format!(
                "{path}: a manifest, lockfile, Cargo configuration, toolchain file or build script"
            ));
        }
    }
    let mut direct = BTreeSet::new();
    for path in changed {
        match owner(members, path) {
            Some(i) if !members[i].dir.is_empty() => {
                direct.insert(i);
            }
            _ => return Choice::Full(format!("{path}: outside every workspace package")),
        }
    }
    let under = |prefixes: &BTreeSet<String>| {
        changed.iter().any(|path| {
            prefixes
                .iter()
                .any(|prefix| path.starts_with(prefix.as_str()))
        })
    };
    let mut chosen: BTreeSet<usize> = members
        .iter()
        .enumerate()
        .filter(|(i, m)| direct.contains(i) || under(&m.includes))
        .map(|(i, _)| i)
        .collect();
    // Every dependent of a chosen member, to a fixed point.
    loop {
        let more: Vec<_> = members
            .iter()
            .enumerate()
            .filter(|(i, m)| !chosen.contains(i) && m.deps.iter().any(|d| chosen.contains(d)))
            .map(|(i, _)| i)
            .collect();
        if more.is_empty() {
            break;
        }
        chosen.extend(more);
    }
    // A test reading another package's files only needs its own harnesses run again.
    for (i, m) in members.iter().enumerate() {
        if m.reads_anywhere || under(&m.reads) {
            chosen.insert(i);
        }
    }
    Choice::Some {
        changed: direct,
        chosen,
    }
}

/// A one-line account of the choice for the step log.
pub(crate) fn describe(
    members: &[Member],
    choice: &Choice,
    harnesses: Option<(usize, usize)>,
) -> String {
    match choice {
        Choice::Full(why) => format!("test selection: full suite: {why}"),
        Choice::Some { changed, chosen } => {
            let names = |set: &BTreeSet<usize>| {
                set.iter()
                    .map(|&i| members[i].name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let added: BTreeSet<_> = chosen.difference(changed).copied().collect();
            let of = harnesses.map_or(String::new(), |(kept, all)| {
                format!("{kept} of {all} harnesses in ")
            });
            format!(
                "test selection: {of}{} of {} packages; changed: {}; with: {}",
                chosen.len(),
                members.len(),
                names(changed),
                if added.is_empty() {
                    "-".into()
                } else {
                    names(&added)
                }
            )
        }
    }
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    workspace_members: Vec<String>,
    workspace_root: PathBuf,
    resolve: Option<Resolve>,
}

#[derive(Deserialize)]
struct Resolve {
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
struct Node {
    id: String,
    features: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    manifest_path: PathBuf,
    #[serde(default)]
    dependencies: Vec<Dependency>,
    #[serde(default)]
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Dependency {
    #[serde(default)]
    path: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Target {
    kind: Vec<String>,
    src_path: PathBuf,
    #[serde(default)]
    test: bool,
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
}

fn relative(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let parts: Option<Vec<_>> = rel.components().map(|c| c.as_os_str().to_str()).collect();
    Some(parts?.join("/"))
}

fn metadata(root: &Path, resolve: bool) -> Result<Metadata> {
    let mut cargo = child("cargo");
    cargo
        .current_dir(root)
        .args(["metadata", "--format-version", "1"]);
    if !resolve || root.join("Cargo.lock").exists() {
        cargo.arg("--locked");
    }
    if resolve {
        let host = child("rustc")
            .current_dir(root)
            .args(["--print", "host-tuple"])
            .output()?;
        anyhow::ensure!(host.status.success(), "rustc --print host-tuple failed");
        cargo.args([
            "--filter-platform",
            std::str::from_utf8(&host.stdout)?.trim(),
        ]);
    } else {
        cargo.arg("--no-deps");
    }
    let out = cargo.output().context("start cargo metadata")?;
    if !out.status.success() {
        bail!("cargo metadata: {}", out.status);
    }
    serde_json::from_slice(&out.stdout).context("read cargo metadata")
}

pub(crate) fn package_dirs(root: &Path) -> Result<BTreeMap<String, String>> {
    let meta = metadata(root, false)?;
    meta.packages
        .into_iter()
        .map(|p| {
            let parent = p
                .manifest_path
                .parent()
                .context("missing manifest directory")?;
            let dir =
                relative(&meta.workspace_root, parent).context("package outside workspace")?;
            Ok((p.name, dir))
        })
        .collect()
}

#[derive(Default)]
pub(crate) struct UnitTargets {
    pub features: BTreeSet<String>,
    pub inline: Vec<String>,
    pub binaries: Vec<String>,
}

/// Keep each package's resolved features with both kinds of test roots.
pub(crate) fn unit_test_targets(root: &Path) -> Result<Vec<UnitTargets>> {
    let meta = metadata(root, true)?;
    let resolve = meta.resolve.context("missing Cargo feature resolution")?;
    let mut roots = vec![];
    for p in meta
        .packages
        .iter()
        .filter(|p| meta.workspace_members.contains(&p.id))
    {
        let node = resolve
            .nodes
            .iter()
            .find(|n| n.id == p.id)
            .context("unresolved workspace package")?;
        let mut targets = UnitTargets {
            features: node.features.clone(),
            ..Default::default()
        };
        for t in &p.targets {
            if !t.test
                || !t
                    .required_features
                    .iter()
                    .all(|f| node.features.contains(f))
            {
                continue;
            }
            let path = relative(&meta.workspace_root, &normalize_path(&t.src_path))
                .context("test outside workspace")?;
            if t.kind.iter().any(|k| k == "test") {
                targets.binaries.push(path);
            } else {
                targets.inline.push(path);
            }
        }
        roots.push(targets);
    }
    Ok(roots)
}

/// The workspace members from `cargo metadata --no-deps`, with their source reads.
pub(crate) fn load(root: &Path) -> Result<Vec<Member>> {
    let meta = metadata(root, false)?;
    let root = meta.workspace_root.canonicalize()?;
    let ids: BTreeSet<_> = meta.workspace_members.iter().collect();
    let packages: Vec<_> = meta
        .packages
        .iter()
        .filter(|p| ids.contains(&p.id))
        .collect();
    let mut dirs = BTreeMap::new();
    let mut members = Vec::new();
    for p in &packages {
        let dir = p
            .manifest_path
            .parent()
            .context("a manifest without a directory")?
            .canonicalize()?;
        let rel = relative(&root, &dir).context("a member outside the workspace root")?;
        dirs.insert(dir, members.len());
        let build_scripts = p
            .targets
            .iter()
            .filter(|t| t.kind.iter().any(|k| k == "custom-build"))
            .filter_map(|t| relative(&root, &t.src_path.canonicalize().ok()?))
            .collect();
        members.push(Member {
            id: p.id.clone(),
            name: p.name.clone(),
            dir: rel,
            deps: BTreeSet::new(),
            build_scripts,
            includes: BTreeSet::new(),
            reads: BTreeSet::new(),
            reads_anywhere: false,
        });
    }
    for (i, p) in packages.iter().enumerate() {
        for d in &p.dependencies {
            if let Some(j) = d
                .path
                .as_ref()
                .and_then(|path| path.canonicalize().ok())
                .and_then(|path| dirs.get(&path))
            {
                members[i].deps.insert(*j);
            }
        }
    }
    let sources: Vec<_> = members
        .iter()
        .map(|m| rust_sources(&root.join(&m.dir), &root, &members))
        .collect::<Result<_>>()?;
    scan_reads(&mut members, &sources);
    Ok(members)
}

/// Every `.rs` file under a member's directory, not under another member or `target`.
fn rust_sources(dir: &Path, root: &Path, members: &[Member]) -> Result<Vec<String>> {
    let nested: BTreeSet<_> = members.iter().map(|m| root.join(&m.dir)).collect();
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in fs::read_dir(&d).with_context(|| format!("{}", d.display()))? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                let name = entry.file_name();
                if name != "target" && name != "node_modules" && !nested.contains(&path) {
                    stack.push(path);
                }
            } else if kind.is_file() && path.extension().is_some_and(|e| e == "rs") {
                found.push(fs::read_to_string(&path).unwrap_or_default());
            }
        }
    }
    Ok(found)
}

/// Record which other members' paths each member's sources compile in or name, and which
/// walk up from their manifest directory. A path runs from the other member's directory
/// to the first character that cannot be part of a plain path, so a glob or a format
/// string names its whole leading directory.
pub(crate) fn scan_reads(members: &mut [Member], sources: &[Vec<String>]) {
    let names: BTreeMap<String, String> = members
        .iter()
        .filter_map(|m| Some((m.dir.rsplit('/').next()?.to_owned(), m.dir.clone())))
        .filter(|(name, _)| !name.is_empty())
        .collect();
    let sibling = Regex::new(r"\.\./([A-Za-z0-9_-][A-Za-z0-9_.-]*)(/[A-Za-z0-9_./-]*)?")
        .expect("a valid pattern");
    let rooted = Regex::new(r"[A-Za-z0-9_./-]+").expect("a valid pattern");
    let include =
        Regex::new(r#"include_(?:str|bytes|dir)!\(\s*"([^"]*)""#).expect("a valid pattern");
    let climbs = Regex::new(r"CARGO_MANIFEST_DIR[^;]{0,60}\.parent\(\)").expect("a valid pattern");
    let dirs: Vec<_> = members
        .iter()
        .map(|m| format!("{}/", m.dir))
        .filter(|d| d.len() > 1)
        .collect();
    let named = |text: &str| -> BTreeSet<String> {
        let mut found: BTreeSet<String> = sibling
            .captures_iter(text)
            .filter_map(|c| {
                let dir = names.get(&c[1])?;
                Some(format!("{dir}{}", c.get(2).map_or("/", |m| m.as_str())))
            })
            .collect();
        // A path from the repository root, as a walk from `../..` names it.
        for word in rooted.find_iter(text) {
            let word = word.as_str().trim_start_matches("./");
            if dirs.iter().any(|d| word.starts_with(d.as_str())) {
                found.insert(word.to_owned());
            }
        }
        found
    };
    for (i, files) in sources.iter().enumerate() {
        let own = format!("{}/", members[i].dir);
        for text in files {
            let reads = named(text);
            let includes: BTreeSet<String> = include
                .captures_iter(text)
                .flat_map(|c| named(&c[1]))
                .collect();
            members[i].reads.extend(reads);
            members[i].includes.extend(includes);
            if climbs.is_match(text) {
                members[i].reads_anywhere = true;
            }
        }
        members[i].reads.retain(|p| !p.starts_with(&own));
        members[i].includes.retain(|p| !p.starts_with(&own));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, dir: &str, deps: &[usize]) -> Member {
        Member {
            id: format!("path+file:///w/{dir}#{name}@0.1.0"),
            name: name.into(),
            dir: dir.into(),
            deps: deps.iter().copied().collect(),
            build_scripts: BTreeSet::new(),
            includes: BTreeSet::new(),
            reads: BTreeSet::new(),
            reads_anywhere: false,
        }
    }

    /// proto <- bus <- gh <- cli; console stands alone; config has a build script.
    fn workspace() -> Vec<Member> {
        let mut config = member("config", "crates/config", &[]);
        config.build_scripts.insert("crates/config/build.rs".into());
        vec![
            member("proto", "crates/proto", &[]),
            member("bus", "crates/bus", &[0]),
            member("gh", "crates/gh", &[1]),
            member("cli", "crates/cli", &[2, 4]),
            config,
            member("console", "crates/console", &[]),
        ]
    }

    /// With every changed path under the step's filter.
    fn choose1(members: &[Member], changed: &[String]) -> Choice {
        choose(members, changed, changed)
    }

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(|p| (*p).to_owned()).collect()
    }

    fn some(changed: &[usize], chosen: &[usize]) -> Choice {
        Choice::Some {
            changed: changed.iter().copied().collect(),
            chosen: chosen.iter().copied().collect(),
        }
    }

    #[test]
    fn a_changed_package_runs_with_its_dependents_only() {
        let ws = workspace();
        assert_eq!(
            choose1(&ws, &paths(&["crates/bus/src/lib.rs"])),
            some(&[1], &[1, 2, 3])
        );
        assert_eq!(
            choose1(
                &ws,
                &paths(&["crates/proto/tests/x.rs", "crates/console/web/a.ts"])
            ),
            some(&[0, 5], &[0, 1, 2, 3, 5])
        );
        assert_eq!(
            choose1(&ws, &paths(&["crates/cli/src/main.rs"])),
            some(&[3], &[3])
        );
    }

    #[test]
    fn a_change_outside_the_selection_runs_the_full_suite() {
        let ws = workspace();
        for (path, why) in [
            ("Cargo.lock", "lockfile"),
            ("Cargo.toml", "manifest"),
            ("crates/gh/Cargo.toml", "manifest"),
            (".cargo/config.toml", "Cargo configuration"),
            ("crates/gh/.cargo/config.toml", "Cargo configuration"),
            ("rust-toolchain.toml", "toolchain"),
            ("crates/config/build.rs", "build script"),
            ("build.rs", "outside every workspace package"),
            ("recipes/hgl-ai.toml", "outside every workspace package"),
            ("examples/install.toml", "outside every workspace package"),
            ("crates/README.md", "outside every workspace package"),
            ("crates/../Cargo.lock", "not a plain repository path"),
            ("/etc/passwd", "not a plain repository path"),
        ] {
            let Choice::Full(text) = choose1(&ws, &paths(&["crates/bus/src/lib.rs", path])) else {
                panic!("{path} must run the full suite");
            };
            assert!(
                text.contains(why) && text.starts_with(path),
                "{path}: {text}"
            );
        }
    }

    /// r25: a shared input the step's filter leaves out still widens the choice, alone
    /// or with a package change; a path outside the filter otherwise chooses nothing.
    #[test]
    fn a_shared_input_outside_the_filter_widens_to_the_full_suite() {
        let ws = workspace();
        let lib = paths(&["crates/bus/src/lib.rs"]);
        for shared in [
            "rust-toolchain.toml",
            "rust-toolchain",
            ".cargo/config.toml",
            "Cargo.lock",
            "crates/config/build.rs",
        ] {
            let all = paths(&["crates/bus/src/lib.rs", shared]);
            let Choice::Full(why) = choose(&ws, &lib, &all) else {
                panic!("{shared} with a package change must run the full suite");
            };
            assert!(why.starts_with(shared), "{shared}: {why}");
            assert!(
                matches!(choose(&ws, &[], &paths(&[shared])), Choice::Full(_)),
                "{shared} alone"
            );
        }
        let docs = paths(&["crates/bus/src/lib.rs", "docs/build.md"]);
        assert_eq!(choose(&ws, &lib, &docs), some(&[1], &[1, 2, 3]));
    }

    #[test]
    fn a_member_compiling_in_or_reading_a_changed_package_runs_too() {
        let mut ws = workspace();
        let sources = vec![
            vec![],
            vec![],
            // gh reads a file of cli, which depends on gh (hgl-ai's conformance tests).
            vec![r#"let src = production("../cli/src/cmd/bridge.rs");"#.into()],
            vec![],
            vec![r#"include_str!("../../console/web/src/hub.ts")"#.into()],
            vec![r#"include_str!("../fixtures/own.json"); "../../x""#.into()],
        ];
        // A path named from the repository root after climbing there (FORGE-19's walk).
        let mut root = workspace();
        let walk = r#"let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            for dir in ["skill", "crates/console/src"] {}"#;
        scan_reads(
            &mut root,
            &[vec![], vec![walk.into()], vec![], vec![], vec![], vec![]],
        );
        assert_eq!(root[1].reads, BTreeSet::from(["crates/console/src".into()]));
        assert!(root[1].includes.is_empty() && !root[1].reads_anywhere);
        // A test reading console's files runs again; the reader's dependents need not.
        assert_eq!(
            choose1(&root, &paths(&["crates/console/src/lib.rs"])),
            some(&[5], &[1, 5])
        );
        assert_eq!(
            choose1(&root, &paths(&["crates/console/web/a.ts"])),
            some(&[5], &[5])
        );
        scan_reads(&mut ws, &sources);
        assert_eq!(
            ws[2].reads,
            BTreeSet::from(["crates/cli/src/cmd/bridge.rs".into()])
        );
        assert!(ws[2].includes.is_empty());
        let hub = BTreeSet::from(["crates/console/web/src/hub.ts".to_owned()]);
        assert_eq!(ws[4].reads, hub);
        // Compiled in: config's dependents change with console's file.
        assert_eq!(ws[4].includes, hub);
        assert!(ws[5].reads.is_empty() && ws[5].includes.is_empty());
        assert_eq!(
            choose1(&ws, &paths(&["crates/cli/src/cmd/bridge.rs"])),
            some(&[3], &[2, 3])
        );
        assert_eq!(
            choose1(&ws, &paths(&["crates/console/web/src/hub.ts"])),
            some(&[5], &[3, 4, 5])
        );
        // Console's other files reach neither config nor its dependents.
        assert_eq!(
            choose1(&ws, &paths(&["crates/console/src/lib.rs"])),
            some(&[5], &[5])
        );
        let walker = r#"let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();"#;
        scan_reads(
            &mut ws,
            &[vec![], vec![walker.into()], vec![], vec![], vec![], vec![]],
        );
        assert!(ws[1].reads_anywhere);
        assert_eq!(
            choose1(&ws, &paths(&["crates/console/src/lib.rs"])),
            some(&[5], &[1, 5])
        );
    }

    #[test]
    fn the_changed_list_and_its_account() {
        assert_eq!(changed_from(None), None);
        assert_eq!(changed_from(Some("")), None);
        assert_eq!(
            changed_from(Some("a/b.rs c.rs")),
            Some(paths(&["a/b.rs", "c.rs"]))
        );
        let ws = workspace();
        let choice = choose1(&ws, &paths(&["crates/bus/src/lib.rs"]));
        assert_eq!(
            describe(&ws, &choice, Some((4, 9))),
            "test selection: 4 of 9 harnesses in 3 of 6 packages; changed: bus; with: gh, cli"
        );
        assert_eq!(
            describe(&ws, &choice, None),
            "test selection: 3 of 6 packages; changed: bus; with: gh, cli"
        );
        assert_eq!(
            describe(&ws, &Choice::Full("Cargo.lock: x".into()), Some((9, 9))),
            "test selection: full suite: Cargo.lock: x"
        );
    }
}
