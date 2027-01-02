//! The programs of landed main that an implementor or a reviewer can run (hgl-ai#7877).
//! `docs/programs.md` says what the turn gets.
use crate::{Env, job::Job, launch::author_cargo_home, limits::Limits, redact::single_line};
use anyhow::{Context as _, Result, ensure};
use hgl_ai_kit::clock::{Time, parse_stamp};
use serde::Deserialize;
use std::{
    ffi::{OsStr, OsString},
    io::Write as _,
    os::unix::{
        ffi::OsStrExt as _,
        fs::{OpenOptionsExt as _, PermissionsExt as _},
    },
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

/// Make the entries for the rows of `j`. `own` has the task's directories: what is there can
/// be the work of a turn. Nothing here stops the turn.
pub fn prepare(env: &Env, j: &Job, limits: &Limits, own: [&Path; 2], now: Time) -> Programs {
    let mut programs = Programs::default();
    let rows = j.programs.as_deref().unwrap_or_default();
    if rows.is_empty() || !matches!(j.role.as_str(), "implementor" | "reviewer") {
        return programs;
    }
    let before = search_path(env, j, limits, own[0]);
    let entries = Entries::new(&before, &own)
        .inspect_err(|e| tracing::warn!("no directory for the turn's programs: {e:#}"))
        .ok();
    for row in rows {
        let said = if let Some(why) = &row.missing {
            format!("not there: {}", single_line(why, 1200))
        } else if on_path(&before, &row.name) {
            "left out, because your PATH has a command of that name already".into()
        } else {
            let made = entries
                .as_ref()
                .context("the turn has no directory for it")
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
    programs.entries = entries.filter(|_| !programs.dirs.is_empty());
    programs
}

impl Programs {
    /// The directories that cap lets the run read, and its PATH. None without a program.
    /// `session` is the one directory that the run can write and that was not known when the
    /// entries were made.
    pub fn sandbox(&self, session: &Path) -> Option<(Vec<&Path>, &OsStr)> {
        let entries = self.entries.as_ref()?;
        let all = [&entries.at].into_iter().chain(&self.dirs);
        let readable = all.map(PathBuf::as_path).filter(|dir| {
            // Cap would refuse the whole run.
            let inside = overlap(dir, session);
            if inside {
                tracing::warn!("a program of the turn is in its session and cannot be granted");
            }
            !inside
        });
        Some((readable.collect(), &entries.path))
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
    fn new(before: &[PathBuf], own: &[&Path]) -> Result<Self> {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        // Cap takes no path with a link in it.
        let at = dir.path().canonicalize()?;
        ensure!(
            !own.iter().any(|own| overlap(&at, own)),
            "the directory for temporary files is in the task's"
        );
        let path = std::env::join_paths(before.iter().chain([&at]))?;
        let _dir = dir;
        Ok(Self { _dir, at, path })
    }

    /// Make the entry of `row`. Its directory, and what the prompt says of the build.
    fn add(&self, row: &Row, own: &[&Path], now: Time) -> Result<(PathBuf, String)> {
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
        ensure!(runs(&program), "its file is no program");
        ensure!(
            !own.iter().any(|own| overlap(&dir, own)),
            "its files are where a turn can write"
        );
        let mut entry = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o500)
            .open(self.at.join(&row.name))
            .context("its entry cannot be made")?;
        entry
            .write_all(&script(&program))
            .context("its entry cannot be written")?;
        let said = format!(
            "built from main at {}, {}, without the change of this task",
            &sha[..12],
            age(now, built)
        );
        Ok((dir, said))
    }
}

/// Start `program` by its own path, so that it finds what is beside it. Cap gives the run a
/// private TMPDIR, but on Linux, and for Agy, the HOME of the account, which the run cannot
/// write. The login's XDG directories are as closed, and without them the caches follow HOME.
fn script(program: &Path) -> Vec<u8> {
    let mut text = br#"#!/bin/sh
HOME=${TMPDIR:?names no directory for this program}/programs-home
export HOME
unset XDG_CACHE_HOME XDG_CONFIG_HOME XDG_DATA_HOME XDG_STATE_HOME XDG_RUNTIME_DIR
mkdir -p "$HOME" || exit 1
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

/// The turn's PATH without the programs. A seat adaptor puts Cargo's directory last where it
/// is not there yet, so it is added here, before the programs. On macOS only Agy's adaptor
/// has the HOME of the account. That of the others is new and empty.
fn search_path(env: &Env, j: &Job, limits: &Limits, task: &Path) -> Vec<PathBuf> {
    let get = |key: &str| env.get(OsStr::new(key)).filter(|v| !v.is_empty());
    let mut dirs: Vec<PathBuf> = get("PATH")
        .map(|path| std::env::split_paths(path).collect())
        .unwrap_or_default();
    let cargo = if j.role == "implementor" && j.author_cargo(limits) {
        Some(author_cargo_home(task))
    } else if cfg!(target_os = "linux") || j.binding.runtime == "agy" {
        get("HOME").map(|home| Path::new(home).join(".cargo"))
    } else {
        None
    };
    let bin = cargo.map(|cargo| cargo.join("bin"));
    if let Some(bin) = bin.filter(|bin| bin.is_absolute() && !dirs.contains(bin)) {
        dirs.push(bin);
    }
    dirs
}

/// Whether the turn has a command `name` without the programs.
fn on_path(dirs: &[PathBuf], name: &str) -> bool {
    dirs.iter()
        .any(|dir| dir.is_absolute() && runs(&dir.join(name)))
}

fn runs(file: &Path) -> bool {
    file.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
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
