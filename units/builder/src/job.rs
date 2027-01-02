//! The supervisor owns the checkout and job outside the build-one process
//! tree. Killing build-one cannot release the checkout before the job drains.
use super::Checkout;
use anyhow::{Context, Result};
use hgl_ai_kit::windows::job;
use std::{
    io::{self, Read, Write},
    os::windows::io::AsRawHandle,
    path::Path,
    process::{Command, Stdio},
};
use windows_sys::Win32::{
    Foundation::WAIT_OBJECT_0,
    System::Threading::{INFINITE, WaitForSingleObject},
};

pub fn contain_build_one(tree: &Path, name: &str) -> Result<()> {
    let mut guard = Command::new(std::env::current_exe()?)
        .arg("__checkout-guard")
        .arg(tree)
        .arg(name)
        .stdin(job::supervisor_input()?)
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

pub fn supervise(tree: &Path, name: &str) -> Result<()> {
    let mut checkout =
        Checkout::try_open(tree)?.ok_or_else(|| anyhow::anyhow!("checkout already in use"))?;
    let input = io::stdin();
    checkout.with_step(name, |held, step| {
        let job = job::assign(&input, step.memcap_bytes())?;
        held.supervise(|| {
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
    })
}
