//! One fact per original authenticated EVT place (#2630). No routed copies.
pub(crate) mod carry;
pub use carry::main_carries;
pub(crate) mod mended;
pub(crate) mod merged;
mod writers;
pub use writers::Writers;

use crate::git::full_head;
use crate::review_facts::{Carry, Change, Fact, MainFact, Proof, ProofFact, Receipt, Worst};
use crate::review_judge::{Judgement, Limits, Outcome, Refusal};
use crate::review_policy::PolicyDoc;
use crate::standing::fails;
use hgl_ai_kit::{
    Message,
    hub::{self, Seat},
};
use serde_json::json;
use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, HashSet};

#[derive(Clone, Copy)]
pub struct Target<'a> {
    pub repo: &'a str,
    pub issue: u64,
    pub pr: u64,
    pub head: &'a str,
    pub main: &'a str,
}

/// The hub can retain a redelivery beyond its deduplication window. A
/// replay cannot move evidence past a finding or a revocation cutoff.
pub(crate) fn originals<M: Borrow<Message>>(events: &[M]) -> Result<Vec<&Message>, String> {
    ordered_originals(events, None)
}

/// Places of EVT that hold nothing about the change judged: read, or lost and
/// proved to be from before it (`loss.rs`).
pub type Passed = [std::ops::RangeInclusive<u64>];

/// A tier check rebuilds label history from the whole EVT prefix: each place
/// is one of `events` or in `passed`.
/// Check places before deduplication: a second delivery can occupy a new place.
pub(crate) fn complete_originals<'a, M: Borrow<Message>>(
    events: &'a [M],
    passed: &Passed,
) -> Result<Vec<&'a Message>, String> {
    ordered_originals(events, Some(passed))
}

/// Whether the places and ranges are 1 to the last, each once.
fn unbroken(places: impl Iterator<Item = u64>, passed: &Passed) -> bool {
    let mut spans: Vec<_> = places
        .map(|n| (n, n))
        .chain(passed.iter().map(|r| (*r.start(), *r.end())))
        .collect();
    spans.sort_unstable();
    let mut next = 1;
    for (a, b) in &spans {
        if *a != next || b < a {
            return false;
        }
        next = b + 1;
    }
    !spans.is_empty()
}

fn ordered_originals<'a, M: Borrow<Message>>(
    events: &'a [M],
    complete: Option<&Passed>,
) -> Result<Vec<&'a Message>, String> {
    let mut places = BTreeMap::new();
    for m in events
        .iter()
        .map(Borrow::borrow)
        .filter(|m| m.place.stream == hub::EVENTS)
    {
        if m.place.seq == 0 || places.insert(m.place.seq, m).is_some_and(|old| old != m) {
            return Err("invalid or conflicting EVT place".into());
        }
    }
    if complete.is_some_and(|passed| !unbroken(places.keys().copied(), passed)) {
        return Err("incomplete EVT history for landing risk".into());
    }
    let mut ids = BTreeMap::new();
    let mut first = Vec::new();
    for m in places.into_values() {
        if let Some(old) = ids.insert(&m.env.id, m) {
            let mut fixed = m.env.fixed();
            if turn(old) && turn(m) {
                // A newer bridge can publish a turn again that an older one
                // published as v2. Each has to be valid by its own version:
                // v2 has no refused end.
                if stated(old) && stated(m) {
                    fixed["v"] = json!(old.env.v);
                }
                // A takeover bridge can publish the previous bridge's decided
                // end. Only the publisher can change, never a receipt's sender.
                if matches!(
                    m.body["phase"].as_str(),
                    Some("ended" | "failed" | "round-end-done")
                ) {
                    fixed["sender"] = json!(old.env.sender);
                }
            }
            if old.env.fixed() != fixed || old.body != m.body {
                return Err("conflicting EVT identity".into());
            }
        } else {
            first.push(m);
        }
    }
    Ok(first)
}

/// A turn that a bridge told of. v3 differs from v2 only in the ending kind
/// `refused` (#4656), which is read as any other failed end.
pub(crate) fn turn(m: &Message) -> bool {
    bridge(m, "evt.bridge.turn", &[2, 3])
}

/// Only a known, consistent turn can extend the proof of an unrelated task.
/// A control seat need not name any task. All task names that are present
/// must agree, including the checkout target and the stamped sender.
pub(crate) fn understood_turn(m: &Message) -> bool {
    if !turn(m) || !stated(m) {
        return false;
    }
    let about = m.env.about.as_ref();
    let mut repo = about.and_then(|a| a.repo.as_deref());
    let mut issue = about.and_then(|a| a.issue);
    for key in ["seat", "task", "target"] {
        let part = &m.body[key];
        if let Some(r) = part["repo"].as_str()
            && repo.replace(r).is_some_and(|old| old != r)
        {
            return false;
        }
        if let Some(n) = part["issue"].as_u64()
            && issue.replace(n).is_some_and(|old| old != n)
        {
            return false;
        }
    }
    if let Some(
        Seat::Worker {
            repo: r, issue: n, ..
        }
        | Seat::Topic {
            repo: r, issue: n, ..
        },
    ) = m.env.from_seat()
    {
        return repo == Some(r.as_str()) && issue == Some(n);
    }
    true
}

/// Whether a turn's body holds by the schema of its own version.
fn stated(turn: &Message) -> bool {
    crate::schema::accepts(&format!("evt.bridge.turn.v{}", turn.env.v), &turn.body)
}

/// The Ready of this change at this head, from a seat that the coordinator takes one from
/// (`units/coordinator/src/events.rs`): of the author, or of a topic of the same task.
pub(crate) fn ready(m: &Message, t: Target<'_>) -> bool {
    bridge(m, "evt.roles.ready", &[1])
        && crate::schema::accepts("evt.roles.ready.v1", &m.body)
        && m.env.about.as_ref().is_some_and(|about| {
            about.repo.as_deref() == Some(t.repo)
                && about.issue == Some(t.issue)
                // The first one can come before its pull request.
                && about.pr.is_none_or(|pr| pr == t.pr)
                && about.head.as_deref() == Some(t.head)
        })
        && says_ready(m, t)
}

fn says_ready(m: &Message, t: Target<'_>) -> bool {
    let role = m.env.role.as_deref();
    let Some(parts) = &m.env.seat_parts else {
        return role == Some("implementor");
    };
    let (repo, issue) = match &parts.seat {
        Seat::Worker {
            repo,
            issue,
            role: of,
        } if matches!(
            (of.as_str(), role),
            ("impl", Some("implementor")) | ("pin", Some("pin-updater"))
        ) =>
        {
            (repo, issue)
        }
        Seat::Topic { repo, issue, .. }
            if matches!(
                role,
                Some("designer" | "controller" | "architect" | "triage")
            ) =>
        {
            (repo, issue)
        }
        _ => return false,
    };
    repo == t.repo && *issue == t.issue
}

fn bridge(m: &Message, kind: &str, versions: &[u32]) -> bool {
    m.place.stream == hub::EVENTS
        && m.place.seq > 0
        && m.env.kind == kind
        && versions.contains(&m.env.v)
        && m.env
            .sender
            .strip_prefix("bridge.")
            .is_some_and(hub::is_host)
        && m.env.check().is_ok()
}

pub(crate) fn family(s: &str) -> bool {
    (1..=23).contains(&s.len())
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

// Match coordinator::class::one. A wildcard, unrecognized value or
// disagreement is unknown, even when only the label scope changes case.
fn label(names: &[String], scope: &str, allowed: &[&str]) -> Fact<String> {
    let unknown = || {
        Fact::Unknown(format!(
            "missing, invalid or conflicting {scope} label on bound task"
        ))
    };
    let mut found = None;
    for name in names {
        let Some((prefix, value)) = name.split_once(':') else {
            continue;
        };
        if !prefix.eq_ignore_ascii_case(scope) {
            continue;
        }
        let Some(&canonical) = allowed.iter().find(|s| s.eq_ignore_ascii_case(value)) else {
            return unknown();
        };
        if found.is_some_and(|prev| prev != canonical) {
            return unknown();
        }
        found = Some(canonical);
    }
    found.map_or_else(unknown, |s| Fact::Known(s.into()))
}

pub struct Checked<'a> {
    pub(crate) target: Target<'a>,
    pub change: Change,
    // The stage cutoff can also include an answered earlier-head finding.
    // Only this head's own finding still needs an exact answer at dispatch.
    finding_here: Option<u64>,
    pub receipts: Vec<Receipt>,
    /// Those that cannot be the final review (`contract_read::early`).
    pub(crate) early: BTreeSet<u64>,
    excluded: Excluded,
    /// Whether an eligible sign-off is later than every objection.
    pub(crate) signed: Option<u64>,
    objection: Option<Objection>,
}

/// An architect's newest word against the change at this head. It withdraws every
/// earlier sign-off of the head, whichever seat of the role gave either.
#[derive(Clone)]
struct Objection {
    seq: u64,
    seat: String,
}

impl Objection {
    /// It stands whoever sent it, as a designer's does (`contract_read.rs`): also from a
    /// revoked bridge, and from an architect whose own sign-off would not count.
    fn read(m: &Message, t: Target<'_>) -> Option<Self> {
        let about = m.env.about.as_ref()?;
        let ours = bridge(m, "evt.roles.blocked", &[1])
            && crate::schema::accepts("evt.roles.blocked.v1", &m.body)
            && m.env.role.as_deref() == Some("architect")
            // The role's word on a commit, and not the architect's on the change.
            && m.body.get("commit_refused").is_none()
            && about.repo.as_deref() == Some(t.repo)
            && about.head.as_deref() == Some(t.head)
            && about.pr.is_none_or(|n| n == t.pr)
            && about.issue.is_none_or(|n| n == t.issue);
        let seat = m.env.from_seat().and_then(|s| s.key().ok());
        ours.then(|| Self {
            seq: m.place.seq,
            seat: seat.unwrap_or_else(|| m.env.sender.clone()),
        })
    }
}

// Keep one bounded diagnostic per kind outside the facts used for judging.
// Neither a revoked finding nor its checkout can establish a review stage.
#[derive(Clone, Default)]
struct Excluded {
    receipt: Option<Refusal>,
    signoff: Option<Refusal>,
}

impl Excluded {
    fn note(&mut self, signoff: bool, seq: u64, seat: String, why: String) {
        let slot = if signoff {
            &mut self.signoff
        } else {
            &mut self.receipt
        };
        *slot = Some(Refusal { seq, seat, why });
    }
}

/// Why evidence stored up to EVT place `after` does not count.
pub(crate) fn earlier(after: u64) -> String {
    format!("from before the branch's present visit, which counts after EVT {after}")
}

#[derive(Clone, Copy)]
pub(crate) enum VisitCutoff {
    ForgePush(u64),
    Receiver { after: u64, first: bool },
    Move { after: u64, moved: hgl_ai_kit::Time },
}

pub(crate) fn in_visit(event: &Message, after: u64, moved: Option<hgl_ai_kit::Time>) -> bool {
    event.place.seq > after
        && moved.is_none_or(|moved| {
            event
                .accepted_at()
                .is_some_and(|at| at.timestamp() > moved.timestamp())
        })
}

pub(crate) fn visit_evidence(m: &Message) -> bool {
    matches!(
        m.env.kind.as_str(),
        "evt.roles.receipt"
            | "evt.roles.ready"
            | "evt.forge.pr"
            | "evt.coordinator.decision"
            | "evt.bridge.turn"
            | "evt.roles.done"
            | "evt.roles.signoff"
            | "evt.roles.blocked"
            | "evt.builder.built"
            | "evt.builder.not_run"
            | "evt.tester.verdict"
    )
}

impl VisitCutoff {
    pub(crate) fn for_visit(
        push: u64,
        observed: u64,
        first: bool,
        moved: Option<(hgl_ai_kit::Time, u64)>,
    ) -> Self {
        if let Some((moved, floor)) = moved {
            return Self::Move {
                after: floor.max(push),
                moved,
            };
        } else if observed > push {
            return Self::Receiver {
                after: observed,
                first,
            };
        }
        Self::ForgePush(push)
    }

    pub(crate) fn after(self) -> u64 {
        match self {
            Self::ForgePush(after) | Self::Receiver { after, .. } | Self::Move { after, .. } => {
                after
            }
        }
    }

    pub(crate) fn moved(self) -> Option<hgl_ai_kit::Time> {
        match self {
            Self::Move { moved, .. } => Some(moved),
            _ => None,
        }
    }

    pub(crate) fn timed_bound(self) -> Option<(hgl_ai_kit::Time, u64)> {
        self.moved().map(|moved| (moved, self.after()))
    }

    /// Keep the request identity of a gate bounded by known earlier events.
    /// Evidence eligibility uses the sequence floor and each event's time.
    pub(crate) fn request_after(self, originals: &[&Message]) -> u64 {
        let Some(moved) = self.moved() else {
            return self.after();
        };
        originals
            .iter()
            .filter(|m| {
                m.accepted_at()
                    .is_some_and(|at| at.timestamp() <= moved.timestamp())
            })
            .map(|m| m.place.seq)
            .max()
            .unwrap_or(0)
            .max(self.after())
    }

    fn reason(self, event: &Message) -> String {
        if let Some(moved) = self.moved()
            && event.place.seq > self.after()
        {
            return if event.accepted_at().is_none() {
                "hub storage time unavailable for the current branch visit".into()
            } else {
                format!("from before the branch's present visit (receiver branch move at {moved})")
            };
        }
        let source = match self {
            Self::ForgePush(_) => "forge push",
            Self::Move { .. } => "saved visit or forge push",
            Self::Receiver { first: true, .. } => {
                "first receiver observation, no push bound to this visit"
            }
            Self::Receiver { first: false, .. } => "receiver observation",
        };
        format!("{} ({source})", earlier(self.after()))
    }
}

#[derive(Clone, Default)]
pub(crate) struct Reviews<'a> {
    pub eligible: Vec<Review<'a>>,
    excluded: Excluded,
    objection: Option<Objection>,
}

/// Serializes as evt.lander.status.v1 body.review. The judgement's text is
/// item 2 separately, so the coordinator never has to parse it.
#[derive(Debug, serde::Serialize)]
pub struct WriterConflict {
    pub wrote: Vec<String>,
    #[serde(skip)]
    pub text: String,
}

impl std::fmt::Display for WriterConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for WriterConflict {}

fn identity(m: &Message, t: Target<'_>, signoff: bool) -> Result<Seat, &'static str> {
    let b = &m.body;
    let s = m.env.from_seat().ok_or("no stamped seat")?;
    let matches = match &s {
        Seat::Worker { role, repo, issue } => {
            !signoff
                && m.env.account.is_some()
                && m.env.model.is_some()
                && b.get("receipt_checkout").is_some()
                && repo == t.repo
                && *issue == t.issue
                && (role == "review" || role.starts_with("review-"))
        }
        Seat::Control { .. } => signoff,
        Seat::Topic { repo, issue, .. } => signoff && repo == t.repo && *issue == t.issue,
    };
    let role = if signoff { "architect" } else { "reviewer" };
    let schema = if signoff {
        "evt.roles.signoff.v2"
    } else {
        "evt.roles.receipt.v2"
    };
    if !matches
        || !crate::schema::accepts(schema, b)
        || m.env.role.as_deref() != Some(role)
        || serde_json::from_value::<Seat>(b["reviewer"].clone())
            .ok()
            .as_ref()
            != Some(&s)
    {
        return Err("reviewer disagrees with bridge");
    }
    if !b["family"].as_str().is_some_and(family)
        || !b["model"].as_str().is_some_and(|s| !s.trim().is_empty())
        || m.env
            .model
            .as_ref()
            .is_some_and(|model| b["model"] != *model)
        || b.get("receipt_identity")
            .is_some_and(|i| *i != json!([role, b["family"], b["model"]]))
        || !b["main"].as_str().is_some_and(full_head)
        || !b["evidence"].as_str().is_some_and(|s| !s.trim().is_empty())
        || !matches!(b["verdict"].as_str(), Some("clean" | "findings"))
        || (signoff && (b["kind"] != "signoff" || b["verdict"] != "clean"))
        || (!signoff && b.get("kind").is_some_and(|k| k != "review"))
    {
        return Err("invalid bridge receipt");
    }
    if let Some(c) = b.get("receipt_checkout")
        && (c["main"] != b["main"]
            || !c["request"].as_u64().is_some_and(|n| n > 0)
            || !c["base"]
                .as_str()
                .is_some_and(|base| !base.is_empty() && (!hub::is_head(base) || base == b["main"])))
    {
        return Err("checkout disagrees with receipt");
    }
    Ok(match s {
        Seat::Topic { name, .. } => Seat::Control { name },
        _ => s,
    })
}

/// Filter once at the original EVT place, before reading review bases. Keep an
/// invalid identity for refusal diagnostics but never trust its delta base.
#[derive(Clone)]
pub(crate) struct Review<'a> {
    event: &'a Message,
    signoff: bool,
    seat: Result<String, &'static str>,
}

impl<'a> Review<'a> {
    pub(crate) fn seq(&self) -> u64 {
        self.event.place.seq
    }

    /// Whether a family that wrote the change gave this review.
    pub(crate) fn by_writer_family(&self, writers: &Writers) -> bool {
        let family = self.event.body["family"].as_str();
        !self.signoff && family.is_some_and(|f| writers.families.contains(f))
    }

    fn delta_covered(&self, on_main: impl Fn(&str) -> bool) -> bool {
        self.event.body.get("review_base").is_none() || self.base().is_some_and(on_main)
    }

    pub(crate) fn reviewed_main(&self, on_main: impl Fn(&str) -> bool) -> Option<&'a str> {
        if self.signoff
            || self.seat.is_err()
            || self.event.body["verdict"] != "clean"
            || !self.delta_covered(on_main)
        {
            return None;
        }
        self.event.body["main"].as_str()
    }

    pub(crate) fn base(&self) -> Option<&'a str> {
        self.seat.as_ref().ok()?;
        if self.event.body["verdict"] != "clean" {
            return None;
        }
        self.event.body["review_base"]
            .as_str()
            .filter(|s| full_head(s))
    }
}

pub(crate) fn reviews<'a>(
    t: Target<'_>,
    originals: &[&'a Message],
    writers: &Writers,
    cutoff: VisitCutoff,
    revoked: impl Fn(&str, u64) -> bool,
) -> Result<Reviews<'a>, String> {
    if !full_head(t.head) || !full_head(t.main) {
        return Err("invalid review target".into());
    }
    let current = |m: &Message| in_visit(m, cutoff.after(), cutoff.moved());
    let mut reviews = Reviews::default();
    let mut answers = BTreeMap::<u64, &Message>::new();
    let mut revoked_answers = BTreeSet::new();
    let mut without_checkout = HashSet::new();
    for &m in originals {
        if current(m)
            && let Some(objection) = Objection::read(m, t)
        {
            reviews.objection = Some(objection);
            continue;
        }
        let signoff = bridge(m, "evt.roles.signoff", &[2]);
        if !(signoff || bridge(m, "evt.roles.receipt", &[2])) {
            continue;
        }
        let Some(a) = m.env.about.as_ref() else {
            continue;
        };
        if a.repo.as_deref() != Some(t.repo)
            || a.issue.unwrap_or(t.pr) != t.issue
            || a.pr != Some(t.pr)
            || a.head.as_deref() != Some(t.head)
            || m.body["repo"] != t.repo
            || m.body["pr"] != t.pr
            || m.body["head"] != t.head
        {
            continue;
        }
        let seat = identity(m, t, signoff).and_then(|s| s.key().map_err(|_| "bad seat"));
        let revoked = revoked(&m.env.sender, m.place.seq);
        // Sign-offs have no checkout key. An unverified reviewer cannot
        // authenticate one either. Keep the original place of exact copies
        // even if the bridge publishes them again after the cutoff.
        if signoff || (seat.is_err() && m.body["verdict"] == "findings") {
            let mut stamp = m.env.fixed();
            stamp["id"] = serde_json::Value::Null;
            if !without_checkout.insert((stamp, &m.body)) {
                continue;
            }
        }
        // A bridge can redeliver the same checkout answer under a new
        // event ID. It cannot move past findings or change the answer.
        if !signoff
            && seat.is_ok()
            && let Some(request) = m.body["receipt_checkout"]["request"].as_u64()
        {
            let key = (&m.env.sender, request);
            if revoked_answers.contains(&key) {
                continue;
            }
            if revoked {
                revoked_answers.insert(key);
            } else if let Some(first) = answers.get(&request) {
                let mut fixed = m.env.fixed();
                fixed["id"] = json!(first.env.id);
                if first.body != m.body || first.env.fixed() != fixed {
                    return Err(format!("conflicting review answers for checkout {request}"));
                }
                continue;
            } else {
                answers.insert(request, m);
            }
        }
        // Deduplicate against earlier visits before discarding their credit.
        let past = !current(m);
        if signoff && seat.as_ref().is_ok_and(|key| writers.seats.contains(key)) {
            continue;
        }
        if past || revoked {
            if let Ok(seat) = seat
                && m.body["verdict"] == "clean"
            {
                let why = if revoked {
                    format!("revoked bridge identity {}", m.env.sender)
                } else {
                    cutoff.reason(m)
                };
                reviews.excluded.note(signoff, m.place.seq, seat, why);
            }
            continue;
        }
        reviews.eligible.push(Review {
            event: m,
            signoff,
            seat,
        });
    }
    Ok(reviews)
}

/// A finding that no review answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Open {
    pub at: u64,
    /// A later clean review lacks only the `main` that its stage needs.
    pub old_main: bool,
}

impl<'a> Checked<'a> {
    pub(crate) fn require_signoff(&self) -> anyhow::Result<()> {
        if self.signed.is_some() {
            return Ok(());
        }
        if let Some(Objection { seq, seat }) = &self.objection {
            let mut why = format!("architect objection at EVT {seq} ({seat}), no later signoff");
            if let Some(r) = self.excluded.signoff.as_ref().filter(|r| r.seq > *seq) {
                why += &format!(" that counts: not EVT {} ({})", r.seq, r.why);
            }
            // The ask waits: a new sign-off answers it at the same head.
            return Err(fails(3, why));
        }
        anyhow::bail!(
            self.missing_signoff_reason()
                .unwrap_or_else(|| "missing architect signoff".into())
        )
    }

    /// Whether a family that wrote the change gave this receipt.
    fn by_writer_family(&self, r: &Receipt) -> bool {
        let authors = self.change.authors.known();
        authors.is_ok_and(|a| a.contains(&r.family))
    }

    /// The places of the writer families' receipts that could fill a stage of the rule in
    /// `judged` if Git proved all that they name. `old_main`: instead those that could
    /// answer a finding but for the `main` they saw ([`Open::old_main`]).
    pub(crate) fn usable_by_writer_family(
        &self,
        policy: Result<&PolicyDoc, &str>,
        judged: &Judgement,
        old_main: bool,
    ) -> BTreeSet<u64> {
        let own = self.receipts.iter();
        let own = own.filter(|r| r.authenticated() && self.by_writer_family(r));
        own.filter(|r| {
            let proved = Receipt {
                proof: ProofFact::Proven {
                    kind: Proof::Bridge,
                    note: None,
                },
                main: if old_main || r.main == MainFact::Current {
                    MainFact::Current
                } else if matches!(r.main, MainFact::Published { .. }) {
                    MainFact::Disjoint.published()
                } else {
                    MainFact::Disjoint
                },
                ..(*r).clone()
            };
            if old_main {
                !self.wrote(r) && judged.takes(policy, &self.change, &proved)
            } else {
                judged.can_fill(policy, &self.change, &proved)
            }
        })
        .map(|r| r.seq)
        .collect()
    }

    /// Say of each writer family's receipt not in `read` that its base was not checked:
    /// that Git did not prove it says nothing of the base.
    pub(crate) fn with_unread_bases(mut self, read: &BTreeSet<u64>) -> Self {
        let authors = self.change.authors.known();
        for r in &mut self.receipts {
            if let ProofFact::Refused(why) = &mut r.proof
                && !r.seat.is_empty()
                && !read.contains(&r.seq)
                && authors.is_ok_and(|a| a.contains(&r.family))
            {
                *why = "review base not checked: no stage can use this review".into();
            }
        }
        self
    }

    /// Whether a seat that wrote the change gave this receipt.
    fn wrote(&self, r: &Receipt) -> bool {
        let seats = self.change.contributors.known();
        seats.is_ok_and(|s| s.contains(&r.seat))
    }

    /// The last finding at this head that no later clean review answers. A receipt that
    /// can earn no credit answers nothing: none of a seat that wrote the change, and none
    /// that every stage of the rule in `judged` refuses. Without a rule none of a family
    /// that wrote the change, and none of a `main` that is not carried to the current one:
    /// the landing settings can waive the review, and then this alone stops the landing.
    pub(crate) fn unanswered_finding(
        &self,
        policy: Result<&PolicyDoc, &str>,
        judged: Option<&Judgement>,
    ) -> Option<Open> {
        self.unanswered_among(
            policy,
            judged,
            self.finding_here?,
            self.receipts.iter().filter(|r| r.carry != Carry::Merge),
        )
    }

    fn unanswered_among<'r>(
        &self,
        policy: Result<&PolicyDoc, &str>,
        judged: Option<&Judgement>,
        last: u64,
        receipts: impl Iterator<Item = &'r Receipt>,
    ) -> Option<Open> {
        let judged = judged.filter(|j| j.rule().is_some());
        let eligible = |r: &Receipt| match judged {
            Some(j) => j.takes(policy, &self.change, r),
            None => !self.by_writer_family(r) && r.main.carries(),
        };
        let mut old_main = false;
        for r in receipts {
            if r.verdict != "clean"
                || r.seq <= last
                || !matches!(r.proof, ProofFact::Proven { .. })
                || self.wrote(r)
            {
                continue;
            }
            if eligible(r) {
                // A delta can fill a stage or explain a wait for newer
                // main, but only a full review settles a finding.
                if matches!(r.carry, Carry::Exact | Carry::Merge) {
                    return None;
                }
                continue;
            }
            let main = MainFact::Current;
            old_main |= eligible(&Receipt { main, ..r.clone() });
        }
        Some(Open { at: last, old_main })
    }

    pub(crate) fn missing_signoff_reason(&self) -> Option<String> {
        let r = self.excluded.signoff.as_ref()?;
        self.change
            .signers
            .known()
            .is_ok_and(Vec::is_empty)
            .then(|| format!("missing architect signoff at EVT {} ({})", r.seq, r.why))
    }

    /// `policy`: the document that gave `review`.
    pub(crate) fn require_review(
        &self,
        policy: Result<&PolicyDoc, &str>,
        mut review: Judgement,
        limits: &Limits,
    ) -> anyhow::Result<Judgement> {
        if let Outcome::Stage { refused, .. } = &mut review.outcome
            && let Some(reason) = &self.excluded.receipt
        {
            refused.push(reason.clone());
        }
        let conflict =
            |r: &Receipt| r.verdict == "clean" && r.authenticated() && self.by_writer_family(r);
        if review.lacks_another_family(policy)
            && self.receipts.iter().any(conflict)
            && let Fact::Known(authors) = &self.change.authors
        {
            return Err(WriterConflict {
                wrote: authors.clone(),
                text: review.shown(limits).to_string(),
            }
            .into());
        }
        anyhow::ensure!(review.holds(), "{}", review.shown(limits));
        Ok(review)
    }

    /// A missing writer link prevents judgement even if a policy does not
    /// name authors. Each proof belongs to its own original, never its seat's latest.
    /// `names`: the labels of the bound task.
    pub fn check(
        t: Target<'a>,
        names: &[String],
        events: &[Message],
        on_main: impl Fn(&str) -> bool,
        main_fact: impl Fn(&str) -> MainFact,
        revoked: impl Fn(&str, u64) -> bool,
    ) -> Result<Self, String> {
        let events = originals(events)?;
        let writers = Writers::from_originals(&t, &events, &on_main)?;
        // Standalone bridge fixtures have no forge visit. If the input
        // includes that history, use the same verified visit as dispatch.
        let after = if events.iter().any(|m| {
            m.env.sender == "forge"
                && m.env.kind == "evt.forge.pr"
                && m.env.v == 1
                && m.env
                    .about
                    .as_ref()
                    .is_some_and(|a| a.repo.as_deref() == Some(t.repo) && a.pr == Some(t.pr))
        }) {
            crate::tier::from_originals(t, &events)
                .map_err(|e| e.to_string())?
                .after
        } else {
            0
        };
        let reviews = reviews(t, &events, &writers, VisitCutoff::ForgePush(after), revoked)?;
        Ok(Self::from_originals(
            t, names, writers, reviews, on_main, main_fact,
        ))
    }

    /// `names`: the task's labels by the forge's document. No event gives them.
    pub(crate) fn from_originals(
        t: Target<'a>,
        names: &[String],
        writers: Writers,
        reviews: Reviews<'_>,
        on_main: impl Fn(&str) -> bool,
        main_fact: impl Fn(&str) -> MainFact,
    ) -> Self {
        let authors: Vec<_> = writers.families.into_iter().collect();
        // A finding at the head sets the cutoff independently of whether
        // the reviewer can supply proof for a clean stage.
        let last_finding = reviews
            .eligible
            .iter()
            .filter(|r| !r.signoff && r.event.body["verdict"] == "findings")
            .map(|r| r.event.place.seq)
            .max();
        // One that an objection withdrew is no sign-off, yet its family stays among the
        // signers: an objection must not let that family fill a stage closed to it.
        let mut signers = BTreeSet::new();
        let mut signed = None;
        let objected = reviews.objection.as_ref().map_or(0, |o| o.seq);
        let mut receipts = Vec::new();
        for review in reviews.eligible {
            let m = review.event;
            let b = &m.body;
            let text = |k: &str| b[k].as_str().unwrap_or_default().to_owned();
            let delta = b.get("review_base");
            let proven = review.delta_covered(&on_main);
            let result = review.seat;
            if review.signoff {
                if result.is_ok() && proven {
                    signers.insert(text("family"));
                    if m.place.seq > objected {
                        signed = Some(m.place.seq);
                    }
                }
                continue;
            }
            let proof = match &result {
                Err(e) => ProofFact::Refused((*e).into()),
                Ok(_) if !proven => ProofFact::Refused("review base is not on main".into()),
                Ok(_) => ProofFact::Proven {
                    kind: Proof::Bridge,
                    note: None,
                },
            };
            let effort = match (result.is_ok(), b["receipt_effort"].as_str()) {
                (true, Some(s)) if !s.trim().is_empty() => Fact::Known(s.into()),
                (true, _) => Fact::Unknown("not recorded".into()),
                (false, _) => Fact::Unknown("unauthenticated receipt".into()),
            };
            let reviewed = text("main");
            // What a receipt that is not authenticated says of itself is not believed.
            let worst = match (result.is_ok(), b["worst"].as_str()) {
                (true, Some("P2")) => Worst::P2,
                (true, Some("P3")) => Worst::P3,
                _ => Worst::P1,
            };
            receipts.push(Receipt {
                seq: m.place.seq,
                seat: result.unwrap_or_default(),
                family: text("family"),
                model: text("model"),
                effort,
                runtime: Fact::Unknown("not recorded by receipt".into()),
                verdict: text("verdict"),
                proof,
                main: if !full_head(&reviewed) {
                    MainFact::NotCarried("invalid review main".into())
                } else if reviewed == t.main {
                    MainFact::Current
                } else {
                    main_fact(&reviewed)
                },
                carry: if delta.is_some() {
                    Carry::Delta
                } else {
                    Carry::Exact
                },
                worst,
                mended: None,
            });
        }
        let change = Change {
            repo: Fact::Known(t.repo.into()),
            labels: names.to_vec(),
            authors: Fact::Known(authors),
            contributors: Fact::Known(writers.seats.into_iter().collect()),
            signers: Fact::Known(signers.into_iter().collect()),
            class: label(names, "complexity", &["simple", "standard", "complex"]),
            risk: label(names, "risk", &["low", "ordinary", "sensitive"]),
            last_finding: Fact::Known(last_finding),
        };
        Self {
            target: t,
            change,
            finding_here: last_finding,
            receipts,
            early: BTreeSet::new(),
            excluded: reviews.excluded,
            signed,
            objection: reviews.objection,
        }
    }
}

#[cfg(test)]
mod tests;
