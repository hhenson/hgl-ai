//! The shapes that are the same at every unit (`contracts/common/`): the override
//! (`override.v1`), its record (`override-record.v1`), a message set aside (`aside.v1`),
//! the reply (`reply.v1`, v2's `Outcome` of `crates/install/src/host/agent.rs`), health
//! (`health.v1`, v2's doctor `Check` and `Level` of `crates/install/src/doctor.rs`) and
//! up (`up.v1`, v2's `BridgeInstance` of `crates/proto/src/records.rs`).

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value, json};

use crate::Time;
use crate::hub::{Message, Place, key_token};
use crate::service::BUILD_COMMIT;

pub mod command;
mod parts;

pub(crate) use parts::decode as decode_base64;
pub use parts::{Cut, InParts, Part, Side, Whole};
pub(crate) use parts::{encode, short_refusal, short_way};

/// A field that may hold JSON `null`: absent is `None`, `null` is `Some(Value::Null)`.
mod present {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::Value;

    pub fn serialize<S: Serializer>(v: &Option<Value>, s: S) -> Result<S::Ok, S::Error> {
        v.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
        Value::deserialize(d).map(Some)
    }
}

/// The two ways that every service has.
pub const SKIP: &str = "skip";
pub const UNSKIP: &str = "unskip";

/// The one item an override names, as the operator read it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Item {
    #[serde(
        default,
        deserialize_with = "crate::hub::some",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::hub::some",
        skip_serializing_if = "Option::is_none"
    )]
    pub repo: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::hub::some",
        skip_serializing_if = "Option::is_none"
    )]
    pub pr: Option<u64>,
    #[serde(
        default,
        deserialize_with = "crate::hub::some",
        skip_serializing_if = "Option::is_none"
    )]
    pub head: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::hub::some",
        skip_serializing_if = "Option::is_none"
    )]
    pub at: Option<At>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Item {
    pub fn id(id: impl Into<String>) -> Self {
        Self {
            id: Some(id.into()),
            ..Self::default()
        }
    }
}

/// A record's revision as the operator read it (`--at REVISION`), or `none`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum At {
    Revision(u64),
    None,
}

impl Serialize for At {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Revision(r) => s.serialize_u64(*r),
            Self::None => s.serialize_str("none"),
        }
    }
}

impl<'de> Deserialize<'de> for At {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match Value::deserialize(d)? {
            Value::String(s) if s == "none" => Ok(Self::None),
            Value::Number(n) => match n.as_u64() {
                Some(r) if r >= 1 => Ok(Self::Revision(r)),
                _ => Err(D::Error::custom("a revision is 1 or more")),
            },
            _ => Err(D::Error::custom("`at` is a revision or \"none\"")),
        }
    }
}

/// `req.<unit>.override`: one named item past one stall.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Override {
    pub way: String,
    pub item: Item,
    pub reason: String,
    /// The thread of the owner's direction.
    #[serde(
        default,
        deserialize_with = "crate::hub::some",
        skip_serializing_if = "Option::is_none"
    )]
    pub thread: Option<String>,
    /// What a way that writes or moves takes, as the unit's contract says.
    #[serde(default, with = "present", skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Override {
    /// `override.v1`'s rules, which serde's types do not hold: each pattern, length and
    /// minimum. An override that breaks one is refused before anything is done or kept.
    pub fn check(&self) -> Result<(), String> {
        let word = |s: &str| {
            s.chars().next().is_some_and(|c| c.is_ascii_lowercase())
                && s.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        };
        if !word(&self.way) {
            return Err(format!("the way {:?} is not a way's name", self.way));
        }
        if self.reason.is_empty() {
            return Err("it gives no reason".into());
        }
        if let Some(t) = &self.thread
            && !(1..=128).contains(&t.chars().count())
        {
            return Err("its thread is 1 to 128 characters".into());
        }
        self.item.check()
    }
}

impl Item {
    /// `override.v1`'s rules for `item`.
    pub fn check(&self) -> Result<(), String> {
        if let Some(id) = &self.id
            && !(1..=256).contains(&id.chars().count())
        {
            return Err("its item's id is 1 to 256 characters".into());
        }
        if let Some(repo) = &self.repo
            && !crate::hub::is_repo(repo)
        {
            return Err(format!("its item's repo {repo:?} is not a repository"));
        }
        if self.pr == Some(0) {
            return Err("its item's pr is 1 or more".into());
        }
        if let Some(head) = &self.head
            && !crate::hub::is_head(head)
        {
            return Err(format!("its item's head {head:?} is not 40 hex digits"));
        }
        Ok(())
    }
}

/// `doc.<unit>.override-claim.<id>`: the first write for an override, made before the
/// unit acts or as it refuses. From it on the request is finished, also where it comes
/// again after its `until`: a refusal is spent, and one to act is acted on. The kit's
/// own document, which no other unit reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Claim {
    /// The id of the override request.
    pub request: String,
    pub by: String,
    /// The way, where the body is an override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub way: Option<String>,
    /// The request's envelope, all that its sender fixed (`Envelope::fixed`), and its
    /// body: the id names this override and no other.
    pub env: Value,
    pub body: Value,
    /// The id of `evt.<unit>.override` for this request, fixed here so that it is
    /// published once however often it is published again.
    pub event: String,
    /// Refused before anything was done: as late or as no override, or on what a run of
    /// `skip` or `unskip` read of its item. Spent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    /// A run of `skip` or `unskip` acts: each first write to its item follows a put of
    /// this claim at the revision that the run read, as each refusal does, so that one
    /// run refusing on what it read and another acting never both go through. A later
    /// refusal is still written, as one whose item moved on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub acts: bool,
    /// Its record is published: the outcome is committed, and not published again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub published: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Done,
    Refused,
}

/// `evt.<unit>.override`, and the unit's own copy in `doc.<unit>.override.<id>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// The id of the override request.
    pub request: String,
    /// Who asked: the request's sender.
    pub by: String,
    pub way: String,
    pub item: Item,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    #[serde(flatten)]
    pub changed: Changed,
}

/// What a way changed (`override-record.v1`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Changed {
    /// Each constraint or control that the way set aside.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub set_aside: Vec<String>,
    /// A rewrite: the record before and after, and its new revision.
    #[serde(default, with = "present", skip_serializing_if = "Option::is_none")]
    pub before: Option<Value>,
    #[serde(default, with = "present", skip_serializing_if = "Option::is_none")]
    pub after: Option<Value>,
    /// The kit's own: `before` or `after` in parts, where the record is too large with it
    /// inline. A way gives the whole value; [`Record::value`] reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_parts: Option<Box<InParts>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_parts: Option<Box<InParts>>,
    /// The kit's own: what a refusal's record does not hold whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut: Option<Box<Cut>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// `skip` and `unskip`: the id of the `doc.<unit>.aside.<id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aside: Option<String>,
}

impl Changed {
    /// `override-record.v1`'s rules for what a unit's way says it changed.
    pub fn check(&self) -> Result<(), String> {
        if self.set_aside.iter().any(String::is_empty) {
            return Err("it names an empty constraint".into());
        }
        if self.aside.as_deref().is_some_and(|a| !crate::hub::is_id(a)) {
            return Err("its aside is not a message's id".into());
        }
        if self.revision == Some(0) {
            return Err("its revision is 1 or more".into());
        }
        if self.before_parts.is_some() || self.after_parts.is_some() || self.cut.is_some() {
            return Err("it gives parts or a cut, which only the kit writes".into());
        }
        Ok(())
    }
}

/// `doc.<unit>.aside.<id>`: a message that the unit set aside, whole, with its place.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Aside {
    /// `{"env": ..., "body": ...}` as the hub held it.
    pub message: Value,
    pub place: Place,
    /// When the hub took it ([`Message::accepted_at`]), whole: a field that `aside.v1`
    /// does not name. `None` in one that an earlier kit wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_at: Option<Time>,
    /// The `skip` that set it aside.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<String>,
    /// The `unskip` that took it to give it again, before the unit has it: a field
    /// `aside.v1` does not name, so that one `unskip` alone gives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unskip: Option<Taken>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// An `unskip` that took an aside: its request, the attempt that runs it and that
/// attempt's lease on the hub's clock, and how it ended, before its record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Taken {
    pub request: String,
    pub attempt: String,
    #[serde(with = "crate::clock::compact")]
    pub until: Time,
    /// The unit did the message's work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub given: bool,
    /// The unit refused it, or could not get past it: it stays aside, once recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

impl Aside {
    /// The message as the hub first gave it, with its place and the time it was taken.
    pub fn message(&self) -> Result<Message, String> {
        let bytes = serde_json::to_vec(&self.message).map_err(|e| e.to_string())?;
        let mut place = self.place.clone();
        if let Some(taken) = self.accepted_at {
            place = place.with_accepted_at(taken);
        }
        Message::decode(&bytes, place)
    }
}

/// What a unit's own way did.
#[derive(Debug, Clone, PartialEq)]
pub enum WayOutcome {
    Done(Changed),
    Refused(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Accepted,
    Done,
    Refused,
}

/// The reason of the kit's own refusal of a request that came after its `until`.
pub(crate) const LATE: &str = "late: received after its until";

/// Whether the body of a reply is the kit's own refusal as late, first given. A hub stores
/// it only where the reply's subject holds none: a delivery held while the request was
/// asked again, and taken in time, must not undo that answer. One given again, `repeated`,
/// answers a record already answered: it replaces, as every other reply does.
pub(crate) fn is_late(body: &Value) -> bool {
    Reply::of(body).is_some_and(|(_, r)| {
        !r.repeated && r.state == State::Refused && r.reason.as_deref() == Some(LATE)
    })
}

/// The reason of a refusal that gave none.
pub const NO_REASON: &str = "refused, with no reason given";

/// A request's answer: the body of `reply.v1` without its id, which the kit adds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub state: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, with = "present", skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    /// Asked again under the same id: this answers what was done the first time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub repeated: bool,
}

impl Reply {
    fn of_state(state: State) -> Self {
        Self {
            state,
            reason: None,
            value: None,
            repeated: false,
        }
    }

    pub fn accepted() -> Self {
        Self::of_state(State::Accepted)
    }

    pub fn done() -> Self {
        Self::of_state(State::Done)
    }

    /// Done, with the value asked for.
    pub fn value(value: Value) -> Self {
        Self {
            value: Some(value),
            ..Self::done()
        }
    }

    pub fn refused(reason: impl Into<String>) -> Self {
        Self {
            reason: Some(reason.into()),
            ..Self::of_state(State::Refused)
        }
    }

    /// A refusal always says why (`reply.v1`): one with no reason gets [`NO_REASON`].
    pub fn with_reason(mut self) -> Self {
        if self.state == State::Refused && self.reason.as_deref().is_none_or(str::is_empty) {
            self.reason = Some(NO_REASON.into());
        }
        self
    }

    pub fn repeated(self) -> Self {
        Self {
            repeated: true,
            ..self
        }
    }

    pub fn body(&self, id: &str) -> Value {
        let mut body = serde_json::to_value(self).expect("a reply is JSON");
        body["id"] = json!(id);
        body
    }

    /// What an override set aside, as its answer says, also when it is given again. None:
    /// it does not say, as nothing was or as an older kit answered. Only then is the
    /// override's record to be read for it.
    pub fn set_aside(&self) -> Option<Vec<String>> {
        let said = self.value.as_ref()?.get("set_aside")?;
        serde_json::from_value(said.clone()).ok()
    }

    /// Read a reply's body back, and the request id it names.
    pub fn of(body: &Value) -> Option<(String, Self)> {
        let id = body.get("id")?.as_str()?.to_owned();
        Some((id, serde_json::from_value(body.clone()).ok()?))
    }
}

/// v2's doctor `Level`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Fail => "FAIL",
        }
    }
}

/// v2's doctor `Check`: one check of a unit's health.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub level: Level,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

impl Check {
    fn new(
        name: impl Into<String>,
        level: Level,
        detail: impl Into<String>,
        fix: Option<String>,
    ) -> Self {
        Check {
            name: name.into(),
            level,
            detail: detail.into(),
            fix,
        }
    }
    pub fn ok(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Check::new(name, Level::Ok, detail, None)
    }
    pub fn warn(
        name: impl Into<String>,
        detail: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Check::new(name, Level::Warn, detail, Some(fix.into()))
    }
    pub fn fail(
        name: impl Into<String>,
        detail: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Check::new(name, Level::Fail, detail, Some(fix.into()))
    }
    pub fn line(&self) -> String {
        let fix = self
            .fix
            .as_ref()
            .map(|f| format!("; fix: {f}"))
            .unwrap_or_default();
        format!(
            "{:<4} {}: {}{fix}",
            self.level.as_str(),
            self.name,
            self.detail
        )
    }
}

pub fn any_fail(checks: &[Check]) -> bool {
    checks.iter().any(|c| c.level == Level::Fail)
}

/// `health.v1` of a process that has no `up`: a command's. `running_commit` is the commit
/// that this program was built from ([`BUILD_COMMIT`]); a build without a stamp has none.
pub fn health(unit: &str, version: &str, checks: &[Check]) -> Value {
    health_at(unit, version, checks, BUILD_COMMIT)
}

fn health_at(unit: &str, version: &str, checks: &[Check], commit: Option<&str>) -> Value {
    let mut value = json!({ "unit": unit, "version": version, "checks": checks });
    if let Some(commit) = commit {
        value["running_commit"] = json!(commit);
    }
    value
}

/// `up.v1`: v2's `BridgeInstance` with the host's boot and name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Up {
    pub running_version: String,
    /// When the host last started, as a compact stamp: for people to read. It moves when
    /// the host's clock is set, so it does not say which boot this is.
    pub boot: String,
    /// Which boot of the host this is ([`boot_id`]): the same until it starts again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_commit: Option<String>,
    pub started_at: String,
    pub id: String,
    pub pid: u32,
}

/// `alive.v1`, the value of `doc.<unit>.alive.<host>`: that the process of an `up` runs.
/// [`Alive::sign`] says whether the service is silent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Alive {
    pub unit: String,
    pub host: String,
    pub version: String,
    /// The `id` of its `up`.
    pub id: String,
    pub started_at: String,
    /// When it was written, as a compact stamp.
    pub at: String,
    pub every_s: u64,
    /// The beats after which a service with no newer sign is silent.
    #[serde(default = "Alive::silent_after_default")]
    pub silent_after: u64,
}

/// What a service's last sign of life says of it: the answer of [`Alive::sign`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sign {
    /// The sign holds.
    Alive,
    /// The sign holds no longer. `since` is when it was written.
    Silent { since: Time },
    /// The value does not decode as [`Alive`], so it says nothing of the service.
    Unreadable,
}

impl Alive {
    /// `silent_after` of a record that does not state it, and where the host file does not.
    pub const SILENT_AFTER: u64 = 3;

    fn silent_after_default() -> u64 {
        Self::SILENT_AFTER
    }

    /// Whether the service whose last sign is `value`, written at `written`, is silent at
    /// `now`: once `now` is more than `silent_after` times `every_s` past `written`. Both
    /// times are of one clock: with [`crate::Doc::created`], `now` is a time of the hub. A
    /// sign dated after `now` holds, and so does one whose end is past the calendar.
    ///
    /// The value is decoded, not checked against the schema of `alive.v1`: an `at` that is
    /// no stamp, or a count of 0, is no [`Sign::Unreadable`].
    pub fn sign(value: &Value, written: Time, now: Time) -> Sign {
        let Ok(alive) = Alive::deserialize(value) else {
            return Sign::Unreadable;
        };
        match alive.holds_until(written) {
            Some(end) if end < now => Sign::Silent { since: written },
            _ => Sign::Alive,
        }
    }

    /// Until when a sign written at `written` holds. `None`: past the end of the calendar.
    fn holds_until(&self, written: Time) -> Option<Time> {
        let secs = i64::try_from(self.every_s.checked_mul(self.silent_after)?).ok()?;
        written.checked_add_signed(chrono::Duration::try_seconds(secs)?)
    }

    /// The document of `unit` on `host`, whose name stands there as a key token.
    pub fn name(unit: &str, host: &str) -> Result<String, String> {
        Ok(format!("doc.{unit}.alive.{}", key_token(host)?))
    }
}

impl Up {
    /// `health.v1` of this process. It carries the `id` and `running_commit` given here,
    /// so that a reader can tell which of two running processes answered, and `standby`
    /// where the unit sets it.
    pub fn health(&self, unit: &str, checks: &[Check], standby: Option<bool>) -> Value {
        let commit = self.running_commit.as_deref();
        let mut value = health_at(unit, &self.running_version, checks, commit);
        value["id"] = json!(self.id);
        if let Some(standby) = standby {
            value["standby"] = json!(standby);
        }
        value
    }
}

/// The boot of this host, as v2's `boot_probe` (`crates/build/src/exec/ssh.rs`) reads
/// it: `/proc/stat` btime, macOS `kern.boottime` sec or Windows `LastBootUpTime`, in
/// seconds since the epoch. Read once, as a service starts.
pub fn boot() -> Option<Time> {
    Time::from_timestamp(host_boot()?, 0)
}

#[cfg(target_os = "linux")]
fn host_boot() -> Option<i64> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    stat.lines()
        .find_map(|l| l.strip_prefix("btime "))
        .and_then(|s| s.trim().parse().ok())
}

#[cfg(target_os = "macos")]
fn host_boot() -> Option<i64> {
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut size = std::mem::size_of::<libc::timeval>();
    // SAFETY: the name is a C string and the buffer is a timeval of `size` bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            (&raw mut tv).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then_some(tv.tv_sec)
}

/// v2's PowerShell probe: `LastBootUpTime` in seconds since the epoch.
#[cfg(windows)]
fn host_boot() -> Option<i64> {
    let script = "$os = Get-CimInstance -ClassName Win32_OperatingSystem -Property \
        LastBootUpTime -OperationTimeoutSec 4 -ErrorAction Stop; \
        ([DateTimeOffset]$os.LastBootUpTime).ToUnixTimeSeconds()";
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    out.status.success().then(|| text.trim().parse().ok())?
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn host_boot() -> Option<i64> {
    None
}

/// Which boot of this host it is: an id that the kernel makes as it starts, and that
/// setting the clock does not change (hgl-ai#2983). Linux `boot_id`, macOS
/// `kern.bootsessionuuid`; `None` where the platform has none that the kit reads.
pub fn boot_id() -> Option<String> {
    let id = host_boot_id()?.trim().to_owned();
    (!id.is_empty()).then_some(id)
}

#[cfg(target_os = "linux")]
fn host_boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()
}

#[cfg(target_os = "macos")]
fn host_boot_id() -> Option<String> {
    let mut id = [0u8; 64];
    let mut size = id.len();
    // SAFETY: the name is a C string and the buffer is of `size` bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            id.as_mut_ptr().cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    let text = std::ffi::CStr::from_bytes_until_nul(&id).ok()?;
    (rc == 0).then(|| text.to_str().ok().map(str::to_owned))?
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn host_boot_id() -> Option<String> {
    None
}

/// This host's name, if it has one to give.
pub fn host() -> Option<String> {
    let name = std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(host_name)?;
    let name = name.trim().split('.').next()?.to_owned();
    (!name.is_empty() && name.len() <= 64).then_some(name)
}

#[cfg(unix)]
fn host_name() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is `buf.len()` bytes.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    let end = buf.iter().position(|b| *b == 0)?;
    (rc == 0).then(|| String::from_utf8_lossy(&buf[..end]).into_owned())
}

#[cfg(not(unix))]
fn host_name() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_read_back() {
        for r in [
            Reply::accepted(),
            Reply::done().repeated(),
            Reply::refused("late"),
            Reply::value(json!({ "n": 1 })),
        ] {
            let body = r.body("r1");
            assert_eq!(Reply::of(&body), Some(("r1".into(), r)));
        }
        assert_eq!(Reply::of(&json!({ "id": "r1" })), None);
        assert_eq!(
            Reply::refused("late").body("r1"),
            json!({ "id": "r1", "state": "refused", "reason": "late" })
        );
    }

    #[test]
    fn an_override_keeps_what_it_does_not_know() {
        let o: Override = serde_json::from_value(json!({
            "way": "drop", "item": { "id": "m1", "at": "none", "later": 2 },
            "reason": "stuck", "later": 1
        }))
        .unwrap();
        assert_eq!(o.item.at, Some(At::None));
        let back = serde_json::to_value(&o).unwrap();
        assert_eq!(
            (&back["later"], &back["item"]["later"]),
            (&json!(1), &json!(2))
        );
        let at: Item = serde_json::from_value(json!({ "at": 7 })).unwrap();
        assert_eq!(at.at, Some(At::Revision(7)));
        assert!(serde_json::from_value::<Item>(json!({ "at": 0 })).is_err());
    }

    /// A value that the schema lets be `null` keeps it, apart from one that is absent.
    #[test]
    fn null_is_not_absent() {
        let o: Override = serde_json::from_value(json!({
            "way": "rewrite", "item": { "id": "k" }, "reason": "clear it", "value": null
        }))
        .unwrap();
        assert_eq!(o.value, Some(Value::Null));
        assert_eq!(serde_json::to_value(&o).unwrap()["value"], Value::Null);
        assert!(serde_json::to_value(&o).unwrap().get("value").is_some());
        let none: Override =
            serde_json::from_value(json!({ "way": "w", "item": {}, "reason": "r" })).unwrap();
        assert_eq!(none.value, None);
        assert!(serde_json::to_value(&none).unwrap().get("value").is_none());
        let r: Record = serde_json::from_value(json!({
            "request": "r1", "by": "operator", "way": "rewrite", "item": {}, "reason": "r",
            "outcome": "done", "before": null, "after": { "n": 1 }
        }))
        .unwrap();
        assert_eq!(
            (r.changed.before.clone(), r.changed.revision),
            (Some(Value::Null), None)
        );
        assert_eq!(serde_json::to_value(&r).unwrap()["before"], Value::Null);
        let reply = Reply::value(Value::Null);
        assert_eq!(Reply::of(&reply.body("r1")).unwrap().1, reply);
        // A typed field's null is not absent: it is refused, as override.v1 refuses it.
        for null in [
            json!({ "way": "w", "item": { "at": null }, "reason": "r" }),
            json!({ "way": "w", "item": { "id": null }, "reason": "r" }),
            json!({ "way": "w", "item": {}, "reason": "r", "thread": null }),
        ] {
            assert!(serde_json::from_value::<Override>(null).is_err());
        }
    }

    #[test]
    fn what_a_way_changed_is_checked_as_its_record() {
        let bad = [
            Changed {
                revision: Some(0),
                ..Changed::default()
            },
            Changed {
                set_aside: vec![String::new()],
                ..Changed::default()
            },
            Changed {
                aside: Some(String::new()),
                ..Changed::default()
            },
        ];
        assert!(bad.iter().all(|c| c.check().is_err()));
        assert_eq!(Changed::default().check(), Ok(()));
    }

    /// Each row: what differs from a good record, the seconds since it was written, and
    /// the answer. `null` takes the field away.
    #[test]
    fn a_sign_says_whether_its_service_is_silent() {
        #[derive(Debug, Clone, Copy)]
        enum Want {
            Alive,
            Silent,
            Unreadable,
        }
        use Want::{Alive as A, Silent as S, Unreadable as U};
        let written: Time = "2026-12-18T00:00:00Z".parse().unwrap();
        let rows = [
            // No count is stated, as by an older kit: three beats.
            (json!({}), 0, A),
            (json!({}), 180, A),
            (json!({}), 181, S),
            // The record's own figures.
            (json!({ "silent_after": 5 }), 300, A),
            (json!({ "silent_after": 5 }), 301, S),
            (json!({ "silent_after": 1 }), 60, A),
            (json!({ "silent_after": 1 }), 61, S),
            (json!({ "every_s": 10 }), 30, A),
            (json!({ "every_s": 10 }), 31, S),
            // A field that a later kit adds.
            (json!({ "later": true }), 181, S),
            // Dated after `now`.
            (json!({}), -1, A),
            // No beat at all holds for no time.
            (json!({ "every_s": 0 }), 0, A),
            (json!({ "every_s": 0 }), 1, S),
            (json!({ "silent_after": 0 }), 1, S),
            // Past the product, the duration and the calendar.
            (json!({ "every_s": u64::MAX }), 1, A),
            (json!({ "every_s": i64::MAX, "silent_after": 1 }), 1, A),
            (json!({ "every_s": 10_000_000_000_000_u64 }), 1, A),
            // Decoded, not checked against the schema: `at` is any string.
            (json!({ "at": "invalid" }), 180, A),
            (json!({ "at": "invalid" }), 181, S),
            // Does not decode.
            (json!({ "at": null }), 0, U),
            (json!({ "every_s": null }), 0, U),
            (json!({ "every_s": "60" }), 0, U),
            (json!({ "every_s": -60 }), 0, U),
            (json!({ "silent_after": "3" }), 0, U),
            (json!({ "silent_after": -3 }), 0, U),
            (json!({ "silent_after": 2.5 }), 0, U),
            (json!({ "unit": null }), 1000, U),
        ];
        for (change, age, want) in rows {
            let mut value = json!({
                "unit": "sample", "host": "host-a", "version": "v1", "id": "a",
                "started_at": "20261218T000000Z", "at": "20261218T000000Z", "every_s": 60
            });
            for (field, to) in change.as_object().unwrap() {
                match to {
                    Value::Null => drop(value.as_object_mut().unwrap().remove(field)),
                    to => value[field] = to.clone(),
                }
            }
            let want = match want {
                A => Sign::Alive,
                S => Sign::Silent { since: written },
                U => Sign::Unreadable,
            };
            let now = written + chrono::Duration::seconds(age);
            assert_eq!(Alive::sign(&value, written, now), want, "{change} {age}");
        }
        for value in [json!(null), json!("alive"), json!({})] {
            assert_eq!(Alive::sign(&value, written, written), Sign::Unreadable);
        }
    }

    #[test]
    fn health_names_the_process_that_answers() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let mut up = Up {
            running_version: "3.0.0".into(),
            boot: "20261218T080012Z".into(),
            boot_id: None,
            host: None,
            running_commit: Some(commit.into()),
            started_at: "20261218T080100Z".into(),
            id: "sample-1".into(),
            pid: 1,
        };
        let checks = [Check::ok("messages", "none stuck")];
        let contracts = [crate::testing::data::contracts()];
        let value = up.health("sample", &checks, None);
        assert_eq!(value["id"], "sample-1");
        assert_eq!(value["running_commit"], commit);
        assert_eq!(value["version"], "3.0.0");
        assert_eq!(value["checks"].as_array().unwrap().len(), 1);
        assert!(value.get("standby").is_none());
        assert_eq!(
            crate::testing::contract::check(&contracts, "health.v1", &value),
            Vec::<String>::new()
        );
        for standby in [true, false] {
            let value = up.health("sample", &checks, Some(standby));
            assert_eq!(value["id"], "sample-1");
            assert_eq!(value["standby"], json!(standby));
            assert_eq!(
                crate::testing::contract::check(&contracts, "health.v1", &value),
                Vec::<String>::new()
            );
        }
        // An unstamped build has none, as in its `up`.
        up.running_commit = None;
        assert!(
            up.health("sample", &[], None)
                .get("running_commit")
                .is_none()
        );
    }

    #[test]
    fn a_commands_health_states_the_commit_of_a_stamped_build() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let checks = [Check::ok("store", "here")];
        let bare = json!({ "unit": "sample", "version": "v1",
            "checks": [{ "name": "store", "level": "ok", "detail": "here" }] });
        assert_eq!(health_at("sample", "v1", &checks, None), bare);
        let mut stamped = bare;
        stamped["running_commit"] = json!(commit);
        assert_eq!(health_at("sample", "v1", &checks, Some(commit)), stamped);
    }

    /// v2's `doctor::tests::lines`.
    #[test]
    fn lines() {
        assert_eq!(
            Check::ok("git", "/usr/bin/git").line(),
            "ok   git: /usr/bin/git"
        );
        assert_eq!(
            Check::fail("gh", "not on PATH", "install gh").line(),
            "FAIL gh: not on PATH; fix: install gh"
        );
        let checks = [Check::warn("a", "b", "c"), Check::ok("d", "e")];
        assert!(!any_fail(&checks));
        assert_eq!(serde_json::to_value(&checks[0]).unwrap()["level"], "warn");
    }

    /// It reads the host, so it is of the integration tier.
    #[cfg(feature = "integration")]
    #[test]
    fn the_boot_is_read_on_the_gated_platforms() {
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert!(boot().is_some_and(|t| t.timestamp() > 0));
            let id = boot_id().unwrap();
            assert!(uuid::Uuid::parse_str(&id).is_ok(), "{id}");
        }
    }
}
