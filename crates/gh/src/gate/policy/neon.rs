//! Authenticate original review receipts, including on hubs with shared intake.
use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_bus::{Bus, StreamNote};
use hgl_ai_proto::{
    Family, HostRecord, Kind, ReceiptKind, ReviewReceipt, Seat, Verdict, check_head, repo_key,
};

use hgl_ai_proto::review_facts::{self, Carry, Fact, MainFact, Proof, ProofFact};

use super::Model;
use crate::land::check::{Compared, Seats};
use crate::{Result, Settings};

mod confirmation;
mod requests;

fn reviewer_keys<'a>(s: &'a Settings, repo: &str) -> Option<&'a BTreeMap<String, String>> {
    s.gates.get(&repo_key(repo)).map(|g| &g.reviewer_keys)
}

/// A request needs a possible path to a usable receipt. The actual original
/// and its signature are checked independently when it arrives.
pub(crate) struct StageReviewers<'a> {
    pub hosts: &'a [HostRecord],
    pub bus: Option<&'a Bus>,
    pub repo: &'a str,
    pub settings: &'a Settings,
}

impl StageReviewers<'_> {
    fn available(&self, seat: &Seat) -> bool {
        !HostRecord::sleeping_seat(self.hosts, seat)
            && self
                .bus
                .and_then(|bus| bus.permits_note_sender(self.repo, seat))
                != Some(false)
    }

    pub fn eligible(&self, model: Model, seat: &Seat) -> bool {
        self.assigned(seat)
            && model.serves(self.hosts, seat)
            && self.can_publish_as(&self.settings.coord_seat)
    }

    pub(crate) fn can_publish_as(&self, sender: &Seat) -> bool {
        let s = self.settings;
        self.bus.is_none_or(|bus| {
            bus.permits_own_note_sender(self.repo, sender)
                .unwrap_or_else(|| {
                    s.review_publishers
                        .keys(&s.controller, &s.coord_seat)
                        .get(sender)
                        .is_some_and(|keys| {
                            bus.nkey_public()
                                .is_some_and(|signer| keys.contains(&signer))
                        })
                })
        })
    }

    // A manual assignment can use a reviewer outside the automatic preferences.
    pub fn assigned(&self, seat: &Seat) -> bool {
        let Some((host, _)) = reviewer(self.hosts, seat) else {
            return false;
        };
        self.available(seat)
            && self.bus.is_none_or(|bus| {
                bus.permits_note_sender(self.repo, seat).unwrap_or_else(|| {
                    let s = self.settings;
                    reviewer_keys(s, self.repo).is_some_and(|keys| keys.contains_key(seat.as_str()))
                        || (s.review_publishers.host(seat) == Some(host)
                            && s.review_publishers
                                .keys(&s.controller, &s.coord_seat)
                                .contains_key(seat))
                })
            })
    }
}

/// Even identical advertisements on different hosts are ambiguous.
fn reviewer<'a>(
    hosts: &'a [HostRecord],
    seat: &Seat,
) -> Option<(&'a str, &'a hgl_ai_proto::SeatRecord)> {
    let mut records = hosts
        .iter()
        .flat_map(|h| h.seats.iter().map(move |s| (h.host.as_str(), s)))
        .filter(|(_, s)| &s.seat == seat);
    let (host, first) = records.next()?;
    (first.role == hgl_ai_proto::Role::Reviewer
        && !first.model.trim().is_empty()
        && records.next().is_none())
    .then_some((host, first))
}

type Binding = (hgl_ai_proto::Runtime, Option<String>, String);

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct VerifiedReviews {
    reviews: BTreeMap<u64, Original>,
}

/// Why each candidate that gives no credit was refused. Verification stays
/// fail-closed; item 2 names each reason (hgl-ai#2526).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Refusals(BTreeMap<u64, (Seat, Refusal)>);

impl Refusals {
    /// A candidate refused before verification, unless already named.
    pub(crate) fn unbound(&mut self, seq: u64, seat: &Seat, why: &'static str) {
        self.0
            .entry(seq)
            .or_insert_with(|| (seat.clone(), Refusal::Unbound(why)));
    }
}

/// One refusal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) enum Refusal {
    /// Shared intake without a registry key for this publisher, and why.
    Authority(Seat, &'static str),
    /// The review request's signature does not match its sender's registry key.
    Assigner(Seat),
    /// Any other binding, assignment or identity check.
    Unbound(&'static str),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Authority(seat, why) => write!(f, "no publisher authority for {seat} ({why})"),
            Self::Assigner(seat) => write!(
                f,
                "the review request signature does not match the registry key of {seat}"
            ),
            Self::Unbound(why) => f.write_str(why),
        }
    }
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// ROLE-11 ordinary carry of a full review whose head is unchanged while
/// main moved (hgl-ai#2526, hgl-ai#606): the reviewed main is on main and
/// main's changes since touch no file the head changes and no global path,
/// and the head holds no commit main took since (so the merge base is the
/// reviewed one).
/// The forge answers from Git; the landing tree's builds are judged apart.
async fn main_carries(
    (forge, compared): (&impl crate::forge::Forge, &Compared),
    repo: &str,
    head: &str,
    reviewed: &str,
    main: &str,
    global: &[String],
) -> Result<std::result::Result<(), String>> {
    if reviewed == main {
        return Ok(Ok(()));
    }
    if check_head(reviewed).is_err() || check_head(main).is_err() || check_head(head).is_err() {
        return Ok(Err("not a full commit".into()));
    }
    let unread = |e: crate::Error| -> Result<std::result::Result<(), String>> {
        if super::stop_round(&e) {
            return Err(e);
        }
        Ok(Err(format!(
            "carry not read: {}",
            hgl_ai_proto::redact::single_line(&crate::precheck::redact(&e.to_string()), 200)
        )))
    };
    match compared.is_ancestor(forge, repo, reviewed, main).await {
        Ok(true) => {}
        Ok(false) => return Ok(Err(format!("{} is not on main", short(reviewed)))),
        Err(e) => return unread(e),
    }
    // The head must share only the reviewed main's history with main. If it
    // holds a commit main took since, the merge base moves, and main's endpoint
    // diff no longer shows what the merge drops: a change main took and then
    // reverted can leave no endpoint path yet undo reviewed lines.
    let mut ranges = Vec::new();
    for base in [reviewed, main] {
        match compared.unlanded_commits(forge, repo, base, head).await {
            Ok(commits) => ranges.push(commits),
            Err(crate::Error::IncompleteComparison(_)) => {
                return Ok(Err("commit history not known whole".into()));
            }
            Err(e) => return unread(e),
        }
    }
    if ranges[0] != ranges[1] {
        return Ok(Err(
            "the head holds commits main took since the review".into()
        ));
    }
    let mut lists = Vec::new();
    for (base, to) in [(main, head), (reviewed, main)] {
        match compared.files(forge, repo, base, to).await {
            Ok(files) => lists.push(files),
            Err(crate::Error::IncompleteComparison(_)) => {
                return Ok(Err("file lists not known whole".into()));
            }
            Err(e) => return unread(e),
        }
    }
    let (mine, theirs) = (&lists[0], &lists[1]);
    if mine.is_empty() {
        return Ok(Err("the head changes no file against main".into()));
    }
    let moved: Vec<_> = theirs
        .iter()
        .filter(|t| mine.contains(t) || global.iter().any(|g| t.starts_with(g.as_str())))
        .take(3)
        .map(|t| crate::precheck::redact(t))
        .collect();
    if !moved.is_empty() {
        return Ok(Err(hgl_ai_proto::redact::single_line(
            &format!("main changed {}", moved.join(" ")),
            256,
        )));
    }
    // A rename on main's side of the merge base carries the head's edits to
    // another path, which main may change later: x renamed to y before the
    // review, then y edited. The comparison shows a rename as a removal, so
    // a removal of a head path, or of a path in a head file's directory
    // (directory renames), is no proof (hgl-ai#2526).
    let since_base = match compared.changes(forge, repo, head, main).await {
        Ok(changes) => changes,
        Err(crate::Error::IncompleteComparison(_)) => {
            return Ok(Err("file lists not known whole".into()));
        }
        Err(e) => return unread(e),
    };
    let renamed: Vec<_> = since_base
        .iter()
        .filter_map(|c| match c.status.as_str() {
            "removed" | "deleted" => Some(c.path.as_str()),
            "renamed" | "copied" => c.previous_path.as_deref(),
            _ => None,
        })
        .filter(|gone| mine.iter().any(|path| moves_with(path, gone)))
        .take(3)
        .map(crate::precheck::redact)
        .collect();
    if renamed.is_empty() {
        Ok(Ok(()))
    } else {
        Ok(Err(hgl_ai_proto::redact::single_line(
            &format!("main moved or removed {}", renamed.join(" ")),
            256,
        )))
    }
}

/// Whether a merge can move `path` when main removes `gone`: the same path,
/// or a path in `path`'s directory, which Git's directory rename detection
/// follows. A file at the top level moves only with itself.
fn moves_with(path: &str, gone: &str) -> bool {
    path == gone
        || path
            .rsplit_once('/')
            .is_some_and(|(dir, _)| gone.strip_prefix(dir).is_some_and(|r| r.starts_with('/')))
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct Original {
    receipt: ReviewReceipt,
    binding: Option<Binding>,
    assignment: Option<u64>,
    confirmation: Option<u64>,
    /// How the record is authenticated: `sender`, `key` or `bridge`.
    proof: Proof,
    /// The registry keys this proof rests on, kept with it so that only
    /// credited proofs guard the dispatch (hgl-ai#2588).
    #[serde(skip)]
    pins: BTreeMap<Seat, Vec<String>>,
}

/// Keep the registry keys of `seat` that a proof rests on.
fn keep_pin(
    pins: &mut BTreeMap<Seat, Vec<String>>,
    publishers: &BTreeMap<Seat, Vec<String>>,
    seat: &Seat,
) {
    if let Some(keys) = publishers.get(seat) {
        pins.insert(seat.clone(), keys.clone());
    }
}

/// Only restricted intake or an independently resolved public user can
/// authenticate a shared note. A self-advertised signer is never authority.
async fn authenticated(
    bus: &Bus,
    keys: &BTreeMap<Seat, Vec<String>>,
    item: &StreamNote,
) -> Result<bool> {
    if item.signed_sender() {
        return Ok(true);
    }
    let Some(key) = keys.get(&item.note.sender) else {
        return Ok(false);
    };
    Ok(bus.signed_note(item.seq, key).await?.as_ref() == Some(&item.note))
}

fn checkout_matches(
    request: &StreamNote,
    r: &ReviewReceipt,
    checkout: Option<&hgl_ai_proto::ReviewCheckout>,
) -> bool {
    let n = &request.note;
    let Some(stamp) = &n.review else { return false };
    if n.head.as_ref() != Some(&r.head) || stamp.review_base != r.review_base {
        return false;
    }
    let base = n.base.as_deref().unwrap_or("main");
    match checkout {
        Some(c) => {
            c.request == request.seq
                && c.main == r.main
                && (c.base == format!("origin/{base}")
                    || (c.base == base && (check_head(base).is_err() || base == c.main)))
        }
        // Pre-stamp statements can only attest an unambiguous full review.
        None => base == "main" && r.review_base.is_none(),
    }
}

struct Assignment {
    request: StreamNote,
    current: bool,
}

/// The assignment lookup, with the sender of the request this turn names
/// that failed authentication: the checkout's request, or without a checkout
/// the latest earlier request at the same head (hgl-ai#2526).
#[derive(Default)]
struct Lookup {
    found: Option<Assignment>,
    unauthenticated: Option<Seat>,
}

/// Bind the request in force at the original's sequence. Later assignments
/// end its authority for live proof without changing the historical answer.
async fn assignment(
    bus: &Bus,
    s: &Settings,
    r: &ReviewReceipt,
    seq: u64,
    checkout: Option<&hgl_ai_proto::ReviewCheckout>,
    keys: &BTreeMap<Seat, Vec<String>>,
) -> Result<Lookup> {
    let mut from = 1;
    let mut found = None;
    let mut same_head = 0;
    let mut unauthenticated = None;
    while let (notes, Some(last)) = bus
        .read_page(std::slice::from_ref(&r.reviewer), from, 512)
        .await?
    {
        for item in notes {
            let n = &item.note;
            if n.kind != Kind::Review
                || (n.sender != s.controller && n.sender != s.coord_seat)
                || n.recipient != r.reviewer
                || n.issue != r.pr
                || n.repo.as_deref() != Some(&r.repo)
            {
                continue;
            }
            if !authenticated(bus, keys, &item).await? {
                let named = match checkout {
                    Some(c) => item.seq == c.request,
                    None => item.seq < seq && n.head.as_ref() == Some(&r.head),
                };
                if named {
                    unauthenticated = Some(n.sender.clone());
                }
                continue;
            }
            if item.seq >= seq {
                return Ok(Lookup {
                    found: found.map(|request| Assignment {
                        request,
                        current: false,
                    }),
                    unauthenticated,
                });
            }
            if n.head.as_ref() == Some(&r.head) {
                same_head += 1;
            }
            // A statement without a task sequence cannot distinguish two turns.
            found = ((checkout.is_some() || same_head == 1)
                && checkout_matches(&item, r, checkout))
            .then_some(item);
        }
        from = last + 1;
    }
    Ok(Lookup {
        found: found.map(|request| Assignment {
            request,
            current: true,
        }),
        unauthenticated,
    })
}

fn binding(hosts: &[HostRecord], r: &ReviewReceipt) -> Option<Binding> {
    reviewer(hosts, &r.reviewer)
        .filter(|(_, s)| s.family == r.family && s.model == r.model)
        .map(|(host, s)| (s.runtime, s.effort.clone(), host.to_owned()))
}

enum Purpose<'a> {
    /// `own`: verify each source as its own reviewer's, whatever seat a
    /// candidate names (the facts check, hgl-ai#2588).
    Gate {
        main: &'a str,
        own: bool,
    },
    History {
        finding: u64,
    },
    PriorScope,
}

struct Completion {
    family: Family,
    owner_approval: Option<u64>,
    published_at: Option<i64>,
    main: String,
    assignment: Option<u64>,
    // Full reviews name the main they reviewed. A delta omits its base
    // and cannot resolve a finding until that base is on actual main.
    review_base: Option<String>,
}

#[derive(Default)]
struct Verification {
    // Scheduling can renew a completed review that lost its live binding.
    // Only current originals may supply coverage, prior scope or landing credit.
    // An independent direct original can resolve findings without proving
    // that a particular assignment was completed.
    completed: BTreeMap<u64, Completion>,
    current: Option<VerifiedReviews>,
    /// Gate only: verified originals the rule takes no credit from, full
    /// reviews of an earlier main and findings, each with its own pins.
    uncredited: BTreeMap<u64, Original>,
    refused: Refusals,
    /// Gate only: each bound original read, verified or not.
    seen: BTreeMap<u64, Seen>,
}

/// A bound original as recorded, with its live seat's runtime.
struct Seen {
    receipt: ReviewReceipt,
    effort: Option<String>,
    /// The runtime of the live seat that serves the original's family and model.
    runtime: Option<hgl_ai_proto::Runtime>,
    /// An original review delivery of this pull request and head.
    ours: bool,
    /// The bridge stamped the original's role, family and model.
    stamped: bool,
    /// The stamp says what the receipt says, on the original delivery of
    /// this pull request, head and reviewer.
    source: bool,
    /// Every live record of the seat is a reviewer of that family and model.
    live: bool,
    /// The bridge stamped an effort some live record of the seat does not
    /// serve. Every record counts: a seat on two hosts has no binding.
    effort_conflict: bool,
}

/// One fact record for each original receipt at the head, for every author
/// (hgl-ai#2526, comment 90732 section 3), and the verified originals the
/// unchanged GPT-only rule takes.
#[derive(Debug, Clone, Default)]
pub(crate) struct Checked {
    pub verified: Option<VerifiedReviews>,
    pub receipts: Vec<review_facts::Receipt>,
    /// Each copy rejected on its own, and why: it does not say what its
    /// retained source says, or no original review of this pull request
    /// and head backs it. The source's record and credit stand.
    pub copies: Vec<(crate::land::check::Review, &'static str)>,
}

impl Checked {
    /// Each original refused, when the proofs could not be read.
    /// One record per source, in source order.
    pub(crate) fn unread(originals: &[crate::land::check::Review], why: &str) -> Self {
        let why = hgl_ai_proto::redact::single_line(
            &format!("not verified: {}", crate::precheck::redact(why)),
            200,
        );
        let mut by_seq = BTreeMap::new();
        for c in originals {
            by_seq
                .entry(c.seq)
                .or_insert_with(|| unread_fact(c, ProofFact::Refused(why.clone())));
        }
        Self {
            verified: None,
            receipts: by_seq.into_values().collect(),
            copies: Vec::new(),
        }
    }
}

fn verdict_of(clean: bool) -> &'static str {
    if clean {
        Verdict::Clean
    } else {
        Verdict::Findings
    }
    .as_str()
}

fn carry_of(review_base: Option<&str>) -> Carry {
    if review_base.is_some() {
        Carry::Delta
    } else {
        Carry::Exact
    }
}

/// An original whose retained source was not read: its record from the
/// evidence fold alone.
fn unread_fact(c: &crate::land::check::Review, proof: ProofFact) -> review_facts::Receipt {
    review_facts::Receipt {
        seq: c.seq,
        seat: c.reviewer.clone(),
        family: c.family.as_str().to_owned(),
        model: c.model.clone(),
        effort: Fact::Unknown("not read".into()),
        runtime: Fact::Unknown("not read".into()),
        verdict: verdict_of(c.clean).to_owned(),
        proof,
        main: MainFact::NotCarried("the original was not read".into()),
        carry: carry_of(c.review_base.as_deref()),
    }
}

/// Whether the evidence fold's copy says what its retained source says.
fn copy_matches(c: &crate::land::check::Review, r: &ReviewReceipt) -> bool {
    c.reviewer == r.reviewer.as_str()
        && c.family == r.family
        && c.model == r.model
        && c.head.eq_ignore_ascii_case(&r.head)
        && c.clean == (r.verdict == Verdict::Clean)
        && c.review_base.as_deref().map(str::to_ascii_lowercase)
            == r.review_base.as_deref().map(str::to_ascii_lowercase)
}

/// Whether the GPT-only rule takes the original: an authenticated sender,
/// pinned key or registered bridge, of the current main or a delta whose
/// base the caller checks against main. The rule is unchanged (hgl-ai#2588).
pub(crate) fn verified_fact(fact: &review_facts::Receipt) -> bool {
    fact.verdict == Verdict::Clean.as_str()
        && matches!(
            fact.proof,
            ProofFact::Proven {
                kind: Proof::Sender | Proof::Key | Proof::Bridge,
                ..
            }
        )
        && (fact.main == MainFact::Current || fact.carry == Carry::Delta)
}

/// Why the rule takes no credit from the original, or `None` when it does.
/// `verified`: the GPT-only rule; otherwise the evidence fold decides and the
/// proof is reported only. A finding is never refused: it blocks.
pub(crate) fn refusal(fact: &review_facts::Receipt, verified: bool) -> Option<String> {
    if fact.verdict != Verdict::Clean.as_str() || !verified {
        return None;
    }
    let (kind, note) = match &fact.proof {
        ProofFact::Refused(why) => return Some(why.clone()),
        ProofFact::Proven { kind, note } => (*kind, note),
    };
    if verified_fact(fact) {
        return None;
    }
    let proof = match note {
        Some(note) => format!("proof {} ({note})", kind.as_str()),
        None => format!("proof {}", kind.as_str()),
    };
    Some(match (&fact.main, kind) {
        (_, Proof::Stamp) | (MainFact::Current, _) => proof,
        (MainFact::Disjoint, _) => format!("{proof}; main moved since the review (disjoint)"),
        (MainFact::NotCarried(why), _) => format!("{proof}; {why}"),
    })
}

/// The stamp note for a refusal of the stronger proofs: the cause alone
/// when it concerns the reviewer's own publisher.
fn stamp_note(seat: &Seat, why: &Refusal) -> String {
    match why {
        Refusal::Authority(publisher, cause) if publisher == seat => (*cause).to_owned(),
        why => why.to_string(),
    }
}

impl VerifiedReviews {
    #[cfg(test)]
    pub fn fixture(reviews: impl IntoIterator<Item = (u64, ReviewReceipt)>) -> Self {
        Self {
            reviews: reviews
                .into_iter()
                .map(|(seq, receipt)| {
                    (
                        seq,
                        Original {
                            receipt,
                            binding: None,
                            assignment: None,
                            confirmation: None,
                            proof: Proof::Sender,
                            pins: BTreeMap::new(),
                        },
                    )
                })
                .collect(),
        }
    }

    /// Whether the registry keys every credited proof rests on still hold.
    pub(crate) fn publishers_current(&self, s: &Settings) -> bool {
        let mut pins = self.reviews.values().flat_map(|o| &o.pins).peekable();
        if pins.peek().is_none() {
            return true;
        }
        let live = s.review_publishers.keys(&s.controller, &s.coord_seat);
        pins.all(|(seat, keys)| live.get(seat) == Some(keys))
    }

    pub async fn read<'a>(
        bus: &Bus,
        s: &Settings,
        repo: &str,
        pr: u64,
        (head, main): (&str, &str),
        candidates: impl Iterator<Item = (u64, &'a str)> + Send,
    ) -> Result<Option<Self>> {
        Ok(Box::pin(Self::verify(
            bus,
            s,
            repo,
            pr,
            head,
            candidates,
            Purpose::Gate { main, own: false },
        ))
        .await?
        .current)
    }

    /// The verification of [`Self::read`] for each original at the head, for
    /// every author: one fact record per retained source, every field taken
    /// from that source. Eligibility, such as an author seat, is the
    /// caller's and never changes a proof.
    ///
    /// `sources`: the original deliveries the evidence fold read, of which
    /// `deliveries` holds every one with its copies. An original that is gone
    /// by its reread keeps an unread, refused record; a sequence of copies
    /// alone has none.
    ///
    /// `rule`: the (source, reviewer) pairs [`Self::read`] is given for the
    /// unchanged rule. `verified` is what it gives for them, so the rule, its
    /// dispatch digest and the gate decide the same source. A copy that does
    /// not match its source is rejected on its own (`Checked::copies`).
    ///
    /// `compared`: the comparisons of this repository's commits already read.
    pub async fn check(
        bus: &Bus,
        s: &Settings,
        (forge, compared): (&impl crate::forge::Forge, &Compared),
        repo: &str,
        pr: u64,
        (head, main): (&str, &str),
        (sources, deliveries, rule): (
            &[crate::land::check::Review],
            &[crate::land::check::Review],
            &BTreeSet<(u64, String)>,
        ),
    ) -> Result<Checked> {
        let mut by_seq = BTreeMap::<u64, Vec<&crate::land::check::Review>>::new();
        for c in deliveries {
            by_seq.entry(c.seq).or_default().push(c);
        }
        // One candidate per source, verified as its own reviewer's: no copy's
        // seat changes what the source records (hgl-ai#2588).
        let pairs: Vec<(u64, &str)> = by_seq
            .iter()
            .map(|(seq, copies)| (*seq, copies[0].reviewer.as_str()))
            .collect();
        let found = Box::pin(Self::verify(
            bus,
            s,
            repo,
            pr,
            head,
            pairs.into_iter(),
            Purpose::Gate { main, own: true },
        ))
        .await?;
        let global = &s.gate_rules(repo).global_paths;
        let mut proven = BTreeMap::<String, std::result::Result<(), String>>::new();
        let mut receipts = Vec::new();
        let mut conflicting = Vec::new();
        for (seq, copies) in &by_seq {
            let why = || match found.refused.0.get(seq) {
                Some((seat, why)) => stamp_note(seat, why),
                None => "not verified".to_owned(),
            };
            // Only an original review of this pull request and head has a
            // record here; a delivery it does not back is a copy. An
            // original the fold read but its reread did not find keeps its
            // record, refused and unread.
            let source = sources.iter().find(|c| c.seq == *seq);
            let unbacked = match found.seen.get(seq) {
                None if let Some(source) = source => {
                    receipts.push(unread_fact(
                        source,
                        ProofFact::Refused(format!("not verified: {}", why())),
                    ));
                    conflicting.extend(
                        copies
                            .iter()
                            .filter(|c| **c != source)
                            .map(|c| ((*c).clone(), "its original was not read")),
                    );
                    continue;
                }
                None => Some("no bound original review backs it"),
                Some(seen) if !seen.ours => {
                    Some("its original is not a review of this pull request and head")
                }
                Some(_) => None,
            };
            if let Some(why) = unbacked {
                conflicting.extend(copies.iter().map(|c| ((*c).clone(), why)));
                continue;
            }
            let seen = &found.seen[seq];
            let reviewed = seen.receipt.main.clone();
            let main_fact = if reviewed == main {
                MainFact::Current
            } else {
                if !proven.contains_key(&reviewed) {
                    let carry = Box::pin(main_carries(
                        (forge, compared),
                        repo,
                        head,
                        &reviewed,
                        main,
                        global,
                    ))
                    .await?;
                    proven.insert(reviewed.clone(), carry);
                }
                match &proven[&reviewed] {
                    Ok(()) => MainFact::Disjoint,
                    Err(why) => MainFact::NotCarried(format!(
                        "reviewed main {} and main has moved; not carried: {why}",
                        short(&reviewed)
                    )),
                }
            };
            let r = &seen.receipt;
            let original = found
                .current
                .as_ref()
                .and_then(|p| p.reviews.get(seq))
                .or_else(|| found.uncredited.get(seq));
            // `stamp` needs the bridge's stamp and the live seat record to
            // agree; anything less is refused with its cause.
            conflicting.extend(
                copies
                    .iter()
                    .filter(|c| !copy_matches(c, r))
                    .map(|c| ((*c).clone(), "it does not match its original")),
            );
            let proof = if let Some(o) = original {
                ProofFact::Proven {
                    kind: o.proof,
                    note: None,
                }
            } else if !seen.stamped {
                ProofFact::Refused(format!("no stamp (a legacy receipt); {}", why()))
            } else if !seen.source {
                ProofFact::Refused(format!(
                    "the stamp is not on the original of this pull request and head; {}",
                    why()
                ))
            } else if !seen.live {
                ProofFact::Refused(format!(
                    "the live seat record does not match the stamp; {}",
                    why()
                ))
            } else if seen.effort_conflict {
                ProofFact::Refused(format!(
                    "the stamped effort is not the effort of the live seat; {}",
                    why()
                ))
            } else {
                ProofFact::Proven {
                    kind: Proof::Stamp,
                    note: Some(why()),
                }
            };
            receipts.push(review_facts::Receipt {
                seq: *seq,
                seat: r.reviewer.to_string(),
                family: r.family.as_str().to_owned(),
                model: r.model.clone(),
                effort: match &seen.effort {
                    Some(effort) => Fact::Known(effort.clone()),
                    None => Fact::Unknown("not recorded".into()),
                },
                runtime: match seen.runtime {
                    Some(runtime) => Fact::Known(runtime.as_str().to_owned()),
                    None => Fact::Unknown("no live seat serves its family and model".into()),
                },
                verdict: r.verdict.as_str().to_owned(),
                proof,
                main: main_fact,
                carry: carry_of(r.review_base.as_deref()),
            });
        }
        let verified = found.current.and_then(|mut proof| {
            proof
                .reviews
                .retain(|seq, o| rule.contains(&(*seq, o.receipt.reviewer.to_string())));
            (!proof.reviews.is_empty()).then_some(proof)
        });
        Ok(Checked {
            verified,
            receipts,
            copies: conflicting,
        })
    }

    // Historical verification checks the original checkout at its own main.
    // Only prompt history can use findings, and requires a stamped checkout.
    async fn verify<'a>(
        bus: &Bus,
        s: &Settings,
        repo: &str,
        pr: u64,
        head: &str,
        candidates: impl Iterator<Item = (u64, &'a str)> + Send,
        purpose: Purpose<'_>,
    ) -> Result<Verification> {
        let mut candidates = candidates.peekable();
        if check_head(head).is_err()
            || matches!(purpose, Purpose::Gate { main: m, .. } if check_head(m).is_err())
            || candidates.peek().is_none()
        {
            return Ok(Verification::default());
        }
        let generation = bus.notes_tail().await?.0;
        let hosts = bus.dispatch_hosts(chrono::Utc::now()).await?;
        let seats = Seats::from_hosts(&hosts);
        let keys = reviewer_keys(s, repo);
        let publishers = s.review_publishers.keys(&s.controller, &s.coord_seat);
        let mut proof = Self::default();
        let mut completed = BTreeMap::new();
        let mut uncredited = BTreeMap::new();
        let mut refused = Refusals::default();
        let mut seen = BTreeMap::new();
        let gate = matches!(purpose, Purpose::Gate { .. });
        let own = matches!(purpose, Purpose::Gate { own: true, .. });
        for (seq, reviewer) in candidates {
            if seq == 0 || proof.reviews.contains_key(&seq) || uncredited.contains_key(&seq) {
                continue;
            }
            let (notes, _) = bus.read_page(&s.review_inboxes(), seq, 1).await?;
            let seat = || Seat::new(reviewer).ok();
            let Some(item) = notes.first().filter(|item| item.seq == seq) else {
                if let (true, Some(seat)) = (gate, seat()) {
                    refused.unbound(seq, &seat, "the original is not in the review inboxes");
                }
                continue;
            };
            let note = &item.note;
            // Bound as the evidence fold and the gate bind it; shared intake
            // still needs its task envelope below, after its record.
            let owner = s.owner_for(repo);
            let Some(r) = crate::state::bound_receipt(owner, note, note.recipient == s.controller)
            else {
                if let (true, Some(seat)) = (gate, seat()) {
                    refused.unbound(seq, &seat, "the original is not a bound review receipt");
                }
                continue;
            };
            // The facts check takes each source as its own reviewer's: a
            // candidate naming another seat is a copy's claim (hgl-ai#2588).
            let reviewer = if own { r.reviewer.as_str() } else { reviewer };
            let pin = keys.and_then(|k| k.get(r.reviewer.as_str()));
            let shared = !item.signed_sender() && pin.is_none();
            // Fact ownership and stamp reporting take the repository as the
            // evidence fold keys it; credit keeps the strict match below.
            let same_repo = repo_key(&r.repo) == repo_key(repo);
            if gate {
                seen.insert(
                    seq,
                    Seen {
                        ours: r.kind == ReceiptKind::Review
                            && same_repo
                            && r.pr == pr
                            && r.head == head
                            && crate::state::forwarded_from(item.msg_id.as_deref()).is_none(),
                        receipt: r.clone(),
                        effort: note.receipt_effort.clone(),
                        runtime: binding(&hosts, &r).map(|(runtime, _, _)| runtime),
                        stamped: note.receipt_identity.is_some(),
                        // A stamp proves nothing of another delivery,
                        // pull request or head.
                        source: Seats::review_stamp_matches(note, &r)
                            && same_repo
                            && r.pr == pr
                            && r.head == head
                            && item.msg_id.as_ref() == Some(&note.msg_id())
                            && crate::state::forwarded_from(item.msg_id.as_deref()).is_none(),
                        live: seats.live_reviewer(&r),
                        effort_conflict: note.receipt_effort.as_ref().is_some_and(|stamped| {
                            hosts
                                .iter()
                                .flat_map(|h| &h.seats)
                                .filter(|s| s.seat == r.reviewer)
                                .any(|s| s.effort.as_ref() != Some(stamped))
                        }),
                    },
                );
            }
            // Record why a gate candidate gives no credit, then skip it.
            macro_rules! refuse {
                ($why:expr) => {{
                    if gate {
                        refused.0.insert(seq, (r.reviewer.clone(), $why));
                    }
                    continue;
                }};
            }
            // Shared intake binds only by its task envelope (hgl-ai#2335).
            if shared
                && note.recipient == s.controller
                && crate::state::bound_receipt(owner, note, false).is_none()
            {
                refuse!(Refusal::Unbound(
                    "shared intake without the task envelope of its pull request"
                ));
            }
            let mut live = binding(&hosts, &r).filter(|live| {
                seats.accepts_review(item, &r)
                    && ((note.receipt_checkout.is_none() && note.receipt_effort.is_none())
                        || note.receipt_effort == live.1)
            });
            if live.is_none() && !matches!(purpose, Purpose::History { .. }) {
                refuse!(Refusal::Unbound(
                    "the live seat of the reviewer does not serve this family, model and effort"
                ));
            }
            // A full review of an earlier main is verified at the main it
            // reviewed. Its `main` fact is proved apart (hgl-ai#2526).
            let stale = matches!(purpose, Purpose::Gate { main: m, .. } if r.review_base.is_none() && r.main != m);
            let main = match purpose {
                Purpose::Gate { main, .. } if !stale => main,
                Purpose::Gate { .. } | Purpose::History { .. } | Purpose::PriorScope => &r.main,
            };
            // The caller checks delta ancestry against actual main. A full
            // review must name that main directly. The gate authenticates a
            // finding for its record; it never gives credit.
            if r.repo != repo
                || r.pr != pr
                || r.head != head
                || (r.review_base.is_none() && r.main != main)
                || r.reviewer.as_str() != reviewer
                || (matches!(purpose, Purpose::History { .. }) && r.verdict != Verdict::Clean)
                || (matches!(purpose, Purpose::PriorScope)
                    && (note.receipt_checkout.is_none() || note.receipt_identity.is_none()))
                || note
                    .receipt_checkout
                    .as_ref()
                    .is_some_and(|c| c.main != r.main || c.stream.as_ref() != Some(&generation))
                || crate::state::forwarded_from(item.msg_id.as_deref()).is_some()
                || !Seats::review_stamp_matches(note, &r)
            {
                refuse!(Refusal::Unbound(
                    "the receipt does not match its pull request, head, reviewer, checkout or stamp"
                ));
            }
            // Interim owner rule: a signed statement from the assigned
            // reviewer can predate role stamps. Never ignore a conflicting stamp.
            let interim =
                note.receipt_identity.is_none() || (shared && note.receipt_checkout.is_none());
            let needs_request = interim || shared || note.receipt_checkout.is_some();
            let mut pins = BTreeMap::new();
            if interim && item.msg_id.as_ref() != Some(&note.msg_id()) {
                refuse!(Refusal::Unbound("not the retained original"));
            }
            let kind = if item.signed_sender() {
                Proof::Sender
            } else if pin.is_some() {
                Proof::Key
            } else {
                Proof::Bridge
            };
            if !item.signed_sender() {
                if let Some(key) = pin {
                    if bus
                        .signed_note(seq, std::slice::from_ref(key))
                        .await?
                        .as_ref()
                        != Some(note)
                    {
                        refuse!(Refusal::Unbound(
                            "not signed by the pinned key of the reviewer"
                        ));
                    }
                } else {
                    // Shared intake only accepts a retained, assigned original.
                    if bus.permits_note_sender(repo, &r.reviewer).is_some()
                        || item.msg_id.as_deref() != Some(&note.msg_id())
                    {
                        refuse!(Refusal::Unbound("not the retained original"));
                    }
                    if !publishers.contains_key(&note.sender) {
                        refuse!(Refusal::Authority(
                            note.sender.clone(),
                            s.review_publishers.why_absent(&note.sender)
                        ));
                    }
                    if !authenticated(bus, &publishers, item).await? {
                        refuse!(Refusal::Unbound(
                            "the publisher signature does not match its registry key"
                        ));
                    }
                    // Registry and signature establish historical origin.
                    // Today's advertisement is required only for live credit.
                    if self::reviewer(&hosts, &r.reviewer)
                        .is_none_or(|(host, _)| s.review_publishers.host(&r.reviewer) != Some(host))
                    {
                        if !matches!(purpose, Purpose::History { .. }) {
                            refuse!(Refusal::Authority(
                                r.reviewer.clone(),
                                "its live seat is not on its registered bridge"
                            ));
                        }
                        live = None;
                    }
                }
            }
            // A verified pin can also be the registered bridge. Recover
            // that assigned path for canonical originals during replay.
            // Direct proof still stands on its own.
            let pinned_bridge = matches!(purpose, Purpose::History { .. })
                && !item.signed_sender()
                && pin.is_some_and(|key| {
                    publishers
                        .get(&r.reviewer)
                        .is_some_and(|keys| keys.contains(key))
                })
                && bus.permits_note_sender(repo, &r.reviewer).is_none()
                && item.msg_id.as_ref() == Some(&note.msg_id())
                && note.repo.is_some()
                && note.issue == pr
                && !r.evidence.trim().is_empty();
            let assigned = if needs_request || pinned_bridge {
                Box::pin(assignment(
                    bus,
                    s,
                    &r,
                    seq,
                    note.receipt_checkout.as_deref(),
                    &publishers,
                ))
                .await?
            } else {
                Lookup::default()
            };
            let mut confirmation = None;
            let assignment_seq = if needs_request {
                let Some(Assignment { request, current }) = assigned.found else {
                    // Name the request's own sender: the controller and the
                    // coordinator each need their own registry key.
                    match assigned.unauthenticated {
                        Some(sender) if !publishers.contains_key(&sender) => {
                            let why = s.review_publishers.why_assigner_absent(
                                &sender,
                                &s.controller,
                                &s.coord_seat,
                            );
                            refuse!(Refusal::Authority(sender, why));
                        }
                        Some(sender) => refuse!(Refusal::Assigner(sender)),
                        None => refuse!(Refusal::Unbound(
                            "no authenticated review request assigned this turn"
                        )),
                    }
                };
                if !current {
                    if !matches!(purpose, Purpose::History { .. }) {
                        refuse!(Refusal::Unbound(
                            "a later review request replaced this turn"
                        ));
                    }
                    live = None;
                }
                // A completed statement stands on its own. Its proof must
                // not depend on access to the operator's inbox or change
                // when a later confirmation arrives.
                if interim && r.evidence.trim().is_empty() {
                    confirmation = Box::pin(confirmation::read(
                        bus,
                        s,
                        &publishers,
                        &request,
                        seq,
                        &r,
                        main,
                    ))
                    .await?;
                    if confirmation.is_none() {
                        refuse!(Refusal::Unbound(
                            "no controller confirmation of the statement"
                        ));
                    }
                }
                if !request.signed_sender() {
                    keep_pin(&mut pins, &publishers, &request.note.sender);
                }
                if confirmation.is_some() {
                    keep_pin(&mut pins, &publishers, &s.controller);
                }
                Some(request.seq)
            } else {
                assigned.found.map(|a| a.request.seq)
            };
            if let Purpose::History { finding } = purpose {
                completed.insert(
                    seq,
                    Completion {
                        family: r.family,
                        owner_approval: if finding != 0 && seq > finding {
                            Box::pin(bus.confirmed_owner_approval(item))
                                .await
                                .unwrap_or(None)
                        } else {
                            None
                        },
                        assignment: assignment_seq,
                        published_at: item.published_at,
                        main: r.main.clone(),
                        review_base: r.review_base.clone(),
                    },
                );
                if seq <= finding {
                    continue;
                }
            }
            let Some(live) = live else {
                continue;
            };
            if shared {
                keep_pin(&mut pins, &publishers, &r.reviewer);
            }
            let finding = r.verdict != Verdict::Clean && gate;
            let original = Original {
                receipt: r,
                binding: Some(live),
                assignment: assignment_seq,
                confirmation,
                proof: kind,
                pins,
            };
            if stale || finding {
                uncredited.insert(seq, original);
            } else {
                proof.reviews.insert(seq, original);
            }
        }
        if (!completed.is_empty() || !proof.reviews.is_empty() || !uncredited.is_empty())
            && bus.notes_tail().await?.0 != generation
        {
            // Nothing read in a changed stream gives credit; say so per original.
            for (seq, original) in proof.reviews.iter().chain(&uncredited) {
                refused.0.insert(
                    *seq,
                    (
                        original.receipt.reviewer.clone(),
                        Refusal::Unbound("the notes stream changed during verification"),
                    ),
                );
            }
            return Ok(Verification {
                refused,
                seen,
                ..Verification::default()
            });
        }
        Ok(Verification {
            completed,
            // An uncredited original keeps its own pins, apart from the
            // credited proofs the dispatch guard reads.
            current: (!proof.reviews.is_empty()).then_some(proof),
            uncredited,
            refused,
            seen,
        })
    }

    pub(crate) async fn prior_scope(
        bus: &Bus,
        s: &Settings,
        repo: &str,
        pr: u64,
        head: &str,
        seat: &Seat,
        seq: u64,
    ) -> Result<Option<(String, Option<String>)>> {
        let proof = Self::verify(
            bus,
            s,
            repo,
            pr,
            head,
            std::iter::once((seq, seat.as_str())),
            Purpose::PriorScope,
        )
        .await?;
        Ok(proof
            .current
            .and_then(|p| p.reviews.into_values().next())
            .map(|v| (v.receipt.main, v.receipt.review_base)))
    }

    pub(crate) fn served_by(&self, hosts: &[HostRecord]) -> bool {
        self.reviews
            .values()
            .all(|original| binding(hosts, &original.receipt) == original.binding)
    }

    pub(crate) fn originals(&self) -> impl Iterator<Item = &ReviewReceipt> {
        self.reviews.values().map(|original| &original.receipt)
    }

    pub fn matches(&self, seq: u64, r: &ReviewReceipt) -> bool {
        self.reviews
            .get(&seq)
            .is_some_and(|original| &original.receipt == r)
    }

    pub fn confirmation(&self, seq: u64) -> Option<u64> {
        self.reviews.get(&seq)?.confirmation
    }

    pub fn eligible(
        &self,
        head: &str,
        seq: u64,
        reviewer: &str,
        family: Family,
        model: &str,
        base: Option<&str>,
    ) -> bool {
        self.reviews.get(&seq).is_some_and(|original| {
            let r = &original.receipt;
            r.head == head
                && r.verdict == Verdict::Clean
                && r.reviewer.as_str() == reviewer
                && r.family == family
                && r.model == model
                && r.review_base.as_deref() == base
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::policy::{Reviews, Rule};

    #[test]
    fn resolved_checkout_accepts_tags_and_short_commits_only_at_the_signed_main() {
        let r = crate::state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
        let mut n = hgl_ai_proto::Note::new(
            Seat::new("dispatch").unwrap(),
            r.reviewer.clone(),
            Kind::Review,
            "review",
        );
        n.head = Some(r.head.clone());
        n.review = Some(serde_json::from_value(serde_json::json!({"round":1})).unwrap());
        let mut ask = StreamNote::new(7, n);
        for base in [&r.main[..9], "v1.0", r.main.as_str()] {
            ask.note.base = Some(base.to_owned());
            let mut checkout = hgl_ai_proto::ReviewCheckout {
                owner_approval: None,
                stream: Some("123".into()),
                request: 7,
                base: base.to_owned(),
                main: r.main.clone(),
            };
            assert!(checkout_matches(&ask, &r, Some(&checkout)));
            checkout.main = r.head.clone();
            assert!(!checkout_matches(&ask, &r, Some(&checkout)));
        }
    }

    // Each proof keeps the registry keys it rests on: the dispatch guard reads
    // the credited proofs' pins, and a proof leaving credit takes its own.
    #[test]
    fn a_proof_keeps_its_own_pins() {
        let s = crate::testutil::settings();
        let r = crate::state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
        let mut proof = VerifiedReviews::fixture([(5, r.clone()), (6, r)]);
        assert!(proof.publishers_current(&s), "no pins: nothing to guard");
        let original = proof.reviews.get_mut(&6).unwrap();
        keep_pin(
            &mut original.pins,
            &BTreeMap::from([(Seat::new("r3").unwrap(), vec!["key".to_owned()])]),
            &Seat::new("r3").unwrap(),
        );
        assert!(
            !proof.publishers_current(&s),
            "a revoked key guards its proof"
        );
        proof.reviews.remove(&6);
        assert!(proof.publishers_current(&s), "and only its proof");
    }

    fn fact(
        kind: Proof,
        note: Option<&str>,
        main: MainFact,
        carry: Carry,
    ) -> review_facts::Receipt {
        review_facts::Receipt {
            seq: 5,
            seat: "r3".into(),
            family: "gemini".into(),
            model: "m".into(),
            effort: Fact::Unknown("not recorded".into()),
            runtime: Fact::Unknown("no live seat record".into()),
            verdict: "clean".into(),
            proof: ProofFact::Proven {
                kind,
                note: note.map(str::to_owned),
            },
            main,
            carry,
        }
    }

    // The unchanged rule, read from the fact record (hgl-ai#2588): GPT-only
    // work takes sender, key or bridge at the current main, or a delta;
    // every other author takes any proof at any main.
    #[test]
    fn the_unchanged_rule_reads_proof_and_main_from_the_fact() {
        let moved = || MainFact::NotCarried("main changed b.txt".into());
        for (kind, note, main, carry, gpt, other) in [
            (
                Proof::Sender,
                None,
                MainFact::Current,
                Carry::Exact,
                None,
                None,
            ),
            (
                Proof::Key,
                None,
                MainFact::Current,
                Carry::Exact,
                None,
                None,
            ),
            (
                Proof::Bridge,
                None,
                MainFact::Current,
                Carry::Exact,
                None,
                None,
            ),
            (Proof::Bridge, None, moved(), Carry::Delta, None, None),
            (
                Proof::Stamp,
                Some("no review registry configured"),
                MainFact::Current,
                Carry::Exact,
                Some("proof stamp (no review registry configured)"),
                None,
            ),
            (
                Proof::Stamp,
                Some("no review registry configured"),
                moved(),
                Carry::Exact,
                Some("proof stamp (no review registry configured)"),
                None,
            ),
            (
                Proof::Bridge,
                None,
                MainFact::Disjoint,
                Carry::Exact,
                Some("proof bridge; main moved since the review (disjoint)"),
                None,
            ),
            (
                Proof::Key,
                None,
                moved(),
                Carry::Exact,
                Some("proof key; main changed b.txt"),
                None,
            ),
        ] {
            let f = fact(kind, note, main, carry);
            assert_eq!(verified_fact(&f), gpt.is_none(), "{f:?}");
            assert_eq!(refusal(&f, true).as_deref(), gpt, "{f:?}");
            assert_eq!(refusal(&f, false).as_deref(), other, "{f:?}");
        }
        // A refused proof is named under the GPT-only rule. Every other
        // author's rule is the evidence fold's, and reports the proof only.
        let mut refused = fact(Proof::Sender, None, MainFact::Current, Carry::Exact);
        refused.proof = ProofFact::Refused("no stamp (a legacy receipt)".into());
        assert!(!verified_fact(&refused));
        assert_eq!(
            refusal(&refused, true).as_deref(),
            Some("no stamp (a legacy receipt)")
        );
        assert_eq!(refusal(&refused, false), None);
        // A finding is never refused and never taken: it blocks.
        let mut finding = fact(Proof::Sender, None, MainFact::Current, Carry::Exact);
        finding.verdict = "findings".into();
        assert!(!verified_fact(&finding));
        assert_eq!(refusal(&finding, true), None);
    }

    fn copy(r: &ReviewReceipt) -> crate::land::check::Review {
        crate::land::check::Review {
            seq: 5,
            reviewer: r.reviewer.to_string(),
            family: r.family,
            head: r.head.to_ascii_uppercase(),
            clean: r.verdict == Verdict::Clean,
            model: r.model.clone(),
            waiver_reason: None,
            review_base: r.review_base.clone(),
        }
    }

    // A copy in the other review inbox yields no second record; one that
    // differs from its retained source in any field is refused.
    #[test]
    fn a_copy_must_say_what_its_retained_source_says() {
        let r = crate::state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
        assert!(copy_matches(&copy(&r), &r));
        for change in 0..5 {
            let mut c = copy(&r);
            match change {
                0 => c.reviewer = "r9".into(),
                1 => c.family = Family::Kimi,
                2 => c.model = "other".into(),
                3 => c.clean = !c.clean,
                _ => c.review_base = Some(r.main.clone()),
            }
            assert!(!copy_matches(&c, &r), "{change}");
        }
        // One record per source, whatever order its copies come in.
        let mut other = copy(&r);
        other.seq += 1;
        let e = crate::Error::Invalid("/home/someone/hub.creds unreadable".into());
        let unread = Checked::unread(&[copy(&r), other, copy(&r)], &e.to_string());
        assert!(unread.verified.is_none());
        let [fact, next] = unread.receipts.as_slice() else {
            panic!("{:?}", unread.receipts)
        };
        assert_eq!((fact.seq, next.seq), (copy(&r).seq, copy(&r).seq + 1));
        let ProofFact::Refused(why) = &fact.proof else {
            panic!("{fact:?}")
        };
        assert!(
            why.starts_with("not verified: ") && !why.contains("/home/someone"),
            "{why}"
        );
    }

    #[test]
    fn a_stamp_keeps_the_cause_of_the_refused_stronger_proof() {
        let r3 = Seat::new("r3").unwrap();
        let bridge = Seat::new("dispatch").unwrap();
        assert_eq!(
            stamp_note(
                &r3,
                &Refusal::Authority(r3.clone(), "no review registry configured")
            ),
            "no review registry configured"
        );
        assert_eq!(
            stamp_note(
                &r3,
                &Refusal::Authority(bridge.clone(), "review registry unreadable")
            ),
            "no publisher authority for dispatch (review registry unreadable)"
        );
        assert_eq!(
            stamp_note(&r3, &Refusal::Assigner(bridge)),
            "the review request signature does not match the registry key of dispatch"
        );
        assert_eq!(
            stamp_note(&r3, &Refusal::Unbound("not the retained original")),
            "not the retained original"
        );
    }

    #[test]
    fn a_removal_moves_the_same_path_and_its_directory_only() {
        assert!(moves_with("big.txt", "big.txt"));
        assert!(moves_with("src/a.rs", "src/b.rs"));
        assert!(moves_with("src/a.rs", "src/sub/b.rs"));
        assert!(!moves_with("big.txt", "other.txt"));
        assert!(!moves_with("src/a.rs", "srcx/b.rs"));
        assert!(!moves_with("src/a.rs", "lib/a.rs"));
    }

    #[test]
    fn sol_sample_excludes_other_models_before_the_latest_finding() {
        let mut r = crate::state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
        r.family = Family::Gpt;
        r.model = "gpt-6.3-astra".into();
        let mut sol = r.clone();
        sol.model = "gpt-6.2-sol".into();
        let verified = VerifiedReviews::fixture([(1, r.clone()), (3, sol.clone()), (4, r.clone())]);
        let mut rounds = Reviews::for_pull(Rule::Verified, Some(&verified));
        for (seq, verdict, model) in [
            (3, Verdict::Clean, &sol.model),
            (2, Verdict::Findings, &r.model),
            (1, Verdict::Clean, &r.model),
        ] {
            rounds.record_receipt(
                &r.head,
                seq,
                seq as usize,
                verdict,
                true,
                (r.family, model, r.reviewer.as_str(), None),
            );
        }
        assert_eq!(rounds.at(&r.head).sol_only(), Some(3));
        rounds.record_receipt(
            &r.head,
            4,
            4,
            Verdict::Clean,
            true,
            (r.family, &r.model, r.reviewer.as_str(), None),
        );
        assert_eq!(rounds.at(&r.head).sol_only(), None);
    }

    #[test]
    fn independent_neon_at_the_reviewed_head_needs_no_second_round() {
        // Reproduce the identity and scope of hgraph #2192, Forge review 10392.
        let mut r = crate::state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
        r.repo = "hgraph".into();
        r.pr = 2192;
        r.head = "29e5c3f641a706e9814bb72c65f920c529b98afa".into();
        r.main = "fae704f9a422cc2365caa315de129305724d4c7a".into();
        r.reviewer = hgl_ai_proto::Seat::new("r2").unwrap();
        r.model = "gemini-4-neon".into();
        r.family = Family::Gemini;
        let verified = VerifiedReviews::fixture([(106907, r.clone())]);
        {
            let rule = Rule::for_authors(&[Family::Gpt]);
            for (seq, seat, allowed) in [
                (106907, "r2", true),
                (106906, "r2", false),
                (106907, "r3", false),
            ] {
                let mut rounds = Reviews::for_pull(rule, Some(&verified));
                rounds.record_receipt(
                    &r.head,
                    seq,
                    0,
                    Verdict::Clean,
                    true,
                    (r.family, &r.model, seat, None),
                );
                assert_eq!(rounds.at(&r.head).clean().is_some(), allowed);
                assert!(rounds.at(&r.main).clean().is_none());
                assert!(rounds.at(&r.head).sol_only().is_none());
                rounds.record_receipt(
                    &r.head,
                    109590,
                    1,
                    Verdict::Findings,
                    true,
                    (Family::Gpt, "gpt-6.2-sol", "r23", None),
                );
                assert_eq!(rounds.at(&r.head).verdict(), Some(Verdict::Findings));
            }
        }
    }
}
