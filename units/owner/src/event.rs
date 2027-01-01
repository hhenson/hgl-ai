//! What happens in a thread and how it is folded into the thread's record. v2's
//! `crates/owner/src/event.rs`: an agent's words come as `evt.roles.question`, the
//! owner's as `req.owner.answer`, and the operator's close as the way out `close`. The hub
//! says who sent each, and the fold refuses an agent's words as the owner's and the
//! reverse.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ask;
use crate::links;
use crate::model::{
    Act, Answer, Choice, Decision, DecisionRef, Fate, Link, Message, OPERATOR, OWNER, Priority,
    QOption, Speaker, Thread, ThreadKind, ThreadState, Via, check_id, clipped, day_title,
    decision_id, decision_line, issue_ref, quote_date, valid_label,
};

/// Characters of a title at most, as `evt.roles.question.v1` has it.
const TITLE_MAX: usize = 200;

/// A question as asked (OWN-2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub title: String,
    pub priority: Priority,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(default)]
    pub context: String,
    pub question: String,
    #[serde(default)]
    pub options: Vec<QOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub example: String,
}

impl Ask {
    pub fn validate(&self) -> Result<(), String> {
        check_title(&self.title)?;
        if self.question.trim().is_empty() {
            return Err("an empty question".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        for o in &self.options {
            if !valid_label(&o.label) || !seen.insert(o.label.as_str()) {
                return Err(format!("option label {:?} invalid or repeated", o.label));
            }
        }
        if let Some(s) = &self.suggested
            && !self.options.iter().any(|o| &o.label == s)
        {
            return Err(format!("suggested option {s:?} is not one of the options"));
        }
        Ok(())
    }

    /// Refuse a bare `#n` in the texts of a seat's question, and as its issue. That of a release is not checked: it
    /// quotes the titles of what landed.
    pub fn check_references(&self) -> Result<(), String> {
        let own = [
            &self.title,
            &self.context,
            &self.question,
            &self.reason,
            &self.example,
        ];
        let options = self.options.iter().flat_map(|o| [&o.line, &o.consequence]);
        own.into_iter()
            .chain(&self.issue)
            .chain(options)
            .try_for_each(|s| links::check(s))
    }
}

/// `s` as a title: its words on one line, and no more of them than a title has. The bridge
/// makes the title of a wake's turn the same way (`Wake::of` in `units/bridge/src/deputy.rs`),
/// so a cut behind a word leaves no space here either.
pub(crate) fn title_line(s: &str) -> String {
    let words = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = words.chars().take(TITLE_MAX).collect();
    cut.trim_end().to_owned()
}

fn check_title(title: &str) -> Result<(), String> {
    if title.trim().is_empty() || title.chars().count() > TITLE_MAX || title.contains('\n') {
        return Err(format!(
            "a title is one line of at most {TITLE_MAX} characters"
        ));
    }
    Ok(())
}

/// What lets a message of the deputy open a closed conversation again, or open a new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opens {
    /// The message is in the thread that the wake names: only that one may be new.
    pub named: bool,
    pub title: String,
    pub issue: Option<String>,
}

/// The words of one message. An agent's: `ask`, `message`, `withdraw`. The owner's:
/// `answer`, `owner_message`, `start`, `close`, `accept`, `decline`, `act`, `decide`, `correct`, `strike`. The operator's way
/// out: `Closed`. `record` has the words of either.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Body {
    Ask(Ask),
    Message {
        text: String,
        /// It says what came of the owner's answer.
        #[serde(default)]
        outcome: bool,
        /// The records that it rests on, or what stands in their place.
        #[serde(default)]
        links: Vec<Link>,
        #[serde(default)]
        unknown: bool,
        #[serde(default)]
        asks_back: bool,
        /// The owner gets no word of it outside the thread.
        #[serde(default)]
        thread_only: bool,
        /// Never read from a body: the envelope says which model said it.
        #[serde(skip)]
        model: Option<String>,
        /// Never read with the rest of a body: the unit sets it once it knows that the message
        /// is of a wake's turn ([`crate::store::question`]).
        #[serde(skip)]
        opens: Option<Opens>,
    },
    Withdraw {
        #[serde(default)]
        reason: String,
    },
    Answer {
        choice: Choice,
        #[serde(default)]
        option: Option<String>,
        #[serde(default)]
        text: String,
        #[serde(default)]
        note: String,
    },
    OwnerMessage {
        body: String,
        /// The model for this message, and with `model_stays` for the thread from now on.
        #[serde(default)]
        model: Option<String>,
        /// Never read with the rest of a body: v1 has no such field, so the unit takes it from
        /// v2 alone.
        #[serde(skip)]
        model_stays: bool,
    },
    Start {
        /// The seat to talk to, which the unit takes from the rules.
        #[serde(default)]
        seat: Option<String>,
        title: String,
        #[serde(default)]
        issue: Option<String>,
        body: String,
        /// The model for the thread.
        #[serde(default)]
        model: Option<String>,
    },
    Close,
    /// The owner's tap on a proposal ([`crate::gate`]): no message of the thread.
    Accept {
        proposal: String,
        /// A rule's: the value that the card had, null too.
        #[serde(default, deserialize_with = "present")]
        shown: Option<serde_json::Value>,
        /// When the passkey was touched anew for this tap.
        #[serde(default)]
        touched_at: Option<String>,
    },
    Decline {
        proposal: String,
    },
    /// A plain button of a page, which counts as the tap: no message of the thread either.
    Act {
        act: Act,
        request: Value,
        /// When the passkey was touched anew for this button.
        #[serde(default)]
        touched_at: Option<String>,
    },
    /// A decision of the owner in one line.
    Decide {
        line: String,
        #[serde(default)]
        issue: Option<String>,
        /// The owner's message that it rests on.
        #[serde(default)]
        message: Option<String>,
        #[serde(default)]
        replaces: Option<DecisionRef>,
    },
    /// Another line or another issue for a decision, or both.
    Correct {
        decision: String,
        #[serde(default)]
        line: Option<String>,
        #[serde(default)]
        issue: Option<String>,
    },
    /// A decision does not hold.
    Strike {
        decision: String,
    },
    /// Words of the terminal, for the record of their day only.
    Record {
        day: String,
        of: Speaker,
        body: String,
        /// Pasted text was left out of them.
        #[serde(default)]
        left_out: bool,
    },
    /// Never read from a message: the operator closes the thread and states nothing.
    #[serde(skip)]
    Closed {
        reason: String,
        /// The record could not be read, and was written anew ([`crate::mend`]).
        mended: bool,
    },
}

/// A field that is there, also where it is null.
fn present<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<serde_json::Value>, D::Error> {
    serde_json::Value::deserialize(de).map(Some)
}

/// Whose words a message carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Agent,
    Owner,
    Operator,
}

impl Body {
    /// The decision that the message `id` with these words makes or is about.
    pub fn decision(&self, id: &str) -> Option<String> {
        match self {
            Body::Answer { .. } | Body::Decide { .. } => Some(decision_id(id)),
            Body::Correct { decision, .. } | Body::Strike { decision } => Some(decision.clone()),
            _ => None,
        }
    }

    /// The model that the owner chose with these words.
    pub fn model(&self) -> Option<&str> {
        match self {
            Body::OwnerMessage { model, .. } | Body::Start { model, .. } => model.as_deref(),
            _ => None,
        }
    }

    pub fn origin(&self) -> Origin {
        match self {
            Body::Ask(_) | Body::Message { .. } | Body::Withdraw { .. } => Origin::Agent,
            Body::Closed { .. }
            | Body::Record {
                of: Speaker::Operator,
                ..
            } => Origin::Operator,
            _ => Origin::Owner,
        }
    }
}

/// Who says it, as the hub's envelope and, for the owner, the face have it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sender {
    /// A seat, as it is written.
    Seat(String),
    Owner(Signed),
    Operator,
}

/// The owner as a face or the operator names them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Signed {
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub handle: Option<String>,
    /// The operator relayed the words.
    #[serde(default)]
    pub relayed: bool,
    /// Never read from a body: the hub's sender says it.
    #[serde(skip)]
    pub via: Option<Via>,
    /// The page's session, which a passkey opened. Never read with the rest of a body: the
    /// unit takes it from the page alone.
    #[serde(skip)]
    pub session: Option<String>,
}

impl Signed {
    pub fn user(&self) -> String {
        self.user.clone().unwrap_or_else(|| "unknown".into())
    }

    /// Who signs the owner's words: the handle, else the signed-in identity.
    pub fn who(&self) -> String {
        self.handle.clone().unwrap_or_else(|| self.user())
    }

    /// The signature with how the words came.
    fn from(&self) -> String {
        match self.relayed {
            true => format!("{}, relayed by the operator", self.who()),
            false => self.who(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// The thread's id.
    pub thread: String,
    /// The id of the message that carries it.
    pub id: String,
    pub sender: Sender,
    pub at: String,
    /// Its place in the events' stream; `None` for a request, which has none there.
    pub seq: Option<u64>,
    pub body: Body,
}

/// Why an event was not folded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Refused(pub String);

pub fn refuse(m: impl Into<String>) -> Refused {
    Refused(m.into())
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("").trim()
}

/// v2's `check_handle` (`crates/proto/src/note.rs`).
pub fn check_handle(h: &str) -> Result<(), Refused> {
    let ok = (1..=31).contains(&h.chars().count())
        && h.trim() == h
        && h.chars()
            .all(|c| c.is_alphanumeric() || " -_.'".contains(c));
    if ok {
        return Ok(());
    }
    Err(refuse(format!(
        "handle {h:?}: 1 to 31 letters, digits, spaces or -_.' with no space at either end"
    )))
}

/// Validate the event and who says it before it is folded.
pub fn validate_event(ev: &Event) -> Result<(), Refused> {
    check_id(&ev.thread).map_err(refuse)?;
    let origin = match &ev.sender {
        Sender::Seat(_) => Origin::Agent,
        Sender::Owner(_) => Origin::Owner,
        Sender::Operator => Origin::Operator,
    };
    // OWN-5: the owner's words only from a face or the operator, an agent's never.
    if ev.body.origin() != origin {
        return Err(refuse(format!(
            "the {:?}'s words from the {origin:?}",
            ev.body.origin()
        )));
    }
    if let Sender::Owner(Signed {
        handle: Some(h), ..
    }) = &ev.sender
    {
        check_handle(h)?;
    }
    Ok(())
}

/// Fold `ev` into `rec` (absent before the thread's first event); `seat` is the one that a
/// conversation starts with. The new record, or why the event is refused. Pure: no I/O.
/// The caller has seen that the record does not have the event yet ([`Thread::has`]) and that
/// the thread is not v2's ([`crate::store::is_v2s`]), and has put the decision that the event
/// is about into `rec`.
pub fn fold(rec: Option<&Thread>, ev: &Event, seat: &str) -> Result<Thread, Refused> {
    let mut t = folded(rec, ev, seat)?;
    t.find_projects();
    Ok(t)
}

/// The line of the decision that an answer makes: the question's title with the option
/// taken, or with the owner's own words.
pub(crate) fn answer_line(t: &Thread, a: &Answer) -> String {
    let taken = match (a.choice, a.option.as_deref()) {
        (Choice::Accept | Choice::Option, Some(l)) => t.option(l).map_or(l, |o| o.line.as_str()),
        (Choice::Other, _) => a.text.as_str(),
        _ => "rejected",
    };
    let title = t.title.trim();
    let mark = if title.ends_with('?') { "" } else { ":" };
    decision_line(&format!("{title}{mark} {taken}"))
}

/// What the card of an act says that was on its way when the operator closed its thread.
pub(crate) const CUT_OFF: &str = "ended by the operator with its thread: whether it was done is not known, and \
                     a request that went out is not taken back";

/// Stands in the place of what is missing of a message of the terminal.
const LEFT_OUT: &str = "pasted text, left out";

/// The words of the terminal as the record has them: they say where something is missing.
fn recorded(body: &str, left_out: bool) -> Result<String, Refused> {
    let body = body.trim_end();
    match (body.trim().is_empty(), left_out) {
        (true, false) => Err(refuse("an empty message")),
        (true, true) => Ok(format!("[{LEFT_OUT}]")),
        (false, true) if !body.contains(LEFT_OUT) => Ok(format!("{body} [{LEFT_OUT}]")),
        _ => Ok(body.to_owned()),
    }
}

fn folded(rec: Option<&Thread>, ev: &Event, seat: &str) -> Result<Thread, Refused> {
    validate_event(ev)?;
    let message = |body: String| {
        let (sender, signed) = match &ev.sender {
            Sender::Seat(seat) => (seat.as_str(), None),
            Sender::Owner(signed) => (OWNER, Some(signed)),
            Sender::Operator => (OPERATOR, None),
        };
        Message {
            id: Some(ev.id.clone()),
            sender: sender.to_owned(),
            user: signed.map(Signed::user),
            handle: signed.and_then(|s| s.handle.clone()),
            at: ev.at.clone(),
            body,
            relayed: signed.is_some_and(|s| s.relayed),
            outcome: false,
            fate: Fate::default(),
            via: signed.and_then(|s| s.via),
            links: Vec::new(),
            unknown: false,
            asks_back: false,
            thread_only: false,
            model: None,
            asked_model: None,
            left_out: false,
        }
    };
    // Who writes the line of a decision: the operator, where they relay it.
    let writer = match &ev.sender {
        Sender::Owner(Signed { relayed: false, .. }) => OWNER,
        _ => OPERATOR,
    };
    let opened = |kind: ThreadKind, seat: &str, title: &str, issue: &Option<String>| Thread {
        id: ev.thread.clone(),
        kind,
        title: first_line(title).to_string(),
        issue: issue.clone(),
        priority: None,
        state: ThreadState::Open,
        seat: seat.to_owned(),
        created_at: ev.at.clone(),
        updated_at: ev.at.clone(),
        context: String::new(),
        question: String::new(),
        options: Vec::new(),
        suggested: None,
        reason: String::new(),
        example: String::new(),
        answer: None,
        messages: Vec::new(),
        projects: Default::default(),
        model: None,
        day: None,
        decisions: Vec::new(),
        changes: Vec::new(),
        proposals: Vec::new(),
        seq: ev.seq.unwrap_or(0),
        older: 0,
        cut: false,
    };

    let Some(old) = rec else {
        return match (&ev.body, &ev.sender) {
            (Body::Ask(a), Sender::Seat(asker)) => {
                if !ev.thread.starts_with("q-") {
                    return Err(refuse("a question's id starts with q-"));
                }
                a.validate().map_err(refuse)?;
                Ok(Thread {
                    priority: Some(a.priority),
                    context: a.context.clone(),
                    question: a.question.clone(),
                    options: a.options.clone(),
                    suggested: a.suggested.clone(),
                    reason: a.reason.clone(),
                    example: a.example.clone(),
                    ..opened(ThreadKind::Question, asker, a.title.trim(), &a.issue)
                })
            }
            (
                Body::Start {
                    title,
                    issue,
                    body,
                    model,
                    ..
                },
                _,
            ) => {
                if !ev.thread.starts_with("c-") {
                    return Err(refuse("a conversation's id starts with c-"));
                }
                check_title(title).map_err(refuse)?;
                if body.trim().is_empty() {
                    return Err(refuse("a conversation needs a message"));
                }
                Ok(Thread {
                    messages: vec![message(body.clone())],
                    model: model.clone(),
                    ..opened(ThreadKind::Conversation, seat, title, issue)
                })
            }
            // The deputy's answer to a wake: its subject has no thread yet.
            (Body::Message { opens: Some(o), .. }, Sender::Seat(_))
                if o.named && ev.thread.starts_with("c-") =>
            {
                check_title(&o.title).map_err(refuse)?;
                let new = opened(ThreadKind::Conversation, seat, o.title.trim(), &o.issue);
                folded(Some(&new), ev, seat)
            }
            (Body::Act { act, request, .. }, _) => {
                let said = ask::sentence(*act, request);
                let title: String = said.chars().take(TITLE_MAX).collect();
                Ok(opened(ThreadKind::Conversation, seat, &title, &None))
            }
            (Body::Record { day, .. }, _) => {
                let title = day_title(day).ok_or_else(|| refuse(format!("no day {day:?}")))?;
                let new = Thread {
                    day: Some(day.clone()),
                    ..opened(ThreadKind::Conversation, seat, &title, &None)
                };
                folded(Some(&new), ev, seat)
            }
            _ => Err(refuse(format!("no thread {}", ev.thread))),
        };
    };

    let mut t = old.clone();
    // An event that an `unskip` gives comes after later ones, and sets nothing back.
    t.seq = t.seq.max(ev.seq.unwrap_or(0));
    t.updated_at = t.updated_at.max(ev.at.clone());
    match &ev.body {
        Body::Ask(_) | Body::Start { .. } => {
            return Err(refuse(format!("thread {} exists", ev.thread)));
        }
        Body::Message {
            text,
            outcome,
            links,
            unknown,
            asks_back,
            thread_only,
            model,
            opens,
        } => {
            if text.trim().is_empty() {
                return Err(refuse("an empty message"));
            }
            // Something new has happened. A question keeps its end, and so does a day's record.
            if opens.is_some()
                && t.kind == ThreadKind::Conversation
                && t.state == ThreadState::Closed
                && t.day.is_none()
            {
                t.state = ThreadState::Open;
            }
            t.messages.push(Message {
                outcome: *outcome && t.owner_spoke(),
                links: links.clone(),
                unknown: *unknown,
                asks_back: *asks_back,
                thread_only: *thread_only,
                model: model.clone(),
                ..message(text.clone())
            });
        }
        Body::Withdraw { reason } => {
            if t.kind != ThreadKind::Question || !t.is_open() {
                return Err(refuse("only an open question is withdrawn"));
            }
            // The asker waits until its own withdrawal, so another's would leave it waiting.
            if !matches!(&ev.sender, Sender::Seat(seat) if *seat == t.seat) {
                return Err(refuse(format!("the question is {}'s to withdraw", t.seat)));
            }
            t.state = ThreadState::Withdrawn;
            t.messages.push(message(if reason.trim().is_empty() {
                "withdrawn".to_string()
            } else {
                format!("withdrawn: {}", reason.trim())
            }));
        }
        Body::Answer {
            choice,
            option,
            text,
            note,
        } => {
            if t.kind != ThreadKind::Question || !t.is_open() {
                return Err(refuse(format!(
                    "only an open question is answered: {} is {}",
                    t.id, t.state
                )));
            }
            let option = match choice {
                Choice::Accept => Some(
                    t.suggested
                        .clone()
                        .ok_or_else(|| refuse("accept: the question suggests no option"))?,
                ),
                Choice::Option => {
                    let o = option.clone().ok_or_else(|| refuse("option: which one?"))?;
                    if t.option(&o).is_none() {
                        return Err(refuse(format!("option {o:?} is not one of the options")));
                    }
                    Some(o)
                }
                Choice::Reject => None,
                Choice::Other => {
                    if text.trim().is_empty() {
                        return Err(refuse("other: the answer is empty"));
                    }
                    None
                }
            };
            let Sender::Owner(signed) = &ev.sender else {
                return Err(refuse("an answer that is not the owner's"));
            };
            let a = Answer {
                choice: *choice,
                option,
                text: if *choice == Choice::Other {
                    text.clone()
                } else {
                    String::new()
                },
                note: note.clone(),
                user: signed.user(),
                handle: signed.handle.clone(),
                at: ev.at.clone(),
                relayed: signed.relayed,
                fate: Fate::default(),
            };
            let said = t.answer_text(&a, usize::MAX);
            t.decisions.push(Decision {
                id: decision_id(&ev.id),
                at: ev.at.clone(),
                line: answer_line(&t, &a),
                by: OWNER.into(),
                message: Some(ev.id.clone()),
                issue: t.issue.as_deref().and_then(issue_ref),
                replaces: None,
                replaced_by: None,
                struck_at: None,
            });
            t.state = ThreadState::Answered;
            t.answer = Some(a);
            t.messages.push(message(format!("Answer: {said}")));
        }
        Body::OwnerMessage {
            body,
            model,
            model_stays,
        } => {
            // Its seat is the operator's, which no bridge serves: a note would wait for ever.
            if let Some(day) = &t.day {
                return Err(refuse(format!(
                    "{} is a record of the terminal on {day}, and nobody is told of a message in \
                     it: start a new conversation",
                    t.id
                )));
            }
            if body.trim().is_empty() {
                return Err(refuse("an empty message"));
            }
            if *model_stays {
                if model.is_none() {
                    return Err(refuse(
                        "`model_stays` goes with a `model`, and there is none",
                    ));
                }
                t.model.clone_from(model);
            }
            t.messages.push(message(body.clone()));
        }
        Body::Close => {
            if t.kind != ThreadKind::Conversation || !t.is_open() {
                return Err(refuse("only an open conversation is closed"));
            }
            t.state = ThreadState::Closed;
            t.close_proposals(&ev.at);
            t.messages.push(message("closed".into()));
        }
        Body::Accept { .. } | Body::Decline { .. } | Body::Act { .. } => {
            return Err(refuse("a tap is no message of the thread"));
        }
        Body::Decide {
            line,
            issue,
            message: rests_on,
            replaces,
        } => {
            let d = Decision {
                id: decision_id(&ev.id),
                at: ev.at.clone(),
                line: decision_line(line),
                by: writer.into(),
                message: rests_on.clone(),
                // Without one it is about the thread's.
                issue: issue
                    .clone()
                    .or_else(|| t.issue.as_deref().and_then(issue_ref)),
                replaces: replaces.clone(),
                replaced_by: None,
                struck_at: None,
            };
            if d.line.is_empty() {
                return Err(refuse("an empty decision"));
            }
            t.messages
                .push(message(format!("Decision {}: {}", d.id, d.line)));
            t.decisions.push(d);
        }
        Body::Correct {
            decision,
            line,
            issue,
        } => {
            let d = standing(&mut t, decision)?;
            let before = d.clone();
            if let Some(line) = line {
                d.line = decision_line(line);
                d.by = writer.into();
            }
            if issue.is_some() {
                d.issue.clone_from(issue);
            }
            if d.line.is_empty() {
                return Err(refuse("an empty decision"));
            }
            if *d == before {
                return Err(refuse(format!("decision {decision} says that already")));
            }
            let about = d.issue.as_ref().map(|i| format!(" ({i})"));
            let said = format!(
                "Decision {decision} corrected: {}{}",
                d.line,
                about.unwrap_or_default()
            );
            t.messages.push(message(said));
        }
        Body::Strike { decision } => {
            let d = standing(&mut t, decision)?;
            d.struck_at = Some(ev.at.clone());
            let said = format!("Decision {decision} struck: {}", d.line);
            t.messages.push(message(said));
        }
        Body::Record { body, left_out, .. } => {
            t.messages.push(Message {
                via: Some(Via::Terminal),
                left_out: *left_out,
                ..message(recorded(body, *left_out)?)
            });
        }
        Body::Closed { reason, mended } => {
            let ended = t.end_proposals(&ev.at, CUT_OFF);
            // A thread that has its end keeps it.
            let what = match (t.is_open(), ended, *mended) {
                (true, ..) => "closed by the operator",
                (_, true, _) => "what was still open here is ended by the operator",
                (_, _, true) => "the record is mended by the operator",
                _ => {
                    return Err(refuse(format!(
                        "{} is not open: it is {}, and no act of it is on its way",
                        t.id, t.state
                    )));
                }
            };
            if t.is_open() {
                t.state = ThreadState::Closed;
            }
            t.messages.push(message(format!("{what}: {reason}")));
        }
    }
    Ok(t)
}

/// The decision `id` to be changed: one that is there and is not struck.
fn standing<'a>(t: &'a mut Thread, id: &str) -> Result<&'a mut Decision, Refused> {
    let thread = t.id.clone();
    let d = t
        .touch_decision(id)
        .ok_or_else(|| refuse(format!("no decision {id} in {thread}")))?;
    match d.struck_at {
        Some(_) => Err(refuse(format!("decision {id} is struck"))),
        None => Ok(d),
    }
}

/// The text of the note that carries the owner's words of `body` to the thread's seat; `t`
/// is the record with them in it. `None`: no note goes out. `at` is when they were said,
/// and at most `quote` bytes of an agent's text are quoted.
pub fn note_text(
    t: &Thread,
    body: &Body,
    signed: &Signed,
    at: &str,
    quote: usize,
) -> Option<String> {
    let (who, from) = (signed.who(), signed.from());
    let cite = format!(
        "Quote it on the owning issue as `{who}, {}: \"...\"`, naming {} (OWN-4, OWN-10).",
        quote_date(at),
        t.id
    );
    match body {
        Body::Answer { .. } => Some(format!(
            "[owner] Answer from {from}: {} {} ({}): {}\n\nQuestion: {}\n\nThe answer is recorded \
             on its issue without you. When you have acted on it, say what changed with \
             `hgl-ai ask reply {} --outcome --body-file FILE`.",
            t.id,
            t.title,
            t.issue.as_deref().unwrap_or("no issue"),
            t.answer_text(t.answer.as_ref()?, quote),
            clipped(t.question.trim(), quote),
            t.id,
        )),
        Body::OwnerMessage { body, .. } => Some(format!(
            "[owner] Message from {from} in {} {}:\n\n{}\n\nReply with `hgl-ai ask reply {}`. \
             {cite}",
            t.id,
            t.title,
            body.trim_end(),
            t.id,
        )),
        Body::Start { body, .. } => Some(format!(
            "[owner] Conversation from {from}: {} {}\n\n{}\n\nReply with `hgl-ai ask reply \
             {}`. {cite}",
            t.id,
            t.title,
            body.trim_end(),
            t.id,
        )),
        _ => None,
    }
}

/// The text of the note that tells an asker the operator closed its question with no answer
/// (hgl-ai#4731). It states the operator's reason and no word of the owner.
pub fn closed_note_text(thread: &str, reason: &str, quote: usize) -> String {
    format!(
        "[operator] Question {thread} was closed with no answer: {}\n",
        clipped(reason.trim(), quote)
    )
}

/// The text of the note that passes the owner's message `m` of `t` on to another seat. The
/// deputy's `sentence` stands apart from it and says whose it is.
pub fn passed_text(t: &Thread, m: &Message, sentence: &str) -> String {
    let relayed = if m.relayed {
        ", relayed by the operator"
    } else {
        ""
    };
    format!(
        "[owner] Message from {}{relayed} in {} {}, passed on to you:\n\n{}\n\n---\nWhy it comes to \
         you, in the words of the deputy, not the owner's: {sentence}\n\nAnswer in the thread with \
         `hgl-ai ask reply {}`.",
        m.author(),
        t.id,
        t.title,
        m.body.trim_end(),
        t.id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{CLIPPED, Limits},
        settings::Tuning,
    };

    const ID: &str = "q-0123abcd";

    fn limits() -> Limits {
        Tuning::default().limits()
    }

    fn agent(id: &str, seq: u64, body: Body) -> Event {
        Event {
            thread: ID.into(),
            id: id.into(),
            sender: Sender::Seat("claude".into()),
            at: "20261127T100000Z".into(),
            seq: Some(seq),
            body,
        }
    }

    fn ask_event() -> Event {
        let ask = Ask {
            title: "Pick the lowering rule".into(),
            priority: Priority::P1,
            issue: Some("demo#980".into()),
            context: "Two rules apply.".into(),
            question: "Which rule lowers first?".into(),
            options: vec![
                QOption::parse("a:The first").unwrap(),
                QOption::parse("b:The second").unwrap(),
            ],
            suggested: Some("a".into()),
            reason: "It is older.".into(),
            example: "`a + b`".into(),
        };
        agent("e-1", 1, Body::Ask(ask))
    }

    fn signed() -> Signed {
        Signed {
            user: Some("github:owner-login".into()),
            handle: Some("HPH".into()),
            relayed: false,
            via: None,
            session: None,
        }
    }

    fn owner(thread: &str, id: &str, body: Body) -> Event {
        Event {
            thread: thread.into(),
            id: id.into(),
            sender: Sender::Owner(signed()),
            at: "20261127T110000Z".into(),
            seq: None,
            body,
        }
    }

    fn answer(choice: Choice, option: Option<&str>, text: &str, note: &str) -> Body {
        Body::Answer {
            choice,
            option: option.map(String::from),
            text: text.into(),
            note: note.into(),
        }
    }

    fn start(seat: &str) -> Body {
        Body::Start {
            seat: Some(seat.into()),
            title: "Release timing".into(),
            issue: None,
            body: "Can we tag this week?".into(),
            model: None,
        }
    }

    fn note(t: &Thread, ev: &Event, by: &Signed) -> String {
        note_text(t, &ev.body, by, &ev.at, limits().quote).unwrap()
    }

    #[test]
    fn a_question_answered() {
        let ask = ask_event();
        let t = fold(None, &ask, "").unwrap();
        assert_eq!((t.state, t.seat.as_str()), (ThreadState::Open, "claude"));
        assert_eq!((t.priority, t.seq), (Some(Priority::P1), 1));
        assert!(note_text(&t, &ask.body, &signed(), &ask.at, 9).is_none());

        let ans = owner(
            ID,
            "r-1",
            answer(Choice::Accept, None, "", "keep it simple"),
        );
        let t2 = fold(Some(&t), &ans, "").unwrap();
        assert_eq!(t2.state, ThreadState::Answered);
        let a = t2.answer.as_ref().unwrap();
        assert_eq!(a.option.as_deref(), Some("a"));
        assert_eq!(a.handle.as_deref(), Some("HPH"));
        let n = note(&t2, &ans, &signed());
        assert!(
            n.starts_with(
                "[owner] Answer from HPH: q-0123abcd Pick the lowering rule (demo#980): accept \
                 a: The first (note: keep it simple) [HPH, 27 Nov 11:00]"
            ),
            "{n}"
        );
        // The forge adaptor records it on its issue, so the seat is not asked to.
        assert!(!n.contains("owning issue"), "{n}");
        assert_eq!(t2.messages.last().unwrap().signature(), "HPH, 27 Nov 11:00");

        // A second answer is refused, and the record has the first.
        assert!(t2.has("r-1") && fold(Some(&t2), &ans, "").is_err());
        // The same fold makes the same record.
        assert_eq!(fold(Some(&t), &ans, "").unwrap(), t2);
    }

    #[test]
    fn owner_words_only_from_the_owner() {
        let t = fold(None, &ask_event(), "").unwrap();
        // A seat's event with the owner's answer in it.
        let forged = agent("e-2", 2, answer(Choice::Reject, None, "", ""));
        let e = fold(Some(&t), &forged, "").unwrap_err();
        assert!(e.0.contains("the Owner's words from the Agent"), "{e}");
        // An agent's words, and the operator's close, in the owner's request.
        let text = || Body::Message {
            text: "hi".into(),
            outcome: false,
            links: vec![],
            unknown: false,
            asks_back: false,
            thread_only: false,
            model: None,
            opens: None,
        };
        assert!(fold(Some(&t), &owner(ID, "r-1", text()), "").is_err());
        let closed = || Body::Closed {
            reason: "r".into(),
            mended: false,
        };
        assert!(fold(Some(&t), &owner(ID, "r-1", closed()), "").is_err());
        // The way out states nothing but the close.
        let mut way = owner(ID, "r-1", closed());
        way.sender = Sender::Operator;
        let t2 = fold(Some(&t), &way, "").unwrap();
        assert_eq!(t2.messages[0].body, "closed by the operator: r");
        assert!(t2.answer.is_none() && t2.messages[0].user.is_none());
        way.body = answer(Choice::Reject, None, "", "");
        assert!(fold(Some(&t), &way, "").is_err());
    }

    #[test]
    fn answers_are_checked() {
        let t = fold(None, &ask_event(), "").unwrap();
        let bad = |choice, option: Option<&str>, text: &str| {
            let e = owner(ID, "r-1", answer(choice, option, text, ""));
            fold(Some(&t), &e, "").is_err()
        };
        assert!(bad(Choice::Option, Some("z"), ""));
        assert!(bad(Choice::Option, None, ""));
        assert!(bad(Choice::Other, None, "  "));
        assert!(!bad(Choice::Option, Some("b"), ""));
        assert!(!bad(Choice::Other, None, "Neither: fold them"));
    }

    #[test]
    fn conversations() {
        const C: &str = "c-00000001";
        let begin = owner(C, "r-1", start("claude"));
        let t = fold(None, &begin, "claude").unwrap();
        assert_eq!(
            (t.kind, t.seat.as_str()),
            (ThreadKind::Conversation, "claude")
        );
        let n = note(&t, &begin, &signed());
        assert!(n.starts_with("[owner] Conversation from HPH: c-00000001 Release timing"));
        assert_eq!(t.messages[0].handle.as_deref(), Some("HPH"));
        let mut reply = agent(
            "e-1",
            6,
            Body::Message {
                text: "Thursday, after #980 lands.".into(),
                outcome: false,
                links: vec![],
                unknown: false,
                asks_back: false,
                thread_only: false,
                model: None,
                opens: None,
            },
        );
        reply.thread = C.into();
        let t = fold(Some(&t), &reply, "").unwrap();
        assert_eq!((t.messages.len(), t.seq), (2, 6));
        let good = Body::OwnerMessage {
            body: "Good.".into(),
            model: None,
            model_stays: false,
        };
        let more = owner(C, "r-2", good);
        let t = fold(Some(&t), &more, "").unwrap();
        assert!(
            note(&t, &more, &signed()).starts_with("[owner] Message from HPH in c-00000001"),
            "message"
        );
        assert!(
            t.render().contains("HPH, 27 Nov 11:00 (owner):\nGood."),
            "{}",
            t.render()
        );
        let t = fold(Some(&t), &owner(C, "r-3", Body::Close), "").unwrap();
        assert_eq!(t.state, ThreadState::Closed);
        assert_eq!(t.messages.last().unwrap().handle.as_deref(), Some("HPH"));
        assert!(fold(Some(&t), &owner(C, "r-4", Body::Close), "").is_err());

        // Without a handle the identity signs, and a relayed text says so.
        let mut plain = begin.clone();
        let by = Signed {
            handle: None,
            relayed: true,
            ..signed()
        };
        plain.sender = Sender::Owner(by.clone());
        let t = fold(None, &plain, "claude").unwrap();
        assert!(t.messages[0].relayed && t.render().contains("(owner, relayed by the operator)"));
        assert!(
            note(&t, &plain, &by).starts_with(
                "[owner] Conversation from github:owner-login, relayed by the operator:"
            )
        );
        // A handle is checked.
        plain.sender = Sender::Owner(Signed {
            handle: Some("H@P".into()),
            ..signed()
        });
        assert!(fold(None, &plain, "claude").is_err());
        // An agent cannot start a conversation in the owner's name, nor the owner under a
        // question's id.
        let mut forged = begin.clone();
        forged.sender = Sender::Seat("claude".into());
        assert!(fold(None, &forged, "claude").is_err());
        assert!(fold(None, &owner(ID, "r-1", start("claude")), "claude").is_err());
    }

    /// The agent's text that a note quotes is bounded, so choosing an option always fits.
    #[test]
    fn notes_quote_a_bounded_text() {
        let mut t = fold(None, &ask_event(), "").unwrap();
        t.question = format!("{}END-OF-QUESTION", "q".repeat(600 << 10));
        t.options[0].line = format!("{}END-OF-OPTION", "o".repeat(600 << 10));
        let accept = owner(ID, "r-1", answer(Choice::Accept, None, "", ""));
        let t = fold(Some(&t), &accept, "").unwrap();
        let n = note(&t, &accept, &signed());
        let quote = limits().quote;
        assert!(n.len() > 2 * quote && n.len() < 2 * quote + 1024);
        assert!(!n.contains("END-OF-") && n.contains(CLIPPED));
    }

    /// Two 600 KiB replies and many more: the record stays within its bound, and what it
    /// leaves out is given back whole.
    #[test]
    fn records_stay_bounded() {
        let limits = limits();
        let mut t = fold(None, &ask_event(), "").unwrap();
        let big = "x".repeat(600 << 10);
        let say = |t: &Thread, i: u64, text: String| {
            let body = Body::Message {
                text,
                outcome: false,
                links: vec![],
                unknown: false,
                asks_back: false,
                thread_only: false,
                model: None,
                opens: None,
            };
            let ev = agent(&format!("m-{i}"), 2 + i, body);
            fold(Some(t), &ev, "").unwrap()
        };
        for i in 0..2 {
            t = say(&t, i, big.clone());
        }
        assert!(t.encoded_len() > limits.record, "unbounded, it is too big");
        let left = t.bound(&limits);
        assert!(t.encoded_len() <= limits.record, "{}", t.encoded_len());
        assert!(t.cut && t.messages.len() == 2 && t.partial());
        assert_eq!(left.cut.len(), 2);
        assert!(left.cut.iter().all(|m| m.body == big));
        let mut dropped = Vec::new();
        for i in 2..62 {
            t = say(&t, i, format!("m{i}"));
            dropped.extend(t.bound(&limits).dropped.into_iter().map(|(n, _)| n));
        }
        assert_eq!(t.messages.len(), limits.messages);
        assert_eq!((t.older, dropped), (12, (0..12).collect()));
        assert_eq!(t.messages.last().unwrap().body, "m61");
        assert!(t.encoded_len() <= limits.record);
    }

    #[test]
    fn withdraw_and_json() {
        let t = fold(None, &ask_event(), "").unwrap();
        let w = agent(
            "e-2",
            2,
            Body::Withdraw {
                reason: "settled on the forge".into(),
            },
        );
        let t = fold(Some(&t), &w, "").unwrap();
        assert_eq!(t.state, ThreadState::Withdrawn);
        assert_eq!(t.messages[0].body, "withdrawn: settled on the forge");
        assert!(fold(Some(&t), &w, "").is_err());
        let Body::Ask(ask) = ask_event().body else {
            unreachable!()
        };
        let mut j = serde_json::to_value(&ask).unwrap();
        assert_eq!(j["priority"], "p1");
        j["type"] = "ask".into();
        assert_eq!(serde_json::from_value::<Body>(j).unwrap(), Body::Ask(ask));
    }

    #[test]
    fn closed_note_states_only_the_operators_reason() {
        let text = closed_note_text("q-feedf00d", "  asked again as q-feedf00e.  ", 1024);
        assert_eq!(
            text,
            "[operator] Question q-feedf00d was closed with no answer: asked again as q-feedf00e.\n"
        );
        let long = format!("{}END", "r".repeat(2048));
        let cut = closed_note_text("q-feedf00d", &long, 1024);
        assert!(cut.starts_with("[operator] Question q-feedf00d was closed with no answer: "));
        assert!(cut.ends_with('\n'));
        assert!(!cut.contains("END") && cut.contains(CLIPPED));
    }
}
