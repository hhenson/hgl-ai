//! The client of a turn (hgl-ai#8575). The role that serves a turn goes on with the program it
//! was started from. So the commands in the turn come from a copy of that one, and not from
//! the staged place, where a later program can stand by then.
use crate::Env;
use anyhow::{Context, Result};
use hgl_ai_kit::sys::shell_quote;
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{Seek, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::OnceLock,
};
use tempfile::TempDir;

/// The groups of this unit, as its `unit.toml` has them.
const GROUPS: [&str; 6] = ["roles", "note", "ask", "act", "issue", "record"];
const FRONT: &str = "hgl-ai";
const PROGRAM: &str = "hgl-ai-roles";

static SERVING: OnceLock<File> = OnceLock::new();

/// Keep the file of this process open, for the turn that it may serve. The program calls this
/// at its start, since on macOS the file is found by its path. Without it, as in a test that is
/// not the program, a turn has the staged client.
pub fn hold() {
    #[cfg(target_os = "linux")]
    let path = std::io::Result::Ok(PathBuf::from("/proc/self/exe"));
    #[cfg(not(target_os = "linux"))]
    let path = std::env::current_exe();
    match path.and_then(File::open) {
        Ok(file) => drop(SERVING.set(file)),
        Err(e) => tracing::warn!("the file of this program cannot be read: {e}"),
    }
}

/// A directory with the `hgl-ai` of one turn. It is gone when this is dropped.
pub struct Client {
    _keep: TempDir,
    dir: PathBuf,
    path: OsString,
}

impl Client {
    /// None where it cannot be made: the turn then has the staged client.
    pub fn of(env: &Env) -> Option<Self> {
        Self::make(env, SERVING.get()?)
            .inspect_err(|e| tracing::warn!("the turn gets the staged client: {e:#}"))
            .ok()
    }

    fn make(env: &Env, mut serving: &File) -> Result<Self> {
        let path = env
            .get(OsStr::new("PATH"))
            .context("missing command path")?;
        let front = std::env::split_paths(path)
            .map(|dir| dir.join(FRONT))
            .find(|file| executable(file))
            .context("no hgl-ai on the command path")?;
        let front = std::path::absolute(front)?;
        let parent = env
            .get(OsStr::new("TMPDIR"))
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .canonicalize()?;
        let keep = tempfile::Builder::new()
            .prefix("roles-client-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        let dir = keep.path().to_owned();
        let program = dir.join(PROGRAM);
        serving.rewind()?;
        std::io::copy(&mut serving, &mut create(&program)?)?;
        create(&dir.join(FRONT))?.write_all(script(&program, &front)?.as_bytes())?;
        let dirs = std::iter::once(dir.clone()).chain(std::env::split_paths(path));
        let path = std::env::join_paths(dirs)?;
        Ok(Self {
            _keep: keep,
            dir,
            path,
        })
    }

    /// What the run has to be able to read.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The command path of the run.
    pub fn path(&self) -> &OsStr {
        &self.path
    }
}

fn executable(file: &Path) -> bool {
    file.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn create(path: &Path) -> std::io::Result<File> {
    let mut options = File::options();
    options.write(true).create_new(true).mode(0o500).open(path)
}

/// `hgl-ai` for the turn: `program` for the groups of this unit, and else the installed front.
/// It skips the flags that the front takes before a group, and `help`, which it hands on.
fn script(program: &Path, front: &Path) -> Result<String> {
    let word = |path: &Path| anyhow::Ok(shell_quote(path.to_str().context("a path of no text")?));
    Ok(format!(
        r#"#!/bin/sh
value=
for word in "$@"; do
    if [ -n "$value" ]; then value=; continue; fi
    case $word in
    --config) value=1 ;;
    --config=* | --json | help) ;;
    {groups}) exec {program} "$@" ;;
    *) break ;;
    esac
done
exec {front} "$@"
"#,
        groups = GROUPS.join(" | "),
        program = word(program)?,
        front = word(front)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn the_groups_are_those_of_the_unit() {
        let unit: toml::Value = toml::from_str(include_str!("../unit.toml")).unwrap();
        let groups = unit["commands"].as_array().unwrap();
        let groups: Vec<_> = groups.iter().map(|g| g.as_str().unwrap()).collect();
        assert_eq!(groups, GROUPS);
    }

    #[test]
    fn a_turn_has_the_program_that_serves_it_after_an_exchange() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (bin, staged) = (root.join("bin"), root.join("staged"));
        fs::create_dir(&bin).unwrap();
        fs::write(&staged, "old").unwrap();
        let serving = File::open(&staged).unwrap();
        fs::write(root.join("new"), "new").unwrap();
        fs::rename(root.join("new"), &staged).unwrap();
        let env: Env = [
            ("PATH".into(), bin.clone().into()),
            ("TMPDIR".into(), root.clone().into()),
        ]
        .into();
        // Without a front there is nothing to hand the other groups to.
        assert!(Client::make(&env, &serving).is_err());
        drop(create(&bin.join(FRONT)).unwrap());

        for _ in 0..2 {
            let client = Client::make(&env, &serving).unwrap();
            let program = client.dir().join(PROGRAM);
            assert_eq!(fs::read(&program).unwrap(), b"old");
            assert!(executable(&program) && executable(&client.dir().join(FRONT)));
            let dirs: Vec<_> = std::env::split_paths(client.path()).collect();
            assert_eq!(dirs, [client.dir(), &bin]);
            let dir = client.dir().to_owned();
            drop(client);
            assert!(!dir.exists());
        }
    }
}
