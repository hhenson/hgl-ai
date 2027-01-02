use super::*;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Mutex, PoisonError};
use windows_sys::Win32::Foundation::ERROR_SERVICE_NOT_ACTIVE;
use windows_sys::Win32::System::EventLog::{
    DeregisterEventSource, EVENTLOG_ERROR_TYPE, RegisterEventSourceW, ReportEventW,
};

enum Run {
    Ordinary(fn(Stop) -> anyhow::Result<()>),
    WithExit(fn(Stop) -> anyhow::Result<Exit>),
}

static RUN: OnceLock<Run> = OnceLock::new();
static HOST: OnceLock<Arc<Mutex<Host>>> = OnceLock::new();

pub(in crate::service) fn host() -> Option<Arc<Mutex<Host>>> {
    HOST.get().cloned()
}

/// Call once from the main thread in SCM mode, before creating the runtime.
/// Run the worker on the service thread and finish its cleanup before returning.
/// The dispatch result concerns the dispatcher itself. SCM receives the worker's
/// result in SERVICE_STOPPED.
pub fn dispatch(run: fn(Stop) -> anyhow::Result<()>) -> io::Result<()> {
    start(Run::Ordinary(run))
}

/// Like [`dispatch`], with an explicit clean exit for a retired slot at startup.
pub fn dispatch_with_exit(run: fn(Stop) -> anyhow::Result<Exit>) -> io::Result<()> {
    start(Run::WithExit(run))
}

fn start(run: Run) -> io::Result<()> {
    RUN.set(run).map_err(|_| io::ErrorKind::AlreadyExists)?;
    // SCM ignores the name for OWN_PROCESS but requires a non-null entry.
    let mut name = [0u16];
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the terminated table and name live until dispatch returns.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Report an actual startup or drain milestone. Never tick on a timer.
pub fn progress() -> io::Result<()> {
    if let Some(host) = HOST.get() {
        host.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .progress()?;
    }
    Ok(())
}

unsafe extern "system" fn control(code: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    let Some(host) = HOST.get() else {
        return ERROR_SERVICE_NOT_ACTIVE;
    };
    host.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .control(code)
}

unsafe extern "system" fn main(argc: u32, argv: *mut *mut u16) {
    if argc == 0 || argv.is_null() {
        std::process::exit(1);
    }
    // SAFETY: SCM supplies the service name as argv[0]. The callback uses
    // process-lifetime state and no borrowed context.
    let handle = unsafe { RegisterServiceCtrlHandlerExW(*argv, Some(control), ptr::null()) };
    if handle.is_null() {
        std::process::exit(1);
    }
    // Opaque handle shared between the dispatcher and service threads.
    let handle = handle.expose_provenance();
    let report = Box::new(move |status: &SERVICE_STATUS| {
        // SAFETY: Host serializes reports and uses the handle only up to and
        // including the single STOPPED report. The status lives through the call.
        if unsafe { SetServiceStatus(ptr::with_exposed_provenance_mut(handle), status) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    });
    let Ok((state, stop)) = Host::start(report, crate::settings::process_path().ok()) else {
        std::process::exit(1);
    };
    let host = Arc::new(Mutex::new(state));
    if HOST.set(host.clone()).is_err() {
        std::process::exit(1);
    }
    let result = match RUN.get().expect("dispatcher registered") {
        Run::Ordinary(run) => run(stop).map(|()| Exit::Returned),
        Run::WithExit(run) => run(stop),
    };
    let exit = worker_exit(result, |line| {
        let message: Vec<u16> = line.encode_utf16().chain([0]).collect();
        let strings = [message.as_ptr()];
        // SAFETY: SCM keeps argv[0] valid through this callback. The terminated
        // message and pointer array live through the synchronous report.
        unsafe {
            let source = RegisterEventSourceW(ptr::null(), *argv);
            if !source.is_null() {
                ReportEventW(
                    source,
                    EVENTLOG_ERROR_TYPE,
                    0,
                    0,
                    ptr::null_mut(),
                    1,
                    0,
                    strings.as_ptr(),
                    ptr::null(),
                );
                DeregisterEventSource(source);
            }
        }
    });
    if host
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .finish(exit)
        .is_err()
    {
        // No retry of STOPPED. Let SCM observe a failed process.
        std::process::exit(1);
    }
}
