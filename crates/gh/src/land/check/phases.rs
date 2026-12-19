//! Time spent by phase in one Land check (hgl-ai#2275). The bridge's Land ask guard
//! runs inside a bounded exchange, so its log names where a slow validation went,
//! including a validation the bound cancelled.

use std::future::Future;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::time::Instant;

/// Calls and summed time per phase, in first-seen order. Concurrent peers add their
/// phases together, so a sum may exceed the wall time of the scan. A phase counts
/// when it ends or is cancelled. Labelled phases dropped before [`Phases::finish`]
/// log what they have as a stopped validation.
pub(crate) struct Phases {
    entries: Mutex<Vec<(&'static str, u32, Duration)>>,
    label: Option<String>,
    started: Instant,
    finished: AtomicBool,
}

impl Default for Phases {
    fn default() -> Phases {
        Phases::new(None)
    }
}

/// Adds its phase when dropped, whether the work ended or was cancelled.
struct Timer<'a> {
    phases: &'a Phases,
    phase: &'static str,
    start: Instant,
}

impl Drop for Timer<'_> {
    fn drop(&mut self) {
        self.phases.add(self.phase, self.start.elapsed());
    }
}

impl Phases {
    fn new(label: Option<String>) -> Phases {
        Phases {
            entries: Mutex::default(),
            label,
            started: Instant::now(),
            finished: AtomicBool::new(false),
        }
    }

    pub(crate) fn labelled(label: String) -> Phases {
        Phases::new(Some(label))
    }

    pub(crate) async fn time<T>(&self, phase: &'static str, work: impl Future<Output = T>) -> T {
        let _timer = Timer {
            phases: self,
            phase,
            start: Instant::now(),
        };
        work.await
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

    /// Calls and summed time of one phase so far.
    pub(crate) fn calls(&self, phase: &str) -> (usize, Duration) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(name, ..)| *name == phase)
            .map_or((0, Duration::ZERO), |&(_, calls, total)| {
                (calls as usize, total)
            })
    }

    /// The caller logged the complete summary.
    pub(crate) fn finish(&self) {
        self.finished.store(true, Ordering::Relaxed);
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

    fn stopped(&self) -> Option<String> {
        let label = self.label.as_ref()?;
        (!self.finished.load(Ordering::Relaxed)).then(|| {
            format!(
                "{label} stopped after {:.2}s: {}",
                self.started.elapsed().as_secs_f64(),
                self.summary()
            )
        })
    }
}

impl Drop for Phases {
    fn drop(&mut self) {
        if let Some(line) = self.stopped() {
            tracing::warn!(target: "hgl_ai_gh::land", "{line}");
        }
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
        assert_eq!(phases.stopped(), None, "an unlabelled summary never logs");
    }

    /// A validation cancelled by its bound still reports the phase it was in.
    #[tokio::test(start_paused = true)]
    async fn a_cancelled_phase_counts_and_an_unfinished_check_reports_it() {
        let phases = Phases::labelled("land check demo#7".into());
        phases
            .time("fetch", tokio::time::advance(Duration::from_secs(2)))
            .await;
        let release = tokio::sync::Notify::new();
        let mut stuck = Box::pin(phases.time("peer facts", release.notified()));
        assert!(futures::poll!(&mut stuck).is_pending());
        tokio::time::advance(Duration::from_secs(118)).await;
        drop(stuck);
        assert_eq!(
            phases.stopped().unwrap(),
            "land check demo#7 stopped after 120.00s: fetch 2.00s; peer facts 118.00s"
        );
        phases.finish();
        assert_eq!(phases.stopped(), None);
    }
}
