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

    /// Each step charges its greater of expected peak and resident bytes.
    /// MemAvailable already excludes the latter, so deduct only future growth.
    pub fn deduct(&mut self, pool: &mut u64, expected: u64, before: u64, after: u64) {
        *pool = pool.saturating_sub(expected.max(before).max(after));
        self.bytes = self.bytes.saturating_sub(growth(expected, before, after));
    }
}

/// What a step may still take of what it reserved, by its memory at two passes.
pub(super) fn growth(expected: u64, before: u64, after: u64) -> u64 {
    expected.saturating_sub(before.min(after))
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
        let mut free = Capacity::linux(24 << 30, "MemAvailable:   117440512 kB").unwrap();
        let mut pool = 160 << 30;
        free.deduct(&mut pool, 27 << 30, 21 << 30, 21 << 30);
        assert_eq!((pool, free.bytes), (133 << 30, 82 << 30));
        free.deduct(&mut pool, 2 << 30, 4 << 30, 4 << 30);
        assert_eq!((pool, free.bytes), (129 << 30, 82 << 30));
        assert_eq!(
            Capacity::linux(4096, "MemAvailable: 1 kB").unwrap().bytes,
            0
        );
        assert!(Capacity::linux(0, "MemFree: 99 kB").is_err());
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
