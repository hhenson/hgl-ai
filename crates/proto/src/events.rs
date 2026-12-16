//! Hub events (design/components/hub.md §2, §6, §8): one file-backed stream, one
//! subject per kind, no receiver. A part that decides or notices something publishes an
//! event and knows nothing of who listens; each responder reads through its own durable.
//! Migration slice E1 (hgl-ai#1006) adds the kinds, the envelope, the stream and the
//! reader; E2 adds the producers, later slices the responders.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::*;

pub mod forge;
use forge::ForgeFact;

/// The events stream.
pub const STREAM_EVENTS: &str = "HGL_EVENTS";

/// One subject per kind: `hgl.events.<kind>`.
pub const EVENTS_PREFIX: &str = "hgl.events";

/// How long an event is kept: transport, not record (hub.md §5).
pub const EVENTS_MAX_AGE: Duration = Duration::from_secs(14 * 86_400);

/// `Nats-Msg-Id` deduplication window; the event's `id` is the message id, so a retry
/// or a redelivery is dropped (hub.md §1, §6).
pub const EVENTS_DUPLICATE_WINDOW: Duration = Duration::from_secs(86_400);

/// Current event envelope version.
pub const EVENT_VERSION: u32 = 1;

/// Longest event id (subject-safe tokens only).
pub const EVENT_ID_MAX: usize = 160;

/// Longest `progress` text an event carries: the run's state, short enough for the
/// controller's batch and one note-sized record.
pub const EVENT_PROGRESS_MAX: usize = 4 << 10;

/// Longest `why` text an [`EventEnding::StartFailed`] carries.
pub const EVENT_WHY_MAX: usize = 512;

string_enum!(
    /// The kinds of hub event (hub.md §2 and the events table). None names a receiver.
    EventKind, "event kind", {
    Ready => "ready",
    Receipt => "receipt",
    Verdict => "verdict",
    #[serde(rename = "not-run")]
    NotRun => "not-run",
    Blocked => "blocked",
    Question => "question",
    Merged => "merged",
    Escaped => "escaped",
    Failed => "failed",
    #[serde(rename = "soft-limit")]
    SoftLimit => "soft-limit",
    #[serde(rename = "allowance-spent")]
    AllowanceSpent => "allowance-spent",
    Run => "run",
    Usage => "usage",
    Stall => "stall",
    Tick => "tick",
    #[serde(rename = "decision-routing")]
    DecisionRouting => "decision-routing",
    #[serde(rename = "decision-controller")]
    DecisionController => "decision-controller",
    #[serde(rename = "decision-owner")]
    DecisionOwner => "decision-owner",
    Gate => "gate",
    Issue => "issue",
    Comment => "comment",
    Review => "review",
    Push => "push",
    #[serde(rename = "pull-request")]
    PullRequest => "pull-request",
});

impl EventKind {
    /// The kind's one subject, `hgl.events.<kind>`.
    pub fn subject(self) -> String {
        format!("{EVENTS_PREFIX}.{}", self.as_str())
    }

    /// Kinds inherently about a code revision (hub.md §2): an event of one of these
    /// kinds must name the repository and the exact 40-character commit. The other
    /// kinds are about a run, a seat, a host, a schedule or a decision, which may or
    /// may not touch code.
    pub fn needs_code(self) -> bool {
        matches!(
            self,
            EventKind::Ready
                | EventKind::Receipt
                | EventKind::Verdict
                | EventKind::NotRun
                | EventKind::Merged
                | EventKind::Escaped
                | EventKind::Gate
                | EventKind::Review
                | EventKind::Push
        )
    }
}

/// Hourly off-host backup schedule and its dedicated responder.
pub const FORGE_BACKUP_SCHEDULE: &str = "forge-backup";

/// The responders hub.md names ("Events and who listens"), plus the state projector:
/// the provisioning makes each its own durable [`responder_consumer`], so an event
/// published while a responder is away waits there and is delivered once when the
/// responder reads it (hub.md §6). A responder whose service does not exist yet
/// (the forge adaptor, the usage service, the notifier, the state projector) has its
/// durable waiting for it.
pub const EVENT_RESPONDERS: [&str; 17] = [
    crate::host::DEPLOY_SCHEDULE,
    "coordinator",
    "console",
    "controller",
    "notifier",
    "pin-updater",
    "recipe-refresher",
    "watcher",
    "forge-adaptor",
    "usage-service",
    "state-projector",
    FORGE_BACKUP_SCHEDULE,
    crate::timer::SCHEDULE_FORGE_DOCTOR,
    crate::timer::SCHEDULE_RELEASE_BACK,
    crate::timer::SCHEDULE_FLEET_HEALTH,
    crate::timer::SCHEDULE_NIGHTLY,
    crate::timer::SCHEDULE_GATE_SPEED,
];

/// A responder's durable consumer name on `HGL_EVENTS`: `ev-<responder>`.
pub fn responder_consumer(name: &str) -> String {
    format!("ev-{name}")
}

/// The publisher's stamp: a seat, or a service (the forge adaptor, the usage service,
/// the watcher, the scheduler, a host). 1 to 63 lowercase letters, digits or `._-`,
/// starting with a letter or digit, as seat names and host labels may (hgl-ai#1587).
pub fn check_publisher(p: &str) -> Result<(), ProtoError> {
    let ok = (1..=63).contains(&p.len())
        && p.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && p.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(ProtoError::Note(format!(
            "publisher {p:?}: 1 to 63 lowercase letters, digits or ._- starting with a letter or digit"
        )))
    }
}

/// The task a run carried (roles.md 8): `repo#issue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventTask {
    pub repo: String,
    pub issue: u64,
}

/// The note a run handled: its stream sequence, kind and sender.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventNoteRef {
    pub seq: u64,
    pub kind: Kind,
    pub from: Seat,
}

/// The limit a run was stopped at (seats.md 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EventLimit {
    Time,
    Memory,
}

impl fmt::Display for EventLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EventLimit::Time => f.write_str("time limit"),
            EventLimit::Memory => f.write_str("memory limit"),
        }
    }
}

/// How a run ended (seats.md 6, roles.md 8): a crash, a stop at a limit, a start that
/// failed, or a spent allowance. `done` publishes no event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum EventEnding {
    /// The runtime exited non-zero; the status is absent when the bridge never saw it
    /// (a turn task that panicked, or a process that could not start).
    Crashed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit: Option<i32>,
        /// What went wrong when the exit status does not say: a runtime that ended
        /// well but left its task without a handoff (hgl-ai#1864). Older readers
        /// ignore it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<String>,
    },
    /// The hard limit of the run stopped it.
    Limit { limit: EventLimit },
    /// The runtime could not be started this time, and this was the last attempt.
    StartFailed { why: String },
    /// The authenticated controller answered a soft-limit warning with `end`.
    ControllerEnded { reason: String },
    /// The vendor refused the run because the account's allowance is spent.
    AllowanceSpent,
}

impl EventEnding {
    /// The `failed` event a run's ending publishes; `allowance-spent` has its own kind.
    pub fn kind(&self) -> EventKind {
        match self {
            EventEnding::AllowanceSpent => EventKind::AllowanceSpent,
            EventEnding::Crashed { .. }
            | EventEnding::Limit { .. }
            | EventEnding::StartFailed { .. }
            | EventEnding::ControllerEnded { .. } => EventKind::Failed,
        }
    }
}

/// A retry a written rule scheduled (seats.md 6): the rule's cause, the attempt that
/// just failed, how many retries the rule allows, and the wait before the next one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRetry {
    pub cause: String,
    pub attempt: u32,
    pub count: u32,
    /// Seconds; the event is about the run, not the transport.
    pub wait_secs: u64,
}

/// The commits recorded when a pull request was merged into main.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventMerge {
    pub merge_commit: String,
    pub resulting_main: String,
}

fn check_merge_sha(field: &str, sha: &str) -> Result<(), ProtoError> {
    if check_head(sha).is_err() || sha.bytes().all(|b| b == b'0') {
        return Err(ProtoError::Note(format!(
            "a merge needs a nonzero full commit SHA for {field}"
        )));
    }
    Ok(())
}

fn merge_event_id(repo: &str, pr: u64, merge_commit: &str) -> String {
    let key = format!("{repo}\0{pr}\0{merge_commit}");
    format!(
        "merged-{}",
        &hex::encode(Sha256::digest(key.as_bytes()))[..24]
    )
}

/// A validated merge into the configured main branch, independent of its source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeFact {
    repo: String,
    pr: u64,
    head: String,
    merge: EventMerge,
}

impl MergeFact {
    /// `repo` is the configured repository key used by landed notes.
    pub fn new(
        repo: &str,
        pr: u64,
        head: &str,
        merge_commit: &str,
        resulting_main: &str,
    ) -> Result<Self, ProtoError> {
        crate::build::check_repo(repo)?;
        if pr == 0 {
            return Err(ProtoError::Note(
                "a merge needs a pull request number".into(),
            ));
        }
        check_merge_sha("head", head)?;
        check_merge_sha("merge commit", merge_commit)?;
        check_merge_sha("resulting main", resulting_main)?;
        Ok(Self {
            repo: repo.to_owned(),
            pr,
            head: head.to_owned(),
            merge: EventMerge {
                merge_commit: merge_commit.to_owned(),
                resulting_main: resulting_main.to_owned(),
            },
        })
    }

    pub fn into_event(self, at: String, by: String) -> Event {
        let id = merge_event_id(&self.repo, self.pr, &self.merge.merge_commit);
        let mut event = Event::new(id, at, by, EventKind::Merged);
        event.repo = Some(self.repo);
        event.pr = Some(self.pr);
        event.commit = Some(self.head);
        event.merge = Some(self.merge);
        event
    }
}

/// One hub event: a stable `id`, the publisher's `at` and `by` stamps, one [`EventKind`],
/// and, for an event about code, the repository and the exact 40-character commit.
/// A run event adds its role's task, the note it handled, how it ended, the progress so
/// far and, when a rule retries it, that retry. A code decision may distinguish its pull
/// request from its task. A `tick` event carries its [`TickEvent`] payload; `usage` and
/// `allowance-spent` carry their records. No field names a receiver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub v: u32,
    pub id: String,
    pub at: String,
    pub by: String,
    pub kind: EventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// For a merged event, the head of the merged pull request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Pull request number when the note or build names one; distinct from its task issue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    /// Legacy merged events stored before A1a can omit this payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<EventMerge>,
    /// Normalized provider facts. Older issue, comment, review and push envelopes may omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge: Option<ForgeFact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<EventTask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<EventNoteRef>,
    /// The exact running turn a soft-limit warning belongs to. Warnings written by R3a
    /// omit it and remain readable, but cannot be answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ending: Option<EventEnding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<EventRetry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tick: Option<TickEvent>,
    /// The observation carried by a `usage` event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageRecord>,
    /// The refused turn carried by an `allowance-spent` event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<QuotaRefusal>,
}

/// Payload of a [`EventKind::Tick`] event (design/components/scheduler.md, hgl-ai#1018).
/// A schedule publishes only a tick naming itself; `not_after` lets a reader drop a stale
/// tick, and `manual` marks a tick started by an explicit trigger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickEvent {
    /// The registered schedule name (`TimerName`).
    pub schedule: String,
    /// Monotonic per-schedule tick sequence number (starts at 1).
    pub seq: u64,
    /// The slot instant (`YYYYMMDDTHHMMSSZ`), or the trigger instant when `manual`.
    pub due: String,
    /// Expiry instant (`YYYYMMDDTHHMMSSZ`): a reader may drop a stale tick past this.
    pub not_after: String,
    /// True when produced by an explicit manual trigger (`hgl-ai schedule trigger` or console).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manual: bool,
}

impl TickEvent {
    pub fn check(&self) -> Result<(), ProtoError> {
        crate::timer::TimerName::new(&self.schedule)?;
        if self.seq == 0 {
            return Err(ProtoError::Note("tick seq must be at least 1".into()));
        }
        let due = parse_stamp(&self.due).ok_or_else(|| {
            ProtoError::Note(format!(
                "tick due {:?}: expected YYYYMMDDTHHMMSSZ",
                self.due
            ))
        })?;
        let not_after = parse_stamp(&self.not_after).ok_or_else(|| {
            ProtoError::Note(format!(
                "tick not_after {:?}: expected YYYYMMDDTHHMMSSZ",
                self.not_after
            ))
        })?;
        if not_after < due {
            return Err(ProtoError::Note(
                "tick not_after must not precede due".into(),
            ));
        }
        Ok(())
    }
}

impl Event {
    pub fn new(id: String, at: String, by: String, kind: EventKind) -> Event {
        Event {
            v: EVENT_VERSION,
            id,
            at,
            by,
            kind,
            repo: None,
            commit: None,
            pr: None,
            merge: None,
            forge: None,
            task: None,
            note: None,
            turn: None,
            ending: None,
            progress: None,
            retry: None,
            tick: None,
            usage: None,
            refusal: None,
        }
    }

    /// The receiver-less event published beside today's note. Its id is the note's stable
    /// message id, so resending or routing the same note cannot duplicate the event. A merge
    /// instead keys its id to the repository, PR and merge commit, never a recipient or tree.
    pub fn for_note(note: &Note) -> Option<Event> {
        let kind = match note.kind {
            Kind::Ready => EventKind::Ready,
            Kind::Receipt => EventKind::Receipt,
            Kind::Blocked => EventKind::Blocked,
            Kind::Landed => EventKind::Merged,
            _ => return None,
        };
        let mut event = if kind == EventKind::Merged {
            let merge = note.base.as_deref()?;
            MergeFact::new(
                note.repo.as_deref()?,
                note.pr?,
                note.head.as_deref()?,
                merge,
                merge,
            )
            .ok()?
            .into_event(note.created_at.clone(), note.sender.to_string())
        } else {
            let mut event = Event::new(
                note.msg_id(),
                note.created_at.clone(),
                note.sender.to_string(),
                kind,
            );
            event.repo = note.repo.clone();
            event.commit = note.head.clone();
            if matches!(kind, EventKind::Ready | EventKind::Receipt) && note.issue > 0 {
                event.pr = Some(note.issue);
            }
            event
        };
        event.task = note
            .ready_authors
            .as_ref()
            .map(|authors| authors.task.clone())
            .or_else(|| note.task())
            .map(|task| EventTask {
                repo: task.repo,
                issue: task.issue,
            });
        Some(event)
    }

    pub fn for_usage(record: &UsageRecord) -> Event {
        let mut event = Event::new(
            format!(
                "usage-{}-{}-{}",
                record.runtime, record.account, record.observed_at
            ),
            record.collected_at.clone(),
            record.host.clone(),
            EventKind::Usage,
        );
        event.usage = Some(record.clone());
        event
    }

    pub fn for_refusal(turn_id: &str, refusal: &QuotaRefusal) -> Event {
        let digest = hex::encode(Sha256::digest(
            format!("{turn_id}\0{}", refusal.at).as_bytes(),
        ));
        let mut event = Event::new(
            format!("allowance-spent-{}", &digest[..24]),
            refusal.at.clone(),
            refusal.seat.to_string(),
            EventKind::AllowanceSpent,
        );
        event.ending = Some(EventEnding::AllowanceSpent);
        event.refusal = Some(refusal.clone());
        event
    }

    /// A running turn that passed its soft time limit (seats.md 5). R3a's first-warning
    /// id remains the turn's, so a repeated publication is one event. A renewed warning
    /// adds its sequence to the hash. The publisher adds the role's task, triggering note
    /// and progress; there is no ending, as the run goes on.
    pub fn for_soft_limit(turn_id: &str, at: String, by: String) -> Event {
        Self::for_soft_limit_warning(turn_id, 1, at, by)
    }

    pub fn for_soft_limit_warning(turn_id: &str, warning: u64, at: String, by: String) -> Event {
        assert!(warning > 0, "soft-limit warning sequence starts at one");
        let key = if warning == 1 {
            turn_id.to_string()
        } else {
            format!("{turn_id}\0{warning}")
        };
        let digest = hex::encode(Sha256::digest(key.as_bytes()));
        let mut event = Event::new(
            format!("soft-limit-{}", &digest[..24]),
            at,
            by,
            EventKind::SoftLimit,
        );
        event.turn = Some(turn_id.to_string());
        event
    }

    /// Validate the envelope before it is published or after it is read.
    pub fn check(&self) -> Result<(), ProtoError> {
        if self.v != EVENT_VERSION {
            return Err(ProtoError::Note(format!("unsupported version {}", self.v)));
        }
        let id = self.id.as_bytes();
        let id_ok = !id.is_empty()
            && id.len() <= EVENT_ID_MAX
            && id
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        if !id_ok {
            return Err(ProtoError::Note(format!(
                "event id {:?}: 1 to {EVENT_ID_MAX} letters, digits, - or _",
                self.id
            )));
        }
        check_stamp(&self.at)?;
        check_publisher(&self.by)?;
        if let Some(repo) = &self.repo {
            crate::build::check_repo(repo)?;
        }
        if let Some(commit) = &self.commit {
            if self.repo.is_none() {
                return Err(ProtoError::Note(
                    "an event with a commit must name the repository".into(),
                ));
            }
            check_head(commit)?;
        }
        if self.kind.needs_code() && (self.repo.is_none() || self.commit.is_none()) {
            return Err(ProtoError::Note(format!(
                "a `{}` event names the repository and the exact commit",
                self.kind
            )));
        }
        if self.pr == Some(0) || (self.pr.is_some() && self.repo.is_none()) {
            return Err(ProtoError::Note(
                "an event pull request names a nonzero number and its repository".into(),
            ));
        }
        if let Some(merge) = &self.merge {
            let (EventKind::Merged, Some(repo), Some(pr), Some(head)) =
                (self.kind, &self.repo, self.pr, &self.commit)
            else {
                return Err(ProtoError::Note(
                    "a merge payload needs a merged event with a repository, PR and head".into(),
                ));
            };
            check_merge_sha("head", head)?;
            check_merge_sha("merge commit", &merge.merge_commit)?;
            check_merge_sha("resulting main", &merge.resulting_main)?;
            if self.id != merge_event_id(repo, pr, &merge.merge_commit) {
                return Err(ProtoError::Note("event id does not match the merge".into()));
            }
        }
        if let Some(fact) = &self.forge {
            fact.check_event(self)?;
        } else if self.kind == EventKind::PullRequest {
            return Err(ProtoError::Note(
                "a pull-request event needs its forge fact".into(),
            ));
        }
        match (self.kind == EventKind::Tick, &self.tick) {
            (true, Some(t)) => t.check()?,
            (true, None) => {
                return Err(ProtoError::Note(
                    "a `tick` event must carry its tick payload".into(),
                ));
            }
            (false, Some(_)) => {
                return Err(ProtoError::Note(format!(
                    "a `{}` event must not carry a tick payload",
                    self.kind
                )));
            }
            (false, None) => {}
        }
        match (self.kind == EventKind::Usage, &self.usage) {
            (true, Some(record)) => record.validate()?,
            (true, None) => {
                return Err(ProtoError::Note(
                    "a `usage` event must carry its usage record".into(),
                ));
            }
            (false, Some(_)) => {
                return Err(ProtoError::Note(format!(
                    "a `{}` event must not carry a usage record",
                    self.kind
                )));
            }
            (false, None) => {}
        }
        if self.kind != EventKind::AllowanceSpent && self.refusal.is_some() {
            return Err(ProtoError::Note(format!(
                "a `{}` event must not carry a quota refusal",
                self.kind
            )));
        }
        if let Some(refusal) = &self.refusal {
            refusal.validate()?;
        }
        if let Some(task) = &self.task {
            crate::build::check_repo(&task.repo)?;
            if task.issue == 0 {
                return Err(ProtoError::Note("an event task names an issue".into()));
            }
        }
        if let Some(note) = &self.note
            && note.seq == 0
        {
            return Err(ProtoError::Note(
                "an event note names a stream sequence".into(),
            ));
        }
        if let Some(turn) = &self.turn {
            let valid = self.kind == EventKind::SoftLimit
                && (1..=256).contains(&turn.len())
                && turn
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-_@".contains(&b));
            if !valid {
                return Err(ProtoError::Note(
                    "only a soft-limit event names its valid running turn".into(),
                ));
            }
        }
        if let Some(progress) = &self.progress {
            if progress.len() > EVENT_PROGRESS_MAX {
                return Err(ProtoError::Note(format!(
                    "event progress is {} bytes; the limit is {EVENT_PROGRESS_MAX}",
                    progress.len()
                )));
            }
            if progress.contains('\0') {
                return Err(ProtoError::Note(
                    "event progress carries a NUL character".into(),
                ));
            }
        }
        match &self.ending {
            Some(ending) => {
                if ending.kind() != self.kind {
                    return Err(ProtoError::Note(format!(
                        "a `{}` ending is published as `{}`",
                        ending.kind(),
                        self.kind
                    )));
                }
                if let EventEnding::StartFailed { why } = ending
                    && (why.trim().is_empty() || why.len() > EVENT_WHY_MAX)
                {
                    return Err(ProtoError::Note(format!(
                        "a start failure names 1 to {EVENT_WHY_MAX} bytes of why"
                    )));
                }
                if let EventEnding::Crashed { why: Some(why), .. } = ending
                    && (why.trim().is_empty() || why.len() > EVENT_WHY_MAX)
                {
                    return Err(ProtoError::Note(format!(
                        "a crash that says why names 1 to {EVENT_WHY_MAX} bytes"
                    )));
                }
                if let EventEnding::ControllerEnded { reason } = ending
                    && (reason.trim().is_empty()
                        || reason.len() > crate::soft_limit::SOFT_LIMIT_REASON_MAX
                        || reason.contains('\0'))
                {
                    return Err(ProtoError::Note(format!(
                        "a controller-ended run names 1 to {} bytes of reason without NUL",
                        crate::soft_limit::SOFT_LIMIT_REASON_MAX
                    )));
                }
            }
            None => {
                if matches!(self.kind, EventKind::Failed | EventKind::AllowanceSpent) {
                    return Err(ProtoError::Note(format!(
                        "a `{}` event says how the run ended",
                        self.kind
                    )));
                }
                if self.retry.is_some() {
                    return Err(ProtoError::Note("only a failed run is retried".into()));
                }
            }
        }
        if let Some(retry) = &self.retry {
            if retry.count == 0 || retry.attempt == 0 || retry.attempt > retry.count {
                return Err(ProtoError::Note(format!(
                    "retry {}/{}: attempt is 1 to the rule's count, which is at least 1",
                    retry.attempt, retry.count
                )));
            }
            if retry.cause.is_empty() || retry.cause.len() > 64 {
                return Err(ProtoError::Note(
                    "a retry names its rule's cause in 1 to 64 bytes".into(),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tick() -> TickEvent {
        TickEvent {
            schedule: "watch".into(),
            seq: 1,
            due: "20261205T041000Z".into(),
            not_after: "20261205T041500Z".into(),
            manual: false,
        }
    }

    fn event(kind: EventKind) -> Event {
        let ending = match kind {
            EventKind::Failed => Some(EventEnding::Crashed {
                exit: Some(2),
                why: None,
            }),
            EventKind::AllowanceSpent => Some(EventEnding::AllowanceSpent),
            _ => None,
        };
        Event {
            v: EVENT_VERSION,
            id: "w5-20261205T041100Z-ready-365".into(),
            at: "20261205T041100Z".into(),
            by: "w5".into(),
            kind,
            repo: Some("hgl-ai".into()),
            commit: Some("f53393f1a64070639cdb34a8ad9ef0a752ce3101".into()),
            pr: None,
            merge: None,
            forge: None,
            task: None,
            note: None,
            turn: None,
            ending,
            progress: None,
            retry: None,
            tick: (kind == EventKind::Tick).then(sample_tick),
            usage: None,
            refusal: None,
        }
    }

    #[test]
    fn every_kind_round_trips_and_has_its_own_subject() {
        let mut subjects = Vec::new();
        for kind in EventKind::ALL {
            let e = event(*kind);
            let wire = serde_json::to_string(&e).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&wire).unwrap(), e);
            assert_eq!(e.kind.as_str().parse::<EventKind>().unwrap(), *kind);
            let subject = kind.subject();
            assert!(subject.starts_with("hgl.events."));
            assert!(!subject[11..].contains('.'));
            subjects.push(subject);
        }
        subjects.sort();
        subjects.dedup();
        assert_eq!(subjects.len(), EventKind::ALL.len(), "one subject per kind");
    }

    #[test]
    fn checks_hold_the_envelope_to_shape() {
        event(EventKind::Ready).check().unwrap();
        // An unscoped kind (a run, a tick, a question) needs no repo or commit.
        for kind in [EventKind::Run, EventKind::Tick, EventKind::Question] {
            assert!(
                Event {
                    repo: None,
                    commit: None,
                    ..event(kind)
                }
                .check()
                .is_ok(),
                "{kind}"
            );
        }

        let bad_version = Event {
            v: 2,
            ..event(EventKind::Ready)
        };
        assert!(
            bad_version
                .check()
                .unwrap_err()
                .to_string()
                .contains("version")
        );

        for (field, value) in [
            ("id", String::new()),
            ("id", "x".repeat(EVENT_ID_MAX + 1)),
            ("id", "has a space".into()),
            ("at", "20261205T041100".into()),
            ("at", "20261305T041100Z".into()),
            ("at", "20261205T246100Z".into()),
            ("by", String::new()),
            ("by", "W5".into()),
            ("by", "-abc".into()),
            ("by", "x".repeat(64)),
            ("commit", "8a5c3d26".into()),
            ("commit", "F53393F1A64070639CDB34A8AD9EF0A752CE3101".into()),
            ("repo", "no-such/repo..x".into()),
        ] {
            let mut e = event(EventKind::Ready);
            match field {
                "id" => e.id = value.clone(),
                "at" => e.at = value.clone(),
                "by" => e.by = value.clone(),
                "commit" => e.commit = Some(value.clone()),
                "repo" => e.repo = Some(value.clone()),
                _ => unreachable!(),
            }
            assert!(e.check().is_err(), "{field} {value:?}");
        }
    }

    /// A code-scoped kind names the repository and the exact commit; a commit without
    /// a repository is invalid on any kind.
    #[test]
    fn code_scoped_kinds_require_the_repository_and_the_exact_commit() {
        for kind in EventKind::ALL.iter().copied().filter(|k| k.needs_code()) {
            assert!(
                Event {
                    repo: None,
                    commit: None,
                    ..event(kind)
                }
                .check()
                .is_err(),
                "{kind} without code"
            );
            assert!(
                Event {
                    commit: None,
                    ..event(kind)
                }
                .check()
                .is_err(),
                "{kind} without a commit"
            );
            assert!(
                Event {
                    repo: None,
                    ..event(kind)
                }
                .check()
                .is_err(),
                "{kind} without a repository"
            );
            assert!(event(kind).check().is_ok(), "{kind} with both");
        }
        // A commit never travels without its repository, whatever the kind.
        assert!(
            Event {
                repo: None,
                ..event(EventKind::Run)
            }
            .check()
            .is_err()
        );
    }

    #[test]
    fn responders_have_distinct_subject_safe_consumers() {
        let mut names = Vec::new();
        for r in EVENT_RESPONDERS {
            let c = responder_consumer(r);
            assert!(
                c.len() > 3
                    && c.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "{r}"
            );
            names.push(c);
        }
        names.sort();
        names.dedup();
        assert_eq!(
            names.len(),
            EVENT_RESPONDERS.len(),
            "one durable per responder"
        );
    }

    /// A failed run says how it ended, carries its task, the note it handled and the
    /// progress so far; a retry names its rule and the attempt within the rule's count.
    #[test]
    fn run_events_carry_the_task_note_ending_and_retry() {
        let failed = Event {
            task: Some(EventTask {
                repo: "hgl-ai".into(),
                issue: 40,
            }),
            note: Some(EventNoteRef {
                seq: 12,
                kind: Kind::Assign,
                from: Seat::new("claude").unwrap(),
            }),
            ending: Some(EventEnding::Crashed {
                exit: Some(2),
                why: None,
            }),
            progress: Some("turn 3: two files edited, nothing pushed".into()),
            retry: Some(EventRetry {
                cause: "network".into(),
                attempt: 1,
                count: 2,
                wait_secs: 30,
            }),
            ..event(EventKind::Failed)
        };
        failed.check().unwrap();
        assert_eq!(
            serde_json::from_str::<Event>(&serde_json::to_string(&failed).unwrap()).unwrap(),
            failed
        );

        // The ending kind decides the event kind, and both must be present. The
        // diagnostic names the ending's kind first, then the event's.
        let mut e = event(EventKind::Failed);
        e.ending = Some(EventEnding::AllowanceSpent);
        let err = e.check().unwrap_err().to_string();
        assert!(
            err.contains("a `allowance-spent` ending is published as `failed`"),
            "{err}"
        );
        e.ending = None;
        assert!(
            e.check()
                .unwrap_err()
                .to_string()
                .contains("how the run ended")
        );
        let mut e = event(EventKind::AllowanceSpent);
        e.ending = Some(EventEnding::Limit {
            limit: EventLimit::Memory,
        });
        assert!(e.check().is_err());
        let mut e = event(EventKind::Ready);
        e.retry = Some(EventRetry {
            cause: "network".into(),
            attempt: 1,
            count: 1,
            wait_secs: 1,
        });
        assert!(e.check().is_err(), "a ready is not retried");

        // A retry's attempt lies inside its rule's count; it names the rule.
        for (attempt, count) in [(0, 1), (2, 1), (1, 0)] {
            let mut e = event(EventKind::Failed);
            e.retry = Some(EventRetry {
                cause: "network".into(),
                attempt,
                count,
                wait_secs: 0,
            });
            assert!(e.check().is_err(), "{attempt}/{count}");
        }
        let mut e = event(EventKind::Failed);
        e.retry = Some(EventRetry {
            cause: String::new(),
            attempt: 1,
            count: 1,
            wait_secs: 0,
        });
        assert!(e.check().is_err());

        // The task, note and progress are bounded and shaped.
        let mut e = event(EventKind::Failed);
        e.task = Some(EventTask {
            repo: "no-such/repo..x".into(),
            issue: 1,
        });
        assert!(e.check().is_err());
        e.task = Some(EventTask {
            repo: "hgl-ai".into(),
            issue: 0,
        });
        assert!(e.check().is_err());
        let mut e = event(EventKind::Failed);
        e.progress = Some("x".repeat(EVENT_PROGRESS_MAX + 1));
        assert!(e.check().is_err());
        let mut e = event(EventKind::Failed);
        e.note = Some(EventNoteRef {
            seq: 0,
            kind: Kind::Assign,
            from: Seat::new("w5").unwrap(),
        });
        assert!(e.check().is_err());
    }

    #[test]
    fn note_sidecars_carry_the_notes_identity() {
        const MERGE: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
        for (note_kind, event_kind) in [
            (Kind::Ready, EventKind::Ready),
            (Kind::Receipt, EventKind::Receipt),
            (Kind::Blocked, EventKind::Blocked),
            (Kind::Landed, EventKind::Merged),
        ] {
            let mut note = Note::new(
                Seat::new("w5").unwrap(),
                Seat::new("controller").unwrap(),
                note_kind,
                "decided",
            );
            note.created_at = "20261205T041100Z".into();
            note.repo = Some("hgl-ai".into());
            note.issue = 365;
            note.head = Some("f53393f1a64070639cdb34a8ad9ef0a752ce3101".into());
            note.pr = (note_kind == Kind::Landed).then_some(365);
            note.base = (note_kind == Kind::Landed).then(|| MERGE.into());
            let event = Event::for_note(&note).unwrap();
            if note_kind == Kind::Landed {
                assert_ne!(event.id, note.msg_id());
            } else {
                assert_eq!(event.id, note.msg_id());
            }
            assert_eq!(event.at, note.created_at);
            assert_eq!(event.by, note.sender.as_str());
            assert_eq!(event.kind, event_kind);
            assert_eq!(event.repo, note.repo);
            assert_eq!(event.commit, note.head);
            assert_eq!(event.pr, (note_kind != Kind::Blocked).then_some(365));
            assert_eq!(event.task.as_ref().unwrap().issue, 365);
            event.check().unwrap();
        }
        let mut landed = Note::new(
            Seat::new("controller").unwrap(),
            Seat::broadcast(),
            Kind::Landed,
            "merged",
        );
        landed.created_at = "20261205T041100Z".into();
        landed.repo = Some("hgl-ai".into());
        landed.issue = 1007;
        landed.pr = Some(365);
        landed.head = Some("f53393f1a64070639cdb34a8ad9ef0a752ce3101".into());
        landed.base = Some(MERGE.into());
        let event = Event::for_note(&landed).unwrap();
        let legacy: Event =
            serde_json::from_str(include_str!("../tests/fixtures/legacy-merged-event.json"))
                .unwrap();
        legacy.check().unwrap();
        assert_eq!(
            event.merge.as_ref().unwrap(),
            &EventMerge {
                merge_commit: MERGE.into(),
                resulting_main: MERGE.into(),
            }
        );
        assert_eq!(
            Event {
                merge: None,
                ..event.clone()
            },
            legacy
        );
        assert_eq!(event.pr, Some(365));
        assert_eq!(event.task.as_ref().unwrap().issue, 1007);
        let mut other_recipient = landed.clone();
        other_recipient.recipient = Seat::new("w5").unwrap();
        assert_eq!(event.id, Event::for_note(&other_recipient).unwrap().id);
        let mut review_cleanup = landed.clone();
        review_cleanup.issue = 365;
        assert_eq!(event.id, Event::for_note(&review_cleanup).unwrap().id);
        let mut incomplete = landed.clone();
        incomplete.base = None;
        assert!(Event::for_note(&incomplete).is_none());

        let mut ready = Note::new(
            Seat::new("w5").unwrap(),
            Seat::new("controller").unwrap(),
            Kind::Ready,
            "ready",
        );
        ready.repo = Some("hgl-ai".into());
        ready.issue = 365;
        ready.head = landed.head;
        ready.ready_authors = Some(ReadyAuthors {
            task: TaskKey {
                repo: "hgl-ai".into(),
                issue: 1007,
            },
            families: vec![Family::Kimi],
        });
        let event = Event::for_note(&ready).unwrap();
        assert_eq!(event.pr, Some(365));
        assert_eq!(event.task.unwrap().issue, 1007);
        assert!(
            Event::for_note(&Note::new(
                Seat::new("w5").unwrap(),
                Seat::new("controller").unwrap(),
                Kind::Note,
                "not a decision",
            ))
            .is_none()
        );
    }

    #[test]
    fn merged_payload_requires_valid_shas_and_the_fact_identity() {
        let merge = "a".repeat(40);
        let main = "b".repeat(40);
        let head = "c".repeat(40);
        let event = MergeFact::new("alpha", 7, &head, &merge, &main)
            .unwrap()
            .into_event("20261205T041100Z".into(), "lander".into());
        event.check().unwrap();
        let wire = serde_json::to_string(&event).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&wire).unwrap(), event);

        for pointer in ["/commit", "/merge/merge_commit", "/merge/resulting_main"] {
            for invalid in ["1234".into(), "0".repeat(40)] {
                let mut wire = serde_json::to_value(&event).unwrap();
                *wire.pointer_mut(pointer).unwrap() = invalid.into();
                let bad: Event = serde_json::from_value(wire).unwrap();
                assert!(bad.check().is_err(), "{pointer}");
            }
        }
        let mut bad = event.clone();
        bad.kind = EventKind::Ready;
        assert!(bad.check().is_err());
        let mut bad = event.clone();
        bad.pr = None;
        assert!(bad.check().is_err());
        let mut bad = event.clone();
        bad.id = "a-different-event".into();
        assert!(bad.check().is_err());
        let mut wire = serde_json::to_value(&event).unwrap();
        wire["merge"]
            .as_object_mut()
            .unwrap()
            .remove("resulting_main");
        assert!(serde_json::from_value::<Event>(wire).is_err());
    }

    #[test]
    fn usage_and_allowance_events_carry_their_records() {
        let usage = UsageRecord {
            runtime: Runtime::Codex,
            profile: None,
            account: account_fingerprint("account"),
            label: None,
            host: "host-1".into(),
            plan: None,
            observed_at: "20261205T041000Z".into(),
            collected_at: "20261205T041100Z".into(),
            source_age_s: 0,
            buckets: vec![],
            exhaustion: vec![],
            limit_reached: None,
            unparsed: vec![],
            replaced_by: None,
        };
        let event = Event::for_usage(&usage);
        event.check().unwrap();
        assert_eq!(event.usage, Some(usage.clone()));
        assert_eq!(event.by, "host-1");
        assert!(event.id.starts_with("usage-codex-"));
        assert!(
            Event::new("usage-missing".into(), event.at, event.by, EventKind::Usage)
                .check()
                .is_err()
        );

        let refusal = QuotaRefusal {
            profile: None,
            runtime: Runtime::Codex,
            account: usage.account,
            host: "host-1".into(),
            seat: Seat::new("w5").unwrap(),
            family: Family::Gpt,
            model: "model".into(),
            at: "20261205T041100Z".into(),
        };
        let event = Event::for_refusal("turn-a", &refusal);
        event.check().unwrap();
        assert_eq!(event.refusal, Some(refusal.clone()));
        assert_eq!(event.ending, Some(EventEnding::AllowanceSpent));
        assert_eq!(event, Event::for_refusal("turn-a", &refusal));
        assert_ne!(event.id, Event::for_refusal("turn-b", &refusal).id);
    }

    #[test]
    fn tick_payload_is_required_only_on_tick_events_and_validated() {
        let mut tick_event = Event {
            repo: None,
            commit: None,
            ..event(EventKind::Tick)
        };
        assert!(tick_event.check().is_ok());

        // Missing tick payload on a tick event is refused.
        tick_event.tick = None;
        assert!(tick_event.check().is_err());

        // Tick payload on a non-tick event is refused.
        let mut non_tick = event(EventKind::Run);
        non_tick.tick = Some(sample_tick());
        assert!(non_tick.check().is_err());

        // Bad tick fields are refused.
        for bad in [
            TickEvent {
                schedule: "BadName".into(),
                ..sample_tick()
            },
            TickEvent {
                seq: 0,
                ..sample_tick()
            },
            TickEvent {
                due: "not-a-stamp".into(),
                ..sample_tick()
            },
            TickEvent {
                not_after: "20261205T040900Z".into(),
                ..sample_tick()
            },
        ] {
            let e = Event {
                repo: None,
                commit: None,
                tick: Some(bad),
                ..event(EventKind::Tick)
            };
            assert!(e.check().is_err());
        }
    }

    #[test]
    fn publisher_stamps_accept_seats_and_services() {
        for ok in [
            "w5",
            "builder-1",
            "console",
            "forge-adaptor",
            "a.b",
            "1x",
            "9host",
        ] {
            assert!(check_publisher(ok).is_ok(), "{ok}");
        }
        for bad in ["", "W5", "-x", ".x", "_x", "x y", &"x".repeat(64)] {
            assert!(check_publisher(bad).is_err(), "{bad}");
        }
    }

    /// hgl-ai#1587: every seat name and host label is a publisher, so a Ready from a
    /// digit-leading seat and a usage record from a digit-leading host keep their events.
    #[test]
    fn digit_leading_seats_and_hosts_publish_their_events() {
        let seat = Seat::new("9w").unwrap();
        crate::dispatch_hold::check_host("9host").unwrap();
        let mut ready = Note::new(seat, Seat::new("controller").unwrap(), Kind::Ready, "ready");
        ready.created_at = "20261205T041100Z".into();
        ready.repo = Some("hgl-ai".into());
        ready.issue = 1587;
        ready.head = Some("f".repeat(40));
        let event = Event::for_note(&ready).unwrap();
        assert_eq!(event.by, "9w");
        event.check().unwrap();
        let usage = UsageRecord {
            runtime: Runtime::Claude,
            profile: None,
            account: account_fingerprint("account"),
            label: None,
            host: "9host".into(),
            plan: None,
            observed_at: "20261205T041000Z".into(),
            collected_at: "20261205T041100Z".into(),
            source_age_s: 0,
            buckets: vec![],
            exhaustion: vec![],
            limit_reached: None,
            unparsed: vec![],
            replaced_by: None,
        };
        usage.validate().unwrap();
        let event = Event::for_usage(&usage);
        assert_eq!(event.by, "9host");
        event.check().unwrap();
    }
}
