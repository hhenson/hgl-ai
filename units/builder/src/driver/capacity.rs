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
            since: None,
        })
    }

    /// The pool pays each step's charge. MemAvailable already excludes its
    /// residency, so it pays only the growth still possible.
    pub fn deduct(&mut self, pool: &mut u64, hold: Hold, jobs: usize) {
        *pool = pool.saturating_sub(hold.charged);
        self.bytes = self.bytes.saturating_sub(hold.growth);
        self.cores = self.cores.saturating_sub(jobs);
    }

    /// The idle cores at dispatch, shared by the groups `starting` together.
    /// The grant is fixed for the step's life, so `min_jobs` keeps a long step
    /// from holding the busy moment's share after its siblings end
    /// (hgl-ai#3076). Memory still bounds it.
    pub fn jobs(self, step: &Step, starting: usize) -> usize {
        let floor = step.min_jobs.map_or(2, |n| n as usize);
        let cores = (self.cores / starting).max(floor);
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

/// What a running step holds (hgl-ai#2904, carried from v2 by hgl-ai#3008).
///
/// The pool charges its resident bytes plus the growth still expected: how far
/// its reservation exceeds the most it has held so far, not its whole
/// reservation for the whole run. MemAvailable, the safety limit, pays its
/// regrowth up to the whole grant, since a step past one peak can reach another
/// while a competing grant runs. Without both reads around the MemAvailable
/// sample (not launched yet, a relaunch, or a failed read) a step gets no RSS
/// credit: both pay the larger of its grant and the most it has held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Hold {
    /// Charged against the pool.
    pub charged: u64,
    /// Charged against MemAvailable, which counted only the smaller read.
    pub growth: u64,
    /// The larger read that succeeded, 0 without one: kept as its peak even
    /// when the other read failed.
    pub seen: u64,
}

impl Hold {
    pub fn new(reserved: u64, reached: u64, before: Option<u64>, after: Option<u64>) -> Self {
        let seen = before.max(after).unwrap_or(0);
        let Some((before, after)) = before.zip(after) else {
            let whole = reserved.max(reached).max(seen);
            return Self {
                charged: whole,
                growth: whole,
                seen,
            };
        };
        let expected = reserved.saturating_sub(reached.max(seen));
        Self {
            charged: seen.saturating_add(expected),
            growth: reserved.max(seen) - before.min(after),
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
    fn live_capacity_counts_rss_once_and_leaves_headroom() {
        let mut free = Capacity::linux(112, 24 << 30, "MemAvailable:   117440512 kB").unwrap();
        let mut pool = 160 << 30;
        let read = |gib: u64| Some(gib << 30);
        free.deduct(&mut pool, Hold::new(27 << 30, 0, read(21), read(21)), 20);
        assert_eq!((pool, free.bytes, free.cores), (133 << 30, 82 << 30, 92));
        free.deduct(&mut pool, Hold::new(2 << 30, 0, read(4), read(4)), 8);
        assert_eq!((pool, free.bytes), (129 << 30, 82 << 30));
        assert_eq!(
            Capacity::linux(8, 4096, "MemAvailable: 1 kB")
                .unwrap()
                .bytes,
            0
        );
        assert!(Capacity::linux(8, 0, "MemFree: 99 kB").is_err());
    }

    /// hgl-ai#3076: a gate starting eight groups on a busy host gave each two
    /// jobs, and the longest then ran alone with two.
    #[test]
    fn a_step_keeps_its_fewest_jobs_on_a_busy_host_while_memory_allows() {
        let step = |fields: &str| {
            crate::recipe::Recipe::parse(&format!(
                "repo='demo'\n[[step]]\nname='test'\nrun='true'\nmemcap_gb=8\n{fields}"
            ))
            .unwrap()
            .steps
            .remove(0)
        };
        let jobs = |step: &Step, cores, gib: u64, starting| {
            let free = Capacity {
                bytes: gib << 30,
                cores,
                since: None,
            };
            free.jobs(step, starting)
        };
        let plain = step("memory_per_job_mib=512\njob_budget_mib=6144");
        let long = step("memory_per_job_mib=512\njob_budget_mib=6144\nmin_jobs=8");
        for (cores, starting, before, after) in [
            (17, 8, 2, 8),    // the measured mac192 gate
            (0, 1, 2, 8),     // no idle core at all
            (80, 8, 10, 10),  // the idle share is already larger
            (128, 1, 12, 12), // the job budget still bounds it
        ] {
            assert_eq!(jobs(&plain, cores, 64, starting), before, "{cores}");
            assert_eq!(jobs(&long, cores, 64, starting), after, "{cores}");
        }
        // Free memory wins over the setting, down to the one job admission needs.
        for (gib, granted) in [(4, 8), (3, 6), (1, 2), (0, 1)] {
            assert_eq!(jobs(&long, 0, gib, 8), granted, "{gib} GiB");
        }
    }

    #[test]
    fn a_step_past_its_peak_holds_its_residency_and_the_growth_still_expected() {
        let hold = |reserved, reached, before, after| {
            let h = Hold::new(reserved, reached, before, after);
            (h.charged, h.growth)
        };
        // Not launched: the whole reservation, against both.
        assert_eq!(hold(12, 0, None, None), (12, 12));
        // Rising: still the reservation; MemAvailable already holds the residency.
        assert_eq!(hold(12, 3, Some(4), Some(5)), (12, 8));
        // It reached 11 of its 12 and fell back to 3: the pool charges 3 held
        // plus 1 to come; MemAvailable still covers regrowth to the grant.
        assert_eq!(hold(12, 11, Some(3), Some(3)), (4, 9));
        // Above its reservation: what it holds, and no growth.
        assert_eq!(hold(12, 13, Some(14), Some(14)), (14, 0));
        // A read that moved across the sample: MemAvailable pays the difference.
        assert_eq!(hold(12, 12, Some(2), Some(5)), (5, 10));
        // A failed read: no RSS credit and no peak discount, and at least the
        // most it was seen to hold, the good half included.
        assert_eq!(hold(12, 11, Some(3), None), (12, 12));
        assert_eq!(hold(12, 11, None, Some(3)), (12, 12));
        assert_eq!(hold(12, 14, None, None), (14, 14));
        assert_eq!(hold(12, 11, Some(16), None), (16, 16));
        assert_eq!(hold(12, 11, None, Some(16)), (16, 16));
        assert_eq!(Hold::new(12, 11, None, Some(16)).seen, 16);
        // The largest reservation does not overflow.
        assert_eq!(
            hold(u64::MAX, 0, Some(1), Some(1)),
            (u64::MAX, u64::MAX - 1)
        );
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
