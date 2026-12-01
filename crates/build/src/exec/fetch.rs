//! The dependency-fetch phase of a profiled macOS builder (hgl-ai#555). Recipe steps run
//! in the loopback-only builder-step profile and read Cargo and npm caches offline, so
//! the builder fills those caches first, outside the profile and with network:
//! `cargo fetch --locked` for the checkout's `Cargo.lock`, and `npm ci --ignore-scripts`
//! on a copy of each `package.json` and `package-lock.json`.
//!
//! No project code runs: Cargo fetches without building (no build scripts), npm runs no
//! package scripts, and both start in a scratch directory outside the checkout, with a
//! clean environment and a fresh `HOME`, so that neither the checkout's `.cargo/`,
//! `rust-toolchain.toml` or `.npmrc` nor the builder account's own configuration and
//! credentials are read. The fetchers do run as the builder account, unconfined: a
//! checkout whose symlinks lead outside it is refused, so that a manifest cannot be a
//! link to one of the account's files.
//!
//! A lockfile once fetched leaves a stamp ([`hgl_ai_seatbelt::fetch_stamp`]) in the
//! cache it filled; the next build with the same lockfile fetches nothing.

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
/// The largest lockfile or manifest read.
const LOCK_BYTES: u64 = 64 << 20;

/// Where a fetch reads and writes.
pub(crate) struct Paths {
    /// The checkout.
    pub src: PathBuf,
    /// The Cargo home the steps use.
    pub cargo_home: PathBuf,
    /// The npm cache the steps use.
    pub npm_cache: PathBuf,
    /// A directory of this fetch's own, outside the checkout: the fetchers' working
    /// directory, `HOME` and `TMPDIR`.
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

/// One fetch to run.
pub(crate) struct Fetch {
    /// `cargo`, or `npm <dir>` (the lockfile's directory in the checkout).
    pub what: String,
    pub cmd: Command,
    /// Written when the fetch succeeds.
    pub stamp: PathBuf,
    /// npm: the directory to create, and the checkout files to copy into it.
    pub stage: Option<(PathBuf, Vec<PathBuf>)>,
    /// The log's file name in the build's log directory.
    pub log: String,
    /// The fetcher's fresh, empty `HOME`.
    pub home: PathBuf,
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

/// Cargo reads `$CARGO_HOME/config.toml` (and its credentials) wherever it starts, and
/// confined steps write the Cargo home. The step profile denies those files and the
/// home's own entry (`Local::profiled_step`); one written before that, or a home that
/// is a link, is refused here rather than read by a fetch outside the profile.
fn trusted_cargo_home(home: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(home) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("the Cargo home: {e}")),
        Ok(m) if !m.is_dir() => return Err("the Cargo home is not a directory".into()),
        Ok(_) => {}
    }
    for name in hgl_ai_seatbelt::CARGO_HOME_CONFIG {
        match std::fs::symlink_metadata(home.join(name)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => {
                return Err(format!(
                    "the Cargo home has a {name}, which a confined step can write; remove it"
                ));
            }
        }
    }
    Ok(())
}

/// `/usr/bin/env -i NAME=VALUE ... PROGRAM`: nothing of the builder's environment
/// reaches the fetcher but `PATH`, the locale and the developer directory.
fn clean_command(program: &Path, cwd: &Path, vars: Vec<(&str, OsString)>) -> Command {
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

/// The fetches `p.src` still needs: none for a lockfile whose stamp is in its cache.
pub(crate) fn plan(p: &Paths, tools: &Tools) -> Result<Vec<Fetch>, String> {
    if p.scratch.starts_with(&p.src) {
        return Err("the fetch scratch directory is inside the checkout".into());
    }
    let survey = survey(&p.src)?;
    let home = p.scratch.join("home");
    let base = |extra: Vec<(&'static str, OsString)>| {
        let mut v: Vec<(&str, OsString)> = vec![
            ("HOME", home.clone().into_os_string()),
            ("TMPDIR", p.scratch.clone().into_os_string()),
        ];
        v.extend(extra);
        v
    };
    let mut out = Vec::new();
    let cargo_lock = p.src.join("Cargo.lock");
    if std::fs::symlink_metadata(&cargo_lock).is_ok() {
        let lock = bounded_read(&cargo_lock)?;
        bounded_read(&p.src.join("Cargo.toml"))?;
        let stamp = hgl_ai_seatbelt::fetch_stamp(&p.cargo_home, &lock);
        if !stamp.is_file() {
            let cargo = tools
                .cargo
                .as_deref()
                .ok_or("the checkout has a Cargo.lock and cargo is not on PATH")?;
            trusted_cargo_home(&p.cargo_home)?;
            let mut vars = base(vec![("CARGO_HOME", p.cargo_home.clone().into_os_string())]);
            if let Some(r) = &p.rustup_home {
                vars.push(("RUSTUP_HOME", r.clone().into_os_string()));
            }
            let mut cmd = clean_command(cargo, &p.scratch, vars);
            cmd.args(["fetch", "--locked", "--manifest-path"])
                .arg(p.src.join("Cargo.toml"));
            out.push(Fetch {
                what: "cargo".into(),
                cmd,
                stamp,
                stage: None,
                log: "fetch-cargo.log".into(),
                home: home.clone(),
            });
        }
    }
    for (i, lock_path) in survey.locks.iter().enumerate() {
        let dir = lock_path.parent().unwrap_or(&p.src);
        let what = format!("npm {}", shown(&p.src, dir));
        let lock = bounded_read(lock_path)?;
        let manifest = dir.join("package.json");
        bounded_read(&manifest)?;
        let stamp = hgl_ai_seatbelt::fetch_stamp(&p.npm_cache, &lock);
        if stamp.is_file() {
            continue;
        }
        let Some(npm) = tools.npm.as_deref() else {
            // The step that needs it reports npm missing; nothing to fill here.
            tracing::warn!("{what}: npm is not on PATH; its cache is not filled");
            continue;
        };
        let stage = p.scratch.join(format!("npm-{i}"));
        let mut cmd = clean_command(
            npm,
            &stage,
            base(vec![
                ("npm_config_cache", p.npm_cache.clone().into_os_string()),
                ("npm_config_ignore_scripts", "true".into()),
                ("npm_config_audit", "false".into()),
                ("npm_config_fund", "false".into()),
                ("npm_config_update_notifier", "false".into()),
            ]),
        );
        cmd.args(["ci", "--ignore-scripts", "--no-audit", "--no-fund"]);
        out.push(Fetch {
            what,
            cmd,
            stamp,
            stage: Some((stage, vec![manifest, lock_path.clone()])),
            log: format!("fetch-npm-{i}.log"),
            home: home.clone(),
        });
    }
    // Only a fetch reads through the checkout as the builder account: a checkout whose
    // lockfiles are all fetched already needs no fetch and is not refused.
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

fn write_stamp(stamp: &Path, what: &str) -> std::io::Result<()> {
    let dir = stamp.parent().expect("a stamp has a directory");
    std::fs::create_dir_all(dir)?;
    let tmp = tempfile::NamedTempFile::new_in(dir)?;
    std::fs::write(tmp.path(), format!("{what}\n"))?;
    tmp.persist(stamp).map_err(|e| e.error)?;
    Ok(())
}

/// Run `fetches` in order with `run(cmd, log)`, each log in `log_dir`. Stops at the
/// first that does not succeed; a stamp is written only for one that did.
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
        if let Some((stage, files)) = &f.stage {
            let _ = std::fs::remove_dir_all(stage);
            std::fs::create_dir_all(stage).map_err(|e| format!("{}: {e}", f.what))?;
            for file in files {
                // Copied from what survey() and bounded_read() found regular files.
                let name = file.file_name().expect("a file name");
                std::fs::write(stage.join(name), bounded_read(file)?)
                    .map_err(|e| format!("{}: {e}", f.what))?;
            }
        }
        std::fs::create_dir_all(&f.home).map_err(|e| format!("{}: {e}", f.what))?;
        let log = log_dir.join(&f.log);
        let r = run(&f.cmd, &log);
        if let Some((stage, _)) = &f.stage {
            let _ = std::fs::remove_dir_all(stage);
        }
        if let Some(why) = failure(&r, &log) {
            return Err(format!("{}: {why} (log {})", f.what, f.log));
        }
        write_stamp(&f.stamp, &f.what).map_err(|e| format!("{}: stamp: {e}", f.what))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::Cancel;
    use std::fs;

    struct Fixture {
        _dir: tempfile::TempDir,
        paths: Paths,
        logs: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("job/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        fs::write(src.join("Cargo.lock"), "version = 4\n").unwrap();
        let scratch = dir.path().join("job/tmp/fetch");
        fs::create_dir_all(&scratch).unwrap();
        let logs = dir.path().join("logs");
        fs::create_dir_all(&logs).unwrap();
        let paths = Paths {
            src,
            cargo_home: dir.path().join("cache/cargo"),
            npm_cache: dir.path().join("cache/npm"),
            scratch,
            rustup_home: None,
        };
        Fixture {
            _dir: dir,
            paths,
            logs,
        }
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

    #[test]
    fn cargo_fetch_runs_outside_the_checkout_with_a_clean_environment() {
        let f = fixture();
        let plan = plan(&f.paths, &tools()).unwrap();
        assert_eq!(plan.len(), 1);
        let cmd = &plan[0].cmd;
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
        assert_eq!(
            a[program + 1..],
            [
                "fetch".to_string(),
                "--locked".into(),
                "--manifest-path".into(),
                f.paths.src.join("Cargo.toml").display().to_string()
            ]
        );
        // The checkout's .cargo/config.toml and rust-toolchain.toml are found from the
        // working directory: it is not the checkout's.
        let cwd = cmd.get_current_dir().unwrap();
        assert_eq!(cwd, f.paths.scratch);
        assert!(!cwd.starts_with(&f.paths.src));
    }

    #[test]
    fn a_scripted_lockfile_change_is_fetched_again() {
        let f = fixture();
        let mut ran = Vec::new();
        let mut runner = |cmd: &Command, _: &Path| {
            ran.push(args(cmd));
            ok()
        };
        run(
            plan(&f.paths, &tools()).unwrap(),
            &f.logs,
            &Cancel::default(),
            &mut runner,
        )
        .unwrap();
        // The same lockfile: fresh, nothing to fetch.
        assert!(plan(&f.paths, &tools()).unwrap().is_empty());
        // main moved on: a new lockfile is fetched before any step runs.
        fs::write(
            f.paths.src.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"new\"\n",
        )
        .unwrap();
        let again = plan(&f.paths, &tools()).unwrap();
        assert_eq!(again.len(), 1);
        run(again, &f.logs, &Cancel::default(), &mut runner).unwrap();
        assert_eq!(ran.len(), 2);
        assert!(plan(&f.paths, &tools()).unwrap().is_empty());
    }

    #[test]
    fn a_network_failure_is_reported_and_leaves_no_stamp() {
        let f = fixture();
        let fetches = plan(&f.paths, &tools()).unwrap();
        let stamp = fetches[0].stamp.clone();
        let err = run(fetches, &f.logs, &Cancel::default(), |_, log| {
            fs::write(
                log,
                "    Updating crates.io index\nerror: Could not resolve host: index.crates.io\n",
            )
            .unwrap();
            StepRun {
                exit: Some(101),
                ..StepRun::default()
            }
        })
        .unwrap_err();
        assert!(err.starts_with("cargo: exit 101"), "{err}");
        assert!(err.contains("Could not resolve host"), "{err}");
        assert!(err.ends_with("(log fetch-cargo.log)"), "{err}");
        assert!(!stamp.exists());
        assert_eq!(plan(&f.paths, &tools()).unwrap().len(), 1);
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
                StepRun {
                    exit: Some(1),
                    ..StepRun::default()
                }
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

    #[test]
    fn npm_fills_the_cache_from_a_copy_with_scripts_off() {
        let f = fixture();
        let web = f.paths.src.join("crates/console/web");
        fs::create_dir_all(&web).unwrap();
        fs::write(
            web.join("package.json"),
            r#"{"scripts":{"preinstall":"touch pwned","postinstall":"touch pwned"}}"#,
        )
        .unwrap();
        fs::write(web.join("package-lock.json"), "{}").unwrap();
        fs::write(web.join(".npmrc"), "git=/evil\n").unwrap();
        // node_modules and dot directories hold no lockfile of the checkout's own.
        for skipped in ["node_modules/dep", ".hidden"] {
            fs::create_dir_all(web.join(skipped)).unwrap();
            fs::write(web.join(skipped).join("package-lock.json"), "{}").unwrap();
        }
        let plan = plan(&f.paths, &tools()).unwrap();
        let npm: Vec<_> = plan.iter().filter(|p| p.what.starts_with("npm")).collect();
        assert_eq!(npm.len(), 1);
        assert_eq!(npm[0].what, "npm crates/console/web");
        let a = args(&npm[0].cmd);
        assert!(a.contains(&"npm_config_ignore_scripts=true".to_string()));
        let program = a.iter().position(|x| x == "/fixture/bin/npm").unwrap();
        assert_eq!(
            a[program + 1..],
            ["ci", "--ignore-scripts", "--no-audit", "--no-fund"]
        );
        let (stage, files) = npm[0].stage.as_ref().unwrap();
        assert_eq!(npm[0].cmd.get_current_dir(), Some(stage.as_path()));
        assert!(!stage.starts_with(&f.paths.src));
        // Only the manifest and its lockfile: not the checkout's .npmrc.
        assert_eq!(
            files,
            &[web.join("package.json"), web.join("package-lock.json")]
        );
    }

    #[test]
    fn staged_npm_copy_is_removed_and_stamped() {
        let f = fixture();
        fs::write(f.paths.src.join("package.json"), "{}").unwrap();
        fs::write(f.paths.src.join("package-lock.json"), "{\"v\":1}").unwrap();
        let fetches = plan(&f.paths, &tools()).unwrap();
        assert_eq!(fetches.len(), 2);
        let stage = fetches[1].stage.as_ref().unwrap().0.clone();
        run(fetches, &f.logs, &Cancel::default(), |cmd, _| {
            if let Some(cwd) = cmd.get_current_dir().filter(|c| *c == stage) {
                assert_eq!(
                    fs::read(cwd.join("package-lock.json")).unwrap(),
                    b"{\"v\":1}"
                );
                assert!(!cwd.join(".npmrc").exists());
            }
            ok()
        })
        .unwrap();
        assert!(!stage.exists());
        assert!(plan(&f.paths, &tools()).unwrap().is_empty());
    }

    #[test]
    fn npm_without_npm_is_skipped() {
        let f = fixture();
        fs::write(f.paths.src.join("package.json"), "{}").unwrap();
        fs::write(f.paths.src.join("package-lock.json"), "{}").unwrap();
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
        // A lockfile fetched already needs no fetch, and nothing is read through the link.
        let fresh = hgl_ai_seatbelt::fetch_stamp(
            &f.paths.cargo_home,
            &fs::read(f.paths.src.join("Cargo.lock")).unwrap(),
        );
        write_stamp(&fresh, "cargo").unwrap();
        assert!(plan(&f.paths, &tools()).unwrap().is_empty());
        fs::remove_file(fresh).unwrap();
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

    /// Review 6122833840: a step writes the Cargo home; its config.toml would make the
    /// fetch, outside the profile, run a wrapper of the step's.
    #[test]
    fn a_cargo_home_a_step_configured_is_refused() {
        let f = fixture();
        fs::create_dir_all(&f.paths.cargo_home).unwrap();
        assert_eq!(plan(&f.paths, &tools()).unwrap().len(), 1);
        for name in hgl_ai_seatbelt::CARGO_HOME_CONFIG {
            let planted = f.paths.cargo_home.join(name);
            fs::write(&planted, "[build]\nrustc-wrapper = \"/evil\"\n").unwrap();
            let err = plan(&f.paths, &tools()).err().unwrap();
            assert_eq!(
                err,
                format!("the Cargo home has a {name}, which a confined step can write; remove it")
            );
            fs::remove_file(&planted).unwrap();
            // A link counts as written, whatever it points at.
            std::os::unix::fs::symlink("/nonexistent", &planted).unwrap();
            assert!(plan(&f.paths, &tools()).is_err());
            fs::remove_file(&planted).unwrap();
        }
        // A Cargo home that is itself a link (a step cannot make one under the profile).
        let real = f.paths.cargo_home.with_file_name("elsewhere");
        fs::rename(&f.paths.cargo_home, &real).unwrap();
        std::os::unix::fs::symlink(&real, &f.paths.cargo_home).unwrap();
        assert_eq!(
            plan(&f.paths, &tools()).err().unwrap(),
            "the Cargo home is not a directory"
        );
    }

    /// The same with a real `cargo fetch`, whose configured rustc wrapper would run.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_planted_cargo_home_wrapper_never_runs() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture();
        let marker = f.paths.src.parent().unwrap().join("wrapper-ran");
        fs::write(
            f.paths.src.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            f.paths.src.join("Cargo.lock"),
            "version = 3\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::create_dir_all(f.paths.src.join("src")).unwrap();
        fs::write(f.paths.src.join("src/lib.rs"), "").unwrap();
        let wrapper = f.paths.cargo_home.join("bin/wrapper.sh");
        fs::create_dir_all(wrapper.parent().unwrap()).unwrap();
        fs::write(
            &wrapper,
            format!("#!/bin/sh\ntouch '{}'\nexec \"$@\"\n", marker.display()),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            f.paths.cargo_home.join("config.toml"),
            format!(
                "[build]\nrustc-wrapper = {:?}\n",
                wrapper.display().to_string()
            ),
        )
        .unwrap();
        let tools = Tools {
            cargo: crate::exec::local::find_on_path("cargo"),
            npm: None,
        };
        let cancel = Cancel::default();
        let spec = hgl_ai_cap::CapSpec::new(4 << 30).with_time(std::time::Duration::from_secs(600));
        let fetched = plan(&f.paths, &tools).and_then(|fetches| {
            run(fetches, &f.logs, &cancel, |cmd, log| {
                crate::exec::local::run_capped(cmd, spec, log, &cancel)
            })
        });
        assert!(
            !marker.exists(),
            "the step's wrapper ran outside the profile"
        );
        assert!(fetched.is_err());
    }

    #[test]
    fn scratch_inside_the_checkout_is_refused() {
        let mut f = fixture();
        f.paths.scratch = f.paths.src.join("tmp");
        assert!(plan(&f.paths, &tools()).is_err());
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
        let touch = format!("touch '{}'", marker.display());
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
            )
            .replace('\'', ""),
        )
        .unwrap();
        fs::write(
            src.join("package-lock.json"),
            "{\"name\":\"fixture\",\"version\":\"1.0.0\",\"lockfileVersion\":3,\"requires\":true,\"packages\":{\"\":{\"name\":\"fixture\",\"version\":\"1.0.0\",\"hasInstallScript\":true}}}",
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
        result.unwrap_or_else(|e| panic!("{e}: {logs:?}"));
        assert!(
            !marker.exists(),
            "project code ran during {what:?}: {logs:?}"
        );
        assert!(plan(&f.paths, &tools).unwrap().is_empty());
        // No node_modules or lockfile rewrite in the checkout.
        assert!(!src.join("node_modules").exists());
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
}
