//! Run the owning program in place, preserving its streams, signals and exit status.

mod worker_client;

use std::io::{self, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::Command;

use hgl_ai_kit::command::{EXIT_FAIL, EXIT_OK, raw_stdout};

#[cfg(feature = "integration")]
const CLOSED_WRITER_PROBE_ARG: &str = "__test-closed-writer";

/// Write once to a pipe whose read end is already closed: the process must see
/// `BrokenPipe` rather than die from SIGPIPE. The probe creates both ends itself
/// so no concurrently forked process can hold the read end open (hgl-ai#1772).
#[cfg(feature = "integration")]
fn closed_writer_probe() -> i32 {
    use std::os::fd::FromRawFd as _;

    let mut pipe = [0; 2];
    // SAFETY: pipe initializes two new file descriptors on success.
    if unsafe { libc::pipe(pipe.as_mut_ptr()) } != 0 {
        eprintln!("closed writer probe: pipe: {}", io::Error::last_os_error());
        return 1;
    }
    // SAFETY: pipe[0] is an open read descriptor owned by this process.
    if unsafe { libc::close(pipe[0]) } != 0 {
        eprintln!("closed writer probe: close: {}", io::Error::last_os_error());
        return 1;
    }
    // SAFETY: pipe[1] is an open write descriptor owned by this process.
    let mut writer = unsafe { std::fs::File::from_raw_fd(pipe[1]) };
    match writer.write_all(b"probe") {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => 0,
        Ok(()) => {
            eprintln!("closed writer probe: write succeeded with no reader");
            1
        }
        Err(e) => {
            eprintln!(
                "closed writer probe: write failed: {e} (raw {:?})",
                e.raw_os_error()
            );
            1
        }
    }
}

fn install_root() -> io::Result<PathBuf> {
    if let Some(root) = std::env::var_os("HGL_AI_ROOT") {
        return Ok(root.into());
    }
    let mut root = std::env::current_exe()?;
    if !root.pop() || !root.pop() {
        return Err(io::Error::other("cannot locate install root"));
    }
    Ok(root)
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    #[cfg(feature = "integration")]
    if args
        .first()
        .is_some_and(|arg| arg == CLOSED_WRITER_PROBE_ARG)
    {
        std::process::exit(closed_writer_probe());
    }
    let root = install_root().unwrap_or_else(|e| {
        let _ = writeln!(io::stderr(), "hgl-ai: {e}");
        std::process::exit(EXIT_FAIL);
    });
    let reply = match hgl_ai_cli::dispatch(&root, &args, |run| {
        let installed = root.join(run.program);
        let mut command = worker_client::command(&root, run.unit, run.group, &installed)
            .unwrap_or_else(|| Command::new(&installed));
        Err(command.args(run.argv).exec())
    }) {
        Ok(reply) => reply,
        Err(e) => {
            let code = e.exit_code();
            let _ = e.print();
            std::process::exit(code);
        }
    };
    if !reply.stdout.is_empty() {
        if reply.code == EXIT_OK {
            hgl_ai_kit::println!("{}", reply.stdout);
        } else {
            // A closed reader must preserve the failure.
            let _ = writeln!(raw_stdout(), "{}", reply.stdout);
        }
    }
    if !reply.stderr.is_empty() {
        let _ = writeln!(io::stderr(), "{}", reply.stderr);
    }
    std::process::exit(reply.code);
}
