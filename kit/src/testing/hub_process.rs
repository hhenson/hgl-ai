//! A real `nats-server` for a unit's integration tier.
//!
//! Binds ephemeral ports (`-p -1` / `port: -1`) and reads them from the server's own
//! log, instead of probing `127.0.0.1:0` and releasing the socket before spawning, preventing the
//! port-steal race tracked in `hgl-ai#196`.
//!
//! `crates/test-hub/src/lib.rs` (`TestHub`, `HubOptions`, `nats_server`, `on_path`),
//! moved. Not carried: the shared token's `--auth`, with the credential's `Token`; the
//! aliases `builder` and `restart_same_port`; `exit.rs` and `signal.rs`, which stay with
//! the v2 tests that use them. Its scratch directory is [`OwnedDir`], under `TMPDIR`, in
//! place of `tempfile`'s, which the kit's lock does not hold. A unit's hub with the
//! layout applied is [`crate::testing::layout::LaidOut`].

use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// A scratch directory under `TMPDIR`, removed with what it holds when dropped.
#[derive(Debug)]
pub struct OwnedDir(PathBuf);

impl OwnedDir {
    /// A new directory `<prefix>-<id>` under `TMPDIR`.
    pub fn new(prefix: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", crate::hub::new_id()));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for OwnedDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

/// Hang guards only: a start or a graceful stop waits on the child's own events.
const START_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(unix)]
const STOP_GUARD: Duration = Duration::from_secs(5);
/// How long a readiness attempt waits to connect and to read the NATS greeting.
const GREETING_TIMEOUT: Duration = Duration::from_secs(1);
/// A NATS `INFO` line is far smaller; the cap only bounds a peer that never ends it.
const GREETING_MAX_BYTES: u64 = 64 * 1024;

/// Locate `name` on `PATH` as a regular file.
pub fn on_path(name: &str) -> Option<PathBuf> {
    on_path_in(std::env::var_os("PATH").as_deref(), name)
}

fn on_path_in(path: Option<&OsStr>, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path?)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Resolve `nats-server` on `PATH`.
///
/// In the integration tier (`require == true`), a missing `nats-server` panics.
/// In the unit tier (`require == false`), it prints a skip notice and returns `None`.
pub fn nats_server(require: bool) -> Option<PathBuf> {
    let bin = nats_server_in(std::env::var_os("PATH").as_deref(), require);
    if bin.is_none() {
        eprintln!("skipped: nats-server is not on PATH");
    }
    bin
}

fn nats_server_in(path: Option<&OsStr>, require: bool) -> Option<PathBuf> {
    if let Some(bin) = on_path_in(path, "nats-server") {
        return Some(bin);
    }
    if require {
        panic!("nats-server is required on PATH in the integration tier");
    }
    None
}

#[derive(Debug, Clone)]
enum LaunchMode {
    Flags {
        store_dir: Option<PathBuf>,
        conf_snippet: Option<String>,
    },
    Conf {
        template: String,
    },
}

/// Configuration for launching a [`TestHub`].
#[derive(Debug, Clone)]
pub struct HubOptions {
    mode: LaunchMode,
    dir: Option<PathBuf>,
    ports_dir: Option<PathBuf>,
    conf_path: Option<PathBuf>,
    require: bool,
}

impl Default for HubOptions {
    fn default() -> Self {
        Self::flags()
    }
}

impl HubOptions {
    /// Launch `nats-server -js -a 127.0.0.1 -p -1` with JetStream enabled.
    pub fn flags() -> Self {
        Self {
            mode: LaunchMode::Flags {
                store_dir: None,
                conf_snippet: None,
            },
            dir: None,
            ports_dir: None,
            conf_path: None,
            require: false,
        }
    }

    /// Launch `nats-server -c <conf>` with the given configuration template.
    ///
    /// Lines equal to `port: 0` or `port: -1` are rewritten to `-1` on initial start
    /// (and to the bound port on [`TestHub::start_same_port`]). `ports_file_dir` is
    /// appended if not already present so `nats-server`'s argv stays strictly `-c <conf>`.
    pub fn conf(template: impl Into<String>) -> Self {
        Self {
            mode: LaunchMode::Conf {
                template: template.into(),
            },
            dir: None,
            ports_dir: None,
            conf_path: None,
            require: false,
        }
    }

    /// Override the JetStream `-sd` store directory in flag mode (defaults to `<dir>/store`).
    pub fn store_dir(mut self, path: impl Into<PathBuf>) -> Self {
        if let LaunchMode::Flags { store_dir, .. } = &mut self.mode {
            *store_dir = Some(path.into());
        }
        self
    }

    /// Supply an additional configuration snippet (`-c`) in flag mode.
    pub fn conf_snippet(mut self, snippet: impl Into<String>) -> Self {
        if let LaunchMode::Flags { conf_snippet, .. } = &mut self.mode {
            *conf_snippet = Some(snippet.into());
        }
        self
    }

    /// Use an existing scratch directory instead of creating a new [`OwnedDir`].
    pub fn dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.dir = Some(path.into());
        self
    }

    /// Override where `nats-server` writes its `.ports` and `.stderr` files (defaults to `dir`).
    pub fn ports_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.ports_dir = Some(path.into());
        self
    }

    /// Override the configuration file path (defaults to `<dir>/nats.conf`).
    pub fn conf_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.conf_path = Some(path.into());
        self
    }

    /// Fail instead of skipping when `nats-server` is missing from `PATH`.
    ///
    /// Pass `cfg!(feature = "integration")` in tests that still compile without
    /// the `integration` feature, or `true` in integration-tier tests.
    pub fn require(mut self, require: bool) -> Self {
        self.require = require;
        self
    }

    /// Start the hub, panicking if `nats-server` is missing or fails to start.
    pub fn start(mut self) -> TestHub {
        self.require = true;
        self.try_start()
            .expect("nats-server is required on PATH in the integration tier")
    }

    /// Start the hub, returning `None` (with a skip notice) when `require` is `false`
    /// and `nats-server` is absent from `PATH`.
    pub fn try_start(self) -> Option<TestHub> {
        let bin = nats_server(self.require)?;
        let (owned_dir, root) = match self.dir {
            Some(path) => {
                fs::create_dir_all(&path).expect("create hub dir");
                (None, path)
            }
            None => {
                let tmp = OwnedDir::new("kit-hub").expect("create hub tempdir");
                let path = tmp.path().to_path_buf();
                (Some(tmp), path)
            }
        };
        let ports_dir = self.ports_dir.unwrap_or_else(|| root.clone());
        fs::create_dir_all(&ports_dir).expect("create ports dir");
        let conf_path = self.conf_path.unwrap_or_else(|| root.join("nats.conf"));

        let mut hub = TestHub {
            bin,
            mode: self.mode,
            _owned_dir: owned_dir,
            dir: root,
            ports_dir,
            conf_path,
            child: None,
            url: String::new(),
            port: 0,
            ws_port: None,
        };
        hub.launch(None, None);
        Some(hub)
    }
}

/// A running `nats-server` instance for tests, killed and reaped on [`Drop`].
#[derive(Debug)]
pub struct TestHub {
    bin: PathBuf,
    mode: LaunchMode,
    _owned_dir: Option<OwnedDir>,
    dir: PathBuf,
    ports_dir: PathBuf,
    conf_path: PathBuf,
    child: Option<Child>,
    url: String,
    port: u16,
    ws_port: Option<u16>,
}

impl TestHub {
    /// Start an ephemeral JetStream hub with no authentication, failing if `nats-server` is missing.
    pub fn start() -> Self {
        HubOptions::flags().start()
    }

    /// Start an ephemeral JetStream hub, skipping only when `require` is `false` and `nats-server` is absent.
    pub fn try_start(require: bool) -> Option<Self> {
        HubOptions::flags().require(require).try_start()
    }

    /// The `nats://127.0.0.1:<port>` URL the server reported in its `.ports` file.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The bound TCP port for client connections.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The bound WebSocket port, if a WebSocket listener was configured.
    pub fn ws_port(&self) -> Option<u16> {
        self.ws_port
    }

    /// The hub's scratch directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The directory where `.ports` and `.stderr` files are written.
    pub fn ports_dir(&self) -> &Path {
        &self.ports_dir
    }

    /// The configuration file path (when launched in conf mode or with a snippet).
    pub fn conf_path(&self) -> &Path {
        &self.conf_path
    }

    /// The OS process ID of the running `nats-server`.
    pub fn pid(&self) -> u32 {
        self.child.as_ref().expect("nats-server is stopped").id()
    }

    /// Kill and reap the running `nats-server` process (no-op if already stopped).
    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Gracefully stop the running `nats-server` (`SIGTERM` on Unix) so it flushes
    /// JetStream state before exiting: its exit is waited on, and it is killed if it has
    /// not exited in 5 s.
    pub fn stop_graceful(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        #[cfg(unix)]
        {
            let pid = child.id();
            // SAFETY: `pid` is the PID of the process spawned by this fixture, which only
            // this fixture reaps, below: until then no other process can hold it.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
            // Its exit is the event, seen without reaping it (`WNOWAIT`), so the child keeps
            // its PID while the guard runs out; the time is a hang guard only.
            let (exited, wait) = mpsc::channel();
            let watcher = std::thread::spawn(move || {
                exited_unreaped(pid);
                let _ = exited.send(());
            });
            if wait.recv_timeout(STOP_GUARD).is_err() {
                // Not reaped yet: the PID is still this child's.
                let _ = child.kill();
            }
            let _ = child.wait();
            let _ = watcher.join();
        }
        #[cfg(not(unix))]
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Restart `nats-server` on a new ephemeral port, keeping the same directory and store.
    ///
    /// Prefer this (or [`TestHub::restart_graceful`]) to the same-port variants: the
    /// server binds its own port, so no parallel test can take it (hgl-ai#196). Read
    /// the new endpoint from [`TestHub::url`].
    pub fn restart(&mut self) {
        self.stop();
        self.launch(None, None);
    }

    /// Gracefully stop `nats-server` (flushing JetStream) and restart it on a new
    /// ephemeral port with the same directory and store.
    pub fn restart_graceful(&mut self) {
        self.stop_graceful();
        self.launch(None, None);
    }

    /// Start (or restart) `nats-server` bound to the previously assigned port(s) and store.
    ///
    /// Only for a test whose connected client must reconnect to the same address. The
    /// port is free between the stop and this bind, so a parallel ephemeral bind can
    /// take it; the start then fails with the child's status and stderr. Use
    /// [`TestHub::restart`] when the test opens new connections after the restart.
    pub fn start_same_port(&mut self) {
        assert_ne!(self.port, 0, "cannot bind same port before initial start");
        self.stop();
        self.launch(Some(self.port), self.ws_port);
    }

    fn launch(&mut self, pinned_port: Option<u16>, pinned_ws_port: Option<u16>) {
        let stderr_path = self.ports_dir.join("nats-server.stderr");
        let stderr_file = fs::File::create(&stderr_path).expect("create nats-server stderr log");

        let mut cmd = Command::new(&self.bin);
        match &self.mode {
            LaunchMode::Flags {
                store_dir,
                conf_snippet,
            } => {
                if let Some(snippet) = conf_snippet {
                    if let Some(parent) = self.conf_path.parent() {
                        fs::create_dir_all(parent).expect("create conf parent dir");
                    }
                    fs::write(&self.conf_path, snippet).expect("write nats.conf snippet");
                    cmd.arg("-c").arg(&self.conf_path);
                }
                let port_arg = pinned_port.map_or_else(|| "-1".to_string(), |p| p.to_string());
                let store = store_dir.clone().unwrap_or_else(|| self.dir.join("store"));
                cmd.args(["-js", "-a", "127.0.0.1", "-p", &port_arg])
                    .arg("-sd")
                    .arg(store);
                cmd.arg("--ports_file_dir").arg(&self.ports_dir);
            }
            LaunchMode::Conf { template } => {
                let text =
                    render_conf_for_launch(template, &self.ports_dir, pinned_port, pinned_ws_port);
                if let Some(parent) = self.conf_path.parent() {
                    fs::create_dir_all(parent).expect("create conf parent dir");
                }
                fs::write(&self.conf_path, text).expect("write nats.conf");
                // Keep argv strictly `-c <conf>` so `reload_hub` recognizes the process.
                cmd.arg("-c").arg(&self.conf_path);
            }
        }

        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn nats-server");

        let stderr = child.stderr.take().expect("the piped stderr");
        let started = watch_startup(stderr, stderr_file);
        let (url, port, ws_port) = wait_until_ready(&mut child, started, &stderr_path);
        self.child = Some(child);
        self.url = url;
        self.port = port;
        self.ws_port = ws_port;
    }
}

impl Drop for TestHub {
    fn drop(&mut self) {
        self.stop();
    }
}

fn quote_conf_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', r"\\").replace('"', "\\\""))
}

fn ensure_conf_path(text: &mut String, key: &str, path: &Path) {
    let prefix = format!("{key}:");
    if !text.contains(&prefix) {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!(
            "{key}: {}\n",
            quote_conf_str(&path.display().to_string())
        ));
    }
}

fn render_conf_for_launch(
    template: &str,
    ports_dir: &Path,
    port: Option<u16>,
    ws_port: Option<u16>,
) -> String {
    let mut text = rewrite_ports(template, port, ws_port);
    ensure_conf_path(&mut text, "ports_file_dir", ports_dir);
    text
}

fn rewrite_ports(template: &str, port: Option<u16>, ws_port: Option<u16>) -> String {
    let mut out = String::with_capacity(template.len() + 64);
    let mut idx = 0usize;
    for line in template.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed == "port: 0" || trimmed == "port: -1" {
            let indent = &line[..line.len() - line.trim_start().len()];
            let ending = if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            let target = match (idx, port, ws_port) {
                (0, Some(p), _) => p.to_string(),
                (1, _, Some(ws)) => ws.to_string(),
                (_, Some(p), None) => p.to_string(),
                _ => "-1".to_string(),
            };
            idx += 1;
            out.push_str(indent);
            out.push_str("port: ");
            out.push_str(&target);
            out.push_str(ending);
        } else {
            out.push_str(line);
        }
    }
    out
}

/// Wait until the child `pid` has exited, leaving it unreaped: its PID stays its own until
/// its `Child` is waited on.
#[cfg(unix)]
fn exited_unreaped(pid: u32) {
    // SAFETY: an all-zero `siginfo_t` is valid; `waitid` writes it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let options = libc::WEXITED | libc::WNOWAIT;
    loop {
        // SAFETY: `info` is a live `siginfo_t`; `pid` is this fixture's unreaped child.
        let r = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, options) };
        // Only a signal that interrupted the wait makes it again.
        if r == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return;
        }
    }
}

/// What the child says on stderr as it starts: its client address, its websocket port,
/// and that it is ready.
#[derive(Debug, Default, PartialEq, Eq)]
struct Startup {
    url: Option<String>,
    port: Option<u16>,
    ws_port: Option<u16>,
    ready: bool,
}

impl Startup {
    /// Read one line of `nats-server`'s log.
    fn read(&mut self, line: &str) {
        const CLIENTS: &str = "Listening for client connections on ";
        const WEBSOCKET: &str = "Listening for websocket clients on ";
        let port_of = |addr: &str| addr.trim().rsplit_once(':')?.1.parse::<u16>().ok();
        if let Some((_, addr)) = line.split_once(CLIENTS) {
            let addr = addr.trim();
            self.url = Some(format!("nats://{addr}"));
            self.port = port_of(addr);
        } else if let Some((_, url)) = line.split_once(WEBSOCKET) {
            self.ws_port = port_of(url);
        } else if line.ends_with("Server is ready") {
            self.ready = true;
        }
    }
}

/// Copy the child's stderr to `file`, line by line, on a thread of its own; the
/// addresses are sent once the child says it is ready, and the channel closes when its
/// stderr does, as when it exits.
fn watch_startup(stderr: ChildStderr, mut file: fs::File) -> Started {
    let (tx, rx) = mpsc::channel();
    let copier = std::thread::spawn(move || {
        let mut startup = Startup::default();
        let mut tx = Some(tx);
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            let _ = writeln!(file, "{line}");
            startup.read(&line);
            if startup.ready
                && let Some(tx) = tx.take()
            {
                let _ = tx.send(std::mem::take(&mut startup));
            }
        }
    });
    Started { rx, copier }
}

/// The startup that [`watch_startup`] follows.
struct Started {
    rx: mpsc::Receiver<Startup>,
    copier: std::thread::JoinHandle<()>,
}

/// Wait for the child to say that it is ready, then for its NATS `INFO` greeting on the
/// address it gave. A connection made before the server speaks the protocol can be
/// closed without one (hgl-ai#897). The time is a hang guard only.
fn wait_until_ready(
    child: &mut Child,
    started: Started,
    stderr_path: &Path,
) -> (String, u16, Option<u16>) {
    match started.rx.recv_timeout(START_TIMEOUT) {
        Ok(Startup {
            url: Some(url),
            port: Some(port),
            ws_port,
            ..
        }) if greeting_addr(&url).is_some_and(greeted) => (url, port, ws_port),
        Ok(_) => startup_failed(child, started, stderr_path, "ready, but not greeting"),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            startup_failed(child, started, stderr_path, "not ready in time")
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            startup_failed(child, started, stderr_path, "stopped before it was ready")
        }
    }
}

/// The address [`greeted`] reads from a `nats://host:port` URL that the server reports.
fn greeting_addr(url: &str) -> Option<SocketAddr> {
    url.strip_prefix("nats://")?.parse().ok()
}

/// Whether `addr` accepts a connection and speaks the NATS protocol, i.e. sends the
/// `INFO` greeting every server sends before a client identifies itself.
fn greeted(addr: SocketAddr) -> bool {
    let Ok(stream) = TcpStream::connect_timeout(&addr, GREETING_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(GREETING_TIMEOUT));
    let mut line = Vec::new();
    let mut reader = BufReader::new(stream).take(GREETING_MAX_BYTES);
    match reader.read_until(b'\n', &mut line) {
        Ok(_) => line.starts_with(b"INFO "),
        Err(_) => false,
    }
}

/// Panic with the child's exit status, why the start failed, and its stderr.
fn startup_failed(child: &mut Child, started: Started, stderr_path: &Path, why: &str) -> ! {
    if child
        .try_wait()
        .expect("check nats-server status")
        .is_none()
    {
        let _ = child.kill();
    }
    let status = child.wait().expect("reap nats-server");
    // Its stderr is closed with it: the copy is whole.
    let _ = started.copier.join();
    let stderr = fs::read_to_string(stderr_path).unwrap_or_default();
    panic!("nats-server startup failed (status: {status}; {why}):\n{stderr}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_nats_server_skips_in_unit_tier() {
        let empty = OsStr::new("");
        assert!(nats_server_in(Some(empty), false).is_none());
    }

    #[test]
    #[should_panic(expected = "nats-server is required on PATH in the integration tier")]
    fn missing_nats_server_fails_in_integration_tier() {
        let empty = OsStr::new("");
        let _ = nats_server_in(Some(empty), true);
    }

    #[test]
    fn the_startup_lines_give_the_addresses_and_readiness() {
        let mut s = Startup::default();
        for line in [
            "[1] 2026/12/19 16:37:23.168131 [INF] Listening for websocket clients on ws://0.0.0.0:41235",
            "[1] 2026/12/19 16:37:23.168580 [INF] Listening for client connections on 127.0.0.1:41234",
        ] {
            s.read(line);
        }
        assert!(!s.ready);
        s.read("[1] 2026/12/19 16:37:23.168584 [INF] Server is ready");
        let want = Startup {
            url: Some("nats://127.0.0.1:41234".into()),
            port: Some(41234),
            ws_port: Some(41235),
            ready: true,
        };
        assert_eq!(s, want);
    }

    #[test]
    fn greeting_addr_reads_the_reported_url() {
        assert_eq!(
            greeting_addr("nats://127.0.0.1:41234"),
            Some("127.0.0.1:41234".parse().unwrap())
        );
        assert_eq!(
            greeting_addr("nats://[::1]:41234"),
            Some("[::1]:41234".parse().unwrap())
        );
        assert_eq!(greeting_addr("ws://127.0.0.1:41234"), None);
        assert_eq!(greeting_addr("nats://127.0.0.1"), None);
    }

    /// hgl-ai#897: a listener that accepts and closes before `INFO` is not ready. Real
    /// sockets, so in the integration tier.
    #[cfg(feature = "integration")]
    #[test]
    fn greeting_waits_past_a_connection_closed_before_info() {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (silent, _) = listener.accept().unwrap();
            drop(silent);
            let (mut speaking, _) = listener.accept().unwrap();
            speaking
                .write_all(b"INFO {\"server_id\":\"fixture\"}\r\n")
                .unwrap();
        });
        assert!(
            !greeted(addr),
            "a connection closed before INFO is not readiness"
        );
        assert!(greeted(addr), "the INFO greeting is readiness");
        server.join().unwrap();
    }

    #[test]
    fn rewrite_ports_handles_ephemeral_and_pinned_with_websocket() {
        let tmpl = "host: \"127.0.0.1\"\nport: 0\nwebsocket {\n  port: 0\n}\n";
        assert_eq!(
            rewrite_ports(tmpl, None, None),
            "host: \"127.0.0.1\"\nport: -1\nwebsocket {\n  port: -1\n}\n"
        );
        assert_eq!(
            rewrite_ports(tmpl, Some(4222), Some(8443)),
            "host: \"127.0.0.1\"\nport: 4222\nwebsocket {\n  port: 8443\n}\n"
        );
    }

    /// r18: the wait for a stop sees the exit and leaves the child unreaped, so its PID
    /// is still its own when a kill after the guard is sent. A real process: the
    /// integration tier.
    #[cfg(all(unix, feature = "integration"))]
    #[test]
    fn the_exit_is_seen_with_the_child_unreaped() {
        let mut child = Command::new("true").spawn().expect("spawn true");
        exited_unreaped(child.id());
        // Reaped already, this would be an error (no such child).
        let status = child.try_wait().expect("still this fixture's child");
        assert!(status.is_some_and(|s| s.success()), "{status:?}");
    }

    /// hgl-ai#196: a parallel test takes the freed port between stop and start; the
    /// restart still comes up on a port it bound itself, with the same store.
    #[cfg(feature = "integration")]
    #[test]
    fn graceful_restart_survives_a_taken_port() {
        let mut hub = TestHub::start();
        let (pid, old) = (hub.pid(), hub.port());
        let store = hub.dir().join("store");
        hub.stop_graceful();
        let _thief = std::net::TcpListener::bind(("127.0.0.1", old)).expect("take the old port");
        // The old same-port restart fails here, as the Slack fixture could.
        let pinned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            hub.start_same_port();
        }));
        let msg = pinned.expect_err("a pinned start on a taken port fails");
        let msg = msg
            .downcast_ref::<String>()
            .map(String::as_str)
            .unwrap_or_default();
        assert!(msg.contains("nats-server startup failed"), "{msg}");
        hub.restart_graceful();
        assert_ne!(hub.pid(), pid);
        assert_ne!(hub.port(), old);
        assert_eq!(hub.url(), format!("nats://127.0.0.1:{}", hub.port()));
        assert!(store.join("jetstream").is_dir(), "the store is kept");
    }

    #[cfg(feature = "integration")]
    #[test]
    fn invalid_conf_reports_status_and_stderr() {
        let res =
            std::panic::catch_unwind(|| HubOptions::conf("not_a_valid_directive: true\n").start());
        let err = res.expect_err("invalid nats.conf must fail");
        let msg = err
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| err.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        assert!(msg.contains("nats-server startup failed"), "{msg}");
    }
}
