//! `install rights` (hgl-ai#4104): what units may do on the hub, from the files of the
//! versions in use. A version brings the rights of its own unit only, and a right goes with
//! the last version that has it.
//!
//! The record beside the hub's configuration holds those files, and the rights that the hub
//! was given with them. A hub without one has the rights of the installer that applied it.
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::Path,
};

use anyhow::{Result, anyhow, ensure};
use hgl_ai_kit::{
    hub::{EVENTS, NOTES, covers, is_sender, nats::bucket},
    testing::layout::{
        Access, AccessRow, Layout, RequestRow, Service, StreamRow, Target, UnitRights,
    },
};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value, json};

use crate::managed::{Managed, READ_LIMIT};

/// The record's name, in the hub's folder.
pub const FILE: &str = "rights";

/// The operator, as a sender and as its account.
const OPERATOR: &str = "operator";

/// Units whose requests carry the owner's word or change what every unit may do. A landing
/// gives no request to them, but for those of [`harmless`].
const GUARDED: [&str; 5] = ["owner", "rules", "lander", "deploy", "release"];

/// The requests that any landing may give, whichever unit they go to.
fn harmless(name: &str) -> bool {
    let health = name.strip_prefix("req.").and_then(|n| n.split_once('.'));
    health.is_some_and(|(_, word)| word == "health") || name == "req.owner.find"
}

/// Path to text, as a build's record has them.
type Files = BTreeMap<String, String>;

/// What deploy asks for.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// Each unit's versions in use: wanted, installed and kept, on any host.
    in_use: BTreeMap<String, BTreeSet<String>>,
    /// By unit and version. Those of a version that the record holds need not come again.
    #[serde(default)]
    files: BTreeMap<String, BTreeMap<String, Files>>,
}

impl Request {
    pub fn read(from: impl Read) -> Result<Self> {
        let mut text = String::new();
        from.take(READ_LIMIT as u64 + 1).read_to_string(&mut text)?;
        ensure!(text.len() <= READ_LIMIT, "oversized request");
        serde_json::from_str(&text).map_err(|e| anyhow!("invalid request: {e}"))
    }
}

/// A right that a version has and `install rights` does not give.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Left {
    pub unit: String,
    pub version: String,
    /// Whose right it would be: a unit, `operator`, or `hub` for a setting of the hub.
    pub of: String,
    pub right: String,
    /// Whether `install apply` of this installer can give it.
    pub by_apply: bool,
}

/// One line for each right, with the versions that have it.
pub fn lines(left: &[Left]) -> Vec<String> {
    let mut rights = BTreeMap::<_, Vec<String>>::new();
    for l in left {
        let versions = rights.entry((&l.of, &l.right, l.by_apply)).or_default();
        versions.push(format!("{}@{:.12}", l.unit, l.version));
    }
    let line = |((of, right, by_apply), versions): ((&String, &String, bool), Vec<String>)| {
        let who = if by_apply {
            "only install apply gives it"
        } else {
            "this installer cannot give it"
        };
        format!("{of}: {right} ({}), {who}", versions.join(", "))
    };
    rights.into_iter().map(line).collect()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stream {
    name: String,
    subjects: Vec<String>,
}

/// What the hub gives one unit beside what follows its name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Given {
    identity: String,
    per_host: bool,
    #[serde(serialize_with = "write_rows")]
    access: Vec<AccessRow>,
    /// The requests that it may send.
    asks: BTreeSet<String>,
}

/// The rights of every unit that has an identity on the hub.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rights {
    operator: String,
    /// The requests that the operator may send.
    asks: BTreeSet<String>,
    streams: Vec<Stream>,
    units: BTreeMap<String, Given>,
}

fn target(of: &Target) -> Value {
    let (kind, fields) = match of {
        Target::AccountInfo {} => ("account-info", vec![]),
        Target::StreamInfo { stream } => ("stream-info", vec![("stream", stream)]),
        Target::Keys { bucket, keys } => ("keys", vec![("bucket", bucket), ("keys", keys)]),
        Target::DirectKeys { bucket, keys } => {
            ("direct-keys", vec![("bucket", bucket), ("keys", keys)])
        }
        Target::Stream { stream } => ("stream", vec![("stream", stream)]),
        Target::Feed { stream, consumer } => {
            ("feed", vec![("stream", stream), ("consumer", consumer)])
        }
        Target::ProvisionedFeed { stream, consumer } => (
            "provisioned-feed",
            vec![("stream", stream), ("consumer", consumer)],
        ),
        Target::LastForSubject { stream, subject } => (
            "last-for-subject",
            vec![("stream", stream), ("subject", subject)],
        ),
        Target::BySequence { stream } => ("by-sequence", vec![("stream", stream)]),
        Target::Subjects { subject } => ("subjects", vec![("subject", subject)]),
        Target::Canary { bucket } => ("canary", vec![("bucket", bucket)]),
    };
    let mut out = Map::new();
    out.insert("kind".into(), kind.into());
    for (key, value) in fields {
        out.insert(key.into(), value.as_str().into());
    }
    out.into()
}

/// As `file.hub.v1` has it, which the kit reads and does not write.
fn write_rows<S: Serializer>(rows: &[AccessRow], to: S) -> std::result::Result<S::Ok, S::Error> {
    to.collect_seq(rows.iter().map(|row| {
        let access = match row.access {
            Access::R => "r",
            Access::W => "w",
            Access::Rw => "rw",
        };
        json!({"target": target(&row.target), "access": access})
    }))
}

/// What a person reads of a row. JSON shows any odd character in it.
fn phrase(row: &AccessRow) -> String {
    let verb = if row.access.writes() {
        "writing"
    } else {
        "reading"
    };
    match &row.target {
        Target::Subjects { subject } if well_formed(subject) => format!("{verb} {subject}"),
        other => format!("{verb} {}", target(other)),
    }
}

/// A row that reads and writes, as two: the one can be ordinary and the other not.
fn sides(row: AccessRow) -> Vec<AccessRow> {
    if row.access != Access::Rw {
        return vec![row];
    }
    let side = |access| AccessRow {
        target: row.target.clone(),
        access,
    };
    vec![side(Access::R), side(Access::W)]
}

fn well_formed(subject: &str) -> bool {
    let tokens: Vec<_> = subject.split('.').collect();
    let last = tokens.len() - 1;
    tokens.iter().enumerate().all(|(at, token)| match *token {
        "*" => true,
        ">" => at == last,
        token => {
            !token.is_empty()
                && token
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"$_-~=/".contains(&c))
        }
    })
}

/// Whether the hub's file can hold this row, by a person's hand too. The kit's private
/// requests are no unit's (`Layout::from_files`).
fn possible(row: &AccessRow) -> bool {
    let private = matches!(&row.target, Target::Subjects { subject }
        if matches!(subject.split('.').next(), Some("_req" | "*" | ">")));
    let mut services = row.target.services(row.access).into_iter();
    !private && services.all(|s| well_formed(&s.subject))
}

/// The streams of events and notes, and the bucket of one unit's documents.
fn is_read(stream: &str) -> bool {
    let document = stream.strip_prefix("KV_").is_some_and(is_document);
    [EVENTS, NOTES].contains(&stream) || document
}

fn is_document(name: &str) -> bool {
    name.strip_prefix("doc_").is_some_and(is_unit)
}

/// Whether a landing gives this row: a write under the unit's own names, or a read of
/// events, notes and documents.
fn ordinary(unit: &str, row: &AccessRow) -> bool {
    match (&row.target, row.access) {
        (Target::Subjects { subject }, Access::W) => covers(&format!("evt.{unit}.>"), subject),
        (Target::Keys { bucket: of, .. } | Target::DirectKeys { bucket: of, .. }, access) => {
            match access {
                Access::W => *of == bucket(unit),
                Access::R => is_document(of),
                Access::Rw => false,
            }
        }
        (
            Target::Stream { stream }
            | Target::BySequence { stream }
            | Target::Feed { stream, .. }
            | Target::ProvisionedFeed { stream, .. }
            | Target::LastForSubject { stream, .. },
            Access::R,
        ) => is_read(stream),
        _ => false,
    }
}

/// A request to every unit, of the common file.
fn is_common(name: &str) -> bool {
    name.starts_with("req.*.")
}

/// Whether a landing gives this request.
fn ordinary_ask(name: &str) -> bool {
    let mut tokens = name.split('.').skip(1);
    let (to, word) = (tokens.next(), tokens.next());
    let guarded = to.is_none_or(|to| to == "*" || GUARDED.contains(&to));
    word != Some("override") && (harmless(name) || !guarded)
}

fn reaches(asks: &BTreeSet<String>, name: &str) -> bool {
    asks.iter().any(|a| covers(a, name))
}

fn within(row: &AccessRow, all: &BTreeSet<Service>) -> bool {
    let has = |s: &Service| {
        let mut all = all.iter();
        all.any(|o| o.stream == s.stream && covers(&o.subject, &s.subject))
    };
    row.target.services(row.access).iter().all(has)
}

impl Rights {
    pub fn of(layout: &Layout) -> Self {
        let asks = |who: &str| -> BTreeSet<String> {
            let rows = layout.requests.iter();
            let own = rows.filter(|r| r.senders.iter().any(|s| s == who));
            own.map(|r| r.name.clone()).collect()
        };
        let streams = layout.streams.iter().map(|s| Stream {
            name: s.name.clone(),
            subjects: s.subjects.clone(),
        });
        let units = layout.units.iter().filter_map(|u| {
            let given = Given {
                identity: u.identity.clone()?,
                per_host: u.per_host,
                access: u.access.iter().cloned().flat_map(sides).collect(),
                asks: asks(&u.unit),
            };
            Some((u.unit.clone(), given))
        });
        Self {
            operator: layout.operator.clone(),
            asks: asks(OPERATOR),
            streams: streams.collect(),
            units: units.collect(),
        }
    }

    /// The hub's layout with these rights. Every read of events, notes and documents is open
    /// in it, as in the contracts' own (#2479).
    pub fn layout(&self) -> Layout {
        let mut senders = BTreeMap::<&String, Vec<String>>::new();
        let units = self
            .units
            .iter()
            .map(|(unit, given)| (unit.as_str(), given));
        let asks = units.map(|(unit, given)| (unit, &given.asks));
        for (who, asks) in asks.chain([(OPERATOR, &self.asks)]) {
            for name in asks {
                senders.entry(name).or_default().push(who.into());
            }
        }
        let requests = senders.into_iter().map(|(name, senders)| RequestRow {
            name: name.clone(),
            senders,
            roles: None,
            note: None,
        });
        let streams = self.streams.iter().map(|s| StreamRow {
            name: s.name.clone(),
            subjects: s.subjects.clone(),
        });
        let units = self.units.iter().map(|(unit, given)| UnitRights {
            unit: unit.clone(),
            identity: Some(given.identity.clone()),
            per_host: given.per_host,
            access: given.access.clone(),
        });
        Layout {
            operator: self.operator.clone(),
            streams: streams.collect(),
            units: units.collect(),
            requests: requests.collect(),
            consumed: None,
        }
    }
}

fn is_unit(name: &str) -> bool {
    name.len() <= 32
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn is_version(name: &str) -> bool {
    let hex = |c: u8| matches!(c, b'0'..=b'9' | b'a'..=b'f');
    name.len() == 40 && name.bytes().all(hex)
}

/// `req.<owner>.<word>...`, where the owner is `*` in the common file.
fn is_request(name: &str, owner: &str) -> bool {
    let word = |t: &str| {
        t.starts_with(|c: char| c.is_ascii_lowercase())
            && t.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c))
    };
    let words = name.strip_prefix("req.");
    let words = words.and_then(|n| n.strip_prefix(owner)?.strip_prefix('.'));
    words.is_some_and(|words| words.split('.').all(word))
}

/// Whose `hub.toml` this is.
fn owner(path: &str) -> Option<&str> {
    let owner = path.strip_prefix("contracts/")?.strip_suffix("/hub.toml")?;
    is_unit(owner).then_some(owner)
}

/// A `hub.toml` of any version. What this installer does not know in it is named and never
/// given, so that a newer file holds up only the unit that needs it.
#[derive(Deserialize)]
struct HubFile {
    unit: Option<String>,
    identity: Option<String>,
    #[serde(default)]
    per_host: bool,
    #[serde(default)]
    access: Vec<Value>,
    #[serde(default)]
    request: Vec<Asked>,
    operator: Option<String>,
    #[serde(default)]
    stream: Vec<Value>,
    #[serde(flatten)]
    more: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct Asked {
    name: String,
    senders: Vec<String>,
    #[serde(flatten)]
    more: BTreeMap<String, Value>,
}

impl Asked {
    /// Another key could narrow the right, and this installer would give it whole.
    fn is_known(&self, owner: &str) -> bool {
        let known = |key: &String| ["roles", "note"].contains(&key.as_str());
        self.more.keys().all(known) && is_request(&self.name, owner)
    }
}

/// What the files of one version say of its own unit.
#[derive(Default)]
struct Stated {
    identity: Option<(String, bool)>,
    access: Vec<AccessRow>,
    asks: BTreeSet<String>,
    /// What the operator may ask of this unit, and of every unit.
    operator: BTreeSet<String>,
    /// The common file is among the files.
    common: bool,
    operator_identity: Option<String>,
    streams: Vec<Value>,
    /// Whose it is, and what this installer cannot read.
    unknown: Vec<(String, String)>,
}

impl Stated {
    fn read(unit: &str, files: &Files) -> Result<Self> {
        let mut out = Self::default();
        for (path, text) in files {
            let Some(owner) = owner(path) else { continue };
            let file: HubFile =
                toml::from_str(text).map_err(|e| anyhow!("{path} of {unit}: {}", e.message()))?;
            let (own, common) = (owner == unit, owner == "common");
            for row in &file.request {
                let known = row.is_known(if common { "*" } else { owner });
                let sends = |who: &str| row.senders.iter().any(|s| s == who);
                let of_operator = (own || common) && sends(OPERATOR);
                for (who, named, asks) in [
                    (unit, sends(unit), &mut out.asks),
                    (OPERATOR, of_operator, &mut out.operator),
                ] {
                    if named && known {
                        asks.insert(row.name.clone());
                    } else if named {
                        let what = format!("sending {:?} as its row in {path} says", row.name);
                        out.unknown.push((who.into(), what));
                    }
                }
            }
            if own || common {
                let of = if own { unit } else { "hub" };
                let keys = file.more.keys();
                let keys = keys.map(|key| (of.into(), format!("the key {key:?} of {path}")));
                out.unknown.extend(keys);
            }
            if common {
                out.common = true;
                out.operator_identity = file.operator;
                out.streams = file.stream;
            } else if own {
                ensure!(
                    file.unit.as_deref() == Some(unit),
                    "{path} is of another unit than {unit}"
                );
                if let Some(id) = file.identity {
                    ensure!(is_sender(&id), "{path}: {id:?} is not a hub identity");
                    out.identity = Some((id, file.per_host));
                }
                for value in file.access {
                    match AccessRow::deserialize(&value) {
                        Ok(row) => out.access.extend(sides(row)),
                        Err(_) => {
                            let row = format!("the access row {value}");
                            out.unknown.push((unit.into(), row));
                        }
                    }
                }
            }
        }
        Ok(out)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    /// The administrator's public key of the hub that this is of.
    issuer: String,
    /// What the hub was given last.
    rights: Rights,
    /// The files of each version in use, by unit and version. `None`: nobody gave them.
    held: BTreeMap<String, BTreeMap<String, Option<Files>>>,
}

impl Record {
    /// Of a hub that has the rights of `layout` and no record yet.
    pub fn new(issuer: String, layout: &Layout) -> Self {
        let (rights, held) = (Rights::of(layout), BTreeMap::new());
        Self {
            issuer,
            rights,
            held,
        }
    }

    /// The record of the hub in `root`, with its text.
    pub fn read(managed: &Managed, root: &Path) -> Result<Option<(String, Self)>> {
        let Some(text) = managed.read(&root.join(FILE))? else {
            return Ok(None);
        };
        let record = serde_json::from_str(&text)
            .map_err(|e| anyhow!("the record of rights is not of this installer: {e}"))?;
        Ok(Some((text, record)))
    }

    pub fn check_issuer(&self, admin: &str) -> Result<()> {
        ensure!(self.issuer == admin, "foreign record of rights");
        Ok(())
    }

    pub fn text(&self) -> Result<String> {
        let text = serde_json::to_string(self)?;
        ensure!(text.len() <= READ_LIMIT, "oversized record of rights");
        Ok(text)
    }

    /// Hold the files of the versions that `request` names, and no longer those of other
    /// versions of the same units. A unit with no version named stays as it is.
    fn hold(&mut self, request: Request) -> Result<()> {
        let Request { in_use, mut files } = request;
        for (unit, versions) in in_use {
            ensure!(
                is_unit(&unit) && ![OPERATOR, "common"].contains(&unit.as_str()),
                "{unit:?} is no unit"
            );
            if versions.is_empty() {
                continue;
            }
            let mut given = files.remove(&unit).unwrap_or_default();
            let mut before = self.held.remove(&unit).unwrap_or_default();
            let mut held = BTreeMap::new();
            for version in versions {
                ensure!(is_version(&version), "{version:?} of {unit} is no version");
                let new = given.remove(&version);
                for path in new.iter().flat_map(Files::keys) {
                    ensure!(
                        owner(path).is_some()
                            || *path == format!("units/{unit}/unit.toml")
                            || (unit == "release" && path == "units/release/release.toml"),
                        "{path:?} of {unit} is no file that rights come from"
                    );
                }
                let old = before.remove(&version).flatten();
                let files = match (old, new) {
                    (Some(old), Some(new)) => Some(filled_in(&unit, &version, old, new)?),
                    (old, new) => new.or(old),
                };
                if files.is_none() {
                    report!(
                        "nobody gave the files of {unit}@{version}, so {unit} keeps every right \
                         that it has"
                    );
                }
                held.insert(version, files);
            }
            unnamed(&unit, given.keys().next())?;
            self.held.insert(unit, held);
        }
        for (unit, given) in &files {
            unnamed(unit, given.keys().next())?;
        }
        Ok(())
    }

    /// `base` with the rights of each unit whose files are held. Without `person` what a
    /// landing cannot give is left out, unless the hub has it already.
    fn merged(&self, base: Rights, person: bool) -> Result<(Rights, Vec<Left>)> {
        let before = &self.rights;
        let now = before.layout();
        let (mut out, mut left) = (base, vec![]);
        // What the operator may ask of every unit is in the common file of each version.
        let (mut common, mut all_known) = (BTreeSet::new(), !self.held.is_empty());
        for (unit, versions) in &self.held {
            let had = before.units.get(unit);
            let services = had.map(|_| now.services(unit)).unwrap_or_default();
            let entry = out.units.get(unit).or(had).cloned();
            let (mut access, mut asks) = (Vec::<AccessRow>::new(), BTreeSet::new());
            let (mut operator, mut keeps) = (BTreeSet::new(), false);
            for (version, files) in versions {
                let Some(files) = files else {
                    (keeps, all_known) = (true, false);
                    continue;
                };
                let mut leave = |of: &str, right: String, by_apply: bool| {
                    left.push(Left {
                        unit: unit.clone(),
                        version: version.clone(),
                        of: of.into(),
                        right,
                        by_apply,
                    })
                };
                let stated = Stated::read(unit, files)?;
                if let Some(id) = stated.operator_identity.filter(|id| *id != out.operator) {
                    leave("hub", format!("the operator's identity {id:?}"), false);
                }
                for row in stated.streams {
                    let known = Stream::deserialize(&row).is_ok_and(|s| out.streams.contains(&s));
                    if !known {
                        leave("hub", format!("the stream {row}"), false);
                    }
                }
                all_known &= stated.common;
                let (of_all, of_unit): (BTreeSet<_>, BTreeSet<_>) =
                    stated.operator.into_iter().partition(|n| is_common(n));
                for name in of_all {
                    let has = reaches(&before.asks, &name);
                    if !has {
                        leave(OPERATOR, format!("sending {name}"), true);
                    }
                    if has || person {
                        common.insert(name);
                    }
                }
                let Some(entry) = &entry else {
                    // A command has none, and no rights.
                    if let Some((id, _)) = stated.identity {
                        leave(unit, format!("the new identity {id}"), false);
                    }
                    continue;
                };
                let Some((id, per_host)) = stated.identity else {
                    let none = "no identity in its hub.toml, so it keeps what it has";
                    leave(unit, none.into(), false);
                    keeps = true;
                    continue;
                };
                if (&id, per_host) != (&entry.identity, entry.per_host) {
                    let hosts = if per_host { " for each host" } else { "" };
                    leave(unit, format!("the new identity {id}{hosts}"), false);
                }
                for row in stated.access {
                    // First of all: a wider right covers an ill-formed subject too, and once
                    // that right goes the subject would be in the hub's file by itself.
                    let possible = possible(&row);
                    let has = had.is_some() && within(&row, &services);
                    let gives = possible && (has || ordinary(unit, &row));
                    if !gives {
                        leave(unit, phrase(&row), possible);
                    }
                    if (gives || (person && possible)) && !access.contains(&row) {
                        access.push(row);
                    }
                }
                let mute = crate::hub::asks_nothing(unit);
                for name in stated.asks {
                    let has = had.is_some_and(|had| reaches(&had.asks, &name));
                    let gives = has || ordinary_ask(&name);
                    // The hub's file has such a row, and no key may use it.
                    if !gives || mute {
                        leave(unit, format!("sending {name}"), !mute);
                    }
                    if gives || person {
                        asks.insert(name);
                    }
                }
                for name in of_unit {
                    let has = reaches(&before.asks, &name);
                    if !has {
                        leave(OPERATOR, format!("sending {name}"), true);
                    }
                    if has || person {
                        operator.insert(name);
                    }
                }
                for (of, right) in stated.unknown {
                    leave(&of, right, false);
                }
            }
            let Some(entry) = entry else { continue };
            let own = format!("req.{unit}.");
            if keeps {
                let kept = had.unwrap_or(&entry);
                let more = kept.access.iter().filter(|row| !access.contains(row));
                let more: Vec<_> = more.cloned().collect();
                access.extend(more);
                asks.extend(kept.asks.iter().cloned());
                let more = before.asks.iter().filter(|name| name.starts_with(&own));
                operator.extend(more.cloned());
            }
            out.asks.retain(|name| !name.starts_with(&own));
            out.asks.extend(operator);
            let given = Given {
                access,
                asks,
                ..entry
            };
            out.units.insert(unit.clone(), given);
        }
        // Those of `base` count only while no files are held, as in `expected`: later they
        // could bring back one that went.
        if !self.held.is_empty() {
            out.asks.retain(|name| !is_common(name));
            if !all_known {
                common.extend(before.asks.iter().filter(|n| is_common(n)).cloned());
            }
            out.asks.extend(common);
        }
        Ok((out, left))
    }

    /// Take the versions of `request`, and give what a landing may give.
    pub fn give(&mut self, request: Request) -> Result<Vec<Left>> {
        self.hold(request)?;
        let (rights, left) = self.merged(self.rights.clone(), false)?;
        self.rights = rights;
        Ok(left)
    }

    /// What a person's apply gives: the contracts of this installer for each unit with no
    /// files here, and everything in the files for the others.
    pub fn apply(&mut self, contracts: &Layout) -> Result<Vec<Left>> {
        let (rights, left) = self.merged(Rights::of(contracts), true)?;
        self.rights = rights;
        Ok(left)
    }

    pub fn layout(&self) -> Layout {
        self.rights.layout()
    }

    /// What the hub has if nothing is amiss: what it was given for each unit with files
    /// here, and the contracts of this installer for the others. So a newer installer still
    /// says that it has yet to be applied, and a right left out does not.
    pub fn expected(&self, contracts: &Layout) -> Layout {
        let (mut out, now) = (Rights::of(contracts), &self.rights);
        for unit in self.held.keys() {
            let Some(given) = now.units.get(unit) else {
                continue;
            };
            out.units.insert(unit.clone(), given.clone());
            let own = format!("req.{unit}.");
            out.asks.retain(|name| !name.starts_with(&own));
            let given = now.asks.iter().filter(|name| name.starts_with(&own));
            out.asks.extend(given.cloned());
        }
        if !self.held.is_empty() {
            out.asks.retain(|name| !is_common(name));
            out.asks
                .extend(now.asks.iter().filter(|n| is_common(n)).cloned());
        }
        out.layout()
    }
}

/// A version is one commit, so its files never change. With another text for one, a right that
/// the version needs could go.
fn filled_in(unit: &str, version: &str, mut held: Files, given: Files) -> Result<Files> {
    for (path, text) in given {
        let same = held.get(&path).is_none_or(|old| *old == text);
        ensure!(
            same,
            "{path} of {unit}@{version} is held already with another text"
        );
        held.insert(path, text);
    }
    Ok(held)
}

fn unnamed(unit: &str, version: Option<&String>) -> Result<()> {
    ensure!(
        version.is_none(),
        "files of {unit}@{} are given, and in_use does not name it",
        version.map_or("", String::as_str)
    );
    Ok(())
}

/// The layout that the hub in `root` is held to, where `contracts` are this installer's.
pub fn in_force(managed: &Managed, root: &Path, admin: &str, contracts: &Layout) -> Result<Layout> {
    let record = Record::read(managed, root)?;
    let Some((_, record)) = record else {
        return Ok(contracts.clone());
    };
    record.check_issuer(admin)?;
    Ok(record.expected(contracts))
}

#[cfg(test)]
mod tests;
