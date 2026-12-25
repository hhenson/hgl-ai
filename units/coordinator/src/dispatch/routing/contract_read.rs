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
use super::*;
use crate::{events::Said, review_judge::Held};

// The lander finds the request by this rule, whatever the change touches.
const RULE: &str = "contract-read";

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
pub(super) struct Read {
    order: Order,
    done: Option<Word>,
    objection: Option<Word>,
    end: Option<End>,
    /// The NOTE place of the newest review request when the read first held.
    /// A last review asked for by then came too early.
    through: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct Word {
    id: String,
    seq: u64,
    sender: String,
    text: String,
}

/// The end of the turn that took the note in.
#[derive(Serialize, Deserialize)]
struct End {
    turn: String,
    seq: u64,
    sender: String,
    host: String,
    outcome: String,
    clean: bool,
}

/// What the read says of the last review and the landing.
pub(super) enum Gate {
    Waits,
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

    /// The reason to show, if it is no plain wait.
    pub(super) fn reason(&self, c: &Candidate, rules: &Rules, tuning: &Tuning) -> Option<Intent> {
        let Self::Refused(why) = self else {
            return None;
        };
        let why = why.clone().into();
        let mut intent = Intent::escalate(c, rules, why, tuning.escalation_bytes);
        intent.rule = Some(RULE.into());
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
    fn new(order: Order) -> Self {
        Self {
            order,
            done: None,
            objection: None,
            end: None,
            through: None,
        }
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

    /// True once the read holds, false while the designer has yet to finish.
    fn judge(&self, landing: &crate::LandingSettings, what: &str) -> Result<bool, String> {
        // A copy of what a revoked bridge said earlier cannot name a request
        // that came after its cutoff.
        let counts = |sender: &str, seq: u64| {
            let cutoff = landing.cutoff_below(sender, seq);
            !landing.revoked(sender, seq) && cutoff.is_none_or(|at| at < self.order.trigger)
        };
        let done = self.done.as_ref().filter(|w| counts(&w.sender, w.seq));
        if let Some(o) = &self.objection
            && done.is_none_or(|d| d.seq < o.seq)
        {
            return Err(format!(
                "the designer does not pass this {what}: {}",
                o.text
            ));
        }
        let Some(end) = &self.end else {
            return Ok(false);
        };
        if !counts(&end.sender, end.seq) {
            return Err("the bridge that ran the designer's turn is revoked".into());
        }
        if !end.clean {
            return Err(format!("the designer's turn ended {}", end.outcome));
        }
        match done {
            None => Err(
                "the designer's turn ended with no done that names this step, \
                 pull request and head, and the note as its ask"
                    .into(),
            ),
            Some(d) if d.seq < end.seq && d.sender == format!("bridge.{}", end.host) => Ok(true),
            Some(_) => {
                Err("the designer's done is not of the turn that took the request in".into())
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

impl Routing {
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
            .is_none_or(|old| old.id != s.id && old.seq < s.seq)
        {
            *kept = Some(Word {
                text: single_line(&s.text, max_bytes),
                id: s.id,
                seq: s.seq,
                sender: s.sender,
            });
        }
    }

    /// Keep the end of the designer's turn that took the request in.
    pub(in crate::dispatch) fn read_ended(&mut self, m: &Message) {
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
            seq: m.place.seq,
            sender: m.env.sender.clone(),
            host: text("host"),
            outcome: text("outcome"),
            clean: b["phase"] == "ended" && b["outcome"] == "clean",
        };
        // An end is published once. Its copy moves nothing.
        if read
            .end
            .as_ref()
            .is_none_or(|old| old.turn != end.turn && old.seq < end.seq)
        {
            read.end = Some(end);
        }
    }

    /// A contract read whose note may be out with no decision that names it.
    pub(in crate::dispatch) fn untold_read(&self) -> Option<&Order> {
        self.read.as_ref().map(|r| &r.order).filter(|o| !o.sent)
    }
}

impl Handling<'_> {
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
        if Box::pin(self.record_told(hub, &j.row.task, &order)).await?
            && let Some(read) = &mut j.row.routing.read
        {
            read.order.sent = true;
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
                    request(&j.row.task, c, to, (trigger, *rev, at), supersedes)
                }
            };
            j.row.routing.read = Some(Box::new(Read::new(order.clone())));
            *rev = j.save(hub, Some(*rev)).await?;
            Box::pin(self.deliver(hub, j, &order, rev, at, false)).await?;
            let read = j.row.routing.read.as_mut().context("missing read")?;
            read.order.sent = true;
            *rev = j.save(hub, Some(*rev)).await?;
        }
        let newest = j.row.proofs.last_request();
        let read = j.row.routing.read.as_mut().context("missing read")?;
        let before = read.through;
        let gate = match read.judge(&self.landing, subject(c)) {
            Ok(true) => Gate::Open(*read.through.get_or_insert(newest)),
            Ok(false) => Gate::Waits,
            Err(why) => Gate::Refused(why),
        };
        if !gate.open() {
            read.through = None;
        }
        if read.through != before {
            *rev = j.save(hub, Some(*rev)).await?;
        }
        Ok(ControlFlow::Break(Some(gate)))
    }
}

fn request(
    task: &Task,
    c: &Candidate,
    to: Seat,
    (trigger, pool, rules): (u64, Revision, Revision),
    supersedes: Option<String>,
) -> Order {
    let id = format!("read-{trigger}-{}-{}", pool.0, crate::review::scope(task));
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
        visit: c.ready_at,
        intent,
        revision: rules,
        supersedes,
        bind: false,
        sent: false,
        again: None,
        by: None,
    };
    let (repo, issue, what) = (&task.repo, task.issue, subject(c));
    order.intent.text = Some(format!(
        "[coord] {title} {repo}#{} at {}, for {repo}#{issue}. Read only: change and push nothing.\n\n\
         - repo: {repo}\n- issue: {issue}\n- pr: {}\n- head: {}\n- step: {}\n- ask: {}\n\n\
         If the {what} is right, send one `evt.roles.done` in this turn. Its `about` has the repo, \
         issue, pr, head, step and ask above; `ask` is the ID of this note. If it is not, or you \
         cannot read it, send `evt.roles.blocked` with the same `about` and the reason. The last \
         review waits for this. No other text or done counts.",
        c.pr,
        c.head,
        c.pr,
        c.head,
        order.id,
        order.note_id()
    ));
    order
}
