//! Plays every other unit from the contract examples. It gives a unit the `ok` and `bad`
//! examples of what it consumes, holds the unit to reading only what its `unit.toml`
//! consumes, and checks all that the unit publishes against the schemas of what it
//! provides. [`Fixtures`] give the documents under keys and the replies that the
//! examples do not.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::clock::{parse_stamp, utc_stamp};
use crate::contract::built;
use crate::contract::schema::Schemas;
use crate::hub::memory::MemoryHub;
use crate::hub::{
    Hub, Message, Place, Seat, check_name, host_subject, is_host, key_token, matches, unit_of,
};
use crate::way::Reply;
use crate::{Clock, ScriptedClock, Time};

/// The identity the player sends as. The hub accepts an override from it alone.
pub const OPERATOR: &str = "operator";

/// The seat that the player gives a note to, unless the unit reads another.
pub const PLAYED_SEAT: &str = "played-to";

/// The host that the player runs a unit on, where the unit runs on each.
pub const PLAYED_HOST: &str = "played-host";

/// In a unit's `consumes`: it takes notes of any kind and reads their envelopes alone, by
/// inboxes that it may open as it runs, one for each seat it serves.
pub const ENVELOPE: &str = "envelope.v1";

/// In a unit's `consumes`: it reads `doc.<unit>.alive.<host>` of every unit.
pub const ALIVE: &str = "alive.v1";

/// The field that the player adds to an `ok` example: one a reader does not know.
pub const UNKNOWN: &str = "x-kit-unknown";

/// `units/<unit>/unit.toml` (`contracts/common/file.unit.v1`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct UnitToml {
    pub name: String,
    #[serde(default)]
    pub job: String,
    #[serde(default)]
    pub platforms: Vec<String>,
    #[serde(default)]
    pub provides: Vec<String>,
    #[serde(default)]
    pub consumes: Vec<String>,
    #[serde(default)]
    pub commands: Vec<String>,
}

impl UnitToml {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// One example: its file and its value.
#[derive(Debug, Clone)]
pub struct Example {
    pub file: PathBuf,
    pub value: Value,
}

impl Example {
    /// Reports identify examples by suffixes such as `ok/1.json`. Keep the
    /// native path for file access and preserve literal backslashes on Unix.
    pub(super) fn report_name(&self) -> String {
        let name = self.file.display().to_string();
        #[cfg(windows)]
        let name = name.replace('\\', "/");
        name
    }
}

/// Every contract under the `contracts/` directories given, or that this program was built
/// with, by id.
pub struct Contracts {
    roots: Vec<PathBuf>,
    ids: BTreeMap<String, PathBuf>,
    pub schemas: Schemas,
}

impl Contracts {
    /// Every `<id>.schema.json` under `roots`. An id is in one place only.
    pub fn open(roots: &[PathBuf]) -> Result<Self, String> {
        let mut found = Vec::new();
        for path in files_under(roots)? {
            let name = path.file_name().and_then(|n| n.to_str());
            if let Some(id) = name.and_then(|n| n.strip_suffix(".schema.json")) {
                found.push((id.to_owned(), path));
            }
        }
        Self::of(found, roots, Schemas::new(roots))
    }

    /// Those that this program was built with, from the program: no directory is read. They
    /// have no roots and no examples, and [`Self::schema`] gives a path in the tree.
    pub fn built() -> Result<Self, String> {
        let built = Self::of(built::schemas(), &[], Schemas::built())?;
        if built.ids.is_empty() {
            return Err("this program was built with no contracts".into());
        }
        Ok(built)
    }

    fn of(
        files: impl IntoIterator<Item = (String, PathBuf)>,
        roots: &[PathBuf],
        schemas: Schemas,
    ) -> Result<Self, String> {
        Ok(Self {
            roots: roots.to_vec(),
            ids: built::by_id(files)?,
            schemas,
        })
    }

    /// Each `hub.toml` under the roots, in order. [`Layout::built`] has the program's own.
    ///
    /// [`Layout::built`]: crate::testing::layout::Layout::built
    pub fn hub_tomls(&self) -> Result<Vec<PathBuf>, String> {
        let mut found = files_under(&self.roots)?;
        found.retain(|path| path.file_name().is_some_and(|n| n == "hub.toml"));
        found.sort();
        Ok(found)
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.ids.keys().map(String::as_str)
    }

    pub fn schema(&self, id: &str) -> Option<&Path> {
        self.ids.get(id).map(PathBuf::as_path)
    }

    /// `<id>.examples/ok` and `<id>.examples/bad`, each in the order of its file names.
    pub fn examples(&self, id: &str) -> Result<(Vec<Example>, Vec<Example>), String> {
        let schema = self.schema(id).ok_or_else(|| format!("no contract {id}"))?;
        if self.roots.is_empty() {
            return Err(format!("this program has no examples of {id}"));
        }
        let dir = schema.with_file_name(format!("{id}.examples"));
        let read = |kind: &str| -> Result<Vec<Example>, String> {
            let d = dir.join(kind);
            let Ok(entries) = std::fs::read_dir(&d) else {
                return Ok(Vec::new());
            };
            let mut files: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "json"))
                .collect();
            files.sort();
            files
                .into_iter()
                .map(|file| {
                    let text = std::fs::read_to_string(&file)
                        .map_err(|e| format!("{}: {e}", file.display()))?;
                    let value = serde_json::from_str(&text)
                        .map_err(|e| format!("{}: {e}", file.display()))?;
                    Ok(Example { file, value })
                })
                .collect()
        };
        Ok((read("ok")?, read("bad")?))
    }

    /// Check one value as an example of `id`, by `contracts/README.md`'s rule: one whose
    /// top level has exactly the keys `env` and `body` is a whole message, its `env` an
    /// `envelope.v1` of the contract's kind and major version and its `body` checked
    /// against the schema; any other is the value itself. A contract of a message has
    /// whole messages only.
    pub fn check(&mut self, id: &str, v: &Value) -> Vec<String> {
        let Some(schema) = self.schema(id).map(Path::to_owned) else {
            return vec![format!("no contract {id}")];
        };
        let message = message_of(id);
        let (env, body) = match (is_whole(v), &message) {
            (Some(whole), _) => whole,
            (None, Some(_)) => {
                return vec![format!(
                    "a message of {id} is {{\"env\": ..., \"body\": ...}}"
                )];
            }
            (None, None) => return self.schemas.validate(&schema, v),
        };
        let mut errors = match self.schema("envelope.v1").map(Path::to_owned) {
            Some(e) => self.schemas.validate(&e, env),
            None => vec!["no contract envelope.v1".to_owned()],
        };
        if let Some((kind, major)) = &message {
            let got = env.get("kind").and_then(Value::as_str).unwrap_or_default();
            if !kind.fits(got) {
                errors.push(format!("env.kind {got:?} is not {kind}"));
            }
            if env.get("v").and_then(Value::as_u64) != Some(u64::from(*major)) {
                errors.push(format!("env.v is not {major}, the major version of {id}"));
            }
        }
        errors.extend(
            self.schemas
                .validate(&schema, body)
                .into_iter()
                .map(|e| format!("body{e}")),
        );
        errors
    }

    /// Check a value against the schema of `id` itself: a document's value, or the body
    /// of a message that a unit keeps for itself.
    pub fn check_value(&mut self, id: &str, v: &Value) -> Vec<String> {
        match self.schema(id).map(Path::to_owned) {
            Some(schema) => self.schemas.validate(&schema, v),
            None => vec![format!("no contract {id}")],
        }
    }

    /// `value` with a field that a reader does not know ([`UNKNOWN`]), where it is an
    /// object and still passes the schema of `id`; else as it is.
    pub fn with_unknown(&mut self, id: &str, value: &Value) -> Value {
        let mut more = value.clone();
        if let Some(object) = more.as_object_mut() {
            object.insert(UNKNOWN.into(), json!(1));
            if self.check_value(id, &more).is_empty() {
                return more;
            }
        }
        value.clone()
    }

    /// The `doc.` contract under `contracts/`, of any unit, whose name `name` falls under.
    pub fn doc_contract(&self, name: &str) -> Option<String> {
        longest_stem(self.ids(), name).pop()
    }
}

/// Every file under `roots`. A link counts as what it leads to.
fn files_under(roots: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut found = Vec::new();
    let mut dirs = roots.to_vec();
    while let Some(dir) = dirs.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            // The directory says what an entry is. Only a link needs a look of its own.
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            if kind.is_dir() || (kind.is_symlink() && path.is_dir()) {
                dirs.push(path);
            } else {
                found.push(path);
            }
        }
    }
    Ok(found)
}

/// The kind that a contract's messages carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KindOf {
    /// `evt.feed.say.v1`: `evt.feed.say`.
    Exact(String),
    /// `reply.v1`: any `reply.<unit>.<name>`.
    Prefix(&'static str),
    /// `up.v1`: `evt.<unit>.up`, of any one unit.
    Common(&'static str, &'static str),
}

impl KindOf {
    pub fn fits(&self, kind: &str) -> bool {
        match self {
            Self::Exact(k) => kind == k,
            Self::Prefix(p) => kind.strip_prefix(p).is_some_and(|r| r.starts_with('.')),
            Self::Common(p, name) => kind
                .strip_prefix(p)
                .and_then(|r| r.strip_prefix('.'))
                .and_then(|r| r.strip_suffix(name))
                .and_then(|r| r.strip_suffix('.'))
                .is_some_and(|unit| !unit.is_empty() && !unit.contains('.')),
        }
    }
}

impl std::fmt::Display for KindOf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exact(k) => f.write_str(k),
            Self::Prefix(p) => write!(f, "{p}.<unit>.<name>"),
            Self::Common(p, name) => write!(f, "{p}.<unit>.{name}"),
        }
    }
}

/// A contract id's stem and major version: `evt.feed.say.v1` is `evt.feed.say` and 1.
pub fn split_version(id: &str) -> Option<(&str, u32)> {
    let (stem, v) = id.rsplit_once(".v")?;
    Some((stem, v.parse().ok()?))
}

/// The kind and major version of the messages of `id`, where its examples are messages.
pub fn message_of(id: &str) -> Option<(KindOf, u32)> {
    let (stem, v) = split_version(id)?;
    let kind = match stem {
        "reply" => KindOf::Prefix("reply"),
        "override" => KindOf::Common("req", "override"),
        "override-record" => KindOf::Common("evt", "override"),
        "up" => KindOf::Common("evt", "up"),
        // A unit's ways out: the body of its own `req.<unit>.override`.
        s if s.starts_with("override.") => {
            KindOf::Exact(format!("req.{}.override", s.strip_prefix("override.")?))
        }
        s if ["evt.", "req.", "note."].iter().any(|p| s.starts_with(p)) => {
            KindOf::Exact(s.to_owned())
        }
        _ => return None,
    };
    Some((kind, v))
}

/// A whole message: an object of exactly the two keys `env` and `body`.
pub(crate) fn is_whole(v: &Value) -> Option<(&Value, &Value)> {
    let o = v.as_object().filter(|o| o.len() == 2)?;
    Some((o.get("env")?, o.get("body")?))
}

/// Whether the contract `id` is of a document that a unit may read.
fn is_document(id: &str) -> bool {
    id == ALIVE || id.starts_with("doc.")
}

/// `<unit>.<host>` of an `alive.v1`, the host as a key token.
fn alive_key(value: &Value) -> String {
    let text = |field: &str| value[field].as_str().unwrap_or_default();
    let host = key_token(text("host")).unwrap_or_default();
    format!("{}.{host}", text("unit"))
}

/// Of the `doc.` ids, each major of the longest stem that `name` is or falls under, in
/// their order: `doc.rules.v2` names every key of the unit, `doc.tester.run.v1` those of
/// a run.
fn longest_stem<'a>(ids: impl Iterator<Item = &'a str>, name: &str) -> Vec<String> {
    let under: Vec<(&str, &str)> = ids
        .filter(|id| id.starts_with("doc."))
        .filter_map(|id| Some((id, split_version(id)?.0)))
        .filter(|(_, stem)| name == *stem || name.starts_with(&format!("{stem}.")))
        .collect();
    let longest = under.iter().map(|(_, stem)| stem.len()).max();
    under
        .into_iter()
        .filter(|(_, stem)| Some(stem.len()) == longest)
        .map(|(id, _)| id.to_owned())
        .collect()
}

/// The contract of a message that `unit` published, by its kind and version. The kit's
/// own are the common shapes.
pub fn contract_of(unit: &str, kind: &str, v: u32) -> String {
    match kind.strip_prefix(&format!("evt.{unit}.")) {
        Some("up") => format!("up.v{v}"),
        Some("override") => format!("override-record.v{v}"),
        _ => format!("{kind}.v{v}"),
    }
}

/// The contract of a document that `unit` wrote, from those it provides. The kit's
/// own: `aside.v1`, and `override-record.v1` and `override-part.v1` for the record of an
/// override and a part of it. Of several majors it is the last in the list;
/// [`doc_contracts_of`] has them all.
pub fn doc_contract_of(unit: &UnitToml, name: &str) -> Option<String> {
    doc_contracts_of(unit, name).pop()
}

/// The contracts of a document that `unit` wrote, as [`doc_contract_of`]: each major that
/// the unit provides of the longest stem that `name` is or falls under, in the order of its
/// list. The document is to fit one of them; a contract of a shorter stem is none of them.
pub fn doc_contracts_of(unit: &UnitToml, name: &str) -> Vec<String> {
    let own = format!("doc.{}.", unit.name);
    let Some(key) = name.strip_prefix(&own) else {
        return Vec::new();
    };
    match key.split('.').next() {
        Some("aside") => return vec!["aside.v1".into()],
        Some("override") => return vec!["override-record.v1".into()],
        Some("override-part") => return vec!["override-part.v1".into()],
        _ => {}
    }
    longest_stem(unit.provides.iter().map(String::as_str), name)
}

/// What the player gives the dependencies of a unit where its examples do not say: the
/// documents under the keys that the unit reads, and the replies to what it asks.
#[derive(Debug, Clone, Default)]
pub struct Fixtures {
    docs: Vec<DocFixture>,
    keys: BTreeMap<String, Keying>,
    replies: BTreeMap<String, Reply>,
}

/// The key that each example of a document contract is written under. A contract's
/// examples are values: their file names are labels, and the key is not in them
/// (`contracts/README.md`, "A contract's id").
#[derive(Debug, Clone)]
pub enum Keying {
    /// The example's file name: for a contract whose key is free.
    Files,
    /// One key for every example: `""` for a contract that is one document under its own
    /// name (`doc.deploy.set`), or its fixed key (`rules` for `doc.rules.rules`).
    Fixed(String),
    /// The key that the example's value gives: `<repo>.<n>` or a seat.
    Of(fn(&Value) -> String),
}

#[derive(Debug, Clone)]
struct DocFixture {
    id: String,
    key: String,
    value: Value,
    good: bool,
}

impl Fixtures {
    pub fn new() -> Self {
        Self::default()
    }

    /// A good document of the contract `id` (`doc.keeper.shelf.v1`) at `key`, so that it is
    /// `doc.keeper.shelf.<key>`; an empty key is a contract that is one document under
    /// its own name, `doc.keeper.limits`. It is read beside the contract's `ok` examples,
    /// and takes the place of the good example that has its name. A service is given the
    /// good fixtures of a contract in place of its examples, the later of two of one key.
    pub fn doc(mut self, id: &str, key: &str, value: Value) -> Self {
        self.docs.push(DocFixture {
            id: id.into(),
            key: key.into(),
            value,
            good: true,
        });
        self
    }

    /// A bad document of `id` at `key`, which the unit's reader must refuse, beside the
    /// contract's `bad` examples; it takes the place of the bad example that has its name,
    /// and of no good one. A good and a bad one may have the same key: each is read
    /// alone.
    pub fn bad_doc(mut self, id: &str, key: &str, value: Value) -> Self {
        self.docs.push(DocFixture {
            id: id.into(),
            key: key.into(),
            value,
            good: false,
        });
        self
    }

    /// Write each example of the document contract `id` under `key`: `""` for a contract
    /// that is one document under its own name, or a fixed key. The examples of one name
    /// are written one at a time, and the service has the first of them.
    pub fn key(mut self, id: &str, key: &str) -> Self {
        self.keys.insert(id.into(), Keying::Fixed(key.into()));
        self
    }

    /// Write each example of the document contract `id` under the key that `key` gives
    /// from its value, for a key such as `<repo>.<n>` that the value holds.
    pub fn key_of(mut self, id: &str, key: fn(&Value) -> String) -> Self {
        self.keys.insert(id.into(), Keying::Of(key));
        self
    }

    /// The reply to each request of the contract `id` (`req.keeper.count.v1`) that the
    /// unit sends, in place of `accepted`: `Reply::value(..)` for a request that is done,
    /// with the value asked for, or `Reply::refused(..)`.
    pub fn reply(mut self, id: &str, reply: Reply) -> Self {
        self.replies.insert(id.into(), reply);
        self
    }
}

/// One document that the player writes for a unit to read: where it is from, what it is
/// called, and whether the unit's reader accepts it.
#[derive(Debug, Clone)]
pub struct DocCase {
    pub from: String,
    /// The contract's id.
    pub id: String,
    /// Given by a fixture, not an example.
    pub fixture: bool,
    pub name: String,
    pub value: Value,
    pub good: bool,
}

/// What a `unit.toml`'s `consumes` lets the unit read, as the memory hub reads a filter:
/// an event by its subject, a document by its contract's name and `.>`, and any note, where
/// it names a note or [`ENVELOPE`].
pub fn reads_of(unit: &UnitToml) -> Vec<String> {
    let mut reads = Vec::new();
    for id in &unit.consumes {
        let Some((stem, _)) = split_version(id) else {
            continue;
        };
        // A stem of a unit and a name, `doc.deploy.set`, may be one document that is its
        // own name; a stem of the unit alone, `doc.rules`, names only its keys.
        let own = stem.starts_with("doc.") && unit_of(stem).is_some();
        reads.extend(own.then(|| stem.to_owned()));
        reads.extend(match stem {
            "up" => Some("evt.*.up".to_owned()),
            _ if id == ALIVE => Some("doc.*.alive.>".to_owned()),
            // Per-tick work records belong to the unit that ran the job.
            _ if id == "work-pass.v1" => Some("doc.*.pass.>".to_owned()),
            // Open-item wait records belong to the unit that holds the next step.
            _ if id == "wait.v1" => Some("doc.*.wait.>".to_owned()),
            "override-record" => Some("evt.*.override".to_owned()),
            // The envelope alone: notes, whose bodies it leaves to another.
            _ if id == ENVELOPE => Some("note.>".to_owned()),
            s if s.starts_with("evt.") => Some(s.to_owned()),
            s if s.starts_with("doc.") => Some(format!("{s}.>")),
            s if s.starts_with("note.") => Some("note.>".to_owned()),
            _ => None,
        });
    }
    reads.sort();
    reads.dedup();
    reads
}

/// One example as it was given: its id where it has one, its place, and the subject that
/// its reply returns on.
#[derive(Debug, Clone, PartialEq)]
pub struct Given {
    pub id: Option<String>,
    pub place: Place,
    pub reply: Option<String>,
}

/// The player's answers to what the unit asks of others; they end when it is dropped.
pub struct Answering(
    Vec<tokio::task::JoinHandle<()>>,
    Arc<tokio::sync::watch::Sender<Vec<String>>>,
);

impl Answering {
    /// Each request that the player could not take or answer.
    pub fn findings(&self) -> Vec<String> {
        self.1.borrow().clone()
    }

    /// Once the player could not take or answer one: a wait on the unit ends on it, as
    /// the unit's own wait on that answer would not.
    pub async fn failed(&self) {
        let mut rx = self.1.subscribe();
        if rx.wait_for(|f| !f.is_empty()).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for Answering {
    fn drop(&mut self) {
        for t in &self.0 {
            t.abort();
        }
    }
}

/// The reply that a request is given: its contract's fixture, else `accepted`.
fn reply_to(replies: &BTreeMap<String, Reply>, request: &Message) -> Reply {
    let id = format!("{}.v{}", request.env.kind, request.env.v);
    replies.get(&id).cloned().unwrap_or_else(Reply::accepted)
}

/// The seat that `seat` names: a control seat by its name alone, or any by its key.
fn seat_of(seat: &str) -> Result<Seat, String> {
    match seat.contains('.') {
        true => Seat::from_key(seat),
        false => {
            let name = seat.to_owned();
            let seat = Seat::Control { name };
            seat.check().map(|()| seat)
        }
    }
}

/// Send the note of `env` to `seat`, whatever it was to: a control seat by its name, any
/// other by its parts, as `envelope.v1` has them.
fn address(seat: &str, env: &mut serde_json::Map<String, Value>) -> Result<(), String> {
    env.remove("to");
    env.remove("to_parts");
    match seat_of(seat)? {
        Seat::Control { name } => env.insert("to".into(), name.into()),
        parts => env.insert("to_parts".into(), json!(parts)),
    };
    Ok(())
}

/// The seat of a filter that names one exactly, `note.control.desk`: no wildcard, and a seat
/// that [`Seat`] accepts.
fn exact_seat(filter: &str) -> Option<&str> {
    let seat = filter.strip_prefix("note.")?;
    let exact = !seat.split('.').any(|t| t == "*" || t == ">");
    (exact && seat_of(seat).is_ok()).then_some(seat)
}

/// A seat, as [`Player::seat`] names one, whose notes `filters` read. In this order: the
/// `served` seat that a fixture named, where they read it; a seat that a filter names
/// exactly, whatever the order of the filters (a wildcard beside it reads the notes of
/// seats that the unit does not serve, for which the player makes one up); `own`, where
/// they read it; else one of any kind with the parts that a filter fixes. `None`: they
/// read the notes of no seat.
pub(super) fn seat_read(filters: &[String], own: &str, served: Option<&str>) -> Option<String> {
    let reads = |seat: &str| filters.iter().any(|f| matches(f, &format!("note.{seat}")));
    if let Some(seat) = served.filter(|s| reads(s)) {
        return Some(seat.to_owned());
    }
    if let Some(seat) = filters.iter().find_map(|f| exact_seat(f)) {
        return Some(seat.to_owned());
    }
    if reads(own) {
        return Some(own.to_owned());
    }
    let models = [
        PLAYED_SEAT,
        "control.played-to",
        "topic.played-to.played.1",
        "worker.impl.played.1",
    ];
    let fill = |filter: &str, model: &str| {
        let (mut seat, mut model) = (Vec::new(), model.split('.'));
        for t in filter.split('.') {
            match (t, model.next()?) {
                (">", m) => {
                    seat.push(m);
                    seat.extend(model.by_ref());
                }
                ("*", m) => seat.push(m),
                (t, _) => seat.push(t),
            }
        }
        let seat = model.next().is_none().then(|| seat.join("."))?;
        seat_of(&seat).is_ok().then_some(seat)
    };
    let mut notes = filters.iter().filter_map(|f| f.strip_prefix("note."));
    notes.find_map(|f| models.iter().find_map(|model| fill(f, model)))
}

/// The hub in memory with the contracts at hand.
pub struct Player {
    pub hub: MemoryHub,
    pub clock: ScriptedClock,
    pub contracts: Contracts,
    /// The seat a note is given to: a control seat's name, or a seat's key.
    pub seat: String,
    /// The documents and the replies that the unit's dependencies are given.
    pub fixtures: Fixtures,
    given: u64,
    /// The key of the seat that a fixture named in `seat`.
    served: Option<String>,
}

impl Player {
    pub fn new(contracts: &[PathBuf]) -> Result<Self, String> {
        let (hub, clock) = MemoryHub::scripted();
        let contracts = Contracts::open(contracts)?;
        // The rights of every `hub.toml` under the contracts: the common rows, such as
        // who sends `req.<unit>.override`, and each unit's.
        for file in contracts.hub_tomls()? {
            let text =
                std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
            let rights: Value =
                toml::from_str(&text).map_err(|e| format!("{}: {e}", file.display()))?;
            hub.rights(&rights);
        }
        Ok(Self {
            hub,
            clock,
            contracts,
            seat: PLAYED_SEAT.into(),
            fixtures: Fixtures::default(),
            given: 0,
            served: None,
        })
    }

    /// Take what a fixture put in `seat` for the seat that the unit serves: its notes are
    /// given to the inbox that reads them by a wildcard too, and the unit's own ending of
    /// one is a finding there.
    pub fn serves_the_seat_named(&mut self) {
        self.served = if self.seat == PLAYED_SEAT {
            None
        } else {
            seat_of(&self.seat).and_then(|seat| seat.key()).ok()
        };
    }

    /// The canonical key of the seat that a fixture named, which the unit serves.
    pub fn served(&self) -> Option<&str> {
        self.served.as_deref()
    }

    /// The identity that `unit` connects as, as its `hub.toml` declares it: on a host of
    /// its own where it runs on each, [`PLAYED_HOST`].
    pub fn identity(&self, unit: &str) -> String {
        self.hub.identity_of(unit, PLAYED_HOST)
    }

    pub fn connect(&self, identity: &str) -> Arc<dyn Hub> {
        let client = self.hub.connect(identity);
        if client.host() == Some(PLAYED_HOST) {
            Arc::new(client.playing())
        } else {
            Arc::new(client)
        }
    }

    fn inject(&self, subject: &str, v: &Value) -> Result<Place, String> {
        let bytes = serde_json::to_vec(v).map_err(|e| e.to_string())?;
        if subject.starts_with("req.")
            && let Some(host) = v["env"]["host"].as_str().filter(|h| is_host(h))
        {
            return Ok(self.hub.inject(&host_subject(subject, host, false), bytes));
        }
        Ok(self.hub.inject(subject, bytes))
    }

    fn until(&self) -> Time {
        self.clock.now() + chrono::Duration::hours(1)
    }

    /// Give one example message to whoever reads its subject. It gets a fresh id; a
    /// request gets an `until` ahead of the clock and a reply to the player. With
    /// `unknown`, the envelope and the body gain a field the reader does not know.
    /// Returns the id and the place.
    pub fn give(&mut self, example: &Value, unknown: bool) -> Result<(String, Place), String> {
        self.given += 1;
        let mut v = example.clone();
        let id = format!("played-{}", self.given);
        let env = v
            .get_mut("env")
            .and_then(Value::as_object_mut)
            .ok_or("an example message has an env")?;
        let kind = env
            .get("kind")
            .and_then(Value::as_str)
            .ok_or("an example's env has a kind")?
            .to_owned();
        env.insert("id".into(), id.clone().into());
        let subject = match kind.split('.').next() {
            Some("note") => {
                address(&self.seat, env)?;
                format!("note.{}", self.seat)
            }
            Some("req") => {
                env.insert("until".into(), utc_stamp(self.until()).into());
                env.insert("reply".into(), format!("_INBOX.{OPERATOR}.{id}").into());
                kind.clone()
            }
            Some("evt") => kind.clone(),
            _ => return Err(format!("{kind} is not given on the hub")),
        };
        if unknown {
            env.insert(UNKNOWN.into(), json!({ "later": true }));
            if let Some(body) = v.get_mut("body").and_then(Value::as_object_mut) {
                body.insert(UNKNOWN.into(), json!(1));
            }
        }
        Ok((id, self.inject(&subject, &v)?))
    }

    /// The subject that a message of the contract `id` is given on: a unit's ways out,
    /// `override.<unit>.v<N>`, on `req.<unit>.override`.
    fn subject_of(&self, id: &str) -> Result<String, String> {
        let kind = split_version(id).map_or(id, |(stem, _)| stem);
        match kind.split('.').collect::<Vec<_>>()[..] {
            ["note", ..] => Ok(format!("note.{}", self.seat)),
            ["req" | "evt", ..] => Ok(kind.to_owned()),
            ["override", unit] => Ok(format!("req.{unit}.override")),
            _ => Err(format!("{id} is not given on the hub")),
        }
    }

    /// Give the bytes of an example as they are, on the subject of the contract `id`: a
    /// `bad` example with no envelope to stamp. Returns the place.
    pub fn give_raw(&mut self, id: &str, example: &Value) -> Result<Place, String> {
        let subject = self.subject_of(id)?;
        self.inject(&subject, example)
    }

    /// Give one example of the contract `id` on that contract's subject, whatever its
    /// kind says. An `ok` one gets a fresh id, also as its `about.ask` where that was its own
    /// id; a request, an `until` ahead of the clock
    /// and a reply to the player; a note, the seat; and the envelope gains a field that
    /// the reader does not know, as does the body where its schema allows it. A `bad`
    /// one keeps all it has, so the field under test stays as it is: it gains only a
    /// reply where it has none, and, a request, a fresh id and an `until` ahead of the
    /// clock where they are not what it breaks; with no envelope it goes as its bytes.
    pub fn give_example(&mut self, id: &str, example: &Value, good: bool) -> Result<Given, String> {
        let subject = self.subject_of(id)?;
        self.given += 1;
        let fresh = format!("played-{}", self.given);
        let mut v = example.clone();
        let Some(env) = v.get_mut("env").and_then(Value::as_object_mut) else {
            if good {
                return Err("an example message has an env".into());
            }
            let place = self.give_raw(id, example)?;
            return Ok(Given {
                id: None,
                place,
                reply: None,
            });
        };
        let request = subject.starts_with("req.");
        if good {
            let id = env.insert("id".into(), fresh.clone().into());
            // An event that opens an ask names itself there: no other reference is one to it.
            if let Some(ask) = env.get_mut("about").and_then(|about| about.get_mut("ask"))
                && Some(&*ask) == id.as_ref()
            {
                *ask = fresh.clone().into();
            }
            env.insert(UNKNOWN.into(), json!({ "later": true }));
            if subject.starts_with("note.") {
                address(&self.seat, env)?;
            }
            if request {
                env.insert("until".into(), utc_stamp(self.until()).into());
            }
        }
        if request && (good || !env.contains_key("reply")) {
            env.insert("reply".into(), format!("_INBOX.{OPERATOR}.{fresh}").into());
        }
        // A bad request's id, where it is not what the example breaks, is fresh: examples
        // that share an id are each their own request, not one the kit has claimed.
        if !good && request {
            let mut renamed = v.clone();
            renamed["env"]["id"] = fresh.clone().into();
            if !self.contracts.check(id, &renamed).is_empty() {
                v = renamed;
            }
        }
        // A bad request's `until`, where it is not what the example breaks, is ahead of
        // the clock, so that the unit reads what it breaks and does not refuse it as late:
        // the kit reads one at or past its `until` as late.
        let stamp = v["env"]
            .get("until")
            .and_then(Value::as_str)
            .and_then(parse_stamp);
        if !good && request && stamp.is_some_and(|t| t <= self.clock.now()) {
            let mut ahead = v.clone();
            ahead["env"]["until"] = utc_stamp(self.until()).into();
            if !self.contracts.check(id, &ahead).is_empty() {
                v = ahead;
            }
        }
        let env = v["env"].as_object().expect("an env");
        let given_id = env.get("id").and_then(Value::as_str).map(str::to_owned);
        let reply = env.get("reply").and_then(Value::as_str).map(str::to_owned);
        if good && let Some(body) = v.get("body").filter(|b| b.is_object()) {
            let mut more = body.clone();
            more[UNKNOWN] = json!(1);
            if self.contracts.check_value(id, &more).is_empty() {
                v["body"] = more;
            }
        }
        let place = self.inject(&subject, &v)?;
        Ok(Given {
            id: given_id,
            place,
            reply,
        })
    }

    /// Hold the unit to read what its `consumes` names, what the `access` rows of its
    /// `hub.toml` add, and what is its own (the hub's [`MemoryHub::reads`]); each read beyond that is refused and found.
    pub fn limit_reads(&self, unit: &UnitToml) {
        self.hub.reads(&unit.name, &reads_of(unit));
    }

    /// Each read of the unit that neither its `consumes` nor a row names.
    pub fn refused_reads(&self, unit: &UnitToml) -> Vec<String> {
        self.hub
            .refused_reads()
            .into_iter()
            .filter(|(who, _)| self.hub.unit_of(who).as_deref() == Some(&unit.name))
            .map(|(_, name)| {
                format!(
                    "{} reads {name}, which unit.toml does not consume",
                    unit.name
                )
            })
            .collect()
    }

    /// What the fixtures name must be what the unit consumes, and what a document or a
    /// reply is: a good document passes its contract, a bad one does not, and a reply is
    /// a `reply.v1`. The findings.
    pub fn check_fixtures(&mut self, unit: &UnitToml) -> Vec<String> {
        let mut findings = Vec::new();
        let fixtures = self.fixtures.clone();
        let consumed = |id: &String| unit.consumes.contains(id);
        for d in &fixtures.docs {
            let at = format!("fixture {} at {}", d.id, d.key);
            if !consumed(&d.id) || !is_document(&d.id) {
                findings.push(format!(
                    "{at}: unit.toml does not consume a document {}",
                    d.id
                ));
                continue;
            }
            let errors = self.contracts.check_value(&d.id, &d.value);
            match (d.good, errors.is_empty()) {
                (true, false) => findings.push(format!("{at}: {}", errors.join("; "))),
                (false, true) => findings.push(format!("{at}: a bad document passes")),
                _ => {}
            }
        }
        for id in fixtures.keys.keys() {
            if !consumed(id) || !is_document(id) {
                findings.push(format!(
                    "fixture key of {id}: unit.toml does not consume a document {id}"
                ));
            }
        }
        for (id, reply) in &fixtures.replies {
            let at = format!("fixture reply to {id}");
            if !consumed(id) || !id.starts_with("req.") {
                findings.push(format!("{at}: unit.toml does not consume a request {id}"));
                continue;
            }
            for e in self.contracts.check_value("reply.v1", &reply.body("x")) {
                findings.push(format!("{at}: reply.v1: {e}"));
            }
        }
        findings
    }

    /// Each document that the unit reads (`doc.` in its `consumes`) as the player writes
    /// it, each under a key. A contract's good documents are its `ok` examples and its
    /// fixtures', and its bad ones its `bad` examples and its fixtures'. An example is
    /// under the key that [`Fixtures::key`] or [`Fixtures::key_of`] gives, or its file
    /// name (`bad-` and the file name, for a bad one); a fixture has the key it was given,
    /// and takes the place of the example of its name that is good as it is, or bad as it
    /// is. An empty key is the document that is the contract's own name
    /// (`doc.deploy.set`). A good one has a field that a reader does not know where the
    /// contract allows it. The findings are the examples that cannot be read, and the
    /// names that are not a document's.
    pub fn doc_cases(&mut self, unit: &UnitToml) -> (Vec<DocCase>, Vec<String>) {
        let (mut cases, mut findings) = (Vec::new(), Vec::new());
        for id in unit.consumes.iter().filter(|id| is_document(id)) {
            let Some((stem, _)) = split_version(id) else {
                continue;
            };
            let (ok, bad) = match self.contracts.examples(id) {
                Ok(examples) => examples,
                Err(e) => {
                    findings.push(e);
                    continue;
                }
            };
            let named = |key: &str| match key.split_once('.') {
                Some((unit, host)) if id == ALIVE => format!("doc.{unit}.alive.{host}"),
                _ if key.is_empty() => stem.to_owned(),
                _ => format!("{stem}.{key}"),
            };
            let keying = self.fixtures.keys.get(id).cloned().unwrap_or(Keying::Files);
            let fixtures: Vec<&DocFixture> =
                self.fixtures.docs.iter().filter(|d| d.id == *id).collect();
            let taken = |good: bool, name: &str| {
                fixtures
                    .iter()
                    .any(|d| d.good == good && named(&d.key) == name)
            };
            for (examples, good, prefix) in [(&ok, true, ""), (&bad, false, "bad-")] {
                for ex in examples {
                    let key = match &keying {
                        // Its value says whose it is; a bad one may not.
                        Keying::Files if id == ALIVE && good => alive_key(&ex.value),
                        Keying::Files => {
                            let file = ex.file.file_stem().and_then(|s| s.to_str());
                            let key = file
                                .unwrap_or("example")
                                .replace(|c: char| !(c.is_ascii_alphanumeric() || c == '_'), "-");
                            let of = if id == ALIVE { "played." } else { "" };
                            format!("{of}{prefix}{key}")
                        }
                        Keying::Fixed(key) => key.clone(),
                        Keying::Of(key) => key(&ex.value),
                    };
                    let name = named(&key);
                    let from = ex.report_name();
                    if let Err(e) = check_name("doc", &name) {
                        findings.push(format!("{from}: {name} is not a document name: {e}"));
                        continue;
                    }
                    if taken(good, &name) {
                        continue;
                    }
                    let value = match good {
                        true => self.contracts.with_unknown(id, &ex.value),
                        false => ex.value.clone(),
                    };
                    cases.push(DocCase {
                        from,
                        id: id.clone(),
                        fixture: false,
                        name,
                        value,
                        good,
                    });
                }
            }
            for d in fixtures {
                let from = format!("fixture {} at {}", d.id, d.key);
                let name = named(&d.key);
                if let Err(e) = check_name("doc", &name) {
                    findings.push(format!("{from}: {name} is not a document name: {e}"));
                    continue;
                }
                let value = match d.good {
                    true => self.contracts.with_unknown(id, &d.value),
                    false => d.value.clone(),
                };
                cases.push(DocCase {
                    from,
                    id: id.clone(),
                    fixture: true,
                    name,
                    value,
                    good: d.good,
                });
            }
        }
        (cases, findings)
    }

    /// The owner of a document writes it: the way a unit's dependency would.
    async fn write_doc(&self, case: &DocCase) -> Result<(), String> {
        let owner = unit_of(&case.name).unwrap_or_default();
        let hub = self.hub.connect(&self.identity(owner));
        match hub.doc_create(&case.name, case.value.clone()).await {
            Ok(_) => Ok(()),
            Err(e) => Err(format!("{}: {e}", case.from)),
        }
    }

    /// Before the unit starts: the good documents that it reads, written by its owner, one
    /// value for each name. A contract that has good fixtures is given those and not its
    /// examples; of two fixtures of one name the later is written, and of two examples the
    /// first. The findings.
    pub async fn supply_docs(&mut self, unit: &UnitToml) -> Vec<String> {
        let (cases, mut findings) = self.doc_cases(unit);
        let goods = cases.iter().filter(|c| c.good);
        let fixtured: BTreeSet<&str> = goods
            .clone()
            .filter(|c| c.fixture)
            .map(|c| c.id.as_str())
            .collect();
        let mut chosen: Vec<&DocCase> = Vec::new();
        for case in goods.filter(|c| c.fixture || !fixtured.contains(c.id.as_str())) {
            match chosen.iter().position(|c| c.name == case.name) {
                Some(at) if case.fixture => chosen[at] = case,
                Some(_) => {}
                None => chosen.push(case),
            }
        }
        for case in chosen {
            if let Err(e) = self.write_doc(case).await {
                findings.push(e);
            }
        }
        findings
    }

    /// Before one read of the unit's reader: the case's document, written by its owner as
    /// the only document of the hub, so that cases that share a name or a prefix do not
    /// meet.
    pub async fn give_doc(&self, case: &DocCase) -> Result<(), String> {
        self.hub.drop_docs();
        self.write_doc(case).await
    }

    /// While the unit runs: answer each request that it sends to another unit
    /// (`req.<other>.<name>` in its `consumes`) in that unit's name, with its
    /// [`Fixtures`]' reply or else `accepted`, so that no wait on it hangs. A request that
    /// the player cannot read is a finding, as is one that it cannot answer; one to a
    /// unit that `consumes` names no request of has no taker, and fails as it is sent
    /// ([`MemoryHub::answered_by`]). Dropping the handle ends it.
    pub async fn answer_requests(&self, unit: &UnitToml) -> Answering {
        let mut tasks = Vec::new();
        let findings = Arc::new(tokio::sync::watch::Sender::new(Vec::new()));
        let others: std::collections::BTreeSet<String> = unit
            .consumes
            .iter()
            .filter(|id| id.starts_with("req."))
            .filter_map(|id| id.split('.').nth(1).map(str::to_owned))
            .filter(|other| *other != unit.name)
            .collect();
        let answerers: Vec<String> = others.iter().cloned().chain([unit.name.clone()]).collect();
        self.hub.answered_by(&answerers);
        let replies = Arc::new(self.fixtures.replies.clone());
        for other in others {
            let replies = Arc::clone(&replies);
            let hub = self.connect(&self.identity(&other));
            let mut taken = match hub.requests(&other).await {
                Ok(taken) => taken,
                Err(e) => {
                    findings.send_modify(|f| f.push(format!("{other}'s requests: {e}")));
                    continue;
                }
            };
            let found = Arc::clone(&findings);
            tasks.push(tokio::spawn(async move {
                use futures::StreamExt as _;
                while let Some(Ok(d)) = taken.next().await {
                    let failed = match &d.message {
                        Err(bad) => Some(format!(
                            "{} at {}: the kit cannot read it, so no answer: {}",
                            bad.subject, bad.place, bad.reason
                        )),
                        Ok(m) if m.env.reply.is_some() => {
                            let instance = d.instance.as_ref().unwrap_or(&hub);
                            let answered =
                                instance.answer(m, reply_to(&replies, m).body(&m.env.id));
                            let failed = answered.await.err();
                            failed.map(|e| format!("{} {}: no answer: {e}", m.env.kind, m.env.id))
                        }
                        Ok(_) => None,
                    };
                    if let Some(why) = failed {
                        found.send_modify(|f| f.push(why));
                    }
                    drop(d.ack().await);
                }
            }));
        }
        Answering(tasks, findings)
    }

    /// Ask `unit` a request in the operator's name: `req.<unit>.<name>` with `body`, from
    /// the operator's identity.
    pub fn ask(&mut self, unit: &str, name: &str, body: Value) -> Result<String, String> {
        self.ask_at(unit, name, body).map(|(id, _)| id)
    }

    pub(super) fn ask_at(
        &mut self,
        unit: &str,
        name: &str,
        body: Value,
    ) -> Result<(String, Place), String> {
        let example = json!({
            "env": {
                "id": "", "kind": format!("req.{unit}.{name}"), "v": 1,
                "time": utc_stamp(self.clock.now()), "sender": self.identity(OPERATOR),
            },
            "body": body,
        });
        self.give(&example, false)
    }

    /// The last reply to the request `id`, if one was sent.
    pub fn reply_last(&self, id: &str) -> Option<Message> {
        self.hub
            .replies()
            .into_iter()
            .rev()
            .find(|(_, m)| m.body.get("id").and_then(Value::as_str) == Some(id))
            .map(|(_, m)| m)
    }

    /// The reply to the request `id`, if one was sent.
    pub fn reply(&self, id: &str) -> Option<Message> {
        self.hub
            .replies()
            .into_iter()
            .find(|(_, m)| m.body.get("id").and_then(Value::as_str) == Some(id))
            .map(|(_, m)| m)
    }

    /// Check all that `unit` published, sent, answered and wrote against the contracts.
    /// Each finding names what and why.
    pub fn check_published(&mut self, unit: &UnitToml) -> Vec<String> {
        let mut findings = self.refused_reads(unit);
        for (who, subject) in self.hub.unrouted() {
            if self.hub.unit_of(&who).as_deref() == Some(&unit.name) {
                findings.push(format!(
                    "{} asks {subject}, but unit.toml consumes no request of that unit",
                    unit.name
                ));
            }
        }
        let named = |id: &String| unit.provides.contains(id) || unit.consumes.contains(id);
        let stored = self.hub.stored();
        let hub = self.hub.clone();
        let mine = |identity: &str| hub.unit_of(identity).as_deref() == Some(&unit.name);
        let requests: BTreeMap<String, String> = stored
            .iter()
            .filter(|s| s.place.stream == crate::hub::memory::REQUESTS)
            .filter_map(|s| s.decode().ok())
            .map(|m| (m.env.id, m.env.kind))
            .collect();
        for s in &stored {
            let m = match s.decode() {
                Ok(m) => m,
                Err(bad) if s.by.as_deref().is_some_and(mine) => {
                    findings.push(format!(
                        "{} published on {} what the kit cannot read: {}",
                        unit.name, s.subject, bad.reason
                    ));
                    continue;
                }
                Err(_) => continue,
            };
            // What the player gave, even under the unit's own sender, is input:
            // a unit can consume a kind it provides.
            if !mine(&m.env.sender) || s.by.is_none() {
                continue;
            }
            let id = contract_of(&unit.name, &m.env.kind, m.env.v);
            let common = id.starts_with("up.") || id.starts_with("override-record.");
            let listed = match m.env.kind.split('.').next() {
                Some("req") => named(&id),
                _ => unit.provides.contains(&id),
            };
            if !common && !listed {
                findings.push(format!(
                    "{} publishes {id}, which unit.toml does not name",
                    unit.name
                ));
            }
            self.check_into(&id, &m, &mut findings);
        }
        for (_, m) in self.hub.replies() {
            if !mine(&m.env.sender) {
                continue;
            }
            self.check_into("reply.v1", &m, &mut findings);
            let asked = m
                .body
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| requests.get(id));
            let value = m.body.get("value");
            let health = format!("req.{}.health", unit.name);
            let shape = (asked == Some(&health)).then_some("health.v1");
            if let (Some(shape), Some(value)) = (shape, value) {
                for e in self.contracts.check(shape, value) {
                    findings.push(format!(
                        "{}'s reply to {}: {shape}: {e}",
                        unit.name, m.body["id"]
                    ));
                }
            }
        }
        for w in self.hub.writes() {
            if !mine(&w.writer) {
                continue;
            }
            let key = w.name.strip_prefix(&format!("doc.{}.", unit.name));
            let own = key.is_some();
            // The kit's own private documents, which no contract names.
            if key.is_some_and(|k| {
                [
                    "override-claim.",
                    "override-plan.",
                    "stuck.",
                    "request-host.",
                ]
                .iter()
                .any(|p| k.starts_with(p))
            }) {
                continue;
            }
            // Under this name a unit may have a document of its own, which the kit leaves.
            let beat =
                key.is_some_and(|k| k.starts_with("alive.")) && w.value.get("every_s").is_some();
            let contracts = match beat {
                true => vec![ALIVE.to_owned()],
                false => doc_contracts_of(unit, &w.name),
            };
            match contracts.as_slice() {
                [id] => {
                    for e in self.contracts.check_value(id, &w.value) {
                        findings.push(format!("{} at {}: {id}: {e}", w.name, w.revision));
                    }
                }
                [_, ..] => {
                    if let Some(misfit) = self.misfit(&contracts, &w.value) {
                        findings.push(format!("{} at {}: {misfit}", w.name, w.revision));
                    }
                }
                [] if !own => findings.push(format!(
                    "{} writes {}, which is not under doc.{}.",
                    unit.name, w.name, unit.name
                )),
                // A record that another unit reads is named in `provides`; one that no
                // contract names the unit keeps for itself (units/README.md, rule 8).
                [] => {
                    if let Some(id) = self.contracts.doc_contract(&w.name) {
                        findings.push(format!(
                            "{} writes {}, of {id}, which unit.toml does not provide",
                            unit.name, w.name
                        ));
                    }
                }
            }
        }
        findings
    }

    /// Why `value` fits none of `ids`, the last one first; `None` where it fits one.
    fn misfit(&mut self, ids: &[String], value: &Value) -> Option<String> {
        let mut why = Vec::new();
        for id in ids.iter().rev() {
            let errors = self.contracts.check_value(id, value);
            if errors.is_empty() {
                return None;
            }
            why.push(format!("{id}: {}", errors.join("; ")));
        }
        Some(why.join(" | "))
    }

    fn check_into(&mut self, id: &str, m: &Message, findings: &mut Vec<String>) {
        for e in self.contracts.check(id, &m.to_json()) {
            findings.push(format!("{} {} ({id}): {e}", m.env.kind, m.env.id));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_reports_use_the_same_separator_on_every_host() {
        let example = Example {
            file: Path::new("a.v1.examples").join("ok").join("1.json"),
            value: Value::Null,
        };
        assert_eq!(example.report_name(), "a.v1.examples/ok/1.json");
        #[cfg(unix)]
        {
            let literal = Example {
                file: PathBuf::from(r"ok/a\b.json"),
                value: Value::Null,
            };
            assert_eq!(literal.report_name(), r"ok/a\b.json");
        }
    }

    /// The program carries every schema of the tree that built it, word for word, and judges
    /// each example as the tree's own files do, with no file of this host (hgl-ai#4083).
    #[test]
    fn the_contracts_in_the_program_are_the_trees() {
        let root = crate::testing::data::contracts();
        let mut tree = Contracts::open(std::slice::from_ref(&root)).unwrap();
        let mut own = Contracts::built().unwrap();
        let ids: Vec<String> = tree.ids().map(str::to_owned).collect();
        assert_eq!(own.ids().collect::<Vec<_>>(), ids);
        for id in &ids {
            let (file, path) = (tree.schema(id).unwrap(), own.schema(id).unwrap());
            let path = path.to_owned();
            assert_eq!(
                Path::new("contracts").join(file.strip_prefix(&root).unwrap()),
                path
            );
            assert_eq!(
                built::text(&path).unwrap(),
                std::fs::read_to_string(file).unwrap(),
                "{id}"
            );
            assert!(!path.exists(), "it names no file of this host");
            assert_eq!(own.schemas.check_words(&path), [""; 0], "{id}");
            let (ok, bad) = tree.examples(id).unwrap();
            for example in ok.iter().chain(&bad) {
                assert_eq!(
                    own.check(id, &example.value),
                    tree.check(id, &example.value),
                    "{}",
                    example.file.display()
                );
            }
        }
        // No examples is an answer that a test must not take for an empty set.
        assert!(own.examples("envelope.v1").is_err());
    }

    /// An event that opens an ask names itself in `about.ask`, and still does under a fresh
    /// id, at each play. Any other reference stays, one that is absent too, and so does all
    /// of a bad example.
    #[test]
    fn a_fresh_id_keeps_a_self_reference() {
        const ID: &str = "evt.roles.asked.v1";
        let mut player = Player::new(&[crate::testing::data::contracts()]).unwrap();
        let (ok, _) = player.contracts.examples(ID).unwrap();
        let mut own = ok[0].value.clone();
        let id = own["env"]["id"].clone();
        own["env"]["about"]["ask"] = id.clone();
        own["env"]["about"]["repo"] = id.clone();
        let mut other = own.clone();
        other["env"]["about"]["ask"] = json!("another-ask");
        let mut none = own.clone();
        let about = none["env"]["about"].as_object_mut().unwrap();
        about.remove("ask");
        let mut given = |example: &Value, good: bool| {
            let place = player.give_example(ID, example, good).unwrap().place;
            let stored = player.hub.stored();
            let sent = stored.iter().find(|s| s.place == place).unwrap();
            let sent: Value = serde_json::from_slice(&sent.bytes).unwrap();
            assert_eq!(sent["env"]["about"]["repo"], id, "the same text elsewhere");
            (
                sent["env"]["id"].clone(),
                sent["env"]["about"].get("ask").cloned(),
            )
        };
        let (first, second) = (given(&own, true), given(&own, true));
        assert_eq!(first.1.as_ref(), Some(&first.0));
        assert_eq!(second.1.as_ref(), Some(&second.0));
        assert!(first.0 != second.0 && first.0 != id && second.0 != id);
        assert_eq!(given(&other, true).1, Some(json!("another-ask")));
        assert_eq!(given(&none, true).1, None);
        assert_eq!(given(&own, false), (id.clone(), Some(id.clone())));
    }

    #[test]
    fn a_documents_contract_is_found_for_the_kits_own() {
        let unit: UnitToml = toml::from_str(
            "name = \"sample\"\njob = \"j\"\nplatforms = []\nprovides = []\nconsumes = []\n",
        )
        .unwrap();
        for (name, id) in [
            ("doc.sample.override.o1", Some("override-record.v1")),
            (
                "doc.sample.override-part.o1.before.1",
                Some("override-part.v1"),
            ),
            ("doc.sample.override-plan.o1", None),
            ("doc.other.override-part.o1.before.1", None),
        ] {
            assert_eq!(doc_contract_of(&unit, name).as_deref(), id, "{name}");
        }
    }

    /// What the player finds of `writes` by the unit `sample`, which provides `provides`.
    /// `doc.sample.run` has two majors, and `doc.sample` takes any value.
    async fn found_of(provides: &[&str], writes: &[(&str, Value)]) -> Vec<String> {
        let root = std::env::temp_dir().join(format!("kit-player-{}", crate::hub::new_id()));
        std::fs::create_dir(&root).unwrap();
        for (id, schema) in [
            ("doc.sample.v1", json!({})),
            (
                "doc.sample.run.v1",
                json!({"type":"object","required":["old"]}),
            ),
            (
                "doc.sample.run.v2",
                json!({"type":"object","required":["new"]}),
            ),
        ] {
            let file = root.join(format!("{id}.schema.json"));
            std::fs::write(file, schema.to_string()).unwrap();
        }
        let unit = UnitToml {
            name: "sample".into(),
            provides: provides.iter().map(|id| (*id).to_owned()).collect(),
            ..UnitToml::default()
        };
        let mut player = Player::new(std::slice::from_ref(&root)).unwrap();
        let hub = player.connect("sample");
        for (name, value) in writes {
            hub.doc_create(name, value.clone()).await.unwrap();
        }
        let findings = player.check_published(&unit);
        std::fs::remove_dir_all(&root).unwrap();
        findings
    }

    /// A unit may write each major that it provides, whatever their order in its list, and
    /// a document of none of them is one finding that names them all.
    #[tokio::test]
    async fn a_document_is_of_any_major_that_its_unit_provides() {
        const V1: &str = "doc.sample.run.v1";
        const V2: &str = "doc.sample.run.v2";
        for provides in [[V1, V2], [V2, V1]] {
            let writes = [
                ("doc.sample.run.a", json!({"old":1})),
                ("doc.sample.run.b", json!({"new":1})),
                ("doc.sample.run.c", json!({"other":1})),
            ];
            let found = found_of(&provides, &writes).await;
            let [one] = found.as_slice() else {
                panic!("{provides:?}: {found:#?}")
            };
            assert!(one.starts_with("doc.sample.run.c at "), "{one}");
            assert!(one.contains(V1) && one.contains(V2), "{one}");
        }
        // A major that the unit does not provide is none of its own.
        let found = found_of(&[V1], &[("doc.sample.run.b", json!({"new":1}))]).await;
        assert!(
            matches!(found.as_slice(), [one] if one.contains(V1) && !one.contains(V2)),
            "{found:#?}"
        );
    }

    /// A document of a longer stem is not one of a shorter stem that would take it.
    #[tokio::test]
    async fn a_document_does_not_fall_back_to_a_shorter_stem() {
        let provides = ["doc.sample.run.v1", "doc.sample.run.v2", "doc.sample.v1"];
        let writes = [
            ("doc.sample.run.a", json!({"other":1})),
            ("doc.sample.else", json!({"other":1})),
        ];
        let found = found_of(&provides, &writes).await;
        assert!(
            matches!(found.as_slice(), [one] if one.starts_with("doc.sample.run.a at ")
                && !one.contains("doc.sample.v1")),
            "{found:#?}"
        );
    }

    /// A path leads to a file of the program or to none, and never to this host's.
    #[test]
    fn a_path_leaves_the_programs_contracts_for_nothing() {
        let envelope = "contracts/common/envelope.v1.schema.json";
        let found = built::resolve(Path::new(
            "contracts/bridge/../common/./envelope.v1.schema.json",
        ));
        assert_eq!(found, Ok(PathBuf::from(envelope)));
        let here = crate::testing::data::contracts().join("common/envelope.v1.schema.json");
        for path in [
            Path::new("contracts/common/none.v1.schema.json"),
            Path::new("../contracts/common/envelope.v1.schema.json"),
            Path::new("contracts/README.md"),
            &here,
        ] {
            let error = built::resolve(path).unwrap_err();
            assert!(error.contains("not built into this program"), "{error}");
        }
    }

    /// A unit's ways out are whole messages of its own `req.<unit>.override`, given there.
    #[test]
    fn a_units_ways_out_are_its_override_request() {
        let kind = KindOf::Exact("req.marker.override".into());
        assert_eq!(message_of("override.marker.v1"), Some((kind, 1)));
        let roots = crate::testing::data::sample_contracts();
        let mut player = Player::new(&roots).unwrap();
        assert_eq!(
            player.subject_of("override.marker.v1").unwrap(),
            "req.marker.override"
        );
        let (ok, _) = player.contracts.examples("override.marker.v1").unwrap();
        let mut elsewhere = ok[0].value.clone();
        assert!(
            player
                .contracts
                .check("override.marker.v1", &elsewhere)
                .is_empty()
        );
        elsewhere["env"]["kind"] = json!("req.other.override");
        let errors = player.contracts.check("override.marker.v1", &elsewhere);
        assert_eq!(
            errors,
            ["env.kind \"req.other.override\" is not req.marker.override"]
        );
        let given = player.give_example("override.marker.v1", &ok[0].value, true);
        let stored = player.hub.stored();
        assert_eq!(stored[0].place, given.unwrap().place);
        assert_eq!(stored[0].subject, "req.marker.override");
    }

    /// A bad request is given under a fresh id, and an `until` ahead of the clock where
    /// its own is at the clock, as neither is what it breaks: two that share an id are
    /// two requests, and neither is late.
    #[test]
    fn a_bad_request_is_given_fresh_where_its_id_and_until_are_not_what_it_breaks() {
        let roots = crate::testing::data::sample_contracts();
        let mut player = Player::new(&roots).unwrap();
        let (_, bad) = player.contracts.examples("override.marker.v1").unwrap();
        let shared: Vec<&Example> = bad
            .iter()
            .filter(|e| e.value["env"]["id"] == "m5")
            .collect();
        assert_eq!(shared.len(), 2);
        let now = player.clock.now();
        let mut ids = Vec::new();
        for ex in shared {
            let mut at_clock = ex.value.clone();
            at_clock["env"]["until"] = utc_stamp(now).into();
            let given = player.give_example("override.marker.v1", &at_clock, false);
            let given = given.unwrap();
            let stored = player
                .hub
                .stored()
                .into_iter()
                .find(|s| s.place == given.place);
            let m = stored.unwrap().decode().unwrap();
            assert!(m.env.until.is_some_and(|t| t > now), "{:?}", m.env.until);
            assert_eq!(given.id.as_deref(), Some(m.env.id.as_str()));
            ids.push(m.env.id);
        }
        assert!(
            ids[0] != ids[1] && ids.iter().all(|id| id != "m5"),
            "{ids:?}"
        );
        // One whose id is what it breaks keeps it.
        let (ok, _) = player.contracts.examples("override.marker.v1").unwrap();
        let mut bad_id = ok[0].value.clone();
        bad_id["env"]["id"] = json!("not an id");
        let given = player.give_example("override.marker.v1", &bad_id, false);
        assert_eq!(given.unwrap().id.as_deref(), Some("not an id"));
    }

    #[tokio::test]
    async fn work_pass_reads_are_scoped_to_pass_documents_and_version_one() {
        let player = Player::new(&crate::testing::data::sample_contracts()).unwrap();
        let unit = UnitToml {
            name: "reader".into(),
            consumes: vec!["work-pass.v1".into()],
            ..UnitToml::default()
        };
        assert_eq!(reads_of(&unit), ["doc.*.pass.>"]);
        player.limit_reads(&unit);
        let reader = player.connect("reader");
        for producer in ["reports", "integration"] {
            let key = format!("doc.{producer}.pass.daily.my_2erepo.tick-1");
            let value = json!({"repo":"my.repo","tick":"tick-1","started_at":"20261226T060000Z"});
            player
                .connect(producer)
                .doc_create(&key, value.clone())
                .await
                .unwrap();
            assert_eq!(reader.doc_get(&key).await.unwrap().unwrap().value, value);
            assert!(
                reader
                    .doc_get(&format!("doc.{producer}.private.tick-1"))
                    .await
                    .is_err()
            );
        }
        for id in ["work-pass.v2", "other-pass.v1"] {
            let other = UnitToml {
                consumes: vec![id.into()],
                ..UnitToml::default()
            };
            assert!(reads_of(&other).is_empty());
        }
    }

    #[tokio::test]
    async fn wait_reads_are_scoped_to_wait_documents_and_version_one() {
        let player = Player::new(&crate::testing::data::sample_contracts()).unwrap();
        let unit = UnitToml {
            name: "reader".into(),
            consumes: vec!["wait.v1".into()],
            ..UnitToml::default()
        };
        assert_eq!(reads_of(&unit), ["doc.*.wait.>"]);
        player.limit_reads(&unit);
        let reader = player.connect("reader");
        for producer in ["coordinator", "lander"] {
            let key = format!("doc.{producer}.wait.task.hgl-ai.9016");
            let value = json!({"on": "landing"});
            player
                .connect(producer)
                .doc_create(&key, value.clone())
                .await
                .unwrap();
            assert_eq!(reader.doc_get(&key).await.unwrap().unwrap().value, value);
            assert!(
                reader
                    .doc_get(&format!("doc.{producer}.private.task.1"))
                    .await
                    .is_err()
            );
        }
        for id in ["wait.v2", "other-wait.v1"] {
            let other = UnitToml {
                consumes: vec![id.into()],
                ..UnitToml::default()
            };
            assert!(reads_of(&other).is_empty());
        }
    }

    /// What a `unit.toml` consumes is what its unit may read: events by subject, documents
    /// by their contract's names, notes of any seat; what it asks, or reads as a file, is
    /// not a read of the hub.
    #[test]
    fn what_a_unit_consumes_is_what_it_reads() {
        let unit = UnitToml {
            name: "u".into(),
            consumes: [
                "evt.feed.say.v1",
                "doc.rules.v2",
                "doc.tester.run.v1",
                "doc.deploy.set.v1",
                "note.assign.v1",
                "note.review.v1",
                "up.v1",
                "alive.v1",
                "wait.v1",
                "override-record.v1",
                "req.keeper.count.v1",
                "file.u.limits.v1",
                "reply.v1",
            ]
            .map(String::from)
            .to_vec(),
            ..UnitToml::default()
        };
        assert_eq!(
            reads_of(&unit),
            [
                "doc.*.alive.>",
                "doc.*.wait.>",
                "doc.deploy.set",
                "doc.deploy.set.>",
                "doc.rules.>",
                "doc.tester.run",
                "doc.tester.run.>",
                "evt.*.override",
                "evt.*.up",
                "evt.feed.say",
                "note.>",
            ]
        );
    }
}
