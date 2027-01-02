//! Join a bridge-stamped Ready to a same-repository PR. The worker's binding
//! says who may send it, and the repository's row what it may change. The task
//! owns the branch. The forge assigns the PR number. A SHA proves neither.
use super::{Delivery, ForgejoForge, Ingress, Settings, record, sync};
use crate::fact::{Binding, ForgeFact, digest, exact_commit};
use axum::http::StatusCode;
use hgl_ai_kit::{
    About, Doc, Handled, Hub, Message, Revision, Time,
    hub::{EVENTS, Seat, is_host, is_repo, new_id},
    redact::redact,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};

mod branch;
mod claims;
pub(super) mod closing;
mod life;
mod provider;
mod queue;
mod refusals;
mod refused;
mod rows;
mod said;
mod unproved;
mod worker;
pub(super) use claims::Claims;
pub(super) use queue::{Held, Queues, checks, handle, held_key, leased, workers};
pub use refusals::Figures;
pub(super) use refusals::Refusals;
use refused::{Cause, Refusal, To};
pub use rows::Row;
pub(super) use rows::{Rows, valid};
use worker::{Begun, Life, Standing};

pub(super) const SUBJECT: &str = "evt.roles.ready";

/// One attempt at a time for each task.
#[derive(Default)]
pub(super) struct Turns(std::sync::Mutex<BTreeMap<String, Weak<tokio::sync::Mutex<()>>>>);

impl Turns {
    pub(super) async fn of(&self, task: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let turn = {
            let mut turns = self.0.lock().unwrap_or_else(|e| e.into_inner());
            turns.retain(|_, turn| turn.strong_count() > 0);
            let running = turns.get(task).and_then(Weak::upgrade);
            running.unwrap_or_else(|| {
                let turn = Arc::default();
                turns.insert(task.to_owned(), Arc::downgrade(&turn));
                turn
            })
        };
        turn.lock_owned().await
    }
}

fn branch_ok(branch: &str) -> bool {
    !branch.starts_with('-')
        && !branch.starts_with("refs/")
        && !branch.contains("..")
        && !branch.ends_with('.')
        && branch.len() <= 255
        && branch.split('/').all(|s| {
            !s.is_empty()
                && !s.starts_with('.')
                && !s.ends_with(".lock")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

fn clean_path(path: &str) -> bool {
    !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

#[derive(Serialize, Deserialize)]
struct Intent {
    repository: String,
    issue: u64,
    branch: String,
    base: String,
    writer_id: u64,
    marker: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closing_edit: Option<closing::Edit>,
    /// Of the parts with the author's words.
    #[serde(default, skip_serializing_if = "said::Numbers::none")]
    numbers: said::Numbers,
    // A missing flag (including an older claim) is uncertain. Only the
    // claimant can restore it, with proof that no PR was created.
    #[serde(default)]
    unsent: bool,
    // Reset and refusal commit together. A failed acknowledgement or
    // FIFO advance can replay a delivery after a different Ready ran.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    refused: BTreeSet<String>,
    /// Why, for each of them since this is saved.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    reasons: BTreeMap<String, Refusal>,
    // A 201 supplies a constraint, not yet a verified binding.
    #[serde(default)]
    created: Option<u64>,
    /// Proved by the marker during reopening, before a binding is published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovered: Option<u64>,
    pr: Option<u64>,
    // Only a matching 201 corroborates the ref checked before POST.
    // Older claims saved just the preflight tip under create_head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmed_head: Option<String>,
    // A 201 at the base has no opening pull_push. Its ref action can
    // be queued behind creation and must not consume the next push.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    empty_opening: Option<String>,
    // Exact refs seen before an uncertain POST could be reconciled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tips: Vec<String>,
    /// Which of `tips` only the answer to the create gave: it is of the number there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    told: Option<usize>,
    /// For each time that the create was sent again: how many of `tips` were seen
    /// before. The pull request's marker says which create made it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    starts: Vec<usize>,
    /// When the create was last begun. None also in a claim from before this was saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sent: Option<Time>,
    /// Confirmed time of HTTP dispatch, or recovery anchor when dispatch was uncertain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dispatched_at: Option<Time>,
    /// The rejection of a create that was sent again, until the forge shows whether
    /// the one before it made the pull request. Nothing is sent until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rejected: Option<Rejected>,
    /// The task's life that it is of, as the bridge's record has it; 0 for the first.
    #[serde(default, skip_serializing_if = "is_first")]
    life: u64,
    /// By role, the workers of the life that it is of, where the bind that began it named
    /// no place: the one that began it, and each other once a Ready of it is published.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    begun: BTreeMap<String, Begun>,
    /// By the worker's role, [`Life::opening`] as last read. It says nothing of the life
    /// that the claim is of.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    since: BTreeMap<String, Begun>,
    /// The Ready that takes an open pull request into a later life, or its worker into the
    /// claim's. It does so only if it is published, which its receipt says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    passing: Option<Passing>,
    /// The verified pull requests of the lives before, oldest first. Each was closed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    past: Vec<Past>,
}

#[derive(Serialize, Deserialize)]
struct Rejected {
    /// The Ready's id.
    ready: String,
    refusal: Refusal,
}

#[derive(PartialEq, Serialize, Deserialize)]
struct Passing {
    /// Its id.
    ready: String,
    /// The claim's, once it has passed.
    life: u64,
    begun: BTreeMap<String, Begun>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Past {
    pr: u64,
    /// As the claim's: it can have closed before anything else on the hub had it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    empty_opening: Option<String>,
}

fn is_first(life: &u64) -> bool {
    *life == 0
}

impl Intent {
    async fn restore(&mut self, hub: &dyn Hub, key: &str, claim: Revision) -> Result<()> {
        self.unsent = true;
        self.sent = None;
        self.dispatched_at = None;
        self.settle(hub, key, claim).await?;
        Ok(())
    }

    // A later delivery cannot reconstruct the proof of non-creation.
    // Retry an interrupted reset only at the original claim revision.
    async fn settle(&self, hub: &dyn Hub, key: &str, claim: Revision) -> Result<Revision> {
        let reset = json!(self);
        loop {
            match hub.doc_update(key, reset.clone(), claim).await {
                Ok(revision) => return Ok(revision),
                Err(e) if super::read::transient_lookup(&e) => super::read::backoff(hub).await,
                Err(hgl_ai_kit::HubError::Conflict { .. }) => {
                    // A lost acknowledgement can hide a committed reset.
                    // Verify the entire binding without taking a newer revision.
                    let current = lookup(hub, key).await?.ok_or_else(hub_away)?;
                    if current.revision > claim && current.value == reset {
                        return Ok(current.revision);
                    }
                    return Err(hub_away());
                }
                Err(_) => return Err(hub_away()),
            }
        }
    }

    fn is_active(&self) -> bool {
        !self.unsent || self.pr.is_some() || self.created.is_some()
    }

    fn is_lost(&self) -> bool {
        !self.unsent && self.pr.or(self.created).is_none()
    }

    /// The verified pull requests of the task, in all its lives.
    fn prs(&self) -> impl Iterator<Item = u64> + '_ {
        self.past.iter().map(|past| past.pr).chain(self.pr)
    }

    /// The cursor of each of [`Self::prs`].
    fn keys(&self, repo: &str) -> Vec<String> {
        self.prs().map(|pr| record::key(repo, pr)).collect()
    }

    /// Keeps the place of what opened the worker's life: the hub drops the decision in
    /// time. True if it is new.
    fn learn(&mut self, life: &Life, worker: &str) -> bool {
        life.opening
            .is_some_and(|opening| self.since.insert(worker.to_owned(), opening) != Some(opening))
    }

    fn adopt(&mut self, life: &Life, worker: &str) {
        self.learn(life, worker);
        self.passing = Some(self.passing("", life, worker));
        self.pass();
    }

    /// What this Ready of a later life makes of it, if it is published.
    fn passing(&self, ready: &str, life: &Life, worker: &str) -> Passing {
        // Also a worker with no life before begins one after a life with no place.
        let unnamed = life.unnamed || (self.life == life.place && !self.begun.is_empty());
        let begun = life.opening.filter(|_| unnamed);
        Passing {
            ready: ready.to_owned(),
            life: life.place,
            begun: begun.map(|b| (worker.to_owned(), b)).into_iter().collect(),
        }
    }

    /// What this Ready of the claim's own life makes of it, if it is published. None: the
    /// claim has the worker, or does not go by its workers.
    fn joining(&self, ready: &str, life: &Life, worker: &str) -> Option<Passing> {
        if self.begun.is_empty() || self.begun.contains_key(worker) {
            return None;
        }
        let mut begun = self.begun.clone();
        begun.insert(worker.to_owned(), life.opening?);
        Some(Passing {
            ready: ready.to_owned(),
            life: self.life,
            begun,
        })
    }

    fn pass(&mut self) {
        if let Some(passing) = self.passing.take() {
            (self.life, self.begun) = (passing.life, passing.begun);
        }
    }

    /// The saved rejection stands: its Ready is refused.
    fn refuse_rejected(&mut self) -> Option<Rejected> {
        let Rejected { ready, refusal } = self.rejected.take()?;
        self.refused.insert(ready.clone());
        self.reasons.insert(ready.clone(), refusal.clone());
        Some(Rejected { ready, refusal })
    }

    /// Of the create that is sent now, with the Ready's closing block if it names one and
    /// its author's words. The landing closes the task's issue if the pull request still
    /// says so then.
    fn body(&self, closing: Option<&str>, said: Option<&str>) -> String {
        let generated = self.text("Closes", self.starts.len());
        let (block, marker) = generated.split_once("\n\n").unwrap_or_default();
        let block = closing.map_or_else(|| format!("{block}\n\n"), str::to_owned);
        let after = format!("\n\n{marker}");
        match said.and_then(|said| self.part(said::FIRST, said, &block, &after)) {
            Some(part) => format!("{block}{part}{after}"),
            None => format!("{block}{marker}"),
        }
    }

    fn text(&self, verb: &str, again: usize) -> String {
        let Self { issue, marker, .. } = self;
        let again = match again {
            0 => String::new(),
            n => format!("-{n}"),
        };
        format!("{verb} #{issue}\n\n<!-- forge-task-{marker}{again} -->")
    }

    /// Which create wrote this: 0 for the first, then one for each of `starts`.
    /// Also as it was made before #3695.
    fn create_of(&self, body: &serde_json::Value) -> Option<usize> {
        if *body == self.text("Refs", 0) {
            return Some(0);
        }
        (0..=self.starts.len()).find(|&n| {
            let generated = self.text("Closes", n);
            if *body == generated {
                return true;
            }
            self.closing_edit.is_some()
                && body.as_str().is_some_and(|body| {
                    let marker = generated.lines().last().unwrap_or_default();
                    body.lines().any(|line| line == marker)
                })
        })
    }

    /// Adds the branch's tip, as the forge has it now. False if the claim has it already.
    fn see(&mut self, tip: String) -> bool {
        if self.tips_since(self.starts.len()).last() != Some(&tip) {
            self.tips.push(tip);
            return true;
        }
        let told = self.told.is_some_and(|told| told + 1 == self.tips.len());
        if told {
            self.told = None;
        }
        told
    }

    /// The answer to the create was of another pull request.
    fn forget_told(&mut self) {
        if let Some(told) = self.told.take().filter(|told| *told < self.tips.len()) {
            self.tips.remove(told);
        }
    }

    /// The tips seen since that create was sent.
    fn tips_since(&self, create: usize) -> &[String] {
        let start = create.checked_sub(1).and_then(|n| self.starts.get(n));
        let start = start.copied().unwrap_or(0);
        self.tips.get(start..).unwrap_or_default()
    }

    async fn replay_tips(
        &self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
        pr: u64,
        pull: &serde_json::Value,
    ) -> std::result::Result<(), StatusCode> {
        record::begin_claim(
            hub,
            repo,
            pr,
            pull,
            self.confirmed_head.as_deref(),
            self.empty_opening.as_deref(),
        )
        .await?;
        // The branch was at the earlier ones before the pull request was there.
        let create = self.create_of(&pull["body"]).unwrap_or(0);
        for (index, head) in self.tips_since(create).iter().enumerate() {
            let observation = record::Observation::Claim { head, index };
            record::observe_cursor(hub, repo, pr, observation).await?;
        }
        Ok(())
    }
}

struct Ready<'a> {
    work: &'a Work,
    row: &'a Row,
    repo: &'a ForgejoForge,
    base: &'a str,
    /// Of [`Figures`].
    quoted: usize,
    /// Of `[forge.write]`.
    settle_s: u32,
    /// The pull requests of the task's ended lives. A closed one of them is not looked at.
    past: Vec<u64>,
    /// Keep the ended claim through the last check before replacing it.
    previous: Option<Box<life::Recovery<'a>>>,
}

struct Tracking<'a> {
    hub: &'a dyn Hub,
    pr: u64,
    verified_open: bool,
}

// Refused inputs are permanent. Transport, publication and ambiguous
// mutation outcomes are retried from a durable queue for this task.
type Result<T> = std::result::Result<T, Stop>;

/// Why an attempt went no further.
#[derive(Debug)]
pub(super) enum Stop {
    Refused(Refusal),
    /// Refused with no event: it is no valid Ready, its id is another one's, or
    /// the operator who gave it again has the answer.
    Unpublished(String),
    Stuck(String),
}

impl Stop {
    fn unpublished(self) -> Self {
        match self {
            Self::Refused(refusal) => Self::Unpublished(refusal.line),
            other => other,
        }
    }

    pub(super) fn why(self) -> String {
        match self {
            Self::Refused(refusal) => refusal.line,
            Self::Unpublished(why) | Self::Stuck(why) => why,
        }
    }
}

impl From<Stop> for Handled {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Refused(refusal) => Self::Refused(refusal.line),
            Stop::Unpublished(why) => Self::Refused(why),
            Stop::Stuck(why) => Self::Stuck(why),
        }
    }
}

/// The Ready waits and is tried again. `why` says for what.
fn retry(why: impl std::fmt::Display) -> Stop {
    Stop::Stuck(format!("could not confirm the Ready: {why}"))
}

fn sent_again(reason: Stop) -> Stop {
    retry(format_args!(
        "the creation of the pull request was sent again: {}",
        reason.why()
    ))
}

fn hub_away() -> Stop {
    retry("a record on the hub could not be read or written")
}

/// Where only the hub's saved records of the pull request are read or finished.
fn unfinished(status: StatusCode) -> Stop {
    match status {
        StatusCode::LOCKED => retry("an unskip of the pull request has yet to finish"),
        _ => hub_away(),
    }
}

/// `what` names the read of the forge.
fn unread(what: &str) -> Stop {
    retry(format_args!("the forge gave no usable answer on {what}"))
}

/// As [`unread`], where the read also saves what it saw, or follows `branch` in
/// the activity feed.
fn failed(status: StatusCode, what: &str, branch: &str) -> Stop {
    match status {
        sync::NO_PUSH => retry(format_args!(
            "the repository's activity feed has no push of branch {branch}, back to the start of its task. \
             The adaptor's user may not be allowed to see the pusher's activity: an account that is \
             `private` or hides its activity is left out. Set it to `limited`, or let it show its activity"
        )),
        StatusCode::LOCKED
        | StatusCode::SERVICE_UNAVAILABLE
        | StatusCode::INTERNAL_SERVER_ERROR => unfinished(status),
        _ => unread(what),
    }
}

/// The forge can still show the push late, so the Ready waits.
fn holed(hole: &sync::Hole, branch: &str) -> Stop {
    let sync::Hole {
        before,
        missing,
        after,
    } = hole;
    retry(format_args!(
        "the repository's activity feed has no push of branch {branch} to commit {missing}, though \
         the branch was at it: the recorded push before it is to {before}, and the next one goes \
         from {missing} to {after}. The head cannot be confirmed until the forge shows that push"
    ))
}

/// `why` says what is wrong and what to do. Text from the forge or a note is
/// [`shown`] in it.
fn refuse(cause: Cause, why: impl Into<String>) -> Stop {
    Stop::Refused(Refusal::new(cause, why.into()))
}
fn reject(why: &str) -> Stop {
    Stop::Unpublished(why.into())
}

/// Text of another in a log line or a health check: at most `quoted` characters
/// of it ([`Figures`]), and no control character. A checked branch or repository
/// needs neither.
fn shown(text: &str, quoted: usize) -> String {
    // Masked first: a secret that is cut in two would not be known as one.
    let text = redact(text);
    let mut line = text.chars().take(quoted).collect::<String>();
    if line.len() < text.len() {
        line.push('…');
    }
    line.escape_debug().to_string()
}

/// Who sends a Ready: the role, and the role of its worker seat.
const SENDERS: [(&str, &str); 2] = [("implementor", IMPL), ("pin-updater", "pin")];
const IMPL: &str = "impl";

/// Its host, and the role of the worker seat that it must come from.
fn check(msg: &Message, quoted: usize) -> Result<(&str, &'static str)> {
    let headline = msg.body["headline"].as_str();
    if msg.env.kind != SUBJECT
        || msg.env.v != 1
        || !crate::schema::accepts("evt.roles.ready.v1", &msg.body)
        || headline.is_some_and(|s| s.contains(char::is_control))
    {
        return Err(reject("the message is no valid evt.roles.ready.v1"));
    }
    // Compatibility with v1 examples. Authorship never grants ownership.
    if let Some(row) = msg.body.get("ready_authors") {
        let wrong = || reject("the Ready's ready_authors are not of its task");
        let about = msg.env.about.as_ref().ok_or_else(wrong)?;
        if row["task"]["repo"].as_str() != about.repo.as_deref()
            || row["task"]["issue"].as_u64() != about.issue
        {
            return Err(wrong());
        }
    }
    let host = msg.env.sender.strip_prefix("bridge.");
    let Some(host) = host.filter(|host| is_host(host)) else {
        return Err(refuse(Cause::Unbound, "the Ready is not from a bridge"));
    };
    let role = msg.env.role.as_deref();
    let Some((_, worker)) = SENDERS.into_iter().find(|(from, _)| role == Some(*from)) else {
        return Err(refuse(
            Cause::Unbound,
            "the Ready is not from an implementor or a pin updater",
        ));
    };
    if let Some(branch) = msg.body["branch"].as_str()
        && !branch_ok(branch)
    {
        return Err(refuse(
            Cause::Branch,
            format!(
                "{} is no branch name that the adaptor takes: use letters, digits, `.`, `_`, `-` and `/`",
                shown(branch, quoted)
            ),
        ));
    }
    Ok((host, worker))
}

// Keep only checked routing fields. A queued Ready must never go to another
// branch, writer, main branch or forge than the ones it came for. Its worker's
// binding and the row's scopes are read again at each attempt.
#[derive(Serialize, Deserialize)]
struct Work {
    repo: String,
    issue: u64,
    /// Whose bridge sent it.
    host: String,
    /// The role of the worker seat that sent it. One queued before pin updaters
    /// sent any has none.
    #[serde(default = "implementor")]
    worker: String,
    branch: String,
    assignment: String,
    id: String,
    head: String,
    pr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closing: Option<Vec<String>>,
    /// What its author wrote ([`said::of`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    said: Option<String>,
    /// Its place in EVT. One queued before this was saved has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    place: Option<u64>,
}

fn implementor() -> String {
    IMPL.into()
}

impl Work {
    fn task(&self) -> String {
        format!("{}#{}", self.repo, self.issue)
    }

    fn about(&self) -> About {
        About {
            repo: Some(self.repo.clone()),
            issue: Some(self.issue),
            head: Some(self.head.clone()),
            pr: self.pr,
            ..Default::default()
        }
    }
}

fn forge_of<'a>(ingress: &'a Ingress, repo: &str) -> Option<&'a ForgejoForge> {
    ingress.repos.values().find(|r| r.repo == repo)
}

/// Without a row here the repository is another's to write, as for a Ready.
pub(super) fn ours<'a>(ingress: &'a Ingress, repo: &str) -> Option<(&'a ForgejoForge, u64)> {
    let row = ingress.rows.of(repo)?;
    let forge = forge_of(ingress, repo)?;
    Some((forge, row.writer_id))
}

fn assignment_id(ingress: &Ingress, work: &Work, writer_id: u64) -> String {
    let target = forge_of(ingress, &work.repo).map(|r| (&r.api_base, &r.owner));
    let task = (&work.repo, work.issue, &work.branch);
    digest(&(task, writer_id, &ingress.main_branch, target))
}

/// The task that a message names, for the health check.
fn task_of(msg: &Message, quoted: usize) -> String {
    let about = msg.env.about.as_ref();
    let repo = about.and_then(|about| about.repo.as_deref());
    let issue = about.and_then(|about| about.issue);
    match (repo, issue) {
        (Some(repo), Some(issue)) => format!("{}#{issue}", shown(repo, quoted)),
        _ => format!("Ready {} without a task", shown(&msg.env.id, quoted)),
    }
}

/// What the event of a refused Ready is about. None: its task or its head cannot
/// be read, so there is nothing to publish under.
fn about_of(msg: &Message) -> Option<About> {
    let about = msg.env.about.as_ref()?;
    Some(About {
        repo: Some(about.repo.clone().filter(|repo| is_repo(repo))?),
        issue: Some(about.issue.filter(|&issue| issue > 0)?),
        head: Some(about.head.clone().filter(|head| exact_commit(head))?),
        pr: about.pr.filter(|&pr| pr > 0),
        ..Default::default()
    })
}

async fn checked(
    ingress: &Ingress,
    hub: &dyn Hub,
    msg: &Message,
    attempt: Attempt,
) -> Result<Work> {
    let quoted = ingress.refusals.quoted();
    let (host, sender) = check(msg, quoted)?;
    let nameless = || reject("the Ready does not name its repository, issue and full head");
    let about = msg.env.about.as_ref().ok_or_else(nameless)?;
    let repo = about.repo.as_ref().ok_or_else(nameless)?;
    let issue = about.issue.filter(|&i| i > 0).ok_or_else(nameless)?;
    let head = about.head.as_deref().filter(|s| exact_commit(s));
    let head = head.ok_or_else(nameless)?;
    if ingress.rows.followed().has(repo) {
        return Err(refuse(
            Cause::NotServed,
            format!(
                "v3 only follows {}, by the landing settings: no Ready is taken there",
                shown(repo, quoted)
            ),
        ));
    }
    let Some(row) = ingress.rows.of(repo) else {
        return Err(refuse(
            Cause::NotServed,
            format!(
                "{} has no [[forge.ready]] row in the forge adaptor's settings: add one",
                shown(repo, quoted)
            ),
        ));
    };
    if forge_of(ingress, repo).is_none() {
        return Err(refuse(
            Cause::NotServed,
            format!(
                "the forge adaptor was started without {}: start it again",
                shown(repo, quoted)
            ),
        ));
    }
    let worker = msg.env.seat_parts.as_ref().map(|parts| &parts.seat);
    if !matches!(worker, Some(Seat::Worker { role, repo: of, issue: task })
        if role == sender && of == repo && *task == issue)
    {
        return Err(refuse(
            Cause::Unbound,
            format!(
                "the Ready's seat_parts do not name {sender}-{}#{issue}, the task's worker",
                shown(repo, quoted)
            ),
        ));
    }
    if about.pr.is_some_and(|pr| pr == 0 || pr == issue) {
        return Err(refuse(
            Cause::Branch,
            "the Ready names no valid pull request",
        ));
    }
    // Roles checked the branch on the forge. An older one can leave it out.
    let branch = match msg.body["branch"].as_str() {
        Some(branch) => branch.to_owned(),
        None => {
            let saved = read_doc(hub, &binding_key(repo, issue), attempt).await?;
            let claim = saved.map(|doc| serde_json::from_value::<Intent>(doc.value));
            let claim = claim.transpose().map_err(|_| hub_away())?;
            let none = || {
                refuse(
                    Cause::Branch,
                    "the Ready names no branch, and the task has none yet: name it",
                )
            };
            claim.ok_or_else(none)?.branch
        }
    };
    if branch == ingress.main_branch {
        return Err(refuse(
            Cause::Branch,
            format!(
                "branch {} is the main branch: push the work to a branch of the task",
                branch
            ),
        ));
    }
    let text = msg.body["text"].as_str().unwrap_or_default();
    let mut work = Work {
        repo: repo.clone(),
        issue,
        host: host.to_owned(),
        worker: sender.to_owned(),
        branch,
        assignment: String::new(),
        id: msg.env.id.clone(),
        head: head.to_owned(),
        pr: about.pr,
        closing: closing::lines(text, issue),
        // A pin updater writes nothing.
        said: (sender == IMPL)
            .then(|| said::of(&msg.body, head, issue))
            .flatten(),
        place: (msg.place.stream == EVENTS).then_some(msg.place.seq),
    };
    work.assignment = assignment_id(ingress, &work, row.writer_id);
    Ok(work)
}

fn other_pr(own: u64, named: u64) -> Stop {
    refuse(
        Cause::Branch,
        format!(
            "the task's pull request is #{own}, not #{named}: send a Ready that names it, or none"
        ),
    )
}

fn own_number(issue: u64) -> Stop {
    refuse(
        Cause::Branch,
        format!("the forge gave issue #{issue} as the pull request: repair the forge"),
    )
}

fn publication_error(status: StatusCode, branch: &str) -> Stop {
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        refuse(
            Cause::Comparison,
            "whole Ready comparison exceeds the event limit: split the change",
        )
    } else {
        failed(status, "the pull request's present state", branch)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Attempt {
    Delivery,
    Unskip,
}

impl Attempt {
    fn request(self, id: &str) -> String {
        match self {
            Self::Delivery => format!("ready:{id}"),
            Self::Unskip => record::unskip_request(id),
        }
    }

    /// The Ready whose unskip this is: the kit's lease is for that one only.
    fn leased(self, id: &str) -> Option<&str> {
        (self == Self::Unskip).then_some(id)
    }
}

// The kit treats an error returned by an unskip as a final refusal.
// Keep the lease while identifying the delivery and any committed batch.
// The kit cancels the handler if its fenced hub loses that lease.
async fn lookup(hub: &dyn Hub, key: &str) -> Result<Option<Doc>> {
    loop {
        match hub.doc_get(key).await {
            Ok(doc) => return Ok(doc),
            Err(e) if super::read::transient_lookup(&e) => super::read::backoff(hub).await,
            Err(_) => return Err(hub_away()),
        }
    }
}

/// An ordinary delivery goes back to its queue or the kit if the hub is away.
async fn read_doc(hub: &dyn Hub, key: &str, attempt: Attempt) -> Result<Option<Doc>> {
    match attempt {
        Attempt::Unskip => lookup(hub, key).await,
        Attempt::Delivery => hub
            .doc_get(key)
            .await
            .map_err(|_| Stop::Stuck("the hub could not be read".into())),
    }
}

const BINDINGS: &str = "doc.forge.binding.";

fn binding_key(repo: &str, issue: u64) -> String {
    format!("{BINDINGS}{}", digest(&(repo, issue)))
}

/// Every verified binding: the repository's full name, the pull request and its
/// issue. Also one of an ended life, or whose assignment has left the settings.
pub(super) async fn bindings(hub: &dyn Hub) -> crate::Result<Vec<(String, u64, u64)>> {
    let claims = claims::saved(hub).await?;
    let bound = claims.iter().flat_map(|(_, intent)| {
        let row = move |pr| (intent.repository.clone(), pr, intent.issue);
        intent.prs().map(row)
    });
    Ok(bound.collect())
}

pub(super) async fn indexed(ingress: &Ingress) -> crate::Result<Vec<(String, u64, u64)>> {
    if let Some(bound) = ingress.claims.bindings() {
        return Ok(bound);
    }
    // Risk can load independently. Only Ready starts tracking claimed branches.
    bindings(ingress.hub.as_ref()).await
}

pub(super) async fn bound_issue(
    ingress: &Ingress,
    hub: &dyn Hub,
    repo: &ForgejoForge,
    pr: u64,
) -> crate::Result<Option<u64>> {
    let full = repo.full(&repo.repo);
    let issue = match ingress.claims.issue(full.clone(), pr) {
        Some(issue) => issue,
        None => bindings(hub)
            .await?
            .into_iter()
            .find(|b| b.0 == full && b.1 == pr)
            .map(|b| b.2),
    };
    let Some(issue) = issue else { return Ok(None) };
    let verified = is_bound(hub, repo, pr, issue)
        .await
        .map_err(|_| crate::invalid("cannot verify landing binding"))?;
    Ok(verified.then_some(issue))
}

/// Before the first event: the tasks in hand and their queued Readies.
pub(super) async fn load(ingress: &Ingress) -> crate::Result<()> {
    claims::load(ingress).await?;
    queue::load(ingress).await
}

/// Whether the saved binding of this issue is verified, and with this pull request.
pub(super) async fn is_bound(
    hub: &dyn Hub,
    repo: &ForgejoForge,
    pr: u64,
    issue: u64,
) -> std::result::Result<bool, hgl_ai_kit::HubError> {
    let key = binding_key(&repo.repo, issue);
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok(false);
    };
    let intent = serde_json::from_value::<Intent>(doc.value)
        .map_err(|_| hgl_ai_kit::HubError::Invalid(format!("invalid task binding {key}")))?;
    Ok(intent.repository == repo.full(&repo.repo)
        && intent.issue == issue
        && intent.prs().any(|own| own == pr))
}

// Publication commits after the PR binding. Use the original task only
// to locate its cursor, and finish only this leased message's batch.
// No live assignment or provider read is required to replay saved facts.
async fn resume_unskip(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Result<bool> {
    let nameless = || reject("the Ready does not name its task");
    let about = msg.env.about.as_ref().ok_or_else(nameless)?;
    let repo = about.repo.as_deref().ok_or_else(nameless)?;
    let issue = about.issue.ok_or_else(nameless)?;
    let Some(saved) = lookup(hub, &binding_key(repo, issue)).await? else {
        return Ok(false);
    };
    let intent: Intent = serde_json::from_value(saved.value).map_err(|_| hub_away())?;
    // The ordinary delivery can commit before the deferral write fails.
    // Either attempt may already have a receipt, including after startup.
    let keys = intent.keys(repo);
    let keys = keys.iter().map(String::as_str).collect::<Vec<_>>();
    for pending in &keys {
        for attempt in [Attempt::Unskip, Attempt::Delivery] {
            if ingress
                .finish_request_in(hub, pending, &keys, &attempt.request(&msg.env.id))
                .await
                .map_err(unfinished)?
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

async fn apply(
    ingress: &Ingress,
    hub: &dyn Hub,
    work: &Work,
    attempt: Attempt,
    held: Option<&mut queue::Held<'_>>,
) -> Result<()> {
    let mut proving = false;
    let outcome = match refused::earlier(hub, &work.id, attempt).await {
        Ok(()) => publish(ingress, hub, work, attempt, held, &mut proving).await,
        refused => refused,
    };
    if matches!(outcome, Err(Stop::Stuck(_))) && !proving {
        unproved::away(hub, work).await;
    }
    if let Err(stop) = outcome {
        let task = Some((work.repo.as_str(), work.issue));
        unless_published(ingress, hub, task, &work.id, stop, attempt).await?;
    }
    ingress.refusals.taken(&work.task());
    Ok(())
}

/// A Ready that is published asks for nothing more, so a repeat of it is done and
/// not refused, whatever has changed since: the settings, or its task has ended.
async fn unless_published(
    ingress: &Ingress,
    hub: &dyn Hub,
    task: Option<(&str, u64)>,
    id: &str,
    stop: Stop,
    attempt: Attempt,
) -> Result<()> {
    if let Stop::Refused(_) = &stop
        && let Some((repo, issue)) = task
        && is_published(ingress, hub, repo, issue, id, attempt).await?
    {
        return Ok(());
    }
    Err(stop)
}

/// The task that a message names.
fn named(msg: &Message) -> Option<(&str, u64)> {
    let about = msg.env.about.as_ref()?;
    Some((about.repo.as_deref()?, about.issue?))
}

async fn is_published(
    ingress: &Ingress,
    hub: &dyn Hub,
    repo: &str,
    issue: u64,
    id: &str,
    attempt: Attempt,
) -> Result<bool> {
    let saved = hub.doc_get(&binding_key(repo, issue)).await;
    let Some(doc) = saved.map_err(|_| hub_away())? else {
        return Ok(false);
    };
    let intent: Intent = serde_json::from_value(doc.value).map_err(|_| hub_away())?;
    is_passed(ingress, hub, repo, &intent, id, attempt.leased(id)).await
}

/// Whether this Ready is published for a pull request of the claim. `leased`: the one
/// whose unskip the caller is. Another's unfinished batch is waited for.
async fn is_passed(
    ingress: &Ingress,
    hub: &dyn Hub,
    repo: &str,
    intent: &Intent,
    id: &str,
    leased: Option<&str>,
) -> Result<bool> {
    let keys = intent.keys(repo);
    let keys = keys.iter().map(String::as_str).collect::<Vec<_>>();
    for pending in &keys {
        let _guard = ingress.lock(pending).await;
        for attempt in [Attempt::Delivery, Attempt::Unskip] {
            let request = attempt.request(id);
            let done = if attempt == Attempt::Unskip && leased != Some(id) {
                record::recorded_unskip(hub, pending, &keys, &request).await
            } else {
                record::completed_in(hub, &ingress.docs, pending, &keys, &request).await
            };
            if done.map_err(unfinished)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

async fn publish(
    ingress: &Ingress,
    hub: &dyn Hub,
    work: &Work,
    attempt: Attempt,
    mut held: Option<&mut queue::Held<'_>>,
    // Whether it comes as far as the proof of the head.
    proving: &mut bool,
) -> Result<()> {
    let name = &work.repo;
    let issue = work.issue;
    let head = work.head.as_str();
    let key = binding_key(name, issue);
    let _task = ingress.turns.of(&key).await;
    // A Ready whose row has left the settings has no authority to go on. It
    // waits for the row or a skip, as does one whose repository is only followed now.
    // One that is published already is done.
    let (Some(row), Some(repo)) = (ingress.rows.of(name), forge_of(ingress, name)) else {
        if is_published(ingress, hub, name, issue, &work.id, attempt).await? {
            return Ok(());
        }
        let followed = ingress.rows.followed().has(name);
        let why = if followed {
            queue::FOLLOWED
        } else {
            queue::NO_ROW
        };
        return Err(Stop::Stuck(why.into()));
    };
    if work.assignment != assignment_id(ingress, work, row.writer_id) {
        return Err(refuse(
            Cause::NotServed,
            "the writer, the main branch or the forge in the settings changed after the Ready came: send a new Ready",
        ));
    }
    let mut ready = Ready {
        work,
        row: &row,
        repo,
        base: &ingress.main_branch,
        quoted: ingress.refusals.quoted(),
        settle_s: ingress.writes.settle_s(),
        past: Vec::new(),
        previous: None,
    };
    let full = repo.full(name);
    let mut saved = match read_doc(hub, &key, attempt).await? {
        Some(doc) => {
            let mut intent: Intent = serde_json::from_value(doc.value).map_err(|_| hub_away())?;
            let rejected = intent.rejected.as_mut().map(|r| &mut r.refusal);
            for refusal in intent.reasons.values_mut().chain(rejected) {
                refusal.mask();
            }
            // The reply to its creation can have been lost.
            ingress.claims.keep(&key, &intent);
            Some((intent, doc.revision))
        }
        None => {
            ingress.claims.remove(&key);
            None
        }
    };
    // The original of a queued Ready has the place that an older slot lacks.
    let original = || held.as_deref().and_then(queue::Held::event);
    let place = work.place.or_else(original);
    let leased = attempt.leased(&work.id);
    // One that was published can have been stopped before the claim said so. Until it
    // does, a worker of the ended life is like one of the claim's.
    if let Some((intent, revision)) = saved.as_mut()
        && let Some(passing) = &intent.passing
        && is_passed(ingress, hub, name, intent, &passing.ready, leased).await?
    {
        intent.pass();
        let saved = hub.doc_update(&key, json!(intent), *revision).await;
        *revision = saved.map_err(|_| hub_away())?;
        branch::sync(hub, name, ready.base, intent, attempt).await?;
    }
    let claim = saved.as_ref().map(|(intent, _)| intent);
    let life = worker::check(hub, work, place, claim, attempt).await?;
    let standing = match claim {
        Some(claim) => worker::standing(hub, work, claim, &life, attempt).await?,
        None => Standing::Same,
    };
    if let Some((intent, revision)) = saved.as_mut() {
        // In a later life it is saved with what the Ready makes of the claim.
        if intent.learn(&life, &work.worker) && standing == Standing::Same {
            let saved = hub.doc_update(&key, json!(intent), *revision).await;
            *revision = saved.map_err(|_| hub_away())?;
        }
        // A repeat of a published one begins nothing.
        if standing == Standing::Later
            && is_passed(ingress, hub, name, intent, &work.id, leased).await?
        {
            return Ok(());
        }
    }
    // It is of a new life. Only its create saves it.
    let mut fresh = false;
    // It goes on in a later life, if the Ready is published.
    let mut adopted = false;
    let saved = match saved {
        Some(_) if standing == Standing::Ended => {
            return Err(refuse(
                Cause::Unbound,
                format!(
                    "the Ready's worker is of an ended life of {}: the coordinator must start it again",
                    work.task()
                ),
            ));
        }
        Some((intent, revision)) if standing == Standing::Later && intent.repository == full => {
            let claim = ready.reopened(hub, &key, intent, revision, &life).await?;
            fresh = claim.2;
            adopted = !fresh;
            Some((claim.0, claim.1))
        }
        saved => saved,
    };
    let (mut intent, mut revision) = match saved {
        Some((intent, revision)) if fresh => {
            ingress.claims.is_free(hub, &key, &intent).await?;
            (intent, Some(revision))
        }
        Some((mut intent, revision)) => {
            if intent.refused.contains(&work.id) {
                if !intent.is_active() && intent.repository == full && intent.issue == issue {
                    branch::sync(hub, name, ready.base, &intent, attempt).await?;
                }
                let unknown = || {
                    let why = "Ready was previously refused by the forge: send a new Ready";
                    Refusal::new(Cause::Forge, why.into())
                };
                let why = intent.reasons.get(&work.id).cloned();
                return Err(Stop::Refused(why.unwrap_or_else(unknown)));
            }
            if intent.branch != work.branch {
                if intent.unsent && intent.pr.is_none() && intent.created.is_none() {
                    intent.branch = work.branch.clone();
                    intent.tips.clear();
                    intent.told = None;
                } else {
                    if intent.repository == full && intent.issue == issue {
                        branch::sync(hub, name, ready.base, &intent, attempt).await?;
                    }
                    let closed = match intent.pr.or(intent.created) {
                        Some(pr) => record::closed(hub, name, pr)
                            .await
                            .map_err(|_| hub_away())?
                            .then_some(pr),
                        None if intent.is_lost() => ready.lost_closed(&intent).await?,
                        None => None,
                    };
                    if let Some(pr) = closed {
                        return Err(refuse(
                            Cause::Branch,
                            format!(
                                "the task's pull request #{pr} of branch {} is closed, and a task has one: the operator has to open it again on the forge, then send a new Ready. Another branch does not help",
                                intent.branch
                            ),
                        ));
                    }
                    return Err(refuse(
                        Cause::Branch,
                        format!(
                            "the task's branch is {}, not {}: push the work there",
                            intent.branch, work.branch
                        ),
                    ));
                }
            }
            if intent.repository != full
                || intent.issue != issue
                || intent.base != ready.base
                || intent.writer_id != row.writer_id
            {
                return Err(refuse(
                    Cause::NotServed,
                    "the task's saved claim is of another writer, main branch or owner than the settings: put those back",
                ));
            }
            if let Some((own, named)) = intent.pr.or(intent.created).zip(work.pr)
                && own != named
            {
                return Err(other_pr(own, named));
            }
            if intent.unsent {
                ingress.claims.is_free(hub, &key, &intent).await?;
            }
            (intent, Some(revision))
        }
        None => {
            let mut intent = ready.claim(Vec::new());
            intent.adopt(&life, &work.worker);
            ingress.claims.is_free(hub, &key, &intent).await?;
            (intent, None)
        }
    };
    ready.past = intent.past.iter().map(|past| past.pr).collect();
    let request = attempt.request(&work.id);
    // Save exact tips on the claim before PR discovery can fail.
    // They affect a PR only after ownership verification.
    let known = intent.pr.or(intent.created);
    // The answer to the create was lost, and it has made nothing: send it again.
    let mut again = false;
    let tracking = if !intent.unsent && intent.pr.is_none() {
        let tip = provider::tip(repo, &work.branch, Cause::Moved).await?;
        if intent.see(tip) {
            let prior = revision.ok_or_else(hub_away)?;
            revision = Some(
                hub.doc_update(&key, json!(intent), prior)
                    .await
                    .map_err(|_| hub_away())?,
            );
        }
        let read_at = hub.clock().now();
        let found = ready.branch_pr(known).await?;
        if found.is_none()
            && let Some(rejected) = intent.refuse_rejected()
        {
            let prior = revision.ok_or_else(hub_away)?;
            let saved = hub.doc_update(&key, json!(intent), prior).await;
            revision = Some(saved.map_err(|_| hub_away())?);
            if rejected.ready == work.id {
                return Err(Stop::Refused(rejected.refusal));
            }
        }
        if let Some(pr) = found {
            if pr == issue {
                return Err(own_number(pr));
            }
            if let Some(own) = known.or(work.pr).filter(|own| *own != pr) {
                return Err(other_pr(pr, own));
            }
            // The answer to its creation can have been lost.
            ingress.changed(name, pr);
        } else if let Some(own) = known {
            return Err(retry(format_args!(
                "the forge does not show pull request #{own} yet. If it was deleted there, make \
                 a new issue for the work"
            )));
        } else {
            let mut prior = revision.ok_or_else(hub_away)?;
            if ready
                .settling(hub, &key, &mut intent, &mut prior, read_at)
                .await?
            {
                return Err(retry(format_args!(
                    "the forge does not show the pull request yet. Its creation is sent again \
                     {} seconds after the last try",
                    ready.settle_s
                )));
            }
            revision = Some(prior);
            again = true;
        }
        found
    } else {
        known
    };
    let provider::Live { base, allowed } = if let Some(pr) = tracking {
        let pending = record::key(name, pr);
        let _guard = ingress.lock(&pending).await;
        if attempt == Attempt::Delivery
            && record::completed(hub, &ingress.docs, &pending, &request)
                .await
                .map_err(unfinished)?
        {
            return Ok(());
        }
        record::resume(hub, &ingress.docs, &pending)
            .await
            .map_err(unfinished)?;
        let verifying_claim = intent.pr.is_none();
        if verifying_claim {
            let pull = ready.current(&intent, pr).await?;
            intent
                .replay_tips(hub, repo, pr, &pull)
                .await
                .map_err(|e| failed(e, "the opening of the pull request", &work.branch))?;
            let indexed = crate::sha_at(&pull, "/head/sha")
                .ok_or_else(|| unread("the pull request's head"))?;
            if intent.tips.last().map(String::as_str) != Some(indexed) {
                record::observe_cursor(hub, repo, pr, record::Observation::Index(&pull))
                    .await
                    .map_err(|e| failed(e, "the pull request's head", &work.branch))?;
            }
        }
        let tracking = Tracking {
            hub,
            pr,
            verified_open: verifying_claim,
        };
        ready.live(Some(tracking), &[]).await?
    } else {
        ready.live(None, &[]).await?
    };

    let comparison = ingress.comparison.now();
    let files = repo
        .compare_files(name, &base, head, comparison)
        .await
        .map_err(|err| match err {
            crate::Error::PageLimit(why) => refuse(
                Cause::Comparison,
                format!(
                    "Ready comparison exceeds the page limit ({why}; [forge.comparison] max_pages = {})",
                    comparison.max_pages
                ),
            ),
            crate::Error::IncompleteComparison(why) | crate::Error::Invalid(why) => refuse(
                Cause::Comparison,
                format!("cannot prove a whole Ready comparison: {why}"),
            ),
            crate::Error::ResponseTooLarge => refuse(
                Cause::Comparison,
                format!(
                    "cannot prove a whole Ready comparison: response exceeds the size limit \
                     ([forge.comparison] max_page_bytes = {}, max_bytes = {})",
                    comparison.max_page_bytes, comparison.max_bytes
                ),
            ),
            _ => unread("the comparison with main"),
        })?;
    if files.is_empty() {
        let why = format!("nothing differs between {head} and main: push the change first");
        let empty = Refusal::new(Cause::Comparison, why);
        return Err(Stop::Refused(empty.to(To::Worker)));
    }
    provider::inside(&allowed, &files, ready.quoted)?;

    record::check_binding(hub, name, issue, head, &files)
        .map_err(|e| publication_error(e, &work.branch))?;

    let closing = ready.closing_block().await?;
    let existing = ready.branch_pr(tracking).await?;
    ready.previous = None;
    let (number, mut revision) = match revision {
        // No answer of the forge can prove non-creation. Only time does.
        Some(r) if !intent.unsent && !again => (
            existing.ok_or_else(|| retry("the forge does not show the pull request yet"))?,
            r,
        ),
        prior => {
            if again && let Some(pr) = existing {
                ingress.changed(name, pr);
                return Err(retry("the pull request has appeared on the forge just now"));
            }
            if let Some(pr) = existing {
                return Err(refuse(
                    Cause::Branch,
                    format!(
                        "branch {} has pull request #{pr}, which the adaptor did not make: close it and use a new branch",
                        work.branch
                    ),
                ));
            }
            if let Some(pr) = work.pr.or(intent.created).or(intent.pr) {
                return Err(refuse(
                    Cause::Branch,
                    format!(
                        "pull request #{pr} is not one of branch {}: send a Ready without it",
                        work.branch
                    ),
                ));
            }
            ready.check_create(&intent, &base, &files).await?;
            // A skip between the claim and the outcome of the POST would
            // leave the claim spent with no proof of what was created.
            if let Some(held) = held.as_deref_mut() {
                held.writing().await?;
            }
            let reservation = if prior.is_none() || intent.unsent {
                Some(ingress.claims.begin(hub, &key, &intent).await?)
            } else {
                None
            };
            let available = match prior {
                Some(revision) => revision,
                None => match hub.doc_create(&key, json!(intent)).await {
                    Ok(revision) => revision,
                    Err(err) => {
                        if let Some(reservation) = reservation {
                            reservation.release(hub, &err).await;
                        }
                        return Err(hub_away());
                    }
                },
            };
            intent.unsent = false;
            if let Some(block) = closing.as_deref() {
                intent.create_closing(block);
            }
            if work.said.is_some() {
                intent.known_edit();
            }
            let last_sent = intent.sent.replace(hub.clock().now());
            let last_dispatched = intent.dispatched_at.take();
            if again {
                // The first one can still have made a pull request, so its tips stay.
                intent.starts.push(intent.tips.len());
            }
            if let Some(said) = work.said.as_deref() {
                let body = intent.body(closing.as_deref(), Some(said));
                intent.created(&body);
            }
            let claim = match hub.doc_update(&key, json!(intent), available).await {
                Ok(claim) => {
                    if let Some(reservation) = reservation {
                        reservation.confirm();
                    }
                    claim
                }
                Err(err) => {
                    if let Some(reservation) = reservation {
                        reservation.release(hub, &err).await;
                    }
                    return Err(hub_away());
                }
            };
            // Best-effort so a transient hub error here never skips `ready.open`
            // after `unsent` became false; the write after create or startup reconciles it.
            let _ = branch::sync_once(hub, name, ready.base, &intent).await;
            match ready
                .open(
                    hub.clock().as_ref(),
                    &mut intent,
                    &base,
                    &files,
                    closing.as_deref(),
                )
                .await
            {
                Ok(()) => (),
                Err(provider::OpenFailure::Uncertain) => {
                    // Best-effort: if this save fails or is cut short, `dispatched_at` stays
                    // None so recovery anchors settlement rather than racing an in-flight call.
                    let _ = hub.doc_update(&key, json!(intent), claim).await;
                    let _ = branch::sync_once(hub, name, ready.base, &intent).await;
                    return Err(retry(
                        "the answer to the creation of the pull request was lost",
                    ));
                }
                // The first one can still have come between. The claim stays spent, so
                // the next attempt looks for it before it sends anything.
                Err(provider::OpenFailure::Exists(reason)) if again => {
                    intent.starts.pop();
                    intent.settle(hub, &key, claim).await?;
                    return Err(sent_again(reason));
                }
                Err(provider::OpenFailure::NotCreated(reason)) if again => {
                    // This one made nothing, so the next does not wait for it.
                    intent.starts.pop();
                    intent.sent = last_sent;
                    intent.dispatched_at = last_dispatched;
                    let why = match reason {
                        Stop::Refused(why) => why,
                        other => {
                            intent.settle(hub, &key, claim).await?;
                            return Err(sent_again(other));
                        }
                    };
                    // A refusal is for good, unless the first one is there by now. It is
                    // saved before that look, which can fail.
                    intent.rejected = Some(Rejected {
                        ready: work.id.clone(),
                        refusal: why.clone(),
                    });
                    let saved = intent.settle(hub, &key, claim).await?;
                    if !matches!(ready.branch_pr(None).await, Ok(None)) {
                        return Err(sent_again(Stop::Refused(why)));
                    }
                    intent.refuse_rejected();
                    intent.settle(hub, &key, saved).await?;
                    return Err(Stop::Refused(why));
                }
                Err(
                    provider::OpenFailure::NotCreated(reason)
                    | provider::OpenFailure::Exists(reason),
                ) => {
                    if let Stop::Refused(why) = &reason {
                        intent.refused.insert(work.id.clone());
                        intent.reasons.insert(work.id.clone(), why.clone());
                    }
                    intent.restore(hub, &key, claim).await?;
                    ingress.claims.keep(&key, &intent);
                    branch::sync(hub, name, ready.base, &intent, attempt).await?;
                    return Err(reason);
                }
            }
            // Whatever becomes of this Ready, the forge has the pull request.
            if let Some(pr) = intent.created {
                ingress.changed(name, pr);
            }
            let saved = hub
                .doc_update(&key, json!(intent), claim)
                .await
                .map_err(|_| hub_away())?;
            branch::sync(hub, name, ready.base, &intent, attempt).await?;
            if let Some(held) = held.as_deref_mut() {
                held.written().await?;
            }
            if intent.confirmed_head.is_none() {
                return Err(retry(
                    "the forge did not confirm the new pull request at the Ready's head",
                ));
            }
            (
                ready
                    .branch_pr(intent.created)
                    .await?
                    .ok_or_else(|| retry("the forge does not show the pull request yet"))?,
                saved,
            )
        }
    };
    if number == issue {
        return Err(own_number(number));
    }
    let named = tracking.or(intent.created).filter(|p| *p != number);
    if let Some(named) = named.or(work.pr.filter(|p| *p != number)) {
        return Err(other_pr(number, named));
    }

    // A webhook may already have published the unbound PR. Serialize
    // this fresh, supplemental snapshot with webhook and startup reads.
    let pending = record::key(name, number);
    let guard = ingress.lock(&pending).await;
    ingress.pulls.due(name, number, hub.clock().now());
    record::resume(hub, &ingress.docs, &pending)
        .await
        .map_err(unfinished)?;
    let mut pull = ready.current(&intent, number).await?;
    if tracking.is_none() {
        intent
            .replay_tips(hub, repo, number, &pull)
            .await
            .map_err(|e| failed(e, "the opening of the pull request", &work.branch))?;
    }
    // A different SHA may be an intervening update, even when both
    // exact reads agree. Preserve it before the second read can fail.
    let indexed =
        crate::sha_at(&pull, "/head/sha").ok_or_else(|| unread("the pull request's head"))?;
    if indexed != head {
        record::observe_cursor(hub, repo, number, record::Observation::Index(&pull))
            .await
            .map_err(|e| failed(e, "the pull request's head", &work.branch))?;
    }
    let tracking = Tracking {
        hub,
        pr: number,
        verified_open: true,
    };
    let live = ready.live(Some(tracking), &files).await?.base;
    // The branch itself is at the head: `live` refuses a Ready of another one.
    if indexed != head && live == base {
        *proving = true;
        return Err(unproved::behind(ingress, hub, work, number, indexed).await?);
    }
    if live != base || pull["base"]["sha"] != base || indexed != head {
        return Err(retry(
            "main, the branch and the pull request are not at one state yet",
        ));
    }
    let change = intent.edited(&pull, closing.as_deref(), work.said.as_deref())?;
    if let Some(closing::Change {
        edit,
        numbers,
        body,
    }) = change
    {
        let changed = edit.is_some() || numbers.is_some();
        if edit.is_some() {
            intent.closing_edit = edit;
        }
        let earlier = numbers.map(|numbers| std::mem::replace(&mut intent.numbers, numbers));
        if !intent.known_edit() || changed {
            revision = hub
                .doc_update(&key, json!(intent), revision)
                .await
                .map_err(|_| hub_away())?;
        }
        // The forge has no conditional edit: no hub round trip between this read and
        // the write.
        if let Some(held) = held.as_deref_mut() {
            held.writing().await?;
        }
        let current = ready.current(&intent, number).await;
        let unsent = match current {
            Ok(current)
                if current["body"] == pull["body"]
                    && current["base"]["sha"] == base
                    && current["head"]["sha"] == head =>
            {
                None
            }
            Ok(_) => Some(retry(
                "the pull request changed before updating its description",
            )),
            Err(stop) => Some(stop),
        };
        if let Some(stop) = unsent {
            // Nothing was sent, so the part that is there stays the last one. If this is
            // lost, the next attempt adds the words.
            if let Some(earlier) = earlier {
                intent.numbers = earlier;
                let _ = hub.doc_update(&key, json!(intent), revision).await;
            }
            return Err(stop);
        }
        ready.write_body(number, &body).await?;
        if let Some(held) = held.as_deref_mut() {
            held.written().await?;
        }
        pull = ready.current(&intent, number).await?;
        if pull["body"] != body || pull["base"]["sha"] != base || pull["head"]["sha"] != head {
            return Err(retry(
                "the forge has not confirmed the pull request description at the Ready's head",
            ));
        }
    }
    let observation = record::Observation::Snapshot {
        pull: &pull,
        assigned: true,
    };
    let (moved, progress) = record::observe_cursor(hub, repo, number, observation)
        .await
        .map_err(|e| failed(e, "the pull request's head", &work.branch))?;
    // No attempt with another task ends well from here. A binding that is saved
    // already can be one whose answer was lost.
    let binding = ingress
        .docs
        .bind(hub, name, number, issue)
        .await
        .map_err(|_| hub_away())?;
    let passing = if adopted {
        Some(intent.passing(&work.id, &life, &work.worker))
    } else {
        intent.joining(&work.id, &life, &work.worker)
    };
    let passes = passing.is_some();
    if intent.pr.is_none() || (passes && intent.passing != passing) {
        intent.pr = Some(number);
        intent.recovered = None;
        intent.tips.clear();
        intent.told = None;
        intent.starts.clear();
        intent.rejected = None;
        intent.passing = passing;
        // Include a commit whose reply is lost. Landings verify the document.
        ingress.claims.index(&intent);
        revision = hub
            .doc_update(&key, json!(intent), revision)
            .await
            .map_err(|_| hub_away())?;
        branch::sync(hub, name, ready.base, &intent, attempt).await?;
    }
    // Where the save failed, the next attempt at the evidence asks the hub.
    binding.saved();
    let waiting = if progress.anchor.is_none() {
        ingress.anchors.waiting((name.clone(), number))
    } else {
        Ok(false)
    };
    if waiting == Ok(true) {
        return Err(retry("the first read of the branch history is pending"));
    }
    *proving = true;
    let found = match waiting {
        Ok(_) => sync::current_position(repo, number, &pull, &progress, moved, None).await,
        Err(failure) => Err(failure),
    };
    let sync::Position {
        push: position,
        updates,
        anchor,
    } = unproved::place(ingress, hub, work, found).await?;
    let fact = if moved {
        ForgeFact::PullRequestSynchronized {
            push: position.ok_or_else(|| retry("the timeline has no push to the new head yet"))?,
        }
    } else {
        ForgeFact::PullRequestOpened
    };
    let mut snapshot = fact
        .into_event(name, Some(number), Some(head))
        .map_err(|_| unread("the pull request"))?;
    snapshot.binding = Some(Binding {
        issue,
        files,
        position,
        updates,
        anchor,
    });
    // Include the current labels and thread count in the same ordered batch.
    let payload = json!({"pull_request":pull});
    let events = ingress
        .observations(repo, Delivery::PullLabel, &payload, None, vec![snapshot])
        .await
        .map_err(|e| failed(e, "the labels and review threads", &work.branch))?;
    if let Some(block) = closing.as_deref() {
        closing::save(hub, name, number, head, &request, block).await?;
    }
    if let Some(held) = held {
        held.writing().await?;
    }
    let result = record::publish(hub, &ingress.docs, repo, events, &payload, Some(&request)).await;
    drop(guard);
    let finished = attempt == Attempt::Unskip
        && result == Err(StatusCode::SERVICE_UNAVAILABLE)
        && ingress
            .finish_request(hub, &pending, &request)
            .await
            .map_err(unfinished)?;
    if !finished {
        result.map_err(|e| publication_error(e, &work.branch))?;
    }
    if passes {
        intent.pass();
        // If this is lost, the task's next Ready finds that this one was published.
        if hub.doc_update(&key, json!(intent), revision).await.is_ok() {
            let _ = branch::sync_once(hub, name, ready.base, &intent).await;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) async fn attempt(ingress: &Ingress, msg: &Message) -> Handled {
    let hub = ingress.hub.as_ref();
    let outcome = async {
        let work = match checked(ingress, hub, msg, Attempt::Delivery).await {
            Ok(work) => work,
            Err(stop) => {
                return unless_published(
                    ingress,
                    hub,
                    named(msg),
                    &msg.env.id,
                    stop,
                    Attempt::Delivery,
                )
                .await;
            }
        };
        apply(ingress, hub, &work, Attempt::Delivery, None).await
    };
    outcome.await.err().map_or(Handled::Done, Handled::from)
}

#[cfg(test)]
pub(super) async fn slot_for_test(ingress: &Ingress, msg: &Message) -> serde_json::Value {
    let hub = ingress.hub.as_ref();
    let work = checked(ingress, hub, msg, Attempt::Delivery).await;
    json!(work.unwrap())
}
