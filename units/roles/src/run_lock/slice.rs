//! The control group of a run (hgl-ai#6097). Cap writes its slice to the record before it
//! starts the command (`--slice-record`, `units/cap/README.md`). No process leaves it by a
//! new session, a closed lock or another environment, so it alone tells what is left.
use super::{RUN_ENV, boot};
use anyhow::{Context as _, Result, ensure};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use std::{
    fs,
    io::{self, ErrorKind, Read as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Component, Path, PathBuf},
};

#[derive(serde::Deserialize)]
struct Record {
    slice: String,
    cgroup: String,
    boot_id: String,
}

/// The group that `record` names below `root`, if a process is in it. An error proves nothing.
pub(super) fn populated(record: &Path, root: &Path, run: &str) -> Result<Option<PathBuf>> {
    let mut options = fs::File::options();
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = match options.read(true).open(record) {
        // The record comes before the ID, so an ID alone is of an earlier version.
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let old = carried(&format!("{RUN_ENV}={run}"))?;
            ensure!(!old, "a run that an earlier version started has not ended");
            return Ok(None);
        }
        file => file.context("the slice record of the run")?,
    };
    ensure!(file.metadata()?.is_file(), "the slice record is no file");
    let mut text = String::new();
    let bytes = file.take(64 << 10).read_to_string(&mut text)?;
    ensure!(bytes < 64 << 10, "the slice record is too long");
    if text.is_empty() {
        return Ok(None); // As the launch left it: cap started no command.
    }
    let record: Record = serde_json::from_str(&text).context("the slice record of the run")?;
    if record.boot_id != boot()? {
        return Ok(None);
    }
    // Everything in it can be killed, so it is the slice of one cap and nothing wider.
    let group = Path::new(&record.cgroup);
    let level = record.slice.strip_suffix(".slice");
    let level = level.and_then(|name| name.rsplit('-').next());
    ensure!(
        level.is_some_and(|level| level.starts_with("hgl_ai_cap_"))
            && group.file_name().is_some_and(|name| *name == *record.slice)
            && !group.components().any(|part| part == Component::ParentDir),
        "the slice record names no slice of a cap"
    );
    // Without the hierarchy itself, a group that is not there proves nothing.
    fs::metadata(root.join("cgroup.controllers")).context("no control groups are mounted")?;
    let group = root.join(group.strip_prefix("/")?);
    let events = match fs::read_to_string(group.join("cgroup.events")) {
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENODEV)) => return Ok(None),
        events => events.context("the control group of the run")?,
    };
    let says = |line| events.lines().any(|l| l == line);
    let some = says("populated 1");
    ensure!(some || says("populated 0"), "its state is not known");
    Ok(some.then_some(group))
}

/// TERM to each process in it, as cap does it. One that this misses gets the KILL.
pub(super) fn term(group: &Path) {
    let listed = || fs::read_to_string(group.join("cgroup.procs")).unwrap_or_default();
    let bind = |pid: &str| {
        let bound = pidfd_open(Pid::from_raw(pid.parse().ok()?)?, PidfdFlags::empty());
        Some((pid.to_owned(), bound.ok()?))
    };
    let bound: Vec<_> = listed().lines().filter_map(bind).collect();
    // While a bound process is there, its number is no other's. So one that is still listed
    // is in the group, or it has ended and the signal reaches nobody.
    let still = listed();
    let still = |pid: &str| still.lines().any(|line| line == pid);
    for (_, process) in bound.iter().filter(|(pid, _)| still(pid)) {
        let _ = pidfd_send_signal(process, Signal::TERM);
    }
    for below in fs::read_dir(group).into_iter().flatten().flatten() {
        term(&below.path()); // Nothing is found below a file.
    }
}

/// Whether a process has `variable` in its environment.
fn carried(variable: &str) -> Result<bool> {
    for entry in fs::read_dir("/proc")? {
        match fs::read(entry?.path().join("environ")) {
            Ok(env) if env.split(|b| *b == 0).any(|v| v == variable.as_bytes()) => return Ok(true),
            Err(e) if !unseen(&e) => return Err(e).context("the environment of a process"),
            _ => {}
        }
    }
    Ok(false)
}

/// It ended, may not be read or is no process: no evidence. Another failure leaves it open.
fn unseen(e: &io::Error) -> bool {
    use libc::{EACCES, ENOENT, ENOTDIR, ESRCH};
    matches!(e.raw_os_error(), Some(EACCES | ENOENT | ENOTDIR | ESRCH))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_holds_its_checkout_unless_its_group_is_proven_empty() {
        let dir = tempfile::tempdir().unwrap();
        let (record, root) = (dir.path().join("record"), dir.path().join("cgroup"));
        let held = || populated(&record, &root, "none").ok().map(|g| g.is_some());
        assert_eq!(held(), Some(false), "no process has the ID");
        fs::write(&record, "").unwrap();
        assert_eq!(held(), Some(false), "no command was started");
        let (name, boot) = ("app-hgl_ai_cap_1_0_2.slice", boot().unwrap());
        let path = format!("/app.slice/{name}");
        let good = serde_json::json!({"slice":name,"cgroup":path,"boot_id":boot}).to_string();
        let write = |from: &str, to: &str| fs::write(&record, good.replace(from, to)).unwrap();
        write(&boot, "another");
        assert_eq!(held(), Some(false), "no group outlives its boot");
        write("", "");
        assert_eq!(held(), None, "no control groups are mounted");
        let events = root.join(&path[1..]).join("cgroup.events");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("cgroup.controllers"), "").unwrap();
        assert_eq!(held(), Some(false), "the group is gone");
        fs::create_dir_all(&events).unwrap();
        assert_eq!(held(), None, "it cannot be read");
        fs::remove_dir(&events).unwrap();
        for (text, expected) in [("1", Some(true)), ("", None), ("0", Some(false))] {
            fs::write(&events, format!("populated {text}\nfrozen 0\n")).unwrap();
            assert_eq!(held(), expected, "{text}");
        }
        for (from, to) in [
            (name, "app.slice"),
            (r#""slice":"app"#, r#""slice":"other"#),
            (r#""slice":"#, r#""no":"#),
            (r#""/app"#, r#""app"#),
            ("/app.slice", "/.."),
            ("}", &format!("}}{}", " ".repeat(64 << 10))),
        ] {
            write(from, to);
            assert_eq!(held(), None, "{from}");
        }
        fs::remove_file(&record).unwrap();
        std::os::unix::fs::symlink("none", &record).unwrap();
        assert_eq!(held(), None, "a link, also to nothing");
    }

    #[test]
    fn a_look_that_failed_for_another_reason_is_no_proof() {
        let unseen = |code| unseen(&io::Error::from_raw_os_error(code));
        assert!(unseen(libc::ESRCH) && unseen(libc::EACCES) && !unseen(libc::EMFILE));
    }
}
