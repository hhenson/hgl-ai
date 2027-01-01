//! The green gate owns the deadline. Only the missing reviews and their
//! dependants stay out of the next formation, until the gaps close.
use super::*;
use crate::journal::ReviewWait;

/// Landing proofs for the current front and the next wake-up they require.
#[derive(Default)]
pub(super) struct Check {
    pub held: bool,
    pub missing: BTreeSet<String>,
    pub minutes: u64,
    pub due: Option<Time>,
    pub expired: bool,
}

impl Check {
    /// Report whether the gate's saved review state needs a write.
    pub(super) fn update(&mut self, wait: &mut ReviewWait, now: Time, progress: &Progress) -> bool {
        let previous = wait.since;
        wait.observe(
            now,
            matches!(progress, Progress::Passed(_)) && !self.missing.is_empty(),
        );
        self.due = wait.since.and_then(|_| wait.deadline(now, self.minutes));
        self.expired = wait.since.is_some() && self.due.is_none();
        if self.expired {
            wait.exclude(std::mem::take(&mut self.missing));
        }
        self.expired || previous != wait.since
    }
}

/// Of each request, the `main` of its merge and why its paths could not be listed.
pub(super) type PathFailures = BTreeMap<String, (String, anyhow::Error)>;

pub(super) const PREDECESSOR: &str = "waiting for landing proofs on this change or a predecessor";

impl Lander {
    /// Keep out each queued ask that depends on one that is out. Gives the asks whose paths
    /// could not be listed. The future is made here, out of the deep stack of the forming.
    #[inline(never)]
    pub(super) fn extend_reviews<'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        order: &'f [Admission],
        reviews: &'f mut ReviewWait,
        queued: &'f [&'f LandAsk],
    ) -> futures::future::BoxFuture<'f, Result<PathFailures>> {
        let work = self.extended(lane, r, s, order, reviews, queued);
        Box::pin(crate::git::preview(work))
    }

    async fn extended(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        order: &[Admission],
        reviews: &mut ReviewWait,
        queued: &[&LandAsk],
    ) -> Result<PathFailures> {
        let ws = &lane.remotes.as_ref().context("no Git remotes")?.ws;
        let repo = &lane.repo;
        let renew = || self.keep_lease(repo, r, s);
        let mut scan = Scan::new(&mut lane.review_ancestry, queued);
        let failures = scan.paths(&mut lane.merges, &renew, ws).await?;
        reviews
            .extend(queued, order, &lane.gates, &mut scan, renew, ws)
            .await?;
        Ok(failures)
    }
}

/// Paths belong to a particular merge on published main. Ancestry depends
/// only on the two commits and can survive a change of main.
pub(super) struct Scan<'a> {
    ancestry: &'a mut BTreeMap<(String, String), bool>,
    paths: BTreeMap<String, &'a BTreeSet<String>>,
}

pub(super) trait Paths {
    async fn paths(&self, merge: &Merges) -> Result<BTreeSet<String>>;
}

impl Paths for &GitWorkspace {
    async fn paths(&self, merge: &Merges) -> Result<BTreeSet<String>> {
        use crate::evidence::carry;
        let (_, mut paths) = carry::comparison(self, &merge.main, &merge.head).await?;
        paths.extend(carry::files(self, &merge.main, &merge.tree, false).await?);
        Ok(paths)
    }
}

pub(super) trait Ancestry {
    async fn ancestor(&self, a: &str, b: &str, known: bool) -> Result<bool>;
}

impl Ancestry for &GitWorkspace {
    async fn ancestor(&self, a: &str, b: &str, known: bool) -> Result<bool> {
        if known {
            self.known_ancestor(a, b).await
        } else {
            self.is_ancestor(a, b).await
        }
    }
}

#[cfg(test)]
impl<F: AsyncFn(&Merges) -> Result<BTreeSet<String>>> Paths for F {
    async fn paths(&self, merge: &Merges) -> Result<BTreeSet<String>> {
        self(merge).await
    }
}

#[cfg(test)]
impl<F: AsyncFn(&str, &str, bool) -> Result<bool>> Ancestry for F {
    async fn ancestor(&self, a: &str, b: &str, known: bool) -> Result<bool> {
        self(a, b, known).await
    }
}

impl<'a> Scan<'a> {
    pub(super) fn new(
        ancestry: &'a mut BTreeMap<(String, String), bool>,
        queued: &[&LandAsk],
    ) -> Self {
        let heads: BTreeSet<_> = queued.iter().map(|a| &a.head).collect();
        ancestry.retain(|(a, b), _| heads.contains(a) && heads.contains(b));
        Self {
            ancestry,
            paths: BTreeMap::new(),
        }
    }

    /// A path limit is a failure of this request on published main. Keep
    /// it out of admission even if a prefix would shrink its diff.
    pub(super) async fn paths<F: Future<Output = Result<()>>>(
        &mut self,
        merges: &'a mut BTreeMap<String, Merges>,
        renew: &impl Fn() -> F,
        read: impl Paths,
    ) -> Result<BTreeMap<String, (String, anyhow::Error)>> {
        let mut failures = BTreeMap::new();
        for (request, merge) in merges {
            if merge.paths.is_none() {
                renew().await?;
                match read.paths(merge).await {
                    Ok(paths) => merge.paths = Some(paths),
                    Err(e) if e.is::<Unmet>() => {
                        failures.insert(request.clone(), (merge.main.clone(), e));
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
            self.paths.insert(
                request.clone(),
                merge.paths.as_ref().expect("computed paths"),
            );
        }
        Ok(failures)
    }

    async fn depends(
        &mut self,
        parent: &LandAsk,
        child: &LandAsk,
        later: bool,
        ancestor: &impl Ancestry,
    ) -> Result<bool> {
        let paths = self
            .paths
            .get(&parent.request)
            .zip(self.paths.get(&child.request));
        if later && paths.is_some_and(|(a, b)| !a.is_disjoint(b)) {
            return Ok(true);
        }
        let pair = (parent.head.clone(), child.head.clone());
        if let Some(&answer) = self.ancestry.get(&pair) {
            return Ok(answer);
        }
        // Pinned looks can precede the fetch of a late arrival. Absence
        // in this workspace does not prove two commits unrelated.
        let known = paths.is_some();
        let answer = ancestor.ancestor(&pair.0, &pair.1, known).await?;
        if known || answer {
            self.ancestry.insert(pair, answer);
        }
        Ok(answer)
    }
}

impl ReviewWait {
    /// Start at the first green observation, even while old jobs drain.
    pub(super) fn observe(&mut self, now: Time, green_and_missing: bool) {
        if green_and_missing {
            self.since.get_or_insert(now);
        } else {
            self.since = None;
        }
    }

    pub(super) fn deadline(&self, now: Time, minutes: u64) -> Option<Time> {
        let start = self.since.expect("green train missing review");
        let due = start + seconds(minutes.saturating_mul(60).min(u32::MAX as u64) as u32);
        (now < due).then_some(due)
    }

    pub(super) fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.risk.retain(|root, _| keep(root));
        self.before_gate.retain(|root| keep(root));
        self.excluded.retain(|request, roots| {
            roots.retain(|root| keep(root));
            keep(request) && !roots.is_empty()
        });
    }

    pub(in crate::service) fn hold_risk(&mut self, request: &str, hold: risk::Persistent) {
        self.hold_before_gate(request);
        self.risk.insert(request.to_owned(), hold);
    }

    pub(super) fn risk_reason(&self, request: &str) -> Option<&str> {
        self.excluded
            .get(request)?
            .iter()
            .find_map(|id| self.risk.get(id).map(|hold| hold.reason.as_str()))
    }

    pub(in crate::service) fn reconsider(&mut self, request: &str, complete: bool, eligible: bool) {
        if complete {
            self.risk.remove(request);
        }
        if eligible {
            self.release(request);
        }
    }

    pub(super) fn release(&mut self, request: &str) {
        if self.risk.contains_key(request) {
            return;
        }
        self.before_gate.remove(request);
        self.excluded.retain(|_, roots| {
            roots.remove(request);
            !roots.is_empty()
        });
    }

    /// Missing evidence must not turn an expired review wait back into
    /// a temporary hold. Only mark newly excluded roots.
    pub(super) fn hold_before_gate(&mut self, request: &str) -> bool {
        let roots = self.excluded.entry(request.to_owned()).or_default();
        if !roots.insert(request.to_owned()) {
            return false;
        }
        self.before_gate.insert(request.to_owned());
        true
    }

    pub(super) fn exclude(&mut self, missing: BTreeSet<String>) {
        for root in missing {
            self.before_gate.remove(&root);
            self.excluded.entry(root.clone()).or_default().insert(root);
        }
    }

    /// Revisit the whole queue before each formation. A new request may
    /// carry an excluded head or depend on it through an older saved gate.
    /// Propagate each root independently, even against admission order.
    pub(super) async fn extend<F: Future<Output = Result<()>>>(
        &mut self,
        queued: &[&LandAsk],
        order: &[Admission],
        gates: &[AskedOn],
        scan: &mut Scan<'_>,
        renew: impl Fn() -> F,
        ancestor: impl Ancestry,
    ) -> Result<()> {
        let mut pending: Vec<_> = queued
            .iter()
            .copied()
            .filter(|a| self.excluded.contains_key(&a.request))
            .collect();
        while let Some(parent) = pending.pop() {
            renew().await?;
            let roots = self.excluded[&parent.request].clone();
            let mut later = false;
            for &child in queued {
                if child.request == parent.request {
                    later = true;
                    continue;
                }
                let id = &child.request;
                if self
                    .excluded
                    .get(id)
                    .is_some_and(|known| roots.is_subset(known))
                {
                    continue;
                }
                renew().await?;
                if gates
                    .iter()
                    .any(|g| g.request == *id && g.on.contains(&parent.request))
                    || order
                        .iter()
                        .any(|m| m.request == *id && m.overlaps.contains(&parent.pr))
                    || scan.depends(parent, child, later, &ancestor).await?
                {
                    self.excluded
                        .entry(id.clone())
                        .or_default()
                        .extend(roots.iter().cloned());
                    pending.push(child);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::clock::{Clock, ScriptedClock};

    async fn extend(
        wait: &mut ReviewWait,
        queued: &[&LandAsk],
        order: &[Admission],
        gates: &[AskedOn],
        ancestor: impl AsyncFn(&str, &str) -> Result<bool>,
    ) -> Result<()> {
        let mut cache = BTreeMap::new();
        wait.extend(
            queued,
            order,
            gates,
            &mut Scan::new(&mut cache, queued),
            || async { Ok(()) },
            async |a: &str, b: &str, _: bool| ancestor(a, b).await,
        )
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn risk_hold_reforms_seven_in_order_and_releases_the_closure_on_recovery() -> Result<()> {
        let units = [
            "alpha", "bravo", "charlie", "bravo", "echo", "foxtrot", "golf",
        ];
        let (_, _, gate) = formation::tests::gated(&units)?;
        let asks: Vec<_> = (1..)
            .zip(units)
            .map(|(pr, unit)| formation::tests::member(pr, unit).0)
            .collect();
        let mut wait = ReviewWait::default();
        wait.hold_risk(
            "ask-2",
            risk::Persistent {
                stay: risk::Stay::Push(42),
                reason: "PR #2 needs a complete risk read".into(),
            },
        );
        let mut wait: ReviewWait = serde_json::from_value(json!(wait))?;
        assert_eq!(wait.risk["ask-2"].stay, risk::Stay::Push(42));
        let queued = asks.iter().collect::<Vec<_>>();
        extend(&mut wait, &queued, &gate.members, &[], async |a, b| {
            Ok(a == asks[3].head && b == asks[5].head)
        })
        .await?;
        wait.reconsider("ask-2", false, true);
        assert_eq!(
            wait.risk_reason("ask-6"),
            Some("PR #2 needs a complete risk read")
        );
        // Re-stage the surviving heads on their new parents. The last PR
        // is the same, but its former gate cannot prove the shortened train.
        let mut train = Train::default();
        let mut next = gate.clone();
        next.members.clear();
        for ask in &queued {
            if wait.excluded.contains_key(&ask.request) {
                continue;
            }
            let pr = ask.pr;
            let (_, mut judged) = formation::tests::member(pr, units[pr as usize - 1]);
            let staged = judged.staged.as_mut().unwrap();
            if let Some(prev) = next.members.last() {
                staged.main.clone_from(&prev.staged.merge);
                staged.merge = format!("{:040x}", 300 + pr);
                staged.tree = format!("{:040x}", 400 + pr);
            }
            next.members
                .push(train.admit(ask, format!("visit-{pr}"), &mut judged)?);
        }
        let remaining: Vec<_> = next.members.iter().map(|m| m.staged.pr).collect();
        assert_eq!(remaining, [1, 3, 5, 7]);
        assert_eq!(next.tip().head, gate.tip().head);
        assert_ne!(next.tip().tree, gate.tip().tree);
        next.restart();
        assert_ne!(next.request()?, gate.request()?);
        assert!(!next.keeps_work_of(Some(&gate))?);
        wait.reconsider("ask-2", true, true);
        assert!(wait.excluded.is_empty());
        assert_eq!(queued.len(), 7);
        Ok(())
    }

    #[test]
    fn draining_jobs_do_not_restart_the_green_clock() -> Result<()> {
        let clock = ScriptedClock::at_epoch();
        let mut wait = ReviewWait::default();
        wait.observe(clock.now(), true);
        clock.advance(seconds(1500));
        let mut wait: ReviewWait = serde_json::from_value(json!(wait))?;
        wait.observe(clock.now(), true);
        assert_eq!(wait.deadline(clock.now(), 20), None);
        wait.observe(clock.now(), false);
        wait.observe(clock.now(), true);
        assert_eq!(
            wait.deadline(clock.now(), 20),
            Some(clock.now() + seconds(1200))
        );
        Ok(())
    }

    #[test]
    fn temporary_holds_survive_replay_without_reclassifying_expired_reviews() -> Result<()> {
        let mut wait = ReviewWait::default();
        wait.exclude(BTreeSet::from(["expired".into()]));
        assert!(!wait.hold_before_gate("expired"));
        assert!(wait.hold_before_gate("unknown"));
        wait.excluded.insert(
            "child".into(),
            BTreeSet::from(["unknown".into(), "expired".into()]),
        );
        let mut wait: ReviewWait = serde_json::from_value(json!(wait))?;
        assert_eq!(wait.before_gate, BTreeSet::from(["unknown".to_owned()]));
        wait.release("unknown");
        assert_eq!(
            wait.excluded["child"],
            BTreeSet::from(["expired".to_owned()])
        );
        assert!(wait.before_gate.is_empty());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_push_ends_an_oversized_ask_even_when_the_old_merge_is_cached() -> Result<()> {
        let ask = formation::tests::member(2, "alpha").0;
        let main = "a".repeat(40);
        let pushed = "b".repeat(40);
        let merge = Merges {
            main: main.clone(),
            head: ask.head.clone(),
            tree: "c".repeat(40),
            staged: None,
            paths: None,
        };
        let mut merges = BTreeMap::from([(ask.request.clone(), merge)]);
        let mut cache = BTreeMap::new();
        for head in [&ask.head, &pushed] {
            assert!(merges[&ask.request].matches(&main, &ask));
            let mut scan = Scan::new(&mut cache, &[&ask]);
            let mut failures = scan
                .paths(&mut merges, &|| async { Ok(()) }, async |_: &Merges| {
                    Err(crate::standing::fails(1, "path list too large"))
                })
                .await?;
            let failure = failures
                .remove(&ask.request)
                .context("missing path failure")?;
            let mut judged = Judged {
                main: Some(main.clone()),
                ..Default::default()
            };
            assert!(!judged.check_head(&ask, Some(head), Some(failure)));
            assert!(!judged.standing.can_join());
            if head == &ask.head {
                assert!(judged.standing.end().is_none());
                assert_eq!(judged.standing.unmet()[0]["record"], "path list too large");
            } else {
                let (end, why) = judged
                    .standing
                    .end()
                    .context("moved head must end the ask")?;
                assert_eq!(end.kind, "BLOCKED");
                assert!(why.contains("head moved"), "{why}");
            }
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn late_path_overlaps_chain_forward_across_distinct_branches() -> Result<()> {
        let asks: Vec<_> = (1..=5)
            .map(|pr| formation::tests::member(pr, "alpha").0)
            .collect();
        let queued: Vec<_> = asks.iter().collect();
        let paths = [
            BTreeSet::from(["x".into()]),
            BTreeSet::from(["x".into()]),
            BTreeSet::from(["x".into(), "y".into()]),
            BTreeSet::from(["y".into()]),
            BTreeSet::from(["z".into()]),
        ];
        let mut wait = ReviewWait::default();
        wait.exclude(BTreeSet::from([asks[1].request.clone()]));
        let mut cache = BTreeMap::new();
        let mut scan = Scan::new(&mut cache, &queued);
        for (ask, files) in asks.iter().zip(&paths) {
            scan.paths.insert(ask.request.clone(), files);
        }
        wait.extend(
            &queued,
            &[],
            &[],
            &mut scan,
            || async { Ok(()) },
            async |_: &str, _: &str, _: bool| Ok(false),
        )
        .await?;
        assert_eq!(
            wait.excluded.keys().map(String::as_str).collect::<Vec<_>>(),
            ["ask-2", "ask-3", "ask-4"]
        );
        wait.release("ask-2");
        assert!(wait.excluded.is_empty());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn independent_roots_renew_between_probes_and_reuse_negative_answers() -> Result<()> {
        use std::cell::Cell;
        let clock = ScriptedClock::at_epoch();
        let renewed = Cell::new(clock.now());
        let probes = Cell::new(0);
        let asks: Vec<_> = (1..=8)
            .map(|pr| formation::tests::member(pr, "alpha").0)
            .collect();
        let queued: Vec<_> = asks.iter().collect();
        let mut wait = ReviewWait::default();
        wait.exclude(asks.iter().map(|a| a.request.clone()).collect());
        let paths = BTreeSet::new();
        let mut cache = BTreeMap::new();
        for _ in 0..2 {
            let mut scan = Scan::new(&mut cache, &queued);
            for ask in &asks {
                scan.paths.insert(ask.request.clone(), &paths);
            }
            wait.extend(
                &queued,
                &[],
                &[],
                &mut scan,
                || async {
                    renewed.set(clock.now());
                    Ok(())
                },
                async |_: &str, _: &str, known: bool| {
                    assert!(known);
                    assert_eq!(renewed.get(), clock.now());
                    clock.advance(seconds(1));
                    probes.set(probes.get() + 1);
                    Ok(false)
                },
            )
            .await?;
            assert_eq!(probes.get(), 8 * 7);
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn an_unfetched_head_does_not_cache_a_negative_answer() -> Result<()> {
        let a = formation::tests::member(1, "alpha").0;
        let b = formation::tests::member(2, "alpha").0;
        let mut cache = BTreeMap::new();
        let mut scan = Scan::new(&mut cache, &[&a, &b]);
        assert!(
            !scan
                .depends(&a, &b, true, &async |_: &str, _: &str, _: bool| Ok(false))
                .await?
        );
        assert!(
            scan.depends(&a, &b, true, &async |_: &str, _: &str, _: bool| Ok(true))
                .await?
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_singleton_timeout_keeps_queued_and_later_dependants_out() -> Result<()> {
        let member = |pr| formation::tests::member(pr, "alpha").0;
        let (a, b, c, d, free) = (member(1), member(2), member(3), member(4), member(5));
        let mut wait = ReviewWait::default();
        wait.exclude(BTreeSet::from([a.request.clone()]));
        extend(&mut wait, &[&a, &b, &free], &[], &[], async |x, y| {
            Ok(x == a.head && y == b.head)
        })
        .await?;
        assert!(wait.excluded.contains_key(&b.request));
        let gate = AskedOn {
            request: c.request.clone(),
            on: vec![b.request.clone()],
            unit: "alpha".into(),
            platform: "linux-x86_64".into(),
            main: a.head.clone(),
            pending: false,
        };
        let mut wait: ReviewWait = serde_json::from_value(json!(wait))?;
        extend(
            &mut wait,
            &[&d, &c, &b, &a, &free],
            &[],
            &[gate],
            async |x, y| Ok(x == c.head && y == d.head),
        )
        .await?;
        assert!(wait.excluded.contains_key(&c.request));
        assert!(wait.excluded.contains_key(&d.request));
        assert!(!wait.excluded.contains_key(&free.request));
        wait.release(&a.request);
        assert!(wait.excluded.is_empty());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn green_wait_survives_replay_and_evicts_only_the_dependency_closure() -> Result<()> {
        let clock = ScriptedClock::at_epoch();
        let mut wait = ReviewWait::default();
        wait.observe(clock.now(), true);
        let end = clock.now() + seconds(1200);
        assert_eq!(wait.deadline(clock.now(), 20), Some(end));
        clock.advance(seconds(1199));
        let mut wait: ReviewWait = serde_json::from_value(json!(wait))?;
        assert_eq!(wait.deadline(clock.now(), 20), Some(end));
        clock.advance(seconds(1));
        assert_eq!(wait.deadline(clock.now(), 20), None);
        let (_, _, gate) = formation::tests::gated(&["alpha", "bravo", "bravo", "delta"])?;
        let missing = BTreeSet::from(["ask-1".into()]);
        let first = &gate.members[0].staged.head;
        let second = &gate.members[1].staged.head;
        let asks: Vec<_> = (1..=4)
            .map(|pr| formation::tests::member(pr, "alpha").0)
            .collect();
        wait.exclude(missing);
        extend(
            &mut wait,
            &asks.iter().collect::<Vec<_>>(),
            &gate.members,
            &[],
            async |a, b| Ok(a == first && b == second),
        )
        .await?;
        assert_eq!(
            wait.excluded.keys().map(String::as_str).collect::<Vec<_>>(),
            ["ask-1", "ask-2", "ask-3"]
        );
        wait.release("ask-2");
        assert_eq!(wait.excluded.len(), 3);
        wait.release("ask-1");
        assert!(wait.excluded.is_empty());
        assert_eq!(wait.deadline(clock.now(), 0), None);
        Ok(())
    }
}
