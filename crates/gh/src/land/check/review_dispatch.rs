//! Pin the obligations of a GPT review across the durable submission record.
//! A host, ledger or build write need not advance the review Notes window.
use super::*;
use crate::gate::DispatchReview;

pub(super) struct ReviewDispatch<'a> {
    review: &'a DispatchReview<'a>,
    repo: &'a str,
    main: &'a str,
    required: Vec<String>,
    streams: [i128; 3],
    revision: Option<u64>,
    passes: Vec<crate::builds::DispatchPass>,
    pub(super) hosts: Vec<HostRecord>,
    scope: Shared,
}

const STEP: &str = "dispatching the checked Land ask";

async fn recipe(bus: &Bus, repo: &str, required: &[String]) -> Result<Option<u64>> {
    if required.is_empty() {
        return Ok(None);
    }
    let recipe = bus
        .build_get(&hgl_ai_proto::build::recipe_key(repo))
        .await?
        .ok_or_else(|| Error::LandingStopped("missing build recipe at dispatch".into()))?;
    Ok(Some(recipe.revision))
}

impl<'a> ReviewDispatch<'a> {
    pub(super) async fn capture(
        review: &'a DispatchReview<'a>,
        forge: &impl Forge,
        bus: &Bus,
        repo: &'a str,
        main: &'a str,
    ) -> Result<Box<Self>> {
        let s = review.settings;
        let required = Box::pin(review.review_requirements(forge, repo, main)).await?;
        let streams = Box::pin(bus.build_evidence_identities()).await?;
        let revision = Box::pin(recipe(bus, repo, &required)).await?;
        let passes =
            Box::pin(review.review_passes(forge, bus, repo, main, &required, revision)).await?;
        let hosts = Box::pin(bus.dispatch_hosts(chrono::Utc::now())).await?;
        let scope = Box::pin(shared_facts(
            bus,
            s,
            repo,
            &s.gate_rules(repo),
            &hosts,
            Vec::new(),
        ))
        .await?;
        Ok(Box::new(Self {
            review,
            repo,
            main,
            required,
            streams,
            revision,
            passes,
            hosts,
            scope,
        }))
    }

    fn same_reviewers(&self, hosts: &[HostRecord]) -> bool {
        fn binding(r: &hgl_ai_proto::SeatRecord) -> impl PartialEq + '_ {
            (r.role, r.family, &r.model, &r.runtime, &r.effort)
        }
        let facts = self.review.facts;
        if facts.verified.as_ref().is_some_and(|v| !v.served_by(hosts)) {
            return false;
        }
        let Some(Ok(receipts)) = &facts.receipts else {
            return false;
        };
        receipts
            .iter()
            .filter(|r| r.receipt.head == facts.pr.head)
            .all(|r| {
                let serves = |s: &&hgl_ai_proto::SeatRecord| s.seat.as_str() == r.sender;
                let before = self.hosts.iter().flat_map(|h| &h.seats).filter(serves);
                let after = hosts.iter().flat_map(|h| &h.seats).filter(serves);
                before.map(binding).eq(after.map(binding))
            })
    }

    async fn validate(&self, forge: &impl Forge, bus: &Bus) -> Result<BTreeSet<u64>> {
        let s = self.review.settings;
        let repo = self.repo;
        let facts = self.review.facts;
        let pr = &facts.pr;
        let authors = Box::pin(crate::authors::bound(
            bus,
            repo,
            pr.number,
            &pr.branch,
            self.review.closes,
        ))
        .await?;
        if facts.authors.as_ref() != Some(&Ok(authors.families))
            || authors.seats != facts.author_seats
        {
            return Err(Error::LandingStopped("review attribution changed".into()));
        }
        if Box::pin(recipe(bus, repo, &self.required)).await? != self.revision
            || Box::pin(self.review.review_passes(
                forge,
                bus,
                repo,
                self.main,
                &self.required,
                self.revision,
            ))
            .await?
                != self.passes
            || Box::pin(bus.build_evidence_identities()).await? != self.streams
        {
            return Err(Error::LandingStopped(
                "review build protection changed".into(),
            ));
        }
        let hosts = Box::pin(bus.dispatch_hosts(chrono::Utc::now())).await?;
        let scope = Box::pin(shared_facts(
            bus,
            s,
            repo,
            &s.gate_rules(repo),
            &hosts,
            Vec::new(),
        ))
        .await?;
        if !self.same_reviewers(&hosts)
            || scope.mode != self.scope.mode
            || scope.holds != self.scope.holds
            || scope.controller_hosts != self.scope.controller_hosts
        {
            return Err(Error::LandingStopped(
                "review dispatch scope changed".into(),
            ));
        }
        Ok(authors.tasks)
    }

    async fn check_hosted(&self, forge: &impl Forge) -> Result<()> {
        let rules = self.review.settings.gate_rules(self.repo);
        let skipped = !rules.verdicts.is_empty() && self.required.is_empty();
        if rules.hosted_advisory_after_builds() && !skipped {
            return Ok(());
        }
        let head = &self.review.facts.pr.head;
        let checks = Box::pin(forge.commit_checks(self.repo, head)).await?;
        let judge = |paths: &[crate::forge::ChangedPath]| {
            policy::CheckRules::from(&rules).judge(Some(&checks), skipped, paths)
        };
        let mut result = judge(&[]);
        if result.needs_paths {
            let paths =
                Box::pin(crate::gate::comparison(forge, self.repo, self.main, head)).await?;
            result = judge(&paths);
        }
        if !result.failed.is_empty() || !result.absent.is_empty() || !result.open.is_empty() {
            return Err(Error::LandingStopped(format!(
                "hosted checks at dispatch failed {:?}, missing {:?}, pending {:?}",
                result.failed, result.absent, result.open
            )));
        }
        Ok(())
    }

    pub(super) async fn finish(
        &self,
        forge: &impl Forge,
        guard: crate::guard::Guard<'_>,
        pull: &Read<LandPull>,
        question: &Read<Option<String>>,
        notes: (String, u64, u64),
    ) -> Result<()> {
        let bus = guard
            .bus()
            .ok_or_else(|| crate::invalid("missing Land ask hub"))?;
        let s = self.review.settings;
        let repo = self.repo;
        #[cfg(all(test, feature = "integration-tests"))]
        dispatch_fixture::pause(&dispatch_fixture::AFTER_DISPATCH_READS).await;
        Box::pin(guard.check(STEP)).await?;
        #[cfg(all(test, feature = "integration-tests"))]
        dispatch_fixture::pause(&dispatch_fixture::REVIEW_GUARD_COMPLETE).await;
        Box::pin(self.review.review_current(forge, bus, repo, self.main)).await?;
        #[cfg(all(test, feature = "integration-tests"))]
        dispatch_fixture::pause(&dispatch_fixture::AFTER_REVIEW_CHECKS).await;

        // Recheck the specific records across the lease refresh. One retry
        // permits an unrelated heartbeat without accepting replacement evidence.
        let mut before = Box::pin(bus.landing_evidence_position()).await?;
        for _attempt in 0..2 {
            let tasks = Box::pin(self.validate(forge, bus)).await?;
            #[cfg(all(test, feature = "integration-tests"))]
            if _attempt == 0 {
                dispatch_fixture::pause(&dispatch_fixture::BEFORE_REVIEW_LEASE_REFRESH).await;
            }
            Box::pin(guard.check(STEP)).await?;
            if Box::pin(policy::non_complex(forge, s, repo, &tasks)).await?
                != self.review.facts.simple
            {
                return Err(Error::LandingStopped("review task class changed".into()));
            }
            if pull.as_ref()
                != Ok(&Box::pin(forge.land_pull(repo, self.review.facts.pr.number)).await?)
                || &Box::pin(read_question(
                    forge,
                    s,
                    bus,
                    repo,
                    &s.gate_rules(repo),
                    pull,
                ))
                .await
                    != question
            {
                return Err(Error::LandingStopped(
                    "reviewed pull or owner question changed at dispatch".into(),
                ));
            }
            Box::pin(self.check_hosted(forge)).await?;
            Box::pin(self.review.review_threads(forge, repo)).await?;
            Box::pin(guard.check(STEP)).await?;
            let after = Box::pin(bus.landing_evidence_position()).await?;
            if before == after {
                if Box::pin(bus.notes_window()).await? != notes {
                    return Err(Error::LandingStopped(
                        "review Notes changed before dispatch".into(),
                    ));
                }
                return Ok(());
            }
            before = after;
        }
        Err(Error::LandingStopped(
            "review evidence still changing".into(),
        ))
    }
}
