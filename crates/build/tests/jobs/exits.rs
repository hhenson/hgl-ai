use hgl_ai_test_hub::exit::Exit;

/// Register before signalling to cover immediate exit and reparenting.
pub(super) fn wait(root: &std::path::Path, kill: bool) {
    let children = super::live(root);
    if children.is_empty() {
        return;
    }
    let mut exits = Vec::new();
    for (pid, _) in &children {
        match Exit::listen(*pid) {
            Ok(fd) => exits.push(fd),
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {}
            Err(e) => panic!("registering exit of {pid}: {e}"),
        }
    }
    if kill {
        for (pid, _) in children {
            if let Ok(proc) = hgl_ai_cap::procs::Process::open(pid) {
                let _ = proc.signal(libc::SIGKILL);
            }
        }
    }
    for exit in exits {
        exit.wait();
    }
    let left = super::live(root);
    if !left.is_empty() && !std::thread::panicking() {
        panic!("live remote commands: {left:?}");
    }
}
