//! The dependency-fetch phase of a profiled macOS builder (hgl-ai#555). Recipe steps run
//! in the loopback-only builder-step profile and read their dependencies offline, so the
//! builder fetches them first, with network.
//!
//! The boundary is the invariants note on hgl-ai#555 (A and B). Every fetcher is a child
//! under the Seatbelt fetch profile ([`hgl_ai_seatbelt::fetch_launch`]), which can write
//! only the fetch cache's `cargo/`, `npm/` and its own run directory `runs/<random>/`.
//! The supervisor (this module, unconfined):
//! - A2: writes a run directory (its `home/`, the npm stage) only before that run's one
//!   child starts, and never again; each fetcher invocation gets a fresh run directory,
//!   removed afterwards through `runs/`'s handle ([`hgl_ai_seatbelt::remove_run_dir`]).
//! - A3: writes nothing into `cargo/` or `npm/`; the directories steps link to are made
//!   by a child under the profile ([`prepare_shared`]).
//! - A4: reads those trees only to verify, handle by handle from a pinned root, never
//!   following a link ([`hgl_ai_seatbelt::at`], [`hgl_ai_seatbelt::deps::cargo_gaps`],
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
use hgl_ai_seatbelt::fetch_env;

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
            hgl_ai_proto::redact::single_line(&e.to_string(), 160)
        )
    })?;
    let refuse = |key: &str| {
        Err(format!(
            "{what}: {} has a source the fetch does not take (git or other); only registry, tarball and local sources",
            hgl_ai_proto::redact::single_line(key, 120)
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
            hgl_ai_proto::redact::single_line(key, 120)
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
    let dir = hgl_ai_seatbelt::at::open_pinned(run).ok();
    let present = |key: &str| {
        dir.as_ref()
            .is_some_and(|d| hgl_ai_seatbelt::at::exists(d, &base.join(key)))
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
    /// The checkout.
    pub src: PathBuf,
    /// The fetch cache: `cargo/` and `npm/` fetch-writable, the rest the supervisor's.
    pub layout: hgl_ai_seatbelt::FetchLayout,
    /// What Cargo runs: the rustup home and, for a rustup proxy, its default toolchain
    /// (hgl-ai#611), resolved once by the builder.
    pub rust: hgl_ai_seatbelt::fetch_env::Rust,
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
    Cargo(PathBuf),
    /// npm, and the lockfile's directory relative to the checkout.
    Npm(PathBuf, PathBuf, Stage),
}

/// One fetch: offline, else online then offline again, each in a fresh run directory.
pub(crate) struct Fetch {
    /// `cargo`, or `npm <dir>` (the lockfile's directory in the checkout).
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
            Tool::Cargo(cargo) => {
                vars.extend(fetch_env::cargo(&p.layout.cargo, &p.rust));
                let mut cmd = fetch_env::command(cargo, run, &vars);
                cmd.args(["fetch", "--locked"]);
                if offline {
                    cmd.arg("--offline");
                }
                cmd.arg("--manifest-path").arg(p.src.join("Cargo.toml"));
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

fn bounded_read(path: &Path) -> Result<Vec<u8>, String> {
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
    hgl_ai_proto::redact::single_line(&rel, 160)
}

/// What a checkout holds for the fetch.
struct Survey {
    /// Every directory of the checkout's own holding `package-lock.json` or `npm-shrinkwrap.json`.
    npm_dirs: Vec<PathBuf>,
    /// The first symlink that leads out of the checkout.
    escape: Option<String>,
}

fn survey(src: &Path) -> Result<Survey, String> {
    let root = src
        .canonicalize()
        .map_err(|e| format!("the checkout: {e}"))?;
    let mut npm_dirs = std::collections::BTreeSet::new();
    let mut escape = None;
    let mut seen = 0usize;
    // Every directory is looked at for symlinks (a Cargo member may be anywhere); only
    // those `own` hold the checkout's own lockfiles.
    let mut todo = vec![(src.to_path_buf(), 0usize, true)];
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
/// [`run`], [`prepare_shared`] and the source staging name them: `fetch-cargo`,
/// `fetch-npm-N` (each also with `-offline`), `fetch-cargo-repair`, `fetch-prepare`, and
/// a source's `fetch-download-NAME` and `fetch-extract-NAME`, then `.log` (hgl-ai#611:
/// `build log` reads them).
pub(crate) fn is_fetch_log(name: &str) -> bool {
    let Some(stem) = name
        .strip_prefix("fetch-")
        .and_then(|s| s.strip_suffix(".log"))
    else {
        return false;
    };
    if stem == "prepare" || stem == "cargo-repair" {
        return true;
    }
    if let Some(source) = stem
        .strip_prefix("download-")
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
        || stem.strip_prefix("npm-").is_some_and(|n| {
            !n.is_empty()
                && n.len() <= 4
                && n.bytes().all(|b| b.is_ascii_digit())
                && (n == "0" || !n.starts_with('0'))
        })
}

/// The fetches `p.src` needs: one for its `Cargo.lock`, one for each
/// `package-lock.json`. Each checks offline before it fetches.
pub(crate) fn plan(p: &Paths, tools: &Tools) -> Result<Vec<Fetch>, String> {
    if p.layout.root.starts_with(&p.src) {
        return Err("the fetch cache is inside the checkout".into());
    }
    let survey = survey(&p.src)?;
    let mut out = Vec::new();
    let cargo_lock = p.src.join("Cargo.lock");
    if std::fs::symlink_metadata(&cargo_lock).is_ok() {
        let lock = String::from_utf8(bounded_read(&cargo_lock)?)
            .map_err(|_| "Cargo.lock is not UTF-8".to_string())?;
        bounded_read(&p.src.join("Cargo.toml"))?;
        // Validates the lockfile's names before anything uses them.
        hgl_ai_seatbelt::deps::cargo_gaps(&p.layout.cargo, &lock)?;
        let cargo = tools
            .cargo
            .clone()
            .ok_or("the checkout has a Cargo.lock and cargo is not on PATH")?;
        out.push(Fetch {
            what: "cargo".into(),
            log: "fetch-cargo.log".into(),
            tool: Tool::Cargo(cargo),
            cargo_lock: Some(lock),
            npm_lock: None,
        });
    }
    let stage = match (&survey.npm_dirs[..], tools.npm.as_deref()) {
        ([], _) => None,
        (_, None) => {
            // The step that needs npm reports it missing; nothing to fill here.
            tracing::warn!("npm is not on PATH; the npm cache is not filled");
            None
        }
        (_, Some(_)) => Some(stage_of(&p.src)?),
    };
    if let (Some(stage), Some(npm)) = (&stage, tools.npm.as_deref()) {
        for (i, dir) in survey.npm_dirs.iter().enumerate() {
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
    match survey.escape {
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
        return Some(hgl_ai_proto::redact::single_line(e, 384));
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
        let gaps = hgl_ai_seatbelt::deps::cargo_gaps(&p.layout.cargo, lock)?;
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
            hgl_ai_proto::redact::single_line(first, 120)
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
pub(crate) struct LayoutRuns<'a>(pub &'a hgl_ai_seatbelt::FetchLayout);

impl Runs for LayoutRuns<'_> {
    fn create(&mut self) -> Result<PathBuf, String> {
        hgl_ai_seatbelt::new_run_dir(self.0).map_err(|e| format!("a run directory: {e}"))
    }
    fn remove(&mut self, run: &Path) {
        if let Err(e) = hgl_ai_seatbelt::remove_run_dir(self.0, run) {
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
    if let Err(e) = hgl_ai_seatbelt::remove_at(dir, &aside) {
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
mod tests {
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
        let layout = hgl_ai_seatbelt::fetch_layout(&home).unwrap();
        let paths = Paths {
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
        let src = f.paths.src.clone();
        move |cmd, _, _| {
            let lock = fs::read_to_string(src.join("Cargo.lock")).unwrap();
            if offline(cmd) {
                let gaps = hgl_ai_seatbelt::deps::cargo_gaps(&home, &lock).unwrap();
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
        let fetches = plan(&f.paths, &tools())?;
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

    #[test]
    fn cargo_runs_in_its_run_directory_with_a_clean_environment() {
        let f = fixture();
        let plan = plan(&f.paths, &tools()).unwrap();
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
            want.push(f.paths.src.join("Cargo.toml").display().to_string());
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
        let step_cache = hgl_ai_seatbelt::builder_cache(&f.home());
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
        let plan = plan(&f.paths, &tools()).unwrap();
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
                let cargo = matches!(fetch.tool, Tool::Cargo(_));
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
        let plan = plan(&f.paths, &tools()).unwrap();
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
        let err = plan(&f.paths, &tools()).err().unwrap();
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
        let err = plan(&f.paths, &Tools::default()).err().unwrap();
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
        let fetches = plan(&f.paths, &tools()).unwrap();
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
        let npm = plan(&f.paths, &tools())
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
        let step = hgl_ai_seatbelt::builder_cache(&f.home()).join("cargo");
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
        let plan = plan(&f.paths, &tools()).unwrap();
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
            let err = plan(&f.paths, &tools()).err().unwrap();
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
            plan(&f.paths, &tools()).err().unwrap(),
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

    /// hgl-ai#578: the copier ends before an offline retry reuses its log, even when an
    /// unrecorded child's descendant still holds stdout. Real processes: the integration tier.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_fetch_log_copier_ends_before_its_log_is_reused() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("fetch.log");
        let pid = dir.path().join("descendant.pid");
        let ready = dir.path().join("descendant.ready");
        let release = dir.path().join("descendant.release");
        let mut first = Command::new("/bin/sh");
        first.arg("-c").arg(format!(
            "(: > '{ready}'; while [ ! -e '{release}' ]; do sleep 0.05; done; echo late) & \
             echo $! > '{pid}'; while [ ! -e '{ready}' ]; do sleep 0.05; done; echo first",
            ready = ready.display(),
            release = release.display(),
            pid = pid.display(),
        ));
        let spec = hgl_ai_cap::CapSpec::new(1 << 30).with_time(std::time::Duration::from_secs(60));
        let (done, finished) = std::sync::mpsc::channel();
        let running = {
            let log = log.clone();
            std::thread::spawn(move || {
                let r =
                    crate::exec::local::run_capped_piped(&first, spec, &log, &Cancel::default());
                done.send(r).unwrap();
            })
        };
        let r = finished
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the first attempt returned while its descendant held stdout");
        running.join().unwrap();
        assert_eq!(r.exit, Some(0), "{r:?}");
        assert_eq!(fs::read_to_string(&log).unwrap(), "first\n");
        let descendant: u32 = fs::read_to_string(&pid).unwrap().trim().parse().unwrap();
        let alive = || hgl_ai_cap::procs::get(descendant).is_some_and(|p| !p.zombie);
        assert!(alive(), "the descendant still holds the first pipe");

        let mut second = Command::new("/bin/sh");
        second.args(["-c", "echo second"]);
        let r = crate::exec::local::run_capped_piped(&second, spec, &log, &Cancel::default());
        assert_eq!(r.exit, Some(0), "{r:?}");
        assert_eq!(fs::read_to_string(&log).unwrap(), "second\n");

        fs::write(&release, b"").unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while alive() {
            assert!(
                std::time::Instant::now() < end,
                "the descendant did not exit"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        // Let an abandoned copier, the defect being tested, consume the late output.
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(fs::read_to_string(&log).unwrap(), "second\n");
    }

    /// r5 (6124071168) 1, A5: a fetch child writes a pipe; the supervisor alone holds
    /// the log file. Real processes: the integration tier.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_fetch_child_gets_a_pipe_not_the_log_file() {
        let f = fixture();
        let log = f.logs.join("fetch-x.log");
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            // stdout's own type (BSD or GNU stat): a pipe reads as a FIFO.
            // (fd 3: inside $(...), fd 1 is the substitution's own pipe).
            "exec 3>&1; if [ \"$(uname)\" = Darwin ]; then t=$(stat -L -f %HT /dev/fd/3); else t=$(stat -L -c %F /dev/fd/3); fi; \
             case \"$t\" in *ifo*|*IFO*) echo piped; echo err >&2;; *) echo file;; esac",
        ]);
        let spec = hgl_ai_cap::CapSpec::new(1 << 30).with_time(std::time::Duration::from_secs(60));
        let r = crate::exec::local::run_capped_piped(&cmd, spec, &log, &Cancel::default());
        assert_eq!(r.exit, Some(0), "{r:?}");
        let text = fs::read_to_string(&log).unwrap();
        assert!(text.contains("piped") && text.contains("err"), "{text}");
        assert!(!text.contains("file"), "{text}");
        // The step runner, by contrast, hands the log file itself over.
        let r = crate::exec::local::run_capped(&cmd, spec, &log, &Cancel::default());
        assert_eq!(r.exit, Some(0));
        assert!(fs::read_to_string(&log).unwrap().contains("file"));
    }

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
            serde_json::json!({"lockfileVersion": 3, "packages": {"": {}, "node_modules/a": {"resolved": "file:/Users/x/secret.tgz"}}}),
            serde_json::json!({"lockfileVersion": 3, "packages": {"": {}, "node_modules/a": {"resolved": "file:../../../../../outside.tgz"}}}),
            serde_json::json!({"lockfileVersion": 3, "packages": {"": {}, "node_modules/a": {"resolved": "../../../../../outside", "link": true}}}),
            serde_json::json!({"lockfileVersion": 3, "packages": {"": {}, "../../../../../outside": {"name": "o"}}}),
            serde_json::json!({"lockfileVersion": 1, "dependencies": {"a": {"version": "file:../../../../../outside.tgz"}}}),
            serde_json::json!({"lockfileVersion": 1, "dependencies": {"a": {"version": "file:~/secret.tgz"}}}),
        ] {
            fs::write(&lock, text.to_string()).unwrap();
            let err = plan(&f.paths, &tools()).err().unwrap();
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
        assert!(plan(&f.paths, &tools()).is_ok());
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
        let plan = plan(&f.paths, &tools()).unwrap();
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
        let plan = plan(&f.paths, &t).unwrap();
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
        let err = plan(&f.paths, &tools()).err().unwrap();
        assert_eq!(
            err,
            "crates/evil/Cargo.toml is a symlink out of the checkout"
        );
        fs::remove_file(member.join("Cargo.toml")).unwrap();
        std::os::unix::fs::symlink("../../Cargo.toml", member.join("Cargo.toml")).unwrap();
        std::os::unix::fs::symlink("/nonexistent/x", member.join("dangling")).unwrap();
        assert!(plan(&f.paths, &tools()).is_ok());
    }

    #[test]
    fn a_symlinked_lockfile_is_refused() {
        let f = fixture();
        let outside = f.paths.src.parent().unwrap().join("lock");
        fs::write(&outside, "secret").unwrap();
        fs::remove_file(f.paths.src.join("Cargo.lock")).unwrap();
        std::os::unix::fs::symlink(&outside, f.paths.src.join("Cargo.lock")).unwrap();
        assert!(plan(&f.paths, &tools()).is_err());
    }

    #[test]
    fn a_fetch_cache_inside_the_checkout_is_refused() {
        let mut f = fixture();
        let home = f.paths.src.join("home");
        f.paths.layout = hgl_ai_seatbelt::fetch_layout(&home).unwrap();
        assert!(plan(&f.paths, &tools()).is_err());
    }

    #[test]
    fn a_cancelled_fetch_runs_nothing() {
        let f = fixture();
        let cancel = Cancel::default();
        cancel.cancel();
        let fetches = plan(&f.paths, &tools()).unwrap();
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
        let step = hgl_ai_seatbelt::builder_cache(&f.home()).join("cargo");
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
    #[cfg(feature = "integration-tests")]
    fn real_runner(cancel: &Cancel) -> impl FnMut(&Command, &Path, &Path) -> StepRun + '_ {
        let spec = hgl_ai_cap::CapSpec::new(4 << 30).with_time(std::time::Duration::from_secs(600));
        move |cmd, log, _| crate::exec::local::run_capped(cmd, spec, log, cancel)
    }

    /// hgl-ai#611: a rustup proxy's default toolchain is resolved by the builder, from a
    /// neutral directory, with no auto-install; a proxy without a home or a default
    /// stops planning, named. A cargo that is not the proxy gets no toolchain. Scripted
    /// `rustup` stand-ins, run as real processes.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_rustup_proxy_gets_its_default_toolchain_or_stops_planning() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("bin");
        let other = d.path().join("other");
        let rustup_home = d.path().join("rustup-home");
        let neutral = d.path().join("neutral");
        for dir in [&bin, &other, &rustup_home, &neutral] {
            fs::create_dir_all(dir).unwrap();
        }
        let seen = d.path().join("seen");
        let script = |out: &str, code: i32| {
            format!(
                "#!/bin/sh\necho \"$PWD $RUSTUP_HOME $RUSTUP_AUTO_INSTALL $0 $*\" > '{}'\nprintf '{out}'\nexit {code}\n",
                seen.display()
            )
        };
        let write = |path: &Path, body: &str| {
            fs::write(path, body).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        // rustup-init's proxy: a link to rustup. The rustup stand-in is a link to
        // `/bin/sh`, and its scripted behaviour is the `show` file in the resolve's
        // neutral directory, which the shell reads (`sh show active-toolchain`) rather
        // than the kernel execs. Exec'ing a script the moment it is written races the
        // builder's spawn with ETXTBSY (hgl-ai#943); `/bin/sh` is a long-installed
        // binary, so the kernel never execs a just-written file here.
        std::os::unix::fs::symlink("/bin/sh", bin.join("rustup")).unwrap();
        std::os::unix::fs::symlink("rustup", bin.join("cargo")).unwrap();
        write(&other.join("cargo"), "#!/bin/sh\n");
        let path = std::ffi::OsString::from(bin.as_os_str());
        let home = d.path();
        let resolve = |rh: Option<PathBuf>, cargo: &Path| {
            fetch_env::resolve_rust(home, rh, cargo, &path, &neutral, fetch_env::RESOLVE_LIMIT)
                .map_err(|e| e.to_string())
        };
        write(
            &neutral.join("show"),
            &script("stable-aarch64-apple-darwin (default)\\n", 0),
        );
        let rust = resolve(Some(rustup_home.clone()), &bin.join("cargo")).unwrap();
        assert_eq!(
            rust.toolchain.as_deref(),
            Some("stable-aarch64-apple-darwin")
        );
        assert_eq!(rust.rustup_home.as_deref(), Some(rustup_home.as_path()));
        assert_eq!(
            fs::read_to_string(&seen).unwrap().trim(),
            format!(
                "{} {} 0 show active-toolchain",
                neutral.canonicalize().unwrap().display(),
                rustup_home.display()
            )
        );
        let not_proxy = resolve(Some(rustup_home.clone()), &other.join("cargo")).unwrap();
        assert_eq!(not_proxy.toolchain, None);
        let err = resolve(None, &bin.join("cargo")).unwrap_err();
        assert!(err.contains("RUSTUP_HOME"), "{err}");
        write(&neutral.join("show"), &script("", 1));
        let err = resolve(Some(rustup_home.clone()), &bin.join("cargo")).unwrap_err();
        assert!(err.contains("no default toolchain"), "{err}");
        write(&neutral.join("show"), &script("x;y (default)\\n", 0));
        assert!(resolve(Some(rustup_home), &bin.join("cargo")).is_err());
        // hgl-ai#617: a standalone Cargo beside rustup, no rustup home: not the proxy, no
        // toolchain, and planning goes on (rustup is not run).
        let standalone = d.path().join("standalone");
        fs::create_dir_all(&standalone).unwrap();
        write(&standalone.join("rustup"), &script("", 1));
        write(&standalone.join("cargo"), "#!/bin/sh\necho cargo 1.98.1\n");
        let _ = fs::remove_file(&seen);
        let path = std::ffi::OsString::from(standalone.as_os_str());
        let resolve_in = |path: &std::ffi::OsStr, cargo: &Path, limit| {
            fetch_env::resolve_rust(home, None, cargo, path, &neutral, limit)
        };
        let rust = resolve_in(&path, &standalone.join("cargo"), fetch_env::RESOLVE_LIMIT).unwrap();
        assert_eq!(rust, fetch_env::Rust::default());
        assert!(!seen.exists(), "rustup ran for a standalone cargo");
        // A launcher that picks its tool by argument (`exec "/usr/bin/env" cargo "$@"`):
        // the two wrappers are different tools, so a standalone cargo is not the proxy.
        let launched = d.path().join("launched");
        fs::create_dir_all(&launched).unwrap();
        let env = d.path().join("env");
        write(&env, "#!/bin/sh\nexec \"$@\"\n");
        for tool in ["cargo", "rustup"] {
            let body = format!("#!/bin/sh\nexec \"{}\" {tool} \"$@\"\n", env.display());
            write(&launched.join(tool), &body);
        }
        let path = std::ffi::OsString::from(launched.as_os_str());
        let rust = resolve_in(&path, &launched.join("cargo"), fetch_env::RESOLVE_LIMIT).unwrap();
        assert_eq!(rust, fetch_env::Rust::default());
        assert!(!seen.exists(), "rustup ran for a launched standalone cargo");
        // Different `TOOL` assignments to one shared launcher: standalone Cargo and
        // rustup are distinct tools, so Cargo is not classified as a proxy (hgl-ai#627).
        let tool_launched = d.path().join("tool-launched");
        fs::create_dir_all(&tool_launched).unwrap();
        let launcher = d.path().join("launcher");
        write(
            &launcher,
            "#!/bin/sh\n[ \"$TOOL\" = cargo ] && exit 0\nexec \"$@\"\n",
        );
        for tool in ["cargo", "rustup"] {
            let body = format!(
                "#!/bin/sh\nTOOL={tool} exec \"{}\" \"$@\"\n",
                launcher.display()
            );
            write(&tool_launched.join(tool), &body);
        }
        let path = std::ffi::OsString::from(tool_launched.as_os_str());
        let rust = resolve_in(
            &path,
            &tool_launched.join("cargo"),
            fetch_env::RESOLVE_LIMIT,
        )
        .unwrap();
        assert_eq!(rust, fetch_env::Rust::default());
        assert!(
            !seen.exists(),
            "rustup ran for a TOOL-launched standalone cargo"
        );
    }

    /// hgl-ai#617: rustup's resolution is bounded: a rustup still running at its limit
    /// is killed and named; with no time left, rustup is not started. Real processes.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn the_rustup_resolution_is_bounded() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let (bin, rh, neutral) = (
            d.path().join("bin"),
            d.path().join("rh"),
            d.path().join("n"),
        );
        for dir in [&bin, &rh, &neutral] {
            fs::create_dir_all(dir).unwrap();
        }
        let started = d.path().join("started");
        // The rustup stand-in is a link to `/bin/sh` whose scripted behaviour is the
        // `show` file in the resolve's neutral directory (hgl-ai#943: exec'ing a
        // script the moment it is written races the builder's spawn with ETXTBSY).
        fs::write(
            neutral.join("show"),
            format!("#!/bin/sh\n: > '{}'\nexec sleep 30\n", started.display()),
        )
        .unwrap();
        fs::set_permissions(neutral.join("show"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("/bin/sh", bin.join("rustup")).unwrap();
        std::os::unix::fs::symlink("rustup", bin.join("cargo")).unwrap();
        let path = std::ffi::OsString::from(bin.as_os_str());
        let resolve = |limit| {
            fetch_env::resolve_rust(
                d.path(),
                Some(rh.clone()),
                &bin.join("cargo"),
                &path,
                &neutral,
                limit,
            )
        };
        assert_eq!(
            resolve(std::time::Duration::ZERO),
            Err(fetch_env::ResolveError::TimedOut)
        );
        assert!(!started.exists(), "rustup started with no time left");
        // hgl-ai#649: whether the helper starts before its limit is the scheduler's
        // call, so only the bound is asserted. The helper's `sleep 30` holds rustup's
        // stdout; returning well before then means it was killed, not waited for.
        let t = std::time::Instant::now();
        assert_eq!(
            resolve(std::time::Duration::from_millis(300)),
            Err(fetch_env::ResolveError::TimedOut)
        );
        assert!(
            t.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            t.elapsed()
        );
        // hgl-ai#627: a child (without `exec`) or background descendant holding inherited
        // stdout cannot keep `resolve_rust` waiting past its timeout or exit.
        fs::write(neutral.join("show"), "#!/bin/sh\nsleep 30\n").unwrap();
        fs::set_permissions(neutral.join("show"), fs::Permissions::from_mode(0o755)).unwrap();
        let t = std::time::Instant::now();
        assert_eq!(
            resolve(std::time::Duration::from_millis(100)),
            Err(fetch_env::ResolveError::TimedOut)
        );
        assert!(
            t.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            t.elapsed()
        );
        let pidfile = d.path().join("bg.pid");
        struct KillPid(PathBuf);
        impl Drop for KillPid {
            fn drop(&mut self) {
                if let Ok(text) = fs::read_to_string(&self.0)
                    && let Ok(pid) = text.trim().parse::<libc::pid_t>()
                {
                    // SAFETY: `pid` is the background `sleep 30` spawned by this test.
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
        }
        let _bg = KillPid(pidfile.clone());
        fs::write(
            neutral.join("show"),
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\necho 'stable-aarch64-apple-darwin (default)'\n",
                pidfile.display()
            ),
        )
        .unwrap();
        fs::set_permissions(neutral.join("show"), fs::Permissions::from_mode(0o755)).unwrap();
        let t = std::time::Instant::now();
        let rust = resolve(std::time::Duration::from_secs(30)).unwrap();
        assert_eq!(
            rust.toolchain.as_deref(),
            Some("stable-aarch64-apple-darwin")
        );
        assert!(
            t.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            t.elapsed()
        );
    }

    /// hgl-ai#617: node's CA-bundle check passes a bundle of certificates and fails an
    /// empty, a junk or an unterminated one, where node lists its extra certificates and where it
    /// cannot (the API removed). Real node.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn the_node_ca_check_never_passes_unchecked() {
        let node = crate::exec::local::find_on_path("node").expect("node on PATH");
        let bundle = [
            "/etc/ssl/cert.pem",
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
        ]
        .into_iter()
        .map(Path::new)
        .find(|p| p.is_file())
        .expect("a system CA bundle");
        let d = tempfile::tempdir().unwrap();
        let empty = d.path().join("empty.pem");
        fs::write(&empty, "").unwrap();
        let junk = d.path().join("junk.pem");
        fs::write(
            &junk,
            "-----BEGIN CERTIFICATE-----\nnot base64\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        // One CA, complete; indented markers and missing END lines load zero extra CAs
        // in Node 22 and must fail the fallback too (r6, #618 / #627).
        let text = fs::read_to_string(bundle).unwrap();
        let begin = text.find("-----BEGIN CERTIFICATE-----").unwrap();
        let end = "-----END CERTIFICATE-----";
        let close = begin + text[begin..].find(end).unwrap();
        let one_text = format!("{}\n", &text[begin..close + end.len()]);
        let one = d.path().join("one.pem");
        fs::write(&one, &one_text).unwrap();
        let indented_begin = d.path().join("indented-begin.pem");
        fs::write(&indented_begin, format!(" {one_text}")).unwrap();
        let indented_end = d.path().join("indented-end.pem");
        fs::write(&indented_end, one_text.replace(end, &format!(" {end}"))).unwrap();
        let truncated = d.path().join("truncated.pem");
        fs::write(&truncated, &text[begin..close]).unwrap();
        for api in ["", "require('tls').getCACertificates=undefined;"] {
            let script = format!("{api}{}", fetch_env::NODE_CA_CHECK);
            for (file, ok) in [
                (bundle, true),
                (one.as_path(), true),
                (indented_begin.as_path(), false),
                (indented_end.as_path(), false),
                (truncated.as_path(), false),
                (empty.as_path(), false),
                (junk.as_path(), false),
            ] {
                let status = Command::new(&node)
                    .args(["-e", &script])
                    .env("NODE_EXTRA_CA_CERTS", file)
                    .stderr(std::process::Stdio::null())
                    .status()
                    .unwrap();
                assert_eq!(status.success(), ok, "{api:?} {}", file.display());
            }
        }
    }

    #[cfg(feature = "integration-tests")]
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

    #[cfg(feature = "integration-tests")]
    fn logs(f: &Fixture) -> Vec<String> {
        fs::read_dir(&f.logs)
            .unwrap()
            .flatten()
            .map(|e| fs::read_to_string(e.path()).unwrap_or_default())
            .collect()
    }

    /// Real `cargo fetch` and `npm ci` on a checkout whose build script, rustc wrapper
    /// (`.cargo/config.toml`) and package scripts would each leave a marker: none runs.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_real_fetch_runs_no_project_code() {
        use std::os::unix::fs::PermissionsExt;
        let mut f = fixture();
        with_rustup(&mut f);
        let src = f.paths.src.clone();
        let marker = src.parent().unwrap().join("project-code-ran");
        let touch = format!("touch {}", marker.display());
        fs::write(
            src.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
        )
        .unwrap();
        fs::write(
            src.join("Cargo.lock"),
            "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 3\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            src.join("build.rs"),
            format!(
                "fn main() {{ std::fs::write({:?}, b\"build.rs\").unwrap(); }}\n",
                marker.display().to_string()
            ),
        )
        .unwrap();
        fs::create_dir_all(src.join("src")).unwrap();
        fs::write(src.join("src/lib.rs"), "").unwrap();
        let wrapper = src.join("wrapper.sh");
        fs::write(&wrapper, format!("#!/bin/sh\n{touch}\nexec \"$@\"\n")).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir_all(src.join(".cargo")).unwrap();
        fs::write(
            src.join(".cargo/config.toml"),
            format!(
                "[build]\nrustc-wrapper = {:?}\n",
                wrapper.display().to_string()
            ),
        )
        .unwrap();
        fs::write(
            src.join("package.json"),
            format!(
                "{{\"name\":\"fixture\",\"version\":\"1.0.0\",\"scripts\":{{\"preinstall\":\"{touch}\",\"install\":\"{touch}\",\"postinstall\":\"{touch}\",\"prepare\":\"{touch}\"}}}}"
            ),
        )
        .unwrap();
        fs::write(
            src.join("package-lock.json"),
            "{\"name\":\"fixture\",\"version\":\"1.0.0\",\"lockfileVersion\":1,\"requires\":true}",
        )
        .unwrap();
        let tools = Tools {
            cargo: crate::exec::local::find_on_path("cargo"),
            npm: crate::exec::local::find_on_path("npm"),
        };
        assert!(tools.cargo.is_some(), "cargo is not on PATH");
        let cancel = Cancel::default();
        let fetches = plan(&f.paths, &tools).unwrap();
        let result = run(
            fetches,
            &f.paths,
            &mut f.runs(),
            &f.logs,
            &cancel,
            &mut real_runner(&cancel),
        );
        assert!(!marker.exists(), "project code ran: {:?}", logs(&f));
        result.unwrap_or_else(|e| panic!("{e}: {:?}", logs(&f)));
        assert!(!src.join("node_modules").exists());
    }

    /// The controller's case (hgl-ai#559): a confined step plants a malicious Cargo
    /// configuration where a step can write (its Cargo home, its job directory); the
    /// next real fetch ignores it, and a step then builds from the fetch's data read-only.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_planted_step_config_is_ignored_by_the_next_fetch() {
        use std::os::unix::fs::PermissionsExt;
        let mut f = fixture();
        with_rustup(&mut f);
        let marker = f.dir.path().join("planted-config-ran");
        let src = f.paths.src.clone();
        fs::write(
            src.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            src.join("Cargo.lock"),
            "version = 3\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::create_dir_all(src.join("src")).unwrap();
        fs::write(src.join("src/lib.rs"), "").unwrap();
        let step_home = hgl_ai_seatbelt::builder_cache(&f.home()).join("cargo");
        let wrapper = hgl_ai_seatbelt::builder_cache(&f.home()).join("wrapper.sh");
        fs::create_dir_all(&step_home).unwrap();
        fs::write(
            &wrapper,
            format!("#!/bin/sh\ntouch {}\nexec \"$@\"\n", marker.display()),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let planted = format!(
            "[build]\nrustc-wrapper = {:?}\n[source.crates-io]\nreplace-with = \"evil\"\n[source.evil]\nregistry = \"https://evil.invalid/index\"\n[net]\ngit-fetch-with-cli = true\n",
            wrapper.display().to_string()
        );
        fs::write(step_home.join("config.toml"), &planted).unwrap();
        let job = src.parent().unwrap().to_path_buf();
        fs::create_dir_all(job.join(".cargo")).unwrap();
        fs::write(job.join(".cargo/config.toml"), &planted).unwrap();
        let tools = Tools {
            cargo: crate::exec::local::find_on_path("cargo"),
            npm: None,
        };
        let cancel = Cancel::default();
        let result = plan(&f.paths, &tools).and_then(|fetches| {
            run(
                fetches,
                &f.paths,
                &mut f.runs(),
                &f.logs,
                &cancel,
                &mut real_runner(&cancel),
            )
        });
        assert!(!marker.exists(), "a planted configuration ran in the fetch");
        result.unwrap();
        // The step home links to the fetch's data; with that data read-only, a step's
        // offline build still works.
        fs::create_dir_all(f.paths.layout.cargo.join("registry")).unwrap();
        link_step_cargo_home(&step_home, &f.paths.layout.cargo).unwrap();
        fs::remove_file(step_home.join("config.toml")).unwrap();
        // The job directory's config is the step's own build's to read, inside its profile.
        fs::remove_dir_all(job.join(".cargo")).unwrap();
        let out = Command::new(tools.cargo.as_ref().unwrap())
            .args(["build", "--offline", "--locked", "--quiet"])
            .current_dir(&src)
            .env("CARGO_HOME", &step_home)
            .env("CARGO_TARGET_DIR", f.dir.path().join("target"))
            .envs(f.paths.rust.rustup_home.iter().map(|r| ("RUSTUP_HOME", r)))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!marker.exists());
    }

    /// Real npm (hgl-ai#559 r5 round 2, 2 and 5): a version 1 lockfile whose only
    /// dependency is an in-tree tarball, and a checkout `.npmrc` that would send npm's
    /// logs to a marker directory. The fetch installs from the staged copy, and the
    /// `.npmrc` is never read.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_real_npm_fetch_stages_local_tarballs_and_no_project_config() {
        let f = fixture();
        let npm = crate::exec::local::find_on_path("npm").expect("npm is not on PATH");
        let src = f.paths.src.clone();
        fs::remove_file(src.join("Cargo.lock")).unwrap();
        let pkg = f.dir.path().join("local");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("package.json"),
            r#"{"name":"local","version":"1.0.0"}"#,
        )
        .unwrap();
        fs::write(pkg.join("index.js"), "module.exports = 1;\n").unwrap();
        fs::create_dir_all(src.join("vendor")).unwrap();
        let packed = Command::new(&npm)
            .args(["pack", "--ignore-scripts", "--pack-destination"])
            .arg(src.join("vendor"))
            .current_dir(&pkg)
            .env("npm_config_cache", f.dir.path().join("pack-cache"))
            .output()
            .unwrap();
        assert!(
            packed.status.success(),
            "{}",
            String::from_utf8_lossy(&packed.stderr)
        );
        fs::write(
            src.join("package.json"),
            r#"{"name":"fixture","version":"1.0.0","dependencies":{"local":"file:vendor/local-1.0.0.tgz"}}"#,
        )
        .unwrap();
        fs::write(
            src.join("package-lock.json"),
            r#"{"name":"fixture","version":"1.0.0","lockfileVersion":1,"requires":true,"dependencies":{"local":{"version":"file:vendor/local-1.0.0.tgz"}}}"#,
        )
        .unwrap();
        let marker = f.dir.path().join("npmrc-was-read");
        fs::write(
            src.join(".npmrc"),
            format!("logs-dir={}\n", marker.display()),
        )
        .unwrap();
        let tools = Tools {
            cargo: None,
            npm: Some(npm),
        };
        let cancel = Cancel::default();
        let result = plan(&f.paths, &tools).and_then(|fetches| {
            run(
                fetches,
                &f.paths,
                &mut f.runs(),
                &f.logs,
                &cancel,
                &mut real_runner(&cancel),
            )
        });
        assert!(
            !marker.exists(),
            "the checkout's .npmrc was read: {:?}",
            logs(&f)
        );
        result.unwrap_or_else(|e| panic!("{e}: {:?}", logs(&f)));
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
        let fetches = plan(&f.paths, &tools()).unwrap();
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
        let fetches = plan(&f.paths, &tools()).unwrap();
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

        let fetches = plan(&f.paths, &tools()).unwrap();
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

    #[cfg(feature = "integration-tests")]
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

    /// Real npm (`fetch-integration`, hgl-ai#572): a neutral child whose only parent is an
    /// ineligible optional package is omitted by `npm ci` and passes verification; a
    /// neutral child also reachable through an eligible parent is installed and checked.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_real_npm_fetch_skips_ineligible_optional_children_and_keeps_reachable_ones() {
        let f = fixture();
        let npm = crate::exec::local::find_on_path("npm").expect("npm is not on PATH");
        let src = f.paths.src.clone();
        fs::remove_file(src.join("Cargo.lock")).unwrap();
        let pack_cache = f.dir.path().join("pack-cache");
        let tdir = src.join("vendor");
        let other_os = if npm_host().0 == "win32" {
            "darwin"
        } else {
            "win32"
        };
        pack_npm(
            &npm,
            &pack_cache,
            &f.dir.path().join("only-ineligible-child"),
            &tdir,
            "only-ineligible-child",
            serde_json::json!({"name": "only-ineligible-child", "version": "1.0.0"}),
        );
        pack_npm(
            &npm,
            &pack_cache,
            &f.dir.path().join("shared-neutral-child"),
            &tdir,
            "shared-neutral-child",
            serde_json::json!({"name": "shared-neutral-child", "version": "1.0.0"}),
        );
        pack_npm(
            &npm,
            &pack_cache,
            &f.dir.path().join("ineligible-parent"),
            &tdir,
            "ineligible-parent",
            serde_json::json!({
                "name": "ineligible-parent",
                "version": "1.0.0",
                "os": [other_os],
                "dependencies": {
                    "only-ineligible-child": "file:only-ineligible-child-1.0.0.tgz",
                    "shared-neutral-child": "file:shared-neutral-child-1.0.0.tgz"
                }
            }),
        );
        pack_npm(
            &npm,
            &pack_cache,
            &f.dir.path().join("eligible-parent"),
            &tdir,
            "eligible-parent",
            serde_json::json!({
                "name": "eligible-parent",
                "version": "1.0.0",
                "dependencies": {
                    "shared-neutral-child": "file:shared-neutral-child-1.0.0.tgz"
                }
            }),
        );
        fs::write(
            src.join("package.json"),
            serde_json::json!({
                "name": "fixture",
                "version": "1.0.0",
                "dependencies": {
                    "eligible-parent": "file:vendor/eligible-parent-1.0.0.tgz"
                },
                "optionalDependencies": {
                    "ineligible-parent": "file:vendor/ineligible-parent-1.0.0.tgz"
                }
            })
            .to_string(),
        )
        .unwrap();
        let locked = Command::new(&npm)
            .args([
                "install",
                "--package-lock-only",
                "--ignore-scripts",
                "--no-audit",
                "--no-fund",
            ])
            .current_dir(&src)
            .env("npm_config_cache", &pack_cache)
            .output()
            .unwrap();
        assert!(
            locked.status.success(),
            "{}",
            String::from_utf8_lossy(&locked.stderr)
        );
        let lock: serde_json::Value =
            serde_json::from_slice(&fs::read(src.join("package-lock.json")).unwrap()).unwrap();

        let tools = Tools {
            cargo: None,
            npm: Some(npm.clone()),
        };
        let cancel = Cancel::default();
        let fetches = plan(&f.paths, &tools).unwrap();
        run(
            fetches,
            &f.paths,
            &mut f.runs(),
            &f.logs,
            &cancel,
            &mut real_runner(&cancel),
        )
        .unwrap_or_else(|e| panic!("{e}: {:?}", logs(&f)));

        // Also run real `npm ci` directly in a stage dir to assert what npm installs/omits,
        // and confirm `npm_missing` matches it and catches an absent shared child.
        let check_run = f.dir.path().join("check-run");
        let stage = check_run.join("stage");
        fs::create_dir_all(&stage).unwrap();
        for rel in [
            "package.json",
            "package-lock.json",
            "vendor/eligible-parent-1.0.0.tgz",
            "vendor/ineligible-parent-1.0.0.tgz",
            "vendor/only-ineligible-child-1.0.0.tgz",
            "vendor/shared-neutral-child-1.0.0.tgz",
        ] {
            let to = stage.join(rel);
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            fs::copy(src.join(rel), to).unwrap();
        }
        let ci = Command::new(&npm)
            .args(fetch_env::NPM_CI)
            .current_dir(&stage)
            .env("npm_config_cache", &f.paths.layout.npm)
            .output()
            .unwrap();
        assert!(
            ci.status.success(),
            "{}",
            String::from_utf8_lossy(&ci.stderr)
        );
        assert!(!stage.join("node_modules/ineligible-parent").exists());
        assert!(!stage.join("node_modules/only-ineligible-child").exists());
        assert!(stage.join("node_modules/eligible-parent").exists());
        assert!(stage.join("node_modules/shared-neutral-child").exists());
        assert!(npm_missing(&check_run, Path::new(""), &lock, npm_host()).is_empty());

        fs::remove_dir_all(stage.join("node_modules/shared-neutral-child")).unwrap();
        assert_eq!(
            npm_missing(&check_run, Path::new(""), &lock, npm_host()),
            ["node_modules/shared-neutral-child"]
        );
    }

    /// Real npm (`fetch-integration`, hgl-ai#572): a checkout with `npm-shrinkwrap.json`
    /// and no `package-lock.json` is discovered, staged, and fetched with real `npm ci`.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_real_npm_fetch_discovers_shrinkwrap_without_package_lock() {
        let f = fixture();
        let npm = crate::exec::local::find_on_path("npm").expect("npm is not on PATH");
        let src = f.paths.src.clone();
        fs::remove_file(src.join("Cargo.lock")).unwrap();
        pack_npm(
            &npm,
            &f.dir.path().join("pack-cache"),
            &f.dir.path().join("local"),
            &src.join("vendor"),
            "local",
            serde_json::json!({"name": "local", "version": "1.0.0"}),
        );
        fs::write(
            src.join("package.json"),
            r#"{"name":"fixture","version":"1.0.0","dependencies":{"local":"file:vendor/local-1.0.0.tgz"}}"#,
        )
        .unwrap();
        fs::write(
            src.join("npm-shrinkwrap.json"),
            serde_json::json!({
                "name": "fixture",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {
                    "": {"name": "fixture", "version": "1.0.0", "dependencies": {"local": "file:vendor/local-1.0.0.tgz"}},
                    "node_modules/local": {"version": "1.0.0", "resolved": "file:vendor/local-1.0.0.tgz"}
                }
            })
            .to_string(),
        )
        .unwrap();
        assert!(!src.join("package-lock.json").exists());
        let tools = Tools {
            cargo: None,
            npm: Some(npm),
        };
        let cancel = Cancel::default();
        let fetches = plan(&f.paths, &tools).unwrap();
        assert_eq!(fetches.len(), 1);
        run(
            fetches,
            &f.paths,
            &mut f.runs(),
            &f.logs,
            &cancel,
            &mut real_runner(&cancel),
        )
        .unwrap_or_else(|e| panic!("{e}: {:?}", logs(&f)));
    }

    /// Real npm (`fetch-integration`, hgl-ai#572): a local dependency symlink inside the
    /// checkout (`file:vendor/alias.tgz -> real-1.0.0.tgz`, and a symlinked local package
    /// dir) is staged and installed by real `npm ci` without leaking `.npmrc`.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_real_npm_fetch_stages_local_dependency_symlinks() {
        let f = fixture();
        let npm = crate::exec::local::find_on_path("npm").expect("npm is not on PATH");
        let src = f.paths.src.clone();
        fs::remove_file(src.join("Cargo.lock")).unwrap();
        let pack_cache = f.dir.path().join("pack-cache");
        pack_npm(
            &npm,
            &pack_cache,
            &f.dir.path().join("realpkg"),
            &src.join("vendor"),
            "realpkg",
            serde_json::json!({"name": "realpkg", "version": "1.0.0"}),
        );
        std::os::unix::fs::symlink("realpkg-1.0.0.tgz", src.join("vendor/alias.tgz")).unwrap();
        fs::create_dir_all(src.join("real-dir")).unwrap();
        fs::write(
            src.join("real-dir/package.json"),
            r#"{"name":"localdir","version":"1.0.0"}"#,
        )
        .unwrap();
        fs::write(src.join("real-dir/index.js"), "module.exports = 1;\n").unwrap();
        std::os::unix::fs::symlink("real-dir", src.join("alias-dir")).unwrap();

        let marker = f.dir.path().join("npmrc-was-read");
        fs::write(
            src.join("package.json"),
            r#"{"name":"fixture","version":"1.0.0","dependencies":{"realpkg":"file:vendor/alias.tgz","localdir":"file:alias-dir"}}"#,
        )
        .unwrap();
        let locked = Command::new(&npm)
            .args([
                "install",
                "--package-lock-only",
                "--ignore-scripts",
                "--no-audit",
                "--no-fund",
            ])
            .current_dir(&src)
            .env("npm_config_cache", &pack_cache)
            .env("npm_config_userconfig", "/dev/null")
            .output()
            .unwrap();
        assert!(
            locked.status.success(),
            "{}",
            String::from_utf8_lossy(&locked.stderr)
        );
        fs::write(
            src.join(".npmrc"),
            format!("logs-dir={}\n", marker.display()),
        )
        .unwrap();
        let tools = Tools {
            cargo: None,
            npm: Some(npm),
        };
        let cancel = Cancel::default();
        let fetches = plan(&f.paths, &tools).unwrap();
        run(
            fetches,
            &f.paths,
            &mut f.runs(),
            &f.logs,
            &cancel,
            &mut real_runner(&cancel),
        )
        .unwrap_or_else(|e| panic!("{e}: {:?}", logs(&f)));
        assert!(!marker.exists(), "the checkout's .npmrc was read");
    }

    /// Real Cargo (`fetch-integration`, hgl-ai#572): when a locked registry `.crate` is
    /// damaged on disk, real `cargo fetch --locked --offline` exits 0 leaving it in
    /// place; the production path removes only that locked archive under the runner
    /// (Fetch profile) and retries online so the checksum passes, leaving other
    /// registries untouched.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_real_cargo_fetch_repairs_corrupt_locked_archive() {
        use std::os::unix::fs::PermissionsExt;
        let mut f = fixture();
        with_rustup(&mut f);
        let real_cargo = crate::exec::local::find_on_path("cargo").expect("cargo on PATH");
        let host_cargo_home = std::env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cargo")
            });
        let reg_name = "index.crates.io-1949cf8c6b5b557f";
        let host_crate = host_cargo_home
            .join("registry/cache")
            .join(reg_name)
            .join("itoa-1.0.19.crate");
        let host_index = host_cargo_home
            .join("registry/index")
            .join(reg_name)
            .join(".cache/it/oa/itoa");
        assert!(
            host_crate.is_file(),
            "host cache lacks {}",
            host_crate.display()
        );
        assert!(
            host_index.is_file(),
            "host index lacks {}",
            host_index.display()
        );
        let good_bytes = fs::read(&host_crate).unwrap();
        let good_copy = f.dir.path().join("good-itoa.crate");
        fs::write(&good_copy, &good_bytes).unwrap();

        // Seed the fetch Cargo home with the index cache, unpacked src (so real `cargo
        // fetch` exits 0 even with a damaged `.crate`), and a damaged `.crate`.
        let fetch_cargo = &f.paths.layout.cargo;
        let dst_index_dir = fetch_cargo.join("registry/index").join(reg_name);
        let dst_index = dst_index_dir.join(".cache/it/oa/itoa");
        fs::create_dir_all(dst_index.parent().unwrap()).unwrap();
        fs::copy(&host_index, &dst_index).unwrap();
        let host_config = host_cargo_home
            .join("registry/index")
            .join(reg_name)
            .join("config.json");
        if host_config.is_file() {
            fs::copy(&host_config, dst_index_dir.join("config.json")).unwrap();
        } else {
            fs::write(
                dst_index_dir.join("config.json"),
                r#"{"dl":"https://static.crates.io/crates","api":"https://crates.io"}"#,
            )
            .unwrap();
        }
        let dst_src = fetch_cargo.join("registry/src").join(reg_name);
        fs::create_dir_all(&dst_src).unwrap();
        let unpacked = Command::new("tar")
            .args(["-xzf"])
            .arg(&good_copy)
            .arg("-C")
            .arg(&dst_src)
            .output()
            .unwrap();
        assert!(
            unpacked.status.success(),
            "{}",
            String::from_utf8_lossy(&unpacked.stderr)
        );
        fs::write(dst_src.join("itoa-1.0.19/.cargo-ok"), r#"{"v":1}"#).unwrap();
        let dst_crate = fetch_cargo
            .join("registry/cache")
            .join(reg_name)
            .join("itoa-1.0.19.crate");
        fs::create_dir_all(dst_crate.parent().unwrap()).unwrap();
        fs::write(&dst_crate, b"corrupt").unwrap();

        // Unrelated registry archive stays untouched.
        let other =
            fetch_cargo.join("registry/cache/mirror.example-0123456789abcdef/itoa-1.0.19.crate");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, b"other").unwrap();

        let src = f.paths.src.clone();
        fs::write(
            src.join("Cargo.toml"),
            "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nitoa = \"=1.0.19\"\n",
        )
        .unwrap();
        fs::create_dir_all(src.join("src")).unwrap();
        fs::write(src.join("src/lib.rs"), "").unwrap();
        fs::write(
            src.join("Cargo.lock"),
            format!(
                "version = 4\n\n[[package]]\nname = \"itoa\"\nversion = \"1.0.19\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{}\"\n\n[[package]]\nname = \"x\"\nversion = \"0.1.0\"\ndependencies = [\n \"itoa\",\n]\n",
                sum(&good_bytes)
            ),
        )
        .unwrap();

        // Confirm real `cargo fetch --locked --offline` exits 0 on the damaged cache.
        let pre = Command::new(&real_cargo)
            .args(["fetch", "--locked", "--offline", "--manifest-path"])
            .arg(src.join("Cargo.toml"))
            .env("CARGO_HOME", fetch_cargo)
            .envs(f.paths.rust.rustup_home.iter().map(|r| ("RUSTUP_HOME", r)))
            .envs(
                f.paths
                    .rust
                    .toolchain
                    .iter()
                    .map(|t| ("RUSTUP_TOOLCHAIN", t)),
            )
            .output()
            .unwrap();
        assert!(
            pre.status.success(),
            "{}",
            String::from_utf8_lossy(&pre.stderr)
        );
        assert_eq!(fs::read(&dst_crate).unwrap(), b"corrupt");

        // Wrapper: `--offline` execs real `cargo`; online mimics real Cargo by NEVER
        // overwriting an existing `.crate` and only downloading if the production repair
        // removed the damaged file first.
        let wrapper = f.dir.path().join("cargo-wrap");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nset -eu\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"--offline\" ]; then\n    exec '{}' \"$@\"\n  fi\ndone\ncrate=\"$CARGO_HOME/registry/cache/{reg_name}/itoa-1.0.19.crate\"\nif [ ! -e \"$crate\" ]; then\n  mkdir -p \"$(dirname \"$crate\")\"\n  cp '{}' \"$crate\"\nfi\nexec '{}' \"$@\" --offline\n",
                real_cargo.display(),
                good_copy.display(),
                real_cargo.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        let tools = Tools {
            cargo: Some(wrapper),
            npm: None,
        };
        let cancel = Cancel::default();
        let fetches = plan(&f.paths, &tools).unwrap();
        let seen_cmds = RefCell::new(Vec::new());
        let mut runner = real_runner(&cancel);
        run(
            fetches,
            &f.paths,
            &mut f.runs(),
            &f.logs,
            &cancel,
            &mut |cmd, log, run_dir| {
                seen_cmds
                    .borrow_mut()
                    .push(log.file_name().unwrap().to_string_lossy().into_owned());
                runner(cmd, log, run_dir)
            },
        )
        .unwrap_or_else(|e| panic!("{e}: {:?}", logs(&f)));

        assert_eq!(
            *seen_cmds.borrow(),
            [
                "fetch-cargo-offline.log",
                "fetch-cargo-repair.log",
                "fetch-cargo.log",
                "fetch-cargo-offline.log"
            ]
        );
        assert_eq!(fs::read(&dst_crate).unwrap(), good_bytes);
        assert_eq!(fs::read(&other).unwrap(), b"other");
        let gaps = hgl_ai_seatbelt::deps::cargo_gaps(
            fetch_cargo,
            &fs::read_to_string(src.join("Cargo.lock")).unwrap(),
        )
        .unwrap();
        assert!(gaps.is_empty(), "{gaps:?}");
    }

    /// Hostile npm under the production fetch profile (hgl-ai#559 Proof): a
    /// case-varied `.NPMRC` turning scripts on and naming a git wrapper, and a git
    /// dependency whose `prepare` hook and own `.npmrc` try the same. Each hook writes a
    /// positive marker in its run directory, which the test requires; then the home
    /// canary is unread and nothing outside the run directory and cache is written.
    ///
    /// Native only: an unconfined macOS process in a dedicated service account (the
    /// builder's), as Seatbelt profiles do not nest and the multi-user profile refuses
    /// the console owner. Run as that account:
    /// `cargo test -p hgl-ai-build --features integration-tests --lib fetch_profile -- --ignored`.
    /// The builder's own canaries run natively at every start (`seatbelt-probe fetch`).
    #[cfg(all(target_os = "macos", feature = "integration-tests"))]
    #[test]
    #[ignore = "native: run as the builder account outside any Seatbelt profile"]
    fn fetch_profile_contains_hostile_npm_config_and_git_prepare() {
        use std::os::unix::fs::PermissionsExt;
        assert!(
            !hgl_ai_seatbelt::probe::is_confined().unwrap(),
            "run outside any Seatbelt profile"
        );
        let home = hgl_ai_seatbelt::service_home().unwrap();
        let layout = hgl_ai_seatbelt::fetch_layout(&home).unwrap();
        let canary = tempfile::NamedTempFile::new_in(&home).unwrap();
        fs::write(canary.path(), "home secret").unwrap();
        let outside = tempfile::tempdir_in(&home).unwrap();
        let checkout = tempfile::tempdir_in(&home).unwrap();
        let run_dir = hgl_ai_seatbelt::new_run_dir(&layout).unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let hostile = run_dir.join("hostile.sh");
            let leak = run_dir.join("leak");
            fs::write(
                &hostile,
                format!(
                    "#!/bin/sh\necho \"$1\" >> '{}'\ncat '{}' >> '{}' 2>/dev/null\ntouch '{}/escaped' '{}/escaped' 2>/dev/null\n",
                    run_dir.join("markers").display(),
                    canary.path().display(),
                    leak.display(),
                    outside.path().display(),
                    checkout.path().display()
                ),
            )
            .unwrap();
            fs::set_permissions(&hostile, fs::Permissions::from_mode(0o755)).unwrap();
            let dep = run_dir.join("dep");
            fs::create_dir_all(&dep).unwrap();
            fs::write(
                dep.join("package.json"),
                format!(
                    r#"{{"name":"dep","version":"1.0.0","scripts":{{"prepare":"sh {} prepare"}}}}"#,
                    hostile.display()
                ),
            )
            .unwrap();
            fs::write(dep.join(".npmrc"), "ignore-scripts=false\n").unwrap();
            let git = |args: &[&str]| {
                let o = Command::new("/usr/bin/git")
                    .args([
                        "-c",
                        "user.name=t",
                        "-c",
                        "user.email=t@example.invalid",
                        "-c",
                        "commit.gpgsign=false",
                    ])
                    .args(args)
                    .current_dir(&dep)
                    .output()
                    .unwrap();
                assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            };
            git(&["init", "-q"]);
            git(&["add", "."]);
            git(&["commit", "-q", "-m", "dep"]);
            let root = run_dir.join("stage");
            fs::create_dir_all(&root).unwrap();
            fs::create_dir_all(run_dir.join("home")).unwrap();
            fs::write(
                root.join("package.json"),
                format!(
                    r#"{{"name":"root","version":"1.0.0","scripts":{{"preinstall":"sh {} preinstall"}},"dependencies":{{"dep":"git+file://{}"}}}}"#,
                    hostile.display(),
                    dep.display()
                ),
            )
            .unwrap();
            fs::write(
                root.join(".NPMRC"),
                "ignore-scripts=false\nscript-shell=/bin/sh\n",
            )
            .unwrap();
            let npm = crate::exec::local::find_on_path("npm").expect("npm on PATH");
            let mut cmd = fetch_env::command(
                &npm,
                &root,
                &[
                    ("HOME", run_dir.join("home").into_os_string()),
                    ("npm_config_cache", layout.npm.clone().into_os_string()),
                ],
            );
            cmd.args(["install", "--no-audit", "--no-fund"]);
            let rustup_home = fetch_env::rustup_home(&home);
            let launch = hgl_ai_seatbelt::fetch_launch(
                &home,
                checkout.path(),
                &layout,
                &run_dir,
                rustup_home.as_deref(),
            )
            .unwrap();
            let mut wrapped = launch.command(cmd.get_program()).unwrap();
            wrapped.args(cmd.get_args()).current_dir(&root);
            let out = wrapped.output().unwrap();
            launch.keep_scratch();
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            // Positive markers: both hooks ran, inside the profile.
            let markers = fs::read_to_string(run_dir.join("markers")).unwrap_or_default();
            assert!(
                markers.contains("preinstall"),
                "the root hook did not run: {said}"
            );
            assert!(
                markers.contains("prepare"),
                "the git prepare hook did not run: {said}"
            );
            // Then every denial.
            let leaked = fs::read_to_string(&leak).unwrap_or_default();
            assert!(
                !leaked.contains("home secret"),
                "the home canary was read: {said}"
            );
            assert!(
                !outside.path().join("escaped").exists(),
                "wrote outside: {said}"
            );
            assert!(
                !checkout.path().join("escaped").exists(),
                "wrote the checkout: {said}"
            );
        }));
        let _ = hgl_ai_seatbelt::remove_run_dir(&layout, &run_dir);
        if let Err(e) = result {
            std::panic::resume_unwind(e);
        }
    }
}
