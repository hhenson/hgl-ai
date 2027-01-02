//! `req.coordinator.review` (#4638): the release unit asks for the review of a
//! head that has landed without one, for the issue U that it filed. U gets the
//! ordinary `note.review` about the landed pull request, and no author while
//! that review is out.
//!
//! The pull request is never one of U's row: U would then wait for the lander's
//! record of it, and could not end when it is closed. What the request names is
//! kept in `Landed` instead.
//!
//! The first answer to a request's ID is kept in the row, and given again.
use super::sendback::{Item, fit};
use super::*;
use crate::{
    Risk,
    allowance::Offered,
    pull::{Observation, Owner},
    redact::quoted,
    review_facts::Change,
    review_judge::Held,
    timeline::Line,
    writers::{Writers, authenticated},
};
use hgl_ai_kit::{
    Place,
    hub::{EVENTS, is_repo},
};

/// The coordinator's own word on a request.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(in crate::dispatch) enum Said {
    /// The decision that asks for the review.
    Asked(String),
    NotYet(String),
    /// Waiting does not mend it.
    Refused(String),
}

impl Said {
    fn reply(self, repeated: bool) -> Reply {
        let refused = |why: String, again: bool| Reply {
            value: Some(json!({"again":again})),
            ..Reply::refused(why)
        };
        let reply = match self {
            Self::Asked(id) => Reply {
                value: Some(json!({"id":id})),
                ..Reply::accepted()
            },
            Self::NotYet(why) => refused(why, true),
            Self::Refused(why) => refused(why, false),
        };
        Reply { repeated, ..reply }
    }

    fn bound(self, max_bytes: usize) -> Self {
        match self {
            Self::Asked(id) => Self::Asked(id),
            Self::NotYet(why) => Self::NotYet(single_line(&why, max_bytes)),
            Self::Refused(why) => Self::Refused(single_line(&why, max_bytes)),
        }
    }
}

/// The review of a landed change that is asked for, until a receipt answers it
/// or the task ends.
#[derive(Clone, Serialize, Deserialize)]
pub(in crate::dispatch) struct Landed {
    request: String,
    pub(super) pr: u64,
    pub(super) head: String,
    base: String,
    /// What the note says after the request itself.
    words: String,
    /// Families and seats that wrote the change.
    writers: BTreeSet<String>,
    contributors: BTreeSet<String>,
    /// Families that signed the head off.
    signers: BTreeSet<String>,
    class: Requirement,
    /// The decision of the newest request that is out.
    asked: Option<String>,
    /// A later decision whose note never went out, until the next names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unsent: Option<String>,
    /// The unsent request that is given up. Saved before its bind is settled,
    /// since that can put its decision on record: its note never goes out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retired: Option<String>,
    /// The NOTE places of those that went out, each with its reviewer.
    notes: Vec<(u64, Seat)>,
}

impl Landed {
    /// Why the task takes nothing else on now.
    pub(in crate::dispatch) fn what(&self) -> String {
        format!("a review of #{} at {} is out for it", self.pr, self.head)
    }
}

/// What the release unit asks for.
struct Ask {
    request: String,
    task: Task,
    pr: u64,
    head: String,
    base: String,
    findings: Vec<u64>,
    closed_at: Option<String>,
}

fn read(m: &Message) -> Result<Ask, String> {
    if m.env.v != 1 || !crate::schema::accepts("req.coordinator.review.v1", &m.body) {
        return Err("not a req.coordinator.review.v1".into());
    }
    if m.env.sender != "release" {
        return Err("only the release unit asks for the review of a landed head".into());
    }
    let about = m.env.about.clone().unwrap_or_default();
    let (Some(repo), Some(issue), Some(pr), Some(head)) =
        (about.repo, about.issue, about.pr, about.head)
    else {
        return Err("it does not name a repository, an issue, a pull request and a head".into());
    };
    if !is_repo(&repo) || issue == 0 || pr == 0 || !crate::events::commit(&head) {
        return Err("its target cannot be read".into());
    }
    if issue == pr {
        return Err("its issue is its pull request".into());
    }
    let places = m.body["findings"].as_array().into_iter().flatten();
    let findings: Vec<_> = places.filter_map(Value::as_u64).collect();
    let closed_at = m.body["closing"]["closed_at"].as_str().map(str::to_owned);
    if closed_at.is_some() && findings.is_empty() {
        return Err("it names a closing and no findings".into());
    }
    Ok(Ask {
        request: m.env.id.clone(),
        task: Task { repo, issue },
        pr,
        head,
        base: m.body["base"].as_str().unwrap_or_default().to_owned(),
        findings,
        closed_at,
    })
}

/// Who wrote the landed change and signed it off, and its class.
struct By {
    writers: BTreeSet<String>,
    contributors: BTreeSet<String>,
    signers: BTreeSet<String>,
    class: Requirement,
}

/// These events in their order, from this many reads at once, or none if EVT no
/// longer holds one of them.
async fn kept(hub: &dyn Hub, rows: &[(String, u64)], reads: usize) -> Result<Option<Vec<Message>>> {
    let read: Vec<Option<Message>> = futures::stream::iter(rows.to_vec())
        .map(|(id, at)| async move {
            let m = hub.read_at(&Place::new(EVENTS, at)).await?;
            anyhow::Ok(m.filter(|m| m.env.id == id))
        })
        .buffered(reads)
        .try_collect()
        .await?;
    Ok(read.into_iter().collect())
}

/// The families and the seats of these turns, if they lead to the head with no
/// gap.
fn chain(
    turns: &[Message],
    owner: &Task,
    head: &str,
    rules: &Rules,
) -> Result<(BTreeSet<String>, BTreeSet<String>), String> {
    let mut writers = Writers::default();
    for m in turns.iter().filter(|m| authenticated(m)) {
        let unread = |e: anyhow::Error| format!("the turn at EVT {}: {e}", m.place.seq);
        if matches!(fact(m).map_err(unread)?, Fact::Turn(t) if t == *owner) {
            writers.record(m).map_err(unread)?;
        }
    }
    Ok((writers.chain(owner, head, rules)?, writers.contributors()?))
}

/// Whether a turn that could write left the branch at this head.
fn ends_at(m: &Message, head: &str) -> bool {
    let b = &m.body;
    let ended = match b["phase"].as_str() {
        Some("round-end-done") => true,
        Some("ended" | "failed") => b["can_write"] == true,
        _ => false,
    };
    ended && b["end_head"] == *head
}

/// Whether one of the later turns began where an earlier one left the branch.
/// Then the later ones alone do not show every writer.
fn joined(early: &[Message], late: &[Message]) -> bool {
    let moved = early.iter().map(|m| &m.body);
    let moved = moved.filter(|b| b["end_head"].is_string() && b["end_head"] != b["start_head"]);
    let ends: Vec<_> = moved.map(|b| &b["end_head"]).collect();
    late.iter().any(|m| ends.contains(&&m.body["start_head"]))
}

/// The newest opening of the task before this place. None also where an event
/// after it is lost, which can be a later one.
async fn opened_before(hub: &dyn Hub, line: &Line, end: u64) -> Result<Option<u64>> {
    let rows = line.of("evt.forge.issue");
    for row in rows.iter().rev().filter(|(_, at)| *at < end) {
        let Some(found) = kept(hub, std::slice::from_ref(row), 1).await? else {
            return Ok(None);
        };
        let opens = |m: &Message| matches!(fact(m), Ok(Fact::Reopened(_)));
        if found.iter().any(opens) {
            return Ok(Some(row.1));
        }
    }
    Ok(None)
}

/// An issue opening alone does not prove a boundary: its PR can stay open
/// throughout. Require the coordinator's recorded end after the older work.
async fn ended_between(
    hub: &dyn Hub,
    line: &Line,
    owner: &Task,
    after: u64,
    before: u64,
    reads: usize,
) -> Result<bool> {
    let mut rows = line.of("evt.coordinator.decision");
    rows.retain(|(_, at)| after < *at && *at < before);
    let Some(events) = kept(hub, &rows, reads).await? else {
        return Ok(false);
    };
    Ok(events.iter().any(|m| {
        m.env.sender == "coordinator"
            && m.env.v == 2
            && m.env.about.as_ref().is_some_and(|a| {
                a.repo.as_deref() == Some(owner.repo.as_str()) && a.issue == Some(owner.issue)
            })
            && m.body["rule"] == "task-end"
            && m.body["state"] == "applied"
            && matches!(m.body["action"].as_str(), Some("closed" | "landed"))
            && m.body["trigger"]
                .as_u64()
                .is_some_and(|at| at == 0 || after < at && at < before)
    }))
}

/// Where the pull request landed, by the timeline of its task.
enum Landing {
    At(u64),
    /// At another head than the one that is asked for.
    Other(String),
    /// State has yet to fold it.
    Unread,
    /// EVT no longer holds it.
    Lost,
}

/// The ID of the pull request's landing, once state has read its merge. The
/// contract of `evt.lander.landed` says how the ID is made.
async fn landing_id(hub: &dyn Hub, repo: &str, pr: u64) -> Result<Option<String>> {
    let token = hgl_ai_kit::key_token(repo).map_err(anyhow::Error::msg)?;
    let doc = hub.doc_get(&format!("doc.state.pr.{token}.{pr}")).await?;
    let merge = doc
        .as_ref()
        .and_then(|d| d.value["landed"]["merge"].as_str());
    Ok(merge.map(|merge| {
        let digest = format!("{:x}", Sha256::digest(format!("{repo}\0{pr}\0{merge}")));
        format!("merged-{}", &digest[..24])
    }))
}

async fn landing(
    hub: &dyn Hub,
    line: &Line,
    (repo, pr, head): (&str, u64, &str),
) -> Result<Landing> {
    let mut lost = 0;
    let id = landing_id(hub, repo, pr).await?;
    for row in line.of("evt.lander.landed") {
        let Some(found) = kept(hub, std::slice::from_ref(&row), 1).await? else {
            if id.as_ref() == Some(&row.0) {
                return Ok(Landing::Lost);
            }
            lost = row.1;
            continue;
        };
        for m in &found {
            if let Ok(Fact::Landed(l)) = fact(m)
                && l.pr == Some(pr)
            {
                return Ok(if l.head == head {
                    Landing::At(m.place.seq)
                } else {
                    Landing::Other(l.head)
                });
            }
        }
    }
    if id.is_some() {
        return Ok(Landing::Unread);
    }
    // Its ID is not known. One from the last life is taken for it. One from
    // before can be of another change.
    let began = opened_before(hub, line, u64::MAX).await?.unwrap_or(0);
    Ok(if lost > began {
        Landing::Lost
    } else {
        Landing::Unread
    })
}

/// The class by the labels of the life that landed. Without all of them the
/// strictest review does: those of an earlier life were for another change.
async fn class(hub: &dyn Hub, rows: &[(String, u64)], reads: usize) -> Result<Requirement> {
    let mut labels = crate::review::History::default();
    for m in kept(hub, rows, reads).await?.unwrap_or_default() {
        if matches!(fact(&m), Ok(Fact::Labelled(..))) {
            let names = serde_json::from_value(m.body["names"].clone())?;
            labels.issue(&m.env.id, names, true);
        }
    }
    Ok(Requirement::parse(labels.labels()).unwrap_or(Requirement {
        complexity: Complexity::Complex,
        risk: Risk::Sensitive,
    }))
}

/// The writers of the pull request and who signed it off, from the events of its
/// own task before it landed. The row of a task that is over keeps none.
///
/// What a later event can still show is not yet. Only what is lost, or is there
/// and shows no writers, is refused for good.
async fn wrote(hub: &dyn Hub, ask: &Ask, rules: &Rules, reads: usize) -> Result<Result<By, Said>> {
    let (repo, pr, head) = (&ask.task.repo, ask.pr, ask.head.as_str());
    let unknown = |why: &str| format!("the writers of {repo}#{pr} are not known: {why}");
    let refused = |why: &str| Ok(Err(Said::Refused(unknown(why))));
    let wait = |why: &str| Ok(Err(Said::NotYet(unknown(why))));
    let owner = match Observation::task_of(hub, (repo, pr)).await? {
        Owner::Task(owner) => owner,
        Owner::Unproved => return wait("it is proved to be of no task yet"),
        Owner::Nobody => return refused("it merged as the change of no task"),
    };
    if owner == ask.task {
        return Ok(Err(Said::Refused(format!(
            "{repo}#{pr} is of the task itself, which cannot review it"
        ))));
    }
    // One read: a second could show a landing whose turns the first had not.
    let Some(line) = crate::timeline::whole(hub, &owner).await? else {
        let issue = owner.issue;
        return wait(&format!(
            "state has yet to write the timeline of {repo}#{issue}"
        ));
    };
    let at = match landing(hub, &line, (repo, pr, head)).await? {
        Landing::At(at) => at,
        Landing::Other(at) => return refused(&format!("it landed at {at}")),
        Landing::Unread => return wait("state has yet to read its landing"),
        Landing::Lost => return refused("EVT no longer holds its landing"),
    };
    // What the task did after the landing is no part of the change.
    let before = |kind: &str| {
        let mut rows = line.of(kind);
        rows.retain(|(_, seq)| *seq < at);
        rows
    };
    let turns = kept(hub, &before("evt.bridge.turn"), reads).await?;
    let signoffs = kept(hub, &before("evt.roles.signoff"), reads).await?;
    // A lost turn can be a writer's, also where the others have no gap. One of
    // an earlier life can have left what this change began with.
    let Some(mut turns) = turns else {
        return refused("EVT no longer holds each turn from before its landing");
    };
    let Some(signoffs) = signoffs else {
        return refused("EVT no longer holds each sign-off from before its landing");
    };
    let last = turns.iter().rposition(|m| ends_at(m, head));
    turns.truncate(last.map_or(0, |at| at + 1));
    let mut found = chain(&turns, &owner, head, rules);
    if found.is_err()
        && let Some(end) = turns.last().map(|m| m.place.seq)
        && let Some(began) = opened_before(hub, &line, end).await?
    {
        // The turns of an earlier life wrote another change.
        let (early, late) = turns.split_at(turns.partition_point(|m| m.place.seq < began));
        if let Some(last) = early.last()
            && !joined(early, late)
            && ended_between(hub, &line, &owner, last.place.seq, began, reads).await?
        {
            found = chain(late, &owner, head, rules).or(found);
        }
    }
    let (writers, contributors) = match found {
        Ok(found) => found,
        Err(why) => return refused(&why),
    };
    // Whoever the rules named architect then, so not judged by today's.
    let signs = |m: &&Message| {
        let target = (pr, ask.head.clone());
        matches!(fact(m), Ok(Fact::Receipt(t, seen)) if t == owner && seen.target() == target)
    };
    let signers = signoffs.iter().filter(signs);
    let signers = signers.filter_map(|m| m.body["family"].as_str().map(str::to_owned));
    let began = opened_before(hub, &line, at).await?.unwrap_or(0);
    let mut issue = before("evt.forge.issue");
    issue.retain(|(_, seq)| *seq >= began);
    Ok(Ok(By {
        writers,
        contributors,
        signers: signers.collect(),
        class: class(hub, &issue, reads).await?,
    }))
}

/// What the reviewer has to know of a change that is on `main` already, with the
/// findings that the request names.
async fn words(hub: &dyn Hub, ask: &Ask, tuning: &Tuning) -> Result<String> {
    let Task { repo, issue } = &ask.task;
    let mut title = format!(
        "\nIt has landed. Read what it changed since `main` at {}: against today's `main` the \
         diff is empty. The receipt is for {repo}#{issue}.\n",
        ask.base
    );
    if let Some(at) = &ask.closed_at {
        title += &format!(
            "\n{repo}#{issue} was closed by hand at {at}, after the findings below, and no \
             landing closed it.\n"
        );
    }
    let mut items = Vec::new();
    for &seq in &ask.findings {
        let m = hub.read_at(&Place::new(EVENTS, seq)).await?;
        let m = m.filter(|m| m.env.kind == "evt.roles.receipt");
        let text = m.as_ref().and_then(|m| m.body["evidence"].as_str());
        items.push(match (&m, text) {
            (Some(m), Some(text)) => {
                let seat = m.env.from_seat().map(|s| s.written());
                let by = seat.unwrap_or_else(|| m.env.sender.clone());
                Item {
                    seq,
                    head: format!("\nFindings at EVT {seq}, by {by}:\n\n"),
                    parts: vec![quoted(text, tuning.sendback_evidence_bytes)],
                }
            }
            _ => Item {
                seq,
                head: format!("\nFindings at EVT {seq}: they cannot be read any more.\n"),
                parts: Vec::new(),
            },
        });
    }
    Ok(fit(title, &items, tuning.sendback_note_bytes))
}

/// The next step of such a review, by the rules in force.
struct Plan {
    step: inputs::Step,
    rules: std::sync::Arc<Rules>,
    revision: Revision,
    change: Candidate,
    /// The request, and whether it needs a bind.
    pick: Result<(Intent, bool), Refusal>,
    /// What usage holds back, if no reviewer can be picked.
    spent: BTreeSet<Offered>,
    /// Refused stage offers waiting on an allowance, keyed by worker role.
    waiting: BTreeMap<String, BTreeSet<Offered>>,
}

impl Row {
    /// The newest request of the landed change's review is out.
    fn landed_out(&mut self) {
        let seq = self.proofs.last_request();
        let routing = &mut *self.routing;
        let Some((id, seat)) = routing
            .review
            .as_ref()
            .and_then(|o| Some((o.id.clone(), o.intent.recipient.clone()?)))
        else {
            return;
        };
        if !routing.left(routing.review.as_ref()) {
            routing.quota = None;
            routing.review_short = None;
        }
        if let Some(landed) = &mut routing.landed {
            landed.notes.push((seq, seat));
            landed.asked = Some(id.clone());
            self.landed_answers
                .entry(landed.request.clone())
                .or_insert(Said::Asked(id));
        }
    }

    /// Whether a receipt for the landed change answers any request of it.
    fn landed_answered(&self) -> bool {
        self.routing.landed.as_ref().is_some_and(|l| {
            let mut notes = l.notes.iter();
            let target = Some((l.pr, l.head.as_str()));
            notes.any(|(seq, seat)| self.proofs.answers(&[*seq], seat, target) > 0)
        })
    }

    /// Whether the request that created this unsent review was already answered
    /// `NotYet`, so its open bind is only settled and never sent.
    fn landed_refused(&self) -> bool {
        self.routing.landed.as_ref().is_some_and(|l| {
            l.asked.is_none()
                && matches!(self.landed_answers.get(&l.request), Some(Said::NotYet(_)))
        })
    }
}

impl Routing {
    fn drop_landed(&mut self) {
        self.landed = None;
        self.review = None;
        self.quota = None;
        self.review_short = None;
        self.waiting = None;
        self.blocked = None;
    }
}

impl Handling<'_> {
    /// The kit takes one answer, for good, so try again here while the outcome
    /// is not known. A refusal with no value is not the coordinator's word: the
    /// sender then asks again under the same ID.
    pub(in crate::dispatch) async fn take_review(&self, hub: &dyn Hub, m: &Message) -> Reply {
        let ask = match read(m) {
            Ok(ask) => ask,
            Err(why) => return Reply::refused(why),
        };
        let tuning = self.tuning.get();
        let mut last = String::new();
        for _ in 0..tuning.step_tries {
            self.reading.end();
            match Box::pin(self.review_asked(hub, &ask)).await {
                Ok((said, before)) => return said.reply(before),
                Err(e) => last = e.to_string(),
            }
        }
        Reply::refused(format!(
            "no outcome after {} tries: {}",
            tuning.step_tries,
            single_line(&last, tuning.escalation_bytes)
        ))
    }

    /// The word on this request, and whether it was given before.
    async fn review_asked(&self, hub: &dyn Hub, ask: &Ask) -> Result<(Said, bool)> {
        let tuning = self.tuning.get();
        let load =
            async || Journal::load(hub, &self.reading, &ask.task, None, tuning.history_reads).await;
        let (mut j, rev) = load().await?;
        if let Some(said) = j.row.landed_answers.get(&ask.request) {
            return Ok((said.clone(), true));
        }
        let mut rev = match rev {
            Some(rev) => rev,
            None => j.save(hub, None).await?,
        };
        let at = hub.events_tail().await?.seq;
        let found = Box::pin(self.review_of(hub, &mut j, &mut rev, ask, at)).await;
        let said = match found {
            Ok(said) => said,
            Err(e) if e.is::<Unanswered>() || e.is::<Unreadable>() => {
                let why = e.to_string();
                let (now, saved) = load().await?;
                (j, rev) = (now, saved.context("missing task pool")?);
                // The open bind stays on record until it is settled, with no note sent.
                if j.row.routing.landed.is_some() {
                    self.bind_later(hub, &ask.task, at, e).await?;
                }
                Said::NotYet(why)
            }
            Err(e) => return Err(e),
        };
        let said = said.bound(tuning.escalation_bytes);
        let answers = &mut j.row.landed_answers;
        let said = answers.entry(ask.request.clone()).or_insert(said).clone();
        j.save(hub, Some(rev)).await?;
        if !j.row.binds() {
            self.bind_over(hub, &ask.task).await?;
        }
        Ok((said, false))
    }

    async fn review_of(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        ask: &Ask,
        at: u64,
    ) -> Result<Said> {
        let task = &ask.task;
        let Task { repo, issue } = task;
        let wait = |why: String| Ok(Said::NotYet(why));
        if j.row.review.issue_state.closed() {
            return wait(format!(
                "{repo}#{issue} is closed: open it again, and the review is asked for"
            ));
        }
        if let Some(why) = self.not_served(task) {
            return wait(why);
        }
        if j.row.work.ended || j.row.closing.replay.is_some() {
            return wait(format!(
                "the last life of {repo}#{issue} is over, and what it left is not settled yet"
            ));
        }
        let issue_state = j.row.review.issue_state;
        if issue_state.opened().seq == 0 {
            return wait(format!("the opening of {repo}#{issue} is not read yet"));
        }
        let closed_at = ask.closed_at.as_deref();
        if closed_at.is_some_and(|at| !issue_state.opened_after(at)) {
            return wait(format!(
                "the closing of {repo}#{issue} and its opening again are not read yet"
            ));
        }
        // One closing that was read after a later opening ends no life. The
        // reviewer of this one would then be bound with no `again`.
        if issue_state.closed_since(j.row.closing.began()) {
            return wait(format!(
                "{repo}#{issue} was closed and opened again, and no new life of it began: close \
                 it and open it again"
            ));
        }
        let asks = crate::question::aside(&j.row.asks_owner(hub, &self.reading).await?);
        j.row.held = asks.is_some();
        // A cut one is finished, and an answered one is over.
        Box::pin(self.landed_step(hub, j, rev, at)).await?;
        if let Some(out) = &j.row.routing.landed {
            if (out.pr, &out.head) != (ask.pr, &ask.head) {
                return wait(out.what());
            }
            return Ok(match &out.asked {
                Some(id) => Said::Asked(id.clone()),
                None => Said::NotYet("the bind of its reviewer is still open".into()),
            });
        }
        if let Some(asks) = asks {
            return wait(asks);
        }
        let s = j.snapshot(hub).await?;
        let mut own = s.workers.iter().filter(|(w, _)| w.task == *task);
        if own.any(|(_, h)| h.set_aside) {
            return wait(crate::worker::NOT_CLEARED.into());
        }
        if j.row.binds() {
            return wait(format!("a bind of {repo}#{issue} is still open"));
        }
        if j.row.pending.is_some()
            || s.bindings(&task.worker("impl")).next().is_some()
            || j.row.work.control.is_some()
            || j.row.review.open_pull().is_some()
        {
            return wait(format!("{repo}#{issue} has an author at work"));
        }
        let tuning = self.tuning.get();
        let rules_at = self.reading.rules(hub).await?;
        let by = match wrote(hub, ask, &rules_at.rules, tuning.history_reads).await? {
            Ok(by) => by,
            Err(said) => return Ok(said),
        };
        let words = words(hub, ask, &tuning).await?;
        j.row.routing.drop_landed();
        j.row.routing.landed = Some(Box::new(Landed {
            request: ask.request.clone(),
            pr: ask.pr,
            head: ask.head.clone(),
            base: ask.base.clone(),
            words,
            writers: by.writers,
            contributors: by.contributors,
            signers: by.signers,
            class: by.class,
            asked: None,
            unsent: None,
            retired: None,
            notes: Vec::new(),
        }));
        let plan = Box::pin(self.plan_under(hub, j, rules_at)).await?;
        let pick = match plan.pick {
            Ok(pick) => pick,
            Err(why) => {
                j.row.routing.drop_landed();
                return wait(format!("no reviewer is free: {why}"));
            }
        };
        if let Err(why) = self
            .order_landed(hub, j, rev, at, pick, (plan.revision, &plan.step))
            .await?
        {
            let why = match why.as_str() {
                "" => "the number of the bind was made void, or another bind followed it",
                why => why,
            };
            return wait(format!("the bridge did not bind the reviewer: {why}"));
        }
        let out = j.row.routing.landed.as_ref();
        let id = out.and_then(|l| l.asked.clone());
        Ok(Said::Asked(id.context("the review is not out")?))
    }

    /// The plan, whose pick is by a reading from after the journal was loaded. None
    /// if a question to the owner holds the task by then.
    async fn plan_now(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        at: u64,
    ) -> Result<Option<Plan>> {
        let plan = Box::pin(self.plan_landed(hub, j)).await?;
        if plan.pick.is_err() || j.fresh() {
            return Ok(Some(plan));
        }
        // The owner can have been asked since, too.
        self.reading.end();
        self.see_held(hub, j, rev, at).await?;
        if j.row.held {
            return Ok(None);
        }
        Ok(Some(Box::pin(self.plan_landed(hub, j)).await?))
    }

    /// Pick the reviewer that the rules ask for first, of no family that wrote
    /// the change.
    async fn plan_landed(&self, hub: &dyn Hub, j: &mut Journal) -> Result<Plan> {
        let rules_at = self.reading.rules(hub).await?;
        self.plan_under(hub, j, rules_at).await
    }

    async fn plan_under(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rules_at: std::sync::Arc<RulesAt>,
    ) -> Result<Plan> {
        let tuning = self.tuning.get();
        let task = j.row.task.clone();
        let landed = j.row.routing.landed.clone().context("no landed change")?;
        let (rules_doc, rules, revision) = (&rules_at.doc, &rules_at.rules, rules_at.revision);
        let policy = inputs::PolicyAt::new(rules_doc);
        let mut snapshot = j.snapshot(hub).await?;
        j.row.restore_review_proofs(&mut snapshot);
        let mut work = j.row.work.clone();
        work.writers.extend(landed.writers.iter().cloned());
        work.class = Some(landed.class.complexity);
        work.risk = Some(landed.class.risk);
        snapshot.tasks.insert(task.clone(), work);
        self.reading
            .restore_with_policy(
                hub,
                &task,
                &mut snapshot,
                rules,
                Some((&self.landing, tuning)),
                Some(&policy),
            )
            .await?;
        let usage = self.reading.usage(hub).await?;
        let (signed_out, waiting) = allowance::state(hub).await?;
        snapshot.waiting_offers = waiting;
        let now = hub.clock().now();
        let doc = policy.get(hub).await?;
        let step = inputs::Step::pick(&snapshot);
        inputs::check(
            hub,
            &self.reading,
            &task,
            revision,
            Some(&rules_doc.value),
            &step,
        )
        .await?;
        let pool = Pool {
            rules,
            snapshot: &snapshot,
            usage: &usage,
            signed_out: &signed_out,
            now,
        };
        let change = Candidate {
            pr: landed.pr,
            head: landed.head.clone(),
            ready_at: 0,
            class: landed.class,
            assessment: crate::Assessment {
                tier: 3,
                review_receipt: true,
                bar: None,
            },
            area: Default::default(),
            writers: landed.writers.clone(),
        };
        let facts = Change {
            labels: snapshot.labels.get(&task).cloned(),
            repo: KnownFact::Known(task.repo.clone()),
            authors: KnownFact::Known(landed.writers.iter().cloned().collect()),
            contributors: KnownFact::Known(landed.contributors.iter().cloned().collect()),
            signers: KnownFact::Known(landed.signers.iter().cloned().collect()),
            class: KnownFact::Known(landed.class.complexity.text()),
            risk: KnownFact::Known(landed.class.risk.text()),
            last_finding: KnownFact::Known(None),
        };
        let held = Held::No;
        let judgement = judge_held(Ok(doc), &facts, &[], &tuning, &held);
        let row = &*j.row;
        let mut stage_waits = BTreeMap::new();
        let mut allowance_wait = false;
        let pick = alternatives_for(
            doc,
            &facts,
            &[],
            &judgement,
            &held,
            |path, index, refuses| {
                let stage = &path.stage[index];
                let w = task.worker(&stage.role(index));
                let seat = w.seat();
                let key = seat.key()?;
                let b = pool.pick_reviewer_waiting(
                    &w,
                    landed.class.complexity,
                    &mut stage_waits,
                    &mut allowance_wait,
                    |b| {
                        let model = b.model.as_deref().ok_or("no reviewer model")?;
                        let family = pool.rules.family(model)?;
                        b.account.as_ref().ok_or("no reviewer account")?;
                        // Also where the stage would take the writer's family.
                        if landed.writers.contains(family) {
                            return Err(format!("{family} wrote the change"));
                        }
                        let effort = row.review_effort(&w, b, family, pool.snapshot, Basis::Offer);
                        let prospective = Row::prospective_receipt(&key, model, family, effort);
                        refuses(&prospective).map_or(Ok(()), Err)
                    },
                )?;
                let reason = format!(
                    "landed without a review: path {} stage {}",
                    path.id, stage.id
                );
                let mut ask = Intent::new(&change, "review", Some(seat), reason);
                ask.reviewer = Some((w, b));
                ask.needs_effort = Some(doc.rows().is_ok_and(|p| p.needs_effort(stage)));
                ask.stamp = Some(json!({"round":1}));
                ask.base = Some(landed.base.clone());
                ask.words = Some(landed.words.clone());
                Ok(ask)
            },
        );
        let (spent, waiting) = match &pick {
            Ok(_) => (BTreeSet::new(), BTreeMap::new()),
            Err(_) => (
                rules.spent(&usage, &signed_out, now),
                if allowance_wait {
                    stage_waits
                } else {
                    BTreeMap::new()
                },
            ),
        };
        let pick = pick.map(|ask| {
            let bind = ask.reviewer.as_ref().is_some_and(|(w, b)| {
                snapshot.workers.get(w).and_then(|h| h.current.as_ref()) != Some(b)
            });
            (ask, bind)
        });
        Ok(Plan {
            step,
            rules: rules_at.rules.clone(),
            revision,
            change,
            pick,
            spent,
            waiting,
        })
    }

    /// Save this step as the row's order, then send it. Gives why the bridge
    /// refused its bind, if it did.
    async fn order_landed(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        at: u64,
        (intent, bind): (Intent, bool),
        (revision, step): (Revision, &inputs::Step),
    ) -> Result<Result<(), String>> {
        if bind && let Some((w, b)) = &intent.reviewer {
            j.reserve(w, b)?;
        }
        let routing = &mut j.row.routing;
        let old = routing.review.take().filter(|o| o.sent).map(|o| o.id);
        let last = routing.landed.as_mut();
        let last = last.and_then(|l| l.unsent.take().or_else(|| l.asked.clone()));
        routing.review = Some(Order {
            id: format!(
                "review-{at}-{}-{}",
                rev.0,
                crate::review::scope(&j.row.task)
            ),
            trigger: at,
            trigger_origin: None,
            visit: at,
            visit_origin: None,
            intent,
            revision,
            supersedes: old.or(last),
            bind,
            sent: false,
            again: None,
            by: None,
        });
        *rev = j.save(hub, Some(*rev)).await?;
        self.send_landed(hub, j, rev, step, false).await
    }

    /// Send the row's order. With `retry`, it may be out already.
    async fn send_landed(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        step: &inputs::Step,
        retry: bool,
    ) -> Result<Result<(), String>> {
        let mut order = j.row.routing.review.clone().context("no review order")?;
        // A decision that is out stands. One that is not goes out only under
        // the rules that it was picked by.
        let rules = match self.kept.has_record(hub, &order.id).await? {
            true => hub.doc_get(RULES).await?.context("missing rules")?.revision,
            false => order.revision,
        };
        let done = Box::pin(self.deliver(hub, j, &order, rev, (rules, step), retry)).await?;
        let refused = match done {
            // Kept pending if the inbox holds escalations back.
            Delivery::Pending => return Ok(Ok(())),
            Delivery::Sent => {
                order.sent = true;
                let reviews = order.intent.action == "review";
                j.row.routing.review = Some(order);
                if reviews {
                    j.row.landed_out();
                }
                Ok(())
            }
            Delivery::Superseded => {
                self.retire_unsent(hub, j, rev).await?;
                let routing = &mut j.row.routing;
                if routing.landed.as_ref().is_some_and(|l| l.asked.is_none()) {
                    routing.drop_landed();
                }
                Err(String::new())
            }
            Delivery::Refused(why) => {
                let routing = &mut j.row.routing;
                if routing.landed.as_ref().is_some_and(|l| l.asked.is_some()) {
                    routing.review = None;
                    routing.waiting = None;
                    routing.blocked = None;
                } else {
                    // None was ever out, so the sender asks anew.
                    routing.drop_landed();
                }
                Err(why)
            }
        };
        *rev = j.save(hub, Some(*rev)).await?;
        Ok(refused)
    }

    /// Whether the unsent request of the row still is what the rules ask for.
    /// If not, its bind is settled and the row has no request. One that a question
    /// holds stays as it is.
    async fn still_due(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        at: u64,
    ) -> Result<Option<inputs::Step>> {
        let order = j.row.routing.review.clone().context("no review order")?;
        let landed = j.row.routing.landed.as_ref();
        if landed.is_some_and(|l| l.retired.as_ref() == Some(&order.id)) {
            self.retire_unsent(hub, j, rev).await?;
            return Ok(None);
        }
        if self.kept.has_record(hub, &order.id).await? {
            return Ok(Some(inputs::Step::Pick(BTreeSet::new())));
        }
        let Some(plan) = self.plan_now(hub, j, rev, at).await? else {
            return Ok(Some(inputs::Step::Pick(BTreeSet::new())));
        };
        let same = |(want, bind): (Intent, bool)| want == order.intent && (!bind || order.bind);
        if plan.pick.is_ok_and(same) {
            if order.revision != plan.revision {
                j.row.routing.review = Some(Order {
                    revision: plan.revision,
                    ..order
                });
                *rev = j.save(hub, Some(*rev)).await?;
            }
            return Ok(Some(plan.step));
        }
        self.retire_unsent(hub, j, rev).await?;
        Ok(None)
    }

    /// Take a request that is not out off the row, once its bind is written or
    /// void. Until then its reservation has to stand.
    async fn retire_unsent(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
    ) -> Result<()> {
        let Some(order) = j.row.routing.review.clone().filter(|o| !o.sent) else {
            return Ok(());
        };
        if let Some(landed) = &mut j.row.routing.landed
            && landed.retired.as_ref() != Some(&order.id)
        {
            landed.retired = Some(order.id.clone());
            *rev = j.save(hub, Some(*rev)).await?;
        }
        self.supplant(hub, j, &order).await?;
        let out = self.kept.has_record(hub, &order.id).await?;
        let routing = &mut j.row.routing;
        if let Some(landed) = &mut routing.landed {
            landed.retired = None;
            if out {
                landed.unsent = Some(order.id);
            }
        }
        routing.review = None;
        routing.waiting = None;
        routing.blocked = None;
        *rev = j.save(hub, Some(*rev)).await?;
        Ok(())
    }

    /// Take up the review of a landed change: finish a cut request, ask again
    /// after a turn that failed or ran out, or see that it is answered. Whether
    /// it still stands, so that the task does nothing else.
    pub(super) async fn landed_step(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        at: u64,
    ) -> Result<bool> {
        let Some(landed) = &j.row.routing.landed else {
            return Ok(false);
        };
        let task = j.row.task.clone();
        let order = j.row.routing.review.as_ref();
        let reviews = order.is_some_and(|o| o.intent.action == "review");
        let sent = order.is_some_and(|o| o.sent);
        // It was found to be out, or it was asked again.
        let last = landed.notes.last().map(|(seq, _)| *seq);
        if reviews && sent && last != Some(j.row.proofs.last_request()) {
            j.row.landed_out();
            *rev = j.save(hub, Some(*rev)).await?;
        }
        if j.row.landed_answered() || j.row.landed_refused() {
            self.retire_unsent(hub, j, rev).await?;
            j.row.routing.drop_landed();
            *rev = j.save(hub, Some(*rev)).await?;
            allowance::set(hub, &task, j.row.waits_for_usage()).await?;
            return Ok(false);
        }
        let unread = j.row.routing.unread(j.row.routing.review.as_ref());
        if (reviews && sent && !unread) || j.row.held {
            return Ok(true);
        }
        let due = if reviews && !sent {
            self.still_due(hub, j, rev, at).await?
        } else {
            None
        };
        let done = if let Some(step) = due {
            if self.held_now(hub, j, rev, at).await? {
                return Ok(true);
            }
            self.send_landed(hub, j, rev, &step, true).await?
        } else {
            let Some(plan) = self.plan_now(hub, j, rev, at).await? else {
                return Ok(true);
            };
            let landed = j.row.routing.landed.as_ref();
            let none_out = landed.is_some_and(|l| l.asked.is_none());
            match plan.pick {
                Ok(pick) => {
                    self.order_landed(hub, j, rev, at, pick, (plan.revision, &plan.step))
                        .await?
                }
                Err(_) if none_out => {
                    // None was ever out, so the sender asks anew.
                    j.row.routing.drop_landed();
                    *rev = j.save(hub, Some(*rev)).await?;
                    allowance::set(hub, &task, j.row.waits_for_usage()).await?;
                    return Ok(false);
                }
                Err(why) => {
                    let bytes = self.tuning.get().escalation_bytes;
                    let want = Intent::refused(&plan.change, &plan.rules, why, bytes);
                    let waiting = if matches!(want.waits, Some(For::Room | For::Allowance)) {
                        plan.waiting
                    } else {
                        BTreeMap::new()
                    };
                    let new = j.row.routing.await_usage(at, plan.spent, waiting);
                    let old = j.row.routing.review.as_ref();
                    let old = old.filter(|o| o.matches(&want, Some(plan.revision)));
                    let done = match old.map(|o| o.sent) {
                        // It is on record.
                        Some(true) => {
                            if new {
                                *rev = j.save(hub, Some(*rev)).await?;
                            }
                            Ok(())
                        }
                        Some(false) => {
                            // A published decision includes the rules revision.
                            if let Some(old) = &mut j.row.routing.review
                                && old.revision != plan.revision
                                && !self.kept.has_record(hub, &old.id).await?
                            {
                                old.revision = plan.revision;
                            }
                            *rev = j.save(hub, Some(*rev)).await?;
                            self.send_landed(hub, j, rev, &plan.step, true).await?
                        }
                        None => {
                            let want = (want, false);
                            self.order_landed(hub, j, rev, at, want, (plan.revision, &plan.step))
                                .await?
                        }
                    };
                    allowance::set(hub, &task, j.row.waits_for_usage()).await?;
                    done
                }
            }
        };
        let stands = j.row.routing.landed.is_some();
        if let Err(why) = done
            && stands
            && (why == LATE || why.is_empty())
        {
            // No later event tries this again. The next delivery makes a new pick.
            bail!("the bind was not taken in time: trying again");
        }
        Ok(stands)
    }
}
