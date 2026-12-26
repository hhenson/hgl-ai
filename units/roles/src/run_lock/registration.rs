//! Publish launch groups in the boot-qualified file already read by bridge.
//! The registration lock serializes publication with recovery after role death.
use super::{Groups, Kept, boot, taken};
use anyhow::{Context as _, Result, ensure};
use std::{ffi::CString, fs::File, io, os::fd::AsRawFd as _, path::Path};

pub(super) const GROUPS: &str = "HGL_AI_RUN_GROUPS";

pub(super) fn acquire(path: &Path, extension: &str) -> Result<File> {
    let guard = crate::turn::open_lock(&path.with_extension(extension))?;
    ensure!(taken(&guard)?, "in-use");
    Ok(guard)
}

/// The supervisor can start the adaptor before the parent drops its command.
/// Distinct locks allow that handoff while excluding recovery during either fork.
pub(super) fn guard(path: &Path) -> Result<(File, File)> {
    Ok((acquire(path, "fork")?, acquire(path, "register")?))
}

pub(super) fn prepare(path: &Path, cmd: &mut tokio::process::Command) -> Result<()> {
    let groups = path.with_extension("groups");
    let publish = publisher(&groups, Groups::default(), acquire(path, "fork")?)?;
    cmd.process_group(0).env(GROUPS, groups);
    // SAFETY: the hook only fills a preallocated record, writes and renames it.
    unsafe { cmd.pre_exec(publish) };
    Ok(())
}

/// Prepare everything except the new group number before fork. Publish a
/// complete file or fail exec. A partial record must never replace a good one.
pub(super) fn publisher(
    path: &Path,
    groups: Groups,
    guard: File,
) -> Result<impl FnMut() -> io::Result<()> + Send + Sync + 'static> {
    let tmp = tempfile::NamedTempFile::new_in(path.parent().context("no state directory")?)?;
    let from = CString::new(tmp.path().as_os_str().as_encoded_bytes())?;
    let to = CString::new(path.as_os_str().as_encoded_bytes())?;
    let comma = !groups.0.is_empty();
    let mut data = serde_json::to_vec(&Kept {
        boot: boot()?,
        groups,
    })?;
    // Kept ends with the groups map and the enclosing object.
    ensure!(data.ends_with(b"}}"), "invalid group record");
    data.truncate(data.len() - 2);
    if comma {
        data.push(b',');
    }
    let start = data.len();
    data.extend_from_slice(b"           \":[]}}");
    Ok(move || {
        let _guard = &guard;
        // SAFETY: getpgrp reads no memory. The child already leads its group.
        let mut group = unsafe { libc::getpgrp() };
        let mut at = start + 11;
        while group > 0 {
            at -= 1;
            data[at] = b'0' + (group % 10) as u8;
            group /= 10;
        }
        data[at - 1] = b'"';
        // SAFETY: the descriptor, byte buffer and both C strings live in
        // this closure. write and rename are async-signal-safe.
        let n = unsafe { libc::write(tmp.as_raw_fd(), data.as_ptr().cast(), data.len()) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n as usize != data.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        if unsafe { libc::rename(from.as_ptr(), to.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
}
