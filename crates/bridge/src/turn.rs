//! A delivery's request to a role and the outcome returned to the bridge.

use std::fmt;
use std::sync::Arc;

use hgl_ai_proto::task_tree::Create;
use hgl_ai_proto::{Kind, Note, Seat, SoftLimitAnswer, TaskKey};
use tokio::sync::{mpsc, watch};

use crate::SeatRt;
use crate::proc::{Stop, TreeSlot};

/// Where a turn runs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    /// `<work_root>/<seat>/_inbox`: notes that belong to no tree of the seat.
    Inbox,
    Tree {
        task: TaskKey,
        review: bool,
    },
}

impl Target {
    pub fn task(&self) -> Option<&TaskKey> {
        match self {
            Target::Inbox => None,
            Target::Tree { task, .. } => Some(task),
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Target::Inbox => f.write_str("the inbox directory"),
            Target::Tree {
                task,
                review: false,
            } => write!(f, "{}#{}", task.repo, task.issue),
            Target::Tree { task, review: true } => {
                write!(f, "the review tree of {}#{}", task.repo, task.issue)
            }
        }
    }
}

/// A note's target, and the tree it asks to create.
pub struct Plan {
    pub target: Target,
    pub create: Option<Create>,
}

pub type ResolvedSummaries =
    std::collections::HashMap<usize, (hgl_ai_bus::DeliveryStamp, hgl_ai_proto::build::Summary)>;

pub struct Job {
    pub notes_stream: Option<i128>,
    pub seat: Arc<SeatRt>,
    /// The exact id its soft-limit warnings and answers name.
    pub turn_id: String,
    pub target: Target,
    /// The tree to create, with the exact delivery that selected it.
    pub create: Option<(hgl_ai_bus::DeliveryStamp, Create)>,
    /// The other trees of a review set this turn takes with its own (hgl-ai#1769): each
    /// member's task and the review tree to create, with its own delivery stamp.
    pub set_trees: Vec<(hgl_ai_bus::DeliveryStamp, TaskKey, Create)>,
    /// (seq, delivery count, note)
    pub notes: Vec<(u64, u64, Note)>,
    pub sequence_start: Option<Box<hgl_ai_proto::SequenceAdmission>>,
    pub tick_notes: Vec<(u64, u64, Note)>,
    /// By prompt position (notes then tick_notes), resolved from the exact delivery.
    pub resolved_receipts: ResolvedSummaries,
    pub hold: Option<String>,
    pub mode: Option<String>,
    pub binding_idx: usize,
    pub stop: watch::Receiver<Stop>,
    /// The soft-limit watcher can request the same normal process cleanup as other stops.
    pub stop_control: watch::Sender<Stop>,
    /// Authenticated answers are consumed only by this running turn.
    pub soft_limit_replies: Option<mpsc::UnboundedReceiver<SoftLimitAnswer>>,
    pub slot: TreeSlot,
}

/// How a run ended (seats.md 6, hgl-ai#1023). A clean run publishes no event; the
/// others say how they ended to the hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    /// The runtime exited non-zero, or never started and the last attempt failed.
    Crashed { exit: Option<i32> },
    /// The hard limit of the run stopped it.
    Limit(hgl_ai_proto::EventLimit),
    /// The runtime could not be started this time.
    StartFailed { why: String },
    /// The controller ended the turn through its soft-limit answer.
    ControllerEnded { reason: String },
    /// The runtime ended well but left nothing to wake anyone (hgl-ai#1864).
    NoHandoff { why: String },
}

impl Ending {
    pub fn event(&self) -> hgl_ai_proto::EventEnding {
        match self {
            Ending::Crashed { exit } => hgl_ai_proto::EventEnding::Crashed {
                exit: *exit,
                why: None,
            },
            Ending::NoHandoff { why } => hgl_ai_proto::EventEnding::Crashed {
                exit: None,
                why: Some(hgl_ai_proto::redact::single_line(
                    why,
                    hgl_ai_proto::EVENT_WHY_MAX,
                )),
            },
            Ending::Limit(limit) => hgl_ai_proto::EventEnding::Limit { limit: *limit },
            Ending::StartFailed { why } => hgl_ai_proto::EventEnding::StartFailed {
                why: hgl_ai_proto::redact::single_line(why, hgl_ai_proto::EVENT_WHY_MAX),
            },
            Ending::ControllerEnded { reason } => hgl_ai_proto::EventEnding::ControllerEnded {
                reason: hgl_ai_proto::redact::single_line(
                    reason,
                    hgl_ai_proto::SOFT_LIMIT_REASON_MAX,
                ),
            },
        }
    }

    pub fn text(&self) -> String {
        match self {
            Ending::Crashed { exit: Some(code) } => format!("crashed (exit {code})"),
            Ending::Crashed { exit: None } => "crashed".into(),
            Ending::Limit(limit) => format!("stopped at the {limit}"),
            Ending::StartFailed { why } => format!("could not start: {why}"),
            Ending::ControllerEnded { reason } => format!("controller ended: {reason}"),
            Ending::NoHandoff { why } => why.clone(),
        }
    }
}

/// A failed run (hgl-ai#1023): how it ended, the progress its role knows, the note and
/// task it carried, and the passing cause a written rule may retry. A crash or a stop at
/// a limit is published as a `failed` event at once; only a listed cause is retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The one-line reason, as the log and the turn record give it.
    pub why: String,
    pub ending: Ending,
    /// The passing cause, when the bridge classified one; the rule table decides whether
    /// it is retried.
    pub cause: Option<hgl_ai_config::RetryCause>,
    /// What the role knows of the progress so far.
    pub progress: String,
    /// The note the run handled: (stream sequence, kind, sender).
    pub note: Option<(u64, Kind, Seat)>,
    /// The task, for a run in a task's tree.
    pub task: Option<TaskKey>,
    /// The bridge's id of the turn, for the event's stable id; empty for a turn task that
    /// never got one (it panicked).
    pub turn_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Clean,
    Quota(String),
    /// Boxed: the failure is the size of its report, and a turn's error path should not
    /// carry it in every `Result::Err` of the seat loop.
    Failed(Box<Failure>),
    /// Stopped because its task ended.
    Stopped,
    Shutdown,
    /// The tree cannot be brought to the task's pushed branch without losing work
    /// (hgl-ai#55): the notes are held as for `PrepFailed`, and the controller told once
    /// with a `blocked` note.
    Blocked(String),
    /// Another process holds the turn lock (who, as far as known).
    Busy(String),
    PrepFailed(String),
    /// The agent can never start as given (`proc::Ended::CannotStart`).
    CannotStart(String),
}

#[derive(Debug)]
pub struct TurnOut {
    pub outcome: Outcome,
    pub binding_idx: usize,
    /// Exact cumulative review registration captured before the agent ran.
    pub audit_tree: Option<hgl_ai_bus::power::DisplacedTree>,
}
