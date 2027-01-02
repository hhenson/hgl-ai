//! A cap as its share name tells it, read and written, with a version.
//!
//! New shares use v2 names (`v2/{run|wait}/{limit}/{expect}/{held}/{most}/{rank}/{pid}/{n}/{since}`,
//! with hex numbers so they fit inside Linux's 107-byte abstract socket limit even with `in/`).
//! Legacy v1 names (`{run|wait}/{bytes}/{pid}/{n}/{since}`, decimal) are still read.
//! An unknown future version (`v<N>/{run|wait}/{limit}/...`) whose limit is readable counts at
//! its whole limit instead of failing every cap on the host.

use std::collections::HashSet;
use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use hgl_ai_kit::cap::DEFAULT_RANK;

/// Starts the name a cap inside another holds.
pub(super) const INSIDE: &str = "in/";
/// Starts a v2 share name.
pub(super) const V2_PREFIX: &str = "v2/";
/// Starts a nested holder of a v2 share.
const INSIDE_V2: &str = "in/v2/";

/// Whether `name` is a v2 share name (direct or nested holder).
pub(super) fn is_v2_name(name: &str) -> bool {
    name.starts_with(V2_PREFIX) || name.starts_with(INSIDE_V2)
}

/// One cap, as its share name tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Entry {
    pub(super) running: bool,
    pub(super) rank: u8,
    pub(super) limit: u64,
    pub(super) expect: u64,
    pub(super) held: u64,
    pub(super) most: u64,
    pub(super) pid: u32,
    /// Tells the caps of one process apart.
    pub(super) n: u32,
    /// When it asked, in milliseconds since boot.
    pub(super) since: u64,
}

impl Entry {
    /// Format this entry in the current (v2) share name format.
    pub(super) fn name(&self) -> String {
        let state = if self.running { "run" } else { "wait" };
        let Entry {
            rank,
            limit,
            expect,
            held,
            most,
            pid,
            n,
            since,
            ..
        } = self;
        format!(
            "v2/{state}/{limit:x}/{expect:x}/{held:x}/{most:x}/{rank:x}/{pid:x}/{n:x}/{since:x}"
        )
    }

    /// Compact base name without sampled `held`/`most` (used for `in/` holders).
    pub(super) fn base_name(&self) -> String {
        Entry {
            held: 0,
            most: 0,
            ..*self
        }
        .name()
    }

    /// Parse a v2 or legacy v1 share name.
    pub(super) fn parse(name: &str) -> Option<Entry> {
        if name.starts_with(V2_PREFIX) {
            Self::parse_v2(name)
        } else {
            Self::parse_v1(name)
        }
    }

    fn parse_v2(name: &str) -> Option<Entry> {
        let f: Vec<&str> = name.split('/').collect();
        let ["v2", state, limit, expect, held, most, rank, pid, n, since] = f[..] else {
            return None;
        };
        Some(Entry {
            running: parse_state(state)?,
            limit: parse_hex_u64(limit)?,
            expect: parse_hex_u64(expect)?,
            held: parse_hex_u64(held)?,
            most: parse_hex_u64(most)?,
            rank: parse_hex_u8(rank)?,
            pid: parse_hex_u32(pid)?,
            n: parse_hex_u32(n)?,
            since: parse_hex_u64(since)?,
        })
    }

    fn parse_v1(name: &str) -> Option<Entry> {
        let f: Vec<&str> = name.split('/').collect();
        let [state, bytes, pid, n, since] = f[..] else {
            return None;
        };
        let running = parse_state(state)?;
        let limit: u64 = bytes.parse().ok()?;
        let held = if running { limit } else { 0 };
        Some(Entry {
            running,
            rank: DEFAULT_RANK,
            limit,
            expect: limit,
            held,
            most: held,
            pid: pid.parse().ok()?,
            n: n.parse().ok()?,
            since: since.parse().ok()?,
        })
    }

    /// Parse an unknown future version (`v<N>/{run|wait}/{limit_hex}/...`, `N >= 3` without
    /// leading zeros) whose limit is readable as a share counted at its whole limit.
    fn parse_unknown_version(name: &str) -> Option<Entry> {
        let mut parts = name.split('/');
        let version = parts.next()?.strip_prefix('v')?;
        if version.is_empty()
            || version.starts_with('0')
            || !version.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let ver: u32 = version.parse().ok()?;
        if ver < 3 {
            return None;
        }
        let running = parse_state(parts.next()?)?;
        let limit = parse_hex_u64(parts.next()?).filter(|&n| n > 0)?;
        let held = if running { limit } else { 0 };
        Some(Entry {
            running,
            rank: DEFAULT_RANK,
            limit,
            expect: limit,
            held,
            most: held,
            pid: 0,
            n: 0,
            since: 0,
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

    /// Priority order under `count = "held"`: lower `--rank` first, then oldest.
    pub(super) fn before_ranked(&self, other: &Entry) -> bool {
        (self.rank, self.since, self.pid, self.n) < (other.rank, other.since, other.pid, other.n)
    }

    /// Whether two entries name the same share (ignoring sampled `held`/`most` updates).
    pub(super) fn same_share(&self, other: &Entry) -> bool {
        self.running == other.running
            && self.pid == other.pid
            && self.n == other.n
            && self.since == other.since
            && self.limit == other.limit
    }

    /// Merge another view of the same share (from an `in/` holder or a `Share::holds`
    /// transition), keeping the higher running peak and conservative held figure.
    fn merge(&mut self, other: Entry) {
        if other.most > self.most {
            self.most = other.most;
            self.held = other.held;
        } else if other.most == self.most {
            self.held = self.held.max(other.held);
        }
    }
}

fn parse_state(state: &str) -> Option<bool> {
    match state {
        "run" => Some(true),
        "wait" => Some(false),
        _ => None,
    }
}

fn is_hex(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_hex_u64(s: &str) -> Option<u64> {
    is_hex(s).then(|| u64::from_str_radix(s, 16).ok()).flatten()
}

fn parse_hex_u32(s: &str) -> Option<u32> {
    is_hex(s).then(|| u32::from_str_radix(s, 16).ok()).flatten()
}

fn parse_hex_u8(s: &str) -> Option<u8> {
    is_hex(s).then(|| u8::from_str_radix(s, 16).ok()).flatten()
}

/// The caps that `names` tell of, each once.
pub(super) fn entries(names: Vec<String>) -> io::Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut unknown_seen: HashSet<String> = HashSet::new();
    for name in names {
        if name == "gate" {
            continue;
        }
        // The outer cap's name, then the inner's pid and number.
        let outer = name
            .strip_prefix(INSIDE)
            .and_then(|n| n.rsplitn(3, '/').nth(2));
        let target = outer.unwrap_or(&name);
        if let Some(entry) = Entry::parse(target) {
            if let Some(existing) = entries.iter_mut().find(|e| e.same_share(&entry)) {
                existing.merge(entry);
            } else {
                entries.push(entry);
            }
        } else if let Some(entry) = Entry::parse_unknown_version(target) {
            if unknown_seen.insert(target.to_owned()) {
                entries.push(entry);
            }
        } else {
            return Err(io::Error::other(format!(
                "cannot read the running cap {name:?}"
            )));
        }
    }
    Ok(entries)
}

/// Tells the caps of one process apart.
pub(super) fn next() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}
