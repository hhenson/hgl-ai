//! Time spent by phase in one Land check (hgl-ai#2275). The bridge's Land ask guard
//! runs inside a bounded exchange, so its log names where a slow validation went.

use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

/// Calls and summed time per phase, in first-seen order. Concurrent peers add their
/// phases together, so a sum may exceed the wall time of the scan.
#[derive(Default)]
pub(crate) struct Phases {
    entries: Mutex<Vec<(&'static str, u32, Duration)>>,
}

impl Phases {
    pub(crate) async fn time<T>(&self, phase: &'static str, work: impl Future<Output = T>) -> T {
        let start = Instant::now();
        let out = work.await;
        self.add(phase, start.elapsed());
        out
    }

    pub(crate) fn add(&self, phase: &'static str, spent: Duration) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        match entries.iter_mut().find(|(name, ..)| *name == phase) {
            Some((_, calls, total)) => {
                *calls += 1;
                *total += spent;
            }
            None => entries.push((phase, 1, spent)),
        }
    }

    /// One line, e.g. `fetch 1.20s; peer facts 3.40s (18)`.
    pub(crate) fn summary(&self) -> String {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(name, calls, total)| match calls {
                1 => format!("{name} {:.2}s", total.as_secs_f64()),
                n => format!("{name} {:.2}s ({n})", total.as_secs_f64()),
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn phases_sum_calls_and_time_in_first_seen_order() {
        let phases = Phases::default();
        phases
            .time("fetch", tokio::time::advance(Duration::from_millis(1200)))
            .await;
        for _ in 0..2 {
            phases
                .time("peer", tokio::time::advance(Duration::from_millis(500)))
                .await;
        }
        phases.add("fetch", Duration::ZERO);
        assert_eq!(phases.summary(), "fetch 1.20s (2); peer 1.00s (2)");
    }
}
