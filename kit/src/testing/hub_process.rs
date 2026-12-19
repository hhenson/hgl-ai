//! A real `nats-server` for a unit's integration tier.
//!
//! Binds ephemeral ports (`-p -1` / `port: -1`) via `--ports_file_dir` instead of
//! probing `127.0.0.1:0` and releasing the socket before spawning, preventing the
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
use std::io::{BufRead, BufReader, Read};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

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

const START_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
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
    log_file: Option<PathBuf>,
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
            log_file: None,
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
            log_file: None,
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

    /// Redirect `nats-server` log output to `path`.
    pub fn log_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.log_file = Some(path.into());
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
            log_file: self.log_file,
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
    log_file: Option<PathBuf>,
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

    /// The log file path if [`HubOptions::log_file`] was configured.
    pub fn log_path(&self) -> Option<&Path> {
        self.log_file.as_deref()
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
    /// JetStream state before exiting, falling back to `SIGKILL` after 5 seconds.
    pub fn stop_graceful(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        #[cfg(unix)]
        {
            // SAFETY: `child.id()` is the live PID of the process spawned by this fixture.
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = child.kill();
        let _ = child.wait();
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
                if let Some(log) = &self.log_file {
                    cmd.arg("-l").arg(log);
                }
                cmd.arg("--ports_file_dir").arg(&self.ports_dir);
            }
            LaunchMode::Conf { template } => {
                let text = render_conf_for_launch(
                    template,
                    &self.ports_dir,
                    self.log_file.as_deref(),
                    pinned_port,
                    pinned_ws_port,
                );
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
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .expect("spawn nats-server");

        let ports_path = self
            .ports_dir
            .join(format!("nats-server_{}.ports", child.id()));
        let (url, port, ws_port) = wait_for_ports(
            &mut child,
            &ports_path,
            &stderr_path,
            self.log_file.as_deref(),
        );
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
    log_file: Option<&Path>,
    port: Option<u16>,
    ws_port: Option<u16>,
) -> String {
    let mut text = rewrite_ports(template, port, ws_port);
    ensure_conf_path(&mut text, "ports_file_dir", ports_dir);
    if let Some(log) = log_file {
        ensure_conf_path(&mut text, "logfile", log);
    }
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

fn parse_ports_file(bytes: &[u8]) -> Option<(String, u16, Option<u16>)> {
    let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let url = v["nats"][0].as_str()?.to_string();
    let port = url.rsplit_once(':')?.1.parse::<u16>().ok()?;
    let ws_port = v
        .get("websocket")
        .and_then(|arr| arr.get(0))
        .and_then(|s| s.as_str())
        .and_then(|u| u.rsplit_once(':'))
        .and_then(|(_, p)| p.parse::<u16>().ok());
    Some((url, port, ws_port))
}

/// Wait for the child's ports file and then for its NATS `INFO` greeting on the URL it
/// reports.
///
/// The ports file proves the listener exists, not that the server answers the
/// protocol: a connection made in that window can be closed before the greeting
/// (hgl-ai#897). Waiting for the greeting is what lets a caller connect as soon as
/// this returns without racing the child's listener. The file is re-read each round so
/// a stale file (a reused pid on a restart) cannot pin the wait to a dead port.
fn wait_for_ports(
    child: &mut Child,
    ports_path: &Path,
    stderr_path: &Path,
    log_path: Option<&Path>,
) -> (String, u16, Option<u16>) {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Ok(bytes) = fs::read(ports_path)
            && let Some(parsed) = parse_ports_file(&bytes)
            && greeting_addr(&parsed.0).is_some_and(greeted)
        {
            return parsed;
        }
        if !startup_still_running(child, deadline) {
            startup_failed(child, deadline, stderr_path, log_path);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// The address [`greeted`] reads from a `nats://host:port` URL the ports file reports.
fn greeting_addr(url: &str) -> Option<SocketAddr> {
    url.strip_prefix("nats://")?.parse().ok()
}

/// Whether `addr` accepts a connection and speaks the NATS protocol, i.e. sends the
/// `INFO` greeting every server sends before a client identifies itself. A connection
/// accepted and closed without one is not ready; the caller retries until its deadline.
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

/// Whether the child is still starting: running and inside the startup deadline.
fn startup_still_running(child: &mut Child, deadline: Instant) -> bool {
    let status = child.try_wait().expect("check nats-server status");
    status.is_none() && Instant::now() < deadline
}

/// Panic with the child's exit status, whether the deadline passed, and its diagnostics.
fn startup_failed(
    child: &mut Child,
    deadline: Instant,
    stderr_path: &Path,
    log_path: Option<&Path>,
) -> ! {
    let timed_out = Instant::now() >= deadline;
    let status = child.try_wait().expect("check nats-server status");
    if status.is_none() {
        let _ = child.kill();
    }
    let status = status.unwrap_or_else(|| child.wait().expect("reap nats-server"));
    let stderr = fs::read_to_string(stderr_path).unwrap_or_default();
    let log = log_path
        .and_then(|p| fs::read_to_string(p).ok())
        .unwrap_or_default();
    panic!("nats-server startup failed (status: {status}; timeout: {timed_out}):\n{stderr}{log}");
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
    fn parse_ports_extracts_nats_and_websocket_ports() {
        let json = br#"{"nats":["nats://127.0.0.1:41234"],"websocket":["ws://127.0.0.1:41235"]}"#;
        assert_eq!(
            parse_ports_file(json),
            Some(("nats://127.0.0.1:41234".into(), 41234, Some(41235)))
        );
    }

    #[test]
    fn greeting_addr_reads_the_ports_file_url() {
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

    /// hgl-ai#897: a listener that accepts and closes before `INFO` is not ready; the
    /// fixture must keep waiting until the server actually greets.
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
