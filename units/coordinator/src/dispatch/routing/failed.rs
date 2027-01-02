//! A worker's failed turn is run again (#3645). The bridge has ended its note
//! with it and nothing else retries it, so the same request goes out once more
//! to the binding that the worker has, up to `failed_turn_tries` times in a
//! row. After the last try the controller is told (report.rs).
//!
//! A turn that ended `prep-failed` (#4419) did not run either. It goes out
//! once more, and the controller is told of the second one in a row. A reviewer's
//! for a head that is no longer under review is no failure (#8162).
//!
//! A failed turn whose stated reason has already occurred since its worker's
//! last clean turn (#5302) stops at the second one: the controller is told
//! instead of asking again. An implementor's has to be at the same head too.
//!
//! The next request to the implementor begins with what its failed turn said
//! (#6593): a refusal of its Ready comes after the turn, so nothing else tells it.
//!
//! A turn that ended `busy` (#5040) found the task's tree in use. It goes out
//! again after a wait, with the waits and the tries of work that was not run
//! (unrun.rs). After the last one the controller is told. A round end that ran
//! alone has no request: the turn of the next note takes it up.
//!
//! An implementor's request is kept in the row and sent as one that ran out of
//! allowance is (quota.rs). A reviewer's is planned again by the route.
//!
//! The turn that takes in the release pass of a Ready build sends the Ready, and
//! runs no model (#6593). If it fails, the implementor is told so with its
//! request, and the controller is told at once. The turn after that can end clean
//! and still give no Ready, so these are counted from Ready to Ready, and the
//! second is not run again.
//!
//! A turn whose work is pushed and whose Ready was then refused states so in
//! `ready_refused` (#6701). The controller is told at once of each such turn, and
//! the implementor with its request. The tries are those of any failed turn.
//!
//! A turn that a person or the controller ended is settled (#4254), as one that
//! a bind displaced is: it is told at once and never run again.
use super::report::{self, Halted, failure};
use super::*;
use crate::redact::quoted;
use hgl_ai_kit::Time;

/// The failed turns of one worker since its last clean one.
#[derive(Default, Serialize, Deserialize)]
pub(in crate::dispatch) struct Failures {
    /// The EVT place of the last end that was judged.
    pub(in crate::dispatch) at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::dispatch) at_in: Option<Origin>,
    /// How often its request went out again.
    pub(super) tries: usize,
    /// How many of the last ones in a row ended `prep-failed`.
    #[serde(default)]
    pub(super) unprepared: usize,
    /// How many ended `busy`. A turn that failed in another way does not set
    /// this back, so that the two in turn have an end.
    #[serde(default)]
    pub(super) busy: usize,
    /// How many failed turns had each reason digest since the last clean turn
    /// (#5302).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    reasons: BTreeMap<String, usize>,
    /// The implementor's failed turns that were to send a Ready. A clean turn
    /// does not set them back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unready: Option<Unready>,
    /// What the implementor's next request says first of its last failed turn that
    /// gave a reason. Masked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    said: Option<String>,
}

/// The turns that had a release pass and sent no Ready, since the last Ready.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct Unready {
    /// The place of the last one's end.
    at: At,
    times: usize,
}

impl Failures {
    /// How many turns sent no Ready, if the one that ended here is the last.
    pub(super) fn unready_at(&self, at: At) -> Option<usize> {
        self.unready.filter(|u| u.at.is(&at)).map(|u| u.times)
    }
}

/// A request that goes out again at a time, since its turn ended `busy`.
#[derive(Clone, Serialize, Deserialize)]
pub(in crate::dispatch) struct Pause {
    /// The EVT place of the turn's end.
    pub(super) at: u64,
    /// The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at_in: Option<Origin>,
    pub(super) due: Time,
    /// What `why` shows until then. Masked and cut.
    pub(super) why: String,
    worker: Worker,
    /// How many of its turns ended `busy` before this one.
    done: usize,
    /// What is told of the turn if no try is left by then.
    end: Value,
}

/// How many turns in a row that end `prep-failed` are reported.
pub(super) const UNPREPARED: usize = 2;

/// After how many turns that sent no Ready the request does not go out again.
const UNREADY: usize = 2;

/// How many failed turns of a worker with the same reason are reported.
const SAME_REASON: usize = 2;

/// Whether this turn is a wrong-branch Ready mend (`evt.bridge.turn.v3` `mend`).
pub(in crate::dispatch) fn is_mend(m: &Message) -> bool {
    m.env.v == 3 && m.body["mend"].is_string()
}

/// Whether this turn was not prepared, so that nothing of it ran. The bridge
/// states it as `ended`, with no `idle`.
pub(in crate::dispatch) fn prep_failed(b: &Value) -> bool {
    b["outcome"] == "prep-failed"
}

/// Whether this turn found the task's tree in use, so that nothing of it ran.
/// It is stated as `ended` too. A turn that ran and whose commit another git
/// held up ends `busy` as well, once its own words are out: it is not repeated.
/// The start of a turn that was not prepared names no head and no family, and
/// writes nothing.
pub(super) fn busy(b: &Value) -> bool {
    b["outcome"] == "busy"
        && b["can_write"] != true
        && b["start_head"].is_null()
        && b["family"].is_null()
}

/// Whether this turn ended with its request not acted on, and no failure.
pub(super) fn not_run(b: &Value) -> bool {
    prep_failed(b) || busy(b)
}

/// Whether a person or the controller ended this turn on purpose. The bridge
/// gives it the outcome of any failed turn, so only its ending says so.
pub(super) fn ended_on_purpose(b: &Value) -> bool {
    b["ending"]["kind"] == "controller-ended"
}

/// Whether this turn was settled on purpose or displaced by a new bind.
fn settled(b: &Value) -> bool {
    b["outcome"] == "displaced" || ended_on_purpose(b)
}

/// The Ready that was refused at the end of a turn whose work is pushed.
pub(super) struct EndRefusal<'a> {
    /// The pushed head, for which no build was asked.
    pub(super) head: &'a str,
    /// The whole reason. `error` and `ending.why` can hold less of it.
    reason: &'a str,
}

/// What this failed turn states of its refused Ready. To a v2 turn the field is
/// unknown, and events.rs has checked it for v3.
pub(super) fn end_refusal(m: &Message) -> Option<EndRefusal<'_>> {
    let refused = m.body.get("ready_refused").filter(|_| m.env.v == 3)?;
    Some(EndRefusal {
        head: refused["head"].as_str()?,
        reason: refused["reason"].as_str()?,
    })
}

/// What a failed turn says of its failure, with the whole reason of a refused
/// Ready in the place of the texts that can be cut.
pub(super) fn told_by(m: &Message) -> Vec<(String, String)> {
    let mut said = failure(&m.body);
    if let Some(refused) = end_refusal(m) {
        said.retain(|(k, _)| !matches!(k.as_str(), "error" | "why" | "reason"));
        said.insert(0, ("reason".into(), refused.reason.into()));
    }
    said
}

/// Whether another git held up this turn's commit. Roles keeps the Ready that it
/// asked for, and sends it if the same request comes again unchanged (#4258). It
/// says so in words alone. Not to know them costs one run of the model. A Ready
/// that was refused is not kept, whatever its reason says.
pub(super) fn held_up(m: &Message) -> bool {
    let b = &m.body;
    end_refusal(m).is_none()
        && [&b["error"], &b["ending"]["why"]]
            .into_iter()
            .filter_map(Value::as_str)
            .any(|why| why.contains("[roles] checkout_git is "))
}

const LEAD: &str = "[coord] A turn of yours failed. Put this right first, or the next fails too.\n";

/// What the implementor's next request says first of this failed turn, whole:
/// its contract bounds each text. `passed` is the head whose Ready it was to send.
fn lead(m: &Message, passed: Option<&str>) -> Option<String> {
    let mut said = told_by(m);
    said.retain(|(k, _)| k != "progress");
    // The bridge can give one text as the error and as the ending's reason.
    let mut seen = BTreeSet::new();
    said.retain(|(_, v)| seen.insert(v.clone()));
    if said.is_empty() && passed.is_none() {
        return None;
    }
    let mut text = LEAD.to_owned();
    for (k, v) in &said {
        text += &format!("\n{k}:\n\n{}", quoted(v, usize::MAX));
    }
    // Roles escapes the text, and a line to be copied has to have its quotes.
    if said.iter().any(|(_, v)| v.contains("\\\"")) {
        text += "\nHere `\\\"` stands for a plain `\"`.\n";
    }
    if let Some(EndRefusal { head, .. }) = end_refusal(m) {
        text += &format!(
            "\nThe Ready of {head} was refused at the end of that turn, so no Ready build of \
             that head was asked for. Once this is put right, ask for the Ready build again.\n"
        );
    } else if let Some(head) = passed {
        text += &format!(
            "\nThe release tests passed at {head}, but that turn was to send its Ready, so no \
             Ready of that head went out. If the request below is done, ask for the Ready build \
             again.\n"
        );
    }
    text += "\nThe request:\n\n";
    Some(text)
}

/// What a failed turn states as the cause of its failure, with a domain tag so
/// structured limits never collide with free-text errors. A bare crash or
/// bridge restart with no stated reason returns `None`.
pub(in crate::dispatch) fn reason(b: &Value) -> Option<(&'static str, &str)> {
    fn text(v: &Value) -> Option<&str> {
        v.as_str().map(str::trim).filter(|s| !s.is_empty())
    }
    let ending = &b["ending"];
    if ending["kind"] == "limit"
        && let Some(limit) = text(&ending["limit"])
    {
        return Some(("limit", limit));
    }
    text(&b["error"])
        .or_else(|| text(&ending["why"]))
        .or_else(|| text(&ending["reason"]))
        .map(|why| ("text", why))
}

/// Digest of a failed turn's stated reason, for comparing across turns without
/// keeping raw error text in the row. `head` is where an implementor's turn ended.
fn reason_key((domain, why): (&str, &str), head: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update(b"\0");
    hasher.update(why.as_bytes());
    if let Some(head) = head {
        hasher.update(b"\0");
        hasher.update(head.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

impl Row {
    /// The digest that this failed turn is counted under, if it is.
    fn reason_of(worker: &Worker, m: &Message) -> Option<String> {
        let b = &m.body;
        let alone = b["notes"].as_array().is_none_or(Vec::is_empty);
        if busy(b) || settled(b) || alone {
            return None;
        }
        if crate::worker::review(&worker.role) {
            return Some(reason_key(reason(b)?, None));
        }
        // One that was not prepared has a count of its own. Without a stated head
        // nothing says that two were at the same one.
        if worker.role != "impl" || prep_failed(b) {
            return None;
        }
        // A turn that could not write states no `end_head`.
        if let Some(EndRefusal { head, reason }) = end_refusal(m) {
            return Some(reason_key(("text", reason), Some(head)));
        }
        Some(reason_key(reason(b)?, Some(b["end_head"].as_str()?)))
    }

    /// Whether this reviewer's turn could not be prepared for heads that are all
    /// no longer under review. The change is reviewed at its new head, so this is
    /// no failure. A note that cannot be read proves nothing.
    pub(in crate::dispatch) async fn superseded_checkout(
        &self,
        hub: &dyn Hub,
        b: &Value,
        worker: &Worker,
    ) -> Result<bool> {
        if !prep_failed(b)
            || !crate::worker::review(&worker.role)
            || worker.task != self.task
            || self.work.ended
            || self.routing.landed.is_some()
            || self.review.awaits_record()
        {
            return Ok(false);
        }
        let pushed = self.review.visit().map(|v| v.head);
        let ready = self.review.newest_ready().map(|(_, head)| head);
        let now = [pushed.as_deref(), ready];
        let mut named = false;
        for taken in b["notes"].as_array().into_iter().flatten() {
            let Some(id) = taken["id"].as_str() else {
                return Ok(false);
            };
            let Some(note) = hub.fetch(id).await? else {
                return Ok(false);
            };
            let Some(head) = note.env.about.as_ref().and_then(|a| a.head.as_deref()) else {
                continue;
            };
            if now.into_iter().flatten().all(|now| now == head) {
                return Ok(false);
            }
            named = true;
        }
        Ok(named)
    }

    /// Take this turn's end as judged and count nothing, so that a later delivery
    /// of it is no failure either, also where its head is under review again.
    pub(super) fn pass_over(&mut self, worker: &Worker, at: At) {
        let last = self.failures.entry(worker.role.clone()).or_default();
        if at.newer(&At::of(last.at, last.at_in)) {
            (last.at, last.at_in) = (at.seq, at.origin);
        }
    }

    /// How many failed turns of this worker had the same stated reason as `m`
    /// since its last clean turn, when that reached `SAME_REASON`.
    pub(super) fn repeated(&self, worker: &Worker, m: &Message) -> Option<usize> {
        let key = Self::reason_of(worker, m)?;
        let last = self.failures.get(&worker.role)?;
        let times = last.reasons.get(&key).copied()?;
        (times >= SAME_REASON).then_some(times)
    }

    /// What the implementor's next request says first, if its last turn failed.
    pub(in crate::dispatch) fn failed_lead(&self) -> Option<String> {
        self.failures.get("impl")?.said.clone()
    }

    /// The pauses that still hold a request.
    pub(super) fn pauses(&self, now: Time) -> Vec<Pause> {
        let author = self.spent.as_ref().and_then(|s| s.pause.as_ref());
        let review = self.routing.quota.as_ref().and_then(|q| q.pause.as_ref());
        let both = author.into_iter().chain(review);
        both.filter(|p| p.due > now).cloned().collect()
    }

    /// A clean turn sets its worker's count back. A round end alone names no
    /// note: it can follow each failure, and proves nothing of the request.
    pub(super) fn ended_clean(&mut self, m: &Message, at: At) -> Result<()> {
        let b = &m.body;
        if b["phase"] != "ended"
            || b["outcome"] != "clean"
            || b["seat"]["kind"] != "worker"
            || b["notes"].as_array().is_none_or(Vec::is_empty)
        {
            return Ok(());
        }
        let worker: Worker = serde_json::from_value(b["seat"].clone())?;
        if worker.task == self.task {
            if worker.role == "impl" {
                self.commit_passed(at);
            }
            let last = self.failures.entry(worker.role).or_default();
            if at.newer(&At::of(last.at, last.at_in)) {
                *last = Failures {
                    at: at.seq,
                    at_in: at.origin,
                    unready: last.unready,
                    ..Failures::default()
                };
            }
        }
        Ok(())
    }
}

impl Handling<'_> {
    /// Keep the request of this failed turn, to send it again. False if the
    /// controller has to know of the turn instead. The caller saves the row.
    pub(super) async fn turn_again(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        m: &Message,
        worker: &Worker,
        place: At,
    ) -> Result<bool> {
        let at = place.seq;
        let last = row.failures.get(&worker.role);
        if last.is_some_and(|last| !place.newer(&At::of(last.at, last.at_in))) {
            // Judged before, or the worker has ended a later turn.
            return Ok(true);
        }
        let no_ready = self.without_ready(hub, row, m, worker).await?;
        let sent = row.review.newest_ready().map(|(at, _)| at);
        let key = Row::reason_of(worker, m);
        let last = row.failures.entry(worker.role.clone()).or_default();
        last.at = at;
        last.at_in = place.origin;
        let mut unready = 0;
        if no_ready.is_some() {
            let before = last.unready.unwrap_or_default();
            let since = sent.is_none_or(|sent| !sent.newer(&before.at));
            unready = if since { before.times + 1 } else { 1 };
            last.unready = Some(Unready {
                at: place,
                times: unready,
            });
        }
        let busy = busy(&m.body);
        let alone = m.body["notes"].as_array().is_none_or(Vec::is_empty);
        last.busy += usize::from(busy && !alone);
        let busy_ones = last.busy;
        let tries = if busy { busy_ones } else { last.tries + 1 };
        last.unprepared = if prep_failed(&m.body) {
            last.unprepared + 1
        } else {
            0
        };
        let unprepared = last.unprepared;
        let author = worker.role == "impl";
        let review = crate::worker::review(&worker.role);
        let settled = settled(&m.body);
        let same = key.is_some_and(|key| {
            let count = last.reasons.entry(key).or_default();
            *count += 1;
            *count >= SAME_REASON
        });
        // Nothing of a turn that did not run is the implementor's to put right.
        if author
            && !settled
            && !not_run(&m.body)
            && !held_up(m)
            && let Some(said) = lead(m, no_ready.as_deref())
        {
            last.said = Some(said);
        }
        if author && row.commit_refused(&m.body["id"]) {
            if !settled {
                // The refusal goes back, or the task is parked for it.
                return Ok(true);
            }
            row.drop_commit();
        }
        if author {
            // A cut one before it still owes its decision.
            self.finish_repeat(hub, row).await?;
        }
        if busy && alone {
            return self.goes_on(hub, row, worker).await;
        }
        let tuning = self.tuning.get();
        let pause = if busy {
            let limits = Limits::new(&self.reading.rules(hub).await?.rules, &tuning);
            let done = busy_ones - 1;
            let Some(due) = limits.due(hub.clock().now(), done) else {
                return Ok(false);
            };
            let what = format!(
                "turn {} of {} ended busy ({})",
                m.body["id"].as_str().unwrap_or_default(),
                worker.seat().written(),
                m.body["error"].as_str().unwrap_or("no reason given")
            );
            let what = single_line(&what, tuning.lander_text_bytes);
            let why = limits.waits(&what, due, done);
            let mut end = json!({});
            for field in ["id", "outcome", "error", "notes", "binding"] {
                end[field] = m.body[field].clone();
            }
            Some(Pause {
                at,
                at_in: place.origin,
                due,
                why,
                worker: worker.clone(),
                done,
                end,
            })
        } else {
            None
        };
        let spent = !busy && tries > tuning.failed_turn_tries;
        if settled || spent || unprepared >= UNPREPARED || same || unready >= UNREADY {
            return Ok(false);
        }
        // A row that was made anew does not know that the controller was told.
        if report::told(hub, &row.task, place).await? {
            return Ok(false);
        }
        let again = if author {
            self.keep_request(hub, row, m, place, Some(tries)).await?
        } else if review {
            self.keep_review(hub, row, m, worker).await?
        } else {
            false
        };
        if again && let Some(pause) = pause {
            if !author {
                if let Some(unread) = &mut row.routing.quota {
                    unread.pause = Some(pause);
                }
            } else if let Some(spent) = row.spent.as_mut().filter(|s| s.request.place().is(&place))
            {
                spent.request.busy = true;
                spent.pause = Some(pause);
            }
        } else if again && let Some(last) = row.failures.get_mut(&worker.role) {
            last.tries = tries;
        }
        Ok(again)
    }

    /// The head whose release pass this failed turn of the implementor had, if no
    /// Ready of it is in hand. A turn whose Ready was refused is none of these: its
    /// worker can put that right, so it has the tries of any failed turn.
    pub(super) async fn without_ready(
        &self,
        hub: &dyn Hub,
        row: &Row,
        m: &Message,
        worker: &Worker,
    ) -> Result<Option<String>> {
        let b = &m.body;
        if worker.role != "impl" || not_run(b) || settled(b) || end_refusal(m).is_some() {
            return Ok(None);
        }
        let head = quota::ready_pass(hub, b, worker).await?;
        Ok(head.filter(|head| !row.in_hand(Some(head))))
    }

    /// Whether the figures in force still allow the try of this pause. They can
    /// have dropped since the wait began.
    pub(super) async fn has_try(&self, hub: &dyn Hub, pause: &Pause) -> Result<bool> {
        let limits = Limits::new(&self.reading.rules(hub).await?.rules, &self.tuning.get());
        Ok(pause.done < limits.tries)
    }

    /// Keep the controller's report of a turn whose next try was taken back, if
    /// its request still stands. The caller saves the row.
    pub(super) async fn give_up(&self, hub: &dyn Hub, row: &mut Row, pause: &Pause) -> Result<()> {
        let (b, worker) = (&pause.end, &pause.worker);
        let Some(next) = row.next_step(hub, worker, b).await? else {
            return Ok(());
        };
        let at = At::of(pause.at, pause.at_in);
        if report::told(hub, &row.task, at).await? {
            return Ok(());
        }
        let turn = b["id"].as_str().unwrap_or_default();
        let what = format!(
            "turn {turn} of {} ended busy, and no try is left: it is not run again. \
             Repair the cause first, then {next}",
            worker.seat().written()
        );
        let to = control(&self.reading.rules(hub).await?.rules, "controller");
        let binding = b["binding"].as_u64().unwrap_or_default();
        let of = (binding, Some(turn.to_owned()));
        // Nothing is given up while the repository is not served.
        let told = (report::id(&row.task, at), at);
        let decides = row.stalled(told, worker, of, to, true);
        let halted = Halted {
            at,
            rule: "turn-failed",
            worker: worker.clone(),
            head: None,
            what,
            said: failure(b),
            message: crate::redact::turn_summary(b),
        };
        let mut report = Report::new(halted, decides, &self.tuning.get());
        report.at_stop(row, binding);
        report.review_note = row
            .owed_review(hub, worker, &b["notes"])
            .await?
            .map(Order::note_id);
        row.reports.push(report);
        Ok(())
    }

    /// Let the route plan a reviewer's request again once its pause is over, or
    /// give it up. An implementor's is judged where it is sent (quota.rs).
    pub(super) async fn end_review_pause(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        now: Time,
    ) -> Result<()> {
        let unread = j.row.routing.quota.as_mut();
        let Some(pause) = unread.and_then(|q| q.pause.take_if(|p| p.due <= now)) else {
            return Ok(());
        };
        if !self.has_try(hub, &pause).await? {
            self.give_up(hub, &mut j.row, &pause).await?;
            j.row.routing.quota = None;
            *rev = j.save(hub, Some(*rev)).await?;
        }
        Ok(())
    }

    /// Whether a later turn of this worker is still to come, or runs.
    async fn goes_on(&self, hub: &dyn Hub, row: &Row, worker: &Worker) -> Result<bool> {
        if worker.role != "impl" {
            return Ok(false);
        }
        if row.spent.is_some() {
            return Ok(true);
        }
        let Some(doc) = closing::worker_doc(hub, worker).await? else {
            return Ok(false);
        };
        Ok(doc["turn"]["id"].is_string() || row.open_note(hub, &doc).await?.is_some())
    }
}
