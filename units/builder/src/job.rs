//! The supervisor owns the checkout and job outside the build-one process
//! tree. Killing build-one cannot release the checkout before the job drains.
use super::Checkout;
use anyhow::{Context, Result};
use std::{
    io::{self, Read, Write},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    process::{Command, Stdio},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
    System::{
        IO::{CreateIoCompletionPort, GetQueuedCompletionStatus},
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectAssociateCompletionPortInformation,
            JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
        },
        SystemServices::JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO,
        Threading::{
            GetCurrentProcess, INFINITE, PROCESS_SET_QUOTA, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
            WaitForSingleObject,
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
            return Err(io::Error::last_os_error()).context("duplicate builder handle");
        }
        OwnedHandle::from_raw_handle(process)
    };
    Ok(Stdio::from(process))
}

pub(super) fn service_input() -> Result<Stdio> {
    process_input(PROCESS_SYNCHRONIZE)
}

pub fn contain_build_one(tree: &Path) -> Result<()> {
    let mut guard = Command::new(std::env::current_exe()?)
        .arg("__checkout-guard")
        .arg(tree)
        .stdin(process_input(
            PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
        )?)
        .stdout(Stdio::piped())
        .spawn()?;
    // The supervisor intentionally outlives us. It replies only after we
    // belong to its job, before PowerShell can run a single instruction.
    let mut ready = [0];
    guard
        .stdout
        .take()
        .unwrap()
        .read_exact(&mut ready)
        .context("checkout supervisor failed to start")?;
    anyhow::ensure!(ready == [1], "invalid checkout supervisor reply");
    Ok(())
}

pub fn supervise(tree: &Path) -> Result<()> {
    let mut checkout =
        Checkout::try_open(tree)?.ok_or_else(|| anyhow::anyhow!("checkout already in use"))?;
    let input = io::stdin();
    let job = assign(&input)?;
    checkout.supervise(|| {
        // A broken pipe means the builder went away before the reply.
        let mut reply = io::stdout().lock();
        let _ = reply.write_all(&[1]).and_then(|_| reply.flush());
        // SAFETY: the builder handle has SYNCHRONIZE. Waiting for it before
        // termination preserves the builder's own exit status.
        if unsafe { WaitForSingleObject(input.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error()).context("wait for builder exit");
        }
        job.finish()
    })
}

pub(super) struct Job {
    job: OwnedHandle,
    port: OwnedHandle,
}

pub(super) fn assign(builder: &impl AsRawHandle) -> Result<Job> {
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
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let association = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
        CompletionKey: ptr::null_mut(),
        CompletionPort: port.as_raw_handle(),
    };
    // SAFETY: the structures match their information classes. The builder
    // handle and both owned handles are live throughout assignment.
    unsafe {
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            ptr::from_ref(&limits).cast(),
            size_of_val(&limits) as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error()).context("set step job kill-on-close");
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
        if AssignProcessToJobObject(job.as_raw_handle(), builder.as_raw_handle()) == 0 {
            return Err(io::Error::last_os_error()).context("join step job");
        }
    }
    Ok(Job { job, port })
}

impl Job {
    pub(super) fn finish(self) -> Result<()> {
        // SAFETY: the private job and completion port remain open through drain.
        if unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) } == 0 {
            return Err(io::Error::last_os_error()).context("end step descendants");
        }
        drain(self.job.as_raw_handle(), self.port.as_raw_handle())
    }
}

// Termination requests cancellation of pending writes. The job's active
// count, not return from TerminateJobObject, proves all members have exited.
fn drain(job: HANDLE, port: HANDLE) -> Result<()> {
    let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    // SAFETY: the caller keeps the private job and port open. The buffers
    // match their API types. Job packets carry opaque values, never dereferenced.
    unsafe {
        if QueryInformationJobObject(
            job,
            JobObjectBasicAccountingInformation,
            ptr::from_mut(&mut accounting).cast(),
            size_of_val(&accounting) as u32,
            ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error()).context("query remaining step processes");
        }
        if accounting.ActiveProcesses == 0 {
            return Ok(());
        }
        let (mut message, mut key, mut value) = (0, 0, ptr::null_mut());
        loop {
            if GetQueuedCompletionStatus(port, &mut message, &mut key, &mut value, INFINITE) == 0 {
                return Err(io::Error::last_os_error()).context("wait for step descendants");
            }
            if message == JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO {
                return Ok(());
            }
        }
    }
}
