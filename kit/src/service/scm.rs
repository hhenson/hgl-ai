//! One Windows service per process. The dispatcher, the kit's readiness check
//! and the worker's return serialize their status reports through one Host.
//! SCM alone starts and restarts the process.
use crate::settings::Every;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tokio::sync::Notify;
use windows_sys::Win32::{
    Foundation::{ERROR_CALL_NOT_IMPLEMENTED, ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR},
    System::Services::*,
};

#[cfg(windows)]
mod native;
#[cfg(windows)]
pub(super) use native::host;
#[cfg(windows)]
pub use native::{dispatch, dispatch_with_exit, progress};

/// A successful return from the service worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// Ordinary return. SCM must have requested a stop.
    Returned,
    /// The pair's journal retired this slot at startup.
    Retired,
}

/// The first stop or preshutdown, even if it arrived before the worker
/// started waiting. A second wait stays pending: it must never force a stop.
pub struct Stop(Arc<Drain>);

#[derive(Default)]
struct Drain {
    signal: Notify,
    report_error: OnceLock<io::Error>,
}

impl Stop {
    pub async fn recv(&self) {
        self.0.signal.notified().await;
        // Leave diagnostics to the worker, outside the control handler.
        if let Some(error) = self.0.report_error.get() {
            tracing::warn!(%error, "cannot report SERVICE_STOP_PENDING");
        }
    }
}

type Report = Box<dyn Fn(&SERVICE_STATUS) -> io::Result<()> + Send>;

fn worker_exit(result: anyhow::Result<Exit>, record: impl FnOnce(&str)) -> Option<Exit> {
    match result {
        Ok(exit) => Some(exit),
        Err(error) => {
            let line = crate::redact::escape(&crate::redact::redact(&format!("{error:#}")));
            record(&crate::way::short_refusal(&line));
            None
        }
    }
}

pub(super) struct Host {
    status: SERVICE_STATUS,
    report: Report,
    stop: Arc<Drain>,
    stop_hint: u32,
}

impl Host {
    fn start(report: Report, file: Option<PathBuf>) -> io::Result<(Self, Stop)> {
        // Read both estimates at startup. No settings I/O on the control thread.
        let hint = |key, default| {
            let mut wait = Every::new(file.clone(), key, default, u64::from(u32::MAX / 1000));
            if let Some(why) = wait.reread() {
                tracing::warn!(%why, "using default SCM wait hint");
            }
            wait.secs as u32 * 1000
        };
        let stop_hint = hint("scm_stop_hint", 60);
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: SERVICE_START_PENDING,
            dwCheckPoint: 1,
            dwWaitHint: hint("scm_start_hint", 90),
            ..Default::default()
        };
        report(&status)?;
        let stop = Arc::new(Drain::default());
        Ok((
            Self {
                status,
                report,
                stop: stop.clone(),
                stop_hint,
            },
            Stop(stop),
        ))
    }

    pub(super) fn running(&mut self) -> io::Result<()> {
        if self.status.dwCurrentState == SERVICE_START_PENDING {
            let status = SERVICE_STATUS {
                dwCurrentState: SERVICE_RUNNING,
                dwControlsAccepted: SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_PRESHUTDOWN,
                dwCheckPoint: 0,
                dwWaitHint: 0,
                ..self.status
            };
            // A failed notification is retried by Ready.
            (self.report)(&status)?;
            self.status = status;
        }
        Ok(())
    }

    fn control(&mut self, code: u32) -> u32 {
        match code {
            SERVICE_CONTROL_INTERROGATE => NO_ERROR,
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_PRESHUTDOWN => {
                if self.status.dwCurrentState == SERVICE_RUNNING {
                    self.status.dwCurrentState = SERVICE_STOP_PENDING;
                    self.status.dwControlsAccepted = 0;
                    self.status.dwWaitHint = self.stop_hint;
                    if let Err(error) = self.progress() {
                        let _ = self.stop.report_error.set(error);
                    }
                    self.stop.signal.notify_one();
                }
                // HandlerEx acknowledges the control independently of SetServiceStatus.
                NO_ERROR
            }
            _ => ERROR_CALL_NOT_IMPLEMENTED,
        }
    }

    fn progress(&mut self) -> io::Result<()> {
        if matches!(
            self.status.dwCurrentState,
            SERVICE_START_PENDING | SERVICE_STOP_PENDING
        ) {
            self.status.dwCheckPoint = self.status.dwCheckPoint.saturating_add(1);
            (self.report)(&self.status)?;
        }
        Ok(())
    }

    fn finish(&mut self, exit: Option<Exit>) -> io::Result<()> {
        let phase = self.status.dwCurrentState;
        if phase == SERVICE_STOPPED {
            return Ok(());
        }
        let failed = match exit {
            Some(Exit::Retired) => phase != SERVICE_START_PENDING,
            Some(Exit::Returned) => phase != SERVICE_STOP_PENDING,
            None => true,
        };
        self.status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: SERVICE_STOPPED,
            dwWin32ExitCode: if failed {
                ERROR_SERVICE_SPECIFIC_ERROR
            } else {
                0
            },
            dwServiceSpecificExitCode: u32::from(failed),
            ..Default::default()
        };
        // STOPPED closes the status handle. Never issue another report.
        (self.report)(&self.status)
    }

    #[cfg(test)]
    pub(super) fn watch_running() -> (
        Arc<std::sync::Mutex<Self>>,
        tokio::sync::watch::Receiver<bool>,
    ) {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let report: Report = Box::new(move |s| {
            if s.dwCurrentState == SERVICE_RUNNING {
                tx.send_replace(true);
            }
            Ok(())
        });
        let (host, _stop) = Self::start(report, None).expect("mock scm host");
        (Arc::new(std::sync::Mutex::new(host)), rx)
    }
}

#[cfg(test)]
mod tests;
