//! The control group of a run (hgl-ai#6097). Cap writes its slice to `.run.slice` before it
//! starts the command (`--slice-record`, `units/cap/README.md`). No process leaves it by a
//! new session, a closed lock or another environment, so it alone tells what is left.
use super::boot;
use anyhow::{Context as _, Result, bail, ensure};
use serde::Deserialize;
use std::{
    fs,
    io::{self, Write as _},
    path::{Component, Path, PathBuf},
};

const RECORD: &str = "the slice record of the run";
const GROUP: &str = "the control group of the run";

#[derive(Deserialize)]
struct Record {
    slice: String,
    cgroup: String,
    boot_id: String,
}

pub(super) struct Slice {
    root: PathBuf,
    /// None where no command was started in this boot.
    dir: Option<PathBuf>,
}

fn gone(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENODEV))
}

impl Slice {
    /// `root` is where the control groups are mounted.
    pub(super) fn read(record: &Path, root: PathBuf) -> Result<Self> {
        let text = match fs::read(record) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self { root, dir: None }),
            Err(e) => return Err(e).context(RECORD),
        };
        let record: Record = serde_json::from_slice(&text).context(RECORD)?;
        if record.boot_id != boot()? {
            return Ok(Self { root, dir: None });
        }
        // Everything in it can be killed, so it is the slice of one cap and nothing wider.
        let group = Path::new(&record.cgroup);
        let level = record.slice.strip_suffix(".slice");
        let level = level.and_then(|name| name.rsplit('-').next());
        ensure!(
            level.is_some_and(|level| level.starts_with("hgl_ai_cap_"))
                && group.file_name().is_some_and(|name| *name == *record.slice)
                && !group.components().any(|part| part == Component::ParentDir),
            "{RECORD} names no slice of a cap"
        );
        let dir = root.join(group.strip_prefix("/").context(RECORD)?);
        let dir = Some(dir);
        Ok(Self { root, dir })
    }

    /// Whether a process is in it. An error proves nothing.
    pub(super) fn populated(&self) -> Result<bool> {
        let Some(dir) = &self.dir else {
            return Ok(false);
        };
        match fs::read_to_string(dir.join("cgroup.events")) {
            Ok(text) => match text.lines().find_map(|l| l.strip_prefix("populated ")) {
                Some("0") => Ok(false),
                Some("1") => Ok(true),
                _ => bail!("{GROUP} does not say whether it is populated"),
            },
            // Without the hierarchy itself, a group that is not there proves nothing.
            Err(e) if gone(&e) => fs::metadata(self.root.join("cgroup.controllers"))
                .map(|_| false)
                .context("no control groups are mounted"),
            Err(e) => Err(e).context(GROUP),
        }
    }

    /// TERM to each process in it, as cap does it, or KILL to all of them at once.
    pub(super) fn signal(&self, kill: bool) -> Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        if !kill {
            term(dir);
            return Ok(());
        }
        let file = fs::File::options()
            .write(true)
            .open(dir.join("cgroup.kill"));
        match file.and_then(|mut file| file.write_all(b"1")) {
            Err(e) if !gone(&e) => Err(e).context("the control group of the run is not killed"),
            _ => Ok(()),
        }
    }
}

/// A process that this misses gets the KILL.
fn term(dir: &Path) {
    let procs = fs::read_to_string(dir.join("cgroup.procs")).unwrap_or_default();
    for pid in procs.lines().filter_map(|pid| pid.parse::<i32>().ok()) {
        if pid > 1 {
            // SAFETY: kill(2) reads and writes no memory.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
    for below in fs::read_dir(dir).into_iter().flatten().flatten() {
        if below.file_type().is_ok_and(|kind| kind.is_dir()) {
            term(&below.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_run_holds_its_checkout_unless_its_group_is_proven_empty() {
        let dir = tempfile::tempdir().unwrap();
        let (record, root) = (dir.path().join("record"), dir.path().join("cgroup"));
        let populated = || Slice::read(&record, root.clone())?.populated();
        assert!(!populated().unwrap(), "no command was started");
        let name = "app-hgl_ai_cap_1_0_2.slice";
        let write = |slice: &str, cgroup: &str, boot_id: &str| {
            let text = json!({"slice":slice,"cgroup":cgroup,"boot_id":boot_id});
            fs::write(&record, text.to_string()).unwrap();
        };
        let boot = boot().unwrap();
        write(name, &format!("/app.slice/{name}"), &boot);
        assert!(populated().is_err(), "no control groups are mounted");
        let group = root.join("app.slice").join(name);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("cgroup.controllers"), "").unwrap();
        assert!(!populated().unwrap(), "the group is gone");
        fs::create_dir_all(&group).unwrap();
        let events = group.join("cgroup.events");
        for (text, expected) in [
            ("populated 1\nfrozen 0\n", Some(true)),
            ("populated 0\nfrozen 0\n", Some(false)),
            ("frozen 0\n", None),
        ] {
            fs::write(&events, text).unwrap();
            assert_eq!(populated().ok(), expected, "{text}");
        }
        fs::remove_file(&events).unwrap();
        fs::create_dir(&events).unwrap();
        assert!(populated().is_err(), "it cannot be read");
        write(name, &format!("/app.slice/{name}"), "another");
        assert!(!populated().unwrap(), "no group outlives its boot");
        for (slice, cgroup) in [
            ("app.slice", "/app.slice"),
            (name, "/app.slice"),
            (name, format!("app.slice/{name}").as_str()),
            (name, format!("/../{name}").as_str()),
        ] {
            write(slice, cgroup, &boot);
            assert!(populated().is_err(), "{slice} {cgroup}");
        }
        fs::write(&record, "{").unwrap();
        assert!(populated().is_err());
    }
}
