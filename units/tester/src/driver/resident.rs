//! What the running steps have in memory, and what the host has free, as one reading.
//!
//! Every waiting step asks for it at every look at the pool, under the pool's lock. A pass
//! over the host's processes for each running step at each question took all the time
//! there was (hgl-ai#6298: about 400,000 reads a second, and a step of 0.4 GB waited 20
//! minutes beside 100 GB free). So one reading keeps steps waiting for the next [`FRESH`].
//! A step starts only on a reading taken for it.
use super::capacity::Capacity;
use std::collections::HashMap;
use std::io;
use std::time::Duration;

/// How long a reading serves.
const FRESH: Duration = Duration::from_secs(1);

/// Bytes in memory by the nonce of the step.
pub(super) type Bytes = HashMap<String, u64>;

/// The free memory between two passes over the processes. The three stay together: a step
/// that lets memory go later is still credited only against the free memory of that
/// moment, and one that starts later is in neither pass, so its whole reservation counts.
pub(super) struct Reading {
    until: Duration,
    before: Bytes,
    pub free: Capacity,
    after: Bytes,
}

impl Reading {
    /// What the step had in memory at the first and at the second pass.
    pub fn of(&self, nonce: Option<&str>) -> (u64, u64) {
        let of = |pass: &Bytes| nonce.and_then(|n| pass.get(n)).copied().unwrap_or(0);
        (of(&self.before), of(&self.after))
    }

    /// Whether both passes saw a process of the step. Without that, its two zeroes only
    /// say that it gets no credit.
    pub fn knows(&self, nonce: Option<&str>) -> bool {
        nonce.is_some_and(|n| self.before.contains_key(n) && self.after.contains_key(n))
    }
}

/// The reading that serves at present.
pub(super) struct Readings {
    pass: fn() -> Bytes,
    last: Option<Reading>,
}

impl Readings {
    /// The host's own processes, by the nonce in their environment, which names those of
    /// one reservation across launcher restarts. None where no process shows it.
    #[cfg(target_os = "linux")]
    pub fn live() -> Option<Self> {
        Some(Self::by(pass))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn live() -> Option<Self> {
        None
    }

    #[cfg(any(target_os = "linux", test))]
    pub fn by(pass: fn() -> Bytes) -> Self {
        Self { pass, last: None }
    }

    /// The next question takes a reading of its own.
    pub fn renew(&mut self) {
        self.last = None;
    }

    pub fn get(
        &mut self,
        clock: impl Fn() -> Duration,
        free: impl FnOnce() -> io::Result<Capacity>,
    ) -> io::Result<&Reading> {
        let now = clock();
        let reading = match self.last.take().filter(|r| now < r.until) {
            Some(reading) => reading,
            None => {
                let before = (self.pass)();
                let free = free()?;
                let after = (self.pass)();
                Reading {
                    until: clock().saturating_add(FRESH),
                    before,
                    free,
                    after,
                }
            }
        };
        Ok(self.last.insert(reading))
    }
}

#[cfg(target_os = "linux")]
fn pass() -> Bytes {
    use crate::container::{NONCE_ENV, valid_nonce};

    let me = std::process::id();
    let mut all = Bytes::new();
    for process in crate::procs::list() {
        if process.pid == me || process.zombie {
            continue;
        }
        let Ok(process) = crate::procs::Process::open(process.pid) else {
            continue;
        };
        let Ok(Some(nonce)) = process.variable(NONCE_ENV) else {
            continue;
        };
        let Some(bytes) = std::fs::read_to_string(format!("/proc/{}/status", process.pid()))
            .ok()
            .and_then(|status| anonymous(&status))
        else {
            continue;
        };
        // The pid may have moved to another process before its status was read.
        if valid_nonce(&nonce) && process.variable(NONCE_ENV).ok().flatten() == Some(nonce.clone())
        {
            let sum = all.entry(nonce).or_default();
            *sum = sum.saturating_add(bytes);
        }
    }
    all
}

#[cfg(any(target_os = "linux", test))]
fn anonymous(status: &str) -> Option<u64> {
    let kib = status.lines().find_map(|l| l.strip_prefix("RssAnon:"))?;
    let kib: u64 = kib.split_whitespace().next()?.parse().ok()?;
    Some(kib.saturating_mul(1024))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_anonymous_memory_counts() {
        let status = "VmRSS:\t 900 kB\nRssAnon:\t     12 kB\nRssFile:\t 888 kB\n";
        assert_eq!(anonymous(status), Some(12 * 1024));
        assert_eq!(anonymous("Name:\tkthreadd\n"), None);
    }
}
