//! Live tests against a real `nats-server -js` started per test on a free
//! loopback port with a token and a temporary store. Skipped, with the reason
//! printed, when `nats-server` is not on `PATH`.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use async_nats::jetstream;
use hgl_ai_bus::{Bus, BusError, InboxOptions, ProvisionOptions};
use hgl_ai_proto::{
    Family, HostRecord, Kind, Note, Role, Runtime, Seat, SeatRecord, TaskKey, TreeRecord,
};

struct Hub {
    child: Child,
    dir: tempfile::TempDir,
    url: String,
    token: String,
}

impl Hub {
    /// Start a hub on a port it picks itself, or print why not and return `None`.
    fn start() -> Option<Hub> {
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
        let child = Self::spawn(&bin, dir.path(), &token);
        let mut hub = Hub {
            child,
            dir,
            url: String::new(),
            token,
        };
        hub.wait_for_port();
        Some(hub)
    }

    fn spawn(bin: &Path, dir: &Path, token: &str) -> Child {
        Command::new(bin)
            .args(["-js", "-a", "127.0.0.1", "-p", "-1", "--auth", token])
            .arg("-sd")
            .arg(dir.join("store"))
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
        self.child = Self::spawn(&bin, self.dir.path(), &self.token);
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
        Bus::connect_url(&self.url, Some(self.token.clone()))
            .await
            .expect("connect")
    }

    async fn ready(&self) -> Bus {
        let bus = self.bus().await;
        bus.provision().await.expect("provision");
        bus
    }

    async fn raw(&self) -> jetstream::Context {
        let c = async_nats::ConnectOptions::with_token(self.token.clone())
            .connect(&self.url)
            .await
            .expect("raw connect");
        jetstream::new(c)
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

#[derive(Default)]
struct SlowAckState {
    /// The subject whose next publish gets a late answer, and how late.
    armed: Option<(String, Duration)>,
    /// Reply subjects to hold back, with their delay.
    held: Vec<(String, Duration)>,
    /// Answers held back and then passed on.
    late: usize,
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
                let server = tokio::net::TcpStream::connect(&hub).await.unwrap();
                tokio::spawn(Self::serve(client, server, st.clone()));
            }
        });
        SlowAck { url, state }
    }

    /// Hold back the hub's answer to the next publish on `subject` for `delay`.
    fn delay_next(&self, subject: &str, delay: Duration) {
        self.state.lock().unwrap().armed = Some((subject.to_string(), delay));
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
                while let Some((frame, words)) = read_frame(&mut cr).await {
                    if matches!(words[0].as_str(), "PUB" | "HPUB") && words.len() >= 4 {
                        let mut s = st.lock().unwrap();
                        if let Some((subject, delay)) = s.armed.take() {
                            if words[1] == subject {
                                s.held.push((words[2].clone(), delay));
                            } else {
                                s.armed = Some((subject, delay));
                            }
                        }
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
            while let Some((frame, words)) = read_frame(&mut sr).await {
                let held = matches!(words[0].as_str(), "MSG" | "HMSG")
                    .then(|| {
                        let mut s = st.lock().unwrap();
                        let i = s.held.iter().position(|(r, _)| *r == words[1])?;
                        Some(s.held.remove(i).1)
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

#[path = "live/hub.rs"]
mod hub;
#[path = "live/lease.rs"]
mod lease;
#[path = "live/notes.rs"]
mod notes;
#[path = "live/state.rs"]
mod state;
#[path = "live/usage.rs"]
mod usage;
