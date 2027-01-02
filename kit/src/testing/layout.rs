//! The hub's layout (`design/v3/3-contracts.md`, contracts: "streams, buckets, identities
//! and who may publish what") from `contracts/common/hub.toml` and each
//! `contracts/<unit>/hub.toml`, read as `file.hub.v1`. **install** applies the same, so
//! the layout has one source; a unit's integration tier applies it with [`LaidOut`].
//!
//! v2's `crates/install/src/users` (`Access`, `Target`, `Service`, `local_subject`,
//! `exports`, `render_accounts`, `subscribe_allow`) put behind its contract: rights come
//! from the hub.toml files in place of `access_table`, with an account for each unit
//! where v2 has one for each role. `HUB` holds every stream and bucket and the
//! administrator; another account reaches it only through what `HUB` exports to it.
//! `render_conf` is `crates/install/src/nats.rs`'s; [`Layout::apply`] is
//! `provision_reporting` (`crates/bus/src/provision.rs`) with the streams of
//! `common/hub.toml`, a bucket for each unit and the kit's streams of requests and
//! replies ([`crate::hub::nats`]) in place of those listed in code.
//!
//! A unit publishes `evt.<unit>.>`, writes `doc.<unit>.>`, takes `req.<unit>.>` through
//! its shared consumer and addressed requests through its host consumer, and
//! answers on `_reply.<unit>.>`. It sends each request whose row
//! names it and reads the replies to its own identity only; its `access` rows add what
//! v2's `Target`s give.
//!
//! What a unit reads is in its `unit.toml`, which [`Layout::with_units`] takes: its own
//! names, what its `consumes` lists and what its `access` rows add ([`Layout::reads_of`]).
//! The hub holds it to the buckets and keys of the documents, and to the notes or none.
//! Of the events it gives the whole stream, as JetStream checks no right against the
//! filters of a consumer that has several, and the kit's client refuses the subjects that
//! are not listed. A layout with no `unit.toml` leaves every read open. The operator, no
//! unit, reads everything in both.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_nats::jetstream::{
    self,
    context::{CreateKeyValueError, UpdateKeyValueError, UpdateKeyValueErrorKind},
    kv, stream,
};
use serde::Deserialize;

use crate::clock::Clock;
use crate::contract::built;
use crate::hub::cred::{Credential, inbox_of};
use crate::hub::nats::{
    API_PREFIX, HISTORY, HOST_MARK, IDENTITY_MARK, MAX_DOC_BYTES, MAX_MESSAGE_BYTES, NatsHub,
    READ_MARK, REPLIES, REPLY_PREFIX, REQUESTS, USER_INFO, bucket, host_consumer, request_consumer,
};
use crate::hub::{HOST_PREFIX, HubError, covers, host_subject, is_host, is_sender};
use crate::testing::hub_process::{HubOptions, OwnedDir, TestHub};
use crate::testing::player::{UnitToml, reads_of, split_version};

/// The account that holds the streams and buckets, and the administrator.
pub const HUB_ACCOUNT: &str = "HUB";
/// `nats.conf`'s largest message (v2's `MAX_PAYLOAD`).
pub const MAX_PAYLOAD: &str = "4MB";
/// How long an event and a note are kept (v2's `NOTES_MAX_AGE`). A request has no age:
/// it is kept until its unit has taken it (hgl-ai#2384).
pub const MAX_AGE: Duration = Duration::from_secs(14 * 86_400);
/// A message published again with its id in this time is stored once (PROTO-9). Set here for
/// both hubs: the hub in memory keeps to it by its clock.
pub const DUPLICATE_WINDOW: Duration = Duration::from_secs(86_400);
/// The shortest time an installed hub may keep a reply and know a repeated request
/// (`reply_age_seconds` in `units/install`).
pub const MIN_REPLY_AGE: Duration = Duration::from_secs(600);
/// The readers of replies, created only with a filter, which each identity's own
/// permission narrows to its replies ([`Layout::publish_allow`]).
const REPLY_READERS: &str = "$JS.API.CONSUMER.CREATE.REPLY.>";

/// What an account may do with a [`Target`]: `file.hub.v1`'s `access`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    R,
    W,
    Rw,
}

impl Access {
    pub fn reads(self) -> bool {
        matches!(self, Access::R | Access::Rw)
    }
    pub fn writes(self) -> bool {
        matches!(self, Access::W | Access::Rw)
    }
}

/// A thing in `HUB` that a row is about (v2's `Target`), `file.hub.v1`'s `target`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Target {
    /// `$JS.API.INFO`: the hub's JetStream use and limits. A struct of no fields, so a
    /// key beside `kind` is refused, as for every other target.
    AccountInfo {},
    /// Stream metadata, without message or consumer access.
    StreamInfo { stream: String },
    /// The keys of `bucket` matching `keys`: get and put; with `>`, by sequence and readers.
    Keys { bucket: String, keys: String },
    /// Direct key access without readers.
    DirectKeys { bucket: String, keys: String },
    /// A stream read through any pull consumer, with acknowledgement, and by sequence.
    Stream { stream: String },
    /// A stream read through the one durable consumer `consumer` only.
    Feed { stream: String, consumer: String },
    /// Pull from and acknowledge a consumer made beforehand.
    ProvisionedFeed { stream: String, consumer: String },
    /// Direct lookup of the last message on one subject of a stream.
    LastForSubject { stream: String, subject: String },
    /// A stream read by sequence only, through no consumer.
    BySequence { stream: String },
    /// Publishing on `subject` (with wildcards), into whichever stream holds it.
    Subjects { subject: String },
    /// A canary bucket: its state, a lookup by sequence or subject, and its keys.
    Canary { bucket: String },
}

/// A service `HUB` exports: requests on `subject`, answered by one message or by several
/// (`stream`: a pull's batch, a direct get's).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Service {
    pub subject: String,
    pub stream: bool,
}

fn api(s: &str) -> Service {
    plain(format!("$JS.API.{s}"))
}

fn api_stream(s: &str) -> Service {
    Service {
        stream: true,
        ..api(s)
    }
}

fn plain(subject: String) -> Service {
    let stream = false;
    Service { subject, stream }
}

/// Pull consumers on stream `s`: create (unnamed, or by name with filters), state, pull,
/// and the list.
fn consumers(s: &str) -> Vec<Service> {
    vec![
        api(&format!("CONSUMER.CREATE.{s}")),
        api(&format!("CONSUMER.CREATE.{s}.>")),
        api(&format!("CONSUMER.INFO.{s}.*")),
        api_stream(&format!("CONSUMER.MSG.NEXT.{s}.*")),
        api(&format!("CONSUMER.LIST.{s}")),
    ]
}

/// The keys of `bucket` that `keys` matches, and no other: the last value of each, and a
/// reader made with that filter in its subject, which the hub holds its filter to. The
/// stream's state comes with them. The list of readers does not: a pull names its reader,
/// and only the one that made it knows the name.
fn some_keys(bucket: &str, keys: &str) -> [Service; 4] {
    let s = format!("KV_{bucket}");
    [
        api(&format!("STREAM.INFO.{s}")),
        api_stream(&format!("DIRECT.GET.{s}.$KV.{bucket}.{keys}")),
        api(&format!("CONSUMER.CREATE.{s}.*.$KV.{bucket}.{keys}")),
        api_stream(&format!("CONSUMER.MSG.NEXT.{s}.*")),
    ]
}

/// Whether two identities name a hub identity in common: `(id, per_host)` is `id`, or each
/// `id.<host>` of one token where it is per host ([`Layout::account_of`]).
fn overlap(a: (&str, bool), b: (&str, bool)) -> bool {
    let host_of = |per: &str, id: &str| {
        id.strip_prefix(per)
            .and_then(|h| h.strip_prefix('.'))
            .is_some_and(is_host)
    };
    match (a, b) {
        ((a, false), (b, false)) | ((a, true), (b, true)) => a == b,
        ((per, true), (id, false)) | ((id, false), (per, true)) => host_of(per, id),
    }
}

fn feed_pull(stream: &str, consumer: &str) -> [Service; 3] {
    [
        api(&format!("CONSUMER.INFO.{stream}.{consumer}")),
        api_stream(&format!("CONSUMER.MSG.NEXT.{stream}.{consumer}")),
        plain(format!("$JS.ACK.{stream}.{consumer}.>")),
    ]
}

/// Grant creation only with the exact filter, and pulls only from that durable.
fn addressed(unit: &str, host: Option<&str>) -> impl Iterator<Item = Service> {
    let (name, filter) = host_consumer(unit, host);
    let create = api(&format!("CONSUMER.CREATE.{REQUESTS}.{name}.{filter}"));
    std::iter::once(create).chain(feed_pull(REQUESTS, &name))
}

impl Target {
    /// The services `access` to this target takes.
    pub fn services(&self, access: Access) -> Vec<Service> {
        let mut out = Vec::new();
        let info = |s: &str| api(&format!("STREAM.INFO.{s}"));
        let by_seq = |s: &str| api(&format!("STREAM.MSG.GET.{s}"));
        if access.reads() {
            match self {
                Target::AccountInfo {} => out.push(api("INFO")),
                Target::StreamInfo { stream } => out.push(info(stream)),
                Target::Keys { bucket, keys } | Target::DirectKeys { bucket, keys } => {
                    let s = format!("KV_{bucket}");
                    out.push(api_stream(&format!("DIRECT.GET.{s}.$KV.{bucket}.{keys}")));
                    // The stream's state, by sequence and readers, only with every key.
                    if keys == ">" {
                        out.push(info(&s));
                    }
                    if keys == ">" && matches!(self, Target::Keys { .. }) {
                        out.extend([api_stream(&format!("DIRECT.GET.{s}")), by_seq(&s)]);
                        out.extend(consumers(&s));
                    }
                }
                Target::Stream { stream: s } => {
                    out.extend([info(s), by_seq(s)]);
                    out.extend(consumers(s));
                    out.push(api(&format!("CONSUMER.DURABLE.CREATE.{s}.*")));
                    out.push(plain(format!("$JS.ACK.{s}.>")));
                }
                Target::Feed {
                    stream: s,
                    consumer: c,
                } => {
                    out.push(info(s));
                    out.push(api(&format!("CONSUMER.CREATE.{s}.{c}")));
                    out.push(api(&format!("CONSUMER.CREATE.{s}.{c}.>")));
                    out.push(api(&format!("CONSUMER.DURABLE.CREATE.{s}.{c}")));
                    out.extend(feed_pull(s, c));
                }
                Target::ProvisionedFeed { stream, consumer } => {
                    out.extend(feed_pull(stream, consumer))
                }
                Target::LastForSubject { stream, subject } => {
                    out.push(api_stream(&format!("DIRECT.GET.{stream}.{subject}")))
                }
                Target::BySequence { stream: s } => out.extend([info(s), by_seq(s)]),
                Target::Canary { bucket } => {
                    let s = format!("KV_{bucket}");
                    out.extend([info(&s), by_seq(&s)]);
                    out.push(api_stream(&format!("DIRECT.GET.{s}.$KV.{bucket}.>")));
                }
                Target::Subjects { .. } => {}
            }
        }
        match self {
            Target::Keys { bucket, keys } | Target::DirectKeys { bucket, keys }
                if access.writes() =>
            {
                out.push(plain(format!("$KV.{bucket}.{keys}")))
            }
            Target::Subjects { subject } if access.writes() => out.push(plain(subject.clone())),
            _ => {}
        }
        out
    }
}

/// The subject an account imports `hub_subject` as: the JetStream API and bucket writes
/// under [`API_PREFIX`], everything else by its own name.
pub fn local_subject(hub_subject: &str) -> String {
    match hub_subject.strip_prefix("$JS.API.") {
        Some(rest) => format!("{API_PREFIX}.{rest}"),
        None if hub_subject.starts_with("$KV.") => format!("{API_PREFIX}.{hub_subject}"),
        None => hub_subject.to_owned(),
    }
}

/// `file.hub.v1`: every key it names, and no other.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HubFile {
    unit: Option<String>,
    identity: Option<String>,
    #[serde(default)]
    per_host: bool,
    #[serde(default)]
    access: Vec<AccessRow>,
    #[serde(default)]
    request: Vec<RequestRow>,
    operator: Option<String>,
    /// Required in the common file (`file.hub.v1`), absent from a unit's.
    stream: Option<Vec<StreamRow>>,
}

/// One exception to the rights that follow the names.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessRow {
    pub target: Target,
    pub access: Access,
}

/// Who may send one request (page 3, "Who may ask what"): `req.<unit>.<name>`, or in
/// `common/hub.toml` `req.*.<name>` for every unit; units, or `operator`; where a bridge
/// sends it, the roles that may ask, which the bridge holds it to.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestRow {
    pub name: String,
    pub senders: Vec<String>,
    pub roles: Option<Vec<String>>,
    pub note: Option<String>,
}

/// One of the hub's streams.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamRow {
    pub name: String,
    pub subjects: Vec<String>,
}

/// One unit's `hub.toml`. A command unit has no identity, and no account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitRights {
    pub unit: String,
    pub identity: Option<String>,
    pub per_host: bool,
    pub access: Vec<AccessRow>,
}

/// The layout of the hub: what every `hub.toml` says, each request row of them all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub operator: String,
    pub streams: Vec<StreamRow>,
    pub units: Vec<UnitRights>,
    pub requests: Vec<RequestRow>,
    /// What each unit's `consumes` lets it read, as filters, by unit. `None`: the layout
    /// was given no `unit.toml`, and every read is open.
    pub consumed: Option<BTreeMap<String, Vec<String>>>,
}

/// A unit's name: `^[a-z][a-z0-9-]{0,31}$`.
fn is_unit(s: &str) -> bool {
    let mut chars = s.chars();
    let first = chars.next().is_some_and(|c| c.is_ascii_lowercase());
    first
        && s.len() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A contract's id, as `file.unit.v1` has it: `<token>...v<N>`.
fn is_contract(id: &str) -> bool {
    let token = |t: &str| {
        t.starts_with(|c: char| c.is_ascii_lowercase())
            && t.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c))
    };
    split_version(id).is_some_and(|(stem, v)| v > 0 && stem.split('.').all(token))
}

/// `file.hub.v1`'s request name: `req.<unit>.<word>...`, of `unit`, or `*` where none.
fn is_request(name: &str, unit: Option<&str>) -> bool {
    let tokens: Vec<&str> = name.split('.').collect();
    let word = |t: &&str| {
        let mut c = t.chars();
        c.next().is_some_and(|c| c.is_ascii_lowercase())
            && c.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c))
    };
    let of = |u: &str| unit.map_or(u == "*" || is_unit(u), |unit| u == unit);
    tokens.len() >= 3 && tokens[0] == "req" && of(tokens[1]) && tokens[2..].iter().all(word)
}

impl Layout {
    /// The layout of a tree's `contracts/`: `common/hub.toml` and each `<unit>/hub.toml`.
    pub fn read(contracts: &Path) -> Result<Self, String> {
        let dir =
            std::fs::read_dir(contracts).map_err(|e| format!("{}: {e}", contracts.display()))?;
        let mut paths: Vec<PathBuf> = dir
            .filter_map(|e| e.ok().map(|e| e.path().join("hub.toml")))
            .filter(|p| p.is_file())
            .collect();
        paths.sort();
        let mut files = Vec::new();
        for path in paths {
            let text =
                std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            files.push((path.display().to_string(), text));
        }
        Self::from_files(&files)
    }

    /// [`Self::read`] of the tree that this program was built from, out of the program: no
    /// directory is read.
    pub fn built() -> Result<Self, String> {
        let files: Vec<_> = built::files()
            .filter(|(path, _)| path.ends_with("/hub.toml"))
            .map(|(path, text)| (path.to_owned(), text.to_owned()))
            .collect();
        Self::from_files(&files)
    }

    /// The layout of `files`, each a name, for errors, and a `hub.toml`'s text. One holds
    /// the operator and the streams; each other one unit. A key that `file.hub.v1` does
    /// not name, at any level, is refused with its file and key: a schema may not close
    /// itself, so nothing else would say that a row is read by no one.
    pub fn from_files(files: &[(String, String)]) -> Result<Self, String> {
        let (mut common, mut units, mut requests) = (None, Vec::<UnitRights>::new(), Vec::new());
        for (name, text) in files {
            let file: HubFile = toml::from_str(text).map_err(|e| format!("{name}: {e}"))?;
            let bad = |what: String| Err(format!("{name}: {what}"));
            for row in &file.request {
                if let Some(s) = row.senders.iter().find(|s| !is_unit(s)) {
                    return bad(format!("sender {s:?} of {} is not a unit", row.name));
                }
                if !is_request(&row.name, file.unit.as_deref()) {
                    return bad(format!("{:?} is not a request of this file", row.name));
                }
            }
            requests.extend(file.request);
            let Some(unit) = file.unit else {
                let Some(operator) = file.operator.filter(|o| is_sender(o)) else {
                    return bad("names neither a unit nor the operator".into());
                };
                if file.identity.is_some() || file.per_host || !file.access.is_empty() {
                    return bad("the common file names no identity and no access".into());
                }
                let Some(streams) = file.stream else {
                    return bad("the common file names the streams (`stream`)".into());
                };
                let kits = [REQUESTS, REPLIES];
                if let Some(s) = streams.iter().find(|s| kits.contains(&s.name.as_str())) {
                    return bad(format!(
                        "{} is the kit's stream of requests or replies",
                        s.name
                    ));
                }
                if common.replace((operator, streams)).is_some() {
                    return bad("a second common file".into());
                }
                continue;
            };
            if file.operator.is_some() || file.stream.is_some() {
                return bad("a unit's file names no operator and no stream".into());
            }
            if !is_unit(&unit) || unit == "operator" || units.iter().any(|u| u.unit == unit) {
                return bad(format!("{unit:?} is not a unit's name, or is one twice"));
            }
            match file.identity.as_deref() {
                Some(id) if !is_sender(id) => return bad(format!("{id:?} is not a hub identity")),
                None if file.per_host || !file.access.is_empty() => {
                    return bad("a unit with no identity has no rights".into());
                }
                _ => {}
            }
            let (identity, per_host, access) = (file.identity, file.per_host, file.access);
            for row in &access {
                if let Target::Subjects { subject } = &row.target
                    && row.access.writes()
                    && matches!(subject.split('.').next(), Some(HOST_PREFIX | "*" | ">"))
                {
                    return bad(format!(
                        "{subject:?} may cover the kit's private request subjects"
                    ));
                }
            }
            units.push(UnitRights {
                unit,
                identity,
                per_host,
                access,
            });
        }
        let (operator, streams) = common.ok_or("no common hub.toml")?;
        // Each identity, or range of one for each host, names one account only.
        let mut ranges: Vec<(&str, bool)> = vec![(operator.as_str(), false)];
        for u in &units {
            let Some(id) = u.identity.as_deref() else {
                continue;
            };
            if let Some(other) = ranges.iter().find(|r| overlap(**r, (id, u.per_host))) {
                return Err(format!(
                    "the identities of {} and {:?} overlap: one identity names one account",
                    u.unit, other.0
                ));
            }
            ranges.push((id, u.per_host));
        }
        Ok(Self {
            operator,
            streams,
            units,
            requests,
            consumed: None,
        })
    }

    /// [`Self::read`], and each `<unit>/unit.toml` of a tree's `units/`
    /// ([`Self::with_units`]).
    pub fn read_with_units(contracts: &Path, units: &Path) -> Result<Self, String> {
        let failed = |at: &Path, e: std::io::Error| format!("{}: {e}", at.display());
        let mut files = Vec::new();
        for entry in std::fs::read_dir(units).map_err(|e| failed(units, e))? {
            let path = entry
                .map_err(|e| failed(units, e))?
                .path()
                .join("unit.toml");
            if path.is_file() {
                let text = std::fs::read_to_string(&path).map_err(|e| failed(&path, e))?;
                files.push((path.display().to_string(), text));
            }
        }
        files.sort();
        Self::read(contracts)?.with_units(&files)
    }

    /// This layout with the reads of each unit those of its `unit.toml`, of `files`, each a
    /// name, for errors, and the text. A unit with an identity and no file here, as the
    /// forge's receiver, reads what its `access` rows name and its own bucket. A file of a
    /// unit with no identity gives nothing. Kit services also read the single rules
    /// document for host timing.
    pub fn with_units(mut self, files: &[(String, String)]) -> Result<Self, String> {
        let mut consumed = BTreeMap::new();
        let timing = crate::settings::TIMING_RULES;
        let has_rules = self
            .units
            .iter()
            .any(|unit| unit.unit == "rules" && unit.identity.is_some());
        for (name, text) in files {
            let unit: UnitToml = toml::from_str(text).map_err(|e| format!("{name}: {e}"))?;
            if !is_unit(&unit.name) {
                return Err(format!("{name}: {:?} is not a unit's name", unit.name));
            }
            if let Some(id) = unit.consumes.iter().find(|id| !is_contract(id)) {
                return Err(format!("{name}: consumes {id:?}, not a contract's id"));
            }
            let mut reads = reads_of(&unit);
            if has_rules && unit.name != "rules" && !reads.iter().any(|read| covers(read, timing)) {
                reads.push(timing.to_owned());
            }
            if consumed.insert(unit.name.clone(), reads).is_some() {
                return Err(format!("{name}: a second unit.toml of {}", unit.name));
            }
        }
        self.consumed = Some(consumed);
        Ok(self)
    }

    /// What `account` reads: its own names, what it consumes, and what its `access`
    /// rows add. Keep metadata and canary marks separate from subject filters.
    /// `None`: every read is open to it.
    pub fn reads_of(&self, account: &str) -> Option<Vec<String>> {
        let consumed = self.consumed.as_ref()?;
        let unit = self.units.iter().find(|u| u.unit == account)?;
        let mut out = vec![format!("evt.{account}.>"), format!("doc.{account}.>")];
        out.extend(consumed.get(account).into_iter().flatten().cloned());
        for row in unit.access.iter().filter(|row| row.access.reads()) {
            match &row.target {
                Target::Keys { bucket, keys } | Target::DirectKeys { bucket, keys } => {
                    let unit = bucket.strip_prefix("doc_");
                    out.extend(unit.map(|u| format!("doc.{u}.{keys}")));
                }
                Target::Stream { stream }
                | Target::BySequence { stream }
                | Target::Feed { stream, .. }
                | Target::ProvisionedFeed { stream, .. } => {
                    let unit = stream.strip_prefix("KV_doc_");
                    out.extend(unit.map(|u| format!("doc.{u}.>")));
                    let of = self.streams.iter().filter(|s| s.name == *stream);
                    out.extend(of.flat_map(|s| s.subjects.iter().cloned()));
                }
                Target::LastForSubject { subject, .. } => out.push(subject.clone()),
                Target::StreamInfo { stream } => out.push(format!("info.{stream}")),
                Target::Canary { bucket } => {
                    out.push(format!("info.KV_{bucket}"));
                    out.push(format!("canary.{bucket}"));
                }
                Target::AccountInfo {} | Target::Subjects { .. } => {}
            }
        }
        out.sort();
        out.dedup();
        Some(out)
    }

    /// The services of what `unit` consumes: each stream that holds one of its events, its
    /// own too, or a note; and the keys of each document, a whole bucket where it is that.
    fn consumed_services(&self, unit: &str, reads: &[String]) -> BTreeSet<Service> {
        let own = format!("evt.{unit}.>");
        let holds = |s: &&StreamRow| {
            let mut wanted = reads.iter().chain([&own]);
            wanted.any(|r| s.subjects.iter().any(|held| covers(held, r)))
        };
        let mut out = BTreeSet::new();
        for s in self.streams.iter().filter(holds) {
            let stream = s.name.clone();
            out.extend(Target::Stream { stream }.services(Access::R));
        }
        let docs = reads.iter().filter_map(|r| r.strip_prefix("doc."));
        for (of, keys) in docs.filter_map(|d| d.split_once('.')) {
            // `doc.*.alive.>`: a right names one bucket, so one for each unit.
            let owners: Vec<&str> = match of {
                "*" => {
                    let units = self.units.iter().filter(|u| u.identity.is_some());
                    units.map(|u| u.unit.as_str()).collect()
                }
                of => vec![of],
            };
            for of in owners {
                let (bucket, keys) = (bucket(of), keys.to_owned());
                match keys.as_str() {
                    ">" => out.extend(Target::Keys { bucket, keys }.services(Access::R)),
                    _ => out.extend(some_keys(&bucket, &keys)),
                }
            }
        }
        out
    }

    /// Each account but `HUB`: one for each unit with an identity, and the operator's.
    pub fn accounts(&self) -> Vec<String> {
        let units = self.units.iter().filter(|u| u.identity.is_some());
        let mut out: Vec<String> = units.map(|u| u.unit.clone()).collect();
        out.push("operator".into());
        out
    }

    /// The account of `identity`: its unit's, as the unit's file declares it, one for each
    /// host as `<identity>.<host>` where it is per host; or the operator's.
    pub fn account_of(&self, identity: &str) -> Option<String> {
        if identity == self.operator {
            return Some("operator".into());
        }
        self.units.iter().find_map(|u| {
            let id = u.identity.as_deref()?;
            let host = identity.strip_prefix(id).and_then(|h| h.strip_prefix('.'));
            let of = match u.per_host {
                true => host.is_some_and(is_host),
                false => identity == id,
            };
            of.then(|| u.unit.clone())
        })
    }

    fn asks(&self, account: &str) -> impl Iterator<Item = &RequestRow> {
        let named = move |r: &&RequestRow| r.senders.iter().any(|s| s == account);
        self.requests.iter().filter(named)
    }

    /// The services `HUB` exports to `account`, each once: what follows its names, its
    /// requests and their replies, and its exceptions.
    pub fn services(&self, account: &str) -> BTreeSet<Service> {
        let unit = self.units.iter().find(|u| u.unit == account);
        let narrow = self.consumed.as_ref().filter(|_| unit.is_some());
        let mut rows: Vec<(Target, Access)> = Vec::new();
        for s in self.streams.iter().filter(|_| narrow.is_none()) {
            rows.push((
                Target::Stream {
                    stream: s.name.clone(),
                },
                Access::R,
            ));
        }
        for u in self.units.iter().filter(|u| u.identity.is_some()) {
            let (bucket, keys) = (bucket(&u.unit), ">".to_owned());
            let access = match u.unit == account {
                true => Access::Rw,
                false if narrow.is_some() => continue,
                false => Access::R,
            };
            rows.push((Target::Keys { bucket, keys }, access));
        }
        for r in self.asks(account) {
            for subject in [r.name.clone(), host_subject(&r.name, "*", false)] {
                rows.push((Target::Subjects { subject }, Access::W));
            }
        }
        if let Some(u) = unit {
            for subject in [
                format!("evt.{account}.>"),
                format!("{REPLY_PREFIX}.{account}.>"),
            ] {
                rows.push((Target::Subjects { subject }, Access::W));
            }
            rows.extend(u.access.iter().map(|a| (a.target.clone(), a.access)));
        }
        let mut out: BTreeSet<Service> = rows.iter().flat_map(|(t, a)| t.services(*a)).collect();
        if let Some(reads) = narrow.and_then(|c| c.get(account)) {
            out.extend(self.consumed_services(account, reads));
        }
        if narrow.is_some() {
            // One right within another, as some keys of a bucket and all of them, would be
            // two imports that both answer a request.
            let all = out.clone();
            let within = |s: &Service, o: &Service| {
                o != s && o.stream == s.stream && covers(&o.subject, &s.subject)
            };
            out.retain(|s| !all.iter().any(|o| within(s, o)));
        }
        // A per-host key's second consumer is added when the layout knows the key.
        if let Some(u) = unit {
            // Only the answering unit can compare and set its own replies.
            out.insert(api_stream(&format!(
                "DIRECT.GET.{REPLIES}.{REPLY_PREFIX}.{account}.>"
            )));
            let c = request_consumer(account);
            out.insert(api(&format!(
                "CONSUMER.CREATE.{REQUESTS}.{c}.req.{account}.>"
            )));
            out.extend(feed_pull(REQUESTS, &c));
            if u.per_host {
                out.insert(plain(format!("{HOST_PREFIX}.{account}.*.pass.>")));
            } else {
                out.extend(addressed(account, None));
            }
        }
        if self.asks(account).next().is_some() {
            out.insert(plain(REPLY_READERS.into()));
            out.insert(api_stream(&format!("CONSUMER.MSG.NEXT.{REPLIES}.*")));
        }
        out
    }

    /// What `HUB` exports: each service once, with the accounts it is for. Every service
    /// names at least one account: an export naming none is open to every account.
    pub fn exports(&self) -> BTreeMap<Service, Vec<String>> {
        let mut out: BTreeMap<Service, Vec<String>> = BTreeMap::new();
        for account in self.accounts() {
            for s in self.services(&account) {
                out.entry(s).or_default().push(account.clone());
            }
        }
        out
    }

    /// What one identity of `account`, of public key `nkey`, may publish: its account's
    /// imports, with the readers of replies narrowed to its own.
    pub fn publish_allow(&self, account: &str, nkey: &str) -> Vec<String> {
        let own = format!("$JS.API.CONSUMER.CREATE.{REPLIES}.*.{REPLY_PREFIX}.*.{nkey}.*");
        let services = self.services(account);
        let subjects = services.iter().map(|s| match s.subject.as_str() {
            REPLY_READERS => own.as_str(),
            subject => subject,
        });
        let mut out: Vec<String> = subjects.map(local_subject).collect();
        // Each identity asks the hub which identity its key is (`NatsHub::connect_with`).
        out.push(USER_INFO.to_owned());
        out
    }

    /// `nats.conf`'s accounts for `admins`, the public keys of the hub's administrators,
    /// and `users`, each identity with its public key (`render_accounts`). Every account,
    /// export and import is there whether or not it has users yet, so a first user needs
    /// only the reload that adds it. Each user publishes only on what its account
    /// imports, and subscribes to its own inbox only (hgl-ai#111).
    pub fn render_accounts(
        &self,
        admins: &[String],
        users: &[(String, String)],
    ) -> Result<String, String> {
        let mut by_account: BTreeMap<String, Vec<&(String, String)>> = BTreeMap::new();
        let mut exports = self.exports();
        let mut hosts = BTreeMap::new();
        for user in users {
            let account = self.account_of(&user.0);
            let account =
                account.ok_or_else(|| format!("{} is no identity of the layout", user.0))?;
            if self.units.iter().any(|u| u.unit == account && u.per_host) {
                let (_, host) = user.0.rsplit_once('.').expect("a per-host identity");
                if hosts.insert(&user.0, host).is_none() {
                    for svc in addressed(&account, Some(host)) {
                        exports.entry(svc).or_default().push(account.clone());
                    }
                }
            }
            by_account.entry(account).or_default().push(user);
        }
        let mut s =
            format!("accounts {{\n  {HUB_ACCOUNT} {{\n    jetstream: enabled\n    users: [\n");
        for key in admins {
            s += &format!("      {{ nkey: {} }}  # administrator\n", conf_str(key));
        }
        s += "    ]\n    exports: [\n";
        for (svc, accounts) in &exports {
            let stream = if svc.stream {
                ", response_type: stream"
            } else {
                ""
            };
            let (subject, accounts) = (conf_str(&svc.subject), conf_list(accounts));
            s += &format!("      {{ service: {subject}, accounts: {accounts}{stream} }}\n");
        }
        s += "    ]\n  }\n";
        for account in self.accounts() {
            s += &format!("  {} {{\n    users: [\n", conf_str(&account));
            for (identity, nkey) in by_account.get(&account).into_iter().flatten() {
                let mut allow = self.publish_allow(&account, nkey);
                let mut marks = vec![format!("{IDENTITY_MARK}.{identity}")];
                if let Some(host) = hosts.get(identity) {
                    allow
                        .extend(addressed(&account, Some(host)).map(|s| local_subject(&s.subject)));
                    marks.push(format!("{HOST_MARK}.{host}"));
                }
                let reads = self.reads_of(&account).into_iter().flatten();
                marks.extend(reads.map(|r| format!("{READ_MARK}.{r}")));
                let publish = conf_list(&allow);
                let subscribe = conf_list(&[format!("{}.>", inbox_of(nkey))]);
                // The marks by which the hub names the identity of this key and what it
                // reads: denied, so they grant nothing.
                let mark = conf_list(&marks);
                s += &format!(
                    "      {{ nkey: {}, permissions: {{ publish: {{ allow: {publish} }}, subscribe: {{ allow: {subscribe}, deny: {mark} }} }} }}  # {identity}\n",
                    conf_str(nkey),
                );
            }
            s += "    ]\n    imports: [\n";
            for (svc, _) in exports
                .iter()
                .filter(|(_, accounts)| accounts.contains(&account))
            {
                let to = local_subject(&svc.subject);
                let to = match to == svc.subject {
                    true => String::new(),
                    false => format!(", to: {}", conf_str(&to)),
                };
                let subject = conf_str(&svc.subject);
                s += &format!(
                    "      {{ service: {{ account: {HUB_ACCOUNT}, subject: {subject} }}{to} }}\n"
                );
            }
            s += "    ]\n  }\n";
        }
        Ok(s + "}\n")
    }

    /// Make each stream and bucket, or bring it to the layout (idempotent), as the hub's
    /// administrator; `created` is told each one made new (`provision_reporting`).
    pub async fn apply(
        &self,
        js: &jetstream::Context,
        mut created: impl FnMut(&str),
    ) -> Result<(), String> {
        let stream = |name: &str, subjects: Vec<String>| stream::Config {
            name: name.to_owned(),
            subjects,
            max_age: MAX_AGE,
            storage: stream::StorageType::File,
            duplicate_window: DUPLICATE_WINDOW,
            max_message_size: (MAX_MESSAGE_BYTES + (64 << 10)) as i32,
            ..Default::default()
        };
        let mut streams: Vec<stream::Config> = self
            .streams
            .iter()
            .map(|s| stream::Config {
                allow_direct: true,
                ..stream(&s.name, s.subjects.clone())
            })
            .collect();
        streams.push(stream::Config {
            retention: stream::RetentionPolicy::WorkQueue,
            max_age: Duration::ZERO,
            ..stream(REQUESTS, vec!["req.>".into(), format!("{HOST_PREFIX}.>")])
        });
        streams.push(stream::Config {
            allow_direct: true,
            max_messages_per_subject: 1,
            max_age: DUPLICATE_WINDOW,
            ..stream(REPLIES, vec![format!("{REPLY_PREFIX}.>")])
        });
        for config in streams {
            let name = config.name.clone();
            let absent = match js.get_stream(&name).await {
                Ok(_) => false,
                Err(e) => stream_absent(&name, e.kind())?,
            };
            let made = js.create_or_update_stream(config).await;
            made.map_err(|e| format!("making stream {name}: {e}"))?;
            if absent {
                created(&name);
            }
        }
        for unit in self.units.iter().filter(|u| u.identity.is_some()) {
            let config = kv::Config {
                bucket: bucket(&unit.unit),
                history: HISTORY,
                max_value_size: MAX_DOC_BYTES as i32,
                storage: stream::StorageType::File,
                ..Default::default()
            };
            let update = js.update_key_value(config.clone()).await.map(drop);
            let create = async { js.create_key_value(config.clone()).await.map(drop) };
            if create_missing_bucket(&config.bucket, update, create).await? {
                created(&config.bucket);
            }
        }
        Ok(())
    }
}

/// Whether a lookup of stream `name` found none; any other failure is the apply's, so
/// a stream that the hub has is not reported as made.
fn stream_absent(name: &str, kind: jetstream::context::GetStreamErrorKind) -> Result<bool, String> {
    use jetstream::context::GetStreamErrorKind as K;
    match kind {
        K::JetStream(e) if e.error_code() == jetstream::ErrorCode::STREAM_NOT_FOUND => Ok(true),
        kind => Err(format!("looking up stream {name}: {kind}")),
    }
}

/// Create `bucket` only where updating it found none; report whether it was made.
async fn create_missing_bucket(
    bucket: &str,
    update: Result<(), UpdateKeyValueError>,
    create: impl Future<Output = Result<(), CreateKeyValueError>>,
) -> Result<bool, String> {
    match update {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == UpdateKeyValueErrorKind::NotFound => {
            create
                .await
                .map_err(|e| format!("creating bucket {bucket}: {e}"))?;
            Ok(true)
        }
        Err(e) => Err(format!("updating bucket {bucket}: {e}")),
    }
}

/// Quote a value for `nats.conf`.
fn conf_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', r"\\").replace('"', "\\\""))
}

fn conf_list(items: &[String]) -> String {
    let items: Vec<String> = items.iter().map(|i| conf_str(i)).collect();
    format!("[{}]", items.join(", "))
}

/// `nats.conf`: the listen address, the JetStream store and the accounts (`render_conf`).
pub fn render_conf(listen: &str, port: u16, store_dir: &Path, accounts: &str) -> String {
    format!(
        "# hgl-ai hub, written by the kit's layout; writing it again replaces it.\n\
         host: {host}\nport: {port}\nmax_payload: {MAX_PAYLOAD}\npid_file: {pid}\n\n\
         jetstream {{\n  store_dir: {store}\n}}\n\n{accounts}",
        host = conf_str(listen),
        pid = conf_str(&store_dir.join("nats.pid").display().to_string()),
        store = conf_str(&store_dir.display().to_string()),
    )
}

/// A real `nats-server` with a layout applied, for a unit's integration tier: each
/// identity named has a credential of its own, and an administrator in `HUB` applied it.
pub struct LaidOut {
    hub: TestHub,
    client: async_nats::Client,
    /// Each time that the administrator's connection was made.
    connected: tokio::sync::mpsc::UnboundedReceiver<()>,
    admin: jetstream::Context,
    credentials: BTreeMap<String, Credential>,
    _dir: OwnedDir,
}

impl LaidOut {
    /// Start a server with `layout` for `identities`, and apply it.
    pub async fn start(layout: &Layout, identities: &[&str]) -> Self {
        Self::start_denying(layout, identities, &[]).await
    }

    /// As [`Self::start`], where the hub refuses each of `identities` a publish to the
    /// subjects `denied`, whatever the layout grants.
    pub async fn start_denying(layout: &Layout, identities: &[&str], denied: &[&str]) -> Self {
        let dir = OwnedDir::new("kit-layout").expect("a scratch directory");
        let admin = Credential::generate("admin").expect("a credential");
        let credentials: BTreeMap<String, Credential> = identities
            .iter()
            .map(|id| {
                (
                    (*id).to_owned(),
                    Credential::generate(id).expect("an identity"),
                )
            })
            .collect();
        let users: Vec<(String, String)> = credentials
            .values()
            .map(|c| (c.identity.clone(), c.public_key()))
            .collect();
        let accounts = layout.render_accounts(&[admin.public_key()], &users);
        let store = dir.path().join("store");
        std::fs::create_dir_all(&store).expect("the store's directory");
        let mut accounts = accounts.expect("the accounts");
        if !denied.is_empty() {
            let denied: Vec<String> = denied.iter().map(|s| (*s).to_owned()).collect();
            let publish = format!("publish: {{ deny: {}, allow:", conf_list(&denied));
            accounts = accounts.replace("publish: { allow:", &publish);
        }
        let conf = render_conf("127.0.0.1", 0, &store, &accounts);
        let hub = HubOptions::conf(conf).dir(dir.path()).start();
        let (made, mut connected) = tokio::sync::mpsc::unbounded_channel();
        let admin = async_nats::ConnectOptions::new()
            .nkey(admin.seed().to_owned())
            .event_callback(move |event| {
                if matches!(event, async_nats::Event::Connected) {
                    let _ = made.send(());
                }
                std::future::ready(())
            });
        let client = admin
            .connect(hub.url())
            .await
            .expect("the administrator connects");
        connected.recv().await.expect("the first connection");
        let admin = jetstream::new(client.clone());
        let applied = layout.apply(&admin, |_| {}).await;
        applied.expect("the layout applies");
        Self {
            hub,
            client,
            connected,
            admin,
            credentials,
            _dir: dir,
        }
    }

    /// JetStream as the hub's administrator, in `HUB`: for a test that does to the
    /// streams what the hub may, as drop a consumer.
    pub fn admin(&self) -> &jetstream::Context {
        &self.admin
    }

    /// The administrator's connection, for what [`Self::admin`] has no call for, as a
    /// stream's snapshot.
    pub fn admin_client(&self) -> &async_nats::Client {
        &self.client
    }

    /// Stop the server, do `act` with the directory of its store, and start it again at the
    /// same address: for a test that puts back the store's files. Each connection is made
    /// again, and this returns once the administrator's is.
    pub async fn while_stopped(&mut self, act: impl FnOnce(&Path)) {
        self.hub.stop_graceful();
        act(&self.hub.dir().join("store"));
        self.hub.start_same_port();
        self.connected.recv().await.expect("a new connection");
    }

    pub fn url(&self) -> &str {
        self.hub.url()
    }

    pub fn credential(&self, identity: &str) -> &Credential {
        &self.credentials[identity]
    }

    /// Connect as `identity`.
    pub async fn connect(
        &self,
        identity: &str,
        clock: Arc<dyn Clock>,
    ) -> Result<NatsHub, HubError> {
        NatsHub::connect_with(self.url(), self.credential(identity), clock).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contracts() -> PathBuf {
        crate::testing::data::contracts()
    }

    fn layout(units: &[&str]) -> Layout {
        let mut files = vec![(
            "common".to_owned(),
            "operator = \"operator\"\n[[stream]]\nname = \"EVT\"\nsubjects = [\"evt.>\"]\n\
             [[request]]\nname = \"req.*.health\"\nsenders = [\"deploy\", \"operator\"]\n"
                .to_owned(),
        )];
        files.extend(units.iter().map(|u| (u.to_string(), u.to_string())));
        Layout::from_files(&files).unwrap()
    }

    /// Every `contracts/*/hub.toml` of the tree is read, and each unit with an identity
    /// has an account.
    #[test]
    fn the_trees_hub_tomls_are_read() {
        let l = Layout::read(&contracts()).unwrap();
        assert_eq!(l.operator, "operator");
        assert!(l.streams.iter().any(|s| s.name == "EVT"));
        let accounts = l.accounts();
        for unit in ["rules", "lander", "tester", "operator"] {
            assert!(accounts.iter().any(|a| a == unit), "{unit}");
        }
        assert_eq!(l.account_of("lander").as_deref(), Some("lander"));
        assert_eq!(l.account_of("lander.host-a"), None);
        let hosts = layout(&["unit = \"bridge\"\nidentity = \"bridge\"\nper_host = true\n"]);
        assert_eq!(hosts.account_of("bridge.host-a").as_deref(), Some("bridge"));
        assert_eq!(hosts.account_of("bridge"), None);
        assert_eq!(hosts.account_of("bridge.a.b"), None);
    }

    /// The program has the layout of the tree that built it.
    #[test]
    fn the_layout_in_the_program_is_the_trees() {
        assert_eq!(Layout::built(), Layout::read(&contracts()));
    }

    /// A key that `file.hub.v1` does not name, at any level, is refused with its file and
    /// key: the forms of #2385 and #2416 before #2419.
    #[test]
    fn a_key_the_schema_does_not_name_is_refused() {
        for (text, key) in [
            (
                "unit = \"rules\"\n[requests.\"req.rules.set\"]\nsenders = [\"x\"]\n",
                "requests",
            ),
            ("unit = \"x\"\npublishes = [\"evt.x.>\"]\n", "publishes"),
            ("unit = \"x\"\n[exceptions]\na = 1\n", "exceptions"),
            (
                "unit = \"x\"\n[[request]]\nname = \"req.x.y\"\nsenders = [\"a\"]\nwho = 1\n",
                "who",
            ),
            (
                "unit = \"x\"\nidentity = \"x\"\n[[access]]\naccess = \"w\"\n\
                 target = { kind = \"subjects\", subject = \"note.>\", extra = 1 }\n",
                "extra",
            ),
            // A target of no fields too (r18 P2-5).
            (
                "unit = \"x\"\nidentity = \"x\"\n[[access]]\naccess = \"r\"\n\
                 target = { kind = \"account-info\", extra = 1 }\n",
                "extra",
            ),
        ] {
            let err = Layout::from_files(&[
                (
                    "common".into(),
                    "operator = \"operator\"\nstream = []\n".into(),
                ),
                ("contracts/x/hub.toml".into(), text.into()),
            ])
            .unwrap_err();
            assert!(
                err.contains("contracts/x/hub.toml") && err.contains(key),
                "{err}"
            );
        }
        for bad in [
            "unit = \"x\"\n[[request]]\nname = \"req.y.z\"\nsenders = [\"a\"]\n",
            "unit = \"x\"\noperator = \"o\"\n",
            "unit = \"x\"\nper_host = true\n",
            "identity = \"x\"\n",
        ] {
            let files = [
                (
                    "common".into(),
                    "operator = \"operator\"\nstream = []\n".into(),
                ),
                ("x".into(), bad.into()),
            ];
            assert!(Layout::from_files(&files).is_err(), "{bad}");
        }
    }

    /// The rights that follow a unit's names, its requests' senders, and its replies.
    #[test]
    fn rights_follow_the_names() {
        let l = layout(&[
            "unit = \"lander\"\nidentity = \"lander\"\n[[request]]\nname = \"req.lander.land\"\nsenders = [\"coordinator\"]\n",
            "unit = \"coordinator\"\nidentity = \"coordinator\"\n",
            "unit = \"deploy\"\nidentity = \"deploy\"\n",
        ]);
        let allow = |account: &str| l.publish_allow(account, "UKEY");
        let lander = allow("lander");
        for want in [
            "evt.lander.>",
            "_reply.lander.>",
            "JS.HUB.API.DIRECT.GET.REPLY._reply.lander.>",
            "JS.HUB.API.$KV.doc_lander.>",
            "JS.HUB.API.CONSUMER.CREATE.REQ.req_lander.req.lander.>",
            "$JS.ACK.REQ.req_lander.>",
            "JS.HUB.API.DIRECT.GET.KV_doc_coordinator.$KV.doc_coordinator.>",
            "JS.HUB.API.CONSUMER.CREATE.EVT.>",
        ] {
            assert!(lander.iter().any(|a| a == want), "lander: {want}");
        }
        for never in [
            "req.lander.land",
            "JS.HUB.API.DIRECT.GET.REPLY._reply.coordinator.>",
            "JS.HUB.API.$KV.doc_coordinator.>",
            "JS.HUB.API.STREAM.PURGE.KV_doc_coordinator",
            "JS.HUB.API.STREAM.PURGE.KV_doc_lander",
            "JS.HUB.API.CONSUMER.CREATE.REQ.>",
            "JS.HUB.API.CONSUMER.CREATE.REQ",
        ] {
            assert!(!lander.iter().any(|a| a == never), "lander: {never}");
        }
        let coordinator = allow("coordinator");
        assert!(coordinator.iter().any(|a| a == "req.lander.land"));
        assert!(
            coordinator
                .iter()
                .any(|a| a == "JS.HUB.API.CONSUMER.CREATE.REPLY.*._reply.*.UKEY.*")
        );
        assert!(
            !coordinator
                .iter()
                .any(|a| a.starts_with("JS.HUB.API.CONSUMER.CREATE.REPLY.>"))
        );
        assert!(allow("deploy").iter().any(|a| a == "req.*.health"));
        assert!(allow("operator").iter().any(|a| a == "req.*.health"));
        assert!(!allow("operator").iter().any(|a| a.starts_with("evt.")));
        // Every export names its accounts.
        assert!(l.exports().values().all(|a| !a.is_empty()));
    }

    fn unit_toml(name: &str, consumes: &[&str]) -> (String, String) {
        let text = format!(
            "name = \"{name}\"\njob = \"x\"\nplatforms = []\nconsumes = {}\n",
            conf_list(&consumes.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>())
        );
        (format!("units/{name}/unit.toml"), text)
    }

    /// With each `unit.toml`, a unit reads its own names, what it consumes and what its
    /// rows add; the operator, and a layout with none, read everything.
    #[test]
    fn a_unit_reads_what_it_consumes() {
        let open = layout(&[
            "unit = \"tester\"\nidentity = \"tester\"\n",
            "unit = \"rules\"\nidentity = \"rules\"\n",
            "unit = \"state\"\nidentity = \"state\"\n",
            "unit = \"receiver\"\nidentity = \"receiver\"\n[[access]]\naccess = \"r\"\n\
             target = { kind = \"by-sequence\", stream = \"EVT\" }\n[[access]]\naccess = \"r\"\n\
             target = { kind = \"by-sequence\", stream = \"KV_doc_rules\" }\n",
        ]);
        assert_eq!(open.reads_of("state"), None);
        let l = open
            .clone()
            .with_units(&[
                unit_toml("tester", &[]),
                unit_toml("state", &["doc.tester.run.v1", "doc.rules.v2", "up.v1"]),
                unit_toml("cap", &["file.x.y.v1"]),
            ])
            .unwrap();
        assert_eq!(
            l.reads_of("state").unwrap(),
            [
                "doc.rules.>",
                "doc.state.>",
                "doc.tester.run",
                "doc.tester.run.>",
                "evt.*.up",
                "evt.state.>",
            ]
        );
        assert_eq!(
            l.reads_of("receiver").unwrap(),
            ["doc.receiver.>", "doc.rules.>", "evt.>", "evt.receiver.>"]
        );
        assert_eq!(l.reads_of("operator"), None);
        assert_eq!(l.services("operator"), open.services("operator"));
        let has = |account: &str, subject: &str| {
            let services = l.services(account);
            services.iter().any(|s| s.subject == subject)
        };
        for (want, account, subject) in [
            (true, "state", "$JS.API.CONSUMER.CREATE.EVT.>"),
            (true, "state", "$KV.doc_state.>"),
            (
                true,
                "state",
                "$JS.API.DIRECT.GET.KV_doc_tester.$KV.doc_tester.run.>",
            ),
            (
                true,
                "state",
                "$JS.API.CONSUMER.CREATE.KV_doc_tester.*.$KV.doc_tester.run.>",
            ),
            (true, "state", "$JS.API.DIRECT.GET.KV_doc_rules"),
            (false, "state", "$JS.API.DIRECT.GET.KV_doc_tester"),
            (false, "state", "$JS.API.STREAM.MSG.GET.KV_doc_tester"),
            (false, "state", "$JS.API.CONSUMER.CREATE.KV_doc_tester.>"),
            (false, "state", "$JS.API.STREAM.INFO.KV_doc_receiver"),
            (true, "tester", "$JS.API.STREAM.INFO.EVT"),
            (
                true,
                "tester",
                "$JS.API.CONSUMER.CREATE.KV_doc_rules.*.$KV.doc_rules.rules",
            ),
            (
                false,
                "tester",
                "$JS.API.DIRECT.GET.KV_doc_rules.$KV.doc_rules.>",
            ),
            (false, "tester", "$JS.API.STREAM.INFO.KV_doc_state"),
            (true, "receiver", "$JS.API.STREAM.MSG.GET.EVT"),
            (true, "receiver", "$JS.API.STREAM.MSG.GET.KV_doc_rules"),
            (false, "receiver", "$JS.API.CONSUMER.CREATE.EVT.>"),
            (false, "receiver", "$JS.API.DIRECT.GET.KV_doc_rules"),
        ] {
            assert_eq!(has(account, subject), want, "{account} {subject}");
        }
        // The mark of each read is on the key; a layout with no unit.toml has none.
        let users = [("state".to_owned(), "USTATE".to_owned())];
        let conf = l.render_accounts(&[], &users).unwrap();
        assert!(conf.contains("\"_identity.state\", \"_read.doc.rules.>\""));
        assert!(conf.contains("\"_read.evt.*.up\""));
        let conf = open.render_accounts(&[], &users).unwrap();
        assert!(!conf.contains("_read."));
    }

    /// Both kinds of file are read from a tree, and a unit may have only one of them.
    #[test]
    fn a_trees_unit_tomls_are_read_beside_its_hub_tomls() {
        let dir = OwnedDir::new("kit-units").unwrap();
        let write = |path: &str, text: &str| {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "contracts/common/hub.toml",
            "operator = \"operator\"\nstream = []\n",
        );
        for unit in ["a", "b", "receiver"] {
            let text = format!("unit = \"{unit}\"\nidentity = \"{unit}\"\n");
            write(&format!("contracts/{unit}/hub.toml"), &text);
        }
        for (name, consumes) in [("a", &["doc.b.x.v1"][..]), ("b", &[]), ("cap", &[])] {
            let (path, text) = unit_toml(name, consumes);
            write(&path, &text);
        }
        write("units/README.md", "no unit");
        let (contracts, units) = (dir.path().join("contracts"), dir.path().join("units"));
        let l = Layout::read_with_units(&contracts, &units).unwrap();
        let reads = l.reads_of("a").unwrap();
        assert_eq!(reads, ["doc.a.>", "doc.b.x", "doc.b.x.>", "evt.a.>"]);
        let reads = l.reads_of("receiver").unwrap();
        assert_eq!(reads, ["doc.receiver.>", "evt.receiver.>"]);
        assert!(Layout::read_with_units(&contracts, &dir.path().join("none")).is_err());
    }

    /// The notes are of a unit that consumes one, or the envelopes of all.
    #[test]
    fn only_a_unit_that_consumes_a_note_has_the_notes() {
        let common = "operator = \"operator\"\n[[stream]]\nname = \"EVT\"\n\
             subjects = [\"evt.>\"]\n[[stream]]\nname = \"NOTE\"\nsubjects = [\"note.>\"]\n";
        let unit = |u: &str| format!("unit = \"{u}\"\nidentity = \"{u}\"\n");
        let (a, b, c) = (unit("a"), unit("b"), unit("c"));
        let l = read(&[("common", common), ("a", &a), ("b", &b), ("c", &c)]).unwrap();
        let l = l.with_units(&[
            unit_toml("a", &["note.assign.v1"]),
            unit_toml("b", &["envelope.v1"]),
            unit_toml("c", &["evt.a.x.v1"]),
        ]);
        let l = l.unwrap();
        for (account, want) in [("a", true), ("b", true), ("c", false), ("operator", true)] {
            let services = l.services(account);
            let has = services.iter().any(|s| s.subject.contains(".NOTE"));
            assert_eq!(has, want, "{account}");
        }
    }

    /// `alive.v1` gives those keys of each unit's bucket, and no other key of it.
    #[test]
    fn a_unit_that_consumes_alive_reads_that_of_every_unit() {
        let l = layout(&[
            "unit = \"tester\"\nidentity = \"tester\"\n",
            "unit = \"bridge\"\nidentity = \"bridge\"\nper_host = true\n",
            "unit = \"page\"\nidentity = \"page\"\n",
            "unit = \"cap\"\n",
        ]);
        let files = [unit_toml("page", &["alive.v1"]), unit_toml("tester", &[])];
        let l = l.with_units(&files).unwrap();
        let reads = l.reads_of("page").unwrap();
        assert_eq!(reads, ["doc.*.alive.>", "doc.page.>", "evt.page.>"]);
        let gets = |account: &str| -> Vec<String> {
            let services = l.services(account).into_iter().map(|s| s.subject);
            services.filter(|s| s.contains("DIRECT.GET.KV_")).collect()
        };
        let page = gets("page");
        for unit in ["tester", "bridge"] {
            let of: Vec<&String> = page.iter().filter(|s| s.contains(unit)).collect();
            let want = format!("$JS.API.DIRECT.GET.KV_doc_{unit}.$KV.doc_{unit}.alive.>");
            assert_eq!(of, [&want]);
        }
        assert!(!page.iter().any(|s| s.contains("doc_cap")));
        assert!(!gets("tester").iter().any(|s| s.contains("alive")));
        let users = [("page".to_owned(), "UPAGE".to_owned())];
        let conf = l.render_accounts(&[], &users).unwrap();
        assert!(conf.contains("\"_read.doc.*.alive.>\""));
    }

    /// `wait.v1` gives those keys of each unit's bucket, and no other key of it; `wait.v2`
    /// grants none.
    #[test]
    fn a_unit_that_consumes_wait_reads_that_of_every_unit() {
        let l = layout(&[
            "unit = \"coordinator\"\nidentity = \"coordinator\"\n",
            "unit = \"lander\"\nidentity = \"lander\"\n",
            "unit = \"console\"\nidentity = \"console\"\n",
            "unit = \"watcher\"\nidentity = \"watcher\"\n",
            "unit = \"cap\"\n",
        ]);
        let files = [
            unit_toml("console", &["wait.v1"]),
            unit_toml("watcher", &["wait.v2"]),
            unit_toml("coordinator", &[]),
        ];
        let l = l.with_units(&files).unwrap();
        let reads = l.reads_of("console").unwrap();
        assert_eq!(reads, ["doc.*.wait.>", "doc.console.>", "evt.console.>"]);
        let watcher_reads = l.reads_of("watcher").unwrap();
        assert_eq!(watcher_reads, ["doc.watcher.>", "evt.watcher.>"]);
        let services = |account: &str| -> Vec<String> {
            l.services(account).into_iter().map(|s| s.subject).collect()
        };
        let console = services("console");
        for unit in ["coordinator", "lander"] {
            let gets: Vec<&String> = console
                .iter()
                .filter(|s| s.contains(&format!("DIRECT.GET.KV_doc_{unit}")))
                .collect();
            let want_get = format!("$JS.API.DIRECT.GET.KV_doc_{unit}.$KV.doc_{unit}.wait.>");
            assert_eq!(gets, [&want_get]);
            let creates: Vec<&String> = console
                .iter()
                .filter(|s| s.contains(&format!("CONSUMER.CREATE.KV_doc_{unit}")))
                .collect();
            let want_create =
                format!("$JS.API.CONSUMER.CREATE.KV_doc_{unit}.*.$KV.doc_{unit}.wait.>");
            assert_eq!(creates, [&want_create]);
        }
        assert!(!console.iter().any(|s| s.contains("doc_cap")));
        assert!(!services("watcher").iter().any(|s| s.contains(".wait.")));
        assert!(!services("coordinator").iter().any(|s| s.contains(".wait.")));
        let users = [("console".to_owned(), "UCONSOLE".to_owned())];
        let conf = l.render_accounts(&[], &users).unwrap();
        assert!(conf.contains("\"_read.doc.*.wait.>\""));
        assert!(conf.contains(
            "\"JS.HUB.API.CONSUMER.CREATE.KV_doc_coordinator.*.$KV.doc_coordinator.wait.>\""
        ));
    }

    /// Two rights of one request are one: a row for a whole bucket takes in some keys of it.
    #[test]
    fn a_right_within_another_is_left_out() {
        let l = layout(&[
            "unit = \"tester\"\nidentity = \"tester\"\n",
            "unit = \"state\"\nidentity = \"state\"\n[[access]]\naccess = \"r\"\n\
             target = { kind = \"keys\", bucket = \"doc_tester\", keys = \">\" }\n",
        ]);
        let l = l
            .with_units(&[unit_toml("state", &["doc.tester.run.v1"])])
            .unwrap();
        let services = l.services("state");
        let gets: Vec<&str> = services
            .iter()
            .map(|s| s.subject.as_str())
            .filter(|s| s.contains(".$KV.doc_tester."))
            .collect();
        assert_eq!(gets, ["$JS.API.DIRECT.GET.KV_doc_tester.$KV.doc_tester.>"]);
    }

    #[test]
    fn a_unit_toml_that_names_no_contract_is_refused() {
        let l = layout(&["unit = \"x\"\nidentity = \"x\"\n"]);
        for bad in ["evt.>", "evt.a.b", "evt.a.*.v1", "evt..b.v1", "doc.a.b.v0"] {
            let err = l.clone().with_units(&[unit_toml("x", &[bad])]).unwrap_err();
            assert!(
                err.contains("units/x/unit.toml") && err.contains(bad),
                "{err}"
            );
        }
        let twice = [unit_toml("x", &[]), unit_toml("x", &[])];
        assert!(l.clone().with_units(&twice).is_err());
        assert!(l.with_units(&[unit_toml("X", &[])]).is_err());
    }

    #[test]
    fn only_the_unit_can_pass_and_each_host_pulls_its_own_queue() {
        let l = layout(&[
            "unit = \"worker\"\nidentity = \"svc.pool\"\nper_host = true\n[[request]]\nname = \"req.worker.run.item\"\nsenders = [\"asker\"]\n",
            "unit = \"asker\"\nidentity = \"asker.one\"\n",
        ]);
        let pass = host_subject("req.worker.run.item", "b", true);
        for account in l.accounts() {
            let grants = l.publish_allow(&account, "UKEY");
            let allows = |s: &str| grants.iter().any(|g| crate::hub::matches(g, s));
            assert_eq!(allows(&pass), account == "worker");
            assert_eq!(allows("_req.worker.b.ask.run.item"), account == "asker");
            assert!(!allows("_req.worker.b.ask.run"));
        }
        let users = [
            ("svc.pool.a".into(), "UA".into()),
            ("svc.pool.b".into(), "UB".into()),
        ];
        let conf = l.render_accounts(&[], &users).unwrap();
        let a = conf.lines().find(|l| l.ends_with("# svc.pool.a")).unwrap();
        assert!(a.contains("MSG.NEXT.REQ.req_worker~a"));
        assert!(!a.contains("MSG.NEXT.REQ.req_worker~b"));
        assert!(l.account_of("svc.pool.bad_host").is_none());
    }

    #[test]
    fn conf_golden() {
        let l = layout(&["unit = \"rules\"\nidentity = \"rules\"\n"]);
        let accounts = l
            .render_accounts(&["UADMIN".into()], &[("rules".into(), "URULES".into())])
            .unwrap();
        let conf = render_conf("127.0.0.1", 4222, Path::new("/srv/hub"), &accounts);
        let pid_sep = if cfg!(windows) { r"\\" } else { "/" };
        assert!(conf.starts_with(&format!(
            "# hgl-ai hub, written by the kit's layout; writing it again replaces it.\n\
             host: \"127.0.0.1\"\nport: 4222\nmax_payload: 4MB\npid_file: \"/srv/hub{pid_sep}nats.pid\"\n\n\
             jetstream {{\n  store_dir: \"/srv/hub\"\n}}\n\naccounts {{\n  HUB {{\n    jetstream: enabled\n\
             \x20   users: [\n      {{ nkey: \"UADMIN\" }}  # administrator\n"
        )), "{conf}");
        assert!(
            conf.contains("{ service: \"evt.rules.>\", accounts: [\"rules\"] }"),
            "{conf}"
        );
        assert!(conf.contains(
            "{ service: { account: HUB, subject: \"$JS.API.CONSUMER.MSG.NEXT.REQ.req_rules\" }, to: \"JS.HUB.API.CONSUMER.MSG.NEXT.REQ.req_rules\" }"
        ), "{conf}");
        assert!(
            conf.contains(
                "subscribe: { allow: [\"_INBOX.URULES.>\"], deny: [\"_identity.rules\"] }"
            ),
            "{conf}"
        );
        // Each identity may ask the hub which identity its key is.
        assert!(conf.contains("\"$SYS.REQ.USER.INFO\"]"), "{conf}");
        assert!(render_conf("::", 1, Path::new(r#"/a"b"#), "").contains(r#"store_dir: "/a\"b""#));
        let unknown = l.render_accounts(&[], &[("stranger".into(), "U1".into())]);
        assert!(unknown.is_err());
    }

    #[tokio::test]
    async fn only_a_missing_bucket_is_created_and_reported() {
        let missing = Err(UpdateKeyValueErrorKind::NotFound.into());
        assert!(
            create_missing_bucket("doc_x", missing, async { Ok(()) })
                .await
                .unwrap()
        );
        let unexpected = || async { panic!("only a missing bucket may be created") };
        assert!(
            !create_missing_bucket("doc_x", Ok(()), unexpected())
                .await
                .unwrap()
        );
        let timed_out = Err(UpdateKeyValueErrorKind::TimedOut.into());
        assert!(
            create_missing_bucket("doc_x", timed_out, unexpected())
                .await
                .is_err()
        );
    }

    /// The configuration of the tree's layout, an identity for each unit, is one that
    /// `nats-server -t` accepts.
    #[cfg(feature = "integration")]
    #[test]
    fn conf_parses_with_nats_server() {
        let bin = crate::testing::hub_process::nats_server(true).unwrap();
        let l = Layout::read(&contracts()).unwrap();
        let key = |id: &str| Credential::generate(id).unwrap().public_key();
        let users: Vec<(String, String)> = l
            .units
            .iter()
            .filter_map(|u| u.identity.clone().map(|id| (id, u.per_host)))
            .map(|(id, per_host)| if per_host { format!("{id}.h") } else { id })
            .chain([l.operator.clone()])
            .map(|id| (id.clone(), key(&id)))
            .collect();
        let accounts = l.render_accounts(&[key("admin")], &users).unwrap();
        let dir = OwnedDir::new("kit-conf").unwrap();
        let path = dir.path().join("nats.conf");
        let conf = render_conf("127.0.0.1", 4222, &dir.path().join("store"), &accounts);
        std::fs::write(&path, conf).unwrap();
        let o = std::process::Command::new(bin)
            .arg("-t")
            .arg("-c")
            .arg(&path)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }

    fn read(files: &[(&str, &str)]) -> Result<Layout, String> {
        let files: Vec<(String, String)> = files
            .iter()
            .map(|(n, t)| ((*n).to_owned(), (*t).to_owned()))
            .collect();
        Layout::from_files(&files)
    }

    /// One identity names one account: a fixed identity in a per-host range, two equal
    /// ranges, or the operator in one, is refused; a range of a longer name is not one.
    #[test]
    fn identities_that_overlap_are_refused() {
        let common = |operator: &str| format!("operator = \"{operator}\"\nstream = []\n");
        let unit = |u: &str, id: &str, per_host: bool| {
            format!("unit = \"{u}\"\nidentity = \"{id}\"\nper_host = {per_host}\n")
        };
        let cases = [
            (
                "operator",
                unit("bridge", "bridge", true),
                unit("h", "bridge.h", false),
                false,
            ),
            (
                "operator",
                unit("a", "x", true),
                unit("b", "x", true),
                false,
            ),
            (
                "bridge.h",
                unit("bridge", "bridge", true),
                unit("c", "c", false),
                false,
            ),
            (
                "operator",
                unit("a", "x", false),
                unit("b", "x", false),
                false,
            ),
            (
                "operator",
                unit("bridge", "bridge", true),
                unit("h", "bridge.h", true),
                true,
            ),
            (
                "operator",
                unit("bridge", "bridge", true),
                unit("h", "bridge.h.i", false),
                true,
            ),
        ];
        for (operator, a, b, ok) in cases {
            let common = common(operator);
            let got = read(&[("common", &common), ("a", &a), ("b", &b)]);
            assert_eq!(got.is_ok(), ok, "{operator} {a} {b}: {got:?}");
            if let Err(e) = got {
                assert!(e.contains("overlap"), "{e}");
            }
        }
    }

    /// `file.hub.v1` requires the common file's `stream`, and a unit's has none.
    #[test]
    fn the_common_file_names_its_streams() {
        let err = read(&[("common", "operator = \"operator\"\n")]).unwrap_err();
        assert!(err.contains("common") && err.contains("stream"), "{err}");
        let unit = "unit = \"x\"\nstream = []\n";
        let err = read(&[("common", "operator = \"o\"\nstream = []\n"), ("x", unit)]).unwrap_err();
        assert!(err.contains("x:") && err.contains("no stream"), "{err}");
    }

    /// Only a stream that the hub does not have is absent; any other failure of the
    /// lookup is the apply's.
    #[test]
    fn only_a_missing_stream_is_absent() {
        use jetstream::context::GetStreamErrorKind as K;
        let api = |code: u64| {
            let e = serde_json::json!({ "code": 404, "err_code": code, "description": "x" });
            K::JetStream(serde_json::from_value(e).unwrap())
        };
        assert_eq!(stream_absent("EVT", api(10059)), Ok(true));
        assert!(stream_absent("EVT", api(10039)).is_err());
        let err = stream_absent("EVT", K::Request).unwrap_err();
        assert!(err.contains("looking up stream EVT"), "{err}");
    }
}
