//! What the running steps have in memory, from one pass over the host's processes.
//!
//! Every waiting step asks for it at every look at the pool, under the pool's lock. A pass
//! for each running step at each question took all the time there was (hgl-ai#6298: about
//! 400,000 reads a second, and a step of 0.4 GB waited 20 minutes beside 100 GB free). So
//! one pass serves every question of the next [`FRESH`].
use crate::container::{NONCE_ENV, valid_nonce};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

/// How long a pass serves.
const FRESH: Duration = Duration::from_secs(1);

type Bytes = HashMap<String, u64>;

/// The last two passes. A step is credited with the lesser of the two, so one that has
/// just started, or let memory go, is taken to need the rest of its reservation.
#[derive(Default)]
struct Passes {
    at: Option<Duration>,
    before: Bytes,
    last: Bytes,
}

impl Passes {
    fn of(&mut self, nonce: &str, now: Duration, pass: impl FnOnce() -> Bytes) -> u64 {
        if self.at.is_none_or(|at| now.saturating_sub(at) >= FRESH) {
            self.before = std::mem::replace(&mut self.last, pass());
            self.at = Some(now);
        }
        let of = |pass: &Bytes| pass.get(nonce).copied().unwrap_or(0);
        of(&self.before).min(of(&self.last))
    }
}

/// The bytes that the processes of the step with this nonce have in memory. The cap
/// command owns the cgroup name; the nonce in the environment names the processes of one
/// reservation across launcher restarts. None where no process shows its environment.
pub(super) fn bytes(nonce: &str) -> Option<u64> {
    static PASSES: Mutex<Option<Passes>> = Mutex::new(None);
    if !cfg!(target_os = "linux") || !valid_nonce(nonce) {
        return None;
    }
    let mut passes = PASSES.lock().unwrap_or_else(|e| e.into_inner());
    let passes = passes.get_or_insert_default();
    Some(passes.of(nonce, super::admission::monotonic(), pass))
}

fn pass() -> Bytes {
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

fn anonymous(status: &str) -> Option<u64> {
    let kib = status.lines().find_map(|l| l.strip_prefix("RssAnon:"))?;
    let kib: u64 = kib.split_whitespace().next()?.parse().ok()?;
    Some(kib.saturating_mul(1024))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn at(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn one_pass_serves_every_step_that_asks_within_a_second() {
        let passes = Cell::new(0);
        let pass = || {
            passes.set(passes.get() + 1);
            Bytes::from([("a".into(), 7), ("b".into(), 9)])
        };
        let mut p = Passes::default();
        for ms in 0..1000 {
            for nonce in ["a", "b", "gone"] {
                p.of(nonce, at(ms), pass);
            }
        }
        assert_eq!(passes.get(), 1);
        assert_eq!(p.of("a", at(1000), pass), 7);
        assert_eq!(p.of("b", at(1000), pass), 9);
        assert_eq!(p.of("gone", at(1000), pass), 0);
        assert_eq!(passes.get(), 2);
    }

    #[test]
    fn a_step_is_credited_with_the_lesser_of_two_passes() {
        let mut p = Passes::default();
        let one = |n| move || Bytes::from([("a".into(), n)]);
        assert_eq!(p.of("a", at(0), one(60)), 0, "just started");
        assert_eq!(p.of("a", at(1000), one(80)), 60);
        assert_eq!(p.of("a", at(2000), one(20)), 20);
        assert_eq!(p.of("a", at(3000), Bytes::new), 0, "ended");
    }

    #[test]
    fn only_anonymous_memory_counts() {
        let status = "VmRSS:\t 900 kB\nRssAnon:\t     12 kB\nRssFile:\t 888 kB\n";
        assert_eq!(anonymous(status), Some(12 * 1024));
        assert_eq!(anonymous("Name:\tkthreadd\n"), None);
    }
}
