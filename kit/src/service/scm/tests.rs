use super::*;
use crate::Check;
use crate::service::ready::{Ready, Target};
use futures::FutureExt;
use std::sync::Mutex;

#[test]
fn healthy_standby_reports_running_then_drains_exactly_once() {
    let (tx, rx) = std::sync::mpsc::channel();
    let (host, stop) = Host::start(Box::new(move |s| {
        tx.send(*s).unwrap();
        Ok(())
    }))
    .unwrap();
    let start = rx.try_recv().unwrap();
    assert_eq!(start.dwServiceType, SERVICE_WIN32_OWN_PROCESS);
    assert_eq!(start.dwCurrentState, SERVICE_START_PENDING);
    assert_eq!(start.dwControlsAccepted, 0);
    assert!(start.dwCheckPoint > 0 && start.dwWaitHint > 0);

    let host = Arc::new(Mutex::new(host));
    let now = chrono::DateTime::UNIX_EPOCH;
    let mut ready = Ready::new(Target::Scm(host.clone()), None, now);
    assert!(!ready.tell(&[Check::fail("root", "missing", "create")], now));
    assert!(rx.try_recv().is_err());
    assert!(ready.tell(&[Check::ok("standby", "waiting")], ready.again));
    let running = rx.try_recv().unwrap();
    assert_eq!(running.dwCurrentState, SERVICE_RUNNING);
    assert_eq!(
        running.dwControlsAccepted,
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_PRESHUTDOWN
    );
    assert_eq!((running.dwCheckPoint, running.dwWaitHint), (0, 0));

    let mut host = host.lock().unwrap();
    assert_eq!(host.control(SERVICE_CONTROL_INTERROGATE), 0);
    assert_eq!(
        host.control(SERVICE_CONTROL_PAUSE),
        ERROR_CALL_NOT_IMPLEMENTED
    );
    assert!(stop.recv().now_or_never().is_none());
    assert_eq!(host.control(SERVICE_CONTROL_PRESHUTDOWN), 0);
    assert_eq!(stop.recv().now_or_never(), Some(()));
    assert_eq!(host.control(SERVICE_CONTROL_STOP), 0);
    assert!(stop.recv().now_or_never().is_none());
    let drain = rx.try_recv().unwrap();
    assert_eq!(drain.dwCurrentState, SERVICE_STOP_PENDING);
    assert_eq!(drain.dwControlsAccepted, 0);
    assert!(drain.dwCheckPoint > 0 && drain.dwWaitHint > 0);
    host.progress().unwrap();
    assert!(rx.try_recv().unwrap().dwCheckPoint > drain.dwCheckPoint);
    host.finish(true).unwrap();
    let end = rx.try_recv().unwrap();
    assert_eq!(end.dwCurrentState, SERVICE_STOPPED);
    assert_eq!(
        (end.dwWin32ExitCode, end.dwCheckPoint, end.dwWaitHint),
        (0, 0, 0)
    );
    host.finish(false).unwrap();
    host.running().unwrap();
    host.progress().unwrap();
    host.control(SERVICE_CONTROL_STOP);
    assert!(rx.try_recv().is_err());
}

#[test]
fn startup_error_lost_runner_and_failed_drain_all_request_recovery() {
    for (running, drain, success) in [
        (false, false, false),
        (true, false, true),
        (true, true, false),
    ] {
        let (mut host, _) = Host::start(Box::new(|_| Ok(()))).unwrap();
        if running {
            host.running().unwrap();
        }
        if drain {
            host.control(SERVICE_CONTROL_STOP);
        }
        host.finish(success).unwrap();
        assert_eq!(host.status.dwCurrentState, SERVICE_STOPPED);
        assert_eq!(host.status.dwWin32ExitCode, ERROR_SERVICE_SPECIFIC_ERROR);
        assert_ne!(host.status.dwServiceSpecificExitCode, 0);
    }
}

#[test]
fn failed_ready_retries_and_failed_stop_report_still_signals_once() {
    let fail = std::sync::atomic::AtomicBool::new(true);
    let (mut host, stop) = Host::start(Box::new(move |s| {
        if s.dwCurrentState == SERVICE_STOP_PENDING
            || (s.dwCurrentState == SERVICE_RUNNING
                && fail.swap(false, std::sync::atomic::Ordering::Relaxed))
        {
            return Err(io::Error::from_raw_os_error(5));
        }
        Ok(())
    }))
    .unwrap();
    assert!(host.running().is_err());
    assert_eq!(host.status.dwCurrentState, SERVICE_START_PENDING);
    host.running().unwrap();
    assert_eq!(host.control(SERVICE_CONTROL_STOP), 5);
    assert_eq!(stop.recv().now_or_never(), Some(()));
    host.control(SERVICE_CONTROL_STOP);
    assert!(stop.recv().now_or_never().is_none());
}
