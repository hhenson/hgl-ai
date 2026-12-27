//! Memory available to steps.
use crate::recipe::Step;
use std::io;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Capacity {
    pub bytes: u64,
}

impl Capacity {
    pub fn linux(reserve: u64, meminfo: &str) -> io::Result<Self> {
        let available = meminfo
            .lines()
            .find_map(|line| line.strip_prefix("MemAvailable:"))
            .and_then(|s| s.trim().strip_suffix(" kB"))
            .and_then(|s| s.trim().parse::<u64>().ok())
            .and_then(|kb| kb.checked_mul(1024))
            .ok_or_else(|| io::Error::other("missing or invalid MemAvailable"))?;
        Ok(Self {
            bytes: available.saturating_sub(reserve),
        })
    }

    /// The pool pays what a step holds, MemAvailable the part its sample may
    /// have missed. [`Growth`] is paid once for all steps.
    pub fn deduct(&mut self, pool: &mut u64, hold: Hold) {
        *pool = pool.saturating_sub(hold.charged);
        self.bytes = self.bytes.saturating_sub(hold.unsampled);
    }
}

/// What a running step holds, and the growth it may still need (hgl-ai#2904,
/// carried from v2 by hgl-ai#3008).
///
/// The pool expects growth as far as the reservation exceeds the most the step
/// has held so far. MemAvailable, the safety limit, expects regrowth up to the
/// whole grant, since a step past one peak can reach another while a competing
/// grant runs. Each pays the part [`Growth::held`] gives. Without both reads
/// around the MemAvailable sample (not launched yet, a relaunch, or a failed read)
/// a step gets no RSS credit: both pay the larger of its grant and the most it
/// has held, whole.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Hold {
    /// Charged whole: resident bytes, or all it may use without both reads.
    pub charged: u64,
    /// Resident now: the larger of the reads either side of MemAvailable,
    /// `None` without both.
    pub resident: Option<u64>,
    /// Growth the pool still expects.
    pub growth: u64,
    /// Growth MemAvailable still expects.
    pub regrowth: u64,
    /// Charged whole against MemAvailable, which counted only the smaller read:
    /// the difference between the reads, or `charged` without both.
    pub unsampled: u64,
    /// The larger read that succeeded, 0 without one: the most it is known to
    /// hold, kept as its peak even when the other read failed.
    pub seen: u64,
}

impl Hold {
    pub fn new(reserved: u64, reached: u64, before: Option<u64>, after: Option<u64>) -> Self {
        let seen = before.max(after).unwrap_or(0);
        let Some((before, after)) = before.zip(after) else {
            let charged = reserved.max(reached).max(seen);
            return Self {
                charged,
                unsampled: charged,
                seen,
                ..Self::default()
            };
        };
        let resident = before.max(after);
        Self {
            charged: resident,
            resident: Some(resident),
            growth: reserved.saturating_sub(reached.max(resident)),
            regrowth: reserved.saturating_sub(resident),
            unsampled: resident - before.min(after),
            seen,
        }
    }
}

/// The growth all running steps may still need (hgl-ai#3066, carried by hgl-ai#3128).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Growth {
    total: u64,
    largest: u64,
}

impl Growth {
    pub fn add(&mut self, bytes: u64) {
        self.total = self.total.saturating_add(bytes);
        self.largest = self.largest.max(bytes);
    }

    /// What to hold back: `percent` (`step_growth_percent`) of the sum, and at least
    /// `least` percent (`step_growth_largest_percent`) of the largest growth of one
    /// step, both rounded up. Peaks are short and rarely coincide, so the whole sum
    /// idles the host; any one step can still reach its reservation. The host
    /// reserve stays outside this share.
    pub fn held(self, percent: u32, least: u32) -> u64 {
        let share = |bytes: u64, percent: u32| {
            (u128::from(bytes) * u128::from(percent)).div_ceil(100) as u64
        };
        share(self.total, percent).max(share(self.largest, least))
    }
}

/// Return the CMake limit exported to native build scripts.
pub(super) fn bound_jobs(max: usize, env: &mut Vec<(String, String)>) -> usize {
    // The processor grant sets Cargo and the test runner. A narrower
    // CMake limit for native build scripts is reported separately.
    env.retain(|(key, _)| !matches!(key.as_str(), "CARGO_BUILD_JOBS" | "RUST_TEST_THREADS"));
    env.push(("CARGO_BUILD_JOBS".into(), max.to_string()));
    env.push(("RUST_TEST_THREADS".into(), max.to_string()));
    let name = "CMAKE_BUILD_PARALLEL_LEVEL";
    let jobs = env
        .iter()
        .rev()
        .find(|(k, _)| k == name)
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(max)
        .min(max);
    env.retain(|(k, _)| k != name);
    env.push((name.into(), jobs.to_string()));
    jobs
}

/// Service lanes have already resolved the recipe against the host.
pub(super) fn unpooled(step: &Step, env: &mut Vec<(String, String)>) -> Option<usize> {
    if let Some(jobs) = step.jobs.or(step.min_jobs) {
        let cmake = bound_jobs(jobs as usize, env);
        return (cmake < jobs as usize).then_some(cmake);
    } else if let Some(mib) = step.job_budget_mib
        && !env.iter().any(|(k, _)| k == "CMAKE_BUILD_PARALLEL_LEVEL")
    {
        // A standalone remote command may only have a native build budget.
        let jobs = (u64::from(mib) << 20) / step.job_bytes();
        env.push(("CMAKE_BUILD_PARALLEL_LEVEL".into(), jobs.to_string()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::compiler_recipe;

    #[test]
    fn live_capacity_counts_rss_once_and_leaves_headroom() {
        const G: u64 = 1 << 30;
        let mut free = Capacity::linux(24 * G, "MemAvailable:   117440512 kB").unwrap();
        let mut pool = 160 * G;
        // MemAvailable already excludes the resident bytes.
        free.deduct(&mut pool, Hold::new(27 * G, 0, Some(21 * G), Some(21 * G)));
        assert_eq!((pool, free.bytes), (139 * G, 88 * G));
        // Without a reading both pay the whole grant.
        free.deduct(&mut pool, Hold::new(4 * G, 0, None, None));
        assert_eq!((pool, free.bytes), (135 * G, 84 * G));
        assert_eq!(
            Capacity::linux(4096, "MemAvailable: 1 kB").unwrap().bytes,
            0
        );
        assert!(Capacity::linux(0, "MemFree: 99 kB").is_err());
    }

    #[test]
    fn a_step_holds_its_residency_and_expects_the_rest_of_its_reservation() {
        let parts = |reserved, reached, before, after| {
            let h = Hold::new(reserved, reached, before, after);
            (h.charged, h.resident, h.growth, h.regrowth, h.unsampled)
        };
        // Not started, or no slice: the whole reservation.
        assert_eq!(parts(12, 0, None, None), (12, None, 0, 0, 12));
        // Rising: MemAvailable counted only the smaller read, and pays the rest.
        assert_eq!(parts(12, 3, Some(4), Some(5)), (5, Some(5), 7, 7, 1));
        // It reached 11 of its 12 and fell back to 3: the pool expects 1 more,
        // MemAvailable still regrowth to the grant.
        assert_eq!(parts(12, 11, Some(3), Some(3)), (3, Some(3), 1, 9, 0));
        // Above its reservation: what it holds, and no growth.
        assert_eq!(parts(12, 13, Some(14), Some(14)), (14, Some(14), 0, 0, 0));
        // A read that moved across the sample: MemAvailable pays the difference.
        assert_eq!(parts(12, 12, Some(2), Some(5)), (5, Some(5), 0, 7, 3));
        // A failed read after a good one: no RSS credit and no peak discount,
        // and at least the most it was seen to hold, the good half included.
        assert_eq!(parts(12, 11, Some(3), None), (12, None, 0, 0, 12));
        assert_eq!(parts(12, 11, None, Some(3)), (12, None, 0, 0, 12));
        assert_eq!(parts(12, 14, None, None), (14, None, 0, 0, 14));
        assert_eq!(parts(12, 11, Some(16), None), (16, None, 0, 0, 16));
        assert_eq!(parts(12, 11, None, Some(16)), (16, None, 0, 0, 16));
        assert_eq!(Hold::new(12, 11, None, Some(16)).seen, 16);
    }

    #[test]
    fn running_steps_hold_back_a_share_of_their_growth_and_at_least_the_largest() {
        let held = |steps: &[u64], percent| {
            let mut growth = Growth::default();
            steps.iter().for_each(|&bytes| growth.add(bytes));
            growth.held(percent, 100)
        };
        for (percent, bytes) in [(0, 20), (25, 25), (50, 50), (100, 100)] {
            assert_eq!(held(&[20; 5], percent), bytes, "{percent}");
        }
        // One step can always reach its reservation.
        assert_eq!(held(&[60], 0), 60);
        assert_eq!(held(&[60, 10, 10], 25), 60);
        assert_eq!(held(&[], 100), 0);
        // Rounded up: a quarter of 9 is 3. The largest sum does not overflow.
        assert_eq!(held(&[1; 9], 25), 3);
        assert_eq!(held(&[u64::MAX, u64::MAX], 100), u64::MAX);
        // The floor is a figure too: half of the largest, and none.
        let mut growth = Growth::default();
        [60, 11].iter().for_each(|&bytes| growth.add(bytes));
        assert_eq!((growth.held(0, 50), growth.held(0, 0)), (30, 0));
        assert_eq!(growth.held(100, 0), 71);
    }

    #[test]
    fn remote_cargo_defaults_survive_and_sdk_scripts_receive_a_budget() {
        let recipe = compiler_recipe();
        for name in ["test", "clippy", "sdk-plain", "sdk-sanitize"] {
            let step = recipe.steps.iter().find(|s| s.name == name).unwrap();
            let mut env = Vec::new();
            unpooled(step, &mut env);
            assert!(
                !env.iter()
                    .any(|(k, _)| k == "CARGO_BUILD_JOBS" || k == "RUST_TEST_THREADS")
            );
            if name.starts_with("sdk-") {
                assert!(
                    env.iter().any(|(k, v)| k == "CMAKE_BUILD_PARALLEL_LEVEL"
                        && v.parse::<usize>().unwrap() > 1)
                );
            }
        }
    }
}
