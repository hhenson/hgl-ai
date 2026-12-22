//! Route routine review notes against the coordinator's current pull request batch.

use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_bus::{Bus, StreamNote, check_note};
use hgl_ai_config::Github;
use hgl_ai_proto::{
    Capability, Family, HostRecord, Kind, Note, Role, Seat, TaskKey, TreeRecord, Verdict,
};
use serde::{Deserialize, Serialize};

pub mod cap;
mod checks;
pub(crate) mod class;
pub(crate) mod events;
pub(crate) mod ready;
pub(crate) mod rotation;
mod sets;
pub(crate) mod stamp;
mod watchdog;
mod wide;
pub mod worker;
use crate::bot::{self, Comment, NoteState};
use crate::exec::Gh;
use crate::forge::{self, CommentOutcome, Forge, ForgeWrite};
use crate::gate::policy::{self, Model, stop_round};
use crate::lock::LandLock;
use crate::meter::Spans;
use crate::state::{forwarded_from, review_sequence};
use crate::table::PrInfo;
use crate::{Error, Result, Settings, invalid, redacted_gh_error, short, state, verdict};
pub use checks::{CheckRequest, Judgement, JudgementEvaluation, JudgementResult, ready_digest};
pub use stamp::stamp_review;

const CHECKPOINT: &str = "coord.routing";
const LOCK: &str = "lock.coord.routing";
const ROUND_NOTES: usize = 64;
const HISTORY_PAGE: usize = 512;
const MAX_OUTSTANDING_PRS: usize = 2;
const MAX_MERGE_ONLY_COMMITS: usize = 64;

/// Validate outgoing review receipts and route review traffic for automatic repos.
/// `review_tasks`: the review turn's task, then the other members of its review set
/// (hgl-ai#1769); a receipt may name any of them.
pub fn redirect(g: &Github, note: &mut Note, review_tasks: &[TaskKey]) -> Result<()> {
    let to_controller = note.recipient.as_str() == g.controller;
    let ready_coordinator = if note.kind == Kind::Ready
        && note
            .repo
            .as_deref()
            .is_some_and(|repo| g.routes_notes(repo))
    {
        Some(g.routing_coordinator()?)
    } else {
        None
    };
    let receipt = if note.kind == Kind::Receipt {
        let receipt = state::validate_receipt(&g.owner, note)?;
        if let Some(task) = review_tasks.first() {
            let (repo, pr) = if let Some(r) = &receipt {
                (Some(r.repo.as_str()), r.pr)
            } else {
                // Batch receipts name the draft PR in the envelope.
                (note.repo.as_deref(), note.issue)
            };
            let named = |task: &TaskKey| {
                repo.is_some_and(|r| {
                    state::receipt_repo(&g.owner, r)
                        .is_ok_and(|r| r.eq_ignore_ascii_case(&task.repo))
                }) && pr == task.issue
            };
            if review_tasks.len() > 1 && review_tasks.iter().any(named) {
                // A member of the turn's review set.
            } else if !repo.is_some_and(|r| {
                state::receipt_repo(&g.owner, r).is_ok_and(|r| r.eq_ignore_ascii_case(&task.repo))
            }) {
                return Err(invalid(
                    "receipt repository must match the current review task",
                ));
            } else if pr != task.issue {
                return Err(invalid(format!(
                    "receipt names #{pr}, but the current review task is for PR #{}. Use the assigned pull request number.",
                    task.issue
                )));
            }
        }
        receipt
    } else {
        None
    };
    if !to_controller && note.recipient.as_str() != g.coord_seat {
        return Ok(());
    }
    let mut routed = note.clone();
    if let Some(receipt) = receipt {
        if receipt.kind == hgl_ai_proto::ReceiptKind::Signoff {
            if !to_controller {
                return Err(invalid("sign-off receipts go to the controller"));
            }
            return Ok(());
        }
        routed.repo = Some(receipt.repo);
        routed.issue = receipt.pr;
    } else if routed.kind != Kind::Ready {
        // Batch receipts keep their draft envelope and chosen inbox. A reserved
        // address cannot serve as that inbox, even on a manual sender.
        if routed.kind == Kind::Receipt && !to_controller {
            g.coordinator(true)?;
        }
        return Ok(());
    }
    // Both addresses take the same route after receipt normalization. Check the
    // controller envelope even when the draft already named the coordinator.
    routed.recipient = Seat::new(&g.controller)?;
    let seat = match ready_coordinator {
        Some(seat) => seat,
        None => g.review_destination(
            routed.repo.as_deref().unwrap_or_default(),
            &routed.recipient,
        )?,
    };
    if seat != routed.recipient {
        check_note(&routed)?;
        routed.recipient = seat;
    }
    check_note(&routed)?;
    *note = routed;
    Ok(())
}

struct Pull<'a> {
    pr: &'a PrInfo,
    issue: u64,
}

impl Pull<'_> {
    fn number(&self) -> u64 {
        self.pr.row.number
    }

    fn matches_tree(&self, t: &TreeRecord) -> bool {
        !t.review && t.task.repo == self.pr.row.repo && t.task.issue == self.issue
    }

    fn current_head(&self, repo: &str, head: &str) -> bool {
        self.pr.row.repo == repo
            && self.pr.row.head == head
            && !self.pr.row.draft
            && self.pr.base == "main"
    }

    fn authors(&self, trees: &[TreeRecord]) -> Vec<Family> {
        let mut authors: Vec<_> = trees
            .iter()
            .filter(|t| self.matches_tree(t))
            .flat_map(|t| t.families.iter().copied())
            .collect();
        authors.sort();
        authors.dedup();
        authors
    }

    fn current_seats(&self, trees: &[TreeRecord]) -> Vec<Seat> {
        state::current_seats(
            trees,
            &self.pr.row.repo,
            &self.pr.branch,
            self.issue,
            &[],
            &[],
        )
    }
}

#[derive(Default)]
struct History {
    pulls: BTreeMap<TaskKey, PullHistory>,
    /// Every reviewer's receipts on every pull request, for the round a request carries.
    stamps: stamp::StampHistory,
}

#[derive(Default)]
struct PullHistory {
    /// Review requests by head and reviewer, with the request's sequence.
    reviews: BTreeMap<(String, Seat), u64>,
    /// The latest receipt by head and reviewer, with the original note's sequence.
    receipts: BTreeMap<(String, Seat), (u64, Verdict)>,
    /// Latest objection at the current head, even after a seat changes role.
    finding: Option<u64>,
    /// The first sequence of each receipt note, by [`original`].
    originals: BTreeMap<u64, u64>,
    sendbacks: BTreeSet<String>,
    earlier: BTreeMap<Seat, EarlierReview>,
    /// Reviewer who reported findings at the last requested head, even if
    /// a clean second opinion arrived later.
    findings_reviewer: Option<Seat>,
    reviewed_heads: BTreeSet<String>,
    /// Unanswered requests at the latest prior head, until a review at the current head.
    older_pending: BTreeSet<Seat>,
    /// The latest review request still without a receipt at the previously reviewed
    /// head, which the pull request has left: a `ready` at the new head retargets it.
    outstanding: Option<(Seat, String)>,
    /// The excluded base of a stack delta, by original receipt sequence.
    delta_bases: BTreeMap<u64, String>,
    prior_clean: Option<(Seat, String, Option<String>)>,
    merge_reviews: BTreeSet<String>,
    /// The first review request seen (stream sequence), by head and reviewer, for heads the pull request has
    /// since left: a receipt that carries to a new head must answer one of them.
    requested: BTreeMap<(String, Seat), u64>,
    sent_back: bool,
}

impl PullHistory {
    /// A request is answered only by its reviewer's receipt at its head sent after it:
    /// a renewed request at a head the seat reviewed before is still out.
    fn answered(&self, review: &(String, Seat), request: u64) -> bool {
        self.receipts
            .get(review)
            .is_some_and(|(receipt, _)| *receipt > request)
    }

    fn handoff(&self, pr: u64, head: &str, reason: ReadyReason) -> ReadyHandoff {
        let round = self
            .reviewed_heads
            .iter()
            .filter(|sha| *sha != head && !self.merge_reviews.contains(*sha))
            .count()
            + 1;
        let prior = self
            .outstanding
            .as_ref()
            .map(|(seat, _)| seat)
            .or(self.findings_reviewer.as_ref())
            .or_else(|| {
                self.earlier
                    .iter()
                    .max_by_key(|(_, review)| review.seq)
                    .map(|(seat, _)| seat)
            });
        ReadyHandoff {
            pr,
            reason,
            round: Some(round),
            prior: prior.cloned(),
        }
    }
}

struct EarlierReview {
    seq: u64,
}

impl History {
    /// `id` is the note's `Nats-Msg-Id`.
    fn record(
        &mut self,
        item: StreamNote,
        id: Option<&str>,
        pulls: &[Pull<'_>],
        settings: &Settings,
        hosts: &[HostRecord],
    ) {
        self.stamps.record(&item, id, settings, hosts);
        let n = &item.note;
        if n.recipient.is_reserved()
            || hgl_ai_proto::is_protected_build_subject(&item.subject)
            || !matches!(n.kind, Kind::Review | Kind::Receipt | Kind::Sendback)
        {
            return;
        }
        let receipt = if n.kind == Kind::Receipt {
            let Some(receipt) =
                state::bound_receipt(&settings.owner, n, n.recipient == settings.controller)
            else {
                return;
            };
            Some(receipt)
        } else {
            None
        };
        let key = if let Some(receipt) = &receipt {
            Some(TaskKey {
                repo: receipt.repo.clone(),
                issue: receipt.pr,
            })
        } else {
            n.task()
        };
        let (Some(key), Some(head)) = (key, n.head.clone()) else {
            return;
        };
        if n.kind == Kind::Sendback {
            if n.sendback_class.is_some() {
                return;
            }
            if n.sender != settings.controller && n.sender != settings.coord_seat {
                return;
            }
            // The note's task key selects a worktree. The coordinator's verdict
            // heading names the PR even when its issue and task number differ.
            let pr = (n.sender == settings.coord_seat)
                .then(|| sendback_pr(n, &key.repo, &head))
                .flatten();
            let named: Vec<_> = pulls
                .iter()
                .filter(|p| {
                    p.pr.row.repo == key.repo
                        && pr.map_or(p.issue == n.issue || p.number() == n.issue, |pr| {
                            p.number() == pr
                        })
                })
                .collect();
            // A task may hold several pull requests: the head says which was sent back.
            let at_head = named.iter().any(|p| p.pr.row.head == head);
            for p in named.iter().filter(|p| !at_head || p.pr.row.head == head) {
                let key = TaskKey {
                    repo: key.repo.clone(),
                    issue: p.number(),
                };
                let past = self.pulls.entry(key).or_default();
                past.sent_back = true;
                past.sendbacks.insert(head.clone());
            }
            return;
        }
        let Some(pull) = pulls
            .iter()
            .find(|p| p.pr.row.repo == key.repo && p.number() == key.issue)
        else {
            return;
        };
        match (n.kind, receipt) {
            (Kind::Review, _)
                if n.sender == settings.controller || n.sender == settings.coord_seat =>
            {
                let history = self.pulls.entry(key).or_default();
                if stamp::is_merge_only(&n.body) {
                    history.merge_reviews.insert(head.clone());
                }
                history
                    .requested
                    .entry((head.clone(), n.recipient.clone()))
                    .and_modify(|first| *first = (*first).min(item.seq))
                    .or_insert(item.seq);
                history
                    .reviews
                    .insert((head, n.recipient.clone()), item.seq);
            }
            (Kind::Receipt, Some(receipt)) => {
                let past = self.pulls.entry(key).or_default();
                // A forwarded copy is the original with another recipient: it answers
                // only what the original answered, so it keeps the original's sequence,
                // whether or not the original is still retained.
                let seq = review_sequence(item.seq, id);
                if pull.pr.row.head == head
                    && settings.is_review_inbox(&n.recipient)
                    && receipt.verdict == Verdict::Findings
                    && crate::gate::land_check::Seats::from_hosts(hosts)
                        .accepts_review(&item, &receipt)
                {
                    past.finding = past.finding.max(Some(seq));
                }
                let seq = *past.originals.entry(original(n)).or_insert(seq);
                if state::reviewer_family_matches(hosts, &receipt) != Some(true) {
                    return;
                }
                let review = (head, n.sender.clone());
                // An answer to a superseded request does not finish another round.
                // Use the original receipt's position even when replaying a forward.
                if past
                    .reviews
                    .get(&review)
                    .is_some_and(|request| *request < seq)
                    && past
                        .reviews
                        .iter()
                        .filter(|(_, request)| **request < seq)
                        .max_by_key(|(_, request)| **request)
                        .is_some_and(|((head, _), _)| head == &review.0)
                    && !past.merge_reviews.contains(&review.0)
                {
                    past.reviewed_heads.insert(review.0.clone());
                }
                let latest = past.receipts.entry(review).or_insert((0, receipt.verdict));
                if seq >= latest.0 {
                    *latest = (seq, receipt.verdict);
                    if let Some(base) = receipt.review_base {
                        past.delta_bases.insert(seq, base);
                    }
                }
            }
            _ => {}
        }
    }

    fn keep_current(&mut self, pulls: &[Pull<'_>]) {
        for pull in pulls {
            let key = TaskKey {
                repo: pull.pr.row.repo.clone(),
                issue: pull.number(),
            };
            let Some(past) = self.pulls.get_mut(&key) else {
                continue;
            };
            let head = &pull.pr.row.head;
            let active = pull.current_head(&key.repo, head);
            // A second opinion answered later must not hide the review still out.
            let previous = past
                .reviews
                .iter()
                .filter(|(review, _)| &review.0 != head)
                .max_by_key(|(_, seq)| **seq)
                .map(|(review, _)| review.0.clone());
            let outstanding = past.reviews.iter().filter(|(review, seq)| {
                active && previous.as_ref() == Some(&review.0) && !past.answered(review, **seq)
            });
            let older_pending = outstanding
                .clone()
                .map(|((_, seat), _)| seat.clone())
                .collect();
            past.outstanding = outstanding
                .max_by_key(|(_, seq)| **seq)
                .map(|((sha, seat), _)| (seat.clone(), sha.clone()));
            past.older_pending = older_pending;
            let answered = past.receipts.iter().filter_map(|(review, (seq, verdict))| {
                let request = past.reviews.get(review)?;
                (&review.0 != head && request < seq).then_some((request, seq, review, verdict))
            });
            // Another reviewer's findings at this head prevent a focused review.
            past.findings_reviewer = answered
                .clone()
                .filter(|(_, _, (sha, _), verdict)| {
                    previous.as_ref() == Some(sha) && **verdict == Verdict::Findings
                })
                .max_by_key(|(_, seq, _, _)| *seq)
                .map(|(_, _, (_, seat), _)| seat.clone());
            past.prior_clean = answered
                .clone()
                .max_by_key(|(request, seq, _, _)| (*request, *seq))
                .and_then(|(_, seq, (sha, seat), verdict)| {
                    (*verdict == Verdict::Clean
                        && !answered.clone().any(|(_, _, (head, _), verdict)| {
                            head == sha && *verdict == Verdict::Findings
                        }))
                    .then(|| {
                        (
                            seat.clone(),
                            sha.clone(),
                            past.delta_bases.get(seq).cloned(),
                        )
                    })
                });
            past.receipts.retain(|(sha, seat), (seq, _)| {
                if sha == head {
                    return true;
                }
                if past.reviews.contains_key(&(sha.clone(), seat.clone()))
                    && past
                        .earlier
                        .get(seat)
                        .is_none_or(|earlier| *seq > earlier.seq)
                {
                    past.earlier
                        .insert(seat.clone(), EarlierReview { seq: *seq });
                }
                false
            });
            past.sendbacks.clear();
            past.reviews.retain(|(sha, _), _| active && sha == head);
        }
    }

    fn load(&self, seat: &Seat, repo: &str, pr: u64) -> usize {
        self.pulls
            .iter()
            .filter(|(key, _)| key.repo != repo || key.issue != pr)
            .filter(|(_, p)| {
                if p.reviews.is_empty() {
                    p.older_pending.contains(seat)
                } else {
                    p.reviews
                        .iter()
                        .any(|(review, seq)| &review.1 == seat && !p.answered(review, *seq))
                }
            })
            .count()
    }
}

pub(crate) use crate::state::routed_id;

/// A validated receipt's identity apart from its recipient and redundant task fields.
pub(crate) fn original(n: &Note) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (&n.sender, &n.created_at, &n.head, &n.body).hash(&mut h);
    h.finish()
}

fn sendback_pr(note: &Note, repo: &str, head: &str) -> Option<u64> {
    let prefix = format!("[{}] Sent back: {repo}#", note.sender);
    let line = note.body.lines().next()?.strip_prefix(&prefix)?;
    let (pr, named_head) = line.split_once(" at ")?;
    (named_head == short(head)
        || named_head
            .split_once(" merge ")
            .is_some_and(|(from, to)| from == head && hgl_ai_proto::check_head(to).is_ok()))
    .then(|| pr.parse().ok())
    .flatten()
}

#[derive(Debug, Serialize, Deserialize)]
enum Action {
    Forward {
        to: Seat,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ready: Option<ReadyHandoff>,
    },
    RejectReceipt {
        to: Seat,
        diagnostic: String,
    },
    Review {
        pr: u64,
        to: Seat,
        /// The round, earlier head and findings the request carries (hgl-ai#1798); none in
        /// an outbox entry written before it.
        #[serde(default)]
        stamp: Option<Box<hgl_ai_proto::ReviewStamp>>,
        url: String,
        /// The review still out at an older head that this one replaces.
        #[serde(default)]
        retargets: Option<(Seat, String)>,
        /// A first review's allowed seats, for a review set (hgl-ai#1769). Planned fresh each
        /// time; never stored.
        #[serde(skip)]
        first: Option<First>,
        /// Unresolved P0/P1 bot threads on a Trial E proof ancestor (hgl-ai#1957).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        blocking_threads: Vec<String>,
    },
    MergeReview {
        pr: u64,
        to: Seat,
        prior: String,
        main: String,
        merge_base: String,
        branch: String,
        #[serde(default)]
        existing_review: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        blocking_threads: Vec<String>,
    },
    /// A merge-only `ready` parked while Trial E (`same_patch`) waits on landing-tree
    /// builds (`hgl-ai#1937`).
    MergeReviewWait {
        repo: String,
        pr: u64,
    },
    /// A merge-only `ready` skipped because Trial E (`same_patch`) carried and builds passed.
    MergeReviewCarried {
        pr: u64,
        #[serde(default)]
        head: String,
        #[serde(default)]
        main: String,
    },
    /// A `ready` or `receipt` at a head the pull request has left: dropped once GitHub
    /// confirms it, with a digest line, unless a receipt carries to the new head.
    Superseded {
        pr: u64,
        /// The branch a `ready` was matched through; GitHub must still have the pull
        /// request open on it.
        #[serde(default)]
        branch: Option<String>,
        /// The first review request at the receipt's head to its sender, by stream sequence:
        /// a receipt carries only if that came before the receipt. Without it (or from an
        /// older outbox) a receipt that carries goes to the controller.
        #[serde(default)]
        request: Option<u64>,
    },
    Sendback {
        pr: u64,
        issue: u64,
        #[serde(default)]
        branch: String,
        fallback: Seat,
    },
    Candidate {
        pr: u64,
    },
    /// A `ready` at the head of a draft pull request: the author is told, and the note
    /// is planned again each round until the pull request leaves draft.
    Draft {
        repo: String,
        pr: u64,
    },
    /// Retry an inconclusive final once, independently of the inbox cursor.
    RetryDelta,
    AlreadyRouted,
}

/// What a review set needs of a first review (no review of the pull request yet).
#[derive(Debug, Clone, PartialEq, Eq)]
struct First {
    /// The seats of its pool and tier allowed to review it, least loaded first.
    seats: Vec<Seat>,
    authors: Vec<Family>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReadyHandoff {
    pr: u64,
    reason: ReadyReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    round: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prior: Option<Seat>,
}

impl ReadyHandoff {
    fn without_history(pr: u64, reason: ReadyReason) -> Self {
        Self {
            pr,
            reason,
            round: None,
            prior: None,
        }
    }

    fn detail(&self) -> String {
        let mut text = self.reason.text().to_string();
        if let Some(round) = self.round {
            text.push_str(&format!("; round {round}"));
        }
        if let Some(prior) = &self.prior {
            text.push_str(&format!("; prior reviewer {prior}"));
        }
        text
    }

    fn from_header(note: &Note, pr: u64) -> Option<Self> {
        let label = escalation_label(note, pr)?;
        let detail = note
            .body
            .lines()
            .next()?
            .strip_prefix(&label)?
            .strip_suffix(").")?;
        let mut parts = detail.split("; ");
        let reason = parts.next()?;
        let reason = ReadyReason::ALL.into_iter().find(|r| r.text() == reason)?;
        let mut handoff = Self::without_history(pr, reason);
        for part in parts {
            if let Some(round) = part.strip_prefix("round ") {
                handoff.round = Some(round.parse::<usize>().ok().filter(|&n| n > 0)?);
            } else {
                handoff.prior = Some(Seat::new(part.strip_prefix("prior reviewer ")?).ok()?);
            }
        }
        (handoff.detail() == detail).then_some(handoff)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum ReadyReason {
    RiskHigh,
    ReviewedTwice,
    AtCapacity,
    PriorReviewerFull,
    PriorReviewerAsleep,
    NoReviewer,
    NoAutomaticRoute,
    PrecheckSnapshotChanged,
    MergeOnlyChanged,
}

impl ReadyReason {
    const ALL: [Self; 9] = [
        Self::RiskHigh,
        Self::ReviewedTwice,
        Self::AtCapacity,
        Self::PriorReviewerFull,
        Self::PriorReviewerAsleep,
        Self::NoReviewer,
        Self::NoAutomaticRoute,
        Self::PrecheckSnapshotChanged,
        Self::MergeOnlyChanged,
    ];

    fn text(&self) -> &'static str {
        match self {
            Self::RiskHigh => "risk-high or incomplete labels",
            Self::ReviewedTwice => "repeat review escalation",
            Self::AtCapacity => "reviewer pool full",
            Self::PriorReviewerFull => "prior reviewer full",
            Self::PriorReviewerAsleep => "earlier reviewer asleep",
            Self::NoReviewer => "no eligible reviewer",
            Self::NoAutomaticRoute => "no automatic review route",
            Self::PrecheckSnapshotChanged => "pre-check snapshot changed",
            Self::MergeOnlyChanged => "merge-only review could not be confirmed",
        }
    }
}

impl Action {
    fn forward(to: &Seat) -> Self {
        Self::Forward {
            to: to.clone(),
            ready: None,
        }
    }
}

struct Facts<'a> {
    settings: &'a Settings,
    bus: Option<&'a Bus>,
    pulls: Vec<Pull<'a>>,
    hosts: Vec<HostRecord>,
    capabilities: Vec<Capability>,
    trees: Vec<TreeRecord>,
    history: History,
}

impl Facts<'_> {
    fn forward(&self) -> Action {
        Action::forward(&self.settings.controller)
    }

    fn handoff(&self, ready: ReadyHandoff) -> Action {
        Action::Forward {
            to: self.settings.controller.clone(),
            ready: Some(ready),
        }
    }

    fn capable(&self, requirement: Option<class::Requirement>, seat: &Seat) -> bool {
        requirement.is_none_or(|requirement| {
            self.hosts
                .iter()
                .flat_map(|host| &host.seats)
                .find(|record| &record.seat == seat)
                .is_some_and(|record| {
                    requirement.permits(&self.capabilities, seat, Role::Reviewer, record.family)
                })
        })
    }

    fn escalation(pull: &Pull<'_>, past: &PullHistory) -> Option<ReadyHandoff> {
        let mut handoff = past.handoff(pull.number(), &pull.pr.row.head, ReadyReason::RiskHigh);
        if !pull.pr.risk_high {
            // A fix still belongs to the reviewer who reported the findings,
            // even after round two. Repeated clean reviews keep their escalation.
            if handoff.round? < 3 || past.prior_clean.is_none() {
                return None;
            }
            handoff.reason = ReadyReason::ReviewedTwice;
        }
        Some(handoff)
    }

    #[cfg(test)]
    async fn plan(&self, gh: &impl Gh, n: &Note) -> Result<Action> {
        self.plan_item(gh, &StreamNote::new(0, n.clone())).await
    }

    async fn plan_item(&self, gh: &impl Gh, item: &StreamNote) -> Result<Action> {
        let n = &item.note;
        let (Some(mut key), Some(head)) = (n.task(), n.head.as_deref()) else {
            return Ok(self.forward());
        };
        if n.kind == Kind::Receipt {
            let Ok(repo) = state::receipt_repo(&self.settings.owner, &key.repo) else {
                return Ok(self.forward());
            };
            if repo != key.repo {
                key.repo = repo.to_owned();
            }
        }
        let Some(pool) = self
            .settings
            .review_pools
            .get(&key.repo)
            .filter(|p| p.automatic(&key.repo, &self.settings.spec_repos))
        else {
            return Ok(self.forward());
        };
        let mut matching = self.pulls.iter().filter(|p| {
            p.current_head(&key.repo, head)
                && match n.kind {
                    Kind::Ready => p.number() == key.issue || p.issue == key.issue,
                    Kind::Receipt => p.number() == key.issue,
                    _ => false,
                }
        });
        let Some(pull) = matching.next() else {
            if let Some(pr) = self.draft(n, &key, head) {
                return Ok(Action::Draft { repo: key.repo, pr });
            }
            return Ok(self.superseded(n, &key, head));
        };
        if matching.next().is_some() {
            return Ok(self.forward());
        }
        let pr = pull.number();
        let mut authors = pull.authors(&self.trees);
        let mut author_seats: BTreeSet<_> = self
            .trees
            .iter()
            .filter(|tree| pull.matches_tree(tree))
            .map(|tree| tree.seat.to_string())
            .collect();
        if let Some(bus) = self.bus
            && policy::gpt(&authors)
        {
            let bound =
                match crate::authors::authors_or_branch_tasks(bus, &key.repo, pr, &pull.pr.branch)
                    .await
                {
                    Ok(bound) => bound,
                    Err(e) if stop_round(&e) => return Err(e),
                    Err(_) => return Ok(self.forward()),
                };
            author_seats.extend(bound.seats);
            authors = bound.families;
        }
        if authors.is_empty() {
            return Ok(self.forward());
        }
        let current = pull.current_seats(&self.trees);
        let key = TaskKey { issue: pr, ..key };
        let empty = PullHistory::default();
        let past = self.history.pulls.get(&key).unwrap_or(&empty);
        let reviewers = policy::StageReviewers {
            settings: self.settings,
            hosts: &self.hosts,
            bus: self.bus,
            repo: &key.repo,
        };

        let pick_for_tier = async |requirement: Option<class::Requirement>,
                                   stage: Option<Model>,
                                   excluded: &[Family]|
               -> Result<Action> {
            let seats = if pool.has_tiers() {
                match crate::tier::for_routing(gh, self.settings, pull.pr, pull.issue).await {
                    Ok(Some(tier)) if tier.risk_high => {
                        return Ok(self.handoff(past.handoff(pr, head, ReadyReason::RiskHigh)));
                    }
                    Ok(Some(tier)) => pool.seats_for(
                        requirement.map_or(tier.tier, |class| class.review_tier(tier.tier)),
                    ),
                    Err(Error::RateLimited(_)) => {
                        return Err(Error::RateLimited("reading the review pool tier".into()));
                    }
                    Err(e) if stop_round(&e) => return Err(e),
                    _ => return Ok(self.forward()),
                }
            } else {
                &pool.seats
            };
            let mut action = if let Some(model) = stage {
                let seats: Vec<_> = seats
                    .iter()
                    .filter(|seat| {
                        !author_seats.contains(seat.as_str()) && reviewers.eligible(model, seat)
                    })
                    .cloned()
                    .collect();
                // Same-family eligibility is confined to the requested stage.
                let mut action = self.pick_reviewer(pull, &seats, excluded, past, requirement);
                if let Action::Review {
                    first: Some(first), ..
                } = &mut action
                {
                    first.authors = vec![Family::Gpt];
                }
                action
            } else {
                self.pick_reviewer(pull, seats, &authors, past, requirement)
            };
            if let Some(bus) = self.bus
                && let Action::Review {
                    to,
                    stamp: Some(stamp),
                    ..
                } = &mut action
            {
                Box::pin(self.history.stamps.authenticate_scope(
                    bus,
                    self.settings,
                    &key,
                    to,
                    stamp,
                ))
                .await?;
            }
            Ok(action)
        };

        Ok(match n.kind {
            // A reviewer seat closing a review it was asked for (hgl-ai#695): the receipt
            // is the verdict, so this is neither an author's Ready nor an escalation.
            Kind::Ready
                if !current.contains(&n.sender)
                    && past.reviews.keys().any(|(_, seat)| *seat == n.sender) =>
            {
                Action::AlreadyRouted
            }
            Kind::Ready if current.as_slice() == std::slice::from_ref(&n.sender) => {
                let requirement = if self.capabilities.is_empty() {
                    None
                } else {
                    let issue = crate::forge::for_repo(gh, self.settings, &pull.pr.row.repo)?
                        .tier_issue(&crate::forge::IssueRef::new(
                            self.settings.full(&pull.pr.row.repo),
                            pull.issue,
                        ))
                        .await;
                    match issue {
                        Ok(issue) => issue
                            .filter(|issue| !issue.is_pull_request)
                            .and_then(|issue| class::Requirement::parse(&issue.labels)),
                        Err(error @ Error::RateLimited(_)) => {
                            return Err(redacted_gh_error("reading the task complexity and risk")(
                                error,
                            ));
                        }
                        Err(_) => return Ok(self.forward()),
                    }
                };
                let mut blocking_threads = Vec::new();
                if !pull.pr.risk_high && !policy::gpt(&authors) {
                    if past.merge_reviews.contains(head) {
                        return Ok(Action::AlreadyRouted);
                    }
                    if !past.reviews.keys().any(|(sha, _)| sha == head)
                        && hgl_ai_proto::check_branch(&pull.pr.branch).is_ok()
                        && !crate::precheck::sensitive(&pull.pr.branch)
                        && let Some(bus) = self.bus
                    {
                        let repo = &pull.pr.row.repo;
                        let rules = self.settings.gate_rules(repo);
                        if rules.receipt && rules.carry_same_patch && !rules.verdicts.is_empty() {
                            let main = merge_review_main(gh, self.settings, repo).await?;
                            let forge = forge::for_repo(gh, self.settings, repo)?;
                            match Box::pin(same_patch_carry_for_routing(
                                &forge,
                                self.settings,
                                bus,
                                repo,
                                pr,
                                head,
                                &main,
                            ))
                            .await?
                            {
                                carry @ (crate::gate::MergeCarry::SamePatchPending
                                | crate::gate::MergeCarry::SamePatchPassed) => {
                                    if pool.has_tiers() {
                                        match crate::tier::for_routing_at(
                                            gh,
                                            self.settings,
                                            pull.pr,
                                            pull.issue,
                                            &main,
                                        )
                                        .await
                                        {
                                            Ok(Some(tier)) if tier.risk_high => {
                                                return Ok(self.handoff(past.handoff(
                                                    pr,
                                                    head,
                                                    ReadyReason::RiskHigh,
                                                )));
                                            }
                                            Ok(Some(_)) => {}
                                            Err(Error::RateLimited(_)) => {
                                                return Err(Error::RateLimited(
                                                    "reading the review pool tier".into(),
                                                ));
                                            }
                                            _ => return Ok(self.forward()),
                                        }
                                    }
                                    return Ok(match carry {
                                        crate::gate::MergeCarry::SamePatchPending => {
                                            Action::MergeReviewWait {
                                                repo: repo.clone(),
                                                pr,
                                            }
                                        }
                                        crate::gate::MergeCarry::SamePatchPassed => {
                                            Action::MergeReviewCarried {
                                                pr,
                                                head: head.to_owned(),
                                                main,
                                            }
                                        }
                                        _ => unreachable!(),
                                    });
                                }
                                crate::gate::MergeCarry::Ask {
                                    blocking_threads: threads,
                                } => {
                                    blocking_threads = threads;
                                }
                                crate::gate::MergeCarry::Ordinary => {}
                            }
                        }
                    }
                    if let Some(action) = self
                        .merge_review(gh, pull, past, &authors, pool, requirement)
                        .await?
                    {
                        return Ok(attach_blocking_threads(action, blocking_threads));
                    }
                }
                if let Some(handoff) = Self::escalation(pull, past) {
                    return Ok(self.handoff(handoff));
                }
                let gpt = policy::gpt(&authors);
                let mut excluded = Vec::new();
                if gpt && let Some(bus) = self.bus {
                    let check = async {
                        let forge = forge::for_repo(gh, self.settings, &key.repo)?;
                        let mut main = None;
                        let turns = reviewers
                            .requests(bus, pr, head, &author_seats, &forge, &mut main)
                            .await?;
                        excluded.clone_from(&turns.excluded);
                        let Some(proof) = turns.clean.as_ref().filter(|_| !turns.blocked()) else {
                            return Ok(turns.blocked());
                        };
                        let main = match main {
                            Some(main) => main,
                            None => forge.main_head(&key.repo).await?,
                        };
                        if Box::pin(turns.covered(&forge, &key.repo, &main, |_| false)).await? {
                            return Ok(true);
                        }
                        // Off-main deltas wait only on this PR's live dependency.
                        // A dropped or unrelated pull can still be open at the old SHA.
                        let bases = proof
                            .originals()
                            .filter_map(|r| r.review_base.as_deref())
                            .collect::<BTreeSet<_>>();
                        if bases.is_empty() {
                            return Ok(false);
                        }
                        let order = crate::gate::order::Preference::for_gate(
                            bus,
                            &key.repo,
                            self.settings.train_allowed(&key.repo),
                        )
                        .await?;
                        for base in bases {
                            if base != head
                                && self.pulls.iter().any(|p| {
                                    p.number() != pr
                                        && p.current_head(&key.repo, base)
                                        && order.permits_predecessor(pr, head, p.number(), base)
                                })
                                && forge.is_ancestor(&key.repo, base, head).await?
                            {
                                return Ok(true);
                            }
                        }
                        Ok(false)
                    };
                    match Box::pin(check).await {
                        Ok(true) => return Ok(Action::AlreadyRouted),
                        Ok(false) => {}
                        Err(e) if stop_round(&e) => return Err(e),
                        Err(_) => return Ok(self.forward()),
                    }
                } else if past.reviews.keys().any(|(sha, seat)| {
                    sha == head
                        && (!gpt
                            || (!author_seats.contains(seat.as_str()) && reviewers.assigned(seat)))
                }) {
                    return Ok(Action::AlreadyRouted);
                }
                if gpt {
                    let neon = pick_for_tier(requirement, Some(Model::Neon), &excluded).await?;
                    // A full prior reviewer requires a controller decision even
                    // when another model has room for a new first review.
                    if matches!(
                        neon,
                        Action::Review { .. }
                            | Action::Forward {
                                ready: Some(ReadyHandoff {
                                    reason: ReadyReason::PriorReviewerFull,
                                    ..
                                }),
                                ..
                            }
                    ) {
                        return Ok(attach_blocking_threads(neon, blocking_threads));
                    }
                }
                let action =
                    pick_for_tier(requirement, gpt.then_some(Model::Sol), &excluded).await?;
                attach_blocking_threads(action, blocking_threads)
            }
            Kind::Receipt => {
                let Some(receipt) = state::routed_receipt(&self.settings.owner, n) else {
                    return Ok(self.forward());
                };
                if state::reviewer_family_matches(&self.hosts, &receipt) != Some(true)
                    || !past
                        .reviews
                        .contains_key(&(receipt.head.clone(), n.sender.clone()))
                    || (!policy::gpt(&authors) && authors.contains(&receipt.family))
                    || self
                        .trees
                        .iter()
                        .any(|t| pull.matches_tree(t) && t.seat == n.sender)
                {
                    return Ok(self.forward());
                }
                match receipt.verdict {
                    Verdict::Clean if policy::gpt(&authors) => {
                        let requested = (head.to_owned(), n.sender.clone());
                        let seq = state::review_sequence(item.seq, item.msg_id.as_deref());
                        if author_seats.contains(n.sender.as_str())
                            || seq <= past.reviews[&requested]
                            || past.finding.is_some_and(|f| f >= seq)
                        {
                            return Ok(self.forward());
                        }
                        let Some(bus) = self.bus else {
                            return Ok(self.forward());
                        };
                        let forge = forge::for_repo(gh, self.settings, &key.repo)?;
                        let main = match forge.main_head(&key.repo).await {
                            Ok(main) => main,
                            Err(e) if stop_round(&e) => return Err(e),
                            Err(_) if receipt.review_base.is_some() => {
                                return Ok(Action::RetryDelta);
                            }
                            Err(_) => return Ok(self.forward()),
                        };
                        let verified = match Box::pin(policy::VerifiedReviews::read(
                            bus,
                            self.settings,
                            &key.repo,
                            pr,
                            (head, &main),
                            [(seq, n.sender.as_str())].into_iter(),
                        ))
                        .await
                        {
                            Ok(proof) => proof,
                            Err(e) if stop_round(&e) => return Err(e),
                            Err(_) => return Ok(self.forward()),
                        };
                        if !verified.is_some_and(|v| v.matches(seq, &receipt)) {
                            return Ok(self.forward());
                        }
                        if let Some(base) = &receipt.review_base {
                            match crate::gate::stack::on_main(&forge, &key.repo, &main, base).await
                            {
                                Ok(true) => {}
                                Ok(false) => return Ok(self.forward()),
                                Err(e) if stop_round(&e) => return Err(e),
                                Err(_) => return Ok(Action::RetryDelta),
                            }
                        }
                        Action::Candidate { pr }
                    }
                    Verdict::Clean => Action::Candidate { pr },
                    Verdict::Findings if !past.sent_back && !receipt.evidence.trim().is_empty() => {
                        if current.len() == 1 {
                            Action::Sendback {
                                pr,
                                issue: pull.issue,
                                branch: pull.pr.branch.clone(),
                                fallback: self.settings.controller.clone(),
                            }
                        } else {
                            self.forward()
                        }
                    }
                    Verdict::Findings => self.forward(),
                }
            }
            _ => self.forward(),
        })
    }

    async fn merge_review(
        &self,
        gh: &impl Gh,
        pull: &Pull<'_>,
        past: &PullHistory,
        authors: &[Family],
        pool: &hgl_ai_config::ReviewPool,
        requirement: Option<class::Requirement>,
    ) -> Result<Option<Action>> {
        let Some((to, prior, review_base)) = &past.prior_clean else {
            return Ok(None);
        };
        let info = pull.pr;
        let repo = &info.row.repo;
        let head = &info.row.head;
        if !self.eligible(pull, to, authors)
            || !self.capable(requirement, to)
            || !pool.all_seats().any(|seat| seat == to)
            || hgl_ai_proto::check_branch(&info.branch).is_err()
            || crate::precheck::sensitive(&info.branch)
        {
            return Ok(None);
        }
        let Some(chain) = merge_chain(
            gh,
            self.settings,
            self.bus,
            repo,
            pull.number(),
            prior,
            head,
            None,
        )
        .await?
        else {
            return Ok(None);
        };
        let MergeChain { main, merge_base } = chain;
        if let Some(base) = review_base
            && !crate::gate::review_base_on_main(gh, self.settings, repo, &main, base).await?
        {
            return Ok(None);
        }
        Ok(Some(Action::MergeReview {
            pr: pull.number(),
            to: to.clone(),
            prior: prior.clone(),
            main,
            merge_base: merge_base.to_owned(),
            branch: info.branch.clone(),
            existing_review: past.reviews.keys().any(|(sha, _)| sha == head),
            blocking_threads: Vec::new(),
        }))
    }

    /// A `ready` from the only implementor of exactly one draft pull request at its head:
    /// parked until the pull request leaves draft (hgl-ai#688).
    fn draft(&self, n: &Note, key: &TaskKey, head: &str) -> Option<u64> {
        if n.kind != Kind::Ready {
            return None;
        }
        let mut drafts = self.pulls.iter().filter(|p| {
            p.pr.row.repo == key.repo
                && p.pr.row.head == head
                && p.pr.row.draft
                && p.pr.base == "main"
                && (p.number() == key.issue || p.issue == key.issue)
        });
        match (drafts.next(), drafts.next()) {
            (Some(p), None) if p.current_seats(&self.trees) == [n.sender.clone()] => {
                Some(p.number())
            }
            _ => None,
        }
    }

    /// A note naming exactly one routed pull request whose head has moved on. A receipt
    /// names its pull request. A `ready` must come from the sender's implementor tree on
    /// the pull request's branch, and the pull request or that tree must be the task the
    /// note names, so a new pull request missing from the batch is not mistaken for an
    /// old one. A `ready` at a pull request's present head is not old: a task holds
    /// several pull requests, so one that names another task goes to the controller
    /// (hgl-ai#3233).
    fn superseded(&self, n: &Note, key: &TaskKey, head: &str) -> Action {
        if n.kind == Kind::Ready && self.pulls.iter().any(|p| p.current_head(&key.repo, head)) {
            return self.forward();
        }
        let receipt = match n.kind {
            Kind::Ready => None,
            Kind::Receipt => match state::routed_receipt(&self.settings.owner, n) {
                Some(r) => Some(r),
                None => return self.forward(),
            },
            _ => return self.forward(),
        };
        let mut same = self.pulls.iter().filter(|p| {
            p.pr.row.repo == key.repo
                && p.pr.base == "main"
                && if let Some(r) = &receipt {
                    p.number() == r.pr && r.head == head
                } else {
                    let named = p.number() == key.issue || p.issue == key.issue;
                    self.trees.iter().any(|t| {
                        p.matches_tree(t)
                            && t.seat == n.sender
                            && t.branch.as_deref() == Some(&p.pr.branch)
                            && (named || t.task.issue == key.issue)
                    })
                }
        });
        match (same.next(), same.next()) {
            (Some(p), None)
                if p.pr.row.head != head
                    && !(n.kind == Kind::Ready
                        && p.pr
                            .train_merge
                            .as_ref()
                            .is_some_and(|merge| merge.own == head)) =>
            {
                Action::Superseded {
                    pr: p.number(),
                    branch: receipt.is_none().then(|| p.pr.branch.clone()),
                    request: receipt.as_ref().and_then(|r| {
                        let key = TaskKey {
                            repo: key.repo.clone(),
                            issue: p.number(),
                        };
                        let past = self.history.pulls.get(&key)?;
                        past.requested
                            .get(&(r.head.clone(), n.sender.clone()))
                            .copied()
                    }),
                }
            }
            _ => self.forward(),
        }
    }

    fn eligible(&self, pull: &Pull<'_>, seat: &Seat, authors: &[Family]) -> bool {
        independent(
            &self.hosts,
            &self.trees,
            &pull.pr.row.repo,
            pull.issue,
            seat,
            authors,
        )
    }

    fn pick_reviewer(
        &self,
        pull: &Pull<'_>,
        pool: &[Seat],
        authors: &[Family],
        past: &PullHistory,
        requirement: Option<class::Requirement>,
    ) -> Action {
        let retargets = past.outstanding.clone();
        let eligible = |seat: &Seat| {
            pool.contains(seat)
                && self.eligible(pull, seat, authors)
                && self.capable(requirement, seat)
        };
        let load = |seat: &Seat| self.history.load(seat, &pull.pr.row.repo, pull.number());
        let prior = past.handoff(
            pull.number(),
            &pull.pr.row.head,
            ReadyReason::PriorReviewerAsleep,
        );
        if prior
            .prior
            .as_ref()
            .is_some_and(|seat| pool.contains(seat) && HostRecord::sleeping_seat(&self.hosts, seat))
        {
            return self.handoff(prior);
        }
        let preferred = retargets
            .as_ref()
            .map(|(seat, _)| seat)
            .filter(|seat| eligible(seat))
            .or_else(|| {
                past.findings_reviewer
                    .as_ref()
                    .filter(|seat| eligible(seat))
            })
            .or_else(|| {
                past.earlier
                    .iter()
                    .filter(|(seat, _)| eligible(seat))
                    .max_by_key(|(_, earlier)| earlier.seq)
                    .map(|(seat, _)| seat)
            });
        let to = preferred.or_else(|| {
            pool.iter()
                .filter(|seat| eligible(seat))
                .min_by_key(|seat| (load(seat), *seat))
        });
        // No review of the pull request yet: it may wait in a review set (hgl-ai#1769).
        let first = (preferred.is_none()
            && retargets.is_none()
            && past.earlier.is_empty()
            && past.reviewed_heads.is_empty()
            && past.receipts.is_empty())
        .then(|| {
            let mut seats: Vec<Seat> = pool.iter().filter(|s| eligible(s)).cloned().collect();
            seats.sort_by_key(|seat| (load(seat), seat.clone()));
            seats.dedup();
            First {
                seats,
                authors: authors.to_vec(),
            }
        });
        let Some(to) = to else {
            return self.handoff(past.handoff(
                pull.number(),
                &pull.pr.row.head,
                ReadyReason::NoReviewer,
            ));
        };
        if load(to) >= MAX_OUTSTANDING_PRS {
            let mut handoff =
                past.handoff(pull.number(), &pull.pr.row.head, ReadyReason::AtCapacity);
            if preferred.is_some() {
                handoff.reason = ReadyReason::PriorReviewerFull;
                handoff.prior = Some(to.clone());
            }
            return self.handoff(handoff);
        }
        Action::Review {
            pr: pull.number(),
            to: to.clone(),
            stamp: Some(Box::new(self.history.stamps.stamp(
                &TaskKey {
                    repo: pull.pr.row.repo.clone(),
                    issue: pull.number(),
                },
                to,
                &pull.pr.row.head,
                &pull.pr.url,
            ))),
            url: pull.pr.url.clone(),
            retargets,
            first,
            blocking_threads: Vec::new(),
        }
    }

    /// The action for a member of a set being sent, planned again now: its set's review
    /// while it is still a first review at the head it joined with and the set's reviewer
    /// is still allowed for it, else what a single Ready would get (PC-1).
    fn set_member(&self, n: &Note, m: &sets::Member, plan: &sets::Plan, action: Action) -> Action {
        if n.head.as_deref() != Some(m.head.as_str()) {
            return action;
        }
        match (plan, action) {
            (
                sets::Plan::Review { to, set },
                Action::Review {
                    pr,
                    first: Some(first),
                    url,
                    ..
                },
            ) if pr == m.pr && first.seats.contains(to) => {
                let key = TaskKey {
                    repo: n.repo.clone().unwrap_or_default(),
                    issue: pr,
                };
                let mut stamp = self.history.stamps.stamp(&key, to, &m.head, &url);
                // A set holds round 1 requests only; another round goes as it is.
                if stamp.round == 1 {
                    stamp.set.clone_from(set);
                }
                Action::Review {
                    pr,
                    to: to.clone(),
                    stamp: Some(Box::new(stamp)),
                    url,
                    retargets: None,
                    first: None,
                    blocking_threads: Vec::new(),
                }
            }
            (sets::Plan::Handoff(reason), Action::Review { pr, .. }) if pr == m.pr => {
                let key = TaskKey {
                    repo: n.repo.clone().unwrap_or_default(),
                    issue: pr,
                };
                let empty = PullHistory::default();
                let past = self.history.pulls.get(&key).unwrap_or(&empty);
                self.handoff(past.handoff(pr, &m.head, *reason))
            }
            (_, action) => action,
        }
    }

    async fn load<'a>(
        bus: &'a Bus,
        settings: &'a Settings,
        infos: &'a [PrInfo],
    ) -> Result<Facts<'a>> {
        let (hosts, trees, capabilities) =
            tokio::try_join!(bus.hosts(), bus.trees(), bus.caps_list())?;
        let capabilities = capabilities.into_iter().map(|entry| entry.cell).collect();
        let pulls: Vec<_> = infos
            .iter()
            .map(|pr| {
                let issue = state::pr_task(
                    &trees,
                    &pr.row.repo,
                    &pr.branch,
                    pr.row.number,
                    &settings.branch_prefix,
                );
                Pull { pr, issue }
            })
            .collect();
        let mut history = History::default();
        let mut from = 1;
        while let (notes, Some(last)) = bus
            .read_note_history_page_with_ids(from, HISTORY_PAGE)
            .await?
        {
            for (item, id) in notes {
                history.record(item, id.as_deref(), &pulls, settings, &hosts);
            }
            from = last + 1;
        }
        history.keep_current(&pulls);

        Ok(Facts {
            settings,
            bus: Some(bus),
            pulls,
            hosts,
            capabilities,
            trees,
            history,
        })
    }
}

fn independent(
    hosts: &[HostRecord],
    trees: &[TreeRecord],
    repo: &str,
    issue: u64,
    seat: &Seat,
    authors: &[Family],
) -> bool {
    if HostRecord::sleeping_seat(hosts, seat) {
        return false;
    }
    let mut records = hosts
        .iter()
        .flat_map(|host| &host.seats)
        .filter(|record| &record.seat == seat)
        .peekable();
    records.peek().is_some()
        && records.all(|record| record.role == Role::Reviewer && !authors.contains(&record.family))
        && !trees.iter().any(|tree| {
            !tree.review && tree.task.repo == repo && tree.task.issue == issue && &tree.seat == seat
        })
}

// Keep the pending action and any fixed digest line together before any side effect.
// The source body remains in HGL_NOTES, so even a large receipt fits the checkpoint.
#[derive(Serialize, Deserialize)]
struct Pending {
    seq: u64,
    action: Action,
    line: Option<String>,
}

impl Pending {
    fn new(item: &StreamNote, action: Action) -> Self {
        let label = |pr| {
            format!(
                "{}#{pr} at {}",
                item.note.repo.as_deref().unwrap_or(""),
                item.note.head.as_deref().unwrap_or("")
            )
        };
        let line = match &action {
            Action::Review {
                pr,
                to,
                retargets: Some((seat, old)),
                ..
            } => Some(format!(
                "{} → review by {to}, retargeted from {seat} at {}",
                label(*pr),
                short(old)
            )),
            Action::Review { pr, to, stamp, .. } => {
                Some(match stamp.as_ref().and_then(|stamp| stamp.set.as_ref()) {
                    Some(set) => format!(
                        "{} → review by {to} in a set of {}",
                        label(*pr),
                        set.members.len()
                    ),
                    None => format!("{} → review by {to}", label(*pr)),
                })
            }
            Action::MergeReview { pr, to, .. } => {
                Some(format!("{} → merge-only review by {to}", label(*pr)))
            }
            Action::Candidate { pr } => Some(format!(
                "{} → landing candidate (clean receipt by {})",
                label(*pr),
                item.note.sender
            )),
            Action::Draft { pr, .. } => Some(format!(
                "{} → parked: draft, routed once marked ready",
                label(*pr)
            )),
            Action::Forward { .. }
            | Action::RejectReceipt { .. }
            | Action::MergeReviewWait { .. }
            | Action::MergeReviewCarried { .. }
            | Action::Sendback { .. }
            | Action::Superseded { .. }
            | Action::RetryDelta
            | Action::AlreadyRouted => None,
        };
        Self {
            seq: item.seq,
            action,
            line,
        }
    }

    fn recipient(&self) -> Option<&Seat> {
        match &self.action {
            Action::Forward { to, .. }
            | Action::RejectReceipt { to, .. }
            | Action::Review { to, .. } => Some(to),
            // Either the implementor got the sendback or the controller got the receipt.
            // A superseded note is dropped or, if GitHub says it is current, forwarded.
            Action::Sendback { .. }
            | Action::MergeReview { .. }
            | Action::MergeReviewWait { .. }
            | Action::MergeReviewCarried { .. }
            | Action::Candidate { .. }
            | Action::Superseded { .. }
            | Action::Draft { .. }
            | Action::RetryDelta
            | Action::AlreadyRouted => None,
        }
    }

    fn delivered_line(&self, note: &Note) -> Option<String> {
        match (&self.action, note.kind) {
            (Action::Review { .. } | Action::MergeReview { .. }, Kind::Review) => self.line.clone(),
            (Action::Sendback { pr, .. }, Kind::Sendback) => Some(sendback_line(note, *pr)),
            (Action::Forward { ready, .. }, Kind::Ready) => {
                ready_forward_line(note, ready.as_ref())
            }
            (Action::Superseded { .. }, Kind::Ready) => ready_forward_line(note, None),
            (Action::MergeReview { pr, .. }, Kind::Ready) => {
                ready_forward_line(note, ReadyHandoff::from_header(note, *pr).as_ref())
            }
            _ => None,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Checkpoint {
    after: u64,
    digest: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checked_digest: Option<u64>,
    #[serde(default)]
    outbox: Option<Pending>,
    /// Source sequence to PR number. Bodies stay in HGL_NOTES.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    waiting: BTreeMap<u64, u64>,
    /// Delta receipts awaiting one more comparison after the next fresh page.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    delta_retry: BTreeSet<u64>,
    /// Source sequence to repository and PR number of a `ready` parked while its PR is
    /// a draft.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    drafts: BTreeMap<u64, (String, u64)>,
    /// Source sequence to repository and PR number of a merge-only `ready` parked while
    /// Trial E waits on landing-tree builds (hgl-ai#1937) or monitors an open carried head.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    merge_wait: BTreeMap<u64, (String, u64)>,
    /// Parked merge-only `ready` notes whose Trial E carry pass has already been recorded.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    merge_carried: BTreeSet<u64>,
    /// The parked source whose outcome the next digest reports. The parking round's
    /// digest already used `after`'s ID, so this one needs its own (hgl-ai#688).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    undraft_digest: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    carry_digest: Option<u64>,
    /// A review set member whose send the next digest reports: a set goes out in a round
    /// that may read no note, whose `after` an earlier digest already used (hgl-ai#1769).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    set_digest: Option<u64>,
    /// Round 1 Readys waiting for their repository's review set, by repository
    /// (hgl-ai#1769).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    sets: BTreeMap<String, sets::Waiting>,
    /// A due set whose members are being sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sending: Option<sets::Sending>,
    // The previous checkpoint format kept a tentative plan. Recover any message
    // it already published before processing the original input again.
    #[serde(rename = "pending", skip_serializing_if = "Option::is_none")]
    legacy: Option<(u64, serde_json::Value)>,
}

impl Checkpoint {
    async fn load(bus: &Bus) -> Result<(Self, u64)> {
        let Some(e) = bus.state_get(CHECKPOINT).await? else {
            return Ok((Self::default(), 0));
        };
        let c =
            serde_json::from_str(&e.value).map_err(|e| invalid(format!("{CHECKPOINT}: {e}")))?;
        Ok((c, e.revision))
    }

    async fn save(&self, bus: &Bus, lease: &LandLock, revision: &mut u64) -> Result<()> {
        lease.confirm("routing").await?;
        *revision = bus
            .state_update(
                CHECKPOINT,
                &serde_json::to_string(self).expect("routing checkpoint encodes"),
                *revision,
            )
            .await?;
        Ok(())
    }

    fn finish(&mut self, seq: u64, line: Option<String>) {
        if let Some(Pending {
            seq: parked,
            action,
            ..
        }) = &self.outbox
            && *parked == seq
        {
            match action {
                Action::RetryDelta => {
                    self.delta_retry.insert(seq);
                }
                Action::Draft { repo, pr } => {
                    self.drafts.insert(seq, (repo.clone(), *pr));
                }
                Action::MergeReviewWait { repo, pr } => {
                    self.merge_wait.insert(seq, (repo.clone(), *pr));
                }
                _ => {}
            }
        }
        // A parked draft Ready finishes after later notes.
        self.after = self.after.max(seq);
        self.outbox = None;
        self.add_line(line);
    }

    fn add_line(&mut self, line: Option<String>) {
        if let Some(line) = line
            && !self.digest.contains(&line)
        {
            self.digest.push(line);
        }
    }

    async fn flush(
        &mut self,
        bus: &Bus,
        settings: &Settings,
        lease: &LandLock,
        revision: &mut u64,
        retry: bool,
    ) -> Result<()> {
        if !self.digest.is_empty() {
            let id = match (
                self.checked_digest,
                self.undraft_digest,
                self.set_digest,
                self.carry_digest,
            ) {
                (Some(seq), _, _, _) => format!("coord-routing-digest-checked-{seq}"),
                (None, Some(seq), _, _) => format!("coord-routing-digest-undraft-{seq}"),
                (None, None, Some(seq), _) => format!("coord-routing-digest-set-{seq}"),
                (None, None, None, Some(seq)) => format!("coord-routing-digest-carry-{seq}"),
                (None, None, None, None) => format!("coord-routing-digest-{}", self.after),
            };
            if !retry
                || bus
                    .retained_note(Some(&settings.controller), self.after + 1, &id)
                    .await?
                    .is_none()
            {
                let note = Note::new(
                    settings.coord_seat.clone(),
                    settings.controller.clone(),
                    Kind::Note,
                    format!(
                        "[coord] Review routing\n\n{}- {}\n",
                        bus.state_get(state::KEY_PRS)
                            .await?
                            .and_then(|entry| crate::table::Table::parse(&entry.value).conflicts)
                            .map_or_else(String::new, |(conflicts, checked)| {
                                format!("- PRs conflicting with main: {conflicts} of {checked} checked\n")
                            }),
                        self.digest.join("\n- ")
                    ),
                );
                lease.confirm("routing").await?;
                bus.send_with_id(&note, &id).await?;
            }
            self.digest.clear();
            self.checked_digest = None;
            self.undraft_digest = None;
            self.set_digest = None;
            self.carry_digest = None;
            self.save(bus, lease, revision).await?;
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "integration-tests"))]
pub(crate) async fn round<G: Gh>(
    gh: &G,
    settings: &Settings,
    bus: &Bus,
    infos: &[PrInfo],
) -> Result<()> {
    // Boxed as the coordinator boxes it: tests await many rounds in one body.
    Box::pin(round_with(
        gh,
        settings,
        bus,
        infos,
        &(),
        chrono::Utc::now(),
    ))
    .await
}

/// A round at a scripted time: review set windows are judged against `now`.
#[cfg(all(test, feature = "integration-tests"))]
pub(crate) async fn round_at<G: Gh>(
    gh: &G,
    settings: &Settings,
    bus: &Bus,
    infos: &[PrInfo],
    now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    Box::pin(round_with(gh, settings, bus, infos, &(), now)).await
}

#[cfg(all(test, feature = "integration-tests"))]
pub(crate) async fn round_with<G: Gh>(
    gh: &G,
    settings: &Settings,
    bus: &Bus,
    infos: &[PrInfo],
    judgement: &impl Judgement,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    Box::pin(Coordinator::new(gh, settings, bus, judgement).route_through(infos, now, u64::MAX))
        .await
        .map(|_| ())
}

/// Both readers share the routing lease, checkpoint and reviewer history.
pub struct Coordinator<'a, G, J> {
    gh: &'a G,
    settings: &'a Settings,
    bus: &'a Bus,
    judgement: &'a J,
}

impl<'a, G: Gh, J: Judgement> Coordinator<'a, G, J> {
    pub fn new(gh: &'a G, settings: &'a Settings, bus: &'a Bus, judgement: &'a J) -> Self {
        Self {
            gh,
            settings,
            bus,
            judgement,
        }
    }
    /// Watch both destinations without taking deliveries from either seat.
    pub async fn watch_readys(&self, notes_read: &tokio::sync::Notify) {
        let s = self.settings;
        let bus = self.bus;
        if s.coord_seat.is_reserved() {
            std::future::pending::<()>().await;
        }
        let mut after = None;
        let mut retry = false;
        loop {
            if let Err(e) = ready::next(s, bus, &mut after, retry).await {
                tracing::warn!("waiting for Ready notes: {e}");
                // Resume when the task index can read the notes stream again.
                // Keep our position so a Ready published during recovery wakes us.
                notes_read.notified().await;
                continue;
            }
            let _unit = hgl_ai_bus::upgrade::work().unit().await;
            retry = match Box::pin(self.route_ready()).await {
                Ok(parked) => parked,
                Err(e) => {
                    tracing::warn!("routing at Ready: {e}");
                    false
                }
            };
        }
    }

    /// A Ready needs current heads, labels and cross-repository reviewer load. Only the
    /// scheduled round publishes tables, applies tiers and drives the train.
    pub(crate) async fn route_ready(&self) -> Result<bool> {
        use crate::{coord, table};
        use chrono::Utc;
        let (gh, s, bus) = (self.gh, self.settings, self.bus);
        if crate::guard::hold_now(bus).await?.is_some() {
            return Ok(false);
        }
        let through = bus.notes_tail().await?.1;
        let result = async {
            let (infos, rate, missing) = coord::round(gh, s).await?;
            let change = table::hold_after(&rate, s.hold_below, None, Utc::now());
            if matches!(change, table::HoldChange::Set(_)) {
                return coord::write_hold(bus, s, &change, &rate, None)
                    .await
                    .map(|_| false);
            }
            for repo in missing {
                tracing::warn!("{}: no answer for this repository", s.full(&repo));
            }
            if crate::guard::hold_now(bus).await?.is_some() {
                return Ok(false);
            }
            Box::pin(self.route_pass(&infos, Utc::now(), through, false)).await
        }
        .await;
        match result {
            Err(Error::GraphqlReserve(rate)) => {
                coord::hold_incomplete(Some(bus), s, &rate, &mut std::io::sink()).await?;
                Ok(false)
            }
            Err(Error::RateLimited(m)) => {
                coord::on_rate_limit(gh, s, Some(bus), None, &m, Utc::now(), &mut std::io::sink())
                    .await;
                Ok(false)
            }
            other => other,
        }
    }

    /// Never decide a note against a forge snapshot begun before that note arrived.
    /// Return whether a parked Ready needs another look for its mirror.
    pub(crate) async fn route_through(
        &self,
        infos: &[PrInfo],
        now: chrono::DateTime<chrono::Utc>,
        through: u64,
    ) -> Result<bool> {
        self.route_pass(infos, now, through, true).await
    }

    async fn route_pass(
        &self,
        infos: &[PrInfo],
        now: chrono::DateTime<chrono::Utc>,
        through: u64,
        scheduled: bool,
    ) -> Result<bool> {
        let Self {
            gh,
            settings,
            bus,
            judgement,
        } = *self;
        // Manual deployments still record authorship and check standing comments.
        // A reserved seat cannot send alerts.
        let manual = settings.review_coordinator().is_none();
        let lease = match LandLock::acquire_named(
            bus,
            LOCK,
            &crate::lock::holder(settings, "review routing"),
            std::time::Duration::ZERO,
        )
        .await
        {
            Ok(lease) => lease,
            Err(Error::Locked(_)) => {
                // Such a round shows no routing time while the other pass does the work.
                tracing::info!("another review routing pass is running");
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        let spans = Spans::new("routing", std::time::Duration::ZERO);
        let result = async {
            lease.confirm("recording PR authorship").await?;
            let trees = spans.time("task trees", "-", Box::pin(bus.trees())).await?;
            spans
                .time(
                    "authorship",
                    "-",
                    Box::pin(crate::authors::record_round(bus, infos, &trees)),
                )
                .await?;
            spans
                .time(
                    "controller Readys",
                    "-",
                    Box::pin(crate::authors::record_controller_readys(
                        bus,
                        &settings.controller,
                        &trees,
                        &lease,
                        through,
                    )),
                )
                .await?;
            spans
                .time(
                    "owner requests",
                    "-",
                    Box::pin(crate::authors::record_owner_requests(
                        |repo| forge::for_repo(gh, settings, repo),
                        settings,
                        bus,
                        through,
                    )),
                )
                .await?;
            if manual {
                Ok(false)
            } else {
                // Boxed: the routing pass is most of this future, and a debug build gives each
                // inline await of it a separate stack slot in every caller's poll frame.
                let route = Route {
                    gh,
                    settings,
                    bus,
                    lease: &lease,
                    infos,
                    now,
                    trees: &trees,
                    spans: &spans,
                };
                Box::pin(run(&route, judgement, through)).await
            }
        }
        .await;
        if settings.coord_seat.is_reserved() {
            lease.release().await;
            return result;
        }
        let result = if result.as_ref().is_err_and(stop_round) {
            result
        } else {
            match spans
                .time(
                    "stalled Readys",
                    "-",
                    Box::pin(watchdog::alert(gh, settings, bus, infos, &lease, now)),
                )
                .await
            {
                Err(e) if stop_round(&e) => Err(e),
                alerts => result.and_then(|retry| alerts.map(|_| retry)),
            }
        };
        // Scheduled audits take only spare seats after finals, without
        // releasing arbitration to another routing pass between the two.
        let result = match result {
            Ok(retry) if scheduled => spans
                .time(
                    "wide reviews",
                    "-",
                    Box::pin(wide::round(bus, settings, infos, &lease, |repo| {
                        forge::for_repo(gh, settings, repo)
                    })),
                )
                .await
                .map(|()| retry),
            other => other,
        };
        lease.release().await;
        result
    }
}

/// Coordinator forwards retain the author's identity. Their message ID marks
/// them as outputs even if their source has already expired.
fn direct_ready(s: &Settings, note: &Note, id: Option<&str>) -> bool {
    note.recipient == s.controller
        && note.kind == Kind::Ready
        && note.repo.as_deref().is_some_and(|repo| automatic(s, repo))
        && forwarded_from(id).is_none()
}

async fn report_direct_ready(
    bus: &Bus,
    settings: &Settings,
    hosts: &[HostRecord],
    lease: &LandLock,
    item: &StreamNote,
) -> Result<()> {
    let id = format!("coord-direct-ready-{}", item.seq);
    if bus
        .retained_note(Some(&settings.controller), item.seq + 1, &id)
        .await?
        .is_some()
    {
        return Ok(());
    }
    let n = &item.note;
    let host = hosts
        .iter()
        .find(|host| host.seats.iter().any(|seat| seat.seat == n.sender))
        .filter(|host| Seat::new(host.host.as_str()).is_ok())
        .map_or("unknown", |host| host.host.as_str());
    let mut alert = Note::new(
        settings.coord_seat.clone(),
        settings.controller.clone(),
        Kind::Note,
        format!(
            "[coord] Direct Ready: {}#{} from {} (host {host}) reached {} at sequence {}. The coordinator is routing it.",
            n.repo.as_deref().unwrap_or_default(),
            n.issue,
            n.sender,
            n.recipient,
            item.seq
        ),
    );
    alert.repo.clone_from(&n.repo);
    alert.issue = n.issue;
    alert.head.clone_from(&n.head);
    lease.confirm("reporting direct Ready").await?;
    bus.send_with_id(&alert, &id).await?;
    Ok(())
}

async fn run<G: Gh>(
    route: &Route<'_, G>,
    judgement: &impl Judgement,
    through: u64,
) -> Result<bool> {
    let Route {
        gh,
        settings,
        bus,
        lease,
        infos,
        trees,
        spans,
        ..
    } = *route;
    let (mut c, mut revision) = Checkpoint::load(bus).await?;
    if c.after > through
        || c.outbox.as_ref().is_some_and(|p| p.seq > through)
        || c.legacy.as_ref().is_some_and(|(seq, _)| *seq > through)
    {
        return Ok(false);
    }
    c.flush(bus, settings, lease, &mut revision, true).await?;
    let inbox = settings.review_inboxes();
    if let Some((seq, action)) = c.legacy.take() {
        let id = routed_id(seq);
        if let Some(sent) = bus.retained_note(None, seq + 1, &id).await? {
            let note = sent.note;
            let line = match note.kind {
                Kind::Review | Kind::Sendback if note.sender == settings.coord_seat => {
                    let pr = action
                        .get("Sendback")
                        .and_then(|v| v["pr"].as_u64())
                        .unwrap_or(note.issue);
                    let route = if note.kind == Kind::Review {
                        "review by"
                    } else {
                        "sendback to"
                    };
                    Some(format!(
                        "{}#{pr} at {} → {route} {}",
                        note.repo.as_deref().unwrap_or(""),
                        note.head.as_deref().unwrap_or(""),
                        note.recipient
                    ))
                }
                _ => None,
            };
            c.finish(seq, line);
        }
        c.save(bus, lease, &mut revision).await?;
    }
    if let Some(pending) = &c.outbox {
        let seq = pending.seq;
        let id = routed_id(seq);
        let sent = bus.retained_note(pending.recipient(), seq + 1, &id).await?;
        let line = if let Some(sent) = sent {
            pending.delivered_line(&sent.note)
        } else if c
            .sending
            .as_ref()
            .is_some_and(|sending| sending.left.iter().any(|(m, _)| m.seq == seq))
        {
            // A member of a set being sent: the send below plans it again.
            None
        } else {
            let (notes, _) = bus.read_page(&inbox, seq, 1).await?;
            match notes.first().filter(|item| item.seq == seq) {
                Some(item) => {
                    if matches!(pending.action, Action::MergeReview { .. })
                        && let Some(pr) = screen_review(bus, &item.note, &pending.action).await?
                    {
                        c.waiting.insert(seq, pr);
                        c.finish(seq, None);
                        c.save(bus, lease, &mut revision).await?;
                        return checks::drain(route, judgement, &mut c, &mut revision).await;
                    }
                    if matches!(
                        pending.action,
                        Action::Review { .. } | Action::MergeReviewCarried { .. }
                    ) {
                        let load = Box::pin(Facts::load(bus, settings, infos));
                        let facts = spans.time("note history", "-", load).await?;
                        let plan = Box::pin(facts.plan_item(gh, item));
                        let action = spans.time("plan", note_repo(&item.note), plan).await?;
                        if let Some(pr) = screen_review(bus, &item.note, &action).await? {
                            c.waiting.insert(seq, pr);
                            c.finish(seq, None);
                            c.save(bus, lease, &mut revision).await?;
                            return checks::drain(route, judgement, &mut c, &mut revision).await;
                        }
                        c.outbox = Some(Pending::new(item, action));
                        c.save(bus, lease, &mut revision).await?;
                    }
                    let resume = Box::pin(execute(
                        gh,
                        settings,
                        bus,
                        lease,
                        infos,
                        item,
                        c.outbox.as_ref().unwrap(),
                    ));
                    match spans
                        .time("dispatch", note_repo(&item.note), resume)
                        .await?
                    {
                        ExecOutcome::Done(line, _) => line,
                        ExecOutcome::MergeWait(repo, pr) => {
                            c.merge_wait.insert(seq, (repo, pr));
                            None
                        }
                        ExecOutcome::MergeCarried(repo, pr, line) => {
                            c.merge_wait.insert(seq, (repo, pr));
                            c.merge_carried.insert(seq);
                            Some(line)
                        }
                    }
                }
                None => {
                    tracing::warn!(seq, "routing source is no longer retained");
                    None
                }
            }
        };
        c.finish(seq, line);
        c.save(bus, lease, &mut revision).await?;
    }
    // A parked Ready occupies at most 43 bytes in the checkpoint map. Leave
    // ample room for the normal outbox and digest under the hub's value limit.
    let room = 4096usize.saturating_sub(
        c.waiting.len()
            + c.drafts.len()
            + c.merge_wait.len()
            + c.sets.values().map(|set| set.members.len()).sum::<usize>(),
    );
    let (mut notes, mut last) = if room == 0 {
        (Vec::new(), None)
    } else {
        bus.read_page_with_ids(&inbox, c.after + 1, ROUND_NOTES.min(room))
            .await?
    };
    if last.is_some_and(|seq| seq > through) {
        notes.retain(|(item, _)| item.seq <= through);
        last = Some(through);
    }
    // Snapshot only previous failures. Read new inputs first even when a
    // historical comparison keeps failing, and never rewind the checkpoint.
    for seq in c
        .delta_retry
        .iter()
        .copied()
        .take(ROUND_NOTES)
        .collect::<Vec<_>>()
    {
        let (retry, _) = Box::pin(bus.read_page_with_ids(&inbox, seq, 1)).await?;
        if let Some(source) = retry
            .into_iter()
            .find(|(item, _)| item.seq == seq && item.note.recipient == settings.coord_seat)
        {
            notes.push(source);
        } else {
            tracing::warn!(seq, "review delta source is no longer retained");
            c.delta_retry.remove(&seq);
            c.save(bus, lease, &mut revision).await?;
        }
    }
    let mut facts = None;
    for (item, id) in notes {
        let n = &item.note;
        if hgl_ai_proto::is_protected_build_subject(&item.subject) {
            continue;
        }
        let direct = n.recipient == settings.controller;
        if !direct {
            lease.confirm("recording Ready authorship").await?;
            crate::authors::record_ready(bus, trees, n).await?;
            #[cfg(test)]
            if bus.state_get("test.fault.ready-authors").await?.is_some() {
                return Err(invalid("stopped after recording Ready authorship"));
            }
        }
        let mut action = if let Err(error) = check_incoming_receipt(settings, &item) {
            Action::RejectReceipt {
                to: n.sender.clone(),
                diagnostic: error.to_string(),
            }
        } else if direct && !direct_ready(settings, n, id.as_deref()) {
            continue;
        } else if settings.review_pools.is_empty() {
            Action::forward(&settings.controller)
        } else {
            let facts = match &facts {
                Some(facts) => facts,
                None => {
                    let load = Box::pin(Facts::load(bus, settings, infos));
                    facts.insert(spans.time("note history", "-", load).await?)
                }
            };
            if direct {
                report_direct_ready(bus, settings, &facts.hosts, lease, &item).await?;
            }
            // Keep both planning sites off the routing pass's stack.
            spans
                .time("plan", note_repo(n), Box::pin(facts.plan_item(gh, &item)))
                .await?
        };
        if c.delta_retry.remove(&item.seq) {
            if matches!(action, Action::Review { .. } | Action::RetryDelta) {
                c.undraft_digest = Some(item.seq);
            }
            if matches!(action, Action::RetryDelta) {
                c.add_line(Some(format!(
                    "Receipt {} → delta ancestry still unavailable, forwarded to controller",
                    item.seq
                )));
                action = Action::forward(&settings.controller);
            }
        }
        // Boxed: two inline copies of this future overflow a test thread's stack.
        let repo = note_repo(&item.note);
        let dispatch = route.dispatch(&mut c, &mut revision, &mut facts, &item, action);
        spans.time("dispatch", repo, Box::pin(dispatch)).await?;
    }
    for parked in [ParkedKind::Draft, ParkedKind::MergeWait] {
        let recheck = route.recheck_parked(parked, &mut c, &mut revision, &mut facts);
        spans.time("parked Readys", "-", Box::pin(recheck)).await?;
    }
    // Review sets whose window has ended or that are full, and a send a restart cut short.
    if c.sending.is_some() || !c.sets.is_empty() {
        let sets = route.send_sets(&mut c, &mut revision, &mut facts);
        spans.time("review sets", "-", Box::pin(sets)).await?;
    }
    // Keep the digest ID tied to its routed input when the page ends with
    // controller inbox traffic. A replay can read the earlier digest itself.
    c.flush(bus, settings, lease, &mut revision, false).await?;
    if let Some(last) = last
        && c.after != last
    {
        c.after = last;
        c.save(bus, lease, &mut revision).await?;
    }
    checks::drain(route, judgement, &mut c, &mut revision).await
}

/// The repository a note's time is charged to.
fn note_repo(n: &Note) -> &str {
    n.repo.as_deref().unwrap_or("-")
}

struct Route<'r, G> {
    gh: &'r G,
    settings: &'r Settings,
    bus: &'r Bus,
    lease: &'r LandLock,
    infos: &'r [PrInfo],
    /// The round's time: review set windows are judged against it.
    now: chrono::DateTime<chrono::Utc>,
    /// The task trees as read when the pass began.
    trees: &'r [TreeRecord],
    spans: &'r Spans,
}

impl<'r, G: Gh> Route<'r, G> {
    /// Park, or record and carry out, one planned note; the checkpoint keeps the plan
    /// across the side effect.
    async fn dispatch(
        &self,
        c: &mut Checkpoint,
        revision: &mut u64,
        facts: &mut Option<Facts<'_>>,
        item: &StreamNote,
        action: Action,
    ) -> Result<()> {
        self.dispatch_planned(c, revision, facts, item, action, true)
            .await
    }

    /// `dispatch`; with `join` a first review may wait in its repository's review set.
    async fn dispatch_planned(
        &self,
        c: &mut Checkpoint,
        revision: &mut u64,
        facts: &mut Option<Facts<'_>>,
        item: &StreamNote,
        action: Action,
        join: bool,
    ) -> Result<()> {
        let (bus, lease) = (self.bus, self.lease);
        if let Some(pr) = screen_review(bus, &item.note, &action).await? {
            c.waiting.insert(item.seq, pr);
            c.finish(item.seq, None);
            return c.save(bus, lease, revision).await;
        }
        if join && let Some(line) = self.join_set(c, item, &action).await? {
            c.finish(item.seq, Some(line));
            return c.save(bus, lease, revision).await;
        }
        c.outbox = Some(Pending::new(item, action));
        c.save(bus, lease, revision).await?;
        match execute(
            self.gh,
            self.settings,
            bus,
            lease,
            self.infos,
            item,
            c.outbox.as_ref().unwrap(),
        )
        .await?
        {
            ExecOutcome::Done(line, sent) => {
                if let (Some(facts), Some(sent)) = (facts, sent) {
                    let id = routed_id(item.seq);
                    facts.history.record(
                        *sent,
                        Some(&id),
                        &facts.pulls,
                        self.settings,
                        &facts.hosts,
                    );
                }
                c.finish(item.seq, line);
            }
            ExecOutcome::MergeWait(repo, pr) => {
                c.merge_wait.insert(item.seq, (repo, pr));
                c.merge_carried.remove(&item.seq);
                c.finish(item.seq, None);
            }
            ExecOutcome::MergeCarried(repo, pr, line) => {
                c.merge_wait.insert(item.seq, (repo, pr));
                c.merge_carried.insert(item.seq);
                c.finish(item.seq, Some(line));
            }
        }
        c.save(bus, lease, revision).await
    }

    async fn recheck_parked(
        &self,
        kind: ParkedKind,
        c: &mut Checkpoint,
        revision: &mut u64,
        facts: &mut Option<Facts<'r>>,
    ) -> Result<()> {
        let seqs: Vec<u64> = match kind {
            ParkedKind::Draft => c.drafts.keys().copied().collect(),
            ParkedKind::MergeWait => c.merge_wait.keys().copied().collect(),
        };
        let seats = self.settings.review_inboxes();
        for seq in seqs {
            let (notes, _) = self.bus.read_page(&seats, seq, 1).await?;
            let Some(item) = notes.into_iter().find(|item| item.seq == seq) else {
                tracing::warn!(seq, "parked Ready is no longer retained");
                let (repo, pr) = match kind {
                    ParkedKind::Draft => {
                        c.undraft_digest = Some(seq);
                        c.drafts.remove(&seq).expect("listed parked Ready")
                    }
                    ParkedKind::MergeWait => {
                        c.carry_digest = Some(seq);
                        c.merge_carried.remove(&seq);
                        c.merge_wait.remove(&seq).expect("listed parked Ready")
                    }
                };
                let why = match kind {
                    ParkedKind::Draft => "expired before the PR left draft",
                    ParkedKind::MergeWait => "expired while waiting on same-patch builds",
                };
                c.add_line(Some(format!(
                    "{repo}#{pr} → parked Ready at note {seq} {why}; route it by hand"
                )));
                c.save(self.bus, self.lease, revision).await?;
                continue;
            };
            if matches!(kind, ParkedKind::MergeWait)
                && let Some((repo, pr)) = c.merge_wait.get(&seq).cloned()
            {
                let in_open = self
                    .infos
                    .iter()
                    .any(|i| i.row.repo == repo && i.row.number == pr);
                if !in_open {
                    let current = crate::gate::fetch_pr(self.gh, self.settings, &repo, pr).await?;
                    if current.state != "open" || current.merged {
                        c.merge_wait.remove(&seq);
                        c.merge_carried.remove(&seq);
                        c.save(self.bus, self.lease, revision).await?;
                        continue;
                    }
                }
            }
            let action = if self.settings.review_pools.is_empty() {
                Action::forward(&self.settings.controller)
            } else {
                let loaded = match facts {
                    Some(loaded) => loaded,
                    None => facts.insert(Facts::load(self.bus, self.settings, self.infos).await?),
                };
                self.spans
                    .time(
                        "plan parked",
                        note_repo(&item.note),
                        Box::pin(loaded.plan_item(self.gh, &item)),
                    )
                    .await?
            };
            if matches!(kind, ParkedKind::MergeWait) {
                match &action {
                    Action::MergeReviewWait { .. } => {
                        if c.merge_carried.remove(&seq) {
                            c.save(self.bus, self.lease, revision).await?;
                        }
                        continue;
                    }
                    Action::MergeReviewCarried {
                        pr,
                        head: planned_head,
                        main: planned_main,
                    } => {
                        let repo = item.note.repo.as_deref().unwrap_or("");
                        let record = !c.merge_carried.contains(&seq);
                        let forge = forge::for_repo(self.gh, self.settings, repo)?;
                        match confirm_and_record_merge_carried(
                            &forge,
                            self.settings,
                            self.bus,
                            self.lease,
                            &item,
                            repo,
                            *pr,
                            planned_head,
                            planned_main,
                            record,
                        )
                        .await?
                        {
                            CarriedOutcome::Done => {
                                c.merge_wait.remove(&seq);
                                c.merge_carried.remove(&seq);
                                c.save(self.bus, self.lease, revision).await?;
                            }
                            CarriedOutcome::Carried(line) => {
                                if record {
                                    c.merge_carried.insert(seq);
                                    c.carry_digest = Some(seq);
                                    c.add_line(Some(line));
                                    c.save(self.bus, self.lease, revision).await?;
                                }
                            }
                            CarriedOutcome::KeepWaiting => {
                                if c.merge_carried.remove(&seq) {
                                    c.save(self.bus, self.lease, revision).await?;
                                }
                            }
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            let still_parked = match kind {
                ParkedKind::Draft => matches!(action, Action::Draft { .. }),
                ParkedKind::MergeWait => false,
            };
            if still_parked {
                continue;
            }
            match kind {
                ParkedKind::Draft => {
                    c.drafts.remove(&seq);
                    c.undraft_digest = Some(seq);
                }
                ParkedKind::MergeWait => {
                    c.merge_wait.remove(&seq);
                    c.merge_carried.remove(&seq);
                    c.carry_digest = Some(seq);
                }
            }
            Box::pin(self.dispatch(c, revision, facts, &item, action)).await?;
        }
        Ok(())
    }

    /// A first review joins its repository's review set (hgl-ai#1769) unless the pool's
    /// window is 0 or the pull request is small (hgl-ai#1784); then, as any other review,
    /// it takes its pull request out of the set, so it is asked for once. The digest line
    /// when it joins.
    async fn join_set(
        &self,
        c: &mut Checkpoint,
        item: &StreamNote,
        action: &Action,
    ) -> Result<Option<String>> {
        let Action::Review { pr, first, .. } = action else {
            return Ok(None);
        };
        let n = &item.note;
        let (Some(repo), Some(head)) = (n.repo.as_deref(), n.head.as_deref()) else {
            return Ok(None);
        };
        let pool = self.settings.review_pools.get(repo);
        let window = pool.map_or(0, |pool| pool.review_window_minutes);
        if first.is_none() || window == 0 || n.kind != Kind::Ready {
            sets::leave(&mut c.sets, repo, *pr);
            return Ok(None);
        }
        if let Some(lines) = self.small(repo, *pr, head).await? {
            sets::leave(&mut c.sets, repo, *pr);
            c.add_line(Some(format!(
                "{repo}#{pr} at {head} is small ({lines} lines): reviewed at once, in no set"
            )));
            return Ok(None);
        }
        let max = pool.map_or(1, |pool| pool.review_set_max);
        let member = sets::Member {
            seq: item.seq,
            pr: *pr,
            head: head.to_owned(),
        };
        let size = sets::join(&mut c.sets, repo, member, self.now);
        let ends = chrono::DateTime::from_timestamp(c.sets[repo].ends(window), 0)
            .map_or_else(String::new, |t| t.format("%H:%MZ").to_string());
        Ok(Some(format!(
            "{repo}#{pr} at {head} → waiting for a review set ({size} of {max}, sent by {ends})"
        )))
    }

    /// The changed lines of `pr` at `head` against `main` when the pull request is small;
    /// `None` when it is not, or when its size cannot be read (it then waits in a set).
    async fn small(&self, repo: &str, pr: u64, head: &str) -> Result<Option<u64>> {
        let limit = self.settings.gates.get(repo).map_or_else(
            || hgl_ai_config::RepoGate::default().small_lines,
            |g| g.small_lines,
        );
        if limit == 0 {
            return Ok(None);
        }
        let read = async {
            let main = crate::gate::main_head(self.gh, self.settings, repo).await?;
            crate::forge::for_repo(self.gh, self.settings, repo)?
                .pull_diff_stats(repo, pr, &main, head)
                .await
        };
        match read.await {
            Ok(files) => {
                let (added, deleted) = files.iter().fold((0u64, 0u64), |(a, d), f| {
                    (a.saturating_add(f.additions), d.saturating_add(f.deletions))
                });
                Ok(hgl_ai_config::is_small(added, deleted, limit)
                    .then(|| added.saturating_add(deleted)))
            }
            Err(e) if stop_round(&e) => Err(e),
            Err(e) => {
                tracing::warn!(repo, pr, error = %e, "reading the size of a Ready; it waits in a review set");
                Ok(None)
            }
        }
    }

    /// Send each review set that is due: its window has ended, it is full, or its pool no
    /// longer routes. A send a restart cut short is finished first.
    async fn send_sets(
        &self,
        c: &mut Checkpoint,
        revision: &mut u64,
        facts: &mut Option<Facts<'r>>,
    ) -> Result<()> {
        if c.sending.is_some() {
            self.send_left(c, revision, facts, true).await?;
        }
        let due: Vec<String> = c
            .sets
            .iter()
            .filter(|(repo, set)| {
                self.settings
                    .review_pools
                    .get(*repo)
                    .filter(|pool| pool.automatic(repo, &self.settings.spec_repos))
                    .is_none_or(|pool| {
                        set.due(self.now, pool.review_window_minutes, pool.review_set_max)
                    })
            })
            .map(|(repo, _)| repo.clone())
            .collect();
        let inbox = self.settings.review_inboxes();
        for repo in due {
            if facts.is_none() {
                *facts = Some(Facts::load(self.bus, self.settings, self.infos).await?);
            }
            let f = facts.as_ref().expect("loaded");
            let mut candidates = Vec::new();
            let mut alone = Vec::new();
            for m in &c.sets[&repo].members {
                let (notes, _) = self.bus.read_page(&inbox, m.seq, 1).await?;
                let still_first = match notes.first().filter(|item| item.seq == m.seq) {
                    Some(item) if item.note.head.as_deref() == Some(m.head.as_str()) => {
                        match f.plan_item(self.gh, item).await? {
                            Action::Review {
                                pr,
                                first: Some(first),
                                ..
                            } if pr == m.pr => Some(first),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                match still_first {
                    Some(first) => candidates.push(sets::Candidate {
                        member: m.clone(),
                        authors: first.authors,
                        seats: first.seats,
                    }),
                    None => alone.push((m.clone(), sets::Plan::Single)),
                }
            }
            let load = |seat: &Seat| f.history.load(seat, &repo, 0);
            let parts = sets::split(&candidates, load);
            let mut left = sets::plans(&candidates, &parts, load, MAX_OUTSTANDING_PRS);
            left.extend(alone);
            c.sets.remove(&repo);
            c.sending = Some(sets::Sending { repo, left });
            c.save(self.bus, self.lease, revision).await?;
            self.send_left(c, revision, facts, false).await?;
        }
        Ok(())
    }

    /// Send the members of the set being sent, in order, each removed once it is out.
    /// `resumed`: a restart cut the send short, so a member may be out already.
    async fn send_left(
        &self,
        c: &mut Checkpoint,
        revision: &mut u64,
        facts: &mut Option<Facts<'r>>,
        resumed: bool,
    ) -> Result<()> {
        let inbox = self.settings.review_inboxes();
        while let Some(sending) = &c.sending {
            let repo = sending.repo.clone();
            let Some((m, plan)) = sending.left.first().cloned() else {
                c.sending = None;
                c.save(self.bus, self.lease, revision).await?;
                break;
            };
            let id = routed_id(m.seq);
            let out = resumed
                && self
                    .bus
                    .retained_note(None, m.seq + 1, &id)
                    .await?
                    .is_some();
            if !out {
                let (notes, _) = self.bus.read_page(&inbox, m.seq, 1).await?;
                match notes.into_iter().find(|item| item.seq == m.seq) {
                    Some(item) => {
                        if facts.is_none() {
                            *facts = Some(Facts::load(self.bus, self.settings, self.infos).await?);
                        }
                        let f = facts.as_ref().expect("loaded");
                        let planned = f.plan_item(self.gh, &item).await?;
                        let action = f.set_member(&item.note, &m, &plan, planned);
                        Box::pin(self.dispatch_planned(c, revision, facts, &item, action, false))
                            .await?;
                        // A restart between a member's note and its removal from the send.
                        #[cfg(test)]
                        if self.bus.state_get("test.fault.set-send").await?.is_some() {
                            return Err(invalid("stopped after sending a review set member"));
                        }
                    }
                    None => {
                        tracing::warn!(
                            seq = m.seq,
                            "a review set member's Ready is no longer retained"
                        );
                        c.add_line(Some(format!(
                            "{repo}#{} → Ready at note {} expired while waiting for its review set; route it by hand",
                            m.pr, m.seq
                        )));
                    }
                }
            }
            if let Some(sending) = &mut c.sending {
                sending.left.retain(|(left, _)| left.seq != m.seq);
            }
            c.set_digest = Some(m.seq);
            c.save(self.bus, self.lease, revision).await?;
        }
        Ok(())
    }
}

fn check_incoming_receipt(settings: &Settings, item: &StreamNote) -> Result<()> {
    let note = &item.note;
    if note.kind != Kind::Receipt
        || note.sender.is_reserved()
        || note.sender.as_str().starts_with("builder-")
        || hgl_ai_proto::is_protected_build_subject(&item.subject)
        || (note.sender.as_str() == "desk" && note.body.starts_with("[desk] Sets: "))
    {
        return Ok(());
    }
    state::validate_receipt(&settings.owner, note).map(|_| ())
}

/// Park a routed Ready when a pre-check rule list is installed.
async fn screen_review(bus: &Bus, source: &Note, action: &Action) -> Result<Option<u64>> {
    // A final is triggered by a reviewer receipt. Only the original Ready
    // can be screened against its implementor's standing Ready comment.
    if source.kind != Kind::Ready {
        return Ok(None);
    }
    let pr = match action {
        Action::Review { pr, .. } | Action::MergeReview { pr, .. } => *pr,
        _ => return Ok(None),
    };
    Ok(bus.precheck_rules_get().await?.map(|_| pr))
}

fn review_note(coord: &Seat, action: &Action, n: &Note, url: &str) -> Note {
    let Action::Review {
        pr,
        to,
        stamp,
        retargets,
        ..
    } = action
    else {
        unreachable!("review plan")
    };
    let repo = n.repo.as_deref().expect("review repo");
    let head = n.head.as_deref().expect("review head");
    let prior = stamp
        .as_ref()
        .map_or_else(String::new, |stamp| format!("\n{}", stamp.body_lines()));
    let moved = retargets.as_ref().map_or_else(String::new, |(seat, old)| {
        format!(
            "\nReplaces the review by {seat} at {}; a receipt there is dropped as superseded.",
            short(old)
        )
    });
    let body = format!(
        "[coord] Review: {repo}#{pr} at {}\n\nReady from {}.\n{url}\n{moved}{prior}",
        short(head),
        n.sender,
    );
    let mut note = routed_note(coord, to, n, Kind::Review, *pr, body);
    // A receipt may use an owner-qualified repository. Review trees use the bare name.
    note.repo = Some(repo.rsplit('/').next().unwrap_or(repo).to_owned());
    note.review = stamp.as_deref().cloned();
    note
}

pub(crate) async fn add_bot_threads(
    gh: &impl Gh,
    settings: &Settings,
    note: &mut Note,
) -> Result<()> {
    let (Some(repo), Some(head)) = (
        note.repo.as_deref().map(str::to_owned),
        note.head.as_deref(),
    ) else {
        return Ok(());
    };
    let links = match crate::gate::advisory_bot_threads(gh, settings, &repo, note.issue, head).await
    {
        Ok(links) if links.is_empty() => return Ok(()),
        Ok(links) => links,
        Err(e) if stop_round(&e) => return Err(e),
        Err(_) => {
            let original = note.body.len();
            note.body.push_str("\nOpen bot threads could not be listed. Check the PR review threads and reply to the ones at this head.\n");
            if check_note(note).is_err() {
                note.body.truncate(original);
            }
            return Ok(());
        }
    };
    append_bot_thread_links(
        settings,
        &repo,
        note,
        &links,
        "\nOpen bot threads at this head. Reply to each thread. Send back findings that need fixes, defer to a linked issue, or dismiss with a reason. Resolve threads once addressed.\n",
    );
    Ok(())
}

pub(crate) fn append_blocking_bot_threads(settings: &Settings, note: &mut Note, links: &[String]) {
    let Some(repo) = note.repo.as_deref().map(str::to_owned) else {
        return;
    };
    append_bot_thread_links(
        settings,
        &repo,
        note,
        links,
        "\nOpen blocking bot P0/P1 threads on carried commits. Reply to each thread, fix or dismiss with a reason, and resolve threads once addressed.\n",
    );
}

fn append_bot_thread_links(
    settings: &Settings,
    repo: &str,
    note: &mut Note,
    links: &[String],
    heading: &str,
) {
    if links.is_empty() {
        return;
    }
    let original = note.body.len();
    note.body.push_str(heading);
    let fallback = format!(
        "See all open threads at {}.\n",
        crate::forge::pr_files_url(settings, repo, note.issue)
    );
    for link in links {
        let len = note.body.len();
        note.body.push_str(&format!("- {link}\n{fallback}"));
        if check_note(note).is_err() {
            note.body.truncate(len);
            note.body.push_str(&fallback);
            break;
        }
        note.body.truncate(note.body.len() - fallback.len());
    }
    if check_note(note).is_err() {
        note.body.truncate(original);
    }
}

fn attach_blocking_threads(action: Action, threads: Vec<String>) -> Action {
    if threads.is_empty() {
        return action;
    }
    match action {
        Action::Review {
            pr,
            to,
            stamp,
            url,
            retargets,
            first,
            mut blocking_threads,
        } => {
            for link in threads {
                if !blocking_threads.contains(&link) {
                    blocking_threads.push(link);
                }
            }
            Action::Review {
                pr,
                to,
                stamp,
                url,
                retargets,
                first,
                blocking_threads,
            }
        }
        Action::MergeReview {
            pr,
            to,
            prior,
            main,
            merge_base,
            branch,
            existing_review,
            mut blocking_threads,
        } => {
            for link in threads {
                if !blocking_threads.contains(&link) {
                    blocking_threads.push(link);
                }
            }
            Action::MergeReview {
                pr,
                to,
                prior,
                main,
                merge_base,
                branch,
                existing_review,
                blocking_threads,
            }
        }
        other => other,
    }
}

async fn merge_review_main(gh: &impl Gh, s: &Settings, repo: &str) -> Result<String> {
    crate::gate::main_head(gh, s, repo)
        .await
        .map_err(crate::redacted_gh_error(
            "reading main for merge-only Ready",
        ))
}

struct MergeChain {
    main: String,
    merge_base: String,
}

#[allow(clippy::too_many_arguments)]
async fn merge_chain(
    gh: &impl Gh,
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    pr: u64,
    prior: &str,
    head: &str,
    main: Option<&str>,
) -> Result<Option<MergeChain>> {
    let forge = crate::forge::for_repo(gh, s, repo)?;
    let mut current = head.to_owned();
    let mut steps = Vec::new();
    for _ in 0..MAX_MERGE_ONLY_COMMITS {
        let commit = match forge.commit_meta(repo, &current).await {
            Ok(Some(commit)) => commit,
            Ok(None) => return Err(invalid("invalid merge-only Ready commit response")),
            // A commit the forge describes incompletely proves no merge-only step.
            Err(Error::Response { .. }) => return Ok(None),
            Err(e) => {
                return Err(crate::redacted_gh_error("reading merge-only Ready commit")(
                    e,
                ));
            }
        };
        let [first, second] = commit.parents.as_slice() else {
            return Ok(None);
        };
        if commit.sha != current {
            return Ok(None);
        }
        let (first, second) = (first.clone(), second.clone());
        steps.push((current.clone(), second));
        if first == *prior {
            let main = match main {
                Some(main) => main.to_owned(),
                None => merge_review_main(gh, s, repo).await?,
            };
            for (index, (merge, base)) in steps.iter().enumerate() {
                if base == &main {
                    continue;
                }
                if index == 0 {
                    let Some(bus) = bus.filter(|_| s.train_allowed(repo)) else {
                        return Ok(None);
                    };
                    if !crate::train::requested_merge_base(
                        gh, s, bus, repo, pr, prior, merge, base, &main,
                    )
                    .await?
                    {
                        return Ok(None);
                    }
                    continue;
                }
                let ahead = forge.is_ancestor(repo, base, &main).await.map_err(
                    crate::redacted_gh_error("checking an intermediate merge-only base"),
                )?;
                if !ahead {
                    return Ok(None);
                }
            }
            return Ok(Some(MergeChain {
                main,
                merge_base: steps[0].1.clone(),
            }));
        }
        current = first;
    }
    Ok(None)
}

enum MergeReady {
    Review,
    Forward(ReadyReason),
    Superseded,
}

async fn merge_review_current(
    gh: &impl Gh,
    s: &Settings,
    bus: &Bus,
    n: &Note,
    action: &Action,
    infos: &[PrInfo],
) -> Result<MergeReady> {
    let Action::MergeReview {
        pr,
        to,
        branch,
        prior,
        main,
        merge_base,
        ..
    } = action
    else {
        unreachable!("merge review plan")
    };
    let repo = n.repo.as_deref().expect("merge review repo");
    let head = n.head.as_deref().expect("merge review head");
    let fallback = MergeReady::Forward(ReadyReason::MergeOnlyChanged);
    if let Some(until) = crate::guard::hold_now(bus).await? {
        return Err(Error::Held {
            until,
            before: "checking merge-only Ready".into(),
        });
    }
    let current = crate::gate::fetch_pr(gh, s, repo, *pr)
        .await
        .map_err(crate::redacted_gh_error("checking merge-only Ready head"))?;
    if current.head != head
        || current.state != "open"
        || current.merged
        || current.draft
        || current.base != "main"
    {
        return Ok(MergeReady::Superseded);
    }
    let Some(pool) = s
        .review_pools
        .get(repo)
        .filter(|p| p.automatic(repo, &s.spec_repos))
    else {
        return Ok(fallback);
    };
    let Some(info) = infos.iter().find(|info| {
        info.row.repo == repo
            && info.row.number == *pr
            && info.row.head == head
            && info.branch == *branch
            && info.base == "main"
            && !info.row.draft
    }) else {
        return Ok(fallback);
    };
    if info.risk_high {
        return Ok(MergeReady::Forward(ReadyReason::RiskHigh));
    }
    if current.branch != *branch || !pool.all_seats().any(|seat| seat == to) {
        return Ok(fallback);
    }
    let (trees, hosts) = tokio::try_join!(bus.trees(), bus.hosts())?;
    let issue = state::pr_task(&trees, repo, branch, *pr, &s.branch_prefix);
    if state::current_seats(&trees, repo, branch, issue, &[], &[])
        != std::slice::from_ref(&n.sender)
    {
        return Ok(fallback);
    }
    let author_families = state::author_families(&trees, repo, issue);
    let capabilities: Vec<_> = bus
        .caps_list()
        .await?
        .into_iter()
        .map(|entry| entry.cell)
        .collect();
    let requirement = if capabilities.is_empty() {
        None
    } else {
        match crate::forge::for_repo(gh, s, repo)?
            .tier_issue(&crate::forge::IssueRef::new(s.full(repo), issue))
            .await
        {
            Ok(issue) => issue
                .filter(|issue| !issue.is_pull_request)
                .and_then(|issue| class::Requirement::parse(&issue.labels)),
            Err(error @ (Error::RateLimited(_) | Error::Auth(_))) => {
                return Err(redacted_gh_error("reading the task complexity and risk")(
                    error,
                ));
            }
            Err(_) => return Ok(fallback),
        }
    };
    let capable = requirement.is_none_or(|requirement| {
        hosts
            .iter()
            .flat_map(|host| &host.seats)
            .find(|record| &record.seat == to)
            .is_some_and(|record| {
                requirement.permits(&capabilities, to, Role::Reviewer, record.family)
            })
    });
    if !independent(&hosts, &trees, repo, issue, to, &author_families) || !capable {
        return Ok(fallback);
    }
    if merge_review_main(gh, s, repo).await? != *main
        || !checks::merge_ready_mirrored(gh, s, repo, *pr, head).await?
    {
        return Ok(fallback);
    }
    let chain = merge_chain(gh, s, Some(bus), repo, *pr, prior, head, Some(main)).await?;
    if chain
        .as_ref()
        .is_none_or(|chain| chain.merge_base.as_str() != merge_base.as_str())
    {
        return Ok(fallback);
    }
    // Classify against the same main as the focused review. This also checks
    // linked task labels and manual tier raises at the exact current PR head.
    match crate::tier::for_routing_at(gh, s, info, issue, main).await {
        Ok(Some(assessment)) if assessment.risk_high => {
            Ok(MergeReady::Forward(ReadyReason::RiskHigh))
        }
        Ok(Some(assessment))
            if pool
                .seats_for(
                    requirement.map_or(assessment.tier, |class| class.review_tier(assessment.tier)),
                )
                .contains(to) =>
        {
            Ok(MergeReady::Review)
        }
        Err(error @ (Error::RateLimited(_) | Error::Auth(_))) => Err(crate::redacted_gh_error(
            "checking the merge-only review tier",
        )(error)),
        _ => Ok(fallback),
    }
}

#[derive(Clone, Copy)]
enum ParkedKind {
    Draft,
    MergeWait,
}

enum ExecOutcome {
    Done(Option<String>, Option<Box<StreamNote>>),
    MergeWait(String, u64),
    MergeCarried(String, u64, String),
}

impl ExecOutcome {
    fn done(line: Option<String>, sent: Option<StreamNote>) -> Self {
        Self::Done(line, sent.map(Box::new))
    }
}

async fn same_patch_carry_for_routing(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
    main: &str,
) -> Result<crate::gate::MergeCarry> {
    let rules = s.gate_rules(repo);
    if !rules.carry_same_patch || rules.verdicts.is_empty() {
        return Ok(crate::gate::MergeCarry::Ask {
            blocking_threads: Vec::new(),
        });
    }
    match crate::gate::same_patch_carry_status(forge, s, bus, repo, pr, head, main).await {
        Ok(status) => Ok(status),
        Err(Error::Invalid(why)) => {
            tracing::warn!(repo, pr, head, %why, "same-patch carry check invalid; asking review");
            Ok(crate::gate::MergeCarry::Ask {
                blocking_threads: Vec::new(),
            })
        }
        Err(error) => Err(error),
    }
}

pub(crate) enum CarriedOutcome {
    Done,
    Carried(String),
    KeepWaiting,
}

async fn check_live_carry_target<F: crate::forge::Forge>(
    forge: &F,
    repo: &str,
    pr: u64,
    head: &str,
    planned_head: &str,
    planned_main: &str,
) -> Result<Option<CarriedOutcome>> {
    let current = forge
        .fetch_pr(repo, pr)
        .await
        .map_err(crate::redacted_gh_error("rechecking carried Ready"))?;
    if current.state != "open" || current.merged {
        return Ok(Some(CarriedOutcome::Done));
    }
    if current.draft
        || current.base != "main"
        || current.head != head
        || planned_head.is_empty()
        || head != planned_head
    {
        return Ok(Some(CarriedOutcome::KeepWaiting));
    }
    let live_main = forge
        .main_head(repo)
        .await
        .map_err(crate::redacted_gh_error(
            "reading main for merge-only Ready",
        ))?;
    if planned_main.is_empty() || live_main != planned_main {
        return Ok(Some(CarriedOutcome::KeepWaiting));
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn confirm_and_record_merge_carried<F: crate::forge::Forge>(
    forge: &F,
    s: &Settings,
    bus: &Bus,
    lease: &LandLock,
    item: &StreamNote,
    repo: &str,
    pr: u64,
    planned_head: &str,
    planned_main: &str,
    record: bool,
) -> Result<CarriedOutcome> {
    let head = item.note.head.as_deref().unwrap_or("");
    if let Some(early) =
        check_live_carry_target(forge, repo, pr, head, planned_head, planned_main).await?
    {
        return Ok(early);
    }
    if !matches!(
        same_patch_carry_for_routing(forge, s, bus, repo, pr, head, planned_main).await?,
        crate::gate::MergeCarry::SamePatchPassed
    ) {
        return Ok(CarriedOutcome::KeepWaiting);
    }
    // `prepare_carry_facts` reads the PR again and checks only the head SHA;
    // verify live PR state and main after the proof before recording.
    if let Some(early) =
        check_live_carry_target(forge, repo, pr, head, planned_head, planned_main).await?
    {
        return Ok(early);
    }
    let line = if record {
        record_merge_review_carried(bus, lease, s, item, repo, pr, head).await?
    } else {
        String::new()
    };
    Ok(CarriedOutcome::Carried(line))
}

async fn record_merge_review_carried(
    bus: &Bus,
    lease: &LandLock,
    s: &Settings,
    item: &StreamNote,
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<String> {
    events::record(
        bus,
        lease,
        s,
        item,
        repo,
        pr,
        "ready-merge-only-carried",
        "carried",
        None,
        "same-patch carry passed landing-tree builds",
    )
    .await?;
    Ok(format!(
        "{repo}#{pr} at {head} → merge-only review not asked (same-patch carry)"
    ))
}

#[allow(clippy::too_many_arguments)]
async fn execute_merge_review<D, Fut>(
    gh: &impl Gh,
    settings: &Settings,
    bus: &Bus,
    lease: &LandLock,
    item: &StreamNote,
    pending: &Pending,
    details: &str,
    infos: &[PrInfo],
    deliver_note: D,
) -> Result<ExecOutcome>
where
    D: FnOnce(Note, Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<(Option<String>, Option<StreamNote>)>>,
{
    let Action::MergeReview {
        pr,
        to,
        prior,
        main,
        merge_base,
        existing_review,
        blocking_threads,
        ..
    } = &pending.action
    else {
        unreachable!("merge review plan")
    };
    let note = &item.note;
    let repo = note.repo.as_deref().expect("merge review repo");
    let head = note.head.as_deref().expect("merge review head");
    // The train can also request the author's merge review. Share its lease
    // through delivery so the train can read back our request on its next pass.
    let landing = if settings.train_allowed(repo) {
        Some(
            LandLock::acquire(
                bus,
                repo,
                &crate::lock::holder(settings, "merge-only review"),
                std::time::Duration::ZERO,
            )
            .await?,
        )
    } else {
        None
    };
    let result = async {
        let already_requested = if landing.is_some() {
            let train = crate::train::read(bus, repo).await?.train;
            train.cars.iter().any(|car| car.pr == *pr && car.review_asked.as_deref() == Some(head))
                || train.pending.as_ref().is_some_and(|pending| {
                    pending.op == crate::train::Operation::Review
                        && pending.pr == *pr && pending.to == head
                })
        } else {
            false
        };
        match Box::pin(merge_review_current(
            gh,
            settings,
            bus,
            note,
            &pending.action,
            infos,
        ))
        .await?
        {
            MergeReady::Review => {}
            MergeReady::Forward(reason) => {
                let handoff = ReadyHandoff::without_history(*pr, reason);
                let forwarded = forward_ready(&settings.controller, item, Some(&handoff));
                record_handoff(bus, lease, settings, item, &handoff, &forwarded).await?;
                let line = ready_forward_line(&forwarded, Some(&handoff));
                let (line, sent) = deliver_note(forwarded, line).await?;
                return Ok(ExecOutcome::done(line, sent));
            }
            MergeReady::Superseded => {
                events::record(bus, lease, settings, item, repo, *pr, "ready-merge-only-stale",
                    "superseded", None, "pull request no longer open at the requested head on main").await?;
                return Ok(ExecOutcome::done(Some(format!("{repo}#{pr} at {head} → merge-only Ready superseded")), None));
            }
        }
        if let Some(lock) = &landing {
            lock.confirm("routing a train merge-only review").await?;
        }
        if already_requested || *existing_review {
            return Ok(ExecOutcome::done(None, None));
        }
        let mut extra_threads = blocking_threads.clone();
        let forge = forge::for_repo(gh, settings, repo)?;
        match same_patch_carry_for_routing(&forge, settings, bus, repo, *pr, head, main).await? {
            crate::gate::MergeCarry::SamePatchPending => {
                return Ok(ExecOutcome::MergeWait(repo.to_owned(), *pr));
            }
            crate::gate::MergeCarry::SamePatchPassed => {
                let line =
                    record_merge_review_carried(bus, lease, settings, item, repo, *pr, head)
                        .await?;
                return Ok(ExecOutcome::MergeCarried(repo.to_owned(), *pr, line));
            }
            crate::gate::MergeCarry::Ask {
                blocking_threads: threads,
            } => {
                for link in threads {
                    if !extra_threads.contains(&link) {
                        extra_threads.push(link);
                    }
                }
            }
            crate::gate::MergeCarry::Ordinary => {}
        }
        events::record(
            bus, lease, settings, item, repo, *pr, "ready-merge-only-review",
            "review", Some(to.as_str()), "one merge of the requested base after the prior clean review",
        ).await?;
        let mut body = format!(
            "[coord] Review: {repo}#{pr} at {head}\n\nReview only the merge of {merge_base} and its resolution since {prior}.\nCurrent main {main}.\n"
        );
        body.push_str(details);
        let mut review = routed_note(&settings.coord_seat, to, note, Kind::Review, *pr, body);
        add_bot_threads(gh, settings, &mut review).await?;
        append_blocking_bot_threads(settings, &mut review, &extra_threads);
        let (line, sent) = deliver_note(review, pending.line.clone()).await?;
        Ok(ExecOutcome::done(line, sent))
    }.await;
    if let Some(landing) = landing {
        landing.release().await;
    }
    result
}

async fn execute<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    lease: &LandLock,
    infos: &[PrInfo],
    item: &StreamNote,
    pending: &Pending,
) -> Result<ExecOutcome> {
    let n = &item.note;
    let repo = n.repo.as_deref().unwrap_or("");
    let repo = if n.kind == Kind::Receipt {
        state::receipt_repo(&s.owner, repo).unwrap_or_default()
    } else {
        repo
    };
    let head = n.head.as_deref().unwrap_or("");
    let mut line = pending.line.clone();
    let note = match &pending.action {
        Action::Forward { to, ready } => forward_ready(to, item, ready.as_ref()),
        Action::RejectReceipt { to, diagnostic } => {
            let note = Note::new(
                s.coord_seat.clone(),
                to.clone(),
                Kind::Note,
                format!(
                    "[coord] Review receipt from {} rejected at note sequence {}. {diagnostic}",
                    n.sender, item.seq
                ),
            );
            if to != &s.controller {
                let id = format!("coord-receipt-alert-{}", item.seq);
                if bus
                    .retained_note(Some(&s.controller), item.seq + 1, &id)
                    .await?
                    .is_none()
                {
                    let mut alert = note.clone();
                    alert.recipient = s.controller.clone();
                    lease
                        .confirm("alerting the controller about a rejected receipt")
                        .await?;
                    bus.send_with_id(&alert, &id).await?;
                }
            }
            note
        }
        action @ Action::Review {
            url,
            blocking_threads,
            ..
        } => {
            let mut note = review_note(&s.coord_seat, action, n, url);
            add_bot_threads(gh, s, &mut note).await?;
            append_blocking_bot_threads(s, &mut note, blocking_threads);
            note
        }
        Action::MergeReview { .. } => {
            return Box::pin(execute_merge_review(
                gh,
                s,
                bus,
                lease,
                item,
                pending,
                "",
                infos,
                |note, line| async move {
                    deliver(bus, &s.coord_seat, lease, item, line, note).await
                },
            ))
            .await;
        }
        Action::MergeReviewWait { .. } | Action::RetryDelta => {
            return Ok(ExecOutcome::done(None, None));
        }
        Action::MergeReviewCarried {
            pr,
            head: planned_head,
            main: planned_main,
        } => {
            let forge = forge::for_repo(gh, s, repo)?;
            match confirm_and_record_merge_carried(
                &forge,
                s,
                bus,
                lease,
                item,
                repo,
                *pr,
                planned_head,
                planned_main,
                true,
            )
            .await?
            {
                CarriedOutcome::Done => return Ok(ExecOutcome::done(None, None)),
                CarriedOutcome::Carried(line) => {
                    return Ok(ExecOutcome::MergeCarried(repo.to_owned(), *pr, line));
                }
                CarriedOutcome::KeepWaiting => {
                    return Ok(ExecOutcome::MergeWait(repo.to_owned(), *pr));
                }
            }
        }
        Action::Sendback {
            pr,
            branch,
            fallback,
            ..
        } => {
            // Older outboxes know only the task issue. Without the branch we could
            // miss a newer handoff registered under a different issue number.
            let branch = if branch.is_empty() {
                infos
                    .iter()
                    .find(|info| info.row.repo == repo && info.row.number == *pr)
                    .map_or("", |info| info.branch.as_str())
            } else {
                branch
            };
            // A replayed outbox after the pool was removed: the controller handles the
            // receipt, with no GitHub read that could fail and hold the cursor.
            if hgl_ai_proto::check_branch(branch).is_err()
                || crate::precheck::sensitive(branch)
                || !automatic(s, repo)
            {
                let note = forward(fallback, item);
                record_note(bus, lease, s, item, *pr, &note, "receipt-forward").await?;
                let (line, sent) = deliver(bus, &s.coord_seat, lease, item, None, note).await?;
                return Ok(ExecOutcome::done(line, sent));
            }
            let trees = bus.trees().await?;
            let issue = state::pr_task(&trees, repo, branch, *pr, &s.branch_prefix);
            let Some(owner) = state::current_implementor(&trees, repo, issue) else {
                let note = forward(fallback, item);
                record_note(bus, lease, s, item, *pr, &note, "receipt-forward").await?;
                let (line, sent) = deliver(bus, &s.coord_seat, lease, item, None, note).await?;
                return Ok(ExecOutcome::done(line, sent));
            };
            let Some(receipt) = state::routed_receipt(&s.owner, n) else {
                let note = forward(fallback, item);
                record_note(bus, lease, s, item, *pr, &note, "receipt-forward").await?;
                let (line, sent) = deliver(bus, &s.coord_seat, lease, item, None, note).await?;
                return Ok(ExecOutcome::done(line, sent));
            };
            let findings = format!(
                "Review findings from {} ({} {}).\n\n{}\n\nLimitations: {}",
                receipt.reviewer,
                receipt.family,
                receipt.model,
                receipt.evidence,
                receipt.limitations
            );
            let body = verdict::with_first_line(
                &findings,
                n.recipient.as_str(),
                Kind::Sendback,
                repo,
                *pr,
                head,
            );
            let mut sendback = routed_note(
                &s.coord_seat,
                &owner.seat,
                n,
                Kind::Sendback,
                owner.task.issue,
                body,
            );
            sendback.repo = Some(repo.to_owned());
            sendback.branch = Some(branch.to_string());
            let posting = if check_note(&sendback).is_ok() {
                comment(gh, s, bus, lease, item, *pr, branch, &sendback).await?
            } else {
                Posting::Refused
            };
            match posting {
                // The push answers the findings: the receipt is superseded, as below.
                // A merge that carries answers nothing: the controller gets them.
                Posting::Moved(current) => {
                    // Its own future: `execute` is already one of the largest in routing.
                    let moved = Moved {
                        pr: *pr,
                        branch,
                        head: &current.head,
                        requested: true,
                        draft: false,
                        snapshot: &current,
                    };
                    match Box::pin(findings_after_push(gh, s, bus, lease, item, &moved)).await? {
                        Pushed::Dropped(digest) => {
                            return Ok(ExecOutcome::done(Some(digest), None));
                        }
                        Pushed::Forward(digest) => {
                            line = digest;
                            forward(fallback, item)
                        }
                    }
                }
                Posting::Posted => {
                    let trees = bus.trees().await?;
                    let issue = state::pr_task(&trees, repo, branch, *pr, &s.branch_prefix);
                    if let Some(owner) = state::current_implementor(&trees, repo, issue) {
                        sendback.recipient.clone_from(&owner.seat);
                        sendback.issue = owner.task.issue;
                        line = Some(sendback_line(&sendback, *pr));
                        sendback
                    } else {
                        line = None;
                        forward(fallback, item)
                    }
                }
                Posting::Refused => {
                    line = None;
                    forward(fallback, item)
                }
            }
        }
        Action::Superseded {
            pr,
            branch,
            request,
        } => {
            // Its own future: `execute` is already one of the largest in routing.
            let (line, sent) = Box::pin(execute_superseded(
                gh,
                s,
                bus,
                lease,
                item,
                pending,
                (*pr, branch.as_deref(), *request),
            ))
            .await?;
            return Ok(ExecOutcome::done(line, sent));
        }
        Action::Candidate { pr } => {
            events::record(
                bus,
                lease,
                s,
                item,
                repo,
                *pr,
                "receipt-clean",
                "candidate",
                None,
                "clean receipt",
            )
            .await?;
            return Ok(ExecOutcome::done(line, None));
        }
        Action::Draft { pr, .. } => {
            // Its own message ID: the later review takes this input's routed ID.
            let id = format!("coord-draft-{}", item.seq);
            if bus
                .retained_note(Some(&n.sender), item.seq + 1, &id)
                .await?
                .is_none()
            {
                let body = format!(
                    "[coord] Parked: {repo}#{pr} at {} is a draft. Your Ready routes for review once the PR is marked ready.",
                    short(head)
                );
                let notice = routed_note(&s.coord_seat, &n.sender, n, Kind::Note, n.issue, body);
                lease.confirm("reporting a draft Ready").await?;
                bus.send_with_id(&notice, &id).await?;
            }
            events::record(
                bus,
                lease,
                s,
                item,
                repo,
                *pr,
                "ready-draft",
                "park",
                Some(n.sender.as_str()),
                "pull request is a draft",
            )
            .await?;
            return Ok(ExecOutcome::done(line, None));
        }
        Action::AlreadyRouted => return Ok(ExecOutcome::done(line, None)),
    };
    if note.kind == Kind::Ready {
        line = pending.delivered_line(&note);
    }
    let (pr, rule) = match &pending.action {
        Action::Review { pr, .. } => (*pr, "ready-review"),
        Action::Forward { ready: Some(r), .. } => (r.pr, "ready-escalation"),
        Action::RejectReceipt { .. } => (n.issue, "receipt-rejected"),
        Action::Sendback { pr, .. } if note.kind == Kind::Sendback => (*pr, "receipt-findings"),
        Action::Sendback { pr, .. } => (*pr, "receipt-forward"),
        _ => (n.issue, "forward"),
    };
    if let Action::Forward {
        ready: Some(handoff),
        ..
    } = &pending.action
    {
        record_handoff(bus, lease, s, item, handoff, &note).await?;
    } else {
        record_note(bus, lease, s, item, pr, &note, rule).await?;
    }
    let (line, sent) = deliver(bus, &s.coord_seat, lease, item, line, note).await?;
    Ok(ExecOutcome::done(line, sent))
}

async fn record_handoff(
    bus: &Bus,
    lease: &LandLock,
    s: &Settings,
    item: &StreamNote,
    handoff: &ReadyHandoff,
    note: &Note,
) -> Result<()> {
    let rule = match handoff.reason {
        ReadyReason::RiskHigh => "ready-risk-high",
        ReadyReason::ReviewedTwice => "ready-reviewed-twice",
        ReadyReason::AtCapacity => "ready-at-capacity",
        ReadyReason::PriorReviewerFull => "ready-prior-reviewer-full",
        ReadyReason::PriorReviewerAsleep => "ready-prior-reviewer-asleep",
        ReadyReason::NoReviewer => "ready-no-reviewer",
        ReadyReason::NoAutomaticRoute => "ready-no-automatic-route",
        ReadyReason::PrecheckSnapshotChanged => "ready-precheck-snapshot-changed",
        ReadyReason::MergeOnlyChanged => "ready-merge-only-forward",
    };
    let repo = item.note.repo.as_deref().unwrap_or("");
    events::record(
        bus,
        lease,
        s,
        item,
        repo,
        handoff.pr,
        rule,
        "escalate",
        Some(note.recipient.as_str()),
        &handoff.detail(),
    )
    .await
}

async fn record_note(
    bus: &Bus,
    lease: &LandLock,
    s: &Settings,
    item: &StreamNote,
    pr: u64,
    note: &Note,
    rule: &str,
) -> Result<()> {
    let raw = item.note.repo.as_deref().unwrap_or("");
    let repo = if item.note.kind == Kind::Receipt {
        state::receipt_repo(&s.owner, raw).unwrap_or_default()
    } else {
        raw
    };
    let action = match rule {
        "receipt-rejected" => "rejected_receipt",
        "ready-escalation" => "escalate",
        "ready-review" => "review",
        "receipt-findings" | "precheck-sendback" => "sendback",
        _ => "forward",
    };
    let reason = match rule {
        "ready-review" => "eligible reviewer selected by preference and load",
        "receipt-findings" => "first review findings",
        "receipt-rejected" => "receipt format or identity did not match",
        "precheck-sendback" => "active pre-check findings",
        "receipt-forward" => "sendback could not be routed automatically",
        "superseded-forward" => "supersession could not be confirmed",
        "receipt-carried-forward" => "receipt carried across a merge",
        _ => "controller handles this note",
    };
    events::record(
        bus,
        lease,
        s,
        item,
        repo,
        pr,
        rule,
        action,
        Some(note.recipient.as_str()),
        reason,
    )
    .await
}

fn ready_identity(note: &Note) -> Option<(Option<&str>, &str)> {
    if note.kind != Kind::Ready {
        return None;
    }
    let head = note.head.as_deref()?;
    hgl_ai_proto::check_head(head).ok()?;
    let repo = note
        .repo
        .as_deref()
        .filter(|repo| hgl_ai_proto::build::check_repo(repo).is_ok());
    Some((repo, head))
}

fn ready_label(note: &Note, pr: u64) -> Option<String> {
    let (repo, head) = ready_identity(note)?;
    Some(match (repo, pr) {
        (Some(repo), 0) => format!("{repo} at {head}"),
        (Some(repo), _) => format!("{repo}#{pr} at {head}"),
        (None, _) => format!("Ready at {head}"),
    })
}

fn ready_forward_line(note: &Note, handoff: Option<&ReadyHandoff>) -> Option<String> {
    let fallback = ReadyHandoff::without_history(note.issue, ReadyReason::NoAutomaticRoute);
    let handoff = handoff.unwrap_or(&fallback);
    let label = ready_label(note, handoff.pr)?;
    Some(format!(
        "{label} → forwarded to {} ({})",
        note.recipient,
        handoff.detail()
    ))
}

fn escalation_label(note: &Note, pr: u64) -> Option<String> {
    let label = ready_label(note, pr)?;
    Some(format!(
        "[coord] Escalated to controller: {label}. Controller review required ("
    ))
}

fn forward_ready(to: &Seat, item: &StreamNote, handoff: Option<&ReadyHandoff>) -> Note {
    let mut note = forward(to, item);
    let fallback = ReadyHandoff::without_history(note.issue, ReadyReason::NoAutomaticRoute);
    let handoff = handoff.unwrap_or(&fallback);
    if let Some(label) = escalation_label(&note, handoff.pr) {
        let header = format!("{label}{}).", handoff.detail());
        note.body = format!("{header}\n\n{}", note.body);
        if check_note(&note).is_err() {
            note.body = format!(
                "{header}\n\nOriginal Ready body at HGL_NOTES sequence {}.\n",
                item.seq
            );
        }
    }
    note
}

async fn deliver(
    bus: &Bus,
    coord: &Seat,
    lease: &LandLock,
    item: &StreamNote,
    line: Option<String>,
    note: Note,
) -> Result<(Option<String>, Option<StreamNote>)> {
    lease.confirm("routing").await?;
    let seq = item.seq;
    let sent = bus
        .send_routed_by(coord, item, &note, &routed_id(seq))
        .await?;
    if !sent.duplicate
        && let Some((repo, head)) = ready_identity(&note)
    {
        tracing::info!(seq, output = sent.seq, repo = repo.unwrap_or_default(), issue = note.issue, %head, to = %note.recipient, "forwarded Ready");
    }
    Ok((line, Some(StreamNote::new(sent.seq, note))))
}

fn sendback_line(note: &Note, pr: u64) -> String {
    format!(
        "{}#{pr} at {} → sendback to {}",
        note.repo.as_deref().unwrap_or(""),
        note.head.as_deref().unwrap_or(""),
        note.recipient
    )
}

fn superseded_line(n: &Note, pr: u64, current: &str) -> String {
    format!(
        "{}#{pr} at {} → dropped {} from {}: superseded by {}",
        n.repo.as_deref().unwrap_or(""),
        n.head.as_deref().unwrap_or(""),
        n.kind,
        n.sender,
        short(current)
    )
}

/// A note at a head the pull request has left. The batch may predate the note, the pull
/// request may have closed for a replacement on its branch, or the pool may have gone since
/// the plan (a replayed outbox): drop the note only if GitHub has the same open pull request
/// at another head and the repository still routes automatically. A receipt whose review
/// carries to that head is not superseded (hgl-ai#606).
async fn execute_superseded<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    lease: &LandLock,
    item: &StreamNote,
    pending: &Pending,
    (pr, branch, request): (u64, Option<&str>, Option<u64>),
) -> Result<(Option<String>, Option<StreamNote>)> {
    let n = &item.note;
    let raw = n.repo.as_deref().unwrap_or("");
    let repo = if n.kind == Kind::Receipt {
        state::receipt_repo(&s.owner, raw).unwrap_or_default()
    } else {
        raw
    };
    let head = n.head.as_deref().unwrap_or("");
    if automatic(s, repo) {
        let current = crate::gate::fetch_pr(gh, s, repo, pr).await?;
        if moved_on(&current, head, branch) {
            let to = &current.head;
            let moved = Moved {
                pr,
                branch: &current.branch,
                head: to,
                requested: request.is_some_and(|first| first < item.seq),
                draft: current.draft,
                snapshot: &current,
            };
            match carried_receipt(gh, s, bus, item, &moved).await? {
                Carried::No => {
                    let rule = ("superseded", "superseded", "head changed");
                    let (rule, action, why) = rule;
                    events::record(bus, lease, s, item, repo, pr, rule, action, None, why).await?;
                    return Ok((Some(superseded_line(n, pr, to)), None));
                }
                Carried::Candidate => {
                    let why = "clean receipt carried across a merge";
                    let (rule, action) = ("receipt-carried", "candidate");
                    events::record(bus, lease, s, item, repo, pr, rule, action, None, why).await?;
                    return Ok((Some(carried_candidate_line(n, pr, to)), None));
                }
                Carried::Controller => {
                    let note = forward(&s.controller, item);
                    record_note(bus, lease, s, item, pr, &note, "receipt-carried-forward").await?;
                    let line = carried_forward_line(n, pr, to);
                    return deliver(bus, &s.coord_seat, lease, item, Some(line), note).await;
                }
                Carried::Unconfirmed => {}
            }
        }
    }
    let note = forward_ready(&s.controller, item, None);
    record_note(bus, lease, s, item, pr, &note, "superseded-forward").await?;
    deliver(
        bus,
        &s.coord_seat,
        lease,
        item,
        pending.delivered_line(&note),
        note,
    )
    .await
}

/// What became of findings whose sendback comment found a push.
enum Pushed {
    /// The push answered them: dropped, with this digest line.
    Dropped(String),
    /// The merge carries them: they go to the controller, with this digest line if any.
    Forward(Option<String>),
}

async fn findings_after_push<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    lease: &LandLock,
    item: &StreamNote,
    moved: &Moved<'_>,
) -> Result<Pushed> {
    let n = &item.note;
    let repo = state::receipt_repo(&s.owner, n.repo.as_deref().unwrap_or("")).unwrap_or_default();
    Ok(match carried_receipt(gh, s, bus, item, moved).await? {
        Carried::No => {
            let (rule, action, why) = ("receipt-superseded", "superseded", "head changed");
            events::record(bus, lease, s, item, repo, moved.pr, rule, action, None, why).await?;
            Pushed::Dropped(superseded_line(n, moved.pr, moved.head))
        }
        Carried::Unconfirmed => Pushed::Forward(None),
        Carried::Candidate | Carried::Controller => {
            Pushed::Forward(Some(carried_forward_line(n, moved.pr, moved.head)))
        }
    })
}

fn carried_candidate_line(n: &Note, pr: u64, current: &str) -> String {
    format!(
        "{}#{pr} at {} → landing candidate (clean receipt by {} carries to {}; \
         the gate counts it once the merged commits are on main)",
        n.repo.as_deref().unwrap_or(""),
        n.head.as_deref().unwrap_or(""),
        n.sender,
        short(current)
    )
}

fn carried_forward_line(n: &Note, pr: u64, current: &str) -> String {
    format!(
        "{}#{pr} at {} → forwarded receipt from {}: it carries to {}",
        n.repo.as_deref().unwrap_or(""),
        n.head.as_deref().unwrap_or(""),
        n.sender,
        short(current)
    )
}

/// What a receipt at a head the pull request has left says about its head now.
enum Carried {
    /// The pull request's own work changed: the receipt is superseded.
    No,
    /// A clean independent review that carries.
    Candidate,
    /// It carries, and needs the controller: findings, or an unconfirmed reviewer.
    Controller,
    /// The proof could not run: nothing is dropped.
    Unconfirmed,
}

/// The pull request at the head it has moved to.
#[derive(Clone, Copy)]
struct Moved<'a> {
    pr: u64,
    branch: &'a str,
    head: &'a str,
    /// The receipt answers a review request at its own head.
    requested: bool,
    /// GitHub says the pull request is a draft: parked, not a landing candidate.
    draft: bool,
    /// The pull request as read for this classification: everything bound to a head below,
    /// the owner's approval included, is read at `head` from this, never from a later read.
    snapshot: &'a crate::gate::Pr,
}

/// ROLE-11 carry from the receipt's head to `head`. A train car also counts the car ahead
/// as merged: its receipt carries once that car lands, so it must not be dropped before.
async fn carried_receipt<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    item: &StreamNote,
    moved: &Moved<'_>,
) -> Result<Carried> {
    let Moved {
        pr,
        branch,
        head,
        requested,
        draft,
        snapshot,
    } = *moved;
    let Some(receipt) = state::routed_receipt(&s.owner, &item.note) else {
        return Ok(Carried::No);
    };
    let repo = receipt.repo.as_str();
    if repo != crate::gate::RECEIPT_CARRY_REPO || !s.gate_rules(repo).receipt {
        return Ok(Carried::No);
    }
    let mut ahead = None;
    if s.train_allowed(repo) {
        let cars = crate::train::read(bus, repo).await?.train.cars;
        let index = cars.iter().position(|car| car.pr == pr);
        if let Some(index) = index.and_then(|index| index.checked_sub(1)) {
            ahead = Some(cars[index].head.clone());
        }
    }
    // Read after the train: a car ahead that left the train by landing is on this `main`.
    let main = crate::gate::main_head(gh, s, repo)
        .await
        .map_err(crate::redacted_gh_error(
            "reading main for a carried receipt",
        ))?;
    let bases: Vec<&str> = std::iter::once(main.as_str())
        .chain(ahead.as_deref())
        .collect();
    // The families the train counts as authors, the signing architect's among them under an
    // owner bar; without an author set the gate cannot check a receipt either.
    let base = ahead.as_deref().unwrap_or(&main);
    let carry = match crate::gate::carry_authors(
        gh,
        s,
        bus,
        repo,
        pr,
        branch,
        Some(snapshot.clone()),
        base,
    )
    .await
    {
        Ok(carry) => carry,
        Err(Error::Invalid(_)) => return Ok(Carried::Unconfirmed),
        Err(error) => return Err(error),
    };
    let authors = carry.families;
    let carries = crate::gate::review_carries_to(
        gh,
        s,
        bus,
        repo,
        pr,
        authors.clone(),
        &receipt.head,
        head,
        &bases,
    )
    .await;
    match carries {
        Ok(false) => return Ok(Carried::No),
        Err(_) => return Ok(Carried::Unconfirmed),
        Ok(true) => {}
    }
    let sender = &item.note.sender;
    let trees = bus.trees().await?;
    // A stack delta review counts once its base is on `main`; before, it is the controller's.
    let base_landed = match &receipt.review_base {
        Some(base) if receipt.verdict == Verdict::Clean => {
            crate::gate::review_base_on_main(gh, s, repo, &main, base).await?
        }
        _ => true,
    };
    // Like a receipt at the exact head, one nobody asked for, or for a parked pull
    // request, is the controller's; so is one the train would not count (no sign-off).
    let independent = receipt.verdict == Verdict::Clean
        && requested
        && !draft
        && carry.signed
        && base_landed
        && state::reviewer_family_matches(&bus.hosts().await?, &receipt) == Some(true)
        && !authors.is_empty()
        && !authors.contains(&receipt.family)
        && !trees.iter().any(|t| {
            !t.review
                && t.task.repo == repo
                && t.branch.as_deref() == Some(branch)
                && &t.seat == sender
        });
    Ok(if independent {
        Carried::Candidate
    } else {
        Carried::Controller
    })
}

/// Whether the repository's pool still routes notes automatically, as `plan` requires.
fn automatic(s: &Settings, repo: &str) -> bool {
    s.review_pools
        .get(repo)
        .is_some_and(|p| p.automatic(repo, &s.spec_repos))
}

/// The same open pull request into `main`, on `branch` when one is given, at a head
/// other than `head`.
fn moved_on(current: &crate::gate::Pr, head: &str, branch: Option<&str>) -> bool {
    current.head != head
        && current.state == "open"
        && !current.merged
        && current.base == "main"
        && branch.is_none_or(|b| current.branch == b)
}

/// What became of a coordinator sendback comment.
enum Posting {
    Posted,
    /// GitHub has the same open pull request at this other head and no comment was
    /// posted.
    Moved(Box<crate::gate::Pr>),
    Refused,
}

fn forward(to: &Seat, item: &StreamNote) -> Note {
    let note = Note {
        recipient: to.clone(),
        ..item.note.clone()
    };
    if let Err(e) = check_note(&note) {
        return Note::new(
            item.note.recipient.clone(),
            to.clone(),
            Kind::Note,
            format!(
                "[coord] Cannot forward note at HGL_NOTES sequence {}: {e}",
                item.seq
            ),
        );
    }
    note
}

fn routed_note(
    coord: &Seat,
    to: &Seat,
    source: &Note,
    kind: Kind,
    issue: u64,
    body: String,
) -> Note {
    let mut note = Note::new(coord.clone(), to.clone(), kind, body);
    note.created_at.clone_from(&source.created_at);
    note.repo.clone_from(&source.repo);
    note.head.clone_from(&source.head);
    note.issue = issue;
    note
}

#[allow(clippy::too_many_arguments)]
async fn comment<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    lease: &LandLock,
    item: &StreamNote,
    pr: u64,
    branch: &str,
    note: &Note,
) -> Result<Posting> {
    let repo = state::receipt_repo(&s.owner, item.note.repo.as_deref().unwrap_or(""))?;
    let head = item.note.head.as_deref().expect("sendback has a head");
    let marker = format!("<!-- hgl-ai coordinator sendback {head} {} -->", item.seq);
    let posted = format!("{}\n{marker}\n", note.body);
    if posted.len() > 65_536 {
        return Ok(Posting::Refused);
    }
    let comments = crate::forge::for_repo(gh, s, repo)?
        .issue_comments(repo, pr)
        .await?;
    let authored = bot::by_note_authors(&comments, &s.note_authors);
    let already_posted = authored
        .iter()
        .any(|c| c.body.trim_end().ends_with(&marker));
    if !already_posted
        && authored.iter().any(|c| {
            bot::note_state(std::slice::from_ref(c)) == Some(NoteState::Sendback)
                && !checks::is_precheck_comment(c)
        })
    {
        return Ok(Posting::Refused);
    }
    let current = crate::gate::fetch_pr(gh, s, repo, pr).await?;
    // A comment already posted at this head stays with the controller.
    if !already_posted && moved_on(&current, head, Some(branch)) {
        return Ok(Posting::Moved(Box::new(current)));
    }
    if current.head != head
        || current.branch != branch
        || !current.head_is_on(&s.full(repo))
        || current.state != "open"
        || current.merged
        || current.draft
        || current.base != "main"
    {
        return Ok(Posting::Refused);
    }
    record_note(bus, lease, s, item, pr, note, "receipt-findings").await?;
    if already_posted {
        return Ok(Posting::Posted);
    }
    lease.confirm("routing").await?;
    match forge::for_repo(gh, s, repo)?
        .post_comment_unless_declined(repo, pr, &posted)
        .await?
    {
        CommentOutcome::Posted(_) => Ok(Posting::Posted),
        CommentOutcome::Declined => {
            tracing::warn!("{repo}#{pr}: coordinator cannot comment; forwarding the findings");
            Ok(Posting::Refused)
        }
    }
}

#[cfg(test)]
mod tests {
    mod tiers;
    use super::*;
    use crate::testutil::forgejo::Fixture;
    use hgl_ai_config::ReviewPool;
    use hgl_ai_proto::ReviewReceipt;

    /// #920: a routing write (the coordinator's findings comment) of a repository on a second
    /// GitHub profile or on Forgejo is no longer refused for being off the default GitHub:
    /// its read of what was posted goes to that repository's provider (unscripted, so it
    /// stops there), and nothing goes to the default GitHub.
    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn a_routing_write_reaches_each_repositorys_provider() {
        use crate::forge::http::scripted::Scripted;
        use crate::testutil::{FORGEJO_API, PROFILE_API, PROFILE_TOKEN};
        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let lease = LandLock::acquire(&bus, "alpha", "routing test", std::time::Duration::ZERO)
            .await
            .unwrap();
        let coord = Seat::new("coord").unwrap();
        let mut source = Note::new(Seat::new("r1").unwrap(), coord.clone(), Kind::Receipt, "x");
        source.repo = Some("alpha".into());
        source.head = Some("a".repeat(40));
        let item = StreamNote::new(5, source);
        let note = Note::new(coord, Seat::new("w1").unwrap(), Kind::Sendback, "findings");
        let reached = |r: Result<Posting>| {
            assert!(
                r.is_err(),
                "unscripted, so the write stops at its first read"
            );
            assert!(!matches!(r, Err(Error::Unsupported(_))), "{:?}", r.err());
        };

        let dir = tempfile::tempdir().unwrap();
        let mut s = crate::testutil::settings();
        crate::testutil::on_second_github_profile(&mut s, "alpha", dir.path());
        let gh = crate::exec::fake::FakeGh::default();
        reached(comment(&gh, &s, &bus, &lease, &item, 7, "codex/q1-x", &note).await);
        let calls = gh.recorded_tokens();
        assert!(!calls.is_empty());
        for (call, token) in &calls {
            assert!(call.contains(PROFILE_API), "{call}");
            assert_eq!(token.as_deref(), Some(PROFILE_TOKEN), "{call}");
        }

        let mut s = crate::testutil::settings();
        crate::testutil::on_forgejo(&mut s, "alpha", dir.path());
        let gh = crate::exec::fake::FakeGh::default();
        let forgejo = std::sync::Arc::new(Scripted::new(FORGEJO_API));
        let r = crate::forge::test_transport::CURRENT
            .scope(
                forgejo.clone(),
                comment(&gh, &s, &bus, &lease, &item, 7, "codex/q1-x", &note),
            )
            .await;
        reached(r);
        let owner = s.owner_for("alpha").to_owned();
        let asked = forgejo.calls();
        assert!(!asked.is_empty());
        assert!(
            asked
                .iter()
                .all(|u| u.starts_with(&format!("repos/{owner}/alpha/issues/7/comments"))),
            "{asked:?}"
        );
        assert!(gh.calls().is_empty(), "{:?}", gh.calls());
        lease.release().await;
    }

    #[test]
    fn assigned_review_rejects_an_issue_number_even_when_the_envelope_agrees() {
        let g = Github::default();
        let task = TaskKey {
            repo: "alpha".into(),
            issue: 650,
        };
        let mut receipt = state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
        let mut note = Note::new(
            receipt.reviewer.clone(),
            Seat::new(&g.controller).unwrap(),
            Kind::Receipt,
            "",
        );
        note.repo = Some(task.repo.clone());
        note.head = Some(receipt.head.clone());
        receipt.pr = 647;
        note.body = serde_json::to_string(&receipt).unwrap();
        for issue in [647, 0] {
            note.issue = issue;
            let error = redirect(&g, &mut note, std::slice::from_ref(&task)).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("receipt names #647, but the current review task is for PR #650")
            );
        }
        note.issue = 650;
        let error = redirect(&g, &mut note, std::slice::from_ref(&task)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("receipt JSON pr #647 does not match --issue #650")
        );
        receipt.pr = 650;
        note.body = serde_json::to_string(&receipt).unwrap();
        note.issue = 0;
        redirect(&g, &mut note, std::slice::from_ref(&task)).unwrap();
        assert_eq!(note.issue, 650);
    }

    /// hgl-ai#1769: a review set turn's receipt may name any member of the set, and no
    /// pull request outside it.
    #[test]
    fn a_set_turn_accepts_a_receipt_for_each_member_and_no_other() {
        let g = Github::default();
        let task = |issue| TaskKey {
            repo: "alpha".into(),
            issue,
        };
        let tasks = [task(650), task(651)];
        let mut receipt = state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
        let mut note = Note::new(
            receipt.reviewer.clone(),
            Seat::new(&g.controller).unwrap(),
            Kind::Receipt,
            "",
        );
        note.repo = Some("alpha".into());
        note.head = Some(receipt.head.clone());
        for pr in [650, 651] {
            receipt.pr = pr;
            note.body = serde_json::to_string(&receipt).unwrap();
            note.issue = pr;
            redirect(&g, &mut note, &tasks).unwrap();
            assert_eq!(note.issue, pr);
        }
        receipt.pr = 652;
        note.body = serde_json::to_string(&receipt).unwrap();
        note.issue = 652;
        let error = redirect(&g, &mut note, &tasks).unwrap_err().to_string();
        assert!(
            error.contains("current review task is for PR #650"),
            "{error}"
        );
        // Without the set, the second member is refused as before.
        receipt.pr = 651;
        note.body = serde_json::to_string(&receipt).unwrap();
        note.issue = 651;
        assert!(redirect(&g, &mut note, &tasks[..1]).is_err());
    }

    #[test]
    fn direct_intake_uses_the_hub_pool_and_skips_forwarded_readys() {
        let mut s = crate::testutil::settings();
        let mut n = ready(7, &"a".repeat(40));
        n.recipient = s.controller.clone();
        redirect(&Github::default(), &mut n, &[]).unwrap();
        assert!(!direct_ready(&s, &n, None));
        s.review_pools.insert(
            "alpha".into(),
            ReviewPool {
                seats: vec![Seat::new("r1").unwrap()],
                ..Default::default()
            },
        );
        assert!(direct_ready(&s, &n, Some(&n.msg_id())));
        assert!(!direct_ready(&s, &n, Some(&routed_id(1))));
        n.kind = Kind::Receipt;
        assert!(!direct_ready(&s, &n, None));
    }

    #[test]
    fn redirect_leaves_manual_work_with_the_controller() {
        let controller = Seat::new("controller").unwrap();
        let mut g = Github::default();
        let pool = ReviewPool {
            seats: vec![Seat::new("r1").unwrap()],
            ..Default::default()
        };
        g.review_pools.insert("hgl-compiler".into(), pool.clone());
        for repo in ["hgl_spec", "hgl_core", "custom-spec"] {
            g.review_pools.insert(repo.into(), pool.clone());
        }
        g.repos.push("custom-spec".into());
        g.spec_repos.push("custom-spec".into());
        let make = |kind, repo: &str, body: &str| {
            let mut n = Note::new(Seat::new("w1").unwrap(), controller.clone(), kind, body);
            n.repo = Some(repo.into());
            n.issue = 17;
            n.head = Some("a".repeat(40));
            n
        };
        let mut ready = make(Kind::Ready, "hgl-compiler", "Ready");
        redirect(&g, &mut ready, &[]).unwrap();
        assert_eq!(ready.recipient.as_str(), g.coord_seat);

        for mut n in [
            make(Kind::Ready, "hgl_spec", "Spec ready"),
            make(Kind::Ready, "hgl_core", "Core ready"),
            make(Kind::Ready, "custom-spec", "Custom spec ready"),
            make(Kind::Blocked, "hgl-compiler", "Blocked"),
            make(Kind::Question, "hgl-compiler", "Question"),
        ] {
            let original = n.clone();
            redirect(&g, &mut n, &[]).unwrap();
            assert_eq!(n, original);
        }
    }
    #[test]
    fn invalid_review_seats_block_ready_and_receipts_to_both_addresses_but_not_forge_reads() {
        let mut cfg = hgl_ai_config::Config::new("test");
        let controller = cfg.controller().unwrap();
        let repo = "hgl-compiler";
        for (coord, reviewer, field) in [
            ("coord", controller.as_str(), "github.review_pools"),
            ("coord", "coord", "github.review_pools"),
            ("all", "r1", "github.coord_seat"),
        ] {
            cfg.github.coord_seat = coord.into();
            cfg.github.review_pools.insert(
                repo.into(),
                ReviewPool {
                    seats: vec![Seat::new(reviewer).unwrap()],
                    ..Default::default()
                },
            );
            assert!(cfg.github.routes_notes(repo));
            let reads = Settings::for_task_reads(&cfg).unwrap();
            assert!(reads.review_pools.is_empty());
            let error = Settings::from_config(&cfg).unwrap_err().to_string();
            assert!(error.contains(field), "{error}");
            let mut text = Note::new(
                Seat::new("w1").unwrap(),
                controller.clone(),
                Kind::Note,
                "Ready: hgl-compiler#7",
            );
            text.repo = Some(repo.into());
            text.issue = 7;
            text.head = Some("a".repeat(40));
            redirect(&cfg.github, &mut text, &[]).unwrap();
            assert_eq!(text.recipient, controller);
            let mut receipt =
                state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
            receipt.repo = repo.into();
            for recipient in [controller.clone(), Seat::new(coord).unwrap()] {
                let mut ready = Note {
                    recipient: recipient.clone(),
                    kind: Kind::Ready,
                    ..text.clone()
                };
                let original = ready.clone();
                let refusal = redirect(&cfg.github, &mut ready, &[]).unwrap_err();
                assert_eq!(refusal.to_string(), error);
                assert_eq!(ready, original);
                // The body supplies the routing key after receipt normalization.
                let mut note = Note::new(
                    receipt.reviewer.clone(),
                    recipient,
                    Kind::Receipt,
                    serde_json::to_string(&receipt).unwrap(),
                );
                note.head = Some(receipt.head.clone());
                let original = note.clone();
                let refusal = redirect(&cfg.github, &mut note, &[]).unwrap_err();
                assert_eq!(refusal.to_string(), error);
                assert_eq!(note, original);
            }
        }
    }

    #[test]
    fn typed_ready_and_forge_text_use_the_checked_review_destinations() {
        let mut g = Github::default();
        let controller = Seat::new(&g.controller).unwrap();
        let make = |kind| {
            let mut n = Note::new(
                Seat::new("w1").unwrap(),
                controller.clone(),
                kind,
                "Ready: hgl-compiler#7",
            );
            n.repo = Some("hgl-compiler".into());
            n.issue = 7;
            n.head = Some("a".repeat(40));
            n
        };
        for automatic in [false, true] {
            if automatic {
                g.review_pools.insert(
                    "hgl-compiler".into(),
                    ReviewPool {
                        seats: vec![Seat::new("r1").unwrap()],
                        ..Default::default()
                    },
                );
            }
            for coord in ["coord", "controller", "owner", "bad seat"] {
                g.coord_seat = coord.into();
                let mut ready = make(Kind::Ready);
                let sent = redirect(&g, &mut ready, &[]);
                if automatic && coord != "coord" {
                    assert!(sent.unwrap_err().to_string().contains("github.coord_seat"));
                    assert_eq!(ready, make(Kind::Ready));
                } else {
                    sent.unwrap();
                    assert_eq!(
                        ready.recipient.as_str(),
                        if automatic { "coord" } else { "controller" }
                    );
                }
                let mut text = make(Kind::Note);
                redirect(&g, &mut text, &[]).unwrap();
                assert_eq!(text, make(Kind::Note));
                if coord == "coord" {
                    let mut explicit = make(Kind::Ready);
                    explicit.recipient = Seat::new(coord).unwrap();
                    redirect(&g, &mut explicit, &[]).unwrap();
                    assert_eq!(explicit.recipient, ready.recipient);
                }
            }
        }
        let mut settings = crate::testutil::settings();
        settings.controller = controller.clone();
        for coord in [
            controller.clone(),
            Seat::owner(),
            Seat::new("coord").unwrap(),
        ] {
            settings.coord_seat = coord.clone();
            let mut expected = vec![controller.clone()];
            if coord.as_str() == "coord" {
                expected.push(coord);
            }
            assert_eq!(settings.review_inboxes(), expected);
            assert!(settings.is_review_inbox(&controller));
            assert_eq!(
                settings.is_review_inbox(&settings.coord_seat),
                !settings.coord_seat.is_reserved()
            );
        }
    }

    #[test]
    fn only_ordinary_receipts_follow_the_checked_review_route() {
        let mut g = Github::default();
        let controller = Seat::new(&g.controller).unwrap();
        let coord = Seat::new(&g.coord_seat).unwrap();
        let mut receipt = state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
        g.repos.push(receipt.repo.clone());
        let mut note = Note::new(
            receipt.reviewer.clone(),
            coord.clone(),
            Kind::Receipt,
            serde_json::to_string(&receipt).unwrap(),
        );
        note.head = Some(receipt.head.clone());
        redirect(&g, &mut note, &[]).unwrap();
        assert_eq!(note.recipient, controller);
        assert_eq!(note.repo.as_ref(), Some(&receipt.repo));
        assert_eq!(note.issue, receipt.pr);

        g.review_pools.insert(
            receipt.repo.clone(),
            ReviewPool {
                seats: vec![receipt.reviewer.clone()],
                ..Default::default()
            },
        );
        redirect(&g, &mut note, &[]).unwrap();
        assert_eq!(note.recipient, coord);
        let routed = note.clone();
        redirect(&g, &mut note, &[]).unwrap();
        assert_eq!(note, routed);

        receipt.kind = hgl_ai_proto::ReceiptKind::Signoff;
        note.body = serde_json::to_string(&receipt).unwrap();
        assert!(
            redirect(&g, &mut note, &[])
                .unwrap_err()
                .to_string()
                .contains("sign-off")
        );
        note.recipient = controller.clone();
        redirect(&g, &mut note, &[]).unwrap();
        assert_eq!(note.recipient, controller);

        note.body = serde_json::json!({
            "repo": receipt.repo, "batch": 1, "tip": receipt.head, "main": receipt.main,
            "reviewer": receipt.reviewer, "family": receipt.family, "model": receipt.model,
            "members": [{"pr": 8, "head": "a".repeat(40), "verdict": "clean", "evidence": "ok"}]
        })
        .to_string();
        for recipient in [controller, coord] {
            note.recipient = recipient;
            let draft = note.clone();
            redirect(&g, &mut note, &[]).unwrap();
            assert_eq!(note, draft);
        }
        g.coord_seat = "all".into();
        note.recipient = Seat::broadcast();
        assert!(redirect(&g, &mut note, &[]).is_err());
    }

    #[test]
    fn redirect_restores_missing_receipt_metadata_and_checks_encoded_size() {
        let mut g = Github {
            coord_seat: "longer-than-controller".into(),
            ..Github::default()
        };
        g.review_pools.insert(
            "hgl-compiler".into(),
            ReviewPool {
                seats: vec![Seat::new("r1").unwrap()],
                ..Default::default()
            },
        );
        let reviewer = Seat::new("r1").unwrap();
        let head = "a".repeat(40);
        let receipt = ReviewReceipt {
            kind: hgl_ai_proto::ReceiptKind::Review,
            repo: "hgl-compiler".into(),
            pr: 17,
            head: head.clone(),
            main: "b".repeat(40),
            review_base: None,
            reviewer: reviewer.clone(),
            family: Family::Claude,
            model: "claude-test".into(),
            verdict: Verdict::Clean,
            evidence: String::new(),
            limitations: String::new(),
            findings: Vec::new(),
            disputes: Default::default(),
        };
        for (repo, issue) in [(None, 17), (Some("hgl-compiler".into()), 0), (None, 0)] {
            let mut note = Note::new(
                reviewer.clone(),
                Seat::new("controller").unwrap(),
                Kind::Receipt,
                serde_json::to_string(&receipt).unwrap(),
            );
            note.head = Some(head.clone());
            note.repo = repo;
            note.issue = issue;
            redirect(&g, &mut note, &[]).unwrap();
            assert_eq!(note.recipient.as_str(), g.coord_seat);
            assert_eq!(
                state::routed_receipt(&g.owner, &note),
                Some(receipt.clone())
            );
        }

        let mut ready = Note::new(reviewer, Seat::new("controller").unwrap(), Kind::Ready, "x");
        ready.repo = Some(receipt.repo.clone());
        ready.issue = receipt.pr;
        ready.head = Some(head);
        let available = hgl_ai_bus::MAX_NOTE_BYTES - serde_json::to_vec(&ready).unwrap().len();
        ready.body.push_str(&"x".repeat(available));
        check_note(&ready).unwrap();
        assert!(redirect(&g, &mut ready, &[]).is_err());
        assert_eq!(ready.recipient.as_str(), "controller");
        // The original envelope fits exactly. A longer controller name would
        // make an escalation impossible even when the coordinator was explicit.
        std::mem::swap(&mut g.controller, &mut g.coord_seat);
        assert!(redirect(&g, &mut ready, &[]).is_err());
        assert_eq!(ready.recipient.as_str(), g.coord_seat);

        let mut explicit = Note::new(
            receipt.reviewer.clone(),
            Seat::new(&g.coord_seat).unwrap(),
            Kind::Receipt,
            serde_json::to_string(&receipt).unwrap(),
        );
        explicit.repo = Some(receipt.repo);
        explicit.issue = receipt.pr;
        explicit.head = Some(receipt.head);
        let space = hgl_ai_bus::MAX_NOTE_BYTES - serde_json::to_vec(&explicit).unwrap().len();
        explicit.body.push_str(&" ".repeat(space));
        check_note(&explicit).unwrap();
        let original = explicit.clone();
        let err = redirect(&g, &mut explicit, &[]).unwrap_err();
        assert!(err.to_string().contains("bytes encoded"), "{err}");
        assert_eq!(explicit, original);
    }

    #[test]
    fn redirect_normalizes_qualified_receipts_and_diagnoses_invalid_fields() {
        let mut g = Github::default();
        g.repos.push("alpha".into());
        g.review_pools.insert(
            "alpha".into(),
            ReviewPool {
                seats: vec![Seat::new("r1").unwrap()],
                ..Default::default()
            },
        );
        let fixture = crate::testutil::json("receipt.json");
        let make = |repo: &str, family: &str, envelope: Option<&str>| {
            let mut body = fixture.clone();
            body["repo"] = repo.into();
            body["family"] = family.into();
            let mut note = Note::new(
                Seat::new("r1").unwrap(),
                Seat::new(&g.controller).unwrap(),
                Kind::Receipt,
                format!("```json\n{body}\n```"),
            );
            note.repo = envelope.map(str::to_owned);
            note.head = fixture["head"].as_str().map(str::to_owned);
            note
        };
        let qualified = format!("{}/alpha", g.owner.to_ascii_uppercase());
        for (body, envelope) in [
            ("alpha", None),
            (&qualified, Some("alpha")),
            ("alpha", Some(qualified.as_str())),
        ] {
            let mut note = make(body, "Claude", envelope);
            redirect(&g, &mut note, &[]).unwrap();
            assert_eq!(note.recipient.as_str(), g.coord_seat);
            assert_eq!(note.repo.as_deref(), Some("alpha"));
            assert_eq!(
                state::routed_receipt(&g.owner, &note).unwrap().family,
                Family::Claude
            );
        }
        for (repo, family, envelope, expected) in [
            (
                "secret-owner/alpha",
                "claude",
                Some("alpha"),
                "owner does not match",
            ),
            (
                "alpha",
                "claude",
                Some("secret-owner/alpha"),
                "owner does not match",
            ),
            ("alpha", "secret-family\n", None, "invalid receipt family"),
        ] {
            let mut note = make(repo, family, envelope);
            let original = note.clone();
            let error = redirect(&g, &mut note, &[]).unwrap_err().to_string();
            assert!(error.contains(expected));
            assert!(!error.contains("secret"));
            assert_eq!(note, original);
        }
    }

    /// Facts for repository `alpha` with pool r1 (claude), r2 (gemini) and one batch of
    /// pull requests `(number, head, branch)`; w1 (kimi) holds a tree per `(task, branch)`.
    fn facts<'a>(
        settings: &'a mut Settings,
        infos: &'a mut Vec<PrInfo>,
        pulls: &[(u64, &str, &str)],
        trees: &[(u64, &str)],
    ) -> Facts<'a> {
        use hgl_ai_config::ReviewPool;
        use hgl_ai_proto::{Runtime, SeatRecord, utc_now_stamp};
        let seat = |s| Seat::new(s).unwrap();
        settings.repos = vec!["alpha".into()];
        settings
            .review_pools
            .entry("alpha".into())
            .or_insert_with(|| ReviewPool {
                seats: vec![seat("r1"), seat("r2")],
                ..Default::default()
            });
        let nodes: Vec<_> = pulls
            .iter()
            .map(|(number, head, branch)| {
                serde_json::json!({"number": number, "headRefOid": head,
                    "headRefName": branch, "baseRefName": "main"})
            })
            .collect();
        *infos = crate::table::parse_batch(
            &serde_json::json!({"data": {
                "rateLimit": {"remaining": 1000},
                "r0": {"pullRequests": {"nodes": nodes}}
            }}),
            &settings.repos,
            "bot",
            &[],
            "owner",
            "",
        )
        .unwrap()
        .0;
        let settings: &'a Settings = settings;
        let pulls = infos
            .iter()
            .map(|pr| Pull {
                pr,
                issue: state::issue_from_branch(&pr.branch, &settings.branch_prefix)
                    .unwrap_or(pr.row.number),
            })
            .collect();
        let hosts = vec![HostRecord {
            policy: Default::default(),
            power: Default::default(),
            host: "test".into(),
            seats: [("r1", Family::Claude), ("r2", Family::Gemini)]
                .into_iter()
                .map(|(name, family)| SeatRecord {
                    profile: None,
                    seat: seat(name),
                    role: Role::Reviewer,
                    runtime: Runtime::Agy,
                    family,
                    model: family.to_string(),
                    effort: None,
                    turn: None,
                    held: None,
                    activity: None,
                })
                .collect(),
            memcap_gb: 64,
            work_root_free_gb: 200,
            min_free_gb: None,
            free_measured: false,
            bridge: None,
            accounts_capable: false,
            updated_at: utc_now_stamp(),
            seat_builds: None,
        }];
        let trees = trees
            .iter()
            .map(|(issue, branch)| TreeRecord {
                host: "test".into(),
                seat: seat("w1"),
                task: TaskKey {
                    repo: "alpha".into(),
                    issue: *issue,
                },
                review: false,
                path: "tree".into(),
                branch: Some((*branch).into()),
                created_at: utc_now_stamp(),
                size_bytes: 0,
                families: vec![Family::Kimi],
                class: None,
                class_seq: None,
                class_stream: None,
                created_stream: None,
                seq: Some(1),
                notes_stream: None,
                handoff_seq: Some(1),
                assign_seq: None,
                assign_done_stream: None,
                assign_done_seq: None,
                sequence_start: None,
            })
            .collect();
        Facts {
            settings,
            bus: None,
            pulls,
            hosts,
            capabilities: Vec::new(),
            trees,
            history: History::default(),
        }
    }

    #[test]
    fn findings_on_the_prior_head_prevent_a_merge_only_review() {
        let mut settings = crate::testutil::settings();
        let mut infos = Vec::new();
        let current = "a".repeat(40);
        let prior = "b".repeat(40);
        let branch = "codex/q7-review";
        let mut facts = facts(
            &mut settings,
            &mut infos,
            &[(7, &current, branch)],
            &[(7, branch)],
        );
        let key = TaskKey {
            repo: "alpha".into(),
            issue: 7,
        };
        let reviewer = |seat| (prior.clone(), Seat::new(seat).unwrap());
        let past = facts.history.pulls.entry(key.clone()).or_default();
        past.reviews
            .extend([(reviewer("r1"), 10), (reviewer("r2"), 11)]);
        past.receipts.extend([
            (reviewer("r1"), (20, Verdict::Findings)),
            (reviewer("r2"), (25, Verdict::Clean)),
        ]);
        facts.history.keep_current(&facts.pulls);
        assert!(facts.history.pulls[&key].prior_clean.is_none());
        let past = &facts.history.pulls[&key];
        let pool = [reviewer("r2").1, reviewer("r1").1];
        assert!(matches!(
            facts.pick_reviewer(&facts.pulls[0], &pool, &[Family::Gpt], past, None),
            Action::Review { to, .. } if to == pool[1]
        ));
    }

    fn ready(issue: u64, head: &str) -> Note {
        let mut n = Note::new(
            Seat::new("w1").unwrap(),
            Seat::new("coord").unwrap(),
            Kind::Ready,
            "Ready",
        );
        n.repo = Some("alpha".into());
        n.issue = issue;
        n.head = Some(head.into());
        n
    }

    #[test]
    fn escalated_ready_at_the_wire_limit_keeps_the_decision_and_source_sequence() {
        let head = "a".repeat(40);
        let controller = Seat::new("controller").unwrap();
        let mut item = StreamNote::new(42, ready(980, &head));
        let payload = serde_json::to_vec(&forward(&controller, &item))
            .unwrap()
            .len();
        item.note
            .body
            .push_str(&"x".repeat(hgl_ai_bus::MAX_NOTE_BYTES - payload));
        check_note(&forward(&controller, &item)).unwrap();
        let forwarded = forward_ready(
            &controller,
            &item,
            Some(&ReadyHandoff {
                pr: 7,
                reason: ReadyReason::ReviewedTwice,
                round: Some(3),
                prior: Some(Seat::new("r7").unwrap()),
            }),
        );
        check_note(&forwarded).unwrap();
        assert!(forwarded.body.starts_with(&format!(
            "[coord] Escalated to controller: alpha#7 at {head}"
        )));
        assert!(forwarded.body.contains("round 3; prior reviewer r7"));
        assert!(forwarded.body.contains("HGL_NOTES sequence 42"));
        assert_eq!(forwarded.sender, item.note.sender);
        assert_eq!(forwarded.head, item.note.head);
    }

    #[cfg(feature = "integration-tests")]
    mod live_tests {
        use super::*;
        #[tokio::test]
        async fn shared_hub_keeps_an_unpinned_pending_request() {
            Box::pin(pending_reviewers(false)).await;
        }

        #[tokio::test]
        async fn parked_neon_requests_do_not_block_awake_replacements() {
            Box::pin(pending_reviewers(true)).await;
        }

        async fn pending_reviewers(parked: bool) {
            use hgl_ai_install::{
                nats::Auth,
                users::{Registry, Role as HubRole},
            };
            let mut users = Registry::default();
            let admin = users.issue("admin", HubRole::Admin, false).unwrap();
            let coord = users.issue("coord", HubRole::Coord, false).unwrap();
            let worker = users.issue("review", HubRole::Seat, false).unwrap();
            let hub = crate::live_tests::hub_with_auth(&Auth::Users(&users)).unwrap();
            let connect = async |c: &str| {
                Bus::connect_with(&hub.url, hgl_ai_bus::parse_credential(c).unwrap())
                    .await
                    .unwrap()
            };
            let bus = connect(&admin).await;
            bus.provision().await.unwrap();
            let router = connect(&coord).await;
            let bridge = connect(&worker).await;
            let fx = Fixture::new(&["alpha"]);
            let head = "b".repeat(40);
            fx.api.set(|r| {
                r.pull(7, &head);
                r.labels.insert(1, "complexity:complex".into());
                r.issue(980).labels.push(1);
            });
            let (mut s, mut infos) = (fx.s.clone(), Vec::new());
            let controller = s.controller.clone();
            crate::live_tests::review_registry(
                &hub,
                &users,
                &mut s,
                &["r1", "r2", "r4", controller.as_str()],
            );
            s.review_pools.insert(
                "alpha".into(),
                hgl_ai_config::ReviewPool {
                    seats: ["r1", "r2", "r3", "r4"]
                        .map(|name| Seat::new(name).unwrap())
                        .into(),
                    ..Default::default()
                },
            );
            let branch = "codex/q980-fix";
            let base = "d".repeat(40);
            let mut pulls = vec![(7, head.as_str(), branch)];
            if parked {
                pulls.push((8, base.as_str(), "codex/q981-prior"));
            }
            let mut f = facts(&mut s, &mut infos, &pulls, &[(980, branch)]);
            f.trees[0].families = vec![Family::Gpt];
            f.hosts[0].host = "review".into();
            bus.tree_put(&f.trees[0]).await.unwrap();
            let seats = &mut f.hosts[0].seats;
            seats[0].family = Family::Gpt;
            seats[0].model = "gpt-6.2-sol".into();
            seats[1].runtime = hgl_ai_proto::Runtime::Agy;
            seats[1].family = Family::Gemini;
            seats[1].effort = None;
            seats[1].model = "gemini-4-neon".into();
            for name in ["r3", "r4"] {
                let mut astra = seats[0].clone();
                astra.seat = Seat::new(name).unwrap();
                astra.model = "gpt-6.3-astra".into();
                astra.effort = Some("high".into());
                seats.push(astra);
            }
            if parked {
                let mut sleeping = f.hosts[0].clone();
                sleeping.host = "parked".into();
                sleeping.power = hgl_ai_proto::Power::Sleeping {
                    since: 1,
                    grace_until: 3,
                };
                sleeping.seats = f.hosts[0].seats.drain(1..3).collect();
                bus.host_put(&sleeping).await.unwrap();
            }
            bus.host_put(&f.hosts[0]).await.unwrap();
            let request = |seat: &str| {
                let mut note = ready(7, &head);
                note.sender = s.controller.clone();
                note.kind = Kind::Review;
                note.recipient = Seat::new(seat).unwrap();
                note
            };
            let mut ask = request("r2");
            crate::routing::stamp_review(&bus, &s, &mut ask)
                .await
                .unwrap();
            bridge.send(&ask).await.unwrap();
            let current = Facts::load(&router, &s, &infos).await.unwrap();
            let first = fx
                .run(current.plan(&fx.gh, &ready(980, &head)))
                .await
                .unwrap();
            if parked {
                assert!(
                    matches!(&first, Action::Review {to,..} if to.as_str()=="r1"),
                    "{first:?}"
                );
                // A direct original from r1 has no typed turn. Only a matching
                // finding can prevent replacement, until a later clean answers it.
                s.gates
                    .entry("alpha".into())
                    .or_default()
                    .reviewer_keys
                    .insert("r1".into(), bridge.nkey_public().unwrap());
                let mut body =
                    state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
                body.family = Family::Gpt;
                body.model = "gpt-6.2-sol".into();
                body.head.clone_from(&head);
                body.main = "a".repeat(40);
                fx.api.set(|r| {
                    r.main = "c".repeat(40);
                    r.commit(&"c".repeat(40), &body.main);
                    r.commit(&"e".repeat(40), &body.main);
                });
                for (verdict, stamp, revision, delta, blocked) in [
                    (Verdict::Findings, "gpt-6.3-astra", "a", None, false),
                    (Verdict::Findings, "gpt-6.2-sol", "a", None, true),
                    (Verdict::Clean, "gpt-6.2-sol", "e", None, true),
                    (Verdict::Clean, "gpt-6.2-sol", "a", Some("e"), true),
                    (Verdict::Clean, "gpt-6.2-sol", "a", None, false),
                ] {
                    body.main = revision.repeat(40);
                    body.review_base = delta.map(|base| base.repeat(40));
                    body.verdict = verdict;
                    let mut reply = Note::new(
                        body.reviewer.clone(),
                        s.controller.clone(),
                        Kind::Receipt,
                        serde_json::to_string(&body).unwrap(),
                    );
                    reply.head = Some(head.clone());
                    reply.receipt_identity = Some((Role::Reviewer, "gpt".into(), stamp.into()));
                    bridge.send(&reply).await.unwrap();
                    let facts = Facts::load(&router, &s, &infos).await.unwrap();
                    let plan = fx
                        .run(facts.plan(&fx.gh, &ready(980, &head)))
                        .await
                        .unwrap();
                    if blocked {
                        assert!(matches!(plan, Action::AlreadyRouted), "{plan:?}");
                    } else {
                        assert!(
                            matches!(&plan, Action::Review {to,..} if to.as_str()=="r1"),
                            "{plan:?}"
                        );
                    }
                }
                // The clean resolved the finding. Losing its live model should
                // request renewal even at the same reviewed main.
                let mut host = bus
                    .hosts()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|h| h.host == "review")
                    .unwrap();
                host.seats[0].model = "gpt-6.3-sol".into();
                bus.host_put(&host).await.unwrap();
                s.gates.get_mut("alpha").unwrap().train = true;
                let check = async |wait: bool| {
                    let facts = Facts::load(&router, &s, &infos).await.unwrap();
                    let plan = fx
                        .run(facts.plan(&fx.gh, &ready(980, &head)))
                        .await
                        .unwrap();
                    assert_eq!(matches!(plan, Action::AlreadyRouted), wait, "{plan:?}");
                    assert_eq!(matches!(plan, Action::Review { .. }), !wait, "{plan:?}");
                };
                fx.api.set(|r| r.main.clone_from(&body.main));
                check(false).await;

                // The saved delta base remains open throughout these transitions.
                // Only the live dependency or a landed base covers this pull.
                body.model.clone_from(&host.seats[0].model);
                body.review_base = Some(base.clone());
                let mut delta = Note::new(
                    body.reviewer.clone(),
                    s.controller.clone(),
                    Kind::Receipt,
                    serde_json::to_string(&body).unwrap(),
                );
                delta.head = Some(head.clone());
                delta.receipt_identity = Some((Role::Reviewer, "gpt".into(), body.model.clone()));
                bridge.send(&delta).await.unwrap();
                fx.api.set(|r| {
                    r.pull(8, &base);
                    r.commit(&head, &base);
                });
                check(true).await;
                for (prior, wait) in [(8, true), (9, false)] {
                    let admitted = serde_json::json!({"cars":[
                        {"pr":prior, "head":base}, {"pr":7, "head":head}
                    ], "left":[]});
                    bus.state_put("train.alpha", &admitted.to_string())
                        .await
                        .unwrap();
                    check(wait).await;
                }
                let dropped = serde_json::json!({"cars":[], "left":[{
                    "pr":8, "why":"dropped", "dropped_head":base
                }]});
                bus.state_put("train.alpha", &dropped.to_string())
                    .await
                    .unwrap();
                check(false).await;
                fx.api.set(|r| r.commit(&head, &body.main));
                check(false).await;
                bus.state_put("train.alpha", r#"{"cars":[],"left":[]}"#)
                    .await
                    .unwrap();
                check(false).await;
                fx.api.set(|r| {
                    r.main = "c".repeat(40);
                    r.commit(&"c".repeat(40), &base);
                });
                check(true).await;
            } else {
                assert!(matches!(first, Action::AlreadyRouted), "{first:?}");
                // A reviewer pin cannot authenticate the coordinator assignment.
                let mut fallback = s.clone();
                fallback.review_publishers = Default::default();
                fallback
                    .gates
                    .entry("alpha".into())
                    .or_default()
                    .reviewer_keys
                    .insert("r1".into(), bridge.nkey_public().unwrap());
                let pool = Facts::load(&router, &fallback, &infos).await.unwrap();
                let plan = fx.run(pool.plan(&fx.gh, &ready(980, &head))).await.unwrap();
                assert!(!matches!(&plan, Action::Review { .. }), "{plan:?}");

                let mut body =
                    state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
                body.family = Family::Gemini;
                body.model = "gemini-4-neon".into();
                body.evidence = "Reviewed this revision".into();
                body.head.clone_from(&head);
                body.main = "a".repeat(40);
                body.reviewer = ask.recipient.clone();
                let mut reply = Note::new(
                    body.reviewer.clone(),
                    s.controller.clone(),
                    Kind::Receipt,
                    serde_json::to_string(&body).unwrap(),
                );
                reply.repo = ask.repo.clone();
                reply.issue = 7;
                reply.head = Some(head.clone());
                reply.receipt_identity =
                    Some((Role::Reviewer, "gemini".into(), body.model.clone()));
                let mut finding = body.clone();
                finding.verdict = Verdict::Findings;
                let mut objection = reply.clone();
                objection.body = serde_json::to_string(&finding).unwrap();
                bridge.send(&objection).await.unwrap();
                let facts = Facts::load(&router, &s, &infos).await.unwrap();
                let action = fx
                    .run(facts.plan(&fx.gh, &ready(980, &head)))
                    .await
                    .unwrap();
                assert!(!matches!(action, Action::Review { .. }));
                bridge.send(&reply).await.unwrap();
                // An architect sign-off excludes the signer's family from
                // both current coverage and the replacement pool.
                let mut protected = s.clone();
                protected.gates.entry("alpha".into()).or_default().owner_bar = true;
                let mut host = bus.hosts().await.unwrap().pop().unwrap();
                let mut architect = host.seats[1].clone();
                architect.seat = Seat::new("arch").unwrap();
                architect.role = Role::Architect;
                let mut signoff = body.clone();
                signoff.reviewer = architect.seat.clone();
                signoff.kind = hgl_ai_proto::ReceiptKind::Signoff;
                host.seats.push(architect);
                bus.host_put(&host).await.unwrap();
                let mut notice = reply.clone();
                notice.sender = signoff.reviewer.clone();
                notice.receipt_identity = None;
                notice.body = serde_json::to_string(&signoff).unwrap();
                bridge.send(&notice).await.unwrap();
                fx.api.set(|r| {
                    r.main.clone_from(&body.main);
                    r.commit(&"c".repeat(40), &body.main);
                });
                let pool = Facts::load(&router, &protected, &infos).await.unwrap();
                let plan = fx.run(pool.plan(&fx.gh, &ready(980, &head))).await.unwrap();
                assert!(
                    matches!(&plan, Action::Review {to,..} if to.as_str()=="r1"),
                    "{plan:?}"
                );
                // With the signer already in force the same answer completes
                // the turn but cannot clear the new finding. A repeated
                // sign-off must not move the original exclusion forward.
                finding.evidence.push_str(" after sign-off");
                objection.body = serde_json::to_string(&finding).unwrap();
                bridge.send(&objection).await.unwrap();
                body.evidence.push_str(" after sign-off");
                reply.body = serde_json::to_string(&body).unwrap();
                bridge.send(&reply).await.unwrap();
                bridge
                    .send_with_id(&notice, "repeat-signoff")
                    .await
                    .unwrap();
                let pool = Facts::load(&router, &protected, &infos).await.unwrap();
                let plan = fx.run(pool.plan(&fx.gh, &ready(980, &head))).await.unwrap();
                assert!(matches!(plan, Action::AlreadyRouted), "{plan:?}");
                for (main, renew) in [("a", false), ("c", true)] {
                    fx.api.set(|r| r.main = main.repeat(40));
                    let facts = Facts::load(&router, &s, &infos).await.unwrap();
                    let plan = fx
                        .run(facts.plan(&fx.gh, &ready(980, &head)))
                        .await
                        .unwrap();
                    assert_eq!(matches!(plan, Action::Review { .. }), renew, "{plan:?}");
                    assert_eq!(matches!(plan, Action::AlreadyRouted), !renew, "{plan:?}");
                }
                // Keep the original reviewer on its registered, sleeping host.
                // Only the independently pinned replacement can take new work.
                let mut sleeping = bus.hosts().await.unwrap().pop().unwrap();
                let mut awake = sleeping.clone();
                awake.host = "replacement".into();
                awake.seats = vec![sleeping.seats.remove(0)];
                sleeping.power = hgl_ai_proto::Power::Sleeping {
                    since: 1,
                    grace_until: 3,
                };
                bus.host_put(&sleeping).await.unwrap();
                bus.host_put(&awake).await.unwrap();
                fallback.review_publishers = s.review_publishers.clone();
                let source = ready(980, &head);
                for (main, renew) in [("a", false), ("c", true)] {
                    fx.api.set(|r| r.main = main.repeat(40));
                    let facts = Facts::load(&router, &fallback, &infos).await.unwrap();
                    let plan = fx.run(facts.plan(&fx.gh, &source)).await.unwrap();
                    if !renew {
                        assert!(matches!(plan, Action::AlreadyRouted), "{plan:?}");
                        // Reassign the same seat. The old proof expires but its
                        // resolution survives, so Ready can choose an awake seat.
                        ask.body.push_str(" Renew the same head.");
                        bridge.send(&ask).await.unwrap();
                        let reassigned = Facts::load(&router, &fallback, &infos).await.unwrap();
                        let action = fx.run(reassigned.plan(&fx.gh, &source)).await.unwrap();
                        assert!(
                            matches!(&action, Action::Review {to,..} if to.as_str()=="r1"),
                            "{action:?}"
                        );
                        continue;
                    }
                    assert!(
                        matches!(&plan, Action::Review {to,..} if to.as_str()=="r1"),
                        "{plan:?}"
                    );
                    let note = review_note(&fallback.coord_seat, &plan, &source, "");
                    let seq = bridge.send(&source).await.unwrap().seq;
                    let sent = router
                        .send_routed_by(
                            &fallback.coord_seat,
                            &StreamNote::new(seq, source.clone()),
                            &note,
                            &routed_id(seq),
                        )
                        .await
                        .unwrap();
                    let key = router.nkey_public().unwrap();
                    assert_eq!(bus.signed_note(sent.seq, &[key]).await.unwrap(), Some(note));
                }
            }
        }

        #[tokio::test]
        async fn failed_delta_comparisons_leave_the_inbox_and_retry_once() {
            Box::pin(receipt_read_failure("commits")).await;
        }

        #[tokio::test]
        async fn unreadable_main_does_not_block_later_notes() {
            Box::pin(receipt_read_failure("branches/main")).await;
        }

        async fn receipt_read_failure(endpoint: &str) {
            use crate::forge::http::{Method, Reply};
            use crate::testutil::forgejo::Hook;
            use hgl_ai_install::{
                nats::Auth,
                users::{Registry, Role as HubRole},
            };
            let mut users = Registry::default();
            let admin = users.issue("admin", HubRole::Admin, false).unwrap();
            let Some(h) = crate::live_tests::hub_with_auth(&Auth::Users(&users)) else {
                return;
            };
            let bus = Bus::connect_with(&h.url, hgl_ai_bus::parse_credential(&admin).unwrap())
                .await
                .unwrap();
            bus.provision().await.unwrap();
            let fx = Fixture::new(&["alpha"]);
            let head = "b".repeat(40);
            let mut s = fx.s.clone();
            crate::live_tests::authorize_review_hub(&h, &bus, &mut s);
            s.gates
                .entry("alpha".into())
                .or_default()
                .reviewer_keys
                .insert("r1".into(), bus.nkey_public().unwrap());
            let mut infos = Vec::new();
            let mut f = facts(
                &mut s,
                &mut infos,
                &[(7, &head, "codex/q980-fix")],
                &[(980, "codex/q980-fix")],
            );
            f.trees[0].families = vec![Family::Gpt];
            f.hosts[0].host = "review".into();
            bus.tree_put(&f.trees[0]).await.unwrap();
            for (seat, model) in f.hosts[0]
                .seats
                .iter_mut()
                .zip(["gpt-6.3-astra", "gpt-6.2-sol"])
            {
                seat.family = Family::Gpt;
                seat.model = model.into();
                seat.effort = Some("high".into());
            }
            bus.host_put(&f.hosts[0]).await.unwrap();
            let mut request = ready(7, &head);
            request.kind = Kind::Review;
            request.sender = s.controller.clone();
            request.recipient = Seat::new("r2").unwrap();
            let receipt = |reviewer: &str, model: &str, base: Option<String>| {
                let mut note = ready(7, &head);
                note.kind = Kind::Receipt;
                note.sender = Seat::new(reviewer).unwrap();
                note.receipt_identity = Some((Role::Reviewer, "gpt".into(), model.into()));
                note.receipt_effort = Some("high".into());
                note.recipient = if reviewer == "r2" {
                    s.coord_seat.clone()
                } else {
                    s.controller.clone()
                };
                note.body = serde_json::json!({
                    "repo":"alpha","pr":7,"head":head,"main":"a".repeat(40),"family":"gpt",
                    "model":model,"verdict":"clean","reviewer":reviewer,"review_base":base,
                    "evidence":"ok","limitations":"none"
                })
                .to_string();
                note
            };
            crate::routing::stamp_review(&bus, &s, &mut request)
                .await
                .unwrap();
            request.review.as_mut().unwrap().review_base = Some("d".repeat(40));
            let assignment = bus.send(&request).await.unwrap().seq;
            let mut sol = receipt("r2", "gpt-6.2-sol", Some("d".repeat(40)));
            sol.receipt_checkout = Some(Box::new(hgl_ai_proto::ReviewCheckout {
                owner_approval: None,
                stream: Some(bus.notes_tail().await.unwrap().0),
                request: assignment,
                main: "a".repeat(40),
                base: "origin/main".into(),
            }));
            let seq = bus.send(&sol).await.unwrap().seq;
            bus.send(&receipt("r1", "gpt-6.3-astra", Some("d".repeat(40))))
                .await
                .unwrap();
            let later = bus.send(&ready(981, &head)).await.unwrap().seq;
            for n in [1, 2] {
                // Invalid branch response or ancestry without a total count.
                fx.api
                    .on(Method::Get, endpoint, n, Hook::Fail(Reply::new(200, "[]")));
            }
            let run = || fx.run(round(&fx.gh, &s, &bus, &infos));
            run().await.unwrap();
            let (c, _) = Checkpoint::load(&bus).await.unwrap();
            assert!(c.after >= later);
            assert!(c.delta_retry.contains(&seq));
            assert!(
                bus.retained_note(Some(&s.controller), later + 1, &routed_id(later))
                    .await
                    .unwrap()
                    .is_some()
            );
            run().await.unwrap();
            assert!(
                Checkpoint::load(&bus)
                    .await
                    .unwrap()
                    .0
                    .delta_retry
                    .is_empty()
            );
            assert!(
                bus.retained_note(Some(&s.controller), seq + 1, &routed_id(seq))
                    .await
                    .unwrap()
                    .is_some()
            );

            // A full clean on complex work needs no extra request.
            let main = "a".repeat(40);
            fx.api.set(|r| r.main = main);
            let mut full = receipt("r2", "gpt-6.2-sol", None);
            crate::live_tests::assign_review(&bus, &s, &mut full).await;
            let again = bus.send(&full).await.unwrap().seq;
            assert!(again > later);
            let source = bus
                .read_page(&s.review_inboxes(), again, 1)
                .await
                .unwrap()
                .0
                .remove(0);
            let mut changed = s.clone();
            changed
                .review_pools
                .get_mut("alpha")
                .unwrap()
                .seats
                .reverse();
            if endpoint == "branches/main" {
                fx.api
                    .on(Method::Get, endpoint, 3, Hook::Fail(Reply::new(200, "[]")));
                let current = Facts::load(&bus, &s, &infos).await.unwrap();
                let plan = fx.run(current.plan_item(&fx.gh, &source)).await.unwrap();
                assert!(matches!(plan, Action::Forward { .. }), "{plan:?}");
            }
            for settings in [&s, &changed] {
                let current = Facts::load(&bus, settings, &infos).await.unwrap();
                let plan = fx.run(current.plan_item(&fx.gh, &source)).await.unwrap();
                assert!(matches!(plan, Action::Candidate { pr: 7 }), "{plan:?}");
            }
            run().await.unwrap();
            assert_eq!(
                fx.api
                    .calls()
                    .iter()
                    .filter(|c| c.path.ends_with("/commits"))
                    .count(),
                if endpoint == "commits" { 2 } else { 0 }
            );
            assert!(
                bus.retained_note(None, again + 1, &routed_id(again))
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        #[tokio::test]
        async fn only_ready_waits_for_implementor_screening() {
            let Some(h) = crate::live_tests::hub() else {
                return;
            };
            let bus = crate::live_tests::bus(&h).await;
            bus.precheck_rules_set(r#"{"reason":"test","rules":[]}"#, 0)
                .await
                .unwrap();
            let action = Action::Review {
                pr: 7,
                to: Seat::new("r5").unwrap(),
                stamp: None,
                url: String::new(),
                retargets: None,
                first: None,
                blocking_threads: Vec::new(),
            };
            let mut source = ready(7, &"a".repeat(40));
            assert_eq!(
                screen_review(&bus, &source, &action).await.unwrap(),
                Some(7)
            );
            source.kind = Kind::Receipt;
            assert_eq!(screen_review(&bus, &source, &action).await.unwrap(), None);
        }
    }

    #[tokio::test]
    async fn gpt_ready_prefers_an_independent_agy_neon_and_falls_back_to_sol() {
        use hgl_ai_proto::Runtime;
        let head = "b".repeat(40);
        let fx = Fixture::new(&["alpha"]);
        let (mut s, mut infos) = (fx.s.clone(), Vec::new());
        crate::testutil::pin_reviewer(&mut s, "alpha", "r2");
        let mut f = facts(
            &mut s,
            &mut infos,
            &[(7, &head, "codex/q980-fix")],
            &[(980, "codex/q980-fix")],
        );
        f.trees[0].families = vec![Family::Gpt];
        let seats = &mut f.hosts[0].seats;
        seats[0].family = Family::Gpt;
        seats[0].model = "gpt-6.2-sol".into();
        seats[1].family = Family::Gemini;
        seats[1].model = "gemini-4-neon".into();
        let n = ready(980, &head);
        for (runtime, expected) in [(Runtime::Agy, "r2"), (Runtime::Codex, "r1")] {
            f.hosts[0].seats[1].runtime = runtime;
            let action = fx.run(f.plan(&fx.gh, &n)).await.unwrap();
            assert!(
                matches!(&action, Action::Review {to,..} if to.as_str()==expected),
                "{action:?}"
            );
        }
        f.hosts[0].seats[1].runtime = Runtime::Agy;
        let mut unpinned = f.settings.clone();
        unpinned
            .gates
            .get_mut("alpha")
            .unwrap()
            .reviewer_keys
            .clear();
        let pinned = f.settings;
        f.settings = &unpinned;
        let fallback = fx.run(f.plan(&fx.gh, &n)).await.unwrap();
        assert!(matches!(fallback, Action::Review {to,..} if to.as_str()=="r2"));
        f.settings = pinned;
        let action = fx.run(f.plan(&fx.gh, &n)).await.unwrap();
        let request = review_note(&f.settings.coord_seat, &action, &n, "");
        f.history.record(
            StreamNote::new(1, request),
            None,
            &f.pulls,
            f.settings,
            &f.hosts,
        );
        assert!(matches!(
            fx.run(f.plan(&fx.gh, &n)).await.unwrap(),
            Action::AlreadyRouted
        ));
        f.settings = &unpinned;
        let fallback = fx.run(f.plan(&fx.gh, &n)).await.unwrap();
        assert!(matches!(fallback, Action::AlreadyRouted));
    }

    #[tokio::test]
    async fn issue_class_labels_match_reviewer_capabilities_with_legacy_fallback() {
        use hgl_ai_proto::{CAP_VERSION, Complexity, Risk};

        let head = "b".repeat(40);
        for (labels, expected) in [
            (&["complexity:standard", "risk:ordinary"][..], Some("r1")),
            (&["complexity:complex", "risk:sensitive"][..], Some("r2")),
            (&["complexity:simple", "risk:low"][..], None),
            (&["complexity:complex"][..], Some("r1")),
            (&["risk:sensitive"][..], Some("r1")),
            (
                &["complexity:standard", "complexity:complex", "risk:ordinary"][..],
                Some("r1"),
            ),
            (
                &["complexity:standard", "risk:ordinary", "risk:sensitive"][..],
                Some("r1"),
            ),
        ] {
            let fx = Fixture::new(&["alpha"]);
            fx.api.set(|r| {
                for (id, name) in (1..).zip(labels) {
                    r.labels.insert(id, name.to_string());
                    r.issue(980).labels.push(id);
                }
            });
            let (mut s, mut infos) = (fx.s.clone(), Vec::new());
            let mut f = facts(
                &mut s,
                &mut infos,
                &[(7, &head, "codex/q980-fix")],
                &[(980, "codex/q980-fix")],
            );
            let capability = |seat: &str, complexity, risk| Capability {
                v: CAP_VERSION,
                seat: Seat::new(seat).unwrap(),
                role: Role::Reviewer,
                complexity: Some(complexity),
                risk: Some(risk),
                family: None,
            };
            f.capabilities = vec![
                capability("r1", Complexity::Standard, Risk::Ordinary),
                capability("r2", Complexity::Complex, Risk::Sensitive),
            ];
            let action = fx.run(f.plan(&fx.gh, &ready(980, &head))).await.unwrap();
            let calls = fx.api.calls();
            assert_eq!(calls.len(), 1, "{labels:?}");
            assert_eq!(
                calls[0].path,
                format!("repos/{}/issues/980", f.settings.full("alpha"))
            );
            match (action, expected) {
                (Action::Review { to, .. }, Some(expected)) => {
                    assert_eq!(to.as_str(), expected, "{labels:?}")
                }
                (Action::Forward { to, .. }, None) => {
                    assert_eq!(to, f.settings.controller, "{labels:?}")
                }
                (action, expected) => panic!("{action:?} for {labels:?}, expected {expected:?}"),
            }
        }
    }

    /// hgl-ai#1769: a first review carries its allowed seats for a review set; a pull request
    /// reviewed before does not. A set member keeps its set's reviewer while that reviewer is
    /// still allowed and its head has not moved.
    #[tokio::test]
    async fn a_first_review_carries_its_seats_and_a_set_member_keeps_its_reviewer() {
        let fx = Fixture::new(&["alpha"]);
        let gh = fx.gh.clone();
        fx.run(async {
        let (old, head) = ("a".repeat(40), "b".repeat(40));
        let (mut s, mut infos) = (fx.s.clone(), Vec::new());
        let mut f = facts(
            &mut s,
            &mut infos,
            &[(7, &head, "codex/q980-fix")],
            &[(980, "codex/q980-fix")],
        );
        let (r1, r2) = (Seat::new("r1").unwrap(), Seat::new("r2").unwrap());
        let n = ready(980, &head);
        let Action::Review {
            first: Some(first), ..
        } = f.plan(&gh, &n).await.unwrap()
        else {
            panic!("a first review")
        };
        assert_eq!(first.seats, [r1.clone(), r2.clone()]);
        assert_eq!(first.authors, [Family::Kimi]);
        let m = sets::Member {
            seq: 3,
            pr: 7,
            head: head.clone(),
        };
        let set = sets::review_set(&[
            &m,
            &sets::Member {
                seq: 4,
                pr: 8,
                head: old.clone(),
            },
        ]);
        let plan = sets::Plan::Review {
            to: r2.clone(),
            set: set.clone(),
        };
        let planned = f.plan(&gh, &n).await.unwrap();
        match f.set_member(&n, &m, &plan, planned) {
            Action::Review {
                to,
                stamp: Some(stamp),
                ..
            } => {
                assert_eq!(to, r2, "the set's reviewer, not the least loaded");
                assert_eq!(stamp.round, 1);
                assert_eq!(stamp.set, set);
            }
            other => panic!("{other:?}"),
        }
        // A seat the member no longer allows: it goes as a single Ready would.
        let gone = sets::Plan::Review {
            to: Seat::new("r9").unwrap(),
            set: set.clone(),
        };
        let planned = f.plan(&gh, &n).await.unwrap();
        assert!(matches!(
            f.set_member(&n, &m, &gone, planned),
            Action::Review { to, stamp: Some(stamp), .. } if to == r1 && stamp.set.is_none()
        ));
        // A full reviewer hands it to the controller.
        let planned = f.plan(&gh, &n).await.unwrap();
        assert!(matches!(
            f.set_member(&n, &m, &sets::Plan::Handoff(ReadyReason::AtCapacity), planned),
            Action::Forward { ready: Some(h), .. } if matches!(h.reason, ReadyReason::AtCapacity)
        ));
        // Reviewed before: no longer a first review.
        let key = TaskKey {
            repo: "alpha".into(),
            issue: 7,
        };
        let past = f.history.pulls.entry(key).or_default();
        past.reviews.insert((old.clone(), r1.clone()), 1);
        past.receipts.insert((old, r1), (2, Verdict::Findings));
        f.history.keep_current(&f.pulls);
        assert!(matches!(
            f.plan(&gh, &n).await.unwrap(),
            Action::Review { first: None, .. }
        ));
        })
        .await;
        // As with GitHub's unscripted runner: nothing is read from the forge.
        assert!(fx.api.calls().is_empty());
    }

    #[test]
    fn sleeping_reviewers_are_excluded() {
        let head = "b".repeat(40);
        let (mut s, mut infos) = (crate::testutil::settings(), Vec::new());
        let mut f = facts(
            &mut s,
            &mut infos,
            &[(7, &head, "codex/q980-fix")],
            &[(980, "codex/q980-fix")],
        );
        let r = Seat::new("r1").unwrap();
        assert!(f.eligible(&f.pulls[0], &r, &[Family::Gpt]));
        let mut past = PullHistory::default();
        past.earlier.insert(r.clone(), EarlierReview { seq: 1 });
        past.reviewed_heads.extend(["c".repeat(40), "d".repeat(40)]);
        assert!(Facts::escalation(&f.pulls[0], &past).is_none());
        let pool = std::slice::from_ref(&r);
        assert!(matches!(
            f.pick_reviewer(&f.pulls[0], pool, &[Family::Gpt], &past, None),
            Action::Review { to, first: None, .. } if to == r
        ));
        for p in [
            hgl_ai_proto::Power::Sleeping {
                since: 1,
                grace_until: 3,
            },
            hgl_ai_proto::Power::PresumedAsleep {
                since: 1,
                grace_until: 3,
            },
        ] {
            f.hosts[0].power = p;
            assert!(!f.eligible(&f.pulls[0], &r, &[Family::Gpt]));
            assert!(matches!(
                f.pick_reviewer(&f.pulls[0], pool, &[Family::Gpt], &past, None),
                Action::Forward {
                    ready: Some(ReadyHandoff {
                        reason: ReadyReason::PriorReviewerAsleep,
                        ..
                    }),
                    ..
                }
            ));
        }
    }

    #[tokio::test]
    async fn full_prior_neon_escalates_even_with_sol_free() {
        let fx = Fixture::new(&["alpha"]);
        let (old, head) = ("a".repeat(40), "b".repeat(40));
        let (mut s, mut infos) = (fx.s.clone(), Vec::new());
        crate::testutil::pin_reviewer(&mut s, "alpha", "r2");
        let mut f = facts(
            &mut s,
            &mut infos,
            &[
                (7, &head, "codex/q980-fix"),
                (8, &head, "other"),
                (9, &head, "next"),
            ],
            &[(980, "codex/q980-fix")],
        );
        f.trees[0].families = vec![Family::Gpt];
        let seats = &mut f.hosts[0].seats;
        seats[0].family = Family::Gpt;
        seats[0].model = "gpt-6.2-sol".into();
        seats[1].runtime = hgl_ai_proto::Runtime::Agy;
        seats[1].model = "gemini-4-neon".into();
        let neon = seats[1].seat.clone();
        let key = |issue| TaskKey {
            repo: "alpha".into(),
            issue,
        };
        for (issue, sha) in [(7, old), (8, head.clone()), (9, head.clone())] {
            f.history
                .pulls
                .entry(key(issue))
                .or_default()
                .reviews
                .insert((sha, neon.clone()), issue);
        }
        f.history.keep_current(&f.pulls);
        let n = ready(980, &head);
        let action = fx.run(f.plan(&fx.gh, &n)).await.unwrap();
        assert!(
            matches!(&action, Action::Forward {
            ready: Some(ReadyHandoff { reason: ReadyReason::PriorReviewerFull, prior: Some(prior), .. }), ..
        } if prior == &neon),
            "{action:?}"
        );
        f.history.pulls.remove(&key(7));
        let fallback = fx.run(f.plan(&fx.gh, &n)).await.unwrap();
        assert!(matches!(fallback, Action::Review {to,..} if to.as_str()=="r1"));
    }

    #[tokio::test]
    async fn reviewer_cap_counts_distinct_prs_and_keeps_the_prior_reviewer() {
        let fx = Fixture::new(&["alpha"]);
        let gh = fx.gh.clone();
        fx.run(async {
            let (old, head) = ("a".repeat(40), "b".repeat(40));
            let (mut s, mut infos) = (fx.s.clone(), Vec::new());
            let mut f = facts(
                &mut s,
                &mut infos,
                &[
                    (7, &head, "codex/q980-fix"),
                    (8, &head, "other"),
                    (9, &head, "next"),
                ],
                &[(980, "codex/q980-fix")],
            );
            let r1 = Seat::new("r1").unwrap();
            let r2 = Seat::new("r2").unwrap();
            let key = |issue| TaskKey {
                repo: "alpha".into(),
                issue,
            };
            let n = ready(980, &head);
            let history = &mut f.history.pulls;
            let first = history.entry(key(8)).or_default();
            first.reviews.insert((old.clone(), r1.clone()), 1);
            first.reviews.insert((head.clone(), r1.clone()), 2);
            history
                .entry(key(7))
                .or_default()
                .reviews
                .insert((old.clone(), r1.clone()), 3);
            f.history.keep_current(&f.pulls);
            assert_eq!(f.history.load(&r1, "alpha", 7), 1);
            assert!(
                matches!(f.plan(&gh, &n).await.unwrap(), Action::Review { to, .. } if to == r1)
            );

            // The second PR still has a review on its previous head.
            f.history
                .pulls
                .entry(key(9))
                .or_default()
                .older_pending
                .insert(r1.clone());
            assert!(matches!(
                f.plan(&gh, &n).await.unwrap(),
                Action::Forward {
                    ready: Some(ReadyHandoff {
                        pr: 7,
                        reason: ReadyReason::PriorReviewerFull,
                        ..
                    }),
                    ..
                }
            ));
            f.history.pulls.remove(&key(7));
            assert!(
                matches!(f.plan(&gh, &n).await.unwrap(), Action::Review { to, .. } if to == r2)
            );

            // The receipt releases only the matching request at the matching head.
            let first = f.history.pulls.get_mut(&key(8)).unwrap();
            first
                .receipts
                .insert((old, r1.clone()), (4, Verdict::Clean));
            assert_eq!(f.history.load(&r1, "alpha", 7), 2);
            f.history
                .pulls
                .get_mut(&key(8))
                .unwrap()
                .receipts
                .insert((head, r1.clone()), (5, Verdict::Clean));
            assert_eq!(f.history.load(&r1, "alpha", 7), 1);
        })
        .await;
        // As with GitHub's unscripted runner: nothing is read from the forge.
        assert!(fx.api.calls().is_empty());
    }

    #[test]
    fn inactive_prs_release_slots_even_with_older_requests() {
        let (old, head) = ("a".repeat(40), "b".repeat(40));
        let (mut s, mut infos) = (crate::testutil::settings(), Vec::new());
        let f = facts(&mut s, &mut infos, &[(7, &head, "branch")], &[]);
        let r1 = Seat::new("r1").unwrap();
        let key = TaskKey {
            repo: "alpha".into(),
            issue: 7,
        };
        let mut pr = f.pulls[0].pr.clone();
        for (draft, base, answered, slots) in [
            (false, "main", false, 1),
            (false, "main", true, 0),
            (true, "main", true, 0),
            (true, "main", false, 0),
            (false, "other", true, 0),
        ] {
            pr.row.draft = draft;
            pr.base = base.into();
            let mut history = History::default();
            let past = history.pulls.entry(key.clone()).or_default();
            past.reviews.insert((old.clone(), r1.clone()), 1);
            past.reviews.insert((head.clone(), r1.clone()), 2);
            if answered {
                past.receipts
                    .insert((head.clone(), r1.clone()), (3, Verdict::Clean));
            }
            history.keep_current(&[Pull { pr: &pr, issue: 7 }]);
            assert_eq!(
                history.load(&r1, "alpha", 8),
                slots,
                "{draft} {base} {answered}"
            );
            if draft || base != "main" {
                assert!(history.pulls[&key].outstanding.is_none());
            }
        }
    }

    #[test]
    fn controller_receipts_with_missing_task_fields_release_manual_review_slots() {
        let mut receipt = state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
        receipt.repo = "hgl_spec".into();
        let (mut s, mut infos) = (crate::testutil::settings(), Vec::new());
        let f = facts(&mut s, &mut infos, &[(7, &receipt.head, "branch")], &[]);
        let mut pr = f.pulls[0].pr.clone();
        pr.row.repo.clone_from(&receipt.repo);
        let pulls = [Pull { pr: &pr, issue: 7 }];
        let r1 = receipt.reviewer.clone();
        let mut request = Note::new(
            f.settings.controller.clone(),
            r1.clone(),
            Kind::Review,
            "Review",
        );
        request.repo = Some(receipt.repo.clone());
        request.issue = receipt.pr;
        request.head = Some(receipt.head.clone());
        let mut response = Note::new(
            r1.clone(),
            f.settings.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&receipt).unwrap(),
        );
        response.head.clone_from(&request.head);
        for (repo, issue, sender, recipient, head, released) in [
            (None, 0, "r1", &f.settings.controller, &receipt.head, true),
            (None, 7, "r1", &f.settings.controller, &receipt.head, true),
            (
                Some("hgl_spec"),
                0,
                "r1",
                &f.settings.controller,
                &receipt.head,
                true,
            ),
            (
                Some("alpha"),
                0,
                "r1",
                &f.settings.controller,
                &receipt.head,
                false,
            ),
            (None, 8, "r1", &f.settings.controller, &receipt.head, false),
            (None, 0, "r2", &f.settings.controller, &receipt.head, false),
            (None, 0, "r1", &f.settings.coord_seat, &receipt.head, false),
            (
                None,
                0,
                "r1",
                &f.settings.controller,
                &"b".repeat(40),
                false,
            ),
        ] {
            response.repo = repo.map(str::to_owned);
            response.issue = issue;
            response.sender = Seat::new(sender).unwrap();
            response.recipient.clone_from(recipient);
            response.head = Some(head.clone());
            let mut history = History::default();
            for (seq, note) in [(1, &request), (2, &response)] {
                note.validate().unwrap();
                history.record(
                    StreamNote::new(seq, note.clone()),
                    None,
                    &pulls,
                    f.settings,
                    &f.hosts,
                );
            }
            history.keep_current(&pulls);
            assert_eq!(history.load(&r1, "alpha", 7), usize::from(!released));
            if released {
                // A copy with a full task envelope cannot answer a renewed request.
                let mut copy = response.clone();
                copy.repo.clone_from(&request.repo);
                copy.issue = request.issue;
                for (seq, note) in [(3, request.clone()), (4, copy)] {
                    history.record(
                        StreamNote::new(seq, note),
                        None,
                        &pulls,
                        f.settings,
                        &f.hosts,
                    );
                }
                assert_eq!(history.load(&r1, "alpha", 7), 1);
            }
        }
    }

    #[tokio::test]
    async fn third_round_counts_distinct_heads_with_matching_receipts() {
        let fx = Fixture::new(&["alpha"]);
        let gh = fx.gh.clone();
        fx.run(async {
        let [first, second, current] = ["a".repeat(40), "b".repeat(40), "c".repeat(40)];
        // The current head is no merge, so no merge-only review is due.
        fx.api.set(|r| r.commit(&current, &second));
        let (mut s, mut infos) = (fx.s.clone(), Vec::new());
        let mut f = facts(
            &mut s,
            &mut infos,
            &[(7, &current, "codex/q980-fix")],
            &[(980, "codex/q980-fix")],
        );
        let r1 = Seat::new("r1").unwrap();
        let request = |head: &str| {
            let mut n = ready(7, head);
            n.kind = Kind::Review;
            n.sender = f.settings.controller.clone();
            n.recipient = r1.clone();
            n
        };
        let receipt = |head: &str, evidence: &str| {
            let mut n = ready(7, head);
            n.kind = Kind::Receipt;
            n.sender = r1.clone();
            n.body = serde_json::to_string(&ReviewReceipt {
                kind: hgl_ai_proto::ReceiptKind::Review,
                repo: "alpha".into(),
                pr: 7,
                head: head.into(),
                main: "d".repeat(40),
                review_base: None,
                reviewer: r1.clone(),
                family: Family::Claude,
                model: "test".into(),
                verdict: Verdict::Clean,
                evidence: evidence.into(),
                limitations: String::new(),
                findings: Vec::new(),
                disputes: Default::default(),
            })
            .unwrap();
            n
        };
        let events = [
            request(&first),
            receipt(&first, "first opinion"),
            request(&first),
            receipt(&first, "same head on new main"),
            receipt(&second, "before request"),
            request(&second),
            receipt(&second, "second head reviewed"),
        ];
        let n = ready(980, &current);
        for (i, note) in events.into_iter().enumerate() {
            f.history.record(
                StreamNote::new(i as u64 + 1, note),
                None,
                &f.pulls,
                f.settings,
                &f.hosts,
            );
            if i < 6 {
                assert!(
                    matches!(f.plan(&gh, &n).await.unwrap(), Action::Review { .. }),
                    "event {i}"
                );
            }
        }
        f.history.keep_current(&f.pulls);
        let Action::Forward {
            to,
            ready: Some(handoff),
        } = f.plan(&gh, &n).await.unwrap()
        else {
            panic!("the third round must go to the controller");
        };
        assert_eq!(to, f.settings.controller);
        assert_eq!(handoff.pr, 7);
        assert!(matches!(handoff.reason, ReadyReason::ReviewedTwice));
        assert_eq!(handoff.round, Some(3));
        assert_eq!(handoff.prior.as_ref(), Some(&r1));
        let note = forward_ready(&to, &StreamNote::new(8, n), Some(&handoff));
        assert!(note.body.starts_with("[coord] Escalated to controller:"));
        let recovered = ReadyHandoff::from_header(&note, 7).unwrap();
        assert_eq!(
            ready_forward_line(&note, Some(&recovered)).unwrap(),
            format!(
                "alpha#7 at {current} → forwarded to controller (repeat review escalation; round 3; prior reviewer r1)"
            )
        );

        let merge = "e".repeat(40);
        let mut merge_request = request(&merge);
        merge_request.sender = f.settings.coord_seat.clone();
        merge_request.body =
            "[coord] Review: alpha#7\n\nReview only the merge of main since the prior head.".into();
        for (seq, note) in [(8, merge_request), (9, receipt(&merge, "merge delta"))] {
            f.history.record(
                StreamNote::new(seq, note),
                None,
                &f.pulls,
                f.settings,
                &f.hosts,
            );
        }
        let past = f.history.pulls.get(&TaskKey {
            repo: "alpha".into(),
            issue: 7,
        });
        assert!(!past.unwrap().reviewed_heads.contains(&merge));
        assert_eq!(
            past.unwrap()
                .handoff(7, &current, ReadyReason::ReviewedTwice)
                .round,
            Some(3)
        );

        let train_merge = "f".repeat(40);
        let mut train_request = request(&train_merge);
        train_request.body =
            "[claude] Review: alpha#7\n\nReview only the merge and its resolution since the prior head.".into();
        for (seq, note) in [
            (10, train_request),
            (11, receipt(&train_merge, "controller merge delta")),
        ] {
            f.history.record(
                StreamNote::new(seq, note),
                None,
                &f.pulls,
                f.settings,
                &f.hosts,
            );
        }
        let past = f.history.pulls.get(&TaskKey {
            repo: "alpha".into(),
            issue: 7,
        });
        assert!(!past.unwrap().reviewed_heads.contains(&train_merge));
        assert_eq!(
            past.unwrap()
                .handoff(7, &current, ReadyReason::ReviewedTwice)
                .round,
            Some(3)
        );
        })
        .await;
    }

    #[test]
    fn consecutive_merge_heads_do_not_inflate_the_rework_round() {
        let mut past = PullHistory::default();
        past.reviewed_heads.extend([
            "a".repeat(40),
            "b".repeat(40),
            "c".repeat(40),
            "d".repeat(40),
        ]);
        past.merge_reviews.extend(["c".repeat(40), "d".repeat(40)]);
        assert_eq!(
            past.handoff(7, &"e".repeat(40), ReadyReason::ReviewedTwice)
                .round,
            Some(3)
        );
    }

    #[tokio::test]
    async fn consecutive_main_merges_route_as_one_merge_delta() {
        for merge_only in [true, false] {
            let fx = Fixture::new(&["alpha"]);
            let prior = "a".repeat(40);
            let intermediate = "b".repeat(40);
            let tip = "c".repeat(40);
            let old_main = "d".repeat(40);
            let main = "e".repeat(40);
            fx.api.set(|r| {
                r.main = main.clone();
                r.parents
                    .insert(tip.clone(), vec![intermediate.clone(), main.clone()]);
                r.parents
                    .insert(intermediate.clone(), vec![prior.clone(), old_main.clone()]);
                // Ahead: the earlier main is on main. Diverged: both sides of one root.
                let root = "0".repeat(40);
                r.commit(&prior, &root);
                if merge_only {
                    r.commit(&main, &old_main);
                    r.commit(&old_main, &root);
                } else {
                    r.commit(&main, &root);
                    r.commit(&old_main, &root);
                }
            });
            let (mut s, mut infos) = (fx.s.clone(), Vec::new());
            let mut f = facts(
                &mut s,
                &mut infos,
                &[(7, &tip, "codex/q980-fix")],
                &[(980, "codex/q980-fix")],
            );
            let reviewer = Seat::new("r1").unwrap();
            let past = f
                .history
                .pulls
                .entry(TaskKey {
                    repo: "alpha".into(),
                    issue: 7,
                })
                .or_default();
            past.reviewed_heads.extend([prior.clone(), "9".repeat(40)]);
            past.prior_clean = Some((reviewer.clone(), prior.clone(), None));
            past.earlier
                .insert(reviewer.clone(), EarlierReview { seq: 1 });
            let action = fx.run(f.plan(&fx.gh, &ready(980, &tip))).await.unwrap();
            // The ancestry of the earlier main was asked of the forge.
            assert!(
                fx.api.calls().iter().any(|c| c
                    .url
                    .contains(&format!("commits?sha={old_main}&not={main}"))),
                "{:?}",
                fx.api.calls().iter().map(|c| &c.url).collect::<Vec<_>>()
            );
            if merge_only {
                assert!(matches!(
                    action,
                    Action::MergeReview { pr: 7, to, prior: p, merge_base, .. }
                        if to == reviewer && p == prior && merge_base == main
                ));
            } else {
                assert!(matches!(
                    action,
                    Action::Forward {
                        ready: Some(ReadyHandoff {
                            reason: ReadyReason::ReviewedTwice,
                            ..
                        }),
                        ..
                    }
                ));
            }
        }
    }

    #[tokio::test]
    async fn risk_high_ready_is_forwarded_at_the_matching_head() {
        let fx = Fixture::new(&["alpha"]);
        let gh = fx.gh.clone();
        fx.run(async {
        let head = "a".repeat(40);
        let (mut s, mut infos) = (fx.s.clone(), Vec::new());
        let mut flagged;
        let mut f = facts(
            &mut s,
            &mut infos,
            &[(7, &head, "codex/q980-fix")],
            &[(980, "codex/q980-fix")],
        );
        flagged = f.pulls[0].pr.clone();
        flagged.risk_high = true;
        f.pulls[0].pr = &flagged;
        assert!(
            matches!(f.plan(&gh, &ready(980, &head)).await.unwrap(), Action::Forward { to, .. } if to == f.settings.controller)
        );
        assert!(matches!(
            f.plan(&gh, &ready(980, &"b".repeat(40))).await.unwrap(),
            Action::Superseded { pr: 7, .. }
        ));
        })
        .await;
        // As with GitHub's unscripted runner: nothing is read from the forge.
        assert!(fx.api.calls().is_empty());
    }

    /// hgl-ai#219 r6: a seat holding the tree of an old pull request sends a `ready` for
    /// another task whose pull request the batch does not have yet.
    #[tokio::test]
    async fn superseded_ready_must_name_the_pull_requests_task() {
        let fx = Fixture::new(&["alpha"]);
        let gh = fx.gh.clone();
        fx.run(async {
            let (old, new) = ("a".repeat(40), "b".repeat(40));
            let (mut s, mut infos) = (fx.s.clone(), Vec::new());
            let f = facts(
                &mut s,
                &mut infos,
                &[(7, &new, "codex/q980-fix")],
                &[(980, "codex/q980-fix"), (999, "codex/q999-next")],
            );
            assert!(matches!(
                f.plan(&gh, &ready(999, &"c".repeat(40))).await.unwrap(),
                Action::Forward { to, .. } if to.as_str() == "controller"
            ));
            // The task, or the pull request's number, named: superseded on its branch.
            for issue in [980, 7] {
                assert!(matches!(
                    f.plan(&gh, &ready(issue, &old)).await.unwrap(),
                    Action::Superseded { pr: 7, branch: Some(b), .. } if b == "codex/q980-fix"
                ));
            }
        })
        .await;
        // As with GitHub's unscripted runner: nothing is read from the forge.
        assert!(fx.api.calls().is_empty());
    }

    /// hgl-ai#3233: a task holds several pull requests, and a tree records one branch.
    /// A `ready` at the present head of one is not the other's old head.
    #[tokio::test]
    async fn a_ready_at_a_present_head_is_never_superseded() {
        let fx = Fixture::new(&["alpha"]);
        let gh = fx.gh.clone();
        fx.run(async {
            let (first, second) = ("a".repeat(40), "b".repeat(40));
            let (mut s, mut infos) = (fx.s.clone(), Vec::new());
            let f = facts(
                &mut s,
                &mut infos,
                &[
                    (7, &first, "codex/q980-first"),
                    (8, &second, "codex/q999-second"),
                ],
                &[(980, "codex/q980-first")],
            );
            assert!(matches!(
                f.plan(&gh, &ready(980, &second)).await.unwrap(),
                Action::Forward { to, .. } if to == f.settings.controller
            ));
        })
        .await;
    }

    /// hgl-ai#3233: a sendback names the task, which may hold several pull requests;
    /// only the one at its head was sent back.
    #[test]
    fn a_sendback_by_task_is_recorded_on_the_pull_request_at_its_head() {
        let fx = Fixture::new(&["alpha"]);
        let (first, second) = ("a".repeat(40), "b".repeat(40));
        let (mut s, mut infos) = (fx.s.clone(), Vec::new());
        let mut f = facts(
            &mut s,
            &mut infos,
            &[
                (7, &first, "codex/q980-first"),
                (8, &second, "codex/q980-second"),
            ],
            &[(980, "codex/q980-first")],
        );
        let mut sendback = ready(980, &second);
        sendback.kind = Kind::Sendback;
        sendback.sender = f.settings.controller.clone();
        let item = StreamNote::new(1, sendback);
        f.history.record(item, None, &f.pulls, f.settings, &[]);
        let sent_back: Vec<_> = f.history.pulls.keys().map(|key| key.issue).collect();
        assert_eq!(sent_back, [8]);
    }

    /// hgl-ai#219 r6: r2's second opinion, answered after r1's review was requested,
    /// must not hide r1's review still out at the previous head.
    #[test]
    fn forwarded_from_reads_only_a_routed_input_sequence() {
        assert_eq!(forwarded_from(Some("coord-routing-39")), Some(39));
        for id in ["coord-routing-digest-41", "coord-routing-", "39", "note-39"] {
            assert_eq!(forwarded_from(Some(id)), None, "{id}");
        }
        assert_eq!(forwarded_from(None), None);
    }

    #[tokio::test]
    async fn retarget_picks_the_review_still_out_at_the_previous_head() {
        let fx = Fixture::new(&["alpha"]);
        let gh = fx.gh.clone();
        fx.run(async {
            let (old, new) = ("a".repeat(40), "b".repeat(40));
            // The new head is no merge, so no merge-only review is due.
            fx.api.set(|r| r.commit(&new, &old));
            let (mut s, mut infos) = (fx.s.clone(), Vec::new());
            let mut f = facts(
                &mut s,
                &mut infos,
                &[(7, &new, "codex/q980-fix")],
                &[(980, "codex/q980-fix")],
            );
            let (r1, r2) = (Seat::new("r1").unwrap(), Seat::new("r2").unwrap());
            let key = TaskKey {
                repo: "alpha".into(),
                issue: 7,
            };
            let past = f.history.pulls.entry(key.clone()).or_default();
            past.reviews.insert((old.clone(), r1.clone()), 10);
            past.reviews.insert((old.clone(), r2.clone()), 11);
            past.receipts
                .insert((old.clone(), r2.clone()), (12, Verdict::Clean));
            f.history.keep_current(&f.pulls);
            assert_eq!(
                f.history.pulls[&key].outstanding,
                Some((r1.clone(), old.clone()))
            );
            match f.plan(&gh, &ready(980, &new)).await.unwrap() {
                Action::Review {
                    pr: 7,
                    to,
                    retargets,
                    ..
                } => {
                    assert_eq!(to, r1);
                    assert_eq!(retargets, Some((r1, old)));
                }
                other => panic!("{other:?}"),
            }
        })
        .await;
    }

    /// hgl-ai#1798: the pool's request carries the round, the earlier head and the findings
    /// for every repository, from the same history `hgl-ai note send --kind review` reads.
    #[tokio::test]
    async fn the_pools_request_carries_the_round_the_earlier_head_and_the_findings() {
        let fx = Fixture::new(&["alpha"]);
        let gh = fx.gh.clone();
        fx.run(async {
            let (old, head) = ("a".repeat(40), "b".repeat(40));
            let (mut s, mut infos) = (fx.s.clone(), Vec::new());
            let mut f = facts(
                &mut s,
                &mut infos,
                &[(7, &head, "codex/q980-fix")],
                &[(980, "codex/q980-fix")],
            );
            let (r1, r2) = (Seat::new("r1").unwrap(), Seat::new("r2").unwrap());
            let n = ready(980, &head);
            let key = TaskKey {
                repo: "alpha".into(),
                issue: 7,
            };
            let plan = |stamp: Option<Box<hgl_ai_proto::ReviewStamp>>| match stamp {
                Some(stamp) => *stamp,
                None => panic!("the request has no stamp"),
            };
            // Nobody has reviewed: round 1, nothing earlier.
            let Action::Review { stamp, .. } = f.plan(&gh, &n).await.unwrap() else {
                panic!("a review");
            };
            let first = plan(stamp);
            assert_eq!(
                (first.round, first.earlier, first.findings.len()),
                (1, None, 0)
            );

            // r1's findings at `old`, then the sendback: r1 again is round 2 with them.
            let body = serde_json::json!({
                "repo": "alpha", "pr": 7, "head": old, "main": "9".repeat(40),
                "reviewer": "r1", "family": "claude", "model": "m", "verdict": "findings",
                "evidence": "src/x.rs:4 P2 leaks", "limitations": "unit",
            })
            .to_string();
            let mut receipt = Note::new(
                r1.clone(),
                f.settings.controller.clone(),
                Kind::Receipt,
                body,
            );
            receipt.repo = Some("alpha".into());
            receipt.issue = 7;
            receipt.head = Some(old.clone());
            f.history
                .stamps
                .record(&StreamNote::new(41, receipt), None, f.settings, &f.hosts);
            f.history
                .pulls
                .entry(key.clone())
                .or_default()
                .earlier
                .insert(r1.clone(), EarlierReview { seq: 41 });
            let action = f.plan(&gh, &n).await.unwrap();
            let Action::Review { to, stamp, .. } = &action else {
                panic!("a review: {action:?}");
            };
            assert_eq!(to, &r1);
            let stamp = plan(stamp.clone());
            assert_eq!((stamp.round, stamp.earlier.as_ref()), (2, Some(&old)));
            assert_eq!(stamp.findings.len(), 1);
            assert_eq!(stamp.findings[0].seq, 41);
            let note = review_note(&f.settings.coord_seat, &action, &n, "https://x/pulls/7");
            assert_eq!(note.review.as_ref(), Some(&stamp));
            note.validate().unwrap();
            assert!(
                note.body
                    .contains(&format!("Round 2. Earlier reviewed head: {old}.\n")),
                "{}",
                note.body
            );
            // Restart: the planned action is the outbox's entry, and sends the same note again;
            // an entry written before stamps (with `earlier`, without `stamp`) still reads.
            let kept: Action =
                serde_json::from_str(&serde_json::to_string(&action).unwrap()).unwrap();
            let again = review_note(&f.settings.coord_seat, &kept, &n, "https://x/pulls/7");
            assert_eq!(
                (again.review.as_ref(), &again.body),
                (Some(&stamp), &note.body)
            );
            let mut old_entry = serde_json::to_value(&action).unwrap();
            let review = old_entry["Review"].as_object_mut().unwrap();
            review.remove("stamp");
            review.insert("earlier".into(), serde_json::json!(old));
            let legacy: Action = serde_json::from_value(old_entry).unwrap();
            assert!(matches!(legacy, Action::Review { stamp: None, .. }));
            // A reviewer new to the pull request is in round 1 whenever it is asked.
            let joiner = f.history.stamps.stamp(&key, &r2, &head, "l");
            assert_eq!((joiner.round, joiner.earlier), (1, None));
        })
        .await;
        // As with GitHub's unscripted runner: nothing is read from the forge.
        assert!(fx.api.calls().is_empty());
    }

    #[test]
    fn the_earlier_review_is_kept_the_same_for_every_repository() {
        let head = "a".repeat(40);
        let old = "b".repeat(40);
        let seat = Seat::new("r1").unwrap();
        for (repo, verdict, sendback) in [
            ("hgl-ai", Verdict::Findings, true),
            ("hgl-ai", Verdict::Findings, false),
            ("hgl-ai", Verdict::Clean, true),
            ("example", Verdict::Findings, true),
        ] {
            let key = TaskKey {
                repo: repo.into(),
                issue: 7,
            };
            let (infos, _, _) = crate::table::parse_batch(
                &serde_json::json!({"data": {
                    "rateLimit": {"remaining": 1000},
                    "r0": {"pullRequests": {"nodes": [
                        {"number": 7, "headRefOid": head, "baseRefName": "main"}
                    ]}}
                }}),
                std::slice::from_ref(&key.repo),
                "bot",
                &[],
                "owner",
                "",
            )
            .unwrap();
            let mut history = History::default();
            let past = history.pulls.entry(key.clone()).or_default();
            past.reviews.insert((old.clone(), seat.clone()), 0);
            past.reviews.insert(("c".repeat(40), seat.clone()), 0);
            past.receipts
                .insert((old.clone(), seat.clone()), (1, verdict));
            if sendback {
                past.sendbacks.insert(old.clone());
            }
            history.keep_current(&[Pull {
                pr: &infos[0],
                issue: 7,
            }]);
            assert_eq!(history.load(&seat, repo, 0), 1);
            let past = &history.pulls[&key];
            assert!(past.reviews.is_empty() && past.receipts.is_empty());
            assert_eq!(past.earlier[&seat].seq, 1);
        }
    }

    #[test]
    fn protected_builder_and_build_recovery_subjects_are_skipped_by_review_routing() {
        let controller = Seat::new("claude").unwrap();
        let coord = Seat::new("coord").unwrap();
        let mut cfg = hgl_ai_config::Config::new("test");
        cfg.github.owner = "owner".into();
        cfg.github.controller = controller.to_string();
        cfg.github.coord_seat = coord.to_string();
        let settings = Settings::from_config(&cfg).unwrap();
        let head = "a".repeat(40);

        let mut builder_receipt = Note::new(
            Seat::new("builder-lab1").unwrap(),
            controller.clone(),
            Kind::Receipt,
            r#"{"v":1,"id":"20261207-120000-abcdef","status":"pass"}"#,
        );
        builder_receipt.repo = Some("hgl-ai".into());
        builder_receipt.issue = 7;
        builder_receipt.head = Some(head.clone());

        let mut refusal_alert = Note::new(
            Seat::new("builder-lab1").unwrap(),
            controller.clone(),
            Kind::Note,
            "[builder] refused build job",
        );
        refusal_alert.repo = Some("hgl-ai".into());
        refusal_alert.issue = 7;

        let mut recovery_notice = Note::new(
            coord,
            controller.clone(),
            Kind::Receipt,
            r#"{"recovery":"expired","v":1}"#,
        );
        recovery_notice.repo = Some("hgl-ai".into());
        recovery_notice.issue = 7;
        recovery_notice.head = Some(head);

        let items = [
            StreamNote::with_meta(
                10,
                controller.builder_subject(),
                Some("build-receipt-1-claude".into()),
                builder_receipt,
            ),
            StreamNote::with_meta(11, controller.builder_subject(), None, refusal_alert),
            StreamNote::with_meta(
                12,
                controller.build_recovery_subject(),
                Some("build-expired-1-claude".into()),
                recovery_notice,
            ),
        ];
        let mut history = History::default();
        for item in &items {
            assert!(
                check_incoming_receipt(&settings, item).is_ok(),
                "protected build note on {} must not be rejected as a malformed review receipt",
                item.subject
            );
            history.record(item.clone(), item.msg_id.as_deref(), &[], &settings, &[]);
        }
        assert!(history.pulls.is_empty());
    }
}
