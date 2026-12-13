//! Resources available at dispatch. The Linux kernel's MemAvailable already
//! excludes resident steps, including steps owned by an outgoing builder.
use crate::recipe::Step;
use std::io;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Capacity {
    pub bytes: u64,
    pub cores: usize,
}

impl Capacity {
    pub fn native(cores: usize, reserve: u64) -> io::Result<Self> {
        if cfg!(target_os = "linux") {
            Self::linux(
                cores,
                reserve,
                &std::fs::read_to_string("/proc/meminfo")?,
                &std::fs::read_to_string("/proc/stat")?,
            )
        } else {
            // Session lanes have no MemAvailable or cgroup accounting.
            Ok(Self {
                bytes: u64::MAX,
                cores,
            })
        }
    }

    fn linux(cores: usize, reserve: u64, meminfo: &str, stat: &str) -> io::Result<Self> {
        let available = meminfo
            .lines()
            .find_map(|line| line.strip_prefix("MemAvailable:"))
            .and_then(|s| s.trim().strip_suffix(" kB"))
            .and_then(|s| s.trim().parse::<u64>().ok())
            .and_then(|kb| kb.checked_mul(1024))
            .ok_or_else(|| io::Error::other("missing or invalid MemAvailable"))?;
        // Runnable tasks include the thread doing this read. Always allow
        // one worker to make progress even when every core is busy.
        let running = stat
            .lines()
            .find_map(|line| line.strip_prefix("procs_running "))
            .and_then(|s| s.trim().parse::<usize>().ok())
            .ok_or_else(|| io::Error::other("missing or invalid procs_running"))?;
        Ok(Self {
            bytes: available.saturating_sub(reserve),
            cores: cores.saturating_sub(running.saturating_sub(1)).max(1),
        })
    }

    /// Charge the larger of one startup job and measured RSS to the pool.
    /// Against live memory charge only the portion not already resident.
    pub fn deduct(&mut self, pool: &mut u64, job: u64, rss: u64) {
        *pool = pool.saturating_sub(job.max(rss));
        self.bytes = self.bytes.saturating_sub(job.saturating_sub(rss));
    }

    pub fn bound_jobs(self, step: &Step, env: &mut Vec<(String, String)>) {
        let budget = step
            .job_budget_mib
            .map_or(self.bytes, |mib| self.bytes.min(u64::from(mib) << 20));
        let max = self.cores.min((budget / step.job_bytes()) as usize).max(1);
        for name in [
            "CARGO_BUILD_JOBS",
            "CMAKE_BUILD_PARALLEL_LEVEL",
            "RUST_TEST_THREADS",
        ] {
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
        }
    }
}

/// An unpooled runner must still supply the job count used by recipe scripts.
/// Never use the supervisor's resources as a proxy for an SSH host's.
pub(super) fn unpooled(step: &Step, local: bool, env: &mut Vec<(String, String)>) {
    if step.memory_per_job_mib.is_none() {
        return;
    }
    let cores = if local {
        std::thread::available_parallelism().map_or(1, usize::from)
    } else {
        1
    };
    let capacity = if local {
        Capacity::native(cores, 0).unwrap_or(Capacity { bytes: 0, cores: 1 })
    } else {
        Capacity { bytes: 0, cores: 1 }
    };
    capacity.bound_jobs(step, env);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_capacity_counts_rss_once_and_leaves_headroom() {
        let mut free = Capacity::linux(
            128,
            24 << 30,
            "MemTotal: 200000000 kB\nMemAvailable:   117440512 kB\n",
            "ctxt 0\nprocs_running 17\n",
        )
        .unwrap();
        assert_eq!(
            free,
            Capacity {
                bytes: 88 << 30,
                cores: 112
            }
        );
        let mut pool = 160 << 30;
        free.deduct(&mut pool, 2 << 30, 21 << 30);
        assert_eq!((pool, free.bytes), (139 << 30, 88 << 30));
        free.deduct(&mut pool, 2 << 30, 1 << 30);
        assert_eq!((pool, free.bytes), (137 << 30, 87 << 30));
        assert_eq!(
            Capacity::linux(8, 4096, "MemAvailable: 1 kB", "procs_running 99").unwrap(),
            Capacity { bytes: 0, cores: 1 }
        );
        assert!(Capacity::linux(8, 0, "MemFree: 99 kB", "procs_running 1").is_err());
    }
}
