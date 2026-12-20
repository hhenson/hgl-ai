/// The terminal itself, `/dev/tty`: this process's, never one under `sudo`.
use std::io::{self, BufRead as _, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd as _;
use std::sync::atomic::{AtomicI32, Ordering};

/// The terminal whose settings [`SAVED`] holds, while echo is off; else -1.
static TTY: AtomicI32 = AtomicI32::new(-1);
static mut SAVED: MaybeUninit<libc::termios> = MaybeUninit::uninit();
const SIGNALS: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

/// A signal at the prompt: echo back on, then die of it as before.
extern "C" fn restore_and_reraise(sig: libc::c_int) {
    let fd = TTY.swap(-1, Ordering::SeqCst);
    // SAFETY: async-signal-safe calls only; `SAVED` was written before `TTY` was set.
    unsafe {
        if fd >= 0 {
            libc::tcsetattr(fd, libc::TCSANOW, (&raw const SAVED).cast());
        }
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

/// Prompt on the terminal and read one line without echo. `None` without a
/// terminal. Echo comes back on however the read ends, a signal included.
pub fn read_secret(prompt: &str) -> io::Result<Option<String>> {
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
    else {
        return Ok(None);
    };
    let fd = file.as_raw_fd();
    let mut saved = MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `fd` is open; tcgetattr fills `saved` on success.
    if unsafe { libc::tcgetattr(fd, saved.as_mut_ptr()) } != 0 {
        return Ok(None);
    }
    // SAFETY: initialised by tcgetattr above.
    let saved = unsafe { saved.assume_init() };
    let mut quiet = saved;
    quiet.c_lflag &= !(libc::ECHO | libc::ECHOE | libc::ECHOK);
    quiet.c_lflag |= libc::ECHONL;
    let mut old: [MaybeUninit<libc::sigaction>; SIGNALS.len()] =
        [const { MaybeUninit::uninit() }; SIGNALS.len()];
    // SAFETY: one prompt at a time (the installer is single-threaded here); the
    // handler reads `SAVED` only once `TTY` is set, after this write.
    unsafe {
        (&raw mut SAVED).write(MaybeUninit::new(saved));
        TTY.store(fd, Ordering::SeqCst);
        let mut act: libc::sigaction = std::mem::zeroed();
        act.sa_sigaction = restore_and_reraise as *const () as libc::sighandler_t;
        libc::sigemptyset(&mut act.sa_mask);
        for (sig, o) in SIGNALS.iter().zip(old.iter_mut()) {
            libc::sigaction(*sig, &act, o.as_mut_ptr());
        }
    }
    let read = (|| {
        // Echo off before the prompt shows: what is typed after it is never shown.
        // SAFETY: `fd` is open and `quiet` a valid copy of its settings.
        if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &quiet) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut w = &file;
        w.write_all(prompt.as_bytes())?;
        w.flush()?;
        let mut line = String::new();
        io::BufReader::new(&file).read_line(&mut line)?;
        Ok(line)
    })();
    // SAFETY: restores what was saved; the old handlers were filled by sigaction.
    unsafe {
        if TTY.swap(-1, Ordering::SeqCst) >= 0 {
            libc::tcsetattr(fd, libc::TCSANOW, &saved);
        }
        for (sig, o) in SIGNALS.iter().zip(old.iter()) {
            libc::sigaction(*sig, o.as_ptr(), std::ptr::null_mut());
        }
    }
    let line = read?;
    Ok(Some(line.trim_end_matches(['\n', '\r']).to_string()))
}
