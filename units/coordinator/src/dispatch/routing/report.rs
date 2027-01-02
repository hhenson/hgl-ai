//! A bound worker that stands still (#3643): its turn ended with nothing open
//! and no Ready in hand, a reviewer's with no receipt for its review (#3713),
//! its turn failed and is not run again (failed.rs), or it says that it is
//! blocked. The operator is told, with one follow-up if the stop persists.
//!
//! What to say is saved in the task's row with the event, under IDs made from
//! the event's place. A cut one is finished and never made twice.
use super::commit::{self, Next};
use super::sendback::{Item, fit};
use super::unserved::ESCALATION;
use super::*;
use crate::{events::COMMIT_REFUSED, redact::quoted};
use hgl_ai_kit::{Time, clock::parse_stamp};

/// Kept through delivery and any follow-up.
#[derive(Serialize, Deserialize)]
pub(in crate::dispatch) struct Report {
    /// The event's EVT place.
    trigger: u64,
    /// The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trigger_in: Option<Origin>,
    /// What tells its IDs from those of an event at the same place of another
    /// EVT. One that an earlier version saved keeps the IDs that it had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mark: Option<String>,
    rule: String,
    worker: Worker,
    head: Option<String>,
    /// None if the rules name no controller.
    to: Option<Seat>,
    reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message_reason: Option<String>,
    text: String,
    /// Its decision is out; its note was held before #3677.
    decided: bool,
    /// The worker had its one more turn at this head, so the owner decides and
    /// nobody is sent a note.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    owner: bool,
    /// It is told once this turn's end gives the head that it is judged at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    held: Option<Held>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pin: Option<Box<pin::Block>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remind_at: Option<Time>,
    /// The escalation that told this first, if only the reminder of that is left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reminder_seconds: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding: Option<u64>,
    /// The note that led to the stop is not a response to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prior_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ask: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) review_note: Option<String>,
    // Keep the bound stable if the reminder is published again after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason_bytes: Option<usize>,
}

/// The turn in which a worker said that it is blocked.
#[derive(Serialize, Deserialize)]
struct Held {
    turn: String,
    binding: u64,
    /// What tells its words from others, for when the head is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    words: Option<String>,
}

/// An escalation that said the same at the same head, and what is left of it.
enum Before {
    /// It is still to go out, or its reminder is still to come.
    Kept(String),
    /// A turn since took it back. Its reminder was due then.
    Gone(String, (Time, usize)),
}

impl Before {
    fn id(&self) -> &str {
        match self {
            Self::Kept(id) | Self::Gone(id, _) => id,
        }
    }
}

/// Who is to act on what is told.
pub(super) enum Decides {
    /// The controller, who can give the worker one more turn.
    Again(Seat),
    /// The controller, or nobody if there is none.
    Control(Option<Seat>),
    /// The one more turn is used.
    Owner,
}

/// The rules of a worker that stands still.
pub(super) const WORKER_RULES: [&str; 3] = ["worker-stalled", "turn-failed", "worker-blocked"];

const USED: &str = "the one more turn at this head is used, so the owner decides";

/// What stopped the worker.
enum Halt {
    Idle {
        /// Each request that was refused, and why.
        refused: Vec<(String, String)>,
        /// The head whose review a reviewer still owes.
        owed: Option<String>,
    },
    Failed {
        /// How often its request went out again before this turn.
        tries: usize,
    },
    /// Its turn failed for the same reason again, and does not go out
    /// again (#5302).
    Repeated {
        /// How many failed turns had this reason since the last clean turn.
        times: usize,
        /// What the task waits for now, if this turn left anything open.
        next: Option<String>,
    },
    /// Its turn ended `prep-failed` or `busy`, and does not go out again.
    Unprepared {
        /// How many: `prep-failed` in a row, `busy` since the last clean turn.
        times: usize,
        /// What the task waits for now, if this turn left anything open.
        next: Option<String>,
    },
    /// Its turn had the release pass of a Ready build and sent no Ready (#6593).
    Unready {
        /// The head that passed.
        head: String,
        /// How many such turns since its last Ready.
        times: usize,
        /// The request of its worker goes out again.
        again: bool,
        /// What the task waits for, if it does not.
        next: Option<String>,
    },
    /// Its work is pushed, and its Ready was refused at the turn's end (#6701).
    ReadyRefused {
        /// The pushed head.
        head: String,
        /// How many failed turns had this reason at this head, if it is repeated.
        times: Option<usize>,
        /// The request of its worker goes out again.
        again: bool,
        /// What the task waits for, if it does not.
        next: Option<String>,
    },
    /// A wrong-branch Ready mend turn (`evt.bridge.turn.v3` `mend`) did not end
    /// clean (#8868). It is told once and never retried automatically.
    MendFailed {
        /// What the task waits for now, if no Ready is in hand.
        next: Option<String>,
    },
    /// A person or the controller ended its turn.
    Settled {
        /// What the task waits for now, if this turn left anything open.
        next: Option<String>,
    },
    Blocked,
    /// Its commit was refused again after the send-back.
    Refused,
}

fn halt(m: &Message) -> Option<(Worker, Halt)> {
    let b = &m.body;
    if m.env.kind == "evt.roles.blocked" {
        let seat = json!(m.env.seat_parts.as_ref()?.seat);
        return Some((serde_json::from_value(seat).ok()?, Halt::Blocked));
    }
    if b["seat"]["kind"] != "worker" {
        return None;
    }
    let halt = match b["phase"].as_str()? {
        // A wrong-branch Ready mend that does not end clean is told to the
        // controller once, whatever its outcome, and never retried (#8868).
        "ended" if failed::is_mend(m) => {
            (b["outcome"] != "clean").then_some(Halt::MendFailed { next: None })?
        }
        "failed" if failed::is_mend(m) => Halt::MendFailed { next: None },
        // It has no `idle`, which only a clean turn gets (#4419).
        "ended" if failed::not_run(b) => Halt::Failed { tries: 0 },
        "ended" => {
            let refused = b.get("idle")?["refused"].as_array();
            let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
            let each = refused.into_iter().flatten().map(|r| {
                let what = format!("{} {} was refused", text(&r["kind"]), text(&r["id"]));
                (what, text(&r["reason"]))
            });
            Halt::Idle {
                refused: each.collect(),
                owed: None,
            }
        }
        // The account's limit is not the worker's fault, nor the task's. Its
        // request goes out again by itself (quota.rs).
        "failed" if b["outcome"] != "quota" => Halt::Failed { tries: 0 },
        _ => return None,
    };
    Some((serde_json::from_value(b["seat"].clone()).ok()?, halt))
}

/// Add to `what` whether the request of a turn that gave no Ready goes out again,
/// and what the task waits for if not.
fn say_next(what: &mut String, again: bool, next: Option<String>) {
    *what += if again {
        ". The worker gets its last request again, with this reason"
    } else {
        ", and it is not run again"
    };
    if let Some(next) = next {
        *what += &format!(". Repair the cause first, then {next}");
    }
}

/// What a failed turn says of its failure.
pub(super) fn failure(b: &Value) -> Vec<(String, String)> {
    let ending = &b["ending"];
    [
        ("error", &b["error"]),
        ("why", &ending["why"]),
        ("reason", &ending["reason"]),
        ("limit", &ending["limit"]),
        ("progress", &b["progress"]),
    ]
    .into_iter()
    .filter_map(|(k, v)| Some((k.to_owned(), v.as_str()?.to_owned())))
    .filter(|(_, v)| !v.is_empty())
    .collect()
}

/// The turn in which the worker spoke, by the bridge's record: the event
/// names none.
fn turn_at(doc: &Value, m: &Message) -> Option<String> {
    let turns = doc["turns"].as_array().into_iter().flatten();
    let all = turns.map(|t| &t["body"]).chain([&doc["turn"]]);
    let mut spoke = all.filter(|t| {
        let at = |k: &str| t[k].as_str().and_then(parse_stamp);
        at("started_at").is_some_and(|start| start <= m.env.time)
            && at("ended_at").is_none_or(|end| m.env.time <= end)
    });
    let turn = spoke.next_back()?;
    turn["id"].as_str().map(str::to_owned)
}

impl Row {
    pub(super) fn current_binding(&self, worker: &Worker, doc: &Value) -> Result<Option<u64>> {
        let mut seats = Snapshot::default();
        seats.seat(doc.clone())?;
        seats.set_aside(&self.task, &self.work.prior, self.reopened());
        let bound = seats.workers.get(worker).filter(|h| !h.cleared);
        Ok(bound.and_then(|h| Some(h.current.as_ref()?.number)))
    }

    /// Whether the implementor's Ready at this head waits for review, signoff
    /// or landing. One that was sent back does not.
    pub(super) fn in_hand(&self, head: Option<&str>) -> bool {
        if self.review.awaits_record() {
            return true;
        }
        let Some((head, at)) = head.and_then(|h| Some((h, self.review.waiting_ready(h)?))) else {
            return false;
        };
        let back = self.routing.sendback.as_ref().is_some_and(|o| {
            o.intent.action == "sendback"
                && o.intent.head == head
                && self.visits(o)
                && !self.withdrawn(&o.intent)
        });
        // One that went to the controller is still reviewed if its PR is open.
        let refused = self.refused_ready.as_ref().is_some_and(|r| {
            !at.newer(&r.ready())
                && (r.to_worker || self.review.visit().is_none_or(|now| now.head != head))
        });
        !back && !refused
    }

    /// The same at the head of the open pull request, or of the newest Ready where
    /// the forge has yet to state its push.
    pub(in crate::dispatch) fn waits_for_review(&self) -> bool {
        let now = self.review.visit().map(|v| v.head);
        let ready = self.review.unstated_ready();
        self.in_hand(now.as_deref()) || ready.is_some_and(|head| self.in_hand(Some(head)))
    }

    /// Judge what waits for the end of this turn, which gives the head. A later
    /// turn does as well: the end was lost.
    fn judge_held(&mut self, m: &Message, at: At, served: bool, (tuning, now): (&Tuning, Time)) {
        let b = &m.body;
        let mut next = 0;
        while let Some(r) = self.reports.get(next) {
            let i = next;
            next += 1;
            let Some(held) = &r.held else {
                continue;
            };
            let same = b["id"] == held.turn.as_str();
            let later = !same && at.newer(&r.place()) && b["seat"] == json!(r.worker.seat());
            let over = match b["phase"].as_str() {
                Some("ended" | "failed") => same || later,
                Some("started") => later,
                _ => false,
            };
            if !over {
                continue;
            }
            let (own, place) = (r.id(), r.place());
            let (worker, to) = (r.worker.clone(), r.to.clone());
            let of = (held.binding, Some(held.turn.clone()));
            let words = held.words.as_ref();
            let key = words.map(|w| crate::waits_for::reason(w, self.head_of(&worker)));
            let before = key.as_ref().and_then(|k| self.said_before(k, now));
            let first = before.as_ref().map_or(own.clone(), |b| b.id().to_owned());
            let decides = self.stalled((first, place), &worker, of, to, served);
            self.reports[i].held = None;
            match (decides, before, key) {
                (Decides::Owner, ..) => self.reports[i].pass_to_owner(tuning),
                (_, Some(Before::Kept(_)), _) => {
                    self.reports.remove(i);
                    next = i;
                }
                (_, Some(Before::Gone(first, until)), _) => {
                    self.reports[i].only_remind(first, until);
                }
                (_, None, Some(key)) => self.waits.tell(&worker.role, key, own),
                (_, None, None) => (),
            }
        }
    }

    /// The escalation that told this reason, until its reminder is due.
    fn said_before(&self, key: &str, now: Time) -> Option<Before> {
        let said = self.waits.told(key, now)?;
        let stands = |r: &Report| r.id() == said.id || r.first.as_ref() == Some(&said.id);
        if self.reports.iter().any(stands) {
            return Some(Before::Kept(said.id.clone()));
        }
        Some(Before::Gone(said.id.clone(), said.until?))
    }

    /// What starts the work again that this worker's last turn left. None if
    /// it left nothing: the Ready is in hand, or no review is owed.
    pub(super) async fn next_step(
        &self,
        hub: &dyn Hub,
        worker: &Worker,
        b: &Value,
    ) -> Result<Option<String>> {
        if crate::worker::review(&worker.role) {
            // An assign goes to the implementor alone.
            let order = self.owed_review(hub, worker, &b["notes"]).await?;
            let Task { repo, issue } = &self.task;
            return Ok(order.map(|o| {
                format!(
                    "its review waits for `hgl-ai coordinator override step {repo}#{issue} \
                     review --pr {} --head {} --reason TEXT`",
                    o.intent.pr, o.intent.head
                )
            }));
        }
        let waits = worker.role == "impl" && !self.in_hand(self.end_head(b));
        let Task { repo, issue } = &self.task;
        Ok(waits.then(|| {
            format!(
                "the task waits for an assign or a note: \
                 `hgl-ai coordinator override step {repo}#{issue} assign --reason TEXT`"
            )
        }))
    }

    /// The review requests to this reviewer that stand, the newest first.
    pub(in crate::dispatch) fn requests_of(&self, worker: &Worker) -> impl Iterator<Item = &Order> {
        // A repeat of the request can be out before it takes its place.
        let repeat = self.stepped.as_ref().and_then(|s| s.open_review());
        let orders = repeat.into_iter().chain(&self.routing.review);
        orders.filter(move |o| {
            let asked = o.intent.reviewer.as_ref().map(|(w, _)| w);
            asked == Some(worker) && self.reviews_now(o)
        })
    }

    /// The review request that this reviewer was given, if it stands, its turn
    /// took it in and no receipt answers it. The turn can name a note that the
    /// row does not have as sent yet, after a cut.
    pub(super) async fn owed_review(
        &self,
        hub: &dyn Hub,
        worker: &Worker,
        notes: &Value,
    ) -> Result<Option<&Order>> {
        let Some(order) = self.requests_of(worker).find(|o| {
            let id = o.note_id();
            let mut taken = notes.as_array().into_iter().flatten();
            taken.any(|n| n["id"] == *id)
        }) else {
            return Ok(None);
        };
        let answered = self.answered(hub, order).await?;
        Ok((!answered).then_some(order))
    }
}

/// A worker that nothing starts again, and what is said of it.
pub(super) struct Halted {
    /// The event's EVT place.
    pub at: At,
    pub rule: &'static str,
    pub worker: Worker,
    pub head: Option<String>,
    pub what: String,
    pub said: Vec<(String, String)>,
    pub message: Option<String>,
}

impl Halted {
    fn read((m, at): (&Message, At), worker: Worker, halt: Halt, doc: &Value) -> Self {
        let b = &m.body;
        let name = worker.seat().written();
        let turn = b["id"].as_str().unwrap_or_default();
        let message = match halt {
            Halt::Blocked => b["text"].as_str().map(str::to_owned),
            Halt::Refused => None,
            _ => crate::redact::turn_summary(b),
        }
        .filter(|text| !text.trim().is_empty());
        let mut head = b["end_head"].as_str().map(str::to_owned);
        let (rule, what, said) = match halt {
            Halt::Idle { refused, owed } => {
                let lacks = match &owed {
                    Some(head) => format!("no receipt for the review of {head}"),
                    None => "nothing open and no Ready in hand".into(),
                };
                head = owed.or(head);
                (
                    "worker-stalled",
                    format!("{name} ended turn {turn} with {lacks}"),
                    refused,
                )
            }
            Halt::MendFailed { next } => {
                let outcome = b["outcome"].as_str().unwrap_or_default();
                let end = b["ending"]["kind"].as_str().filter(|s| !s.is_empty());
                let mend = b["mend"].as_str().unwrap_or_default();
                if let Some(refused) = failed::end_refusal(m) {
                    head = Some(refused.head.to_owned());
                }
                let mut what = format!(
                    "wrong-branch Ready mend turn {turn} of {name} (refusal {mend}) ended \
                     {outcome}"
                );
                if let Some(end) = end {
                    what += &format!(", ending {end}");
                }
                what += ": it is not run again";
                if let Some(next) = next {
                    what += &format!(". Repair the cause first, then {next}");
                }
                ("turn-failed", what, failed::told_by(m))
            }
            Halt::Settled { next } => {
                let mut what = format!(
                    "a person or the controller ended turn {turn} of {name}: it is not run again"
                );
                if let Some(next) = next {
                    what += &format!(", and {next}");
                }
                ("turn-failed", what, failure(b))
            }
            Halt::Unready {
                head: passed,
                times,
                again,
                next,
            } => {
                let outcome = b["outcome"].as_str().unwrap_or_default();
                let mut what = format!(
                    "the release tests passed at {passed}, but turn {turn} of {name}, which was \
                     to send the Ready, failed, outcome {outcome}: no Ready of that head went out"
                );
                if times > 1 {
                    what += &format!(", {times} times since its last Ready");
                }
                head = Some(passed);
                say_next(&mut what, again, next);
                let rule = if again {
                    "turn-failed-retrying"
                } else {
                    "turn-failed"
                };
                (rule, what, failure(b))
            }
            Halt::ReadyRefused {
                head: pushed,
                times,
                again,
                next,
            } => {
                let mut what = format!(
                    "the Ready of {pushed} was refused at the end of turn {turn} of {name}: no \
                     Ready build of that head was asked for"
                );
                if let Some(times) = times {
                    what += &format!(", for the same reason ({times} times)");
                }
                head = Some(pushed);
                say_next(&mut what, again, next);
                ("turn-failed", what, failed::told_by(m))
            }
            Halt::Unprepared { times, next } => {
                let outcome = b["outcome"].as_str().unwrap_or_default();
                let mut what = format!("turn {turn} of {name} ended {outcome}");
                if times > 1 && failed::busy(b) {
                    what += &format!(", {times} times since its last clean turn");
                } else if times > 1 {
                    what += &format!(", {times} in a row");
                }
                what += ": it is not run again";
                if let Some(next) = next {
                    what += &format!(". Repair the cause first, then {next}");
                }
                ("turn-failed", what, failure(b))
            }
            Halt::Repeated { times, next } => {
                let end = b["ending"]["kind"].as_str().filter(|s| !s.is_empty());
                let outcome = b["outcome"].as_str().unwrap_or_default();
                let mut what = format!(
                    "turn {turn} of {name} failed for the same reason ({times} times), \
                     outcome {outcome}"
                );
                if let Some(end) = end {
                    what += &format!(", ending {end}");
                }
                what += ": it is not run again";
                if let Some(next) = next {
                    what += &format!(". Repair the cause first, then {next}");
                }
                ("turn-failed", what, failure(b))
            }
            Halt::Failed { tries } => {
                let end = b["ending"]["kind"].as_str().unwrap_or_default();
                let outcome = b["outcome"].as_str().unwrap_or_default();
                let mut what =
                    format!("turn {turn} of {name} failed, outcome {outcome}, ending {end}");
                if tries > 0 {
                    what += &format!(", after {tries} new tries in a row");
                }
                ("turn-failed", what, failure(b))
            }
            Halt::Blocked => {
                let turn = match turn_at(doc, m) {
                    Some(turn) => format!("in turn {turn}"),
                    None => "in a turn that the bridge no longer shows".into(),
                };
                (
                    "worker-blocked",
                    format!("{name} says {turn} that it is blocked"),
                    Vec::new(),
                )
            }
            Halt::Refused => {
                let refused = &b["commit_refused"];
                let turn = refused["turn"].as_str().unwrap_or_default();
                let what = format!(
                    "commit refused again: {}; {name} has to change these files (turn {turn})",
                    commit::places(refused)
                );
                (COMMIT_REFUSED, what, Vec::new())
            }
        };
        Self {
            at,
            rule,
            worker,
            head,
            what,
            said,
            message,
        }
    }
}

impl Report {
    pub(super) fn new(halted: Halted, decides: Decides, tuning: &Tuning) -> Self {
        let Halted {
            at: place,
            rule,
            worker,
            head,
            what,
            said,
            message,
        } = halted;
        let trigger = place.seq;
        let Task { repo, issue } = &worker.task;
        // Mask and cut each as a lander's line is.
        let said: Vec<_> = said
            .into_iter()
            .map(|(k, v)| {
                let first = v
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or_default();
                (k, single_line(first, tuning.lander_text_bytes))
            })
            .collect();
        let at = head.as_ref().map(|h| format!(" at {h}"));
        let mut title = format!(
            "[coord] Escalated to controller: {repo}#{issue}{}.\n",
            at.unwrap_or_default()
        );
        if let Decides::Again(_) = decides {
            title += &format!(
                "\n`hgl-ai coordinator again {} --reason TEXT` gives this worker one more turn, \
                 once at this head.\n",
                id(&worker.task, place)
            );
        }
        let what = single_line(&what, tuning.escalation_bytes);
        let mut item = Item {
            seq: trigger,
            head: format!("\nAt EVT {trigger} {what}.\n"),
            parts: said
                .iter()
                .map(|(k, v)| format!("\n{k}:\n\n{}", quoted(v, usize::MAX)))
                .collect(),
        };
        let owner = matches!(decides, Decides::Owner);
        let message_reason = message
            .filter(|text| !text.trim().is_empty())
            .map(|text| excerpt(&text, tuning.escalation_bytes));
        if let Some(message) = &message_reason {
            item.parts.insert(0, format!("\n{message}"));
        }
        let mut reason = what;
        for (k, v) in &said {
            reason += &format!("; {k}: {v}");
        }
        let mut report = Self {
            trigger,
            trigger_in: place.origin,
            mark: place.mark(),
            rule: rule.into(),
            head,
            to: match decides {
                Decides::Again(to) => Some(to),
                Decides::Control(to) => to,
                Decides::Owner => None,
            },
            owner: false,
            held: None,
            pin: None,
            remind_at: None,
            first: None,
            reminder_seconds: None,
            binding: None,
            prior_note: None,
            ask: None,
            review_note: None,
            reason_bytes: Some(tuning.escalation_bytes),
            // Masked above. Its escapes must not be escaped again.
            reason: crate::redact::bound(reason, tuning.escalation_bytes),
            message_reason,
            text: fit(title, &[item], tuning.sendback_note_bytes.min(ESCALATION)),
            worker,
            decided: false,
        };
        if owner {
            report.pass_to_owner(tuning);
        }
        report
    }

    fn pass_to_owner(&mut self, tuning: &Tuning) {
        self.to = None;
        self.owner = true;
        // First, since a reader can cut the reason.
        let reason = format!("{USED}: {}", self.reason);
        self.reason = crate::redact::bound(reason, tuning.escalation_bytes);
    }

    pub(super) fn id(&self) -> String {
        id_of(&self.worker.task, self.trigger, self.mark.as_deref())
    }

    pub(super) fn place(&self) -> At {
        At::of(self.trigger, self.trigger_in)
    }

    fn due(&self, now: Time) -> bool {
        self.remind_at.is_some_and(|at| now >= at)
    }

    /// It was told before, so only the reminder of that is left.
    fn only_remind(&mut self, first: String, (at, seconds): (Time, usize)) {
        self.first = Some(first);
        self.decided = true;
        self.reminder_seconds = Some(seconds);
        self.remind_at = Some(at);
    }

    fn follows_up(&self) -> bool {
        WORKER_RULES.contains(&self.rule.as_str())
    }

    pub(in crate::dispatch) fn awaiting_reminder(&self) -> bool {
        self.remind_at.is_some()
    }

    pub(super) fn at_stop(&mut self, row: &Row, binding: u64) {
        self.binding = Some(binding);
        if self.worker.role == "impl" {
            self.prior_note = row.last_note.clone();
        }
    }

    pub(in crate::dispatch) fn resolved_by_ready(&self, at: At) -> bool {
        self.awaiting_reminder()
            && matches!(self.worker.role.as_str(), "impl" | "pin")
            && at.newer(&self.place())
    }

    /// Find the EVT of its event if an earlier version saved it without.
    pub(in crate::dispatch) async fn date(
        &mut self,
        hub: &dyn Hub,
        saved: Option<Time>,
    ) -> Result<()> {
        if self.trigger_in.is_none() {
            self.trigger_in = Origin::left(hub, self.trigger, saved).await?;
        }
        Ok(())
    }

    /// Whether what it says is on record.
    pub(super) async fn told(&self, hub: &dyn Hub) -> Result<bool> {
        told(hub, &self.worker.task, self.place()).await
    }

    async fn stop_stands(&self, hub: &dyn Hub, row: &Row) -> Result<bool> {
        // Ready can be folded before a held or queued stop gets its deadline.
        // Older versions also kept pin reminders after Ready.
        if row
            .review
            .newest_ready()
            .is_some_and(|(at, _)| self.resolved_by_ready(at))
        {
            return Ok(false);
        }
        if let Some(ask) = &self.ask
            && hub
                .doc_get(&format!("doc.owner.thread.{ask}"))
                .await?
                .is_some_and(|doc| !crate::question::is_open(&doc.value))
        {
            return Ok(false);
        }
        let Some(doc) = closing::worker_doc(hub, &self.worker).await? else {
            return Ok(false);
        };
        let Some(binding) = row.current_binding(&self.worker, &doc)? else {
            return Ok(false);
        };
        if self.binding.is_some_and(|old| old != binding) {
            return Ok(false);
        }
        if self.worker.role == "impl" {
            // Both again and step assign record the new note before the
            // bridge can be expected to start a turn. Older reports lack
            // the binding and note snapshot.
            return Ok(if self.binding.is_some() {
                row.last_note == self.prior_note
            } else {
                row.open_note(hub, &doc).await?.is_none()
            });
        }
        if !crate::worker::review(&self.worker.role) {
            return Ok(true);
        }
        let Some(order) = row.requests_of(&self.worker).next() else {
            return Ok(false);
        };
        Ok(
            self.review_note.as_ref() == Some(&order.note_id())
                && !row.answered(hub, order).await?,
        )
    }

    fn about(&self) -> About {
        About {
            repo: Some(self.worker.task.repo.clone()),
            issue: Some(self.worker.task.issue),
            head: self.head.clone(),
            ..About::default()
        }
    }

    fn decision(&self, reminder: bool) -> Draft {
        if self.rule == COMMIT_REFUSED {
            // The task waits for a change of the files, not for a person's word.
            let body = json!({"trigger":self.trigger,"rule":self.rule,"action":"park",
                "for":"change","to":null,"reason":self.reason,"candidates":[],
                "state":"applied"});
            return Draft::new("evt.coordinator.decision", body)
                .v(2)
                .id(self.id())
                .about(self.about());
        }
        let to = match &self.to {
            Some(Seat::Control { name }) if !reminder => Some(name),
            _ => None,
        };
        let id = self.id();
        let (id, rule, reason) = if reminder {
            let wait = match self.reminder_seconds {
                None | Some(86_400) => "a day".to_owned(),
                Some(1) => "1 second".to_owned(),
                Some(n) => format!("{n} seconds"),
            };
            let mut summary = format!("Still waiting after {wait}. {}", self.reason);
            if let Some(first) = self.message_reason.as_deref().and_then(|text| {
                text.lines().find_map(|line| {
                    line.strip_prefix("> ")
                        .filter(|text| !text.trim().is_empty())
                })
            }) {
                summary += " — ";
                summary += first;
            }
            (
                format!("reminder-{id}"),
                "worker-stop-reminder",
                crate::redact::bound(
                    summary,
                    self.reason_bytes
                        .unwrap_or_else(|| Tuning::default().escalation_bytes),
                ),
            )
        } else {
            (id, self.rule.as_str(), self.reason.clone())
        };
        let reason = if reminder {
            reason
        } else if let Some(message) = self
            .message_reason
            .as_deref()
            .filter(|text| !text.is_empty())
        {
            // Keep the reason's existing bound, including its heading.
            let limit = self
                .reason_bytes
                .unwrap_or_else(|| Tuning::default().escalation_bytes);
            let room = limit.saturating_sub(reason.len() + 2);
            if room < super::sendback::CUT.len() && message.len() > room {
                let keep = limit.saturating_sub(super::sendback::CUT.len() + 2);
                format!(
                    "{}\n\n{}",
                    crate::redact::bound(reason, keep),
                    super::sendback::CUT
                )
            } else {
                format!("{reason}\n\n{}", bound_quote(message, room))
            }
        } else {
            reason
        };
        let body = json!({"trigger":self.trigger,"rule":rule,"action":"escalate","to":to,
            "reason":reason,"candidates":[],
            "state":if to.is_some() || self.owner || self.follows_up() {"applied"} else {"not-acted"}});
        Draft::new("evt.coordinator.decision", body)
            .v(2)
            .id(id)
            .about(self.about())
    }
}

fn excerpt(message: &str, limit: usize) -> String {
    bound_quote(&quoted(message, usize::MAX), limit)
}

fn bound_quote(message: &str, limit: usize) -> String {
    if message.len() <= limit {
        return message.to_owned();
    }
    let cut = super::sendback::CUT;
    let mut end = limit.saturating_sub(cut.len() + 1);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    let kept = message[..end].trim_end();
    let kept = kept.strip_suffix("\n>").unwrap_or(kept);
    if kept.is_empty() || kept == ">" {
        cut.to_owned()
    } else {
        format!("{kept}\n{cut}")
    }
}

fn id_of(task: &Task, trigger: u64, mark: Option<&str>) -> String {
    let scope = crate::review::scope(task);
    match mark {
        Some(mark) => format!("halted-{trigger}-{mark}-{scope}"),
        None => format!("halted-{trigger}-{scope}"),
    }
}

/// The ID of what is told of the event at this place.
pub(super) fn id(task: &Task, at: At) -> String {
    id_of(task, at.seq, at.mark().as_deref())
}

/// Whether it is on record, also under the ID that an earlier version gave it.
pub(super) async fn told(hub: &dyn Hub, task: &Task, at: At) -> Result<bool> {
    let before = id_of(task, at.seq, None);
    Ok(hub.fetch(&id(task, at)).await?.is_some() || hub.fetch(&before).await?.is_some())
}

impl Handling<'_> {
    /// Keep what the controller has to know of this event of a worker, if it
    /// is anything. The caller saves the row.
    pub(in crate::dispatch) async fn halted(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        m: &Message,
    ) -> Result<()> {
        let at = At::read(hub, m).await?;
        let tuning = self.tuning.get();
        let served = !self.landing.followed(&row.task.repo);
        let started = m.body["phase"] == "started";
        let now = hub.clock().now();
        if started {
            row.judge_held(m, at, served, (&tuning, now));
            // A round end alone does not resume the stopped work.
            let resumes = !quota::round_end_alone(&m.body);
            if resumes && row.waits.at.is_some_and(|said| at.newer(&said)) {
                let task = &row.task;
                let own = |role: &str| m.body["seat"] == json!(task.worker(role).seat());
                row.waits.now.take_if(|w| own(&w.role));
                row.waits.owed.take_if(|o| own(&o.role));
            }
            row.reports.retain(|r| {
                !r.decided
                    || r.place().newer(&at)
                    || json!(r.worker.seat()) != m.body["seat"]
                    || (r.awaiting_reminder() && !resumes)
            });
            row.drop_unserved_escalations(hub, at, &m.body["seat"])
                .await?;
        }
        row.one_more.observe(&row.task, m, at);
        if !started {
            row.judge_held(m, at, served, (&tuning, now));
        }
        row.ended_clean(m, at)?;
        let Some((worker, mut halt)) = halt(m).filter(|(w, _)| w.task == row.task) else {
            return Ok(());
        };
        let Some(doc) = closing::worker_doc(hub, &worker).await? else {
            return Ok(());
        };
        let Some(binding) = row.current_binding(&worker, &doc)? else {
            return Ok(());
        };
        if matches!(halt, Halt::Blocked)
            && served
            && Box::pin(self.wait_said(hub, row, (&worker, m), at)).await?
        {
            return Ok(());
        }
        if matches!(halt, Halt::Blocked)
            && worker.role == "impl"
            && m.body["commit_refused"].is_object()
        {
            match self.refused_commit(hub, row, m, &doc, at).await? {
                Next::Handled => return Ok(()),
                Next::Park => halt = Halt::Refused,
                Next::Tell => (),
            }
        }
        if row.superseded_checkout(hub, &m.body, &worker).await? {
            row.pass_over(&worker, at);
            return Ok(());
        }
        if let Halt::Failed { tries } = &mut halt {
            let again = Box::pin(self.turn_again(hub, row, m, &worker, at)).await?;
            let last = row.failures.get(&worker.role);
            let unready = match last.and_then(|f| f.unready_at(at)) {
                Some(times) => {
                    let head = self.without_ready(hub, row, m, &worker).await?;
                    head.map(|head| (head, times))
                }
                None => None,
            };
            // An end that a later one has overtaken is not told any more.
            let newest = last.is_some_and(|f| At::of(f.at, f.at_in).is(&at));
            let refused = failed::end_refusal(m).filter(|_| worker.role == "impl" && newest);
            if again && unready.is_none() && refused.is_none() {
                return Ok(());
            }
            *tries = last.map_or(0, |f| f.tries);
            let repeated = row.repeated(&worker, m);
            let prep_again = failed::prep_failed(&m.body)
                && last.is_some_and(|f| f.unprepared >= failed::UNPREPARED);
            if let Some(refused) = refused {
                let next = if again || row.in_hand(Some(refused.head)) {
                    None
                } else {
                    row.next_step(hub, &worker, &m.body).await?
                };
                halt = Halt::ReadyRefused {
                    head: refused.head.to_owned(),
                    times: repeated,
                    again,
                    next,
                };
            } else if let Some((head, times)) = unready {
                let next = row.next_step(hub, &worker, &m.body).await?;
                halt = Halt::Unready {
                    head,
                    times,
                    again,
                    next: next.filter(|_| !again),
                };
            } else if failed::not_run(&m.body)
                && (failed::busy(&m.body) || prep_again || repeated.is_none())
            {
                let times = last.map_or(0, |f| {
                    if failed::busy(&m.body) {
                        f.busy
                    } else {
                        f.unprepared
                    }
                });
                let next = row.next_step(hub, &worker, &m.body).await?;
                halt = Halt::Unprepared { times, next };
            } else if failed::ended_on_purpose(&m.body) {
                let next = row.next_step(hub, &worker, &m.body).await?;
                halt = Halt::Settled { next };
            } else if let Some(times) = repeated {
                let next = row.next_step(hub, &worker, &m.body).await?;
                halt = Halt::Repeated { times, next };
            }
        } else if let Halt::MendFailed { next } = &mut halt {
            let refused = failed::end_refusal(m).map(|r| r.head);
            *next = if refused.is_some_and(|h| row.in_hand(Some(h))) {
                None
            } else {
                row.next_step(hub, &worker, &m.body).await?
            };
        }
        // It said what it waits for, and what ends that starts it.
        let waits = row
            .waits
            .now
            .as_ref()
            .is_some_and(|w| w.role == worker.role);
        if waits && matches!(halt, Halt::Idle { .. }) {
            return Ok(());
        }
        if let Halt::Idle { owed, .. } = &mut halt
            && crate::worker::review(&worker.role)
        {
            let order = row.owed_review(hub, &worker, &m.body["notes"]).await?;
            *owed = order.map(|o| o.intent.head.clone());
            if owed.is_none() {
                return Ok(());
            }
        } else if let Halt::Idle { .. } = halt {
            if row.in_hand(m.body["end_head"].as_str()) {
                return Ok(());
            }
            // The builder's refusal of its Ready starts the next one.
            if worker.role == "impl" && row.unbuilt.is_some() {
                return Ok(());
            }
            // A note that this turn did not take in starts the next one. It
            // went out as the turn ended, so the bridge did not see it wait.
            if worker.role == "impl"
                && let Some(id) = row.open_note(hub, &doc).await?
                && let taken = m.body["notes"].as_array()
                && !taken.is_some_and(|all| all.iter().any(|n| n["id"] == *id))
            {
                return Ok(());
            }
        }
        if row.reports.iter().any(|r| r.place().is(&at)) || told(hub, &row.task, at).await? {
            return Ok(());
        }
        let mut held = None;
        // The same words at the same head are no news, until the reminder is due. A pin
        // updater's block has its own check.
        let words = (matches!(halt, Halt::Blocked) && worker.role != "pin").then(|| {
            let text = m.body["text"].as_str().unwrap_or_default();
            crate::waits_for::reason(&format!("{} {text}", worker.role), None)
        });
        let head = row.head_of(&worker);
        let key = words.as_ref().map(|w| crate::waits_for::reason(w, head));
        let before = key.as_ref().and_then(|k| row.said_before(k, now));
        let decides = if let Halt::Refused = halt {
            Decides::Control(None)
        } else {
            let turn = match halt {
                Halt::Blocked => turn_at(&doc, m),
                _ => m.body["id"].as_str().map(str::to_owned),
            };
            let to = control(&self.reading.rules(hub).await?.rules, "controller");
            // The turn can still move the head.
            let waits = matches!(halt, Halt::Blocked);
            if waits && row.one_more.waits_for_head(&worker, at) {
                held = turn.clone().map(|turn| Held {
                    turn,
                    binding,
                    words,
                });
            }
            // A failed checkout belongs to the note it took. A queued replacement
            // on the same binding does not give this report a review to repeat.
            let replaced_checkout = failed::prep_failed(&m.body)
                && crate::worker::review(&worker.role)
                && row
                    .owed_review(hub, &worker, &m.body["notes"])
                    .await?
                    .is_none();
            // It goes on by itself, so there is no turn for the controller to give.
            let goes_on = matches!(
                halt,
                Halt::Unready { again: true, .. } | Halt::ReadyRefused { again: true, .. }
            );
            // A failed mend needs branch/copy repair before any new worker turn,
            // and must always tell the controller even after a one-more turn at
            // the same head (#8868).
            let no_again = replaced_checkout || goes_on || matches!(halt, Halt::MendFailed { .. });
            match to {
                to if no_again => Decides::Control(to),
                Some(to) if held.is_some() && served => Decides::Again(to),
                to if held.is_some() => Decides::Control(to),
                to => {
                    // The controller answers the escalation that it has.
                    let first = before.as_ref().map(|b| b.id().to_owned());
                    let told = (first.unwrap_or_else(|| id(&row.task, at)), at);
                    row.stalled(told, &worker, (binding, turn), to, served)
                }
            }
        };
        // That the owner decides now is news.
        let before = before.filter(|_| held.is_none() && !matches!(decides, Decides::Owner));
        match (&before, key) {
            (Some(Before::Kept(_)), _) => return Ok(()),
            (None, Some(key)) if held.is_none() => {
                row.waits.tell(&worker.role, key, id(&row.task, at));
            }
            _ => (),
        }
        let review_note = if crate::worker::review(&worker.role) {
            let order = if matches!(halt, Halt::Blocked) {
                row.requests_of(&worker).next()
            } else {
                row.owed_review(hub, &worker, &m.body["notes"]).await?
            };
            order.map(Order::note_id)
        } else {
            None
        };
        let pin = if served && matches!(halt, Halt::Blocked) && worker.role == "pin" {
            turn_at(&doc, m).and_then(|turn| pin::Block::read(m, at, turn, binding))
        } else {
            None
        };
        if pin.is_some() && row.routing.pin.as_ref().is_some_and(|p| !at.newer(&p.at)) {
            return Ok(());
        }
        let halted = Halted::read((m, at), worker, halt, &doc);
        let mut report = Report {
            held,
            pin: pin.map(Box::new),
            review_note,
            ask: m.env.about.as_ref().and_then(|a| a.ask.clone()),
            ..Report::new(halted, decides, &tuning)
        };
        report.at_stop(row, binding);
        if let Some(Before::Gone(first, until)) = before {
            report.only_remind(first, until);
        }
        row.reports.push(report);
        Ok(())
    }

    /// Keep for the controller what this event says of the wait of this worker.
    /// False: this event has told something of the task already, and what is told
    /// has its ID. The caller saves the row.
    pub(in crate::dispatch) async fn tell_of_wait(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        at: At,
        (worker, binding): (Worker, u64),
        what: String,
    ) -> Result<bool> {
        if row.reports.iter().any(|r| r.place().is(&at)) || told(hub, &row.task, at).await? {
            return Ok(false);
        }
        let to = control(&self.reading.rules(hub).await?.rules, "controller");
        let served = !self.landing.followed(&row.task.repo);
        let told = (id(&row.task, at), at);
        let decides = row.stalled(told, &worker, (binding, None), to, served);
        let halted = Halted {
            at,
            rule: "worker-blocked",
            head: row.head_of(&worker).map(str::to_owned),
            worker: worker.clone(),
            what,
            said: Vec::new(),
            message: None,
        };
        let mut report = Report::new(halted, decides, &self.tuning.get());
        if crate::worker::review(&worker.role) {
            report.review_note = row.requests_of(&worker).next().map(Order::note_id);
        }
        report.at_stop(row, binding);
        row.reports.push(report);
        Ok(true)
    }

    pub(in crate::dispatch) async fn remind_controller(&self, hub: &dyn Hub) -> Result<()> {
        let Some((rows, _)) = self.reading.rows(hub).await? else {
            return Ok(());
        };
        let now = hub.clock().now();
        for row in rows {
            if row.work.ended || !row.reports.iter().any(|r| r.due(now)) {
                continue;
            }
            let (mut j, rev) = Journal::load(
                hub,
                &self.reading,
                &row.task,
                None,
                self.tuning.get().history_reads,
            )
            .await?;
            let mut rev = rev.context("missing task pool")?;
            self.tell_controller(hub, &mut j, &mut rev).await?;
        }
        Ok(())
    }

    /// Send what is kept. The task's end takes back what did not go out.
    pub(in crate::dispatch) async fn tell_controller(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
    ) -> Result<()> {
        let mut at = 0;
        while at < j.row.reports.len() {
            let report = &j.row.reports[at];
            let over = j.row.work.ended;
            if !over && let Some(pin) = &report.pin {
                match pin.proof(hub, &j.row).await? {
                    pin::Proof::Running => {
                        at += 1;
                        continue;
                    }
                    proof @ (pin::Proof::Pushed | pin::Proof::Superseded) => {
                        let report = j.row.reports.remove(at);
                        if matches!(proof, pin::Proof::Pushed) {
                            j.row.routing.pin = report.pin;
                        }
                        *rev = j.save(hub, Some(*rev)).await?;
                        continue;
                    }
                    pin::Proof::Missing => (),
                }
            }
            let reminder = report.remind_at.is_some();
            if reminder && !report.due(hub.clock().now()) && !over {
                at += 1;
                continue;
            }
            if (report.held.is_some() || (report.decided && !j.row.unjudged.is_empty())) && !over {
                at += 1;
                continue;
            }
            if reminder {
                if !over && report.stop_stands(hub, &j.row).await? {
                    let decision = report.decision(true);
                    if self.kept.on_record(hub, &decision).await?.is_none() {
                        self.kept.publish(hub, decision).await?;
                    }
                }
                j.row.reports.remove(at);
                *rev = j.save(hub, Some(*rev)).await?;
                continue;
            }
            if !report.decided {
                let decision = report.decision(false);
                if !over && self.kept.on_record(hub, &decision).await?.is_none() {
                    self.kept.publish(hub, decision).await?;
                }
            }
            let to = report.to.as_ref().filter(|_| !over);
            if let Some(to) = to
                && control(&self.reading.rules(hub).await?.rules, "controller").as_ref() == Some(to)
            {
                let body = json!({"text":report.text});
                match self.notes.escalation(body) {
                    Some(note) => {
                        let id = report.id();
                        let note = note.id(format!("note-{id}")).about(About {
                            step: Some(id),
                            ..report.about()
                        });
                        if self
                            .kept
                            .on_record_to(hub, &note, Some(to))
                            .await?
                            .is_none()
                        {
                            self.notes.send(hub, to, note).await?;
                        }
                    }
                    None if report.decided => {
                        at += 1;
                        continue;
                    }
                    None => {
                        j.row.reports[at].decided = true;
                        *rev = j.save(hub, Some(*rev)).await?;
                        at += 1;
                        continue;
                    }
                }
            }
            if !over && report.follows_up() {
                let report = &mut j.row.reports[at];
                report.decided = true;
                let seconds = self.tuning.get().worker_stop_reminder_seconds;
                report.reminder_seconds = Some(seconds);
                let due = hub.clock().now() + chrono::Duration::seconds(seconds as i64);
                report.remind_at = Some(due);
                let id = report.id();
                j.row.waits.reminds(&id, due, seconds);
                at += 1;
            } else {
                j.row.reports.remove(at);
            }
            *rev = j.save(hub, Some(*rev)).await?;
        }
        // Each step that saves a wait or its end comes by here. Last, since a later
        // event finds the task by the document while something is left to tell.
        self.state_wait(hub, j, rev).await
    }
}

#[cfg(test)]
mod quote_tests {
    use super::*;

    #[test]
    fn cuts_never_leave_a_bare_quote_prefix() {
        let quote = format!("> First\n> \n> {}\n", "word ".repeat(32));
        let cut = super::super::sendback::CUT;
        for end in [1, 2, 8, 9, 10, 11, 12, 13] {
            let limit = cut.len() + 1 + end;
            let shown = bound_quote(&quote, limit);
            assert!(shown.len() <= limit);
            assert!(shown.ends_with(cut));
            assert!(shown.lines().all(|line| line.starts_with("> ")), "{shown}");
        }
    }
}
