//! One Windows service per process. The dispatcher, the kit's readiness check
//! and the worker's return serialize their status reports through one Host.
//! SCM alone starts and restarts the process.
use std::io;
use std::sync::Arc;
use tokio::sync::Notify;
use windows_sys::Win32::{
    Foundation::{ERROR_CALL_NOT_IMPLEMENTED, ERROR_SERVICE_SPECIFIC_ERROR},
    System::Services::*,
};

#[cfg(windows)]
mod native;
#[cfg(windows)]
pub(super) use native::host;
#[cfg(windows)]
pub use native::{dispatch, progress};

/// The first stop or preshutdown, even if it arrived before the worker
/// started waiting. A second wait stays pending: it must never force a stop.
pub struct Stop(Arc<Notify>);

impl Stop {
    pub async fn recv(&self) {
        self.0.notified().await;
    }
}

type Report = Box<dyn Fn(&SERVICE_STATUS) -> io::Result<()> + Send>;

pub(super) struct Host {
    status: SERVICE_STATUS,
    report: Report,
    stop: Arc<Notify>,
}

impl Host {
    fn start(report: Report) -> io::Result<(Self, Stop)> {
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: SERVICE_START_PENDING,
            dwCheckPoint: 1,
            dwWaitHint: 90_000,
            ..Default::default()
        };
        report(&status)?;
        let stop = Arc::new(Notify::new());
        Ok((
            Self {
                status,
                report,
                stop: stop.clone(),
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
            SERVICE_CONTROL_INTERROGATE => 0,
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_PRESHUTDOWN => {
                if self.status.dwCurrentState == SERVICE_RUNNING {
                    self.status.dwCurrentState = SERVICE_STOP_PENDING;
                    self.status.dwControlsAccepted = 0;
                    self.status.dwWaitHint = 60_000;
                    // Even a failed report must not lose or repeat the drain.
                    let result = self.progress();
                    self.stop.notify_one();
                    if let Err(e) = result {
                        return e.raw_os_error().unwrap_or(1) as u32;
                    }
                }
                0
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

    fn finish(&mut self, success: bool) -> io::Result<()> {
        let phase = self.status.dwCurrentState;
        if phase == SERVICE_STOPPED {
            return Ok(());
        }
        // Losing the runner without a stop is a failure even if it returned Ok.
        let failed = !success || phase != SERVICE_STOP_PENDING;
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
}

#[cfg(test)]
mod tests;
