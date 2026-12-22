//! CPU capacity for a native macOS pool. Darwin's four host tick counts
//! are cumulative across all processors and wrap independently.
use super::capacity::CpuWindow;
use hgl_ai_config::figures::Figures;
use std::io;
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Duration;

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
/// a reading, so tiny deltas never replace a useful idle fraction. The last
/// value says whether the count came from a tick delta yet.
pub(super) fn free(
    cores: usize,
    now: Duration,
    figures: Figures,
) -> io::Result<(usize, Option<Duration>, bool)> {
    static LAST: LazyLock<Mutex<CpuWindow<[u32; 4]>>> = LazyLock::new(Default::default);
    let mut last = LAST.lock().unwrap();
    last.figures = figures;
    let n = last.observe(cores, now, ticks()?, |before, current| {
        idle(cores, before, current)
    });
    Ok((n, last.since, last.measured()))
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
