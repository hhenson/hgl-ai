//! The host's memory, from `/proc/meminfo`.

use std::io;

/// Read `MemTotal` from `/proc/meminfo` without modifying any state.
pub(crate) fn host_ram() -> io::Result<u64> {
    meminfo("MemTotal:")
}

pub(super) fn meminfo(key: &str) -> io::Result<u64> {
    parse_meminfo(&std::fs::read_to_string("/proc/meminfo")?, key)
}

pub(super) fn parse_meminfo(text: &str, key: &str) -> io::Result<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.trim().strip_suffix(" kB"))
        .and_then(|kb| kb.trim().parse::<u64>().ok()?.checked_mul(1024))
        .ok_or_else(|| io::Error::other(format!("/proc/meminfo has no usable {key}")))
}
