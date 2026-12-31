//! The service manager of Windows, and what else only Windows has.
use super::{
    Manager, Process, REFUSALS, RUNS_ALREADY, SOON, Started, Startup, State, Status, Time, tell,
};
use anyhow::{Context as _, Result, bail, ensure};
use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, ERROR_NOT_ALL_ASSIGNED, ERROR_SERVICE_CANNOT_ACCEPT_CTRL,
    ERROR_SERVICE_NEVER_STARTED, ERROR_SERVICE_NOT_ACTIVE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_DEBUG_NAME,
    SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
};
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, RegCloseKey, RegFlushKey, RegOpenKeyExW,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfigW, CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW,
    QUERY_SERVICE_CONFIGW, QueryServiceConfigW, QueryServiceStatusEx, SC_HANDLE,
    SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_AUTO_START, SERVICE_CHANGE_CONFIG,
    SERVICE_CONTROL_STOP, SERVICE_DEMAND_START, SERVICE_DISABLED, SERVICE_NO_CHANGE,
    SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START,
    SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_PROCESS, SERVICE_STOP,
    SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS, StartServiceW,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
};

// The codes that the shared part has as numbers.
const _: () = {
    use windows_sys::Win32::Foundation::*;
    let [file, path, access, format, disabled, logon, deleted] = REFUSALS;
    assert!(RUNS_ALREADY as u32 == ERROR_SERVICE_ALREADY_RUNNING);
    assert!(file as u32 == ERROR_FILE_NOT_FOUND && path as u32 == ERROR_PATH_NOT_FOUND);
    assert!(access as u32 == ERROR_ACCESS_DENIED && format as u32 == ERROR_BAD_EXE_FORMAT);
    assert!(disabled as u32 == ERROR_SERVICE_DISABLED);
    assert!(logon as u32 == ERROR_SERVICE_LOGON_FAILED);
    assert!(deleted as u32 == ERROR_SERVICE_MARKED_FOR_DELETE);
};

/// The most that `QueryServiceConfigW` gives, in bytes.
const CONFIG_BYTES: usize = 8192;

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

/// Rename over a file, and return once that is on the disk.
pub(super) fn replace(from: &Path, to: &Path) -> Result<()> {
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
    // SAFETY: both names end with a zero and live through the call.
    if unsafe { MoveFileExW(wide(from).as_ptr(), wide(to).as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is this one's own, and is closed once.
        unsafe { CloseServiceHandle(self.0) };
    }
}

pub(super) struct Windows(Handle);

/// Let this process open one of another account. An administrator has this right, but not
/// turned on.
fn debug_privilege() -> Result<()> {
    let mut token = null_mut();
    // SAFETY: the process handle is a constant, and `token` can be written.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token) } == 0 {
        return Err(io::Error::last_os_error()).context("cannot open the own token");
    }
    // SAFETY: the call above gave the handle to this process alone.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut wanted = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Attributes: SE_PRIVILEGE_ENABLED,
            ..Default::default()
        }],
    };
    // SAFETY: the name is a constant with a zero at its end, and the ID can be written.
    if unsafe { LookupPrivilegeValueW(null(), SE_DEBUG_NAME, &mut wanted.Privileges[0].Luid) } == 0
    {
        return Err(io::Error::last_os_error()).context("no debug privilege");
    }
    let token = token.as_raw_handle();
    // SAFETY: the token is open, and the list has the one entry that it counts.
    let done = unsafe { AdjustTokenPrivileges(token, 0, &wanted, 0, null_mut(), null_mut()) };
    // It succeeds also if it gave nothing, and says so only here.
    let error = io::Error::last_os_error();
    ensure!(done != 0, "cannot turn the debug privilege on: {error}");
    let given = error.raw_os_error() != Some(ERROR_NOT_ALL_ASSIGNED as i32);
    ensure!(given, "run this as administrator");
    Ok(())
}

impl Windows {
    pub(super) fn open() -> Result<Self> {
        debug_privilege()?;
        // SAFETY: no name means this host and its one database.
        let manager = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) };
        if manager.is_null() {
            return Err(io::Error::last_os_error()).context("cannot open the service manager");
        }
        Ok(Self(Handle(manager)))
    }

    fn service(&self, name: &str, access: u32) -> Result<Handle> {
        // SAFETY: the manager is open, and the name ends with a zero.
        let service = unsafe { OpenServiceW(self.0.0, wide(name).as_ptr(), access) };
        if service.is_null() {
            let error = io::Error::last_os_error();
            return Err(error).with_context(|| format!("cannot open service {name}"));
        }
        Ok(Handle(service))
    }
}

fn status(service: &Handle) -> Result<SERVICE_STATUS_PROCESS> {
    let mut status = SERVICE_STATUS_PROCESS::default();
    let mut needed = 0;
    // SAFETY: the buffer is a status of the size that is given.
    let done = unsafe {
        QueryServiceStatusEx(
            service.0,
            SC_STATUS_PROCESS_INFO,
            (&raw mut status).cast(),
            size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut needed,
        )
    };
    if done == 0 {
        return Err(io::Error::last_os_error()).context("cannot read the state of a service");
    }
    Ok(status)
}

/// # Safety
/// `text` is null, or ends with a zero.
unsafe fn string(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut length = 0;
    // SAFETY: each place up to the zero can be read.
    let text = unsafe {
        while *text.add(length) != 0 {
            length += 1;
        }
        std::slice::from_raw_parts(text, length)
    };
    String::from_utf16_lossy(text)
}

/// The type of the start, the command line and the account.
fn config(service: &Handle) -> Result<(u32, String, String)> {
    // Of `u64`, so that it is aligned for the structure.
    let mut buffer = [0u64; CONFIG_BYTES / 8];
    let mut needed = 0;
    let config = buffer.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
    // SAFETY: the buffer has the size that is given. Its strings are in it, and are read
    // while it lives.
    unsafe {
        if QueryServiceConfigW(service.0, config, CONFIG_BYTES as u32, &mut needed) == 0 {
            return Err(io::Error::last_os_error()).context("cannot read the setup of a service");
        }
        let config = &*config;
        let command = string(config.lpBinaryPathName);
        let account = string(config.lpServiceStartName);
        Ok((config.dwStartType, command, account))
    }
}

/// The process of a service.
enum Holder {
    /// It has none, or that has ended.
    Gone,
    /// Windows gives an ID, and nothing shows that it is still that of the service.
    Unsure,
    /// Its ID, and a handle that keeps the ID from going to another process.
    Known(u32, OwnedHandle),
}

/// A service and its process, with `access` to it, both of one moment.
///
/// Windows vouches for the ID only while the service runs. An ID that it gives then, once the
/// handle is open, is that of the process which the handle holds. While the service starts or
/// stops, two things have to show that the held process is of the service. The service manager
/// started it: a program that starts itself again, as the tester does for a step, is the parent
/// of that one. And it runs `program`, which only this service has.
fn held(service: &Handle, program: &Path, access: u32) -> Result<(SERVICE_STATUS_PROCESS, Holder)> {
    let mut now = status(service)?;
    // Each round is for a service that changed meanwhile.
    for _ in 0..3 {
        let pid = now.dwProcessId;
        if now.dwCurrentState == SERVICE_STOPPED || pid == 0 {
            return Ok((now, Holder::Gone));
        }
        let process = open(pid, access);
        let before = std::mem::replace(&mut now, status(service)?);
        if (now.dwProcessId, now.dwCurrentState) != (pid, before.dwCurrentState) {
            continue;
        }
        let process = match process {
            Ok(process) => process,
            // No process has this ID.
            Err(e) if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => {
                return Ok((now, Holder::Gone));
            }
            Err(e) => return Err(e).with_context(|| format!("cannot open process {pid}")),
        };
        let known = now.dwCurrentState == SERVICE_RUNNING
            || (runs(&process, program) && of_the_manager(pid)?);
        let holder = match known {
            true => Holder::Known(pid, process),
            false => Holder::Unsure,
        };
        return Ok((now, holder));
    }
    Ok((now, Holder::Unsure))
}

fn runs(process: &OwnedHandle, program: &Path) -> bool {
    image(process).is_ok_and(|image| image.eq_ignore_ascii_case(&program.to_string_lossy()))
}

/// Whether the service manager started the process, which the caller holds. The manager runs
/// as long as Windows does, so its ID goes to no other process.
fn of_the_manager(pid: u32) -> Result<bool> {
    let Some(parent) = parent(pid)? else {
        return Ok(false);
    };
    let mut folder = [0u16; 260];
    // SAFETY: the buffer has the length that is given.
    let length = unsafe { GetSystemDirectoryW(folder.as_mut_ptr(), folder.len() as u32) };
    let folder = folder.get(..length as usize).filter(|f| !f.is_empty());
    let folder = String::from_utf16_lossy(folder.context("no system directory")?);
    // One that has ended is not the manager.
    Ok(open(parent, 0).is_ok_and(|p| runs(&p, &Path::new(&folder).join("services.exe"))))
}

/// The ID of the process that started this one.
fn parent(pid: u32) -> Result<Option<u32>> {
    // SAFETY: it returns an invalid value, or a handle for this process alone.
    let list = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if list == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error()).context("cannot list the processes");
    }
    // SAFETY: the handle is valid and has no other owner.
    let list = unsafe { OwnedHandle::from_raw_handle(list) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: the list is open, and the entry says its size.
    let mut more = unsafe { Process32FirstW(list.as_raw_handle(), &mut entry) };
    while more != 0 {
        if entry.th32ProcessID == pid {
            return Ok(Some(entry.th32ParentProcessID));
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(list.as_raw_handle(), &mut entry) };
    }
    Ok(None)
}

fn open(pid: u32, access: u32) -> io::Result<OwnedHandle> {
    let access = access | PROCESS_QUERY_LIMITED_INFORMATION;
    // SAFETY: it returns null, or a handle for this process alone.
    let process = unsafe { OpenProcess(access, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle is not null and has no other owner.
    Ok(unsafe { OwnedHandle::from_raw_handle(process) })
}

/// The path of the program that a process runs.
fn image(process: &OwnedHandle) -> io::Result<String> {
    let mut path = vec![0u16; 32768];
    let mut length = path.len() as u32;
    let handle = process.as_raw_handle();
    // SAFETY: the handle is open, and the buffer has the length that is given.
    let done = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut length)
    };
    if done == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(String::from_utf16_lossy(&path[..length as usize]))
}

/// From the count of 100 ns since 1601 that the kit gives.
fn time(token: u64) -> Result<Time> {
    const UNIX: u64 = 116_444_736_000_000_000;
    let since = token.checked_sub(UNIX).context("a start before 1970")?;
    let micros = i64::try_from(since / 10)?;
    Time::from_timestamp_micros(micros).context("no time of a start")
}

impl Manager for Windows {
    fn status(&self, name: &str, program: &Path) -> Result<Status> {
        let service = self.service(name, SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG)?;
        let (startup, command, account) = config(&service)?;
        let (now, holder) = held(&service, program, 0)?;
        let state = match now.dwCurrentState {
            SERVICE_STOPPED => State::Stopped,
            SERVICE_START_PENDING => State::Starting,
            SERVICE_RUNNING => State::Running,
            SERVICE_STOP_PENDING => State::Stopping,
            other => bail!("service {name} is in the unknown state {other}"),
        };
        let process = match &holder {
            // The handle in `holder` keeps the ID from another process meanwhile.
            Holder::Known(pid, _) => {
                let began = hgl_ai_kit::windows::start_token(*pid);
                let began = began.with_context(|| format!("cannot read process {pid}"))?;
                Some(Process {
                    pid: *pid,
                    began: time(began)?,
                })
            }
            Holder::Gone | Holder::Unsure => None,
        };
        let clean = [0, ERROR_SERVICE_NEVER_STARTED].contains(&now.dwWin32ExitCode);
        Ok(Status {
            state,
            process,
            failed: state == State::Stopped && !clean,
            startup: match startup {
                SERVICE_AUTO_START => Startup::Boot,
                SERVICE_DEMAND_START => Startup::Demand,
                SERVICE_DISABLED => Startup::Never,
                other => bail!("service {name} has the unknown start type {other}"),
            },
            command,
            account,
            own: now.dwServiceType == SERVICE_WIN32_OWN_PROCESS,
        })
    }

    fn set_startup(&self, name: &str, startup: Startup) -> Result<()> {
        let service = self.service(name, SERVICE_CHANGE_CONFIG)?;
        let startup = match startup {
            Startup::Boot => SERVICE_AUTO_START,
            Startup::Demand => SERVICE_DEMAND_START,
            Startup::Never => SERVICE_DISABLED,
        };
        let same = SERVICE_NO_CHANGE;
        // SAFETY: the service is open, and null keeps each text.
        let done = unsafe {
            ChangeServiceConfigW(
                service.0,
                same,
                startup,
                same,
                null(),
                null(),
                null_mut(),
                null(),
                null(),
                null(),
                null(),
            )
        };
        if done == 0 {
            let error = io::Error::last_os_error();
            return Err(error).with_context(|| format!("cannot set the start of {name}"));
        }
        flush(name).with_context(|| format!("cannot save the start of {name}"))
    }

    fn start(&self, name: &str) -> Result<Started> {
        let service = self.service(name, SERVICE_START)?;
        // SAFETY: the service is open and gets no arguments.
        if unsafe { StartServiceW(service.0, 0, null()) } == 0 {
            let started = Started::of(io::Error::last_os_error());
            return started.with_context(|| format!("cannot start {name}"));
        }
        Ok(Started::Yes)
    }

    fn stop(&self, name: &str) -> Result<()> {
        const LATER: [u32; 2] = [ERROR_SERVICE_NOT_ACTIVE, ERROR_SERVICE_CANNOT_ACCEPT_CTRL];
        let service = self.service(name, SERVICE_STOP)?;
        let mut status = SERVICE_STATUS::default();
        // SAFETY: the service is open, and the status can be written.
        if unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) } == 0 {
            let error = io::Error::last_os_error();
            if !LATER
                .map(|code| Some(code as i32))
                .contains(&error.raw_os_error())
            {
                return Err(error).with_context(|| format!("cannot stop {name}"));
            }
        }
        Ok(())
    }

    fn kill(&self, name: &str, program: &Path) -> Result<()> {
        let service = self.service(name, SERVICE_QUERY_STATUS)?;
        let access = PROCESS_TERMINATE | PROCESS_SYNCHRONIZE;
        // Held from here on, so its ID can go to no other process.
        let (now, holder) = held(&service, program, access)?;
        let process = match holder {
            Holder::Gone => return Ok(()),
            Holder::Unsure => {
                bail!("cannot tell for sure which process {name} has, so none is ended")
            }
            Holder::Known(_, process) => process,
        };
        // One that hangs does not take the word, and has to end all the same.
        if now.dwCurrentState == SERVICE_RUNNING
            && let Err(e) = self.stop(name)
        {
            tell(&format!("{e:#}"));
        }
        // SAFETY: the handle is open with both rights.
        let (killed, error, ended) = unsafe {
            let killed = TerminateProcess(process.as_raw_handle(), 1) != 0;
            let error = io::Error::last_os_error();
            let most = SOON.as_millis() as u32;
            let ended = WaitForSingleObject(process.as_raw_handle(), most);
            (killed, error, ended == WAIT_OBJECT_0)
        };
        // The kill fails for one that is ending by itself.
        ensure!(killed || ended, "cannot end {name}: {error}");
        ensure!(ended, "the process of {name} did not end");
        Ok(())
    }
}

/// The service manager writes to the registry, which Windows saves only some time later.
fn flush(name: &str) -> Result<()> {
    let path = wide(format!(r"SYSTEM\CurrentControlSet\Services\{name}"));
    let mut key = null_mut();
    let known = |code: u32| match code {
        0 => Ok(()),
        code => Err(io::Error::from_raw_os_error(code as i32)),
    };
    // SAFETY: the path ends with a zero, and the key can be written. It is closed once.
    unsafe {
        known(RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            path.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        ))?;
        let saved = known(RegFlushKey(key));
        RegCloseKey(key);
        Ok(saved?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_is_read_in_unix_time() {
        let start = time(134_116_128_000_000_000).unwrap();
        assert_eq!(start.timestamp(), 1_767_139_200);
        assert!(time(1).is_err());
    }

    /// The test program runs itself no service, as a step of the tester is none.
    #[test]
    fn a_process_that_the_service_manager_did_not_start_is_no_service() {
        let pid = std::process::id();
        let own = open(pid, 0).unwrap();
        assert!(runs(&own, &std::env::current_exe().unwrap()));
        assert!(!runs(&own, Path::new(r"C:\other.exe")));
        assert!(parent(pid).unwrap().is_some());
        assert!(!of_the_manager(pid).unwrap());
    }
}
