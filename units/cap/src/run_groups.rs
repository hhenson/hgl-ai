//! Roles records the supervisor's group. Record the new session too, before
//! sandbox-exec or any command can start a writer or close the inherited run lock.
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ffi::{CString, OsString};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::{NamedTempFile, TempPath};

const GROUPS: &str = "HGL_AI_RUN_GROUPS";
const RUN: &str = "HGL_AI_RUN";

#[derive(Deserialize)]
struct Kept {
    boot: String,
    groups: BTreeMap<i32, Vec<serde_json::Value>>,
}

struct RegistrationLock(File);

impl Drop for RegistrationLock {
    fn drop(&mut self) {
        // A concurrent fork can keep the open file description alive until exec.
        let _ = self.0.unlock();
    }
}

pub(super) struct Registration {
    file: File,
    _temporary: TempPath,
    // Drop after the temporary path, including when spawn failed before rename.
    _lock: RegistrationLock,
    source: CString,
    destination: CString,
    offset: libc::off_t,
    existing: Vec<i32>,
}

fn environment(cmd: &Command, name: &str) -> Option<OsString> {
    match cmd.get_envs().find(|(key, _)| *key == name) {
        Some((_, value)) => value.map(OsString::from),
        None => std::env::var_os(name),
    }
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular run file"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(super) fn prepare(cmd: &mut Command) -> io::Result<Option<Registration>> {
    let Some(path) = environment(cmd, GROUPS).map(PathBuf::from) else {
        return Ok(None);
    };
    cmd.env_remove(GROUPS);
    let run = environment(cmd, RUN)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| io::Error::other("missing run id"))?;
    prepare_record(&path, run.as_bytes())
        .map(Some)
        .map_err(|e| io::Error::other(format!("cannot register run groups: {e}")))
}

fn prepare_record(path: &Path, run: &[u8]) -> io::Result<Registration> {
    if !path.is_absolute()
        || !path.file_name().is_some_and(|name| {
            name.as_bytes().ends_with(b".run.groups") && name.len() > b".run.groups".len()
        })
    {
        return Err(io::Error::other("invalid run groups path"));
    }
    let check_run = || -> io::Result<()> {
        if read(&path.with_extension("lock"))? != run {
            return Err(io::Error::other("run id mismatch"));
        }
        Ok(())
    };
    // Check before creating anything, then again under the recovery lock.
    check_run()?;
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path.with_extension("register"))?;
    if !lock.metadata()?.is_file() {
        return Err(io::Error::other("invalid registration lock"));
    }
    lock.try_lock()?;
    let lock = RegistrationLock(lock);
    check_run()?;
    let kept: Kept = serde_json::from_slice(&read(path)?)?;
    // SAFETY: getpgrp takes no arguments.
    let supervisor = unsafe { libc::getpgrp() };
    if hgl_ai_kit::way::boot_id().as_deref() != Some(kept.boot.as_str())
        || !kept.groups.contains_key(&supervisor)
        || kept.groups.keys().any(|id| *id <= 0)
    {
        return Err(io::Error::other("wrong boot or supervisor in run groups"));
    }

    // Leave whitespace before the quoted key so the digits need no leading zeroes.
    let mut file = NamedTempFile::new_in(path.parent().unwrap())?;
    file.write_all(br#"{"boot":"#)?;
    serde_json::to_writer(&mut file, &kept.boot)?;
    file.write_all(br#","groups":{"#)?;
    let offset = file.stream_position()? as libc::off_t;
    file.write_all(br#"           ":[],"#)?;
    let groups = serde_json::to_vec(&kept.groups)?;
    // The supervisor check guarantees at least one entry. Append the rest
    // of the map after its opening brace, then close the outer object.
    file.write_all(&groups[1..])?;
    file.write_all(b"}")?;
    let (file, temporary) = file.into_parts();
    Ok(Registration {
        _lock: lock,
        source: CString::new(temporary.as_os_str().as_bytes())?,
        _temporary: temporary,
        destination: CString::new(path.as_os_str().as_bytes())?,
        file,
        offset,
        existing: kept.groups.into_keys().collect(),
    })
}

impl Registration {
    // After fork: no formatting, allocation, destructors of owned resources or locks.
    pub(super) fn publish(&self, mut group: i32) -> io::Result<()> {
        if group <= 0 || self.existing.contains(&group) {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let mut key = [b' '; 11];
        let mut index = key.len();
        while group > 0 {
            index -= 1;
            key[index] = b'0' + (group % 10) as u8;
            group /= 10;
        }
        key[index - 1] = b'"';
        // SAFETY: the descriptor and both C strings live through spawn. The key
        // fits the reserved slot (at most ten digits and the opening quote).
        unsafe {
            let written = libc::pwrite(
                self.file.as_raw_fd(),
                key.as_ptr().cast(),
                key.len(),
                self.offset,
            );
            if written < 0 {
                return Err(io::Error::last_os_error());
            }
            if written != key.len() as isize {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            if libc::rename(self.source.as_ptr(), self.destination.as_ptr()) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod preparation {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn publication_is_atomic_and_accepts_the_longest_group_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("task.run.groups");
        // SAFETY: getpgrp takes no arguments.
        let group = unsafe { libc::getpgrp() };
        let mut kept = json!({
            "boot": hgl_ai_kit::way::boot_id().unwrap(),
            "groups": { (group.to_string()): [] }
        });
        std::fs::write(&path, kept.to_string()).unwrap();
        std::fs::write(path.with_extension("lock"), "run").unwrap();
        let record = prepare_record(&path, b"run").unwrap();
        assert!(record.publish(group).is_err());
        let old = File::open(&path).unwrap();
        record.publish(i32::MAX).unwrap();
        assert_eq!(serde_json::from_reader::<_, Value>(old).unwrap(), kept);
        kept["groups"][i32::MAX.to_string()] = json!([]);
        assert_eq!(
            serde_json::from_slice::<Value>(&read(&path).unwrap()).unwrap(),
            kept
        );
    }
}

#[cfg(test)]
crate::integration_items!("run_groups.rs");
