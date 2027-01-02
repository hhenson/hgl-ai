//! Local intake for trusted trees. Only the intake process reads
//! requests. Each owner keeps its build claim until its checkout is free and
//! its result is saved, even if intake is handed over or killed (#4955).
mod fetch;
pub mod hub;
use super::{BuilderRoot, Checkout, Directory, Lock};
use crate::{
    build::{BuildStatus, check_build_id},
    settled::{self, Outcome},
};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::windows::{
    identity,
    job::{self, DrainInterval, End},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, BufRead, Read, Write},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    os::windows::process::CommandExt,
    path::Path,
    process::{Child, ChildStdout, Command, Stdio},
    ptr,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, GetLastError},
    System::Threading::{CreateEventW, EVENT_MODIFY_STATE, OpenEventW, SetEvent},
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
            if let Some(status) = owners[i].try_wait()? {
                failed |= !status.success();
                owners.swap_remove(i);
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
            Request::Run { id, step, head } => start(
                &std::env::current_exe()?,
                root,
                &source,
                &id,
                step,
                head,
                None,
            )
            .map(|(owner, value, _)| {
                owners.push(owner);
                value
            }),
            Request::Status { id: Some(id) } => inspect(&storage, &id, Inspect::Status),
            Request::Wait { id } => inspect(&storage, &id, Inspect::Wait),
            Request::Cancel { id } => inspect(&storage, &id, Inspect::Cancel),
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

/// What the hub service passes to the owner of one build.
#[derive(Clone, Copy)]
pub struct HubRun<'a> {
    pub repo: &'a str,
    pub unit: &'a str,
    pub step_jobs: usize,
    /// As the service has it in force. The owner cannot see a live override.
    pub drain: DrainInterval,
}

fn start(
    program: &Path,
    root: &Path,
    source: &Source,
    id: &str,
    step: Option<String>,
    head: Option<String>,
    expected: Option<HubRun<'_>>,
) -> Result<(Child, Value, io::BufReader<ChildStdout>)> {
    check_build_id(id)?;
    let (command, location, target) = match (source, step, head) {
        (Source::Prepared(tree), Some(step), None) => {
            ensure!(crate::recipe::name_ok(&step), "invalid step");
            ("__prepared-owner", tree.path().as_os_str(), step)
        }
        (Source::Fetch(remote), None, Some(head)) => {
            crate::revision::check_head(&head)?;
            ("__fetch-owner", remote.as_os_str(), head)
        }
        _ => bail!("prepared runs require only step, fetch runs require only head"),
    };
    let mut launch = Command::new(program);
    launch
        // A Ctrl+Break targeted at intake must not interrupt admitted work.
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP)
        .arg(command)
        .arg(root)
        .arg(location)
        .args([id, &target]);
    if let Some(run) = expected {
        launch
            .args([run.repo, run.unit])
            .arg(run.step_jobs.to_string())
            .arg(run.drain.seconds().to_string());
    }
    let mut owner = launch
        .stdin(job::service_input()?)
        .stdout(Stdio::piped())
        .spawn()?;
    let mut line = String::new();
    let mut output = io::BufReader::new(owner.stdout.take().unwrap());
    output.read_line(&mut line)?;
    let value: Value = serde_json::from_str(&line).context("owner failed before admission")?;
    if value["status"] != "running" {
        owner.wait()?;
        bail!("{}", value["reason"].as_str().unwrap_or("build refused"));
    }
    Ok((owner, value, output))
}

// The cancellation address follows the locked file even when two starts
// spell the root differently. An event from another root cannot cancel it.
fn event_name(file: &File) -> Result<Vec<u16>> {
    let (volume, index) = identity(file)?;
    Ok(format!("Local\\hgl-builder-{volume:08x}-{index:016x}\0")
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

enum Inspect {
    Status,
    Wait,
    Cancel,
    Hub,
}

fn inspect(root: &BuilderRoot, id: &str, query: Inspect) -> Result<Value> {
    check_build_id(id)?;
    let file = root.live.lock_file(id, false)?;
    let lock = match Lock::acquire(file.try_clone()?, false)? {
        Some(lock) => lock,
        None if !matches!(query, Inspect::Status) => {
            if matches!(query, Inspect::Cancel) {
                cancel(&file)?;
            }
            Lock::acquire(file, true)?.expect("blocking lock")
        }
        None => return Ok(json!({"id":id,"status":BuildStatus::Running})),
    };
    let mut record = Vec::new();
    // Prepared records hold a status and exit code. Fetched records
    // name the revision whose atomic publication holds the result.
    ensure!(
        lock.file().metadata()?.len() <= 1024,
        "invalid build result"
    );
    lock.file().take(1024).read_to_end(&mut record)?;
    // An admission marker without a final row and without an owner means
    // interrupted work. Never start it again under the same ID.
    if let Some(head) = record.strip_prefix(b"fetch ") {
        return fetch::published(root, id, std::str::from_utf8(head)?, query);
    }
    let result = settled::decode(&record)?;
    Ok(json!({"id":id, "status":result.status, "code":result.code}))
}

pub fn own(
    root: &Path,
    location: &OsStr,
    id: &OsStr,
    target: &OsStr,
    fetch: bool,
    expected: Option<HubRun<'_>>,
) -> Result<()> {
    let mut accepted = false;
    let mut run = || -> Result<()> {
        let id = id.to_str().context("invalid build ID")?;
        let root = BuilderRoot::open(root)?;
        let build = root.try_build(id)?.context("build in use")?;
        let mut record = build.file();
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
            let jobs = fetch::build(&root, id, location, head, &stop, admit, expected)?;
            if expected.is_some() {
                reply(json!(jobs))?;
            }
            return Ok(());
        }
        let tree = Path::new(location);
        let mut checkout = Checkout::try_open(tree)?.context("checkout in use")?;
        let mut worker = Command::new(std::env::current_exe()?);
        worker
            .arg("__prepared-step")
            .arg(tree)
            .arg(target)
            .arg(hub::LiveStepWidth::new().reread().to_string())
            .stdout(Stdio::null());
        let name = target.to_str().context("invalid step")?;
        let (_, outcome) = checkout.with_step(name, |held, step| {
            execute(&mut worker, Limits::of(step), held, &stop, None, || {
                admit(settled::ADMITTED)
            })
        })?;
        drop(checkout);
        let bytes = serde_json::to_vec(&outcome)?;
        record.write_all(&bytes)?;
        record.sync_data()?;
        Ok(())
    };
    match run() {
        Err(e) if !accepted => reply(refused(e)),
        result => result,
    }
}

/// What one worker and its descendants may use.
#[derive(Clone, Copy)]
struct Limits {
    bytes: u64,
    /// From the release of the worker.
    time: Duration,
}

impl Limits {
    fn of(step: &crate::Step) -> Self {
        Self {
            bytes: step.memcap_bytes(),
            time: step.time_limit(),
        }
    }
}

/// Run one worker to its end, a stop or its time limit. The job is empty when this returns.
/// Without a `drain` from the service, each job reads the setting of this host.
fn execute(
    command: &mut Command,
    limits: Limits,
    checkout: &mut Checkout,
    stop: &OwnedHandle,
    drain: Option<DrainInterval>,
    admit: impl FnOnce() -> Result<()>,
) -> Result<(End, Outcome)> {
    let mut worker = command.stdin(Stdio::piped()).spawn()?;
    let job = job::assign(&worker, limits.bytes)?;
    let (ended, status) = checkout.supervise(|| {
        let ended = (|| {
            admit()?;
            // Cancellation can arrive between Git and a step, or between
            // steps. Check once before unblocking each new worker.
            if job::stopping(stop)? {
                return Ok(End::Stopped);
            }
            let deadline = Instant::now().checked_add(limits.time);
            worker.stdin.take().unwrap().write_all(&[1])?;
            match deadline {
                Some(deadline) => job::wait_for_end_until(&worker, stop, deadline),
                // A recipe may name a time that no clock reaches, which is no limit.
                None if job::wait_for_end(&worker, stop)? => Ok(End::Stopped),
                None => Ok(End::Worker),
            }
        })();
        // Even loss of the reply pipe must not strand the checkout.
        let drain = drain.unwrap_or_else(job::resolve_drain_interval);
        tracing::debug!("job drain looks again after {}s", drain.seconds());
        job.finish_with_interval(drain)?;
        Ok((ended, worker.wait()?))
    })?;
    let end = ended?;
    let (status, code) = match end {
        End::Stopped => (BuildStatus::Stopped, None),
        // The exit code is that of the forced end, and says nothing of the step.
        End::Deadline => (BuildStatus::Fail, None),
        End::Worker if status.success() => (BuildStatus::Pass, status.code()),
        End::Worker => (BuildStatus::Fail, status.code()),
    };
    Ok((end, Outcome { status, code }))
}
