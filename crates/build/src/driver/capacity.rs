//! Dispatch uses changes in host CPU counters and a fresh MemAvailable.
use crate::recipe::Step;
use std::io;
use std::time::Duration;

/// Both endpoints belong to the tick delta, even when several dispatches
/// reuse it. Time since the last reading is not part of the observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CpuInterval {
    pub start: Duration,
    pub end: Duration,
}

impl CpuInterval {
    /// Idle cores are an interval average. Subtract the grant only for
    /// the fraction before launch, rounding the reservation up (#2147).
    pub fn unmeasured(self, jobs: usize, launch: Duration) -> usize {
        if launch >= self.end {
            return jobs;
        }
        if launch <= self.start {
            return 0;
        }
        let missing = (launch - self.start).as_nanos();
        let span = (self.end - self.start).as_nanos();
        (jobs as u128 * missing).div_ceil(span) as usize
    }
}

#[derive(Default)]
pub(super) struct CpuWindow {
    sample: Option<(Duration, u64, u64)>,
    idle: Option<usize>,
    pub interval: Option<CpuInterval>,
}

impl CpuWindow {
    /// Ignore sub-second bursts and the guest counters already included in user/nice.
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
        if let Some((since, before, prev_idle)) = self.sample {
            if now.saturating_sub(since) < Duration::from_secs(2) {
                return Ok(self.idle.unwrap_or(cores));
            }
            if total > before {
                let fraction = u128::from(idle.saturating_sub(prev_idle)) * cores as u128
                    / u128::from(total - before);
                self.idle = Some((fraction as usize).min(cores));
                self.interval = Some(CpuInterval {
                    start: since,
                    end: now,
                });
            }
        }
        self.sample = Some((now, total, idle));
        Ok(self.idle.unwrap_or(cores))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Capacity {
    pub bytes: u64,
    pub cores: usize,
    pub cpu_interval: Option<CpuInterval>,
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
            cpu_interval: None,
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
        assert_eq!(read(&mut cpu, 1, "cpu  120 0 0 80"), 128);
        assert_eq!(read(&mut cpu, 3, "cpu  170 0 0 130 0 0 0 0 200"), 32);
        let interval = CpuInterval {
            start: Duration::ZERO,
            end: Duration::from_secs(3),
        };
        assert_eq!(cpu.interval, Some(interval));
        assert_eq!(read(&mut cpu, 4, "cpu  170 0 0 230"), 32);
        assert_eq!(cpu.interval, Some(interval));
    }

    #[test]
    fn charge_only_the_unmeasured_fraction_of_a_grant() {
        let interval = CpuInterval {
            start: Duration::from_secs(10),
            end: Duration::from_secs(14),
        };
        let charge = |sec| interval.unmeasured(10, Duration::from_secs(sec));
        assert_eq!(charge(9), 0);
        assert_eq!(charge(10), 0);
        assert_eq!(charge(11), 3);
        assert_eq!(charge(12), 5);
        assert_eq!(charge(14), 10);
        assert_eq!(charge(15), 10);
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
