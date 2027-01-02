//! What a running cap holds (excluding reclaimable page cache), sampled and published into
//! its [`Share`] whenever it moves by `held_step_mib`.

#[cfg(any(target_os = "linux", test))]
use std::path::Path;

use super::Share;

/// Anonymous memory and shared memory (tmpfs) from cgroup v2 `memory.stat`. The kernel
/// counts tmpfs under `file`, but cannot reclaim it as page cache.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn unreclaimable(stat: &str) -> Option<u64> {
    let mut anon = None;
    let mut shmem = None;
    for line in stat.lines() {
        if let Some(v) = line.strip_prefix("anon ") {
            anon = v.trim().parse::<u64>().ok();
        } else if let Some(v) = line.strip_prefix("shmem ") {
            shmem = v.trim().parse::<u64>().ok();
        }
    }
    Some(anon?.saturating_add(shmem?))
}

/// Current unreclaimable held memory of a Linux cgroup v2 directory (scope or slice).
#[cfg(any(target_os = "linux", test))]
pub(crate) fn cgroup_held(dir: &Path) -> Option<u64> {
    let stat = crate::read_limited(dir.join("memory.stat"), crate::SMALL_READ).ok()?;
    unreclaimable(&stat)
}

/// Tracks sampled held memory of one supervised run and publishes into its [`Share`]
/// whenever held memory moves by at least `step` bytes.
#[derive(Debug)]
pub(crate) struct Held {
    step: u64,
    published: u64,
    most: u64,
    seen: bool,
}

impl Held {
    pub(crate) fn new(step: u64) -> Self {
        Self {
            step: step.max(1),
            published: 0,
            most: 0,
            seen: false,
        }
    }

    pub(crate) fn for_share(step: u64, share: Option<&Share>) -> Self {
        let mut h = Self::new(step);
        if let Some(share) = share {
            h.published = share.held();
            h.most = share.most();
            h.seen = h.most > 0;
        }
        h
    }

    /// Observe one complete held-memory reading. Returns `Some((held, most))` when the
    /// share should be updated.
    pub(crate) fn sample(&mut self, held: u64) -> Option<(u64, u64)> {
        self.seen = true;
        self.most = self.most.max(held);
        (held.abs_diff(self.published) >= self.step).then_some((held, self.most))
    }

    /// Observe a lower-bound reading (an incomplete process census on macOS): updates the
    /// peak and publishes upward moves, without publishing downward drops.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn sample_lower_bound(&mut self, held: u64) -> Option<(u64, u64)> {
        self.seen = true;
        self.most = self.most.max(held);
        (held > self.published && held - self.published >= self.step).then_some((held, self.most))
    }

    /// Commit `held` as published after [`Share::holds`] succeeded.
    pub(crate) fn mark_published(&mut self, held: u64) {
        self.published = held;
    }

    /// Observe a complete reading and publish into `share` when it moved by `step`.
    pub(crate) fn update(&mut self, held: u64, share: Option<&mut Share>) {
        if let Some((now, most)) = self.sample(held)
            && let Some(share) = share
            && share.holds(now, most).is_ok()
        {
            self.mark_published(now);
        }
    }

    /// Observe a lower-bound reading and publish upward moves into `share`.
    #[cfg(target_os = "macos")]
    pub(crate) fn update_lower_bound(&mut self, held: u64, share: Option<&mut Share>) {
        if let Some((now, most)) = self.sample_lower_bound(held)
            && let Some(share) = share
            && share.holds(now, most).is_ok()
        {
            self.mark_published(now);
        }
    }

    /// Highest positive held-memory reading observed, if any.
    pub(crate) fn peak(&self) -> Option<u64> {
        (self.seen && self.most > 0).then_some(self.most)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    #[test]
    fn unreclaimable_sums_anon_and_shmem_and_excludes_page_cache() {
        let stat = "anon 104857600\nfile 999999999\nkernel 5000\nshmem 2097152\nanon_thp 4096\n";
        assert_eq!(unreclaimable(stat), Some(104_857_600 + 2_097_152));
        // Order independent.
        assert_eq!(unreclaimable("shmem 5\nanon 7\n"), Some(12));
        // Half a reading is none.
        assert_eq!(unreclaimable("anon 100\n"), None);
        assert_eq!(unreclaimable("shmem 100\n"), None);
        assert_eq!(unreclaimable("anon bad\nshmem 0\n"), None);

        let dir = tempfile::tempdir().unwrap();
        assert_eq!(cgroup_held(dir.path()), None);
        std::fs::write(dir.path().join("memory.stat"), stat).unwrap();
        assert_eq!(cgroup_held(dir.path()), Some(104_857_600 + 2_097_152));
    }

    #[test]
    fn held_publishes_only_when_moving_by_step_and_keeps_peak() {
        let mut h = Held::new(64 * MIB);
        assert_eq!(h.peak(), None);
        assert_eq!(h.sample(0), None);
        assert_eq!(h.peak(), None);
        // Below step: updates peak, does not publish.
        assert_eq!(h.sample(30 * MIB), None);
        assert_eq!(h.peak(), Some(30 * MIB));
        // Reaches step: publishes (64M, 64M).
        assert_eq!(h.sample(64 * MIB), Some((64 * MIB, 64 * MIB)));
        // Failed publish leaves `published` unchanged so next sample retries.
        assert_eq!(h.sample(70 * MIB), Some((70 * MIB, 70 * MIB)));
        h.mark_published(70 * MIB);
        // Small move around 70M does not publish.
        assert_eq!(h.sample(120 * MIB), None);
        assert_eq!(h.peak(), Some(120 * MIB));
        // Move up by >= 64M publishes with latest most.
        assert_eq!(h.sample(134 * MIB), Some((134 * MIB, 134 * MIB)));
        h.mark_published(134 * MIB);
        // Lower-bound drop does not publish.
        assert_eq!(h.sample_lower_bound(10 * MIB), None);
        assert_eq!(h.peak(), Some(134 * MIB));
        // Complete drop by >= 64M publishes lower held while preserving most.
        assert_eq!(h.sample(70 * MIB), Some((70 * MIB, 134 * MIB)));
        h.mark_published(70 * MIB);
        assert_eq!(h.peak(), Some(134 * MIB));
        // Lower-bound jump up by >= 64M publishes.
        assert_eq!(
            h.sample_lower_bound(150 * MIB),
            Some((150 * MIB, 150 * MIB))
        );
    }
}
