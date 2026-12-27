//! Process lifetime for the single-step Windows CLI.
use anyhow::{Context, Result};
use std::{
    io,
    os::windows::io::{FromRawHandle, OwnedHandle},
    ptr,
};
use windows_sys::Win32::System::{
    JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    },
    Threading::GetCurrentProcess,
};

/// Join before spawning, so even the first instruction of PowerShell runs
/// in the job. Membership is permanent, so only do this in the one-shot CLI.
pub(super) fn contain_build_one() -> Result<()> {
    // SAFETY: null attributes and name request a private, non-inheritable handle.
    let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error()).context("create step job");
    }
    // SAFETY: the new handle is valid and exclusively owned by this process.
    let owner = unsafe { OwnedHandle::from_raw_handle(job) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the size and type match the information class, and owner keeps
    // the job open for both calls. GetCurrentProcess returns a pseudo-handle.
    unsafe {
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            ptr::from_ref(&limits).cast(),
            size_of_val(&limits) as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error()).context("set step job kill-on-close");
        }
        if AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
            return Err(io::Error::last_os_error()).context("join step job");
        }
    }
    // Closing it here would also kill the builder. Let Windows close the
    // sole handle at process exit, including forced termination.
    std::mem::forget(owner);
    Ok(())
}
