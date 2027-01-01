//! A cap as its name tells it, read and written.

use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// Starts the name a cap inside another holds.
pub(super) const INSIDE: &str = "in/";

/// One cap, as its socket's name tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Entry {
    pub(super) running: bool,
    pub(super) bytes: u64,
    pub(super) pid: u32,
    /// Tells the caps of one process apart.
    pub(super) n: u32,
    /// When it asked, in milliseconds since boot.
    pub(super) since: u64,
}

impl Entry {
    pub(super) fn name(&self) -> String {
        let state = if self.running { "run" } else { "wait" };
        let Entry {
            bytes,
            pid,
            n,
            since,
            ..
        } = self;
        format!("{state}/{bytes}/{pid}/{n}/{since}")
    }

    pub(super) fn parse(name: &str) -> Option<Entry> {
        let f: Vec<&str> = name.split('/').collect();
        let [state, bytes, pid, n, since] = f[..] else {
            return None;
        };
        Some(Entry {
            running: match state {
                "run" => true,
                "wait" => false,
                _ => return None,
            },
            bytes: bytes.parse().ok()?,
            pid: pid.parse().ok()?,
            n: n.parse().ok()?,
            since: since.parse().ok()?,
        })
    }

    /// Pids are reused, and a slice can outlive its cap: the time tells them apart.
    pub(super) fn id(&self) -> String {
        format!("{}_{}_{}", self.pid, self.n, self.since)
    }

    pub(super) fn age(&self, now: u64) -> Duration {
        Duration::from_millis(now.saturating_sub(self.since))
    }

    pub(super) fn before(&self, other: &Entry) -> bool {
        (self.since, self.pid, self.n) < (other.since, other.pid, other.n)
    }
}

/// The caps that `names` tell of, each once.
pub(super) fn entries(names: Vec<String>) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for name in names {
        if name == "gate" {
            continue;
        }
        // The outer cap's name, then the inner's pid and number.
        let outer = name
            .strip_prefix(INSIDE)
            .and_then(|n| n.rsplitn(3, '/').nth(2));
        let entry = Entry::parse(outer.unwrap_or(&name))
            .ok_or_else(|| io::Error::other(format!("cannot read the running cap {name:?}")))?;
        if !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    Ok(entries)
}

/// Tells the caps of one process apart.
pub(super) fn next() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}
