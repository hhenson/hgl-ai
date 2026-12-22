//! `land check REPO PR [HEAD]` (hgl-ai#1761): the Land prerequisites at one exact head, as
//! code on the forge. It reads the forge, Git and the hub and writes nothing: no note, no
//! build request, no label. Each prerequisite is `holds`, `missing` or `fails` with the
//! record it read. An unreadable record is `missing`, never `holds`.
//!
//! [`judge`] and [`report`] decide over [`Facts`] alone, so the decision is tested on
//! recorded pull requests; [`check`] gathers the facts.

use std::collections::{BTreeMap, BTreeSet};

use futures::StreamExt as _;
use hgl_ai_bus::{Bus, StreamNote};
use hgl_ai_proto::dispatch_hold::{self, Holds};
use hgl_ai_proto::{
    Family, HostRecord, Note, ReceiptKind, Role, Seat, Verdict, check_head, repo_key,
};
use regex::Regex;
use serde::Serialize;

use super::queue::{self, LandAsk};
use crate::builds::{LandingTrees, Requests, VerdictState};
use crate::forge::{ChangedPath, CheckRun, Forge, LandPull};
use crate::gate::order::Preference;
use crate::gate::signoff::{self, SignoffNeed};
use crate::gate::{RECEIPT_CARRY_REPO, carry, generated, owner_questions, policy, stack};
use crate::land::history::{self, Prediction};
use crate::tier::{self, LandingTier};
use crate::{Error, Result, Settings};

/// The prerequisites, in the order of hgl-ai#1761.
pub const NAMES: [&str; 9] = [
    "pull request",
    "receipt",
    "sign-off",
    "findings",
    "gate",
    "merges",
    "holds",
    "land ask",
    "batch",
];

/// Labels that stop a landing besides the repository's owner question labels.
const BLOCK_LABELS: [&str; 2] = ["hold", "freeze"];

/// A forge list page this long may be cut short by the forge's page size (the fleet's
/// `gh` stand-in follows no next page): the batch check is then `missing`.
const OPEN_LIST_PAGE: usize = 30;

const PAGE: usize = 1000;

/// Peers of a Land check read at once (hgl-ai#2275).
const PEER_READS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Holds,
    Missing,
    Fails,
}

impl Status {
    pub fn word(self) -> &'static str {
        match self {
            Status::Holds => "holds",
            Status::Missing => "missing",
            Status::Fails => "fails",
        }
    }
}

/// One prerequisite: its number, name, status and the record it read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Line {
    pub item: u8,
    pub name: &'static str,
    pub status: Status,
    pub record: String,
}

impl Line {
    fn new(item: u8, status: Status, record: impl AsRef<str>) -> Line {
        Line {
            item,
            name: NAMES[usize::from(item) - 1],
            status,
            record: super::status_line(record.as_ref()),
        }
    }

    pub fn text(&self) -> String {
        format!(
            "{}. {}: {} ({})",
            self.item,
            self.name,
            self.status.word(),
            self.record
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// All hold: exit 0.
    Ready,
    /// Something is missing, including a required batch: exit 3.
    NotReady,
    /// Something fails: exit 1.
    Fails,
}

impl Outcome {
    pub fn exit_code(self) -> i32 {
        match self {
            Outcome::Ready => 0,
            Outcome::NotReady => 3,
            Outcome::Fails => 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    pub repo: String,
    pub pr: u64,
    /// The full head judged; `None` when neither given nor read.
    pub head: Option<String>,
    pub main: Option<String>,
    pub outcome: Outcome,
    /// The first line: what decided the outcome.
    pub summary: String,
    /// Other pull requests of the repository that pass 1 to 7.
    pub ready_too: Vec<u64>,
    pub lines: Vec<Line>,
    /// One fact record for each original at the head, and the carried source
    /// item 2 selected (hgl-ai#2588). Recorded text is bounded and redacted.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub receipts: Vec<hgl_ai_proto::review_facts::Receipt>,
    /// Each clean original at the head item 2 takes no credit from, and why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<RefusedOriginal>,
    #[serde(skip)]
    sol: Option<policy::SolApproval>,
    #[serde(skip)]
    pub(super) owner_review: Option<[u8; 32]>,
}

impl Report {
    /// The delegated path already has an ask (item 8). Require the same
    /// seven checks as the batch rule and the batch decision itself.
    pub(super) fn ready_for_ask(&self) -> bool {
        self.lines.len() == NAMES.len()
            && ready_items(&self.lines, true)
            && self.lines[8].status == Status::Holds
    }

    pub fn text(&self) -> String {
        let mut out = self.summary.clone();
        for line in &self.lines {
            out.push('\n');
            out.push_str(&line.text());
        }
        out
    }
}

/// A typed review receipt, as the gate reads it (PROTO-19), with its stream sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Review {
    pub seq: u64,
    pub reviewer: String,
    pub family: Family,
    pub head: String,
    pub clean: bool,
    pub model: String,
    pub waiver_reason: Option<String>,
    pub review_base: Option<String>,
}

/// A typed review receipt the stamp and live seat check refuses, with its
/// recorded verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refused {
    pub seq: u64,
    pub reviewer: String,
    pub family: Family,
    pub model: String,
    pub head: String,
    pub clean: bool,
    pub review_base: Option<String>,
    /// A routing copy, not the original delivery.
    pub forwarded: bool,
    pub why: &'static str,
}

impl Refused {
    /// The original as recorded, for its fact record.
    fn review(&self) -> Review {
        Review {
            seq: self.seq,
            reviewer: self.reviewer.clone(),
            family: self.family,
            head: self.head.clone(),
            clean: self.clean,
            model: self.model.clone(),
            waiver_reason: None,
            review_base: self.review_base.clone(),
        }
    }
}

/// An architect's sign-off: a typed `signoff` receipt, or a note whose first line is
/// `Signoff: REPO#PR`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Signed {
    /// Only a bound architect receipt can carry to a different head.
    pub typed: bool,
    pub seq: u64,
    pub seat: String,
    pub family: Family,
    pub head: String,
}

/// An architect's note whose first line is `Findings:`, `Signoff withheld:` or
/// `Sign-off withheld:`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Objection {
    pub seq: u64,
    pub seat: String,
    pub head: String,
}

/// What the controller's notes hold for one pull request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Evidence {
    /// Unparseable review records must not turn an older clean into free capacity.
    pub unread: Vec<Option<String>>,
    pub reviews: Vec<Review>,
    /// Review receipts the stamp and live seat check refuses. Item 2 names
    /// the clean ones; they decide nothing, so the owner dispatch digest
    /// leaves them out.
    #[serde(skip)]
    pub refused: Vec<Refused>,
    /// Later eligible deliveries of a source already in `reviews`. Like
    /// the gate, they decide nothing (hgl-ai#2588); item 2 names a copy
    /// that does not match its original.
    #[serde(skip)]
    pub copies: Vec<Review>,
    pub signoffs: Vec<Signed>,
    pub objections: Vec<Objection>,
}

impl Evidence {
    pub(crate) fn clean_at_head<'a>(
        &'a self,
        head: &'a str,
    ) -> impl Iterator<Item = (u64, &'a str)> {
        self.reviews
            .iter()
            .filter(move |r| r.clean && r.head == head)
            .map(|r| (r.seq, r.reviewer.as_str()))
    }
}

/// The seats the live hosts serve: each seat's role and family records.
#[derive(Debug, Clone, Default)]
pub struct Seats {
    records: BTreeMap<String, Vec<(Role, Family)>>,
    models: BTreeMap<String, Vec<String>>,
}

impl Seats {
    pub fn from_hosts(hosts: &[HostRecord]) -> Seats {
        let mut seats = Seats::default();
        for record in hosts.iter().flat_map(|h| &h.seats) {
            seats.insert(record.seat.as_str(), record.role, record.family);
            seats
                .models
                .entry(record.seat.to_string())
                .or_default()
                .push(record.model.clone());
        }
        seats
    }

    pub fn insert(&mut self, seat: &str, role: Role, family: Family) {
        self.records
            .entry(seat.to_owned())
            .or_default()
            .push((role, family));
    }

    /// As the gate's seat identity check: `None` when no live host serves the seat.
    fn matches(&self, seat: &str, role: Role, family: Family) -> Option<bool> {
        let records = self.records.get(seat).filter(|r| !r.is_empty())?;
        Some(records.iter().all(|r| *r == (role, family)))
    }

    /// Only an authenticated stamp can establish a clean review independently
    /// of the live advertisement. A finding can only block a landing.
    pub(crate) fn accepts_review(
        &self,
        item: &StreamNote,
        r: &hgl_ai_proto::ReviewReceipt,
    ) -> bool {
        self.review_identity(&item.note, r, item.signed_sender())
    }

    /// Why [`Self::accepts_review`] refuses the receipt, or `None`.
    pub(crate) fn review_refusal(
        &self,
        item: &StreamNote,
        r: &hgl_ai_proto::ReviewReceipt,
    ) -> Option<&'static str> {
        self.identity_refusal(&item.note, r, item.signed_sender())
    }

    /// Check the recorded identity without assuming the live model is unchanged.
    pub(crate) fn review_stamp_matches(
        note: &hgl_ai_proto::Note,
        r: &hgl_ai_proto::ReviewReceipt,
    ) -> bool {
        r.kind == ReceiptKind::Review
            && note
                .receipt_identity
                .as_ref()
                .is_none_or(|(role, family, model)| {
                    *role == Role::Reviewer && family == r.family.as_str() && model == &r.model
                })
    }

    fn review_identity(
        &self,
        note: &hgl_ai_proto::Note,
        r: &hgl_ai_proto::ReviewReceipt,
        signed_sender: bool,
    ) -> bool {
        self.identity_refusal(note, r, signed_sender).is_none()
    }

    /// The stamp and live seat check, the same for every family and model
    /// (hgl-ai#2588): no model name changes it.
    fn identity_refusal(
        &self,
        note: &hgl_ai_proto::Note,
        r: &hgl_ai_proto::ReviewReceipt,
        signed_sender: bool,
    ) -> Option<&'static str> {
        if !Self::review_stamp_matches(note, r) {
            return Some("the stamp does not match the receipt role, family and model");
        }
        if note.receipt_identity.is_some() && signed_sender {
            return None;
        }
        // Ordinary intake and legacy receipts cannot establish the historic
        // role after reassignment. Keep the bound objection until a later
        // eligible review answers it, without granting approval authority.
        if r.verdict == Verdict::Findings {
            return None;
        }
        // A legacy receipt has no stamp: only a conflicting live record refuses it.
        if note.receipt_identity.is_none() {
            return (self.matches(r.reviewer.as_str(), Role::Reviewer, r.family) == Some(false))
                .then_some("the live seat record is not a reviewer of the receipt family");
        }
        (!self.live_reviewer(r))
            .then_some("no live seat record of a reviewer of the receipt family and model")
    }

    pub(crate) fn live_reviewer(&self, r: &hgl_ai_proto::ReviewReceipt) -> bool {
        let seat = r.reviewer.as_str();
        self.matches(seat, Role::Reviewer, r.family) == Some(true)
            && self
                .models
                .get(seat)
                .is_some_and(|ms| ms.iter().all(|m| m == &r.model))
    }

    /// The seat's family when every record of it is an architect of one family.
    fn architect(&self, seat: &str) -> Option<Family> {
        let records = self.records.get(seat)?;
        let (_, family) = *records.first()?;
        records
            .iter()
            .all(|r| *r == (Role::Architect, family))
            .then_some(family)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plain {
    Signoff,
    Objection,
}

fn token(word: &str) -> &str {
    word.trim_matches([',', ';', '.', ':', '(', ')', '[', ']', '`', '*'])
}

fn pull_ref(word: &str) -> Option<(String, u64)> {
    let (repo, pr) = token(word).rsplit_once('#')?;
    let pr = pr.parse().ok().filter(|pr| *pr > 0)?;
    let repo = repo_key(repo);
    hgl_ai_proto::build::check_repo(&repo).ok()?;
    Some((repo, pr))
}

/// A plain sign-off or objection, from its first line only: the word, then `REPO#PR`, then
/// the head from the note's head field or the first full head after the reference. Both
/// given and different: neither is trusted.
fn plain(note: &Note) -> Option<(Plain, String, u64, String)> {
    let mut rest = note.body.trim_start().lines().next()?.trim();
    // An optional `[runtime]` and `(role, model)` before the word.
    if let Some(after) = rest.strip_prefix('[') {
        rest = after.split_once(']')?.1.trim_start();
    }
    if let Some(after) = rest.strip_prefix('(') {
        rest = after.split_once(')')?.1.trim_start();
    }
    let (kind, rest) = if let Some(r) = rest.strip_prefix("Signoff:") {
        (Plain::Signoff, r)
    } else {
        let r = ["Findings:", "Signoff withheld:", "Sign-off withheld:"]
            .iter()
            .find_map(|word| rest.strip_prefix(word))?;
        (Plain::Objection, r)
    };
    let words: Vec<&str> = rest.split_whitespace().map(token).collect();
    let (at, repo, pr) = words
        .iter()
        .enumerate()
        .find_map(|(i, w)| pull_ref(w).map(|(repo, pr)| (i, repo, pr)))?;
    let in_line = words[at + 1..]
        .iter()
        .copied()
        .find(|w| check_head(w).is_ok());
    let field = note.head.as_deref().filter(|h| check_head(h).is_ok());
    let head = match (field, in_line) {
        (Some(f), Some(l)) if !f.eq_ignore_ascii_case(l) => return None,
        (Some(h), _) | (None, Some(h)) => h,
        (None, None) => return None,
    };
    if note.repo.as_deref().is_some_and(|r| repo_key(r) != repo) {
        return None;
    }
    Some((kind, repo, pr, head.to_ascii_lowercase()))
}

/// Fold the notes to the controller (and the coordinator) into each pull request's
/// [`Evidence`]. Typed receipts bind as the gate binds them; a plain sign-off or objection
/// counts only from a seat every live record of which is an architect.
pub fn evidence(
    notes: impl IntoIterator<Item = StreamNote>,
    owner: &str,
    controller: &Seat,
    seats: &Seats,
) -> BTreeMap<(String, u64), Evidence> {
    scoped_evidence(notes, owner, controller, seats, None)
}

fn scoped_evidence(
    notes: impl IntoIterator<Item = impl std::borrow::Borrow<StreamNote>>,
    owner: &str,
    controller: &Seat,
    seats: &Seats,
    exact: Option<&super::owner::Target>,
) -> BTreeMap<(String, u64), Evidence> {
    let mut out: BTreeMap<(String, u64), Evidence> = BTreeMap::new();
    // As the gate (hgl-ai#2588): the first bound original delivery of a
    // source, whatever pull request it names and eligible or not, claims
    // it. A routing copy, or a later delivery, is a copy: it never replaces
    // a refused original and decides nothing.
    let mut sources = BTreeSet::new();
    for item in notes {
        let item = std::borrow::Borrow::borrow(&item);
        let seq = item.seq;
        let note = &item.note;
        if let Some(r) = crate::gate::bound_receipt(owner, note, note.recipient == *controller) {
            let first = r.kind != ReceiptKind::Review
                || (crate::state::forwarded_from(item.msg_id.as_deref()).is_none()
                    && sources.insert(seq));
            // We read both review inboxes. Only the original clean review
            // can establish the exact pair for an owner request. A forwarded
            // copy cannot replace an expired or differently based original.
            // Sign-offs retain their own head and verified carry rules.
            if let Some(t) = exact
                && r.kind == ReceiptKind::Review
                && r.pr == t.pr
                && repo_key(&r.repo) == t.repo
                && r.verdict == Verdict::Clean
                && (r.head != t.head
                    || r.main != t.main
                    || crate::state::forwarded_from(item.msg_id.as_deref()).is_some())
            {
                // The original at the target head keeps its record and this
                // refusal, apart from the eligible reviews and the digest; a
                // copy of it never stands in (hgl-ai#2588).
                if first && r.head.eq_ignore_ascii_case(&t.head) {
                    out.entry((repo_key(&r.repo), r.pr))
                        .or_default()
                        .refused
                        .push(Refused {
                            seq,
                            reviewer: r.reviewer.to_string(),
                            family: r.family,
                            model: r.model,
                            head: r.head.to_ascii_lowercase(),
                            clean: true,
                            review_base: r.review_base.map(|b| b.to_ascii_lowercase()),
                            forwarded: false,
                            why: "the owner request needs a review of its exact head and main",
                        });
                }
                continue;
            }
            let entry = out.entry((repo_key(&r.repo), r.pr)).or_default();
            let head = r.head.to_ascii_lowercase();
            match r.kind {
                ReceiptKind::Review if let Some(why) = seats.review_refusal(item, &r) => {
                    entry.refused.push(Refused {
                        seq: crate::state::review_sequence(seq, item.msg_id.as_deref()),
                        reviewer: r.reviewer.to_string(),
                        family: r.family,
                        model: r.model,
                        head,
                        clean: r.verdict == Verdict::Clean,
                        review_base: r.review_base.map(|b| b.to_ascii_lowercase()),
                        forwarded: crate::state::forwarded_from(item.msg_id.as_deref()).is_some(),
                        why,
                    });
                }
                ReceiptKind::Review if seats.accepts_review(item, &r) => {
                    let review = Review {
                        waiver_reason: crate::gate::waiver::reason(&r).map(str::to_owned),
                        seq: crate::state::review_sequence(seq, item.msg_id.as_deref()),
                        reviewer: r.reviewer.to_string(),
                        model: r.model,
                        family: r.family,
                        head,
                        clean: r.verdict == Verdict::Clean,
                        review_base: r.review_base.map(|b| b.to_ascii_lowercase()),
                    };
                    // A later delivery is kept for its record only.
                    if !first {
                        entry.copies.push(review);
                    } else {
                        entry.reviews.push(review);
                    }
                }
                ReceiptKind::Signoff
                    if seats.matches(r.reviewer.as_str(), Role::Architect, r.family)
                        == Some(true) =>
                {
                    if r.verdict == Verdict::Clean {
                        entry.signoffs.push(Signed {
                            typed: true,
                            seq,
                            seat: r.reviewer.to_string(),
                            family: r.family,
                            head,
                        });
                    } else {
                        entry.objections.push(Objection {
                            seq,
                            seat: r.reviewer.to_string(),
                            head,
                        });
                    }
                }
                _ => {}
            }
            continue;
        }
        if note.kind == hgl_ai_proto::Kind::Receipt
            && !hgl_ai_proto::build::is_build_address(&note.sender)
            && let Some(task) = note.task()
        {
            out.entry((repo_key(&task.repo), task.issue))
                .or_default()
                .unread
                .push(note.head.clone());
        }
        let Some(family) = seats.architect(note.sender.as_str()) else {
            continue;
        };
        let Some((kind, repo, pr, head)) = plain(note) else {
            continue;
        };
        let entry = out.entry((repo, pr)).or_default();
        let seat = note.sender.to_string();
        match kind {
            Plain::Signoff => entry.signoffs.push(Signed {
                typed: false,
                seq,
                seat,
                family,
                head,
            }),
            Plain::Objection => entry.objections.push(Objection { seq, seat, head }),
        }
    }
    out
}

/// Git's answer for the head merged onto `main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Merge {
    Clean,
    Conflict(Vec<String>),
}

/// The local build verdicts the gate needs for the head on `main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdicts {
    /// `[github.gate.<repo>] verdicts` names none.
    NoneRequired,
    /// Every changed path matches `verdicts_skip_paths`.
    Skipped,
    /// Each required verdict as the gate reads it, without asking for a build.
    States(Vec<(String, VerdictState)>),
}

type Read<T> = std::result::Result<T, String>;

/// The review threads that hold a landing, as the gate counts them: unresolved threads from
/// others, and the review bot's open P0/P1 threads at the head.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Threads {
    pub other: u64,
    pub bot_at_head: u64,
    pub bot_at_parent: u64,
    pub bot_on_chain: u64,
}

/// The rest of the landing gate at the head on `main` ([`crate::gate::decide`]), besides
/// the local build verdicts.
#[derive(Debug, Clone)]
pub struct Rest {
    /// The tier label check; `None`: the repository and branch are not tiered.
    pub tier: Option<Read<LandingTier>>,
    /// The train explicitly withdrew this head and has not readmitted it.
    pub dropped: bool,
    /// An open pull request this one is stacked on and that has not landed.
    pub predecessor: Read<Option<u64>>,
    /// The hosted checks at the head.
    pub checks: Read<Vec<CheckRun>>,
}

impl Rest {
    fn needs_receipt(&self, configured: bool) -> bool {
        policy::needs_receipt(
            configured,
            false,
            self.tier.as_ref().and_then(|v| v.as_ref().ok()).copied(),
        )
    }
}

impl Default for Rest {
    fn default() -> Rest {
        Rest {
            tier: None,
            dropped: false,
            predecessor: Ok(None),
            checks: Ok(Vec::new()),
        }
    }
}

/// The hosted check rules of `[github.gate.<repo>]`, as the gate applies them.
#[derive(Debug, Clone, Default)]
pub struct Hosted {
    /// Configured platforms, including any absent from the evidence.
    pub verdicts: Vec<String>,
    /// `hosted = "advisory"` with local verdicts required: hosted checks hold nothing.
    pub advisory: bool,
    pub required: Vec<String>,
    pub relax_paths: Vec<Regex>,
    pub relax_required: Vec<String>,
    pub relax_optional: Vec<Regex>,
}

impl Hosted {
    pub fn of(rules: &crate::GateRules) -> Hosted {
        Hosted {
            verdicts: rules.verdicts.clone(),
            advisory: rules.hosted_advisory_after_builds(),
            required: rules.required_checks.clone(),
            relax_paths: rules.relax_paths.clone(),
            relax_required: rules.relax_required.clone(),
            relax_optional: rules.relax_optional.clone(),
        }
    }
}

/// A review can travel farther than a sign-off. Only the review walk
/// accepts a chain of main merges or a checked regeneration.
#[derive(Debug, Clone)]
pub(crate) struct ReviewChain {
    head: String,
    main: String,
    ancestors: Vec<String>,
    generated: Option<(Vec<String>, Read<generated::Proof>)>,
}

impl ReviewChain {
    fn passed(&self) -> bool {
        matches!(
            self.generated,
            None | Some((_, Ok(generated::Proof::Passed(_))))
        )
    }
}

/// What one pull request's prerequisites are judged on. `Err` is why a record was not read.
#[derive(Debug, Clone)]
pub struct Facts {
    pub repo: String,
    pub pr: u64,
    /// The head asked about; `None`: its present head.
    pub asked: Option<String>,
    pub pull: Read<LandPull>,
    pub main: Read<String>,
    /// The files the head changes against its merge base with `main`.
    pub changes: Read<Vec<ChangedPath>>,
    /// The forge comparison for path exceptions, empty when incomplete.
    pub comparison: Read<Vec<ChangedPath>>,
    pub merges: Read<Merge>,
    pub authors: Read<Vec<Family>>,
    /// Legacy capacity snapshot bit. Review eligibility no longer reads task class.
    pub simple: bool,
    pub(crate) verified: Option<policy::VerifiedReviews>,
    /// One fact record for each clean original at the head, for every author
    /// (hgl-ai#2588). `verified` is the part the GPT-only rule takes.
    pub(crate) receipts: Vec<hgl_ai_proto::review_facts::Receipt>,
    /// The fact records of the clean originals at each head a carry proof
    /// can bring here (merge, same patch, generated), with carry `exact` at
    /// their own head.
    pub(crate) carried: Vec<hgl_ai_proto::review_facts::Receipt>,
    /// The change's author seats, whose clean originals item 2 refuses.
    pub(crate) contributors: BTreeSet<String>,
    /// The copies at the head rejected on their own, and why.
    pub(crate) copies: Vec<(Review, &'static str)>,
    pub evidence: Evidence,
    /// Git proof for the immediate parent, independent of the notes it may carry.
    pub carry: Read<Option<carry::MainMerge>>,
    pub(crate) review_chain: Read<Option<ReviewChain>>,
    /// A review-only proof, judged together with the landing verdicts.
    pub same_patch: Read<Option<carry::SamePatch>>,
    /// The review bases of delta receipts that are on `main`.
    pub bases_on_main: BTreeSet<String>,
    /// The review bases whose ancestry was not read, and why: they give no
    /// credit, but are not known to be off `main`.
    pub(crate) bases_unread: BTreeMap<String, String>,
    pub verdicts: Read<Verdicts>,
    /// The forge's review threads (item 4).
    pub threads: Read<Threads>,
    /// With the owner bar, why an owner question holds it: a label on an associated issue
    /// or an open hub question in the gate's scope (item 7). `Ok(None)`: none, or no bar.
    pub owner_question: Read<Option<String>>,
    /// The rest of the gate (item 5).
    pub rest: Rest,
}

impl Facts {
    fn main_merge(&self) -> Option<&carry::MainMerge> {
        self.carry.as_ref().ok()?.as_ref().filter(|m| {
            self.head() == Some(m.head.as_str()) && self.main.as_deref() == Ok(m.main.as_str())
        })
    }

    /// The full head judged: the one asked, else the one read.
    pub fn head(&self) -> Option<&str> {
        self.asked
            .as_deref()
            .or_else(|| self.pull.as_ref().ok().map(|p| p.head.as_str()))
    }
}

/// What every pull request of the repository is judged against.
#[derive(Debug, Clone)]
pub struct Shared {
    pub owner: String,
    pub controller: Seat,
    pub receipt: bool,
    pub owner_bar: bool,
    pub batch_landing: bool,
    pub signoff_paths: Vec<String>,
    pub owner_question_labels: Vec<String>,
    pub hosted: Hosted,
    pub holds: Read<Holds>,
    /// The live hosts that serve the controller seat.
    pub controller_hosts: Read<Vec<String>>,
    /// The hub's `mode`; `None`: unset.
    pub mode: Read<Option<String>>,
    pub asks: Read<Vec<LandAsk>>,
}

fn names(families: impl IntoIterator<Item = Family>) -> String {
    let names: Vec<String> = families.into_iter().map(|f| f.to_string()).collect();
    if names.is_empty() {
        "none".into()
    } else {
        names.join(",")
    }
}

fn sign_off_need(f: &Facts, shared: &Shared) -> SignoffNeed {
    signoff::needed(
        shared.owner_bar,
        &shared.signoff_paths,
        f.changes.as_deref().map_err(String::as_str),
    )
}

/// The sign-offs at `head` that no later objection at `head` stands against.
fn signers<'a>(ev: &'a Evidence, head: &str) -> Vec<&'a Signed> {
    ev.signoffs
        .iter()
        .filter(|s| s.head == head)
        .filter(|s| {
            !ev.objections
                .iter()
                .any(|o| o.head == head && o.seq > s.seq)
        })
        .collect()
}

/// Fresh signatures take precedence. An objection at the new head needs a new signature.
pub(crate) fn applicable_signers<'a>(
    ev: &'a Evidence,
    head: &str,
    merge: Option<&carry::MainMerge>,
) -> Vec<&'a Signed> {
    let direct = signers(ev, head);
    if direct.is_empty()
        && !ev.objections.iter().any(|o| o.head == head)
        && let Some(m) = merge.filter(|m| m.signoff)
    {
        return signers(ev, &m.parent)
            .into_iter()
            .filter(|s| s.typed)
            .collect();
    }
    direct
}

fn provenance(source: &str, head: &str) -> String {
    if source == head {
        String::new()
    } else {
        format!("carried from {source}: merge of main, no shared file; ")
    }
}

fn pull_line(f: &Facts) -> Line {
    pull_status(&f.pull, f.asked.as_deref())
}

fn pull_status(pull: &Read<LandPull>, asked: Option<&str>) -> Line {
    let p = match pull {
        Ok(p) => p,
        Err(e) => return Line::new(1, Status::Missing, format!("not read: {e}")),
    };
    let mut why = Vec::new();
    if p.merged {
        why.push("merged".to_string());
    } else if p.state != "open" {
        why.push(format!("state {}", p.state));
    }
    if p.draft {
        why.push("a draft".into());
    }
    if p.base != "main" {
        why.push(format!("targets {}", p.base));
    }
    if let Some(asked) = asked
        && asked != p.head
    {
        why.push(format!("head moved: it is {}, not {asked}", p.head));
    }
    if why.is_empty() {
        Line::new(
            1,
            Status::Holds,
            format!("open, not a draft, targets main, head {}", p.head),
        )
    } else {
        Line::new(1, Status::Fails, why.join("; "))
    }
}

fn review_evidence<'a>(
    evidence: &'a Evidence,
    excluded: &BTreeSet<Family>,
    bases: &BTreeSet<String>,
    rule: policy::Rule,
    verified: Option<&'a policy::VerifiedReviews>,
) -> policy::Reviews<'a> {
    let mut reviews = policy::Reviews::for_pull(rule, verified);
    for (index, r) in evidence.reviews.iter().enumerate() {
        let eligible = policy::independent(r.family, excluded)
            && r.review_base
                .as_ref()
                .is_none_or(|base| bases.contains(base));
        let verdict = if r.clean {
            Verdict::Clean
        } else {
            Verdict::Findings
        };
        reviews.record_receipt(
            &r.head,
            r.seq,
            index,
            verdict,
            eligible,
            (r.family, &r.model, &r.reviewer, r.review_base.as_deref()),
        );
    }
    reviews
}

/// The required clean receipt whose delta base has landed.
pub(crate) fn clean_at<'a>(
    evidence: &'a Evidence,
    head: &str,
    excluded: &BTreeSet<Family>,
    bases_on_main: &BTreeSet<String>,
    rule: policy::Rule,
    verified: Option<&policy::VerifiedReviews>,
) -> Option<&'a Review> {
    let reviews = review_evidence(evidence, excluded, bases_on_main, rule, verified);
    let at = reviews.at(head);
    if verified.is_some() && at.verdict() != Some(Verdict::Clean) {
        return None;
    }
    Some(&evidence.reviews[at.clean()?])
}

fn snapshot<'a>(
    f: &'a Facts,
    head: &'a str,
    rules: &'a Hosted,
    excluded: &BTreeSet<Family>,
) -> policy::Snapshot<'a> {
    policy::Snapshot {
        repo: &f.repo,
        pr: f.pr,
        head,
        main: f.main.as_deref().ok(),
        reviews: review_evidence(
            &f.evidence,
            excluded,
            &f.bases_on_main,
            policy::Rule::for_authors(f.authors.as_deref().unwrap_or_default()),
            f.verified.as_ref(),
        ),
        required: &rules.verdicts,
        states: match &f.verdicts {
            Ok(Verdicts::States(states)) => Some(states),
            _ => None,
        },
        skipped: matches!(f.verdicts, Ok(Verdicts::Skipped)),
        comparison: f.comparison.as_deref().unwrap_or_default(),
        checks: f.rest.checks.as_deref().ok(),
    }
}

/// One clean original at the head that item 2 takes no credit from, and each
/// condition it failed (hgl-ai#2588). `copy`: a copy of that original,
/// rejected on its own; the original's record and credit stand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefusedOriginal {
    pub seq: u64,
    pub seat: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub copy: bool,
    pub why: Vec<String>,
}

/// Why a delta on `base` gives no credit, for item 2's summary and refusals:
/// the base is off main, or its ancestry was not read. `None`: it is on main.
fn base_refusal(f: &Facts, base: &str) -> Option<String> {
    if f.bases_on_main.contains(base) {
        return None;
    }
    let short = base.get(..12).unwrap_or(base);
    Some(match f.bases_unread.get(base) {
        Some(why) => format!("delta base {short}: ancestry not read: {why}"),
        None => format!("delta base {short} is not on main"),
    })
}

/// Each clean original at the head that item 2 takes no credit from: its fact
/// record under the unchanged GPT-only rule, the stamp and live seat check,
/// the author seats, the excluded families and the delta base. A copy that
/// fails is named apart from its original.
fn refused_originals(f: &Facts, head: &str, excluded: &BTreeSet<Family>) -> Vec<RefusedOriginal> {
    let verified = policy::gpt(f.authors.as_deref().unwrap_or_default());
    let mut out = BTreeMap::<(u64, bool, String), RefusedOriginal>::new();
    let mut add = |seq: u64, copy: bool, seat: &str, why: String| {
        let key = (seq, copy, seat.to_owned());
        let entry = out.entry(key).or_insert_with(|| RefusedOriginal {
            seq,
            seat: seat.to_owned(),
            copy,
            why: Vec::new(),
        });
        let why = super::status_line(&why);
        if !entry.why.contains(&why) {
            entry.why.push(why);
        }
    };
    // Eligibility, then each failed check, from the retained source: each
    // bound original at the head has its record, so no copy names the author.
    for r in &f.receipts {
        if r.verdict == Verdict::Clean.as_str() && f.contributors.contains(&r.seat) {
            add(
                r.seq,
                false,
                &r.seat,
                "the reviewer is an author seat of this change".into(),
            );
        }
        if let Some(why) = policy::refusal(r, verified) {
            add(r.seq, false, &r.seat, why);
        }
    }
    for (c, why) in f.copies.iter().filter(|(c, _)| c.clean) {
        add(c.seq, true, &c.reviewer, (*why).to_owned());
    }
    // The stamp check, by delivery: a copy's error is the copy's alone.
    for r in f
        .evidence
        .refused
        .iter()
        .filter(|r| r.clean && r.head == head)
    {
        add(r.seq, r.forwarded, &r.reviewer, r.why.to_owned());
    }
    for r in f
        .evidence
        .reviews
        .iter()
        .filter(|r| r.clean && r.head == head && !f.copies.iter().any(|(c, _)| c == *r))
    {
        if excluded.contains(&r.family) {
            add(
                r.seq,
                false,
                &r.reviewer,
                format!(
                    "family {} is excluded (an author or signer family)",
                    r.family
                ),
            );
        }
        if let Some(why) = r.review_base.as_ref().and_then(|b| base_refusal(f, b)) {
            add(r.seq, false, &r.reviewer, why);
        }
    }
    out.into_values().collect()
}

/// The bound review deliveries at `head`: the original deliveries, then
/// every delivery with the copies after them, which the facts check names
/// on their own entries. An unread proof gives a record from the original
/// deliveries alone, never from a copy (hgl-ai#2588).
fn deliveries_at(evidence: &Evidence, head: &str) -> (Vec<Review>, Vec<Review>) {
    let refused = |forwarded: bool| {
        evidence
            .refused
            .iter()
            .filter(move |r| r.forwarded == forwarded)
            .map(Refused::review)
    };
    let sources: Vec<Review> = evidence
        .reviews
        .iter()
        .cloned()
        .chain(refused(false))
        .filter(|r| r.head == head)
        .collect();
    let mut all = sources.clone();
    all.extend(
        evidence
            .copies
            .iter()
            .cloned()
            .chain(refused(true))
            .filter(|r| r.head == head),
    );
    (sources, all)
}

/// The author families, and the families of the sign-offs that apply.
fn excluded_families(f: &Facts, signers: &[&Signed]) -> BTreeSet<Family> {
    let mut excluded = policy::exclusions(f.authors.as_deref().unwrap_or_default());
    excluded.extend(signers.iter().map(|s| s.family));
    excluded
}

/// The carry proof that brings a clean original at `source` to the head, as
/// item 2 tries them.
fn carry_kind(f: &Facts, source: &str) -> Option<hgl_ai_proto::review_facts::Carry> {
    use hgl_ai_proto::review_facts::Carry;
    let head = f.head()?;
    if let Some(c) = f
        .review_chain
        .as_ref()
        .ok()
        .and_then(Option::as_ref)
        .filter(|c| {
            c.passed()
                && c.head == head
                && f.main.as_deref() == Ok(c.main.as_str())
                && c.ancestors.last().map(String::as_str) == Some(source)
        })
    {
        return Some(if c.generated.is_some() {
            Carry::Generated
        } else {
            Carry::Merge
        });
    }
    if f.main_merge().is_some_and(|m| m.parent == source) {
        return Some(Carry::Merge);
    }
    f.same_patch
        .as_ref()
        .ok()
        .and_then(Option::as_ref)
        .filter(|p| p.ancestors.last().map(String::as_str) == Some(source))
        .map(|_| Carry::SamePatch)
}

/// A record as the report shows it: recorded text bounded and redacted.
/// The exact values stay in [`Facts`] for comparison.
fn shown(mut r: hgl_ai_proto::review_facts::Receipt) -> hgl_ai_proto::review_facts::Receipt {
    use hgl_ai_proto::review_facts::{Fact, MainFact, ProofFact};
    let bound = |text: &str| hgl_ai_proto::redact::single_line(&crate::precheck::redact(text), 120);
    r.model = bound(&r.model);
    for fact in [&mut r.effort, &mut r.runtime] {
        match fact {
            Fact::Known(text) | Fact::Unknown(text) => *text = bound(text),
        }
    }
    match &mut r.proof {
        ProofFact::Proven {
            note: Some(text), ..
        }
        | ProofFact::Refused(text) => *text = bound(text),
        ProofFact::Proven { note: None, .. } => {}
    }
    if let MainFact::NotCarried(text) = &mut r.main {
        *text = bound(text);
    }
    r
}

/// The records item 2 rests on: each original at the head and, when item 2
/// selects a carried receipt, its source with the carry that brings it.
fn reported_receipts(f: &Facts, selected: Option<u64>) -> Vec<hgl_ai_proto::review_facts::Receipt> {
    let mut receipts = f.receipts.clone();
    if let Some(seq) = selected.filter(|seq| !receipts.iter().any(|r| r.seq == *seq))
        && let Some(source) = f.evidence.reviews.iter().find(|r| r.seq == seq)
        && let Some(kind) = carry_kind(f, &source.head)
        && let Some(fact) = f.carried.iter().find(|r| r.seq == seq)
    {
        let mut fact = fact.clone();
        fact.carry = kind;
        receipts.push(fact);
    }
    receipts.into_iter().map(shown).collect()
}

/// Item 2's record room for refusals; the JSON report keeps every one.
const REFUSED_ROOM: usize = 440;

/// Item 2 and the clean receipt it found, naming each refused original as
/// room allows within the bounded line.
fn receipt_line<'a>(
    f: &'a Facts,
    snapshot: &policy::Snapshot<'_>,
    excluded: &BTreeSet<Family>,
) -> (Line, Option<&'a Review>) {
    let (line, found) = receipt_record(f, snapshot, excluded);
    let refused = refused_originals(f, snapshot.head, excluded);
    if refused.is_empty() {
        return (line, found);
    }
    let mut record = line.record;
    let mut shown = 0;
    for r in &refused {
        let entry = format!(
            "{}{}seq {} ({}): {}",
            if shown == 0 { "; refused: " } else { "; " },
            if r.copy { "copy of " } else { "" },
            r.seq,
            r.seat,
            r.why.join(", ")
        );
        if record.len() + entry.len() > REFUSED_ROOM {
            break;
        }
        record.push_str(&entry);
        shown += 1;
    }
    if shown < refused.len() {
        record.push_str(&format!(
            "; {} {}refused in the JSON report",
            refused.len() - shown,
            if shown == 0 { "" } else { "more " }
        ));
    }
    (Line::new(2, line.status, record), found)
}

fn receipt_record<'a>(
    f: &'a Facts,
    snapshot: &policy::Snapshot<'_>,
    excluded: &BTreeSet<Family>,
) -> (Line, Option<&'a Review>) {
    let head = snapshot.head;
    match &f.authors {
        Ok(a) if a.is_empty() => {
            return (
                Line::new(2, Status::Missing, "no author family known"),
                None,
            );
        }
        Ok(_) => {}
        Err(e) => {
            return (
                Line::new(2, Status::Missing, format!("author families not read: {e}")),
                None,
            );
        }
    };
    let clean = |at: &str| {
        snapshot
            .reviews
            .at(at)
            .clean()
            .map(|i| &f.evidence.reviews[i])
    };
    let chain = f
        .review_chain
        .as_ref()
        .ok()
        .and_then(Option::as_ref)
        .filter(|c| c.head == head && Some(c.main.as_str()) == snapshot.main);
    let patch = f.same_patch.as_ref().ok().and_then(Option::as_ref);
    let carried = || {
        if !snapshot.reviews.can_carry(head) {
            return None;
        }
        let (ancestors, source) = if let Some(chain) = chain.filter(|c| c.passed()) {
            let from = chain.ancestors.last()?;
            let source = match &chain.generated {
                Some((files, _)) => format!(
                    "carried from {from} over generated files {}; ",
                    files.join(",")
                ),
                None => format!("carried from {from} over verified merges of main; "),
            };
            (chain.ancestors.as_slice(), source)
        } else if let Some(m) = f.main_merge().filter(|m| clean(&m.parent).is_some()) {
            (std::slice::from_ref(&m.parent), provenance(&m.parent, head))
        } else {
            let proof = patch.filter(|p| snapshot.patch_passed(p))?;
            (proof.ancestors.as_slice(), format!("{}; ", proof.line()))
        };
        let r = clean(ancestors.last()?)?;
        // The gate's walk stops on review verdicts. An architect's
        // objection belongs to the sign-off at that commit.
        if ancestors
            .iter()
            .any(|at| snapshot.reviews.at(at).verdict() == Some(Verdict::Findings))
        {
            return None;
        }
        Some((r, source))
    };
    if let Some((r, source)) = clean(head).map(|r| (r, String::new())).or_else(carried) {
        let confirmed = f
            .verified
            .as_ref()
            .and_then(|proof| proof.confirmation(r.seq))
            .map(|seq| format!("controller confirmation seq {seq} of "))
            .unwrap_or_default();
        let line = Line::new(
            2,
            Status::Holds,
            format!(
                "{}{confirmed}clean receipt from {} ({}) seq {}; excluded families {}",
                source,
                r.reviewer,
                r.family,
                r.seq,
                names(excluded.iter().copied())
            ),
        );
        return (line, Some(r));
    }
    let at_head: Vec<_> = f
        .evidence
        .reviews
        .iter()
        .filter(|r| r.head == head && r.clean)
        .collect();
    let record = if let Some(missing) = snapshot.at_head().missing() {
        missing.to_owned()
    } else if at_head.iter().any(|r| excluded.contains(&r.family)) {
        format!(
            "the clean receipts at the head are from the excluded families {} only; another family must review",
            names(excluded.iter().copied())
        )
    } else if let Some(r) = at_head.first() {
        let unread = r.review_base.as_ref().and_then(|b| f.bases_unread.get(b));
        format!(
            "the clean delta receipt from {} (seq {}) has a review base {}",
            r.reviewer,
            r.seq,
            match unread {
                Some(why) => format!("whose ancestry was not read: {why}"),
                None => "not on main".to_owned(),
            }
        )
    } else {
        format!(
            "no clean receipt at the head from a family other than {}",
            names(excluded.iter().copied())
        )
    };
    let record = match &f.review_chain {
        Err(e) => format!("{record}; review carry not verified: {e}"),
        Ok(Some(c)) => match &c.generated {
            Some((
                _,
                Err(why) | Ok(generated::Proof::Refused(why) | generated::Proof::Waiting(why)),
            )) => {
                format!("{record}; generated files: {why}")
            }
            _ => record,
        },
        _ => record,
    };
    let record = match &f.same_patch {
        Err(e) => format!("{record}; same patch not verified: {e}"),
        Ok(Some(_)) => format!(
            "{record}; same patch needs passing builds of the landing tree and no open findings"
        ),
        Ok(None) => record,
    };
    let record = match &f.carry {
        Err(e) => format!("{record}; carry not verified: {e}"),
        _ => record,
    };
    (Line::new(2, Status::Missing, record), None)
}

fn signoff_line(
    f: &Facts,
    head: &str,
    need: &SignoffNeed,
    shared: &Shared,
    signed: Option<&Signed>,
) -> Line {
    let why = match need {
        SignoffNeed::Off => return Line::new(3, Status::Holds, "not needed: no owner bar"),
        SignoffNeed::NotNeeded => {
            return Line::new(
                3,
                Status::Holds,
                format!(
                    "not needed: no file under {}",
                    shared.signoff_paths.join(", ")
                ),
            );
        }
        SignoffNeed::Every => "needed: the owner bar, every pull request".to_string(),
        SignoffNeed::Path { file, prefix } => format!("needed: {file} is under {prefix}"),
        // An unread record is missing, a sign-off or not: the read must be whole.
        SignoffNeed::Unknown(e) => {
            return Line::new(
                3,
                Status::Missing,
                format!("the changed files were not read ({e}): whether it is needed is unknown"),
            );
        }
    };
    match signed {
        Some(s) => Line::new(
            3,
            Status::Holds,
            format!(
                "{}{why}; signed by {} ({}) seq {}",
                provenance(&s.head, head),
                s.seat,
                s.family,
                s.seq
            ),
        ),
        None => Line::new(
            3,
            Status::Missing,
            match &f.carry {
                Err(e) => format!("{why}; sign-off carry not verified: {e}"),
                _ => format!("{why}; no architect sign-off at the head"),
            },
        ),
    }
}

fn open_findings(
    ev: &Evidence,
    head: &str,
    review: policy::Review,
    needs_receipt: bool,
) -> (Vec<String>, usize) {
    let mut open = Vec::new();
    let mut answered = 0;
    for r in ev
        .reviews
        .iter()
        .filter(|r| needs_receipt && r.head == head && !r.clean)
    {
        if review.open(r.seq) {
            open.push(format!("{} seq {}", r.reviewer, r.seq));
        } else {
            answered += 1;
        }
    }
    for o in ev.objections.iter().filter(|o| o.head == head) {
        // A later sign-off from the same architect withdraws its objection.
        let withdrawn = ev
            .signoffs
            .iter()
            .any(|s| s.head == head && s.seat == o.seat && s.seq > o.seq);
        if review.open(o.seq) && !withdrawn {
            open.push(format!("{} seq {}", o.seat, o.seq));
        } else {
            answered += 1;
        }
    }
    (open, answered)
}

fn findings_line(
    f: &Facts,
    snapshot: &policy::Snapshot<'_>,
    clean: Option<&Review>,
    signed: Option<&Signed>,
    needs_receipt: bool,
) -> Line {
    let head = snapshot.head;
    let review = if clean.is_some_and(|c| c.head == head) {
        snapshot.at_head()
    } else {
        policy::Review::default()
    };
    let (open, answered) = open_findings(&f.evidence, head, review, needs_receipt);
    let carried = clean.is_some_and(|r| r.head != head) || signed.is_some_and(|s| s.head != head);
    // The forge's review threads, as the gate counts them (ROLE-11).
    let mut fails = Vec::new();
    let mut unread = None;
    match &f.threads {
        Err(e) => unread = Some(format!("review threads not read: {e}")),
        // The gate checks the candidate's threads before waiting for its build.
        Ok(t) if t.bot_on_chain > 0 && needs_receipt && snapshot.reviews.can_carry(head) => fails
            .push(format!(
                "unresolved bot P0/P1 threads on review chain: {}",
                t.bot_on_chain
            )),
        Ok(t) if carried && t.bot_at_parent > 0 => fails.push(format!(
            "unresolved bot P0/P1 threads at carried commit: {}",
            t.bot_at_parent
        )),
        Ok(t) if t.other + t.bot_at_head > 0 => fails.push(format!(
            "unresolved review threads: {} from others, {} bot P0/P1 at the head",
            t.other, t.bot_at_head
        )),
        Ok(_) => {}
    }
    if !open.is_empty() {
        let since = match clean {
            Some(c) => format!("newer than the clean receipt seq {}", c.seq),
            None => "and no clean receipt after them".into(),
        };
        fails.insert(
            0,
            format!("findings at the head {since}: {}", open.join(", ")),
        );
    }
    if !fails.is_empty() {
        fails.extend(unread);
        return Line::new(4, Status::Fails, fails.join("; "));
    }
    if let Some(unread) = unread {
        return Line::new(4, Status::Missing, unread);
    }
    if answered == 0 {
        Line::new(
            4,
            Status::Holds,
            "no findings at the head; no unresolved review thread",
        )
    } else {
        Line::new(
            4,
            Status::Holds,
            format!(
                "{answered} finding notes at the head are older than the clean receipt or withdrawn; no unresolved review thread"
            ),
        )
    }
}

/// What one item found: what fails it, what it misses, and what holds.
#[derive(Default)]
struct Found {
    fails: Vec<String>,
    missing: Vec<String>,
    held: Vec<String>,
}

impl Found {
    fn line(mut self, item: u8) -> Line {
        if !self.fails.is_empty() {
            self.fails.extend(self.missing);
            Line::new(item, Status::Fails, self.fails.join("; "))
        } else if !self.missing.is_empty() {
            Line::new(item, Status::Missing, self.missing.join("; "))
        } else {
            Line::new(item, Status::Holds, self.held.join("; "))
        }
    }
}

fn verdicts_found(f: &Facts, main: &str, snapshot: &policy::Snapshot<'_>, out: &mut Found) {
    let states = match &f.verdicts {
        Err(e) => return out.missing.push(format!("verdicts not read: {e}")),
        Ok(Verdicts::NoneRequired) if !snapshot.required.is_empty() => {
            return out.missing.push("no verdict read".into());
        }
        Ok(Verdicts::NoneRequired) => {
            return out.held.push("no local build verdict is required".into());
        }
        Ok(Verdicts::Skipped) => {
            return out.held.push(
                "local verdicts not needed: every changed path matches verdicts_skip_paths".into(),
            );
        }
        Ok(Verdicts::States(states)) => states,
    };
    if states.is_empty() {
        return out.missing.push("no verdict read".into());
    }
    let builds = snapshot.builds();
    for name in builds.absent {
        out.missing
            .push(format!("{name} none for the head on main {main}"));
    }
    for (name, detail) in builds.failed {
        out.fails.push(format!("{name} fail {detail}"));
    }
    for (name, detail) in builds.not_run {
        out.fails.push(format!("{name} not run: {detail}"));
    }
    for (name, detail) in builds.building {
        out.missing.push(format!("{name} building: {detail}"));
    }
    for (name, detail) in builds.missing {
        out.missing.push(format!(
            "{name} none for the head on main {main}{}",
            detail.map(|d| format!(": {d}")).unwrap_or_default()
        ));
    }
    // Put every platform's evidence before optional details in the bounded line.
    let mut ids = Vec::new();
    let mut details = Vec::new();
    for (name, raw) in builds.passes {
        let mut evidence = format!("{name} pass");
        if let Some(v) = hgl_ai_proto::build::VerdictValue::parse(raw)
            && let Some(id) = v.id
        {
            evidence.push_str(&format!(" {id}"));
            let mut reason = v.reason.as_deref().unwrap_or_default();
            if let Some(prior) = reason.strip_prefix("supersedes ") {
                let (failed, rest) = prior.split_once(", ").unwrap_or((prior, ""));
                if hgl_ai_proto::build::check_build_id(failed).is_ok() {
                    evidence.push_str(&format!(" supersedes {failed}"));
                    reason = rest;
                }
            }
            if !reason.is_empty() {
                details.push(format!("{name} {reason}"));
            }
        } else {
            details.push(format!("{name} {raw}"));
        }
        ids.push(evidence);
    }
    ids.extend(details);
    out.held.push(format!("on main {main}: {}", ids.join("; ")));
}

/// The tier label and the stack, as [`crate::gate::decide`] judges them.
fn tier_and_stack_found(f: &Facts, out: &mut Found) {
    match &f.rest.tier {
        None => {}
        Some(Err(e)) => out.missing.push(format!("tier not read: {e}")),
        Some(Ok(LandingTier::Labeled(label))) => out.held.push(format!("tier-{label} label")),
        Some(Ok(LandingTier::RecordedBump)) => out.held.push("a recorded release bump".into()),
        Some(Ok(LandingTier::Missing(minimum))) => out
            .fails
            .push(format!("missing tier label (minimum tier-{minimum})")),
        Some(Ok(LandingTier::TooLow { label, minimum })) => out
            .fails
            .push(format!("tier-{label} is below computed tier-{minimum}")),
        Some(Ok(LandingTier::Moved)) => out
            .missing
            .push("the pull request or main moved while the tier was read".into()),
    }
    if f.rest.dropped {
        out.missing
            .push("dropped from the train at this head".into());
    }
    match &f.rest.predecessor {
        Err(e) => out.missing.push(format!("stack not read: {e}")),
        Ok(Some(n)) => out.missing.push(format!("stacked on #{n} (not landed)")),
        Ok(None) => out.held.push("not stacked".into()),
    }
}

/// The hosted checks at the head, as [`crate::gate::decide`] judges them for a merge.
fn checks_found(f: &Facts, rules: &Hosted, snapshot: &policy::Snapshot<'_>, out: &mut Found) {
    let result = snapshot.hosted(policy::CheckRules {
        advisory: rules.advisory,
        required: &rules.required,
        relax_paths: &rules.relax_paths,
        relax_required: &rules.relax_required,
        relax_optional: &rules.relax_optional,
    });
    let checks = match &f.rest.checks {
        Ok(c) => c,
        Err(e) => return out.missing.push(format!("hosted checks not read: {e}")),
    };
    if result.advisory {
        return out
            .held
            .push("hosted checks advisory after the local verdicts".into());
    }
    let failed = result.failed;
    if !failed.is_empty() {
        out.fails
            .push(format!("hosted checks failed: {}", failed.join(",")));
    }
    let absent = result.absent;
    if !absent.is_empty() {
        out.missing
            .push(format!("required checks missing: {}", absent.join(",")));
    }
    let open = result.open;
    if !open.is_empty() {
        out.missing
            .push(format!("checks not done: {}", open.join(",")));
    }
    out.held.push(format!(
        "hosted checks {}/{} passed",
        result.passed,
        checks.len()
    ));
}

fn gate_line(f: &Facts, shared: &Shared, snapshot: &policy::Snapshot<'_>) -> Line {
    let main = match &f.main {
        Ok(m) => m,
        Err(e) => return Line::new(5, Status::Missing, format!("main not read: {e}")),
    };
    let mut found = Found::default();
    if let Err(e) = &f.comparison {
        found.missing.push(format!("path comparison not read: {e}"));
    }
    verdicts_found(f, main, snapshot, &mut found);
    tier_and_stack_found(f, &mut found);
    checks_found(f, &shared.hosted, snapshot, &mut found);
    found.line(5)
}

fn merges_line(f: &Facts) -> Line {
    let main = match &f.main {
        Ok(m) => m,
        Err(e) => return Line::new(6, Status::Missing, format!("main not read: {e}")),
    };
    match &f.merges {
        Ok(Merge::Clean) => Line::new(6, Status::Holds, format!("merges with main {main}")),
        Ok(Merge::Conflict(paths)) => Line::new(
            6,
            Status::Fails,
            format!("conflicts with main {main}: {}", paths.join(" ")),
        ),
        Err(e) => Line::new(6, Status::Missing, format!("not checked: {e}")),
    }
}

fn holds_line(f: &Facts, shared: &Shared) -> Line {
    holds_status(&f.pull, &f.owner_question, shared, false)
}

fn holds_status(
    pull: &Read<LandPull>,
    owner_question: &Read<Option<String>>,
    shared: &Shared,
    owner_request: bool,
) -> Line {
    let mut fails = Vec::new();
    let mut missing = Vec::new();
    let mut held = Vec::new();
    match pull {
        Err(_) => missing.push("labels and author not read".to_string()),
        Ok(p) => {
            for label in &p.labels {
                let blocks = BLOCK_LABELS
                    .iter()
                    .copied()
                    .chain(shared.owner_question_labels.iter().map(String::as_str))
                    .any(|b| b.eq_ignore_ascii_case(label.trim()));
                if blocks {
                    fails.push(format!("label {label}"));
                }
            }
            match &p.author {
                None => missing.push("author not read".into()),
                Some(a) if a.eq_ignore_ascii_case(&shared.owner) && !owner_request => {
                    fails.push(format!("the owner ({a}) wrote it"));
                }
                Some(a) if owner_request && !a.eq_ignore_ascii_case(&shared.owner) => {
                    fails.push("owner request for a non-owner pull request".into());
                }
                Some(a) => held.push(format!("author {a}")),
            }
        }
    }
    // The gate's owner-question scope: the pull request, its closing and registered task
    // issues, and the hub's open owner questions.
    match owner_question {
        Err(e) => missing.push(format!("owner-question scope not read: {e}")),
        Ok(Some(why)) => fails.push(why.clone()),
        Ok(None) => {}
    }
    match &shared.holds {
        Err(e) => missing.push(format!("dispatch holds not read: {e}")),
        Ok(h) => {
            // A hold has no repository scope (`dispatch_hold::Hold`: a host and seats). A
            // landing stops where a hold covers the controller, as `Hold::covers` scopes it on
            // the controller's live hosts: the controller is held only when named, and a
            // named host must be one of its hosts. An unresolved host fails closed only for a
            // hold that would cover the controller there.
            let c = &shared.controller;
            for hold in &h.holds {
                let Some(host) = hold.host.as_deref() else {
                    if hold.covers("", c, c) {
                        missing.push(format!("dispatch hold #{} on the controller", hold.id));
                    }
                    continue;
                };
                if !hold.covers(host, c, c) {
                    continue;
                }
                match &shared.controller_hosts {
                    Err(e) => missing.push(format!(
                        "dispatch hold #{} on the controller at host {host}; the controller's host not read: {e}",
                        hold.id
                    )),
                    Ok(hosts) if hosts.is_empty() => missing.push(format!(
                        "dispatch hold #{} on the controller at host {host}; no live host serves the controller",
                        hold.id
                    )),
                    Ok(hosts) if hosts.iter().any(|h| hold.covers(h, c, c)) => missing.push(
                        format!("dispatch hold #{} on the controller at its host {host}", hold.id),
                    ),
                    Ok(_) => {}
                }
            }
        }
    }
    match &shared.mode {
        Err(e) => missing.push(format!("mode not read: {e}")),
        Ok(None) => held.push("mode unset (normal)".into()),
        Ok(Some(m)) if m.trim() == "normal" => held.push("mode normal".into()),
        Ok(Some(m)) => missing.push(format!("mode is {}", m.trim())),
    }
    if !fails.is_empty() {
        fails.extend(missing);
        Line::new(7, Status::Fails, fails.join("; "))
    } else if !missing.is_empty() {
        Line::new(7, Status::Missing, missing.join("; "))
    } else {
        held.insert(
            0,
            "no hold, needs-owner or freeze label; no owner question in scope".into(),
        );
        held.push("no dispatch hold covers the controller".into());
        Line::new(7, Status::Holds, held.join("; "))
    }
}

fn ask_line(f: &Facts, head: &str, shared: &Shared) -> Line {
    let asks = match &shared.asks {
        Ok(a) => a,
        Err(e) => return Line::new(8, Status::Missing, format!("open Land asks not read: {e}")),
    };
    let repo = repo_key(&f.repo);
    let mine: Vec<&LandAsk> = asks
        .iter()
        .filter(|a| a.repo == repo && a.pr == f.pr)
        .collect();
    if let Some(a) = mine.iter().find(|a| a.head == head) {
        return Line::new(
            8,
            Status::Missing,
            format!(
                "a Land ask at this head is open: seq {}, asked {}",
                a.seq, a.asked_at
            ),
        );
    }
    match mine.first() {
        Some(a) => Line::new(
            8,
            Status::Holds,
            format!(
                "none at this head; an older ask at {} (seq {}) is open: withdraw it",
                a.head, a.seq
            ),
        ),
        None => Line::new(8, Status::Holds, "no open Land ask"),
    }
}

/// Prerequisites 1 to 8 of one pull request.
pub fn judge(f: &Facts, shared: &Shared) -> Vec<Line> {
    decision(f, shared, f.rest.needs_receipt(shared.receipt)).0
}

/// Capacity and ahead admission require an eligible review even for exempt landings.
pub(crate) fn reviewed_decision(f: &Facts, shared: &Shared) -> (Vec<Line>, Option<u64>) {
    let (lines, seq, _) = decision(f, shared, true);
    (lines, seq)
}

/// The sequence belongs to the receipt item 2 actually selected, including carry.
fn decision(
    f: &Facts,
    shared: &Shared,
    needs_receipt: bool,
) -> (Vec<Line>, Option<u64>, Option<usize>) {
    let first = pull_line(f);
    let Some(head) = f.head().map(str::to_owned) else {
        let mut lines = vec![first];
        for item in 2..=8 {
            lines.push(Line::new(item, Status::Missing, "no head to judge"));
        }
        return (lines, None, None);
    };
    let need = sign_off_need(f, shared);
    let signers = if need.required() {
        applicable_signers(&f.evidence, &head, f.main_merge())
    } else {
        Vec::new()
    };
    let signed = signers.last().copied();
    let excluded = excluded_families(f, &signers);
    let snapshot = snapshot(f, &head, &shared.hosted, &excluded);
    let (mut receipt, clean) = if needs_receipt {
        receipt_line(f, &snapshot, &excluded)
    } else {
        (
            Line::new(2, Status::Holds, "review receipt not required"),
            // An independent clean can still answer an architect's objection.
            snapshot
                .at_head()
                .clean()
                .filter(|_| f.authors.as_ref().is_ok_and(|a| !a.is_empty()))
                .map(|i| &f.evidence.reviews[i]),
        )
    };
    // Report the latest GPT recommendation for manual review only. A later
    // finding or a clean receipt without a reason supersedes an earlier one.
    if receipt.status == Status::Missing
        && let Some(review) = f
            .evidence
            .reviews
            .iter()
            .filter(|r| r.head == head && r.family == Family::Gpt)
            .max_by_key(|r| r.seq)
        && review.clean
        && let Some(reason) = &review.waiver_reason
    {
        receipt = Line::new(
            2,
            Status::Missing,
            format!(
                "GPT waiver from {} not counted ({reason}). {}",
                review.reviewer, receipt.record
            ),
        );
    }
    (
        vec![
            first,
            receipt,
            signoff_line(f, &head, &need, shared, signed),
            findings_line(f, &snapshot, clean, signed, needs_receipt),
            gate_line(f, shared, &snapshot),
            merges_line(f),
            holds_line(f, shared),
            ask_line(f, &head, shared),
        ],
        clean.map(|r| r.seq),
        snapshot.at_head().sol_only(),
    )
}

fn ready_items(lines: &[Line], gate: bool) -> bool {
    lines
        .iter()
        .take(7)
        .all(|l| (!gate && l.item == 5) || l.status == Status::Holds)
}

fn ahead_sequence(f: &Facts, shared: &Shared) -> Option<u64> {
    let (lines, seq) = reviewed_decision(f, shared);
    seq.filter(|_| ready_items(&lines, false))
}

/// A member of the controller's explicit order (`train.order.<repo>`) joins
/// the stack without a receipt the queue can read: the order waives item 2
/// only (hgl-ai#2617). Item 4 still judges findings against an eligible clean
/// receipt, and land check still needs the receipt. Its sequence, if any, else 0.
fn ordered_sequence(f: &Facts, shared: &Shared) -> Option<u64> {
    let (lines, seq) = reviewed_decision(f, shared);
    lines
        .iter()
        .take(7)
        .all(|l| matches!(l.item, 2 | 5) || l.status == Status::Holds)
        .then(|| seq.unwrap_or(0))
}

/// Whether a pull request passes prerequisites 1 to 7 (the batch rule's test).
pub fn ready(f: &Facts, shared: &Shared) -> bool {
    ready_items(&judge(f, shared), true)
}

/// The full report: 1 to 8 for `f`, and 9 over the repository's other open pull requests.
pub fn report(f: &Facts, others: &Read<Vec<Facts>>, shared: &Shared) -> Report {
    report_with_owner(f, others, shared, None)
}

fn report_with_owner(
    f: &Facts,
    others: &Read<Vec<Facts>>,
    shared: &Shared,
    owner: Option<Read<()>>,
) -> Report {
    let required = f.rest.needs_receipt(shared.receipt);
    let (mut lines, chosen, selected) = decision(f, shared, required);
    // Only this target may replace the author refusal. Peer and ordinary
    // reports always use the original rule, including the batch decision.
    let mut owner_review = None;
    if let Some(validation) = owner {
        lines[6] = match validation {
            Ok(()) if required => {
                if let (Ok(pull), Ok(authors)) = (&f.pull, &f.authors) {
                    owner_review = Some(review_digest(
                        pull,
                        authors,
                        &f.evidence,
                        f.verified.as_ref(),
                    ));
                }
                holds_status(&f.pull, &f.owner_question, shared, true)
            }
            Ok(()) => Line::new(7, Status::Fails, "owner request requires review"),
            Err(reason) => Line::new(7, Status::Fails, reason),
        };
    }
    let mut ready_too = Vec::new();
    lines.push(match others {
        Err(e) => Line::new(
            9,
            Status::Missing,
            format!("other pull requests not read: {e}"),
        ),
        Ok(others) => {
            ready_too = others
                .iter()
                .filter(|o| o.pr != f.pr && ready(o, shared))
                .map(|o| o.pr)
                .collect();
            if ready_too.is_empty() {
                let checked: Vec<_> = others
                    .iter()
                    .filter(|o| o.pr != f.pr)
                    .map(|o| format!("#{}", o.pr))
                    .collect();
                Line::new(
                    9,
                    Status::Holds,
                    if checked.is_empty() {
                        "no other open pull request".to_string()
                    } else {
                        format!(
                            "no other open pull request passes 1 to 7 ({})",
                            checked.join(" ")
                        )
                    },
                )
            } else {
                let others = ready_too.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(" ");
                if shared.batch_landing {
                    Line::new(9, Status::Missing, format!("also ready: {others} (batch rule, docs/roles.md)"))
                } else {
                    Line::new(9, Status::Holds, format!("also ready: {others}; each lands singly, in the order of their clean receipts"))
                }
            }
        }
    });
    let of = |status: Status| -> Vec<&str> {
        lines
            .iter()
            .filter(|l| l.status == status)
            .map(|l| l.name)
            .collect()
    };
    let (fails, missing) = (of(Status::Fails), of(Status::Missing));
    let outcome = if !fails.is_empty() {
        Outcome::Fails
    } else if !missing.is_empty() {
        Outcome::NotReady
    } else {
        Outcome::Ready
    };
    let head = f.head().map(str::to_owned);
    let at = format!(
        "{}#{} at {}",
        f.repo,
        f.pr,
        head.as_deref().unwrap_or("an unread head")
    );
    let summary = match outcome {
        Outcome::Ready if !ready_too.is_empty() => format!("{at}: all hold; land singly"),
        Outcome::Ready => format!("{at}: all hold; the only one ready"),
        Outcome::Fails if missing.is_empty() => format!("{at}: fails: {}", fails.join(", ")),
        Outcome::Fails => format!(
            "{at}: fails: {}; missing: {}",
            fails.join(", "),
            missing.join(", ")
        ),
        Outcome::NotReady if missing == ["batch"] && !ready_too.is_empty() => format!(
            "{at}: all hold; another is ready too: {}",
            ready_too
                .iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(" ")
        ),
        Outcome::NotReady => format!("{at}: missing: {}", missing.join(", ")),
    };
    let sol = selected
        .filter(|_| required && outcome == Outcome::Ready)
        .and_then(|index| {
            let r = &f.evidence.reviews[index];
            Some(policy::SolApproval {
                main: f.main.as_ref().ok()?.clone(),
                head: r.head.clone(),
                reviewer: r.reviewer.clone(),
                model: r.model.clone(),
            })
        });
    Report {
        owner_review,
        sol,
        repo: f.repo.clone(),
        pr: f.pr,
        head,
        main: f.main.as_ref().ok().cloned(),
        outcome,
        summary: super::status_line(&summary),
        ready_too,
        lines,
        receipts: reported_receipts(f, chosen),
        refused: f
            .head()
            .map(|head| {
                let signers = if sign_off_need(f, shared).required() {
                    applicable_signers(&f.evidence, head, f.main_merge())
                } else {
                    Vec::new()
                };
                refused_originals(f, head, &excluded_families(f, &signers))
            })
            .unwrap_or_default(),
    }
}

fn reason(e: &Error) -> String {
    super::status_line(&e.to_string())
        .chars()
        .take(200)
        .collect()
}

/// The present `main` of `url`, from the remote itself.
async fn remote_main(dir: &std::path::Path, url: &str, auth: history::GitRead<'_>) -> Read<String> {
    let out = history::run_as(
        dir,
        None,
        &["ls-remote", "--", url, "refs/heads/main"],
        None,
        auth,
    )
    .await
    .map_err(|e| reason(&e))?;
    if !out.status.success() {
        return Err("git ls-remote failed".into());
    }
    let text = String::from_utf8(out.stdout).map_err(|_| "git ls-remote gave invalid output")?;
    let mut lines = text.lines();
    let main = match (lines.next(), lines.next()) {
        (Some(line), None) => line.split_whitespace().next().unwrap_or_default(),
        _ => return Err("git ls-remote did not name one main".into()),
    };
    check_head(main).map_err(|_| "git ls-remote gave no full main")?;
    Ok(main.to_ascii_lowercase())
}

/// The review bases of the evidence.
fn review_bases(evidence: &Evidence) -> BTreeSet<&String> {
    evidence
        .reviews
        .iter()
        .filter_map(|r| r.review_base.as_ref())
        .collect()
}

/// The review bases on `main`, and those whose ancestry was not read, with
/// why. Every other base is off `main`.
pub(crate) async fn bases_on_main(
    dir: &std::path::Path,
    main: &str,
    evidence: &Evidence,
) -> (BTreeSet<String>, BTreeMap<String, String>) {
    let mut on_main = BTreeSet::new();
    let mut unread = BTreeMap::new();
    for base in review_bases(evidence) {
        match base_on_main(dir, base, main).await {
            Ok(true) => {
                on_main.insert(base.clone());
            }
            Ok(false) => {}
            Err(e) => {
                unread.insert(base.clone(), reason(&e));
            }
        }
    }
    (on_main, unread)
}

/// `dir` holds the whole history of `main`, so a base commit it lacks is off
/// main. Any other failed read is an error.
async fn base_on_main(dir: &std::path::Path, base: &str, main: &str) -> Result<bool> {
    if check_head(base).is_err() {
        return Ok(false);
    }
    let read = history::is_ancestor(dir, base, main).await;
    if read.is_err() && object(dir, main).await? == Some(0) && object(dir, base).await? == Some(1) {
        return Ok(false);
    }
    read
}

/// The exit code of Git's object lookup: 0 present, 1 absent.
async fn object(dir: &std::path::Path, sha: &str) -> Result<Option<i32>> {
    Ok(history::run(dir, &["cat-file", "-e", sha], None)
        .await?
        .status
        .code())
}

/// Read the controller's notes (and the coordinator's) once, as the gate reads receipts.
pub(crate) async fn read_evidence(
    bus: &Bus,
    s: &Settings,
    seats: &Seats,
) -> Result<BTreeMap<(String, u64), Evidence>> {
    read_scoped_evidence(bus, s, seats, None).await
}

async fn read_scoped_evidence(
    bus: &Bus,
    s: &Settings,
    seats: &Seats,
    exact: Option<&super::owner::Target>,
) -> Result<BTreeMap<(String, u64), Evidence>> {
    Ok(scoped_evidence(
        read_review_notes(bus, s, 1, u64::MAX, |_| true).await?,
        exact.map_or(&s.owner, |t| s.owner_for(&t.repo)),
        &s.controller,
        seats,
        exact,
    ))
}

async fn read_review_notes(
    bus: &Bus,
    s: &Settings,
    mut from: u64,
    through: u64,
    retain: impl Fn(&Note) -> bool,
) -> Result<Vec<StreamNote>> {
    let read = s.review_inboxes();
    let mut notes = Vec::new();
    while from <= through {
        let limit = (through - from).min(PAGE as u64 - 1) as usize + 1;
        let (page, last) = bus.read_page(&read, from, limit).await?;
        notes.extend(
            page.into_iter()
                .take_while(|n| n.seq <= through)
                .filter(|n| retain(&n.note)),
        );
        match last {
            Some(last) if last < through => from = last + 1,
            _ => break,
        }
    }
    Ok(notes)
}

/// The live hosts that serve the given seat.
pub fn controller_hosts(hosts: &[HostRecord], controller: &Seat) -> Vec<String> {
    hosts
        .iter()
        .filter(|h| h.seats.iter().any(|r| r.seat == *controller))
        .map(|h| h.host.clone())
        .collect()
}

/// The gate's pull request for its owner-question and tier reads, from the `land check`
/// read: the fields those reads use, none of GitHub's merge-state fields.
fn gate_pr(p: &LandPull) -> crate::gate::Pr {
    crate::gate::Pr {
        number: p.number,
        state: p.state.clone(),
        merged: p.merged,
        head: p.head.clone(),
        branch: p.branch.clone(),
        head_repo: p.head_repo.clone(),
        base: p.base.clone(),
        draft: p.draft,
        ..Default::default()
    }
}

#[derive(Clone, Copy)]
enum FactsScope {
    Land,
    Ahead,
    Capacity,
}

impl FactsScope {
    fn include_gate(self) -> bool {
        !matches!(self, Self::Ahead)
    }

    fn include_carry(self) -> bool {
        !matches!(self, Self::Capacity)
    }
}

/// Everything about one pull request but the shared reads.
struct Gather<'a, F> {
    preference: &'a Preference,
    forge: &'a F,
    s: &'a Settings,
    bus: &'a Bus,
    repo: &'a str,
    rules: crate::GateRules,
    main: Read<String>,
    /// The scratch repository holding `main` and the heads, or why there is none.
    git: Read<&'a std::path::Path>,
    trees: LandingTrees,
    stack_ranges: stack::CommitRanges,
    evidence: &'a BTreeMap<(String, u64), Evidence>,
    phases: Phases,
    /// The tree registry, read whole once for every candidate (hgl-ai#2275).
    registry: tokio::sync::OnceCell<Option<Vec<hgl_ai_proto::TreeRecord>>>,
}

impl<F: Forge> Gather<'_, F> {
    async fn facts(
        &self,
        pr: u64,
        asked: Option<String>,
        pull: Read<LandPull>,
        scope: FactsScope,
    ) -> Result<Facts> {
        let repo = self.repo;
        let head = asked
            .clone()
            .or_else(|| pull.as_ref().ok().map(|p| p.head.clone()));
        let mut evidence = self
            .evidence
            .get(&(repo_key(repo), pr))
            .cloned()
            .unwrap_or_default();
        let (changes, merges, bases_on_main, bases_unread) = match (&self.git, &self.main, &head) {
            (Ok(dir), Ok(main), Some(head)) => {
                let dir = *dir;
                let start = tokio::time::Instant::now();
                let changes = signoff::changes_in(dir, main, head)
                    .await
                    .map_err(|e| reason(&e));
                let merges = match history::merge_tree(dir, main, head).await {
                    Ok(Prediction::Clean(tree)) => {
                        self.trees.remember(head, main, Some(tree));
                        self.trees.seed_base(dir, main).await;
                        Ok(Merge::Clean)
                    }
                    Ok(Prediction::Conflict(paths)) => {
                        self.trees.remember(head, main, None);
                        Ok(Merge::Conflict(paths))
                    }
                    Ok(Prediction::Contained) => Ok(Merge::Clean),
                    Err(e) => Err(reason(&e)),
                };
                let (on_main, unread) = bases_on_main(dir, main, &evidence).await;
                self.phases.add("local git", start.elapsed());
                (changes, merges, on_main, unread)
            }
            (git, main, _) => {
                let e = git
                    .as_ref()
                    .err()
                    .or(main.as_ref().err())
                    .cloned()
                    .unwrap_or_else(|| "no head".to_string());
                let unread = review_bases(&evidence)
                    .into_iter()
                    .map(|base| (base.clone(), e.clone()))
                    .collect();
                (Err(e.clone()), Err(e), BTreeSet::new(), unread)
            }
        };
        let rest = if scope.include_gate() {
            Box::pin(self.rest(pr, head.as_deref(), &pull)).await
        } else {
            Rest::default()
        };
        let exempt = matches!(scope, FactsScope::Land) && !rest.needs_receipt(self.rules.receipt);
        let needs_cutoff = head.as_ref().is_some_and(|head| {
            evidence.objections.iter().any(|o| o.head == *head)
                && evidence.reviews.iter().any(|r| r.head == *head && r.clean)
        });
        let simple = false;
        let mut verified = None;
        let mut receipts = Vec::new();
        let mut contributors = BTreeSet::new();
        let mut copies = Vec::new();
        // Every bound delivery at the head, before the stamp check and the
        // author seats decide its eligibility (hgl-ai#2588).
        let (sources, originals) = head
            .as_deref()
            .map(|head| deliveries_at(&evidence, head))
            .unwrap_or_default();
        let authors = match &pull {
            _ if exempt && !needs_cutoff => Ok(Vec::new()),
            Err(e) => Err(e.clone()),
            Ok(p) => {
                let registry = self.registry().await;
                match self
                    .phases
                    .time(
                        "authors",
                        crate::authors::authors_with_trees(self.bus, repo, pr, &p.branch, registry),
                    )
                    .await
                {
                    Ok(bound) => {
                        evidence
                            .reviews
                            .retain(|r| !r.clean || !bound.seats.contains(&r.reviewer));
                        contributors = bound.seats;
                        Ok(bound.families)
                    }
                    Err(e) if exempt => Err(reason(&e)),
                    Err(Error::Invalid(e)) => Err(e),
                    Err(e) => return Err(e),
                }
            }
        };
        // The same verification for every author, whatever input is unread;
        // only the GPT-only rule takes its stronger proofs (hgl-ai#2588).
        if let Some(head) = head.as_deref()
            && !originals.is_empty()
        {
            let gpt = authors.as_deref().is_ok_and(policy::gpt);
            // The sources the unchanged rule reads, as the dispatch reads them.
            let rule = evidence
                .clean_at_head(head)
                .map(|(seq, seat)| (seq, seat.to_owned()))
                .collect();
            let checked = match &self.main {
                Ok(main) => {
                    let checked = Box::pin(self.phases.time(
                        "verified reviews",
                        policy::VerifiedReviews::check(
                            self.bus,
                            self.s,
                            self.forge,
                            repo,
                            pr,
                            (head, main),
                            (&sources, &originals, &rule),
                        ),
                    ))
                    .await;
                    // Every other author's rule rests on the stamp check, so
                    // an unread proof only goes unreported.
                    match checked {
                        Err(e) if !gpt && !policy::stop_round(&e) => {
                            policy::Checked::unread(&sources, &e.to_string())
                        }
                        checked => checked?,
                    }
                }
                Err(e) => policy::Checked::unread(&sources, &format!("main not read: {e}")),
            };
            receipts = checked.receipts;
            copies = checked.copies;
            if gpt {
                verified = checked.verified;
            }
        }

        let carry = match (&self.git, &self.main, head.as_deref()) {
            (Ok(dir), Ok(main), Some(head))
                if scope.include_carry()
                    && ((repo != RECEIPT_CARRY_REPO
                        && evidence.reviews.iter().any(|r| r.clean && r.head != head))
                        || evidence.signoffs.iter().any(|s| s.typed && s.head != head)) =>
            {
                Box::pin(self.phases.time(
                    "carry",
                    carry::landing_merge(
                        self.forge,
                        dir,
                        repo,
                        head,
                        main,
                        &self.rules.global_paths,
                        self.rules.owner_bar && evidence.signoffs.iter().any(|s| s.typed),
                    ),
                ))
                .await
            }
            _ => Ok(None),
        };
        let parent = carry
            .as_ref()
            .ok()
            .and_then(|m| m.as_ref())
            .map(|m| m.parent.as_str());
        let mut excluded = policy::exclusions(authors.as_deref().unwrap_or_default());
        if signoff::needed(
            self.rules.owner_bar,
            &self.rules.signoff_paths,
            changes.as_deref().map_err(String::as_str),
        )
        .required()
        {
            excluded.extend(
                applicable_signers(
                    &evidence,
                    head.as_deref().unwrap_or_default(),
                    carry.as_ref().ok().and_then(Option::as_ref),
                )
                .iter()
                .map(|s| s.family),
            );
        }
        let reviews = review_evidence(
            &evidence,
            &excluded,
            &bases_on_main,
            policy::Rule::for_authors(authors.as_deref().unwrap_or_default()),
            verified.as_ref(),
        );
        let candidate = match (&self.git, &self.main, head.as_deref()) {
            (Ok(dir), Ok(main), Some(head))
                if scope.include_carry()
                    && authors.as_ref().is_ok_and(|a| !a.is_empty())
                    && reviews.can_carry(head)
                    && !parent.is_some_and(|p| reviews.at(p).verdict() == Some(Verdict::Clean)) =>
            {
                Some((*dir, head, main.as_str()))
            }
            _ => None,
        };
        let declared = if candidate.is_some() {
            generated::declared(Some(self.bus), repo).await
        } else {
            Vec::new()
        };
        let comparison = match (&self.main, head.as_deref()) {
            (Ok(main), Some(head))
                if scope.include_gate()
                    && policy::needs_comparison(&self.rules, rest.checks.as_deref().ok()) =>
            {
                Box::pin(self.phases.time(
                    "comparison",
                    crate::gate::comparison(self.forge, repo, main, head),
                ))
                .await
                .map_err(|e| reason(&e))
            }
            // Ahead compares scratch commits. The shared path rule counts
            // both changed names even if Git paired them as a rename.
            _ if matches!(scope, FactsScope::Ahead)
                && !self.rules.verdicts_skip_paths.is_empty() =>
            {
                changes.clone()
            }
            _ => Ok(Vec::new()),
        };
        // Ahead skips item 5 but also needs landing-tree builds for review proofs.
        let try_patch = self.rules.carry_same_patch && !self.rules.verdicts.is_empty();
        let verdicts = if scope.include_gate()
            || (candidate.is_some() && (try_patch || !declared.is_empty()))
        {
            Box::pin(
                self.phases
                    .time("verdicts", self.verdicts(pr, head.as_deref(), &comparison)),
            )
            .await
        } else {
            Err("gate not requested".into())
        };
        let (review_chain, same_patch) = if let Some((dir, head, main)) = candidate {
            let candidates = reviews.verdicts();
            let chain = Box::pin(self.phases.time(
                "review chain",
                self.review_chain(dir, head, main, &candidates, &declared, &verdicts),
            ))
            .await;
            let fallback = matches!(
                &chain,
                Ok(None)
                    | Ok(Some(ReviewChain {
                        generated: Some((_, Ok(generated::Proof::Refused(_)))),
                        ..
                    }))
            );
            let patch = if try_patch && fallback {
                Box::pin(carry::same_patch(
                    dir,
                    head,
                    main,
                    &self.rules.global_paths,
                    &candidates,
                ))
                .await
            } else {
                Ok(None)
            };
            (chain, patch)
        } else {
            (Ok(None), Ok(None))
        };
        let ancestors = same_patch
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map(|p| &p.ancestors)
            .or_else(|| {
                review_chain
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .map(|c| &c.ancestors)
            });
        let mut carried = Vec::new();
        // Only the rule for other authors carries a receipt (`can_carry`).
        if let (Ok(main), Some(head), Ok(authors)) = (&self.main, head.as_deref(), &authors)
            && !policy::gpt(authors)
        {
            let mut sources: Vec<&str> = [
                review_chain
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .and_then(|c| c.ancestors.last()),
                carry
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .filter(|m| m.head == head && m.main == *main)
                    .map(|m| &m.parent),
                same_patch
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .and_then(|p| p.ancestors.last()),
            ]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .filter(|source| *source != head)
            .collect();
            sources.sort_unstable();
            sources.dedup();
            for source in sources {
                let originals: Vec<Review> = evidence
                    .reviews
                    .iter()
                    .filter(|r| r.clean && r.head == source)
                    .cloned()
                    .collect();
                if originals.is_empty() {
                    continue;
                }
                let checked = Box::pin(self.phases.time(
                    "carried reviews",
                    policy::VerifiedReviews::check(
                        self.bus,
                        self.s,
                        self.forge,
                        repo,
                        pr,
                        (source, main),
                        (&originals, &originals, &BTreeSet::new()),
                    ),
                ))
                .await;
                // A carry rests on the evidence fold; an unread proof only
                // goes unreported.
                carried.extend(match checked {
                    Err(e) if !policy::stop_round(&e) => {
                        policy::Checked::unread(&originals, &e.to_string()).receipts
                    }
                    checked => checked?.receipts,
                });
            }
        }
        let threads = self
            .phases
            .time(
                "threads",
                self.threads(
                    pr,
                    head.as_deref(),
                    parent,
                    ancestors.map(Vec::as_slice).unwrap_or_default(),
                ),
            )
            .await;
        let owner_question = Box::pin(
            self.phases
                .time("owner question", self.owner_question(&pull)),
        )
        .await;
        Ok(Facts {
            repo: repo.to_owned(),
            pr,
            asked,
            pull,
            main: self.main.clone(),
            changes,
            comparison,
            merges,
            authors,
            simple,
            verified,
            receipts,
            carried,
            contributors,
            copies,
            evidence,
            carry,
            review_chain,
            same_patch,
            bases_on_main,
            bases_unread,
            verdicts,
            threads,
            owner_question,
            rest,
        })
    }

    async fn review_chain(
        &self,
        dir: &std::path::Path,
        head: &str,
        main: &str,
        candidates: &BTreeMap<&str, Verdict>,
        declared: &[hgl_ai_build_client::recipe::Generated],
        verdicts: &Read<Verdicts>,
    ) -> Read<Option<ReviewChain>> {
        let globals = &self.rules.global_paths;
        if self.repo == RECEIPT_CARRY_REPO
            && let Some(chain) = carry::review_in(dir, head, main, candidates, globals, &[]).await?
        {
            return Ok(Some(ReviewChain {
                head: head.into(),
                main: main.into(),
                ancestors: chain.ancestors,
                generated: None,
            }));
        }
        if declared.is_empty() {
            return Ok(None);
        }
        let paths = generated::paths(declared);
        let Some(g) = carry::review_in(dir, head, main, candidates, globals, &paths)
            .await?
            .and_then(|chain| chain.generated(declared))
        else {
            return Ok(None);
        };
        // The history is proven even if the build or its summary cannot be read.
        // Item 4 still checks every ancestor for unresolved threads.
        let proof = match verdicts {
            Err(e) => Err(e.clone()),
            Ok(v) => {
                let states = match v {
                    Verdicts::States(states) => states.as_slice(),
                    _ => &[],
                };
                Box::pin(generated::verify(
                    &g,
                    &self.trees,
                    Some(self.bus),
                    self.repo,
                    head,
                    main,
                    states,
                ))
                .await
                .map_err(|e| reason(&e))
            }
        };
        Ok(Some(ReviewChain {
            head: head.into(),
            main: main.into(),
            ancestors: g.ancestors,
            generated: Some((g.files, proof)),
        }))
    }

    /// The review threads that hold the head, as the gate counts them.
    async fn threads(
        &self,
        pr: u64,
        head: Option<&str>,
        parent: Option<&str>,
        chain: &[String],
    ) -> Read<Threads> {
        let head = head.ok_or("no head")?;
        let list = self
            .forge
            .review_threads(self.repo, pr)
            .await
            .map_err(|e| reason(&e))?;
        let t = crate::gate::unresolved_threads(&list, &self.s.review_bot);
        Ok(Threads {
            other: t.other,
            bot_at_head: t.bot_at(head),
            bot_at_parent: parent.map_or(0, |p| t.bot_at(p)),
            bot_on_chain: chain.iter().map(|at| t.bot_at(at)).sum(),
        })
    }

    /// With the owner bar, the gate's owner-question check over its whole scope.
    async fn owner_question(&self, pull: &Read<LandPull>) -> Read<Option<String>> {
        read_question(self.forge, self.s, self.bus, self.repo, &self.rules, pull).await
    }

    /// The tier label, the stack and the hosted checks at the head on `main`.
    async fn rest(&self, pr: u64, head: Option<&str>, pull: &Read<LandPull>) -> Rest {
        let at: Read<(&str, &str)> = match (&self.main, head) {
            (Err(e), _) => Err(format!("main not read: {e}")),
            (_, None) => Err("no head".into()),
            (Ok(main), Some(head)) => Ok((main.as_str(), head)),
        };
        let checks = match &at {
            Err(e) => Err(e.clone()),
            Ok((_, head)) => self
                .phases
                .time("checks", self.forge.commit_checks(self.repo, head))
                .await
                .map_err(|e| reason(&e)),
        };
        let predecessor = match &at {
            Err(e) => Err(e.clone()),
            Ok((main, head)) => self
                .phases
                .time(
                    "predecessor",
                    stack::predecessor_with_ranges(
                        self.forge,
                        self.repo,
                        pr,
                        head,
                        main,
                        stack::PredecessorContext {
                            position: None,
                            order: self.preference,
                        },
                        Some(&self.stack_ranges),
                    ),
                )
                .await
                .map_err(|e| reason(&e)),
        };
        let tier = match (pull, &at) {
            (Ok(p), _) if !policy::tiered(self.repo, &p.branch) => None,
            (Err(e), _) | (_, Err(e)) => Some(Err(e.clone())),
            (Ok(p), Ok((main, _))) => Some(
                Box::pin(self.phases.time(
                    "tier",
                    tier::for_landing_with_trees(
                        self.forge,
                        self.s,
                        self.repo,
                        &gate_pr(p),
                        main,
                        (Some(self.bus), self.registry().await),
                        None,
                    ),
                ))
                .await
                .map_err(|e| reason(&e)),
            ),
        };
        Rest {
            tier,
            dropped: head.is_some_and(|h| self.preference.dropped(pr, h)),
            predecessor,
            checks,
        }
    }

    async fn verdicts(
        &self,
        pr: u64,
        head: Option<&str>,
        comparison: &Read<Vec<ChangedPath>>,
    ) -> Read<Verdicts> {
        if self.rules.verdicts.is_empty() {
            return Ok(Verdicts::NoneRequired);
        }
        let main = self
            .main
            .as_deref()
            .map_err(|e| format!("main not read: {e}"))?;
        let head = head.ok_or("no head")?;
        // A release cut is gated on the nightly's steps whatever the exemption (hgl-ai#2441).
        if let Ok(changes) = comparison
            && crate::gate::every_path_matches(changes, &self.rules.verdicts_skip_paths)
            && !crate::gate::release::precedes_exemption(
                Some(self.bus),
                &self.trees,
                self.repo,
                head,
                main,
                None,
            )
            .await
        {
            return Ok(Verdicts::Skipped);
        }
        let mut states = Vec::new();
        for name in &self.rules.verdicts {
            let state = Box::pin(crate::builds::verdict_state_with(
                Some(self.bus),
                Requests::Landing(None),
                Some(&self.trees),
                self.repo,
                pr,
                name,
                head,
                main,
            ))
            .await
            .map_err(|e| reason(&e))?;
            states.push((name.clone(), state));
        }
        Ok(Verdicts::States(states))
    }

    async fn registry(&self) -> Option<&[hgl_ai_proto::TreeRecord]> {
        self.registry
            .get_or_init(|| {
                self.phases
                    .time("registry", crate::authors::whole_registry(self.bus))
            })
            .await
            .as_deref()
    }

    async fn pull(&self, pr: u64) -> Read<LandPull> {
        self.phases
            .time("pull", self.forge.land_pull(self.repo, pr))
            .await
            .map_err(|e| reason(&e))
    }
}

/// Use the coordinator's complete pull list and one fold of the notes across repositories.
/// Fetch only heads with a possible clean receipt. The caller retains the scratch repository
/// while this set of commits is unchanged.
#[derive(Default)]
pub(crate) struct RoundGit {
    commits: Vec<String>,
    dir: Option<tempfile::TempDir>,
}

impl RoundGit {
    async fn prepare(
        &mut self,
        forge: &impl Forge,
        s: &Settings,
        repo: &str,
        commits: Vec<String>,
    ) -> Read<&std::path::Path> {
        if self.commits != commits || self.dir.is_none() {
            let auth = crate::forge::fetch_auth(forge.git_read_token(), s, repo)
                .map_err(|e| reason(&e))?;
            let shas = commits.iter().map(String::as_str).collect::<Vec<_>>();
            self.dir = Some(
                history::fetch_commits_as(&s.clone_url_for(repo), &shas, auth.git_read())
                    .await
                    .map_err(|e| reason(&e))?,
            );
            self.commits = commits;
        }
        Ok(self.dir.as_ref().expect("prepared").path())
    }
}

fn capacity_rules(s: &Settings, repo: &str, rules: &crate::GateRules) -> Shared {
    // Capacity ignores holds and Land asks. Leave those lines unknown.
    Shared {
        owner: s.owner.clone(),
        controller: s.controller.clone(),
        receipt: rules.receipt,
        owner_bar: rules.owner_bar,
        batch_landing: s.batch_landing(repo),
        signoff_paths: rules.signoff_paths.clone(),
        owner_question_labels: rules.owner_question_labels.clone(),
        hosted: Hosted::of(rules),
        holds: Err("not read".into()),
        controller_hosts: Err("not read".into()),
        mode: Err("not read".into()),
        asks: Err("not read".into()),
    }
}

/// Re-read mutable Land inputs only. The caller has confirmed that the main
/// and head commits used for the Git proof and review bases have not moved.
/// A new receipt or objection is handled separately by the dispatch note fold.
pub(crate) async fn current_facts(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    main: &str,
    pull: &hgl_ai_proto::capacity::Pull,
) -> Result<(Shared, Facts)> {
    let rules = s.gate_rules(repo);
    let shared = capacity_rules(s, repo, &rules);
    let gather = Gather {
        preference: &Preference::for_gate(bus, repo, s.train_allowed(repo)).await?,
        forge,
        s,
        bus,
        repo,
        rules,
        main: Ok(main.to_owned()),
        git: Err("Git facts verified by coordinator".into()),
        evidence: &BTreeMap::new(),
        trees: LandingTrees::for_repo(s, repo, forge.git_read_token()),
        stack_ranges: stack::CommitRanges::default(),
        phases: Phases::default(),
        registry: Default::default(),
    };
    let current = gather.pull(pull.number).await;
    let mut facts = Box::pin(gather.facts(
        pull.number,
        Some(pull.head.clone()),
        current,
        FactsScope::Capacity,
    ))
    .await?;
    if pull.release.as_ref().is_some_and(|r| r.skipped_verdicts) {
        facts.verdicts = Ok(Verdicts::Skipped);
    }
    Ok((shared, facts))
}

pub(crate) async fn round_facts(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    round: &crate::forge::RepoRound,
    evidence: &BTreeMap<(String, u64), Evidence>,
    cache: &mut RoundGit,
) -> Result<(Shared, Vec<Facts>)> {
    let repo = &round.repo;
    let rules = s.gate_rules(repo);
    let shared = capacity_rules(s, repo, &rules);
    let main = round
        .main
        .clone()
        .filter(|m| check_head(m).is_ok())
        .ok_or_else(|| "unknown main".to_string());
    let pulls = round.pulls.as_deref().unwrap_or_default();
    let mut commits = pulls
        .iter()
        .filter(|p| {
            !p.draft
                && check_head(&p.head).is_ok()
                && evidence
                    .get(&(repo_key(repo), p.number))
                    .is_some_and(|e| e.reviews.iter().any(|r| r.clean && r.head == p.head))
        })
        .map(|p| p.head.clone())
        .collect::<Vec<_>>();
    if commits.is_empty() || main.is_err() {
        return Ok((shared, Vec::new()));
    }
    commits.extend(main.iter().cloned());
    commits.sort_unstable();
    commits.dedup();
    let git = cache.prepare(forge, s, repo, commits.clone()).await;
    let gather = Gather {
        preference: &Preference::for_gate(bus, repo, s.train_allowed(repo)).await?,
        forge,
        s,
        bus,
        repo,
        rules,
        main,
        git,
        evidence,
        trees: LandingTrees::for_repo(s, repo, forge.git_read_token()),
        stack_ranges: stack::CommitRanges::default(),
        phases: Phases::default(),
        registry: Default::default(),
    };
    let mut facts = Vec::new();
    for p in pulls
        .iter()
        .filter(|p| commits.contains(&p.head) && !p.draft)
    {
        let pull = gather.pull(p.number).await;
        facts.push(
            Box::pin(gather.facts(p.number, Some(p.head.clone()), pull, FactsScope::Capacity))
                .await?,
        );
    }
    Ok((shared, facts))
}

async fn read_question<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    rules: &crate::GateRules,
    pull: &Read<LandPull>,
) -> Read<Option<String>> {
    if !rules.owner_bar {
        return Ok(None);
    }
    let p = pull.as_ref().map_err(Clone::clone)?;
    owner_questions::check(
        forge,
        s,
        Some(bus),
        repo,
        &gate_pr(p),
        &rules.owner_question_labels,
        None,
    )
    .await
    .map(|q| q.map(|q| q.reason().to_owned()))
    .map_err(|e| reason(&e))
}

#[cfg(all(test, feature = "integration-tests"))]
pub(crate) mod dispatch_fixture {
    use std::sync::Arc;
    use tokio::sync::Barrier;

    tokio::task_local! {
        pub(crate) static BEFORE_GUARD: Arc<Barrier>;
        pub(crate) static BEFORE_APPROVAL_WRITE: Arc<Barrier>;
        pub(crate) static BEFORE_HOLDS: Arc<Barrier>;
        pub(crate) static AFTER_START_PUSH: Arc<Barrier>;
        pub(crate) static AFTER_DISPATCH_REQUIREMENTS: Arc<Barrier>;
        pub(crate) static AFTER_DISPATCH_READS: Arc<Barrier>;
        pub(crate) static REVIEW_GUARD_COMPLETE: Arc<Barrier>;
        pub(crate) static AFTER_REVIEW_CHECKS: Arc<Barrier>;
        pub(crate) static BEFORE_REVIEW_LEASE_REFRESH: Arc<Barrier>;
        pub(crate) static BEFORE_PRIMARY_CONFIRMATION: Arc<Barrier>;
        pub(crate) static OWNER_GUARD_COMPLETE: Arc<Barrier>;
        pub(crate) static OWNER_BEFORE_LEASE_REFRESH: Arc<Barrier>;
        pub(crate) static OWNER_BEFORE_SCOPED_HOLDS: Arc<Barrier>;
        pub(crate) static OWNER_BEFORE_FINAL_GUARD: Arc<Barrier>;
        pub(crate) static AFTER_DISPATCH_QUESTION: Arc<Barrier>;
        pub(crate) static OWNER_INBOX_SCANS: std::cell::RefCell<Vec<Vec<u64>>>;
    }

    pub(crate) async fn pause(point: &'static tokio::task::LocalKey<Arc<Barrier>>) {
        if let Ok(barrier) = point.try_with(Arc::clone) {
            barrier.wait().await;
            barrier.wait().await;
        }
    }
}

// Head, base, tree and gate settings are fixed throughout an attempt. Bind
// the mutable review inputs (including objections and sign-off) to the
// exact decision without fetching Git history again under the push fence.
fn review_digest(
    p: &LandPull,
    authors: &[Family],
    evidence: &Evidence,
    verified: Option<&policy::VerifiedReviews>,
) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let data = serde_json::to_vec(&(&p.branch, &p.labels, authors, evidence, verified))
        .expect("review evidence encodes");
    Sha256::digest(data).into()
}

mod owner_dispatch;
use owner_dispatch::OwnerDispatch;

/// Repeat items 1 and 7 after staging, using the same label and host scope.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn before_dispatch<F: Forge>(
    forge: &F,
    s: &Settings,
    guard: crate::guard::Guard<'_>,
    target: &crate::forge::LandingTarget,
    ask: super::service::CheckedAsk,
    main: &str,
    start_push: impl Future<Output = Result<()>> + Send,
    review: Option<&crate::gate::DispatchReview<'_>>,
) -> Result<()> {
    let bus = guard
        .bus()
        .ok_or_else(|| crate::invalid("missing Land ask hub"))?;
    let forge = crate::forge::Guarded::new(forge, guard);
    let repo = &target.repo;
    let rules = s.gate_rules(repo);
    let pull = Ok(Box::pin(forge.land_pull(repo, target.number)).await?);
    let question = Box::pin(read_question(&forge, s, bus, repo, &rules, &pull)).await;
    // Include the protected registration and request replay in the same
    // retention check as the owner review inbox scan.
    let owner_notes = if ask.owner.is_some() {
        Some(Box::pin(bus.notes_retention()).await?)
    } else {
        None
    };
    let (confirmed, owner) =
        Box::pin(ask.confirm(s, bus, repo, target.number, &target.head, main)).await?;
    let hosts = if owner.is_some() {
        bus.dispatch_hosts(chrono::Utc::now()).await?
    } else {
        bus.hosts().await?
    };
    #[cfg(all(test, feature = "integration-tests"))]
    dispatch_fixture::pause(&dispatch_fixture::BEFORE_GUARD).await;
    guard.check("dispatching the checked Land ask").await?;

    // All owner requests need the closing hosted, thread and question checks,
    // including work reviewed under the independent-family rule.
    let scoped_review = if let Some(review) = review.filter(|r| {
        owner.is_some()
            || (matches!(&r.facts.authors, Some(Ok(a)) if policy::gpt(a))
                && r.facts.receipts.is_some())
    }) {
        Some(
            Box::pin(review_dispatch::ReviewDispatch::capture(
                review, &forge, bus, repo, main,
            ))
            .await?,
        )
    } else if owner.is_some() {
        return Err(Error::LandingStopped(
            "missing owner dispatch review".into(),
        ));
    } else {
        None
    };
    // The scoped hold read is the dispatch decision. Bracket it with the
    // replay and its unchanged stream and tail so the ask was current at
    // that same read. Confirm continuous ownership across both reads.
    #[cfg(all(test, feature = "integration-tests"))]
    dispatch_fixture::pause(&dispatch_fixture::BEFORE_HOLDS).await;
    // Losing the lease during preflight must leave proof of staging alone.
    // Cross the durable submission boundary before the final hold and Notes
    // reads so a change during the write still stops the push.
    guard
        .confirm_lock("recording the primary push attempt")
        .await?;
    start_push.await?;
    #[cfg(all(test, feature = "integration-tests"))]
    dispatch_fixture::pause(&dispatch_fixture::AFTER_START_PUSH).await;
    guard.check("dispatching the checked Land ask").await?;
    let protection = if let Some(a) = owner.as_deref() {
        let dispatch = Box::pin(OwnerDispatch::capture(
            a,
            &forge,
            bus,
            s,
            &hosts,
            &pull,
            ask.owner_review,
        ))
        .await?;
        #[cfg(all(test, feature = "integration-tests"))]
        dispatch_fixture::pause(&dispatch_fixture::OWNER_BEFORE_SCOPED_HOLDS).await;
        Some(dispatch)
    } else {
        None
    };
    let scoped_hosts = scoped_review
        .as_ref()
        .map_or(hosts.as_slice(), |r| r.hosts.as_slice());
    let shared = Box::pin(shared_facts(bus, s, repo, &rules, scoped_hosts, Vec::new())).await?;
    let notes = bus.notes_retention().await?;
    if owner_notes.is_some_and(|before| before != notes)
        || notes.stream != confirmed.0
        || notes.last != confirmed.1
        || !(notes.first..=notes.last).contains(&ask.seq)
        || ask
            .owner
            .is_some_and(|(registration, _)| registration < notes.first)
    {
        return Err(Error::LandingStopped(
            "Notes changed before dispatch".into(),
        ));
    }
    for line in [
        pull_status(&pull, Some(&target.head)),
        holds_status(&pull, &question, &shared, owner.is_some()),
    ] {
        if line.status != Status::Holds {
            return Err(Error::LandingStopped(line.text()));
        }
    }
    let Some(review) = scoped_review.as_deref() else {
        return guard.confirm_lock("dispatching the checked Land ask").await;
    };
    let checks = review_dispatch::Checks {
        owner: protection.as_deref(),
        review,
        pull: &pull,
        question: &question,
        scope: &shared,
    };
    Box::pin(checks.finish(&forge, s, guard, notes)).await
}

mod review_dispatch;

async fn shared_facts(
    bus: &Bus,
    s: &Settings,
    repo: &str,
    rules: &crate::GateRules,
    hosts: &[HostRecord],
    asks: Vec<LandAsk>,
) -> Result<Shared> {
    let mode = bus.state_get("mode").await?.map(|e| e.value);
    let holds = bus.state_get(dispatch_hold::KEY).await?.map(|e| e.value);
    Ok(Shared {
        owner: s.owner.clone(),
        controller: s.controller.clone(),
        receipt: rules.receipt,
        owner_bar: rules.owner_bar,
        batch_landing: s.batch_landing(repo),
        signoff_paths: rules.signoff_paths.clone(),
        owner_question_labels: rules.owner_question_labels.clone(),
        hosted: Hosted::of(rules),
        holds: Holds::parse(holds.as_deref()),
        controller_hosts: Ok(controller_hosts(hosts, &s.controller)),
        mode: Ok(mode),
        asks: Ok(asks),
    })
}

mod candidates;
pub(crate) use candidates::{Candidate, Candidates, WAITING_TO_JOIN};
mod phases;
pub(crate) use phases::Phases;

/// The operator logs the merge without receipts. Save the Land decision
/// when publishing its ask, never when merely displaying a read-only check.
pub async fn record_ask_review(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    ask: &LandAsk,
    verified_main: Option<&str>,
) -> Result<()> {
    // A replacement must still own the revision it validated against. On
    // conflict refuse publication so a retry checks the new target afresh.
    let record = bus
        .state_get(&policy::SolApproval::key(&ask.repo, ask.pr))
        .await?;
    record_ask_review_at(forge, s, bus, ask, verified_main, record).await
}

pub(crate) async fn record_ask_review_at(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    ask: &LandAsk,
    verified_main: Option<&str>,
    record: Option<hgl_ai_bus::StateEntry>,
) -> Result<()> {
    let LandAsk { repo, pr, .. } = ask;
    let revision = record.as_ref().map_or(0, |r| r.revision);
    let saved = match &record {
        Some(entry) => serde_json::from_str::<Option<policy::SolApproval>>(&entry.value)
            .map_err(|_| crate::invalid("invalid Sol approval"))?,
        None => None,
    };
    let phases = Phases::labelled(format!("land ask {repo}#{pr} review record"));
    let result = Box::pin(record_ask_decision(
        forge,
        s,
        bus,
        ask,
        verified_main,
        (revision, saved),
        &phases,
    ))
    .await;
    tracing::info!(
        target: "hgl_ai_gh::land",
        "land ask {repo}#{pr} review record: {}",
        phases.summary()
    );
    phases.finish();
    result
}

async fn record_ask_decision(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    ask: &LandAsk,
    verified_main: Option<&str>,
    (revision, saved): (u64, Option<policy::SolApproval>),
    phases: &Phases,
) -> Result<()> {
    let LandAsk { repo, pr, head, .. } = ask;
    let mut asks = phases.time("queue", queue::history(bus, s)).await?;
    // The queue coalesces by head. The review decision also depends on
    // the base verified by the build citations (or live main without builds).
    let same_head = |a: &LandAsk| a.repo == *repo && a.pr == *pr && a.head == *head;
    let mut base = verified_main.map(str::to_owned);
    if asks.iter().any(same_head) {
        if base.is_none() {
            base = Some(forge.main_head(repo).await?);
        }
        if let Some(saved) = &saved
            && saved.head == *head
            && Some(&saved.main) == base.as_ref()
        {
            // This no-op skips the conditional write below. A replacement
            // during the queue read must still invalidate the duplicate.
            if bus
                .state_get(&policy::SolApproval::key(repo, *pr))
                .await?
                .is_none_or(|current| current.revision != revision)
            {
                return Err(crate::invalid("Land approval changed during duplicate ask"));
            }
            return Ok(());
        }
        // Only this replacement can ignore its own open ask at item 8.
        asks.retain(|a| !same_head(a));
    }
    let mut approval = None;
    if saved.is_some()
        || s.gate_rules(repo).receipt
            && phases
                .time("receipts", crate::gate::receipts(bus, s, repo, *pr))
                .await?
                .iter()
                .any(|r| {
                    r.receipt.head == *head
                        && r.receipt.verdict == Verdict::Clean
                        && policy::Model::parse(r.receipt.family, &r.receipt.model)
                            == Some(policy::Model::Sol)
                })
    {
        let (report, unread) = Box::pin(phases.time(
            "land check",
            check_with_asks(forge, s, bus, repo, *pr, Some(head), (asks, None)),
        ))
        .await?;
        // As the service defers on an unread input, the decision is not saved
        // on incomplete evidence, such as a peer whose pull could not be read.
        if let Some(source) = unread {
            return Err(crate::invalid(format!(
                "Land verification incomplete: a {source} read failed"
            )));
        }
        if let Some(base) = base
            && report.main.as_ref() != Some(&base)
        {
            return Err(crate::invalid(
                "main changed or unread after Land verification",
            ));
        }
        if report.outcome != Outcome::Ready {
            return Err(crate::invalid(format!(
                "Land verification changed: {}",
                report.summary
            )));
        }
        approval = report.sol;
    } else if revision != 0
        && let Some(verified) = verified_main
        && forge.main_head(repo).await? != verified
    {
        // A retry without retained Sol evidence must not clear a newer approval either.
        return Err(crate::invalid("main changed after Land verification"));
    }
    #[cfg(all(test, feature = "integration-tests"))]
    dispatch_fixture::pause(&dispatch_fixture::BEFORE_APPROVAL_WRITE).await;
    policy::SolApproval::record(bus, repo, *pr, revision, approval).await
}

/// Read every fact of `repo#pr` at `asked` (else its present head) and of the repository's
/// other open pull requests, and report. Writes nothing. A failed read of the pull request
/// itself or the hub is an error (the command's exit 10);
/// any other unread record is `missing`.
pub async fn check<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    pr: u64,
    asked: Option<&str>,
) -> Result<Report> {
    Ok(read_report(forge, s, bus, repo, pr, asked, None).await?.0)
}

// The command prints missing reads. An unattended pass also needs to tell
// an unavailable input from a verdict that has not arrived yet.
pub(super) async fn read_report<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    pr: u64,
    asked: Option<&str>,
    trigger: Option<(&LandAsk, LandPull)>,
) -> Result<(Report, Option<&'static str>)> {
    if let Some(asked) = asked {
        check_head(asked)
            .map_err(|_| Error::Invalid("HEAD must be a full 40-hex commit".into()))?;
    }
    let inputs = match trigger {
        Some((ask, pull)) => (vec![ask.clone()], Some(pull)),
        None => (queue::history(bus, s).await?, None),
    };
    Box::pin(check_with_asks(forge, s, bus, repo, pr, asked, inputs)).await
}

async fn check_with_asks(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    pr: u64,
    asked: Option<&str>,
    inputs: (Vec<LandAsk>, Option<LandPull>),
) -> Result<(Report, Option<&'static str>)> {
    // A target and its peers must never be judged under different orders or
    // against heads other than the ones listed (hgl-ai#2275). Retry a concurrent
    // edit or a moved head once, then fail closed under continued churn.
    let train = s.train_allowed(repo);
    let mut preference = Preference::for_gate(bus, repo, train).await?;
    for _ in 0..2 {
        let (report, moved) = Box::pin(scan(
            forge,
            s,
            bus,
            repo,
            pr,
            asked,
            inputs.clone(),
            &preference,
        ))
        .await?;
        let current = Preference::for_gate(bus, repo, train).await?;
        if current == preference && !moved {
            return Ok(report);
        }
        preference = current;
    }
    Err(Error::Locked(format!(
        "{repo}: landing order or an open head changed during land check"
    )))
}

#[allow(clippy::too_many_arguments)]
async fn scan(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    pr: u64,
    asked: Option<&str>,
    (asks, target): (Vec<LandAsk>, Option<LandPull>),
    preference: &Preference,
) -> Result<((Report, Option<&'static str>), bool)> {
    let asked = asked.map(str::to_ascii_lowercase);
    let rules = s.gate_rules(repo);
    let owner = target.as_ref().and_then(|_| asks.first()?.owner.clone());
    let phases = Phases::labelled(format!("land check {repo}#{pr}"));
    let started = tokio::time::Instant::now();
    let hosts = bus.hosts().await?;
    let shared = shared_facts(bus, s, repo, &rules, &hosts, asks).await?;
    phases.add("hub", started.elapsed());
    // Reuse the service's acknowledgement read. A second pull read here
    // could misclassify a late merge as a refusal and lose recovery.
    let target = match target {
        Some(pull) => pull,
        None => phases.time("pull", forge.land_pull(repo, pr)).await?,
    };
    let open = phases
        .time("open list", forge.open_pr_heads(repo))
        .await
        .map_err(|e| reason(&e));
    let evidence = Box::pin(phases.time(
        "evidence",
        read_scoped_evidence(
            bus,
            s,
            &Seats::from_hosts(&hosts),
            owner.as_ref().map(|a| &a.work.target),
        ),
    ))
    .await?;

    let url = s.clone_url_for(repo);
    let auth = crate::forge::fetch_auth(forge.git_read_token(), s, repo);
    let (main, git) = match &auth {
        Err(e) => (Err(reason(e)), Err(reason(e))),
        Ok(auth) => {
            let probe = tempfile::tempdir().map_err(crate::io_err("create Git scratch"))?;
            history::success(
                probe.path(),
                &[
                    "init",
                    "--bare",
                    "--quiet",
                    "--template=",
                    "--object-format=sha1",
                ],
                None,
            )
            .await?;
            let main = phases
                .time("main", remote_main(probe.path(), &url, auth.git_read()))
                .await;
            let git = match &main {
                Err(e) => Err(e.clone()),
                Ok(main) => {
                    let mut shas: Vec<&str> = vec![main, &target.head];
                    shas.extend(open.iter().flatten().map(|o| o.head.as_str()));
                    shas.extend(asked.as_deref());
                    shas.sort_unstable();
                    shas.dedup();
                    phases
                        .time(
                            "fetch",
                            history::fetch_commits_as(&url, &shas, auth.git_read()),
                        )
                        .await
                        .map_err(|e| reason(&e))
                }
            };
            (main, git)
        }
    };
    let validation = if let Some(a) = owner {
        let t = &a.work.target;
        let exact_tree = match &git {
            Ok(dir) if main.as_ref() == Ok(&t.main) => {
                history::merge_tree(dir.path(), &t.main, &t.head).await?
                    == Prediction::Clean(t.tree.clone())
            }
            _ => false,
        };
        Some(
            if bus.credential_role() != Some("lander")
                || t.repo != repo
                || t.pr != pr
                || asked.as_ref() != Some(&t.head)
                || !a.work.matches(forge, s, &target).await?
                || !crate::authors::registered(bus, t).await?
            {
                Err("owner attribution or task missing".into())
            } else if !exact_tree {
                Err("owner request base or tree changed".into())
            } else if !Box::pin(t.protected(bus, s)).await? {
                Err("owner request requires exact protected Linux and macOS passes".into())
            } else {
                Ok(())
            },
        )
    } else {
        None
    };
    // Every candidate ranks against the listed heads, so each pull read must
    // show its listed head, still open, and an open target must be listed. A
    // difference means a PR moved, opened or closed during the check.
    let moved = std::sync::atomic::AtomicBool::new(open.as_ref().is_ok_and(|open| {
        open.len() < OPEN_LIST_PAGE && !listed_as(&target, open.iter().find(|o| o.number == pr))
    }));
    let gather = Gather {
        preference,
        forge,
        s,
        bus,
        repo,
        main,
        git: git.as_ref().map(|d| d.path()).map_err(Clone::clone),
        trees: LandingTrees::for_repo(s, repo, forge.git_read_token()),
        // Every candidate ranks against the list its peers were chosen from, with
        // ranges read from the checkout that fetched those heads (hgl-ai#2275).
        stack_ranges: stack::CommitRanges::for_check(
            Some(format!("land check {repo}#{pr} range reads")),
            open.as_deref().ok(),
            git.as_ref().ok().map(|d| d.path()),
        ),
        phases: Phases::labelled(format!("land check {repo}#{pr} per call")),
        registry: Default::default(),
        evidence: &evidence,
        rules,
    };
    let target = phases.time(
        "target facts",
        gather.facts(pr, asked, Ok(target), FactsScope::Land),
    );
    let others = phases.time("peer facts", async {
        match open {
            Err(e) => Ok(Err(e)),
            Ok(open) if open.len() >= OPEN_LIST_PAGE => Ok(Err(format!(
                "{} open pull requests listed; the list may be cut short",
                open.len()
            ))),
            Ok(open) => {
                // Each peer waits on its own forge, Git and hub reads. Read several
                // at once so the whole check stays within the bridge exchange.
                let (gather, moved) = (&gather, &moved);
                let peers: Vec<_> = open
                    .iter()
                    .filter(|o| o.number != pr)
                    .map(|o| (o.number, o.clone()))
                    .map(|(number, listed)| async move {
                        // A failed read leaves the peer unread, which a decision refuses.
                        let pull = gather.pull(number).await;
                        if pull.as_ref().is_ok_and(|p| !listed_as(p, Some(&listed))) {
                            moved.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        Box::pin(gather.facts(number, None, pull, FactsScope::Land)).await
                    })
                    .collect();
                futures::stream::iter(peers)
                    .buffered(PEER_READS)
                    .collect::<Vec<_>>()
                    .await
                    .into_iter()
                    .collect::<Result<Vec<_>>>()
                    .map(Ok)
            }
        }
    });
    let (facts, others) = futures::join!(Box::pin(target), Box::pin(others));
    let (facts, others) = (facts?, others?);
    let moved = moved.into_inner();
    let (ranges, list_reads) = gather.stack_ranges.reads();
    tracing::info!(
        target: "hgl_ai_gh::land",
        "land check {repo}#{pr}: {:.2}s with {} peers{}; {}; per call: {}; range reads {} local, {} forge in {:.2}s; further open-list reads {list_reads}",
        started.elapsed().as_secs_f64(),
        others.as_ref().map_or(0, Vec::len),
        if moved { ", a head moved" } else { "" },
        phases.summary(),
        gather.phases.summary(),
        ranges.local,
        ranges.forge,
        ranges.spent.as_secs_f64(),
    );
    phases.finish();
    gather.phases.finish();
    gather.stack_ranges.finish();
    let unread = std::iter::once(&facts)
        .chain(others.iter().flatten())
        .find_map(|f| {
            if f.main.is_err()
                || f.merges.is_err()
                || f.changes.is_err()
                || f.carry.is_err()
                || f.review_chain.is_err()
                || f.same_patch.is_err()
            {
                Some("forge Git")
            } else if f.pull.is_err()
                || f.threads.is_err()
                || f.comparison.is_err()
                || f.rest.predecessor.is_err()
                || f.rest.checks.is_err()
                || matches!(f.rest.tier, Some(Err(_)))
            {
                Some("forge")
            } else if f.verdicts.is_err()
                || f.owner_question.is_err()
                || matches!(
                    &f.review_chain,
                    Ok(Some(ReviewChain {
                        generated: Some((_, Err(_))),
                        ..
                    }))
                )
            {
                Some("hub or forge")
            } else {
                None
            }
        })
        .or_else(|| others.is_err().then_some("forge pull list"))
        .or_else(|| shared.holds.is_err().then_some("hub"));
    Ok((
        (
            report_with_owner(&facts, &others, &shared, validation),
            unread,
        ),
        moved,
    ))
}

/// Whether a pull read agrees with the open list: open at its listed head, or
/// closed and absent from the list.
fn listed_as(pull: &LandPull, listed: Option<&crate::forge::OpenPrHead>) -> bool {
    let open = pull.state == "open" && !pull.merged;
    match listed {
        Some(listed) => open && listed.head == pull.head,
        None => !open,
    }
}

#[cfg(test)]
mod tests;
