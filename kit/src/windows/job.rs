//! A private Windows Job Object per worker. The supervisor holds the only
//! job handle and releases the worker only after assignment.
use anyhow::{Context, Result, ensure};
use std::{
    io::{self, Read},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    process::{Child, Stdio},
    ptr,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        IO::{CreateIoCompletionPort, GetQueuedCompletionStatus},
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
            JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectAssociateCompletionPortInformation,
            JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
        },
        Threading::{
            GetCurrentProcess, INFINITE, PROCESS_SET_QUOTA, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
            WaitForMultipleObjects,
        },
    },
};

/// Pass a real process handle as the supervisor's stdin. No PID lookup,
/// named job or inheritable job handle.
fn process_input(access: u32) -> Result<Stdio> {
    let mut process = ptr::null_mut();
    // SAFETY: turn the current process pseudo-handle into an owned handle
    // with just the rights needed for job assignment and waiting.
    let process = unsafe {
        let this = GetCurrentProcess();
        if DuplicateHandle(this, this, this, &mut process, access, 0, 0) == 0 {
            return Err(io::Error::last_os_error()).context("duplicate process handle");
        }
        OwnedHandle::from_raw_handle(process)
    };
    Ok(Stdio::from(process))
}

/// Give a worker owner a waitable handle to the service as its stdin.
pub fn service_input() -> Result<Stdio> {
    process_input(PROCESS_SYNCHRONIZE)
}

/// Give a supervisor the rights to assign this process to its job and
/// wait for it. The caller must block until the supervisor replies.
pub fn supervisor_input() -> Result<Stdio> {
    process_input(PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE)
}

pub use crate::drain::DrainInterval;

/// Resolve the current service override, host file value, or default.
/// A launcher can pass the returned seconds to a separate job owner.
pub fn resolve_drain_interval() -> DrainInterval {
    crate::drain::resolve(
        crate::settings::process_path().ok(),
        crate::settings::Timing::windows_jobs(),
    )
}

/// Dropping the job kills its members. Call [`Job::finish`] before
/// reusing any workspace or consuming its outputs.
#[must_use]
pub struct Job {
    job: OwnedHandle,
    port: OwnedHandle,
}

/// Assign a waiting process before it launches any children. The limit
/// bounds committed memory across the entire tree, in bytes.
pub fn assign(worker: &impl AsRawHandle, bytes: u64) -> Result<Job> {
    ensure!(bytes != 0, "missing job memory limit");
    let bytes = usize::try_from(bytes).context("job memory limit out of range")?;
    // SAFETY: private, non-inheritable handles. Both calls return NULL on
    // failure and otherwise transfer ownership to the supervisor.
    let (port, job) = unsafe {
        let port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, ptr::null_mut(), 0, 1);
        if port.is_null() {
            return Err(io::Error::last_os_error()).context("create job completion port");
        }
        let port = OwnedHandle::from_raw_handle(port);
        let job = CreateJobObjectW(ptr::null(), ptr::null());
        if job.is_null() {
            return Err(io::Error::last_os_error()).context("create step job");
        }
        (port, OwnedHandle::from_raw_handle(job))
    };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_JOB_MEMORY;
    limits.JobMemoryLimit = bytes;
    let association = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
        CompletionKey: ptr::null_mut(),
        CompletionPort: port.as_raw_handle(),
    };
    // SAFETY: the structures match their information classes. The worker
    // handle and both owned handles are live throughout assignment.
    unsafe {
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            ptr::from_ref(&limits).cast(),
            size_of_val(&limits) as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error()).context("set step job limits");
        }
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectAssociateCompletionPortInformation,
            ptr::from_ref(&association).cast(),
            size_of_val(&association) as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error()).context("associate job completion port");
        }
        if AssignProcessToJobObject(job.as_raw_handle(), worker.as_raw_handle()) == 0 {
            return Err(io::Error::last_os_error()).context("join step job");
        }
    }
    Ok(Job { job, port })
}

impl Job {
    /// Stop any remaining processes and wait for the job to become empty.
    pub fn finish(self) -> Result<()> {
        self.finish_with_interval(resolve_drain_interval())
    }

    /// Drain with an explicit interval, including one received from the
    /// launching service. This uses the supplied value for every packet wait.
    pub fn finish_with_interval(self, interval: DrainInterval) -> Result<()> {
        // SAFETY: the private job and completion port remain open through drain.
        if unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) } == 0 {
            return Err(io::Error::last_os_error()).context("end step descendants");
        }
        drain(
            self.job.as_raw_handle(),
            self.port.as_raw_handle(),
            interval,
        )
    }
}

// Termination requests cancellation of pending writes. The job's active
// count, not return from TerminateJobObject, proves all members have exited.
fn drain(job: HANDLE, port: HANDLE, interval: DrainInterval) -> Result<()> {
    let active = || {
        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the caller keeps the private job open. The buffer matches its API type.
        let known = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicAccountingInformation,
                ptr::from_mut(&mut accounting).cast(),
                size_of_val(&accounting) as u32,
                ptr::null_mut(),
            )
        };
        if known == 0 {
            return Err(io::Error::last_os_error()).context("query remaining step processes");
        }
        Ok(accounting.ActiveProcesses)
    };
    let packet = |wait| {
        let (mut message, mut key, mut value) = (0, 0, ptr::null_mut());
        // SAFETY: the caller keeps the private port open. Job packets carry opaque
        // values, never dereferenced.
        match unsafe { GetQueuedCompletionStatus(port, &mut message, &mut key, &mut value, wait) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    };
    crate::drain::until_empty(active, interval, packet)
}

/// Before releasing a worker, check cancellation and service exit.
/// The owner's stdin must come from [`service_input`].
pub fn stopping(stop: &OwnedHandle) -> Result<bool> {
    let service = io::stdin();
    let handles = [stop.as_raw_handle(), service.as_raw_handle()];
    // SAFETY: both handles are live and synchronizable. This is the
    // admission check, performed once per worker.
    match unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, 0) } {
        WAIT_TIMEOUT => Ok(false),
        n if n == WAIT_OBJECT_0 || n == WAIT_OBJECT_0 + 1 => Ok(true),
        _ => Err(io::Error::last_os_error().into()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Worker,
    Stopped,
    Deadline,
}

/// Wait for worker exit (false), cancellation or service exit (true).
/// The owner's stdin must come from [`service_input`].
pub fn wait_for_end(worker: &Child, stop: &OwnedHandle) -> Result<bool> {
    match wait_for_worker(worker, stop, None)? {
        End::Worker => Ok(false),
        End::Stopped => Ok(true),
        End::Deadline => Err(io::Error::other("unexpected deadline on an unbounded wait").into()),
    }
}

/// Wait until the worker exits, cancellation or service exit stops it, or
/// the deadline expires. Finish the job before using the workspace again.
/// The owner's stdin must come from [`service_input`].
pub fn wait_for_end_until(worker: &Child, stop: &OwnedHandle, deadline: Instant) -> Result<End> {
    wait_for_worker(worker, stop, Some(deadline))
}

fn wait_for_worker(worker: &Child, stop: &OwnedHandle, deadline: Option<Instant>) -> Result<End> {
    let service = io::stdin();
    let handles = [
        worker.as_raw_handle(),
        stop.as_raw_handle(),
        service.as_raw_handle(),
    ];
    wait(
        || deadline.map(|end| end.saturating_duration_since(Instant::now())),
        |millis| {
            // SAFETY: all three handles stay open during the wait.
            unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, millis) }
        },
    )
}

fn wait(
    mut remaining: impl FnMut() -> Option<Duration>,
    mut block: impl FnMut(u32) -> u32,
) -> Result<End> {
    loop {
        // Round up and reserve INFINITE. Even at expiry, check the handles
        // once in order so a completed worker wins a tie with either stop.
        let millis = remaining().map_or(INFINITE, |left| {
            left.as_nanos()
                .div_ceil(1_000_000)
                .min(u128::from(INFINITE - 1)) as u32
        });
        match block(millis) {
            WAIT_OBJECT_0 => return Ok(End::Worker),
            n if n == WAIT_OBJECT_0 + 1 || n == WAIT_OBJECT_0 + 2 => return Ok(End::Stopped),
            WAIT_TIMEOUT if remaining() == Some(Duration::ZERO) => return Ok(End::Deadline),
            WAIT_TIMEOUT => continue,
            _ => return Err(io::Error::last_os_error().into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unbounded_wait_keeps_the_original_signals() {
        for (signal, expected) in [
            (WAIT_OBJECT_0, End::Worker),
            (WAIT_OBJECT_0 + 1, End::Stopped),
            (WAIT_OBJECT_0 + 2, End::Stopped),
        ] {
            let end = wait(
                || None,
                |millis| {
                    assert_eq!(millis, INFINITE);
                    signal
                },
            )
            .unwrap();
            assert_eq!(end, expected);
        }
    }

    #[test]
    fn a_hung_worker_gets_a_finite_wait() {
        let mut clock = [Duration::from_micros(1500), Duration::ZERO].into_iter();
        let end = wait(
            || Some(clock.next().unwrap()),
            |millis| {
                assert_eq!(millis, 2);
                WAIT_TIMEOUT
            },
        )
        .unwrap();
        assert_eq!(end, End::Deadline);
    }

    #[test]
    fn a_long_wait_never_uses_infinite_or_expires_early() {
        let long = Duration::from_millis(u64::from(INFINITE));
        let near = Duration::from_millis(1);
        let mut clock = [long, near, near, Duration::ZERO].into_iter();
        let mut waits = [INFINITE - 1, 1].into_iter();
        let end = wait(
            || Some(clock.next().unwrap()),
            |millis| {
                assert_eq!(Some(millis), waits.next());
                WAIT_TIMEOUT
            },
        )
        .unwrap();
        assert_eq!(end, End::Deadline);
    }

    #[test]
    fn signals_win_at_expiry() {
        for (signal, expected) in [
            (WAIT_OBJECT_0, End::Worker),
            (WAIT_OBJECT_0 + 1, End::Stopped),
            (WAIT_OBJECT_0 + 2, End::Stopped),
            (WAIT_TIMEOUT, End::Deadline),
        ] {
            let end = wait(
                || Some(Duration::ZERO),
                |millis| {
                    assert_eq!(millis, 0);
                    signal
                },
            )
            .unwrap();
            assert_eq!(end, expected);
        }
    }
}

/// Worker side of the start barrier. Only a supervisor that has assigned
/// this process may write the release byte to its stdin.
pub fn await_assignment() -> Result<()> {
    let mut go = [0];
    io::stdin().read_exact(&mut go)?;
    let mut assigned = 0;
    // SAFETY: current process pseudo handle and writable result.
    let ok = unsafe { IsProcessInJob(GetCurrentProcess(), ptr::null_mut(), &mut assigned) };
    ensure!(go == [1] && ok != 0 && assigned != 0, "missing step job");
    Ok(())
}
