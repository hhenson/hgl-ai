//! The designer's read of a contract change, before its last review (#2693), and
//! of a change to one of the landing settings' `read_paths` (#5144).
//! A step of its own and no reviewer kind: it binds nobody, takes no place in
//! N and is no receipt.
//!
//! One note goes to the designer's topic of the task for each visit of a head,
//! then the decision that names it. The read holds by two statements of one
//! bridge: the designer's `evt.roles.done`, which names the step, the note as
//! its `ask`, the PR and the head, and the clean end of the turn that took the
//! note in.
//!
//! Edits that the designer asks for go to the author by the send-back
//! (`sendback.rs`), once that turn is over. The coordinator escalates after the
//! configured number of author rounds or when the designer needs a person.
use super::*;
use crate::{events::Said, review_judge::Held};
use hgl_ai_kit::{Place, hub};
use regex::{Captures, Regex};
use std::sync::LazyLock;

// The lander finds the request by this rule, whatever the change touches.
pub(super) const RULE: &str = "contract-read";

/// How the designer's text begins where it could not read the change, after the
/// names of the runtime and the role, if it has them. The request asks for it.
static UNREAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\A[^\w\[(]*(?:\[[^\]\n]*\]\s*)?(?:\([^)\n]*\)\s*)?",
        r"\W*(?:could not|cannot) read\b",
    ))
    .expect("unread pattern")
});

/// Both roles use these openings to ask for operator intervention.
static NEEDS_DECISION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\A[^\w\[(]*(?:\[[^\]\n]*\]\s*)?(?:\([^)\n]*\)\s*)?",
        r"\W*(?:needs? (?:a |an )?(?:human|owner|operator|person)(?:'s)? decision|",
        r"needs? a decision (?:by|from) (?:a person|the owner|the operator))\b",
    ))
    .expect("decision pattern")
});

pub(super) fn needs_operator(text: &str) -> bool {
    UNREAD.is_match(text) || NEEDS_DECISION.is_match(text)
}

pub(super) fn round_count(rounds: usize) -> String {
    let suffix = if rounds == 1 { "" } else { "s" };
    format!("{rounds} author round{suffix}")
}

pub(super) fn read_event(seq: u64) -> String {
    format!("`nats stream get {} {seq}`", hub::EVENTS)
}

/// One escape of [`single_line`]. A backslash of the text itself is doubled there,
/// so that the letter after it is no escape.
static ESCAPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\\(u\{[0-9a-f]+\}|.)").expect("escape pattern"));

/// How a reason begins that rests on the designer's text. The place comes first,
/// since a reason is cut.
pub(super) fn whole_at(seq: u64) -> String {
    format!("EVT {seq} has the whole text of the designer; ")
}

/// What the texts call the change.
fn subject(c: &Candidate) -> &'static str {
    if c.area.contracts {
        "contract"
    } else {
        "change"
    }
}

/// The request in force and what came of it.
#[derive(Serialize, Deserialize)]
pub(in crate::dispatch) struct Read {
    order: Order,
    done: Option<Word>,
    objection: Option<Word>,
    end: Option<End>,
    /// The NOTE place of the newest review request when the read first held.
    /// A last review asked for by then came too early.
    through: Option<u64>,
    /// The author has the edits that this read asks for.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    returned: bool,
    /// Author rounds before this read.
    #[serde(default, skip_serializing_if = "is_zero")]
    rounds: usize,
    /// Older rows used a boolean for the earlier round.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    again: bool,
}

/// The refused reads that a person was told of. They stay beside the review's
/// order, which another can take the place of.
#[derive(Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Alerts {
    /// Those of one turn.
    told: Vec<Refusal>,
    /// Whether a label held the task at the last look.
    held: bool,
    /// The turn that gives no new alert while the hold lasts.
    before: Option<String>,
    /// A hold has ended, so what still stands is told once more.
    renew: bool,
}

impl Alerts {
    pub(super) fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(PartialEq, Serialize, Deserialize)]
struct Refusal {
    pr: u64,
    head: String,
    turn: Option<String>,
    /// The digest of the whole reason.
    whole: String,
}

impl Refusal {
    fn of(i: &Intent) -> Self {
        Self {
            pr: i.pr,
            head: i.head.clone(),
            turn: i.cause.clone(),
            whole: i.whole.clone(),
        }
    }

    fn same_turn(&self, other: &Self) -> bool {
        (self.pr, &self.head, &self.turn) == (other.pr, &other.head, &other.turn)
    }
}

fn is_zero(rounds: &usize) -> bool {
    *rounds == 0
}

#[derive(Serialize, Deserialize)]
struct Word {
    id: String,
    seq: u64,
    /// The EVT that `seq` is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    sender: String,
    text: String,
    /// Whether the whole text says that the change could not be read. Rows from
    /// before #6151 do not have it until [`Word::classify`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unread: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decision: Option<bool>,
    /// Older rows used an ellipsis as their only truncation marker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cut: Option<bool>,
}

impl Word {
    fn at(&self) -> At {
        At {
            seq: self.seq,
            origin: self.origin,
        }
    }

    /// Find its EVT if an earlier version saved it without.
    async fn date(&mut self, hub: &dyn Hub, task: &Task) -> Result<()> {
        if self.origin.is_none() {
            let sender = &self.sender;
            let same = |m: &Message| {
                m.env.sender == *sender && matches!(fact(m), Ok(Fact::Said(t, _)) if t == *task)
            };
            let found = Origin::of_event(hub, self.seq, &self.id, same).await?;
            self.origin = Some(found);
        }
        Ok(())
    }

    /// Judge an objection of an older row by its event, or where EVT no longer
    /// has that by the bounded line that is left. False if it was judged before.
    async fn classify(&mut self, hub: &dyn Hub) -> Result<bool> {
        if self.unread.is_some() && self.decision.is_some() {
            return Ok(false);
        }
        let source = hub.read_at(&Place::new(hub::EVENTS, self.seq)).await?;
        let source = source.filter(|m| m.env.id == self.id);
        let whole = source.as_ref().and_then(|m| m.body["text"].as_str());
        let line;
        let text = match whole {
            Some(text) => text,
            None => {
                line = self.decoded_line();
                &line
            }
        };
        let unread = UNREAD.is_match(text);
        let decision = NEEDS_DECISION.is_match(text);
        self.unread.get_or_insert(unread);
        self.decision.get_or_insert(decision);
        Ok(true)
    }

    fn decoded_line(&self) -> std::borrow::Cow<'_, str> {
        ESCAPE.replace_all(&self.text, |found: &Captures<'_>| match &found[1] {
            "n" => "\n".to_owned(),
            "r" => "\r".to_owned(),
            "t" => "\t".to_owned(),
            "0" => "\0".to_owned(),
            other => {
                let code = other.strip_prefix("u{").and_then(|c| c.strip_suffix('}'));
                let code = code.and_then(|c| u32::from_str_radix(c, 16).ok());
                let shown = code.and_then(char::from_u32);
                // A backslash or a quote stands for itself.
                shown.map_or_else(|| other.to_owned(), String::from)
            }
        })
    }
}

/// The edits that the designer asks for, by the EVT place that has them whole.
pub(super) struct Edits {
    pub id: String,
    pub seq: u64,
    /// One bounded line of them.
    pub summary: String,
}

/// The end of the turn that took the note in.
#[derive(Serialize, Deserialize)]
struct End {
    turn: String,
    seq: u64,
    /// The EVT that `seq` is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    sender: String,
    host: String,
    outcome: String,
    clean: bool,
}

impl End {
    fn at(&self) -> At {
        At {
            seq: self.seq,
            origin: self.origin,
        }
    }

    /// Find its EVT if an earlier version saved it without.
    async fn date(&mut self, hub: &dyn Hub) -> Result<()> {
        if self.origin.is_none() {
            let (sender, turn) = (&self.sender, self.turn.as_str());
            let same = |m: &Message| {
                m.env.sender == *sender
                    && m.body["id"] == turn
                    && matches!(m.body["phase"].as_str(), Some("ended" | "failed"))
            };
            let found = Origin::of_place(hub, &["evt.bridge.turn"], self.seq, same).await?;
            self.origin = Some(found);
        }
        Ok(())
    }
}

/// What the read says of the last review and the landing.
pub(super) enum Gate {
    Waits,
    /// The author has to make these first.
    Edits(Edits),
    Refused(String),
    /// Open to a review that was asked for after this NOTE place.
    Open(u64),
}

impl Gate {
    pub(super) fn open(&self) -> bool {
        matches!(self, Self::Open(_))
    }

    /// The NOTE place through which a last review was asked for too early.
    pub(super) fn through(&self) -> Option<u64> {
        match self {
            Self::Open(through) => Some(*through),
            _ => None,
        }
    }

    /// What goes back to the author.
    pub(super) fn edits(&self) -> Option<&Edits> {
        match self {
            Self::Edits(edits) => Some(edits),
            _ => None,
        }
    }

    /// The reason to show a person, if there is one.
    pub(super) fn reason(
        &self,
        c: &Candidate,
        rules: &Rules,
        tuning: &Tuning,
        turn: Option<&str>,
    ) -> Option<Intent> {
        let Self::Refused(why) = self else {
            return None;
        };
        let why = why.clone().into();
        let mut intent = Intent::escalate(c, rules, why, tuning.escalation_bytes);
        intent.rule = Some(RULE.into());
        intent.cause = turn.map(str::to_owned);
        Some(intent)
    }
}

/// The receipts that cannot take the last stage.
pub(super) fn held(gate: Option<&Gate>, facts: &Checked<'_>) -> Held {
    match gate {
        None => Held::No,
        Some(Gate::Open(through)) => Held::Early(facts.requested_through(*through)),
        Some(_) => Held::All,
    }
}

pub(super) fn claim_gate(
    row: &Row,
    candidate: &Candidate,
    rules: &Rules,
    landing: &crate::LandingSettings,
    tuning: &Tuning,
) -> Option<Gate> {
    if !candidate.area.needs_read() {
        return None;
    }
    let to = match reader(row, candidate, rules) {
        Ok(to) => to,
        Err(why) => return Some(Gate::Refused(why)),
    };
    let gate = row
        .routing
        .read
        .as_ref()
        .filter(|read| read.order.sent && row.visits(&read.order))
        .filter(|read| read.order.intent.recipient.as_ref() == Some(&to))
        .map_or(Gate::Waits, |read| {
            read.judge(
                landing,
                subject(candidate),
                row.proofs.last_request(),
                tuning,
            )
        });
    Some(gate)
}

/// The designer's topic of the task, if the designer can read this change.
fn reader(row: &Row, c: &Candidate, rules: &Rules) -> Result<Seat, String> {
    let designer = control(rules, "designer").ok_or_else(|| {
        format!(
            "the {} needs the designer's read, and the rules name no single designer",
            subject(c)
        )
    })?;
    // A topic's turns count as its control seat's.
    if row
        .review
        .writers
        .contributors()?
        .contains(&designer.key()?)
    {
        let what = if c.area.contracts {
            "contract change"
        } else {
            "change"
        };
        return Err(format!(
            "the designer wrote this {what} and cannot read it alone"
        ));
    }
    let Seat::Control { name } = designer else {
        return Err("the designer is no control seat".into());
    };
    Ok(Seat::Topic {
        name,
        repo: row.task.repo.clone(),
        issue: row.task.issue,
    })
}

impl Read {
    pub(in crate::dispatch) fn unanswered_order(&self) -> Option<&Order> {
        (self.order.sent && self.done.is_none() && self.objection.is_none()).then_some(&self.order)
    }

    fn new(order: Order) -> Self {
        Self {
            order,
            done: None,
            objection: None,
            end: None,
            through: None,
            returned: false,
            rounds: 0,
            again: false,
        }
    }

    pub(super) fn order_mut(&mut self) -> &mut Order {
        &mut self.order
    }

    pub(super) fn turn(&self) -> Option<(&str, u64)> {
        self.end.as_ref().map(|end| (end.turn.as_str(), end.seq))
    }

    /// Find the EVT of what the designer said and of the turn's end, where an
    /// earlier version saved the place alone.
    pub(super) async fn date(&mut self, hub: &dyn Hub, task: &Task) -> Result<()> {
        for word in [&mut self.done, &mut self.objection].into_iter().flatten() {
            word.date(hub, task).await?;
        }
        if let Some(end) = &mut self.end {
            end.date(hub).await?;
        }
        Ok(())
    }

    /// Whether a new request for this pull request comes after a round of its
    /// author.
    fn answered(&self, pr: u64) -> usize {
        if self.order.intent.pr == pr && self.through.is_none() {
            self.earlier_rounds()
                .saturating_add(usize::from(self.returned))
        } else {
            0
        }
    }

    fn earlier_rounds(&self) -> usize {
        self.rounds.max(usize::from(self.again))
    }

    /// Whether these words name this request, and nothing else. A done has to
    /// name the note as its `ask`, as the lander requires; an objection need not.
    fn asked(&self, s: &Said) -> bool {
        let i = &self.order.intent;
        let note = self.order.note_id();
        s.step == self.order.id
            && s.pr == i.pr
            && s.head == i.head
            && Some(&s.seat) == i.recipient.as_ref()
            && s.note.as_ref().is_none_or(|id| *id == note)
            && (s.objects || s.ask.as_ref() == Some(&note))
    }

    /// How the read stands. `newest` is the place of the newest review request.
    fn judge(
        &self,
        landing: &crate::LandingSettings,
        what: &str,
        newest: u64,
        tuning: &Tuning,
    ) -> Gate {
        match self.holds(landing, what, tuning) {
            Ok(true) => Gate::Open(self.through.unwrap_or(newest)),
            Ok(false) => Gate::Waits,
            Err(gate) => gate,
        }
    }

    /// True once the read holds, false while the designer has yet to finish.
    fn holds(
        &self,
        landing: &crate::LandingSettings,
        what: &str,
        tuning: &Tuning,
    ) -> Result<bool, Gate> {
        // Until the turn is over a later done of it can lift what it said.
        let Some(end) = &self.end else {
            return Ok(false);
        };
        // A copy of what a revoked bridge said earlier cannot name a request
        // that came after its cutoff.
        let counts = |sender: &str, seq: u64| {
            let cutoff = landing.cutoff_below(sender, seq);
            !landing.revoked(sender, seq) && cutoff.is_none_or(|at| at < self.order.trigger)
        };
        let of_turn =
            |w: &Word| end.at().newer(&w.at()) && w.sender == format!("bridge.{}", end.host);
        let done = self.done.as_ref().filter(|w| counts(&w.sender, w.seq));
        // Like the lander, let one stand whoever sent it.
        let objection = self.objection.as_ref();
        let objection = objection.filter(|o| done.is_none_or(|d| o.at().newer(&d.at())));
        let rounds = self.earlier_rounds();
        let refused = |why: String| {
            let count = round_count(self.answered(self.order.intent.pr));
            Err(Gate::Refused(match objection {
                Some(o) => {
                    let text = format!("{count}; {}{why}: {}", whole_at(o.seq), o.text);
                    if o.cut.unwrap_or_else(|| o.text.ends_with('…'))
                        || crate::redact::line(&text).len() > tuning.escalation_bytes
                    {
                        format!("{count}; Excerpt: EVT {}: {why}: {}", o.seq, o.text)
                    } else {
                        text
                    }
                }
                None => format!("{count}; {why}"),
            }))
        };
        if !counts(&end.sender, end.seq) {
            return refused("the bridge that ran the designer's turn is revoked".into());
        }
        if !end.clean {
            return refused(format!("the designer's turn ended {}", end.outcome));
        }
        if let Some(o) = objection {
            if !of_turn(o) || !counts(&o.sender, o.seq) {
                return refused(
                    "the refusal by the designer is not of the turn that took the request in"
                        .into(),
                );
            }
            if o.unread == Some(true) {
                return refused(format!("the designer could not read this {what}"));
            }
            if o.decision == Some(true) {
                return refused(format!(
                    "the designer needs a human decision on this {what}"
                ));
            }
            if !self.returned && rounds >= tuning.contract_rounds {
                return refused(format!("the designer requests more edits to this {what}"));
            }
            return Err(Gate::Edits(Edits {
                id: o.id.clone(),
                seq: o.seq,
                summary: o.text.clone(),
            }));
        }
        match done {
            None => refused(
                "the designer's turn ended with no done that names this step, \
                 pull request and head, and the note as its ask"
                    .into(),
            ),
            Some(d) if of_turn(d) => Ok(true),
            Some(_) => {
                refused("the designer's done is not of the turn that took the request in".into())
            }
        }
    }
}

impl Row {
    /// Whether the review request in force went out by this NOTE place.
    pub(super) fn asked_by(&self, through: u64) -> bool {
        let order = self.routing.review.as_ref().filter(|o| o.sent);
        order.is_some_and(|o| {
            let reviewer = o.intent.reviewer.as_ref();
            reviewer
                .and_then(|(w, _)| self.proofs.newest_request(w, &o.intent.head, o.visit))
                .is_some_and(|request| request <= through)
        })
    }
}

impl Intent {
    /// Whether it tells a person that the designer's read was refused.
    pub(super) fn refuses_read(&self) -> bool {
        self.action == "escalate" && self.rule.as_deref() == Some(RULE)
    }
}

impl Routing {
    /// Take up whether a label holds the task. True if that has changed.
    pub(super) fn see_hold(&mut self, held: bool, trigger: u64) -> bool {
        let alerts = &mut self.read_alerts;
        if alerts.held == held {
            return false;
        }
        alerts.held = held;
        // A turn that ends with this very event is a new one.
        let turn = self.read.as_ref().and_then(|r| r.turn());
        alerts.before = turn
            .filter(|(_, seq)| held && *seq != trigger)
            .map(|(id, _)| id.to_owned());
        alerts.renew |= !held;
        true
    }

    /// Whether the end of a hold has this refusal told once more.
    pub(super) fn renews(&self, want: &Intent) -> bool {
        self.read_alerts.renew && want.refuses_read()
    }

    /// An order for this refusal takes the slot. Until it is sent nobody was
    /// told by it. What was told of the turn's other reasons stays.
    pub(super) fn ordered(&mut self, intent: &Intent) {
        if intent.refuses_read() {
            let refusal = Refusal::of(intent);
            self.read_alerts.told.retain(|old| *old != refusal);
            self.read_alerts.renew = false;
        }
    }

    /// An alert whose note may be out with no checkpoint of it.
    pub(super) fn unsent_read_alert(&mut self) -> Option<&mut Order> {
        let order = self.review.as_mut();
        order.filter(|o| !o.sent && o.intent.refuses_read())
    }

    /// Put the sent alert of the review's slot on record. True if it was not there.
    pub(super) fn keep_read_alert(&mut self) -> bool {
        let order = self.review.as_ref();
        // Without a controller nobody was told.
        let Some(order) =
            order.filter(|o| o.sent && o.intent.refuses_read() && o.intent.recipient.is_some())
        else {
            return false;
        };
        let mut refusal = Refusal::of(&order.intent);
        // An earlier version saved no turn. It is the saved one, unless that
        // ended after the alert.
        if refusal.turn.is_none()
            && let Some(read) = &self.read
            && let Some(end) = &read.end
            && !end.at().newer(&order.cause())
        {
            refusal.turn = Some(end.turn.clone());
        }
        let alerts = &mut self.read_alerts;
        if alerts.told.contains(&refusal) {
            return false;
        }
        if alerts.held {
            alerts.before.clone_from(&refusal.turn);
        }
        alerts.told.retain(|old| old.same_turn(&refusal));
        alerts.told.push(refusal);
        true
    }

    /// Whether this refusal is not to be told now: a person knows of it, or a
    /// hold keeps it back.
    pub(super) fn mutes(&self, want: &Intent) -> bool {
        let alerts = &self.read_alerts;
        let kept_back = alerts.held && (want.cause.is_none() || want.cause == alerts.before);
        kept_back || (!alerts.renew && alerts.told.contains(&Refusal::of(want)))
    }

    /// Whether the order in the review's slot stays while a refusal is muted.
    pub(super) fn keeps_read_order(&self) -> bool {
        let order = self.review.as_ref().filter(|o| o.intent.refuses_read());
        order.is_some_and(|o| o.sent || self.read_alerts.held)
    }

    /// Keep what the designer says of the request in force.
    pub(in crate::dispatch) fn said(&mut self, s: Said, max_bytes: usize) {
        let Some(read) = self.read.as_mut().filter(|r| r.asked(&s)) else {
            return;
        };
        let kept = if s.objects {
            &mut read.objection
        } else {
            &mut read.done
        };
        if kept
            .as_ref()
            .is_none_or(|old| old.id != s.id && s.at().newer(&old.at()))
        {
            let line = crate::redact::line(&s.text);
            *kept = Some(Word {
                unread: Some(UNREAD.is_match(&s.text)),
                decision: Some(NEEDS_DECISION.is_match(&s.text)),
                cut: Some(line.len() > max_bytes),
                text: crate::redact::bound(line, max_bytes),
                id: s.id,
                seq: s.seq,
                origin: s.origin,
                sender: s.sender,
            });
        }
    }

    /// Whether the author's send-back is out without these edits, which came
    /// only after it.
    pub(super) fn lacks(&self, edits: &Edits) -> bool {
        let back = self.sendback.as_ref().filter(|o| o.sent);
        back.is_some_and(|o| o.intent.edits != Some(edits.seq))
    }

    /// The author has the complete edits from this read.
    pub(super) fn returned(&mut self, back: &Order) {
        let i = &back.intent;
        if i.edits.is_some()
            && !i.excerpt
            && let Some(read) = &mut self.read
            && read.order.intent.pr == i.pr
            && read.order.intent.head == i.head
            && read
                .objection
                .as_ref()
                .is_some_and(|word| Some(word.seq) == i.edits)
        {
            read.returned = true;
        }
    }

    /// Keep the end of the designer's turn that took the request in.
    pub(in crate::dispatch) fn read_ended(&mut self, m: &Message, at: At) {
        let b = &m.body;
        let Some(read) = &mut self.read else {
            return;
        };
        let note = read.order.note_id();
        let mut notes = b["notes"].as_array().into_iter().flatten();
        let seat = serde_json::from_value::<Seat>(b["seat"].clone()).ok();
        if !matches!(b["phase"].as_str(), Some("ended" | "failed"))
            || !notes.any(|n| n["id"].as_str() == Some(note.as_str()))
            || seat.is_none()
            || seat != read.order.intent.recipient
            || b.get("role").is_some_and(|r| r != "designer")
        {
            return;
        }
        let text = |k: &str| b[k].as_str().unwrap_or_default().to_owned();
        let end = End {
            turn: text("id"),
            seq: at.seq,
            origin: at.origin,
            sender: m.env.sender.clone(),
            host: text("host"),
            outcome: text("outcome"),
            clean: b["phase"] == "ended" && b["outcome"] == "clean",
        };
        // An end is published once. Its copy moves nothing.
        if read
            .end
            .as_ref()
            .is_none_or(|old| old.turn != end.turn && end.at().newer(&old.at()))
        {
            read.end = Some(end);
        }
    }

    /// A contract read whose note may be out with no decision that names it.
    pub(in crate::dispatch) fn untold_read(&self) -> Option<&Order> {
        self.read.as_ref().map(|r| &r.order).filter(|o| !o.sent)
    }
}

/// Keep the old read until the replacement is out. A refusal of an unpublished
/// step restores it, so ordinary routing cannot send the refused order.
#[derive(Serialize, Deserialize)]
pub(in crate::dispatch) struct Renewal {
    pub(in crate::dispatch) push: Option<u64>,
    pub(in crate::dispatch) previous: Box<Read>,
}

impl Handling<'_> {
    /// Replace a completed read under the same pool revision as the operator's
    /// step. The request is on REQ. Its trigger is the EVT tail before the note,
    /// since the Ready may predate a second push of the same commit.
    pub(in crate::dispatch) async fn reserve_read(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        rev: Revision,
        change: (u64, &str),
        by: &crate::events::AskedBy,
    ) -> Result<Result<Renewal, String>> {
        let Some(now) = row.review.visit() else {
            return Ok(Err(
                "the task has no open pull request with a known head".into()
            ));
        };
        if (now.pr, now.head.as_str()) != change || row.review.awaits_push() {
            return Ok(Err(format!(
                "the change is pull request {} at {} now",
                now.pr, now.head
            )));
        }
        let rules_at = self.reading.rules(hub).await?;
        let (doc, rules) = (&rules_at.doc, &rules_at.rules);
        let candidate = row
            .review
            .current(&row.task, rules, &self.landing)
            .and_then(|step| step.choice.ok());
        let Some(c) = candidate.filter(|c| (c.pr, c.head.as_str()) == change) else {
            return Ok(Err("no current Ready for this change".into()));
        };
        if !c.area.needs_read() {
            return Ok(Err("this change needs no designer's read".into()));
        }
        let to = match reader(row, &c, rules) {
            Ok(to) => to,
            Err(why) => return Ok(Err(why)),
        };
        let Some(old) = row.routing.read.as_ref().filter(|r| {
            r.order.sent
                && r.order.intent.pr == c.pr
                && r.order.intent.head == c.head
                && r.through.is_some()
                && matches!(
                    r.holds(&self.landing, subject(&c), &self.tuning.get()),
                    Ok(true)
                )
        }) else {
            return Ok(Err("no completed designer's read for this change".into()));
        };
        let from = self.place_of(hub, hub.events_tail().await?.seq).await?;
        if now.after.newer(&from) || !now.holds(from) {
            return Ok(Err("EVT has not reached the present visit".into()));
        }
        let ready = row.review.ready_place(&row.task, rules, &c);
        let order = request(
            &row.task,
            (&c, ready),
            to,
            (from, rev, doc.revision),
            Some(old.order.id.clone()),
            Some(by.clone()),
        );
        let previous = row
            .routing
            .read
            .replace(Box::new(Read::new(order)))
            .context("missing read")?;
        Ok(Ok(Renewal {
            push: now.push,
            previous,
        }))
    }

    /// Send a saved designer order, or finish its decision if the note is out.
    /// The caller saves the sent flag with the rest of its own transition.
    async fn publish_read(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        order: &Order,
        recover_only: bool,
    ) -> Result<bool> {
        if recover_only {
            if !self.record_told(hub, &j.row.task, order).await? {
                return Ok(false);
            }
        } else {
            self.deliver(
                hub,
                j,
                order,
                rev,
                (order.revision, &inputs::Step::Designer),
                false,
            )
            .await?;
        }
        j.row
            .routing
            .read
            .as_mut()
            .context("missing read")?
            .order
            .sent = true;
        Ok(true)
    }

    /// A lost answer can leave the note or both writes out. Finish those even
    /// if the head has moved, but never start a turn for a superseded visit.
    pub(in crate::dispatch) async fn send_read(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        push: Option<u64>,
    ) -> Result<Handled> {
        let Some(order) = j.row.routing.untold_read().cloned() else {
            return Ok(Handled::Done);
        };
        if self.publish_read(hub, j, rev, &order, true).await? {
            return Ok(Handled::Done);
        }
        let now = j.row.review.visit();
        if !j.row.visits(&order)
            || j.row.review.awaits_push()
            || now.is_some_and(|v| v.push != push || v.after.newer(&order.cause()))
        {
            return Ok(Handled::Refused(
                "the pull request or its visit has changed".into(),
            ));
        }
        match self.publish_read(hub, j, rev, &order, false).await {
            Err(e) if e.is::<inputs::Changed>() => {
                return Ok(Handled::Refused(
                    "the designer's rules changed, ask again".into(),
                ));
            }
            result => result?,
        };
        Ok(Handled::Done)
    }

    /// Finish a request whose note is out, even when its head has gone.
    pub(super) async fn settle_read(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
    ) -> Result<()> {
        let Some(order) = j.row.routing.untold_read().cloned() else {
            return Ok(());
        };
        if Box::pin(self.publish_read(hub, j, rev, &order, true)).await? {
            *rev = j.save(hub, Some(*rev)).await?;
        }
        Ok(())
    }

    /// Ask the designer once for this visit of a change that needs the read,
    /// and say how that stands. None for any other change. Without a trigger nothing new
    /// goes out. It goes on if the task has to be judged again first, by a new
    /// reading.
    pub(super) async fn contract_read(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        c: &Candidate,
        (rules, at): (&Rules, Revision),
        trigger: Option<u64>,
    ) -> Result<ControlFlow<Option<Gate>>> {
        if !c.area.needs_read() {
            return Ok(ControlFlow::Break(None));
        }
        let to = match reader(&j.row, c, rules) {
            Ok(to) => to,
            Err(why) => return Ok(ControlFlow::Break(Some(Gate::Refused(why)))),
        };
        let old = j.row.routing.read.as_ref().map(|r| &r.order);
        let stands =
            old.is_some_and(|o| o.intent.recipient.as_ref() == Some(&to) && j.row.visits(o));
        if !stands || old.is_some_and(|o| !o.sent) {
            let Some(trigger) = trigger else {
                return Ok(ControlFlow::Break(Some(Gate::Waits)));
            };
            if !j.held_fresh() {
                self.reading.end();
                return Ok(ControlFlow::Continue(()));
            }
            // The note of an order that is not sent is not out: `settle_read`
            // has just looked. Keep its ID, and name the rules in force.
            let order = match old.filter(|_| stands) {
                Some(old) => Order {
                    revision: at,
                    ..old.clone()
                },
                None => {
                    let supersedes = old.filter(|o| o.sent).map(|o| o.id.clone());
                    let ready = j.row.review.ready_place(&j.row.task, rules, c);
                    let from = self.place_of(hub, trigger).await?;
                    request(
                        &j.row.task,
                        (c, ready),
                        to,
                        (from, *rev, at),
                        supersedes,
                        None,
                    )
                }
            };
            let earlier = j.row.routing.read.as_ref();
            let mut read = Read::new(order.clone());
            read.rounds = earlier.map_or(0, |r| r.answered(c.pr));
            j.row.routing.read = Some(Box::new(read));
            *rev = j.save(hub, Some(*rev)).await?;
            Box::pin(self.publish_read(hub, j, rev, &order, false)).await?;
            *rev = j.save(hub, Some(*rev)).await?;
        }
        let newest = j.row.proofs.last_request();
        let read = j.row.routing.read.as_mut().context("missing read")?;
        let judged = match &mut read.objection {
            Some(objection) => objection.classify(hub).await?,
            None => false,
        };
        let before = read.through;
        let gate = read.judge(&self.landing, subject(c), newest, &self.tuning.get());
        read.through = gate.through();
        if judged || read.through != before {
            *rev = j.save(hub, Some(*rev)).await?;
        }
        Ok(ControlFlow::Break(Some(gate)))
    }
}

fn request(
    task: &Task,
    (c, ready): (&Candidate, At),
    to: Seat,
    (from, pool, rules): (At, Revision, Revision),
    supersedes: Option<String>,
    by: Option<crate::events::AskedBy>,
) -> Order {
    let trigger = from.seq;
    let id = match &by {
        Some(by) => format!("read-{}", by.key()),
        None => format!("read-{trigger}-{}-{}", pool.0, crate::review::scope(task)),
    };
    let (why, title) = if c.area.contracts {
        (
            "a contract change: the designer reads it before the last review",
            "Contract read",
        )
    } else {
        (
            "a change to one of `read_paths`: the designer reads it before the last review",
            "Designer's read of the change",
        )
    };
    let mut intent = Intent::new(c, "forward", Some(to), why.into());
    intent.rule = Some(RULE.into());
    let mut order = Order {
        id,
        trigger,
        trigger_origin: from.origin,
        visit: ready.seq,
        visit_origin: ready.origin,
        intent,
        revision: rules,
        supersedes,
        bind: false,
        sent: false,
        again: None,
        by: by.map(Box::new),
    };
    let (repo, issue, what) = (&task.repo, task.issue, subject(c));
    order.intent.text = Some(format!(
        "[coord] {title} {repo}#{} at {}, for {repo}#{issue}. Read only: change and push nothing.\n\n\
         - repo: {repo}\n- issue: {issue}\n- pr: {}\n- head: {}\n- step: {}\n- ask: {}\n\n\
         If the {what} is right, send one `evt.roles.done` in this turn. Its `about` has the repo, \
         issue, pr, head, step and ask above; `ask` is the ID of this note. If it is not, send \
         `evt.roles.blocked` with the same `about` and each edit that it needs: the author gets \
         your text. If you cannot read it, send that too, but begin the text with `could not \
         read` and the reason. If you need a person to decide, begin with `needs a human decision`. \
         The last review waits for this. No other text \
         or done counts.",
        c.pr,
        c.head,
        c.pr,
        c.head,
        order.id,
        order.note_id()
    ));
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A word as a row from before #6151 has it.
    fn old(text: &str) -> Word {
        let text = single_line(text, 1024);
        serde_json::from_value(json!({"id":"a","seq":1,"sender":"bridge.host-a","text":text}))
            .unwrap()
    }

    #[test]
    fn only_a_text_that_begins_so_says_that_the_change_was_not_read() {
        for unread in [
            "could not read",
            "Could not read `a.json`: it is gone.",
            "\n\t**Cannot read** the diff",
            "[claude] (designer) Could not read it.",
            "[claude]\r\ncould not read it",
            "\u{feff}\0could not read it",
        ] {
            assert!(UNREAD.is_match(unread), "{unread:?}");
            assert!(UNREAD.is_match(&old(unread).decoded_line()), "{unread:?}");
        }
        for edits in [
            "",
            "[claude] (designer) Three edits.",
            "1. `a.json:1` says bytes.\nCould not read the card.",
            "a.json:1: a v1 reader could not read this field",
            "could not reading",
            // The text itself has a backslash there, and no line end.
            r"\ncould not read",
            r"\tcould not read",
            // No space stands between the words.
            "could\u{200b}not read",
            "could\0not read",
            "could\rnot read",
            "could not\u{1b}read",
        ] {
            assert!(!UNREAD.is_match(edits), "{edits:?}");
            assert!(!UNREAD.is_match(&old(edits).decoded_line()), "{edits:?}");
        }
    }
}
