//! Evidence for a console-authorized owner request. Keep the observation
//! interval open across scoped holds, final Forge reads and the lease check.

use super::*;
use crate::land::owner::{Authority, Protection};

pub(super) struct OwnerDispatch<'a> {
    authority: &'a Authority,
    authors: crate::authors::Authorship,
    builds: Protection,
    hosts: &'a [HostRecord],
    receipts: Vec<StreamNote>,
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
            receipts: Box::pin(read_review_notes(bus, s)).await?,
        }))
    }

    /// Recheck the task, review tier, pull and its question scope under
    /// the landing guard. The second pull must still be the one we scoped.
    pub(super) async fn check_forge(
        &self,
        forge: &impl Forge,
        s: &Settings,
        bus: &Bus,
        pull: &Read<LandPull>,
        evidence: &Evidence,
        non_complex: Option<bool>,
    ) -> Result<()> {
        let t = &self.authority.work.target;
        let p = pull
            .as_ref()
            .map_err(|e| Error::LandingStopped(e.clone()))?;
        if !Box::pin(self.authority.work.matches(forge, s, p)).await? {
            return Err(Error::LandingStopped("owner task changed".into()));
        }
        if policy::gpt(&self.authors.families) != non_complex.is_some() {
            return Err(Error::LandingStopped("owner review scope changed".into()));
        }
        let verified = if non_complex.is_some() {
            Box::pin(policy::VerifiedReviews::read(
                bus,
                s,
                &t.repo,
                t.pr,
                &t.head,
                evidence.clean_at_head(&t.head),
            ))
            .await?
        } else {
            None
        };
        if review_digest(
            p,
            &self.authors.families,
            non_complex.unwrap_or(false),
            evidence,
            verified.as_ref(),
        ) != self.review
        {
            return Err(Error::LandingStopped("owner review changed".into()));
        }
        // GPT reviews repeat the pull, question and thread checks in the shared guard.
        if non_complex.is_some() {
            return Ok(());
        }
        if Box::pin(forge.land_pull(&t.repo, t.pr)).await? != *p
            || Box::pin(read_question(
                forge,
                s,
                bus,
                &t.repo,
                &s.gate_rules(&t.repo),
                pull,
            ))
            .await
                != Ok(None)
        {
            return Err(Error::LandingStopped(
                "owner pull or question changed".into(),
            ));
        }
        let list = Box::pin(forge.review_threads(&t.repo, t.pr)).await?;
        let threads = crate::gate::unresolved_threads(&list, &s.review_bot);
        if threads.other > 0 || threads.bot_at(&t.head) > 0 {
            return Err(Error::LandingStopped("owner review threads changed".into()));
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

    pub(super) async fn validate(
        &self,
        s: &Settings,
        bus: &Bus,
        pull: &Read<LandPull>,
        scope: &Shared,
    ) -> Result<Box<Evidence>> {
        let p = pull
            .as_ref()
            .map_err(|e| Error::LandingStopped(e.clone()))?;
        let t = &self.authority.work.target;
        let hosts = bus.dispatch_hosts(chrono::Utc::now()).await?;
        let live = Seats::from_hosts(&hosts);
        let mut evidence = scoped_evidence(
            &self.receipts,
            s.owner_for(&t.repo),
            &s.controller,
            &live,
            Some(t),
        )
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
