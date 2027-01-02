use super::*;
use crate::Check;
use crate::service::ready::{Ready, Target};
use futures::FutureExt;
use std::sync::Mutex;

#[test]
fn worker_diagnostics_redact_before_reporting() {
    let failure = anyhow::anyhow!("password=pretend-value\nfailed");
    assert_eq!(
        worker_exit(Err(failure), |line| {
            assert!(!line.contains("pretend-value"));
            assert!(!line.contains('\n'));
        }),
        None
    );
    assert_eq!(
        worker_exit(Ok(Exit::Returned), |_| panic!("successful worker")),
        Some(Exit::Returned)
    );
}

#[test]
fn a_worker_failure_reports_its_chain_once_before_stopped() {
    let (tx, rx) = std::sync::mpsc::channel();
    let status = tx.clone();
    let (mut host, _) = Host::start(
        Box::new(move |s| {
            if s.dwCurrentState == SERVICE_STOPPED {
                status.send("stopped".to_owned()).unwrap();
            }
            Ok(())
        }),
        None,
    )
    .unwrap();
    let failure = anyhow::anyhow!("missing field").context("loading settings");
    let exit = worker_exit(Err(failure), |line| tx.send(line.to_owned()).unwrap());
    assert_eq!(exit, None);
    host.finish(exit).unwrap();
    assert_eq!(
        rx.try_iter().collect::<Vec<_>>(),
        ["loading settings: missing field", "stopped"]
    );
}

#[test]
fn healthy_standby_reports_running_then_drains_exactly_once() {
    let (tx, rx) = std::sync::mpsc::channel();
    let (host, stop) = Host::start(
        Box::new(move |s| {
            tx.send(*s).unwrap();
            Ok(())
        }),
        None,
    )
    .unwrap();
    let start = rx.try_recv().unwrap();
    assert_eq!(start.dwServiceType, SERVICE_WIN32_OWN_PROCESS);
    assert_eq!(start.dwCurrentState, SERVICE_START_PENDING);
    assert_eq!(start.dwControlsAccepted, 0);
    assert!(start.dwCheckPoint > 0);
    assert_eq!(start.dwWaitHint, 90_000);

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
    assert!(drain.dwCheckPoint > 0);
    assert_eq!(drain.dwWaitHint, 60_000);
    host.progress().unwrap();
    assert!(rx.try_recv().unwrap().dwCheckPoint > drain.dwCheckPoint);
    host.finish(Some(Exit::Returned)).unwrap();
    let end = rx.try_recv().unwrap();
    assert_eq!(end.dwCurrentState, SERVICE_STOPPED);
    assert_eq!(
        (end.dwWin32ExitCode, end.dwCheckPoint, end.dwWaitHint),
        (0, 0, 0)
    );
    host.finish(None).unwrap();
    host.running().unwrap();
    host.progress().unwrap();
    host.control(SERVICE_CONTROL_STOP);
    assert!(rx.try_recv().is_err());
}

#[test]
fn only_explicit_retirement_ends_startup_cleanly() {
    for (exit, code) in [
        (Exit::Retired, NO_ERROR),
        (Exit::Returned, ERROR_SERVICE_SPECIFIC_ERROR),
    ] {
        let (tx, rx) = std::sync::mpsc::channel();
        let (mut host, _) = Host::start(
            Box::new(move |s| {
                tx.send(*s).unwrap();
                Ok(())
            }),
            None,
        )
        .unwrap();
        let exit = worker_exit(Ok(exit), |_| panic!("unexpected diagnostic"));
        host.finish(exit).unwrap();
        host.finish(None).unwrap();
        assert_eq!(rx.try_recv().unwrap().dwCurrentState, SERVICE_START_PENDING);
        let end = rx.try_recv().unwrap();
        assert_eq!(end.dwCurrentState, SERVICE_STOPPED);
        assert_eq!(end.dwWin32ExitCode, code);
        assert_eq!(end.dwServiceSpecificExitCode, u32::from(code != NO_ERROR));
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn startup_error_lost_runner_and_failed_drain_all_request_recovery() {
    for (running, drain, exit) in [
        (false, false, None),
        (true, false, Some(Exit::Returned)),
        (true, false, Some(Exit::Retired)),
        (true, true, None),
    ] {
        let (tx, rx) = std::sync::mpsc::channel();
        let (mut host, _) = Host::start(
            Box::new(move |s| {
                if s.dwCurrentState == SERVICE_STOPPED {
                    tx.send(*s).unwrap();
                }
                Ok(())
            }),
            None,
        )
        .unwrap();
        if running {
            host.running().unwrap();
        }
        if drain {
            host.control(SERVICE_CONTROL_STOP);
        }
        host.finish(exit).unwrap();
        host.finish(exit).unwrap();
        let end = rx.try_recv().unwrap();
        assert_eq!(end.dwWin32ExitCode, ERROR_SERVICE_SPECIFIC_ERROR);
        assert_ne!(end.dwServiceSpecificExitCode, 0);
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn failed_terminal_report_propagates_and_never_reuses_the_handle() {
    let (tx, rx) = std::sync::mpsc::channel();
    let (mut host, _) = Host::start(
        Box::new(move |s| {
            tx.send(s.dwCurrentState).unwrap();
            if s.dwCurrentState == SERVICE_STOPPED {
                return Err(io::Error::from_raw_os_error(6));
            }
            Ok(())
        }),
        None,
    )
    .unwrap();
    assert_eq!(host.finish(None).unwrap_err().raw_os_error(), Some(6));
    host.finish(None).unwrap();
    host.progress().unwrap();
    assert_eq!(
        rx.try_iter().collect::<Vec<_>>(),
        [SERVICE_START_PENDING, SERVICE_STOPPED]
    );
}

#[test]
fn failed_ready_retries_and_failed_stop_report_still_acknowledges_and_signals_once() {
    for code in [SERVICE_CONTROL_STOP, SERVICE_CONTROL_PRESHUTDOWN] {
        let fail = std::sync::atomic::AtomicBool::new(true);
        let (mut host, stop) = Host::start(
            Box::new(move |s| {
                if s.dwCurrentState == SERVICE_STOP_PENDING
                    || (s.dwCurrentState == SERVICE_RUNNING
                        && fail.swap(false, std::sync::atomic::Ordering::Relaxed))
                {
                    return Err(io::Error::from_raw_os_error(5));
                }
                Ok(())
            }),
            None,
        )
        .unwrap();
        assert!(host.running().is_err());
        assert_eq!(host.status.dwCurrentState, SERVICE_START_PENDING);
        host.running().unwrap();
        assert_eq!(host.control(code), NO_ERROR);
        assert_eq!(stop.recv().now_or_never(), Some(()));
        assert_eq!(stop.0.report_error.get().unwrap().raw_os_error(), Some(5));
        assert_eq!(host.control(code), NO_ERROR);
        assert!(stop.recv().now_or_never().is_none());
    }
}

#[test]
fn configured_hints_survive_progress_and_host_file_removal() {
    let dir = crate::testing::hub_process::OwnedDir::new("kit-scm-hints").unwrap();
    let path = dir.path().join("host.toml");
    std::fs::write(
        &path,
        "[kit]\nscm_start_hint = '2m'\nscm_stop_hint = '3h'\n",
    )
    .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let (mut host, _) = Host::start(
        Box::new(move |s| {
            tx.send(s.dwWaitHint).unwrap();
            Ok(())
        }),
        Some(path.clone()),
    )
    .unwrap();
    std::fs::remove_file(path).unwrap();
    host.progress().unwrap();
    host.running().unwrap();
    assert_eq!(host.control(SERVICE_CONTROL_STOP), NO_ERROR);
    host.progress().unwrap();
    host.finish(Some(Exit::Returned)).unwrap();
    assert_eq!(
        rx.try_iter().collect::<Vec<_>>(),
        [120_000, 120_000, 0, 10_800_000, 10_800_000, 0]
    );
}
