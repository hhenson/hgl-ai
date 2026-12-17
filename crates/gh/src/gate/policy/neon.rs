//! Authenticate original review receipts, including on hubs with shared intake.
use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_bus::{Bus, StreamNote};
use hgl_ai_proto::{Family, HostRecord, Kind, ReviewReceipt, Seat, Verdict, check_head, repo_key};

use super::Model;
use crate::land::check::Seats;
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
    #[serde(skip)]
    publishers: BTreeMap<Seat, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct Original {
    receipt: ReviewReceipt,
    binding: Option<Binding>,
    assignment: Option<u64>,
    confirmation: Option<u64>,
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

/// Bind the request in force at the original's sequence. Later assignments
/// end its authority for live proof without changing the historical answer.
async fn assignment(
    bus: &Bus,
    s: &Settings,
    r: &ReviewReceipt,
    seq: u64,
    checkout: Option<&hgl_ai_proto::ReviewCheckout>,
    keys: &BTreeMap<Seat, Vec<String>>,
) -> Result<Option<Assignment>> {
    let mut from = 1;
    let mut found = None;
    let mut same_head = 0;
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
                continue;
            }
            if item.seq >= seq {
                return Ok(found.map(|request| Assignment {
                    request,
                    current: false,
                }));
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
    Ok(found.map(|request| Assignment {
        request,
        current: true,
    }))
}

fn binding(hosts: &[HostRecord], r: &ReviewReceipt) -> Option<Binding> {
    reviewer(hosts, &r.reviewer)
        .filter(|(_, s)| s.family == r.family && s.model == r.model)
        .map(|(host, s)| (s.runtime, s.effort.clone(), host.to_owned()))
}

enum Purpose<'a> {
    Gate(&'a str),
    History { finding: u64 },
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
                        },
                    )
                })
                .collect(),
            ..Default::default()
        }
    }

    pub(crate) fn publishers_current(&self, s: &Settings) -> bool {
        if self.publishers.is_empty() {
            return true;
        }
        let live = s.review_publishers.keys(&s.controller, &s.coord_seat);
        self.publishers
            .iter()
            .all(|(seat, keys)| live.get(seat) == Some(keys))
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
            Purpose::Gate(main),
        ))
        .await?
        .current)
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
            || matches!(purpose, Purpose::Gate(m) if check_head(m).is_err())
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
        for (seq, reviewer) in candidates {
            if seq == 0 || proof.reviews.contains_key(&seq) {
                continue;
            }
            let (notes, _) = bus.read_page(&s.review_inboxes(), seq, 1).await?;
            let Some(item) = notes.first().filter(|item| item.seq == seq) else {
                continue;
            };
            let note = &item.note;
            let pin = keys.and_then(|k| k.get(reviewer));
            let shared = !item.signed_sender() && pin.is_none();
            let optional = !shared && note.recipient == s.controller;
            let Some(r) = crate::state::bound_receipt(s.owner_for(repo), note, optional) else {
                continue;
            };
            let mut live = binding(&hosts, &r).filter(|live| {
                seats.accepts_review(item, &r)
                    && ((note.receipt_checkout.is_none() && note.receipt_effort.is_none())
                        || note.receipt_effort == live.1)
            });
            if live.is_none() && !matches!(purpose, Purpose::History { .. }) {
                continue;
            }
            let main = match purpose {
                Purpose::Gate(main) => main,
                Purpose::History { .. } | Purpose::PriorScope => &r.main,
            };
            // The caller checks delta ancestry against actual main. A full
            // review must name that main directly.
            if r.repo != repo
                || r.pr != pr
                || r.head != head
                || (r.review_base.is_none() && r.main != main)
                || r.reviewer.as_str() != reviewer
                || (!matches!(purpose, Purpose::PriorScope) && r.verdict != Verdict::Clean)
                || (matches!(purpose, Purpose::PriorScope)
                    && (note.receipt_checkout.is_none() || note.receipt_identity.is_none()))
                || note
                    .receipt_checkout
                    .as_ref()
                    .is_some_and(|c| c.main != r.main || c.stream.as_ref() != Some(&generation))
                || crate::state::forwarded_from(item.msg_id.as_deref()).is_some()
                || !Seats::review_stamp_matches(note, &r)
            {
                continue;
            }
            // Interim owner rule: a signed statement from the assigned
            // reviewer can predate role stamps. Never ignore a conflicting stamp.
            let interim =
                note.receipt_identity.is_none() || (shared && note.receipt_checkout.is_none());
            let needs_request = interim || shared || note.receipt_checkout.is_some();
            if interim && item.msg_id.as_ref() != Some(&note.msg_id()) {
                continue;
            }
            if !item.signed_sender() {
                if let Some(key) = pin {
                    if bus
                        .signed_note(seq, std::slice::from_ref(key))
                        .await?
                        .as_ref()
                        != Some(note)
                    {
                        continue;
                    }
                } else {
                    // Shared intake only accepts a retained, assigned original.
                    if bus.permits_note_sender(repo, &r.reviewer).is_some()
                        || item.msg_id.as_deref() != Some(&note.msg_id())
                        || !authenticated(bus, &publishers, item).await?
                    {
                        continue;
                    }
                    // Registry and signature establish historical origin.
                    // Today's advertisement is required only for live credit.
                    if self::reviewer(&hosts, &r.reviewer)
                        .is_none_or(|(host, _)| s.review_publishers.host(&r.reviewer) != Some(host))
                    {
                        if !matches!(purpose, Purpose::History { .. }) {
                            continue;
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
                None
            };
            let mut confirmation = None;
            let assignment_seq = if needs_request {
                let Some(Assignment { request, current }) = assigned else {
                    continue;
                };
                if !current {
                    if !matches!(purpose, Purpose::History { .. }) {
                        continue;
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
                        continue;
                    }
                }
                if !request.signed_sender() {
                    proof.track(&publishers, &request.note.sender);
                }
                if confirmation.is_some() {
                    proof.track(&publishers, &s.controller);
                }
                Some(request.seq)
            } else {
                assigned.map(|a| a.request.seq)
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
                proof.track(&publishers, &r.reviewer);
            }
            proof.reviews.insert(
                seq,
                Original {
                    receipt: r,
                    binding: Some(live),
                    assignment: assignment_seq,
                    confirmation,
                },
            );
        }
        if (!completed.is_empty() || !proof.reviews.is_empty())
            && bus.notes_tail().await?.0 != generation
        {
            return Ok(Verification::default());
        }
        Ok(Verification {
            completed,
            current: (!proof.reviews.is_empty()).then_some(proof),
        })
    }

    fn track(&mut self, publishers: &BTreeMap<Seat, Vec<String>>, seat: &Seat) {
        if let Some(keys) = publishers.get(seat) {
            self.publishers.insert(seat.clone(), keys.clone());
        }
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
