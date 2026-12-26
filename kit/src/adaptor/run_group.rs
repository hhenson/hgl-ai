//! macOS run lock shared by roles, cap and bridge. After the run ID and boot
//! (`id:boot:`), each new leader appends its ten decimal digits before exec.
//! A short write prevents exec. Earlier complete records remain authoritative.
use anyhow::{Context as _, Result, ensure};
use std::io;
use std::os::unix::process::CommandExt as _;

pub const LOCK_FD: &str = "HGL_AI_RUN_LOCK_FD";
const WIDTH: usize = 10;

/// Group numbers alone may block checkout but never authorize a signal.
pub fn groups(marker: &str) -> Result<Vec<i32>> {
    let mut fields = marker.splitn(3, ':');
    let (_, Some(boot), Some(digits)) = (fields.next(), fields.next(), fields.next()) else {
        return Ok(Vec::new()); // Legacy ID or launch interrupted before fork.
    };
    if boot != crate::way::boot_id().context("no boot id")? {
        return Ok(Vec::new());
    }
    digits
        .as_bytes()
        .chunks_exact(WIDTH)
        .map(|chunk| {
            let group = std::str::from_utf8(chunk)?.parse::<i32>()?;
            ensure!(group > 1, "invalid run group");
            Ok(group)
        })
        .collect()
}

/// Only stack arithmetic and async-signal-safe calls after fork.
pub fn record(fd: i32) -> io::Result<()> {
    // SAFETY: getpgrp reads no memory. Both leaders establish their group first.
    let mut group = unsafe { libc::getpgrp() };
    let mut digits = [0; WIDTH];
    for digit in digits.iter_mut().rev() {
        *digit = b'0' + (group % 10) as u8;
        group /= 10;
    }
    // SAFETY: the initialized array covers the write. The inherited open
    // description shares the offset just past the previous record.
    let n = unsafe { libc::write(fd, digits.as_ptr().cast(), digits.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n as usize != digits.len() {
        return Err(io::ErrorKind::WriteZero.into());
    }
    Ok(())
}

/// Cap consumes the descriptor number once, so nested caps cannot mistake a
/// reused descriptor for the lock. Run after registering the setsid hook.
pub fn inherit(cmd: &mut std::process::Command) -> io::Result<()> {
    let Some(value) = std::env::var_os(LOCK_FD) else {
        return Ok(());
    };
    let fd = value
        .to_str()
        .and_then(|s| s.parse::<i32>().ok())
        .filter(|fd| *fd > 2)
        .ok_or(io::ErrorKind::InvalidInput)?;
    // Reject a stale descriptor before it could direct a write elsewhere.
    let run = std::env::var("HGL_AI_RUN").map_err(|_| io::ErrorKind::InvalidInput)?;
    let boot = crate::way::boot_id().ok_or(io::ErrorKind::InvalidData)?;
    let prefix = format!("{run}:{boot}:");
    let mut actual = vec![0u8; prefix.len()];
    // SAFETY: the buffer spans the requested length. pread leaves the shared
    // offset after the supervisor's record.
    let n = unsafe { libc::pread(fd, actual.as_mut_ptr().cast(), actual.len(), 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n as usize != actual.len() || actual != prefix.as_bytes() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    cmd.env_remove(LOCK_FD);
    // SAFETY: record only uses async-signal-safe calls.
    unsafe {
        cmd.pre_exec(move || record(fd));
    }
    Ok(())
}
