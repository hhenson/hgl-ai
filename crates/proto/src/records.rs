use super::*;

/// A repository and issue (or pull request) number: the unit a worktree belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TaskKey {
    pub repo: String,
    pub issue: u64,
}

impl fmt::Display for TaskKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.repo, self.issue)
    }
}

/// Authorship stamped into an implementor's Ready from its `task.json` at send time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyAuthors {
    pub task: TaskKey,
    pub families: Vec<Family>,
}

/// Review receipt (PROTO-19), carried as JSON in a `receipt` note's body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewReceipt {
    #[serde(default, skip_serializing_if = "ReceiptKind::is_review")]
    pub kind: ReceiptKind,
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub main: String,
    /// Exact predecessor commit omitted by a stack delta review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_base: Option<String>,
    pub reviewer: Seat,
    #[serde(deserialize_with = "receipt_family")]
    pub family: Family,
    pub model: String,
    pub verdict: Verdict,
    pub evidence: String,
    #[serde(default)]
    pub limitations: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<ReceiptFinding>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub disputes: std::collections::BTreeMap<String, DisputeOutcome>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReceiptKind {
    #[default]
    Review,
    Signoff,
}

impl ReceiptKind {
    fn is_review(&self) -> bool {
        *self == Self::Review
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptFinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DisputeOutcome {
    Upheld,
    FalsePositive,
}

/// Batch form of PROTO-19. The enclosing note names the draft PR and `tip`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchReviewReceipt {
    pub repo: String,
    pub batch: u64,
    pub tip: String,
    pub main: String,
    pub members: Vec<BatchMemberVerdict>,
    pub reviewer: Seat,
    #[serde(deserialize_with = "receipt_family")]
    pub family: Family,
    pub model: String,
    #[serde(default)]
    pub limitations: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchMemberVerdict {
    pub pr: u64,
    pub head: String,
    pub verdict: Verdict,
    pub evidence: String,
}

fn receipt_family<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Family, D::Error> {
    let family = String::deserialize(d)?;
    family
        .to_ascii_lowercase()
        .parse()
        .map_err(|_| serde::de::Error::custom("invalid receipt family"))
}

/// Desk exit codes (PROTO-18).
pub mod desk_exit {
    pub const OK: i32 = 0;
    pub const NO_MERGE: i32 = 3;
    pub const BUILD: i32 = 4;
    pub const LOCKED: i32 = 5;
    pub const DISK: i32 = 6;
}

/// One seat as a host advertises it (§9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub seat: Seat,
    pub role: Role,
    pub runtime: Runtime,
    pub family: Family,
    pub model: String,
    /// Reasoning effort of the active binding, absent when unset or from older bridges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The turn the seat runs now; absent when it runs none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<SeatTurn>,
    /// The dispatch hold on the seat (hgl-ai#1154); absent when none, and from older bridges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<SeatHeld>,
    /// The seat's turn activity as this host observed it (hgl-ai#1467); absent from older
    /// bridges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<SeatActivity>,
}

/// Role-neutral turn evidence at the heartbeat boundary (hgl-ai#1467). The host keeps it
/// across bridge restarts; a gap in its observation starts `observed_since` again and
/// forgets the last turn, so no turn can have ended unseen since `observed_since`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatActivity {
    /// Since when this host has observed every turn of the seat without a gap.
    pub observed_since: String,
    /// When the seat's last turn ended; absent when none has ended since `observed_since`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_ended_at: Option<String>,
}

/// A held seat as its host advertises it: why, and how many notes wait for the clear.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatHeld {
    /// The hold's id; absent when the hold could not be read (held to be safe).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    pub reason: String,
    /// Notes the bridge has taken from the inbox and keeps for the clear.
    pub queued: u64,
}

/// A seat's running turn, as its host advertises it (§9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatTurn {
    /// HGL_NOTES generation of this admission, captured on delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_stream: Option<i128>,
    /// Latest Assign or Sendback in this turn. Ordinary notes only advance through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_seq: Option<u64>,
    /// Last inbox sequence admitted to this turn. Sleep recovery leaves later work queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through: Option<u64>,
    /// The task whose tree it runs in; absent for the seat's inbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskKey>,
    /// In the task's review tree.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub review: bool,
    pub started_at: String,
    /// The runbook revision this turn runs under (hgl-ai#721); absent on other roles and
    /// from older bridges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runbook: Option<crate::turns::TurnRunbook>,
}

/// A bridge process's heartbeat metadata. Older bridges advertise only the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeInstance {
    /// Running process, absent on older heartbeats.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub running_version: String,
    /// Full commit of a stamped build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_commit: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub started_at: String,
    pub id: String,
    pub pid: u32,
    pub upgrading: bool,
    /// First heartbeat that observed this process draining its seats (including upgrades).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draining_since: Option<String>,
}

/// `HGL_HOSTS/bridge.<host>.<id>` (§9), or `HGL_HOSTS/<host>` for older bridges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRecord {
    #[serde(flatten)]
    pub policy: crate::NodePolicy,
    #[serde(default, skip_serializing_if = "crate::Power::awake")]
    pub power: crate::Power,
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge: Option<BridgeInstance>,
    pub seats: Vec<SeatRecord>,
    pub memcap_gb: u64,
    pub work_root_free_gb: u64,
    /// The bridge's `[limits] min_free_gb`; older heartbeats lack it (hgl-ai#538).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_free_gb: Option<u64>,
    /// `work_root_free_gb` is a reading: the bridge measured free space (a failed probe writes 0).
    /// Older heartbeats lack it (hgl-ai#538).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub free_measured: bool,
    pub updated_at: String,
    /// This bridge's client supports role accounts. Older heartbeats lack the field.
    #[serde(default)]
    pub accounts_capable: bool,
    /// How `hgl-ai build run` in this host's seat turns builds (`[builder] worktree`,
    /// hgl-ai#1797); absent from older bridges and monitor records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat_builds: Option<SeatBuilds>,
}

/// Where a seat's `hgl-ai build run` goes inside a turn (hgl-ai#1797).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SeatBuilds {
    /// `[builder] worktree = true`: the worktree goes to the host's builder and the
    /// turn ends; the receipt starts the next turn.
    Builder,
    /// The build runs in the turn's own processes and holds the turn.
    Foreground,
}

impl SeatBuilds {
    pub fn from_worktree(worktree: bool) -> Self {
        if worktree {
            Self::Builder
        } else {
            Self::Foreground
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builder => "builder",
            Self::Foreground => "foreground",
        }
    }
}

/// The controller's policy line naming how each host's seats build (hgl-ai#1797), from
/// the live host records: one entry per host with seats, by host label; of a host's
/// several records the newest names its mode, and a record without the field reads
/// `unreported`. `None` when no host has seats.
pub fn seat_builds_line(hosts: &[HostRecord]) -> Option<String> {
    let mut newest: std::collections::BTreeMap<&str, &HostRecord> = Default::default();
    for h in hosts.iter().filter(|h| !h.seats.is_empty()) {
        let e = newest.entry(h.host.as_str()).or_insert(h);
        if h.updated_at > e.updated_at {
            *e = h;
        }
    }
    if newest.is_empty() {
        return None;
    }
    let parts: Vec<String> = newest
        .iter()
        .map(|(host, h)| {
            let mode = h.seat_builds.map_or("unreported", SeatBuilds::as_str);
            format!("{} {mode}", crate::redact::single_line(host, 128))
        })
        .collect();
    Some(format!("Seat builds: {}", parts.join(", ")))
}

impl HostRecord {
    /// A durable reservation can coexist briefly with a legacy advertisement.
    pub fn sleeping_seat(hosts: &[Self], seat: &Seat) -> bool {
        hosts
            .iter()
            .any(|h| !h.power.awake() && h.seats.iter().any(|s| &s.seat == seat))
    }
    pub fn key(&self) -> String {
        self.bridge.as_ref().map_or_else(
            || self.host.clone(),
            |bridge| bridge_key(&self.host, &bridge.id),
        )
    }
}

pub fn bridge_key(host: &str, id: &str) -> String {
    format!("bridge.{host}.{id}")
}

/// The last sequence start taken into a turn in this implementor tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequenceAdmission {
    pub seq: u64,
    pub message_id: String,
    /// Order in this tree's task file, independent of HGL_NOTES recreation.
    /// Legacy reports have zero and sort by broker sequence among themselves.
    #[serde(default)]
    pub ordinal: u64,
}

/// `HGL_TREES/<host>.<seat>.<repo>-<issue>` (PROTO-13).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeRecord {
    /// HGL_NOTES generation of this admission, captured on delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_stream: Option<i128>,
    pub host: String,
    pub seat: Seat,
    pub task: TaskKey,
    /// `true` for a reviewer's detached tree.
    #[serde(default)]
    pub review: bool,
    pub path: String,
    pub branch: Option<String>,
    pub created_at: String,
    #[serde(default)]
    pub size_bytes: u64,
    /// Model families whose turns ran in an implementor tree: the task's authors (ROLE-11).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub families: Vec<Family>,
    /// The task's class, as its notes last set it (docs/roles.md §3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<TaskClass>,
    /// The stream sequence of the note that last set `class` (PROTO-21).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_seq: Option<u64>,
    /// Generation of class_seq, independent of a later unclassed handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_stream: Option<i128>,
    /// Generation of seq at creation, independent of later handoffs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_stream: Option<i128>,
    /// The stream sequence of the note whose turn made the tree (PROTO-14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// The stream sequence of the newest `assign` or `sendback` a turn in this tree ran:
    /// of a task's implementor trees, the one with the newest (or else `seq`) is its current
    /// seat, which verdicts go to (PROTO-21). A reused tree takes the later handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_seq: Option<u64>,
    /// The stream sequence of the newest `assign` admitted to this tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assign_seq: Option<u64>,
    /// Origin of `assign_done_seq`. A later Sendback can advance
    /// `notes_stream` without completing another assignment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assign_done_stream: Option<i128>,
    /// The stream sequence of the newest `assign` whose turn completed cleanly in this tree
    /// (hgl-ai#467): a redelivery of that assignment after a lost ack starts no second turn.
    /// On a cumulative review tree, the completed Review sequence awaiting HGL_ENDED.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assign_done_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence_start: Option<Box<SequenceAdmission>>,
}

impl TreeRecord {
    /// Resolve legacy class evidence against the original handoff before
    /// merging in a newer handoff, which may carry no class of its own.
    pub fn class_position(&self, fallback: Option<i128>) -> Option<(Option<i128>, u64)> {
        self.class_seq
            .map(|n| (self.class_stream.or(self.notes_stream).or(fallback), n))
    }

    /// The creation sequence belongs to an older stream on a reused checkout.
    pub fn handoff_position(&self) -> (Option<i128>, Option<u64>) {
        (
            self.notes_stream,
            self.handoff_seq.or(self.assign_seq).or(self.seq),
        )
    }

    fn creation_position(&self) -> (Option<i128>, Option<u64>, &str) {
        // Older records lack a separate creation stamp. A sequence above
        // the latest handoff cannot belong to the handoff's stream.
        let stream = self.created_stream.or_else(|| {
            self.notes_stream
                .filter(|_| self.handoff_seq.is_none_or(|h| self.seq <= Some(h)))
        });
        (stream, self.seq, &self.created_at)
    }

    /// KV key; dots separate the parts, so the repo's own characters stay valid.
    pub fn key(&self) -> String {
        tree_key(&self.host, &self.seat, &self.task, self.review)
    }

    /// Fold in `held`, the record already registered under this key, keeping what is
    /// fresher there: `families` only grow, and `handoff_seq` and `class` (by `class_seq`)
    /// never go back (hgl-ai#51). Of two trees made at this path (another `created_at` or
    /// `seq`), the later made, by creation position, is kept whole. A record of another
    /// key changes nothing.
    pub fn merge_held(&mut self, held: &TreeRecord) {
        if (&held.host, &held.seat, &held.task, held.review)
            != (&self.host, &self.seat, &self.task, self.review)
        {
            return;
        }
        if (&held.created_at, held.seq) != (&self.created_at, self.seq)
            || matches!((held.created_stream, self.created_stream), (Some(a), Some(b)) if a != b)
        {
            if held.creation_position() > self.creation_position() {
                *self = held.clone();
            }
            return;
        }
        self.created_stream = self.created_stream.or(held.created_stream);
        for f in &held.families {
            if !self.families.contains(f) {
                self.families.push(*f);
            }
        }
        let own_class = self.class_position(held.class_stream.or(held.notes_stream));
        let held_class = held.class_position(self.class_stream.or(self.notes_stream));
        match self.notes_stream.cmp(&held.notes_stream) {
            std::cmp::Ordering::Less => {
                self.notes_stream = held.notes_stream;
                self.handoff_seq = held.handoff_seq;
                self.assign_seq = held.assign_seq;
            }
            std::cmp::Ordering::Equal => {
                self.handoff_seq = self.handoff_seq.max(held.handoff_seq);
                self.assign_seq = self.assign_seq.max(held.assign_seq);
            }
            std::cmp::Ordering::Greater => {}
        }
        if held.assign_done_seq.is_some()
            && (held.assign_done_stream, held.assign_done_seq)
                > (self.assign_done_stream, self.assign_done_seq)
        {
            self.assign_done_stream = held.assign_done_stream;
            self.assign_done_seq = held.assign_done_seq;
        }
        let order = |s: &SequenceAdmission| (s.ordinal, s.seq);
        if held.sequence_start.as_deref().map(order) > self.sequence_start.as_deref().map(order) {
            self.sequence_start.clone_from(&held.sequence_start);
        }
        match (held_class, own_class) {
            // No note sequence to order them: keep the held class, if it has one.
            (None, None) => self.class = held.class.or(self.class),
            (Some((stream, h)), s) if held_class > s => {
                self.class = held.class;
                self.class_seq = Some(h);
                self.class_stream = stream;
            }
            (_, Some((stream, _))) => self.class_stream = stream,
            _ => {}
        }
    }
}

pub fn tree_key(host: &str, seat: &Seat, task: &TaskKey, review: bool) -> String {
    let suffix = if review { "-review" } else { "" };
    format!("{host}.{seat}.{}-{}{suffix}", task.repo, task.issue)
}

/// `HGL_LOCKS/<name>`: a lease, held until released or until it is not refreshed
/// within the bucket's `max_age` (§3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockRecord {
    /// Who holds it: host label, process and purpose.
    pub holder: String,
    pub acquired_at: String,
    /// Random per acquisition, so no two leases share a value even with the same holder
    /// in the same second. Absent from an older writer's record.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
}

/// `HGL_METRICS/<repo>.<YYYYMMDD>`: one sample per repository and day (docs/owner.md §3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricsSample {
    pub repo: String,
    /// UTC day, `YYYYMMDD`.
    pub date: String,
    /// Open issues when sampled.
    pub open: u64,
    /// Issues opened that day.
    pub opened: u64,
    /// Issues closed that day.
    pub closed: u64,
    /// Open issues per label when sampled.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub labels: std::collections::BTreeMap<String, u64>,
    pub taken_at: String,
}

impl MetricsSample {
    pub fn key(&self) -> String {
        metrics_key(&self.repo, &self.date)
    }
}

pub fn metrics_key(repo: &str, date: &str) -> String {
    format!("{repo}.{date}")
}

/// The landing lock of `repo` (§8): one landing or release watch at a time, on any host.
pub fn land_lock_key(repo: &str) -> String {
    format!("lock.land.{repo}")
}

/// The seat lease of `seat` (PROTO-6): held by the one bridge, on any host, that serves it.
pub fn seat_lock_key(seat: &Seat) -> String {
    format!("seat.{seat}")
}

/// `HGL_ENDED/<seat>.<repo>-<issue>`: a task that ended for a seat (`landed`, `closed`;
/// PROTO-14). Notes of the task to that seat at a lower stream sequence are moot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndedRecord {
    /// Stream sequence of the ending note.
    pub seq: u64,
    pub ended_at: String,
}

pub fn ended_key(seat: &Seat, task: &TaskKey) -> String {
    format!("{seat}.{}-{}", task.repo, task.issue)
}
