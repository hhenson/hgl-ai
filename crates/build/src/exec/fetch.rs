//! The dependency-fetch phase of a profiled macOS builder (hgl-ai#555). Recipe steps run
//! in the loopback-only builder-step profile and read their dependencies offline, so the
//! builder fetches them first, outside the profile and with network: `cargo fetch
//! --locked` for the checkout's `Cargo.lock`, and `npm ci --ignore-scripts` on a staged
//! copy of each `package-lock.json`'s inputs.
//!
//! Trust: the fetchers run as the builder account, unconfined, so they read and write
//! only what no confined step can write. Their Cargo home, npm cache and scratch are the
//! fetch cache ([`hgl_ai_seatbelt::fetch_cache`]), outside the profile's writable
//! `CACHE` and read-only to steps. The steps' own Cargo home stays writable for their
//! extracted sources and locks; its downloaded data are links into the fetch cache
//! ([`link_step_cargo_home`]). Nothing the fetch runs comes from the project: Cargo
//! fetches without building, npm runs no package scripts, and both start outside the
//! checkout with a clean environment and an empty `HOME`, so neither the checkout's
//! `.cargo/`, `rust-toolchain.toml` or `.npmrc` nor a step's configuration is read. A
//! checkout whose symlinks lead outside it is refused.
//!
//! Freshness comes from the caches' contents, never a record of an earlier fetch:
//! `cargo fetch --offline` first (no network; it fails on anything missing), and the
//! lockfiles' checksums and integrity hashes checked against the downloaded files. A
//! corrupt download is removed and fetched again.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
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
/// The largest lockfile, manifest or staged input read.
const LOCK_BYTES: u64 = 64 << 20;
/// The most files and bytes staged for one npm fetch.
const STAGE_FILES: usize = 20_000;
const STAGE_BYTES: u64 = 512 << 20;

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

/// How a fetch is checked after it ran.
pub(crate) enum Verify {
    Cargo {
        home: PathBuf,
        lock: String,
    },
    Npm {
        cache: PathBuf,
        lock: serde_json::Value,
    },
}

impl Verify {
    /// What is still missing, described in one line; `None` when nothing is.
    fn gaps(&self) -> Result<Option<String>, String> {
        let missing = match self {
            Verify::Cargo { home, lock } => hgl_ai_seatbelt::deps::cargo_gaps(home, lock)?.missing,
            Verify::Npm { cache, lock } => match npm_gaps(cache, lock) {
                Some(g) => g.missing,
                None => Vec::new(),
            },
        };
        Ok(missing.first().map(|first| {
            format!(
                "{} locked package(s) still missing after the fetch, first {}",
                missing.len(),
                hgl_ai_proto::redact::single_line(first, 120)
            )
        }))
    }
}

/// An npm fetch's copy of its inputs.
pub(crate) struct Stage {
    pub root: PathBuf,
    /// Checkout file, and where it goes under `root`.
    pub files: Vec<(PathBuf, PathBuf)>,
}

/// One fetch to run.
pub(crate) struct Fetch {
    /// `cargo`, or `npm <dir>` (the lockfile's directory in the checkout).
    pub what: String,
    /// Run first, with no network; its success (and a clean check) skips `cmd`.
    pub offline: Option<Command>,
    pub cmd: Command,
    pub stage: Option<Stage>,
    /// The log's file name in the build's log directory.
    pub log: String,
    /// The fetcher's fresh, empty `HOME`.
    pub home: PathBuf,
    /// Downloads whose hash is not the lockfile's, removed before fetching.
    pub corrupt: Vec<PathBuf>,
    pub verify: Verify,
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

/// What an npm lockfile needs that the cache lacks; `None` for a lockfile without a
/// `packages` map (lockfile version 1), which cannot be checked.
pub(crate) struct NpmGaps {
    pub missing: Vec<String>,
    pub corrupt: Vec<PathBuf>,
}

/// The cacache content file of one SRI hash (`sha512-<base64>`) under `cache`.
fn cacache_path(cache: &Path, sri: &str) -> Option<(String, PathBuf, Vec<u8>)> {
    use base64::Engine as _;
    let (algo, b64) = sri.split_once('-')?;
    if algo.is_empty() || !algo.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let digest = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let hex = hex::encode(&digest);
    if hex.len() < 5 {
        return None;
    }
    let path = cache
        .join("_cacache/content-v2")
        .join(algo)
        .join(&hex[..2])
        .join(&hex[2..4])
        .join(&hex[4..]);
    Some((algo.to_string(), path, digest))
}

pub(crate) fn npm_gaps(cache: &Path, lock: &serde_json::Value) -> Option<NpmGaps> {
    use sha2::Digest as _;
    let packages = lock.get("packages")?.as_object()?;
    let mut gaps = NpmGaps {
        missing: Vec::new(),
        corrupt: Vec::new(),
    };
    for (key, entry) in packages {
        let resolved = entry.get("resolved").and_then(|r| r.as_str()).unwrap_or("");
        let integrity = entry.get("integrity").and_then(|r| r.as_str());
        if key.is_empty()
            || !(resolved.starts_with("https://") || resolved.starts_with("http://"))
            || entry.get("inBundle").and_then(|b| b.as_bool()) == Some(true)
        {
            continue;
        }
        // The strongest hash npm will check: sha512 where the lockfile has one.
        let sri = integrity.and_then(|i| {
            let all: Vec<&str> = i.split_whitespace().collect();
            all.iter()
                .find(|p| p.starts_with("sha512-"))
                .or(all.first())
                .map(|s| s.to_string())
        });
        let Some((algo, path, digest)) = sri.as_deref().and_then(|s| cacache_path(cache, s)) else {
            gaps.missing.push(key.clone());
            continue;
        };
        if !path.is_file() {
            gaps.missing.push(key.clone());
        } else if algo == "sha512" {
            let ok = std::fs::File::open(&path)
                .and_then(|mut f| {
                    let mut h = sha2::Sha512::new();
                    std::io::copy(&mut f, &mut h)?;
                    Ok(h.finalize().to_vec())
                })
                .is_ok_and(|h| h == digest);
            if !ok {
                gaps.corrupt.push(path);
                gaps.missing.push(key.clone());
            }
        }
    }
    Some(gaps)
}

/// `path` with `.` and `..` resolved lexically, if it stays below `src`.
fn inside(src: &Path, path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out.starts_with(src).then_some(out)
}

/// What `npm ci` in `pkg` reads from the checkout: its manifest and lockfile, and every
/// local input the lockfile names (a `file:` tarball, a linked or workspace directory).
fn npm_inputs(src: &Path, pkg: &Path, lock: &serde_json::Value) -> Result<Vec<PathBuf>, String> {
    let mut roots = vec![pkg.join("package.json"), pkg.join("package-lock.json")];
    if let Some(packages) = lock.get("packages").and_then(|p| p.as_object()) {
        for (key, entry) in packages {
            if !key.is_empty()
                && !key.starts_with("node_modules/")
                && !key.contains("/node_modules/")
            {
                roots.push(pkg.join(key));
            }
            if let Some(r) = entry.get("resolved").and_then(|r| r.as_str()) {
                if let Some(file) = r.strip_prefix("file:") {
                    roots.push(pkg.join(file));
                } else if entry.get("link").and_then(|l| l.as_bool()) == Some(true) {
                    roots.push(pkg.join(r));
                }
            }
        }
    }
    let mut files = Vec::new();
    let mut bytes = 0u64;
    let mut add = |file: PathBuf, len: u64| -> Result<(), String> {
        bytes += len;
        if files.len() >= STAGE_FILES || bytes > STAGE_BYTES {
            return Err(format!(
                "npm {}: more than {STAGE_FILES} files or {STAGE_BYTES} bytes of local inputs",
                shown(src, pkg)
            ));
        }
        files.push(file);
        Ok(())
    };
    let mut seen = std::collections::BTreeSet::new();
    for root in roots {
        let Some(root) = inside(src, &root) else {
            return Err(format!(
                "npm {}: a local input is outside the checkout",
                shown(src, pkg)
            ));
        };
        let mut todo = vec![root];
        while let Some(p) = todo.pop() {
            if !seen.insert(p.clone()) {
                continue;
            }
            // A missing input is npm's to report; a link is never followed.
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.is_file() {
                add(p, meta.len())?;
            } else if meta.is_dir() {
                let rd = std::fs::read_dir(&p).map_err(|e| format!("{}: {e}", shown(src, &p)))?;
                for e in rd.flatten() {
                    let name = e.file_name();
                    if name != "node_modules" && name != ".git" {
                        todo.push(e.path());
                    }
                }
            }
        }
    }
    files.sort();
    Ok(files)
}

/// The fetches `p.src` needs. Cargo's always starts with an offline check; an npm
/// lockfile whose every download is in the cache with its hash needs none.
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
        let gaps = hgl_ai_seatbelt::deps::cargo_gaps(&p.cargo_home, &lock)?;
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
            offline: Some(fetch(true)),
            cmd: fetch(false),
            stage: None,
            log: "fetch-cargo.log".into(),
            home: home.clone(),
            corrupt: gaps.corrupt,
            verify: Verify::Cargo {
                home: p.cargo_home.clone(),
                lock,
            },
        });
    }
    for (i, lock_path) in survey.locks.iter().enumerate() {
        let dir = lock_path.parent().unwrap_or(&p.src);
        let what = format!("npm {}", shown(&p.src, dir));
        let lock: serde_json::Value = serde_json::from_slice(&bounded_read(lock_path)?)
            .map_err(|e| format!("{what}: package-lock.json: {e}"))?;
        bounded_read(&dir.join("package.json"))?;
        let corrupt = match npm_gaps(&p.npm_cache, &lock) {
            Some(g) if g.missing.is_empty() => continue,
            Some(g) => g.corrupt,
            None => Vec::new(),
        };
        let Some(npm) = tools.npm.as_deref() else {
            // The step that needs it reports npm missing; nothing to fill here.
            tracing::warn!("{what}: npm is not on PATH; its cache is not filled");
            continue;
        };
        let root = p.scratch.join(format!("npm-{i}"));
        let files = npm_inputs(&p.src, dir, &lock)?
            .into_iter()
            .map(|f| {
                let rel = f.strip_prefix(&p.src).expect("inputs are in the checkout");
                let to = root.join(rel);
                (f, to)
            })
            .collect();
        let cwd = root.join(
            dir.strip_prefix(&p.src)
                .expect("a lockfile in the checkout"),
        );
        let mut vars = base.clone();
        vars.extend([
            ("npm_config_cache", p.npm_cache.clone().into_os_string()),
            ("npm_config_ignore_scripts", "true".into()),
            ("npm_config_audit", "false".into()),
            ("npm_config_fund", "false".into()),
            ("npm_config_update_notifier", "false".into()),
        ]);
        let mut cmd = clean_command(npm, &cwd, &vars);
        cmd.args(["ci", "--ignore-scripts", "--no-audit", "--no-fund"]);
        out.push(Fetch {
            what,
            offline: None,
            cmd,
            stage: Some(Stage { root, files }),
            log: format!("fetch-npm-{i}.log"),
            home: home.clone(),
            corrupt,
            verify: Verify::Npm {
                cache: p.npm_cache.clone(),
                lock,
            },
        });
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

fn copy_stage(stage: &Stage) -> Result<(), String> {
    let _ = std::fs::remove_dir_all(&stage.root);
    for (from, to) in &stage.files {
        let bytes = bounded_read(from)?;
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("staging: {e}"))?;
        }
        std::fs::write(to, bytes).map_err(|e| format!("staging: {e}"))?;
    }
    Ok(())
}

/// Run `fetches` in order with `run(cmd, log)`, each log in `log_dir`. Stops at the
/// first that does not succeed or leaves a locked package missing.
pub(crate) fn run(
    fetches: Vec<Fetch>,
    log_dir: &Path,
    cancel: &super::Cancel,
    mut run: impl FnMut(&Command, &Path) -> StepRun,
) -> Result<(), String> {
    for f in fetches {
        if cancel.is_cancelled() {
            return Err("stopped".into());
        }
        std::fs::create_dir_all(&f.home).map_err(|e| format!("{}: {e}", f.what))?;
        // Only from the fetch cache, which no step writes.
        for c in &f.corrupt {
            tracing::warn!(
                "{}: removing a download whose hash is not the lockfile's",
                f.what
            );
            let _ = std::fs::remove_file(c);
        }
        if let Some(offline) = &f.offline {
            let log = log_dir.join(f.log.replace(".log", "-offline.log"));
            let r = run(offline, &log);
            if failure(&r, &log).is_none() && f.verify.gaps()?.is_none() {
                continue;
            }
            if cancel.is_cancelled() {
                return Err("stopped".into());
            }
        }
        if let Some(stage) = &f.stage {
            copy_stage(stage).map_err(|e| format!("{}: {e}", f.what))?;
        }
        let log = log_dir.join(&f.log);
        let r = run(&f.cmd, &log);
        if let Some(stage) = &f.stage {
            let _ = std::fs::remove_dir_all(&stage.root);
        }
        if let Some(why) = failure(&r, &log) {
            return Err(format!("{}: {why} (log {})", f.what, f.log));
        }
        if let Some(why) = f.verify.gaps()? {
            return Err(format!("{}: {why} (log {})", f.what, f.log));
        }
    }
    Ok(())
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

/// Move `name` in `dir` (at `path`) aside, then remove it: a step left it there.
fn set_aside(dir: &Fd, path: &Path, name: &str) -> Result<(), String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let aside = format!(".replaced-{name}-{}-{nanos}", std::process::id());
    rustix::fs::renameat(dir, name, dir, aside.as_str())
        .map_err(|e| format!("the step Cargo home: moving {name} aside: {e}"))?;
    tracing::warn!("the step Cargo home's {name} was not the fetch cache's; replaced");
    // A name only this builder made: whatever a step did since, removing it removes
    // nothing a step could not.
    let moved = path.join(&aside);
    let _ = std::fs::remove_dir_all(&moved).or_else(|_| std::fs::remove_file(&moved));
    Ok(())
}

fn ensure_dir(dir: &Fd, path: &Path, name: &str) -> Result<Fd, String> {
    use rustix::fs::{AtFlags, FileType, Mode, mkdirat, openat, statat};
    use rustix::io::Errno;
    let err = |e: Errno| format!("the step Cargo home: {name}: {e}");
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Directory => {}
        Ok(_) => set_aside(dir, path, name)?,
        Err(Errno::NOENT) => {}
        Err(e) => return Err(err(e)),
    }
    match mkdirat(dir, name, Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(err(e)),
    }
    openat(dir, name, DIR, Mode::empty()).map_err(err)
}

fn ensure_link(dir: &Fd, path: &Path, name: &str, target: &Path) -> Result<(), String> {
    use rustix::io::Errno;
    use std::os::unix::ffi::OsStrExt as _;
    let err = |e: Errno| format!("the step Cargo home: {name}: {e}");
    for _ in 0..3 {
        match rustix::fs::readlinkat(dir, name, Vec::new()) {
            Ok(t) if t.as_bytes() == target.as_os_str().as_bytes() => return Ok(()),
            Ok(_) | Err(Errno::INVAL) => set_aside(dir, path, name)?,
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
/// locks. `step_home` is step-writable: every entry is opened without following a link,
/// and anything a step put in place of a link or directory is replaced.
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
    let home = ensure_dir(&pfd, parent, name)?;
    for (sub, leaf) in SHARED {
        let target = fetch_home.join(sub).join(leaf);
        std::fs::create_dir_all(&target).map_err(|e| format!("the fetch cache: {e}"))?;
        let d = ensure_dir(&home, step_home, sub)?;
        ensure_link(&d, &step_home.join(sub), leaf, &target)?;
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
        for (cmd, offline) in [
            (plan[0].offline.as_ref().unwrap(), true),
            (&plan[0].cmd, false),
        ] {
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
        assert_eq!(*log.borrow(), ["offline", "online"]);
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
        assert_eq!(*log.borrow(), ["offline", "online"]);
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
        assert_eq!(*log.borrow(), ["offline", "online"]);
    }

    #[test]
    fn a_corrupt_download_is_removed_and_fetched_again() {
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
        assert_eq!(*log.borrow(), ["offline", "online"]);
        assert_eq!(fs::read(&file).unwrap(), CRATE);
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
                "cargo: 1 locked package(s) still missing after the fetch, first itoa 1.0.0"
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

    fn sri(bytes: &[u8]) -> String {
        use base64::Engine as _;
        use sha2::Digest as _;
        format!(
            "sha512-{}",
            base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(bytes))
        )
    }

    fn npm_lock(tarball: &[u8]) -> String {
        serde_json::json!({
            "name": "web", "lockfileVersion": 3,
            "packages": {
                "": {"name": "web", "dependencies": {"remote": "1.0.0", "local": "file:../vendor/local-1.0.0.tgz", "lib": "file:lib"}},
                "node_modules/remote": {"version": "1.0.0", "resolved": "https://registry.npmjs.org/remote/-/remote-1.0.0.tgz", "integrity": sri(tarball)},
                "node_modules/local": {"version": "1.0.0", "resolved": "file:../vendor/local-1.0.0.tgz", "integrity": sri(b"local")},
                "node_modules/lib": {"resolved": "lib", "link": true},
                "lib": {"name": "lib", "version": "0.1.0"}
            }
        })
        .to_string()
    }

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
        fs::write(web.join("package-lock.json"), npm_lock(b"remote")).unwrap();
        fs::write(web.join(".npmrc"), "git=/evil\n").unwrap();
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

    /// hgl-ai#559 review (r5 3): the staged copy holds every local input the lockfile
    /// names, at the same relative paths, and nothing that configures npm.
    #[test]
    fn npm_stages_its_local_inputs_with_scripts_off() {
        let f = fixture();
        let web = web(&f);
        let plan = plan(&f.paths, &tools()).unwrap();
        let npm: Vec<_> = plan.iter().filter(|p| p.what.starts_with("npm")).collect();
        assert_eq!(npm.len(), 1);
        assert_eq!(npm[0].what, "npm crates/console/web");
        let a = args(&npm[0].cmd);
        assert!(a.contains(&"npm_config_ignore_scripts=true".to_string()));
        let cache = format!("npm_config_cache={}", f.paths.npm_cache.display());
        assert!(a.contains(&cache));
        let program = a.iter().position(|x| x == "/fixture/bin/npm").unwrap();
        assert_eq!(
            a[program + 1..],
            ["ci", "--ignore-scripts", "--no-audit", "--no-fund"]
        );
        let stage = npm[0].stage.as_ref().unwrap();
        assert!(!stage.root.starts_with(f.paths.src.parent().unwrap()));
        assert_eq!(
            npm[0].cmd.get_current_dir(),
            Some(stage.root.join("crates/console/web").as_path())
        );
        let src = &f.paths.src;
        let staged: Vec<_> = stage.files.iter().map(|(from, _)| from.clone()).collect();
        assert_eq!(
            staged,
            [
                src.join("crates/console/vendor/local-1.0.0.tgz"),
                web.join("lib/index.js"),
                web.join("lib/package.json"),
                web.join("package-lock.json"),
                web.join("package.json"),
            ]
        );
        for (from, to) in &stage.files {
            assert_eq!(to, &stage.root.join(from.strip_prefix(src).unwrap()));
        }
    }

    #[test]
    fn npm_with_every_download_cached_is_not_fetched() {
        let f = fixture();
        web(&f);
        let (_, path, _) = cacache_path(&f.paths.npm_cache, &sri(b"remote")).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"remote").unwrap();
        let plan = plan(&f.paths, &tools()).unwrap();
        assert_eq!(
            plan.iter().map(|p| p.what.as_str()).collect::<Vec<_>>(),
            ["cargo"]
        );
        // A corrupt download is a gap, and is removed before the fetch.
        fs::write(&path, b"tampered").unwrap();
        let plan = super::plan(&f.paths, &tools()).unwrap();
        assert_eq!(plan[1].corrupt, [path]);
    }

    #[test]
    fn staged_npm_copy_is_removed_after_the_fetch() {
        let f = fixture();
        web(&f);
        let fetches = plan(&f.paths, &tools()).unwrap();
        let root = fetches[1].stage.as_ref().unwrap().root.clone();
        let mut cargo = cargo(&f.paths.cargo_home, &f.paths.src);
        let cache = f.paths.npm_cache.clone();
        run(fetches, &f.logs, &Cancel::default(), |cmd, log| {
            let Some(cwd) = cmd.get_current_dir().filter(|c| c.starts_with(&root)) else {
                return cargo(cmd, log);
            };
            assert_eq!(
                fs::read(root.join("crates/console/vendor/local-1.0.0.tgz")).unwrap(),
                b"local"
            );
            assert!(!cwd.join(".npmrc").exists());
            assert!(!cwd.join("lib/node_modules").exists());
            let (_, path, _) = cacache_path(&cache, &sri(b"remote")).unwrap();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"remote").unwrap();
            ok()
        })
        .unwrap();
        assert!(!root.exists());
    }

    #[test]
    fn an_npm_input_outside_the_checkout_is_refused() {
        let f = fixture();
        let web = web(&f);
        let lock = npm_lock(b"remote").replace(
            "file:../vendor/local-1.0.0.tgz",
            "file:../../../../outside.tgz",
        );
        fs::write(web.join("package-lock.json"), lock).unwrap();
        let err = plan(&f.paths, &tools()).err().unwrap();
        assert_eq!(
            err,
            "npm crates/console/web: a local input is outside the checkout"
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
}
