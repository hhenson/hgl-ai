//! The dependency-fetch phase of a profiled macOS builder (hgl-ai#555). Recipe steps run
//! in the loopback-only builder-step profile and read their dependencies offline, so the
//! builder fetches them first, with network.
//!
//! The boundary is the invariants note on hgl-ai#555 (A and B). Every fetcher is a child
//! under the Seatbelt fetch profile ([`crate::cache::fetch_launch`]), which can write
//! only the fetch cache's `cargo/`, `npm/` and its own run directory `runs/<random>/`.
//! The supervisor (this module, unconfined):
//! - A2: writes a run directory (its `home/`, the npm stage) only before that run's one
//!   child starts, and never again; each fetcher invocation gets a fresh run directory,
//!   removed afterwards through `runs/`'s handle ([`crate::cache::remove_run_dir`]).
//! - A3: writes nothing into `cargo/` or `npm/`; the directories steps link to are made
//!   by a child under the profile ([`prepare_shared`]).
//! - A4: reads those trees only to verify, handle by handle from a pinned root, never
//!   following a link ([`crate::cache::at`], [`crate::cache::deps::cargo_gaps`],
//!   [`npm_missing`]).
//! - A5: gives the fetchers no configuration from the checkout or a fetch-writable tree:
//!   `env -i`, an empty `HOME` in the run directory, an explicit `CARGO_HOME`, npm's user
//!   configuration `/dev/null` and its global one the supervisor's empty file.
//!
//! First line, not the boundary: Cargo fetches without building, npm runs with
//! `--ignore-scripts` on a staged copy without `.npmrc`, and an npm lockfile naming a
//! git or `http:` source, or a local path outside the checkout, is refused. Each fetch
//! runs offline first; if that fails, or leaves something out, it runs online and then
//! offline again, which must succeed (Cargo's downloads against the lockfile's
//! checksums, npm's installed tree against what this host is eligible for).

use std::path::{Path, PathBuf};
use std::process::Command;

use super::StepRun;
use crate::cache::fetch_env;

/// The most lockfiles of one ecosystem a checkout may have before the fetch is refused.
const LOCKS: usize = 16;
/// Directories that hold no lockfile of the checkout's own.
const SKIP_DIRS: [&str; 3] = ["node_modules", "target", "dist"];
/// The deepest lockfile looked for, below the checkout.
const DEPTH: usize = 6;
/// The most entries looked at for symlinks and lockfiles.
const ENTRIES: usize = 200_000;
/// The largest lockfile, manifest or staged file read.
const LOCK_BYTES: u64 = 64 << 20;
/// The most files of the checkout staged for npm (copies are clones on APFS: no byte
/// limit applies to what npm does not read).
const STAGE_FILES: usize = 100_000;
/// Whether `name` is a file npm reads as configuration (never staged): `.npmrc` in any
/// case, as a case-insensitive volume (macOS) opens `.NPMRC` for it.
fn is_npm_config(name: &std::ffi::OsStr) -> bool {
    name.to_string_lossy().to_lowercase() == ".npmrc"
}

/// Whether the source a lockfile entry names (its `resolved`, or a version 1 entry's
/// `version`) is one the fetch takes: an `https:` registry or tarball URL, a local
/// `file:` path, an `npm:` alias, or a plain version or relative link. Not `http:` (the
/// fetch profile reaches only 443).
/// Git sources are not: npm prepares a Git dependency with a nested install in the
/// downloaded repository, under that repository's own `.npmrc`.
fn npm_source_ok(s: &str) -> bool {
    match s.split_once(':') {
        None => true,
        Some((scheme, _)) => {
            let scheme = scheme.to_ascii_lowercase();
            matches!(scheme.as_str(), "https" | "file" | "npm")
        }
    }
}

/// Refuse an npm lockfile with a source [`npm_source_ok`] does not take: every entry of
/// a version 2 or 3 `packages` map, and every entry of a version 1 `dependencies` tree.
fn npm_sources(src: &Path, lock: &Path) -> Result<(), String> {
    let what = shown(src, lock);
    let doc: serde_json::Value = serde_json::from_slice(&bounded_read(lock)?).map_err(|e| {
        format!(
            "{what}: {}",
            crate::redact::single_line(&e.to_string(), 160)
        )
    })?;
    let refuse = |key: &str| {
        Err(format!(
            "{what}: {} has a source the fetch does not take (git or other); only registry, tarball and local sources",
            crate::redact::single_line(key, 120)
        ))
    };
    let pkg = lock.parent().unwrap_or(src);
    // A local path, relative to the lockfile's directory, must stay in the checkout.
    let local_ok = |rel: &str| {
        !rel.starts_with('/') && !rel.starts_with('~') && inside(src, &pkg.join(rel)).is_some()
    };
    let outside = |key: &str| {
        Err(format!(
            "{what}: {} names a local path outside the checkout",
            crate::redact::single_line(key, 120)
        ))
    };
    if let Some(packages) = doc.get("packages").and_then(|p| p.as_object()) {
        for (key, entry) in packages {
            let resolved = entry.get("resolved").and_then(|r| r.as_str());
            if let Some(r) = resolved
                && !npm_source_ok(r)
            {
                return refuse(key);
            }
            let local = !key.is_empty()
                && !key.starts_with("node_modules/")
                && !key.contains("/node_modules/");
            if local && !local_ok(key) {
                return outside(key);
            }
            let linked = entry.get("link").and_then(|l| l.as_bool()) == Some(true);
            if let Some(r) = resolved {
                let path = r
                    .strip_prefix("file:")
                    .or((linked && !r.contains(':')).then_some(r));
                if path.is_some_and(|p| !local_ok(p)) {
                    return outside(key);
                }
            }
        }
    }
    let mut todo: Vec<(String, &serde_json::Value)> = doc
        .get("dependencies")
        .and_then(|d| d.as_object())
        .map(|d| d.iter().map(|(k, v)| (k.clone(), v)).collect())
        .unwrap_or_default();
    while let Some((key, entry)) = todo.pop() {
        for field in ["version", "resolved"] {
            if let Some(s) = entry.get(field).and_then(|s| s.as_str()) {
                if !npm_source_ok(s) {
                    return refuse(&key);
                }
                if s.strip_prefix("file:").is_some_and(|p| !local_ok(p)) {
                    return outside(&key);
                }
            }
        }
        if let Some(deps) = entry.get("dependencies").and_then(|d| d.as_object()) {
            todo.extend(deps.iter().map(|(k, v)| (format!("{key} > {k}"), v)));
        }
    }
    Ok(())
}

/// `path` with `.` and `..` resolved lexically, if it stays below `src`.
fn inside(src: &Path, path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out.starts_with(src).then_some(out)
}

/// This host as npm names it: `process.platform` and `process.arch`.
pub(crate) fn npm_host() -> (&'static str, &'static str) {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let cpu = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        "x86" => "ia32",
        other => other,
    };
    (os, cpu)
}

/// Whether npm installs `entry` on `host`: its `os` and `cpu` lists (a `!` excludes) and,
/// on Linux, its `libc` list (this builder assumes glibc).
fn npm_eligible(entry: &serde_json::Value, host: (&str, &str)) -> bool {
    let allows = |field: &str, value: &str| {
        let Some(list) = entry.get(field).and_then(|l| l.as_array()) else {
            return true;
        };
        let items: Vec<&str> = list.iter().filter_map(|i| i.as_str()).collect();
        if items.iter().any(|i| i.strip_prefix('!') == Some(value)) {
            return false;
        }
        let wanted: Vec<&&str> = items.iter().filter(|i| !i.starts_with('!')).collect();
        wanted.is_empty() || wanted.iter().any(|i| **i == value)
    };
    allows("os", host.0) && allows("cpu", host.1) && (host.0 != "linux" || allows("libc", "glibc"))
}

fn is_npm_node_modules_key(key: &str) -> bool {
    key.starts_with("node_modules/") || key.contains("/node_modules/")
}

fn npm_resolve_pkg<'a>(
    packages: &'a serde_json::Map<String, serde_json::Value>,
    from: &str,
    dep: &str,
) -> Option<&'a str> {
    let mut cur = from;
    loop {
        let candidate = if cur.is_empty() {
            format!("node_modules/{dep}")
        } else {
            format!("{cur}/node_modules/{dep}")
        };
        if let Some((k, _)) = packages.get_key_value(&candidate) {
            return Some(k.as_str());
        }
        if cur.is_empty() {
            return None;
        }
        cur = cur.rsplit_once('/').map_or("", |(prefix, _)| prefix);
    }
}

fn npm_dep_edges<'a>(key: &str, entry: &'a serde_json::Value) -> Vec<(&'a str, bool)> {
    let mut edges = Vec::new();
    let opt_map = entry
        .get("optionalDependencies")
        .and_then(|d| d.as_object());
    let mut non_opt_fields = vec!["dependencies"];
    if !is_npm_node_modules_key(key) {
        non_opt_fields.push("devDependencies");
    }
    for field in non_opt_fields {
        if let Some(map) = entry.get(field).and_then(|d| d.as_object()) {
            for name in map.keys() {
                if !opt_map.is_some_and(|o| o.contains_key(name)) {
                    edges.push((name.as_str(), false));
                }
            }
        }
    }
    if let Some(peers) = entry.get("peerDependencies").and_then(|d| d.as_object()) {
        let meta = entry
            .get("peerDependenciesMeta")
            .and_then(|m| m.as_object());
        for name in peers.keys() {
            let opt = meta
                .and_then(|m| m.get(name))
                .and_then(|v| v.get("optional"))
                .and_then(|b| b.as_bool())
                == Some(true);
            if !opt && !opt_map.is_some_and(|o| o.contains_key(name)) {
                edges.push((name.as_str(), false));
            }
        }
    }
    for field in ["bundleDependencies", "bundledDependencies"] {
        if let Some(list) = entry.get(field).and_then(|d| d.as_array()) {
            for name in list.iter().filter_map(|v| v.as_str()) {
                if !opt_map.is_some_and(|o| o.contains_key(name)) {
                    edges.push((name, false));
                }
            }
        }
    }
    if let Some(map) = opt_map {
        for name in map.keys() {
            edges.push((name.as_str(), true));
        }
    }
    edges
}

fn npm_reachable_packages<'a>(
    packages: &'a serde_json::Map<String, serde_json::Value>,
    host: (&str, &str),
) -> std::collections::HashSet<&'a str> {
    use std::collections::{HashMap, HashSet, VecDeque};

    let flag =
        |entry: &serde_json::Value, f: &str| entry.get(f).and_then(|b| b.as_bool()) == Some(true);
    let mut visited: HashMap<&'a str, bool> = HashMap::new();
    let mut queue: VecDeque<(&'a str, bool)> = VecDeque::new();
    let enqueue = |key: &'a str,
                   via_opt: bool,
                   visited: &mut HashMap<&'a str, bool>,
                   queue: &mut VecDeque<(&'a str, bool)>| {
        let Some(entry) = packages.get(key) else {
            return;
        };
        let is_opt = via_opt || flag(entry, "optional") || flag(entry, "devOptional");
        if is_npm_node_modules_key(key) && is_opt && !npm_eligible(entry, host) {
            return;
        }
        match visited.get(key).copied() {
            None => {
                visited.insert(key, is_opt);
                queue.push_back((key, is_opt));
            }
            Some(true) if !is_opt => {
                visited.insert(key, false);
                queue.push_back((key, false));
            }
            Some(_) => {}
        }
    };

    let root = packages.get("");
    let has_root_edges = root.is_some_and(|r| {
        [
            "dependencies",
            "devDependencies",
            "optionalDependencies",
            "peerDependencies",
            "workspaces",
        ]
        .iter()
        .any(|f| r.get(*f).is_some())
    });
    if packages.contains_key("") {
        enqueue("", false, &mut visited, &mut queue);
    }
    if has_root_edges {
        if root.and_then(|r| r.get("workspaces")).is_some() {
            for (k, entry) in packages {
                if !is_npm_node_modules_key(k)
                    || (flag(entry, "link")
                        && entry
                            .get("resolved")
                            .and_then(|r| r.as_str())
                            .is_some_and(|t| !is_npm_node_modules_key(t)))
                {
                    enqueue(k.as_str(), false, &mut visited, &mut queue);
                }
            }
        }
    } else {
        // Synthetic lockfiles without root edges: treat packages with no incoming
        // edges as roots while still skipping children only under ineligible parents.
        let mut incoming: HashSet<&'a str> = HashSet::new();
        for (k, entry) in packages {
            if flag(entry, "link")
                && let Some(target) = entry.get("resolved").and_then(|r| r.as_str())
                && let Some((tk, _)) = packages.get_key_value(target)
            {
                incoming.insert(tk.as_str());
            }
            for (dep, _) in npm_dep_edges(k, entry) {
                if let Some(ck) = npm_resolve_pkg(packages, k, dep) {
                    incoming.insert(ck);
                }
            }
        }
        for k in packages.keys() {
            if !is_npm_node_modules_key(k) || !incoming.contains(k.as_str()) {
                enqueue(k.as_str(), false, &mut visited, &mut queue);
            }
        }
    }

    while let Some((key, opt)) = queue.pop_front() {
        let entry = &packages[key];
        if flag(entry, "link")
            && let Some(target) = entry.get("resolved").and_then(|r| r.as_str())
            && let Some((tk, _)) = packages.get_key_value(target)
        {
            enqueue(tk.as_str(), opt, &mut visited, &mut queue);
        }
        for (dep, edge_opt) in npm_dep_edges(key, entry) {
            if let Some(ck) = npm_resolve_pkg(packages, key, dep) {
                enqueue(ck, opt || edge_opt, &mut visited, &mut queue);
            }
        }
    }

    visited.into_keys().collect()
}

/// What the installed npm tree at `stage/<rel>` in the run directory `run` lacks of
/// `lock`: every package reachable through eligible parents for this host, optional
/// eligible ones included; another platform's optional packages and children reachable
/// only through them may be absent. A version 1 lockfile names no platforms: its
/// non-optional top-level packages must be installed. Read handle by handle from `run`
/// (whose parent, `runs/`, is the supervisor's), never following a link.
pub(crate) fn npm_missing(
    run: &Path,
    rel: &Path,
    lock: &serde_json::Value,
    host: (&str, &str),
) -> Vec<String> {
    let base = Path::new("stage").join(rel);
    let dir = crate::cache::at::open_pinned(run).ok();
    let present = |key: &str| {
        dir.as_ref()
            .is_some_and(|d| crate::cache::at::exists(d, &base.join(key)))
    };
    let mut missing = Vec::new();
    if let Some(packages) = lock.get("packages").and_then(|p| p.as_object()) {
        let reachable = npm_reachable_packages(packages, host);
        for key in packages.keys() {
            if !is_npm_node_modules_key(key) {
                continue;
            }
            if !reachable.contains(key.as_str()) || present(key) {
                continue;
            }
            missing.push(key.clone());
        }
    } else if let Some(deps) = lock.get("dependencies").and_then(|d| d.as_object()) {
        for (name, entry) in deps {
            let optional = entry.get("optional").and_then(|b| b.as_bool()) == Some(true);
            let key = format!("node_modules/{name}");
            if !optional && !present(&key) {
                missing.push(key);
            }
        }
    }
    missing.sort();
    missing
}

/// Where a fetch reads and writes.
pub(crate) struct Paths {
    /// The checkout, which a fetch may read.
    pub checkout: PathBuf,
    /// What the fetch is for: the checkout, or its one unit's directory.
    pub src: PathBuf,
    /// The fetch cache: `cargo/` and `npm/` fetch-writable, the rest the supervisor's.
    pub layout: crate::cache::FetchLayout,
    /// What Cargo runs: the rustup home and, for a rustup proxy, its default toolchain
    /// (hgl-ai#611), resolved once by the builder.
    pub rust: crate::cache::fetch_env::Rust,
}

/// The fetch programs, resolved by the builder (not from the checkout).
#[derive(Default)]
pub(crate) struct Tools {
    pub cargo: Option<PathBuf>,
    pub npm: Option<PathBuf>,
}

/// One entry in npm's staged copy of the checkout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StageItem {
    File(PathBuf, PathBuf),
    Link {
        from: PathBuf,
        rel: PathBuf,
        target_rel: PathBuf,
        target_is_dir: bool,
    },
}

impl StageItem {
    #[cfg(test)]
    fn source_path(&self) -> &PathBuf {
        match self {
            Self::File(from, _) | Self::Link { from, .. } => from,
        }
    }

    fn rel(&self) -> &PathBuf {
        match self {
            Self::File(_, rel) | Self::Link { rel, .. } => rel,
        }
    }
}

/// npm's copy of the checkout: every regular file and in-checkout symlink, at its
/// relative path under `root`, but for `.git`, `node_modules` and npm configuration.
#[derive(Clone, Debug)]
pub(crate) struct Stage {
    root: PathBuf,
    items: std::rc::Rc<Vec<StageItem>>,
}

/// The fetcher of one fetch.
pub(crate) enum Tool {
    /// Cargo and the manifest beside the lockfile.
    Cargo(PathBuf, PathBuf),
    /// npm, and the lockfile's directory relative to the checkout.
    Npm(PathBuf, PathBuf, Stage),
}

/// One fetch: offline, else online then offline again, each in a fresh run directory.
pub(crate) struct Fetch {
    /// `cargo` for the unit, or the tool and the lockfile's directory in the checkout.
    pub what: String,
    /// The log's file name in the build's log directory.
    pub log: String,
    pub tool: Tool,
    /// Cargo: the lockfile whose checksums the downloads must match.
    pub cargo_lock: Option<String>,
    /// npm: the lockfile whose host-eligible packages the installed tree must hold.
    pub npm_lock: Option<serde_json::Value>,
}

impl Fetch {
    /// The fetcher's command for one run in `run`.
    pub(crate) fn command(&self, p: &Paths, run: &Path, offline: bool) -> Command {
        let mut vars = fetch_env::base(run);
        match &self.tool {
            Tool::Cargo(cargo, manifest) => {
                vars.extend(fetch_env::cargo(&p.layout.cargo, &p.rust));
                let mut cmd = fetch_env::command(cargo, run, &vars);
                cmd.args(["fetch", "--locked"]);
                if offline {
                    cmd.arg("--offline");
                }
                cmd.arg("--manifest-path").arg(manifest);
                cmd
            }
            Tool::Npm(npm, rel, _) => {
                vars.extend(fetch_env::npm(&p.layout.npm, &p.layout.npm_globalconfig));
                let mut cmd = fetch_env::command(npm, &run.join("stage").join(rel), &vars);
                cmd.args(fetch_env::NPM_CI);
                if offline {
                    cmd.arg("--offline");
                }
                cmd
            }
        }
    }
}

pub(super) fn bounded_read(path: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{name}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{name} is not a regular file"));
    }
    if meta.len() > LOCK_BYTES {
        return Err(format!("{name} is larger than {LOCK_BYTES} bytes"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(LOCK_BYTES).read_to_end(&mut bytes))
        .map_err(|e| format!("{name}: {e}"))?;
    Ok(bytes)
}

/// The checkout-relative path, for messages.
fn shown(src: &Path, path: &Path) -> String {
    let rel = match path.strip_prefix(src) {
        Ok(r) if r.as_os_str().is_empty() => ".".to_string(),
        Ok(r) => r.display().to_string(),
        Err(_) => path.display().to_string(),
    };
    crate::redact::single_line(&rel, 160)
}

/// What a checkout holds for the fetch.
struct Survey {
    /// Every directory of the checkout's own holding `package-lock.json` or `npm-shrinkwrap.json`.
    npm_dirs: Vec<PathBuf>,
    /// The first symlink that leads out of the checkout.
    escape: Option<String>,
}

fn survey(src: &Path, find_npm: bool) -> Result<Survey, String> {
    let root = src
        .canonicalize()
        .map_err(|e| format!("the checkout: {e}"))?;
    let mut npm_dirs = std::collections::BTreeSet::new();
    let mut escape = None;
    let mut seen = 0usize;
    // Every directory is looked at for symlinks (a Cargo member may be anywhere); only
    // those `own` hold the checkout's own lockfiles.
    let mut todo = vec![(src.to_path_buf(), 0usize, find_npm)];
    while let Some((dir, depth, own)) = todo.pop() {
        let rd = std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", shown(src, &dir)))?;
        for entry in rd {
            let entry = entry.map_err(|e| format!("{}: {e}", shown(src, &dir)))?;
            seen += 1;
            if seen > ENTRIES {
                return Err(format!("the checkout has more than {ENTRIES} entries"));
            }
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|e| format!("{}: {e}", shown(src, &path)))?;
            let name = entry.file_name();
            if kind.is_symlink() {
                // A link that resolves nowhere reads nothing; one that resolves outside
                // the checkout would let a manifest name the builder account's files.
                if escape.is_none()
                    && let Ok(target) = path.canonicalize()
                    && !target.starts_with(&root)
                {
                    escape = Some(format!(
                        "{} is a symlink out of the checkout",
                        shown(src, &path)
                    ));
                }
            } else if kind.is_dir() {
                if name != ".git" {
                    let own = own
                        && depth < DEPTH
                        && !SKIP_DIRS.iter().any(|d| name == *d)
                        && !name.to_string_lossy().starts_with('.');
                    todo.push((path, depth + 1, own));
                }
            } else if own
                && kind.is_file()
                && (name == "package-lock.json" || name == "npm-shrinkwrap.json")
            {
                npm_dirs.insert(dir.clone());
            }
        }
    }
    if npm_dirs.len() > LOCKS {
        return Err(format!("the checkout has more than {LOCKS} npm lockfiles"));
    }
    Ok(Survey {
        npm_dirs: npm_dirs.into_iter().collect(),
        escape,
    })
}

fn stage_target_excluded(target_rel: &Path) -> bool {
    target_rel.components().any(|c| {
        let s = c.as_os_str().to_string_lossy().to_lowercase();
        s == ".git" || s == "node_modules"
    }) || target_rel.file_name().is_some_and(is_npm_config)
}

fn relative_path(from_dir: &Path, to: &Path) -> PathBuf {
    let from_parts: Vec<_> = from_dir.components().collect();
    let to_parts: Vec<_> = to.components().collect();
    let common = from_parts
        .iter()
        .zip(&to_parts)
        .take_while(|(a, b)| a == b)
        .count();
    let mut out = PathBuf::new();
    for _ in common..from_parts.len() {
        out.push("..");
    }
    for part in &to_parts[common..] {
        out.push(part.as_os_str());
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// npm's view of the checkout: every regular file and in-checkout symlink, at its
/// relative path under `root`, but for `.git`, `node_modules` and npm configuration.
/// Links are resolved against `root`; symlinks out of the checkout are refused, and
/// dangling links or links into excluded paths are omitted.
fn stage_of(src: &Path) -> Result<Stage, String> {
    let root = src
        .canonicalize()
        .map_err(|e| format!("the checkout: {e}"))?;
    let mut items = Vec::new();
    let mut todo = vec![src.to_path_buf()];
    while let Some(dir) = todo.pop() {
        let rd = std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", shown(src, &dir)))?;
        for entry in rd {
            let entry = entry.map_err(|e| format!("{}: {e}", shown(src, &dir)))?;
            let path = entry.path();
            let name = entry.file_name();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let lower = name.to_string_lossy().to_lowercase();
            if kind.is_dir() {
                if lower != ".git" && lower != "node_modules" {
                    todo.push(path);
                }
            } else if kind.is_file()
                && !is_npm_config(&name)
                // A worktree's `.git` is a file naming its git directory: never staged.
                && lower != ".git"
            {
                if items.len() >= STAGE_FILES {
                    return Err(format!(
                        "the checkout has more than {STAGE_FILES} files to stage for npm"
                    ));
                }
                let rel = path
                    .strip_prefix(src)
                    .expect("walked from the checkout")
                    .to_path_buf();
                items.push(StageItem::File(path, rel));
            } else if kind.is_symlink() && !is_npm_config(&name) && lower != ".git" {
                let Ok(target) = path.canonicalize() else {
                    continue;
                };
                if !target.starts_with(&root) {
                    return Err(format!(
                        "{} is a symlink out of the checkout",
                        shown(src, &path)
                    ));
                }
                let target_rel = target
                    .strip_prefix(&root)
                    .expect("starts with root")
                    .to_path_buf();
                if stage_target_excluded(&target_rel) {
                    continue;
                }
                let Ok(meta) = std::fs::symlink_metadata(&target) else {
                    continue;
                };
                if !meta.is_file() && !meta.is_dir() {
                    continue;
                }
                if items.len() >= STAGE_FILES {
                    return Err(format!(
                        "the checkout has more than {STAGE_FILES} files to stage for npm"
                    ));
                }
                let rel = path
                    .strip_prefix(src)
                    .expect("walked from the checkout")
                    .to_path_buf();
                items.push(StageItem::Link {
                    from: path,
                    rel,
                    target_rel,
                    target_is_dir: meta.is_dir(),
                });
            }
        }
    }
    items.sort_by(|a, b| a.rel().cmp(b.rel()));
    Ok(Stage {
        root,
        items: std::rc::Rc::new(items),
    })
}

/// Whether `name` is a fetch log's name in a build's log directory, as [`plan`],
/// [`run`], [`prepare_shared`] and the source staging name them: `fetch-cargo`, `fetch-cargo-N`,
/// `fetch-npm-N` (each also with `-offline`), `fetch-cargo-repair`, `fetch-cargo-skipped`,
/// `fetch-prepare`, and
/// a source's `fetch-download-NAME`, `fetch-list-NAME` and `fetch-extract-NAME`, then `.log` (hgl-ai#611:
/// `build log` reads them).
pub(crate) fn is_fetch_log(name: &str) -> bool {
    if let Some(pair) = name
        .strip_prefix("@fetch-")
        .and_then(|s| s.strip_suffix(".log"))
    {
        return pair.split_once('-').is_some_and(|(name, mode)| {
            crate::recipe::resource_name(name) && crate::recipe::name_ok(mode)
        });
    }
    let Some(stem) = name
        .strip_prefix("fetch-")
        .and_then(|s| s.strip_suffix(".log"))
    else {
        return false;
    };
    if matches!(stem, "prepare" | "cargo-repair" | "cargo-skipped") {
        return true;
    }
    if let Some(source) = stem
        .strip_prefix("download-")
        .or_else(|| stem.strip_prefix("list-"))
        .or_else(|| stem.strip_prefix("extract-"))
    {
        return !source.is_empty()
            && source.len() <= 40
            && source
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    }
    let stem = stem.strip_suffix("-offline").unwrap_or(stem);
    stem == "cargo"
        || stem.strip_prefix("cargo-").is_some_and(|n| {
            !n.starts_with('0')
                && n.parse::<usize>().is_ok_and(|i| (1..LOCKS).contains(&i))
                && n.bytes().all(|b| b.is_ascii_digit())
        })
        || stem.strip_prefix("npm-").is_some_and(|n| {
            !n.is_empty()
                && n.len() <= 4
                && n.bytes().all(|b| b.is_ascii_digit())
                && (n == "0" || !n.starts_with('0'))
        })
}

/// Only literal paths relative to the step's working directory. Resolve aliases
/// before deduplicating, and check containment before looking for a sibling lock.
fn manifest(checkout: &Path, cwd: &str, arg: &str) -> Result<PathBuf, &'static str> {
    let path = Path::new(arg);
    if path.is_absolute()
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        || arg.contains([
            '$', '`', '~', '*', '?', '[', '{', '\\', ';', '|', '&', '<', '>',
        ])
    {
        return Err("expected a plain relative path without variables or '..'");
    }
    if path.file_name() != Some(std::ffi::OsStr::new("Cargo.toml")) {
        return Err("expected Cargo.toml");
    }
    let path = checkout
        .join(cwd)
        .join(path)
        .canonicalize()
        .map_err(|_| "manifest unavailable")?;
    if !path.starts_with(checkout) {
        return Err("manifest outside the checkout");
    }
    if path.file_name() != Some(std::ffi::OsStr::new("Cargo.toml")) {
        return Err("manifest resolves to a file other than Cargo.toml");
    }
    if !path.is_file() {
        return Err("manifest is not a file");
    }
    let lock = path.with_file_name("Cargo.lock");
    if !lock.is_file() {
        return Err("no sibling Cargo.lock");
    }
    if !lock
        .canonicalize()
        .is_ok_and(|target| target.starts_with(checkout))
    {
        return Err("lockfile outside the checkout");
    }
    Ok(path)
}

fn cargo_manifests(
    checkout: &Path,
    src: &Path,
    steps: &[&crate::recipe::Step],
    log_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    let mut manifests = Vec::new();
    if src.join("Cargo.lock").symlink_metadata().is_ok() {
        manifests.push(src.join("Cargo.toml"));
    }
    use std::fmt::Write as _;
    let mut skipped = String::new();
    for step in steps {
        let Some(script) = step.run_for(crate::build::Platform::Macos) else {
            continue;
        };
        let mut words = shlex::Shlex::new(script);
        while let Some(word) = words.next() {
            let arg = if word == "--manifest-path" {
                words.next().unwrap_or_default()
            } else if let Some(arg) = word.strip_prefix("--manifest-path=") {
                arg.to_owned()
            } else {
                continue;
            };
            match manifest(checkout, &step.cwd, &arg) {
                Ok(path) if !manifests.contains(&path) => {
                    manifests.push(path);
                    if manifests.len() > LOCKS {
                        return Err(format!(
                            "the checkout has more than {LOCKS} Cargo lockfiles"
                        ));
                    }
                }
                Ok(_) => {}
                Err(why) => {
                    let arg = crate::redact::single_line(&arg, 160);
                    let _ = writeln!(
                        skipped,
                        "{}: skipped --manifest-path {arg}: {why}",
                        step.name
                    );
                }
            }
        }
        if words.had_error {
            let _ = writeln!(
                skipped,
                "{}: skipped remaining manifest paths because the command could not be tokenized",
                step.name
            );
        }
    }
    if !skipped.is_empty() {
        std::fs::write(log_dir.join("fetch-cargo-skipped.log"), skipped)
            .map_err(|e| format!("fetch-cargo-skipped.log: {e}"))?;
    }
    Ok(manifests)
}

/// One fetch per Cargo lockfile and per npm package directory, each offline first.
pub(crate) fn plan(
    p: &Paths,
    tools: &Tools,
    steps: &[&crate::recipe::Step],
    log_dir: &Path,
) -> Result<Vec<Fetch>, String> {
    let checkout = p
        .checkout
        .canonicalize()
        .map_err(|e| format!("the checkout: {e}"))?;
    let src = p.src.canonicalize().map_err(|e| format!("the unit: {e}"))?;
    if !src.starts_with(&checkout) {
        return Err("the unit is outside the checkout".into());
    }
    if p.layout.root.starts_with(&p.checkout) || p.layout.root.starts_with(&checkout) {
        return Err("the fetch cache is inside the checkout".into());
    }
    let manifests = cargo_manifests(&checkout, &src, steps, log_dir)?;
    let mut unit = survey(&p.src, true)?;
    if manifests.iter().any(|path| !path.starts_with(&src)) {
        unit.escape = survey(&p.checkout, false)?.escape;
    }
    let mut out = Vec::new();
    for (i, manifest) in manifests.into_iter().enumerate() {
        let cargo_lock = manifest.with_file_name("Cargo.lock");
        let lock = String::from_utf8(bounded_read(&cargo_lock)?)
            .map_err(|_| "Cargo.lock is not UTF-8".to_string())?;
        bounded_read(&manifest)?;
        // Validates the lockfile's names before anything uses them.
        crate::cache::deps::cargo_gaps(&p.layout.cargo, &lock)?;
        let cargo = tools
            .cargo
            .clone()
            .ok_or("the checkout has a Cargo.lock and cargo is not on PATH")?;
        let what = if manifest == src.join("Cargo.toml") {
            "cargo".into()
        } else {
            format!("cargo {}", shown(&checkout, &manifest))
        };
        let log = if i == 0 {
            "fetch-cargo.log".into()
        } else {
            format!("fetch-cargo-{i}.log")
        };
        out.push(Fetch {
            what,
            log,
            tool: Tool::Cargo(cargo, manifest),
            cargo_lock: Some(lock),
            npm_lock: None,
        });
    }
    let stage = match (&unit.npm_dirs[..], tools.npm.as_deref()) {
        ([], _) => None,
        (_, None) => {
            // The step that needs npm reports it missing; nothing to fill here.
            tracing::warn!("npm is not on PATH; the npm cache is not filled");
            None
        }
        (_, Some(_)) => Some(stage_of(&p.src)?),
    };
    if let (Some(stage), Some(npm)) = (&stage, tools.npm.as_deref()) {
        for (i, dir) in unit.npm_dirs.iter().enumerate() {
            bounded_read(&dir.join("package.json"))?;
            // npm reads npm-shrinkwrap.json in place of package-lock.json: both must pass.
            let pkg_lock = dir.join("package-lock.json");
            let shrinkwrap = dir.join("npm-shrinkwrap.json");
            let has_pkg_lock = std::fs::symlink_metadata(&pkg_lock).is_ok();
            let has_shrinkwrap = std::fs::symlink_metadata(&shrinkwrap).is_ok();
            if has_pkg_lock {
                npm_sources(&p.src, &pkg_lock)?;
            }
            let used = if has_shrinkwrap {
                npm_sources(&p.src, &shrinkwrap)?;
                shrinkwrap
            } else {
                pkg_lock
            };
            let lock: serde_json::Value = serde_json::from_slice(&bounded_read(&used)?)
                .map_err(|_| format!("npm {}: a lockfile that is not JSON", shown(&p.src, dir)))?;
            let rel = dir
                .strip_prefix(&p.src)
                .expect("a lockfile in the checkout")
                .to_path_buf();
            out.push(Fetch {
                what: format!("npm {}", shown(&p.src, dir)),
                log: format!("fetch-npm-{i}.log"),
                tool: Tool::Npm(npm.to_path_buf(), rel, stage.clone()),
                cargo_lock: None,
                npm_lock: Some(lock),
            });
        }
    }
    // Only a fetch reads through the checkout as the builder account.
    match unit.escape {
        Some(why) if !out.is_empty() => Err(why),
        _ => Ok(out),
    }
}

/// Why a fetch did not succeed, from its run and the end of its log.
pub(crate) fn failure(r: &StepRun, log: &Path) -> Option<String> {
    if r.stopped {
        return Some("stopped".into());
    }
    if let Some(e) = &r.error {
        return Some(crate::redact::single_line(e, 384));
    }
    if let Some(limit) = r.limit {
        return Some(format!("reached its {limit} limit"));
    }
    if r.exit == Some(0) {
        return None;
    }
    let exit = r
        .exit
        .map_or_else(|| "no exit status".to_string(), |c| format!("exit {c}"));
    Some(format!("{exit}: {}", super::local::log_tail(log)))
}

fn track_dir(
    dirs: &mut std::collections::BTreeSet<PathBuf>,
    root: &Path,
    dir: &Path,
) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("staging: {e}"))?;
    let mut d = dir.to_path_buf();
    while d.starts_with(root) && dirs.insert(d.clone()) {
        d.pop();
    }
    Ok(())
}

/// Write a fresh run directory before its child starts (A2): an empty `home/`, and for
/// npm the stage (clones on APFS). Then ask the volume itself whether any staged
/// directory resolves `.npmrc`: its own lookup rules, not ours, decide. Nothing else
/// writes `run` until its child has exited and it is removed.
fn seal(f: &Fetch, run: &Path) -> Result<(), String> {
    std::fs::create_dir(run.join("home")).map_err(|e| format!("the run directory: {e}"))?;
    let Tool::Npm(_, _, stage) = &f.tool else {
        return Ok(());
    };
    let root = run.join("stage");
    std::fs::create_dir(&root).map_err(|e| format!("staging: {e}"))?;
    let mut dirs = std::collections::BTreeSet::from([root.clone()]);
    for item in stage.items.iter() {
        match item {
            StageItem::File(from, rel) => {
                if !std::fs::symlink_metadata(from).is_ok_and(|m| m.is_file()) {
                    return Err("staging: a checkout file changed while staged".into());
                }
                let to = root.join(rel);
                if let Some(dir) = to.parent() {
                    track_dir(&mut dirs, &root, dir)?;
                }
                std::fs::copy(from, &to).map_err(|e| format!("staging: {e}"))?;
            }
            StageItem::Link {
                from,
                rel,
                target_rel,
                target_is_dir,
            } => {
                if !std::fs::symlink_metadata(from).is_ok_and(|m| m.file_type().is_symlink()) {
                    return Err("staging: a checkout file changed while staged".into());
                }
                let target = from
                    .canonicalize()
                    .map_err(|_| "staging: a checkout symlink changed while staged".to_string())?;
                if target.strip_prefix(&stage.root).ok() != Some(target_rel.as_path()) {
                    return Err("staging: a checkout symlink changed while staged".into());
                }
                if *target_is_dir && !target_rel.as_os_str().is_empty() {
                    track_dir(&mut dirs, &root, &root.join(target_rel))?;
                }
                let to = root.join(rel);
                let parent = to.parent().unwrap_or(&root);
                track_dir(&mut dirs, &root, parent)?;
                let rel_target = relative_path(parent, &root.join(target_rel));
                std::os::unix::fs::symlink(&rel_target, &to)
                    .map_err(|e| format!("staging: {e}"))?;
            }
        }
    }
    for d in &dirs {
        if std::fs::symlink_metadata(d.join(".npmrc")).is_ok() {
            return Err("staging: npm configuration resolves in the staged checkout".into());
        }
    }
    Ok(())
}

/// What a fetch left out, in one line, plus any corrupt locked Cargo archives to remove
/// under the Fetch profile before retrying online. Reads only (A4).
fn left_out(f: &Fetch, p: &Paths, run: &Path) -> Result<(Option<String>, Vec<PathBuf>), String> {
    let (missing, corrupt) = if let Some(lock) = &f.cargo_lock {
        let gaps = crate::cache::deps::cargo_gaps(&p.layout.cargo, lock)?;
        (gaps.missing, gaps.corrupt)
    } else if let (Some(lock), Tool::Npm(_, rel, _)) = (&f.npm_lock, &f.tool) {
        (npm_missing(run, rel, lock, npm_host()), Vec::new())
    } else {
        (Vec::new(), Vec::new())
    };
    let summary = missing.first().map(|first| {
        format!(
            "{} locked package(s) missing or not matching the lockfile, first {}",
            missing.len(),
            crate::redact::single_line(first, 120)
        )
    });
    Ok((summary, corrupt))
}

/// Remove corrupt locked-registry `.crate` entries under the Fetch profile (A3: the
/// supervisor never modifies fetch-writable trees directly).
fn repair_cargo(
    p: &Paths,
    runs: &mut dyn Runs,
    log_dir: &Path,
    corrupt: &[PathBuf],
    runner: &mut Runner<'_>,
) -> Result<(), String> {
    let log = log_dir.join("fetch-cargo-repair.log");
    for chunk in corrupt.chunks(128) {
        let run = runs.create()?;
        let result = (|| {
            std::fs::create_dir(run.join("home")).map_err(|e| format!("the run directory: {e}"))?;
            let mut cmd = fetch_env::command(
                Path::new("/bin/rm"),
                &run,
                &[("HOME", run.join("home").into_os_string())],
            );
            cmd.arg("-f").arg("--");
            for rel in chunk {
                cmd.arg(p.layout.cargo.join(rel));
            }
            let r = runner(&cmd, &log, &run);
            match failure(&r, &log) {
                None => Ok(()),
                Some(why) => Err(format!(
                    "cargo: repair failed: {why} (log fetch-cargo-repair.log)"
                )),
            }
        })();
        runs.remove(&run);
        result?;
    }
    Ok(())
}

/// Where run directories come from: fresh in the supervisor's `runs/`, and removed
/// through its handle.
pub(crate) trait Runs {
    fn create(&mut self) -> Result<PathBuf, String>;
    fn remove(&mut self, run: &Path);
}

/// The production [`Runs`]: the fetch cache's `runs/`.
pub(crate) struct LayoutRuns<'a>(pub &'a crate::cache::FetchLayout);

impl Runs for LayoutRuns<'_> {
    fn create(&mut self) -> Result<PathBuf, String> {
        crate::cache::new_run_dir(self.0).map_err(|e| format!("a run directory: {e}"))
    }
    fn remove(&mut self, run: &Path) {
        if let Err(e) = crate::cache::remove_run_dir(self.0, run) {
            tracing::warn!("removing a fetch run directory: {e}");
        }
    }
}

/// Runs a fetcher's command `cmd` (logging to the file given) as the child of run
/// directory `run`: in production, under the fetch profile for that run.
pub(crate) type Runner<'a> = dyn FnMut(&Command, &Path, &Path) -> StepRun + 'a;

/// One child in a fresh run directory: seal it, run it, verify by reading, remove it.
fn once(
    f: &Fetch,
    p: &Paths,
    runs: &mut dyn Runs,
    offline: bool,
    log: &Path,
    runner: &mut Runner<'_>,
) -> Result<(StepRun, Option<String>, Vec<PathBuf>), String> {
    let run = runs.create()?;
    let result = (|| {
        seal(f, &run).map_err(|e| format!("{}: {e}", f.what))?;
        let r = runner(&f.command(p, &run, offline), log, &run);
        let (left, corrupt) = left_out(f, p, &run)?;
        Ok((r, left, corrupt))
    })();
    runs.remove(&run);
    result
}

/// Run `fetches` in order, each checked offline; one that fails that, or leaves
/// something out, is fetched online and must then pass offline. Stops at the first
/// that does not.
pub(crate) fn run(
    fetches: Vec<Fetch>,
    p: &Paths,
    runs: &mut dyn Runs,
    log_dir: &Path,
    cancel: &super::Cancel,
    runner: &mut Runner<'_>,
) -> Result<(), String> {
    for f in &fetches {
        if cancel.is_cancelled() {
            return Err("stopped".into());
        }
        let offline_log = log_dir.join(f.log.replace(".log", "-offline.log"));
        let (r, left, corrupt) = once(f, p, runs, true, &offline_log, runner)?;
        if failure(&r, &offline_log).is_none() && left.is_none() {
            continue;
        }
        if cancel.is_cancelled() {
            return Err("stopped".into());
        }
        if !corrupt.is_empty() {
            repair_cargo(p, runs, log_dir, &corrupt, runner)?;
        }
        if cancel.is_cancelled() {
            return Err("stopped".into());
        }
        let log = log_dir.join(&f.log);
        let (r, _, _) = once(f, p, runs, false, &log, runner)?;
        if let Some(why) = failure(&r, &log) {
            return Err(format!("{}: {why} (log {})", f.what, f.log));
        }
        let (r, left, _) = once(f, p, runs, true, &offline_log, runner)?;
        if let Some(why) = failure(&r, &offline_log) {
            return Err(format!(
                "{}: not available offline after the fetch: {why} (log {})",
                f.what,
                offline_log
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
            ));
        }
        if let Some(why) = left {
            return Err(format!("{}: {why} after the fetch (log {})", f.what, f.log));
        }
    }
    Ok(())
}

/// The fetch cache directories the steps' Cargo home links to, made by a child under
/// the fetch profile (A3: the supervisor writes nothing into `cargo/`).
pub(crate) fn prepare_shared(
    p: &Paths,
    runs: &mut dyn Runs,
    log_dir: &Path,
    runner: &mut Runner<'_>,
) -> Result<(), String> {
    let run = runs.create()?;
    let result = (|| {
        std::fs::create_dir(run.join("home")).map_err(|e| format!("the run directory: {e}"))?;
        let mut cmd = fetch_env::command(
            Path::new("/bin/mkdir"),
            &run,
            &[("HOME", run.join("home").into_os_string())],
        );
        cmd.arg("-p");
        for (sub, leaf) in SHARED {
            cmd.arg(p.layout.cargo.join(sub).join(leaf));
        }
        let log = log_dir.join("fetch-prepare.log");
        let r = runner(&cmd, &log, &run);
        match failure(&r, &log) {
            None => Ok(()),
            Some(why) => Err(format!("preparing the fetch cache: {why}")),
        }
    })();
    runs.remove(&run);
    result
}

/// The downloaded data a step's Cargo home shares, read-only, with the fetch's.
const SHARED: [(&str, &str); 4] = [
    ("registry", "cache"),
    ("registry", "index"),
    ("git", "db"),
    ("git", "checkouts"),
];

type Fd = std::os::fd::OwnedFd;

const DIR: rustix::fs::OFlags = rustix::fs::OFlags::DIRECTORY
    .union(rustix::fs::OFlags::NOFOLLOW)
    .union(rustix::fs::OFlags::CLOEXEC);

/// Move `name` in `dir` aside, then remove it: a step left it there.
fn set_aside(dir: &Fd, name: &str) -> Result<(), String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let aside = format!(".replaced-{name}-{}-{nanos}", std::process::id());
    rustix::fs::renameat(dir, name, dir, aside.as_str())
        .map_err(|e| format!("the step Cargo home: moving {name} aside: {e}"))?;
    tracing::warn!("the step Cargo home's {name} was not the fetch cache's; replaced");
    let aside = std::ffi::CString::new(aside).expect("no NUL in a generated name");
    if let Err(e) = crate::cache::remove_at(dir, &aside) {
        tracing::warn!("the step Cargo home: removing the replaced {name}: {e}");
    }
    Ok(())
}

fn ensure_dir(dir: &Fd, name: &str) -> Result<Fd, String> {
    use rustix::fs::{AtFlags, FileType, Mode, mkdirat, openat, statat};
    use rustix::io::Errno;
    let err = |e: Errno| format!("the step Cargo home: {name}: {e}");
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Directory => {}
        Ok(_) => set_aside(dir, name)?,
        Err(Errno::NOENT) => {}
        Err(e) => return Err(err(e)),
    }
    match mkdirat(dir, name, Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(err(e)),
    }
    openat(dir, name, DIR, Mode::empty()).map_err(err)
}

fn ensure_link(dir: &Fd, name: &str, target: &Path) -> Result<(), String> {
    use rustix::io::Errno;
    use std::os::unix::ffi::OsStrExt as _;
    let err = |e: Errno| format!("the step Cargo home: {name}: {e}");
    for _ in 0..3 {
        match rustix::fs::readlinkat(dir, name, Vec::new()) {
            Ok(t) if t.as_bytes() == target.as_os_str().as_bytes() => return Ok(()),
            Ok(_) | Err(Errno::INVAL) => set_aside(dir, name)?,
            Err(Errno::NOENT) => {}
            Err(e) => return Err(err(e)),
        }
        match rustix::fs::symlinkat(target, dir, name) {
            Ok(()) => return Ok(()),
            Err(Errno::EXIST) => continue,
            Err(e) => return Err(err(e)),
        }
    }
    Err(format!("the step Cargo home: {name} keeps changing"))
}

/// Make `step_home`'s downloaded data links to `fetch_home`'s: steps read the fetch's
/// downloads (read-only under the step profile) and keep their own extracted sources and
/// locks. Nothing is created in `fetch_home` (A3; [`prepare_shared`] makes the targets):
/// a link the fetch replaced there resolves under the step profile (A6). `step_home` is step-writable: every entry is reached through a directory
/// handle without following a link, and anything a step put in place of a link or
/// directory is replaced the same way.
pub(crate) fn link_step_cargo_home(step_home: &Path, fetch_home: &Path) -> Result<(), String> {
    use rustix::fs::{CWD, Mode, openat};
    let parent = step_home
        .parent()
        .ok_or("the step Cargo home has no parent")?;
    let name = step_home
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("the step Cargo home has no name")?;
    // The parent is the supervisor's (the step cache root, or a task's), not a step's.
    std::fs::create_dir_all(parent).map_err(|e| format!("the step Cargo home's parent: {e}"))?;
    let pfd = openat(CWD, parent, DIR, Mode::empty())
        .map_err(|e| format!("the step Cargo home's parent: {e}"))?;
    let home = ensure_dir(&pfd, name)?;
    for (sub, leaf) in SHARED {
        let target = fetch_home.join(sub).join(leaf);
        let d = ensure_dir(&home, sub)?;
        ensure_link(&d, leaf, &target)?;
    }
    Ok(())
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::exec::Cancel;
    use std::cell::RefCell;
    use std::fs;

    struct Fixture {
        dir: tempfile::TempDir,
        paths: Paths,
        logs: PathBuf,
    }

    impl Fixture {
        fn home(&self) -> PathBuf {
            self.dir.path().join("home")
        }
        fn runs(&self) -> LayoutRuns<'_> {
            LayoutRuns(&self.paths.layout)
        }
    }

    const CRATE: &[u8] = b"pretend crate";
    const REG: &str = "registry/cache/index.crates.io-1949cf8c6b5b557f";

    fn sum(bytes: &[u8]) -> String {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(bytes))
    }

    /// A lockfile with the root package and registry packages `deps`.
    fn cargo_lock(deps: &[&str]) -> String {
        let mut s = "version = 4\n\n[[package]]\nname = \"x\"\nversion = \"0.1.0\"\n".to_string();
        for d in deps {
            s.push_str(&format!(
                "\n[[package]]\nname = \"{d}\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{}\"\n",
                sum(CRATE)
            ));
        }
        s
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let src = dir.path().join("job/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        fs::write(src.join("Cargo.lock"), cargo_lock(&["itoa"])).unwrap();
        let logs = dir.path().join("logs");
        fs::create_dir_all(&logs).unwrap();
        let layout = crate::cache::fetch_layout(&home).unwrap();
        let paths = Paths {
            checkout: src.clone(),
            src,
            layout,
            rust: Default::default(),
        };
        Fixture { dir, paths, logs }
    }

    fn tools() -> Tools {
        Tools {
            cargo: Some("/fixture/bin/cargo".into()),
            npm: Some("/fixture/bin/npm".into()),
        }
    }

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn offline(cmd: &Command) -> bool {
        args(cmd).contains(&"--offline".to_string())
    }

    fn ok() -> StepRun {
        StepRun {
            exit: Some(0),
            ..StepRun::default()
        }
    }

    fn exit(code: i32) -> StepRun {
        StepRun {
            exit: Some(code),
            ..StepRun::default()
        }
    }

    /// A scripted Cargo over the fetch's Cargo home: offline succeeds only with every
    /// locked crate present; online downloads only missing archives (leaving any existing
    /// corrupt archive untouched, as real Cargo does).
    fn cargo(f: &Fixture) -> impl FnMut(&Command, &Path, &Path) -> StepRun + use<> {
        let home = f.paths.layout.cargo.clone();
        move |cmd, _, _| {
            let manifest = Path::new(cmd.get_args().last().unwrap());
            let lock = fs::read_to_string(manifest.with_file_name("Cargo.lock")).unwrap();
            if offline(cmd) {
                let gaps = crate::cache::deps::cargo_gaps(&home, &lock).unwrap();
                return if gaps.missing.is_empty() {
                    ok()
                } else {
                    exit(101)
                };
            }
            let reg = home.join(REG);
            fs::create_dir_all(&reg).unwrap();
            for line in lock.lines().filter_map(|l| l.strip_prefix("name = \"")) {
                let name = line.trim_end_matches('"');
                if name != "x" {
                    let path = reg.join(format!("{name}-1.0.0.crate"));
                    if !path.exists() {
                        fs::write(path, CRATE).unwrap();
                    }
                }
            }
            ok()
        }
    }

    fn run_all(
        f: &Fixture,
        runner: &mut dyn FnMut(&Command, &Path, &Path) -> StepRun,
    ) -> Result<(), String> {
        let fetches = plan(&f.paths, &tools(), &[], &f.logs)?;
        run(
            fetches,
            &f.paths,
            &mut f.runs(),
            &f.logs,
            &Cancel::default(),
            runner,
        )
    }

    fn cargo_only(f: &Fixture, seen: &RefCell<Vec<&'static str>>) -> Result<(), String> {
        let mut cargo = cargo(f);
        run_all(f, &mut |cmd, log, run| {
            let a = args(cmd);
            if let Some(pos) = a.iter().position(|x| x == "/bin/rm") {
                seen.borrow_mut().push("repair");
                assert_eq!(&a[pos + 1..pos + 3], ["-f", "--"]);
                for target in &a[pos + 3..] {
                    let _ = fs::remove_file(target);
                }
                return ok();
            }
            seen.borrow_mut()
                .push(if offline(cmd) { "offline" } else { "online" });
            cargo(cmd, log, run)
        })
    }

    fn step_recipe(script: &str) -> crate::Recipe {
        crate::Recipe::parse(&format!(
            "repo = 'demo'\n[[step]]\nname = 'test'\nmemcap_gb = 1\nrun = '{script}'"
        ))
        .unwrap()
    }

    #[test]
    fn selected_manifests_fetch_each_lock_once_with_its_own_logs() {
        for root in [false, true] {
            let mut f = fixture();
            let alias = f.dir.path().join("checkout");
            std::os::unix::fs::symlink(&f.paths.src, &alias).unwrap();
            f.paths.checkout = alias.clone();
            f.paths.src = alias;
            let src = f.paths.src.canonicalize().unwrap();
            if !root {
                fs::remove_file(src.join("Cargo.lock")).unwrap();
            }
            let nested = src.join("tools/check");
            fs::create_dir_all(&nested).unwrap();
            fs::write(nested.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
            fs::write(nested.join("Cargo.lock"), cargo_lock(&["ryu"])).unwrap();
            let mut first = step_recipe("cargo test --manifest-path \"check/Cargo.toml\"");
            first.steps[0].cwd = "tools".into();
            let second = step_recipe(
                "cargo check --manifest-path ./tools/check/Cargo.toml && cargo check --manifest-path Cargo.toml",
            );
            let steps = [&first.steps[0], &second.steps[0]];
            let fetches = plan(&f.paths, &tools(), &steps, &f.logs).unwrap();
            assert_eq!(fetches.len(), if root { 2 } else { 1 });
            let mut cargo = cargo(&f);
            let mut calls = Vec::new();
            run(
                fetches,
                &f.paths,
                &mut f.runs(),
                &f.logs,
                &Cancel::default(),
                &mut |cmd, log, run| {
                    let name = log.file_name().unwrap().to_str().unwrap();
                    assert!(is_fetch_log(name), "{name}");
                    calls.push((
                        PathBuf::from(cmd.get_args().last().unwrap()),
                        name.to_owned(),
                    ));
                    cargo(cmd, log, run)
                },
            )
            .unwrap();
            let mut expected = Vec::new();
            if root {
                expected.push((src.join("Cargo.toml"), "fetch-cargo.log".into()));
            }
            expected.push((
                nested.join("Cargo.toml"),
                if root {
                    "fetch-cargo-1.log"
                } else {
                    "fetch-cargo.log"
                }
                .into(),
            ));
            let online: Vec<_> = calls
                .iter()
                .filter(|(_, log)| !log.ends_with("-offline.log"))
                .cloned()
                .collect();
            assert_eq!(online, expected);
            assert_eq!(calls.len(), expected.len() * 3);
            assert!(
                f.paths
                    .layout
                    .cargo
                    .join(REG)
                    .join("ryu-1.0.0.crate")
                    .is_file()
            );
        }
    }

    #[test]
    fn unsafe_manifest_paths_are_skipped_and_logged() {
        let f = fixture();
        fs::remove_file(f.paths.src.join("Cargo.lock")).unwrap();
        let outside = f.dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("Cargo.toml"), "").unwrap();
        fs::write(outside.join("Cargo.lock"), cargo_lock(&["itoa"])).unwrap();
        std::os::unix::fs::symlink(outside, f.paths.src.join("link")).unwrap();
        let recipe = step_recipe(
            "cargo test --manifest-path sub/../Cargo.toml && cargo test --manifest-path $DIR/Cargo.toml && cargo test --manifest-path link/Cargo.toml",
        );
        let fetches = plan(&f.paths, &tools(), &[&recipe.steps[0]], &f.logs).unwrap();
        assert!(fetches.is_empty());
        let name = "fetch-cargo-skipped.log";
        assert!(is_fetch_log(name));
        let log = fs::read_to_string(f.logs.join(name)).unwrap();
        assert_eq!(log.lines().count(), 3);
        for arg in ["sub/../Cargo.toml", "$DIR/Cargo.toml", "link/Cargo.toml"] {
            assert!(log.contains(arg), "{log}");
        }
    }

    #[test]
    fn invalid_manifest_names_and_unfinished_commands_are_logged() {
        let f = fixture();
        fs::write(f.paths.src.join("other.toml"), "").unwrap();
        let recipe = step_recipe(
            "cargo test --manifest-path other.toml && echo \" --manifest-path Cargo.toml",
        );
        let fetches = plan(&f.paths, &tools(), &[&recipe.steps[0]], &f.logs).unwrap();
        assert_eq!(fetches.len(), 1);
        assert_eq!(fetches[0].what, "cargo");
        let log = fs::read_to_string(f.logs.join("fetch-cargo-skipped.log")).unwrap();
        assert!(log.contains("other.toml: expected Cargo.toml"), "{log}");
        assert!(log.contains("command could not be tokenized"), "{log}");
    }

    #[test]
    fn the_unit_lock_counts_toward_the_manifest_limit() {
        let f = fixture();
        let mut script = String::new();
        for i in 0..LOCKS {
            let dir = f.paths.src.join(i.to_string());
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("Cargo.toml"), "").unwrap();
            fs::write(dir.join("Cargo.lock"), cargo_lock(&[])).unwrap();
            script.push_str(&format!("cargo test --manifest-path {i}/Cargo.toml && "));
        }
        let recipe = step_recipe(&script);
        let err = plan(&f.paths, &tools(), &[&recipe.steps[0]], &f.logs)
            .err()
            .unwrap();
        assert!(err.contains("more than 16 Cargo lockfiles"), "{err}");
    }

    #[test]
    fn cargo_runs_in_its_run_directory_with_a_clean_environment() {
        let f = fixture();
        let plan = plan(&f.paths, &tools(), &[], &f.logs).unwrap();
        assert_eq!(plan.len(), 1);
        let run = f.paths.layout.runs.join("run-x");
        for off in [true, false] {
            let cmd = plan[0].command(&f.paths, &run, off);
            assert_eq!(cmd.get_program(), "/usr/bin/env");
            let a = args(&cmd);
            assert_eq!(a[0], "-i");
            for want in [
                format!("CARGO_HOME={}", f.paths.layout.cargo.display()),
                format!("HOME={}", run.join("home").display()),
                format!("TMPDIR={}", run.display()),
            ] {
                assert!(a.contains(&want), "{want}: {a:?}");
            }
            let program = a.iter().position(|x| x == "/fixture/bin/cargo").unwrap();
            // Only NAME=VALUE pairs before the program: no inherited variable carries a
            // credential, and the program itself is the builder's.
            assert!(a[1..program].iter().all(|x| x.contains('=')));
            let mut want = vec!["fetch".to_string(), "--locked".into()];
            if off {
                want.push("--offline".into());
            }
            want.push("--manifest-path".into());
            want.push(
                f.paths
                    .src
                    .canonicalize()
                    .unwrap()
                    .join("Cargo.toml")
                    .display()
                    .to_string(),
            );
            assert_eq!(a[program + 1..], want);
            // The checkout's .cargo/config.toml and rust-toolchain.toml are found from the
            // working directory: it is the run directory.
            assert_eq!(cmd.get_current_dir().unwrap(), run);
        }
    }

    /// hgl-ai#559 A1: the fetch's trees are the fetch cache's `cargo/`, `npm/` and
    /// `runs/`, never under the step cache, and the supervisor's control file is apart.
    #[test]
    fn the_fetch_cache_layout_is_apart_from_the_step_cache() {
        let f = fixture();
        let l = &f.paths.layout;
        let step_cache = crate::cache::builder_cache(&f.home());
        for own in [&l.cargo, &l.npm, &l.runs, &l.npm_globalconfig] {
            assert!(!own.starts_with(&step_cache), "{}", own.display());
            assert!(own.starts_with(&l.root));
        }
        assert!(!l.npm_globalconfig.starts_with(&l.cargo));
        assert!(!l.npm_globalconfig.starts_with(&l.npm));
        assert!(!l.npm_globalconfig.starts_with(&l.runs));
        assert_eq!(fs::read(&l.npm_globalconfig).unwrap(), b"");
    }

    /// hgl-ai#611: inside the profile, node linked to Homebrew's OpenSSL exits when it
    /// cannot read that OpenSSL's `openssl.cnf`, and the rustup proxy cannot read
    /// Homebrew's fallback settings, so finds no default toolchain. Every fetch child
    /// gets no OpenSSL configuration and a granted CA bundle; Cargo gets the rustup
    /// home and the default toolchain the builder resolved.
    #[test]
    fn every_fetch_child_gets_the_pinned_environment() {
        let mut f = fixture();
        f.paths.rust = fetch_env::Rust {
            rustup_home: Some("/rustup".into()),
            toolchain: Some("stable-aarch64-apple-darwin".into()),
        };
        web(&f);
        let plan = plan(&f.paths, &tools(), &[], &f.logs).unwrap();
        assert_eq!(plan.len(), 2);
        let run = f.paths.layout.runs.join("run-x");
        let bundle = fetch_env::ca_bundle().display();
        for fetch in &plan {
            for off in [true, false] {
                let a = args(&fetch.command(&f.paths, &run, off));
                let once = |k: &str| a.iter().filter(|x| x.starts_with(k)).count() == 1;
                for key in ["OPENSSL_CONF=", "SSL_CERT_FILE=", "NODE_EXTRA_CA_CERTS="] {
                    assert!(once(key), "{key}: {a:?}");
                }
                assert!(a.contains(&"OPENSSL_CONF=/dev/null".to_string()), "{a:?}");
                for key in ["SSL_CERT_FILE", "NODE_EXTRA_CA_CERTS"] {
                    assert!(a.contains(&format!("{key}={bundle}")), "{key}: {a:?}");
                }
                let cargo = matches!(fetch.tool, Tool::Cargo(..));
                for want in [
                    "RUSTUP_HOME=/rustup",
                    "RUSTUP_TOOLCHAIN=stable-aarch64-apple-darwin",
                ] {
                    assert_eq!(
                        a.contains(&want.to_string()),
                        cargo,
                        "{}: {a:?}",
                        fetch.what
                    );
                }
            }
        }
    }

    /// hgl-ai#611: every log a fetch writes is one `build log` reads, and no other name.
    #[test]
    fn every_fetch_log_is_named_as_build_log_reads_it() {
        let f = fixture();
        let web = web(&f);
        let other = web.parent().unwrap().join("other");
        fs::create_dir_all(&other).unwrap();
        fs::copy(
            web.join("package-lock.json"),
            other.join("package-lock.json"),
        )
        .unwrap();
        fs::copy(web.join("package.json"), other.join("package.json")).unwrap();
        let plan = plan(&f.paths, &tools(), &[], &f.logs).unwrap();
        assert_eq!(plan.len(), 3);
        let offline = |log: &str| log.replace(".log", "-offline.log");
        let mut names: Vec<String> = plan.iter().map(|p| p.log.clone()).collect();
        names.extend(plan.iter().map(|p| offline(&p.log)));
        // The names run and prepare_shared write, by running them.
        let seen = RefCell::new(Vec::new());
        let mut runner = |_: &Command, log: &Path, _: &Path| {
            seen.borrow_mut()
                .push(log.file_name().unwrap().to_string_lossy().into_owned());
            exit(1)
        };
        let _ = run(
            plan,
            &f.paths,
            &mut f.runs(),
            &f.logs,
            &Cancel::default(),
            &mut runner,
        );
        prepare_shared(&f.paths, &mut f.runs(), &f.logs, &mut runner).unwrap_err();
        names.extend(seen.into_inner());
        assert!(names.contains(&"fetch-npm-1.log".to_string()), "{names:?}");
        assert!(
            names.contains(&"fetch-prepare.log".to_string()),
            "{names:?}"
        );
        names.push("fetch-cargo-repair.log".to_string());
        for n in &names {
            assert!(is_fetch_log(n), "{n}");
        }
        for n in [
            "fetch-.log",
            "fetch-npm-.log",
            "fetch-npm-01.log",
            "fetch-npm-x.log",
            "fetch-npm-0.log.bak",
            "fetch-cargo-offline-offline.log",
            "fetch-cargo-01.log",
            "fetch-cargo-16.log",
            "fetch-cargo-1/../x.log",
            "fetch-cargo-repair-offline.log",
            "fetch-prepare-offline.log",
            "fetch-npm-0/../x.log",
            "cargo-preflight.log",
            "fetch-cargo",
        ] {
            assert!(!is_fetch_log(n), "{n}");
        }
    }

    #[test]
    fn a_complete_cache_is_checked_offline_and_not_fetched() {
        let f = fixture();
        let seen = RefCell::new(Vec::new());
        cargo_only(&f, &seen).unwrap();
        assert_eq!(*seen.borrow(), ["offline", "online", "offline"]);
        seen.borrow_mut().clear();
        cargo_only(&f, &seen).unwrap();
        assert_eq!(*seen.borrow(), ["offline"]);
    }

    #[test]
    fn a_scripted_lockfile_change_is_fetched_again() {
        let f = fixture();
        let seen = RefCell::new(Vec::new());
        cargo_only(&f, &seen).unwrap();
        fs::write(f.paths.src.join("Cargo.lock"), cargo_lock(&["itoa", "new"])).unwrap();
        seen.borrow_mut().clear();
        cargo_only(&f, &seen).unwrap();
        assert_eq!(*seen.borrow(), ["offline", "online", "offline"]);
    }

    /// hgl-ai#559 review (r5 2): data removed after a fetch is fetched again.
    #[test]
    fn removed_dependency_data_is_fetched_again() {
        let f = fixture();
        let seen = RefCell::new(Vec::new());
        cargo_only(&f, &seen).unwrap();
        fs::remove_dir_all(f.paths.layout.cargo.join("registry")).unwrap();
        seen.borrow_mut().clear();
        cargo_only(&f, &seen).unwrap();
        assert_eq!(*seen.borrow(), ["offline", "online", "offline"]);
    }

    /// A download that does not match the lockfile is removed under the Fetch profile
    /// before going online, while unrelated registries and valid archives stay untouched.
    #[test]
    fn a_corrupt_download_is_not_counted_and_fetched_again() {
        let f = fixture();
        fs::write(f.paths.src.join("Cargo.lock"), cargo_lock(&["itoa", "ryu"])).unwrap();
        let seen = RefCell::new(Vec::new());
        cargo_only(&f, &seen).unwrap();
        let other = f
            .paths
            .layout
            .cargo
            .join("registry/cache/mirror.example-0123456789abcdef");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("itoa-1.0.0.crate"), b"other").unwrap();
        fs::write(
            f.paths.layout.cargo.join(REG).join("itoa-1.0.0.crate"),
            b"x",
        )
        .unwrap();
        seen.borrow_mut().clear();
        cargo_only(&f, &seen).unwrap();
        assert_eq!(*seen.borrow(), ["offline", "repair", "online", "offline"]);
        assert_eq!(
            fs::read(f.paths.layout.cargo.join(REG).join("itoa-1.0.0.crate")).unwrap(),
            CRATE
        );
        assert_eq!(
            fs::read(f.paths.layout.cargo.join(REG).join("ryu-1.0.0.crate")).unwrap(),
            CRATE
        );
        assert_eq!(fs::read(other.join("itoa-1.0.0.crate")).unwrap(), b"other");
    }

    #[test]
    fn a_lockfile_path_out_of_the_registry_is_refused() {
        let f = fixture();
        let lock =
            cargo_lock(&["itoa"]).replace("name = \"itoa\"", "name = \"../../../../../../victim\"");
        fs::write(f.paths.src.join("Cargo.lock"), lock).unwrap();
        let err = plan(&f.paths, &tools(), &[], &f.logs).err().unwrap();
        assert_eq!(
            err,
            "Cargo.lock: a package name or version no registry allows"
        );
    }

    #[test]
    fn a_fetch_that_leaves_a_package_missing_is_an_error() {
        let f = fixture();
        let err = run_all(&f, &mut |_, _, _| ok()).unwrap_err();
        assert!(
            err.starts_with(
                "cargo: 1 locked package(s) missing or not matching the lockfile, first itoa 1.0.0 after the fetch"
            ),
            "{err}"
        );
    }

    #[test]
    fn a_network_failure_is_reported() {
        let f = fixture();
        let err = run_all(&f, &mut |_, log, _| {
            fs::write(
                log,
                "    Updating crates.io index\nerror: Could not resolve host: index.crates.io\n",
            )
            .unwrap();
            exit(101)
        })
        .unwrap_err();
        assert!(err.starts_with("cargo: exit 101"), "{err}");
        assert!(err.contains("Could not resolve host"), "{err}");
        assert!(err.ends_with("(log fetch-cargo.log)"), "{err}");
        assert!(f.logs.join("fetch-cargo-offline.log").is_file());
    }

    #[test]
    fn a_failure_line_is_redacted() {
        let f = fixture();
        let err = run_all(&f, &mut |_, log, _| {
            fs::write(
                log,
                "error: token ghp_abcdefghijklmnopqrstuvwxyz0123456789 refused\x1b[31m\n",
            )
            .unwrap();
            exit(1)
        })
        .unwrap_err();
        assert!(
            !err.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"),
            "{err}"
        );
        assert!(!err.contains('\x1b'), "{err}");
    }

    #[test]
    fn missing_cargo_is_an_error_not_a_silent_skip() {
        let f = fixture();
        let err = plan(&f.paths, &Tools::default(), &[], &f.logs)
            .err()
            .unwrap();
        assert!(err.contains("cargo is not on PATH"), "{err}");
    }

    /// hgl-ai#559 A2: every child gets a fresh run directory, already holding what the
    /// supervisor puts there when it starts, and gone when it has exited.
    #[test]
    fn each_child_runs_in_a_fresh_sealed_run_directory_removed_after() {
        let f = fixture();
        web(&f);
        let seen: RefCell<Vec<PathBuf>> = RefCell::new(Vec::new());
        let mut cargo = cargo(&f);
        run_all(&f, &mut |cmd, log, run| {
            assert!(run.starts_with(&f.paths.layout.runs));
            assert!(run.join("home").is_dir(), "home is made before the child");
            assert!(
                !seen.borrow().contains(&run.to_path_buf()),
                "a run directory reused"
            );
            seen.borrow_mut().push(run.to_path_buf());
            if args(cmd).contains(&"/fixture/bin/npm".to_string()) {
                let cwd = cmd.get_current_dir().unwrap();
                assert!(cwd.starts_with(run.join("stage")));
                assert!(
                    cwd.join("package-lock.json").is_file(),
                    "staged before the child"
                );
                install(cwd);
                return ok();
            }
            cargo(cmd, log, run)
        })
        .unwrap();
        assert!(seen.borrow().len() >= 2);
        for r in seen.borrow().iter() {
            assert!(!r.exists(), "{} was not removed", r.display());
        }
        assert_eq!(fs::read_dir(&f.paths.layout.runs).unwrap().count(), 0);
    }

    /// Everything below `root`, with each file's bytes and each link's target.
    fn snapshot(root: &Path) -> Vec<(PathBuf, String)> {
        let mut out = Vec::new();
        let mut todo = vec![root.to_path_buf()];
        while let Some(d) = todo.pop() {
            for e in fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                let t = e.file_type().unwrap();
                let what = if t.is_symlink() {
                    format!("-> {}", fs::read_link(&p).unwrap().display())
                } else if t.is_dir() {
                    todo.push(p.clone());
                    "dir".into()
                } else {
                    String::from_utf8_lossy(&fs::read(&p).unwrap_or_default()).into_owned()
                };
                out.push((p, what));
            }
        }
        out.sort();
        out
    }

    /// The architect's canary 1 (hgl-ai#559 Proof, A2-A4): a fetch child replaces its run
    /// directory's entries and a `cargo/` ancestor with links out, and leaves a FIFO
    /// where an archive belongs. The supervisor's next actions (verifying, removing the
    /// run directory, sealing the next one, preparing the shared directories, linking
    /// the step Cargo home) create, write, truncate or remove nothing outside, and do
    /// not hang. The sites (amendment to the invariants note): the run directory's
    /// home, stage and marker, the registry and git directories. The npm configuration
    /// is in no run directory (`the_fetch_cache_layout_is_apart_from_the_step_cache`).
    #[test]
    fn a_hostile_child_leads_the_supervisor_nowhere_outside() {
        let f = fixture();
        web(&f);
        let outside = f.dir.path().join("outside");
        fs::create_dir_all(outside.join("registry/cache")).unwrap();
        fs::write(outside.join("credential"), "SECRET").unwrap();
        let before = snapshot(&outside);
        let planted = RefCell::new(0);
        let mut runner = |cmd: &Command, _: &Path, run: &Path| {
            let a = args(cmd);
            if a.contains(&"/fixture/bin/cargo".to_string()) && !offline(cmd) {
                // The hostile child, with exactly the fetch's write grants.
                *planted.borrow_mut() += 1;
                fs::remove_dir_all(run.join("home")).unwrap();
                std::os::unix::fs::symlink(&outside, run.join("home")).unwrap();
                std::os::unix::fs::symlink(outside.join("credential"), run.join("marker")).unwrap();
                std::os::unix::fs::symlink(&outside, run.join("stage")).unwrap();
                let cargo_home = &f.paths.layout.cargo;
                let _ = fs::remove_dir_all(cargo_home.join("registry"));
                fs::create_dir_all(cargo_home.join(REG)).unwrap();
                let fifo = std::ffi::CString::new(
                    f.paths
                        .layout
                        .cargo
                        .join(REG)
                        .join("itoa-1.0.0.crate")
                        .as_os_str()
                        .as_encoded_bytes(),
                )
                .unwrap();
                // SAFETY: a valid NUL-terminated path.
                assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
                // cargo/ ancestors replaced by links out.
                std::os::unix::fs::symlink(&outside, cargo_home.join("git")).unwrap();
                std::os::unix::fs::symlink(
                    outside.join("registry"),
                    cargo_home.join("registry/index"),
                )
                .unwrap();
                return ok();
            }
            if a.contains(&"/fixture/bin/npm".to_string()) {
                install(cmd.get_current_dir().unwrap());
            }
            if a.first().map(String::as_str) == Some("-i") && a.contains(&"/bin/mkdir".to_string())
            {
                return ok();
            }
            if offline(cmd) && a.contains(&"/fixture/bin/cargo".to_string()) {
                return exit(101);
            }
            ok()
        };
        // Cargo's online run is the hostile one; its verification then fails (the FIFO
        // and the link are not archives), which ends the fetch: the next actions run.
        let fetches = plan(&f.paths, &tools(), &[], &f.logs).unwrap();
        let mut runs = f.runs();
        let err = run(
            fetches,
            &f.paths,
            &mut runs,
            &f.logs,
            &Cancel::default(),
            &mut runner,
        )
        .unwrap_err();
        assert!(
            err.contains("not available offline") || err.contains("missing"),
            "{err}"
        );
        assert_eq!(*planted.borrow(), 1);
        // The next fetch's sealing, the shared directories and the step home's links.
        let npm = plan(&f.paths, &tools(), &[], &f.logs)
            .unwrap()
            .into_iter()
            .filter(|f| f.what.starts_with("npm"))
            .collect();
        run(
            npm,
            &f.paths,
            &mut runs,
            &f.logs,
            &Cancel::default(),
            &mut runner,
        )
        .unwrap();
        prepare_shared(&f.paths, &mut runs, &f.logs, &mut runner).unwrap();
        let step = crate::cache::builder_cache(&f.home()).join("cargo");
        link_step_cargo_home(&step, &f.paths.layout.cargo).unwrap();
        assert_eq!(snapshot(&outside), before);
        assert_eq!(fs::read(outside.join("credential")).unwrap(), b"SECRET");
        assert_eq!(fs::read_dir(&f.paths.layout.runs).unwrap().count(), 0);
    }

    /// hgl-ai#559 A3: the directories steps link to are made by a child (under the fetch
    /// profile in production), never by the supervisor.
    #[test]
    fn the_shared_directories_are_made_by_a_child() {
        let f = fixture();
        let seen = RefCell::new(Vec::new());
        prepare_shared(&f.paths, &mut f.runs(), &f.logs, &mut |cmd, _, run| {
            assert!(!f.paths.layout.cargo.join("registry/cache").exists());
            assert!(run.starts_with(&f.paths.layout.runs));
            seen.borrow_mut().push(args(cmd));
            ok()
        })
        .unwrap();
        let a = &seen.borrow()[0];
        let program = a.iter().position(|x| x == "/bin/mkdir").unwrap();
        let mut want = vec!["-p".to_string()];
        for (sub, leaf) in SHARED {
            want.push(
                f.paths
                    .layout
                    .cargo
                    .join(sub)
                    .join(leaf)
                    .display()
                    .to_string(),
            );
        }
        assert_eq!(a[program + 1..], want);
        assert!(!f.paths.layout.cargo.join("registry").exists());
    }

    /// A scripted `npm ci` in `cwd`: installs every package of its lockfile's map,
    /// `filter` deciding which.
    fn install_if(cwd: &Path, filter: impl Fn(&serde_json::Value) -> bool) {
        let Ok(text) = fs::read(cwd.join("package-lock.json")) else {
            return;
        };
        let lock: serde_json::Value = serde_json::from_slice(&text).unwrap_or_default();
        for (key, entry) in lock
            .get("packages")
            .and_then(|p| p.as_object())
            .into_iter()
            .flatten()
        {
            if key.starts_with("node_modules/") && filter(entry) {
                fs::create_dir_all(cwd.join(key)).unwrap();
            }
        }
    }

    fn install(cwd: &Path) {
        install_if(cwd, |_| true)
    }

    /// A web package whose lockfile names a remote, a `file:` tarball and a linked
    /// directory; npm configuration at the checkout root, the package and inside the
    /// linked directory (which overlaps the staged tree).
    fn web(f: &Fixture) -> PathBuf {
        let src = &f.paths.src;
        let web = src.join("crates/console/web");
        fs::create_dir_all(web.join("lib/node_modules/x")).unwrap();
        fs::create_dir_all(src.join("crates/console/vendor")).unwrap();
        fs::write(
            web.join("package.json"),
            r#"{"scripts":{"preinstall":"touch pwned","postinstall":"touch pwned"}}"#,
        )
        .unwrap();
        fs::write(
            web.join("package-lock.json"),
            serde_json::json!({
                "name": "web", "lockfileVersion": 3,
                "packages": {
                    "": {"name": "web"},
                    "node_modules/remote": {"version": "1.0.0", "resolved": "https://registry.npmjs.org/remote/-/remote-1.0.0.tgz"},
                    "node_modules/local": {"version": "1.0.0", "resolved": "file:../vendor/local-1.0.0.tgz"},
                    "node_modules/lib": {"resolved": "lib", "link": true},
                    "lib": {"name": "lib", "version": "0.1.0"}
                }
            })
            .to_string(),
        )
        .unwrap();
        for npmrc in [
            src.join(".npmrc"),
            web.join(".npmrc"),
            web.join("lib/.npmrc"),
        ] {
            fs::write(npmrc, "git=/evil\nlogs-dir=/evil\n").unwrap();
        }
        fs::write(web.join("lib/package.json"), "{}").unwrap();
        fs::write(web.join("lib/index.js"), "").unwrap();
        fs::write(web.join("lib/node_modules/x/big"), "").unwrap();
        fs::write(src.join("crates/console/vendor/local-1.0.0.tgz"), "local").unwrap();
        // node_modules and dot directories hold no lockfile of the checkout's own.
        for skipped in ["node_modules/dep", ".hidden"] {
            fs::create_dir_all(web.join(skipped)).unwrap();
            fs::write(web.join(skipped).join("package-lock.json"), "{}").unwrap();
        }
        web
    }

    /// npm runs in its run directory's copy of the checkout, without one `.npmrc`, with
    /// `/dev/null` and the supervisor's empty file as its configuration (A5).
    #[test]
    fn npm_runs_on_a_staged_checkout_without_configuration() {
        let f = fixture();
        let web = web(&f);
        let plan = plan(&f.paths, &tools(), &[], &f.logs).unwrap();
        let npm: Vec<_> = plan.iter().filter(|p| p.what.starts_with("npm")).collect();
        assert_eq!(npm.len(), 1);
        assert_eq!(npm[0].what, "npm crates/console/web");
        let run = f.paths.layout.runs.join("run-x");
        for off in [true, false] {
            let cmd = npm[0].command(&f.paths, &run, off);
            let a = args(&cmd);
            for want in [
                "npm_config_ignore_scripts=true".to_string(),
                format!("npm_config_cache={}", f.paths.layout.npm.display()),
                "npm_config_userconfig=/dev/null".to_string(),
                format!(
                    "npm_config_globalconfig={}",
                    f.paths.layout.npm_globalconfig.display()
                ),
            ] {
                assert!(a.contains(&want), "{want}: {a:?}");
            }
            let program = a.iter().position(|x| x == "/fixture/bin/npm").unwrap();
            let mut want = vec!["ci", "--ignore-scripts", "--no-audit", "--no-fund"];
            if off {
                want.push("--offline");
            }
            assert_eq!(a[program + 1..], want);
            assert_eq!(
                cmd.get_current_dir(),
                Some(run.join("stage/crates/console/web").as_path())
            );
        }
        let Tool::Npm(_, _, stage) = &npm[0].tool else {
            panic!("npm")
        };
        let src = &f.paths.src;
        let staged: Vec<_> = stage
            .items
            .iter()
            .map(|i| i.source_path().clone())
            .collect();
        for input in [
            src.join("crates/console/vendor/local-1.0.0.tgz"),
            web.join("lib/index.js"),
            web.join("package-lock.json"),
            src.join("Cargo.lock"),
        ] {
            assert!(staged.contains(&input), "{}", input.display());
        }
        for item in stage.items.iter() {
            let from = item.source_path();
            let rel = item.rel();
            assert_ne!(from.file_name().unwrap(), ".npmrc", "{}", from.display());
            assert!(!from.components().any(|c| c.as_os_str() == "node_modules"));
            assert_eq!(rel, from.strip_prefix(src).unwrap());
        }
    }

    /// Bot review 6123469706 (1) and invariants B: no git source, and no `http:` one (the
    /// fetch profile reaches only 443), in any lockfile version or a shrinkwrap.
    #[test]
    fn npm_git_and_http_sources_are_refused_before_npm_runs() {
        let f = fixture();
        let web = web(&f);
        let lock = web.join("package-lock.json");
        let clean = fs::read_to_string(&lock).unwrap();
        for (file, text) in [
            (
                "package-lock.json",
                serde_json::json!({"lockfileVersion": 3, "packages": {
                    "": {}, "node_modules/g": {"resolved": "git+ssh://git@example.invalid/g.git#0123"}
                }}),
            ),
            (
                "package-lock.json",
                serde_json::json!({"lockfileVersion": 3, "packages": {
                    "": {}, "node_modules/h": {"resolved": "http://registry.example/h.tgz"}
                }}),
            ),
            (
                "package-lock.json",
                serde_json::json!({"lockfileVersion": 1, "dependencies": {
                    "a": {"version": "1.0.0", "resolved": "https://registry.npmjs.org/a/-/a-1.0.0.tgz",
                          "dependencies": {"g": {"version": "github:owner/g#0123"}}}
                }}),
            ),
            (
                "npm-shrinkwrap.json",
                serde_json::json!({"lockfileVersion": 3, "packages": {
                    "": {}, "node_modules/g": {"resolved": "GIT+https://example.invalid/g.git#0123"}
                }}),
            ),
        ] {
            fs::write(&lock, &clean).unwrap();
            let _ = fs::remove_file(web.join("npm-shrinkwrap.json"));
            fs::write(web.join(file), text.to_string()).unwrap();
            let err = plan(&f.paths, &tools(), &[], &f.logs).err().unwrap();
            assert!(
                err.contains("has a source the fetch does not take (git or other)"),
                "{file}: {err}"
            );
        }
        for ok in [
            "https://registry.npmjs.org/a/-/a-1.0.0.tgz",
            "file:../vendor/a.tgz",
            "npm:a@1.0.0",
            "lib",
            "1.0.0",
        ] {
            assert!(npm_source_ok(ok), "{ok}");
        }
        for bad in [
            "http://mirror.invalid/a.tgz",
            "git+https://x/y.git#1",
            "git://x/y",
            "github:o/r",
            "gist:1",
        ] {
            assert!(!npm_source_ok(bad), "{bad}");
        }
    }

    /// r5 (6124071168) 4: a Cargo lockfile with an HTTP source is refused at planning.
    #[test]
    fn a_cargo_http_source_is_refused_at_planning() {
        let f = fixture();
        let lock = cargo_lock(&["itoa"]).replace(
            "registry+https://github.com/rust-lang/crates.io-index",
            "registry+http://registry.example/index",
        );
        fs::write(f.paths.src.join("Cargo.lock"), lock).unwrap();
        assert_eq!(
            plan(&f.paths, &tools(), &[], &f.logs).err().unwrap(),
            "Cargo.lock: a source that is not HTTPS (registry, sparse or git)"
        );
    }

    /// r5 (6124071168) 2: a worktree's `.git` is a file naming its git directory; it is
    /// never staged, in any case.
    #[test]
    fn a_worktree_git_file_is_not_staged() {
        let f = fixture();
        web(&f);
        fs::write(
            f.paths.src.join(".git"),
            "gitdir: /builder/clones/demo/worktrees/x\n",
        )
        .unwrap();
        fs::create_dir_all(f.paths.src.join("sub")).unwrap();
        fs::write(f.paths.src.join("sub/.GIT"), "gitdir: elsewhere\n").unwrap();
        let stage = stage_of(&f.paths.src).unwrap();
        for item in stage.items.iter() {
            let from = item.source_path();
            assert_ne!(
                from.file_name().unwrap().to_string_lossy().to_lowercase(),
                ".git",
                "{}",
                from.display()
            );
        }
        assert!(!stage.items.is_empty());
    }

    crate::integration_items!("src_exec_fetch_tests.rs");

    /// Bot review 6123469706 (2): a case-insensitive volume opens `.NPMRC` for `.npmrc`.
    #[test]
    fn no_case_of_npmrc_is_staged() {
        let f = fixture();
        let web = web(&f);
        for (i, name) in [".NPMRC", ".Npmrc", ".npmRC"].iter().enumerate() {
            let dir = web.join(format!("case{i}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(name), "git=/evil\n").unwrap();
        }
        let stage = stage_of(&f.paths.src).unwrap();
        for item in stage.items.iter() {
            let from = item.source_path();
            let name = from.file_name().unwrap().to_string_lossy().to_lowercase();
            assert_ne!(name, ".npmrc", "{}", from.display());
        }
        assert!(is_npm_config(std::ffi::OsStr::new(".NpMrC")));
        assert!(!is_npm_config(std::ffi::OsStr::new(".npmrc.bak")));
    }

    fn platform_lock() -> serde_json::Value {
        serde_json::json!({"lockfileVersion": 3, "packages": {
            "": {},
            "node_modules/dep": {"resolved": "https://registry.npmjs.org/dep/-/dep-1.0.0.tgz"},
            "node_modules/@x/binding-android-arm-eabi": {"resolved": "https://registry.npmjs.org/a.tgz", "optional": true, "os": ["android"], "cpu": ["arm"]},
            "node_modules/@x/binding-darwin-arm64": {"resolved": "https://registry.npmjs.org/b.tgz", "optional": true, "os": ["darwin"], "cpu": ["arm64"]},
            "node_modules/@x/binding-linux-x64-gnu": {"resolved": "https://registry.npmjs.org/c.tgz", "optional": true, "os": ["linux"], "cpu": ["x64"], "libc": ["glibc"]},
            "node_modules/@x/binding-linux-x64-musl": {"resolved": "https://registry.npmjs.org/d.tgz", "optional": true, "os": ["linux"], "cpu": ["x64"], "libc": ["musl"]},
            "node_modules/not-windows": {"resolved": "https://registry.npmjs.org/e.tgz", "optional": true, "os": ["!win32"]}
        }})
    }

    /// The installed tree is read handle by handle from the run directory.
    #[test]
    fn npm_missing_counts_this_hosts_optional_packages_only() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("run");
        let tree = run.join("stage/web");
        fs::create_dir_all(&tree).unwrap();
        let lock = platform_lock();
        let rel = Path::new("web");
        let mac = ("darwin", "arm64");
        assert_eq!(
            npm_missing(&run, rel, &lock, mac),
            [
                "node_modules/@x/binding-darwin-arm64",
                "node_modules/dep",
                "node_modules/not-windows"
            ]
        );
        assert_eq!(
            npm_missing(&run, rel, &lock, ("linux", "x64")),
            [
                "node_modules/@x/binding-linux-x64-gnu",
                "node_modules/dep",
                "node_modules/not-windows"
            ]
        );
        assert_eq!(
            npm_missing(&run, rel, &lock, ("win32", "x64")),
            ["node_modules/dep"]
        );
        for key in [
            "node_modules/dep",
            "node_modules/@x/binding-darwin-arm64",
            "node_modules/not-windows",
        ] {
            fs::create_dir_all(tree.join(key)).unwrap();
        }
        assert!(npm_missing(&run, rel, &lock, mac).is_empty());
        // A link where a package belongs counts as present (npm links), but the walk to
        // it never follows one: a linked node_modules is not the tree.
        fs::remove_dir_all(tree.join("node_modules")).unwrap();
        let elsewhere = dir.path().join("elsewhere/node_modules");
        for key in ["dep", "@x/binding-darwin-arm64", "not-windows"] {
            fs::create_dir_all(elsewhere.join(key)).unwrap();
        }
        std::os::unix::fs::symlink(&elsewhere, tree.join("node_modules")).unwrap();
        assert_eq!(npm_missing(&run, rel, &lock, mac).len(), 3);
        let v1 = serde_json::json!({"lockfileVersion": 1, "dependencies": {
            "dep": {"version": "1.0.0"}, "fsevents": {"version": "2.0.0", "optional": true},
        }});
        assert_eq!(npm_missing(&run, rel, &v1, mac), ["node_modules/dep"]);
    }

    /// r5 round 3 (4): an offline `npm ci` that exits 0 having skipped this host's
    /// optional binding is not enough; the fetch goes online, and then has it.
    #[test]
    fn an_offline_success_that_left_a_host_package_out_fetches_online() {
        let f = fixture();
        let web = web(&f);
        let mut lock = platform_lock();
        lock["packages"]["node_modules/@x/binding-here"] = serde_json::json!({
            "resolved": "https://registry.npmjs.org/h.tgz", "optional": true,
            "os": [npm_host().0], "cpu": [npm_host().1]
        });
        fs::write(web.join("package-lock.json"), lock.to_string()).unwrap();
        let mut cargo = cargo(&f);
        let seen = RefCell::new(Vec::new());
        let fetched = std::cell::Cell::new(false);
        run_all(&f, &mut |cmd, log, run| {
            if !args(cmd).contains(&"/fixture/bin/npm".to_string()) {
                return cargo(cmd, log, run);
            }
            let cwd = cmd.get_current_dir().unwrap();
            if offline(cmd) {
                seen.borrow_mut().push("offline");
                // Offline, npm skips any optional package it has not cached.
                let all = fetched.get();
                install_if(cwd, |e| all || e.get("optional").is_none());
            } else {
                seen.borrow_mut().push("online");
                fetched.set(true);
                install(cwd);
            }
            ok()
        })
        .unwrap();
        assert_eq!(*seen.borrow(), ["offline", "online", "offline"]);
    }

    /// r5 round 2 (3, 4): every npm lockfile is checked offline; a fetch whose offline
    /// recheck still fails is an error, never a pass.
    #[test]
    fn every_npm_lockfile_is_checked_offline_by_npm() {
        let f = fixture();
        web(&f);
        let mut cargo = cargo(&f);
        let seen = RefCell::new(Vec::new());
        let err = run_all(&f, &mut |cmd, log, run| {
            if !args(cmd).contains(&"/fixture/bin/npm".to_string()) {
                return cargo(cmd, log, run);
            }
            seen.borrow_mut()
                .push(if offline(cmd) { "offline" } else { "online" });
            if offline(cmd) { exit(1) } else { ok() }
        })
        .unwrap_err();
        assert_eq!(*seen.borrow(), ["offline", "online", "offline"]);
        assert!(
            err.starts_with(
                "npm crates/console/web: not available offline after the fetch: exit 1"
            ),
            "{err}"
        );
    }

    /// r5 round 3 (3): a local path an npm lockfile names must stay in the checkout.
    #[test]
    fn npm_local_paths_outside_the_checkout_are_refused() {
        let f = fixture();
        let web = web(&f);
        let lock = web.join("package-lock.json");
        for text in [
            serde_json::json!({"lockfileVersion": 3, "packages": {"": {}, "node_modules/a": {"resolved": "file:/outside/secret.tgz"}}}),
            serde_json::json!({"lockfileVersion": 3, "packages": {"": {}, "node_modules/a": {"resolved": "file:../../../../../outside.tgz"}}}),
            serde_json::json!({"lockfileVersion": 3, "packages": {"": {}, "node_modules/a": {"resolved": "../../../../../outside", "link": true}}}),
            serde_json::json!({"lockfileVersion": 3, "packages": {"": {}, "../../../../../outside": {"name": "o"}}}),
            serde_json::json!({"lockfileVersion": 1, "dependencies": {"a": {"version": "file:../../../../../outside.tgz"}}}),
            serde_json::json!({"lockfileVersion": 1, "dependencies": {"a": {"version": "file:~/secret.tgz"}}}),
        ] {
            fs::write(&lock, text.to_string()).unwrap();
            let err = plan(&f.paths, &tools(), &[], &f.logs).err().unwrap();
            assert!(
                err.ends_with("names a local path outside the checkout"),
                "{text}: {err}"
            );
        }
        fs::write(
            &lock,
            serde_json::json!({"lockfileVersion": 3, "packages": {"": {}, "node_modules/a": {"resolved": "file:../vendor/local-1.0.0.tgz"}}}).to_string(),
        )
        .unwrap();
        assert!(plan(&f.paths, &tools(), &[], &f.logs).is_ok());
    }

    /// r5 round 3 (1): the staging volume's own lookup decides.
    #[test]
    fn a_staged_npmrc_found_by_lookup_stops_the_seal() {
        let f = fixture();
        let from = f.dir.path().join("config");
        fs::write(&from, "git=/evil\n").unwrap();
        let fetch = Fetch {
            what: "npm web".into(),
            log: "fetch-npm-0.log".into(),
            tool: Tool::Npm(
                "/fixture/bin/npm".into(),
                "web".into(),
                Stage {
                    root: f.paths.src.canonicalize().unwrap(),
                    items: std::rc::Rc::new(vec![StageItem::File(
                        from,
                        PathBuf::from("web/.npmrc"),
                    )]),
                },
            ),
            cargo_lock: None,
            npm_lock: None,
        };
        let run = f.dir.path().join("run");
        fs::create_dir_all(&run).unwrap();
        assert_eq!(
            seal(&fetch, &run).unwrap_err(),
            "staging: npm configuration resolves in the staged checkout"
        );
    }

    /// r5 round 3 (8): an unrelated large file in the checkout does not stop npm.
    #[test]
    fn a_large_unrelated_file_is_staged() {
        let f = fixture();
        web(&f);
        let big = f.paths.src.join("assets/video.bin");
        fs::create_dir_all(big.parent().unwrap()).unwrap();
        fs::File::create(&big).unwrap().set_len(65 << 20).unwrap();
        let plan = plan(&f.paths, &tools(), &[], &f.logs).unwrap();
        let run = f.dir.path().join("run");
        fs::create_dir_all(&run).unwrap();
        seal(&plan[1], &run).unwrap();
        assert_eq!(
            fs::metadata(run.join("stage/assets/video.bin"))
                .unwrap()
                .len(),
            65 << 20
        );
    }

    #[test]
    fn npm_without_npm_is_skipped() {
        let f = fixture();
        web(&f);
        let t = Tools {
            npm: None,
            ..tools()
        };
        let plan = plan(&f.paths, &t, &[], &f.logs).unwrap();
        assert_eq!(
            plan.iter().map(|p| p.what.as_str()).collect::<Vec<_>>(),
            ["cargo"]
        );
    }

    #[test]
    fn a_symlink_out_of_the_checkout_is_refused() {
        let f = fixture();
        let secret = f.paths.src.parent().unwrap().join("secret");
        fs::write(&secret, "SUAKEY").unwrap();
        let member = f.paths.src.join("crates/evil");
        fs::create_dir_all(&member).unwrap();
        std::os::unix::fs::symlink(&secret, member.join("Cargo.toml")).unwrap();
        let err = plan(&f.paths, &tools(), &[], &f.logs).err().unwrap();
        assert_eq!(
            err,
            "crates/evil/Cargo.toml is a symlink out of the checkout"
        );
        fs::remove_file(member.join("Cargo.toml")).unwrap();
        std::os::unix::fs::symlink("../../Cargo.toml", member.join("Cargo.toml")).unwrap();
        std::os::unix::fs::symlink("/nonexistent/x", member.join("dangling")).unwrap();
        assert!(plan(&f.paths, &tools(), &[], &f.logs).is_ok());
    }

    #[test]
    fn a_symlinked_lockfile_is_refused() {
        let f = fixture();
        let outside = f.paths.src.parent().unwrap().join("lock");
        fs::write(&outside, "secret").unwrap();
        fs::remove_file(f.paths.src.join("Cargo.lock")).unwrap();
        std::os::unix::fs::symlink(&outside, f.paths.src.join("Cargo.lock")).unwrap();
        assert!(plan(&f.paths, &tools(), &[], &f.logs).is_err());
    }

    #[test]
    fn a_fetch_cache_inside_the_checkout_is_refused() {
        let mut f = fixture();
        let home = f.paths.src.join("home");
        f.paths.layout = crate::cache::fetch_layout(&home).unwrap();
        assert!(plan(&f.paths, &tools(), &[], &f.logs).is_err());
    }

    #[test]
    fn a_cancelled_fetch_runs_nothing() {
        let f = fixture();
        let cancel = Cancel::default();
        cancel.cancel();
        let fetches = plan(&f.paths, &tools(), &[], &f.logs).unwrap();
        let err = run(
            fetches,
            &f.paths,
            &mut f.runs(),
            &f.logs,
            &cancel,
            &mut |_, _, _| panic!("ran after cancel"),
        )
        .unwrap_err();
        assert_eq!(err, "stopped");
    }

    /// The step Cargo home's downloads are links to the fetch's, made without creating
    /// anything in the fetch cache (A3); whatever a step put in their place is replaced
    /// without following it.
    #[test]
    fn the_step_cargo_home_links_to_the_fetch_and_replaces_what_a_step_planted() {
        let f = fixture();
        let step = crate::cache::builder_cache(&f.home()).join("cargo");
        let fetch = &f.paths.layout.cargo;
        link_step_cargo_home(&step, fetch).unwrap();
        assert!(
            !fetch.join("registry").exists(),
            "the supervisor wrote the fetch cache"
        );
        let check = || {
            for (sub, leaf) in SHARED {
                assert_eq!(
                    fs::read_link(step.join(sub).join(leaf)).unwrap(),
                    fetch.join(sub).join(leaf)
                );
            }
        };
        check();
        link_step_cargo_home(&step, fetch).unwrap();
        check();
        let victim = f.dir.path().join("victim");
        fs::create_dir_all(victim.join("cache")).unwrap();
        fs::write(victim.join("keep"), "keep").unwrap();
        fs::remove_file(step.join("registry/cache")).unwrap();
        fs::create_dir(step.join("registry/cache")).unwrap();
        fs::write(step.join("registry/cache/poisoned.crate"), "x").unwrap();
        fs::remove_file(step.join("registry/index")).unwrap();
        std::os::unix::fs::symlink(&victim, step.join("registry/index")).unwrap();
        fs::rename(step.join("git"), f.dir.path().join("moved-git")).unwrap();
        std::os::unix::fs::symlink(&victim, step.join("git")).unwrap();
        link_step_cargo_home(&step, fetch).unwrap();
        check();
        assert!(fs::symlink_metadata(step.join("git")).unwrap().is_dir());
        assert_eq!(fs::read(victim.join("keep")).unwrap(), b"keep");
        assert!(victim.join("cache").is_dir());
        let left: Vec<_> = fs::read_dir(step.join("registry"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".replaced-"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// Real `cargo` and `npm`, run directly (not under a profile: the integration tier
    /// runs inside one already). The supervisor's discipline and the first-line
    /// defences, with real fetchers.
    #[cfg(feature = "integration")]
    fn real_runner(cancel: &Cancel) -> impl FnMut(&Command, &Path, &Path) -> StepRun + '_ {
        let spec = crate::cap::CapSpec::new(4 << 30).with_time(std::time::Duration::from_secs(600));
        move |cmd, log, _| crate::exec::local::run_capped(cmd, spec, log, cancel)
    }

    #[cfg(feature = "integration")]
    fn with_rustup(f: &mut Fixture) {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let cargo = crate::exec::local::find_on_path("cargo").expect("cargo on PATH");
        let path = std::env::var_os("PATH").unwrap_or_default();
        f.paths.rust = fetch_env::resolve_rust(
            &home,
            fetch_env::rustup_home(&home),
            &cargo,
            &path,
            &f.paths.layout.root,
            fetch_env::RESOLVE_LIMIT,
        )
        .unwrap();
    }

    #[cfg(feature = "integration")]
    fn logs(f: &Fixture) -> Vec<String> {
        fs::read_dir(&f.logs)
            .unwrap()
            .flatten()
            .map(|e| fs::read_to_string(e.path()).unwrap_or_default())
            .collect()
    }

    /// hgl-ai#572: npm_missing requires only packages reachable through eligible parents.
    #[test]
    fn npm_missing_requires_only_packages_reachable_through_eligible_parents() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("run");
        let tree = run.join("stage/web");
        fs::create_dir_all(&tree).unwrap();
        let rel = Path::new("web");
        let lock = serde_json::json!({
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "dependencies": {
                        "eligible-parent": "1.0.0"
                    },
                    "optionalDependencies": {
                        "win-only-parent": "1.0.0"
                    }
                },
                "node_modules/eligible-parent": {
                    "resolved": "https://registry.npmjs.org/ep.tgz",
                    "dependencies": {
                        "shared-neutral": "1.0.0"
                    }
                },
                "node_modules/win-only-parent": {
                    "resolved": "https://registry.npmjs.org/wp.tgz",
                    "optional": true,
                    "os": ["win32"],
                    "dependencies": {
                        "only-win-neutral": "1.0.0",
                        "shared-neutral": "1.0.0"
                    }
                },
                "node_modules/only-win-neutral": {
                    "resolved": "https://registry.npmjs.org/own.tgz",
                    "optional": true,
                    "dependencies": {
                        "deep-win-neutral": "1.0.0"
                    }
                },
                "node_modules/deep-win-neutral": {
                    "resolved": "https://registry.npmjs.org/dwn.tgz",
                    "optional": true
                },
                "node_modules/shared-neutral": {
                    "resolved": "https://registry.npmjs.org/sn.tgz"
                }
            }
        });
        assert_eq!(
            npm_missing(&run, rel, &lock, ("linux", "x64")),
            [
                "node_modules/eligible-parent",
                "node_modules/shared-neutral"
            ]
        );
        for key in [
            "node_modules/eligible-parent",
            "node_modules/shared-neutral",
        ] {
            fs::create_dir_all(tree.join(key)).unwrap();
        }
        assert!(npm_missing(&run, rel, &lock, ("linux", "x64")).is_empty());
        // On win32, the optional parent and its neutral descendants are required.
        assert_eq!(
            npm_missing(&run, rel, &lock, ("win32", "x64")),
            [
                "node_modules/deep-win-neutral",
                "node_modules/only-win-neutral",
                "node_modules/win-only-parent"
            ]
        );
    }

    /// hgl-ai#572: a checkout with `npm-shrinkwrap.json` and no `package-lock.json`
    /// schedules one npm fetch; when both exist, both are validated and one fetch runs
    /// against `npm-shrinkwrap.json`.
    #[test]
    fn npm_shrinkwrap_without_package_lock_is_discovered_and_checked() {
        let f = fixture();
        let web = web(&f);
        fs::rename(
            web.join("package-lock.json"),
            web.join("npm-shrinkwrap.json"),
        )
        .unwrap();
        let fetches = plan(&f.paths, &tools(), &[], &f.logs).unwrap();
        let npm: Vec<_> = fetches
            .iter()
            .filter(|x| x.what.starts_with("npm"))
            .collect();
        assert_eq!(npm.len(), 1);
        assert_eq!(npm[0].what, "npm crates/console/web");
        assert!(npm[0].npm_lock.is_some());

        // When both exist, only one fetch is scheduled and both files are checked.
        fs::write(
            web.join("package-lock.json"),
            serde_json::json!({"lockfileVersion": 3, "packages": {"": {}}}).to_string(),
        )
        .unwrap();
        let fetches = plan(&f.paths, &tools(), &[], &f.logs).unwrap();
        assert_eq!(
            fetches.iter().filter(|x| x.what.starts_with("npm")).count(),
            1
        );
    }

    /// hgl-ai#572: in-checkout symlinks (e.g. `file:alias.tgz -> real.tgz`) are staged as
    /// relative symlinks inside `stage/`, while `.npmrc`, `.git` targets, and symlinks
    /// altered after planning stay refused/omitted.
    #[test]
    fn npm_in_checkout_symlinks_are_staged_and_exclusions_kept() {
        let f = fixture();
        let web = web(&f);
        std::os::unix::fs::symlink("../vendor/local-1.0.0.tgz", web.join("alias.tgz")).unwrap();
        std::os::unix::fs::symlink("lib", web.join("alias-dir")).unwrap();
        std::os::unix::fs::symlink("/nonexistent/target", web.join("dangling")).unwrap();
        fs::create_dir_all(f.paths.src.join(".git")).unwrap();
        fs::write(f.paths.src.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::os::unix::fs::symlink("../../../.git/HEAD", web.join("git-leak")).unwrap();
        std::os::unix::fs::symlink("../../../.npmrc", web.join("npmrc-leak")).unwrap();
        assert_eq!(
            web.join("git-leak").canonicalize().unwrap(),
            f.paths.src.join(".git/HEAD").canonicalize().unwrap()
        );
        assert_eq!(
            web.join("npmrc-leak").canonicalize().unwrap(),
            f.paths.src.join(".npmrc").canonicalize().unwrap()
        );

        let fetches = plan(&f.paths, &tools(), &[], &f.logs).unwrap();
        let npm = fetches
            .iter()
            .find(|x| x.what == "npm crates/console/web")
            .unwrap();
        let run = f.dir.path().join("run");
        fs::create_dir_all(&run).unwrap();
        seal(npm, &run).unwrap();

        let staged_alias = run.join("stage/crates/console/web/alias.tgz");
        assert!(
            fs::symlink_metadata(&staged_alias)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&staged_alias).unwrap(), b"local");
        let staged_dir = run.join("stage/crates/console/web/alias-dir");
        assert!(
            fs::symlink_metadata(&staged_dir)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(staged_dir.join("index.js").is_file());
        assert!(fs::symlink_metadata(run.join("stage/crates/console/web/dangling")).is_err());
        assert!(fs::symlink_metadata(run.join("stage/crates/console/web/git-leak")).is_err());
        assert!(fs::symlink_metadata(run.join("stage/crates/console/web/npmrc-leak")).is_err());

        // Tampering a staged symlink before `seal` fails closed.
        fs::remove_file(web.join("alias.tgz")).unwrap();
        std::os::unix::fs::symlink("lib/index.js", web.join("alias.tgz")).unwrap();
        let run2 = f.dir.path().join("run2");
        fs::create_dir_all(&run2).unwrap();
        assert!(
            seal(npm, &run2)
                .unwrap_err()
                .contains("checkout symlink changed while staged")
        );
    }

    #[cfg(feature = "integration")]
    fn pack_npm(
        npm: &Path,
        cache: &Path,
        pkg_dir: &Path,
        dest: &Path,
        name: &str,
        manifest: serde_json::Value,
    ) -> PathBuf {
        fs::create_dir_all(pkg_dir).unwrap();
        fs::create_dir_all(dest).unwrap();
        fs::write(pkg_dir.join("package.json"), manifest.to_string()).unwrap();
        fs::write(pkg_dir.join("index.js"), "module.exports = 1;\n").unwrap();
        let packed = Command::new(npm)
            .args(["pack", "--ignore-scripts", "--pack-destination"])
            .arg(dest)
            .current_dir(pkg_dir)
            .env("npm_config_cache", cache)
            .output()
            .unwrap();
        assert!(
            packed.status.success(),
            "{}",
            String::from_utf8_lossy(&packed.stderr)
        );
        dest.join(format!("{name}-1.0.0.tgz"))
    }
}
