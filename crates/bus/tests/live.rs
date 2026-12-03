//! Live tests against a real nats-server with a temporary store, on both account
//! layouts and with a shared token. Skipped when nats-server is absent from PATH.

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use async_nats::jetstream;
use futures::StreamExt;
use hgl_ai_bus::{Bus, BusError, Credential, InboxOptions, ProvisionOptions, parse_credential};
use hgl_ai_install::nats::{Auth, render_conf};
use hgl_ai_install::users::{Registry, Role as HubRole};
use hgl_ai_proto::{
    Family, HUB_API_PREFIX, HostRecord, KV_LOCKS, Kind, Note, Role, Runtime, SLACK_FEED,
    SLACK_OWNER_FILTER, STREAM_OWNER, Seat, SeatRecord, TaskKey, TreeRecord,
};

struct Hub {
    child: Child,
    dir: tempfile::TempDir,
    url: String,
    credentials: BTreeMap<HubRole, String>,
}

#[derive(Clone, Copy)]
enum Layout {
    Token,
    Users,
    OldUsers,
    Accounts,
}

impl Hub {
    /// Start a hub on a port it picks itself, or print why not and return `None`.
    fn start(layout: Layout) -> Option<Hub> {
        let Some(bin) = find_on_path("nats-server") else {
            eprintln!("skipped: nats-server is not on PATH");
            return None;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let token = format!(
            "t{}x{}",
            std::process::id(),
            dir.path().display().to_string().len()
        );
        let mut registry = Registry::default();
        let credentials = [
            (HubRole::Admin, "admin"),
            (HubRole::Seat, "agent"),
            (HubRole::Coord, "coord"),
            (HubRole::Builder, "builder"),
            (HubRole::Console, "console"),
            (HubRole::Slack, "slack"),
        ]
        .into_iter()
        .map(|(role, user)| {
            let credential = match layout {
                Layout::Token => token.clone(),
                _ => registry.issue(user, role, false).unwrap(),
            };
            (role, credential)
        })
        .collect();
        let auth = match layout {
            Layout::Token => Auth::Token(&token),
            Layout::Users | Layout::OldUsers => Auth::Users(&registry),
            Layout::Accounts => Auth::Accounts(&registry),
        };
        let store = dir.path().join("store");
        std::fs::create_dir(&store).unwrap();
        let mut conf = render_conf("127.0.0.1", 0, &store, &auth);
        if matches!(layout, Layout::OldUsers) {
            let grant = ", \"$JS.API.CONSUMER.MSG.NEXT.KV_";
            while let Some(start) = conf.find(grant) {
                let end = start + grant.len();
                let end = end + conf[end..].find('"').unwrap() + 1;
                conf.replace_range(start..end, "");
            }
        }
        std::fs::write(dir.path().join("nats.conf"), conf).unwrap();
        let child = Self::spawn(&bin, dir.path(), "-1");
        let mut hub = Hub {
            child,
            dir,
            url: String::new(),
            credentials,
        };
        hub.wait_for_port();
        Some(hub)
    }

    fn spawn(bin: &Path, dir: &Path, port: &str) -> Child {
        Command::new(bin)
            .arg("-c")
            .arg(dir.join("nats.conf"))
            .args(["-p", port])
            .arg("-l")
            .arg(dir.join("nats.log"))
            .arg("--ports_file_dir")
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start nats-server")
    }

    fn restart(&mut self) {
        self.child.kill().expect("stop nats-server");
        self.child.wait().expect("reap nats-server");
        let bin = find_on_path("nats-server").expect("find nats-server for restart");
        self.child = Self::spawn(&bin, self.dir.path(), "-1");
        self.wait_for_port();
    }

    /// Stop the server and start another (a new server id) on the same port and store, so
    /// a client reconnects to it.
    fn restart_same_port(&mut self) {
        let port = self.url.rsplit(':').next().unwrap().to_string();
        self.child.kill().expect("stop nats-server");
        self.child.wait().expect("reap nats-server");
        let bin = find_on_path("nats-server").expect("find nats-server for restart");
        self.child = Self::spawn(&bin, self.dir.path(), &port);
        self.wait_for_port();
    }

    fn wait_for_port(&mut self) {
        let ports = self
            .dir
            .path()
            .join(format!("nats-server_{}.ports", self.child.id()));
        let deadline = Instant::now() + Duration::from_secs(15);
        self.url = loop {
            let found = std::fs::read_to_string(&ports)
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .and_then(|v| v["nats"][0].as_str().map(String::from));
            if let Some(url) = found {
                break url;
            }
            assert!(
                Instant::now() < deadline,
                "nats-server did not report its port"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
    }

    async fn bus(&self) -> Bus {
        self.as_role(HubRole::Seat).await
    }

    async fn as_role(&self, role: HubRole) -> Bus {
        self.connect_at(&self.url, role).await
    }

    async fn connect_at(&self, url: &str, role: HubRole) -> Bus {
        Bus::connect_with(url, parse_credential(&self.credentials[&role]).unwrap())
            .await
            .expect("connect")
    }

    async fn ready(&self) -> Bus {
        self.as_role(HubRole::Admin)
            .await
            .provision()
            .await
            .expect("provision");
        self.bus().await
    }

    async fn raw(&self) -> jetstream::Context {
        jetstream::new(self.admin_client().await)
    }

    async fn admin_client(&self) -> async_nats::Client {
        let cred = parse_credential(&self.credentials[&HubRole::Admin])
            .unwrap()
            .unwrap();
        let opts = match &cred {
            Credential::Token(token) => async_nats::ConnectOptions::with_token(token.clone()),
            Credential::Nkey { seed, .. } => async_nats::ConnectOptions::with_nkey(seed.clone())
                .custom_inbox_prefix(cred.inbox_prefix().unwrap()),
        };
        opts.connect(&self.url).await.expect("raw connect")
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn seat(s: &str) -> Seat {
    Seat::new(s).unwrap()
}

fn note(from: &str, to: &str, body: &str) -> Note {
    Note::new(seat(from), seat(to), Kind::Note, body)
}

const SHORT: Duration = Duration::from_millis(300);
const LONG: Duration = Duration::from_secs(5);

macro_rules! live_cases {
    ($($module:ident: $layout:ident),+; $cases:tt) => {$(
        mod $module {
            use super::*;
            live_cases!(@cases $layout $cases);
        }
    )+};
    (@cases $layout:ident { $($case:ident),+ $(,)? }) => {$(
        #[tokio::test]
        async fn $case() {
            super::$case(Layout::$layout).await;
        }
    )+};
}

const LAND: &str = "lock.land.hgl-compiler";

/// Wait until `f` holds, or fail after `secs`.
async fn within(secs: u64, what: &str, mut f: impl AsyncFnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !f().await {
        assert!(Instant::now() < end, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn usage(host: &str, observed_at: &str) -> hgl_ai_proto::UsageRecord {
    hgl_ai_proto::UsageRecord {
        profile: None,
        runtime: Runtime::Claude,
        account: hgl_ai_proto::account_fingerprint("org/someone@example.com"),
        label: None,
        host: host.into(),
        plan: Some("max".into()),
        observed_at: observed_at.into(),
        collected_at: observed_at.into(),
        source_age_s: 0,
        buckets: vec![hgl_ai_proto::UsageBucket {
            scope: "all".into(),
            window: "week".into(),
            used_pct: 20.0,
            resets_at: Some("20261204T060000Z".into()),
        }],
        limit_reached: None,
        unparsed: vec![],
    }
}

/// A loopback proxy in front of the hub that holds back the hub's answer to the next
/// publish on one subject, to stand for a slow PubAck.
struct SlowAck {
    url: String,
    state: std::sync::Arc<std::sync::Mutex<SlowAckState>>,
}

struct OutboundGate {
    pattern: String,
    is_prefix: bool,
    skip: usize,
    intercepted: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[derive(Default)]
struct SlowAckState {
    /// The subject whose `skip`-th (0-indexed) publish gets a late answer, and how late.
    armed: Option<(String, usize, Duration)>,
    /// Reply subjects to hold back, with their delay.
    held: Vec<(String, Duration)>,
    /// Answers whose delay started.
    delayed: usize,
    /// Answers held back and then passed on.
    late: usize,
    /// One-shot outbound frame gate: when `skip` hits 0, the proxy notifies `intercepted`
    /// and pauses forwarding until `release`.
    outbound_gate: Option<OutboundGate>,
    /// Optional header filter: strip matching header name (case-insensitive) from outbound
    /// HPUB frames addressed to `subject`.
    strip_header: Option<(String, String)>,
    /// Rewrite the JSON `"total"` field on the reply to the `skip`-th outbound publish on
    /// `subject` (forcing multi-page pagination on live `STREAM.INFO` responses).
    armed_rewrite_total: Option<(String, usize, usize)>,
    pending_rewrite_total: Vec<(String, usize)>,
}

impl SlowAck {
    async fn start(hub: &str) -> SlowAck {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("nats://{}", listener.local_addr().unwrap());
        let hub = hub.trim_start_matches("nats://").to_string();
        let state = std::sync::Arc::<std::sync::Mutex<SlowAckState>>::default();
        let st = state.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let Ok(server) = tokio::net::TcpStream::connect(&hub).await else {
                    continue;
                };
                tokio::spawn(Self::serve(client, server, st.clone()));
            }
        });
        SlowAck { url, state }
    }

    /// Hold back the hub's answer to the next write to this lease.
    fn delay_next_lease_write(&self, layout: Layout, name: &str, delay: Duration) {
        self.delay_next_kv_write(layout, KV_LOCKS, name, delay);
    }

    fn delay_next_kv_write(&self, layout: Layout, bucket: &str, key: &str, delay: Duration) {
        let subject = format!("$KV.{bucket}.{key}");
        let subject = match layout {
            Layout::Accounts => format!("{HUB_API_PREFIX}.{subject}"),
            _ => subject,
        };
        self.delay_next_subject(subject, delay);
    }

    /// Hold back the hub's answer to the next publish on `subject`.
    fn delay_next_subject(&self, subject: String, delay: Duration) {
        self.delay_nth_subject(subject, 0, delay);
    }

    /// Hold back the hub's answer to the `skip`-th (0-indexed) publish on `subject`.
    fn delay_nth_subject(&self, subject: String, skip: usize, delay: Duration) {
        self.state.lock().unwrap().armed = Some((subject, skip, delay));
    }

    /// Pause the next outbound PUB/HPUB frame to `subject` right before forwarding it to
    /// the hub. Returns `(intercepted_rx, release_tx)`.
    fn hold_next_outbound(
        &self,
        subject: String,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        self.hold_nth_outbound(subject, 0)
    }

    /// Pause the next outbound PUB/HPUB frame whose subject starts with `prefix`.
    fn hold_next_outbound_prefix(
        &self,
        prefix: String,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        self.hold_nth_outbound_prefix(prefix, 0)
    }

    /// Pause the `skip`-th (0-indexed) outbound PUB/HPUB frame whose subject starts with
    /// `prefix`.
    fn hold_nth_outbound_prefix(
        &self,
        prefix: String,
        skip: usize,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (intercepted_tx, intercepted_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        self.state.lock().unwrap().outbound_gate = Some(OutboundGate {
            pattern: prefix,
            is_prefix: true,
            skip,
            intercepted: intercepted_tx,
            release: release_rx,
        });
        (intercepted_rx, release_tx)
    }

    /// Pause the `skip`-th (0-indexed) outbound PUB/HPUB frame to `subject` right before
    /// forwarding it to the hub.
    fn hold_nth_outbound(
        &self,
        subject: String,
        skip: usize,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (intercepted_tx, intercepted_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        self.state.lock().unwrap().outbound_gate = Some(OutboundGate {
            pattern: subject,
            is_prefix: false,
            skip,
            intercepted: intercepted_tx,
            release: release_rx,
        });
        (intercepted_rx, release_tx)
    }

    /// Strip `header_name` from outbound HPUB frames whose subject starts with `subject_prefix`
    /// (simulating a server that ignores that header).
    fn strip_outbound_header(&self, subject_prefix: String, header_name: String) {
        self.state.lock().unwrap().strip_header = Some((subject_prefix, header_name));
    }

    /// Rewrite the JSON `"total"` field on the hub's reply to the `skip`-th (0-indexed)
    /// outbound publish on `subject`.
    fn rewrite_nth_reply_total(&self, subject: String, skip: usize, new_total: usize) {
        self.state.lock().unwrap().armed_rewrite_total = Some((subject, skip, new_total));
    }

    fn delayed(&self) -> usize {
        self.state.lock().unwrap().delayed
    }

    fn late(&self) -> usize {
        self.state.lock().unwrap().late
    }

    async fn serve(
        client: tokio::net::TcpStream,
        server: tokio::net::TcpStream,
        st: std::sync::Arc<std::sync::Mutex<SlowAckState>>,
    ) {
        use tokio::io::{AsyncWriteExt, BufReader};
        let (cr, mut cw) = client.into_split();
        let (sr, mut sw) = server.into_split();
        let up = {
            let st = st.clone();
            async move {
                let mut cr = BufReader::new(cr);
                while let Some((mut frame, words)) = read_frame(&mut cr).await {
                    let mut release = None;
                    if matches!(words[0].as_str(), "PUB" | "HPUB") && words.len() >= 4 {
                        let mut s = st.lock().unwrap();
                        if words[0] == "HPUB"
                            && let Some((ref subject_prefix, ref header_name)) = s.strip_header
                            && words[1].starts_with(subject_prefix)
                        {
                            frame = strip_hpub_header(&frame, header_name);
                        }
                        if let Some((subject, mut skip, delay)) = s.armed.take() {
                            if words[1] == subject {
                                if skip == 0 {
                                    s.held.push((words[2].clone(), delay));
                                } else {
                                    skip -= 1;
                                    s.armed = Some((subject, skip, delay));
                                }
                            } else {
                                s.armed = Some((subject, skip, delay));
                            }
                        }
                        if let Some((subject, mut skip, new_total)) = s.armed_rewrite_total.take() {
                            if words[1] == subject {
                                if skip == 0 {
                                    s.pending_rewrite_total.push((words[2].clone(), new_total));
                                } else {
                                    skip -= 1;
                                    s.armed_rewrite_total = Some((subject, skip, new_total));
                                }
                            } else {
                                s.armed_rewrite_total = Some((subject, skip, new_total));
                            }
                        }
                        if let Some(mut gate) = s.outbound_gate.take() {
                            let matched = if gate.is_prefix {
                                words[1].starts_with(&gate.pattern)
                            } else {
                                words[1] == gate.pattern
                            };
                            if matched {
                                if gate.skip == 0 {
                                    let _ = gate.intercepted.send(());
                                    release = Some(gate.release);
                                } else {
                                    gate.skip -= 1;
                                    s.outbound_gate = Some(gate);
                                }
                            } else {
                                s.outbound_gate = Some(gate);
                            }
                        }
                    }
                    if let Some(rel) = release {
                        let _ = rel.await;
                    }
                    if sw.write_all(&frame).await.is_err() {
                        break;
                    }
                }
            }
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let down = async move {
            let mut sr = BufReader::new(sr);
            while let Some((mut frame, words)) = read_frame(&mut sr).await {
                if words[0] == "MSG" {
                    let rewrite = {
                        let mut s = st.lock().unwrap();
                        s.pending_rewrite_total
                            .iter()
                            .position(|(r, _)| *r == words[1])
                            .map(|i| s.pending_rewrite_total.remove(i).1)
                    };
                    if let Some(new_total) = rewrite {
                        frame = rewrite_msg_json_total(&frame, new_total);
                    }
                }
                let held = matches!(words[0].as_str(), "MSG" | "HMSG")
                    .then(|| {
                        let mut s = st.lock().unwrap();
                        let i = s.held.iter().position(|(r, _)| *r == words[1])?;
                        let delay = s.held.remove(i).1;
                        s.delayed += 1;
                        Some(delay)
                    })
                    .flatten();
                match held {
                    Some(delay) => {
                        let (tx, st) = (tx.clone(), st.clone());
                        tokio::spawn(async move {
                            tokio::time::sleep(delay).await;
                            let _ = tx.send(frame);
                            st.lock().unwrap().late += 1;
                        });
                    }
                    None => {
                        let _ = tx.send(frame);
                    }
                }
            }
        };
        let write = async move {
            while let Some(frame) = rx.recv().await {
                if cw.write_all(&frame).await.is_err() {
                    break;
                }
            }
        };
        tokio::join!(up, down, write);
    }
}

/// One NATS protocol frame: its control line and, for a message, its payload.
async fn read_frame(
    r: &mut tokio::io::BufReader<tokio::net::tcp::OwnedReadHalf>,
) -> Option<(Vec<u8>, Vec<String>)> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let mut frame = Vec::new();
    if r.read_until(b'\n', &mut frame).await.ok()? == 0 {
        return None;
    }
    let words: Vec<String> = String::from_utf8_lossy(&frame)
        .split_whitespace()
        .map(String::from)
        .collect();
    let op = words.first()?.to_ascii_uppercase();
    if matches!(op.as_str(), "PUB" | "HPUB" | "MSG" | "HMSG") {
        let len: usize = words.last()?.parse().ok()?;
        let mut payload = vec![0; len + 2];
        r.read_exact(&mut payload).await.ok()?;
        frame.extend(payload);
    }
    let mut words = words;
    words[0] = op;
    Some((frame, words))
}

/// Rewrite the JSON `"total"` field in a NATS `MSG` frame, updating the payload byte
/// length on the control line.
fn rewrite_msg_json_total(frame: &[u8], new_total: usize) -> Vec<u8> {
    let Some(line_end) = frame.windows(2).position(|w| w == b"\r\n") else {
        return frame.to_vec();
    };
    let header_line = String::from_utf8_lossy(&frame[..line_end]);
    let parts: Vec<&str> = header_line.split_whitespace().collect();
    if parts.len() < 4 || parts[0] != "MSG" {
        return frame.to_vec();
    }
    let body_start = line_end + 2;
    let body_end = frame.len().saturating_sub(2);
    let Ok(mut json) = serde_json::from_slice::<serde_json::Value>(&frame[body_start..body_end])
    else {
        return frame.to_vec();
    };
    if let Some(obj) = json.as_object_mut() {
        obj.insert("total".to_string(), serde_json::json!(new_total));
    }
    let Ok(new_body) = serde_json::to_vec(&json) else {
        return frame.to_vec();
    };
    let mut out = format!(
        "{} {}\r\n",
        parts[..parts.len() - 1].join(" "),
        new_body.len()
    )
    .into_bytes();
    out.extend_from_slice(&new_body);
    out.extend_from_slice(b"\r\n");
    out
}

/// Remove a header line (case-insensitive name) from a NATS `HPUB` frame, updating its
/// header-byte and total-byte lengths on the control line.
fn strip_hpub_header(frame: &[u8], header_name: &str) -> Vec<u8> {
    let Some(line_end) = frame.windows(2).position(|w| w == b"\r\n") else {
        return frame.to_vec();
    };
    let control = std::str::from_utf8(&frame[..line_end]).unwrap_or("");
    let parts: Vec<&str> = control.split_whitespace().collect();
    if parts.len() < 4 || !parts[0].eq_ignore_ascii_case("HPUB") {
        return frame.to_vec();
    }
    let hdr_len: usize = match parts[parts.len() - 2].parse() {
        Ok(n) => n,
        Err(_) => return frame.to_vec(),
    };
    let total_len: usize = match parts[parts.len() - 1].parse() {
        Ok(n) => n,
        Err(_) => return frame.to_vec(),
    };
    let body_start = line_end + 2;
    if frame.len() < body_start + total_len + 2 || hdr_len > total_len {
        return frame.to_vec();
    }
    let hdr_bytes = &frame[body_start..body_start + hdr_len];
    let payload = &frame[body_start + hdr_len..body_start + total_len];
    let hdr_text = String::from_utf8_lossy(hdr_bytes);
    let mut new_hdr = String::new();
    for line in hdr_text.split("\r\n") {
        if line.is_empty() {
            continue;
        }
        if let Some((name, _)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case(header_name)
        {
            continue;
        }
        new_hdr.push_str(line);
        new_hdr.push_str("\r\n");
    }
    new_hdr.push_str("\r\n");
    let new_hdr_len = new_hdr.len();
    let new_total_len = new_hdr_len + payload.len();
    let prefix = parts[..parts.len() - 2].join(" ");
    let mut out = format!("{prefix} {new_hdr_len} {new_total_len}\r\n").into_bytes();
    out.extend_from_slice(new_hdr.as_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(b"\r\n");
    out
}

#[path = "live/accounts.rs"]
mod accounts;
#[path = "live/builder.rs"]
mod builder;
#[path = "live/feeds.rs"]
mod feeds;
#[path = "live/hub.rs"]
mod hub;
#[path = "live/lease.rs"]
mod lease;
#[path = "live/notes.rs"]
mod notes;
#[path = "live/state.rs"]
mod state;
#[path = "live/timers.rs"]
mod timers;
#[path = "live/usage.rs"]
mod usage;

#[path = "live/priority.rs"]
mod priority;
