//! `doc.owner.thread.<id>` (`doc.owner.thread.v1`): one record per question or
//! conversation, which this unit alone writes. v2's `crates/owner/src/model.rs`.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use hgl_ai_kit::clock::parse_stamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::links::Links;
use crate::release::RELEASE;

pub const OWNER: &str = "owner";
pub const OPERATOR: &str = "operator";

macro_rules! word_enum {
    ($(#[$m:meta])* $name:ident, $what:literal, { $($var:ident => $s:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(rename_all = "lowercase")]
        pub enum $name { $($var),+ }
        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$var),+];
            pub fn as_str(self) -> &'static str { match self { $($name::$var => $s),+ } }
        }
        impl FromStr for $name {
            type Err = String;
            fn from_str(s: &str) -> Result<Self, String> {
                match s { $($s => Ok($name::$var),)+ _ => Err(format!("unknown {} {s:?}", $what)) }
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.as_str()) }
        }
    };
}

word_enum!(
    /// A question from the controller or triage, or a conversation the owner started.
    ThreadKind, "thread kind", { Question => "question", Conversation => "conversation" });

word_enum!(
    /// `p1` blocks work now, `p2` blocks work soon, `p3` whenever (OWN-2).
    Priority, "priority", { P1 => "p1", P2 => "p2", P3 => "p3" });

word_enum!(
    /// A question is open until answered or withdrawn; a conversation until closed.
    ThreadState, "thread state", {
    Open => "open", Answered => "answered", Withdrawn => "withdrawn", Closed => "closed" });

word_enum!(
    /// How the owner answered (OWN-2).
    Choice, "answer", { Accept => "accept", Option => "option", Reject => "reject", Other => "other" });

word_enum!(
    /// Where the owner said it, from the sender that the hub proved.
    Via, "channel", { Page => "page", Slack => "slack", Terminal => "terminal" });

word_enum!(
    /// Whose words of the terminal a record has.
    Speaker, "speaker", { Owner => "owner", Operator => "operator" });

word_enum!(
    /// What let a change through: the owner's tap, the table of powers, or a command of the
    /// operator.
    Leave, "leave", { Tap => "tap", Table => "table", Command => "command" });

/// What a change is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Rule,
    Hold,
    Task,
    Comment,
    Priority,
    Land,
    Deploy,
    Again,
    EndRun,
}

/// What the deputy proposes, as a row of `powers` in the rules names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Act {
    Task,
    Pass,
    Decision,
    Priority,
    Rule,
    Way,
    Again,
    EndRun,
    Land,
    Deploy,
}

impl Act {
    pub fn as_str(self) -> &'static str {
        match self {
            Act::Task => "task",
            Act::Pass => "pass",
            Act::Decision => "decision",
            Act::Priority => "priority",
            Act::Rule => "rule",
            Act::Way => "way",
            Act::Again => "again",
            Act::EndRun => "end_run",
            Act::Land => "land",
            Act::Deploy => "deploy",
        }
    }
}

word_enum!(
    /// `waiting` for the owner's tap; `doing`: recorded and on its way. Every other one is
    /// an end.
    ProposalState, "proposal state", {
    Waiting => "waiting", Doing => "doing", Done => "done", Declined => "declined",
    Refused => "refused", Replaced => "replaced", Closed => "closed" });

impl ProposalState {
    pub fn ended(self) -> bool {
        !matches!(self, ProposalState::Waiting | ProposalState::Doing)
    }
}

/// An act that the deputy wants done ([`crate::gate`]). Only its state and what follows
/// from that change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    pub id: String,
    pub at: String,
    pub act: Act,
    /// The deputy's words.
    pub sentence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<Value>,
    /// `pass`: the seat's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// `pass`, `decision`: the owner's message that it rests on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instead_of: Option<DecisionRef>,
    /// The note that started the deputy's turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub state: ProposalState,
    /// What the unit read itself, for the card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shows: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<Leave>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Its row in the thread's `changes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    /// `pass`: what became of its note.
    #[serde(flatten)]
    pub fate: Fate,
}

impl Proposal {
    /// Shorten its texts to `max` bytes each; a request that is still long for its other
    /// parts becomes one text. Whether something was cut.
    fn shorten(&mut self, max: usize) -> bool {
        let mut cut = false;
        let mut texts = |fields: Option<&mut Value>| {
            let fields = fields.and_then(Value::as_object_mut);
            for value in fields.into_iter().flat_map(|m| m.values_mut()) {
                if let Value::String(text) = value {
                    cut |= shorten(text, max);
                }
            }
        };
        texts(self.shows.as_mut());
        // A value of the rules can be a whole section.
        let shows = self.shows.as_mut().and_then(Value::as_object_mut);
        let mut long = false;
        for value in shows.into_iter().flat_map(|m| m.values_mut()) {
            if !value.is_string() {
                let mut text = value.to_string();
                if text.len() > 4 * max {
                    shorten(&mut text, max);
                    *value = Value::String(text);
                    long = true;
                }
            }
        }
        let mut body = self.request.as_mut().and_then(|r| r.get_mut("body"));
        texts(body.as_deref_mut());
        if let Some(body) = body {
            let mut text = body.to_string();
            if text.len() > 4 * max {
                shorten(&mut text, max);
                *body = serde_json::json!({ "shortened": text });
                cut = true;
            }
        }
        cut | long
    }

    /// `prop-1, 27 Nov 14:05, task done by tap: <sentence> (<reason>)`; a rule with its key,
    /// `[tasks_in_hand: 6 -> 8]`
    fn shown(&self) -> String {
        let by = self.by.map(|by| format!(" by {by}")).unwrap_or_default();
        let mut s = format!(
            "{}, {}, {} {}{by}: {}",
            self.id,
            short(&self.at),
            self.act.as_str(),
            self.state,
            self.sentence
        );
        if let (Act::Rule | Act::Way, Some(shows)) = (self.act, &self.shows) {
            let [now, then] = ["now", "then"].map(|field| shows[field].to_string());
            s.push_str(&format!(
                " [{}: {} -> {}]",
                shows["key"].as_str().unwrap_or_default(),
                clipped(&now, LINE_MAX),
                clipped(&then, LINE_MAX)
            ));
        }
        if let Some(why) = &self.reason {
            s.push_str(&format!(" ({why})"));
        }
        if let Some(fate) = self.fate.line() {
            s.push_str(&format!(" ({fate})"));
        }
        s
    }
}

/// One option of a question: a short label and its line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QOption {
    pub label: String,
    pub line: String,
    /// What follows if the owner takes it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub consequence: String,
}

impl QOption {
    /// `a:Use the first rule` (the `--option` form).
    pub fn parse(s: &str) -> Result<QOption, String> {
        let (label, line) = s
            .split_once(':')
            .ok_or_else(|| format!("option {s:?}: expected LABEL:LINE"))?;
        let (label, line) = (label.trim(), line.trim());
        if !valid_label(label) {
            return Err(format!(
                "option label {label:?}: use [A-Za-z0-9_-], at most 16"
            ));
        }
        if line.is_empty() {
            return Err(format!("option {label}: empty line"));
        }
        Ok(QOption {
            label: label.to_string(),
            line: line.to_string(),
            consequence: String::new(),
        })
    }
}

pub fn valid_label(l: &str) -> bool {
    !l.is_empty()
        && l.len() <= 16
        && l.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// What became of the note that carried the owner's words: nothing yet, or one of the two.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fate {
    /// The seat whose turn took them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_at: Option<String>,
    /// Why no seat takes them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped: Option<String>,
}

impl Fate {
    pub fn known(&self) -> bool {
        self.taken_by.is_some() || self.dropped.is_some()
    }

    /// `taken by impl-demo#12, 27 Nov 14:05`
    fn line(&self) -> Option<String> {
        let taken = self.taken_by.as_deref();
        let taken = taken.map(|by| signed(by, self.taken_at.as_deref().unwrap_or("-")));
        taken
            .map(|by| format!("taken by {by}"))
            .or_else(|| Some(format!("not taken by any seat: {}", self.dropped.as_ref()?)))
    }
}

/// The owner's answer to a question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub choice: Choice,
    /// The option taken: the suggested one for `accept`, the picked one for `option`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<String>,
    /// The owner's own answer, for `other`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// The signed-in user who answered (`github:<login>`, `apple:<email>`, `google:<email>`).
    pub user: String,
    /// Their handle (OWN-10), when `[console] users` gives one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    pub at: String,
    /// The operator relayed it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relayed: bool,
    #[serde(flatten)]
    pub fate: Fate,
}

/// A record that a message rests on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// `repo#n`, a commit, a document's name or an address.
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// One message of a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// The id of the event or request that it came by, so that it is recorded once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// A seat, `owner`, or `operator` for the way out `close` and for its own words in the
    /// terminal.
    pub sender: String,
    /// For the owner's messages, the signed-in user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// For the owner's messages, the user's handle (OWN-10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    pub at: String,
    pub body: String,
    /// The operator relayed the owner's words.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relayed: bool,
    /// A seat's: it says what came of the owner's answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outcome: bool,
    /// The owner's: whether a seat has them.
    #[serde(flatten)]
    pub fate: Fate,
    /// The owner's, and all of the terminal: where they were said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<Via>,
    /// A seat's: the records that it rests on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unknown: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asks_back: bool,
    /// A seat's: it is for the thread alone, and the owner gets no word of it elsewhere.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub thread_only: bool,
    /// A seat's: the model that said it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The owner's: the row of the deputy's menu that they asked for with it. Read and kept,
    /// and not set yet: the contract gets the field first (hgl-ai#5034).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_model: Option<String>,
    /// Pasted text was left out of it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left_out: bool,
}

/// A decision and its thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionRef {
    pub thread: String,
    pub id: String,
}

impl fmt::Display for DecisionRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.thread, self.id)
    }
}

/// A decision of the owner in one line. One that is replaced or struck stays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub id: String,
    pub at: String,
    pub line: String,
    /// Who wrote the line: `owner`, `operator` or a seat.
    pub by: String,
    /// The owner's message that it rests on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<DecisionRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_by: Option<DecisionRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub struck_at: Option<String>,
}

impl Decision {
    /// Neither struck nor replaced.
    pub fn holds(&self) -> bool {
        self.struck_at.is_none() && self.replaced_by.is_none()
    }

    /// `d-0123456789ab, 27 Nov 14:05, by owner (demo#12): <line> [struck]`
    pub fn shown(&self) -> String {
        let mut s = format!("{}, {}, by {}", self.id, short(&self.at), self.by);
        if let Some(issue) = &self.issue {
            s.push_str(&format!(" ({issue})"));
        }
        s.push_str(&format!(": {}", self.line));
        if let Some(older) = &self.replaces {
            s.push_str(&format!(" [replaces {older}]"));
        }
        if let Some(newer) = &self.replaced_by {
            s.push_str(&format!(" [replaced by {newer}]"));
        }
        if self.struck_at.is_some() {
            s.push_str(" [struck]");
        }
        s
    }
}

/// What was done from a thread, from the units' replies and events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub id: String,
    pub at: String,
    pub kind: ChangeKind,
    /// The change in one line.
    pub what: String,
    pub by: Leave,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    /// A key of the rules, and their revision that has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
}

impl Change {
    /// `27 Nov 14:05, by command: <what> (fleet.open_prs.demo, revision 45)`
    pub fn shown(&self) -> String {
        let mut s = format!("{}, by {}: {}", short(&self.at), self.by, self.what);
        let repo = self.repo.as_deref().unwrap_or_default();
        let number = self.issue.or(self.pr).map(|n| format!("#{n}"));
        let place = format!("{repo}{}", number.unwrap_or_default());
        let revision = self.revision.map(|n| format!("revision {n}"));
        let of = [Some(place), self.key.clone(), revision];
        let of: Vec<_> = of.into_iter().flatten().filter(|s| !s.is_empty()).collect();
        if !of.is_empty() {
            s.push_str(&format!(" ({})", of.join(", ")));
        }
        s
    }
}

impl Message {
    /// `HPH, 27 Nov 14:05` for the owner's words; the seat and time for an agent's.
    pub fn signature(&self) -> String {
        signed(self.author(), &self.at)
    }

    /// `HPH, 27 Nov 14:05 (owner):`, the text, and what became of it.
    pub fn shown(&self) -> String {
        let who = if self.sender == OWNER {
            let relayed = if self.relayed {
                ", relayed by the operator"
            } else {
                ""
            };
            format!("{} (owner{relayed})", self.signature())
        } else if self.outcome {
            format!("{} (outcome)", self.signature())
        } else {
            self.signature()
        };
        let mut s = format!("{who}:\n{}\n", self.body.trim_end());
        if let Some(fate) = self.fate.line() {
            s.push_str(&format!("({fate})\n"));
        }
        s
    }

    pub fn author(&self) -> &str {
        self.handle
            .as_deref()
            .or(self.user.as_deref())
            .unwrap_or(&self.sender)
    }
}

/// `<who>, 27 Nov 14:05` from a compact UTC stamp (OWN-10); another text as it is.
pub fn signed(who: &str, stamp: &str) -> String {
    format!("{who}, {}", short(stamp))
}

fn short(stamp: &str) -> String {
    parse_stamp(stamp)
        .map(|t| t.format("%-d %b %H:%M").to_string())
        .unwrap_or_else(|| stamp.to_string())
}

/// `2026-11-27` from a compact UTC stamp: the date an agent quotes with a handle.
pub fn quote_date(stamp: &str) -> String {
    parse_stamp(stamp)
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| stamp.to_string())
}

/// `doc.owner.thread.<id>`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thread {
    pub id: String,
    pub kind: ThreadKind,
    pub title: String,
    /// The issue it concerns (`repo#number`) or another identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    pub state: ThreadState,
    /// The seat that asked; for a conversation, the seat the owner talks to.
    pub seat: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub context: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub question: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<QOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested: Option<String>,
    /// Why it is suggested.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub example: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<Answer>,
    /// The newest messages; [`Thread::older`] more are in documents of their own.
    #[serde(default)]
    pub messages: Vec<Message>,
    /// The repositories that the thread is about, sorted ([`Thread::find_projects`]).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub projects: BTreeSet<String>,
    /// The owner's choice of a model for the thread, a row of the deputy's menu: the start's,
    /// or that of the newest message whose choice stays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The day whose words of the terminal this conversation holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day: Option<String>,
    /// The decisions written last, the newest write last; more can be in documents of
    /// their own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<Decision>,
    /// The changes recorded last; more can be in documents of their own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<Change>,
    /// What the deputy proposed, the oldest first; more that have ended can be in documents
    /// of their own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proposals: Vec<Proposal>,
    /// The place in the events' stream of the last event folded in.
    pub seq: u64,
    /// Messages left out of this record (the oldest), each in `doc.owner.whole.<id>.`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub older: u64,
    /// Some text of this record is shortened, or decisions, changes or proposals are left out;
    /// documents of their own have them whole.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut: bool,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// The bounds of a record and of what a note quotes ([`crate::settings::Tuning`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The newest messages a record keeps.
    pub messages: usize,
    /// The decisions and the changes a record keeps, of each those written last.
    pub decisions: usize,
    pub changes: usize,
    /// The proposals a record keeps, and how many can be open in one thread.
    pub proposals: usize,
    /// A message body, a message's links, the context or the question in a record, each at
    /// most (bytes). A release question's context uses `record` instead.
    pub text: usize,
    /// A record's size at most, encoded: well inside the bucket's value limit.
    pub record: usize,
    /// The agent's text an owner note quotes (the question, the option chosen), at most
    /// (bytes): the owner's own words keep the rest of a note's room.
    pub quote: usize,
    /// The age in seconds that a touch of the passkey can have, for a change of `powers`.
    pub touch: i64,
}

/// An option's line, and its consequence, in a record, each at most (bytes).
const LINE_MAX: usize = 1024;

/// What a record leaves out, to be kept whole beside it.
#[derive(Debug, Default, PartialEq)]
pub struct Left {
    /// The number of the record's first message before any was dropped.
    pub older: u64,
    /// Messages whose text or links the record shortens, whole.
    pub cut: Vec<Message>,
    /// Messages that the record no longer holds, as it held them, by their number.
    pub dropped: Vec<(u64, Message)>,
    /// The answer, where the record shortens it.
    pub answer: Option<Answer>,
    /// Decisions and changes that the record no longer holds.
    pub decisions: Vec<Decision>,
    pub changes: Vec<Change>,
    /// Proposals that have ended and that the record no longer holds.
    pub proposals: Vec<Proposal>,
}

pub(crate) const SHORTENED: &str =
    "\n[... shortened in the record; `hgl-ai thread show` reads it whole]";
/// The marker of text a note or a log line shortens.
pub const CLIPPED: &str = " [... shortened; `hgl-ai thread show` reads it whole]";

/// `s` cut to at most `max` bytes on a character boundary, with a marker; whether cut.
fn shorten(s: &mut String, max: usize) -> bool {
    shorten_with(s, max, SHORTENED)
}

/// [`shorten`] with this `marker`.
pub fn shorten_with(s: &mut String, max: usize, marker: &str) -> bool {
    if s.len() <= max {
        return false;
    }
    let mut end = max.saturating_sub(marker.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s.push_str(marker);
    true
}

/// Whether `short` is `whole`, or what a record has of it.
fn is_of(short: &str, whole: &str) -> bool {
    let start = short.strip_suffix(SHORTENED);
    let cut = |start: &str| whole.len() > short.len() && whole.starts_with(start);
    short == whole || start.is_some_and(cut)
}

/// The text of the message of a decision that came in with an import starts so, then `<id>: `.
pub(crate) const DECISION_LINE: &str = "Decision ";

/// The id of that message.
pub(crate) fn decision_message(id: &str) -> String {
    derived("decision-message", id)
}

impl Decision {
    /// Whether the message of this `id` is the one by which the decision came.
    pub(crate) fn came_by(&self, id: &str) -> bool {
        decision_id(id) == self.id || id == decision_message(&self.id)
    }

    /// Whether `m`, by whose id it came, has the words of such a message: of the decision, or of the
    /// answer that it is. A correction changes only the line.
    pub(crate) fn is_said_in(&self, m: &Message) -> bool {
        let line = m.body.strip_prefix(DECISION_LINE);
        let line = line.and_then(|rest| rest.strip_prefix(self.id.as_str()));
        let answer = self.message == m.id && m.body.starts_with("Answer: ");
        answer || line.is_some_and(|rest| rest.starts_with(": "))
    }
}

/// The least bytes that a record can be set to keep of a text or of a message's links.
const TEXT_MIN: usize = 1024;

/// Whether `short` is `whole`, or what a record has of it: then the next link had no room.
fn are_of(short: &[Link], whole: &[Link]) -> bool {
    let more = whole.strip_prefix(short).and_then(|more| more.first());
    let no_room = |next: &Link| {
        let with: Vec<_> = short.iter().chain([next]).collect();
        serde_json::to_vec(&with).map_or(true, |v| v.len() > TEXT_MIN)
    };
    short == whole || more.is_some_and(no_room)
}

/// The first of `links` that are at most `max` bytes, encoded; whether some went.
fn fewer(links: &mut Vec<Link>, max: usize) -> bool {
    // The brackets, less the comma that the last one lacks.
    let mut size = 1;
    let fit = links.iter().take_while(|link| {
        size += serde_json::to_vec(link).map_or(max, |v| v.len()) + 1;
        size <= max
    });
    let fit = fit.count();
    let cut = fit < links.len();
    links.truncate(fit);
    cut
}

/// `s`, or at most `max` bytes of it marked as shortened.
pub fn clipped(s: &str, max: usize) -> std::borrow::Cow<'_, str> {
    if s.len() <= max {
        return s.into();
    }
    let mut c = s.to_string();
    shorten_with(&mut c, max, CLIPPED);
    c.into()
}

impl Message {
    /// Whether this is `whole` as a record has it: by the same one, and with no other words.
    pub(crate) fn is_of(&self, whole: &Message) -> bool {
        let by = |m: &Message| {
            let (id, sender) = (m.id.clone(), m.sender.clone());
            (id, sender, m.user.clone(), m.at.clone(), m.relayed)
        };
        let links = match self.may_link() {
            true => are_of(&self.links, &whole.links),
            false => self.links == whole.links,
        };
        by(self) == by(whole) && is_of(&self.body, &whole.body) && links
    }

    /// Whether it can have links: a seat's, or that of a decision which came in with an import. The
    /// owner's and the operator's words have none.
    pub(crate) fn may_link(&self) -> bool {
        let decision = || {
            let (id, _) = self.body.strip_prefix(DECISION_LINE)?.split_once(": ")?;
            Some(self.id.as_deref()? == decision_message(id))
        };
        // What is said here has its user, or the terminal that it came by. An import gives neither.
        let imported = self.user.is_none() && self.via.is_none();
        ![OWNER, OPERATOR].contains(&self.sender.as_str())
            || imported && decision().unwrap_or_default()
    }
}

impl Answer {
    /// Whether this is `whole` as a record has it: the same choice, and with no other words.
    pub(crate) fn is_of(&self, whole: &Answer) -> bool {
        let said = |a: &Answer| {
            let by = (a.user.clone(), a.at.clone(), a.relayed);
            (a.choice, a.option.clone(), by)
        };
        said(self) == said(whole)
            && is_of(&self.text, &whole.text)
            && is_of(&self.note, &whole.note)
    }
}

impl Thread {
    /// Whether this thread is a question of unit release.
    pub fn is_release(&self) -> bool {
        self.kind == ThreadKind::Question && self.seat == RELEASE
    }

    /// Keep the record within `limits`: long texts shortened; the newest messages, the
    /// decisions and the changes written last, fewer if they are still too large, and
    /// always the last one of each. Returns what is left out.
    pub fn bound(&mut self, limits: &Limits) -> Left {
        let mut left = Left {
            older: self.older,
            ..Left::default()
        };
        let mut cut = false;
        let release = self.is_release();
        if !release {
            cut |= shorten(&mut self.context, limits.text);
        }
        cut |= shorten(&mut self.question, limits.text);
        cut |= shorten(&mut self.reason, limits.text);
        cut |= shorten(&mut self.example, limits.text);
        for o in &mut self.options {
            cut |= shorten(&mut o.line, LINE_MAX);
            cut |= shorten(&mut o.consequence, LINE_MAX);
        }
        if let Some(a) = &mut self.answer {
            let whole = a.clone();
            if shorten(&mut a.text, limits.text) | shorten(&mut a.note, limits.text) {
                cut = true;
                left.answer = Some(whole);
            }
        }
        for m in &mut self.messages {
            let whole = m.clone();
            if shorten(&mut m.body, limits.text) | fewer(&mut m.links, limits.text) {
                cut = true;
                left.cut.push(whole);
            }
        }
        for p in &mut self.proposals {
            cut |= p.shorten(limits.text);
        }
        while self.proposals.len() > limits.proposals
            && let Some(p) = self.oldest_ended()
        {
            left.proposals.push(p);
        }
        while self.decisions.len() > limits.decisions.max(1) {
            left.decisions.push(self.decisions.remove(0));
        }
        while self.changes.len() > limits.changes.max(1) {
            left.changes.push(self.changes.remove(0));
        }
        while self.messages.len() > 1
            && (self.messages.len() > limits.messages || self.encoded_len() > limits.record)
        {
            left.dropped.push((self.older, self.messages.remove(0)));
            self.older += 1;
        }
        let mut texts = limits.text;
        while self.encoded_len() > limits.record {
            if self.changes.len() > 1 {
                left.changes.push(self.changes.remove(0));
            } else if self.decisions.len() > 1 {
                left.decisions.push(self.decisions.remove(0));
            } else if let Some(p) = self.oldest_ended() {
                left.proposals.push(p);
            } else if texts > LINE_MAX && !self.proposals.is_empty() {
                texts = LINE_MAX;
                for p in &mut self.proposals {
                    cut |= p.shorten(texts);
                }
            } else {
                break;
            }
        }
        cut |= !left.decisions.is_empty() || !left.changes.is_empty() || !left.proposals.is_empty();
        self.cut |= cut;
        if release {
            self.fit_context(limits.record);
        }
        left
    }

    /// Shorten `self.context` to fit the encoded record in `limit` bytes.
    fn fit_context(&mut self, limit: usize) {
        let old_len = self.encoded_len();
        if old_len <= limit || self.context.is_empty() {
            return;
        }
        let json_len = |s: &str| serde_json::to_vec(s).map_or(usize::MAX, |v| v.len());
        let was_cut = self.cut;
        self.cut = true;
        let with_cut = self.encoded_len();
        let fixed = with_cut.saturating_sub(json_len(&self.context));
        let marker = json_len(SHORTENED).saturating_sub(2);
        let overhead = fixed.saturating_add(2).saturating_add(marker);
        if overhead >= old_len {
            self.cut = was_cut;
            return;
        }
        let budget = limit.saturating_sub(overhead);
        let head = self.context.strip_suffix(SHORTENED);
        let mut hi = head.map_or(self.context.len(), str::len);
        let mut lo = 0;
        let inner = |end: usize| json_len(&self.context[..end]).saturating_sub(2);
        while lo + 1 < hi {
            let mid = lo.midpoint(hi);
            let mut at = mid;
            while !self.context.is_char_boundary(at) {
                at -= 1;
            }
            if at == lo {
                at = mid;
                while !self.context.is_char_boundary(at) {
                    at += 1;
                }
                if at == hi {
                    break;
                }
            }
            if inner(at) <= budget {
                lo = at;
            } else {
                hi = at;
            }
        }
        self.context.truncate(lo);
        self.context.push_str(SHORTENED);
    }

    /// Take out the oldest proposal that has ended.
    fn oldest_ended(&mut self) -> Option<Proposal> {
        let at = self.proposals.iter().position(|p| p.state.ended())?;
        Some(self.proposals.remove(at))
    }

    /// Close the proposals that wait for a tap. One on its way comes to its own end.
    pub fn close_proposals(&mut self, at: &str) {
        for p in &mut self.proposals {
            if p.state == ProposalState::Waiting {
                p.state = ProposalState::Closed;
                p.ended_at = Some(at.to_owned());
            }
        }
    }

    /// Close every open proposal, for the operator: also those on their way, with `why`. Whether
    /// there was one.
    pub fn end_proposals(&mut self, at: &str, why: &str) -> bool {
        let open = self.proposals.iter().any(|p| !p.state.ended());
        self.close_proposals(at);
        for p in self.proposals.iter_mut().filter(|p| !p.state.ended()) {
            p.state = ProposalState::Closed;
            p.ended_at = Some(at.to_owned());
            p.reason = Some(why.to_owned());
        }
        open
    }

    pub fn proposal(&self, id: &str) -> Option<&Proposal> {
        self.proposals.iter().find(|p| p.id == id)
    }

    pub fn encoded_len(&self) -> usize {
        serde_json::to_vec(self).map_or(usize::MAX, |v| v.len())
    }

    /// Whether there is more of this thread than the record.
    pub fn partial(&self) -> bool {
        self.older > 0 || self.cut
    }

    /// Whether the owner has said anything here. A record that has dropped its oldest
    /// messages no longer shows that none was the owner's.
    pub fn owner_spoke(&self) -> bool {
        self.kind == ThreadKind::Conversation
            || self.answer.is_some()
            || self.older > 0
            || self.messages.iter().any(|m| m.sender == OWNER)
    }

    /// Whether its messages say that it is v2's ([`crate::import`]). A record can have
    /// dropped the one that does: [`crate::store::is_v2s`] knows it then too.
    pub fn is_v2s(&self) -> bool {
        matches!(self.state, ThreadState::Open | ThreadState::Closed)
            && self.has(&crate::import::mark_id(&self.id))
    }

    pub fn is_open(&self) -> bool {
        self.state == ThreadState::Open
    }

    pub fn option(&self, label: &str) -> Option<&QOption> {
        self.options.iter().find(|o| o.label == label)
    }

    pub fn decision(&self, id: &str) -> Option<&Decision> {
        self.decisions.iter().find(|d| d.id == id)
    }

    /// The decision `id`, moved behind the others: a record drops the ones before it first.
    pub fn touch_decision(&mut self, id: &str) -> Option<&mut Decision> {
        let at = self.decisions.iter().position(|d| d.id == id)?;
        let d = self.decisions.remove(at);
        self.decisions.push(d);
        self.decisions.last_mut()
    }

    /// Add the repositories of the thread's issue, of each change and of each link. None
    /// goes: the record may have dropped the message that it came from.
    pub fn find_projects(&mut self) {
        let links = self.messages.iter().flat_map(|m| &m.links);
        let issues = links.map(|l| l.to.as_str()).chain(self.issue.as_deref());
        let issues = issues.filter_map(|to| Some(parse_issue(to)?.0));
        let changed = self.changes.iter().filter_map(|c| c.repo.clone());
        let found: Vec<_> = issues.chain(changed).filter(|r| is_repo(r)).collect();
        self.projects.extend(found);
    }

    /// `repo#number` split, when the issue is one.
    pub fn repo_issue(&self) -> Option<(String, u64)> {
        parse_issue(self.issue.as_deref()?)
    }

    /// Whether `q` matches the description, issue or id (any case).
    pub fn matches(&self, q: &str) -> bool {
        let q = q.to_lowercase();
        self.title.to_lowercase().contains(&q)
            || self.id.to_lowercase().contains(&q)
            || self
                .issue
                .as_deref()
                .is_some_and(|i| i.to_lowercase().contains(&q))
    }

    /// One line: `id state kind priority issue title`.
    pub fn line(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            self.id,
            self.state,
            self.kind,
            self.priority.map_or("-", Priority::as_str),
            self.issue.as_deref().unwrap_or("-"),
            self.title
        )
    }

    /// Whether the event or request `id` is recorded.
    pub fn has(&self, id: &str) -> bool {
        self.messages.iter().any(|m| m.id.as_deref() == Some(id))
    }

    /// The whole thread as text, for `thread show`.
    pub fn render(&self) -> String {
        self.parts(0).concat()
    }

    /// [`Thread::render`], with a link for each `repo#n` where the forge's address is known.
    pub fn render_linked(&self, forge: Option<&str>) -> String {
        self.render_tail(0, forge)
    }

    /// [`Thread::render_linked`] without the first `left_out` messages, and how many those are.
    pub fn render_tail(&self, left_out: usize, forge: Option<&str>) -> String {
        self.linked(&self.parts(left_out), forge)
    }

    /// The decisions alone, a line for each, or that there are none.
    pub fn render_decisions(&self, forge: Option<&str>) -> String {
        let lines = self.decisions.iter().map(|d| d.shown() + "\n");
        let mut parts: Vec<_> = lines.collect();
        if parts.is_empty() {
            parts.push(format!("{} has no recorded decisions\n", self.id));
        }
        if self.partial() {
            parts.push("Not all of it: older decisions can be missing.\n".into());
        }
        self.linked(&parts, forge)
    }

    fn linked(&self, parts: &[String], forge: Option<&str>) -> String {
        let links = Links::of(forge, self);
        // One by one: code that one text leaves open does not reach into the next.
        parts.iter().map(|part| links.text(part)).collect()
    }

    /// The texts of the thread, without its first `left_out` messages.
    fn parts(&self, left_out: usize) -> Vec<String> {
        let mut s = vec![format!(
            "{} {} ({}{}), {} {}\n",
            self.kind,
            self.id,
            self.state,
            self.priority.map(|p| format!(", {p}")).unwrap_or_default(),
            self.issue.as_deref().unwrap_or("no issue"),
            self.title
        )];
        s.push(format!("seat {}, opened {}\n", self.seat, self.created_at));
        if !self.context.is_empty() {
            s.push(format!("\nContext:\n{}\n", self.context.trim_end()));
        }
        if !self.question.is_empty() {
            s.push(format!("\nQuestion: {}\n", self.question.trim_end()));
        }
        for o in &self.options {
            let mark = if self.suggested.as_deref() == Some(o.label.as_str()) {
                " (suggested)"
            } else {
                ""
            };
            s.push(format!("  {}: {}{mark}\n", o.label, o.line));
            if !o.consequence.is_empty() {
                s.push(format!("     Then: {}\n", o.consequence.trim_end()));
            }
        }
        if !self.reason.is_empty() {
            s.push(format!("Why: {}\n", self.reason.trim_end()));
        }
        if !self.example.is_empty() {
            s.push(format!("Example: {}\n", self.example.trim_end()));
        }
        if let Some(a) = &self.answer {
            s.push(format!("\nAnswer: {}\n", self.answer_text(a, usize::MAX)));
        }
        match left_out {
            0 => {}
            1 => s.push("\n(1 earlier message is not shown)\n".into()),
            n => s.push(format!("\n({n} earlier messages are not shown)\n")),
        }
        for m in self.messages.iter().skip(left_out) {
            s.push(format!("\n{}", m.shown()));
        }
        if !self.decisions.is_empty() {
            s.push("\nDecisions:\n".into());
        }
        for d in &self.decisions {
            s.push(format!("  {}\n", d.shown()));
        }
        if !self.changes.is_empty() {
            s.push("\nChanges:\n".into());
        }
        for c in &self.changes {
            s.push(format!("  {}\n", c.shown()));
        }
        if !self.proposals.is_empty() {
            s.push("\nProposals:\n".into());
        }
        for p in &self.proposals {
            s.push(format!("  {}\n", p.shown()));
        }
        if self.partial() {
            s.push(format!(
                "\nNot all of it: {} older messages are left out, long texts are shortened, and \
                 older decisions, changes and proposals can be missing.\n",
                self.older
            ));
        }
        s
    }

    /// `accept a: <line>`, `option b: <line>`, `reject`, `other: <text>`, then the note.
    pub fn answer_text(&self, a: &Answer, quote: usize) -> String {
        let mut s = self.answer_content(a, quote);
        let who = a.handle.as_deref().unwrap_or(&a.user);
        s.push_str(&format!(" [{}]", signed(who, &a.at)));
        s
    }

    /// The answer and its note, without a signature.
    pub fn answer_content(&self, a: &Answer, quote: usize) -> String {
        let mut s = match (a.choice, a.option.as_deref()) {
            (Choice::Accept | Choice::Option, Some(l)) => format!(
                "{} {l}: {}",
                a.choice,
                clipped(self.option(l).map_or("", |o| o.line.as_str()), quote)
            ),
            (Choice::Other, _) => format!("other: {}", a.text.trim()),
            (c, _) => c.to_string(),
        };
        if !a.note.trim().is_empty() {
            s.push_str(&format!(" (note: {})", a.note.trim()));
        }
        s
    }
}

/// `repo#number` → `(repo, number)`, where the hub takes the repository in an envelope.
pub fn parse_issue(s: &str) -> Option<(String, u64)> {
    let (r, n) = s.rsplit_once('#')?;
    let n: u64 = n.parse().ok()?;
    (is_repo(r) && n > 0).then(|| (r.to_string(), n))
}

/// A repository's name as the contracts have it.
fn is_repo(s: &str) -> bool {
    (1..=100).contains(&s.len())
        && !s.starts_with('.')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// `s` as the issue of a decision, `repo#n`, where it is one: a thread's issue can be
/// another identifier.
pub fn issue_ref(s: &str) -> Option<String> {
    let (repo, n) = parse_issue(s)?;
    (n < 10u64.pow(19)).then(|| format!("{repo}#{n}"))
}

/// Characters of a decision's line at most, as `doc.owner.thread.v1` has it.
const DECISION_MAX: usize = 300;

/// `s` as a decision's line: its words on one line, cut where there are too many.
pub fn decision_line(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= DECISION_MAX {
        return s;
    }
    s.chars()
        .take(DECISION_MAX - 1)
        .chain(['\u{2026}'])
        .collect()
}

/// The id of the decision that the request `request` makes: the same one however often the
/// request is given.
pub fn decision_id(request: &str) -> String {
    format!("d-{}", &derived("decision", request)[..12])
}

/// Thread ids: `q-` or `c-` and eight hex digits; also a subject token and a bucket key.
pub fn check_id(id: &str) -> Result<(), String> {
    let ok = id.len() == 10
        && (id.starts_with("q-") || id.starts_with("c-"))
        && id[2..]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
    if ok {
        Ok(())
    } else {
        Err(format!(
            "thread id {id:?}: expected q-XXXXXXXX or c-XXXXXXXX"
        ))
    }
}

/// The id of the conversation that the request `request` starts: the same one however often
/// the request is given. `salt` gives another where an id is taken.
pub fn conversation_id(request: &str, salt: u32) -> String {
    format!(
        "c-{}",
        &derived(&format!("conversation-{salt}"), request)[..8]
    )
}

/// `The terminal, 23 December 2026` for `2026-12-23`; `None` where that is no day.
pub fn day_title(day: &str) -> Option<String> {
    let date = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    Some(format!("The terminal, {}", date.format("%-d %B %Y")))
}

/// The id of the message `n` of a thread, where it came with none: the same one always.
pub fn message_id(thread: &str, n: u64) -> String {
    derived("message", &format!("{thread}.{n}"))
}

/// An id that follows from the message `of`, so that what is made of it is made once.
pub fn derived(what: &str, of: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(format!("{what}:{of}"));
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_ids_issues() {
        let o = QOption::parse("a: Use the first rule").unwrap();
        assert_eq!(
            (o.label.as_str(), o.line.as_str()),
            ("a", "Use the first rule")
        );
        assert!(QOption::parse("nolabel").is_err());
        assert!(QOption::parse("a b:x").is_err());
        assert!(QOption::parse("a:").is_err());
        let id = conversation_id("r-1", 0);
        check_id(&id).unwrap();
        assert!(id.starts_with("c-"));
        assert_eq!(id, conversation_id("r-1", 0));
        assert_ne!(id, conversation_id("r-1", 1));
        assert_ne!(id, conversation_id("r-2", 0));
        assert!(check_id("q-1234").is_err() && check_id("x-12345678").is_err());
        assert!(check_id("q-1234567G").is_err());
        assert_eq!(parse_issue("demo#980"), Some(("demo".into(), 980)));
        assert_eq!(parse_issue("spec/rule-7"), None);
        assert_eq!(parse_issue("a#0"), None);
        assert_eq!(parse_issue(".demo#1"), None);
        assert_eq!(parse_issue(&format!("{}#1", "r".repeat(101))), None);
        assert!("p2".parse::<Priority>().unwrap() < Priority::P3);
        assert_eq!(issue_ref("demo#980").as_deref(), Some("demo#980"));
        for bad in ["spec/rule-7", ".demo#1", "demo#18446744073709551615"] {
            assert_eq!(issue_ref(bad), None, "{bad}");
        }
        assert_eq!(decision_line(" a\n b "), "a b");
        let long = decision_line(&"é".repeat(301));
        assert!(long.chars().count() == 300 && long.ends_with("é…"));
        let mut s = "é".repeat(100);
        assert!(shorten(&mut s, 120));
        assert!(s.len() <= 120 && s.ends_with("reads it whole]"));
        assert_eq!(signed("HPH", "20261127T140500Z"), "HPH, 27 Nov 14:05");
        assert_eq!(signed("HPH", "20260105T090000Z"), "HPH, 5 Jan 09:00");
        assert_eq!(quote_date("20261127T140500Z"), "2026-11-27");
        // A malformed time is shown as it is, never sliced.
        assert_eq!(
            signed("H", "aaa\u{e9}105T090000Z"),
            "H, aaa\u{e9}105T090000Z"
        );
        assert_eq!(
            quote_date("\u{e9}\u{e9}\u{e9}\u{e9}xxxxxxxx"),
            "\u{e9}\u{e9}\u{e9}\u{e9}xxxxxxxx"
        );
    }

    #[test]
    fn release_context_uses_record_bound() {
        let limits = crate::settings::Tuning::default().limits();
        let question = |seat: &str, context: String| Thread {
            id: "q-0123abcd".into(),
            kind: ThreadKind::Question,
            title: "Release demo 1.0".into(),
            issue: None,
            priority: Some(Priority::P1),
            state: ThreadState::Open,
            seat: seat.into(),
            created_at: "20261225T000000Z".into(),
            updated_at: "20261225T000000Z".into(),
            context,
            question: "May demo 1.0 go out?".into(),
            options: vec![],
            suggested: None,
            reason: String::new(),
            example: String::new(),
            answer: None,
            messages: vec![],
            projects: Default::default(),
            model: None,
            day: None,
            decisions: vec![],
            changes: vec![],
            proposals: vec![],
            seq: 1,
            older: 0,
            cut: false,
        };

        // 128 KiB release note stays whole in a release question, while a seat's question is
        // shortened to `limits.text` (16 KiB).
        let note = format!("{}END", "n".repeat(131_072));
        let mut seat = question("impl-demo#12", note.clone());
        seat.bound(&limits);
        assert!(seat.cut && seat.context.len() <= limits.text);
        assert!(!seat.context.contains("END"));

        let mut rel = question(RELEASE, note.clone());
        rel.bound(&limits);
        assert!(!rel.cut);
        assert_eq!(rel.context, note);
        assert!(rel.encoded_len() <= limits.record);

        // Over `limits.record` (with escaped and multibyte UTF-8 chars): shortened to fit
        // `limits.record` without dropping the start.
        let huge = format!("Missing:\n- item\n\n{}END", "\"\u{e9}\n".repeat(90 << 10));
        let mut over = question(RELEASE, huge);
        over.bound(&limits);
        assert!(over.cut);
        assert!(
            over.encoded_len() <= limits.record,
            "{}",
            over.encoded_len()
        );
        assert!(over.context.len() > limits.text);
        assert!(over.context.starts_with("Missing:\n- item\n\n"));
        assert!(over.context.ends_with(SHORTENED));
        assert!(!over.context.contains("END"));

        // Re-bounding an already-shortened release record leaves one clean marker.
        over.changes.push(Change {
            id: "chg-1".into(),
            at: "20261225T010000Z".into(),
            kind: ChangeKind::Rule,
            what: "a change that pushes the record over its limit".into(),
            by: Leave::Command,
            repo: None,
            issue: None,
            pr: None,
            key: None,
            revision: None,
        });
        over.bound(&limits);
        assert!(
            over.encoded_len() <= limits.record,
            "{}",
            over.encoded_len()
        );
        assert!(over.context.ends_with(SHORTENED));
        assert_eq!(over.context.matches("[... shortened").count(), 1);

        // When `record_kib == text_kib`, context can fall below `limits.text` so the encoded
        // record still fits within `limits.record` (both above and at `limits.text`).
        let tight = crate::settings::Tuning {
            text_kib: 64,
            record_kib: 64,
            ..Default::default()
        }
        .limits();
        let message = |body: String| Message {
            id: Some("m-1".into()),
            sender: OPERATOR.into(),
            user: None,
            handle: None,
            at: "20261225T010000Z".into(),
            body,
            relayed: false,
            outcome: false,
            fate: Fate::default(),
            via: None,
            links: vec![],
            unknown: false,
            asks_back: false,
            thread_only: false,
            model: None,
            asked_model: None,
            left_out: false,
        };
        for size in [80 << 10, 64 << 10] {
            let mut fit = question(RELEASE, "c".repeat(size));
            fit.messages.push(message("closed by operator".into()));
            fit.bound(&tight);
            let len = fit.encoded_len();
            assert!(fit.cut);
            assert!(len <= tight.record, "{size}: {len}");
            assert!(fit.context.len() < tight.text);
            assert!(fit.context.ends_with(SHORTENED));
        }

        // A context shorter than the marker is not replaced with the longer marker.
        let mut tiny = question(RELEASE, "short".into());
        tiny.messages.push(message("m".repeat(64 << 10)));
        tiny.bound(&tight);
        assert!(!tiny.cut);
        assert_eq!(tiny.context, "short");
    }
}
