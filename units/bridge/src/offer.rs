//! What this host offers for turns, `doc.bridge.offer.<host>` (hgl-ai#9013).
//!
//! Written from the load loop beside `doc.bridge.load.<host>`, using the same
//! machine reading for processors and memory so the two documents agree.
use super::*;
use kit::fleet::{Hosts, Kind, Machine, Offer, Takes};
use std::io;
use tokio::sync::watch;

/// What the seat loop shares with the load loop for the offer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub places: u32,
    pub used: u32,
    pub takes: Takes,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            places: Hosts::default().places("", Kind::Turn),
            used: 0,
            takes: Takes::Yes,
        }
    }
}

/// Live turn capacity and availability, updated by the seat loop and read by
/// the load loop at each sample.
#[derive(Clone)]
pub(super) struct State(Arc<watch::Sender<Snapshot>>);

impl Default for State {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(Snapshot::default())))
    }
}

impl State {
    pub fn update(&self, next: Snapshot) {
        self.0.send_if_modified(|current| {
            if *current == next {
                return false;
            }
            *current = next;
            true
        });
    }

    pub fn snapshot(&self) -> Snapshot {
        self.0.borrow().clone()
    }
}

pub(super) fn stopped_takes() -> Takes {
    Takes::No {
        why: "drain: stopped until host restarts".into(),
    }
}

/// Cap a reason to fit the `offer.v1` `takes.no.why` 1024-character limit.
pub(super) fn takes_no(prefix: &str, reason: &str) -> Takes {
    const MAX: usize = 1024;
    let reason = reason.trim();
    let mut why = if reason.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}: {reason}")
    };
    if why.chars().count() > MAX {
        why = why.chars().take(MAX).collect();
    }
    Takes::No { why }
}

fn platform() -> io::Result<String> {
    match std::env::consts::OS {
        "linux" | "macos" | "windows" => Ok(std::env::consts::OS.to_owned()),
        other => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("unsupported platform: {other}"),
        )),
    }
}

fn arch() -> io::Result<String> {
    match std::env::consts::ARCH {
        "x86_64" | "aarch64" => Ok(std::env::consts::ARCH.to_owned()),
        other => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("unsupported arch: {other}"),
        )),
    }
}

/// Build the offer's machine facts from the load reading, falling back to the
/// kit's system probe where the reading lacked cores or total memory.
fn machine_from(reading: &load::system::Reading) -> io::Result<(Machine, Option<u64>)> {
    let cores = reading
        .cores
        .filter(|&c| c > 0)
        .map(|c| u32::try_from(c).unwrap_or(u32::MAX));
    let memory = reading.memory.filter(|room| room.total > 0);
    let (platform, arch, fallback_cores, fallback_memory) = match (cores, memory) {
        (Some(_), Some(_)) => (platform()?, arch()?, 0, 0),
        _ => {
            let system = kit::fleet::offer::machine()?;
            (
                system.platform,
                system.arch,
                system.cores,
                system.memory_bytes,
            )
        }
    };
    let cores = cores.unwrap_or(fallback_cores);
    let (memory_bytes, memory_available_bytes) = match memory {
        Some(room) => (room.total, Some(room.total.saturating_sub(room.used))),
        None => (fallback_memory, kit::host_memory::available().ok()),
    };
    Ok((
        Machine {
            platform,
            arch,
            cores,
            memory_bytes,
        },
        memory_available_bytes,
    ))
}

/// Build the turn offer for this host from the latest load reading and bridge state.
pub(super) fn build(
    host: &str,
    at: Time,
    tuning: &Tuning,
    reading: &load::system::Reading,
    snapshot: &Snapshot,
) -> io::Result<Offer> {
    let (machine, memory_available_bytes) = machine_from(reading)?;
    Ok(Offer {
        host: host.into(),
        kind: Kind::Turn,
        at,
        every_s: tuning.load_every_s,
        silent_after: Some(tuning.load_silent_after),
        machine,
        memory_available_bytes,
        tools: BTreeMap::new(),
        sdks: Default::default(),
        repos: None,
        takes: snapshot.takes.clone(),
        places: snapshot.places,
        used: snapshot.used,
        running_gates: None,
        waiting: Vec::new(),
        waiting_more: 0,
    })
}

/// Write `doc.bridge.offer.<host>` for this load sample.
pub(super) async fn write(
    hub: &dyn Hub,
    host: &str,
    at: Time,
    tuning: &Tuning,
    reading: &load::system::Reading,
    state: &State,
) -> Result<()> {
    let snapshot = state.snapshot();
    let offer = if reading.cores.is_some_and(|c| c > 0)
        && reading.memory.is_some_and(|room| room.total > 0)
    {
        build(host, at, tuning, reading, &snapshot)?
    } else {
        let reading = reading.clone();
        let host = host.to_owned();
        let tuning = *tuning;
        tokio::task::spawn_blocking(move || build(&host, at, &tuning, &reading, &snapshot))
            .await
            .context("offer machine reading failed")??
    };
    kit::fleet::offer::write(hub, "bridge", &offer).await?;
    Ok(())
}

impl Bridge {
    /// Turns running on this host right now: control seats (including topics and
    /// the deputy) plus bound workers.
    fn running_turns(&self) -> u32 {
        let seats = self
            .seats
            .values()
            .filter(|seat| seat.running.is_some() && seat.done.is_none())
            .count();
        let bound = self.bound.values().filter(|bound| bound.runs()).count();
        u32::try_from(seats + bound).unwrap_or(u32::MAX)
    }

    fn takes_work(&self) -> Takes {
        if self.state.leaving {
            return Takes::No {
                why: "stopping".into(),
            };
        }
        if self.state.stopped {
            return stopped_takes();
        }
        if let Some(hold) = self
            .state
            .holds
            .iter()
            .find(|hold| hold.restart_for(&self.opts.host))
        {
            return takes_no("drain", &hold.reason);
        }
        if let Some(hold) = self
            .state
            .holds
            .iter()
            .find(|hold| hold.host_for(&self.opts.host))
        {
            return takes_no("hold", &hold.reason);
        }
        if self.state.invalid {
            return Takes::No {
                why: passed::UNREAD.into(),
            };
        }
        Takes::Yes
    }

    /// Publish the current turn places, running turn count and availability to
    /// the load loop.
    pub(super) fn update_offer(&self) {
        self.state.offer.update(Snapshot {
            places: self.state.hosts.places(&self.opts.host, Kind::Turn),
            used: self.running_turns(),
            takes: self.takes_work(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load::{
        Load,
        store::Port,
        system::{Here, Machine as SystemMachine, Reading, Room, Volume, Work},
    };
    use kit::{
        clock::parse_stamp,
        fleet::offer::{Offer, read_all},
        testing::player::{PLAYED_HOST, Player},
    };
    use std::path::Path;

    struct FixedMachine(Reading);

    impl SystemMachine for FixedMachine {
        fn read(&self) -> Reading {
            self.0.clone()
        }

        fn work(&self, _: &Path) -> Work {
            Work::default()
        }

        fn volume(&self, _: &Path) -> Option<Volume> {
            None
        }
    }

    struct QuietPort;

    #[async_trait::async_trait]
    impl Port for QuietPort {
        async fn varz(&self, _: std::net::SocketAddr, _: u32) -> Result<Vec<u8>> {
            std::future::pending().await
        }
    }

    fn setup() -> (Player, Bus) {
        let paths = [PathBuf::from("../../contracts")];
        let p = Player::new(&paths).unwrap();
        p.clock.set(parse_stamp("20270102T120000Z").unwrap());
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(Contracts::open(&paths).unwrap())),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        (p, bus)
    }

    async fn wait_offer(p: &Player, stamp: &str) -> Offer {
        let name = Kind::Turn.doc_name(PLAYED_HOST);
        p.hub
            .until(|hub| {
                hub.writes()
                    .into_iter()
                    .rev()
                    .any(|w| w.name == name && w.value["at"] == stamp)
            })
            .await;
        let reader = p.connect(&p.identity("bridge"));
        let mut offers = read_all(&*reader, Kind::Turn).await.unwrap();
        assert_eq!(offers.len(), 1);
        offers.pop().unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn cores_and_memory_equal_the_load_reading() {
        // Real system reading: the offer reports the exact cores and memory that
        // `load::system::Here` read.
        let real = Here::new().read();
        let at = parse_stamp("20270102T120000Z").unwrap();
        let from_real = build(
            PLAYED_HOST,
            at,
            &Tuning::default(),
            &real,
            &Snapshot::default(),
        )
        .unwrap();
        let real_mem = real.memory.unwrap();
        assert_eq!(u64::from(from_real.machine.cores), real.cores.unwrap());
        assert_eq!(from_real.machine.memory_bytes, real_mem.total);
        assert_eq!(
            from_real.memory_available_bytes,
            Some(real_mem.total - real_mem.used)
        );
        let value = serde_json::to_value(&from_real).unwrap();
        assert_eq!(Offer::read_for(Kind::Turn, &value).unwrap(), from_real);

        // Through the load loop: `doc.bridge.load.<host>` and `doc.bridge.offer.<host>`
        // agree on cores, total memory, available memory, cadence and timestamp.
        let (p, bus) = setup();
        let scripted = Reading {
            cores: Some(12),
            memory: Some(Room {
                used: 256_000,
                total: 1_024_000,
            }),
            ..Reading::default()
        };
        let tuning = tuning::Shown::default();
        let state = State::default();
        let _load = Load::with_offer(
            &bus,
            PLAYED_HOST,
            None,
            &tuning,
            Arc::new(FixedMachine(scripted)),
            Arc::new(QuietPort),
            state,
        );
        let offer = wait_offer(&p, "20270102T120000Z").await;
        let load_doc = bus
            .hub
            .doc_get(&format!("doc.bridge.load.{PLAYED_HOST}"))
            .await
            .unwrap()
            .unwrap()
            .value;
        assert_eq!(
            u64::from(offer.machine.cores),
            load_doc["now"]["cores"].as_u64().unwrap()
        );
        assert_eq!(
            offer.machine.memory_bytes,
            load_doc["now"]["mem_total_bytes"].as_u64().unwrap()
        );
        assert_eq!(
            offer.memory_available_bytes,
            Some(
                load_doc["now"]["mem_total_bytes"].as_u64().unwrap()
                    - load_doc["now"]["mem_used_bytes"].as_u64().unwrap()
            )
        );
        assert_eq!(offer.every_s, load_doc["every_s"].as_u64().unwrap() as u32);
        assert_eq!(
            offer.silent_after,
            Some(load_doc["silent_after"].as_u64().unwrap() as u32)
        );
        assert_eq!(utc_stamp(offer.at), load_doc["at"].as_str().unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn live_places_used_and_takes_flow_into_the_offer() {
        let (p, bus) = setup();
        let reading = Reading {
            cores: Some(8),
            memory: Some(Room {
                used: 40,
                total: 100,
            }),
            ..Reading::default()
        };
        let tuning = tuning::Shown::default();
        let state = State::default();
        let _load = Load::with_offer(
            &bus,
            PLAYED_HOST,
            None,
            &tuning,
            Arc::new(FixedMachine(reading)),
            Arc::new(QuietPort),
            state.clone(),
        );

        let first = wait_offer(&p, "20270102T120000Z").await;
        assert_eq!(first.host, PLAYED_HOST);
        assert_eq!(first.kind, Kind::Turn);
        assert_eq!(first.places, 6);
        assert_eq!(first.used, 0);
        assert_eq!(first.takes, Takes::Yes);
        assert!(first.tools.is_empty());
        assert!(first.sdks.is_empty());
        assert_eq!(first.repos, None);
        assert_eq!(first.running_gates, None);
        assert!(first.waiting.is_empty());
        assert_eq!(first.waiting_more, 0);

        state.update(Snapshot {
            places: 4,
            used: 2,
            takes: Takes::No {
                why: "drain: host update".into(),
            },
        });
        p.clock.advance(chrono::Duration::seconds(30));
        let second = wait_offer(&p, "20270102T120030Z").await;
        assert_eq!(second.places, 4);
        assert_eq!(second.used, 2);
        assert_eq!(
            second.takes,
            Takes::No {
                why: "drain: host update".into(),
            }
        );

        // Closing by places = 0 keeps takes = Yes, matching the contract example.
        state.update(Snapshot {
            places: 0,
            used: 0,
            takes: Takes::Yes,
        });
        p.clock.advance(chrono::Duration::seconds(30));
        let third = wait_offer(&p, "20270102T120100Z").await;
        assert_eq!(third.places, 0);
        assert_eq!(third.used, 0);
        assert_eq!(third.takes, Takes::Yes);
    }

    #[tokio::test(start_paused = true)]
    async fn bridge_updates_offer_from_rules_turns_holds_and_stop() {
        let (_p, bus) = setup();
        let dir = tempfile::tempdir().unwrap();
        let opts = Options {
            host: PLAYED_HOST.into(),
            roles: dir.path().join("roles"),
            data_dir: dir.path().to_path_buf(),
            staged: None,
            tree: None,
            models: Default::default(),
            adaptors: Default::default(),
            tuning: Default::default(),
            hub: None,
            logins: Default::default(),
            file: None,
            played: None,
            played_tree: None,
            played_command: None,
            played_user: Some("played-user".into()),
        };
        let boot = service::Boot::new(bus.hub.clock().now(), None);
        let drain = service::Drain::load(&bus, PLAYED_HOST, &boot)
            .await
            .unwrap();
        let mut bridge = Bridge {
            shown: Default::default(),
            waiting: Default::default(),
            accounts: Default::default(),
            claims: Default::default(),
            drain,
            opts,
            boot,
            seats: BTreeMap::new(),
            state: Default::default(),
            bound: BTreeMap::new(),
            astray: Default::default(),
            binds: Vec::new(),
            chores: Default::default(),
            turns: Turns::new(),
            bus,
        };

        let reload = async |bridge: &mut Bridge, rev: u64, value: Value| {
            bridge
                .reload(Doc {
                    name: RULES.into(),
                    value,
                    revision: Revision(rev),
                    created: bridge.bus.hub.clock().now(),
                })
                .await
                .unwrap();
        };

        // Rules with hosts.places override, a control seat, and a seat-only hold: still takes work.
        reload(
            &mut bridge,
            1,
            json!({
                "accounts": {"login": {"host": PLAYED_HOST, "user": "played-user", "runtime": "codex"}},
                "models": {"model-a": {"family": "gpt"}},
                "seat": [{"name": "desk", "role": "designer", "model": "model-a", "account": "login"}],
                "hosts": {
                    "places": {
                        "default": {"turn": 5},
                        "by_host": {PLAYED_HOST: {"turn": 3}}
                    }
                },
                "dispatch_hold": {
                    "holds": [{
                        "id": 1,
                        "by": "operator",
                        "reason": "only desk",
                        "at": "20270102T120000Z",
                        "host": PLAYED_HOST,
                        "seats": ["desk"]
                    }]
                }
            }),
        )
        .await;
        assert_eq!(
            bridge.state.offer.snapshot(),
            Snapshot {
                places: 3,
                used: 0,
                takes: Takes::Yes,
            }
        );

        // Running turns on both control seats and bound workers count toward `used`.
        let (tx1, _rx1) = mpsc::channel(1);
        bridge.seats.get_mut("desk").unwrap().running = Some(RunningTurn::played("turn-1", tx1));
        let worker_name = "worker.impl.demo.12";
        let mut worker = bound::Bound::open(&bridge.bus, worker_name, Value::Null, Revision(0));
        let (tx2, _rx2) = mpsc::channel(1);
        worker.running = Some(RunningTurn::played("turn-2", tx2));
        bridge.bound.insert(worker_name.into(), worker);
        bridge.list_unread();
        assert_eq!(bridge.state.offer.snapshot().used, 2);

        // A turn whose process ended (waiting to write its end) is no longer running.
        bridge.seats.get_mut("desk").unwrap().done = Some(TurnOut::failed("test"));
        bridge.list_unread();
        assert_eq!(bridge.state.offer.snapshot().used, 1);

        bridge.cut_short().await;
        assert_eq!(bridge.state.offer.snapshot().used, 0);

        // Host-scoped hold closes takes with "hold: ...".
        reload(
            &mut bridge,
            2,
            json!({
                "hosts": {"places": {"default": {"turn": 5}}},
                "dispatch_hold": {
                    "holds": [{
                        "id": 2,
                        "by": "operator",
                        "reason": "disk check",
                        "at": "20270102T120000Z",
                        "covers": {"kind": "host", "host": PLAYED_HOST}
                    }]
                }
            }),
        )
        .await;
        assert_eq!(
            bridge.state.offer.snapshot(),
            Snapshot {
                places: 5,
                used: 0,
                takes: Takes::No {
                    why: "hold: disk check".into(),
                },
            }
        );

        // Restart drain hold takes precedence over host hold.
        reload(
            &mut bridge,
            3,
            json!({
                "dispatch_hold": {
                    "holds": [{
                        "id": 3,
                        "by": "operator",
                        "reason": "kernel update",
                        "at": "20270102T120000Z",
                        "host": PLAYED_HOST,
                        "restart": true
                    }]
                }
            }),
        )
        .await;
        assert_eq!(
            bridge.state.offer.snapshot(),
            Snapshot {
                places: 6,
                used: 0,
                takes: Takes::No {
                    why: "drain: kernel update".into(),
                },
            }
        );

        // Bad hosts section keeps previous hosts and warns in settings health.
        reload(
            &mut bridge,
            4,
            json!({
                "hosts": {
                    "places": {"by_host": {"Bad.Host": {"turn": 2}}}
                }
            }),
        )
        .await;
        assert_eq!(bridge.state.offer.snapshot().places, 6);
        assert!(bridge.shown.check().line().starts_with("warn"));

        // Invalid rules close takes.
        reload(&mut bridge, 5, json!({"hosts": {"places": "bad"}})).await;
        assert_eq!(
            bridge.state.offer.snapshot().takes,
            Takes::No {
                why: passed::UNREAD.into(),
            }
        );

        // Stopped boot and leaving close takes.
        bridge.state.invalid = false;
        bridge.state.stopped = true;
        bridge.update_offer();
        assert_eq!(bridge.state.offer.snapshot().takes, stopped_takes());

        bridge.state.leaving = true;
        bridge.update_offer();
        assert_eq!(
            bridge.state.offer.snapshot().takes,
            Takes::No {
                why: "stopping".into(),
            }
        );
    }

    #[test]
    fn fallback_machine_and_reason_cap_produce_valid_offers() {
        let at = parse_stamp("20270102T120000Z").unwrap();
        let offer = build(
            PLAYED_HOST,
            at,
            &Tuning::default(),
            &Reading::default(),
            &Snapshot {
                places: 6,
                used: 1,
                takes: takes_no("drain", &"é".repeat(1200)),
            },
        )
        .unwrap();
        assert!(offer.machine.cores >= 1);
        assert!(offer.machine.memory_bytes >= 1);
        match &offer.takes {
            Takes::No { why } => assert_eq!(why.chars().count(), 1024),
            Takes::Yes => panic!("expected Takes::No"),
        }
        let value = serde_json::to_value(&offer).unwrap();
        assert_eq!(Offer::read_for(Kind::Turn, &value).unwrap(), offer);
        assert_eq!(
            takes_no("drain", "   "),
            Takes::No {
                why: "drain".into(),
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_offer_write_failure_warns_without_stopping_load_writes() {
        let (p, bus) = setup();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        std::fs::write(&file, "[tree]\nwork_root = '/work'\n").unwrap();
        let reading = Reading {
            cores: Some(8),
            memory: Some(Room {
                used: 40,
                total: 100,
            }),
            ..Reading::default()
        };
        let tuning = tuning::Shown::default();
        let load = Load::with_offer(
            &bus,
            PLAYED_HOST,
            Some(file),
            &tuning,
            Arc::new(FixedMachine(reading)),
            Arc::new(QuietPort),
            State::default(),
        );
        wait_offer(&p, "20270102T120000Z").await;

        let offer_key = Kind::Turn.doc_name(PLAYED_HOST);
        let load_key = format!("doc.bridge.load.{PLAYED_HOST}");
        p.hub.cut(&offer_key, 0);
        p.clock.advance(chrono::Duration::seconds(30));
        p.hub
            .until(|hub| {
                hub.writes()
                    .into_iter()
                    .rev()
                    .any(|w| w.name == load_key && w.value["at"] == "20270102T120030Z")
            })
            .await;
        let line = load
            .wait_check(|line| line.contains("offer not written"))
            .await;
        assert!(line.starts_with("warn"), "{line}");

        p.clock.advance(chrono::Duration::seconds(30));
        let recovered = wait_offer(&p, "20270102T120100Z").await;
        assert_eq!(utc_stamp(recovered.at), "20270102T120100Z");
        let line = load.wait_check(|line| line.starts_with("ok")).await;
        assert!(line.contains("last written: 20270102T120100Z"), "{line}");
    }
}
