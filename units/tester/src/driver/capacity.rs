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
        // tiny tick deltas are ignored when several runs dispatch together.
        // A reading lasts until the next one, as in the builder (hgl-ai#3319): where a
        // burst is longer than the poll, that is the first poll after it.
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

    /// Each step charges its greater of expected peak and resident bytes.
    /// MemAvailable already excludes the latter, so deduct only future growth.
    pub fn deduct(&mut self, pool: &mut u64, expected: u64, before: u64, after: u64, jobs: usize) {
        *pool = pool.saturating_sub(expected.max(before).max(after));
        self.bytes = self
            .bytes
            .saturating_sub(expected.saturating_sub(before.min(after)));
        self.cores = self.cores.saturating_sub(jobs);
    }

    /// The idle cores at dispatch, shared by the groups `starting` together.
    /// The grant is fixed for the step's life, so `min_jobs` keeps a long step
    /// from holding the busy moment's share after its siblings end
    /// (hgl-ai#3076), and `least` does so for a step without it. Memory still
    /// bounds it.
    pub fn jobs(self, step: &Step, starting: usize, least: usize) -> usize {
        let floor = step.min_jobs.map_or(least, |n| n as usize).max(1);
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

    /// Otherwise the running steps count as not yet started at most checks.
    #[test]
    fn a_reading_lasts_until_the_next_one_whatever_the_poll_and_the_burst() {
        let ms = Duration::from_millis;
        for (poll, burst) in [(100, 1000), (100, 250), (300, 1000), (1000, 250)] {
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
                let known = (cpu.since.is_some(), first.is_some());
                assert_eq!(known.0, known.1, "{poll} {burst}: {now}");
            }
            assert!(first.is_some_and(|at| at < burst + poll), "{poll} {burst}");
        }
    }

    #[test]
    fn live_capacity_counts_rss_once_and_leaves_headroom() {
        let mut free = Capacity::linux(112, 24 << 30, "MemAvailable:   117440512 kB").unwrap();
        let mut pool = 160 << 30;
        free.deduct(&mut pool, 27 << 30, 21 << 30, 21 << 30, 20);
        assert_eq!((pool, free.bytes, free.cores), (133 << 30, 82 << 30, 92));
        free.deduct(&mut pool, 2 << 30, 4 << 30, 4 << 30, 8);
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
        let granted = |step: &Step, cores, gib: u64, starting, least| {
            let free = Capacity {
                bytes: gib << 30,
                cores,
                since: None,
            };
            free.jobs(step, starting, least)
        };
        let jobs = |step: &Step, cores, gib, starting| granted(step, cores, gib, starting, 2);
        let plain = step("memory_per_job_mib=512\njob_budget_mib=6144");
        let long = step("memory_per_job_mib=512\njob_budget_mib=6144\nmin_jobs=8");
        for (cores, starting, before, after) in [
            (17, 8, 2, 8),    // a measured Mac gate
            (0, 1, 2, 8),     // no idle core at all
            (80, 8, 10, 10),  // the idle share is already larger
            (128, 1, 12, 12), // the job budget still bounds it
        ] {
            assert_eq!(jobs(&plain, cores, 64, starting), before, "{cores}");
            assert_eq!(jobs(&long, cores, 64, starting), after, "{cores}");
        }
        // The host's setting is the floor of a step that names none.
        for (least, floor) in [(0, 1), (1, 1), (4, 4), (1024, 12)] {
            assert_eq!(granted(&plain, 0, 64, 8, least), floor, "{least}");
            assert_eq!(granted(&long, 0, 64, 8, least), 8, "{least}");
        }
        // Free memory wins over the setting, down to the one job admission needs.
        for (gib, granted) in [(4, 8), (3, 6), (1, 2), (0, 1)] {
            assert_eq!(jobs(&long, 0, gib, 8), granted, "{gib} GiB");
        }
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
