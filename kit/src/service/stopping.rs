//! SIGTERM, by which a service manager asks a service to stop, and how long the running
//! unit of work then has (hgl-ai#4869). [`Running::join`](super::Running::join)
//! listens for SIGTERM while the service runs.
//!
//! setting Every stop_for: 60s | file | rules: fallback for kit.stop_for

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use crate::settings::Every;
use crate::way::Check;

/// Seconds, where the host file does not say: with what a stop waits for after it, within
/// the 90 seconds that systemd gives a stop by default.
pub(super) const DEFAULT: u64 = 60;

const MOST: u64 = 3600;

/// `[kit] stop_for` of the host file.
#[derive(Clone)]
pub(super) struct StopFor(Arc<Mutex<Every>>);

impl StopFor {
    /// Read at once, so that a value that turns bad later leaves this one in force.
    pub(super) fn new(file: Option<PathBuf>, timing: crate::settings::Timing) -> Self {
        let every = Every::new(file, "stop_for", DEFAULT, MOST).with_timing(timing);
        let this = Self(Arc::new(Mutex::new(every)));
        this.now();
        this
    }

    /// The seconds in force, read again, and why they are not the file's.
    pub(super) fn now(&self) -> (u64, Option<String>) {
        let mut every = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let refused = every.reread();
        (every.secs, refused)
    }

    pub(super) fn check(&self) -> Option<Check> {
        let fix = "mend [kit] stop_for of the host file";
        self.now().1.map(|why| Check::warn("stop_for", why, fix))
    }
}

/// Waits for SIGTERM. Polling installs a process-wide handler that remains installed
/// after this future completes or is dropped. Once installed, SIGTERM no longer ends
/// the process by itself. If installation returns an error, logs a warning and stays pending.
///
/// # Panics
///
/// Polling on Unix requires a Tokio runtime with I/O enabled and can panic without one.
#[cfg(unix)]
pub async fn asked() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => {
            if term.recv().await.is_some() {
                return;
            }
        }
        Err(e) => tracing::warn!("SIGTERM ends this service at once: {e}"),
    }
    std::future::pending().await
}

/// Waits for SIGTERM. On non-Unix platforms this stays pending.
#[cfg(not(unix))]
pub async fn asked() {
    std::future::pending().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_for_is_read_again_and_a_bad_value_keeps_the_last_good_one() {
        let dir = crate::testing::hub_process::OwnedDir::new("kit-stop").unwrap();
        let file = dir.path().join("host.toml");
        let write = |text: &str| std::fs::write(&file, text).unwrap();
        write("[kit]\nstop_for = \"20s\"\n");
        let stop_for = StopFor::new(Some(file.clone()), crate::settings::Timing::default());
        // Bad before it was ever used: the value of the start is in force.
        write("[kit]\nstop_for = \"0s\"\n");
        let check = stop_for.check().unwrap();
        assert!(check.detail.ends_with("; in force: 20s"), "{check:?}");
        assert_eq!(stop_for.now().0, 20);
        write("[kit]\nstop_for = \"2m\"\n");
        assert!(stop_for.check().is_none());
        assert_eq!(stop_for.now(), (120, None));
        write("[kit]\n");
        assert_eq!(stop_for.now(), (DEFAULT, None));
    }
}
