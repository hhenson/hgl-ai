//! The programs of landed main that an implementor or a reviewer can run (hgl-ai#7877).
//! `contracts/README.md` ("Programs of landed main in a turn") says what the turn gets.
use crate::{Env, job::Job, launch::author_cargo_home, limits::Limits, redact::single_line};
use anyhow::{Context as _, Result, ensure};
use hgl_ai_kit::{
    adaptor::{login::plain_absolute, proc::executable},
    clock::{Time, parse_stamp},
};
use serde::Deserialize;
use std::{
    ffi::{OsStr, OsString},
    io::Write as _,
    os::unix::{ffi::OsStrExt as _, fs::PermissionsExt as _},
    path::{Path, PathBuf},
};

/// A row of `request.programs`. It has `missing`, or the four fields before it.
#[derive(Deserialize)]
pub struct Row {
    name: String,
    #[serde(rename = "for")]
    purpose: String,
    dir: Option<PathBuf>,
    file: Option<PathBuf>,
    main_sha: Option<String>,
    built_at: Option<String>,
    missing: Option<String>,
}

impl Row {
    /// The name becomes that of a file.
    pub fn check(&self) -> Result<()> {
        ensure!(
            crate::job::matches(&self.name, r"^[a-z0-9][a-z0-9_-]{0,39}$"),
            "invalid name of a program"
        );
        Ok(())
    }
}

/// What the turn has of the rows, for its prompt and its sandbox, which have to agree.
#[derive(Default)]
pub struct Programs {
    /// A line for each row, in their order.
    lines: Vec<String>,
    /// None where no program is there.
    entries: Option<Entries>,
    /// The directory of each program that is there.
    dirs: Vec<PathBuf>,
}

/// The one directory for PATH, with a file for each program. It goes with the job, which is
/// after the run.
struct Entries {
    _dir: tempfile::TempDir,
    at: PathBuf,
    path: OsString,
}

/// Make the entries for the rows of `j`. `own` has the task, checkout and session directories:
/// what is there can be written by a turn. Nothing here stops the turn.
pub fn prepare(env: &Env, j: &Job, limits: &Limits, own: [&Path; 3], now: Time) -> Programs {
    let mut programs = Programs::default();
    let rows = j.programs.as_deref().unwrap_or_default();
    if rows.is_empty() || !matches!(j.role.as_str(), "implementor" | "reviewer") {
        return programs;
    }
    let own = own.map(canonical_or_self);
    let cwd = &own[1];
    let before = search_path(env, j, limits, &own[0]);
    let entries = Entries::new(env, &before, &own)
        .inspect_err(|e| tracing::warn!("no directory for the turn's programs: {e:#}"));
    for row in rows {
        let said = if let Some(why) = &row.missing {
            format!("not there: {}", single_line(why, 1200))
        } else if on_path(&before, cwd, &row.name) {
            "left out, because your PATH has a command of that name already".into()
        } else {
            let made = entries
                .as_ref()
                .map_err(|e| anyhow::anyhow!("{e}"))
                .and_then(|entries| entries.add(row, &own, now));
            match made {
                Ok((dir, built)) => {
                    if !programs.dirs.contains(&dir) {
                        programs.dirs.push(dir);
                    }
                    built
                }
                Err(e) => {
                    tracing::warn!("no program {}: {e:#}", row.name);
                    format!("not there: {}", single_line(&e.to_string(), 300))
                }
            }
        };
        let purpose = single_line(&row.purpose, 800);
        let line = format!("- `{}` ({purpose}): {said}.", row.name);
        programs.lines.push(line);
    }
    programs.entries = entries.ok().filter(|_| !programs.dirs.is_empty());
    programs
}

impl Programs {
    /// The directories that cap lets the run read, and its PATH. None without a program.
    pub fn sandbox(&self) -> Option<(Vec<&Path>, &OsStr)> {
        let entries = self.entries.as_ref()?;
        let readable = [&entries.at]
            .into_iter()
            .chain(&self.dirs)
            .map(PathBuf::as_path)
            .collect();
        Some((readable, &entries.path))
    }

    /// The part of the prompt, and nothing for a turn without rows.
    pub fn told(&self, s: &mut String) {
        if self.lines.is_empty() {
            return;
        }
        s.push_str(include_str!("../skills/programs.md"));
        for line in &self.lines {
            s.push_str(line);
            s.push('\n');
        }
    }
}

impl Entries {
    fn new(env: &Env, before: &[PathBuf], own: &[PathBuf]) -> Result<Self> {
        let parent = env_path(env, "TMPDIR").unwrap_or_else(std::env::temp_dir);
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        // Cap takes no path with a link in it.
        let at = dir.path().canonicalize()?;
        ensure!(
            !own.iter().any(|own| overlap(&at, own)),
            "the directory for temporary files is where a turn can write"
        );
        let path = std::env::join_paths(before.iter().chain([&at]))?;
        let _dir = dir;
        Ok(Self { _dir, at, path })
    }

    /// Make the entry of `row`. Its directory, and what the prompt says of the build.
    fn add(&self, row: &Row, own: &[PathBuf], now: Time) -> Result<(PathBuf, String)> {
        let (Some(dir), Some(file), Some(sha), Some(at)) =
            (&row.dir, &row.file, &row.main_sha, &row.built_at)
        else {
            anyhow::bail!("the request does not say where it is or what it was built from");
        };
        crate::check_head(sha).ok().context("its commit is bad")?;
        let built = parse_stamp(at).context("the time of its build is bad")?;
        let gone = "its files are not on this host";
        ensure!(dir.is_absolute(), gone);
        let dir = dir.canonicalize().context(gone)?;
        let program = dir.join(file).canonicalize().context(gone)?;
        ensure!(
            program.starts_with(&dir),
            "its file is outside its directory"
        );
        ensure!(executable(&program), "its file is no program");
        ensure!(
            !own.iter().any(|own| overlap(&dir, own)),
            "its files are where a turn can write"
        );
        publish(&self.at, &row.name, |f| f.write_all(&script(&program)))?;
        let said = format!(
            "built from main at {}, {}, without the change of this task",
            &sha[..12],
            age(now, built)
        );
        Ok((dir, said))
    }
}

/// Write a wrapper to a temporary file first and publish it only once complete and
/// executable, so a failed write or duplicate name leaves no partial command on PATH.
fn publish(
    dir: &Path,
    name: &str,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<()> {
    let mut tmp = tempfile::Builder::new()
        .prefix(".entry-")
        .tempfile_in(dir)
        .context("its entry cannot be made")?;
    write(tmp.as_file_mut()).context("its entry cannot be written")?;
    tmp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o500))
        .context("its entry cannot be made")?;
    tmp.persist_noclobber(dir.join(name))
        .map_err(|e| e.error)
        .context("its entry cannot be made")?;
    Ok(())
}

/// Start `program` by its own path, so that it finds what is beside it. Cap gives the run a
/// private TMPDIR, but on Linux, and for Agy and Kimi, the HOME of the account, which the run
/// cannot write. Author Cargo sets CARGO_HOME to a persistent directory across turns. Keep the
/// program's HOME, CARGO_HOME and XDG caches inside the turn's private scratch.
fn script(program: &Path) -> Vec<u8> {
    let mut text = br#"#!/bin/sh
HOME=${TMPDIR:?names no directory for this program}/programs-home
CARGO_HOME=$HOME/.cargo
export HOME CARGO_HOME
unset XDG_CACHE_HOME XDG_CONFIG_HOME XDG_DATA_HOME XDG_STATE_HOME XDG_RUNTIME_DIR
mkdir -p "$CARGO_HOME" || exit 1
exec '"#
        .to_vec();
    for &b in program.as_os_str().as_bytes() {
        match b {
            b'\'' => text.extend(br"'\''"),
            b => text.push(b),
        }
    }
    text.extend(b"' \"$@\"\n");
    text
}

/// The turn's PATH without the programs. Each seat adaptor appends its Cargo bin directory
/// when it is not already on PATH, so put that directory before the programs here. On macOS
/// without author Cargo, Codex and Claude receive a per-run scratch HOME created inside cap
/// after launch, whose `.cargo/bin` is empty and unknown here.
fn search_path(env: &Env, j: &Job, limits: &Limits, task: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = env
        .get(OsStr::new("PATH"))
        .map(|path| std::env::split_paths(path).collect())
        .unwrap_or_default();
    let cargo = if j.role == "implementor" && j.author_cargo(limits) {
        Some(author_cargo_home(task))
    } else if matches!(j.binding.runtime.as_str(), "agy" | "kimi") {
        seat_home(env, &j.binding.runtime).map(|home| home.join(".cargo"))
    } else if cfg!(target_os = "linux") {
        env_path(env, "HOME").map(|home| home.join(".cargo"))
    } else {
        None
    };
    let bin = cargo.map(|cargo| cargo.join("bin"));
    if let Some(bin) = bin.filter(|bin| bin.is_absolute() && !dirs.contains(bin)) {
        dirs.push(bin);
    }
    dirs
}

fn env_path(env: &Env, key: &str) -> Option<PathBuf> {
    env.get(OsStr::new(key))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The HOME that `seat-agy` or `seat-kimi` uses to locate its `.cargo/bin`: `[seat-<runtime>]
/// home` from the host file when set, else the account home for Kimi on macOS, else `$HOME`.
fn seat_home(env: &Env, runtime: &str) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    let account = (runtime == "kimi").then(account_home).flatten();
    #[cfg(not(target_os = "macos"))]
    let account: Option<PathBuf> = None;
    seat_home_with(env, runtime, account)
}

fn seat_home_with(env: &Env, runtime: &str, account: Option<PathBuf>) -> Option<PathBuf> {
    let unit = format!("seat-{runtime}");
    if let Some(home) = configured_home(env, &unit) {
        return Some(home);
    }
    let env_home = env_path(env, "HOME");
    if let Some(account) = account
        && env_home
            .as_deref()
            .is_none_or(|home| same_dir(home, &account))
    {
        return Some(account);
    }
    env_home
}

fn configured_home(env: &Env, unit: &str) -> Option<PathBuf> {
    let table = crate::limits::host_table(env, unit).ok()?;
    let home = PathBuf::from(table.get("home")?.as_str()?);
    let ok = plain_absolute(&home)
        && home.parent().is_some()
        && home.components().collect::<PathBuf>().as_os_str() == home.as_os_str();
    ok.then_some(home)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    canonical_or_self(a) == canonical_or_self(b)
}

#[cfg(target_os = "macos")]
fn account_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    let mut buf = [0u8; 16 * 1024];
    let mut row: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found = std::ptr::null_mut();
    // SAFETY: `row` is plain data and `buf` outlives the copied `pw_dir` bytes.
    let ok = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            &mut row,
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut found,
        )
    };
    if ok != 0 || found.is_null() || row.pw_dir.is_null() {
        return None;
    }
    let dir = unsafe { std::ffi::CStr::from_ptr(row.pw_dir) }
        .to_bytes()
        .to_vec();
    Some(PathBuf::from(OsString::from_vec(dir))).filter(|dir| dir.is_absolute())
}

/// Whether the turn has a command `name` without the programs. Relative and empty PATH
/// components are searched relative to `cwd`, as the shell does.
fn on_path(dirs: &[PathBuf], cwd: &Path, name: &str) -> bool {
    dirs.iter().any(|dir| executable(&cwd.join(dir).join(name)))
}

fn canonical_or_self(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    let mut rest = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            rest.push(name.to_os_string());
        }
        if let Ok(mut real) = parent.canonicalize() {
            for part in rest.into_iter().rev() {
                real.push(part);
            }
            return real;
        }
        cur = parent;
    }
    path.to_path_buf()
}

fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn age(now: Time, built: Time) -> String {
    let minutes = (now - built).num_minutes().max(0);
    let (n, unit) = match minutes {
        0..120 => (minutes, "minute"),
        120..2880 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests;
