//! Evidence for a console-authorized owner request. Keep the observation
//! interval open across scoped holds, final Forge reads and the lease check.

use super::*;
use crate::land::owner::{Authority, Protection};

pub(super) struct OwnerDispatch<'a> {
    authority: &'a Authority,
    authors: crate::authors::Authorship,
    builds: Protection,
    hosts: &'a [HostRecord],
    review: [u8; 32],
}

impl<'a> OwnerDispatch<'a> {
    pub(super) async fn capture(
        authority: &'a Authority,
        forge: &impl Forge,
        bus: &Bus,
        s: &Settings,
        hosts: &'a [HostRecord],
        pull: &Read<LandPull>,
        expected: Option<[u8; 32]>,
    ) -> Result<Box<Self>> {
        let t = &authority.work.target;
        let review =
            expected.ok_or_else(|| Error::LandingStopped("missing owner review".into()))?;
        let fresh = Box::pin(forge.land_pull(&t.repo, t.pr)).await?;
        if pull.as_ref() != Ok(&fresh) {
            return Err(Error::LandingStopped(
                "owner pull changed during submission".into(),
            ));
        }
        let authors = Box::pin(crate::authors::bound(
            bus,
            &t.repo,
            t.pr,
            &fresh.branch,
            None,
        ))
        .await?;
        let builds = Box::pin(t.protection(bus, s))
            .await?
            .ok_or_else(|| Error::LandingStopped("owner build protection changed".into()))?;
        Ok(Box::new(Self {
            authority,
            authors,
            builds,
            review,
            hosts,
        }))
    }

    /// Recheck the owner task and exact review decision. The shared guard
    /// checks the pull, hosted CI, review threads and owner questions.
    pub(super) async fn check_forge(
        &self,
        forge: &impl Forge,
        s: &Settings,
        bus: &Bus,
        pull: &Read<LandPull>,
        evidence: &Evidence,
    ) -> Result<()> {
        let t = &self.authority.work.target;
        let p = pull
            .as_ref()
            .map_err(|e| Error::LandingStopped(e.clone()))?;
        if !Box::pin(self.authority.work.matches(forge, s, p)).await? {
            return Err(Error::LandingStopped("owner task changed".into()));
        }
        let verified = if policy::gpt(&self.authors.families) {
            Box::pin(policy::VerifiedReviews::read(
                bus,
                s,
                &t.repo,
                t.pr,
                (&t.head, &t.main),
                evidence.clean_at_head(&t.head),
            ))
            .await?
        } else {
            None
        };
        if review_digest(p, &self.authors.families, evidence, verified.as_ref()) != self.review {
            return Err(Error::LandingStopped("owner review changed".into()));
        }
        Ok(())
    }

    /// Use the closing strict host read for the receipt fold, including
    /// newly eligible objections. Compare only identities used by this PR.
    fn same_reviewers(&self, live: &[HostRecord], evidence: &Evidence) -> bool {
        // A runtime or effort change can invalidate an otherwise identical
        // review without advancing Notes. Ignore host heartbeat and turn data.
        fn binding(r: &hgl_ai_proto::SeatRecord) -> impl PartialEq + '_ {
            (r.role, r.family, &r.model, &r.runtime, &r.effort)
        }
        let same = |seat: &str| {
            let serves = |r: &&hgl_ai_proto::SeatRecord| r.seat.as_str() == seat;
            let before = self.hosts.iter().flat_map(|h| &h.seats).filter(serves);
            let after = live.iter().flat_map(|h| &h.seats).filter(serves);
            before.map(binding).eq(after.map(binding))
        };
        evidence.reviews.iter().all(|r| same(&r.reviewer))
            && evidence.signoffs.iter().all(|r| same(&r.seat))
            && evidence.objections.iter().all(|r| same(&r.seat))
    }

    /// Keep raw target notes only. Eligibility depends on live seat records
    /// and must be judged again after any host change.
    pub(super) async fn target_notes(
        &self,
        bus: &Bus,
        s: &Settings,
        first: u64,
        through: u64,
    ) -> Result<Vec<StreamNote>> {
        let t = &self.authority.work.target;
        let owner = s.owner_for(&t.repo);
        let bound =
            |note: &Note| crate::gate::bound_receipt(owner, note, note.recipient == s.controller);
        let target = |note: &Note| {
            // Direct controller receipts may identify the PR only in JSON.
            if let Some(r) = bound(note) {
                return r.pr == t.pr && repo_key(&r.repo) == t.repo;
            }
            // Preserve unreadable receipts and plain architect statements,
            // even when the sender is not currently an architect.
            (note.kind == hgl_ai_proto::Kind::Receipt
                && note.issue == t.pr
                && note.repo.as_deref().is_some_and(|r| repo_key(r) == t.repo))
                || plain(note).is_some_and(|(_, repo, pr, _)| repo == t.repo && pr == t.pr)
        };
        // The source a review delivery claims, whatever pull request it names.
        let source = |n: &StreamNote| {
            bound(&n.note)
                .filter(|r| r.kind == hgl_ai_proto::ReceiptKind::Review)
                .map(|_| crate::state::review_sequence(n.seq, n.msg_id.as_deref()))
        };
        let mut records = read_review_notes(bus, s, first, through, |note| {
            target(note) || bound(note).is_some_and(|r| r.kind == hgl_ai_proto::ReceiptKind::Review)
        })
        .await?;
        // As the land check scan: a delivery of another pull request that
        // claims a target delivery's source first stays, so the fold decides
        // the same source (hgl-ai#2588).
        let claimed: BTreeSet<u64> = records
            .iter()
            .filter(|n| target(&n.note))
            .filter_map(source)
            .collect();
        records.retain(|n| target(&n.note) || source(n).is_some_and(|q| claimed.contains(&q)));
        #[cfg(all(test, feature = "integration-tests"))]
        let _ = dispatch_fixture::OWNER_INBOX_SCANS.try_with(|scans| {
            scans
                .borrow_mut()
                .push(records.iter().map(|r| r.seq).collect());
        });
        Ok(records)
    }

    pub(super) async fn validate(
        &self,
        s: &Settings,
        bus: &Bus,
        pull: &Read<LandPull>,
        scope: &Shared,
        records: &[StreamNote],
    ) -> Result<Box<Evidence>> {
        let p = pull
            .as_ref()
            .map_err(|e| Error::LandingStopped(e.clone()))?;
        let t = &self.authority.work.target;
        let hosts = bus.dispatch_hosts(chrono::Utc::now()).await?;
        let live = Seats::from_hosts(&hosts);
        let mut evidence =
            scoped_evidence(records, s.owner_for(&t.repo), &s.controller, &live, Some(t))
                .remove(&(t.repo.clone(), t.pr))
                .unwrap_or_default();
        evidence
            .reviews
            .retain(|r| !r.clean || !self.authors.seats.contains(&r.reviewer));
        if !self.same_reviewers(&hosts, &evidence) {
            return Err(Error::LandingStopped("owner review changed".into()));
        }
        let latest =
            shared_facts(bus, s, &t.repo, &s.gate_rules(&t.repo), &hosts, Vec::new()).await?;
        if latest.controller_hosts != scope.controller_hosts
            || latest.mode != scope.mode
            || latest.holds != scope.holds
        {
            return Err(Error::LandingStopped("owner dispatch scope changed".into()));
        }
        let (authors, attributed, registered, protected) = tokio::try_join!(
            Box::pin(crate::authors::bound(bus, &t.repo, t.pr, &p.branch, None)),
            Box::pin(crate::authors::registered(bus, t)),
            Box::pin(self.authority.current_generation(bus)),
            Box::pin(self.builds.unchanged(bus)),
        )?;
        if authors != self.authors || !attributed || !registered || !protected {
            return Err(Error::LandingStopped(
                "owner landing protection changed".into(),
            ));
        }
        Ok(Box::new(evidence))
    }
}
