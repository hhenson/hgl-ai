//! CPU capacity for a native macOS pool. Darwin's four host tick counts
//! are cumulative across all processors and wrap independently.
use std::io;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

fn ticks() -> io::Result<[u32; 4]> {
    // Keep a single host send right for the process lifetime.
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    #[allow(deprecated)]
    // SAFETY: mach_host_self takes no arguments.
    let host = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });
    let mut data = [0u32; 4];
    let mut len = libc::HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: HOST_CPU_LOAD_INFO writes four 32-bit counters into data.
    let result = unsafe {
        libc::host_statistics(
            host,
            libc::HOST_CPU_LOAD_INFO,
            data.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if result != 0 || len != 4 {
        return Err(io::Error::other("cannot read host CPU ticks"));
    }
    Ok(data)
}

fn idle(cores: usize, before: [u32; 4], after: [u32; 4]) -> Option<usize> {
    let delta: [u64; 4] = std::array::from_fn(|i| after[i].wrapping_sub(before[i]).into());
    let total = delta.iter().sum::<u64>();
    (total > 0)
        .then(|| (cores as u64 * delta[libc::CPU_STATE_IDLE as usize] / total).max(1) as usize)
}

/// Take the first reading at pool startup. Dispatches in one burst share
/// a reading, so tiny deltas never replace a useful idle fraction.
pub(super) fn free(cores: usize) -> io::Result<usize> {
    static LAST: Mutex<Option<(Instant, [u32; 4], usize)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap();
    let now = Instant::now();
    if let Some((then, _, n)) = *last
        && now.duration_since(then) < Duration::from_secs(1)
    {
        return Ok(n);
    }
    let current = ticks()?;
    let n = last
        .and_then(|(_, old, _)| idle(cores, old, current))
        .unwrap_or(cores);
    *last = Some((now, current, n));
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_cores_use_idle_tick_deltas_with_wrap_and_a_progress_floor() {
        assert_eq!(idle(32, [4, 5, u32::MAX - 5, 6], [8, 6, 4, 7]), Some(20));
        assert_eq!(idle(32, [0; 4], [7, 3, 0, 0]), Some(1));
        assert_eq!(idle(32, [1; 4], [1; 4]), None);
    }
}
