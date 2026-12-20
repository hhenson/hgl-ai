//! Worktree-based checks and stamping of an agent's outgoing notes.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::FutureExt as _;
use hgl_ai_bridge::bus::NoteBus;
use hgl_ai_bridge::note_send::{
    Draft, Handler, ImportedRecipe, LAND_CHECK_TIMEOUT, ReviewRecipe, Sent, refusal,
};
use hgl_ai_proto::build::PrRecipe;
use hgl_ai_proto::review_thread::{Outcome as ThreadOutcome, Resolve};
use hgl_ai_proto::{Kind, Note, NotePriority, ReadyAuthors, Seat};
use hgl_ai_tree::{Git, TaskFile};

/// Check the controller's stamped Land ask against the live forge and build records.
pub trait LandCheck: Send + Sync {
    fn check<'a>(&'a self, note: &'a Note) -> futures::future::BoxFuture<'a, Result<(), String>>;
}

/// A Ready handoff confirmed on the hub during this turn (hgl-ai#1945).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfirmedReady {
    recipient: Seat,
    repo: String,
    pr: u64,
    head: String,
}

/// What the bridge knows about the turn whose notes it stamps: the sender and binding
/// from the seat loop, and the task record from `task.json` (`None` in an inbox turn).
pub struct TurnContext {
    pub seat: Seat,
    pub task: Option<TaskFile>,
    /// The other trees of the review set this turn reviews (hgl-ai#1769): a receipt
    /// naming one of their pull requests is stamped from that tree.
    pub set: Vec<TaskFile>,
    /// The checkout whose `HEAD` an implementor Ready reports, and whose cleanliness
    /// and pushed branch the Ready check reads: `<task dir>/src`, or the inbox.
    pub checkout: PathBuf,
    pub git: Git,
    /// The configured `[github] branch_prefix`: a task's other branches start with it.
    pub branch_prefix: String,
    /// Fallback forge owner used when `repo_owners` has no entry for a note's stamped repo.
    pub owner: String,
    /// Resolved forge owner per repository (`repo_key(repo) -> owner`), matching the forge
    /// lookup's resolved owner in mixed-forge configs (hgl-ai#1945).
    pub repo_owners: std::collections::BTreeMap<String, String>,
    pub family: String,
    pub model: String,
    pub runtime: String,
    pub effort: Option<String>,
    pub controller: Seat,
    /// Checked once for the task. A bad typed route still permits forge text to the controller.
    pub ready_destination: Option<Result<Seat, String>>,
    /// Configured address for matching drafts, even if reserved and unfit for delivery.
    pub coord: Option<Seat>,
    /// The configured role, for priority checks and receipt identity.
    pub role: hgl_ai_proto::Role,
    pub land_check: Option<std::sync::Arc<dyn LandCheck>>,
    /// Set once the turn publishes a note that [`hands_on`] its task (hgl-ai#1864).
    pub handed_on: AtomicBool,
    /// Confirmed Ready handoffs acknowledged by the hub during this turn, positively bound
    /// by recipient, repo, PR and full head (hgl-ai#1945).
    pub(crate) ready_sent: Mutex<Vec<ConfirmedReady>>,
}

/// The application supplies its dispatch policy. The turn handler passes
/// the stamped note and holds the request until the broker answers.
pub type AssignmentPublisher =
    for<'a> fn(
        &'a hgl_ai_config::Config,
        &'a hgl_ai_bus::Bus,
        &'a Note,
        &'a Draft,
    ) -> futures::future::BoxFuture<'a, Result<hgl_ai_bus::SendReceipt, String>>;

/// Bridge configuration and authenticated seat passed alongside a turn's request.
pub type ThreadResolver =
    for<'a> fn(
        &'a hgl_ai_config::Config,
        &'a std::path::Path,
        &'a Seat,
        Resolve,
    ) -> futures::future::BoxFuture<'a, Result<ThreadOutcome, String>>;

/// Read the active owner review ID and the last update in Unix seconds.
pub type OwnerApprovalReader = for<'a> fn(
    &'a hgl_ai_config::Config,
    &'a Note,
) -> futures::future::BoxFuture<'a, Option<(u64, i64)>>;

/// Application policies for drafts submitted to the turn endpoint.
#[derive(Clone, Copy)]
pub struct NotePublishers {
    pub resolve_thread: ThreadResolver,
    pub assign: AssignmentPublisher,
    pub owner_approval: OwnerApprovalReader,
    pub route_review: fn(&hgl_ai_config::Github, &mut Note) -> Result<(), String>,
    pub stage_review:
        fn(Seat, PrRecipe) -> futures::future::BoxFuture<'static, Result<u64, String>>,
}

/// Exercise the production turn publisher from a service integration fixture.
#[cfg(feature = "test-util")]
pub async fn publish_review_fixture(
    bus: &hgl_ai_bus::Bus,
    task: TaskFile,
    reviewer: &hgl_ai_proto::SeatRecord,
    controller: Seat,
    draft: Draft,
) -> Result<Sent, String> {
    assert!(task.review && task.seat == reviewer.seat && draft.kind == Kind::Receipt);
    TurnContext {
        seat: reviewer.seat.clone(),
        task: Some(task),
        set: Vec::new(),
        checkout: PathBuf::new(),
        git: Git::default(),
        branch_prefix: String::new(),
        owner: String::new(),
        repo_owners: Default::default(),
        family: reviewer.family.as_str().into(),
        model: reviewer.model.clone(),
        runtime: reviewer.runtime.as_str().into(),
        effort: reviewer.effort.clone(),
        controller,
        ready_destination: None,
        coord: None,
        role: reviewer.role,
        land_check: None,
        handed_on: AtomicBool::default(),
        ready_sent: Mutex::default(),
    }
    .publish(bus, draft, None)
    .await
}

/// Publish `draft` as a controller turn would, with the Land ask guard `land_check`
/// (hgl-ai#2275): a service fixture drives the real guard through this publisher.
#[cfg(feature = "test-util")]
pub async fn publish_land_fixture(
    bus: &hgl_ai_bus::Bus,
    controller: Seat,
    (family, model, runtime): (&str, &str, &str),
    land_check: std::sync::Arc<dyn LandCheck>,
    draft: Draft,
) -> Result<Sent, String> {
    TurnContext {
        seat: controller.clone(),
        task: None,
        set: Vec::new(),
        checkout: PathBuf::new(),
        git: Git::default(),
        branch_prefix: String::new(),
        owner: String::new(),
        repo_owners: Default::default(),
        family: family.into(),
        model: model.into(),
        runtime: runtime.into(),
        effort: None,
        controller,
        ready_destination: None,
        coord: None,
        role: hgl_ai_proto::Role::Controller,
        land_check: Some(land_check),
        handed_on: AtomicBool::default(),
        ready_sent: Mutex::default(),
    }
    .publish(bus, draft, None)
    .await
}

impl TurnContext {
    /// Stamp `draft` and publish it; the error is the refusal shown to the turn.
    #[cfg(test)]
    async fn send<B: NoteBus>(&self, bus: &B, draft: Draft) -> Result<Sent, String> {
        self.publish(bus, draft, None).await
    }

    async fn publish<B: NoteBus>(
        &self,
        bus: &B,
        draft: Draft,
        publishers: Option<(&hgl_ai_config::Config, NotePublishers)>,
    ) -> Result<Sent, String> {
        self.publish_for_task(bus, None, draft, publishers).await
    }

    pub(crate) async fn publish_for_task<B: NoteBus>(
        &self,
        bus: &B,
        task_override: Option<&TaskFile>,
        draft: Draft,
        publishers: Option<(&hgl_ai_config::Config, NotePublishers)>,
    ) -> Result<Sent, String> {
        let mut note = Note::new(
            self.seat.clone(),
            draft.to.clone(),
            draft.kind,
            draft.body.clone(),
        );
        if draft.kind == Kind::Receipt {
            if self.role == hgl_ai_proto::Role::Reviewer {
                note.receipt_effort.clone_from(&self.effort);
            }
            note.receipt_identity = Some((self.role, self.family.clone(), self.model.clone()));
        }
        note.priority = draft.priority;
        note.class = draft.class;
        note.branch = draft.branch.clone();
        note.base = draft.base.clone();
        if draft.kind == Kind::Review {
            note.review = draft.review.clone();
        }
        // A review set's receipt names its member; that member's tree is its header.
        let base_task = task_override.or(self.task.as_ref());
        let task = match base_task {
            Some(task) if task.review && draft.kind == Kind::Receipt => {
                Some(set_member(&draft.body, &self.set).unwrap_or(task))
            }
            task => task,
        };
        match task {
            Some(task) => {
                // The task record is the header: an agent's claim can never replace it,
                // and a note about another issue names it in the body.
                note.repo = Some(task.repo.clone());
                note.issue = task.issue;
                if task.review {
                    // The reviewer's head is the one assigned to the review.
                    note.head = task.head.clone();
                    if draft.kind == Kind::Receipt
                        && self.role == hgl_ai_proto::Role::Reviewer
                        && let (Some(request), Some(main)) = (task.seq, &task.main)
                    {
                        note.receipt_checkout = Some(Box::new(hgl_ai_proto::ReviewCheckout {
                            owner_approval: None,
                            stream: task.stamp.as_ref().and_then(|stamp| stamp.stream.clone()),
                            request,
                            base: task.base.clone(),
                            main: main.clone(),
                        }));
                    }
                } else {
                    match self.tree_head().await {
                        Ok(head) => {
                            note.head = Some(head.clone());
                            if draft.kind == Kind::Ready {
                                self.check_ready(task, &head).await?;
                                let mut families = task.families.clone();
                                families.sort();
                                families.dedup();
                                note.ready_authors = Some(ReadyAuthors {
                                    task: task.task(),
                                    families,
                                });
                            }
                        }
                        // A note that needs no head (a question or a blockage) still goes
                        // out when the checkout cannot name one; a head-needing note fails.
                        Err(e) if draft.kind.needs_head() => return Err(e),
                        Err(_) => {}
                    }
                }
            }
            None => {
                // A turn with no task record keeps the target it is given.
                note.repo = draft.repo.clone().filter(|repo| !repo.is_empty());
                note.issue = draft.issue.unwrap_or(0);
                note.head = draft.head.clone();
            }
        }
        if note.kind == Kind::Ready
            && let Some(destination) = &self.ready_destination
        {
            let seat = destination.as_ref().map_err(refusal)?;
            if note.recipient == self.controller || self.coord.as_ref() == Some(&note.recipient) {
                // A draft may already name the coordinator. Check the controller
                // envelope for escalation before publishing to either review inbox.
                if seat != &self.controller {
                    note.recipient = self.controller.clone();
                    hgl_ai_bus::check_note(&note).map_err(refusal)?;
                }
                note.recipient = seat.clone();
                hgl_ai_bus::check_note(&note).map_err(refusal)?;
            }
        } else if matches!(note.kind, Kind::Receipt | Kind::Ready)
            && let Some((cfg, policy)) = publishers
        {
            // Direct drafts and older CLIs may skip routing. Validate receipts
            // and inbox Readys against the final stamped envelope.
            (policy.route_review)(&cfg.github, &mut note).map_err(refusal)?;
        }
        if note.priority == NotePriority::High
            && (note.sender == note.recipient
                || !note.may_prioritize(
                    &self.controller,
                    self.role == hgl_ai_proto::Role::Triage,
                    &note.recipient,
                ))
        {
            return Err(refusal(
                "high priority is reserved for the controller and triage assignments, never self-sent",
            ));
        }
        note.validate().map_err(refusal)?;
        note.check_send().map_err(refusal)?;
        let main = match draft.kind {
            Kind::Ready => self.main_at(bus, note.repo.as_deref()).await,
            Kind::Receipt => task.and_then(|task| task.main.clone()),
            _ => None,
        };
        if note.sender == self.controller
            && hgl_ai_bridge::note_send::is_land_ask(note.kind, &note.recipient, &note.body)
        {
            let check = self
                .land_check
                .as_ref()
                .ok_or("no Land check configured")?
                .check(&note);
            // A check that runs out is a refusal: publication has not started.
            tokio::time::timeout(LAND_CHECK_TIMEOUT, check)
                .await
                .map_err(|_| {
                    refusal(format!(
                        "refused: the Land check did not finish within {}s; nothing was published",
                        LAND_CHECK_TIMEOUT.as_secs()
                    ))
                })??;
        }
        if note.receipt_checkout.is_some()
            && let Some((cfg, policy)) = publishers
            && let Some((id, _)) = (policy.owner_approval)(cfg, &note).await
            && let Some(checkout) = &mut note.receipt_checkout
        {
            checkout.owner_approval = Some(id);
            // Optional evidence must never prevent an otherwise valid receipt.
            if hgl_ai_bus::check_note(&note).is_err() {
                note.receipt_checkout.as_mut().unwrap().owner_approval = None;
            }
        }
        let receipt = if note.kind == Kind::Assign
            && let Some(hub) = bus.jetstream_hub()
        {
            let (cfg, policy) = publishers.ok_or("assignment dispatch unavailable")?;
            (policy.assign)(cfg, hub, &note, &draft).await?
        } else {
            bus.send_receipt(&note).boxed().await.map_err(|e| match e {
                // The hub may hold the note: never present that as a refusal.
                hgl_ai_bus::NoteSendError::Unconfirmed(e) => {
                    refusal(hgl_ai_bridge::note_send::indeterminate_note(
                        hgl_ai_bridge::note_send::is_land_ask(
                            note.kind,
                            &note.recipient,
                            &note.body,
                        ),
                        format!("the hub did not confirm the note: {e}"),
                    ))
                }
                hgl_ai_bus::NoteSendError::Rejected(e) => {
                    refusal(format!("the hub refused the note: {e}"))
                }
            })?
        };
        let handoff = match (note.kind, &self.ready_destination) {
            (Kind::Ready, Some(destination)) => destination.as_ref() == Ok(&note.recipient),
            _ => hands_on(&note, &self.controller, self.coord.as_ref()),
        };
        if handoff {
            self.handed_on.store(true, Ordering::Relaxed);
            if let Some(repo) = note.repo.as_deref()
                && let Some(confirmed) = confirmed_ready_from_note(&note, self.owner_for(repo))
            {
                self.record_confirmed_ready(confirmed);
            }
        }
        if let Some(event) = hgl_ai_proto::Event::for_note(&note) {
            if !receipt.duplicate
                && note
                    .receipt_checkout
                    .as_ref()
                    .is_some_and(|c| c.owner_approval.is_some())
                && let Some((cfg, policy)) = publishers
                && let Some(hub) = bus.jetstream_hub()
            {
                let after = (policy.owner_approval)(cfg, &note).await;
                if let Err(e) = Box::pin(hub.publish_receipt_event(&note, receipt, after)).await {
                    hgl_ai_bus::event_publish_failed(&event, &e);
                }
            } else {
                bus.publish_event_best_effort(event).boxed().await;
            }
        }
        Ok(Sent {
            seq: receipt.seq,
            duplicate: receipt.duplicate,
            note,
            main,
            family: self.family.clone(),
            model: self.model.clone(),
            runtime: self.runtime.clone(),
        })
    }

    pub(crate) fn owner_for(&self, repo: &str) -> &str {
        let key = hgl_ai_proto::repo_key(repo);
        self.repo_owners
            .get(&key)
            .map(String::as_str)
            .unwrap_or(&self.owner)
    }

    fn record_confirmed_ready(&self, confirmed: ConfirmedReady) {
        self.ready_sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(confirmed);
    }

    /// Only acknowledged handoffs to the checked seat (or forge text to the controller)
    /// enter the list. Match the remaining fields against the standing comment.
    pub(crate) fn has_confirmed_ready_for(&self, repo: &str, pr: u64, head: &str) -> bool {
        let want_repo = hgl_ai_proto::repo_key(repo);
        self.ready_sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|r| {
                hgl_ai_proto::repo_key(&r.repo) == want_repo
                    && r.pr == pr
                    && r.head.eq_ignore_ascii_case(head)
            })
    }

    /// Compare a standing comment with the hub acknowledgements from this turn.
    pub(crate) fn unconfirmed_ready(
        &self,
        repo: &str,
        posted: &crate::PostedReady,
    ) -> Option<String> {
        if self.has_confirmed_ready_for(repo, posted.pr, &posted.head) {
            return None;
        }
        let target = format!("{repo}#{} at {}", posted.pr, posted.head);
        let recipient = match self.ready_destination.as_ref().expect("implementor task") {
            Ok(seat) => seat,
            Err(why) => {
                return Some(format!(
                    "standing Ready on {target}: Ready routing failed ({why})"
                ));
            }
        };
        let confirmed = match self.confirmed_ready_summary() {
            Some(summary) => format!("this turn confirmed {summary}"),
            None => "this turn confirmed no matching Ready".to_string(),
        };
        Some(format!(
            "standing Ready on {target}: missing or unconfirmed Ready note send to {recipient} ({confirmed})"
        ))
    }

    /// Unique PR numbers positively named in confirmed Ready handoffs for `(repo, head)`
    /// during this turn, used as O(1) verification hints (hgl-ai#1945).
    pub(crate) fn confirmed_ready_prs_for(&self, repo: &str, head: &str) -> Vec<u64> {
        let want_repo = hgl_ai_proto::repo_key(repo);
        let mut out = Vec::new();
        for r in self
            .ready_sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            if hgl_ai_proto::repo_key(&r.repo) == want_repo
                && r.head.eq_ignore_ascii_case(head)
                && !out.contains(&r.pr)
            {
                out.push(r.pr);
            }
        }
        out
    }

    /// Short description of any Ready handoffs confirmed by the hub during this turn, for
    /// failure diagnostics when none matched the standing PR Ready (hgl-ai#1945).
    pub(crate) fn confirmed_ready_summary(&self) -> Option<String> {
        let sent = self.ready_sent.lock().unwrap_or_else(|e| e.into_inner());
        if sent.is_empty() {
            return None;
        }
        let mut parts = Vec::new();
        for r in sent.iter().take(3) {
            let short = r.head.get(..12).unwrap_or(&r.head);
            parts.push(format!("{}#{}@{}->{}", r.repo, r.pr, short, r.recipient));
        }
        if sent.len() > 3 {
            parts.push(format!("+{} more", sent.len() - 3));
        }
        Some(parts.join(", "))
    }

    /// `HGL_STATE` `main` at send, when it names the task's repository.
    async fn main_at<B: NoteBus>(&self, bus: &B, repo: Option<&str>) -> Option<String> {
        let repo = repo?;
        let text = bus.state_get("main").boxed().await.ok().flatten()?;
        for line in text.lines() {
            let mut words = line.split_whitespace();
            if !words
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case(repo))
                || words.next() != Some("main")
            {
                continue;
            }
            if let Some(sha) = words.next().filter(|sha| hgl_ai_proto::turns::is_head(sha)) {
                return Some(sha.to_string());
            }
        }
        None
    }
}

/// Whether `note` hands its task on or resolves it, so someone else now acts: it gives a
/// seat work, or it takes the task back to the controller (or the coordinator for routed
/// `ready` and `receipt` notes). Forge handoffs are of kind `note` and name themselves on
/// the first line. Any other note only informs.
fn hands_on(note: &Note, controller: &Seat, coord: Option<&Seat>) -> bool {
    let to_coord = coord.is_some_and(|c| !c.is_reserved() && note.recipient == *c);
    match note.kind {
        Kind::Assign | Kind::Review | Kind::Sendback | Kind::Approved => true,
        Kind::Ready | Kind::Receipt => note.recipient == *controller || to_coord,
        Kind::Blocked | Kind::Done | Kind::Question => note.recipient == *controller,
        Kind::Note => note.recipient == *controller && names_a_handoff(&note.body),
        _ => false,
    }
}

/// `Ready:`, `Blocked:`, `Done:`, `Receipt:` or `Signoff:` opens `body`, after any tags.
/// Without the colon only a tagged word alone on its line counts (`[codex] Ready`), so
/// progress such as `[codex] Ready to start` does not.
fn handoff_action(body: &str) -> Option<(&str, &str)> {
    let mut line = body.trim_start().lines().next().unwrap_or("");
    let tagged = line.starts_with('[');
    while let Some(rest) = line
        .strip_prefix('[')
        .and_then(|l| l.split_once(']'))
        .or_else(|| line.strip_prefix('(').and_then(|l| l.split_once(')')))
    {
        line = rest.1.trim_start();
    }
    let end = line
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(line.len());
    let (word, rest) = line.split_at(end);
    if matches!(word, "Ready" | "Blocked" | "Done" | "Receipt" | "Signoff")
        && (rest.starts_with(':') || tagged && rest.trim().is_empty())
    {
        Some((word, rest.strip_prefix(':').unwrap_or(rest).trim_start()))
    } else {
        None
    }
}

fn names_a_handoff(body: &str) -> bool {
    handoff_action(body).is_some()
}

/// Match a positive PR reference against the stamped repository and its forge owner.
/// Confirmation and diagnostics use the same identity check.
pub(crate) fn ready_pr_number(token: &str, owner: &str, repo: &str) -> Option<u64> {
    let (name, number) = token.split_once('#')?;
    if !name.is_empty() {
        let bare = match name.split_once('/') {
            Some((prefix, bare)) => {
                if prefix.is_empty() || !prefix.eq_ignore_ascii_case(owner) || bare.contains('/') {
                    return None;
                }
                bare
            }
            None => name,
        };
        if hgl_ai_proto::repo_key(bare) != hgl_ai_proto::repo_key(repo) {
            return None;
        }
    }
    number.parse().ok().filter(|n| *n > 0)
}

/// Extract a PR and stamped head from a hub-acknowledged handoff to its proper seat.
fn confirmed_ready_from_note(note: &Note, expected_owner: &str) -> Option<ConfirmedReady> {
    if note.kind != Kind::Ready
        && !(note.kind == Kind::Note && matches!(handoff_action(&note.body), Some(("Ready", _))))
    {
        return None;
    }
    let stamped_repo = note.repo.as_deref()?;
    let stamped_head = note.head.as_deref()?;
    let mut pr = None;
    if let Some(("Ready", rest)) = handoff_action(&note.body) {
        let mut words = rest.split_whitespace();
        if let Some(first) = words.next() {
            let token = first
                .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '.' | ':'));
            if token.contains('#') {
                // An explicit invalid or foreign reference cannot fall back to the task number.
                pr = Some(ready_pr_number(token, expected_owner, stamped_repo)?);
            }
        }
        // If the first line declares `head <hex>` or `at <hex>`, require it to match the
        // stamped head so a stale-head Ready note cannot cover a new head.
        let mut iter = rest.split_whitespace();
        while let Some(w) = iter.next() {
            if w.eq_ignore_ascii_case("head") || w.eq_ignore_ascii_case("at") {
                if let Some(tok) = iter.next() {
                    let sha = tok.trim_matches(|c: char| {
                        matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '.' | ':')
                    });
                    if sha.len() >= 7
                        && sha.len() <= 40
                        && sha.bytes().all(|b| b.is_ascii_hexdigit())
                        && !stamped_head
                            .get(..sha.len())
                            .is_some_and(|p| p.eq_ignore_ascii_case(sha))
                    {
                        return None;
                    }
                }
                break;
            }
        }
    }
    let pr = pr.or_else(|| (note.issue > 0).then_some(note.issue))?;
    Some(ConfirmedReady {
        recipient: note.recipient.clone(),
        repo: stamped_repo.to_string(),
        pr,
        head: stamped_head.to_ascii_lowercase(),
    })
}

/// The set member a receipt body (PROTO-19 JSON) names by repository and pull request.
fn set_member<'a>(body: &str, set: &'a [TaskFile]) -> Option<&'a TaskFile> {
    if set.is_empty() {
        return None;
    }
    let (repo, pr) = hgl_ai_proto::review_stamp::receipt_names(body)?;
    set.iter()
        .find(|t| t.repo.eq_ignore_ascii_case(&repo) && t.issue == pr)
}

/// `TurnContext` plus the bridge's bus, as the endpoint's handler.
pub struct TurnHandler<'a, B: NoteBus> {
    pub config_path: Option<&'a std::path::Path>,
    pub context: &'a TurnContext,
    pub publishers: Option<(&'a hgl_ai_config::Config, NotePublishers)>,
    pub bus: &'a B,
    pub review: Option<(&'a dyn ReviewImporter, &'a TaskFile)>,
}

/// The trusted publisher behind an implementor turn's review import.
pub trait ReviewImporter: Send + Sync {
    fn import<'a>(
        &'a self,
        task: &'a TaskFile,
        draft: ReviewRecipe,
    ) -> futures::future::BoxFuture<'a, Result<ImportedRecipe, String>>;
}

impl<B: NoteBus> Handler for TurnHandler<'_, B> {
    fn resolve_thread(
        &self,
        request: Resolve,
    ) -> futures::future::BoxFuture<'_, Result<ThreadOutcome, String>> {
        Box::pin(async move {
            let (cfg, publishers) = self.publishers.ok_or("no thread resolver")?;
            let seat = &self.context.seat;
            // Only the configured controller's bridge holds the writer. Never
            // derive identity or configuration from the private request.
            if self.context.task.is_some()
                || self.context.role != hgl_ai_proto::Role::Controller
                || seat != &self.context.controller
                || cfg.controller().as_ref().ok() != Some(seat)
                || cfg
                    .seat(seat.as_str())
                    .is_none_or(|s| s.role != hgl_ai_proto::Role::Controller)
            {
                return Ok(ThreadOutcome::Forbidden);
            }
            let path = self.config_path.ok_or("no bridge configuration path")?;
            request.validate()?;
            (publishers.resolve_thread)(cfg, path, seat, request).await
        })
    }

    fn send<'a>(
        &'a self,
        draft: Draft,
    ) -> Pin<Box<dyn Future<Output = Result<Sent, String>> + Send + 'a>> {
        Box::pin(async move { self.context.publish(self.bus, draft, self.publishers).await })
    }

    fn import_review(
        &self,
        draft: ReviewRecipe,
    ) -> futures::future::BoxFuture<'_, Result<ImportedRecipe, String>> {
        Box::pin(async move {
            let (importer, task) = self
                .review
                .ok_or("review recipe imports need an implementor task and a configured bridge")?;
            importer.import(task, draft).await
        })
    }

    fn import_pr_review(
        &self,
        request: PrRecipe,
    ) -> futures::future::BoxFuture<'_, Result<u64, String>> {
        Box::pin(async move {
            let (cfg, publishers) = self.publishers.ok_or("no review staging helper")?;
            let seat = &self.context.seat;
            if self.context.task.is_some()
                || seat != &self.context.controller
                || cfg
                    .seat(seat.as_str())
                    .is_none_or(|s| s.role != hgl_ai_proto::Role::Controller)
            {
                return Err("PR review imports require a controller inbox turn".into());
            }
            if !cfg.github.landing_via_sudo {
                return Err("the bridge has landing_via_sudo disabled".into());
            }
            (publishers.stage_review)(seat.clone(), request).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_bridge::note_send::{Endpoint, submit};
    #[cfg(feature = "integration-tests")]
    use hgl_ai_proto::Family;
    use hgl_ai_proto::{NotePriority, TaskClass};
    #[cfg(feature = "integration-tests")]
    use hgl_ai_tree::testing::{commit, git, remote};
    use tokio::sync::watch;

    use crate::fake::FakeBus;

    fn seat(name: &str) -> Seat {
        Seat::new(name).unwrap()
    }

    fn task_file(review: bool, branch: &str, head: Option<String>, start: &str) -> TaskFile {
        serde_json::from_value(serde_json::json!({
            "seat": "w1", "repo": "demo", "issue": 1, "review": review,
            "head": head, "branch": branch, "base": "origin/main",
            "main": "a".repeat(40), "start": start, "created_at": "20261203T000000Z",
            "families": ["gpt", "claude", "gpt"],
        }))
        .unwrap()
    }

    fn ready_draft() -> Draft {
        Draft {
            over_cap: None,
            second_task: None,
            to: seat("controller"),
            kind: Kind::Ready,
            priority: NotePriority::Normal,
            body: "[gpt] Ready\n".into(),
            class: None,
            branch: None,
            base: None,
            repo: Some("wrong".into()),
            issue: Some(99),
            head: Some("f".repeat(40)),
            from: Some(Seat::owner()),
            review: None,
        }
    }

    #[cfg(feature = "integration-tests")]
    struct Fixture {
        _tmp: tempfile::TempDir,
        bare: PathBuf,
        git: Git,
        seed: PathBuf,
        branch: String,
        head: String,
        bus: FakeBus,
    }

    #[cfg(feature = "integration-tests")]
    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let git = git(tmp.path());
        let (bare, seed) = remote(&git, tmp.path(), "demo");
        let branch = "q1-work".to_string();
        git.run(&seed, ["checkout", "--quiet", "-b", &branch])
            .unwrap();
        let head = commit(&git, &seed, "work.txt", "work\n", "work");
        git.run(&seed, ["push", "--quiet", "origin", &branch])
            .unwrap();
        Fixture {
            _tmp: tmp,
            bare,
            git,
            seed,
            branch,
            head: head.clone(),
            bus: FakeBus::default(),
        }
    }

    #[cfg(feature = "integration-tests")]
    fn context(f: &Fixture, task: Option<TaskFile>) -> TurnContext {
        TurnContext {
            seat: seat("w1"),
            task,
            set: Vec::new(),
            checkout: f.seed.clone(),
            git: f.git.clone(),
            branch_prefix: String::new(),
            owner: "o".into(),
            repo_owners: std::collections::BTreeMap::new(),
            family: "gpt".into(),
            model: "gpt-6.2-sol".into(),
            runtime: "codex".into(),
            effort: None,
            controller: seat("controller"),
            coord: None,
            role: hgl_ai_proto::Role::Reviewer,
            ready_destination: None,
            land_check: None,
            handed_on: AtomicBool::default(),
            ready_sent: Mutex::default(),
        }
    }

    fn task_ready_context(g: &hgl_ai_config::Github, head: &str) -> TurnContext {
        let controller = seat(&g.controller);
        // A fixed task head exercises the stamped send without running Git.
        TurnContext {
            seat: seat("w1"),
            task: Some(task_file(true, "branch", Some(head.to_owned()), head)),
            set: Vec::new(),
            checkout: PathBuf::new(),
            git: Git::default(),
            branch_prefix: String::new(),
            owner: "o".into(),
            repo_owners: Default::default(),
            family: "gpt".into(),
            model: "test".into(),
            runtime: "codex".into(),
            effort: None,
            controller: controller.clone(),
            coord: g.coordinator(false).ok(),
            role: hgl_ai_proto::Role::Implementor,
            ready_destination: Some(
                g.review_destination("demo", &controller)
                    .map_err(|e| e.to_string()),
            ),
            land_check: None,
            handed_on: Default::default(),
            ready_sent: Default::default(),
        }
    }

    // This checks authentication over loopback. A paused runtime can advance
    // the exchange deadline while the socket is waiting for the OS.
    #[tokio::test]
    async fn thread_resolver_authenticates_the_controller_inbox_before_calling_the_writer() {
        use hgl_ai_bridge::note_send::submit_resolution;
        let mut cfg = hgl_ai_config::Config::new("test");
        cfg.github.controller = "lead".into();
        cfg.seats.push(
            serde_json::from_value(serde_json::json!({
                "name":"lead", "role":"controller", "runtime":"codex", "headless":true
            }))
            .unwrap(),
        );
        let bus = FakeBus::default();
        let policy = NotePublishers {
            assign: |_, _, _, _| unreachable!(),
            stage_review: |_, _| unreachable!(),
            route_review: |_, _| unreachable!(),
            owner_approval: |_, _| unreachable!(),
            resolve_thread: |_, _, sender, draft| {
                assert_eq!(sender, &seat("lead"));
                assert_eq!(draft.thread, 42);
                Box::pin(async {
                    Ok(ThreadOutcome::FindingChanged {
                        during: "closure".into(),
                        reply_acknowledged: true,
                    })
                })
            },
        };
        let draft = Resolve {
            repo: "demo".into(),
            pr: 7,
            thread: 42,
            head: "a".repeat(40),
            reply: "fixed".into(),
        };
        let send = async |context: &TurnContext, valid: bool, draft: Resolve| {
            let handler = TurnHandler {
                context,
                config_path: Some(std::path::Path::new("config.toml")),
                publishers: Some((&cfg, policy)),
                bus: &bus,
                review: None,
            };
            let endpoint = Endpoint::bind().await.unwrap();
            let (stop, rx) = watch::channel(false);
            let client = async {
                let token = if valid { endpoint.token() } else { "wrong" };
                let result = submit_resolution(&endpoint.address(), token, draft).await;
                stop.send(true).unwrap();
                result
            };
            tokio::join!(endpoint.serve(rx, &handler), client).1
        };
        let mut ctx = task_ready_context(&cfg.github, &draft.head);
        ctx.task = None;
        assert_eq!(
            send(&ctx, true, draft.clone()).await.unwrap(),
            ThreadOutcome::Forbidden
        );
        ctx.seat = ctx.controller.clone();
        ctx.role = hgl_ai_proto::Role::Controller;
        assert!(
            send(&ctx, false, draft.clone())
                .await
                .unwrap_err()
                .contains("token")
        );
        assert!(
            send(
                &ctx,
                true,
                Resolve {
                    head: "abc".into(),
                    ..draft.clone()
                }
            )
            .await
            .is_err()
        );
        assert_eq!(
            send(&ctx, true, draft).await.unwrap(),
            ThreadOutcome::FindingChanged {
                during: "closure".into(),
                reply_acknowledged: true,
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_controller_inbox_can_stage_a_pr_as_its_own_seat() {
        let mut cfg = hgl_ai_config::Config::new("test");
        cfg.github.controller = "lead".into();
        cfg.github.landing_via_sudo = true;
        cfg.seats.push(
            serde_json::from_value(serde_json::json!({
                "name": "lead", "role": "controller", "runtime": "codex", "headless": true
            }))
            .unwrap(),
        );
        let bus = FakeBus::default();
        let policy = NotePublishers {
            resolve_thread: |_, _, _, _| unreachable!(),
            owner_approval: |_, _| unreachable!(),
            assign: |_, _, _, _| unreachable!(),
            route_review: |_, _| unreachable!(),
            stage_review: |sender, request| {
                Box::pin(async move {
                    assert_eq!(sender, seat("lead"));
                    assert_eq!(request.source_repo(), "source");
                    Ok(73)
                })
            },
        };
        let request = PrRecipe {
            repo: "demo".into(),
            source_repo: Some("source".into()),
            pr: 7,
            head: "a".repeat(40),
        };
        let stage = async |context: &TurnContext, config: &hgl_ai_config::Config| {
            TurnHandler {
                config_path: None,
                context,
                publishers: Some((config, policy)),
                bus: &bus,
                review: None,
            }
            .import_pr_review(request.clone())
            .await
        };
        let mut ctx = task_ready_context(&cfg.github, &request.head);
        ctx.seat = ctx.controller.clone();
        assert!(stage(&ctx, &cfg).await.is_err());
        ctx.task = None;
        assert_eq!(stage(&ctx, &cfg).await.unwrap(), 73);
        cfg.github.landing_via_sudo = false;
        assert!(stage(&ctx, &cfg).await.is_err());
        cfg.github.landing_via_sudo = true;
        cfg.seats[0].role = hgl_ai_proto::Role::Implementor;
        assert!(stage(&ctx, &cfg).await.is_err());
        cfg.seats[0].role = hgl_ai_proto::Role::Controller;
        ctx.seat = seat("w1");
        assert!(stage(&ctx, &cfg).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn already_routed_ready_must_fit_the_controller_inbox() {
        let mut g = hgl_ai_config::Github::default();
        g.repos.push("demo".into());
        g.review_pools.insert(
            "demo".into(),
            hgl_ai_config::ReviewPool {
                seats: vec![seat("r1")],
                ..Default::default()
            },
        );
        let head = "a".repeat(40);
        let ctx = task_ready_context(&g, &head);
        let coord = seat("coord");
        let mut envelope = Note::new(seat("w1"), coord.clone(), Kind::Ready, "Ready: demo#7");
        envelope.repo = Some("demo".into());
        envelope.issue = 1;
        envelope.head = Some(head);
        let space = hgl_ai_bus::MAX_NOTE_BYTES - serde_json::to_vec(&envelope).unwrap().len();
        envelope.body.insert_str(0, &" ".repeat(space));
        hgl_ai_bus::check_note(&envelope).unwrap();
        envelope.recipient = ctx.controller.clone();
        assert!(hgl_ai_bus::check_note(&envelope).is_err());

        let bus = FakeBus::default();
        let draft = Draft {
            to: coord,
            body: envelope.body,
            ..ready_draft()
        };
        let err = ctx.send(&bus, draft).await.unwrap_err();
        assert!(err.contains("bytes encoded"), "{err}");
        assert!(bus.sent().is_empty());
        assert!(!ctx.handed_on.load(Ordering::Relaxed));
    }

    #[tokio::test(start_paused = true)]
    async fn the_endpoint_checks_direct_receipts_and_inbox_readys_before_publication() {
        let cfg = hgl_ai_config::Config::new("test");
        let policy = NotePublishers {
            resolve_thread: |_, _, _, _| unreachable!(),
            owner_approval: |_, _| unreachable!(),
            assign: |_, _, _, _| unreachable!(),
            stage_review: |_, _| unreachable!(),
            route_review: |_, note| {
                assert_eq!(note.repo.as_deref(), Some("demo"));
                assert_eq!(note.issue, 1);
                Err("route refused".into())
            },
        };
        let mut ctx = task_ready_context(&cfg.github, &"a".repeat(40));
        let bus = FakeBus::default();
        let publishers = Some((&cfg, policy));
        let receipt = Draft {
            kind: Kind::Receipt,
            ..ready_draft()
        };
        assert_eq!(
            ctx.publish(&bus, receipt, publishers).await.unwrap_err(),
            "route refused"
        );
        assert!(bus.sent().is_empty());
        // The task Ready already has its checked destination.
        ctx.publish(&bus, ready_draft(), publishers).await.unwrap();
        ctx.task = None;
        ctx.ready_destination = None;
        let inbox = Draft {
            repo: Some("demo".into()),
            issue: Some(1),
            ..ready_draft()
        };
        assert_eq!(
            ctx.publish(&bus, inbox, publishers).await.unwrap_err(),
            "route refused"
        );
        assert_eq!(bus.sent().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn task_ready_send_and_completion_share_the_checked_route() {
        let head = "a".repeat(40);
        let posted = crate::PostedReady {
            pr: 7,
            head: head.clone(),
        };
        let mut g = hgl_ai_config::Github::default();
        g.repos.push("demo".into());
        for automatic in [false, true] {
            if automatic {
                g.review_pools.insert(
                    "demo".into(),
                    hgl_ai_config::ReviewPool {
                        seats: vec![seat("r1")],
                        ..Default::default()
                    },
                );
            }
            for coord in ["coord", "controller", "owner", "all", "bad seat"] {
                g.coord_seat = coord.into();
                let mut drafts = vec![(Kind::Ready, "controller"), (Kind::Note, "controller")];
                if matches!(coord, "coord" | "all") {
                    drafts.push((Kind::Ready, coord));
                }
                for (kind, recipient) in drafts {
                    let bus = FakeBus::default();
                    let ctx = task_ready_context(&g, &head);
                    let sent = ctx
                        .send(
                            &bus,
                            Draft {
                                kind,
                                to: seat(recipient),
                                body: "[codex] Ready: demo#7".into(),
                                ..ready_draft()
                            },
                        )
                        .await;
                    let failure = ctx.unconfirmed_ready("demo", &posted);
                    if kind == Kind::Ready && automatic && coord != "coord" {
                        assert!(sent.unwrap_err().contains("github.coord_seat"));
                        assert!(failure.unwrap().contains("github.coord_seat"));
                        assert!(bus.sent().is_empty());
                        assert!(!ctx.handed_on.load(Ordering::Relaxed));
                    } else {
                        let to = if automatic && kind == Kind::Ready {
                            "coord"
                        } else {
                            "controller"
                        };
                        assert_eq!(sent.unwrap().note.recipient.as_str(), to);
                        assert!(failure.is_none(), "{failure:?}");
                        assert!(ctx.handed_on.load(Ordering::Relaxed));
                    }
                }
            }
        }
    }

    /// hgl-ai#1864: what counts as handing a task on.
    #[test]
    fn only_a_note_that_moves_or_resolves_the_task_hands_it_on() {
        let note = |to: &str, kind: Kind, body: &str| {
            Note::new(seat("w1"), seat(to), kind, body.to_string())
        };
        let boss = seat("controller");
        for (kind, body) in [
            (Kind::Ready, "x"),
            (Kind::Blocked, "x"),
            (Kind::Done, "x"),
            (Kind::Receipt, "x"),
            (Kind::Question, "which?"),
            (Kind::Note, "Ready: demo#1 head abc"),
            (Kind::Note, "Blocked: no SDK"),
            (Kind::Note, "[codex] Ready"),
            (Kind::Note, "[codex] Ready\nhead abc"),
            (Kind::Note, "[codex] Ready: demo#1 head abc"),
            (Kind::Note, "[claude] (architect) Signoff: demo#1"),
        ] {
            assert!(
                hands_on(&note("controller", kind, body), &boss, None),
                "{body}"
            );
            assert!(
                !hands_on(&note("w2", kind, body), &boss, None),
                "w2: {body}"
            );
        }
        for (kind, body) in [
            (Kind::Note, "the disk is filling"),
            (Kind::Note, "Ready to start on it"),
            (Kind::Note, "[codex] Ready to start on it"),
            (Kind::Note, "[codex] Ready to start investigating"),
            (Kind::Note, "Done with step one, continuing"),
            (Kind::Note, "[claude] Readying the branch"),
            (Kind::Note, "progress\nReady: not the first line"),
            (Kind::Answer, "Ready: an answer"),
        ] {
            assert!(
                !hands_on(&note("controller", kind, body), &boss, None),
                "{body}"
            );
        }
        let coord = seat("coord");
        for kind in [Kind::Ready, Kind::Receipt] {
            assert!(!hands_on(
                &note("all", kind, "x"),
                &boss,
                Some(&Seat::broadcast())
            ));
        }
        assert!(hands_on(
            &note("coord", Kind::Ready, "x"),
            &boss,
            Some(&coord)
        ));
        assert!(hands_on(
            &note("coord", Kind::Receipt, "x"),
            &boss,
            Some(&coord)
        ));
        assert!(!hands_on(
            &note("coord", Kind::Note, "Ready: x"),
            &boss,
            Some(&coord)
        ));
        assert!(hands_on(&note("w2", Kind::Assign, "take it"), &boss, None));
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn a_task_turn_stamps_the_task_and_drops_every_claim() {
        let f = fixture();
        f.bus
            .set_state("main", &format!("demo main {}\n", "b".repeat(40)));
        let ctx = context(&f, Some(task_file(false, &f.branch, None, &f.head)));
        let sent = ctx.send(&f.bus, ready_draft()).await.unwrap();
        assert_eq!(sent.seq, 1);
        assert!(!sent.duplicate);
        assert_eq!(sent.note.sender, seat("w1"));
        assert_eq!(sent.note.recipient, seat("controller"));
        assert_eq!(sent.note.repo.as_deref(), Some("demo"));
        assert_eq!(sent.note.issue, 1);
        assert_eq!(sent.note.head.as_deref(), Some(f.head.as_str()));
        let authors = sent.note.ready_authors.as_ref().unwrap();
        assert_eq!(authors.task.issue, 1);
        assert_eq!(authors.families, [Family::Claude, Family::Gpt]);
        assert_eq!(sent.main, Some("b".repeat(40)));
        assert_eq!(sent.family, "gpt");
        assert_eq!(sent.model, "gpt-6.2-sol");
        assert_eq!(sent.runtime, "codex");
        let sent_notes = f.bus.sent();
        assert_eq!(sent_notes.len(), 1);
        assert_eq!(sent_notes[0], sent.note);
        assert_eq!(
            f.bus.events_published(),
            [hgl_ai_proto::Event::for_note(&sent.note).unwrap()]
        );
        assert!(sent.stamped().contains("demo#1 head="));
        assert!(sent.stamped().contains("main="));
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn an_event_publish_failure_does_not_undo_an_acknowledged_ready() {
        let f = fixture();
        f.bus.fail_event_publishes(1);
        let ctx = context(&f, Some(task_file(false, &f.branch, None, &f.head)));
        let sent = ctx.send(&f.bus, ready_draft()).await.unwrap();
        assert_eq!(f.bus.sent(), [sent.note]);
        assert!(f.bus.events_published().is_empty());
    }

    #[tokio::test]
    async fn a_turn_with_no_task_keeps_the_explicit_target_and_the_bridge_sender() {
        let tmp = tempfile::tempdir().unwrap();
        let bus = FakeBus::default();
        let ctx = TurnContext {
            seat: seat("controller"),
            task: None,
            set: Vec::new(),
            checkout: tmp.path().to_path_buf(),
            git: Git::default(),
            branch_prefix: String::new(),
            owner: "o".into(),
            repo_owners: std::collections::BTreeMap::new(),
            family: "claude".into(),
            model: "claude-opus-5-5".into(),
            runtime: "claude".into(),
            effort: None,
            controller: seat("controller"),
            coord: None,
            role: hgl_ai_proto::Role::Reviewer,
            ready_destination: None,
            land_check: None,
            handed_on: AtomicBool::default(),
            ready_sent: Mutex::default(),
        };
        let head = "c".repeat(40);
        let draft = Draft {
            over_cap: None,
            second_task: None,
            to: seat("r1"),
            kind: Kind::Review,
            priority: NotePriority::Normal,
            body: "[claude] Review\n".into(),
            class: None,
            branch: None,
            base: None,
            repo: Some("alpha".into()),
            issue: Some(9),
            head: Some(head.clone()),
            from: Some(Seat::owner()),
            review: None,
        };
        let sent = ctx.send(&bus, draft).await.unwrap();
        assert_eq!(sent.note.sender, seat("controller"));
        assert_eq!(sent.note.repo.as_deref(), Some("alpha"));
        assert_eq!(sent.note.issue, 9);
        assert_eq!(sent.note.head, Some(head));
        assert!(sent.note.ready_authors.is_none());
        assert_eq!(sent.main, None);
    }

    /// hgl-ai#1587: a seat name may start with a digit, and its Ready keeps its event.
    #[tokio::test]
    async fn a_digit_leading_seat_ready_publishes_its_event() {
        let tmp = tempfile::tempdir().unwrap();
        let bus = FakeBus::default();
        let ctx = TurnContext {
            seat: seat("9w"),
            task: None,
            set: Vec::new(),
            checkout: tmp.path().to_path_buf(),
            git: Git::default(),
            branch_prefix: String::new(),
            owner: "o".into(),
            repo_owners: std::collections::BTreeMap::new(),
            family: "claude".into(),
            model: "claude-opus-5-5".into(),
            runtime: "claude".into(),
            effort: None,
            controller: seat("controller"),
            coord: None,
            role: hgl_ai_proto::Role::Reviewer,
            ready_destination: None,
            land_check: None,
            handed_on: AtomicBool::default(),
            ready_sent: Mutex::default(),
        };
        let draft = Draft {
            repo: Some("alpha".into()),
            issue: Some(9),
            ..ready_draft()
        };
        let sent = ctx.send(&bus, draft).await.unwrap();
        assert_eq!(sent.note.sender, seat("9w"));
        let events = bus.events_published();
        assert_eq!(events, [hgl_ai_proto::Event::for_note(&sent.note).unwrap()]);
        assert_eq!(events[0].by, "9w");
    }

    #[tokio::test(start_paused = true)]
    async fn the_bridge_checks_the_stamped_land_ask_before_publishing() {
        struct Stale;
        impl LandCheck for Stale {
            fn check<'a>(
                &'a self,
                note: &'a Note,
            ) -> futures::future::BoxFuture<'a, Result<(), String>> {
                assert_eq!(note.sender, seat("controller"));
                assert_eq!(note.issue, 7);
                Box::pin(async { Err("stale build 2333a1".into()) })
            }
        }
        let ctx = TurnContext {
            seat: seat("controller"),
            task: None,
            set: Vec::new(),
            checkout: PathBuf::new(),
            git: Git::default(),
            branch_prefix: String::new(),
            owner: "o".into(),
            repo_owners: std::collections::BTreeMap::new(),
            family: "gpt".into(),
            model: "model".into(),
            runtime: "codex".into(),
            effort: None,
            controller: seat("controller"),
            coord: None,
            role: hgl_ai_proto::Role::Reviewer,
            ready_destination: None,
            land_check: Some(std::sync::Arc::new(Stale)),
            handed_on: AtomicBool::default(),
            ready_sent: Mutex::default(),
        };
        let mut draft = ready_draft();
        draft.kind = Kind::Note;
        draft.to = seat("operator");
        draft.repo = Some("demo".into());
        draft.issue = Some(7);
        draft.body = format!("Land: demo#7 head {}\nBuilds: 2333a1", "f".repeat(40));
        let bus = FakeBus::default();
        assert_eq!(
            ctx.send(&bus, draft).await.unwrap_err(),
            "stale build 2333a1"
        );
        assert!(bus.sent().is_empty());
        assert!(bus.events_published().is_empty());
    }

    /// hgl-ai#2275: the Land check gets its own bound. A check as slow as the one that
    /// broke the 60 s exchange still publishes; one past the bound is refused before
    /// publication, so the refusal is certain.
    #[tokio::test(start_paused = true)]
    async fn a_slow_land_check_publishes_and_an_expired_one_publishes_nothing() {
        struct Gated(tokio::sync::Notify);
        impl LandCheck for Gated {
            fn check<'a>(
                &'a self,
                _: &'a Note,
            ) -> futures::future::BoxFuture<'a, Result<(), String>> {
                Box::pin(async {
                    self.0.notified().await;
                    Ok(())
                })
            }
        }
        let check = std::sync::Arc::new(Gated(tokio::sync::Notify::new()));
        let ctx = TurnContext {
            seat: seat("controller"),
            task: None,
            set: Vec::new(),
            checkout: PathBuf::new(),
            git: Git::default(),
            branch_prefix: String::new(),
            owner: "o".into(),
            repo_owners: std::collections::BTreeMap::new(),
            family: "gpt".into(),
            model: "model".into(),
            runtime: "codex".into(),
            effort: None,
            controller: seat("controller"),
            coord: None,
            role: hgl_ai_proto::Role::Reviewer,
            ready_destination: None,
            land_check: Some(check.clone()),
            handed_on: AtomicBool::default(),
            ready_sent: Mutex::default(),
        };
        let mut draft = ready_draft();
        draft.kind = Kind::Note;
        draft.to = seat("operator");
        draft.repo = Some("demo".into());
        draft.issue = Some(7);
        draft.body = format!("Land: demo#7 head {}\nBuilds: 2333a1", "f".repeat(40));
        let bus = FakeBus::default();
        let (sent, ()) = tokio::join!(ctx.send(&bus, draft.clone()), async {
            // The 15 Dec scan took 64 to 78 s.
            tokio::time::advance(std::time::Duration::from_secs(80)).await;
            check.0.notify_one();
        });
        assert_eq!(sent.unwrap().note.body.trim_end(), draft.body);
        assert_eq!(bus.sent().len(), 1);

        // Nothing releases this check: paused time runs out its bound.
        let error = ctx.send(&bus, draft).await.unwrap_err();
        assert!(error.contains("nothing was published"), "{error}");
        assert!(
            error.contains(&LAND_CHECK_TIMEOUT.as_secs().to_string()),
            "{error}"
        );
        assert_eq!(bus.sent().len(), 1);
    }

    /// hgl-ai#2275 r1: a hub that stored the ask but lost its acknowledgement is an
    /// unknown outcome, never a refusal. An explicit rejection stays a refusal.
    #[tokio::test]
    async fn a_lost_hub_ack_is_an_unknown_outcome_and_a_rejection_a_refusal() {
        struct Passes;
        impl LandCheck for Passes {
            fn check<'a>(
                &'a self,
                _: &'a Note,
            ) -> futures::future::BoxFuture<'a, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
        }
        let ctx = TurnContext {
            seat: seat("controller"),
            task: None,
            set: Vec::new(),
            checkout: PathBuf::new(),
            git: Git::default(),
            branch_prefix: String::new(),
            owner: "o".into(),
            repo_owners: std::collections::BTreeMap::new(),
            family: "gpt".into(),
            model: "model".into(),
            runtime: "codex".into(),
            effort: None,
            controller: seat("controller"),
            coord: None,
            role: hgl_ai_proto::Role::Controller,
            ready_destination: None,
            land_check: Some(std::sync::Arc::new(Passes)),
            handed_on: AtomicBool::default(),
            ready_sent: Mutex::default(),
        };
        let mut draft = ready_draft();
        draft.kind = Kind::Note;
        draft.to = seat("operator");
        draft.repo = Some("demo".into());
        draft.issue = Some(7);
        draft.body = format!("Land: demo#7 head {}", "f".repeat(40));
        let bus = FakeBus::default();
        bus.unconfirm_sends(Kind::Note, 1);
        let unknown = ctx.send(&bus, draft.clone()).await.unwrap_err();
        assert!(unknown.contains("outcome unknown"), "{unknown}");
        assert!(unknown.contains("hgl-ai land pending"), "{unknown}");
        assert!(!unknown.contains("refused"), "{unknown}");
        assert_eq!(bus.sent().len(), 1, "the hub stored the ask");

        bus.fail_sends(Kind::Note, 1);
        let refused = ctx.send(&bus, draft).await.unwrap_err();
        assert!(refused.starts_with("the hub refused the note"), "{refused}");
        assert_eq!(bus.sent().len(), 1);
    }

    /// hgl-ai#1944: a Land ask whose body head disagrees with the stamped task head is
    /// refused before publishing, even without a live LandCheck.
    #[tokio::test]
    async fn a_land_ask_disagreeing_with_a_stamped_head_is_refused() {
        let stale = "6d027623".repeat(5);
        let fresh = "4e888802".repeat(5);
        let mut task = task_file(true, "review/pr", Some(stale.clone()), &stale);
        task.repo = "hgl-ai".into();
        task.issue = 1872;
        let ctx = TurnContext {
            seat: seat("controller"),
            task: Some(task),
            set: Vec::new(),
            checkout: PathBuf::new(),
            git: Git::default(),
            branch_prefix: String::new(),
            owner: "o".into(),
            repo_owners: std::collections::BTreeMap::new(),
            family: "claude".into(),
            model: "model".into(),
            runtime: "claude".into(),
            effort: None,
            controller: seat("controller"),
            coord: None,
            role: hgl_ai_proto::Role::Reviewer,
            ready_destination: None,
            land_check: None,
            handed_on: AtomicBool::default(),
            ready_sent: Mutex::default(),
        };
        let mut draft = ready_draft();
        draft.kind = Kind::Note;
        draft.to = seat("operator");
        draft.repo = Some("hgl-ai".into());
        draft.issue = Some(1872);
        draft.head = Some(fresh.clone());
        draft.body = format!("Land: hgl-ai#1872 head {fresh}, clean receipt\n");
        let bus = FakeBus::default();
        let err = ctx.send(&bus, draft).await.unwrap_err();
        assert!(
            err.contains(&fresh) && err.contains(&stale),
            "should refuse naming both heads: {err}"
        );
        assert!(bus.sent().is_empty());
    }

    /// hgl-ai#1709 (hgl_std#9, hgl-ai#1696): a re-review asked for in a prose note left
    /// the reviewer's task at the earlier head, so the typed receipt at the new head was
    /// refused. The bridge refuses that note, names `--kind review`, and publishes nothing.
    #[tokio::test]
    async fn a_review_request_sent_as_a_note_is_refused_and_names_kind_review() {
        let tmp = tempfile::tempdir().unwrap();
        let bus = FakeBus::default();
        let ctx = TurnContext {
            seat: seat("controller"),
            task: None,
            set: Vec::new(),
            checkout: tmp.path().to_path_buf(),
            git: Git::default(),
            branch_prefix: String::new(),
            owner: "o".into(),
            repo_owners: std::collections::BTreeMap::new(),
            family: "claude".into(),
            model: "claude-opus-5-5".into(),
            runtime: "claude".into(),
            effort: None,
            controller: seat("controller"),
            coord: None,
            role: hgl_ai_proto::Role::Reviewer,
            ready_destination: None,
            land_check: None,
            handed_on: AtomicBool::default(),
            ready_sent: Mutex::default(),
        };
        let head = "4a3a5337".repeat(5);
        let draft = |kind| Draft {
            over_cap: None,
            second_task: None,
            to: seat("r5"),
            kind,
            priority: NotePriority::Normal,
            body: format!("[claude] Review request: hgl_std#9 at {head}\n"),
            class: None,
            branch: None,
            base: None,
            repo: Some("hgl_std".into()),
            issue: Some(9),
            head: Some(head.clone()),
            from: None,
            review: None,
        };
        let err = ctx.send(&bus, draft(Kind::Note)).await.unwrap_err();
        assert!(err.contains("--kind review"), "{err}");
        assert!(bus.sent().is_empty());
        assert!(bus.events_published().is_empty());
        let sent = ctx.send(&bus, draft(Kind::Review)).await.unwrap();
        assert_eq!(sent.note.head, Some(head.clone()));
        assert_eq!(bus.sent(), [sent.note]);

        // hgl-ai#1798: the stamp `hgl-ai note send` made goes with a review request, and
        // with no other kind; an invalid one is refused.
        let stamp = hgl_ai_proto::ReviewStamp {
            stream: None,
            earlier_scope: None,
            review_base: None,
            round: 2,
            earlier: Some("d".repeat(40)),
            findings: vec![],
            set: None,
        };
        let stamped = |kind, stamp: &hgl_ai_proto::ReviewStamp| Draft {
            review: Some(stamp.clone()),
            ..draft(kind)
        };
        let sent = ctx.send(&bus, stamped(Kind::Review, &stamp)).await.unwrap();
        assert_eq!(sent.note.review.as_ref(), Some(&stamp));
        let sent = ctx
            .send(&bus, stamped(Kind::Question, &stamp))
            .await
            .unwrap();
        assert_eq!(sent.note.review, None, "no other kind carries a round");
        let bad = hgl_ai_proto::ReviewStamp { round: 1, ..stamp };
        let err = ctx
            .send(&bus, stamped(Kind::Review, &bad))
            .await
            .unwrap_err();
        assert!(err.contains("review stamp"), "{err}");
    }

    #[tokio::test]
    async fn a_reviewer_stamps_the_assigned_head_not_the_merge_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let bus = FakeBus::default();
        let assigned = "d".repeat(40);
        let ctx = TurnContext {
            seat: seat("r1"),
            task: Some(task_file(
                true,
                "review/pr",
                Some(assigned.clone()),
                &assigned,
            )),
            set: Vec::new(),
            checkout: tmp.path().to_path_buf(),
            git: Git::default(),
            branch_prefix: String::new(),
            owner: "o".into(),
            repo_owners: std::collections::BTreeMap::new(),
            family: "claude".into(),
            model: "claude-opus-5-5".into(),
            runtime: "claude".into(),
            effort: None,
            controller: seat("controller"),
            coord: None,
            role: hgl_ai_proto::Role::Reviewer,
            ready_destination: None,
            land_check: None,
            handed_on: AtomicBool::default(),
            ready_sent: Mutex::default(),
        };
        let draft = Draft {
            over_cap: None,
            second_task: None,
            to: seat("controller"),
            kind: Kind::Receipt,
            priority: NotePriority::Normal,
            body: "{\"verdict\":\"clean\"}".into(),
            class: None,
            branch: None,
            base: None,
            repo: Some("wrong".into()),
            issue: Some(8),
            head: Some("e".repeat(40)),
            from: Some(Seat::owner()),
            review: None,
        };
        let sent = ctx.send(&bus, draft).await.unwrap();
        assert_eq!(sent.note.sender, seat("r1"));
        assert_eq!(sent.note.repo.as_deref(), Some("demo"));
        assert_eq!(sent.note.issue, 1);
        assert_eq!(sent.note.head, Some(assigned));
        assert_eq!(sent.main, Some("a".repeat(40)));
    }

    /// hgl-ai#1769, the second member's receipt (note 66800 on the issue): in a review set
    /// turn a receipt naming another member is stamped with that member's pull request,
    /// head and main; one naming the turn's own task, or none, keeps the turn's.
    #[tokio::test]
    async fn a_set_receipt_is_stamped_from_the_member_it_names() {
        let tmp = tempfile::tempdir().unwrap();
        let bus = FakeBus::default();
        let own = "d".repeat(40);
        let mut member = task_file(true, "review/pr", Some("e".repeat(40)), &own);
        member.issue = 2;
        member.seq = Some(42);
        member.stamp = Some(
            serde_json::from_value(serde_json::json!({"round": 1, "stream": "17001"})).unwrap(),
        );
        member.base = "origin/topic".into();
        member.main = Some("b".repeat(40));
        let ctx = TurnContext {
            seat: seat("r1"),
            task: Some(task_file(true, "review/pr", Some(own.clone()), &own)),
            set: vec![member],
            checkout: tmp.path().to_path_buf(),
            git: Git::default(),
            branch_prefix: String::new(),
            owner: "o".into(),
            repo_owners: std::collections::BTreeMap::new(),
            family: "claude".into(),
            model: "claude-opus-5-5".into(),
            runtime: "claude".into(),
            effort: Some("high".into()),
            controller: seat("controller"),
            coord: None,
            role: hgl_ai_proto::Role::Reviewer,
            ready_destination: None,
            land_check: None,
            handed_on: AtomicBool::default(),
            ready_sent: Mutex::default(),
        };
        let receipt = |body: &str| Draft {
            over_cap: None,
            second_task: None,
            to: seat("controller"),
            kind: Kind::Receipt,
            priority: NotePriority::Normal,
            body: body.into(),
            class: None,
            branch: None,
            base: None,
            repo: None,
            issue: None,
            head: None,
            from: None,
            review: None,
        };
        let sent = ctx
            .send(
                &bus,
                receipt(r#"{"repo":"owner/demo","pr":2,"verdict":"clean"}"#),
            )
            .await
            .unwrap();
        assert_eq!(
            sent.note.receipt_identity,
            Some((ctx.role, ctx.family.clone(), ctx.model.clone()))
        );
        assert_eq!(sent.note.receipt_effort.as_deref(), Some("high"));
        assert_eq!(sent.note.issue, 2);
        assert_eq!(
            sent.note.receipt_checkout,
            Some(Box::new(hgl_ai_proto::ReviewCheckout {
                owner_approval: None,
                stream: Some("17001".into()),
                request: 42,
                base: "origin/topic".into(),
                main: "b".repeat(40)
            }))
        );
        assert_eq!(sent.note.head, Some("e".repeat(40)));
        assert_eq!(sent.main, Some("b".repeat(40)));
        let cfg = hgl_ai_config::Config::new("test");
        let policy = NotePublishers {
            assign: |_, _, _, _| unreachable!(),
            stage_review: |_, _| unreachable!(),
            route_review: |_, _| Ok(()),
            resolve_thread: |_, _, _, _| unreachable!(),
            owner_approval: |_, note| {
                Box::pin(async move {
                    assert_eq!(note.issue, 2);
                    assert_eq!(note.head, Some("e".repeat(40)));
                    assert_eq!(note.receipt_checkout.as_ref().unwrap().owner_approval, None);
                    Some((17, 1))
                })
            },
        };
        let stamped = ctx
            .publish(
                &bus,
                receipt(r#"{"repo":"owner/demo","pr":2,"verdict":"clean","owner_approval":99}"#),
                Some((&cfg, policy)),
            )
            .await
            .unwrap();
        assert_eq!(
            stamped.note.receipt_checkout.unwrap().owner_approval,
            Some(17)
        );
        for body in [
            r#"{"repo":"demo","pr":1,"verdict":"clean"}"#,
            r#"{"repo":"other","pr":2,"verdict":"clean"}"#,
            "not json",
        ] {
            let sent = ctx.send(&bus, receipt(body)).await.unwrap();
            assert_eq!(sent.note.issue, 1, "{body}");
            assert_eq!(sent.note.head, Some(own.clone()));
            assert_eq!(sent.main, Some("a".repeat(40)));
        }
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn ready_refuses_a_dirty_tree() {
        let f = fixture();
        let ctx = context(&f, Some(task_file(false, &f.branch, None, &f.head)));
        std::fs::write(f.seed.join("work.txt"), "uncommitted\n").unwrap();
        let err = ctx.send(&f.bus, ready_draft()).await.unwrap_err();
        assert!(
            err.contains("Ready refused") && err.contains("uncommitted"),
            "{err}"
        );
        assert!(f.bus.sent().is_empty());
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn ready_refuses_a_tree_head_that_is_not_pushed_and_names_both() {
        let f = fixture();
        let ctx = context(&f, Some(task_file(false, &f.branch, None, &f.head)));
        let local = commit(&f.git, &f.seed, "work.txt", "local\n", "local");
        let err = ctx.send(&f.bus, ready_draft()).await.unwrap_err();
        assert!(err.contains("Ready refused"), "{err}");
        assert!(err.contains(&local), "the tree head must be named: {err}");
        assert!(
            err.contains(&f.head),
            "the pushed head must be named: {err}"
        );
        assert!(f.bus.sent().is_empty());
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn ready_refuses_a_branch_with_no_pushed_head() {
        let f = fixture();
        let ctx = context(&f, Some(task_file(false, &f.branch, None, &f.head)));
        f.git
            .run(&f.seed, ["checkout", "--quiet", "-b", "q1-unpushed"])
            .unwrap();
        let local = commit(&f.git, &f.seed, "work.txt", "local\n", "local");
        let err = ctx.send(&f.bus, ready_draft()).await.unwrap_err();
        assert!(
            err.contains("has no pushed head")
                && err.contains("q1-unpushed")
                && err.contains(&local),
            "{err}"
        );
        // A detached checkout is checked against the registered branch.
        let task = task_file(false, "q1-other", None, &f.head);
        f.git
            .run(&f.seed, ["checkout", "--quiet", "--detach", &f.head])
            .unwrap();
        let ctx = context(&f, Some(task));
        let err = ctx.send(&f.bus, ready_draft()).await.unwrap_err();
        assert!(
            err.contains("has no pushed head") && err.contains("q1-other"),
            "{err}"
        );
    }

    /// hgl-ai#2598: a pushed branch of another task is no Ready for this one.
    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn ready_refuses_a_pushed_branch_of_another_task() {
        let f = fixture();
        let ctx = context(&f, Some(task_file(false, &f.branch, None, &f.head)));
        f.git
            .run(&f.seed, ["checkout", "--quiet", "-b", "q999-other"])
            .unwrap();
        commit(&f.git, &f.seed, "other.txt", "other\n", "other");
        f.git
            .run(&f.seed, ["push", "--quiet", "origin", "q999-other"])
            .unwrap();
        let err = ctx.send(&f.bus, ready_draft()).await.unwrap_err();
        assert!(
            err.contains("q999-other") && err.contains("named for task"),
            "{err}"
        );
        assert!(f.bus.sent().is_empty());
    }

    /// hgl-ai#2598: a branch that differs from a pushed sibling only by a trailing
    /// no-break space, or (on Linux) by a final 0xFF byte, is no pushed branch.
    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn ready_refuses_a_branch_whose_name_only_resembles_a_pushed_one() {
        let f = fixture();
        let ctx = context(&f, Some(task_file(false, &f.branch, None, &f.head)));
        f.git
            .run(&f.seed, ["checkout", "--quiet", "-b", "q1-second"])
            .unwrap();
        let second = commit(&f.git, &f.seed, "second.txt", "second\n", "second");
        f.git
            .run(&f.seed, ["push", "--quiet", "origin", "q1-second"])
            .unwrap();
        ctx.send(&f.bus, ready_draft()).await.unwrap();
        let sent = f.bus.sent().len();
        let lookalikes = [
            Some(std::ffi::OsString::from("q1-second\u{a0}")),
            // Other filesystems refuse a ref file name that is not UTF-8.
            #[cfg(target_os = "linux")]
            Some(std::os::unix::ffi::OsStringExt::from_vec(
                b"q1-second\xff".to_vec(),
            )),
        ]
        .into_iter()
        .flatten();
        for name in lookalikes {
            f.git
                .run(
                    &f.seed,
                    [
                        std::ffi::OsString::from("checkout"),
                        "--quiet".into(),
                        "-b".into(),
                        name.clone(),
                        second.clone().into(),
                    ],
                )
                .unwrap();
            let err = ctx.send(&f.bus, ready_draft()).await.unwrap_err();
            assert!(err.contains("Ready refused"), "{name:?}: {err}");
            assert_eq!(f.bus.sent().len(), sent, "{name:?}");
        }
    }

    /// hgl-ai#2598: one task tree, two PR branches. A Ready is checked against the
    /// branch the tree is on, not the registered one, and stale or unpushed heads on
    /// either branch are still refused.
    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn ready_checks_the_checked_out_branch_of_a_second_pr() {
        let f = fixture();
        let ctx = context(&f, Some(task_file(false, &f.branch, None, &f.head)));
        f.git
            .run(&f.seed, ["checkout", "--quiet", "-b", "q1-second"])
            .unwrap();
        // A tag of the same name must not change which branch is read.
        f.git.run(&f.seed, ["tag", "q1-second"]).unwrap();
        let second = commit(&f.git, &f.seed, "second.txt", "second\n", "second");
        // Unpushed: refused against the second branch, naming it.
        let err = ctx.send(&f.bus, ready_draft()).await.unwrap_err();
        assert!(
            err.contains("branch q1-second has no pushed head") && err.contains(&second),
            "{err}"
        );
        f.git
            .run(
                &f.seed,
                ["push", "--quiet", "origin", "refs/heads/q1-second"],
            )
            .unwrap();
        let sent = ctx.send(&f.bus, ready_draft()).await.unwrap();
        assert_eq!(sent.note.head, Some(second.clone()));
        // Stale: origin moves the second branch ahead of the tree.
        let other = f._tmp.path().join("other");
        f.git
            .run(
                f._tmp.path(),
                [
                    "clone".into(),
                    "--quiet".into(),
                    f.bare.as_os_str().to_owned(),
                    other.as_os_str().to_owned(),
                ],
            )
            .unwrap();
        f.git
            .run(&other, ["checkout", "--quiet", "q1-second"])
            .unwrap();
        let pushed = commit(&f.git, &other, "second.txt", "theirs\n", "theirs");
        f.git
            .run(&other, ["push", "--quiet", "origin", "q1-second"])
            .unwrap();
        let err = ctx.send(&f.bus, ready_draft()).await.unwrap_err();
        assert!(
            err.contains("q1-second") && err.contains(&second) && err.contains(&pushed),
            "{err}"
        );
        // Back on the registered branch, its own head is still accepted.
        f.git
            .run(&f.seed, ["checkout", "--quiet", &f.branch])
            .unwrap();
        let sent = ctx.send(&f.bus, ready_draft()).await.unwrap();
        assert_eq!(sent.note.head, Some(f.head.clone()));
    }

    struct OwnedHandler {
        context: TurnContext,
        bus: FakeBus,
    }

    impl Handler for OwnedHandler {
        fn send<'a>(
            &'a self,
            draft: Draft,
        ) -> Pin<Box<dyn Future<Output = Result<Sent, String>> + Send + 'a>> {
            Box::pin(async move { self.context.send(&self.bus, draft).await })
        }
    }

    #[tokio::test]
    async fn the_endpoint_requires_the_turn_token_and_answers_with_the_stamp() {
        let tmp = tempfile::tempdir().unwrap();
        let bus = FakeBus::default();
        let ctx = TurnContext {
            seat: seat("controller"),
            task: None,
            set: Vec::new(),
            checkout: tmp.path().to_path_buf(),
            git: Git::default(),
            branch_prefix: String::new(),
            owner: "o".into(),
            repo_owners: std::collections::BTreeMap::new(),
            family: "claude".into(),
            model: "claude-opus-5-5".into(),
            runtime: "claude".into(),
            effort: None,
            controller: seat("controller"),
            coord: None,
            role: hgl_ai_proto::Role::Reviewer,
            ready_destination: None,
            land_check: None,
            handed_on: AtomicBool::default(),
            ready_sent: Mutex::default(),
        };
        let endpoint = Endpoint::bind().await.unwrap();
        let (address, token) = (endpoint.address(), endpoint.token().to_string());
        let (stop, stopped) = watch::channel(false);
        let handler = OwnedHandler {
            context: ctx,
            bus: bus.clone(),
        };
        let server = tokio::spawn(async move { endpoint.serve(stopped, &handler).await });
        let draft = Draft {
            over_cap: None,
            second_task: None,
            to: seat("w1"),
            kind: Kind::Assign,
            priority: NotePriority::High,
            body: "take it\n".into(),
            class: Some(TaskClass::Complex),
            branch: None,
            base: None,
            repo: Some("alpha".into()),
            issue: Some(17),
            head: None,
            from: Some(Seat::owner()),
            review: None,
        };
        let err = submit(&address, "not-the-token", draft.clone())
            .await
            .unwrap_err();
        assert!(err.contains("token"), "{err}");
        let sent = submit(&address, &token, draft).await.unwrap();
        assert_eq!(sent.note.sender, seat("controller"));
        assert_eq!(sent.note.kind, Kind::Assign);
        assert_eq!(sent.note.class, Some(TaskClass::Complex));
        assert_eq!(sent.note.issue, 17);
        assert_eq!(sent.seq, 1);
        stop.send(true).unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn submit_refuses_an_endpoint_off_loopback() {
        let draft = ready_draft();
        let err = submit("192.0.2.10:9", "token", draft).await.unwrap_err();
        assert!(err.contains("not loopback"), "{err}");
    }

    /// hgl-ai#876 r5: no token rather than a predictable one when OS randomness fails.

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn ready_refuses_when_origin_has_moved_ahead_and_names_both() {
        let f = fixture();
        let ctx = context(&f, Some(task_file(false, &f.branch, None, &f.head)));
        // Another writer pushes the branch while this tree stands at the old head.
        let other = f._tmp.path().join("other");
        f.git
            .run(
                f._tmp.path(),
                [
                    "clone".into(),
                    "--quiet".into(),
                    f.bare.as_os_str().to_owned(),
                    other.as_os_str().to_owned(),
                ],
            )
            .unwrap();
        f.git
            .run(&other, ["checkout", "--quiet", &f.branch])
            .unwrap();
        let pushed = commit(&f.git, &other, "work.txt", "theirs\n", "theirs");
        f.git
            .run(&other, ["push", "--quiet", "origin", &f.branch])
            .unwrap();
        let err = ctx.send(&f.bus, ready_draft()).await.unwrap_err();
        assert!(err.contains(&f.head), "the tree head must be named: {err}");
        assert!(
            err.contains(&pushed),
            "the pushed head must be named: {err}"
        );
    }

    /// hgl-ai#1945: confirmed Ready matching requires hub acknowledgement, proper recipient,
    /// matching repo, positive PR binding (no wildcard), and matching full head.
    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn confirmed_ready_requires_positive_pr_binding() {
        let f = fixture();
        let head = f.head.clone();
        let other_head = "9".repeat(40);
        let boss = seat("controller");
        let coord = seat("claude");

        // 1. Task is issue #1 (PR #1943): Ready naming another repo, another owner,
        //    another PR, no PR, or another head must NOT match PR #1943.
        for body in [
            "[codex] Ready: other#17\n",
            "[codex] Ready: unrelated/demo#1943\n",
            "[codex] Ready: demo#9999\n",
            "[codex] Ready\n",
            "[codex] Ready: all green\n",
            &format!("[codex] Ready: demo#1943 at {other_head}\n"),
        ] {
            let ctx = context(&f, Some(task_file(false, &f.branch, None, &head)));
            let mut draft = ready_draft();
            draft.body = body.into();
            ctx.send(&f.bus, draft).await.unwrap();
            assert!(
                !ctx.has_confirmed_ready_for("demo", 1943, &head),
                "must not match PR #1943 for body {body:?}"
            );
        }

        // 2. Explicit matching PR (`demo#1943`, `o/demo#1943`, `#1943`) positively binds to
        //    (demo, 1943, head) for the proper recipient and never another repo, PR, head,
        //    or recipient.
        for body in [
            "[codex] Ready: demo#1943\n",
            "[codex] Ready: o/demo#1943\n",
            "[codex] Ready: #1943\n",
        ] {
            let ctx = context(&f, Some(task_file(false, &f.branch, None, &head)));
            let mut draft = ready_draft();
            draft.body = body.into();
            ctx.send(&f.bus, draft).await.unwrap();
            assert!(
                ctx.has_confirmed_ready_for("demo", 1943, &head),
                "should confirm PR #1943 for body {body:?}"
            );
            assert!(!ctx.has_confirmed_ready_for("other", 1943, &head));
            assert!(!ctx.has_confirmed_ready_for("demo", 1944, &head));
            assert!(!ctx.has_confirmed_ready_for("demo", 1943, &other_head));
        }

        // 3. Routed typed Ready to coord counts only when routed to coord; forge Ready note
        //    to controller counts even on routed repos, while forge note to coord does not.
        let mut ctx_routed = context(&f, Some(task_file(false, &f.branch, None, &head)));
        ctx_routed.ready_destination = Some(Ok(coord.clone()));
        let mut routed = ready_draft();
        routed.to = coord.clone();
        routed.body = "[codex] Ready: demo#1943\n".into();
        ctx_routed.send(&f.bus, routed).await.unwrap();
        assert!(ctx_routed.has_confirmed_ready_for("demo", 1943, &head));

        let mut ctx_note = context(&f, Some(task_file(false, &f.branch, None, &head)));
        ctx_note.ready_destination = Some(Ok(coord.clone()));
        let mut forge_note = ready_draft();
        forge_note.kind = Kind::Note;
        forge_note.to = boss.clone();
        forge_note.body = "[codex] Ready: demo#1943\n".into();
        ctx_note.send(&f.bus, forge_note).await.unwrap();
        assert!(ctx_note.has_confirmed_ready_for("demo", 1943, &head));

        let mut ctx_bad_note = context(&f, Some(task_file(false, &f.branch, None, &head)));
        ctx_bad_note.ready_destination = Some(Ok(coord.clone()));
        let mut note_to_coord = ready_draft();
        note_to_coord.kind = Kind::Note;
        note_to_coord.to = coord.clone();
        note_to_coord.body = "[codex] Ready: demo#1943\n".into();
        ctx_bad_note.send(&f.bus, note_to_coord).await.unwrap();
        assert!(!ctx_bad_note.has_confirmed_ready_for("demo", 1943, &head));

        // 4. Unacknowledged send (lost ack / hub refusal) is NOT confirmed.
        let f_lost = fixture();
        f_lost.bus.fail_sends(Kind::Ready, 1);
        let ctx_lost = context(
            &f_lost,
            Some(task_file(false, &f_lost.branch, None, &f_lost.head)),
        );
        let mut lost = ready_draft();
        lost.body = "[codex] Ready: demo#1943\n".into();
        assert!(ctx_lost.send(&f_lost.bus, lost).await.is_err());
        assert!(!ctx_lost.has_confirmed_ready_for("demo", 1943, &f_lost.head));

        // 5. When the task envelope itself identifies PR #1943 (`task.issue == 1943`), a
        //    PR-less Ready binds to #1943, while a foreign-repo Ready still binds nothing.
        let mut pr_task = task_file(false, &f.branch, None, &head);
        pr_task.issue = 1943;
        let ctx_pr = context(&f, Some(pr_task.clone()));
        let mut bare_ready = ready_draft();
        bare_ready.body = "[codex] Ready\n".into();
        ctx_pr.send(&f.bus, bare_ready).await.unwrap();
        assert!(ctx_pr.has_confirmed_ready_for("demo", 1943, &head));
        assert!(!ctx_pr.has_confirmed_ready_for("demo", 1944, &head));

        let ctx_foreign = context(&f, Some(pr_task));
        let mut foreign_ready = ready_draft();
        foreign_ready.body = "[codex] Ready: other#17\n".into();
        ctx_foreign.send(&f.bus, foreign_ready).await.unwrap();
        assert!(!ctx_foreign.has_confirmed_ready_for("demo", 1943, &head));

        // 6. Mixed-forge config: per-repo resolved owner overrides global fallback owner.
        let mut ctx_mixed = context(&f, Some(task_file(false, &f.branch, None, &head)));
        ctx_mixed.owner = "global-owner".into();
        ctx_mixed
            .repo_owners
            .insert("demo".into(), "actual-owner".into());
        let mut global_ref = ready_draft();
        global_ref.body = "[codex] Ready: global-owner/demo#1943\n".into();
        ctx_mixed.send(&f.bus, global_ref).await.unwrap();
        assert!(
            !ctx_mixed.has_confirmed_ready_for("demo", 1943, &head),
            "global owner must not qualify when repo resolved to actual-owner"
        );
        let mut actual_ref = ready_draft();
        actual_ref.body = "[codex] Ready: actual-owner/demo#1943\n".into();
        ctx_mixed.send(&f.bus, actual_ref).await.unwrap();
        assert!(ctx_mixed.has_confirmed_ready_for("demo", 1943, &head));
    }
}
