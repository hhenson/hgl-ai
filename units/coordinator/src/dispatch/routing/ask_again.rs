//! The review request goes to its reviewer again (#3722): the same
//! worker, binding, head and stamp, under IDs made from the request that asks
//! for it. The note goes first, then the decision that names it. The new order
//! takes the old one's place in the row once both are out.
use super::*;
use crate::events::AskedBy;
use hgl_ai_kit::hub::NOTES;

/// Why a reviewer is not asked again.
pub(in crate::dispatch) enum NotAgain {
    /// A note or a turn is not over yet, which ends by itself.
    Busy(String),
    Refused(String),
}

impl From<NotAgain> for String {
    fn from(why: NotAgain) -> Self {
        match why {
            NotAgain::Busy(why) | NotAgain::Refused(why) => why,
        }
    }
}

/// Why an order is a repeat of the one that it supersedes.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Again {
    by: AskedBy,
    set_aside: Vec<String>,
    /// The NOTE places of the request that it repeats, and of those that one
    /// repeats in turn. A receipt for any of them answers it.
    notes: Vec<u64>,
    /// How many receipts these had when it was asked for. None earned credit.
    answers: usize,
    /// The lander's rejection that lets a cleared request be repeated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rejected: Option<At>,
}

impl Again {
    /// What the note says after the request's own text.
    pub(super) fn text(&self) -> String {
        if self.by.wait {
            return format!(". What it waited for is over: {}", self.by.reason);
        }
        let who = self.by.who();
        format!(". Asked again, by {who}'s word: {}", self.by.reason)
    }

    /// Turn the request's decision into this one's. It binds nobody.
    pub(super) fn mark(&self, body: &mut Value) {
        self.by.mark(body);
        body["trigger"] = json!(0);
        body.as_object_mut().expect("decision").remove("binding");
        let mut reason = format!(
            "the same reviewer again; {}",
            body["reason"].as_str().unwrap_or_default()
        );
        if !self.set_aside.is_empty() {
            reason += &format!("; set aside: {}", self.set_aside.join("; "));
        }
        let who = self.by.who();
        body["reason"] = json!(format!("{reason}; {who}: {}", self.by.reason));
    }
}

impl Order {
    fn again(&self, again: Again) -> Self {
        Self {
            id: format!("review-{}", again.by.key()),
            supersedes: Some(self.id.clone()),
            bind: false,
            sent: false,
            again: Some(again),
            by: None,
            ..self.clone()
        }
    }

    pub(in crate::dispatch) fn reviewer_role(&self) -> Option<&str> {
        let (worker, _) = self.intent.reviewer.as_ref()?;
        Some(&worker.role)
    }

    /// The change that it is for: its PR and head.
    pub(in crate::dispatch) fn change(&self) -> (u64, &str) {
        (self.intent.pr, &self.intent.head)
    }

    pub(in crate::dispatch) fn set_aside(&self) -> &[String] {
        self.again.as_ref().map_or(&[], |a| &a.set_aside)
    }
}

impl Row {
    fn review_rejected(&self) -> Option<At> {
        if self.routing.landed.is_some() {
            return None;
        }
        self.routing.review_rejected(self.review.visit().as_ref())
    }

    /// Whether this is a review request for the change as it is now.
    pub(super) fn reviews_now(&self, order: &Order) -> bool {
        if let Some(landed) = &self.routing.landed {
            let i = &order.intent;
            return !self.work.ended
                && i.action == "review"
                && (i.pr, &i.head) == (landed.pr, &landed.head);
        }
        let newest = self.review.newest_ready();
        order.intent.action == "review"
            && self.visits(order)
            && newest.is_some_and(|(_, head)| head == order.intent.head)
    }

    /// Whether a receipt of its reviewer answers this request, even one that
    /// earns no credit and so leaves the request as it is.
    pub(in crate::dispatch) async fn answered(&self, hub: &dyn Hub, order: &Order) -> Result<bool> {
        let Some(seat) = &order.intent.recipient else {
            return Ok(false);
        };
        let note = hub.fetch(&order.note_id()).await?;
        Ok(note.is_some_and(|n| self.answers(&order.intent, &[n.place.seq], seat) > 0))
    }

    /// How many receipts of the reviewer answer these notes of this request. The
    /// review of a landed change ends by a receipt for that change alone.
    fn answers(&self, i: &Intent, notes: &[u64], seat: &Seat) -> usize {
        let target = self.routing.landed.is_some().then_some((i.pr, &*i.head));
        self.proofs.answers(notes, seat, target)
    }
}

impl Routing {
    /// Whether the review that the operator's step asks for at this visit has
    /// yet to go out: it is to be planned, or its bind has no outcome.
    pub(super) fn reviews_by_step(&self, now: Option<&crate::review::Visit>) -> bool {
        let Some(now) = now else {
            return false;
        };
        let pass = self.pass.as_ref();
        let order = self.review.as_ref();
        pass.is_some_and(|p| !p.land && p.covers(now))
            || order.is_some_and(|o| {
                let same = o.intent.pr == now.pr && o.intent.head == now.head;
                same && !o.sent && o.by.is_some()
            })
    }

    /// Whether the request in force came of this step, and whether it is out.
    fn review_by(&self, request: &str) -> Option<bool> {
        let order = self.review.as_ref()?;
        let by = order.by.as_ref()?;
        (by.request == request).then_some(order.sent)
    }
}

impl Handling<'_> {
    /// Whether the operator's step asks for a review that no request stands for
    /// yet, since a question to the owner held it back. Such a step that was cut
    /// is the same one again.
    pub(in crate::dispatch) fn first_review(row: &Row, request: &str, held: bool) -> bool {
        let order = row.routing.review.as_ref();
        let stands = order.is_some_and(|o| o.sent && row.reviews_now(o));
        row.routing.review_by(request).is_some()
            || (held && !stands && row.review_rejected().is_none())
    }

    /// Ask for that review: the route plans it as any other.
    pub(in crate::dispatch) async fn review_past(
        &self,
        hub: &dyn Hub,
        mut j: Journal,
        rev: Revision,
        (pr, head): (u64, &str),
        (asked, mut set_aside): (AskedBy, Vec<String>),
    ) -> Result<Result<Vec<String>, String>> {
        let refused = |why: String| Ok(Err(why));
        let (task, request) = (j.row.task.clone(), asked.request.clone());
        if j.row.routing.review_by(&request).is_none() {
            let Some(now) = j.row.review.visit() else {
                return refused("the task has no open pull request with a known head".into());
            };
            if (now.pr, now.head.as_str()) != (pr, head) {
                return refused(format!(
                    "the change is pull request {} at {} now",
                    now.pr, now.head
                ));
            }
            j.row.routing.pass = Some(Box::new(Pass {
                asked,
                land: false,
                pr,
                head: head.into(),
                why: None,
            }));
            // A cut one is taken up by the next event of the task as well.
            j.save(hub, Some(rev)).await?;
        }
        let tail = hub.events_tail().await?.seq;
        Box::pin(self.route(hub, &task, tail)).await?;
        let reads = self.tuning.get().history_reads;
        let (mut j, rev) = Journal::load(hub, &self.reading, &task, None, reads).await?;
        match j.row.routing.review_by(&request) {
            Some(true) => return Ok(Ok(set_aside)),
            Some(false) => {
                set_aside.push(
                    "the bind of the reviewer has no answer yet, and is tried again: see the \
                     health check `open-binds`"
                        .into(),
                );
                return Ok(Ok(set_aside));
            }
            None => (),
        }
        let pass = j.row.routing.pass.take();
        if pass.is_some() {
            j.save(hub, rev).await?;
        }
        // The question can be over since, and the review out by rule.
        let order = j.row.routing.review.as_ref();
        if order.is_some_and(|o| o.sent && j.row.reviews_now(o)) {
            return Ok(Ok(set_aside));
        }
        let why = match pass {
            Some(pass) => pass.why.unwrap_or_else(|| {
                "the change is not ready for a review: see hgl-ai coordinator why".into()
            }),
            None => "the bridge refused to bind the reviewer".into(),
        };
        refused(format!("no review is asked for: {why}"))
    }

    /// The order that asks the reviewer of this change again, or why there is
    /// none. Nothing goes out here.
    pub(in crate::dispatch) async fn again(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        s: &Snapshot,
        (pr, head): (u64, &str),
        by: AskedBy,
    ) -> Result<Result<Order, NotAgain>> {
        let refused = |why: String| Ok(Err(NotAgain::Refused(why)));
        let busy = |why: String| Ok(Err(NotAgain::Busy(why)));
        if let Some(landed) = &row.routing.landed {
            // Its pull request is none of the task's, and has no Ready here.
            if (landed.pr, landed.head.as_str()) != (pr, head) {
                return refused(landed.what());
            }
        } else {
            let Some(now) = row.review.visit() else {
                return refused("the task has no open pull request with a known head".into());
            };
            if now.pr != pr || now.head != head {
                return refused(format!(
                    "the change is pull request {} at {} now",
                    now.pr, now.head
                ));
            }
            if let Some((_, ready)) = row.review.newest_ready()
                && ready != head
            {
                return refused(format!("the newest Ready is at another head: {ready}"));
            }
        }
        let rejection = row
            .review_rejected()
            .filter(|_| by.seat.is_none() && !by.wait);
        if rejection.is_some()
            && row.routing.last_review.is_none()
            && !row
                .routing
                .review
                .as_ref()
                .is_some_and(|o| row.reviews_now(o))
        {
            row.routing.last_review = self.legacy_review(hub, row, &by).await?.map(Box::new);
        }
        let standing = row.routing.review.as_ref().filter(|o| row.reviews_now(o));
        let recovered = row
            .routing
            .last_review
            .as_deref()
            .filter(|o| standing.is_none() && rejection.is_some() && row.reviews_now(o));
        let order = standing.or(recovered);
        let Some(order) = order else {
            return refused("no review request stands for this change".into());
        };
        if !order.sent {
            return busy("the review request that stands is not out yet".into());
        }
        let (worker, binding) = order.intent.reviewer.as_ref().context("missing reviewer")?;
        let name = worker.seat().written();
        let history = s.workers.get(worker);
        if history.is_some_and(|h| h.cleared) {
            return refused(format!("the bridge cleared {name}"));
        }
        if history.and_then(|h| h.current.as_ref()) != Some(binding) {
            return refused(format!(
                "the bridge does not show {name} in the binding that was asked"
            ));
        }
        let note = order.note_id();
        if let Some(why) = reviewer_busy(hub, worker, &note, None).await? {
            return busy(why);
        }
        let mut notes = order.again.as_ref().map_or(Vec::new(), |a| a.notes.clone());
        let sent = hub.fetch(&note).await?.map(|n| n.place.seq).or_else(|| {
            // The bridge can still deliver a receipt after its request has expired.
            row.proofs
                .newest_request(worker, &order.intent.head, order.visit)
        });
        notes.extend(sent);
        let answers = row.answers(&order.intent, &notes, &worker.seat());
        if (by.seat.is_some() || by.wait) && answers > 0 && row.routing.landed.is_none() {
            let rules = self.reading.rules(hub).await?;
            let rules = &rules.rules;
            let candidate = row.review.current(&row.task, rules, &self.landing);
            if let Some(mut c) = candidate.and_then(|c| c.choice.ok()) {
                let visit = row.review.visit();
                c.writers.extend(row.routing.wrote(visit.as_ref()));
                let mut snapshot = s.clone();
                row.restore_review_proofs(&mut snapshot);
                let doc = hub.doc_get(&main_key(&row.task.repo)?).await?;
                let main = doc.as_ref().and_then(|d| d.value["main"].as_str());
                let checks = ReviewChecks {
                    row,
                    candidate: &c,
                    rules,
                    snapshot: &snapshot,
                    landing: &self.landing,
                    after: row.routing.signoff_after(visit.as_ref()),
                    denied: row.routing.denied(visit.as_ref()),
                };
                let assumed = checks.assumed_main(main);
                let base = main.or(assumed.as_deref());
                let tuning = self.tuning.get();
                if checks.carries().into_iter().any(|carry| {
                    checks
                        .check(base, carry)
                        .is_ok_and(|f| f.clean_for(&notes, rules, &tuning))
                }) {
                    return refused("the reviewer has already answered the request cleanly".into());
                }
            }
        }
        let held = crate::dispatch::step::held(hub, worker, binding).await?;
        let waits = crate::question::aside(&row.asks_owner(hub, &self.reading).await?);
        Ok(Ok(order.again(Again {
            by,
            set_aside: held.into_iter().chain(waits).collect(),
            answers,
            notes,
            rejected: recovered.and(rejection),
        })))
    }

    /// Backfill rows whose review slot was cleared before orders were retained.
    async fn legacy_review(&self, hub: &dyn Hub, row: &Row, by: &AskedBy) -> Result<Option<Order>> {
        let Some(now) = row.review.visit() else {
            return Ok(None);
        };
        let Some((seq, visit, worker, binding)) = row.proofs.request_for(&now) else {
            return Ok(None);
        };
        let Some(note) = hub.read_at(&Place::new(NOTES, seq)).await? else {
            return Ok(None);
        };
        let recipient = worker.seat();
        let Some(about) = &note.env.about else {
            return Ok(None);
        };
        let Some(id) = &about.step else {
            return Ok(None);
        };
        if note.env.kind != "note.review"
            || note.env.sender != "coordinator"
            || note.env.id != format!("note-{id}")
            || note.env.recipient().as_ref() != Some(&recipient)
            || about.repo.as_deref() != Some(row.task.repo.as_str())
            || about.issue != Some(row.task.issue)
            || about.pr != Some(now.pr)
            || about.head.as_deref() != Some(now.head.as_str())
        {
            return Ok(None);
        }
        let Some(decision) = hub.fetch(id).await? else {
            return Ok(None);
        };
        if decision.env.sender != "coordinator"
            || decision.env.kind != "evt.coordinator.decision"
            || decision.body["action"] != "review"
            || decision
                .body
                .get("note")
                .is_some_and(|record| record["id"] != note.env.id || record["seq"] != seq)
        {
            return Ok(None);
        }
        // Old decisions recorded their rules revision only in the reason.
        let reason = decision.body["reason"].as_str().unwrap_or_default();
        let reason = reason
            .strip_prefix("the same reviewer again; ")
            .unwrap_or(reason);
        let revision = reason
            .strip_prefix("rules r")
            .and_then(|text| text.split_once(':'))
            .and_then(|(revision, _)| revision.parse().ok());
        let Some(revision) = revision else {
            return Ok(None);
        };
        let rules = self.reading.rules(hub).await?;
        let Some(candidate) = row
            .review
            .current(&row.task, &rules.rules, &self.landing)
            .and_then(|s| s.choice.ok())
            .filter(|c| (c.pr, &c.head) == (now.pr, &now.head))
        else {
            return Ok(None);
        };
        let prefix = format!(
            "[coord] Review {}#{} at {}. ",
            row.task.repo, now.pr, now.head
        );
        let text = note.body["text"].as_str().unwrap_or_default();
        let text = text.strip_prefix(&prefix).unwrap_or(text);
        let (reason, words) = text.split_once('\n').unwrap_or((text, ""));
        let mut intent = Intent::new(&candidate, "review", Some(recipient), reason.to_owned());
        intent.reviewer = Some((worker.clone(), binding.clone()));
        intent.stamp = note.body.get("review").cloned();
        intent.words = (!words.is_empty()).then(|| words.to_owned());
        let trigger = row.proofs.request_place(seq).unwrap_or(visit);
        let mut previous = decision;
        let mut notes = Vec::new();
        while previous.body["trigger"] == 0 {
            let current = notes.last().copied().unwrap_or(seq);
            if previous.body["asked"]["request"].is_string() {
                let Some(older) = row.proofs.before_repeat(current) else {
                    break;
                };
                notes.push(older);
                let Some(note) = hub.read_at(&Place::new(NOTES, older)).await? else {
                    break;
                };
                let Some(id) = note.env.about.as_ref().and_then(|a| a.step.as_deref()) else {
                    break;
                };
                let Some(ancestor) = hub.fetch(id).await? else {
                    break;
                };
                previous = ancestor;
                continue;
            }
            let Some(id) = previous.body["supersedes"].as_str().filter(|_| {
                previous.body["override"]["request"].is_string()
                    || previous.body["rule"] == crate::waits_for::OVER
            }) else {
                break;
            };
            let Some(ancestor) = hub.fetch(id).await? else {
                break;
            };
            let older = match ancestor.body["note"]["seq"].as_u64() {
                Some(seq) => Some(seq),
                None => hub.fetch(&format!("note-{id}")).await?.map(|n| n.place.seq),
            };
            let Some(older) = older else {
                break;
            };
            if older >= current || older == 0 {
                break;
            }
            notes.push(older);
            previous = ancestor;
        }
        let again = (!notes.is_empty()).then(|| Again {
            by: by.clone(),
            set_aside: Vec::new(),
            answers: 0,
            notes,
            rejected: None,
        });
        Ok(Some(Order {
            id: id.clone(),
            trigger: trigger.seq,
            trigger_origin: trigger.origin,
            visit: visit.seq,
            visit_origin: visit.origin,
            intent,
            revision: Revision(revision),
            supersedes: None,
            bind: false,
            sent: true,
            again,
            by: None,
        }))
    }

    /// Send such an order, or finish one that was cut. One whose note is out
    /// is always recorded. Before that, the request it repeats must still stand
    /// with no answer since it was asked for.
    pub(in crate::dispatch) async fn ask_again(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        order: &Order,
    ) -> Result<Handled> {
        let i = &order.intent;
        let row = &mut *j.row;
        let note = order
            .note(&row.task, self.notes.as_ref())
            .context("missing review note")?;
        let old = row.routing.review.as_ref();
        let stands = old.is_some_and(|o| order.supersedes.as_ref() == Some(&o.id));
        let has_review = old.is_some_and(|o| row.reviews_now(o));
        let recovered = order.again.as_ref().and_then(|a| a.rejected);
        if self
            .kept
            .on_record_to(hub, &note, i.recipient.as_ref())
            .await?
            .is_none()
        {
            if row.work.ended {
                return Ok(Handled::Refused("the task is over".into()));
            }
            let recovers = recovered.is_some_and(|at| {
                !has_review
                    && row.review_rejected().is_some_and(|current| current.is(&at))
                    && row
                        .routing
                        .last_review
                        .as_ref()
                        .is_some_and(|previous| order.supersedes.as_ref() == Some(&previous.id))
            });
            if !(stands || recovers) || !row.reviews_now(order) {
                let why = "the review request that it repeats stands no longer";
                return Ok(Handled::Refused(why.into()));
            }
            if recovers {
                let (worker, binding) = i.reviewer.as_ref().context("missing reviewer")?;
                let previous = order
                    .supersedes
                    .as_ref()
                    .context("missing original request")?;
                if let Some(why) =
                    reviewer_busy(hub, worker, &format!("note-{previous}"), Some(binding)).await?
                {
                    return Ok(Handled::Refused(why));
                }
            }
            if let Some(a) = &order.again
                && !row.one_more.stands(&a.by)
            {
                return Ok(Handled::Refused(GONE.into()));
            }
            // The receipt is folded before the route that judges it.
            if let (Some(a), Some(seat)) = (&order.again, &i.recipient)
                && row.answers(i, &a.notes, seat) > a.answers
            {
                let why = "the reviewer has answered the request that it repeats";
                return Ok(Handled::Refused(why.into()));
            }
            if !self.holds_effort(hub, &row.proofs, order).await? {
                let why = "the reviewer is no longer bound at the effort that its stage needs";
                return Ok(Handled::Refused(why.into()));
            }
        }
        let seq = self.tell(hub, &row.task, order).await?;
        if row.work.ended {
            return Ok(Handled::Done);
        }
        // A receipt for either note answers a request on record.
        let (w, b) = i.reviewer.as_ref().context("missing reviewer")?;
        row.proofs
            .sent(seq, order.cause(), &i.head, order.visit(), w, b);
        if stands || (recovered.is_some() && row.reviews_now(order) && !has_review) {
            row.routing.review = Some(Order {
                sent: true,
                ..order.clone()
            });
        }
        Ok(Handled::Done)
    }
}

async fn reviewer_busy(
    hub: &dyn Hub,
    worker: &Worker,
    note: &str,
    binding: Option<&Binding>,
) -> Result<Option<String>> {
    // Read the note before the turn so either read sees a turn that starts between them.
    let name = worker.seat().written();
    if crate::dispatch::step::note_open(hub, note).await? {
        return Ok(Some(format!("the last note of {name} is not over: {note}")));
    }
    let doc = closing::worker_doc(hub, worker)
        .await?
        .context("the reviewer's document moved")?;
    if doc["cleared"] == true || doc.get("ended").is_some() {
        return Ok(Some("the task is over".into()));
    }
    if let Some(id) = doc["turn"]["id"].as_str() {
        return Ok(Some(format!("a turn of {name} runs: {id}")));
    }
    if let Some(binding) = binding {
        let mut snapshot = Snapshot::default();
        snapshot.seat(doc)?;
        if snapshot
            .workers
            .get(worker)
            .and_then(|h| h.current.as_ref())
            != Some(binding)
        {
            return Ok(Some(format!(
                "the bridge does not show {name} in the binding that was asked"
            )));
        }
    }
    Ok(None)
}
