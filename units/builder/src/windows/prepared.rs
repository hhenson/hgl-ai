//! Local intake for trusted trees. Only the intake process reads
//! requests. Each owner keeps its build claim until its checkout is free and
//! its result is saved, even if intake is handed over or killed (#4955).
mod fetch;
use super::{BuilderRoot, Checkout, Directory, Lock, job};
use crate::build::{BuildStatus, check_build_id};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, BufRead, Read, Write},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    process::{Child, Command, Stdio},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, GetLastError, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
    System::{
        JobObjects::IsProcessInJob,
        Threading::{
            CreateEventW, EVENT_MODIFY_STATE, GetCurrentProcess, INFINITE, OpenEventW, SetEvent,
            WaitForMultipleObjects,
        },
    },
};

#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "lowercase", deny_unknown_fields)]
enum Request {
    Run {
        id: String,
        step: Option<String>,
        head: Option<String>,
    },
    Status {
        id: Option<String>,
    },
    Wait {
        id: String,
    },
    Cancel {
        id: String,
    },
    Drain,
    Resume,
    Handover,
}

fn reply(value: Value) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{value}")?;
    Ok(out.flush()?)
}

fn refused(error: impl std::fmt::Display) -> Value {
    json!({"status":"refused", "reason":error.to_string()})
}

enum Source {
    Prepared(Directory),
    Fetch(std::ffi::OsString),
}

/// Only the operator starting the service chooses a tree or Git source.
/// Neither request input nor the reply stream is inherited by recipe steps.
pub fn serve(root: &Path, flag: &OsStr, path: &OsStr) -> Result<()> {
    let source = if flag == "--prepared" {
        Source::Prepared(Directory::open(Path::new(path), false)?)
    } else {
        ensure!(flag == "--fetch", "expected --prepared or --fetch");
        Source::Fetch(fetch::source(path)?)
    };
    let storage = BuilderRoot::open(root)?;
    let lead = match storage.try_lead()? {
        Some(lead) => lead,
        None => {
            reply(json!({"status":"standby"}))?;
            storage.lead()?
        }
    };
    let mut owners: Vec<Child> = Vec::new();
    let mut draining = false;
    let mut failed = false;
    let mut handover = false;
    reply(json!({"status":"active"}))?;
    for line in io::stdin().lock().lines() {
        let line = line?;
        let mut i = 0;
        while i < owners.len() {
            if owners[i].try_wait()?.is_some() {
                failed |= !owners.swap_remove(i).wait()?.success();
            } else {
                i += 1;
            }
        }
        let request = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(e) => {
                reply(refused(e))?;
                continue;
            }
        };
        let response = match request {
            Request::Run { .. } if draining => Ok(refused("draining")),
            Request::Run { id, step, head } => {
                start(root, &source, &id, step, head).map(|(owner, value)| {
                    owners.push(owner);
                    value
                })
            }
            Request::Status { id: Some(id) } => inspect(&storage, &id, false, false),
            Request::Wait { id } => inspect(&storage, &id, true, false),
            Request::Cancel { id } => inspect(&storage, &id, true, true),
            Request::Handover => {
                handover = true;
                break;
            }
            control => {
                match control {
                    Request::Drain => draining = true,
                    Request::Resume => draining = false,
                    _ => {}
                }
                let state = if draining { "draining" } else { "active" };
                Ok(json!({"status":state, "owners":owners.len()}))
            }
        };
        reply(response.unwrap_or_else(refused))?;
    }
    drop(lead);
    if handover {
        reply(json!({"status":"handover"}))?;
    }
    for mut owner in owners {
        failed |= !owner.wait()?.success();
    }
    ensure!(!failed, "build owner failed");
    Ok(())
}

fn start(
    root: &Path,
    source: &Source,
    id: &str,
    step: Option<String>,
    head: Option<String>,
) -> Result<(Child, Value)> {
    check_build_id(id)?;
    let (command, location, target) = match (source, step, head) {
        (Source::Prepared(tree), Some(step), None) => {
            ensure!(crate::recipe::name_ok(&step), "invalid step");
            ("__prepared-owner", tree.path.as_os_str(), step)
        }
        (Source::Fetch(remote), None, Some(head)) => {
            crate::revision::check_head(&head)?;
            ("__fetch-owner", remote.as_os_str(), head)
        }
        _ => bail!("prepared runs require only step, fetch runs require only head"),
    };
    let mut owner = Command::new(std::env::current_exe()?)
        .arg(command)
        .arg(root)
        .arg(location)
        .args([id, &target])
        .stdin(job::service_input()?)
        .stdout(Stdio::piped())
        .spawn()?;
    let mut line = String::new();
    io::BufReader::new(owner.stdout.take().unwrap()).read_line(&mut line)?;
    let value: Value = serde_json::from_str(&line).context("owner failed before admission")?;
    if value["status"] != "running" {
        owner.wait()?;
        bail!("{}", value["reason"].as_str().unwrap_or("build refused"));
    }
    Ok((owner, value))
}

// The cancellation address follows the locked file even when two starts
// spell the root differently. An event from another root cannot cancel it.
fn identity(file: &File) -> Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: both the file and output buffer are live throughout the call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    ensure!(info.nNumberOfLinks == 1, "aliased file");
    Ok(info)
}

fn event_name(file: &File) -> Result<Vec<u16>> {
    let info = identity(file)?;
    Ok(format!(
        "Local\\hgl-builder-{:08x}-{:08x}{:08x}\0",
        info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow
    )
    .encode_utf16()
    .collect())
}

fn cancellation(file: &File) -> Result<OwnedHandle> {
    let name = event_name(file)?;
    // SAFETY: NUL-terminated name, private non-inheritable manual reset
    // event. CreateEvent transfers one handle, even on a name collision.
    unsafe {
        let raw = CreateEventW(ptr::null(), 1, 0, name.as_ptr());
        if raw.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let existed = GetLastError() == ERROR_ALREADY_EXISTS;
        let event = OwnedHandle::from_raw_handle(raw);
        ensure!(!existed, "build cancellation event already exists");
        Ok(event)
    }
}

fn cancel(file: &File) -> Result<()> {
    let name = event_name(file)?;
    // SAFETY: the name is NUL terminated. The event stays open until signaled.
    unsafe {
        let raw = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
        if raw.is_null() {
            let e = io::Error::last_os_error();
            // The owner may already have settled and closed its event.
            if e.kind() == io::ErrorKind::NotFound {
                return Ok(());
            }
            return Err(e.into());
        }
        let event = OwnedHandle::from_raw_handle(raw);
        if SetEvent(event.as_raw_handle()) == 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Outcome {
    status: BuildStatus,
    code: Option<i32>,
}

fn inspect(root: &BuilderRoot, id: &str, wait: bool, stop: bool) -> Result<Value> {
    check_build_id(id)?;
    let file = root.live.lock_file(id, false)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) if wait => {
            if stop {
                cancel(&file)?;
            }
            file.lock()?;
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            return Ok(json!({"id":id,"status":BuildStatus::Running}));
        }
        Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
    }
    let lock = Lock(file);
    let mut record = Vec::new();
    // Prepared records hold a status and exit code. Fetched records
    // name the revision whose atomic publication holds the result.
    ensure!(lock.0.metadata()?.len() <= 1024, "invalid build result");
    (&lock.0).take(1024).read_to_end(&mut record)?;
    // An admission marker without a final row and without an owner means
    // interrupted work. Never start it again under the same ID.
    if let Some(head) = record.strip_prefix(b"fetch ") {
        return fetch::published(root, id, std::str::from_utf8(head)?);
    }
    let result = match record.as_slice() {
        [] => bail!("unknown build"),
        b"\n" => Outcome {
            status: BuildStatus::Stopped,
            code: None,
        },
        bytes => serde_json::from_slice(bytes)?,
    };
    Ok(json!({"id":id, "status":result.status, "code":result.code}))
}

pub fn own(root: &Path, location: &OsStr, id: &OsStr, target: &OsStr, fetch: bool) -> Result<()> {
    let mut accepted = false;
    let mut run = || -> Result<()> {
        let id = id.to_str().context("invalid build ID")?;
        let root = BuilderRoot::open(root)?;
        let build = root.try_build(id)?.context("build in use")?;
        let mut record = &build._file.0;
        ensure!(record.metadata()?.len() == 0, "build ID already used");
        let stop = cancellation(record)?;
        let mut admit = |marker: &[u8]| -> Result<()> {
            record.write_all(marker)?;
            record.sync_data()?;
            reply(json!({"id":id,"status":BuildStatus::Running}))?;
            accepted = true;
            Ok(())
        };
        if fetch {
            let head = target.to_str().context("invalid revision")?;
            return fetch::build(&root, id, location, head, &stop, admit);
        }
        let tree = Path::new(location);
        let mut checkout = Checkout::try_open(tree)?.context("checkout in use")?;
        let mut worker = Command::new(std::env::current_exe()?);
        worker
            .arg("__prepared-step")
            .arg(tree)
            .arg(target)
            .stdout(Stdio::null());
        let outcome = execute(&mut worker, &mut checkout, &stop, || admit(b"\n"))?;
        drop(checkout);
        serde_json::to_writer(&mut record, &outcome)?;
        record.sync_data()?;
        Ok(())
    };
    match run() {
        Err(e) if !accepted => reply(refused(e)),
        result => result,
    }
}

fn execute(
    command: &mut Command,
    checkout: &mut Checkout,
    stop: &OwnedHandle,
    admit: impl FnOnce() -> Result<()>,
) -> Result<Outcome> {
    let mut worker = command.stdin(Stdio::piped()).spawn()?;
    let job = job::assign(&worker)?;
    let (ended, status) = checkout.supervise(|| {
        let ended = (|| {
            admit()?;
            // Cancellation can arrive between Git and a step, or between
            // steps. Check once before unblocking each new worker.
            if stopping(stop)? {
                return Ok(true);
            }
            worker.stdin.take().unwrap().write_all(&[1])?;
            wait_for_end(&worker, stop)
        })();
        // Even loss of the reply pipe must not strand the checkout.
        job.finish()?;
        Ok((ended, worker.wait()?))
    })?;
    let stopped = ended?;
    Ok(Outcome {
        status: if stopped {
            BuildStatus::Stopped
        } else if status.success() {
            BuildStatus::Pass
        } else {
            BuildStatus::Fail
        },
        code: if stopped { None } else { status.code() },
    })
}

fn stopping(stop: &OwnedHandle) -> Result<bool> {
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

fn wait_for_end(worker: &Child, stop: &OwnedHandle) -> Result<bool> {
    let service = io::stdin();
    let handles = [
        worker.as_raw_handle(),
        stop.as_raw_handle(),
        service.as_raw_handle(),
    ];
    // SAFETY: all three handles stay open. The first process wins a tie
    // with cancellation. Losing the service also stops its unfinished work.
    match unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, INFINITE) } {
        WAIT_OBJECT_0 => Ok(false),
        n if n == WAIT_OBJECT_0 + 1 || n == WAIT_OBJECT_0 + 2 => Ok(true),
        _ => Err(io::Error::last_os_error().into()),
    }
}

pub fn await_assignment() -> Result<()> {
    let mut go = [0];
    io::stdin().read_exact(&mut go)?;
    let mut assigned = 0;
    // SAFETY: current process pseudo handle and writable result.
    let ok = unsafe { IsProcessInJob(GetCurrentProcess(), ptr::null_mut(), &mut assigned) };
    ensure!(go == [1] && ok != 0 && assigned != 0, "missing step job");
    Ok(())
}
