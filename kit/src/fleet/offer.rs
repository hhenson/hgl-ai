//! What one host offers for one kind of work, and its waiting line (`offer.v1`,
//! `doc.builder.offer.v1`, `doc.tester.offer.v1`, `doc.bridge.offer.v1`).

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::clock::{Time, compact};
use crate::contract::{Contract, Refused};
use crate::hub::{DocRow, Hub, HubError, Result, some};

pub use super::{Asked, Class};

/// Default `silent_after` beats when absent from an offer (`offer.v1`).
pub const DEFAULT_SILENT_AFTER: u32 = 3;

/// The kind of work a host offers: builds, tests or turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Build,
    Test,
    Turn,
}

impl Kind {
    /// The unit that writes offers of this kind.
    pub const fn unit(self) -> &'static str {
        match self {
            Self::Build => "builder",
            Self::Test => "tester",
            Self::Turn => "bridge",
        }
    }

    /// The document prefix for offers of this kind (`doc.<unit>.offer.`).
    pub const fn doc_prefix(self) -> &'static str {
        match self {
            Self::Build => "doc.builder.offer.",
            Self::Test => "doc.tester.offer.",
            Self::Turn => "doc.bridge.offer.",
        }
    }

    /// The document key for one host's offer (`doc.<unit>.offer.<host>`).
    pub fn doc_name(self, host: &str) -> String {
        format!("{}{host}", self.doc_prefix())
    }
}

/// Whether a host takes new work (`offer.v1` `takes`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Takes {
    Yes,
    No { why: String },
}

/// The machine facts reported by the operating system (`offer.v1` `machine`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    pub platform: String,
    pub arch: String,
    pub cores: u32,
    pub memory_bytes: u64,
}

/// Read the machine facts from the system, never from a configuration file.
pub fn machine() -> io::Result<Machine> {
    let platform = match std::env::consts::OS {
        "linux" | "macos" | "windows" => std::env::consts::OS.to_owned(),
        other => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported platform: {other}"),
            ));
        }
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" | "aarch64" => std::env::consts::ARCH.to_owned(),
        other => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported arch: {other}"),
            ));
        }
    };
    let cores = u32::try_from(std::thread::available_parallelism()?.get()).unwrap_or(u32::MAX);
    let memory_bytes = total_memory_bytes()?;
    if memory_bytes == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "system reported zero physical memory",
        ));
    }
    Ok(Machine {
        platform,
        arch,
        cores,
        memory_bytes,
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn total_memory_bytes() -> io::Result<u64> {
    crate::host_memory::total()
}

#[cfg(windows)]
fn total_memory_bytes() -> io::Result<u64> {
    #[repr(C)]
    #[allow(dead_code)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
    }
    let mut info = MemoryStatusEx {
        dw_length: size_of::<MemoryStatusEx>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };
    // SAFETY: `info` is initialized with its exact byte size and writable.
    if unsafe { GlobalMemoryStatusEx(&mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.ull_total_phys)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn total_memory_bytes() -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "physical memory reading is unsupported on this platform",
    ))
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// One host's offer for one kind of work (`offer.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub host: String,
    pub kind: Kind,
    #[serde(with = "compact")]
    pub at: Time,
    pub every_s: u32,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub silent_after: Option<u32>,
    pub machine: Machine,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub memory_available_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tools: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub sdks: BTreeSet<String>,
    /// `None`: not known yet (absent on the wire); `Some(empty)`: known to be none.
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub repos: Option<BTreeSet<String>>,
    pub takes: Takes,
    pub places: u32,
    pub used: u32,
    /// Running gates by repository. `None`: not known (absent), which is not 0.
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub running_gates: Option<BTreeMap<String, u32>>,
    pub waiting: Vec<Asked>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub waiting_more: u32,
}

impl Offer {
    /// `silent_after`, or [`DEFAULT_SILENT_AFTER`] when absent.
    pub fn silent_after_or_default(&self) -> u32 {
        self.silent_after.unwrap_or(DEFAULT_SILENT_AFTER)
    }

    /// Validate and decode `value` against `doc.<unit>.offer.v1` for `kind`.
    pub fn read_for(kind: Kind, value: &Value) -> std::result::Result<Self, Refused> {
        match kind {
            Kind::Build => crate::contract::read::<BuilderOffer>(value).map(|o| o.0),
            Kind::Test => crate::contract::read::<TesterOffer>(value).map(|o| o.0),
            Kind::Turn => crate::contract::read::<BridgeOffer>(value).map(|o| o.0),
        }
    }
}

impl Contract for Offer {
    const ID: &'static str = "offer.v1";
    const KIND: &'static str = "offer";
    const V: u32 = 1;
}

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct BuilderOffer(Offer);

impl Contract for BuilderOffer {
    const ID: &'static str = "doc.builder.offer.v1";
    const KIND: &'static str = "doc.builder.offer";
    const V: u32 = 1;
}

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct TesterOffer(Offer);

impl Contract for TesterOffer {
    const ID: &'static str = "doc.tester.offer.v1";
    const KIND: &'static str = "doc.tester.offer";
    const V: u32 = 1;
}

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct BridgeOffer(Offer);

impl Contract for BridgeOffer {
    const ID: &'static str = "doc.bridge.offer.v1";
    const KIND: &'static str = "doc.bridge.offer";
    const V: u32 = 1;
}

/// Write `offer` to `doc.<unit>.offer.<host>` after checking it against its contract.
pub async fn write(h: &dyn Hub, unit: &str, offer: &Offer) -> Result<()> {
    let expected = offer.kind.unit();
    if unit != expected {
        return Err(HubError::Invalid(format!(
            "offer kind {:?} belongs to unit {expected}, not {unit}",
            offer.kind
        )));
    }
    let value = serde_json::to_value(offer)
        .map_err(|e| HubError::Invalid(format!("invalid offer: {e}")))?;
    Offer::read_for(offer.kind, &value)
        .map_err(|e| HubError::Invalid(format!("invalid offer: {e}")))?;
    let name = offer.kind.doc_name(&offer.host);
    for attempt in 0..2 {
        let existing = h.doc_get(&name).await?;
        let written = match existing {
            Some(doc) => h.doc_update(&name, value.clone(), doc.revision).await,
            None => h.doc_create(&name, value.clone()).await,
        };
        match written {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) if attempt == 0 => continue,
            Err(e) => return Err(e),
        }
    }
    unreachable!("loop returns on attempt 1")
}

/// Read every valid offer of `kind` from `doc.<unit>.offer.*`.
/// Unreadable, schema-invalid or host-mismatched documents are skipped with a warning.
pub async fn read_all(h: &dyn Hub, kind: Kind) -> Result<Vec<Offer>> {
    const READS: usize = 16;
    let prefix = kind.doc_prefix();
    let mut rows = h.doc_rows(prefix, READS).await?;
    let mut offers = Vec::new();
    while let Some(row) = rows.next().await {
        match row? {
            DocRow::Unread(unread) => {
                tracing::warn!(
                    doc = %unread.name,
                    why = %unread.reason,
                    "ignoring unreadable offer document"
                );
            }
            DocRow::Doc(doc) => {
                let Some(host) = doc.name.strip_prefix(prefix).filter(|h| !h.contains('.')) else {
                    tracing::warn!(doc = %doc.name, "ignoring offer document with unexpected key");
                    continue;
                };
                match Offer::read_for(kind, &doc.value) {
                    Ok(offer) if offer.host == host => offers.push(offer),
                    Ok(_) => {
                        tracing::warn!(
                            doc = %doc.name,
                            "ignoring offer document whose host does not match its key"
                        );
                    }
                    Err(refused) => {
                        tracing::warn!(
                            doc = %doc.name,
                            why = %refused,
                            "ignoring invalid offer document"
                        );
                    }
                }
            }
        }
    }
    Ok(offers)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::clock::parse_stamp;
    use crate::contract::Open;
    use crate::contract_check::same;
    use crate::hub::memory::MemoryHub;
    use crate::testing::data;

    fn read_json(path: &std::path::Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn json_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        files.sort();
        files
    }

    fn sample_offer(host: &str, kind: Kind) -> Offer {
        Offer {
            host: host.into(),
            kind,
            at: parse_stamp("20270101T120000Z").unwrap(),
            every_s: 10,
            silent_after: Some(3),
            machine: Machine {
                platform: "linux".into(),
                arch: "x86_64".into(),
                cores: 16,
                memory_bytes: 68_719_476_736,
            },
            memory_available_bytes: Some(34_359_738_368),
            tools: BTreeMap::from([("cargo".into(), "1.92.0".into())]),
            sdks: BTreeSet::from(["demo-sdk".into()]),
            repos: Some(BTreeSet::from(["demo".into()])),
            takes: Takes::Yes,
            places: 2,
            used: 0,
            running_gates: None,
            waiting: Vec::new(),
            waiting_more: 0,
        }
    }

    #[test]
    fn offer_v1_examples_roundtrip_and_bad_ones_are_refused() {
        let base = data::contracts().join("common/offer.v1.examples");
        let ok = json_files(&base.join("ok"));
        let bad = json_files(&base.join("bad"));
        assert!(!ok.is_empty() && !bad.is_empty());

        for path in &ok {
            let value = read_json(path);
            let offer: Offer =
                crate::contract::read(&value).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let written = serde_json::to_value(&offer).unwrap();
            assert!(
                same(&written, &value),
                "{}: roundtrip mismatch\n  expected: {value}\n  got:      {written}",
                path.display()
            );
        }
        for path in &bad {
            let value = read_json(path);
            assert!(
                crate::contract::read::<Offer>(&value).is_err(),
                "{} should be refused",
                path.display()
            );
        }

        // Check subtle contract semantics on specific examples.
        let unknown_class: Offer =
            crate::contract::read(&read_json(&base.join("ok/class-not-known.json"))).unwrap();
        assert_eq!(
            unknown_class.waiting[0].class,
            Open::Other("later-class".into())
        );
        assert_eq!(unknown_class.waiting[0].class(), Class::Other);

        let closed: Offer =
            crate::contract::read(&read_json(&base.join("ok/closed.json"))).unwrap();
        assert_eq!(closed.silent_after, None);
        assert_eq!(closed.silent_after_or_default(), 3);
        assert_eq!(closed.repos, Some(BTreeSet::new()));
        assert_eq!(closed.memory_available_bytes, None);

        let unknown_repos: Offer =
            crate::contract::read(&read_json(&base.join("ok/repos-not-known-yet.json"))).unwrap();
        assert_eq!(unknown_repos.repos, None);

        let running_gates: Offer =
            crate::contract::read(&read_json(&base.join("ok/running-gates.json"))).unwrap();
        assert_eq!(
            running_gates.running_gates,
            Some(BTreeMap::from([("demo".into(), 2)]))
        );
    }

    #[test]
    fn unit_offer_examples_roundtrip_and_bad_ones_are_refused() {
        let cases = [
            (Kind::Build, "builder/doc.builder.offer.v1.examples"),
            (Kind::Test, "tester/doc.tester.offer.v1.examples"),
            (Kind::Turn, "bridge/doc.bridge.offer.v1.examples"),
        ];
        for (kind, rel) in cases {
            let base = data::contracts().join(rel);
            let ok = json_files(&base.join("ok"));
            let bad = json_files(&base.join("bad"));
            assert!(!ok.is_empty() && !bad.is_empty(), "{rel}");
            for path in &ok {
                let value = read_json(path);
                let offer = Offer::read_for(kind, &value)
                    .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                assert_eq!(offer.kind, kind);
                let written = serde_json::to_value(&offer).unwrap();
                assert!(
                    same(&written, &value),
                    "{}: roundtrip mismatch\n  expected: {value}\n  got:      {written}",
                    path.display()
                );
            }
            for path in &bad {
                let value = read_json(path);
                assert!(
                    Offer::read_for(kind, &value).is_err(),
                    "{} should be refused",
                    path.display()
                );
            }
        }

        let no_repo = Offer::read_for(
            Kind::Turn,
            &read_json(
                &data::contracts()
                    .join("bridge/doc.bridge.offer.v1.examples/ok/waits-without-a-repository.json"),
            ),
        )
        .unwrap();
        assert_eq!(no_repo.waiting[0].repo, None);
        assert_eq!(no_repo.waiting[0].class(), Class::Other);
    }

    #[test]
    fn machine_reads_valid_system_facts() {
        let m = machine().unwrap();
        assert!(["linux", "macos", "windows"].contains(&m.platform.as_str()));
        assert!(["x86_64", "aarch64"].contains(&m.arch.as_str()));
        assert!(m.cores >= 1);
        assert!(m.memory_bytes >= 1);

        let offer = Offer {
            machine: m,
            ..sample_offer("host-a", Kind::Build)
        };
        let value = serde_json::to_value(&offer).unwrap();
        assert_eq!(Offer::read_for(Kind::Build, &value).unwrap(), offer);
    }

    #[tokio::test]
    async fn write_and_read_all_roundtrip_update_and_filter() {
        let (memory, _clock) = MemoryHub::scripted();
        let builder = memory.connect("builder");
        let tester = memory.connect("tester");
        let bridge = memory.connect("bridge");

        let mut a = sample_offer("host-a", Kind::Build);
        let b = sample_offer("host-b", Kind::Build);
        let t = sample_offer("host-a", Kind::Test);
        let r = sample_offer("host-a", Kind::Turn);

        write(&builder, "builder", &b).await.unwrap();
        write(&builder, "builder", &a).await.unwrap();
        write(&tester, "tester", &t).await.unwrap();
        write(&bridge, "bridge", &r).await.unwrap();

        // Update existing offer in place.
        a.used = 2;
        a.takes = Takes::No {
            why: "drain: update".into(),
        };
        write(&builder, "builder", &a).await.unwrap();

        assert_eq!(
            read_all(&builder, Kind::Build).await.unwrap(),
            [a.clone(), b.clone()]
        );
        assert_eq!(read_all(&tester, Kind::Test).await.unwrap(), [t]);
        assert_eq!(read_all(&bridge, Kind::Turn).await.unwrap(), [r]);

        // Mismatched unit/kind or invalid offer is refused without writing.
        let wrong_unit = write(&builder, "tester", &a).await;
        assert!(matches!(wrong_unit, Err(HubError::Invalid(_))));
        let bad = Offer {
            host: "bad.host".into(),
            ..a.clone()
        };
        assert!(matches!(
            write(&builder, "builder", &bad).await,
            Err(HubError::Invalid(_))
        ));
        assert!(
            builder
                .doc_get("doc.builder.offer.bad.host")
                .await
                .unwrap()
                .is_none()
        );

        // Corrupt, wrong-kind, extra-dot, and spoofed-host docs are skipped without breaking healthy offers.
        builder
            .doc_create("doc.builder.offer.host-c", json!({"broken": true}))
            .await
            .unwrap();
        builder
            .doc_create(
                "doc.builder.offer.host-a.extra",
                serde_json::to_value(&a).unwrap(),
            )
            .await
            .unwrap();
        let spoofed = serde_json::to_value(&a).unwrap();
        builder
            .doc_create("doc.builder.offer.host-d", spoofed)
            .await
            .unwrap();
        assert_eq!(read_all(&builder, Kind::Build).await.unwrap(), [a, b]);
    }

    #[tokio::test]
    async fn write_retries_once_on_conflict_and_read_all_handles_unread_and_errors() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use crate::clock::Clock;
        use crate::hub::memory::MemoryClient;
        use crate::hub::{
            Answer, Deliveries, Doc, Draft, Message, Place, Revision, Revisions, Seat, SendReceipt,
        };

        struct ConflictOnce {
            inner: MemoryClient,
            fail_update: AtomicBool,
            unread_key: Option<String>,
        }

        #[async_trait::async_trait]
        impl Hub for ConflictOnce {
            fn identity(&self) -> &str {
                self.inner.identity()
            }
            fn host(&self) -> Option<&str> {
                self.inner.host()
            }
            fn clock(&self) -> Arc<dyn Clock> {
                self.inner.clock()
            }
            async fn publish(&self, event: Draft) -> Result<SendReceipt> {
                self.inner.publish(event).await
            }
            async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
                self.inner.send_note(seat, note).await
            }
            async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt> {
                self.inner.send_note_to(seat, note).await
            }
            async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
                self.inner.request(request, until).await
            }
            async fn requests(&self, unit: &str) -> Result<Deliveries> {
                self.inner.requests(unit).await
            }
            async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
                self.inner.pass(request, host).await
            }
            async fn answer(&self, request: &Message, body: Value) -> Result<()> {
                self.inner.answer(request, body).await
            }
            async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
                self.inner.consume(durable, filters).await
            }
            async fn fetch(&self, id: &str) -> Result<Option<Message>> {
                self.inner.fetch(id).await
            }
            async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
                self.inner.settled(identity, durable, place).await
            }
            async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
                if self.unread_key.as_deref() == Some(name) {
                    return Err(HubError::Invalid("corrupt json".into()));
                }
                self.inner.doc_get(name).await
            }
            async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
                self.inner.doc_get_at(name, revision).await
            }
            async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
                self.inner.doc_create(name, value).await
            }
            async fn doc_update(
                &self,
                name: &str,
                value: Value,
                revision: Revision,
            ) -> Result<Revision> {
                if self.fail_update.swap(false, Ordering::SeqCst) {
                    return Err(HubError::Conflict {
                        key: name.into(),
                        expected: revision.0,
                    });
                }
                self.inner.doc_update(name, value, revision).await
            }
            async fn doc_watch(&self, name: &str) -> Result<Revisions> {
                self.inner.doc_watch(name).await
            }
            async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
                self.inner.doc_keys(prefix).await
            }
        }

        let (memory, _clock) = MemoryHub::scripted();
        let raw = memory.connect("builder");
        let mut offer = sample_offer("host-a", Kind::Build);
        write(&raw, "builder", &offer).await.unwrap();
        raw.doc_create("doc.builder.offer.host-z", json!({}))
            .await
            .unwrap();

        let flaky = ConflictOnce {
            inner: raw,
            fail_update: AtomicBool::new(true),
            unread_key: Some("doc.builder.offer.host-z".into()),
        };
        offer.used = 1;
        write(&flaky, "builder", &offer).await.unwrap();
        assert_eq!(read_all(&flaky, Kind::Build).await.unwrap(), [offer]);

        // Hub access errors propagate.
        memory.reads("denied-reader", &[]);
        let denied = memory.connect("denied-reader");
        assert!(matches!(
            read_all(&denied, Kind::Build).await,
            Err(HubError::Denied { .. })
        ));
    }
}
