//! Authenticate original review receipts, including on hubs with shared intake.
use std::collections::BTreeMap;

use hgl_ai_bus::Bus;
use hgl_ai_proto::{Family, HostRecord, Kind, ReviewReceipt, Seat, Verdict, check_head, repo_key};

use super::Model;
use crate::land::check::Seats;
use crate::{Result, Settings};

fn reviewer_keys<'a>(s: &'a Settings, repo: &str) -> Option<&'a BTreeMap<String, String>> {
    s.gates.get(&repo_key(repo)).map(|g| &g.reviewer_keys)
}

/// A request needs a possible path to a usable receipt. The actual original
/// and its signature are checked independently when it arrives.
pub(crate) struct StageReviewers<'a> {
    pub hosts: &'a [HostRecord],
    pub bus: Option<&'a Bus>,
    pub repo: &'a str,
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
        self.assigned(seat) && model.serves(self.hosts, seat)
    }

    // A manual assignment can use a reviewer outside the automatic preferences.
    pub fn assigned(&self, seat: &Seat) -> bool {
        self.available(seat) && reviewer(self.hosts, seat).is_some()
    }
}

/// All live advertisements must describe the same reviewer binding.
fn reviewer<'a>(hosts: &'a [HostRecord], seat: &Seat) -> Option<&'a hgl_ai_proto::SeatRecord> {
    let mut records = hosts
        .iter()
        .flat_map(|h| &h.seats)
        .filter(|s| &s.seat == seat);
    let first = records.next()?;
    (first.role == hgl_ai_proto::Role::Reviewer
        && !first.model.trim().is_empty()
        && records.all(|s| {
            s.role == first.role
                && s.family == first.family
                && s.model == first.model
                && s.effort == first.effort
                && s.runtime == first.runtime
        }))
    .then_some(first)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct VerifiedReviews {
    reviews: BTreeMap<u64, Original>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct Original {
    receipt: ReviewReceipt,
    binding: Option<(hgl_ai_proto::Runtime, Option<String>)>,
    assignment: Option<u64>,
    confirmation: bool,
}

/// A set sends one typed request per member. Another member's request,
/// a superseded assignment or a request after the original cannot bind it.
async fn assignment(
    bus: &Bus,
    s: &Settings,
    r: &ReviewReceipt,
    seq: u64,
    controller_key: Option<&str>,
) -> Result<Option<u64>> {
    let mut from = 1;
    let mut found = None;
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
            // Note validation also checks set membership at the envelope head.
            found = (item.seq < seq
                && n.head.as_ref() == Some(&r.head)
                && n.review.is_some()
                && n.base
                    .as_ref()
                    .is_none_or(|b| b == r.review_base.as_ref().unwrap_or(&r.main)))
            .then_some((item.seq, n.sender == s.controller));
        }
        from = last + 1;
    }
    let Some((request, controller)) = found else {
        return Ok(None);
    };
    if let Some(key) = controller_key
        && (!controller || bus.signed_note(request, &[key.to_owned()]).await?.is_none())
    {
        return Ok(None);
    }
    Ok(Some(request))
}

fn binding(
    hosts: &[HostRecord],
    r: &ReviewReceipt,
) -> Option<(hgl_ai_proto::Runtime, Option<String>)> {
    reviewer(hosts, &r.reviewer)
        .filter(|s| s.family == r.family && s.model == r.model)
        .map(|s| (s.runtime, s.effort.clone()))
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
                            confirmation: false,
                        },
                    )
                })
                .collect(),
        }
    }

    pub async fn read<'a>(
        bus: &Bus,
        s: &Settings,
        repo: &str,
        pr: u64,
        (head, main): (&str, &str),
        candidates: impl Iterator<Item = (u64, &'a str)> + Send,
    ) -> Result<Option<Self>> {
        let mut candidates = candidates.peekable();
        if check_head(head).is_err() || check_head(main).is_err() || candidates.peek().is_none() {
            return Ok(None);
        }
        let hosts = bus.dispatch_hosts(chrono::Utc::now()).await?;
        let seats = Seats::from_hosts(&hosts);
        let keys = reviewer_keys(s, repo);
        let mut proof = Self::default();
        for (seq, reviewer) in candidates {
            if seq == 0 || proof.reviews.contains_key(&seq) {
                continue;
            }
            let (notes, _) = bus.read_page(&s.review_inboxes(), seq, 1).await?;
            let Some(item) = notes.first().filter(|item| item.seq == seq) else {
                continue;
            };
            let note = &item.note;
            let confirmation =
                crate::state::confirmed_review(s.owner_for(repo), &s.controller, note);
            let confirmed = confirmation.is_some();
            let Some(r) = confirmation
                .or_else(|| crate::state::bound_receipt(s.owner_for(repo), note, false))
            else {
                continue;
            };
            let Some(live) = binding(&hosts, &r) else {
                continue;
            };
            // The caller checks delta ancestry against actual main. A full
            // review must name that main directly.
            if r.repo != repo
                || r.pr != pr
                || r.head != head
                || (r.review_base.is_none() && r.main != main)
                || r.reviewer.as_str() != reviewer
                || r.verdict != Verdict::Clean
                || crate::state::forwarded_from(item.msg_id.as_deref()).is_some()
                || (!confirmed && !seats.accepts_review(item, &r))
                || (!confirmed && note.receipt_identity.is_some() && note.receipt_effort != live.1)
            {
                continue;
            }
            // Interim owner rule: a signed statement from the assigned
            // reviewer can predate role stamps. Never ignore a conflicting stamp.
            let interim = confirmed || note.receipt_identity.is_none();
            let mut needs_request = interim;
            if interim
                && (r.evidence.trim().is_empty() || item.msg_id.as_ref() != Some(&note.msg_id()))
            {
                continue;
            }
            let mut controller_key = None;
            if confirmed {
                // The controller is the attester, not the reviewer. On a
                // shared hub verify both its signature and the signature on
                // its earlier assignment under that same publisher.
                if !item.signed_sender() {
                    controller_key = bus.original_signer(item).await?;
                    if controller_key.is_none()
                        || bus.permits_note_sender(repo, &s.controller).is_some()
                    {
                        continue;
                    }
                }
            } else if !item.signed_sender() {
                if let Some(key) = keys.and_then(|keys| keys.get(reviewer)) {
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
                        || bus.original_signer(item).await?.is_none()
                    {
                        continue;
                    }
                    needs_request = true;
                }
            }
            let assignment_seq = if needs_request {
                let Some(request) =
                    Box::pin(assignment(bus, s, &r, seq, controller_key.as_deref())).await?
                else {
                    continue;
                };
                Some(request)
            } else {
                None
            };
            proof.reviews.insert(
                seq,
                Original {
                    receipt: r,
                    binding: Some(live),
                    assignment: assignment_seq,
                    confirmation: confirmed,
                },
            );
        }
        Ok((!proof.reviews.is_empty()).then_some(proof))
    }

    pub(crate) fn served_by(&self, hosts: &[HostRecord]) -> bool {
        self.reviews
            .values()
            .all(|original| binding(hosts, &original.receipt) == original.binding)
    }

    pub fn matches(&self, seq: u64, r: &ReviewReceipt) -> bool {
        self.reviews
            .get(&seq)
            .is_some_and(|original| &original.receipt == r)
    }

    /// Confirmation time is not review time. Without the reviewer's own
    /// sequence, never use a confirmation to clear a finding after the ask.
    pub fn cutoff(&self, seq: u64) -> u64 {
        self.reviews
            .get(&seq)
            .filter(|r| r.confirmation)
            .and_then(|r| r.assignment)
            .unwrap_or(seq)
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
        for non_complex in [true, false] {
            let rule = Rule::for_authors(&[Family::Gpt], non_complex);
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
