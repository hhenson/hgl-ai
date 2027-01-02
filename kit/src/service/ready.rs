//! `READY=1` to the service manager that started this process, by v2's `notify_ready`
//! (`crates/hgl-ai/src/cmd/bridge.rs`): once the service takes its requests and no check
//! of its health fails. A Windows service reports running at the same point.
//!
//! setting Every ready_every: 5s | file | rules: fallback for kit.ready_every

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::clock::Clock;
use crate::settings::{self, Every};
use crate::way::{Check, Level};

const SOCKET: &str = "NOTIFY_SOCKET";

/// Seconds until health is asked again, where the host file does not say.
const DEFAULT: u64 = 5;

/// The most: systemd gives a start 90 seconds by default.
const MOST: u64 = 60;

static OF_PROCESS: OnceLock<Option<OsString>> = OnceLock::new();

/// The socket of this process, read once.
fn socket() -> Option<OsString> {
    let read = || std::env::var_os(SOCKET).filter(|s| !s.is_empty());
    OF_PROCESS.get_or_init(read).clone()
}

pub(super) enum Target {
    Socket(OsString),
    #[cfg(any(windows, test))]
    Scm(Arc<Mutex<super::scm::Host>>),
}

pub(super) fn target() -> Option<Target> {
    #[cfg(windows)]
    if let Some(host) = super::scm::host() {
        return Some(Target::Scm(host));
    }
    socket().map(Target::Socket)
}

impl Target {
    fn send(&self) -> std::io::Result<()> {
        match self {
            Self::Socket(name) => send(name),
            #[cfg(any(windows, test))]
            Self::Scm(host) => host
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .running(),
        }
    }
}

/// Keep the service manager's socket out of an environment for children.
pub(crate) fn omit_socket(env: &mut std::collections::BTreeMap<OsString, OsString>) {
    let _ = socket();
    env.remove(OsStr::new(SOCKET));
}

/// Save the service manager's socket and remove it from the process environment.
/// Call this first in a custom `main` that uses [crate::command::parse_process].
///
/// # Safety
/// Call before starting any other thread, as required by [std::env::remove_var].
pub unsafe fn take_socket() {
    let _ = socket();
    if std::env::var_os(SOCKET).is_some() {
        // SAFETY: the caller guarantees single-threaded startup.
        unsafe { std::env::remove_var(SOCKET) };
    }
}

/// For a program that runs without a [`Service`](super::Service), such as an agent: call
/// this once it does its work. It ends when the notice is sent, and at once where there is
/// nobody to tell. A notice that cannot be sent is logged and tried again every
/// `ready_every`, so run it beside the work.
pub async fn tell_ready(clock: &dyn Clock) {
    if let Some(socket) = socket() {
        let file = settings::process_path().ok();
        until_told(Ready::new(Target::Socket(socket), file, clock.now()), clock).await;
    }
}

async fn until_told(mut ready: Ready, clock: &dyn Clock) {
    while !ready.tell(&[], clock.now()) {
        clock.until(ready.again).await;
    }
}

/// Why the notice is not sent, once it was tried; for `health`.
#[derive(Clone, Default)]
pub(super) struct Trouble(Arc<Mutex<Option<String>>>);

impl Trouble {
    /// Logged as it changes, not at each try.
    fn set(&self, now: Option<String>) {
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if *last != now {
            match &now {
                Some(why) => tracing::warn!(%why, "ready"),
                None => tracing::info!("ready: nothing holds the notice up"),
            }
            *last = now;
        }
    }

    /// A warning, so that it never holds the notice up itself.
    pub(super) fn check(&self) -> Option<Check> {
        let why = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let fix = "mend the failing checks, or [kit] ready_every of the host file";
        why.as_ref().map(|why| Check::warn("ready", why, fix))
    }
}

/// The notice that is still to be sent.
pub(super) struct Ready {
    target: Target,
    every: Every,
    /// When health is asked next, on the hub's clock.
    pub(super) again: crate::Time,
    pub(super) trouble: Trouble,
}

impl Ready {
    pub(super) fn new(target: Target, file: Option<PathBuf>, now: crate::Time) -> Self {
        Self::with_timing(target, file, now, crate::settings::Timing::default())
    }

    pub(super) fn with_timing(
        target: Target,
        file: Option<PathBuf>,
        now: crate::Time,
        timing: crate::settings::Timing,
    ) -> Self {
        Self {
            target,
            every: Every::new(file, "ready_every", DEFAULT, MOST).with_timing(timing),
            again: now,
            trouble: Trouble::default(),
        }
    }

    /// Send the notice where no check fails. `false`: not sent, and tried again.
    pub(super) fn tell(&mut self, checks: &[Check], now: crate::Time) -> bool {
        let failing: Vec<_> = checks
            .iter()
            .filter(|c| c.level == Level::Fail)
            .map(|c| c.name.as_str())
            .collect();
        let why = match failing.is_empty() {
            true => match self.target.send() {
                Ok(()) => {
                    self.trouble.set(None);
                    tracing::info!("ready: the service manager is told");
                    return true;
                }
                Err(e) => format!("the service manager cannot be told: {e}"),
            },
            false => format!("not ready, as these fail: {}", failing.join(", ")),
        };
        let refused = self.every.reread();
        let every = i64::try_from(self.every.secs).expect("at most MOST");
        self.again = now + chrono::Duration::seconds(every);
        let why = match refused {
            Some(refused) => format!("{why}; {refused}"),
            None => format!("{why}; tried again every {every}s"),
        };
        self.trouble.set(Some(why));
        false
    }
}

/// It never waits: a full socket is an error, and the notice is tried again.
#[cfg(target_os = "linux")]
fn send(socket: &OsStr) -> std::io::Result<()> {
    use std::os::linux::net::SocketAddrExt as _;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::net::{SocketAddr, UnixDatagram};

    let to = match socket.as_bytes().strip_prefix(b"@") {
        Some(name) => SocketAddr::from_abstract_name(name)?,
        None => SocketAddr::from_pathname(socket)?,
    };
    let from = UnixDatagram::unbound()?;
    from.set_nonblocking(true)?;
    from.send_to_addr(b"READY=1", &to).map(drop)
}

#[cfg(not(target_os = "linux"))]
fn send(_: &OsStr) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixDatagram;

    use super::*;

    /// systemd's own socket is a path; the other tests use an abstract name.
    #[test]
    fn a_socket_by_its_path_is_told() {
        let dir = crate::testing::hub_process::OwnedDir::new("kit-ready").unwrap();
        // By a descriptor of the directory: a socket's address holds about 100 bytes.
        let open = std::fs::File::open(dir.path()).unwrap();
        let name = format!("/proc/self/fd/{}/notify", open.as_raw_fd());
        let manager = UnixDatagram::bind(&name).unwrap();
        send(name.as_ref()).unwrap();
        let mut buf = [0; 64];
        let n = manager.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");
    }

    #[tokio::test]
    async fn a_program_without_a_service_tells_once_the_socket_is_there() {
        let dir = crate::testing::hub_process::OwnedDir::new("kit-ready").unwrap();
        let open = std::fs::File::open(dir.path()).unwrap();
        let name = format!("/proc/self/fd/{}/notify", open.as_raw_fd());
        let clock = crate::clock::ScriptedClock::new(chrono::DateTime::UNIX_EPOCH);
        let ready = Ready::new(Target::Socket(name.clone().into()), None, clock.now());
        let mut telling = std::pin::pin!(until_told(ready, &clock));
        assert!(futures::poll!(telling.as_mut()).is_pending());
        let manager = UnixDatagram::bind(&name).unwrap();
        manager.set_nonblocking(true).unwrap();
        assert!(futures::poll!(telling.as_mut()).is_pending());
        clock.advance(chrono::Duration::seconds(DEFAULT as i64));
        telling.await;
        let mut buf = [0; 64];
        let n = manager.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");
        assert!(manager.recv(&mut buf).is_err(), "told once");
    }
}
