use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use hgl_ai_config::lan::{Lan, Peer};

use super::*;
use crate::system::{key_set, parse_via};

fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(a, b, c, d))
}
fn ssh(ip: IpAddr) -> SocketAddr {
    SocketAddr::new(ip, 22)
}

// Private addresses are built, not written: tracked files carry no deployment addresses.
fn wired() -> IpAddr {
    v4(10, 0, 0, 5)
}
fn wifi() -> IpAddr {
    v4(10, 0, 1, 5)
}

#[derive(Default)]
struct Fake {
    via: Option<IpAddr>,
    answers: HashSet<SocketAddr>,
    /// Absent: verified.
    identity: HashMap<SocketAddr, Identity>,
    via_calls: AtomicUsize,
    probed: Mutex<Vec<SocketAddr>>,
    checked: Mutex<Vec<SocketAddr>>,
}

impl Fake {
    fn answering(mut self, ips: &[IpAddr]) -> Self {
        self.answers.extend(ips.iter().map(|ip| ssh(*ip)));
        self
    }
    fn via(mut self, ip: IpAddr) -> Self {
        self.via = Some(ip);
        self
    }
    fn identity(mut self, ip: IpAddr, id: Identity) -> Self {
        self.identity.insert(ssh(ip), id);
        self
    }
    fn probes(&self) -> usize {
        self.probed.lock().unwrap().len()
    }
}

impl Probe for Fake {
    async fn via(&self, _peer: &str) -> Option<IpAddr> {
        self.via_calls.fetch_add(1, Ordering::SeqCst);
        self.via
    }
    async fn answers(&self, addr: SocketAddr) -> bool {
        self.probed.lock().unwrap().push(addr);
        self.answers.contains(&addr)
    }
    async fn identity(&self, _peer: &str, addr: SocketAddr, _s: Service) -> Identity {
        self.checked.lock().unwrap().push(addr);
        self.identity
            .get(&addr)
            .cloned()
            .unwrap_or(Identity::Verified)
    }
}

fn lan(peers: Vec<Peer>) -> Lan {
    Lan {
        peers,
        ..Lan::default()
    }
}

fn peer(endpoints: Vec<IpAddr>, via: bool) -> Peer {
    Peer {
        name: "peer-a".into(),
        endpoints,
        via,
    }
}

const SSH: Service = Service::Ssh(22);

#[tokio::test]
async fn lan_with_the_right_key_is_chosen() {
    let r = Resolver::new(
        Lan::default(),
        Fake::default().via(wired()).answering(&[wired()]),
    );
    let res = r.resolve("peer-a", SSH).await;
    assert_eq!(res.path, Path::Lan(ssh(wired())));
    assert_eq!(res.source(), Some(Source::Via));
    assert_eq!(
        res.to_string(),
        format!("peer-a ssh port 22: lan {} (tailscale-via)", ssh(wired()))
    );
}

/// A log sink for one test: the subscriber is this thread's only.
#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Sink {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn lan_with_the_wrong_key_falls_back_and_logs() {
    let sink = Sink::default();
    let writer = sink.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let r = Resolver::new(
        Lan::default(),
        Fake::default()
            .via(wired())
            .answering(&[wired()])
            .identity(wired(), Identity::Mismatch("host key differs".into())),
    );
    let res = r.resolve("peer-a", SSH).await;
    assert_eq!(res.path, Path::Tailscale);
    assert_eq!(
        res.candidates[0].outcome,
        Outcome::Mismatch("host key differs".into())
    );
    assert_eq!(res.to_string(), "peer-a ssh port 22: tailscale");
    let log = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("WARN"), "{log}");
    assert!(
        log.contains("LAN endpoint is not peer-a: host key differs; not used"),
        "{log}"
    );
    assert!(log.contains(&ssh(wired()).to_string()), "{log}");
}

#[tokio::test]
async fn silent_lan_falls_back_without_an_identity_check() {
    let r = Resolver::new(Lan::default(), Fake::default().via(wired()));
    let res = r.resolve("peer-a", SSH).await;
    assert_eq!(res.path, Path::Tailscale);
    assert_eq!(res.candidates[0].outcome, Outcome::Silent);
    assert!(r.probe.checked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn tailscale_only_peer() {
    let r = Resolver::new(Lan::default(), Fake::default());
    let res = r.resolve("peer-a", SSH).await;
    assert_eq!(res.path, Path::Tailscale);
    assert!(res.candidates.is_empty());
    assert_eq!(r.probe.probes(), 0);
}

#[tokio::test]
async fn unpinned_key_falls_back() {
    let r = Resolver::new(
        Lan::default(),
        Fake::default()
            .via(wired())
            .answering(&[wired()])
            .identity(wired(), Identity::Unverified("no host key pinned".into())),
    );
    assert_eq!(r.resolve("peer-a", SSH).await.path, Path::Tailscale);
}

#[tokio::test]
async fn a_via_endpoint_off_the_lan_is_not_probed() {
    for ip in [v4(100, 70, 1, 2), v4(203, 0, 113, 9)] {
        let r = Resolver::new(Lan::default(), Fake::default().via(ip).answering(&[ip]));
        let res = r.resolve("peer-a", SSH).await;
        assert_eq!(res.path, Path::Tailscale);
        assert_eq!(res.candidates[0].outcome, Outcome::NotLan);
        assert_eq!(r.probe.probes(), 0);
    }
}

/// A two-NIC peer whose Tailscale endpoint is its Wi-Fi address: the configured wired
/// address wins, and the Wi-Fi one is not even probed.
#[tokio::test]
async fn wired_is_preferred_over_wifi() {
    let r = Resolver::new(
        lan(vec![peer(vec![wired()], true)]),
        Fake::default().via(wifi()).answering(&[wired(), wifi()]),
    );
    let res = r.resolve("peer-a.tail0.example", SSH).await;
    assert_eq!(res.path, Path::Lan(ssh(wired())));
    assert_eq!(res.source(), Some(Source::Config));
    assert_eq!(res.candidates[1].addr, ssh(wifi()));
    assert_eq!(res.candidates[1].outcome, Outcome::Skipped);
    assert_eq!(*r.probe.probed.lock().unwrap(), vec![ssh(wired())]);
}

#[tokio::test]
async fn wifi_serves_when_wired_is_silent_unless_via_is_off() {
    let fake = || Fake::default().via(wifi()).answering(&[wifi()]);
    let r = Resolver::new(lan(vec![peer(vec![wired()], true)]), fake());
    let res = r.resolve("peer-a", SSH).await;
    assert_eq!(res.path, Path::Lan(ssh(wifi())));
    assert_eq!(res.candidates[0].outcome, Outcome::Silent);

    let r = Resolver::new(lan(vec![peer(vec![wired()], false)]), fake());
    let res = r.resolve("peer-a", SSH).await;
    assert_eq!(res.path, Path::Tailscale);
    assert_eq!(r.probe.via_calls.load(Ordering::SeqCst), 0);
    assert_eq!(res.candidates.len(), 1);
}

#[tokio::test]
async fn configured_order_wins_among_passing_endpoints() {
    let (a, b) = (v4(192, 168, 9, 2), v4(192, 168, 9, 3));
    let r = Resolver::new(
        lan(vec![peer(vec![a, b], true)]),
        Fake::default().via(b).answering(&[a, b]),
    );
    let res = r.resolve("peer-a", SSH).await;
    assert_eq!(res.path, Path::Lan(ssh(a)));
    let outcomes: Vec<_> = res.candidates.iter().map(|c| c.outcome.clone()).collect();
    // The via endpoint repeats a configured one: listed once.
    assert_eq!(outcomes, vec![Outcome::Chosen, Outcome::Usable]);
}

#[tokio::test]
async fn a_name_that_is_not_dns_is_not_probed() {
    let r = Resolver::new(Lan::default(), Fake::default().via(wired()));
    for bad in ["-oProxyCommand=x", "a b", ""] {
        assert_eq!(r.resolve(bad, SSH).await.path, Path::Tailscale);
    }
    assert_eq!(r.probe.via_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn lan_paths_are_cached_longer_than_fallbacks() {
    let r = Resolver::new(
        Lan::default(),
        Fake::default().via(wired()).answering(&[wired()]),
    );
    assert!(!r.resolve("peer-a", SSH).await.cached);
    let again = r.resolve("PEER-A", SSH).await;
    assert!(again.cached);
    assert_eq!(again.path, Path::Lan(ssh(wired())));
    assert!(again.to_string().ends_with("(cached)"));
    tokio::time::advance(FALLBACK_TTL * 2).await;
    assert!(r.resolve("peer-a", SSH).await.cached);
    // Another service is its own entry.
    assert!(!r.resolve("peer-a", Service::Tls(443)).await.cached);
    tokio::time::advance(LAN_TTL).await;
    assert!(!r.resolve("peer-a", SSH).await.cached);
    assert_eq!(r.probe.via_calls.load(Ordering::SeqCst), 3);
}

#[tokio::test(start_paused = true)]
async fn fallbacks_expire_soon_and_forget_drops_a_path() {
    let r = Resolver::new(Lan::default(), Fake::default().via(wired()));
    assert_eq!(r.resolve("peer-a", SSH).await.path, Path::Tailscale);
    assert!(r.resolve("peer-a", SSH).await.cached);
    tokio::time::advance(FALLBACK_TTL).await;
    assert!(!r.resolve("peer-a", SSH).await.cached);
    r.forget("Peer-A");
    assert!(!r.resolve("peer-a", SSH).await.cached);
    assert_eq!(r.probe.via_calls.load(Ordering::SeqCst), 3);
}

#[test]
fn via_parsing() {
    let direct = "pong from peer-a (100.70.1.2) via DERP(fra) in 23ms\n\
                  pong from peer-a (100.70.1.2) via 192.0.2.4:41641 in 1ms\n";
    assert_eq!(parse_via(direct), Some(v4(192, 0, 2, 4)));
    let relayed = "pong from peer-a (100.70.1.2) via DERP(fra) in 23ms\n";
    assert_eq!(parse_via(relayed), None);
    assert_eq!(
        parse_via("pong from peer-a (fd7a::1) via [2001:db8::4]:41641 in 1ms"),
        "2001:db8::4".parse().ok()
    );
    assert_eq!(parse_via("no reply\n"), None);
}

#[test]
fn key_lines() {
    let known = "# Host peer-a found: line 3\n\
                 peer-a ssh-ed25519 AAAAkeyA\n\
                 |1|salt|hash ecdsa-sha2-nistp256 AAAAkeyB\n\
                 @revoked peer-a ssh-rsa AAAAkeyC\n";
    let keys = key_set(known);
    assert_eq!(keys.len(), 2);
    assert!(keys.contains(&("ssh-ed25519".into(), "AAAAkeyA".into())));
    let scanned = key_set("192.0.2.4 ssh-ed25519 AAAAkeyA\n");
    assert!(!scanned.is_disjoint(&keys));
    assert!(key_set("192.0.2.4 ssh-rsa AAAAkeyC\n").is_disjoint(&keys));
}

#[tokio::test]
async fn relay_ends_when_the_far_end_closes() {
    let (near, mut far) = tokio::io::duplex(1024);
    let (mut input, input_end) = tokio::io::duplex(1024);
    let mut output = Vec::new();
    let relay = proxy::relay(input_end, &mut output, near);
    let far_end = async {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        input.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        far.read_exact(&mut buf).await.unwrap();
        far.write_all(b"world").await.unwrap();
        drop(far);
        buf
    };
    // `input` stays open: the far end's close alone ends the relay.
    let (res, got) = tokio::join!(relay, far_end);
    res.unwrap();
    assert_eq!(&got, b"hello");
    assert_eq!(output, b"world");
    drop(input);
}

/// A builder service resolves from spawned tasks (slice 2): the future must be `Send`.
#[test]
fn resolve_is_send() {
    fn send<T: Send>(_: T) {}
    let r = Resolver::new(Lan::default(), Fake::default());
    send(r.resolve("peer-a", SSH));
    send(proxy::connect(&r, "peer-a", SSH));
}
