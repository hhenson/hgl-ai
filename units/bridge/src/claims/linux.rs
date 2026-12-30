//! Linux runs that closed their inherited lock (roles, run_lock.rs).
use anyhow::{Context as _, Result, ensure};
use hgl_ai_kit::{
    slice_record::{SliceRecord, SliceState},
    way,
};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read as _},
    path::Path,
};

pub(super) fn running(file: &File, lock: &Path, proc: &Path, cgroups: &Path) -> Result<bool> {
    let mut id = String::new();
    file.take(65).read_to_string(&mut id)?;
    if id.is_empty() {
        return Ok(false);
    }
    ensure!(id.len() <= 64, "run ID too long");
    let legacy = || {
        let since = snapshot(&lock.with_extension("since"), &id);
        carried(proc, &format!("HGL_AI_RUN={id}"), since.as_ref())
    };
    // Only IDs in the format accepted by roles can name a slice file.
    if !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return legacy();
    }

    // Current roles creates this marker before writing the ID. Only a missing
    // record calls for the older protocol. Another run's slice never counts.
    // As in roles, resolve links in the state directory while leaving the
    // record itself for the kit to open without following links.
    let record = lock.with_extension(format!("{id}.slice"));
    let dir = record
        .parent()
        .context("no state directory")?
        .canonicalize()?;
    let path = dir.join(record.file_name().context("no slice record name")?);
    match SliceRecord::read_optional(&path) {
        Ok(Some(record)) => match record.state_in(cgroups, way::boot_id().as_deref()) {
            SliceState::Empty => Ok(false),
            SliceState::Populated(_) => Ok(true),
            SliceState::Unknown(why) => anyhow::bail!("unknown state of the run's slice: {why}"),
        },
        Ok(None) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => legacy(),
        Err(e) => Err(e).context("the slice record of a run"),
    }
}

// An optional lower bound, never grounds to ignore a readable marker.
type Since = (u64, BTreeSet<u32>);

fn snapshot(path: &Path, id: &str) -> Option<Since> {
    let text = fs::read_to_string(path).ok()?;
    let (run, rest) = text.split_once(':')?;
    let (boot, data) = rest.split_once(':')?;
    if run != id || boot != way::boot_id()? {
        return None;
    }
    serde_json::from_str(data).ok()
}

fn carried(proc: &Path, variable: &str, since: Option<&Since>) -> Result<bool> {
    for entry in fs::read_dir(proc)? {
        let entry = entry?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let path = entry.path();
        match fs::read(path.join("environ")) {
            Ok(env) if env.split(|b| *b == 0).any(|v| v == variable.as_bytes()) => return Ok(true),
            Err(e) if possible(&path, pid, since, &e) => {
                return Err(e)
                    .with_context(|| format!("cannot read the environment of process {pid}"));
            }
            _ => {}
        }
    }
    Ok(false)
}

fn possible(path: &Path, pid: u32, since: Option<&Since>, error: &io::Error) -> bool {
    // A missing environ alone does not prove that the process disappeared.
    if let Ok(stat) = fs::read(path.join("stat"))
        && let Some(end) = stat.iter().rposition(|b| *b == b')')
    {
        // comm can contain spaces, ')' and non-UTF8 bytes. State is field 3,
        // starttime is field 22, in ticks since boot.
        let mut fields = stat[end + 1..]
            .split(|b| b.is_ascii_whitespace())
            .filter(|f| !f.is_empty());
        if matches!(fields.next(), Some(b"Z" | b"X" | b"x")) {
            return false;
        }
        if let Some((tick, present)) = since
            && let Some(start) = fields
                .nth(18)
                .and_then(|f| std::str::from_utf8(f).ok())
                .and_then(|f| f.parse::<u64>().ok())
            && (start < *tick || (start == *tick && present.contains(&pid)))
        {
            return false;
        }
    }
    if error.kind() == io::ErrorKind::PermissionDenied
        && let Ok(status) = fs::read(path.join("status"))
        && other_account(&status)
    {
        return false;
    }
    !matches!(fs::metadata(path), Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)))
}

fn other_account(status: &[u8]) -> bool {
    // A non-dumpable process can have root-owned proc files even for our UID.
    let Some(ids) = status
        .split(|b| *b == b'\n')
        .find_map(|line| line.strip_prefix(b"Uid:"))
        .and_then(|s| std::str::from_utf8(s).ok())
    else {
        return false;
    };
    // SAFETY: geteuid reads no memory.
    let uid = unsafe { libc::geteuid() };
    let mut ids = ids.split_ascii_whitespace();
    (0..4).all(|_| {
        ids.next()
            .and_then(|id| id.parse::<u32>().ok())
            .is_some_and(|id| id != uid)
    }) && ids.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(path: &Path, state: char, tick: u64) {
        let middle = "0 ".repeat(18);
        fs::write(
            path.join("stat"),
            format!("42 (a ) name) {state} {middle}{tick} 0\n"),
        )
        .unwrap();
    }

    #[test]
    fn an_unreadable_live_process_keeps_the_claim_until_retry() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let lock = root.join("task.run.lock");
        fs::write(&lock, "abc").unwrap();
        fs::write(lock.with_extension("previous.slice"), "").unwrap();
        let check = || running(&File::open(&lock).unwrap(), &lock, root, root);
        let path = root.join("42");
        fs::create_dir(&path).unwrap();
        stat(&path, 'S', 21);
        let env = path.join("environ");
        fs::create_dir(&env).unwrap();
        assert!(check().is_err(), "failed read");
        fs::remove_dir(&env).unwrap();
        assert!(check().is_err(), "missing environ but still live");
        fs::write(&env, b"A=B\0HGL_AI_RUN=abc\0C=D").unwrap();
        assert!(check().unwrap());
        fs::write(&env, b"HGL_AI_RUN=abcd\0XHGL_AI_RUN=abc\0").unwrap();
        assert!(!check().unwrap());
        fs::remove_file(&env).unwrap();
        stat(&path, 'Z', 21);
        assert!(!check().unwrap());
        fs::remove_dir_all(&path).unwrap();
        assert!(!possible(
            &path,
            42,
            None,
            &io::Error::from_raw_os_error(libc::EIO)
        ));
        assert!(!check().unwrap());
    }

    #[test]
    fn only_this_runs_snapshot_excludes_older_processes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let lock = root.join("task.run.lock");
        fs::write(&lock, "abc").unwrap();
        let check = || running(&File::open(&lock).unwrap(), &lock, root, root);
        let path = root.join("42");
        fs::create_dir(&path).unwrap();
        stat(&path, 'R', 20);
        let boot = way::boot_id().unwrap();
        let write = |record: &str| fs::write(lock.with_extension("since"), record).unwrap();
        for bad in [
            format!("other:{boot}:[21,[42]]"),
            "abc:old:[21,[42]]".into(),
            format!("abc:{boot}:[21,"),
        ] {
            write(&bad);
            assert!(check().is_err());
        }
        write(&format!("abc:{boot}:[21,[]]"));
        assert!(!check().unwrap());
        stat(&path, 'S', 21);
        assert!(check().is_err(), "new in the same tick");
        write(&format!("abc:{boot}:[21,[42]]"));
        assert!(!check().unwrap());
        stat(&path, 'S', 22);
        assert!(check().is_err(), "PID reused");
        fs::write(path.join("stat"), "incomplete").unwrap();
        assert!(check().is_err());
    }

    #[test]
    fn permission_denial_only_excludes_a_known_other_account() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let denied = io::Error::from_raw_os_error(libc::EACCES);
        let held = || possible(path, 42, None, &denied);
        assert!(held());
        // SAFETY: geteuid reads no memory.
        let own = unsafe { libc::geteuid() };
        let other = own ^ 1;
        let write = |uid| {
            fs::write(
                path.join("status"),
                format!("Name:\ta\nUid:\t{uid}\t{other}\t{other}\t{other}\n"),
            )
            .unwrap()
        };
        write(own);
        assert!(held());
        write(other);
        assert!(!held());
        assert!(possible(
            path,
            42,
            None,
            &io::Error::from_raw_os_error(libc::EIO)
        ));
    }

    #[test]
    fn only_the_state_directory_may_be_a_link() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("state")).unwrap();
        symlink("state", root.join("alias")).unwrap();
        let lock = root.join("alias/task.run.lock");
        fs::write(&lock, "abc").unwrap();
        let check = || running(&File::open(&lock).unwrap(), &lock, root, root);
        fs::create_dir(root.join("42")).unwrap();
        fs::write(root.join("42/environ"), b"HGL_AI_RUN=abc\0").unwrap();
        assert!(check().unwrap(), "legacy marker through a linked directory");
        let record = lock.with_extension("abc.slice");
        fs::write(&record, "").unwrap();
        assert!(
            !check().unwrap(),
            "pre-launch record through a linked directory"
        );
        fs::rename(&record, root.join("state/target")).unwrap();
        symlink("target", &record).unwrap();
        assert!(check().is_err(), "the record itself is a link");
    }

    #[test]
    fn a_current_run_uses_its_own_slice_record() {
        let dir = tempfile::tempdir().unwrap();
        let cgroups = dir.path().canonicalize().unwrap();
        let lock = dir.path().join("task.run.lock");
        fs::write(&lock, "abc").unwrap();
        let check = || {
            running(
                &File::open(&lock).unwrap(),
                &lock,
                &dir.path().join("absent"),
                &cgroups,
            )
        };
        let record = lock.with_extension("abc.slice");
        fs::write(&record, "").unwrap();
        assert!(!check().unwrap(), "no command launched");
        fs::write(&record, "{").unwrap();
        assert!(check().is_err(), "incomplete record");

        let name = "app-hgl_ai_cap_1_0_2.slice";
        let slice =
            SliceRecord::new(name.into(), format!("/{name}"), way::boot_id().unwrap()).unwrap();
        fs::write(&record, serde_json::to_vec(&slice).unwrap()).unwrap();
        let group = cgroups.join(name);
        fs::create_dir(&group).unwrap();
        let events = group.join("cgroup.events");
        fs::write(&events, "frozen 0\n").unwrap();
        assert!(check().is_err(), "unknown population");
        fs::write(&events, "populated 1\n").unwrap();
        assert!(check().unwrap(), "a process remains in the slice");
        fs::write(&events, "populated 0\n").unwrap();
        assert!(!check().unwrap(), "the slice is empty");
    }
}
