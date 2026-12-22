//! Durable state for the landing train. Mutations are serialized by the landing lock,
//! fenced by the landing epoch (`HGL_STATE/landing.<repo>.t`, mirrored under the same
//! fence to `HGL_STATE/train.<repo>` for the console), and checked against the revision
//! read with the state; a stale or superseded writer must start over.

pub(crate) mod ahead;
mod front;
pub mod history;
mod pass_cache;
pub use front::{Front, land_front};

use hgl_ai_bus::Bus;
use serde::{Deserialize, Serialize};
use tracing::Instrument;

use crate::forge::{Forge as _, ForgeWrite as _};
use crate::gate::order::{Preference, parse_order, priority};
use crate::guard::hold_now;
use crate::{Error, Result, gate::GateFailure, lock::LandLock};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Train {
    pub cars: Vec<Car>,
    pub pending: Option<Pending>,
    pub left: Vec<Left>,
    /// What the last pass showed, for the console (hgl-ai#735): written with the state
    /// so each step appears at once. Absent on a train no pass has published for yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<crate::pipeline::View>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Car {
    pub pr: u64,
    pub own: String,
    pub ready_at: String,
    pub head: String,
    pub ahead: Option<String>,
    pub merge: Option<MergeKind>,
    pub asked: Option<String>,
    #[serde(default)]
    pub asked_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<hgl_ai_proto::Seat>,
    /// A delegated request keeps the same writer until the requested head moves.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delegated: bool,
    /// Keep the old front position ahead of ordinary admissions and later returns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yielded_at: Option<String>,
    pub review_asked: Option<String>,
    /// A predecessor left; this car must be reset and rebuilt before use.
    #[serde(default)]
    pub rebuild: bool,
    /// A merge was recovered without a durably recorded API response.
    #[serde(default)]
    pub unproven: bool,
    /// Only merges whose successful API response was durably recorded may be reset.
    #[serde(default)]
    pub tool_merges: Vec<ToolMerge>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolMerge {
    pub from: String,
    pub ahead: String,
    pub head: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeKind {
    Tool,
    Author,
}

/// Consecutive failures of the same pending operation before alerting the controller
/// (and, for a pending reset, asking the author seat to reset with a lease) (hgl-ai#762).
pub const PENDING_ALERT_THRESHOLD: u32 = 3;

pub use hgl_ai_forge::ClassifiedError;

fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub op: Operation,
    pub pr: u64,
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub notes: Vec<hgl_ai_proto::Note>,
    #[serde(default)]
    /// Operation-specific read-back, including the proposed base of a gate-failure removal.
    pub result: Option<String>,
    #[serde(default)]
    pub tree: Option<String>,
    #[serde(default)]
    pub at: Option<String>,
    #[serde(default)]
    pub refused: bool,
    /// Consecutive failures of this pending operation (hgl-ai#762).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failures: u32,
    /// Last classified safe failure reason for this pending operation (hgl-ai#762).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Timestamp of the last recorded failure (hgl-ai#762).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_at: Option<String>,
    /// Whether the controller has been alerted for consecutive failures of this pending op.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub alerted: bool,
    /// Author seat asked to reset its own branch with a lease after repeated reset failures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_asked_of: Option<hgl_ai_proto::Seat>,
}

impl Pending {
    fn sendback_branch_is_current(&self, pr: &crate::gate::Pr, repo: &str) -> bool {
        self.notes.iter().all(|note| {
            note.branch
                .as_deref()
                .is_none_or(|branch| branch == pr.branch && pr.head_is_on(repo))
        })
    }

    fn sendback_delivery(&self, repo: &str) -> Result<(&hgl_ai_proto::Note, String)> {
        let note = self
            .notes
            .first()
            .filter(|note| note.kind == hgl_ai_proto::Kind::Sendback)
            .ok_or_else(|| Error::Invalid("pending sendback note is missing".into()))?;
        let id = if self.result.is_some() {
            sendback_id(repo, self.pr, &self.from, &self.to)
        } else {
            note.msg_id()
        };
        Ok((note, id))
    }
}

/// The only possible decisions for a pending merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeAction {
    Retry,
    Cancel,
    RetireInactive,
    RetireMoved,
    Settle { head: String, proven: bool },
}

/// Decide from one PR read, one branch read and the actual branch commit.
/// Missing timestamps are legacy intents; the caller starts their settle window.
pub fn settle(
    p: &Pending,
    open: bool,
    branch: Option<&str>,
    commit: Option<&crate::forge::CommitMeta>,
    now: chrono::DateTime<chrono::Utc>,
) -> MergeAction {
    if !open {
        return MergeAction::RetireInactive;
    }
    let expired =
        p.at.as_deref()
            .and_then(crate::table::parse_time)
            .is_some_and(|at| now.signed_duration_since(at) >= chrono::Duration::seconds(120));
    let Some(head) = branch else {
        return if expired {
            MergeAction::RetireMoved
        } else {
            MergeAction::Retry
        };
    };
    if head == p.from {
        if p.refused {
            return MergeAction::Cancel;
        }
        if !expired {
            return MergeAction::Retry;
        }
        return if p.result.is_some() {
            MergeAction::RetireMoved
        } else {
            MergeAction::Cancel
        };
    }
    let matches = commit.is_some_and(|c| {
        c.tree.as_deref() == p.tree.as_deref()
            && c.parents.len() == 2
            && c.parents[0] == p.from
            && c.parents[1] == p.to
    });
    if matches {
        MergeAction::Settle {
            head: head.into(),
            proven: !p.refused && p.result.as_deref() == Some(head),
        }
    } else {
        MergeAction::RetireMoved
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    Merge,
    Reset,
    Sendback,
    Review,
    Leave, // legacy gate departure without a recorded cause
    GateLeave { failure: GateFailure, revision: u64 },
    Retire,
    RebuildLeave,
    ExternalLeave,
    ExcludedLeave,
    Moved,
}

impl Operation {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Reset => "reset",
            Self::Sendback => "sendback",
            Self::Review => "review",
            Self::Leave | Self::GateLeave { .. } => "gate departure",
            Self::Retire => "retire",
            Self::RebuildLeave => "rebuild departure",
            Self::ExternalLeave => "external departure",
            Self::ExcludedLeave => "excluded departure",
            Self::Moved => "moved departure",
        }
    }

    fn matches_failure(self, gate: CarGate) -> bool {
        match (self, gate) {
            (Self::Leave, CarGate::Failed(_)) => true,
            (Self::GateLeave { failure, .. }, CarGate::Failed(current)) => current == failure,
            _ => false,
        }
    }
}

fn is_deferral_or_bus(error: &Error) -> bool {
    matches!(
        error,
        Error::Bus(_) | Error::Locked(_) | Error::LeaseLost(_) | Error::Held { .. }
    )
}

fn classify_pending_error(op: Operation, pr: u64, error: &Error) -> ClassifiedError {
    match error {
        Error::Train(classified) => classified.clone(),
        Error::RateLimited(_) => {
            ClassifiedError::for_pr(op.label(), pr, "GitHub API rate limit reached")
        }
        Error::GraphqlReserve(_) => {
            ClassifiedError::for_pr(op.label(), pr, "GitHub GraphQL reserve reached")
        }
        Error::Auth(_) => ClassifiedError::for_pr(op.label(), pr, "GitHub authentication failed"),
        Error::ResponseTooLarge => {
            ClassifiedError::for_pr(op.label(), pr, "GitHub response too large")
        }
        Error::BoundedReadNotFound => {
            ClassifiedError::for_pr(op.label(), pr, "GitHub resource not found")
        }
        Error::Command { .. } => {
            ClassifiedError::for_pr(op.label(), pr, "GitHub API request failed")
        }
        Error::Response { .. } => {
            ClassifiedError::for_pr(op.label(), pr, "unexpected GitHub response")
        }
        Error::Invalid(msg) => {
            let reason = match msg.as_str() {
                "git fetch failed" => "git fetch failed",
                "git fetch timed out" => "git fetch timed out",
                "could not run git fetch" => "could not run git fetch",
                "git ls-remote failed" => "git ls-remote failed",
                "git branch write is not permitted" => "git write not permitted",
                "train reset provenance not proven" => "provenance not proven",
                "train reset refused: branch moved" => "branch moved",
                "train reset requires an open same-repository branch" => {
                    "branch not open on this repository"
                }
                "train rebuild requires controller intervention for an unproven merge" => {
                    "unproven merge"
                }
                "invalid branch name" => "invalid branch name",
                "invalid commit ID" => "invalid commit ID",
                "train heads changed before merge"
                | "train heads changed after gate"
                | "train branch moved" => "branch moved",
                "train gate changed before merge" | "train gate changed before sendback" => {
                    "gate changed"
                }
                "car ahead changed" | "car ahead changed before merge" => "car ahead changed",
                "train sendback requires one current author seat" => "author seat unavailable",
                "no independent authenticated clean receipt at original head" => {
                    "missing clean receipt"
                }
                _ => "operation failed",
            };
            ClassifiedError::for_pr(op.label(), pr, reason)
        }
        _ => ClassifiedError::for_pr(op.label(), pr, "operation failed"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Left {
    pub pr: u64,
    pub why: String,
    /// A transient gate departure carries this car's existing Ready at its exact head.
    /// Older, unclassified departures keep the newer-Ready requirement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infrastructure: Option<StandingReady>,
    pub at: String,
    /// Original head recorded by an earlier train; its new history must be checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_head: Option<String>,
    /// Exact head withdrawn by an explicit drop, even for a pristine car.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_head: Option<String>,
    /// Head that contained train merges when this car departed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contaminated_head: Option<String>,
    /// Predecessors included in that head; a predecessor already on main is safe.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contaminated_ahead: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yielded: Option<Yielded>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Yielded {
    from: String,
    base: String,
    priority_at: Option<String>,
    /// GitHub's Ready time at admission, used for a response on a different head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ready_after: Option<String>,
    #[serde(default)]
    delegated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandingReady {
    pub head: String,
    pub ready_at: String,
}

enum HistoryWait {
    Legacy(String),
    Unlanded(String),
    Unverified,
}

impl HistoryWait {
    fn message(&self) -> String {
        match self {
            Self::Legacy(sha) => {
                format!("readmission requires safe history from original head {sha} or main")
            }
            Self::Unlanded(sha) => format!(
                "waiting for predecessor {sha} to land, or a new Ready on a head without it"
            ),
            Self::Unverified => "waiting for readmission history to be verified".into(),
        }
    }
}

impl Left {
    pub(crate) fn display_reason(&self) -> String {
        hgl_ai_proto::redact::single_line(&self.why, 100)
    }

    pub(crate) fn needs_ready(
        &self,
        head: &str,
        ready: Option<chrono::DateTime<chrono::Utc>>,
    ) -> bool {
        let Some(ready) = ready else { return true };
        // A Ready on the new head may already exist when a pass reads the old
        // comment snapshot and then yields. Compare GitHub timestamps in that case.
        let cutoff = self
            .yielded
            .as_ref()
            .filter(|request| request.from != head)
            .and_then(|request| request.ready_after.as_deref())
            .unwrap_or(&self.at);
        self.infrastructure
            .as_ref()
            .is_none_or(|saved| saved.head != head)
            && crate::table::parse_time(cutoff).is_none_or(|at| ready <= at)
    }

    fn has_history(&self) -> bool {
        self.restore_head.is_some()
            || self.contaminated_head.is_some()
            || !self.contaminated_ahead.is_empty()
            || self.yielded.is_some()
    }

    async fn history_wait(
        &self,
        url: &str,
        head: &str,
        main: Option<&str>,
        token: Option<&str>,
    ) -> Option<HistoryWait> {
        if !self.has_history() {
            return None;
        }
        let Some(main) = main else {
            return Some(HistoryWait::Unverified);
        };
        match history::readmission_block(
            url,
            head,
            main,
            std::slice::from_ref(self),
            self.pr,
            token,
        )
        .await
        {
            Ok(None) => None,
            Ok(Some(sha)) if self.restore_head.as_ref() == Some(&sha) => {
                Some(HistoryWait::Legacy(sha))
            }
            Ok(Some(sha)) => Some(HistoryWait::Unlanded(sha)),
            Err(_) => Some(HistoryWait::Unverified),
        }
    }

    fn from_car(car: &Car, why: &str, at: String) -> Self {
        let built = car.head != car.own
            || car.ahead.is_some()
            || car.merge.is_some()
            || car.unproven
            || !car.tool_merges.is_empty();
        let mut ahead = car
            .tool_merges
            .iter()
            .map(|m| m.ahead.clone())
            .collect::<Vec<_>>();
        if let Some(sha) = &car.ahead
            && !ahead.contains(sha)
        {
            ahead.push(sha.clone());
        }
        Self {
            pr: car.pr,
            why: why.into(),
            infrastructure: None,
            at,
            restore_head: None,
            dropped_head: (why == "dropped").then(|| car.head.clone()),
            contaminated_head: built.then(|| car.head.clone()),
            contaminated_ahead: if built { ahead } else { Vec::new() },
            yielded: None,
        }
    }
}

/// The state and the exact revision from which it was read.
pub struct Snapshot {
    pub train: Train,
    revision: u64,
    /// True when the snapshot was read from the pre-fence legacy key `train.<repo>`
    /// because `landing.<repo>.t` has never been written yet.
    legacy: bool,
    coordinator: bool,
}

impl Snapshot {
    /// The KV revision of the authoritative train state this snapshot was read or written at.
    pub fn revision(&self) -> u64 {
        self.revision
    }
}

/// Authoritative fenced train-state key (`landing.<repo>.t`).
pub fn key(repo: &str) -> Result<String> {
    hgl_ai_proto::build::check_repo(repo)?;
    let k = crate::lock::train_key(repo);
    hgl_ai_proto::check_state_key(&k)?;
    Ok(k)
}

/// Legacy and console-mirror train-state key (`train.<repo>`).
pub fn legacy_key(repo: &str) -> Result<String> {
    hgl_ai_proto::build::check_repo(repo)?;
    let k = format!("train.{repo}");
    hgl_ai_proto::check_state_key(&k)?;
    Ok(k)
}

/// The owner-maintained order is also used by the interim landing driver.
pub async fn preferred_order(bus: &Bus, repo: &str) -> Result<Vec<u64>> {
    Ok(Preference::read(bus, repo).await?.prs)
}

pub enum OrderEdit {
    Set(Vec<u64>),
    Move { pr: u64, before: u64 },
    Remove(u64),
}

/// Build results and in-flight operations depend on every car ahead of them.
/// Only the remaining suffix can change its proposed main.
async fn reorder_waiting(
    gate: &GateAdapter<'_, impl crate::exec::Gh>,
    train: &mut Train,
    order: &[u64],
) -> Result<bool> {
    let rank = |car: &Car| priority(order, car.pr);
    if train.cars.is_sorted_by_key(rank) {
        return Ok(false);
    }
    let mut start = 0;
    for (i, car) in train.cars.iter().enumerate().rev() {
        if car.asked.is_some()
            || car.yielded_at.is_some()
            || train.pending.as_ref().is_some_and(|p| p.pr == car.pr)
            || crate::intent::record_exists(gate.bus, gate.repo, car.pr).await?
        {
            start = i + 1;
            break;
        }
    }
    if train.cars[start..].is_sorted_by_key(rank) {
        return Ok(false);
    }
    start = Box::pin(ahead::fixed_build_prefix(gate, &train.cars, start)).await?;
    let suffix = &mut train.cars[start..];
    let before: Vec<_> = suffix.iter().map(|c| c.pr).collect();
    suffix.sort_by_key(rank);
    let Some(first) = suffix
        .iter()
        .zip(before)
        .position(|(car, was)| car.pr != was)
    else {
        return Ok(false);
    };
    // Every following base may change, including a tail car still at the same
    // index. Pristine branches can go straight to the gate at their new base.
    mark_rebuild(&mut suffix[first..]);
    Ok(true)
}

/// Take the landing lock first. Keep publishers out from the first protected
/// prefix read through commit, including ordinary train reconciliation.
async fn queue_lock(bus: &Bus, repo: &str) -> Result<LandLock> {
    let queue = LandLock::acquire_named(
        bus,
        &format!("lock.gate.ahead.{repo}"),
        "train order",
        std::time::Duration::ZERO,
    )
    .await?;
    // Close delayed Ready, manual and coordinator publishes before selecting
    // a protected prefix or changing train pins.
    if let Err(e) = bus.reserve_note_position().await {
        queue.release().await;
        return Err(e.into());
    }
    Ok(queue)
}

async fn commit_queue_write(
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    queue: &LandLock,
    mut changed: Option<&mut Snapshot>,
    preference: Option<(&str, u64)>,
) -> Result<()> {
    use hgl_ai_bus::QueueWrite;
    let prepared = match changed.as_deref_mut() {
        Some(snapshot) => Some(prepare_write(bus, repo, lock, snapshot).await?),
        None => None,
    };
    let intent = match preference {
        Some((order, revision)) if prepared.is_some() => QueueWrite::Reorder {
            revision,
            order: order.to_owned(),
            prepared: None,
        },
        Some((_, revision)) => QueueWrite::Preference { revision },
        None => QueueWrite::Train,
    };
    let key = QueueWrite::key(repo);
    let marker = serde_json::to_string(&intent).expect("queue intent encodes");
    // Install the intent under the same fence as the train before checking
    // both leases. A successor can now fence even a delayed broker write.
    lock.record_write(bus, &key, Some(&marker)).await?;
    lock.confirm("train queue write").await?;
    queue.confirm("train queue write").await?;
    if let (Some(snapshot), Some((fenced, legacy, value))) = (changed, prepared) {
        commit_fenced_write(bus, lock, snapshot, &fenced, &value).await?;
        mirror_fenced_write(bus, lock, &legacy, &value).await?;
    }
    if let Some((order, revision)) = preference {
        bus.state_replace(&format!("train.order.{repo}"), order, revision)
            .await?;
    }
    lock.record_write(bus, &key, None).await
}

/// Edits share the train's lease and use CAS so stale writers cannot overwrite an edit.
pub async fn edit_order(
    gh: &impl crate::exec::Gh,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    edit: OrderEdit,
) -> Result<Vec<u64>> {
    hgl_ai_proto::build::check_repo(repo)?;
    let lock = LandLock::acquire(bus, repo, "train order", std::time::Duration::ZERO).await?;
    let result = async {
        let key = format!("train.order.{repo}");
        let (entry, revision) = bus.state_last(&key).await?;
        let mut order = match &edit {
            OrderEdit::Set(_) => Vec::new(),
            _ => match &entry {
                Some(e) => parse_order(&e.value)?,
                None => Vec::new(),
            },
        };
        let mut snapshot = read(bus, repo).await?;
        match edit {
            OrderEdit::Set(numbers) => order = numbers,
            OrderEdit::Remove(pr) => order.retain(|n| *n != pr),
            OrderEdit::Move { pr, before } => {
                if !order.contains(&pr) || !order.contains(&before) {
                    for car in &snapshot.train.cars {
                        if !order.contains(&car.pr) {
                            order.push(car.pr);
                        }
                    }
                }
                if pr == before || !order.contains(&pr) || !order.contains(&before) {
                    return Err(Error::Invalid(
                        "both PRs must be distinct and in the order or train".into(),
                    ));
                }
                order.retain(|n| *n != pr);
                let index = order
                    .iter()
                    .position(|n| *n == before)
                    .expect("checked above");
                order.insert(index, pr);
            }
        }
        let value = order
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        parse_order(&value)?;
        let gate = GateAdapter {
            gh,
            settings,
            bus,
            repo,
            url: &settings.clone_url_for(repo),
            builds: None,
        };
        // Whitespace represents an empty order without deleting the key.
        let value = if value.is_empty() { " " } else { &value };
        Box::pin(gate.reorder_locked(&lock, &mut snapshot, &order, Some((value, revision))))
            .await?;
        Ok(order)
    }
    .await;
    lock.release().await;
    result
}

/// Prune only PRs positively observed closed. The order is read and the pulls
/// fetched without a lease. With `Some(lock)` (the train pass) that lease is
/// already held and the write uses it. With `None` (the gate coordinator,
/// hgl-ai#2463) the landing lock is taken only to write, with no wait: a held
/// landing owns the order, and a revision that moved since the read is left.
pub async fn prune_order<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: Option<&LandLock>,
) -> Result<Vec<u64>> {
    if lock.is_some_and(|l| l.name() != hgl_ai_proto::land_lock_key(repo)) {
        return Err(Error::Invalid("wrong landing lock for train order".into()));
    }
    let key = format!("train.order.{repo}");
    let Some(entry) = bus.state_get(&key).await? else {
        return Ok(Vec::new());
    };
    let order = parse_order(&entry.value)?;
    let mut open = Vec::new();
    for number in &order {
        let pr = crate::gate::fetch_pr(gh, settings, repo, *number).await?;
        if pr.state == "open" && !pr.merged {
            open.push(*number);
        }
    }
    if open == order {
        return Ok(open);
    }
    let taken = if lock.is_some() {
        None
    } else {
        match LandLock::acquire(bus, repo, "gate order", std::time::Duration::ZERO).await {
            Ok(lock) => Some(lock),
            Err(Error::Locked(_)) => return Ok(order),
            Err(e) => return Err(e),
        }
    };
    let lock = lock
        .or(taken.as_ref())
        .expect("a held or taken landing lock");
    let result = async {
        // Another writer may have edited the order while the pulls were read.
        let current = bus.state_get(&key).await?;
        if current.as_ref().map(|e| e.revision) != Some(entry.revision) {
            return Ok(order.clone());
        }
        let value = open
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        let value = if value.is_empty() { " " } else { &value };
        let queue = queue_lock(bus, repo).await?;
        let written = Box::pin(commit_queue_write(
            bus,
            repo,
            lock,
            &queue,
            None,
            Some((value, entry.revision)),
        ))
        .await;
        queue.release().await;
        written.map(|()| open.clone())
    }
    .await;
    if let Some(taken) = taken {
        taken.release().await;
    }
    result
}

pub(crate) fn prioritize(candidates: &mut [crate::candidates::Candidate], order: &[u64]) {
    // Stable sort preserves Ready order for unlisted candidates.
    candidates.sort_by_key(|candidate| priority(order, candidate.number));
}

pub async fn read(bus: &Bus, repo: &str) -> Result<Snapshot> {
    Box::pin(read_inner(bus, repo)).await
}

async fn read_inner(bus: &Bus, repo: &str) -> Result<Snapshot> {
    let fenced = key(repo)?;
    let (entry, rev) = match bus.state_last(&fenced).await {
        Ok(last) => last,
        Err(hgl_ai_bus::BusError::Undecodable { .. }) => {
            return Err(Error::Invalid(
                "unreadable train state; refusing to overwrite it".into(),
            ));
        }
        Err(e) => return Err(e.into()),
    };
    if let Some(entry) = entry {
        let train = serde_json::from_str(&entry.value).map_err(|_| {
            Error::Invalid("unreadable train state; refusing to overwrite it".into())
        })?;
        return Ok(Snapshot {
            train,
            revision: entry.revision,
            legacy: false,
            coordinator: false,
        });
    }
    if rev != 0 {
        // `landing.<repo>.t` existed and was deleted/purged: do not resurrect legacy `train.<repo>`.
        return Ok(Snapshot {
            train: Train::default(),
            revision: rev,
            legacy: false,
            coordinator: false,
        });
    }
    let legacy = legacy_key(repo)?;
    let entry = match bus.state_get(&legacy).await {
        Ok(entry) => entry,
        Err(hgl_ai_bus::BusError::Undecodable { .. }) => {
            return Err(Error::Invalid(
                "unreadable train state; refusing to overwrite it".into(),
            ));
        }
        Err(e) => return Err(e.into()),
    };
    let Some(entry) = entry else {
        return Ok(Snapshot {
            train: Train::default(),
            revision: 0,
            legacy: false,
            coordinator: false,
        });
    };
    let train = serde_json::from_str(&entry.value)
        .map_err(|_| Error::Invalid("unreadable train state; refusing to overwrite it".into()))?;
    Ok(Snapshot {
        train,
        revision: entry.revision,
        legacy: true,
        coordinator: false,
    })
}

/// The step the durable state alone shows for `car`, if it has one: a pending operation,
/// a merge-only request or a rebuild needs no gate read. The same words as
/// [`crate::pipeline`]'s `judge`, so a write never regresses a row's step.
fn durable_step(pending: Option<&Pending>, car: &Car) -> Option<(&'static str, String)> {
    if let Some(p) = pending
        && p.pr == car.pr
    {
        return Some(match p.op {
            Operation::Merge => (
                "merging",
                "merging the car ahead or main into the branch".into(),
            ),
            Operation::Sendback => ("merge-only requested", "asking the author".into()),
            Operation::Review => (
                "waiting for review",
                "asking for a merge-only review".into(),
            ),
            Operation::Reset => {
                if let Some(seat) = &p.reset_asked_of {
                    (
                        "waiting for author",
                        format!(
                            "from {seat}: reset branch to {} with lease",
                            crate::short(&p.to)
                        ),
                    )
                } else if let Some(err) = &p.last_error {
                    ("rebuilding", format!("resetting the branch ({err})"))
                } else {
                    ("rebuilding", "resetting the branch".into())
                }
            }
            _ => ("blocked", "leaving the train".into()),
        });
    }
    if let Some(ahead) = &car.asked {
        return Some((
            "waiting for author",
            format!("from the author: merge {} only", crate::short(ahead)),
        ));
    }
    if car.rebuild {
        return Some(("rebuilding", "to be rebuilt on its new base".into()));
    }
    None
}

/// One car of a view being synchronised: its number, head and the step, if any, the
/// durable state alone shows.
type ShownCar = (u64, String, Option<(&'static str, String)>);

/// Keep a published view true to the durable state a write just made: a new car shows
/// `admitted`, a pending merge `merging`, a departed car's row goes. Rows the last full
/// pass computed for other steps, and for pull requests waiting to enter, stay; the
/// next full pass replaces them. No view yet (a train no pass has published for): none.
fn sync_view(train: &mut Train, repo: &str, now: &str) {
    let Some(view) = train.view.as_mut() else {
        return;
    };
    let order: Vec<u64> = train.cars.iter().map(|car| car.pr).collect();
    let steps: Vec<ShownCar> = train
        .cars
        .iter()
        .map(|car| {
            (
                car.pr,
                car.head.clone(),
                durable_step(train.pending.as_ref(), car),
            )
        })
        .collect();
    // A car row for a car the train no longer holds goes; a car with no row gets one.
    view.rows.retain(|row| !row.car || order.contains(&row.pr));
    for (pr, head, step) in steps {
        let Some(row) = view.rows.iter_mut().find(|row| row.car && row.pr == pr) else {
            let (state, why) = match step {
                Some((state, why)) => (state.into(), Some(why)),
                None => ("admitted".into(), None),
            };
            view.rows.push(crate::pipeline::Entry {
                repo: repo.into(),
                pr,
                position: 0,
                car: true,
                preference: None,
                head,
                base: None,
                tier: None,
                author: None,
                state,
                why,
                receipt: None,
                bot: None,
                builds: Vec::new(),
                since: now.into(),
                ready: None,
                gate: None,
            });
            continue;
        };
        if row.head != head {
            row.head = head;
            row.state = "entered".into();
            row.why = Some("the head moved since the train read it".into());
            row.since = now.into();
        }
        if let Some((state, why)) = step
            && (row.state != state || row.why.as_deref() != Some(why.as_str()))
        {
            row.state = state.into();
            row.why = Some(why);
            row.since = now.into();
        }
    }
    // Cars first, in train order, then the waiting rows; positions renumbered so the
    // page's proposed-main chain counts the same rows the train does.
    let mut rows = std::mem::take(&mut view.rows);
    let mut cars: Vec<crate::pipeline::Entry> = Vec::with_capacity(order.len());
    for pr in &order {
        if let Some(i) = rows.iter().position(|row| row.car && row.pr == *pr) {
            cars.push(rows.remove(i));
        }
    }
    for (i, row) in cars.iter_mut().enumerate() {
        row.position = i + 1;
    }
    for (i, row) in rows.iter_mut().enumerate() {
        row.position = cars.len() + i + 1;
    }
    cars.extend(rows);
    view.rows = cars;
}

/// Publish the pass's console view of `repo` with the train state (hgl-ai#735). The
/// caller holds the landing lock. The caller treats an error as a warning: a display
/// write must not fail or undo a landing step.
async fn publish_view<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    infos: &[crate::table::PrInfo],
) -> Result<()> {
    // The proposed main of the first car: one REST read. Without it every car's base
    // would be unknown and its step wrong, so keep the last view instead.
    let main = crate::gate::main_head(gh, settings, repo).await?;
    // The labels the pass read: its rows show the tier and a hold label without the
    // coordinator's snapshot.
    let labels = infos
        .iter()
        .filter(|info| info.row.repo == repo)
        .map(|info| (info.row.number, info.labels.clone()))
        .collect();
    let view = crate::pipeline::repo_view(
        bus,
        settings,
        repo,
        infos,
        Some(main),
        labels,
        snapshot.train.view.as_ref(),
    )
    .await?;
    let before = snapshot.train.view.clone();
    snapshot.train.view = Some(view);
    sync_view(&mut snapshot.train, repo, &hgl_ai_proto::utc_now_stamp());
    if snapshot.train.view == before {
        // Repair a missing or lagging console mirror (`train.<repo>`) if a prior pass
        // stopped between committing `landing.<repo>.t` and mirroring it.
        if !snapshot.legacy && snapshot.revision != 0 {
            let mirror = legacy_key(repo)?;
            let value = serde_json::to_string(&snapshot.train)
                .map_err(|_| Error::Invalid("cannot encode train state".into()))?;
            let current = match bus.state_get(&mirror).await {
                Ok(entry) => entry.map(|e| e.value),
                Err(hgl_ai_bus::BusError::Undecodable { .. }) => None,
                Err(e) => return Err(e.into()),
            };
            if current.as_deref() != Some(value.as_str()) {
                lock.write_under_fence(bus, &mirror, &value).await?;
            }
        }
        return Ok(());
    }
    write(bus, repo, lock, snapshot).await
}

async fn check_snapshot_current(
    bus: &Bus,
    fenced: &str,
    legacy: &str,
    snapshot: &Snapshot,
) -> Result<()> {
    let (cur, cur_rev) = bus.state_last(fenced).await?;
    if snapshot.legacy {
        if cur_rev != 0 {
            return Err(hgl_ai_bus::BusError::Conflict {
                key: fenced.to_string(),
                expected: 0,
            }
            .into());
        }
        let (_, legacy_rev) = bus.state_last(legacy).await?;
        if legacy_rev != snapshot.revision {
            return Err(hgl_ai_bus::BusError::Conflict {
                key: legacy.to_string(),
                expected: snapshot.revision,
            }
            .into());
        }
        return Ok(());
    }
    if cur_rev != snapshot.revision {
        return Err(hgl_ai_bus::BusError::Conflict {
            key: fenced.to_string(),
            expected: snapshot.revision,
        }
        .into());
    }
    if cur_rev == 0 && cur.is_none() {
        let (legacy_entry, _) = bus.state_last(legacy).await?;
        if legacy_entry.is_some() {
            return Err(hgl_ai_bus::BusError::Conflict {
                key: legacy.to_string(),
                expected: 0,
            }
            .into());
        }
    }
    Ok(())
}

pub(crate) async fn prepare_write(
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
) -> Result<(String, String, String)> {
    let expected = hgl_ai_proto::land_lock_key(repo);
    if lock.name() != expected {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    let fenced = key(repo)?;
    let legacy = legacy_key(repo)?;
    lock.confirm("train state write").await?;
    check_snapshot_current(bus, &fenced, &legacy, snapshot).await?;
    sync_view(&mut snapshot.train, repo, &hgl_ai_proto::utc_now_stamp());
    let value = serde_json::to_string(&snapshot.train)
        .map_err(|_| Error::Invalid("cannot encode train state".into()))?;
    Ok((fenced, legacy, value))
}

pub(crate) async fn commit_fenced_write(
    bus: &Bus,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    fenced: &str,
    value: &str,
) -> Result<()> {
    let next = lock.record_write_seq(bus, fenced, Some(value)).await?;
    snapshot.revision = next;
    snapshot.legacy = false;
    Ok(())
}

pub(crate) async fn mirror_fenced_write(
    bus: &Bus,
    lock: &LandLock,
    legacy: &str,
    value: &str,
) -> Result<()> {
    lock.write_under_fence(bus, legacy, value).await
}

/// Write only while the repository's landing lock is held and its fence is still current.
/// Commits `landing.<repo>.t` under the `landing.<repo>.*` fence and mirrors to
/// `train.<repo>` under the same fence for the console.
pub async fn write(bus: &Bus, repo: &str, lock: &LandLock, snapshot: &mut Snapshot) -> Result<()> {
    Box::pin(async move {
        let queue = queue_lock(bus, repo).await?;
        let result = commit_queue_write(bus, repo, lock, &queue, Some(snapshot), None).await;
        queue.release().await;
        result
    })
    .await
}

/// Adapter for the gate's admission verdict; its implementation must evaluate the
/// exact candidate head against the proposed main and reject permanent blocks.
pub trait Admission: Sync {
    fn readmission_safe(
        &self,
        left: &[Left],
        candidate: &crate::candidates::Candidate,
        main: &str,
    ) -> impl std::future::Future<Output = Result<bool>> + Send {
        let safe = !left.iter().any(|l| {
            l.pr == candidate.number
                && (l.restore_head.is_some()
                    || l.contaminated_head.is_some()
                    || !l.contaminated_ahead.is_empty()
                    || l.yielded
                        .as_ref()
                        .is_some_and(|request| request.base != main))
        });
        async move { Ok(safe) }
    }
    fn approved(
        &self,
        candidate: &crate::candidates::Candidate,
        base: &str,
    ) -> impl std::future::Future<Output = Result<bool>> + Send;
}

/// The gate used for admission and existing cars. It may request local builds.
pub struct GateAdapter<'a, G> {
    pub gh: &'a G,
    pub settings: &'a crate::Settings,
    pub bus: &'a Bus,
    pub repo: &'a str,
    pub url: &'a str,
    pub builds: Option<(&'a crate::gate::GateBuilds, &'a LandLock)>,
}

#[derive(Clone, Copy)]
pub(crate) struct BuildPosition<'a> {
    pub base: &'a str,
    url: &'a str,
    prefix: Option<ahead::Prefix<'a>>,
    synthetic: bool,
}

impl<'a> BuildPosition<'a> {
    #[cfg(all(test, feature = "integration-tests"))]
    pub(crate) fn synthetic(base: &'a str, url: &'a str) -> Self {
        Self {
            base,
            url,
            prefix: None,
            synthetic: true,
        }
    }
}

impl crate::gate::Position for BuildPosition<'_> {
    fn base(&self) -> Option<&str> {
        Some(self.base)
    }

    fn projected_url(&self) -> Option<&str> {
        self.synthetic.then_some(self.url)
    }

    /// Keep the projected base discoverable if dispatch takes the last slot
    /// and the process stops before recording the final gate result.
    async fn record_prefix(
        self,
        bus: &Bus,
        repo: &str,
        lock: &LandLock,
        pr: u64,
        outcome: &crate::gate::Outcome,
        branch: &str,
    ) -> Result<()> {
        if let Some(prefix) = self.prefix {
            crate::pipeline::record(
                bus,
                repo,
                lock,
                pr,
                self.base,
                outcome,
                branch,
                Some(prefix.key()),
            )
            .await?;
        }
        Ok(())
    }

    async fn still_current(
        self,
        forge: &impl crate::forge::Forge,
        repo: &str,
        main: &str,
    ) -> Result<bool> {
        if let Some(prefix) = self.prefix {
            return prefix.current(forge, repo, main).await;
        }
        Ok(true)
    }

    async fn conflicts(self, git_read_token: Option<&str>, head: &str) -> Result<bool> {
        Ok(matches!(
            history::predict_with_token(self.url, head, self.base, git_read_token).await?,
            history::Prediction::Conflict(_)
        ))
    }
}

impl<G: crate::exec::Gh> GateAdapter<'_, G> {
    async fn reorder_locked(
        &self,
        lock: &LandLock,
        snapshot: &mut Snapshot,
        order: &[u64],
        edit: Option<(&str, u64)>,
    ) -> Result<()> {
        let (bus, repo) = (self.bus, self.repo);
        if edit.is_none()
            && snapshot
                .train
                .cars
                .is_sorted_by_key(|car| priority(order, car.pr))
        {
            return Ok(());
        }
        let queue = queue_lock(bus, repo).await?;
        let result = async {
            check_snapshot_current(bus, &key(repo)?, &legacy_key(repo)?, snapshot).await?;
            if let Some((_, revision)) = edit {
                if bus.state_last(&format!("train.order.{repo}")).await?.1 != revision {
                    return Err(Error::Locked(format!("{repo}: order changed before edit")));
                }
            } else if preferred_order(bus, repo).await? != order {
                return Err(Error::Locked(format!(
                    "{repo}: order changed before reconciliation"
                )));
            }
            let changed = reorder_waiting(self, &mut snapshot.train, order).await?;
            if changed || edit.is_some() {
                Box::pin(commit_queue_write(
                    bus,
                    repo,
                    lock,
                    &queue,
                    changed.then_some(snapshot),
                    edit,
                ))
                .await?;
            }
            Ok(())
        }
        .await;
        queue.release().await;
        result
    }

    async fn evaluate(&self, number: u64, head: &str, base: &str) -> Result<crate::gate::Outcome> {
        // The separate capacity-limited pass owns follower requests. Admission
        // can see an unstacked predecessor whose head alone omits earlier cars.
        let mut request = self.builds;
        if request.is_some()
            && read(self.bus, self.repo)
                .await?
                .train
                .cars
                .first()
                .is_some_and(|car| car.pr != number)
        {
            request = None;
        }
        Box::pin(self.evaluate_position(
            number,
            head,
            BuildPosition {
                base,
                url: self.url,
                prefix: None,
                synthetic: false,
            },
            request,
        ))
        .await
    }

    async fn evaluate_position(
        &self,
        number: u64,
        head: &str,
        position: BuildPosition<'_>,
        request: Option<(&crate::gate::GateBuilds, &LandLock)>,
    ) -> Result<crate::gate::Outcome> {
        let pr = crate::gate::fetch_pr(self.gh, self.settings, self.repo, number).await?;
        let branch = pr.branch.clone();
        // Keep the gate's large future off the train driver's worker stack.
        let outcome = Box::pin(crate::gate::evaluate_train(
            self.gh,
            self.settings,
            self.bus,
            self.repo,
            number,
            head,
            pr,
            position,
            request,
        ))
        .await?;
        // Only an acting pass holds the lock and keeps what the gate said, for the page.
        if let Some((_, lock)) = self.builds
            && outcome.head() == head
            && crate::pipeline::record(
                self.bus,
                self.repo,
                lock,
                number,
                position.base,
                &outcome,
                &branch,
                position.prefix.map(|p| p.key()),
            )
            .await
            .is_err()
        {
            tracing::warn!("keeping the gate result of {}#{number}", self.repo);
        }
        Ok(outcome)
    }

    async fn admission(
        &self,
        candidate: &crate::candidates::Candidate,
        base: &str,
    ) -> Result<Option<crate::gate::Outcome>> {
        let position = BuildPosition {
            base,
            url: self.url,
            prefix: None,
            synthetic: false,
        };
        // Run the read-only gate before auto_land_block so unresolved/unreviewed
        // candidates never pay tier/risk-high label/event reads, and never request
        // builds until auto_land_block has cleared.
        let outcome =
            Box::pin(self.evaluate_position(candidate.number, &candidate.head, position, None))
                .await?;
        if !admits(&outcome) {
            return Ok(None);
        }
        if !matches!(
            crate::tier::auto_land_block(
                self.gh,
                self.settings,
                self.repo,
                candidate.number,
                &candidate.head,
                Some(self.bus),
                None,
            )
            .await,
            Ok(None)
        ) {
            return Ok(None);
        }
        let outcome = if outcome.waiting_for_verdict
            && self.builds.is_some()
            && !read(self.bus, self.repo)
                .await?
                .train
                .cars
                .first()
                .is_some_and(|car| car.pr != candidate.number)
        {
            self.evaluate(candidate.number, &candidate.head, base)
                .await?
        } else {
            outcome
        };
        Ok(admits(&outcome).then_some(outcome))
    }
}

fn admits(outcome: &crate::gate::Outcome) -> bool {
    outcome.approved()
        && !matches!(
            outcome.kind(),
            crate::gate::Kind::Blocked | crate::gate::Kind::Hold
        )
}

impl<G: crate::exec::Gh> Admission for GateAdapter<'_, G> {
    async fn readmission_safe(
        &self,
        left: &[Left],
        candidate: &crate::candidates::Candidate,
        main: &str,
    ) -> Result<bool> {
        history::readmission_safe(
            self.url,
            &candidate.head,
            main,
            left,
            candidate.number,
            self.gh.git_read_token(),
        )
        .await
    }
    async fn approved(&self, candidate: &crate::candidates::Candidate, base: &str) -> Result<bool> {
        Ok(self.admission(candidate, base).await?.is_some())
    }
}

fn car_gate(outcome: crate::gate::Outcome) -> CarGate {
    use crate::gate::Kind;
    match outcome.kind() {
        Kind::Conflict | Kind::Behind | Kind::WouldUpdate if outcome.approved() => {
            CarGate::Position
        }
        Kind::Blocked if !outcome.retry => CarGate::Failed(outcome.failure),
        Kind::WouldMerge if outcome.approved() => CarGate::Ready,
        Kind::Wait if outcome.waiting_for_verdict => CarGate::BuildWait,
        _ => CarGate::Wait,
    }
}

impl<G: crate::exec::Gh> Inspect for GateAdapter<'_, G> {
    async fn auto_land_block(&self, car: &Car) -> Result<Option<String>> {
        crate::tier::auto_land_block(
            self.gh,
            self.settings,
            self.repo,
            car.pr,
            &car.head,
            Some(self.bus),
            None,
        )
        .await
    }
    async fn inspect(&self, car: &Car, base: &str) -> Result<CarGate> {
        Ok(car_gate(self.evaluate(car.pr, &car.head, base).await?))
    }

    async fn receipt_carries(&self, car: &Car, ahead: &str) -> Result<bool> {
        crate::gate::has_carried_receipt(
            self.gh,
            self.settings,
            self.bus,
            self.repo,
            car.pr,
            &car.head,
            ahead,
        )
        .await
    }
}

/// Read and validate a predecessor before using it as a build or merge base.
async fn predecessor_head<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    repo: &str,
    prior: &Car,
) -> Result<Option<String>> {
    let forge = crate::forge::for_repo(gh, settings, repo)?;
    predecessor_head_with_forge(&forge, repo, prior).await
}

async fn predecessor_head_with_forge<F: crate::forge::Forge>(
    forge: &F,
    repo: &str,
    prior: &Car,
) -> Result<Option<String>> {
    let pr = forge.fetch_pr(repo, prior.pr).await?;
    Ok((pr.state == "open"
        && !pr.draft
        && !pr.merged
        && pr.base == "main"
        && pr.head == prior.head)
        .then_some(pr.head))
}

async fn proposed_main<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    repo: &str,
    prior: Option<&Car>,
    main: &str,
) -> Result<Option<String>> {
    match prior {
        Some(prior) => predecessor_head(gh, settings, repo, prior).await,
        None => Ok(Some(main.to_owned())),
    }
}

async fn position_is_current<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    repo: &str,
    prior: Option<&Car>,
    main: &str,
    base: &str,
) -> Result<bool> {
    Ok(crate::gate::main_head(gh, settings, repo).await? == main
        && proposed_main(gh, settings, repo, prior, main)
            .await?
            .as_deref()
            == Some(base))
}

/// Recognize an exact requested predecessor that is still the car's train base,
/// including after the predecessor lands or the author's Ready has been adopted.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn requested_merge_base(
    gh: &impl crate::exec::Gh,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    pr: u64,
    prior: &str,
    head: &str,
    base: &str,
    main: &str,
) -> Result<bool> {
    let train = read(bus, repo).await?.train;
    if let Some((index, car)) = train.cars.iter().enumerate().find(|(_, car)| car.pr == pr) {
        if car.rebuild
            || !((car.head == prior && car.asked.as_deref() == Some(base))
                || (car.head == head
                    && car.merge == Some(MergeKind::Author)
                    && car.ahead.as_deref() == Some(base)))
        {
            return Ok(false);
        }
        if let Some(index) = index.checked_sub(1) {
            let previous = &train.cars[index];
            if previous.head != base {
                return Ok(false);
            }
            let current = crate::gate::fetch_pr(gh, settings, repo, previous.pr)
                .await
                .map_err(crate::redacted_gh_error(
                    "checking the requested train predecessor",
                ))?;
            if current.head != base || current.draft || current.base != "main" {
                return Ok(false);
            }
            if current.state == "open" && !current.merged {
                return Ok(true);
            }
            if !current.merged {
                return Ok(false);
            }
        }
    } else if !train.left.iter().any(|left| {
        left.pr == pr
            && left
                .yielded
                .as_ref()
                .is_some_and(|request| request.from == prior && request.base == base)
    }) {
        return Ok(false);
    }
    crate::forge::for_repo(gh, settings, repo)?
        .is_ancestor(repo, base, main)
        .await
        .map_err(crate::redacted_gh_error(
            "checking the landed train predecessor",
        ))
}

/// Transient gate departures may reuse a standing Ready.
pub(crate) fn ready_after_departure(
    left: &[Left],
    candidate: &crate::candidates::Candidate,
) -> bool {
    left.iter()
        .filter(|left| left.pr == candidate.number)
        .all(|left| !left.needs_ready(&candidate.head, Some(candidate.ready_at)))
}

async fn same_repo_pr<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    repo: &str,
    pr: u64,
) -> Result<Option<crate::gate::Pr>> {
    let parsed = crate::gate::fetch_pr(gh, settings, repo, pr).await?;
    Ok(parsed.head_is_on(&settings.full(repo)).then_some(parsed))
}

fn yielded_for(left: &[Left], pr: u64) -> Option<&Yielded> {
    left.iter()
        .rev()
        .find(|left| left.pr == pr)?
        .yielded
        .as_ref()
}

fn admission_index(cars: &[Car], pr: u64, request: Option<&Yielded>) -> usize {
    match request.and_then(|request| request.priority_at.as_ref()) {
        None => cars.len(),
        Some(priority_at) => cars.partition_point(|car| {
            car.yielded_at
                .as_ref()
                .is_some_and(|at| (at, car.pr) < (priority_at, pr))
        }),
    }
}

/// Append ordinary Ready candidates. A yielded front car returns ahead of
/// ordinary admissions, in its original order relative to other returned cars.
#[allow(clippy::too_many_arguments)]
pub async fn admit<G: crate::exec::Gh, A: Admission>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    candidates: &[crate::candidates::Candidate],
    gate: &A,
    dry_run: bool,
) -> Result<Vec<u64>> {
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    admit_candidates(
        gh,
        settings,
        bus,
        repo,
        (!dry_run).then_some(lock),
        snapshot,
        candidates,
        gate,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn admit_candidates<G: crate::exec::Gh, A: Admission>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: Option<&LandLock>,
    snapshot: &mut Snapshot,
    candidates: &[crate::candidates::Candidate],
    gate: &A,
) -> Result<Vec<u64>> {
    key(repo)?;
    if snapshot.train.pending.is_some() {
        return Err(Error::Invalid(
            "settle the pending train operation before admission".into(),
        ));
    }
    let mut added = Vec::new();
    let mut dry_run_tail: Option<&str> = None;
    let mut main_sha: Option<String> = None;
    for candidate in candidates.iter().filter(|c| c.repo == repo) {
        if !ready_after_departure(&snapshot.train.left, candidate)
            || snapshot.train.cars.iter().any(|c| c.pr == candidate.number)
            || added.contains(&candidate.number)
        {
            continue;
        }
        hgl_ai_proto::check_head(&candidate.head)
            .map_err(|_| Error::Invalid("invalid commit ID".into()))?;
        let Some(pr) = same_repo_pr(gh, settings, repo, candidate.number).await? else {
            continue;
        };
        if pr.state != "open" || pr.draft || pr.merged || pr.head != candidate.head {
            continue;
        }
        let main = match &main_sha {
            Some(sha) => sha.clone(),
            None => {
                let sha = crate::gate::main_head(gh, settings, repo).await?;
                main_sha = Some(sha.clone());
                sha
            }
        };
        let request = yielded_for(&snapshot.train.left, candidate.number);
        if request.is_some_and(|request| {
            request.from == candidate.head && (request.delegated || request.base == main)
        }) {
            // The same conflicting head would reissue a live merge request.
            continue;
        }
        if !matches!(
            gate.readmission_safe(&snapshot.train.left, candidate, &main)
                .await,
            Ok(true)
        ) {
            continue;
        }
        let index = admission_index(&snapshot.train.cars, candidate.number, request);
        if snapshot.train.cars[index..]
            .iter()
            .any(|car| car.asked.is_some())
        {
            // A position change would invalidate requests already delivered to writers.
            continue;
        }
        if request.is_some()
            && let Some(front) = snapshot.train.cars.first()
            && crate::intent::record_exists(bus, repo, front.pr).await?
        {
            continue;
        }
        let prior = index.checked_sub(1).map(|i| &snapshot.train.cars[i]);
        let Some(base) = proposed_main(gh, settings, repo, prior, &main).await? else {
            if request.is_some() {
                continue;
            }
            break;
        };
        let build_base = if request.is_some() {
            &base
        } else {
            dry_run_tail.unwrap_or(&base)
        };
        if !gate.approved(candidate, build_base).await? {
            continue;
        }
        if !position_is_current(gh, settings, repo, prior, &main, &base).await? {
            continue;
        }
        let Some(latest) = same_repo_pr(gh, settings, repo, candidate.number).await? else {
            continue;
        };
        if latest.state != "open"
            || latest.draft
            || latest.merged
            || latest.head != candidate.head
            || latest.base != "main"
        {
            continue;
        }
        added.push(candidate.number);
        if let Some(lock) = lock {
            let yielded_at = request.and_then(|request| request.priority_at.clone());
            snapshot
                .train
                .left
                .retain(|left| left.pr != candidate.number);
            mark_rebuild(&mut snapshot.train.cars[index..]);
            snapshot.train.cars.insert(
                index,
                Car {
                    pr: candidate.number,
                    own: candidate.head.clone(),
                    ready_at: candidate.ready_at.to_rfc3339(),
                    head: candidate.head.clone(),
                    ahead: None,
                    merge: None,
                    asked: None,
                    asked_at: None,
                    waiting_on: None,
                    delegated: false,
                    yielded_at,
                    review_asked: None,
                    rebuild: false,
                    unproven: false,
                    tool_merges: vec![],
                },
            );
            write(bus, repo, lock, snapshot).await?;
        } else if index == snapshot.train.cars.len() {
            dry_run_tail = Some(&candidate.head);
        }
    }
    Ok(added)
}

fn mark_rebuild(cars: &mut [Car]) {
    for car in cars {
        car.rebuild |= car.head != car.own
            || car.ahead.is_some()
            || car.merge.is_some()
            || car.unproven
            || !car.tool_merges.is_empty();
    }
}

/// Build one car, saving a pending intent before the merge and recording the API's
/// returned SHA before adopting it. An ambiguous recovered merge is never considered
/// tool-owned and therefore cannot later be force-reset by this train.
#[allow(clippy::too_many_arguments)]
pub async fn merge_car<G: crate::exec::Gh, I: Inspect>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    ahead: &str,
    url: &str,
    dry_run: bool,
    inspector: &I,
) -> Result<history::Prediction> {
    use crate::gate;
    key(repo)?;
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    let car = snapshot
        .train
        .cars
        .get(index)
        .cloned()
        .ok_or_else(|| Error::Invalid("train car missing".into()))?;
    check_removal(bus, repo, car.pr, lock).await?;
    if car.rebuild {
        return Err(Error::Invalid("train car requires rebuild".into()));
    }
    hgl_ai_proto::check_head(&car.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    hgl_ai_proto::check_head(ahead).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    if snapshot.train.pending.is_some() {
        return Err(Error::Invalid(
            "settle the pending train operation before merging".into(),
        ));
    }
    let actual = if index == 0 {
        gate::main_head(gh, settings, repo).await?
    } else {
        let prior = &snapshot.train.cars[index - 1];
        let p = gate::fetch_pr(gh, settings, repo, prior.pr).await?;
        if p.state != "open" || p.draft || p.head != prior.head {
            return Err(Error::Invalid("car ahead changed".into()));
        }
        p.head
    };
    if actual != ahead {
        return Err(Error::Invalid("car ahead changed".into()));
    }
    let prediction = history::predict_position(url, &car.head, ahead, gh.git_read_token()).await?;
    let history::Prediction::Clean(tree) = &prediction else {
        return Ok(prediction);
    };
    let pr = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    if !pr.head_is_on(&settings.full(repo)) {
        return Err(Error::Invalid(
            "train merge requires an open same-repository branch".into(),
        ));
    }
    if pr.head != car.head {
        return Err(Error::Invalid("train branch moved".into()));
    }
    if pr.merged || pr.state != "open" || pr.draft {
        return Err(Error::Invalid("train merge requires an open branch".into()));
    }
    if dry_run {
        return Ok(prediction);
    }
    snapshot.train.pending = Some(Pending {
        op: Operation::Merge,
        pr: car.pr,
        from: car.head.clone(),
        to: ahead.to_string(),
        notes: vec![],
        result: None,
        tree: Some(tree.clone()),
        at: Some(hgl_ai_proto::utc_now_stamp()),
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    });
    write(bus, repo, lock, snapshot).await?;
    // GitHub's merge API has no expected-head parameter: check immediately before
    // calling and verify both parents and the tree after it returns.
    let latest = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    let current_ahead = if index == 0 {
        gate::main_head(gh, settings, repo).await?
    } else {
        gate::fetch_pr(gh, settings, repo, snapshot.train.cars[index - 1].pr)
            .await?
            .head
    };
    if latest.head != car.head
        || latest.branch != pr.branch
        || latest.state != "open"
        || latest.draft
        || current_ahead != ahead
    {
        return Err(Error::Invalid("train heads changed before merge".into()));
    }
    // Re-evaluate all gate facts at the exact head and main before the POST.
    let gate_main = gate::main_head(gh, settings, repo).await?;
    if !matches!(
        inspector.inspect(&car, ahead).await?,
        CarGate::Ready | CarGate::Position
    ) {
        return Err(Error::Invalid("train gate changed before merge".into()));
    }
    let after_gate = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    let ahead_after_gate = if index == 0 {
        gate::main_head(gh, settings, repo).await?
    } else {
        gate::fetch_pr(gh, settings, repo, snapshot.train.cars[index - 1].pr)
            .await?
            .head
    };
    if after_gate.head != car.head
        || after_gate.state != "open"
        || after_gate.draft
        || ahead_after_gate != ahead
        || gate::main_head(gh, settings, repo).await? != gate_main
    {
        return Err(Error::Invalid("train heads changed after gate".into()));
    }
    if index > 0 {
        let prior = &snapshot.train.cars[index - 1];
        if prior.rebuild {
            return Err(Error::Invalid("car ahead requires rebuild".into()));
        }
        let previous = gate::fetch_pr(gh, settings, repo, prior.pr).await?;
        let remote = history::branch_head(url, &previous.branch, gh.git_read_token()).await?;
        if previous.state != "open"
            || previous.draft
            || previous.merged
            || previous.head != prior.head
            || remote.as_deref() != Some(prior.head.as_str())
        {
            return Err(Error::Invalid("car ahead changed before merge".into()));
        }
    }
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train merge").await?;
    let merged = crate::forge::for_repo(gh, settings, repo)?
        .merge_into_branch(
            repo,
            &crate::forge::BranchMerge {
                branch: pr.branch.clone(),
                expected_head: car.head.clone(),
                commit: ahead.to_string(),
                message: format!("Train merge for #{} (own {})", car.pr, car.own),
            },
            &crate::forge::Fence::new(crate::guard::Guard::new(Some(bus), Some(lock))),
        )
        .await?;
    let refused = matches!(merged, crate::forge::BranchMergeOutcome::Refused);
    let result = match merged {
        crate::forge::BranchMergeOutcome::Merged { commit } => Some(commit),
        crate::forge::BranchMergeOutcome::Refused => None,
        crate::forge::BranchMergeOutcome::Moved => {
            return Err(Error::Invalid("train heads changed before merge".into()));
        }
    };
    let pending = snapshot.train.pending.as_mut().expect("intent recorded");
    pending.result = result;
    pending.refused = refused;
    write(bus, repo, lock, snapshot).await?;
    Ok(prediction)
}

fn pending_alert_id(repo: &str, pending: &Pending) -> String {
    use sha2::{Digest, Sha256};
    let key = format!(
        "{repo}#{} {} {} {}",
        pending.pr,
        pending.op.label(),
        pending.from,
        pending.to
    );
    format!("train-pending-fail-{:x}", Sha256::digest(key))
}

fn reset_request_id(
    repo: &str,
    pr: u64,
    from: &str,
    to: &str,
    seat: &hgl_ai_proto::Seat,
) -> String {
    use sha2::{Digest, Sha256};
    let key = format!("{repo}#{pr} {from} {to} {seat}");
    format!("train-reset-ask-{:x}", Sha256::digest(key))
}

fn branch_safe_for_command(branch: &str) -> bool {
    hgl_ai_proto::check_branch(branch).is_ok()
        && !crate::precheck::sensitive(branch)
        && !branch.chars().any(|c| "'\"`$;&|<>(){}".contains(c))
}

#[allow(clippy::too_many_arguments)]
async fn ask_author_for_reset<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    pending: &Pending,
    pr_opt: Option<&crate::gate::Pr>,
    classified: &ClassifiedError,
    coordinator: bool,
) -> Result<Option<hgl_ai_proto::Seat>> {
    let fetched;
    let pr = match pr_opt {
        Some(pr) => pr,
        None => {
            let Ok(parsed) = crate::gate::fetch_pr(gh, settings, repo, pending.pr).await else {
                return Ok(None);
            };
            if !parsed.head_is_on(&settings.full(repo)) {
                return Ok(None);
            }
            fetched = parsed;
            &fetched
        }
    };
    if pr.state != "open" || pr.draft || pr.merged || pr.head != pending.from {
        return Ok(None);
    }
    if !pr.head_is_on(&settings.full(repo)) {
        return Ok(None);
    }
    let trees = bus.trees().await?;
    let issue = crate::state::pr_task(
        &trees,
        repo,
        &pr.branch,
        pending.pr,
        &settings.branch_prefix,
    );
    let seat = if let Some(tree) = crate::state::current_implementor(&trees, repo, issue) {
        tree.seat.clone()
    } else if hold_now(bus).await?.is_none() {
        match crate::land::author_seats(
            gh,
            settings,
            bus,
            &trees,
            repo,
            &pr.branch,
            pending.pr,
            Some(issue),
            true,
        )
        .await
        {
            Ok(seats) => {
                let [seat] = seats.as_slice() else {
                    return Ok(None);
                };
                seat.clone()
            }
            Err(_) => return Ok(None),
        }
    } else {
        return Ok(None);
    };
    let id = reset_request_id(repo, pending.pr, &pending.from, &pending.to, &seat);
    if bus.retained_note(Some(&seat), 1, &id).await?.is_none() {
        let sender = if coordinator {
            &settings.coord_seat
        } else {
            &settings.controller
        };
        let sender_tag = if coordinator {
            settings.coord_seat.as_str()
        } else {
            settings.controller_runtime.as_str()
        };
        let safe_branch = branch_safe_for_command(&pr.branch);
        let body = if safe_branch {
            format!(
                "[{sender_tag}] Train reset needed for {repo}#{}: {classified}.\n\n\
                 The train could not reset `{}` from `{}` back to `{}` after {} consecutive failures.\n\
                 If the remote branch is still at `{}`, reset it with an exact lease and do not send a new Ready:\n\n\
                     git fetch origin {}\n\
                     git push --force-with-lease=refs/heads/{}:{} origin {}:refs/heads/{}\n\n\
                 Once the branch is at `{}`, the train will recover automatically.\n",
                pending.pr,
                pr.branch,
                pending.from,
                pending.to,
                pending.failures,
                pending.from,
                pending.to,
                pr.branch,
                pending.from,
                pending.to,
                pr.branch,
                pending.to,
            )
        } else {
            format!(
                "[{sender_tag}] Train reset needed for {repo}#{}: {classified}.\n\n\
                 The train could not reset the PR branch from `{}` back to `{}` after {} consecutive failures.\n\
                 If the remote branch is still at `{}`, reset it back to `{}` with `--force-with-lease` on `{}` and do not send a new Ready.\n\
                 Once the branch is at `{}`, the train will recover automatically.\n",
                pending.pr,
                pending.from,
                pending.to,
                pending.failures,
                pending.from,
                pending.to,
                pending.from,
                pending.to,
            )
        };
        let mut note =
            hgl_ai_proto::Note::new(sender.clone(), seat.clone(), hgl_ai_proto::Kind::Note, body);
        note.repo = Some(repo.to_owned());
        note.issue = issue;
        note.head = Some(pending.from.clone());
        lock.confirm("train reset assistance note").await?;
        bus.send_with_id(&note, &id).await?;
    }
    Ok(Some(seat))
}

async fn alert_pending_failure(
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    pending: &Pending,
    classified: &ClassifiedError,
    coordinator: bool,
) -> Result<()> {
    let id = pending_alert_id(repo, pending);
    if bus
        .retained_note(Some(&settings.controller), 1, &id)
        .await?
        .is_some()
    {
        return Ok(());
    }
    let sender = if coordinator {
        &settings.coord_seat
    } else {
        &settings.controller
    };
    let sender_tag = if coordinator {
        settings.coord_seat.as_str()
    } else {
        settings.controller_runtime.as_str()
    };
    let recovery = match (&pending.reset_asked_of, pending.op) {
        (Some(seat), Operation::Reset) => format!(
            " Asked {seat} to reset the branch to {} with lease {}.",
            pending.to, pending.from
        ),
        (None, Operation::Reset) => format!(
            " No single author seat found; reset the branch to {} with lease {} or check push access.",
            pending.to, pending.from
        ),
        _ => String::new(),
    };
    let mut note = hgl_ai_proto::Note::new(
        sender.clone(),
        settings.controller.clone(),
        hgl_ai_proto::Kind::Note,
        format!(
            "[{sender_tag}] Train: {repo}#{} pending {} failed {} consecutive times: {classified}.{recovery}",
            pending.pr,
            pending.op.label(),
            pending.failures
        ),
    );
    note.repo = Some(repo.to_owned());
    note.issue = pending.pr;
    note.head = Some(pending.from.clone());
    lock.confirm("train pending failure alert").await?;
    bus.send_with_id(&note, &id).await?;
    Ok(())
}

/// Record a non-deferral failure on the active pending operation in durable train state
/// (mirrored to `train.<repo>`), alert the controller after `PENDING_ALERT_THRESHOLD`
/// consecutive failures, and for a failing reset ask the author seat to reset with a lease.
#[allow(clippy::too_many_arguments)]
async fn record_pending_failure<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    pr_opt: Option<&crate::gate::Pr>,
    error: Error,
) -> Error {
    if is_deferral_or_bus(&error) {
        return error;
    }
    let Some(pending) = snapshot.train.pending.as_mut() else {
        return error;
    };
    let classified = classify_pending_error(pending.op, pending.pr, &error);
    pending.failures = pending.failures.saturating_add(1);
    pending.last_error = Some(classified.to_string());
    pending.last_error_at = Some(hgl_ai_proto::utc_now_stamp());
    let pending_copy = pending.clone();
    if pending_copy.failures >= PENDING_ALERT_THRESHOLD {
        if pending_copy.op == Operation::Reset && pending_copy.reset_asked_of.is_none() {
            match ask_author_for_reset(
                gh,
                settings,
                bus,
                repo,
                lock,
                &pending_copy,
                pr_opt,
                &classified,
                snapshot.coordinator,
            )
            .await
            {
                Ok(Some(seat)) => {
                    if let Some(p) = snapshot.train.pending.as_mut() {
                        p.reset_asked_of = Some(seat);
                    }
                }
                Ok(None) => {}
                Err(e) if is_deferral_or_bus(&e) => return e,
                Err(_) => {}
            }
        }
        let updated_copy = snapshot
            .train
            .pending
            .as_ref()
            .expect("pending still present")
            .clone();
        if !updated_copy.alerted {
            match alert_pending_failure(
                settings,
                bus,
                repo,
                lock,
                &updated_copy,
                &classified,
                snapshot.coordinator,
            )
            .await
            {
                Ok(()) => {
                    if let Some(p) = snapshot.train.pending.as_mut() {
                        p.alerted = true;
                    }
                }
                Err(e) if is_deferral_or_bus(&e) => return e,
                Err(_) => {}
            }
        }
    }
    if let Err(write_err) = write(bus, repo, lock, snapshot).await {
        return write_err;
    }
    Error::Train(classified)
}

/// Reset a car whose predecessor left. The saved intent survives a crash before or
/// after the leased push; only a branch still at `from` can be rewritten.
#[allow(clippy::too_many_arguments)]
pub async fn rebuild_reset<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    url: &str,
) -> Result<()> {
    rebuild_reset_with_scratch(gh, settings, bus, repo, lock, snapshot, index, url, None).await
}

#[allow(clippy::too_many_arguments)]
async fn rebuild_reset_with_scratch<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    url: &str,
    scratch: Option<tempfile::TempDir>,
) -> Result<()> {
    let mut failed_pr = None;
    match rebuild_reset_inner(
        gh,
        settings,
        bus,
        repo,
        lock,
        snapshot,
        index,
        url,
        scratch,
        &mut failed_pr,
    )
    .await
    {
        Ok(()) => Ok(()),
        Err(error) => Err(record_pending_failure(
            gh,
            settings,
            bus,
            repo,
            lock,
            snapshot,
            failed_pr.as_ref(),
            error,
        )
        .await),
    }
}

#[allow(clippy::too_many_arguments)]
async fn rebuild_reset_inner<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    url: &str,
    scratch: Option<tempfile::TempDir>,
    failed_pr: &mut Option<crate::gate::Pr>,
) -> Result<()> {
    use crate::gate;
    key(repo)?;
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    let car = snapshot
        .train
        .cars
        .get(index)
        .cloned()
        .ok_or_else(|| Error::Invalid("train car missing".into()))?;
    check_removal(bus, repo, car.pr, lock).await?;
    if !car.rebuild {
        return Err(Error::Invalid("train car does not require rebuild".into()));
    }
    if snapshot.train.pending.as_ref().is_some_and(|p| {
        p.op != Operation::Reset || p.pr != car.pr || p.from != car.head || p.to != car.own
    }) {
        return Err(Error::Invalid("another train operation is pending".into()));
    }
    let pr = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    *failed_pr = Some(pr.clone());
    if !pr.head_is_on(&settings.full(repo)) || pr.state != "open" || pr.draft || pr.merged {
        return Err(Error::Train(ClassifiedError::for_pr(
            "reset",
            car.pr,
            "branch not open on this repository",
        )));
    }
    if pr.head == car.own && snapshot.train.pending.is_some() {
        let saved = &mut snapshot.train.cars[index];
        saved.head = car.own;
        saved.ahead = None;
        saved.merge = None;
        saved.asked = None;
        saved.asked_at = None;
        saved.waiting_on = None;
        saved.delegated = false;
        saved.review_asked = None;
        saved.rebuild = false;
        saved.tool_merges.clear();
        snapshot.train.pending = None;
        write(bus, repo, lock, snapshot).await?;
        return Ok(());
    }
    if pr.head != car.head {
        return Err(Error::Train(ClassifiedError::for_pr(
            "reset",
            car.pr,
            "branch moved",
        )));
    }
    if snapshot
        .train
        .pending
        .as_ref()
        .is_some_and(|p| p.reset_asked_of.is_some())
    {
        // Author seat was already asked to reset with a lease; wait for read-back of `car.own`.
        return Ok(());
    }
    if car.unproven {
        return Err(Error::Train(ClassifiedError::for_pr(
            "reset",
            car.pr,
            "unproven merge",
        )));
    }
    let dir = match scratch {
        Some(dir) => dir,
        None => match history::fetch_and_prove_reset(
            url,
            &car.own,
            &car.head,
            &car.tool_merges,
            gh.git_read_token(),
        )
        .await?
        {
            Some(dir) => dir,
            None => {
                return Err(Error::Train(ClassifiedError::for_pr(
                    "reset",
                    car.pr,
                    "provenance not proven",
                )));
            }
        },
    };
    if snapshot.train.pending.is_none() {
        snapshot.train.pending = Some(Pending {
            op: Operation::Reset,
            pr: car.pr,
            from: car.head.clone(),
            to: car.own.clone(),
            notes: vec![],
            result: None,
            tree: None,
            at: None,
            refused: false,
            failures: 0,
            last_error: None,
            last_error_at: None,
            alerted: false,
            reset_asked_of: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train branch reset").await?;
    // As the repository provider's writer, the principal of the train's API writes.
    let token = crate::forge::push_credential(gh, settings, repo, url).map_err(|e| match e {
        e @ Error::Unsupported(_) => e,
        _ => Error::Train(ClassifiedError::for_pr(
            "reset",
            car.pr,
            "git write not permitted",
        )),
    })?;
    history::push_reset_from_dir(
        dir.path(),
        url,
        &pr.branch,
        &car.head,
        &car.own,
        Some(car.pr),
        Some((bus, lock)),
        token.as_deref(),
    )
    .await?;
    // On the next pass read GitHub back before clearing the intent.
    Ok(())
}

/// Send one merge-only request. The note envelopes are saved before the GitHub
/// comment so retries retain the same message IDs.
#[allow(clippy::too_many_arguments)]
pub async fn sendback<G: crate::exec::Gh, I: Inspect>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    ahead: &str,
    inspector: &I,
) -> Result<()> {
    sendback_conflict(
        gh, settings, bus, repo, lock, snapshot, index, ahead, inspector, None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn sendback_conflict<G: crate::exec::Gh, I: Inspect>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    ahead: &str,
    inspector: &I,
    conflict: Option<(&str, &[String])>,
) -> Result<()> {
    use crate::{bot, gate, land, state};
    use hgl_ai_proto::{Kind, Note};
    key(repo)?;
    hgl_ai_proto::check_head(ahead).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    let car = snapshot
        .train
        .cars
        .get(index)
        .cloned()
        .ok_or_else(|| Error::Invalid("train car missing".into()))?;
    check_removal(bus, repo, car.pr, lock).await?;
    hgl_ai_proto::check_head(&car.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    let full_repo = settings.full(repo);
    let pr = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    let coordinator = snapshot
        .train
        .pending
        .as_ref()
        .and_then(|pending| pending.notes.first())
        .map_or(snapshot.coordinator, |note| {
            note.sender == settings.coord_seat
        });
    let heading = |runtime: &str| {
        format!(
            "[{runtime}] Sent back: {repo}#{} at {} merge {ahead}",
            car.pr, car.head
        )
    };
    let manual_heading = heading(&settings.controller_runtime);
    let coord_heading = heading(settings.coord_seat.as_str());
    let first = if coordinator {
        &coord_heading
    } else {
        &manual_heading
    };
    if let Some(p) = &snapshot.train.pending {
        if p.op != Operation::Sendback
            || p.pr != car.pr
            || p.from != car.head
            || p.to != ahead
            || p.notes.is_empty()
            || p.notes
                .first()
                .is_some_and(|n| n.body.lines().next() != Some(first.as_str()))
        {
            return Err(Error::Invalid("another train operation is pending".into()));
        }
    } else {
        let main = gate::main_head(gh, settings, repo).await?;
        if conflict.is_some_and(|(checked, _)| checked != main) {
            return Err(Error::Invalid(
                "main changed after checking conflicts".into(),
            ));
        }
        let prior = index.checked_sub(1).map(|i| &snapshot.train.cars[i]);
        let actual_ahead = proposed_main(gh, settings, repo, prior, &main).await?;
        if pr.state != "open"
            || pr.draft
            || pr.merged
            || pr.head != car.head
            || pr.base != "main"
            || actual_ahead.as_deref() != Some(ahead)
        {
            return Err(Error::Invalid("train heads changed before sendback".into()));
        }
        if car.asked.is_some() {
            return Ok(());
        }
        if !pr.head_is_on(&full_repo) {
            return Err(Error::Invalid(
                "train sendback requires a same-repository branch".into(),
            ));
        }
        hgl_ai_proto::check_branch(&pr.branch)?;
        if crate::precheck::sensitive(&pr.branch) {
            return Err(Error::Invalid(
                "PR head branch contains sensitive text".into(),
            ));
        }
        let trees = bus.trees().await?;
        let issue = state::pr_task(&trees, repo, &pr.branch, car.pr, &settings.branch_prefix);
        let seats = land::author_seats(
            gh,
            settings,
            bus,
            &trees,
            repo,
            &pr.branch,
            car.pr,
            Some(issue),
            true,
        )
        .await?;
        let [seat] = seats.as_slice() else {
            return Err(Error::Invalid(
                "train sendback requires one current author seat".into(),
            ));
        };
        let mut body = format!(
            "{first}\n\nMerge {ahead} into the branch at {} and resolve conflicts only. Before pushing, confirm the remote branch is still at that head. Use a normal push. Send Ready at the resulting head with (merge only) on its first line.\nCurrent main {main}.\n",
            car.head
        );
        if let Some((_, paths)) = conflict
            && !paths.is_empty()
        {
            body.push_str("\nConflicting paths\n\n");
            for path in paths {
                body.push_str(&format!("    {path}\n"));
            }
        }
        let sender = if coordinator {
            &settings.coord_seat
        } else {
            &settings.controller
        };
        // A sendback already delivered to the author is a live grant to work
        // on this branch. Only transfer a new request.
        let delegate = if coordinator && index == 0 && car.asked.is_none() {
            crate::routing::worker::merge_worker(
                gh,
                bus,
                settings,
                &trees,
                &hgl_ai_proto::TaskKey {
                    repo: repo.into(),
                    issue,
                },
                seat,
                &pr,
                &car.own,
                &main,
            )
            .await?
        } else {
            None
        };
        if let Some(delegate) = &delegate {
            body.push_str(&format!(
                "\n{delegate} owns this merge. {seat} stands down on this branch.\n"
            ));
        }
        let mut note = Note::new(
            sender.clone(),
            delegate.as_ref().unwrap_or(seat).clone(),
            Kind::Sendback,
            body,
        );
        note.repo = Some(repo.to_string());
        note.issue = issue;
        note.head = Some(car.head.clone());
        note.branch = Some(pr.branch.clone());
        let mut notes = vec![note];
        if let Some(delegate) = delegate {
            // Inbox delivery avoids starting a turn in the original author's
            // worktree. The exact-branch sendback transfers the task to the delegate.
            notes.push(Note::new(
                sender.clone(),
                seat.clone(),
                Kind::Note,
                format!("[{sender}] Merge handoff for {repo}#{} at {}. {delegate} is handling the merge of {ahead}. Stand down on this PR branch and leave further changes to {delegate}.", car.pr, car.head),
            ));
        }
        snapshot.train.pending = Some(Pending {
            op: Operation::Sendback,
            pr: car.pr,
            from: car.head.clone(),
            to: ahead.to_string(),
            notes,
            result: Some(main),
            tree: None,
            at: None,
            refused: false,
            failures: 0,
            last_error: None,
            last_error_at: None,
            alerted: false,
            reset_asked_of: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    let pending = snapshot
        .train
        .pending
        .as_ref()
        .expect("intent was recorded");
    let prior = index.checked_sub(1).map(|i| &snapshot.train.cars[i]);
    let current_target = |pr: &crate::gate::Pr| {
        pr.head == car.head
            && pr.state == "open"
            && !pr.merged
            && !pr.draft
            && pr.base == "main"
            && pending.sendback_branch_is_current(pr, &full_repo)
    };
    let body = &pending.notes[0].body;
    let id = sendback_id(repo, car.pr, &car.head, ahead);
    let has_comment = |comments: &[bot::Comment]| {
        bot::by_note_authors(comments, &settings.note_authors)
            .iter()
            .any(|comment| {
                comment
                    .body
                    .lines()
                    .next()
                    .is_some_and(|line| line == manual_heading || line == coord_heading)
            })
    };
    let forge = crate::forge::for_repo(gh, settings, repo)?;
    let comments = forge.issue_comments(repo, car.pr).await?;
    let exists = has_comment(&comments);
    if !exists {
        let gate_main = gate::main_head(gh, settings, repo).await?;
        let current = gate::fetch_pr(gh, settings, repo, car.pr).await?;
        if !current_target(&current)
            || proposed_main(gh, settings, repo, prior, &gate_main)
                .await?
                .as_deref()
                != Some(ahead)
        {
            return Err(Error::Invalid(
                "train head changed before sendback comment".into(),
            ));
        }
        if pending
            .result
            .as_ref()
            .is_some_and(|main| main != &gate_main)
        {
            return Err(Error::Invalid("main changed before sendback".into()));
        }
        if !inspector.inspect(&car, ahead).await?.can_sendback() {
            return Err(Error::Invalid("train gate changed before sendback".into()));
        }
        let final_pr = gate::fetch_pr(gh, settings, repo, car.pr).await?;
        if !current_target(&final_pr)
            || !position_is_current(gh, settings, repo, prior, &gate_main, ahead).await?
        {
            return Err(Error::Invalid("train heads changed after gate".into()));
        }
        if hold_now(bus).await?.is_some() {
            return Err(Error::Locked(
                "train deferred while GitHub is on hold".into(),
            ));
        }
        if coordinator {
            crate::routing::events::record_train(
                bus,
                lock,
                settings,
                repo,
                car.pr,
                &id,
                pending.notes[0].recipient.as_str(),
                false,
            )
            .await?;
        }
        lock.confirm("train sendback comment").await?;
        crate::forge::for_repo(gh, settings, repo)?
            .post_comment(repo, car.pr, body)
            .await?;
        let read_back = forge.issue_comments(repo, car.pr).await?;
        if !has_comment(&read_back) {
            return Err(Error::Invalid(
                "train sendback comment not yet visible".into(),
            ));
        }
    }
    let current = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    let position_matches = current_target(&current)
        && match &pending.result {
            Some(main) => position_is_current(gh, settings, repo, prior, main, ahead).await?,
            None => {
                let main = gate::main_head(gh, settings, repo).await?;
                proposed_main(gh, settings, repo, prior, &main)
                    .await?
                    .as_deref()
                    == Some(ahead)
            }
        };
    let (primary, primary_id) = pending.sendback_delivery(repo)?;
    if !position_matches {
        if bus
            .retained_note(Some(&primary.recipient), 1, &primary_id)
            .await?
            .is_some()
        {
            remember_sendback(snapshot, index)?;
        } else {
            snapshot.train.pending = None;
        }
        return write(bus, repo, lock, snapshot).await;
    }
    if coordinator && exists {
        crate::routing::events::record_train(
            bus,
            lock,
            settings,
            repo,
            car.pr,
            &id,
            pending.notes[0].recipient.as_str(),
            false,
        )
        .await?;
    }
    // Deliver the stand-down before dispatching the exact-branch sendback.
    for (index, note) in pending.notes.iter().enumerate().rev() {
        if hold_now(bus).await?.is_some() {
            return Err(Error::Locked(
                "train deferred while GitHub is on hold".into(),
            ));
        }
        lock.confirm("train sendback note").await?;
        let delivery_id = if index == 0 {
            primary_id.clone()
        } else {
            format!("{id}-stand-down")
        };
        if bus
            .retained_note(Some(&note.recipient), 1, &delivery_id)
            .await?
            .is_none()
        {
            bus.send_with_id(note, &delivery_id).await?;
        }
    }
    #[cfg(test)]
    crate::progress::fault(bus, "train-sendback-after-note").await?;
    remember_sendback(snapshot, index)?;
    write(bus, repo, lock, snapshot).await
}

fn remember_sendback(snapshot: &mut Snapshot, index: usize) -> Result<()> {
    let pending = snapshot.train.pending.as_ref().expect("sendback intent");
    let car = &mut snapshot.train.cars[index];
    if pending.pr != car.pr || pending.from != car.head {
        return Err(Error::Invalid(
            "pending sendback does not match its car".into(),
        ));
    }
    car.asked = Some(pending.to.clone());
    car.asked_at.get_or_insert_with(hgl_ai_proto::utc_now_stamp);
    car.waiting_on = pending.notes.first().map(|n| n.recipient.clone());
    car.delegated = pending.notes.len() > 1;
    snapshot.train.pending = None;
    Ok(())
}

fn sendback_id(repo: &str, pr: u64, head: &str, ahead: &str) -> String {
    use sha2::{Digest, Sha256};
    let key = format!("{repo}#{pr} {head} {ahead}");
    format!("train-conflict-{:x}", Sha256::digest(key))
}

impl Car {
    fn author_wait(&self, now: chrono::DateTime<chrono::Utc>) -> Option<chrono::Duration> {
        let started = crate::table::parse_time(self.asked_at.as_deref()?)?;
        Some((now - started).max(chrono::Duration::zero()))
    }

    fn wait_status(&self, now: chrono::DateTime<chrono::Utc>) -> String {
        let who = self
            .waiting_on
            .as_ref()
            .map_or("author", |seat| seat.as_str());
        match self.author_wait(now) {
            Some(wait) => format!(
                "waiting for {who} for {}m (merge-only Ready)",
                wait.num_minutes()
            ),
            None => format!("waiting for {who} (merge-only Ready, wait time unknown)"),
        }
    }

    fn wait_expired(&self, now: chrono::DateTime<chrono::Utc>, minutes: u32) -> bool {
        self.author_wait(now)
            .is_some_and(|wait| wait >= chrono::Duration::minutes(minutes.into()))
    }

    fn preview_wait(
        &self,
        index: usize,
        minutes: u32,
        now: chrono::DateTime<chrono::Utc>,
    ) -> String {
        let status = self.wait_status(now);
        if index == 0 && self.wait_expired(now, minutes) {
            format!("#{}: would yield after timeout ({status})", self.pr)
        } else {
            format!("#{}: {status}", self.pr)
        }
    }
}

/// The departure, priority, and provenance are one train-state write. No
/// branch is changed, and the existing request can still produce a Ready.
async fn yield_front(
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    let at = hgl_ai_proto::utc_stamp(now);
    let mut removed_heads = std::collections::HashSet::new();
    let mut departures = Vec::new();
    for (index, car) in snapshot.train.cars.iter().enumerate() {
        let Some(base) = &car.asked else {
            if index == 0 {
                return Err(Error::Invalid("front car has no merge request".into()));
            }
            continue;
        };
        if index != 0 && !removed_heads.contains(base.as_str()) {
            continue;
        }
        check_removal(bus, repo, car.pr, lock).await?;
        let reason = if index == 0 {
            "author wait timed out"
        } else {
            "requested predecessor yielded"
        };
        let mut left = Left::from_car(car, reason, at.clone());
        left.yielded = Some(Yielded {
            from: car.head.clone(),
            base: base.clone(),
            priority_at: (index == 0).then(|| car.yielded_at.clone().unwrap_or_else(|| at.clone())),
            ready_after: Some(car.ready_at.clone()),
            delegated: car.delegated,
        });
        removed_heads.insert(car.head.as_str());
        departures.push(left);
    }
    snapshot
        .train
        .cars
        .retain(|car| !departures.iter().any(|left| left.pr == car.pr));
    mark_rebuild(&mut snapshot.train.cars);
    snapshot.train.left.extend(departures);
    write(bus, repo, lock, snapshot).await
}

#[allow(clippy::too_many_arguments)]
async fn waiting_for_merge(
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    car: &Car,
    dry_run: bool,
) -> Result<String> {
    let now = chrono::Utc::now();
    if index == 0 && car.wait_expired(now, settings.train_wait_minutes(repo)) {
        if !dry_run {
            yield_front(bus, repo, lock, snapshot, now).await?;
        }
        return Ok(format!(
            "#{}: {} after timeout ({})",
            car.pr,
            if dry_run { "would yield" } else { "yielded" },
            car.wait_status(now)
        ));
    }
    if !dry_run && index == 0 && car.author_wait(now).is_none() {
        // A legacy request without a timestamp gets a full wait window.
        snapshot.train.cars[index].asked_at = Some(hgl_ai_proto::utc_stamp(now));
        write(bus, repo, lock, snapshot).await?;
    }
    if !dry_run
        && snapshot.coordinator
        && let Some(base) = &car.asked
    {
        alert_stalled_author(settings, bus, lock, repo, car, base, now).await?;
    }
    Ok(format!("#{}: {}", car.pr, car.wait_status(now)))
}

async fn alert_stalled_author(
    settings: &crate::Settings,
    bus: &Bus,
    lock: &LandLock,
    repo: &str,
    car: &Car,
    ahead: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    if !car
        .asked_at
        .as_deref()
        .and_then(crate::table::parse_time)
        .is_some_and(|at| now - at >= chrono::Duration::minutes(30))
    {
        return Ok(());
    }
    let id = format!("{}-stalled", sendback_id(repo, car.pr, &car.head, ahead));
    if bus
        .retained_note(Some(&settings.controller), 1, &id)
        .await?
        .is_some()
    {
        return Ok(());
    }
    let mut note = hgl_ai_proto::Note::new(
        settings.coord_seat.clone(),
        settings.controller.clone(),
        hgl_ai_proto::Kind::Note,
        format!(
            "[coord] Merge-only request still waiting after 30 minutes for {repo}#{} at {} against {ahead}.",
            car.pr, car.head
        ),
    );
    note.repo = Some(repo.to_owned());
    note.issue = car.pr;
    note.head = Some(car.head.clone());
    lock.confirm("alerting on a stalled merge-only request")
        .await?;
    crate::routing::events::record_train(
        bus,
        lock,
        settings,
        repo,
        car.pr,
        &id,
        settings.controller.as_str(),
        true,
    )
    .await?;
    bus.send_with_id(&note, &id).await?;
    Ok(())
}

/// Renew an answered request when the original no longer covers this position.
/// Losing the live reviewer binding removes credit without erasing the answer.
pub(crate) async fn stale_answer(
    forge: &impl crate::forge::Forge,
    bus: &Bus,
    s: &crate::Settings,
    repo: &str,
    car: &Car,
    (main, ahead): (&str, &str),
    gate: &mut CarGate,
) -> Result<bool> {
    use crate::gate::policy;
    if !matches!(gate, CarGate::Wait | CarGate::Failed(GateFailure::Findings))
        || !s.gate_rules(repo).receipt
    {
        return Ok(false);
    }
    let pr = forge.fetch_pr(repo, car.pr).await?;
    let authors = policy::review_authors(bus, repo, car.pr, &pr.branch, &s.branch_prefix).await?;
    if pr.head != car.head || !policy::gpt(&authors.families) {
        return Ok(false);
    }
    let hosts = bus.hosts().await?;
    let reviewers = policy::StageReviewers {
        settings: s,
        hosts: &hosts,
        bus: Some(bus),
        repo,
    };
    let finding = if *gate == CarGate::Failed(GateFailure::Findings) {
        let Some(seq) = Box::pin(crate::gate::receipts(bus, s, repo, car.pr))
            .await?
            .into_iter()
            .filter(|r| {
                r.receipt.head == car.head && r.receipt.verdict == hgl_ai_proto::Verdict::Findings
            })
            .map(|r| r.source_seq)
            .max()
        else {
            return Ok(false);
        };
        seq
    } else {
        0
    };
    let turns = Box::pin(reviewers.requests_after(
        bus,
        (car.pr, &car.head),
        &authors.seats,
        forge,
        &mut Some(main.into()),
        finding,
    ))
    .await?;
    if finding != 0 {
        if turns.objection {
            return Ok(false);
        }
        // An expired clean may expose an older objection. Keep the car
        // waiting even on later passes while its replacement is pending.
        *gate = CarGate::Wait;
    }
    if car.asked.is_some() || turns.train_waiting() || turns.answered == 0 {
        return Ok(false);
    }
    Ok(!Box::pin(turns.covered(forge, repo, main, |base| base == ahead)).await?)
}

/// GPT work needs a fresh first-round selection. Other work can ask the original reviewer about the merge.
/// Persist the envelope first so a retry uses the same message ID.
#[allow(clippy::too_many_arguments)]
pub async fn request_review<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
) -> Result<()> {
    use hgl_ai_proto::{Kind, Note, Verdict};
    key(repo)?;
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    let car = snapshot
        .train
        .cars
        .get(index)
        .cloned()
        .ok_or_else(|| Error::Invalid("train car missing".into()))?;
    hgl_ai_proto::check_head(&car.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    hgl_ai_proto::check_head(&car.own).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    let pr = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
    if pr.state != "open" || pr.draft || pr.merged || pr.head != car.head {
        return Err(Error::Invalid(
            "train head changed before review request".into(),
        ));
    }
    use crate::gate::policy;
    let plan = if let Some(p) = &snapshot.train.pending {
        if p.op != Operation::Review
            || p.pr != car.pr
            || p.from != car.own
            || p.to != car.head
            || p.notes.len() != 1
        {
            return Err(Error::Invalid("another train operation is pending".into()));
        }
        // Older binaries persisted both direct requests and controller
        // handoffs under the former GPT policy. Reconcile either against
        // retained deliveries below before refreshing an unsent envelope.
        let authors =
            policy::review_authors(bus, repo, car.pr, &pr.branch, &settings.branch_prefix).await?;
        policy::gpt(&authors.families).then_some(authors)
    } else {
        if !settings.gate_rules(repo).receipt {
            if car.review_asked.as_deref() == Some(car.head.as_str()) {
                return Ok(());
            }
            snapshot.train.cars[index].review_asked = Some(car.head);
            write(bus, repo, lock, snapshot).await?;
            return Ok(());
        }
        Some(policy::review_authors(bus, repo, car.pr, &pr.branch, &settings.branch_prefix).await?)
    };
    if let Some(authors) = plan {
        let gpt = policy::gpt(&authors.families);
        if !gpt && car.review_asked.as_ref() == Some(&car.head) && snapshot.train.pending.is_none()
        {
            return Ok(());
        }
        let independent = |seat: &hgl_ai_proto::Seat| !authors.seats.contains(seat.as_str());
        let hosts = bus.hosts().await?;
        let reviewers = policy::StageReviewers {
            settings,
            hosts: &hosts,
            bus: Some(bus),
            repo,
        };
        // Only the non-GPT merge-only path needs the original-head history.
        // Filtering by landed bases here would discard a waiting stack delta.
        let receipts = if gpt {
            Vec::new()
        } else {
            crate::gate::receipts_on_main(gh, settings, bus, repo, car.pr).await?
        };
        let mut from = 1;
        let mut handoff_main = None;
        let turns = if gpt {
            let forge = crate::forge::for_repo(gh, settings, repo)?;
            Some(
                Box::pin(reviewers.requests(
                    bus,
                    car.pr,
                    &car.head,
                    &authors.seats,
                    &forge,
                    &mut handoff_main,
                ))
                .await?,
            )
        } else {
            None
        };
        let answered = turns.as_ref().map_or(0, |t| t.answered);
        let mut routed = if let Some(turns) = turns {
            if turns.train_waiting() {
                true
            } else if turns.clean.is_none() {
                false
            } else {
                let forge = crate::forge::for_repo(gh, settings, repo)?;
                let main = match handoff_main.take() {
                    Some(main) => main,
                    None => crate::gate::main_head(gh, settings, repo).await?,
                };
                let ahead = if let Some(prior) = index
                    .checked_sub(1)
                    .and_then(|i| snapshot.train.cars.get(i))
                    && turns.clean.as_ref().is_some_and(|proof| {
                        proof
                            .originals()
                            .any(|r| r.review_base.as_ref() == Some(&prior.head))
                    }) {
                    predecessor_head_with_forge(&forge, repo, prior).await?
                } else {
                    None
                };
                let covered = Box::pin(
                    turns.covered(&forge, repo, &main, |base| ahead.as_deref() == Some(base)),
                )
                .await?;
                handoff_main = Some(main);
                covered
            }
        } else {
            receipts.iter().any(|r| {
                r.receipt.head == car.head
                    && independent(&r.receipt.reviewer)
                    && r.sender == r.receipt.reviewer.as_str()
                    && crate::state::reviewer_family_matches(&hosts, &r.receipt) == Some(true)
            })
        };
        while !gpt && !routed {
            let (notes, last) = bus.read_note_history_page_with_ids(from, 1000).await?;
            routed = notes.iter().any(|(item, _)| {
                let n = &item.note;
                n.repo.as_deref() == Some(repo)
                    && n.issue == car.pr
                    && n.head.as_deref() == Some(car.head.as_str())
                    && ((n.kind == Kind::Review
                        && independent(&n.recipient)
                        && (n.sender == settings.controller || n.sender == settings.coord_seat))
                        || (n.kind == Kind::Note
                            && n.sender == settings.controller
                            && n.recipient == settings.controller
                            && n.body.contains("Review handoff:")))
            });
            match last {
                Some(seq) => from = seq + 1,
                None => break,
            }
        }
        if routed {
            snapshot.train.pending = None;
            snapshot.train.cars[index].review_asked = Some(car.head);
            write(bus, repo, lock, snapshot).await?;
            return Ok(());
        }
        let routable = receipts.iter().rev().find(|r| {
            r.receipt.head == car.own
                && r.sender == r.receipt.reviewer.as_str()
                && r.receipt.verdict == Verdict::Clean
                && independent(&r.receipt.reviewer)
                && !authors.families.contains(&r.receipt.family)
                && crate::state::reviewer_family_matches(&hosts, &r.receipt) == Some(true)
        });
        // The coordinator and the manual controller sign with different
        // connections. Resolve the publishing seat before saving the intent.
        let (sender, tag) = if gpt && reviewers.can_publish_as(&settings.coord_seat) {
            (&settings.coord_seat, settings.coord_seat.as_str())
        } else if gpt && (snapshot.coordinator || !reviewers.can_publish_as(&settings.controller)) {
            return Err(Error::Invalid("unverified train review publisher".into()));
        } else {
            (&settings.controller, settings.controller_runtime.as_str())
        };
        let (recipient, kind, body) = if gpt {
            // Prior receipts cannot rank the current pool. Leave tier, capacity,
            // independence and availability checks to a fresh selection at this head.
            (
                settings.controller.clone(),
                Kind::Note,
                format!(
                    "[{tag}] Review handoff: {repo}#{} at {}\n\nSelect an eligible first reviewer for a full review at the new head. Prefer AGY Neon, with Sol as fallback.\n",
                    car.pr, car.head
                ),
            )
        } else if let Some(receipt) = routable {
            (
                receipt.receipt.reviewer.clone(),
                Kind::Review,
                format!(
                    "[{}] Review: {}#{} at {}\n\nReview only the merge and its resolution since {}.\n",
                    settings.controller_runtime, repo, car.pr, car.head, car.own
                ),
            )
        } else {
            let accepted = receipts
                .iter()
                .rev()
                .find(|r| {
                    r.receipt.head == car.own
                        && r.sender == r.receipt.reviewer.as_str()
                        && r.receipt.verdict == Verdict::Clean
                        && !authors.families.contains(&r.receipt.family)
                        && crate::state::reviewer_family_matches(&hosts, &r.receipt) != Some(false)
                })
                .ok_or_else(|| {
                    Error::Invalid("no independent clean receipt at original head".into())
                })?;
            (
                settings.controller.clone(),
                Kind::Note,
                format!(
                    "[{}] Review handoff: {}#{} at {}\n\nOriginal reviewer {} for {} cannot be routed; route a full review at {} when the receiving reviewer is new to the PR (round 1), or a merge-only review of changes since {} if the prior reviewer becomes available.\n",
                    settings.controller_runtime,
                    repo,
                    car.pr,
                    car.head,
                    accepted.receipt.reviewer,
                    car.own,
                    car.head,
                    car.own,
                ),
            )
        };
        let mut note = Note::new(sender.clone(), recipient, kind, body);
        if gpt {
            // Preserve the requested revision across replay and main movement.
            // Legacy receipts have no checkout stamp of their own.
            note.base = Some(match handoff_main {
                Some(main) => main,
                None => crate::gate::main_head(gh, settings, repo).await?,
            });
        }
        if answered != 0 {
            note.body.push_str(&format!(
                "Receipt {answered} no longer covers this position. Review against current main.\n"
            ));
        }
        note.repo = Some(repo.to_string());
        note.issue = car.pr;
        note.head = Some(car.head.clone());
        crate::routing::add_bot_threads(gh, settings, &mut note).await?;
        snapshot.train.pending = Some(Pending {
            op: Operation::Review,
            pr: car.pr,
            from: car.own.clone(),
            to: car.head.clone(),
            notes: vec![note],
            result: None,
            tree: None,
            at: None,
            refused: false,
            failures: 0,
            last_error: None,
            last_error_at: None,
            alerted: false,
            reset_asked_of: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    let latest = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
    if latest.head != car.head || latest.state != "open" || latest.draft {
        return Err(Error::Invalid(
            "train head changed before review request".into(),
        ));
    }
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train merge-only review note").await?;
    bus.send(
        &snapshot
            .train
            .pending
            .as_ref()
            .expect("intent recorded")
            .notes[0],
    )
    .await?;
    snapshot.train.cars[index].review_asked = Some(car.head);
    snapshot.train.pending = None;
    write(bus, repo, lock, snapshot).await?;
    Ok(())
}

/// Adopt an author's Ready after the train's merge-only sendback, only after
/// re-reading the exact head and checking its commit ancestry.
#[allow(clippy::too_many_arguments)]
pub async fn adopt_author<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    info: &crate::table::PrInfo,
    url: &str,
) -> Result<bool> {
    use crate::{bot::NoteState, gate};
    key(repo)?;
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    if snapshot.train.pending.is_some() {
        return Err(Error::Invalid("another train operation is pending".into()));
    }
    let car = snapshot
        .train
        .cars
        .get(index)
        .cloned()
        .ok_or_else(|| Error::Invalid("train car missing".into()))?;
    let Some(ahead) = car.asked.as_deref() else {
        return Ok(false);
    };
    if info.row.repo != repo
        || info.row.number != car.pr
        || info.row.draft
        || info.row.head == car.head
        || !matches!(info.note, Some(NoteState::Ready | NoteState::Approved))
    {
        return Ok(false);
    }
    // The batch orders authenticated GitHub comments and clears Ready on the
    // sendback. Its mark is for this exact new head, on GitHub's clock.
    let Some(ready_at) = &info.ready_at else {
        return Ok(false);
    };
    let pr = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    if pr.state != "open" || pr.draft || pr.merged || pr.head != info.row.head {
        return Err(Error::Invalid(
            "train head changed before author adoption".into(),
        ));
    }
    if !history::author_merge_valid_with_token(
        url,
        &car.own,
        &car.head,
        &pr.head,
        ahead,
        gh.git_read_token(),
    )
    .await?
    {
        return Ok(false);
    }
    // Confirm the current head again after fetching Git history, before recording it.
    let latest = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    if latest.head != pr.head || latest.state != "open" || latest.draft {
        return Err(Error::Invalid(
            "train head changed before author adoption".into(),
        ));
    }
    let saved = &mut snapshot.train.cars[index];
    saved.head = pr.head;
    saved.ready_at.clone_from(ready_at);
    saved.ahead = Some(ahead.to_string());
    saved.merge = Some(MergeKind::Author);
    saved.asked = None;
    saved.asked_at = None;
    saved.waiting_on = None;
    saved.delegated = false;
    saved.review_asked = None;
    write(bus, repo, lock, snapshot).await?;
    Ok(true)
}

/// Fail closed if a landing record exists or cannot be read. The caller holds the
/// same repository lock used by landing while this check and removal run.
pub(crate) async fn check_removal(bus: &Bus, repo: &str, pr: u64, lock: &LandLock) -> Result<()> {
    lock.confirm("train landing-record check").await?;
    if crate::progress::record_exists(bus, repo, pr).await? {
        return Err(Error::Invalid(
            "train car has a landing record or its state is unavailable".into(),
        ));
    }
    Ok(())
}

/// Construct a bounded GitHub link without using untrusted API-provided URLs.
fn pr_link(settings: &crate::Settings, repo: &str, pr: u64) -> Result<String> {
    key(repo)?;
    let owner = &settings.owner;
    if owner.is_empty()
        || owner.len() > 39
        || !owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(Error::Invalid("invalid GitHub owner".into()));
    }
    Ok(crate::forge::pr_url(settings, repo, pr))
}

fn following_summary(cars: &[Car]) -> String {
    if cars.is_empty() {
        return "none".into();
    }
    let mut text = cars
        .iter()
        .take(40)
        .map(|c| format!("#{}", c.pr))
        .collect::<Vec<_>>()
        .join(", ");
    if cars.len() > 40 {
        text.push_str(&format!(", and {} more", cars.len() - 40));
    }
    text
}

/// Record a failed car leaving. The generic reason avoids echoing untrusted
/// check names, titles or log text into a comment or a bus note.
#[allow(clippy::too_many_arguments)]
pub async fn leave_failed<G: crate::exec::Gh, I: Inspect>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    inspector: &I,
) -> Result<()> {
    use crate::{bot, gate};
    use hgl_ai_proto::{Kind, Note};
    key(repo)?;
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    let car = snapshot
        .train
        .cars
        .get(index)
        .cloned()
        .ok_or_else(|| Error::Invalid("train car missing".into()))?;
    check_removal(bus, repo, car.pr, lock).await?;
    hgl_ai_proto::check_head(&car.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    let heading = format!(
        "[{}] Train: {}#{} at {} gate blocked",
        settings.controller_runtime, repo, car.pr, car.head
    );
    let behind = following_summary(&snapshot.train.cars[index + 1..]);
    let prior = index.checked_sub(1).map(|i| &snapshot.train.cars[i]);
    let (op, main, base) = if let Some(p) = &snapshot.train.pending {
        if p.pr != car.pr || p.from != car.head || p.notes.len() != 1 {
            return Err(Error::Invalid("another train operation is pending".into()));
        }
        (p.op, p.to.clone(), p.result.clone())
    } else {
        let main = gate::main_head(gh, settings, repo).await?;
        let base = proposed_main(gh, settings, repo, prior, &main)
            .await?
            .ok_or_else(|| Error::Invalid("car ahead changed before removal".into()))?;
        let pr = gate::fetch_pr(gh, settings, repo, car.pr).await?;
        if pr.state != "open" || pr.draft || pr.merged || pr.head != car.head {
            return Err(Error::Invalid("train head changed before removal".into()));
        }
        let CarGate::Failed(failure) = inspector.inspect(&car, &base).await? else {
            return Err(Error::Invalid("gate changed before removal".into()));
        };
        if !position_is_current(gh, settings, repo, prior, &main, &base).await?
            || gate::fetch_pr(gh, settings, repo, car.pr).await?.head != car.head
        {
            return Err(Error::Invalid(
                "gate or train head changed before removal".into(),
            ));
        }
        (
            Operation::GateLeave {
                failure,
                revision: snapshot.revision,
            },
            main,
            Some(base),
        )
    };
    let link = pr_link(settings, repo, car.pr)?;
    let (failure, body) = match op {
        Operation::GateLeave { failure, revision } => {
            let action = if failure.carries_ready() {
                "The train will retry admission when the gate clears."
            } else {
                "Send a new Ready after resolving the block."
            };
            (
                failure,
                format!(
                    "{heading} (train revision {revision})\n\n{}. {action} Cars to rebuild: {behind}.\n{link}\n",
                    failure.reason()
                ),
            )
        }
        Operation::Leave => (
            GateFailure::Blocked,
            format!(
                "{heading}\n\nThe gate returned a non-retryable BLOCKED result. The train will remove this car if the gate remains blocked; inspect the gate for details. Cars to rebuild: {behind}.\n{link}\n"
            ),
        ),
        _ => return Err(Error::Invalid("another train operation is pending".into())),
    };
    if let Some(p) = &snapshot.train.pending {
        // Older pending departures recorded the new-Ready wording. Their
        // GitHub comment and note must still be completed with the saved body.
        let legacy_body = failure.carries_ready()
            && p.notes[0].body
                == body.replace(
                    "The train will retry admission when the gate clears.",
                    "Send a new Ready after resolving the block.",
                );
        if p.notes[0].body != body && !legacy_body {
            return Err(Error::Invalid("unexpected train departure note".into()));
        }
    } else {
        let mut note = Note::new(
            settings.controller.clone(),
            settings.controller.clone(),
            Kind::Note,
            body,
        );
        note.repo = Some(repo.to_string());
        note.issue = car.pr;
        note.head = Some(car.head.clone());
        snapshot.train.pending = Some(Pending {
            op,
            pr: car.pr,
            from: car.head.clone(),
            to: main,
            notes: vec![note],
            result: base,
            tree: None,
            at: None,
            refused: false,
            failures: 0,
            last_error: None,
            last_error_at: None,
            alerted: false,
            reset_asked_of: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    let pending = snapshot.train.pending.as_ref().expect("intent recorded");
    let body = &pending.notes[0].body;
    let first = body.lines().next();
    let forge = crate::forge::for_repo(gh, settings, repo)?;
    let has = |comments: Vec<bot::Comment>| {
        bot::by_note_authors(&comments, &settings.note_authors)
            .iter()
            .any(|c| c.body.lines().next() == first)
    };
    if !has(forge.issue_comments(repo, car.pr).await?) {
        let base = pending.result.as_deref().unwrap_or(&pending.to);
        let prior = index.checked_sub(1).map(|i| &snapshot.train.cars[i]);
        let current = gate::fetch_pr(gh, settings, repo, car.pr).await?;
        if current.head != car.head
            || current.state != "open"
            || current.draft
            || !position_is_current(gh, settings, repo, prior, &pending.to, base).await?
            || !pending
                .op
                .matches_failure(inspector.inspect(&car, base).await?)
            || !position_is_current(gh, settings, repo, prior, &pending.to, base).await?
            || gate::fetch_pr(gh, settings, repo, car.pr).await?.head != car.head
        {
            return Err(Error::Invalid(
                "gate or train head changed before removal comment".into(),
            ));
        }
        if hold_now(bus).await?.is_some() {
            return Err(Error::Locked(
                "train deferred while GitHub is on hold".into(),
            ));
        }
        lock.confirm("train removal comment").await?;
        crate::forge::for_repo(gh, settings, repo)?
            .post_comment(repo, car.pr, body)
            .await?;
        if !has(forge.issue_comments(repo, car.pr).await?) {
            return Err(Error::Invalid(
                "train removal comment not yet visible".into(),
            ));
        }
    }
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train removal note").await?;
    bus.send(&pending.notes[0]).await?;
    check_removal(bus, repo, car.pr, lock).await?;
    snapshot.train.cars.remove(index);
    for following in &mut snapshot.train.cars[index..] {
        following.rebuild = true;
    }
    let mut left = Left::from_car(&car, failure.reason(), hgl_ai_proto::utc_now_stamp());
    if failure.carries_ready() {
        left.infrastructure = Some(StandingReady {
            head: car.head,
            ready_at: car.ready_at,
        });
    }
    snapshot.train.left.push(left);
    snapshot.train.pending = None;
    write(bus, repo, lock, snapshot).await?;
    Ok(())
}

/// Remove a car that became draft, closed or merged when it has no landing record.
#[allow(clippy::too_many_arguments)]
pub async fn retire_inactive<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    url: &str,
) -> Result<()> {
    use crate::gate;
    use hgl_ai_proto::{Kind, Note};
    key(repo)?;
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    let car = snapshot
        .train
        .cars
        .get(index)
        .cloned()
        .ok_or_else(|| Error::Invalid("train car missing".into()))?;
    check_removal(bus, repo, car.pr, lock).await?;
    hgl_ai_proto::check_head(&car.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    let state_of = |pr: &gate::Pr| {
        if pr.merged {
            Some("merged")
        } else if pr.state == "closed" {
            Some("closed")
        } else if pr.draft {
            Some("draft")
        } else {
            None
        }
    };
    let pr = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    let state = state_of(&pr).ok_or_else(|| Error::Invalid("train car is still open".into()))?;
    // A landed predecessor needs no rebuild only when its exact head is
    // actually present on the current main branch.
    let landed = state == "merged"
        && history::predict_with_token(
            url,
            &gate::main_head(gh, settings, repo).await?,
            &car.head,
            gh.git_read_token(),
        )
        .await?
            == history::Prediction::Contained;
    if let Some(p) = &snapshot.train.pending {
        if p.op != Operation::Retire
            || p.pr != car.pr
            || p.from != car.head
            || p.result.as_deref() != Some(state)
            || p.notes.len() != 1
            || p.notes[0].head.as_deref() != Some(pr.head.as_str())
        {
            return Err(Error::Invalid("another train operation is pending".into()));
        }
    } else {
        let main = gate::main_head(gh, settings, repo).await?;
        let behind = following_summary(&snapshot.train.cars[index + 1..]);
        let body = format!(
            "[{}] Train: {}#{} at {} left ({state}).\n\nCars to rebuild: {}.\n",
            settings.controller_runtime, repo, car.pr, car.head, behind
        );
        let mut note = Note::new(
            settings.controller.clone(),
            settings.controller.clone(),
            Kind::Note,
            body,
        );
        note.repo = Some(repo.to_string());
        note.issue = car.pr;
        note.head = Some(pr.head.clone());
        snapshot.train.pending = Some(Pending {
            op: Operation::Retire,
            pr: car.pr,
            from: car.head.clone(),
            to: main,
            notes: vec![note],
            result: Some(state.to_string()),
            tree: None,
            at: None,
            refused: false,
            failures: 0,
            last_error: None,
            last_error_at: None,
            alerted: false,
            reset_asked_of: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    let pending = snapshot.train.pending.as_ref().expect("intent recorded");
    let current = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    if current.head != pr.head
        || state_of(&current) != Some(state)
        || gate::main_head(gh, settings, repo).await? != pending.to
    {
        return Err(Error::Invalid("train state changed before removal".into()));
    }
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train inactive car note").await?;
    bus.send(
        &snapshot
            .train
            .pending
            .as_ref()
            .expect("intent recorded")
            .notes[0],
    )
    .await?;
    check_removal(bus, repo, car.pr, lock).await?;
    snapshot.train.cars.remove(index);
    if !landed {
        for following in &mut snapshot.train.cars[index..] {
            following.rebuild = true;
        }
    }
    if state == "merged" {
        snapshot.train.left.retain(|left| left.pr != car.pr);
    } else {
        snapshot
            .train
            .left
            .push(Left::from_car(&car, state, hgl_ai_proto::utc_now_stamp()));
    }
    snapshot.train.pending = None;
    write(bus, repo, lock, snapshot).await?;
    Ok(())
}

/// Retire a follower whose commits cannot be safely reset, without changing its branch.
#[allow(clippy::too_many_arguments)]
async fn leave_without_comment(
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    op: Operation,
) -> Result<()> {
    let car = snapshot
        .train
        .cars
        .get(index)
        .cloned()
        .ok_or_else(|| Error::Invalid("train car missing".into()))?;
    check_removal(bus, repo, car.pr, lock).await?;
    let reason = match op {
        Operation::RebuildLeave => "unsafe rebuild",
        Operation::ExternalLeave => "external sendback or block",
        Operation::ExcludedLeave => "automatic landing excluded",
        _ => return Err(Error::Invalid("invalid departure".into())),
    };
    if snapshot.train.pending.is_none() {
        let mut note = hgl_ai_proto::Note::new(
            settings.controller.clone(),
            settings.controller.clone(),
            hgl_ai_proto::Kind::Note,
            format!(
                "[{}] Train: {}#{} left ({reason}).\n",
                settings.controller_runtime, repo, car.pr
            ),
        );
        note.repo = Some(repo.to_string());
        note.issue = car.pr;
        note.head = Some(car.head.clone());
        snapshot.train.pending = Some(Pending {
            op,
            pr: car.pr,
            from: car.head.clone(),
            to: car.own.clone(),
            notes: vec![note],
            result: None,
            tree: None,
            at: None,
            refused: false,
            failures: 0,
            last_error: None,
            last_error_at: None,
            alerted: false,
            reset_asked_of: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    let pending = snapshot.train.pending.as_ref().expect("intent recorded");
    if pending.op != op
        || pending.pr != car.pr
        || pending.from != car.head
        || pending.notes.len() != 1
    {
        return Err(Error::Invalid("another train operation is pending".into()));
    }
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train rebuild departure note").await?;
    let note = &pending.notes[0];
    if op != Operation::ExcludedLeave
        || bus
            .retained_note(Some(&settings.controller), 1, &note.msg_id())
            .await?
            .is_none()
    {
        lock.confirm("train rebuild departure note").await?;
        bus.send(note).await?;
    }
    #[cfg(test)]
    if op == Operation::ExcludedLeave {
        crate::progress::fault(bus, "train-excluded-after-note").await?;
    }
    check_removal(bus, repo, car.pr, lock).await?;
    snapshot.train.cars.remove(index);
    for following in &mut snapshot.train.cars[index..] {
        following.rebuild = true;
    }
    snapshot
        .train
        .left
        .push(Left::from_car(&car, reason, hgl_ai_proto::utc_now_stamp()));
    snapshot.train.pending = None;
    write(bus, repo, lock, snapshot).await?;
    Ok(())
}

/// A changed branch that is not the requested merge leaves the train without
/// rewriting the author's branch. Following cars must be rebuilt.
#[allow(clippy::too_many_arguments)]
pub async fn retire_moved<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
) -> Result<()> {
    use hgl_ai_proto::{Kind, Note};
    key(repo)?;
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    let car = snapshot
        .train
        .cars
        .get(index)
        .cloned()
        .ok_or_else(|| Error::Invalid("train car missing".into()))?;
    check_removal(bus, repo, car.pr, lock).await?;
    hgl_ai_proto::check_head(&car.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    let pr = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
    hgl_ai_proto::check_head(&pr.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    if pr.state != "open" || pr.draft || pr.merged || pr.head == car.head {
        return Err(Error::Invalid(
            "train car state changed before removal".into(),
        ));
    }
    let main = crate::gate::main_head(gh, settings, repo).await?;
    if let Some(p) = &snapshot.train.pending {
        if p.op != Operation::Moved
            || p.pr != car.pr
            || p.from != car.head
            || p.to != pr.head
            || p.result.as_deref() != Some(main.as_str())
            || p.notes.len() != 1
        {
            return Err(Error::Invalid("another train operation is pending".into()));
        }
    } else {
        let behind = following_summary(&snapshot.train.cars[index + 1..]);
        let body = format!(
            "[{}] Train: {}#{} left after its branch changed.\n\nCars to rebuild: {}.\n",
            settings.controller_runtime, repo, car.pr, behind
        );
        let mut note = Note::new(
            settings.controller.clone(),
            settings.controller.clone(),
            Kind::Note,
            body,
        );
        note.repo = Some(repo.to_string());
        note.issue = car.pr;
        note.head = Some(pr.head.clone());
        snapshot.train.pending = Some(Pending {
            op: Operation::Moved,
            pr: car.pr,
            from: car.head.clone(),
            to: pr.head.clone(),
            notes: vec![note],
            result: Some(main.clone()),
            tree: None,
            at: None,
            refused: false,
            failures: 0,
            last_error: None,
            last_error_at: None,
            alerted: false,
            reset_asked_of: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    let latest = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
    if latest.head != pr.head
        || latest.state != "open"
        || latest.draft
        || crate::gate::main_head(gh, settings, repo).await? != main
    {
        return Err(Error::Invalid("train branch changed before removal".into()));
    }
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train changed car note").await?;
    bus.send(
        &snapshot
            .train
            .pending
            .as_ref()
            .expect("intent recorded")
            .notes[0],
    )
    .await?;
    check_removal(bus, repo, car.pr, lock).await?;
    snapshot.train.cars.remove(index);
    for following in &mut snapshot.train.cars[index..] {
        following.rebuild = true;
    }
    snapshot
        .train
        .left
        .push(Left::from_car(&car, "head changed", car.ready_at.clone()));
    snapshot.train.pending = None;
    write(bus, repo, lock, snapshot).await?;
    Ok(())
}

const MERGE_DEPARTURE: &str = "merge_departure";

async fn merge_decision<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    repo: &str,
    pending: &Pending,
    url: &str,
) -> Result<(MergeAction, crate::gate::Pr, Option<String>)> {
    for sha in [
        Some(pending.from.as_str()),
        Some(pending.to.as_str()),
        pending.tree.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        hgl_ai_proto::check_head(sha)
            .map_err(|_| Error::Invalid("invalid merge intent commit ID".into()))?;
    }
    if pending.tree.is_none() || (pending.refused && pending.result.is_some()) {
        return Err(Error::Invalid("invalid merge intent".into()));
    }
    if let Some(result) = &pending.result {
        hgl_ai_proto::check_head(result)
            .map_err(|_| Error::Invalid("invalid merge result".into()))?;
    }
    let pr = crate::gate::fetch_pr(gh, settings, repo, pending.pr).await?;
    let open = pr.state == "open" && !pr.draft && !pr.merged;
    let branch = if open {
        history::branch_head(url, &pr.branch, gh.git_read_token()).await?
    } else {
        None
    };
    let commit = if let Some(head) = branch.as_deref().filter(|head| *head != pending.from) {
        Some(
            crate::forge::for_repo(gh, settings, repo)?
                .commit_meta(repo, head)
                .await?
                .ok_or_else(|| Error::Invalid("incomplete branch commit response".into()))?,
        )
    } else {
        None
    };
    if let Some(commit) = &commit {
        let tree = commit
            .tree
            .as_deref()
            .filter(|sha| hgl_ai_proto::check_head(sha).is_ok());
        if tree.is_none()
            || !commit
                .parents
                .iter()
                .all(|sha| hgl_ai_proto::check_head(sha).is_ok())
        {
            return Err(Error::Invalid("incomplete branch commit response".into()));
        }
    }
    let action = settle(
        pending,
        open,
        branch.as_deref(),
        commit.as_ref(),
        chrono::Utc::now(),
    );
    Ok((action, pr, branch))
}

#[allow(clippy::too_many_arguments)]
async fn replace_merge_with_departure(
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    pr: &crate::gate::Pr,
    branch: Option<&str>,
    inactive: bool,
) -> Result<()> {
    let car = snapshot.train.cars[index].clone();
    check_removal(bus, repo, car.pr, lock).await?;
    let reason = if inactive {
        if pr.merged {
            "merged"
        } else if pr.state == "closed" {
            "closed"
        } else {
            "draft"
        }
    } else {
        "head changed"
    };
    let mut note = hgl_ai_proto::Note::new(
        settings.controller.clone(),
        settings.controller.clone(),
        hgl_ai_proto::Kind::Note,
        format!(
            "[{}] Train: {}#{} at {} left ({reason}).\n",
            settings.controller_runtime, repo, car.pr, car.head
        ),
    );
    note.repo = Some(repo.into());
    note.issue = car.pr;
    note.head = Some(car.head.clone());
    snapshot.train.pending = Some(Pending {
        op: if inactive {
            Operation::Retire
        } else {
            Operation::Moved
        },
        pr: car.pr,
        from: car.head.clone(),
        to: branch.unwrap_or(&car.head).into(),
        notes: vec![note],
        result: Some(reason.into()),
        tree: Some(MERGE_DEPARTURE.into()),
        at: None,
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    });
    write(bus, repo, lock, snapshot).await
}

#[allow(clippy::too_many_arguments)]
/// Remove what a merge left behind once recovery has settled it: the operation's temporary
/// branch, only if it is still the operation's own (the forge checks that in the removal). It
/// does not change the settlement: a failure is logged and the next recovery or merge of the
/// same pair tries again.
async fn release_merge_branch<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    from: &str,
    to: &str,
    branch: &str,
) {
    let merge = crate::forge::BranchMerge {
        branch: branch.to_string(),
        expected_head: from.to_string(),
        commit: to.to_string(),
        message: String::new(),
    };
    let result = async {
        crate::forge::for_repo(gh, settings, repo)?
            .finish_branch_merge(
                repo,
                &merge,
                &crate::forge::Fence::new(crate::guard::Guard::new(Some(bus), Some(lock))),
            )
            .await
    }
    .await;
    if let Err(e) = result {
        tracing::warn!("{repo}: could not remove the merge branch after recovery: {e}");
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_merge_departure<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    url: &str,
) -> Result<()> {
    let car = snapshot.train.cars[index].clone();
    let pending = snapshot
        .train
        .pending
        .as_ref()
        .ok_or_else(|| Error::Invalid("departure missing".into()))?;
    if pending.tree.as_deref() != Some(MERGE_DEPARTURE)
        || pending.pr != car.pr
        || pending.from != car.head
        || pending.notes.len() != 1
    {
        return Err(Error::Invalid("invalid departure".into()));
    }
    check_removal(bus, repo, car.pr, lock).await?;
    let reason = pending
        .result
        .clone()
        .ok_or_else(|| Error::Invalid("departure reason missing".into()))?;
    let landed = reason == "merged"
        && history::predict_with_token(
            url,
            &crate::gate::main_head(gh, settings, repo).await?,
            &car.head,
            gh.git_read_token(),
        )
        .await?
            == history::Prediction::Contained;
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train departure note").await?;
    bus.send(&pending.notes[0]).await?;
    check_removal(bus, repo, car.pr, lock).await?;
    snapshot.train.cars.remove(index);
    if !landed {
        for following in &mut snapshot.train.cars[index..] {
            following.rebuild = true;
        }
    }
    if reason == "merged" {
        snapshot.train.left.retain(|left| left.pr != car.pr);
    } else {
        let at = if reason == "head changed" {
            car.ready_at.clone()
        } else {
            hgl_ai_proto::utc_now_stamp()
        };
        snapshot.train.left.push(Left::from_car(&car, &reason, at));
    }
    snapshot.train.pending = None;
    write(bus, repo, lock, snapshot).await
}

/// Settle a previously recorded operation before the train makes another decision.
/// Returns false when there is no pending operation.
pub async fn resume<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    url: &str,
) -> Result<bool> {
    let Some(pending) = snapshot.train.pending.clone() else {
        return Ok(false);
    };
    let mut failed_pr = None;
    match resume_inner(
        gh,
        settings,
        bus,
        repo,
        lock,
        snapshot,
        pending,
        url,
        &mut failed_pr,
    )
    .await
    {
        Ok(()) => Ok(true),
        Err(error) => Err(record_pending_failure(
            gh,
            settings,
            bus,
            repo,
            lock,
            snapshot,
            failed_pr.as_ref(),
            error,
        )
        .await),
    }
}

#[allow(clippy::too_many_arguments)]
async fn resume_inner<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    pending: Pending,
    url: &str,
    failed_pr: &mut Option<crate::gate::Pr>,
) -> Result<()> {
    let index = snapshot
        .train
        .cars
        .iter()
        .position(|car| car.pr == pending.pr)
        .ok_or_else(|| Error::Invalid("pending train car is missing".into()))?;
    if pending.op == Operation::Sendback {
        let (note, id) = pending.sendback_delivery(repo)?;
        if bus
            .retained_note(Some(&note.recipient), 1, &id)
            .await?
            .is_some()
        {
            // Keep the grant even if the GitHub comment or position has changed.
            remember_sendback(snapshot, index)?;
            write(bus, repo, lock, snapshot).await?;
            return Ok(());
        }
    }
    if pending.op == Operation::Merge {
        if pending
            .at
            .as_deref()
            .is_some_and(|at| crate::table::parse_time(at).is_none())
        {
            return Err(Error::Invalid("invalid merge intent timestamp".into()));
        }
        let (action, pr, branch) = merge_decision(gh, settings, repo, &pending, url).await?;
        *failed_pr = Some(pr.clone());
        let settled = !matches!(action, MergeAction::Retry);
        let (merged_from, merged_to) = (pending.from.clone(), pending.to.clone());
        match action {
            MergeAction::Retry => {
                if pending.at.is_none() {
                    snapshot.train.pending.as_mut().expect("pending merge").at =
                        Some(hgl_ai_proto::utc_now_stamp());
                    write(bus, repo, lock, snapshot).await?;
                }
            }
            MergeAction::Cancel => {
                snapshot.train.pending = None;
                write(bus, repo, lock, snapshot).await?;
            }
            MergeAction::RetireInactive | MergeAction::RetireMoved => {
                replace_merge_with_departure(
                    settings,
                    bus,
                    repo,
                    lock,
                    snapshot,
                    index,
                    &pr,
                    branch.as_deref(),
                    action == MergeAction::RetireInactive,
                )
                .await?;
            }
            MergeAction::Settle { head, proven } => {
                let car = &mut snapshot.train.cars[index];
                if proven {
                    car.tool_merges.push(ToolMerge {
                        from: pending.from,
                        ahead: pending.to.clone(),
                        head: head.clone(),
                    });
                } else {
                    car.unproven = true;
                }
                car.head = head;
                car.ahead = Some(pending.to);
                car.merge.get_or_insert(MergeKind::Tool);
                snapshot.train.pending = None;
                write(bus, repo, lock, snapshot).await?;
            }
        }
        if settled {
            release_merge_branch(
                gh,
                settings,
                bus,
                repo,
                lock,
                &merged_from,
                &merged_to,
                &pr.branch,
            )
            .await;
        }
        return Ok(());
    }
    if matches!(pending.op, Operation::Retire | Operation::Moved)
        && pending.tree.as_deref() == Some(MERGE_DEPARTURE)
    {
        finish_merge_departure(gh, settings, bus, repo, lock, snapshot, index, url).await?;
        return Ok(());
    }
    // Cancel intents that can no longer be performed. An already-visible
    // comment must instead be finished with its original durable envelopes.
    let car = snapshot.train.cars[index].clone();
    let inspector = GateAdapter {
        gh,
        settings,
        bus,
        repo,
        url,
        builds: None,
    };
    let pr = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
    *failed_pr = Some(pr.clone());
    let open = pr.state == "open" && !pr.draft && !pr.merged;
    let prior = index.checked_sub(1).map(|i| &snapshot.train.cars[i]);
    let ahead = async || {
        if let Some(prior) = prior {
            predecessor_head(gh, settings, repo, prior).await
        } else {
            crate::gate::main_head(gh, settings, repo).await.map(Some)
        }
    };
    let stale = match pending.op {
        Operation::Merge => unreachable!("merge settled above"),
        Operation::Reset => !open || (pr.head != pending.from && pr.head != pending.to),
        Operation::Review => !open || pr.head != pending.to,
        Operation::RebuildLeave | Operation::ExternalLeave | Operation::ExcludedLeave => false,
        Operation::Moved => {
            !open
                || pr.head != pending.to
                || crate::gate::main_head(gh, settings, repo).await?
                    != pending.result.as_deref().unwrap_or("")
        }
        Operation::Retire => {
            let state = if pr.merged {
                "merged"
            } else if pr.state == "closed" {
                "closed"
            } else if pr.draft {
                "draft"
            } else {
                "open"
            };
            pending.notes.first().and_then(|n| n.head.as_deref()) != Some(pr.head.as_str())
                || pending.result.as_deref() != Some(state)
                || crate::gate::main_head(gh, settings, repo).await? != pending.to
        }
        Operation::Sendback | Operation::Leave | Operation::GateLeave { .. } => {
            let comments = crate::forge::for_repo(gh, settings, repo)?
                .issue_comments(repo, car.pr)
                .await?;
            let first = pending.notes.first().and_then(|n| n.body.lines().next());
            let posted = crate::bot::by_note_authors(&comments, &settings.note_authors)
                .iter()
                .any(|comment| first.is_some() && comment.body.lines().next() == first);
            if posted {
                false
            } else if !open || pr.head != car.head {
                true
            } else if pending.op == Operation::Sendback {
                if !pending.sendback_branch_is_current(&pr, &settings.full(repo))
                    || pr.base != "main"
                    || ahead().await?.as_deref() != Some(pending.to.as_str())
                    || (match &pending.result {
                        Some(main) => crate::gate::main_head(gh, settings, repo).await? != *main,
                        None => false,
                    })
                {
                    true
                } else {
                    !inspector.inspect(&car, &pending.to).await?.can_sendback()
                }
            } else {
                let base = pending.result.as_deref().unwrap_or(&pending.to);
                crate::gate::main_head(gh, settings, repo).await? != pending.to
                    || ahead().await?.as_deref() != Some(base)
                    || !pending
                        .op
                        .matches_failure(inspector.inspect(&car, base).await?)
            }
        }
    };
    if stale {
        snapshot.train.pending = None;
        write(bus, repo, lock, snapshot).await?;
        return Ok(());
    }
    match pending.op {
        Operation::Merge => {
            merge_car(
                gh,
                settings,
                bus,
                repo,
                lock,
                snapshot,
                index,
                &pending.to,
                url,
                false,
                &inspector,
            )
            .await?;
        }
        Operation::Reset => {
            rebuild_reset_inner(
                gh, settings, bus, repo, lock, snapshot, index, url, None, failed_pr,
            )
            .await?;
        }
        Operation::Sendback => {
            sendback(
                gh,
                settings,
                bus,
                repo,
                lock,
                snapshot,
                index,
                &pending.to,
                &inspector,
            )
            .await?;
        }
        Operation::Review => request_review(gh, settings, bus, repo, lock, snapshot, index).await?,
        Operation::RebuildLeave | Operation::ExternalLeave | Operation::ExcludedLeave => {
            leave_without_comment(settings, bus, repo, lock, snapshot, index, pending.op).await?;
        }
        Operation::Moved => retire_moved(gh, settings, bus, repo, lock, snapshot, index).await?,
        Operation::Retire => {
            retire_inactive(gh, settings, bus, repo, lock, snapshot, index, url).await?;
        }
        Operation::Leave | Operation::GateLeave { .. } => {
            leave_failed(gh, settings, bus, repo, lock, snapshot, index, &inspector).await?;
        }
    }
    Ok(())
}

/// Gate classification used by the train driver. The gate remains authoritative;
/// the train never interprets checks or receipts itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CarGate {
    Ready,
    Wait,
    /// Review is approved and a local verdict is pending. A conflict can still
    /// be sent back since the builder cannot build a conflicting pair.
    BuildWait,
    Position,
    Failed(GateFailure),
}

impl CarGate {
    fn can_sendback(&self) -> bool {
        matches!(self, Self::Ready | Self::Position | Self::BuildWait)
    }
}

pub trait Inspect: Sync {
    fn auto_land_block(
        &self,
        _car: &Car,
    ) -> impl std::future::Future<Output = Result<Option<String>>> + Send {
        async { Ok(None) }
    }
    fn inspect(
        &self,
        car: &Car,
        base: &str,
    ) -> impl std::future::Future<Output = Result<CarGate>> + Send;
    fn receipt_carries(
        &self,
        _car: &Car,
        _ahead: &str,
    ) -> impl std::future::Future<Output = Result<bool>> + Send {
        async { Ok(false) }
    }
}

async fn external_departure<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    repo: &str,
    car: &Car,
) -> Result<bool> {
    let comments = crate::forge::for_repo(gh, settings, repo)?
        .issue_comments(repo, car.pr)
        .await?;
    let latest = crate::bot::by_note_authors(&comments, &settings.note_authors)
        .into_iter()
        .filter(|c| {
            c.body
                .lines()
                .next()
                .map(str::trim)
                .and_then(crate::bot::note_header)
                .is_some()
        })
        .max_by(|a, b| a.created_at.cmp(&b.created_at));
    let Some(comment) = latest else {
        return Ok(false);
    };
    let first = comment.body.lines().next().unwrap_or_default().trim();
    let Some((state, _)) = crate::bot::note_header(first) else {
        return Ok(false);
    };
    let own = [
        settings.controller_runtime.as_str(),
        settings.coord_seat.as_str(),
    ]
    .into_iter()
    .find_map(|runtime| {
        first.strip_prefix(&format!("[{runtime}] Sent back: {repo}#{} at ", car.pr))
    })
    .and_then(|rest| rest.split_once(" merge "))
    .is_some_and(|(head, ahead)| {
        hgl_ai_proto::check_head(head).is_ok() && hgl_ai_proto::check_head(ahead).is_ok()
    });
    Ok(matches!(state, crate::bot::NoteState::Blocked)
        || (state == crate::bot::NoteState::Sendback && !own))
}

/// A pass can hand one exact target to the landing user after releasing its lease.
#[derive(Debug, Default)]
pub struct Pass {
    pub lines: Vec<String>,
    pub front: Option<Front>,
}

impl From<Vec<String>> for Pass {
    fn from(lines: Vec<String>) -> Self {
        Self { lines, front: None }
    }
}

async fn excluded_can_reset<G: crate::exec::Gh>(gh: &G, car: &Car, url: &str) -> Result<bool> {
    if car.head == car.own || car.unproven {
        return Ok(false);
    }
    history::reset_proven_with_token(
        url,
        &car.own,
        &car.head,
        &car.tool_merges,
        gh.git_read_token(),
    )
    .await
}

// A pending operation can re-enter the gate. Resume it without putting the
// existing-car scan on the same worker stack.
#[allow(clippy::too_many_arguments)]
async fn settle_pending(
    gh: &impl crate::exec::Gh,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    p: Pending,
    url: &str,
    dry_run: bool,
) -> Result<Pass> {
    if dry_run && p.op == Operation::Merge {
        let (action, _, _) = merge_decision(gh, settings, repo, &p, url).await?;
        return Ok(vec![format!("#{}: would settle {:?}", p.pr, action)].into());
    }
    if !dry_run {
        resume(gh, settings, bus, repo, lock, snapshot, url).await?;
        if let Some(still) = &snapshot.train.pending
            && still.op == Operation::Reset
            && let Some(seat) = &still.reset_asked_of
        {
            let detail = still
                .last_error
                .as_deref()
                .map(|err| format!(" ({err})"))
                .unwrap_or_default();
            return Ok(vec![format!(
                "#{}: waiting for {seat} to reset branch{detail}",
                still.pr
            )]
            .into());
        }
    }
    Ok(vec![format!(
        "#{}: {} pending {:?}",
        p.pr,
        if dry_run {
            "would settle"
        } else {
            "settled or waiting for"
        },
        p.op
    )]
    .into())
}

async fn needs_merge_review_before_leave<I: Inspect>(
    url: &str,
    token: Option<&str>,
    car: &Car,
    ahead: &str,
    failure: GateFailure,
    inspector: &I,
) -> Result<bool> {
    if !matches!(failure, GateFailure::BuildFailed | GateFailure::BuildNotRun)
        || car.merge != Some(MergeKind::Author)
        || car.review_asked.as_deref() == Some(car.head.as_str())
    {
        return Ok(false);
    }
    Ok(matches!(
        Box::pin(history::predict_position(url, &car.head, ahead, token)).await?,
        history::Prediction::Contained | history::Prediction::Clean(_)
    ) && !inspector.receipt_carries(car, ahead).await?)
}

/// Advance existing cars from front to back. Returns after a durable action so the
/// next invocation first reconciles its read-back. It never lands a car.
#[allow(clippy::too_many_arguments)]
pub async fn step_existing<G: crate::exec::Gh, I: Inspect>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    inspector: &I,
    infos: &[crate::table::PrInfo],
    url: &str,
    dry_run: bool,
) -> Result<Pass> {
    key(repo)?;
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    if let Some(pending) = snapshot.train.pending.clone() {
        return settle_pending(
            gh, settings, bus, repo, lock, snapshot, pending, url, dry_run,
        )
        .await;
    }
    let mut lines = Vec::new();
    for index in 0..snapshot.train.cars.len() {
        let car = snapshot.train.cars[index].clone();
        let pr = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
        if index == 0 && front::resume_merged(bus, repo, &car, &pr).await {
            let main = crate::gate::main_head(gh, settings, repo).await?;
            return Ok(Front::new(repo, &car, main, snapshot.revision)
                .pass(dry_run, "resume front landing"));
        }
        if pr.state != "open" || pr.draft || pr.merged {
            if dry_run {
                lines.push(format!("#{}: would leave (inactive)", car.pr));
            } else {
                retire_inactive(gh, settings, bus, repo, lock, snapshot, index, url).await?;
                lines.push(format!("#{}: left (inactive)", car.pr));
            }
            break;
        }
        if pr.head != car.head {
            let remote = history::branch_head(url, &pr.branch, gh.git_read_token()).await?;
            if remote.as_deref() != Some(pr.head.as_str()) {
                lines.push(format!("#{}: waiting for PR head read-back", car.pr));
                break;
            }
        }
        if pr.head != car.head {
            let info = infos
                .iter()
                .find(|i| i.row.repo == repo && i.row.number == car.pr);
            let merge_only = match &car.asked {
                Some(ahead) => {
                    history::author_merge_valid_with_token(
                        url,
                        &car.own,
                        &car.head,
                        &pr.head,
                        ahead,
                        gh.git_read_token(),
                    )
                    .await?
                }
                None => false,
            };
            if merge_only {
                if !dry_run
                    && let Some(info) = info.filter(|info| info.row.head == pr.head)
                    && adopt_author(gh, settings, bus, repo, lock, snapshot, index, info, url)
                        .await?
                {
                    lines.push(format!("#{}: adopted author merge", car.pr));
                } else {
                    lines.push(
                        waiting_for_merge(
                            settings, bus, repo, lock, snapshot, index, &car, dry_run,
                        )
                        .await?,
                    );
                }
            } else if dry_run {
                lines.push(format!("#{}: would leave after branch change", car.pr));
            } else {
                retire_moved(gh, settings, bus, repo, lock, snapshot, index).await?;
                lines.push(format!("#{}: left after branch change", car.pr));
            }
            break;
        }
        match inspector.auto_land_block(&car).await {
            Ok(Some(_)) => {
                if !dry_run {
                    check_removal(bus, repo, car.pr, lock).await?;
                    let can_reset = match excluded_can_reset(gh, &car, url).await {
                        Ok(proven) => proven,
                        Err(_) => {
                            lines.push(format!("#{}: waiting for reset provenance", car.pr));
                            break;
                        }
                    };
                    if can_reset && car.asked.is_none() {
                        snapshot.train.cars[index].rebuild = true;
                        write(bus, repo, lock, snapshot).await?;
                        rebuild_reset(gh, settings, bus, repo, lock, snapshot, index, url).await?;
                        lines.push(format!("#{}: restoring excluded car", car.pr));
                        break;
                    }
                    leave_without_comment(
                        settings,
                        bus,
                        repo,
                        lock,
                        snapshot,
                        index,
                        Operation::ExcludedLeave,
                    )
                    .await?;
                }
                lines.push(format!("#{}: automatic landing excluded", car.pr));
                break;
            }
            Err(_) => {
                lines.push(format!(
                    "#{}: waiting for automatic landing label check",
                    car.pr
                ));
                break;
            }
            Ok(None) => {}
        }
        let blocked = infos
            .iter()
            .find(|i| i.row.repo == repo && i.row.number == car.pr)
            .is_some_and(|i| {
                matches!(
                    i.note,
                    Some(crate::bot::NoteState::Blocked | crate::bot::NoteState::Sendback)
                )
            });
        if blocked && external_departure(gh, settings, repo, &car).await? {
            let latest = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
            if latest.head != car.head || latest.state != "open" || latest.draft || latest.merged {
                return Err(Error::Invalid(
                    "train head changed before external departure".into(),
                ));
            }
            if !dry_run {
                leave_without_comment(
                    settings,
                    bus,
                    repo,
                    lock,
                    snapshot,
                    index,
                    Operation::ExternalLeave,
                )
                .await?;
            }
            lines.push(format!(
                "#{}: {} external sendback or block",
                car.pr,
                if dry_run {
                    "would leave after"
                } else {
                    "left after"
                }
            ));
            break;
        }
        if car.asked.is_some()
            && (car.rebuild
                || car.delegated
                || (index == 0
                    && car.wait_expired(chrono::Utc::now(), settings.train_wait_minutes(repo))))
        {
            lines.push(
                waiting_for_merge(settings, bus, repo, lock, snapshot, index, &car, dry_run)
                    .await?,
            );
            break;
        }
        if car.rebuild {
            let scratch = if !car.unproven {
                history::fetch_and_prove_reset(
                    url,
                    &car.own,
                    &car.head,
                    &car.tool_merges,
                    gh.git_read_token(),
                )
                .await?
            } else {
                None
            };
            if dry_run {
                lines.push(format!(
                    "#{}: {}",
                    car.pr,
                    if scratch.is_some() {
                        "would reset"
                    } else {
                        "would leave (unsafe rebuild)"
                    }
                ));
            } else if let Some(dir) = scratch {
                rebuild_reset_with_scratch(
                    gh,
                    settings,
                    bus,
                    repo,
                    lock,
                    snapshot,
                    index,
                    url,
                    Some(dir),
                )
                .await?;
                lines.push(format!("#{}: reset pending read-back", car.pr));
            } else {
                leave_without_comment(
                    settings,
                    bus,
                    repo,
                    lock,
                    snapshot,
                    index,
                    Operation::RebuildLeave,
                )
                .await?;
                lines.push(format!("#{}: left (unsafe rebuild)", car.pr));
            }
            break;
        }
        let main = crate::gate::main_head(gh, settings, repo).await?;
        let prior = index.checked_sub(1).map(|i| &snapshot.train.cars[i]);
        let Some(ahead) = proposed_main(gh, settings, repo, prior, &main).await? else {
            lines.push(format!("#{}: waiting for car ahead", car.pr));
            break;
        };
        let mut gate = inspector.inspect(&car, &ahead).await?;
        if Box::pin(stale_answer(
            &crate::forge::for_repo(gh, settings, repo)?,
            bus,
            settings,
            repo,
            &car,
            (&main, &ahead),
            &mut gate,
        ))
        .await?
        {
            if !dry_run {
                Box::pin(request_review(
                    gh, settings, bus, repo, lock, snapshot, index,
                ))
                .await?;
            }
            let action = if dry_run {
                "would request"
            } else {
                "requested"
            };
            lines.push(format!("#{}: {action} review renewal", car.pr));
            break;
        }
        // A non-retryable gate failure removes a car before any branch build, after
        // fulfilling any deferred merge-only review on BuildFailed or BuildNotRun.
        if let CarGate::Failed(failure) = gate {
            if Box::pin(needs_merge_review_before_leave(
                url,
                gh.git_read_token(),
                &car,
                &ahead,
                failure,
                inspector,
            ))
            .await?
            {
                if !dry_run {
                    Box::pin(request_review(
                        gh, settings, bus, repo, lock, snapshot, index,
                    ))
                    .await?;
                }
                lines.push(format!(
                    "#{}: {} merge-only review",
                    car.pr,
                    if dry_run {
                        "would request"
                    } else {
                        "requested"
                    }
                ));
                break;
            }
            if dry_run {
                lines.push(format!("#{}: would leave after gate failure", car.pr));
            } else {
                leave_failed(gh, settings, bus, repo, lock, snapshot, index, inspector).await?;
                lines.push(format!("#{}: left after gate failure", car.pr));
            }
            break;
        }
        if car.asked.is_some() {
            lines.push(
                waiting_for_merge(settings, bus, repo, lock, snapshot, index, &car, dry_run)
                    .await?,
            );
            break;
        }
        let waiting = matches!(gate, CarGate::Wait | CarGate::BuildWait);
        match merge_car(
            gh,
            settings,
            bus,
            repo,
            lock,
            snapshot,
            index,
            &ahead,
            url,
            dry_run || waiting,
            inspector,
        )
        .await?
        {
            history::Prediction::Clean(_) => {
                let action = if waiting {
                    "gate waiting"
                } else if dry_run {
                    "would make merge"
                } else {
                    "made or awaiting merge"
                };
                lines.push(format!("#{}: {action}", car.pr));
                // A durable merge intent ends this pass. The next pass settles it.
                break;
            }
            history::Prediction::Conflict(paths) => {
                if !gate.can_sendback() {
                    lines.push(format!("#{}: gate waiting", car.pr));
                    break;
                }
                if !dry_run {
                    sendback_conflict(
                        gh,
                        settings,
                        bus,
                        repo,
                        lock,
                        snapshot,
                        index,
                        &ahead,
                        inspector,
                        Some((&main, &paths)),
                    )
                    .await?;
                }
                lines.push(format!(
                    "#{}: {} merge-only sendback",
                    car.pr,
                    if dry_run { "would send" } else { "sent" }
                ));
                break;
            }
            history::Prediction::Contained => {
                if car.merge == Some(MergeKind::Author)
                    && car.review_asked.as_deref() != Some(car.head.as_str())
                    && !inspector.receipt_carries(&car, &ahead).await?
                {
                    if !dry_run {
                        request_review(gh, settings, bus, repo, lock, snapshot, index).await?;
                    }
                    lines.push(format!(
                        "#{}: {} merge-only review",
                        car.pr,
                        if dry_run {
                            "would request"
                        } else {
                            "requested"
                        }
                    ));
                    break;
                }
                match gate {
                    CarGate::Ready => {
                        if index == 0 {
                            return Ok(Front::new(repo, &car, ahead, snapshot.revision)
                                .pass(dry_run, "land front"));
                        }
                        lines.push(format!("#{}: built", car.pr));
                    }
                    CarGate::Wait | CarGate::BuildWait => {
                        // Waiting holds the front from landing, but does not stop
                        // building cars already behind it.
                        lines.push(format!("#{}: gate waiting", car.pr));
                    }
                    CarGate::Position => {
                        lines.push(format!("#{}: gate reports position changed", car.pr));
                        break;
                    }
                    CarGate::Failed(_) => unreachable!("failed gate handled above"),
                }
            }
        }
    }
    Ok(lines.into())
}

/// Ready evidence comes from the authenticated batch comments, or the exact head of
/// a car that already entered and then left because of a transient gate block.
fn standing_ready<'a>(info: &crate::table::PrInfo, left: &'a [Left]) -> Option<&'a StandingReady> {
    left.iter()
        .rev()
        .find(|l| l.pr == info.row.number)?
        .infrastructure
        .as_ref()
        .filter(|saved| saved.head == info.row.head)
}

fn ready_candidate(
    info: &crate::table::PrInfo,
    left: &[Left],
) -> Option<crate::candidates::Candidate> {
    use crate::bot::NoteState;
    let note = info
        .note
        .filter(|s| matches!(s, NoteState::Ready | NoteState::Approved))?;
    if info.row.draft {
        return None;
    }
    let ready_at = if yielded_for(left, info.row.number).is_some() {
        info.ready_at.as_ref()
    } else {
        info.train_ready_at.as_ref().or(info.ready_at.as_ref())
    }
    .and_then(|at| crate::table::parse_time(at))
    .or_else(|| {
        let saved = standing_ready(info, left)?;
        let at = crate::table::parse_time(&saved.ready_at)?;
        (info
            .carried_ready_at
            .as_deref()
            .and_then(crate::table::parse_time)
            == Some(at))
        .then_some(at)
    })?;
    Some(crate::candidates::Candidate {
        repo: info.row.repo.clone(),
        number: info.row.number,
        head: info.row.head.clone(),
        note,
        ready_at,
        url: info.url.clone(),
    })
}

pub(crate) fn ready_order(
    infos: &[crate::table::PrInfo],
    repo: &str,
    left: &[Left],
) -> Vec<crate::candidates::Candidate> {
    let mut ready: Vec<_> = infos
        .iter()
        .filter(|i| i.row.repo == repo)
        .filter_map(|i| ready_candidate(i, left))
        .collect();
    ready.sort_by_key(|c| c.ready_at);
    ready
}

#[allow(clippy::too_many_arguments)]
async fn admit_returning<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: Option<&LandLock>,
    snapshot: &mut Snapshot,
    infos: &[crate::table::PrInfo],
    gate: &GateAdapter<'_, G>,
) -> Result<Option<Pass>> {
    let left = &snapshot.train.left;
    if left.iter().all(|left| left.yielded.is_none()) {
        return Ok(None);
    }
    let mut returning = ready_order(infos, repo, left);
    returning.retain(|candidate| {
        yielded_for(left, candidate.number).is_some() && ready_after_departure(left, candidate)
    });
    if returning.is_empty() {
        return Ok(None);
    }
    returning.sort_by_key(|candidate| {
        let priority =
            yielded_for(left, candidate.number).and_then(|request| request.priority_at.as_deref());
        (priority.is_none(), priority, candidate.number)
    });
    let dry_run = lock.is_none();
    if let Some(car) = snapshot.train.cars.first() {
        let pr = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
        if front::resume_merged(bus, repo, car, &pr).await {
            let main = crate::gate::main_head(gh, settings, repo).await?;
            return Ok(Some(
                Front::new(repo, car, main, snapshot.revision)
                    .pass(dry_run, "resume front landing"),
            ));
        }
    }
    let added = Box::pin(admit_candidates(
        gh, settings, bus, repo, lock, snapshot, &returning, gate,
    ))
    .await?;
    let action = if dry_run {
        "would return to train"
    } else {
        "returned to train"
    };
    Ok((!added.is_empty()).then(|| {
        added
            .into_iter()
            .map(|pr| format!("#{pr}: {action}"))
            .collect::<Vec<_>>()
            .into()
    }))
}

pub(crate) fn missing_carried_ready(info: &crate::table::PrInfo, left: &[Left]) -> bool {
    !info.row.draft
        && info.comment_gap
        && (standing_ready(info, left).is_some()
            || info.train_merge.is_some()
            || yielded_for(left, info.row.number).is_some())
        && !matches!(
            info.note,
            Some(
                crate::bot::NoteState::Blocked
                    | crate::bot::NoteState::Sendback
                    | crate::bot::NoteState::Landed
            )
        )
        && ready_candidate(info, left).is_none()
}

/// Walk only GitHub-signed train merges of this PR. An author's merge, even when
/// followed by a train merge, requires a Ready on the author's new head.
async fn verified_train_own(
    gh: &impl crate::exec::Gh,
    settings: &crate::Settings,
    info: &crate::table::PrInfo,
) -> Result<Option<String>> {
    let Some(merge) = &info.train_merge else {
        return Ok(None);
    };
    let own = &merge.own;
    let forge = crate::forge::for_repo(gh, settings, &info.row.repo)?;
    let mut parent = merge.parent.clone();
    for _ in 0..64 {
        if &parent == own {
            return Ok(Some(own.clone()));
        }
        let Some(prior) = crate::table::TrainMerge::read(
            &forge,
            settings,
            &info.row.repo,
            info.row.number,
            &parent,
        )
        .await?
        .filter(|prior| &prior.own == own) else {
            break;
        };
        parent = prior.parent;
    }
    Ok(None)
}

/// Fill a Ready hidden by the comment window or a chain of signed train merges.
async fn complete_departed_ready(
    gh: &impl crate::exec::Gh,
    settings: &crate::Settings,
    repo: &str,
    infos: &mut [crate::table::PrInfo],
    left: &[Left],
) -> Result<()> {
    use crate::bot;
    for info in infos
        .iter_mut()
        .filter(|i| i.row.repo == repo && !i.row.draft)
    {
        let gap = missing_carried_ready(info, left);
        let chain = info.ready_at.is_none()
            && matches!(
                info.note,
                Some(bot::NoteState::Ready | bot::NoteState::Approved)
            )
            && info.train_merge.as_ref().is_some_and(|m| m.parent != m.own);
        if !gap && !chain {
            continue;
        }
        let own = verified_train_own(gh, settings, info).await?;
        if !gap && own.is_none() {
            continue;
        }
        let comments = crate::forge::for_repo(gh, settings, repo)?
            .issue_comments(repo, info.row.number)
            .await?;
        let notes = bot::by_note_authors(&comments, &settings.note_authors);
        info.note = bot::note_state(&notes);
        info.ready_at = bot::ready_mark(&notes, &info.row.head).at;
        info.train_ready_at = own
            .as_deref()
            .and_then(|own| bot::ready_mark_for_train(&notes, &info.row.head, Some(own), None).at);
        info.carried_ready_at = bot::carried_ready_at(&notes, &info.row.head).map(str::to_owned);
        info.comment_gap = false;
    }
    Ok(())
}

async fn ready_candidates<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    repo: &str,
    left: &[Left],
) -> Result<(Vec<crate::table::PrInfo>, Vec<crate::candidates::Candidate>)> {
    let mut infos = open_prs(gh, settings, repo).await?;
    complete_departed_ready(gh, settings, repo, &mut infos, left).await?;
    let ready = ready_order(&infos, repo, left);
    Ok((infos, ready))
}

async fn open_prs(
    gh: &impl crate::exec::Gh,
    settings: &crate::Settings,
    repo: &str,
) -> Result<Vec<crate::table::PrInfo>> {
    let pulls = crate::forge::for_repo(gh, settings, repo)?
        .open_pull_evidence(repo)
        .await?;
    let now = hgl_ai_proto::utc_now_stamp();
    let mut infos: Vec<_> = pulls
        .iter()
        .map(|pr| {
            crate::table::pr_info(
                repo,
                pr,
                &settings.review_bot,
                &settings.note_authors,
                &settings.owner,
                &now,
            )
        })
        .collect();
    infos.sort_by_key(|i| i.row.number);
    Ok(infos)
}

/// Notify the current implementor once per departure. The same pass also covers
/// departures made by a manual train run or by an older coordinator.
#[allow(clippy::too_many_arguments)]
async fn notify_departed(
    gh: &impl crate::exec::Gh,
    url: &str,
    bus: &Bus,
    settings: &crate::Settings,
    repo: &str,
    lock: &LandLock,
    left: &[Left],
    infos: &[crate::table::PrInfo],
    ready: &[crate::candidates::Candidate],
) -> Result<()> {
    if left.is_empty() {
        return Ok(());
    }
    let trees = bus.trees().await?;
    let mut main = None;
    for departure in left {
        if departure
            .yielded
            .as_ref()
            .is_some_and(|request| request.delegated || request.priority_at.is_some())
        {
            // The original merge-only request remains live. A generic alert
            // could reopen the same branch with the author after a handoff.
            continue;
        }
        let Some(info) = infos
            .iter()
            .find(|i| i.row.repo == repo && i.row.number == departure.pr)
        else {
            continue;
        };
        let at = ready
            .iter()
            .find(|c| c.number == departure.pr)
            .map(|c| c.ready_at);
        let needs_ready = departure.needs_ready(&info.row.head, at);
        if !needs_ready && !departure.has_history() {
            continue;
        }
        let issue = crate::state::pr_task(
            &trees,
            repo,
            &info.branch,
            departure.pr,
            &settings.branch_prefix,
        );
        let Some(author) = crate::state::current_implementor(&trees, repo, issue) else {
            continue;
        };
        let id = format!(
            "train-ready-{repo}-{}-{}-{}",
            departure.pr, departure.at, author.seat
        );
        if bus
            .retained_note(Some(&author.seat), 1, &id)
            .await?
            .is_some()
        {
            continue;
        }
        let action = if needs_ready {
            "Send a new Ready after resolving the block.".into()
        } else {
            if main.is_none() {
                main = Some(crate::gate::main_head(gh, settings, repo).await?);
            }
            let Some(wait @ (HistoryWait::Unlanded(_) | HistoryWait::Legacy(_))) = departure
                .history_wait(url, &info.row.head, main.as_deref(), gh.git_read_token())
                .await
            else {
                continue;
            };
            wait.message()
        };
        let mut note = hgl_ai_proto::Note::new(
            settings.coord_seat.clone(),
            author.seat.clone(),
            hgl_ai_proto::Kind::Note,
            format!(
                "[coord] Train: {repo}#{} left ({}). {action}",
                departure.pr,
                departure.display_reason()
            ),
        );
        note.repo = Some(repo.into());
        note.issue = issue;
        note.head = Some(info.row.head.clone());
        lock.confirm("train departure alert").await?;
        bus.send_with_id(&note, &id).await?;
    }
    Ok(())
}

/// Plan or advance one train pass, with the repository landing lock covering all
/// state reads, decisions, and writes. A dry run takes no lease and writes nothing.
pub async fn step<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    url: &str,
    dry_run: bool,
    builds: Option<&crate::gate::GateBuilds>,
) -> Result<Pass> {
    let cached = pass_cache::PassCacheGh::new(gh);
    let gh = &cached;
    let mut pass = Box::pin(step_pass(
        gh, settings, bus, repo, url, dry_run, builds, false,
    ))
    .instrument(tracing::info_span!(target: "hgl_ai_gh::budget", "train_step", repo))
    .await?;
    if dry_run {
        let gate = GateAdapter {
            gh,
            settings,
            bus,
            repo,
            url,
            builds: None,
        };
        pass.lines.extend(Box::pin(ahead::schedule(&gate)).await?);
    }
    Ok(pass)
}

/// Run the configured coordinator's pass with routing events before merge-only effects.
pub async fn step_coordinator<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    url: &str,
    builds: Option<&crate::gate::GateBuilds>,
) -> Result<Pass> {
    let cached = pass_cache::PassCacheGh::new(gh);
    let gh = &cached;
    // Keep the full train pass off the coordinator worker's stack.
    Box::pin(step_pass(gh, settings, bus, repo, url, false, builds, true))
        .instrument(tracing::info_span!(target: "hgl_ai_gh::budget", "train_step", repo))
        .await
        .map_err(|error| match error {
            Error::Command { .. }
            | Error::Response { .. }
            | Error::RateLimited(_)
            | Error::Auth(_) => {
                crate::redacted_gh_error("GitHub failed during the coordinator train pass")(error)
            }
            error => error,
        })
}

/// A fresh negative observation can defer discovery for one coordinator interval.
fn observed_idle(table: &str, repo: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
    let marker = format!("# train-idle\t{repo}");
    if !table.lines().any(|l| l == marker) {
        return false;
    }
    table
        .lines()
        .find_map(|l| l.strip_prefix("# read ").and_then(crate::table::parse_time))
        .and_then(|read| (now - read).to_std().ok())
        .is_some_and(|age| age < crate::coord::MIN_INTERVAL)
}

#[allow(clippy::too_many_arguments)]
async fn step_pass<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    url: &str,
    dry_run: bool,
    builds: Option<&crate::gate::GateBuilds>,
    coordinator: bool,
) -> Result<Pass> {
    use crate::{gate, lock::holder};
    use std::time::Duration;
    key(repo)?;
    if !settings.train_allowed(repo) {
        return Err(Error::Invalid(
            "train is not allowed for this repository".into(),
        ));
    }
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    // Only skip a no-op. A pending write, departed car, or order edit still needs
    // reconciliation, except a worker pass with only non-yielded departed cars on an idle repo.
    let snapshot = read(bus, repo).await?;
    if snapshot.train.pending.is_none()
        && snapshot.train.cars.is_empty()
        && (snapshot.train.left.is_empty()
            || (!coordinator
                && !dry_run
                && !snapshot.train.left.iter().any(|l| l.yielded.is_some())))
        && !bus.state_exists(&hgl_ai_bus::QueueWrite::key(repo)).await?
        && preferred_order(bus, repo).await?.is_empty()
        && bus
            .state_get(crate::state::KEY_PRS)
            .await?
            .is_some_and(|e| observed_idle(&e.value, repo, chrono::Utc::now()))
    {
        return Ok(Pass::default());
    }
    // Keep the dry run's temporaries off the live pass stack. Removing a failed
    // car re-enters gate evaluation all the way down to the builder inventory.
    let preview = async || {
        let gate = GateAdapter {
            gh,
            settings,
            bus,
            repo,
            url,
            builds: None,
        };
        let mut snapshot = snapshot;
        let mut lines = Vec::new();
        if let Some(p) = snapshot.train.pending {
            if p.op == Operation::Merge {
                let (action, _, _) = merge_decision(gh, settings, repo, &p, url).await?;
                return Ok(vec![format!("#{}: would settle {:?}", p.pr, action)].into());
            }
            let detail = match (&p.last_error, &p.reset_asked_of) {
                (Some(err), Some(seat)) => {
                    format!(" ({err}; failure {}; asked {seat} to reset)", p.failures)
                }
                (Some(err), None) => format!(" ({err}; failure {})", p.failures),
                (None, Some(seat)) => format!(" (asked {seat} to reset)"),
                (None, None) => String::new(),
            };
            lines.push(format!("#{}: pending {:?}{detail}", p.pr, p.op));
            return Ok(lines.into());
        }
        if let Some(car) = snapshot.train.cars.first()
            && crate::intent::record_exists(bus, repo, car.pr).await?
        {
            return Ok(vec![format!("#{}: would resume front landing", car.pr)].into());
        }
        let main = gate::main_head(gh, settings, repo).await?;
        let (infos, mut ready) = ready_candidates(gh, settings, repo, &snapshot.train.left).await?;
        let preferred = preferred_order(bus, repo).await?;
        reorder_waiting(&gate, &mut snapshot.train, &preferred).await?;
        if let Some(pass) = Box::pin(admit_returning(
            gh,
            settings,
            bus,
            repo,
            None,
            &mut snapshot,
            &infos,
            &gate,
        ))
        .await?
        {
            return Ok(pass);
        }
        ready.retain(|candidate| yielded_for(&snapshot.train.left, candidate.number).is_none());
        prioritize(&mut ready, &preferred);
        let departures = snapshot.train.left.clone();
        let existing = snapshot
            .train
            .cars
            .iter()
            .map(|car| car.pr)
            .collect::<std::collections::HashSet<_>>();
        let order = snapshot
            .train
            .cars
            .iter()
            .map(|car| car.pr)
            .collect::<Vec<_>>();
        let mut tail = snapshot.train.cars.last().map(|car| car.head.clone());
        let prior = snapshot.train.cars.last().cloned();
        let mut stopped_at = None;
        let mut ready_front = None;
        let mut cars: Vec<(u64, String)> = Vec::new();
        for (index, car) in snapshot.train.cars.into_iter().enumerate() {
            let pr = gate::fetch_pr(gh, settings, repo, car.pr).await?;
            if index == 0 && front::resume_merged(bus, repo, &car, &pr).await {
                return Ok(vec![format!("#{}: would resume front landing", car.pr)].into());
            }
            if pr.state != "open" || pr.draft || pr.merged {
                lines.push(format!("#{}: would leave (inactive)", car.pr));
                stopped_at = Some(index);
                break;
            }
            if pr.head != car.head
                && history::branch_head(url, &pr.branch, gh.git_read_token())
                    .await?
                    .as_deref()
                    != Some(pr.head.as_str())
            {
                lines.push(format!("#{}: waiting for PR head read-back", car.pr));
                stopped_at = Some(index);
                break;
            }
            if pr.head != car.head {
                let info = infos
                    .iter()
                    .find(|i| i.row.repo == repo && i.row.number == car.pr);
                let valid_ready = info.is_some_and(|i| {
                    i.row.head == pr.head
                        && i.ready_at.is_some()
                        && matches!(
                            i.note,
                            Some(crate::bot::NoteState::Ready | crate::bot::NoteState::Approved)
                        )
                });
                let valid_merge = if let Some(ahead) = &car.asked {
                    history::author_merge_valid_with_token(
                        url,
                        &car.own,
                        &car.head,
                        &pr.head,
                        ahead,
                        gh.git_read_token(),
                    )
                    .await?
                } else {
                    false
                };
                let line = match (valid_merge, valid_ready) {
                    (true, true) => format!("#{}: would adopt author merge", car.pr),
                    (true, false) => car.preview_wait(
                        index,
                        settings.train_wait_minutes(repo),
                        chrono::Utc::now(),
                    ),
                    (false, _) => format!("#{}: would leave after branch change", car.pr),
                };
                lines.push(line);
                stopped_at = Some(index);
                break;
            }
            match gate.auto_land_block(&car).await {
                Ok(Some(_)) => {
                    let action = match excluded_can_reset(gh, &car, url).await {
                        Ok(true) => "would restore excluded car",
                        Ok(false) => "would leave (automatic landing excluded)",
                        Err(_) => "waiting for reset provenance",
                    };
                    lines.push(format!("#{}: {action}", car.pr));
                    stopped_at = Some(index);
                    break;
                }
                Err(_) => {
                    lines.push(format!(
                        "#{}: waiting for automatic landing label check",
                        car.pr
                    ));
                    stopped_at = Some(index);
                    break;
                }
                Ok(None) => {}
            }
            let blocked = infos
                .iter()
                .find(|i| i.row.repo == repo && i.row.number == car.pr)
                .is_some_and(|i| {
                    matches!(
                        i.note,
                        Some(crate::bot::NoteState::Blocked | crate::bot::NoteState::Sendback)
                    )
                });
            if blocked && external_departure(gh, settings, repo, &car).await? {
                lines.push(format!(
                    "#{}: would leave after external sendback or block",
                    car.pr
                ));
                stopped_at = Some(index);
                break;
            }
            let now = chrono::Utc::now();
            let wait_limit = settings.train_wait_minutes(repo);
            if car.asked.is_some()
                && (car.rebuild
                    || car.delegated
                    || (index == 0 && car.wait_expired(now, wait_limit)))
            {
                lines.push(car.preview_wait(index, wait_limit, now));
                stopped_at = Some(index);
                break;
            }
            if car.rebuild {
                let proven = !car.unproven
                    && history::reset_proven_with_token(
                        url,
                        &car.own,
                        &car.head,
                        &car.tool_merges,
                        gh.git_read_token(),
                    )
                    .await?;
                lines.push(format!(
                    "#{}: {}",
                    car.pr,
                    if proven {
                        "would reset"
                    } else {
                        "would leave (unsafe rebuild)"
                    }
                ));
                stopped_at = Some(index);
                break;
            }
            let base = cars.last().map_or(main.as_str(), |(_, head)| head);
            let outcome = gate.evaluate(car.pr, &car.head, base).await?;
            if index == 0 && outcome.waiting_for_verdict {
                lines.push(outcome.line.clone());
            }
            let mut verdict = car_gate(outcome);
            if Box::pin(stale_answer(
                &crate::forge::for_repo(gh, settings, repo)?,
                bus,
                settings,
                repo,
                &car,
                (&main, base),
                &mut verdict,
            ))
            .await?
            {
                lines.push(format!("#{}: would request review renewal", car.pr));
                stopped_at = Some(index);
                break;
            }
            if index == 0 && verdict == CarGate::Ready {
                ready_front = Some(car.pr);
            }
            if let CarGate::Failed(failure) = verdict {
                if Box::pin(needs_merge_review_before_leave(
                    url,
                    gh.git_read_token(),
                    &car,
                    base,
                    failure,
                    &gate,
                ))
                .await?
                {
                    lines.push(format!("#{}: would request merge-only review", car.pr));
                } else {
                    lines.push(format!("#{}: would leave after gate failure", car.pr));
                }
                stopped_at = Some(index);
                break;
            }
            if car.asked.is_some() {
                lines.push(car.preview_wait(index, wait_limit, now));
                stopped_at = Some(index);
                break;
            }
            if car.merge == Some(MergeKind::Author)
                && car.review_asked.as_deref() != Some(car.head.as_str())
                && matches!(
                    history::predict_position(
                        url,
                        &car.head,
                        if index == 0 {
                            &main
                        } else {
                            &cars[index - 1].1
                        },
                        gh.git_read_token(),
                    )
                    .await?,
                    history::Prediction::Contained
                )
                && !gate
                    .receipt_carries(
                        &car,
                        if index == 0 {
                            &main
                        } else {
                            &cars[index - 1].1
                        },
                    )
                    .await?
            {
                lines.push(format!("#{}: would request merge-only review", car.pr));
                stopped_at = Some(index);
                break;
            }
            cars.push((car.pr, car.head));
        }
        if let Some(index) = stopped_at {
            for pr in &order[index + 1..] {
                lines.push(format!("#{pr}: waiting for car ahead"));
            }
        }
        let departed = departures
            .iter()
            .map(|left| left.pr)
            .collect::<std::collections::BTreeSet<_>>();
        for left in &departures {
            if !existing.contains(&left.pr)
                && let Some(info) = infos
                    .iter()
                    .find(|i| i.row.repo == repo && i.row.number == left.pr)
                && left.needs_ready(
                    &info.row.head,
                    ready
                        .iter()
                        .find(|c| c.number == left.pr)
                        .map(|c| c.ready_at),
                )
            {
                lines.push(format!(
                    "#{}: waiting for a newer Ready ({})",
                    left.pr,
                    left.display_reason()
                ));
            }
        }
        for candidate in ready {
            if existing.contains(&candidate.number)
                || !ready_after_departure(&departures, &candidate)
            {
                continue;
            }
            let Some(pr) = same_repo_pr(gh, settings, repo, candidate.number).await? else {
                continue;
            };
            if pr.state != "open" || pr.draft || pr.merged || pr.head != candidate.head {
                continue;
            }
            match history::readmission_block(
                url,
                &candidate.head,
                &main,
                &departures,
                candidate.number,
                gh.git_read_token(),
            )
            .await
            {
                Ok(None) => {}
                Ok(Some(barrier)) => {
                    lines.push(format!(
                        "#{}: blocked by unlanded barrier {}; contact controller",
                        candidate.number, barrier
                    ));
                    continue;
                }
                Err(_) => {
                    lines.push(format!(
                        "#{}: waiting for readmission provenance",
                        candidate.number
                    ));
                    continue;
                }
            }
            let Some(base) = proposed_main(gh, settings, repo, prior.as_ref(), &main).await? else {
                continue;
            };
            let Some(outcome) = gate
                .admission(&candidate, tail.as_deref().unwrap_or(&base))
                .await?
            else {
                if departed.contains(&candidate.number) {
                    lines.push(format!("#{}: waiting for gate", candidate.number));
                }
                continue;
            };
            if !position_is_current(gh, settings, repo, prior.as_ref(), &main, &base).await?
                || same_repo_pr(gh, settings, repo, candidate.number)
                    .await?
                    .is_none_or(|pr| {
                        pr.state != "open" || pr.draft || pr.merged || pr.head != candidate.head
                    })
            {
                continue;
            }
            if tail.is_none() && outcome.waiting_for_verdict {
                lines.push(outcome.line);
            }
            lines.push(format!("#{}: would enter train", candidate.number));
            tail = Some(candidate.head.clone());
            if stopped_at.is_some() {
                lines.push(format!("#{}: waiting for car ahead", candidate.number));
            } else {
                cars.push((candidate.number, candidate.head));
            }
        }
        let predictions =
            history::predict_chain_with_token(url, &main, &cars, gh.git_read_token()).await?;
        let blocked = matches!(
            predictions.last(),
            Some((_, history::Prediction::Conflict(_)))
        );
        let done = predictions.len();
        for (pr, prediction) in predictions {
            lines.push(match prediction {
                history::Prediction::Contained if ready_front == Some(pr) => {
                    format!("#{pr}: would land front")
                }
                history::Prediction::Contained => format!("#{pr}: built"),
                history::Prediction::Clean(_) => format!("#{pr}: would make clean merge"),
                history::Prediction::Conflict(_) => format!("#{pr}: would send merge-only request"),
            });
        }
        if blocked {
            for (pr, _) in &cars[done..] {
                lines.push(format!("#{pr}: waiting for car ahead"));
            }
        }
        Ok(lines.into())
    };
    if dry_run {
        return Box::pin(preview()).await;
    }
    let lock = LandLock::acquire(bus, repo, &holder(settings, "train"), Duration::ZERO).await?;
    let result = async {
        if hold_now(bus).await?.is_some() {
            return Err(Error::Locked(
                "train deferred while GitHub is on hold".into(),
            ));
        }
        let gate = GateAdapter {
            gh,
            settings,
            bus,
            repo,
            url,
            builds: builds.map(|b| (b, &lock)),
        };
        let mut snapshot = read(bus, repo).await?;
        snapshot.coordinator = coordinator;
        // Keep both large alternatives out of the pass frame during nested gate checks.
        if let Some(pending) = snapshot.train.pending.clone() {
            let before = snapshot.train.left.len();
            let pass = Box::pin(settle_pending(
                gh,
                settings,
                bus,
                repo,
                &lock,
                &mut snapshot,
                pending,
                url,
                false,
            ))
            .await?;
            if coordinator && snapshot.train.left.len() > before {
                let left = &snapshot.train.left[before..];
                let (infos, ready) = ready_candidates(gh, settings, repo, left).await?;
                notify_departed(gh, url, bus, settings, repo, &lock, left, &infos, &ready).await?;
            }
            return Ok(pass);
        }
        // Resume even when the PR is closed or no longer has a Ready in the batch.
        if let Some(car) = snapshot.train.cars.first()
            && crate::intent::record_exists(bus, repo, car.pr).await?
        {
            if let Some(outcome) = crate::intent::preflight(
                bus,
                repo,
                car.pr,
                crate::intent::Lander::Coordinator,
                &car.head,
            )
            .await?
            {
                return Err(Error::Locked(outcome.line));
            }
            let main = gate::main_head(gh, settings, repo).await?;
            return Ok(
                Front::new(repo, car, main, snapshot.revision).pass(false, "resume front landing")
            );
        }
        let mut infos = open_prs(gh, settings, repo).await?;
        let order = prune_order(gh, settings, bus, repo, Some(&lock)).await?;
        // Reconcile the durable preference after an interrupted edit or a change to the train.
        Box::pin(gate.reorder_locked(&lock, &mut snapshot, &order, None)).await?;
        if snapshot
            .train
            .left
            .iter()
            .any(|left| left.yielded.is_some())
        {
            complete_departed_ready(gh, settings, repo, &mut infos, &snapshot.train.left).await?;
            if let Some(pass) = Box::pin(admit_returning(
                gh,
                settings,
                bus,
                repo,
                Some(&lock),
                &mut snapshot,
                &infos,
                &gate,
            ))
            .await?
            {
                return Ok(pass);
            }
        }
        let revision = snapshot.revision;
        let mut pass = Box::pin(step_existing(
            gh,
            settings,
            bus,
            repo,
            &lock,
            &mut snapshot,
            &gate,
            &infos,
            url,
            false,
        ))
        .await?;
        let settled = snapshot.revision != revision;
        if settled && (!coordinator || snapshot.train.left.is_empty()) {
            return Ok(pass);
        }
        complete_departed_ready(gh, settings, repo, &mut infos, &snapshot.train.left).await?;
        let mut ready = ready_order(&infos, repo, &snapshot.train.left);
        if coordinator {
            notify_departed(
                gh,
                url,
                bus,
                settings,
                repo,
                &lock,
                &snapshot.train.left,
                &infos,
                &ready,
            )
            .await?;
        }
        if settled {
            return Ok(pass);
        }
        ready.retain(|candidate| yielded_for(&snapshot.train.left, candidate.number).is_none());
        prioritize(&mut ready, &order);
        let added = admit(
            gh,
            settings,
            bus,
            repo,
            &lock,
            &mut snapshot,
            &ready,
            &gate,
            false,
        )
        .await?;
        // The console's copy of the rows, computed by this pass: a step it only saw
        // (building, would merge) shows without waiting for the coordinator's round.
        if let Err(error) =
            publish_view(gh, settings, bus, repo, &lock, &mut snapshot, &infos).await
        {
            tracing::warn!("train {repo}: the console view was not published: {error}");
        }
        // A front waiting on the landing helper must not starve admission.
        // The handoff still fences the exact train revision after appending cars.
        if let Some(front) = &mut pass.front {
            front.refresh_revision(snapshot.revision);
        }
        pass.lines
            .extend(added.into_iter().map(|n| format!("#{n}: entered train")));
        Ok(pass)
    }
    .await;
    if result.is_ok()
        && let Some(builds) = builds
    {
        let gate = GateAdapter {
            gh,
            settings,
            bus,
            repo,
            url,
            builds: Some((builds, &lock)),
        };
        if let Err(error) = Box::pin(ahead::schedule(&gate)).await {
            tracing::warn!(
                "train build-ahead pass deferred: {}",
                crate::redacted_gh_error("checking projected builds")(error)
            );
        }
    }
    lock.release().await;
    result
}

/// Resolve a pending merge before allowing a manual drop; each settlement action
/// ends the pass so the caller must retry the drop against the new state.
pub async fn drop_car<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    pr: u64,
    url: &str,
    dry_run: bool,
) -> Result<bool> {
    key(repo)?;
    if dry_run {
        let snapshot = read(bus, repo).await?;
        if let Some(p) = &snapshot.train.pending {
            if p.op != Operation::Merge {
                return Err(Error::Invalid(
                    "settle the pending train operation before dropping a car".into(),
                ));
            }
            if hold_now(bus).await?.is_some() {
                return Err(Error::Locked(
                    "train deferred while GitHub is on hold".into(),
                ));
            }
            let (action, _, _) = merge_decision(gh, settings, repo, p, url).await?;
            return Err(Error::Invalid(format!(
                "pending merge would settle as {action:?}; retry drop afterwards"
            )));
        }
        if !snapshot.train.cars.iter().any(|car| car.pr == pr) {
            return Ok(false);
        }
        if crate::progress::record_exists(bus, repo, pr).await? {
            return Err(Error::Invalid(
                "train car has a landing record or its state is unavailable".into(),
            ));
        }
        return Ok(true);
    }
    let lock = LandLock::acquire(
        bus,
        repo,
        &crate::lock::holder(settings, "train drop"),
        std::time::Duration::ZERO,
    )
    .await?;
    let result = async {
        let mut snapshot = read(bus, repo).await?;
        if let Some(p) = &snapshot.train.pending {
            if p.op != Operation::Merge
                && !(matches!(p.op, Operation::Moved | Operation::Retire)
                    && p.tree.as_deref() == Some(MERGE_DEPARTURE))
            {
                return Err(Error::Invalid(
                    "settle the pending train operation before dropping a car".into(),
                ));
            }
            if hold_now(bus).await?.is_some() {
                return Err(Error::Locked(
                    "train deferred while GitHub is on hold".into(),
                ));
            }
            resume(gh, settings, bus, repo, &lock, &mut snapshot, url).await?;
            return Err(Error::Invalid(
                "pending merge reconciled or waiting; retry drop afterwards".into(),
            ));
        }
        let Some(index) = snapshot.train.cars.iter().position(|car| car.pr == pr) else {
            return Ok(false);
        };
        check_removal(bus, repo, pr, &lock).await?;
        {
            let removed = snapshot.train.cars.remove(index);
            for car in &mut snapshot.train.cars[index..] {
                car.rebuild = true;
            }
            snapshot.train.left.push(Left::from_car(
                &removed,
                "dropped",
                hgl_ai_proto::utc_now_stamp(),
            ));
            write(bus, repo, &lock, &mut snapshot).await?;
        }
        Ok(true)
    }
    .await;
    lock.release().await;
    result
}

/// Read each car's gate at its recorded head. The gate refuses an intervening push.
pub async fn status<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
) -> Result<Vec<String>> {
    let snapshot = read(bus, repo).await?;
    let mut lines = Vec::new();
    if let Some(pending) = &snapshot.train.pending {
        let detail = match (&pending.last_error, &pending.reset_asked_of) {
            (Some(err), Some(seat)) => {
                format!(
                    " ({err}; failure {}; asked {seat} to reset)",
                    pending.failures
                )
            }
            (Some(err), None) => format!(" ({err}; failure {})", pending.failures),
            (None, Some(seat)) => format!(" (asked {seat} to reset)"),
            (None, None) => String::new(),
        };
        lines.push(format!(
            "pending {:?} for #{}{detail}",
            pending.op, pending.pr
        ));
    }
    let (open, ready) = if snapshot.train.left.is_empty() {
        Default::default()
    } else {
        ready_candidates(gh, settings, repo, &snapshot.train.left).await?
    };
    let mut main = None;
    let url = settings.clone_url_for(repo);
    for left in &snapshot.train.left {
        let Some(info) = open
            .iter()
            .find(|i| i.row.repo == repo && i.row.number == left.pr)
        else {
            continue;
        };
        let at = ready
            .iter()
            .find(|c| c.number == left.pr)
            .map(|c| c.ready_at);
        if left.has_history() && main.is_none() {
            main = Some(crate::gate::main_head(gh, settings, repo).await?);
        }
        let wait = left
            .history_wait(&url, &info.row.head, main.as_deref(), gh.git_read_token())
            .await;
        let action = match (left.needs_ready(&info.row.head, at), wait) {
            (true, Some(w)) => format!("waiting for a newer Ready; {}", w.message()),
            (false, Some(w)) => w.message(),
            (true, None) => "waiting for a newer Ready".into(),
            (false, None) => {
                lines.push(format!(
                    "#{}: waiting for admission (last departure: {})",
                    left.pr,
                    left.display_reason()
                ));
                continue;
            }
        };
        lines.push(format!(
            "#{}: {action} ({})",
            left.pr,
            left.display_reason()
        ));
    }
    let opts = crate::land::LandOpts {
        gate: crate::gate::Opts {
            by: crate::intent::Lander::Coordinator,
            no_update: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let checked = crate::guard::Checked::new(gh, crate::guard::Guard::new(Some(bus), None));
    let gate = GateAdapter {
        gh: &checked,
        settings,
        bus,
        repo,
        url: &url,
        builds: None,
    };
    let mut rides = String::from("main");
    let mut ahead_rebuilding = false;
    let now = chrono::Utc::now();
    for (index, car) in snapshot.train.cars.iter().enumerate() {
        let step = if car.asked.is_some() {
            car.wait_status(now)
        } else if car.rebuild {
            "rebuild required".into()
        } else if ahead_rebuilding {
            "waiting for car ahead".into()
        } else if let Some(prior) = index.checked_sub(1).map(|i| &snapshot.train.cars[i]) {
            if hold_now(bus).await?.is_some() {
                "HOLD".into()
            } else if predecessor_head(&checked, settings, repo, prior)
                .await?
                .is_none()
            {
                "waiting for car ahead".into()
            } else {
                gate.evaluate(car.pr, &car.head, &prior.head)
                    .await?
                    .kind()
                    .word()
                    .into()
            }
        } else {
            crate::land::plan(gh, settings, Some(bus), repo, car.pr, &car.head, &opts)
                .await?
                .outcome
                .kind()
                .word()
                .into()
        };
        lines.push(format!(
            "#{} (position {}, on {rides}){}: {step} {}",
            car.pr,
            index + 1,
            if car.unproven {
                " (unproven merge; cannot reset)"
            } else {
                ""
            },
            pr_link(settings, repo, car.pr)?
        ));
        ahead_rebuilding |= car.rebuild;
        rides.push_str(&format!(" + #{}", car.pr));
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferred_ready_candidates_keep_unlisted_ready_order() {
        let candidate = |number| crate::candidates::Candidate {
            repo: "demo".into(),
            number,
            head: "a".repeat(40),
            note: crate::bot::NoteState::Ready,
            ready_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
            url: String::new(),
        };
        let mut ready = vec![candidate(1), candidate(2), candidate(3), candidate(4)];
        prioritize(&mut ready, &[4, 9, 2]);
        assert_eq!(
            ready.iter().map(|c| c.number).collect::<Vec<_>>(),
            [4, 2, 1, 3]
        );
        assert!(parse_order("4 9 4").is_err());
        assert!(parse_order("4 bad").is_err());
    }

    fn pending_for_table(result: Option<&str>, refused: bool, expired: bool) -> Pending {
        let at = if expired {
            "2026-01-01T00:00:00Z"
        } else {
            "2026-01-01T00:01:59Z"
        };
        Pending {
            op: Operation::Merge,
            pr: 1,
            from: "f".repeat(40),
            to: "a".repeat(40),
            notes: vec![],
            result: result.map(str::to_owned),
            tree: Some("b".repeat(40)),
            at: Some(at.into()),
            refused,
            failures: 0,
            last_error: None,
            last_error_at: None,
            alerted: false,
            reset_asked_of: None,
        }
    }
    fn table_case(
        open: bool,
        branch: Option<&str>,
        result: Option<&str>,
        refused: bool,
        expired: bool,
    ) -> MergeAction {
        let p = pending_for_table(result, refused, expired);
        let commit = crate::forge::CommitMeta {
            sha: "c".repeat(40),
            tree: Some("b".repeat(40)),
            parents: vec!["f".repeat(40), "a".repeat(40)],
        };
        let is_merge = branch == Some("merge");
        let actual = branch.map(|b| {
            if b == "from" {
                p.from.as_str()
            } else if b == "merge" {
                "cccccccccccccccccccccccccccccccccccccccc"
            } else {
                b
            }
        });
        settle(
            &p,
            open,
            actual,
            is_merge.then_some(&commit),
            chrono::DateTime::parse_from_rfc3339("2026-01-01T00:02:00Z")
                .unwrap()
                .into(),
        )
    }
    macro_rules! table_test {
        ($name:ident, $open:expr, $branch:expr, $result:expr, $refused:expr, $expired:expr, $expected:expr) => {
            #[test]
            fn $name() {
                assert_eq!(
                    table_case($open, $branch, $result, $refused, $expired),
                    $expected
                );
            }
        };
    }
    table_test!(
        inactive_none,
        false,
        None,
        None,
        false,
        false,
        MergeAction::RetireInactive
    );
    table_test!(
        inactive_ok,
        false,
        Some("from"),
        Some("r"),
        false,
        false,
        MergeAction::RetireInactive
    );
    table_test!(
        inactive_refused,
        false,
        Some("other"),
        None,
        true,
        false,
        MergeAction::RetireInactive
    );
    table_test!(
        merge_none,
        true,
        Some("merge"),
        None,
        false,
        false,
        MergeAction::Settle {
            head: "c".repeat(40),
            proven: false
        }
    );
    table_test!(
        merge_ok_same,
        true,
        Some("merge"),
        Some("cccccccccccccccccccccccccccccccccccccccc"),
        false,
        false,
        MergeAction::Settle {
            head: "c".repeat(40),
            proven: true
        }
    );
    table_test!(
        merge_ok_other,
        true,
        Some("merge"),
        Some("r"),
        false,
        false,
        MergeAction::Settle {
            head: "c".repeat(40),
            proven: false
        }
    );
    table_test!(
        merge_refused,
        true,
        Some("merge"),
        None,
        true,
        false,
        MergeAction::Settle {
            head: "c".repeat(40),
            proven: false
        }
    );
    table_test!(
        other_none,
        true,
        Some("other"),
        None,
        false,
        false,
        MergeAction::RetireMoved
    );
    table_test!(
        other_ok,
        true,
        Some("other"),
        Some("r"),
        false,
        false,
        MergeAction::RetireMoved
    );
    table_test!(
        other_refused,
        true,
        Some("other"),
        None,
        true,
        false,
        MergeAction::RetireMoved
    );
    table_test!(
        from_none_wait,
        true,
        Some("from"),
        None,
        false,
        false,
        MergeAction::Retry
    );
    table_test!(
        from_none_expired,
        true,
        Some("from"),
        None,
        false,
        true,
        MergeAction::Cancel
    );
    table_test!(
        from_ok_wait,
        true,
        Some("from"),
        Some("r"),
        false,
        false,
        MergeAction::Retry
    );
    table_test!(
        from_ok_expired,
        true,
        Some("from"),
        Some("r"),
        false,
        true,
        MergeAction::RetireMoved
    );
    table_test!(
        from_refused,
        true,
        Some("from"),
        None,
        true,
        false,
        MergeAction::Cancel
    );
    table_test!(
        absent_none_wait,
        true,
        None,
        None,
        false,
        false,
        MergeAction::Retry
    );
    table_test!(
        absent_none_expired,
        true,
        None,
        None,
        false,
        true,
        MergeAction::RetireMoved
    );
    table_test!(
        absent_ok_wait,
        true,
        None,
        Some("r"),
        false,
        false,
        MergeAction::Retry
    );
    table_test!(
        absent_ok_expired,
        true,
        None,
        Some("r"),
        false,
        true,
        MergeAction::RetireMoved
    );
    table_test!(
        absent_refused_wait,
        true,
        None,
        None,
        true,
        false,
        MergeAction::Retry
    );
    table_test!(
        absent_refused_expired,
        true,
        None,
        None,
        true,
        true,
        MergeAction::RetireMoved
    );

    #[tokio::test]
    async fn external_departure_authenticates_the_latest_note() {
        use crate::testutil::forgejo::Fixture;
        let head = "a".repeat(40);
        let ahead = "b".repeat(40);
        let car = Car {
            pr: 7,
            own: head.clone(),
            ready_at: String::new(),
            head: head.clone(),
            ahead: None,
            merge: None,
            asked: Some(ahead.clone()),
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        };
        let departed = async |author: &str, body: &str, car: &Car| {
            let fx = Fixture::new(&["alpha"]);
            fx.api.set(|r| {
                r.issue(7).comments = vec![serde_json::json!(
                    {"id":1,"user":{"login":author},"created_at":"2026-11-29T01:00:00Z","body":body}
                )];
            });
            let result = fx
                .run(external_departure(&fx.gh, &fx.s, "alpha", car))
                .await
                .unwrap();
            let calls = fx.api.calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(
                calls[0].path,
                format!("repos/{}/issues/7/comments", fx.s.full("alpha"))
            );
            result
        };
        let settings = crate::testutil::settings();
        let author = settings.note_authors[0].clone();
        let own = format!(
            "[{}] Sent back: alpha#7 at {} merge {}",
            settings.controller_runtime, head, ahead
        );
        assert!(!departed(&author, &own, &car).await);
        let mut reset_car = car.clone();
        reset_car.asked = None;
        assert!(!departed(&author, &format!("  {own}"), &reset_car).await);
        assert!(!departed("foreign", "[codex] Blocked: alpha#7", &car).await);
        assert!(departed(&author, "[codex] Blocked: alpha#7", &car).await);
    }

    #[test]
    fn state_round_trips_pending_operations() {
        for op in [Operation::Merge, Operation::Reset, Operation::Sendback] {
            let train = Train {
                cars: vec![Car {
                    pr: 1,
                    own: "a".repeat(40),
                    ready_at: "2026-11-29T00:00:00Z".into(),
                    head: "b".repeat(40),
                    ahead: Some("c".repeat(40)),
                    merge: Some(MergeKind::Tool),
                    asked: None,
                    asked_at: None,
                    waiting_on: None,
                    delegated: false,
                    yielded_at: None,
                    review_asked: None,
                    rebuild: false,
                    unproven: false,
                    tool_merges: vec![],
                }],
                pending: Some(Pending {
                    op,
                    pr: 1,
                    from: "b".repeat(40),
                    to: "c".repeat(40),
                    notes: vec![],
                    result: None,
                    tree: None,
                    at: None,
                    refused: false,
                    failures: 0,
                    last_error: None,
                    last_error_at: None,
                    alerted: false,
                    reset_asked_of: None,
                }),
                left: vec![],
                view: None,
            };
            let encoded = serde_json::to_string(&train).unwrap();
            assert_eq!(serde_json::from_str::<Train>(&encoded).unwrap(), train);
        }
    }

    #[test]
    fn a_written_view_follows_the_durable_state() {
        use crate::pipeline::{Entry, View};
        let head = "a".repeat(40);
        let car = |pr: u64| Car {
            pr,
            own: head.clone(),
            ready_at: "2026-12-02T00:00:00Z".into(),
            head: head.clone(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        };
        let row = |pr: u64, position: usize, car: bool, state: &str| Entry {
            repo: "alpha".into(),
            pr,
            position,
            car,
            preference: None,
            head: head.clone(),
            base: None,
            tier: None,
            author: None,
            state: state.into(),
            why: None,
            receipt: None,
            bot: None,
            builds: vec![],
            since: "20261202T000000Z".into(),
            ready: None,
            gate: None,
        };
        let mut train = Train {
            cars: vec![car(7), car(8)],
            view: Some(View {
                rows: vec![
                    row(7, 1, true, "would merge"),
                    row(8, 2, true, "waiting for build"),
                    row(9, 3, false, "not entered"),
                ],
            }),
            ..Default::default()
        };
        // A pending merge shows at once, at the moment the state is written.
        train.pending = Some(Pending {
            op: Operation::Merge,
            pr: 7,
            from: head.clone(),
            to: head.clone(),
            notes: vec![],
            result: None,
            tree: None,
            at: None,
            refused: false,
            failures: 0,
            last_error: None,
            last_error_at: None,
            alerted: false,
            reset_asked_of: None,
        });
        sync_view(&mut train, "alpha", "20261202T000001Z");
        let view = train.view.clone().unwrap();
        assert_eq!(
            (view.rows[0].state.as_str(), view.rows[0].since.as_str()),
            ("merging", "20261202T000001Z")
        );
        assert_eq!(view.rows[1].state, "waiting for build", "another car's row");
        assert_eq!(view.rows[2].state, "not entered", "a waiting row stays");
        // A car that leaves loses its car row; a new one is admitted; the waiting row
        // and the computed states of the cars that stay are kept for the next pass.
        train.pending = None;
        train.cars.remove(1);
        train.cars.push(car(10));
        sync_view(&mut train, "alpha", "20261202T000002Z");
        let view = train.view.unwrap();
        let cars: Vec<(u64, usize, String)> = view
            .rows
            .iter()
            .filter(|row| row.car)
            .map(|row| (row.pr, row.position, row.state.clone()))
            .collect();
        assert_eq!(
            cars,
            [
                (7, 1, "merging".to_string()),
                (10, 2, "admitted".to_string())
            ]
        );
        assert!(view.rows.iter().any(|row| !row.car && row.pr == 9));
    }

    #[test]
    fn admission_uses_gate_approval_and_allows_position_conflict() {
        use crate::gate::{Kind, Outcome};
        let head = "a".repeat(40);
        assert!(admits(
            &Outcome::new(Kind::Conflict, "conflict".into(), false, &head).approve()
        ));
        assert!(!admits(&Outcome::new(
            Kind::Conflict,
            "conflict".into(),
            false,
            &head
        )));
        assert!(!admits(
            &Outcome::new(Kind::Blocked, "blocked".into(), false, &head).approve()
        ));
    }

    #[test]
    fn departed_car_requires_a_new_ready_time() {
        use crate::{bot::NoteState, candidates::Candidate};
        let mut candidate = Candidate {
            repo: "alpha".into(),
            number: 7,
            head: "a".repeat(40),
            note: NoteState::Ready,
            ready_at: crate::table::parse_time("20261129T010000Z").unwrap(),
            url: String::new(),
        };
        let mut left = vec![Left {
            pr: 7,
            why: "gate blocked".into(),
            infrastructure: None,
            at: "20261129T010000Z".into(),
            restore_head: None,
            dropped_head: None,
            contaminated_head: None,
            contaminated_ahead: vec![],
            yielded: None,
        }];
        assert!(!ready_after_departure(&left, &candidate));
        left[0].infrastructure = Some(StandingReady {
            head: candidate.head.clone(),
            ready_at: candidate.ready_at.to_rfc3339(),
        });
        assert!(ready_after_departure(&left, &candidate));
        candidate.head = "b".repeat(40);
        assert!(!ready_after_departure(&left, &candidate));
        candidate.ready_at = crate::table::parse_time("20261129T010001Z").unwrap();
        assert!(ready_after_departure(&left, &candidate));
    }

    #[test]
    fn yielded_ready_uses_departure_time_only_for_the_unchanged_head() {
        let from = "a".repeat(40);
        let resolved = "b".repeat(40);
        let ready = |at| crate::table::parse_time(at);
        let left = Left {
            pr: 7,
            why: "author wait timed out".into(),
            infrastructure: None,
            at: "20261129T020000Z".into(),
            restore_head: None,
            dropped_head: None,
            contaminated_head: None,
            contaminated_ahead: vec![],
            yielded: Some(Yielded {
                from: from.clone(),
                base: "c".repeat(40),
                priority_at: Some("20261129T010000Z".into()),
                ready_after: Some("20261129T013000Z".into()),
                delegated: false,
            }),
        };
        assert!(left.needs_ready(&from, ready("20261129T015959Z")));
        assert!(!left.needs_ready(&from, ready("20261129T020001Z")));
        assert!(left.needs_ready(&resolved, ready("20261129T013000Z")));
        assert!(!left.needs_ready(&resolved, ready("20261129T015959Z")));
    }

    #[tokio::test]
    async fn train_ready_at_own_requires_a_signed_train_merge_chain() {
        use crate::exec::fake::FakeGh;
        use serde_json::json;
        let settings = crate::testutil::settings();
        let own = "a".repeat(40);
        let head = "b".repeat(40);
        let prior = "c".repeat(40);
        let at = "2026-12-02T10:00:00Z";
        let commit = |oid: &str, pr: u64, parent: &str, signer: &str, signed: bool| {
            json!({
                "oid": oid, "messageHeadline": format!("Train merge for #{pr} (own {own})"),
                "author": {"user": {"login": signer}},
                "signature": {"isValid": signed, "wasSignedByGitHub": signed},
                "parents": {"totalCount": 2, "nodes": [{"oid": parent}]}
            })
        };
        let body = format!("[codex] Ready: alpha#11 at {own}");
        let ready = json!({"body": body, "createdAt": at, "author": {"login": "octo"}});
        let sent_back = json!({"body": "[claude] Sent back: resolve conflicts",
            "createdAt": "2026-12-02T10:02:00Z", "author": {"login": "octo"}});
        let rest = json!([{"body":body,"created_at":at,"user":{"login":"octo"}}]);
        let chain =
            json!({"data":{"repository":{"object":commit(&prior, 11, &own, "octo", true)}}});
        let authored_merge = json!({"data":{"repository":{"object":{
            "oid":prior, "messageHeadline":"Resolve conflicts"
        }}}});
        for (tip, comments, parent, stands) in [
            (
                commit(&head, 11, &own, "octo", true),
                json!([ready]),
                &chain,
                true,
            ),
            (
                commit(&head, 11, &prior, "octo", true),
                json!([ready]),
                &chain,
                true,
            ),
            (
                commit(&head, 11, &prior, "octo", true),
                json!([ready]),
                &authored_merge,
                false,
            ),
            (
                commit(&head, 12, &own, "octo", true),
                json!([ready]),
                &chain,
                false,
            ),
            (
                commit(&head, 11, &own, "stranger", true),
                json!([ready]),
                &chain,
                false,
            ),
            (
                commit(&head, 11, &own, "octo", false),
                json!([ready]),
                &chain,
                false,
            ),
            (
                commit(&prior, 11, &own, "octo", true),
                json!([ready]),
                &chain,
                false,
            ),
            (
                commit(&head, 11, &own, "octo", true),
                json!([ready, sent_back]),
                &chain,
                false,
            ),
        ] {
            let batch = json!({"data":{"rateLimit":{"remaining":4900},
                "r0":{"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[{
                    "number":11, "headRefOid":head, "baseRefName":"main",
                    "commits":{"nodes":[{"commit":tip}]}, "late":{"nodes":comments}
                }]}}
            }});
            let gh = FakeGh::default()
                .on("query TrainMergeParent", &parent.to_string())
                .on("query TrainReady", &batch.to_string())
                .on("issues/11/comments?", &rest.to_string());
            let (infos, candidates) = ready_candidates(&gh, &settings, "alpha", &[])
                .await
                .unwrap();
            assert!(
                infos[0].ready_at.is_none(),
                "exact-head users still require the PR head"
            );
            if stands {
                assert_eq!(candidates.len(), 1);
                assert_eq!(candidates[0].head, head);
                assert_eq!(
                    candidates[0].ready_at,
                    crate::table::parse_time(at).unwrap()
                );
            } else {
                assert!(candidates.is_empty(), "{batch}");
            }
        }
    }

    #[tokio::test]
    async fn infrastructure_ready_survives_approval_at_own_and_an_unread_batch_gap() {
        use crate::{bot::NoteState, testutil::forgejo::Fixture};
        use serde_json::json;
        let settings = crate::testutil::settings();
        let (mut infos, _, _) = crate::table::parse_batch(
            &crate::testutil::json("coord-batch.json"),
            &["alpha".into()],
            &settings.review_bot,
            &settings.note_authors,
            &settings.owner,
            "20261201T000000Z",
        )
        .unwrap();
        let info = infos.iter_mut().find(|i| i.row.number == 11).unwrap();
        let own = info.row.head.clone();
        let t1 = info.ready_at.take().unwrap();
        info.row.head = "a".repeat(40);
        let t2 = "2026-12-01T00:00:00Z";
        info.ready_cleared = Some(t2.into());
        info.carried_ready_at = None;
        info.comment_gap = true;
        info.note = Some(NoteState::Approved);
        let left = serde_json::from_value::<Vec<Left>>(json!([{
            "pr":11, "why":"local build did not run", "at":"20261201T010000Z",
            "infrastructure":{"head":info.row.head, "ready_at":t1}
        }]))
        .unwrap();
        let comment = |user: &str, body: String, at: &str| json!({"user":{"login":user}, "body":body, "created_at":at});
        let ready = comment("octo", format!("[codex] Ready: alpha#11 at {own}"), &t1);
        let approved = comment("octo", format!("[claude] Approved at {own}"), t2);
        let sent_back = |user| {
            comment(
                user,
                "[claude] Sent back: fix it".into(),
                "2026-11-30T00:00:00Z",
            )
        };
        for (comments, stands) in [
            (json!([ready, approved]), true),
            (json!([ready, sent_back("octo"), approved]), false),
            (
                json!([
                    ready,
                    comment("octo", "[codex] Approved at deadbeef".into(), t2)
                ]),
                false,
            ),
            (
                json!([
                    ready,
                    comment("octo", "[codex] Ready at deadbeef".into(), t2)
                ]),
                false,
            ),
            (json!([ready, sent_back("stranger"), approved]), true),
            (json!([approved]), false),
        ] {
            let fx = Fixture::new(&["alpha"]);
            fx.api.set(|r| {
                r.issue(11).comments = comments
                    .as_array()
                    .unwrap()
                    .iter()
                    .zip(1..)
                    .map(|(c, id)| {
                        let mut c = c.clone();
                        c["id"] = id.into();
                        c
                    })
                    .collect();
            });
            let mut incomplete = info.clone();
            fx.run(complete_departed_ready(
                &fx.gh,
                &fx.s,
                "alpha",
                std::slice::from_mut(&mut incomplete),
                &left,
            ))
            .await
            .unwrap();
            assert_eq!(ready_candidate(&incomplete, &left).is_some(), stands);
            let calls = fx.api.calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(
                calls[0].path,
                format!("repos/{}/issues/11/comments", fx.s.full("alpha"))
            );
        }
        info.row.head = "b".repeat(40);
        assert!(!missing_carried_ready(info, &left));
        assert!(ready_candidate(info, &left).is_none());
    }

    #[test]
    fn idle_hint_is_scoped_and_expires() {
        let table = "# read 20261202T030000Z\n# train-idle\talpha\n";
        let at = |stamp| crate::table::parse_time(stamp).unwrap();
        assert!(observed_idle(table, "alpha", at("20261202T030459Z")));
        assert!(!observed_idle(table, "beta", at("20261202T030001Z")));
        assert!(!observed_idle(table, "alpha", at("20261202T030500Z")));
        assert!(!observed_idle(table, "alpha", at("20261202T025959Z")));
    }

    #[tokio::test]
    async fn only_allowed_github_authors_can_supply_ready() {
        let mut settings = crate::testutil::settings();
        settings.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
        // One complete page of the train's read.
        let mut page: serde_json::Value =
            serde_json::from_str(&crate::testutil::fixture("coord-batch.json")).unwrap();
        page["data"]["r0"]["pullRequests"]["pageInfo"] = serde_json::json!({"hasNextPage": false});
        let fixture = page.to_string();
        let allowed = crate::exec::fake::FakeGh::default().on("api graphql", &fixture);
        let (_, ready) = ready_candidates(&allowed, &settings, "alpha", &[])
            .await
            .unwrap();
        assert!(ready.iter().any(|candidate| candidate.number == 11));
        let call = &allowed.calls()[0];
        assert!(call.contains("query TrainReady") && call.contains("r0=alpha"));
        assert!(!call.contains("r1=") && !call.contains("reviewThreads"));
        let forged = fixture.replace("\"login\":\"octo\"", "\"login\":\"stranger\"");
        let foreign = crate::exec::fake::FakeGh::default().on("api graphql", &forged);
        let (_, ready) = ready_candidates(&foreign, &settings, "alpha", &[])
            .await
            .unwrap();
        assert!(!ready.iter().any(|candidate| candidate.number == 11));
    }

    #[test]
    fn pr_link_refuses_untrusted_owner_text() {
        let mut settings = crate::testutil::settings();
        settings.owner = "example\nsecret".into();
        let error = pr_link(&settings, "alpha", 7).unwrap_err().to_string();
        assert!(!error.contains("secret"));
        settings.owner = "example".into();
        assert_eq!(
            pr_link(&settings, "alpha", 7).unwrap(),
            "https://github.com/example/alpha/pull/7"
        );
    }

    #[test]
    fn invalid_repository_cannot_form_a_key() {
        assert!(key("a/b").is_err());
        assert!(legacy_key("a/b").is_err());
        assert!(key(&"r".repeat(55)).is_err());
        assert_eq!(key("hgl-ai").unwrap(), "landing.hgl-ai.t");
        assert_eq!(legacy_key("hgl-ai").unwrap(), "train.hgl-ai");
    }

    #[test]
    fn pending_legacy_json_without_failure_fields_deserializes_cleanly() {
        let from = "b".repeat(40);
        let to = "a".repeat(40);
        let legacy = format!(
            r#"{{"op":"reset","pr":1962,"from":"{from}","to":"{to}","notes":[],"result":null,"tree":null,"at":null,"refused":false}}"#
        );
        let pending: Pending = serde_json::from_str(&legacy).unwrap();
        assert_eq!(pending.op, Operation::Reset);
        assert_eq!(pending.pr, 1962);
        assert_eq!(pending.failures, 0);
        assert!(pending.last_error.is_none());
        assert!(pending.last_error_at.is_none());
        assert!(!pending.alerted);
        assert!(pending.reset_asked_of.is_none());
        let encoded = serde_json::to_string(&pending).unwrap();
        assert!(!encoded.contains("failures"));
        assert!(!encoded.contains("last_error"));
        assert!(!encoded.contains("alerted"));
        assert!(!encoded.contains("reset_asked_of"));
    }

    #[test]
    fn durable_step_reflects_reset_failure_and_author_wait() {
        let car = Car {
            pr: 1962,
            own: "a".repeat(40),
            ready_at: "2026-12-02T18:26:52Z".into(),
            head: "b".repeat(40),
            ahead: Some("c".repeat(40)),
            merge: Some(MergeKind::Tool),
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: true,
            unproven: false,
            tool_merges: vec![],
        };
        let mut pending = Pending {
            op: Operation::Reset,
            pr: 1962,
            from: car.head.clone(),
            to: car.own.clone(),
            notes: vec![],
            result: None,
            tree: None,
            at: None,
            refused: false,
            failures: 2,
            last_error: Some("reset of #1962 refused: workflow scope required".into()),
            last_error_at: Some("20261203T020000Z".into()),
            alerted: false,
            reset_asked_of: None,
        };
        assert_eq!(
            durable_step(Some(&pending), &car),
            Some((
                "rebuilding",
                "resetting the branch (reset of #1962 refused: workflow scope required)".into()
            ))
        );
        pending.reset_asked_of = Some(hgl_ai_proto::Seat::new("w15").unwrap());
        assert_eq!(
            durable_step(Some(&pending), &car),
            Some((
                "waiting for author",
                "from w15: reset branch to aaaaaaaa with lease".into()
            ))
        );
    }
}
