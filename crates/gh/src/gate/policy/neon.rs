//! Authenticate original review receipts, including on hubs with shared intake.
use std::collections::BTreeMap;

use hgl_ai_bus::Bus;
use hgl_ai_proto::{Family, HostRecord, Seat, Verdict, check_head, repo_key};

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
    pub settings: &'a Settings,
    pub repo: &'a str,
}

impl StageReviewers<'_> {
    pub fn eligible(&self, model: Model, seat: &Seat) -> bool {
        !HostRecord::sleeping_seat(self.hosts, seat)
            && model.serves_stage(self.hosts, seat)
            && self
                .bus
                .and_then(|bus| bus.permits_note_sender(self.repo, seat))
                .unwrap_or_else(|| {
                    model == Model::Sol
                        || reviewer_keys(self.settings, self.repo)
                            .is_some_and(|keys| keys.contains_key(seat.as_str()))
                })
    }

    pub fn first(&self, seat: &Seat) -> bool {
        self.eligible(Model::Neon, seat) || self.eligible(Model::Sol, seat)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct VerifiedReviews {
    // Never authorize a routed copy with a different delta base.
    reviews: BTreeMap<u64, hgl_ai_proto::ReviewReceipt>,
}

impl VerifiedReviews {
    #[cfg(test)]
    pub fn fixture(reviews: impl IntoIterator<Item = (u64, hgl_ai_proto::ReviewReceipt)>) -> Self {
        Self {
            reviews: reviews.into_iter().collect(),
        }
    }

    pub async fn read<'a>(
        bus: &Bus,
        s: &Settings,
        repo: &str,
        pr: u64,
        head: &str,
        candidates: impl Iterator<Item = (u64, &'a str)> + Send,
    ) -> Result<Option<Self>> {
        let mut candidates = candidates.peekable();
        if check_head(head).is_err() || candidates.peek().is_none() {
            return Ok(None);
        }
        let hosts = bus.dispatch_hosts(chrono::Utc::now()).await?;
        let seats = Seats::from_hosts(&hosts);
        let keys = reviewer_keys(s, repo);
        let mut reviews = BTreeMap::new();
        for (seq, reviewer) in candidates {
            if seq == 0 || reviews.contains_key(&seq) {
                continue;
            }
            let (notes, _) = bus.read_page(&s.review_inboxes(), seq, 1).await?;
            let Some(item) = notes.first().filter(|item| item.seq == seq) else {
                continue;
            };
            let note = &item.note;
            let Some(r) = crate::state::bound_receipt(
                s.owner_for(repo),
                note,
                note.recipient == s.controller,
            ) else {
                continue;
            };
            if r.repo != repo
                || r.pr != pr
                || r.head != head
                || r.reviewer.as_str() != reviewer
                || r.verdict != Verdict::Clean
                || note.receipt_identity.is_none()
                || !seats.accepts_review(item, &r)
                || !seats.live_reviewer(&r)
            {
                continue;
            }
            let Some(model @ (Model::Neon | Model::Astra)) = Model::receipt(r.family, &r.model)
            else {
                continue;
            };
            if !model.serves_stage(&hosts, &r.reviewer)
                || (model == Model::Astra
                    && !matches!(note.receipt_effort.as_deref(), Some("high" | "xhigh")))
            {
                continue;
            }
            if !item.signed_sender() {
                let Some(key) = keys.and_then(|keys| keys.get(reviewer)) else {
                    continue;
                };
                if bus
                    .signed_note(seq, std::slice::from_ref(key))
                    .await?
                    .as_ref()
                    != Some(note)
                {
                    continue;
                }
            }
            reviews.insert(seq, r);
        }
        Ok((!reviews.is_empty()).then_some(Self { reviews }))
    }

    /// The signed originals are pinned by the Notes window. Their live
    /// reviewer assignments can still change independently.
    pub(crate) fn served_by(&self, hosts: &[hgl_ai_proto::HostRecord]) -> bool {
        let seats = Seats::from_hosts(hosts);
        self.reviews.values().all(|r| {
            seats.live_reviewer(r)
                && Model::receipt(r.family, &r.model)
                    .is_some_and(|m| m.serves_stage(hosts, &r.reviewer))
        })
    }

    pub fn stage(
        &self,
        seq: u64,
        seat: &hgl_ai_proto::Seat,
        model: Model,
        base: Option<&String>,
    ) -> bool {
        self.reviews.get(&seq).is_some_and(|r| {
            &r.reviewer == seat
                && Model::receipt(r.family, &r.model) == Some(model)
                && r.review_base.as_ref() == base
        })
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
        self.reviews.get(&seq).is_some_and(|r| {
            r.head == head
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
                    seq + 1,
                    1,
                    Verdict::Findings,
                    true,
                    (Family::Gpt, "gpt-6.3-astra", "r6", None),
                );
                assert_eq!(rounds.at(&r.head).verdict(), Some(Verdict::Findings));
            }
        }
    }
}
