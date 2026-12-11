//! Process-wide stdout policy: a closed reader exits successfully without changing SIGPIPE.

use std::io::{self, Write};

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        $crate::print_result(write!($crate::stdout(), $($arg)*));
    }};
}

#[macro_export]
macro_rules! println {
    () => {{
        use std::io::Write as _;
        $crate::print_result(writeln!($crate::stdout()));
    }};
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        $crate::print_result(writeln!($crate::stdout(), $($arg)*));
    }};
}

pub struct Stdout(io::Stdout);

impl Stdout {
    pub fn lock(&self) -> StdoutLock {
        StdoutLock(self.0.lock())
    }
}

impl Write for Stdout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        stdout_result(self.0.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        stdout_result(self.0.flush())
    }
}

pub struct StdoutLock(io::StdoutLock<'static>);

impl Write for StdoutLock {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        stdout_result(self.0.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        stdout_result(self.0.flush())
    }
}

pub fn stdout() -> Stdout {
    Stdout(io::stdout())
}

/// Stdout without the quiet-exit adapter, for callers that must clean up before exiting.
pub fn raw_stdout() -> io::Stdout {
    io::stdout()
}

fn stdout_result<T>(result: io::Result<T>) -> io::Result<T> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => std::process::exit(0),
        result => result,
    }
}

#[doc(hidden)]
pub fn print_result(result: io::Result<()>) {
    result.unwrap_or_else(|e| panic!("failed printing to stdout: {e}"));
}
