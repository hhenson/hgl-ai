use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::config::lan::{Lan, Peer};
use crate::lan::{Identity, Probe, Resolver, Service};

use super::{Dial, Target, connect, target};

const PEER: &str = "peer-a.example.ts.net";

// Private addresses are built, not written: tracked files carry no deployment addresses.
fn wired() -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))
}

/// Answers on `answers`; every answering endpoint holds the pinned key unless `wrong_key`.
#[derive(Default)]
struct Fake {
    answers: HashSet<SocketAddr>,
    wrong_key: bool,
    probes: AtomicUsize,
}

impl Probe for Fake {
    async fn via(&self, _peer: &str) -> Option<IpAddr> {
        None
    }
    async fn answers(&self, addr: SocketAddr) -> bool {
        self.probes.fetch_add(1, Ordering::SeqCst);
        self.answers.contains(&addr)
    }
    async fn identity(&self, _peer: &str, _addr: SocketAddr, _s: Service) -> Identity {
        if self.wrong_key {
            Identity::Mismatch("another host key".into())
        } else {
            Identity::Verified
        }
    }
}

fn resolver(port: u16, answering: bool) -> Resolver<Fake> {
    resolver_with(port, answering, false)
}

fn resolver_with(port: u16, answering: bool, wrong_key: bool) -> Resolver<Fake> {
    let lan = Lan {
        peers: vec![Peer {
            name: PEER.into(),
            endpoints: vec![wired()],
            via: false,
        }],
        ..Lan::default()
    };
    let mut fake = Fake {
        wrong_key,
        ..Fake::default()
    };
    if answering {
        fake.answers.insert(SocketAddr::new(wired(), port));
    }
    Resolver::new(lan, fake)
}

fn peer(port: u16) -> Target {
    Target {
        name: PEER.into(),
        port,
        own: None,
    }
}

/// Dials in order; each answers from `results` (the rest succeed).
struct Script {
    dials: Mutex<Vec<Dial>>,
    results: Mutex<Vec<Result<(), String>>>,
}

impl Script {
    fn new(results: Vec<Result<(), String>>) -> Self {
        Self {
            dials: Mutex::new(Vec::new()),
            results: Mutex::new(results.into_iter().rev().collect()),
        }
    }
    async fn dial(&self, d: Dial) -> Result<(), String> {
        self.dials.lock().unwrap().push(d);
        self.results.lock().unwrap().pop().unwrap_or(Ok(()))
    }
    fn dials(&self) -> Vec<Dial> {
        self.dials.lock().unwrap().clone()
    }
}

fn lan_dial(port: u16, key_alias: &str) -> Dial {
    Dial::Lan {
        addr: SocketAddr::new(wired(), port),
        key_alias: key_alias.into(),
    }
}

#[tokio::test]
async fn off_port_22_the_key_alias_is_the_bracketed_pin() {
    let r = resolver(2200, true);
    let s = Script::new(vec![]);
    connect(&r, "win1", Some(&peer(2200)), |d| s.dial(d))
        .await
        .unwrap();
    assert_eq!(s.dials(), vec![lan_dial(2200, &format!("[{PEER}]:2200"))]);
}

#[tokio::test]
async fn a_lan_master_that_does_not_come_up_falls_back_to_tailscale_and_is_forgotten() {
    let r = resolver(22, true);
    let s = Script::new(vec![Err("Connection timed out".into())]);
    let path = connect(&r, "win1", Some(&peer(22)), |d| s.dial(d))
        .await
        .unwrap();
    assert_eq!(s.dials(), vec![lan_dial(22, PEER), Dial::Alias]);
    assert_eq!(
        path,
        format!(
            "{PEER} ssh port 22: tailscale (lan {} failed)",
            SocketAddr::new(wired(), 22)
        )
    );
    // Forgotten: the next connect probes again, not the cached LAN path.
    let probes = r_probes(&r);
    let s = Script::new(vec![]);
    let path = connect(&r, "win1", Some(&peer(22)), |d| s.dial(d))
        .await
        .unwrap();
    assert_eq!(r_probes(&r), probes + 1);
    assert!(!path.contains("cached"), "{path}");
}

fn r_probes(r: &Resolver<Fake>) -> usize {
    r.probe().probes.load(Ordering::SeqCst)
}

#[tokio::test]
async fn a_silent_lan_endpoint_dials_the_alias() {
    let r = resolver(22, false);
    let s = Script::new(vec![]);
    let path = connect(&r, "win1", Some(&peer(22)), |d| s.dial(d))
        .await
        .unwrap();
    assert_eq!(s.dials(), vec![Dial::Alias]);
    assert_eq!(path, format!("{PEER} ssh port 22: tailscale"));
}

#[tokio::test]
async fn a_wrong_host_key_on_the_lan_dials_the_alias() {
    let r = resolver_with(22, true, true);
    let s = Script::new(vec![]);
    let path = connect(&r, "win1", Some(&peer(22)), |d| s.dial(d))
        .await
        .unwrap();
    assert_eq!(s.dials(), vec![Dial::Alias]);
    assert!(path.ends_with(": tailscale"), "{path}");
}

#[tokio::test]
async fn an_ssh_configuration_with_its_own_route_is_not_probed() {
    let r = resolver(22, true);
    let s = Script::new(vec![]);
    let t = Target {
        own: Some("proxycommand is set".into()),
        ..peer(22)
    };
    let path = connect(&r, "win1", Some(&t), |d| s.dial(d)).await.unwrap();
    assert_eq!(s.dials(), vec![Dial::Alias]);
    assert_eq!(path, "ssh alias (proxycommand is set)");
    assert_eq!(r_probes(&r), 0);
    let path = connect(&r, "win1", None, |d| s.dial(d)).await.unwrap();
    assert!(path.starts_with("ssh alias"), "{path}");
    assert_eq!(r_probes(&r), 0);
}

#[tokio::test]
async fn a_failed_tailscale_dial_is_the_error() {
    let r = resolver(22, true);
    let s = Script::new(vec![Err("lan down".into()), Err("tailscale down".into())]);
    let e = connect(&r, "win1", Some(&peer(22)), |d| s.dial(d))
        .await
        .unwrap_err();
    assert_eq!(e, "tailscale down");
}

#[test]
fn the_ssh_master_command_applies_the_selected_dial() {
    use crate::exec::ssh::Conn;

    let tmp = tempfile::tempdir().unwrap();
    let conn = Conn::scripted_master("ssh".into(), tmp.path());
    let lan = conn.master_command(&lan_dial(22, PEER));
    let args: Vec<_> = lan.get_args().collect();
    for option in [
        format!("HostName={}", wired()),
        "Port=22".into(),
        format!("HostKeyAlias={PEER}"),
        "ControlMaster=yes".into(),
    ] {
        assert!(
            args.windows(2).any(|pair| pair == ["-o", option.as_str()]),
            "{args:?}"
        );
    }
    assert_eq!(args.last().copied(), Some(conn.alias().as_ref()));

    let alias = conn.master_command(&Dial::Alias);
    assert!(
        !alias
            .get_args()
            .any(|arg| arg.to_string_lossy().starts_with("HostName="))
    );
    assert_eq!(alias.get_args().last(), Some(conn.alias().as_ref()));
}

#[test]
fn a_lan_dial_names_the_address_and_checks_the_key_by_name() {
    assert!(Dial::Alias.opts().is_empty());
    assert_eq!(
        lan_dial(2200, "[peer-a]:2200").opts(),
        vec![
            format!("HostName={}", wired()),
            "Port=2200".to_string(),
            "HostKeyAlias=[peer-a]:2200".to_string(),
            "CheckHostIP=no".to_string(),
        ]
    );
}

#[test]
fn ssh_g_output_names_the_target() {
    let t = target(&format!(
        "user hgl\nhostname {PEER}\nport 2200\nbatchmode no\n"
    ))
    .unwrap();
    assert_eq!(t, peer(2200));
    assert_eq!(t.key_alias(), format!("[{PEER}]:2200"));
    assert_eq!(
        target(&format!("hostname {PEER}\nport 22\n"))
            .unwrap()
            .key_alias(),
        PEER
    );
    // `none` turns a route off.
    let t = target(&format!("hostname {PEER}\nport 22\nproxycommand none\n")).unwrap();
    assert_eq!(t.own, None);
    for own in [
        "proxycommand nc %h %p",
        "proxyjump bastion",
        "hostkeyalias other",
    ] {
        let t = target(&format!("hostname {PEER}\nport 22\n{own}\n")).unwrap();
        assert!(t.own.is_some(), "{own}");
    }
    let t = target(&format!(
        "hostname {}\nport 22\n",
        Ipv4Addr::new(100, 64, 0, 7)
    ))
    .unwrap();
    assert_eq!(
        t.own.as_deref(),
        Some("hostname is an address, not a Tailscale name")
    );
    assert_eq!(target("port 22\n"), None);
    assert_eq!(target(&format!("hostname {PEER}\n")), None);
    assert_eq!(target(&format!("hostname {PEER}\nport 22\nport x\n")), None);
}

/// Keep the LAN choice cached across the two connections regardless of host load.
#[tokio::test(start_paused = true)]
async fn a_master_takes_the_lan_path_and_falls_back_to_tailscale() {
    let r = resolver(22, true);
    let target = peer(22);
    let s = Script::new(vec![Ok(()), Err("lan down".into()), Ok(())]);
    let lan = lan_dial(22, PEER);
    let addr = SocketAddr::new(wired(), 22);

    let path = connect(&r, "win1", Some(&target), |d| s.dial(d))
        .await
        .unwrap();
    assert_eq!(path, format!("{PEER} ssh port 22: lan {addr} (config)"));
    assert_eq!(s.dials(), std::slice::from_ref(&lan));
    let probes = r_probes(&r);

    let path = connect(&r, "win1", Some(&target), |d| s.dial(d))
        .await
        .unwrap();
    assert_eq!(r_probes(&r), probes);
    assert_eq!(s.dials(), [lan.clone(), lan, Dial::Alias]);
    assert_eq!(
        path,
        format!("{PEER} ssh port 22: tailscale (lan {addr} failed)")
    );
}

/// v2 tests/proxy.rs. The child and its control checks use wall-clock deadlines.
#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_process_master_dials_lan_then_falls_back_to_tailscale() {
    use crate::exec::ssh::Conn;
    use std::fs;
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().canonicalize().unwrap();
    let program = state.join("ssh");
    // A child copies it: a program that a fork of this process has open for writing does not
    // start (ETXTBSY).
    let copied = std::process::Command::new("cp")
        .arg("tests/support/master-ssh")
        .arg(&program)
        .status();
    assert!(copied.unwrap().success());
    let conn = Conn::scripted_master(program, &state);
    let ip = wired();
    let r = resolver(22, true);
    let target = peer(22);
    let dial = |d: Dial| {
        let c = conn.clone();
        async move {
            tokio::task::spawn_blocking(move || c.connect_via(&d))
                .await
                .unwrap()
        }
    };
    let dials = || {
        fs::read_to_string(state.join("dials"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let path = connect(&r, "win1", Some(&target), dial).await.unwrap();
    assert!(path.contains(&format!(": lan {ip}:22")), "{path}");
    assert_eq!(dials(), [ip.to_string()]);
    assert!(conn.answers());
    let generation = conn.generation();
    conn.close();
    fs::write(state.join("lan-down"), "").unwrap();
    let path = connect(&r, "win1", Some(&target), dial).await.unwrap();
    assert!(
        path.ends_with(&format!(": tailscale (lan {ip}:22 failed)")),
        "{path}"
    );
    assert_eq!(dials(), [ip.to_string(), ip.to_string(), "alias".into()]);
    assert!(conn.is_reachable());
    assert!(conn.answers());
    assert!(conn.lost_since(generation));
    conn.close();
}
