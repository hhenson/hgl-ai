//! Dispatch uses changes in host CPU counters and a fresh MemAvailable.
use crate::recipe::Step;
use std::io;
use std::time::Duration;

/// Ignore tiny tick deltas when several builds dispatch together.
const BURST: Duration = Duration::from_millis(250);

#[derive(Default)]
struct TickDelta<T> {
    baseline: Option<(Duration, T)>,
    idle: Option<(usize, Duration)>,
}

impl<T: Copy> TickDelta<T> {
    fn observe(
        &mut self,
        now: Duration,
        ticks: T,
        minimum: Duration,
        idle: impl Fn(T, T) -> Option<usize>,
    ) {
        if let Some((since, before)) = self.baseline {
            if now.saturating_sub(since) < minimum {
                return;
            }
            self.idle = idle(before, ticks).map(|n| (n, since));
        }
        self.baseline = Some((now, ticks));
    }
}

#[derive(Default)]
pub(super) struct CpuWindow<T = (u64, u64)> {
    average: TickDelta<T>,
    recent: TickDelta<T>,
    pub since: Option<Duration>,
}

impl<T: Copy> CpuWindow<T> {
    /// A step can spend most of the interval in setup before using its
    /// grant. Cap the average by the latest delta and keep the full grant
    /// until that delta starts after launch. Dispatch bursts reuse both
    /// the reading and its actual start, including across handover (#2147).
    pub fn observe(
        &mut self,
        cores: usize,
        now: Duration,
        ticks: T,
        minimum: Duration,
        idle: impl Fn(T, T) -> Option<usize>,
    ) -> usize {
        self.average.observe(now, ticks, minimum, &idle);
        // Missing the ledger wake can leave only a long average, even if
        // that average starts at launch. Require a recent observation
        // before releasing any grants. Allow one burst of coalesced reads.
        self.recent.observe(now, ticks, BURST, idle);
        self.since = self
            .recent
            .idle
            .map(|(_, since)| since)
            .filter(|&since| now.saturating_sub(since) <= super::schedule::LEDGER_POLL + BURST);
        let average = self.average.idle.map_or(cores, |(n, _)| n);
        self.recent.idle.map_or(average, |(n, _)| n.min(average))
    }

    /// Whether the last reading came from a tick delta, not the whole-host
    /// assumption before the first valid one (hgl-ai#2904).
    pub fn measured(&self) -> bool {
        self.average.idle.is_some() || self.recent.idle.is_some()
    }
}

impl CpuWindow {
    /// Ignore guest counters already included in user/nice.
    pub fn update(&mut self, cores: usize, now: Duration, stat: &str) -> io::Result<usize> {
        let values = stat
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("cpu "))
            .ok_or_else(|| io::Error::other("missing host cpu counters"))?
            .split_whitespace()
            .take(8)
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()
            .map_err(io::Error::other)?;
        let idle = *values
            .get(3)
            .ok_or_else(|| io::Error::other("missing cpu idle ticks"))?;
        let total = values.into_iter().sum::<u64>();
        Ok(self.observe(
            cores,
            now,
            (total, idle),
            Duration::from_secs(2),
            |(before, prev_idle), (total, idle)| {
                let elapsed = total.checked_sub(before)?;
                let free = idle.checked_sub(prev_idle)?;
                (elapsed > 0 && free <= elapsed)
                    .then(|| (u128::from(free) * cores as u128 / u128::from(elapsed)) as usize)
            },
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Capacity {
    pub bytes: u64,
    pub cores: usize,
    /// `cores` came from a valid idle-tick delta, not a fixed share or the
    /// whole host before the first delta (hgl-ai#2904).
    pub idle_measured: bool,
    /// Only grants launched by this tick are covered by the recent delta.
    pub since: Option<Duration>,
}

impl Capacity {
    pub fn linux(cores: usize, reserve: u64, meminfo: &str) -> io::Result<Self> {
        let available = meminfo
            .lines()
            .find_map(|line| line.strip_prefix("MemAvailable:"))
            .and_then(|s| s.trim().strip_suffix(" kB"))
            .and_then(|s| s.trim().parse::<u64>().ok())
            .and_then(|kb| kb.checked_mul(1024))
            .ok_or_else(|| io::Error::other("missing or invalid MemAvailable"))?;
        Ok(Self {
            bytes: available.saturating_sub(reserve),
            cores,
            idle_measured: true,
            since: None,
        })
    }

    /// The pool pays each step's charge. MemAvailable already excludes its
    /// residency, so it pays only a share of the growth still expected.
    pub fn deduct(&mut self, pool: &mut u64, hold: Hold, jobs: usize) {
        *pool = pool.saturating_sub(hold.charged);
        self.bytes = self.bytes.saturating_sub(hold.growth);
        self.cores = self.cores.saturating_sub(jobs);
    }

    pub fn jobs(self, step: &Step, starting: usize) -> usize {
        let cores = (self.cores / starting).max(2);
        if step.memory_per_job_mib.is_none() {
            return cores;
        }
        let budget = step
            .job_budget_mib
            .map_or(step.memcap_bytes(), |mib| u64::from(mib) << 20);
        cores
            .min((self.bytes.min(budget) / step.job_bytes()) as usize)
            .max(1)
    }
}

/// What a running step holds (hgl-ai#2904).
///
/// The pool charges its resident bytes plus the growth still expected: how far
/// its reservation exceeds the most it has held so far, not its whole
/// reservation for the whole run. MemAvailable, the safety limit, pays
/// `step_growth_percent` of the regrowth up to the whole grant, since a step
/// past one peak can reach another while a competing grant runs. Without both
/// reads around the MemAvailable sample (no slice yet, a relaunch, or a failed
/// read) a step gets no RSS credit: both pay the larger of its grant and the
/// most it has held.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Hold {
    /// Charged against the pool.
    pub charged: u64,
    /// Resident now: the larger of the reads either side of MemAvailable,
    /// `None` without both.
    pub resident: Option<u64>,
    /// Charged against MemAvailable, which counted only the smaller read: the
    /// configured share of the remaining growth.
    pub growth: u64,
    /// The larger read that succeeded, 0 without one: the most it is known to
    /// hold, kept as its peak even when the other read failed.
    pub seen: u64,
}

impl Hold {
    /// `percent` is `step_growth_percent`.
    pub fn new(
        reserved: u64,
        reached: u64,
        before: Option<u64>,
        after: Option<u64>,
        percent: u32,
    ) -> Self {
        let seen = before.max(after).unwrap_or(0);
        let Some((before, after)) = before.zip(after) else {
            let whole = reserved.max(reached).max(seen);
            return Self {
                charged: whole,
                resident: None,
                growth: whole,
                seen,
            };
        };
        let resident = before.max(after);
        let remaining = reserved.max(resident) - before.min(after);
        // Peaks are short and rarely coincide, so holding every step's whole
        // growth idles the host: on 22 December 2026 running steps were charged
        // 80 GB while they held 5 to 7 GB (hgl-ai#3039). The host reserve
        // stays outside this share.
        let growth = (u128::from(remaining) * u128::from(percent)).div_ceil(100) as u64;
        Self {
            charged: resident.saturating_add(reserved.saturating_sub(reached.max(resident))),
            resident: Some(resident),
            growth,
            seen,
        }
    }
}

/// Return the CMake limit exported to native build scripts.
pub(super) fn bound_jobs(max: usize, env: &mut Vec<(String, String)>) -> usize {
    let mut bound = |name: &str| {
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
    };
    bound("CARGO_BUILD_JOBS");
    bound("RUST_TEST_THREADS");
    bound("CMAKE_BUILD_PARALLEL_LEVEL")
}

/// Remote executors keep their defaults. Only the CMake invocations which
/// consume a concrete job budget need a fallback on those lanes.
pub(super) fn unpooled(step: &Step, local: bool, env: &mut Vec<(String, String)>) {
    let Some(mib) = step.job_budget_mib else {
        return;
    };
    let jobs = ((u64::from(mib) << 20) / step.job_bytes()) as usize;
    if local {
        bound_jobs(
            jobs.min(std::thread::available_parallelism().map_or(1, usize::from)),
            env,
        );
    } else if !env.iter().any(|(k, _)| k == "CMAKE_BUILD_PARALLEL_LEVEL") {
        env.push(("CMAKE_BUILD_PARALLEL_LEVEL".into(), jobs.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::compiler_recipe;

    #[test]
    fn cpu_uses_tick_deltas_over_an_interval() {
        let mut cpu = CpuWindow::default();
        let read = |cpu: &mut CpuWindow, sec, line| {
            cpu.update(128, Duration::from_secs(sec), line).unwrap()
        };
        assert_eq!(read(&mut cpu, 0, "cpu  20 0 0 80"), 128);
        assert_eq!(read(&mut cpu, 1, "cpu  120 0 0 80"), 0);
        assert_eq!(read(&mut cpu, 3, "cpu  170 0 0 130 0 0 0 0 200"), 32);
        assert_eq!(cpu.since, None);
        assert_eq!(read(&mut cpu, 4, "cpu  170 0 0 230"), 32);
        assert_eq!(cpu.since, Some(Duration::from_secs(3)));
    }

    #[test]
    fn bursts_keep_the_recent_delta_and_its_launch_cutoff() {
        let mut cpu = CpuWindow::default();
        let mut read = |ms, line| {
            let idle = cpu.update(32, Duration::from_millis(ms), line).unwrap();
            (idle, cpu.since)
        };
        assert_eq!(read(0, "cpu 0 0 0 0"), (32, None));
        assert_eq!(read(2000, "cpu 0 0 0 64"), (32, None));
        let busy = (0, Some(Duration::from_secs(2)));
        assert_eq!(read(3000, "cpu 32 0 0 64"), busy);
        assert_eq!(read(3100, "cpu 32 0 0 67"), busy);
        assert_eq!(
            read(4000, "cpu 32 0 0 96"),
            (16, Some(Duration::from_secs(3)))
        );
    }

    #[test]
    fn idle_cores_are_unmeasured_until_the_first_tick_delta() {
        let mut cpu = CpuWindow::default();
        let mut read = |ms, line| {
            let n = cpu.update(128, Duration::from_millis(ms), line).unwrap();
            (n, cpu.measured())
        };
        assert_eq!(read(0, "cpu 0 0 0 0"), (128, false));
        assert_eq!(read(100, "cpu 12800 0 0 0"), (128, false));
        assert_eq!(read(251, "cpu 32128 0 0 0"), (0, true));
    }

    #[test]
    fn live_capacity_counts_rss_once_and_leaves_headroom() {
        let mut free = Capacity::linux(112, 24 << 30, "MemAvailable:   117440512 kB").unwrap();
        let mut pool = 160 << 30;
        let rising = Hold::new(27 << 30, 0, Some(21 << 30), Some(21 << 30), 50);
        free.deduct(&mut pool, rising, 20);
        assert_eq!((pool, free.bytes, free.cores), (133 << 30, 85 << 30, 92));
        let small = Hold::new(2 << 30, 0, Some(4 << 30), Some(4 << 30), 50);
        free.deduct(&mut pool, small, 8);
        assert_eq!((pool, free.bytes), (129 << 30, 85 << 30));
        assert_eq!(
            Capacity::linux(8, 4096, "MemAvailable: 1 kB")
                .unwrap()
                .bytes,
            0
        );
        assert!(Capacity::linux(8, 0, "MemFree: 99 kB").is_err());
    }

    #[test]
    fn a_step_past_its_peak_holds_its_residency_and_the_growth_still_expected() {
        const G: u64 = 1 << 30;
        let read = |before: u64, after: u64| (Some(before * G), Some(after * G));
        let hold = |reserved: u64, reached: u64, (before, after): (Option<u64>, Option<u64>)| {
            Hold::new(reserved * G, reached * G, before, after, 100)
        };
        let parts = |h: Hold| (h.charged / G, h.resident.map(|r| r / G), h.growth / G);
        // At 100 percent MemAvailable pays all the growth.
        // Not started, or no slice: the whole reservation, in both pools.
        assert_eq!(parts(hold(12, 0, (None, None))), (12, None, 12));
        // Rising: still the reservation; MemAvailable already holds the residency.
        assert_eq!(parts(hold(12, 3, read(4, 5))), (12, Some(5), 8));
        // It reached 11 of its 12 and fell back to 3: the pool charges 3 held
        // plus 1 to come; MemAvailable still covers regrowth to the grant.
        assert_eq!(parts(hold(12, 11, read(3, 3))), (4, Some(3), 9));
        // Above its reservation: what it holds, and no growth.
        assert_eq!(parts(hold(12, 13, read(14, 14))), (14, Some(14), 0));
        // A read that moved across the sample: MemAvailable pays the difference.
        assert_eq!(parts(hold(12, 12, read(2, 5))), (5, Some(5), 10));
        // A failed read after a good one: no RSS credit and no peak discount,
        // and at least the most it was seen to hold, the good half included.
        assert_eq!(parts(hold(12, 11, (Some(3 * G), None))), (12, None, 12));
        assert_eq!(parts(hold(12, 11, (None, Some(3 * G)))), (12, None, 12));
        assert_eq!(parts(hold(12, 14, (None, None))), (14, None, 14));
        assert_eq!(parts(hold(12, 11, (Some(16 * G), None))), (16, None, 16));
        assert_eq!(parts(hold(12, 11, (None, Some(16 * G)))), (16, None, 16));
        assert_eq!(hold(12, 11, (None, Some(16 * G))).seen, 16 * G);
    }

    #[test]
    fn memavailable_pays_the_configured_share_of_the_growth_rounded_up() {
        let hold = |percent, before, after| Hold::new(60, 55, before, after, percent);
        for (percent, growth) in [(0, 0), (1, 1), (50, 25), (51, 26), (100, 50)] {
            let h = hold(percent, Some(10), Some(10));
            // The pool charge does not depend on the share.
            assert_eq!((h.growth, h.charged), (growth, 15), "{percent}");
            // The smaller read bounds what MemAvailable already counted.
            assert_eq!(hold(percent, Some(10), Some(20)).growth, growth);
            // Without both reads the whole grant counts against both.
            for (before, after) in [(None, None), (Some(10), None), (None, Some(10))] {
                let h = hold(percent, before, after);
                assert_eq!((h.growth, h.charged), (60, 60), "{percent}");
            }
        }
        // Rounded up: half of 9 is 5. The largest reservation does not overflow.
        assert_eq!(Hold::new(10, 0, Some(1), Some(1), 50).growth, 5);
        let most = Hold::new(u64::MAX, 0, Some(0), Some(0), 100);
        assert_eq!(most.growth, u64::MAX);
    }

    #[test]
    fn remote_cargo_defaults_survive_and_sdk_scripts_receive_a_budget() {
        let recipe = compiler_recipe();
        for name in ["test", "clippy", "sdk-plain", "sdk-sanitize"] {
            let step = recipe.steps.iter().find(|s| s.name == name).unwrap();
            let mut env = Vec::new();
            unpooled(step, false, &mut env);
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
