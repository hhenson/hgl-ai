//! Dispatch uses changes in host CPU counters and a fresh MemAvailable.
use super::figures::Times;
use crate::recipe::Step;
use std::io;
use std::time::Duration;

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
    pub times: Times,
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
        idle: impl Fn(T, T) -> Option<usize>,
    ) -> usize {
        let Times {
            average,
            recent,
            poll,
        } = self.times;
        self.average.observe(now, ticks, average, &idle);
        // Missing the ledger wake can leave only a long average, even if
        // that average starts at launch. Require a recent observation
        // before releasing any grants. Allow one burst of coalesced reads:
        // tiny tick deltas are ignored when several builds dispatch together.
        // A reading lasts until the next one (hgl-ai#3319): where a burst is longer than
        // the poll, that is the first poll after it.
        let spans = if recent > poll { recent + poll } else { poll };
        self.recent.observe(now, ticks, recent, idle);
        self.since = self
            .recent
            .idle
            .map(|(_, since)| since)
            .filter(|&since| now.saturating_sub(since) <= spans + recent);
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
            |(before, prev_idle), (total, idle)| {
                let elapsed = total.checked_sub(before)?;
                let free = idle.checked_sub(prev_idle)?;
                (elapsed > 0 && free <= elapsed)
                    .then(|| (u128::from(free) * cores as u128 / u128::from(elapsed)) as usize)
            },
        ))
    }
}

/// What sizes a step's grant besides the host's capacity. A waiting step keeps it, and
/// publishes it to the lane's other builder process, so that its request can be worked
/// out again at any later capacity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Sizing {
    /// `None` without a job estimate.
    pub job_bytes: Option<u64>,
    /// The bytes its jobs may use together.
    pub budget: u64,
    pub min_jobs: Option<u32>,
    /// The groups starting together, which share the idle cores.
    pub starting: usize,
}

impl Sizing {
    pub fn new(step: &Step, starting: usize) -> Self {
        Self {
            job_bytes: step.memory_per_job_mib.map(|_| step.job_bytes()),
            budget: step
                .job_budget_mib
                .map_or(step.memcap_bytes(), |mib| u64::from(mib) << 20),
            min_jobs: step.min_jobs,
            starting,
        }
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

    /// The pool pays what a step holds, MemAvailable the part its sample may
    /// have missed. [`Growth`] is paid once for all steps.
    pub fn deduct(&mut self, pool: &mut u64, hold: Hold, jobs: usize) {
        *pool = pool.saturating_sub(hold.charged);
        self.bytes = self.bytes.saturating_sub(hold.unsampled);
        self.cores = self.cores.saturating_sub(jobs);
    }

    /// The idle cores at dispatch, shared by the groups `starting` together.
    /// The grant is fixed for the step's life, so `min_jobs` keeps a long step
    /// from holding the busy moment's share after its siblings end
    /// (hgl-ai#3076), and `least` does so for a step without it. Memory still
    /// bounds it.
    pub fn jobs(self, step: &Step, starting: usize, least: usize) -> usize {
        self.sized(&Sizing::new(step, starting), least)
    }

    /// As [`Self::jobs`], for a step known by its sizing.
    pub fn sized(self, step: &Sizing, least: usize) -> usize {
        let floor = step.min_jobs.map_or(least, |n| n as usize).max(1);
        let cores = (self.cores / step.starting.max(1)).max(floor);
        let Some(job_bytes) = step.job_bytes else {
            return cores;
        };
        cores
            .min((self.bytes.min(step.budget) / job_bytes.max(1)) as usize)
            .max(1)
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

    /// With the average of a Linux host, on each platform.
    fn two_seconds() -> CpuWindow {
        CpuWindow {
            times: Times {
                average: Duration::from_secs(2),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn cpu_uses_tick_deltas_over_an_interval() {
        let mut cpu = two_seconds();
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
        let mut cpu = two_seconds();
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

    /// hgl-ai#3319: otherwise the running steps count as not yet started at most checks.
    #[test]
    fn a_reading_lasts_until_the_next_one_whatever_the_poll_and_the_burst() {
        for (poll, burst) in [
            (100, 1000),
            (100, 250),
            (300, 1000),
            (1000, 1000),
            (1000, 250),
        ] {
            let ms = Duration::from_millis;
            let mut cpu = CpuWindow {
                times: Times {
                    average: ms(2000),
                    recent: ms(burst),
                    poll: ms(poll),
                },
                ..Default::default()
            };
            let mut first = None;
            for now in (0..=20 * burst).step_by(poll as usize) {
                let stat = format!("cpu {now} 0 0 {now}");
                cpu.update(32, ms(now), &stat).unwrap();
                if cpu.since.is_some() {
                    first.get_or_insert(now);
                }
                assert_eq!(
                    cpu.since.is_some(),
                    first.is_some(),
                    "{poll} {burst}: {now}"
                );
            }
            assert!(first.is_some_and(|at| at < burst + poll), "{poll} {burst}");
        }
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
        const G: u64 = 1 << 30;
        let mut free = Capacity::linux(112, 24 * G, "MemAvailable:   117440512 kB").unwrap();
        let mut pool = 160 * G;
        // MemAvailable already excludes the resident bytes.
        free.deduct(
            &mut pool,
            Hold::new(27 * G, 0, Some(21 * G), Some(21 * G)),
            20,
        );
        assert_eq!((pool, free.bytes, free.cores), (139 * G, 88 * G, 92));
        // Without a reading both pay the whole grant.
        free.deduct(&mut pool, Hold::new(4 * G, 0, None, None), 8);
        assert_eq!((pool, free.bytes, free.cores), (135 * G, 84 * G, 84));
        assert_eq!(
            Capacity::linux(8, 4096, "MemAvailable: 1 kB")
                .unwrap()
                .bytes,
            0
        );
        assert!(Capacity::linux(8, 0, "MemFree: 99 kB").is_err());
    }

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
                idle_measured: true,
                bytes: gib << 30,
                cores,
                since: None,
            };
            free.jobs(step, starting, 2)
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
