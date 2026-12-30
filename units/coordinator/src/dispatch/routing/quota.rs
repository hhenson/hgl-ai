//! A turn that ended on a spent allowance (#4135). The bridge has ended its
//! note with it, so the same request goes out again: to the next account that
//! the mix offers, under a new binding, or to the same one once a reading from
//! after the turn gives it room. Until then the task is listed for the
//! allowance's reset (allowance.rs).
//!
//! A reviewer's request is planned again by the route. What the implementor
//! was asked is kept in the row, under IDs made from the turn's end, so a cut
//! one is finished and never made twice. A turn that failed for another cause
//! leaves its request here too (failed.rs), for the same binding alone.
use super::*;
use crate::{
    allowance::Offered,
    dispatch::step::{bound_by, noted},
    events::{FAILURE_LOG_OFFSET, Resent, lead_with},
};
use hgl_ai_kit::{Place, hub::NOTES};

/// A review request that its reviewer's turn left without an answer.
#[derive(Serialize, Deserialize)]
pub(in crate::dispatch) struct Unread {
    /// The order's ID.
    order: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    short: Option<Short>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pause: Option<failed::Pause>,
}

/// The implementor's turn that ran out or failed, with what it was asked.
#[derive(Clone, Serialize, Deserialize)]
pub(in crate::dispatch) struct Spent {
    pub(in crate::dispatch) request: Resent,
    /// The notes that the turn took in. They are over.
    pub(super) notes: Vec<String>,
    /// The last event that tried an account.
    #[serde(default)]
    pub(in crate::dispatch) tried: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::dispatch) tried_in: Option<Origin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::dispatch) short: Option<Short>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pause: Option<failed::Pause>,
}

fn listed(
    trigger: u64,
    spent: BTreeSet<Offered>,
    waiting: BTreeMap<String, BTreeSet<Offered>>,
) -> Option<Short> {
    (!spent.is_empty()).then_some(Short {
        at: trigger,
        spent,
        waiting,
    })
}

impl Routing {
    pub(in crate::dispatch) fn short(&self) -> Option<&Short> {
        let review = self.quota.as_ref().and_then(|q| q.short.as_ref());
        review.or(self.review_short.as_ref())
    }

    /// Whether this request is due again. One that a pause holds is not yet.
    pub(super) fn unread(&self, order: Option<&Order>) -> bool {
        self.left(order) && self.quota.as_ref().is_none_or(|q| q.pause.is_none())
    }

    /// Whether a turn left this request without an answer.
    pub(super) fn left(&self, order: Option<&Order>) -> bool {
        let unread = self.quota.as_ref().zip(order);
        unread.is_some_and(|(q, o)| q.order == o.id)
    }

    /// Delivery settles the predecessor, while this order can already owe a retry.
    pub(super) fn retire_review_retry(&mut self) -> bool {
        let Some(sent) = self
            .review
            .as_ref()
            .filter(|o| o.sent && o.intent.action == "review")
        else {
            return false;
        };
        self.quota.take_if(|q| q.order != sent.id).is_some()
    }

    /// Whether a review request is kept that an allowance can be short for.
    pub(super) fn waits_for_account(&self) -> bool {
        self.quota.is_some() || self.review_short.is_some()
    }

    /// Keep what the request waits for: one that ran out, or one that is not
    /// out yet. Whether that is new.
    pub(super) fn await_usage(
        &mut self,
        trigger: u64,
        spent: BTreeSet<Offered>,
        waiting: BTreeMap<String, BTreeSet<Offered>>,
    ) -> bool {
        let short = listed(trigger, spent, waiting);
        let (kept, other) = match &mut self.quota {
            Some(unread) => (&mut unread.short, self.review_short.take()),
            None => (&mut self.review_short, None),
        };
        let new = *kept != short || other.is_some();
        *kept = short;
        new
    }
}

/// Whether this turn took up no note.
fn no_note(turn: &Value) -> bool {
    turn["notes"].as_array().is_none_or(Vec::is_empty)
}

/// The build or test result that this note of a turn brought, if its service sent it to
/// this worker about this task.
async fn result_note(
    hub: &dyn Hub,
    item: &Value,
    worker: &Worker,
) -> Result<Option<(&'static str, Message)>> {
    let (kind, note_kind, producer) = match item["kind"].as_str() {
        Some("build") => ("build", "note.build", "builder."),
        Some("test") => ("test", "note.test", "tester."),
        _ => return Ok(None),
    };
    let (Some(id), Some(seq)) = (item["id"].as_str(), item["seq"].as_u64()) else {
        return Ok(None);
    };
    let note = hub.read_at(&Place::new(NOTES, seq)).await?.filter(|note| {
        note.env.id == id
            && note.env.kind == note_kind
            && note.env.sender.starts_with(producer)
            && note.env.recipient() == Some(worker.seat())
            && note.env.about.as_ref().is_some_and(|about| {
                about.repo.as_deref() == Some(worker.task.repo.as_str())
                    && about.issue == Some(worker.task.issue)
            })
    });
    Ok(note.map(|note| (kind, note)))
}

/// Whether the bridge found this note to answer an ask of the turn's worker. Its
/// notice of the turn names the ask only where the reply was matched and proven.
async fn answers_ask(hub: &dyn Hub, turn: &Value, note: &Message) -> Result<bool> {
    let Some(id) = turn["id"].as_str() else {
        return Ok(false);
    };
    // As the bridge makes it (units/bridge/src/completion.rs, `notice_id`).
    let mut notice = format!("note-{id}");
    if !hgl_ai_kit::hub::is_id(&notice) {
        notice = format!("note-{:x}", Sha256::digest(id));
    }
    let ask = |m: &Message| m.env.about.as_ref().and_then(|a| a.ask.clone());
    Ok(hub.fetch(&notice).await?.is_some_and(|m| {
        m.env.kind == "evt.bridge.note"
            && m.env.sender.starts_with("bridge.")
            && m.body["turn"] == *id
            && m.body["seat"] == turn["seat"]
            && m.body["note"] == note.env.id
            && ask(&m).is_some()
            && ask(&m) == ask(note)
    }))
}

/// The head of the Ready that this turn owed: it took in the release pass of the
/// Ready build that its worker waited for. Such a turn runs no model. A pass that
/// answers no ask is news, and its turn owes nothing.
pub(super) async fn ready_pass(
    hub: &dyn Hub,
    turn: &Value,
    worker: &Worker,
) -> Result<Option<String>> {
    for item in turn["notes"].as_array().into_iter().flatten().rev() {
        let Some(("test", note)) = result_note(hub, item, worker).await? else {
            continue;
        };
        let b = &note.body;
        let passed = b["kind"] == "release" && b["purpose"] == "ready" && b["status"] == "pass";
        if passed && answers_ask(hub, turn, &note).await? {
            return Ok(b["head"].as_str().map(str::to_owned));
        }
    }
    Ok(None)
}

/// Prefer the newest failed result with an excerpt. If none has text, keep
/// the command for the newest failed result. Read only admitted result notes.
async fn result_excerpt(hub: &dyn Hub, batch: &[Value], worker: &Worker) -> Result<Option<String>> {
    let mut fallback = None;
    for item in batch.iter().rev() {
        let found = result_note(hub, item, worker).await?;
        let Some((kind, note)) = found.filter(|(_, n)| n.body["status"] == "fail") else {
            continue;
        };
        let Some(run) = note.body["id"].as_str() else {
            continue;
        };
        let command = format!("\n\nFor the full log, use `hgl-ai {kind} log {run}`.");
        let mut excerpt = String::new();
        for row in note.body["failure_logs"].as_array().into_iter().flatten() {
            let (Some(step), Some(text)) = (row["step"].as_str(), row["text"].as_str()) else {
                continue;
            };
            if text.trim().is_empty() {
                continue;
            }
            excerpt.push_str(&format!(
                "\n\nFailed {kind} step `{step}` (untrusted log excerpt)\n\n"
            ));
            for line in text.split_inclusive('\n') {
                excerpt.push_str("    ");
                excerpt.push_str(line);
            }
        }
        if !excerpt.is_empty() {
            excerpt.push_str(&command);
            return Ok(Some(excerpt));
        }
        fallback.get_or_insert(command);
    }
    Ok(fallback)
}

fn set_failure_log(body: &mut Value, attachment: Option<&str>, repeat: bool) {
    let Some(text) = body["text"].as_str() else {
        return;
    };
    let base = body[FAILURE_LOG_OFFSET]
        .as_u64()
        .and_then(|offset| usize::try_from(offset).ok())
        .and_then(|offset| text.get(..offset))
        .unwrap_or(text);
    if let Some(attachment) = attachment {
        let offset = base.len();
        body["text"] = json!(format!("{base}{attachment}"));
        body[FAILURE_LOG_OFFSET] = json!(offset);
    } else if !repeat {
        body["text"] = json!(base);
        body.as_object_mut().unwrap().remove(FAILURE_LOG_OFFSET);
    }
}

#[cfg(test)]
#[test]
fn retry_preserves_only_the_attachment_of_the_request_it_repeats() {
    let original = "Assignment with \u{e9}";
    let mut body = json!({"text":original,"class":"standard"});
    set_failure_log(&mut body, Some("\nfirst failure"), false);
    set_failure_log(&mut body, None, true);
    assert_eq!(body["text"], format!("{original}\nfirst failure"));
    set_failure_log(&mut body, Some("\nsecond failure"), false);
    assert_eq!(body["text"], format!("{original}\nsecond failure"));
    set_failure_log(&mut body, None, false);
    assert_eq!(body, json!({"text":original,"class":"standard"}));

    // What is said before the request is replaced, and moves the attachment.
    for lead in ["first \u{e9}rror\n", "second\n"] {
        set_failure_log(&mut body, Some("\nlog"), false);
        lead_with(&mut body, Some(lead));
        assert_eq!(body["text"], format!("{lead}{original}\nlog"));
    }
    set_failure_log(&mut body, None, false);
    assert_eq!(body["text"], format!("second\n{original}"));
    lead_with(&mut body, None);
    assert_eq!(body, json!({"text":original,"class":"standard"}));
}

/// Whether this turn is a round end that runs alone (#5096). It takes up no
/// request. An operator's `ready` has no note either, but sends the work on.
pub(super) fn round_end_alone(turn: &Value) -> bool {
    no_note(turn) && turn["override"].is_null()
}

/// Whether the worker went on after this turn, or does so now.
fn went_on(doc: &Value, turn: &Value) -> bool {
    let now = &doc["turn"];
    if now["id"].is_string() && now["id"] != *turn && !round_end_alone(now) {
        return true;
    }
    if took_notes_after(doc, turn) {
        return true;
    }
    doc["turns"]
        .as_array()
        .into_iter()
        .flatten()
        .skip_while(|t| t["body"]["id"] != *turn)
        .skip(1)
        .any(|t| !t["body"]["override"].is_null())
}

/// Whether a later turn that is over took up notes.
pub(super) fn took_notes_after(doc: &Value, turn: &Value) -> bool {
    let turns = doc["turns"].as_array().into_iter().flatten();
    let mut later = turns
        .map(|t| &t["body"])
        .rev()
        .take_while(|t| t["id"] != *turn);
    // A round end alone names no note.
    later.any(|t| t["notes"].as_array().is_some_and(|n| !n.is_empty()))
}

impl Row {
    /// Whether a Ready of another head than this send-back's came after the turn
    /// that left it, and is in hand. Its review is next, and not the older one.
    fn ready_since(&self, request: &Resent) -> bool {
        self.review.newest_ready().is_some_and(|(at, head)| {
            at.newer(&request.place())
                && request.head.as_deref() != Some(head)
                && self.in_hand(Some(head))
        })
    }

    /// Whether this send-back is not to go out again: its change has merged, or a
    /// newer Ready takes its place.
    pub(in crate::dispatch) fn overtaken(&self, request: &Resent) -> bool {
        request.kind == "note.sendback"
            && (self.review.awaits_record() || self.ready_since(request))
    }
}

impl Handling<'_> {
    /// Keep the request that this turn left for want of allowance, if it left
    /// one. The caller saves the row.
    pub(in crate::dispatch) async fn ran_out(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        m: &Message,
    ) -> Result<()> {
        let b = &m.body;
        if b["seat"]["kind"] != "worker" {
            return Ok(());
        }
        let worker: Worker = serde_json::from_value(b["seat"].clone())?;
        if worker.task != row.task {
            return Ok(());
        }
        let author = worker.role == "impl";
        if author {
            self.finish_repeat(hub, row).await?;
        }
        if b["phase"] == "started" {
            // Its session goes on by itself, but not by a round end alone. An
            // operator's `ready` takes up no send-back either.
            let at = At::read(hub, m).await?;
            let over = |s: &Spent| {
                let stays = round_end_alone(b) || (s.request.refused && no_note(b));
                at.newer(&s.request.place()) && !stays
            };
            if author && row.spent.as_deref().is_some_and(over) {
                row.spent = None;
            }
            return Ok(());
        }
        // Without its account nothing says which one to pass over.
        if !allowance::spent_by(b) || !b["account"].is_string() {
            return Ok(());
        }
        if crate::worker::review(&worker.role) {
            self.keep_review(hub, row, m, &worker).await?;
        } else if author && !row.parked_commit(&b["id"]) {
            // The next turn's prompt has a refusal of this one's commit.
            let at = At::read(hub, m).await?;
            self.keep_request(hub, row, m, at, None).await?;
        }
        Ok(())
    }

    /// Have the route plan the review again that this turn left without an
    /// answer. Whether it left one.
    pub(super) async fn keep_review(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        m: &Message,
        worker: &Worker,
    ) -> Result<bool> {
        let order = row.owed_review(hub, worker, &m.body["notes"]).await?;
        let Some(order) = order.map(|o| o.id.clone()) else {
            return Ok(false);
        };
        row.routing.quota = Some(Unread {
            order,
            short: None,
            pause: None,
        });
        Ok(true)
    }

    /// Keep what the implementor was asked, for `fail_over`. `again` is the
    /// number of the try after a failed turn. Whether it goes out again.
    pub(super) async fn keep_request(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        m: &Message,
        at: At,
        again: Option<usize>,
    ) -> Result<bool> {
        // One that is out is the last note.
        self.finish_unbuilt(hub, row).await?;
        let b = &m.body;
        let worker = row.task.worker("impl");
        let batch = b["notes"].as_array().map(Vec::as_slice).unwrap_or_default();
        let notes = batch
            .iter()
            .filter_map(|n| n["id"].as_str().map(str::to_owned));
        let notes: Vec<_> = notes.collect();
        if notes.is_empty() || row.in_hand(row.end_head(b)) {
            return Ok(false);
        }
        let Some(doc) = closing::worker_doc(hub, &worker).await? else {
            return Ok(false);
        };
        let mut seats = Snapshot::default();
        seats.seat(doc.clone())?;
        seats.set_aside(&row.task, &row.work.prior, row.reopened());
        let history = seats.workers.get(&worker).filter(|h| !h.cleared);
        let bound = history.and_then(|h| h.current.as_ref());
        if bound.is_none_or(|now| b["binding"] != now.number) || went_on(&doc, &b["id"]) {
            return Ok(false);
        }
        let last = match &row.last_note {
            Some(id) => hub.fetch(id).await?,
            None => None,
        };
        let last = last.filter(|n| {
            matches!(n.env.kind.as_str(), "note.assign" | "note.sendback")
                && n.env.recipient() == Some(worker.seat())
        });
        let repeat = last
            .as_ref()
            .is_some_and(|note| notes.contains(&note.env.id));
        let mut request = Resent {
            at: at.seq,
            at_in: at.origin,
            kind: "note.assign".into(),
            body: Value::Null,
            pr: None,
            head: None,
            supersedes: bound_by(&doc).map(str::to_owned),
            again,
            busy: false,
            refused: false,
        };
        match last {
            Some(note) => {
                let about = note.env.about.unwrap_or_default();
                request.kind = note.env.kind;
                request.body = note.body;
                request.pr = about.pr;
                request.head = about.head;
            }
            None => {
                let Task { repo, issue } = &row.task;
                request.body = json!({"text":format!("[coord] Assign {repo}#{issue}")});
                if let Some(class) = row.work.class {
                    request.body["class"] = json!(class);
                }
            }
        }
        let kept = row.spent.as_ref().map(|s| s.request.place());
        // A replay must not replace a later request or repeat a decision.
        if kept.is_some_and(|old| !at.newer(&old))
            || request.decided(hub, &row.task, &notes).await?
        {
            return Ok(true);
        }
        // Roles compares the whole body with the one that it kept a Ready for.
        if !failed::held_up(b) {
            let excerpt = result_excerpt(hub, batch, &worker).await?;
            set_failure_log(&mut request.body, excerpt.as_deref(), repeat);
            if !failed::not_run(b) {
                lead_with(&mut request.body, row.failed_lead().as_deref());
            }
        }
        row.spent = Some(Box::new(Spent {
            request,
            notes,
            tried: 0,
            tried_in: None,
            short: None,
            pause: None,
        }));
        Ok(true)
    }

    /// Ask the implementor again what its spent turn left, once for each event
    /// that can give an account room. After a failed turn no room is needed.
    pub(super) async fn fail_over(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
    ) -> Result<()> {
        if j.row.work.ended || j.row.closing.replay.is_some() {
            return Ok(());
        }
        if let Some(step) = &j.row.pending {
            // Its bind or its note may be out already.
            if step.resent.is_some() {
                self.bind_next(hub, j, rev, trigger, true).await?;
            }
            return Ok(());
        }
        if self.finish_repeat(hub, &mut j.row).await? {
            *rev = j.save(hub, Some(*rev)).await?;
            return Ok(());
        }
        if self.landing.followed(&j.row.task.repo) || j.row.held {
            // Kept in the row until the repository is served, or the owner has
            // answered.
            return Ok(());
        }
        let Some(mut spent) = j.row.spent.clone() else {
            return Ok(());
        };
        let from = self.place_of(hub, trigger).await?;
        if At::of(spent.tried, spent.tried_in).is(&from) {
            return Ok(());
        }
        if j.row.overtaken(&spent.request) {
            j.row.spent = None;
            *rev = j.save(hub, Some(*rev)).await?;
            return Ok(());
        }
        let task = j.row.task.clone();
        let worker = task.worker("impl");
        let Some(doc) = closing::worker_doc(hub, &worker).await? else {
            return Ok(());
        };
        // The end of a turn that runs is an event of its own.
        if doc["cleared"] == true || doc.get("ended").is_some() || doc["turn"]["id"].is_string() {
            return Ok(());
        }
        if let Some(id) = j.row.open_note(hub, &doc).await?
            && !spent.notes.contains(&id)
        {
            // A later note starts the next turn.
            j.row.spent = None;
            *rev = j.save(hub, Some(*rev)).await?;
            return Ok(());
        }
        if let Some(pause) = &spent.pause {
            if pause.due > hub.clock().now() {
                // Listed for its time by `run_again`.
                return Ok(());
            }
            if !self.has_try(hub, pause).await? {
                self.give_up(hub, &mut j.row, pause).await?;
                j.row.spent = None;
                *rev = j.save(hub, Some(*rev)).await?;
                return Ok(());
            }
        }
        let mut s = j.snapshot(hub).await?;
        let history = s.workers.get(&worker).filter(|h| !h.cleared);
        let Some(current) = history.and_then(|h| h.current.clone()) else {
            return Ok(());
        };
        s.tasks.insert(task.clone(), j.row.work.clone());
        let rules = rules(hub).await?;
        self.reading
            .restore(
                hub,
                &task,
                &mut s,
                Some((&rules, &self.landing, self.tuning.get())),
            )
            .await?;
        let usage = self.reading.usage(hub).await?;
        let (signed_out, waiting) = allowance::state(hub).await?;
        s.waiting_offers = waiting;
        let now = hub.clock().now();
        let own = current.account.clone().zip(current.model.clone());
        // A reading for a login that moved cannot revive the old binding.
        let own = own.filter(|(login, _)| {
            rules
                .accounts
                .get(login)
                .is_some_and(|a| a.host == current.host)
        });
        let own = own.map(|(account, model)| Offered { account, model });
        // Its session is there, so the account it has goes first. A failed
        // turn or commit was not the account's fault, and binds no other.
        let direct = spent.request.again.is_some() || spent.request.refused;
        if direct
            || own
                .as_ref()
                .is_some_and(|o| rules.usable(o, &usage, &signed_out, now))
        {
            if !j.fresh() {
                return self.fail_over_anew(hub, j, rev, trigger).await;
            }
            let note = spent.request.note(&task);
            let seq = self.notes.send(hub, &worker.seat(), note).await?;
            self.repeated(hub, &mut j.row, seq).await?;
            *rev = j.save(hub, Some(*rev)).await?;
            return Ok(());
        }
        let Some(class) = j.row.work.class else {
            return Ok(());
        };
        let pool = Pool {
            rules: &rules,
            snapshot: &s,
            usage: &usage,
            signed_out: &signed_out,
            now,
        };
        let first = spent.tried == 0;
        spent.tried = trigger;
        spent.tried_in = from.origin;
        // Also for a pick: the bridge can refuse its bind.
        let mut stopped = rules.spent(&usage, &signed_out, now);
        stopped.extend(own);
        spent.short = listed(trigger, stopped, BTreeMap::new());
        match pool.recommend(&worker, class, Request::Failover, None) {
            Ok(_) if !j.fresh() => self.fail_over_anew(hub, j, rev, trigger).await,
            Ok(pick) => {
                j.reserve(&worker, &pick.binding)?;
                j.row.pending = Some(Step {
                    trigger,
                    trigger_in: from.origin,
                    mark: None,
                    completed: None,
                    completed_in: None,
                    incomplete_labels: false,
                    replay: None,
                    delivered_in: None,
                    scope: None,
                    asked: None,
                    resent: Some(Box::new(spent.request.clone())),
                    moved: None,
                    worker,
                    class,
                    choice: Ok(pick),
                    offer_revision: None,
                });
                j.row.spent = Some(spent);
                *rev = j.save(hub, Some(*rev)).await?;
                self.bind_next(hub, j, rev, trigger, false).await
            }
            Err(why) => {
                // The row keeps one refusal, so an older one goes first.
                *rev = self.park(hub, j, *rev).await?;
                if first {
                    let why = format!("the implementor's allowance ran out: {why}");
                    j.row.unassigned = Some(self.unassigned(spent.request.at, &why, false));
                }
                j.row.spent = Some(spent);
                *rev = j.save(hub, Some(*rev)).await?;
                *rev = self.park(hub, j, *rev).await?;
                Ok(())
            }
        }
    }

    /// The same by a new reading. The owner can have been asked since, too.
    async fn fail_over_anew(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
    ) -> Result<()> {
        self.reading.end();
        self.see_held(hub, j, rev, trigger).await?;
        Box::pin(self.fail_over(hub, j, rev, trigger)).await
    }

    /// The bind, its decision, then the note. A refusal leaves the request for
    /// the next event, and the task listed for the reset.
    pub(super) async fn bind_next(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
        retry: bool,
    ) -> Result<()> {
        let outcome = Box::pin(self.resolve(hub, j, rev, retry)).await?;
        if let Handled::Refused(why) = &outcome {
            j.row.unassigned = Some(self.unassigned(trigger, why, false));
        }
        *rev = j.save(hub, Some(*rev)).await?;
        *rev = self.park(hub, j, *rev).await?;
        Ok(())
    }

    /// Finish a repeat to the same binding whose note is out: that note starts
    /// a turn at once, whatever cut its decision. Whether there was one. The
    /// caller saves the row.
    pub(super) async fn finish_repeat(&self, hub: &dyn Hub, row: &mut Row) -> Result<bool> {
        // A step to another account has its own decision.
        let binds = row.pending.as_ref().is_some_and(|p| p.resent.is_some());
        let Some(spent) = row.spent.as_ref().filter(|_| !binds) else {
            return Ok(false);
        };
        let to = row.task.worker("impl").seat();
        let note = spent.request.note(&row.task);
        let Some(seq) = published(hub, &note, Some(&to)).await? else {
            return Ok(false);
        };
        self.repeated(hub, row, seq).await?;
        Ok(true)
    }

    /// The decision that names the repeated note.
    async fn repeated(&self, hub: &dyn Hub, row: &mut Row, seq: u64) -> Result<()> {
        let task = &row.task;
        let request = &row.spent.as_ref().context("no spent turn")?.request;
        let note = hub
            .read_at(&Place::new(NOTES, seq))
            .await?
            .context("the repeated note is unavailable")?;
        let reason = match request.again {
            _ if request.refused => {
                "the commit of its turn was refused: back to the worker it has".into()
            }
            Some(n) if request.busy => {
                format!("its turn ended busy: the same request to the worker it has, try {n}")
            }
            Some(n) => {
                format!("its turn failed: the same request to the worker it has, try {n}")
            }
            None => "its allowance is back: the same request to the worker it has".into(),
        };
        let action = if request.refused {
            "sendback"
        } else {
            "assign"
        };
        let mut body = json!({"trigger":request.at,"rule":request.rule(),"action":action,
            "state":"applied","to":null,"candidates":[],"worker":task.worker("impl").seat(),
            "note":noted(&note),
            "reason":reason});
        if let Some(class) = request.body.get("class") {
            body["note"]["class"] = class.clone();
        }
        let decision = Draft::new("evt.coordinator.decision", body)
            .v(2)
            .id(request.id(task))
            .about(About {
                repo: Some(task.repo.clone()),
                issue: Some(task.issue),
                pr: request.pr.filter(|_| request.refused),
                head: request.head.clone().filter(|_| request.refused),
                ..About::default()
            });
        if published(hub, &decision, None).await?.is_none() {
            hub.publish(decision).await?;
        }
        row.last_note = request.note(task).id;
        row.spent = None;
        Ok(())
    }
}
